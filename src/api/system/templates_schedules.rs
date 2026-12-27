//! 话术模板（含 Spintax 随机化预览）、群发目标预设方案与定时调度任务接口。

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{BroadcastTarget, MessageTemplate, ScheduledJob, TargetPreset};
use crate::scheduler::execute_scheduled_job;
use crate::storage::now_str;
use crate::tasks::workers::{BroadcastTaskConfig, JoinGroupsTaskConfig, WarmupTaskConfig};
use crate::telegram::parser::render_spintax;

/// 获取全部已保存的话术模板。
pub async fn list_templates(
    State(state): State<AppState>,
) -> AppResult<Json<Vec<MessageTemplate>>> {
    Ok(Json(state.storage.list_templates()?))
}

#[derive(Debug, Deserialize)]
pub struct SaveTemplateReq {
    pub id: Option<String>,
    pub name: String,
    #[serde(default = "default_tpl_cat")]
    pub category: String,
    pub content: String,
}

fn default_tpl_cat() -> String {
    "all".to_string()
}

/// 校验角色对话术模板分类的写权限：`support` 角色仅允许新增/编辑/删除私聊快捷话术（`direct`），禁止改动群发/通用模板。
pub fn validate_template_access_for_role(role: &str, category: &str) -> AppResult<()> {
    if role == "support" && category != "direct" {
        return Err(AppError::forbidden(
            "仅客服回复角色仅允许新增或维护私聊快捷话术（direct），无权改动群发或全局模板",
        ));
    }
    Ok(())
}

pub async fn save_template(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveTemplateReq>,
) -> AppResult<Json<MessageTemplate>> {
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
        return Err(AppError::bad_request("请填写模板名称"));
    }
    if req.content.trim().is_empty() {
        return Err(AppError::bad_request("请填写模板文案内容"));
    }
    if req.content.chars().count() > 16_384 {
        return Err(AppError::bad_request("模板文案内容不能超过 16384 字符"));
    }
    let category = match req.category.trim() {
        "broadcast" | "direct" | "all" => req.category.trim().to_string(),
        _ => {
            if principal.role == "support" {
                "direct".to_string()
            } else {
                "all".to_string()
            }
        }
    };
    validate_template_access_for_role(&principal.role, &category)?;
    let now = now_str();
    let explicit_id: Option<String> = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(128).collect());
    // 编辑已有模板时严禁吞掉存储错误（防 fail-open 绕过原分类 RBAC 校验），新增时校验总条数上限防膨胀
    const MAX_TEMPLATES: usize = 1_000;
    let all_templates = state.storage.list_templates()?;
    let existing = explicit_id
        .as_ref()
        .and_then(|eid| all_templates.iter().find(|t| t.id == *eid).cloned());
    if existing.is_none() && all_templates.len() >= MAX_TEMPLATES {
        return Err(AppError::bad_request(format!(
            "话术模板数量已达上限（最多 {MAX_TEMPLATES} 条），请先清理闲置模板后再新增"
        )));
    }
    let tpl_id = explicit_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let Some(ref prev) = existing {
        validate_template_access_for_role(&principal.role, &prev.category)?;
    }
    let created_at = existing
        .map(|t| t.created_at)
        .unwrap_or_else(|| now.clone());
    let tpl = MessageTemplate {
        id: tpl_id,
        name: clean_name,
        category,
        content: req.content,
        created_at,
        updated_at: now,
    };
    state.storage.upsert_template(&tpl)?;
    state.tasks.append_audit_log(
        "-",
        "保存话术模板",
        "成功",
        &format!("「{}」（分类={}）", tpl.name, tpl.category),
        &principal.username,
    );
    Ok(Json(tpl))
}

pub async fn delete_template(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = state
        .storage
        .list_templates()?
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| AppError::not_found("模板不存在"))?;
    validate_template_access_for_role(&principal.role, &existing.category)?;
    let ok = state.storage.delete_template(&id)?;
    if !ok {
        return Err(AppError::not_found("模板不存在"));
    }
    state.tasks.append_audit_log(
        "-",
        "删除话术模板",
        "成功",
        &format!("「{}」（分类={}）", existing.name, existing.category),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeleteTemplatesReq {
    pub ids: Vec<String>,
}

/// 批量删除勾选的话术模板（单次上限 500 条；先原子校验全部模板分类 RBAC 权限再执行删除，禁止越权部分落库）。
pub async fn batch_delete_templates(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchDeleteTemplatesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.ids.len() > 500 {
        return Err(AppError::bad_request("单次批量删除最多支持 500 套话术模板"));
    }
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect();
    if ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要删除的话术模板"));
    }

    let id_set: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    let all = state.storage.list_templates()?;
    let mut matched_ids = Vec::new();
    for t in &all {
        if id_set.contains(t.id.as_str()) {
            validate_template_access_for_role(&principal.role, &t.category)?;
            matched_ids.push(t.id.clone());
        }
    }
    let mut deleted = 0usize;
    for id in matched_ids {
        if state.storage.delete_template(&id)? {
            deleted += 1;
        }
    }
    if deleted > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量删除话术模板",
            "成功",
            &format!("已批量删除 {deleted} 套话术模板"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

#[derive(Debug, Deserialize)]
pub struct PreviewSpintaxReq {
    pub text: String,
    #[serde(default = "default_preview_count")]
    pub count: usize,
}

fn default_preview_count() -> usize {
    3
}

pub async fn preview_spintax(
    Json(req): Json<PreviewSpintaxReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.text.chars().count() > 16_384 {
        return Err(AppError::bad_request("预览文案不能超过 16384 字符"));
    }
    let n = req.count.clamp(1, 5);
    let samples: Vec<String> = (0..n).map(|_| render_spintax(&req.text)).collect();
    Ok(Json(json!({ "samples": samples })))
}

#[derive(Debug, Deserialize)]
pub struct AiVariantsReq {
    pub text: String,
    #[serde(default = "default_ai_variants_count")]
    pub count: usize,
    #[serde(default)]
    pub scene: String,
}

fn default_ai_variants_count() -> usize {
    3
}

/// 借助系统配置的大模型将单条群发/私发原始文案一键扩写为多套自然防重变体。
pub async fn generate_ai_variants(
    State(state): State<AppState>,
    Json(req): Json<AiVariantsReq>,
) -> AppResult<Json<serde_json::Value>> {
    let settings = state.storage.get_settings()?;
    let variants = crate::notify::generate_copy_variants(
        &settings,
        &req.text,
        req.count,
        req.scene.trim(),
    )
    .await?;
    Ok(Json(json!({
        "variants": variants,
        "count": variants.len(),
        "model": settings.translate_model,
    })))
}

// ---------- Target Presets (Reusable Broadcast Target Groups) ----------

pub(super) fn allowed_account_ids_for_principal(
    state: &AppState,
    principal: &AuthPrincipal,
) -> AppResult<std::collections::HashSet<String>> {
    Ok(state
        .storage
        .list_accounts()?
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .map(|a| a.id)
        .collect())
}

pub(crate) fn preset_allowed_for_principal(
    preset: &TargetPreset,
    principal: &AuthPrincipal,
    allowed_ids: &std::collections::HashSet<String>,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    !preset.targets.is_empty()
        && preset
            .targets
            .iter()
            .all(|t| allowed_ids.contains(&t.account_id))
}

/// 严格解析载荷中的字符串数组字段：字段缺失或为 `null` 返回 `Some(vec![])`；
/// 若非数组或包含任何非字符串元素（防止 `serde_json::from_value` 失败后退化为空数组触发全库通配），返回 `None`（fail-closed）。
fn strict_payload_string_array(val: Option<&serde_json::Value>, strip_hash: bool) -> Option<Vec<String>> {
    match val {
        None | Some(serde_json::Value::Null) => Some(Vec::new()),
        Some(serde_json::Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str()?;
                let cleaned = if strip_hash {
                    s.trim().trim_start_matches('#').trim()
                } else {
                    s.trim()
                };
                if !cleaned.is_empty() {
                    out.push(cleaned.to_string());
                }
            }
            Some(out)
        }
        Some(_) => None,
    }
}

/// 校验定时计划是否符合当前主体的账号标签隔离权限：
/// - 超级管理员与未配置标签白名单的成员默认放行；
/// - 标签隔离模式下按 `job_type` 仅提取该类型 Worker 实际消费的权威账号/标签字段（严禁扫描无关字段，防止旁路通配越权），
///   对非字符串元素严格 fail-closed，且禁止创建/操作全局 `proxy_check` 与未指定账号/标签的通配计划。
pub(crate) fn schedule_allowed_for_principal(
    job_type: &str,
    payload: &serde_json::Value,
    principal: &AuthPrincipal,
    allowed_account_ids: &std::collections::HashSet<String>,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    let (ref_ids, ref_tags): (Vec<String>, Vec<String>) = match job_type {
        "broadcast" => {
            let Some(targets) = payload.get("targets").and_then(|v| v.as_array()) else {
                return false;
            };
            let mut ids = Vec::with_capacity(targets.len());
            for item in targets {
                let Some(aid) = item
                    .get("account_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return false;
                };
                ids.push(aid.to_string());
            }
            (ids, Vec::new())
        }
        "warmup" | "join_groups" | "login_check" | "restriction_check" | "sync_groups" => {
            let Some(ids) = strict_payload_string_array(payload.get("account_ids"), false) else {
                return false;
            };
            let Some(tags) = strict_payload_string_array(payload.get("account_tags"), true) else {
                return false;
            };
            (ids, tags)
        }
        "lead_followup" => {
            let Some(ids) = strict_payload_string_array(payload.get("sender_account_ids"), false)
            else {
                return false;
            };
            let Some(tags) = strict_payload_string_array(payload.get("account_tags"), true) else {
                return false;
            };
            (ids, tags)
        }
        "bot_broadcast" | "bot_sync" => {
            let Some(bot_ids) = strict_payload_string_array(payload.get("bot_ids"), false) else {
                return false;
            };
            let Some(bot_tags) = strict_payload_string_array(payload.get("bot_tags"), true) else {
                return false;
            };
            if bot_ids.is_empty() && bot_tags.is_empty() {
                return false;
            }
            // bot_tags 全部校验授权标签；若包含显式 bot_ids，需在带 Storage 的外层校验中复核每条 Bot 归属标签
            return bot_ids.is_empty() && bot_tags.iter().all(|tag| principal.allows_tag(tag));
        }
        // proxy_check 及任何未知任务类型均禁止标签隔离主体访问
        _ => return false,
    };

    if ref_ids.is_empty() && ref_tags.is_empty() {
        return false;
    }

    let ids_ok = ref_ids.iter().all(|id| allowed_account_ids.contains(id));
    let tags_ok = ref_tags.iter().all(|tag| principal.allows_tag(tag));
    let standby_ok = match payload.get("standby_tag") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(s)) => {
            let cleaned = s.trim().trim_start_matches('#').trim();
            cleaned.is_empty() || principal.allows_tag(cleaned)
        }
        Some(_) => false,
    };
    let graduate_ok = if job_type == "warmup"
        && payload
            .get("graduate_after_runs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            > 0
    {
        let add_tag = payload
            .get("graduate_add_tag")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().trim_start_matches('#').trim())
            .unwrap_or("");
        let rm_tag = payload
            .get("graduate_remove_tag")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().trim_start_matches('#').trim())
            .unwrap_or("");
        let add_ok = add_tag.is_empty() || principal.allows_tag(add_tag);
        let rm_ok = rm_tag.is_empty() || !add_tag.is_empty();
        add_ok && rm_ok
    } else {
        true
    };
    ids_ok && tags_ok && standby_ok && graduate_ok
}

