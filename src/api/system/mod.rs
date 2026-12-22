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
    batch_delete_kb, batch_toggle_kb, create_api_key, delete_api_key, delete_kb, import_kb,
    list_api_keys, list_kb, manage_kb_category, rotate_api_key, save_kb, test_kb, toggle_api_key,
    update_api_key,
};

pub use logs_backup::{
    batch_delete_local_backups, cancel_pending_auto_deletes_handler, clean_storage, clear_logs,
    compact_storage_db, delete_local_backup, download_backup_zip, download_local_backup,
    export_logs, export_logs_csv, get_storage_stats, inspect_local_backup,
    inspect_uploaded_backup_zip, list_local_backups, list_logs, list_pending_auto_deletes_handler,
    restore_backup_zip, restore_local_backup, run_local_backup, system_metrics,
};
pub use proxies::{
    assign_proxies_from_pool, batch_delete_proxies, batch_update_proxy_note, delete_proxy,
    import_proxies, list_proxies, prune_failed_proxies, rebalance_overloaded_proxies,
    replace_failed_proxies, sync_proxies_from_accounts, test_proxies, update_proxy,
};
pub use settings_db::{
    clear_event_webhook_logs, get_settings, list_event_webhook_logs, migrate_from_sqlite_handler,
    replay_event_webhook_log, replay_failed_event_webhook_logs, save_settings,
    send_daily_digest_handler, test_event_webhook_handler, test_mysql_handler, test_notification,
    test_proxy_handler, test_translate_handler,
};
pub use templates_schedules::{
    batch_delete_presets, batch_delete_schedules, batch_delete_templates, batch_toggle_schedules,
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
        let allowed_account_ids: std::collections::HashSet<String> =
            accounts.iter().map(|a| a.id.clone()).collect();
        let tasks: Vec<TaskRecord> = if is_support {
            storage.list_tasks(Some(&[TaskKind::AutoReply]))?
        } else {
            storage.list_tasks(None)?
        }
        .into_iter()
        .filter(|t| task_allowed_for_principal(t, &principal_for_dash, &allowed_account_ids))
        .collect();
        let scoped_running_count = if principal_for_dash.role != "admin" {
            tasks
                .iter()
                .filter(|t| t.status == "执行中" || t.status == "正在停止")
                .count()
        } else {
            running_count
        };
        let presets = if is_support {
            Vec::new()
        } else {
            storage
                .list_target_presets()?
                .into_iter()
                .filter(|p| {
                    templates_schedules::preset_allowed_for_principal(
                        p,
                        &principal_for_dash,
                        &allowed_account_ids,
                    )
                })
                .collect()
        };
        let is_scoped_non_admin = principal_for_dash.is_account_scoped();
        let (dedup_sent, dedup_pending) = if is_scoped_non_admin {
            (0usize, 0usize)
        } else {
            storage.dedup_stats()?
        };
        let allowed_task_ids: std::collections::HashSet<String> =
            tasks.iter().map(|t| t.id.clone()).collect();
        let analytics_scope = if is_scoped_non_admin {
            Some(crate::storage::DashboardAnalyticsScope {
                principal_username: &principal_for_dash.username,
                allowed_task_ids: &allowed_task_ids,
            })
        } else {
            None
        };
        let mut analytics = storage.compute_dashboard_analytics_scoped(
            days,
            &accounts,
            &presets,
            analytics_scope,
        )?;
        if is_support {
            analytics.dead_groups.clear();
        }
        if is_support || is_scoped_non_admin {
            analytics.source_roi.clear();
            analytics.variant_roi.clear();
        }
        let active_schedules = if is_support {
            0
        } else {
            storage
                .list_scheduled_jobs()?
                .into_iter()
                .filter(|j| {
                    j.enabled
                        && templates_schedules::schedule_allowed_for_principal(
                            &j.job_type,
                            &j.payload,
                            &principal_for_dash,
                            &allowed_account_ids,
                        )
                })
                .count()
        };
        let auto_reply_rules = storage.list_auto_reply_rules()?;
        let active_auto_reply_rules = auto_reply_rules.iter().filter(|r| r.enabled).count();

        let valid_accounts = accounts.iter().filter(|a| a.status == "可用").count();
        let restricted_accounts = accounts
            .iter()
            .filter(|a| a.restriction_status == "双向受限" || a.restriction_status == "永久受限")
            .count();
        let invalid_accounts = accounts
            .iter()
            .filter(|a| a.status == "登录失效" || a.status == "疑似冻结")
            .count();
        let frozen_accounts = accounts
            .iter()
            .filter(|a| a.status == "疑似冻结")
            .count();
        let interrupted_tasks = tasks
            .iter()
            .filter(|t| !matches!(t.status.as_str(), "执行中" | "正在停止" | "已完成"))
            .count();

        let is_admin = principal_for_dash.role == "admin";
        let has_local_sqlite = is_admin
            && (cfg.db_path().is_file()
                || cfg.dedup_db_path().is_file()
                || cfg.logs_path().is_file());

        let lead_funnel = if is_support || is_scoped_non_admin {
            None
        } else {
            Some(storage.lead_funnel_stats()?)
        };
        let due_follow_ups = {
            let scoped_notes: Vec<crate::models::DialogNoteRecord> = storage
                .list_dialog_notes(None)?
                .into_iter()
                .filter(|n| allowed_account_ids.contains(&n.account_id))
                .collect();
            crate::scheduler::find_due_dialog_follow_ups(
                &scoped_notes,
                chrono::Local::now().naive_local(),
                &std::collections::HashSet::new(),
            )
            .len()
        };
        let proxy_pool_summary = if is_support {
            None
        } else {
            let list = storage.list_proxy_pool()?;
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
        let top_auto_reply_rules: Vec<serde_json::Value> = {
            let stats_map = crate::tasks::workers::load_auto_reply_rule_stats(&storage);
            let mut rows: Vec<_> = auto_reply_rules
                .iter()
                .filter_map(|r| {
                    let s = stats_map.get(&r.id)?;
                    if s.hit_count == 0 {
                        return None;
                    }
                    Some((r, s))
                })
                .collect();
            rows.sort_by(|(ra, sa), (rb, sb)| {
                sb.hit_count
                    .cmp(&sa.hit_count)
                    .then_with(|| sb.last_hit_at.cmp(&sa.last_hit_at))
                    .then_with(|| ra.name.cmp(&rb.name))
            });
            rows.into_iter()
                .take(6)
                .map(|(r, s)| {
                    json!({
                        "id": r.id,
                        "name": r.name,
                        "enabled": r.enabled,
                        "hit_count": s.hit_count,
                        "ai_hit_count": s.ai_hit_count,
                        "group_hit_count": s.group_hit_count,
                        "last_hit_at": s.last_hit_at,
                    })
                })
                .collect()
        };
        let warmup_summary = if is_support {
            None
        } else {
            let wu_map = storage.list_warmup_runs();
            let mut warmed_accounts = 0usize;
            let mut total_runs = 0u64;
            let mut top_accounts: Vec<(&crate::models::AccountRecord, u32)> = Vec::new();
            for acc in &accounts {
                let runs = wu_map.get(&acc.id).copied().unwrap_or(0);
                if runs > 0 {
                    warmed_accounts += 1;
                    total_runs += runs as u64;
                    top_accounts.push((acc, runs));
                }
            }
            top_accounts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.phone.cmp(&b.0.phone)));
            let top_json: Vec<serde_json::Value> = top_accounts
                .into_iter()
                .take(5)
                .map(|(acc, runs)| {
                    json!({
                        "id": acc.id,
                        "label": acc.display_label(),
                        "phone": acc.phone,
                        "runs": runs,
                        "tags": acc.tags,
                    })
                })
                .collect();
            Some(json!({
                "warmed_accounts": warmed_accounts,
                "total_accounts": accounts.len(),
                "total_runs": total_runs,
                "top_accounts": top_json,
            }))
        };

        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "days": days,
            "accounts_total": accounts.len(),
            "accounts_valid": valid_accounts,
            "accounts_restricted": restricted_accounts,
            "accounts_invalid": invalid_accounts,
            "accounts_frozen": frozen_accounts,
            "tasks_total": tasks.len(),
            "tasks_running": scoped_running_count,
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
            "variant_roi": if is_support { Vec::new() } else { analytics.variant_roi },
            "operator_workload": analytics.operator_workload,
            "failure_reasons": if is_support { Vec::new() } else { analytics.failure_reasons },
            "proxy_overloads": if is_support { Vec::new() } else { analytics.proxy_overloads },
            "lead_funnel": lead_funnel,
            "due_follow_ups": due_follow_ups,
            "proxy_pool_summary": proxy_pool_summary,
            "top_auto_reply_rules": top_auto_reply_rules,
            "warmup_summary": warmup_summary,
            "data_dir": if is_admin { cfg.data_dir.to_string_lossy().to_string() } else { String::new() },
            "db_backend": if storage.is_mysql() { "mysql" } else { "sqlite" },
            "db_label": if is_admin { cfg.db_backend_label() } else { String::new() },
            "has_local_sqlite": has_local_sqlite,
            "is_default_password": principal_for_dash.is_primary_admin
                && principal_for_dash.api_key_id.is_none()
                && is_using_default_password(&cfg, &storage),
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
    } else if let Some(raw) = q.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let mut kinds = Vec::new();
        for tok in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some(k) = TaskKind::from_str(tok) else {
                return Err(AppError::bad_request(format!(
                    "不支持的任务类型筛选参数「{tok}」"
                )));
            };
            if !kinds.contains(&k) {
                kinds.push(k);
            }
        }
        if kinds.is_empty() {
            None
        } else {
            Some(kinds)
        }
    } else {
        None
    };
    let tasks = state.storage.list_tasks(filter.as_deref())?;
    if principal.role == "admin" {
        return Ok(Json(tasks));
    }
    let allowed_ids = if principal.is_account_scoped() {
        allowed_account_id_set(&state, &principal)?
    } else {
        std::collections::HashSet::new()
    };
    let filtered = tasks
        .into_iter()
        .filter(|t| task_allowed_for_principal(t, &principal, &allowed_ids))
        .collect();
    Ok(Json(filtered))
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
    ensure_task_record_allowed(&state, &principal, &task)?;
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

