//! 账号对话与历史消息 HTTP 接口（对话列表、历史分页/筛选、Range 流式媒体代理、已读回执、在线回复/发图/撤回与导出）。

use std::collections::{BTreeMap, HashMap};

use axum::Json;
use axum::extract::{Extension, Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::telegram::history_ops::{
    HistoryQuery, delete_dialog_message, delete_scheduled_message, edit_dialog_message,
    fetch_account_otp_messages, fetch_all_dialogs, fetch_dialog_messages, fetch_message_media,
    fetch_scheduled_messages,
    format_messages_as_csv, format_messages_as_markdown, format_messages_as_txt,
    is_valid_dialog_action, lookup_cached_media_file,
    mark_dialog_read_with_max_id,
    normalize_mark_all_read_scope, normalize_telegram_username_input, parse_access_hash_str,
    parse_valid_schedule_date, perform_dialog_action, pin_dialog_message, react_dialog_message,
    read_file_byte_range, resolve_peer_to_dialog, sanitize_upload_filename,
    select_unread_dialogs_for_scope, send_dialog_media, send_dialog_reply,
    send_scheduled_message_now,
};

/// 统一校验对话 ID 有效性：禁止 `0` 与会触发 `.abs()`/`PeerId` 溢出的 `i64::MIN`。
#[inline]
pub(crate) fn is_valid_dialog_id(dialog_id: i64) -> bool {
    dialog_id != 0 && dialog_id != i64::MIN
}

/// 清洗写入审计日志的对话标题或消息预览，剔除换行与控制字符并按字符数截断，防止审计日志注入伪造行。
pub(crate) fn sanitize_audit_snippet(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

/// 持有并行后台子任务句柄并在 HTTP 请求取消或函数提前返回时自动中止全部未完成句柄，防止僵尸扫描堆积。
struct AbortHandlesOnDrop<T>(Vec<tokio::task::JoinHandle<T>>);

impl<T> Drop for AbortHandlesOnDrop<T> {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ListDialogsQuery {
    pub limit: Option<usize>,
    #[serde(default)]
    pub reconnect: bool,
}

/// 统一处理聊天/收件箱协议错误：遇到登录失效或冻结时立即从连接池逐出僵尸连接并回写账号状态。
async fn handle_history_rpc_err(state: &AppState, account_id: &str, err_msg: &str) {
    if let Some(issue) = crate::tasks::classify_runtime_issue_from_note(err_msg) {
        if matches!(
            issue,
            crate::tasks::AccountRuntimeIssue::AuthInvalid
                | crate::tasks::AccountRuntimeIssue::Frozen
        ) {
            state.history_pool.force_evict(account_id).await;
        }
        state
            .tasks
            .record_account_runtime_issue_from_note(account_id, err_msg);
    }
}

/// 聚合收件箱向群组/频道（`dialog_id < 0`）人工发消息/附件/投票/批量回复时，同步维护 7 日禁言拒发台账：
/// - 发送成功：立即清除陈旧的 `(account_id, dialog_id)` 禁言跳过标记，让群发/角色/搬运即刻恢复使用；
/// - 命中永久禁言/被踢/无权发言错误：立即记录进台账，防止后续自动化任务重复撞墙浪费配额；
/// - 私聊对话（`dialog_id >= 0`）：直接忽略，绝不污染群组台账。
pub(crate) fn sync_inbox_group_write_block(
    storage: &crate::storage::Storage,
    account_id: &str,
    dialog_id: i64,
    send_err: Option<&str>,
) {
    if dialog_id >= 0 {
        return;
    }
    match send_err {
        None => {
            let _ = storage.clear_engage_write_blocks(&[(account_id.to_string(), dialog_id)]);
        }
        Some(err_msg) => {
            if crate::tasks::workers::is_permanent_group_loss_note(err_msg)
                && !crate::tasks::workers::is_topic_only_loss_note(err_msg)
            {
                let _ = storage.record_engage_write_block(account_id, dialog_id, err_msg);
            }
        }
    }
}

/// 判断某启用子账号是否对当前主体可见/可作为客服派单与交接目标（防止标签隔离租户间泄露坐席名单或跨组派单）。
pub(crate) fn agent_visible_to_principal(
    principal: &AuthPrincipal,
    user: &crate::models::PanelUser,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    if user.role == "admin"
        || user.allowed_tags.is_empty()
        || user.username.eq_ignore_ascii_case(&principal.username)
    {
        return true;
    }
    user.allowed_tags.iter().any(|t| {
        let tl = t.trim().trim_start_matches('#').trim();
        !tl.is_empty()
            && principal.allowed_tags.iter().any(|allowed| {
                let al = allowed.trim().trim_start_matches('#').trim();
                !al.is_empty() && al.eq_ignore_ascii_case(tl)
            })
    })
}

/// 判断启用子账号坐席是否有权访问指定 Telegram 账号且具备客服/运营/管理员坐席角色（防止管理员或跨组操作把会话派发给看不到该账号的坐席或非坐席角色）。
pub(crate) fn panel_user_can_access_account(
    user: &crate::models::PanelUser,
    acc: &crate::models::AccountRecord,
) -> bool {
    if !user.enabled || !matches!(user.role.as_str(), "admin" | "operator" | "support") {
        return false;
    }
    if user.role == "admin" || user.allowed_tags.is_empty() {
        return true;
    }
    acc.tags.iter().any(|t| {
        let tl = t.trim().trim_start_matches('#').trim();
        !tl.is_empty()
            && user.allowed_tags.iter().any(|allowed| {
                let al = allowed.trim().trim_start_matches('#').trim();
                !al.is_empty() && al.eq_ignore_ascii_case(tl)
            })
    })
}

/// 校验发往 Telegram MTProto 的消息正文或媒体配文长度（按 UTF-16 码元计量：纯文本 4096 / 媒体配文 1024），
/// 在建立连接或上传大文件前提前拦截，避免浪费连接与上传流量。
pub(crate) fn validate_telegram_utf16_text(
    text: &str,
    max_units: usize,
    require_non_empty: bool,
    label: &str,
) -> AppResult<()> {
    let trimmed = text.trim();
    if require_non_empty && trimmed.is_empty() {
        return Err(AppError::bad_request(format!("{label}不能为空")));
    }
    let units = trimmed.encode_utf16().count();
    if units > max_units {
        return Err(AppError::bad_request(format!(
            "{label}长度 ({units}) 超过 Telegram 上限（{max_units} UTF-16 字符单位），请精简后再发送"
        )));
    }
    Ok(())
}

/// 校验并标准化收件箱回访提醒时间（空串清空；支持 `YYYY-MM-DD HH:MM[:SS]`、`YYYY-MM-DDTHH:MM[:SS]` 或 `YYYY-MM-DD`）。
pub(crate) fn normalize_follow_up_at(raw: &str) -> AppResult<String> {
    let cleaned = raw.trim().replace('T', " ");
    if cleaned.is_empty() {
        return Ok(String::new());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&cleaned, "%Y-%m-%d %H:%M") {
        return Ok(dt.format("%Y-%m-%d %H:%M").to_string());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&cleaned, "%Y-%m-%d %H:%M:%S") {
        return Ok(dt.format("%Y-%m-%d %H:%M").to_string());
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(&cleaned, "%Y-%m-%d") {
        return Ok(format!("{} 09:00", d.format("%Y-%m-%d")));
    }
    Err(AppError::bad_request(
        "回访提醒时间格式无效，请使用 YYYY-MM-DD HH:MM 格式（留空可清除提醒）",
    ))
}

/// 客服在收件箱回复消息后自动执行双闭环：
/// 1. 若允许自动认领（人类操作员而非 Open API Key）且该对话尚无人认领，自动认领为当前客服（`status = "following"`），防多客服抢答撞单；
/// 2. 若目标为正整数私聊用户且已存在于本地 CRM 线索池，自动推进其状态至 `replied`（不降级已转化/已忽略）。
pub(crate) fn auto_claim_and_advance_crm(
    state: &AppState,
    account_id: &str,
    dialog_id: i64,
    operator_username: &str,
    allow_auto_claim: bool,
) -> (Option<crate::models::DialogNoteRecord>, bool) {
    let mut auto_claimed = None;
    let op = operator_username.trim();
    if allow_auto_claim && !op.is_empty() && dialog_id != 0 {
        // 原子条件认领：仅当记录不存在或 assignee 为空时认领，防止多客服并发回复相互覆写归属
        if let Ok(Some(rec)) = state.storage.claim_unclaimed_dialog_note(
            account_id,
            dialog_id,
            op,
            &crate::storage::now_str(),
        ) {
            auto_claimed = Some(rec);
        }
    }
    let crm_advanced = if dialog_id > 0 {
        state
            .storage
            .advance_lead_status_if_present(dialog_id, "replied")
            .unwrap_or(false)
    } else {
        false
    };
    if crm_advanced {
        crate::notify::emit_business_event_async(
            state.storage.clone(),
            "lead_status_changed",
            json!({
                "user_id": dialog_id,
                "status": "replied",
                "source": "inbox_reply",
                "account_id": account_id,
                "operator": op,
            }),
        );
    }
    (auto_claimed, crm_advanced)
}

pub async fn list_dialogs(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<ListDialogsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;

    if q.reconnect {
        // 仅在空闲或已断线时逐出重连；若后台任务正持有存活长连接则安全复用，防止并发双连引发 AUTH_KEY_DUPLICATED
        let _ = state.history_pool.evict(&account_id).await;
    }
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    // 限制单次拉取对话上限为 1000 条，防止恶意传参导致全量拉取触发 FloodWait 或 OOM
    let dialog_limit = q.limit.unwrap_or(300).clamp(1, 1000);
    let (dialogs, peer_refs, complete) =
        match fetch_all_dialogs(&managed.client, dialog_limit, &state.shutdown_cancel).await {
        Ok(v) => v,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    state.history_pool.save_peer_refs(&acc.id, peer_refs).await;

    let mut private_cnt = 0usize;
    let mut group_cnt = 0usize;
    let mut channel_cnt = 0usize;
    let mut bot_cnt = 0usize;
    for d in &dialogs {
        match d.dialog_type.as_str() {
            "private" => private_cnt += 1,
            "group" => group_cnt += 1,
            "channel" => channel_cnt += 1,
            "bot" => bot_cnt += 1,
            _ => {}
        }
    }

    Ok(Json(json!({
        "account_id": acc.id,
        "account_phone": acc.phone,
        "dialogs": dialogs,
        "complete": complete,
        "counts": {
            "all": dialogs.len(),
            "private": private_cnt,
            "group": group_cnt,
            "channel": channel_cnt,
            "bot": bot_cnt,
        }
    })))
}

#[derive(Debug, Deserialize)]
pub struct ListMessagesQuery {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset_id: i32,
    #[serde(default)]
    pub min_id: i32,
    pub q: Option<String>,
    #[serde(default)]
    pub media_filter: Option<String>,
    pub date_from: Option<i64>,
    pub date_to: Option<i64>,
}

pub async fn list_messages(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<ListMessagesQuery>,
) -> AppResult<Json<crate::telegram::history_ops::MessagesPage>> {
    if !is_valid_dialog_id(q.dialog_id) {
        return Err(AppError::bad_request("缺少有效的对话 ID"));
    }
    if let (Some(from), Some(to)) = (q.date_from, q.date_to) {
        if from > to {
            return Err(AppError::bad_request("开始时间不能晚于结束时间"));
        }
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };

    let access_hash = parse_access_hash_str(&q.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, q.dialog_id, access_hash)
        .await?;

    let hq = HistoryQuery {
        limit: q.limit.unwrap_or(50).clamp(1, 200),
        offset_id: q.offset_id,
        min_id: q.min_id,
        query: q.q,
        media_filter: q.media_filter,
        date_from: q.date_from,
        date_to: q.date_to,
    };
    let page =
        match fetch_dialog_messages(&managed.client, peer_ref, &hq, &state.shutdown_cancel).await {
        Ok(p) => p,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    Ok(Json(page))
}

#[derive(Debug, Deserialize)]
pub struct MarkReadReq {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    #[serde(default)]
    pub max_id: Option<i32>,
}

pub async fn mark_read(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<MarkReadReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.dialog_id) {
        return Err(AppError::bad_request("缺少有效的对话 ID"));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, access_hash)
        .await?;
    if let Err(e) = mark_dialog_read_with_max_id(&managed.client, peer_ref, req.max_id).await {
        handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
        return Err(e);
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Default, Deserialize)]
pub struct MarkAllDialogsReadReq {
    /// 清理范围：`"all"`（默认）| `"private"` | `"group"` | `"channel"` | `"bot"`
    #[serde(default)]
    pub scope: Option<String>,
    /// 单批最多清理对话数（默认 100，限制 1..=100 防止触发 FloodWait）
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 一键将该账号指定分类下的全部未读对话标为已读（默认上限 100 条、100ms 温和节流，清理频道/群组噪音红点）。
pub async fn mark_all_dialogs_read(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<MarkAllDialogsReadReq>,
) -> AppResult<Json<serde_json::Value>> {
    let scope = normalize_mark_all_read_scope(req.scope.as_deref())?;
    let max_count = req.limit.unwrap_or(100).clamp(1, 100);
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let (dialogs, refs, _complete) =
        match fetch_all_dialogs(&managed.client, 300, &state.shutdown_cancel).await {
            Ok(v) => v,
            Err(e) => {
                handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
                return Err(e);
            }
        };
    state.history_pool.save_peer_refs(&acc.id, refs.clone()).await;

    let total_unread_found = dialogs
        .iter()
        .filter(|d| d.unread_count > 0 && (scope == "all" || d.dialog_type == scope))
        .count();
    let max_id_by_dialog: HashMap<i64, i32> = dialogs
        .iter()
        .filter(|d| d.last_message_id > 0)
        .map(|d| (d.dialog_id, d.last_message_id))
        .collect();
    let target_ids = select_unread_dialogs_for_scope(&dialogs, scope, max_count);
    let mut marked_ids: Vec<i64> = Vec::new();
    let mut failed_count = 0usize;

    for (idx, did) in target_ids.into_iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        if idx > 0 {
            tokio::select! {
                biased;
                _ = state.shutdown_cancel.cancelled() => break,
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
            }
        }
        let Some(&pref) = refs.get(&did) else {
            failed_count += 1;
            continue;
        };
        let target_max_id = max_id_by_dialog.get(&did).copied();
        match mark_dialog_read_with_max_id(&managed.client, pref, target_max_id).await {
            Ok(()) => marked_ids.push(did),
            Err(e) => {
                failed_count += 1;
                let msg = e.to_string();
                handle_history_rpc_err(&state, &acc.id, &msg).await;
                let lower = msg.to_ascii_lowercase();
                if lower.contains("flood")
                    || lower.contains("auth_key")
                    || lower.contains("frozen")
                    || lower.contains("deactivated")
                {
                    break;
                }
            }
        }
    }

    let marked_count = marked_ids.len();
    if marked_count > 0 {
        state.tasks.append_audit_log(
            &acc.phone,
            "一键全部标为已读",
            "成功",
            &format!("范围: {scope}，已清理 {marked_count} 个未读对话（失败 {failed_count}）"),
            &principal.username,
        );
    }
    let scope_label = match scope {
        "private" => "私聊",
        "group" => "群聊",
        "channel" => "频道",
        "bot" => "机器人",
        _ => "全部会话",
    };
    let message = if total_unread_found == 0 {
        format!("当前「{scope_label}」没有未读对话")
    } else if failed_count == 0 {
        format!("已将「{scope_label}」中 {marked_count} 个未读对话标为已读")
    } else {
        format!(
            "已将「{scope_label}」中 {marked_count} 个对话标为已读，另有 {failed_count} 个跳过/受限"
        )
    };
    Ok(Json(json!({
        "ok": true,
        "scope": scope,
        "total_unread_found": total_unread_found,
        "marked_count": marked_count,
        "failed_count": failed_count,
        "marked_dialog_ids": marked_ids,
        "message": message,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ResolveDialogReq {
    pub username: String,
}

pub async fn resolve_dialog(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<ResolveDialogReq>,
) -> AppResult<Json<serde_json::Value>> {
    let is_saved_alias = crate::telegram::history_ops::is_saved_messages_alias(&req.username);
    let is_phone = crate::telegram::history_ops::normalize_telegram_phone_input(&req.username).is_some();
    if !is_saved_alias && !is_phone && normalize_telegram_username_input(&req.username).len() < 3 {
        return Err(AppError::bad_request(
            "请输入有效的 @用户名（至少 3 字符）、国际手机号（如 +86138...）或 me（直达收藏夹）",
        ));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let (summary, pref) = match resolve_peer_to_dialog(&managed.client, &req.username).await {
        Ok(v) => v,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let mut map = HashMap::new();
    map.insert(summary.dialog_id, pref);
    state.history_pool.save_peer_refs(&acc.id, map).await;
    Ok(Json(json!({ "dialog": summary })))
}

#[derive(Debug, Deserialize)]
pub struct DeleteMsgQuery {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
}

/// 撤回/删除单条历史消息，并写入带 RBAC 操作人标识的审计日志。
pub async fn delete_message(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, msg_id)): Path<(String, i32)>,
    Query(q): Query<DeleteMsgQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(q.dialog_id) || msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的对话 ID 或消息 ID"));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&q.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, q.dialog_id, access_hash)
        .await?;
    let deleted = match delete_dialog_message(&managed.client, peer_ref, msg_id).await {
        Ok(n) => n,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    state.tasks.append_audit_log(
        &acc.phone,
        "撤回历史消息",
        "成功",
        &format!("对话 {} · 消息 #{msg_id}", q.dialog_id),
        &principal.username,
    );
    Ok(Json(json!({ "deleted": deleted })))
}

/// 查询指定对话当前挂在 Telegram 服务端的待发原生定时消息队列（`messages.getScheduledHistory`）。
pub async fn list_scheduled_messages(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<DeleteMsgQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(q.dialog_id) {
        return Err(AppError::bad_request("缺少有效的对话 ID"));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&q.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, q.dialog_id, access_hash)
        .await?;
    let messages = match fetch_scheduled_messages(&managed.client, peer_ref).await {
        Ok(list) => list,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    Ok(Json(json!({ "messages": messages })))
}

/// 取消并删除单条尚未发出的 Telegram 原生定时发送消息，并记录审计日志。
pub async fn delete_scheduled_message_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, msg_id)): Path<(String, i32)>,
    Query(q): Query<DeleteMsgQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(q.dialog_id) || msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的对话 ID 或定时消息 ID"));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&q.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, q.dialog_id, access_hash)
        .await?;
    if let Err(e) = delete_scheduled_message(&managed.client, peer_ref, msg_id).await {
        handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
        return Err(e);
    }
    state.tasks.append_audit_log(
        &acc.phone,
        "撤回定时消息",
        "成功",
        &format!("对话 {} · 定时消息 #{msg_id}", q.dialog_id),
        &principal.username,
    );
    Ok(Json(json!({ "deleted": msg_id })))
}

/// 立即发出单条尚未到点的 Telegram 原生定时消息（`messages.sendScheduledMessages`），并记录审计日志。
pub async fn send_scheduled_message_now_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, msg_id)): Path<(String, i32)>,
    Query(q): Query<DeleteMsgQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(q.dialog_id) || msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的对话 ID 或定时消息 ID"));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&q.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, q.dialog_id, access_hash)
        .await?;
    if let Err(e) = send_scheduled_message_now(&managed.client, peer_ref, msg_id).await {
        handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
        return Err(e);
    }
    state.tasks.append_audit_log(
        &acc.phone,
        "立即发送定时消息",
        "成功",
        &format!("对话 {} · 定时消息 #{msg_id}", q.dialog_id),
        &principal.username,
    );
    Ok(Json(json!({ "sent": msg_id })))
}

#[derive(Debug, Deserialize)]
pub struct AccountOtpQuery {
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 账号管理一键读取 777000 官方登录验证码（仅 admin / operator 可访问且严格遵循账号标签隔离）。
pub async fn get_account_otp_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<AccountOtpQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let limit = q.limit.unwrap_or(5).clamp(1, 10);
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    // 仅复用已缓存的真实 777000 PeerRef（绝不调用 resolve_peer_ref 合成 access_hash=0 兜底对象，以免跳过 iter_dialogs 真实探测导致 USER_ID_INVALID）
    let cached_peer = state
        .history_pool
        .get_cached_peer_ref(&acc.id, 777000)
        .await;
    let (discovered_peer, messages) = match fetch_account_otp_messages(
        &managed.client,
        cached_peer,
        limit,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    if let Some(pref) = discovered_peer {
        let mut map = HashMap::with_capacity(1);
        map.insert(777000i64, pref);
        state.history_pool.save_peer_refs(&acc.id, map).await;
    }
    let latest_with_code = messages.iter().find(|m| m.code.is_some());
    let latest_code = latest_with_code.and_then(|m| m.code.clone());
    let latest_date = latest_with_code.map(|m| m.date.clone());
    state.tasks.append_audit_log(
        &acc.phone,
        "读取 777000 验证码",
        "成功",
        &format!(
            "读取 {} 条官方通知（{}）",
            messages.len(),
            if latest_code.is_some() {
                "已提取最新验证码"
            } else {
                "未发现验证码"
            }
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "account_id": acc.id,
        "account_label": acc.display_label(),
        "phone": acc.phone,
        "latest_code": latest_code,
        "latest_date": latest_date,
        "messages": messages,
    })))
}

#[derive(Debug, Deserialize)]
pub struct DialogActionReq {
    pub dialog_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
    /// `"archive"` | `"unarchive"` | `"mute"` | `"unmute"` | `"block"` | `"unblock"`
    pub action: String,
    #[serde(default)]
    pub dialog_title: String,
    #[serde(default)]
    pub max_id: Option<i32>,
}

/// 对当前收件箱对话执行原生 Telegram 归档、静音或拉黑/解封操作，并记录审计日志。
pub async fn dialog_action_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<DialogActionReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.dialog_id) {
        return Err(AppError::bad_request("缺少有效的对话 ID"));
    }
    let action = req.action.trim().to_ascii_lowercase();
    if !is_valid_dialog_action(&action) {
        return Err(AppError::bad_request(
            "不支持的对话动作，仅支持 archive / unarchive / mute / unmute / pin / unpin / mark_unread / mark_read / clear_mentions_reactions / block / unblock / ttl_off / ttl_1d / ttl_7d / ttl_30d",
        ));
    }
    if (action == "block" || action.starts_with("ttl_")) && req.dialog_id == 777000 {
        return Err(AppError::bad_request(
            "禁止对 Telegram 777000 官方通知号执行拉黑或消息自毁操作",
        ));
    }
    if matches!(action.as_str(), "block" | "unblock") && req.dialog_id < 0 {
        return Err(AppError::bad_request("仅私聊个人/机器人支持 Telegram 原生拉黑或解封"));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, access_hash)
        .await?;
    let label = match perform_dialog_action(&managed.client, peer_ref, &action, req.max_id).await {
        Ok(lbl) => lbl,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let clean_title = sanitize_audit_snippet(&req.dialog_title, 60);
    let target_desc = if clean_title.is_empty() {
        format!("对话 {}", req.dialog_id)
    } else {
        format!("{clean_title} ({})", req.dialog_id)
    };
    state.tasks.append_audit_log(
        &acc.phone,
        label,
        "成功",
        &target_desc,
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "action": action,
        "label": label,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SendPollMsgReq {
    pub dialog_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
    pub poll: crate::models::BroadcastPollConfig,
    #[serde(default)]
    pub is_broadcast: bool,
    #[serde(default)]
    pub silent: bool,
    #[serde(default)]
    pub schedule_date: Option<i64>,
    #[serde(default)]
    pub dialog_title: String,
}

/// 在群组/超级群/频道会话中直接发送一条 Telegram 原生投票或知识问答（支持可选定时发送）。
pub async fn send_poll_message_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<SendPollMsgReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.dialog_id >= 0 || req.dialog_id == i64::MIN {
        return Err(AppError::bad_request(
            "Telegram 仅支持在群组、超级群或频道中发起原生投票（个人私聊不支持）",
        ));
    }
    crate::telegram::parser::validate_poll_config(&req.poll)?;
    let schedule_ts = parse_valid_schedule_date(req.schedule_date)?;
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, access_hash)
        .await?;
    let clean_opts: Vec<String> = req
        .poll
        .options
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(10)
        .collect();
    let mid = match tokio::time::timeout(
        std::time::Duration::from_secs(20),
        crate::telegram::broadcast_ops::send_poll_message(
            &managed.client,
            peer_ref,
            &req.poll,
            req.poll.question.trim(),
            &clean_opts,
            req.is_broadcast,
            None,
            req.silent,
            schedule_ts,
        ),
    )
    .await
    {
        Ok(Ok(id)) => {
            sync_inbox_group_write_block(&state.storage, &acc.id, req.dialog_id, None);
            id
        }
        Ok(Err(e)) => {
            let msg = crate::error::safe_invocation_error(&e);
            handle_history_rpc_err(&state, &acc.id, &msg).await;
            sync_inbox_group_write_block(&state.storage, &acc.id, req.dialog_id, Some(&msg));
            return Err(AppError::bad_request(msg));
        }
        Err(_) => return Err(AppError::bad_request("发送原生投票超时")),
    };
    let clean_title = sanitize_audit_snippet(&req.dialog_title, 60);
    let target_desc = if clean_title.is_empty() {
        format!("对话 {}", req.dialog_id)
    } else {
        format!("{clean_title} ({})", req.dialog_id)
    };
    state.tasks.append_audit_log(
        &acc.phone,
        if schedule_ts.is_some() {
            "定时发送原生投票"
        } else {
            "发送原生投票"
        },
        "成功",
        &format!(
            "{target_desc} · {}（{} 选项）",
            sanitize_audit_snippet(&req.poll.question, 40),
            clean_opts.len()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "msg_id": mid,
        "scheduled": schedule_ts.is_some(),
    })))
}

#[derive(Debug, Deserialize)]
pub struct EditMsgReq {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    pub text: String,
    #[serde(default)]
    pub dialog_title: String,
    /// 可选富文本解析模式：`plain` | `markdown` | `html`（默认 `plain`）
    #[serde(default)]
    pub parse_mode: String,
}

/// 编辑自己已发送的单条消息（客服发错字就地修正，支持 plain / markdown / html 富文本），并写入带 RBAC 操作人标识的审计日志。
pub async fn edit_message(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, msg_id)): Path<(String, i32)>,
    Json(req): Json<EditMsgReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.dialog_id) || msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的对话 ID 或消息 ID"));
    }
    validate_telegram_utf16_text(&req.text, 4096, true, "编辑后的消息内容")?;
    let parse_mode = normalize_inbox_batch_parse_mode(&req.parse_mode)?;
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, access_hash)
        .await?;
    if let Err(e) = edit_dialog_message(&managed.client, peer_ref, msg_id, &req.text, parse_mode).await {
        handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
        return Err(e);
    }
    let clean_title = sanitize_audit_snippet(&req.dialog_title, 80);
    let target_desc = if clean_title.is_empty() {
        format!("对话 {}", req.dialog_id)
    } else {
        clean_title
    };
    let preview = sanitize_audit_snippet(&req.text, 60);
    state.tasks.append_audit_log(
        &acc.phone,
        &format!("编辑已发消息 · {target_desc}"),
        "成功",
        &format!("#{msg_id} → {preview}"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "text": req.text.trim() })))
}