/// 带持久化存储上下文的完整定时计划权限校验：
/// - 额外支持 `bot_broadcast` / `bot_sync` 显式 `bot_ids` 的标签隔离归属校验；
/// - 额外支持 `warmup` 计划在启用自动毕业（`graduate_after_runs > 0`）时，阻止标签隔离角色通过 `graduate_remove_tag` 剥离其他租户的 RBAC 分组标签。
pub(crate) fn schedule_allowed_for_principal_with_storage(
    storage: &crate::storage::Storage,
    job_type: &str,
    payload: &serde_json::Value,
    principal: &AuthPrincipal,
    allowed_account_ids: &std::collections::HashSet<String>,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    if !matches!(job_type, "bot_broadcast" | "bot_sync") {
        if !schedule_allowed_for_principal(job_type, payload, principal, allowed_account_ids) {
            return false;
        }
        if job_type == "warmup"
            && payload
                .get("graduate_after_runs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                > 0
        {
            let rm_tag = payload
                .get("graduate_remove_tag")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().trim_start_matches('#').trim())
                .unwrap_or("");
            if !rm_tag.is_empty()
                && crate::api::accounts::ensure_no_cross_tenant_tag_tampering(
                    storage,
                    principal,
                    &[rm_tag.to_string()],
                    &[],
                )
                .is_err()
            {
                return false;
            }
        }
        return true;
    }
    let Some(bot_ids) = strict_payload_string_array(payload.get("bot_ids"), false) else {
        return false;
    };
    let Some(bot_tags) = strict_payload_string_array(payload.get("bot_tags"), true) else {
        return false;
    };
    if bot_ids.is_empty() && bot_tags.is_empty() {
        return false;
    }
    if !bot_tags.iter().all(|tag| principal.allows_tag(tag)) {
        return false;
    }
    if bot_ids.is_empty() {
        return true;
    }
    let Ok(all_bots) = storage.list_managed_bots() else {
        return false;
    };
    let allowed_bot_ids: std::collections::HashSet<&str> = all_bots
        .iter()
        .filter(|b| crate::api::bots::principal_allows_bot(principal, b))
        .map(|b| b.id.as_str())
        .collect();
    bot_ids.iter().all(|id| allowed_bot_ids.contains(id.as_str()))
}