/// 从任意任务配置 JSON 中提取其引用的全部 Telegram 账号 ID（覆盖群发/私发/监听/养号/加群/退群/拉人/搬运/体检/资料/群自动回复等全部任务形态）。
pub(crate) fn extract_task_account_ids(config: &serde_json::Value) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut push_id = |raw: &str| {
        let s = raw.trim();
        if !s.is_empty() && seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    };
    let Some(obj) = config.as_object() else {
        return out;
    };
    for key in [
        "account_id",
        "source_account_id",
        "publisher_account_id",
        "reader_account_id",
        "sender_account_id",
    ] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            push_id(s);
        }
    }
    for key in [
        "account_ids",
        "sender_account_ids",
        "listener_account_ids",
        "publisher_account_ids",
    ] {
        if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    push_id(s);
                }
            }
        }
    }
    for key in ["targets", "watch_targets", "sources", "group_targets"] {
        if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.get("account_id").and_then(|v| v.as_str()) {
                    push_id(s);
                }
            }
        }
    }
    out
}

/// 判断给定任务是否在当前主体的角色及标签白名单权限范围内（同时约束显式账号引用、动态标签池、热备标签与养号毕业标签）。
pub(crate) fn task_allowed_for_principal(
    task: &TaskRecord,
    principal: &AuthPrincipal,
    allowed_account_ids: &std::collections::HashSet<String>,
) -> bool {
    if task.kind == TaskKind::SecurityHarden && principal.role != "admin" {
        return false;
    }
    if principal.role == "support" && task.kind != TaskKind::AutoReply {
        return false;
    }
    if !principal.is_account_scoped() {
        return true;
    }

    // 1. 动态标签池（养号 / 定时加群）与热备替补池标签必须在当前主体授权范围内（统一剥离前导 `#` 后判定）
    let account_tags: Vec<&str> = task
        .config
        .get("account_tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().trim_start_matches('#').trim()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if account_tags.iter().any(|t| !principal.allows_tag(t)) {
        return false;
    }
    if let Some(standby) = task
        .config
        .get("standby_tag")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_start_matches('#').trim())
        .filter(|s| !s.is_empty())
    {
        if !principal.allows_tag(standby) {
            return false;
        }
    }
    if task.kind == TaskKind::Warmup
        && task
            .config
            .get("graduate_after_runs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            > 0
    {
        let add_tag = task
            .config
            .get("graduate_add_tag")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().trim_start_matches('#').trim())
            .unwrap_or("");
        let rem_tag = task
            .config
            .get("graduate_remove_tag")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().trim_start_matches('#').trim())
            .unwrap_or("");
        if !add_tag.is_empty() && !principal.allows_tag(add_tag) {
            return false;
        }
        if !rem_tag.is_empty() && add_tag.is_empty() {
            return false;
        }
    }

    // 2. 显式引用的全部账号 ID 均须在授权集合内；若为纯动态标签池任务则放行已通过标签校验的任务
    let refs = extract_task_account_ids(&task.config);
    if refs.is_empty() && account_tags.is_empty() {
        return false;
    }
    refs.iter().all(|id| allowed_account_ids.contains(id))
}

