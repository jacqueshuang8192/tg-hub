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
use crate::models::{AutoReplyRule, BroadcastContent, TaskKind, WatchOptions};
use crate::storage::{format_dedup_as_csv, now_str};
use crate::tasks::workers::{AutoReplyTaskConfig, DirectTaskConfig};
use crate::telegram::direct_ops::{
    KeywordMatcher, ScrapeOptions, find_group_for_direct, scrape_group_leads,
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
    if !req.consent_confirmed {
        return Err(AppError::bad_request(
            "请确认本次将接收消息的成员已同意接收。",
        ));
    }
    // Photo + caption is now enabled for direct messaging!
    validate_broadcast_content(&req.content, true)?;
    crate::config::validate_content_upload_paths(&state.config.uploads_dir(), &req.content)?;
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
    pub group_id: i64,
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

/// 从指定群组采集可见成员或近期活跃发言者线索，返回去重过滤后的列表供导出或一键带入定向私发。
pub async fn scrape_leads(
    State(state): State<AppState>,
    Json(req): Json<ScrapeLeadsReq>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(&req.account_id)?
        .ok_or_else(|| AppError::not_found("读取账号不存在"))?;
    let settings = state.storage.get_settings()?;
    let managed = state
        .history_pool
        .get_or_connect(&acc, &settings)
        .await?;
    let me = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        managed.client.get_me(),
    )
    .await
    .map_err(|_| AppError::bad_request("读取线索采集账号信息超时（20s）"))?
    .map_err(|e| AppError::bad_request(crate::error::safe_invocation_error(&e)))?;
    let own_id = me.id().bare_id().unwrap_or(0);

    let require_members = !req.source.eq_ignore_ascii_case("active_senders");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (info, peer_ref) =
        find_group_for_direct(&managed.client, req.group_id, require_members, &cancel).await?;

    let opts = ScrapeOptions {
        source: req.source,
        limit: req.limit,
        require_username: req.require_username,
        exclude_bots: req.exclude_bots,
        exclude_admins: req.exclude_admins,
        exclude_dedup: req.exclude_dedup,
    };
    let (leads, stats) =
        scrape_group_leads(&managed.client, peer_ref, own_id, &opts, &state.storage).await?;

    Ok(Json(json!({
        "group_id": info.id,
        "group_title": info.title,
        "leads": leads,
        "stats": stats,
    })))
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
    #[serde(default)]
    pub image_path: Option<String>,
    #[serde(default)]
    pub notify_on_hit: bool,
    #[serde(default = "default_ar_cooldown")]
    pub cooldown_minutes: u64,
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
    if reply_text.is_empty() && req.image_path.as_deref().unwrap_or("").trim().is_empty() {
        return Err(AppError::bad_request("请填写回复文案或上传配图"));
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
    let rule = AutoReplyRule {
        id: rule_id,
        name: name.chars().take(80).collect(),
        enabled: req.enabled,
        priority: req.priority.clamp(1, 999),
        match_mode,
        keywords,
        exclude_keywords,
        reply_text: reply_text.to_string(),
        image_path: req
            .image_path
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        notify_on_hit: req.notify_on_hit,
        cooldown_minutes: req.cooldown_minutes.min(10080),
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
    let cfg = AutoReplyTaskConfig {
        account_ids,
        rule_ids: req.rule_ids,
        poll_interval_secs: req.poll_interval_secs.clamp(5, 300),
        reply_delay_secs,
        reply_delay_max,
        skip_bots: req.skip_bots,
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

/// 导出防重账本 CSV（数据库查询与大文本拼接下放至阻塞线程池，避免卡顿异步事件循环）。
pub async fn dedup_export_csv(State(state): State<AppState>) -> AppResult<impl IntoResponse> {
    let storage = state.storage.clone();
    let csv = tokio::task::spawn_blocking(move || -> AppResult<String> {
        let entries = storage.dedup_list(None, 5000)?;
        Ok(format_dedup_as_csv(&entries))
    })
    .await
    .map_err(|e| AppError::internal(format!("导出防重 CSV 线程异常: {e}")))??;
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"dedup-recipients.csv\"",
            ),
        ],
        csv,
    ))
}

#[derive(Debug, Deserialize)]
pub struct DedupBlacklistReq {
    pub user_ids_text: String,
}

/// 批量导入防重黑名单用户 ID（自动去重并下放阻塞线程池执行事务写入）。
pub async fn dedup_add_blacklist(
    State(state): State<AppState>,
    Json(req): Json<DedupBlacklistReq>,
) -> AppResult<Json<serde_json::Value>> {
    let mut seen = HashSet::new();
    let ids: Vec<i64> = req
        .user_ids_text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<i64>().ok())
        .filter(|&id| id > 0 && seen.insert(id))
        .collect();
    if ids.is_empty() {
        return Err(AppError::bad_request("请输入至少一个有效的数字用户 ID"));
    }
    let storage = state.storage.clone();
    let added = tokio::task::spawn_blocking(move || storage.dedup_add_blacklist(&ids))
        .await
        .map_err(|e| AppError::internal(format!("批量写入黑名单线程异常: {e}")))??;
    Ok(Json(json!({ "added": added })))
}

pub async fn dedup_remove(
    State(state): State<AppState>,
    Path(user_id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    let ok = state.storage.dedup_remove(user_id)?;
    Ok(Json(json!({ "removed": ok })))
}