pub async fn list_presets(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<Vec<TargetPreset>>> {
    let list = state.storage.list_target_presets()?;
    if !principal.is_account_scoped() {
        return Ok(Json(list));
    }
    let allowed_ids = allowed_account_ids_for_principal(&state, &principal)?;
    Ok(Json(
        list.into_iter()
            .filter(|p| preset_allowed_for_principal(p, &principal, &allowed_ids))
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
pub struct SavePresetReq {
    pub id: Option<String>,
    pub name: String,
    pub targets: Vec<BroadcastTarget>,
}

pub async fn save_preset(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SavePresetReq>,
) -> AppResult<Json<TargetPreset>> {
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
        return Err(AppError::bad_request("请填写目标组方案名称"));
    }
    if req.targets.len() > 10_000 {
        return Err(AppError::bad_request("单个目标组方案最多保存 10000 个目标"));
    }
    let mut seen_targets = std::collections::HashSet::new();
    let targets: Vec<BroadcastTarget> = req
        .targets
        .into_iter()
        .map(|mut t| {
            t.account_id = t.account_id.trim().to_string();
            if t.topic_id.is_some_and(|v| v <= 0) {
                t.topic_id = None;
            }
            t
        })
        .filter(|t| {
            !t.account_id.is_empty()
                && t.group_id != 0
                && t.group_id != i64::MIN
                && seen_targets.insert((t.account_id.clone(), t.group_id, t.topic_id))
        })
        .collect();
    if targets.is_empty() {
        return Err(AppError::bad_request("请至少选择一个有效的目标群组/频道"));
    }
    let mut seen_acc_ids = std::collections::HashSet::new();
    let target_acc_ids: Vec<String> = targets
        .iter()
        .filter_map(|t| {
            if seen_acc_ids.insert(t.account_id.as_str()) {
                Some(t.account_id.clone())
            } else {
                None
            }
        })
        .collect();
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &target_acc_ids)?;

    let now = now_str();
    let explicit_id: Option<String> = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(128).collect());
    // 编辑已有目标预设时严格校验原预设是否越权（严禁 .ok() fail-open），并保留原创建时间；新增时校验总条数上限
    const MAX_TARGET_PRESETS: usize = 500;
    let all_presets = state.storage.list_target_presets()?;
    let existing = explicit_id
        .as_ref()
        .and_then(|eid| all_presets.iter().find(|p| p.id == *eid).cloned());
    if existing.is_none() && all_presets.len() >= MAX_TARGET_PRESETS {
        return Err(AppError::bad_request(format!(
            "目标组预设数量已达上限（最多 {MAX_TARGET_PRESETS} 条），请先清理闲置预设后再新增"
        )));
    }
    let preset_id = explicit_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let Some(ref prev) = existing {
        if principal.is_account_scoped() {
            let allowed_ids = allowed_account_ids_for_principal(&state, &principal)?;
            if !preset_allowed_for_principal(prev, &principal, &allowed_ids) {
                return Err(AppError::forbidden("无权覆盖其他分组的目标组预设方案"));
            }
        }
    }
    let created_at = existing
        .map(|p| p.created_at)
        .unwrap_or_else(|| now.clone());
    let preset = TargetPreset {
        id: preset_id,
        name: clean_name,
        targets,
        created_at,
        updated_at: now,
    };
    state.storage.upsert_target_preset(&preset)?;
    state.tasks.append_audit_log(
        "-",
        "保存目标组预设",
        "成功",
        &format!("「{}」（{} 个目标）", preset.name, preset.targets.len()),
        &principal.username,
    );
    Ok(Json(preset))
}

pub async fn delete_preset(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let prev = state
        .storage
        .list_target_presets()?
        .into_iter()
        .find(|p| p.id == id);
    if principal.is_account_scoped() {
        let allowed_ids = allowed_account_ids_for_principal(&state, &principal)?;
        if let Some(ref p) = prev {
            if !preset_allowed_for_principal(p, &principal, &allowed_ids) {
                return Err(AppError::forbidden("无权删除其他分组的目标组预设方案"));
            }
        }
    }
    let ok = state.storage.delete_target_preset(&id)?;
    if !ok {
        return Err(AppError::not_found("目标组方案不存在"));
    }
    let deleted_name = prev.map(|p| p.name).unwrap_or_else(|| id.clone());
    state.tasks.append_audit_log(
        "-",
        "删除目标组预设",
        "成功",
        &format!("「{deleted_name}」"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeletePresetsReq {
    pub ids: Vec<String>,
}

/// 批量删除勾选的目标组预设方案（单次上限 500 条；标签隔离模式下先原子校验全部方案权限，杜绝跨租户部分删除）。
pub async fn batch_delete_presets(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchDeletePresetsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.ids.len() > 500 {
        return Err(AppError::bad_request("单次批量删除最多支持 500 个目标组预设方案"));
    }
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect();
    if ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要删除的目标组预设方案"));
    }

    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let deleted = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let allowed_ids = if principal_for_blocking.is_account_scoped() {
            Some(
                storage
                    .list_accounts()?
                    .into_iter()
                    .filter(|a| principal_for_blocking.allows_account(a))
                    .map(|a| a.id)
                    .collect::<std::collections::HashSet<String>>(),
            )
        } else {
            None
        };
        let id_set: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        let all_presets = storage.list_target_presets()?;
        let mut to_delete = Vec::new();
        for p in all_presets {
            if !id_set.contains(p.id.as_str()) {
                continue;
            }
            if let Some(ref allow) = allowed_ids {
                if !preset_allowed_for_principal(&p, &principal_for_blocking, allow) {
                    return Err(AppError::forbidden("无权批量删除其他分组的目标组预设方案"));
                }
            }
            to_delete.push(p.id);
        }
        let mut count = 0usize;
        for pid in to_delete {
            if storage.delete_target_preset(&pid)? {
                count += 1;
            }
        }
        Ok(count)
    })
    .await
    .map_err(|e| AppError::internal(format!("批量删除目标组预设线程异常: {e}")))??;

    if deleted > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量删除目标组预设",
            "成功",
            &format!("已批量删除 {deleted} 个目标组预设方案"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

#[derive(Debug, Deserialize)]
pub struct CleanDeadGroupsReq {
    #[serde(default)]
    pub group_ids: Vec<i64>,
    #[serde(default)]
    pub group_titles: Vec<String>,
}

/// 从全部已保存的目标群组预设中一键清理连续发送失败的死群（支持按 group_id 或群名称匹配）。
pub async fn clean_dead_groups_from_presets(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CleanDeadGroupsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.group_ids.len().saturating_add(req.group_titles.len()) > 2_000 {
        return Err(AppError::bad_request("单次最多清理 2000 个死群条件"));
    }
    let group_id_set: std::collections::HashSet<i64> = req
        .group_ids
        .into_iter()
        .filter(|id| *id != 0 && *id != i64::MIN)
        .collect();
    let title_set: std::collections::HashSet<String> = req
        .group_titles
        .into_iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if group_id_set.is_empty() && title_set.is_empty() {
        return Err(AppError::bad_request("请指定至少一个有效的死群 ID 或名称"));
    }
    let allowed_ids = if principal.is_account_scoped() {
        Some(allowed_account_ids_for_principal(&state, &principal)?)
    } else {
        None
    };
    let storage = state.storage.clone();
    let principal_for_scope = principal.clone();
    let (updated_presets, deleted_presets, removed_targets) =
        tokio::task::spawn_blocking(move || -> AppResult<(usize, usize, usize)> {
            let presets = storage.list_target_presets()?;
            let mut updated_presets = 0usize;
            let mut deleted_presets = 0usize;
            let mut removed_targets = 0usize;
            let now = now_str();
            for mut p in presets {
                if let Some(ref allow) = allowed_ids {
                    if !preset_allowed_for_principal(&p, &principal_for_scope, allow) {
                        continue;
                    }
                }
                let before = p.targets.len();
                p.targets.retain(|t| {
                    let match_id = group_id_set.contains(&t.group_id);
                    let match_title = !title_set.is_empty()
                        && title_set.contains(&t.group_title.trim().to_lowercase());
                    !(match_id || match_title)
                });
                let diff = before.saturating_sub(p.targets.len());
                if diff > 0 {
                    if p.targets.is_empty() {
                        // 移除死群后已无剩余目标：自动清理空壳预设，避免在分组隔离模式下残留无法查看和删除的幽灵预设
                        let _ = storage.delete_target_preset(&p.id)?;
                        deleted_presets += 1;
                    } else {
                        p.updated_at = now.clone();
                        storage.upsert_target_preset(&p)?;
                        updated_presets += 1;
                    }
                    removed_targets += diff;
                }
            }
            Ok((updated_presets, deleted_presets, removed_targets))
        })
        .await
        .map_err(|e| AppError::internal(format!("清理预设死群线程异常: {e}")))??;
    if removed_targets > 0 {
        state.tasks.append_audit_log(
            "-",
            "清理预设死群",
            "成功",
            &format!(
                "更新 {updated_presets} 个目标预设{}，移除 {removed_targets} 条失效群组",
                if deleted_presets > 0 {
                    format!("、自动删除 {deleted_presets} 个空预设")
                } else {
                    String::new()
                }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "updated_presets": updated_presets,
        "deleted_presets": deleted_presets,
        "removed_targets": removed_targets,
    })))
}

#[derive(Debug, Deserialize)]
pub struct LeaveDeadGroupsReq {
    #[serde(default)]
    pub group_ids: Vec<i64>,
    #[serde(default)]
    pub group_titles: Vec<String>,
    pub interval: Option<u64>,
    pub interval_max: Option<u64>,
}

/// 一键为智能死群诊断命中的群组组装批量退群任务（从各号已加群缓存与预设反查目标，自动跳过登录失效与群主身份）。
pub async fn leave_dead_groups(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<LeaveDeadGroupsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.group_ids.len().saturating_add(req.group_titles.len()) > 2_000 {
        return Err(AppError::bad_request("单次最多指定 2000 个死群条件"));
    }
    let norm_titles: std::collections::HashSet<String> = req
        .group_titles
        .iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let id_set: std::collections::HashSet<i64> = req
        .group_ids
        .iter()
        .copied()
        .filter(|id| *id != 0 && *id != i64::MIN)
        .collect();
    if id_set.is_empty() && norm_titles.is_empty() {
        return Err(AppError::bad_request("请指定至少一个有效的死群 ID 或名称"));
    }

    // 将全账号群缓存与预设反查卸载至阻塞线程池，避免在大号池场景阻塞 Tokio 异步工作线程
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let (targets, skipped_creators, skipped_protected) =
        tokio::task::spawn_blocking(move || -> AppResult<(Vec<BroadcastTarget>, usize, usize)> {
            let accounts: Vec<crate::models::AccountRecord> = storage
                .list_accounts()?
                .into_iter()
                .filter(|a| principal_for_blocking.allows_account(a))
                .collect();
            let mut seen_pairs: std::collections::HashSet<(String, i64)> =
                std::collections::HashSet::new();
            let mut targets: Vec<BroadcastTarget> = Vec::new();
            let mut skipped_creators = 0usize;
            let mut skipped_protected = 0usize;
            let protected_bindings = storage.collect_protected_group_bindings();

            for acc in &accounts {
                if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
                    continue;
                }
                if let Some((_, _, _, groups)) = storage.get_joined_groups_cache(&acc.id)? {
                    for g in groups {
                        let matched = id_set.contains(&g.id)
                            || (!norm_titles.is_empty()
                                && norm_titles.contains(&g.title.trim().to_lowercase()));
                        if !matched {
                            continue;
                        }
                        if g.is_creator {
                            // 登记受保护的自建群 (account_id, group_id)，防止下方预设反查阶段将其重新加入退群队列
                            seen_pairs.insert((acc.id.clone(), g.id));
                            skipped_creators += 1;
                            continue;
                        }
                        if protected_bindings.contains_key(&(acc.id.clone(), g.id)) {
                            seen_pairs.insert((acc.id.clone(), g.id));
                            skipped_protected += 1;
                            continue;
                        }
                        if seen_pairs.insert((acc.id.clone(), g.id)) {
                            targets.push(BroadcastTarget {
                                account_id: acc.id.clone(),
                                account_label: acc.display_label(),
                                group_id: g.id,
                                group_title: g.title,
                                group_type: g.group_type,
                                access_hash: g.access_hash,
                                peer_kind: g.peer_kind,
                                topic_id: None,
                            });
                            if targets.len() >= 10_000 {
                                return Ok((targets, skipped_creators, skipped_protected));
                            }
                        }
                    }
                }
            }

            // 若部分账号尚未拉取已加群缓存，尝试从目标预设中补充反查（严格透传存储错误）
            let presets = storage.list_target_presets()?;
            {
                let valid_acc_ids: std::collections::HashSet<&str> = accounts
                    .iter()
                    .filter(|a| !matches!(a.status.as_str(), "登录失效" | "疑似冻结"))
                    .map(|a| a.id.as_str())
                    .collect();
                for p in presets {
                    for t in p.targets {
                        if !valid_acc_ids.contains(t.account_id.as_str()) {
                            continue;
                        }
                        let matched = id_set.contains(&t.group_id)
                            || (!norm_titles.is_empty()
                                && norm_titles.contains(&t.group_title.trim().to_lowercase()));
                        if !matched {
                            continue;
                        }
                        if protected_bindings.contains_key(&(t.account_id.clone(), t.group_id)) {
                            if seen_pairs.insert((t.account_id.clone(), t.group_id)) {
                                skipped_protected += 1;
                            }
                            continue;
                        }
                        if seen_pairs.insert((t.account_id.clone(), t.group_id)) {
                            let mut target = t;
                            target.topic_id = None;
                            targets.push(target);
                            if targets.len() >= 10_000 {
                                return Ok((targets, skipped_creators, skipped_protected));
                            }
                        }
                    }
                }
            }
            Ok((targets, skipped_creators, skipped_protected))
        })
        .await
        .map_err(|e| AppError::internal(format!("检索待退死群线程异常: {e}")))??;

    if targets.is_empty() {
        return Err(AppError::bad_request(if skipped_creators > 0 || skipped_protected > 0 {
            format!(
                "命中的死群均已受安全护栏自动跳过保护（自建群主 {skipped_creators} 个，角色/搬运/定时在用绑定 {skipped_protected} 个）"
            )
        } else {
            "未在已加群缓存或目标预设中匹配到可退出的死群（请先在账号管理刷新已加群列表）".to_string()
        }));
    }

    let interval = req.interval.unwrap_or(5).clamp(1, 3600);
    let interval_max = req.interval_max.map(|m| m.clamp(interval, 3600));
    let target_count = targets.len();
    let cfg = crate::tasks::workers::LeaveGroupsTaskConfig {
        targets,
        interval,
        interval_max,
        force_leave_bound: false,
    };
    let task_name = format!(
        "[死群治理] 批量退群 {} 个 · {}",
        target_count,
        chrono::Local::now().format("%H:%M:%S")
    );
    let task = state.tasks.start_task(
        task_name.clone(),
        crate::models::TaskKind::LeaveGroups,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化退群任务配置失败: {e}")))?,
        target_count,
    )?;
    state.tasks.append_audit_log(
        "-",
        "一键退出死群",
        "成功",
        &format!(
            "已启动批量退群任务（{target_count} 个目标，跳过群主 {skipped_creators} 个、在用绑定 {skipped_protected} 个）"
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "task": task,
        "target_count": target_count,
        "skipped_creators": skipped_creators,
        "skipped_protected": skipped_protected,
    })))
}

