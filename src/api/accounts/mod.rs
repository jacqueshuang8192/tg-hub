//! 账号管理 HTTP API 模块（按子领域拆分为 4 个文件）。
//!
//! - [`mod.rs`](self)：账号列表、批量删除、单号/批量备注与代理连接更新
//! - [`import_export`]：`.session`/`.json`/`.zip`（含 `tdata`）、StringSession 批量导入与加密备份导出
//! - [`phone_login`]：手机号验证码 + 二步密码交互式在线登录主号/新号
//! - [`security_groups`]：登录/双向体检触发、批量测速、群组同步、静音归档、活跃设备与 2FA 管理

pub mod import_export;
pub mod phone_login;
pub mod security_groups;

pub use import_export::{
    export_accounts, export_string_sessions, import_accounts, import_string_sessions,
};
pub use phone_login::{
    get_api_defaults, phone_login_cancel, phone_login_start, phone_login_submit, qr_login_cancel,
    qr_login_password, qr_login_poll, qr_login_start,
};
pub use security_groups::{
    add_account_contact_handler, batch_refresh_groups, batch_test_proxy, clear_account_drafts,
    decline_twofa_reset, delete_account_contact_handler, get_account_live_profile_handler,
    get_account_privacy, get_joined_groups, get_twofa, kick_devices, kick_web_sessions,
    list_account_contacts_handler, list_blocked_peers, list_devices, list_web_sessions,
    patch_account_live_profile_handler, patch_account_privacy, refresh_joined_groups,
    set_account_personal_channel_handler, set_device_ttl, start_batch_mute_archive,
    start_batch_security_harden, start_login_check, start_mute_archive, start_restriction_check,
    start_warmup_task, unblock_blocked_peer, update_account_avatar_handler, update_twofa,
};

use std::path::PathBuf;

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{AccountConnection, AccountRecord, ConnectionMode, ProxyType};
use crate::storage::now_str;
use crate::telegram::proxy::{parse_proxy_lines, validate_proxy};

/// 官方 Telegram Desktop 兜底 `api_id`（当上传的协议号缺少 `.json` 或未携带 `api_id` 时使用）。
pub(super) const TDESKTOP_FALLBACK_API_ID: i32 = 2040;
/// 官方 Telegram Desktop 兜底 `api_hash`。
pub(super) const TDESKTOP_FALLBACK_API_HASH: &str = "b18441a1ff607e10a989891a5462e627";

/// 按角色对账号敏感连接字段脱敏：
/// - 所有非 `admin` 角色（含 `operator` 与 `support`）均隐藏代理密码并置位 `password_required`，防止借代理池分配接口套取全局代理明文密码；
/// - `support`（仅客服）额外清空代理用户名，最小化凭据暴露面。
pub fn redact_account_for_role(mut acc: AccountRecord, role: &str) -> AccountRecord {
    if role != "admin" {
        if !acc.connection.password.is_empty() {
            acc.connection.password_required = true;
            acc.connection.password.clear();
        }
        if role == "support" {
            acc.connection.username.clear();
        }
    }
    acc
}

/// 带运行时统计扩展字段的账号列表响应项（向前端透出累计养号成功次数，无需修改核心表结构）。
#[derive(Debug, serde::Serialize)]
pub struct AccountListItem {
    #[serde(flatten)]
    pub account: AccountRecord,
    pub warmup_runs: u32,
}

/// 获取当前面板中全部已导入账号列表（按 RBAC 角色与标签白名单过滤，脱敏代理账密并附带累计养号次数）。
pub async fn list_accounts(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<Vec<AccountListItem>>> {
    let warmup_map = state.storage.list_warmup_runs();
    let list: Vec<AccountListItem> = state
        .storage
        .list_accounts()?
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .map(|a| {
            let runs = warmup_map.get(&a.id).copied().unwrap_or(0);
            AccountListItem {
                account: redact_account_for_role(a, &principal.role),
                warmup_runs: runs,
            }
        })
        .collect();
    Ok(Json(list))
}


/// 批量删除账号请求体（可选是否同步移除磁盘 `.session` / `.json` 文件）。
#[derive(Debug, Deserialize)]
pub struct DeleteAccountsReq {
    pub ids: Vec<String>,
    #[serde(default)]
    pub remove_files: bool,
}

/// 校验目标协议号文件路径严格位于受管目录（`sessions/` 或 `manual_masters/`）沙箱内且为常规文件，
/// 返回规范化后的真实绝对路径，防止异常或被篡改的数据库路径越权读取或误删宿主文件。
pub(crate) fn resolve_managed_session_file(
    allowed_roots: &[&std::path::Path],
    raw_path: &str,
) -> Option<PathBuf> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(trimmed);
    let canon_file = std::fs::canonicalize(&candidate).ok()?;
    if !canon_file.is_file() {
        return None;
    }
    for root in allowed_roots {
        if let Ok(canon_root) = std::fs::canonicalize(root) {
            if canon_file.starts_with(&canon_root) {
                return Some(canon_file);
            }
        }
    }
    None
}

