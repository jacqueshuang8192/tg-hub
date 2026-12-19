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
    KeywordMatcher, ScrapeOptions, ScrapeStats, find_group_for_direct, scrape_group_leads,
};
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
}

fn default_match_mode() -> String {
    "contains".to_string()
}

pub async fn create_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateDirectReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写任务名称。"));
    }
    if req.capture_only && !matches!(req.mode.as_str(), "watch" | "keyword") {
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
    if state
        .storage
        .get_account(&req.reader_account_id)?
        .is_none()
    {
        return Err(AppError::bad_request("读取账号不存在或已移除。"));
    }

    // 保序去重发送账号池 ID，防止同一账号被重复加入发送池触发同 auth_key 并发双连（AUTH_KEY_DUPLICATED）
    let mut seen_senders = HashSet::new();
    let mut sender_ids: Vec<String> = req
        .sender_account_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_senders.insert(s.clone()))
        .collect();
    let sender_id = if !sender_ids.is_empty() {
        for sid in &sender_ids {
            if state.storage.get_account(sid)?.is_none() {
                return Err(AppError::bad_request("发送账号池中包含不存在或已移除的账号。"));
            }
        }
        sender_ids[0].clone()
    } else if req.sender_account_id.trim().is_empty() {
        sender_ids.push(req.reader_account_id.clone());
        req.reader_account_id.clone()
    } else {
        if state
            .storage
            .get_account(&req.sender_account_id)?
            .is_none()
        {
            return Err(AppError::bad_request("发送账号不存在或已移除。"));
        }
        sender_ids.push(req.sender_account_id.clone());
        req.sender_account_id.clone()
    };

    let exclude_kws: Vec<String> = req
        .exclude_keywords
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let match_mode = if req.match_mode.eq_ignore_ascii_case("regex") {
        "regex".to_string()
    } else {
        "contains".to_string()
    };

    let (kind, watch_options) = match req.mode.as_str() {
        "batch" => (TaskKind::DirectBatch, None),
        "watch" => {
            let history_limit = match req.history_scope.as_deref().unwrap_or("recent1000") {
                "new_only" => Some(0),
                "all" => None,
                _ => Some(1000),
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

    let extra_groups = req
        .extra_groups
        .into_iter()
        .map(|g| (g.group_id, g.group_title))
        .collect();
    // 指定名单保序去重（忽略 @ 用户名大小写），避免粘贴重复用户名造成无谓 RPC 消耗和虚高计数
    let mut seen_targets = HashSet::new();
    let custom_targets: Vec<String> = req
        .custom_targets
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| {
            !s.is_empty()
                && seen_targets.insert(s.trim_start_matches('@').to_ascii_lowercase())
        })
        .collect();
    let total_est = if kind == TaskKind::DirectList {
        custom_targets.len()
    } else {
        0
    };

    let active_start = req
        .active_start
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let active_end = req
        .active_end
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let parse_hhmm = |raw: &str| -> bool {
        let mut parts = raw.split(':');
        let Some(h) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
            return false;
        };
        let Some(m) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
            return false;
        };
        parts.next().is_none() && h <= 23 && m <= 59
    };
    if active_start.is_some() != active_end.is_some() {
        return Err(AppError::bad_request(
            "私信活跃时段需同时填写开始和结束时间（或同时留空表示全天）。",
        ));
    }
    if let (Some(st), Some(ed)) = (&active_start, &active_end) {
        if !parse_hhmm(st) || !parse_hhmm(ed) {
            return Err(AppError::bad_request(
                "私信活跃时段格式无效，需为 HH:MM（如 09:00 ~ 22:30）。",
            ));
        }
    }

    let alt_texts: Vec<String> = req
        .alt_texts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(20)
        .collect();
    let cfg = DirectTaskConfig {
        reader_account_id: req.reader_account_id,
        sender_account_id: sender_id,
        sender_account_ids: sender_ids,
        daily_limit_per_account: req.daily_limit_per_account,
        group_id: req.group_id,
        group_title: if req.group_title.trim().is_empty() && kind == TaskKind::DirectList {
            format!("指定名单 ({total_est} 人)")
        } else {
            req.group_title
        },
        extra_groups,
        custom_targets,
        content: req.content,
        interval,
        interval_max: req.interval_max,
        watch_options,
        use_dedup_ledger: req.use_dedup_ledger,
        active_start,
        active_end,
        alt_texts,
        save_to_lead_pool: req.save_to_lead_pool || req.capture_only,
        lead_tag: req.lead_tag.trim().chars().take(40).collect(),
        capture_only: req.capture_only,
        simulate_typing: req.simulate_typing,
    };

    let task = state.tasks.start_task(
        name.to_string(),
        kind,
        serde_json::to_value(cfg).unwrap(),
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
    Json(req): Json<ScrapeLeadsReq>,
) -> AppResult<Json<serde_json::Value>> {
    let mut target_gids: Vec<i64> = Vec::new();
    let mut seen_gid = HashSet::new();
    if let Some(gid) = req.group_id {
        if gid != 0 && seen_gid.insert(gid) {
            target_gids.push(gid);
        }
    }
    for gid in req.group_ids {
        if gid != 0 && seen_gid.insert(gid) {
            target_gids.push(gid);
        }
    }
    if target_gids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个待采集群组"));
    }
    target_gids.truncate(20);

    let acc = state
        .storage
        .get_account(&req.account_id)?
        .ok_or_else(|| AppError::not_found("读取账号不存在"))?;
    let settings = state.storage.get_settings()?;
    let lease = state
        .history_pool
        .acquire_task_session(&acc, &settings)
        .await?;
    let client = lease.client().clone();
    let me = tokio::time::timeout(std::time::Duration::from_secs(20), client.get_me())
        .await
        .map_err(|_| AppError::bad_request("读取线索采集账号信息超时（20s）"))?
        .map_err(|e| AppError::bad_request(crate::error::safe_invocation_error(&e)))?;
    let own_id = me.id().bare_id().unwrap_or(0);

    let require_members = !req.source.eq_ignore_ascii_case("active_senders");
    let cancel = tokio_util::sync::CancellationToken::new();

    let opts = ScrapeOptions {
        source: req.source,
        limit: req.limit,
        require_username: req.require_username,
        exclude_bots: req.exclude_bots,
        exclude_admins: req.exclude_admins,
        exclude_dedup: req.exclude_dedup,
        activity_filter: req.activity_filter,
        premium_only: req.premium_only,
    };

    let mut all_leads: Vec<ScrapedLead> = Vec::new();
    let mut agg_stats = ScrapeStats::default();
    let mut seen_users: HashSet<i64> = HashSet::new();
    let mut group_titles: Vec<String> = Vec::new();
    let mut group_errors: Vec<String> = Vec::new();
    let mut first_gid = target_gids[0];

    for gid in &target_gids {
        match find_group_for_direct(&client, *gid, require_members, &cancel).await {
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
                        if target_gids.len() == 1 {
                            return Err(e);
                        }
                        group_errors.push(format!("{}: {e}", info.title));
                    }
                }
            }
            Err(e) => {
                if target_gids.len() == 1 {
                    return Err(e);
                }
                group_errors.push(format!("群 {gid}: {e}"));
            }
        }
    }

    let mut saved_to_pool = 0usize;
    if req.save_to_pool && !all_leads.is_empty() {
        let now = now_str();
        let tag_clean: String = req.pool_tag.trim().chars().take(40).collect();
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
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .collect();
        saved_to_pool = state.storage.upsert_leads(&entries).unwrap_or(0);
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
}

