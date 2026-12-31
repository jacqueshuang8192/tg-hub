//! 账号角色矩阵 HTTP API 模块（拉群专员 / 气氛活跃员 / 每日信息收集员）。
//!
//! - `GET /api/roles`：列出当前主体可见的全部角色方案与账号-角色映射表；
//! - `POST /api/roles`：新增或更新角色方案（校验角色类型、账号权限隔离、SSRF URL、定时槽位与目标群）；
//! - `DELETE /api/roles/{id}`：删除角色方案；
//! - `PATCH /api/roles/{id}/toggle`：启停角色总开关或每日定时开关；
//! - `POST /api/roles/{id}/run`：一键立即执行角色任务（`InviteGroup` / `RoleEngage` / `RoleDigest`）；
//! - `POST /api/roles/{id}/preview-digest`：信息收集员试抓并生成日报预览（不实际发群）。

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{AccountRoleProfile, BroadcastTarget};
use crate::storage::{Storage, now_str};
use crate::tasks::workers::{
    clean_channel_username, dedup_account_ids_ordered, extract_clean_username,
    parse_invite_group_id, parse_invite_target_entry, serialize_invite_target_entry,
};
use crate::tasks::workers::role_tasks::{
    HOTLIST_PLATFORM_CATALOG, collect_role_sources_ex, collected_item_fingerprint,
    compose_role_digest_text_ex, compute_intel_topic_trend, format_fallback_intel_report,
    is_role_task_running, parse_role_schedule_slot_specs, parse_role_schedule_slots,
    preview_role_engage_reply, select_collector_report_items, start_account_role_task,
    start_publish_digest_draft_task, validate_collector_keyword_rules,
};

const MASKED_SEARCH_API_KEY: &str = "******";

fn mask_role_secrets(mut role: AccountRoleProfile) -> AccountRoleProfile {
    if !role.collector_search_api_key.trim().is_empty() {
        role.collector_search_api_key = MASKED_SEARCH_API_KEY.to_string();
    }
    role
}

fn strip_role_secrets_for_export(mut role: AccountRoleProfile) -> AccountRoleProfile {
    role.collector_search_api_key.clear();
    role
}

/// 判定给定角色方案是否在当前操作主体的多租户标签隔离范围内（fail-closed：方案绑定的全部账号均须授权可见）。
pub(crate) fn role_visible_to_principal(
    role: &AccountRoleProfile,
    principal: &AuthPrincipal,
    allowed_account_ids: &HashSet<String>,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    if role.account_ids.is_empty() {
        return false;
    }
    role.account_ids
        .iter()
        .all(|aid| allowed_account_ids.contains(aid.trim()))
}

fn load_allowed_account_ids(
    storage: &Storage,
    principal: &AuthPrincipal,
) -> AppResult<HashSet<String>> {
    if !principal.is_account_scoped() {
        return Ok(HashSet::new());
    }
    Ok(storage
        .list_accounts()?
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .map(|a| a.id)
        .collect())
}

fn load_authorized_role(
    state: &AppState,
    principal: &AuthPrincipal,
    role_id: &str,
) -> AppResult<AccountRoleProfile> {
    let role = state
        .storage
        .get_account_role(role_id.trim())?
        .ok_or_else(|| AppError::not_found("未找到指定的账号角色方案"))?;
    let allowed = load_allowed_account_ids(&state.storage, principal)?;
    if !role_visible_to_principal(&role, principal, &allowed) {
        return Err(AppError::forbidden("当前账号无权操作其他分组的账号角色方案"));
    }
    Ok(role)
}

fn clean_hhmm_opt(raw: &str, label: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let Ok(t) = chrono::NaiveTime::parse_from_str(trimmed, "%H:%M") else {
        return Err(AppError::bad_request(format!(
            "{label}格式无效（须为 HH:MM，如 09:00）"
        )));
    };
    Ok(t.format("%H:%M").to_string())
}

fn sanitize_string_list(raw: &[String], max_items: usize, max_chars: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        let clean: String = item
            .trim()
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(max_chars)
            .collect::<String>()
            .trim()
            .to_string();
        if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
            out.push(clean);
            if out.len() >= max_items {
                break;
            }
        }
    }
    out
}