fn allowed_account_id_set(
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

/// 资源级 RBAC 校验：
/// - `SecurityHarden`（批量安全加固/踢设备/2FA）仅超级管理员可查看或操作；
/// - `support`（仅客服）仅允许管理「私聊自动回复」任务。
pub(crate) fn ensure_task_mutation_allowed(
    role: &str,
    kind: TaskKind,
) -> AppResult<()> {
    if kind == TaskKind::SecurityHarden && role != "admin" {
        return Err(AppError::forbidden(
            "「批量安全加固」任务仅超级管理员可查看或操作",
        ));
    }
    if role == "support" && kind != TaskKind::AutoReply {
        return Err(AppError::forbidden(
            "仅客服角色只能管理「私聊自动回复」任务，无权操作此类型任务",
        ));
    }
    Ok(())
}

fn ensure_task_record_allowed(
    state: &AppState,
    principal: &AuthPrincipal,
    task: &TaskRecord,
) -> AppResult<()> {
    ensure_task_mutation_allowed(&principal.role, task.kind)?;
    if principal.is_account_scoped() {
        let allowed_ids = allowed_account_id_set(state, principal)?;
        if !task_allowed_for_principal(task, principal, &allowed_ids) {
            return Err(AppError::forbidden(format!(
                "当前子账号仅授权访问标签 [{}] 下的任务，无权查看或操作此任务",
                principal.allowed_tags.join(" / ")
            )));
        }
    }
    Ok(())
}

fn ensure_task_id_allowed(state: &AppState, principal: &AuthPrincipal, id: &str) -> AppResult<()> {
    if principal.role == "admin" {
        return Ok(());
    }
    let task = state
        .storage
        .get_task(id)?
        .ok_or_else(|| AppError::not_found("任务不存在"))?;
    ensure_task_record_allowed(state, principal, &task)
}

pub async fn rename_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<RenameTaskReq>,
) -> AppResult<Json<TaskRecord>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    let updated = state.tasks.rename_task(&id, &req.name)?;
    state.tasks.append_audit_log(
        "-",
        "重命名任务",
        "成功",
        &format!("任务 {id} -> 「{}」", updated.name),
        &principal.username,
    );
    Ok(Json(updated))
}

