//! 后台常驻调度器与活跃发送时段窗口计算模块。
//!
//! 每 20 秒执行一次轻量化巡检，统一承担以下 4 类职责：
//! 1. 到期触发一次性或每日循环定时任务（群发、登录检测、双向检测）；
//! 2. 每小时自动清理超额历史日志（默认保留最新 50,000 条）与过期/超容媒体缓存；
//! 3. 主动回收闲置超过 180 秒的聊天连接池会话，降低 `AUTH_KEY_DUPLICATED` 风险；
//! 4. 清理过期的交互式手机号登录临时会话，防止内存与连接泄漏。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{Datelike, Duration as ChronoDuration, Local, NaiveDateTime, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::config::AppConfig;
use crate::models::{AccountRecord, DialogNoteRecord, ScheduledJob, TaskKind};
use crate::storage::{Storage, clean_cache_dirs_with_protected, now_str};
use crate::tasks::TaskManager;
use crate::tasks::workers::{
    AccountIdsTaskConfig, BroadcastTaskConfig, DirectTaskConfig, JoinGroupsTaskConfig,
    ProxyCheckTaskConfig, WarmupTaskConfig,
};
use crate::telegram::account_ops::PhoneLoginManager;
use crate::telegram::history_ops::HistoryClientPool;

/// 判断当前本地时间是否落在 `[active_start, active_end]` 活跃窗口内。
/// 支持跨午夜区间（例如 `22:00` → `06:00`）；任一边界为空时默认全天允许。
pub fn is_within_active_window(
    active_start: Option<&str>,
    active_end: Option<&str>,
    now_time: NaiveTime,
) -> bool {
    let Some(s_str) = active_start.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some(e_str) = active_end.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let (Ok(start), Ok(end)) = (
        NaiveTime::parse_from_str(s_str, "%H:%M"),
        NaiveTime::parse_from_str(e_str, "%H:%M"),
    ) else {
        return true;
    };

    if start == end {
        return true;
    }
    if start < end {
        now_time >= start && now_time <= end
    } else {
        // Overnight window: e.g. 22:00 .. 06:00
        now_time >= start || now_time <= end
    }
}

/// 计算当前时间距离下一次活跃窗口起始点 `active_start` 还剩多少秒（至少返回 5 秒）。
pub fn seconds_until_window_start(active_start: &str, now_time: NaiveTime) -> u64 {
    let Ok(start) = NaiveTime::parse_from_str(active_start.trim(), "%H:%M") else {
        return 60;
    };
    let now_s = now_time.num_seconds_from_midnight() as i64;
    let start_s = start.num_seconds_from_midnight() as i64;
    let diff = if start_s > now_s {
        start_s - now_s
    } else {
        86400 - now_s + start_s
    };
    (diff as u64).max(5)
}

/// 解析账号记录中的解限时间字符串（`YYYY-MM-DD HH:MM` 或 `YYYY-MM-DD`）。
pub fn parse_restriction_until(raw: &str) -> Option<NaiveDateTime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
    {
        return Some(dt);
    }
    chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
}

/// 筛选临时双向受限已到达或超过预计解限时间的账号 ID（排除已登录失效或永久受限账号）。
pub fn find_expired_restricted_accounts(
    accounts: &[AccountRecord],
    now_dt: NaiveDateTime,
) -> Vec<String> {
    accounts
        .iter()
        .filter(|a| {
            a.status != "登录失效"
                && a.status != "疑似冻结"
                && crate::models::is_temporary_restricted_account_status(&a.restriction_status)
                && parse_restriction_until(&a.restriction_until)
                    .map(|until| now_dt >= until)
                    .unwrap_or(false)
        })
        .map(|a| a.id.clone())
        .collect()
}

/// 纯函数：根据新号当前孵化天数与毕业周期，计算渐进式养号强度 `(浏览频道数, 点赞表态概率%)`：
/// - 第 0–2 天（静默期）：仅浏览 2 个频道、0% 点赞表态；
/// - 第 3 天至半程（轻度期）：浏览 3 个频道、25% 轻度点赞表态；
/// - 后期至毕业前（成熟期）：浏览 4 个频道、50% 正常互动。
pub fn compute_progressive_nurture_stage(age_days: i64, graduate_days: u32) -> (usize, u8) {
    let grad = i64::from(graduate_days.clamp(1, 90));
    if age_days <= 2 {
        (2, 0)
    } else if age_days < (grad / 2).max(4) {
        (3, 25)
    } else {
        (4, 50)
    }
}

/// 纯函数：筛选携带孵化标签、已连续健康运行满 `auto_nurture_graduate_days` 天且无登录失效/冻结/双向受限的新号，准备自动毕业转正。
pub fn find_accounts_ready_to_graduate(
    accounts: &[AccountRecord],
    settings: &crate::models::AppSettings,
    now_dt: NaiveDateTime,
) -> Vec<AccountRecord> {
    let nurture_tag = settings.auto_nurture_tag.trim().trim_start_matches('#').trim();
    if nurture_tag.is_empty() {
        return Vec::new();
    }
    let need_days = i64::from(settings.auto_nurture_graduate_days.clamp(1, 90));
    accounts
        .iter()
        .filter(|a| {
            a.status == "可用"
                && !crate::models::is_restricted_account_status(&a.restriction_status)
                && a.tags.iter().any(|t| {
                    t.trim()
                        .trim_start_matches('#')
                        .trim()
                        .eq_ignore_ascii_case(nurture_tag)
                })
                && NaiveDateTime::parse_from_str(a.created_at.trim(), "%Y-%m-%d %H:%M:%S")
                    .map(|created| (now_dt - created).num_days() >= need_days)
                    .unwrap_or(false)
        })
        .cloned()
        .collect()
}

/// 执行一轮「新号渐进式孵化与满天自动毕业验收」：
/// 1. 将满足健康天数要求的新号自动摘除 `#孵化中` 标签并挂上 `#已转正` 标签；
/// 2. 若 `trigger_warmup == true` 且仍有健康孵化中账号且当前无在跑养号任务，按最保守龄段自动启动渐进式养号任务。
pub fn run_auto_nurture_cycle(
    storage: &Storage,
    tasks: &Arc<TaskManager>,
    trigger_warmup: bool,
    now_dt: NaiveDateTime,
) -> crate::error::AppResult<serde_json::Value> {
    let settings = storage.get_settings()?;
    let nurture_tag = settings
        .auto_nurture_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .to_string();
    let grad_tag = settings
        .auto_nurture_graduate_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .to_string();
    let accounts = storage.list_accounts()?;
    let ready = find_accounts_ready_to_graduate(&accounts, &settings, now_dt);

    let mut graduated_ids: Vec<String> = Vec::new();
    let mut graduated_labels: Vec<String> = Vec::new();
    let now_s = now_str();
    for mut acc in ready {
        acc.tags.retain(|t| {
            !t.trim()
                .trim_start_matches('#')
                .trim()
                .eq_ignore_ascii_case(&nurture_tag)
        });
        if !grad_tag.is_empty()
            && !acc
                .tags
                .iter()
                .any(|t| t.trim().trim_start_matches('#').trim().eq_ignore_ascii_case(&grad_tag))
            && acc.tags.len() < 12
        {
            acc.tags.push(grad_tag.clone());
        }
        acc.updated_at = now_s.clone();
        if storage.upsert_account(&acc).is_ok() {
            tasks.emit_account(&acc);
            graduated_labels.push(acc.display_label());
            graduated_ids.push(acc.id.clone());
        }
    }
    if !graduated_ids.is_empty() {
        let note = format!(
            "{} 个新号满 {} 天健康无受限，已自动摘除 #{} {}：{}",
            graduated_ids.len(),
            settings.auto_nurture_graduate_days.clamp(1, 90),
            nurture_tag,
            if grad_tag.is_empty() {
                "转正毕业".to_string()
            } else {
                format!("并转正打标 #{grad_tag}")
            },
            graduated_labels
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join("、")
        );
        tasks.append_log("-", "新号自动毕业转正", "成功", &note);
        tasks.notify_alert("task_done", "新号孵化自动转正毕业".to_string(), note);
        crate::notify::emit_business_event_async(
            Arc::clone(&tasks.storage),
            "account_graduated",
            json!({
                "source": "auto_nurture",
                "graduated_count": graduated_ids.len(),
                "graduated_ids": graduated_ids,
                "graduated_labels": graduated_labels,
                "nurture_tag": nurture_tag,
                "graduate_tag": grad_tag,
                "graduate_days": settings.auto_nurture_graduate_days.clamp(1, 90),
            }),
        );
    }

    // 筛选仍处于孵化期且健康的账号
    let refreshed = storage.list_accounts()?;
    let mut remaining_ids: Vec<String> = Vec::new();
    let mut min_age_days: i64 = 999;
    for a in &refreshed {
        if matches!(a.status.as_str(), "登录失效" | "疑似冻结") {
            continue;
        }
        let has_nurture = !nurture_tag.is_empty()
            && a.tags.iter().any(|t| {
                t.trim()
                    .trim_start_matches('#')
                    .trim()
                    .eq_ignore_ascii_case(&nurture_tag)
            });
        if has_nurture {
            remaining_ids.push(a.id.clone());
            let age = NaiveDateTime::parse_from_str(a.created_at.trim(), "%Y-%m-%d %H:%M:%S")
                .map(|c| (now_dt - c).num_days().max(0))
                .unwrap_or(0);
            if age < min_age_days {
                min_age_days = age;
            }
        }
    }
    if remaining_ids.is_empty() {
        min_age_days = 0;
    }
    let (stage_channels, stage_react_prob) =
        compute_progressive_nurture_stage(min_age_days, settings.auto_nurture_graduate_days);

    let mut warmup_task_id: Option<String> = None;
    if trigger_warmup && !remaining_ids.is_empty() {
        let warmup_running = storage
            .list_tasks(None)
            .unwrap_or_default()
            .into_iter()
            .any(|t| {
                t.kind == TaskKind::Warmup
                    && matches!(t.status.as_str(), "执行中" | "等待中" | "正在停止")
            });
        if !warmup_running {
            let channels = if settings.auto_nurture_channels.is_empty() {
                vec!["@telegram".to_string(), "@durov".to_string()]
            } else {
                settings.auto_nurture_channels.clone()
            };
            let cfg = WarmupTaskConfig {
                account_ids: remaining_ids.clone(),
                account_tags: Vec::new(),
                channel_links: channels,
                channels_per_run: stage_channels,
                read_messages: true,
                send_reactions: stage_react_prob > 0,
                reaction_probability: stage_react_prob,
                reaction_emojis: vec!["👍".into(), "🔥".into(), "❤️".into(), "👏".into()],
                browse_joined_groups: min_age_days >= 3,
                save_note_to_self: false,
                self_messages: Vec::new(),
                enable_p2p_chat: false,
                p2p_messages: Vec::new(),
                concurrency: 1,
                action_interval_min: 6,
                action_interval_max: 15,
                account_interval: 10,
                graduate_after_runs: 0,
                graduate_remove_tag: String::new(),
                graduate_add_tag: String::new(),
            };
            if let Ok(val) = serde_json::to_value(&cfg) {
                let tname = format!(
                    "[自动孵化] 渐进养号 ({}号 · 浏览{}频道/表态{}%)",
                    remaining_ids.len(),
                    stage_channels,
                    stage_react_prob
                );
                if let Ok(t) = tasks.start_task(tname, TaskKind::Warmup, val, remaining_ids.len()) {
                    warmup_task_id = Some(t.id);
                }
            }
        }
    }

    Ok(json!({
        "ok": true,
        "nurture_tag": nurture_tag,
        "graduate_tag": grad_tag,
        "graduate_days": settings.auto_nurture_graduate_days.clamp(1, 90),
        "graduated_count": graduated_ids.len(),
        "graduated_ids": graduated_ids,
        "remaining_nurture_count": remaining_ids.len(),
        "stage_channels": stage_channels,
        "stage_react_prob": stage_react_prob,
        "warmup_task_id": warmup_task_id,
    }))
}

/// 解析客服会话回访提醒时间（支持 `YYYY-MM-DD HH:MM`、`YYYY-MM-DDTHH:MM`、`YYYY-MM-DD HH:MM:SS` 与 `YYYY-MM-DD`）。
pub fn parse_follow_up_at(raw: &str) -> Option<NaiveDateTime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('T', " ");
    if let Ok(dt) = NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S"))
    {
        return Some(dt);
    }
    chrono::NaiveDate::parse_from_str(&normalized, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
}

/// 生成单条回访提醒的幂等去重键（同一会话改期后会生成新键，允许重新触发提醒）。
pub fn follow_up_dedup_key(note: &DialogNoteRecord) -> String {
    format!(
        "{}:{}:{}",
        note.account_id,
        note.dialog_id,
        note.follow_up_at.trim()
    )
}

/// 筛选当前已到期且尚未推送提醒的未完结客服回访记录（`status != "resolved"`）。
pub fn find_due_dialog_follow_ups(
    notes: &[DialogNoteRecord],
    now_dt: NaiveDateTime,
    notified_keys: &HashSet<String>,
) -> Vec<DialogNoteRecord> {
    notes
        .iter()
        .filter(|n| {
            n.status != "resolved"
                && !n.follow_up_at.trim().is_empty()
                && parse_follow_up_at(&n.follow_up_at)
                    .map(|dt| now_dt >= dt)
                    .unwrap_or(false)
                && !notified_keys.contains(&follow_up_dedup_key(n))
        })
        .cloned()
        .collect()
}

/// 生成单条全渠道 SLA 超时告警的幂等去重键（客户发出新来信时会更新 `last_incoming_at`，允许新一轮超时告警）。
pub fn omni_sla_dedup_key(conv: &crate::models::OmniConversation) -> String {
    let ts = if !conv.last_incoming_at.trim().is_empty() {
        conv.last_incoming_at.trim()
    } else {
        conv.last_message_at.trim()
    };
    format!("{}:{ts}", conv.id)
}

/// 筛选当前处于开放状态（`open`）、仍有未读客户来信（`unread_count > 0`）且等待回复时长超过 `threshold_mins` 分钟的超时全渠道会话。
pub fn find_overdue_omni_conversations(
    convs: &[crate::models::OmniConversation],
    now_dt: NaiveDateTime,
    threshold_mins: i64,
    notified_keys: &HashSet<String>,
) -> Vec<(crate::models::OmniConversation, i64)> {
    let min_wait = threshold_mins.max(5);
    let mut out = Vec::new();
    for c in convs {
        if c.status != "open" || c.unread_count == 0 {
            continue;
        }
        let ts_raw = if !c.last_incoming_at.trim().is_empty() {
            c.last_incoming_at.trim()
        } else {
            c.last_message_at.trim()
        };
        let Some(dt) = parse_follow_up_at(ts_raw) else {
            continue;
        };
        let waited_mins = (now_dt - dt).num_minutes();
        if waited_mins >= min_wait && !notified_keys.contains(&omni_sla_dedup_key(c)) {
            out.push((c.clone(), waited_mins));
        }
    }
    out.sort_by(|a, b| b.1.cmp(&a.1));
    out
}

/// 持久化存储的群发定时自毁（发后 N 秒自动撤回）条目，确保容器重启后仍按期撤回不丢失。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAutoDelete {
    pub account_id: String,
    pub group_id: i64,
    #[serde(default)]
    pub access_hash: Option<i64>,
    pub group_title: String,
    pub msg_id: i32,
    pub delay_secs: u64,
    pub delete_at_ts: i64,
    /// 已执行的瞬态失败退避重试次数（向后兼容旧快照默认 0）
    #[serde(default)]
    pub retries: u8,
}

/// 群发定时自毁失败退避策略：永久性错误不重试；瞬态网络/代理/限流错误按 60s → 180s → 300s 最多重试 3 次。
pub fn auto_delete_retry_backoff_secs(err_msg: &str, current_retries: u8) -> Option<u64> {
    const BACKOFFS: [u64; 3] = [60, 180, 300];
    if (current_retries as usize) >= BACKOFFS.len() {
        return None;
    }
    let upper = err_msg.to_ascii_uppercase();
    let is_permanent = upper.contains("AUTH_KEY")
        || upper.contains("USER_DEACTIVATED")
        || upper.contains("SESSION_REVOKED")
        || upper.contains("SESSION_EXPIRED")
        || upper.contains("FROZEN")
        || upper.contains("CHANNEL_PRIVATE")
        || upper.contains("CHANNEL_INVALID")
        || upper.contains("PEER_ID_INVALID")
        || upper.contains("USER_BANNED_IN_CHANNEL")
        || upper.contains("CHAT_FORBIDDEN")
        || upper.contains("MESSAGE_DELETE_FORBIDDEN")
        || upper.contains("MESSAGE_ID_INVALID")
        || upper.contains("MSG_ID_INVALID")
        || upper.contains("CHAT_ADMIN_REQUIRED")
        || err_msg.contains("登录失效")
        || err_msg.contains("登录已失效")
        || err_msg.contains("登录已被撤销")
        || err_msg.contains("账号已停用")
        || err_msg.contains("冻结")
        || err_msg.contains("封禁")
        || err_msg.contains("无权")
        || err_msg.contains("不存在")
        || err_msg.contains("已被删除")
        || err_msg.contains("已解散")
        || err_msg.contains("目标不可访问")
        || err_msg.contains("已失去访问权限")
        || err_msg.contains("缺少所需管理员权限")
        || err_msg.contains("多处同时使用");
    if is_permanent {
        return None;
    }
    Some(BACKOFFS[current_retries as usize])
}

