//! 私信触达（批量单发 / 发言者监控 / 关键词触发）与全局去重防重账本 HTTP 接口。

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{
    AutoReplyRule, BroadcastContent, LeadPoolEntry, ScrapedLead, TaskKind, WatchOptions,
};
use crate::storage::{format_dedup_as_csv, now_str};
use crate::tasks::workers::{AutoReplyTaskConfig, DirectTaskConfig};
use crate::telegram::direct_ops::{
    KeywordMatcher, ScrapeOptions, ScrapeStats, find_group_in_dialogs_with_cancel,
    scrape_group_leads,
};
use crate::telegram::group_ops::load_dialog_map;
use crate::telegram::history_ops::normalize_telegram_username_input;
use crate::telegram::parser::validate_broadcast_content;

#[derive(Debug, Deserialize)]
pub struct ExtraGroupSpec {
    pub group_id: i64,
    pub group_title: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateDirectReq {
    /// "batch" | "watch" | "keyword" | "list"
    pub mode: String,
    pub name: String,
    /// 群成员/发言监控的读取账号 ID；指定名单私发（`mode == "list"`）可留空，后端自动回退至首个发送账号
    #[serde(default)]
    pub reader_account_id: String,
    #[serde(default)]
    pub sender_account_id: String,
    #[serde(default)]
    pub sender_account_ids: Vec<String>,
    #[serde(default)]
    pub daily_limit_per_account: usize,
    #[serde(default)]
    pub group_id: i64,
    #[serde(default)]
    pub group_title: String,
    #[serde(default)]
    pub extra_groups: Vec<ExtraGroupSpec>,
    /// 指定名单私发（`mode == "list"`）时的目标 `@username` 或 `user_id` 列表
    #[serde(default)]
    pub custom_targets: Vec<String>,
    pub content: BroadcastContent,
    pub interval: Option<u64>,
    pub interval_max: Option<u64>,
    /// For watch mode: "recent1000" | "new_only" | "all"
    pub history_scope: Option<String>,
    /// For keyword mode
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Negative exclude keywords
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    /// "contains" | "regex"
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
    #[serde(default)]
    pub consent_confirmed: bool,
    /// 是否启用全局私信防重账本与黑名单保护（默认开启）
    #[serde(default = "default_true_direct")]
    pub use_dedup_ledger: bool,
    /// 可选私信活跃时段开始时间（本地 `HH:MM`）
    #[serde(default)]
    pub active_start: Option<String>,
    /// 可选私信活跃时段结束时间（本地 `HH:MM`）
    #[serde(default)]
    pub active_end: Option<String>,
    /// 多文案轮播候选池
    #[serde(default)]
    pub alt_texts: Vec<String>,
    /// 命中/采集目标自动写入本地线索池
    #[serde(default)]
    pub save_to_lead_pool: bool,
    /// 自动写入线索池的标签
    #[serde(default)]
    pub lead_tag: String,
    /// 仅采集入线索池 + 告警，不自动冷发私信（仅监控/关键词模式支持）
    #[serde(default)]
    pub capture_only: bool,
    /// 发私信前模拟「正在输入」状态
    #[serde(default)]
    pub simulate_typing: bool,
    /// 受控二次追单模式（Follow-up）：跳过一次性已发防重锁，但仍拦截黑名单与已回复/已转化/已忽略客户
    #[serde(default)]
    pub followup_mode: bool,
    /// 在受控二次追单模式下是否同时放行 CRM 已回复但沉默未成交（`replied`）客户
    #[serde(default)]
    pub followup_include_replied: bool,
    /// 多步递进追单话术（按线索当前 `follow_up_count` 匹配对应阶段话术，最多 10 阶）
    #[serde(default)]
    pub followup_step_texts: Vec<String>,
    /// 可选 7×24 热备替补标签池：发送号永久受限/掉线时自动从该标签拉起新健康号顶替入池
    #[serde(default)]
    pub standby_tag: String,
}

fn default_match_mode() -> String {
    "contains".to_string()
}

/// 指定名单私发目标列表保序去重（复用 `parse_direct_list_target` 统一剥离序号/项目符号/括号/BOM/@/t.me/tg://，
/// 避免 `"1. @alice"` 与 `"@alice"` 重复计入任务 `total` 或消耗双份 `ResolveUsername` 配额）。
pub(crate) fn dedup_direct_list_targets(raw: Vec<String>, cap: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in raw {
        let trimmed: String = s.trim().chars().take(128).collect();
        if trimmed.is_empty() {
            continue;
        }
        let dedup_key = crate::tasks::workers::parse_direct_list_target(&trimmed)
            .map(|tok| tok.to_ascii_lowercase())
            .unwrap_or_else(|| trimmed.to_ascii_lowercase());
        if seen.insert(dedup_key) {
            out.push(trimmed);
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

pub async fn create_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateDirectReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    let name_owned: String = req
        .name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect::<String>()
        .trim()
        .to_string();
    let name = name_owned.as_str();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写任务名称。"));
    }
    let mode_norm = req.mode.trim().to_ascii_lowercase();
    if req.capture_only && !matches!(mode_norm.as_str(), "watch" | "keyword") {
        return Err(AppError::bad_request(
            "「仅采集入线索池不冷发」仅适用于实时发言监控或关键词监控模式。",
        ));
    }
    if !req.capture_only {
        if !req.consent_confirmed {
            return Err(AppError::bad_request(
                "请确认本次将接收消息的成员已同意接收。",
            ));
        }
        // Photo + caption is now enabled for direct messaging!
        if req.content.kind == "poll" {
            return Err(AppError::bad_request(
                "私信暂不支持 Telegram 原生投票（Telegram 仅限群组/频道/收藏夹发投票），请在「批量群发」中使用。",
            ));
        }
        validate_broadcast_content(&req.content, true)?;
        crate::config::validate_content_upload_paths(&state.config.uploads_dir(), &req.content)?;
    }
    let interval = req.interval.unwrap_or(15);
    if !(1..=86400).contains(&interval) {
        return Err(AppError::bad_request("发送间隔必须为 1–86400 秒。"));
    }
    if let Some(mx) = req.interval_max {
        if mx < interval || mx > 86400 {
            return Err(AppError::bad_request("随机间隔上限必须不小于下限且不超过 86400 秒。"));
        }
    }
    // 保序去重发送账号池 ID，防止同一账号被重复加入发送池触发同 auth_key 并发双连（AUTH_KEY_DUPLICATED）
    if req.sender_account_ids.len() > 5_000 {
        return Err(AppError::bad_request("发送账号池参数数量超出上限（最多 5000 项，去重后最多 500 个账号）。"));
    }
    if req.exclude_keywords.len() > 2_000 {
        return Err(AppError::bad_request("排除关键词参数数量超出上限（最多 2000 项，有效项最多 200 条）。"));
    }
    if req.keywords.len() > 2_000 {
        return Err(AppError::bad_request("触发关键词参数数量超出上限（最多 2000 项，有效项最多 200 条）。"));
    }
    if req.extra_groups.len() > 2_000 {
        return Err(AppError::bad_request("附加监听群组列表参数过多（最多 2000 项，实际最多监听 50 个附加群）。"));
    }
    if req.custom_targets.len() > 50_000 {
        return Err(AppError::bad_request("指定名单参数数量超出上限（最多传入 50000 项，去重后最多 10000 人）。"));
    }
    if req.alt_texts.len() > 200 {
        return Err(AppError::bad_request("私信轮播候选文案参数过多（最多传入 200 条，实际最多保留 50 条）。"));
    }
    let mut seen_senders = HashSet::new();
    let mut sender_ids: Vec<String> = req
        .sender_account_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_senders.insert(s.clone()))
        .collect();
    if sender_ids.len() > 500 {
        return Err(AppError::bad_request("单次私信任务发送账号池最多支持 500 个账号。"));
    }

    // 指定名单私发（mode == "list"）不读取源群：若未传 reader_account_id，自动回退至首个发送账号，兼容外部 Open API 简化调用
    let raw_reader_id = req.reader_account_id.trim();
    let effective_reader_id = if !raw_reader_id.is_empty() {
        raw_reader_id.to_string()
    } else if mode_norm == "list" {
        if let Some(first) = sender_ids.first() {
            first.clone()
        } else if !req.sender_account_id.trim().is_empty() {
            req.sender_account_id.trim().to_string()
        } else {
            return Err(AppError::bad_request("请至少选择一个发送账号。"));
        }
    } else {
        return Err(AppError::bad_request("请选择读取群组信息的账号。"));
    };

    if state
        .storage
        .get_account(&effective_reader_id)?
        .is_none()
    {
        return Err(AppError::bad_request("读取账号不存在或已移除。"));
    }

    let sender_id = if !sender_ids.is_empty() {
        for sid in &sender_ids {
            if state.storage.get_account(sid)?.is_none() {
                return Err(AppError::bad_request("发送账号池中包含不存在或已移除的账号。"));
            }
        }
        sender_ids[0].clone()
    } else if req.sender_account_id.trim().is_empty() {
        sender_ids.push(effective_reader_id.clone());
        effective_reader_id.clone()
    } else {
        let single_sender = req.sender_account_id.trim().to_string();
        if state
            .storage
            .get_account(&single_sender)?
            .is_none()
        {
            return Err(AppError::bad_request("发送账号不存在或已移除。"));
        }
        sender_ids.push(single_sender.clone());
        single_sender
    };

    let mut all_used_ids = sender_ids.clone();
    if !effective_reader_id.is_empty() {
        all_used_ids.push(effective_reader_id.clone());
    }
    principal.ensure_account_ids_access(&state.storage, &all_used_ids)?;

    let exclude_kws: Vec<String> = req
        .exclude_keywords
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if exclude_kws.len() > 200 {
        return Err(AppError::bad_request("排除关键词单次最多填写 200 条。"));
    }
    let match_mode = match req.match_mode.trim().to_ascii_lowercase().as_str() {
        "" | "contains" => "contains".to_string(),
        "regex" => "regex".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的关键词匹配模式「{other}」，仅允许 contains 或 regex"
            )));
        }
    };

    let (kind, watch_options) = match mode_norm.as_str() {
        "batch" => (TaskKind::DirectBatch, None),
        "watch" => {
            let history_limit = match req
                .history_scope
                .as_deref()
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                None | Some("") | Some("recent1000") => Some(1000),
                Some("new_only") => Some(0),
                Some("all") => None,
                Some(other) => {
                    return Err(AppError::bad_request(format!(
                        "不支持的历史消息监控范围「{other}」，仅允许 recent1000 / new_only / all"
                    )));
                }
            };
            let wo = WatchOptions {
                history_limit,
                keywords: Vec::new(),
                exclude_keywords: exclude_kws,
                match_mode,
            };
            KeywordMatcher::build(&wo)?;
            (TaskKind::DirectWatch, Some(wo))
        }
        "keyword" => {
            let kws: Vec<String> = req
                .keywords
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if kws.is_empty() {
                return Err(AppError::bad_request("请至少填写一个触发关键词。"));
            }
            if kws.len() > 200 {
                return Err(AppError::bad_request("触发关键词单次最多填写 200 条。"));
            }
            let wo = WatchOptions {
                history_limit: Some(0),
                keywords: kws,
                exclude_keywords: exclude_kws,
                match_mode,
            };
            // Validate regex patterns upfront before spawning worker
            KeywordMatcher::build(&wo)?;
            (TaskKind::DirectKeyword, Some(wo))
        }
        "list" => {
            let cleaned: Vec<String> = req
                .custom_targets
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if cleaned.is_empty() {
                return Err(AppError::bad_request(
                    "请至少填写一个目标 @用户名 或数字用户 ID。",
                ));
            }
            (TaskKind::DirectList, None)
        }
        _ => return Err(AppError::bad_request("不支持的单发模式")),
    };

    if kind != TaskKind::DirectList && (req.group_id == 0 || req.group_id == i64::MIN) {
        return Err(AppError::bad_request("请先选择要读取成员或监听发言的目标群组。"));
    }

    let mut seen_extra_gids = HashSet::new();
    if req.group_id != 0 && req.group_id != i64::MIN {
        seen_extra_gids.insert(req.group_id);
    }
    let extra_groups: Vec<(i64, String)> = req
        .extra_groups
        .into_iter()
        .filter(|g| g.group_id != 0 && g.group_id != i64::MIN && seen_extra_gids.insert(g.group_id))
        .take(50)
        .map(|g| {
            let clean_title: String = g
                .group_title
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect::<String>()
                .trim()
                .to_string();
            (g.group_id, clean_title)
        })
        .collect();
    // 指定名单保序去重：直接复用执行器 `parse_direct_list_target`（兼容序号/项目符号/括号/BOM/@/t.me/tg://），确保去重口径与任务进度总数 100% 一致
    let custom_targets = dedup_direct_list_targets(req.custom_targets, 10_000);
    let total_est = if kind == TaskKind::DirectList {
        custom_targets.len()
    } else {
        0
    };

    let (active_start, active_end) = crate::api::growth::validate_optional_hhmm_window(
        &req.active_start,
        &req.active_end,
    )?;

    let alt_texts: Vec<String> = if req.capture_only {
        Vec::new()
    } else {
        req.alt_texts
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .take(50)
            .collect()
    };
    if !req.capture_only {
        let max_units = if req.content.kind == "photo" || req.content.kind == "document" {
            1024
        } else {
            4096
        };
        for (idx, txt) in alt_texts.iter().enumerate() {
            if txt.encode_utf16().count() > max_units {
                return Err(AppError::bad_request(format!(
                    "第 {} 条私信轮播候选文案超过 {max_units} 字符单位上限。",
                    idx + 1
                )));
            }
        }
    }
    let followup_step_texts: Vec<String> = if req.followup_mode && kind == TaskKind::DirectList {
        if req.followup_step_texts.len() > 10 {
            return Err(AppError::bad_request("多步递进追单话术最多配置 10 个阶段。"));
        }
        let max_units = if req.content.kind == "photo" || req.content.kind == "document" {
            1024
        } else {
            4096
        };
        let cleaned: Vec<String> = req
            .followup_step_texts
            .into_iter()
            .map(|s| s.trim().to_string())
            .collect();
        for (idx, txt) in cleaned.iter().enumerate() {
            if txt.encode_utf16().count() > max_units {
                return Err(AppError::bad_request(format!(
                    "第 {} 次递进追单话术超过 {max_units} 字符单位上限。",
                    idx + 1
                )));
            }
        }
        cleaned
    } else {
        Vec::new()
    };
    let standby_tag: String = req
        .standby_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.standby_tag.trim().is_empty() && standby_tag.is_empty() {
        return Err(AppError::bad_request(
            "热备替补标签池格式无效（请勿仅包含 # 或控制字符；不启用热备请留空）。",
        ));
    }
    if !standby_tag.is_empty() && !principal.allows_tag(&standby_tag) {
        return Err(AppError::forbidden(format!(
            "当前账号无权绑定未授权的热备标签池「#{standby_tag}」"
        )));
    }
    let lead_tag: String = req
        .lead_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.lead_tag.trim().is_empty() && lead_tag.is_empty() {
        return Err(AppError::bad_request(
            "线索分组标签格式无效（请勿仅包含 # 或控制字符；不指定标签请留空）。",
        ));
    }
    let clean_group_title: String = req
        .group_title
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_string();
    let cfg = DirectTaskConfig {
        reader_account_id: effective_reader_id,
        sender_account_id: sender_id,
        sender_account_ids: sender_ids,
        daily_limit_per_account: req.daily_limit_per_account.min(100_000),
        group_id: req.group_id,
        group_title: if clean_group_title.is_empty() && kind == TaskKind::DirectList {
            format!("指定名单 ({total_est} 人)")
        } else {
            clean_group_title
        },
        extra_groups,
        custom_targets,
        // 仅采集模式跳过内容路径校验，故必须置空持久化 content 防止夹带未校验本地上传路径
        content: if req.capture_only {
            BroadcastContent::default()
        } else {
            req.content
        },
        interval,
        interval_max: req.interval_max,
        watch_options,
        use_dedup_ledger: req.use_dedup_ledger,
        active_start,
        active_end,
        alt_texts,
        save_to_lead_pool: req.save_to_lead_pool || req.capture_only,
        lead_tag,
        capture_only: req.capture_only,
        simulate_typing: req.simulate_typing,
        followup_mode: req.followup_mode && kind == TaskKind::DirectList,
        followup_include_replied: req.followup_include_replied
            && req.followup_mode
            && kind == TaskKind::DirectList,
        followup_step_texts,
        standby_tag,
    };

    let task = state.tasks.start_task(
        name.to_string(),
        kind,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total_est,
    )?;
    state.tasks.append_audit_log(
        "-",
        &format!("创建{}", kind.display_name()),
        "成功",
        name,
        &principal.username,
    );
    Ok(Json(task))
}

// ---------- 群成员 / 活跃发言者线索采集 ----------

#[derive(Debug, Deserialize)]
pub struct ScrapeLeadsReq {
    pub account_id: String,
    #[serde(default)]
    pub group_id: Option<i64>,
    /// 支持一次勾选多个群组合并采集并自动跨群去重
    #[serde(default)]
    pub group_ids: Vec<i64>,
    #[serde(default = "default_scrape_source")]
    pub source: String,
    #[serde(default = "default_scrape_limit")]
    pub limit: usize,
    #[serde(default)]
    pub require_username: bool,
    #[serde(default = "default_true_direct")]
    pub exclude_bots: bool,
    #[serde(default)]
    pub exclude_admins: bool,
    #[serde(default = "default_true_direct")]
    pub exclude_dedup: bool,
    /// 活跃度过滤：`"all"` | `"online_or_recently"` | `"within_week"` | `"within_month"`
    #[serde(default = "default_activity_all")]
    pub activity_filter: String,
    /// 仅保留 Telegram Premium 会员
    #[serde(default)]
    pub premium_only: bool,
    /// 采集完成后自动存入持久化线索池
    #[serde(default)]
    pub save_to_pool: bool,
    /// 存入线索池时附加的分组标签
    #[serde(default)]
    pub pool_tag: String,
}

fn default_activity_all() -> String {
    "all".to_string()
}
fn default_scrape_source() -> String {
    "members".to_string()
}
fn default_scrape_limit() -> usize {
    200
}
fn default_true_direct() -> bool {
    true
}

