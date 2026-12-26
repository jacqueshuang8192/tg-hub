//! 手机号交互式在线登录接口（发送验证码 → 提交验证码 / 2FA 密码 → 落盘为标准协议号）。

use std::path::PathBuf;

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{AccountConnection, AppSettings, ConnectionMode, ProxyConfig};
use crate::storage::{Storage, now_str};
use crate::telegram::proxy::{global_proxy_from_settings, resolve_account_proxy, validate_proxy};
use crate::telegram::session::read_account_metadata;

/// 解析在线登录的网络连接配置与真实代理凭据：
/// 若前端传入持久化代理池节点 `proxy_id`，直接从后端存储读取完整认证凭据并构造成专属独立代理连接，
/// 杜绝向前端暴露明文代理密码，同时确保登录成功后自动绑定该代理池节点。
pub(crate) fn resolve_login_connection_and_proxy(
    storage: &Storage,
    settings: &AppSettings,
    connection: Option<AccountConnection>,
    proxy_id: Option<&str>,
) -> AppResult<(AccountConnection, Option<ProxyConfig>)> {
    if let Some(pid) = proxy_id.map(str::trim).filter(|s| !s.is_empty()) {
        let entry = storage
            .get_proxy_pool_entry(pid)?
            .ok_or_else(|| AppError::not_found("所选代理资产池节点不存在或已被删除"))?;
        let cfg = ProxyConfig {
            proxy_type: entry.proxy_type,
            addr: entry.addr.trim().to_string(),
            port: entry.port,
            username: entry.username.trim().to_string(),
            password: entry.password.clone(),
        };
        validate_proxy(&cfg)?;
        let conn = AccountConnection {
            mode: ConnectionMode::Proxy,
            proxy_type: entry.proxy_type,
            addr: cfg.addr.clone(),
            port: cfg.port,
            username: cfg.username.clone(),
            password: cfg.password.clone(),
            password_required: false,
        };
        return Ok((conn, Some(cfg)));
    }
    let mut conn = connection.unwrap_or_default();
    conn.addr = conn.addr.trim().to_string();
    conn.username = conn.username.trim().to_string();
    conn.password_required = false;
    let proxy = match conn.mode {
        ConnectionMode::Global => global_proxy_from_settings(settings)?,
        _ => resolve_account_proxy(&conn, settings)?,
    };
    Ok((conn, proxy))
}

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
    /// 可选持久化代理资产池节点 ID（优先级高于手填 `connection`，由后端直接解析完整认证凭据）
    #[serde(default)]
    pub proxy_id: Option<String>,
}