fn sanitize_url_list(raw: &[String], max_items: usize, label: &str) -> AppResult<Vec<String>> {
    if raw.len() > 100 {
        return Err(AppError::bad_request(format!("{label}最多提交 100 条")));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        let u = item.trim();
        if u.is_empty() {
            continue;
        }
        crate::notify::validate_webhook_url(u)?;
        if seen.insert(u.to_ascii_lowercase()) {
            out.push(u.to_string());
            if out.len() >= max_items {
                break;
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SaveAccountRoleReq {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub role_type: String,
    #[serde(default = "default_true_api_role")]
    pub enabled: bool,
    #[serde(default)]
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub persona_prompt: String,
    #[serde(default)]
    pub target_groups: Vec<BroadcastTarget>,
    #[serde(default)]
    pub remark: String,
    #[serde(default)]
    pub standby_tag: String,
    #[serde(default)]
    pub schedule_enabled: bool,
    #[serde(default)]
    pub schedule_time: String,
    #[serde(default)]
    pub schedule_jitter_mins: Option<u32>,
    #[serde(default)]
    pub schedule_weekdays: Vec<u8>,
    #[serde(default)]
    pub active_start: String,
    #[serde(default)]
    pub active_end: String,
    // Inviter
    #[serde(default)]
    pub invite_group_link: String,
    #[serde(default)]
    pub invite_targets: Vec<String>,
    #[serde(default)]
    pub invite_lead_tag: String,
    #[serde(default)]
    pub invite_lead_statuses: Vec<String>,
    #[serde(default)]
    pub invite_skip_already_invited: Option<bool>,
    #[serde(default)]
    pub invite_mark_lead_tag: String,
    #[serde(default)]
    pub invite_multi_group_mode: String,
    #[serde(default)]
    pub invite_daily_limit: Option<usize>,
    #[serde(default)]
    pub invite_interval_secs: Option<u64>,
    #[serde(default)]
    pub invite_standby_tag: String,
    #[serde(default)]
    pub invite_fallback_dm_text: String,
    // Engager
    #[serde(default)]
    pub engage_use_ai: Option<bool>,
    #[serde(default)]
    pub engage_reply_to_recent: Option<bool>,
    #[serde(default)]
    pub engage_persona_pool: Vec<String>,
    #[serde(default)]
    pub engage_duo_mode: Option<bool>,
    #[serde(default)]
    pub engage_skip_if_self_last_n: Option<usize>,
    #[serde(default)]
    pub engage_skip_if_recent_busy_mins: Option<u32>,
    #[serde(default)]
    pub engage_min_silent_mins: Option<u32>,
    #[serde(default)]
    pub engage_scripts: Vec<String>,
    #[serde(default)]
    pub engage_reaction_emojis: Vec<String>,
    #[serde(default)]
    pub engage_reaction_probability: Option<u8>,
    #[serde(default)]
    pub engage_messages_per_run: Option<usize>,
    #[serde(default)]
    pub engage_interval_min: Option<u64>,
    #[serde(default)]
    pub engage_interval_max: Option<u64>,
    #[serde(default)]
    pub engage_context_messages: Option<usize>,
    // Collector
    #[serde(default)]
    pub collector_rss_urls: Vec<String>,
    #[serde(default)]
    pub collector_web_urls: Vec<String>,
    #[serde(default)]
    pub collector_tg_channels: Vec<String>,
    #[serde(default)]
    pub collector_hotlist_platforms: Vec<String>,
    #[serde(default)]
    pub collector_hotlist_api_url: String,
    #[serde(default)]
    pub collector_search_queries: Vec<String>,
    #[serde(default)]
    pub collector_search_engine: String,
    #[serde(default)]
    pub collector_search_api_key: String,
    #[serde(default)]
    pub collector_report_mode: String,
    #[serde(default)]
    pub collector_filter_method: String,
    #[serde(default)]
    pub collector_ai_interests: String,
    #[serde(default)]
    pub collector_ai_min_score: Option<f64>,
    #[serde(default)]
    pub collector_keyword_rules: String,
    #[serde(default)]
    pub collector_display_mode: String,
    #[serde(default)]
    pub collector_show_new_section: Option<bool>,
    #[serde(default)]
    pub collector_standalone_platforms: Vec<String>,
    #[serde(default)]
    pub collector_standalone_top_n: Option<usize>,
    #[serde(default)]
    pub collector_keywords: Vec<String>,
    #[serde(default)]
    pub collector_exclude_keywords: Vec<String>,
    #[serde(default)]
    pub collector_rank_threshold: Option<usize>,
    #[serde(default)]
    pub collector_weight_rank: Option<f64>,
    #[serde(default)]
    pub collector_weight_frequency: Option<f64>,
    #[serde(default)]
    pub collector_weight_hotness: Option<f64>,
    #[serde(default)]
    pub collector_lookback_hours: Option<u32>,
    #[serde(default)]
    pub collector_max_items: Option<usize>,
    #[serde(default)]
    pub collector_use_ai: Option<bool>,
    #[serde(default)]
    pub collector_ai_analysis_mode: String,
    #[serde(default)]
    pub collector_digest_prompt: String,
    #[serde(default)]
    pub collector_header_title: String,
    #[serde(default)]
    pub collector_parse_mode: String,
    #[serde(default)]
    pub collector_silent: bool,
    #[serde(default)]
    pub collector_no_webpage: Option<bool>,
    #[serde(default)]
    pub collector_pin_after_send: bool,
    #[serde(default)]
    pub collector_review_mode: Option<bool>,
    #[serde(default)]
    pub collector_notify_webhook: Option<bool>,
    #[serde(default)]
    pub collector_notify_bot_id: String,
    #[serde(default)]
    pub collector_notify_omni_inbox_ids: Vec<String>,
    #[serde(default)]
    pub collector_cover_image_url: String,
    #[serde(default)]
    pub collector_followup_role_id: String,
    #[serde(default)]
    pub collector_followup_delay_secs: Option<u64>,
    #[serde(default)]
    pub collector_review_timeout_mins: Option<u32>,
    #[serde(default)]
    pub collector_review_timeout_action: Option<String>,
}

fn default_true_api_role() -> bool {
    true
}

/// 检测同一账号身兼高风险冲突角色组合（如「拉群专员 + 气氛活跃员」或同时承担 ≥3 套启用角色）并输出风控预警。
pub(crate) fn detect_account_role_conflicts(
    roles: &[AccountRoleProfile],
    account_labels: &HashMap<String, String>,
) -> Vec<serde_json::Value> {
    let mut by_acc: HashMap<String, Vec<&AccountRoleProfile>> = HashMap::new();
    for r in roles {
        if !r.enabled {
            continue;
        }
        for aid in &r.account_ids {
            by_acc.entry(aid.clone()).or_default().push(r);
        }
    }
    let mut conflicts = Vec::new();
    for (aid, acc_roles) in by_acc {
        let has_inviter = acc_roles.iter().any(|r| r.role_type == "inviter");
        let has_engager = acc_roles.iter().any(|r| r.role_type == "engager");
        let role_names: Vec<String> = acc_roles.iter().map(|r| r.name.clone()).collect();
        let role_types: Vec<String> = acc_roles.iter().map(|r| r.role_type.clone()).collect();
        let label = account_labels
            .get(&aid)
            .cloned()
            .unwrap_or_else(|| aid.chars().take(8).collect());
        if has_inviter && has_engager {
            conflicts.push(json!({
                "account_id": aid,
                "account_label": label,
                "severity": "high",
                "role_names": role_names,
                "role_types": role_types,
                "reason": "同时担任「拉群专员」与「气氛活跃员」，建议将高风控拉群号与高频暖群号物理隔离",
            }));
        } else if acc_roles.len() >= 3 {
            conflicts.push(json!({
                "account_id": aid,
                "account_label": label,
                "severity": "medium",
                "role_names": role_names,
                "role_types": role_types,
                "reason": format!("同时承担 {} 套启用中的角色方案，建议分散账号负载", acc_roles.len()),
            }));
        }
    }
    conflicts.sort_by(|a, b| {
        let sa = if a["severity"] == "high" { 0 } else { 1 };
        let sb = if b["severity"] == "high" { 0 } else { 1 };
        sa.cmp(&sb)
    });
    conflicts
}

/// 列出全部可见的账号角色方案、7 日产出看板、冲突风控提醒、信息源健康度、待审草稿及 `account_id -> 角色列表` 映射。
/// 账号角色未来 24 小时排班时间轴（含确定性抖动实际触发时刻、已执行/已错过/活跃时段外死槽位与共享账号撞车预警）。
pub async fn role_schedule_timeline_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let allowed = load_allowed_account_ids(&state.storage, &principal)?;
    let roles: Vec<AccountRoleProfile> = state
        .storage
        .list_account_roles()?
        .into_iter()
        .filter(|r| role_visible_to_principal(r, &principal, &allowed))
        .collect();
    let now_dt = chrono::Local::now().naive_local();
    let (slots, mut collisions) =
        crate::tasks::workers::role_tasks::build_role_schedule_timeline(&roles, now_dt, 10);
    let all_accounts = state.storage.list_accounts().unwrap_or_default();
    // 跨模块：合并其它定时计划（定时群发 / 养号 / 巡检等）未来 24 小时的下一次触发点（含动态 account_tags 展开）
    let horizon_end = now_dt + chrono::Duration::hours(24);
    let external_slots: Vec<crate::tasks::workers::role_tasks::ExternalScheduleSlot> = state
        .storage
        .list_scheduled_jobs()
        .unwrap_or_default()
        .into_iter()
        .filter(|j| j.enabled)
        .filter(|j| {
            !principal.is_account_scoped()
                || crate::api::system::templates_schedules::schedule_allowed_for_principal_with_storage(
                    &state.storage,
                    &j.job_type,
                    &j.payload,
                    &principal,
                    &allowed,
                )
        })
        .filter_map(|j| {
            let next = crate::scheduler::compute_next_run_at(&j, now_dt)?;
            let next_dt = chrono::NaiveDateTime::parse_from_str(&next, "%Y-%m-%d %H:%M").ok()?;
            if next_dt > horizon_end || next_dt < now_dt - chrono::Duration::minutes(15) {
                return None;
            }
            let account_ids =
                crate::tasks::workers::role_tasks::extract_schedule_payload_account_ids_with_accounts(
                    &j.job_type,
                    &j.payload,
                    &all_accounts,
                );
            Some(crate::tasks::workers::role_tasks::ExternalScheduleSlot {
                id: j.id.clone(),
                name: j.name.clone(),
                job_type: j.job_type.clone(),
                next_run_at: next,
                offset_mins: (next_dt - now_dt).num_minutes(),
                account_ids,
            })
        })
        .collect();
    collisions.extend(crate::tasks::workers::role_tasks::detect_external_schedule_collisions(
        &slots,
        &external_slots,
        10,
    ));
    let account_labels: HashMap<String, String> = all_accounts
        .into_iter()
        .map(|a| (a.id.clone(), a.display_label()))
        .collect();
    let collisions_json: Vec<serde_json::Value> = collisions
        .iter()
        .map(|c| {
            let labels: Vec<String> = c
                .shared_account_ids
                .iter()
                .map(|id| account_labels.get(id).cloned().unwrap_or_else(|| id.clone()))
                .collect();
            let mut v = serde_json::to_value(c).unwrap_or_else(|_| json!({}));
            v["shared_account_labels"] = json!(labels);
            v
        })
        .collect();
    let count = |st: &str| slots.iter().filter(|s| s.state == st).count();
    Ok(Json(json!({
        "now": now_dt.format("%Y-%m-%d %H:%M").to_string(),
        "slots": slots,
        "schedule_jobs": external_slots,
        "collisions": collisions_json,
        "summary": {
            "done": count("done"),
            "due": count("due"),
            "pending": count("pending"),
            "missed": count("missed"),
            "blocked": count("blocked"),
            "collisions": collisions.len(),
        },
    })))
}

pub async fn list_account_roles_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let allowed = load_allowed_account_ids(&state.storage, &principal)?;
    let roles: Vec<AccountRoleProfile> = state
        .storage
        .list_account_roles()?
        .into_iter()
        .filter(|r| role_visible_to_principal(r, &principal, &allowed))
        .collect();
    let visible_role_ids: HashSet<String> = roles.iter().map(|r| r.id.clone()).collect();

    let all_accounts = state.storage.list_accounts().unwrap_or_default();
    let account_labels: HashMap<String, String> = all_accounts
        .iter()
        .map(|a| (a.id.clone(), a.display_label()))
        .collect();
    let healthy_account_ids: HashSet<String> = all_accounts
        .iter()
        .filter(|a| !matches!(a.status.as_str(), "登录失效" | "疑似冻结"))
        .map(|a| a.id.clone())
        .collect();
    // 汇总各账号已加群缓存，零网络调用检测启用角色中的「绑定号尚未加入目标群」缺口并自动反查公开 @username 链接
    let mut joined_ids_by_acc: HashMap<String, HashSet<i64>> = HashMap::new();
    let mut group_username_by_id: HashMap<i64, String> = HashMap::new();
    for acc in &all_accounts {
        if let Ok(Some((_, complete, _, gs))) = state.storage.get_joined_groups_cache(&acc.id) {
            for g in &gs {
                if !g.username.trim().is_empty() {
                    group_username_by_id
                        .entry(g.id)
                        .or_insert_with(|| g.username.trim().trim_start_matches('@').to_string());
                }
            }
            // 仅对完整缓存（complete == true 且非空）的账号做缺群判定，杜绝首次未拉缓存产生误报
            if complete && !gs.is_empty() {
                joined_ids_by_acc.insert(acc.id.clone(), gs.into_iter().map(|g| g.id).collect());
            }
        }
    }
    let membership_gaps = detect_role_membership_gaps(
        &roles,
        &healthy_account_ids,
        &account_labels,
        &joined_ids_by_acc,
        &group_username_by_id,
    );

    let mut inviter_cnt = 0usize;
    let mut engager_cnt = 0usize;
    let mut collector_cnt = 0usize;
    let mut scheduled_cnt = 0usize;
    let mut running_ids: Vec<String> = Vec::new();
    let mut account_roles_map: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    let mut invite_ledger_counts: HashMap<String, usize> = HashMap::new();
    let mut digest_seen_counts: HashMap<String, usize> = HashMap::new();
    let mut engage_memory_counts: HashMap<String, usize> = HashMap::new();
    let mut engage_write_blocks: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    let write_block_ledger = state.storage.get_engage_write_blocks();

    for r in &roles {
        match r.role_type.as_str() {
            "inviter" => {
                inviter_cnt += 1;
                let cnt = state.storage.count_role_invite_ledger(&r.id);
                if cnt > 0 {
                    invite_ledger_counts.insert(r.id.clone(), cnt);
                }
            }
            "engager" => {
                engager_cnt += 1;
                let mem_cnt = state.storage.count_role_engage_memory(&r.id);
                if mem_cnt > 0 {
                    engage_memory_counts.insert(r.id.clone(), mem_cnt);
                }
                let blocks = role_engage_write_block_rows(r, &write_block_ledger, &account_labels);
                if !blocks.is_empty() {
                    engage_write_blocks.insert(r.id.clone(), blocks);
                }
            }
            "collector" => {
                collector_cnt += 1;
                let seen_cnt = state.storage.count_role_digest_seen(&r.id);
                if seen_cnt > 0 {
                    digest_seen_counts.insert(r.id.clone(), seen_cnt);
                }
            }
            _ => {}
        }
        if r.enabled && r.schedule_enabled {
            scheduled_cnt += 1;
        }
        if is_role_task_running(&state.storage, &r.id) {
            running_ids.push(r.id.clone());
        }
        for aid in &r.account_ids {
            account_roles_map.entry(aid.clone()).or_default().push(json!({
                "id": r.id,
                "name": r.name,
                "role_type": r.role_type,
                "enabled": r.enabled,
            }));
        }
    }

    // 冲突预警
    let conflicts = detect_account_role_conflicts(&roles, &account_labels);

    // 单源健康度（仅保留当前主体可见角色）
    let all_health = state
        .storage
        .list_all_role_source_health()
        .unwrap_or_default();
    let source_health_map: HashMap<String, Vec<crate::models::RoleSourceHealthRecord>> = all_health
        .into_iter()
        .filter(|(rid, _)| visible_role_ids.contains(rid))
        .collect();

    // 待审核草稿列表（仅当前主体可见角色）
    let drafts: Vec<crate::models::RoleDigestDraft> = state
        .storage
        .list_role_digest_drafts()
        .unwrap_or_default()
        .into_iter()
        .filter(|d| visible_role_ids.contains(&d.role_id))
        .collect();
    let pending_drafts_count = drafts.iter().filter(|d| d.status == "pending").count();

    // 7 日角色矩阵产出看板（按 task.config.role_id 聚合近 7 天执行记录）
    let cutoff_7d = (chrono::Local::now() - chrono::Duration::days(7))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let mut total_runs_7d = 0usize;
    let mut total_succeeded_7d = 0usize;
    let mut total_failed_7d = 0usize;
    let mut per_role_7d: HashMap<String, (usize, usize, usize, usize)> = HashMap::new();
    if let Ok(all_tasks) = state.storage.list_tasks(None) {
        for t in all_tasks {
            if t.created_at < cutoff_7d {
                continue;
            }
            let Some(rid) = t.config.get("role_id").and_then(|v| v.as_str()) else {
                continue;
            };
            if !visible_role_ids.contains(rid) {
                continue;
            }
            total_runs_7d += 1;
            total_succeeded_7d += t.succeeded;
            total_failed_7d += t.failed;
            let ent = per_role_7d.entry(rid.to_string()).or_insert((0, 0, 0, 0));
            ent.0 += 1;
            ent.1 += t.succeeded;
            ent.2 += t.failed;
            ent.3 += t.skipped;
        }
    }
    let per_role_json: HashMap<String, serde_json::Value> = per_role_7d
        .into_iter()
        .map(|(rid, (runs, ok, fail, skip))| {
            let denom = ok + fail;
            let rate = if denom > 0 {
                ((ok as f64 / denom as f64) * 1000.0).round() / 10.0
            } else {
                100.0
            };
            (
                rid,
                json!({
                    "runs_7d": runs,
                    "succeeded_7d": ok,
                    "failed_7d": fail,
                    "skipped_7d": skip,
                    "success_rate_pct": rate,
                }),
            )
        })
        .collect();
    let overall_denom = total_succeeded_7d + total_failed_7d;
    let overall_rate = if overall_denom > 0 {
        ((total_succeeded_7d as f64 / overall_denom as f64) * 1000.0).round() / 10.0
    } else {
        100.0
    };

    let hotlist_catalog: Vec<serde_json::Value> = HOTLIST_PLATFORM_CATALOG
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "label": m.label,
                "category": m.category,
            })
        })
        .collect();
    let omni_notify_inboxes: Vec<serde_json::Value> = state
        .storage
        .list_omni_inboxes()
        .unwrap_or_default()
        .into_iter()
        .filter(|ib| {
            ib.enabled
                && ib.channel_type != crate::models::OmniChannelType::WebWidget
                && crate::api::omnichannel::inbox_visible_to_principal(&principal, ib)
        })
        .map(|ib| {
            json!({
                "id": ib.id,
                "name": ib.name,
                "channel_type": ib.channel_type.as_str(),
                "channel_label": ib.channel_type.display_name(),
            })
        })
        .collect();

    let masked_roles: Vec<AccountRoleProfile> =
        roles.iter().cloned().map(mask_role_secrets).collect();

    Ok(Json(json!({
        "roles": masked_roles,
        "running_role_ids": running_ids,
        "account_roles_map": account_roles_map,
        "invite_ledger_counts": invite_ledger_counts,
        "digest_seen_counts": digest_seen_counts,
        "engage_memory_counts": engage_memory_counts,
        "engage_write_blocks": engage_write_blocks,
        "membership_gaps": membership_gaps,
        "conflicts": conflicts,
        "source_health_map": source_health_map,
        "drafts": drafts,
        "pending_drafts_count": pending_drafts_count,
        "hotlist_catalog": hotlist_catalog,
        "omni_notify_inboxes": omni_notify_inboxes,
        "analytics_7d": {
            "total_runs": total_runs_7d,
            "total_succeeded": total_succeeded_7d,
            "total_failed": total_failed_7d,
            "success_rate_pct": overall_rate,
            "per_role": per_role_json,
        },
        "summary": {
            "total": roles.len(),
            "inviter": inviter_cnt,
            "engager": engager_cnt,
            "collector": collector_cnt,
            "scheduled": scheduled_cnt,
        }
    })))
}