/// 从错误文案中兜底提取平台限流/慢速模式要求等待秒数（兼容中文「请 N 秒后再试」以及英文 `FLOOD_WAIT_N` / `SLOWMODE_WAIT_N`）。
fn extract_wait_secs_from_err_text(err_msg: &str) -> Option<u64> {
    if let Some(pos) = err_msg.find("请 ") {
        let rest = err_msg[pos + "请 ".len()..].trim_start();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u64>() {
            if n > 0 && rest[digits.len()..].trim_start().starts_with("秒后再试") {
                return Some(n);
            }
        }
    }
    let upper = err_msg.to_ascii_uppercase();
    for marker in ["FLOOD_PREMIUM_WAIT_", "FLOOD_WAIT_", "SLOWMODE_WAIT_"] {
        if let Some(pos) = upper.find(marker) {
            let rest = &upper[pos + marker.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<u64>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// 计算群发定时自毁重试等待秒数：若命中服务端 `FLOOD_WAIT` / `SLOWMODE_WAIT`（或错误文本中包含平台等待提示），
/// 保证下次重试时间严格不早于平台要求秒数 + 5s 缓冲（上限 3600s），避免在冷却期内过早重试白白耗尽重试配额。
pub(crate) fn compute_auto_delete_retry_secs(
    err_msg: &str,
    flood_wait_secs: Option<u64>,
    current_retries: u8,
) -> Option<u64> {
    let base = auto_delete_retry_backoff_secs(err_msg, current_retries)?;
    let effective_wait = flood_wait_secs
        .filter(|&fw| fw > 0)
        .or_else(|| extract_wait_secs_from_err_text(err_msg));
    match effective_wait {
        Some(fw) if fw > 0 => Some(base.max(fw.saturating_add(5)).min(3600)),
        _ => Some(base),
    }
}

static PENDING_AUTO_DELETE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
pub(crate) const PENDING_AUTO_DELETES_META_KEY: &str = "pending_auto_deletes_json";

pub(crate) fn pending_auto_delete_lock() -> &'static Mutex<()> {
    PENDING_AUTO_DELETE_LOCK.get_or_init(|| Mutex::new(()))
}

/// 纯函数：合并去重持久化待自毁队列（按 `(account_id, group_id, msg_id)` 去重；冲突时保留更早的 `delete_at_ts`；过滤空账号或非法消息 ID；上限 5000 条）。
pub(crate) fn merge_pending_auto_deletes_list(
    mut existing: Vec<PendingAutoDelete>,
    incoming: &[PendingAutoDelete],
) -> (Vec<PendingAutoDelete>, usize) {
    let mut valid_count = 0usize;
    for item in incoming {
        if item.account_id.trim().is_empty()
            || item.group_id == 0
            || item.group_id == i64::MIN
            || item.msg_id <= 0
        {
            continue;
        }
        valid_count += 1;
        if let Some(pos) = existing.iter().position(|x| {
            x.account_id == item.account_id
                && x.group_id == item.group_id
                && x.msg_id == item.msg_id
        }) {
            if item.delete_at_ts < existing[pos].delete_at_ts {
                existing[pos].delete_at_ts = item.delete_at_ts;
            }
            if existing[pos].access_hash.is_none() && item.access_hash.is_some() {
                existing[pos].access_hash = item.access_hash;
            }
            if item.retries > existing[pos].retries {
                existing[pos].retries = item.retries;
            }
        } else {
            existing.push(item.clone());
        }
    }
    existing.sort_by_key(|x| x.delete_at_ts);
    // 按 delete_at_ts 升序排列：最早到期的待撤回项在队首，超限时截断尾部（最远期）以优先保留最紧迫到期条目
    if existing.len() > 5000 {
        existing.truncate(5000);
    }
    (existing, valid_count)
}

/// 幂等合并备份恢复或跨引擎迁移的待自毁队列，确保容器切库/恢复后定时撤回任务不丢失。
pub fn merge_pending_auto_deletes(storage: &Storage, incoming: &[PendingAutoDelete]) -> usize {
    if incoming.is_empty() {
        return 0;
    }
    let _guard = pending_auto_delete_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(raw_opt) = storage.get_meta_value(PENDING_AUTO_DELETES_META_KEY) else {
        return 0;
    };
    let cur: Vec<PendingAutoDelete> = raw_opt
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let (merged, valid_count) = merge_pending_auto_deletes_list(cur, incoming);
    if valid_count > 0 {
        if let Ok(raw) = serde_json::to_string(&merged) {
            if storage
                .set_meta_value(PENDING_AUTO_DELETES_META_KEY, &raw)
                .is_err()
            {
                return 0;
            }
        }
    }
    valid_count
}

/// 优雅停机时将尚未完成撤回的当前条目与批次内剩余条目无损原子回队，避免丢单或误记失败。
pub(crate) fn requeue_auto_deletes_on_shutdown(
    storage: &Storage,
    current: PendingAutoDelete,
    remaining: impl IntoIterator<Item = PendingAutoDelete>,
) -> usize {
    let mut batch = vec![current];
    batch.extend(remaining);
    merge_pending_auto_deletes(storage, &batch)
}

/// 将一条群发定时自毁撤回记录原子写入持久化队列（按 `(account_id, group_id, msg_id)` 去重，上限 5000 条）。
pub fn enqueue_pending_auto_delete(storage: &Storage, entry: PendingAutoDelete) {
    if entry.account_id.trim().is_empty()
        || entry.group_id == 0
        || entry.group_id == i64::MIN
        || entry.msg_id <= 0
    {
        return;
    }
    let lock = PENDING_AUTO_DELETE_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(raw_opt) = storage.get_meta_value(PENDING_AUTO_DELETES_META_KEY) else {
        return;
    };
    let mut list: Vec<PendingAutoDelete> = raw_opt
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    list.retain(|x| {
        !(x.account_id == entry.account_id
            && x.group_id == entry.group_id
            && x.msg_id == entry.msg_id)
    });
    list.push(entry);
    list.sort_by_key(|x| x.delete_at_ts);
    // 截断队尾最远期条目，优先保住即将到期或已逾期的撤回项
    if list.len() > 5000 {
        list.truncate(5000);
    }
    if let Ok(raw) = serde_json::to_string(&list) {
        let _ = storage.set_meta_value(PENDING_AUTO_DELETES_META_KEY, &raw);
    }
}

/// 原子取出当前已到期（`delete_at_ts <= now_ts`）的待撤回群发消息（单批最多 `max_batch` 条）；
/// 若回写剩余队列失败则 fail-closed 返回空列表，防止同一批条目在下次轮询被重复撤回。
pub fn pop_due_auto_deletes(
    storage: &Storage,
    now_ts: i64,
    max_batch: usize,
) -> Vec<PendingAutoDelete> {
    let lock = PENDING_AUTO_DELETE_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(raw_opt) = storage.get_meta_value(PENDING_AUTO_DELETES_META_KEY) else {
        return Vec::new();
    };
    let list: Vec<PendingAutoDelete> = raw_opt
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    if list.is_empty() {
        return Vec::new();
    }
    let mut due = Vec::new();
    let mut remain = Vec::with_capacity(list.len());
    for item in list {
        if item.delete_at_ts <= now_ts && due.len() < max_batch {
            due.push(item);
        } else {
            remain.push(item);
        }
    }
    if !due.is_empty() {
        let Ok(raw) = serde_json::to_string(&remain) else {
            return Vec::new();
        };
        if storage
            .set_meta_value(PENDING_AUTO_DELETES_META_KEY, &raw)
            .is_err()
        {
            return Vec::new();
        }
    }
    due
}

/// 账号被删除时级联清理其残留在持久化待自毁队列中的撤回条目，避免孤儿记录长期虚高监控水位。
pub fn prune_pending_auto_deletes_for_accounts(storage: &Storage, account_ids: &[String]) -> usize {
    if account_ids.is_empty() {
        return 0;
    }
    let id_set: HashSet<&str> = account_ids.iter().map(String::as_str).collect();
    let lock = PENDING_AUTO_DELETE_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(raw_opt) = storage.get_meta_value(PENDING_AUTO_DELETES_META_KEY) else {
        return 0;
    };
    let mut list: Vec<PendingAutoDelete> = raw_opt
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let orig = list.len();
    list.retain(|x| !id_set.contains(x.account_id.as_str()));
    let removed = orig.saturating_sub(list.len());
    if removed > 0 {
        if let Ok(raw) = serde_json::to_string(&list) {
            let _ = storage.set_meta_value(PENDING_AUTO_DELETES_META_KEY, &raw);
        }
    }
    removed
}

/// 零副作用查询当前持久化待撤回队列长度（供 Prometheus / 监控指标采集）。
pub fn pending_auto_delete_count(storage: &Storage) -> usize {
    storage
        .get_meta_value(PENDING_AUTO_DELETES_META_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<PendingAutoDelete>>(&raw).ok())
        .map(|v| v.len())
        .unwrap_or(0)
}

/// 原子读取当前持久化待自毁队列全部条目（按计划撤回时间升序排列），透传底层存储读取错误。
pub fn list_pending_auto_deletes_checked(storage: &Storage) -> crate::error::AppResult<Vec<PendingAutoDelete>> {
    let lock = pending_auto_delete_lock();
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<PendingAutoDelete> = match storage.get_meta_value(PENDING_AUTO_DELETES_META_KEY)? {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).unwrap_or_default(),
        _ => Vec::new(),
    };
    list.sort_by_key(|x| x.delete_at_ts);
    Ok(list)
}

/// 原子读取当前持久化待自毁队列全部条目（按计划撤回时间升序排列）。
#[cfg(test)]
pub fn list_pending_auto_deletes(storage: &Storage) -> Vec<PendingAutoDelete> {
    list_pending_auto_deletes_checked(storage).unwrap_or_default()
}

/// 原子取消指定 `(account_id, group_id, msg_id)` 条目的定时自毁计划，返回 `(移除条数, 剩余条数)`；
/// 透传数据库读写错误，避免写入失败时仍误报取消成功导致消息被意外撤回。
/// 传入空切片时安全返回 `(0, 当前总数)`，绝不误清空队列。
pub fn remove_pending_auto_deletes(
    storage: &Storage,
    keys: &[(String, i64, i32)],
) -> crate::error::AppResult<(usize, usize)> {
    let lock = pending_auto_delete_lock();
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<PendingAutoDelete> = match storage.get_meta_value(PENDING_AUTO_DELETES_META_KEY)? {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).unwrap_or_default(),
        _ => Vec::new(),
    };
    if keys.is_empty() || list.is_empty() {
        return Ok((0, list.len()));
    }
    let key_set: HashSet<(&str, i64, i32)> = keys
        .iter()
        .map(|(aid, gid, mid)| (aid.as_str(), *gid, *mid))
        .collect();
    let orig = list.len();
    list.retain(|x| !key_set.contains(&(x.account_id.as_str(), x.group_id, x.msg_id)));
    let removed = orig.saturating_sub(list.len());
    if removed > 0 {
        let raw = serde_json::to_string(&list)
            .map_err(|e| crate::error::AppError::internal(format!("序列化待自毁队列失败: {e}")))?;
        storage.set_meta_value(PENDING_AUTO_DELETES_META_KEY, &raw)?;
    }
    Ok((removed, list.len()))
}

/// 原子清空全部持久化待自毁队列（已发出消息将保留在群内不再自动撤回），返回实际取消条数并透传底层存储错误。
pub fn clear_pending_auto_deletes(storage: &Storage) -> crate::error::AppResult<usize> {
    let lock = pending_auto_delete_lock();
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let list: Vec<PendingAutoDelete> = match storage.get_meta_value(PENDING_AUTO_DELETES_META_KEY)? {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).unwrap_or_default(),
        _ => Vec::new(),
    };
    let removed = list.len();
    if removed > 0 {
        storage.set_meta_value(PENDING_AUTO_DELETES_META_KEY, "[]")?;
    }
    Ok(removed)
}

/// 持久化 Bot 定时自毁撤回队列条目（跨容器重启零丢失，支持 1 分钟–24 小时自动调用 `deleteMessage` 清理过期活动帖）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingBotAutoDelete {
    pub bot_id: String,
    pub chat_target: String,
    pub message_id: i64,
    pub delete_at_ts: i64,
    #[serde(default)]
    pub retry_count: u8,
}

pub(crate) const PENDING_BOT_AUTO_DELETES_META_KEY: &str = "pending_bot_auto_deletes_json";

pub(crate) fn pending_bot_auto_delete_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// 比较 Bot 待定时自毁队列中的 `chat_target` 是否匹配查询目标（兼容论坛话题后缀 `#thread_id` 与大小写 `@Channel`）：
/// - 指定 `message_id`（单条去重/单条取消）时按基础会话标识比对（Telegram 同一超级群内所有话题共享全局递增 `message_id`），
///   因此入队时带 `#42` 而取消/撤回时传裸 `-1001987654321`（或反之）均可精准命中；
/// - 未指定 `message_id`（按会话批量取消）时：若查询不带 `#thread_id` 则匹配该群全部话题，若查询指定了 `#thread_id` 则仅匹配对应子话题。
pub(crate) fn bot_auto_delete_chat_matches(
    stored: &str,
    query: &str,
    has_message_id: bool,
) -> bool {
    let (s_base, s_tid) = crate::telegram::bot_ops::parse_bot_chat_target_and_thread(stored);
    let (q_base, q_tid) = crate::telegram::bot_ops::parse_bot_chat_target_and_thread(query);
    if s_base.trim().is_empty() || q_base.trim().is_empty() {
        return false;
    }
    if !s_base.trim().eq_ignore_ascii_case(q_base.trim()) {
        return false;
    }
    if has_message_id {
        true
    } else {
        q_tid.is_none() || s_tid == q_tid
    }
}

/// 将一条 Bot 发送的待定时自毁消息原子持久化入队（按 `(bot_id, canonical_chat, message_id)` 去重，队列上限 2000 条）。
pub fn enqueue_pending_bot_auto_delete(storage: &Storage, entry: PendingBotAutoDelete) {
    let bid = entry.bot_id.trim();
    let ct = entry.chat_target.trim();
    if bid.is_empty()
        || entry.message_id <= 0
        || crate::telegram::bot_ops::resolve_bot_api_chat_target(ct).is_err()
    {
        return;
    }
    let normalized = PendingBotAutoDelete {
        bot_id: bid.to_string(),
        chat_target: ct.to_string(),
        message_id: entry.message_id,
        delete_at_ts: entry.delete_at_ts,
        retry_count: entry.retry_count.min(3),
    };
    let _guard = pending_bot_auto_delete_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<PendingBotAutoDelete> = match storage.get_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY) {
        Ok(Some(raw)) if !raw.trim().is_empty() => serde_json::from_str(&raw).unwrap_or_default(),
        _ => Vec::new(),
    };
    if let Some(pos) = list.iter().position(|x| {
        x.bot_id == normalized.bot_id
            && x.message_id == normalized.message_id
            && bot_auto_delete_chat_matches(&x.chat_target, &normalized.chat_target, true)
    }) {
        list[pos] = normalized;
    } else {
        list.push(normalized);
    }
    list.sort_by_key(|x| x.delete_at_ts);
    // 截断队尾最远期条目，优先保住即将到期或已逾期的 Bot 撤回项（与群发待自毁队列保持一致）
    if list.len() > 2000 {
        list.truncate(2000);
    }
    if let Ok(raw) = serde_json::to_string(&list) {
        let _ = storage.set_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY, &raw);
    }
}

/// 原子弹出已到期的 Bot 待自毁消息（最多 `limit` 条）；若回写剩余队列失败则 fail-closed 返回空列表，防止重复撤回。
pub fn pop_due_bot_auto_deletes(
    storage: &Storage,
    now_ts: i64,
    limit: usize,
) -> Vec<PendingBotAutoDelete> {
    let _guard = pending_bot_auto_delete_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let list: Vec<PendingBotAutoDelete> = match storage.get_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY) {
        Ok(Some(raw)) if !raw.trim().is_empty() => serde_json::from_str(&raw).unwrap_or_default(),
        _ => return Vec::new(),
    };
    if list.is_empty() {
        return Vec::new();
    }
    let mut due = Vec::new();
    let mut remain = Vec::with_capacity(list.len());
    for item in list {
        if item.delete_at_ts <= now_ts && due.len() < limit {
            due.push(item);
        } else {
            remain.push(item);
        }
    }
    if !due.is_empty() {
        let Ok(raw) = serde_json::to_string(&remain) else {
            return Vec::new();
        };
        if storage
            .set_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY, &raw)
            .is_err()
        {
            return Vec::new();
        }
    }
    due
}

/// 普通群升级为超级群后，同步改写该 Bot 待定时自毁队列中引用旧群 ID 的条目（完整保留可选 `#topic_id` 后缀）。
pub fn migrate_pending_bot_auto_deletes_chat_id(
    storage: &Storage,
    bot_id: &str,
    old_chat_id: i64,
    new_chat_id: i64,
) -> usize {
    if old_chat_id == 0 || new_chat_id == 0 || old_chat_id == new_chat_id {
        return 0;
    }
    let _guard = pending_bot_auto_delete_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<PendingBotAutoDelete> =
        match storage.get_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY) {
            Ok(Some(raw)) if !raw.trim().is_empty() => {
                serde_json::from_str(&raw).unwrap_or_default()
            }
            _ => return 0,
        };
    let old_str = old_chat_id.to_string();
    let new_str = new_chat_id.to_string();
    let mut migrated = 0usize;
    for item in &mut list {
        if item.bot_id != bot_id {
            continue;
        }
        let trimmed = item.chat_target.trim();
        if trimmed == old_str {
            item.chat_target = new_str.clone();
            migrated += 1;
        } else if let Some(rest) = trimmed.strip_prefix(&old_str) {
            if rest.starts_with('#') {
                item.chat_target = format!("{new_str}{rest}");
                migrated += 1;
            }
        }
    }
    if migrated > 0 {
        if let Ok(raw) = serde_json::to_string(&list) {
            let _ = storage.set_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY, &raw);
        }
    }
    migrated
}

/// 删除托管 Bot 时级联清理其待定时自毁队列，防止孤儿条目堆积。
pub fn prune_pending_bot_auto_deletes_for_bot(storage: &Storage, bot_id: &str) -> usize {
    let _guard = pending_bot_auto_delete_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<PendingBotAutoDelete> = match storage.get_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY) {
        Ok(Some(raw)) if !raw.trim().is_empty() => serde_json::from_str(&raw).unwrap_or_default(),
        _ => return 0,
    };
    let before = list.len();
    list.retain(|x| x.bot_id != bot_id);
    let removed = before.saturating_sub(list.len());
    if removed > 0 {
        if let Ok(raw) = serde_json::to_string(&list) {
            let _ = storage.set_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY, &raw);
        }
    }
    removed
}

/// 读取全部托管 Bot 当前排队等待执行的持久化定时自毁撤回列表（按到期时间升序）。
pub fn list_pending_bot_auto_deletes(storage: &Storage) -> Vec<PendingBotAutoDelete> {
    let _guard = pending_bot_auto_delete_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<PendingBotAutoDelete> =
        match storage.get_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY) {
            Ok(Some(raw)) if !raw.trim().is_empty() => {
                serde_json::from_str(&raw).unwrap_or_default()
            }
            _ => return Vec::new(),
        };
    list.sort_by_key(|x| x.delete_at_ts);
    list
}

/// 读取指定 Bot 当前排队等待执行的持久化定时自毁撤回列表（按到期时间升序）。
pub fn list_pending_bot_auto_deletes_for_bot(
    storage: &Storage,
    bot_id: &str,
) -> Vec<PendingBotAutoDelete> {
    let mut list = list_pending_bot_auto_deletes(storage);
    list.retain(|x| x.bot_id == bot_id);
    list
}

/// 取消指定 Bot 的单条或全部待定时自毁任务（提供 `chat_target` + `message_id` 时仅取消单条，否则清空该 Bot 队列）。
pub fn cancel_pending_bot_auto_delete(
    storage: &Storage,
    bot_id: &str,
    chat_target: Option<&str>,
    message_id: Option<i64>,
) -> usize {
    let _guard = pending_bot_auto_delete_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<PendingBotAutoDelete> =
        match storage.get_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY) {
            Ok(Some(raw)) if !raw.trim().is_empty() => {
                serde_json::from_str(&raw).unwrap_or_default()
            }
            _ => return 0,
        };
    let before = list.len();
    let target_trim = chat_target.map(str::trim).filter(|s| !s.is_empty());
    let mid_filter = message_id.filter(|&m| m > 0);
    list.retain(|x| {
        if x.bot_id != bot_id {
            return true;
        }
        match (target_trim, mid_filter) {
            (Some(ct), Some(mid)) => {
                !(x.message_id == mid && bot_auto_delete_chat_matches(&x.chat_target, ct, true))
            }
            (None, Some(mid)) => x.message_id != mid,
            (Some(ct), None) => !bot_auto_delete_chat_matches(&x.chat_target, ct, false),
            (None, None) => false,
        }
    });
    let removed = before.saturating_sub(list.len());
    if removed > 0 {
        if let Ok(raw) = serde_json::to_string(&list) {
            let _ = storage.set_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY, &raw);
        }
    }
    removed
}

/// 合并并去重 Bot 待定时自毁队列（供 ZIP 备份恢复与 SQLite→MySQL 迁移共用，过滤非法条目并保留上限 2000 条）。
pub fn merge_pending_bot_auto_deletes_list(
    mut cur: Vec<PendingBotAutoDelete>,
    incoming: &[PendingBotAutoDelete],
) -> (Vec<PendingBotAutoDelete>, usize) {
    let mut valid_count = 0usize;
    for entry in incoming {
        let bid = entry.bot_id.trim();
        let ct = entry.chat_target.trim();
        if bid.is_empty()
            || entry.message_id <= 0
            || crate::telegram::bot_ops::resolve_bot_api_chat_target(ct).is_err()
        {
            continue;
        }
        valid_count += 1;
        let normalized = PendingBotAutoDelete {
            bot_id: bid.to_string(),
            chat_target: ct.to_string(),
            message_id: entry.message_id,
            delete_at_ts: entry.delete_at_ts,
            retry_count: entry.retry_count.min(3),
        };
        if let Some(pos) = cur.iter().position(|x| {
            x.bot_id == normalized.bot_id
                && x.message_id == normalized.message_id
                && bot_auto_delete_chat_matches(&x.chat_target, &normalized.chat_target, true)
        }) {
            if normalized.delete_at_ts < cur[pos].delete_at_ts {
                cur[pos] = normalized;
            }
        } else {
            cur.push(normalized);
        }
    }
    cur.sort_by_key(|x| x.delete_at_ts);
    // 截断队尾最远期条目，优先保住最紧迫到期的撤回项
    if cur.len() > 2000 {
        cur.truncate(2000);
    }
    (cur, valid_count)
}