/// 仅允许删除位于受管协议号目录（`sessions/` 或 `manual_masters/`）沙箱内的文件，防止异常数据库路径误删宿主文件。
pub(crate) fn remove_session_file_safely(allowed_roots: &[&std::path::Path], raw_path: &str) -> bool {
    resolve_managed_session_file(allowed_roots, raw_path)
        .map(|canon_file| std::fs::remove_file(&canon_file).is_ok())
        .unwrap_or(false)
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct AccountDeleteCascadeSummary {
    pub updated_presets: usize,
    pub deleted_presets: usize,
    pub cleaned_relay_presets: usize,
    pub updated_schedules: usize,
    pub paused_schedules: usize,
}

/// 删除一个或多个协议账号后级联清理悬空引用，杜绝僵尸账号残留与定时计划静默扩权：
/// 1. 群发目标预设 `TargetPreset.targets`：剔除已删账号条目，若预设变空则自动移除空壳预设；
/// 2. 频道搬运预设 `RelayPreset.sources` / `targets`：剔除已删账号条目（保留关键词/替换/Bot 配置便于换号）；
/// 3. 定时计划 `ScheduledJob`：从 `broadcast`（`targets`）、`lead_followup`（`sender_account_ids`）及
///    `login_check`/`restriction_check`/`sync_groups`/`warmup`/`join_groups`（`account_ids`）剔除已删账号；
///    若显式账号/目标集合因此变空且无 `account_tags` 动态标签兜底，则强制自动暂停该计划，严防空 `account_ids` 静默扩大为全量账号扫描。
pub(crate) fn cleanup_deleted_account_references(
    storage: &crate::storage::Storage,
    deleted_ids: &std::collections::HashSet<String>,
) -> AppResult<AccountDeleteCascadeSummary> {
    if deleted_ids.is_empty() {
        return Ok(AccountDeleteCascadeSummary::default());
    }
    let now = now_str();
    let mut summary = AccountDeleteCascadeSummary::default();

    for mut preset in storage.list_target_presets()? {
        let before = preset.targets.len();
        preset
            .targets
            .retain(|t| !deleted_ids.contains(t.account_id.trim()));
        if preset.targets.len() != before {
            if preset.targets.is_empty() {
                let _ = storage.delete_target_preset(&preset.id)?;
                summary.deleted_presets += 1;
            } else {
                preset.updated_at = now.clone();
                storage.upsert_target_preset(&preset)?;
                summary.updated_presets += 1;
            }
        }
    }

    for mut relay in storage.list_relay_presets()? {
        let before_src = relay.sources.len();
        let before_tgt = relay.targets.len();
        relay
            .sources
            .retain(|s| !deleted_ids.contains(s.account_id.trim()));
        relay
            .targets
            .retain(|t| !deleted_ids.contains(t.account_id.trim()));
        if relay.sources.len() != before_src || relay.targets.len() != before_tgt {
            relay.updated_at = now.clone();
            storage.upsert_relay_preset(&relay)?;
            summary.cleaned_relay_presets += 1;
        }
    }

    for mut job in storage.list_scheduled_jobs()? {
        let Some(obj) = job.payload.as_object_mut() else {
            continue;
        };
        let has_account_tags = obj
            .get("account_tags")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .any(|v| v.as_str().map(|s| !s.trim().is_empty()).unwrap_or(false))
            })
            .unwrap_or(false);

        let mut changed = false;
        let mut should_pause = false;

        match job.job_type.as_str() {
            "broadcast" => {
                if let Some(arr) = obj.get_mut("targets").and_then(|v| v.as_array_mut()) {
                    let before = arr.len();
                    arr.retain(|v| {
                        v.get("account_id")
                            .and_then(|a| a.as_str())
                            .map(|id| !deleted_ids.contains(id.trim()))
                            .unwrap_or(true)
                    });
                    if arr.len() != before {
                        changed = true;
                        if before > 0 && arr.is_empty() {
                            should_pause = true;
                        }
                    }
                }
                if let Some(arr) = obj
                    .get_mut("standby_account_ids")
                    .and_then(|v| v.as_array_mut())
                {
                    let before = arr.len();
                    arr.retain(|v| {
                        v.as_str()
                            .map(|id| !deleted_ids.contains(id.trim()))
                            .unwrap_or(true)
                    });
                    if arr.len() != before {
                        changed = true;
                    }
                }
            }
            "lead_followup" => {
                if let Some(arr) = obj
                    .get_mut("sender_account_ids")
                    .and_then(|v| v.as_array_mut())
                {
                    let before = arr.len();
                    arr.retain(|v| {
                        v.as_str()
                            .map(|id| !deleted_ids.contains(id.trim()))
                            .unwrap_or(true)
                    });
                    if arr.len() != before {
                        changed = true;
                        if before > 0 && arr.is_empty() && !has_account_tags {
                            should_pause = true;
                        }
                    }
                }
            }
            "login_check" | "restriction_check" | "sync_groups" | "warmup" | "join_groups" => {
                if let Some(arr) = obj.get_mut("account_ids").and_then(|v| v.as_array_mut()) {
                    let before = arr.len();
                    arr.retain(|v| {
                        v.as_str()
                            .map(|id| !deleted_ids.contains(id.trim()))
                            .unwrap_or(true)
                    });
                    if arr.len() != before {
                        changed = true;
                        if before > 0 && arr.is_empty() && !has_account_tags {
                            should_pause = true;
                        }
                    }
                }
            }
            _ => {}
        }

        if !changed {
            continue;
        }
        if should_pause && job.enabled {
            job.enabled = false;
            job.last_status = "关联账号已删除，计划已自动暂停".to_string();
            summary.paused_schedules += 1;
        }
        job.updated_at = now.clone();
        storage.upsert_scheduled_job(&job)?;
        summary.updated_schedules += 1;
    }

    // 同步清理账号角色矩阵中已删账号的悬空绑定（移除已删执行账号，并擦除 target_groups 上指向已删账号的悬空 account_id / access_hash，同时完整保留目标群列表便于一键换绑新号）
    let _ = storage.update_account_roles_batch(|roles| {
        let mut changed = 0usize;
        for role in roles.iter_mut() {
            let before_accs = role.account_ids.len();
            role.account_ids.retain(|id| !deleted_ids.contains(id.trim()));
            let mut cleared_tgt_owner = false;
            for t in role.target_groups.iter_mut() {
                if deleted_ids.contains(t.account_id.trim()) {
                    t.account_id.clear();
                    t.access_hash = None;
                    cleared_tgt_owner = true;
                }
            }
            if role.account_ids.len() != before_accs || cleared_tgt_owner {
                if role.account_ids.is_empty() && role.schedule_enabled {
                    role.schedule_enabled = false;
                    role.last_status = "关联账号已删除，定时已自动暂停".to_string();
                }
                role.updated_at = now.clone();
                changed += 1;
            }
        }
        changed
    });
    // 同步清理已删账号在跨模块「账号 × 群」禁言跳过账本与 7×24 搬运监听源健康度中的残留条目，防止产生永久性幽灵报错告警
    let _ = storage.clear_engage_write_blocks_for_accounts(deleted_ids);
    let _ = storage.remove_relay_source_health(None, Some(deleted_ids));

    Ok(summary)
}

