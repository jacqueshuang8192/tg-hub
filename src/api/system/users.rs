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
use crate::storage::{PanelUserPatch, Storage, now_str};

/// 回收指定子账号名下已失联或越权的进行中收件箱会话（`status != "resolved"`），避免客户对话滞留在已删除或无权查看该分组的坐席名下。
///
/// - `release_all_active == true`：用于子账号被永久删除时，释放其名下全部未结单会话回未认领池；
/// - `release_all_active == false`：用于收窄 `allowed_tags` 时，仅释放其新权限范围已无权访问的账号下的未结单会话。
/// 严格透传数据库读取错误，严禁在 `list_accounts()` 瞬时失败时将账号表退化为空集而误释放全部合法会话。
pub(crate) fn release_orphan_dialogs_for_user(
    storage: &Storage,
    user: &PanelUser,
    release_all_active: bool,
) -> AppResult<usize> {
    let notes = storage.list_dialog_notes(None)?;
    let mut scope_probe = user.clone();
    scope_probe.enabled = true;
    let accounts_by_id: HashMap<String, AccountRecord> = if release_all_active {
        HashMap::new()
    } else {
        storage
            .list_accounts()?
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
        storage.upsert_dialog_note(&dn)?;
        released += 1;
    }
    Ok(released)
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
    let st = state.storage.clone();
    let list = tokio::task::spawn_blocking(move || st.list_panel_users())
        .await
        .map_err(|e| AppError::internal(format!("读取子账号列表线程异常: {e}")))??;
    Ok(Json(list))
}