/// 从单个或多个群组采集可见成员或近期活跃发言者线索（支持活跃度/Premium 过滤、跨群去重与直存线索池）。
pub async fn scrape_leads(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ScrapeLeadsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.group_ids.len() > 500 {
        return Err(AppError::bad_request("单次采集群组列表参数过多（最多传入 500 项，实际最多采集前 20 个群组）"));
    }
    let mut target_gids: Vec<i64> = Vec::new();
    let mut seen_gid = HashSet::new();
    if let Some(gid) = req.group_id {
        if gid != 0 && gid != i64::MIN && seen_gid.insert(gid) {
            target_gids.push(gid);
        }
    }
    for gid in req.group_ids {
        if gid != 0 && gid != i64::MIN && seen_gid.insert(gid) {
            target_gids.push(gid);
        }
    }
    if target_gids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个待采集群组"));
    }
    target_gids.truncate(20);

    let source = match req.source.trim().to_ascii_lowercase().as_str() {
        "" | "members" => "members".to_string(),
        "active_senders" => "active_senders".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的采集来源「{other}」，仅允许 members 或 active_senders"
            )));
        }
    };
    let activity_filter = match req.activity_filter.trim().to_ascii_lowercase().as_str() {
        "" | "all" => "all".to_string(),
        "online_or_recently" => "online_or_recently".to_string(),
        "within_week" => "within_week".to_string(),
        "within_month" => "within_month".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的活跃度筛选「{other}」，仅允许 all / online_or_recently / within_week / within_month"
            )));
        }
    };
    let pool_tag_clean: String = req
        .pool_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if req.save_to_pool && !req.pool_tag.trim().is_empty() && pool_tag_clean.is_empty() {
        return Err(AppError::bad_request(
            "入池分组标签无效（请勿仅包含 # 或控制字符；不打标签请留空）",
        ));
    }
    let acc_id = req.account_id.trim();
    if acc_id.is_empty() {
        return Err(AppError::bad_request("请选择用于采集群成员的健康账号"));
    }
    let acc = state
        .storage
        .get_account(acc_id)?
        .ok_or_else(|| AppError::not_found("读取账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "所选采集账号已登录失效或疑似冻结，请更换健康账号后重试",
        ));
    }
    let settings = state.storage.get_settings()?;
    let lease = match state
        .history_pool
        .acquire_task_session(&acc, &settings)
        .await
    {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let client = lease.client().clone();
    let cancel = state.shutdown_cancel.clone();
    let me_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(AppError::bad_request("服务正在关闭或重启，已中止线索采集"));
        }
        r = tokio::time::timeout(std::time::Duration::from_secs(20), client.get_me()) => r,
    };
    let me = match me_res {
        Ok(Ok(u)) => u,
        Ok(Err(e)) => {
            let msg = crate::error::safe_invocation_error(&e);
            if crate::error::is_auth_invalid_error(&e) || crate::error::is_account_frozen_error(&e) {
                lease.invalidate().await;
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(AppError::bad_request(msg));
        }
        Err(_) => return Err(AppError::bad_request("读取线索采集账号信息超时（20s）")),
    };
    let own_id = me.id().bare_id().unwrap_or(0);

    let require_members = source != "active_senders";

    let opts = ScrapeOptions {
        source,
        limit: req.limit,
        require_username: req.require_username,
        exclude_bots: req.exclude_bots,
        exclude_admins: req.exclude_admins,
        exclude_dedup: req.exclude_dedup,
        activity_filter,
        premium_only: req.premium_only,
    };

    let mut all_leads: Vec<ScrapedLead> = Vec::new();
    let mut agg_stats = ScrapeStats::default();
    let mut seen_users: HashSet<i64> = HashSet::new();
    let mut group_titles: Vec<String> = Vec::new();
    let mut group_errors: Vec<String> = Vec::new();
    let mut first_gid = target_gids[0];

    // 多群合并采集前仅拉取一次全量对话映射（避免 N 个群重复拉取 N 次全量对话触发限频）
    let dialogs = match load_dialog_map(&client, &cancel).await {
        Ok(d) => d,
        Err(e) => {
            let msg = e.to_string();
            if matches!(
                crate::tasks::classify_runtime_issue_from_note(&msg),
                Some(
                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                        | crate::tasks::AccountRuntimeIssue::Frozen
                )
            ) {
                lease.invalidate().await;
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };

    for gid in &target_gids {
        if cancel.is_cancelled() {
            return Err(AppError::bad_request("服务正在关闭，已中止线索采集"));
        }
        match find_group_in_dialogs_with_cancel(
            &client,
            &dialogs,
            *gid,
            require_members,
            Some(&cancel),
        )
        .await
        {
            Ok((info, peer_ref)) => {
                if group_titles.is_empty() {
                    first_gid = info.id;
                }
                group_titles.push(info.title.clone());
                match scrape_group_leads(
                    &client,
                    peer_ref,
                    &info.title,
                    own_id,
                    &opts,
                    &state.storage,
                    &mut seen_users,
                    &cancel,
                )
                .await
                {
                    Ok((leads, st)) => {
                        all_leads.extend(leads);
                        agg_stats.scanned += st.scanned;
                        agg_stats.kept += st.kept;
                        agg_stats.filtered_bot += st.filtered_bot;
                        agg_stats.filtered_admin += st.filtered_admin;
                        agg_stats.filtered_no_username += st.filtered_no_username;
                        agg_stats.filtered_dedup += st.filtered_dedup;
                        agg_stats.filtered_inactive += st.filtered_inactive;
                        agg_stats.filtered_non_premium += st.filtered_non_premium;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        let fatal = matches!(
                            crate::tasks::classify_runtime_issue_from_note(&msg),
                            Some(
                                crate::tasks::AccountRuntimeIssue::AuthInvalid
                                    | crate::tasks::AccountRuntimeIssue::Frozen
                            )
                        );
                        if fatal {
                            lease.invalidate().await;
                            state
                                .tasks
                                .record_account_runtime_issue_from_note(&acc.id, &msg);
                        }
                        if target_gids.len() == 1 {
                            return Err(e);
                        }
                        group_errors.push(format!("{}: {msg}", info.title));
                        if fatal {
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                let msg = e.to_string();
                let fatal = matches!(
                    crate::tasks::classify_runtime_issue_from_note(&msg),
                    Some(
                        crate::tasks::AccountRuntimeIssue::AuthInvalid
                            | crate::tasks::AccountRuntimeIssue::Frozen
                    )
                );
                if fatal {
                    lease.invalidate().await;
                    state
                        .tasks
                        .record_account_runtime_issue_from_note(&acc.id, &msg);
                }
                if target_gids.len() == 1 {
                    return Err(e);
                }
                group_errors.push(format!("群 {gid}: {msg}"));
                if fatal {
                    break;
                }
            }
        }
    }

    let mut saved_to_pool = 0usize;
    if req.save_to_pool && !all_leads.is_empty() {
        let now = now_str();
        let tag_clean = pool_tag_clean;
        let entries: Vec<LeadPoolEntry> = all_leads
            .iter()
            .map(|l| LeadPoolEntry {
                user_id: l.user_id,
                username: l.username.clone(),
                name: l.name.clone(),
                phone: l.phone.clone(),
                source_group: l.source_group.clone(),
                source: l.source.clone(),
                last_seen_label: l.last_seen_label.clone(),
                is_premium: l.is_premium,
                tag: tag_clean.clone(),
                status: "new".to_string(),
                note: String::new(),
                follow_up_count: 0,
                last_contacted_at: String::new(),
                last_variant: String::new(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .collect();
        let st_upsert = state.storage.clone();
        match tokio::task::spawn_blocking(move || st_upsert.upsert_leads(&entries)).await {
            Ok(Ok(n)) => saved_to_pool = n,
            Ok(Err(e)) => {
                tracing::warn!("群线索采集自动入池失败: {e}");
                group_errors.push(format!("保存到线索池失败: {e}"));
            }
            Err(e) => {
                tracing::warn!("群线索采集自动入池线程异常: {e}");
                group_errors.push(format!("保存到线索池线程异常: {e}"));
            }
        }
        if saved_to_pool > 0 {
            crate::notify::emit_business_event_async(
                state.storage.clone(),
                "lead_created",
                json!({
                    "source": "scrape_leads",
                    "saved": saved_to_pool,
                    "tag": tag_clean,
                    "groups_scraped": group_titles.len(),
                }),
            );
        }
    }

    let group_title = if group_titles.is_empty() {
        "未命中群组".to_string()
    } else if group_titles.len() == 1 {
        group_titles[0].clone()
    } else {
        format!("{} 等 {} 个群", group_titles[0], group_titles.len())
    };

    Ok(Json(json!({
        "group_id": first_gid,
        "group_title": group_title,
        "groups_scraped": group_titles.len(),
        "group_errors": group_errors,
        "saved_to_pool": saved_to_pool,
        "leads": all_leads,
        "stats": agg_stats,
    })))
}

// ---------- 本地持久化线索池（Lead Pool） ----------

#[derive(Debug, Deserialize)]
pub struct LeadPoolQuery {
    pub tag: Option<String>,
    pub status: Option<String>,
    pub q: Option<String>,
    pub limit: Option<usize>,
    #[serde(default)]
    pub exclude_dedup: bool,
    /// 可选沉默时长过滤（小时）：仅返回 `status == "contacted"` 且距离上次触达/更新时间超过 N 小时仍未回复的线索
    pub silent_hours: Option<u64>,
    /// 可选追单次数上限过滤（与 `silent_hours` 配合防反复骚扰，例如 `max_followups=2`）
    pub max_followups: Option<u32>,
    /// 仅筛选 Telegram Premium 大会员高净值线索
    #[serde(default)]
    pub premium_only: bool,
    /// 仅筛选带有公开 `@username`（可直接名单私发/拉人进群）的线索
    #[serde(default)]
    pub require_username: bool,
}

/// 统一 CRM 线索池筛选器（供列表接口与 CSV 导出接口共享，保证 `silent_hours` / `max_followups` / `exclude_dedup` / `premium_only` / `require_username` 100% 口径一致）。
pub(crate) fn filter_lead_pool_entries(
    storage: &crate::storage::Storage,
    q: &LeadPoolQuery,
    default_limit: usize,
) -> AppResult<Vec<LeadPoolEntry>> {
    let clean_tag_filter: Option<String> = match q.tag.as_deref() {
        None => None,
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let clean: String = raw
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect::<String>()
                .trim()
                .to_string();
            if clean.is_empty() {
                return Err(AppError::bad_request(
                    "线索分组标签筛选参数无效（请勿仅包含 # 或控制字符）",
                ));
            }
            Some(clean)
        }
    };
    let clean_status_filter: Option<&'static str> = match q.status.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(s) if s.eq_ignore_ascii_case("all") => None,
        Some(s) => Some(normalize_lead_status(s)?),
    };
    let effective_status = if q.silent_hours.unwrap_or(0) > 0 {
        Some("contacted")
    } else {
        clean_status_filter
    };
    let max_cap = default_limit.max(50_000).min(50_001);
    let effective_limit = q.limit.unwrap_or(default_limit).clamp(1, max_cap);
    let has_post_filter = q.silent_hours.unwrap_or(0) > 0
        || q.max_followups.is_some()
        || q.premium_only
        || q.require_username
        || q.exclude_dedup;
    // 存在 Rust 侧二次筛选（特别是 silent_hours 筛选最久未回复线索）时，先按上限窗口读取再过滤截断，
    // 防止 SQL ORDER BY updated_at DESC LIMIT 提前截断较早触达的沉默线索导致误返回空数组。
    let fetch_limit = if has_post_filter {
        max_cap
    } else {
        effective_limit
    };
    let mut entries = storage.list_leads(
        clean_tag_filter.as_deref(),
        effective_status,
        q.q.as_deref(),
        fetch_limit,
    )?;
    let need_dedup_lookup = q.silent_hours.unwrap_or(0) > 0 || q.exclude_dedup;
    let dedup_map = if need_dedup_lookup && !entries.is_empty() {
        let ids: Vec<i64> = entries.iter().map(|e| e.user_id).collect();
        storage.dedup_lookup_statuses(&ids)?
    } else {
        std::collections::HashMap::new()
    };
    if let Some(hours) = q.silent_hours.filter(|&h| h > 0) {
        let clamped_hours = hours.min(24 * 365 * 10);
        let cutoff =
            chrono::Local::now().naive_local() - chrono::Duration::hours(clamped_hours as i64);
        entries.retain(|e| {
            if e.status != "contacted" {
                return false;
            }
            if matches!(
                dedup_map.get(&e.user_id).map(String::as_str),
                Some("blacklist" | "sending")
            ) {
                return false;
            }
            let ts_raw = if !e.last_contacted_at.trim().is_empty() {
                e.last_contacted_at.trim()
            } else {
                e.updated_at.trim()
            };
            crate::scheduler::parse_follow_up_at(ts_raw)
                .map(|dt| dt <= cutoff)
                .unwrap_or(false)
        });
    }
    if let Some(max_fu) = q.max_followups {
        entries.retain(|e| e.follow_up_count <= max_fu);
    }
    if q.premium_only {
        entries.retain(|e| e.is_premium);
    }
    if q.require_username {
        entries.retain(|e| !e.username.trim().is_empty());
    }
    if q.exclude_dedup {
        entries.retain(|e| !dedup_map.contains_key(&e.user_id));
    }
    entries.truncate(effective_limit);
    Ok(entries)
}

pub async fn list_lead_pool(
    State(state): State<AppState>,
    Query(q): Query<LeadPoolQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    let (entries_json, funnel, tag_counts) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let entries = filter_lead_pool_entries(&storage, &q, 500)?;
        let tl_counts = storage.lead_timeline_counts();
        let ids: Vec<i64> = entries.iter().map(|e| e.user_id).collect();
        let dedup_map = if !ids.is_empty() {
            storage.dedup_lookup_statuses(&ids).unwrap_or_default()
        } else {
            std::collections::HashMap::new()
        };
        let enriched: Vec<serde_json::Value> = entries
            .into_iter()
            .map(|e| {
                let tl_cnt = tl_counts.get(&e.user_id).copied().unwrap_or(0);
                let is_bl = dedup_map
                    .get(&e.user_id)
                    .is_some_and(|s| s == "blacklist");
                let sc = crate::models::compute_lead_intent_score(&e, tl_cnt, is_bl);
                let mut v = serde_json::to_value(&e).unwrap_or_else(|_| json!({}));
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("intent_score".to_string(), json!(sc));
                    obj.insert("timeline_count".to_string(), json!(tl_cnt));
                }
                v
            })
            .collect();
        let funnel = storage.lead_funnel_stats()?;
        let tag_counts = storage.list_lead_tag_counts()?;
        Ok((enriched, funnel, tag_counts))
    })
    .await
    .map_err(|e| AppError::internal(format!("查询线索池线程异常: {e}")))??;
    let tag_counts_json: Vec<serde_json::Value> = tag_counts
        .into_iter()
        .map(|(tag, count)| json!({ "tag": tag, "count": count }))
        .collect();
    Ok(Json(json!({
        "entries": entries_json,
        "total": funnel.total,
        "funnel": funnel,
        "tag_counts": tag_counts_json,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SaveLeadPoolReq {
    pub leads: Vec<ScrapedLead>,
    #[serde(default)]
    pub tag: String,
}

pub async fn save_lead_pool(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveLeadPoolReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.leads.is_empty() {
        return Err(AppError::bad_request("没有可保存的线索"));
    }
    if req.leads.len() > 20_000 {
        return Err(AppError::bad_request("单次最多保存 20000 条线索，请分批保存。"));
    }
    let now = now_str();
    let tag_clean: String = req
        .tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.tag.trim().is_empty() && tag_clean.is_empty() {
        return Err(AppError::bad_request(
            "线索分组标签无效（请勿仅包含 # 或控制字符；不打标签请留空）",
        ));
    }
    let entries: Vec<LeadPoolEntry> = req
        .leads
        .into_iter()
        .filter(|l| l.user_id > 0)
        .map(|l| LeadPoolEntry {
            user_id: l.user_id,
            username: l
                .username
                .trim()
                .trim_start_matches('@')
                .chars()
                .take(64)
                .collect(),
            name: l.name.trim().chars().take(120).collect(),
            phone: l.phone.trim().chars().take(40).collect(),
            source_group: l.source_group.trim().chars().take(120).collect(),
            source: l.source.trim().chars().take(40).collect(),
            last_seen_label: l.last_seen_label.trim().chars().take(40).collect(),
            is_premium: l.is_premium,
            tag: tag_clean.clone(),
            status: "new".to_string(),
            note: String::new(),
            follow_up_count: 0,
            last_contacted_at: String::new(),
            last_variant: String::new(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .collect();
    if entries.is_empty() {
        return Err(AppError::bad_request("没有可保存的有效线索（user_id 须为正整数）"));
    }
    let storage = state.storage.clone();
    let saved = tokio::task::spawn_blocking(move || storage.upsert_leads(&entries))
        .await
        .map_err(|e| AppError::internal(format!("保存线索池线程异常: {e}")))??;
    if saved > 0 {
        state.tasks.append_audit_log(
            "-",
            "保存采集线索至 CRM 池",
            "成功",
            &format!(
                "入池 {saved} 条线索{}",
                if tag_clean.is_empty() {
                    String::new()
                } else {
                    format!("（标签 #{tag_clean}）")
                }
            ),
            &principal.username,
        );
        crate::notify::emit_business_event_async(
            state.storage.clone(),
            "lead_created",
            json!({
                "source": "save_lead_pool",
                "saved": saved,
                "tag": tag_clean,
            }),
        );
    }
    let funnel = state.storage.lead_funnel_stats()?;
    Ok(Json(json!({ "saved": saved, "total": funnel.total, "funnel": funnel })))
}

/// 从外部 CSV 或文本解析出的已带 `user_id` 线索记录（可直接免 RPC 入池并无损还原导出的 CRM 字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ParsedDirectLead {
    pub user_id: i64,
    pub username: String,
    pub name: String,
    pub phone: String,
    pub source_group: String,
    pub last_seen_label: String,
    pub is_premium: bool,
    pub tag: String,
    pub status: Option<String>,
    pub note: String,
    pub follow_up_count: u32,
    pub last_contacted_at: String,
    pub last_variant: String,
}

/// 清洗 CSV 单元格文本：仅剥离首尾空白与 BOM/零宽字符（双引号已由 `split_csv_row` 按 RFC 4180 脱壳），
/// 再精准还原 `csv_escape_cell` 为防公式注入添加的单个前导 `'`（仅在后接 `= + - @ \t \r \n` 时剥离，绝不误伤 `'VIP'` 或 `Note "A"` 等合法引号）。
fn clean_csv_cell_text(raw: &str, max_chars: usize) -> String {
    let cleaned = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'
            )
        })
        .trim();
    let unescaped = if let Some(rest) = cleaned.strip_prefix('\'') {
        if matches!(
            rest.trim_start_matches(|c: char| c.is_whitespace() && c != '\t')
                .as_bytes()
                .first(),
            Some(b'=' | b'+' | b'-' | b'@' | b'\t' | b'\r' | b'\n')
        ) {
            rest
        } else {
            cleaned
        }
    } else {
        cleaned
    };
    unescaped.trim().chars().take(max_chars).collect()
}

/// 仅在双引号外探测表头分隔符（`\t` 优先于 `,`），防止标准逗号 CSV 表头引号内含制表符时误判为 TSV。
fn detect_lead_csv_delimiter(line: &str) -> char {
    let mut in_quotes = false;
    let mut unquoted_tabs = 0usize;
    let mut unquoted_commas = 0usize;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    in_quotes = false;
                }
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == '\t' {
            unquoted_tabs += 1;
        } else if c == ',' {
            unquoted_commas += 1;
        }
    }
    if unquoted_tabs > 0 && unquoted_tabs >= unquoted_commas {
        '\t'
    } else {
        ','
    }
}

/// 兼容 RFC 4180 双引号转义的轻量单行 CSV/TSV 拆分器，防止姓名或备注中含逗号导致后续列错位。
pub(crate) fn split_csv_row(line: &str, delim: char) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.trim().is_empty() {
            cur.clear();
            in_quotes = true;
        } else if c == delim {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn clean_external_token_str(raw_tok: &str) -> &str {
    raw_tok
        .trim()
        .trim_matches(|c: char| matches!(c, '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'))
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
}

fn extract_valid_username_token(raw_tok: &str, allow_bare_word: bool) -> Option<String> {
    const STOPWORDS: &[&str] = &[
        "username", "user_id", "userid", "id", "name", "phone", "status", "tag", "note",
        "source", "source_group", "activity", "premium", "updated_at", "created_at",
        "new", "contacted", "replied", "converted", "ignored", "member", "active_sender",
        "inbound_dm", "manual", "import", "inbox", "true", "false", "yes", "no", "online",
        "offline", "unknown",
    ];
    let s = clean_external_token_str(raw_tok);
    if s.is_empty() || s.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let s_lower = s.to_ascii_lowercase();
    let s_host = s_lower.split(['/', '?', '#']).next().unwrap_or("");
    let is_tg_subdomain = [".t.me", ".telegram.me", ".telegram.dog"]
        .iter()
        .any(|sfx| s_host.len() > sfx.len() && s_host.ends_with(sfx));
    let had_explicit_prefix = s.starts_with('@')
        || s_lower.starts_with("https://")
        || s_lower.starts_with("http://")
        || s_lower.starts_with("www.")
        || s_lower.starts_with("t.me/")
        || s_lower.starts_with("telegram.me/")
        || s_lower.starts_with("telegram.dog/")
        || s_lower.starts_with("tg://")
        || is_tg_subdomain;
    if !had_explicit_prefix && !allow_bare_word {
        return None;
    }
    let clean = normalize_telegram_username_input(s);
    let lower = clean.to_ascii_lowercase();
    if !had_explicit_prefix && STOPWORDS.contains(&lower.as_str()) {
        return None;
    }
    if clean.len() >= 4
        && clean.len() <= 32
        && clean.as_bytes()[0].is_ascii_alphabetic()
        && clean.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        Some(clean)
    } else {
        None
    }
}

/// 从外部粘贴或 CSV 文本中解析结构化直接线索（已含 `user_id`，免 RPC 入池并保留 CSV 用户名/姓名/手机号）
/// 以及需在线调用 `ResolveUsername` 的纯 `@username` 列表。
///
/// 当 CSV 行同时包含有效 `user_id` 与 `username` 时（例如本系统导出的 `lead-pool.csv`），
/// 直接以该 `user_id` 入库并保留其 `username` / `name` / `phone`，不再重复将其推入在线解析队列，
/// 彻底避免重导大份导出 CSV 时触发 50 个用户名在线解析上限或丢弃原有用户名。
pub(crate) fn parse_external_lead_records(raw: &str) -> (Vec<ParsedDirectLead>, Vec<String>) {
    let mut seen_ids: HashSet<i64> = HashSet::new();
    let mut direct_leads: Vec<ParsedDirectLead> = Vec::new();
    let mut seen_unames: HashSet<String> = HashSet::new();
    let mut usernames: Vec<String> = Vec::new();

    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    if let Some(first) = lines.first() {
        let delim = detect_lead_csv_delimiter(first);
        if first.contains(delim) {
            let cols: Vec<String> = split_csv_row(first, delim)
                .into_iter()
                .map(|c| {
                    c.trim()
                        .trim_start_matches('\u{feff}')
                        .trim_matches('"')
                        .to_ascii_lowercase()
                })
                .collect();
            let id_col = cols.iter().position(|c| c == "user_id" || c == "userid" || c == "id");
            let uname_col = cols.iter().position(|c| c == "username" || c == "handle" || c == "link");
            let name_col = cols.iter().position(|c| c == "name" || c == "full_name" || c == "nickname");
            let phone_col = cols.iter().position(|c| c == "phone" || c == "mobile");
            let source_group_col = cols.iter().position(|c| c == "source_group" || c == "group");
            let activity_col = cols
                .iter()
                .position(|c| c == "activity" || c == "last_seen" || c == "last_seen_label");
            let premium_col = cols.iter().position(|c| c == "premium" || c == "is_premium");
            let tag_col = cols.iter().position(|c| c == "tag" || c == "tags");
            let status_col = cols.iter().position(|c| c == "status" || c == "stage");
            let note_col = cols
                .iter()
                .position(|c| c == "note" || c == "remark" || c == "memo");
            let followup_col = cols.iter().position(|c| c == "follow_up_count");
            let last_contacted_col = cols.iter().position(|c| c == "last_contacted_at");
            let last_variant_col = cols.iter().position(|c| c == "last_variant");
            if id_col.is_some() || uname_col.is_some() {
                for line in lines.iter().skip(1) {
                    let cells = split_csv_row(line, delim);
                    let parsed_uid = id_col
                        .and_then(|ci| cells.get(ci))
                        .map(|v| clean_external_token_str(v))
                        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
                        .and_then(|s| s.parse::<i64>().ok())
                        .filter(|&uid| uid >= 10_000);
                    let parsed_uname = uname_col
                        .and_then(|cu| cells.get(cu))
                        .and_then(|v| extract_valid_username_token(v, true));
                    if let Some(uid) = parsed_uid {
                        if seen_ids.insert(uid) {
                            let uname = parsed_uname.unwrap_or_default();
                            let clean_name = name_col
                                .and_then(|cn| cells.get(cn))
                                .map(|s| clean_csv_cell_text(s, 120))
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| {
                                    if uname.is_empty() {
                                        format!("用户 {uid}")
                                    } else {
                                        format!("@{uname}")
                                    }
                                });
                            let clean_phone = phone_col
                                .and_then(|cp| cells.get(cp))
                                .map(|s| clean_csv_cell_text(s, 40))
                                .unwrap_or_default();
                            let source_group = source_group_col
                                .and_then(|ci| cells.get(ci))
                                .map(|s| clean_csv_cell_text(s, 120))
                                .unwrap_or_default();
                            let last_seen_label = activity_col
                                .and_then(|ci| cells.get(ci))
                                .map(|s| clean_csv_cell_text(s, 40))
                                .unwrap_or_default();
                            let is_premium = premium_col
                                .and_then(|ci| cells.get(ci))
                                .map(|s| {
                                    matches!(
                                        clean_external_token_str(s).to_ascii_lowercase().as_str(),
                                        "yes" | "true" | "1" | "是"
                                    )
                                })
                                .unwrap_or(false);
                            let tag: String = tag_col
                                .and_then(|ci| cells.get(ci))
                                .map(|s| {
                                    clean_csv_cell_text(s, 44)
                                        .trim_start_matches('#')
                                        .trim()
                                        .chars()
                                        .take(40)
                                        .collect()
                                })
                                .unwrap_or_default();
                            let status = status_col
                                .and_then(|ci| cells.get(ci))
                                .map(|s| clean_csv_cell_text(s, 24))
                                .filter(|s| !s.is_empty())
                                .and_then(|s| normalize_lead_status(&s).ok().map(String::from));
                            let note = note_col
                                .and_then(|ci| cells.get(ci))
                                .map(|s| clean_csv_cell_text(s, 400))
                                .unwrap_or_default();
                            let follow_up_count = followup_col
                                .and_then(|ci| cells.get(ci))
                                .and_then(|s| clean_external_token_str(s).parse::<u32>().ok())
                                .unwrap_or(0)
                                .min(999);
                            let last_contacted_at = last_contacted_col
                                .and_then(|ci| cells.get(ci))
                                .map(|s| clean_csv_cell_text(s, 32))
                                .unwrap_or_default();
                            let last_variant = last_variant_col
                                .and_then(|ci| cells.get(ci))
                                .map(|s| clean_csv_cell_text(s, 64))
                                .unwrap_or_default();
                            direct_leads.push(ParsedDirectLead {
                                user_id: uid,
                                username: uname,
                                name: clean_name,
                                phone: clean_phone,
                                source_group,
                                last_seen_label,
                                is_premium,
                                tag,
                                status,
                                note,
                                follow_up_count,
                                last_contacted_at,
                                last_variant,
                            });
                        }
                    } else if let Some(uname) = parsed_uname {
                        if seen_unames.insert(uname.to_ascii_lowercase()) {
                            usernames.push(uname);
                        }
                    }
                }
                return (direct_leads, usernames);
            }
        }
    }

    for token in raw.split(|c: char| matches!(c, '\n' | '\r' | ',' | '，' | ';' | '；' | '\t' | ' ')) {
        let s = clean_external_token_str(token);
        if s.is_empty() {
            continue;
        }
        if s.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(uid) = s.parse::<i64>() {
                if uid >= 10_000 && seen_ids.insert(uid) {
                    direct_leads.push(ParsedDirectLead {
                        user_id: uid,
                        name: format!("用户 {uid}"),
                        ..Default::default()
                    });
                }
            }
            continue;
        }
        if let Some(uname) = extract_valid_username_token(s, true) {
            if seen_unames.insert(uname.to_ascii_lowercase()) {
                usernames.push(uname);
            }
        }
    }
    (direct_leads, usernames)
}

/// 从外部粘贴或 CSV 文本中提取去重后的纯数字 `user_id` 与合法 Telegram 用户名（兼容旧版单元测试入口）。
#[cfg(test)]
pub(crate) fn parse_external_lead_tokens(raw: &str) -> (Vec<i64>, Vec<String>) {
    let mut seen_ids = HashSet::new();
    let mut ids = Vec::new();
    let mut seen_unames = HashSet::new();
    let mut usernames = Vec::new();

    let push_token = |raw_tok: &str,
                      allow_bare_word: bool,
                      seen_ids: &mut HashSet<i64>,
                      ids: &mut Vec<i64>,
                      seen_unames: &mut HashSet<String>,
                      usernames: &mut Vec<String>| {
        let s = clean_external_token_str(raw_tok);
        if s.is_empty() {
            return;
        }
        if s.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(uid) = s.parse::<i64>() {
                if uid >= 10_000 && seen_ids.insert(uid) {
                    ids.push(uid);
                }
            }
            return;
        }
        if let Some(clean) = extract_valid_username_token(s, allow_bare_word) {
            if seen_unames.insert(clean.to_ascii_lowercase()) {
                usernames.push(clean);
            }
        }
    };

    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    if let Some(first) = lines.first() {
        let delim = detect_lead_csv_delimiter(first);
        if first.contains(delim) {
            let cols: Vec<String> = split_csv_row(first, delim)
                .into_iter()
                .map(|c| {
                    c.trim()
                        .trim_start_matches('\u{feff}')
                        .trim_matches('"')
                        .to_ascii_lowercase()
                })
                .collect();
            let id_col = cols.iter().position(|c| c == "user_id" || c == "userid" || c == "id");
            let uname_col = cols.iter().position(|c| c == "username" || c == "handle" || c == "link");
            if id_col.is_some() || uname_col.is_some() {
                for line in lines.iter().skip(1) {
                    let cells = split_csv_row(line, delim);
                    if let Some(ci) = id_col {
                        if let Some(val) = cells.get(ci) {
                            push_token(val, false, &mut seen_ids, &mut ids, &mut seen_unames, &mut usernames);
                        }
                    }
                    if let Some(cu) = uname_col {
                        if let Some(val) = cells.get(cu) {
                            push_token(val, true, &mut seen_ids, &mut ids, &mut seen_unames, &mut usernames);
                        }
                    }
                }
                return (ids, usernames);
            }
        }
    }

    for token in raw.split(|c: char| matches!(c, '\n' | '\r' | ',' | '，' | ';' | '；' | '\t' | ' ')) {
        push_token(token, true, &mut seen_ids, &mut ids, &mut seen_unames, &mut usernames);
    }
    (ids, usernames)
}

/// 规范化 Telegram 返回或导入的手机号格式（与群采集 `scrape_group_leads` 对齐：非空纯数字统一补前导 `+`）。
pub(crate) fn normalize_lead_phone(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('+') {
        trimmed.to_string()
    } else if trimmed.chars().all(|c| c.is_ascii_digit()) {
        format!("+{trimmed}")
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Deserialize)]
pub struct ImportLeadPoolReq {
    pub text: String,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub status: Option<String>,
}

/// 批量导入外部客户名单（支持 `@username`、`t.me/xxx`、纯数字 `user_id` 及 CSV 文本）至 CRM 线索池。
pub async fn import_lead_pool(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ImportLeadPoolReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.text.len() > 2 * 1024 * 1024 {
        return Err(AppError::bad_request(
            "单次导入名单文本不能超过 2 MB，请分批导入。",
        ));
    }
    let (direct_leads, usernames) = parse_external_lead_records(&req.text);
    if direct_leads.is_empty() && usernames.is_empty() {
        return Err(AppError::bad_request(
            "未识别到有效的 @用户名、t.me 链接或用户 ID，请检查名单格式。",
        ));
    }
    if usernames.len() > 50 {
        return Err(AppError::bad_request(
            "单次在线解析 @用户名上限为 50 个（纯数字 ID 或含 user_id 列的 CSV 不受此限），请分批导入以免触发限频。",
        ));
    }
    if direct_leads.len() > 5000 {
        return Err(AppError::bad_request("单次最多导入 5000 条数字 ID 线索。"));
    }

    let status = match req.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => normalize_lead_status(s)?,
        None => "new",
    };
    let tag_clean: String = req
        .tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.tag.trim().is_empty() && tag_clean.is_empty() {
        return Err(AppError::bad_request(
            "导入线索分组标签无效（请勿仅包含 # 或控制字符；不打标签请留空）",
        ));
    }
    let note_clean: String = req
        .note
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(400)
        .collect::<String>()
        .trim()
        .to_string();
    let now = now_str();

    let mut entries: Vec<LeadPoolEntry> = Vec::new();
    let mut seen_uid: HashSet<i64> = HashSet::new();

    for dl in &direct_leads {
        if seen_uid.insert(dl.user_id) {
            entries.push(LeadPoolEntry {
                user_id: dl.user_id,
                username: dl.username.clone(),
                name: dl.name.clone(),
                phone: dl.phone.clone(),
                source_group: if dl.source_group.is_empty() {
                    "外部名单导入".into()
                } else {
                    dl.source_group.clone()
                },
                source: "import".into(),
                last_seen_label: if dl.last_seen_label.is_empty() {
                    "未知".into()
                } else {
                    dl.last_seen_label.clone()
                },
                is_premium: dl.is_premium,
                tag: if dl.tag.is_empty() {
                    tag_clean.clone()
                } else {
                    dl.tag.clone()
                },
                status: dl
                    .status
                    .clone()
                    .unwrap_or_else(|| status.to_string()),
                note: if dl.note.is_empty() {
                    note_clean.clone()
                } else {
                    dl.note.clone()
                },
                follow_up_count: dl.follow_up_count,
                last_contacted_at: dl.last_contacted_at.clone(),
                last_variant: dl.last_variant.clone(),
                created_at: now.clone(),
                updated_at: now.clone(),
            });
        }
    }

    let mut resolved_usernames = 0usize;
    let mut failed_usernames: Vec<String> = Vec::new();

    if !usernames.is_empty() {
        let probe_acc = if let Some(aid) = req.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let acc = state
                .storage
                .get_account(aid)?
                .ok_or_else(|| AppError::not_found("指定的解析账号不存在"))?;
            principal.ensure_account_access(&acc)?;
            acc
        } else {
            state
                .storage
                .list_accounts()?
                .into_iter()
                .find(|a| {
                    !matches!(a.status.as_str(), "登录失效" | "疑似冻结")
                        && principal.allows_account(a)
                })
                .ok_or_else(|| {
                    AppError::bad_request("解析 @用户名需要至少一个授权范围内的健康账号，请先导入可用账号。")
                })?
        };
        if matches!(probe_acc.status.as_str(), "登录失效" | "疑似冻结") {
            return Err(AppError::bad_request(
                "所选解析账号已登录失效或疑似冻结，请换一个健康账号。",
            ));
        }
        let settings = state.storage.get_settings()?;
        let lease = match state
            .history_pool
            .acquire_task_session(&probe_acc, &settings)
            .await
        {
            Ok(l) => l,
            Err(e) => {
                state
                    .tasks
                    .record_account_runtime_issue_from_note(&probe_acc.id, &e.to_string());
                return Err(e);
            }
        };
        let client = lease.client();

        let mut abort_resolve_reason: Option<String> = None;
        for (idx, uname) in usernames.iter().enumerate() {
            if state.shutdown_cancel.is_cancelled() && abort_resolve_reason.is_none() {
                abort_resolve_reason = Some("服务正在关闭，已中止后续解析".into());
            }
            if let Some(ref reason) = abort_resolve_reason {
                failed_usernames.push(format!("@{uname}（{reason}）"));
                continue;
            }
            if idx > 0 {
                let cancelled = tokio::select! {
                    biased;
                    _ = state.shutdown_cancel.cancelled() => true,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(350)) => false,
                };
                if cancelled {
                    let reason = "服务正在关闭，已中止后续解析".to_string();
                    abort_resolve_reason = Some(reason.clone());
                    failed_usernames.push(format!("@{uname}（{reason}）"));
                    continue;
                }
            }
            let resolve_res = tokio::select! {
                biased;
                _ = state.shutdown_cancel.cancelled() => None,
                r = tokio::time::timeout(
                    std::time::Duration::from_secs(12),
                    client.resolve_username(uname),
                ) => Some(r),
            };
            let Some(resolve_res) = resolve_res else {
                let reason = "服务正在关闭，已中止后续解析".to_string();
                abort_resolve_reason = Some(reason.clone());
                failed_usernames.push(format!("@{uname}（{reason}）"));
                continue;
            };
            match resolve_res {
                Ok(Ok(Some(grammers_client::peer::Peer::User(u)))) => {
                    if u.is_bot() {
                        failed_usernames.push(format!("@{uname}（目标为机器人账号，已跳过）"));
                        continue;
                    }
                    if u.deleted() {
                        failed_usernames.push(format!("@{uname}（目标账号已注销，已跳过）"));
                        continue;
                    }
                    if let Some(uid) = u.id().bare_id() {
                        if seen_uid.insert(uid) {
                            let full_name = u.full_name();
                            let display = if full_name.trim().is_empty() {
                                format!("@{uname}")
                            } else {
                                full_name
                            };
                            let actual_uname = u
                                .username()
                                .map(str::to_string)
                                .unwrap_or_else(|| uname.clone());
                            let phone = normalize_lead_phone(u.phone().unwrap_or_default());
                            let (is_premium, last_seen_label) = match &u.raw {
                                grammers_tl_types::enums::User::User(raw_u) => {
                                    let lbl = match &raw_u.status {
                                        Some(grammers_tl_types::enums::UserStatus::Online(_)) => "在线",
                                        Some(grammers_tl_types::enums::UserStatus::Recently(_)) => "近期活跃",
                                        Some(grammers_tl_types::enums::UserStatus::LastWeek(_)) => "一周内",
                                        Some(grammers_tl_types::enums::UserStatus::LastMonth(_)) => "一月内",
                                        Some(grammers_tl_types::enums::UserStatus::Offline(_)) => "离线",
                                        _ => "未知",
                                    };
                                    (raw_u.premium, lbl.to_string())
                                }
                                _ => (false, "未知".to_string()),
                            };
                            entries.push(LeadPoolEntry {
                                user_id: uid,
                                username: actual_uname,
                                name: display,
                                phone,
                                source_group: "外部名单导入".into(),
                                source: "import".into(),
                                last_seen_label,
                                is_premium,
                                tag: tag_clean.clone(),
                                status: status.to_string(),
                                note: note_clean.clone(),
                                follow_up_count: 0,
                                last_contacted_at: String::new(),
                                last_variant: String::new(),
                                created_at: now.clone(),
                                updated_at: now.clone(),
                            });
                            resolved_usernames += 1;
                        }
                    } else {
                        failed_usernames.push(format!("@{uname}（无效用户 ID）"));
                    }
                }
                Ok(Ok(Some(_))) => {
                    failed_usernames.push(format!("@{uname}（目标为群组/频道而非个人用户）"));
                }
                Ok(Ok(None)) => {
                    failed_usernames.push(format!("@{uname}（用户不存在）"));
                }
                Ok(Err(e)) => {
                    let msg = crate::error::safe_invocation_error(&e);
                    if crate::error::is_auth_invalid_error(&e)
                        || crate::error::is_account_frozen_error(&e)
                    {
                        lease.invalidate().await;
                        state
                            .tasks
                            .record_account_runtime_issue_from_note(&probe_acc.id, &msg);
                        abort_resolve_reason = Some("解析账号状态异常，已中止后续解析".into());
                    } else if let Some(wait) = crate::error::extract_wait_error(&e) {
                        let secs = match wait {
                            crate::error::WaitKind::FloodWait(s)
                            | crate::error::WaitKind::SlowModeWait(s) => s,
                        };
                        abort_resolve_reason =
                            Some(format!("触发平台限流（需等待 {secs}s），已中止后续解析"));
                    }
                    failed_usernames.push(format!("@{uname}（{msg}）"));
                }
                Err(_) => {
                    failed_usernames.push(format!("@{uname}（解析超时）"));
                }
            }
        }
    }

    let imported = if entries.is_empty() {
        0
    } else {
        let storage = state.storage.clone();
        tokio::task::spawn_blocking(move || storage.upsert_leads(&entries))
            .await
            .map_err(|e| AppError::internal(format!("导入外部线索线程异常: {e}")))??
    };
    let funnel = state.storage.lead_funnel_stats()?;
    state.tasks.append_audit_log(
        "-",
        "导入外部线索名单",
        "成功",
        &format!(
            "入池 {imported} 条（直接 ID {}，解析 @用户名 {}，失败 {}）",
            direct_leads.len(),
            resolved_usernames,
            failed_usernames.len()
        ),
        &principal.username,
    );
    if imported > 0 {
        crate::notify::emit_business_event_async(
            state.storage.clone(),
            "lead_created",
            json!({
                "source": "import",
                "count": imported,
                "tag": tag_clean,
                "operator": principal.username,
            }),
        );
    }
    Ok(Json(json!({
        "imported": imported,
        "direct_ids": direct_leads.len(),
        "resolved_usernames": resolved_usernames,
        "failed_usernames": failed_usernames,
        "total": funnel.total,
        "funnel": funnel,
    })))
}

