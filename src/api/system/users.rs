//! 团队多角色子账号（RBAC）管理 HTTP 接口（仅超级管理员可调用）。
//!
//! 角色划分：
//! - `admin`：超级管理员（全权限）
//! - `operator`：运营员（日常群发/加退群/采集/养号/任务管理，禁止导出协议号、管理子账号与改系统库配置）
//! - `support`：仅客服回复（仅可使用聚合收件箱、聊天历史回复与只读查看基础数据）

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::api::history::panel_user_can_access_account;
use crate::auth::{AuthPrincipal, hash_password, role_label};
use crate::error::{AppError, AppResult};
use crate::models::{AccountRecord, PanelUser};
use crate::storage::{Storage, now_str};

/// 回收指定子账号名下已失联或越权的进行中收件箱会话（`status != "resolved"`），避免客户对话滞留在已删除或无权查看该分组的坐席名下。
///
/// - `release_all_active == true`：用于子账号被永久删除时，释放其名下全部未结单会话回未认领池；
/// - `release_all_active == false`：用于收窄 `allowed_tags` 时，仅释放其新权限范围已无权访问的账号下的未结单会话。
pub(crate) fn release_orphan_dialogs_for_user(
    storage: &Storage,
    user: &PanelUser,
    release_all_active: bool,
) -> usize {
    let Ok(notes) = storage.list_dialog_notes(None) else {
        return 0;
    };
    let mut scope_probe = user.clone();
    scope_probe.enabled = true;
    let accounts_by_id: HashMap<String, AccountRecord> = if release_all_active {
        HashMap::new()
    } else {
        storage
            .list_accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.id.clone(), a))
            .collect()
    };

    let now = now_str();
    let mut released = 0usize;
    for mut dn in notes {
        if !dn.assignee.trim().eq_ignore_ascii_case(&user.username) {
            continue;
        }
        if dn.status.eq_ignore_ascii_case("resolved") {
            continue;
        }
        let should_release = if release_all_active {
            true
        } else {
            !accounts_by_id
                .get(&dn.account_id)
                .map(|acc| panel_user_can_access_account(&scope_probe, acc))
                .unwrap_or(false)
        };
        if !should_release {
            continue;
        }
        dn.assignee.clear();
        dn.updated_at = now.clone();
        if storage.upsert_dialog_note(&dn).is_ok() {
            released += 1;
        }
    }
    released
}

fn validate_role(role: &str) -> AppResult<&'static str> {
    match role.trim() {
        "admin" => Ok("admin"),
        "operator" => Ok("operator"),
        "support" => Ok("support"),
        _ => Err(AppError::bad_request(
            "不支持的角色类型，仅允许 admin / operator / support",
        )),
    }
}

/// 列出全部团队子账号（响应自动省略密码哈希）。
pub async fn list_users(State(state): State<AppState>) -> AppResult<Json<Vec<PanelUser>>> {
    Ok(Json(state.storage.list_panel_users()?))
}

fn normalize_allowed_tags(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        for part in item.split([',', '，', ';', '；']) {
            let t: String = part
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .take(32)
                .collect();
            if t.is_empty() {
                continue;
            }
            if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&t)) {
                out.push(t);
            }
            if out.len() >= 20 {
                return out;
            }
        }
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct CreateUserReq {
    pub username: String,
    pub password: String,
    pub role: String,
    #[serde(default)]
    pub remark: String,
    #[serde(default)]
    pub allowed_tags: Vec<String>,
}

