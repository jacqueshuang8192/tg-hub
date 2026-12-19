//! 系统总览、任务生命周期控制与运维配置 HTTP API 模块。
//!
//! - [`mod.rs`](self)：控制台首页聚合统计、任务列表/明细/改名/停止/续跑/克隆/重跑失败/批量清理
//! - [`settings_db`]：全局运行设置、代理连通性测试、通知测试、MySQL 连通测试与 SQLite 迁移
//! - [`templates_schedules`]：话术模板 CRUD + Spintax 预览、目标群组预设方案、定时任务管理与立即试跑
//! - [`logs_backup`]：操作日志多维查询/导出、磁盘缓存统计与清理、ZIP 备份导出与跨库恢复

pub mod kb_apikeys;
pub mod logs_backup;
pub mod proxies;
pub mod settings_db;
pub mod templates_schedules;
pub mod users;

pub use kb_apikeys::{
    create_api_key, delete_api_key, delete_kb, list_api_keys, list_kb, save_kb, test_kb,
    toggle_api_key,
};

pub use logs_backup::{
    clean_storage, clear_logs, delete_local_backup, download_backup_zip, download_local_backup,
    export_logs, export_logs_csv, get_storage_stats, list_local_backups, list_logs,
    restore_backup_zip, restore_local_backup, run_local_backup,
};
pub use proxies::{
    assign_proxies_from_pool, delete_proxy, import_proxies, list_proxies, replace_failed_proxies,
    test_proxies,
};
pub use settings_db::{
    get_settings, list_event_webhook_logs, migrate_from_sqlite_handler, replay_event_webhook_log,
    save_settings, send_daily_digest_handler, test_event_webhook_handler, test_mysql_handler,
    test_notification, test_proxy_handler, test_translate_handler,
};
pub use templates_schedules::{
    clean_dead_groups_from_presets, delete_preset, delete_schedule, delete_template,
    generate_ai_variants, leave_dead_groups, list_presets, list_schedules, list_templates,
    preview_spintax, run_schedule_now, save_preset, save_schedule, save_template, toggle_schedule,
};
pub use users::{create_user, delete_user, list_users, update_user};

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::{AuthPrincipal, is_using_default_password};
use crate::error::{AppError, AppResult};
use crate::models::{TaskItemRecord, TaskKind, TaskRecord};

#[derive(Debug, Deserialize)]
pub struct DashboardQuery {
    pub days: Option<usize>,
}

/// 汇总控制台首页指标（账号数、运行中任务、7/14/30 日趋势、分类统计、标签健康度、今日私信配额与智能死群诊断）。
///
/// 全量数据库查询、日志聚合与死群扫描均卸载至 `spawn_blocking` 线程池执行，避免阻塞 Tokio 异步事件循环。
pub async fn dashboard_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<DashboardQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let days = q.days.unwrap_or(7).clamp(7, 30);
    let running_count = state.tasks.running_ids().len();
    let storage = state.storage.clone();
    let cfg = state.config.clone();
    let is_support = principal.role == "support";
    let principal_for_dash = principal.clone();

    let payload = tokio::task::spawn_blocking(move || -> AppResult<serde_json::Value> {
        let accounts: Vec<crate::models::AccountRecord> = storage
            .list_accounts()?
            .into_iter()
            .filter(|a| principal_for_dash.allows_account(a))
            .collect();
        let tasks = if is_support {
            storage.list_tasks(Some(&[TaskKind::AutoReply]))?
        } else {
            storage.list_tasks(None)?
        };
        let presets = if is_support {
            Vec::new()
        } else {
            storage.list_target_presets().unwrap_or_default()
        };
        let (dedup_sent, dedup_pending) = storage.dedup_stats()?;
        let mut analytics = storage.compute_dashboard_analytics(days, &accounts, &presets)?;
        if is_support {
            analytics.dead_groups.clear();
        }
        let scheduled_jobs = storage.list_scheduled_jobs().unwrap_or_default();
        let active_schedules = scheduled_jobs.iter().filter(|j| j.enabled).count();
        let auto_reply_rules = storage.list_auto_reply_rules().unwrap_or_default();
        let active_auto_reply_rules = auto_reply_rules.iter().filter(|r| r.enabled).count();

        let valid_accounts = accounts.iter().filter(|a| a.status == "可用").count();
        let restricted_accounts = accounts
            .iter()
            .filter(|a| a.restriction_status == "双向受限" || a.restriction_status == "永久受限")
            .count();
        let interrupted_tasks = tasks
            .iter()
            .filter(|t| t.status == "已中断，待继续" || t.status == "已停止")
            .count();

        let has_local_sqlite = !is_support
            && (cfg.db_path().is_file()
                || cfg.dedup_db_path().is_file()
                || cfg.logs_path().is_file());

        let lead_funnel = if is_support {
            None
        } else {
            storage.lead_funnel_stats().ok()
        };
        let proxy_pool_summary = if is_support {
            None
        } else {
            let list = storage.list_proxy_pool().unwrap_or_default();
            let ok = list.iter().filter(|p| p.status == "ok").count();
            let failed = list.iter().filter(|p| p.status == "failed").count();
            let untested = list.len().saturating_sub(ok + failed);
            Some(json!({
                "total": list.len(),
                "ok": ok,
                "failed": failed,
                "untested": untested,
            }))
        };

        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "days": days,
            "accounts_total": accounts.len(),
            "accounts_valid": valid_accounts,
            "accounts_restricted": restricted_accounts,
            "tasks_total": tasks.len(),
            "tasks_running": running_count,
            "tasks_recoverable": interrupted_tasks,
            "schedules_active": active_schedules,
            "auto_reply_rules_active": active_auto_reply_rules,
            "dedup_sent": dedup_sent,
            "dedup_pending": dedup_pending,
            "daily_stats": analytics.daily_stats,
            "account_stats": analytics.account_stats,
            "op_breakdown": analytics.op_breakdown,
            "tag_health": analytics.tag_health,
            "today_direct_by_account": analytics.today_direct_by_account,
            "today_quotas": analytics.today_quotas,
            "dead_groups": analytics.dead_groups,
            "source_roi": if is_support { Vec::new() } else { analytics.source_roi },
            "operator_workload": analytics.operator_workload,
            "failure_reasons": if is_support { Vec::new() } else { analytics.failure_reasons },
            "proxy_overloads": if is_support { Vec::new() } else { analytics.proxy_overloads },
            "lead_funnel": lead_funnel,
            "proxy_pool_summary": proxy_pool_summary,
            "data_dir": if is_support { String::new() } else { cfg.data_dir.to_string_lossy().to_string() },
            "db_backend": if storage.is_mysql() { "mysql" } else { "sqlite" },
            "db_label": if is_support { String::new() } else { cfg.db_backend_label() },
            "has_local_sqlite": has_local_sqlite,
            "is_default_password": !is_support && is_using_default_password(&cfg, &storage),
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("首页统计汇总线程异常: {e}")))??;

    Ok(Json(payload))
}

