//! 手机号交互式在线登录接口（发送验证码 → 提交验证码 / 2FA 密码 → 落盘为标准协议号）。

use std::path::PathBuf;

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::AppResult;
use crate::models::{AccountConnection, ConnectionMode};
use crate::storage::now_str;
use crate::telegram::proxy::{global_proxy_from_settings, resolve_account_proxy};
use crate::telegram::session::read_account_metadata;

/// 获取默认 API 凭据（仅从当前主体有权访问的账号配置中读取，回退至 Telegram Desktop 默认值）。
pub async fn get_api_defaults(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let accounts = state.storage.list_accounts()?;
    for acc in accounts {
        if !principal.allows_account(&acc) {
            continue;
        }
        if let Ok(meta) = read_account_metadata(std::path::Path::new(&acc.json_path)) {
            return Ok(Json(json!({
                "api_id": meta.api_id,
                "api_hash": meta.api_hash
            })));
        }
    }
    Ok(Json(json!({ "api_id": null, "api_hash": "" })))
}

#[derive(Debug, Deserialize)]
pub struct PhoneLoginStartReq {
    pub phone: String,
    pub api_id: i32,
    pub api_hash: String,
    pub connection: Option<AccountConnection>,
}

pub async fn phone_login_start(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<PhoneLoginStartReq>,
) -> AppResult<Json<crate::telegram::account_ops::PhoneLoginStepResult>> {
    let settings = state.storage.get_settings()?;
    let conn = req.connection.unwrap_or_default();
    let proxy = match conn.mode {
        ConnectionMode::Global => global_proxy_from_settings(&settings)?,
        _ => resolve_account_proxy(&conn, &settings)?,
    };
    let res = state
        .phone_logins
        .start_login(
            &req.phone,
            req.api_id,
            &req.api_hash,
            proxy,
            conn,
            &principal.username,
        )
        .await?;
    Ok(Json(res))
}

#[derive(Debug, Deserialize)]
pub struct PhoneLoginSubmitReq {
    pub login_id: String,
    pub secret: String,
    #[serde(default)]
    pub remark: String,
}

/// 将手机号或二维码在线登录成功后的账号持久化入库（同手机号原位刷新会话，保留原备注/代理/主号标记）。
///
/// 严格执行账号标签隔离保护：
/// - 若目标手机号已归属其他未授权分组，拒绝覆盖并清理临时会话文件；
/// - 若为标签隔离主体新登录的账号且未带标签，自动附带其首个授权标签以确保入库后立即可见。
pub(crate) async fn persist_logged_in_account(
    state: &AppState,
    principal: &AuthPrincipal,
    mut new_acc: crate::models::AccountRecord,
    remark: &str,
    action_label: &str,
) -> AppResult<crate::models::AccountRecord> {
    if let Ok(Some(mut existing)) = state
        .storage
        .find_account_by_phone_or_path(&new_acc.phone, &new_acc.session_path)
    {
        if let Err(err) = principal.ensure_account_access(&existing) {
            if new_acc.session_path != existing.session_path {
                let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.session_path)).await;
            }
            if new_acc.json_path != existing.json_path {
                let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.json_path)).await;
            }
            return Err(err);
        }
        let old_sess = existing.session_path.clone();
        let old_json = existing.json_path.clone();
        existing.session_path = new_acc.session_path;
        existing.json_path = new_acc.json_path;
        existing.fingerprint = new_acc.fingerprint;
        existing.name = new_acc.name;
        existing.username = new_acc.username;
        existing.status = "可用".into();
        // 重登成功后清空历史受限缓存，避免残留过期受限标签或误触发到期自动复检
        existing.restriction_status.clear();
        existing.restriction_checked_at.clear();
        existing.restriction_note.clear();
        existing.restriction_raw.clear();
        existing.restriction_until.clear();
        let clean_remark: String = remark.trim().chars().take(100).collect();
        if !clean_remark.is_empty() {
            existing.remark = clean_remark;
        }
        if new_acc.connection.mode != ConnectionMode::Global {
            existing.connection = new_acc.connection;
        }
        existing.updated_at = now_str();
        if let Err(err) = state.storage.upsert_account(&existing) {
            if existing.session_path != old_sess {
                let _ = tokio::fs::remove_file(PathBuf::from(&existing.session_path)).await;
            }
            if existing.json_path != old_json {
                let _ = tokio::fs::remove_file(PathBuf::from(&existing.json_path)).await;
            }
            return Err(err);
        }
        state.history_pool.force_evict(&existing.id).await;
        if old_sess != existing.session_path {
            let _ = tokio::fs::remove_file(PathBuf::from(old_sess)).await;
        }
        if old_json != existing.json_path {
            let _ = tokio::fs::remove_file(PathBuf::from(old_json)).await;
        }
        state.tasks.emit_account(&existing);
        state.tasks.append_audit_log(
            &existing.phone,
            action_label,
            "成功",
            "已刷新原账号登录会话（保留原备注与代理配置）",
            &principal.username,
        );
        Ok(existing)
    } else {
        // 标签隔离主体新登录的主号默认带有「主号」标签，必须按 allows_account 判断并补齐首个授权标签，避免刚登录即不可见
        if principal.is_account_scoped() && !principal.allows_account(&new_acc) {
            if let Some(first_tag) = principal.first_normalized_allowed_tag() {
                if !new_acc
                    .tags
                    .iter()
                    .any(|t| t.trim().trim_start_matches('#').trim().eq_ignore_ascii_case(&first_tag))
                {
                    new_acc.tags.push(first_tag);
                }
            }
        }
        let clean_remark: String = new_acc.remark.trim().chars().take(100).collect();
        new_acc.remark = clean_remark;
        if let Err(err) = state.storage.upsert_account(&new_acc) {
            let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.session_path)).await;
            let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.json_path)).await;
            return Err(err);
        }
        state.tasks.emit_account(&new_acc);
        state.tasks.append_audit_log(
            &new_acc.phone,
            action_label,
            "成功",
            "登录成功并保存为主号",
            &principal.username,
        );
        Ok(new_acc)
    }
}

