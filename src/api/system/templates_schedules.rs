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
use crate::tasks::workers::{BroadcastTaskConfig, WarmupTaskConfig};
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

pub async fn save_template(
    State(state): State<AppState>,
    Json(req): Json<SaveTemplateReq>,
) -> AppResult<Json<MessageTemplate>> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写模板名称"));
    }
    if req.content.trim().is_empty() {
        return Err(AppError::bad_request("请填写模板文案内容"));
    }
    let category = match req.category.as_str() {
        "broadcast" | "direct" | "all" => req.category.clone(),
        _ => "all".to_string(),
    };
    let now = now_str();
    let tpl_id = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    // 编辑已有模板时保留原创建时间
    let created_at = state
        .storage
        .list_templates()
        .ok()
        .and_then(|list| list.into_iter().find(|t| t.id == tpl_id))
        .map(|t| t.created_at)
        .unwrap_or_else(|| now.clone());
    let tpl = MessageTemplate {
        id: tpl_id,
        name: name.chars().take(80).collect(),
        category,
        content: req.content,
        created_at,
        updated_at: now,
    };
    state.storage.upsert_template(&tpl)?;
    Ok(Json(tpl))
}

pub async fn delete_template(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let ok = state.storage.delete_template(&id)?;
    if !ok {
        return Err(AppError::not_found("模板不存在"));
    }
    Ok(Json(json!({ "ok": true })))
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
    let n = req.count.clamp(1, 5);
    let samples: Vec<String> = (0..n).map(|_| render_spintax(&req.text)).collect();
    Ok(Json(json!({ "samples": samples })))
}

// ---------- Target Presets (Reusable Broadcast Target Groups) ----------

pub async fn list_presets(State(state): State<AppState>) -> AppResult<Json<Vec<TargetPreset>>> {
    Ok(Json(state.storage.list_target_presets()?))
}

#[derive(Debug, Deserialize)]
pub struct SavePresetReq {
    pub id: Option<String>,
    pub name: String,
    pub targets: Vec<BroadcastTarget>,
}

pub async fn save_preset(
    State(state): State<AppState>,
    Json(req): Json<SavePresetReq>,
) -> AppResult<Json<TargetPreset>> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写目标组方案名称"));
    }
    if req.targets.is_empty() {
        return Err(AppError::bad_request("请至少选择一个目标群组/频道"));
    }
    let now = now_str();
    let preset_id = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    // 编辑已有目标预设时保留原创建时间
    let created_at = state
        .storage
        .list_target_presets()
        .ok()
        .and_then(|list| list.into_iter().find(|p| p.id == preset_id))
        .map(|p| p.created_at)
        .unwrap_or_else(|| now.clone());
    let preset = TargetPreset {
        id: preset_id,
        name: name.chars().take(80).collect(),
        targets: req.targets,
        created_at,
        updated_at: now,
    };
    state.storage.upsert_target_preset(&preset)?;
    Ok(Json(preset))
}

pub async fn delete_preset(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let ok = state.storage.delete_target_preset(&id)?;
    if !ok {
        return Err(AppError::not_found("目标组方案不存在"));
    }
    Ok(Json(json!({ "ok": true })))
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
    if req.group_ids.is_empty() && req.group_titles.is_empty() {
        return Err(AppError::bad_request("请指定要清理的死群 ID 或名称"));
    }
    let presets = state.storage.list_target_presets()?;
    let mut updated_presets = 0usize;
    let mut removed_targets = 0usize;
    let now = now_str();
    for mut p in presets {
        let before = p.targets.len();
        p.targets.retain(|t| {
            let match_id = req.group_ids.contains(&t.group_id);
            let match_title = req
                .group_titles
                .iter()
                .any(|title| title.trim().eq_ignore_ascii_case(t.group_title.trim()));
            !(match_id || match_title)
        });
        let diff = before.saturating_sub(p.targets.len());
        if diff > 0 {
            p.updated_at = now.clone();
            state.storage.upsert_target_preset(&p)?;
            updated_presets += 1;
            removed_targets += diff;
        }
    }
    if removed_targets > 0 {
        state.tasks.append_audit_log(
            "-",
            "清理预设死群",
            "成功",
            &format!("更新 {updated_presets} 个目标预设，移除 {removed_targets} 条失效群组"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "updated_presets": updated_presets,
        "removed_targets": removed_targets,
    })))
}

// ---------- Scheduled Jobs (Once / Daily Unattended Automation) ----------