#[derive(Debug, Deserialize)]
pub struct SendReplyReq {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    pub text: String,
    pub reply_to_id: Option<i32>,
    #[serde(default)]
    pub dialog_title: String,
    /// 可选 Telegram 原生定时发送时间戳（Unix 秒，须晚于当前时刻至少 60 秒且不超过 365 天）
    #[serde(default)]
    pub schedule_date: Option<i64>,
    /// 可选：静默无声发送（对方不响提示音）
    #[serde(default)]
    pub silent: bool,
    /// 可选：关闭消息内链接的网页预览卡片
    #[serde(default)]
    pub no_webpage: bool,
    /// 可选富文本解析模式：`plain` | `markdown` | `html`（默认 `plain`）
    #[serde(default)]
    pub parse_mode: String,
}

/// 在线回复文字消息（支持 plain / markdown / html 富文本），并记录具体操作人（便于多客服共用聚合收件箱时的审计追溯）。
pub async fn send_message(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<SendReplyReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.dialog_id) {
        return Err(AppError::bad_request("缺少有效的对话 ID"));
    }
    if req.dialog_id == 777000 {
        return Err(AppError::bad_request(
            "Telegram 777000 官方通知号为只读服务号，不支持发送回复",
        ));
    }
    validate_telegram_utf16_text(&req.text, 4096, true, "消息内容")?;
    let parse_mode = normalize_inbox_batch_parse_mode(&req.parse_mode)?;
    let valid_sched = parse_valid_schedule_date(req.schedule_date)?;
    let scheduled_ts = valid_sched.and_then(|_| req.schedule_date.filter(|&v| v > 0));
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };

    let access_hash = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, access_hash)
        .await?;

    let msg = match send_dialog_reply(
        &managed.client,
        peer_ref,
        &req.text,
        parse_mode,
        req.reply_to_id.filter(|&id| id > 0),
        scheduled_ts,
        req.silent,
        req.no_webpage,
    )
    .await
    {
        Ok(m) => {
            sync_inbox_group_write_block(&state.storage, &acc.id, req.dialog_id, None);
            m
        }
        Err(e) => {
            let err_s = e.to_string();
            handle_history_rpc_err(&state, &acc.id, &err_s).await;
            sync_inbox_group_write_block(&state.storage, &acc.id, req.dialog_id, Some(&err_s));
            return Err(e);
        }
    };
    let (auto_claimed, crm_advanced) = auto_claim_and_advance_crm(
        &state,
        &acc.id,
        req.dialog_id,
        &principal.username,
        principal.api_key_id.is_none(),
    );

    let clean_title = sanitize_audit_snippet(&req.dialog_title, 80);
    let target_desc = if clean_title.is_empty() {
        format!("对话 {}", req.dialog_id)
    } else {
        clean_title
    };
    let preview = sanitize_audit_snippet(&req.text, 60);
    let audit_action = if scheduled_ts.is_some() {
        format!("定时回复 · {target_desc}")
    } else {
        format!("在线回复 · {target_desc}")
    };
    state.tasks.append_audit_log(
        &acc.phone,
        &audit_action,
        "成功",
        &preview,
        &principal.username,
    );

    Ok(Json(json!({
        "message": msg,
        "scheduled": scheduled_ts.is_some(),
        "schedule_date": scheduled_ts,
        "auto_claimed": auto_claimed,
        "crm_advanced": crm_advanced,
    })))
}

#[derive(Debug, Deserialize)]
pub struct MediaQuery {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    #[serde(default)]
    pub download: bool,
}

/// 按 RFC 9110 解析单个 HTTP `Range: bytes=...` 请求头，支持标准范围 `start-end`、开放尾部 `start-` 与后缀范围 `-suffix`。
/// 返回 `Some(Ok((start, end)))` 表示有效闭区间，`Some(Err(()))` 表示越界或语法不可满足（应返回 416），`None` 表示无有效 `bytes=` 前缀（回退整包 200）。
pub fn parse_byte_range(range_header: &str, total: usize) -> Option<Result<(usize, usize), ()>> {
    let spec = range_header.trim().strip_prefix("bytes=")?;
    // 仅处理单个范围段，忽略逗号分隔的多段（回退 200）
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    if total == 0 {
        return Some(Err(()));
    }
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        // 后缀范围 `bytes=-N`：取最后 N 字节
        let suffix = match end_s.parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => return Some(Err(())),
        };
        let start = total.saturating_sub(suffix);
        return Some(Ok((start, total - 1)));
    }
    let start = match start_s.parse::<usize>() {
        Ok(v) => v,
        Err(_) => return Some(Err(())),
    };
    if start >= total {
        return Some(Err(()));
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        match end_s.parse::<usize>() {
            Ok(v) => v.min(total - 1),
            Err(_) => return Some(Err(())),
        }
    };
    if start > end {
        return Some(Err(()));
    }
    Some(Ok((start, end)))
}

