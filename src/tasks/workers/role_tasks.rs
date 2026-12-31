//! 账号角色矩阵（Account Roles & Automated Playbooks）任务执行器与信息采集引擎：
//! - 角色类型 1（`inviter` / 拉群专员）：整合固定名单与 CRM 线索池动态标签，复用 [`super::InviteGroupTaskConfig`] 启动防风控拉群任务；
//! - 角色类型 2（`engager` / 气氛活跃员）：在目标群内多号错峰活跃，结合近期群聊上下文调用 AI 拟人接话（或 Spintax 话术库兜底），支持引用回复与随机 Emoji 表态；
//! - 角色类型 3（`collector` / 每日信息收集员）：支持 RSS/Atom 订阅源 + 网页正文 + Telegram 源频道/源群全来源采集，去重过滤后由 AI 自动提炼成每日资讯简报（无 AI 时优雅降级为结构化模板）并发布到目标群组/频道。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{Datelike, Local, NaiveDateTime, NaiveTime, Timelike};
use grammers_client::peer::Peer;
use grammers_mtsender::InvocationError;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use rand::Rng;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{
    AppError, AppResult, is_account_frozen_error, is_auth_invalid_error, is_peer_flood_error,
    safe_invocation_error,
};
use crate::models::{
    AccountRecord, AccountRoleProfile, AppSettings, BroadcastTarget, CollectedInfoItem,
    DailyQuotaKind, RoleDigestDraft, TaskKind, TaskRecord, effective_account_daily_limit,
};
use crate::scheduler::is_within_active_window;
use crate::storage::{Storage, now_str};
use crate::tasks::TaskManager;
use crate::tasks::workers::growth_ops_tasks::{
    InviteGroupTaskConfig, dedup_account_ids_ordered, extract_clean_username,
};
use crate::tasks::workers::phone_resolve_tasks::{
    normalize_e164_phone_with_default_cc, parse_invite_target_entry, serialize_invite_target_entry,
};
use crate::tasks::workers::warmup_tasks::clean_channel_username;
use crate::telegram::broadcast_ops::{
    apply_message_options, build_formatted_message, send_photo_with_cache,
};
use crate::telegram::group_ops::{load_dialog_map, peer_ref_from_parts};
use crate::telegram::history_ops::{HistoryClientPool, pin_dialog_message};
use crate::telegram::limiter::{pick_interval, sleep_with_countdown};
use crate::telegram::parser::{
    TemplateContext, render_message_template_for_mode, truncate_telegram_text,
};

/// 角色任务统一配置（存放于 `TaskRecord.config`，包含 `account_ids` 以便自动接入多租户任务/SSE 隔离校验）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleTaskConfig {
    pub role_id: String,
    #[serde(default)]
    pub account_ids: Vec<String>,
    /// `"manual"` | `"schedule"` | `"draft_publish"`
    #[serde(default = "default_role_trigger")]
    pub trigger: String,
    /// 可选：当由「先审后发草稿箱」点击批准发布时携带草稿 ID，跳过重新采集直接推送审定正文
    #[serde(default)]
    pub draft_id: Option<String>,
    /// 可选：当由每日信息收集员接力触发暖群时，注入刚发出的日报核心要点供 AI 顺势发起讨论
    #[serde(default)]
    pub seed_context: Option<String>,
    /// 可选：分时段差异化推送模式覆盖（`"incremental"` | `"current"` | `"daily"`）
    #[serde(default)]
    pub report_mode_override: Option<String>,
    /// 可选：分时段差异化 AI 研判风格覆盖（`"digest"` | `"sentiment"` | `"trend"` | `"translate_zh"`）
    #[serde(default)]
    pub ai_analysis_mode_override: Option<String>,
}

fn default_role_trigger() -> String {
    "manual".to_string()
}

// ============================================================================
// 1. 每日定时槽位解析与触发判定（支持 TrendRadar timeline.yaml 风格分时段差异化策略）
// ============================================================================

/// 单个定时槽位规格（支持纯时间 `"09:00"` 或带差异化覆盖 `"08:30@daily"` / `"21:00@daily:sentiment"`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleScheduleSlotSpec {
    pub hm: String,
    #[serde(default)]
    pub report_mode_override: Option<String>,
    #[serde(default)]
    pub ai_analysis_mode_override: Option<String>,
}

impl RoleScheduleSlotSpec {
    pub fn canonical_token(&self) -> String {
        match (
            self.report_mode_override.as_deref(),
            self.ai_analysis_mode_override.as_deref(),
        ) {
            (None, None) => self.hm.clone(),
            (Some(rm), None) => format!("{}@{rm}", self.hm),
            (Some(rm), Some(am)) => format!("{}@{rm}:{am}", self.hm),
            (None, Some(am)) => format!("{}@:{am}", self.hm),
        }
    }
}

/// 解析逗号/空格分隔的每日执行时间槽与分时段覆盖策略（如 `"08:30@daily,12:00@incremental,21:00@daily:sentiment"`，去重排序，上限 12 个）。
pub fn parse_role_schedule_slot_specs(raw: &str) -> AppResult<Vec<RoleScheduleSlotSpec>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut parsed: Vec<(u32, RoleScheduleSlotSpec)> = Vec::new();
    let mut seen = HashSet::new();
    for part in trimmed.split([',', '，', ';', '；', ' ']) {
        let tok = part.trim();
        if tok.is_empty() {
            continue;
        }
        let (hm_part, override_part) = match tok.split_once('@') {
            Some((left, right)) => (left.trim(), Some(right.trim())),
            None => (tok, None),
        };
        let Ok(t) = NaiveTime::parse_from_str(hm_part, "%H:%M") else {
            return Err(AppError::bad_request(format!(
                "每日定时时间「{tok}」格式无效，请使用 24 小时制 HH:MM（可附带 @模式:AI风格，如 08:30@daily 或 21:00@daily:sentiment）"
            )));
        };
        let mut report_mode_override: Option<String> = None;
        let mut ai_analysis_mode_override: Option<String> = None;
        if let Some(ov) = override_part {
            if ov.is_empty() {
                return Err(AppError::bad_request(format!(
                    "时段「{tok}」@ 后缺少策略覆盖参数（示例：08:30@daily 或 21:00@daily:sentiment）"
                )));
            }
            let (rm_raw, am_raw) = match ov.split_once(':') {
                Some((r, a)) => (r.trim().to_ascii_lowercase(), Some(a.trim().to_ascii_lowercase())),
                None => (ov.to_ascii_lowercase(), None),
            };
            if !rm_raw.is_empty() {
                match rm_raw.as_str() {
                    "incremental" | "current" | "daily" => {
                        report_mode_override = Some(rm_raw);
                    }
                    other => {
                        return Err(AppError::bad_request(format!(
                            "时段「{tok}」推送模式覆盖「{other}」无效，仅支持 incremental / current / daily"
                        )));
                    }
                }
            }
            if let Some(am) = am_raw {
                if !am.is_empty() {
                    match am.as_str() {
                        "digest" | "sentiment" | "trend" | "translate_zh" => {
                            ai_analysis_mode_override = Some(am);
                        }
                        other => {
                            return Err(AppError::bad_request(format!(
                                "时段「{tok}」AI 研判风格覆盖「{other}」无效，仅支持 digest / sentiment / trend / translate_zh"
                            )));
                        }
                    }
                }
            }
            if report_mode_override.is_none() && ai_analysis_mode_override.is_none() {
                return Err(AppError::bad_request(format!(
                    "时段「{tok}」@ 后未提供有效的模式或 AI 风格"
                )));
            }
        }
        let norm = t.format("%H:%M").to_string();
        if seen.insert(norm.clone()) {
            parsed.push((
                t.num_seconds_from_midnight(),
                RoleScheduleSlotSpec {
                    hm: norm,
                    report_mode_override,
                    ai_analysis_mode_override,
                },
            ));
            if parsed.len() > 12 {
                return Err(AppError::bad_request("单个角色每日最多配置 12 个定时执行时段"));
            }
        }
    }
    parsed.sort_by_key(|(secs, _)| *secs);
    Ok(parsed.into_iter().map(|(_, s)| s).collect())
}

/// 解析逗号/空格分隔的每日执行时间槽（返回去重排序后的标准化 `"HH:MM"` 列表，兼容带 `@模式` 后缀的时间表达式）。
pub fn parse_role_schedule_slots(raw: &str) -> AppResult<Vec<String>> {
    Ok(parse_role_schedule_slot_specs(raw)?
        .into_iter()
        .map(|s| s.hm)
        .collect())
}

fn fnv1a_64(input: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in input.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 为某个角色在指定日期与时间槽计算确定性随机抖动秒数（范围 `[-jitter_mins*60, +jitter_mins*60]`，同日同槽位恒定以保证 20 秒调度轮询幂等不重跑）。
pub fn compute_role_slot_jitter_secs(
    role_id: &str,
    today: &str,
    slot_hm: &str,
    jitter_mins: u32,
) -> i64 {
    let jm = jitter_mins.min(60) as i64;
    if jm <= 0 {
        return 0;
    }
    let seed = format!("{role_id}|{today}|{slot_hm}");
    let span = (jm * 2 + 1) as u64;
    let offset_mins = (fnv1a_64(&seed) % span) as i64 - jm;
    offset_mins * 60
}

/// 计算指定日期与时间槽叠加确定性随机抖动后的实际触发秒数（`0..=86340`）：
/// 若基础时间槽本身落在角色活跃窗口内，但负向/正向抖动恰好越过了窗口边界，自动钳回对应边界，
/// 彻底避免合法排班（如 `09:00 ± 30m` 配合 `09:00–22:00` 活跃窗）在随机抖动为负值时静默漏跑整天；
/// 若基础时间槽本身就配置在活跃窗口外，则保留原值供时间轴/体检识别为 `blocked`。
pub fn compute_effective_role_slot_secs(
    role: &AccountRoleProfile,
    date_str: &str,
    slot_hm: &str,
    slot_t: NaiveTime,
) -> u32 {
    let base_secs = slot_t.num_seconds_from_midnight() as i64;
    let jitter = compute_role_slot_jitter_secs(&role.id, date_str, slot_hm, role.schedule_jitter_mins);
    let raw_eff = (base_secs + jitter).clamp(0, 86_340) as u32;
    let Some(raw_t) = NaiveTime::from_num_seconds_from_midnight_opt(raw_eff, 0) else {
        return raw_eff;
    };
    let base_in = is_within_active_window(Some(&role.active_start), Some(&role.active_end), slot_t);
    let raw_in = is_within_active_window(Some(&role.active_start), Some(&role.active_end), raw_t);
    if base_in && !raw_in {
        if jitter < 0 {
            if let Ok(st) = NaiveTime::parse_from_str(role.active_start.trim(), "%H:%M") {
                return st.num_seconds_from_midnight();
            }
        } else if jitter > 0 {
            if let Ok(ed) = NaiveTime::parse_from_str(role.active_end.trim(), "%H:%M") {
                return ed.num_seconds_from_midnight();
            }
        }
    }
    raw_eff
}

/// 判断给定角色在 `now_dt` 时刻是否有尚未执行过的到期时间槽及其可选差异化覆盖策略（15 分钟宽容触发窗口）。
pub fn find_due_role_schedule_slot_spec(
    role: &AccountRoleProfile,
    now_dt: NaiveDateTime,
) -> Option<(String, RoleScheduleSlotSpec)> {
    if !role.enabled || !role.schedule_enabled {
        return None;
    }
    if !role.schedule_weekdays.is_empty() {
        let dow = now_dt.weekday().number_from_monday() as u8;
        if !role.schedule_weekdays.contains(&dow) {
            return None;
        }
    }
    if !is_within_active_window(
        Some(&role.active_start),
        Some(&role.active_end),
        now_dt.time(),
    ) {
        return None;
    }
    let specs = parse_role_schedule_slot_specs(&role.schedule_time).ok()?;
    if specs.is_empty() {
        return None;
    }
    let today = now_dt.format("%Y-%m-%d").to_string();
    let now_secs = now_dt.time().num_seconds_from_midnight() as i64;
    let mut best: Option<(i64, String, RoleScheduleSlotSpec)> = None;
    for spec in specs {
        let Ok(slot_t) = NaiveTime::parse_from_str(&spec.hm, "%H:%M") else {
            continue;
        };
        let eff_secs = compute_effective_role_slot_secs(role, &today, &spec.hm, slot_t) as i64;
        let diff = now_secs - eff_secs;
        if (0..900).contains(&diff) {
            let slot_key = format!("{today} {}", spec.hm);
            if role.last_run_slot != slot_key {
                match &best {
                    Some((prev_s, _, _)) if *prev_s >= eff_secs => {}
                    _ => best = Some((eff_secs, slot_key, spec)),
                }
            }
        }
    }
    best.map(|(_, key, spec)| (key, spec))
}

/// 判断给定角色在 `now_dt` 时刻是否有尚未执行过的到期时间槽（15 分钟宽容触发窗口，遵循星期排班、活跃窗口与可选随机抖动偏移）。
#[cfg(test)]
pub fn find_due_role_schedule_slot(
    role: &AccountRoleProfile,
    now_dt: NaiveDateTime,
) -> Option<String> {
    find_due_role_schedule_slot_spec(role, now_dt).map(|(key, _)| key)
}

/// 排班时间轴中的单个定时槽位（含确定性抖动后的实际触发时刻、分时段覆盖策略与状态）。
#[derive(Debug, Clone, Serialize)]
pub struct RoleTimelineSlot {
    pub role_id: String,
    pub role_name: String,
    pub role_type: String,
    pub date: String,
    pub slot_hm: String,
    pub eff_hm: String,
    /// 实际触发时刻相对当前时间的分钟偏移（负数表示已过去）
    pub offset_mins: i64,
    /// `done`（已执行）| `due`（触发窗口内）| `pending`（待执行）| `missed`（已过未跑）| `blocked`（落在活跃时段外永不触发）
    pub state: String,
    pub account_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_mode_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_analysis_mode_override: Option<String>,
}

/// 共享账号的两个角色在相近时刻排班的撞车预警。
#[derive(Debug, Clone, Serialize)]
pub struct RoleTimelineCollision {
    pub date: String,
    pub role_a_id: String,
    pub role_a_name: String,
    pub eff_hm_a: String,
    pub role_b_id: String,
    pub role_b_name: String,
    pub eff_hm_b: String,
    pub gap_mins: i64,
    pub shared_account_ids: Vec<String>,
}

/// 纯函数：生成从今日 00:00 起至未来 24 小时内全部启用定时角色的排班时间轴，
/// 并识别「落在活跃时段外永不触发」的死槽位与「共享账号在 `collision_gap_mins` 分钟内被多个角色同时调度」的撞车风险。
pub fn build_role_schedule_timeline(
    roles: &[AccountRoleProfile],
    now_dt: NaiveDateTime,
    collision_gap_mins: i64,
) -> (Vec<RoleTimelineSlot>, Vec<RoleTimelineCollision>) {
    let horizon_end = now_dt + chrono::Duration::hours(24);
    let mut slots: Vec<(NaiveDateTime, RoleTimelineSlot)> = Vec::new();
    for role in roles.iter().filter(|r| r.enabled && r.schedule_enabled) {
        let Ok(specs) = parse_role_schedule_slot_specs(&role.schedule_time) else {
            continue;
        };
        if specs.is_empty() {
            continue;
        }
        let acc_ids: Vec<String> = dedup_account_ids_ordered(&role.account_ids);
        for day_offset in 0..=1i64 {
            let date = now_dt.date() + chrono::Duration::days(day_offset);
            if !role.schedule_weekdays.is_empty() {
                let dow = date.weekday().number_from_monday() as u8;
                if !role.schedule_weekdays.contains(&dow) {
                    continue;
                }
            }
            let date_str = date.format("%Y-%m-%d").to_string();
            for spec in &specs {
                let hm = &spec.hm;
                let Ok(slot_t) = NaiveTime::parse_from_str(hm, "%H:%M") else {
                    continue;
                };
                let eff_secs = compute_effective_role_slot_secs(role, &date_str, hm, slot_t);
                let Some(eff_t) = NaiveTime::from_num_seconds_from_midnight_opt(eff_secs, 0) else {
                    continue;
                };
                let eff_dt = date.and_time(eff_t);
                if day_offset > 0 && eff_dt > horizon_end {
                    continue;
                }
                let window_ok = is_within_active_window(
                    Some(&role.active_start),
                    Some(&role.active_end),
                    eff_t,
                ) || is_within_active_window(
                    Some(&role.active_start),
                    Some(&role.active_end),
                    (eff_dt + chrono::Duration::minutes(14)).time(),
                );
                let slot_key = format!("{date_str} {hm}");
                let state = if !window_ok {
                    "blocked"
                } else if role.last_run_slot == slot_key {
                    "done"
                } else if eff_dt + chrono::Duration::minutes(15) <= now_dt {
                    "missed"
                } else if eff_dt <= now_dt {
                    "due"
                } else {
                    "pending"
                };
                slots.push((
                    eff_dt,
                    RoleTimelineSlot {
                        role_id: role.id.clone(),
                        role_name: role.name.clone(),
                        role_type: role.role_type.clone(),
                        date: date_str.clone(),
                        slot_hm: hm.clone(),
                        eff_hm: eff_t.format("%H:%M").to_string(),
                        offset_mins: (eff_dt - now_dt).num_minutes(),
                        state: state.to_string(),
                        account_ids: acc_ids.clone(),
                        report_mode_override: spec.report_mode_override.clone(),
                        ai_analysis_mode_override: spec.ai_analysis_mode_override.clone(),
                    },
                ));
            }
        }
    }
    slots.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.role_name.cmp(&b.1.role_name)));

    let gap = collision_gap_mins.max(1);
    let mut collisions: Vec<RoleTimelineCollision> = Vec::new();
    let live: Vec<&(NaiveDateTime, RoleTimelineSlot)> = slots
        .iter()
        .filter(|(_, s)| matches!(s.state.as_str(), "pending" | "due"))
        .collect();
    for i in 0..live.len() {
        for j in (i + 1)..live.len() {
            let (dt_a, a) = live[i];
            let (dt_b, b) = live[j];
            let diff = (*dt_b - *dt_a).num_minutes();
            if diff >= gap {
                break;
            }
            if a.role_id == b.role_id {
                continue;
            }
            let shared: Vec<String> = a
                .account_ids
                .iter()
                .filter(|id| b.account_ids.contains(id))
                .cloned()
                .collect();
            if shared.is_empty() {
                continue;
            }
            if collisions.len() >= 50 {
                break;
            }
            collisions.push(RoleTimelineCollision {
                date: a.date.clone(),
                role_a_id: a.role_id.clone(),
                role_a_name: a.role_name.clone(),
                eff_hm_a: a.eff_hm.clone(),
                role_b_id: b.role_id.clone(),
                role_b_name: b.role_name.clone(),
                eff_hm_b: b.eff_hm.clone(),
                gap_mins: diff.abs(),
                shared_account_ids: shared,
            });
        }
    }
    (slots.into_iter().map(|(_, s)| s).collect(), collisions)
}

/// 非角色类的定时计划（定时群发 / 养号 / 巡检等）在未来 24 小时内的下一次触发点，用于跨模块账号撞车检测。
#[derive(Debug, Clone, Serialize)]
pub struct ExternalScheduleSlot {
    pub id: String,
    pub name: String,
    pub job_type: String,
    pub next_run_at: String,
    pub offset_mins: i64,
    pub account_ids: Vec<String>,
}

/// 从定时计划载荷中提取其会占用的执行账号（`targets[].account_id` / `account_ids` / `sender_account_ids`）。
pub fn extract_schedule_payload_account_ids(payload: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(arr) = payload.get("targets").and_then(|v| v.as_array()) {
        for t in arr {
            if let Some(aid) = t.get("account_id").and_then(|v| v.as_str()) {
                out.push(aid.to_string());
            }
        }
    }
    for key in ["account_ids", "sender_account_ids"] {
        if let Some(arr) = payload.get(key).and_then(|v| v.as_array()) {
            out.extend(arr.iter().filter_map(|v| v.as_str()).map(String::from));
        }
    }
    dedup_account_ids_ordered(&out)
}

/// 结合完整账号池展开定时计划实际会占用的执行账号（兼容动态 `account_tags`、空筛选全库回退及群发 `targets[].account_id`）。
pub fn extract_schedule_payload_account_ids_with_accounts(
    job_type: &str,
    payload: &serde_json::Value,
    all_accounts: &[AccountRecord],
) -> Vec<String> {
    match job_type {
        "login_check" | "restriction_check" | "sync_groups" | "warmup" | "join_groups"
        | "lead_followup" => {
            let id_key = if job_type == "lead_followup" {
                "sender_account_ids"
            } else {
                "account_ids"
            };
            let explicit_ids: Vec<String> = payload
                .get(id_key)
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let account_tags: Vec<String> = payload
                .get("account_tags")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            crate::scheduler::resolve_scheduled_account_ids(
                job_type,
                all_accounts,
                &explicit_ids,
                &account_tags,
            )
        }
        _ => extract_schedule_payload_account_ids(payload),
    }
}

/// 纯函数：检测角色排班（待执行 / 触发中）与其它定时计划在 `gap_mins` 分钟内共用同一执行账号的跨模块撞车。
pub fn detect_external_schedule_collisions(
    role_slots: &[RoleTimelineSlot],
    externals: &[ExternalScheduleSlot],
    gap_mins: i64,
) -> Vec<RoleTimelineCollision> {
    let gap = gap_mins.max(1);
    let mut out = Vec::new();
    for s in role_slots
        .iter()
        .filter(|s| matches!(s.state.as_str(), "pending" | "due"))
    {
        for ext in externals {
            let diff = (ext.offset_mins - s.offset_mins).abs();
            if diff >= gap {
                continue;
            }
            let shared: Vec<String> = s
                .account_ids
                .iter()
                .filter(|id| ext.account_ids.contains(id))
                .cloned()
                .collect();
            if shared.is_empty() {
                continue;
            }
            out.push(RoleTimelineCollision {
                date: s.date.clone(),
                role_a_id: s.role_id.clone(),
                role_a_name: s.role_name.clone(),
                eff_hm_a: s.eff_hm.clone(),
                role_b_id: format!("job:{}", ext.id),
                role_b_name: format!("定时计划「{}」", ext.name),
                eff_hm_b: ext.next_run_at.get(11..16).unwrap_or_default().to_string(),
                gap_mins: diff,
                shared_account_ids: shared,
            });
            if out.len() >= 50 {
                return out;
            }
        }
    }
    out
}

// ============================================================================
// 2. 纯 Rust RSS / Atom / 网页正文解析与每日资讯简报合成引擎
// ============================================================================

/// 解码常见 HTML / XML 字符实体与数值字符引用（零额外依赖）。
pub fn decode_xml_html_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos + 1..];
        if let Some(semi) = rest.find(';').filter(|&i| i > 0 && i <= 12) {
            let ent = &rest[..semi];
            let decoded: Option<char> = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "hellip" => Some('…'),
                s if s.starts_with("#x") || s.starts_with("#X") => {
                    u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32)
                }
                s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
    }
    out.push_str(rest);
    out
}

/// 剥离 CDATA、HTML 标签并折叠多余空白，返回干净的单段摘要文本。
pub fn strip_html_and_cdata(raw: &str) -> String {
    static RE_TAG: OnceLock<Regex> = OnceLock::new();
    let mut s = raw.trim().to_string();
    if let Some(inner) = s.strip_prefix("<![CDATA[").and_then(|x| x.strip_suffix("]]>")) {
        s = inner.to_string();
    } else if s.contains("<![CDATA[") {
        s = s.replace("<![CDATA[", "").replace("]]>", "");
    }
    let decoded_once = decode_xml_html_entities(&s);
    let re_tag = RE_TAG.get_or_init(|| Regex::new(r"(?s)<[^>]*>").expect("valid html tag regex"));
    let stripped = re_tag.replace_all(&decoded_once, " ");
    let decoded = decode_xml_html_entities(&stripped);
    decoded
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 从 XML 片段中提取指定标签的第一个非自闭合内部正文（不区分大小写，支持带属性标签并跳过 `<tag .../>` 自闭合占位节点）。
fn extract_xml_tag_value(block: &str, tag: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let open_pat = format!("<{}", tag.to_ascii_lowercase());
    let close_pat = format!("</{}>", tag.to_ascii_lowercase());
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&open_pat) {
        let start = search_from + rel;
        let after_name = start + open_pat.len();
        let next_byte = lower.as_bytes().get(after_name).copied();
        if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            search_from = after_name;
            continue;
        }
        let gt_rel = lower[after_name..].find('>')?;
        let tag_end = after_name + gt_rel;
        if block.as_bytes().get(tag_end.saturating_sub(1)) == Some(&b'/') {
            // 跳过自闭合标签（如 <link rel="self" href="..."/>），继续扫描后续同名非空标签
            search_from = tag_end + 1;
            continue;
        }
        let close_rel = lower[tag_end + 1..].find(&close_pat)?;
        let content_start = tag_end + 1;
        let content_end = content_start + close_rel;
        return Some(block[content_start..content_end].to_string());
    }
    None
}

/// 从 Atom `<link href="...">` 中按 RFC 4287 优先级提取正文链接：
/// 优先 `rel="alternate"` 或无 `rel` 属性的正文链接，其次回退其他非 `self`/`hub`/`replies`/`edit`/`enclosure`/`icon` 链接。
fn extract_atom_link_href(block: &str) -> Option<String> {
    static RE_ATOM_LINK: OnceLock<Regex> = OnceLock::new();
    static RE_ATOM_REL: OnceLock<Regex> = OnceLock::new();
    let re = RE_ATOM_LINK.get_or_init(|| {
        Regex::new(r#"(?i)<link\b[^>]*\bhref\s*=\s*["']([^"']+)["'][^>]*>"#)
            .expect("valid atom link regex")
    });
    let re_rel = RE_ATOM_REL.get_or_init(|| {
        Regex::new(r#"(?i)\brel\s*=\s*["']([^"']+)["']"#).expect("valid atom rel regex")
    });
    let mut fallback: Option<String> = None;
    for cap in re.captures_iter(block) {
        let full = cap.get(0).map(|m| m.as_str()).unwrap_or("");
        let rel_val = re_rel
            .captures(full)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim().to_ascii_lowercase());
        let Some(m) = cap.get(1) else {
            continue;
        };
        let href = decode_xml_html_entities(m.as_str().trim());
        if !(href.starts_with("http://") || href.starts_with("https://")) {
            continue;
        }
        match rel_val.as_deref() {
            None | Some("alternate") => return Some(href),
            Some("self" | "hub" | "replies" | "edit" | "enclosure" | "icon" | "stylesheet") => {
                continue;
            }
            _ => {
                if fallback.is_none() {
                    fallback = Some(href);
                }
            }
        }
    }
    fallback
}

/// 解析 RSS / Atom 常见发布时间格式（RFC 2822 / 含 `UTC` 别名 / RFC 3339 / 无冒号时区 ISO / 常见斜杠与横杠日期）为 Unix 秒级时间戳。
pub fn parse_feed_timestamp(raw: &str) -> Option<i64> {
    let clean = strip_html_and_cdata(raw);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(trimmed) {
        return Some(dt.timestamp());
    }
    // 兼容常见非严格 RFC 2822 的尾部 UTC / Z 写法（如 `Mon, 15 Jun 2026 10:30:00 UTC`）
    if let Some(prefix) = trimmed
        .strip_suffix(" UTC")
        .or_else(|| trimmed.strip_suffix(" utc"))
        .or_else(|| trimmed.strip_suffix(" Z"))
    {
        let normalized = format!("{prefix} +0000");
        if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(&normalized) {
            return Some(dt.timestamp());
        }
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp());
    }
    for tz_fmt in [
        "%Y-%m-%dT%H:%M:%S%z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S %z",
        "%Y-%m-%d %H:%M:%S%z",
        "%d %b %Y %H:%M:%S %z",
    ] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(trimmed, tz_fmt) {
            return Some(dt.timestamp());
        }
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(ndt.and_utc().timestamp());
        }
    }
    for dfmt in ["%Y-%m-%d", "%Y/%m/%d"] {
        if let Ok(d) = chrono::NaiveDate::parse_from_str(trimmed, dfmt) {
            if let Some(ndt) = d.and_hms_opt(0, 0, 0) {
                return Some(ndt.and_utc().timestamp());
            }
        }
    }
    None
}