// ---------- Scheduled Jobs (Once / Daily Unattended Automation) ----------

#[derive(Debug, Clone, serde::Serialize)]
pub struct ScheduledJobView {
    #[serde(flatten)]
    pub job: ScheduledJob,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    #[serde(default)]
    pub consecutive_failures: u32,
}

fn attach_next_run(
    job: ScheduledJob,
    now_dt: chrono::NaiveDateTime,
    consecutive_failures: u32,
) -> ScheduledJobView {
    let next_run_at = crate::scheduler::compute_next_run_at(&job, now_dt);
    ScheduledJobView {
        job,
        next_run_at,
        consecutive_failures,
    }
}

pub async fn list_schedules(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<Vec<ScheduledJobView>>> {
    let now_dt = chrono::Local::now().naive_local();
    let allowed_ids = if principal.is_account_scoped() {
        Some(allowed_account_ids_for_principal(&state, &principal)?)
    } else {
        None
    };
    let fail_streaks = crate::scheduler::load_scheduled_job_fail_streaks(&state.storage);
    let list = state
        .storage
        .list_scheduled_jobs()?
        .into_iter()
        .filter(|j| {
            allowed_ids
                .as_ref()
                .map(|allow| {
                    schedule_allowed_for_principal_with_storage(
                        &state.storage,
                        &j.job_type,
                        &j.payload,
                        &principal,
                        allow,
                    )
                })
                .unwrap_or(true)
        })
        .map(|j| {
            let streak = fail_streaks.get(&j.id).copied().unwrap_or(0);
            attach_next_run(j, now_dt, streak)
        })
        .collect();
    Ok(Json(list))
}

#[derive(Debug, Deserialize)]
pub struct SaveScheduleReq {
    pub id: Option<String>,
    pub name: String,
    /// "broadcast" | "login_check" | "restriction_check"
    pub job_type: String,
    /// "once" | "daily"
    pub schedule_kind: String,
    #[serde(default)]
    pub run_at: String,
    #[serde(default)]
    pub daily_time: String,
    #[serde(default = "default_true_flag")]
    pub enabled: bool,
    pub payload: serde_json::Value,
}

fn default_true_flag() -> bool {
    true
}

/// 校验定时任务载荷合法性与上传素材沙箱边界，防止无效配置或越权路径潜入后台计划表。
pub(crate) fn validate_schedule_payload(
    uploads_dir: &std::path::Path,
    job_type: &str,
    payload: &serde_json::Value,
) -> AppResult<()> {
    let parse_hhmm = |raw: &str| -> bool {
        let s = raw.trim();
        let bytes = s.as_bytes();
        bytes.len() == 5
            && bytes[2] == b':'
            && bytes[0].is_ascii_digit()
            && bytes[1].is_ascii_digit()
            && bytes[3].is_ascii_digit()
            && bytes[4].is_ascii_digit()
            && chrono::NaiveTime::parse_from_str(s, "%H:%M").is_ok()
    };

    let ensure_non_blank_filter = |items: &[String], strip_hash: bool, label: &str| -> AppResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        let has_valid = items.iter().any(|s| {
            let t = if strip_hash {
                s.trim().trim_start_matches('#').trim()
            } else {
                s.trim()
            };
            !t.is_empty()
        });
        if !has_valid {
            return Err(AppError::bad_request(format!(
                "{label}不能全为空白或 # 符号（如需不限范围请传空数组 []）"
            )));
        }
        Ok(())
    };

    let ensure_optional_tag = |raw: &str, max_chars: usize, label: &str| -> AppResult<()> {
        if raw.is_empty() {
            return Ok(());
        }
        if raw.chars().any(|c| c.is_control()) {
            return Err(AppError::bad_request(format!("{label}不能包含换行或控制字符")));
        }
        let cleaned = raw.trim().trim_start_matches('#').trim();
        if !raw.trim().is_empty() && cleaned.is_empty() {
            return Err(AppError::bad_request(format!(
                "{label}不能仅包含空白或 # 符号（留空请传空字符串）"
            )));
        }
        if cleaned.chars().count() > max_chars {
            return Err(AppError::bad_request(format!(
                "{label}长度不能超过 {max_chars} 字符"
            )));
        }
        Ok(())
    };

    if let Some(jv) = payload.get("jitter_minutes").filter(|v| !v.is_null()) {
        match jv.as_u64() {
            Some(j) if j <= 180 => {}
            _ => {
                return Err(AppError::bad_request("定时任务随机抖动需为 0–180 的整数分钟"));
            }
        }
    }
    if let Some(wv) = payload.get("weekdays").filter(|v| !v.is_null()) {
        let Some(arr) = wv.as_array() else {
            return Err(AppError::bad_request("星期筛选格式无效，需为 1–7 的整数数组"));
        };
        if arr.len() > 7 {
            return Err(AppError::bad_request("星期筛选最多包含 7 个星期项"));
        }
        for item in arr {
            let valid = item
                .as_u64()
                .map(|d| (1..=7).contains(&d))
                .unwrap_or(false);
            if !valid {
                return Err(AppError::bad_request("星期筛选仅支持 1（周一）至 7（周日）"));
            }
        }
    }

    match job_type {
        "broadcast" => {
            let cfg: BroadcastTaskConfig = serde_json::from_value(payload.clone())
                .map_err(|e| AppError::bad_request(format!("定时群发配置格式无效: {e}")))?;
            if cfg.targets.is_empty() {
                return Err(AppError::bad_request("定时群发计划至少需要选择一个目标群组/频道"));
            }
            if cfg.targets.len() > 10_000 {
                return Err(AppError::bad_request("定时群发计划单次最多包含 10000 个发送目标"));
            }
            if !cfg
                .targets
                .iter()
                .all(|t| !t.account_id.trim().is_empty() && t.group_id != 0 && t.group_id != i64::MIN)
            {
                return Err(AppError::bad_request(
                    "定时群发计划中包含无效发送目标（账号 ID 不能为空且群组 ID 不能为 0）",
                ));
            }
            if cfg.alt_texts.len() > 50 {
                return Err(AppError::bad_request("定时群发轮播候选文案最多支持 50 条"));
            }
            crate::telegram::parser::validate_broadcast_content(&cfg.content, true)?;
            crate::config::validate_content_upload_paths(uploads_dir, &cfg.content)?;
            let max_alt_units = if cfg.content.kind == "photo" || cfg.content.kind == "document" {
                1024
            } else {
                4096
            };
            for (idx, txt) in cfg.alt_texts.iter().enumerate() {
                if txt.trim().encode_utf16().count() > max_alt_units {
                    return Err(AppError::bad_request(format!(
                        "定时群发第 {} 条轮播候选文案超过 {max_alt_units} 字符单位上限",
                        idx + 1
                    )));
                }
            }
            if !(1..=86_400).contains(&cfg.interval) {
                return Err(AppError::bad_request("定时群发间隔必须为 1–86400 秒"));
            }
            if let Some(mx) = cfg.interval_max {
                if mx < cfg.interval || mx > 86_400 {
                    return Err(AppError::bad_request("定时群发随机间隔上限必须不小于下限且不超过 86400 秒"));
                }
            }
            if cfg.rounds > 10_000 {
                return Err(AppError::bad_request("定时群发轮数上限为 10000 轮"));
            }
            if cfg.round_interval > 86_400 {
                return Err(AppError::bad_request("定时群发轮次等待间隔不能超过 86400 秒"));
            }
            if cfg.concurrency == 0 || cfg.concurrency > 5 {
                return Err(AppError::bad_request("定时群发账号并发数需在 1–5 之间"));
            }
            if cfg.auto_delete_after_secs > 86_400 {
                return Err(AppError::bad_request("定时群发自动自毁时间上限为 86400 秒"));
            }
            if cfg.daily_limit_per_account > 100_000 {
                return Err(AppError::bad_request("定时群发单号日上限不能超过 100000 条"));
            }
            ensure_optional_tag(&cfg.standby_tag, 40, "定时群发热备标签")?;
            let st = cfg.active_start.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let ed = cfg.active_end.as_deref().map(str::trim).filter(|s| !s.is_empty());
            if st.is_some() != ed.is_some() {
                return Err(AppError::bad_request("定时群发活跃时段需同时填写开始和结束时间"));
            }
            if let (Some(a), Some(b)) = (st, ed) {
                if !parse_hhmm(a) || !parse_hhmm(b) {
                    return Err(AppError::bad_request("定时群发活跃时段格式无效，需为 HH:MM"));
                }
            }
        }
        "warmup" => {
            let cfg: WarmupTaskConfig = serde_json::from_value(payload.clone())
                .map_err(|e| AppError::bad_request(format!("定时养号配置格式无效: {e}")))?;
            if cfg.account_ids.len() > 5_000 {
                return Err(AppError::bad_request("定时养号计划单次最多指定 5000 个账号"));
            }
            if cfg.account_tags.len() > 50 {
                return Err(AppError::bad_request("定时养号动态账号标签最多指定 50 个"));
            }
            ensure_non_blank_filter(&cfg.account_ids, false, "定时养号账号列表")?;
            ensure_non_blank_filter(&cfg.account_tags, true, "定时养号动态账号标签")?;
            if cfg.channel_links.len() > 500 {
                return Err(AppError::bad_request("定时养号公开频道列表最多支持 500 条"));
            }
            if cfg.channels_per_run > 50 {
                return Err(AppError::bad_request("定时养号单次抽样频道数上限为 50"));
            }
            if cfg.reaction_emojis.len() > 200 {
                return Err(AppError::bad_request("定时养号表情列表最多支持 200 项"));
            }
            if cfg.self_messages.len() > 500 || cfg.p2p_messages.len() > 500 {
                return Err(AppError::bad_request("定时养号备忘或互聊话术池最多支持 500 条"));
            }
            let has_channels = cfg
                .channel_links
                .iter()
                .any(|s| crate::tasks::workers::clean_channel_username(s).is_some());
            let effective_reaction = cfg.send_reactions && cfg.reaction_probability > 0;
            let has_channel_action = has_channels && (cfg.read_messages || effective_reaction);
            if !has_channel_action
                && !cfg.save_note_to_self
                && !cfg.browse_joined_groups
                && !cfg.enable_p2p_chat
            {
                if has_channels
                    && !cfg.read_messages
                    && cfg.send_reactions
                    && cfg.reaction_probability == 0
                {
                    return Err(AppError::bad_request(
                        "定时养号仅启用频道表情点赞时，点赞概率需大于 0%（否则全部频道均会跳过）",
                    ));
                }
                return Err(AppError::bad_request(
                    "定时养号计划请至少启用一项有效的养号动作（有效公开频道阅读/点赞、浏览已加群、收藏夹备忘或池内互聊）",
                ));
            }
            let valid_tag_count = cfg
                .account_tags
                .iter()
                .map(|t| t.trim().trim_start_matches('#').trim())
                .filter(|t| !t.is_empty())
                .count();
            let distinct_acc_count: std::collections::HashSet<&str> = cfg
                .account_ids
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if cfg.enable_p2p_chat
                && !has_channel_action
                && !cfg.save_note_to_self
                && !cfg.browse_joined_groups
                && valid_tag_count == 0
                && distinct_acc_count.len() < 2
            {
                return Err(AppError::bad_request(
                    "仅启用池内互聊养号且未按分组标签动态纳管时，至少需要勾选 2 个不同账号",
                ));
            }
            if cfg.action_interval_min > 3600
                || cfg.action_interval_max > 3600
                || cfg.action_interval_max < cfg.action_interval_min
            {
                return Err(AppError::bad_request("定时养号动作间隔范围无效（需 0–3600 秒且上限不小于下限）"));
            }
            if cfg.account_interval > 86_400 {
                return Err(AppError::bad_request("定时养号账号间隔不能超过 86400 秒"));
            }
            if cfg.concurrency == 0 || cfg.concurrency > 5 {
                return Err(AppError::bad_request("定时养号并发数需在 1–5 之间"));
            }
            if cfg.reaction_probability > 100 {
                return Err(AppError::bad_request("定时养号点赞概率需在 0–100 之间"));
            }
            if cfg.graduate_after_runs > 365 {
                return Err(AppError::bad_request("定时养号自动毕业次数上限为 365 次"));
            }
            ensure_optional_tag(&cfg.graduate_remove_tag, 32, "定时养号毕业移除标签")?;
            ensure_optional_tag(&cfg.graduate_add_tag, 32, "定时养号毕业晋升标签")?;
            if cfg.graduate_after_runs > 0 {
                let norm_rm = cfg
                    .graduate_remove_tag
                    .trim()
                    .trim_start_matches('#')
                    .trim();
                let norm_add = cfg
                    .graduate_add_tag
                    .trim()
                    .trim_start_matches('#')
                    .trim();
                if !norm_rm.is_empty() && norm_rm.eq_ignore_ascii_case(norm_add) {
                    return Err(AppError::bad_request(
                        "定时养号毕业移除标签与晋升标签不能相同（移除并晋升同一标签会形成无效自循环）",
                    ));
                }
            }
        }
        "login_check" | "restriction_check" | "sync_groups" => {
            if let Some(raw_ids) = payload.get("account_ids").filter(|v| !v.is_null()) {
                let Some(arr) = raw_ids.as_array() else {
                    return Err(AppError::bad_request("定时巡检 account_ids 必须为字符串数组"));
                };
                if arr.len() > 5_000 {
                    return Err(AppError::bad_request("定时巡检计划单次最多指定 5000 个账号"));
                }
                if arr.iter().any(|item| !item.is_string()) {
                    return Err(AppError::bad_request("定时巡检 account_ids 仅允许字符串元素"));
                }
                let raw_strs: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
                ensure_non_blank_filter(&raw_strs, false, "定时巡检账号列表")?;
            }
            if let Some(raw_tags) = payload.get("account_tags").filter(|v| !v.is_null()) {
                let Some(arr) = raw_tags.as_array() else {
                    return Err(AppError::bad_request("定时巡检 account_tags 必须为字符串数组"));
                };
                if arr.len() > 50 {
                    return Err(AppError::bad_request("定时巡检动态标签最多指定 50 个"));
                }
                if arr.iter().any(|item| !item.is_string()) {
                    return Err(AppError::bad_request("定时巡检 account_tags 仅允许字符串元素"));
                }
                let raw_strs: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
                ensure_non_blank_filter(&raw_strs, true, "定时巡检动态标签")?;
            }
            if let Some(iv_val) = payload.get("interval").filter(|v| !v.is_null()) {
                match iv_val.as_u64() {
                    Some(iv) if iv <= 86_400 => {}
                    _ => {
                        return Err(AppError::bad_request("定时巡检间隔需为 0–86400 的整数秒"));
                    }
                }
            }
            if let Some(cc_val) = payload.get("concurrency").filter(|v| !v.is_null()) {
                match cc_val.as_u64() {
                    Some(c) if (1..=5).contains(&c) => {}
                    _ => {
                        return Err(AppError::bad_request("定时巡检并发数需在 1–5 之间"));
                    }
                }
            }
        }
        "join_groups" => {
            let mut cfg: JoinGroupsTaskConfig = serde_json::from_value(payload.clone())
                .map_err(|e| AppError::bad_request(format!("定时加群配置格式无效: {e}")))?;
            if cfg.account_ids.len() > 5_000 {
                return Err(AppError::bad_request("定时加群计划单次最多指定 5000 个账号"));
            }
            if cfg.account_tags.len() > 50 {
                return Err(AppError::bad_request("定时加群动态账号标签最多指定 50 个"));
            }
            ensure_non_blank_filter(&cfg.account_ids, false, "定时加群账号列表")?;
            ensure_non_blank_filter(&cfg.account_tags, true, "定时加群动态账号标签")?;
            if cfg.targets.is_empty() {
                if let Some(raw_text) = payload.get("text").and_then(|v| v.as_str()) {
                    if raw_text.len() > 2 * 1024 * 1024 {
                        return Err(AppError::bad_request("定时加群链接文本不能超过 2 MB"));
                    }
                    cfg.targets = crate::telegram::parser::parse_group_targets(raw_text)?;
                }
            }
            if cfg.targets.is_empty() {
                return Err(AppError::bad_request("定时加群计划至少需要一个目标群组/频道链接"));
            }
            if cfg.targets.len() > 5_000 {
                return Err(AppError::bad_request("定时加群计划单次最多包含 5000 个目标链接"));
            }
            if cfg.group_interval > 86_400 {
                return Err(AppError::bad_request("定时加群单群间隔不能超过 86400 秒"));
            }
            if let Some(mx) = cfg.group_interval_max {
                if mx < cfg.group_interval || mx > 86_400 {
                    return Err(AppError::bad_request(
                        "定时加群随机间隔上限必须不小于下限且不超过 86400 秒",
                    ));
                }
            }
            if cfg.account_interval > 86_400 {
                return Err(AppError::bad_request("定时加群账号间隔不能超过 86400 秒"));
            }
            if cfg.daily_limit_per_account > 1000 {
                return Err(AppError::bad_request("定时加群单号日上限不能超过 1000 群"));
            }
            if cfg.concurrency == 0 || cfg.concurrency > 5 {
                return Err(AppError::bad_request("定时加群并发数需在 1–5 之间"));
            }
        }
        "proxy_check" => {
            if !payload.is_null() {
                let _: crate::tasks::workers::ProxyCheckTaskConfig =
                    serde_json::from_value(payload.clone())
                        .map_err(|e| AppError::bad_request(format!("代理池巡检配置格式无效: {e}")))?;
            }
        }
        "lead_followup" => {
            let pl: crate::scheduler::LeadFollowupSchedulePayload =
                serde_json::from_value(payload.clone())
                    .map_err(|e| AppError::bad_request(format!("定时沉默追单配置无效: {e}")))?;
            if pl.sender_account_ids.len() > 500 {
                return Err(AppError::bad_request("定时追单发送账号池最多指定 500 个账号"));
            }
            if pl.account_tags.len() > 50 {
                return Err(AppError::bad_request("定时追单动态账号标签最多指定 50 个"));
            }
            ensure_non_blank_filter(&pl.sender_account_ids, false, "定时追单发送账号列表")?;
            ensure_non_blank_filter(&pl.account_tags, true, "定时追单动态账号标签")?;
            if pl.alt_texts.len() > 50 {
                return Err(AppError::bad_request("定时追单候选变体文案最多支持 50 条"));
            }
            if pl.silent_hours == 0 || pl.silent_hours > 24 * 90 {
                return Err(AppError::bad_request("沉默时长阈值需在 1–2160 小时之间"));
            }
            if pl.max_followups > 100 {
                return Err(AppError::bad_request("最大追单次数上限为 100 次"));
            }
            if pl.max_leads_per_run == 0 || pl.max_leads_per_run > 1000 {
                return Err(AppError::bad_request("单次追单人数上限需在 1–1000 人之间"));
            }
            if pl.daily_limit_per_account > 5000 {
                return Err(AppError::bad_request("追单单号日上限不能超过 5000 条"));
            }
            if pl.min_intent_score > 100 {
                return Err(AppError::bad_request("追单最低意向分阈值需在 0–100 之间"));
            }
            if !matches!(
                pl.sort_by.trim().to_ascii_lowercase().as_str(),
                "" | "oldest" | "intent_desc"
            ) {
                return Err(AppError::bad_request(
                    "追单排序策略仅支持 oldest（最久未跟进优先）或 intent_desc（高意向分优先）",
                ));
            }
            ensure_optional_tag(&pl.tag_filter, 40, "定时追单线索标签筛选")?;
            ensure_optional_tag(&pl.standby_tag, 40, "定时追单热备标签")?;
            if pl.content.kind == "poll" {
                return Err(AppError::bad_request(
                    "沉默线索私信追单暂不支持原生投票，请选择文字/配图/附件/转发模式",
                ));
            }
            crate::telegram::parser::validate_broadcast_content(&pl.content, true)?;
            crate::config::validate_content_upload_paths(uploads_dir, &pl.content)?;
            let max_alt_units = if pl.content.kind == "photo" || pl.content.kind == "document" {
                1024
            } else {
                4096
            };
            for (idx, txt) in pl.alt_texts.iter().enumerate() {
                if txt.trim().encode_utf16().count() > max_alt_units {
                    return Err(AppError::bad_request(format!(
                        "定时追单第 {} 条候选变体文案超过 {max_alt_units} 字符单位上限",
                        idx + 1
                    )));
                }
            }
            if pl.followup_step_texts.len() > 10 {
                return Err(AppError::bad_request("多步递进追单话术最多配置 10 个阶段"));
            }
            for (idx, txt) in pl.followup_step_texts.iter().enumerate() {
                if txt.trim().encode_utf16().count() > max_alt_units {
                    return Err(AppError::bad_request(format!(
                        "第 {} 次追单话术超过 {max_alt_units} 字符单位上限",
                        idx + 1
                    )));
                }
            }
            if !(1..=3600).contains(&pl.interval) {
                return Err(AppError::bad_request("追单发送间隔需在 1–3600 秒之间"));
            }
            if let Some(mx) = pl.interval_max {
                if mx < pl.interval || mx > 3600 {
                    return Err(AppError::bad_request(
                        "追单随机间隔上限必须不小于下限且不超过 3600 秒",
                    ));
                }
            }
            let st = pl
                .active_start
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let ed = pl
                .active_end
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if st.is_some() != ed.is_some() {
                return Err(AppError::bad_request("定时追单活跃时段需同时填写开始和结束时间"));
            }
            if let (Some(a), Some(b)) = (st, ed) {
                if !parse_hhmm(a) || !parse_hhmm(b) {
                    return Err(AppError::bad_request("定时追单活跃时段格式无效，需为 HH:MM"));
                }
            }
        }
        "bot_broadcast" => {
            let pl: crate::scheduler::BotBroadcastSchedulePayload =
                serde_json::from_value(payload.clone())
                    .map_err(|e| AppError::bad_request(format!("定时 Bot 广播配置无效: {e}")))?;
            if pl.bot_ids.len() > 50 {
                return Err(AppError::bad_request("定时 Bot 广播最多指定 50 个 Bot"));
            }
            if pl.bot_tags.len() > 20 {
                return Err(AppError::bad_request("定时 Bot 广播最多指定 20 个分组标签"));
            }
            ensure_non_blank_filter(&pl.bot_ids, false, "定时 Bot 广播 Bot ID 列表")?;
            ensure_non_blank_filter(&pl.bot_tags, true, "定时 Bot 广播分组标签")?;
            let _ = crate::api::bots::validate_bot_broadcast_filters(
                &pl.scope,
                pl.tag_filter.as_deref(),
            )?;
            let pm = pl.parse_mode.trim().to_ascii_lowercase();
            if !pm.is_empty() && !matches!(pm.as_str(), "plain" | "markdown" | "markdownv2" | "html") {
                return Err(AppError::bad_request(
                    "定时 Bot 广播富文本解析模式无效（仅支持 plain / markdown / markdownv2 / html）",
                ));
            }
            crate::telegram::bot_ops::validate_bot_text_and_photo_url(
                &pl.text,
                pl.photo_url.as_deref(),
                "定时 Bot 广播请填写消息文案或配图 URL",
            )?;
            let clean_buttons =
                crate::telegram::bot_ops::validate_inline_buttons(&pl.inline_buttons)?;
            let _ = crate::telegram::bot_ops::validate_bot_keyboard_mode_for_batch(
                &pl.keyboard_mode,
                &clean_buttons,
            )?;
            if let Some(d) = pl.delay_ms {
                if !(50..=5000).contains(&d) {
                    return Err(AppError::bad_request("定时 Bot 广播发送间隔需在 50–5000 毫秒之间"));
                }
            }
            if let Some(cap) = pl.max_targets_per_bot {
                if !(1..=crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT).contains(&cap) {
                    return Err(AppError::bad_request(
                        "定时 Bot 广播单 Bot 目标上限需在 1–5000 之间",
                    ));
                }
            }
            if let Some(mins) = pl.auto_delete_after_mins {
                if mins > 1440 {
                    return Err(AppError::bad_request("定时 Bot 广播发后自毁时间不能超过 1440 分钟（24 小时）"));
                }
            }
            if let Some(ref cf) = pl.campaign_filter {
                if cf.chars().any(|c| c.is_control()) {
                    return Err(AppError::bad_request("定时 Bot 广播深链渠道筛选参数不能包含控制字符"));
                }
                if cf.trim().chars().count() > 64 {
                    return Err(AppError::bad_request("定时 Bot 广播深链渠道筛选参数不能超过 64 字符"));
                }
            }
            if let Some(ref tf) = pl.tag_filter {
                if tf.trim().chars().count() > 32 {
                    return Err(AppError::bad_request("定时 Bot 广播订阅者标签筛选参数不能超过 32 字符"));
                }
            }
            if let Some(ref eid) = pl.message_effect_id {
                let raw = eid.trim();
                if !raw.is_empty()
                    && crate::telegram::bot_ops::normalize_bot_message_effect_id(raw).is_empty()
                {
                    return Err(AppError::bad_request(
                        "定时 Bot 广播私聊动效 ID 无效（支持 fire / confetti / hearts / thumbs_up 或官方数字动效 ID）",
                    ));
                }
            }
        }
        "bot_sync" => {
            let pl: crate::scheduler::BotSyncSchedulePayload =
                serde_json::from_value(payload.clone())
                    .map_err(|e| AppError::bad_request(format!("定时 Bot 巡检配置无效: {e}")))?;
            if pl.bot_ids.len() > 50 {
                return Err(AppError::bad_request("定时 Bot 巡检最多指定 50 个 Bot"));
            }
            if pl.bot_tags.len() > 20 {
                return Err(AppError::bad_request("定时 Bot 巡检最多指定 20 个分组标签"));
            }
            ensure_non_blank_filter(&pl.bot_ids, false, "定时 Bot 巡检 Bot ID 列表")?;
            ensure_non_blank_filter(&pl.bot_tags, true, "定时 Bot 巡检分组标签")?;
        }
        _ => return Err(AppError::bad_request("不支持的定时任务类型")),
    }
    Ok(())
}