pub async fn delete_accounts(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<DeleteAccountsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.ids.len() > 5_000 {
        return Err(AppError::bad_request("单次批量删除最多支持 5000 个账号"));
    }
    let mut seen_ids = std::collections::HashSet::new();
    let ids: Vec<String> = req
        .ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_ids.insert(s.clone()))
        .collect();
    if ids.is_empty() {
        return Ok(Json(json!({ "deleted": 0 })));
    }
    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let remove_files = req.remove_files;
    let (existing_ids, files_to_remove, count, cascade) = tokio::task::spawn_blocking(
        move || -> AppResult<(Vec<String>, Vec<(String, String)>, usize, AccountDeleteCascadeSummary)> {
            principal_b.ensure_account_ids_access(&storage, &ids)?;
            // 先记录真实存在的账号 ID 与待删文件路径，并拦截删除与其他隔离租户共享的账号，待数据库事务提交成功并逐出连接池后再删盘
            let mut existing_ids: Vec<String> = Vec::new();
            let mut files_to_remove: Vec<(String, String)> = Vec::new();
            for id in &ids {
                if let Some(acc) = storage.get_account(id)? {
                    ensure_can_delete_shared_tagged_resource(
                        &storage,
                        &principal_b,
                        &acc.tags,
                        &format!("账号 {}", acc.display_label()),
                    )?;
                    existing_ids.push(acc.id);
                    if remove_files {
                        files_to_remove.push((acc.session_path, acc.json_path));
                    }
                }
            }
            if existing_ids.is_empty() {
                return Ok((
                    existing_ids,
                    files_to_remove,
                    0,
                    AccountDeleteCascadeSummary::default(),
                ));
            }
            let count = storage.delete_accounts(&existing_ids)?;
            let deleted_set: std::collections::HashSet<String> =
                existing_ids.iter().cloned().collect();
            let cascade =
                cleanup_deleted_account_references(&storage, &deleted_set).unwrap_or_default();
            Ok((existing_ids, files_to_remove, count, cascade))
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("批量删除账号线程异常: {e}")))??;
    if existing_ids.is_empty() {
        return Ok(Json(json!({ "deleted": 0 })));
    }
    for id in &existing_ids {
        state.history_pool.force_evict(id).await;
        state
            .tasks
            .emit(crate::models::SseEvent::AccountDeleted { id: id.clone() });
    }
    if req.remove_files && !files_to_remove.is_empty() {
        let sessions_dir = state.config.sessions_dir();
        let masters_dir = state.config.manual_masters_dir();
        let _ = tokio::task::spawn_blocking(move || {
            let allowed = [sessions_dir.as_path(), masters_dir.as_path()];
            for (sess, json_p) in files_to_remove {
                remove_session_file_safely(&allowed, &sess);
                remove_session_file_safely(&allowed, &json_p);
            }
        })
        .await;
    }
    if count > 0 {
        let mut extras = Vec::new();
        let preset_total = cascade.updated_presets + cascade.deleted_presets;
        if preset_total > 0 {
            extras.push(format!("清理 {preset_total} 个目标预设"));
        }
        if cascade.cleaned_relay_presets > 0 {
            extras.push(format!("精简 {} 条搬运预设", cascade.cleaned_relay_presets));
        }
        if cascade.paused_schedules > 0 {
            extras.push(format!("自动暂停 {} 条无目标定时计划", cascade.paused_schedules));
        } else if cascade.updated_schedules > 0 {
            extras.push(format!("精简 {} 条定时计划", cascade.updated_schedules));
        }
        let extra_str = if extras.is_empty() {
            String::new()
        } else {
            format!(" · {}", extras.join("，"))
        };
        state.tasks.append_audit_log(
            "-",
            "批量删除账号",
            "成功",
            &format!(
                "移除 {count} 个账号（{}本地文件）{extra_str}",
                if req.remove_files { "含" } else { "保留" }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "deleted": count,
        "updated_presets": cascade.updated_presets,
        "deleted_presets": cascade.deleted_presets,
        "cleaned_relay_presets": cascade.cleaned_relay_presets,
        "updated_schedules": cascade.updated_schedules,
        "paused_schedules": cascade.paused_schedules,
    })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateRemarkReq {
    pub remark: String,
}

pub async fn update_remark(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UpdateRemarkReq>,
) -> AppResult<Json<AccountRecord>> {
    let clean_remark: String = req
        .remark
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    let trimmed = clean_remark.as_str();
    if trimmed.chars().count() > 100 {
        return Err(AppError::bad_request("备注最多 100 字。"));
    }
    let acc = state
        .storage
        .get_account(&id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let acc = state
        .storage
        .update_account_remark(&id, trimmed, &now_str())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    state.tasks.emit_account(&acc);
    let preview: String = trimmed.chars().take(40).collect();
    state.tasks.append_audit_log(
        &acc.phone,
        "修改账号备注",
        "成功",
        if preview.is_empty() {
            "已清空备注"
        } else {
            &preview
        },
        &principal.username,
    );
    Ok(Json(redact_account_for_role(acc, &principal.role)))
}

pub async fn update_connection(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(mut conn): Json<AccountConnection>,
) -> AppResult<Json<AccountRecord>> {
    let acc = state
        .storage
        .get_account(&id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if conn.mode == ConnectionMode::Proxy {
        conn.addr = conn.addr.trim().to_string();
        conn.username = conn.username.trim().to_string();
        // 非管理员响应会脱敏密码并置位 password_required；若端点与用户名均未变化且前端留空提交，保留原已保存密码避免误清空
        let same_proxy_endpoint = acc.connection.mode == ConnectionMode::Proxy
            && acc.connection.proxy_type == conn.proxy_type
            && acc.connection.addr.eq_ignore_ascii_case(&conn.addr)
            && acc.connection.port == conn.port
            && acc.connection.username == conn.username;
        if conn.password.is_empty() && conn.password_required && same_proxy_endpoint {
            conn.password = acc.connection.password.clone();
        }
        conn.password_required = false;
        validate_proxy(&crate::models::ProxyConfig {
            proxy_type: conn.proxy_type,
            addr: conn.addr.clone(),
            port: conn.port,
            username: conn.username.clone(),
            password: conn.password.clone(),
        })?;
    } else {
        // 切换为直连或全局默认时强制清除前端脱敏占位标记，防止将 password_required=true 持久化落库
        conn.password_required = false;
    }
    let acc = state
        .storage
        .update_account_connection(&id, &conn, &now_str())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    let _ = state.history_pool.evict(&acc.id).await;
    state.tasks.emit_account(&acc);
    state.tasks.append_audit_log(
        &acc.phone,
        "修改账号连接",
        "成功",
        &format!("连接配置更新为：{}", acc.connection.label()),
        &principal.username,
    );
    Ok(Json(redact_account_for_role(acc, &principal.role)))
}


/// 批量设置代理（单代理统一配置或代理池顺序/循环分配）请求体。
#[derive(Debug, Deserialize)]
pub struct BatchConnectionReq {
    pub account_ids: Vec<String>,
    /// "single" | "pool"
    pub mode: String,
    pub connection: Option<AccountConnection>,
    pub proxy_lines: Option<String>,
    #[serde(default)]
    pub default_proxy_type: ProxyType,
    #[serde(default)]
    pub cycle: bool,
}

pub async fn batch_update_connection(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchConnectionReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次批量修改连接最多支持 5000 个账号"));
    }
    let mut seen_ids = std::collections::HashSet::new();
    let account_ids: Vec<String> = req
        .account_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_ids.insert(s.clone()))
        .collect();
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选需要修改连接的账号"));
    }
    let mode = req.mode.trim().to_string();
    let updated_accounts: Vec<AccountRecord> = match mode.as_str() {
        "single" => {
            let mut conn = req
                .connection
                .ok_or_else(|| AppError::bad_request("缺少连接配置"))?;
            conn.password_required = false;
            if conn.mode == ConnectionMode::Proxy {
                conn.addr = conn.addr.trim().to_string();
                conn.username = conn.username.trim().to_string();
                validate_proxy(&crate::models::ProxyConfig {
                    proxy_type: conn.proxy_type,
                    addr: conn.addr.clone(),
                    port: conn.port,
                    username: conn.username.clone(),
                    password: conn.password.clone(),
                })?;
            }
            let storage = state.storage.clone();
            let principal_b = principal.clone();
            let ids_clone = account_ids.clone();
            tokio::task::spawn_blocking(move || -> AppResult<Vec<AccountRecord>> {
                principal_b.ensure_account_ids_access(&storage, &ids_clone)?;
                let now = now_str();
                let mut updated = Vec::new();
                for id in &ids_clone {
                    if let Some(acc) = storage.update_account_connection(id, &conn, &now)? {
                        updated.push(acc);
                    }
                }
                Ok(updated)
            })
            .await
            .map_err(|e| AppError::internal(format!("批量修改代理线程异常: {e}")))??
        }
        "pool" => {
            let raw = req.proxy_lines.unwrap_or_default();
            if raw.len() > 2 * 1024 * 1024 {
                return Err(AppError::bad_request("单次提交代理池文本不能超过 2 MB"));
            }
            let default_proxy_type = req.default_proxy_type;
            let cycle = req.cycle;
            let storage = state.storage.clone();
            let principal_b = principal.clone();
            let ids_clone = account_ids.clone();
            tokio::task::spawn_blocking(move || -> AppResult<Vec<AccountRecord>> {
                principal_b.ensure_account_ids_access(&storage, &ids_clone)?;
                let proxies = parse_proxy_lines(&raw, default_proxy_type)?;
                if !cycle && proxies.len() < ids_clone.len() {
                    return Err(AppError::bad_request(format!(
                        "代理数量（{} 条）少于所选账号数量（{} 个）；请补充代理或开启「代理不足时循环复用」",
                        proxies.len(),
                        ids_clone.len()
                    )));
                }
                let now = now_str();
                let mut updated = Vec::new();
                for (idx, id) in ids_clone.iter().enumerate() {
                    let p = &proxies[idx % proxies.len()];
                    let conn = AccountConnection {
                        mode: ConnectionMode::Proxy,
                        proxy_type: p.proxy_type,
                        addr: p.addr.clone(),
                        port: p.port,
                        username: p.username.clone(),
                        password: p.password.clone(),
                        password_required: false,
                    };
                    if let Some(acc) = storage.update_account_connection(id, &conn, &now)? {
                        updated.push(acc);
                    }
                }
                Ok(updated)
            })
            .await
            .map_err(|e| AppError::internal(format!("批量分配代理池线程异常: {e}")))??
        }
        _ => return Err(AppError::bad_request("不支持的批量分配模式")),
    };

    // 立即安全逐出历史聊天连接池中的空闲旧连接并广播 SSE（运行中后台任务持有的活跃连接保持受保护，防止并发双连）
    for acc in &updated_accounts {
        let _ = state.history_pool.evict(&acc.id).await;
        state.tasks.emit_account(acc);
    }

    if !updated_accounts.is_empty() {
        state.tasks.append_audit_log(
            "-",
            "批量修改代理",
            "成功",
            &format!(
                "更新 {} 个账号连接配置（模式：{}）并已重置对应连接池",
                updated_accounts.len(),
                if mode == "pool" { "代理池分配" } else { "统一设置" }
            ),
            &principal.username,
        );
    }

    let safe_accounts: Vec<AccountRecord> = updated_accounts
        .into_iter()
        .map(|a| redact_account_for_role(a, &principal.role))
        .collect();
    Ok(Json(json!({
        "updated": safe_accounts.len(),
        "accounts": safe_accounts
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchRemarkReq {
    pub account_ids: Vec<String>,
    pub remark: String,
}

pub async fn batch_update_remark(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchRemarkReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次批量修改备注最多支持 5000 个账号"));
    }
    let mut seen_ids = std::collections::HashSet::new();
    let account_ids: Vec<String> = req
        .account_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_ids.insert(s.clone()))
        .collect();
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选需要修改备注的账号"));
    }
    let trimmed: String = req
        .remark
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if trimmed.chars().count() > 100 {
        return Err(AppError::bad_request("备注最多 100 字。"));
    }
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let remark_for_blocking = trimmed.clone();
    let updated_accounts = tokio::task::spawn_blocking(move || -> AppResult<Vec<AccountRecord>> {
        principal_for_blocking.ensure_account_ids_access(&storage, &account_ids)?;
        let now = now_str();
        let mut updated_accounts = Vec::with_capacity(account_ids.len());
        for id in &account_ids {
            if let Some(acc) = storage.update_account_remark(id, &remark_for_blocking, &now)? {
                updated_accounts.push(acc);
            }
        }
        Ok(updated_accounts)
    })
    .await
    .map_err(|e| AppError::internal(format!("批量修改备注线程异常: {e}")))??;

    let updated = updated_accounts.len();
    for acc in &updated_accounts {
        state.tasks.emit_account(acc);
    }
    if updated > 0 {
        let preview: String = trimmed.chars().take(40).collect();
        state.tasks.append_audit_log(
            "-",
            "批量修改备注",
            "成功",
            &format!(
                "更新 {updated} 个账号备注{}",
                if preview.is_empty() {
                    "（已清空）".to_string()
                } else {
                    format!(" -> {preview}")
                }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({ "updated": updated })))
}

/// 规范化账号标签数组：去空格、去前导 `#`、去控制字符、去重、单标签最多 24 字符、单号最多 12 个标签。
pub fn normalize_tags(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for t in raw {
        let cleaned: String = t
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(24)
            .collect::<String>()
            .trim()
            .to_string();
        if cleaned.is_empty() {
            continue;
        }
        if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&cleaned)) {
            out.push(cleaned);
            if out.len() >= 12 {
                break;
            }
        }
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct UpdateTagsReq {
    pub tags: Vec<String>,
}

/// 校验标签隔离主体修改账号标签后，账号仍至少保留一个授权标签，防止误删导致账号脱离当前分组视野。
pub fn ensure_scoped_tags_retained(
    principal: &AuthPrincipal,
    next_tags: &[String],
) -> AppResult<()> {
    if !principal.is_account_scoped() {
        return Ok(());
    }
    let has_allowed = next_tags.iter().any(|t| principal.allows_tag(t));
    if !has_allowed {
        return Err(AppError::forbidden(format!(
            "账号标签隔离模式下，修改后至少须保留一个授权标签（{}），防止账号脱离当前分组视野",
            principal.allowed_tags.join(" / ")
        )));
    }
    Ok(())
}

/// 校验标签隔离主体对账号标签的增删不包含其他租户的隔离边界标签：
/// - 保留分组内自由添加/移除辅助运营标签（如「主力」「批次A」）的灵活性；
/// - 禁止向账号注入归属其他隔离用户的 `allowed_tags`（防止跨组渗透他组热备池或定时任务）；
/// - 禁止从共享账号中剥离归属其他隔离用户的 `allowed_tags`（防止跨组越权踢出）。
pub(crate) fn ensure_no_cross_tenant_tag_tampering(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    old_tags: &[String],
    next_tags: &[String],
) -> AppResult<()> {
    if !principal.is_account_scoped() {
        return Ok(());
    }
    let norm_tag = |raw: &str| {
        raw.trim()
            .trim_start_matches('#')
            .trim()
            .to_ascii_lowercase()
    };
    let mut foreign_scope_tags: std::collections::HashSet<String> = std::collections::HashSet::new();
    for u in storage.list_panel_users()? {
        if u.role == "admin" {
            continue;
        }
        for t in u.allowed_tags {
            let n = norm_tag(&t);
            if !n.is_empty() && !principal.allows_tag(&n) {
                foreign_scope_tags.insert(n);
            }
        }
    }
    for k in storage.list_api_keys()? {
        if k.role == "admin" {
            continue;
        }
        for t in k.allowed_tags {
            let n = norm_tag(&t);
            if !n.is_empty() && !principal.allows_tag(&n) {
                foreign_scope_tags.insert(n);
            }
        }
    }
    if foreign_scope_tags.is_empty() {
        return Ok(());
    }
    let old_set: std::collections::HashSet<String> = old_tags
        .iter()
        .map(|s| norm_tag(s))
        .filter(|s| !s.is_empty())
        .collect();
    let next_set: std::collections::HashSet<String> = next_tags
        .iter()
        .map(|s| norm_tag(s))
        .filter(|s| !s.is_empty())
        .collect();
    for added in next_set.difference(&old_set) {
        if foreign_scope_tags.contains(added) {
            return Err(AppError::forbidden(
                "账号标签隔离模式下禁止添加归属其他隔离分组的受保护标签",
            ));
        }
    }
    for removed in old_set.difference(&next_set) {
        if foreign_scope_tags.contains(removed) {
            return Err(AppError::forbidden(
                "账号标签隔离模式下禁止移除归属其他隔离分组的共享受保护标签",
            ));
        }
    }
    Ok(())
}

/// 校验标签隔离主体是否允许删除指定带标签资源（账号或托管 Bot）：
/// 若该资源同时带有归属其他隔离租户的受保护标签，禁止单个隔离租户直接永久删除共享资产，防止跨租户破坏他人业务。
pub(crate) fn ensure_can_delete_shared_tagged_resource(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    existing_tags: &[String],
    resource_label: &str,
) -> AppResult<()> {
    if !principal.is_account_scoped() || existing_tags.is_empty() {
        return Ok(());
    }
    if ensure_no_cross_tenant_tag_tampering(storage, principal, existing_tags, &[]).is_err() {
        return Err(AppError::forbidden(format!(
            "{resource_label} 同时归属其他隔离分组，禁止跨租户直接永久删除（请联系超级管理员处理）"
        )));
    }
    Ok(())
}

/// 更新单个账号的分组标签。
pub async fn update_tags(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UpdateTagsReq>,
) -> AppResult<Json<AccountRecord>> {
    if req.tags.len() > 100 {
        return Err(AppError::bad_request("单次提交标签数量不能超过 100 个"));
    }
    let acc = state
        .storage
        .get_account(&id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let next_tags = normalize_tags(&req.tags);
    if !req.tags.is_empty() && next_tags.is_empty() {
        return Err(AppError::bad_request(
            "标签不能全部为空白、纯 # 或控制字符；如需清空全部标签请传空数组 []",
        ));
    }
    ensure_scoped_tags_retained(&principal, &next_tags)?;
    ensure_no_cross_tenant_tag_tampering(&state.storage, &principal, &acc.tags, &next_tags)?;
    let acc = state
        .storage
        .update_account_tags(&id, &next_tags, &now_str())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    state.tasks.emit_account(&acc);
    state.tasks.append_audit_log(
        &acc.phone,
        "更新账号标签",
        "成功",
        &format!(
            "标签更新为：[{}]",
            if acc.tags.is_empty() {
                "无".to_string()
            } else {
                acc.tags.join(", ")
            }
        ),
        &principal.username,
    );
    Ok(Json(redact_account_for_role(acc, &principal.role)))
}

#[derive(Debug, Deserialize)]
pub struct BatchTagsReq {
    pub account_ids: Vec<String>,
    /// `"set"` 覆盖 | `"add"` 追加 | `"remove"` 移除 | `"replace"` 标签流转（先移除 `remove_tags` 再追加 `tags`）
    #[serde(default = "default_tag_mode")]
    pub mode: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 仅在 `mode == "replace"`（标签流转）时生效：需要批量移除的旧标签列表
    #[serde(default)]
    pub remove_tags: Vec<String>,
}

fn default_tag_mode() -> String {
    "add".to_string()
}

/// 纯函数执行单账号标签集合变更（支持 `set` / `add` / `remove` / `replace` 流转，规范化 `#` 前缀并忽略大小写去重）。
pub fn apply_account_tag_mutation(
    existing: Vec<String>,
    mode: &str,
    tags: &[String],
    remove_tags: &[String],
) -> Vec<String> {
    let incoming = normalize_tags(tags);
    let removals = normalize_tags(remove_tags);
    let norm_existing = normalize_tags(&existing);
    match mode {
        "set" => incoming,
        "remove" => norm_existing
            .into_iter()
            .filter(|t| !incoming.iter().any(|r| r.eq_ignore_ascii_case(t)))
            .collect(),
        "replace" => {
            let mut kept: Vec<String> = norm_existing
                .into_iter()
                .filter(|t| !removals.iter().any(|r| r.eq_ignore_ascii_case(t)))
                .collect();
            kept.extend(incoming);
            normalize_tags(&kept)
        }
        _ => {
            let mut merged = norm_existing;
            merged.extend(incoming);
            normalize_tags(&merged)
        }
    }
}

/// 批量为多个账号设置、追加、移除或流转分组标签（如「新号→主力」一步迁移）。
pub async fn batch_update_tags(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchTagsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次批量更新标签最多支持 5000 个账号"));
    }
    if req.tags.len() > 100 || req.remove_tags.len() > 100 {
        return Err(AppError::bad_request("单次提交标签数量不能超过 100 个"));
    }
    let mut seen_ids = std::collections::HashSet::new();
    let account_ids: Vec<String> = req
        .account_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_ids.insert(s.clone()))
        .collect();
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个账号"));
    }
    let mode = match req.mode.trim().to_ascii_lowercase().as_str() {
        "" | "add" => "add".to_string(),
        "set" => "set".to_string(),
        "remove" => "remove".to_string(),
        "replace" => "replace".to_string(),
        _ => {
            return Err(AppError::bad_request(
                "不支持的批量标签模式，请使用 add / set / remove / replace",
            ));
        }
    };
    let clean_tags = normalize_tags(&req.tags);
    let clean_remove_tags = normalize_tags(&req.remove_tags);
    if mode == "set" && !req.tags.is_empty() && clean_tags.is_empty() {
        return Err(AppError::bad_request(
            "覆盖标签不能全部为空白、纯 # 或控制字符；如需清空全部标签请传空数组 []",
        ));
    }
    if (mode == "add" || mode == "remove") && clean_tags.is_empty() {
        return Err(AppError::bad_request(
            "请至少填写一个要追加或移除的账号标签（若要清空全部标签，请使用覆盖模式 set）",
        ));
    }
    if mode == "replace" {
        if (!req.tags.is_empty() && clean_tags.is_empty())
            || (!req.remove_tags.is_empty() && clean_remove_tags.is_empty())
        {
            return Err(AppError::bad_request(
                "标签流转参数不能全部为空白、纯 # 或控制字符",
            ));
        }
        if clean_tags.is_empty() && clean_remove_tags.is_empty() {
            return Err(AppError::bad_request(
                "标签流转请至少填写要移除的旧标签或要追加的新标签",
            ));
        }
    }
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let mode_for_blocking = mode.clone();
    let tags_for_blocking = clean_tags.clone();
    let remove_for_blocking = clean_remove_tags.clone();
    // 先预计算全部账号的新标签并做标签隔离保留校验，保证批量修改原子通过或原子拒绝（卸载至阻塞线程池防锁表阻塞 Tokio）
    let updated_accounts = tokio::task::spawn_blocking(move || -> AppResult<Vec<AccountRecord>> {
        principal_for_blocking.ensure_account_ids_access(&storage, &account_ids)?;
        let mut planned: Vec<(AccountRecord, Vec<String>)> = Vec::with_capacity(account_ids.len());
        for id in &account_ids {
            if let Some(acc) = storage.get_account(id)? {
                let next_tags = apply_account_tag_mutation(
                    acc.tags.clone(),
                    &mode_for_blocking,
                    &tags_for_blocking,
                    &remove_for_blocking,
                );
                ensure_scoped_tags_retained(&principal_for_blocking, &next_tags)?;
                ensure_no_cross_tenant_tag_tampering(
                    &storage,
                    &principal_for_blocking,
                    &acc.tags,
                    &next_tags,
                )?;
                planned.push((acc, next_tags));
            }
        }
        let now = now_str();
        let mut out = Vec::with_capacity(planned.len());
        for (acc, next_tags) in planned {
            if let Some(fresh) = storage.update_account_tags(&acc.id, &next_tags, &now)? {
                out.push(fresh);
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| AppError::internal(format!("批量更新账号标签线程异常: {e}")))??;

    let updated = updated_accounts.len();
    for acc in &updated_accounts {
        state.tasks.emit_account(acc);
    }
    if updated > 0 {
        let mode_cn = match mode.as_str() {
            "set" => "覆盖",
            "remove" => "移除",
            "replace" => "流转",
            _ => "追加",
        };
        let add_str = clean_tags.join(", ");
        let rm_str = clean_remove_tags.join(", ");
        let detail = if mode == "replace" {
            format!(
                "批量{mode_cn} {updated} 个账号标签（移除 [{}] -> 追加 [{}]）",
                if rm_str.is_empty() { "-" } else { &rm_str },
                if add_str.is_empty() { "-" } else { &add_str }
            )
        } else {
            format!(
                "批量{mode_cn} {updated} 个账号标签 [{}]",
                if add_str.is_empty() { "-" } else { &add_str }
            )
        };
        state.tasks.append_audit_log(
            "-",
            "批量更新账号标签",
            "成功",
            &detail,
            &principal.username,
        );
    }
    Ok(Json(json!({ "updated": updated })))
}

fn default_true_tag_sync() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct ManageAccountTagReq {
    /// `"rename"`（全库改名 / 合并到已有标签）| `"delete"`（从授权范围内全部账号移除该标签）
    pub action: String,
    pub from_tag: String,
    #[serde(default)]
    pub to_tag: String,
    /// 仅在 `action == "rename"` 时生效：同步更新定时计划与子账号/API Key 权限中的旧标签引用（默认 true）
    #[serde(default = "default_true_tag_sync")]
    pub sync_references: bool,
}

pub(crate) fn normalize_single_tag(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(24)
        .collect::<String>()
        .trim()
        .to_string()
}

/// 纯函数：将标签数组中的 `from_norm`（已剥离 `#`）替换为 `Some(to_tag)`（改名/合并）或 `None`（移除），
/// 保持顺序并忽略大小写去重；仅当结果与原数组存在实质变化（含纯大小写改名）时返回 `Some(next)`。
pub(crate) fn rewrite_tag_list(
    tags: &[String],
    from_norm: &str,
    to_tag: Option<&str>,
    max_len: usize,
) -> Option<Vec<String>> {
    if from_norm.is_empty() {
        return None;
    }
    let mut matched = false;
    let mut rebuilt: Vec<String> = Vec::with_capacity(tags.len());
    for raw in tags {
        let cleaned = normalize_single_tag(raw);
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.eq_ignore_ascii_case(from_norm) {
            matched = true;
            if let Some(target) = to_tag {
                if !rebuilt.iter().any(|x| x.eq_ignore_ascii_case(target)) && rebuilt.len() < max_len
                {
                    rebuilt.push(target.to_string());
                }
            }
        } else if !rebuilt.iter().any(|x| x.eq_ignore_ascii_case(&cleaned))
            && rebuilt.len() < max_len
        {
            rebuilt.push(cleaned);
        }
    }
    if !matched {
        return None;
    }
    if rebuilt == tags {
        return None;
    }
    Some(rebuilt)
}

/// 判断定时任务 `payload` 是否引用了指定标签（覆盖 `account_tags` / `bot_tags` / `standby_tag` / `graduate_remove_tag` / `graduate_add_tag`）。
pub(crate) fn schedule_payload_references_tag(
    payload: &serde_json::Value,
    from_norm: &str,
) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    for arr_key in ["account_tags", "bot_tags"] {
        if let Some(arr) = obj.get(arr_key).and_then(|v| v.as_array()) {
            if arr.iter().any(|v| {
                v.as_str()
                    .map(|s| normalize_single_tag(s).eq_ignore_ascii_case(from_norm))
                    .unwrap_or(false)
            }) {
                return true;
            }
        }
    }
    for key in ["standby_tag", "graduate_remove_tag", "graduate_add_tag"] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            if normalize_single_tag(s).eq_ignore_ascii_case(from_norm) {
                return true;
            }
        }
    }
    false
}

/// 纯函数：将定时任务 `payload` 中引用 `from_norm` 的字段同步改写为 `to_tag`（仅当至少一处实际变更时返回 `Some(new_payload)`）。
pub(crate) fn rewrite_schedule_payload_tag(
    payload: &serde_json::Value,
    from_norm: &str,
    to_tag: &str,
) -> Option<serde_json::Value> {
    let Some(orig_obj) = payload.as_object() else {
        return None;
    };
    let mut obj = orig_obj.clone();
    let mut changed = false;

    for arr_key in ["account_tags", "bot_tags"] {
        if let Some(arr) = obj.get(arr_key).and_then(|v| v.as_array()) {
            let cur: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            if let Some(next_tags) = rewrite_tag_list(&cur, from_norm, Some(to_tag), 32) {
                obj.insert(
                    arr_key.to_string(),
                    serde_json::Value::Array(
                        next_tags
                            .into_iter()
                            .map(serde_json::Value::String)
                            .collect(),
                    ),
                );
                changed = true;
            }
        }
    }

    for key in ["standby_tag", "graduate_remove_tag", "graduate_add_tag"] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            let norm = normalize_single_tag(s);
            if norm.eq_ignore_ascii_case(from_norm) && s.trim() != to_tag {
                obj.insert(
                    key.to_string(),
                    serde_json::Value::String(to_tag.to_string()),
                );
                changed = true;
            }
        }
    }

    if changed {
        Some(serde_json::Value::Object(obj))
    } else {
        None
    }
}