pub async fn phone_login_start(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<PhoneLoginStartReq>,
) -> AppResult<Json<crate::telegram::account_ops::PhoneLoginStepResult>> {
    // 发起短信/App 验证码请求前即校验账号分组权限，防止标签隔离主体骚扰其他分组账号或留下悬空远端会话
    let normalized_phone = crate::telegram::account_ops::normalize_phone(&req.phone)?;
    if let Some(existing) = state
        .storage
        .find_account_by_phone_or_path(&normalized_phone, "")?
    {
        principal.ensure_account_access(&existing)?;
    }
    let settings = state.storage.get_settings()?;
    let (conn, proxy) = resolve_login_connection_and_proxy(
        &state.storage,
        &settings,
        req.connection,
        req.proxy_id.as_deref(),
    )?;
    let res = state
        .phone_logins
        .start_login(
            &normalized_phone,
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
    /// 可选初始分组标签列表（与自动附带的「主号」标签合并，标签隔离主体自动确保可见性）
    #[serde(default)]
    pub tags: Vec<String>,
}

impl Drop for PhoneLoginSubmitReq {
    fn drop(&mut self) {
        unsafe {
            crate::telegram::account_ops::zeroize_slice(self.secret.as_bytes_mut());
        }
    }
}

pub(crate) fn validate_login_tags_for_principal(
    storage: &Storage,
    principal: &AuthPrincipal,
    raw: &[String],
) -> AppResult<()> {
    if raw.len() > 100 {
        return Err(AppError::bad_request("登录附加初始标签不能超过 100 项"));
    }
    let cleaned = super::import_export::sanitize_import_tags(raw);
    if !raw.is_empty() && cleaned.is_empty() {
        return Err(AppError::bad_request(
            "登录附加标签格式无效（请勿仅包含空白、控制字符或 # 符号；不附加标签请传空数组 []）",
        ));
    }
    if !cleaned.is_empty() {
        super::ensure_no_cross_tenant_tag_tampering(storage, principal, &[], &cleaned)?;
    }
    Ok(())
}

fn merge_login_tags(target: &mut Vec<String>, raw_extra: &[String]) {
    let extra = super::import_export::sanitize_import_tags(raw_extra);
    for t in extra {
        if target.len() >= 12 {
            break;
        }
        if !target.iter().any(|cur| {
            cur.trim()
                .trim_start_matches('#')
                .trim()
                .eq_ignore_ascii_case(&t)
        }) {
            target.push(t);
        }
    }
}

/// 将手机号或二维码在线登录成功后的账号持久化入库（同手机号原位刷新会话，保留原备注/代理/主号标记并支持合并初始分组标签）。
///
/// 严格执行账号标签隔离保护：
/// - 若目标手机号已归属其他未授权分组，拒绝覆盖并清理临时会话文件；
/// - 若为标签隔离主体新登录的账号且尚未匹配任何授权标签，自动附带其首个授权标签以确保入库后立即可见。
pub(crate) async fn persist_logged_in_account(
    state: &AppState,
    principal: &AuthPrincipal,
    mut new_acc: crate::models::AccountRecord,
    remark: &str,
    tags: &[String],
    action_label: &str,
) -> AppResult<crate::models::AccountRecord> {
    let existing_opt = match state
        .storage
        .find_account_by_phone_or_path(&new_acc.phone, &new_acc.session_path)
    {
        Ok(v) => v,
        Err(err) => {
            let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.session_path)).await;
            let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.json_path)).await;
            return Err(err);
        }
    };
    if let Some(mut existing) = existing_opt {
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
        let clean_remark: String = remark
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(100)
            .collect::<String>()
            .trim()
            .to_string();
        if !clean_remark.is_empty() {
            existing.remark = clean_remark;
        }
        if new_acc.connection.mode != ConnectionMode::Global {
            existing.connection = new_acc.connection;
        }
        let old_tags = existing.tags.clone();
        merge_login_tags(&mut existing.tags, tags);
        if let Err(err) = super::ensure_no_cross_tenant_tag_tampering(
            &state.storage,
            principal,
            &old_tags,
            &existing.tags,
        ) {
            if existing.session_path != old_sess {
                let _ = tokio::fs::remove_file(PathBuf::from(&existing.session_path)).await;
            }
            if existing.json_path != old_json {
                let _ = tokio::fs::remove_file(PathBuf::from(&existing.json_path)).await;
            }
            return Err(err);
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
        let remove_old_sess = old_sess != existing.session_path;
        let remove_old_json = old_json != existing.json_path;
        if remove_old_sess || remove_old_json {
            let sessions_dir = state.config.sessions_dir();
            let masters_dir = state.config.manual_masters_dir();
            let _ = tokio::task::spawn_blocking(move || {
                let roots = [sessions_dir.as_path(), masters_dir.as_path()];
                if remove_old_sess {
                    let _ = super::remove_session_file_safely(&roots, &old_sess);
                }
                if remove_old_json {
                    let _ = super::remove_session_file_safely(&roots, &old_json);
                }
            })
            .await;
        }
        state.tasks.emit_account(&existing);
        state.tasks.append_audit_log(
            &existing.phone,
            action_label,
            "成功",
            "已刷新原账号登录会话（保留原备注与代理配置）",
            &principal.username,
        );
        Ok(super::redact_account_for_role(existing, &principal.role))
    } else {
        merge_login_tags(&mut new_acc.tags, tags);
        // 标签隔离主体新登录的主号默认带有「主号」标签，必须按 allows_account 判断并补齐首个授权标签，避免刚登录即不可见
        if principal.is_account_scoped() && !principal.allows_account(&new_acc) {
            if let Some(first_tag) = principal.first_normalized_allowed_tag() {
                if !new_acc
                    .tags
                    .iter()
                    .any(|t| t.trim().trim_start_matches('#').trim().eq_ignore_ascii_case(&first_tag))
                {
                    if new_acc.tags.len() >= 12 {
                        new_acc.tags.pop();
                    }
                    new_acc.tags.push(first_tag);
                }
            }
        }
        if let Ok(cur_settings) = state.storage.get_settings() {
            let ntag = cur_settings.auto_nurture_tag.trim().trim_start_matches('#').trim();
            if cur_settings.auto_nurture_enabled
                && !ntag.is_empty()
                && principal.allows_tag(ntag)
                && !new_acc.tags.iter().any(|t| t.eq_ignore_ascii_case(ntag))
                && new_acc.tags.len() < 12
            {
                new_acc.tags.push(ntag.to_string());
            }
        }
        if let Err(err) = super::ensure_no_cross_tenant_tag_tampering(
            &state.storage,
            principal,
            &[],
            &new_acc.tags,
        ) {
            let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.session_path)).await;
            let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.json_path)).await;
            return Err(err);
        }
        let clean_remark: String = new_acc
            .remark
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(100)
            .collect::<String>()
            .trim()
            .to_string();
        new_acc.remark = clean_remark;
        if let Err(err) = state.storage.upsert_account(&new_acc) {
            let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.session_path)).await;
            let _ = tokio::fs::remove_file(PathBuf::from(&new_acc.json_path)).await;
            return Err(err);
        }
        state.tasks.emit_account(&new_acc);
        let tags_note = if new_acc.tags.is_empty() {
            String::new()
        } else {
            format!("（标签：{}）", new_acc.tags.join(", "))
        };
        state.tasks.append_audit_log(
            &new_acc.phone,
            action_label,
            "成功",
            &format!("登录成功并保存为主号{tags_note}"),
            &principal.username,
        );
        Ok(super::redact_account_for_role(new_acc, &principal.role))
    }
}