/// 判断编辑已有定时计划时是否需要清空历史 `last_run_at`，使新的排期生效且不误触发当日重复执行。
///
/// - 切换调度类型（`once <-> daily`）或修改单次计划执行时刻 `run_at` 时：始终重置；
/// - 编辑每日计划且修改了 `daily_time` 或 `jitter_minutes` 时：仅当新配置在今日的有效触发时刻严格晚于当前时间（`eff_hm > now_hm`）才重置，
///   既确保调晚后当日按新时刻准时补跑，又避免调早至已过时刻时在 20 秒内意外立即重跑。
pub(crate) fn should_reset_schedule_last_run(
    prev: &ScheduledJob,
    next_kind: &str,
    norm_run_at: &str,
    norm_daily_time: &str,
    next_payload: &serde_json::Value,
    now_dt: chrono::NaiveDateTime,
) -> bool {
    if prev.schedule_kind != next_kind {
        return true;
    }
    if next_kind != "daily" {
        return prev.run_at.trim().replace('T', " ") != norm_run_at;
    }
    let today_str = now_dt.format("%Y-%m-%d").to_string();
    if !prev.last_run_at.starts_with(&today_str) {
        return false;
    }
    let prev_jitter = prev
        .payload
        .get("jitter_minutes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min(180) as u32;
    let next_jitter = next_payload
        .get("jitter_minutes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min(180) as u32;
    let time_or_jitter_changed =
        prev.daily_time.trim() != norm_daily_time || prev_jitter != next_jitter;
    if !time_or_jitter_changed {
        return false;
    }
    let eff_hm = crate::scheduler::effective_daily_trigger_hm(
        &prev.id,
        norm_daily_time,
        &today_str,
        next_jitter,
    )
    .unwrap_or_else(|| norm_daily_time.to_string());
    let now_hm = now_dt.format("%H:%M").to_string();
    eff_hm > now_hm
}

pub async fn save_schedule(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveScheduleReq>,
) -> AppResult<Json<ScheduledJobView>> {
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
        return Err(AppError::bad_request("请填写定时任务名称"));
    }
    validate_schedule_payload(&state.config.uploads_dir(), &req.job_type, &req.payload)?;
    if principal.is_account_scoped() {
        let allowed_ids = allowed_account_ids_for_principal(&state, &principal)?;
        if !schedule_allowed_for_principal_with_storage(
            &state.storage,
            &req.job_type,
            &req.payload,
            &principal,
            &allowed_ids,
        ) {
            return Err(AppError::forbidden(format!(
                "账号标签隔离模式下仅允许为授权标签 [{}] 下的账号/Bot或标签创建定时计划（禁止全局通配与代理池巡检）",
                principal.allowed_tags.join(" / ")
            )));
        }
    }
    let (norm_run_at, norm_daily_time) = match req.schedule_kind.as_str() {
        "once" => {
            let norm = req.run_at.trim().replace('T', " ");
            let formatted = if let Ok(dt) =
                chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%d %H:%M:%S")
            {
                dt.format("%Y-%m-%d %H:%M:%S").to_string()
            } else if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%d %H:%M") {
                dt.format("%Y-%m-%d %H:%M").to_string()
            } else {
                return Err(AppError::bad_request(
                    "单次定时时间格式无效，请使用 YYYY-MM-DD HH:MM",
                ));
            };
            (formatted, String::new())
        }
        "daily" => {
            let parsed_time = chrono::NaiveTime::parse_from_str(req.daily_time.trim(), "%H:%M")
                .map_err(|_| AppError::bad_request("每日定时时间格式无效，请使用 HH:MM"))?;
            (String::new(), parsed_time.format("%H:%M").to_string())
        }
        _ => return Err(AppError::bad_request("调度类型仅支持 once 或 daily")),
    };

    let now = now_str();
    let explicit_id: Option<String> = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(128).collect());
    // 编辑既有定时计划时严格透传存储错误（严禁 .ok() fail-open 绕过跨组覆盖保护），并保留原创建时间及最近执行记录；新增时校验总条数上限
    const MAX_SCHEDULED_JOBS: usize = 500;
    let existing = if let Some(ref eid) = explicit_id {
        state.storage.get_scheduled_job(eid)?
    } else {
        None
    };
    if existing.is_none() && state.storage.list_scheduled_jobs()?.len() >= MAX_SCHEDULED_JOBS {
        return Err(AppError::bad_request(format!(
            "定时计划数量已达上限（最多 {MAX_SCHEDULED_JOBS} 条），请先清理闲置计划后再新增"
        )));
    }
    let job_id = explicit_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let Some(ref prev) = existing {
        if principal.is_account_scoped() {
            let allowed_ids = allowed_account_ids_for_principal(&state, &principal)?;
            if !schedule_allowed_for_principal_with_storage(
                &state.storage,
                &prev.job_type,
                &prev.payload,
                &principal,
                &allowed_ids,
            ) {
                return Err(AppError::forbidden("无权修改其他分组的定时计划"));
            }
        }
    }
    // 保留每日计划原 last_run_at 以防当日重命名后重复触发；
    // 若切换调度类型、改单次时刻，或将已跑过的每日计划调整到今天更晚的新时刻，则重置 last_run_at 使新排期生效。
    let now_dt = chrono::Local::now().naive_local();
    let (created_at, last_run_at, last_status) = match existing {
        Some(prev) => {
            let should_reset_run = should_reset_schedule_last_run(
                &prev,
                &req.schedule_kind,
                &norm_run_at,
                &norm_daily_time,
                &req.payload,
                now_dt,
            );
            let next_last_run = if should_reset_run {
                String::new()
            } else {
                prev.last_run_at
            };
            (prev.created_at, next_last_run, prev.last_status)
        }
        None => (now.clone(), String::new(), String::new()),
    };
    let job = ScheduledJob {
        id: job_id,
        name: clean_name,
        job_type: req.job_type,
        schedule_kind: req.schedule_kind,
        run_at: norm_run_at,
        daily_time: norm_daily_time,
        enabled: req.enabled,
        payload: req.payload,
        last_run_at,
        last_status,
        created_at,
        updated_at: now,
    };
    state.storage.upsert_scheduled_job(&job)?;
    crate::scheduler::clear_scheduled_job_fail_streak(&state.storage, &job.id);
    state.tasks.append_audit_log(
        "-",
        "保存定时计划",
        "成功",
        &format!("{}（{} / {}）", job.name, job.job_type, job.schedule_kind),
        &principal.username,
    );
    Ok(Json(attach_next_run(
        job,
        chrono::Local::now().naive_local(),
        0,
    )))
}