/// 从 Bot API 错误文本中提取 429 频率限制要求等待秒数（兼容英文 `retry after N` / `retry_after` 与友好中文提示「请在 N 秒后重试」）。
pub(crate) fn extract_bot_retry_after_secs(err_msg: &str) -> Option<u64> {
    let lower = err_msg.to_ascii_lowercase();
    for marker in ["retry after ", "retry_after\":", "retry_after=", "retry_after "] {
        if let Some(pos) = lower.find(marker) {
            let rest = lower[pos + marker.len()..].trim_start();
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<u64>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    if let Some(pos) = err_msg.find("请在 ") {
        let rest = err_msg[pos + "请在 ".len()..].trim_start();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u64>() {
            if n > 0 && rest[digits.len()..].trim_start().starts_with("秒后重试") {
                return Some(n);
            }
        }
    }
    None
}

/// 计算 Bot 定时自毁撤回失败后的指数退避重试秒数（60s → 180s → 300s，最多 3 次）：
/// - 对永久性错误（消息已不存在/超时不可删/Bot 被踢/401/403）返回 `None` 直接终止；
/// - 若命中 Bot API 429 `retry_after` 限流提示，保证退避不早于 `retry_after + 5s`（上限 3600s）。
pub(crate) fn compute_bot_auto_delete_retry_secs(
    err_msg: &str,
    current_retries: u8,
) -> Option<u64> {
    const BACKOFFS: [u64; 3] = [60, 180, 300];
    if (current_retries as usize) >= BACKOFFS.len() {
        return None;
    }
    let lower = err_msg.to_ascii_lowercase();
    let is_perm = lower.contains("message to delete not found")
        || lower.contains("message can't be deleted")
        || lower.contains("message cannot be deleted")
        || lower.contains("message_id_invalid")
        || lower.contains("chat not found")
        || lower.contains("bot was blocked")
        || lower.contains("bot was kicked")
        || lower.contains("user is deactivated")
        || lower.contains("not enough rights")
        || lower.contains("have no rights")
        || lower.contains("group chat was upgraded")
        || lower.contains("unauthorized")
        || lower.contains("403")
        || lower.contains("401")
        || err_msg.contains("Token 无效")
        || err_msg.contains("已被吊销")
        || err_msg.contains("无权限或已被对方拉黑");
    if is_perm {
        return None;
    }
    let base = BACKOFFS[current_retries as usize];
    match extract_bot_retry_after_secs(err_msg) {
        Some(ra) => Some(base.max(ra.saturating_add(5)).min(3600)),
        None => Some(base),
    }
}

/// 在阻塞线程池中异步回队单条 Bot 定时自毁重试项，避免在 Tokio 异步工作线程中直接阻塞数据库锁。
async fn enqueue_bot_auto_delete_async(storage: &Arc<Storage>, entry: PendingBotAutoDelete) {
    let st = Arc::clone(storage);
    let _ = tokio::task::spawn_blocking(move || enqueue_pending_bot_auto_delete(&st, entry)).await;
}

/// 优雅停机时在阻塞线程池中将尚未撤回的 Bot 自毁批次原子回队，避免容器重启丢失撤回任务。
async fn requeue_bot_auto_deletes_async(
    storage: &Arc<Storage>,
    current: PendingBotAutoDelete,
    remaining: Vec<PendingBotAutoDelete>,
) {
    let st = Arc::clone(storage);
    let _ = tokio::task::spawn_blocking(move || {
        let mut batch = vec![current];
        batch.extend(remaining);
        merge_pending_bot_auto_deletes(&st, &batch);
    })
    .await;
}

/// 将导入的 Bot 待定时自毁队列原子合并进持久化存储。
pub fn merge_pending_bot_auto_deletes(
    storage: &Storage,
    incoming: &[PendingBotAutoDelete],
) -> usize {
    if incoming.is_empty() {
        return 0;
    }
    let _guard = pending_bot_auto_delete_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let cur: Vec<PendingBotAutoDelete> =
        match storage.get_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY) {
            Ok(Some(raw)) if !raw.trim().is_empty() => {
                serde_json::from_str(&raw).unwrap_or_default()
            }
            _ => Vec::new(),
        };
    let (merged, valid_count) = merge_pending_bot_auto_deletes_list(cur, incoming);
    if valid_count > 0 {
        if let Ok(raw) = serde_json::to_string(&merged) {
            let _ = storage.set_meta_value(PENDING_BOT_AUTO_DELETES_META_KEY, &raw);
        }
    }
    valid_count
}

/// RAII 并发重入原子标志守卫：离开作用域（含取消或异常 panic）时自动复位为 `false`。
struct AtomicFlagGuard(Arc<AtomicBool>);

impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 在阻塞线程池中异步写回单条重试自毁任务，避免在 Tokio 调度线程上阻塞等待数据库锁或 MySQL 网络往返。
async fn enqueue_auto_delete_async(storage: &Arc<Storage>, entry: PendingAutoDelete) {
    let st = Arc::clone(storage);
    let _ = tokio::task::spawn_blocking(move || enqueue_pending_auto_delete(&st, entry)).await;
}

/// 在阻塞线程池中异步回队停机时未完成的自毁批次，避免在取消路径上阻塞 Tokio 异步线程。
async fn requeue_auto_deletes_async(
    storage: &Arc<Storage>,
    current: PendingAutoDelete,
    remaining: Vec<PendingAutoDelete>,
) {
    let st = Arc::clone(storage);
    let _ = tokio::task::spawn_blocking(move || {
        requeue_auto_deletes_on_shutdown(&st, current, remaining);
    })
    .await;
}

/// 启动后台常驻调度器协程，每 20 秒巡检一次：
/// 1. 触发到期的一次性或每日循环计划任务（群发 / 登录检测 / 双向检测）；
/// 2. 主动回收闲置超过 180 秒的聊天连接池会话与过期手机号登录态；
/// 3. 每小时自动清理超限媒体缓存与历史日志。
pub fn spawn_scheduler(
    cfg: AppConfig,
    storage: Arc<Storage>,
    tasks: Arc<TaskManager>,
    history_pool: Arc<HistoryClientPool>,
    phone_logins: Arc<PhoneLoginManager>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // 用 Option<Instant> 替代 `Instant::now() - 3600s`，防止刚开机不满 1 小时的主机/容器发生单调时钟下溢 Panic
        let mut last_cache_clean: Option<Instant> = None;
        let mut last_expiry_check: Option<Instant> = None;
        let mut last_followup_check: Option<Instant> = None;
        let mut last_proxy_patrol: Option<Instant> = None;
        // 避免每小时磁盘缓存/日志维护阻塞 20s 调度主循环，并防止慢盘下重叠触发；同时串行化并追踪定时自毁撤回批次句柄
        let cache_clean_running = Arc::new(AtomicBool::new(false));
        let proxy_patrol_running = Arc::new(AtomicBool::new(false));
        let auto_delete_running = Arc::new(AtomicBool::new(false));
        let mut auto_delete_handle: Option<tokio::task::JoinHandle<()>> = None;
        let bot_auto_delete_running = Arc::new(AtomicBool::new(false));
        let mut bot_auto_delete_handle: Option<tokio::task::JoinHandle<()>> = None;
        // 避免到期复检若因网络抖动或 @SpamBot 延迟释放而反复刷屏：每个账号 2 小时内仅自动复检一次
        let mut expiry_recheck_cooldown: HashMap<String, Instant> = HashMap::new();
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    info!("background scheduler stopped");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(20)) => {}
            }
            if cancel.is_cancelled() {
                break;
            }

            // 1. Actively reap idle history clients & abandoned phone login sessions
            let evicted = history_pool.evict_idle(Duration::from_secs(180)).await;
            if evicted > 0 {
                info!("reaped {evicted} idle history Telegram connection(s)");
            }
            phone_logins.cleanup_expired().await;

            if cancel.is_cancelled() || tasks.is_shutting_down() {
                break;
            }

            // 1.5 消费持久化队列中已到期的群发定时自毁撤回（跨容器重启不丢失；停机时未处理条目自动回队；单批次串行防重叠）
            if auto_delete_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let st_pop = Arc::clone(&storage);
                let now_ts = chrono::Utc::now().timestamp();
                let due_deletes = tokio::task::spawn_blocking(move || {
                    pop_due_auto_deletes(&st_pop, now_ts, 24)
                })
                .await
                .unwrap_or_default();
                if due_deletes.is_empty() {
                    auto_delete_running.store(false, Ordering::Release);
                } else {
                    let st_del = Arc::clone(&storage);
                    let tasks_del = Arc::clone(&tasks);
                    let cancel_del = cancel.clone();
                    let del_flag = Arc::clone(&auto_delete_running);
                    auto_delete_handle = Some(tokio::spawn(async move {
                        let _flag_guard = AtomicFlagGuard(del_flag);
                        let st_sets = Arc::clone(&st_del);
                        let settings = tokio::task::spawn_blocking(move || {
                            st_sets.get_settings().unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                    let mut iter = due_deletes.into_iter();
                    while let Some(item) = iter.next() {
                        if cancel_del.is_cancelled() {
                            requeue_auto_deletes_async(&st_del, item, iter.collect()).await;
                            break;
                        }
                        let st_acc = Arc::clone(&st_del);
                        let acc_id = item.account_id.clone();
                        let acc_gid = item.group_id;
                        let item_ah = item.access_hash;
                        let acc_fetch = tokio::task::spawn_blocking(move || {
                            let acc_res = st_acc.get_account(&acc_id);
                            let cached_ah = if item_ah.is_none() {
                                st_acc
                                    .get_joined_groups_cache(&acc_id)
                                    .ok()
                                    .flatten()
                                    .and_then(|(_, _, _, gs)| {
                                        gs.into_iter()
                                            .find(|g| g.id == acc_gid)
                                            .and_then(|g| g.access_hash)
                                    })
                            } else {
                                item_ah
                            };
                            (acc_res, cached_ah)
                        })
                        .await;
                        let (acc_res, resolved_ah) = match acc_fetch {
                            Ok(pair) => pair,
                            Err(e) => (Err(crate::error::AppError::internal(format!("读取账号线程异常: {e}"))), item_ah),
                        };
                        if cancel_del.is_cancelled() {
                            requeue_auto_deletes_async(&st_del, item, iter.collect()).await;
                            break;
                        }
                        let acc = match acc_res {
                            Ok(Some(acc)) => acc,
                            Ok(None) => continue,
                            Err(e) => {
                                let err_s = e.to_string();
                                if let Some(backoff) =
                                    auto_delete_retry_backoff_secs(&err_s, item.retries)
                                {
                                    let mut retry_item = item.clone();
                                    retry_item.retries = retry_item.retries.saturating_add(1);
                                    retry_item.delete_at_ts = chrono::Utc::now()
                                        .timestamp()
                                        .saturating_add(backoff as i64);
                                    enqueue_auto_delete_async(&st_del, retry_item).await;
                                    tasks_del.append_log(
                                        "-",
                                        &format!("定时自毁 · {}", item.group_title),
                                        "失败",
                                        &format!(
                                            "读取账号临时失败，将于 {} 秒后第 {}/3 次重试撤回消息 #{}：{err_s}",
                                            backoff,
                                            item.retries + 1,
                                            item.msg_id
                                        ),
                                    );
                                } else {
                                    tasks_del.append_log(
                                        "-",
                                        &format!("定时自毁 · {}", item.group_title),
                                        "失败",
                                        &format!(
                                            "读取账号失败，已放弃自动撤回消息 #{}：{err_s}",
                                            item.msg_id
                                        ),
                                    );
                                }
                                continue;
                            }
                        };
                        if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
                            tasks_del.append_log(
                                &acc.phone,
                                &format!("定时自毁 · {}", item.group_title),
                                "跳过",
                                &format!(
                                    "账号当前状态为「{}」，已取消自动撤回消息 #{}",
                                    acc.status, item.msg_id
                                ),
                            );
                            continue;
                        }
                        let Some(peer_ref) = crate::telegram::group_ops::peer_ref_from_parts(
                            item.group_id,
                            resolved_ah,
                        ) else {
                            tasks_del.append_log(
                                &acc.phone,
                                &format!("定时自毁 · {}", item.group_title),
                                "跳过",
                                &format!(
                                    "缺少群组 access_hash，无法自动撤回消息 #{}",
                                    item.msg_id
                                ),
                            );
                            continue;
                        };
                        let flood_rem = tasks_del.limiter.flood_remaining_secs(&acc.id);
                        if flood_rem > 0 {
                            // 账号正处于活跃 FloodWait 冷却期：无损顺延至冷却结束后再撤回，不消耗 retries 且不顶着限流继续发 RPC
                            let mut deferred = item.clone();
                            deferred.delete_at_ts = chrono::Utc::now()
                                .timestamp()
                                .saturating_add(flood_rem.saturating_add(5) as i64);
                            enqueue_auto_delete_async(&st_del, deferred).await;
                            continue;
                        }
                        let lease_opt = tokio::select! {
                            biased;
                            _ = cancel_del.cancelled() => {
                                requeue_auto_deletes_async(&st_del, item, iter.collect()).await;
                                break;
                            }
                            r = tasks_del.acquire_account_session(&acc, &settings) => r,
                        };
                        match lease_opt {
                            Ok(lease) => {
                                let msg_ids = [item.msg_id];
                                let del_res = tokio::select! {
                                    biased;
                                    _ = cancel_del.cancelled() => {
                                        requeue_auto_deletes_async(&st_del, item, iter.collect()).await;
                                        break;
                                    }
                                    r = tokio::time::timeout(
                                        Duration::from_secs(15),
                                        lease.client().delete_messages(peer_ref, &msg_ids),
                                    ) => r,
                                };
                                match del_res {
                                    Ok(Ok(_)) => {
                                        tasks_del.append_log(
                                            &acc.phone,
                                            &format!("定时自毁 · {}", item.group_title),
                                            "成功",
                                            &format!(
                                                "已在曝光 {} 秒后自动撤回消息 #{}",
                                                item.delay_secs, item.msg_id
                                            ),
                                        );
                                    }
                                    Ok(Err(e)) => {
                                        if cancel_del.is_cancelled() {
                                            requeue_auto_deletes_async(&st_del, item, iter.collect()).await;
                                            break;
                                        }
                                        let err_s = crate::error::safe_invocation_error(&e);
                                        if crate::error::is_auth_invalid_error(&e)
                                            || crate::error::is_account_frozen_error(&e)
                                            || matches!(
                                                e,
                                                grammers_client::InvocationError::Dropped(_)
                                                    | grammers_client::InvocationError::Transport(_)
                                            )
                                        {
                                            lease.invalidate().await;
                                        }
                                        let flood_wait_secs =
                                            if let Some(wk) = crate::error::extract_wait_error(&e) {
                                                tasks_del.limiter.defer(&acc.id, "auto_delete", wk);
                                                Some(match wk {
                                                    crate::error::WaitKind::FloodWait(s)
                                                    | crate::error::WaitKind::SlowModeWait(s) => s,
                                                })
                                            } else {
                                                None
                                            };
                                        tasks_del
                                            .record_account_runtime_issue_from_note(&acc.id, &err_s);
                                        if let Some(backoff) = compute_auto_delete_retry_secs(
                                            &err_s,
                                            flood_wait_secs,
                                            item.retries,
                                        ) {
                                            let mut retry_item = item.clone();
                                            retry_item.retries = retry_item.retries.saturating_add(1);
                                            retry_item.delete_at_ts =
                                                chrono::Utc::now().timestamp().saturating_add(backoff as i64);
                                            enqueue_auto_delete_async(&st_del, retry_item).await;
                                            tasks_del.append_log(
                                                &acc.phone,
                                                &format!("定时自毁 · {}", item.group_title),
                                                "失败",
                                                &format!(
                                                    "自动撤回消息 #{} 临时失败，将于 {} 秒后第 {}/3 次重试：{err_s}",
                                                    item.msg_id,
                                                    backoff,
                                                    item.retries + 1
                                                ),
                                            );
                                        } else {
                                            tasks_del.append_log(
                                                &acc.phone,
                                                &format!("定时自毁 · {}", item.group_title),
                                                "失败",
                                                &format!("自动撤回消息 #{} 失败：{err_s}", item.msg_id),
                                            );
                                        }
                                    }
                                    Err(_) => {
                                        if cancel_del.is_cancelled() {
                                            requeue_auto_deletes_async(&st_del, item, iter.collect()).await;
                                            break;
                                        }
                                        if let Some(backoff) =
                                            auto_delete_retry_backoff_secs("timeout", item.retries)
                                        {
                                            let mut retry_item = item.clone();
                                            retry_item.retries = retry_item.retries.saturating_add(1);
                                            retry_item.delete_at_ts =
                                                chrono::Utc::now().timestamp().saturating_add(backoff as i64);
                                            enqueue_auto_delete_async(&st_del, retry_item).await;
                                            tasks_del.append_log(
                                                &acc.phone,
                                                &format!("定时自毁 · {}", item.group_title),
                                                "失败",
                                                &format!(
                                                    "自动撤回消息 #{} 超时，将于 {} 秒后第 {}/3 次重试",
                                                    item.msg_id,
                                                    backoff,
                                                    item.retries + 1
                                                ),
                                            );
                                        } else {
                                            tasks_del.append_log(
                                                &acc.phone,
                                                &format!("定时自毁 · {}", item.group_title),
                                                "失败",
                                                &format!("自动撤回消息 #{} 超时", item.msg_id),
                                            );
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                if cancel_del.is_cancelled() {
                                    requeue_auto_deletes_async(&st_del, item, iter.collect()).await;
                                    break;
                                }
                                let err_s = e.to_string();
                                tasks_del.record_account_runtime_issue_from_note(&acc.id, &err_s);
                                if let Some(backoff) =
                                    compute_auto_delete_retry_secs(&err_s, None, item.retries)
                                {
                                    let mut retry_item = item.clone();
                                    retry_item.retries = retry_item.retries.saturating_add(1);
                                    retry_item.delete_at_ts =
                                        chrono::Utc::now().timestamp().saturating_add(backoff as i64);
                                    enqueue_auto_delete_async(&st_del, retry_item).await;
                                    tasks_del.append_log(
                                        &acc.phone,
                                        &format!("定时自毁 · {}", item.group_title),
                                        "失败",
                                        &format!(
                                            "连接账号撤回失败，将于 {} 秒后第 {}/3 次重试：{err_s}",
                                            backoff,
                                            item.retries + 1
                                        ),
                                    );
                                } else {
                                    tasks_del.append_log(
                                        &acc.phone,
                                        &format!("定时自毁 · {}", item.group_title),
                                        "失败",
                                        &format!("连接账号执行定时撤回失败：{err_s}"),
                                    );
                                }
                            }
                        }
                    }
                    }));
                }
            }

            if cancel.is_cancelled() || tasks.is_shutting_down() {
                break;
            }

            // 1.6 消费持久化队列中已到期的 Bot 定时自毁撤回（跨容器重启零丢失；单批次串行防重叠 + 阻塞 I/O 下沉线程池 + 停机无损回队）
            if bot_auto_delete_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let st_bpop = Arc::clone(&storage);
                let now_ts = chrono::Utc::now().timestamp();
                let due_bot_dels = tokio::task::spawn_blocking(move || {
                    pop_due_bot_auto_deletes(&st_bpop, now_ts, 32)
                })
                .await
                .unwrap_or_default();
                if due_bot_dels.is_empty() {
                    bot_auto_delete_running.store(false, Ordering::Release);
                } else {
                    let st_bdel = Arc::clone(&storage);
                    let tasks_bdel = Arc::clone(&tasks);
                    let cancel_bdel = cancel.clone();
                    let bdel_flag = Arc::clone(&bot_auto_delete_running);
                    bot_auto_delete_handle = Some(tokio::spawn(async move {
                        let _flag_guard = AtomicFlagGuard(bdel_flag);
                        let st_sets = Arc::clone(&st_bdel);
                        let settings = tokio::task::spawn_blocking(move || {
                            st_sets.get_settings().unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                        let mut dead_bot_ids: HashSet<String> = HashSet::new();
                        let mut bot_deferred_until: HashMap<String, i64> = HashMap::new();
                        let mut iter = due_bot_dels.into_iter();
                        while let Some(item) = iter.next() {
                            if cancel_bdel.is_cancelled() {
                                requeue_bot_auto_deletes_async(&st_bdel, item, iter.collect()).await;
                                break;
                            }
                            if dead_bot_ids.contains(&item.bot_id) {
                                continue;
                            }
                            if let Some(&defer_ts) = bot_deferred_until.get(&item.bot_id) {
                                if defer_ts > chrono::Utc::now().timestamp() {
                                    // 本批次内同 Bot 刚触发 429 频控：无损顺延至冷却后执行，不消耗 retry_count
                                    let mut deferred = item.clone();
                                    deferred.delete_at_ts = defer_ts;
                                    enqueue_bot_auto_delete_async(&st_bdel, deferred).await;
                                    continue;
                                }
                            }
                            let st_lookup = Arc::clone(&st_bdel);
                            let bid = item.bot_id.clone();
                            let bot_fetch = tokio::task::spawn_blocking(move || {
                                st_lookup.get_managed_bot(&bid)
                            })
                            .await;
                            let bot_res = match bot_fetch {
                                Ok(r) => r,
                                Err(e) => Err(crate::error::AppError::internal(format!(
                                    "读取托管 Bot 线程异常: {e}"
                                ))),
                            };
                            if cancel_bdel.is_cancelled() {
                                requeue_bot_auto_deletes_async(&st_bdel, item, iter.collect()).await;
                                break;
                            }
                            let bot = match bot_res {
                                Ok(Some(b)) => b,
                                Ok(None) => continue,
                                Err(e) => {
                                    let err_s = e.to_string();
                                    if let Some(backoff) =
                                        compute_bot_auto_delete_retry_secs(&err_s, item.retry_count)
                                    {
                                        let mut retry = item.clone();
                                        retry.retry_count = retry.retry_count.saturating_add(1);
                                        retry.delete_at_ts = chrono::Utc::now()
                                            .timestamp()
                                            .saturating_add(backoff as i64);
                                        enqueue_bot_auto_delete_async(&st_bdel, retry).await;
                                        tasks_bdel.append_log(
                                            "-",
                                            "Bot 定时自毁撤回",
                                            "失败",
                                            &format!(
                                                "读取托管 Bot 临时失败，将于 {} 秒后第 {}/3 次重试撤回 {} 消息 #{}：{err_s}",
                                                backoff,
                                                item.retry_count + 1,
                                                item.chat_target,
                                                item.message_id
                                            ),
                                        );
                                    } else {
                                        tasks_bdel.append_log(
                                            "-",
                                            "Bot 定时自毁撤回",
                                            "失败",
                                            &format!(
                                                "读取托管 Bot 失败，已放弃自动撤回 {} 消息 #{}：{err_s}",
                                                item.chat_target, item.message_id
                                            ),
                                        );
                                    }
                                    continue;
                                }
                            };
                            if bot.token.trim().is_empty() || bot.status == "Token异常" {
                                dead_bot_ids.insert(bot.id.clone());
                                tasks_bdel.append_log(
                                    "-",
                                    "Bot 定时自毁撤回",
                                    "跳过",
                                    &format!(
                                        "{} 当前状态为「{}」，已熔断跳过自动撤回 {} 消息 #{}",
                                        bot.display_label(),
                                        if bot.status.is_empty() { "Token缺失" } else { bot.status.as_str() },
                                        item.chat_target,
                                        item.message_id
                                    ),
                                );
                                continue;
                            }
                            let action_res = tokio::select! {
                                biased;
                                _ = cancel_bdel.cancelled() => {
                                    requeue_bot_auto_deletes_async(&st_bdel, item, iter.collect()).await;
                                    break;
                                }
                                r = crate::telegram::bot_ops::perform_bot_message_action(
                                    &settings,
                                    &bot.token,
                                    &item.chat_target,
                                    item.message_id,
                                    "delete",
                                    None,
                                    "plain",
                                    None,
                                    false,
                                ) => r,
                            };
                            match action_res {
                                Ok(_) => {
                                    crate::telegram::bot_ops::BotRunnerManager::global()
                                        .patch_event_by_message_id(
                                            &bot.id,
                                            item.message_id,
                                            None,
                                            true,
                                        );
                                    tasks_bdel.append_log(
                                        "-",
                                        "Bot 定时自毁撤回",
                                        "成功",
                                        &format!(
                                            "{} -> {} 自动撤回消息 #{}",
                                            bot.display_label(),
                                            item.chat_target,
                                            item.message_id
                                        ),
                                    );
                                }
                                Err(err) => {
                                    if cancel_bdel.is_cancelled() {
                                        requeue_bot_auto_deletes_async(
                                            &st_bdel,
                                            item,
                                            iter.collect(),
                                        )
                                        .await;
                                        break;
                                    }
                                    let msg = err.to_string();
                                    if crate::telegram::bot_ops::classify_bot_sync_error_status(
                                        &msg,
                                    ) == "Token异常"
                                    {
                                        dead_bot_ids.insert(bot.id.clone());
                                        let st_401 = Arc::clone(&st_bdel);
                                        let bid_401 = bot.id.clone();
                                        let msg_401 = msg.clone();
                                        let _ = tokio::task::spawn_blocking(move || {
                                            crate::api::bots::mark_bot_token_unauthorized(
                                                &st_401,
                                                &bid_401,
                                                &msg_401,
                                            );
                                        })
                                        .await;
                                    }
                                    if let Some(ra) = extract_bot_retry_after_secs(&msg) {
                                        let defer_ts = chrono::Utc::now()
                                            .timestamp()
                                            .saturating_add(ra.saturating_add(5).min(3600) as i64);
                                        bot_deferred_until.insert(bot.id.clone(), defer_ts);
                                    }
                                    if let Some(backoff) =
                                        compute_bot_auto_delete_retry_secs(&msg, item.retry_count)
                                    {
                                        let mut retry = item.clone();
                                        retry.retry_count = retry.retry_count.saturating_add(1);
                                        retry.delete_at_ts = chrono::Utc::now()
                                            .timestamp()
                                            .saturating_add(backoff as i64);
                                        enqueue_bot_auto_delete_async(&st_bdel, retry).await;
                                        tasks_bdel.append_log(
                                            "-",
                                            "Bot 定时自毁撤回",
                                            "失败",
                                            &format!(
                                                "{} -> {} 撤回消息 #{} 临时失败，将于 {} 秒后第 {}/3 次重试：{msg}",
                                                bot.display_label(),
                                                item.chat_target,
                                                item.message_id,
                                                backoff,
                                                item.retry_count + 1
                                            ),
                                        );
                                    } else {
                                        tasks_bdel.append_log(
                                            "-",
                                            "Bot 定时自毁撤回",
                                            "失败",
                                            &format!(
                                                "{} -> {} 无法自动撤回消息 #{}（已终止重试）：{msg}",
                                                bot.display_label(),
                                                item.chat_target,
                                                item.message_id
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                    }));
                }
            }

            // 2. Check due scheduled jobs (offloaded to blocking pool so MySQL/SQLite scans never stall Tokio)
            {
                let st_jobs = Arc::clone(&storage);
                let tasks_jobs = Arc::clone(&tasks);
                let cancel_jobs = cancel.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(jobs) = st_jobs.list_scheduled_jobs() {
                        let now_dt = Local::now().naive_local();
                        let today_str = now_dt.format("%Y-%m-%d").to_string();
                        let now_hm = now_dt.format("%H:%M").to_string();
                        for job in jobs {
                            if cancel_jobs.is_cancelled() || tasks_jobs.is_shutting_down() {
                                break;
                            }
                            if !job.enabled {
                                continue;
                            }
                            if is_job_due(&job, now_dt, &today_str, &now_hm) {
                                let _ = execute_scheduled_job(&job, &st_jobs, &tasks_jobs, false);
                            }
                        }
                    }
                    // 2.0 先审后发草稿的审核超时兜底（自动发布或作废）
                    if !cancel_jobs.is_cancelled() && !tasks_jobs.is_shutting_down() {
                        let _ = crate::tasks::workers::role_tasks::run_review_timeout_actions(
                            &st_jobs,
                            &tasks_jobs,
                        );
                    }
                    // 2.1 Check due scheduled AccountRoleProfiles (拉群专员 / 气氛活跃员 / 每日信息收集员)
                    if let Ok(roles) = st_jobs.list_account_roles() {
                        let now_dt = Local::now().naive_local();
                        for role in roles {
                            if cancel_jobs.is_cancelled() || tasks_jobs.is_shutting_down() {
                                break;
                            }
                            if let Some((slot_key, slot_spec)) =
                                crate::tasks::workers::role_tasks::find_due_role_schedule_slot_spec(
                                    &role, now_dt,
                                )
                            {
                                match crate::tasks::workers::role_tasks::start_account_role_task_with_options(
                                    &st_jobs,
                                    &tasks_jobs,
                                    &role,
                                    "schedule",
                                    Some(&slot_key),
                                    None,
                                    slot_spec.report_mode_override,
                                    slot_spec.ai_analysis_mode_override,
                                ) {
                                    Ok(t) => {
                                        info!(
                                            "scheduled account role '{}' ({}) triggered task {}",
                                            role.name, role.role_type, t.id
                                        );
                                    }
                                    Err(e) => {
                                        let err_msg = format!("定时触发失败: {e}");
                                        warn!(
                                            "scheduled account role '{}' failed: {}",
                                            role.name, err_msg
                                        );
                                        let _ = st_jobs.update_account_role_in_place(&role.id, |r| {
                                            r.last_run_slot = slot_key.clone();
                                            r.last_status = err_msg.clone();
                                            r.updated_at = now_str();
                                        });
                                    }
                                }
                            }
                        }
                    }
                })
                .await;
            }

            if cancel.is_cancelled() || tasks.is_shutting_down() {
                break;
            }

            // 2.5 每 5 分钟巡检临时双向受限已到期的账号，自动拉起 @SpamBot 复检恢复健康态
            if last_expiry_check
                .map(|t| t.elapsed() >= Duration::from_secs(300))
                .unwrap_or(true)
            {
                last_expiry_check = Some(Instant::now());
                let now_inst = Instant::now();
                expiry_recheck_cooldown
                    .retain(|_, ts| now_inst.duration_since(*ts) < Duration::from_secs(7200));
                let cooled_ids: HashSet<String> = expiry_recheck_cooldown.keys().cloned().collect();
                let st_exp = Arc::clone(&storage);
                let tasks_exp = Arc::clone(&tasks);
                let triggered_ids = tokio::task::spawn_blocking(move || -> Vec<String> {
                    let Ok(accounts) = st_exp.list_accounts() else {
                        return Vec::new();
                    };
                    let now_dt = Local::now().naive_local();
                    let due_ids: Vec<String> = find_expired_restricted_accounts(&accounts, now_dt)
                        .into_iter()
                        .filter(|id| !cooled_ids.contains(id))
                        .collect();
                    if due_ids.is_empty() {
                        return Vec::new();
                    }
                    // 若当前已有双向体检任务在运行则等下一周期，避免重入撞号
                    let has_running_check = tasks_exp.running_ids().into_iter().any(|rid| {
                        st_exp
                            .get_task(&rid)
                            .ok()
                            .flatten()
                            .map(|t| t.kind == TaskKind::RestrictionCheck)
                            .unwrap_or(false)
                    });
                    if has_running_check {
                        return Vec::new();
                    }
                    let total = due_ids.len();
                    let cfg = AccountIdsTaskConfig {
                        account_ids: due_ids.clone(),
                        interval: 5,
                        concurrency: 2,
                    };
                    if let Ok(cfg_val) = serde_json::to_value(cfg) {
                        if let Ok(t) = tasks_exp.start_task(
                            format!("[自动复检] 临时限制到期核验 ({total} 号)"),
                            TaskKind::RestrictionCheck,
                            cfg_val,
                            total,
                        ) {
                            info!(
                                "auto-triggered restriction expiry recheck task {} for {} account(s)",
                                t.id, total
                            );
                            return due_ids;
                        }
                    }
                    Vec::new()
                })
                .await
                .unwrap_or_default();
                for id in triggered_ids {
                    expiry_recheck_cooldown.insert(id, now_inst);
                }
            }

            if cancel.is_cancelled() || tasks.is_shutting_down() {
                break;
            }

            // 3. 每小时在后台阻塞线程池异步执行在用素材保护清理与历史日志裁剪（不阻塞 20s 调度主循环，且防重叠）
            if last_cache_clean
                .map(|t| t.elapsed() >= Duration::from_secs(3600))
                .unwrap_or(true)
                && cache_clean_running
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                last_cache_clean = Some(Instant::now());
                let st_bg = Arc::clone(&storage);
                let media_dir = cfg.media_cache_dir();
                let uploads_dir = cfg.uploads_dir();
                let running_flag = Arc::clone(&cache_clean_running);
                tokio::spawn(async move {
                    let _flag_guard = AtomicFlagGuard(running_flag);
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(settings) = st_bg.get_settings() {
                            match st_bg.collect_referenced_upload_paths() {
                                Ok(protected) => {
                                    let (removed, freed) = clean_cache_dirs_with_protected(
                                        &media_dir,
                                        &uploads_dir,
                                        settings.media_cache_max_mb,
                                        settings.media_cache_max_days,
                                        false,
                                        Some(30),
                                        Some(&protected),
                                    );
                                    if removed > 0 {
                                        info!(
                                            "定时缓存维护清理了 {} 个过期文件（释放 {} 字节，已保护 {} 个在用素材）",
                                            removed,
                                            freed,
                                            protected.len()
                                        );
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "定时缓存维护跳过 uploads 清理：无法完整加载在用素材白名单 ({e})"
                                    );
                                    let (removed, freed) = clean_cache_dirs_with_protected(
                                        &media_dir,
                                        &uploads_dir,
                                        settings.media_cache_max_mb,
                                        settings.media_cache_max_days,
                                        false,
                                        None,
                                        None,
                                    );
                                    if removed > 0 {
                                        info!(
                                            "定时缓存维护仅清理了 {} 个媒体缓存文件（释放 {} 字节）",
                                            removed, freed
                                        );
                                    }
                                }
                            }
                        }
                        if let Ok(pruned) = st_bg.prune_old_logs(50_000) {
                            if pruned > 0 {
                                info!("定时日志保留策略裁剪了 {} 条最早的历史日志", pruned);
                            }
                        }
                        let quota_cutoff = (Local::now().date_naive() - ChronoDuration::days(90))
                            .format("%Y-%m-%d")
                            .to_string();
                        if let Ok(q_pruned) = st_bg.prune_old_daily_quotas(&quota_cutoff) {
                            if q_pruned > 0 {
                                info!("定时配额表清理了 {} 条超过 90 天的历史配额记录", q_pruned);
                            }
                        }
                        let cd_cutoff = chrono::Utc::now().timestamp() - 30 * 86_400;
                        if let Ok(cd_pruned) = st_bg.prune_old_auto_reply_cooldowns(cd_cutoff) {
                            if cd_pruned > 0 {
                                info!("定时清理了 {} 条超过 30 天的自动回复冷却记录", cd_pruned);
                            }
                        }
                    })
                    .await;
                });
            }

            if cancel.is_cancelled() || tasks.is_shutting_down() {
                break;
            }

            // 4–5. 每日定时自动备份与运营战报检查（卸载至阻塞线程池读取 settings/meta，避免阻塞 Tokio 调度线程）
            let st_daily = Arc::clone(&storage);
            let tasks_daily = Arc::clone(&tasks);
            let cancel_daily = cancel.clone();
            let daily_tick = tokio::task::spawn_blocking(move || {
                if cancel_daily.is_cancelled() || tasks_daily.is_shutting_down() {
                    return None;
                }
                let Ok(settings) = st_daily.get_settings() else {
                    return None;
                };
                if cancel_daily.is_cancelled() || tasks_daily.is_shutting_down() {
                    return None;
                }
                let now_dt = Local::now().naive_local();
                let today_str = now_dt.format("%Y-%m-%d").to_string();

                let mut trigger_backup = false;
                if settings.auto_backup_enabled {
                    let target_hm = settings.auto_backup_time.trim();
                    let already_ran = st_daily
                        .get_meta_value("last_auto_backup_day")
                        .ok()
                        .flatten()
                        .map(|d| d == today_str)
                        .unwrap_or(false);
                    if !already_ran
                        && NaiveTime::parse_from_str(target_hm, "%H:%M")
                            .map(|target| now_dt.time() >= target)
                            .unwrap_or(false)
                    {
                        // 立即标记当日已执行，避免异常循环重试
                        let _ = st_daily.set_meta_value("last_auto_backup_day", &today_str);
                        trigger_backup = true;
                    }
                }

                let mut trigger_digest = false;
                if settings.daily_digest_enabled
                    && settings.notify_enabled
                    && (!settings.notify_webhook_url.trim().is_empty()
                        || (!settings.notify_tg_bot_token.trim().is_empty()
                            && !settings.notify_tg_chat_id.trim().is_empty()))
                {
                    let target_hm = settings.daily_digest_time.trim();
                    let already_sent = st_daily
                        .get_meta_value("last_daily_digest_day")
                        .ok()
                        .flatten()
                        .map(|d| d == today_str)
                        .unwrap_or(false);
                    if !already_sent
                        && NaiveTime::parse_from_str(target_hm, "%H:%M")
                            .map(|target| now_dt.time() >= target)
                            .unwrap_or(false)
                    {
                        let _ = st_daily.set_meta_value("last_daily_digest_day", &today_str);
                        trigger_digest = true;
                    }
                }

                let mut trigger_nurture = false;
                if settings.auto_nurture_enabled {
                    let target_hm = settings.auto_nurture_daily_time.trim();
                    let already_ran = st_daily
                        .get_meta_value("last_auto_nurture_day")
                        .ok()
                        .flatten()
                        .map(|d| d == today_str)
                        .unwrap_or(false);
                    if !already_ran
                        && NaiveTime::parse_from_str(target_hm, "%H:%M")
                            .map(|target| now_dt.time() >= target)
                            .unwrap_or(false)
                    {
                        let _ = st_daily.set_meta_value("last_auto_nurture_day", &today_str);
                        trigger_nurture = true;
                    }
                }

                Some((settings, trigger_backup, trigger_digest, trigger_nurture))
            })
            .await
            .ok()
            .flatten();

            if let Some((settings, trigger_backup, trigger_digest, trigger_nurture)) = daily_tick {
                if trigger_backup {
                    let st_bak = Arc::clone(&storage);
                    let cfg_bak = cfg.clone();
                    let tasks_bak = Arc::clone(&tasks);
                    let keep = settings.auto_backup_keep.clamp(1, 30);
                    tokio::spawn(async move {
                        let res = tokio::task::spawn_blocking(move || {
                            crate::api::system::logs_backup::create_and_prune_local_backup(
                                &st_bak,
                                &cfg_bak,
                                "auto-backup",
                                keep,
                            )
                        })
                        .await;
                        match res {
                            Ok(Ok(info)) => {
                                info!(
                                    "每日自动备份完成：{}（{} 字节，自动清理 {} 份旧备份）",
                                    info.filename, info.size_bytes, info.pruned_count
                                );
                                tasks_bak.append_log(
                                    "-",
                                    "每日自动备份",
                                    "成功",
                                    &format!(
                                        "生成 {}（{} KB，保留最近 {} 份，清理 {} 份旧快照）",
                                        info.filename,
                                        (info.size_bytes / 1024).max(1),
                                        keep,
                                        info.pruned_count
                                    ),
                                );
                            }
                            Ok(Err(e)) => {
                                warn!("每日自动备份失败: {e}");
                                tasks_bak.append_log(
                                    "-",
                                    "每日自动备份",
                                    "失败",
                                    &e.to_string(),
                                );
                            }
                            Err(e) => {
                                warn!("每日自动备份线程异常: {e}");
                            }
                        }
                    });
                }

                if trigger_digest {
                    let st_dig = Arc::clone(&storage);
                    let tasks_dig = Arc::clone(&tasks);
                    let sets_dig = settings.clone();
                    tokio::spawn(async move {
                        let built = tokio::task::spawn_blocking(move || {
                            crate::notify::build_daily_digest_report(&st_dig)
                        })
                        .await;
                        match built {
                            Ok(Ok((title, body))) => {
                                match crate::notify::send_notification(
                                    &sets_dig,
                                    "daily_digest",
                                    &title,
                                    &body,
                                )
                                .await
                                {
                                    Ok(msg) => {
                                        info!("每日运营战报推送成功: {msg}");
                                        tasks_dig.append_log("-", "每日运营战报", "成功", &msg);
                                    }
                                    Err(e) => {
                                        warn!("每日运营战报推送失败: {e}");
                                        tasks_dig.append_log(
                                            "-",
                                            "每日运营战报",
                                            "失败",
                                            &e.to_string(),
                                        );
                                    }
                                }
                            }
                            Ok(Err(e)) => warn!("生成每日运营战报失败: {e}"),
                            Err(e) => warn!("生成每日运营战报线程异常: {e}"),
                        }
                    });
                }

                if trigger_nurture {
                    let st_nur = Arc::clone(&storage);
                    let tasks_nur = Arc::clone(&tasks);
                    tokio::spawn(async move {
                        let res = tokio::task::spawn_blocking(move || {
                            run_auto_nurture_cycle(
                                &st_nur,
                                &tasks_nur,
                                true,
                                Local::now().naive_local(),
                            )
                        })
                        .await;
                        if let Ok(Err(e)) = res {
                            warn!("新号每日自动孵化巡检失败: {e}");
                        }
                    });
                }

                // 6. 每 60 秒巡检到期的客服会话回访提醒（follow_up_at），支持幂等去重、告警推送与出站 JSON 事件
                if !cancel.is_cancelled()
                    && !tasks.is_shutting_down()
                    && last_followup_check
                        .map(|t| t.elapsed() >= Duration::from_secs(60))
                        .unwrap_or(true)
                {
                    last_followup_check = Some(Instant::now());
                    let st_fu = Arc::clone(&storage);
                    let tasks_fu = Arc::clone(&tasks);
                    let cancel_fu = cancel.clone();
                    let sets_fu = settings.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if cancel_fu.is_cancelled() || tasks_fu.is_shutting_down() {
                            return;
                        }
                        if let Ok(notes) = st_fu.list_dialog_notes(None) {
                            if cancel_fu.is_cancelled() || tasks_fu.is_shutting_down() {
                                return;
                            }
                            let now_dt = Local::now().naive_local();
                            let mut notified: HashSet<String> = st_fu
                                .get_meta_value("notified_follow_ups_json")
                                .ok()
                                .flatten()
                                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                                .map(|v| v.into_iter().collect())
                                .unwrap_or_default();
                            let active_keys: HashSet<String> = notes
                                .iter()
                                .filter(|n| {
                                    n.status != "resolved" && !n.follow_up_at.trim().is_empty()
                                })
                                .map(follow_up_dedup_key)
                                .collect();
                            let orig_len = notified.len();
                            notified.retain(|k| active_keys.contains(k));
                            let pruned = notified.len() != orig_len;

                            let due = find_due_dialog_follow_ups(&notes, now_dt, &notified);
                            if !due.is_empty() {
                                for n in &due {
                                    notified.insert(follow_up_dedup_key(n));
                                }
                                if let Ok(raw) = serde_json::to_string(
                                    &notified.iter().cloned().collect::<Vec<String>>(),
                                ) {
                                    let _ = st_fu.set_meta_value("notified_follow_ups_json", &raw);
                                }

                                let acc_labels: HashMap<String, String> = st_fu
                                    .list_accounts()
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|a| (a.id.clone(), a.display_label()))
                                    .collect();

                                let mut summary_lines = Vec::new();
                                let total_due = due.len();
                                for (idx, n) in due.iter().enumerate() {
                                    let label = acc_labels
                                        .get(&n.account_id)
                                        .cloned()
                                        .unwrap_or_else(|| n.account_id.clone());
                                    let who = if n.assignee.trim().is_empty() {
                                        "未认领"
                                    } else {
                                        n.assignee.trim()
                                    };
                                    let memo: String = n.note.trim().chars().take(60).collect();
                                    if idx < 20 {
                                        summary_lines.push(format!(
                                            "- 账号 {} · 对话 {} · 负责人 {} · 预约 {}{}",
                                            label,
                                            n.dialog_id,
                                            who,
                                            n.follow_up_at.trim(),
                                            if memo.is_empty() {
                                                String::new()
                                            } else {
                                                format!(" · 备注：{memo}")
                                            }
                                        ));
                                    }
                                    crate::notify::emit_business_event_async(
                                        Arc::clone(&st_fu),
                                        "follow_up_due",
                                        json!({
                                            "account_id": n.account_id,
                                            "account_label": label,
                                            "dialog_id": n.dialog_id,
                                            "assignee": n.assignee,
                                            "status": n.status,
                                            "follow_up_at": n.follow_up_at,
                                            "note": n.note,
                                        }),
                                    );
                                }
                                if total_due > 20 {
                                    summary_lines.push(format!(
                                        "- … 其余 {} 条请前往「聚合收件箱 → 待回访」查看",
                                        total_due - 20
                                    ));
                                }

                                let brief = format!("{} 条客户回访已到期", due.len());
                                tasks_fu.append_log(
                                    "-",
                                    "客服回访提醒到期",
                                    "成功",
                                    &format!("{brief}：{}", summary_lines.join("；")),
                                );

                                if sets_fu.notify_enabled
                                    && (!sets_fu.notify_webhook_url.trim().is_empty()
                                        || (!sets_fu.notify_tg_bot_token.trim().is_empty()
                                            && !sets_fu.notify_tg_chat_id.trim().is_empty()))
                                {
                                    let title = format!("客户回访提醒到期（{} 条）", due.len());
                                    let body = format!(
                                        "以下客服会话已到达预约回访时间，请前往「聚合收件箱 → 待回访」跟进：\n{}",
                                        summary_lines.join("\n")
                                    );
                                    let sets_fu_notify = sets_fu.clone();
                                    tokio::spawn(async move {
                                        if let Err(e) = crate::notify::send_notification(
                                            &sets_fu_notify,
                                            "follow_up_due",
                                            &title,
                                            &body,
                                        )
                                        .await
                                        {
                                            warn!("回访提醒推送失败: {e}");
                                        }
                                    });
                                }
                            } else if pruned {
                                if let Ok(raw) = serde_json::to_string(
                                    &notified.iter().cloned().collect::<Vec<String>>(),
                                ) {
                                    let _ = st_fu.set_meta_value("notified_follow_ups_json", &raw);
                                }
                            }
                        }
                        // Chatwoot 延后（snoozed）全渠道会话到期自动唤醒
                        let reopened_omni = st_fu.reopen_due_snoozed_omni_conversations();
                        if !reopened_omni.is_empty() {
                            let all_inboxes = st_fu.list_omni_inboxes().unwrap_or_default();
                            let now_s = crate::storage::now_str();
                            for (inbox_id, conv_id) in reopened_omni {
                                let _ = st_fu.append_omni_message(&crate::models::OmniMessage {
                                    id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
                                    conversation_id: conv_id.clone(),
                                    inbox_id: inbox_id.clone(),
                                    message_type: "activity".to_string(),
                                    sender_type: "system".to_string(),
                                    sender_name: "系统".to_string(),
                                    content: "延后提醒时间已到，系统已自动重新打开该会话".to_string(),
                                    attachments: Vec::new(),
                                    external_msg_id: String::new(),
                                    delivery_status: "local".to_string(),
                                    error_message: String::new(),
                                    created_at: now_s.clone(),
                                });
                                let tags = all_inboxes
                                    .iter()
                                    .find(|i| i.id == inbox_id)
                                    .map(|i| i.tags.clone())
                                    .unwrap_or_default();
                                let _ = tasks_fu.sse_tx.send(crate::models::SseEvent::OmniUpdated {
                                    inbox_id,
                                    conversation_id: conv_id,
                                    inbox_tags: tags,
                                });
                            }
                        }
                        // 全渠道客服 SLA 超时未回复巡检（默认 30 分钟，幂等去重并推送告警与出站 JSON 业务事件）
                        if let Ok(all_omni_convs) = st_fu.list_omni_conversations() {
                            const OMNI_SLA_THRESHOLD_MINS: i64 = 30;
                            let now_dt = Local::now().naive_local();
                            let mut notified_sla: HashSet<String> = st_fu
                                .get_meta_value("notified_omni_sla_json")
                                .ok()
                                .flatten()
                                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                                .map(|v| v.into_iter().collect())
                                .unwrap_or_default();
                            let active_sla_keys: HashSet<String> = all_omni_convs
                                .iter()
                                .filter(|c| c.status == "open" && c.unread_count > 0)
                                .map(omni_sla_dedup_key)
                                .collect();
                            let orig_sla_len = notified_sla.len();
                            notified_sla.retain(|k| active_sla_keys.contains(k));
                            let sla_pruned = notified_sla.len() != orig_sla_len;

                            let overdue = find_overdue_omni_conversations(
                                &all_omni_convs,
                                now_dt,
                                OMNI_SLA_THRESHOLD_MINS,
                                &notified_sla,
                            );
                            if !overdue.is_empty() {
                                for (c, _) in &overdue {
                                    notified_sla.insert(omni_sla_dedup_key(c));
                                }
                                if let Ok(raw) = serde_json::to_string(
                                    &notified_sla.iter().cloned().collect::<Vec<String>>(),
                                ) {
                                    let _ = st_fu.set_meta_value("notified_omni_sla_json", &raw);
                                }
                                let inbox_names: HashMap<String, String> = st_fu
                                    .list_omni_inboxes()
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|i| (i.id, i.name))
                                    .collect();
                                let contact_names: HashMap<String, String> = st_fu
                                    .list_omni_contacts()
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|c| (c.id, c.name))
                                    .collect();
                                let mut lines = Vec::new();
                                for (idx, (c, waited)) in overdue.iter().enumerate() {
                                    let ib_name = inbox_names
                                        .get(&c.inbox_id)
                                        .cloned()
                                        .unwrap_or_else(|| c.channel_type.display_name().to_string());
                                    let ct_name = contact_names
                                        .get(&c.contact_id)
                                        .filter(|s| !s.trim().is_empty())
                                        .cloned()
                                        .unwrap_or_else(|| c.source_id.clone());
                                    let who = if c.assignee.trim().is_empty() {
                                        "未认领"
                                    } else {
                                        c.assignee.trim()
                                    };
                                    if idx < 15 {
                                        lines.push(format!(
                                            "- [{}] {} · 负责人 {} · 已等待 {} 分钟（未读 {}）",
                                            ib_name, ct_name, who, waited, c.unread_count
                                        ));
                                    }
                                    crate::notify::emit_business_event_async(
                                        Arc::clone(&st_fu),
                                        "omni_sla_overdue",
                                        json!({
                                            "conversation_id": c.id,
                                            "inbox_id": c.inbox_id,
                                            "inbox_name": ib_name,
                                            "channel_type": c.channel_type.as_str(),
                                            "contact_name": ct_name,
                                            "assignee": c.assignee,
                                            "unread_count": c.unread_count,
                                            "waited_minutes": waited,
                                        }),
                                    );
                                }
                                let title = format!(
                                    "全渠道客服超时未回复告警（{} 条超 {} 分钟）",
                                    overdue.len(),
                                    OMNI_SLA_THRESHOLD_MINS
                                );
                                let body = lines.join("\n");
                                tasks_fu.append_log("-", "全渠道SLA超时告警", "警告", &body);
                                if sets_fu.notify_enabled
                                    && (!sets_fu.notify_webhook_url.trim().is_empty()
                                        || (!sets_fu.notify_tg_bot_token.trim().is_empty()
                                            && !sets_fu.notify_tg_chat_id.trim().is_empty()))
                                {
                                    let sets_sla = sets_fu.clone();
                                    tokio::spawn(async move {
                                        let _ = crate::notify::send_notification(
                                            &sets_sla,
                                            "omni_sla_overdue",
                                            &title,
                                            &body,
                                        )
                                        .await;
                                    });
                                }
                            } else if sla_pruned {
                                if let Ok(raw) = serde_json::to_string(
                                    &notified_sla.iter().cloned().collect::<Vec<String>>(),
                                ) {
                                    let _ = st_fu.set_meta_value("notified_omni_sla_json", &raw);
                                }
                            }
                        }
                    })
                    .await;
                }

                // 7. 代理池后台定时健康巡检与可选坏代理连续失联自动热切换自愈（异步并发、不阻塞 20s 主循环且严格防重叠）
                if !cancel.is_cancelled()
                    && !tasks.is_shutting_down()
                    && settings.proxy_auto_patrol_enabled
                {
                    let patrol_interval =
                        Duration::from_secs(u64::from(settings.proxy_patrol_interval_mins.clamp(15, 1440)) * 60);
                    let due = last_proxy_patrol
                        .map(|t| t.elapsed() >= patrol_interval)
                        .unwrap_or(true);
                    if due
                        && proxy_patrol_running
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                    {
                        last_proxy_patrol = Some(Instant::now());
                        let flag_p = Arc::clone(&proxy_patrol_running);
                        let st_p = Arc::clone(&storage);
                        let tasks_p = Arc::clone(&tasks);
                        let pool_p = Arc::clone(&history_pool);
                        let cancel_p = cancel.clone();
                        let auto_fo = settings.proxy_auto_failover_enabled;
                        let fo_th = settings.proxy_failover_threshold.clamp(1, 5);
                        tokio::spawn(async move {
                            struct PatrolResetGuard(Arc<AtomicBool>);
                            impl Drop for PatrolResetGuard {
                                fn drop(&mut self) {
                                    self.0.store(false, Ordering::Release);
                                }
                            }
                            let _guard = PatrolResetGuard(flag_p);
                            if let Err(e) = crate::api::system::proxies::run_proxy_pool_patrol(
                                st_p, tasks_p, pool_p, cancel_p, auto_fo, fo_th, "system",
                            )
                            .await
                            {
                                warn!("代理池定时健康巡检异常: {e}");
                            }
                        });
                    }
                }
            }
        }
        // 优雅停机时等待在途待自毁批次完成回队写库，防止主进程退出中断 requeue 丢失撤回条目
        if let Some(h) = auto_delete_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
        }
        if let Some(h) = bot_auto_delete_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
        }
    })
}