/// 校验并构造标准化 `AccountRoleProfile`（同时用于 API 保存与单元测试）。
pub(crate) fn validate_and_build_role_profile(
    req: SaveAccountRoleReq,
    existing: Option<&AccountRoleProfile>,
    principal: &AuthPrincipal,
    storage: &Storage,
) -> AppResult<AccountRoleProfile> {
    let clean_name: String = req
        .name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    if clean_name.is_empty() {
        return Err(AppError::bad_request("请填写角色方案名称"));
    }
    let role_type = match req.role_type.trim().to_ascii_lowercase().as_str() {
        "inviter" => "inviter".to_string(),
        "engager" => "engager".to_string(),
        "collector" => "collector".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的角色类型「{other}」，仅支持 inviter（拉群专员）/ engager（气氛活跃员）/ collector（每日信息收集员）"
            )));
        }
    };
    if req.account_ids.len() > 500 {
        return Err(AppError::bad_request("单个角色最多绑定 500 个账号"));
    }
    let account_ids = dedup_account_ids_ordered(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少为该角色绑定 1 个 Telegram 账号"));
    }
    principal.ensure_account_ids_access(storage, &account_ids)?;

    // 校验绑定账号真实存在
    let existing_acc_ids: HashSet<String> = storage
        .list_accounts()?
        .into_iter()
        .map(|a| a.id)
        .collect();
    if let Some(missing) = account_ids.iter().find(|id| !existing_acc_ids.contains(*id)) {
        return Err(AppError::bad_request(format!("绑定的账号不存在或已被删除: {missing}")));
    }

    if req.target_groups.len() > 200 {
        return Err(AppError::bad_request("单个角色最多绑定 200 个目标群组或频道"));
    }
    let mut seen_tg = HashSet::new();
    let mut target_groups = Vec::new();
    for mut g in req.target_groups {
        if g.group_id == 0 || g.group_id == i64::MIN {
            continue;
        }
        g.topic_id = g.topic_id.filter(|&id| id > 0);
        if seen_tg.insert((g.group_id, g.topic_id)) {
            target_groups.push(g);
        }
    }

    let slot_specs = parse_role_schedule_slot_specs(&req.schedule_time)?;
    if req.schedule_enabled && slot_specs.is_empty() {
        return Err(AppError::bad_request(
            "开启每日自动定时执行时，请填写至少一个触发时间（如 09:00 或 08:30@daily,12:00@incremental,21:00@daily:sentiment）",
        ));
    }
    let schedule_time = slot_specs
        .iter()
        .map(crate::tasks::workers::role_tasks::RoleScheduleSlotSpec::canonical_token)
        .collect::<Vec<_>>()
        .join(",");
    let active_start = clean_hhmm_opt(&req.active_start, "活跃开始时间")?;
    let active_end = clean_hhmm_opt(&req.active_end, "活跃结束时间")?;
    if active_start.is_empty() != active_end.is_empty() {
        return Err(AppError::bad_request(
            "活跃时段需同时填写开始和结束时间（均留空表示全天生效）",
        ));
    }

    let persona_prompt: String = req
        .persona_prompt
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(2000)
        .collect::<String>()
        .trim()
        .to_string();
    let remark: String = req
        .remark
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect::<String>()
        .trim()
        .to_string();

    // Inviter
    let invite_group_link: String = req
        .invite_group_link
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect::<String>()
        .trim()
        .to_string();
    let invite_targets: Vec<String> = {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for raw in req.invite_targets.iter().take(2000) {
            if let Some(parsed) = parse_invite_target_entry(raw) {
                if seen.insert(parsed.canonical_key()) {
                    out.push(serialize_invite_target_entry(&parsed));
                    if out.len() >= 1000 {
                        break;
                    }
                }
            }
        }
        out
    };
    let invite_fallback_dm_text: String = req
        .invite_fallback_dm_text
        .trim()
        .chars()
        .take(2000)
        .collect::<String>()
        .trim()
        .to_string();
    let invite_lead_tag: String = req
        .invite_lead_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.invite_lead_tag.trim().is_empty() && invite_lead_tag.is_empty() {
        return Err(AppError::bad_request(
            "拉群专员 CRM 线索筛选标签格式无效（请勿仅包含 # 或控制字符；不按标签筛选请留空）",
        ));
    }
    let invite_standby_tag: String = req
        .invite_standby_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(32)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.invite_standby_tag.trim().is_empty() && invite_standby_tag.is_empty() {
        return Err(AppError::bad_request(
            "拉群专员热备标签池格式无效（请勿仅包含 # 或控制字符；不启用热备请留空）",
        ));
    }
    if !invite_standby_tag.is_empty() && principal.is_account_scoped() && !principal.allows_tag(&invite_standby_tag) {
        return Err(AppError::forbidden(format!(
            "当前账号无权引用未授权的热备标签「#{invite_standby_tag}」"
        )));
    }
    let invite_daily_limit = req.invite_daily_limit.unwrap_or(15).clamp(1, 200);
    let invite_interval_secs = req.invite_interval_secs.unwrap_or(25).clamp(5, 3600);

    // Engager
    let engage_use_ai = req.engage_use_ai.unwrap_or(true);
    let engage_reply_to_recent = req.engage_reply_to_recent.unwrap_or(true);
    let engage_scripts = sanitize_string_list(&req.engage_scripts, 200, 600);
    let engage_reaction_emojis = {
        let cleaned: Vec<String> = req
            .engage_reaction_emojis
            .iter()
            .map(|s| {
                s.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(12)
                    .collect::<String>()
                    .trim()
                    .to_string()
            })
            .filter(|s| !s.is_empty())
            .take(20)
            .collect();
        if cleaned.is_empty() {
            vec!["👍".into(), "🔥".into(), "❤️".into(), "👏".into(), "🎉".into()]
        } else {
            cleaned
        }
    };
    let engage_reaction_probability = req.engage_reaction_probability.unwrap_or(60).min(100);
    let engage_messages_per_run = req.engage_messages_per_run.unwrap_or(2).clamp(1, 10);
    let engage_interval_min = req.engage_interval_min.unwrap_or(15).clamp(3, 600);
    if role_type == "engager" {
        if let Some(raw_max) = req.engage_interval_max {
            if raw_max < engage_interval_min {
                return Err(AppError::bad_request(
                    "气氛活跃员发言随机间隔上限不能小于下限",
                ));
            }
        }
    }
    let engage_interval_max = req
        .engage_interval_max
        .unwrap_or_else(|| 45u64.max(engage_interval_min))
        .clamp(engage_interval_min, 600);
    let engage_context_messages = req.engage_context_messages.unwrap_or(10).clamp(3, 25);

    // Collector
    let collector_rss_urls = sanitize_url_list(&req.collector_rss_urls, 20, "RSS 订阅源")?;
    let collector_web_urls = sanitize_url_list(&req.collector_web_urls, 15, "网页链接")?;
    let collector_tg_channels = sanitize_string_list(&req.collector_tg_channels, 15, 160);
    let mut collector_hotlist_platforms = Vec::new();
    {
        let mut seen_hp = HashSet::new();
        for raw_pid in req.collector_hotlist_platforms.iter().take(20) {
            let clean = raw_pid.trim().to_ascii_lowercase();
            if clean.is_empty() {
                continue;
            }
            if clean.len() > 48
                || !clean
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(AppError::bad_request(format!(
                    "热榜平台标识「{raw_pid}」格式无效，仅允许字母、数字、- 或 _"
                )));
            }
            if seen_hp.insert(clean.clone()) {
                collector_hotlist_platforms.push(clean);
                if collector_hotlist_platforms.len() >= 16 {
                    break;
                }
            }
        }
    }
    let collector_hotlist_api_url = req.collector_hotlist_api_url.trim().to_string();
    if !collector_hotlist_api_url.is_empty() {
        let probe_url = collector_hotlist_api_url.replace("{id}", "weibo");
        crate::notify::validate_webhook_url(&probe_url)?;
    }
    let collector_search_queries = sanitize_string_list(&req.collector_search_queries, 12, 120);
    let collector_search_engine = match req
        .collector_search_engine
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "google_news" => "google_news".to_string(),
        "bing_news" => "bing_news".to_string(),
        "tavily" => "tavily".to_string(),
        "serper" => "serper".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的联网搜索引擎「{other}」，仅支持 google_news / bing_news / tavily / serper"
            )));
        }
    };
    let raw_search_key = req.collector_search_api_key.trim();
    if raw_search_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("联网搜索 API Key 不能包含换行或控制字符"));
    }
    if raw_search_key.len() > 256 {
        return Err(AppError::bad_request("联网搜索 API Key 长度不能超过 256 字符"));
    }
    let collector_search_api_key = if raw_search_key == MASKED_SEARCH_API_KEY {
        existing
            .map(|e| e.collector_search_api_key.clone())
            .unwrap_or_default()
    } else {
        raw_search_key.to_string()
    };
    let collector_report_mode = match req.collector_report_mode.trim().to_ascii_lowercase().as_str()
    {
        "" | "incremental" => "incremental".to_string(),
        "current" => "current".to_string(),
        "daily" => "daily".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的信息收集推送模式「{other}」，仅支持 incremental / current / daily"
            )));
        }
    };
    let collector_filter_method = match req
        .collector_filter_method
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "keyword" => "keyword".to_string(),
        "ai" => "ai".to_string(),
        "hybrid" => "hybrid".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的信息筛选方式「{other}」，仅支持 keyword / ai / hybrid"
            )));
        }
    };
    let collector_ai_interests: String = req
        .collector_ai_interests
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(2000)
        .collect::<String>()
        .trim()
        .to_string();
    let collector_ai_min_score = {
        let raw = req.collector_ai_min_score.unwrap_or(0.65);
        if raw.is_finite() {
            (raw.clamp(0.0, 1.0) * 100.0).round() / 100.0
        } else {
            0.65
        }
    };
    let collector_keyword_rules: String = req
        .collector_keyword_rules
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .take(8_000)
        .collect::<String>()
        .trim()
        .to_string();
    if !collector_keyword_rules.is_empty() {
        validate_collector_keyword_rules(&collector_keyword_rules)?;
    }
    let collector_display_mode = match req
        .collector_display_mode
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "keyword" => "keyword".to_string(),
        "platform" => "platform".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的简报展示维度「{other}」，仅支持 keyword / platform"
            )));
        }
    };
    let collector_show_new_section = req.collector_show_new_section.unwrap_or(true);
    let mut collector_standalone_platforms = Vec::new();
    {
        let mut seen_sp = HashSet::new();
        for raw_pid in req.collector_standalone_platforms.iter().take(6) {
            let clean = raw_pid.trim().to_ascii_lowercase();
            if clean.is_empty() {
                continue;
            }
            if clean.len() > 48
                || !clean
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(AppError::bad_request(format!(
                    "独立大盘风向标平台标识「{raw_pid}」格式无效，仅允许字母、数字、- 或 _"
                )));
            }
            if seen_sp.insert(clean.clone()) {
                collector_standalone_platforms.push(clean);
                if collector_standalone_platforms.len() >= 3 {
                    break;
                }
            }
        }
    }
    let collector_standalone_top_n = req.collector_standalone_top_n.unwrap_or(3).clamp(1, 10);
    let collector_keywords = sanitize_string_list(&req.collector_keywords, 50, 48);
    let collector_rank_threshold = req.collector_rank_threshold.unwrap_or(5).clamp(1, 50);
    let sanitize_weight = |v: Option<f64>, default_val: f64| -> f64 {
        let raw = v.unwrap_or(default_val);
        if raw.is_finite() {
            raw.clamp(0.0, 10.0)
        } else {
            default_val
        }
    };
    let collector_weight_rank = sanitize_weight(req.collector_weight_rank, 0.6);
    let collector_weight_frequency = sanitize_weight(req.collector_weight_frequency, 0.3);
    let collector_weight_hotness = sanitize_weight(req.collector_weight_hotness, 0.1);
    let collector_lookback_hours = req.collector_lookback_hours.unwrap_or(24).clamp(1, 168);
    let collector_max_items = req.collector_max_items.unwrap_or(12).clamp(1, 50);
    let collector_use_ai = req.collector_use_ai.unwrap_or(true);
    let collector_ai_analysis_mode =
        match req.collector_ai_analysis_mode.trim().to_ascii_lowercase().as_str() {
            "" | "digest" => "digest".to_string(),
            "sentiment" => "sentiment".to_string(),
            "trend" => "trend".to_string(),
            "translate_zh" => "translate_zh".to_string(),
            other => {
                return Err(AppError::bad_request(format!(
                    "不支持的 AI 研判分析风格「{other}」，仅支持 digest / sentiment / trend / translate_zh"
                )));
            }
        };
    let collector_digest_prompt: String = req
        .collector_digest_prompt
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(2000)
        .collect::<String>()
        .trim()
        .to_string();
    let collector_header_title: String = req
        .collector_header_title
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_string();
    let collector_parse_mode = match req.collector_parse_mode.trim().to_ascii_lowercase().as_str() {
        "" | "plain" => "plain".to_string(),
        "markdown" => "markdown".to_string(),
        "html" => "html".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的日报排版模式「{other}」，仅支持 plain / markdown / html"
            )));
        }
    };

    // 角色类型专属必填完整性校验
    match role_type.as_str() {
        "inviter" => {
            if invite_group_link.is_empty() && target_groups.is_empty() {
                return Err(AppError::bad_request("拉群专员必须选择负责的目标群组或填写目标群链接"));
            }
            if !invite_group_link.is_empty()
                && parse_invite_group_id(&invite_group_link).is_none()
                && extract_clean_username(&invite_group_link).is_none()
            {
                return Err(AppError::bad_request(
                    "拉群目标群标识无效：请填写公开群 @用户名、t.me/username、t.me/c/<数字ID> 或数字群 ID（不支持私有 +邀请码）",
                ));
            }
            if invite_targets.is_empty() && invite_lead_tag.is_empty() {
                return Err(AppError::bad_request(
                    "拉群专员请至少填写待拉目标（支持 @用户名、+国际手机号或 TG UID），或指定一个 CRM 线索标签",
                ));
            }
        }
        "engager" => {
            if target_groups.is_empty() {
                return Err(AppError::bad_request("气氛活跃员至少需要绑定 1 个目标群组"));
            }
            if !engage_use_ai && engage_scripts.is_empty() && engage_reaction_probability == 0 {
                return Err(AppError::bad_request(
                    "关闭 AI 拟人接话时，请至少配置备用话术池或开启随机表情表态",
                ));
            }
        }
        "collector" => {
            if target_groups.is_empty() {
                return Err(AppError::bad_request("每日信息收集员至少需要绑定 1 个发布目标群组或频道"));
            }
            if collector_rss_urls.is_empty()
                && collector_web_urls.is_empty()
                && collector_tg_channels.is_empty()
                && collector_hotlist_platforms.is_empty()
                && collector_search_queries.is_empty()
                && collector_standalone_platforms.is_empty()
            {
                return Err(AppError::bad_request(
                    "每日信息收集员至少需要配置 1 个信息来源（全网热榜 / 主动联网搜索 / RSS 订阅源 / 网页链接 / Telegram 源频道）",
                ));
            }
            if !collector_search_queries.is_empty()
                && matches!(collector_search_engine.as_str(), "tavily" | "serper")
                && collector_search_api_key.is_empty()
            {
                return Err(AppError::bad_request(
                    "使用 Tavily / Serper 联网搜索时请填写对应的 API Key（免 Key 可直接选用 Google News 或 Bing News）",
                ));
            }
            if matches!(collector_filter_method.as_str(), "ai" | "hybrid")
                && collector_ai_interests.is_empty()
            {
                return Err(AppError::bad_request(
                    "启用 AI 语义兴趣筛选或混合筛选时，请填写自然语言「AI 兴趣画像」描述",
                ));
            }
            if !collector_tg_channels.is_empty() {
                let mut target_gids: HashSet<i64> = HashSet::new();
                for tg in &target_groups {
                    target_gids.insert(tg.group_id);
                    if tg.group_id < -1_000_000_000_000 {
                        let bare = -(tg.group_id + 1_000_000_000_000);
                        if bare > 0 {
                            target_gids.insert(bare);
                        }
                    } else if tg.group_id > 0 {
                        if let Some(bot_id) = tg
                            .group_id
                            .checked_add(1_000_000_000_000i64)
                            .and_then(|v| v.checked_neg())
                        {
                            target_gids.insert(bot_id);
                        }
                    }
                }
                let mut target_usernames: HashSet<String> = HashSet::new();
                let mut cache_aids: HashSet<&str> =
                    account_ids.iter().map(String::as_str).collect();
                for tg in &target_groups {
                    let taid = tg.account_id.trim();
                    if !taid.is_empty() {
                        cache_aids.insert(taid);
                    }
                }
                for aid in cache_aids {
                    if let Ok(Some((_, _, _, gs))) = storage.get_joined_groups_cache(aid) {
                        for g in gs {
                            if target_gids.contains(&g.id) {
                                let uname = g.username.trim().trim_start_matches('@').trim();
                                if !uname.is_empty() {
                                    target_usernames.insert(uname.to_ascii_lowercase());
                                }
                            }
                        }
                    }
                }
                for src in &collector_tg_channels {
                    let parsed_gid = parse_invite_group_id(src);
                    let parsed_uname = if parsed_gid.is_none() {
                        clean_channel_username(src)
                    } else {
                        None
                    };
                    if parsed_gid.is_none() && parsed_uname.is_none() {
                        return Err(AppError::bad_request(format!(
                            "Telegram 源频道「{src}」格式无效：请填写公开 @频道名、t.me/频道名、t.me/c/<数字ID> 或数字群/频道 ID"
                        )));
                    }
                    let is_self_loop = parsed_gid.is_some_and(|gid| target_gids.contains(&gid))
                        || parsed_uname
                            .as_deref()
                            .is_some_and(|u| target_usernames.contains(&u.to_ascii_lowercase()));
                    if is_self_loop {
                        return Err(AppError::bad_request(format!(
                            "Telegram 源频道「{src}」同时被设为发布目标群/频道，可能造成收集员自抓自发循环，请移除冲突源或目标"
                        )));
                    }
                }
            }
        }
        _ => {}
    }

    let schedule_jitter_mins = req.schedule_jitter_mins.unwrap_or(0).min(60);
    let mut schedule_weekdays: Vec<u8> = req
        .schedule_weekdays
        .iter()
        .copied()
        .filter(|d| (1..=7).contains(d))
        .collect();
    schedule_weekdays.sort_unstable();
    schedule_weekdays.dedup();
    let invite_lead_statuses: Vec<String> = req
        .invite_lead_statuses
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "new" | "contacted" | "replied" | "converted" | "ignored"))
        .collect();
    let invite_skip_already_invited = req.invite_skip_already_invited.unwrap_or(true);
    let invite_mark_lead_tag: String = req
        .invite_mark_lead_tag
        .trim()
        .trim_start_matches('#')
        .chars()
        .filter(|c| !c.is_control())
        .take(32)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.invite_mark_lead_tag.trim().is_empty() && invite_mark_lead_tag.is_empty() {
        return Err(AppError::bad_request(
            "拉群成功后 CRM 打标标签格式无效（请勿仅包含 # 或控制字符；不自动打标请留空）",
        ));
    }
    let invite_multi_group_mode = match req.invite_multi_group_mode.trim().to_ascii_lowercase().as_str() {
        "first" => "first".to_string(),
        "spread" => "spread".to_string(),
        _ => "round_robin".to_string(),
    };
    let engage_persona_pool = sanitize_string_list(&req.engage_persona_pool, 30, 400);
    let engage_duo_mode = req.engage_duo_mode.unwrap_or(false);
    let engage_skip_if_self_last_n = req.engage_skip_if_self_last_n.unwrap_or(2).min(10);
    let engage_skip_if_recent_busy_mins = req.engage_skip_if_recent_busy_mins.unwrap_or(0).min(1440);
    let engage_min_silent_mins = req.engage_min_silent_mins.unwrap_or(0).min(10080);
    let collector_exclude_keywords = sanitize_string_list(&req.collector_exclude_keywords, 60, 64);
    let collector_review_mode = req.collector_review_mode.unwrap_or(false);
    let collector_review_timeout_mins = if collector_review_mode {
        req.collector_review_timeout_mins.unwrap_or(0).min(2880)
    } else {
        0
    };
    let collector_review_timeout_action = match req
        .collector_review_timeout_action
        .as_deref()
        .map(str::trim)
        .unwrap_or("publish")
    {
        "" | "publish" => "publish".to_string(),
        "discard" => "discard".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "无效的审核超时兜底动作「{other}」，仅支持 publish / discard"
            )));
        }
    };
    let collector_notify_webhook = req.collector_notify_webhook.unwrap_or(false);
    let collector_notify_bot_id: String = req
        .collector_notify_bot_id
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if !collector_notify_bot_id.is_empty() {
        let Some(bot) = storage.get_managed_bot(&collector_notify_bot_id)? else {
            return Err(AppError::bad_request("指定的联动 Telegram Bot 不存在"));
        };
        if !crate::api::bots::principal_allows_bot(principal, &bot) {
            return Err(AppError::forbidden(
                "当前账号受分组标签隔离约束，无权绑定未授权分组下的联动 Telegram Bot",
            ));
        }
    }
    let mut collector_notify_omni_inbox_ids = Vec::new();
    {
        let mut seen_oi = HashSet::new();
        for raw_iid in req.collector_notify_omni_inbox_ids.iter().take(12) {
            let clean = raw_iid.trim().to_string();
            if clean.is_empty() || !seen_oi.insert(clean.clone()) {
                continue;
            }
            let Some(ib) = storage.get_omni_inbox(&clean)? else {
                return Err(AppError::bad_request(format!(
                    "指定的同步推送全渠道收件箱「{clean}」不存在"
                )));
            };
            if ib.channel_type == crate::models::OmniChannelType::WebWidget {
                return Err(AppError::bad_request(
                    "官网在线客服小组件不支持作为收集员广播推送目标，请选择企业微信/QQ/社媒/API 通道",
                ));
            }
            if !crate::api::omnichannel::inbox_visible_to_principal(principal, &ib) {
                return Err(AppError::forbidden(
                    "当前账号受分组标签隔离约束，无权绑定未授权分组下的全渠道收件箱",
                ));
            }
            collector_notify_omni_inbox_ids.push(clean);
            if collector_notify_omni_inbox_ids.len() >= 10 {
                break;
            }
        }
    }
    let collector_cover_image_url = req.collector_cover_image_url.trim().to_string();
    if !collector_cover_image_url.is_empty() {
        crate::notify::validate_webhook_url(&collector_cover_image_url)?;
    }
    let standby_tag: String = req
        .standby_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.standby_tag.trim().is_empty() && standby_tag.is_empty() {
        return Err(AppError::bad_request(
            "角色热备替补标签池格式无效（请勿仅包含 # 或控制字符；不启用热备请留空）",
        ));
    }
    if !standby_tag.is_empty() && !principal.allows_tag(&standby_tag) {
        return Err(AppError::forbidden(format!(
            "当前账号无权绑定未授权的热备标签池「#{standby_tag}」"
        )));
    }
    let collector_followup_role_id: String = req
        .collector_followup_role_id
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let collector_followup_delay_secs = req
        .collector_followup_delay_secs
        .unwrap_or(180)
        .clamp(30, 1800);
    if !collector_followup_role_id.is_empty() {
        let Some(target_follow) = storage.get_account_role(&collector_followup_role_id)? else {
            return Err(AppError::bad_request("指定的联动气氛活跃员角色不存在"));
        };
        if target_follow.role_type != "engager" {
            return Err(AppError::bad_request("早报后置联动仅支持绑定「气氛活跃员」角色"));
        }
        let allowed_for_follow = load_allowed_account_ids(storage, principal)?;
        if !role_visible_to_principal(&target_follow, principal, &allowed_for_follow) {
            return Err(AppError::forbidden(
                "当前账号受分组标签隔离约束，无权联动其他分组下的气氛活跃员角色",
            ));
        }
    }

    let now = now_str();
    let id = existing
        .map(|e| e.id.clone())
        .or_else(|| {
            req.id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 64)
                .map(String::from)
        })
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    Ok(AccountRoleProfile {
        id,
        name: clean_name,
        role_type,
        enabled: req.enabled,
        account_ids,
        persona_prompt,
        target_groups,
        remark,
        standby_tag,
        schedule_enabled: req.schedule_enabled,
        schedule_time,
        schedule_jitter_mins,
        schedule_weekdays,
        active_start,
        active_end,
        invite_group_link,
        invite_targets,
        invite_lead_tag,
        invite_lead_statuses,
        invite_skip_already_invited,
        invite_mark_lead_tag,
        invite_multi_group_mode,
        invite_group_cursor: existing.map(|e| e.invite_group_cursor).unwrap_or(0),
        invite_daily_limit,
        invite_interval_secs,
        invite_standby_tag,
        invite_fallback_dm_text,
        engage_use_ai,
        engage_reply_to_recent,
        engage_persona_pool,
        engage_duo_mode,
        engage_skip_if_self_last_n,
        engage_skip_if_recent_busy_mins,
        engage_min_silent_mins,
        engage_scripts,
        engage_reaction_emojis,
        engage_reaction_probability,
        engage_messages_per_run,
        engage_interval_min,
        engage_interval_max,
        engage_context_messages,
        collector_rss_urls,
        collector_web_urls,
        collector_tg_channels,
        collector_hotlist_platforms,
        collector_hotlist_api_url,
        collector_search_queries,
        collector_search_engine,
        collector_search_api_key,
        collector_report_mode,
        collector_filter_method,
        collector_ai_interests,
        collector_ai_min_score,
        collector_keyword_rules,
        collector_display_mode,
        collector_show_new_section,
        collector_standalone_platforms,
        collector_standalone_top_n,
        collector_keywords,
        collector_exclude_keywords,
        collector_rank_threshold,
        collector_weight_rank,
        collector_weight_frequency,
        collector_weight_hotness,
        collector_lookback_hours,
        collector_max_items,
        collector_use_ai,
        collector_ai_analysis_mode,
        collector_digest_prompt,
        collector_header_title,
        collector_parse_mode,
        collector_silent: req.collector_silent,
        collector_no_webpage: req.collector_no_webpage.unwrap_or(true),
        collector_pin_after_send: req.collector_pin_after_send,
        collector_review_mode,
        collector_notify_webhook,
        collector_notify_bot_id,
        collector_notify_omni_inbox_ids,
        collector_cover_image_url,
        collector_followup_role_id,
        collector_followup_delay_secs,
        collector_review_timeout_mins,
        collector_review_timeout_action,
        last_run_at: existing.map(|e| e.last_run_at.clone()).unwrap_or_default(),
        last_run_slot: existing.map(|e| e.last_run_slot.clone()).unwrap_or_default(),
        last_status: existing.map(|e| e.last_status.clone()).unwrap_or_default(),
        total_runs: existing.map(|e| e.total_runs).unwrap_or(0),
        created_at: existing
            .map(|e| e.created_at.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    })
}