#[derive(Debug, Deserialize)]
pub struct ToggleScheduleReq {
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
pub struct BatchToggleSchedulesReq {
    pub enabled: bool,
    /// 可选指定定时计划 ID 列表；留空时按当前主体授权范围切换全部定时计划
    #[serde(default)]
    pub ids: Vec<String>,
}

/// 批量暂停或启用定时计划（支持维护窗口一键全部暂停/恢复；标签隔离主体仅操作自身授权范围内的计划）。
pub async fn batch_toggle_schedules(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchToggleSchedulesReq>,
) -> AppResult<Json<serde_json::Value>> {
    let raw_non_empty = !req.ids.is_empty();
    if req.ids.len() > 500 {
        return Err(AppError::bad_request("单次最多批量切换 500 条定时计划"));
    }
    let explicit_ids: std::collections::HashSet<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_non_empty && explicit_ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的定时计划 ID"));
    }

    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let enabled = req.enabled;
    let (updated, skipped_unchanged) =
        tokio::task::spawn_blocking(move || -> AppResult<(usize, usize)> {
            let allowed_ids = if principal_for_blocking.is_account_scoped() {
                Some(
                    storage
                        .list_accounts()?
                        .into_iter()
                        .filter(|a| principal_for_blocking.allows_account(a))
                        .map(|a| a.id)
                        .collect::<std::collections::HashSet<String>>(),
                )
            } else {
                None
            };
            let all_jobs = storage.list_scheduled_jobs()?;
            let mut targets: Vec<ScheduledJob> = Vec::new();
            for job in all_jobs {
                if !explicit_ids.is_empty() && !explicit_ids.contains(&job.id) {
                    continue;
                }
                if let Some(ref allow) = allowed_ids {
                    if !schedule_allowed_for_principal_with_storage(
                        &storage,
                        &job.job_type,
                        &job.payload,
                        &principal_for_blocking,
                        allow,
                    ) {
                        if !explicit_ids.is_empty() {
                            return Err(AppError::forbidden("无权批量启停其他分组的定时计划"));
                        }
                        continue;
                    }
                }
                targets.push(job);
            }

            let now = now_str();
            let mut updated = 0usize;
            let mut skipped_unchanged = 0usize;
            for job in targets {
                if job.enabled == enabled {
                    skipped_unchanged += 1;
                    continue;
                }
                if storage.set_scheduled_job_enabled(&job.id, enabled, &now)? {
                    if enabled {
                        crate::scheduler::clear_scheduled_job_fail_streak(&storage, &job.id);
                    }
                    updated += 1;
                }
            }
            Ok((updated, skipped_unchanged))
        })
        .await
        .map_err(|e| AppError::internal(format!("批量启停定时计划线程异常: {e}")))??;