pub(crate) fn normalize_lead_status(raw: &str) -> AppResult<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "new" => Ok("new"),
        "contacted" => Ok("contacted"),
        "replied" => Ok("replied"),
        "converted" => Ok("converted"),
        "ignored" => Ok("ignored"),
        _ => Err(AppError::bad_request(
            "无效的线索状态，支持：new / contacted / replied / converted / ignored",
        )),
    }
}

#[derive(Debug, Deserialize)]
pub struct UpdateLeadCrmReq {
    pub status: Option<String>,
    pub tag: Option<String>,
    pub note: Option<String>,
}

pub async fn update_lead_pool_item(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(user_id): Path<i64>,
    Json(req): Json<UpdateLeadCrmReq>,
) -> AppResult<Json<serde_json::Value>> {
    if user_id <= 0 {
        return Err(AppError::bad_request("无效的线索用户 ID"));
    }
    let status = match req.status.as_deref() {
        Some(s) => Some(normalize_lead_status(s)?),
        None => None,
    };
    let tag: Option<String> = match req.tag {
        Some(raw) => {
            let clean: String = raw
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect::<String>()
                .trim()
                .to_string();
            if !raw.trim().is_empty() && clean.is_empty() {
                return Err(AppError::bad_request(
                    "线索分组标签无效（请勿仅包含 # 或控制字符；如需清空标签请传空字符串 \"\"）",
                ));
            }
            Some(clean)
        }
        None => None,
    };
    let note: Option<String> = req.note.map(|s| {
        s.trim()
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(400)
            .collect::<String>()
            .trim()
            .to_string()
    });
    if status.is_none() && tag.is_none() && note.is_none() {
        return Err(AppError::bad_request("请至少指定一项要更新的 CRM 字段（状态 / 标签 / 备注）"));
    }
    let ok = state
        .storage
        .update_lead_crm(user_id, status, tag.as_deref(), note.as_deref())?;
    if !ok {
        return Err(AppError::not_found("线索记录不存在"));
    }
    let funnel = state.storage.lead_funnel_stats()?;
    state.tasks.append_audit_log(
        "-",
        "更新线索 CRM",
        "成功",
        &format!(
            "用户 {user_id}（状态={}，标签={}）",
            status.unwrap_or("不变"),
            tag.as_deref().unwrap_or("不变")
        ),
        &principal.username,
    );
    if let Some(st) = status {
        let _ = state.storage.append_lead_timeline_event(
            user_id,
            "status_changed",
            &format!("阶段更新为「{st}」"),
            note.as_deref().unwrap_or(""),
            &principal.username,
        );
        crate::notify::emit_business_event_async(
            state.storage.clone(),
            "lead_status_changed",
            json!({
                "user_id": user_id,
                "status": st,
                "tag": tag,
                "note": note,
                "operator": principal.username,
            }),
        );
    } else if let Some(ref nt) = note {
        if !nt.trim().is_empty() {
            let _ = state.storage.append_lead_timeline_event(
                user_id,
                "note_updated",
                "更新客户跟进备注",
                nt,
                &principal.username,
            );
        }
    } else if let Some(ref tg) = tag {
        let tag_title = if tg.is_empty() {
            "清空分组标签".to_string()
        } else {
            format!("标签变更为 #{tg}")
        };
        let _ = state.storage.append_lead_timeline_event(
            user_id,
            "tag_updated",
            &tag_title,
            "",
            &principal.username,
        );
    }
    Ok(Json(json!({ "ok": true, "funnel": funnel })))
}

