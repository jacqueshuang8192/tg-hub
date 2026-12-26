//! 系统总览、任务生命周期控制与运维配置 HTTP API 模块。
//!
//! - [`mod.rs`](self)：控制台首页聚合统计、任务列表/明细/改名/停止/续跑/克隆/重跑失败/批量清理
//! - [`settings_db`]：全局运行设置、代理连通性测试、通知测试、MySQL 连通测试与 SQLite 迁移
//! - [`templates_schedules`]：话术模板 CRUD + Spintax 预览、目标群组预设方案、定时任务管理与立即试跑
//! - [`logs_backup`]：操作日志多维查询/导出、磁盘缓存统计与清理、ZIP 备份导出与跨库恢复

pub mod kb_apikeys;
pub mod logs_backup;
pub mod openapi;
pub mod proxies;
pub mod settings_db;
pub mod templates_schedules;
pub mod users;

pub use kb_apikeys::{
    ai_extract_kb, batch_delete_kb, batch_toggle_kb, create_api_key, delete_api_key, delete_kb,
    import_kb, list_api_keys, list_kb, manage_kb_category, rotate_api_key, save_kb, test_kb,
    toggle_api_key, update_api_key,
};

pub use logs_backup::{
    batch_delete_local_backups, cancel_pending_auto_deletes_handler, clean_storage, clear_logs,
    compact_storage_db, delete_local_backup, download_backup_zip, download_local_backup,
    export_logs, export_logs_csv, get_storage_stats, inspect_local_backup,
    inspect_uploaded_backup_zip, list_local_backups, list_logs, list_pending_auto_deletes_handler,
    restore_backup_zip, restore_local_backup, run_local_backup, system_metrics,
};
pub use openapi::get_openapi_spec;
pub use proxies::{
    assign_proxies_from_pool, batch_delete_proxies, batch_update_proxy_note, delete_proxy,
    import_proxies, list_proxies, probe_proxy_exit_ips, prune_failed_proxies,
    rebalance_overloaded_proxies, replace_failed_proxies, sync_proxies_from_accounts, test_proxies,
    update_proxy,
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
        .filter(|t| {
            task_allowed_for_principal_with_storage(
                &storage,
                t,
                &principal_for_dash,
                &allowed_account_ids,
            )
        })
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
                        && templates_schedules::schedule_allowed_for_principal_with_storage(
                            &storage,
                            &j.job_type,
                            &j.payload,
                            &principal_for_dash,
                            &allowed_account_ids,
                        )
                })
                .count()
        };
        let auto_reply_rules: Vec<crate::models::AutoReplyRule> = storage
            .list_auto_reply_rules()?
            .into_iter()
            .filter(|r| {
                crate::api::direct::auto_reply_rule_visible_to_principal(r, &principal_for_dash)
            })
            .collect();
        let active_auto_reply_rules = auto_reply_rules.iter().filter(|r| r.enabled).count();

        let valid_accounts = accounts.iter().filter(|a| a.status == "可用").count();
        let restricted_accounts = accounts
            .iter()
            .filter(|a| {
                !matches!(a.status.as_str(), "登录失效" | "疑似冻结")
                    && crate::models::is_restricted_account_status(&a.restriction_status)
            })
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
        let bots_summary = if is_support {
            None
        } else {
            let all_bots = storage.list_managed_bots().unwrap_or_default();
            let scoped_bots: Vec<_> = all_bots
                .into_iter()
                .filter(|b| crate::api::bots::principal_allows_bot(&principal_for_dash, b))
                .collect();
            let scoped_bot_ids: std::collections::HashSet<&str> =
                scoped_bots.iter().map(|b| b.id.as_str()).collect();
            let runner = crate::telegram::bot_ops::BotRunnerManager::global();
            let online = scoped_bots.iter().filter(|b| b.status == "正常").count();
            let error_bots = scoped_bots
                .iter()
                .filter(|b| b.status != "正常" || !b.last_error.trim().is_empty())
                .count();
            let polling = scoped_bots
                .iter()
                .filter(|b| runner.is_running(&b.id))
                .count();
            let webhook_hosted = scoped_bots
                .iter()
                .filter(|b| {
                    b.status != "Token异常"
                        && !runner.is_running(&b.id)
                        && !b.webhook_url.trim().is_empty()
                })
                .count();
            let total_received: u64 = scoped_bots.iter().map(|b| b.total_received).sum();
            let total_sent: u64 = scoped_bots.iter().map(|b| b.total_sent).sum();
            let mut per_bot_sub_counts: std::collections::HashMap<String, (usize, usize)> =
                std::collections::HashMap::new();
            let mut subscribers = 0usize;
            let mut active_subscribers = 0usize;
            let mut blocked_subscribers = 0usize;
            for s in storage.list_all_bot_subscribers().unwrap_or_default() {
                if !scoped_bot_ids.contains(s.bot_id.as_str()) {
                    continue;
                }
                subscribers += 1;
                let entry = per_bot_sub_counts.entry(s.bot_id).or_insert((0, 0));
                if s.blocked {
                    blocked_subscribers += 1;
                    entry.1 += 1;
                } else {
                    active_subscribers += 1;
                    entry.0 += 1;
                }
            }
            let mut ranked_bots: Vec<_> = scoped_bots
                .iter()
                .map(|b| {
                    let (act, blk) = per_bot_sub_counts.get(&b.id).copied().unwrap_or((0, 0));
                    let mode = if runner.is_running(&b.id) {
                        "polling"
                    } else if !b.webhook_url.trim().is_empty() {
                        "webhook"
                    } else {
                        "idle"
                    };
                    (b, act, blk, mode)
                })
                .collect();
            ranked_bots.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| (b.0.total_received + b.0.total_sent).cmp(&(a.0.total_received + a.0.total_sent)))
                    .then_with(|| a.0.username.cmp(&b.0.username))
            });
            let top_bots: Vec<serde_json::Value> = ranked_bots
                .into_iter()
                .take(5)
                .map(|(b, act, blk, mode)| {
                    json!({
                        "id": b.id,
                        "label": b.display_label(),
                        "username": b.username,
                        "status": b.status,
                        "mode": mode,
                        "active_subscribers": act,
                        "blocked_subscribers": blk,
                        "received_count": b.total_received,
                        "sent_count": b.total_sent,
                    })
                })
                .collect();
            Some(json!({
                "total": scoped_bots.len(),
                "online": online,
                "error_bots": error_bots,
                "polling": polling,
                "webhook_hosted": webhook_hosted,
                "subscribers": subscribers,
                "active_subscribers": active_subscribers,
                "blocked_subscribers": blocked_subscribers,
                "total_received": total_received,
                "total_sent": total_sent,
                "top_bots": top_bots,
            }))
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
            "bots_summary": bots_summary,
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
        .filter(|t| {
            task_allowed_for_principal_with_storage(&state.storage, t, &principal, &allowed_ids)
        })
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