/// 按 RFC 5987 构造兼容中英文的 `Content-Disposition` 响应头，同时提供 ASCII 兜底名与 UTF-8 百分号编码原名。
pub fn build_content_disposition(inline: bool, filename: &str) -> String {
    let trimmed = filename.trim();
    let base = if trimmed.is_empty() {
        "download.bin"
    } else {
        trimmed
    };
    let ascii_fallback: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ascii_fallback = if ascii_fallback.trim_matches('_').is_empty() {
        "download.bin".to_string()
    } else {
        ascii_fallback
    };

    // RFC 5987 attr-char 百分号编码
    let mut encoded = String::with_capacity(base.len() * 3);
    for &b in base.as_bytes() {
        let is_attr_char = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'&'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            );
        if is_attr_char {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }

    let kind = if inline { "inline" } else { "attachment" };
    format!("{kind}; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
}

/// 对外部 Telegram 附件的响应头做同源 XSS 防护：
/// - 仅允许安全位图、音频与视频类型 `inline` 预览（且受 `force_download` 约束）；
/// - 任何可执行脚本类型（HTML/SVG/XML/JS）均强制降级为 `application/octet-stream` 并以 `attachment` 下载。
pub fn sanitize_media_response(raw_content_type: &str, force_download: bool) -> (String, bool) {
    let base_ct = raw_content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let is_safe_inline = matches!(
        base_ct.as_str(),
        "image/jpeg"
            | "image/jpg"
            | "image/png"
            | "image/webp"
            | "image/gif"
            | "image/avif"
            | "image/bmp"
            | "video/mp4"
            | "video/webm"
            | "video/quicktime"
            | "video/ogg"
            | "audio/mpeg"
            | "audio/ogg"
            | "audio/mp4"
            | "audio/wav"
            | "audio/webm"
            | "audio/aac"
            | "audio/flac"
    );
    if is_safe_inline {
        return (base_ct, !force_download);
    }

    // 拦截潜在主动内容类型，避免在同源浏览器标签中被直接渲染执行脚本
    let is_active_web_type = base_ct.is_empty()
        || base_ct.contains("html")
        || base_ct.contains("svg")
        || base_ct.contains("xml")
        || base_ct.contains("javascript")
        || base_ct.contains("ecmascript");
    let safe_ct = if is_active_web_type {
        "application/octet-stream".to_string()
    } else {
        base_ct
    };
    (safe_ct, false)
}

pub async fn get_message_media(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, msg_id)): Path<(String, i32)>,
    Query(q): Query<MediaQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    if !is_valid_dialog_id(q.dialog_id) || msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的对话 ID 或消息 ID"));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let cache_dir = state.config.media_cache_dir();
    // 纵深防御：为外部媒体响应叠加严格沙箱 CSP，阻断任何脚本或同源凭据访问
    let media_csp = "default-src 'none'; media-src 'self'; img-src 'self'; sandbox".to_string();

    // 优先命中本地磁盘媒体缓存：无需建立 Telegram 连接，且 Range 请求仅按区间读取字节，避免 25MB 视频重复全量载入内存
    if let Some(cached) =
        lookup_cached_media_file(&cache_dir, &acc.id, q.dialog_id, msg_id).await
    {
        let (safe_ct, allow_inline) = sanitize_media_response(&cached.content_type, q.download);
        let disp = build_content_disposition(allow_inline, &cached.filename);
        let total = cached.total_bytes;

        if let Some(range_val) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            if let Some(parsed) = parse_byte_range(range_val, total) {
                match parsed {
                    Ok((start, end)) => {
                        let expected_len = (end - start + 1) as usize;
                        match read_file_byte_range(&cached.bin_path, start, end).await {
                            Ok(slice) if slice.len() == expected_len => {
                                let content_range = format!("bytes {start}-{end}/{total}");
                                return Ok((
                                    StatusCode::PARTIAL_CONTENT,
                                    [
                                        (header::CONTENT_TYPE, safe_ct),
                                        (header::CONTENT_DISPOSITION, disp),
                                        (header::ACCEPT_RANGES, "bytes".to_string()),
                                        (header::CONTENT_RANGE, content_range),
                                        (header::CONTENT_LENGTH, slice.len().to_string()),
                                        (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
                                        (header::CONTENT_SECURITY_POLICY, media_csp),
                                    ],
                                    slice,
                                )
                                    .into_response());
                            }
                            Ok(_) | Err(_) => {
                                // 本地缓存文件在并发淘汰中被删除或截断，平滑回退至 Telegram 重新拉取，避免误报 500 或帧错位
                            }
                        }
                    }
                    Err(()) => {
                        return Ok((
                            StatusCode::RANGE_NOT_SATISFIABLE,
                            [(header::CONTENT_RANGE, format!("bytes */{total}"))],
                        )
                            .into_response());
                    }
                }
            }
        }

        if let Ok(bytes) = tokio::fs::read(&cached.bin_path).await {
            if bytes.len() == total {
                return Ok((
                    [
                        (header::CONTENT_TYPE, safe_ct),
                        (header::CONTENT_DISPOSITION, disp),
                        (header::ACCEPT_RANGES, "bytes".to_string()),
                        (header::CONTENT_LENGTH, bytes.len().to_string()),
                        (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
                        (header::CONTENT_SECURITY_POLICY, media_csp),
                    ],
                    bytes,
                )
                    .into_response());
            }
        }
    }

    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };

    let access_hash = parse_access_hash_str(&q.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, q.dialog_id, access_hash)
        .await?;

    let media = match fetch_message_media(
        &managed.client,
        &acc.id,
        q.dialog_id,
        peer_ref,
        msg_id,
        &cache_dir,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };

    let (safe_ct, allow_inline) = sanitize_media_response(&media.content_type, q.download);
    let disp = build_content_disposition(allow_inline, &media.filename);

    let total = media.bytes.len();
    // 按 RFC 9110 处理 HTML5 <video>/<audio> 的 Range 流式拖动请求
    if let Some(range_val) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(parsed) = parse_byte_range(range_val, total) {
            match parsed {
                Ok((start, end)) => {
                    let slice = media.bytes[start..=end].to_vec();
                    let content_range = format!("bytes {start}-{end}/{total}");
                    return Ok((
                        StatusCode::PARTIAL_CONTENT,
                        [
                            (header::CONTENT_TYPE, safe_ct),
                            (header::CONTENT_DISPOSITION, disp),
                            (header::ACCEPT_RANGES, "bytes".to_string()),
                            (header::CONTENT_RANGE, content_range),
                            (header::CONTENT_LENGTH, slice.len().to_string()),
                            (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
                            (header::CONTENT_SECURITY_POLICY, media_csp),
                        ],
                        slice,
                    )
                        .into_response());
                }
                Err(()) => {
                    return Ok((
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        [(header::CONTENT_RANGE, format!("bytes */{total}"))],
                    )
                        .into_response());
                }
            }
        }
    }

    Ok((
        [
            (header::CONTENT_TYPE, safe_ct),
            (header::CONTENT_DISPOSITION, disp),
            (header::ACCEPT_RANGES, "bytes".to_string()),
            (header::CONTENT_LENGTH, total.to_string()),
            (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
            (header::CONTENT_SECURITY_POLICY, media_csp),
        ],
        media.bytes,
    )
        .into_response())
}

/// 在线发送图片或文档附件，并记录具体操作人审计日志。
pub async fn send_media_message(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    mut multipart: Multipart,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;

    let mut dialog_id: Option<i64> = None;
    let mut access_hash: Option<i64> = None;
    let mut reply_to_id: Option<i32> = None;
    let mut schedule_date: Option<i64> = None;
    let mut as_file = false;
    let mut silent = false;
    let mut spoiler = false;
    let mut parse_mode_raw = String::new();
    let mut text = String::new();
    let mut dialog_title = String::new();
    let mut file_name = String::from("attachment.bin");
    let mut file_bytes: Vec<u8> = Vec::new();
    let mut has_file = false;
    let mut field_count: usize = 0;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传解析失败: {e}")))?
    {
        field_count += 1;
        if field_count > 32 {
            return Err(AppError::bad_request("上传表单字段数量过多"));
        }
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "dialog_id" => {
                let v = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 dialog_id 失败: {e}")))?;
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    dialog_id = Some(
                        trimmed
                            .parse::<i64>()
                            .map_err(|_| AppError::bad_request("目标对话 dialog_id 必须为整数"))?,
                    );
                }
            }
            "access_hash" => {
                let v = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 access_hash 失败: {e}")))?;
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    access_hash = Some(
                        trimmed
                            .parse::<i64>()
                            .map_err(|_| AppError::bad_request("access_hash 必须为整数"))?,
                    );
                }
            }
            "reply_to_id" => {
                let v = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 reply_to_id 失败: {e}")))?;
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    let parsed = trimmed
                        .parse::<i32>()
                        .map_err(|_| AppError::bad_request("回复目标消息 reply_to_id 必须为整数"))?;
                    if parsed < 0 {
                        return Err(AppError::bad_request("回复目标消息 reply_to_id 不能为负数"));
                    }
                    reply_to_id = if parsed > 0 { Some(parsed) } else { None };
                }
            }
            "schedule_date" => {
                let v = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 schedule_date 失败: {e}")))?;
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    schedule_date = Some(
                        trimmed
                            .parse::<i64>()
                            .map_err(|_| AppError::bad_request("定时发送 schedule_date 必须为 Unix 秒级时间戳整数"))?,
                    );
                }
            }
            "as_file" => {
                let v = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 as_file 失败: {e}")))?;
                let low = v.trim().to_ascii_lowercase();
                as_file = matches!(low.as_str(), "1" | "true" | "yes" | "on");
            }
            "silent" => {
                let v = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 silent 失败: {e}")))?;
                let low = v.trim().to_ascii_lowercase();
                silent = matches!(low.as_str(), "1" | "true" | "yes" | "on");
            }
            "spoiler" => {
                let v = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 spoiler 失败: {e}")))?;
                let low = v.trim().to_ascii_lowercase();
                spoiler = matches!(low.as_str(), "1" | "true" | "yes" | "on");
            }
            "parse_mode" => {
                parse_mode_raw = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 parse_mode 失败: {e}")))?;
            }
            "text" => {
                text = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取附件配文失败: {e}")))?;
            }
            "dialog_title" => {
                dialog_title = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 dialog_title 失败: {e}")))?;
            }
            "file" => {
                if has_file {
                    continue;
                }
                if let Some(fnm) = field.file_name() {
                    file_name = sanitize_upload_filename(fnm, "attachment.bin");
                }
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取附件失败: {e}")))?;
                if bytes.len() > 25 * 1024 * 1024 {
                    return Err(AppError::bad_request("单次发送的聊天附件不能超过 25 MB"));
                }
                file_bytes = bytes.to_vec();
                has_file = true;
            }
            _ => {}
        }
    }

    let did = dialog_id
        .filter(|&v| is_valid_dialog_id(v))
        .ok_or_else(|| AppError::bad_request("缺少有效的目标对话 ID"))?;
    if did == 777000 {
        return Err(AppError::bad_request(
            "Telegram 777000 官方通知号为只读服务号，不支持发送附件",
        ));
    }
    validate_telegram_utf16_text(&text, 1024, false, "附件配文")?;
    let parse_mode = normalize_inbox_batch_parse_mode(&parse_mode_raw)?;
    let valid_sched = parse_valid_schedule_date(schedule_date)?;
    let scheduled_ts = valid_sched.and_then(|_| schedule_date.filter(|&v| v > 0));
    if file_bytes.is_empty() {
        return Err(AppError::bad_request("请选择要发送的图片或文件附件"));
    }
    if file_bytes.len() > 25 * 1024 * 1024 {
        return Err(AppError::bad_request("单次发送的聊天附件不能超过 25 MB"));
    }
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, did, access_hash)
        .await?;

    let msg = match send_dialog_media(
        &managed.client,
        peer_ref,
        &text,
        parse_mode,
        reply_to_id.filter(|&id| id > 0),
        &file_name,
        &file_bytes,
        as_file,
        scheduled_ts,
        silent,
        spoiler,
    )
    .await
    {
        Ok(m) => {
            sync_inbox_group_write_block(&state.storage, &acc.id, did, None);
            m
        }
        Err(e) => {
            let err_s = e.to_string();
            handle_history_rpc_err(&state, &acc.id, &err_s).await;
            sync_inbox_group_write_block(&state.storage, &acc.id, did, Some(&err_s));
            return Err(e);
        }
    };
    let (auto_claimed, crm_advanced) = auto_claim_and_advance_crm(
        &state,
        &acc.id,
        did,
        &principal.username,
        principal.api_key_id.is_none(),
    );

    let clean_title = sanitize_audit_snippet(&dialog_title, 80);
    let target_desc = if clean_title.is_empty() {
        format!("对话 {did}")
    } else {
        clean_title
    };
    let tag = if as_file { "[文件]" } else { "[附件]" };
    let note = if text.trim().is_empty() {
        format!("{tag} {file_name}")
    } else {
        let preview = sanitize_audit_snippet(&text, 50);
        format!("{tag} {preview}")
    };
    let audit_action = if scheduled_ts.is_some() {
        format!("定时发附件 · {target_desc}")
    } else {
        format!("在线发附件 · {target_desc}")
    };
    state.tasks.append_audit_log(
        &acc.phone,
        &audit_action,
        "成功",
        &note,
        &principal.username,
    );

    Ok(Json(json!({
        "message": msg,
        "scheduled": scheduled_ts.is_some(),
        "schedule_date": scheduled_ts,
        "auto_claimed": auto_claimed,
        "crm_advanced": crm_advanced,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ForwardMessageReq {
    pub from_dialog_id: i64,
    pub from_access_hash: Option<String>,
    #[serde(default)]
    pub msg_id: i32,
    #[serde(default)]
    pub msg_ids: Vec<i32>,
    pub to_dialog_id: i64,
    pub to_access_hash: Option<String>,
    #[serde(default)]
    pub drop_author: bool,
    #[serde(default)]
    pub silent: bool,
    #[serde(default)]
    pub to_title: String,
}

/// 合并校验单条或批量转发消息 ID 列表（1–100 条正整数，去重并按升序排列以保持对话顺序）。
pub(crate) fn collect_forward_msg_ids(msg_id: i32, msg_ids: &[i32]) -> AppResult<Vec<i32>> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for &id in msg_ids {
        if id > 0 && seen.insert(id) {
            out.push(id);
            if out.len() > 100 {
                return Err(AppError::bad_request("单次批量转发最多支持 100 条消息"));
            }
        }
    }
    if out.is_empty() && msg_id > 0 {
        out.push(msg_id);
    }
    if out.is_empty() {
        return Err(AppError::bad_request("请至少选择一条有效的转发消息 ID"));
    }
    out.sort_unstable();
    Ok(out)
}

/// 将当前账号某会话中的单条或多条（≤100 条）消息直接转发至同一账号下的另一对话（群组 / 私聊 / 收藏夹）。
pub async fn forward_message(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<ForwardMessageReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.from_dialog_id) || !is_valid_dialog_id(req.to_dialog_id) {
        return Err(AppError::bad_request("缺少有效的来源会话或目标会话"));
    }
    if req.to_dialog_id == 777000 {
        return Err(AppError::bad_request(
            "Telegram 777000 官方通知号为只读服务号，不支持转发消息至该会话",
        ));
    }
    let forward_ids = collect_forward_msg_ids(req.msg_id, &req.msg_ids)?;
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };

    let from_ah = parse_access_hash_str(&req.from_access_hash);
    let to_ah = parse_access_hash_str(&req.to_access_hash);
    let source_peer = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.from_dialog_id, from_ah)
        .await?;
    let target_peer = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.to_dialog_id, to_ah)
        .await?;

    let fwd_res = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        crate::telegram::broadcast_ops::forward_messages_batch_with_options(
            &managed.client,
            target_peer,
            source_peer,
            &forward_ids,
            req.drop_author,
            None,
            req.silent,
        ),
    )
    .await
    .map_err(|_| AppError::bad_request("转发消息超时（20s）"))?;

    let sent_msg_id = match fwd_res {
        Ok(id) => {
            sync_inbox_group_write_block(&state.storage, &acc.id, req.to_dialog_id, None);
            id
        }
        Err(e) => {
            let msg = crate::error::safe_invocation_error(&e);
            sync_inbox_group_write_block(&state.storage, &acc.id, req.to_dialog_id, Some(&msg));
            handle_history_rpc_err(&state, &acc.id, &msg).await;
            return Err(AppError::bad_request(msg));
        }
    };

    let clean_to = sanitize_audit_snippet(&req.to_title, 80);
    let to_desc = if clean_to.is_empty() {
        format!("对话 {}", req.to_dialog_id)
    } else {
        clean_to
    };
    let count_desc = if forward_ids.len() == 1 {
        format!("#{}", forward_ids[0])
    } else {
        format!("共 {} 条", forward_ids.len())
    };
    state.tasks.append_audit_log(
        &acc.phone,
        &format!("在线转发消息 · {to_desc}"),
        "成功",
        &format!(
            "来源对话 {} {count_desc} → {}{}",
            req.from_dialog_id,
            to_desc,
            if req.drop_author { "（无痕）" } else { "" }
        ),
        &principal.username,
    );

    Ok(Json(json!({
        "ok": true,
        "sent_msg_id": sent_msg_id,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ReactMessageReq {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    pub msg_id: i32,
    /// Emoji 表态字符（留空表示取消本人表态）
    #[serde(default)]
    pub emoji: String,
    #[serde(default)]
    pub dialog_title: String,
}

/// 在线对对话内某条消息发送或取消 Emoji 表态（`support` / `operator` / `admin` 均可用，受账号标签隔离约束）。
pub async fn react_message(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<ReactMessageReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.dialog_id) || req.msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的对话 ID 或消息 ID"));
    }
    let clean_emoji = req.emoji.trim();
    if clean_emoji.chars().count() > 16 || clean_emoji.chars().any(char::is_control) {
        return Err(AppError::bad_request("表态表情格式无效"));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, access_hash)
        .await?;
    if let Err(e) = react_dialog_message(&managed.client, peer_ref, req.msg_id, clean_emoji).await {
        handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
        return Err(e);
    }
    let clean_title = sanitize_audit_snippet(&req.dialog_title, 80);
    let target_desc = if clean_title.is_empty() {
        format!("对话 {}", req.dialog_id)
    } else {
        clean_title
    };
    state.tasks.append_audit_log(
        &acc.phone,
        &format!("消息表态 · {target_desc}"),
        "成功",
        &if clean_emoji.is_empty() {
            format!("#{} 取消表态", req.msg_id)
        } else {
            format!("#{} 表态 {clean_emoji}", req.msg_id)
        },
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "msg_id": req.msg_id,
        "emoji": clean_emoji,
    })))
}

#[derive(Debug, Deserialize)]
pub struct PinMessageReq {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    pub msg_id: i32,
    #[serde(default)]
    pub unpin: bool,
    #[serde(default = "default_pin_silent_req")]
    pub silent: bool,
    #[serde(default)]
    pub pm_oneside: bool,
    #[serde(default)]
    pub dialog_title: String,
}

fn default_pin_silent_req() -> bool {
    true
}