/// 读取指定 CRM 线索的完整跟进时间线与当前意向度评分（`GET /api/direct/leads/{user_id}/timeline`）。
pub async fn list_lead_timeline_handler(
    State(state): State<AppState>,
    Path(user_id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    if user_id <= 0 {
        return Err(AppError::bad_request("无效的线索用户 ID"));
    }
    let storage = state.storage.clone();
    let res = tokio::task::spawn_blocking(move || -> AppResult<serde_json::Value> {
        let Some(lead) = storage.get_lead_by_user_id(user_id)? else {
            return Err(AppError::not_found("线索记录不存在"));
        };
        let events = storage.list_lead_timeline(user_id)?;
        let is_bl = storage.dedup_is_blacklisted(user_id).unwrap_or(false);
        let intent_score =
            crate::models::compute_lead_intent_score(&lead, events.len(), is_bl);
        Ok(json!({
            "user_id": user_id,
            "lead": lead,
            "intent_score": intent_score,
            "is_blacklisted": is_bl,
            "events": events,
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("加载线索时间线失败: {e}")))??;
    Ok(Json(res))
}

#[derive(Debug, Deserialize)]
pub struct AddLeadTimelineNoteReq {
    pub detail: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub sync_note: bool,
}

/// 手动为指定 CRM 线索追加一条跟进记录到时间线（`POST /api/direct/leads/{user_id}/timeline`）。
pub async fn add_lead_timeline_note_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(user_id): Path<i64>,
    Json(req): Json<AddLeadTimelineNoteReq>,
) -> AppResult<Json<serde_json::Value>> {
    if user_id <= 0 {
        return Err(AppError::bad_request("无效的线索用户 ID"));
    }
    let detail: String = req
        .detail
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(360)
        .collect::<String>()
        .trim()
        .to_string();
    if detail.is_empty() {
        return Err(AppError::bad_request("请输入跟进记录内容"));
    }
    if state.storage.get_lead_by_user_id(user_id)?.is_none() {
        return Err(AppError::not_found("线索记录不存在"));
    }
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("人工跟进记录");
    let ev = state.storage.append_lead_timeline_event(
        user_id,
        "note_updated",
        title,
        &detail,
        &principal.username,
    )?;
    if req.sync_note {
        let _ = state
            .storage
            .update_lead_crm(user_id, None, None, Some(&detail));
    }
    Ok(Json(json!({
        "ok": true,
        "event": ev,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchUpdateLeadCrmReq {
    pub user_ids: Vec<i64>,
    pub status: Option<String>,
    pub tag: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    /// `"append"`（默认，用 ` | ` 追加去重）| `"replace"`（覆盖，空串可清空原备注）
    #[serde(default)]
    pub note_mode: Option<String>,
}

pub async fn batch_update_lead_pool(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchUpdateLeadCrmReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.user_ids.len() > 20_000 {
        return Err(AppError::bad_request("单次批量更新最多支持 20000 条线索"));
    }
    let mut seen_uid = HashSet::new();
    let clean_user_ids: Vec<i64> = req
        .user_ids
        .into_iter()
        .filter(|&uid| uid > 0 && seen_uid.insert(uid))
        .collect();
    if clean_user_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要更新的有效线索"));
    }
    let status = match req.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(normalize_lead_status(s)?),
        None => None,
    };
    let tag: Option<String> = match req.tag {
        Some(raw) => {
            let clean: String = raw
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect::<String>()
                .trim()
                .to_string();
            if !raw.trim().is_empty() && clean.is_empty() {
                return Err(AppError::bad_request(
                    "线索分组标签无效（请勿仅包含 # 或控制字符；如需清空标签请传空字符串 \"\"）",
                ));
            }
            Some(clean)
        }
        None => None,
    };
    let note_mode = match req
        .note_mode
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("append") => "append".to_string(),
        Some("replace") => "replace".to_string(),
        Some(other) => {
            return Err(AppError::bad_request(format!(
                "无效的批量备注模式「{other}」，仅支持 append 或 replace"
            )));
        }
    };
    let note: Option<String> = req.note.map(|s| {
        s.trim()
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(500)
            .collect::<String>()
            .trim()
            .to_string()
    });
    let apply_note = match note.as_deref() {
        Some(n) => note_mode == "replace" || !n.is_empty(),
        None => false,
    };
    if status.is_none() && tag.is_none() && !apply_note {
        return Err(AppError::bad_request(
            "请至少指定新的跟进状态、分组标签或批量备注",
        ));
    }
    let storage = state.storage.clone();
    let user_ids_for_db = clean_user_ids.clone();
    let tag_for_db = tag.clone();
    let note_for_db = if apply_note { note.clone() } else { None };
    let note_mode_for_db = note_mode.clone();
    let (updated, funnel) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let updated = storage.batch_update_leads_crm_with_note(
            &user_ids_for_db,
            status,
            tag_for_db.as_deref(),
            note_for_db.as_deref(),
            &note_mode_for_db,
        )?;
        let funnel = storage.lead_funnel_stats()?;
        Ok((updated, funnel))
    })
    .await
    .map_err(|e| AppError::internal(format!("批量更新线索池线程异常: {e}")))??;
    if updated > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量更新线索 CRM",
            "成功",
            &format!(
                "更新 {} 条线索（状态={}，标签={}，备注={}）",
                updated,
                status.unwrap_or("不变"),
                tag.as_deref().unwrap_or("不变"),
                if apply_note {
                    if note_mode == "replace" {
                        "覆盖更新"
                    } else {
                        "追加更新"
                    }
                } else {
                    "不变"
                }
            ),
            &principal.username,
        );
        if let Some(st) = status {
            crate::notify::emit_business_event_async(
                state.storage.clone(),
                "lead_status_changed",
                json!({
                    "batch": true,
                    "count": updated,
                    "user_ids": clean_user_ids.iter().take(200).copied().collect::<Vec<_>>(),
                    "status": st,
                    "tag": tag,
                    "operator": principal.username,
                }),
            );
        }
    }
    Ok(Json(json!({ "updated": updated, "funnel": funnel })))
}

#[derive(Debug, Deserialize)]
pub struct DeleteLeadPoolReq {
    pub user_ids: Vec<i64>,
}

pub async fn delete_lead_pool(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<DeleteLeadPoolReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "标签隔离账号无权删除全局 CRM 线索池记录，请联系超级管理员或全局运营操作",
        ));
    }
    if req.user_ids.len() > 20_000 {
        return Err(AppError::bad_request("单次批量删除最多支持 20000 条线索"));
    }
    let mut seen_uid = HashSet::new();
    let ids: Vec<i64> = req
        .user_ids
        .into_iter()
        .filter(|&uid| uid > 0 && seen_uid.insert(uid))
        .collect();
    if ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要移除的有效线索"));
    }
    let storage = state.storage.clone();
    let (removed, total) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let removed = storage.delete_leads(&ids)?;
        let total = storage.count_leads()?;
        Ok((removed, total))
    })
    .await
    .map_err(|e| AppError::internal(format!("删除线索池记录线程异常: {e}")))??;
    if removed > 0 {
        state.tasks.append_audit_log(
            "-",
            "移除线索池记录",
            "成功",
            &format!("已移除 {removed} 条线索（剩余 {total} 条）"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "removed": removed, "total": total })))
}

#[derive(Debug, Deserialize)]
pub struct LeadPoolHygieneReq {
    #[serde(default = "default_hygiene_true")]
    pub dry_run: bool,
    #[serde(default = "default_hygiene_true")]
    pub merge_duplicates: bool,
    #[serde(default = "default_hygiene_true")]
    pub sync_blacklisted: bool,
    #[serde(default)]
    pub archive_exhausted: bool,
    #[serde(default = "default_hygiene_min_followups")]
    pub exhausted_min_followups: u32,
    #[serde(default = "default_hygiene_stale_days")]
    pub exhausted_stale_days: u32,
}

fn default_hygiene_true() -> bool {
    true
}
fn default_hygiene_min_followups() -> u32 {
    3
}
fn default_hygiene_stale_days() -> u32 {
    30
}

fn lead_stage_priority(status: &str) -> u8 {
    match status {
        "converted" => 4,
        "replied" => 3,
        "contacted" => 2,
        "new" => 1,
        _ => 0,
    }
}

/// 纯业务执行器：对 CRM 线索库进行干跑体检或一键治理：
/// 1) 识别并智能合并相同 `@username` 的重复线索（优先保留正数真实 ID 与更高转化阶段，合并标签/备注/跟进次数并迁移完整时间轴）；
/// 2) 对齐全局私信黑名单用户至 `ignored` 状态；
/// 3) 可选将「高追单次数仍长期未回复」的冷线索归档为 `ignored`，保持漏斗转化率真实准确。
pub(crate) fn run_lead_pool_hygiene(
    storage: &crate::storage::Storage,
    req: &LeadPoolHygieneReq,
    actor: &str,
    now_dt: chrono::NaiveDateTime,
) -> AppResult<serde_json::Value> {
    let entries = storage.list_leads(None, None, None, 50_000)?;
    let total_scanned = entries.len();
    let min_fu = req.exhausted_min_followups.clamp(1, 20);
    let stale_days = req.exhausted_stale_days.clamp(1, 365);
    let cutoff = now_dt - chrono::Duration::days(i64::from(stale_days));
    let now_s = now_dt.format("%Y-%m-%d %H:%M:%S").to_string();

    // 1. 按归一化 @username 聚类检测重复线索
    let mut by_uname: std::collections::HashMap<String, Vec<usize>> = std::collections::HashMap::new();
    for (idx, e) in entries.iter().enumerate() {
        let u = e.username.trim().trim_start_matches('@').to_ascii_lowercase();
        if !u.is_empty() {
            by_uname.entry(u).or_default().push(idx);
        }
    }

    let mut dup_groups_count = 0usize;
    let mut dup_extra_rows = 0usize;
    let mut dup_samples: Vec<serde_json::Value> = Vec::new();
    let mut loser_ids: HashSet<i64> = HashSet::new();
    let mut merged_winners: Vec<LeadPoolEntry> = Vec::new();
    let mut timeline_migrations: std::collections::HashMap<i64, Vec<crate::models::LeadTimelineEvent>> =
        std::collections::HashMap::new();

    let mut sorted_unames: Vec<String> = by_uname
        .iter()
        .filter(|(_, idxs)| idxs.len() >= 2)
        .map(|(u, _)| u.clone())
        .collect();
    sorted_unames.sort();

    for uname in sorted_unames {
        let idxs = &by_uname[&uname];
        dup_groups_count += 1;
        dup_extra_rows += idxs.len().saturating_sub(1);
        let mut group: Vec<LeadPoolEntry> = idxs.iter().map(|&i| entries[i].clone()).collect();
        // 优先保留：真实正数 user_id > 更高跟进阶段 > 最近更新时间 > 更多追单次数 > 更小 user_id
        group.sort_by(|a, b| {
            (b.user_id > 0)
                .cmp(&(a.user_id > 0))
                .then_with(|| lead_stage_priority(&b.status).cmp(&lead_stage_priority(&a.status)))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| b.follow_up_count.cmp(&a.follow_up_count))
                .then_with(|| a.user_id.cmp(&b.user_id))
        });
        let mut winner = group.remove(0);
        let group_losers: Vec<i64> = group.iter().map(|x| x.user_id).collect();
        if dup_samples.len() < 15 {
            dup_samples.push(json!({
                "username": uname,
                "winner_id": winner.user_id,
                "winner_status": winner.status,
                "loser_ids": group_losers,
                "count": group.len() + 1,
            }));
        }
        for loser in &group {
            loser_ids.insert(loser.user_id);
        }
        if !req.dry_run && req.merge_duplicates {
            let mut note_parts: Vec<String> = Vec::new();
            if !winner.note.trim().is_empty() {
                note_parts.push(winner.note.trim().to_string());
            }
            for loser in &group {
                if winner.phone.trim().is_empty() && !loser.phone.trim().is_empty() {
                    winner.phone = loser.phone.clone();
                }
                if winner.name.trim().is_empty() && !loser.name.trim().is_empty() {
                    winner.name = loser.name.clone();
                }
                if winner.tag.trim().is_empty() && !loser.tag.trim().is_empty() {
                    winner.tag = loser.tag.clone();
                }
                if winner.source_group.trim().is_empty() && !loser.source_group.trim().is_empty() {
                    winner.source_group = loser.source_group.clone();
                }
                if winner.last_variant.trim().is_empty() && !loser.last_variant.trim().is_empty() {
                    winner.last_variant = loser.last_variant.clone();
                }
                winner.is_premium |= loser.is_premium;
                winner.follow_up_count = winner.follow_up_count.saturating_add(loser.follow_up_count);
                if loser.last_contacted_at > winner.last_contacted_at {
                    winner.last_contacted_at = loser.last_contacted_at.clone();
                }
                let ln = loser.note.trim();
                if !ln.is_empty() && !note_parts.iter().any(|p| p == ln) {
                    note_parts.push(ln.to_string());
                }
                if let Ok(evs) = storage.list_lead_timeline(loser.user_id) {
                    if !evs.is_empty() {
                        let bucket = timeline_migrations.entry(winner.user_id).or_default();
                        for mut ev in evs {
                            ev.user_id = winner.user_id;
                            bucket.push(ev);
                        }
                    }
                }
            }
            if !note_parts.is_empty() {
                winner.note = note_parts.join(" | ").chars().take(500).collect();
            }
            winner.updated_at = now_s.clone();
            merged_winners.push(winner);
        }
    }

    // 2. 在幸存线索上检测黑名单未对齐项与高追沉默冷线索
    let mut effective_leads: Vec<LeadPoolEntry> = if !req.dry_run && req.merge_duplicates {
        let winner_map: std::collections::HashMap<i64, LeadPoolEntry> = merged_winners
            .iter()
            .map(|w| (w.user_id, w.clone()))
            .collect();
        entries
            .iter()
            .filter(|e| !loser_ids.contains(&e.user_id))
            .map(|e| winner_map.get(&e.user_id).cloned().unwrap_or_else(|| e.clone()))
            .collect()
    } else {
        entries
            .iter()
            .filter(|e| !loser_ids.contains(&e.user_id))
            .cloned()
            .collect()
    };

    let surv_ids: Vec<i64> = effective_leads.iter().map(|e| e.user_id).collect();
    let dedup_map = if !surv_ids.is_empty() {
        storage.dedup_lookup_statuses(&surv_ids).unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };

    let mut blacklisted_unsynced_ids: Vec<i64> = Vec::new();
    let mut exhausted_cold_ids: Vec<i64> = Vec::new();
    for e in &mut effective_leads {
        let is_bl = dedup_map.get(&e.user_id).map(String::as_str) == Some("blacklist");
        if is_bl && e.status != "ignored" {
            blacklisted_unsynced_ids.push(e.user_id);
            continue;
        }
        if e.status == "contacted" && e.follow_up_count >= min_fu {
            let ts_raw = if !e.last_contacted_at.trim().is_empty() {
                e.last_contacted_at.trim()
            } else {
                e.updated_at.trim()
            };
            let parsed = chrono::NaiveDateTime::parse_from_str(ts_raw, "%Y-%m-%d %H:%M:%S")
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(ts_raw, "%Y-%m-%d %H:%M"))
                .ok();
            if parsed.is_some_and(|dt| dt <= cutoff) {
                exhausted_cold_ids.push(e.user_id);
            }
        }
    }

    let mut merged_rows = 0usize;
    let mut synced_blacklisted = 0usize;
    let mut archived_exhausted = 0usize;

    if !req.dry_run {
        if req.merge_duplicates && !loser_ids.is_empty() {
            if !merged_winners.is_empty() {
                storage.upsert_leads(&merged_winners)?;
            }
            if !timeline_migrations.is_empty() {
                let _ = storage.merge_lead_timeline_map(timeline_migrations);
            }
            for w in &merged_winners {
                let _ = storage.append_lead_timeline_event(
                    w.user_id,
                    "status",
                    "线索库智能去重合并",
                    &format!("合并同 @{} 重复线索档案并保留完整历史轨迹", w.username.trim_start_matches('@')),
                    actor,
                );
            }
            let del_vec: Vec<i64> = loser_ids.iter().copied().collect();
            merged_rows = storage.delete_leads(&del_vec)?;
        }
        if req.sync_blacklisted && !blacklisted_unsynced_ids.is_empty() {
            let bl_set: HashSet<i64> = blacklisted_unsynced_ids.iter().copied().collect();
            let updates: Vec<LeadPoolEntry> = effective_leads
                .iter()
                .filter(|e| bl_set.contains(&e.user_id))
                .cloned()
                .map(|mut e| {
                    e.status = "ignored".to_string();
                    e.updated_at = now_s.clone();
                    e
                })
                .collect();
            if !updates.is_empty() {
                storage.upsert_leads(&updates)?;
                synced_blacklisted = updates.len();
                if updates.len() <= 50 {
                    for u in &updates {
                        let _ = storage.append_lead_timeline_event(
                            u.user_id,
                            "status",
                            "黑名单状态自动对齐",
                            "该用户已位于全局私信黑名单，线索库体检自动归档为已忽略",
                            actor,
                        );
                    }
                }
            }
        }
        if req.archive_exhausted && !exhausted_cold_ids.is_empty() {
            let ex_set: HashSet<i64> = exhausted_cold_ids.iter().copied().collect();
            let updates: Vec<LeadPoolEntry> = effective_leads
                .iter()
                .filter(|e| ex_set.contains(&e.user_id))
                .cloned()
                .map(|mut e| {
                    e.status = "ignored".to_string();
                    e.updated_at = now_s.clone();
                    e
                })
                .collect();
            if !updates.is_empty() {
                storage.upsert_leads(&updates)?;
                archived_exhausted = updates.len();
            }
        }
    }

    let total_after = storage.count_leads().unwrap_or(total_scanned);
    Ok(json!({
        "ok": true,
        "dry_run": req.dry_run,
        "total_scanned": total_scanned,
        "duplicate_groups_count": dup_groups_count,
        "duplicate_extra_rows": dup_extra_rows,
        "duplicate_samples": dup_samples,
        "blacklisted_unsynced_count": blacklisted_unsynced_ids.len(),
        "exhausted_cold_count": exhausted_cold_ids.len(),
        "exhausted_min_followups": min_fu,
        "exhausted_stale_days": stale_days,
        "merged_rows": merged_rows,
        "synced_blacklisted": synced_blacklisted,
        "archived_exhausted": archived_exhausted,
        "total_after": total_after,
    }))
}

/// CRM 线索库智能体检与一键去重/黑名单对齐/冷线索归档治理接口（`POST /api/direct/leads/hygiene`）。
pub async fn lead_pool_hygiene_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<LeadPoolHygieneReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "标签隔离账号无权对全局 CRM 线索库执行批量体检与去重治理",
        ));
    }
    let storage = state.storage.clone();
    let actor = principal.username.clone();
    let dry_run = req.dry_run;
    let report = tokio::task::spawn_blocking(move || {
        run_lead_pool_hygiene(&storage, &req, &actor, chrono::Local::now().naive_local())
    })
    .await
    .map_err(|e| AppError::internal(format!("线索库体检治理线程异常: {e}")))??;

    if !dry_run {
        let m = report["merged_rows"].as_u64().unwrap_or(0);
        let b = report["synced_blacklisted"].as_u64().unwrap_or(0);
        let a = report["archived_exhausted"].as_u64().unwrap_or(0);
        if m > 0 || b > 0 || a > 0 {
            state.tasks.append_audit_log(
                "-",
                "CRM线索库智能治理",
                "成功",
                &format!("合并重复冗余 {m} 条、对齐黑名单 {b} 条、归档高追沉默冷线索 {a} 条"),
                &principal.username,
            );
        }
    }
    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
pub struct TestDirectKeywordsReq {
    pub sample_text: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
}

/// 关键词/正则监控规则在线命中试测器：使用与后台任务完全一致的 Rust `KeywordMatcher`（含正则 DFA 上限与排除词拦截诊断）。
pub async fn test_direct_keywords(
    Json(req): Json<TestDirectKeywordsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.keywords.len() > 200 {
        return Err(AppError::bad_request("触发关键词单次最多测试 200 条。"));
    }
    if req.exclude_keywords.len() > 200 {
        return Err(AppError::bad_request("排除关键词单次最多测试 200 条。"));
    }
    if req.sample_text.chars().count() > 32_768 {
        return Err(AppError::bad_request("测试示例文本不能超过 32768 字符。"));
    }
    let opts = WatchOptions {
        history_limit: Some(0),
        keywords: req.keywords,
        exclude_keywords: req.exclude_keywords,
        match_mode: req.match_mode,
    };
    let matcher = match KeywordMatcher::build(&opts) {
        Ok(m) => m,
        Err(e) => {
            return Ok(Json(json!({
                "valid": false,
                "error": e.to_string(),
                "matched": false,
                "matched_keyword": "",
                "blocked_by_exclude": "",
            })));
        }
    };
    let trimmed = req.sample_text.trim();
    let lower = trimmed.to_lowercase();
    if !trimmed.is_empty() {
        if let Some(ex) = matcher
            .exclude_plain
            .iter()
            .find(|ex| lower.contains(ex.as_str()))
        {
            return Ok(Json(json!({
                "valid": true,
                "error": null,
                "matched": false,
                "matched_keyword": "",
                "blocked_by_exclude": ex,
            })));
        }
    }
    let hit = matcher.find_matched_keyword(trimmed);
    Ok(Json(json!({
        "valid": true,
        "error": null,
        "matched": hit.is_some(),
        "matched_keyword": hit.unwrap_or_default(),
        "blocked_by_exclude": "",
    })))
}