/// 创建或更新一个账号角色方案。
pub async fn save_account_role_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveAccountRoleReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = if let Some(ref rid) = req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(prev) = state.storage.get_account_role(rid)? {
            let allowed = load_allowed_account_ids(&state.storage, &principal)?;
            if !role_visible_to_principal(&prev, &principal, &allowed) {
                return Err(AppError::forbidden("无权修改其他分组的账号角色方案"));
            }
            Some(prev)
        } else {
            None
        }
    } else {
        None
    };

    let is_create = existing.is_none();
    let profile = validate_and_build_role_profile(req, existing.as_ref(), &principal, &state.storage)?;
    state.storage.upsert_account_role(&profile)?;
    if !is_create {
        let active_keys_lower: HashSet<String> = if profile.role_type == "collector" {
            profile
                .collector_rss_urls
                .iter()
                .chain(profile.collector_web_urls.iter())
                .chain(profile.collector_tg_channels.iter())
                .chain(profile.collector_hotlist_platforms.iter())
                .chain(profile.collector_standalone_platforms.iter())
                .chain(profile.collector_search_queries.iter())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            HashSet::new()
        };
        let _ = state
            .storage
            .retain_role_source_health(&profile.id, &active_keys_lower);
    }
    state.tasks.append_audit_log(
        "-",
        if is_create { "新建账号角色" } else { "更新账号角色" },
        "成功",
        &format!(
            "「{}」({}) · {} 个账号 / {} 个目标群",
            profile.name,
            profile.role_type,
            profile.account_ids.len(),
            profile.target_groups.len()
        ),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "role": mask_role_secrets(profile) })))
}