/// 在线置顶或取消置顶对话内单条消息（`support` / `operator` / `admin` 均可用，受账号标签隔离约束）。
pub async fn pin_message(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<PinMessageReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.dialog_id) || req.msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的对话 ID 或消息 ID"));
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let access_hash = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, access_hash)
        .await?;
    if let Err(e) = pin_dialog_message(
        &managed.client,
        peer_ref,
        req.msg_id,
        req.unpin,
        req.silent,
        req.pm_oneside,
    )
    .await
    {
        handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
        return Err(e);
    }
    let clean_title = sanitize_audit_snippet(&req.dialog_title, 80);
    let target_desc = if clean_title.is_empty() {
        format!("对话 {}", req.dialog_id)
    } else {
        clean_title
    };
    state.tasks.append_audit_log(
        &acc.phone,
        &format!(
            "{} · {target_desc}",
            if req.unpin { "取消置顶消息" } else { "置顶消息" }
        ),
        "成功",
        &format!("对话 {} · 消息 #{}", req.dialog_id, req.msg_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "msg_id": req.msg_id,
        "pinned": !req.unpin,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ExportMessagesQuery {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    #[serde(default = "default_export_format")]
    pub format: String,
    pub limit: Option<usize>,
    pub q: Option<String>,
    #[serde(default)]
    pub media_filter: Option<String>,
    pub date_from: Option<i64>,
    pub date_to: Option<i64>,
    pub title: Option<String>,
}

fn default_export_format() -> String {
    "txt".to_string()
}

pub async fn export_messages(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<ExportMessagesQuery>,
) -> AppResult<impl IntoResponse> {
    if !is_valid_dialog_id(q.dialog_id) {
        return Err(AppError::bad_request("缺少有效的对话 ID"));
    }
    let fmt_norm = match q.format.trim().to_ascii_lowercase().as_str() {
        "" | "txt" => "txt",
        "json" => "json",
        "md" | "markdown" => "md",
        "csv" => "csv",
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的聊天记录导出格式「{other}」，仅允许 txt / json / md / markdown / csv"
            )));
        }
    };
    if let (Some(from), Some(to)) = (q.date_from, q.date_to) {
        if from > to {
            return Err(AppError::bad_request("开始时间不能晚于结束时间"));
        }
    }
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };

    let access_hash = parse_access_hash_str(&q.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, q.dialog_id, access_hash)
        .await?;

    let hq = HistoryQuery {
        limit: q.limit.unwrap_or(500).clamp(1, 2000),
        offset_id: 0,
        min_id: 0,
        query: q.q,
        media_filter: q.media_filter,
        date_from: q.date_from,
        date_to: q.date_to,
    };
    let page =
        match fetch_dialog_messages(&managed.client, peer_ref, &hq, &state.shutdown_cancel).await {
        Ok(p) => p,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let raw_title = q
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("chat-history");
    let title: String = raw_title.chars().take(120).collect();
    let title = title.as_str();
    // 保留中文与合法字符用于下载原名，同时过滤路径分隔符与控制字符
    let clean_title: String = title
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .take(36)
        .collect();
    let clean_title = clean_title.trim();
    let export_base = if clean_title.is_empty() {
        format!("dialog_{}", q.dialog_id)
    } else {
        clean_title.to_string()
    };
    let ts_tag = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let fmt_label = match fmt_norm {
        "json" => "JSON",
        "md" => "Markdown",
        "csv" => "CSV",
        _ => "TXT",
    };
    state.tasks.append_audit_log(
        &acc.phone,
        "导出聊天记录",
        "成功",
        &format!(
            "对话 {}（{}）· 导出 {} 条消息（{}）",
            q.dialog_id,
            export_base,
            page.messages.len(),
            fmt_label
        ),
        &principal.username,
    );

    if fmt_norm == "json" {
        let payload = json!({
            "account_phone": acc.phone,
            "dialog_id": q.dialog_id,
            "title": title,
            "count": page.messages.len(),
            "exported_at": crate::storage::now_str(),
            "messages": page.messages,
        });
        let body = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());
        let disp = build_content_disposition(false, &format!("{export_base}-{ts_tag}.json"));
        Ok((
            [
                (
                    header::CONTENT_TYPE,
                    "application/json; charset=utf-8".to_string(),
                ),
                (header::CONTENT_DISPOSITION, disp),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            body,
        ))
    } else if fmt_norm == "md" {
        let body = format_messages_as_markdown(title, &acc.phone, &page.messages);
        let disp = build_content_disposition(false, &format!("{export_base}-{ts_tag}.md"));
        Ok((
            [
                (
                    header::CONTENT_TYPE,
                    "text/markdown; charset=utf-8".to_string(),
                ),
                (header::CONTENT_DISPOSITION, disp),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            body,
        ))
    } else if fmt_norm == "csv" {
        let body = format_messages_as_csv(&page.messages);
        let disp = build_content_disposition(false, &format!("{export_base}-{ts_tag}.csv"));
        Ok((
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
                (header::CONTENT_DISPOSITION, disp),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            body,
        ))
    } else {
        let body = format_messages_as_txt(title, &acc.phone, &page.messages);
        let disp = build_content_disposition(false, &format!("{export_base}-{ts_tag}.txt"));
        Ok((
            [
                (
                    header::CONTENT_TYPE,
                    "text/plain; charset=utf-8".to_string(),
                ),
                (header::CONTENT_DISPOSITION, disp),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            body,
        ))
    }
}

// ---------- 多账号统一聚合收件箱（客服聚合工作台） ----------

#[derive(Debug, Deserialize)]
pub struct UnifiedInboxQuery {
    #[serde(default)]
    pub unread_only: bool,
    #[serde(default = "default_true_inbox")]
    pub private_only: bool,
    /// 是否包含 Telegram 已归档文件夹（folder_id=1）中的对话，默认 false 以免归档会话反复回流收件箱
    #[serde(default)]
    pub include_archived: bool,
    /// 可选按逗号分隔的账号 ID 子集；留空默认扫描全部状态非失效的账号（最多 48 号）
    pub account_ids: Option<String>,
    /// 可选按账号分组标签筛选扫描范围（突破大号池单次扫描限制）
    pub tag: Option<String>,
    pub limit_per_account: Option<usize>,
}

fn default_true_inbox() -> bool {
    true
}

/// 从 777000 官方通知文本中提取 5–6 位登录验证码（使用 `OnceLock` 全局预编译正则，支持英/简繁中/俄文模板并过滤官方号 ID `777000`）。
pub fn extract_otp_from_text(text: &str) -> Option<String> {
    static RE_LABELED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_PLAIN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

    let re_labeled = RE_LABELED.get_or_init(|| {
        regex::Regex::new(
            r"(?i)(?:login code|verification code|code|验证码|驗證碼|登入代碼|登录代码|код для входа|код)(?:[:：\s]+|\s*(?:is|为|為|是)\s*)+([0-9]{5,6})\b",
        )
        .expect("valid OTP labeled regex")
    });
    if let Some(c) = re_labeled.captures(text).and_then(|c| c.get(1)) {
        return Some(c.as_str().to_string());
    }
    let re_plain = RE_PLAIN
        .get_or_init(|| regex::Regex::new(r"\b([0-9]{5,6})\b").expect("valid OTP plain regex"));
    for cap in re_plain.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            if m.as_str() != "777000" {
                return Some(m.as_str().to_string());
            }
        }
    }
    None
}

/// 并发汇总多个账号的未读私聊与 777000 官方验证码，按最新消息时间倒序聚合返回。
/// 判断聚合收件箱对话在 `unread_only` 模式下是否应当展示：
/// 严格按有效未读数 `unread_count > 0` 过滤，避免已标已读的 777000 验证码会话永久滞留于「仅未读」列表。
pub(crate) fn should_include_unified_inbox_dialog(unread_only: bool, unread_count: i32) -> bool {
    !unread_only || unread_count > 0
}

/// 判断聚合收件箱对话是否应当展示（同时考量未读过滤与归档文件夹过滤）。
pub(crate) fn should_include_unified_inbox_dialog_v2(
    unread_only: bool,
    include_archived: bool,
    unread_count: i32,
    archived: bool,
) -> bool {
    should_include_unified_inbox_dialog(unread_only, unread_count)
        && (include_archived || !archived)
}

pub async fn unified_inbox(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<UnifiedInboxQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let settings = state.storage.get_settings()?;
    let all_accounts: Vec<crate::models::AccountRecord> = state
        .storage
        .list_accounts()?
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .collect();
    let selected_filter: Option<std::collections::HashSet<String>> = match q.account_ids.as_deref()
    {
        None | Some("") => None,
        Some(raw) => {
            let set: std::collections::HashSet<String> = raw
                .split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect();
            if set.is_empty() {
                return Err(AppError::bad_request("账号筛选参数不能为空白"));
            }
            Some(set)
        }
    };

    let tag_filter: Option<String> = match q.tag.as_deref() {
        None | Some("") => None,
        Some(raw) => {
            let clean: String = raw
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_ascii_lowercase();
            if clean.is_empty() {
                return Err(AppError::bad_request(
                    "账号分组标签筛选参数无效（请勿仅包含空白、控制字符或 # 符号）",
                ));
            }
            Some(clean)
        }
    };

    let eligible: Vec<crate::models::AccountRecord> = all_accounts
        .into_iter()
        .filter(|a| {
            if let Some(ref set) = selected_filter {
                if !set.contains(&a.id) {
                    return false;
                }
            } else if a.status == "登录失效" || a.status == "疑似冻结" {
                return false;
            }
            if let Some(ref tg) = tag_filter {
                if tg == "__untagged__" {
                    return a.tags.is_empty();
                }
                return a.tags.iter().any(|t| {
                    t.trim().trim_start_matches('#').trim().to_ascii_lowercase() == *tg
                });
            }
            true
        })
        .collect();
    let total_eligible_accounts = eligible.len();
    let targets: Vec<crate::models::AccountRecord> = eligible.into_iter().take(48).collect();

    let per_limit = q.limit_per_account.unwrap_or(50).clamp(10, 100);
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
    let mut handles = AbortHandlesOnDrop(Vec::with_capacity(targets.len()));

    for acc in targets {
        let st = state.clone();
        let sets = settings.clone();
        let sem_c = std::sync::Arc::clone(&sem);
        let unread_only = q.unread_only;
        let private_only = q.private_only;
        let include_archived = q.include_archived;
        handles.0.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = st.shutdown_cancel.cancelled() => return None,
                p = sem_c.acquire() => p.ok()?,
            };
            let res = tokio::select! {
                biased;
                _ = st.shutdown_cancel.cancelled() => return None,
                r = tokio::time::timeout(std::time::Duration::from_secs(18), async {
                    let managed = st.history_pool.get_or_connect(&acc, &sets).await?;
                    let (dialogs, peer_refs, _complete) =
                        fetch_all_dialogs(&managed.client, per_limit, &st.shutdown_cancel).await?;
                    st.history_pool.save_peer_refs(&acc.id, peer_refs).await;
                    Ok::<_, AppError>(dialogs)
                }) => r,
            };

            match res {
                Ok(Ok(dialogs)) => {
                    let label = acc.display_label();
                    let mut items = Vec::new();
                    for d in dialogs {
                        if d.is_self {
                            continue;
                        }
                        let is_private_or_official =
                            d.dialog_type == "private" || d.is_official || d.dialog_id == 777000;
                        if private_only && !is_private_or_official {
                            continue;
                        }
                        let otp = if d.is_official || d.dialog_id == 777000 {
                            extract_otp_from_text(&d.last_message_text)
                        } else {
                            None
                        };
                        if !should_include_unified_inbox_dialog_v2(
                            unread_only,
                            include_archived,
                            d.unread_count,
                            d.archived,
                        ) {
                            continue;
                        }
                        items.push(crate::models::UnifiedInboxItem {
                            account_id: acc.id.clone(),
                            account_phone: acc.phone.clone(),
                            account_label: label.clone(),
                            dialog_id: d.dialog_id,
                            access_hash: d.access_hash,
                            dialog_type: d.dialog_type,
                            peer_kind: d.peer_kind,
                            title: d.title,
                            username: d.username,
                            is_official: d.is_official,
                            unread_count: d.unread_count,
                            archived: d.archived,
                            can_send: d.can_send,
                            last_message_id: d.last_message_id,
                            last_message_text: d.last_message_text,
                            last_message_time: d.last_message_time,
                            last_message_ts: d.last_message_ts,
                            otp_code: otp,
                        });
                    }
                    Some(Ok(items))
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    handle_history_rpc_err(&st, &acc.id, &msg).await;
                    Some(Err((acc.phone, msg)))
                }
                Err(_) => Some(Err((acc.phone, "拉取对话超时（18s）".to_string()))),
            }
        }));
    }

    let mut items = Vec::new();
    let mut failed_accounts = Vec::new();
    let mut scanned_accounts = 0usize;

    while let Some(h) = handles.0.pop() {
        let joined = tokio::select! {
            biased;
            _ = state.shutdown_cancel.cancelled() => break,
            r = h => r,
        };
        if let Ok(Some(res)) = joined {
            match res {
                Ok(list) => {
                    scanned_accounts += 1;
                    items.extend(list);
                }
                Err((phone, reason)) => {
                    failed_accounts.push(json!({ "phone": phone, "error": reason }));
                }
            }
        }
    }
    drop(handles);

    items.sort_by(|a, b| b.last_message_ts.cmp(&a.last_message_ts));
    let total_unread: i64 = items.iter().map(|i| i.unread_count.max(0) as i64).sum();
    items.truncate(200);
    Ok(Json(json!({
        "items": items,
        "scanned_accounts": scanned_accounts,
        "total_eligible_accounts": total_eligible_accounts,
        "failed_accounts": failed_accounts,
        "total_unread": total_unread,
    })))
}

// ---------- 客服聚合收件箱：会话认领备注与客户快捷 CRM 操作 ----------

#[derive(Debug, Deserialize)]
pub struct InboxNotesQuery {
    pub account_id: Option<String>,
}

pub async fn list_inbox_notes(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<InboxNotesQuery>,
) -> AppResult<Json<Vec<crate::models::DialogNoteRecord>>> {
    let acc_filter = q
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut notes = state.storage.list_dialog_notes(acc_filter)?;
    if principal.is_account_scoped() {
        let allowed_ids: std::collections::HashSet<String> = state
            .storage
            .list_accounts()?
            .into_iter()
            .filter(|a| principal.allows_account(a))
            .map(|a| a.id)
            .collect();
        notes.retain(|n| allowed_ids.contains(&n.account_id));
    }
    Ok(Json(notes))
}

#[derive(Debug, Deserialize)]
pub struct SaveInboxNoteReq {
    pub account_id: String,
    pub dialog_id: i64,
    /// 认领人；传 `"__self__"` 时自动填入当前登录用户，留空表示取消认领
    #[serde(default)]
    pub assignee: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub status: String,
    /// 可选回访提醒时间（`None` 表示保留原值，`Some("")` 表示清除提醒，`Some("YYYY-MM-DD HH:MM")` 设置提醒）
    #[serde(default)]
    pub follow_up_at: Option<String>,
}

pub async fn save_inbox_note(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveInboxNoteReq>,
) -> AppResult<Json<crate::models::DialogNoteRecord>> {
    let aid = req.account_id.trim();
    if aid.is_empty() || !is_valid_dialog_id(req.dialog_id) {
        return Err(AppError::bad_request("缺少有效的账号 ID 或对话 ID"));
    }
    let acc = state
        .storage
        .get_account(aid)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let existing = state.storage.get_dialog_note(aid, req.dialog_id)?;
    let prev_assignee = existing
        .as_ref()
        .map(|d| d.assignee.clone())
        .unwrap_or_default();
    let assignee: String = if req.assignee.trim() == "__self__" {
        if principal.api_key_id.is_some() {
            return Err(AppError::bad_request(
                "Open API Key 凭据不能使用 __self__ 认领会话，请显式指定有效客服用户名",
            ));
        }
        principal.username.clone()
    } else {
        let raw_trimmed = req.assignee.trim();
        let raw_target: String = raw_trimmed
            .trim_start_matches('@')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(60)
            .collect::<String>()
            .trim()
            .to_string();
        if !raw_trimmed.is_empty() && raw_target.is_empty() {
            return Err(AppError::bad_request(
                "目标坐席用户名格式无效（如需取消认领请留空）",
            ));
        }
        if raw_target.is_empty() {
            String::new()
        } else if principal.api_key_id.is_none()
            && raw_target.eq_ignore_ascii_case(&principal.username)
        {
            principal.username.clone()
        } else if !prev_assignee.is_empty() && raw_target.eq_ignore_ascii_case(&prev_assignee) {
            prev_assignee.clone()
        } else if raw_target.eq_ignore_ascii_case(&state.config.admin_username) {
            state.config.admin_username.clone()
        } else {
            let users = state.storage.list_panel_users()?;
            match users
                .iter()
                .find(|u| u.username.eq_ignore_ascii_case(&raw_target))
            {
                Some(u) if !u.enabled => {
                    return Err(AppError::bad_request(format!(
                        "目标坐席「{}」已被停用，无法指派对话",
                        u.username
                    )));
                }
                Some(u) => {
                    if !matches!(u.role.as_str(), "admin" | "operator" | "support") {
                        return Err(AppError::bad_request(format!(
                            "目标用户「{}」当前角色不具备客服/运营派单权限",
                            u.username
                        )));
                    }
                    if !agent_visible_to_principal(&principal, u) {
                        return Err(AppError::forbidden(format!(
                            "无权将对话指派给其他分组坐席「{}」",
                            u.username
                        )));
                    }
                    if !panel_user_can_access_account(u, &acc) {
                        return Err(AppError::bad_request(format!(
                            "目标坐席「{}」仅授权访问标签 [{}]，无权查看账号 {} 的对话",
                            u.username,
                            u.allowed_tags.join(" / "),
                            acc.display_label()
                        )));
                    }
                    u.username.clone()
                }
                None => {
                    return Err(AppError::bad_request(format!(
                        "目标坐席「{raw_target}」不存在"
                    )));
                }
            }
        }
    };
    let status = match req.status.trim().to_ascii_lowercase().as_str() {
        "" | "open" => "open",
        "following" => "following",
        "resolved" => "resolved",
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的收件箱协同状态「{other}」，仅允许 open / following / resolved"
            )));
        }
    };
    let follow_up_at: String = match req.follow_up_at {
        Some(raw) => normalize_follow_up_at(&raw)?,
        None if status == "resolved" => String::new(),
        None => existing
            .as_ref()
            .map(|d| d.follow_up_at.clone())
            .unwrap_or_default(),
    };
    let rec = crate::models::DialogNoteRecord {
        account_id: aid.to_string(),
        dialog_id: req.dialog_id,
        assignee: assignee.clone(),
        note: req
            .note
            .trim()
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(480)
            .collect::<String>()
            .trim()
            .to_string(),
        status: status.to_string(),
        follow_up_at,
        updated_at: crate::storage::now_str(),
    };
    state.storage.upsert_dialog_note(&rec)?;
    if !assignee.is_empty() && assignee != prev_assignee && assignee != principal.username {
        state.tasks.append_audit_log(
            "-",
            "收件箱转派对话",
            "成功",
            &format!("对话 {} 转派给 {}", req.dialog_id, assignee),
            &principal.username,
        );
    }
    Ok(Json(rec))
}

#[derive(Debug, Deserialize)]
pub struct AutoAssignItem {
    pub account_id: String,
    pub dialog_id: i64,
}

#[derive(Debug, Deserialize)]
pub struct AutoAssignInboxReq {
    pub items: Vec<AutoAssignItem>,
    /// 可选指定参与轮询的坐席用户名列表（留空自动取活跃 support/operator，若无则兜底主管理员）
    #[serde(default)]
    pub agent_usernames: Vec<String>,
}

