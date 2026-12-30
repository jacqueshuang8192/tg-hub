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
    import_proxies, list_proxies, migrate_proxies_batch, patrol_proxies_now, probe_proxy_exit_ips,
    prune_failed_proxies, rebalance_overloaded_proxies, replace_failed_proxies,
    sync_proxies_from_accounts, test_proxies, update_proxy,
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
            let inbox_unread_count = storage.count_bot_chat_unread_for_bots(&scoped_bot_ids);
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
                "inbox_unread_count": inbox_unread_count,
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
        let omni_summary = {
            let vis_inboxes: Vec<_> = storage
                .list_omni_inboxes()
                .unwrap_or_default()
                .into_iter()
                .filter(|i| {
                    crate::api::omnichannel::inbox_visible_to_principal(&principal_for_dash, i)
                })
                .collect();
            let vis_inbox_ids: std::collections::HashSet<&str> =
                vis_inboxes.iter().map(|i| i.id.as_str()).collect();
            let inboxes_active = vis_inboxes
                .iter()
                .filter(|i| i.enabled && !i.is_error_status())
                .count();
            let inboxes_error = vis_inboxes
                .iter()
                .filter(|i| i.enabled && i.is_error_status())
                .count();
            let mut open_convs = 0usize;
            let mut pending_convs = 0usize;
            let mut snoozed_convs = 0usize;
            let mut unassigned_convs = 0usize;
            let mut unread_msgs = 0u64;
            let mut csat_sum = 0u64;
            let mut csat_cnt = 0usize;
            let mut by_channel: std::collections::HashMap<
                crate::models::OmniChannelType,
                (usize, usize, u64),
            > = std::collections::HashMap::new();
            for inbox in &vis_inboxes {
                by_channel.entry(inbox.channel_type).or_default().0 += 1;
            }
            let inbox_ch_map: std::collections::HashMap<&str, crate::models::OmniChannelType> =
                vis_inboxes
                    .iter()
                    .map(|i| (i.id.as_str(), i.channel_type))
                    .collect();
            let mut contact_ids = std::collections::HashSet::new();
            let mut visible_convs = Vec::new();
            for c in storage.list_omni_conversations().unwrap_or_default() {
                if !vis_inbox_ids.contains(c.inbox_id.as_str()) {
                    continue;
                }
                contact_ids.insert(c.contact_id.clone());
                unread_msgs = unread_msgs.saturating_add(u64::from(c.unread_count));
                match c.status.as_str() {
                    "open" => {
                        open_convs += 1;
                        if c.assignee.trim().is_empty() {
                            unassigned_convs += 1;
                        }
                    }
                    "pending" => pending_convs += 1,
                    "snoozed" => snoozed_convs += 1,
                    _ => {}
                }
                if let Some(r) = c.csat_rating {
                    if (1..=5).contains(&r) {
                        csat_sum += u64::from(r);
                        csat_cnt += 1;
                    }
                }
                if let Some(&ct) = inbox_ch_map.get(c.inbox_id.as_str()) {
                    let e = by_channel.entry(ct).or_default();
                    if c.status != "resolved" {
                        e.1 += 1;
                    }
                    e.2 = e.2.saturating_add(u64::from(c.unread_count));
                }
                visible_convs.push(c);
            }
            let sla_overdue_convs = crate::scheduler::find_overdue_omni_conversations(
                &visible_convs,
                chrono::Local::now().naive_local(),
                30,
                &std::collections::HashSet::new(),
            )
            .len();
            let mut channels_vec: Vec<_> = by_channel.into_iter().collect();
            channels_vec.sort_by(|a, b| b.1.2.cmp(&a.1.2).then_with(|| b.1.1.cmp(&a.1.1)));
            let channels_json: Vec<serde_json::Value> = channels_vec
                .into_iter()
                .map(|(ct, (ibx, opn, unr))| {
                    json!({
                        "channel_type": ct,
                        "label": ct.display_name(),
                        "inboxes": ibx,
                        "open": opn,
                        "unread": unr,
                    })
                })
                .collect();
            let avg_csat = if csat_cnt > 0 {
                Some(((csat_sum as f64) / (csat_cnt as f64) * 10.0).round() / 10.0)
            } else {
                None
            };
            json!({
                "inboxes_total": vis_inboxes.len(),
                "inboxes_active": inboxes_active,
                "inboxes_error": inboxes_error,
                "open_conversations": open_convs,
                "pending_conversations": pending_convs,
                "snoozed_conversations": snoozed_convs,
                "unassigned_conversations": unassigned_convs,
                "sla_overdue_conversations": sla_overdue_convs,
                "unread_messages": unread_msgs,
                "avg_csat": avg_csat,
                "csat_count": csat_cnt,
                "contacts_total": contact_ids.len(),
                "channels": channels_json,
            })
        };
        let phone_resolve_summary = if is_support {
            None
        } else {
            let all_res = storage
                .list_all_phone_resolve_results()
                .unwrap_or_default();
            let mut tasks_count = 0usize;
            let mut total_checked = 0usize;
            let mut matched = 0usize;
            let mut with_username = 0usize;
            let mut popular_contacts = 0usize;
            for (tid, rows) in all_res {
                if is_scoped_non_admin && !allowed_task_ids.contains(&tid) {
                    continue;
                }
                if rows.is_empty() {
                    continue;
                }
                tasks_count += 1;
                total_checked += rows.len();
                for r in rows {
                    if r.status == "matched" {
                        matched += 1;
                        if !r.username.trim().is_empty() {
                            with_username += 1;
                        }
                    }
                    if r.popular_importers > 0 {
                        popular_contacts += 1;
                    }
                }
            }
            Some(json!({
                "tasks_count": tasks_count,
                "total_checked": total_checked,
                "matched": matched,
                "with_username": with_username,
                "popular_contacts": popular_contacts,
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
            "omni_summary": omni_summary,
            "phone_resolve_summary": phone_resolve_summary,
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

pub(crate) fn ensure_task_record_allowed(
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

pub(crate) fn ensure_task_id_allowed(
    state: &AppState,
    principal: &AuthPrincipal,
    id: &str,
) -> AppResult<()> {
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
        "retry_failed" => "retry_failed",
        _ => {
            return Err(AppError::bad_request(
                "不支持的批量任务操作，请使用 stop、resume、retry_failed 或 delete",
            ));
        }
    };
    if action == "retry_failed" && req.task_ids.len() > 20 {
        return Err(AppError::bad_request(
            "单次批量重跑失败项最多支持 20 条任务，防止突发流量触发风控",
        ));
    }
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
                "retry_failed" => {
                    for task in &existing_tasks {
                        if state_b.tasks.is_running(&task.id) || task.failed == 0 {
                            skipped += 1;
                            continue;
                        }
                        match state_b.tasks.retry_failed_task(&task.id) {
                            Ok(_) => succeeded += 1,
                            Err(AppError::BadRequest(_))
                            | Err(AppError::NotFound(_))
                            | Err(AppError::Conflict(_)) => skipped += 1,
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
            "retry_failed" => (
                "批量重跑失败项",
                format!("已批量对 {succeeded} 条勾选任务启动仅重跑失败项（跳过不适用 {skipped} 项）"),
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
    pub circuit_broken_schedules: usize,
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
    pub targetless_account_roles: usize,
    pub role_schedule_blocked: usize,
    pub role_conflicts_high: usize,
    pub role_membership_gaps: usize,
    pub broken_role_sources: usize,
    pub pending_role_drafts: usize,
    pub bot_inbox_unread: usize,
    pub unmatched_high_freq_queries: usize,
    pub broken_relay_sources: usize,
    pub cooling_hot_leads: usize,
    pub quota_exhausted_accounts: usize,
    pub depleted_standby_pools: usize,
    pub depleted_standby_tags: Vec<String>,
    pub omni_total_inboxes: usize,
    pub omni_error_inboxes: usize,
    pub omni_unassigned_open: usize,
    pub omni_unread_messages: usize,
    pub omni_sla_overdue: usize,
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
    if input.failed_schedules > 0 || input.circuit_broken_schedules > 0 || input.failed_tasks_24h > 0 {
        score -= 8;
        let cb_hint = if input.circuit_broken_schedules > 0 {
            format!("（其中 {} 条因连败已自动熔断暂停）", input.circuit_broken_schedules)
        } else {
            String::new()
        };
        checks.push(DiagnosticCheckItem {
            key: "tasks_schedules".into(),
            title: "定时调度与后台任务".into(),
            level: if input.circuit_broken_schedules > 0 { "error" } else { "warn" }.into(),
            summary: format!(
                "近 24 小时异常/失败任务 {} 条，存在报错/熔断的定时计划 {} 条{cb_hint}",
                input.failed_tasks_24h,
                input.failed_schedules.max(input.circuit_broken_schedules)
            ),
            suggestion: "前往任务与定时恢复中心排查失败明细、修复号池/目标配置后重新启用或点「重试失败」".into(),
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
        } else if input.targetless_account_roles > 0
            || input.role_schedule_blocked > 0
            || input.role_conflicts_high > 0
            || input.role_membership_gaps > 0
            || input.broken_role_sources > 0
            || input.pending_role_drafts > 0
        {
            score -= 5;
            let mut notes = Vec::new();
            if input.targetless_account_roles > 0 {
                notes.push(format!(
                    "{} 套启用角色尚未绑定负责目标群",
                    input.targetless_account_roles
                ));
            }
            if input.role_membership_gaps > 0 {
                notes.push(format!(
                    "{} 处启用角色执行号尚未加入其负责的目标群",
                    input.role_membership_gaps
                ));
            }
            if input.role_schedule_blocked > 0 {
                notes.push(format!(
                    "{} 个定时时段落在角色活跃时段外将永不触发",
                    input.role_schedule_blocked
                ));
            }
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

    // 10. 实时客服积压、自动回复高频盲区、频道搬运死源、高意向线索降温、配额触顶与热备池枯竭雷达（仅实际存在瓶颈时浮出，零常态噪音）
    if input.broken_relay_sources > 0
        || input.bot_inbox_unread >= 5
        || input.unmatched_high_freq_queries > 0
        || input.cooling_hot_leads > 0
        || input.quota_exhausted_accounts > 0
        || input.depleted_standby_pools > 0
    {
        let mut notes = Vec::new();
        if input.broken_relay_sources > 0 {
            notes.push(format!(
                "{} 个 7×24 频道搬运监听源连续拉取报错",
                input.broken_relay_sources
            ));
        }
        if input.depleted_standby_pools > 0 {
            let sample = if input.depleted_standby_tags.is_empty() {
                String::new()
            } else {
                format!(
                    "（{}）",
                    input
                        .depleted_standby_tags
                        .iter()
                        .take(3)
                        .map(|t| format!("#{t}"))
                        .collect::<Vec<_>>()
                        .join("、")
                )
            };
            notes.push(format!(
                "{} 个在用热备替补池已无健康可用号{sample}",
                input.depleted_standby_pools
            ));
        }
        if input.bot_inbox_unread >= 5 {
            notes.push(format!(
                "托管 Bot 客服台积压 {} 条未读客户消息",
                input.bot_inbox_unread
            ));
        }
        if input.unmatched_high_freq_queries > 0 {
            notes.push(format!(
                "{} 类客户高频提问（≥3次）未命中自动回复规则",
                input.unmatched_high_freq_queries
            ));
        }
        if input.cooling_hot_leads > 0 {
            notes.push(format!(
                "{} 位高意向/已回复 CRM 线索已沉默超 48h 未跟进",
                input.cooling_hot_leads
            ));
        }
        if input.quota_exhausted_accounts > 0 {
            notes.push(format!(
                "{} 个健康账号今日安全配额已触顶",
                input.quota_exhausted_accounts
            ));
        }
        if input.broken_relay_sources > 0 {
            score -= 8;
            checks.push(DiagnosticCheckItem {
                key: "live_ops_radar".into(),
                title: "实时运营盲区与商机护栏巡检".into(),
                level: "error".into(),
                summary: notes.join("；"),
                suggestion: "请前往「频道搬运 → 监听源健康诊断」剔除失联源频道或更换读取号".into(),
                action_tab: "channel_relay".into(),
                action_label: "诊断搬运源".into(),
            });
        } else {
            score -= 4;
            let (action_tab, action_label, suggestion) = if input.depleted_standby_pools > 0 {
                (
                    "accounts",
                    "补充热备号池",
                    "在用定时任务/搬运/角色所依赖的热备标签已无健康替补号，建议立即前往「账号管理」为健康账号补打对应热备标签",
                )
            } else if input.bot_inbox_unread >= 5 {
                (
                    "bots",
                    "进入 Bot 客服台",
                    "建议进入「Bot 矩阵 → 客服对话台」及时回复未读客户消息",
                )
            } else if input.unmatched_high_freq_queries > 0 {
                (
                    "auto_reply",
                    "查看盲区雷达",
                    "建议打开「AI 自动回复 → 未命中盲区雷达」一键转建回复规则或补入知识库",
                )
            } else if input.cooling_hot_leads > 0 {
                (
                    "leads",
                    "唤醒高意向线索",
                    "建议前往「线索 CRM」跟进已沉默的高意向/已回复客户，或开启高意向优先定时追单防商机流失",
                )
            } else {
                (
                    "accounts",
                    "查看触顶账号",
                    "部分健康账号今日已达全局每日安全配额上限，可前往「账号管理」查看明细或调配备用号池",
                )
            };
            checks.push(DiagnosticCheckItem {
                key: "live_ops_radar".into(),
                title: "实时运营盲区与商机护栏巡检".into(),
                level: "warn".into(),
                summary: notes.join("；"),
                suggestion: suggestion.into(),
                action_tab: action_tab.into(),
                action_label: action_label.into(),
            });
        }
    }

    // 11. 全渠道社媒收件箱连通与客服积压（仅已接入至少 1 个全渠道收件箱时纳入巡检，零常态噪音）
    if input.omni_total_inboxes > 0 {
        if input.omni_error_inboxes > 0 {
            score -= 8;
            checks.push(DiagnosticCheckItem {
                key: "omni_channels_health".into(),
                title: "全渠道社媒收件箱连通与接待".into(),
                level: "error".into(),
                summary: format!(
                    "共接入 {} 个社媒渠道，其中 {} 个收件箱凭证或连通异常（当前积压 {} 条未读 / {} 个未认领 / {} 个超 30m 未回复）",
                    input.omni_total_inboxes,
                    input.omni_error_inboxes,
                    input.omni_unread_messages,
                    input.omni_unassigned_open,
                    input.omni_sla_overdue
                ),
                suggestion: "请前往「全渠道社媒 → 渠道接入」核对 Token/Webhook 配置并执行连通测试".into(),
                action_tab: "omnichannel".into(),
                action_label: "修复社媒渠道".into(),
            });
        } else if input.omni_sla_overdue > 0 {
            score -= 6;
            checks.push(DiagnosticCheckItem {
                key: "omni_channels_health".into(),
                title: "全渠道社媒收件箱连通与接待".into(),
                level: "warn".into(),
                summary: format!(
                    "全部 {} 个社媒渠道连通正常，但有 {} 个客户会话已等待超 30 分钟未回复（累计未读 {} 条 / 未认领 {} 个）",
                    input.omni_total_inboxes,
                    input.omni_sla_overdue,
                    input.omni_unread_messages,
                    input.omni_unassigned_open
                ),
                suggestion: "请立即前往「全渠道社媒收件箱」点击「认领下一条」或用 AI 拟稿/快捷宏优先响应超时客户".into(),
                action_tab: "omnichannel".into(),
                action_label: "响应超时客户".into(),
            });
        } else if input.omni_unassigned_open >= 3 || input.omni_unread_messages >= 5 {
            score -= 4;
            checks.push(DiagnosticCheckItem {
                key: "omni_channels_health".into(),
                title: "全渠道社媒收件箱连通与接待".into(),
                level: "warn".into(),
                summary: format!(
                    "全部 {} 个社媒渠道连通正常，但当前积压 {} 条未读消息与 {} 个未认领待处理会话",
                    input.omni_total_inboxes,
                    input.omni_unread_messages,
                    input.omni_unassigned_open
                ),
                suggestion: "建议立即进入「全渠道社媒收件箱」认领未分配会话或使用批量处置/快捷宏清零积压".into(),
                action_tab: "omnichannel".into(),
                action_label: "进入全渠道客服".into(),
            });
        } else {
            checks.push(DiagnosticCheckItem {
                key: "omni_channels_health".into(),
                title: "全渠道社媒收件箱连通与接待".into(),
                level: "ok".into(),
                summary: format!(
                    "已接入 {} 个社媒渠道均运行正常，未读 {} 条 / 未认领 {} 个",
                    input.omni_total_inboxes,
                    input.omni_unread_messages,
                    input.omni_unassigned_open
                ),
                suggestion: "支持 AI 知识库拟稿、会话摘要与一键多动作客服宏提效".into(),
                action_tab: "omnichannel".into(),
                action_label: "查看全渠道".into(),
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
/// 扫描所有在用业务（启用定时计划、频道搬运预设、运行中任务、启用账号角色）所依赖的热备标签 (`standby_tag`)，
/// 返回健康可用热备号数量为 0 的枯竭热备池列表 `(展示标签名, 依赖业务数)`（按依赖数降序）。
pub(crate) fn detect_depleted_standby_pools(
    accounts: &[crate::models::AccountRecord],
    schedules: &[crate::models::ScheduledJob],
    relay_presets: &[crate::models::RelayPreset],
    running_tasks: &[crate::models::TaskRecord],
    roles: &[crate::models::AccountRoleProfile],
) -> Vec<(String, usize)> {
    use std::collections::{HashMap, HashSet};
    let mut demanded: HashMap<String, (String, usize)> = HashMap::new();
    let mut record_tag = |raw: &str| {
        let clean = raw.trim().trim_start_matches('#').trim();
        if clean.is_empty() {
            return;
        }
        let key = clean.to_ascii_lowercase();
        let entry = demanded
            .entry(key)
            .or_insert_with(|| (clean.to_string(), 0));
        entry.1 += 1;
    };
    for j in schedules {
        if !j.enabled {
            continue;
        }
        if let Some(t) = j.payload.get("standby_tag").and_then(|v| v.as_str()) {
            record_tag(t);
        }
    }
    for p in relay_presets {
        record_tag(&p.standby_tag);
    }
    for t in running_tasks {
        if !matches!(t.status.as_str(), "执行中" | "正在停止") {
            continue;
        }
        if let Some(tag) = t.config.get("standby_tag").and_then(|v| v.as_str()) {
            record_tag(tag);
        }
    }
    for r in roles {
        if !r.enabled {
            continue;
        }
        record_tag(&r.standby_tag);
        record_tag(&r.invite_standby_tag);
    }
    if demanded.is_empty() {
        return Vec::new();
    }

    let mut healthy_by_tag: HashMap<String, usize> = HashMap::new();
    for acc in accounts {
        // 与运行时 pick_standby_account 100% 同口径：仅 status == "可用" 且未受限的账号可作为热备替补
        if acc.status != "可用"
            || crate::models::is_restricted_account_status(&acc.restriction_status)
        {
            continue;
        }
        let mut seen_acc_tags: HashSet<String> = HashSet::new();
        for tg in &acc.tags {
            let k = tg.trim().trim_start_matches('#').trim().to_ascii_lowercase();
            if !k.is_empty() && seen_acc_tags.insert(k.clone()) {
                *healthy_by_tag.entry(k).or_insert(0) += 1;
            }
        }
    }

    let mut depleted: Vec<(String, usize)> = demanded
        .into_iter()
        .filter(|(k, _)| healthy_by_tag.get(k).copied().unwrap_or(0) == 0)
        .map(|(_, (display, consumers))| (display, consumers))
        .collect();
    depleted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    depleted
}

/// 统计指定账号集合与可见角色集合下的「启用角色健康执行号尚未加入目标群」总缺口数（供体检、经营报告、日报与 Prometheus 复用）。
pub(crate) fn count_role_membership_gaps(
    storage: &crate::storage::Storage,
    accounts: &[crate::models::AccountRecord],
    roles: &[crate::models::AccountRoleProfile],
) -> usize {
    use std::collections::{HashMap, HashSet};
    if roles.is_empty() || accounts.is_empty() {
        return 0;
    }
    let healthy_set: HashSet<String> = accounts
        .iter()
        .filter(|a| !matches!(a.status.as_str(), "登录失效" | "疑似冻结"))
        .map(|a| a.id.clone())
        .collect();
    let acc_labels: HashMap<String, String> = accounts
        .iter()
        .map(|a| (a.id.clone(), a.display_label()))
        .collect();
    let mut joined_by_acc: HashMap<String, HashSet<i64>> = HashMap::new();
    let mut group_unames: HashMap<i64, String> = HashMap::new();
    for acc in accounts {
        if let Ok(Some((_, complete, _, gs))) = storage.get_joined_groups_cache(&acc.id) {
            for g in &gs {
                if !g.username.trim().is_empty() {
                    group_unames
                        .entry(g.id)
                        .or_insert_with(|| g.username.trim().trim_start_matches('@').to_string());
                }
            }
            if complete && !gs.is_empty() {
                joined_by_acc.insert(acc.id.clone(), gs.into_iter().map(|g| g.id).collect());
            }
        }
    }
    crate::api::roles::detect_role_membership_gaps(
        roles,
        &healthy_set,
        &acc_labels,
        &joined_by_acc,
        &group_unames,
    )
    .values()
    .map(Vec::len)
    .sum()
}

/// 统计活跃账号中今日已触及任一安全配额上限（私信/群发/加群/拉人，自动计入新号前 7 天爬坡限额）的数量。
pub(crate) fn count_quota_exhausted_accounts(
    accounts: &[crate::models::AccountRecord],
    today_quotas: &std::collections::HashMap<String, crate::models::DailyQuotaRow>,
    settings: &crate::models::AppSettings,
    now_local: chrono::NaiveDateTime,
) -> usize {
    accounts
        .iter()
        .filter(|a| !matches!(a.status.as_str(), "登录失效" | "疑似冻结"))
        .filter(|a| {
            let Some(q) = today_quotas.get(&a.id) else {
                return false;
            };
            let checks = [
                (q.direct_sent, settings.global_daily_direct_limit),
                (q.broadcast_sent, settings.global_daily_broadcast_limit),
                (q.group_joins, settings.global_daily_join_limit),
                (q.group_invites, settings.global_daily_invite_limit),
            ];
            checks.into_iter().any(|(used, gcap)| {
                if gcap == 0 {
                    return false;
                }
                let eff = crate::models::effective_account_daily_limit(
                    0, gcap, a, settings, now_local,
                );
                eff > 0 && used >= eff
            })
        })
        .count()
}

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
        let mut failed_schedules = 0usize;
        let mut circuit_broken_schedules = 0usize;
        for j in storage.list_scheduled_jobs().unwrap_or_default() {
            if !templates_schedules::schedule_allowed_for_principal_with_storage(
                &storage,
                &j.job_type,
                &j.payload,
                &principal_b,
                &allowed_acc_ids,
            ) {
                continue;
            }
            let is_cb = !j.enabled && j.last_status.contains("自动熔断暂停");
            if is_cb {
                circuit_broken_schedules += 1;
                failed_schedules += 1;
            } else if j.enabled && is_scheduled_job_last_status_failed(&j.last_status) {
                failed_schedules += 1;
            }
        }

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
            targetless_account_roles,
            role_schedule_blocked,
            role_conflicts_high,
            role_membership_gaps,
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
            let targetless_roles = visible_roles
                .iter()
                .filter(|r| {
                    r.enabled
                        && r.target_groups.is_empty()
                        && !(r.role_type == "inviter" && !r.invite_group_link.trim().is_empty())
                })
                .count();
            let blocked_slots: HashSet<(String, String)> =
                crate::tasks::workers::role_tasks::build_role_schedule_timeline(
                    &visible_roles,
                    chrono::Local::now().naive_local(),
                    10,
                )
                .0
                .into_iter()
                .filter(|s| s.state == "blocked")
                .map(|s| (s.role_id, s.slot_hm))
                .collect();
            let acc_labels: std::collections::HashMap<String, String> = scoped_accounts
                .iter()
                .map(|a| (a.id.clone(), a.display_label()))
                .collect();
            let high_conflicts =
                crate::api::roles::detect_account_role_conflicts(&visible_roles, &acc_labels)
                    .into_iter()
                    .filter(|c| c["severity"] == "high")
                    .count();
            let membership_gaps_cnt =
                count_role_membership_gaps(&storage, &scoped_accounts, &visible_roles);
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
                targetless_roles,
                blocked_slots.len(),
                high_conflicts,
                membership_gaps_cnt,
                broken_sources,
                pending_drafts,
            )
        } else {
            (0, 0, 0, 0, 0, 0, 0, 0)
        };

        let bot_inbox_unread = if principal_b.role != "support" && !allowed_bot_ids.is_empty() {
            let bid_refs: HashSet<&str> = allowed_bot_ids.iter().map(String::as_str).collect();
            storage.count_bot_chat_unread_for_bots(&bid_refs)
        } else {
            0
        };
        let is_scoped = principal_b.is_account_scoped();
        let unmatched_high_freq_queries = storage
            .list_auto_reply_unmatched()
            .unwrap_or_default()
            .into_iter()
            .filter(|x| {
                x.hit_count >= 3
                    && (!is_scoped
                        || (!x.last_account_id.is_empty()
                            && allowed_acc_ids.contains(&x.last_account_id)))
            })
            .count();
        let broken_relay_sources = if principal_b.role != "support" {
            storage
                .list_relay_source_health()
                .unwrap_or_default()
                .into_iter()
                .filter(|x| {
                    x.consecutive_errors >= 2
                        && (!is_scoped
                            || (!x.account_id.is_empty() && allowed_acc_ids.contains(&x.account_id)))
                })
                .count()
        } else {
            0
        };
        let now_local = chrono::Local::now().naive_local();
        let today_ymd = now_local.format("%Y-%m-%d").to_string();
        let today_quotas = storage
            .get_daily_quotas_for_day(&today_ymd)
            .unwrap_or_default();
        let quota_exhausted_accounts = count_quota_exhausted_accounts(
            &scoped_accounts,
            &today_quotas,
            &settings,
            now_local,
        );
        let cooling_hot_leads = if principal_b.role != "support" && !is_scoped {
            crate::scheduler::select_due_silent_lead_targets_with_options(
                &storage,
                48,
                100,
                "",
                1000,
                65,
                true,
                "intent_desc",
                now_local,
            )
            .len()
        } else {
            0
        };
        let depleted_standby_tags: Vec<String> = if principal_b.role != "support" {
            let vis_scheds: Vec<_> = storage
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
                })
                .collect();
            let vis_relays: Vec<_> = storage
                .list_relay_presets()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| {
                    !is_scoped
                        || p.sources.iter().any(|s| allowed_acc_ids.contains(&s.account_id))
                        || p.targets.iter().any(|t| allowed_acc_ids.contains(&t.account_id))
                })
                .collect();
            let vis_running: Vec<_> = storage
                .list_tasks(None)
                .unwrap_or_default()
                .into_iter()
                .filter(|t| {
                    matches!(t.status.as_str(), "执行中" | "正在停止")
                        && task_allowed_for_principal_with_storage(
                            &storage,
                            t,
                            &principal_b,
                            &allowed_acc_ids,
                        )
                })
                .collect();
            let vis_roles: Vec<_> = storage
                .list_account_roles()
                .unwrap_or_default()
                .into_iter()
                .filter(|r| {
                    crate::api::roles::role_visible_to_principal(r, &principal_b, &allowed_acc_ids)
                })
                .collect();
            detect_depleted_standby_pools(
                &scoped_accounts,
                &vis_scheds,
                &vis_relays,
                &vis_running,
                &vis_roles,
            )
            .into_iter()
            .map(|(t, _)| t)
            .collect()
        } else {
            Vec::new()
        };
        let depleted_standby_pools = depleted_standby_tags.len();

        let (
            omni_total_inboxes,
            omni_error_inboxes,
            omni_unassigned_open,
            omni_unread_messages,
            omni_sla_overdue,
        ) = {
            let vis_inboxes: Vec<_> = storage
                .list_omni_inboxes()
                .unwrap_or_default()
                .into_iter()
                .filter(|i| crate::api::omnichannel::inbox_visible_to_principal(&principal_b, i))
                .collect();
            let vis_ids: HashSet<&str> = vis_inboxes.iter().map(|i| i.id.as_str()).collect();
            let err_ibx = vis_inboxes
                .iter()
                .filter(|i| i.enabled && i.is_error_status())
                .count();
            let mut unass = 0usize;
            let mut unrd = 0usize;
            let mut vis_convs = Vec::new();
            for c in storage.list_omni_conversations().unwrap_or_default() {
                if !vis_ids.contains(c.inbox_id.as_str()) {
                    continue;
                }
                unrd = unrd.saturating_add(c.unread_count as usize);
                if c.status == "open" && c.assignee.trim().is_empty() {
                    unass += 1;
                }
                vis_convs.push(c);
            }
            let sla_over = crate::scheduler::find_overdue_omni_conversations(
                &vis_convs,
                chrono::Local::now().naive_local(),
                30,
                &HashSet::new(),
            )
            .len();
            (vis_inboxes.len(), err_ibx, unass, unrd, sla_over)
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
            circuit_broken_schedules,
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
            targetless_account_roles,
            role_schedule_blocked,
            role_conflicts_high,
            role_membership_gaps,
            broken_role_sources,
            pending_role_drafts,
            bot_inbox_unread,
            unmatched_high_freq_queries,
            broken_relay_sources,
            cooling_hot_leads,
            quota_exhausted_accounts,
            depleted_standby_pools,
            depleted_standby_tags,
            omni_total_inboxes,
            omni_error_inboxes,
            omni_unassigned_open,
            omni_unread_messages,
            omni_sla_overdue,
        };
        Ok(evaluate_system_diagnostics(&input))
    })
    .await
    .map_err(|e| AppError::internal(format!("系统体检线程异常: {e}")))??;

    Ok(Json(report))
}

// ============================================================================
// 毒代理/号段风控溯源 & 全渠道经营复盘报告导出（Module 5）
// ============================================================================

#[derive(Debug, Clone, serde::Serialize)]
pub struct ProxyBatchRiskRow {
    pub group_label: String,
    pub proxy_count: usize,
    pub failed_proxies: usize,
    pub bound_accounts: usize,
    pub healthy_accounts: usize,
    pub restricted_accounts: usize,
    pub dead_accounts: usize,
    pub risk_rate_pct: f64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TagSurvivalRow {
    pub tag: String,
    pub total_accounts: usize,
    pub healthy_accounts: usize,
    pub restricted_accounts: usize,
    pub dead_accounts: usize,
    pub survival_rate_pct: f64,
    pub avg_age_days: f64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RiskAttributionReport {
    pub days: u32,
    pub generated_at: String,
    pub total_accounts: usize,
    pub healthy_accounts: usize,
    pub restricted_accounts: usize,
    pub dead_accounts: usize,
    pub overall_survival_pct: f64,
    pub proxy_batch_risk: Vec<ProxyBatchRiskRow>,
    pub tag_survival_risk: Vec<TagSurvivalRow>,
    pub channel_summary: serde_json::Value,
}

/// 纯函数：按代理备注批次与账号标签号段统计存活率、双向受限率与掉线率，并聚合全渠道周期运营产出。
pub fn compute_risk_attribution_report(
    accounts: &[crate::models::AccountRecord],
    proxies: &[crate::models::ProxyPoolEntry],
    tasks: &[crate::models::TaskRecord],
    roles: &[crate::models::AccountRoleProfile],
    bots: &[crate::models::ManagedBotRecord],
    bot_subscribers: &[crate::models::BotSubscriberRecord],
    lead_funnel: Option<&crate::models::LeadFunnelStats>,
    days: u32,
    now_dt: chrono::NaiveDateTime,
) -> RiskAttributionReport {
    use std::collections::HashMap;
    let clamped_days = days.clamp(1, 90);
    let cutoff = now_dt - chrono::Duration::days(i64::from(clamped_days));

    // 1. 建立代理节点 endpoint -> 分组名称（优先代理备注，其次节点名，否则未备注节点）
    let mut endpoint_to_group: HashMap<String, String> = HashMap::new();
    let mut proxy_group_stats: HashMap<String, (usize, usize)> = HashMap::new();
    for p in proxies {
        let gname = if !p.note.trim().is_empty() {
            p.note.trim().to_string()
        } else if !p.name.trim().is_empty() {
            p.name.trim().to_string()
        } else {
            "未备注代理池节点".to_string()
        };
        let key = crate::models::format_proxy_endpoint_key(
            p.proxy_type,
            &p.addr,
            p.port,
            &p.username,
        );
        endpoint_to_group.insert(key, gname.clone());
        let st = proxy_group_stats.entry(gname).or_insert((0, 0));
        st.0 += 1;
        if p.status == "failed" {
            st.1 += 1;
        }
    }

    // 2. 统计每个代理批次与每个账号标签号段的账号健康/受限/失效情况
    // tuple: (bound, healthy, restricted, dead)
    let mut batch_acc: HashMap<String, (usize, usize, usize, usize)> = HashMap::new();
    // tuple: (total, healthy, restricted, dead, sum_age_days)
    let mut tag_acc: HashMap<String, (usize, usize, usize, usize, f64)> = HashMap::new();

    let mut total_accounts = 0usize;
    let mut healthy_accounts = 0usize;
    let mut restricted_accounts = 0usize;
    let mut dead_accounts = 0usize;

    for a in accounts {
        total_accounts += 1;
        let is_dead = matches!(a.status.as_str(), "登录失效" | "疑似冻结");
        let is_restr =
            !is_dead && crate::models::is_restricted_account_status(&a.restriction_status);
        let is_healthy = !is_dead && !is_restr;
        if is_dead {
            dead_accounts += 1;
        } else if is_restr {
            restricted_accounts += 1;
        } else {
            healthy_accounts += 1;
        }

        let batch_label = match a.connection.mode {
            crate::models::ConnectionMode::Direct => "直连（未配置代理）".to_string(),
            crate::models::ConnectionMode::Global => "跟随全局默认代理".to_string(),
            crate::models::ConnectionMode::Proxy => {
                if a.connection.addr.trim().is_empty() || a.connection.port == 0 {
                    "直连（代理参数为空）".to_string()
                } else {
                    let ek = crate::models::format_proxy_endpoint_key(
                        a.connection.proxy_type,
                        &a.connection.addr,
                        a.connection.port,
                        &a.connection.username,
                    );
                    endpoint_to_group
                        .get(&ek)
                        .cloned()
                        .unwrap_or_else(|| format!("独立节点 {}", a.connection.addr.trim()))
                }
            }
        };
        let b_entry = batch_acc.entry(batch_label).or_insert((0, 0, 0, 0));
        b_entry.0 += 1;
        if is_healthy {
            b_entry.1 += 1;
        } else if is_restr {
            b_entry.2 += 1;
        } else {
            b_entry.3 += 1;
        }

        let age_days = chrono::NaiveDateTime::parse_from_str(
            a.created_at.trim(),
            "%Y-%m-%d %H:%M:%S",
        )
        .map(|c| ((now_dt - c).num_hours().max(0) as f64) / 24.0)
        .unwrap_or(0.0);

        let tags_for_acc: Vec<String> = if a.tags.is_empty() {
            vec!["未打标签".to_string()]
        } else {
            a.tags
                .iter()
                .map(|t| t.trim().trim_start_matches('#').trim().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        };
        for tg in tags_for_acc {
            let t_entry = tag_acc.entry(tg).or_insert((0, 0, 0, 0, 0.0));
            t_entry.0 += 1;
            if is_healthy {
                t_entry.1 += 1;
            } else if is_restr {
                t_entry.2 += 1;
            } else {
                t_entry.3 += 1;
            }
            t_entry.4 += age_days;
        }
    }

    // 合并有代理但尚无绑号的批次（仅存在失败代理时展示）
    let mut all_batch_keys: std::collections::HashSet<String> = batch_acc.keys().cloned().collect();
    for (g, (_, failed)) in &proxy_group_stats {
        if *failed > 0 {
            all_batch_keys.insert(g.clone());
        }
    }
    let mut proxy_batch_risk: Vec<ProxyBatchRiskRow> = all_batch_keys
        .into_iter()
        .map(|g| {
            let (pcnt, pfail) = proxy_group_stats.get(&g).copied().unwrap_or((0, 0));
            let (bound, ok, restr, dead) = batch_acc.get(&g).copied().unwrap_or((0, 0, 0, 0));
            let risk_pct = if bound > 0 {
                (((restr + dead) as f64) * 1000.0 / (bound as f64)).round() / 10.0
            } else if pcnt > 0 {
                ((pfail as f64) * 1000.0 / (pcnt as f64)).round() / 10.0
            } else {
                0.0
            };
            ProxyBatchRiskRow {
                group_label: g,
                proxy_count: pcnt,
                failed_proxies: pfail,
                bound_accounts: bound,
                healthy_accounts: ok,
                restricted_accounts: restr,
                dead_accounts: dead,
                risk_rate_pct: risk_pct,
            }
        })
        .collect();
    proxy_batch_risk.sort_by(|a, b| {
        b.risk_rate_pct
            .partial_cmp(&a.risk_rate_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.dead_accounts.cmp(&a.dead_accounts))
            .then_with(|| b.bound_accounts.cmp(&a.bound_accounts))
    });
    proxy_batch_risk.truncate(20);

    let mut tag_survival_risk: Vec<TagSurvivalRow> = tag_acc
        .into_iter()
        .map(|(tag, (tot, ok, restr, dead, sum_age))| {
            let surv = if tot > 0 {
                ((ok as f64) * 1000.0 / (tot as f64)).round() / 10.0
            } else {
                0.0
            };
            let avg_age = if tot > 0 {
                (sum_age * 10.0 / (tot as f64)).round() / 10.0
            } else {
                0.0
            };
            TagSurvivalRow {
                tag,
                total_accounts: tot,
                healthy_accounts: ok,
                restricted_accounts: restr,
                dead_accounts: dead,
                survival_rate_pct: surv,
                avg_age_days: avg_age,
            }
        })
        .collect();
    tag_survival_risk.sort_by(|a, b| {
        a.survival_rate_pct
            .partial_cmp(&b.survival_rate_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.total_accounts.cmp(&a.total_accounts))
    });
    tag_survival_risk.truncate(20);

    // 3. 聚合周期内各业务渠道执行产出
    let mut broadcast_tasks = 0usize;
    let mut broadcast_ok = 0usize;
    let mut broadcast_fail = 0usize;
    let mut direct_tasks = 0usize;
    let mut direct_ok = 0usize;
    let mut direct_fail = 0usize;
    let mut invite_tasks = 0usize;
    let mut invite_ok = 0usize;
    let mut invite_fail = 0usize;
    let mut phone_resolve_tasks = 0usize;
    let mut phone_resolve_ok = 0usize;
    let mut phone_resolve_fail = 0usize;
    let mut role_runs = 0usize;
    let mut role_ok = 0usize;
    let mut role_fail = 0usize;
    for t in tasks {
        let in_window = chrono::NaiveDateTime::parse_from_str(
            t.created_at.trim(),
            "%Y-%m-%d %H:%M:%S",
        )
        .map(|dt| dt >= cutoff)
        .unwrap_or(false);
        if !in_window {
            continue;
        }
        match t.kind {
            crate::models::TaskKind::Broadcast => {
                broadcast_tasks += 1;
                broadcast_ok += t.succeeded;
                broadcast_fail += t.failed;
            }
            crate::models::TaskKind::DirectBatch
            | crate::models::TaskKind::DirectList
            | crate::models::TaskKind::DirectWatch
            | crate::models::TaskKind::DirectKeyword => {
                direct_tasks += 1;
                direct_ok += t.succeeded;
                direct_fail += t.failed;
            }
            crate::models::TaskKind::InviteGroup => {
                invite_tasks += 1;
                invite_ok += t.succeeded;
                invite_fail += t.failed;
            }
            crate::models::TaskKind::PhoneResolve => {
                phone_resolve_tasks += 1;
                phone_resolve_ok += t.succeeded;
                phone_resolve_fail += t.failed;
            }
            crate::models::TaskKind::RoleEngage | crate::models::TaskKind::RoleDigest => {
                role_runs += 1;
                role_ok += t.succeeded;
                role_fail += t.failed;
            }
            _ => {}
        }
    }

    let bots_online = bots.iter().filter(|b| b.status == "正常").count();
    let bot_sent: u64 = bots.iter().map(|b| b.total_sent).sum();
    let bot_recv: u64 = bots.iter().map(|b| b.total_received).sum();
    let bot_subs_active = bot_subscribers.iter().filter(|s| !s.blocked).count();
    let overall_survival_pct = if total_accounts > 0 {
        ((healthy_accounts as f64) * 1000.0 / (total_accounts as f64)).round() / 10.0
    } else {
        100.0
    };

    let channel_summary = json!({
        "broadcast_tasks": broadcast_tasks,
        "broadcast_succeeded": broadcast_ok,
        "broadcast_failed": broadcast_fail,
        "direct_tasks": direct_tasks,
        "direct_succeeded": direct_ok,
        "direct_failed": direct_fail,
        "invite_tasks": invite_tasks,
        "invite_succeeded": invite_ok,
        "invite_failed": invite_fail,
        "phone_resolve_tasks": phone_resolve_tasks,
        "phone_resolve_succeeded": phone_resolve_ok,
        "phone_resolve_failed": phone_resolve_fail,
        "role_total_profiles": roles.len(),
        "role_runs": role_runs,
        "role_succeeded": role_ok,
        "role_failed": role_fail,
        "bots_total": bots.len(),
        "bots_online": bots_online,
        "bots_active_subscribers": bot_subs_active,
        "bots_total_sent": bot_sent,
        "bots_total_received": bot_recv,
        "lead_funnel": lead_funnel,
    });

    RiskAttributionReport {
        days: clamped_days,
        generated_at: now_dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        total_accounts,
        healthy_accounts,
        restricted_accounts,
        dead_accounts,
        overall_survival_pct,
        proxy_batch_risk,
        tag_survival_risk,
        channel_summary,
    }
}

/// 将风控溯源与全渠道经营复盘报告渲染为可读性极佳的中文 Markdown 周报/月报。
pub fn render_executive_report_markdown(r: &RiskAttributionReport) -> String {
    let mut md = String::with_capacity(2048);
    md.push_str(&format!(
        "# Asp 全渠道经营复盘报告（近 {} 天）\n\n",
        r.days
    ));
    md.push_str(&format!("> 生成时间：{}\n\n", r.generated_at));
    md.push_str("## 一、账号资产大盘与存活健康\n");
    md.push_str(&format!(
        "- 总账号数：**{}**（健康可用 **{}** / 双向受限 **{}** / 失效冻结 **{}**）\n",
        r.total_accounts, r.healthy_accounts, r.restricted_accounts, r.dead_accounts
    ));
    md.push_str(&format!(
        "- 整体账号健康存活率：**{:.1}%**\n\n",
        r.overall_survival_pct
    ));

    let cs = &r.channel_summary;
    md.push_str(&format!("## 二、近 {} 天全渠道业务产出\n", r.days));
    md.push_str("| 业务渠道 | 成功产出 | 失败 / 异常 | 说明 |\n");
    md.push_str("| --- | ---: | ---: | --- |\n");
    md.push_str(&format!(
        "| 群发推送 | {} | {} | 周期内任务送达统计 |\n",
        cs["broadcast_succeeded"].as_u64().unwrap_or(0),
        cs["broadcast_failed"].as_u64().unwrap_or(0)
    ));
    md.push_str(&format!(
        "| 私信触达 / 追单 | {} | {} | 批量/名单/监控/关键词私信 |\n",
        cs["direct_succeeded"].as_u64().unwrap_or(0),
        cs["direct_failed"].as_u64().unwrap_or(0)
    ));
    md.push_str(&format!(
        "| 拉群引流 | {} | {} | 拉群任务与拉群专员 |\n",
        cs["invite_succeeded"].as_u64().unwrap_or(0),
        cs["invite_failed"].as_u64().unwrap_or(0)
    ));
    md.push_str(&format!(
        "| 手机号筛号（转 TG UID） | {} | {} | 周期运行 {} 批筛号任务 |\n",
        cs["phone_resolve_succeeded"].as_u64().unwrap_or(0),
        cs["phone_resolve_failed"].as_u64().unwrap_or(0),
        cs["phone_resolve_tasks"].as_u64().unwrap_or(0)
    ));
    md.push_str(&format!(
        "| 角色矩阵（活跃/收集） | {} | {} | 共 {} 套方案，周期运行 {} 次 |\n",
        cs["role_succeeded"].as_u64().unwrap_or(0),
        cs["role_failed"].as_u64().unwrap_or(0),
        cs["role_total_profiles"].as_u64().unwrap_or(0),
        cs["role_runs"].as_u64().unwrap_or(0)
    ));
    md.push_str(&format!(
        "| 多 Bot 矩阵 | {} 发出 | {} 收到 | {} 个 Bot（{} 在线），{} 活跃订阅者 |\n",
        cs["bots_total_sent"].as_u64().unwrap_or(0),
        cs["bots_total_received"].as_u64().unwrap_or(0),
        cs["bots_total"].as_u64().unwrap_or(0),
        cs["bots_online"].as_u64().unwrap_or(0),
        cs["bots_active_subscribers"].as_u64().unwrap_or(0)
    ));
    let omni_ibx_total = cs["omni_inboxes_total"].as_u64().unwrap_or(0);
    if omni_ibx_total > 0 {
        let omni_sla_txt = match cs["omni_sla_overdue_conversations"].as_u64().unwrap_or(0) {
            0 => String::new(),
            n => format!(" / 超30m未回 {n}"),
        };
        let omni_csat_txt = cs["omni_avg_csat"]
            .as_f64()
            .map(|v| format!(" · CSAT {v:.1}/5"))
            .unwrap_or_default();
        md.push_str(&format!(
            "| 全渠道社媒客服 | {} 在线渠道 | {} 异常 | 待处理 {} / 未认领 {} / 未读 {}{}{} |\n",
            cs["omni_inboxes_active"].as_u64().unwrap_or(0),
            cs["omni_inboxes_error"].as_u64().unwrap_or(0),
            cs["omni_open_conversations"].as_u64().unwrap_or(0),
            cs["omni_unassigned_conversations"].as_u64().unwrap_or(0),
            cs["omni_unread_messages"].as_u64().unwrap_or(0),
            omni_sla_txt,
            omni_csat_txt
        ));
    }
    md.push('\n');

    if let Some(f) = cs.get("lead_funnel").filter(|v| !v.is_null()) {
        md.push_str("### CRM 线索转化漏斗\n");
        md.push_str(&format!(
            "- 累计线索：**{}**（新线索 {} → 已触达 {} → 已回复 {} → 已成交 **{}**），回复率 **{:.1}%**，成交率 **{:.1}%**\n\n",
            f["total"].as_u64().unwrap_or(0),
            f["new_count"].as_u64().unwrap_or(0),
            f["contacted"].as_u64().unwrap_or(0),
            f["replied"].as_u64().unwrap_or(0),
            f["converted"].as_u64().unwrap_or(0),
            f["reply_rate_pct"].as_f64().unwrap_or(0.0),
            f["conversion_rate_pct"].as_f64().unwrap_or(0.0),
        ));
    }

    let bot_unread = cs["bot_inbox_unread"].as_u64().unwrap_or(0);
    let pending_drafts = cs["pending_role_drafts"].as_u64().unwrap_or(0);
    let unmatched_q = cs["unmatched_high_freq_queries"].as_u64().unwrap_or(0);
    let broken_relay = cs["broken_relay_sources"].as_u64().unwrap_or(0);
    let quota_exhausted = cs["quota_exhausted_accounts"].as_u64().unwrap_or(0);
    let cooling_hot = cs["cooling_hot_leads"].as_u64().unwrap_or(0);
    let wb_groups = cs["write_blocked_groups"].as_u64().unwrap_or(0);
    let wb_pairs = cs["write_blocked_pairs"].as_u64().unwrap_or(0);
    let depleted_standby = cs["depleted_standby_pools"].as_u64().unwrap_or(0);
    let role_gaps = cs["role_membership_gaps"].as_u64().unwrap_or(0);
    let sched_cb = cs["schedules_circuit_broken"].as_u64().unwrap_or(0);
    let role_degraded_src = cs["degraded_role_sources"].as_u64().unwrap_or(0);
    let omni_err = cs["omni_inboxes_error"].as_u64().unwrap_or(0);
    let omni_unass = cs["omni_unassigned_conversations"].as_u64().unwrap_or(0);
    let omni_unread = cs["omni_unread_messages"].as_u64().unwrap_or(0);
    let patrol_last = cs.get("proxy_patrol_last").filter(|v| v.is_object());
    if bot_unread > 0
        || pending_drafts > 0
        || unmatched_q > 0
        || broken_relay > 0
        || quota_exhausted > 0
        || cooling_hot > 0
        || wb_groups > 0
        || depleted_standby > 0
        || role_gaps > 0
        || sched_cb > 0
        || role_degraded_src > 0
        || omni_err > 0
        || omni_unass > 0
        || omni_unread > 0
        || patrol_last.is_some()
    {
        md.push_str("### 实时运维待办与盲区提示\n");
        if omni_err > 0 || omni_unass > 0 || omni_unread > 0 {
            md.push_str(&format!(
                "- 全渠道社媒客服待办：异常渠道 **{omni_err}** 个 · 未认领会话 **{omni_unass}** 个 · 未读消息 **{omni_unread}** 条\n"
            ));
        }
        if bot_unread > 0 {
            md.push_str(&format!("- 托管 Bot 双向客服待回未读消息：**{bot_unread}** 条\n"));
        }
        if pending_drafts > 0 {
            md.push_str(&format!("- 账号角色矩阵待审核每日简报草稿：**{pending_drafts}** 份\n"));
        }
        if unmatched_q > 0 {
            md.push_str(&format!("- 私信自动回复高频未命中客户问题（≥3次）：**{unmatched_q}** 类\n"));
        }
        if broken_relay > 0 {
            md.push_str(&format!("- 7×24 频道搬运连续报错监听源：**{broken_relay}** 个\n"));
        }
        if quota_exhausted > 0 {
            md.push_str(&format!("- 今日安全配额已触顶活跃账号：**{quota_exhausted}** 个（建议分流或扩容号池）\n"));
        }
        if cooling_hot > 0 {
            md.push_str(&format!("- 超 48h 未跟进的冷却高意向线索（意向分 ≥65）：**{cooling_hot}** 条\n"));
        }
        if wb_groups > 0 {
            md.push_str(&format!("- 近 7 日跨模块禁言/拒发跳过群组：**{wb_groups}** 个（涉及 {wb_pairs} 对账号-群）\n"));
        }
        if depleted_standby > 0 {
            let tag_list = cs["depleted_standby_tags"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .take(4)
                        .map(|t| format!("#{t}"))
                        .collect::<Vec<_>>()
                        .join("、")
                })
                .unwrap_or_default();
            md.push_str(&format!(
                "- 枯竭热备替补账号池：**{depleted_standby}** 个{}（已无健康可用替补号）\n",
                if tag_list.is_empty() { String::new() } else { format!("（{tag_list}）") }
            ));
        }
        if role_gaps > 0 {
            md.push_str(&format!(
                "- 账号角色执行号缺群缺口：**{role_gaps}** 处（绑定健康号尚未加入所负责的目标群）\n"
            ));
        }
        if sched_cb > 0 {
            md.push_str(&format!(
                "- 自动熔断暂停的定时计划：**{sched_cb}** 条（连续 3 次触发失败已停机保护，待排查后恢复）\n"
            ));
        }
        if role_degraded_src > 0 {
            md.push_str(&format!(
                "- 每日信息收集员连续报错降级信源：**{role_degraded_src}** 个（连续失败 ≥ 2 次，建议更换或修复）\n"
            ));
        }
        if let Some(p) = patrol_last {
            md.push_str(&format!(
                "- 代理池最近自动巡检（{}）：健康 **{}/{}**，异常 **{}**，自动热迁移受影响账号 **{}** 个\n",
                p["checked_at"].as_str().unwrap_or("-"),
                p["ok_count"].as_u64().unwrap_or(0),
                p["total"].as_u64().unwrap_or(0),
                p["fail_count"].as_u64().unwrap_or(0),
                p["migrated_accounts"].as_u64().unwrap_or(0),
            ));
        }
        md.push('\n');
    }

    md.push_str("## 三、代理批次风控溯源排行（按风险率降序）\n");
    if r.proxy_batch_risk.is_empty() {
        md.push_str("- 暂无代理绑定数据。\n\n");
    } else {
        md.push_str("| 代理批次 / 备注 | 节点数 (坏) | 绑定账号 | 健康 | 受限 | 失效冻结 | 风险率 |\n");
        md.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: |\n");
        for row in &r.proxy_batch_risk {
            md.push_str(&format!(
                "| {} | {} ({}) | {} | {} | {} | {} | {:.1}% |\n",
                row.group_label.replace('|', "/"),
                row.proxy_count,
                row.failed_proxies,
                row.bound_accounts,
                row.healthy_accounts,
                row.restricted_accounts,
                row.dead_accounts,
                row.risk_rate_pct
            ));
        }
        md.push('\n');
    }

    md.push_str("## 四、账号分组号段存活率排行（按存活率升序，优先排查异常号段）\n");
    if r.tag_survival_risk.is_empty() {
        md.push_str("- 暂无账号标签数据。\n");
    } else {
        md.push_str("| 账号标签号段 | 总数 | 健康 | 受限 | 失效冻结 | 平均号龄(天) | 存活率 |\n");
        md.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: |\n");
        for row in &r.tag_survival_risk {
            md.push_str(&format!(
                "| #{} | {} | {} | {} | {} | {:.1} | {:.1}% |\n",
                row.tag.replace('|', "/"),
                row.total_accounts,
                row.healthy_accounts,
                row.restricted_accounts,
                row.dead_accounts,
                row.avg_age_days,
                row.survival_rate_pct
            ));
        }
    }
    md
}

/// 将风控溯源报告渲染为带 UTF-8 BOM 与公式注入防护的 CSV 表格（完整覆盖渠道产出、运维待办盲区、代理批次风控与标签存活率）。
pub fn render_executive_report_csv(r: &RiskAttributionReport) -> String {
    fn csv_cell(raw: &str) -> String {
        let mut s = raw.replace(['\r', '\n'], " ");
        if matches!(
            s.trim_start().as_bytes().first(),
            Some(b'=' | b'+' | b'-' | b'@' | b'\t')
        ) {
            s.insert(0, '\'');
        }
        format!("\"{}\"", s.replace('"', "\"\""))
    }
    let mut out = String::from("\u{feff}dimension,name,total,healthy,restricted,dead,metric_pct,extra\n");
    out.push_str(&format!(
        "channel_kpi,{},{},{},{},{},{:.1}%,{}\n",
        csv_cell("fleet_survival"),
        r.total_accounts,
        r.healthy_accounts,
        r.restricted_accounts,
        r.dead_accounts,
        r.overall_survival_pct,
        csv_cell(&format!("days={}", r.days)),
    ));
    let cs = &r.channel_summary;
    let u64_val = |k: &str| cs.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
    for (name, total_k, ok_k, fail_k, extra) in [
        ("broadcast", "broadcast_tasks", "broadcast_succeeded", "broadcast_failed", ""),
        ("direct", "direct_tasks", "direct_succeeded", "direct_failed", ""),
        ("invite", "invite_tasks", "invite_succeeded", "invite_failed", ""),
        ("phone_resolve", "phone_resolve_tasks", "phone_resolve_succeeded", "phone_resolve_failed", ""),
        ("account_roles", "role_runs", "role_succeeded", "role_failed", ""),
    ] {
        let runs = u64_val(total_k);
        let ok_cnt = u64_val(ok_k);
        let fail_cnt = u64_val(fail_k);
        let rate = if ok_cnt + fail_cnt > 0 {
            (ok_cnt as f64 * 100.0) / ((ok_cnt + fail_cnt) as f64)
        } else {
            100.0
        };
        out.push_str(&format!(
            "channel_kpi,{},{},{},0,{},{:.1}%,{}\n",
            csv_cell(name),
            runs,
            ok_cnt,
            fail_cnt,
            rate,
            csv_cell(extra),
        ));
    }
    out.push_str(&format!(
        "channel_kpi,{},{},{},0,0,100.0%,{}\n",
        csv_cell("bot_matrix"),
        u64_val("bots_total"),
        u64_val("bots_online"),
        csv_cell(&format!(
            "active_subs={} recv={} sent={}",
            u64_val("bots_active_subscribers"),
            u64_val("bots_total_received"),
            u64_val("bots_total_sent")
        )),
    ));
    let omni_ibx_tot = u64_val("omni_inboxes_total");
    let omni_ibx_act = u64_val("omni_inboxes_active");
    let omni_ibx_err = u64_val("omni_inboxes_error");
    let omni_rate = if omni_ibx_tot > 0 {
        (omni_ibx_act as f64 * 100.0) / (omni_ibx_tot as f64)
    } else {
        100.0
    };
    out.push_str(&format!(
        "channel_kpi,{},{},{},0,{},{:.1}%,{}\n",
        csv_cell("omnichannel"),
        omni_ibx_tot,
        omni_ibx_act,
        omni_ibx_err,
        omni_rate,
        csv_cell(&format!(
            "open={} unassigned={} sla_overdue={} unread={}",
            u64_val("omni_open_conversations"),
            u64_val("omni_unassigned_conversations"),
            u64_val("omni_sla_overdue_conversations"),
            u64_val("omni_unread_messages")
        )),
    ));
    for (backlog_key, count) in [
        ("omni_inboxes_error", omni_ibx_err),
        ("omni_sla_overdue_conversations", u64_val("omni_sla_overdue_conversations")),
        ("omni_unassigned_conversations", u64_val("omni_unassigned_conversations")),
        ("omni_unread_messages", u64_val("omni_unread_messages")),
        ("bot_inbox_unread", u64_val("bot_inbox_unread")),
        ("pending_role_drafts", u64_val("pending_role_drafts")),
        ("unmatched_high_freq_queries", u64_val("unmatched_high_freq_queries")),
        ("broken_relay_sources", u64_val("broken_relay_sources")),
        ("quota_exhausted_accounts", u64_val("quota_exhausted_accounts")),
        ("cooling_hot_leads", u64_val("cooling_hot_leads")),
        ("write_blocked_groups", u64_val("write_blocked_groups")),
        ("depleted_standby_pools", u64_val("depleted_standby_pools")),
        ("role_membership_gaps", u64_val("role_membership_gaps")),
    ] {
        out.push_str(&format!(
            "ops_backlog,{},{},0,0,0,0.0%,{}\n",
            csv_cell(backlog_key),
            count,
            csv_cell(if count > 0 { "attention_required" } else { "clean" }),
        ));
    }
    if let Some(p) = cs.get("proxy_patrol_last").filter(|v| v.is_object()) {
        let total = p["total"].as_u64().unwrap_or(0);
        let ok_cnt = p["ok_count"].as_u64().unwrap_or(0);
        let fail_cnt = p["fail_count"].as_u64().unwrap_or(0);
        let migrated = p["migrated_accounts"].as_u64().unwrap_or(0);
        let pct = if total > 0 {
            (ok_cnt as f64 * 100.0) / (total as f64)
        } else {
            100.0
        };
        out.push_str(&format!(
            "ops_backlog,{},{},{},0,{},{:.1}%,{}\n",
            csv_cell("proxy_patrol_last"),
            total,
            ok_cnt,
            fail_cnt,
            pct,
            csv_cell(&format!(
                "checked_at={} migrated={}",
                p["checked_at"].as_str().unwrap_or("-"),
                migrated
            )),
        ));
    }
    for row in &r.proxy_batch_risk {
        out.push_str(&format!(
            "proxy_batch,{},{},{},{},{},{:.1}%,{}\n",
            csv_cell(&row.group_label),
            row.bound_accounts,
            row.healthy_accounts,
            row.restricted_accounts,
            row.dead_accounts,
            row.risk_rate_pct,
            csv_cell(&format!("proxies={} failed={}", row.proxy_count, row.failed_proxies)),
        ));
    }
    for row in &r.tag_survival_risk {
        out.push_str(&format!(
            "account_tag,{},{},{},{},{},{:.1}%,{}\n",
            csv_cell(&row.tag),
            row.total_accounts,
            row.healthy_accounts,
            row.restricted_accounts,
            row.dead_accounts,
            row.survival_rate_pct,
            csv_cell(&format!("avg_age_days={:.1}", row.avg_age_days)),
        ));
    }
    out
}

#[derive(Debug, Default, Deserialize)]
pub struct RiskReportQuery {
    #[serde(default)]
    pub days: Option<u32>,
    #[serde(default)]
    pub format: Option<String>,
}

pub(crate) fn build_scoped_risk_report(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    days: u32,
) -> AppResult<RiskAttributionReport> {
    let all_accounts = storage.list_accounts().unwrap_or_default();
    let scoped_accounts: Vec<_> = all_accounts
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .collect();
    let allowed_acc_ids: std::collections::HashSet<String> =
        scoped_accounts.iter().map(|a| a.id.clone()).collect();
    let proxies = if principal.role == "admin" || principal.allowed_tags.is_empty() {
        storage.list_proxy_pool().unwrap_or_default()
    } else {
        Vec::new()
    };
    let tasks: Vec<_> = storage
        .list_tasks(None)
        .unwrap_or_default()
        .into_iter()
        .filter(|t| {
            task_allowed_for_principal_with_storage(storage, t, principal, &allowed_acc_ids)
        })
        .collect();
    let roles: Vec<_> = storage
        .list_account_roles()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| crate::api::roles::role_visible_to_principal(r, principal, &allowed_acc_ids))
        .collect();
    let bots: Vec<_> = storage
        .list_managed_bots()
        .unwrap_or_default()
        .into_iter()
        .filter(|b| crate::api::bots::principal_allows_bot(principal, b))
        .collect();
    let bot_ids: std::collections::HashSet<&str> = bots.iter().map(|b| b.id.as_str()).collect();
    let bot_subs: Vec<_> = storage
        .list_all_bot_subscribers()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| bot_ids.contains(s.bot_id.as_str()))
        .collect();
    let lead_funnel = if principal.role == "admin" || principal.allowed_tags.is_empty() {
        storage.lead_funnel_stats().ok()
    } else {
        None
    };
    let mut report = compute_risk_attribution_report(
        &scoped_accounts,
        &proxies,
        &tasks,
        &roles,
        &bots,
        &bot_subs,
        lead_funnel.as_ref(),
        days,
        chrono::Local::now().naive_local(),
    );
    let is_scoped = principal.is_account_scoped();
    let allowed_acc_set: std::collections::HashSet<&str> =
        scoped_accounts.iter().map(|a| a.id.as_str()).collect();
    let role_id_set: std::collections::HashSet<&str> =
        roles.iter().map(|r| r.id.as_str()).collect();
    let bot_inbox_unread = storage.count_bot_chat_unread_for_bots(&bot_ids);
    let pending_role_drafts = storage
        .list_role_digest_drafts()
        .unwrap_or_default()
        .into_iter()
        .filter(|d| d.status == "pending" && role_id_set.contains(d.role_id.as_str()))
        .count();
    let unmatched_high_freq = storage
        .list_auto_reply_unmatched()
        .unwrap_or_default()
        .into_iter()
        .filter(|u| {
            u.hit_count >= 3
                && (!is_scoped
                    || (!u.last_account_id.is_empty()
                        && allowed_acc_set.contains(u.last_account_id.as_str())))
        })
        .count();
    let broken_relay = storage
        .list_relay_source_health()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| {
            s.consecutive_errors >= 2
                && (!is_scoped
                    || (!s.account_id.is_empty()
                        && allowed_acc_set.contains(s.account_id.as_str())))
        })
        .count();
    let now_local = chrono::Local::now().naive_local();
    let today_ymd = now_local.format("%Y-%m-%d").to_string();
    let settings = storage.get_settings().unwrap_or_default();
    let today_quotas = storage
        .get_daily_quotas_for_day(&today_ymd)
        .unwrap_or_default();
    let quota_exhausted_accounts = count_quota_exhausted_accounts(
        &scoped_accounts,
        &today_quotas,
        &settings,
        now_local,
    );
    let cooling_hot_leads = if principal.role != "support" && !is_scoped {
        crate::scheduler::select_due_silent_lead_targets_with_options(
            storage,
            48,
            100,
            "",
            1000,
            65,
            true,
            "intent_desc",
            now_local,
        )
        .len()
    } else {
        0
    };
    let wb_entries = storage.get_engage_write_blocks();
    let mut wb_group_set: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut write_blocked_pairs = 0usize;
    for (aid, gid) in wb_entries.keys() {
        if !is_scoped || allowed_acc_set.contains(aid.as_str()) {
            write_blocked_pairs += 1;
            wb_group_set.insert(*gid);
        }
    }
    let write_blocked_groups = wb_group_set.len();
    let all_vis_scheds: Vec<_> = if principal.role != "support" {
        storage
            .list_scheduled_jobs()
            .unwrap_or_default()
            .into_iter()
            .filter(|j| {
                templates_schedules::schedule_allowed_for_principal_with_storage(
                    storage,
                    &j.job_type,
                    &j.payload,
                    principal,
                    &allowed_acc_ids,
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let schedules_circuit_broken = all_vis_scheds
        .iter()
        .filter(|j| !j.enabled && j.last_status.contains("自动熔断暂停"))
        .count();
    let depleted_standby_tags: Vec<String> = if principal.role != "support" {
        let vis_scheds: Vec<_> = all_vis_scheds.into_iter().filter(|j| j.enabled).collect();
        let vis_relays: Vec<_> = storage
            .list_relay_presets()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| {
                !is_scoped
                    || p.sources.iter().any(|s| allowed_acc_ids.contains(&s.account_id))
                    || p.targets.iter().any(|t| allowed_acc_ids.contains(&t.account_id))
            })
            .collect();
        detect_depleted_standby_pools(&scoped_accounts, &vis_scheds, &vis_relays, &tasks, &roles)
            .into_iter()
            .map(|(t, _)| t)
            .collect()
    } else {
        Vec::new()
    };
    let depleted_standby_pools = depleted_standby_tags.len();
    let role_membership_gaps = if principal.role != "support" {
        count_role_membership_gaps(storage, &scoped_accounts, &roles)
    } else {
        0
    };
    let degraded_role_sources: usize = if principal.role != "support" {
        let vis_role_ids: std::collections::HashSet<&str> =
            roles.iter().map(|r| r.id.as_str()).collect();
        storage
            .list_all_role_source_health()
            .unwrap_or_default()
            .into_iter()
            .filter(|(rid, _)| vis_role_ids.contains(rid.as_str()))
            .flat_map(|(_, v)| v.into_iter())
            .filter(|s| s.consecutive_failures >= 2)
            .count()
    } else {
        0
    };
    let proxy_patrol_last: Option<serde_json::Value> =
        if principal.role == "admin" || principal.allowed_tags.is_empty() {
            storage
                .get_meta_value(crate::api::system::proxies::PROXY_PATROL_LAST_SUMMARY_META_KEY)
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .filter(|v| v.is_object())
        } else {
            None
        };
    let (
        omni_inboxes_total,
        omni_inboxes_active,
        omni_inboxes_error,
        omni_open_conversations,
        omni_unassigned_conversations,
        omni_sla_overdue_conversations,
        omni_unread_messages,
        omni_avg_csat,
    ) = {
        let vis_inboxes: Vec<_> = storage
            .list_omni_inboxes()
            .unwrap_or_default()
            .into_iter()
            .filter(|i| crate::api::omnichannel::inbox_visible_to_principal(principal, i))
            .collect();
        let vis_ids: std::collections::HashSet<&str> =
            vis_inboxes.iter().map(|i| i.id.as_str()).collect();
        let act = vis_inboxes
            .iter()
            .filter(|i| i.enabled && !i.is_error_status())
            .count();
        let err = vis_inboxes
            .iter()
            .filter(|i| i.enabled && i.is_error_status())
            .count();
        let mut open_c = 0usize;
        let mut unass_c = 0usize;
        let mut unread_m = 0u64;
        let mut csat_sum = 0u64;
        let mut csat_cnt = 0usize;
        let mut vis_convs = Vec::new();
        for c in storage.list_omni_conversations().unwrap_or_default() {
            if !vis_ids.contains(c.inbox_id.as_str()) {
                continue;
            }
            unread_m = unread_m.saturating_add(u64::from(c.unread_count));
            if c.status == "open" {
                open_c += 1;
                if c.assignee.trim().is_empty() {
                    unass_c += 1;
                }
            }
            if let Some(r) = c.csat_rating {
                if (1..=5).contains(&r) {
                    csat_sum += u64::from(r);
                    csat_cnt += 1;
                }
            }
            vis_convs.push(c);
        }
        let sla_over = crate::scheduler::find_overdue_omni_conversations(
            &vis_convs,
            chrono::Local::now().naive_local(),
            30,
            &std::collections::HashSet::new(),
        )
        .len();
        let avg_csat = if csat_cnt > 0 {
            Some(((csat_sum as f64) / (csat_cnt as f64) * 10.0).round() / 10.0)
        } else {
            None
        };
        (
            vis_inboxes.len(),
            act,
            err,
            open_c,
            unass_c,
            sla_over,
            unread_m,
            avg_csat,
        )
    };
    if let Some(obj) = report.channel_summary.as_object_mut() {
        obj.insert("omni_inboxes_total".into(), json!(omni_inboxes_total));
        obj.insert("omni_inboxes_active".into(), json!(omni_inboxes_active));
        obj.insert("omni_inboxes_error".into(), json!(omni_inboxes_error));
        obj.insert("omni_open_conversations".into(), json!(omni_open_conversations));
        obj.insert("omni_unassigned_conversations".into(), json!(omni_unassigned_conversations));
        obj.insert("omni_sla_overdue_conversations".into(), json!(omni_sla_overdue_conversations));
        obj.insert("omni_unread_messages".into(), json!(omni_unread_messages));
        obj.insert("omni_avg_csat".into(), json!(omni_avg_csat));
        obj.insert("bot_inbox_unread".into(), json!(bot_inbox_unread));
        obj.insert("pending_role_drafts".into(), json!(pending_role_drafts));
        obj.insert("unmatched_high_freq_queries".into(), json!(unmatched_high_freq));
        obj.insert("broken_relay_sources".into(), json!(broken_relay));
        obj.insert("quota_exhausted_accounts".into(), json!(quota_exhausted_accounts));
        obj.insert("cooling_hot_leads".into(), json!(cooling_hot_leads));
        obj.insert("write_blocked_groups".into(), json!(write_blocked_groups));
        obj.insert("write_blocked_pairs".into(), json!(write_blocked_pairs));
        obj.insert("depleted_standby_pools".into(), json!(depleted_standby_pools));
        obj.insert("depleted_standby_tags".into(), json!(depleted_standby_tags));
        obj.insert("role_membership_gaps".into(), json!(role_membership_gaps));
        obj.insert("schedules_circuit_broken".into(), json!(schedules_circuit_broken));
        obj.insert("degraded_role_sources".into(), json!(degraded_role_sources));
        if let Some(patrol) = proxy_patrol_last {
            obj.insert("proxy_patrol_last".into(), patrol);
        }
    }
    Ok(report)
}

/// 代理批次与账号标签号段风控溯源报表接口（`GET /api/system/risk-report?days=7`）。
pub async fn system_risk_report_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<RiskReportQuery>,
) -> AppResult<Json<RiskAttributionReport>> {
    let storage = state.storage.clone();
    let days = q.days.unwrap_or(7).clamp(1, 90);
    let report = tokio::task::spawn_blocking(move || build_scoped_risk_report(&storage, &principal, days))
        .await
        .map_err(|e| AppError::internal(format!("生成风控溯源报表失败: {e}")))??;
    Ok(Json(report))
}

/// 导出全渠道周期经营复盘报告（`GET /api/system/report/export?days=7&format=md|csv`）。
pub async fn export_executive_report_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<RiskReportQuery>,
) -> AppResult<axum::response::Response> {
    use axum::http::{HeaderValue, header};
    use axum::response::IntoResponse;

    let storage = state.storage.clone();
    let days = q.days.unwrap_or(7).clamp(1, 90);
    let fmt = q
        .format
        .as_deref()
        .unwrap_or("md")
        .trim()
        .to_ascii_lowercase();
    let report = tokio::task::spawn_blocking(move || build_scoped_risk_report(&storage, &principal, days))
        .await
        .map_err(|e| AppError::internal(format!("导出经营复盘报告失败: {e}")))??;
    let today = chrono::Local::now().format("%Y-%m-%d");
    let (content_type, ext, body) = if fmt == "csv" {
        (
            "text/csv; charset=utf-8",
            "csv",
            render_executive_report_csv(&report),
        )
    } else {
        (
            "text/markdown; charset=utf-8",
            "md",
            render_executive_report_markdown(&report),
        )
    };
    let filename = format!("tg-ops-report-{}d-{today}.{ext}", report.days);
    let mut resp = body.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type),
    );
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
    }
    Ok(resp)
}

