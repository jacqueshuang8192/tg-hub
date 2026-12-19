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

/// 获取默认 API 凭据（优先读取已有主号/账号配置，回退至 Telegram Desktop 默认值）。
pub async fn get_api_defaults(State(state): State<AppState>) -> AppResult<Json<serde_json::Value>> {
    let accounts = state.storage.list_accounts()?;
    for acc in accounts {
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
        .start_login(&req.phone, req.api_id, &req.api_hash, proxy, conn)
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

/// 提交手机号验证码或 2FA 密码，成功后写入带操作人身份的审计日志。
pub async fn phone_login_submit(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<PhoneLoginSubmitReq>,
) -> AppResult<Json<crate::telegram::account_ops::PhoneLoginStepResult>> {
    let masters_dir = state.config.manual_masters_dir();
    let mut res = state
        .phone_logins
        .submit_secret(&req.login_id, &req.secret, &masters_dir, &req.remark)
        .await?;
    if let Some(new_acc) = res.account.clone() {
        // Fix duplicate phone login: update existing account record in place while preserving id/remark/connection/is_master
        let final_acc = if let Ok(Some(mut existing)) = state
            .storage
            .find_account_by_phone_or_path(&new_acc.phone, &new_acc.session_path)
        {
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
            if !req.remark.trim().is_empty() {
                existing.remark = req.remark.trim().to_string();
            }
            if new_acc.connection.mode != ConnectionMode::Global {
                existing.connection = new_acc.connection;
            }
            existing.updated_at = now_str();
            state.storage.upsert_account(&existing)?;
            state.history_pool.force_evict(&existing.id).await;
            if old_sess != existing.session_path {
                let _ = std::fs::remove_file(PathBuf::from(old_sess));
            }
            if old_json != existing.json_path {
                let _ = std::fs::remove_file(PathBuf::from(old_json));
            }
            state.tasks.emit_account(&existing);
            state.tasks.append_audit_log(
                &existing.phone,
                "手机号登录",
                "成功",
                "已刷新原账号登录会话（保留原备注与代理配置）",
                &principal.username,
            );
            existing
        } else {
            state.storage.upsert_account(&new_acc)?;
            state.tasks.emit_account(&new_acc);
            state.tasks.append_audit_log(
                &new_acc.phone,
                "手机号登录",
                "成功",
                "登录成功并保存为主号",
                &principal.username,
            );
            new_acc
        };
        res.account = Some(final_acc);
    }
    Ok(Json(res))
}

pub async fn phone_login_cancel(
    State(state): State<AppState>,
    Path(login_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    state.phone_logins.cancel(&login_id).await;
    Ok(Json(json!({ "ok": true })))
}