pub async fn list_lead_pool(
    State(state): State<AppState>,
    Query(q): Query<LeadPoolQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let mut entries = state.storage.list_leads(
        q.tag.as_deref(),
        q.status.as_deref(),
        q.q.as_deref(),
        q.limit.unwrap_or(500),
    )?;
    if q.exclude_dedup {
        entries.retain(|e| !state.storage.dedup_contains(e.user_id).unwrap_or(false));
    }
    let funnel = state.storage.lead_funnel_stats()?;
    Ok(Json(json!({
        "entries": entries,
        "total": funnel.total,
        "funnel": funnel,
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
    Json(req): Json<SaveLeadPoolReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.leads.is_empty() {
        return Err(AppError::bad_request("没有可保存的线索"));
    }
    let now = now_str();
    let tag_clean: String = req.tag.trim().chars().take(40).collect();
    let entries: Vec<LeadPoolEntry> = req
        .leads
        .into_iter()
        .filter(|l| l.user_id > 0)
        .map(|l| LeadPoolEntry {
            user_id: l.user_id,
            username: l.username,
            name: l.name,
            phone: l.phone,
            source_group: l.source_group,
            source: l.source,
            last_seen_label: l.last_seen_label,
            is_premium: l.is_premium,
            tag: tag_clean.clone(),
            status: "new".to_string(),
            note: String::new(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .collect();
    let storage = state.storage.clone();
    let saved = tokio::task::spawn_blocking(move || storage.upsert_leads(&entries))
        .await
        .map_err(|e| AppError::internal(format!("保存线索池线程异常: {e}")))??;
    let funnel = state.storage.lead_funnel_stats()?;
    Ok(Json(json!({ "saved": saved, "total": funnel.total, "funnel": funnel })))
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
    Path(user_id): Path<i64>,
    Json(req): Json<UpdateLeadCrmReq>,
) -> AppResult<Json<serde_json::Value>> {
    let status = match req.status.as_deref() {
        Some(s) => Some(normalize_lead_status(s)?),
        None => None,
    };
    let tag: Option<String> = req.tag.map(|s| s.trim().chars().take(40).collect());
    let note: Option<String> = req.note.map(|s| s.trim().chars().take(400).collect());
    let ok = state
        .storage
        .update_lead_crm(user_id, status, tag.as_deref(), note.as_deref())?;
    if !ok {
        return Err(AppError::not_found("线索记录不存在"));
    }
    let funnel = state.storage.lead_funnel_stats()?;
    Ok(Json(json!({ "ok": true, "funnel": funnel })))
}

#[derive(Debug, Deserialize)]
pub struct BatchUpdateLeadCrmReq {
    pub user_ids: Vec<i64>,
    pub status: Option<String>,
    pub tag: Option<String>,
}

pub async fn batch_update_lead_pool(
    State(state): State<AppState>,
    Json(req): Json<BatchUpdateLeadCrmReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.user_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要更新的线索"));
    }
    let status = match req.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(normalize_lead_status(s)?),
        None => None,
    };
    let tag: Option<String> = req.tag.map(|s| s.trim().chars().take(40).collect());
    if status.is_none() && tag.is_none() {
        return Err(AppError::bad_request("请至少指定新的跟进状态或分组标签"));
    }
    let updated = state
        .storage
        .batch_update_leads_crm(&req.user_ids, status, tag.as_deref())?;
    let funnel = state.storage.lead_funnel_stats()?;
    Ok(Json(json!({ "updated": updated, "funnel": funnel })))
}

#[derive(Debug, Deserialize)]
pub struct DeleteLeadPoolReq {
    pub user_ids: Vec<i64>,
}

pub async fn delete_lead_pool(
    State(state): State<AppState>,
    Json(req): Json<DeleteLeadPoolReq>,
) -> AppResult<Json<serde_json::Value>> {
    let removed = state.storage.delete_leads(&req.user_ids)?;
    let total = state.storage.count_leads()?;
    Ok(Json(json!({ "removed": removed, "total": total })))
}

pub async fn clear_lead_pool(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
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

fn csv_escape_cell(raw: &str) -> String {
    let mut s = raw.replace(['\r', '\n'], " ");
    if matches!(s.as_bytes().first(), Some(b'=' | b'+' | b'-' | b'@' | b'\t')) {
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
    Query(q): Query<LeadPoolQuery>,
) -> AppResult<impl IntoResponse> {
    let storage = state.storage.clone();
    let tag = q.tag;
    let status = q.status;
    let kw = q.q;
    let csv = tokio::task::spawn_blocking(move || -> AppResult<String> {
        let rows = storage.list_leads(tag.as_deref(), status.as_deref(), kw.as_deref(), 50_000)?;
        let mut out = String::from("\u{feff}user_id,username,name,phone,source_group,source,activity,premium,tag,status,note,updated_at\n");
        for r in rows {
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{},{},{},{},{}\n",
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
                csv_escape_cell(&r.note),
                csv_escape_cell(&r.updated_at),
            ));
        }
        Ok(out)
    })
    .await
    .map_err(|e| AppError::internal(format!("导出线索池 CSV 线程异常: {e}")))??;
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"lead-pool.csv\"",
            ),
        ],
        csv,
    ))
}

// ---------- 私聊关键词自动回复规则 & 任务 ----------

pub async fn list_auto_reply_rules(
    State(state): State<AppState>,
) -> AppResult<Json<Vec<AutoReplyRule>>> {
    Ok(Json(state.storage.list_auto_reply_rules()?))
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
    pub notify_on_hit: bool,
    #[serde(default = "default_ar_cooldown")]
    pub cooldown_minutes: u64,
    #[serde(default)]
    pub ai_enabled: bool,
    #[serde(default)]
    pub ai_prompt: String,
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
    Json(req): Json<SaveAutoReplyRuleReq>,
) -> AppResult<Json<AutoReplyRule>> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写自动回复规则名称"));
    }
    let reply_text = req.reply_text.trim();
    if !req.ai_enabled
        && reply_text.is_empty()
        && req.image_path.as_deref().unwrap_or("").trim().is_empty()
    {
        return Err(AppError::bad_request(
            "请填写回复文案或上传配图（或启用 AI 智能回复）",
        ));
    }
    let match_mode = match req.match_mode.as_str() {
        "regex" => "regex".to_string(),
        "any" => "any".to_string(),
        _ => "contains".to_string(),
    };
    let keywords: Vec<String> = req
        .keywords
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if match_mode != "any" && keywords.is_empty() {
        return Err(AppError::bad_request("非兜底模式请至少填写一个触发关键词"));
    }
    let exclude_keywords: Vec<String> = req
        .exclude_keywords
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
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
    if let Some(p) = req.image_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        crate::config::resolve_safe_upload_path(&state.config.uploads_dir(), p)?;
    }

    let now = now_str();
    let rule_id = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    // 编辑既有自动回复规则时保留原创建时间
    let created_at = state
        .storage
        .list_auto_reply_rules()
        .ok()
        .and_then(|list| list.into_iter().find(|r| r.id == rule_id))
        .map(|r| r.created_at)
        .unwrap_or_else(|| now.clone());
    let parse_mode = match req.parse_mode.trim() {
        "markdown" => "markdown".to_string(),
        "html" => "html".to_string(),
        _ => "plain".to_string(),
    };
    let rule = AutoReplyRule {
        id: rule_id,
        name: name.chars().take(80).collect(),
        enabled: req.enabled,
        priority: req.priority.clamp(1, 999),
        match_mode,
        keywords,
        exclude_keywords,
        reply_text: reply_text.to_string(),
        parse_mode,
        image_path: req
            .image_path
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        notify_on_hit: req.notify_on_hit,
        cooldown_minutes: req.cooldown_minutes.min(10080),
        ai_enabled: req.ai_enabled,
        ai_prompt: req.ai_prompt.trim().chars().take(4000).collect(),
        created_at,
        updated_at: now,
    };
    state.storage.upsert_auto_reply_rule(&rule)?;
    Ok(Json(rule))
}