pub async fn list_schedules(State(state): State<AppState>) -> AppResult<Json<Vec<ScheduledJob>>> {
    Ok(Json(state.storage.list_scheduled_jobs()?))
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
        let mut parts = raw.trim().split(':');
        let Some(h) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
            return false;
        };
        let Some(m) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
            return false;
        };
        parts.next().is_none() && h <= 23 && m <= 59
    };

    match job_type {
        "broadcast" => {
            let cfg: BroadcastTaskConfig = serde_json::from_value(payload.clone())
                .map_err(|e| AppError::bad_request(format!("定时群发配置格式无效: {e}")))?;
            if cfg.targets.is_empty() {
                return Err(AppError::bad_request("定时群发计划至少需要选择一个目标群组/频道"));
            }
            crate::telegram::parser::validate_broadcast_content(&cfg.content, true)?;
            crate::config::validate_content_upload_paths(uploads_dir, &cfg.content)?;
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
            let has_channels = cfg.channel_links.iter().any(|s| !s.trim().is_empty());
            if !has_channels && !cfg.save_note_to_self {
                return Err(AppError::bad_request(
                    "定时养号计划请至少填写一个公开频道，或启用收藏夹保活",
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
        }
        "login_check" | "restriction_check" => {
            if let Some(iv) = payload.get("interval").and_then(|v| v.as_u64()) {
                if iv > 86_400 {
                    return Err(AppError::bad_request("定时体检间隔不能超过 86400 秒"));
                }
            }
        }
        _ => return Err(AppError::bad_request("不支持的定时任务类型")),
    }
    Ok(())
}

pub async fn save_schedule(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveScheduleReq>,
) -> AppResult<Json<ScheduledJob>> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写定时任务名称"));
    }
    validate_schedule_payload(&state.config.uploads_dir(), &req.job_type, &req.payload)?;
    match req.schedule_kind.as_str() {
        "once" => {
            let norm = req.run_at.trim().replace('T', " ");
            if chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%d %H:%M")
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%d %H:%M:%S"))
                .is_err()
            {
                return Err(AppError::bad_request(
                    "单次定时时间格式无效，请使用 YYYY-MM-DD HH:MM",
                ));
            }
        }
        "daily" => {
            if chrono::NaiveTime::parse_from_str(req.daily_time.trim(), "%H:%M").is_err() {
                return Err(AppError::bad_request("每日定时时间格式无效，请使用 HH:MM"));
            }
        }
        _ => return Err(AppError::bad_request("调度类型仅支持 once 或 daily")),
    }

    let now = now_str();
    let job_id = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    // 编辑既有定时计划时保留原创建时间及最近执行记录，避免修改每日计划名称后当天重复触发
    let existing = state.storage.get_scheduled_job(&job_id).ok().flatten();
    let (created_at, last_run_at, last_status) = match existing {
        Some(prev) => (prev.created_at, prev.last_run_at, prev.last_status),
        None => (now.clone(), String::new(), String::new()),
    };
    let job = ScheduledJob {
        id: job_id,
        name: name.chars().take(80).collect(),
        job_type: req.job_type,
        schedule_kind: req.schedule_kind,
        run_at: req.run_at.trim().replace('T', " "),
        daily_time: req.daily_time.trim().to_string(),
        enabled: req.enabled,
        payload: req.payload,
        last_run_at,
        last_status,
        created_at,
        updated_at: now,
    };
    state.storage.upsert_scheduled_job(&job)?;
    state.tasks.append_audit_log(
        "-",
        "保存定时计划",
        "成功",
        &format!("{}（{} / {}）", job.name, job.job_type, job.schedule_kind),
        &principal.username,
    );
    Ok(Json(job))
}

#[derive(Debug, Deserialize)]
pub struct ToggleScheduleReq {
    pub enabled: bool,
}

pub async fn toggle_schedule(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ToggleScheduleReq>,
) -> AppResult<Json<ScheduledJob>> {
    let mut job = state
        .storage
        .get_scheduled_job(&id)?
        .ok_or_else(|| AppError::not_found("定时任务不存在"))?;
    job.enabled = req.enabled;
    job.updated_at = now_str();
    state.storage.upsert_scheduled_job(&job)?;
    Ok(Json(job))
}

pub async fn delete_schedule(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = state.storage.get_scheduled_job(&id)?;
    let ok = state.storage.delete_scheduled_job(&id)?;
    if !ok {
        return Err(AppError::not_found("定时任务不存在"));
    }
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

pub async fn run_schedule_now(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let job = state
        .storage
        .get_scheduled_job(&id)?
        .ok_or_else(|| AppError::not_found("定时任务不存在"))?;
    match execute_scheduled_job(&job, &state.storage, &state.tasks, true) {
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