pub async fn clear_lead_pool(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下的子账号不可清空全局 CRM 线索池，请仅勾选并移除单条线索",
        ));
    }
    let cleared = state.storage.clear_leads()?;
    state.tasks.append_audit_log(
        "-",
        "清空本地线索池",
        "成功",
        &format!("已清空 {cleared} 条线索记录"),
        &principal.username,
    );
    Ok(Json(json!({ "cleared": cleared })))
}

#[derive(Debug, Deserialize)]
pub struct ManageLeadTagReq {
    /// `"rename"`（改名或合并到已有线索标签）| `"delete"`（全库清空该标签，保留线索记录本身）
    pub action: String,
    pub from_tag: String,
    #[serde(default)]
    pub to_tag: String,
    /// 改名/合并时是否同步改写自动回复规则的 `auto_lead_tag` 与定时沉默追单计划的 `tag_filter`
    #[serde(default = "default_true_direct")]
    pub sync_references: bool,
}

/// 纯函数辅助：同步改写（或统计残余引用）拉群账号角色的 CRM 线索标签筛选（`invite_lead_tag`）及拉群成功自动打标（`invite_mark_lead_tag`）。
pub(crate) fn sync_or_count_lead_tag_in_roles(
    storage: &crate::storage::Storage,
    from_tag: &str,
    to_tag: Option<&str>,
    now: &str,
) -> AppResult<(usize, usize)> {
    let mut updated_roles = 0usize;
    let mut remaining_role_refs = 0usize;
    for mut role in storage.list_account_roles()? {
        let cur_filter = role.invite_lead_tag.trim().trim_start_matches('#').trim();
        let cur_mark = role.invite_mark_lead_tag.trim().trim_start_matches('#').trim();
        let match_filter = !cur_filter.is_empty() && cur_filter.eq_ignore_ascii_case(from_tag);
        let match_mark = !cur_mark.is_empty() && cur_mark.eq_ignore_ascii_case(from_tag);
        if !match_filter && !match_mark {
            continue;
        }
        if let Some(to) = to_tag {
            let mut changed = false;
            if match_filter && role.invite_lead_tag.trim() != to {
                role.invite_lead_tag = to.to_string();
                changed = true;
            }
            if match_mark && role.invite_mark_lead_tag.trim() != to {
                role.invite_mark_lead_tag = to.to_string();
                changed = true;
            }
            if changed {
                role.updated_at = now.to_string();
                storage.upsert_account_role(&role)?;
                updated_roles += 1;
            }
        } else {
            remaining_role_refs += 1;
        }
    }
    Ok((updated_roles, remaining_role_refs))
}

/// CRM 线索池全库标签治理：支持跨全表（不限分页条数）一键重命名、合并重复标签或移除过期标签，
/// 并可选同步联动自动回复入池标签、定时沉默追单筛选条件与拉群账号角色线索池标签。
pub async fn manage_lead_pool_tag(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ManageLeadTagReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下的子账号不可批量治理全局 CRM 线索池标签",
        ));
    }
    let action = match req.action.trim().to_ascii_lowercase().as_str() {
        "rename" | "merge" => "rename".to_string(),
        "delete" | "remove" => "delete".to_string(),
        _ => {
            return Err(AppError::bad_request(
                "不支持的线索标签治理操作，请使用 rename 或 delete",
            ));
        }
    };
    let clean_tag = |raw: &str| -> String {
        raw.trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect::<String>()
            .trim()
            .to_string()
    };
    let from_clean = clean_tag(&req.from_tag);
    if from_clean.is_empty() {
        return Err(AppError::bad_request("请指定要操作的原线索标签"));
    }
    let to_clean = if action == "rename" {
        let t = clean_tag(&req.to_tag);
        if t.is_empty() {
            return Err(AppError::bad_request("请输入改名或合并后的目标线索标签"));
        }
        if t == from_clean {
            return Err(AppError::bad_request("目标线索标签与原标签完全相同，无需修改"));
        }
        t
    } else {
        String::new()
    };

    let sync_refs = action == "rename" && req.sync_references;
    let storage = state.storage.clone();
    let from_b = from_clean.clone();
    let to_b = to_clean.clone();

    let (
        updated_leads,
        updated_rules,
        updated_schedules,
        updated_roles,
        remaining_rule_refs,
        remaining_schedule_refs,
        remaining_role_refs,
        tag_counts,
    ) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let updated_leads = storage.rewrite_lead_tag(&from_b, &to_b)?;
        let now = now_str();
        let mut updated_rules = 0usize;
        let mut updated_schedules = 0usize;
        let mut remaining_rule_refs = 0usize;
        let mut remaining_schedule_refs = 0usize;

        if sync_refs {
            for mut rule in storage.list_auto_reply_rules()? {
                let cur = rule.auto_lead_tag.trim().trim_start_matches('#').trim();
                if !cur.is_empty()
                    && cur.eq_ignore_ascii_case(&from_b)
                    && rule.auto_lead_tag.trim() != to_b
                {
                    rule.auto_lead_tag = to_b.clone();
                    rule.updated_at = now.clone();
                    storage.upsert_auto_reply_rule(&rule)?;
                    updated_rules += 1;
                }
            }
            for mut job in storage.list_scheduled_jobs()? {
                if job.job_type != "lead_followup" {
                    continue;
                }
                let matched = job
                    .payload
                    .get("tag_filter")
                    .and_then(|v| v.as_str())
                    .map(|s| {
                        let cur = s.trim().trim_start_matches('#').trim();
                        !cur.is_empty()
                            && cur.eq_ignore_ascii_case(&from_b)
                            && s.trim() != to_b
                    })
                    .unwrap_or(false);
                if matched {
                    if let Some(obj) = job.payload.as_object_mut() {
                        obj.insert(
                            "tag_filter".to_string(),
                            serde_json::Value::String(to_b.clone()),
                        );
                        job.updated_at = now.clone();
                        storage.upsert_scheduled_job(&job)?;
                        updated_schedules += 1;
                    }
                }
            }
        } else {
            for rule in storage.list_auto_reply_rules()? {
                let cur = rule.auto_lead_tag.trim().trim_start_matches('#').trim();
                if !cur.is_empty() && cur.eq_ignore_ascii_case(&from_b) {
                    remaining_rule_refs += 1;
                }
            }
            for job in storage.list_scheduled_jobs()? {
                if job.job_type != "lead_followup" {
                    continue;
                }
                let matched = job
                    .payload
                    .get("tag_filter")
                    .and_then(|v| v.as_str())
                    .map(|s| {
                        let cur = s.trim().trim_start_matches('#').trim();
                        !cur.is_empty() && cur.eq_ignore_ascii_case(&from_b)
                    })
                    .unwrap_or(false);
                if matched {
                    remaining_schedule_refs += 1;
                }
            }
        }

        let (updated_roles, remaining_role_refs) = sync_or_count_lead_tag_in_roles(
            &storage,
            &from_b,
            if sync_refs { Some(to_b.as_str()) } else { None },
            &now,
        )?;

        let tag_counts = storage.list_lead_tag_counts()?;
        Ok((
            updated_leads,
            updated_rules,
            updated_schedules,
            updated_roles,
            remaining_rule_refs,
            remaining_schedule_refs,
            remaining_role_refs,
            tag_counts,
        ))
    })
    .await
    .map_err(|e| AppError::internal(format!("线索标签治理线程异常: {e}")))??;

    if updated_leads > 0 || updated_rules > 0 || updated_schedules > 0 || updated_roles > 0 {
        let (op_label, detail) = if action == "rename" {
            let mut extras = Vec::new();
            if updated_rules > 0 {
                extras.push(format!("{updated_rules} 条自动回复规则"));
            }
            if updated_schedules > 0 {
                extras.push(format!("{updated_schedules} 条定时追单计划"));
            }
            if updated_roles > 0 {
                extras.push(format!("{updated_roles} 套拉群账号角色"));
            }
            let extra_str = if extras.is_empty() {
                String::new()
            } else {
                format!("（同步更新 {}）", extras.join("、"))
            };
            (
                "全局线索标签改名/合并",
                format!("#{from_clean} → #{to_clean}，更新 {updated_leads} 条线索{extra_str}"),
            )
        } else {
            (
                "全局清空线索标签",
                format!("已从 {updated_leads} 条线索移除标签 #{from_clean}"),
            )
        };
        state.tasks.append_audit_log(
            "-",
            op_label,
            "成功",
            &detail,
            &principal.username,
        );
    }

    let tag_counts_json: Vec<serde_json::Value> = tag_counts
        .into_iter()
        .map(|(tag, count)| json!({ "tag": tag, "count": count }))
        .collect();
    Ok(Json(json!({
        "action": action,
        "from_tag": from_clean,
        "to_tag": to_clean,
        "updated_leads": updated_leads,
        "updated_rules": updated_rules,
        "updated_schedules": updated_schedules,
        "updated_roles": updated_roles,
        "remaining_rule_refs": remaining_rule_refs,
        "remaining_schedule_refs": remaining_schedule_refs,
        "remaining_role_refs": remaining_role_refs,
        "tag_counts": tag_counts_json,
    })))
}

pub(crate) fn csv_escape_cell(raw: &str) -> String {
    let mut s = raw.replace(['\r', '\n'], " ");
    if matches!(
        s.trim_start_matches(|c: char| c.is_whitespace() && c != '\t')
            .as_bytes()
            .first(),
        Some(b'=' | b'+' | b'-' | b'@' | b'\t')
    ) {
        s.insert(0, '\'');
    }
    if s.contains(',') || s.contains('"') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

pub async fn export_lead_pool_csv(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(mut q): Query<LeadPoolQuery>,
) -> AppResult<impl IntoResponse> {
    // 导出固定按 50,000 硬上限评估截断状态，忽略前端查询携带的列表分页 limit 参数，防止 X-Truncated 失真
    q.limit = None;
    let storage = state.storage.clone();
    let (csv, exported_count, truncated) =
        tokio::task::spawn_blocking(move || -> AppResult<(String, usize, bool)> {
            let mut rows = filter_lead_pool_entries(&storage, &q, 50_001)?;
            let truncated = rows.len() > 50_000;
            if truncated {
                rows.truncate(50_000);
            }
            let count = rows.len();
            let tl_counts = storage.lead_timeline_counts();
            let ids: Vec<i64> = rows.iter().map(|r| r.user_id).collect();
            let dedup_map = if !ids.is_empty() {
                storage.dedup_lookup_statuses(&ids).unwrap_or_default()
            } else {
                std::collections::HashMap::new()
            };
            let mut out = String::from("\u{feff}user_id,username,name,phone,source_group,source,activity,premium,tag,status,follow_up_count,last_contacted_at,last_variant,note,updated_at,intent_score,timeline_count\n");
            for r in rows {
                let tl_cnt = tl_counts.get(&r.user_id).copied().unwrap_or(0);
                let is_bl = dedup_map
                    .get(&r.user_id)
                    .is_some_and(|s| s == "blacklist");
                let sc = crate::models::compute_lead_intent_score(&r, tl_cnt, is_bl);
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
                    r.user_id,
                    csv_escape_cell(&r.username),
                    csv_escape_cell(&r.name),
                    csv_escape_cell(&r.phone),
                    csv_escape_cell(&r.source_group),
                    csv_escape_cell(&r.source),
                    csv_escape_cell(&r.last_seen_label),
                    if r.is_premium { "yes" } else { "no" },
                    csv_escape_cell(&r.tag),
                    csv_escape_cell(&r.status),
                    r.follow_up_count,
                    csv_escape_cell(&r.last_contacted_at),
                    csv_escape_cell(&r.last_variant),
                    csv_escape_cell(&r.note),
                    csv_escape_cell(&r.updated_at),
                    sc,
                    tl_cnt,
                ));
            }
            Ok((out, count, truncated))
        })
        .await
        .map_err(|e| AppError::internal(format!("导出线索池 CSV 线程异常: {e}")))??;
    state.tasks.append_audit_log(
        "-",
        "导出线索池 CSV",
        "成功",
        &format!(
            "共导出 {exported_count} 条线索记录{}",
            if truncated { "（已达 50000 条单次导出上限）" } else { "" }
        ),
        &principal.username,
    );
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"lead-pool.csv\"".to_string(),
            ),
            (
                header::HeaderName::from_static("x-exported-count"),
                exported_count.to_string(),
            ),
            (
                header::HeaderName::from_static("x-truncated"),
                if truncated { "true" } else { "false" }.to_string(),
            ),
        ],
        csv,
    ))
}

// ---------- 私聊关键词自动回复规则 & 任务 ----------

#[derive(Debug, serde::Serialize)]
pub struct AutoReplyRuleWithStats {
    #[serde(flatten)]
    pub rule: AutoReplyRule,
    pub hit_count: u64,
    pub ai_hit_count: u64,
    pub group_hit_count: u64,
    pub last_hit_at: String,
}

/// 判断一条自动回复规则是否对当前主体可见：
/// - 全局主体可见全部规则；
/// - 标签隔离主体可见「全局生效规则（`account_tags` 为空）」以及「与自身授权标签存在交集的规则」，
///   严格隐藏纯属其他租户分组的私有规则，防止跨租户话术/AI 提示词与命中统计泄露。
pub(crate) fn auto_reply_rule_visible_to_principal(
    rule: &AutoReplyRule,
    principal: &AuthPrincipal,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    if rule.account_tags.is_empty() {
        return true;
    }
    rule.account_tags.iter().any(|t| principal.allows_tag(t))
}

/// 判断当前主体是否拥有编辑/启停/清零统计该自动回复规则的写权限：
/// - 全局主体可写全部规则；
/// - 标签隔离主体仅可修改**完全归属自身授权标签范围**（`account_tags` 非空且全部命中授权标签）的规则，
///   严禁篡改全局规则、他组规则或跨组共享规则，杜绝跨租户劫持或误关他人客服规则。
pub(crate) fn auto_reply_rule_writable_by_principal(
    rule: &AutoReplyRule,
    principal: &AuthPrincipal,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    !rule.account_tags.is_empty() && rule.account_tags.iter().all(|t| principal.allows_tag(t))
}

pub async fn list_auto_reply_rules(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<Vec<AutoReplyRuleWithStats>>> {
    let rules = state.storage.list_auto_reply_rules()?;
    let stats_map = crate::tasks::workers::load_auto_reply_rule_stats(&state.storage);
    let out = rules
        .into_iter()
        .filter(|rule| auto_reply_rule_visible_to_principal(rule, &principal))
        .map(|rule| {
            let st = stats_map.get(&rule.id).cloned().unwrap_or_default();
            AutoReplyRuleWithStats {
                rule,
                hit_count: st.hit_count,
                ai_hit_count: st.ai_hit_count,
                group_hit_count: st.group_hit_count,
                last_hit_at: st.last_hit_at,
            }
        })
        .collect();
    Ok(Json(out))
}

#[derive(Debug, Deserialize)]
pub struct SaveAutoReplyRuleReq {
    pub id: Option<String>,
    pub name: String,
    #[serde(default = "default_true_direct")]
    pub enabled: bool,
    #[serde(default = "default_ar_priority")]
    pub priority: i32,
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    pub reply_text: String,
    #[serde(default = "default_plain_pm")]
    pub parse_mode: String,
    #[serde(default)]
    pub image_path: Option<String>,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub no_webpage: bool,
    #[serde(default)]
    pub notify_on_hit: bool,
    #[serde(default = "default_ar_cooldown")]
    pub cooldown_minutes: u64,
    #[serde(default)]
    pub ai_enabled: bool,
    #[serde(default)]
    pub ai_prompt: String,
    #[serde(default)]
    pub auto_lead_tag: String,
    #[serde(default)]
    pub auto_lead_status: String,
    #[serde(default)]
    pub auto_assign_to: String,
    #[serde(default = "default_ar_scene_req")]
    pub scene: String,
    #[serde(default)]
    pub account_tags: Vec<String>,
    #[serde(default)]
    pub kb_categories: Vec<String>,
}

fn default_ar_scene_req() -> String {
    "all".to_string()
}

fn default_plain_pm() -> String {
    "plain".to_string()
}

fn default_ar_priority() -> i32 {
    10
}
fn default_ar_cooldown() -> u64 {
    60
}

pub async fn save_auto_reply_rule(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveAutoReplyRuleReq>,
) -> AppResult<Json<AutoReplyRule>> {
    let clean_name: String = req
        .name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect::<String>()
        .trim()
        .to_string();
    if clean_name.is_empty() {
        return Err(AppError::bad_request("请填写自动回复规则名称"));
    }
    let reply_text = req.reply_text.trim();
    if reply_text.chars().count() > 8192 {
        return Err(AppError::bad_request("回复话术模板不能超过 8192 字符"));
    }
    if !req.ai_enabled
        && reply_text.is_empty()
        && req.image_path.as_deref().unwrap_or("").trim().is_empty()
        && req.file_path.as_deref().unwrap_or("").trim().is_empty()
    {
        return Err(AppError::bad_request(
            "请填写回复文案或上传配图/附件（或启用 AI 智能回复）",
        ));
    }
    let clean_image_path = req
        .image_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let clean_file_path = req
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if clean_image_path.is_some() && clean_file_path.is_some() {
        return Err(AppError::bad_request(
            "单条自动回复规则不能同时附加配图和视频/PDF 附件（Telegram 单条回复仅支持一种媒体类型），请保留其中一项",
        ));
    }
    let match_mode = match req.match_mode.trim().to_ascii_lowercase().as_str() {
        "" | "contains" => "contains".to_string(),
        "regex" => "regex".to_string(),
        "any" => "any".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的自动回复匹配模式「{other}」，仅允许 contains / regex / any"
            )));
        }
    };
    let scene = match req.scene.trim().to_ascii_lowercase().as_str() {
        "" | "all" => "all".to_string(),
        "dm" => "dm".to_string(),
        "group" => "group".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的自动回复生效场景「{other}」，仅允许 all / dm / group"
            )));
        }
    };
    if scene == "group" && match_mode == "any" {
        return Err(AppError::bad_request(
            "仅群聊答疑规则不支持「全部消息兜底 (any)」模式（避免群内刷屏），请改用包含或正则关键词模式",
        ));
    }
    if req.account_tags.len() > 200 {
        return Err(AppError::bad_request("生效账号分组标签参数过多（上限 200 项）"));
    }
    if req.kb_categories.len() > 200 {
        return Err(AppError::bad_request("绑定知识库分类参数过多（上限 200 项）"));
    }
    let raw_acc_tags_non_empty = !req.account_tags.is_empty();
    let mut seen_acc_tags = HashSet::new();
    let mut account_tags: Vec<String> = req
        .account_tags
        .into_iter()
        .map(|s| {
            s.trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(24)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty() && seen_acc_tags.insert(s.to_ascii_lowercase()))
        .take(20)
        .collect();
    if raw_acc_tags_non_empty && account_tags.is_empty() {
        return Err(AppError::bad_request(
            "生效账号分组标签无效（请勿仅包含空白或 # 符号；如需全局生效请传空数组 []）",
        ));
    }
    if principal.is_account_scoped() {
        for tag in &account_tags {
            if !principal.allows_tag(tag) {
                return Err(AppError::forbidden(format!(
                    "无权为自动回复规则绑定未授权账号分组标签「#{tag}」"
                )));
            }
        }
        // 标签隔离主体未显式勾选分组标签时，自动收敛绑定至其自身授权分组标签，严防新建/改写为跨租户全局规则
        if account_tags.is_empty() {
            let mut seen_default = HashSet::new();
            account_tags = principal
                .allowed_tags
                .iter()
                .map(|s| {
                    s.trim()
                        .trim_start_matches('#')
                        .trim()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(24)
                        .collect::<String>()
                        .trim()
                        .to_string()
                })
                .filter(|s| !s.is_empty() && seen_default.insert(s.to_ascii_lowercase()))
                .take(20)
                .collect();
        }
    }
    let raw_kb_cats_non_empty = !req.kb_categories.is_empty();
    let mut seen_kb_cats = HashSet::new();
    let kb_categories: Vec<String> = req
        .kb_categories
        .into_iter()
        .map(|s| {
            s.trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty() && seen_kb_cats.insert(s.to_lowercase()))
        .take(20)
        .collect();
    if raw_kb_cats_non_empty && kb_categories.is_empty() {
        return Err(AppError::bad_request(
            "绑定知识库分类无效（请勿仅包含空白或 # 符号；如需检索全部知识库请传空数组 []）",
        ));
    }
    if req.keywords.len() > 2_000 {
        return Err(AppError::bad_request("触发关键词参数数量超出上限（最多 2000 项，去重后最多保留 100 条）"));
    }
    if req.exclude_keywords.len() > 2_000 {
        return Err(AppError::bad_request("排除关键词参数数量超出上限（最多 2000 项，去重后最多保留 100 条）"));
    }
    let mut seen_kw = HashSet::new();
    let keywords: Vec<String> = req
        .keywords
        .into_iter()
        .map(|s| s.trim().chars().take(200).collect::<String>())
        .filter(|s| {
            let dedup_key = if match_mode == "regex" {
                s.clone()
            } else {
                s.to_lowercase()
            };
            !s.is_empty() && seen_kw.insert(dedup_key)
        })
        .take(100)
        .collect();
    if match_mode != "any" && keywords.is_empty() {
        return Err(AppError::bad_request("非兜底模式请至少填写一个触发关键词"));
    }
    let mut seen_ex = HashSet::new();
    let exclude_keywords: Vec<String> = req
        .exclude_keywords
        .into_iter()
        .map(|s| s.trim().chars().take(200).collect::<String>())
        .filter(|s| !s.is_empty() && seen_ex.insert(s.to_lowercase()))
        .take(100)
        .collect();
    if match_mode == "regex" {
        let wo = WatchOptions {
            history_limit: None,
            keywords: keywords.clone(),
            exclude_keywords: exclude_keywords.clone(),
            match_mode: "regex".into(),
        };
        KeywordMatcher::build(&wo)?;
    }
    if let Some(ref p) = clean_image_path {
        crate::config::resolve_safe_upload_path(&state.config.uploads_dir(), p)?;
    }
    if let Some(ref p) = clean_file_path {
        crate::config::resolve_safe_upload_path(&state.config.uploads_dir(), p)?;
    }

    let now = now_str();
    let explicit_id: Option<String> = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(128).collect());
    // 编辑既有自动回复规则时严格读取原记录以保留原创建时间与既有派单目标，并校验跨租户写权限；新建规则校验总条数上限防规则膨胀
    const MAX_AUTO_REPLY_RULES: usize = 500;
    let all_existing_rules = state.storage.list_auto_reply_rules()?;
    let existing_rule = if let Some(ref eid) = explicit_id {
        all_existing_rules.iter().find(|r| r.id == *eid).cloned()
    } else {
        None
    };
    if existing_rule.is_none() && all_existing_rules.len() >= MAX_AUTO_REPLY_RULES {
        return Err(AppError::bad_request(format!(
            "自动回复规则数量已达上限（最多 {MAX_AUTO_REPLY_RULES} 条），请先清理闲置规则后再新增"
        )));
    }
    if let Some(ref existing) = existing_rule {
        if !auto_reply_rule_writable_by_principal(existing, &principal) {
            return Err(AppError::forbidden(
                "账号标签隔离模式下无权修改全局规则、他组规则或跨分组共享规则（可先复制为本组副本）",
            ));
        }
    }
    let rule_id = explicit_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let created_at = existing_rule
        .as_ref()
        .map(|r| r.created_at.clone())
        .unwrap_or_else(|| now.clone());
    let prev_assign = existing_rule
        .as_ref()
        .map(|r| r.auto_assign_to.clone())
        .unwrap_or_default();
    let parse_mode = match req.parse_mode.trim().to_ascii_lowercase().as_str() {
        "" | "plain" => "plain".to_string(),
        "markdown" => "markdown".to_string(),
        "html" => "html".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的回复排版格式「{other}」，仅允许 plain / markdown / html"
            )));
        }
    };
    let auto_lead_status = match req.auto_lead_status.trim().to_ascii_lowercase().as_str() {
        "" => String::new(),
        "contacted" => "contacted".to_string(),
        "replied" => "replied".to_string(),
        "converted" => "converted".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的 CRM 自动推进阶段「{other}」，仅允许留空或 contacted / replied / converted"
            )));
        }
    };
    let auto_lead_tag: String = req
        .auto_lead_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.auto_lead_tag.trim().is_empty() && auto_lead_tag.is_empty() {
        return Err(AppError::bad_request(
            "自动建档线索标签无效（请勿仅包含 # 或控制字符；不指定标签请留空）",
        ));
    }
    let auto_assign_to: String = {
        let trimmed = req.auto_assign_to.trim();
        if trimmed.is_empty() {
            String::new()
        } else if trimmed == "__round_robin__" {
            "__round_robin__".to_string()
        } else {
            let raw_target: String = trimmed.trim_start_matches('@').trim().chars().take(64).collect();
            if raw_target.is_empty() {
                String::new()
            } else if raw_target.eq_ignore_ascii_case(&state.config.admin_username) {
                state.config.admin_username.clone()
            } else if !prev_assign.is_empty() && raw_target.eq_ignore_ascii_case(&prev_assign) {
                prev_assign
            } else {
                let users = state.storage.list_panel_users()?;
                match users
                    .iter()
                    .find(|u| u.username.eq_ignore_ascii_case(&raw_target))
                {
                    Some(u) if !u.enabled => {
                        return Err(AppError::bad_request(format!(
                            "自动派单坐席「{}」已被停用，请更换其他坐席或改用均衡轮询",
                            u.username
                        )));
                    }
                    Some(u) if !matches!(u.role.as_str(), "admin" | "operator" | "support") => {
                        return Err(AppError::bad_request(format!(
                            "自动派单坐席「{}」当前角色不具备客服受理权限，请更换其他坐席或改用均衡轮询",
                            u.username
                        )));
                    }
                    Some(u) => {
                        if !crate::api::history::agent_visible_to_principal(&principal, u) {
                            return Err(AppError::forbidden(format!(
                                "无权将自动派单规则指派给跨分组坐席「{}」",
                                u.username
                            )));
                        }
                        u.username.clone()
                    }
                    None => {
                        return Err(AppError::bad_request(format!(
                            "自动派单坐席「{raw_target}」不存在"
                        )));
                    }
                }
            }
        }
    };
    let rule = AutoReplyRule {
        id: rule_id,
        name: clean_name,
        enabled: req.enabled,
        priority: req.priority.clamp(1, 999),
        match_mode,
        keywords,
        exclude_keywords,
        reply_text: reply_text.to_string(),
        parse_mode,
        image_path: clean_image_path,
        file_path: clean_file_path,
        no_webpage: req.no_webpage,
        notify_on_hit: req.notify_on_hit,
        cooldown_minutes: req.cooldown_minutes.min(10080),
        ai_enabled: req.ai_enabled,
        ai_prompt: req.ai_prompt.trim().chars().take(4000).collect(),
        auto_lead_tag,
        auto_lead_status,
        auto_assign_to,
        scene,
        account_tags,
        kb_categories,
        created_at,
        updated_at: now,
    };
    state.storage.upsert_auto_reply_rule(&rule)?;
    state.tasks.append_audit_log(
        "-",
        "保存自动回复规则",
        "成功",
        &format!(
            "「{}」（P{} / {}{}）",
            rule.name,
            rule.priority,
            rule.match_mode,
            if rule.ai_enabled { " · AI" } else { "" }
        ),
        &principal.username,
    );
    Ok(Json(rule))
}