#[derive(Debug, Deserialize)]
pub struct ListTasksQuery {
    pub kind: Option<String>,
}

pub async fn list_tasks(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<ListTasksQuery>,
) -> AppResult<Json<Vec<TaskRecord>>> {
    // 仅客服角色只返回私聊自动回复任务，禁止读取群发/私发/养号等任务配置与目标名单
    let filter: Option<Vec<TaskKind>> = if principal.role == "support" {
        Some(vec![TaskKind::AutoReply])
    } else {
        q.kind.as_deref().map(|raw| {
            raw.split(',')
                .filter_map(|s| TaskKind::from_str(s.trim()))
                .collect()
        })
    };
    let tasks = state.storage.list_tasks(filter.as_deref())?;
    Ok(Json(tasks))
}

pub async fn get_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<TaskRecord>> {
    let task = state
        .storage
        .get_task(&id)?
        .ok_or_else(|| AppError::not_found("任务不存在"))?;
    ensure_task_mutation_allowed(&principal.role, task.kind)?;
    Ok(Json(task))
}

pub async fn get_task_items(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<TaskItemRecord>>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    Ok(Json(state.storage.list_task_items(&id)?))
}

#[derive(Debug, Deserialize)]
pub struct RenameTaskReq {
    pub name: String,
}

/// 资源级 RBAC 校验：`support`（仅客服）角色仅允许启停/改名/删除「私聊自动回复」任务，禁止改动群发/单发/养号等任务。
pub(crate) fn ensure_task_mutation_allowed(
    role: &str,
    kind: TaskKind,
) -> AppResult<()> {
    if role == "support" && kind != TaskKind::AutoReply {
        return Err(AppError::forbidden(
            "仅客服角色只能管理「私聊自动回复」任务，无权操作此类型任务",
        ));
    }
    Ok(())
}

fn ensure_task_id_allowed(state: &AppState, principal: &AuthPrincipal, id: &str) -> AppResult<()> {
    if principal.role != "support" {
        return Ok(());
    }
    let task = state
        .storage
        .get_task(id)?
        .ok_or_else(|| AppError::not_found("任务不存在"))?;
    ensure_task_mutation_allowed(&principal.role, task.kind)
}

pub async fn rename_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<RenameTaskReq>,
) -> AppResult<Json<TaskRecord>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    Ok(Json(state.tasks.rename_task(&id, &req.name)?))
}

pub async fn stop_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    let stopped = state.tasks.stop_task(&id)?;
    Ok(Json(json!({ "stopped": stopped })))
}

pub async fn resume_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<TaskRecord>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    Ok(Json(state.tasks.resume_task(&id)?))
}

pub async fn clone_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<TaskRecord>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    Ok(Json(state.tasks.clone_task(&id)?))
}

pub async fn retry_failed_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<TaskRecord>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    Ok(Json(state.tasks.retry_failed_task(&id)?))
}

pub async fn delete_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    state.tasks.delete_task(&id)?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn stop_all_tasks(State(state): State<AppState>) -> AppResult<Json<serde_json::Value>> {
    let count = state.tasks.stop_all();
    Ok(Json(json!({ "stopping": count })))
}

pub async fn purge_finished_tasks(
    State(state): State<AppState>,
) -> AppResult<Json<serde_json::Value>> {
    let deleted = state.tasks.purge_finished_tasks()?;
    Ok(Json(json!({ "deleted": deleted })))
}