/// 创建新的团队子账号。
pub async fn create_user(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateUserReq>,
) -> AppResult<Json<PanelUser>> {
    let uname = req.username.trim();
    if uname.chars().count() < 2 || uname.chars().count() > 32 {
        return Err(AppError::bad_request("用户名长度需在 2–32 个字符之间"));
    }
    if !uname
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(AppError::bad_request("用户名仅允许字母、数字及 _ - ."));
    }
    if uname.eq_ignore_ascii_case(&state.config.admin_username) {
        return Err(AppError::bad_request("不能与主管理员用户名重名"));
    }
    if state.storage.get_panel_user_by_username(uname)?.is_some() {
        return Err(AppError::bad_request("该用户名已存在"));
    }

    if req.password.len() > 512 {
        return Err(AppError::bad_request("子账号密码长度需在 6–128 位之间"));
    }
    let pw = req.password.trim().to_string();
    if pw.chars().count() < 6 || pw.chars().count() > 128 {
        return Err(AppError::bad_request("子账号密码长度需在 6–128 位之间"));
    }
    let role = validate_role(&req.role)?;

    // 将 100,000 轮 PBKDF2 密码哈希放入阻塞线程池，避免卡顿异步工作线程
    let password_hash = tokio::task::spawn_blocking(move || hash_password(&pw))
        .await
        .map_err(|e| AppError::internal(format!("子账号密码哈希线程异常: {e}")))?;

    let allowed_tags = if role == "admin" {
        Vec::new()
    } else {
        normalize_allowed_tags(&req.allowed_tags)
    };
    let now = now_str();
    let user = PanelUser {
        id: uuid::Uuid::new_v4().to_string(),
        username: uname.to_string(),
        password_hash,
        role: role.to_string(),
        enabled: true,
        remark: req.remark.trim().chars().take(100).collect(),
        token_version: 1,
        allowed_tags,
        created_at: now.clone(),
        updated_at: now,
    };
    state.storage.upsert_panel_user(&user)?;
    let scope_desc = if user.allowed_tags.is_empty() {
        "全部分组".to_string()
    } else {
        format!("限标签 [{}]", user.allowed_tags.join(","))
    };
    state.tasks.append_audit_log(
        "-",
        "创建子账号",
        "成功",
        &format!("{}（{} / {scope_desc}）", user.username, role_label(&user.role)),
        &principal.username,
    );
    Ok(Json(user))
}

#[derive(Debug, Deserialize)]
pub struct UpdateUserReq {
    pub role: Option<String>,
    pub enabled: Option<bool>,
    pub remark: Option<String>,
    pub password: Option<String>,
    pub allowed_tags: Option<Vec<String>>,
}