#[derive(Debug, Deserialize)]
pub struct ToggleAutoReplyReq {
    pub enabled: bool,
}

pub async fn toggle_auto_reply_rule(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ToggleAutoReplyReq>,
) -> AppResult<Json<AutoReplyRule>> {
    let updated = state
        .storage
        .toggle_auto_reply_rule(&id, req.enabled)?
        .ok_or_else(|| AppError::not_found("自动回复规则不存在"))?;
    Ok(Json(updated))
}

pub async fn delete_auto_reply_rule(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let ok = state.storage.delete_auto_reply_rule(&id)?;
    if !ok {
        return Err(AppError::not_found("自动回复规则不存在"));
    }
    Ok(Json(json!({ "ok": true })))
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
    // 保序去重自动回复监听账号 ID，防止同一账号被重复建立两个常驻 MTProto 会话触发 AUTH_KEY_DUPLICATED
    let mut seen_ar = HashSet::new();
    let account_ids: Vec<String> = req
        .account_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_ar.insert(s.clone()))
        .collect();
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个需要开启私聊自动回复的账号"));
    }
    let rules = state.storage.list_auto_reply_rules()?;
    if !rules.iter().any(|r| r.enabled) {
        return Err(AppError::bad_request("请先创建并启用至少一条自动回复规则"));
    }
    let name = if req.name.trim().is_empty() {
        format!(
            "私聊自动回复 ({} 号) {}",
            account_ids.len(),
            chrono::Local::now().format("%H:%M")
        )
    } else {
        req.name.trim().chars().take(80).collect()
    };
    let reply_delay_secs = req.reply_delay_secs.min(60);
    let reply_delay_max = req
        .reply_delay_max
        .map(|v| v.min(120).max(reply_delay_secs));
    let active_start = req
        .active_start
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let active_end = req
        .active_end
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if active_start.is_some() != active_end.is_some() {
        return Err(AppError::bad_request(
            "自动回复值守时段需同时填写开始和结束时间（或同时留空表示 7×24 全天）。",
        ));
    }
    if let (Some(st), Some(ed)) = (&active_start, &active_end) {
        if chrono::NaiveTime::parse_from_str(st, "%H:%M").is_err()
            || chrono::NaiveTime::parse_from_str(ed, "%H:%M").is_err()
        {
            return Err(AppError::bad_request("值守时段格式无效，需为 HH:MM（如 22:00 ~ 08:30）"));
        }
    }
    let cfg = AutoReplyTaskConfig {
        account_ids,
        rule_ids: req.rule_ids,
        poll_interval_secs: req.poll_interval_secs.clamp(5, 300),
        reply_delay_secs,
        reply_delay_max,
        skip_bots: req.skip_bots,
        auto_save_lead: req.auto_save_lead,
        lead_tag: req.lead_tag.trim().chars().take(40).collect(),
        active_start,
        active_end,
        simulate_typing: req.simulate_typing,
    };
    let acc_count = cfg.account_ids.len();
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::AutoReply,
        serde_json::to_value(cfg).unwrap(),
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