/// 纯 Rust 解析 RSS 2.0 (`<item>`) 与 Atom 1.0 (`<entry>`) 订阅源正文，按 `cutoff_ts` 过滤过期条目。
pub fn parse_rss_or_atom_feed(
    xml: &str,
    source_label: &str,
    cutoff_ts: i64,
    max_items: usize,
) -> Vec<CollectedInfoItem> {
    static RE_ITEM: OnceLock<Regex> = OnceLock::new();
    static RE_ENTRY: OnceLock<Regex> = OnceLock::new();

    let re_item = RE_ITEM
        .get_or_init(|| Regex::new(r"(?is)<item(?:\s[^>]*)?>(.*?)</item>").expect("valid rss item"));
    let re_entry = RE_ENTRY.get_or_init(|| {
        Regex::new(r"(?is)<entry(?:\s[^>]*)?>(.*?)</entry>").expect("valid atom entry")
    });

    let feed_title = extract_xml_tag_value(xml, "title")
        .map(|s| strip_html_and_cdata(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| source_label.to_string());

    let mut items = Vec::new();
    let is_rss = re_item.is_match(xml);
    let captures: Vec<&str> = if is_rss {
        re_item
            .captures_iter(xml)
            .filter_map(|c| c.get(1).map(|m| m.as_str()))
            .collect()
    } else {
        re_entry
            .captures_iter(xml)
            .filter_map(|c| c.get(1).map(|m| m.as_str()))
            .collect()
    };

    for block in captures {
        if items.len() >= max_items.max(1) {
            break;
        }
        let title = extract_xml_tag_value(block, "title")
            .map(|s| strip_html_and_cdata(&s))
            .unwrap_or_default();
        let summary_raw = extract_xml_tag_value(block, "description")
            .or_else(|| extract_xml_tag_value(block, "summary"))
            .or_else(|| extract_xml_tag_value(block, "content:encoded"))
            .or_else(|| extract_xml_tag_value(block, "content"))
            .unwrap_or_default();
        let summary: String = strip_html_and_cdata(&summary_raw).chars().take(420).collect();
        let url = if is_rss {
            extract_xml_tag_value(block, "link")
                .map(|s| strip_html_and_cdata(&s))
                .or_else(|| extract_atom_link_href(block))
                .unwrap_or_default()
        } else {
            extract_atom_link_href(block)
                .or_else(|| extract_xml_tag_value(block, "link").map(|s| strip_html_and_cdata(&s)))
                .unwrap_or_default()
        };
        let pub_raw = extract_xml_tag_value(block, "pubDate")
            .or_else(|| extract_xml_tag_value(block, "published"))
            .or_else(|| extract_xml_tag_value(block, "updated"))
            .or_else(|| extract_xml_tag_value(block, "dc:date"))
            .unwrap_or_default();
        let pub_ts = parse_feed_timestamp(&pub_raw).unwrap_or(0);
        if cutoff_ts > 0 && pub_ts > 0 && pub_ts < cutoff_ts {
            continue;
        }
        if title.is_empty() && summary.is_empty() {
            continue;
        }
        let published_at = if pub_ts > 0 {
            chrono::DateTime::from_timestamp(pub_ts, 0)
                .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        items.push(CollectedInfoItem {
            source_kind: "rss".to_string(),
            source_label: feed_title.chars().take(60).collect(),
            title: title.chars().take(180).collect(),
            summary,
            url: url.chars().take(500).collect(),
            published_at,
            published_ts: pub_ts,
            ..Default::default()
        });
    }
    items
}

/// 从普通网页 HTML 中提取标题、Meta 描述与正文纯文本摘录。
pub fn extract_web_page_item(html: &str, page_url: &str) -> Option<CollectedInfoItem> {
    static RE_NOISE: OnceLock<Regex> = OnceLock::new();
    static RE_META_TAG: OnceLock<Regex> = OnceLock::new();
    static RE_META_KEY: OnceLock<Regex> = OnceLock::new();
    static RE_META_CONTENT: OnceLock<Regex> = OnceLock::new();

    let host_label = url::Url::parse(page_url)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .unwrap_or_else(|| page_url.chars().take(48).collect());

    let clean_inline_text = |raw: &str| {
        decode_xml_html_entities(raw)
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };

    // 属性顺序无关的 `<meta>` 解析：同时兼容 `<meta name="description" content="...">` 与 Next.js/React 常见的 `<meta content="..." property="og:description">`
    let re_meta_tag =
        RE_META_TAG.get_or_init(|| Regex::new(r"(?is)<meta\b[^>]*>").expect("valid meta tag"));
    let re_meta_key = RE_META_KEY.get_or_init(|| {
        Regex::new(r#"(?i)\b(?:name|property)\s*=\s*["']([^"']+)["']"#).expect("valid meta key")
    });
    let re_meta_content = RE_META_CONTENT.get_or_init(|| {
        Regex::new(r#"(?is)\bcontent\s*=\s*["']([^"']+)["']"#).expect("valid meta content")
    });
    let mut meta_desc = String::new();
    let mut og_title = String::new();
    for m in re_meta_tag.find_iter(html) {
        let tag = m.as_str();
        let Some(key) = re_meta_key
            .captures(tag)
            .and_then(|c| c.get(1))
            .map(|k| k.as_str().trim().to_ascii_lowercase())
        else {
            continue;
        };
        let Some(val) = re_meta_content
            .captures(tag)
            .and_then(|c| c.get(1))
            .map(|v| clean_inline_text(v.as_str()))
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        if meta_desc.is_empty()
            && matches!(
                key.as_str(),
                "description" | "og:description" | "twitter:description"
            )
        {
            meta_desc = val;
        } else if og_title.is_empty() && matches!(key.as_str(), "og:title" | "twitter:title") {
            og_title = val;
        }
        if !meta_desc.is_empty() && !og_title.is_empty() {
            break;
        }
    }

    let title = extract_xml_tag_value(html, "title")
        .map(|s| clean_inline_text(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or(og_title);

    let re_noise = RE_NOISE.get_or_init(|| {
        Regex::new(r"(?is)<(?:script|style|noscript|svg|head)[^>]*>.*?</(?:script|style|noscript|svg|head)>")
            .expect("valid html noise regex")
    });
    let body_clean = strip_html_and_cdata(&re_noise.replace_all(html, " "));
    let summary_text = if meta_desc.chars().count() >= 40 {
        let rest: String = body_clean.chars().take(360).collect();
        if rest.is_empty() || rest.contains(&meta_desc) {
            meta_desc
        } else {
            format!("{meta_desc} · {rest}")
        }
    } else {
        body_clean
    };
    let summary: String = summary_text.chars().take(520).collect();
    if title.is_empty() && summary.is_empty() {
        return None;
    }
    let now_ts = chrono::Utc::now().timestamp();
    Some(CollectedInfoItem {
        source_kind: "web".to_string(),
        source_label: host_label,
        title: if title.is_empty() {
            summary.chars().take(80).collect()
        } else {
            title.chars().take(180).collect()
        },
        summary,
        url: page_url.to_string(),
        published_at: Local::now().format("%Y-%m-%d %H:%M").to_string(),
        published_ts: now_ts,
        ..Default::default()
    })
}

/// 归一化资讯链接用于跨源去重：剔除 `#fragment`、常见推广追踪参数（`utm_*` / `fbclid` / `gclid` / `ref` / `spm` / `si` / `share` / `from`）
/// 以及微博（`band_rank` / `t` / `refer`）、B站（`vd_source` / `spm_id_from`）、百度/知乎/头条动态榜单参数，并按参数名稳定排序。
pub fn canonicalize_collected_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(mut parsed) = url::Url::parse(trimmed) else {
        return trimmed.to_ascii_lowercase();
    };
    parsed.set_fragment(None);
    let mut kept_params: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let kl = k.to_ascii_lowercase();
            !(kl.starts_with("utm_")
                || matches!(
                    kl.as_str(),
                    "ref"
                        | "ref_src"
                        | "ref_url"
                        | "fbclid"
                        | "gclid"
                        | "igshid"
                        | "mc_cid"
                        | "mc_eid"
                        | "spm"
                        | "si"
                        | "share"
                        | "from"
                        | "source"
                        | "band_rank"
                        | "t"
                        | "refer"
                        | "is_all"
                        | "cate"
                        | "vid"
                        | "vd_source"
                        | "spm_id_from"
                        | "sa"
                        | "rsv_idx"
                        | "rsv_spt"
                        | "wid"
                        | "hybrid_search_source"
                        | "hybrid_search_extra"
                        | "timestamp"
                        | "share_id"
                        | "share_token"
                ))
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    kept_params.sort();
    let path_trimmed = parsed.path().trim_end_matches('/').to_string();
    if !path_trimmed.is_empty() && path_trimmed != parsed.path() {
        parsed.set_path(&path_trimmed);
    }
    if kept_params.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in kept_params {
            ser.append_pair(&k, &v);
        }
    }
    parsed.to_string().to_ascii_lowercase()
}

/// 计算单条采集资讯的标准化去重指纹：
/// - 网页来源（`source_kind == "web"`）：结合归一化 URL + 标题/正文摘要内容哈希，页面内容真正更新时自动重推，未变则去重；
/// - RSS / Telegram 来源：优先归一化 URL（已剔除 `utm_*` 等追踪参数与 `#fragment`），其次正文前 80 字符。
pub fn collected_item_fingerprint(item: &CollectedInfoItem) -> String {
    let clean_url = canonicalize_collected_url(&item.url);
    if item.source_kind == "web" && !clean_url.is_empty() {
        let content_sig: String = format!("{} {}", item.title, item.summary)
            .to_ascii_lowercase()
            .chars()
            .filter(|c| !c.is_whitespace())
            .take(140)
            .collect();
        return format!("w:{clean_url}#{:016x}", fnv1a_64(&content_sig));
    }
    if !clean_url.is_empty() {
        format!("u:{clean_url}")
    } else {
        let key_src: String = format!("{} {}", item.title, item.summary)
            .to_ascii_lowercase()
            .chars()
            .filter(|c| !c.is_whitespace())
            .take(80)
            .collect();
        format!("t:{key_src}")
    }
}

/// TrendRadar / NewsNow 兼容热榜默认公共接口（允许用户在角色配置中覆盖为自建 NewsNow 地址防限流）。
pub const DEFAULT_HOTLIST_API_BASE: &str = "https://newsnow.busiyi.world/api/s";

/// 内置主流热榜平台元数据（ID / 显示名 / 分组）。
pub struct HotlistPlatformMeta {
    pub id: &'static str,
    pub label: &'static str,
    pub category: &'static str,
}

pub const HOTLIST_PLATFORM_CATALOG: &[HotlistPlatformMeta] = &[
    HotlistPlatformMeta { id: "weibo", label: "微博热搜", category: "中文热榜" },
    HotlistPlatformMeta { id: "zhihu", label: "知乎热榜", category: "中文热榜" },
    HotlistPlatformMeta { id: "baidu", label: "百度热搜", category: "中文热榜" },
    HotlistPlatformMeta { id: "toutiao", label: "今日头条", category: "中文热榜" },
    HotlistPlatformMeta { id: "bilibili-hot-search", label: "B站热搜", category: "中文热榜" },
    HotlistPlatformMeta { id: "douyin", label: "抖音热点", category: "中文热榜" },
    HotlistPlatformMeta { id: "thepaper", label: "澎湃热榜", category: "中文热榜" },
    HotlistPlatformMeta { id: "wallstreetcn-hot", label: "华尔街见闻", category: "科技财经" },
    HotlistPlatformMeta { id: "cls-hot", label: "财联社热门", category: "科技财经" },
    HotlistPlatformMeta { id: "36kr", label: "36氪热榜", category: "科技财经" },
    HotlistPlatformMeta { id: "ithome", label: "IT之家", category: "科技财经" },
    HotlistPlatformMeta { id: "juejin", label: "稀土掘金", category: "科技财经" },
    HotlistPlatformMeta { id: "v2ex-share", label: "V2EX 热门", category: "海外极客" },
    HotlistPlatformMeta { id: "hackernews", label: "Hacker News", category: "海外极客" },
    HotlistPlatformMeta { id: "github-trending-today", label: "GitHub Trending", category: "海外极客" },
    HotlistPlatformMeta { id: "producthunt", label: "Product Hunt", category: "海外极客" },
];

pub fn hotlist_platform_display_name(platform_id: &str) -> String {
    let clean = platform_id.trim();
    if let Some(meta) = HOTLIST_PLATFORM_CATALOG
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(clean))
    {
        meta.label.to_string()
    } else {
        clean.to_string()
    }
}

/// 构造 NewsNow 兼容热榜拉取 URL（支持 `{id}` 占位符或自动拼接 `?id=` / `&id=`）。
pub fn build_hotlist_fetch_url(api_base: &str, platform_id: &str) -> String {
    let base = if api_base.trim().is_empty() {
        DEFAULT_HOTLIST_API_BASE
    } else {
        api_base.trim()
    };
    let pid = platform_id.trim();
    if base.contains("{id}") {
        base.replace("{id}", pid)
    } else if base.contains('?') {
        format!("{base}&id={pid}")
    } else {
        format!("{base}?id={pid}")
    }
}

/// 解析 TrendRadar / NewsNow 兼容热榜 JSON 响应为标准化 `CollectedInfoItem` 列表（自动记录 1-based 榜单排名与热度值）。
pub fn parse_newsnow_hotlist_response(
    raw_json: &str,
    platform_id: &str,
    max_items: usize,
) -> AppResult<Vec<CollectedInfoItem>> {
    let val: serde_json::Value = serde_json::from_str(raw_json)
        .map_err(|e| AppError::bad_request(format!("热榜 JSON 解析失败: {e}")))?;
    let arr = val
        .get("items")
        .and_then(|v| v.as_array())
        .or_else(|| val.get("data").and_then(|v| v.as_array()))
        .or_else(|| val.as_array())
        .ok_or_else(|| AppError::bad_request("热榜响应缺少 items/data 数组"))?;

    let platform_label = hotlist_platform_display_name(platform_id);
    let now_ts = chrono::Utc::now().timestamp();
    let now_label = Local::now().format("%Y-%m-%d %H:%M").to_string();
    let limit = max_items.clamp(1, 50);

    let mut out = Vec::new();
    for (idx, entry) in arr.iter().enumerate() {
        if out.len() >= limit {
            break;
        }
        let title = entry
            .get("title")
            .or_else(|| entry.get("name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if title.is_empty() {
            continue;
        }
        let url = entry
            .get("url")
            .or_else(|| entry.get("mobileUrl"))
            .or_else(|| entry.get("link"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let extra = entry.get("extra");
        let hot_value = extra
            .and_then(|e| e.get("info").or_else(|| e.get("hot")))
            .or_else(|| entry.get("hot"))
            .or_else(|| entry.get("hotValue"))
            .map(|v| match v {
                serde_json::Value::String(s) => s.trim().to_string(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let summary_raw = extra
            .and_then(|e| e.get("hover").or_else(|| e.get("desc")))
            .or_else(|| entry.get("summary"))
            .or_else(|| entry.get("desc"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let summary = if !summary_raw.is_empty() && !summary_raw.eq_ignore_ascii_case(title) {
            summary_raw.chars().take(420).collect()
        } else if !hot_value.is_empty() {
            format!("热榜第 {} 位 · {}", idx + 1, hot_value)
        } else {
            String::new()
        };

        let pub_ts = entry
            .get("pubDate")
            .or_else(|| entry.get("timestamp"))
            .and_then(|v| match v {
                serde_json::Value::Number(n) => n.as_i64().map(|raw| {
                    if raw > 10_000_000_000 {
                        raw / 1000
                    } else {
                        raw
                    }
                }),
                serde_json::Value::String(s) => parse_feed_timestamp(s),
                _ => None,
            })
            .unwrap_or(now_ts);
        let published_at = chrono::DateTime::from_timestamp(pub_ts, 0)
            .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| now_label.clone());

        out.push(CollectedInfoItem {
            source_kind: "hotlist".to_string(),
            source_label: platform_label.clone(),
            title: title.chars().take(180).collect(),
            summary,
            url: url.chars().take(500).collect(),
            published_at,
            published_ts: pub_ts,
            rank: Some(idx + 1),
            hot_value: hot_value.chars().take(48).collect(),
            ..Default::default()
        });
    }
    Ok(out)
}

#[derive(Debug, Clone)]
enum KeywordMatcher {
    Literal(String),
    Regex(Regex),
}

impl KeywordMatcher {
    fn compile(raw: &str) -> AppResult<Self> {
        let trimmed = raw.trim();
        if trimmed.len() >= 3 && trimmed.starts_with('/') && trimmed.ends_with('/') {
            let pat = &trimmed[1..trimmed.len() - 1];
            if pat.trim().is_empty() {
                return Err(AppError::bad_request("关键词规则中的正则表达式不能为空"));
            }
            if pat.len() > 160 {
                return Err(AppError::bad_request("关键词规则中的单条正则表达式不能超过 160 字符"));
            }
            let re = regex::RegexBuilder::new(pat)
                .case_insensitive(true)
                .size_limit(256 * 1024)
                .build()
                .map_err(|e| AppError::bad_request(format!("关键词正则「{trimmed}」语法无效: {e}")))?;
            Ok(Self::Regex(re))
        } else {
            Ok(Self::Literal(trimmed.to_ascii_lowercase()))
        }
    }

    fn matches(&self, haystack_lower: &str, haystack_orig: &str) -> bool {
        match self {
            Self::Literal(s) => !s.is_empty() && haystack_lower.contains(s),
            Self::Regex(re) => re.is_match(haystack_orig),
        }
    }
}

#[derive(Debug, Clone)]
struct KeywordEntry {
    matcher: KeywordMatcher,
    alias: Option<String>,
}

impl KeywordEntry {
    fn parse(raw: &str) -> AppResult<Self> {
        let trimmed = raw.trim();
        let (pat_part, alias_opt) = if let Some((left, right)) = trimmed.rsplit_once("=>") {
            let left_clean = left.trim();
            let right_clean: String = right
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(36)
                .collect::<String>()
                .trim()
                .to_string();
            if !left_clean.is_empty() && !right_clean.is_empty() {
                (left_clean, Some(right_clean))
            } else {
                (trimmed, None)
            }
        } else {
            (trimmed, None)
        };
        Ok(Self {
            matcher: KeywordMatcher::compile(pat_part)?,
            alias: alias_opt,
        })
    }
}

#[derive(Debug, Clone)]
pub struct CollectorKeywordGroup {
    pub name: String,
    normal: Vec<KeywordEntry>,
    required: Vec<KeywordEntry>,
    exclude: Vec<KeywordMatcher>,
    pub max_items: Option<usize>,
}

impl CollectorKeywordGroup {
    fn has_positive_rules(&self) -> bool {
        !self.normal.is_empty() || !self.required.is_empty()
    }

    /// 若命中返回 `Some(display_topic)`（优先使用命中词条的 `=> 别名`，否则使用分组名）。
    fn match_with_topic(&self, haystack_lower: &str, haystack_orig: &str) -> Option<String> {
        if self.exclude.iter().any(|m| m.matches(haystack_lower, haystack_orig)) {
            return None;
        }
        let mut req_alias: Option<&str> = None;
        for entry in &self.required {
            if !entry.matcher.matches(haystack_lower, haystack_orig) {
                return None;
            }
            if req_alias.is_none() {
                req_alias = entry.alias.as_deref();
            }
        }
        if !self.normal.is_empty() {
            let matched = self
                .normal
                .iter()
                .find(|e| e.matcher.matches(haystack_lower, haystack_orig))?;
            let topic = matched
                .alias
                .as_deref()
                .or(req_alias)
                .or(if self.name.is_empty() { None } else { Some(self.name.as_str()) })
                .unwrap_or("");
            Some(topic.to_string())
        } else if !self.required.is_empty() {
            let topic = req_alias
                .or(if self.name.is_empty() { None } else { Some(self.name.as_str()) })
                .unwrap_or("");
            Some(topic.to_string())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ParsedCollectorRules {
    global_excludes: Vec<KeywordMatcher>,
    pub groups: Vec<CollectorKeywordGroup>,
}

/// 解析 TrendRadar `frequency_words.txt` 全兼容多行高级关键词规则，并与旧版 `collector_keywords` / `collector_exclude_keywords` 无缝合并：
/// - `[GLOBAL_FILTER]` 区块：区内所有词条均作为全局排除黑名单（可省去 `!` 前缀）；
/// - `[WORD_GROUPS]` 区块标记：结束 `[GLOBAL_FILTER]` 并开始正常词组；
/// - `[主题分组]` 或空行分段；`#` 开头为注释；
/// - `+必选词`（AND）、`!排除词`（组前出现为全局排除，组内出现为组内排除）、`/正则/`（安全有界大小写无关正则）、`词或正则 => 显示别名`、`@N`（单组上限 1–50）。
pub fn parse_collector_keyword_rules(
    raw_rules: &str,
    legacy_keywords: &[String],
    legacy_excludes: &[String],
) -> AppResult<ParsedCollectorRules> {
    let mut global_excludes = Vec::new();
    for ex in legacy_excludes {
        let clean = ex.trim();
        if !clean.is_empty() {
            global_excludes.push(KeywordMatcher::compile(clean)?);
        }
    }

    let mut groups: Vec<CollectorKeywordGroup> = Vec::new();
    let mut current: Option<CollectorKeywordGroup> = None;
    let mut seen_any_group_or_positive = false;
    let mut in_global_filter_section = false;

    let flush_current = |cur: &mut Option<CollectorKeywordGroup>, out: &mut Vec<CollectorKeywordGroup>| {
        if let Some(g) = cur.take() {
            if g.has_positive_rules() {
                out.push(g);
            }
        }
    };

    for raw_line in raw_rules.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if !in_global_filter_section {
                flush_current(&mut current, &mut groups);
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && line.len() >= 3 {
            flush_current(&mut current, &mut groups);
            let inner = line[1..line.len() - 1].trim();
            if inner.eq_ignore_ascii_case("GLOBAL_FILTER") {
                in_global_filter_section = true;
                continue;
            }
            if inner.eq_ignore_ascii_case("WORD_GROUPS") {
                in_global_filter_section = false;
                continue;
            }
            in_global_filter_section = false;
            let gname: String = inner
                .chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect();
            if !gname.is_empty() {
                seen_any_group_or_positive = true;
                current = Some(CollectorKeywordGroup {
                    name: gname,
                    normal: Vec::new(),
                    required: Vec::new(),
                    exclude: Vec::new(),
                    max_items: None,
                });
            }
            continue;
        }
        if in_global_filter_section {
            let clean = line.strip_prefix('!').unwrap_or(line).trim();
            if !clean.is_empty() {
                global_excludes.push(KeywordMatcher::compile(clean)?);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix('@') {
            let cap_str = rest.trim();
            let cap: usize = cap_str.parse().map_err(|_| {
                AppError::bad_request(format!("关键词规则数量上限「{line}」格式无效，请使用 @数字（如 @5）"))
            })?;
            if !(1..=50).contains(&cap) {
                return Err(AppError::bad_request("单组关键词数量上限 @N 须在 1–50 之间"));
            }
            let g = current.get_or_insert_with(|| CollectorKeywordGroup {
                name: String::new(),
                normal: Vec::new(),
                required: Vec::new(),
                exclude: Vec::new(),
                max_items: None,
            });
            g.max_items = Some(cap);
            continue;
        }
        if let Some(rest) = line.strip_prefix('!') {
            let clean = rest.trim();
            if clean.is_empty() {
                continue;
            }
            let m = KeywordMatcher::compile(clean)?;
            if !seen_any_group_or_positive && current.is_none() {
                global_excludes.push(m);
            } else {
                let g = current.get_or_insert_with(|| CollectorKeywordGroup {
                    name: String::new(),
                    normal: Vec::new(),
                    required: Vec::new(),
                    exclude: Vec::new(),
                    max_items: None,
                });
                g.exclude.push(m);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix('+') {
            let clean = rest.trim();
            if clean.is_empty() {
                continue;
            }
            seen_any_group_or_positive = true;
            let entry = KeywordEntry::parse(clean)?;
            let g = current.get_or_insert_with(|| CollectorKeywordGroup {
                name: String::new(),
                normal: Vec::new(),
                required: Vec::new(),
                exclude: Vec::new(),
                max_items: None,
            });
            g.required.push(entry);
            continue;
        }

        seen_any_group_or_positive = true;
        let entry = KeywordEntry::parse(line)?;
        let g = current.get_or_insert_with(|| CollectorKeywordGroup {
            name: String::new(),
            normal: Vec::new(),
            required: Vec::new(),
            exclude: Vec::new(),
            max_items: None,
        });
        g.normal.push(entry);
    }
    flush_current(&mut current, &mut groups);

    // 兼容旧版平铺 collector_keywords：无分组规则时作为默认匹配组，有分组规则时作为补充关注组
    let mut legacy_matchers = Vec::new();
    for kw in legacy_keywords {
        let clean = kw.trim();
        if !clean.is_empty() {
            legacy_matchers.push(KeywordEntry::parse(clean)?);
        }
    }
    if !legacy_matchers.is_empty() {
        let fallback_name = if groups.is_empty() {
            String::new()
        } else {
            "其他关注".to_string()
        };
        groups.push(CollectorKeywordGroup {
            name: fallback_name,
            normal: legacy_matchers,
            required: Vec::new(),
            exclude: Vec::new(),
            max_items: None,
        });
    }

    if groups.len() > 30 {
        return Err(AppError::bad_request("关键词主题分组最多支持 30 组"));
    }

    Ok(ParsedCollectorRules {
        global_excludes,
        groups,
    })
}

/// 构造免 Key 联网新闻搜索 RSS 地址（支持 `google_news` / `bing_news`）。
pub fn build_web_search_rss_url(engine: &str, query: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(query.trim().as_bytes()).collect();
    if engine.trim().eq_ignore_ascii_case("bing_news") {
        format!("https://www.bing.com/news/search?q={encoded}&format=rss")
    } else {
        format!("https://news.google.com/rss/search?q={encoded}&hl=zh-CN&gl=CN&ceid=CN:zh-Hans")
    }
}

/// 解析 Tavily Search API 响应为标准 `CollectedInfoItem` 列表。
pub fn parse_tavily_search_response(
    val: &serde_json::Value,
    query: &str,
    max_items: usize,
) -> Vec<CollectedInfoItem> {
    let Some(arr) = val.get("results").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let now_ts = chrono::Utc::now().timestamp();
    let now_label = Local::now().format("%Y-%m-%d %H:%M").to_string();
    let label = format!("Tavily · {}", query.trim().chars().take(28).collect::<String>());
    let mut out = Vec::new();
    for entry in arr.iter().take(max_items.clamp(1, 20)) {
        let title = entry.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
        let url = entry.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
        let content = entry.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
        if title.is_empty() && content.is_empty() {
            continue;
        }
        let pub_ts = entry
            .get("published_date")
            .and_then(|v| v.as_str())
            .and_then(parse_feed_timestamp)
            .unwrap_or(now_ts);
        let published_at = chrono::DateTime::from_timestamp(pub_ts, 0)
            .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| now_label.clone());
        out.push(CollectedInfoItem {
            source_kind: "search".to_string(),
            source_label: label.clone(),
            title: title.chars().take(180).collect(),
            summary: content.chars().take(420).collect(),
            url: url.chars().take(500).collect(),
            published_at,
            published_ts: pub_ts,
            ..Default::default()
        });
    }
    out
}

/// 解析 Serper News API 响应为标准 `CollectedInfoItem` 列表。
pub fn parse_serper_search_response(
    val: &serde_json::Value,
    query: &str,
    max_items: usize,
) -> Vec<CollectedInfoItem> {
    let Some(arr) = val
        .get("news")
        .and_then(|v| v.as_array())
        .or_else(|| val.get("organic").and_then(|v| v.as_array()))
    else {
        return Vec::new();
    };
    let now_ts = chrono::Utc::now().timestamp();
    let now_label = Local::now().format("%Y-%m-%d %H:%M").to_string();
    let label = format!("Serper · {}", query.trim().chars().take(28).collect::<String>());
    let mut out = Vec::new();
    for entry in arr.iter().take(max_items.clamp(1, 20)) {
        let title = entry.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
        let url = entry.get("link").and_then(|v| v.as_str()).unwrap_or("").trim();
        let snippet = entry.get("snippet").and_then(|v| v.as_str()).unwrap_or("").trim();
        let src_site = entry.get("source").and_then(|v| v.as_str()).unwrap_or("").trim();
        if title.is_empty() && snippet.is_empty() {
            continue;
        }
        let pub_ts = entry
            .get("date")
            .and_then(|v| v.as_str())
            .and_then(parse_feed_timestamp)
            .unwrap_or(now_ts);
        let published_at = chrono::DateTime::from_timestamp(pub_ts, 0)
            .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| now_label.clone());
        let final_label = if src_site.is_empty() {
            label.clone()
        } else {
            format!("Serper({src_site}) · {}", query.trim().chars().take(20).collect::<String>())
        };
        out.push(CollectedInfoItem {
            source_kind: "search".to_string(),
            source_label: final_label,
            title: title.chars().take(180).collect(),
            summary: snippet.chars().take(420).collect(),
            url: url.chars().take(500).collect(),
            published_at,
            published_ts: pub_ts,
            ..Default::default()
        });
    }
    out
}

/// 校验 TrendRadar 高级关键词规则语法（在保存角色配置时即时拦截语法错误）。
pub fn validate_collector_keyword_rules(raw_rules: &str) -> AppResult<()> {
    let _ = parse_collector_keyword_rules(raw_rules, &[], &[])?;
    Ok(())
}

/// 归一化标题聚类键（剔除标点符号与空白并小写），用于识别同一大事件在多平台/多渠道的跨源共振。
pub fn normalize_title_cluster_key(title: &str) -> String {
    title
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(c))
        .take(36)
        .collect()
}

/// 计算 TrendRadar 三维加权综合热度分（`rank_weight` 排名分 + `frequency_weight` 跨源/多轮频次分 + `hotness_weight` 高位热度/时效分）。
#[allow(clippy::too_many_arguments)]
pub fn compute_trend_weighted_score(
    rank: Option<usize>,
    rank_threshold: usize,
    cross_source_count: usize,
    historical_appearances: usize,
    published_ts: i64,
    now_ts: i64,
    lookback_hours: u32,
    w_rank: f64,
    w_freq: f64,
    w_hot: f64,
) -> f64 {
    let wr = w_rank.clamp(0.0, 10.0);
    let wf = w_freq.clamp(0.0, 10.0);
    let wh = w_hot.clamp(0.0, 10.0);
    let sum = wr + wf + wh;
    let (nw_rank, nw_freq, nw_hot) = if sum > 0.0001 {
        (wr / sum, wf / sum, wh / sum)
    } else {
        (0.6, 0.3, 0.1)
    };

    let age_secs = (now_ts - published_ts).max(0) as f64;
    let window_secs = (f64::from(lookback_hours.clamp(1, 168)) * 3600.0).max(3600.0);
    let freshness = (1.0 - (age_secs / window_secs).min(1.0)).clamp(0.0, 1.0);

    let rank_score = match rank {
        Some(r) if r >= 1 => 100.0 / (1.0 + ((r - 1) as f64) * 0.22),
        _ => 35.0 + freshness * 35.0,
    };

    let total_hits = cross_source_count
        .max(1)
        .saturating_add(historical_appearances.saturating_sub(1));
    let freq_score = (total_hits.min(10) as f64) * 10.0;

    let hotness_score = match rank {
        Some(r) if r >= 1 && r <= rank_threshold.clamp(1, 50) => 100.0,
        Some(_) => 55.0,
        None => 25.0 + freshness * 60.0,
    };

    let raw = nw_rank * rank_score + nw_freq * freq_score + nw_hot * hotness_score;
    (raw * 10.0).round() / 10.0
}

/// 综合过滤（TrendRadar 主题分组 + 高级词法 + 排除词）、跨源聚类共振统计、三维加权排序与单组上限裁剪。
pub fn rank_and_filter_collected_items(
    items: Vec<CollectedInfoItem>,
    role: &AccountRoleProfile,
    daily_history: &HashMap<String, (usize, Option<usize>)>,
) -> Vec<CollectedInfoItem> {
    rank_and_filter_collected_items_ex(
        items,
        role,
        daily_history,
        false,
        role.collector_max_items.clamp(1, 50),
    )
}

/// 可配置是否跳过正向关键词筛选（供 `ai` 纯语义模式先保留全量候选集再交由大模型打分）以及自定义候选截断上限。
pub fn rank_and_filter_collected_items_ex(
    items: Vec<CollectedInfoItem>,
    role: &AccountRoleProfile,
    daily_history: &HashMap<String, (usize, Option<usize>)>,
    skip_positive_keyword_filter: bool,
    max_total_override: usize,
) -> Vec<CollectedInfoItem> {
    let rules = parse_collector_keyword_rules(
        &role.collector_keyword_rules,
        &role.collector_keywords,
        &role.collector_exclude_keywords,
    )
    .unwrap_or_default();

    let rank_threshold = role.collector_rank_threshold.clamp(1, 50);
    let now_ts = chrono::Utc::now().timestamp();

    // 1. 先按规则筛选并按指纹去重，同时统计跨源标题聚类共振数
    let mut dedup_map: HashMap<String, (CollectedInfoItem, Option<usize>)> = HashMap::new();
    let mut cluster_sources: HashMap<String, HashSet<String>> = HashMap::new();

    for mut item in items {
        let haystack_orig = format!("{} {}", item.title, item.summary);
        let haystack_lower = haystack_orig.to_ascii_lowercase();
        if rules
            .global_excludes
            .iter()
            .any(|m| m.matches(&haystack_lower, &haystack_orig))
        {
            continue;
        }
        let mut matched_group_idx: Option<usize> = None;
        if !rules.groups.is_empty() {
            for (gidx, grp) in rules.groups.iter().enumerate() {
                if let Some(topic) = grp.match_with_topic(&haystack_lower, &haystack_orig) {
                    matched_group_idx = Some(gidx);
                    if !topic.is_empty() {
                        item.topic_group = topic;
                    }
                    break;
                }
            }
            if matched_group_idx.is_none() && !skip_positive_keyword_filter {
                continue;
            }
        }

        let cluster_key = normalize_title_cluster_key(&item.title);
        if cluster_key.chars().count() >= 6 {
            cluster_sources
                .entry(cluster_key)
                .or_default()
                .insert(format!("{}:{}", item.source_kind, item.source_label));
        }

        let fp = collected_item_fingerprint(&item);
        match dedup_map.get_mut(&fp) {
            None => {
                dedup_map.insert(fp, (item, matched_group_idx));
            }
            Some((prev, prev_gidx)) => {
                // 合并同指纹条目时保留更高名次与更丰富摘要
                let better_rank = match (prev.rank, item.rank) {
                    (Some(a), Some(b)) => b < a,
                    (None, Some(_)) => true,
                    _ => false,
                };
                if better_rank {
                    prev.rank = item.rank;
                    if !item.hot_value.is_empty() {
                        prev.hot_value = item.hot_value;
                    }
                }
                if prev.summary.is_empty() && !item.summary.is_empty() {
                    prev.summary = item.summary;
                }
                if prev.topic_group.is_empty() && !item.topic_group.is_empty() {
                    prev.topic_group = item.topic_group;
                    *prev_gidx = matched_group_idx;
                }
            }
        }
    }

    // 2. 注入跨源共振次数、当日累计出现次数与三维加权综合热度分
    let mut scored: Vec<(CollectedInfoItem, Option<usize>)> = dedup_map
        .into_iter()
        .map(|(fp, (mut item, gidx))| {
            let cluster_key = normalize_title_cluster_key(&item.title);
            let cross_cnt = if cluster_key.chars().count() >= 6 {
                cluster_sources
                    .get(&cluster_key)
                    .map(|s| s.len())
                    .unwrap_or(1)
            } else {
                1
            };
            let (hist_apps, hist_best_rank) = daily_history
                .get(&fp)
                .copied()
                .unwrap_or((1, item.rank));
            let effective_rank = match (item.rank, hist_best_rank) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            item.cross_source_count = cross_cnt.max(1);
            item.appearances = hist_apps.max(1);
            item.is_top_rank = effective_rank.is_some_and(|r| r >= 1 && r <= rank_threshold);
            item.hot_score = compute_trend_weighted_score(
                effective_rank,
                rank_threshold,
                item.cross_source_count,
                hist_apps,
                item.published_ts,
                now_ts,
                role.collector_lookback_hours,
                role.collector_weight_rank,
                role.collector_weight_frequency,
                role.collector_weight_hotness,
            );
            (item, gidx)
        })
        .collect();

    scored.sort_by(|(a, _), (b, _)| {
        b.hot_score
            .partial_cmp(&a.hot_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.is_top_rank.cmp(&a.is_top_rank))
            .then_with(|| b.cross_source_count.cmp(&a.cross_source_count))
            .then_with(|| b.published_ts.cmp(&a.published_ts))
    });

    // 3. 应用单组 @N 限额与全局上限
    let max_total = max_total_override.clamp(1, 120);
    let mut group_counts: HashMap<usize, usize> = HashMap::new();
    let mut out = Vec::new();
    for (item, gidx) in scored {
        if out.len() >= max_total {
            break;
        }
        if !skip_positive_keyword_filter {
            if let Some(gi) = gidx {
                if let Some(cap) = rules.groups.get(gi).and_then(|g| g.max_items) {
                    let cnt = group_counts.entry(gi).or_insert(0);
                    if *cnt >= cap {
                        continue;
                    }
                    *cnt += 1;
                }
            }
        }
        out.push(item);
    }
    out
}

/// 按 TrendRadar 三种推送模式（`incremental` 增量 / `current` 当前在榜 / `daily` 当日汇总）挑选最终输出条目，
/// 并从当日累计池注入排名演化轨迹（`prev_rank` / `rank_delta` / `first_seen_at` / `appearances`）与 `is_new`。
///
/// 返回 `(待发布条目列表, 本轮首次出现的新增条数, 因已发跳过条数)`。
pub fn select_collector_report_items(
    role: &AccountRoleProfile,
    storage: &Storage,
    mut current_ranked: Vec<CollectedInfoItem>,
    seen_set: &HashSet<String>,
    commit_daily_pool: bool,
) -> (Vec<CollectedInfoItem>, usize, usize) {
    let today = Local::now().format("%Y-%m-%d").to_string();
    let now_hm = Local::now().format("%H:%M").to_string();
    let mode = role.collector_report_mode.trim().to_ascii_lowercase();
    let max_total = role.collector_max_items.clamp(1, 50);
    let rank_threshold = role.collector_rank_threshold.clamp(1, 50);
    let now_ts = chrono::Utc::now().timestamp();

    let mut new_count = 0usize;
    let mut items_with_fp: Vec<(String, CollectedInfoItem)> = Vec::with_capacity(current_ranked.len());
    for it in &mut current_ranked {
        let fp = collected_item_fingerprint(it);
        let fresh = !seen_set.contains(&fp);
        it.is_new = fresh;
        if fresh {
            new_count += 1;
        }
        items_with_fp.push((fp, it.clone()));
    }

    let daily_entries = if commit_daily_pool && !role.id.trim().is_empty() && !items_with_fp.is_empty() {
        storage
            .upsert_role_daily_pool(&role.id, &today, &items_with_fp)
            .unwrap_or_default()
    } else if !role.id.trim().is_empty() {
        let mut merged = storage.get_role_daily_pool_entries(&role.id, &today);
        for (fp, it) in &items_with_fp {
            if let Some(pos) = merged.iter().position(|e| e.fingerprint == *fp) {
                let ent = &mut merged[pos];
                ent.appearances = ent.appearances.saturating_add(1);
                if let Some(r_new) = it.rank {
                    ent.prev_rank = ent.last_rank;
                    ent.last_rank = Some(r_new);
                    ent.best_rank = Some(match ent.best_rank {
                        Some(old) => old.min(r_new),
                        None => r_new,
                    });
                    if ent.rank_history.last().map(|(_, r)| *r) != Some(r_new) {
                        ent.rank_history.push((now_hm.clone(), r_new));
                        if ent.rank_history.len() > 12 {
                            let drop_n = ent.rank_history.len() - 12;
                            ent.rank_history.drain(0..drop_n);
                        }
                    }
                }
                if ent.first_seen_at.is_empty() {
                    ent.first_seen_at = now_hm.clone();
                }
                if it.hot_score >= ent.item.hot_score {
                    ent.item = it.clone();
                }
            } else {
                let rank_history = it.rank.map(|r| vec![(now_hm.clone(), r)]).unwrap_or_default();
                merged.push(crate::models::RoleDailyPoolEntry {
                    fingerprint: fp.clone(),
                    appearances: 1,
                    best_rank: it.rank,
                    prev_rank: None,
                    last_rank: it.rank,
                    first_seen_at: now_hm.clone(),
                    rank_history,
                    item: it.clone(),
                });
            }
        }
        merged
    } else {
        items_with_fp
            .iter()
            .map(|(fp, it)| crate::models::RoleDailyPoolEntry {
                fingerprint: fp.clone(),
                appearances: 1,
                best_rank: it.rank,
                prev_rank: None,
                last_rank: it.rank,
                first_seen_at: now_hm.clone(),
                rank_history: it.rank.map(|r| vec![(now_hm.clone(), r)]).unwrap_or_default(),
                item: it.clone(),
            })
            .collect()
    };

    // 将当日池计算好的排名演化轨迹回灌至 current_ranked，使 incremental / current 模式也能显示 🚀↑N / 在榜×N / 首见时间
    let entry_by_fp: HashMap<&str, &crate::models::RoleDailyPoolEntry> = daily_entries
        .iter()
        .map(|e| (e.fingerprint.as_str(), e))
        .collect();
    for (it, (fp, _)) in current_ranked.iter_mut().zip(items_with_fp.iter()) {
        if let Some(ent) = entry_by_fp.get(fp.as_str()) {
            it.appearances = ent.appearances.max(1);
            it.first_seen_at = ent.first_seen_at.clone();
            it.prev_rank = ent.prev_rank;
            if let (Some(pr), Some(cr)) = (ent.prev_rank, it.rank.or(ent.last_rank)) {
                it.rank_delta = Some(pr as i32 - cr as i32);
            }
        } else {
            if it.appearances == 0 {
                it.appearances = 1;
            }
            if it.first_seen_at.is_empty() {
                it.first_seen_at = now_hm.clone();
            }
        }
    }

    match mode.as_str() {
        "current" => {
            current_ranked.truncate(max_total);
            (current_ranked, new_count, 0)
        }
        "daily" => {
            let mut combined: Vec<CollectedInfoItem> = daily_entries
                .into_iter()
                .map(|ent| {
                    let mut it = ent.item;
                    let eff_rank = ent.best_rank.or(it.rank);
                    it.rank = eff_rank;
                    it.prev_rank = ent.prev_rank;
                    if let (Some(pr), Some(cr)) = (ent.prev_rank, ent.last_rank.or(eff_rank)) {
                        it.rank_delta = Some(pr as i32 - cr as i32);
                    }
                    it.first_seen_at = ent.first_seen_at;
                    it.appearances = ent.appearances.max(1);
                    it.is_new = !seen_set.contains(&ent.fingerprint);
                    it.is_top_rank = eff_rank.is_some_and(|r| r >= 1 && r <= rank_threshold);
                    it.hot_score = compute_trend_weighted_score(
                        eff_rank,
                        rank_threshold,
                        it.cross_source_count.max(1),
                        ent.appearances,
                        it.published_ts,
                        now_ts,
                        role.collector_lookback_hours,
                        role.collector_weight_rank,
                        role.collector_weight_frequency,
                        role.collector_weight_hotness,
                    );
                    if let Some(ai_s) = it.ai_relevance_score {
                        it.hot_score = ((it.hot_score * 0.55 + ai_s * 100.0 * 0.45) * 10.0).round() / 10.0;
                    }
                    it
                })
                .collect();
            combined.sort_by(|a, b| {
                b.hot_score
                    .partial_cmp(&a.hot_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.is_new.cmp(&a.is_new))
                    .then_with(|| b.published_ts.cmp(&a.published_ts))
            });
            combined.truncate(max_total);
            let fresh_in_daily = combined.iter().filter(|i| i.is_new).count();
            (combined, fresh_in_daily, 0)
        }
        _ => {
            // 默认 incremental 增量模式：仅保留首次出现的新增条目
            let total_before = current_ranked.len();
            let only_new: Vec<CollectedInfoItem> = current_ranked
                .into_iter()
                .filter(|it| it.is_new)
                .take(max_total)
                .collect();
            let skipped = total_before.saturating_sub(only_new.len());
            let fresh_n = only_new.len();
            (only_new, fresh_n, skipped)
        }
    }
}

/// 将 Telegram HTML 富文本简报温和转换为纯文本（供企业微信 / QQ / WhatsApp / LINE 等非 HTML 社媒渠道推送）。
pub fn strip_telegram_html_for_plain_push(text: &str, parse_mode: &str) -> String {
    if !parse_mode.trim().eq_ignore_ascii_case("html") {
        return text.to_string();
    }
    static RE_A_TAG: OnceLock<Regex> = OnceLock::new();
    static RE_ANY_TAG: OnceLock<Regex> = OnceLock::new();
    let re_a = RE_A_TAG.get_or_init(|| {
        Regex::new(r#"(?is)<a\s+href="([^"]+)"[^>]*>(.*?)</a>"#).expect("valid a regex")
    });
    let re_any = RE_ANY_TAG
        .get_or_init(|| Regex::new(r"(?is)</?[a-z][a-z0-9_-]*(?:\s[^>]*)?>").expect("valid tag"));
    let with_links = re_a.replace_all(text, "$2 ($1)");
    let stripped = re_any.replace_all(&with_links, "");
    decode_xml_html_entities(&stripped)
}

/// 过滤正向关键词与排除黑名单关键词、跨源去重、按发布时间倒序并截断至 `max_items`（保留测试兼容签名）。
#[cfg(test)]
pub fn filter_and_dedup_collected_items_ex(
    items: Vec<CollectedInfoItem>,
    include_keywords: &[String],
    exclude_keywords: &[String],
    max_items: usize,
) -> Vec<CollectedInfoItem> {
    let clean_inc: Vec<String> = include_keywords
        .iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    let clean_exc: Vec<String> = exclude_keywords
        .iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    let mut seen_fp: HashSet<String> = HashSet::new();
    let mut out: Vec<CollectedInfoItem> = Vec::new();
    for item in items {
        let haystack = format!("{} {}", item.title, item.summary).to_ascii_lowercase();
        if !clean_exc.is_empty() && clean_exc.iter().any(|kw| haystack.contains(kw)) {
            continue;
        }
        if !clean_inc.is_empty() && !clean_inc.iter().any(|kw| haystack.contains(kw)) {
            continue;
        }
        let fp = collected_item_fingerprint(&item);
        if seen_fp.insert(fp) {
            out.push(item);
        }
    }
    out.sort_by(|a, b| b.published_ts.cmp(&a.published_ts));
    out.truncate(max_items.clamp(1, 30));
    out
}

/// 过滤关键词、跨源去重、按发布时间倒序并截断至 `max_items`（保留测试兼容签名）。
#[cfg(test)]
pub fn filter_and_dedup_collected_items(
    items: Vec<CollectedInfoItem>,
    keywords: &[String],
    max_items: usize,
) -> Vec<CollectedInfoItem> {
    filter_and_dedup_collected_items_ex(items, keywords, &[], max_items)
}

/// 渲染非 AI 降级模式下的结构化每日资讯简报（兼容旧签名，默认按关键词主题分组）。
#[cfg(test)]
pub fn format_fallback_digest_text(
    header_title: &str,
    parse_mode: &str,
    items: &[CollectedInfoItem],
) -> String {
    format_fallback_digest_text_ex(header_title, parse_mode, "keyword", false, items, &[])
}

/// 渲染非 AI 降级模式下的全功能结构化简报：
/// - 支持双展示维度：`keyword`（按主题分组）| `platform`（按来源平台分组）；
/// - 支持 `show_new_section`：混合新旧热点时置顶「🆕 本轮新增热点」专区；
/// - 完整渲染排名演化徽章（`🚀↑N` / `📈↑N` / `📉↓N`）、`🔥#N`、`在榜×N`、`多源×N`、`AI 0.xx`；
/// - 支持文末附带不受过滤的「🌍 全网大盘风向标」防信息茧房专区；
/// - 严格按整条原子预算（11,000 UTF-16）与安全 HTML 转义输出。
pub fn format_fallback_digest_text_ex(
    header_title: &str,
    parse_mode: &str,
    display_mode: &str,
    show_new_section: bool,
    items: &[CollectedInfoItem],
    standalone_items: &[CollectedInfoItem],
) -> String {
    let today = Local::now().format("%Y-%m-%d").to_string();
    let time_now = Local::now().format("%H:%M").to_string();
    let header_raw = if header_title.trim().is_empty() {
        format!("📰 每日精选资讯简报（{today}）")
    } else {
        header_title
            .trim()
            .replace("{{date}}", &today)
            .replace("{{time}}", &time_now)
    };
    let mode = parse_mode.trim().to_ascii_lowercase();
    let by_platform = display_mode.trim().eq_ignore_ascii_case("platform");
    let escape_html = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let mut lines = Vec::new();
    let header_line = if mode == "html" {
        format!("<b>{}</b>", escape_html(&header_raw))
    } else {
        header_raw
    };
    let mut total_u16 = header_line.encode_utf16().count() + 1;
    lines.push(header_line);
    lines.push(String::new());

    const FALLBACK_MAX_UTF16: usize = 11_000;
    let mut global_idx = 0usize;

    let build_item_lines = |idx: usize, it: &CollectedInfoItem| -> Vec<String> {
        let title_str = if it.title.trim().is_empty() {
            it.summary.chars().take(60).collect::<String>()
        } else {
            it.title.trim().to_string()
        };
        let snippet: String = it.summary.trim().chars().take(140).collect();
        let show_snippet = !snippet.is_empty()
            && !snippet.eq_ignore_ascii_case(&title_str)
            && !title_str.contains(&snippet);

        let mut badges = Vec::new();
        if let Some(r) = it.rank {
            if it.is_top_rank {
                badges.push(format!("🔥#{r}"));
            } else {
                badges.push(format!("#{r}"));
            }
        }
        if let Some(delta) = it.rank_delta {
            if delta >= 5 {
                badges.push(format!("🚀↑{delta}"));
            } else if delta > 0 {
                badges.push(format!("📈↑{delta}"));
            } else if delta < 0 {
                badges.push(format!("📉↓{}", delta.abs()));
            }
        }
        if it.is_new {
            badges.push("🆕".to_string());
        }
        if it.appearances >= 2 {
            badges.push(format!("在榜×{}", it.appearances));
        }
        if it.cross_source_count >= 2 {
            badges.push(format!("多源×{}", it.cross_source_count));
        }
        if let Some(ai_s) = it.ai_relevance_score {
            badges.push(format!("AI {ai_s:.2}"));
        }
        let badge_prefix = if badges.is_empty() {
            String::new()
        } else {
            format!("{} ", badges.join(" "))
        };

        let mut item_lines = Vec::new();
        if mode == "html" {
            let safe_title = escape_html(&title_str);
            let safe_src = escape_html(&it.source_label);
            let safe_badge = escape_html(&badge_prefix);
            if !it.url.trim().is_empty() && it.url.trim().starts_with("http") {
                item_lines.push(format!(
                    "{idx}. {safe_badge}<a href=\"{}\">{safe_title}</a> [{safe_src}]",
                    escape_html(it.url.trim())
                ));
            } else {
                item_lines.push(format!(
                    "{idx}. {safe_badge}<b>{safe_title}</b> [{safe_src}]"
                ));
            }
            if show_snippet {
                item_lines.push(format!("   {}", escape_html(&snippet)));
            }
        } else {
            item_lines.push(format!(
                "{idx}. {badge_prefix}{title_str} [{}]",
                it.source_label
            ));
            if show_snippet {
                item_lines.push(format!("   {snippet}"));
            }
            if !it.url.trim().is_empty() {
                item_lines.push(format!("   🔗 {}", it.url.trim()));
            }
        }
        item_lines
    };

    let capped_items: Vec<&CollectedInfoItem> = items.iter().take(30).collect();
    let has_new = capped_items.iter().any(|i| i.is_new);
    let has_old = capped_items.iter().any(|i| !i.is_new);
    let split_new_top = show_new_section && has_new && has_old;

    let mut budget_hit = false;
    if split_new_top {
        let new_items: Vec<&CollectedInfoItem> =
            capped_items.iter().copied().filter(|i| i.is_new).collect();
        let sec_hdr = if mode == "html" {
            format!("<b>🆕 本轮新增热点（{} 条）</b>", new_items.len())
        } else {
            format!("🆕 【本轮新增热点（{} 条）】", new_items.len())
        };
        let hu16 = sec_hdr.encode_utf16().count() + 1;
        if total_u16 + hu16 <= FALLBACK_MAX_UTF16 {
            total_u16 += hu16;
            lines.push(sec_hdr);
            for it in new_items {
                global_idx += 1;
                let item_lines = build_item_lines(global_idx, it);
                let block_u16: usize = item_lines
                    .iter()
                    .map(|l| l.encode_utf16().count() + 1)
                    .sum();
                if total_u16 + block_u16 > FALLBACK_MAX_UTF16 {
                    budget_hit = true;
                    break;
                }
                total_u16 += block_u16;
                lines.extend(item_lines);
            }
        }
    }

    let main_items: Vec<&CollectedInfoItem> = if split_new_top {
        capped_items.into_iter().filter(|i| !i.is_new).collect()
    } else {
        capped_items
    };

    let ordered_groups: Vec<(String, Vec<&CollectedInfoItem>)> = if by_platform {
        let mut order: Vec<String> = Vec::new();
        let mut by_g: HashMap<String, Vec<&CollectedInfoItem>> = HashMap::new();
        for it in main_items {
            let key = if it.source_label.trim().is_empty() {
                "其他来源".to_string()
            } else {
                it.source_label.trim().to_string()
            };
            if !by_g.contains_key(&key) {
                order.push(key.clone());
            }
            by_g.entry(key).or_default().push(it);
        }
        order
            .into_iter()
            .filter_map(|g| by_g.remove(&g).map(|v| (g, v)))
            .collect()
    } else if main_items.iter().any(|i| !i.topic_group.trim().is_empty()) {
        let mut order: Vec<String> = Vec::new();
        let mut by_g: HashMap<String, Vec<&CollectedInfoItem>> = HashMap::new();
        for it in main_items {
            let key = if it.topic_group.trim().is_empty() {
                "其他热点".to_string()
            } else {
                it.topic_group.trim().to_string()
            };
            if !by_g.contains_key(&key) {
                order.push(key.clone());
            }
            by_g.entry(key).or_default().push(it);
        }
        order
            .into_iter()
            .filter_map(|g| by_g.remove(&g).map(|v| (g, v)))
            .collect()
    } else {
        vec![(String::new(), main_items)]
    };

    if !budget_hit {
        'outer: for (gname, group_items) in ordered_groups {
            if !gname.is_empty() {
                let icon = if by_platform { "📡" } else { "📌" };
                let g_line = if mode == "html" {
                    format!("\n<b>{icon} {}</b>", escape_html(&gname))
                } else {
                    format!("\n{icon} 【{gname}】")
                };
                let gu16 = g_line.encode_utf16().count() + 1;
                if total_u16 + gu16 > FALLBACK_MAX_UTF16 {
                    budget_hit = true;
                    break;
                }
                total_u16 += gu16;
                lines.push(g_line);
            }
            for it in group_items {
                global_idx += 1;
                let item_lines = build_item_lines(global_idx, it);
                let block_u16: usize = item_lines
                    .iter()
                    .map(|l| l.encode_utf16().count() + 1)
                    .sum();
                if total_u16 + block_u16 > FALLBACK_MAX_UTF16 {
                    budget_hit = true;
                    break 'outer;
                }
                total_u16 += block_u16;
                lines.extend(item_lines);
            }
        }
    }

    // 文末附加：🌍 全网大盘风向标（不受关键词/AI 过滤，防信息茧房）
    if !budget_hit && !standalone_items.is_empty() {
        let st_hdr = if mode == "html" {
            "\n<b>🌍 全网大盘风向标（不受过滤）</b>".to_string()
        } else {
            "\n🌍 【全网大盘风向标（不受过滤）】".to_string()
        };
        let hu16 = st_hdr.encode_utf16().count() + 1;
        if total_u16 + hu16 <= FALLBACK_MAX_UTF16 {
            total_u16 += hu16;
            lines.push(st_hdr);
            for it in standalone_items.iter().take(20) {
                let rank_str = it.rank.map(|r| format!("#{r} ")).unwrap_or_default();
                let title_str = it.title.trim();
                let line = if mode == "html" {
                    let safe_title = escape_html(title_str);
                    let safe_src = escape_html(&it.source_label);
                    if !it.url.trim().is_empty() && it.url.trim().starts_with("http") {
                        format!(
                            "• [{safe_src} {rank_str}] <a href=\"{}\">{safe_title}</a>",
                            escape_html(it.url.trim())
                        )
                    } else {
                        format!("• [{safe_src} {rank_str}] {safe_title}")
                    }
                } else if !it.url.trim().is_empty() {
                    format!(
                        "• [{} {rank_str}] {title_str} ({})",
                        it.source_label,
                        it.url.trim()
                    )
                } else {
                    format!("• [{} {rank_str}] {title_str}", it.source_label)
                };
                let lu16 = line.encode_utf16().count() + 1;
                if total_u16 + lu16 > FALLBACK_MAX_UTF16 {
                    break;
                }
                total_u16 += lu16;
                lines.push(line);
            }
        }
    }

    let joined = lines.join("\n");
    if mode == "html" {
        joined
    } else {
        truncate_telegram_text(&joined, FALLBACK_MAX_UTF16).into_owned()
    }
}

fn is_telegram_html_tag(tag_lower: &str) -> bool {
    matches!(
        tag_lower,
        "b" | "strong"
            | "i"
            | "em"
            | "u"
            | "ins"
            | "s"
            | "strike"
            | "del"
            | "code"
            | "pre"
            | "blockquote"
            | "tg-spoiler"
            | "a"
            | "tg-emoji"
    )
}

fn update_telegram_html_tag_stack(stack: &mut Vec<(String, String)>, line: &str) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let Some(gt_rel) = line[i + 1..].find('>') else {
            break;
        };
        let gt_idx = i + 1 + gt_rel;
        let inner = line[i + 1..gt_idx].trim();
        if !inner.is_empty() && !inner.ends_with('/') {
            if let Some(rest) = inner.strip_prefix('/') {
                let name = rest
                    .split(|c: char| c.is_whitespace() || c == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if is_telegram_html_tag(&name) {
                    if let Some(pos) = stack.iter().rposition(|(n, _)| n == &name) {
                        stack.truncate(pos);
                    }
                }
            } else {
                let name = inner
                    .split(|c: char| c.is_whitespace() || c == '/' || c == '=')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if is_telegram_html_tag(&name) {
                    stack.push((name, line[i..=gt_idx].to_string()));
                }
            }
        }
        i = gt_idx + 1;
    }
}

fn html_stack_close_suffix(stack: &[(String, String)]) -> String {
    let mut out = String::new();
    for (name, _) in stack.iter().rev() {
        out.push_str("</");
        out.push_str(name);
        out.push('>');
    }
    out
}

fn html_stack_reopen_prefix(stack: &[(String, String)]) -> String {
    let mut out = String::new();
    for (_, open_tag) in stack {
        out.push_str(open_tag);
    }
    out
}

fn truncate_html_line_safely(raw_line: &str, max_u16: usize) -> String {
    let mut cut = truncate_telegram_text(raw_line, max_u16).into_owned();
    // 若截断点落在 `<a href="...` 未闭合的尖括号内部，回退到最后一个 `<` 之前避免产生畸形 HTML 标签
    if let Some(last_lt) = cut.rfind('<') {
        if !cut[last_lt..].contains('>') {
            cut.truncate(last_lt);
        }
    }
    cut
}

/// 按换行/段落边界与富文本模式智能拆分超长日报，保证每段严格 ≤ `max_utf16`（Telegram 单条 4096 UTF-16 安全边界内，默认 3900）；
/// 在 `html` 模式下自动追踪跨行标签栈（`<blockquote>` / `<b>` / `<pre>` / `<a>` 等），跨段切分时在段尾自动闭合、下段首自动重开，彻底规避 `can't parse entities` 错误。
pub fn split_digest_text_smart_for_mode(text: &str, max_utf16: usize, parse_mode: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let cap = max_utf16.clamp(400, 4050);
    if trimmed.encode_utf16().count() <= cap {
        return vec![trimmed.to_string()];
    }
    let is_html = parse_mode.trim().eq_ignore_ascii_case("html");
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_u16 = 0usize;
    let mut open_stack: Vec<(String, String)> = Vec::new();

    for raw_line in trimmed.split('\n') {
        if !is_html {
            let line = if raw_line.encode_utf16().count() > cap {
                truncate_telegram_text(raw_line, cap).into_owned()
            } else {
                raw_line.to_string()
            };
            let line_u16 = line.encode_utf16().count();
            let sep_u16 = if cur.is_empty() { 0 } else { 1 };
            if !cur.is_empty() && cur_u16 + sep_u16 + line_u16 > cap {
                chunks.push(cur.trim().to_string());
                cur.clear();
                cur_u16 = 0;
            }
            if !cur.is_empty() {
                cur.push('\n');
                cur_u16 += 1;
            }
            cur.push_str(&line);
            cur_u16 += line_u16;
            continue;
        }

        let mut next_stack = open_stack.clone();
        update_telegram_html_tag_stack(&mut next_stack, raw_line);
        let next_close_u16 = html_stack_close_suffix(&next_stack).encode_utf16().count();
        let raw_line_u16 = raw_line.encode_utf16().count();
        let sep_u16 = if cur.is_empty() { 0 } else { 1 };

        if !cur.is_empty() && cur_u16 + sep_u16 + raw_line_u16 + next_close_u16 > cap {
            let close_now = html_stack_close_suffix(&open_stack);
            cur.push_str(&close_now);
            let flushed = cur.trim().to_string();
            if !flushed.is_empty() {
                chunks.push(flushed);
            }
            cur = html_stack_reopen_prefix(&open_stack);
            cur_u16 = cur.encode_utf16().count();
        }

        let sep_after = if cur.is_empty() || cur == html_stack_reopen_prefix(&open_stack) {
            0
        } else {
            1
        };
        let line_to_push = if cur_u16 + sep_after + raw_line_u16 + next_close_u16 > cap {
            let reserve_close = next_close_u16.max(48);
            let avail = cap.saturating_sub(cur_u16 + sep_after + reserve_close).max(64);
            let safe_line = truncate_html_line_safely(raw_line, avail);
            next_stack = open_stack.clone();
            update_telegram_html_tag_stack(&mut next_stack, &safe_line);
            safe_line
        } else {
            raw_line.to_string()
        };

        if sep_after == 1 {
            cur.push('\n');
            cur_u16 += 1;
        }
        cur_u16 += line_to_push.encode_utf16().count();
        cur.push_str(&line_to_push);
        open_stack = next_stack;
    }

    if !cur.trim().is_empty() {
        if is_html && !open_stack.is_empty() {
            cur.push_str(&html_stack_close_suffix(&open_stack));
        }
        chunks.push(cur.trim().to_string());
    }
    if chunks.len() > 5 {
        chunks.truncate(5);
    }
    chunks
}

/// 按换行/段落边界智能拆分超长日报（默认纯文本兼容测试入口）。
#[cfg(test)]
pub fn split_digest_text_smart(text: &str, max_utf16: usize) -> Vec<String> {
    split_digest_text_smart_for_mode(text, max_utf16, "plain")
}

/// 全源采集结果（含经规则/AI 排序精选的主列表 + 底部无过滤「全网大盘风向标」专区 + 告警信息）。
#[derive(Debug, Clone, Default)]
pub struct CollectSourcesOutcome {
    pub items: Vec<CollectedInfoItem>,
    pub standalone_items: Vec<CollectedInfoItem>,
    pub warnings: Vec<String>,
}

/// 采集一个信息收集员角色配置的全部来源（兼容旧签名，仅返回主列表与告警）。
#[cfg(test)]
#[allow(dead_code)]
pub async fn collect_role_sources(
    role: &AccountRoleProfile,
    settings: &AppSettings,
    storage: &Arc<Storage>,
    history_pool: &Arc<HistoryClientPool>,
    cancel: &CancellationToken,
) -> (Vec<CollectedInfoItem>, Vec<String>) {
    let out = collect_role_sources_ex(role, settings, storage, history_pool, cancel).await;
    (out.items, out.warnings)
}

/// 采集一个信息收集员角色配置的全部来源：
/// RSS / Atom + 公网网页 + 全网热榜（含独立大盘风向标去重只抓一次）+ 主动联网搜索（Google News / Bing News / Tavily / Serper）+ Telegram 源频道/源群，
/// 并支持静态词法 / 纯 AI 语义兴趣筛选 / 混合精评（`keyword` | `ai` | `hybrid`）。
pub async fn collect_role_sources_ex(
    role: &AccountRoleProfile,
    settings: &AppSettings,
    storage: &Arc<Storage>,
    history_pool: &Arc<HistoryClientPool>,
    cancel: &CancellationToken,
) -> CollectSourcesOutcome {
    let lookback_hours = role.collector_lookback_hours.clamp(1, 168);
    let cutoff_ts = chrono::Utc::now().timestamp() - i64::from(lookback_hours) * 3600;
    let max_per_source = role.collector_max_items.clamp(1, 30);

    let mut raw_items: Vec<CollectedInfoItem> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut health_outcomes: Vec<(String, String, Result<usize, String>)> = Vec::new();
    let mut raw_hotlist_by_pid: HashMap<String, Vec<CollectedInfoItem>> = HashMap::new();

    // 1 & 2. 限流并发抓取 RSS / Atom 订阅源、公网网页、全网热榜（主热榜与大盘风向标合并去重只抓一次）及主动联网搜索
    let sem = Arc::new(tokio::sync::Semaphore::new(4));
    let mut join_set: tokio::task::JoinSet<(
        String,
        String,
        Vec<CollectedInfoItem>,
        Option<String>,
        Result<usize, String>,
    )> = tokio::task::JoinSet::new();

    for raw_url in role.collector_rss_urls.iter().take(20) {
        let u = raw_url.trim().to_string();
        if u.is_empty() {
            continue;
        }
        let sem_c = Arc::clone(&sem);
        let settings_c = settings.clone();
        let cancel_c = cancel.clone();
        join_set.spawn(async move {
            let permit_res = tokio::select! {
                biased;
                _ = cancel_c.cancelled() => return (u, "rss".into(), Vec::new(), None, Ok(0)),
                p = sem_c.acquire_owned() => p,
            };
            let Ok(_permit) = permit_res else {
                return (u, "rss".into(), Vec::new(), None, Ok(0));
            };
            if cancel_c.is_cancelled() {
                return (u, "rss".into(), Vec::new(), None, Ok(0));
            }
            match crate::notify::fetch_public_url_text_bounded(&settings_c, &u, 1_500_000).await {
                Ok((final_url, xml)) => {
                    let parsed = parse_rss_or_atom_feed(&xml, &final_url, cutoff_ts, max_per_source);
                    let cnt = parsed.len();
                    let warn = if cnt == 0 {
                        Some(format!("RSS 源 {u} 在近 {lookback_hours}h 内未解析到新条目"))
                    } else {
                        None
                    };
                    (u, "rss".into(), parsed, warn, Ok(cnt))
                }
                Err(e) => {
                    let msg = e.to_string();
                    (
                        u.clone(),
                        "rss".into(),
                        Vec::new(),
                        Some(format!("RSS 源 {u} 抓取失败: {msg}")),
                        Err(msg),
                    )
                }
            }
        });
    }

    for raw_url in role.collector_web_urls.iter().take(15) {
        let u = raw_url.trim().to_string();
        if u.is_empty() {
            continue;
        }
        let sem_c = Arc::clone(&sem);
        let settings_c = settings.clone();
        let cancel_c = cancel.clone();
        join_set.spawn(async move {
            let permit_res = tokio::select! {
                biased;
                _ = cancel_c.cancelled() => return (u, "web".into(), Vec::new(), None, Ok(0)),
                p = sem_c.acquire_owned() => p,
            };
            let Ok(_permit) = permit_res else {
                return (u, "web".into(), Vec::new(), None, Ok(0));
            };
            if cancel_c.is_cancelled() {
                return (u, "web".into(), Vec::new(), None, Ok(0));
            }
            match crate::notify::fetch_public_url_text_bounded(&settings_c, &u, 1_000_000).await {
                Ok((final_url, html)) => {
                    if let Some(it) = extract_web_page_item(&html, &final_url) {
                        (u, "web".into(), vec![it], None, Ok(1))
                    } else {
                        (
                            u.clone(),
                            "web".into(),
                            Vec::new(),
                            Some(format!("网页 {u} 未提取到有效正文内容")),
                            Err("未提取到有效正文内容".into()),
                        )
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    (
                        u.clone(),
                        "web".into(),
                        Vec::new(),
                        Some(format!("网页 {u} 抓取失败: {msg}")),
                        Err(msg),
                    )
                }
            }
        });
    }

    // 2.5 全网热榜源并发抓取（合并主热榜与独立大盘风向标，同平台绝不重复请求）
    let hotlist_api_base = role.collector_hotlist_api_url.trim().to_string();
    let main_hotlist_set: HashSet<String> = role
        .collector_hotlist_platforms
        .iter()
        .take(16)
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    let standalone_pids: Vec<String> = role
        .collector_standalone_platforms
        .iter()
        .take(3)
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    let mut all_hotlist_pids: Vec<String> = Vec::new();
    let mut seen_all_pids: HashSet<String> = HashSet::new();
    for pid in role
        .collector_hotlist_platforms
        .iter()
        .take(16)
        .chain(role.collector_standalone_platforms.iter().take(3))
    {
        let clean = pid.trim().to_ascii_lowercase();
        if !clean.is_empty() && seen_all_pids.insert(clean.clone()) {
            all_hotlist_pids.push(clean);
        }
    }
    for pid in all_hotlist_pids {
        let sem_c = Arc::clone(&sem);
        let settings_c = settings.clone();
        let cancel_c = cancel.clone();
        let api_base_c = hotlist_api_base.clone();
        join_set.spawn(async move {
            let permit_res = tokio::select! {
                biased;
                _ = cancel_c.cancelled() => return (pid, "hotlist".into(), Vec::new(), None, Ok(0)),
                p = sem_c.acquire_owned() => p,
            };
            let Ok(_permit) = permit_res else {
                return (pid, "hotlist".into(), Vec::new(), None, Ok(0));
            };
            if cancel_c.is_cancelled() {
                return (pid, "hotlist".into(), Vec::new(), None, Ok(0));
            }
            let fetch_url = build_hotlist_fetch_url(&api_base_c, &pid);
            let label = hotlist_platform_display_name(&pid);
            match crate::notify::fetch_public_url_text_bounded(&settings_c, &fetch_url, 1_000_000).await {
                Ok((_, body)) => match parse_newsnow_hotlist_response(&body, &pid, 30) {
                    Ok(parsed) => {
                        let cnt = parsed.len();
                        let warn = if cnt == 0 {
                            Some(format!("热榜「{label}」({pid}) 当前返回空榜单"))
                        } else {
                            None
                        };
                        (pid, "hotlist".into(), parsed, warn, Ok(cnt))
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        (
                            pid.clone(),
                            "hotlist".into(),
                            Vec::new(),
                            Some(format!("热榜「{label}」({pid}) 解析失败: {msg}")),
                            Err(msg),
                        )
                    }
                },
                Err(e) => {
                    let msg = e.to_string();
                    (
                        pid.clone(),
                        "hotlist".into(),
                        Vec::new(),
                        Some(format!("热榜「{label}」({pid}) 抓取失败: {msg}")),
                        Err(msg),
                    )
                }
            }
        });
    }

    // 2.6 主动定时联网搜索源（Google News RSS / Bing News RSS 免 Key，或 Tavily / Serper API）
    let search_engine = role.collector_search_engine.trim().to_ascii_lowercase();
    let search_api_key = role.collector_search_api_key.trim().to_string();
    for raw_q in role.collector_search_queries.iter().take(12) {
        let q = raw_q.trim().to_string();
        if q.is_empty() {
            continue;
        }
        let sem_c = Arc::clone(&sem);
        let settings_c = settings.clone();
        let cancel_c = cancel.clone();
        let eng_c = search_engine.clone();
        let key_c = search_api_key.clone();
        join_set.spawn(async move {
            let permit_res = tokio::select! {
                biased;
                _ = cancel_c.cancelled() => return (q, "search".into(), Vec::new(), None, Ok(0)),
                p = sem_c.acquire_owned() => p,
            };
            let Ok(_permit) = permit_res else {
                return (q, "search".into(), Vec::new(), None, Ok(0));
            };
            if cancel_c.is_cancelled() {
                return (q, "search".into(), Vec::new(), None, Ok(0));
            }
            match eng_c.as_str() {
                "tavily" => {
                    if key_c.is_empty() {
                        return (
                            q.clone(),
                            "search".into(),
                            Vec::new(),
                            Some(format!("联网搜索「{q}」缺少 Tavily API Key")),
                            Err("缺少 Tavily API Key".into()),
                        );
                    }
                    let body = serde_json::json!({
                        "api_key": key_c,
                        "query": q,
                        "search_depth": "basic",
                        "topic": "news",
                        "max_results": max_per_source.min(12),
                    });
                    match crate::notify::post_public_json_bounded(
                        &settings_c,
                        "https://api.tavily.com/search",
                        &[],
                        &body,
                        20,
                        "Tavily 搜索",
                    )
                    .await
                    {
                        Ok(val) => {
                            let parsed = parse_tavily_search_response(&val, &q, max_per_source.min(12));
                            let cnt = parsed.len();
                            let warn = if cnt == 0 {
                                Some(format!("Tavily 搜索「{q}」未返回结果"))
                            } else {
                                None
                            };
                            (q, "search".into(), parsed, warn, Ok(cnt))
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            (
                                q.clone(),
                                "search".into(),
                                Vec::new(),
                                Some(format!("Tavily 搜索「{q}」失败: {msg}")),
                                Err(msg),
                            )
                        }
                    }
                }
                "serper" => {
                    if key_c.is_empty() {
                        return (
                            q.clone(),
                            "search".into(),
                            Vec::new(),
                            Some(format!("联网搜索「{q}」缺少 Serper API Key")),
                            Err("缺少 Serper API Key".into()),
                        );
                    }
                    let body = serde_json::json!({
                        "q": q,
                        "num": max_per_source.min(12),
                        "hl": "zh-cn",
                    });
                    match crate::notify::post_public_json_bounded(
                        &settings_c,
                        "https://google.serper.dev/news",
                        &[("X-API-KEY", key_c.as_str())],
                        &body,
                        20,
                        "Serper 新闻搜索",
                    )
                    .await
                    {
                        Ok(val) => {
                            let parsed = parse_serper_search_response(&val, &q, max_per_source.min(12));
                            let cnt = parsed.len();
                            let warn = if cnt == 0 {
                                Some(format!("Serper 搜索「{q}」未返回结果"))
                            } else {
                                None
                            };
                            (q, "search".into(), parsed, warn, Ok(cnt))
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            (
                                q.clone(),
                                "search".into(),
                                Vec::new(),
                                Some(format!("Serper 搜索「{q}」失败: {msg}")),
                                Err(msg),
                            )
                        }
                    }
                }
                _ => {
                    let rss_url = build_web_search_rss_url(&eng_c, &q);
                    let eng_label = if eng_c == "bing_news" {
                        "Bing新闻"
                    } else {
                        "Google新闻"
                    };
                    match crate::notify::fetch_public_url_text_bounded(&settings_c, &rss_url, 1_500_000).await {
                        Ok((final_url, xml)) => {
                            let mut parsed = parse_rss_or_atom_feed(
                                &xml,
                                &final_url,
                                cutoff_ts,
                                max_per_source.min(12),
                            );
                            let short_q: String = q.chars().take(24).collect();
                            for it in &mut parsed {
                                it.source_kind = "search".to_string();
                                it.source_label = format!("{eng_label} · {short_q}");
                            }
                            let cnt = parsed.len();
                            let warn = if cnt == 0 {
                                Some(format!("{eng_label} 检索「{q}」近 {lookback_hours}h 无结果"))
                            } else {
                                None
                            };
                            (q, "search".into(), parsed, warn, Ok(cnt))
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            (
                                q.clone(),
                                "search".into(),
                                Vec::new(),
                                Some(format!("{eng_label} 检索「{q}」失败: {msg}")),
                                Err(msg),
                            )
                        }
                    }
                }
            }
        });
    }

    while let Some(res) = join_set.join_next().await {
        if let Ok((src_key, src_kind, items_part, warn_opt, health_res)) = res {
            if src_kind == "hotlist" {
                let key_lower = src_key.to_ascii_lowercase();
                if main_hotlist_set.contains(&key_lower) {
                    raw_items.extend(items_part.clone());
                }
                raw_hotlist_by_pid.insert(key_lower, items_part);
            } else {
                raw_items.extend(items_part);
            }
            if let Some(w) = warn_opt {
                warnings.push(w);
            }
            health_outcomes.push((src_key, src_kind, health_res));
        }
    }

    // 组装底部「🌍 全网大盘风向标」（按配置顺序提取各平台前 N 条，不受任何关键词/AI 过滤）
    let standalone_top_n = role.collector_standalone_top_n.clamp(1, 10);
    let mut standalone_items: Vec<CollectedInfoItem> = Vec::new();
    for pid in &standalone_pids {
        if let Some(list) = raw_hotlist_by_pid.get(pid) {
            for raw_it in list.iter().take(standalone_top_n) {
                let mut st_it = raw_it.clone();
                st_it.is_standalone = true;
                st_it.is_top_rank = st_it.rank.is_some_and(|r| r >= 1 && r <= 3);
                standalone_items.push(st_it);
            }
        }
    }

    // 3. 抓取 Telegram 源频道 / 源群最新帖子
    let tg_sources: Vec<String> = role
        .collector_tg_channels
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(15)
        .collect();
    if !tg_sources.is_empty() && !cancel.is_cancelled() {
        let all_accs = storage.list_accounts().unwrap_or_default();
        let (candidate_ids, _, _) = resolve_role_healthy_account_ids_with_standby(role, &all_accs);
        let reader_acc = candidate_ids.iter().find_map(|aid| {
            all_accs
                .iter()
                .find(|a| a.id == *aid && !matches!(a.status.as_str(), "登录失效" | "疑似冻结"))
                .cloned()
        });
        match reader_acc {
            None => warnings.push("未找到健康可用账号以读取 Telegram 源频道/源群".to_string()),
            Some(acc) => match history_pool.acquire_task_session(&acc, settings).await {
                Err(e) => warnings.push(format!("连接 Telegram 读取账号失败: {e}")),
                Ok(lease) => {
                    let cached_groups = storage
                        .get_joined_groups_cache(&acc.id)
                        .ok()
                        .flatten()
                        .map(|(_, _, _, gs)| gs)
                        .unwrap_or_default();
                    let mut dialog_map_opt: Option<
                        HashMap<i64, (crate::models::JoinedGroupInfo, PeerRef)>,
                    > = None;

                    for src in tg_sources {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let mut resolved: Option<(String, PeerRef, String)> = None;
                        if let Some(gid) = super::parse_invite_group_id(&src) {
                            let alt_bot_gid = if gid > 0 {
                                gid.checked_add(1_000_000_000_000i64).and_then(|v| v.checked_neg())
                            } else {
                                None
                            };
                            if let Some(g) = cached_groups
                                .iter()
                                .find(|x| x.id == gid || alt_bot_gid.is_some_and(|b| x.id == b))
                            {
                                if let Some(pref) = peer_ref_from_parts(g.id, g.access_hash) {
                                    resolved = Some((g.title.clone(), pref, g.username.clone()));
                                }
                            }
                            if resolved.is_none() {
                                if dialog_map_opt.is_none() {
                                    dialog_map_opt = load_dialog_map(lease.client(), cancel).await.ok();
                                }
                                if let Some(dm) = dialog_map_opt.as_ref() {
                                    if let Some((g_info, pref)) = dm
                                        .get(&gid)
                                        .or_else(|| alt_bot_gid.and_then(|b| dm.get(&b)))
                                    {
                                        resolved = Some((
                                            g_info.title.clone(),
                                            *pref,
                                            g_info.username.clone(),
                                        ));
                                    }
                                }
                            }
                        } else if let Some(uname) = clean_channel_username(&src) {
                            let res = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break,
                                r = tokio::time::timeout(
                                    Duration::from_secs(12),
                                    lease.client().resolve_username(&uname),
                                ) => r,
                            };
                            match res {
                                Ok(Ok(Some(peer))) => match &peer {
                                    Peer::Channel(ch) => {
                                        let title = ch.title().to_string();
                                        let pref_opt = tokio::select! {
                                            biased;
                                            _ = cancel.cancelled() => None,
                                            r = tokio::time::timeout(Duration::from_secs(10), peer.to_ref()) => {
                                                r.ok().and_then(|inner| inner.ok()).flatten()
                                            }
                                        };
                                        if let Some(pref) = pref_opt {
                                            resolved = Some((title, pref, uname.clone()));
                                        }
                                    }
                                    Peer::Group(g) => {
                                        let title = g.title().unwrap_or(&uname).to_string();
                                        let pref_opt = tokio::select! {
                                            biased;
                                            _ = cancel.cancelled() => None,
                                            r = tokio::time::timeout(Duration::from_secs(10), peer.to_ref()) => {
                                                r.ok().and_then(|inner| inner.ok()).flatten()
                                            }
                                        };
                                        if let Some(pref) = pref_opt {
                                            resolved = Some((title, pref, uname.clone()));
                                        }
                                    }
                                    _ => warnings.push(format!("Telegram 来源 {src} 不是群组或频道")),
                                },
                                Ok(Ok(None)) => warnings.push(format!("未找到 Telegram 公开频道 {src}")),
                                Ok(Err(e)) => {
                                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                        lease.invalidate().await;
                                        warnings.push(format!("账号连接异常，中止读取其余频道: {}", safe_invocation_error(&e)));
                                        break;
                                    }
                                    warnings.push(format!("解析频道 {src} 失败: {}", safe_invocation_error(&e)));
                                }
                                Err(_) => warnings.push(format!("解析频道 {src} 超时")),
                            }
                        } else {
                            warnings.push(format!("Telegram 来源格式无效: {src}"));
                        }

                        let Some((ch_title, peer_ref, ch_uname)) = resolved else {
                            health_outcomes.push((
                                src.clone(),
                                "telegram".into(),
                                Err("未能解析目标频道/群组".into()),
                            ));
                            continue;
                        };
                        let mut miter = lease.client().iter_messages(peer_ref).limit(20);
                        let mut fetched_cnt = 0usize;
                        let mut tg_err: Option<String> = None;
                        loop {
                            if cancel.is_cancelled() || fetched_cnt >= max_per_source {
                                break;
                            }
                            let next = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break,
                                r = tokio::time::timeout(Duration::from_secs(12), miter.next()) => r,
                            };
                            let msg = match next {
                                Ok(Ok(Some(m))) => m,
                                Ok(Ok(None)) => break,
                                Ok(Err(e)) => {
                                    let em = safe_invocation_error(&e);
                                    warnings.push(format!("读取频道「{ch_title}」消息失败: {em}"));
                                    tg_err = Some(em);
                                    break;
                                }
                                Err(_) => {
                                    warnings.push(format!("读取频道「{ch_title}」消息超时"));
                                    tg_err = Some("读取消息超时".into());
                                    break;
                                }
                            };
                            let ts = msg.date().as_second();
                            if ts < cutoff_ts {
                                break;
                            }
                            let text = msg.text().trim();
                            if text.chars().count() < 8 {
                                continue;
                            }
                            let first_line: String = text
                                .lines()
                                .map(str::trim)
                                .find(|l| !l.is_empty())
                                .unwrap_or(text)
                                .chars()
                                .take(120)
                                .collect();
                            let url = if !ch_uname.is_empty() {
                                format!("https://t.me/{ch_uname}/{}", msg.id())
                            } else {
                                String::new()
                            };
                            raw_items.push(CollectedInfoItem {
                                source_kind: "telegram".to_string(),
                                source_label: if ch_title.is_empty() {
                                    src.clone()
                                } else {
                                    ch_title.clone()
                                },
                                title: first_line,
                                summary: text.chars().take(480).collect(),
                                url,
                                published_at: chrono::DateTime::from_timestamp(ts, 0)
                                    .map(|dt| {
                                        dt.with_timezone(&Local)
                                            .format("%Y-%m-%d %H:%M")
                                            .to_string()
                                    })
                                    .unwrap_or_default(),
                                published_ts: ts,
                                ..Default::default()
                            });
                            fetched_cnt += 1;
                        }
                        if let Some(em) = tg_err {
                            health_outcomes.push((src.clone(), "telegram".into(), Err(em)));
                        } else {
                            health_outcomes.push((src.clone(), "telegram".into(), Ok(fetched_cnt)));
                        }
                    }
                }
            },
        }
    }

    if !role.id.trim().is_empty() && !health_outcomes.is_empty() && !cancel.is_cancelled() {
        let _ = storage.record_role_source_health_batch(&role.id, &health_outcomes);
    }

    let today = Local::now().format("%Y-%m-%d").to_string();
    let daily_history: HashMap<String, (usize, Option<usize>)> = if !role.id.trim().is_empty() {
        storage
            .get_role_daily_pool_entries(&role.id, &today)
            .into_iter()
            .map(|e| (e.fingerprint, (e.appearances, e.best_rank)))
            .collect()
    } else {
        HashMap::new()
    };

    let filter_method = role.collector_filter_method.trim().to_ascii_lowercase();
    let ai_interests = role.collector_ai_interests.trim();
    let min_ai_score = role.collector_ai_min_score.clamp(0.0, 1.0);
    let max_final = role.collector_max_items.clamp(1, 50);

    let final_items = if matches!(filter_method.as_str(), "ai" | "hybrid")
        && !ai_interests.is_empty()
        && !cancel.is_cancelled()
    {
        let skip_pos_kw = filter_method == "ai";
        let candidate_cap = if skip_pos_kw { 90 } else { 60 };
        let mut candidates = rank_and_filter_collected_items_ex(
            raw_items,
            role,
            &daily_history,
            skip_pos_kw,
            candidate_cap,
        );
        if candidates.is_empty() {
            candidates
        } else {
            match crate::notify::score_collected_items_with_ai(
                settings,
                ai_interests,
                min_ai_score,
                &candidates,
            )
            .await
            {
                Ok(scores) => {
                    let score_map: HashMap<usize, crate::notify::AiFilterScore> =
                        scores.into_iter().map(|s| (s.idx, s)).collect();
                    let mut kept: Vec<CollectedInfoItem> = Vec::new();
                    for (idx, mut it) in candidates.into_iter().enumerate() {
                        if let Some(sc) = score_map.get(&idx) {
                            if sc.score >= min_ai_score {
                                it.ai_relevance_score = Some(sc.score);
                                it.ai_reason = sc.reason.clone();
                                if it.topic_group.is_empty() && !sc.topic.is_empty() {
                                    it.topic_group = sc.topic.clone();
                                }
                                it.hot_score =
                                    ((it.hot_score * 0.55 + sc.score * 100.0 * 0.45) * 10.0).round()
                                        / 10.0;
                                kept.push(it);
                            }
                        }
                    }
                    kept.sort_by(|a, b| {
                        b.hot_score
                            .partial_cmp(&a.hot_score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then_with(|| {
                                b.ai_relevance_score
                                    .unwrap_or(0.0)
                                    .partial_cmp(&a.ai_relevance_score.unwrap_or(0.0))
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            })
                            .then_with(|| b.published_ts.cmp(&a.published_ts))
                    });
                    kept.truncate(max_final);
                    kept
                }
                Err(e) => {
                    warnings.push(format!("AI 语义兴趣筛选暂不可用，已回退常规热度排序: {e}"));
                    candidates.truncate(max_final);
                    candidates
                }
            }
        }
    } else {
        rank_and_filter_collected_items(raw_items, role, &daily_history)
    };

    CollectSourcesOutcome {
        items: final_items,
        standalone_items,
        warnings,
    }
}

/// 根据采集到的素材合成最终可发布的日报正文（兼容旧签名）。
#[cfg(test)]
#[allow(dead_code)]
pub async fn compose_role_digest_text(
    role: &AccountRoleProfile,
    settings: &AppSettings,
    items: &[CollectedInfoItem],
) -> (String, bool, Option<String>) {
    compose_role_digest_text_ex(role, settings, items, &[]).await
}

/// 根据采集到的主精选素材与独立大盘风向标合成最终可发布的日报正文：
/// 优先 AI 整理（支持 4 种 TrendRadar 研判风格与排名演化信号），失败或未启用 AI 时平滑回退为双维度结构化模板。
pub async fn compose_role_digest_text_ex(
    role: &AccountRoleProfile,
    settings: &AppSettings,
    items: &[CollectedInfoItem],
    standalone_items: &[CollectedInfoItem],
) -> (String, bool, Option<String>) {
    let today = Local::now().format("%Y-%m-%d").to_string();
    let time_now = Local::now().format("%H:%M").to_string();
    let rendered_header = role
        .collector_header_title
        .trim()
        .replace("{{date}}", &today)
        .replace("{{time}}", &time_now);

    if role.collector_use_ai
        && settings.translate_enabled
        && !settings.translate_provider.trim().eq_ignore_ascii_case("deepl")
    {
        match crate::notify::generate_role_daily_digest(
            settings,
            &role.persona_prompt,
            &role.collector_digest_prompt,
            &rendered_header,
            &role.collector_parse_mode,
            &role.collector_ai_analysis_mode,
            items,
            standalone_items,
        )
        .await
        {
            Ok(text) => return (text, true, None),
            Err(e) => {
                let fallback = format_fallback_digest_text_ex(
                    &rendered_header,
                    &role.collector_parse_mode,
                    &role.collector_display_mode,
                    role.collector_show_new_section,
                    items,
                    standalone_items,
                );
                return (fallback, false, Some(format!("AI 整理失败已自动改用模板直发: {e}")));
            }
        }
    }

    let fallback = format_fallback_digest_text_ex(
        &rendered_header,
        &role.collector_parse_mode,
        &role.collector_display_mode,
        role.collector_show_new_section,
        items,
        standalone_items,
    );
    (fallback, false, None)
}

/// 纯函数：基于历史情报归档记录计算近 `days` 日的话题走势序列、生命周期状态与高发平台分布。
pub fn compute_intel_topic_trend(
    entries: &[crate::models::RoleIntelArchiveEntry],
    days: u32,
) -> serde_json::Value {
    let span = days.clamp(1, 30) as i64;
    let today = Local::now().date_naive();
    let mut bucket_order: Vec<String> = Vec::with_capacity(span as usize);
    let mut by_date: HashMap<String, (usize, Option<usize>, f64, f64)> = HashMap::new();
    for i in (0..span).rev() {
        let d = (today - chrono::Duration::days(i)).format("%Y-%m-%d").to_string();
        by_date.insert(d.clone(), (0, None, 0.0, 0.0));
        bucket_order.push(d);
    }

    let mut platform_counts: HashMap<String, usize> = HashMap::new();
    let mut topic_counts: HashMap<String, usize> = HashMap::new();
    let mut overall_best_rank: Option<usize> = None;

    for e in entries {
        if let Some((cnt, br, sum_sc, max_sc)) = by_date.get_mut(&e.date) {
            *cnt += 1;
            if let Some(r) = e.best_rank {
                *br = Some(match *br {
                    Some(old) => old.min(r),
                    None => r,
                });
            }
            *sum_sc += e.hot_score;
            if e.hot_score > *max_sc {
                *max_sc = e.hot_score;
            }
        }
        if let Some(r) = e.best_rank {
            overall_best_rank = Some(match overall_best_rank {
                Some(old) => old.min(r),
                None => r,
            });
        }
        if !e.source_label.trim().is_empty() {
            *platform_counts.entry(e.source_label.trim().to_string()).or_insert(0) += 1;
        }
        if !e.topic_group.trim().is_empty() {
            *topic_counts.entry(e.topic_group.trim().to_string()).or_insert(0) += 1;
        }
    }

    let mut daily_series = Vec::with_capacity(bucket_order.len());
    let mut active_days = 0usize;
    let mut peak_date = String::new();
    let mut peak_count = 0usize;
    for d in &bucket_order {
        let (cnt, br, sum_sc, max_sc) = by_date.get(d).copied().unwrap_or((0, None, 0.0, 0.0));
        if cnt > 0 {
            active_days += 1;
            if cnt >= peak_count {
                peak_count = cnt;
                peak_date = d.clone();
            }
        }
        let avg_score = if cnt > 0 {
            ((sum_sc / cnt as f64) * 10.0).round() / 10.0
        } else {
            0.0
        };
        daily_series.push(serde_json::json!({
            "date": d,
            "short_date": &d[5..],
            "count": cnt,
            "best_rank": br,
            "avg_score": avg_score,
            "max_score": (max_sc * 10.0).round() / 10.0,
        }));
    }

    let recent_len = (bucket_order.len() / 3).clamp(1, 3);
    let split_idx = bucket_order.len().saturating_sub(recent_len);
    let recent_sum: usize = bucket_order[split_idx..]
        .iter()
        .map(|d| by_date.get(d).map(|v| v.0).unwrap_or(0))
        .sum();
    let earlier_days = split_idx.max(1);
    let earlier_sum: usize = bucket_order[..split_idx]
        .iter()
        .map(|d| by_date.get(d).map(|v| v.0).unwrap_or(0))
        .sum();
    let recent_avg = recent_sum as f64 / recent_len as f64;
    let earlier_avg = earlier_sum as f64 / earlier_days as f64;

    let lifecycle = if entries.is_empty() {
        "暂无数据"
    } else if active_days == 1 && recent_sum == entries.len() {
        "突发新热点"
    } else if recent_sum >= 2 && recent_avg >= (earlier_avg * 1.5).max(0.8) {
        "爆发上升"
    } else if active_days >= 3 && recent_avg >= earlier_avg * 0.7 {
        "持续发酵"
    } else if earlier_sum > 0 && recent_avg < earlier_avg * 0.5 {
        "热度回落"
    } else if entries.len() >= 3 {
        "高热趋稳"
    } else {
        "偶发提及"
    };

    let mut top_platforms: Vec<(String, usize)> = platform_counts.into_iter().collect();
    top_platforms.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_platforms.truncate(6);

    let mut top_topics: Vec<(String, usize)> = topic_counts.into_iter().collect();
    top_topics.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_topics.truncate(6);

    let summary_text = if entries.is_empty() {
        format!("近 {days} 日暂无匹配归档情报")
    } else {
        let rank_desc = overall_best_rank
            .map(|r| format!("，最高曾登顶热榜 #{r}"))
            .unwrap_or_default();
        let peak_desc = if !peak_date.is_empty() {
            format!("，峰值日 {peak_date}（{peak_count} 条）")
        } else {
            String::new()
        };
        format!(
            "近 {days} 日共归档 {} 条相关情报，覆盖 {active_days} 天，当前趋势「{lifecycle}」{peak_desc}{rank_desc}",
            entries.len()
        )
    };

    serde_json::json!({
        "days": days.clamp(1, 30),
        "total_entries": entries.len(),
        "active_days": active_days,
        "lifecycle": lifecycle,
        "peak_date": peak_date,
        "peak_count": peak_count,
        "best_rank": overall_best_rank,
        "summary_text": summary_text,
        "daily_series": daily_series,
        "top_platforms": top_platforms
            .into_iter()
            .map(|(label, count)| serde_json::json!({ "label": label, "count": count }))
            .collect::<Vec<_>>(),
        "top_topics": top_topics
            .into_iter()
            .map(|(topic, count)| serde_json::json!({ "topic": topic, "count": count }))
            .collect::<Vec<_>>(),
    })
}

/// 当未启用 AI 时，为历史情报归档专题周报生成结构化纯文本/HTML 降级汇总报告。
pub fn format_fallback_intel_report(
    topic_query: &str,
    days: u32,
    parse_mode: &str,
    trend: &serde_json::Value,
    entries: &[crate::models::RoleIntelArchiveEntry],
) -> String {
    let is_html = parse_mode.trim().eq_ignore_ascii_case("html");
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let heading = if topic_query.trim().is_empty() {
        format!("📊 近 {days} 日历史情报专题复盘")
    } else {
        format!("📊 「{}」近 {days} 日专题情报周报", topic_query.trim())
    };
    let summary_line = trend
        .get("summary_text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mut lines = Vec::new();
    lines.push(if is_html {
        format!("<b>{}</b>", esc(&heading))
    } else {
        heading
    });
    if !summary_line.is_empty() {
        lines.push(if is_html {
            format!("<i>{}</i>", esc(summary_line))
        } else {
            format!("🧭 {summary_line}")
        });
    }
    lines.push(String::new());
    for (idx, e) in entries.iter().take(25).enumerate() {
        let rank_tag = e.best_rank.map(|r| format!("🔥#{r} ")).unwrap_or_default();
        let topic_tag = if e.topic_group.is_empty() {
            String::new()
        } else {
            format!("[{}] ", e.topic_group)
        };
        if is_html {
            let safe_t = esc(&e.title);
            let line = if e.url.starts_with("http") {
                format!(
                    "{}. [{}] {rank_tag}{topic_tag}<a href=\"{}\">{safe_t}</a> ({})",
                    idx + 1,
                    esc(&e.date),
                    esc(&e.url),
                    esc(&e.source_label)
                )
            } else {
                format!(
                    "{}. [{}] {rank_tag}{topic_tag}<b>{safe_t}</b> ({})",
                    idx + 1,
                    esc(&e.date),
                    esc(&e.source_label)
                )
            };
            lines.push(line);
        } else {
            lines.push(format!(
                "{}. [{}] {rank_tag}{topic_tag}{} ({})",
                idx + 1,
                e.date,
                e.title,
                e.source_label
            ));
            if !e.url.trim().is_empty() {
                lines.push(format!("   🔗 {}", e.url.trim()));
            }
        }
    }
    truncate_telegram_text(&lines.join("\n"), 3800).into_owned()
}

// ============================================================================
// 3. 统一启动入口（手动立即执行 & 每日自动调度共用）
// ============================================================================

/// 判断同一角色是否已有正在运行的任务，防止并发重入。
pub fn is_role_task_running(storage: &Storage, role_id: &str) -> bool {
    let Ok(tasks) = storage.list_tasks(None) else {
        return false;
    };
    tasks.into_iter().any(|t| {
        matches!(t.status.as_str(), "执行中" | "等待中" | "正在停止")
            && t.config
                .get("role_id")
                .and_then(|v| v.as_str())
                .is_some_and(|rid| rid == role_id)
    })
}

/// 纯函数：解析角色本次执行的健康账号集合；若主绑定账号全部掉线/冻结且配置了热备标签池（`standby_tag` 或 `invite_standby_tag`），
/// 自动从热备标签池挑选最多 3 个健康账号无缝顶替执行（优先未受限的「可用」账号）。
pub fn resolve_role_healthy_account_ids_with_standby(
    role: &AccountRoleProfile,
    all_accounts: &[AccountRecord],
) -> (Vec<String>, bool, String) {
    let primary: Vec<String> = dedup_account_ids_ordered(&role.account_ids)
        .into_iter()
        .filter(|aid| {
            all_accounts
                .iter()
                .find(|a| a.id == *aid)
                .is_some_and(|a| !matches!(a.status.as_str(), "登录失效" | "疑似冻结"))
        })
        .collect();
    if !primary.is_empty() {
        return (primary, false, String::new());
    }
    let effective_standby = if !role.standby_tag.trim().is_empty() {
        role.standby_tag.trim().trim_start_matches('#').trim()
    } else {
        role.invite_standby_tag.trim().trim_start_matches('#').trim()
    };
    if effective_standby.is_empty() {
        return (Vec::new(), false, String::new());
    }
    let mut candidates: Vec<&AccountRecord> = all_accounts
        .iter()
        .filter(|a| {
            !matches!(a.status.as_str(), "登录失效" | "疑似冻结")
                && a.tags.iter().any(|t| {
                    t.trim()
                        .trim_start_matches('#')
                        .trim()
                        .eq_ignore_ascii_case(effective_standby)
                })
        })
        .collect();
    candidates.sort_by_key(|a| {
        (
            crate::models::is_restricted_account_status(&a.restriction_status),
            a.status != "可用",
        )
    });
    let picked: Vec<String> = candidates.into_iter().take(3).map(|a| a.id.clone()).collect();
    let used = !picked.is_empty();
    (picked, used, effective_standby.to_string())
}

/// 纯函数：解析角色 Worker（`run_role_engage` / `run_role_digest`）实际使用的健康执行账号列表：
/// 1. 优先沿用启动阶段传入的 `cfg_account_ids`（包含已自动顶替接管的热备号）；
/// 2. 若为空或均已掉线/冻结（如断点恢复后原号下线），实时回退调用 `resolve_role_healthy_account_ids_with_standby` 尝试热备自愈。
pub fn resolve_role_worker_accounts(
    role: &AccountRoleProfile,
    cfg_account_ids: &[String],
    all_accounts: &[AccountRecord],
) -> Vec<AccountRecord> {
    let preferred = if !cfg_account_ids.is_empty() {
        cfg_account_ids
    } else {
        &role.account_ids
    };
    let acc_map: HashMap<&str, &AccountRecord> =
        all_accounts.iter().map(|a| (a.id.as_str(), a)).collect();
    let primary: Vec<AccountRecord> = dedup_account_ids_ordered(preferred)
        .into_iter()
        .filter_map(|id| acc_map.get(id.as_str()).copied().cloned())
        .filter(|a| !matches!(a.status.as_str(), "登录失效" | "疑似冻结"))
        .collect();
    if !primary.is_empty() {
        return primary;
    }
    let (standby_ids, _, _) = resolve_role_healthy_account_ids_with_standby(role, all_accounts);
    standby_ids
        .into_iter()
        .filter_map(|id| acc_map.get(id.as_str()).copied().cloned())
        .collect()
}

/// 统一启动一个账号角色任务（`inviter` -> `InviteGroup`；`engager` -> `RoleEngage`；`collector` -> `RoleDigest`）。
pub fn start_account_role_task(
    storage: &Storage,
    tasks: &Arc<TaskManager>,
    role: &AccountRoleProfile,
    trigger: &str,
    slot_key: Option<&str>,
) -> AppResult<TaskRecord> {
    start_account_role_task_with_options(storage, tasks, role, trigger, slot_key, None, None, None)
}

/// 统一启动账号角色任务（支持由信息收集员接力传入 `seed_context` 供气氛活跃员围绕早报内容暖场）。
pub fn start_account_role_task_with_seed(
    storage: &Storage,
    tasks: &Arc<TaskManager>,
    role: &AccountRoleProfile,
    trigger: &str,
    slot_key: Option<&str>,
    seed_context: Option<String>,
) -> AppResult<TaskRecord> {
    start_account_role_task_with_options(
        storage,
        tasks,
        role,
        trigger,
        slot_key,
        seed_context,
        None,
        None,
    )
}

/// 统一启动账号角色任务（完整参数入口：支持接力上下文 `seed_context` 及按定时槽位覆盖 `report_mode` / `ai_analysis_mode`）。
#[allow(clippy::too_many_arguments)]
pub fn start_account_role_task_with_options(
    storage: &Storage,
    tasks: &Arc<TaskManager>,
    role: &AccountRoleProfile,
    trigger: &str,
    slot_key: Option<&str>,
    seed_context: Option<String>,
    report_mode_override: Option<String>,
    ai_analysis_mode_override: Option<String>,
) -> AppResult<TaskRecord> {
    if is_role_task_running(storage, &role.id) {
        return Err(AppError::bad_request(format!(
            "角色「{}」当前已有运行中的任务，请等待完成后再触发",
            role.name
        )));
    }
    let all_accounts = storage.list_accounts()?;
    let (healthy_ids, used_standby, standby_label) =
        resolve_role_healthy_account_ids_with_standby(role, &all_accounts);
    if healthy_ids.is_empty() {
        return Err(AppError::bad_request(format!(
            "角色「{}」绑定的账号及热备池均无可用健康号，请先检查账号状态",
            role.name
        )));
    }
    if used_standby {
        let note = format!(
            "角色「{}」主绑定账号均不可用，已自动从热备池 #{} 拉起 {} 个健康替补号接管执行",
            role.name,
            standby_label,
            healthy_ids.len()
        );
        tasks.append_log("-", "角色热备自愈接管", "告警", &note);
        tasks.notify_alert(
            "account_error",
            format!("角色热备接管 · {}", role.name),
            note,
        );
    }

    let prefix = if trigger == "schedule" {
        "[定时角色]"
    } else if trigger == "collector_chain" {
        "[早报联动]"
    } else {
        "[角色执行]"
    };

    let mut next_invite_cursor: Option<usize> = None;

    let task = match role.role_type.as_str() {
        "inviter" => {
            let (group_link, group_links, group_label_note) =
                if !role.invite_group_link.trim().is_empty() {
                    (
                        role.invite_group_link.trim().to_string(),
                        Vec::new(),
                        String::new(),
                    )
                } else if !role.target_groups.is_empty() {
                    if role.invite_multi_group_mode.eq_ignore_ascii_case("spread")
                        && role.target_groups.len() > 1
                    {
                        let mut seen_g = HashSet::new();
                        let mut glinks = Vec::new();
                        for tg in &role.target_groups {
                            let s = tg.group_id.to_string();
                            if seen_g.insert(s.clone()) {
                                glinks.push(s);
                            }
                        }
                        let primary = glinks.first().cloned().unwrap_or_default();
                        let note = format!(" · 多群均分({}群)", glinks.len());
                        (primary, glinks, note)
                    } else {
                        let pick_idx = if role.invite_multi_group_mode.eq_ignore_ascii_case("first")
                            || role.target_groups.len() == 1
                        {
                            0
                        } else {
                            let cur = role.invite_group_cursor % role.target_groups.len();
                            next_invite_cursor = Some((cur + 1) % role.target_groups.len());
                            cur
                        };
                        let picked = &role.target_groups[pick_idx];
                        let note = if role.target_groups.len() > 1 {
                            format!(" · {}", picked.group_title)
                        } else {
                            String::new()
                        };
                        (picked.group_id.to_string(), Vec::new(), note)
                    }
                } else {
                    return Err(AppError::bad_request(
                        "拉群专员缺少目标群组，请先选择负责群组或填写目标群链接",
                    ));
                };

            let already_invited: HashSet<String> = if role.invite_skip_already_invited {
                let mut set = HashSet::new();
                if group_links.len() > 1 {
                    for gl in &group_links {
                        if let Ok(s) = storage.get_role_invite_ledger_set(&role.id, gl) {
                            set.extend(s);
                        }
                    }
                } else if let Ok(s) = storage.get_role_invite_ledger_set(&role.id, &group_link) {
                    set = s;
                }
                set
            } else {
                HashSet::new()
            };
            let allowed_statuses: HashSet<String> = role
                .invite_lead_statuses
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();

            let mut targets: Vec<String> = Vec::new();
            let mut seen_u = HashSet::new();
            let mut skipped_already = 0usize;
            for raw in &role.invite_targets {
                if let Some(parsed) = parse_invite_target_entry(raw) {
                    let ledger_token = parsed.role_ledger_token();
                    if already_invited.contains(&ledger_token) {
                        skipped_already += 1;
                        continue;
                    }
                    if seen_u.insert(parsed.canonical_key()) {
                        targets.push(serialize_invite_target_entry(&parsed));
                        if targets.len() >= 1000 {
                            break;
                        }
                    }
                }
            }
            let lead_tag = role.invite_lead_tag.trim().trim_start_matches('#').trim();
            if !lead_tag.is_empty() && targets.len() < 1000 {
                // 修复历史参数位错乱：list_leads(tag, status, q, limit)
                if let Ok(leads) = storage.list_leads(Some(lead_tag), None, None, 1000) {
                    for lead in leads {
                        let st_lower = lead.status.trim().to_ascii_lowercase();
                        if !allowed_statuses.is_empty() {
                            if !allowed_statuses.contains(&st_lower) {
                                continue;
                            }
                        } else if st_lower == "ignored" {
                            continue;
                        }
                        if lead.user_id > 0
                            && storage.dedup_is_blacklisted(lead.user_id).unwrap_or(false)
                        {
                            continue;
                        }
                        let uid_token = if lead.user_id > 0 {
                            Some(lead.user_id.to_string())
                        } else {
                            None
                        };
                        let candidate = if let Some(u) = extract_clean_username(&lead.username) {
                            let u_key = u.to_ascii_lowercase();
                            Some((format!("u:{u_key}"), u_key, format!("@{u}")))
                        } else if !lead.phone.trim().is_empty() {
                            if let Ok(p) = normalize_e164_phone_with_default_cc(&lead.phone, "") {
                                let p_key = p.to_ascii_lowercase();
                                Some((format!("p:{p}"), p_key, p))
                            } else {
                                uid_token.as_ref().map(|uid_s| {
                                    (format!("id:{uid_s}"), uid_s.clone(), uid_s.clone())
                                })
                            }
                        } else {
                            uid_token
                                .as_ref()
                                .map(|uid_s| (format!("id:{uid_s}"), uid_s.clone(), uid_s.clone()))
                        };
                        let Some((dedup_key, ledger_token, serialized)) = candidate else {
                            continue;
                        };
                        if already_invited.contains(&ledger_token)
                            || uid_token
                                .as_ref()
                                .is_some_and(|uid_s| already_invited.contains(uid_s))
                        {
                            skipped_already += 1;
                            continue;
                        }
                        if seen_u.insert(dedup_key) {
                            targets.push(serialized);
                            if targets.len() >= 1000 {
                                break;
                            }
                        }
                    }
                }
            }
            if targets.is_empty() {
                let hint = if skipped_already > 0 {
                    format!(
                        "目标名单中 {skipped_already} 人均在近 30 天内已尝试拉入此群（已自动跳过防重拉；如需重新尝试可点击「清空已拉记录」）"
                    )
                } else {
                    "拉群专员暂无可邀请的有效目标（请填写 @用户名/+手机号/TG UID 或关联对应 CRM 线索标签）"
                        .to_string()
                };
                return Err(AppError::bad_request(hint));
            }
            let total = targets.len();
            let effective_inv_standby = if !role.invite_standby_tag.trim().is_empty() {
                role.invite_standby_tag.trim().to_string()
            } else {
                role.standby_tag.trim().to_string()
            };
            let cfg = InviteGroupTaskConfig {
                account_ids: healthy_ids,
                group_link,
                group_links,
                targets,
                interval: role.invite_interval_secs.clamp(5, 3600),
                interval_max: None,
                daily_limit_per_account: role.invite_daily_limit.min(200),
                standby_tag: effective_inv_standby,
                cleanup_imported_contacts: true,
                fallback_dm_text: role.invite_fallback_dm_text.trim().to_string(),
            };
            let mut cfg_val = serde_json::to_value(cfg)
                .map_err(|e| AppError::internal(format!("序列化拉群角色配置失败: {e}")))?;
            if let Some(obj) = cfg_val.as_object_mut() {
                obj.insert("role_id".to_string(), serde_json::json!(role.id));
                obj.insert("trigger".to_string(), serde_json::json!(trigger));
                if !role.invite_mark_lead_tag.trim().is_empty() {
                    obj.insert(
                        "role_mark_lead_tag".to_string(),
                        serde_json::json!(role.invite_mark_lead_tag.trim()),
                    );
                }
            }
            let name = format!("{prefix} 拉群·{}{group_label_note} ({total}人)", role.name);
            tasks.start_task(name, TaskKind::InviteGroup, cfg_val, total)?
        }
        "engager" => {
            if role.target_groups.is_empty() {
                return Err(AppError::bad_request("气氛活跃员至少需要绑定 1 个目标群组"));
            }
            let total = role
                .target_groups
                .len()
                .saturating_mul(role.engage_messages_per_run.clamp(1, 10));
            let cfg = RoleTaskConfig {
                role_id: role.id.clone(),
                account_ids: healthy_ids,
                trigger: trigger.to_string(),
                draft_id: None,
                seed_context,
                report_mode_override: None,
                ai_analysis_mode_override: None,
            };
            let cfg_val = serde_json::to_value(cfg)
                .map_err(|e| AppError::internal(format!("序列化活跃角色配置失败: {e}")))?;
            let name = format!("{prefix} 活跃·{}", role.name);
            tasks.start_task(name, TaskKind::RoleEngage, cfg_val, total)?
        }
        "collector" => {
            if role.target_groups.is_empty() {
                return Err(AppError::bad_request("每日信息收集员至少需要绑定 1 个发布目标群组或频道"));
            }
            if role.collector_rss_urls.is_empty()
                && role.collector_web_urls.is_empty()
                && role.collector_tg_channels.is_empty()
                && role.collector_hotlist_platforms.is_empty()
                && role.collector_search_queries.is_empty()
                && role.collector_standalone_platforms.is_empty()
            {
                return Err(AppError::bad_request(
                    "每日信息收集员至少需要配置 1 个信息来源（全网热榜 / 主动联网搜索 / RSS / 网页或 Telegram 源频道）",
                ));
            }
            let total = role.target_groups.len();
            let mode_badge = match report_mode_override.as_deref() {
                Some("daily") => "·日汇总",
                Some("current") => "·热榜",
                Some("incremental") => "·增量",
                _ => "",
            };
            let cfg = RoleTaskConfig {
                role_id: role.id.clone(),
                account_ids: healthy_ids,
                trigger: trigger.to_string(),
                draft_id: None,
                seed_context: None,
                report_mode_override,
                ai_analysis_mode_override,
            };
            let cfg_val = serde_json::to_value(cfg)
                .map_err(|e| AppError::internal(format!("序列化信息收集角色配置失败: {e}")))?;
            let name = format!("{prefix} 简报·{}{mode_badge}", role.name);
            tasks.start_task(name, TaskKind::RoleDigest, cfg_val, total)?
        }
        other => {
            return Err(AppError::bad_request(format!("不支持的账号角色类型: {other}")));
        }
    };

    let now = now_str();
    let short_id: String = task.id.chars().take(8).collect();
    let _ = storage.update_account_role_in_place(&role.id, |r| {
        r.last_run_at = now.clone();
        if let Some(sk) = slot_key {
            r.last_run_slot = sk.to_string();
        }
        if let Some(nc) = next_invite_cursor {
            r.invite_group_cursor = nc;
        }
        r.last_status = format!("已启动任务 ({short_id})");
        r.total_runs = r.total_runs.saturating_add(1);
        r.updated_at = now.clone();
    });

    Ok(task)
}

/// 启动「先审后发」审定草稿的后台发群任务（跳过重新采集，直接发布审核后的正文并触发可选 Webhook / Bot 分发）。
/// 将指定角色除 `keep_id` 外的全部待审草稿标记为已作废（被新草稿取代），返回作废数量。
pub fn supersede_stale_pending_drafts(
    storage: &Storage,
    role_id: &str,
    keep_id: &str,
    new_created_at: &str,
) -> usize {
    let mut superseded = 0usize;
    for mut old in storage.list_role_digest_drafts().unwrap_or_default() {
        if old.role_id == role_id && old.status == "pending" && old.id != keep_id {
            old.status = "discarded".to_string();
            old.warnings.push(format!(
                "已被 {new_created_at} 生成的新草稿取代并自动作废（避免重复播报同一批资讯）"
            ));
            if storage.upsert_role_digest_draft(&old).is_ok() {
                superseded += 1;
            }
        }
    }
    superseded
}

/// 纯函数：找出已超过所属收集员角色「审核超时兜底」时限且尚未自动处理的待审草稿，返回 `(draft_id, action)`。
pub fn collect_review_timeout_actions(
    drafts: &[RoleDigestDraft],
    roles: &[AccountRoleProfile],
    now_dt: NaiveDateTime,
) -> Vec<(String, String)> {
    let role_map: HashMap<&str, &AccountRoleProfile> =
        roles.iter().map(|r| (r.id.as_str(), r)).collect();
    drafts
        .iter()
        .filter(|d| d.status == "pending" && d.auto_action_at.trim().is_empty())
        .filter_map(|d| {
            let r = role_map.get(d.role_id.as_str())?;
            if !r.enabled
                || r.role_type != "collector"
                || !r.collector_review_mode
                || r.collector_review_timeout_mins == 0
            {
                return None;
            }
            let created = NaiveDateTime::parse_from_str(d.created_at.trim(), "%Y-%m-%d %H:%M:%S")
                .or_else(|_| NaiveDateTime::parse_from_str(d.created_at.trim(), "%Y-%m-%d %H:%M"))
                .ok()?;
            let deadline =
                created + chrono::Duration::minutes(i64::from(r.collector_review_timeout_mins.min(2880)));
            if now_dt < deadline {
                return None;
            }
            let action = if r.collector_review_timeout_action == "discard" {
                "discard"
            } else {
                "publish"
            };
            Some((d.id.clone(), action.to_string()))
        })
        .collect()
}

/// 调度器入口：执行到期草稿的审核超时兜底动作（每份草稿仅自动处理一次，发布失败保留待审供人工处理）。
pub fn run_review_timeout_actions(storage: &Storage, tasks: &Arc<TaskManager>) -> usize {
    let Ok(drafts) = storage.list_role_digest_drafts() else {
        return 0;
    };
    if !drafts.iter().any(|d| d.status == "pending") {
        return 0;
    }
    let Ok(roles) = storage.list_account_roles() else {
        return 0;
    };
    let due = collect_review_timeout_actions(&drafts, &roles, Local::now().naive_local());
    let mut handled = 0usize;
    for (draft_id, action) in due {
        let Some(mut draft) = drafts.iter().find(|d| d.id == draft_id).cloned() else {
            continue;
        };
        let Some(role) = roles.iter().find(|r| r.id == draft.role_id) else {
            continue;
        };
        if action == "publish" && is_role_task_running(storage, &role.id) {
            // 角色正忙（例如正在发布其它草稿），下一轮调度再处理
            continue;
        }
        draft.auto_action_at = now_str();
        if action == "discard" {
            draft.status = "discarded".to_string();
            draft.warnings.push(format!(
                "超过 {} 分钟无人审核，已按兜底策略自动作废",
                role.collector_review_timeout_mins
            ));
            let _ = storage.upsert_role_digest_draft(&draft);
            tasks.append_audit_log(
                "-",
                "日报草稿超时作废",
                "成功",
                &format!("角色「{}」草稿 {} 超时未审核，已自动作废", role.name, draft.id),
                "system",
            );
        } else {
            let _ = storage.upsert_role_digest_draft(&draft);
            match start_publish_digest_draft_task(storage, tasks, role, &draft) {
                Ok(t) => {
                    tasks.append_audit_log(
                        "-",
                        "日报草稿超时自动发布",
                        "成功",
                        &format!(
                            "角色「{}」草稿 {} 超过 {} 分钟无人审核，已按原稿自动发布 -> 任务 {}",
                            role.name, draft.id, role.collector_review_timeout_mins, t.name
                        ),
                        "system",
                    );
                }
                Err(e) => {
                    draft.warnings.push(format!("超时自动发布失败：{e}（已保留待审，请人工处理）"));
                    let _ = storage.upsert_role_digest_draft(&draft);
                    tasks.append_audit_log(
                        "-",
                        "日报草稿超时自动发布",
                        "失败",
                        &format!("角色「{}」草稿 {}：{e}", role.name, draft.id),
                        "system",
                    );
                }
            }
        }
        handled += 1;
    }
    handled
}

pub fn start_publish_digest_draft_task(
    storage: &Storage,
    tasks: &Arc<TaskManager>,
    role: &AccountRoleProfile,
    draft: &RoleDigestDraft,
) -> AppResult<TaskRecord> {
    if is_role_task_running(storage, &role.id) {
        return Err(AppError::bad_request(format!(
            "角色「{}」当前已有运行中的任务，请等待完成后再发布草稿",
            role.name
        )));
    }
    let all_accounts = storage.list_accounts()?;
    let (healthy_ids, _, _) = resolve_role_healthy_account_ids_with_standby(role, &all_accounts);
    if healthy_ids.is_empty() {
        return Err(AppError::bad_request("角色绑定的发布账号及热备池均不可用或已失效/冻结"));
    }
    let total = if !draft.target_groups.is_empty() {
        draft.target_groups.len()
    } else {
        role.target_groups.len()
    };
    if total == 0 {
        return Err(AppError::bad_request("未配置日报发布目标群组"));
    }
    let cfg = RoleTaskConfig {
        role_id: role.id.clone(),
        account_ids: healthy_ids,
        trigger: "draft_publish".to_string(),
        draft_id: Some(draft.id.clone()),
        seed_context: None,
        report_mode_override: None,
        ai_analysis_mode_override: None,
    };
    let cfg_val = serde_json::to_value(cfg)
        .map_err(|e| AppError::internal(format!("序列化草稿发布任务失败: {e}")))?;
    let name = format!("[审核发群] 简报·{}", role.name);
    tasks.start_task(name, TaskKind::RoleDigest, cfg_val, total)
}

// ============================================================================
// 4. 气氛活跃员 Worker（TaskKind::RoleEngage）
// ============================================================================

/// 按角色配置在目标群内多号错峰活跃：读取群聊上下文 -> 概率点赞近期消息 -> AI 拟人接话或话术池发言。
pub(super) async fn run_role_engage(
    mgr: &TaskManager,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: RoleTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("活跃角色任务配置无效: {e}"));
            return;
        }
    };
    let Some(role) = mgr.storage.get_account_role(&cfg.role_id).ok().flatten() else {
        mgr.finish_worker(task, "异常结束", "关联的账号角色方案已不存在或被删除");
        return;
    };
    if cfg.trigger == "schedule"
        && !is_within_active_window(
            Some(&role.active_start),
            Some(&role.active_end),
            Local::now().time(),
        )
    {
        let msg = format!(
            "当前不在活跃时段（{}–{}），跳过本轮自动活跃",
            role.active_start, role.active_end
        );
        let _ = mgr.storage.update_account_role_in_place(&role.id, |r| {
            r.last_status = msg.clone();
            r.updated_at = now_str();
        });
        mgr.finish_worker(task, "已完成", &msg);
        return;
    }

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let all_accounts = mgr.storage.list_accounts().unwrap_or_default();
    let healthy_accounts = resolve_role_worker_accounts(&role, &cfg.account_ids, &all_accounts);
    if healthy_accounts.is_empty() {
        mgr.finish_worker(task, "异常结束", "角色绑定的账号及热备池均不可用或已失效/冻结");
        return;
    }

    // 保序去重目标群 (group_id, topic_id)
    let mut seen_groups = HashSet::new();
    let target_groups: Vec<BroadcastTarget> = role
        .target_groups
        .iter()
        .filter(|g| g.group_id != 0 && g.group_id != i64::MIN && seen_groups.insert((g.group_id, g.topic_id)))
        .cloned()
        .collect();
    if target_groups.is_empty() {
        mgr.finish_worker(task, "异常结束", "未配置有效的目标活跃群组");
        return;
    }

    // 预加载绑定账号的已加群缓存，支持多号协同参与同一目标群
    let mut group_membership: HashMap<String, HashMap<i64, Option<i64>>> = HashMap::new();
    for acc in &healthy_accounts {
        let mut gmap = HashMap::new();
        if let Ok(Some((_, _, _, gs))) = mgr.storage.get_joined_groups_cache(&acc.id) {
            for g in gs {
                gmap.insert(g.id, g.access_hash);
            }
        }
        group_membership.insert(acc.id.clone(), gmap);
    }

    let msgs_per_group = role.engage_messages_per_run.clamp(1, 10);
    let interval_min = role.engage_interval_min.clamp(3, 600);
    let interval_max = role.engage_interval_max.clamp(interval_min, 600);
    let ctx_limit = role.engage_context_messages.clamp(3, 25);
    let react_prob = role.engage_reaction_probability.min(100);
    let emojis: Vec<String> = if role.engage_reaction_emojis.is_empty() {
        vec!["👍".into(), "🔥".into(), "❤️".into()]
    } else {
        role.engage_reaction_emojis.clone()
    };

    task.total = target_groups.len().saturating_mul(msgs_per_group);
    mgr.save_task_snapshot(task);

    let today_str = Local::now().format("%Y-%m-%d").to_string();
    let now_dt = Local::now().naive_local();
    let mut retired_accounts: HashSet<String> = HashSet::new();
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());
    let mut total_reactions = 0usize;
    let write_blocks = mgr.storage.get_engage_write_blocks();

    for (g_idx, target) in target_groups.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        // 找出绑定账号中已加入该群的所有健康号（优先把 target.account_id 排首位，实现多号错峰轮流接话）
        let is_write_blocked =
            |a: &AccountRecord| write_blocks.contains_key(&(a.id.clone(), target.group_id));
        let mut eligible: Vec<AccountRecord> = healthy_accounts
            .iter()
            .filter(|a| {
                !retired_accounts.contains(&a.id)
                    && !is_write_blocked(a)
                    && (a.id == target.account_id
                        || group_membership
                            .get(&a.id)
                            .is_some_and(|m| m.contains_key(&target.group_id)))
            })
            .cloned()
            .collect();
        if eligible.is_empty() {
            // 若缓存尚未刷新，回退使用目标指定号或角色首个健康号尝试解析
            eligible = healthy_accounts
                .iter()
                .filter(|a| !retired_accounts.contains(&a.id) && !is_write_blocked(a))
                .take(1)
                .cloned()
                .collect();
        }
        if eligible.is_empty() {
            let blocked_cnt = healthy_accounts
                .iter()
                .filter(|a| !retired_accounts.contains(&a.id) && is_write_blocked(a))
                .count();
            if blocked_cnt > 0 {
                let item_key = format!("eng:{g_idx}:{}:t0", target.group_id);
                if !skip_keys.contains(&item_key) {
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        "-",
                        &target.group_title,
                        "跳过",
                        &format!(
                            "本角色 {blocked_cnt} 个可用账号近 7 天在该群均被禁言/封禁或无发言权限，已自动跳过（可在角色卡片解除禁言记录）"
                        ),
                    );
                    mgr.recount_task_from_items(task);
                    mgr.save_task_snapshot(task);
                }
                continue;
            }
            break;
        }
        eligible.sort_by_key(|a| u8::from(a.id != target.account_id));
        let mut group_blocked_accs: HashSet<String> = HashSet::new();

        let mut previous_own_lines: Vec<String> = Vec::new();
        let mut used_script_indices: HashSet<usize> = HashSet::new();
        // 跨天防复读：载入本角色在该群近 5 天已发过的发言指纹，话术池优先挑选未用过的句子、AI 复读则回退话术池
        let engage_memory = mgr.storage.get_role_engage_memory(&role.id, target.group_id);
        let mut recent_fps: HashSet<String> =
            engage_memory.iter().map(|(fp, _)| fp.clone()).collect();
        let mem_skip = engage_memory.len().saturating_sub(5);
        for (_, text) in engage_memory.iter().skip(mem_skip) {
            if !text.trim().is_empty() {
                previous_own_lines.push(text.clone());
            }
        }
        let mut last_duo_msg: Option<(i32, String, String)> = None;
        let matrix_usernames: HashSet<String> = healthy_accounts
            .iter()
            .filter_map(|a| {
                let u = a.username.trim().trim_start_matches('@').to_ascii_lowercase();
                if u.is_empty() { None } else { Some(u) }
            })
            .collect();
        let matrix_names: HashSet<String> = healthy_accounts
            .iter()
            .filter_map(|a| {
                let n = a.name.trim().to_ascii_lowercase();
                if n.is_empty() { None } else { Some(n) }
            })
            .collect();

        for turn in 0..msgs_per_group {
            if cancel.is_cancelled() {
                break;
            }
            let item_key = format!("eng:{g_idx}:{}:t{turn}", target.group_id);
            if skip_keys.contains(&item_key) {
                continue;
            }

            // 挑选本轮错峰发言账号
            let active_eligible: Vec<&AccountRecord> = eligible
                .iter()
                .filter(|a| !retired_accounts.contains(&a.id) && !group_blocked_accs.contains(&a.id))
                .collect();
            if active_eligible.is_empty() {
                seq += 1;
                mgr.record_item(
                    &task.id,
                    &item_key,
                    seq,
                    "-",
                    &target.group_title,
                    "跳过",
                    "当前群组无可用健康活跃账号",
                );
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                break;
            }
            let acc = active_eligible[turn % active_eligible.len()].clone();

            // 检查每日全局群发/活跃安全配额护栏
            let effective_cap = effective_account_daily_limit(
                0,
                settings.global_daily_broadcast_limit,
                &acc,
                &settings,
                now_dt,
            );
            if effective_cap > 0 {
                let used = mgr
                    .storage
                    .get_daily_quotas_for_day(&today_str)
                    .ok()
                    .and_then(|m| m.get(&acc.id).map(|r| r.broadcast_sent))
                    .unwrap_or(0);
                if used >= effective_cap {
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &acc.display_label(),
                        &target.group_title,
                        "跳过",
                        &format!("该账号已达每日发言护栏上限（{used}/{effective_cap}）"),
                    );
                    mgr.recount_task_from_items(task);
                    mgr.save_task_snapshot(task);
                    continue;
                }
            }

            let lease = match mgr.history_pool.acquire_task_session(&acc, &settings).await {
                Ok(l) => l,
                Err(e) => {
                    let msg = e.to_string();
                    mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                    retired_accounts.insert(acc.id.clone());
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &acc.display_label(),
                        &target.group_title,
                        "失败",
                        &format!("连接账号失败: {msg}"),
                    );
                    mgr.recount_task_from_items(task);
                    mgr.save_task_snapshot(task);
                    continue;
                }
            };

            let ah = group_membership
                .get(&acc.id)
                .and_then(|m| m.get(&target.group_id).copied().flatten())
                .or(target.access_hash);
            let peer_ref = match peer_ref_from_parts(target.group_id, ah) {
                Some(p) => Some(p),
                None => load_dialog_map(lease.client(), cancel)
                    .await
                    .ok()
                    .and_then(|m| m.get(&target.group_id).map(|(_, p)| *p)),
            };
            let Some(peer_ref) = peer_ref else {
                seq += 1;
                mgr.record_item(
                    &task.id,
                    &item_key,
                    seq,
                    &acc.display_label(),
                    &target.group_title,
                    "跳过",
                    "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
                );
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                continue;
            };

            // 读取目标群最近消息上下文（话题群 topic_id > 0 时通过 GetReplies 精准隔离该子话题上下文，防止跨话题串台）
            struct CtxMsg {
                id: i32,
                author: String,
                text: String,
                ts: i64,
                is_matrix: bool,
            }
            let mut raw_ctx_newest: Vec<CtxMsg> = Vec::new();
            let mut topic_fetched = false;
            if let Some(tid) = target.topic_id.filter(|&id| id > 0) {
                let replies_req = tl::functions::messages::GetReplies {
                    peer: peer_ref.into(),
                    msg_id: tid,
                    offset_id: 0,
                    offset_date: 0,
                    add_offset: 0,
                    limit: ctx_limit as i32,
                    max_id: 0,
                    min_id: 0,
                    hash: 0,
                };
                let rep_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    r = tokio::time::timeout(
                        Duration::from_secs(12),
                        lease.client().invoke(&replies_req),
                    ) => r.ok().and_then(|res| res.ok()),
                };
                if let Some(tl_msgs) = rep_res {
                    topic_fetched = true;
                    let (msgs_vec, users_vec) = match tl_msgs {
                        tl::enums::messages::Messages::Messages(m) => (m.messages, m.users),
                        tl::enums::messages::Messages::Slice(m) => (m.messages, m.users),
                        tl::enums::messages::Messages::ChannelMessages(m) => (m.messages, m.users),
                        tl::enums::messages::Messages::NotModified(_) => (Vec::new(), Vec::new()),
                    };
                    let mut umap: HashMap<i64, (String, String)> = HashMap::new();
                    for u in users_vec {
                        if let tl::enums::User::User(raw) = u {
                            let full = [
                                raw.first_name.as_deref().unwrap_or(""),
                                raw.last_name.as_deref().unwrap_or(""),
                            ]
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                            umap.insert(
                                raw.id,
                                (
                                    if full.is_empty() { "群友".to_string() } else { full },
                                    raw.username.unwrap_or_default().to_ascii_lowercase(),
                                ),
                            );
                        }
                    }
                    for raw_m in msgs_vec {
                        if let tl::enums::Message::Message(m) = raw_m {
                            let text = m.message.trim();
                            if text.is_empty() {
                                continue;
                            }
                            let (author, uname_l) = match m.from_id {
                                Some(tl::enums::Peer::User(pu)) => umap
                                    .get(&pu.user_id)
                                    .cloned()
                                    .unwrap_or_else(|| ("群友".to_string(), String::new())),
                                _ => ("群友".to_string(), String::new()),
                            };
                            let is_matrix = m.out
                                || (!uname_l.is_empty() && matrix_usernames.contains(&uname_l))
                                || matrix_names.contains(&author.trim().to_ascii_lowercase());
                            raw_ctx_newest.push(CtxMsg {
                                id: m.id,
                                author,
                                text: text.chars().take(260).collect(),
                                ts: i64::from(m.date),
                                is_matrix,
                            });
                        }
                    }
                }
            }
            if !topic_fetched {
                let mut miter = lease.client().iter_messages(peer_ref).limit(ctx_limit);
                loop {
                    let next = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        r = tokio::time::timeout(Duration::from_secs(10), miter.next()) => r,
                    };
                    let Ok(Ok(Some(m))) = next else {
                        break;
                    };
                    let text = m.text().trim();
                    if text.is_empty() {
                        continue;
                    }
                    let (author, uname_l) = match m.sender() {
                        Some(Peer::User(u)) => {
                            let n = u.full_name();
                            let un = u.username().unwrap_or("").to_ascii_lowercase();
                            (
                                if n.trim().is_empty() { "群友".to_string() } else { n },
                                un,
                            )
                        }
                        Some(Peer::Channel(c)) => (c.title().to_string(), String::new()),
                        _ => ("群友".to_string(), String::new()),
                    };
                    let is_matrix = m.outgoing()
                        || (!uname_l.is_empty() && matrix_usernames.contains(&uname_l))
                        || matrix_names.contains(&author.trim().to_ascii_lowercase());
                    raw_ctx_newest.push(CtxMsg {
                        id: m.id(),
                        author,
                        text: text.chars().take(260).collect(),
                        ts: m.date().as_second(),
                        is_matrix,
                    });
                }
            }

            let is_duo_followup =
                role.engage_duo_mode && turn > 0 && last_duo_msg.is_some() && active_eligible.len() >= 2;

            // 防自嗨护栏（首轮检验：群内最新 N 条全为己方矩阵号发言则跳过本轮，杜绝自言自语刷屏）
            if turn == 0
                && role.engage_skip_if_self_last_n > 0
                && raw_ctx_newest.len() >= role.engage_skip_if_self_last_n
                && raw_ctx_newest
                    .iter()
                    .take(role.engage_skip_if_self_last_n)
                    .all(|m| m.is_matrix)
            {
                seq += 1;
                mgr.record_item(
                    &task.id,
                    &item_key,
                    seq,
                    &acc.display_label(),
                    &target.group_title,
                    "跳过",
                    &format!(
                        "防自嗨护栏生效：群内最近 {} 条发言均为己方矩阵账号，本轮自动静默跳过",
                        role.engage_skip_if_self_last_n
                    ),
                );
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                break;
            }

            // 群热度自适应护栏（首轮检验：近期已有 ≥5 条真人热聊时静默让位，避免机械插话）
            if turn == 0 && role.engage_skip_if_recent_busy_mins > 0 {
                let busy_cutoff =
                    chrono::Utc::now().timestamp() - i64::from(role.engage_skip_if_recent_busy_mins) * 60;
                let recent_human_cnt = raw_ctx_newest
                    .iter()
                    .filter(|m| !m.is_matrix && m.ts >= busy_cutoff)
                    .count();
                if recent_human_cnt >= 5 {
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &acc.display_label(),
                        &target.group_title,
                        "跳过",
                        &format!(
                            "群热度自适应：近 {} 分钟内已有 {} 条真实群友热聊，自动让位静默",
                            role.engage_skip_if_recent_busy_mins, recent_human_cnt
                        ),
                    );
                    mgr.recount_task_from_items(task);
                    mgr.save_task_snapshot(task);
                    break;
                }
            }

            // 沉默群精准破冰护栏（首轮检验：仅当群内最新一条发言已沉寂超过 X 分钟时才破冰活跃）
            if turn == 0 && role.engage_min_silent_mins > 0 {
                if let Some(latest_ts) = raw_ctx_newest.first().map(|m| m.ts) {
                    let silent_secs = (chrono::Utc::now().timestamp() - latest_ts).max(0);
                    let need_secs = i64::from(role.engage_min_silent_mins) * 60;
                    if silent_secs < need_secs {
                        seq += 1;
                        mgr.record_item(
                            &task.id,
                            &item_key,
                            seq,
                            &acc.display_label(),
                            &target.group_title,
                            "跳过",
                            &format!(
                                "沉默群破冰护栏：群内 {} 分钟前刚有消息（未达 {} 分钟冷场阈值），静默不打扰",
                                silent_secs / 60,
                                role.engage_min_silent_mins
                            ),
                        );
                        mgr.recount_task_from_items(task);
                        mgr.save_task_snapshot(task);
                        break;
                    }
                }
            }

            let non_self_msg_ids: Vec<i32> = raw_ctx_newest
                .iter()
                .filter(|m| !m.is_matrix)
                .map(|m| m.id)
                .collect();
            let mut recent_ctx: Vec<(String, String)> = raw_ctx_newest
                .iter()
                .rev()
                .map(|m| (m.author.clone(), m.text.clone()))
                .collect();
            if is_duo_followup {
                if let Some((_, ref prev_who, ref prev_txt)) = last_duo_msg {
                    if !recent_ctx.iter().any(|(_, t)| t == prev_txt) {
                        recent_ctx.push((prev_who.clone(), prev_txt.clone()));
                    }
                }
            }

            // 1. 概率随机给群内近期群友消息点 Emoji 表态
            let mut reacted_emoji: Option<String> = None;
            if react_prob > 0
                && !non_self_msg_ids.is_empty()
                && !cancel.is_cancelled()
                && rand::rng().random_range(0..100u8) < react_prob
            {
                let pick_mid = non_self_msg_ids[rand::rng().random_range(0..non_self_msg_ids.len())];
                let emoji = emojis[rand::rng().random_range(0..emojis.len())].clone();
                let react_req = tl::functions::messages::SendReaction {
                    big: false,
                    add_to_recent: true,
                    peer: peer_ref.into(),
                    msg_id: pick_mid,
                    reaction: Some(vec![tl::enums::Reaction::Emoji(
                        tl::types::ReactionEmoji {
                            emoticon: emoji.clone(),
                        },
                    )]),
                };
                if let Ok(Ok(_)) = tokio::time::timeout(
                    Duration::from_secs(10),
                    lease.client().invoke(&react_req),
                )
                .await
                {
                    reacted_emoji = Some(emoji);
                    total_reactions += 1;
                }
            }

            if cancel.is_cancelled() {
                break;
            }

            // 2. 生成拟人发言内容（多号差异化子人设 + 可选双簧承接提示，优先 AI 结合上下文，兜底话术池 Spintax）
            let speaker_name = if !acc.name.trim().is_empty() {
                acc.name.trim().to_string()
            } else {
                acc.display_label()
            };
            let mut effective_persona = role.persona_prompt.trim().to_string();
            if !role.engage_persona_pool.is_empty() {
                let sub_idx = healthy_accounts
                    .iter()
                    .position(|a| a.id == acc.id)
                    .unwrap_or(turn)
                    % role.engage_persona_pool.len();
                let sub = role.engage_persona_pool[sub_idx].trim();
                if !sub.is_empty() {
                    if !effective_persona.is_empty() {
                        effective_persona.push('\n');
                    }
                    effective_persona.push_str("【本账号专属口吻与子人设】");
                    effective_persona.push_str(sub);
                }
            }
            if is_duo_followup {
                if !effective_persona.is_empty() {
                    effective_persona.push('\n');
                }
                effective_persona.push_str(
                    "【协同指令】请自然顺着最后一条发言顺口接梗、补充观点或轻松提问，保持简短口语化，不要重复原话。",
                );
            }
            if let Some(ref seed) = cfg.seed_context {
                let clean_seed = seed.trim();
                if !clean_seed.is_empty() {
                    if !effective_persona.is_empty() {
                        effective_persona.push('\n');
                    }
                    effective_persona.push_str("【刚刚发布的今日简报背景】");
                    effective_persona.push_str(clean_seed);
                    effective_persona.push_str("\n请以真实群友口吻围绕刚发出的日报要点自然点评一句或抛出一个小问题带动大家讨论。");
                }
            }
            let mut reply_text: Option<String> = None;
            let mut used_ai = false;
            let mut ai_repeat_dropped = false;

            if role.engage_use_ai
                && settings.translate_enabled
                && !settings.translate_provider.trim().eq_ignore_ascii_case("deepl")
            {
                if let Ok(ai_line) = crate::notify::generate_role_group_chat_reply(
                    &settings,
                    &effective_persona,
                    &target.group_title,
                    &speaker_name,
                    &recent_ctx,
                    &previous_own_lines,
                )
                .await
                {
                    if recent_fps.contains(&crate::storage::Storage::engage_line_fingerprint(&ai_line)) {
                        ai_repeat_dropped = true;
                    } else {
                        reply_text = Some(ai_line);
                        used_ai = true;
                    }
                }
            }

            let mut script_fp_src: Option<String> = None;
            if reply_text.is_none() && !role.engage_scripts.is_empty() {
                let fresh_candidates: Vec<usize> = (0..role.engage_scripts.len())
                    .filter(|i| {
                        !used_script_indices.contains(i)
                            && !recent_fps.contains(&crate::storage::Storage::engage_line_fingerprint(
                                &role.engage_scripts[*i],
                            ))
                    })
                    .collect();
                let candidates: Vec<usize> = if fresh_candidates.is_empty() {
                    (0..role.engage_scripts.len())
                        .filter(|i| !used_script_indices.contains(i))
                        .collect()
                } else {
                    fresh_candidates
                };
                let pool_idx = if candidates.is_empty() {
                    rand::rng().random_range(0..role.engage_scripts.len())
                } else {
                    let chosen = candidates[rand::rng().random_range(0..candidates.len())];
                    used_script_indices.insert(chosen);
                    chosen
                };
                let ctx = TemplateContext {
                    name: &speaker_name,
                    username: &acc.username,
                    group_title: &target.group_title,
                    keyword: "",
                };
                let rendered =
                    render_message_template_for_mode(&role.engage_scripts[pool_idx], &ctx, "plain");
                if !rendered.trim().is_empty() {
                    script_fp_src = Some(role.engage_scripts[pool_idx].clone());
                    reply_text = Some(rendered);
                }
            }

            let Some(final_text) = reply_text.filter(|s| !s.trim().is_empty()) else {
                seq += 1;
                let note = match (reacted_emoji.as_ref(), ai_repeat_dropped) {
                    (Some(em), true) => format!("已完成 {em} 表态（AI 输出与近 5 日本群发言重复已拦截，且无备用话术）"),
                    (None, true) => "AI 输出与近 5 日本群发言重复已拦截，且未配置备用话术池，本轮静默跳过".to_string(),
                    (Some(em), false) => format!("已完成 {em} 表态（未开启 AI 且未配置备用话术，跳过文本发言）"),
                    (None, false) => "未启用 AI 引擎且未配置备用话术池，无法生成发言内容".to_string(),
                };
                mgr.record_item(
                    &task.id,
                    &item_key,
                    seq,
                    &acc.display_label(),
                    &target.group_title,
                    if reacted_emoji.is_some() { "成功" } else { "跳过" },
                    &note,
                );
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                continue;
            };

            // 模拟真人短暂停顿打字（2–4s）
            let typing_req = tl::functions::messages::SetTyping {
                peer: peer_ref.into(),
                top_msg_id: target.topic_id.filter(|&id| id > 0),
                action: tl::enums::SendMessageAction::SendMessageTypingAction,
            };
            let _ = tokio::time::timeout(Duration::from_secs(5), lease.client().invoke(&typing_req))
                .await;
            let typing_ms = rand::rng().random_range(1800..=3800);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(typing_ms)) => {}
            }

            let mut input = apply_message_options(
                build_formatted_message(&final_text, "plain"),
                true,
                false,
            );
            let reply_target_id = if let Some(tid) = target.topic_id.filter(|&id| id > 0) {
                Some(tid)
            } else if is_duo_followup {
                last_duo_msg.as_ref().map(|(mid, _, _)| *mid).filter(|&id| id > 0)
            } else if role.engage_reply_to_recent && !non_self_msg_ids.is_empty() {
                // 优先回复最新 3 条非本人消息之一
                let pick_cap = non_self_msg_ids.len().min(3);
                Some(non_self_msg_ids[rand::rng().random_range(0..pick_cap)])
            } else {
                None
            };
            if reply_target_id.is_some() {
                input = input.reply_to(reply_target_id);
            }

            match tokio::time::timeout(
                Duration::from_secs(20),
                lease.client().send_message(peer_ref, input),
            )
            .await
            {
                Ok(Ok(sent_msg)) => {
                    let _ = mgr.storage.increment_daily_quota(
                        &acc.id,
                        &today_str,
                        DailyQuotaKind::Broadcast,
                        1,
                    );
                    previous_own_lines.push(final_text.clone());
                    let _ = mgr
                        .storage
                        .clear_engage_write_blocks(&[(acc.id.clone(), target.group_id)]);
                    let fp_src = script_fp_src.as_deref().unwrap_or(&final_text);
                    recent_fps.insert(crate::storage::Storage::engage_line_fingerprint(fp_src));
                    let _ = mgr.storage.record_role_engage_line(
                        &role.id,
                        target.group_id,
                        fp_src,
                        &final_text,
                    );
                    last_duo_msg = Some((sent_msg.id(), speaker_name.clone(), final_text.clone()));
                    let preview: String = final_text.chars().take(60).collect();
                    let mode_tag = if used_ai {
                        if is_duo_followup { "AI双簧接梗" } else { "AI拟人" }
                    } else if ai_repeat_dropped {
                        "AI复读拦截→话术池"
                    } else {
                        "话术池"
                    };
                    let react_tag = reacted_emoji
                        .map(|em| format!(" + {em}表态"))
                        .unwrap_or_default();
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &acc.display_label(),
                        &target.group_title,
                        "成功",
                        &format!("[{mode_tag}{react_tag}] {preview}"),
                    );
                }
                Ok(Err(e)) => {
                    let msg = safe_invocation_error(&e);
                    if is_auth_invalid_error(&e)
                        || is_account_frozen_error(&e)
                        || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                    {
                        lease.invalidate().await;
                    }
                    if is_auth_invalid_error(&e)
                        || is_account_frozen_error(&e)
                        || is_peer_flood_error(&e)
                    {
                        retired_accounts.insert(acc.id.clone());
                        mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                    }
                    let slowmode_secs = match crate::error::extract_wait_error(&e) {
                        Some(crate::error::WaitKind::SlowModeWait(s)) => Some(s),
                        _ => None,
                    };
                    let mut fail_note = msg.clone();
                    if crate::error::should_auto_leave_on_send_error(&e) {
                        group_blocked_accs.insert(acc.id.clone());
                        let _ = mgr.storage.record_engage_write_block(&acc.id, target.group_id, &msg);
                        fail_note.push_str("（已记入禁言账本，7 天内该号在本群自动跳过）");
                    }
                    if let Some(s) = slowmode_secs {
                        fail_note = format!("群开启慢速模式（需等待 {s} 秒），本轮跳过该群剩余发言");
                    }
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &acc.display_label(),
                        &target.group_title,
                        "失败",
                        &fail_note,
                    );
                    if slowmode_secs.is_some() {
                        mgr.recount_task_from_items(task);
                        mgr.save_task_snapshot(task);
                        break;
                    }
                }
                Err(_) => {
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &acc.display_label(),
                        &target.group_title,
                        "失败",
                        "群聊发言超时 (20s)",
                    );
                }
            }
            mgr.recount_task_from_items(task);
            task.summary = format!(
                "气氛活跃 {}/{}：成功 {} / 失败 {} / 跳过 {}（表态 {}）",
                task.processed,
                task.total,
                task.succeeded,
                task.failed,
                task.skipped,
                total_reactions
            );
            mgr.save_task_snapshot(task);

            // 错峰随机间隔
            let has_more = turn + 1 < msgs_per_group || g_idx + 1 < target_groups.len();
            if has_more && !cancel.is_cancelled() {
                let wait = pick_interval(interval_min, Some(interval_max));
                if !sleep_with_countdown(wait, cancel, |rem| {
                    task.countdown = format!("下次活跃等待 {rem}s");
                    mgr.emit_task_countdown(task);
                })
                .await
                {
                    break;
                }
            }
        }
    }

    mgr.recount_task_from_items(task);
    let final_status = if cancel.is_cancelled() {
        "已停止"
    } else if task.succeeded == 0 && task.failed > 0 {
        "异常结束"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    let summary = format!(
        "角色「{}」活跃完成：成功 {} / 失败 {} / 跳过 {}（表情表态 {} 次）",
        role.name, task.succeeded, task.failed, task.skipped, total_reactions
    );
    let _ = mgr.storage.update_account_role_in_place(&role.id, |r| {
        r.last_status = summary.clone();
        r.updated_at = now_str();
    });
    mgr.append_log("-", "角色气氛活跃", final_status, &summary);
    mgr.finish_worker(task, final_status, &summary);
}