/// 更新子账号角色、启用状态、备注或重置密码；若禁用/改密/改角色则仅递增该子账号独立令牌版本强制下线，不误伤管理员与其他成员。
pub async fn update_user(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UpdateUserReq>,
) -> AppResult<Json<PanelUser>> {
    if req.password.as_deref().is_some_and(|p| p.len() > 512) {
        return Err(AppError::bad_request("重置密码长度需在 6–128 位之间"));
    }
    if req.role.is_none()
        && req.enabled.is_none()
        && req.remark.is_none()
        && req.allowed_tags.is_none()
        && req.password.as_deref().map(str::trim).unwrap_or("").is_empty()
    {
        return Err(AppError::bad_request("请至少指定一项要更新的子账号属性"));
    }
    let mut user = state
        .storage
        .get_panel_user(&id)?
        .ok_or_else(|| AppError::not_found("子账号不存在"))?;

    let is_self_sub_admin =
        !principal.is_primary_admin && user.username.eq_ignore_ascii_case(&principal.username);
    if is_self_sub_admin {
        if req.enabled == Some(false) {
            return Err(AppError::bad_request("不能禁用当前正在登录的管理员账号"));
        }
        if let Some(ref role_raw) = req.role {
            if validate_role(role_raw)? != "admin" {
                return Err(AppError::bad_request("不能降级当前正在登录的管理员角色"));
            }
        }
    }

    let was_scoped = user.role != "admin" && !user.allowed_tags.is_empty();
    let mut need_revoke = false;
    let mut tags_changed = false;
    let mut disabled_now = false;
    if let Some(ref role_raw) = req.role {
        let r = validate_role(role_raw)?;
        if user.role != r {
            user.role = r.to_string();
            need_revoke = true;
        }
    }
    if let Some(en) = req.enabled {
        if user.enabled && !en {
            need_revoke = true;
            disabled_now = true;
        }
        user.enabled = en;
    }
    if let Some(ref remark) = req.remark {
        user.remark = remark.trim().chars().take(100).collect();
    }
    if let Some(ref tags_raw) = req.allowed_tags {
        let next_tags = if user.role == "admin" {
            Vec::new()
        } else {
            normalize_allowed_tags(tags_raw)
        };
        if user.allowed_tags != next_tags {
            user.allowed_tags = next_tags;
            need_revoke = true;
            tags_changed = true;
        }
    } else if user.role == "admin" && !user.allowed_tags.is_empty() {
        user.allowed_tags.clear();
        tags_changed = true;
    }
    if let Some(ref pw_raw) = req.password {
        let pw = pw_raw.trim().to_string();
        if !pw.is_empty() {
            if pw.chars().count() < 6 || pw.chars().count() > 128 {
                return Err(AppError::bad_request("重置密码长度需在 6–128 位之间"));
            }
            user.password_hash = tokio::task::spawn_blocking(move || hash_password(&pw))
                .await
                .map_err(|e| AppError::internal(format!("重置密码哈希线程异常: {e}")))?;
            need_revoke = true;
        }
    }
    if need_revoke {
        user.token_version = user.token_version.max(1).saturating_add(1);
    }
    user.updated_at = now_str();
    state.storage.upsert_panel_user(&user)?;
    let released_dialogs = if disabled_now {
        let st = state.storage.clone();
        let u_clone = user.clone();
        tokio::task::spawn_blocking(move || release_orphan_dialogs_for_user(&st, &u_clone, true))
            .await
            .unwrap_or(0)
    } else if (tags_changed || !was_scoped) && user.role != "admin" && !user.allowed_tags.is_empty() {
        let st = state.storage.clone();
        let u_clone = user.clone();
        tokio::task::spawn_blocking(move || release_orphan_dialogs_for_user(&st, &u_clone, false))
            .await
            .unwrap_or(0)
    } else {
        0
    };
    let release_note = if released_dialogs > 0 {
        if disabled_now {
            format!(" · 禁用同时自动释放 {released_dialogs} 条进行中会话回未认领池")
        } else {
            format!(" · 自动释放 {released_dialogs} 条跨组进行中会话回未认领池")
        }
    } else {
        String::new()
    };
    state.tasks.append_audit_log(
        "-",
        "更新子账号",
        "成功",
        &format!(
            "{}（{} / {}）{release_note}",
            user.username,
            role_label(&user.role),
            if user.enabled { "启用" } else { "禁用" }
        ),
        &principal.username,
    );
    Ok(Json(user))
}

/// 删除子账号（防误删当前登录的副管理员自身），并自动释放其名下进行中会话回未认领池。
pub async fn delete_user(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = state.storage.get_panel_user(&id)?;
    if let Some(ref u) = existing {
        if !principal.is_primary_admin && u.username.eq_ignore_ascii_case(&principal.username) {
            return Err(AppError::bad_request("不能删除当前正在登录的管理员账号"));
        }
    }
    let ok = state.storage.delete_panel_user(&id)?;
    let mut released_dialogs = 0usize;
    if ok {
        if let Some(u) = existing {
            let st = state.storage.clone();
            let u_clone = u.clone();
            released_dialogs = tokio::task::spawn_blocking(move || {
                release_orphan_dialogs_for_user(&st, &u_clone, true)
            })
            .await
            .unwrap_or(0);
            let detail = if released_dialogs > 0 {
                format!("{}（自动释放 {released_dialogs} 条进行中会话回未认领池）", u.username)
            } else {
                u.username
            };
            state.tasks.append_audit_log(
                "-",
                "删除子账号",
                "成功",
                &detail,
                &principal.username,
            );
        }
    }
    Ok(Json(json!({ "ok": ok, "released_dialogs": released_dialogs })))
}