/// 删除指定账号角色方案。
pub async fn delete_account_role_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(role_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_role(&state, &principal, &role_id)?;
    let deleted = state.storage.delete_account_role(&existing.id)?;
    if deleted {
        state.tasks.append_audit_log(
            "-",
            "删除账号角色",
            "成功",
            &format!("已删除角色「{}」({})", existing.name, existing.role_type),
            &principal.username,
        );
    }
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

#[derive(Debug, Deserialize)]
pub struct ToggleAccountRoleReq {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub schedule_enabled: Option<bool>,
}

/// 快捷切换角色总开关或每日定时执行开关。
pub async fn toggle_account_role_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(role_id): Path<String>,
    Json(req): Json<ToggleAccountRoleReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_role(&state, &principal, &role_id)?;
    if req.schedule_enabled == Some(true)
        && parse_role_schedule_slots(&existing.schedule_time)?.is_empty()
    {
        return Err(AppError::bad_request(
            "请先在编辑弹窗中配置每日执行时间（如 09:00）再开启定时自动执行",
        ));
    }
    let updated = state
        .storage
        .update_account_role_in_place(&existing.id, |r| {
            if let Some(en) = req.enabled {
                r.enabled = en;
            }
            if let Some(se) = req.schedule_enabled {
                r.schedule_enabled = se;
            }
            r.updated_at = now_str();
        })?
        .ok_or_else(|| AppError::not_found("未找到指定的账号角色方案"))?;
    Ok(Json(json!({ "ok": true, "role": mask_role_secrets(updated) })))
}