/// 聚合收件箱一键均衡轮询派单（Round-Robin / 最轻负载优先）：
/// - 仅对未认领会话（`assignee == ""`）执行分配，绝不覆盖同事已认领的活跃对话；
/// - 严格校验账号分组 RBAC，保留原有备注与回访提醒，返回派单明细与按坐席汇总统计。
pub async fn auto_assign_inbox_dialogs(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<AutoAssignInboxReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.items.is_empty() {
        return Err(AppError::bad_request("请至少传入一条待派单对话"));
    }
    if req.items.len() > 200 {
        return Err(AppError::bad_request("单次最多批量派单 200 条对话"));
    }
    if req.agent_usernames.len() > 200 {
        return Err(AppError::bad_request("单次指定参与派单的坐席上限为 200 位"));
    }

    let raw_explicit: Vec<String> = req
        .agent_usernames
        .iter()
        .map(|s| s.trim().trim_start_matches('@').trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !req.agent_usernames.is_empty() && raw_explicit.is_empty() {
        return Err(AppError::bad_request(
            "请提供有效的参与派单坐席用户名（如需自动匹配全部活跃坐席请传空数组 []）",
        ));
    }
    let enabled_users = state.storage.list_panel_users()?;
    let mut explicit_agents: Vec<String> = Vec::new();
    let mut seen_explicit = std::collections::HashSet::new();
    for candidate in &raw_explicit {
        if candidate.eq_ignore_ascii_case(&state.config.admin_username) {
            let canon = state.config.admin_username.clone();
            if seen_explicit.insert(canon.to_ascii_lowercase()) {
                explicit_agents.push(canon);
            }
            continue;
        }
        let found = enabled_users.iter().find(|u| {
            u.enabled
                && matches!(u.role.as_str(), "admin" | "operator" | "support")
                && u.username.eq_ignore_ascii_case(candidate)
                && agent_visible_to_principal(&principal, u)
        });
        match found {
            Some(u) => {
                if seen_explicit.insert(u.username.to_ascii_lowercase()) {
                    explicit_agents.push(u.username.clone());
                }
            }
            None => {
                return Err(AppError::bad_request(format!(
                    "指定派单坐席「{candidate}」不存在、已禁用或不在当前分组授权范围内"
                )));
            }
        }
    }

    // 先原子校验全部待派单对话对应的账号存在且当前角色有权访问，避免前半批落库后半批 403 导致半完成状态
    let mut deduped_items: Vec<(crate::models::AccountRecord, i64)> =
        Vec::with_capacity(req.items.len());
    let mut seen = std::collections::HashSet::new();
    for item in &req.items {
        let aid = item.account_id.trim();
        if aid.is_empty()
            || !is_valid_dialog_id(item.dialog_id)
            || !seen.insert((aid.to_string(), item.dialog_id))
        {
            continue;
        }
        let acc = state
            .storage
            .get_account(aid)?
            .ok_or_else(|| AppError::not_found("账号不存在"))?;
        principal.ensure_account_access(&acc)?;
        deduped_items.push((acc, item.dialog_id));
    }
    if deduped_items.is_empty() {
        return Err(AppError::bad_request("请至少传入一条有效的待派单对话"));
    }

    let eligible_agents_for_account = |acc: &crate::models::AccountRecord| -> Vec<String> {
        if !explicit_agents.is_empty() {
            return explicit_agents
                .iter()
                .filter(|name| {
                    name.eq_ignore_ascii_case(&state.config.admin_username)
                        || enabled_users.iter().any(|u| {
                            u.username.eq_ignore_ascii_case(name)
                                && panel_user_can_access_account(u, acc)
                        })
                })
                .cloned()
                .collect();
        }
        let mut pool: Vec<String> = enabled_users
            .iter()
            .filter(|u| {
                u.enabled
                    && matches!(u.role.as_str(), "support" | "operator")
                    && agent_visible_to_principal(&principal, u)
                    && panel_user_can_access_account(u, acc)
            })
            .map(|u| u.username.clone())
            .collect();
        if pool.is_empty() {
            pool = enabled_users
                .iter()
                .filter(|u| {
                    u.enabled
                        && matches!(u.role.as_str(), "admin" | "operator" | "support")
                        && agent_visible_to_principal(&principal, u)
                        && panel_user_can_access_account(u, acc)
                })
                .map(|u| u.username.clone())
                .collect();
        }
        if pool.is_empty() {
            pool.push(state.config.admin_username.clone());
        }
        pool
    };

    // 显式指定坐席时前置校验每个账号都至少有一位有权限的指定坐席，避免部分派单后中途 400
    if !explicit_agents.is_empty() {
        for (acc, _) in &deduped_items {
            if eligible_agents_for_account(acc).is_empty() {
                return Err(AppError::bad_request(format!(
                    "所选指定派单坐席均无权访问账号 {} 所属标签分组，请核对坐席权限范围",
                    acc.display_label()
                )));
            }
        }
    }

    let mut assigned = 0usize;
    let mut skipped = 0usize;
    let mut updated_notes: Vec<crate::models::DialogNoteRecord> = Vec::new();
    let mut breakdown: HashMap<String, usize> = HashMap::new();

    for (acc, dialog_id) in deduped_items {
        let existing = state.storage.get_dialog_note(&acc.id, dialog_id)?;
        if existing
            .as_ref()
            .is_some_and(|dn| !dn.assignee.trim().is_empty())
        {
            skipped += 1;
            continue;
        }
        let candidates = eligible_agents_for_account(&acc);
        let Some(agent) = state.storage.pick_least_loaded_agent(
            Some(candidates.as_slice()),
            Some(&state.config.admin_username),
        ) else {
            return Err(AppError::bad_request("未找到可参与均衡派单的活跃客服或管理员账号"));
        };
        let Some(rec) = state.storage.claim_unclaimed_dialog_note(
            &acc.id,
            dialog_id,
            &agent,
            &crate::storage::now_str(),
        )?
        else {
            skipped += 1;
            continue;
        };
        assigned += 1;
        *breakdown.entry(agent).or_insert(0) += 1;
        updated_notes.push(rec);
    }

    if assigned > 0 {
        state.tasks.append_audit_log(
            "-",
            "收件箱一键均衡派单",
            "成功",
            &format!("已派发 {assigned} 条未认领对话（跳过已认领 {skipped} 条）"),
            &principal.username,
        );
    }

    Ok(Json(json!({
        "assigned": assigned,
        "skipped": skipped,
        "updated_notes": updated_notes,
        "breakdown": breakdown,
    })))
}

#[derive(Debug, Deserialize)]
pub struct HandoverInboxReq {
    /// 交出名下会话的源坐席用户名（`support` 角色仅允许交接本人名下会话）
    pub from_assignee: String,
    /// 操作模式：`"transfer"`（转交给目标坐席或释放回未认领池）| `"resolve"`（一键标为已解决）
    #[serde(default = "default_handover_mode")]
    pub mode: String,
    /// 接收会话的目标坐席用户名（仅 `mode == "transfer"` 时生效；留空表示释放回未认领池）
    #[serde(default)]
    pub to_assignee: String,
    /// 是否包含已解决会话（默认 false，仅处理进行中/待跟进会话）
    #[serde(default)]
    pub include_resolved: bool,
    /// 可选限定仅交接指定账号池下的会话（留空覆盖当前角色有权的全部账号）
    #[serde(default)]
    pub account_ids: Vec<String>,
}

fn default_handover_mode() -> String {
    "transfer".to_string()
}

/// 客服团队一键换班交接接口：
/// - 支持将坐席 A 名下所有进行中会话一键转交给坐席 B（或释放回未认领池），或批量标记为已解决；
/// - 严格执行 RBAC：`support` 角色仅可交接本人名下会话，且账号标签隔离角色仅可交接有权账号下的会话。
pub async fn handover_inbox_dialogs(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<HandoverInboxReq>,
) -> AppResult<Json<serde_json::Value>> {
    let from_agent = req.from_assignee.trim().trim_start_matches('@').trim();
    if from_agent.is_empty() {
        return Err(AppError::bad_request("请选择要交出会话的源坐席"));
    }
    if principal.role == "support" && !from_agent.eq_ignore_ascii_case(&principal.username) {
        return Err(AppError::forbidden("客服角色仅允许交接本人名下的跟进会话"));
    }
    let mode = match req.mode.trim().to_ascii_lowercase().as_str() {
        "" | "transfer" => "transfer",
        "resolve" => "resolve",
        _ => {
            return Err(AppError::bad_request(
                "不支持的交接模式，请使用 transfer 或 resolve",
            ));
        }
    };
    let raw_to = req.to_assignee.trim().trim_start_matches('@').trim();
    let mut to_agent = String::new();
    let mut target_panel_user: Option<crate::models::PanelUser> = None;
    if mode == "transfer" && !raw_to.is_empty() {
        if raw_to.eq_ignore_ascii_case(from_agent) {
            return Err(AppError::bad_request("接收坐席不能与源坐席相同"));
        }
        if raw_to.eq_ignore_ascii_case(&state.config.admin_username) {
            to_agent = state.config.admin_username.clone();
        } else {
            let found = state
                .storage
                .list_panel_users()?
                .into_iter()
                .find(|u| {
                    u.enabled
                        && matches!(u.role.as_str(), "admin" | "operator" | "support")
                        && u.username.eq_ignore_ascii_case(raw_to)
                        && agent_visible_to_principal(&principal, u)
                });
            match found {
                Some(u) => {
                    to_agent = u.username.clone();
                    target_panel_user = Some(u);
                }
                None => {
                    return Err(AppError::bad_request(format!(
                        "目标坐席「{raw_to}」不存在、已禁用或不在当前分组授权范围内"
                    )));
                }
            }
        }
    }

    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次交接筛选账号列表上限为 5000 个"));
    }
    let filter_accounts: std::collections::HashSet<String> = req
        .account_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !req.account_ids.is_empty() && filter_accounts.is_empty() {
        return Err(AppError::bad_request("账号筛选参数不能为空白"));
    }
    if !filter_accounts.is_empty() {
        let explicit_ids: Vec<String> = filter_accounts.iter().cloned().collect();
        principal.ensure_account_ids_access(&state.storage, &explicit_ids)?;
    }
    let all_accounts = state.storage.list_accounts()?;
    let accounts_by_id: HashMap<String, crate::models::AccountRecord> = all_accounts
        .iter()
        .cloned()
        .map(|a| (a.id.clone(), a))
        .collect();
    let allowed_accounts: Option<std::collections::HashSet<String>> = if principal.is_account_scoped()
    {
        Some(
            all_accounts
                .into_iter()
                .filter(|a| principal.allows_account(a))
                .map(|a| a.id)
                .collect(),
        )
    } else {
        None
    };

    let now = crate::storage::now_str();
    let notes = state.storage.list_dialog_notes(None)?;
    let mut updated_notes: Vec<crate::models::DialogNoteRecord> = Vec::new();
    let mut skipped_out_of_scope = 0usize;

    for mut dn in notes {
        if !dn.assignee.trim().eq_ignore_ascii_case(from_agent) {
            continue;
        }
        if !req.include_resolved && dn.status == "resolved" {
            continue;
        }
        if !filter_accounts.is_empty() && !filter_accounts.contains(&dn.account_id) {
            continue;
        }
        if let Some(ref allowed) = allowed_accounts {
            if !allowed.contains(&dn.account_id) {
                continue;
            }
        }
        if mode == "transfer" {
            if let Some(ref target_u) = target_panel_user {
                if target_u.role != "admin" && !target_u.allowed_tags.is_empty() {
                    let can_access = accounts_by_id
                        .get(&dn.account_id)
                        .map(|acc| panel_user_can_access_account(target_u, acc))
                        .unwrap_or(false);
                    if !can_access {
                        skipped_out_of_scope += 1;
                        continue;
                    }
                }
            }
        }
        if mode == "resolve" {
            dn.status = "resolved".to_string();
            dn.follow_up_at.clear();
        } else {
            dn.assignee = to_agent.clone();
            if to_agent.is_empty() {
                if dn.status == "following" {
                    dn.status = "open".to_string();
                }
            } else if dn.status == "open" {
                dn.status = "following".to_string();
            }
        }
        dn.updated_at = now.clone();
        state.storage.upsert_dialog_note(&dn)?;
        updated_notes.push(dn);
    }

    let count = updated_notes.len();
    if count == 0 && skipped_out_of_scope > 0 {
        return Err(AppError::bad_request(format!(
            "目标坐席「{to_agent}」的标签权限范围无法查看这 {skipped_out_of_scope} 条会话所属账号，已阻止跨组交接"
        )));
    }
    if count > 0 {
        let action_desc = if mode == "resolve" {
            format!("@{from_agent} 名下 {count} 条会话已批量标为已解决")
        } else if to_agent.is_empty() {
            format!("@{from_agent} 名下 {count} 条会话已释放回未认领池")
        } else if skipped_out_of_scope > 0 {
            format!(
                "@{from_agent} → @{to_agent} 共交接 {count} 条会话（跳过跨组无权会话 {skipped_out_of_scope} 条）"
            )
        } else {
            format!("@{from_agent} → @{to_agent} 共交接 {count} 条会话")
        };
        state.tasks.append_audit_log(
            "-",
            "客服一键换班交接",
            "成功",
            &action_desc,
            &principal.username,
        );
    }

    Ok(Json(json!({
        "count": count,
        "skipped_out_of_scope": skipped_out_of_scope,
        "mode": mode,
        "from_assignee": from_agent,
        "to_assignee": to_agent,
        "updated_notes": updated_notes,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct InboxBatchActionItem {
    pub account_id: String,
    pub dialog_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub max_id: Option<i32>,
    /// 可选：目标对话标题/客户姓名（供 `reply` 批量群回渲染 `{{name}}` / `{{first_name}}` / `{{group_title}}`）
    #[serde(default)]
    pub title: String,
    /// 可选：目标用户名（供 `reply` 批量群回渲染 `{{username}}`）
    #[serde(default)]
    pub username: String,
}

fn default_inbox_batch_auto_read() -> bool {
    true
}

#[derive(Debug, Default, Deserialize)]
pub struct InboxBatchActionReq {
    /// "mark_read" | "mark_unread" | "claim" | "resolve" | "archive" | "unarchive" | "mute" | "unmute" | "pin" | "unpin" | "reply"
    pub action: String,
    pub items: Vec<InboxBatchActionItem>,
    /// `action == "reply"` 时必填的群回正文（支持 Spintax 与 `{{name}}`/`{{username}}`/`{{date}}`/`{{time}}`）
    #[serde(default)]
    pub text: String,
    /// `action == "reply"` 时的解析模式：`plain` | `markdown` | `html`（留空默认 `plain`）
    #[serde(default)]
    pub parse_mode: String,
    /// `action == "reply"` 时是否静默无声发送
    #[serde(default)]
    pub silent: bool,
    /// `action == "reply"` 时是否关闭链接预览卡片
    #[serde(default)]
    pub no_webpage: bool,
    /// `action == "reply"` 发送成功后是否顺带在 Telegram 标为已读（默认 true）
    #[serde(default = "default_inbox_batch_auto_read")]
    pub auto_mark_read: bool,
}

/// 判断聚合收件箱批量处理单账号遇到 RPC 错误后是否应当熔断该账号剩余待处理项：
/// - `AuthInvalid` / `Frozen` / `FLOOD_WAIT`（官方限流冷却）：所有动作均立即熔断，避免同号连续撞限加重冷却；
/// - `PeerFlood`：在批量群回（`reply`）动作下立即熔断，避免同号继续连续撞击 `PEER_FLOOD` 加重风控。
pub(crate) fn should_abort_inbox_batch_account(action: &str, err_msg: &str) -> bool {
    match crate::tasks::classify_runtime_issue_from_note(err_msg) {
        Some(
            crate::tasks::AccountRuntimeIssue::AuthInvalid
            | crate::tasks::AccountRuntimeIssue::Frozen,
        ) => return true,
        Some(crate::tasks::AccountRuntimeIssue::PeerFlood) => return action == "reply",
        _ => {}
    }
    let lower = err_msg.to_ascii_lowercase();
    lower.contains("flood_wait")
        || lower.contains("flood wait")
        || err_msg.contains("触发官方限流")
        || err_msg.contains("触发限流")
}

/// 规范化聚合收件箱批量操作类型：
/// `mark_read` | `mark_unread` | `claim` | `resolve` | `archive` | `unarchive` | `mute` | `unmute` | `pin` | `unpin` | `reply`。
pub(crate) fn normalize_inbox_batch_action(raw: &str) -> AppResult<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mark_read" => Ok("mark_read"),
        "mark_unread" => Ok("mark_unread"),
        "claim" => Ok("claim"),
        "resolve" => Ok("resolve"),
        "archive" => Ok("archive"),
        "unarchive" => Ok("unarchive"),
        "mute" => Ok("mute"),
        "unmute" => Ok("unmute"),
        "pin" => Ok("pin"),
        "unpin" => Ok("unpin"),
        "reply" => Ok("reply"),
        _ => Err(AppError::bad_request(
            "不支持的批量操作类型，仅支持 mark_read、mark_unread、claim、resolve、archive、unarchive、mute、unmute、pin、unpin 或 reply",
        )),
    }
}

/// 规范化批量群回消息解析模式（空值回退 `plain`）。
pub(crate) fn normalize_inbox_batch_parse_mode(raw: &str) -> AppResult<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "plain" => Ok("plain"),
        "markdown" => Ok("markdown"),
        "html" => Ok("html"),
        _ => Err(AppError::bad_request(
            "不支持的消息解析模式，仅支持 plain、markdown 或 html",
        )),
    }
}

fn inbox_batch_action_audit_label(action: &str) -> &'static str {
    match action {
        "mark_read" => "批量标已读收件箱对话",
        "mark_unread" => "批量标未读收件箱对话",
        "claim" => "批量认领收件箱对话",
        "resolve" => "批量标已解决收件箱对话",
        "archive" => "批量归档收件箱对话",
        "unarchive" => "批量取消归档收件箱对话",
        "mute" => "批量静音收件箱对话",
        "unmute" => "批量取消静音收件箱对话",
        "pin" => "批量置顶收件箱对话",
        "unpin" => "批量取消置顶收件箱对话",
        "reply" => "批量群回收件箱对话",
        _ => "批量处理收件箱对话",
    }
}