/// 基于 `(job_id, today_str)` 计算当日确定性随机抖动后的触发时刻（`HH:MM`），
/// 既防止每日整点机械上线特征，又保证容器重启不会在同一天改变目标时刻或重复触发。
pub fn effective_daily_trigger_hm(
    job_id: &str,
    daily_time: &str,
    today_str: &str,
    jitter_minutes: u32,
) -> Option<String> {
    let base = NaiveTime::parse_from_str(daily_time.trim(), "%H:%M").ok()?;
    let jitter = jitter_minutes.min(180) as i32;
    if jitter == 0 {
        return Some(base.format("%H:%M").to_string());
    }
    // 确定性 FNV-1a 64-bit 哈希
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in job_id.as_bytes().iter().chain(b":").chain(today_str.as_bytes()) {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let span = (jitter * 2 + 1) as u64;
    let offset = (hash % span) as i32 - jitter;
    let base_mins = (base.hour() * 60 + base.minute()) as i32;
    let eff_mins = (base_mins + offset).clamp(0, 23 * 60 + 59);
    Some(format!("{:02}:{:02}", eff_mins / 60, eff_mins % 60))
}

/// 根据 `payload.account_tags` 动态过滤出当前所有非失效且命中任一标签的账号 ID（保留供单元测试兼容）。
#[cfg(test)]
pub fn resolve_account_ids_by_tags(
    accounts: &[AccountRecord],
    tags: &[String],
) -> Vec<String> {
    let wanted: std::collections::HashSet<String> = tags
        .iter()
        .map(|t| t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    accounts
        .iter()
        .filter(|a| {
            a.status != "登录失效"
                && a.status != "疑似冻结"
                && a.tags.iter().any(|t| {
                    wanted.contains(&t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
                })
        })
        .map(|a| a.id.clone())
        .collect()
}

/// 统一解析定时计划（登录检测 / 双向体检 / 同步群缓存 / 定时加群 / 沉默追单）的执行账号集合：
/// - `login_check` 与 `restriction_check` 允许包含 `登录失效` / `疑似冻结` 账号（支持代理恢复后的定时自愈复检），
///   其余写操作类任务（`sync_groups` / `join_groups` / `lead_followup`）自动跳过失效与疑似冻结账号；
/// - 同时填写显式 `explicit_ids` 与动态 `account_tags` 时执行保序并集（不再互相覆盖丢弃），两者皆空时回退为全部合规账号。
pub(crate) fn resolve_scheduled_account_ids(
    job_type: &str,
    all_accounts: &[AccountRecord],
    explicit_ids: &[String],
    account_tags: &[String],
) -> Vec<String> {
    let include_unhealthy = matches!(job_type, "login_check" | "restriction_check");
    let is_eligible = |a: &AccountRecord| {
        include_unhealthy || (a.status != "登录失效" && a.status != "疑似冻结")
    };
    let clean_explicit: Vec<&str> = explicit_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let wanted_tags: HashSet<String> = account_tags
        .iter()
        .map(|t| t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let raw_filtered = !explicit_ids.is_empty() || !account_tags.is_empty();
    if !raw_filtered {
        return all_accounts
            .iter()
            .filter(|a| is_eligible(a))
            .map(|a| a.id.clone())
            .collect();
    }
    if clean_explicit.is_empty() && wanted_tags.is_empty() {
        return Vec::new();
    }

    let eligible_ids: HashSet<&str> = all_accounts
        .iter()
        .filter(|a| is_eligible(a))
        .map(|a| a.id.as_str())
        .collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for id in clean_explicit {
        if eligible_ids.contains(id) && seen.insert(id.to_string()) {
            out.push(id.to_string());
        }
    }
    if !wanted_tags.is_empty() {
        for acc in all_accounts {
            if !is_eligible(acc) {
                continue;
            }
            let matched = acc.tags.iter().any(|t| {
                wanted_tags.contains(&t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
            });
            if matched && seen.insert(acc.id.clone()) {
                out.push(acc.id.clone());
            }
        }
    }
    out
}

pub fn is_job_due(
    job: &ScheduledJob,
    now_dt: NaiveDateTime,
    today_str: &str,
    now_hm: &str,
) -> bool {
    match job.schedule_kind.as_str() {
        "once" => {
            if !job.last_run_at.is_empty() {
                return false;
            }
            let raw = job.run_at.trim().replace('T', " ");
            let parsed = NaiveDateTime::parse_from_str(&raw, "%Y-%m-%d %H:%M")
                .or_else(|_| NaiveDateTime::parse_from_str(&raw, "%Y-%m-%d %H:%M:%S"));
            match parsed {
                Ok(target) => now_dt >= target,
                Err(_) => false,
            }
        }
        "daily" => {
            let target_hm = job.daily_time.trim();
            if target_hm.len() != 5 {
                return false;
            }
            if job.last_run_at.starts_with(today_str) {
                return false;
            }
            // 可选星期几过滤（1=周一 .. 7=周日；留空或缺失表示每天执行）
            if let Some(arr) = job.payload.get("weekdays").and_then(|v| v.as_array()) {
                let allowed: Vec<u32> = arr
                    .iter()
                    .filter_map(|v| v.as_u64())
                    .filter(|&d| (1..=7).contains(&d))
                    .map(|d| d as u32)
                    .collect();
                if !allowed.is_empty() {
                    let cur_wd = now_dt.weekday().number_from_monday();
                    if !allowed.contains(&cur_wd) {
                        return false;
                    }
                }
            }
            let jitter = job
                .payload
                .get("jitter_minutes")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .min(180) as u32;
            let Some(eff_hm) = effective_daily_trigger_hm(&job.id, target_hm, today_str, jitter)
            else {
                return false;
            };
            now_hm >= eff_hm.as_str()
        }
        _ => false,
    }
}

/// 推算定时计划的下一次预计本地触发时间（`YYYY-MM-DD HH:MM`），供管理界面展示与倒计时提示。
/// 已禁用计划、已执行完毕的单次计划或时间格式非法的计划返回 `None`。
pub fn compute_next_run_at(job: &ScheduledJob, now_dt: NaiveDateTime) -> Option<String> {
    if !job.enabled {
        return None;
    }
    match job.schedule_kind.as_str() {
        "once" => {
            if !job.last_run_at.trim().is_empty() {
                return None;
            }
            let raw = job.run_at.trim().replace('T', " ");
            let target = NaiveDateTime::parse_from_str(&raw, "%Y-%m-%d %H:%M")
                .or_else(|_| NaiveDateTime::parse_from_str(&raw, "%Y-%m-%d %H:%M:%S"))
                .ok()?;
            Some(target.format("%Y-%m-%d %H:%M").to_string())
        }
        "daily" => {
            let target_hm = job.daily_time.trim();
            if target_hm.len() != 5 || NaiveTime::parse_from_str(target_hm, "%H:%M").is_err() {
                return None;
            }
            let allowed_wds: Vec<u32> = job
                .payload
                .get("weekdays")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_u64())
                        .filter(|&d| (1..=7).contains(&d))
                        .map(|d| d as u32)
                        .collect()
                })
                .unwrap_or_default();
            let jitter = job
                .payload
                .get("jitter_minutes")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .min(180) as u32;
            let today = now_dt.date();
            for offset in 0..=8 {
                let cand_date = today + ChronoDuration::days(offset);
                if !allowed_wds.is_empty()
                    && !allowed_wds.contains(&cand_date.weekday().number_from_monday())
                {
                    continue;
                }
                let date_str = cand_date.format("%Y-%m-%d").to_string();
                if offset == 0 && job.last_run_at.starts_with(&date_str) {
                    continue;
                }
                let eff_hm = effective_daily_trigger_hm(&job.id, target_hm, &date_str, jitter)
                    .unwrap_or_else(|| target_hm.to_string());
                let eff_time = NaiveTime::parse_from_str(&eff_hm, "%H:%M").ok()?;
                let cand_dt = cand_date.and_time(eff_time);
                return Some(cand_dt.format("%Y-%m-%d %H:%M").to_string());
            }
            None
        }
        _ => None,
    }
}

/// 在任务配置 JSON 中注入来源计划标记 `_scheduled_job_id`，便于防重入并发检查。
fn tag_scheduled_payload(mut val: serde_json::Value, job_id: &str) -> serde_json::Value {
    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "_scheduled_job_id".to_string(),
            serde_json::Value::String(job_id.to_string()),
        );
    }
    val
}