    if updated > 0 {
        state.tasks.append_audit_log(
            "-",
            if enabled {
                "批量启用定时计划"
            } else {
                "批量暂停定时计划"
            },
            "成功",
            &format!(
                "已{} {} 条定时计划（无需变更 {} 条）",
                if enabled { "启用" } else { "暂停" },
                updated,
                skipped_unchanged
            ),
            &principal.username,
        );
    }

    Ok(Json(json!({
        "updated": updated,
        "skipped_unchanged": skipped_unchanged,
        "enabled": enabled,
    })))
}

pub async fn toggle_schedule(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<ToggleScheduleReq>,
) -> AppResult<Json<ScheduledJobView>> {
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let enabled = req.enabled;
    let job = tokio::task::spawn_blocking(move || -> AppResult<ScheduledJob> {
        let existing = storage
            .get_scheduled_job(&id)?
            .ok_or_else(|| AppError::not_found("定时任务不存在"))?;
        if principal_for_blocking.is_account_scoped() {
            let allowed_ids: std::collections::HashSet<String> = storage
                .list_accounts()?
                .into_iter()
                .filter(|a| principal_for_blocking.allows_account(a))
                .map(|a| a.id)
                .collect();
            if !schedule_allowed_for_principal_with_storage(
                &storage,
                &existing.job_type,
                &existing.payload,
                &principal_for_blocking,
                &allowed_ids,
            ) {
                return Err(AppError::forbidden("无权启停其他分组的定时计划"));
            }
        }
        let now = now_str();
        if !storage.set_scheduled_job_enabled(&id, enabled, &now)? {
            return Err(AppError::not_found("定时任务不存在"));
        }
        storage
            .get_scheduled_job(&id)?
            .ok_or_else(|| AppError::not_found("定时任务不存在"))
    })
    .await
    .map_err(|e| AppError::internal(format!("启停定时计划线程异常: {e}")))??;
    if job.enabled {
        crate::scheduler::clear_scheduled_job_fail_streak(&state.storage, &job.id);
    }
    let streak = if job.enabled {
        0
    } else {
        crate::scheduler::load_scheduled_job_fail_streaks(&state.storage)
            .get(&job.id)
            .copied()
            .unwrap_or(0)
    };
    state.tasks.append_audit_log(
        "-",
        "启停定时计划",
        "成功",
        &format!(
            "「{}」-> {}",
            job.name,
            if job.enabled { "启用" } else { "停用" }
        ),
        &principal.username,
    );
    Ok(Json(attach_next_run(
        job,
        chrono::Local::now().naive_local(),
        streak,
    )))
}