/// 一键立即执行指定账号角色（启动后台任务并返回 `TaskRecord`）。
pub async fn run_account_role_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(role_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let role = load_authorized_role(&state, &principal, &role_id)?;
    let task = start_account_role_task(&state.storage, &state.tasks, &role, "manual", None)?;
    state.tasks.append_audit_log(
        "-",
        "立即运行账号角色",
        "成功",
        &format!("角色「{}」({}) -> 任务 {}", role.name, role.role_type, task.name),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "task": task,
    })))
}

/// 信息收集员试抓并生成每日资讯简报预览（只抓取和排版，不实际发群，也不写入 7 日去重历史）。
pub async fn preview_role_digest_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(role_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let role = load_authorized_role(&state, &principal, &role_id)?;
    if role.role_type != "collector" {
        return Err(AppError::bad_request("仅「每日信息收集员」角色支持抓取与日报预览"));
    }
    let settings = state.storage.get_settings()?;
    let outcome = collect_role_sources_ex(
        &role,
        &settings,
        &state.storage,
        &state.history_pool,
        &state.shutdown_cancel,
    )
    .await;
    let items_raw = outcome.items;
    let standalone_items = outcome.standalone_items;
    let mut warnings = outcome.warnings;
    let seen_set = state
        .storage
        .get_role_digest_seen_set(&role.id)
        .unwrap_or_default();
    let seen_history_count = seen_set.len();
    let (selected_items, new_item_count, skipped_seen_count) = select_collector_report_items(
        &role,
        &state.storage,
        items_raw.clone(),
        &seen_set,
        false,
    );
    let display_items = if !selected_items.is_empty() {
        selected_items
    } else {
        if skipped_seen_count > 0 {
            warnings.push(format!(
                "当前处于「增量监控」模式，抓取到的 {skipped_seen_count} 条资讯均已在近 7 日发群过；正式执行时将静默跳过防刷屏，下方仍展示排版预览（也可切换为「当前热榜」或「当日汇总」模式）"
            ));
        }
        items_raw
    };
    let mut already_sent_count = 0usize;
    let mut already_sent_indices: Vec<usize> = Vec::new();
    for (idx, it) in display_items.iter().enumerate() {
        if seen_set.contains(&collected_item_fingerprint(it)) {
            already_sent_count += 1;
            already_sent_indices.push(idx);
        }
    }
    let (digest_text, used_ai, ai_note) = if display_items.is_empty() && standalone_items.is_empty() {
        (String::new(), false, None)
    } else {
        compose_role_digest_text_ex(&role, &settings, &display_items, &standalone_items).await
    };
    Ok(Json(json!({
        "ok": true,
        "report_mode": role.collector_report_mode,
        "filter_method": role.collector_filter_method,
        "display_mode": role.collector_display_mode,
        "show_new_section": role.collector_show_new_section,
        "ai_analysis_mode": role.collector_ai_analysis_mode,
        "item_count": display_items.len(),
        "new_item_count": new_item_count,
        "already_sent_count": already_sent_count,
        "already_sent_indices": already_sent_indices,
        "seen_history_count": seen_history_count,
        "items": display_items,
        "standalone_items": standalone_items,
        "digest_text": digest_text,
        "used_ai": used_ai,
        "ai_note": ai_note,
        "warnings": warnings,
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct PreviewRoleEngageReq {
    #[serde(default)]
    pub group_title: String,
    #[serde(default)]
    pub sample_messages: Vec<String>,
}

/// 气氛活跃员 AI 拟人语气试听预览（不连接 Telegram、不发群）。
pub async fn preview_role_engage_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(role_id): Path<String>,
    body: Option<Json<PreviewRoleEngageReq>>,
) -> AppResult<Json<serde_json::Value>> {
    let role = load_authorized_role(&state, &principal, &role_id)?;
    if role.role_type != "engager" {
        return Err(AppError::bad_request("仅「气氛活跃员」角色支持 AI 发言试听预览"));
    }
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let settings = state.storage.get_settings()?;
    let (reply_text, used_ai, ai_note, fallback_sample, sample_emoji) =
        preview_role_engage_reply(&role, &settings, &req.group_title, &req.sample_messages).await;
    let (script_pool_total, group_pool_status) = role_engage_script_pool_status(&state.storage, &role);
    Ok(Json(json!({
        "ok": true,
        "reply_text": reply_text,
        "used_ai": used_ai,
        "ai_note": ai_note,
        "fallback_sample": fallback_sample,
        "sample_emoji": sample_emoji,
        "script_pool_total": script_pool_total,
        "group_pool_status": group_pool_status,
    })))
}

/// 计算气氛活跃员各目标群的话术池余量：话术池去重总句数，以及每群近 5 日已用/仍可用的新鲜句数（供试听弹窗预警话术枯竭）。
pub fn role_engage_script_pool_status(
    storage: &Storage,
    role: &AccountRoleProfile,
) -> (usize, Vec<serde_json::Value>) {
    let script_fps: HashSet<String> = role
        .engage_scripts
        .iter()
        .map(|s| Storage::engage_line_fingerprint(s))
        .filter(|f| !f.is_empty())
        .collect();
    let mut seen_gids = HashSet::new();
    let status = role
        .target_groups
        .iter()
        .filter(|g| g.group_id != 0 && seen_gids.insert(g.group_id))
        .take(40)
        .map(|g| {
            let mem = storage.get_role_engage_memory(&role.id, g.group_id);
            let used: HashSet<&str> = mem.iter().map(|(fp, _)| fp.as_str()).collect();
            let fresh = script_fps.iter().filter(|f| !used.contains(f.as_str())).count();
            json!({
                "group_id": g.group_id,
                "group_title": g.group_title,
                "memory_lines": mem.len(),
                "fresh_scripts": fresh,
            })
        })
        .collect();
    (script_fps.len(), status)
}

/// 清空指定信息收集员角色的近 7 日跨运行资讯去重指纹账本。
pub async fn clear_role_digest_seen_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(role_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let role = load_authorized_role(&state, &principal, &role_id)?;
    if role.role_type != "collector" {
        return Err(AppError::bad_request("仅「每日信息收集员」角色存在资讯去重历史"));
    }
    let cleared = state.storage.clear_role_digest_seen(&role.id)?;
    state.tasks.append_audit_log(
        "-",
        "清空角色资讯去重",
        "成功",
        &format!("角色「{}」已清空 {cleared} 条历史去重指纹", role.name),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "cleared": cleared,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchToggleAccountRolesReq {
    pub ids: Vec<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub schedule_enabled: Option<bool>,
}

/// 批量切换多个账号角色方案的启用态或每日定时开关（严格多租户隔离）。
pub async fn batch_toggle_account_roles_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchToggleAccountRolesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.enabled.is_none() && req.schedule_enabled.is_none() {
        return Err(AppError::bad_request("请指定要切换的 enabled 或 schedule_enabled 状态"));
    }
    let clean_ids: HashSet<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if clean_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择 1 个角色方案"));
    }
    let allowed = load_allowed_account_ids(&state.storage, &principal)?;
    let all_roles = state.storage.list_account_roles()?;
    let mut authorized_ids = HashSet::new();
    let mut skipped_no_schedule = 0usize;
    for r in &all_roles {
        if !clean_ids.contains(&r.id) {
            continue;
        }
        if !role_visible_to_principal(r, &principal, &allowed) {
            return Err(AppError::forbidden("批量操作包含无权访问的其他分组角色方案"));
        }
        if req.schedule_enabled == Some(true)
            && parse_role_schedule_slots(&r.schedule_time)
                .map(|v| v.is_empty())
                .unwrap_or(true)
        {
            skipped_no_schedule += 1;
            continue;
        }
        authorized_ids.insert(r.id.clone());
    }
    let now = now_str();
    let updated = state.storage.update_account_roles_batch(|roles| {
        let mut cnt = 0usize;
        for r in roles.iter_mut() {
            if !authorized_ids.contains(&r.id) {
                continue;
            }
            if let Some(en) = req.enabled {
                r.enabled = en;
            }
            if let Some(se) = req.schedule_enabled {
                r.schedule_enabled = se;
            }
            r.updated_at = now.clone();
            cnt += 1;
        }
        cnt
    })?;
    if updated > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量切换账号角色",
            "成功",
            &format!(
                "已更新 {updated} 个角色方案（enabled={:?}, schedule_enabled={:?}）",
                req.enabled, req.schedule_enabled
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "updated": updated,
        "skipped_no_schedule": skipped_no_schedule,
    })))
}

/// 清空指定拉群专员角色的 30 日已邀请/隐私拒绝跨天去重账本。
pub async fn clear_role_invite_ledger_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(role_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let role = load_authorized_role(&state, &principal, &role_id)?;
    if role.role_type != "inviter" {
        return Err(AppError::bad_request("仅「拉群专员」角色存在已拉去重账本"));
    }
    let cleared = state.storage.clear_role_invite_ledger(&role.id)?;
    state.tasks.append_audit_log(
        "-",
        "清空拉群去重账本",
        "成功",
        &format!("角色「{}」已清空 {cleared} 条历史拉群去重记录", role.name),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "cleared": cleared })))
}

/// 纯函数：基于本地完整已加群缓存检测启用角色中「健康绑定账号尚未加入目标群」的成员缺口，
/// 自动借其他账号缓存反查缺失群组的公开 `@username`，支持前端一键转交「批量加群」补齐。
pub fn detect_role_membership_gaps(
    roles: &[AccountRoleProfile],
    healthy_account_ids: &HashSet<String>,
    account_labels: &HashMap<String, String>,
    joined_ids_by_acc: &HashMap<String, HashSet<i64>>,
    group_username_by_id: &HashMap<i64, String>,
) -> HashMap<String, Vec<serde_json::Value>> {
    let mut out: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    for r in roles {
        if !r.enabled || r.target_groups.is_empty() {
            continue;
        }
        let mut gaps = Vec::new();
        let mut seen = HashSet::new();
        for aid in dedup_account_ids_ordered(&r.account_ids) {
            if !healthy_account_ids.contains(&aid) {
                continue;
            }
            let Some(joined_set) = joined_ids_by_acc.get(&aid) else {
                continue;
            };
            for g in &r.target_groups {
                if g.group_id == 0 || joined_set.contains(&g.group_id) {
                    continue;
                }
                if !seen.insert((aid.clone(), g.group_id)) {
                    continue;
                }
                let username = group_username_by_id
                    .get(&g.group_id)
                    .cloned()
                    .unwrap_or_default();
                gaps.push(json!({
                    "account_id": aid,
                    "account_label": account_labels.get(&aid).cloned().unwrap_or_else(|| aid.clone()),
                    "group_id": g.group_id,
                    "group_title": g.group_title,
                    "username": username,
                }));
                if gaps.len() >= 100 {
                    break;
                }
            }
            if gaps.len() >= 100 {
                break;
            }
        }
        if !gaps.is_empty() {
            out.insert(r.id.clone(), gaps);
        }
    }
    out
}