static ACTIVE_BOT_SCHEDULE_JOBS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// RAII 并发重入守卫：保证同一 `bot_broadcast` / `bot_sync` 定时计划在异步执行期间绝不被手动连点或下轮巡检重叠触发。
pub(crate) struct BotScheduleRunGuard {
    job_id: String,
}

impl Drop for BotScheduleRunGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = ACTIVE_BOT_SCHEDULE_JOBS
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
        {
            set.remove(&self.job_id);
        }
    }
}

pub(crate) fn try_acquire_bot_schedule_run(job_id: &str) -> Option<BotScheduleRunGuard> {
    let mut set = ACTIVE_BOT_SCHEDULE_JOBS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if set.insert(job_id.to_string()) {
        Some(BotScheduleRunGuard {
            job_id: job_id.to_string(),
        })
    } else {
        None
    }
}

pub(crate) fn is_bot_schedule_job_running(job_id: &str) -> bool {
    ACTIVE_BOT_SCHEDULE_JOBS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(job_id)
}

/// 检查指定计划任务是否已有正在运行中的实例，防止手动连点或长耗时任务跨周期重叠撞号（覆盖 TaskManager 与异步 Bot 计划）。
pub(crate) fn is_scheduled_job_running(
    job_id: &str,
    storage: &Arc<Storage>,
    tasks: &Arc<TaskManager>,
) -> bool {
    if is_bot_schedule_job_running(job_id) {
        return true;
    }
    for rid in tasks.running_ids() {
        if let Ok(Some(t)) = storage.get_task(&rid) {
            if t.config
                .get("_scheduled_job_id")
                .and_then(|v| v.as_str())
                == Some(job_id)
            {
                return true;
            }
        }
    }
    false
}

fn default_bot_sync_alert() -> bool {
    true
}

/// 定时多 Bot 矩阵在线健康巡检计划载荷（`job_type == "bot_sync"`）：
/// 定期执行 `getMe` / `getWebhookInfo` 同步、记录异常与堆积告警，并可选自动清理 403 拉黑/已移出失效订阅者。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BotSyncSchedulePayload {
    /// 可选：指定参与巡检的 Bot ID 列表（最多 50 个；与 `bot_tags` 均为空时巡检全部托管 Bot）
    #[serde(default)]
    pub bot_ids: Vec<String>,
    /// 可选：按 Bot 分组标签动态匹配参与巡检的托管 Bot（最多 20 个）
    #[serde(default)]
    pub bot_tags: Vec<String>,
    /// 发现 Token 异常、Webhook 报错或堆积 >20 条时主动触发系统告警与 `bot_health_alert` Webhook（默认开启）
    #[serde(default = "default_bot_sync_alert")]
    pub alert_on_error: bool,
    /// 可选：巡检时顺便清理每个 Bot 下已拉黑/移出的失效订阅者记录（默认关闭）
    #[serde(default)]
    pub prune_blocked_subscribers: bool,
}

impl Default for BotSyncSchedulePayload {
    fn default() -> Self {
        Self {
            bot_ids: Vec::new(),
            bot_tags: Vec::new(),
            alert_on_error: true,
            prune_blocked_subscribers: false,
        }
    }
}

/// 根据 `BotSyncSchedulePayload` 的 `bot_ids` 与 `bot_tags` 筛选待巡检的托管 Bot 列表（兼容 `#` 标签前缀，单次巡检上限 50 个）。
pub(crate) fn select_bots_for_sync_schedule(
    all_bots: Vec<crate::models::ManagedBotRecord>,
    pl: &BotSyncSchedulePayload,
) -> Vec<crate::models::ManagedBotRecord> {
    let want_ids: std::collections::HashSet<String> = pl
        .bot_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let want_tags: std::collections::HashSet<String> = pl
        .bot_tags
        .iter()
        .map(|t| t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let raw_filtered = !pl.bot_ids.is_empty() || !pl.bot_tags.is_empty();
    if !raw_filtered {
        return all_bots.into_iter().take(50).collect();
    }
    if want_ids.is_empty() && want_tags.is_empty() {
        return Vec::new();
    }
    all_bots
        .into_iter()
        .filter(|b| {
            want_ids.contains(&b.id)
                || b.tags.iter().any(|t| {
                    want_tags.contains(
                        &t.trim().trim_start_matches('#').trim().to_ascii_lowercase(),
                    )
                })
        })
        .take(50)
        .collect()
}

/// 定时多 Bot 矩阵广播计划载荷（`job_type == "bot_broadcast"`）。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct BotBroadcastSchedulePayload {
    /// 指定参与定时广播的 Bot ID 列表（最多 50 个）
    #[serde(default)]
    pub bot_ids: Vec<String>,
    /// 按 Bot 分组标签动态匹配参与广播的托管 Bot（最多 20 个）
    #[serde(default)]
    pub bot_tags: Vec<String>,
    /// 广播目标范围：`"all"` | `"private"` | `"groups"`
    #[serde(default)]
    pub scope: String,
    /// 可选：按 Deep-Link 首触推广渠道参数精准筛选（`"__direct__"` 仅推自然无深链用户）
    #[serde(default)]
    pub campaign_filter: Option<String>,
    /// 可选：按订阅者分群业务标签精准筛选（如 `VIP询盘` / `Stars付费`）
    #[serde(default)]
    pub tag_filter: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub parse_mode: String,
    #[serde(default)]
    pub photo_url: Option<String>,
    #[serde(default)]
    pub inline_buttons: Vec<Vec<crate::models::BotInlineButton>>,
    /// 可选：底部常驻快捷键盘控制（`none` / `persistent` / `remove`，与内联按钮互斥，自动跳过频道目标）
    #[serde(default)]
    pub keyboard_mode: String,
    #[serde(default)]
    pub disable_web_page_preview: bool,
    #[serde(default)]
    pub disable_notification: bool,
    #[serde(default)]
    pub protect_content: bool,
    #[serde(default)]
    pub has_spoiler: bool,
    /// 可选：Telegram Bot API 7.4+ 私聊全屏动效 ID（群组/频道目标自动忽略）
    #[serde(default)]
    pub message_effect_id: Option<String>,
    #[serde(default)]
    pub pin_after_send: bool,
    /// 可选：发后持久化定时自动撤回（分钟，1–1440）
    #[serde(default)]
    pub auto_delete_after_mins: Option<u64>,
    #[serde(default)]
    pub delay_ms: Option<u64>,
    #[serde(default)]
    pub max_targets_per_bot: Option<usize>,
    /// 跨 Bot 全局受众去重（同一用户/群聊被前置 Bot 成功触达后后续 Bot 自动跳过，失败则自动补发）
    #[serde(default)]
    pub dedup_across_bots: bool,
}