pub async fn delete_schedule(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = state.storage.get_scheduled_job(&id)?;
    if let Some(ref job) = existing {
        if principal.is_account_scoped() {
            let allowed_ids = allowed_account_ids_for_principal(&state, &principal)?;
            if !schedule_allowed_for_principal_with_storage(
                &state.storage,
                &job.job_type,
                &job.payload,
                &principal,
                &allowed_ids,
            ) {
                return Err(AppError::forbidden("无权删除其他分组的定时计划"));
            }
        }
    }
    let ok = state.storage.delete_scheduled_job(&id)?;
    if !ok {
        return Err(AppError::not_found("定时任务不存在"));
    }
    crate::scheduler::prune_scheduled_job_fail_streaks(&state.storage, &[id]);
    if let Some(job) = existing {
        state.tasks.append_audit_log(
            "-",
            "删除定时计划",
            "成功",
            &job.name,
            &principal.username,
        );
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeleteSchedulesReq {
    pub ids: Vec<String>,
}

/// 批量删除勾选的定时计划（单次上限 500 条；标签隔离模式下先原子校验全部目标计划归属权限再执行删除）。
pub async fn batch_delete_schedules(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchDeleteSchedulesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.ids.len() > 500 {
        return Err(AppError::bad_request("单次批量删除最多支持 500 条定时计划"));
    }
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect();
    if ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要删除的定时计划"));
    }

    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let deleted = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let allowed_ids = if principal_for_blocking.is_account_scoped() {
            Some(
                storage
                    .list_accounts()?
                    .into_iter()
                    .filter(|a| principal_for_blocking.allows_account(a))
                    .map(|a| a.id)
                    .collect::<std::collections::HashSet<String>>(),
            )
        } else {
            None
        };
        let id_set: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        let all_jobs = storage.list_scheduled_jobs()?;
        let mut to_delete = Vec::new();
        for job in all_jobs {
            if !id_set.contains(job.id.as_str()) {
                continue;
            }
            if let Some(ref allow) = allowed_ids {
                if !schedule_allowed_for_principal_with_storage(
                    &storage,
                    &job.job_type,
                    &job.payload,
                    &principal_for_blocking,
                    allow,
                ) {
                    return Err(AppError::forbidden("无权批量删除其他分组或全局类型的定时计划"));
                }
            }
            to_delete.push(job.id);
        }
        let mut count = 0usize;
        let mut deleted_ids = Vec::new();
        for jid in to_delete {
            if storage.delete_scheduled_job(&jid)? {
                count += 1;
                deleted_ids.push(jid);
            }
        }
        crate::scheduler::prune_scheduled_job_fail_streaks(&storage, &deleted_ids);
        Ok(count)
    })
    .await
    .map_err(|e| AppError::internal(format!("批量删除定时计划线程异常: {e}")))??;

    if deleted > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量删除定时计划",
            "成功",
            &format!("已批量删除 {deleted} 条定时计划"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

pub async fn run_schedule_now(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let job = state
        .storage
        .get_scheduled_job(&id)?
        .ok_or_else(|| AppError::not_found("定时任务不存在"))?;
    if principal.is_account_scoped() {
        let allowed_ids = allowed_account_ids_for_principal(&state, &principal)?;
        if !schedule_allowed_for_principal_with_storage(
            &state.storage,
            &job.job_type,
            &job.payload,
            &principal,
            &allowed_ids,
        ) {
            return Err(AppError::forbidden("无权手动试跑其他分组的定时计划"));
        }
    }
    let storage_for_run = state.storage.clone();
    let tasks_for_run = state.tasks.clone();
    let job_for_run = job.clone();
    let run_res = tokio::task::spawn_blocking(move || {
        execute_scheduled_job(&job_for_run, &storage_for_run, &tasks_for_run, true)
    })
    .await
    .map_err(|e| AppError::internal(format!("手动试跑定时计划线程异常: {e}")))?;
    match run_res {
        Ok(msg) => {
            state.tasks.append_audit_log(
                "-",
                "手动试跑定时计划",
                "成功",
                &format!("{} → {msg}", job.name),
                &principal.username,
            );
            Ok(Json(json!({ "ok": true, "message": msg })))
        }
        Err(msg) => Err(AppError::bad_request(msg)),
    }
}

// ---------- Notifications Test, Cache Maintenance & Full Backup ----------