/// 提交手机号验证码或 2FA 密码，成功后写入带操作人身份的审计日志。
pub async fn phone_login_submit(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<PhoneLoginSubmitReq>,
) -> AppResult<Json<crate::telegram::account_ops::PhoneLoginStepResult>> {
    let masters_dir = state.config.manual_masters_dir();
    let mut res = state
        .phone_logins
        .submit_secret(
            &req.login_id,
            &req.secret,
            &masters_dir,
            &req.remark,
            &principal.username,
            principal.role == "admin",
        )
        .await?;
    if let Some(new_acc) = res.account.clone() {
        let final_acc =
            persist_logged_in_account(&state, &principal, new_acc, &req.remark, "手机号登录")
                .await?;
        res.account = Some(final_acc);
    }
    Ok(Json(res))
}

pub async fn phone_login_cancel(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(login_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    state
        .phone_logins
        .cancel(&login_id, &principal.username, principal.role == "admin")
        .await?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- Native Telegram QR Code Login ----------

#[derive(Debug, Deserialize)]
pub struct QrLoginStartReq {
    pub api_id: i32,
    pub api_hash: String,
    pub connection: Option<AccountConnection>,
}

/// 发起原生 Telegram 二维码扫码登录，返回 `tg://login?token=...` 与有效期。
pub async fn qr_login_start(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<QrLoginStartReq>,
) -> AppResult<Json<crate::telegram::account_ops::QrLoginStepResult>> {
    let settings = state.storage.get_settings()?;
    let conn = req.connection.unwrap_or_default();
    let proxy = match conn.mode {
        ConnectionMode::Global => global_proxy_from_settings(&settings)?,
        _ => resolve_account_proxy(&conn, &settings)?,
    };
    let res = state
        .phone_logins
        .start_qr_login(
            req.api_id,
            &req.api_hash,
            proxy,
            conn,
            &principal.username,
        )
        .await?;
    Ok(Json(res))
}

#[derive(Debug, Deserialize)]
pub struct QrLoginPollReq {
    pub login_id: String,
    #[serde(default)]
    pub remark: String,
}

/// 轮询二维码扫码状态（成功时自动落盘协议号并触发同号覆盖保护与审计日志）。
pub async fn qr_login_poll(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<QrLoginPollReq>,
) -> AppResult<Json<crate::telegram::account_ops::QrLoginStepResult>> {
    let masters_dir = state.config.manual_masters_dir();
    let mut res = state
        .phone_logins
        .poll_qr_login(
            &req.login_id,
            &masters_dir,
            &req.remark,
            &principal.username,
            principal.role == "admin",
        )
        .await?;
    if let Some(new_acc) = res.account.clone() {
        let final_acc =
            persist_logged_in_account(&state, &principal, new_acc, &req.remark, "扫码登录")
                .await?;
        res.account = Some(final_acc);
    }
    Ok(Json(res))
}

#[derive(Debug, Deserialize)]
pub struct QrLoginPasswordReq {
    pub login_id: String,
    pub password: String,
    #[serde(default)]
    pub remark: String,
}

/// 扫码确认后提交账号的 2FA 两步验证云密码。
pub async fn qr_login_password(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<QrLoginPasswordReq>,
) -> AppResult<Json<crate::telegram::account_ops::QrLoginStepResult>> {
    let masters_dir = state.config.manual_masters_dir();
    let mut res = state
        .phone_logins
        .submit_qr_password(
            &req.login_id,
            &req.password,
            &masters_dir,
            &req.remark,
            &principal.username,
            principal.role == "admin",
        )
        .await?;
    if let Some(new_acc) = res.account.clone() {
        let final_acc =
            persist_logged_in_account(&state, &principal, new_acc, &req.remark, "扫码登录")
                .await?;
        res.account = Some(final_acc);
    }
    Ok(Json(res))
}

pub async fn qr_login_cancel(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(login_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    state
        .phone_logins
        .cancel(&login_id, &principal.username, principal.role == "admin")
        .await?;
    Ok(Json(json!({ "ok": true })))
}