pub async fn stop_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    let task_name = state
        .storage
        .get_task(&id)
        .ok()
        .flatten()
        .map(|t| t.name)
        .unwrap_or_else(|| id.clone());
    let stopped = state.tasks.stop_task(&id)?;
    if stopped {
        state.tasks.append_audit_log(
            "-",
            "停止后台任务",
            "成功",
            &format!("已向任务「{task_name}」发送停止指令"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "stopped": stopped })))
}

pub async fn resume_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<TaskRecord>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    let resumed = state.tasks.resume_task(&id)?;
    state.tasks.append_audit_log(
        "-",
        "恢复后台任务",
        "成功",
        &format!("断点恢复任务「{}」", resumed.name),
        &principal.username,
    );
    Ok(Json(resumed))
}

pub async fn clone_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<TaskRecord>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    let cloned = state.tasks.clone_task(&id)?;
    state.tasks.append_audit_log(
        "-",
        "克隆后台任务",
        "成功",
        &format!("基于 {id} 复刻并启动「{}」", cloned.name),
        &principal.username,
    );
    Ok(Json(cloned))
}

pub async fn retry_failed_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<TaskRecord>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    let retried = state.tasks.retry_failed_task(&id)?;
    state.tasks.append_audit_log(
        "-",
        "重跑任务失败项",
        "成功",
        &format!("基于 {id} 启动仅重跑失败任务「{}」（{} 项）", retried.name, retried.total),
        &principal.username,
    );
    Ok(Json(retried))
}