pub async fn dedup_stats(State(state): State<AppState>) -> AppResult<Json<serde_json::Value>> {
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
    pub limit: Option<usize>,
}

pub async fn dedup_list(
    State(state): State<AppState>,
    Query(q): Query<DedupListQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let entries = state
        .storage
        .dedup_list(q.q.as_deref(), q.limit.unwrap_or(200))?;
    let (sent, pending) = state.storage.dedup_stats()?;
    Ok(Json(json!({
        "entries": entries,
        "sent": sent,
        "pending": pending,
        "total": sent + pending,
    })))
}

/// 导出防重账本 CSV（上限 50,000 条并附带 `X-Total-Count` / `X-Truncated` 响应头，避免静默截断）。
pub async fn dedup_export_csv(State(state): State<AppState>) -> AppResult<impl IntoResponse> {
    let storage = state.storage.clone();
    let (csv, exported, total) =
        tokio::task::spawn_blocking(move || -> AppResult<(String, usize, usize)> {
            let (sent, pending) = storage.dedup_stats()?;
            let total = sent + pending;
            let entries = storage.dedup_list(None, 50_000)?;
            let exported = entries.len();
            Ok((format_dedup_as_csv(&entries), exported, total))
        })
        .await
        .map_err(|e| AppError::internal(format!("导出防重 CSV 线程异常: {e}")))??;
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"dedup-recipients.csv\"".to_string(),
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
                if total > exported { "true" } else { "false" }.to_string(),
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

/// 批量导入防重黑名单（同时支持数字 `user_id` 与 `@username` / `t.me/username` 自动解析）。
pub async fn dedup_add_blacklist(
    State(state): State<AppState>,
    Json(req): Json<DedupBlacklistReq>,
) -> AppResult<Json<serde_json::Value>> {
    let mut seen_ids = HashSet::new();
    let mut ids: Vec<i64> = Vec::new();
    let mut usernames: Vec<String> = Vec::new();
    let mut seen_unames = HashSet::new();

    for raw in req
        .user_ids_text
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | ';' | '；'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(uid) = raw.parse::<i64>() {
            if uid > 0 && seen_ids.insert(uid) {
                ids.push(uid);
            }
            continue;
        }
        let cleaned = raw
            .trim_start_matches("https://t.me/")
            .trim_start_matches("http://t.me/")
            .trim_start_matches("t.me/")
            .trim_start_matches('@')
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .trim();
        if cleaned.len() >= 3
            && cleaned
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            if seen_unames.insert(cleaned.to_ascii_lowercase()) {
                usernames.push(cleaned.to_string());
            }
        }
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
            state.storage.get_account(aid)?
        } else {
            state
                .storage
                .list_accounts()?
                .into_iter()
                .find(|a| a.status == "可用")
                .or_else(|| {
                    state
                        .storage
                        .list_accounts()
                        .ok()
                        .and_then(|v| v.into_iter().find(|a| a.status != "登录失效"))
                })
        };
        if let Some(acc) = resolver_acc {
            let settings = state.storage.get_settings()?;
            match state.history_pool.acquire_task_session(&acc, &settings).await {
                Ok(lease) => {
                    for uname in usernames.into_iter().take(50) {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(12),
                            lease.client().resolve_username(&uname),
                        )
                        .await
                        {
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
                            _ => failed_usernames.push(format!("@{uname}")),
                        }
                    }
                }
                Err(_) => {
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
    let added = tokio::task::spawn_blocking(move || storage.dedup_add_blacklist(&ids))
        .await
        .map_err(|e| AppError::internal(format!("批量写入黑名单线程异常: {e}")))??;
    Ok(Json(json!({
        "added": added,
        "resolved_usernames": resolved_usernames,
        "failed_usernames": failed_usernames,
    })))
}

pub async fn dedup_remove(
    State(state): State<AppState>,
    Path(user_id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    let ok = state.storage.dedup_remove(user_id)?;
    Ok(Json(json!({ "removed": ok })))
}