#[derive(Debug, Deserialize)]
pub struct ToggleAutoReplyReq {
    pub enabled: bool,
}

pub async fn toggle_auto_reply_rule(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<ToggleAutoReplyReq>,
) -> AppResult<Json<AutoReplyRule>> {
    let existing = state
        .storage
        .list_auto_reply_rules()?
        .into_iter()
        .find(|r| r.id == id)
        .ok_or_else(|| AppError::not_found("自动回复规则不存在"))?;
    if !auto_reply_rule_writable_by_principal(&existing, &principal) {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权启停全局规则、他组规则或跨分组共享规则",
        ));
    }
    let updated = state
        .storage
        .toggle_auto_reply_rule(&id, req.enabled)?
        .ok_or_else(|| AppError::not_found("自动回复规则不存在"))?;
    state.tasks.append_audit_log(
        "-",
        "启停自动回复规则",
        "成功",
        &format!(
            "「{}」-> {}",
            updated.name,
            if updated.enabled { "启用" } else { "停用" }
        ),
        &principal.username,
    );
    Ok(Json(updated))
}

#[derive(Debug, Deserialize)]
pub struct BatchToggleAutoReplyRulesReq {
    pub enabled: bool,
    #[serde(default)]
    pub ids: Vec<String>,
}

/// 批量启用或停用自动回复规则（适用于活动切换、话术更新或维护窗口快速止停，幂等执行并写入操作人审计日志）。
pub async fn batch_toggle_auto_reply_rules(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchToggleAutoReplyRulesReq>,
) -> AppResult<Json<serde_json::Value>> {
    let raw_non_empty = !req.ids.is_empty();
    if req.ids.len() > 500 {
        return Err(AppError::bad_request("单次批量切换最多支持 500 条自动回复规则"));
    }
    let filter_ids: HashSet<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_non_empty && filter_ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的自动回复规则 ID"));
    }
    if filter_ids.is_empty() && principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "标签隔离账号无权对全系统所有自动回复规则执行无范围批量启停",
        ));
    }
    let storage = state.storage.clone();
    let enabled = req.enabled;
    let principal_b = principal.clone();
    let (updated, skipped) = tokio::task::spawn_blocking(move || -> AppResult<(usize, usize)> {
        let rules = storage.list_auto_reply_rules()?;
        // 两阶段原子校验：先验证所有命中目标均归属当前主体可写范围，禁止越权半数修改
        if principal_b.is_account_scoped() {
            for r in &rules {
                if !filter_ids.is_empty() && !filter_ids.contains(&r.id) {
                    continue;
                }
                if !auto_reply_rule_writable_by_principal(r, &principal_b) {
                    return Err(AppError::forbidden(format!(
                        "账号标签隔离模式下无权批量启停全局或跨分组规则「{}」",
                        r.name
                    )));
                }
            }
        }
        let mut updated = 0usize;
        let mut skipped = 0usize;
        for r in rules {
            if !filter_ids.is_empty() && !filter_ids.contains(&r.id) {
                continue;
            }
            if r.enabled == enabled {
                skipped += 1;
                continue;
            }
            if storage.toggle_auto_reply_rule(&r.id, enabled)?.is_some() {
                updated += 1;
            }
        }
        Ok((updated, skipped))
    })
    .await
    .map_err(|e| AppError::internal(format!("批量切换自动回复规则线程异常: {e}")))??;
    let action = if req.enabled {
        "批量启用自动回复规则"
    } else {
        "批量停用自动回复规则"
    };
    if updated > 0 {
        state.tasks.append_audit_log(
            "-",
            action,
            "成功",
            &format!(
                "已{} {updated} 条规则（无需变更 {skipped} 条）",
                if req.enabled { "启用" } else { "停用" }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "enabled": req.enabled,
        "updated": updated,
        "skipped": skipped,
    })))
}

pub async fn delete_auto_reply_rule(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下禁止删除全局自动回复规则，请联系全局管理员操作",
        ));
    }
    let existing_name = state
        .storage
        .list_auto_reply_rules()?
        .into_iter()
        .find(|r| r.id == id)
        .map(|r| r.name);
    let ok = state.storage.delete_auto_reply_rule(&id)?;
    if !ok {
        return Err(AppError::not_found("自动回复规则不存在"));
    }
    let _ = crate::tasks::workers::reset_auto_reply_rule_stats(&state.storage, Some(&id));
    state.tasks.append_audit_log(
        "-",
        "删除自动回复规则",
        "成功",
        &format!("已删除规则「{}」", existing_name.unwrap_or_else(|| id.clone())),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeleteAutoReplyRulesReq {
    pub ids: Vec<String>,
}

/// 批量删除勾选的自动回复规则（单次上限 500 条），同步清理其历史命中统计并写入审计日志。
pub async fn batch_delete_auto_reply_rules(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchDeleteAutoReplyRulesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下禁止批量删除全局自动回复规则，请联系全局管理员操作",
        ));
    }
    if req.ids.len() > 500 {
        return Err(AppError::bad_request("单次批量删除最多支持 500 条自动回复规则"));
    }
    let mut seen = HashSet::new();
    let ids: Vec<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect();
    if ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要删除的自动回复规则"));
    }
    let storage = state.storage.clone();
    let deleted = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let mut count = 0usize;
        for id in ids {
            if storage.delete_auto_reply_rule(&id)? {
                let _ = crate::tasks::workers::reset_auto_reply_rule_stats(&storage, Some(&id));
                count += 1;
            }
        }
        Ok(count)
    })
    .await
    .map_err(|e| AppError::internal(format!("批量删除自动回复规则线程异常: {e}")))??;

    if deleted > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量删除自动回复规则",
            "成功",
            &format!("已批量删除 {deleted} 条自动回复规则"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

#[derive(Debug, Deserialize)]
pub struct ResetRuleStatsReq {
    #[serde(default)]
    pub rule_id: Option<String>,
}

/// 清零单条或全部自动回复规则的命中统计台账。
pub async fn reset_auto_reply_rule_stats_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ResetRuleStatsReq>,
) -> AppResult<Json<serde_json::Value>> {
    let rid = match req.rule_id.as_deref() {
        None | Some("") => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(AppError::bad_request("规则 ID 不能为空白"));
            }
            Some(trimmed)
        }
    };
    if rid.is_none() && principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "标签隔离账号无权清零全系统所有自动回复规则的累计命中统计",
        ));
    }
    let existing_rule = match rid {
        Some(id) => state
            .storage
            .list_auto_reply_rules()?
            .into_iter()
            .find(|r| r.id == id),
        None => None,
    };
    if let Some(id) = rid {
        if principal.is_account_scoped() {
            let Some(ref rule) = existing_rule else {
                return Err(AppError::not_found(format!("自动回复规则 {id} 不存在")));
            };
            if !auto_reply_rule_writable_by_principal(rule, &principal) {
                return Err(AppError::forbidden(
                    "账号标签隔离模式下无权清零全局规则或跨分组规则的命中统计",
                ));
            }
        }
    }
    let rule_name = existing_rule.map(|r| r.name);
    let cleared = crate::tasks::workers::reset_auto_reply_rule_stats(&state.storage, rid);
    state.tasks.append_audit_log(
        "-",
        "清零自动回复规则统计",
        "成功",
        &match rid {
            Some(id) => format!(
                "规则「{}」命中计数已清零",
                rule_name.unwrap_or_else(|| id.to_string())
            ),
            None => format!("已清零全部 {cleared} 条规则命中统计"),
        },
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "cleared": cleared })))
}

#[derive(Debug, Deserialize)]
pub struct TestAutoReplyRulesReq {
    pub text: String,
    /// `"dm"`（私聊）| `"group"`（群聊答疑，自动跳过 `any` 兜底规则）
    #[serde(default = "default_test_scene_dm")]
    pub scene: String,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub group_title: String,
    #[serde(default)]
    pub rule_ids: Vec<String>,
    #[serde(default)]
    pub account_tags: Vec<String>,
}

fn default_test_scene_dm() -> String {
    "dm".to_string()
}