/// 聚合收件箱批量快捷操作：支持批量标已读/标未读、认领/标已解决、归档/静音/置顶及多号串行限速批量群回（`reply`）。
pub async fn batch_inbox_action(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<InboxBatchActionReq>,
) -> AppResult<Json<serde_json::Value>> {
    let action = normalize_inbox_batch_action(&req.action)?;
    if req.items.is_empty() {
        return Err(AppError::bad_request("请至少勾选一条收件箱对话"));
    }
    if req.items.len() > 50 {
        return Err(AppError::bad_request("单次批量处理收件箱对话上限为 50 条"));
    }
    let reply_parse_mode = if action == "reply" {
        validate_telegram_utf16_text(&req.text, 4096, true, "批量回复正文")?;
        normalize_inbox_batch_parse_mode(&req.parse_mode)?
    } else {
        "plain"
    };

    struct ValidatedBatchItem {
        acc: crate::models::AccountRecord,
        dialog_id: i64,
        access_hash: Option<i64>,
        max_id: Option<i32>,
        title: String,
        username: String,
    }

    let mut seen = std::collections::HashSet::new();
    let mut validated: Vec<ValidatedBatchItem> = Vec::with_capacity(req.items.len());
    for item in &req.items {
        let aid = item.account_id.trim();
        if aid.is_empty()
            || !is_valid_dialog_id(item.dialog_id)
            || !seen.insert((aid.to_string(), item.dialog_id))
        {
            continue;
        }
        let acc = state
            .storage
            .get_account(aid)?
            .ok_or_else(|| AppError::not_found("账号不存在"))?;
        principal.ensure_account_access(&acc)?;
        validated.push(ValidatedBatchItem {
            acc,
            dialog_id: item.dialog_id,
            access_hash: parse_access_hash_str(&item.access_hash),
            max_id: item.max_id,
            title: item.title.trim().chars().take(128).collect(),
            username: item
                .username
                .trim()
                .trim_start_matches('@')
                .chars()
                .take(64)
                .collect(),
        });
    }
    if validated.is_empty() {
        return Err(AppError::bad_request("请至少传入一条有效的收件箱对话"));
    }
    if action == "reply" && validated.len() > 30 {
        return Err(AppError::bad_request(
            "单次批量群回最多支持 30 条对话，如需大批量触达请使用「私信触达」任务队列",
        ));
    }

    if action == "claim" || action == "resolve" {
        if action == "claim" && principal.api_key_id.is_some() {
            return Err(AppError::bad_request(
                "Open API Key 凭据不能批量认领会话，请使用真实客服账号或改用指派接口",
            ));
        }
        let existing_notes = state.storage.list_dialog_notes(None)?;
        let note_map: HashMap<(String, i64), crate::models::DialogNoteRecord> = existing_notes
            .into_iter()
            .map(|n| ((n.account_id.clone(), n.dialog_id), n))
            .collect();
        let now = crate::storage::now_str();
        let mut updated_notes = Vec::with_capacity(validated.len());
        let mut succeeded_items = Vec::with_capacity(validated.len());
        for item in &validated {
            let prev = note_map.get(&(item.acc.id.clone(), item.dialog_id));
            let next_assignee = if action == "claim" {
                principal.username.clone()
            } else {
                prev.map(|p| p.assignee.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        if principal.api_key_id.is_none() {
                            principal.username.clone()
                        } else {
                            String::new()
                        }
                    })
            };
            let rec = crate::models::DialogNoteRecord {
                account_id: item.acc.id.clone(),
                dialog_id: item.dialog_id,
                assignee: next_assignee,
                note: prev.map(|p| p.note.clone()).unwrap_or_default(),
                status: if action == "claim" {
                    "following".to_string()
                } else {
                    "resolved".to_string()
                },
                follow_up_at: if action == "resolve" {
                    String::new()
                } else {
                    prev.map(|p| p.follow_up_at.clone()).unwrap_or_default()
                },
                updated_at: now.clone(),
            };
            state.storage.upsert_dialog_note(&rec)?;
            succeeded_items.push(json!({
                "account_id": item.acc.id,
                "dialog_id": item.dialog_id,
            }));
            updated_notes.push(rec);
        }
        state.tasks.append_audit_log(
            "-",
            inbox_batch_action_audit_label(action),
            "成功",
            &format!("共处理 {} 条对话", updated_notes.len()),
            &principal.username,
        );
        return Ok(Json(json!({
            "action": action,
            "succeeded": updated_notes.len(),
            "failed": 0,
            "succeeded_items": succeeded_items,
            "errors": [],
            "updated_notes": updated_notes,
            "crm_advanced_count": 0,
        })));
    }

    // 按账号分组：不同账号之间并发（上限 5），同一账号内串行并附带人性化间隔，防止同号突发并发触发 FLOOD_WAIT
    let mut grouped: BTreeMap<String, Vec<ValidatedBatchItem>> = BTreeMap::new();
    for item in validated {
        grouped
            .entry(item.acc.id.clone())
            .or_default()
            .push(item);
    }

    let settings = std::sync::Arc::new(state.storage.get_settings()?);
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(5));
    let text_tpl = std::sync::Arc::new(req.text.clone());
    let operator_username = std::sync::Arc::new(principal.username.clone());
    let allow_auto_claim = principal.api_key_id.is_none();
    let silent = req.silent;
    let no_webpage = req.no_webpage;
    let auto_mark_read = req.auto_mark_read;

    type BatchAccountOutcome = (
        Vec<(String, i64)>,
        Vec<(String, i64, String)>,
        Vec<crate::models::DialogNoteRecord>,
        usize,
    );
    let mut handles = AbortHandlesOnDrop(Vec::<tokio::task::JoinHandle<BatchAccountOutcome>>::with_capacity(
        grouped.len(),
    ));
    for (_aid, items) in grouped {
        let state_c = state.clone();
        let settings_c = std::sync::Arc::clone(&settings);
        let sem_c = std::sync::Arc::clone(&sem);
        let text_tpl_c = std::sync::Arc::clone(&text_tpl);
        let op_c = std::sync::Arc::clone(&operator_username);
        handles.0.push(tokio::spawn(async move {
            let mut ok_list = Vec::new();
            let mut err_list = Vec::new();
            let mut notes_out = Vec::new();
            let mut crm_adv = 0usize;
            let Ok(_permit) = sem_c.acquire().await else {
                for it in items {
                    err_list.push((it.acc.id, it.dialog_id, "并发调度取消".to_string()));
                }
                return (ok_list, err_list, notes_out, crm_adv);
            };
            let first_acc = items[0].acc.clone();
            let managed = match state_c
                .history_pool
                .get_or_connect(&first_acc, &settings_c)
                .await
            {
                Ok(m) => m,
                Err(e) => {
                    let msg = e.to_string();
                    handle_history_rpc_err(&state_c, &first_acc.id, &msg).await;
                    for it in items {
                        err_list.push((it.acc.id, it.dialog_id, msg.clone()));
                    }
                    return (ok_list, err_list, notes_out, crm_adv);
                }
            };

            let mut fatal_acc_err: Option<String> = None;
            for (idx, it) in items.into_iter().enumerate() {
                if state_c.shutdown_cancel.is_cancelled() {
                    err_list.push((it.acc.id, it.dialog_id, "服务正在关闭，已中止".to_string()));
                    continue;
                }
                if let Some(ref fatal) = fatal_acc_err {
                    err_list.push((it.acc.id, it.dialog_id, fatal.clone()));
                    continue;
                }
                if idx > 0 {
                    let delay_ms: u64 = if action == "reply" {
                        use rand::Rng;
                        rand::rng().random_range(450..=850)
                    } else {
                        150
                    };
                    tokio::select! {
                        biased;
                        _ = state_c.shutdown_cancel.cancelled() => {
                            err_list.push((it.acc.id, it.dialog_id, "服务正在关闭，已中止".to_string()));
                            continue;
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
                    }
                }
                let peer_ref = match state_c
                    .history_pool
                    .resolve_peer_ref(&it.acc.id, it.dialog_id, it.access_hash)
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        err_list.push((it.acc.id, it.dialog_id, e.to_string()));
                        continue;
                    }
                };

                if action == "reply" {
                    if it.dialog_id == 777000 {
                        err_list.push((
                            it.acc.id,
                            it.dialog_id,
                            "Telegram 777000 官方通知号为只读服务号，不支持批量回复".to_string(),
                        ));
                        continue;
                    }
                    let ctx = crate::telegram::parser::TemplateContext {
                        name: &it.title,
                        username: &it.username,
                        group_title: &it.title,
                        keyword: "",
                    };
                    let rendered = crate::telegram::parser::render_message_template_for_mode(
                        &text_tpl_c,
                        &ctx,
                        reply_parse_mode,
                    );
                    if rendered.trim().is_empty() {
                        err_list.push((
                            it.acc.id,
                            it.dialog_id,
                            "渲染后的回复正文为空，请检查模板或 Spintax 语法".to_string(),
                        ));
                        continue;
                    }
                    if rendered.encode_utf16().count() > 4096 {
                        err_list.push((
                            it.acc.id,
                            it.dialog_id,
                            "渲染后的回复正文超过 Telegram 4096 字符上限，请精简模板".to_string(),
                        ));
                        continue;
                    }
                    let input = crate::telegram::broadcast_ops::apply_message_options(
                        crate::telegram::broadcast_ops::build_formatted_message(
                            &rendered,
                            reply_parse_mode,
                        ),
                        no_webpage,
                        silent,
                    );
                    let send_step = tokio::time::timeout(
                        std::time::Duration::from_secs(20),
                        managed.client.send_message(peer_ref, input),
                    )
                    .await;
                    let send_res = match send_step {
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err(e)) => Err(crate::error::safe_invocation_error(&e)),
                        Err(_) => Err("发送回复超时，请刷新聊天记录核验".to_string()),
                    };
                    match send_res {
                        Ok(()) => {
                            sync_inbox_group_write_block(
                                &state_c.storage,
                                &it.acc.id,
                                it.dialog_id,
                                None,
                            );
                            if auto_mark_read {
                                let _ = mark_dialog_read_with_max_id(
                                    &managed.client,
                                    peer_ref,
                                    it.max_id,
                                )
                                .await;
                            }
                            let (claimed_rec, advanced) = auto_claim_and_advance_crm(
                                &state_c,
                                &it.acc.id,
                                it.dialog_id,
                                &op_c,
                                allow_auto_claim,
                            );
                            if let Some(rec) = claimed_rec {
                                notes_out.push(rec);
                            }
                            if advanced {
                                crm_adv += 1;
                            }
                            ok_list.push((it.acc.id, it.dialog_id));
                        }
                        Err(msg) => {
                            handle_history_rpc_err(&state_c, &it.acc.id, &msg).await;
                            sync_inbox_group_write_block(
                                &state_c.storage,
                                &it.acc.id,
                                it.dialog_id,
                                Some(&msg),
                            );
                            if should_abort_inbox_batch_account(action, &msg) {
                                fatal_acc_err = Some(msg.clone());
                            }
                            err_list.push((it.acc.id, it.dialog_id, msg));
                        }
                    }
                    continue;
                }

                let rpc_res = if action == "mark_read" {
                    mark_dialog_read_with_max_id(&managed.client, peer_ref, it.max_id).await
                } else {
                    perform_dialog_action(&managed.client, peer_ref, action, None)
                        .await
                        .map(|_| ())
                };
                match rpc_res {
                    Ok(()) => ok_list.push((it.acc.id, it.dialog_id)),
                    Err(e) => {
                        let msg = e.to_string();
                        handle_history_rpc_err(&state_c, &it.acc.id, &msg).await;
                        if should_abort_inbox_batch_account(action, &msg) {
                            fatal_acc_err = Some(msg.clone());
                        }
                        err_list.push((it.acc.id, it.dialog_id, msg));
                    }
                }
            }
            (ok_list, err_list, notes_out, crm_adv)
        }));
    }

    let mut succeeded = 0usize;
    let mut succeeded_items: Vec<serde_json::Value> = Vec::new();
    let mut errors: Vec<serde_json::Value> = Vec::new();
    let mut updated_notes: Vec<crate::models::DialogNoteRecord> = Vec::new();
    let mut crm_advanced_count = 0usize;
    while let Some(h) = handles.0.pop() {
        let joined = tokio::select! {
            biased;
            _ = state.shutdown_cancel.cancelled() => break,
            r = h => r,
        };
        if let Ok((oks, errs, notes, adv)) = joined {
            for (aid, did) in oks {
                succeeded += 1;
                succeeded_items.push(json!({ "account_id": aid, "dialog_id": did }));
            }
            for (aid, did, err) in errs {
                errors.push(json!({ "account_id": aid, "dialog_id": did, "error": err }));
            }
            updated_notes.extend(notes);
            crm_advanced_count += adv;
        }
    }
    drop(handles);
    let audit_detail = if action == "reply" {
        let preview = sanitize_audit_snippet(&req.text, 48);
        format!(
            "成功 {} 条，失败 {} 条（CRM 推进 {} 条）· {}",
            succeeded,
            errors.len(),
            crm_advanced_count,
            preview
        )
    } else {
        format!("成功 {} 条，失败 {} 条", succeeded, errors.len())
    };
    state.tasks.append_audit_log(
        "-",
        inbox_batch_action_audit_label(action),
        if errors.is_empty() { "成功" } else { "部分成功" },
        &audit_detail,
        &principal.username,
    );
    Ok(Json(json!({
        "action": action,
        "succeeded": succeeded,
        "failed": errors.len(),
        "succeeded_items": succeeded_items,
        "errors": errors,
        "updated_notes": updated_notes,
        "crm_advanced_count": crm_advanced_count,
    })))
}

#[derive(Debug, Deserialize)]
pub struct DeleteInboxNoteQuery {
    pub account_id: String,
    pub dialog_id: i64,
}

pub async fn delete_inbox_note(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<DeleteInboxNoteQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let aid = q.account_id.trim();
    if aid.is_empty() || !is_valid_dialog_id(q.dialog_id) {
        return Err(AppError::bad_request("缺少有效的账号 ID 或对话 ID"));
    }
    let acc = state
        .storage
        .get_account(aid)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let removed = state.storage.delete_dialog_note(aid, q.dialog_id)?;
    if removed {
        state.tasks.append_audit_log(
            &acc.phone,
            "清空收件箱备注",
            "成功",
            &format!("已清空对话 {} 的协同备注、认领与回访提醒", q.dialog_id),
            &principal.username,
        );
    }
    Ok(Json(json!({ "removed": removed })))
}

#[derive(Debug, Default, Deserialize)]
pub struct InboxLeadQuery {
    #[serde(default)]
    pub account_id: Option<String>,
}

/// 跨号 / 跨 Bot 客户触达碰撞检测（防多号多 Bot 撞单预警，严格遵守多租户 RBAC 标签隔离，零额外 Telegram 网络调用）：
/// - `other_accounts`：除当前账号外，本主体可见的其他个人号中已存在该客户客服跟进记录/认领/备注/回访的账号列表；
/// - `other_bots`：除当前 Bot 外，本主体可见的其他托管 Bot 中已订阅或存在持久化客服聊天记录的 Bot 列表（含未读数）；
/// - `dm_dedup_status`：该客户在全局私信防重账本中的状态（`"sent"` / `"reserved"` / `"blacklisted"`）。
pub(crate) fn collect_customer_cross_touchpoints(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    user_id: i64,
    exclude_account_id: Option<&str>,
    exclude_bot_id: Option<&str>,
) -> serde_json::Value {
    if user_id <= 0 {
        return json!({
            "other_accounts": [],
            "other_bots": [],
            "dm_dedup_status": serde_json::Value::Null,
            "total_collisions": 0,
        });
    }
    let excl_acc = exclude_account_id.map(str::trim).filter(|s| !s.is_empty());
    let excl_bot = exclude_bot_id.map(str::trim).filter(|s| !s.is_empty());

    // 1. 检索其他已授权个人号对该客户的会话跟进/认领记录
    let acc_map: std::collections::HashMap<String, crate::models::AccountRecord> = storage
        .list_accounts()
        .unwrap_or_default()
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .map(|a| (a.id.clone(), a))
        .collect();
    let mut other_accounts: Vec<serde_json::Value> = storage
        .list_dialog_notes(None)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n.dialog_id == user_id && Some(n.account_id.as_str()) != excl_acc)
        .filter_map(|n| {
            let acc = acc_map.get(&n.account_id)?;
            let note_preview: String = n.note.trim().chars().take(48).collect();
            Some(json!({
                "account_id": acc.id,
                "account_label": acc.display_label(),
                "status": if n.status.trim().is_empty() { "open" } else { n.status.as_str() },
                "assignee": n.assignee,
                "follow_up_at": n.follow_up_at,
                "note_preview": note_preview,
                "updated_at": n.updated_at,
            }))
        })
        .collect();
    other_accounts.sort_by(|a, b| {
        b["updated_at"]
            .as_str()
            .unwrap_or("")
            .cmp(a["updated_at"].as_str().unwrap_or(""))
    });
    other_accounts.truncate(12);

    // 2. 检索其他已授权托管 Bot 对该客户的订阅档案与实时聊天记录
    let mut other_bots: Vec<serde_json::Value> = Vec::new();
    let bots = storage.list_managed_bots().unwrap_or_default();
    let all_bot_msgs = storage.list_all_bot_chat_messages().unwrap_or_default();
    for bot in bots {
        if Some(bot.id.as_str()) == excl_bot || !crate::api::bots::principal_allows_bot(principal, &bot) {
            continue;
        }
        let sub = storage
            .list_bot_subscribers(&bot.id)
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.chat_id == user_id);
        let mut msg_count = 0usize;
        let mut unread_count = 0usize;
        let mut last_msg_at = String::new();
        for m in all_bot_msgs.iter().filter(|m| m.bot_id == bot.id && m.chat_id == user_id) {
            msg_count += 1;
            if m.direction == "in" && !m.read {
                unread_count += 1;
            }
            if m.created_at > last_msg_at {
                last_msg_at = m.created_at.clone();
            }
        }
        if sub.is_some() || msg_count > 0 {
            let last_active = if !last_msg_at.is_empty() {
                last_msg_at
            } else {
                sub.as_ref()
                    .map(|s| s.last_seen_at.clone())
                    .unwrap_or_default()
            };
            other_bots.push(json!({
                "bot_id": bot.id,
                "bot_name": bot.display_label(),
                "bot_username": bot.username,
                "unread_count": unread_count,
                "message_count": msg_count,
                "last_active_at": last_active,
                "blocked": sub.as_ref().map(|s| s.blocked).unwrap_or(false),
                "tags": sub.as_ref().map(|s| s.tags.clone()).unwrap_or_default(),
            }));
        }
    }
    other_bots.sort_by(|a, b| {
        b["unread_count"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["unread_count"].as_u64().unwrap_or(0))
            .then_with(|| {
                b["last_active_at"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(a["last_active_at"].as_str().unwrap_or(""))
            })
    });
    other_bots.truncate(12);

    let dm_dedup_status = storage
        .dedup_lookup_statuses(&[user_id])
        .ok()
        .and_then(|m| m.get(&user_id).cloned());
    let total_collisions = other_accounts.len() + other_bots.len();
    json!({
        "other_accounts": other_accounts,
        "other_bots": other_bots,
        "dm_dedup_status": dm_dedup_status,
        "total_collisions": total_collisions,
    })
}