/// 提交手机号验证码或 2FA 密码，成功后写入带操作人身份的审计日志。
pub async fn phone_login_submit(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<PhoneLoginSubmitReq>,
) -> AppResult<Json<crate::telegram::account_ops::PhoneLoginStepResult>> {
    validate_login_tags_for_principal(&state.storage, &principal, &req.tags)?;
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
        let final_acc = persist_logged_in_account(
            &state,
            &principal,
            new_acc,
            &req.remark,
            &req.tags,
            "手机号登录",
        )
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
    /// 可选持久化代理资产池节点 ID（优先级高于手填 `connection`）
    #[serde(default)]
    pub proxy_id: Option<String>,
}

/// 发起原生 Telegram 二维码扫码登录，返回 `tg://login?token=...` 与有效期。
pub async fn qr_login_start(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<QrLoginStartReq>,
) -> AppResult<Json<crate::telegram::account_ops::QrLoginStepResult>> {
    let settings = state.storage.get_settings()?;
    let (conn, proxy) = resolve_login_connection_and_proxy(
        &state.storage,
        &settings,
        req.connection,
        req.proxy_id.as_deref(),
    )?;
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
    #[serde(default)]
    pub tags: Vec<String>,
}

/// 轮询二维码扫码状态（成功时自动落盘协议号并触发同号覆盖保护与审计日志）。
pub async fn qr_login_poll(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<QrLoginPollReq>,
) -> AppResult<Json<crate::telegram::account_ops::QrLoginStepResult>> {
    validate_login_tags_for_principal(&state.storage, &principal, &req.tags)?;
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
        let final_acc = persist_logged_in_account(
            &state,
            &principal,
            new_acc,
            &req.remark,
            &req.tags,
            "扫码登录",
        )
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
    #[serde(default)]
    pub tags: Vec<String>,
}

impl Drop for QrLoginPasswordReq {
    fn drop(&mut self) {
        unsafe {
            crate::telegram::account_ops::zeroize_slice(self.password.as_bytes_mut());
        }
    }
}

/// 扫码确认后提交账号的 2FA 两步验证云密码。
pub async fn qr_login_password(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<QrLoginPasswordReq>,
) -> AppResult<Json<crate::telegram::account_ops::QrLoginStepResult>> {
    validate_login_tags_for_principal(&state.storage, &principal, &req.tags)?;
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
        let final_acc = persist_logged_in_account(
            &state,
            &principal,
            new_acc,
            &req.remark,
            &req.tags,
            "扫码登录",
        )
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