/// 汇总气氛活跃员「绑定账号 × 负责群」范围内仍在 7 天有效期的禁言/无发言权限记录。
pub fn role_engage_write_block_rows(
    role: &AccountRoleProfile,
    ledger: &HashMap<(String, i64), (i64, String)>,
    account_labels: &HashMap<String, String>,
) -> Vec<serde_json::Value> {
    if ledger.is_empty() {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for acc_id in dedup_account_ids_ordered(&role.account_ids) {
        for g in &role.target_groups {
            if !seen.insert((acc_id.clone(), g.group_id)) {
                continue;
            }
            if let Some((ts, reason)) = ledger.get(&(acc_id.clone(), g.group_id)) {
                let at = chrono::DateTime::from_timestamp(*ts, 0)
                    .map(|d| d.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                rows.push(json!({
                    "account_id": acc_id,
                    "account_label": account_labels.get(&acc_id).cloned().unwrap_or_else(|| acc_id.clone()),
                    "group_id": g.group_id,
                    "group_title": g.group_title,
                    "reason": reason,
                    "blocked_at": at,
                }));
            }
        }
    }
    rows
}

/// 解除指定气氛活跃员角色范围内全部「账号 × 群」禁言跳过记录（运营确认已解禁后恢复调度）。
pub async fn clear_role_write_blocks_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(role_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let role = load_authorized_role(&state, &principal, &role_id)?;
    if role.role_type != "engager" {
        return Err(AppError::bad_request("仅「气氛活跃员」角色存在禁言跳过记录"));
    }
    let pairs: Vec<(String, i64)> = dedup_account_ids_ordered(&role.account_ids)
        .into_iter()
        .flat_map(|acc| role.target_groups.iter().map(move |g| (acc.clone(), g.group_id)))
        .collect();
    let cleared = state.storage.clear_engage_write_blocks(&pairs)?;
    state.tasks.append_audit_log(
        "-",
        "解除活跃禁言记录",
        "成功",
        &format!("角色「{}」已解除 {cleared} 条「账号 × 群」禁言跳过记录", role.name),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "cleared": cleared })))
}

/// 清空指定气氛活跃员角色的近 5 日跨天按群防复读发言记忆。
pub async fn clear_role_engage_memory_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(role_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let role = load_authorized_role(&state, &principal, &role_id)?;
    if role.role_type != "engager" {
        return Err(AppError::bad_request("仅「气氛活跃员」角色存在发言防复读记忆"));
    }
    let cleared = state.storage.clear_role_engage_memory(&role.id)?;
    state.tasks.append_audit_log(
        "-",
        "清空活跃发言记忆",
        "成功",
        &format!("角色「{}」已清空 {cleared} 条近 5 日防复读发言记忆", role.name),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "cleared": cleared })))
}

/// 列出当前主体可见的全部信息收集员待审/历史日报草稿。
pub async fn list_role_digest_drafts_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let allowed = load_allowed_account_ids(&state.storage, &principal)?;
    let visible_role_ids: HashSet<String> = state
        .storage
        .list_account_roles()?
        .into_iter()
        .filter(|r| role_visible_to_principal(r, &principal, &allowed))
        .map(|r| r.id)
        .collect();
    let drafts: Vec<_> = state
        .storage
        .list_role_digest_drafts()?
        .into_iter()
        .filter(|d| visible_role_ids.contains(&d.role_id))
        .collect();
    Ok(Json(json!({ "ok": true, "drafts": drafts })))
}

#[derive(Debug, Deserialize, Default)]
pub struct PublishRoleDigestDraftReq {
    #[serde(default)]
    pub digest_text: Option<String>,
}

/// 审核通过并立即发布一份待审日报草稿（支持在发布前在线微调正文）。
pub async fn publish_role_digest_draft_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(draft_id): Path<String>,
    body: Option<Json<PublishRoleDigestDraftReq>>,
) -> AppResult<Json<serde_json::Value>> {
    let mut draft = state
        .storage
        .get_role_digest_draft(draft_id.trim())?
        .ok_or_else(|| AppError::not_found("未找到指定的日报草稿"))?;
    let role = load_authorized_role(&state, &principal, &draft.role_id)?;
    if let Some(Json(req)) = body {
        if let Some(edited) = req.digest_text {
            let trimmed = edited.trim();
            if trimmed.is_empty() {
                return Err(AppError::bad_request("日报正文不能为空"));
            }
            if trimmed.encode_utf16().count() > 16_000 {
                return Err(AppError::bad_request(
                    "日报正文超过 16000 字符上限（超长简报在 16000 字内会自动按段落拆分为多条消息发送）",
                ));
            }
            draft.digest_text = trimmed.to_string();
            state.storage.upsert_role_digest_draft(&draft)?;
        }
    }
    let task = start_publish_digest_draft_task(&state.storage, &state.tasks, &role, &draft)?;
    state.tasks.append_audit_log(
        "-",
        "审核发布日报草稿",
        "成功",
        &format!("角色「{}」草稿 {} -> 任务 {}", role.name, draft.id, task.name),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "task": task })))
}

/// 丢弃/删除指定日报草稿。
pub async fn delete_role_digest_draft_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(draft_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let draft = state
        .storage
        .get_role_digest_draft(draft_id.trim())?
        .ok_or_else(|| AppError::not_found("未找到指定的日报草稿"))?;
    let _role = load_authorized_role(&state, &principal, &draft.role_id)?;
    let deleted = state.storage.delete_role_digest_draft(&draft.id)?;
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

/// 一键清理当前主体可见角色下已处理（`published` / `discarded`）的历史日报草稿，严格保留所有 `pending` 待审草稿。
pub async fn clear_processed_role_digest_drafts_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let visible_opt = if principal.is_account_scoped() {
        let allowed = load_allowed_account_ids(&state.storage, &principal)?;
        let vis: HashSet<String> = state
            .storage
            .list_account_roles()?
            .into_iter()
            .filter(|r| role_visible_to_principal(r, &principal, &allowed))
            .map(|r| r.id)
            .collect();
        Some(vis)
    } else {
        None
    };
    let cleared = state
        .storage
        .clear_processed_role_digest_drafts(visible_opt.as_ref())?;
    if cleared > 0 {
        state.tasks.append_audit_log(
            "-",
            "清理历史日报草稿",
            "成功",
            &format!("已清理 {cleared} 份已发布/已丢弃历史日报草稿"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "ok": true, "cleared": cleared })))
}