/// 仅校验依赖持久化存储上下文的任务多租户隔离约束（供 `task_allowed_for_principal_with_storage` 与 SSE 实时推送流共用单一权威来源）：
/// - `Warmup` 启用自动毕业移除标签（`graduate_after_runs > 0` 且 `graduate_remove_tag` 非空）时，阻止访问触碰外组受保护标签的任务；
/// - `ChannelRelay` 协同发布绑定 `publish_bot_id` 时，校验目标 Bot 归属分组权限，防止跨租户泄露外组 Bot 搬运任务。
pub(crate) fn task_storage_constraints_allowed(
    storage: &crate::storage::Storage,
    task: &TaskRecord,
    principal: &AuthPrincipal,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    if task.kind == TaskKind::Warmup
        && task
            .config
            .get("graduate_after_runs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            > 0
    {
        if let Some(rm_tag) = task
            .config
            .get("graduate_remove_tag")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().trim_start_matches('#').trim())
            .filter(|s| !s.is_empty())
        {
            if crate::api::accounts::ensure_no_cross_tenant_tag_tampering(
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
    }
    if task.kind == TaskKind::ChannelRelay {
        if let Some(bot_id) = task
            .config
            .get("publish_bot_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match storage.get_managed_bot(bot_id) {
                Ok(Some(bot)) => return crate::api::bots::principal_allows_bot(principal, &bot),
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }
    true
}

/// 带持久化存储上下文的任务多租户隔离校验：在 [`task_allowed_for_principal`] 基础上额外复核
/// `Warmup` 毕业删标与 `ChannelRelay` 协同发布绑定 `publish_bot_id` 的跨租户权限。
pub(crate) fn task_allowed_for_principal_with_storage(
    storage: &crate::storage::Storage,
    task: &TaskRecord,
    principal: &AuthPrincipal,
    allowed_account_ids: &std::collections::HashSet<String>,
) -> bool {
    task_allowed_for_principal(task, principal, allowed_account_ids)
        && task_storage_constraints_allowed(storage, task, principal)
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
        if !task_allowed_for_principal_with_storage(&state.storage, task, principal, &allowed_ids) {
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
                if task_allowed_for_principal_with_storage(
                    &state.storage,
                    &task,
                    &principal,
                    &allowed_ids,
                ) && state.tasks.stop_task(&tid).unwrap_or(false)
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
                if !task_allowed_for_principal_with_storage(
                    &state_b.storage,
                    &t,
                    &principal_b,
                    &allowed_ids,
                ) {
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
                            if !task_allowed_for_principal_with_storage(
                                &state_b.storage,
                                &task,
                                &principal_b,
                                allow,
                            ) {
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

/// 单项运维健康体检结果（供前端驾驶舱一键自检抽屉与直达修复使用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct DiagnosticCheckItem {
    pub key: String,
    pub title: String,
    /// `"ok"` | `"warn"` | `"error"`
    pub level: String,
    pub summary: String,
    pub suggestion: String,
    pub action_tab: String,
    pub action_label: String,
}

/// 全站 8 维一键运维健康体检报告（综合 0–100 健康分 + 逐项状态与直达修复建议）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SystemDiagnosticsReport {
    pub score: u32,
    /// `"healthy"` | `"degraded"` | `"critical"`
    pub overall: String,
    pub ok_count: usize,
    pub warn_count: usize,
    pub error_count: usize,
    pub checked_at: String,
    pub checks: Vec<DiagnosticCheckItem>,
}

/// 体检计算输入快照（纯函数参数，便于多维度确定性单测）。
#[derive(Debug, Clone, Default)]
pub struct SystemDiagnosticsInput {
    pub is_admin: bool,
    pub is_default_password: bool,
    pub total_accounts: usize,
    pub healthy_accounts: usize,
    pub invalid_accounts: usize,
    pub frozen_accounts: usize,
    pub restricted_accounts: usize,
    pub direct_no_proxy_accounts: usize,
    pub failed_proxies: usize,
    pub overloaded_proxy_endpoints: usize,
    pub total_bots: usize,
    pub error_bots: usize,
    pub webhook_backlog_bots: usize,
    pub webhook_hosted_bots: usize,
    pub high_churn_bots: usize,
    pub pending_bot_auto_deletes: usize,
    pub failed_tasks_24h: usize,
    pub failed_schedules: usize,
    pub ai_enabled: bool,
    pub ai_has_key: bool,
    pub webhook_enabled: bool,
    pub webhook_recent_total: usize,
    pub webhook_recent_failed: usize,
    pub is_mysql: bool,
    pub auto_backup_enabled: bool,
    pub local_backup_count: usize,
    pub total_roles: usize,
    pub dead_account_roles: usize,
    pub role_conflicts_high: usize,
    pub broken_role_sources: usize,
    pub pending_role_drafts: usize,
}

/// 纯函数：根据运行态快照生成 8 维企业级运维健康体检报告与 0–100 综合健康分。
pub fn evaluate_system_diagnostics(input: &SystemDiagnosticsInput) -> SystemDiagnosticsReport {
    let mut checks: Vec<DiagnosticCheckItem> = Vec::with_capacity(8);
    let mut score: i32 = 100;

    // 1. 管理员登录安全（仅管理员可见）
    if input.is_admin {
        if input.is_default_password {
            score -= 25;
            checks.push(DiagnosticCheckItem {
                key: "admin_password".into(),
                title: "控制台管理员口令安全".into(),
                level: "error".into(),
                summary: "当前仍在使用默认初始密码，存在极高未授权登录风险".into(),
                suggestion: "请立即前往「系统设置 → 修改密码」设置高强度随机密码".into(),
                action_tab: "settings".into(),
                action_label: "立即改密".into(),
            });
        } else {
            checks.push(DiagnosticCheckItem {
                key: "admin_password".into(),
                title: "控制台管理员口令安全".into(),
                level: "ok".into(),
                summary: "已修改默认初始密码，控制台凭据处于安全状态".into(),
                suggestion: "建议定期轮换密码并为子账号启用最小标签隔离权限".into(),
                action_tab: "settings".into(),
                action_label: "查看权限".into(),
            });
        }
    }

    // 2. 账号池可用率与异常熔断
    if input.total_accounts == 0 {
        checks.push(DiagnosticCheckItem {
            key: "accounts_health".into(),
            title: "协议账号池存活率".into(),
            level: "warn".into(),
            summary: "尚未接入任何 Telegram 协议账号".into(),
            suggestion: "前往账号管理批量导入 Telethon / tdata / StringSession 或手机号登录".into(),
            action_tab: "accounts".into(),
            action_label: "接入账号".into(),
        });
    } else if input.invalid_accounts > 0 || input.frozen_accounts > 0 {
        let dead = input.invalid_accounts + input.frozen_accounts;
        let ratio = (dead as f64) / (input.total_accounts as f64);
        let level = if ratio >= 0.3 {
            score -= 20;
            "error"
        } else {
            score -= 10;
            "warn"
        };
        checks.push(DiagnosticCheckItem {
            key: "accounts_health".into(),
            title: "协议账号池存活率".into(),
            level: level.into(),
            summary: format!(
                "共 {} 号，可用 {} 号，登录失效 {} 号 / 疑似冻结 {} 号 / 受限 {} 号",
                input.total_accounts,
                input.healthy_accounts,
                input.invalid_accounts,
                input.frozen_accounts,
                input.restricted_accounts
            ),
            suggestion: "建议一键清理登录失效僵尸号，对双向受限号发起 @SpamBot 批量自动申诉".into(),
            action_tab: "accounts".into(),
            action_label: "排查账号".into(),
        });
    } else if input.restricted_accounts > 0 {
        score -= 5;
        checks.push(DiagnosticCheckItem {
            key: "accounts_health".into(),
            title: "协议账号池存活率".into(),
            level: "warn".into(),
            summary: format!(
                "共 {} 号全部在线，但有 {} 号存在双向限制",
                input.total_accounts, input.restricted_accounts
            ),
            suggestion: "可对受限账号发起 @SpamBot 一键申诉并降低单日私发频次".into(),
            action_tab: "accounts".into(),
            action_label: "去申诉".into(),
        });
    } else {
        checks.push(DiagnosticCheckItem {
            key: "accounts_health".into(),
            title: "协议账号池存活率".into(),
            level: "ok".into(),
            summary: format!(
                "共 {} 个账号全部健康在线，无失效、冻结或双向受限记录",
                input.total_accounts
            ),
            suggestion: "继续保持定期养号与安全隐私加固".into(),
            action_tab: "accounts".into(),
            action_label: "查看账号".into(),
        });
    }

    // 3. 代理资产池健康与 IP 密度
    if input.overloaded_proxy_endpoints > 0 || input.failed_proxies > 0 {
        score -= if input.overloaded_proxy_endpoints > 0 { 15 } else { 8 };
        checks.push(DiagnosticCheckItem {
            key: "proxy_pool".into(),
            title: "代理资产池与 IP 密度".into(),
            level: if input.overloaded_proxy_endpoints > 0 { "error" } else { "warn" }.into(),
            summary: format!(
                "同代理超载端点 {} 个，失效代理 {} 条，无代理直连号 {} 个",
                input.overloaded_proxy_endpoints,
                input.failed_proxies,
                input.direct_no_proxy_accounts
            ),
            suggestion: "建议在代理池执行坏代理平滑故障迁移，并用「最少绑号 + 低延迟」重新均衡分配".into(),
            action_tab: "accounts".into(),
            action_label: "治理代理池".into(),
        });
    } else if input.direct_no_proxy_accounts > 3 {
        score -= 6;
        checks.push(DiagnosticCheckItem {
            key: "proxy_pool".into(),
            title: "代理资产池与 IP 密度".into(),
            level: "warn".into(),
            summary: format!(
                "检测到 {} 个账号未绑定独立代理（正共享宿主机公网 IP）",
                input.direct_no_proxy_accounts
            ),
            suggestion: "多号同 IP 易触发风控连坐，建议批量从代理池分配独立住宅代理".into(),
            action_tab: "accounts".into(),
            action_label: "一键绑代理".into(),
        });
    } else {
        checks.push(DiagnosticCheckItem {
            key: "proxy_pool".into(),
            title: "代理资产池与 IP 密度".into(),
            level: "ok".into(),
            summary: "代理端点分布均衡，无撞 IP 超载与失效节点".into(),
            suggestion: "可定期点击代理池「并发测速 + 实测公网出口 IP」巡检".into(),
            action_tab: "accounts".into(),
            action_label: "代理池".into(),
        });
    }

    // 4. 托管 Bot 矩阵健康度（Token 失效 / Webhook 积压报错 / 高流失预警）
    if input.error_bots > 0 || input.webhook_backlog_bots > 0 || input.high_churn_bots > 0 {
        score -= if input.error_bots > 0 { 12 } else { 6 };
        checks.push(DiagnosticCheckItem {
            key: "bots_matrix".into(),
            title: "Telegram 多 Bot 矩阵".into(),
            level: if input.error_bots > 0 { "error" } else { "warn" }.into(),
            summary: format!(
                "共 {} 个托管 Bot：Token 异常 {} 个，Webhook 积压/报错 {} 个，拉黑高流失预警 {} 个",
                input.total_bots, input.error_bots, input.webhook_backlog_bots, input.high_churn_bots
            ),
            suggestion: "前往「TG Bot 矩阵」查看「全矩阵分析排行」、轮换失效 Token 或调整高流失 Bot 广播频次".into(),
            action_tab: "bots".into(),
            action_label: "检修 Bot".into(),
        });
    } else {
        checks.push(DiagnosticCheckItem {
            key: "bots_matrix".into(),
            title: "Telegram 多 Bot 矩阵".into(),
            level: "ok".into(),
            summary: if input.total_bots == 0 {
                "暂未录入托管 Bot（如需搭建 Bot 自动客服/群防广告可随时接入）".into()
            } else {
                format!(
                    "共 {} 个托管 Bot 状态正常（Webhook 托管 {} 个 · 待自毁队列 {} 条），无失效与高流失预警",
                    input.total_bots, input.webhook_hosted_bots, input.pending_bot_auto_deletes
                )
            },
            suggestion: "可搭配 7×24 长轮询/自托管 Webhook、群防广告与全矩阵对比分析使用".into(),
            action_tab: "bots".into(),
            action_label: "管理 Bot".into(),
        });
    }

    // 5. 定时计划与后台任务健康
    if input.failed_schedules > 0 || input.failed_tasks_24h > 0 {
        score -= 8;
        checks.push(DiagnosticCheckItem {
            key: "tasks_schedules".into(),
            title: "定时调度与后台任务".into(),
            level: "warn".into(),
            summary: format!(
                "近 24 小时异常/失败任务 {} 条，存在报错的已启用定时计划 {} 条",
                input.failed_tasks_24h, input.failed_schedules
            ),
            suggestion: "前往任务与定时恢复中心查看失败明细、排查掉线账号或点「重试失败」".into(),
            action_tab: "tasks".into(),
            action_label: "查看任务".into(),
        });
    } else {
        checks.push(DiagnosticCheckItem {
            key: "tasks_schedules".into(),
            title: "定时调度与后台任务".into(),
            level: "ok".into(),
            summary: "近 24 小时无异常中断任务，全部已启用定时计划运行健康".into(),
            suggestion: "支持容器重启后自动断点恢复与定时计划一键手动试跑".into(),
            action_tab: "tasks".into(),
            action_label: "任务中心".into(),
        });
    }

    // 6. AI 大模型与翻译引擎就绪度
    if input.ai_enabled && !input.ai_has_key {
        score -= 8;
        checks.push(DiagnosticCheckItem {
            key: "ai_engine".into(),
            title: "AI 大模型与跨境翻译".into(),
            level: "warn".into(),
            summary: "已开启 AI 翻译/回复开关，但尚未填写有效的 API Key".into(),
            suggestion: if input.is_admin {
                "前往系统设置补全 OpenAI 兼容接口 Key 并测试连通性".into()
            } else {
                "请联系超级管理员前往系统设置补全 OpenAI 兼容接口 Key".into()
            },
            action_tab: if input.is_admin { "settings" } else { "" }.into(),
            action_label: if input.is_admin { "配置 AI" } else { "" }.into(),
        });
    } else {
        checks.push(DiagnosticCheckItem {
            key: "ai_engine".into(),
            title: "AI 大模型与跨境翻译".into(),
            level: "ok".into(),
            summary: if input.ai_enabled {
                "AI 大模型与 11 语种翻译引擎已配置就绪".into()
            } else {
                "AI 引擎当前关闭（开启后可解锁 AI 客服知识库、洗稿、拟稿与 11 语种翻译）".into()
            },
            suggestion: "支持任意 OpenAI 兼容中转与本地 Ollama 模型".into(),
            action_tab: if input.is_admin { "settings" } else { "" }.into(),
            action_label: if input.is_admin { "AI 设置" } else { "" }.into(),
        });
    }

    // 7. 出站业务 Webhook 投递健康（仅管理员可见）
    if input.is_admin {
        if input.webhook_enabled && input.webhook_recent_failed > 0 {
            let fail_rate = if input.webhook_recent_total > 0 {
                (input.webhook_recent_failed * 100) / input.webhook_recent_total
            } else {
                0
            };
            score -= if fail_rate >= 50 { 10 } else { 5 };
            checks.push(DiagnosticCheckItem {
                key: "outbound_webhook".into(),
                title: "出站业务 Webhook 投递".into(),
                level: if fail_rate >= 50 { "error" } else { "warn" }.into(),
                summary: format!(
                    "最近 {} 条投递中失败 {} 条（失败率 {}%）",
                    input.webhook_recent_total, input.webhook_recent_failed, fail_rate
                ),
                suggestion: "前往系统设置检查接收端（n8n/ERP）连通性，并一键重放失败事件".into(),
                action_tab: "settings".into(),
                action_label: "排查 Webhook".into(),
            });
        } else {
            checks.push(DiagnosticCheckItem {
                key: "outbound_webhook".into(),
                title: "出站业务 Webhook 投递".into(),
                level: "ok".into(),
                summary: if input.webhook_enabled {
                    format!(
                        "出站签名 Webhook 运行稳定（近期 {} 条投递 100% 成功）",
                        input.webhook_recent_total
                    )
                } else {
                    "未启用外部出站 Webhook（可按需对接 n8n / ERP / 外部 CRM）".into()
                },
                suggestion: "支持 HMAC-SHA256 签名校验与 50 条投递流水重放".into(),
                action_tab: "settings".into(),
                action_label: "Webhook 设置".into(),
            });
        }

        // 8. 存储引擎与自动滚动备份（仅管理员可见）
        let engine = if input.is_mysql { "MySQL / MariaDB" } else { "内置 SQLite" };
        if !input.auto_backup_enabled {
            score -= 8;
            checks.push(DiagnosticCheckItem {
                key: "storage_backup".into(),
                title: "数据存储与自动滚动备份".into(),
                level: "warn".into(),
                summary: format!(
                    "当前使用 {engine}，尚未开启每日自动滚动备份（现有本地快照 {} 份）",
                    input.local_backup_count
                ),
                suggestion: "建议开启每日定时自动备份 ZIP（保留 7–14 份），防止磁盘异常丢失账号与 CRM 资产".into(),
                action_tab: "settings".into(),
                action_label: "开启自动备份".into(),
            });
        } else {
            checks.push(DiagnosticCheckItem {
                key: "storage_backup".into(),
                title: "数据存储与自动滚动备份".into(),
                level: "ok".into(),
                summary: format!(
                    "当前使用 {engine}，已开启每日自动滚动备份（已留存 {} 份本地快照）",
                    input.local_backup_count
                ),
                suggestion: "支持跨引擎 SQLite ↔ MySQL 整库备份与无损恢复".into(),
                action_tab: "settings".into(),
                action_label: "管理备份".into(),
            });
        }
    }

    // 9. 账号角色矩阵与信息源健康（仅已配置角色方案时纳入巡检，零常态噪音）
    if input.total_roles > 0 {
        if input.dead_account_roles > 0 {
            score -= 10;
            checks.push(DiagnosticCheckItem {
                key: "account_roles_health".into(),
                title: "账号角色矩阵与信息源".into(),
                level: "error".into(),
                summary: format!(
                    "有 {} 套启用中的角色方案已无健康可用执行账号（共 {} 套角色）",
                    input.dead_account_roles, input.total_roles
                ),
                suggestion: "请前往「账号角色」为失效角色换绑健康账号，避免定时排班空转".into(),
                action_tab: "roles".into(),
                action_label: "修复角色".into(),
            });
        } else if input.role_conflicts_high > 0
            || input.broken_role_sources > 0
            || input.pending_role_drafts > 0
        {
            score -= 5;
            let mut notes = Vec::new();
            if input.role_conflicts_high > 0 {
                notes.push(format!("{} 个账号存在拉群+活跃角色混用冲突", input.role_conflicts_high));
            }
            if input.broken_role_sources > 0 {
                notes.push(format!("{} 个收集员信息源连续抓取失败", input.broken_role_sources));
            }
            if input.pending_role_drafts > 0 {
                notes.push(format!("{} 份每日简报草稿待人工审核发布", input.pending_role_drafts));
            }
            checks.push(DiagnosticCheckItem {
                key: "account_roles_health".into(),
                title: "账号角色矩阵与信息源".into(),
                level: "warn".into(),
                summary: notes.join("；"),
                suggestion: "建议及时前往「账号角色」隔离拉群/暖群账号、修复异常源或审核待发简报".into(),
                action_tab: "roles".into(),
                action_label: "查看角色矩阵".into(),
            });
        } else {
            checks.push(DiagnosticCheckItem {
                key: "account_roles_health".into(),
                title: "账号角色矩阵与信息源".into(),
                level: "ok".into(),
                summary: format!(
                    "全部 {} 套账号角色方案执行账号健康，无冲突与异常信息源",
                    input.total_roles
                ),
                suggestion: "继续保持拉群号与活跃号职责隔离与随机抖动排班".into(),
                action_tab: "roles".into(),
                action_label: "管理角色".into(),
            });
        }
    }

    let ok_count = checks.iter().filter(|c| c.level == "ok").count();
    let warn_count = checks.iter().filter(|c| c.level == "warn").count();
    let error_count = checks.iter().filter(|c| c.level == "error").count();
    let final_score = score.clamp(0, 100) as u32;
    let overall = if error_count > 0 || final_score < 60 {
        "critical"
    } else if warn_count > 0 || final_score < 90 {
        "degraded"
    } else {
        "healthy"
    }
    .to_string();

    SystemDiagnosticsReport {
        score: final_score,
        overall,
        ok_count,
        warn_count,
        error_count,
        checked_at: crate::storage::now_str(),
        checks,
    }
}

/// 判断定时计划最近一次执行状态文本是否代表真实失败/异常：
/// - 自动排除 `"失败 0"` / `"异常 0"` / `"失败:0"` 等健康统计摘要，防止正常完成的 `bot_broadcast` / `bot_sync` 被误报；
/// - 精准捕获 `"失败 1"`、`"异常 2"`、`"启动失败"`、`"触发失败"`、`"Token异常"`、`"连接异常"` 等真实故障。
pub(crate) fn is_scheduled_job_last_status_failed(last_status: &str) -> bool {
    let s = last_status.trim();
    if s.is_empty() {
        return false;
    }
    for kw in ["失败", "异常"] {
        let mut rest = s;
        while let Some(idx) = rest.find(kw) {
            let after = &rest[idx + kw.len()..];
            let trimmed = after.trim_start_matches(|c: char| {
                c.is_whitespace() || c == ':' || c == '：' || c == '='
            });
            let digits_len = trimmed
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digits_len > 0 {
                let num = trimmed[..digits_len].parse::<u64>().unwrap_or(1);
                if num > 0 {
                    return true;
                }
            } else {
                return true;
            }
            rest = after;
        }
    }
    false
}

/// 全站 8 维一键运维健康体检接口（`GET /api/system/diagnostics`，严格遵守 RBAC 与账号标签多租户隔离）。
pub async fn system_diagnostics_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<SystemDiagnosticsReport>> {
    use std::collections::HashSet;
    let storage = state.storage.clone();
    let cfg = state.config.clone();
    let principal_b = principal.clone();
    let report = tokio::task::spawn_blocking(move || -> AppResult<SystemDiagnosticsReport> {
        let is_admin = principal_b.role == "admin";
        let settings = storage.get_settings().unwrap_or_default();
        let all_accounts = storage.list_accounts().unwrap_or_default();
        let scoped_accounts: Vec<crate::models::AccountRecord> = all_accounts
            .into_iter()
            .filter(|a| principal_b.allows_account(a))
            .collect();
        let allowed_acc_ids: HashSet<String> =
            scoped_accounts.iter().map(|a| a.id.clone()).collect();

        let total_accounts = scoped_accounts.len();
        let mut healthy_accounts = 0usize;
        let mut invalid_accounts = 0usize;
        let mut frozen_accounts = 0usize;
        let mut restricted_accounts = 0usize;
        let mut direct_no_proxy_accounts = 0usize;
        for a in &scoped_accounts {
            let is_dead = match a.status.as_str() {
                "登录失效" => {
                    invalid_accounts += 1;
                    true
                }
                "疑似冻结" => {
                    frozen_accounts += 1;
                    true
                }
                _ => {
                    healthy_accounts += 1;
                    false
                }
            };
            if !is_dead
                && crate::models::is_restricted_account_status(&a.restriction_status)
            {
                restricted_accounts += 1;
            }
            if !is_dead
                && (a.connection.mode == crate::models::ConnectionMode::Direct
                    || (a.connection.mode == crate::models::ConnectionMode::Global
                        && (!settings.proxy_mode.eq_ignore_ascii_case("proxy")
                            || settings.proxy_host.trim().is_empty()
                            || settings.proxy_port == 0))
                    || (a.connection.mode == crate::models::ConnectionMode::Proxy
                        && (a.connection.addr.trim().is_empty() || a.connection.port == 0)))
            {
                direct_no_proxy_accounts += 1;
            }
        }
        let overloaded_proxy_endpoints =
            crate::storage::Storage::count_overloaded_proxy_endpoints(&scoped_accounts, &settings);
        let failed_proxies = if principal_b.is_account_scoped() {
            let scoped_active_eps: HashSet<String> = scoped_accounts
                .iter()
                .filter(|a| proxies::is_account_active_for_proxy_routing(a))
                .filter_map(|a| proxies::account_proxy_endpoint_key(&a.connection))
                .collect();
            storage
                .list_proxy_pool()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p.status == "failed" && scoped_active_eps.contains(&p.endpoint_key()))
                .count()
        } else {
            storage
                .list_proxy_pool()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p.status == "failed")
                .count()
        };

        let scoped_bots: Vec<crate::models::ManagedBotRecord> = storage
            .list_managed_bots()
            .unwrap_or_default()
            .into_iter()
            .filter(|b| crate::api::bots::principal_allows_bot(&principal_b, b))
            .collect();
        let total_bots = scoped_bots.len();
        let error_bots = scoped_bots
            .iter()
            .filter(|b| matches!(b.status.as_str(), "Token异常" | "连接异常"))
            .count();
        let webhook_backlog_bots = scoped_bots
            .iter()
            .filter(|b| b.webhook_pending_count > 20 || !b.webhook_last_error.trim().is_empty())
            .count();
        let webhook_hosted_bots = scoped_bots
            .iter()
            .filter(|b| b.status != "Token异常" && !b.webhook_url.trim().is_empty())
            .count();
        let allowed_bot_ids: HashSet<String> = scoped_bots.iter().map(|b| b.id.clone()).collect();
        let scoped_bot_subs: Vec<crate::models::BotSubscriberRecord> = storage
            .list_all_bot_subscribers()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| allowed_bot_ids.contains(&s.bot_id))
            .collect();
        let high_churn_bots = crate::telegram::bot_ops::compute_bot_matrix_analytics(
            &scoped_bots,
            &scoped_bot_subs,
            &HashSet::new(),
        )
        .high_churn_bots;
        let pending_bot_auto_deletes = crate::scheduler::list_pending_bot_auto_deletes(&storage)
            .into_iter()
            .filter(|item| allowed_bot_ids.contains(&item.bot_id))
            .count();

        let cutoff_24h = (chrono::Local::now() - chrono::Duration::hours(24))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let failed_tasks_24h = storage
            .list_tasks(None)
            .unwrap_or_default()
            .into_iter()
            .filter(|t| {
                task_allowed_for_principal_with_storage(&storage, t, &principal_b, &allowed_acc_ids)
            })
            .take(200)
            .filter(|t| {
                matches!(
                    t.status.as_str(),
                    "异常结束" | "账号异常停止" | "连接异常停止" | "限流停止" | "失败" | "失败停止"
                ) && t.updated_at >= cutoff_24h
            })
            .count();
        let failed_schedules = storage
            .list_scheduled_jobs()
            .unwrap_or_default()
            .into_iter()
            .filter(|j| {
                j.enabled
                    && templates_schedules::schedule_allowed_for_principal_with_storage(
                        &storage,
                        &j.job_type,
                        &j.payload,
                        &principal_b,
                        &allowed_acc_ids,
                    )
                    && is_scheduled_job_last_status_failed(&j.last_status)
            })
            .count();

        let webhook_logs = if is_admin {
            crate::notify::list_webhook_deliveries()
        } else {
            Vec::new()
        };
        let recent_20: Vec<_> = webhook_logs.into_iter().take(20).collect();
        let webhook_recent_total = recent_20.len();
        // 已成功自动重试或手动重放补发（replayed == true）的旧失败流水不再重复触发告警扣分
        let webhook_recent_failed = recent_20.iter().filter(|w| !w.ok && !w.replayed).count();

        let local_backup_count = if is_admin {
            let bdir = cfg.backups_dir();
            std::fs::read_dir(bdir)
                .ok()
                .map(|rd| {
                    rd.filter_map(Result::ok)
                        .filter(|e| {
                            e.file_type().map(|ft| ft.is_file()).unwrap_or(false)
                                && e.file_name()
                                    .to_str()
                                    .is_some_and(|n| logs_backup::validate_backup_filename(n).is_ok())
                        })
                        .count()
                })
                .unwrap_or(0)
        } else {
            0
        };

        let (
            total_roles,
            dead_account_roles,
            role_conflicts_high,
            broken_role_sources,
            pending_role_drafts,
        ) = if principal_b.role != "support" {
            let visible_roles: Vec<_> = storage
                .list_account_roles()
                .unwrap_or_default()
                .into_iter()
                .filter(|r| {
                    crate::api::roles::role_visible_to_principal(r, &principal_b, &allowed_acc_ids)
                })
                .collect();
            let healthy_acc_set: HashSet<String> = scoped_accounts
                .iter()
                .filter(|a| !matches!(a.status.as_str(), "登录失效" | "疑似冻结"))
                .map(|a| a.id.clone())
                .collect();
            let dead_roles = visible_roles
                .iter()
                .filter(|r| {
                    r.enabled
                        && !r
                            .account_ids
                            .iter()
                            .any(|aid| healthy_acc_set.contains(aid.trim()))
                })
                .count();
            let acc_labels: std::collections::HashMap<String, String> = scoped_accounts
                .iter()
                .map(|a| (a.id.clone(), a.display_label()))
                .collect();
            let high_conflicts =
                crate::api::roles::detect_account_role_conflicts(&visible_roles, &acc_labels)
                    .into_iter()
                    .filter(|c| c["severity"] == "high")
                    .count();
            let vis_role_ids: HashSet<String> = visible_roles.iter().map(|r| r.id.clone()).collect();
            let broken_sources = storage
                .list_all_role_source_health()
                .unwrap_or_default()
                .into_iter()
                .filter(|(rid, _)| vis_role_ids.contains(rid))
                .flat_map(|(_, recs)| recs)
                .filter(|rec| rec.consecutive_failures >= 2)
                .count();
            let pending_drafts = storage
                .list_role_digest_drafts()
                .unwrap_or_default()
                .into_iter()
                .filter(|d| d.status == "pending" && vis_role_ids.contains(&d.role_id))
                .count();
            (
                visible_roles.len(),
                dead_roles,
                high_conflicts,
                broken_sources,
                pending_drafts,
            )
        } else {
            (0, 0, 0, 0, 0)
        };

        let input = SystemDiagnosticsInput {
            is_admin,
            is_default_password: is_admin
                && principal_b.is_primary_admin
                && principal_b.api_key_id.is_none()
                && is_using_default_password(&cfg, &storage),
            total_accounts,
            healthy_accounts,
            invalid_accounts,
            frozen_accounts,
            restricted_accounts,
            direct_no_proxy_accounts,
            failed_proxies,
            overloaded_proxy_endpoints,
            total_bots,
            error_bots,
            webhook_backlog_bots,
            webhook_hosted_bots,
            high_churn_bots,
            pending_bot_auto_deletes,
            failed_tasks_24h,
            failed_schedules,
            ai_enabled: settings.translate_enabled,
            ai_has_key: !settings.translate_api_key.trim().is_empty(),
            webhook_enabled: !settings.event_webhook_url.trim().is_empty(),
            webhook_recent_total,
            webhook_recent_failed,
            is_mysql: storage.is_mysql(),
            auto_backup_enabled: settings.auto_backup_enabled,
            local_backup_count,
            total_roles,
            dead_account_roles,
            role_conflicts_high,
            broken_role_sources,
            pending_role_drafts,
        };
        Ok(evaluate_system_diagnostics(&input))
    })
    .await
    .map_err(|e| AppError::internal(format!("系统体检线程异常: {e}")))??;

    Ok(Json(report))
}

