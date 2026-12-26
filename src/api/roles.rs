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
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{AccountRoleProfile, BroadcastTarget};
use crate::storage::{Storage, now_str};
use crate::tasks::workers::{dedup_account_ids_ordered, extract_clean_username};
use crate::tasks::workers::role_tasks::{
    collect_role_sources, collected_item_fingerprint, compose_role_digest_text,
    is_role_task_running, parse_role_schedule_slots, preview_role_engage_reply,
    start_account_role_task, start_publish_digest_draft_task,
};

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

#[derive(Debug, Default, Deserialize)]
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
    pub collector_keywords: Vec<String>,
    #[serde(default)]
    pub collector_exclude_keywords: Vec<String>,
    #[serde(default)]
    pub collector_lookback_hours: Option<u32>,
    #[serde(default)]
    pub collector_max_items: Option<usize>,
    #[serde(default)]
    pub collector_use_ai: Option<bool>,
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
    pub collector_cover_image_url: String,
    #[serde(default)]
    pub collector_followup_role_id: String,
    #[serde(default)]
    pub collector_followup_delay_secs: Option<u64>,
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

    let account_labels: HashMap<String, String> = state
        .storage
        .list_accounts()
        .unwrap_or_default()
        .into_iter()
        .map(|a| (a.id.clone(), a.display_label()))
        .collect();

    let mut inviter_cnt = 0usize;
    let mut engager_cnt = 0usize;
    let mut collector_cnt = 0usize;
    let mut scheduled_cnt = 0usize;
    let mut running_ids: Vec<String> = Vec::new();
    let mut account_roles_map: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    let mut invite_ledger_counts: HashMap<String, usize> = HashMap::new();
    let mut digest_seen_counts: HashMap<String, usize> = HashMap::new();

    for r in &roles {
        match r.role_type.as_str() {
            "inviter" => {
                inviter_cnt += 1;
                let cnt = state.storage.count_role_invite_ledger(&r.id);
                if cnt > 0 {
                    invite_ledger_counts.insert(r.id.clone(), cnt);
                }
            }
            "engager" => engager_cnt += 1,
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

    Ok(Json(json!({
        "roles": roles,
        "running_role_ids": running_ids,
        "account_roles_map": account_roles_map,
        "invite_ledger_counts": invite_ledger_counts,
        "digest_seen_counts": digest_seen_counts,
        "conflicts": conflicts,
        "source_health_map": source_health_map,
        "drafts": drafts,
        "pending_drafts_count": pending_drafts_count,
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

    let slots = parse_role_schedule_slots(&req.schedule_time)?;
    if req.schedule_enabled && slots.is_empty() {
        return Err(AppError::bad_request(
            "开启每日自动定时执行时，请填写至少一个触发时间（如 09:00 或 09:00,15:00,21:00）",
        ));
    }
    let schedule_time = slots.join(",");
    let active_start = clean_hhmm_opt(&req.active_start, "活跃开始时间")?;
    let active_end = clean_hhmm_opt(&req.active_end, "活跃结束时间")?;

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
            if let Some(u) = extract_clean_username(raw) {
                if seen.insert(u.to_ascii_lowercase()) {
                    out.push(format!("@{u}"));
                    if out.len() >= 1000 {
                        break;
                    }
                }
            }
        }
        out
    };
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
    let engage_interval_max = req
        .engage_interval_max
        .unwrap_or(45)
        .clamp(engage_interval_min, 600);
    let engage_context_messages = req.engage_context_messages.unwrap_or(10).clamp(3, 25);

    // Collector
    let collector_rss_urls = sanitize_url_list(&req.collector_rss_urls, 20, "RSS 订阅源")?;
    let collector_web_urls = sanitize_url_list(&req.collector_web_urls, 15, "网页链接")?;
    let collector_tg_channels = sanitize_string_list(&req.collector_tg_channels, 15, 160);
    let collector_keywords = sanitize_string_list(&req.collector_keywords, 50, 48);
    let collector_lookback_hours = req.collector_lookback_hours.unwrap_or(24).clamp(1, 168);
    let collector_max_items = req.collector_max_items.unwrap_or(10).clamp(1, 30);
    let collector_use_ai = req.collector_use_ai.unwrap_or(true);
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
            if invite_targets.is_empty() && invite_lead_tag.is_empty() {
                return Err(AppError::bad_request(
                    "拉群专员请至少填写待拉 @用户名名单，或指定一个 CRM 线索标签",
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
            {
                return Err(AppError::bad_request(
                    "每日信息收集员至少需要配置 1 个信息来源（RSS 订阅源 / 网页链接 / Telegram 源频道）",
                ));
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
    let invite_multi_group_mode = match req.invite_multi_group_mode.trim().to_ascii_lowercase().as_str() {
        "first" => "first".to_string(),
        _ => "round_robin".to_string(),
    };
    let engage_persona_pool = sanitize_string_list(&req.engage_persona_pool, 30, 400);
    let engage_duo_mode = req.engage_duo_mode.unwrap_or(false);
    let engage_skip_if_self_last_n = req.engage_skip_if_self_last_n.unwrap_or(2).min(10);
    let engage_skip_if_recent_busy_mins = req.engage_skip_if_recent_busy_mins.unwrap_or(0).min(1440);
    let engage_min_silent_mins = req.engage_min_silent_mins.unwrap_or(0).min(10080);
    let collector_exclude_keywords = sanitize_string_list(&req.collector_exclude_keywords, 60, 64);
    let collector_review_mode = req.collector_review_mode.unwrap_or(false);
    let collector_notify_webhook = req.collector_notify_webhook.unwrap_or(false);
    let collector_notify_bot_id: String = req
        .collector_notify_bot_id
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if !collector_notify_bot_id.is_empty() && storage.get_managed_bot(&collector_notify_bot_id)?.is_none() {
        return Err(AppError::bad_request("指定的联动 Telegram Bot 不存在"));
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
        collector_keywords,
        collector_exclude_keywords,
        collector_lookback_hours,
        collector_max_items,
        collector_use_ai,
        collector_digest_prompt,
        collector_header_title,
        collector_parse_mode,
        collector_silent: req.collector_silent,
        collector_no_webpage: req.collector_no_webpage.unwrap_or(true),
        collector_pin_after_send: req.collector_pin_after_send,
        collector_review_mode,
        collector_notify_webhook,
        collector_notify_bot_id,
        collector_cover_image_url,
        collector_followup_role_id,
        collector_followup_delay_secs,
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
    Ok(Json(json!({ "ok": true, "role": profile })))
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
    Ok(Json(json!({ "ok": true, "role": updated })))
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
    let (items, mut warnings) = collect_role_sources(
        &role,
        &settings,
        &state.storage,
        &state.history_pool,
        &state.shutdown_cancel,
    )
    .await;
    let seen_set = state
        .storage
        .get_role_digest_seen_set(&role.id)
        .unwrap_or_default();
    let seen_history_count = seen_set.len();
    let mut new_items = Vec::new();
    let mut already_sent_count = 0usize;
    let mut already_sent_indices: Vec<usize> = Vec::new();
    for (idx, it) in items.iter().enumerate() {
        if seen_set.contains(&collected_item_fingerprint(it)) {
            already_sent_count += 1;
            already_sent_indices.push(idx);
        } else {
            new_items.push(it.clone());
        }
    }
    let compose_source = if !new_items.is_empty() {
        new_items.as_slice()
    } else {
        if already_sent_count > 0 {
            warnings.push(format!(
                "当前抓取到的 {already_sent_count} 条资讯均已在近 7 日发群过；正式执行时会自动跳过防刷屏，下方仍展示排版预览（如需强制重发可先清空去重历史）"
            ));
        }
        items.as_slice()
    };
    let (digest_text, used_ai, ai_note) = if compose_source.is_empty() {
        (String::new(), false, None)
    } else {
        compose_role_digest_text(&role, &settings, compose_source).await
    };
    Ok(Json(json!({
        "ok": true,
        "item_count": items.len(),
        "new_item_count": new_items.len(),
        "already_sent_count": already_sent_count,
        "already_sent_indices": already_sent_indices,
        "seen_history_count": seen_history_count,
        "items": items,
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
    Ok(Json(json!({
        "ok": true,
        "reply_text": reply_text,
        "used_ai": used_ai,
        "ai_note": ai_note,
        "fallback_sample": fallback_sample,
        "sample_emoji": sample_emoji,
    })))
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

/// 批量导入账号角色方案 JSON（默认关闭定时以防导入瞬间误触发，严格校验 SSRF 与 RBAC 权限）。
pub async fn import_account_roles_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ImportAccountRolesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.roles.is_empty() {
        return Err(AppError::bad_request("导入列表为空"));
    }
    if req.roles.len() > 100 {
        return Err(AppError::bad_request("单次最多导入 100 套角色方案"));
    }
    let allowed = load_allowed_account_ids(&state.storage, &principal)?;
    let visible_acc_ids: HashSet<String> = state
        .storage
        .list_accounts()?
        .into_iter()
        .filter(|a| !principal.is_account_scoped() || allowed.contains(&a.id))
        .map(|a| a.id)
        .collect();
    let fallback_ids: Vec<String> = dedup_account_ids_ordered(&req.fallback_account_ids)
        .into_iter()
        .filter(|id| visible_acc_ids.contains(id))
        .collect();

    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut errors: Vec<String> = Vec::new();

    for (idx, mut item) in req.roles.into_iter().enumerate() {
        // 导入作为新副本，且默认关闭定时防止跨环境导入立即触发
        item.id = None;
        item.schedule_enabled = false;
        let kept_accs: Vec<String> = item
            .account_ids
            .into_iter()
            .filter(|id| visible_acc_ids.contains(id.trim()))
            .collect();
        item.account_ids = if kept_accs.is_empty() {
            fallback_ids.clone()
        } else {
            kept_accs
        };
        if !item.collector_notify_bot_id.trim().is_empty()
            && state
                .storage
                .get_managed_bot(item.collector_notify_bot_id.trim())
                .ok()
                .flatten()
                .is_none()
        {
            item.collector_notify_bot_id.clear();
        }
        let label = if item.name.trim().is_empty() {
            format!("第 {} 项", idx + 1)
        } else {
            item.name.trim().to_string()
        };
        match validate_and_build_role_profile(item, None, &principal, &state.storage) {
            Ok(profile) => match state.storage.upsert_account_role(&profile) {
                Ok(()) => imported += 1,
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