/// 全库账号标签治理：一键跨页改名/合并或全库移除指定分组标签。
///
/// - 改名/合并（`action = "rename"`）：同步重写全部授权账号上的旧标签（遇重自动合并去重），并可选同步更新定时计划、子账号与 API Key 白名单引用；
/// - 全库移除（`action = "delete"`）：原子校验标签隔离主体保留权后移除账号标签，绝不自动清空定时计划/子账号白名单（防止空数组意外放大为全局通配），而是回传仍引用该标签的计划/子账号数供管理员知情核对。
/// 纯函数辅助：同步改写（或统计残余引用）账号角色热备标签（`standby_tag` / `invite_standby_tag`）及新号自动孵化设置标签。
pub(crate) fn sync_or_count_account_tag_in_roles_and_settings(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    allowed_ids: &std::collections::HashSet<String>,
    from_tag: &str,
    to_tag: Option<&str>,
    sync_roles: bool,
    sync_settings: bool,
    now: &str,
) -> AppResult<(usize, usize, usize, usize)> {
    let mut updated_roles = 0usize;
    let mut remaining_role_refs = 0usize;
    for mut role in storage.list_account_roles()? {
        if principal.is_account_scoped()
            && !crate::api::roles::role_visible_to_principal(&role, principal, allowed_ids)
        {
            continue;
        }
        let s1 = normalize_single_tag(&role.standby_tag);
        let s2 = normalize_single_tag(&role.invite_standby_tag);
        let m1 = !s1.is_empty() && s1.eq_ignore_ascii_case(from_tag);
        let m2 = !s2.is_empty() && s2.eq_ignore_ascii_case(from_tag);
        if !m1 && !m2 {
            continue;
        }
        if let Some(to) = to_tag.filter(|_| sync_roles) {
            let mut changed = false;
            if m1 && role.standby_tag.trim() != to {
                role.standby_tag = to.to_string();
                changed = true;
            }
            if m2 && role.invite_standby_tag.trim() != to {
                role.invite_standby_tag = to.to_string();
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

    let mut updated_settings_nurture = 0usize;
    let mut remaining_settings_refs = 0usize;
    if principal.role == "admin" {
        let mut settings = storage.get_settings()?;
        let n1 = normalize_single_tag(&settings.auto_nurture_tag);
        let n2 = normalize_single_tag(&settings.auto_nurture_graduate_tag);
        let m1 = !n1.is_empty() && n1.eq_ignore_ascii_case(from_tag);
        let m2 = !n2.is_empty() && n2.eq_ignore_ascii_case(from_tag);
        if m1 || m2 {
            if let Some(to) = to_tag.filter(|_| sync_settings) {
                let mut changed = false;
                if m1 && settings.auto_nurture_tag.trim() != to {
                    settings.auto_nurture_tag = to.to_string();
                    changed = true;
                }
                if m2 && settings.auto_nurture_graduate_tag.trim() != to {
                    settings.auto_nurture_graduate_tag = to.to_string();
                    changed = true;
                }
                if changed {
                    storage.save_settings(&settings)?;
                    updated_settings_nurture = 1;
                }
            } else {
                remaining_settings_refs = usize::from(m1) + usize::from(m2);
            }
        }
    }
    Ok((
        updated_roles,
        remaining_role_refs,
        updated_settings_nurture,
        remaining_settings_refs,
    ))
}

pub async fn manage_account_tag(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ManageAccountTagReq>,
) -> AppResult<Json<serde_json::Value>> {
    let action = match req.action.trim().to_ascii_lowercase().as_str() {
        "rename" | "merge" => "rename".to_string(),
        "delete" | "remove" => "delete".to_string(),
        _ => {
            return Err(AppError::bad_request(
                "不支持的标签治理操作，请使用 rename 或 delete",
            ));
        }
    };
    let from_clean = normalize_single_tag(&req.from_tag);
    if from_clean.is_empty() {
        return Err(AppError::bad_request("请指定要操作的原标签名称"));
    }
    let to_clean = if action == "rename" {
        let t = normalize_single_tag(&req.to_tag);
        if t.is_empty() {
            return Err(AppError::bad_request("请输入改名或合并后的目标标签名称"));
        }
        if t == from_clean {
            return Err(AppError::bad_request("目标标签与原标签完全相同，无需修改"));
        }
        t
    } else {
        String::new()
    };

    let sync_refs = action == "rename" && req.sync_references;
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let action_b = action.clone();
    let from_b = from_clean.clone();
    let to_b = to_clean.clone();

    struct TagManageOutcome {
        persisted_accounts: Vec<AccountRecord>,
        updated_bots: usize,
        updated_rules: usize,
        updated_schedules: usize,
        updated_relay_presets: usize,
        updated_roles: usize,
        updated_settings_nurture: usize,
        updated_users: usize,
        updated_api_keys: usize,
        remaining_bot_refs: usize,
        remaining_rule_refs: usize,
        remaining_schedule_refs: usize,
        remaining_relay_preset_refs: usize,
        remaining_role_refs: usize,
        remaining_settings_refs: usize,
        remaining_user_refs: usize,
        remaining_api_key_refs: usize,
    }

    let outcome = tokio::task::spawn_blocking(
        move || -> AppResult<TagManageOutcome> {
            let all_accounts = storage.list_accounts()?;
            let visible_accounts: Vec<AccountRecord> = all_accounts
                .into_iter()
                .filter(|a| principal_for_blocking.allows_account(a))
                .collect();
            let allowed_ids: std::collections::HashSet<String> =
                visible_accounts.iter().map(|a| a.id.clone()).collect();

            let to_opt = if action_b == "rename" {
                Some(to_b.as_str())
            } else {
                None
            };
            // 第一阶段：原子预校验所有受影响账号均满足标签隔离保留与防跨租户篡改规则
            let mut planned_accounts: Vec<(AccountRecord, Vec<String>)> = Vec::new();
            for acc in visible_accounts {
                if let Some(next_tags) = rewrite_tag_list(&acc.tags, &from_b, to_opt, 12) {
                    ensure_scoped_tags_retained(&principal_for_blocking, &next_tags)?;
                    ensure_no_cross_tenant_tag_tampering(
                        &storage,
                        &principal_for_blocking,
                        &acc.tags,
                        &next_tags,
                    )?;
                    planned_accounts.push((acc, next_tags));
                }
            }

            let now = now_str();
            let mut persisted_accounts = Vec::with_capacity(planned_accounts.len());
            for (acc, next_tags) in planned_accounts {
                if let Some(fresh) = storage.update_account_tags(&acc.id, &next_tags, &now)? {
                    persisted_accounts.push(fresh);
                }
            }

            let mut updated_bots = 0usize;
            let mut updated_rules = 0usize;
            let mut updated_schedules = 0usize;
            let mut updated_relay_presets = 0usize;
            let mut updated_users = 0usize;
            let mut updated_api_keys = 0usize;
            let mut remaining_bot_refs = 0usize;
            let mut remaining_rule_refs = 0usize;
            let mut remaining_schedule_refs = 0usize;
            let mut remaining_relay_preset_refs = 0usize;
            let mut remaining_user_refs = 0usize;
            let mut remaining_api_key_refs = 0usize;

            let can_sync_schedule_target = sync_refs && principal_for_blocking.allows_tag(&to_b);
            let rule_allowed_for_principal = |rule_tags: &[String]| -> bool {
                if !principal_for_blocking.is_account_scoped() {
                    return true;
                }
                !rule_tags.is_empty()
                    && rule_tags
                        .iter()
                        .all(|t| principal_for_blocking.allows_tag(&normalize_single_tag(t)))
            };

            if can_sync_schedule_target {
                for bot in storage.list_managed_bots()? {
                    if !crate::api::bots::principal_allows_bot(&principal_for_blocking, &bot) {
                        continue;
                    }
                    if let Some(next_tags) = rewrite_tag_list(&bot.tags, &from_b, Some(&to_b), 12) {
                        if ensure_scoped_tags_retained(&principal_for_blocking, &next_tags).is_ok()
                            && ensure_no_cross_tenant_tag_tampering(
                                &storage,
                                &principal_for_blocking,
                                &bot.tags,
                                &next_tags,
                            )
                            .is_ok()
                        {
                            // 原子就地更新 Bot 标签，避免整行快照写回覆盖并发运行中的 last_update_id 与收发统计
                            let mut changed_bot = false;
                            let updated = storage.update_managed_bot_in_place(&bot.id, |live| {
                                if let Some(fresh_next) =
                                    rewrite_tag_list(&live.tags, &from_b, Some(&to_b), 12)
                                {
                                    live.tags = fresh_next;
                                    live.updated_at = now.clone();
                                    changed_bot = true;
                                }
                            })?;
                            if updated.is_some() && changed_bot {
                                updated_bots += 1;
                            }
                        }
                    }
                }
                for mut job in storage.list_scheduled_jobs()? {
                    if principal_for_blocking.is_account_scoped()
                        && !crate::api::system::templates_schedules::schedule_allowed_for_principal_with_storage(
                            &storage,
                            &job.job_type,
                            &job.payload,
                            &principal_for_blocking,
                            &allowed_ids,
                        )
                    {
                        continue;
                    }
                    if let Some(next_payload) =
                        rewrite_schedule_payload_tag(&job.payload, &from_b, &to_b)
                    {
                        job.payload = next_payload;
                        job.updated_at = now.clone();
                        storage.upsert_scheduled_job(&job)?;
                        updated_schedules += 1;
                    }
                }
                for mut preset in storage.list_relay_presets()? {
                    if principal_for_blocking.is_account_scoped()
                        && !crate::api::growth::relay_preset_allowed_with_storage(
                            &preset,
                            &principal_for_blocking,
                            &allowed_ids,
                            &storage,
                        )
                    {
                        continue;
                    }
                    let cur_standby = normalize_single_tag(&preset.standby_tag);
                    if !cur_standby.is_empty()
                        && cur_standby.eq_ignore_ascii_case(&from_b)
                        && preset.standby_tag.trim() != to_b
                    {
                        preset.standby_tag = to_b.clone();
                        preset.updated_at = now.clone();
                        storage.upsert_relay_preset(&preset)?;
                        updated_relay_presets += 1;
                    }
                }
                for mut rule in storage.list_auto_reply_rules()? {
                    if !rule_allowed_for_principal(&rule.account_tags) {
                        continue;
                    }
                    if let Some(next_tags) = rewrite_tag_list(&rule.account_tags, &from_b, Some(&to_b), 20) {
                        rule.account_tags = next_tags;
                        rule.updated_at = now.clone();
                        storage.upsert_auto_reply_rule(&rule)?;
                        updated_rules += 1;
                    }
                }
            } else {
                // 未同步改写（或受限标签不允许同步至目标标签）时精确统计仍在引用旧标签的 Bot、规则、定时计划与搬运预设
                for bot in storage.list_managed_bots()? {
                    if !crate::api::bots::principal_allows_bot(&principal_for_blocking, &bot) {
                        continue;
                    }
                    if bot
                        .tags
                        .iter()
                        .any(|t| normalize_single_tag(t).eq_ignore_ascii_case(&from_b))
                    {
                        remaining_bot_refs += 1;
                    }
                }
                for rule in storage.list_auto_reply_rules()? {
                    if !rule_allowed_for_principal(&rule.account_tags) {
                        continue;
                    }
                    if rule
                        .account_tags
                        .iter()
                        .any(|t| normalize_single_tag(t).eq_ignore_ascii_case(&from_b))
                    {
                        remaining_rule_refs += 1;
                    }
                }
                for job in storage.list_scheduled_jobs()? {
                    if principal_for_blocking.is_account_scoped()
                        && !crate::api::system::templates_schedules::schedule_allowed_for_principal_with_storage(
                            &storage,
                            &job.job_type,
                            &job.payload,
                            &principal_for_blocking,
                            &allowed_ids,
                        )
                    {
                        continue;
                    }
                    if schedule_payload_references_tag(&job.payload, &from_b) {
                        remaining_schedule_refs += 1;
                    }
                }
                for preset in storage.list_relay_presets()? {
                    if principal_for_blocking.is_account_scoped()
                        && !crate::api::growth::relay_preset_allowed_with_storage(
                            &preset,
                            &principal_for_blocking,
                            &allowed_ids,
                            &storage,
                        )
                    {
                        continue;
                    }
                    let cur_standby = normalize_single_tag(&preset.standby_tag);
                    if !cur_standby.is_empty() && cur_standby.eq_ignore_ascii_case(&from_b) {
                        remaining_relay_preset_refs += 1;
                    }
                }
            }

            if principal_for_blocking.role == "admin" {
                if sync_refs {
                    for u in storage.list_panel_users()? {
                        if let Some(next_allowed) =
                            rewrite_tag_list(&u.allowed_tags, &from_b, Some(&to_b), 32)
                        {
                            let patch = crate::storage::PanelUserPatch {
                                allowed_tags: Some(next_allowed),
                                updated_at: now.clone(),
                                ..Default::default()
                            };
                            if storage.update_panel_user_atomic(&u.id, &patch)?.is_some() {
                                updated_users += 1;
                            }
                        }
                    }
                    for k in storage.list_api_keys()? {
                        if let Some(next_allowed) =
                            rewrite_tag_list(&k.allowed_tags, &from_b, Some(&to_b), 32)
                        {
                            if storage
                                .update_api_key_atomic(&k.id, None, None, Some(&next_allowed), None)?
                                .is_some()
                            {
                                updated_api_keys += 1;
                            }
                        }
                    }
                } else {
                    for u in storage.list_panel_users()? {
                        if u.allowed_tags
                            .iter()
                            .any(|t| normalize_single_tag(t).eq_ignore_ascii_case(&from_b))
                        {
                            remaining_user_refs += 1;
                        }
                    }
                    for k in storage.list_api_keys()? {
                        if k.allowed_tags
                            .iter()
                            .any(|t| normalize_single_tag(t).eq_ignore_ascii_case(&from_b))
                        {
                            remaining_api_key_refs += 1;
                        }
                    }
                }
            }

            let (
                updated_roles,
                remaining_role_refs,
                updated_settings_nurture,
                remaining_settings_refs,
            ) = sync_or_count_account_tag_in_roles_and_settings(
                &storage,
                &principal_for_blocking,
                &allowed_ids,
                &from_b,
                if action_b == "rename" {
                    Some(to_b.as_str())
                } else {
                    None
                },
                can_sync_schedule_target,
                sync_refs,
                &now,
            )?;

            Ok(TagManageOutcome {
                persisted_accounts,
                updated_bots,
                updated_rules,
                updated_schedules,
                updated_relay_presets,
                updated_roles,
                updated_settings_nurture,
                updated_users,
                updated_api_keys,
                remaining_bot_refs,
                remaining_rule_refs,
                remaining_schedule_refs,
                remaining_relay_preset_refs,
                remaining_role_refs,
                remaining_settings_refs,
                remaining_user_refs,
                remaining_api_key_refs,
            })
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("全局标签治理线程异常: {e}")))??;

    let TagManageOutcome {
        persisted_accounts: updated_accounts,
        updated_bots,
        updated_rules,
        updated_schedules,
        updated_relay_presets,
        updated_roles,
        updated_settings_nurture,
        updated_users,
        updated_api_keys,
        remaining_bot_refs,
        remaining_rule_refs,
        remaining_schedule_refs,
        remaining_relay_preset_refs,
        remaining_role_refs,
        remaining_settings_refs,
        remaining_user_refs,
        remaining_api_key_refs,
    } = outcome;

    let updated_count = updated_accounts.len();
    for acc in &updated_accounts {
        state.tasks.emit_account(acc);
    }

    if updated_count > 0
        || updated_bots > 0
        || updated_rules > 0
        || updated_schedules > 0
        || updated_relay_presets > 0
        || updated_roles > 0
        || updated_settings_nurture > 0
        || updated_users > 0
        || updated_api_keys > 0
    {
        let (op_label, detail) = if action == "rename" {
            let mut extras = Vec::new();
            if updated_bots > 0 {
                extras.push(format!("{updated_bots} 个托管 Bot"));
            }
            if updated_rules > 0 {
                extras.push(format!("{updated_rules} 条自动回复规则"));
            }
            if updated_schedules > 0 {
                extras.push(format!("{updated_schedules} 条定时计划"));
            }
            if updated_relay_presets > 0 {
                extras.push(format!("{updated_relay_presets} 条搬运预设"));
            }
            if updated_roles > 0 {
                extras.push(format!("{updated_roles} 套账号角色热备池"));
            }
            if updated_settings_nurture > 0 {
                extras.push("新号自动孵化设置".to_string());
            }
            if updated_users > 0 {
                extras.push(format!("{updated_users} 个子账号权限"));
            }
            if updated_api_keys > 0 {
                extras.push(format!("{updated_api_keys} 个 API Key"));
            }
            let extra_str = if extras.is_empty() {
                String::new()
            } else {
                format!("（同步更新 {}）", extras.join("、"))
            };
            (
                "全局标签改名/合并",
                format!(
                    "#{from_clean} → #{to_clean}，影响 {updated_count} 个账号{extra_str}"
                ),
            )
        } else {
            (
                "全局移除账号标签",
                format!("已从 {updated_count} 个账号移除标签 #{from_clean}"),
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

    Ok(Json(json!({
        "action": action,
        "from_tag": from_clean,
        "to_tag": to_clean,
        "updated_accounts": updated_count,
        "updated_bots": updated_bots,
        "updated_rules": updated_rules,
        "updated_schedules": updated_schedules,
        "updated_relay_presets": updated_relay_presets,
        "updated_roles": updated_roles,
        "updated_settings_nurture": updated_settings_nurture,
        "updated_users": updated_users,
        "updated_api_keys": updated_api_keys,
        "remaining_bot_refs": remaining_bot_refs,
        "remaining_rule_refs": remaining_rule_refs,
        "remaining_schedule_refs": remaining_schedule_refs,
        "remaining_relay_preset_refs": remaining_relay_preset_refs,
        "remaining_role_refs": remaining_role_refs,
        "remaining_settings_refs": remaining_settings_refs,
        "remaining_user_refs": remaining_user_refs,
        "remaining_api_key_refs": remaining_api_key_refs,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct RunNurtureCheckReq {
    #[serde(default)]
    pub trigger_warmup: bool,
}

/// 立即执行一轮新号自动孵化毕业验收（并可选触发渐进式养号任务，`POST /api/accounts/nurture/run-check`）。
pub async fn run_account_nurture_check_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<RunNurtureCheckReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !principal.allowed_tags.is_empty() && principal.role != "admin" {
        return Err(AppError::forbidden(
            "分组隔离角色暂不支持触发全局新号自动毕业验收，请联系管理员操作",
        ));
    }
    let st = state.storage.clone();
    let tasks = state.tasks.clone();
    let trigger_warmup = req.trigger_warmup;
    let res = tokio::task::spawn_blocking(move || {
        crate::scheduler::run_auto_nurture_cycle(
            &st,
            &tasks,
            trigger_warmup,
            chrono::Local::now().naive_local(),
        )
    })
    .await
    .map_err(|e| AppError::internal(format!("执行新号孵化验收线程异常: {e}")))??;
    state.tasks.append_audit_log(
        "-",
        "手动触发新号孵化验收",
        "成功",
        &format!(
            "毕业 {} 个，待孵化 {} 个",
            res["graduated_count"].as_u64().unwrap_or(0),
            res["remaining_nurture_count"].as_u64().unwrap_or(0)
        ),
        &principal.username,
    );
    Ok(Json(res))
}