/// 查询指定私聊客户在本地 CRM 线索池中的建档记录、全局私信黑名单状态及跨号/跨 Bot 防撞单触达记录。
pub async fn get_inbox_lead(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(user_id): Path<i64>,
    Query(query): Query<InboxLeadQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if user_id <= 0 {
        return Ok(Json(json!({
            "lead": serde_json::Value::Null,
            "blacklisted": false,
            "intent_score": 0,
            "timeline_count": 0,
            "recent_timeline": [],
            "cross_touchpoints": {
                "other_accounts": [],
                "other_bots": [],
                "dm_dedup_status": serde_json::Value::Null,
                "total_collisions": 0,
            },
        })));
    }
    let lead = state.storage.get_lead_by_user_id(user_id)?;
    let blacklisted = state.storage.dedup_is_blacklisted(user_id)?;
    let (intent_score, timeline_count, recent_timeline) = if let Some(ref l) = lead {
        let evs = state.storage.list_lead_timeline(user_id).unwrap_or_default();
        let sc = crate::models::compute_lead_intent_score(l, evs.len(), blacklisted);
        let cnt = evs.len();
        let rec: Vec<_> = evs.into_iter().take(5).collect();
        (sc, cnt, rec)
    } else {
        (0, 0, Vec::new())
    };
    let cross_touchpoints = collect_customer_cross_touchpoints(
        &state.storage,
        &principal,
        user_id,
        query.account_id.as_deref(),
        None,
    );
    Ok(Json(json!({
        "lead": lead,
        "blacklisted": blacklisted,
        "intent_score": intent_score,
        "timeline_count": timeline_count,
        "recent_timeline": recent_timeline,
        "cross_touchpoints": cross_touchpoints,
    })))
}

/// 返回可用于对话转派的活跃团队成员清单（仅公开用户名与角色标签，且按标签隔离租户过滤，绝不暴露跨组名单或敏感信息）。
pub async fn list_inbox_agents(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let mut agents = vec![json!({
        "username": state.config.admin_username,
        "role": "admin",
        "role_label": crate::auth::role_label("admin"),
        "allowed_tags": Vec::<String>::new(),
    })];
    for u in state.storage.list_panel_users()? {
        if !u.enabled || !matches!(u.role.as_str(), "admin" | "operator" | "support") {
            continue;
        }
        if u.username.eq_ignore_ascii_case(&state.config.admin_username) {
            continue;
        }
        if !agent_visible_to_principal(&principal, &u) {
            continue;
        }
        agents.push(json!({
            "username": u.username,
            "role": u.role,
            "role_label": crate::auth::role_label(&u.role),
            "allowed_tags": u.allowed_tags,
        }));
    }
    Ok(Json(json!({ "agents": agents })))
}

#[derive(Debug, Deserialize)]
pub struct QuickInboxLeadReq {
    pub user_id: i64,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default = "default_inbox_lead_status")]
    pub status: String,
    #[serde(default)]
    pub note: String,
    /// 为 true 且 `tag` 为空时显式清空该线索的既有 CRM 标签（默认 false 保持向后兼容不误清空）。
    #[serde(default)]
    pub clear_tag: bool,
    /// 为 true 且 `note` 为空时显式清空该线索的既有 CRM 备注（默认 false 保持向后兼容不误清空）。
    #[serde(default)]
    pub clear_note: bool,
}

fn default_inbox_lead_status() -> String {
    "replied".to_string()
}

/// 在客服聊天窗口一键将当前客户建档/更新至本地线索池（允许 support / operator / admin 使用）。
pub async fn quick_save_inbox_lead(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<QuickInboxLeadReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.user_id <= 0 {
        return Err(AppError::bad_request("仅支持对有效的私聊用户（正整数用户 ID）执行入池建档"));
    }
    let status = crate::api::direct::normalize_lead_status(&req.status)?;
    let prev_lead = state.storage.get_lead_by_user_id(req.user_id)?;
    let now = crate::storage::now_str();
    let clean_tag: String = req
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
    if !req.tag.trim().is_empty() && clean_tag.is_empty() {
        return Err(AppError::bad_request(
            "线索分组标签无效（请勿仅包含 # 或控制字符；如需清空标签请传 clear_tag=true 与空标签）",
        ));
    }
    let clean_note: String = req
        .note
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(400)
        .collect::<String>()
        .trim()
        .to_string();
    let clean_username: String = req
        .username
        .trim()
        .trim_start_matches('@')
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    let clean_name: String = req
        .name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_string();
    let clean_phone: String = req
        .phone
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    // 仅在首次建档时填充「收件箱建档」来源，更新已有采集/导入线索时留空以保留其原始来源群组与活跃度归因
    let is_new_lead = prev_lead.is_none();
    let entry = crate::models::LeadPoolEntry {
        user_id: req.user_id,
        username: clean_username.clone(),
        name: clean_name.clone(),
        phone: clean_phone,
        source_group: if is_new_lead {
            "收件箱建档".to_string()
        } else {
            String::new()
        },
        source: if is_new_lead {
            "inbox".to_string()
        } else {
            String::new()
        },
        last_seen_label: if is_new_lead {
            "在线".to_string()
        } else {
            String::new()
        },
        is_premium: false,
        tag: clean_tag.clone(),
        status: status.to_string(),
        note: clean_note.clone(),
        follow_up_count: 0,
        last_contacted_at: String::new(),
        last_variant: String::new(),
        created_at: now.clone(),
        updated_at: now,
    };
    state.storage.upsert_leads(&[entry])?;
    // 显式覆写 status、清洗后的 tag 与截断后的 note（支持按 clear_tag / clear_note 显式清空，默认空串不覆盖原值）
    let tag_update = if !clean_tag.is_empty() {
        Some(clean_tag.as_str())
    } else if req.clear_tag {
        Some("")
    } else {
        None
    };
    let note_update = if !clean_note.is_empty() {
        Some(clean_note.as_str())
    } else if req.clear_note {
        Some("")
    } else {
        None
    };
    state
        .storage
        .update_lead_crm(req.user_id, Some(status), tag_update, note_update)?;
    let saved_lead = state.storage.get_lead_by_user_id(req.user_id)?;
    if prev_lead.is_none() {
        let _ = state.storage.append_lead_timeline_event(
            req.user_id,
            "created",
            &format!("收件箱快捷入池（阶段：{status}）"),
            &clean_note,
            &principal.username,
        );
        crate::notify::emit_business_event_async(
            state.storage.clone(),
            "lead_created",
            json!({
                "source": "inbox_quick_save",
                "user_id": req.user_id,
                "username": clean_username,
                "name": clean_name,
                "status": status,
                "tag": clean_tag,
                "operator": principal.username,
            }),
        );
    } else if prev_lead.as_ref().map(|l| l.status.as_str()) != Some(status) {
        let _ = state.storage.append_lead_timeline_event(
            req.user_id,
            "status_changed",
            &format!("收件箱推进阶段为「{status}」"),
            &clean_note,
            &principal.username,
        );
        crate::notify::emit_business_event_async(
            state.storage.clone(),
            "lead_status_changed",
            json!({
                "source": "inbox_quick_save",
                "user_id": req.user_id,
                "previous_status": prev_lead.as_ref().map(|l| l.status.as_str()).unwrap_or(""),
                "status": status,
                "tag": clean_tag,
                "operator": principal.username,
            }),
        );
    } else if !clean_note.is_empty() && prev_lead.as_ref().map(|l| l.note.as_str()) != Some(clean_note.as_str()) {
        let _ = state.storage.append_lead_timeline_event(
            req.user_id,
            "note_updated",
            "收件箱更新客户档案备注",
            &clean_note,
            &principal.username,
        );
    }
    let blacklisted = state.storage.dedup_is_blacklisted(req.user_id).unwrap_or(false);
    let (intent_score, timeline_count, recent_timeline) = if let Some(ref l) = saved_lead {
        let evs = state.storage.list_lead_timeline(req.user_id).unwrap_or_default();
        let sc = crate::models::compute_lead_intent_score(l, evs.len(), blacklisted);
        let cnt = evs.len();
        let rec: Vec<_> = evs.into_iter().take(5).collect();
        (sc, cnt, rec)
    } else {
        (0, 0, Vec::new())
    };
    state.tasks.append_audit_log(
        "-",
        "收件箱快捷线索建档",
        "成功",
        &format!("用户 {} ({}) · 状态={status}", clean_name, req.user_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "status": status,
        "lead": saved_lead,
        "intent_score": intent_score,
        "timeline_count": timeline_count,
        "recent_timeline": recent_timeline,
    })))
}

#[derive(Debug, Deserialize)]
pub struct QuickBlacklistReq {
    pub user_id: i64,
    #[serde(default)]
    pub title: String,
}

/// 在客服聊天窗口一键将对方加入私信防重黑名单（后续监控/群私发永久跳过，并在线索池同步标记为 ignored 且推送业务事件）。
pub async fn quick_blacklist_inbox_user(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<QuickBlacklistReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.user_id <= 0 {
        return Err(AppError::bad_request("无效的用户 ID"));
    }
    let prev_lead = state.storage.get_lead_by_user_id(req.user_id)?;
    state.storage.dedup_add_blacklist(&[req.user_id])?;
    let crm_updated = state
        .storage
        .update_lead_crm(req.user_id, Some("ignored"), None, None)?;
    let updated_lead = state.storage.get_lead_by_user_id(req.user_id)?;
    if crm_updated {
        if let Some(prev) = prev_lead.as_ref() {
            if prev.status != "ignored" {
                crate::notify::emit_business_event_async(
                    state.storage.clone(),
                    "lead_status_changed",
                    json!({
                        "source": "inbox_blacklist",
                        "user_id": req.user_id,
                        "previous_status": prev.status,
                        "status": "ignored",
                        "tag": prev.tag,
                        "operator": principal.username,
                    }),
                );
            }
        }
    }
    let clean_title = sanitize_audit_snippet(&req.title, 120);
    state.tasks.append_audit_log(
        "-",
        "收件箱快捷拉黑",
        "成功",
        &format!("已拉黑用户 {} ({})", clean_title, req.user_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "blacklisted": true,
        "lead": updated_lead,
    })))
}

/// 在客服聊天窗口一键将误拉黑用户移出全局私信黑名单（严格仅移除 `blacklisted` 状态记录，绝不误删正常已发防重账本）。
pub async fn quick_unblacklist_inbox_user(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(user_id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    if user_id <= 0 {
        return Err(AppError::bad_request("无效的用户 ID"));
    }
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "标签隔离账号无权移除全局私信黑名单记录，请联系超级管理员或全局客服操作",
        ));
    }
    let prev_lead = state.storage.get_lead_by_user_id(user_id)?;
    // 原子按 status='blacklist' 条件删除，彻底杜绝并发窗口误删正常已发/发送中防重账本
    let removed = state.storage.dedup_remove_blacklisted(user_id)?;
    if removed {
        // 对称恢复：若该客户因快捷拉黑被标为 ignored，解除黑名单时自动恢复为 replied 避免后续漏跟进
        if let Some(ref prev) = prev_lead {
            if prev.status == "ignored" {
                if state
                    .storage
                    .update_lead_crm(user_id, Some("replied"), None, None)?
                {
                    crate::notify::emit_business_event_async(
                        state.storage.clone(),
                        "lead_status_changed",
                        json!({
                            "source": "inbox_unblacklist",
                            "user_id": user_id,
                            "previous_status": "ignored",
                            "status": "replied",
                            "tag": prev.tag,
                            "operator": principal.username,
                        }),
                    );
                }
            }
        }
        state.tasks.append_audit_log(
            "-",
            "收件箱移除黑名单",
            "成功",
            &format!("已将用户 {user_id} 移出全局私信黑名单"),
            &principal.username,
        );
    }
    let lead = state.storage.get_lead_by_user_id(user_id)?;
    Ok(Json(json!({
        "ok": true,
        "removed": removed,
        "blacklisted": false,
        "lead": lead,
    })))
}

#[derive(Debug, Deserialize)]
pub struct TranslateInboxReq {
    pub text: String,
    #[serde(default)]
    pub target_lang: String,
}

/// 客服收件箱多语言实时翻译接口（对 admin / operator / support 均开放，密钥由后端保管不泄露给前端）。
pub async fn translate_inbox_text(
    State(state): State<AppState>,
    Json(req): Json<TranslateInboxReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.text.trim().is_empty() {
        return Err(AppError::bad_request("请输入需要翻译的消息内容"));
    }
    if req.text.chars().count() > 8192 {
        return Err(AppError::bad_request("单次翻译文本不能超过 8192 字符"));
    }
    let settings = state.storage.get_settings()?;
    if !settings.translate_enabled {
        return Err(AppError::bad_request(
            "尚未开启翻译引擎，请管理员前往「系统设置」配置并启用翻译接口",
        ));
    }
    let clean_target_lang = req.target_lang.trim();
    if clean_target_lang.chars().count() > 32 || clean_target_lang.chars().any(char::is_control) {
        return Err(AppError::bad_request("目标语言标识格式无效（最多 32 字符且不得包含控制字符）"));
    }
    let target = if clean_target_lang.is_empty() {
        settings.translate_default_target.clone()
    } else {
        clean_target_lang.to_string()
    };
    let translated =
        crate::notify::translate_text_with_settings(&settings, &req.text, &target).await?;
    Ok(Json(json!({
        "translated": translated,
        "target_lang": target,
        "provider": settings.translate_provider,
    })))
}

#[derive(Debug, Deserialize)]
pub struct AiDraftHistoryTurn {
    pub outgoing: bool,
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct AiDraftInboxReq {
    pub account_id: String,
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub rule_id: Option<String>,
    #[serde(default)]
    pub custom_prompt: Option<String>,
    /// 前端已加载的最近若干条对话记录（提供时直接复用，避免重复请求 Telegram MTProto）
    #[serde(default)]
    pub recent_messages: Vec<AiDraftHistoryTurn>,
}

/// 客服收件箱 AI 辅写拟稿接口（开放给 admin / operator / support，严格校验账号分组隔离权限）：
/// 读取当前对话最近上下文与可选自动回复知识库 Prompt，生成一条拟人回复草稿供人工审阅后发送。
pub async fn ai_draft_inbox_reply(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<AiDraftInboxReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !req.account_id.trim().is_empty() {
        if let Some(acc) = state.storage.get_account(req.account_id.trim())? {
            principal.ensure_account_access(&acc)?;
        }
    }
    let settings = state.storage.get_settings()?;
    if !settings.translate_enabled {
        return Err(AppError::bad_request(
            "尚未开启 AI / 翻译引擎，请管理员前往「系统设置」配置 OpenAI 兼容模型接口",
        ));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request(
            "AI 辅写拟稿需使用 OpenAI 兼容大模型协议（DeepL 仅支持翻译）",
        ));
    }