/// 气氛活跃员试听预览（不连接 Telegram、不发群）：基于示例聊天上下文预览 AI 拟人接话、Spintax 话术与表态表情效果。
pub async fn preview_role_engage_reply(
    role: &AccountRoleProfile,
    settings: &AppSettings,
    group_title: &str,
    sample_messages: &[String],
) -> (String, bool, Option<String>, Option<String>, Option<String>) {
    let clean_group = if group_title.trim().is_empty() {
        role.target_groups
            .first()
            .map(|g| g.group_title.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("核心交流群")
            .to_string()
    } else {
        group_title.trim().chars().take(64).collect()
    };

    let ctx_pairs: Vec<(String, String)> = if sample_messages.is_empty() {
        vec![
            ("老陈".to_string(), "今天大盘走势好纠结，大家怎么看？".to_string()),
            ("阿杰".to_string(), "我先观望一下，等晚点消息出来再说".to_string()),
        ]
    } else {
        sample_messages
            .iter()
            .enumerate()
            .filter_map(|(idx, line)| {
                let t = line.trim();
                if t.is_empty() {
                    return None;
                }
                if let Some((who, body)) = t.split_once(':').or_else(|| t.split_once('：')) {
                    let w = who.trim();
                    let b = body.trim();
                    if !w.is_empty() && !b.is_empty() {
                        return Some((w.chars().take(24).collect(), b.chars().take(240).collect()));
                    }
                }
                Some((format!("群友{}", idx + 1), t.chars().take(240).collect()))
            })
            .take(12)
            .collect()
    };

    let fallback_sample = if !role.engage_scripts.is_empty() {
        let idx = rand::rng().random_range(0..role.engage_scripts.len());
        let ctx = TemplateContext {
            name: "测试群友",
            username: "preview_user",
            group_title: &clean_group,
            keyword: "",
        };
        let rendered =
            render_message_template_for_mode(&role.engage_scripts[idx], &ctx, "plain");
        if rendered.trim().is_empty() {
            None
        } else {
            Some(rendered)
        }
    } else {
        None
    };

    let sample_emoji = if role.engage_reaction_probability > 0 {
        let pool = if role.engage_reaction_emojis.is_empty() {
            vec!["👍".to_string(), "🔥".to_string(), "❤️".to_string()]
        } else {
            role.engage_reaction_emojis.clone()
        };
        let idx = rand::rng().random_range(0..pool.len());
        Some(pool[idx].clone())
    } else {
        None
    };

    let mut preview_persona = role.persona_prompt.trim().to_string();
    if let Some(first_sub) = role
        .engage_persona_pool
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
    {
        if !preview_persona.is_empty() {
            preview_persona.push('\n');
        }
        preview_persona.push_str("【本账号专属口吻与子人设】");
        preview_persona.push_str(first_sub);
    }

    let is_deepl = settings.translate_provider.trim().eq_ignore_ascii_case("deepl");
    if role.engage_use_ai
        && settings.translate_enabled
        && !is_deepl
        && !settings.translate_api_url.trim().is_empty()
    {
        match crate::notify::generate_role_group_chat_reply(
            settings,
            &preview_persona,
            &clean_group,
            &role.name,
            &ctx_pairs,
            &[],
        )
        .await
        {
            Ok(text) if !text.trim().is_empty() => {
                return (text, true, None, fallback_sample, sample_emoji);
            }
            Ok(_) => {
                let fallback = fallback_sample.clone().unwrap_or_default();
                return (
                    fallback,
                    false,
                    Some("AI 返回空内容，已回退至备用话术池".to_string()),
                    fallback_sample,
                    sample_emoji,
                );
            }
            Err(e) => {
                let fallback = fallback_sample.clone().unwrap_or_default();
                return (
                    fallback,
                    false,
                    Some(format!("AI 调用失败已回退话术池: {e}")),
                    fallback_sample,
                    sample_emoji,
                );
            }
        }
    }

    let note = if !role.engage_use_ai {
        Some("当前方案已关闭 AI 接话，使用备用话术池渲染".to_string())
    } else if is_deepl {
        Some("当前全局翻译引擎为 DeepL（仅支持翻译，需切换 OpenAI 兼容模型方可启用 AI 拟人接话），已回退至备用话术池".to_string())
    } else {
        Some("全局 AI 引擎未启用或未配置 API 地址，已自动回退至备用话术池".to_string())
    };
    (
        fallback_sample.clone().unwrap_or_default(),
        false,
        note,
        fallback_sample,
        sample_emoji,
    )
}

// ============================================================================
// 5. 每日信息收集员 Worker（TaskKind::RoleDigest）
// ============================================================================

/// 按角色配置自动采集 RSS / 网页 / Telegram 源频道 -> AI 整理成每日资讯简报 -> 发布到负责的目标群组/频道。
pub(super) async fn run_role_digest(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: RoleTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("信息收集任务配置无效: {e}"));
            return;
        }
    };
    let Some(mut role) = mgr.storage.get_account_role(&cfg.role_id).ok().flatten() else {
        mgr.finish_worker(task, "异常结束", "关联的信息收集角色方案已不存在或被删除");
        return;
    };
    // 应用分时段差异化覆盖策略（如早报 @daily、盘中 @incremental、晚间 @daily:sentiment）
    if let Some(rm) = cfg
        .report_mode_override
        .as_deref()
        .map(str::trim)
        .filter(|s| matches!(*s, "incremental" | "current" | "daily"))
    {
        role.collector_report_mode = rm.to_string();
    }
    if let Some(am) = cfg
        .ai_analysis_mode_override
        .as_deref()
        .map(str::trim)
        .filter(|s| matches!(*s, "digest" | "sentiment" | "trend" | "translate_zh"))
    {
        role.collector_ai_analysis_mode = am.to_string();
    }

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let all_accounts = mgr.storage.list_accounts().unwrap_or_default();
    let healthy_accounts = resolve_role_worker_accounts(&role, &cfg.account_ids, &all_accounts);
    if healthy_accounts.is_empty() {
        mgr.finish_worker(task, "异常结束", "角色绑定的账号及热备池均不可用或已失效/冻结");
        return;
    }

    let mut seen_groups = HashSet::new();
    let approved_draft: Option<RoleDigestDraft> = cfg
        .draft_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|did| mgr.storage.get_role_digest_draft(did).ok().flatten());
    let raw_targets = approved_draft
        .as_ref()
        .filter(|d| !d.target_groups.is_empty())
        .map(|d| d.target_groups.as_slice())
        .unwrap_or(role.target_groups.as_slice());
    let target_groups: Vec<BroadcastTarget> = raw_targets
        .iter()
        .filter(|g| g.group_id != 0 && g.group_id != i64::MIN && seen_groups.insert((g.group_id, g.topic_id)))
        .cloned()
        .collect();
    if target_groups.is_empty() {
        mgr.finish_worker(task, "异常结束", "未配置有效的日报发布目标群组或频道");
        return;
    }

    let (digest_text, used_ai, ai_note, sent_fingerprints, item_count, dedup_skipped, parse_mode_used) =
        if let Some(ref draft) = approved_draft {
            task.summary = format!("正在发布已审定的日报草稿（{} 条资讯）…", draft.item_count);
            task.total = target_groups.len();
            mgr.save_task_snapshot(task);
            (
                draft.digest_text.clone(),
                draft.used_ai,
                Some("已审草稿发布".to_string()),
                draft.sent_fingerprints.clone(),
                draft.item_count,
                0usize,
                draft.parse_mode.clone(),
            )
        } else {
            task.summary = format!("正在并发采集角色「{}」的多源信息…", role.name);
            task.total = target_groups.len();
            mgr.save_task_snapshot(task);

            let outcome = collect_role_sources_ex(
                &role,
                &settings,
                &mgr.storage,
                &mgr.history_pool,
                cancel,
            )
            .await;
            let raw_items = outcome.items;
            let standalone_items = outcome.standalone_items;
            let warnings = outcome.warnings;
            if cancel.is_cancelled() {
                mgr.finish_worker(task, "已停止", "信息收集在采集阶段已手动停止");
                return;
            }
            if raw_items.is_empty() && standalone_items.is_empty() {
                let warn_hint = if warnings.is_empty() {
                    String::new()
                } else {
                    format!("（{}）", warnings.iter().take(2).cloned().collect::<Vec<_>>().join("；"))
                };
                let msg = format!(
                    "近 {} 小时内未采集到符合条件的新资讯，本轮跳过发布{warn_hint}",
                    role.collector_lookback_hours.clamp(1, 168)
                );
                let _ = mgr.storage.update_account_role_in_place(&role.id, |r| {
                    r.last_status = msg.clone();
                    r.updated_at = now_str();
                });
                mgr.append_log("-", "每日信息收集", "跳过", &format!("角色「{}」：{msg}", role.name));
                mgr.finish_worker(task, "已完成", &msg);
                return;
            }

            // 按 TrendRadar 三种推送模式（incremental 增量 / current 当前在榜 / daily 当日汇总）挑选待发资讯，并注入排名演化轨迹
            let seen_set = mgr
                .storage
                .get_role_digest_seen_set(&role.id)
                .unwrap_or_default();
            let total_collected = raw_items.len();
            let (items, new_cnt, dedup_skipped) =
                select_collector_report_items(&role, &mgr.storage, raw_items.clone(), &seen_set, true);

            // 将本轮当日池中的最新高热记录沉淀至 30 日历史情报归档库（即使 incremental 跳过群发也完整沉淀趋势数据）
            let archive_today = Local::now().format("%Y-%m-%d").to_string();
            let archive_pairs: Vec<(String, CollectedInfoItem)> = mgr
                .storage
                .get_role_daily_pool_entries(&role.id, &archive_today)
                .into_iter()
                .map(|ent| {
                    let mut it = ent.item;
                    it.rank = ent.best_rank.or(it.rank);
                    it.prev_rank = ent.prev_rank;
                    if let (Some(pr), Some(cr)) = (ent.prev_rank, ent.last_rank.or(it.rank)) {
                        it.rank_delta = Some(pr as i32 - cr as i32);
                    }
                    it.appearances = ent.appearances.max(1);
                    it.first_seen_at = ent.first_seen_at;
                    (ent.fingerprint, it)
                })
                .collect();
            if !archive_pairs.is_empty() {
                let _ = mgr.storage.record_role_intel_archive(
                    &role.id,
                    &role.name,
                    &archive_today,
                    &archive_pairs,
                );
            }

            if items.is_empty() && standalone_items.is_empty() {
                let msg = format!(
                    "增量监控模式：本轮采集到 {total_collected} 条资讯均已在近 7 日简报中发布，静默跳过防刷屏"
                );
                let _ = mgr.storage.update_account_role_in_place(&role.id, |r| {
                    r.last_status = msg.clone();
                    r.updated_at = now_str();
                });
                mgr.append_log("-", "每日信息收集", "跳过", &format!("角色「{}」：{msg}", role.name));
                mgr.finish_worker(task, "已完成", &msg);
                return;
            }
            // incremental 模式下若主关注零新增，仍保持静默跳过（不因底部大盘风向标无谓刷屏）
            if items.is_empty() && role.collector_report_mode.trim().eq_ignore_ascii_case("incremental") {
                let msg = format!(
                    "增量监控模式：本轮主关注主题采集 {total_collected} 条均已发送（历史趋势已归档），静默跳过防刷屏"
                );
                let _ = mgr.storage.update_account_role_in_place(&role.id, |r| {
                    r.last_status = msg.clone();
                    r.updated_at = now_str();
                });
                mgr.append_log("-", "每日信息收集", "跳过", &format!("角色「{}」：{msg}", role.name));
                mgr.finish_worker(task, "已完成", &msg);
                return;
            }

            let fps: Vec<String> = items.iter().map(collected_item_fingerprint).collect();
            let icnt = items.len();
            let mode_zh = match role.collector_report_mode.trim() {
                "daily" => "当日汇总",
                "current" => "当前热榜",
                _ => "增量快讯",
            };

            task.summary = if dedup_skipped > 0 {
                format!("【{mode_zh}】已筛选 {icnt} 条资讯（新增 {new_cnt} · 跳过旧闻 {dedup_skipped}），正在整理简报…")
            } else {
                format!("【{mode_zh}】已筛选 {icnt} 条资讯（新增 {new_cnt}），正在整理简报…")
            };
            mgr.save_task_snapshot(task);

            let (dtext, uai, anote) =
                compose_role_digest_text_ex(&role, &settings, &items, &standalone_items).await;
            if cancel.is_cancelled() {
                mgr.finish_worker(task, "已停止", "信息收集在整理阶段已手动停止");
                return;
            }

            // 若开启「先审后发草稿箱」模式，落盘待审草稿并通知运营审核，不直接群发
            if role.collector_review_mode {
                let draft = RoleDigestDraft {
                    id: uuid::Uuid::new_v4().to_string(),
                    role_id: role.id.clone(),
                    role_name: role.name.clone(),
                    digest_text: dtext.clone(),
                    parse_mode: role.collector_parse_mode.clone(),
                    item_count: icnt,
                    used_ai: uai,
                    warnings,
                    target_groups: target_groups.clone(),
                    sent_fingerprints: fps,
                    status: "pending".to_string(),
                    created_at: now_str(),
                    published_at: String::new(),
                    auto_action_at: String::new(),
                };
                if let Err(e) = mgr.storage.upsert_role_digest_draft(&draft) {
                    mgr.finish_worker(task, "异常结束", &format!("保存待审日报草稿失败: {e}"));
                    return;
                }
                // 同角色旧的待审草稿与新草稿内容高度重叠（去重指纹仅在发布后落账），自动作废以免审核员重复发布同一批资讯
                let superseded = supersede_stale_pending_drafts(&mgr.storage, &role.id, &draft.id, &draft.created_at);
                if role.collector_notify_webhook {
                    crate::notify::emit_business_event_async(
                        Arc::clone(&mgr.storage),
                        "role_digest_draft_ready",
                        serde_json::json!({
                            "role_id": role.id,
                            "role_name": role.name,
                            "draft_id": draft.id,
                            "item_count": icnt,
                            "used_ai": uai,
                            "preview": dtext.chars().take(500).collect::<String>(),
                        }),
                    );
                }
                let mut msg = format!(
                    "已采集 {icnt} 条新资讯并生成待审日报草稿（请前往「账号角色矩阵 → 待审草稿箱」确认发布）"
                );
                if superseded > 0 {
                    msg.push_str(&format!("；已自动作废 {superseded} 份被取代的旧待审草稿"));
                }
                if role.collector_review_timeout_mins > 0 {
                    msg.push_str(&format!(
                        "；{} 分钟内无人审核将自动{}",
                        role.collector_review_timeout_mins,
                        if role.collector_review_timeout_action == "discard" { "作废" } else { "按原稿发布" }
                    ));
                }
                let _ = mgr.storage.update_account_role_in_place(&role.id, |r| {
                    r.last_status = msg.clone();
                    r.updated_at = now_str();
                });
                mgr.append_log("-", "每日信息收集草稿", "成功", &format!("角色「{}」：{msg}", role.name));
                mgr.finish_worker(task, "已完成", &msg);
                return;
            }

            (dtext, uai, anote, fps, icnt, dedup_skipped, role.collector_parse_mode.clone())
        };

    let digest_chunks = split_digest_text_smart_for_mode(&digest_text, 3900, &parse_mode_used);
    if digest_chunks.is_empty() {
        mgr.finish_worker(task, "异常结束", "生成的日报正文为空");
        return;
    }

    // 若配置了封面头图 URL，提前拉取一次图片字节（带每跳 SSRF 防护），发送失败时自动降级纯文
    let cover_url_clean = role.collector_cover_image_url.trim().to_string();
    let cover_bytes_opt: Option<Vec<u8>> = if !cover_url_clean.is_empty() {
        match crate::notify::fetch_public_url_bytes_bounded(&settings, &cover_url_clean, 5_000_000)
            .await
        {
            Ok((_, bytes)) if bytes.len() >= 128 => Some(bytes),
            _ => None,
        }
    } else {
        None
    };

    let now_local = Local::now();
    let today_str = now_local.format("%Y-%m-%d").to_string();
    let time_str = now_local.format("%H:%M").to_string();
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());
    let mut write_blocks = mgr.storage.get_engage_write_blocks();
    let mut joined_by_acc: HashMap<String, HashSet<i64>> = HashMap::new();
    for a in &healthy_accounts {
        if let Ok(Some((_, _, _, gs))) = mgr.storage.get_joined_groups_cache(&a.id) {
            joined_by_acc.insert(a.id.clone(), gs.into_iter().map(|g| g.id).collect());
        }
    }

    for (idx, target) in target_groups.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let item_key = format!("dig:{idx}:{}", target.group_id);
        if skip_keys.contains(&item_key) {
            continue;
        }
        // 优先使用目标指定的未禁言健康号，若其近 7 日在该群被禁言则自动由同角色已入群未禁言健康号补位
        let Some(acc_ref) = pick_collector_publish_account(
            &healthy_accounts,
            &target.account_id,
            target.group_id,
            idx,
            &write_blocks,
            &joined_by_acc,
        ) else {
            seq += 1;
            mgr.record_item(
                &task.id,
                &item_key,
                seq,
                "-",
                &target.group_title,
                "跳过",
                "角色下全部健康发布号近 7 日在该群均被禁言/拒发，自动跳过避免触发风控",
            );
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        };
        let acc = acc_ref.clone();

        let lease = match mgr.history_pool.acquire_task_session(&acc, &settings).await {
            Ok(l) => l,
            Err(e) => {
                let msg = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                seq += 1;
                mgr.record_item(
                    &task.id,
                    &item_key,
                    seq,
                    &acc.display_label(),
                    &target.group_title,
                    "失败",
                    &format!("连接发布账号失败: {msg}"),
                );
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                continue;
            }
        };

        let cached_ah = mgr
            .storage
            .get_joined_groups_cache(&acc.id)
            .ok()
            .flatten()
            .and_then(|(_, _, _, gs)| gs.into_iter().find(|g| g.id == target.group_id).and_then(|g| g.access_hash));
        let peer_ref = match peer_ref_from_parts(target.group_id, cached_ah.or(target.access_hash)) {
            Some(p) => Some(p),
            None => load_dialog_map(lease.client(), cancel)
                .await
                .ok()
                .and_then(|m| m.get(&target.group_id).map(|(_, p)| *p)),
        };
        let Some(peer_ref) = peer_ref else {
            seq += 1;
            mgr.record_item(
                &task.id,
                &item_key,
                seq,
                &acc.display_label(),
                &target.group_title,
                "失败",
                "发布账号未加入该目标群组或缺少访问哈希，请先刷新群组缓存",
            );
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        };

        let topic_reply_id = target.topic_id.filter(|&id| id > 0);
        let mut first_sent_id: i32 = 0;
        let mut send_err: Option<String> = None;
        let mut sent_with_cover = false;

        // 1) 若存在封面图且正文单条 ≤1000 UTF-16，直接图文单条合并发送；否则先发封面头图，再按段连发正文
        if let Some(ref img_bytes) = cover_bytes_opt {
            let can_inline_caption =
                digest_chunks.len() == 1 && digest_chunks[0].encode_utf16().count() <= 1000;
            let cap_text = if can_inline_caption {
                digest_chunks[0].clone()
            } else {
                role.collector_header_title
                    .trim()
                    .replace("{{date}}", &today_str)
                    .replace("{{time}}", &time_str)
                    .chars()
                    .take(180)
                    .collect()
            };
            if let Ok(Ok((mid, _))) = tokio::time::timeout(
                Duration::from_secs(25),
                send_photo_with_cache(
                    lease.client(),
                    peer_ref,
                    &cap_text,
                    if can_inline_caption { &parse_mode_used } else { "plain" },
                    "daily_digest_cover.jpg",
                    img_bytes,
                    None,
                    topic_reply_id,
                    role.collector_no_webpage,
                    role.collector_silent,
                ),
            )
            .await
            {
                first_sent_id = mid;
                sent_with_cover = true;
                if can_inline_caption {
                    // 单条图文已完整发出
                } else {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
            }
        }

        let need_text_chunks = !(sent_with_cover
            && digest_chunks.len() == 1
            && digest_chunks[0].encode_utf16().count() <= 1000);
        if need_text_chunks {
            for (c_idx, chunk_text) in digest_chunks.iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                let mut input = apply_message_options(
                    build_formatted_message(chunk_text, &parse_mode_used),
                    role.collector_no_webpage,
                    role.collector_silent,
                );
                if topic_reply_id.is_some() {
                    input = input.reply_to(topic_reply_id);
                }
                match tokio::time::timeout(
                    Duration::from_secs(20),
                    lease.client().send_message(peer_ref, input),
                )
                .await
                {
                    Ok(Ok(sent)) => {
                        if first_sent_id == 0 {
                            first_sent_id = sent.id();
                        }
                        if c_idx + 1 < digest_chunks.len() {
                            tokio::time::sleep(Duration::from_millis(800)).await;
                        }
                    }
                    Ok(Err(e)) => {
                        let mut msg = safe_invocation_error(&e);
                        if is_auth_invalid_error(&e)
                            || is_account_frozen_error(&e)
                            || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                        {
                            lease.invalidate().await;
                        }
                        if crate::error::should_auto_leave_on_send_error(&e) {
                            let _ = mgr
                                .storage
                                .record_engage_write_block(&acc.id, target.group_id, &msg);
                            write_blocks.insert(
                                (acc.id.clone(), target.group_id),
                                (chrono::Utc::now().timestamp(), msg.clone()),
                            );
                            msg.push_str("（已记入7日禁言账本，后续自动避开该号发此群）");
                        }
                        mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                        send_err = Some(msg);
                        break;
                    }
                    Err(_) => {
                        send_err = Some("发布日报消息超时 (20s)".to_string());
                        break;
                    }
                }
            }
        }

        if let Some(msg) = send_err {
            seq += 1;
            mgr.record_item(
                &task.id,
                &item_key,
                seq,
                &acc.display_label(),
                &target.group_title,
                "失败",
                &msg,
            );
        } else if first_sent_id > 0 || sent_with_cover {
            let _ = mgr
                .storage
                .clear_engage_write_blocks(&[(acc.id.clone(), target.group_id)]);
            write_blocks.remove(&(acc.id.clone(), target.group_id));
            let _ = mgr.storage.increment_daily_quota(
                &acc.id,
                &today_str,
                DailyQuotaKind::Broadcast,
                1,
            );
            let pinned_note = if role.collector_pin_after_send && first_sent_id > 0 {
                if pin_dialog_message(lease.client(), peer_ref, first_sent_id, false, true, false)
                    .await
                    .is_ok()
                {
                    " · 已置顶"
                } else {
                    " · 置顶跳过（无权限）"
                }
            } else {
                ""
            };
            let part_note = if digest_chunks.len() > 1 {
                format!(" · 分 {} 条发出", digest_chunks.len())
            } else {
                String::new()
            };
            let cover_note = if sent_with_cover { " · 含封面图" } else { "" };
            seq += 1;
            mgr.record_item(
                &task.id,
                &item_key,
                seq,
                &acc.display_label(),
                &target.group_title,
                "成功",
                &format!(
                    "已发布 {} 条资讯简报（{}）{cover_note}{part_note}{pinned_note}",
                    item_count,
                    if used_ai { "AI 整理" } else { "模板直发" }
                ),
            );
        }
        mgr.recount_task_from_items(task);
        mgr.save_task_snapshot(task);

        if idx + 1 < target_groups.len() && !cancel.is_cancelled() {
            if !sleep_with_countdown(5, cancel, |rem| {
                task.countdown = format!("下一个目标群等待 {rem}s");
                mgr.emit_task_countdown(task);
            })
            .await
            {
                break;
            }
        }
    }

    mgr.recount_task_from_items(task);
    let mut extra_channel_notes: Vec<String> = Vec::new();
    if task.succeeded > 0 {
        let _ = mgr
            .storage
            .record_role_digest_seen(&role.id, &sent_fingerprints);
        if let Some(mut d) = approved_draft {
            d.status = "published".to_string();
            d.published_at = now_str();
            let _ = mgr.storage.upsert_role_digest_draft(&d);
        }
        // 可选多渠道联动 1：推送至系统出站 Webhook
        if role.collector_notify_webhook {
            crate::notify::emit_business_event_async(
                Arc::clone(&mgr.storage),
                "role_digest_published",
                serde_json::json!({
                    "role_id": role.id,
                    "role_name": role.name,
                    "item_count": item_count,
                    "used_ai": used_ai,
                    "groups_succeeded": task.succeeded,
                    "groups_total": target_groups.len(),
                    "digest_text": digest_text,
                }),
            );
            extra_channel_notes.push("已推 Webhook".to_string());
        }
        // 可选多渠道联动 2：同步推送一份至指定托管 Telegram Bot 的活跃订阅者（最多 200 位，限速防 429）
        let bot_id_clean = role.collector_notify_bot_id.trim();
        if !bot_id_clean.is_empty() && !cancel.is_cancelled() {
            if let Ok(Some(bot)) = mgr.storage.get_managed_bot(bot_id_clean) {
                if bot.status == "Token异常" || bot.token.trim().is_empty() {
                    extra_channel_notes.push(format!("Bot「{}」Token异常已跳过", bot.name));
                } else {
                    let subs = mgr
                        .storage
                        .list_bot_subscribers(&bot.id)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|s| !s.blocked)
                        .take(200)
                        .collect::<Vec<_>>();
                    let mut bot_ok = 0usize;
                    let mut bot_sent_msgs = 0u64;
                    let mut bot_blocked_newly = 0usize;
                    let mut bot_migrated = 0usize;
                    let mut bot_token_revoked = false;
                    let bot_photo_opt = if !cover_url_clean.is_empty()
                        && digest_chunks.len() == 1
                        && digest_chunks[0].encode_utf16().count() <= 1000
                    {
                        Some(cover_url_clean.as_str())
                    } else {
                        None
                    };
                    for sub in subs {
                        if cancel.is_cancelled() || bot_token_revoked {
                            break;
                        }
                        let mut sub_ok = false;
                        let mut active_chat_id = sub.chat_id;
                        for (c_idx, chunk_text) in digest_chunks.iter().enumerate() {
                            let photo_for_chunk = if c_idx == 0 {
                                bot_photo_opt.map(str::to_string)
                            } else {
                                None
                            };
                            let Some((send_res, effective_chat_id)) =
                                crate::api::bots::send_bot_to_subscriber_resilient(
                                    cancel,
                                    &mgr.storage,
                                    &bot.id,
                                    active_chat_id,
                                    |target_str| {
                                        let settings_c = settings.clone();
                                        let token_c = bot.token.clone();
                                        let chunk_c = chunk_text.clone();
                                        let parse_mode_c = parse_mode_used.clone();
                                        let photo_c = photo_for_chunk.clone();
                                        let no_webpage = role.collector_no_webpage;
                                        let silent = role.collector_silent;
                                        async move {
                                            crate::telegram::bot_ops::send_bot_message_with_markup(
                                                &settings_c,
                                                &token_c,
                                                &target_str,
                                                &chunk_c,
                                                &parse_mode_c,
                                                photo_c.as_deref(),
                                                None,
                                                no_webpage,
                                                silent,
                                                false,
                                            )
                                            .await
                                        }
                                    },
                                )
                                .await
                            else {
                                break;
                            };
                            if effective_chat_id != active_chat_id {
                                bot_migrated += 1;
                                active_chat_id = effective_chat_id;
                            }
                            match send_res {
                                Ok(_) => {
                                    sub_ok = true;
                                    bot_sent_msgs = bot_sent_msgs.saturating_add(1);
                                }
                                Err(err) => {
                                    if err.code == 401 {
                                        crate::api::bots::mark_bot_token_unauthorized(
                                            &mgr.storage,
                                            &bot.id,
                                            &err.description,
                                        );
                                        bot_token_revoked = true;
                                        mgr.append_log(
                                            "-",
                                            "信息收集 Bot 同步",
                                            "失败",
                                            &format!(
                                                "Bot「{}」Token 失效 (401)，已自动标记异常并中止余下分发：{}",
                                                bot.name, err.description
                                            ),
                                        );
                                    } else if err.code == 403 {
                                        bot_blocked_newly += 1;
                                        let _ = mgr.storage.mark_bot_subscriber_blocked(
                                            &bot.id,
                                            effective_chat_id,
                                            true,
                                        );
                                    }
                                    break;
                                }
                            }
                        }
                        if sub_ok {
                            bot_ok += 1;
                        }
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_millis(60)) => {}
                        }
                    }
                    if bot_sent_msgs > 0 {
                        let _ = mgr.storage.update_managed_bot_in_place(&bot.id, |b| {
                            b.total_sent = b.total_sent.saturating_add(bot_sent_msgs);
                            b.updated_at = now_str();
                        });
                    }
                    let mut detail_tags = Vec::new();
                    if bot_migrated > 0 {
                        detail_tags.push(format!("超级群升级 {}", bot_migrated));
                    }
                    if bot_blocked_newly > 0 {
                        detail_tags.push(format!("标记失效 {}", bot_blocked_newly));
                    }
                    if bot_token_revoked {
                        detail_tags.push("Token 401 中止".to_string());
                    }
                    if detail_tags.is_empty() {
                        extra_channel_notes.push(format!("Bot「{}」同步 {} 人", bot.name, bot_ok));
                    } else {
                        extra_channel_notes.push(format!(
                            "Bot「{}」同步 {} 人（{}）",
                            bot.name,
                            bot_ok,
                            detail_tags.join(" · ")
                        ));
                    }
                }
            }
        }
        // 可选多渠道联动 3：同步分发至已接入的全渠道社媒收件箱（企业微信群机器人 / QQ / WhatsApp / LINE / Custom API）
        if !role.collector_notify_omni_inbox_ids.is_empty() && !cancel.is_cancelled() {
            let plain_digest = strip_telegram_html_for_plain_push(&digest_text, &parse_mode_used);
            let mut omni_ok_inboxes = 0usize;
            let mut omni_sent_targets = 0usize;
            let mut omni_fail_inboxes = 0usize;
            let all_cibs = mgr.storage.list_omni_contact_inboxes().unwrap_or_default();
            for raw_iid in role.collector_notify_omni_inbox_ids.iter().take(10) {
                if cancel.is_cancelled() {
                    break;
                }
                let iid = raw_iid.trim();
                if iid.is_empty() {
                    continue;
                }
                let Ok(Some(inbox)) = mgr.storage.get_omni_inbox(iid) else {
                    continue;
                };
                if !inbox.enabled || inbox.channel_type == crate::models::OmniChannelType::WebWidget {
                    continue;
                }
                let targets: Vec<String> = if inbox.channel_type
                    == crate::models::OmniChannelType::Wecom
                    && !inbox.config.webhook_url.trim().is_empty()
                {
                    vec!["wecom_group_robot".to_string()]
                } else {
                    let mut seen_t = HashSet::new();
                    all_cibs
                        .iter()
                        .filter(|ci| ci.inbox_id == inbox.id)
                        .map(|ci| ci.source_id.clone())
                        .filter(|s| !s.trim().is_empty() && seen_t.insert(s.clone()))
                        .take(50)
                        .collect()
                };
                if targets.is_empty() {
                    continue;
                }
                let dummy_conv = crate::models::OmniConversation {
                    id: String::new(),
                    inbox_id: inbox.id.clone(),
                    channel_type: inbox.channel_type,
                    contact_id: String::new(),
                    contact_inbox_id: String::new(),
                    source_id: String::new(),
                    status: "open".to_string(),
                    priority: "none".to_string(),
                    assignee: String::new(),
                    labels: Vec::new(),
                    unread_count: 0,
                    snooze_until: String::new(),
                    first_reply_at: String::new(),
                    last_incoming_at: String::new(),
                    last_message_at: String::new(),
                    last_message_preview: String::new(),
                    last_ai_replied_at: 0,
                    csat_rating: None,
                    csat_feedback: String::new(),
                    created_at: String::new(),
                    updated_at: String::new(),
                };
                let mut inbox_ok = 0usize;
                let mut last_err = String::new();
                for tgt in targets {
                    if cancel.is_cancelled() {
                        break;
                    }
                    match crate::channels::dispatch_outbound_message(
                        &settings,
                        &inbox,
                        &tgt,
                        &plain_digest,
                        &[],
                        &dummy_conv,
                        None,
                    )
                    .await
                    {
                        Ok(_) => {
                            inbox_ok += 1;
                            omni_sent_targets += 1;
                        }
                        Err(e) => {
                            last_err = e;
                        }
                    }
                }
                if inbox_ok > 0 {
                    omni_ok_inboxes += 1;
                    mgr.storage.bump_omni_inbox_stats(
                        &inbox.id,
                        0,
                        inbox_ok as u64,
                        Some("正常"),
                        Some(""),
                    );
                } else {
                    omni_fail_inboxes += 1;
                    if !last_err.is_empty() {
                        mgr.storage.bump_omni_inbox_stats(
                            &inbox.id,
                            0,
                            0,
                            None,
                            Some(&last_err),
                        );
                    }
                }
            }
            if omni_ok_inboxes > 0 || omni_fail_inboxes > 0 {
                extra_channel_notes.push(format!(
                    "全渠道同步 {omni_ok_inboxes} 通道({omni_sent_targets}目标){}",
                    if omni_fail_inboxes > 0 {
                        format!(" · 失败 {omni_fail_inboxes}")
                    } else {
                        String::new()
                    }
                ));
            }
        }
    }
    // 跨角色接力编排：早报成功发出后延迟自动唤醒绑定的气氛活跃员顺势围绕早报内容暖场
    if task.succeeded > 0 && !cancel.is_cancelled() && !role.collector_followup_role_id.trim().is_empty() {
        let follow_id = role.collector_followup_role_id.trim().to_string();
        let delay_secs = role.collector_followup_delay_secs.clamp(30, 1800);
        let seed_excerpt: String = digest_text.chars().take(600).collect();
        let mgr_clone = Arc::clone(mgr);
        let cancel_clone = cancel.clone();
        let src_role_name = role.name.clone();
        extra_channel_notes.push(format!("已预约 {}s 后接力暖群", delay_secs));
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel_clone.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
            }
            if cancel_clone.is_cancelled() {
                return;
            }
            let Ok(Some(eng_role)) = mgr_clone.storage.get_account_role(&follow_id) else {
                return;
            };
            if !eng_role.enabled || eng_role.role_type != "engager" {
                return;
            }
            match start_account_role_task_with_seed(
                &mgr_clone.storage,
                &mgr_clone,
                &eng_role,
                "collector_chain",
                None,
                Some(seed_excerpt),
            ) {
                Ok(t) => {
                    mgr_clone.append_log(
                        "-",
                        "早报联动暖群",
                        "成功",
                        &format!(
                            "收集员「{src_role_name}」自动接力触发活跃员「{}」（任务 {}）",
                            eng_role.name,
                            &t.id[..8.min(t.id.len())]
                        ),
                    );
                }
                Err(e) => {
                    mgr_clone.append_log(
                        "-",
                        "早报联动暖群",
                        "跳过",
                        &format!("触发活跃员「{}」跳过: {e}", eng_role.name),
                    );
                }
            }
        });
    }

    let final_status = if cancel.is_cancelled() {
        "已停止"
    } else if task.succeeded == 0 && task.failed > 0 {
        "异常结束"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    let ai_suffix = ai_note.map(|n| format!("（{n}）")).unwrap_or_default();
    let dedup_suffix = if dedup_skipped > 0 {
        format!(" · 去重跳过 {dedup_skipped} 条")
    } else {
        String::new()
    };
    let extra_suffix = if extra_channel_notes.is_empty() {
        String::new()
    } else {
        format!(" · {}", extra_channel_notes.join(" / "))
    };
    let summary = format!(
        "角色「{}」汇总 {} 条新资讯（{}）并发布 {}/{} 个群{dedup_suffix}{extra_suffix}{ai_suffix}",
        role.name,
        item_count,
        if used_ai { "AI简报" } else { "模板直发" },
        task.succeeded,
        target_groups.len()
    );
    let _ = mgr.storage.update_account_role_in_place(&role.id, |r| {
        r.last_status = summary.clone();
        r.updated_at = now_str();
    });
    mgr.append_log("-", "每日信息收集发布", final_status, &summary);
    mgr.finish_worker(task, final_status, &summary);
}