/// 严格清洗子账号授权标签白名单：
/// - 传空数组 `[]` 表示显式授权全部分组；
/// - 若传入非空数组但全为空白/分隔符/`#`，拒绝静默降级为全局访问（防 fail-open 越权）；
/// - 超过 20 个唯一标签时显式报错，避免静默截断。
fn normalize_allowed_tags(raw: &[String]) -> AppResult<Vec<String>> {
    if raw.len() > 200 {
        return Err(AppError::bad_request("授权账号标签输入项过多（上限 200 项）"));
    }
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
                if out.len() >= 20 {
                    return Err(AppError::bad_request("子账号授权标签最多配置 20 个"));
                }
                out.push(t);
            }
        }
    }
    if !raw.is_empty() && out.is_empty() {
        return Err(AppError::bad_request(
            "授权账号标签无效（请勿仅包含空白、分隔符或 # 符号；如需开放全部分组请传空数组 []）",
        ));
    }
    Ok(out)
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
    let st_check = state.storage.clone();
    let uname_check = uname.to_string();
    let exists = tokio::task::spawn_blocking(move || st_check.get_panel_user_by_username(&uname_check))
        .await
        .map_err(|e| AppError::internal(format!("查重子账号用户名线程异常: {e}")))??
        .is_some();
    if exists {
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
    let allowed_tags = if role == "admin" {
        Vec::new()
    } else {
        normalize_allowed_tags(&req.allowed_tags)?
    };

    // 将 100,000 轮 PBKDF2 密码哈希放入阻塞线程池，避免卡顿异步工作线程
    let password_hash = tokio::task::spawn_blocking(move || hash_password(&pw))
        .await
        .map_err(|e| AppError::internal(format!("子账号密码哈希线程异常: {e}")))?;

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
    let st_ins = state.storage.clone();
    let user_ins = user.clone();
    tokio::task::spawn_blocking(move || st_ins.insert_panel_user(&user_ins))
        .await
        .map_err(|e| AppError::internal(format!("写入子账号线程异常: {e}")))??;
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
    let st_get = state.storage.clone();
    let id_get = id.clone();
    let prev = tokio::task::spawn_blocking(move || st_get.get_panel_user(&id_get))
        .await
        .map_err(|e| AppError::internal(format!("读取子账号线程异常: {e}")))??
        .ok_or_else(|| AppError::not_found("子账号不存在"))?;

    let is_self_sub_admin =
        !principal.is_primary_admin && prev.username.eq_ignore_ascii_case(&principal.username);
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

    let was_scoped = prev.role != "admin" && !prev.allowed_tags.is_empty();
    let mut patch = PanelUserPatch {
        updated_at: now_str(),
        ..Default::default()
    };
    let mut next_role = prev.role.clone();
    let mut tags_changed = false;
    let mut disabled_now = false;
    if let Some(ref role_raw) = req.role {
        let r = validate_role(role_raw)?;
        if prev.role != r {
            patch.role = Some(r.to_string());
            patch.bump_token_version = true;
            next_role = r.to_string();
        }
    }
    if let Some(en) = req.enabled {
        if prev.enabled && !en {
            patch.bump_token_version = true;
            disabled_now = true;
        }
        patch.enabled = Some(en);
    }
    if let Some(ref remark) = req.remark {
        patch.remark = Some(remark.trim().chars().take(100).collect());
    }
    if let Some(ref tags_raw) = req.allowed_tags {
        let next_tags = if next_role == "admin" {
            Vec::new()
        } else {
            normalize_allowed_tags(tags_raw)?
        };
        if prev.allowed_tags != next_tags {
            patch.bump_token_version = true;
            tags_changed = true;
        }
        patch.allowed_tags = Some(next_tags);
    } else if next_role == "admin" && !prev.allowed_tags.is_empty() {
        patch.allowed_tags = Some(Vec::new());
        tags_changed = true;
    }
    if let Some(ref pw_raw) = req.password {
        let pw = pw_raw.trim().to_string();
        if !pw.is_empty() {
            if pw.chars().count() < 6 || pw.chars().count() > 128 {
                return Err(AppError::bad_request("重置密码长度需在 6–128 位之间"));
            }
            let pw_hash = tokio::task::spawn_blocking(move || hash_password(&pw))
                .await
                .map_err(|e| AppError::internal(format!("重置密码哈希线程异常: {e}")))?;
            patch.password_hash = Some(pw_hash);
            patch.bump_token_version = true;
        }
    }
    patch.updated_at = now_str();
    let st_upd = state.storage.clone();
    let id_upd = id.clone();
    let user = tokio::task::spawn_blocking(move || st_upd.update_panel_user_atomic(&id_upd, &patch))
        .await
        .map_err(|e| AppError::internal(format!("更新子账号线程异常: {e}")))??
        .ok_or_else(|| AppError::not_found("子账号不存在或已被删除"))?;

    let released_dialogs = if disabled_now {
        let st = state.storage.clone();
        let u_clone = user.clone();
        match tokio::task::spawn_blocking(move || release_orphan_dialogs_for_user(&st, &u_clone, true))
            .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                tracing::warn!(user = %user.username, error = %e, "禁用子账号后回收进行中会话失败");
                0
            }
            Err(e) => {
                tracing::warn!(user = %user.username, error = %e, "禁用子账号后回收会话线程异常");
                0
            }
        }
    } else if (tags_changed || !was_scoped) && user.role != "admin" && !user.allowed_tags.is_empty() {
        let st = state.storage.clone();
        let u_clone = user.clone();
        match tokio::task::spawn_blocking(move || release_orphan_dialogs_for_user(&st, &u_clone, false))
            .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                tracing::warn!(user = %user.username, error = %e, "收窄子账号标签后回收跨组会话失败");
                0
            }
            Err(e) => {
                tracing::warn!(user = %user.username, error = %e, "收窄子账号标签后回收会话线程异常");
                0
            }
        }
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
    let st_del = state.storage.clone();
    let id_del = id.clone();
    let principal_uname = principal.username.clone();
    let is_primary = principal.is_primary_admin;
    let (ok, existing) = tokio::task::spawn_blocking(move || -> AppResult<(bool, Option<PanelUser>)> {
        let existing = st_del.get_panel_user(&id_del)?;
        if let Some(ref u) = existing {
            if !is_primary && u.username.eq_ignore_ascii_case(&principal_uname) {
                return Err(AppError::bad_request("不能删除当前正在登录的管理员账号"));
            }
        }
        let ok = st_del.delete_panel_user(&id_del)?;
        Ok((ok, existing))
    })
    .await
    .map_err(|e| AppError::internal(format!("删除子账号线程异常: {e}")))??;
    let mut released_dialogs = 0usize;
    if ok {
        if let Some(u) = existing {
            let st = state.storage.clone();
            let u_clone = u.clone();
            released_dialogs = match tokio::task::spawn_blocking(move || {
                release_orphan_dialogs_for_user(&st, &u_clone, true)
            })
            .await
            {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    tracing::warn!(user = %u.username, error = %e, "删除子账号后回收进行中会话失败");
                    0
                }
                Err(e) => {
                    tracing::warn!(user = %u.username, error = %e, "删除子账号后回收会话线程异常");
                    0
                }
            };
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