/// 按显式 `bot_ids` 与动态 `bot_tags` 解析本次定时 Bot 广播的目标 Bot 列表（两者均空时返回全部有有效 Token 的托管 Bot，自动跳过已标记「Token异常」的失效 Bot）。
pub fn resolve_scheduled_bots(
    all_bots: &[crate::models::ManagedBotRecord],
    bot_ids: &[String],
    bot_tags: &[String],
) -> Vec<crate::models::ManagedBotRecord> {
    let clean_ids: Vec<&str> = bot_ids
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let wanted_tags: HashSet<String> = bot_tags
        .iter()
        .map(|t| t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let raw_filtered = !bot_ids.is_empty() || !bot_tags.is_empty();
    if !raw_filtered {
        return all_bots
            .iter()
            .filter(|b| !b.token.trim().is_empty() && b.status != "Token异常")
            .take(50)
            .cloned()
            .collect();
    }
    if clean_ids.is_empty() && wanted_tags.is_empty() {
        return Vec::new();
    }
    let id_set: HashSet<&str> = clean_ids.into_iter().collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for b in all_bots {
        if b.token.trim().is_empty() || b.status == "Token异常" {
            continue;
        }
        let id_match = id_set.contains(b.id.as_str());
        let tag_match = !wanted_tags.is_empty()
            && b.tags.iter().any(|t| {
                wanted_tags.contains(&t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
            });
        if (id_match || tag_match) && seen.insert(b.id.clone()) {
            out.push(b.clone());
            if out.len() >= 50 {
                break;
            }
        }
    }
    out
}

/// 定时 CRM 沉默线索自动追单计划载荷（`job_type == "lead_followup"`）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LeadFollowupSchedulePayload {
    /// 沉默阈值（小时，默认 48）
    #[serde(default = "default_fu_silent_hours")]
    pub silent_hours: u64,
    /// 允许已追单的最大次数（例如 `1` 表示仅追单已追 0 次或 1 次的线索）
    #[serde(default = "default_fu_max_followups")]
    pub max_followups: u32,
    /// 可选线索分组标签过滤
    #[serde(default)]
    pub tag_filter: String,
    /// 单次触发最多拉取的沉默线索条数（默认 100，上限 1000）
    #[serde(default = "default_fu_max_leads")]
    pub max_leads_per_run: usize,
    /// 可选指定发送号 ID 列表
    #[serde(default)]
    pub sender_account_ids: Vec<String>,
    /// 可选按账号分组标签动态匹配健康发送号
    #[serde(default)]
    pub account_tags: Vec<String>,
    /// 单发送号每日私信上限（0 表示仅受全局安全护栏控制）
    #[serde(default)]
    pub daily_limit_per_account: usize,
    /// 追单消息内容（支持文字 / 图片 / 视频附件 / 转发）
    pub content: crate::models::BroadcastContent,
    #[serde(default)]
    pub alt_texts: Vec<String>,
    /// 多步递进追单话术（Drip 序列：第 1/2/3/... 次追单按线索已追次数自动切换不同话术，留空则回退主文案）
    #[serde(default)]
    pub followup_step_texts: Vec<String>,
    #[serde(default = "default_fu_interval")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
    #[serde(default)]
    pub active_start: Option<String>,
    #[serde(default)]
    pub active_end: Option<String>,
    #[serde(default = "default_fu_true")]
    pub simulate_typing: bool,
    /// 可选热备替补标签池（发送号触发掉线/PEER_FLOOD 时自动拉起健康备用号接管追单）
    #[serde(default)]
    pub standby_tag: String,
    /// 可选最低客户意向分阈值（0–100，默认 0 表示不限；例如设 50 可将每日私信配额集中投给中高意向客户）
    #[serde(default)]
    pub min_intent_score: u8,
    /// 是否同时唤醒处于 `replied`（已回复但沉默超阈值、尚未转化）的升温客户（默认 false 仅追 `contacted`）
    #[serde(default)]
    pub include_replied: bool,
    /// 追单排序策略：`"oldest"`（最久未跟进 FIFO，默认）| `"intent_desc"`（高意向分优先，同分按最久未跟进）
    #[serde(default = "default_fu_sort_by")]
    pub sort_by: String,
}

fn default_fu_silent_hours() -> u64 {
    48
}
fn default_fu_max_followups() -> u32 {
    1
}
fn default_fu_max_leads() -> usize {
    100
}
fn default_fu_interval() -> u64 {
    20
}
fn default_fu_true() -> bool {
    true
}
fn default_fu_sort_by() -> String {
    "oldest".to_string()
}

/// 从 CRM 线索池中筛选满足沉默追单条件的客户目标列表（排除黑名单与非 `contacted` 线索，向后兼容默认入口）。
#[allow(dead_code)]
pub fn select_due_silent_lead_targets(
    storage: &Storage,
    silent_hours: u64,
    max_followups: u32,
    tag_filter: &str,
    max_leads: usize,
    now_dt: NaiveDateTime,
) -> Vec<String> {
    select_due_silent_lead_targets_with_options(
        storage,
        silent_hours,
        max_followups,
        tag_filter,
        max_leads,
        0,
        false,
        "oldest",
        now_dt,
    )
}

/// 增强版沉默追单线索筛选器：支持最低意向分过滤（`min_intent_score`）、包含「已回复但沉默未成交」升温线索（`include_replied`）
/// 及按意向分降序择优排序（`sort_by == "intent_desc"`），确保有限的每日私信配额优先投给高转化潜力客户。
#[allow(clippy::too_many_arguments)]
pub fn select_due_silent_lead_targets_with_options(
    storage: &Storage,
    silent_hours: u64,
    max_followups: u32,
    tag_filter: &str,
    max_leads: usize,
    min_intent_score: u8,
    include_replied: bool,
    sort_by: &str,
    now_dt: NaiveDateTime,
) -> Vec<String> {
    let raw_trimmed = tag_filter.trim();
    let clean_tag: String = raw_trimmed
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    // 若显式传入非空标签但剥离 `#`/控制字符后为空（如 "###"），严格 fail-closed 返回空列表，绝不静默扩大到全库所有已触达线索
    if !raw_trimmed.is_empty() && clean_tag.is_empty() {
        return Vec::new();
    }
    let tag_opt = if clean_tag.is_empty() {
        None
    } else {
        Some(clean_tag.as_str())
    };
    let mut entries = storage
        .list_leads(tag_opt, Some("contacted"), None, 50_000)
        .unwrap_or_default();
    if include_replied {
        let mut replied = storage
            .list_leads(tag_opt, Some("replied"), None, 50_000)
            .unwrap_or_default();
        entries.append(&mut replied);
    }
    let dedup_map = if !entries.is_empty() {
        let ids: Vec<i64> = entries.iter().map(|e| e.user_id).collect();
        storage.dedup_lookup_statuses(&ids).unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    let prefer_intent = sort_by.trim().eq_ignore_ascii_case("intent_desc");
    let min_score = min_intent_score.min(100);
    let timeline_counts = if min_score > 0 || prefer_intent {
        storage.lead_timeline_counts()
    } else {
        std::collections::HashMap::new()
    };
    let clamped_hours = silent_hours.clamp(1, 24 * 365 * 10);
    let cutoff = now_dt - ChronoDuration::hours(clamped_hours as i64);
    let mut seen_uids = HashSet::new();
    let mut eligible: Vec<(u8, NaiveDateTime, String)> = Vec::new();
    for e in entries {
        if !seen_uids.insert(e.user_id) {
            continue;
        }
        let stage_ok = e.status == "contacted" || (include_replied && e.status == "replied");
        if !stage_ok || e.follow_up_count > max_followups {
            continue;
        }
        if matches!(
            dedup_map.get(&e.user_id).map(String::as_str),
            Some("blacklist" | "sending")
        ) {
            continue;
        }
        let ts_raw = if !e.last_contacted_at.trim().is_empty() {
            e.last_contacted_at.trim()
        } else {
            e.updated_at.trim()
        };
        let Some(dt) = parse_follow_up_at(ts_raw) else {
            continue;
        };
        if dt > cutoff {
            continue;
        }
        let score = if min_score > 0 || prefer_intent {
            let tl_cnt = timeline_counts.get(&e.user_id).copied().unwrap_or(0);
            crate::models::compute_lead_intent_score(&e, tl_cnt, false)
        } else {
            0
        };
        if score < min_score {
            continue;
        }
        let uname = e.username.trim().trim_start_matches('@');
        let e164_phone = if uname.is_empty() && !e.phone.trim().is_empty() {
            crate::tasks::workers::normalize_e164_phone_with_default_cc(&e.phone, "").ok()
        } else {
            None
        };
        if uname.is_empty() && e164_phone.is_none() && e.user_id <= 0 {
            continue;
        }
        let target = if !uname.is_empty() {
            format!("@{uname}")
        } else if let Some(phone) = e164_phone {
            phone
        } else {
            e.user_id.to_string()
        };
        eligible.push((score, dt, target));
    }
    if prefer_intent {
        // 高意向分优先；同分时按最久未跟进（FIFO）优先唤醒
        eligible.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    } else {
        // 按最久未跟进时间升序（FIFO）优先追单，避免老沉默线索长期被新沉默线索饥饿挤压
        eligible.sort_by_key(|(_, dt, _)| *dt);
    }
    eligible
        .into_iter()
        .take(max_leads.clamp(1, 1000))
        .map(|(_, _, t)| t)
        .collect()
}

/// 定时群发起跑前热备预切换：若配置了 `standby_tag` 且目标中包含已失效/疑似冻结/已删除账号，
/// 在任务启动前即从热备池自动顶替（单轮与多轮首轮均可直接生效，且清空旧号 `access_hash` 防跨号错用），
/// 最后过滤掉仍无健康替补的不可用目标，返回 `(原账号展示名, 新热备展示名, 接管目标数)` 列表。
pub(crate) fn prebind_scheduled_broadcast_standby(
    storage: &Storage,
    cfg: &mut BroadcastTaskConfig,
    all_accounts: &[AccountRecord],
) -> Vec<(String, String, usize)> {
    let acc_by_id: HashMap<&str, &AccountRecord> =
        all_accounts.iter().map(|a| (a.id.as_str(), a)).collect();
    let mut healthy_ids: HashSet<String> = all_accounts
        .iter()
        .filter(|a| a.status != "登录失效" && a.status != "疑似冻结")
        .map(|a| a.id.clone())
        .collect();
    let mut used_ids: HashSet<String> = cfg
        .targets
        .iter()
        .filter(|t| healthy_ids.contains(&t.account_id))
        .map(|t| t.account_id.clone())
        .collect();

    let mut swapped = Vec::new();
    if !cfg.standby_tag.trim().is_empty() {
        let mut unavailable_order: Vec<String> = Vec::new();
        let mut seen_unavail: HashSet<String> = HashSet::new();
        for t in &cfg.targets {
            if !healthy_ids.contains(&t.account_id) && seen_unavail.insert(t.account_id.clone()) {
                unavailable_order.push(t.account_id.clone());
            }
        }
        for dead_aid in unavailable_order {
            let Some(standby) = crate::tasks::workers::pick_standby_account(
                storage,
                &cfg.standby_tag,
                &used_ids,
            ) else {
                break;
            };
            let dead_label = acc_by_id
                .get(dead_aid.as_str())
                .map(|a| a.display_label())
                .unwrap_or_else(|| dead_aid.clone());
            let standby_id = standby.id.clone();
            let standby_label = standby.display_label();
            used_ids.insert(standby_id.clone());
            healthy_ids.insert(standby_id.clone());
            let mut rebound_cnt = 0usize;
            for tgt in &mut cfg.targets {
                if tgt.account_id == dead_aid {
                    tgt.account_id = standby_id.clone();
                    tgt.account_label = standby_label.clone();
                    tgt.access_hash = None;
                    rebound_cnt += 1;
                }
            }
            swapped.push((dead_label, standby_label, rebound_cnt));
        }
    }

    cfg.targets.retain(|t| {
        t.group_id != 0 && t.group_id != i64::MIN && healthy_ids.contains(&t.account_id)
    });
    swapped
}

/// 派发执行一条定时计划任务（含跨请求防并发重入互斥锁、任务启动及执行状态回写）。
///
/// 安全截取任务 ID 前 8 个字符用于定时任务回执展示，杜绝短 ID 或非 ASCII 字节切片 panic。
pub(crate) fn short_task_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// 当 `manual == true`（手动试跑）时，保留原有的 `last_run_at` 不变，仅更新 `last_status`，
/// 避免试跑覆盖当日触发记录而意外取消原定的一次性或每日定时执行。
pub(crate) fn execute_scheduled_job(
    job: &ScheduledJob,
    storage: &Arc<Storage>,
    tasks: &Arc<TaskManager>,
    manual: bool,
) -> Result<String, String> {
    // 串行化定时计划派发临界区，彻底消除手动点击与 20 秒后台巡检同时触发同一计划的 TOCTOU 窗口
    static DISPATCH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _dispatch_guard = DISPATCH_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    // 在临界区内从持久化库复核最新计划状态：
    // - 自动定时触发（manual == false）必须确认计划未被删除、仍启用且仍到期，杜绝陈旧快照导致重复触发或已停用计划误执行；
    // - 手动试跑（manual == true）优先采用最新已落盘配置（兼容单元测试直接传入未落盘内存结构）。
    let active_job: ScheduledJob = if !manual {
        if tasks.is_shutting_down() {
            return Err("服务正在关闭，定时任务已顺延至下次启动执行".to_string());
        }
        let fresh = storage
            .get_scheduled_job(&job.id)
            .map_err(|e| format!("读取定时计划最新状态失败: {e}"))?
            .ok_or_else(|| "该定时计划已被删除，跳过自动触发".to_string())?;
        let now_dt = Local::now().naive_local();
        let today_str = now_dt.format("%Y-%m-%d").to_string();
        let now_hm = now_dt.format("%H:%M").to_string();
        if !fresh.enabled || !is_job_due(&fresh, now_dt, &today_str, &now_hm) {
            return Err("该定时计划已停用或本周期已触发，已跳过重复执行".to_string());
        }
        fresh
    } else {
        match storage.get_scheduled_job(&job.id) {
            Ok(Some(fresh)) => fresh,
            _ => job.clone(),
        }
    };
    let job = &active_job;

    if is_scheduled_job_running(&job.id, storage, tasks) {
        return Err("该定时计划的上一次任务仍在运行中，已跳过重叠触发".to_string());
    }
    let now = now_str();
    let disable_after = !manual && job.schedule_kind == "once";
    // 对异步后台执行的 Bot 计划（bot_broadcast / bot_sync）同步初始落盘时序，防止快速完成时后台终态被外层「已启动…」回写覆盖
    let mut initial_persist_tx: Option<tokio::sync::oneshot::Sender<()>> = None;
    let res = match job.job_type.as_str() {
        "broadcast" => {
            match serde_json::from_value::<BroadcastTaskConfig>(job.payload.clone()) {
                Ok(mut cfg) => {
                    cfg.standby_tag = cfg
                        .standby_tag
                        .trim()
                        .trim_start_matches('#')
                        .trim()
                        .chars()
                        .take(40)
                        .collect();
                    let all_accounts = storage.list_accounts().unwrap_or_default();
                    let existing_ids: HashSet<&str> =
                        all_accounts.iter().map(|a| a.id.as_str()).collect();
                    let had_any_existing = cfg
                        .targets
                        .iter()
                        .any(|t| existing_ids.contains(t.account_id.as_str()));
                    if !had_any_existing && cfg.standby_tag.is_empty() {
                        Err(crate::error::AppError::bad_request(
                            "定时群发目标对应的账号均已不存在",
                        ))
                    } else {
                        let swaps =
                            prebind_scheduled_broadcast_standby(storage, &mut cfg, &all_accounts);
                        for (dead_lbl, standby_lbl, cnt) in &swaps {
                            tasks.append_log(
                                "-",
                                "定时群发热备预切换",
                                "成功",
                                &format!(
                                    "定时计划「{}」原号 {dead_lbl} 不可用，已从热备池「#{}」预切换 {standby_lbl} 接管 {cnt} 个群组",
                                    job.name, cfg.standby_tag
                                ),
                            );
                        }
                        if cfg.targets.is_empty() {
                            Err(crate::error::AppError::bad_request(
                                "定时群发目标对应的健康账号均已不可用（已自动跳过登录失效与疑似冻结账号）",
                            ))
                        } else {
                            cfg.concurrency = cfg.concurrency.clamp(1, 5);
                            cfg.interval = cfg.interval.clamp(1, 86_400);
                            cfg.interval_max = cfg
                                .interval_max
                                .filter(|&m| m > 0)
                                .map(|m| m.clamp(cfg.interval, 86_400));
                            cfg.rounds = cfg.rounds.min(10_000);
                            cfg.round_interval = cfg.round_interval.min(86_400);
                            cfg.daily_limit_per_account = cfg.daily_limit_per_account.min(100_000);
                            cfg.auto_delete_after_secs = cfg.auto_delete_after_secs.min(86_400);
                            for t in &mut cfg.targets {
                                t.topic_id = t.topic_id.filter(|&id| id > 0);
                            }
                            let total = if cfg.rounds == 0 {
                                cfg.targets.len()
                            } else {
                                cfg.targets.len().saturating_mul(cfg.rounds as usize)
                            };
                            let name = format!("[定时] {}", job.name);
                            serde_json::to_value(cfg)
                                .map_err(|e| {
                                    crate::error::AppError::internal(format!(
                                        "序列化定时群发配置失败: {e}"
                                    ))
                                })
                                .and_then(|val| {
                                    let tagged = tag_scheduled_payload(val, &job.id);
                                    tasks
                                        .start_task(name, TaskKind::Broadcast, tagged, total)
                                        .map(|t| format!("已启动群发任务 ({})", short_task_id(&t.id)))
                                })
                        }
                    }
                }
                Err(e) => Err(crate::error::AppError::bad_request(format!(
                    "群发计划配置无效: {e}"
                ))),
            }
        }
        "login_check" | "restriction_check" | "sync_groups" => {
            let explicit_ids: Vec<String> = job
                .payload
                .get("account_ids")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let account_tags: Vec<String> = job
                .payload
                .get("account_tags")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let all_accounts = storage.list_accounts().unwrap_or_default();
            let ids = resolve_scheduled_account_ids(
                &job.job_type,
                &all_accounts,
                &explicit_ids,
                &account_tags,
            );
            if ids.is_empty() {
                Err(crate::error::AppError::bad_request(if job.job_type == "sync_groups" {
                    "当前无可同步群缓存的健康账号"
                } else {
                    "当前无可检测账号"
                }))
            } else {
                let interval = job
                    .payload
                    .get("interval")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(3)
                    .min(86_400);
                let concurrency = job
                    .payload
                    .get("concurrency")
                    .and_then(|v| v.as_u64())
                    .map(|c| (c as usize).clamp(1, 5))
                    .unwrap_or(1);
                let total = ids.len();
                let cfg = AccountIdsTaskConfig {
                    account_ids: ids,
                    interval,
                    concurrency,
                };
                let (kind, ok_prefix) = match job.job_type.as_str() {
                    "login_check" => (TaskKind::LoginCheck, "已启动体检任务"),
                    "sync_groups" => (TaskKind::SyncGroups, "已启动同步群缓存任务"),
                    _ => (TaskKind::RestrictionCheck, "已启动体检任务"),
                };
                let name = format!("[定时] {}", job.name);
                serde_json::to_value(cfg)
                    .map_err(|e| {
                        crate::error::AppError::internal(format!("序列化定时体检配置失败: {e}"))
                    })
                    .and_then(|val| {
                        let tagged = tag_scheduled_payload(val, &job.id);
                        tasks
                            .start_task(name, kind, tagged, total)
                            .map(|t| format!("{ok_prefix} ({})", short_task_id(&t.id)))
                    })
            }
        }
        "warmup" => match serde_json::from_value::<WarmupTaskConfig>(job.payload.clone()) {
            Ok(mut cfg) => {
                // 先记录原始配置是否显式指定了筛选条件：若显式传入非空但全为空白/`#` 的标签或账号 ID，
                // 严禁静默退化扩大为全库账号（与 resolve_scheduled_account_ids 严格对齐）
                let raw_filtered = !cfg.account_tags.is_empty() || !cfg.account_ids.is_empty();
                cfg.account_tags = cfg
                    .account_tags
                    .into_iter()
                    .map(|t| {
                        t.trim()
                            .trim_start_matches('#')
                            .trim()
                            .chars()
                            .filter(|c| !c.is_control())
                            .collect::<String>()
                            .trim()
                            .to_string()
                    })
                    .filter(|t| !t.is_empty())
                    .collect();
                let all_accounts = storage.list_accounts().unwrap_or_default();
                if !cfg.account_tags.is_empty() {
                    cfg.account_ids =
                        crate::tasks::workers::resolve_warmup_account_ids(&cfg, &all_accounts);
                } else if !raw_filtered {
                    cfg.account_ids = all_accounts
                        .into_iter()
                        .filter(|a| a.status != "登录失效" && a.status != "疑似冻结")
                        .map(|a| a.id)
                        .collect();
                } else {
                    let healthy_ids: HashSet<String> = all_accounts
                        .iter()
                        .filter(|a| a.status != "登录失效" && a.status != "疑似冻结")
                        .map(|a| a.id.clone())
                        .collect();
                    let mut seen = HashSet::new();
                    cfg.account_ids = cfg
                        .account_ids
                        .into_iter()
                        .map(|id| id.trim().to_string())
                        .filter(|id| healthy_ids.contains(id) && seen.insert(id.clone()))
                        .collect();
                }
                if cfg.account_ids.is_empty() {
                    Err(crate::error::AppError::bad_request("当前无可养号的健康账号（已自动跳过登录失效与疑似冻结账号）"))
                } else {
                    cfg.concurrency = cfg.concurrency.clamp(1, 5);
                    cfg.action_interval_min = cfg.action_interval_min.min(3600);
                    cfg.action_interval_max = cfg
                        .action_interval_max
                        .clamp(cfg.action_interval_min, 3600);
                    cfg.account_interval = cfg.account_interval.min(86_400);
                    cfg.reaction_probability = cfg.reaction_probability.min(100);
                    cfg.graduate_after_runs = cfg.graduate_after_runs.min(365);
                    cfg.graduate_remove_tag = cfg
                        .graduate_remove_tag
                        .trim()
                        .trim_start_matches('#')
                        .trim()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(24)
                        .collect::<String>()
                        .trim()
                        .to_string();
                    cfg.graduate_add_tag = cfg
                        .graduate_add_tag
                        .trim()
                        .trim_start_matches('#')
                        .trim()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(24)
                        .collect::<String>()
                        .trim()
                        .to_string();
                    let total = cfg.account_ids.len();
                    let name = format!("[定时] {}", job.name);
                    serde_json::to_value(cfg)
                        .map_err(|e| {
                            crate::error::AppError::internal(format!("序列化定时养号配置失败: {e}"))
                        })
                        .and_then(|val| {
                            let tagged = tag_scheduled_payload(val, &job.id);
                            tasks
                                .start_task(name, TaskKind::Warmup, tagged, total)
                                .map(|t| format!("已启动养号任务 ({})", short_task_id(&t.id)))
                        })
                }
            }
            Err(e) => Err(crate::error::AppError::bad_request(format!(
                "养号计划配置无效: {e}"
            ))),
        },
        "join_groups" => match serde_json::from_value::<JoinGroupsTaskConfig>(job.payload.clone()) {
            Ok(mut cfg) => {
                if cfg.targets.is_empty() {
                    if let Some(raw_text) = job.payload.get("text").and_then(|v| v.as_str()) {
                        if let Ok(parsed) = crate::telegram::parser::parse_group_targets(raw_text) {
                            cfg.targets = parsed;
                        }
                    }
                }
                let all_accounts = storage.list_accounts().unwrap_or_default();
                cfg.account_ids = resolve_scheduled_account_ids(
                    "join_groups",
                    &all_accounts,
                    &cfg.account_ids,
                    &cfg.account_tags,
                );
                if cfg.account_ids.is_empty() {
                    Err(crate::error::AppError::bad_request(
                        "当前无可加群的健康账号（已自动跳过登录失效与疑似冻结账号）",
                    ))
                } else if cfg.targets.is_empty() {
                    Err(crate::error::AppError::bad_request("定时加群目标链接为空"))
                } else {
                    cfg.concurrency = cfg.concurrency.clamp(1, 5);
                    cfg.daily_limit_per_account = cfg.daily_limit_per_account.min(1000);
                    cfg.group_interval = cfg.group_interval.min(86_400);
                    cfg.group_interval_max = cfg
                        .group_interval_max
                        .filter(|&m| m > 0)
                        .map(|m| m.clamp(cfg.group_interval, 86_400));
                    cfg.account_interval = cfg.account_interval.min(86_400);
                    let total = cfg.account_ids.len().saturating_mul(cfg.targets.len());
                    let name = format!("[定时] {}", job.name);
                    serde_json::to_value(cfg)
                        .map_err(|e| {
                            crate::error::AppError::internal(format!("序列化定时加群配置失败: {e}"))
                        })
                        .and_then(|val| {
                            let tagged = tag_scheduled_payload(val, &job.id);
                            tasks
                                .start_task(name, TaskKind::JoinGroups, tagged, total)
                                .map(|t| format!("已启动加群任务 ({})", short_task_id(&t.id)))
                        })
                }
            }
            Err(e) => Err(crate::error::AppError::bad_request(format!(
                "定时加群配置无效: {e}"
            ))),
        },
        "proxy_check" => {
            let cfg = serde_json::from_value::<ProxyCheckTaskConfig>(job.payload.clone())
                .unwrap_or(ProxyCheckTaskConfig {
                    auto_replace: true,
                    notify: true,
                });
            let total = storage.list_proxy_pool().map(|v| v.len()).unwrap_or(0);
            if total == 0 {
                Ok("代理资产池为空，本轮跳过巡检".to_string())
            } else {
                let name = format!("[定时] {}", job.name);
                serde_json::to_value(cfg)
                    .map_err(|e| {
                        crate::error::AppError::internal(format!("序列化代理巡检配置失败: {e}"))
                    })
                    .and_then(|val| {
                        let tagged = tag_scheduled_payload(val, &job.id);
                        tasks
                            .start_task(name, TaskKind::ProxyCheck, tagged, total)
                            .map(|t| format!("已启动代理池巡检任务 ({})", short_task_id(&t.id)))
                    })
            }
        }
        "lead_followup" => {
            match serde_json::from_value::<LeadFollowupSchedulePayload>(job.payload.clone()) {
                Ok(pl) => {
                    let all_accounts = storage.list_accounts().unwrap_or_default();
                    let sender_ids = resolve_scheduled_account_ids(
                        "lead_followup",
                        &all_accounts,
                        &pl.sender_account_ids,
                        &pl.account_tags,
                    );
                    if sender_ids.is_empty() {
                        Err(crate::error::AppError::bad_request(
                            "定时追单无可用健康发送账号",
                        ))
                    } else if pl.content.kind == "poll" {
                        Err(crate::error::AppError::bad_request(
                            "定时沉默追单不支持原生投票，请修改为文字/配图/附件/转发模式",
                        ))
                    } else if let Err(e) =
                        crate::telegram::parser::validate_broadcast_content(&pl.content, true)
                    {
                        Err(e)
                    } else {
                        let raw_tag_trim = pl.tag_filter.trim();
                        let clean_tag_filter: String = raw_tag_trim
                            .trim_start_matches('#')
                            .trim()
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(40)
                            .collect::<String>()
                            .trim()
                            .to_string();
                        if !raw_tag_trim.is_empty() && clean_tag_filter.is_empty() {
                            Err(crate::error::AppError::bad_request(
                                "定时沉默追单线索标签筛选无效（不能仅包含 # 或控制字符）",
                            ))
                        } else {
                            let targets = select_due_silent_lead_targets_with_options(
                                storage,
                                pl.silent_hours.clamp(1, 24 * 365 * 10),
                                pl.max_followups.min(100),
                                &clean_tag_filter,
                                pl.max_leads_per_run,
                                pl.min_intent_score.min(100),
                                pl.include_replied,
                                &pl.sort_by,
                                Local::now().naive_local(),
                            );
                            if targets.is_empty() {
                                Ok("本轮暂无满足沉默条件的待追单线索，已跳过".to_string())
                            } else {
                                let total = targets.len();
                                let primary_sender = sender_ids[0].clone();
                                let clamped_interval = pl.interval.clamp(1, 3600);
                                let dcfg = DirectTaskConfig {
                                    reader_account_id: primary_sender.clone(),
                                    sender_account_id: primary_sender,
                                    sender_account_ids: sender_ids,
                                    daily_limit_per_account: pl.daily_limit_per_account.min(100_000),
                                    group_id: 0,
                                    group_title: format!("定时沉默追单 ({total}人)"),
                                    extra_groups: Vec::new(),
                                    custom_targets: targets,
                                    content: pl.content,
                                    interval: clamped_interval,
                                    interval_max: pl
                                        .interval_max
                                        .filter(|&m| m > 0)
                                        .map(|m| m.clamp(clamped_interval, 3600)),
                                    watch_options: None,
                                    use_dedup_ledger: true,
                                    active_start: pl.active_start,
                                    active_end: pl.active_end,
                                    alt_texts: pl.alt_texts.into_iter().take(50).collect(),
                                    save_to_lead_pool: true,
                                    lead_tag: clean_tag_filter,
                                    capture_only: false,
                                    simulate_typing: pl.simulate_typing,
                                    followup_mode: true,
                                    followup_include_replied: pl.include_replied,
                                    followup_step_texts: pl
                                        .followup_step_texts
                                        .into_iter()
                                        .take(10)
                                        .map(|s| s.trim().to_string())
                                        .collect(),
                                    standby_tag: pl
                                        .standby_tag
                                        .trim()
                                        .trim_start_matches('#')
                                        .trim()
                                        .chars()
                                        .filter(|c| !c.is_control())
                                        .take(40)
                                        .collect::<String>()
                                        .trim()
                                        .to_string(),
                                };
                                let name = format!("[定时追单] {} ({total}人)", job.name);
                                serde_json::to_value(dcfg)
                                    .map_err(|e| {
                                        crate::error::AppError::internal(format!(
                                            "序列化定时追单配置失败: {e}"
                                        ))
                                    })
                                    .and_then(|val| {
                                        let tagged = tag_scheduled_payload(val, &job.id);
                                        tasks
                                            .start_task(name, TaskKind::DirectList, tagged, total)
                                            .map(|t| format!("已启动沉默追单 {total} 人 ({})", short_task_id(&t.id)))
                                    })
                            }
                        }
                    }
                }
                Err(e) => Err(crate::error::AppError::bad_request(format!(
                    "定时沉默追单配置无效: {e}"
                ))),
            }
        }
        "bot_broadcast" => {
            match serde_json::from_value::<BotBroadcastSchedulePayload>(job.payload.clone()) {
                Ok(pl) => {
                    let all_bots = storage.list_managed_bots().unwrap_or_default();
                    let matched_bots = resolve_scheduled_bots(&all_bots, &pl.bot_ids, &pl.bot_tags);
                    if matched_bots.is_empty() {
                        Err(crate::error::AppError::bad_request(
                            "定时 Bot 广播未匹配到任何可用的托管 Bot",
                        ))
                    } else {
                        let clean_buttons = crate::api::bots::validate_bot_broadcast_filters(
                            &pl.scope,
                            pl.tag_filter.as_deref(),
                        )
                        .and_then(|(norm_scope, norm_tag)| {
                            let pm = pl.parse_mode.trim().to_ascii_lowercase();
                            if !pm.is_empty() && !matches!(pm.as_str(), "plain" | "markdown" | "html") {
                                return Err(crate::error::AppError::bad_request(
                                    "定时 Bot 广播富文本解析模式无效（仅支持 plain / markdown / html）",
                                ));
                            }
                            if let Some(ref eid) = pl.message_effect_id {
                                let raw = eid.trim();
                                if !raw.is_empty()
                                    && crate::telegram::bot_ops::normalize_bot_message_effect_id(raw)
                                        .is_empty()
                                {
                                    return Err(crate::error::AppError::bad_request(
                                        "定时 Bot 广播私聊动效 ID 无效",
                                    ));
                                }
                            }
                            crate::telegram::bot_ops::validate_bot_text_and_photo_url(
                                &pl.text,
                                pl.photo_url.as_deref(),
                                "定时 Bot 广播消息内容或图片 URL 不能同时为空",
                            )?;
                            let btns = crate::telegram::bot_ops::validate_inline_buttons(
                                &pl.inline_buttons,
                            )?;
                            let kb_mode =
                                crate::telegram::bot_ops::validate_bot_keyboard_mode_for_batch(
                                    &pl.keyboard_mode,
                                    &btns,
                                )?;
                            Ok((btns, kb_mode, norm_scope, norm_tag))
                        });
                        match clean_buttons {
                            Err(e) => Err(e),
                            Ok((buttons, kb_mode_norm, norm_scope, norm_tag)) => {
                                let bot_cnt = matched_bots.len();
                                let job_id_bg = job.id.clone();
                                let job_name = job.name.clone();
                                let job_sched_kind = job.schedule_kind.clone();
                                let st_bg = Arc::clone(storage);
                                let tasks_bg = Arc::clone(tasks);
                                let is_manual_run = manual;
                                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                                    let Some(run_guard) = try_acquire_bot_schedule_run(&job.id) else {
                                        return Err("该定时 Bot 广播仍在运行中，已跳过重叠触发".to_string());
                                    };
                                    let (persist_tx, persist_rx) = tokio::sync::oneshot::channel::<()>();
                                    initial_persist_tx = Some(persist_tx);
                                    handle.spawn(async move {
                                        let _run_guard = run_guard;
                                        let st_sets = Arc::clone(&st_bg);
                                        let settings = tokio::task::spawn_blocking(move || {
                                            st_sets.get_settings().unwrap_or_default()
                                        })
                                        .await
                                        .unwrap_or_default();
                                        let scope = norm_scope;
                                        let delay = Duration::from_millis(
                                            pl.delay_ms.unwrap_or(80).clamp(50, 5000),
                                        );
                                        let cap_per_bot = pl
                                            .max_targets_per_bot
                                            .unwrap_or(200)
                                            .clamp(
                                                1,
                                                crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT,
                                            );
                                        let mut total_targets = 0usize;
                                        let mut total_sent = 0usize;
                                        let mut total_failed = 0usize;
                                        let mut total_blocked = 0usize;
                                        let mut total_dedup_skipped = 0usize;
                                        let mut globally_delivered: HashSet<i64> = HashSet::new();
                                        let mut interrupted_by_shutdown = false;

                                        for bot in matched_bots {
                                            if tasks_bg.is_shutting_down() {
                                                interrupted_by_shutdown = true;
                                                break;
                                            }
                                            let st_subs = Arc::clone(&st_bg);
                                            let bid_subs = bot.id.clone();
                                            let raw_subs = tokio::task::spawn_blocking(move || {
                                                st_subs
                                                    .list_bot_subscribers(&bid_subs)
                                                    .unwrap_or_default()
                                            })
                                            .await
                                            .unwrap_or_default();
                                            let targets: Vec<crate::models::BotSubscriberRecord> =
                                                crate::telegram::bot_ops::filter_bot_broadcast_targets_with_tag(
                                                    raw_subs,
                                                    &scope,
                                                    pl.campaign_filter.as_deref(),
                                                    norm_tag.as_deref(),
                                                    None,
                                                )
                                                .into_iter()
                                                .take(cap_per_bot)
                                                .collect();
                                            let auto_del_mins =
                                                pl.auto_delete_after_mins.unwrap_or(0).min(1440);
                                            let shutdown_tok = tasks_bg.shutdown_token();
                                            let mut bot_sent = 0usize;
                                            let mut bot_failed = 0usize;
                                            let mut bot_attempted = 0usize;
                                            for sub in targets {
                                                if tasks_bg.is_shutting_down()
                                                    || shutdown_tok.is_cancelled()
                                                {
                                                    interrupted_by_shutdown = true;
                                                    break;
                                                }
                                                total_targets += 1;
                                                if crate::telegram::bot_ops::should_skip_matrix_broadcast_duplicate(
                                                    pl.dedup_across_bots,
                                                    &globally_delivered,
                                                    sub.chat_id,
                                                ) {
                                                    total_dedup_skipped += 1;
                                                    continue;
                                                }
                                                if bot_attempted > 0 {
                                                    tokio::select! {
                                                        biased;
                                                        _ = shutdown_tok.cancelled() => {
                                                            interrupted_by_shutdown = true;
                                                            break;
                                                        }
                                                        _ = tokio::time::sleep(delay) => {}
                                                    }
                                                }
                                                bot_attempted += 1;
                                                let rendered = crate::telegram::bot_ops::render_bot_reply_template_with_context_for_mode(
                                                    &pl.text,
                                                    &sub.title,
                                                    &sub.username,
                                                    sub.chat_id,
                                                    &bot.name,
                                                    &sub.start_param,
                                                    "",
                                                    &pl.parse_mode,
                                                );
                                                let rendered_btns = crate::telegram::bot_ops::render_bot_rule_inline_buttons(
                                                    &buttons,
                                                    &sub.title,
                                                    &sub.username,
                                                    sub.chat_id,
                                                    &bot.name,
                                                    &sub.start_param,
                                                    "",
                                                );
                                                let per_target_markup = crate::telegram::bot_ops::resolve_multi_bot_target_reply_markup(
                                                    &rendered_btns,
                                                    &kb_mode_norm,
                                                    &bot,
                                                    &sub.chat_type,
                                                );
                                                let Some((send_res, effective_chat_id)) =
                                                    crate::api::bots::send_bot_to_subscriber_resilient(
                                                        &shutdown_tok,
                                                        &st_bg,
                                                        &bot.id,
                                                        sub.chat_id,
                                                        |target_str| {
                                                            let settings_c = settings.clone();
                                                            let token_c = bot.token.clone();
                                                            let rendered_c = rendered.clone();
                                                            let parse_mode_c = pl.parse_mode.clone();
                                                            let photo_c = pl.photo_url.clone();
                                                            let markup_c = per_target_markup.clone();
                                                            let effect_c = pl.message_effect_id.clone();
                                                            let disable_preview = pl.disable_web_page_preview;
                                                            let disable_notify = pl.disable_notification;
                                                            let protect = pl.protect_content;
                                                            let spoiler = pl.has_spoiler;
                                                            async move {
                                                                crate::telegram::bot_ops::send_bot_message_full_with_effect(
                                                                    &settings_c,
                                                                    &token_c,
                                                                    &target_str,
                                                                    &rendered_c,
                                                                    &parse_mode_c,
                                                                    photo_c.as_deref(),
                                                                    markup_c,
                                                                    disable_preview,
                                                                    disable_notify,
                                                                    protect,
                                                                    None,
                                                                    spoiler,
                                                                    effect_c.as_deref(),
                                                                )
                                                                .await
                                                            }
                                                        },
                                                    )
                                                    .await
                                                else {
                                                    interrupted_by_shutdown = true;
                                                    break;
                                                };
                                                let target_chat_str = effective_chat_id.to_string();
                                                match send_res {
                                                    Ok(mid) => {
                                                        bot_sent += 1;
                                                        total_sent += 1;
                                                        if pl.dedup_across_bots {
                                                            if sub.chat_id != 0 {
                                                                globally_delivered.insert(sub.chat_id);
                                                            }
                                                            if effective_chat_id != 0 {
                                                                globally_delivered.insert(effective_chat_id);
                                                            }
                                                        }
                                                        if auto_del_mins > 0 && mid > 0 {
                                                            enqueue_bot_auto_delete_async(
                                                                &st_bg,
                                                                PendingBotAutoDelete {
                                                                    bot_id: bot.id.clone(),
                                                                    chat_target: target_chat_str
                                                                        .clone(),
                                                                    message_id: mid,
                                                                    delete_at_ts: chrono::Utc::now()
                                                                        .timestamp()
                                                                        + (auto_del_mins as i64)
                                                                            * 60,
                                                                    retry_count: 0,
                                                                },
                                                            )
                                                            .await;
                                                        }
                                                        if pl.pin_after_send
                                                            && sub.chat_type != "private"
                                                            && mid > 0
                                                        {
                                                            tokio::select! {
                                                                biased;
                                                                _ = shutdown_tok.cancelled() => {
                                                                    interrupted_by_shutdown = true;
                                                                    break;
                                                                }
                                                                _ = crate::telegram::bot_ops::pin_bot_chat_message(
                                                                    &settings,
                                                                    &bot.token,
                                                                    &target_chat_str,
                                                                    mid,
                                                                ) => {}
                                                            }
                                                        }
                                                    }
                                                    Err(err) => {
                                                        bot_failed += 1;
                                                        total_failed += 1;
                                                        if err.code == 401 {
                                                            let st_401 = Arc::clone(&st_bg);
                                                            let bid_401 = bot.id.clone();
                                                            let err_desc = format!(
                                                                "Bot Token 无效或已被吊销 ({})",
                                                                err.description
                                                            );
                                                            let _ = tokio::task::spawn_blocking(move || {
                                                                crate::api::bots::mark_bot_token_unauthorized(
                                                                    &st_401,
                                                                    &bid_401,
                                                                    &err_desc,
                                                                );
                                                            })
                                                            .await;
                                                            break;
                                                        } else if err.code == 403 {
                                                            total_blocked += 1;
                                                            let st_blk = Arc::clone(&st_bg);
                                                            let bid_blk = bot.id.clone();
                                                            let cid_blk = effective_chat_id;
                                                            let _ = tokio::task::spawn_blocking(move || {
                                                                let _ = st_blk
                                                                    .mark_bot_subscriber_blocked(
                                                                        &bid_blk,
                                                                        cid_blk,
                                                                        true,
                                                                    );
                                                            })
                                                            .await;
                                                        } else if err.code == 429 {
                                                            let wait =
                                                                err.retry_after.unwrap_or(3).min(15);
                                                            tokio::select! {
                                                                biased;
                                                                _ = shutdown_tok.cancelled() => {
                                                                    interrupted_by_shutdown = true;
                                                                    break;
                                                                }
                                                                _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            if bot_sent > 0 {
                                                let st_upd = Arc::clone(&st_bg);
                                                let bid_upd = bot.id.clone();
                                                let _ = tokio::task::spawn_blocking(move || {
                                                    let _ = st_upd.update_managed_bot_in_place(
                                                        &bid_upd,
                                                        |b| {
                                                            b.total_sent = b
                                                                .total_sent
                                                                .saturating_add(bot_sent as u64);
                                                            b.updated_at = now_str();
                                                        },
                                                    );
                                                })
                                                .await;
                                            }
                                            if bot_sent > 0 || bot_failed > 0 {
                                                crate::telegram::bot_ops::BotRunnerManager::global()
                                                    .record_event(
                                                        crate::telegram::bot_ops::BotActivityEvent {
                                                            id: uuid::Uuid::new_v4().to_string(),
                                                            bot_id: bot.id.clone(),
                                                            direction: "out".to_string(),
                                                            kind: "manual".to_string(),
                                                            chat_id: 0,
                                                            message_id: 0,
                                                            thread_id: 0,
                                                            group_chat_id: 0,
                                                            sender_user_id: 0,
                                                            chat_type: "broadcast".to_string(),
                                                            sender_name: format!("[定时] {job_name}"),
                                                            username: String::new(),
                                                            text: pl.text.chars().take(400).collect(),
                                                            note: format!(
                                                                "定时广播完成：成功 {bot_sent} / 失败 {bot_failed}"
                                                            ),
                                                            created_at: now_str(),
                                                            ..Default::default()
                                                        },
                                                    );
                                            }
                                        }

                                        let final_summary = format!(
                                            "{bot_cnt} 个 Bot · 目标 {total_targets} / 成功 {total_sent} / 失败 {total_failed}（新标拉黑 {total_blocked}{}）",
                                            if total_dedup_skipped > 0 {
                                                format!("，跨 Bot 去重跳过 {total_dedup_skipped}")
                                            } else {
                                                String::new()
                                            }
                                        );
                                        tasks_bg.append_log(
                                            "-",
                                            "定时 Bot 广播",
                                            if !interrupted_by_shutdown
                                                && (total_sent > 0 || total_failed == 0)
                                            {
                                                "成功"
                                            } else {
                                                "失败"
                                            },
                                            &format!("「{job_name}」· {final_summary}"),
                                        );
                                        // 等待外层完成初始「已启动…」状态落盘后再写终态摘要，彻底消除快速完成时的状态回写竞态
                                        let _ = persist_rx.await;
                                        let st_fin = Arc::clone(&st_bg);
                                        let tasks_fin = Arc::clone(&tasks_bg);
                                        let finished_at = now_str();
                                        let run_failed = total_targets > 0
                                            && total_sent == 0
                                            && total_failed > 0;
                                        let status_text = if interrupted_by_shutdown {
                                            format!("服务停止中断 ({finished_at}): {final_summary}")
                                        } else if is_manual_run {
                                            format!("手动试跑完成 ({finished_at}): {final_summary}")
                                        } else {
                                            format!("完成：{final_summary}")
                                        };
                                        let _ = tokio::task::spawn_blocking(move || {
                                            let _ = settle_async_scheduled_job_outcome(
                                                &st_fin,
                                                &tasks_fin,
                                                &job_id_bg,
                                                &job_name,
                                                "bot_broadcast",
                                                &job_sched_kind,
                                                is_manual_run,
                                                interrupted_by_shutdown,
                                                run_failed,
                                                &status_text,
                                                &finished_at,
                                            );
                                        })
                                        .await;
                                    });
                                }
                                Ok(format!("已启动定时 Bot 广播（{bot_cnt} 个 Bot）"))
                            }
                        }
                    }
                }
                Err(e) => Err(crate::error::AppError::bad_request(format!(
                    "定时 Bot 广播配置无效: {e}"
                ))),
            }
        }
        "bot_sync" => {
            match serde_json::from_value::<BotSyncSchedulePayload>(job.payload.clone()) {
                Ok(pl) => {
                    let all_bots = storage.list_managed_bots().unwrap_or_default();
                    let matched_bots = select_bots_for_sync_schedule(all_bots, &pl);
                    if matched_bots.is_empty() {
                        Err(crate::error::AppError::bad_request(
                            "定时 Bot 巡检未匹配到任何托管 Bot，请检查配置或先添加 Bot",
                        ))
                    } else {
                        let bot_cnt = matched_bots.len();
                        let job_id_bg = job.id.clone();
                        let job_name = job.name.clone();
                        let job_sched_kind = job.schedule_kind.clone();
                        let st_bg = Arc::clone(storage);
                        let tasks_bg = Arc::clone(tasks);
                        let is_manual_run = manual;
                        if let Ok(handle) = tokio::runtime::Handle::try_current() {
                            let Some(run_guard) = try_acquire_bot_schedule_run(&job.id) else {
                                return Err("该定时 Bot 巡检仍在运行中，已跳过重叠触发".to_string());
                            };
                            let (persist_tx, persist_rx) = tokio::sync::oneshot::channel::<()>();
                            initial_persist_tx = Some(persist_tx);
                            handle.spawn(async move {
                                let _run_guard = run_guard;
                                let st_sets = Arc::clone(&st_bg);
                                let settings = tokio::task::spawn_blocking(move || {
                                    st_sets.get_settings().unwrap_or_default()
                                })
                                .await
                                .unwrap_or_default();
                                let mut ok_count = 0usize;
                                let mut error_items: Vec<String> = Vec::new();
                                let mut warn_items: Vec<String> = Vec::new();
                                let mut total_pruned = 0usize;
                                let mut interrupted_by_shutdown = false;

                                let shutdown_tok = tasks_bg.shutdown_token();
                                for (idx, bot) in matched_bots.into_iter().enumerate() {
                                    if tasks_bg.is_shutting_down() || shutdown_tok.is_cancelled() {
                                        interrupted_by_shutdown = true;
                                        break;
                                    }
                                    if idx > 0 {
                                        tokio::select! {
                                            biased;
                                            _ = shutdown_tok.cancelled() => {
                                                interrupted_by_shutdown = true;
                                                break;
                                            }
                                            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                                        }
                                    }
                                    let label = bot.display_label();
                                    let snap_res = tokio::select! {
                                        biased;
                                        _ = shutdown_tok.cancelled() => {
                                            interrupted_by_shutdown = true;
                                            break;
                                        }
                                        r = crate::telegram::bot_ops::fetch_bot_full_snapshot(
                                            &settings,
                                            &bot.token,
                                        ) => r,
                                    };
                                    match snap_res {
                                        Ok(snap) => {
                                            ok_count += 1;
                                            let pending = snap.webhook_pending_count;
                                            let wh_err = snap.webhook_last_error.clone();
                                            let st_upd = Arc::clone(&st_bg);
                                            let bid_upd = bot.id.clone();
                                            let stopped_polling = tokio::task::spawn_blocking(move || {
                                                let mut disabled = false;
                                                let _ = st_upd.update_managed_bot_in_place(
                                                    &bid_upd,
                                                    |x| {
                                                        disabled = crate::telegram::bot_ops::apply_bot_live_snapshot(x, snap);
                                                    },
                                                );
                                                disabled
                                            })
                                            .await
                                            .unwrap_or(false);
                                            if stopped_polling {
                                                crate::telegram::bot_ops::BotRunnerManager::global()
                                                    .stop_bot(&bot.id);
                                            }
                                            if pending > 20 || !wh_err.trim().is_empty() {
                                                warn_items.push(format!(
                                                    "{label}（待处理 {pending}{}{})",
                                                    if wh_err.trim().is_empty() { "" } else { " / " },
                                                    wh_err.trim()
                                                ));
                                            }
                                        }
                                        Err(e) => {
                                            let msg = e.to_string();
                                            let err_status =
                                                crate::telegram::bot_ops::classify_bot_sync_error_status(&msg);
                                            let st_err = Arc::clone(&st_bg);
                                            let bid_err = bot.id.clone();
                                            let msg_b = msg.clone();
                                            let _ = tokio::task::spawn_blocking(move || {
                                                if err_status == "Token异常" {
                                                    crate::api::bots::mark_bot_token_unauthorized(
                                                        &st_err,
                                                        &bid_err,
                                                        &msg_b,
                                                    );
                                                } else {
                                                    let _ = st_err.update_managed_bot_in_place(
                                                        &bid_err,
                                                        |x| {
                                                            x.status = err_status.to_string();
                                                            x.last_error = msg_b;
                                                            x.updated_at = now_str();
                                                        },
                                                    );
                                                }
                                            })
                                            .await;
                                            error_items.push(format!("{label} [{err_status}]: {msg}"));
                                        }
                                    }
                                    if pl.prune_blocked_subscribers {
                                        let st_pr = Arc::clone(&st_bg);
                                        let bid_pr = bot.id.clone();
                                        if let Ok(Ok((pruned, _))) = tokio::task::spawn_blocking(
                                            move || st_pr.prune_blocked_bot_subscribers(&bid_pr, "all"),
                                        )
                                        .await
                                        {
                                            total_pruned += pruned;
                                        }
                                    }
                                }

                                let prune_note = if pl.prune_blocked_subscribers {
                                    format!(" · 清理失效订阅者 {total_pruned}")
                                } else {
                                    String::new()
                                };
                                let final_summary = format!(
                                    "巡检 {bot_cnt} 个 Bot · 在线 {ok_count} / 异常 {} / Webhook预警 {}{prune_note}",
                                    error_items.len(),
                                    warn_items.len(),
                                );
                                tasks_bg.append_log(
                                    "-",
                                    "定时 Bot 矩阵巡检",
                                    if error_items.is_empty() && !interrupted_by_shutdown {
                                        "成功"
                                    } else {
                                        "失败"
                                    },
                                    &format!("「{job_name}」· {final_summary}"),
                                );
                                let _ = persist_rx.await;
                                let st_fin = Arc::clone(&st_bg);
                                let tasks_fin = Arc::clone(&tasks_bg);
                                let job_name_fin = job_name.clone();
                                let finished_at = now_str();
                                let run_failed = ok_count == 0 && !error_items.is_empty();
                                let status_text = if interrupted_by_shutdown {
                                    format!("服务停止中断 ({finished_at}): {final_summary}")
                                } else if is_manual_run {
                                    format!("手动试跑完成 ({finished_at}): {final_summary}")
                                } else {
                                    format!("完成：{final_summary}")
                                };
                                let _ = tokio::task::spawn_blocking(move || {
                                    let _ = settle_async_scheduled_job_outcome(
                                        &st_fin,
                                        &tasks_fin,
                                        &job_id_bg,
                                        &job_name_fin,
                                        "bot_sync",
                                        &job_sched_kind,
                                        is_manual_run,
                                        interrupted_by_shutdown,
                                        run_failed,
                                        &status_text,
                                        &finished_at,
                                    );
                                })
                                .await;

                                if pl.alert_on_error
                                    && (!error_items.is_empty() || !warn_items.is_empty())
                                {
                                    let title = format!(
                                        "🤖 Bot 矩阵巡检异常告警（{} 异常 / {} Webhook预警）",
                                        error_items.len(),
                                        warn_items.len()
                                    );
                                    let mut lines = vec![format!(
                                        "计划「{job_name}」巡检 {bot_cnt} 个 Bot，在线 {ok_count}。"
                                    )];
                                    if !error_items.is_empty() {
                                        lines.push(format!(
                                            "Token 异常：\n- {}",
                                            error_items
                                                .iter()
                                                .take(10)
                                                .cloned()
                                                .collect::<Vec<_>>()
                                                .join("\n- ")
                                        ));
                                    }
                                    if !warn_items.is_empty() {
                                        lines.push(format!(
                                            "Webhook 预警：\n- {}",
                                            warn_items
                                                .iter()
                                                .take(10)
                                                .cloned()
                                                .collect::<Vec<_>>()
                                                .join("\n- ")
                                        ));
                                    }
                                    let body = lines.join("\n");
                                    crate::notify::emit_alert_async(
                                        Arc::clone(&st_bg),
                                        "account_error",
                                        title,
                                        body,
                                    );
                                    crate::notify::emit_business_event_async(
                                        Arc::clone(&st_bg),
                                        "bot_health_alert",
                                        serde_json::json!({
                                            "job_name": job_name,
                                            "checked": bot_cnt,
                                            "online": ok_count,
                                            "token_errors": error_items,
                                            "webhook_warnings": warn_items,
                                            "pruned_blocked_subscribers": total_pruned,
                                        }),
                                    );
                                }
                            });
                        }
                        Ok(format!("已启动定时 Bot 矩阵巡检（{bot_cnt} 个 Bot）"))
                    }
                }
                Err(e) => Err(crate::error::AppError::bad_request(format!(
                    "定时 Bot 巡检配置无效: {e}"
                ))),
            }
        }
        other => Err(crate::error::AppError::bad_request(format!(
            "不支持的定时任务类型: {other}"
        ))),
    };

    match res {
        Ok(msg) => {
            info!("scheduled job '{}' triggered: {}", job.name, msg);
            // 同步型计划立即清零连败计数；异步后台执行型（bot_broadcast / bot_sync）交由后台结束结算真实成败与熔断
            if initial_persist_tx.is_none() {
                clear_scheduled_job_fail_streak(storage, &job.id);
            }
            if manual {
                // 手动试跑仅定向写回 last_status，绝不触碰 last_run_at 或 enabled，防止覆盖并发自动触发记录导致重复执行
                let status_note = format!("手动试跑 ({now}): {msg}");
                let _ = storage.update_scheduled_job_last_status(&job.id, &status_note, &now);
            } else {
                let _ = storage.mark_scheduled_job_ran(&job.id, &now, &msg, disable_after);
            }
            if let Some(tx) = initial_persist_tx {
                let _ = tx.send(());
            }
            Ok(msg)
        }
        Err(e) => {
            if let Some(tx) = initial_persist_tx {
                let _ = tx.send(());
            }
            if !manual && tasks.is_shutting_down() {
                // 停机门闩导致的启动拒绝绝不标记 last_run_at 或禁用 once 计划，避免重启后永久丢失当日/单次任务
                return Err("服务正在关闭，定时任务已顺延至下次启动执行".to_string());
            }
            let err_msg = format!("触发失败: {e}");
            warn!("scheduled job '{}' failed: {}", job.name, err_msg);
            if manual {
                let status_note = format!("手动试跑 ({now}): {err_msg}");
                let _ = storage.update_scheduled_job_last_status(&job.id, &status_note, &now);
            } else {
                let streak = record_scheduled_job_fail_streak(storage, &job.id);
                let tripped = job.schedule_kind == "daily"
                    && streak >= SCHEDULED_JOB_AUTO_PAUSE_THRESHOLD;
                let final_status = if tripped {
                    format!("连续失败 {streak} 次已自动熔断暂停：{err_msg}")
                } else {
                    err_msg.clone()
                };
                let _ = storage.mark_scheduled_job_ran(
                    &job.id,
                    &now,
                    &final_status,
                    disable_after || tripped,
                );
                if tripped {
                    tasks.append_audit_log(
                        "-",
                        "定时计划连续失败自动熔断",
                        "失败",
                        &format!("计划「{}」({}) {final_status}", job.name, job.job_type),
                        "scheduler",
                    );
                    crate::notify::emit_business_event_async(
                        Arc::clone(storage),
                        "scheduled_job_circuit_breaker",
                        serde_json::json!({
                            "job_id": job.id,
                            "job_name": job.name,
                            "job_type": job.job_type,
                            "consecutive_failures": streak,
                            "reason": err_msg,
                        }),
                    );
                }
            }
            Err(err_msg)
        }
    }
}

pub const SCHEDULED_JOB_FAIL_STREAKS_META_KEY: &str = "scheduled_job_fail_streaks_json";
pub const SCHEDULED_JOB_AUTO_PAUSE_THRESHOLD: u32 = 3;

/// 异步后台执行型定时计划（`bot_broadcast` / `bot_sync`）结束时的状态与连败熔断统一结算器：
/// - 服务停机中断不计入连败；
/// - 正常完成清零连败计数；
/// - 非手动试跑且本轮全员失败时累加连败计数，每日计划达到熔断阈值后自动暂停并记录审计与 Webhook 告警。
#[allow(clippy::too_many_arguments)]
pub(crate) fn settle_async_scheduled_job_outcome(
    storage: &Arc<Storage>,
    tasks: &Arc<TaskManager>,
    job_id: &str,
    job_name: &str,
    job_type: &str,
    schedule_kind: &str,
    is_manual_run: bool,
    interrupted_by_shutdown: bool,
    run_failed: bool,
    base_status_text: &str,
    finished_at: &str,
) -> (u32, bool) {
    if interrupted_by_shutdown {
        let _ = storage.update_scheduled_job_last_status(job_id, base_status_text, finished_at);
        return (0, false);
    }
    if !run_failed {
        clear_scheduled_job_fail_streak(storage, job_id);
        let _ = storage.update_scheduled_job_last_status(job_id, base_status_text, finished_at);
        return (0, false);
    }
    if is_manual_run {
        let _ = storage.update_scheduled_job_last_status(job_id, base_status_text, finished_at);
        return (0, false);
    }
    let streak = record_scheduled_job_fail_streak(storage, job_id);
    let tripped = schedule_kind == "daily" && streak >= SCHEDULED_JOB_AUTO_PAUSE_THRESHOLD;
    if tripped {
        let final_status = format!("连续失败 {streak} 次已自动熔断暂停：{base_status_text}");
        let _ = storage.mark_scheduled_job_ran(job_id, finished_at, &final_status, true);
        tasks.append_audit_log(
            "-",
            "定时计划连续失败自动熔断",
            "失败",
            &format!("计划「{job_name}」({job_type}) {final_status}"),
            "scheduler",
        );
        crate::notify::emit_business_event_async(
            Arc::clone(storage),
            "scheduled_job_circuit_breaker",
            serde_json::json!({
                "job_id": job_id,
                "job_name": job_name,
                "job_type": job_type,
                "consecutive_failures": streak,
                "reason": base_status_text,
            }),
        );
    } else {
        let _ = storage.update_scheduled_job_last_status(job_id, base_status_text, finished_at);
    }
    (streak, tripped)
}

static SCHEDULED_JOB_STREAK_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
    std::sync::OnceLock::new();

fn scheduled_job_streak_lock() -> &'static std::sync::Mutex<()> {
    SCHEDULED_JOB_STREAK_LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// 读取各定时计划的连续自动触发失败计数映射（`job_id -> consecutive_failures`）。
pub(crate) fn load_scheduled_job_fail_streaks(storage: &Storage) -> HashMap<String, u32> {
    storage
        .get_meta_value(SCHEDULED_JOB_FAIL_STREAKS_META_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<HashMap<String, u32>>(&raw).ok())
        .unwrap_or_default()
}

/// 原子累加指定定时计划的连续自动失败次数，返回最新连败次数。
pub(crate) fn record_scheduled_job_fail_streak(storage: &Storage, job_id: &str) -> u32 {
    let clean = job_id.trim();
    if clean.is_empty() {
        return 0;
    }
    let _guard = scheduled_job_streak_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut map = load_scheduled_job_fail_streaks(storage);
    let next = map.get(clean).copied().unwrap_or(0).saturating_add(1);
    map.insert(clean.to_string(), next);
    if let Ok(raw) = serde_json::to_string(&map) {
        let _ = storage.set_meta_value(SCHEDULED_JOB_FAIL_STREAKS_META_KEY, &raw);
    }
    next
}

/// 清除单个定时计划的连续失败计数（执行成功、编辑保存或重新启用后调用）。
pub(crate) fn clear_scheduled_job_fail_streak(storage: &Storage, job_id: &str) {
    let clean = job_id.trim();
    if clean.is_empty() {
        return;
    }
    let _guard = scheduled_job_streak_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut map = load_scheduled_job_fail_streaks(storage);
    if map.remove(clean).is_some() {
        if let Ok(raw) = serde_json::to_string(&map) {
            let _ = storage.set_meta_value(SCHEDULED_JOB_FAIL_STREAKS_META_KEY, &raw);
        }
    }
}

/// 批量清理已删除定时计划的孤儿失败计数。
pub(crate) fn prune_scheduled_job_fail_streaks(storage: &Storage, remove_ids: &[String]) {
    if remove_ids.is_empty() {
        return;
    }
    let _guard = scheduled_job_streak_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut map = load_scheduled_job_fail_streaks(storage);
    let mut changed = false;
    for id in remove_ids {
        if map.remove(id.trim()).is_some() {
            changed = true;
        }
    }
    if changed {
        if let Ok(raw) = serde_json::to_string(&map) {
            let _ = storage.set_meta_value(SCHEDULED_JOB_FAIL_STREAKS_META_KEY, &raw);
        }
    }
}