/// 为每日信息收集员挑选当前目标群最合适的发布账号：
/// 1) 优先使用目标显式指定且未被 7 日禁言账本拦截的健康号；
/// 2) 否则在已加该群且未禁言的同角色健康号中按索引轮询补位；
/// 3) 若缓存尚未刷新，回退至任意未禁言健康号；
/// 4) 若角色下所有健康号近 7 日在该群均被禁言，返回 `None` 跳过发送避免重复撞风控。
pub(crate) fn pick_collector_publish_account<'a>(
    healthy_accounts: &'a [AccountRecord],
    target_account_id: &str,
    group_id: i64,
    idx: usize,
    write_blocks: &HashMap<(String, i64), (i64, String)>,
    joined_by_acc: &HashMap<String, HashSet<i64>>,
) -> Option<&'a AccountRecord> {
    let is_blocked = |a: &AccountRecord| write_blocks.contains_key(&(a.id.clone(), group_id));
    if !target_account_id.is_empty() {
        if let Some(a) = healthy_accounts
            .iter()
            .find(|a| a.id == target_account_id && !is_blocked(a))
        {
            return Some(a);
        }
    }
    let joined_unblocked: Vec<&AccountRecord> = healthy_accounts
        .iter()
        .filter(|a| {
            !is_blocked(a)
                && joined_by_acc
                    .get(&a.id)
                    .is_some_and(|set| set.contains(&group_id))
        })
        .collect();
    if !joined_unblocked.is_empty() {
        return Some(joined_unblocked[idx % joined_unblocked.len()]);
    }
    let any_unblocked: Vec<&AccountRecord> = healthy_accounts
        .iter()
        .filter(|a| !is_blocked(a))
        .collect();
    if !any_unblocked.is_empty() {
        return Some(any_unblocked[idx % any_unblocked.len()]);
    }
    None
}