    // 解析业务知识库 Prompt 与可选分类过滤：优先自定义提示词（上限 4000 字符），其次指定自动回复规则的 ai_prompt 与 kb_categories
    let mut prompt: String = req
        .custom_prompt
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(4000)
        .collect();
    let mut rule_kb_categories: Vec<String> = Vec::new();
    if let Some(rid) = req.rule_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(rules) = state.storage.list_auto_reply_rules() {
            if let Some(r) = rules.into_iter().find(|x| x.id == rid) {
                if !crate::api::direct::auto_reply_rule_visible_to_principal(&r, &principal) {
                    return Err(AppError::forbidden(
                        "无权引用其他标签分组的自动回复规则提示词或知识库范围",
                    ));
                }
                rule_kb_categories = r.kb_categories;
                if prompt.is_empty() {
                    if !r.ai_prompt.trim().is_empty() {
                        prompt = r.ai_prompt.chars().take(4000).collect();
                    } else if !r.reply_text.trim().is_empty() {
                        prompt = format!("参考标准回复口径：{}", r.reply_text)
                            .chars()
                            .take(4000)
                            .collect();
                    }
                }
            }
        }
    }

    let recent_slice = if req.recent_messages.len() > 200 {
        &req.recent_messages[req.recent_messages.len() - 200..]
    } else {
        &req.recent_messages[..]
    };
    let mut history: Vec<(bool, String)> = recent_slice
        .iter()
        .filter(|m| !m.text.trim().is_empty())
        .map(|m| (m.outgoing, m.text.trim().chars().take(2000).collect()))
        .collect();
    if history.len() > 8 {
        history = history.split_off(history.len() - 8);
    }

    // 若前端未传入上下文且指定了有效账号与对话，回退直连 Telegram 拉取最近 8 条消息
    if history.is_empty() && !req.account_id.trim().is_empty() && is_valid_dialog_id(req.dialog_id) {
        if let Ok(Some(acc)) = state.storage.get_account(req.account_id.trim()) {
            match state.history_pool.get_or_connect(&acc, &settings).await {
                Ok(managed) => {
                    let ah = parse_access_hash_str(&req.access_hash);
                    if let Ok(pref) = state
                        .history_pool
                        .resolve_peer_ref(&acc.id, req.dialog_id, ah)
                        .await
                    {
                        let hq = HistoryQuery {
                            limit: 8,
                            offset_id: 0,
                            min_id: 0,
                            query: None,
                            media_filter: None,
                            date_from: None,
                            date_to: None,
                        };
                        match fetch_dialog_messages(
                            &managed.client,
                            pref,
                            &hq,
                            &state.shutdown_cancel,
                        )
                        .await
                        {
                            Ok(page) => {
                                for m in page.messages {
                                    if !m.text.trim().is_empty() {
                                        history.push((m.outgoing, m.text));
                                    }
                                }
                            }
                            Err(e) => {
                                handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
                            }
                        }
                    }
                }
                Err(e) => {
                    handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
                }
            }
        }
    }

    let latest_incoming = history
        .iter()
        .rev()
        .find(|(out, _)| !*out)
        .map(|(_, t)| t.clone())
        .or_else(|| history.last().map(|(_, t)| t.clone()))
        .unwrap_or_else(|| "你好，请问有什么可以帮您？".to_string());
    let sender_name_owned: String = req.sender_name.trim().chars().take(120).collect();
    let sender_name = if sender_name_owned.is_empty() {
        "客户"
    } else {
        sender_name_owned.as_str()
    };

    let kb_all = state.storage.list_kb_entries().unwrap_or_default();
    let kb_matched = crate::notify::select_relevant_kb_entries_for_categories(
        &kb_all,
        &latest_incoming,
        &rule_kb_categories,
        5,
    );
    let kb_context = crate::notify::format_kb_context(&kb_matched);
    let matched_kb_titles: Vec<String> = kb_matched.into_iter().map(|k| k.title).collect();

    let draft = crate::notify::generate_ai_auto_reply(
        &settings,
        &prompt,
        &kb_context,
        &history,
        sender_name,
        &latest_incoming,
    )
    .await?;

    Ok(Json(json!({
        "draft": draft,
        "model": settings.translate_model,
        "matched_kb_titles": matched_kb_titles,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SummarizeInboxReq {
    pub account_id: String,
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub recent_messages: Vec<AiDraftHistoryTurn>,
}

/// 聚合收件箱 AI 对话摘要与客户意向评级接口（支持 admin / operator / support，自动校验账号分组隔离权限）。
pub async fn summarize_inbox_dialog(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SummarizeInboxReq>,
) -> AppResult<Json<crate::notify::InboxSummaryResult>> {
    if !req.account_id.trim().is_empty() {
        if let Some(acc) = state.storage.get_account(req.account_id.trim())? {
            principal.ensure_account_access(&acc)?;
        }
    }
    let settings = state.storage.get_settings()?;
    if !settings.translate_enabled {
        return Err(AppError::bad_request(
            "尚未开启 AI / 翻译引擎，请管理员前往「系统设置」配置 OpenAI 兼容模型接口",
        ));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request(
            "AI 对话摘要需使用 OpenAI 兼容大模型协议（DeepL 仅支持翻译）",
        ));
    }

    let recent_slice = if req.recent_messages.len() > 200 {
        &req.recent_messages[req.recent_messages.len() - 200..]
    } else {
        &req.recent_messages[..]
    };
    let mut history: Vec<(bool, String)> = recent_slice
        .iter()
        .filter(|m| !m.text.trim().is_empty())
        .map(|m| (m.outgoing, m.text.trim().chars().take(2000).collect()))
        .collect();
    if history.len() > 20 {
        history = history.split_off(history.len() - 20);
    }

    if history.is_empty() && !req.account_id.trim().is_empty() && is_valid_dialog_id(req.dialog_id) {
        if let Ok(Some(acc)) = state.storage.get_account(req.account_id.trim()) {
            match state.history_pool.get_or_connect(&acc, &settings).await {
                Ok(managed) => {
                    let ah = parse_access_hash_str(&req.access_hash);
                    if let Ok(pref) = state
                        .history_pool
                        .resolve_peer_ref(&acc.id, req.dialog_id, ah)
                        .await
                    {
                        let hq = HistoryQuery {
                            limit: 20,
                            offset_id: 0,
                            min_id: 0,
                            query: None,
                            media_filter: None,
                            date_from: None,
                            date_to: None,
                        };
                        match fetch_dialog_messages(
                            &managed.client,
                            pref,
                            &hq,
                            &state.shutdown_cancel,
                        )
                        .await
                        {
                            Ok(page) => {
                                for m in page.messages {
                                    if !m.text.trim().is_empty() {
                                        history.push((m.outgoing, m.text));
                                    }
                                }
                            }
                            Err(e) => {
                                handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
                            }
                        }
                    }
                }
                Err(e) => {
                    handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
                }
            }
        }
    }

    let customer_name_owned: String = req.sender_name.trim().chars().take(120).collect();
    let customer_name = if customer_name_owned.is_empty() {
        "客户"
    } else {
        customer_name_owned.as_str()
    };
    let result =
        crate::notify::summarize_inbox_conversation(&settings, customer_name, &history).await?;
    Ok(Json(result))
}

/// 读取指定账号在 Telegram 服务端配置的原生聊天文件夹分组（`GET /api/accounts/{id}/dialogs/folders`）。
pub async fn list_dialog_folders_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取对话文件夹"));
    }
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let folders = match crate::telegram::history_ops::fetch_account_dialog_folders(
        &managed.client,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(list) => list,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "folders": folders,
    })))
}

/// 在线创建或更新指定账号的 Telegram 原生聊天分组文件夹（`POST /api/accounts/{id}/dialogs/folders`）。
pub async fn upsert_dialog_folder_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<crate::telegram::history_ops::SaveDialogFolderConfig>,
) -> AppResult<Json<serde_json::Value>> {
    let clean_title = crate::telegram::history_ops::validate_dialog_folder_config(&req)?;
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法编辑对话文件夹",
        ));
    }
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let filter_id = match crate::telegram::history_ops::upsert_account_dialog_folder(
        &managed.client,
        &req,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let folders = crate::telegram::history_ops::fetch_account_dialog_folders(
        &managed.client,
        &state.shutdown_cancel,
    )
    .await
    .unwrap_or_default();
    state.tasks.append_audit_log(
        &acc.phone,
        "保存原生聊天文件夹",
        "成功",
        &format!("文件夹「{clean_title}」(#{filter_id})"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "filter_id": filter_id,
        "folders": folders,
        "message": format!("已同步 Telegram 文件夹「{clean_title}」"),
    })))
}

/// 删除指定账号的 Telegram 原生聊天分组文件夹（`DELETE /api/accounts/{id}/dialogs/folders/{filter_id}`）。
pub async fn delete_dialog_folder_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, filter_id)): Path<(String, i32)>,
) -> AppResult<Json<serde_json::Value>> {
    if !(2..=255).contains(&filter_id) {
        return Err(AppError::bad_request("文件夹 ID 无效（需在 2..=255 之间）"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法删除对话文件夹",
        ));
    }
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    if let Err(e) = crate::telegram::history_ops::delete_account_dialog_folder(
        &managed.client,
        filter_id,
        &state.shutdown_cancel,
    )
    .await
    {
        handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
        return Err(e);
    }
    let folders = crate::telegram::history_ops::fetch_account_dialog_folders(
        &managed.client,
        &state.shutdown_cancel,
    )
    .await
    .unwrap_or_default();
    state.tasks.append_audit_log(
        &acc.phone,
        "删除原生聊天文件夹",
        "成功",
        &format!("已移除文件夹 #{filter_id}"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "filter_id": filter_id,
        "folders": folders,
        "message": "已从 Telegram 移除该聊天文件夹",
    })))
}

#[derive(Debug, Deserialize)]
pub struct SearchGlobalMessagesQuery {
    pub q: String,
    /// `"all"` | `"private"` | `"group"` | `"channel"`
    #[serde(default)]
    pub scope: String,
    pub limit: Option<i32>,
}

/// 在指定账号的全部私聊/群聊/频道中执行 Telegram 服务端全文检索（`GET /api/accounts/{id}/messages/search-global`）。
pub async fn search_global_messages_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<SearchGlobalMessagesQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let clean_q = q.q.trim();
    if clean_q.is_empty() {
        return Err(AppError::bad_request("请输入全局消息检索关键词"));
    }
    if clean_q.chars().any(char::is_control) {
        return Err(AppError::bad_request("全局检索关键词不能包含换行或控制字符"));
    }
    if clean_q.chars().count() > 128 {
        return Err(AppError::bad_request("全局检索关键词长度不能超过 128 字符"));
    }
    let norm_scope = crate::telegram::history_ops::normalize_global_search_scope(&q.scope)?;
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法执行全局消息检索"));
    }
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let hits = match crate::telegram::history_ops::search_account_messages_global(
        &managed.client,
        clean_q,
        norm_scope,
        q.limit.unwrap_or(40),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(list) => list,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "query": clean_q,
        "count": hits.len(),
        "hits": hits,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeleteMessagesReq {
    pub dialog_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
    pub msg_ids: Vec<i32>,
}

/// 在当前对话内一次 RPC 批量删除多条消息（1–100 条，`POST /api/accounts/{id}/messages/batch-delete`）。
pub async fn batch_delete_messages_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<BatchDeleteMessagesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.dialog_id) {
        return Err(AppError::bad_request("缺少有效的对话 ID"));
    }
    let clean_ids = crate::telegram::history_ops::sanitize_batch_delete_msg_ids(&req.msg_ids)?;
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法批量删除消息"));
    }
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let ah = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, ah)
        .await?;
    let deleted = match crate::telegram::history_ops::delete_dialog_messages_batch(
        &managed.client,
        peer_ref,
        &clean_ids,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(n) => n,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    state.tasks.append_audit_log(
        &acc.phone,
        "批量删除聊天消息",
        "成功",
        &format!("对话 {} · 删除 {deleted} 条", req.dialog_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "deleted": deleted,
        "msg_ids": clean_ids,
    })))
}

#[derive(Debug, Deserialize)]
pub struct UnpinAllMessagesReq {
    pub dialog_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
}

/// 一键取消指定对话中的全部置顶消息（`POST /api/accounts/{id}/messages/unpin-all`）。
pub async fn unpin_all_messages_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<UnpinAllMessagesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.dialog_id) {
        return Err(AppError::bad_request("缺少有效的对话 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法取消置顶"));
    }
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let ah = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, ah)
        .await?;
    if let Err(e) = crate::telegram::history_ops::unpin_all_dialog_messages(
        &managed.client,
        peer_ref,
        &state.shutdown_cancel,
    )
    .await
    {
        handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
        return Err(e);
    }
    state.tasks.append_audit_log(
        &acc.phone,
        "清空对话全部置顶",
        "成功",
        &format!("对话 {}", req.dialog_id),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct VotePollReq {
    pub dialog_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
    pub msg_id: i32,
    #[serde(default)]
    pub options: Vec<String>,
}

/// 在会话内直接对 Telegram 原生投票/问答消息进行投票或撤销投票（`POST /api/accounts/{id}/messages/vote`）。
pub async fn vote_poll_message_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<VotePollReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(req.dialog_id) || req.msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的对话 ID 或消息 ID"));
    }
    // 预校验投票选项编码
    let _ = crate::telegram::history_ops::decode_poll_vote_options(&req.options)?;
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法投票"));
    }
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let ah = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, ah)
        .await?;
    let poll = match crate::telegram::history_ops::vote_in_poll(
        &managed.client,
        peer_ref,
        req.msg_id,
        &req.options,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let action_desc = if req.options.is_empty() {
        format!("对话 {} 消息 #{}（撤销投票）", req.dialog_id, req.msg_id)
    } else {
        format!(
            "对话 {} 消息 #{}（已选 {} 项）",
            req.dialog_id,
            req.msg_id,
            req.options.len()
        )
    };
    state.tasks.append_audit_log(
        &acc.phone,
        "会话投票互动",
        "成功",
        &action_desc,
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "poll": poll,
    })))
}

#[derive(Debug, Deserialize)]
pub struct PostCommentsQuery {
    pub dialog_id: i64,
    pub msg_id: i32,
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 读取频道某条帖子下的评论讨论区消息列表（`GET /api/accounts/{id}/messages/comments`）。
pub async fn list_post_comments_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<PostCommentsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if q.dialog_id >= 0 || q.dialog_id == i64::MIN || q.msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的频道对话 ID（须为负数频道 ID）或帖子消息 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取评论区"));
    }
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let ah = parse_access_hash_str(&q.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, q.dialog_id, ah)
        .await?;
    let thread = match crate::telegram::history_ops::fetch_post_comments(
        &managed.client,
        peer_ref,
        q.msg_id,
        q.limit.unwrap_or(50),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    Ok(Json(json!({
        "ok": true,
        "thread": thread,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SendPostCommentReq {
    pub dialog_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
    pub msg_id: i32,
    pub text: String,
    #[serde(default)]
    pub reply_to_comment_id: Option<i32>,
}

/// 在频道某条帖子的绑定讨论群中直接发表评论或回复指定评论（`POST /api/accounts/{id}/messages/comments`）。
pub async fn send_post_comment_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<SendPostCommentReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.dialog_id >= 0 || req.dialog_id == i64::MIN || req.msg_id <= 0 {
        return Err(AppError::bad_request("缺少有效的频道对话 ID（须为负数频道 ID）或帖子消息 ID"));
    }
    validate_telegram_utf16_text(&req.text, 4096, true, "评论内容")?;
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法发表评论"));
    }
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let ah = parse_access_hash_str(&req.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, req.dialog_id, ah)
        .await?;
    let comment = match crate::telegram::history_ops::send_post_comment(
        &managed.client,
        peer_ref,
        req.msg_id,
        &req.text,
        req.reply_to_comment_id.filter(|&id| id > 0),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    state.tasks.append_audit_log(
        &acc.phone,
        "回复频道帖子评论",
        "成功",
        &format!("频道 {} 帖子 #{} -> 评论 #{}", req.dialog_id, req.msg_id, comment.id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "comment": comment,
    })))
}

#[derive(Debug, Deserialize)]
pub struct DialogMediaCountsQuery {
    pub dialog_id: i64,
    pub access_hash: Option<String>,
}

/// 拉取单个对话服务端 6 类共享媒体实时数量统计（`GET /api/accounts/{id}/messages/media-counts`，`messages.getSearchCounters`）。
pub async fn get_dialog_media_counts_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<DialogMediaCountsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_dialog_id(q.dialog_id) {
        return Err(AppError::bad_request("缺少有效的对话 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let managed = match state.history_pool.get_or_connect(&acc, &settings).await {
        Ok(m) => m,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    let ah = parse_access_hash_str(&q.access_hash);
    let peer_ref = state
        .history_pool
        .resolve_peer_ref(&acc.id, q.dialog_id, ah)
        .await?;
    let counts = match crate::telegram::history_ops::get_dialog_media_counts(
        &managed.client,
        peer_ref,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            handle_history_rpc_err(&state, &acc.id, &e.to_string()).await;
            return Err(e);
        }
    };
    Ok(Json(json!({
        "ok": true,
        "counts": counts,
    })))
}

#[derive(Debug, Deserialize)]
pub struct AiPolishInboxReq {
    pub text: String,
    #[serde(default)]
    pub style: String,
}

/// 纯函数：规范化客服草稿 AI 润色风格枚举。
pub fn normalize_ai_polish_style(raw: &str) -> AppResult<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "professional" => Ok("professional"),
        "persuasive" => Ok("persuasive"),
        "concise" => Ok("concise"),
        "polite_decline" => Ok("polite_decline"),
        other => Err(AppError::bad_request(format!(
            "不支持的润色风格「{other}」（仅支持 professional / persuasive / concise / polite_decline）"
        ))),
    }
}

/// 客服收件箱与 Bot 对话台 AI 草稿润色接口（`POST /api/inbox/ai-polish`，对 admin / operator / support 开放）。
pub async fn ai_polish_inbox_draft_handler(
    State(state): State<AppState>,
    Json(req): Json<AiPolishInboxReq>,
) -> AppResult<Json<serde_json::Value>> {
    let trimmed = req.text.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("请先输入需要润色的回复草稿"));
    }
    if trimmed.chars().count() > 4000 {
        return Err(AppError::bad_request("单次润色草稿长度不能超过 4000 字符"));
    }
    let style = normalize_ai_polish_style(&req.style)?;
    let settings = state.storage.get_settings()?;
    let polished = crate::notify::polish_support_draft_with_ai(&settings, trimmed, style).await?;
    Ok(Json(json!({
        "ok": true,
        "style": style,
        "polished": polished,
    })))
}