/// 导出当前主体可见的全部账号角色方案（便携 JSON 格式，便于跨环境迁移或复用模板）。
pub async fn export_account_roles_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let allowed = load_allowed_account_ids(&state.storage, &principal)?;
    let roles: Vec<AccountRoleProfile> = state
        .storage
        .list_account_roles()?
        .into_iter()
        .filter(|r| role_visible_to_principal(r, &principal, &allowed))
        .map(strip_role_secrets_for_export)
        .collect();
    Ok(Json(json!({
        "ok": true,
        "exported_at": now_str(),
        "count": roles.len(),
        "roles": roles,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ImportAccountRolesReq {
    pub roles: Vec<SaveAccountRoleReq>,
    /// 可选：当导出自其他环境导致原 `account_ids` 在本机不存在时，自动绑定到这批兜底账号 ID
    #[serde(default)]
    pub fallback_account_ids: Vec<String>,
}

/// 批量导入账号角色方案核心逻辑（优先导入非收集员角色以无损重映射 `collector_followup_role_id` 联动链、
/// 自动清理跨实例失效/越权 Bot 与热备标签引用、并将跨实例失效的 `target_groups.account_id` 换绑至可用账号且清除旧 `access_hash`）。
pub(crate) fn import_account_roles_inner(
    storage: &Storage,
    principal: &AuthPrincipal,
    req: ImportAccountRolesReq,
) -> AppResult<(usize, usize, Vec<String>)> {
    if req.roles.is_empty() {
        return Err(AppError::bad_request("导入列表为空"));
    }
    if req.roles.len() > 100 {
        return Err(AppError::bad_request("单次最多导入 100 套角色方案"));
    }
    let allowed = load_allowed_account_ids(storage, principal)?;
    let visible_accounts: HashMap<String, String> = storage
        .list_accounts()?
        .into_iter()
        .filter(|a| !principal.is_account_scoped() || allowed.contains(&a.id))
        .map(|a| {
            let lbl = a.display_label();
            (a.id, lbl)
        })
        .collect();
    let fallback_ids: Vec<String> = dedup_account_ids_ordered(&req.fallback_account_ids)
        .into_iter()
        .filter(|id| visible_accounts.contains_key(id))
        .collect();

    // 非收集员（engager/inviter）先入库，收集员（collector）后入库，确保同包导出的「收集员 → 活跃员」接力链路按新 ID 自动重连
    let mut ordered: Vec<(usize, SaveAccountRoleReq)> = req.roles.into_iter().enumerate().collect();
    ordered.sort_by_key(|(idx, r)| {
        let is_collector = r.role_type.trim().eq_ignore_ascii_case("collector");
        (if is_collector { 1u8 } else { 0u8 }, *idx)
    });

    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut orig_to_new_id: HashMap<String, String> = HashMap::new();

    for (idx, mut item) in ordered {
        let orig_id = item
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        // 导入作为新副本，且默认关闭定时防止跨环境导入立即触发
        item.id = None;
        item.schedule_enabled = false;
        let kept_accs: Vec<String> = item
            .account_ids
            .into_iter()
            .map(|id| id.trim().to_string())
            .filter(|id| visible_accounts.contains_key(id))
            .collect();
        item.account_ids = if kept_accs.is_empty() {
            fallback_ids.clone()
        } else {
            kept_accs
        };
        if let Some(primary_aid) = item.account_ids.first().cloned() {
            let primary_label = visible_accounts
                .get(&primary_aid)
                .cloned()
                .unwrap_or_else(|| primary_aid.clone());
            for tg in &mut item.target_groups {
                if !visible_accounts.contains_key(tg.account_id.trim()) {
                    tg.account_id = primary_aid.clone();
                    tg.account_label = primary_label.clone();
                    // Telegram access_hash 与具体账号强绑定，换绑至其他账号后必须清空旧哈希防 RPC 错配
                    tg.access_hash = None;
                }
            }
        }
        if principal.is_account_scoped() {
            let st_clean = item.standby_tag.trim().trim_start_matches('#').trim();
            if !st_clean.is_empty() && !principal.allows_tag(st_clean) {
                item.standby_tag.clear();
            }
            let ist_clean = item.invite_standby_tag.trim().trim_start_matches('#').trim();
            if !ist_clean.is_empty() && !principal.allows_tag(ist_clean) {
                item.invite_standby_tag.clear();
            }
        }
        if !item.collector_notify_bot_id.trim().is_empty() {
            let bot_ok = storage
                .get_managed_bot(item.collector_notify_bot_id.trim())
                .ok()
                .flatten()
                .is_some_and(|b| crate::api::bots::principal_allows_bot(principal, &b));
            if !bot_ok {
                item.collector_notify_bot_id.clear();
            }
        }
        if !item.collector_notify_omni_inbox_ids.is_empty() {
            item.collector_notify_omni_inbox_ids.retain(|iid| {
                storage
                    .get_omni_inbox(iid.trim())
                    .ok()
                    .flatten()
                    .is_some_and(|ib| {
                        ib.channel_type != crate::models::OmniChannelType::WebWidget
                            && crate::api::omnichannel::inbox_visible_to_principal(principal, &ib)
                    })
            });
        }
        let follow_id = item.collector_followup_role_id.trim().to_string();
        if !follow_id.is_empty() {
            if let Some(mapped_id) = orig_to_new_id.get(&follow_id) {
                item.collector_followup_role_id = mapped_id.clone();
            } else {
                let follow_ok = storage
                    .get_account_role(&follow_id)
                    .ok()
                    .flatten()
                    .is_some_and(|r| {
                        r.role_type == "engager" && role_visible_to_principal(&r, principal, &allowed)
                    });
                if !follow_ok {
                    item.collector_followup_role_id.clear();
                }
            }
        }
        let label = if item.name.trim().is_empty() {
            format!("第 {} 项", idx + 1)
        } else {
            item.name.trim().to_string()
        };
        match validate_and_build_role_profile(item, None, principal, storage) {
            Ok(profile) => match storage.upsert_account_role(&profile) {
                Ok(()) => {
                    if let Some(old_id) = orig_id {
                        orig_to_new_id.insert(old_id, profile.id.clone());
                    }
                    imported += 1;
                }
                Err(e) => {
                    skipped += 1;
                    errors.push(format!("{label}: {e}"));
                }
            },
            Err(e) => {
                skipped += 1;
                errors.push(format!("{label}: {e}"));
            }
        }
    }
    Ok((imported, skipped, errors))
}

/// 批量导入账号角色方案 JSON（默认关闭定时以防导入瞬间误触发，严格校验 SSRF 与 RBAC 权限）。
pub async fn import_account_roles_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ImportAccountRolesReq>,
) -> AppResult<Json<serde_json::Value>> {
    let (imported, skipped, errors) = import_account_roles_inner(&state.storage, &principal, req)?;

    if imported > 0 {
        state.tasks.append_audit_log(
            "-",
            "导入账号角色",
            "成功",
            &format!("成功导入 {imported} 套账号角色方案（跳过 {skipped} 套）"),
            &principal.username,
        );
    }

    Ok(Json(json!({
        "ok": true,
        "imported": imported,
        "skipped": skipped,
        "errors": errors,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct GenerateRoleEngageScriptsReq {
    #[serde(default)]
    pub persona: String,
    #[serde(default)]
    pub existing_scripts: Vec<String>,
    #[serde(default)]
    pub count: Option<usize>,
}

/// 为活跃气氛员（engager）角色使用全局 OpenAI 兼容大模型一键批量扩写不重复的拟人暖群话术（`POST /api/roles/ai-scripts`）。
pub async fn generate_role_engage_scripts_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<GenerateRoleEngageScriptsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.role == "support" {
        return Err(AppError::forbidden("客服角色无权操作账号角色配置"));
    }
    if req.existing_scripts.len() > 200 {
        return Err(AppError::bad_request("现有话术池条数过多，请精简至 200 条以内"));
    }
    let settings = state.storage.get_settings()?;
    let count = req.count.unwrap_or(8).clamp(3, 15);
    let scripts = crate::notify::generate_role_engage_scripts(
        &settings,
        &req.persona,
        &req.existing_scripts,
        count,
    )
    .await?;
    Ok(Json(json!({
        "ok": true,
        "count": scripts.len(),
        "scripts": scripts,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct SearchRoleIntelQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub role_id: Option<String>,
    #[serde(default)]
    pub source_kind: Option<String>,
    #[serde(default)]
    pub topic_group: Option<String>,
    #[serde(default)]
    pub days: Option<u32>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 检索近 30 日历史情报归档库并返回话题生命周期趋势分析（严格多租户隔离）。
pub async fn search_role_intel_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(query): Query<SearchRoleIntelQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let allowed = load_allowed_account_ids(&state.storage, &principal)?;
    let visible_role_ids: HashSet<String> = state
        .storage
        .list_account_roles()?
        .into_iter()
        .filter(|r| role_visible_to_principal(r, &principal, &allowed))
        .map(|r| r.id)
        .collect();
    if let Some(rid) = query.role_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if principal.is_account_scoped() && !visible_role_ids.contains(rid) {
            return Err(AppError::forbidden("当前账号无权查询其他分组收集员的历史情报归档"));
        }
    }
    let days = query.days.unwrap_or(14).clamp(1, 30);
    let limit = query.limit.unwrap_or(120).clamp(1, 300);
    let scoped_opt = if principal.is_account_scoped() {
        Some(&visible_role_ids)
    } else {
        None
    };
    let entries = state.storage.query_role_intel_archive(
        scoped_opt,
        query.role_id.as_deref(),
        query.q.as_deref(),
        query.source_kind.as_deref(),
        query.topic_group.as_deref(),
        days,
        limit,
    )?;
    let trend = compute_intel_topic_trend(&entries, days);
    let mut topic_set: HashSet<String> = HashSet::new();
    let mut available_topics: Vec<String> = Vec::new();
    for e in &entries {
        let tg = e.topic_group.trim();
        if !tg.is_empty() && topic_set.insert(tg.to_string()) {
            available_topics.push(tg.to_string());
        }
    }
    available_topics.sort();

    Ok(Json(json!({
        "ok": true,
        "days": days,
        "count": entries.len(),
        "trend": trend,
        "entries": entries,
        "available_topics": available_topics,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct SummarizeRoleIntelReq {
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub role_id: String,
    #[serde(default)]
    pub source_kind: String,
    #[serde(default)]
    pub topic_group: String,
    #[serde(default)]
    pub days: Option<u32>,
    #[serde(default)]
    pub parse_mode: String,
    #[serde(default)]
    pub custom_prompt: String,
    /// 可选：一键将生成的专题周报直接存入指定收集员角色的「待审草稿箱」便于群发
    #[serde(default)]
    pub save_as_draft_role_id: String,
}

/// 基于近 N 日历史情报归档库一键生成跨天 AI 专题周报（无 AI 时优雅降级为结构化模板，可选直存待审草稿箱）。
pub async fn summarize_role_intel_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SummarizeRoleIntelReq>,
) -> AppResult<Json<serde_json::Value>> {
    let allowed = load_allowed_account_ids(&state.storage, &principal)?;
    let visible_role_ids: HashSet<String> = state
        .storage
        .list_account_roles()?
        .into_iter()
        .filter(|r| role_visible_to_principal(r, &principal, &allowed))
        .map(|r| r.id)
        .collect();
    let rid_opt = {
        let s = req.role_id.trim();
        if s.is_empty() { None } else { Some(s) }
    };
    if let Some(rid) = rid_opt {
        if principal.is_account_scoped() && !visible_role_ids.contains(rid) {
            return Err(AppError::forbidden("当前账号无权汇总其他分组收集员的历史情报归档"));
        }
    }
    let save_role = if !req.save_as_draft_role_id.trim().is_empty() {
        let r = load_authorized_role(&state, &principal, &req.save_as_draft_role_id)?;
        if r.role_type != "collector" {
            return Err(AppError::bad_request("仅支持将专题周报存入「每日信息收集员」的待审草稿箱"));
        }
        Some(r)
    } else {
        None
    };

    let days = req.days.unwrap_or(14).clamp(1, 30);
    let scoped_opt = if principal.is_account_scoped() {
        Some(&visible_role_ids)
    } else {
        None
    };
    let entries = state.storage.query_role_intel_archive(
        scoped_opt,
        rid_opt,
        Some(req.q.trim()).filter(|s| !s.is_empty()),
        Some(req.source_kind.trim()).filter(|s| !s.is_empty()),
        Some(req.topic_group.trim()).filter(|s| !s.is_empty()),
        days,
        100,
    )?;
    if entries.is_empty() {
        return Err(AppError::bad_request(format!(
            "近 {days} 日内暂无匹配的历史情报归档记录，请先执行采集或放宽筛选条件"
        )));
    }
    let trend = compute_intel_topic_trend(&entries, days);
    let trend_summary = trend
        .get("summary_text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let parse_mode = match req.parse_mode.trim().to_ascii_lowercase().as_str() {
        "html" => "html",
        "markdown" => "markdown",
        _ => "plain",
    };

    let settings = state.storage.get_settings()?;
    let (report_text, used_ai, ai_note) = if settings.translate_enabled
        && !settings.translate_provider.trim().eq_ignore_ascii_case("deepl")
    {
        match crate::notify::summarize_role_intel_archive_with_ai(
            &settings,
            req.q.trim(),
            days,
            parse_mode,
            req.custom_prompt.trim(),
            trend_summary,
            &entries,
        )
        .await
        {
            Ok(txt) => (txt, true, None),
            Err(e) => (
                format_fallback_intel_report(req.q.trim(), days, parse_mode, &trend, &entries),
                false,
                Some(format!("AI 专题研报调用失败，已自动降级为结构化模板: {e}")),
            ),
        }
    } else {
        (
            format_fallback_intel_report(req.q.trim(), days, parse_mode, &trend, &entries),
            false,
            Some("全局 AI 大模型未启用，已生成结构化专题汇总模板".to_string()),
        )
    };

    let mut saved_draft_id: Option<String> = None;
    if let Some(target_role) = save_role {
        let draft = crate::models::RoleDigestDraft {
            id: uuid::Uuid::new_v4().to_string(),
            role_id: target_role.id.clone(),
            role_name: format!("{} · 专题周报", target_role.name),
            digest_text: report_text.clone(),
            parse_mode: parse_mode.to_string(),
            item_count: entries.len(),
            used_ai,
            warnings: ai_note.iter().cloned().collect(),
            target_groups: target_role.target_groups.clone(),
            sent_fingerprints: Vec::new(),
            status: "pending".to_string(),
            created_at: now_str(),
            published_at: String::new(),
            auto_action_at: String::new(),
        };
        state.storage.upsert_role_digest_draft(&draft)?;
        saved_draft_id = Some(draft.id.clone());
        state.tasks.append_audit_log(
            "-",
            "生成情报专题周报草稿",
            "成功",
            &format!(
                "已基于近 {days} 日 {} 条历史情报生成专题周报并存入「{}」待审草稿箱",
                entries.len(),
                target_role.name
            ),
            &principal.username,
        );
    }

    Ok(Json(json!({
        "ok": true,
        "days": days,
        "source_count": entries.len(),
        "used_ai": used_ai,
        "ai_note": ai_note,
        "trend": trend,
        "report_text": report_text,
        "saved_draft_id": saved_draft_id,
    })))
}