pub async fn delete_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_task_id_allowed(&state, &principal, &id)?;
    let task_name = state
        .storage
        .get_task(&id)
        .ok()
        .flatten()
        .map(|t| t.name)
        .unwrap_or_else(|| id.clone());
    state.tasks.delete_task(&id)?;
    state.tasks.append_audit_log(
        "-",
        "删除任务记录",
        "成功",
        &format!("已删除任务「{task_name}」及断点明细"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

pub async fn stop_all_tasks(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let count = if principal.role != "admin" {
        let allowed_ids = if principal.is_account_scoped() {
            templates_schedules::allowed_account_ids_for_principal(&state, &principal)?
        } else {
            std::collections::HashSet::new()
        };
        let running = state.tasks.running_ids();
        let mut stopped = 0usize;
        for tid in running {
            if let Ok(Some(task)) = state.storage.get_task(&tid) {
                if task_allowed_for_principal(&task, &principal, &allowed_ids)
                    && state.tasks.stop_task(&tid).unwrap_or(false)
                {
                    stopped += 1;
                }
            }
        }
        stopped
    } else {
        state.tasks.stop_all()
    };
    let scope_prefix = if principal.is_account_scoped() {
        "本组 "
    } else {
        ""
    };
    state.tasks.append_audit_log(
        "-",
        "一键停止全部任务",
        "成功",
        &format!("向 {scope_prefix}{count} 个运行中任务广播安全停止信号"),
        &principal.username,
    );
    Ok(Json(json!({ "stopping": count })))
}

pub async fn purge_finished_tasks(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let state_b = state.clone();
    let principal_b = principal.clone();
    let deleted = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        if principal_b.role != "admin" {
            let allowed_ids = if principal_b.is_account_scoped() {
                templates_schedules::allowed_account_ids_for_principal(&state_b, &principal_b)?
            } else {
                std::collections::HashSet::new()
            };
            let all_tasks = state_b.storage.list_tasks(None)?;
            let mut count = 0usize;
            for t in all_tasks {
                if matches!(t.status.as_str(), "执行中" | "正在停止" | "已中断，待继续") {
                    continue;
                }
                if state_b.tasks.is_running(&t.id) {
                    continue;
                }
                if !task_allowed_for_principal(&t, &principal_b, &allowed_ids) {
                    continue;
                }
                match state_b.tasks.delete_task(&t.id) {
                    Ok(_) => count += 1,
                    Err(AppError::BadRequest(_)) | Err(AppError::NotFound(_)) => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(count)
        } else {
            state_b.tasks.purge_finished_tasks()
        }
    })
    .await
    .map_err(|e| AppError::internal(format!("清理已结束任务线程异常: {e}")))??;
    if deleted > 0 {
        let scope_prefix = if principal.is_account_scoped() {
            "本组 "
        } else {
            ""
        };
        state.tasks.append_audit_log(
            "-",
            "清理已结束任务",
            "成功",
            &format!("已清理 {scope_prefix}{deleted} 条已结束任务记录及明细"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "deleted": deleted })))
}

#[derive(Debug, Deserialize)]
pub struct BatchTasksReq {
    /// `"stop"` | `"delete"`
    pub action: String,
    pub task_ids: Vec<String>,
}

/// 批量精准停止或删除勾选的任务记录（原子预校验 RBAC 与标签分组权限，不误伤其他运行中任务或保留报告）。
pub async fn batch_tasks(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchTasksReq>,
) -> AppResult<Json<serde_json::Value>> {
    let action = match req.action.trim().to_ascii_lowercase().as_str() {
        "stop" => "stop",
        "delete" => "delete",
        "resume" => "resume",
        _ => {
            return Err(AppError::bad_request(
                "不支持的批量任务操作，请使用 stop、resume 或 delete",
            ));
        }
    };
    if req.task_ids.len() > 500 {
        return Err(AppError::bad_request("单次批量操作最多支持 500 条任务"));
    }
    let mut seen = std::collections::HashSet::new();
    let task_ids: Vec<String> = req
        .task_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect();
    if task_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要操作的任务"));
    }

    // 原子预校验与批量执行卸载至阻塞线程池，避免多行查库/删库阻塞 Tokio 调度器，并透传真实底层数据库错误
    let state_b = state.clone();
    let principal_b = principal.clone();
    let action_owned = action.to_string();
    let (succeeded, skipped, not_found) =
        tokio::task::spawn_blocking(move || -> AppResult<(usize, usize, usize)> {
            let allowed_ids = if principal_b.is_account_scoped() {
                Some(allowed_account_id_set(&state_b, &principal_b)?)
            } else {
                None
            };
            let mut existing_tasks: Vec<TaskRecord> = Vec::with_capacity(task_ids.len());
            let mut not_found = 0usize;
            for tid in &task_ids {
                match state_b.storage.get_task(tid)? {
                    Some(task) => {
                        ensure_task_mutation_allowed(&principal_b.role, task.kind)?;
                        if let Some(ref allow) = allowed_ids {
                            if !task_allowed_for_principal(&task, &principal_b, allow) {
                                return Err(AppError::forbidden(format!(
                                    "当前子账号仅授权访问标签 [{}] 下的任务，无权批量操作「{}」",
                                    principal_b.allowed_tags.join(" / "),
                                    task.name
                                )));
                            }
                        }
                        existing_tasks.push(task);
                    }
                    None => {
                        not_found += 1;
                    }
                }
            }

            let mut succeeded = 0usize;
            let mut skipped = 0usize;
            match action_owned.as_str() {
                "stop" => {
                    for task in &existing_tasks {
                        match state_b.tasks.stop_task(&task.id) {
                            Ok(true) => succeeded += 1,
                            Ok(false) => skipped += 1,
                            Err(AppError::BadRequest(_)) | Err(AppError::NotFound(_)) => {
                                skipped += 1
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                "resume" => {
                    for task in &existing_tasks {
                        if state_b.tasks.is_running(&task.id)
                            || !crate::tasks::can_resume_task_status(&task.status)
                        {
                            skipped += 1;
                            continue;
                        }
                        match state_b.tasks.resume_task(&task.id) {
                            Ok(_) => succeeded += 1,
                            Err(AppError::BadRequest(_)) | Err(AppError::NotFound(_)) => {
                                skipped += 1
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                _ => {
                    for task in &existing_tasks {
                        if state_b.tasks.is_running(&task.id) {
                            skipped += 1;
                            continue;
                        }
                        match state_b.tasks.delete_task(&task.id) {
                            Ok(_) => succeeded += 1,
                            Err(AppError::BadRequest(_)) | Err(AppError::NotFound(_)) => {
                                skipped += 1
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
            Ok((succeeded, skipped, not_found))
        })
        .await
        .map_err(|e| AppError::internal(format!("批量任务操作线程异常: {e}")))??;

    if succeeded > 0 {
        let (op, detail) = match action {
            "stop" => (
                "批量停止任务",
                format!("已向 {succeeded} 个勾选的运行中任务发送停止指令（跳过非运行 {skipped} 项）"),
            ),
            "resume" => (
                "批量恢复任务",
                format!("已恢复执行 {succeeded} 条勾选任务（跳过运行中/已完成或无法恢复 {skipped} 项）"),
            ),
            _ => (
                "批量删除任务",
                format!("已删除 {succeeded} 条勾选任务记录及明细（跳过运行中 {skipped} 项）"),
            ),
        };
        state
            .tasks
            .append_audit_log("-", op, "成功", &detail, &principal.username);
    }

    Ok(Json(json!({
        "action": action,
        "succeeded": succeeded,
        "skipped": skipped,
        "not_found": not_found,
    })))
}