/// 在线试测自动回复规则匹配结果（按线上优先级顺序、私聊/群聊护栏、排除词、Spintax 渲染与 AI 知识库召回做全真推演，不发送真实消息）。
pub async fn test_auto_reply_rules(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<TestAutoReplyRulesReq>,
) -> AppResult<Json<serde_json::Value>> {
    let text = req.text.trim();
    if text.is_empty() {
        return Err(AppError::bad_request("请输入模拟来信文本"));
    }
    if text.chars().count() > 8192 {
        return Err(AppError::bad_request("模拟来信文本不能超过 8192 字符"));
    }
    let is_group = match req.scene.trim().to_ascii_lowercase().as_str() {
        "" | "dm" => false,
        "group" => true,
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的试测场景「{other}」，仅允许 dm 或 group"
            )));
        }
    };
    let raw_rule_ids_non_empty = !req.rule_ids.is_empty();
    if req.rule_ids.len() > 500 {
        return Err(AppError::bad_request("单次试测自动回复规则上限为 500 条"));
    }
    let rule_filter: HashSet<String> = req
        .rule_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_rule_ids_non_empty && rule_filter.is_empty() {
        return Err(AppError::bad_request("请提供有效的自动回复规则 ID"));
    }
    let rules: Vec<AutoReplyRule> = state
        .storage
        .list_auto_reply_rules()?
        .into_iter()
        .filter(|r| {
            r.enabled
                && auto_reply_rule_visible_to_principal(r, &principal)
                && (rule_filter.is_empty() || rule_filter.contains(&r.id))
        })
        .collect();

    if req.account_tags.len() > 200 {
        return Err(AppError::bad_request("模拟账号分组标签参数过多（上限 200 项）"));
    }
    let raw_acc_tags_non_empty = !req.account_tags.is_empty();
    let test_acc_tags: Vec<String> = req
        .account_tags
        .into_iter()
        .map(|s| {
            s.trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(24)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect();
    if raw_acc_tags_non_empty && test_acc_tags.is_empty() {
        return Err(AppError::bad_request(
            "模拟账号分组标签无效（请勿仅包含空白、控制字符或 # 符号；如需测试全部规则请传空数组 []）",
        ));
    }
    let mut skipped_any_in_group = false;
    let mut skipped_by_scope = 0usize;
    let mut matched: Option<(AutoReplyRule, String)> = None;
    for r in &rules {
        if !test_acc_tags.is_empty() && !r.matches_account_tags(&test_acc_tags) {
            skipped_by_scope += 1;
            continue;
        }
        if !r.matches_scene(is_group) {
            if is_group && r.match_mode.trim().eq_ignore_ascii_case("any") {
                skipped_any_in_group = true;
            } else {
                skipped_by_scope += 1;
            }
            continue;
        }
        if is_group {
            if let Some(kw) = crate::tasks::workers::match_group_auto_reply_rule(r, text) {
                matched = Some((r.clone(), kw));
                break;
            }
        } else if let Some(kw) =
            crate::telegram::direct_ops::match_auto_reply_rule_with_keyword(r, text)
        {
            matched = Some((r.clone(), kw));
            break;
        }
    }

    let Some((rule, matched_kw)) = matched else {
        return Ok(Json(json!({
            "matched": false,
            "scene": if is_group { "group" } else { "dm" },
            "checked_rules": rules.len(),
            "skipped_any_in_group": skipped_any_in_group,
            "skipped_by_scope": skipped_by_scope,
            "rule": null,
            "matched_keyword": "",
            "rendered_preview": "",
            "kb_titles": [],
            "crm_actions": [],
        })));
    };

    let sender_name_owned: String = req.sender_name.trim().chars().take(120).collect();
    let sender_name = if sender_name_owned.is_empty() {
        "测试客户"
    } else {
        sender_name_owned.as_str()
    };
    let group_title_owned: String = req.group_title.trim().chars().take(120).collect();
    let group_title = if is_group {
        if group_title_owned.is_empty() {
            "交流答疑群"
        } else {
            group_title_owned.as_str()
        }
    } else {
        ""
    };
    let rendered_preview = crate::telegram::parser::render_message_template_for_mode(
        &rule.reply_text,
        &crate::telegram::parser::TemplateContext {
            name: sender_name,
            username: "demo_user",
            group_title,
            keyword: &matched_kw,
        },
        &rule.parse_mode,
    );
    let kb_titles: Vec<String> = if rule.ai_enabled {
        let kb_all = state.storage.list_kb_entries().unwrap_or_default();
        crate::notify::select_relevant_kb_entries_for_categories(
            &kb_all,
            text,
            &rule.kb_categories,
            5,
        )
        .into_iter()
        .map(|k| k.title)
        .collect()
    } else {
        Vec::new()
    };
    let mut crm_actions = Vec::new();
    if !rule.auto_lead_tag.trim().is_empty() {
        crm_actions.push(format!("CRM 打标「{}」", rule.auto_lead_tag.trim()));
    }
    if !rule.auto_lead_status.trim().is_empty() {
        crm_actions.push(format!("推进阶段 → {}", rule.auto_lead_status.trim()));
    }
    if !rule.auto_assign_to.trim().is_empty() {
        let assign_clean = rule.auto_assign_to.trim().trim_start_matches('@').trim();
        if assign_clean == "__round_robin__" {
            crm_actions.push("均衡轮询自动派单".to_string());
        } else if assign_clean.eq_ignore_ascii_case(&state.config.admin_username) {
            crm_actions.push(format!("自动派单 → @{}", state.config.admin_username));
        } else {
            let users = state.storage.list_panel_users().unwrap_or_default();
            match users
                .iter()
                .find(|u| u.username.trim().eq_ignore_ascii_case(assign_clean))
            {
                Some(u) if !u.enabled => {
                    crm_actions.push(format!(
                        "自动派单 → @{}（已停用，运行时自动降级为本组均衡轮询）",
                        u.username
                    ));
                }
                Some(u) if !matches!(u.role.as_str(), "admin" | "operator" | "support") => {
                    crm_actions.push(format!(
                        "自动派单 → @{}（仅只读审计角色无权受理客服工单，运行时自动降级为本组均衡轮询）",
                        u.username
                    ));
                }
                Some(u)
                    if u.role != "admin"
                        && !u.allowed_tags.is_empty()
                        && !test_acc_tags.is_empty()
                        && !test_acc_tags.iter().any(|at| {
                            u.allowed_tags.iter().any(|allowed| {
                                let norm = allowed.trim().trim_start_matches('#').trim();
                                !norm.is_empty() && norm.eq_ignore_ascii_case(at)
                            })
                        }) =>
                {
                    crm_actions.push(format!(
                        "自动派单 → @{}（无当前模拟账号分组权限，运行时自动降级为本组均衡轮询）",
                        u.username
                    ));
                }
                Some(u) => {
                    crm_actions.push(format!("自动派单 → @{}", u.username));
                }
                None => {
                    crm_actions.push(format!(
                        "自动派单 → @{assign_clean}（坐席不存在，运行时自动降级为本组均衡轮询）"
                    ));
                }
            }
        }
    }

    Ok(Json(json!({
        "matched": true,
        "scene": if is_group { "group" } else { "dm" },
        "checked_rules": rules.len(),
        "skipped_any_in_group": skipped_any_in_group,
        "skipped_by_scope": skipped_by_scope,
        "rule": rule,
        "matched_keyword": matched_kw,
        "rendered_preview": rendered_preview,
        "kb_titles": kb_titles,
        "crm_actions": crm_actions,
    })))
}

#[derive(Debug, Deserialize)]
pub struct StartAutoReplyTaskReq {
    #[serde(default)]
    pub name: String,
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub rule_ids: Vec<String>,
    #[serde(default = "default_ar_poll")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_ar_delay")]
    pub reply_delay_secs: u64,
    #[serde(default)]
    pub reply_delay_max: Option<u64>,
    #[serde(default = "default_true_direct")]
    pub skip_bots: bool,
    #[serde(default)]
    pub auto_save_lead: bool,
    #[serde(default)]
    pub lead_tag: String,
    #[serde(default)]
    pub active_start: Option<String>,
    #[serde(default)]
    pub active_end: Option<String>,
    #[serde(default = "default_true_direct")]
    pub simulate_typing: bool,
    #[serde(default)]
    pub standby_tag: String,
    #[serde(default)]
    pub group_targets: Vec<crate::models::BroadcastTarget>,
    #[serde(default)]
    pub off_hours_reply_text: String,
    #[serde(default = "default_ar_off_hours_cooldown")]
    pub off_hours_cooldown_mins: u64,
}

fn default_ar_off_hours_cooldown() -> u64 {
    60
}

fn default_ar_poll() -> u64 {
    10
}
fn default_ar_delay() -> u64 {
    2
}

pub async fn start_auto_reply_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<StartAutoReplyTaskReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    // 保序去重群聊答疑目标，并将其所属账号自动并入监听账号集合（支持纯私聊、纯群聊或私聊+群聊混合值守）
    if req.group_targets.len() > 2_000 {
        return Err(AppError::bad_request("群聊答疑目标参数过多（最多传入 2000 项，去重后最多 100 群）"));
    }
    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("监听账号列表参数过多（最多传入 5000 项，去重后最多 500 个账号）"));
    }
    if req.rule_ids.len() > 5_000 {
        return Err(AppError::bad_request("绑定规则列表参数过多（最多传入 5000 项，去重后最多 500 条）"));
    }
    let mut seen_grp = HashSet::new();
    let mut group_targets: Vec<crate::models::BroadcastTarget> = Vec::new();
    for mut g in req.group_targets {
        g.account_id = g.account_id.trim().to_string();
        g.group_title = g.group_title.trim().chars().take(120).collect();
        g.topic_id = g.topic_id.filter(|&id| id > 0);
        if g.account_id.is_empty() || g.group_id == 0 || g.group_id == i64::MIN {
            continue;
        }
        if seen_grp.insert((g.account_id.clone(), g.group_id, g.topic_id)) {
            group_targets.push(g);
            if group_targets.len() >= 100 {
                break;
            }
        }
    }

    if principal.role == "support" && !group_targets.is_empty() {
        return Err(AppError::forbidden(
            "仅客服回复角色仅支持私聊自动回复，无权配置群聊答疑监听",
        ));
    }

    // 保序去重自动回复监听账号 ID，防止同一账号被重复建立两个常驻 MTProto 会话触发 AUTH_KEY_DUPLICATED
    let mut seen_ar = HashSet::new();
    let mut account_ids: Vec<String> = req
        .account_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_ar.insert(s.clone()))
        .collect();
    for g in &group_targets {
        if seen_ar.insert(g.account_id.clone()) {
            account_ids.push(g.account_id.clone());
        }
    }
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个监听账号或附加答疑群组"));
    }
    if account_ids.len() > 500 {
        return Err(AppError::bad_request("单次自动回复监听任务最多支持 500 个账号"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;
    let raw_rule_ids_non_empty = !req.rule_ids.is_empty();
    let mut seen_rids = HashSet::new();
    let rule_ids: Vec<String> = req
        .rule_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_rids.insert(s.clone()))
        .collect();
    if raw_rule_ids_non_empty && rule_ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的自动回复规则 ID"));
    }
    if rule_ids.len() > 500 {
        return Err(AppError::bad_request("单次绑定自动回复规则最多 500 条"));
    }
    let all_rules = state.storage.list_auto_reply_rules()?;
    if principal.is_account_scoped() && !rule_ids.is_empty() {
        for rid in &rule_ids {
            if let Some(r) = all_rules.iter().find(|r| r.id == *rid) {
                if !auto_reply_rule_visible_to_principal(r, &principal) {
                    return Err(AppError::forbidden(
                        "无权绑定其他租户分组的私有自动回复规则",
                    ));
                }
            }
        }
    }
    let visible_rules: Vec<AutoReplyRule> = all_rules
        .into_iter()
        .filter(|r| auto_reply_rule_visible_to_principal(r, &principal))
        .collect();
    let has_active_rule = if rule_ids.is_empty() {
        visible_rules.iter().any(|r| r.enabled)
    } else {
        visible_rules
            .iter()
            .any(|r| r.enabled && rule_ids.contains(&r.id))
    };
    if !has_active_rule {
        return Err(AppError::bad_request(if rule_ids.is_empty() {
            "请先创建并启用至少一条自动回复规则"
        } else {
            "所选自动回复规则均未启用或已删除，请至少启用一条选中规则"
        }));
    }
    let custom_name: String = req
        .name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect::<String>()
        .trim()
        .to_string();
    let name = if custom_name.is_empty() {
        if group_targets.is_empty() {
            format!(
                "私聊自动回复 ({} 号) {}",
                account_ids.len(),
                chrono::Local::now().format("%H:%M")
            )
        } else {
            format!(
                "私聊+群答疑 ({} 号 / {} 群) {}",
                account_ids.len(),
                group_targets.len(),
                chrono::Local::now().format("%H:%M")
            )
        }
    } else {
        custom_name
    };
    let reply_delay_secs = req.reply_delay_secs.min(60);
    let reply_delay_max = req
        .reply_delay_max
        .map(|v| v.min(120).max(reply_delay_secs));
    let (active_start, active_end) = crate::api::growth::validate_optional_hhmm_window(
        &req.active_start,
        &req.active_end,
    )?;
    let standby_tag: String = req
        .standby_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.standby_tag.trim().is_empty() && standby_tag.is_empty() {
        return Err(AppError::bad_request(
            "热备替补标签池格式无效（请勿仅包含 # 或控制字符；不启用热备请留空）",
        ));
    }
    if !standby_tag.is_empty() && !principal.allows_tag(&standby_tag) {
        return Err(AppError::forbidden(format!(
            "当前账号无权绑定未授权的热备标签池「#{standby_tag}」"
        )));
    }
    let lead_tag: String = req
        .lead_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.lead_tag.trim().is_empty() && lead_tag.is_empty() {
        return Err(AppError::bad_request(
            "自动建档线索标签无效（请勿仅包含 # 或控制字符；不指定标签请留空）",
        ));
    }
    let off_hours_reply_text = req.off_hours_reply_text.trim().to_string();
    if off_hours_reply_text.encode_utf16().count() > 2048 {
        return Err(AppError::bad_request("非值守时段离岗回复文案不能超过 2048 字符"));
    }
    let cfg = AutoReplyTaskConfig {
        account_ids,
        rule_ids,
        poll_interval_secs: req.poll_interval_secs.clamp(5, 300),
        reply_delay_secs,
        reply_delay_max,
        skip_bots: req.skip_bots,
        auto_save_lead: req.auto_save_lead,
        lead_tag,
        active_start,
        active_end,
        simulate_typing: req.simulate_typing,
        standby_tag,
        group_targets,
        off_hours_reply_text,
        off_hours_cooldown_mins: req.off_hours_cooldown_mins.min(1440),
    };
    let acc_count = cfg.account_ids.len();
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::AutoReply,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        0,
    )?;
    state.tasks.append_audit_log(
        "-",
        "启动私聊自动回复",
        "成功",
        &format!("{name}（监听 {acc_count} 号）"),
        &principal.username,
    );
    Ok(Json(task))
}

pub async fn dedup_stats(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Ok(Json(json!({
            "sent": 0,
            "pending": 0,
            "total": 0
        })));
    }
    let (sent, pending) = state.storage.dedup_stats()?;
    Ok(Json(json!({
        "sent": sent,
        "pending": pending,
        "total": sent + pending
    })))
}

pub async fn dedup_clear(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下的子账号不可清空全局私信防重与黑名单账本",
        ));
    }
    let cleared = state.storage.dedup_clear()?;
    state.tasks.append_audit_log(
        "-",
        "清空私信去重账本",
        "成功",
        &format!("已清空 {cleared} 条历史防重记录"),
        &principal.username,
    );
    Ok(Json(json!({ "cleared": cleared })))
}

#[derive(Debug, Deserialize)]
pub struct DedupListQuery {
    pub q: Option<String>,
    pub status: Option<String>,
    pub limit: Option<usize>,
}

fn normalize_dedup_status_filter(raw: Option<&str>) -> AppResult<Option<String>> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None | Some("") | Some("all") => Ok(None),
        Some("sent") => Ok(Some("sent".to_string())),
        // 存储层状态值为 "sending" / "sent" / "blacklist"，对外兼容 "pending" 别名
        Some("pending") | Some("sending") => Ok(Some("sending".to_string())),
        Some("blacklist") => Ok(Some("blacklist".to_string())),
        Some(other) => Err(AppError::bad_request(format!(
            "不支持的防重账本状态筛选「{other}」，仅允许 all / sent / pending / sending / blacklist"
        ))),
    }
}

pub async fn dedup_list(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<DedupListQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下的子账号无权查看全局私信防重与黑名单账本明细",
        ));
    }
    let storage = state.storage.clone();
    let query_text = q.q;
    let status_filter = normalize_dedup_status_filter(q.status.as_deref())?;
    let limit = q.limit.unwrap_or(200).clamp(1, 2000);
    let (entries, sent, pending) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let clean_q = query_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut raw_entries =
            storage.dedup_list_filtered(clean_q, status_filter.as_deref(), limit)?;
        if let Some(q_str) = clean_q {
            let stripped = q_str.trim_start_matches(['@', '#']).trim();
            if !stripped.is_empty()
                && raw_entries.len() < limit
                && !stripped.chars().all(|c| c.is_ascii_digit())
            {
                let mut seen_uids: std::collections::HashSet<i64> =
                    raw_entries.iter().map(|e| e.user_id).collect();
                if let Ok(matched_leads) = storage.list_leads(None, None, Some(stripped), 300) {
                    for lead in matched_leads {
                        if raw_entries.len() >= limit {
                            break;
                        }
                        if seen_uids.contains(&lead.user_id) {
                            continue;
                        }
                        let uid_s = lead.user_id.to_string();
                        if let Ok(rows) =
                            storage.dedup_list_filtered(Some(&uid_s), status_filter.as_deref(), 8)
                        {
                            for row in rows {
                                if row.user_id == lead.user_id && seen_uids.insert(row.user_id) {
                                    raw_entries.push(row);
                                    break;
                                }
                            }
                        }
                    }
                    raw_entries.sort_by(|a, b| b.updated.cmp(&a.updated));
                    raw_entries.truncate(limit);
                }
            }
        }
        let enriched: Vec<serde_json::Value> = raw_entries
            .into_iter()
            .map(|e| {
                let mut v = serde_json::to_value(&e).unwrap_or_else(|_| json!({}));
                if let Ok(Some(lead)) = storage.get_lead_by_user_id(e.user_id) {
                    if let Some(obj) = v.as_object_mut() {
                        if !lead.username.trim().is_empty() {
                            obj.insert("username".to_string(), json!(lead.username));
                        }
                        if !lead.name.trim().is_empty() {
                            obj.insert("name".to_string(), json!(lead.name));
                        }
                        if !lead.tag.trim().is_empty() {
                            obj.insert("crm_tag".to_string(), json!(lead.tag));
                        }
                        if !lead.status.trim().is_empty() {
                            obj.insert("crm_status".to_string(), json!(lead.status));
                        }
                    }
                }
                v
            })
            .collect();
        let (sent, pending) = storage.dedup_stats()?;
        Ok((enriched, sent, pending))
    })
    .await
    .map_err(|e| AppError::internal(format!("查询防重账本线程异常: {e}")))??;
    Ok(Json(json!({
        "entries": entries,
        "sent": sent,
        "pending": pending,
        "total": sent + pending,
    })))
}

/// 导出防重账本 CSV（支持按 `q` / `status` 筛选导出；上限 50,000 条并附带 `X-Total-Count` / `X-Truncated` 响应头，避免静默截断）。
pub async fn dedup_export_csv(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<DedupListQuery>,
) -> AppResult<impl IntoResponse> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下的子账号无权导出全局私信防重与黑名单账本",
        ));
    }
    let storage = state.storage.clone();
    let query_text = q
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let status_filter = normalize_dedup_status_filter(q.status.as_deref())?;
    let is_filtered = query_text.is_some() || status_filter.is_some();
    let filename = match status_filter.as_deref() {
        Some("blacklist") => "dedup-blacklist.csv",
        Some("sent") => "dedup-sent.csv",
        Some("sending") => "dedup-pending.csv",
        _ if query_text.is_some() => "dedup-filtered.csv",
        _ => "dedup-recipients.csv",
    };
    let q_clone = query_text.clone();
    let st_clone = status_filter.clone();
    let (csv, exported, total, truncated) =
        tokio::task::spawn_blocking(move || -> AppResult<(String, usize, usize, bool)> {
            let (sent, pending) = storage.dedup_stats()?;
            let all_total = sent + pending;
            let mut entries =
                storage.dedup_list_filtered(q_clone.as_deref(), st_clone.as_deref(), 50_001)?;
            let exceeded_limit = entries.len() > 50_000;
            if exceeded_limit {
                entries.truncate(50_000);
            }
            let exported = entries.len();
            let (reported_total, truncated) = if is_filtered {
                (exported, exceeded_limit)
            } else {
                (all_total, exceeded_limit || all_total > exported)
            };
            Ok((format_dedup_as_csv(&entries), exported, reported_total, truncated))
        })
        .await
        .map_err(|e| AppError::internal(format!("导出防重 CSV 线程异常: {e}")))??;
    let filter_note = if is_filtered {
        format!(
            "（筛选：status={}, q={}）",
            status_filter.as_deref().unwrap_or("all"),
            query_text.as_deref().unwrap_or("-")
        )
    } else {
        String::new()
    };
    state.tasks.append_audit_log(
        "-",
        "导出防重账本 CSV",
        "成功",
        &format!("导出 {exported} / {total} 条防重记录{filter_note}"),
        &principal.username,
    );
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (
                header::HeaderName::from_static("x-exported-count"),
                exported.to_string(),
            ),
            (
                header::HeaderName::from_static("x-total-count"),
                total.to_string(),
            ),
            (
                header::HeaderName::from_static("x-truncated"),
                if truncated { "true" } else { "false" }.to_string(),
            ),
        ],
        csv,
    ))
}

#[derive(Debug, Deserialize)]
pub struct DedupBlacklistReq {
    pub user_ids_text: String,
    /// 可选用于解析 `@username` 的账号 ID（留空时自动挑选第一个可用账号）
    #[serde(default)]
    pub account_id: Option<String>,
}

/// 容错清洗黑名单导入文本中的数字 user_id 与 `@username`/`t.me/username`（自动忽略 `1.` / `2)` / `3、` 列表序号并剥离外层括号、反引号与常见尾标点）。
pub(crate) fn parse_dedup_blacklist_tokens(text: &str) -> (Vec<i64>, Vec<String>) {
    let mut seen_ids = HashSet::new();
    let mut ids: Vec<i64> = Vec::new();
    let mut usernames: Vec<String> = Vec::new();
    let mut seen_unames = HashSet::new();

    for raw_piece in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | ';' | '；'))
    {
        let piece = raw_piece
            .trim()
            .trim_matches(|c: char| {
                matches!(c, '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}')
            });
        if piece.is_empty() {
            continue;
        }
        // 识别并跳过常见有序列表序号（如 `1.`、`2)`、`3、`、`10）`），防止误当成数字用户 ID 入库
        if let Some(last_ch) = piece.chars().last() {
            if matches!(last_ch, '.' | ')' | '、' | '）' | ']') {
                let prefix = &piece[..piece.len() - last_ch.len_utf8()];
                if !prefix.is_empty()
                    && prefix.len() <= 4
                    && prefix.bytes().all(|b| b.is_ascii_digit())
                {
                    continue;
                }
            }
        }
        let mut t = piece;
        let raw = loop {
            let next = t
                .trim()
                .trim_start_matches(['"', '\'', '`', '(', '（', '<', '[', '【', '•', '·'])
                .trim_end_matches([
                    '"', '\'', '`', ')', '）', '>', ']', '】', '.', '。', '!', '！', '?', '？',
                ]);
            if next.len() == t.len() {
                break next;
            }
            t = next;
        };
        if raw.is_empty() {
            continue;
        }
        if let Ok(uid) = raw.parse::<i64>() {
            if uid > 0 && seen_ids.insert(uid) {
                ids.push(uid);
            }
            continue;
        }
        let cleaned = normalize_telegram_username_input(raw);
        if cleaned.len() >= 4
            && cleaned.len() <= 32
            && cleaned.as_bytes()[0].is_ascii_alphabetic()
            && cleaned.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            if seen_unames.insert(cleaned.to_ascii_lowercase()) {
                usernames.push(cleaned);
            }
        }
    }
    (ids, usernames)
}

/// 批量导入防重黑名单（同时支持数字 `user_id` 与 `@username` / `t.me/username` 自动解析）。
pub async fn dedup_add_blacklist(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<DedupBlacklistReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.user_ids_text.len() > 2 * 1024 * 1024 {
        return Err(AppError::bad_request("单次导入黑名单文本不能超过 2 MB，请分批提交。"));
    }
    let (mut ids, usernames) = parse_dedup_blacklist_tokens(&req.user_ids_text);
    let mut seen_ids: HashSet<i64> = ids.iter().copied().collect();

    if usernames.len() > 50 {
        return Err(AppError::bad_request(
            "单次在线解析 @用户名黑名单上限为 50 个（纯数字 ID 最多 50000 条），请分批导入以免触发限频。",
        ));
    }
    if ids.len() > 50_000 {
        return Err(AppError::bad_request("单次最多导入 50000 条数字 ID 黑名单。"));
    }

    let mut resolved_usernames = 0usize;
    let mut failed_usernames: Vec<String> = Vec::new();
    if !usernames.is_empty() {
        let resolver_acc = if let Some(aid) = req
            .account_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let found = state
                .storage
                .get_account(aid)?
                .ok_or_else(|| AppError::not_found("指定的解析账号不存在"))?;
            principal.ensure_account_access(&found)?;
            if matches!(found.status.as_str(), "登录失效" | "疑似冻结") {
                return Err(AppError::bad_request(
                    "所选解析账号已登录失效或疑似冻结，请换一个健康账号。",
                ));
            }
            Some(found)
        } else {
            let scoped_accs: Vec<crate::models::AccountRecord> = state
                .storage
                .list_accounts()?
                .into_iter()
                .filter(|a| principal.allows_account(a))
                .collect();
            scoped_accs
                .iter()
                .find(|a| a.status == "可用")
                .cloned()
                .or_else(|| {
                    scoped_accs
                        .into_iter()
                        .find(|a| !matches!(a.status.as_str(), "登录失效" | "疑似冻结"))
                })
        };
        if let Some(acc) = resolver_acc {
            let settings = state.storage.get_settings()?;
            match state.history_pool.acquire_task_session(&acc, &settings).await {
                Ok(lease) => {
                    let mut abort_reason: Option<String> = None;
                    for (idx, uname) in usernames.into_iter().take(50).enumerate() {
                        if state.shutdown_cancel.is_cancelled() && abort_reason.is_none() {
                            abort_reason = Some("服务正在关闭".into());
                        }
                        if abort_reason.is_some() {
                            failed_usernames.push(format!("@{uname}"));
                            continue;
                        }
                        if idx > 0 {
                            let cancelled = tokio::select! {
                                biased;
                                _ = state.shutdown_cancel.cancelled() => true,
                                _ = tokio::time::sleep(std::time::Duration::from_millis(350)) => false,
                            };
                            if cancelled {
                                abort_reason = Some("服务正在关闭".into());
                                failed_usernames.push(format!("@{uname}"));
                                continue;
                            }
                        }
                        let resolve_res = tokio::select! {
                            biased;
                            _ = state.shutdown_cancel.cancelled() => None,
                            r = tokio::time::timeout(
                                std::time::Duration::from_secs(12),
                                lease.client().resolve_username(&uname),
                            ) => Some(r),
                        };
                        let Some(resolve_res) = resolve_res else {
                            abort_reason = Some("服务正在关闭".into());
                            failed_usernames.push(format!("@{uname}"));
                            continue;
                        };
                        match resolve_res {
                            Ok(Ok(Some(grammers_client::peer::Peer::User(u)))) => {
                                if let Some(uid) = u.id().bare_id() {
                                    if uid > 0 && seen_ids.insert(uid) {
                                        ids.push(uid);
                                        resolved_usernames += 1;
                                    }
                                } else {
                                    failed_usernames.push(format!("@{uname}"));
                                }
                            }
                            Ok(Err(e)) => {
                                let msg = crate::error::safe_invocation_error(&e);
                                if crate::error::is_auth_invalid_error(&e)
                                    || crate::error::is_account_frozen_error(&e)
                                {
                                    lease.invalidate().await;
                                    state
                                        .tasks
                                        .record_account_runtime_issue_from_note(&acc.id, &msg);
                                    abort_reason = Some(msg);
                                } else if crate::error::extract_wait_error(&e).is_some() {
                                    abort_reason = Some(msg);
                                }
                                failed_usernames.push(format!("@{uname}"));
                            }
                            _ => failed_usernames.push(format!("@{uname}")),
                        }
                    }
                }
                Err(e) => {
                    state
                        .tasks
                        .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
                    failed_usernames.extend(usernames.into_iter().map(|u| format!("@{u}")));
                }
            }
        } else {
            failed_usernames.extend(usernames.into_iter().map(|u| format!("@{u}")));
        }
    }

    if ids.is_empty() {
        return Err(AppError::bad_request(if failed_usernames.is_empty() {
            "请输入至少一个有效的数字用户 ID 或 @用户名".to_string()
        } else {
            format!(
                "未能解析任何有效用户（解析失败：{}）",
                failed_usernames.join(", ")
            )
        }));
    }
    let storage = state.storage.clone();
    let is_scoped = principal.is_account_scoped();
    let actor_name = principal.username.clone();
    let (added, crm_ignored) = tokio::task::spawn_blocking(move || -> AppResult<(usize, usize)> {
        let added = storage.dedup_add_blacklist(&ids)?;
        let mut crm_ignored = 0usize;
        if !is_scoped {
            if ids.len() <= 50 {
                for &uid in &ids {
                    if let Ok(Some(prev)) = storage.get_lead_by_user_id(uid) {
                        if prev.status != "ignored"
                            && storage
                                .update_lead_crm(uid, Some("ignored"), None, None)
                                .unwrap_or(false)
                        {
                            crm_ignored += 1;
                            let _ = storage.append_lead_timeline_event(
                                uid,
                                "status_changed",
                                "加入全局黑名单",
                                "由私信防重账本导入拉黑，CRM 状态自动同步为已忽略",
                                &actor_name,
                            );
                        }
                    }
                }
            } else {
                crm_ignored = storage
                    .batch_update_leads_crm_with_note(&ids, Some("ignored"), None, None, "append")
                    .unwrap_or(0);
            }
        }
        Ok((added, crm_ignored))
    })
    .await
    .map_err(|e| AppError::internal(format!("批量写入黑名单线程异常: {e}")))??;
    if added > 0 || crm_ignored > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量导入防重黑名单",
            "成功",
            &format!(
                "写入 {added} 条黑名单记录{}{}",
                if resolved_usernames > 0 {
                    format!("（含在线解析 @{resolved_usernames} 个）")
                } else {
                    String::new()
                },
                if crm_ignored > 0 {
                    format!("，同步忽略 CRM 线索 {crm_ignored} 条")
                } else {
                    String::new()
                }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "added": added,
        "crm_ignored": crm_ignored,
        "resolved_usernames": resolved_usernames,
        "failed_usernames": failed_usernames,
    })))
}

pub async fn dedup_remove(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(user_id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下的子账号不可删除全局私信防重与黑名单记录",
        ));
    }
    if user_id <= 0 {
        return Err(AppError::bad_request("无效的用户 ID"));
    }
    let ok = state.storage.dedup_remove(user_id)?;
    if ok {
        state.tasks.append_audit_log(
            "-",
            "移出防重账本",
            "成功",
            &format!("用户 ID {user_id}"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "removed": ok })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDedupRemoveReq {
    pub user_ids: Vec<i64>,
}

/// 批量将勾选的用户 ID 移出全局私信防重与黑名单账本（标签隔离模式禁止操作全局账本）。
pub async fn dedup_batch_remove(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchDedupRemoveReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下的子账号不可批量删除全局私信防重与黑名单记录",
        ));
    }
    if req.user_ids.len() > 20_000 {
        return Err(AppError::bad_request("单次最多批量移出 20000 条防重记录"));
    }
    let mut seen = HashSet::new();
    let ids: Vec<i64> = req
        .user_ids
        .into_iter()
        .filter(|&uid| uid > 0 && seen.insert(uid))
        .collect();
    if ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要移出的防重记录"));
    }
    let storage = state.storage.clone();
    let removed = tokio::task::spawn_blocking(move || storage.dedup_remove_batch(&ids))
        .await
        .map_err(|e| AppError::internal(format!("批量移出防重账本线程异常: {e}")))??;
    if removed > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量移出防重账本",
            "成功",
            &format!("已移出 {removed} 条防重/黑名单记录"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "removed": removed })))
}

// ============================================================================
// 自动回复「未命中高频盲区问题雷达」（Unmatched Customer Queries Radar）
// ============================================================================

#[derive(Debug, Default, Deserialize)]
pub struct AutoReplyUnmatchedQuery {
    #[serde(default)]
    pub norm_key: Option<String>,
}

/// 读取自动回复未命中高频盲区提问排行（`GET /api/auto-reply/unmatched`，严格遵守多租户账号标签隔离）。
pub async fn list_auto_reply_unmatched_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let items = tokio::task::spawn_blocking(move || -> AppResult<Vec<crate::models::AutoReplyUnmatchedEntry>> {
        let raw = storage.list_auto_reply_unmatched()?;
        if !principal_b.is_account_scoped() {
            return Ok(raw);
        }
        let allowed_ids: HashSet<String> = storage
            .list_accounts()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| principal_b.allows_account(a))
            .map(|a| a.id)
            .collect();
        Ok(raw
            .into_iter()
            .filter(|x| !x.last_account_id.is_empty() && allowed_ids.contains(&x.last_account_id))
            .collect())
    })
    .await
    .map_err(|e| AppError::internal(format!("加载未命中盲区问题失败: {e}")))??;

    let total_hits: u64 = items.iter().map(|x| x.hit_count).sum();
    Ok(Json(json!({
        "items": items,
        "total_items": items.len(),
        "total_hits": total_hits,
    })))
}

/// 忽略单条或清空当前可见范围的未命中盲区提问（`DELETE /api/auto-reply/unmatched?norm_key=...`）。
pub async fn clear_auto_reply_unmatched_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<AutoReplyUnmatchedQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let removed = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let scope_set: Option<HashSet<String>> = if principal_b.is_account_scoped() {
            Some(
                storage
                    .list_accounts()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| principal_b.allows_account(a))
                    .map(|a| a.id)
                    .collect(),
            )
        } else {
            None
        };
        let nk = q.norm_key.as_deref().map(str::trim).filter(|s| !s.is_empty());
        storage.remove_auto_reply_unmatched(nk, scope_set.as_ref())
    })
    .await
    .map_err(|e| AppError::internal(format!("清理未命中盲区问题失败: {e}")))??;
    Ok(Json(json!({
        "ok": true,
        "removed": removed,
    })))
}

// ============================================================================
// 指定名单私发（direct_list）起跑前防重 / 黑名单 / CRM 状态 / 发送池配额秒级预检
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct PrecheckDirectListReq {
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub sender_account_ids: Vec<String>,
    #[serde(default = "default_true_direct")]
    pub use_dedup_ledger: bool,
    #[serde(default)]
    pub followup_mode: bool,
    #[serde(default)]
    pub followup_include_replied: bool,
    #[serde(default)]
    pub daily_limit_per_account: Option<usize>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DirectListPrecheckIssue {
    pub raw: String,
    /// `"invalid"` | `"duplicate"` | `"blacklisted"` | `"already_sent"` | `"crm_completed"`
    pub code: String,
    pub reason: String,
}

/// 纯本地秒级预检（兼容 7 参入口，默认不放行 `replied` 客户）。
#[cfg_attr(not(test), allow(dead_code))]
pub fn evaluate_direct_list_precheck(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    targets: &[String],
    sender_account_ids: &[String],
    use_dedup_ledger: bool,
    followup_mode: bool,
    task_daily_limit: usize,
) -> AppResult<serde_json::Value> {
    evaluate_direct_list_precheck_with_options(
        storage,
        principal,
        targets,
        sender_account_ids,
        use_dedup_ledger,
        followup_mode,
        false,
        task_daily_limit,
    )
}

/// 纯本地秒级预检：对粘贴的 `@username` / `t.me/...` / 数字 `user_id` 名单做语法校验、保序去重、
/// 防重账本与黑名单碰撞检测（黑名单在所有模式下均严格拦截，与运行时门禁保持 100% 一致）、
/// CRM 线索阶段过滤（二次追单且 `followup_include_replied == true` 时放行 `replied` 沉默升温客，始终拦截 `converted`/`ignored`），
/// 并核算发送号池今日剩余私信配额。
#[allow(clippy::too_many_arguments)]
pub fn evaluate_direct_list_precheck_with_options(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    targets: &[String],
    sender_account_ids: &[String],
    use_dedup_ledger: bool,
    followup_mode: bool,
    followup_include_replied: bool,
    task_daily_limit: usize,
) -> AppResult<serde_json::Value> {
    use std::collections::HashMap;

    let settings = storage.get_settings().unwrap_or_default();
    let now_dt = chrono::Local::now().naive_local();
    let today_str = now_dt.format("%Y-%m-%d").to_string();

    // 1. 解析并保序去重输入名单
    let mut total_lines = 0usize;
    let mut invalid_count = 0usize;
    let mut duplicate_count = 0usize;
    let mut seen_keys: HashSet<String> = HashSet::new();
    // (canonical_display, Option<numeric_uid>, Option<lower_username>, Option<e164_phone>)
    let mut parsed_unique: Vec<(String, Option<i64>, Option<String>, Option<String>)> = Vec::new();
    let mut issues: Vec<DirectListPrecheckIssue> = Vec::new();

    for raw_line in targets {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        total_lines += 1;
        let Some(tok) = crate::tasks::workers::parse_direct_list_target(trimmed) else {
            invalid_count += 1;
            if issues.len() < 80 {
                issues.push(DirectListPrecheckIssue {
                    raw: trimmed.chars().take(80).collect(),
                    code: "invalid".into(),
                    reason: "无法识别为有效的 @username、+国际手机号或正整数用户 ID".into(),
                });
            }
            continue;
        };
        if let Some((uid, _ah)) = crate::tasks::workers::parse_direct_list_uid_token(&tok) {
            let key = format!("id:{uid}");
            if !seen_keys.insert(key) {
                duplicate_count += 1;
                continue;
            }
            parsed_unique.push((tok, Some(uid), None, None));
        } else if tok.starts_with('+') {
            let key = format!("p:{tok}");
            if !seen_keys.insert(key) {
                duplicate_count += 1;
                continue;
            }
            parsed_unique.push((tok.clone(), None, None, Some(tok)));
        } else {
            let valid_uname = tok.len() >= 4
                && tok.len() <= 32
                && tok.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                && tok.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if !valid_uname {
                invalid_count += 1;
                if issues.len() < 80 {
                    issues.push(DirectListPrecheckIssue {
                        raw: trimmed.chars().take(80).collect(),
                        code: "invalid".into(),
                        reason: "Telegram 用户名需字母开头且为 4–32 位字母/数字/下划线".into(),
                    });
                }
                continue;
            }
            let lower = tok.to_ascii_lowercase();
            let key = format!("u:{lower}");
            if !seen_keys.insert(key) {
                duplicate_count += 1;
                continue;
            }
            parsed_unique.push((format!("@{tok}"), None, Some(lower), None));
        }
    }

    // 2. 加载受权账号与收件箱人工跟进认领表（严守 RBAC 账号标签隔离），并结合本地 CRM 线索池批量查询防重/黑名单账本
    let acc_map: HashMap<String, crate::models::AccountRecord> = storage
        .list_accounts()?
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .map(|a| (a.id.clone(), a))
        .collect();
    let mut active_dialog_claims: HashMap<i64, String> = HashMap::new();
    if let Ok(notes) = storage.list_dialog_notes(None) {
        for dn in notes {
            if dn.dialog_id <= 0 || !acc_map.contains_key(&dn.account_id) {
                continue;
            }
            let st = dn.status.trim().to_ascii_lowercase();
            let assignee = dn.assignee.trim();
            if matches!(st.as_str(), "done" | "closed" | "resolved") {
                continue;
            }
            if !assignee.is_empty() || st == "following" {
                let label = if !assignee.is_empty() {
                    assignee.to_string()
                } else {
                    "客服团队".to_string()
                };
                active_dialog_claims.entry(dn.dialog_id).or_insert(label);
            }
        }
    }

    let all_leads = storage.list_leads(None, None, None, 20_000).unwrap_or_default();
    let mut lead_by_uid: HashMap<i64, LeadPoolEntry> = HashMap::new();
    let mut lead_by_uname: HashMap<String, LeadPoolEntry> = HashMap::new();
    let mut lead_by_phone: HashMap<String, LeadPoolEntry> = HashMap::new();
    for l in all_leads {
        let u = l.username.trim().trim_start_matches('@').to_ascii_lowercase();
        if !u.is_empty() {
            lead_by_uname.insert(u, l.clone());
        }
        if !l.phone.trim().is_empty() {
            if let Ok(p) =
                crate::tasks::workers::normalize_e164_phone_with_default_cc(&l.phone, "")
            {
                lead_by_phone.insert(p, l.clone());
            }
        }
        if l.user_id > 0 {
            lead_by_uid.insert(l.user_id, l);
        }
    }

    let mut lookup_uids: Vec<i64> = Vec::new();
    for (_, maybe_uid, maybe_uname, maybe_phone) in &parsed_unique {
        if let Some(uid) = *maybe_uid {
            lookup_uids.push(uid);
        } else if let Some(uname) = maybe_uname {
            if let Some(lead) = lead_by_uname.get(uname) {
                if lead.user_id > 0 {
                    lookup_uids.push(lead.user_id);
                }
            }
        } else if let Some(phone) = maybe_phone {
            if let Some(lead) = lead_by_phone.get(phone) {
                if lead.user_id > 0 {
                    lookup_uids.push(lead.user_id);
                }
            }
        }
    }
    let dedup_statuses = if lookup_uids.is_empty() {
        HashMap::new()
    } else {
        storage.dedup_lookup_statuses(&lookup_uids).unwrap_or_default()
    };

    let mut blacklisted_count = 0usize;
    let mut already_sent_count = 0usize;
    let mut crm_completed_count = 0usize;
    let mut active_claimed_count = 0usize;
    let mut own_account_count = 0usize;
    let mut clean_targets: Vec<String> = Vec::new();
    let own_account_unames: HashSet<String> = acc_map
        .values()
        .map(|a| a.username.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|u| !u.is_empty())
        .collect();
    let mut seen_resolved_uids: HashSet<i64> = HashSet::new();

    for (display, maybe_uid, maybe_uname, maybe_phone) in parsed_unique {
        // 拦截面板自有账号（防止导入群采集名单时向自己的矩阵号自发私信，白烧配额并触发关联风控）
        if maybe_uname
            .as_ref()
            .is_some_and(|u| own_account_unames.contains(u))
        {
            own_account_count += 1;
            if issues.len() < 80 {
                issues.push(DirectListPrecheckIssue {
                    raw: display,
                    code: "own_account".into(),
                    reason: "属于当前面板自有账号，已自动剔除防自发私信与关联风控".into(),
                });
            }
            continue;
        }
        let matched_lead = maybe_uid
            .and_then(|uid| lead_by_uid.get(&uid))
            .or_else(|| maybe_uname.as_ref().and_then(|u| lead_by_uname.get(u)))
            .or_else(|| maybe_phone.as_ref().and_then(|p| lead_by_phone.get(p)));
        let resolved_uid = maybe_uid.or_else(|| matched_lead.map(|l| l.user_id).filter(|&u| u > 0));
        // 跨格式去重：若名单同时粘贴了某客户的 `user_id` 与 `@username`（CRM 可归并到同一 UID），只保留首条
        if let Some(uid) = resolved_uid {
            if !seen_resolved_uids.insert(uid) {
                duplicate_count += 1;
                continue;
            }
        }
        let dedup_st = resolved_uid
            .and_then(|uid| dedup_statuses.get(&uid))
            .map(String::as_str);

        // 全局黑名单在所有模式下均严格强制拦截（与运行时 evaluate_direct_send_gate 保持 100% 一致）
        if dedup_st == Some("blacklist") {
            blacklisted_count += 1;
            if issues.len() < 80 {
                issues.push(DirectListPrecheckIssue {
                    raw: display,
                    code: "blacklisted".into(),
                    reason: "位于全局私信黑名单，已自动拦截".into(),
                });
            }
            continue;
        }

        if !followup_mode && use_dedup_ledger && matches!(dedup_st, Some("sent" | "sending")) {
            already_sent_count += 1;
            if issues.len() < 80 {
                issues.push(DirectListPrecheckIssue {
                    raw: display,
                    code: "already_sent".into(),
                    reason: "全局私信防重账本中已存在触达记录".into(),
                });
            }
            continue;
        }

        // 保护 CRM 已成交 / 已忽略老客；仅当开启二次追单且明确启用 `followup_include_replied` 时放行 `replied` 沉默升温客
        if let Some(lead) = matched_lead {
            let blocked_stage = if followup_mode && followup_include_replied {
                matches!(lead.status.as_str(), "converted" | "ignored")
            } else {
                matches!(lead.status.as_str(), "replied" | "converted" | "ignored")
            };
            if blocked_stage {
                crm_completed_count += 1;
                if issues.len() < 80 {
                    let st_cn = match lead.status.as_str() {
                        "replied" => "已回复",
                        "converted" => "已成交",
                        _ => "已忽略",
                    };
                    issues.push(DirectListPrecheckIssue {
                        raw: display,
                        code: "crm_completed".into(),
                        reason: format!(
                            "CRM 状态为「{st_cn}({})」，自动跳过防打扰老客",
                            lead.status
                        ),
                    });
                }
                continue;
            }
        }

        // 若该客户已在受权账号收件箱被客服认领/跟进中，自动剔除防群发撞单
        if let Some(uid) = resolved_uid {
            if let Some(assignee) = active_dialog_claims.get(&uid) {
                active_claimed_count += 1;
                if issues.len() < 80 {
                    issues.push(DirectListPrecheckIssue {
                        raw: display,
                        code: "active_claimed".into(),
                        reason: format!("已在收件箱由「{assignee}」人工跟进中，自动剔除防撞单"),
                    });
                }
                continue;
            }
        }

        clean_targets.push(display);
    }

    // 3. 核算所选发送号池今日剩余私信配额容量
    let quota_map = storage.get_daily_quotas_for_day(&today_str).unwrap_or_default();
    let mut sender_healthy_count = 0usize;
    let mut sender_restricted_count = 0usize;
    let mut sender_unlimited = false;
    let mut sender_remaining_quota = 0usize;
    let mut seen_senders: HashSet<&str> = HashSet::new();
    for raw_aid in sender_account_ids {
        let aid = raw_aid.trim();
        if aid.is_empty() || !seen_senders.insert(aid) {
            continue;
        }
        let Some(acc) = acc_map.get(aid) else {
            continue;
        };
        if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
            continue;
        }
        if crate::models::is_restricted_account_status(&acc.restriction_status) {
            sender_restricted_count += 1;
        }
        sender_healthy_count += 1;
        let eff_lim = crate::models::effective_account_daily_limit(
            task_daily_limit,
            settings.global_daily_direct_limit,
            acc,
            &settings,
            now_dt,
        );
        if eff_lim == 0 {
            sender_unlimited = true;
        } else {
            let used = quota_map.get(&acc.id).map(|q| q.direct_sent).unwrap_or(0);
            sender_remaining_quota = sender_remaining_quota.saturating_add(eff_lim.saturating_sub(used));
        }
    }

    Ok(json!({
        "ok": true,
        "total_lines": total_lines,
        "valid_unique": clean_targets.len() + blacklisted_count + already_sent_count + crm_completed_count + active_claimed_count + own_account_count,
        "invalid_count": invalid_count,
        "duplicate_count": duplicate_count,
        "blacklisted_count": blacklisted_count,
        "already_sent_count": already_sent_count,
        "crm_completed_count": crm_completed_count,
        "active_claimed_count": active_claimed_count,
        "own_account_count": own_account_count,
        "clean_count": clean_targets.len(),
        "clean_targets": clean_targets,
        "sender_healthy_count": sender_healthy_count,
        "sender_restricted_count": sender_restricted_count,
        "sender_unlimited": sender_unlimited,
        "sender_remaining_quota": if sender_unlimited { serde_json::Value::Null } else { json!(sender_remaining_quota) },
        "issues": issues,
    }))
}

/// 指定名单私发起跑前防重/黑名单/配额预检接口（`POST /api/direct/list-precheck`）。
pub async fn precheck_direct_list_targets_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<PrecheckDirectListReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.targets.is_empty() {
        return Err(AppError::bad_request("请先粘贴至少 1 条目标 @用户名或用户 ID"));
    }
    if req.targets.len() > 20_000 {
        return Err(AppError::bad_request("单次预检名单不能超过 20000 行"));
    }
    let storage = state.storage.clone();
    let targets = req.targets;
    let senders = req.sender_account_ids;
    let use_ledger = req.use_dedup_ledger;
    let followup = req.followup_mode;
    let include_replied = req.followup_include_replied && followup;
    let daily_lim = req.daily_limit_per_account.unwrap_or(0);
    let res = tokio::task::spawn_blocking(move || {
        evaluate_direct_list_precheck_with_options(
            &storage,
            &principal,
            &targets,
            &senders,
            use_ledger,
            followup,
            include_replied,
            daily_lim,
        )
    })
    .await
    .map_err(|e| AppError::internal(format!("名单预检线程异常: {e}")))??;
    Ok(Json(res))
}
