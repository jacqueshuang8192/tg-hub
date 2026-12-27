//! 私聊关键词自动回复后台常驻任务执行器。
//!
//! 特性：
//! - 启动时自动为每个私聊对话记录高水位 `last_seen_msg_id`，绝不误回复启动前的历史消息；
//! - 每次轮询动态读取数据库启用的 [`AutoReplyRule`]（支持在线增删改规则即时生效，无需重启任务）；
//! - 按优先级依次匹配规则（支持 `contains` / `regex` / `any` 兜底欢迎语及负面排除词）；
//! - 内置 `(account_id, dialog_id)` 冷却窗口防刷屏死循环，支持 Spintax、可选配图 `copy_media` 复用与高意向告警。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Local, Utc};
use grammers_client::media::Media;
use grammers_client::peer::Peer;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{extract_wait_error, safe_invocation_error};
use crate::models::{AutoReplyRule, BroadcastTarget, DialogNoteRecord, LeadPoolEntry, TaskRecord};
use crate::notify::{
    emit_alert_async, emit_business_event_async, format_kb_context, generate_ai_auto_reply,
    select_relevant_kb_entries_for_categories,
};
use crate::scheduler::is_within_active_window;
use crate::storage::{Storage, now_str};
use crate::tasks::TaskManager;
use crate::telegram::broadcast_ops::{
    apply_message_options, broadcast_slowmode_target_key, build_formatted_message,
    send_document_with_cache, send_photo_with_cache,
};
use crate::telegram::direct_ops::match_auto_reply_rule_with_keyword;
use crate::telegram::group_ops::peer_ref_from_parts;
use crate::telegram::history_ops::{AccountSessionLease, mark_dialog_read_with_max_id};
use crate::telegram::limiter::{
    PolicyWaitOutcome, pick_interval, request_with_wait_policy, sleep_with_countdown,
};
use crate::telegram::parser::{
    TemplateContext, render_message_template, render_message_template_for_mode,
};

use super::relay_tasks::fit_relay_text_to_telegram_limit;

/// 单条自动回复允许原地等待 `FloodWait` / `SlowModeWait` 的最大秒数；
/// 超过此阈值立即记录限流冷却并切出当前账号/群聊，避免多号常驻任务因单号或单群长时限流卡死其余健康号。
pub(crate) const AUTO_REPLY_MAX_INLINE_WAIT_SECS: u64 = 15;

/// 按规则 `parse_mode` 渲染自动回复静态模板（HTML/Markdown 模式下自动转义来自对端的昵称、群名与命中关键词，防止排版破坏或注入）。
pub(crate) fn render_auto_reply_static_text(
    template: &str,
    ctx: &TemplateContext<'_>,
    parse_mode: &str,
) -> String {
    render_message_template_for_mode(template, ctx, parse_mode)
}

enum AutoReplySendOutcome {
    Ok,
    Stopped,
    FloodDeferred(u64),
    SlowModeDeferred(u64),
    Err(String),
}

/// 单账号 `last_seen` 缓存上限，避免 7×24 长期挂机导致内存缓增。
const MAX_LAST_SEEN_USERS: usize = 20_000;

/// 判断某私聊消息是否为会话建立前的历史消息：
/// 当某对话在启动水位扫描中未被覆盖（`prev_seen_id == 0`，例如超过前 150 个会话或启动扫描中途超时）
/// 且消息发送时间早于本监听会话启动时间（留 60 秒时钟宽限）时，仅记录高水位而不误回复历史旧消息。
pub(crate) fn is_pre_startup_dm_message(
    prev_seen_id: i32,
    msg_ts: i64,
    session_started_at: i64,
) -> bool {
    prev_seen_id == 0 && msg_ts < session_started_at.saturating_sub(60)
}

/// 判断私聊回溯扫描是否应当停止：
/// - 只要遇到我方发出的消息（包括人工客服在手机/桌面端主动回复），立即截断，绝不跨过人工回复再去重复自动回复更早的客户消息；
/// - 若存在已读水位 `prev > 0`，遇到 `msg_id <= prev` 立即停止；
/// - 否则（首次会话 `prev == 0`），早于 `recent_cutoff` 的旧消息立即停止。
pub(crate) fn should_stop_dm_backfill(
    msg_id: i32,
    prev: i32,
    outgoing: bool,
    msg_ts: i64,
    recent_cutoff: i64,
) -> bool {
    if outgoing {
        return true;
    }
    if prev > 0 {
        msg_id <= prev
    } else {
        msg_ts < recent_cutoff
    }
}

/// 判断是否应跳过该发送者的自动回复触发（始终保护 Telegram 官方通知 777000、官方支持 42777 与 @SpamBot，按配置跳过机器人）。
pub(crate) fn should_skip_auto_reply_user(
    uid: i64,
    username: Option<&str>,
    is_bot: bool,
    skip_bots: bool,
) -> bool {
    if matches!(uid, 777_000 | 42_777) {
        return true;
    }
    if username.is_some_and(|n| n.trim().trim_start_matches('@').eq_ignore_ascii_case("spambot")) {
        return true;
    }
    skip_bots && is_bot
}

/// 若 `last_seen` 超过上限，仅保留最新活跃的一半记录（按消息 ID 降序裁剪）。
fn prune_last_seen_if_needed(map: &mut HashMap<i64, i32>) {
    if map.len() <= MAX_LAST_SEEN_USERS {
        return;
    }
    let mut pairs: Vec<(i64, i32)> = map.drain().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1));
    pairs.truncate(MAX_LAST_SEEN_USERS / 2);
    for (uid, mid) in pairs {
        map.insert(uid, mid);
    }
}

/// 判断子账号坐席是否启用且有权查看指定 Telegram 账号（防止标签隔离多租户模式下跨组派单导致客服看不到客户）。
/// 当账号记录缺失（`account == None`）时，仅管理员或无标签隔离限制的坐席放行，带标签隔离的子账号默认 fail-closed 拒绝。
fn panel_user_can_access_account(
    user: &crate::models::PanelUser,
    account: Option<&crate::models::AccountRecord>,
) -> bool {
    if !user.enabled {
        return false;
    }
    if user.role == "admin" || user.allowed_tags.is_empty() {
        return true;
    }
    let Some(acc) = account else {
        return false;
    };
    acc.tags.iter().any(|acc_tag| {
        let norm_acc = acc_tag.trim().trim_start_matches('#').trim();
        !norm_acc.is_empty()
            && user.allowed_tags.iter().any(|allowed| {
                let norm_allow = allowed.trim().trim_start_matches('#').trim();
                !norm_allow.is_empty() && norm_allow.eq_ignore_ascii_case(norm_acc)
            })
    })
}

/// 判断子账号角色是否具备受理与回复客服会话的权限（排除只读审计角色 `viewer`）。
fn panel_user_can_handle_tickets(user: &crate::models::PanelUser) -> bool {
    matches!(user.role.as_str(), "admin" | "operator" | "support")
}

/// 解析自动回复规则触发后的合法目标坐席（支持显式传入主管理员用户名）：
/// - `__round_robin__`：仅在启用、具备受理权限（排除只读 `viewer`）且有权访问 `account_id` 所属标签组的坐席间按最轻负载均衡轮询（优先 `support`/`operator`，无则回退 `admin`）；
/// - 主管理员用户名（默认 `"admin"`，支持自定义 `ADMIN_USERNAME`）：始终合法保留；
/// - 显式指定子账号坐席：必须存在于 `panel_users`、处于启用状态、具备受理权限（非 `viewer`）且对该账号拥有标签访问权限，否则自动降级到本租户内最轻负载健康坐席；
/// - 已删除/不存在的幽灵坐席名（例如跨环境恢复的旧备份规则）：严禁盲目派单给幽灵用户名，统一降级到本租户内健康坐席轮询（无可用坐席则返回 `None`）。
pub(crate) fn resolve_auto_reply_assignee_with_admin(
    storage: &Storage,
    account_id: &str,
    rule_assign: &str,
    admin_username: Option<&str>,
) -> Option<String> {
    let assign_clean = rule_assign.trim().trim_start_matches('@').trim();
    if assign_clean.is_empty() {
        return None;
    }
    let account = storage.get_account(account_id).ok().flatten();
    let users = storage.list_panel_users().unwrap_or_default();

    let pick_scoped_round_robin = || -> Option<String> {
        let mut eligible: Vec<String> = users
            .iter()
            .filter(|u| {
                matches!(u.role.as_str(), "support" | "operator")
                    && panel_user_can_access_account(u, account.as_ref())
            })
            .map(|u| u.username.clone())
            .collect();
        if eligible.is_empty() {
            eligible = users
                .iter()
                .filter(|u| {
                    panel_user_can_handle_tickets(u)
                        && panel_user_can_access_account(u, account.as_ref())
                })
                .map(|u| u.username.clone())
                .collect();
        }
        if eligible.is_empty() {
            return None;
        }
        storage.pick_least_loaded_agent(Some(&eligible), None)
    };

    if assign_clean == "__round_robin__" {
        return pick_scoped_round_robin();
    }
    let effective_admin = admin_username
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("admin");
    if assign_clean.eq_ignore_ascii_case(effective_admin) {
        return Some(effective_admin.to_string());
    }
    if let Some(found) = users
        .iter()
        .find(|u| u.username.trim().eq_ignore_ascii_case(assign_clean))
    {
        if panel_user_can_handle_tickets(found)
            && panel_user_can_access_account(found, account.as_ref())
        {
            return Some(found.username.clone());
        }
        return pick_scoped_round_robin();
    }
    // 既非主管理员也不存在于当前 panel_users 的幽灵/已删除坐席，绝不悬空派单
    pick_scoped_round_robin()
}

/// 兼容默认主管理员 `"admin"` 的坐席解析包装入口。
#[allow(dead_code)]
pub(crate) fn resolve_auto_reply_assignee(
    storage: &Storage,
    account_id: &str,
    rule_assign: &str,
) -> Option<String> {
    resolve_auto_reply_assignee_with_admin(storage, account_id, rule_assign, None)
}

/// 规则命中并成功回复后，执行该规则绑定的 CRM 自动打标、漏斗推进与坐席自动指派动作（显式指定主管理员用户名）。
///
/// 返回用于日志和任务明细的可读动作摘要（空串表示未配置联动）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_rule_crm_and_assign_actions_with_admin(
    storage: &Storage,
    account_id: &str,
    account_label: &str,
    uid: i64,
    sender_uname: &str,
    sender_name: &str,
    rule: &AutoReplyRule,
    admin_username: Option<&str>,
) -> String {
    let mut actions: Vec<String> = Vec::new();
    let rule_tag: String = rule
        .auto_lead_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .take(40)
        .collect();
    let rule_status = rule.auto_lead_status.trim();
    let rule_assign = rule.auto_assign_to.trim();

    if !rule_tag.is_empty() || !rule_status.is_empty() {
        let existing_lead = storage.get_lead_by_user_id(uid).ok().flatten();
        if existing_lead.is_none() {
            let now_s = now_str();
            let _ = storage.upsert_leads(&[LeadPoolEntry {
                user_id: uid,
                username: sender_uname.to_string(),
                name: sender_name.to_string(),
                phone: String::new(),
                source_group: account_label.to_string(),
                source: "inbound_dm".into(),
                last_seen_label: "在线".into(),
                is_premium: false,
                tag: rule_tag.clone(),
                status: "new".into(),
                note: String::new(),
                follow_up_count: 0,
                last_contacted_at: String::new(),
                last_variant: String::new(),
                created_at: now_s.clone(),
                updated_at: now_s,
            }]);
        }
        let existing_status = existing_lead.map(|e| e.status).unwrap_or_default();
        // 永不降级已成交（converted）客户；仅按漏斗正向推进
        let next_status: Option<&str> = match rule_status {
            "converted" => Some("converted"),
            "replied" if existing_status != "converted" => Some("replied"),
            "contacted" if !matches!(existing_status.as_str(), "replied" | "converted") => {
                Some("contacted")
            }
            _ => None,
        };
        let next_tag: Option<&str> = if rule_tag.is_empty() {
            None
        } else {
            Some(rule_tag.as_str())
        };
        if next_tag.is_some() || next_status.is_some() {
            let _ = storage.update_lead_crm(uid, next_status, next_tag, None);
        }
        let _ = storage.append_lead_timeline_event(
            uid,
            "auto_reply",
            &format!("命中自动回复规则「{}」", rule.name),
            &format!("标签={} · 阶段={}", rule_tag, next_status.unwrap_or("不变")),
            account_label,
        );
        if !rule_tag.is_empty() {
            actions.push(format!("CRM打标「{rule_tag}」"));
        }
        if let Some(st) = next_status {
            let st_label = match st {
                "converted" => "已成交",
                "replied" => "已回复",
                "contacted" => "已触达",
                other => other,
            };
            actions.push(format!("阶段→{st_label}"));
        }
    }

    if !rule_assign.is_empty() {
        let resolved_agent =
            resolve_auto_reply_assignee_with_admin(storage, account_id, rule_assign, admin_username);
        if let Some(assignee) = resolved_agent {
            let existing = storage.get_dialog_note(account_id, uid).ok().flatten();
            // 轮询模式不抢占已被跟进中的活跃对话；显式指定专属坐席可实现高意向升级转派并保留历史备注
            let should_assign = match &existing {
                None => true,
                Some(rec) => {
                    rec.assignee.trim().is_empty()
                        || rec.status == "resolved"
                        || (rule_assign != "__round_robin__" && rec.assignee.trim() != assignee)
                }
            };
            if should_assign {
                let rec = DialogNoteRecord {
                    account_id: account_id.to_string(),
                    dialog_id: uid,
                    assignee: assignee.clone(),
                    note: existing
                        .as_ref()
                        .map(|r| r.note.clone())
                        .unwrap_or_default(),
                    status: "following".to_string(),
                    follow_up_at: existing
                        .as_ref()
                        .map(|r| r.follow_up_at.clone())
                        .unwrap_or_default(),
                    updated_at: now_str(),
                };
                if storage.upsert_dialog_note(&rec).is_ok() {
                    actions.push(format!("自动派单→@{assignee}"));
                }
            }
        }
    }

    actions.join(" / ")
}

/// 兼容默认主管理员 `"admin"` 的规则 CRM 与派单联动入口。
#[cfg(test)]
pub(crate) fn apply_rule_crm_and_assign_actions(
    storage: &Storage,
    account_id: &str,
    account_label: &str,
    uid: i64,
    sender_uname: &str,
    sender_name: &str,
    rule: &AutoReplyRule,
) -> String {
    apply_rule_crm_and_assign_actions_with_admin(
        storage,
        account_id,
        account_label,
        uid,
        sender_uname,
        sender_name,
        rule,
        None,
    )
}

/// 计算自动回复轮询触发 `FloodWait` / `SlowModeWait` 时的单号退避秒数（下限 5s、上限 600s），
/// 避免短间隔轮询在限流窗口内反复触发报错并误将健康监听号标记为连续 8 次断线隔离。
pub(crate) fn compute_poll_flood_backoff_secs(wait: crate::error::WaitKind) -> u64 {
    let secs = match wait {
        crate::error::WaitKind::FloodWait(s) | crate::error::WaitKind::SlowModeWait(s) => s,
    };
    secs.clamp(5, 600)
}

/// 判断 Telegram 错误是否属于致命账号受限/掉线，需要立刻隔离当前监听账号（统一复用错误分类器，涵盖冻结、会话过期与 PEER_FLOOD）。
pub(crate) fn is_fatal_auto_reply_error(err: &grammers_mtsender::InvocationError) -> bool {
    crate::error::is_auth_invalid_error(err)
        || crate::error::is_account_frozen_error(err)
        || crate::error::is_peer_flood_error(err)
}

/// 判断群聊错误是否表示账号已被移出/封禁/禁言，需自动移出该群监听列表避免无效轮询刷错。
/// 同步覆盖原始英文 RPC 码与 `safe_rpc_error` 翻译后的中文错误摘要。
pub(crate) fn is_permanent_group_loss_note(note: &str) -> bool {
    let up = note.to_ascii_uppercase();
    up.contains("CHANNEL_PRIVATE")
        || up.contains("CHANNEL_INVALID")
        || up.contains("CHANNEL_BANNED")
        || up.contains("CHAT_INVALID")
        || up.contains("CHAT_ID_INVALID")
        || up.contains("USER_BANNED_IN_CHANNEL")
        || up.contains("CHAT_FORBIDDEN")
        || up.contains("CHAT_WRITE_FORBIDDEN")
        || up.contains("CHAT_RESTRICTED")
        || up.contains("USER_NOT_PARTICIPANT")
        || up.contains("CHAT_SEND_PLAIN_FORBIDDEN")
        || up.contains("CHAT_SEND_MEDIA_FORBIDDEN")
        || up.contains("CHAT_GUEST_SEND_FORBIDDEN")
        || up.contains("BROADCAST_FORBIDDEN")
        || up.contains("TOPIC_CLOSED")
        || up.contains("TOPIC_DELETED")
        || note.contains("已失去访问权限")
        || note.contains("目标不可访问")
        || note.contains("无效或已解散")
        || note.contains("被该群组或频道限制")
        || note.contains("不允许当前账号发送消息")
        || note.contains("限制当前账号发言")
        || note.contains("禁止发送纯文字")
        || note.contains("禁止发送媒体")
        || note.contains("需先加入该群组才能发言")
        || note.contains("禁止普通成员发帖")
        || note.contains("论坛话题已关闭")
        || note.contains("论坛话题已被删除")
}

/// 带体积上限与取消感知的安全读取自动回复配图/附件，防止磁盘异常大文件撑爆常驻监听内存。
pub(crate) async fn read_auto_reply_media_limited(
    path: &std::path::Path,
    max_bytes: u64,
    label: &str,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, String> {
    if cancel.is_cancelled() {
        return Err("任务已停止".to_string());
    }
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| format!("读取规则{label}信息失败: {e}"))?;
    if meta.len() == 0 {
        return Err(format!("规则{label}文件为空"));
    }
    if meta.len() > max_bytes {
        let mb = (max_bytes / (1024 * 1024)).max(1);
        return Err(format!("规则{label}文件超过 {mb} MB 安全上限，已跳过发送"));
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("任务已停止".to_string()),
        r = tokio::fs::read(path) => r.map_err(|e| format!("读取规则{label}失败: {e}")),
    }
}

/// 判定本轮群聊自动答疑拉取的新消息批次是否完整可推进高水位：
/// 由于 `iter_messages` 从新到旧拉取，中途超时或报错中断时推进 `last_seen_groups` 会永久跳过中间未读群消息。
pub(crate) fn should_commit_group_auto_reply_poll(poll_incomplete: bool) -> bool {
    !poll_incomplete
}

/// 原子提交本轮私聊轮询暂存的 `last_seen` 水位：
/// 仅当 `iter_dialogs` 完整结束且未命中 `FloodWait` / 致命错 / 临时超时中断时才提交，
/// 防止本轮前半段采集到的客户新私聊在后半段限流/超时 `continue` 跳过后被永久吞掉。
pub(crate) fn commit_dm_poll_watermarks(
    last_seen: &mut HashMap<i64, i32>,
    staged: &[(i64, i32)],
    poll_clean: bool,
) -> bool {
    if !poll_clean {
        return false;
    }
    for &(uid, mid) in staged {
        advance_dm_watermark(last_seen, uid, mid);
    }
    true
}

/// 单调推进单个私聊用户的已处理高水位消息 ID（供逐条处理完成后渐进提交，避免单条限流/取消导致同批后续客户私信被静默吞掉）。
pub(crate) fn advance_dm_watermark(last_seen: &mut HashMap<i64, i32>, uid: i64, msg_id: i32) {
    let entry = last_seen.entry(uid).or_insert(0);
    if msg_id > *entry {
        *entry = msg_id;
    }
}

/// 计算自动回复成功后标记会话已读的 `max_id`：
/// 当客户连发文本（`reply_msg_id`）+ 末尾图片/贴纸（`raw_last_mid > reply_msg_id`）时，
/// 引用回复仍指向文本消息，但已读水位必须推进到 `raw_last_mid.max(reply_msg_id)`，防止末尾媒体永久残留未读角标。
pub(crate) fn effective_auto_reply_read_max_id(reply_msg_id: i32, raw_last_mid: i32) -> Option<i32> {
    let max_id = raw_last_mid.max(reply_msg_id);
    if max_id > 0 { Some(max_id) } else { None }
}

/// 构造群聊自动答疑的冷却规则键：
/// - 未绑定子话题时沿用纯 `rule_id`（与既有冷却台账 100% 兼容）；
/// - 绑定论坛子话题时编码为 `"{rule_id}#t{topic_id}"`，防止同超级群内不同子话题互相触发冷却误杀。
pub(crate) fn group_auto_reply_cooldown_rule_key(rule_id: &str, topic_id: Option<i32>) -> String {
    match topic_id {
        Some(tid) if tid > 0 => format!("{rule_id}#t{tid}"),
        _ => rule_id.to_string(),
    }
}

/// 判断群聊原始 TL 消息是否属于目标监听的论坛子话题 `expected_topic_id`：
/// - `expected_topic_id` 为 `None` 或 `<= 0` 时监听整群；
/// - 非 General 子话题消息在 `reply_to` 中携带 `forum_topic == true`，其话题 ID 为 `reply_to_top_id.or(reply_to_msg_id)`；
/// - 未带 `forum_topic` 标志的消息归属 General 话题（ID = 1）。
pub(crate) fn message_matches_forum_topic(
    raw: &tl::enums::Message,
    expected_topic_id: Option<i32>,
) -> bool {
    let Some(tid) = expected_topic_id.filter(|&v| v > 0) else {
        return true;
    };
    let tl::enums::Message::Message(m) = raw else {
        return false;
    };
    let msg_topic = match &m.reply_to {
        Some(tl::enums::MessageReplyHeader::Header(h)) if h.forum_topic => {
            h.reply_to_top_id.or(h.reply_to_msg_id).unwrap_or(1)
        }
        _ => 1,
    };
    msg_topic == tid
}

/// 判断错误是否仅针对单个论坛子话题（关闭/删除），以便仅移除该话题监听而保留同群其他子话题。
pub(crate) fn is_topic_only_loss_note(note: &str) -> bool {
    let up = note.to_ascii_uppercase();
    up.contains("TOPIC_CLOSED")
        || up.contains("TOPIC_DELETED")
        || note.contains("论坛话题已关闭")
        || note.contains("论坛话题已被删除")
}

/// 群聊自动答疑安全匹配器：为防群内刷屏骚扰，群聊场景下自动跳过 `match_mode == "any"`（兜底欢迎语）规则，
/// 仅允许明确配置了关键词（`contains`）或正则（`regex`）且未命中排除词的规则触发。
pub fn match_group_auto_reply_rule(rule: &AutoReplyRule, text: &str) -> Option<String> {
    if rule.match_mode.trim().eq_ignore_ascii_case("any") {
        return None;
    }
    match_auto_reply_rule_with_keyword(rule, text)
}

/// 私聊自动回复后台任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoReplyTaskConfig {
    pub account_ids: Vec<String>,
    /// 指定生效规则 ID（留空表示使用全部已启用规则）
    #[serde(default)]
    pub rule_ids: Vec<String>,
    /// 轮询新私聊消息间隔秒数（默认 10 秒，最低 5 秒）
    #[serde(default = "default_poll_10")]
    pub poll_interval_secs: u64,
    /// 命中后模拟真人延迟回复最小秒数（默认 2 秒）
    #[serde(default = "default_delay_2")]
    pub reply_delay_secs: u64,
    /// 模拟真人延迟回复最大秒数（可选）
    #[serde(default)]
    pub reply_delay_max: Option<u64>,
    /// 跳过机器人账号（默认 true）
    #[serde(default = "default_true_ar")]
    pub skip_bots: bool,
    /// 收到陌生客户主动私聊时自动录入本地线索池（并推进为 replied，不降级已转化客户）
    #[serde(default)]
    pub auto_save_lead: bool,
    /// 自动录入线索池时附带的标签（默认「主动咨询」）
    #[serde(default)]
    pub lead_tag: String,
    /// 可选值守生效时段开始时间（本地 `HH:MM`，例如夜间值守 `"22:00"`；留空表示 7×24 全天）
    #[serde(default)]
    pub active_start: Option<String>,
    /// 可选值守生效时段结束时间（本地 `HH:MM`，例如 `"08:30"`）
    #[serde(default)]
    pub active_end: Option<String>,
    /// 回复前发送「正在输入」状态提升拟真度（默认 true）
    #[serde(default = "default_true_ar")]
    pub simulate_typing: bool,
    /// 可选 7×24 热备替补标签池：当监听号发生掉线/封号/PEER_FLOOD 隔离时，自动从该标签拉起新健康号无缝接管
    #[serde(default)]
    pub standby_tag: String,
    /// 可选群聊关键词 / AI 知识库自动答疑监听群列表（留空表示仅监听私聊；群聊自动跳过 `any` 兜底欢迎语防刷屏）
    #[serde(default)]
    pub group_targets: Vec<BroadcastTarget>,
    /// 超出 `active_start`–`active_end` 值守时段时发送给主动私聊客户的离岗回复（支持 Spintax 与 `{{name}}` / `{{username}}`，留空静默）
    #[serde(default)]
    pub off_hours_reply_text: String,
    /// 非值守时段离岗回复的持久化单用户冷却分钟数（默认 60 分钟，上限 1440 分钟防重复打扰）
    #[serde(default = "default_off_hours_cooldown")]
    pub off_hours_cooldown_mins: u64,
}

fn default_off_hours_cooldown() -> u64 {
    60
}

/// 判断协议号自动回复当前是否应当触发非值守时段离岗回复。
pub(crate) fn should_send_ar_off_hours_reply(in_duty_window: bool, off_hours_text: &str) -> bool {
    !in_duty_window && !off_hours_text.trim().is_empty()
}

pub use crate::models::AutoReplyRuleHitStats;

/// 读取全部自动回复规则的持久化命中统计台账（存放在 `app_meta` 中，自动随双引擎备份与迁移保留）。
pub fn load_auto_reply_rule_stats(
    storage: &crate::storage::Storage,
) -> HashMap<String, AutoReplyRuleHitStats> {
    storage
        .get_meta_value("auto_reply_rule_stats_json")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// 原子累加某条自动回复规则的命中次数（含 AI 路径与群聊答疑子计数）并更新最近触发时间。
pub fn record_auto_reply_rule_hit(
    storage: &crate::storage::Storage,
    rule_id: &str,
    used_ai: bool,
    is_group: bool,
) {
    let rid = rule_id.trim();
    if rid.is_empty() {
        return;
    }
    let _guard = crate::storage::Storage::auto_reply_rule_stats_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(raw_opt) = storage.get_meta_value("auto_reply_rule_stats_json") else {
        return;
    };
    let mut map: HashMap<String, AutoReplyRuleHitStats> = raw_opt
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let entry = map.entry(rid.to_string()).or_default();
    entry.hit_count = entry.hit_count.saturating_add(1);
    if used_ai {
        entry.ai_hit_count = entry.ai_hit_count.saturating_add(1);
    }
    if is_group {
        entry.group_hit_count = entry.group_hit_count.saturating_add(1);
    }
    entry.last_hit_at = crate::storage::now_str();
    if let Ok(raw) = serde_json::to_string(&map) {
        let _ = storage.set_meta_value("auto_reply_rule_stats_json", &raw);
    }
}

/// 清零单条或全部自动回复规则的命中统计台账（用于 A/B 话术周期重置），返回被重置的规则条目数。
pub fn reset_auto_reply_rule_stats(
    storage: &crate::storage::Storage,
    rule_id: Option<&str>,
) -> usize {
    let _guard = crate::storage::Storage::auto_reply_rule_stats_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(raw_opt) = storage.get_meta_value("auto_reply_rule_stats_json") else {
        return 0;
    };
    let mut map: HashMap<String, AutoReplyRuleHitStats> = raw_opt
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let cleared = match rule_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(rid) => usize::from(map.remove(rid).is_some()),
        None => {
            let n = map.len();
            map.clear();
            n
        }
    };
    if cleared > 0 {
        if let Ok(raw) = serde_json::to_string(&map) {
            let _ = storage.set_meta_value("auto_reply_rule_stats_json", &raw);
        }
    }
    cleared
}

fn default_poll_10() -> u64 {
    10
}
fn default_delay_2() -> u64 {
    2
}
fn default_true_ar() -> bool {
    true
}

struct AutoReplySession {
    account_id: String,
    phone: String,
    label: String,
    /// 采用 `Option<AccountSessionLease>` 共享全局单号连接，在账号因连续异常或 PEER_FLOOD 被隔离时立刻置 `None` 释放租约
    lease: Option<AccountSessionLease>,
    last_seen: HashMap<i64, i32>,
    /// 本账号附加监听的群聊答疑目标及对应 PeerRef
    group_peers: Vec<(BroadcastTarget, PeerRef)>,
    /// 各监听群聊（含可选论坛子话题）的已读高水位消息 ID（防回放启动前的历史群消息）
    last_seen_groups: HashMap<(i64, Option<i32>), i32>,
    photo_cache: HashMap<String, Media>,
    /// 本监听会话启动的 UTC 时间戳（用于防止超过启动扫描上限或扫描超时后的历史会话被误当成新消息回复）
    started_at: i64,
    /// 单号轮询命中 `FloodWait` 时的局部退避截止时刻（不阻塞同任务其余账号，也不计入连续断线熔断）
    poll_backoff_until: Option<Instant>,
    consecutive_errors: u32,
    /// 若触发 PEER_FLOOD / 封号 / 掉线则记录熔断原因并自动隔离该号
    retired_reason: Option<String>,
}

/// 裁剪 7×24 自动回复内存冷却缓存：先清理超过 24 小时的过期项；若高流量下 24 小时内条目仍超上限，
/// 则按最老时间戳淘汰至 75% 容量（持久化表 `auto_reply_cooldowns` 仍保存全量权威冷却记录），避免每轮 O(N) 空转扫描。
pub(crate) fn prune_cooldown_cache(
    cooldowns: &mut HashMap<(String, i64, String), i64>,
    now_ts: i64,
    max_entries: usize,
) {
    let cutoff = now_ts - 24 * 3600;
    cooldowns.retain(|_, ts| *ts >= cutoff);
    if cooldowns.len() > max_entries {
        let target = (max_entries * 3 / 4).max(1);
        let mut entries: Vec<((String, i64, String), i64)> =
            cooldowns.iter().map(|(k, &v)| (k.clone(), v)).collect();
        entries.sort_by_key(|(_, ts)| *ts);
        let drop_n = entries.len().saturating_sub(target);
        for (k, _) in entries.into_iter().take(drop_n) {
            cooldowns.remove(&k);
        }
    }
}

/// 建立单个自动回复监听会话并初始化各私聊与附加答疑群的高水位消息 ID（避免误回复接入前的历史旧消息）。
async fn open_auto_reply_session(
    mgr: &TaskManager,
    acc: &crate::models::AccountRecord,
    settings: &crate::models::AppSettings,
    all_group_targets: &[BroadcastTarget],
    cancel: &CancellationToken,
) -> Result<AutoReplySession, String> {
    if cancel.is_cancelled() {
        return Err("任务已取消".into());
    }
    let lease = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("任务已取消".into()),
        res = mgr.acquire_account_session(acc, settings) => res.map_err(|e| e.to_string())?,
    };
    if cancel.is_cancelled() {
        return Err("任务已取消".into());
    }
    let mut last_seen = HashMap::new();
    let mut last_seen_groups: HashMap<(i64, Option<i32>), i32> = HashMap::new();
    let mut dialog_last_mid: HashMap<i64, i32> = HashMap::new();
    let mut dialog_peers: HashMap<i64, PeerRef> = HashMap::new();

    let wanted_groups: Vec<BroadcastTarget> = all_group_targets
        .iter()
        .filter(|g| g.account_id == acc.id)
        .cloned()
        .collect();
    let wanted_gids: HashSet<i64> = wanted_groups.iter().map(|g| g.group_id).collect();

    let started_at = Utc::now().timestamp();
    let mut iter = lease.client().iter_dialogs();
    let mut scanned = 0usize;
    let scan_limit = if wanted_gids.is_empty() { 150 } else { 300 };
    while scanned < scan_limit {
        if cancel.is_cancelled() {
            return Err("任务已取消".into());
        }
        let next_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("任务已取消".into()),
            res = tokio::time::timeout(Duration::from_secs(15), iter.next()) => res,
        };
        match next_res {
            Ok(Ok(Some(d))) => {
                scanned += 1;
                match d.peer() {
                    Peer::User(u) => {
                        if let Some(uid) = u.id().bare_id() {
                            if let Some(m) = d.last_message {
                                last_seen.insert(uid, m.id());
                            }
                        }
                    }
                    Peer::Group(_) | Peer::Channel(_) => {
                        let pref = d.peer_ref();
                        if let Some(gid) = pref.id.bot_api_dialog_id() {
                            if wanted_gids.contains(&gid) {
                                dialog_peers.insert(gid, pref);
                                if let Some(m) = d.last_message {
                                    dialog_last_mid.insert(gid, m.id());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                if is_fatal_auto_reply_error(&e) {
                    let note = safe_invocation_error(&e);
                    lease.invalidate().await;
                    return Err(note);
                }
                break;
            }
            Err(_) => break,
        }
    }

    let cached_acc_access_hashes: HashMap<i64, i64> = if wanted_groups.is_empty() {
        HashMap::new()
    } else {
        mgr.storage
            .get_joined_groups_cache(&acc.id)
            .ok()
            .flatten()
            .map(|(_, _, _, groups)| {
                groups
                    .into_iter()
                    .filter_map(|g| g.access_hash.map(|ah| (g.id, ah)))
                    .collect()
            })
            .unwrap_or_default()
    };

    let mut group_peers = Vec::new();
    for gt in wanted_groups {
        if cancel.is_cancelled() {
            return Err("任务已取消".into());
        }
        // 当账号对话数超过前 300 个（或热备接管清除了旧号 access_hash）时，安全回退到本账号自身已加群缓存中的 access_hash（绝不跨号借用）
        let own_cached_ah = gt
            .access_hash
            .or_else(|| cached_acc_access_hashes.get(&gt.group_id).copied());
        let resolved = dialog_peers
            .get(&gt.group_id)
            .copied()
            .or_else(|| peer_ref_from_parts(gt.group_id, own_cached_ah));
        let Some(pref) = resolved else {
            continue;
        };
        let gkey = (gt.group_id, gt.topic_id);
        if let Some(&top_mid) = dialog_last_mid.get(&gt.group_id) {
            last_seen_groups.insert(gkey, top_mid);
        } else if !last_seen_groups.contains_key(&gkey) {
            let mut m_iter = lease.client().iter_messages(pref).limit(1);
            let gm_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("任务已取消".into()),
                res = tokio::time::timeout(Duration::from_secs(10), m_iter.next()) => res,
            };
            match gm_res {
                Ok(Ok(Some(m))) => {
                    last_seen_groups.insert(gkey, m.id());
                }
                Ok(Ok(None)) => {
                    last_seen_groups.insert(gkey, 0);
                }
                Ok(Err(e)) => {
                    let note = safe_invocation_error(&e);
                    if is_fatal_auto_reply_error(&e) {
                        lease.invalidate().await;
                        return Err(note);
                    }
                    if is_permanent_group_loss_note(&note) {
                        continue;
                    }
                    // 临时网络/RPC 异常不写入 0 水位，留待轮询阶段惰性初始化，杜绝误回历史群消息
                }
                Err(_) => {
                    // 超时不写入 0 水位，留待下轮安全探测
                }
            }
        }
        group_peers.push((gt, pref));
    }

    Ok(AutoReplySession {
        account_id: acc.id.clone(),
        phone: acc.phone.clone(),
        label: acc.display_label(),
        lease: Some(lease),
        last_seen,
        group_peers,
        last_seen_groups,
        photo_cache: HashMap::new(),
        started_at,
        poll_backoff_until: None,
        consecutive_errors: 0,
        retired_reason: None,
    })
}

/// 运行多账号私聊关键词自动回复后台监听循环。
pub(crate) async fn run_auto_reply(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    cancel: &CancellationToken,
) {
    let cfg: AutoReplyTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("自动回复任务配置损坏: {e}"));
            return;
        }
    };
    if cfg.account_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "未选择要开启自动回复的监听账号");
        return;
    }

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let mut sessions: Vec<AutoReplySession> = Vec::new();
    let mut connect_errors: Vec<String> = Vec::new();
    let mut used_account_ids: HashSet<String> = cfg.account_ids.iter().cloned().collect();
    let mut startup_standby_needed: Vec<(String, Vec<BroadcastTarget>)> = Vec::new();

    let mut seen_startup_aids: HashSet<String> = HashSet::new();
    for raw_aid in &cfg.account_ids {
        if cancel.is_cancelled() {
            break;
        }
        let aid = raw_aid.trim();
        if aid.is_empty() || !seen_startup_aids.insert(aid.to_string()) {
            continue;
        }
        let Some(acc) = mgr.storage.get_account(aid).ok().flatten() else {
            continue;
        };
        match open_auto_reply_session(mgr, &acc, &settings, &cfg.group_targets, cancel).await {
            Ok(s) => sessions.push(s),
            Err(err_str) => {
                if !cancel.is_cancelled() {
                    mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                    connect_errors.push(format!("{}: 连接/鉴权失败 ({err_str})", acc.phone));
                    let acc_groups: Vec<BroadcastTarget> = cfg
                        .group_targets
                        .iter()
                        .filter(|g| g.account_id == acc.id)
                        .cloned()
                        .collect();
                    startup_standby_needed.push((acc.display_label(), acc_groups));
                }
            }
        }
    }

    // 启动/重启自动续跑阶段同样支持热备池接管：避免原主号在停机期间失效导致整套 7×24 自动回复无法拉起
    if !cancel.is_cancelled()
        && !startup_standby_needed.is_empty()
        && !cfg.standby_tag.trim().is_empty()
    {
        for (dead_label, dead_groups) in startup_standby_needed {
            if cancel.is_cancelled() {
                break;
            }
            while let Some(standby_acc) =
                super::pick_standby_account(&mgr.storage, &cfg.standby_tag, &used_account_ids)
            {
                if cancel.is_cancelled() {
                    break;
                }
                used_account_ids.insert(standby_acc.id.clone());
                let standby_label = standby_acc.display_label();
                let mut rebound_groups: Vec<BroadcastTarget> = dead_groups
                    .iter()
                    .cloned()
                    .map(|mut gt| {
                        gt.account_id = standby_acc.id.clone();
                        gt.account_label = standby_label.clone();
                        gt.access_hash = None;
                        gt
                    })
                    .collect();
                for gt in &cfg.group_targets {
                    if gt.account_id == standby_acc.id
                        && !rebound_groups
                            .iter()
                            .any(|x| x.group_id == gt.group_id && x.topic_id == gt.topic_id)
                    {
                        rebound_groups.push(gt.clone());
                    }
                }
                match open_auto_reply_session(
                    mgr,
                    &standby_acc,
                    &settings,
                    &rebound_groups,
                    cancel,
                )
                .await
                {
                    Ok(new_sess) => {
                        let new_label = new_sess.label.clone();
                        let new_phone = new_sess.phone.clone();
                        let inherited_groups = new_sess.group_peers.len();
                        sessions.push(new_sess);
                        let grp_suffix = if inherited_groups > 0 {
                            format!("（已同步接管 {inherited_groups} 个答疑群）")
                        } else {
                            String::new()
                        };
                        let note = format!(
                            "启动阶段原号 {dead_label} 连接异常，热备池「#{}」已自动拉起 {new_label} 顶替监听{grp_suffix}",
                            cfg.standby_tag.trim()
                        );
                        mgr.append_log(&new_phone, "自动回复热备切换", "成功", &note);
                        emit_alert_async(
                            Arc::clone(&mgr.storage),
                            "account_error",
                            format!("自动回复启动阶段热备接管 ({new_label})"),
                            note,
                        );
                        break;
                    }
                    Err(err_str) => {
                        if !cancel.is_cancelled() {
                            mgr.record_account_runtime_issue_from_note(&standby_acc.id, &err_str);
                            connect_errors
                                .push(format!("{}: 热备启动失败 ({err_str})", standby_acc.phone));
                        }
                    }
                }
            }
        }
    }

    if cancel.is_cancelled() {
        mgr.finish_worker(task, "已停止", "自动回复任务在启动初始化阶段被手动停止");
        return;
    }

    if sessions.is_empty() {
        let note = if connect_errors.is_empty() {
            "所选账号均不存在或不可用".to_string()
        } else {
            format!("所有监听账号均连接失败：{}", connect_errors.join("；"))
        };
        let stop_status = super::broadcast_tasks::classify_broadcast_stop_status(&note);
        mgr.finish_worker(task, stop_status, &note);
        return;
    }

    let poll_secs = cfg.poll_interval_secs.clamp(5, 300);
    let rule_filter: HashSet<String> = cfg.rule_ids.iter().cloned().collect();
    // 冷却缓存使用 UTC Unix 秒时间戳，与持久化表 auto_reply_cooldowns 对齐，重启不丢失
    let mut cooldowns: HashMap<(String, i64, String), i64> = HashMap::new();
    // 恢复任务时接续既有最大明细序号，保持明细严格按时间正序
    let mut item_seq: i64 = mgr
        .storage
        .list_task_items(&task.id)
        .ok()
        .and_then(|v| v.iter().map(|i| i.seq).max())
        .unwrap_or(0);

    let total_groups: usize = sessions.iter().map(|s| s.group_peers.len()).sum();
    task.summary = if total_groups > 0 {
        format!(
            "正在监听 {} 个账号私聊 + {} 个群聊答疑（每 {} 秒轮询）",
            sessions.len(),
            total_groups,
            poll_secs
        )
    } else {
        format!(
            "正在监听 {} 个账号的新私聊消息（每 {} 秒轮询）",
            sessions.len(),
            poll_secs
        )
    };
    mgr.save_task_snapshot(task);

    while !cancel.is_cancelled() {
        // 每次循环动态加载最新已启用规则，支持网页端热更新
        let rules: Vec<AutoReplyRule> = mgr
            .storage
            .list_auto_reply_rules()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                r.enabled && (rule_filter.is_empty() || rule_filter.contains(&r.id))
            })
            .collect();
        let live_account_tags: HashMap<String, Vec<String>> = mgr
            .storage
            .list_accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.id, a.tags))
            .collect();

        if cooldowns.len() > 20_000 {
            prune_cooldown_cache(&mut cooldowns, Utc::now().timestamp(), 20_000);
        }

        let mut active_sessions = 0usize;
        let mut standby_replacements_needed: Vec<(String, Vec<BroadcastTarget>)> = Vec::new();
        for sess in sessions.iter_mut() {
            if cancel.is_cancelled()
                || sess.consecutive_errors >= 8
                || sess.retired_reason.is_some()
            {
                continue;
            }
            let Some(lease) = sess.lease.as_ref() else {
                continue;
            };
            if let Some(until) = sess.poll_backoff_until {
                if Instant::now() < until {
                    active_sessions += 1;
                    continue;
                }
                sess.poll_backoff_until = None;
            }
            let sess_client = lease.client().clone();
            active_sessions += 1;
            prune_last_seen_if_needed(&mut sess.last_seen);

            let mut incoming: Vec<(i64, String, String, PeerRef, i32, i32, String)> = Vec::new();
            let mut staged_skipped_last_seen: Vec<(i64, i32)> = Vec::new();
            let mut iter = sess_client.iter_dialogs();
            let mut checked = 0usize;
            let mut poll_ok = true;
            let mut poll_fatal_err: Option<String> = None;
            let mut poll_flood_wait_secs: Option<u64> = None;

            while checked < 50 {
                if cancel.is_cancelled() {
                    break;
                }
                let next_d = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    res = tokio::time::timeout(Duration::from_secs(15), iter.next()) => res,
                };
                match next_d {
                    Ok(Ok(Some(dialog))) => {
                        checked += 1;
                        let Peer::User(u) = dialog.peer() else {
                            continue;
                        };
                        if u.is_self() || u.deleted() {
                            continue;
                        }
                        let Some(uid) = u.id().bare_id() else {
                            continue;
                        };
                        if should_skip_auto_reply_user(uid, u.username(), u.is_bot(), cfg.skip_bots)
                        {
                            continue;
                        }
                        let Some(msg) = dialog.last_message.as_ref() else {
                            continue;
                        };
                        let msg_id = msg.id();
                        let prev = sess.last_seen.get(&uid).copied().unwrap_or(0);
                        if msg_id <= prev {
                            continue;
                        }
                        if msg.outgoing()
                            || is_pre_startup_dm_message(
                                prev,
                                msg.date().as_second(),
                                sess.started_at,
                            )
                            || mgr.storage.dedup_is_blacklisted(uid).unwrap_or(false)
                        {
                            staged_skipped_last_seen.push((uid, msg_id));
                            continue;
                        }
                        let pref_res = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            res = tokio::time::timeout(Duration::from_secs(10), u.to_ref()) => res,
                        };
                        let Ok(Ok(Some(pref))) = pref_res else {
                            // 临时解析 PeerRef 超时/失败时不推进水位，留待下轮重试避免丢失客户私聊
                            continue;
                        };
                        let uname = u.username().unwrap_or_default().to_string();
                        let display = {
                            let f = u.full_name();
                            if f.trim().is_empty() {
                                format!("用户 {uid}")
                            } else {
                                f
                            }
                        };

                        // 修复「客户先发文字紧接着补发图片/表情导致漏回」：
                        // 1. 已有会话跨越了多条消息或最新一条为空文本媒体：补拉最近 6 条未处理来信拼接；
                        // 2. 全新客户首次私信先发文字紧接着补发图片/贴纸（prev == 0 且最新消息为无文本来信）：
                        //    仅回溯最近 5 分钟内连续来信，避免误回古代历史。
                        let direct_text = if !msg.outgoing() {
                            msg.text().trim().to_string()
                        } else {
                            String::new()
                        };
                        let need_backfill = (prev > 0
                            && (msg_id > prev + 1 || (!msg.outgoing() && direct_text.is_empty())))
                            || (prev == 0 && !msg.outgoing() && direct_text.is_empty());
                        let mut backfill_incomplete = false;
                        let (eff_msg_id, eff_text) = if need_backfill {
                            let recent_cutoff = sess
                                .started_at
                                .saturating_sub(60)
                                .max(Utc::now().timestamp() - 300);
                            let mut parts: Vec<(i32, String)> = Vec::new();
                            let mut miter = sess_client.iter_messages(pref).limit(6);
                            loop {
                                let m_next = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => break,
                                    res = tokio::time::timeout(Duration::from_secs(10), miter.next()) => res,
                                };
                                match m_next {
                                    Ok(Ok(Some(m))) => {
                                        if should_stop_dm_backfill(
                                            m.id(),
                                            prev,
                                            m.outgoing(),
                                            m.date().as_second(),
                                            recent_cutoff,
                                        ) {
                                            break;
                                        }
                                        let t = m.text().trim().to_string();
                                        if !t.is_empty() {
                                            parts.push((m.id(), t));
                                        }
                                    }
                                    Ok(Ok(None)) => break,
                                    Ok(Err(e)) => {
                                        backfill_incomplete = true;
                                        if let Some(wk) = extract_wait_error(&e) {
                                            mgr.limiter.defer(&sess.account_id, "auto_reply_poll", wk);
                                            poll_flood_wait_secs =
                                                Some(compute_poll_flood_backoff_secs(wk));
                                        } else if is_fatal_auto_reply_error(&e) {
                                            poll_fatal_err = Some(safe_invocation_error(&e));
                                            poll_ok = false;
                                        }
                                        break;
                                    }
                                    Err(_) => {
                                        backfill_incomplete = true;
                                        break;
                                    }
                                }
                            }
                            if cancel.is_cancelled()
                                || poll_flood_wait_secs.is_some()
                                || poll_fatal_err.is_some()
                            {
                                break;
                            }
                            if parts.is_empty() {
                                (msg_id, direct_text)
                            } else {
                                parts.sort_by_key(|(id, _)| *id);
                                let reply_mid = parts.last().map(|(id, _)| *id).unwrap_or(msg_id);
                                let combined = parts
                                    .into_iter()
                                    .map(|(_, t)| t)
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                (reply_mid, combined)
                            }
                        } else {
                            (msg_id, direct_text)
                        };

                        if eff_text.is_empty() {
                            // 若因临时超时/限流导致回溯未完成，严禁推进水位以免静默吞掉客户「先文字后补图」连发消息
                            if !backfill_incomplete {
                                staged_skipped_last_seen.push((uid, msg_id));
                            }
                            continue;
                        }
                        incoming.push((uid, display, uname, pref, eff_msg_id, msg_id, eff_text));
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(e)) => {
                        if let Some(wk) = extract_wait_error(&e) {
                            mgr.limiter.defer(&sess.account_id, "auto_reply_poll", wk);
                            poll_flood_wait_secs = Some(compute_poll_flood_backoff_secs(wk));
                            break;
                        }
                        let msg = safe_invocation_error(&e);
                        if is_fatal_auto_reply_error(&e) {
                            poll_fatal_err = Some(msg);
                        }
                        poll_ok = false;
                        break;
                    }
                    Err(_) => {
                        poll_ok = false;
                        break;
                    }
                }
            }

            if let Some(wait_s) = poll_flood_wait_secs {
                sess.poll_backoff_until = Some(Instant::now() + Duration::from_secs(wait_s));
                mgr.append_log(
                    &sess.phone,
                    "私聊自动回复",
                    "跳过",
                    &format!("轮询对话触发平台限流，单号退避 {wait_s} 秒后自动恢复（不影响同任务其余账号）"),
                );
                continue;
            }

            if let Some(fatal) = poll_fatal_err {
                if let Some(l) = sess.lease.take() {
                    l.invalidate().await;
                }
                mgr.record_account_runtime_issue_from_note(&sess.account_id, &fatal);
                sess.retired_reason = Some(fatal.clone());
                active_sessions = active_sessions.saturating_sub(1);
                standby_replacements_needed.push((
                    sess.label.clone(),
                    sess.group_peers.iter().map(|(gt, _)| gt.clone()).collect(),
                ));
                mgr.append_log(&sess.phone, "私聊自动回复", "失败", &fatal);
                emit_alert_async(
                    Arc::clone(&mgr.storage),
                    "account_error",
                    format!("自动回复账号异常隔离 ({})", sess.label),
                    format!("轮询私聊时检测到账号受限或掉线：{fatal}\n已自动隔离该号，其余账号继续工作。"),
                );
                continue;
            }

            if poll_ok {
                sess.consecutive_errors = 0;
                // 先仅提交无需回复的跳过/我方/历史/空文本高水位；待回复客户的水位在逐条处理后渐进提交，
                // 避免首条客户命中 FloodDeferred 或手动停止提前 break 时把同批后续客户的私聊永久吞掉。
                commit_dm_poll_watermarks(
                    &mut sess.last_seen,
                    &staged_skipped_last_seen,
                    !cancel.is_cancelled(),
                );
            } else {
                sess.consecutive_errors += 1;
                if sess.consecutive_errors >= 8 {
                    // 立即释放异常账号的长连接租约并驱逐陈旧连接，扣减活跃监听计数
                    if let Some(l) = sess.lease.take() {
                        l.invalidate().await;
                    }
                    sess.retired_reason = Some("连续 8 次拉取私聊失败".into());
                    active_sessions = active_sessions.saturating_sub(1);
                    mgr.append_log(
                        &sess.phone,
                        "私聊自动回复",
                        "失败",
                        "连续 8 次拉取私聊失败，已自动隔离并断开该监听账号",
                    );
                    standby_replacements_needed.push((
                        sess.label.clone(),
                        sess.group_peers.iter().map(|(gt, _)| gt.clone()).collect(),
                    ));
                }
                continue;
            }

            // 检查当前是否在值守生效时段内（不在窗口内时已更新 last_seen 高水位，跳过自动回复防积压爆发）
            let in_duty_window = is_within_active_window(
                cfg.active_start.as_deref(),
                cfg.active_end.as_deref(),
                Local::now().time(),
            );

            for (uid, sender_name, sender_uname, peer_ref, msg_id, raw_last_mid, incoming_text) in
                incoming
            {
                if cancel.is_cancelled() {
                    break;
                }
                // 收到主动私信：若启用自动入线索池则幂等写入（status="new" 不覆盖已有进度），随后单调推进为 replied
                if cfg.auto_save_lead {
                    let existed_before = mgr
                        .storage
                        .get_lead_by_user_id(uid)
                        .ok()
                        .flatten()
                        .is_some();
                    let now_ts_str = now_str();
                    let cleaned_tag = cfg.lead_tag.trim().trim_start_matches('#').trim();
                    let tag = if cleaned_tag.is_empty() {
                        "主动咨询".to_string()
                    } else {
                        cleaned_tag.chars().take(40).collect()
                    };
                    let saved_n = mgr
                        .storage
                        .upsert_leads(&[LeadPoolEntry {
                            user_id: uid,
                            username: sender_uname.clone(),
                            name: sender_name.clone(),
                            phone: String::new(),
                            source_group: sess.label.clone(),
                            source: "inbound_dm".into(),
                            last_seen_label: "在线".into(),
                            is_premium: false,
                            tag: tag.clone(),
                            status: "new".into(),
                            note: String::new(),
                            follow_up_count: 0,
                            last_contacted_at: String::new(),
                            last_variant: String::new(),
                            created_at: now_ts_str.clone(),
                            updated_at: now_ts_str,
                        }])
                        .unwrap_or(0);
                    if !existed_before && saved_n > 0 {
                        emit_business_event_async(
                            mgr.storage.clone(),
                            "lead_created",
                            serde_json::json!({
                                "user_id": uid,
                                "username": sender_uname,
                                "name": sender_name,
                                "status": "new",
                                "tag": tag,
                                "source": "auto_reply_inbound",
                                "account_id": sess.account_id,
                                "account_phone": sess.phone,
                            }),
                        );
                    }
                }
                if mgr
                    .storage
                    .advance_lead_status_if_present(uid, "replied")
                    .unwrap_or(false)
                {
                    emit_business_event_async(
                        mgr.storage.clone(),
                        "lead_status_changed",
                        serde_json::json!({
                            "user_id": uid,
                            "status": "replied",
                            "source": "auto_reply_inbound",
                            "account_id": sess.account_id,
                            "account_phone": sess.phone,
                        }),
                    );
                }
                emit_business_event_async(
                    mgr.storage.clone(),
                    "inbound_dm",
                    serde_json::json!({
                        "account_id": sess.account_id,
                        "account_phone": sess.phone,
                        "sender_id": uid,
                        "sender_name": sender_name,
                        "sender_username": sender_uname,
                        "message_id": msg_id,
                        "text": incoming_text,
                    }),
                );
                if !in_duty_window {
                    if should_send_ar_off_hours_reply(in_duty_window, &cfg.off_hours_reply_text) {
                        let off_key = (
                            sess.account_id.clone(),
                            uid,
                            "__off_hours__".to_string(),
                        );
                        let off_cd_secs =
                            cfg.off_hours_cooldown_mins.min(1440).saturating_mul(60) as i64;
                        let now_ts = Utc::now().timestamp();
                        let in_cd = if off_cd_secs > 0 {
                            let last_ts = match cooldowns.get(&off_key).copied() {
                                Some(ts) => Some(ts),
                                None => mgr
                                    .storage
                                    .get_auto_reply_cooldown(&sess.account_id, uid, "__off_hours__")
                                    .ok()
                                    .flatten()
                                    .inspect(|&ts| {
                                        cooldowns.insert(off_key.clone(), ts);
                                    }),
                            };
                            last_ts.is_some_and(|prev| now_ts.saturating_sub(prev) < off_cd_secs)
                        } else {
                            false
                        };
                        if in_cd {
                            advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                            task.skipped = task.skipped.saturating_add(1);
                            mgr.save_task_snapshot(task);
                            continue;
                        }
                        let off_ctx = TemplateContext {
                            name: &sender_name,
                            username: &sender_uname,
                            group_title: "",
                            keyword: "",
                        };
                        let off_msg = fit_relay_text_to_telegram_limit(
                            &render_message_template(&cfg.off_hours_reply_text, &off_ctx),
                            "",
                            4096,
                        );
                        if !off_msg.trim().is_empty() {
                            let target_key = format!("dm:{uid}");
                            let mut hit_fatal_reason: Option<String> = None;
                            let send_res: AutoReplySendOutcome = {
                                let wres = request_with_wait_policy(
                                    &mgr.limiter,
                                    &sess.account_id,
                                    &target_key,
                                    Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                    Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                    cancel,
                                    |label, rem| {
                                        if rem > 0 {
                                            task.countdown = format!("{label} {rem}s");
                                            mgr.emit_task_countdown(task);
                                        }
                                    },
                                    || {
                                        let client = sess_client.clone();
                                        let input = build_formatted_message(&off_msg, "plain")
                                            .reply_to(Some(msg_id));
                                        async move { client.send_message(peer_ref, input).await }
                                    },
                                )
                                .await;
                                task.countdown.clear();
                                match wres {
                                    Ok(_) => AutoReplySendOutcome::Ok,
                                    Err(PolicyWaitOutcome::Stopped) => AutoReplySendOutcome::Stopped,
                                    Err(PolicyWaitOutcome::FloodDeferred(secs)) => {
                                        AutoReplySendOutcome::FloodDeferred(secs)
                                    }
                                    Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => {
                                        AutoReplySendOutcome::SlowModeDeferred(secs)
                                    }
                                    Err(PolicyWaitOutcome::Error(e)) => {
                                        let msg = safe_invocation_error(&e);
                                        if is_fatal_auto_reply_error(&e) {
                                            hit_fatal_reason = Some(msg.clone());
                                        }
                                        AutoReplySendOutcome::Err(msg)
                                    }
                                }
                            };
                            match send_res {
                                AutoReplySendOutcome::Stopped => break,
                                AutoReplySendOutcome::FloodDeferred(secs) => {
                                    advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                                    let wait_s = secs.clamp(5, 600);
                                    sess.poll_backoff_until =
                                        Some(Instant::now() + Duration::from_secs(wait_s));
                                    task.skipped = task.skipped.saturating_add(1);
                                    mgr.append_log(
                                        &sess.phone,
                                        "私聊自动回复",
                                        "跳过",
                                        &format!(
                                            "[离岗值守] 触发平台限流 {secs} 秒，单号退避 {wait_s} 秒后自动恢复（不影响同任务其余账号）"
                                        ),
                                    );
                                    mgr.save_task_snapshot(task);
                                    break;
                                }
                                AutoReplySendOutcome::SlowModeDeferred(secs) => {
                                    advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                                    task.skipped = task.skipped.saturating_add(1);
                                    mgr.append_log(
                                        &sess.phone,
                                        "私聊自动回复",
                                        "跳过",
                                        &format!(
                                            "[离岗值守] 触发慢速等待 {secs} 秒，已跳过本次回复避免阻塞其余会话"
                                        ),
                                    );
                                    mgr.save_task_snapshot(task);
                                    continue;
                                }
                                AutoReplySendOutcome::Ok => {
                                    advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                                    item_seq = item_seq.saturating_add(1);
                                    task.processed = task.processed.saturating_add(1);
                                    task.total = task.total.max(task.processed);
                                    task.succeeded = task.succeeded.saturating_add(1);
                                    cooldowns.insert(off_key, now_ts);
                                    let _ = mgr.storage.set_auto_reply_cooldown(
                                        &sess.account_id,
                                        uid,
                                        "__off_hours__",
                                        now_ts,
                                    );
                                    tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => {}
                                        _ = mark_dialog_read_with_max_id(
                                            &sess_client,
                                            peer_ref,
                                            effective_auto_reply_read_max_id(msg_id, raw_last_mid),
                                        ) => {}
                                    }
                                    let ok_note = format!(
                                        "[离岗值守] 已自动回复：{}",
                                        off_msg.chars().take(60).collect::<String>()
                                    );
                                    mgr.record_item(
                                        &task.id,
                                        &format!("ar:off_hours:{}:{}:{}", sess.account_id, uid, item_seq),
                                        item_seq,
                                        &sess.label,
                                        &format!("{sender_name} ({uid})"),
                                        "成功",
                                        &ok_note,
                                    );
                                    mgr.append_log(&sess.phone, "私聊自动回复", "成功", &ok_note);
                                }
                                AutoReplySendOutcome::Err(err_msg) => {
                                    advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                                    item_seq = item_seq.saturating_add(1);
                                    task.processed = task.processed.saturating_add(1);
                                    task.total = task.total.max(task.processed);
                                    task.failed = task.failed.saturating_add(1);
                                    let fail_note = format!("[离岗值守] 发送失败: {err_msg}");
                                    mgr.record_item(
                                        &task.id,
                                        &format!("ar:off_hours:{}:{}:{}", sess.account_id, uid, item_seq),
                                        item_seq,
                                        &sess.label,
                                        &format!("{sender_name} ({uid})"),
                                        "失败",
                                        &fail_note,
                                    );
                                    mgr.append_log(&sess.phone, "私聊自动回复", "失败", &fail_note);
                                    if let Some(fatal) = hit_fatal_reason {
                                        mgr.record_account_runtime_issue_from_note(
                                            &sess.account_id,
                                            &fatal,
                                        );
                                        if let Some(l) = sess.lease.take() {
                                            l.invalidate().await;
                                        }
                                        sess.retired_reason = Some(fatal.clone());
                                        active_sessions = active_sessions.saturating_sub(1);
                                        standby_replacements_needed.push((
                                            sess.label.clone(),
                                            sess.group_peers
                                                .iter()
                                                .map(|(gt, _)| gt.clone())
                                                .collect(),
                                        ));
                                        emit_alert_async(
                                            Arc::clone(&mgr.storage),
                                            "account_error",
                                            format!("自动回复账号异常隔离 ({})", sess.label),
                                            format!(
                                                "离岗值守自动回复时检测到账号受限或掉线：{fatal}\n已自动停止该号监听，其余账号继续工作。"
                                            ),
                                        );
                                        task.summary = format!(
                                            "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                                            active_sessions,
                                            task.succeeded,
                                            task.skipped,
                                            task.failed,
                                            rules.len()
                                        );
                                        mgr.save_task_snapshot(task);
                                        break;
                                    }
                                }
                            }
                            task.summary = format!(
                                "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                                active_sessions,
                                task.succeeded,
                                task.skipped,
                                task.failed,
                                rules.len()
                            );
                            mgr.save_task_snapshot(task);
                        } else {
                            advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                        }
                    } else {
                        advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                    }
                    continue;
                }
                if rules.is_empty() {
                    let _ = mgr.storage.record_auto_reply_unmatched(
                        &incoming_text,
                        "dm",
                        &sender_name,
                        &sess.account_id,
                        &sess.label,
                    );
                    advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                    continue;
                }
                let sess_tags = live_account_tags
                    .get(&sess.account_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let matched_pair = rules.iter().find_map(|rule| {
                    if !rule.matches_scene(false) || !rule.matches_account_tags(sess_tags) {
                        return None;
                    }
                    match_auto_reply_rule_with_keyword(rule, &incoming_text)
                        .map(|kw| (rule, kw))
                });
                let Some((rule, matched_kw)) = matched_pair else {
                    let _ = mgr.storage.record_auto_reply_unmatched(
                        &incoming_text,
                        "dm",
                        &sender_name,
                        &sess.account_id,
                        &sess.label,
                    );
                    advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                    continue;
                };

                // 持久化冷却期去重：优先查内存缓存，缺失时回查数据库表，容器重启后也不重复骚扰同一客户
                let cd_key = (sess.account_id.clone(), uid, rule.id.clone());
                let cd_secs = rule.cooldown_minutes.min(525_600).saturating_mul(60) as i64;
                if cd_secs > 0 {
                    let now_ts = Utc::now().timestamp();
                    let last_ts = match cooldowns.get(&cd_key).copied() {
                        Some(ts) => Some(ts),
                        None => mgr
                            .storage
                            .get_auto_reply_cooldown(&sess.account_id, uid, &rule.id)
                            .ok()
                            .flatten()
                            .inspect(|&ts| {
                                cooldowns.insert(cd_key.clone(), ts);
                            }),
                    };
                    if let Some(prev_ts) = last_ts {
                        if now_ts.saturating_sub(prev_ts) < cd_secs {
                            advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                            task.skipped = task.skipped.saturating_add(1);
                            mgr.save_task_snapshot(task);
                            continue;
                        }
                    }
                }

                // 模拟真人阅读与打字延迟（可选发送正在输入状态）
                if cfg.simulate_typing {
                    let typing_req = tl::functions::messages::SetTyping {
                        peer: peer_ref.into(),
                        top_msg_id: None,
                        action: tl::enums::SendMessageAction::SendMessageTypingAction,
                    };
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::timeout(
                            Duration::from_secs(5),
                            sess_client.invoke(&typing_req),
                        ) => {}
                    }
                }
                let delay = pick_interval(cfg.reply_delay_secs, cfg.reply_delay_max);
                if delay > 0 {
                    let completed = sleep_with_countdown(delay, cancel, |rem| {
                        task.countdown = format!("准备回复 {sender_name} · {rem}s");
                        mgr.emit_task_countdown(task);
                    })
                    .await;
                    task.countdown.clear();
                    if !completed {
                        break;
                    }
                }

                let tpl_ctx = TemplateContext {
                    name: &sender_name,
                    username: &sender_uname,
                    group_title: "",
                    keyword: &matched_kw,
                };
                let static_fallback =
                    render_auto_reply_static_text(&rule.reply_text, &tpl_ctx, &rule.parse_mode);
                let mut ai_reply_tag = String::new();
                let rendered = if rule.ai_enabled {
                    // 拉取最近 6 条历史私聊记录作为多轮对话上下文（剔除触发本轮回复的当前来信避免重复拼接）
                    let mut ctx_turns: Vec<(bool, String)> = Vec::new();
                    let mut h_iter = sess_client.iter_messages(peer_ref).limit(7);
                    while !cancel.is_cancelled() {
                        let next_m = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            res = tokio::time::timeout(Duration::from_secs(8), h_iter.next()) => res,
                        };
                        let Ok(Ok(Some(m))) = next_m else {
                            break;
                        };
                        if m.id() >= msg_id {
                            continue;
                        }
                        let txt = m.text().trim().to_string();
                        if !txt.is_empty() {
                            ctx_turns.push((m.outgoing(), txt));
                            if ctx_turns.len() >= 6 {
                                break;
                            }
                        }
                    }
                    if cancel.is_cancelled() {
                        break;
                    }
                    ctx_turns.reverse();
                    let cur_settings = mgr.storage.get_settings().unwrap_or_default();
                    let kb_all = mgr.storage.list_kb_entries().unwrap_or_default();
                    let kb_matched = select_relevant_kb_entries_for_categories(
                        &kb_all,
                        &incoming_text,
                        &rule.kb_categories,
                        5,
                    );
                    let kb_ctx = format_kb_context(&kb_matched);
                    let ai_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        res = generate_ai_auto_reply(
                            &cur_settings,
                            &rule.ai_prompt,
                            &kb_ctx,
                            &ctx_turns,
                            &sender_name,
                            &incoming_text,
                        ) => Some(res),
                    };
                    match ai_res {
                        None => break,
                        Some(Ok(ai_txt)) => {
                            ai_reply_tag = "[AI] ".to_string();
                            ai_txt
                        }
                        Some(Err(e)) => {
                            if !static_fallback.trim().is_empty()
                                || rule.image_path.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
                                || rule.file_path.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
                            {
                                ai_reply_tag = format!("[AI降级静态·{e}] ");
                                static_fallback
                            } else {
                                item_seq = item_seq.saturating_add(1);
                                task.processed = task.processed.saturating_add(1);
                                task.failed = task.failed.saturating_add(1);
                                task.total = task.total.max(task.processed);
                                let err_note = format!("AI 生成回复失败且无静态兜底文案：{e}");
                                mgr.record_item(
                                    &task.id,
                                    &format!("ar:{}:{}:{}", sess.account_id, uid, msg_id),
                                    item_seq,
                                    &sess.label,
                                    &sender_name,
                                    "失败",
                                    &err_note,
                                );
                                mgr.append_log(&sess.phone, "私聊自动回复", "失败", &err_note);
                                mgr.save_task_snapshot(task);
                                advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                                continue;
                            }
                        }
                    }
                } else {
                    static_fallback
                };
                let parse_mode = if ai_reply_tag.starts_with("[AI]") {
                    "plain"
                } else {
                    rule.parse_mode.as_str()
                };
                let has_attachment = rule
                    .image_path
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                    || rule
                        .file_path
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                // 纯文本/AI 自动回复按 Telegram UTF-16 上限（配文 1024 / 文本 4096）安全裁剪，避免超长导致回复失败
                let rendered = if parse_mode.eq_ignore_ascii_case("plain") {
                    fit_relay_text_to_telegram_limit(
                        &rendered,
                        "",
                        if has_attachment { 1024 } else { 4096 },
                    )
                } else {
                    rendered
                };
                let target_key = format!("dm:{uid}");
                let mut hit_fatal_reason: Option<String> = None;

                // 统一通过跨任务共享限流器发送（长时 FloodWait/SlowModeWait 超过阈值立即退避切出，避免阻塞同任务其余账号）
                let send_res: AutoReplySendOutcome = if let Some(ref img_raw) = rule
                    .image_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    match crate::config::resolve_safe_upload_path(&mgr.uploads_dir, img_raw) {
                        Ok(safe_p) => match read_auto_reply_media_limited(
                            &safe_p,
                            25 * 1024 * 1024,
                            "配图",
                            cancel,
                        )
                        .await
                        {
                            Ok(bytes) => {
                                let fname = safe_p
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("reply.jpg")
                                    .to_string();
                                let cached_media = sess.photo_cache.get(*img_raw).cloned();
                                let wres = request_with_wait_policy(
                                    &mgr.limiter,
                                    &sess.account_id,
                                    &target_key,
                                    Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                    Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                    cancel,
                                    |label, rem| {
                                        if rem > 0 {
                                            task.countdown = format!("{label} {rem}s");
                                            mgr.emit_task_countdown(task);
                                        }
                                    },
                                    || {
                                        let client = sess_client.clone();
                                        let rendered_c = rendered.clone();
                                        let fname_c = fname.clone();
                                        let bytes_ref = &bytes;
                                        let cached_ref = cached_media.as_ref();
                                        async move {
                                            send_photo_with_cache(
                                                &client,
                                                peer_ref,
                                                &rendered_c,
                                                parse_mode,
                                                &fname_c,
                                                bytes_ref,
                                                cached_ref,
                                                Some(msg_id),
                                                rule.no_webpage,
                                                false,
                                            )
                                            .await
                                            .map(|(_, m)| m)
                                        }
                                    },
                                )
                                .await;
                                task.countdown.clear();
                                match wres {
                                    Ok(new_media) => {
                                        if let Some(m) = new_media {
                                            if sess.photo_cache.len() >= 128 {
                                                sess.photo_cache.clear();
                                            }
                                            sess.photo_cache.insert(img_raw.to_string(), m);
                                        }
                                        AutoReplySendOutcome::Ok
                                    }
                                    Err(PolicyWaitOutcome::Stopped) => AutoReplySendOutcome::Stopped,
                                    Err(PolicyWaitOutcome::FloodDeferred(secs)) => {
                                        AutoReplySendOutcome::FloodDeferred(secs)
                                    }
                                    Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => {
                                        AutoReplySendOutcome::SlowModeDeferred(secs)
                                    }
                                    Err(PolicyWaitOutcome::Error(e)) => {
                                        let msg = safe_invocation_error(&e);
                                        if is_fatal_auto_reply_error(&e) {
                                            hit_fatal_reason = Some(msg.clone());
                                        }
                                        AutoReplySendOutcome::Err(msg)
                                    }
                                }
                            }
                            Err(e) => AutoReplySendOutcome::Err(e),
                        },
                        Err(e) => AutoReplySendOutcome::Err(e.to_string()),
                    }
                } else if let Some(ref doc_raw) = rule
                    .file_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    match crate::config::resolve_safe_upload_path(&mgr.uploads_dir, doc_raw) {
                        Ok(safe_p) => match read_auto_reply_media_limited(
                            &safe_p,
                            50 * 1024 * 1024,
                            "附件",
                            cancel,
                        )
                        .await
                        {
                            Ok(bytes) => {
                                let fname = safe_p
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("attachment.bin")
                                    .to_string();
                                let cached_media = sess.photo_cache.get(*doc_raw).cloned();
                                let wres = request_with_wait_policy(
                                    &mgr.limiter,
                                    &sess.account_id,
                                    &target_key,
                                    Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                    Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                    cancel,
                                    |label, rem| {
                                        if rem > 0 {
                                            task.countdown = format!("{label} {rem}s");
                                            mgr.emit_task_countdown(task);
                                        }
                                    },
                                    || {
                                        let client = sess_client.clone();
                                        let rendered_c = rendered.clone();
                                        let fname_c = fname.clone();
                                        let bytes_ref = &bytes;
                                        let cached_ref = cached_media.as_ref();
                                        let no_wp = rule.no_webpage;
                                        async move {
                                            send_document_with_cache(
                                                &client,
                                                peer_ref,
                                                &rendered_c,
                                                parse_mode,
                                                &fname_c,
                                                bytes_ref,
                                                cached_ref,
                                                Some(msg_id),
                                                no_wp,
                                                false,
                                            )
                                            .await
                                            .map(|(_, m)| m)
                                        }
                                    },
                                )
                                .await;
                                task.countdown.clear();
                                match wres {
                                    Ok(new_media) => {
                                        if let Some(m) = new_media {
                                            if sess.photo_cache.len() >= 128 {
                                                sess.photo_cache.clear();
                                            }
                                            sess.photo_cache.insert(doc_raw.to_string(), m);
                                        }
                                        AutoReplySendOutcome::Ok
                                    }
                                    Err(PolicyWaitOutcome::Stopped) => AutoReplySendOutcome::Stopped,
                                    Err(PolicyWaitOutcome::FloodDeferred(secs)) => {
                                        AutoReplySendOutcome::FloodDeferred(secs)
                                    }
                                    Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => {
                                        AutoReplySendOutcome::SlowModeDeferred(secs)
                                    }
                                    Err(PolicyWaitOutcome::Error(e)) => {
                                        let msg = safe_invocation_error(&e);
                                        if is_fatal_auto_reply_error(&e) {
                                            hit_fatal_reason = Some(msg.clone());
                                        }
                                        AutoReplySendOutcome::Err(msg)
                                    }
                                }
                            }
                            Err(e) => AutoReplySendOutcome::Err(e),
                        },
                        Err(e) => AutoReplySendOutcome::Err(e.to_string()),
                    }
                } else if rendered.trim().is_empty() {
                    AutoReplySendOutcome::Err("渲染后的自动回复正文为空（请检查动态变量或话术模板）".to_string())
                } else {
                    let wres = request_with_wait_policy(
                        &mgr.limiter,
                        &sess.account_id,
                        &target_key,
                        Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                        Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                        cancel,
                        |label, rem| {
                            if rem > 0 {
                                task.countdown = format!("{label} {rem}s");
                                mgr.emit_task_countdown(task);
                            }
                        },
                        || {
                            let client = sess_client.clone();
                            let input = apply_message_options(
                                build_formatted_message(&rendered, parse_mode),
                                rule.no_webpage,
                                false,
                            )
                            .reply_to(Some(msg_id));
                            async move { client.send_message(peer_ref, input).await }
                        },
                    )
                    .await;
                    task.countdown.clear();
                    match wres {
                        Ok(_) => AutoReplySendOutcome::Ok,
                        Err(PolicyWaitOutcome::Stopped) => AutoReplySendOutcome::Stopped,
                        Err(PolicyWaitOutcome::FloodDeferred(secs)) => {
                            AutoReplySendOutcome::FloodDeferred(secs)
                        }
                        Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => {
                            AutoReplySendOutcome::SlowModeDeferred(secs)
                        }
                        Err(PolicyWaitOutcome::Error(e)) => {
                            let msg = safe_invocation_error(&e);
                            if is_fatal_auto_reply_error(&e) {
                                hit_fatal_reason = Some(msg.clone());
                            }
                            AutoReplySendOutcome::Err(msg)
                        }
                    }
                };

                let target_label = if sender_uname.is_empty() {
                    format!("{sender_name} ({uid})")
                } else {
                    format!("{sender_name} (@{sender_uname})")
                };

                match send_res {
                    AutoReplySendOutcome::Stopped => break,
                    AutoReplySendOutcome::FloodDeferred(secs) => {
                        advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                        let wait_s = secs.clamp(5, 600);
                        sess.poll_backoff_until =
                            Some(Instant::now() + Duration::from_secs(wait_s));
                        task.skipped = task.skipped.saturating_add(1);
                        mgr.append_log(
                            &sess.phone,
                            "私聊自动回复",
                            "跳过",
                            &format!(
                                "回复 {target_label} 触发平台限流 {secs} 秒，单号退避 {wait_s} 秒后恢复（不影响同任务其余账号）"
                            ),
                        );
                        mgr.save_task_snapshot(task);
                        break;
                    }
                    AutoReplySendOutcome::SlowModeDeferred(secs) => {
                        advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                        task.skipped = task.skipped.saturating_add(1);
                        mgr.append_log(
                            &sess.phone,
                            "私聊自动回复",
                            "跳过",
                            &format!(
                                "回复 {target_label} 触发慢速等待 {secs} 秒，已跳过本次回复避免阻塞其余会话"
                            ),
                        );
                        mgr.save_task_snapshot(task);
                        continue;
                    }
                    AutoReplySendOutcome::Ok => {
                        advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                        item_seq = item_seq.saturating_add(1);
                        task.processed = task.processed.saturating_add(1);
                        task.total = task.total.max(task.processed);
                        let now_ts = Utc::now().timestamp();
                        cooldowns.insert(cd_key, now_ts);
                        let _ = mgr.storage.set_auto_reply_cooldown(
                            &sess.account_id,
                            uid,
                            &rule.id,
                            now_ts,
                        );
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {}
                            _ = mark_dialog_read_with_max_id(
                                &sess_client,
                                peer_ref,
                                effective_auto_reply_read_max_id(msg_id, raw_last_mid),
                            ) => {}
                        }
                        let prev_lead_opt = mgr
                            .storage
                            .get_lead_by_user_id(uid)
                            .ok()
                            .flatten();
                        let prev_lead_exists = prev_lead_opt.is_some();
                        let prev_lead_status = prev_lead_opt
                            .map(|l| l.status)
                            .unwrap_or_default();
                        let admin_name = mgr.admin_username();
                        let crm_summary = apply_rule_crm_and_assign_actions_with_admin(
                            &mgr.storage,
                            &sess.account_id,
                            &sess.label,
                            uid,
                            &sender_uname,
                            &sender_name,
                            rule,
                            Some(&admin_name),
                        );
                        if !rule.auto_lead_tag.trim().is_empty()
                            || !rule.auto_lead_status.trim().is_empty()
                        {
                            if let Ok(Some(after_lead)) = mgr.storage.get_lead_by_user_id(uid) {
                                if !prev_lead_exists {
                                    emit_business_event_async(
                                        mgr.storage.clone(),
                                        "lead_created",
                                        serde_json::json!({
                                            "user_id": uid,
                                            "username": after_lead.username,
                                            "name": after_lead.name,
                                            "status": after_lead.status,
                                            "tag": after_lead.tag,
                                            "source": "auto_reply_rule",
                                            "rule_name": rule.name,
                                            "account_id": sess.account_id,
                                        }),
                                    );
                                } else if !rule.auto_lead_status.trim().is_empty()
                                    && after_lead.status != prev_lead_status
                                {
                                    emit_business_event_async(
                                        mgr.storage.clone(),
                                        "lead_status_changed",
                                        serde_json::json!({
                                            "user_id": uid,
                                            "previous_status": prev_lead_status,
                                            "status": after_lead.status,
                                            "tag": after_lead.tag,
                                            "source": "auto_reply_rule",
                                            "rule_name": rule.name,
                                            "account_id": sess.account_id,
                                        }),
                                    );
                                }
                            }
                        }
                        task.succeeded = task.succeeded.saturating_add(1);
                        record_auto_reply_rule_hit(
                            &mgr.storage,
                            &rule.id,
                            ai_reply_tag.starts_with("[AI]"),
                            false,
                        );
                        let preview_in: String = incoming_text.chars().take(40).collect();
                        let note = if crm_summary.is_empty() {
                            format!("{ai_reply_tag}命中规则「{}」· 来信：{}", rule.name, preview_in)
                        } else {
                            format!(
                                "{ai_reply_tag}命中规则「{}」· 来信：{} · 联动：{}",
                                rule.name, preview_in, crm_summary
                            )
                        };
                        mgr.record_item(
                            &task.id,
                            &format!("ar:{}:{}:{}", sess.account_id, uid, msg_id),
                            item_seq,
                            &sess.label,
                            &target_label,
                            "成功",
                            &note,
                        );
                        mgr.append_log(&sess.phone, "私聊自动回复", "成功", &note);
                        if rule.notify_on_hit {
                            emit_alert_async(
                                Arc::clone(&mgr.storage),
                                "keyword_hit",
                                format!("私聊命中自动回复「{}」", rule.name),
                                format!(
                                    "接待号：{}\n客户：{}\n来信：{}\n已自动回复：{}",
                                    sess.phone, target_label, preview_in, rendered
                                ),
                            );
                        }
                    }
                    AutoReplySendOutcome::Err(err_msg) => {
                        advance_dm_watermark(&mut sess.last_seen, uid, raw_last_mid);
                        item_seq = item_seq.saturating_add(1);
                        task.processed = task.processed.saturating_add(1);
                        task.total = task.total.max(task.processed);
                        task.failed = task.failed.saturating_add(1);
                        mgr.record_item(
                            &task.id,
                            &format!("ar:{}:{}:{}", sess.account_id, uid, msg_id),
                            item_seq,
                            &sess.label,
                            &target_label,
                            "失败",
                            &err_msg,
                        );
                        mgr.append_log(&sess.phone, "私聊自动回复", "失败", &err_msg);
                        if let Some(fatal) = hit_fatal_reason {
                            // 立即断开被隔离账号的长连接租约、回写账号健康台账并扣减活跃监听数
                            mgr.record_account_runtime_issue_from_note(&sess.account_id, &fatal);
                            if let Some(l) = sess.lease.take() {
                                l.invalidate().await;
                            }
                            sess.retired_reason = Some(fatal.clone());
                            active_sessions = active_sessions.saturating_sub(1);
                            standby_replacements_needed.push((
                                sess.label.clone(),
                                sess.group_peers.iter().map(|(gt, _)| gt.clone()).collect(),
                            ));
                            emit_alert_async(
                                Arc::clone(&mgr.storage),
                                "account_error",
                                format!("自动回复账号异常隔离 ({})", sess.label),
                                format!("检测到账号受限或掉线：{fatal}\n已自动停止该号监听，其余账号继续工作。"),
                            );
                            task.summary = format!(
                                "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                                active_sessions,
                                task.succeeded,
                                task.skipped,
                                task.failed,
                                rules.len()
                            );
                            mgr.save_task_snapshot(task);
                            break;
                        }
                    }
                }
                task.summary = format!(
                    "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                    active_sessions,
                    task.succeeded,
                    task.skipped,
                    task.failed,
                    rules.len()
                );
                mgr.save_task_snapshot(task);
            }

            // 群聊关键词 / AI 知识库自动答疑轮询（仅匹配 contains/regex，自动跳过 any 兜底规则防刷屏）
            if !sess.group_peers.is_empty()
                && sess.retired_reason.is_none()
                && sess.lease.is_some()
                && !cancel.is_cancelled()
            {
                let group_list = sess.group_peers.clone();
                'group_loop: for (gt, g_peer) in group_list {
                    if cancel.is_cancelled() || sess.retired_reason.is_some() {
                        break;
                    }
                    let gkey = (gt.group_id, gt.topic_id);
                    let prev_gid_mid = match sess.last_seen_groups.get(&gkey).copied() {
                        Some(w) => w,
                        None => {
                            let mut init_iter = sess_client.iter_messages(g_peer).limit(1);
                            let init_res = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break 'group_loop,
                                res = tokio::time::timeout(Duration::from_secs(10), init_iter.next()) => res,
                            };
                            match init_res {
                                Ok(Ok(Some(m))) => {
                                    sess.last_seen_groups.insert(gkey, m.id());
                                    continue;
                                }
                                Ok(Ok(None)) => {
                                    sess.last_seen_groups.insert(gkey, 0);
                                    continue;
                                }
                                Ok(Err(e)) => {
                                    if let Some(wk) = extract_wait_error(&e) {
                                        mgr.limiter.defer(&sess.account_id, "auto_reply_poll", wk);
                                        let wait_s = compute_poll_flood_backoff_secs(wk);
                                        sess.poll_backoff_until =
                                            Some(Instant::now() + Duration::from_secs(wait_s));
                                        mgr.append_log(
                                            &sess.phone,
                                            "群聊自动答疑",
                                            "跳过",
                                            &format!(
                                                "初始化群「{}」水位触发平台限流，单号退避 {wait_s} 秒后自动恢复",
                                                gt.group_title
                                            ),
                                        );
                                        break 'group_loop;
                                    }
                                    let err_note = safe_invocation_error(&e);
                                    if is_fatal_auto_reply_error(&e) {
                                        mgr.record_account_runtime_issue_from_note(
                                            &sess.account_id,
                                            &err_note,
                                        );
                                        if let Some(l) = sess.lease.take() {
                                            l.invalidate().await;
                                        }
                                        sess.retired_reason = Some(err_note.clone());
                                        active_sessions = active_sessions.saturating_sub(1);
                                        standby_replacements_needed.push((
                                            sess.label.clone(),
                                            sess.group_peers
                                                .iter()
                                                .map(|(g, _)| g.clone())
                                                .collect(),
                                        ));
                                        mgr.append_log(
                                            &sess.phone,
                                            "群聊自动答疑",
                                            "失败",
                                            &err_note,
                                        );
                                        emit_alert_async(
                                            Arc::clone(&mgr.storage),
                                            "account_error",
                                            format!("自动回复账号异常隔离 ({})", sess.label),
                                            format!("初始化群聊水位时检测到账号受限或掉线：{err_note}"),
                                        );
                                        break 'group_loop;
                                    }
                                    if is_permanent_group_loss_note(&err_note) {
                                        if is_topic_only_loss_note(&err_note) {
                                            sess.group_peers.retain(|(g, _)| {
                                                !(g.group_id == gt.group_id
                                                    && g.topic_id == gt.topic_id)
                                            });
                                        } else {
                                            sess.group_peers
                                                .retain(|(g, _)| g.group_id != gt.group_id);
                                        }
                                        mgr.append_log(
                                            &sess.phone,
                                            "群聊自动答疑",
                                            "跳过",
                                            &format!(
                                                "群「{}」已失效或被移出（{err_note}），已停止监听该群",
                                                gt.group_title
                                            ),
                                        );
                                    }
                                    continue;
                                }
                                Err(_) => continue,
                            }
                        }
                    };
                    let mut new_group_msgs: Vec<(i32, i64, String, String, String)> = Vec::new();
                    let mut max_mid = prev_gid_mid;
                    let mut g_iter = sess_client.iter_messages(g_peer).limit(10);
                    let mut group_poll_fatal: Option<String> = None;
                    let mut group_perm_lost: Option<String> = None;
                    let mut group_poll_flood_secs: Option<u64> = None;
                    let mut group_poll_incomplete = false;
                    loop {
                        let g_next = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break 'group_loop,
                            res = tokio::time::timeout(Duration::from_secs(12), g_iter.next()) => res,
                        };
                        match g_next {
                            Ok(Ok(Some(m))) => {
                                let mid = m.id();
                                if mid > max_mid {
                                    max_mid = mid;
                                }
                                if mid <= prev_gid_mid {
                                    break;
                                }
                                if m.outgoing() || m.action().is_some() {
                                    continue;
                                }
                                if !message_matches_forum_topic(&m.raw, gt.topic_id) {
                                    continue;
                                }
                                let txt = m.text().trim().to_string();
                                if txt.is_empty() {
                                    continue;
                                }
                                let (s_uid, s_name, s_uname, is_bot) = match m.sender() {
                                    Some(Peer::User(u)) => {
                                        let uid = u.id().bare_id().unwrap_or(0);
                                        let f = u.full_name();
                                        let nm = if f.trim().is_empty() {
                                            format!("群成员 {uid}")
                                        } else {
                                            f
                                        };
                                        (
                                            uid,
                                            nm,
                                            u.username().unwrap_or_default().to_string(),
                                            u.is_bot(),
                                        )
                                    }
                                    _ => (0, "群成员".to_string(), String::new(), false),
                                };
                                if should_skip_auto_reply_user(
                                    s_uid,
                                    if s_uname.is_empty() {
                                        None
                                    } else {
                                        Some(s_uname.as_str())
                                    },
                                    is_bot,
                                    cfg.skip_bots,
                                ) {
                                    continue;
                                }
                                if s_uid > 0 && mgr.storage.dedup_is_blacklisted(s_uid).unwrap_or(false) {
                                    continue;
                                }
                                new_group_msgs.push((mid, s_uid, s_name, s_uname, txt));
                            }
                            Ok(Ok(None)) => break,
                            Ok(Err(e)) => {
                                group_poll_incomplete = true;
                                if let Some(wk) = extract_wait_error(&e) {
                                    mgr.limiter.defer(&sess.account_id, "auto_reply_poll", wk);
                                    group_poll_flood_secs =
                                        Some(compute_poll_flood_backoff_secs(wk));
                                    break;
                                }
                                let err_note = safe_invocation_error(&e);
                                if is_fatal_auto_reply_error(&e) {
                                    group_poll_fatal = Some(err_note);
                                } else if is_permanent_group_loss_note(&err_note) {
                                    group_perm_lost = Some(err_note);
                                }
                                break;
                            }
                            Err(_) => {
                                group_poll_incomplete = true;
                                break;
                            }
                        }
                    }
                    if let Some(wait_s) = group_poll_flood_secs {
                        sess.poll_backoff_until =
                            Some(Instant::now() + Duration::from_secs(wait_s));
                        mgr.append_log(
                            &sess.phone,
                            "群聊自动答疑",
                            "跳过",
                            &format!(
                                "轮询群「{}」触发平台限流，单号退避 {wait_s} 秒后自动恢复（不影响同任务其余账号）",
                                gt.group_title
                            ),
                        );
                        break 'group_loop;
                    }
                    if let Some(fatal) = group_poll_fatal {
                        mgr.record_account_runtime_issue_from_note(&sess.account_id, &fatal);
                        if let Some(l) = sess.lease.take() {
                            l.invalidate().await;
                        }
                        sess.retired_reason = Some(fatal.clone());
                        active_sessions = active_sessions.saturating_sub(1);
                        standby_replacements_needed.push((
                            sess.label.clone(),
                            sess.group_peers.iter().map(|(g, _)| g.clone()).collect(),
                        ));
                        mgr.append_log(&sess.phone, "群聊自动答疑", "失败", &fatal);
                        emit_alert_async(
                            Arc::clone(&mgr.storage),
                            "account_error",
                            format!("自动回复账号异常隔离 ({})", sess.label),
                            format!("轮询群聊时检测到账号受限或掉线：{fatal}\n已自动隔离该号，其余账号继续工作。"),
                        );
                        task.summary = format!(
                            "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                            active_sessions,
                            task.succeeded,
                            task.skipped,
                            task.failed,
                            rules.len()
                        );
                        mgr.save_task_snapshot(task);
                        break 'group_loop;
                    }
                    if let Some(lost_note) = group_perm_lost {
                        if is_topic_only_loss_note(&lost_note) {
                            sess.group_peers.retain(|(g, _)| {
                                !(g.group_id == gt.group_id && g.topic_id == gt.topic_id)
                            });
                        } else {
                            sess.group_peers.retain(|(g, _)| g.group_id != gt.group_id);
                        }
                        mgr.append_log(
                            &sess.phone,
                            "群聊自动答疑",
                            "跳过",
                            &format!(
                                "群「{}」已无法访问（{lost_note}），已移出本号群聊答疑监听列表",
                                gt.group_title
                            ),
                        );
                        continue;
                    }
                    if !should_commit_group_auto_reply_poll(group_poll_incomplete) {
                        continue;
                    }

                    if !in_duty_window || rules.is_empty() || new_group_msgs.is_empty() {
                        sess.last_seen_groups.insert(gkey, max_mid);
                        continue;
                    }
                    new_group_msgs.sort_by_key(|(mid, _, _, _, _)| *mid);

                    let sess_tags_grp = live_account_tags
                        .get(&sess.account_id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let mut group_batch_completed = true;
                    for (g_mid, s_uid, s_name, s_uname, g_text) in new_group_msgs {
                        if cancel.is_cancelled() || sess.retired_reason.is_some() {
                            break 'group_loop;
                        }
                        let matched_pair = rules.iter().find_map(|rule| {
                            if !rule.matches_scene(true) || !rule.matches_account_tags(sess_tags_grp)
                            {
                                return None;
                            }
                            match_group_auto_reply_rule(rule, &g_text).map(|kw| (rule, kw))
                        });
                        let Some((rule, matched_kw)) = matched_pair else {
                            let w = sess.last_seen_groups.entry(gkey).or_insert(prev_gid_mid);
                            if g_mid > *w {
                                *w = g_mid;
                            }
                            continue;
                        };

                        // 群聊独立持久化冷却键：使用负向 group_id + 可选论坛子话题后缀，与正向私聊 uid 及同群其他子话题彻底隔离
                        let rule_cd_key = group_auto_reply_cooldown_rule_key(&rule.id, gt.topic_id);
                        let cd_key = (sess.account_id.clone(), gt.group_id, rule_cd_key.clone());
                        let cd_secs = rule.cooldown_minutes.min(525_600).saturating_mul(60) as i64;
                        if cd_secs > 0 {
                            let now_ts = Utc::now().timestamp();
                            let last_ts = match cooldowns.get(&cd_key).copied() {
                                Some(ts) => Some(ts),
                                None => mgr
                                    .storage
                                    .get_auto_reply_cooldown(
                                        &sess.account_id,
                                        gt.group_id,
                                        &rule_cd_key,
                                    )
                                    .ok()
                                    .flatten()
                                    .inspect(|&ts| {
                                        cooldowns.insert(cd_key.clone(), ts);
                                    }),
                            };
                            if let Some(prev_ts) = last_ts {
                                if now_ts.saturating_sub(prev_ts) < cd_secs {
                                    let w =
                                        sess.last_seen_groups.entry(gkey).or_insert(prev_gid_mid);
                                    if g_mid > *w {
                                        *w = g_mid;
                                    }
                                    task.skipped = task.skipped.saturating_add(1);
                                    mgr.save_task_snapshot(task);
                                    continue;
                                }
                            }
                        }

                        let delay = pick_interval(cfg.reply_delay_secs, cfg.reply_delay_max);
                        if delay > 0 {
                            let completed = sleep_with_countdown(delay, cancel, |rem| {
                                task.countdown = format!("准备群答疑 {} · {rem}s", gt.group_title);
                                mgr.emit_task_countdown(task);
                            })
                            .await;
                            task.countdown.clear();
                            if !completed {
                                break 'group_loop;
                            }
                        }

                        let tpl_ctx = TemplateContext {
                            name: &s_name,
                            username: &s_uname,
                            group_title: &gt.group_title,
                            keyword: &matched_kw,
                        };
                        let static_fallback = render_auto_reply_static_text(
                            &rule.reply_text,
                            &tpl_ctx,
                            &rule.parse_mode,
                        );
                        let mut ai_reply_tag = String::new();
                        let rendered = if rule.ai_enabled {
                            let mut ctx_turns: Vec<(bool, String)> = Vec::new();
                            let mut h_iter = sess_client.iter_messages(g_peer).limit(7);
                            while !cancel.is_cancelled() {
                                let next_m = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => break,
                                    res = tokio::time::timeout(Duration::from_secs(8), h_iter.next()) => res,
                                };
                                let Ok(Ok(Some(m))) = next_m else {
                                    break;
                                };
                                if m.id() >= g_mid
                                    || !message_matches_forum_topic(&m.raw, gt.topic_id)
                                {
                                    continue;
                                }
                                let t = m.text().trim().to_string();
                                if !t.is_empty() {
                                    ctx_turns.push((m.outgoing(), t));
                                    if ctx_turns.len() >= 6 {
                                        break;
                                    }
                                }
                            }
                            if cancel.is_cancelled() {
                                break 'group_loop;
                            }
                            ctx_turns.reverse();
                            let cur_settings = mgr.storage.get_settings().unwrap_or_default();
                            let kb_all = mgr.storage.list_kb_entries().unwrap_or_default();
                            let kb_matched = select_relevant_kb_entries_for_categories(
                                &kb_all,
                                &g_text,
                                &rule.kb_categories,
                                5,
                            );
                            let kb_ctx = format_kb_context(&kb_matched);
                            let ai_res = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => None,
                                res = generate_ai_auto_reply(
                                    &cur_settings,
                                    &rule.ai_prompt,
                                    &kb_ctx,
                                    &ctx_turns,
                                    &s_name,
                                    &g_text,
                                ) => Some(res),
                            };
                            match ai_res {
                                None => break 'group_loop,
                                Some(Ok(ai_txt)) => {
                                    ai_reply_tag = "[AI] ".to_string();
                                    ai_txt
                                }
                                Some(Err(e)) => {
                                    if !static_fallback.trim().is_empty()
                                        || rule
                                            .image_path
                                            .as_deref()
                                            .map(|s| !s.trim().is_empty())
                                            .unwrap_or(false)
                                        || rule
                                            .file_path
                                            .as_deref()
                                            .map(|s| !s.trim().is_empty())
                                            .unwrap_or(false)
                                    {
                                        ai_reply_tag = format!("[AI降级静态·{e}] ");
                                        static_fallback
                                    } else {
                                        item_seq = item_seq.saturating_add(1);
                                        task.processed = task.processed.saturating_add(1);
                                        task.failed = task.failed.saturating_add(1);
                                        task.total = task.total.max(task.processed);
                                        let err_note = format!("群聊 AI 答疑失败且无静态兜底：{e}");
                                        mgr.record_item(
                                            &task.id,
                                            &format!("ar:grp:{}:{}:{}", sess.account_id, gt.group_id, g_mid),
                                            item_seq,
                                            &sess.label,
                                            &format!("[群] {}", gt.group_title),
                                            "失败",
                                            &err_note,
                                        );
                                        mgr.append_log(&sess.phone, "群聊自动答疑", "失败", &err_note);
                                        mgr.save_task_snapshot(task);
                                        let w = sess
                                            .last_seen_groups
                                            .entry(gkey)
                                            .or_insert(prev_gid_mid);
                                        if g_mid > *w {
                                            *w = g_mid;
                                        }
                                        continue;
                                    }
                                }
                            }
                        } else {
                            static_fallback
                        };

                        let parse_mode = if ai_reply_tag.starts_with("[AI]") {
                            "plain"
                        } else {
                            rule.parse_mode.as_str()
                        };
                        let has_attachment = rule
                            .image_path
                            .as_deref()
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false)
                            || rule
                                .file_path
                                .as_deref()
                                .map(|s| !s.trim().is_empty())
                                .unwrap_or(false);
                        let rendered = if parse_mode.eq_ignore_ascii_case("plain") {
                            fit_relay_text_to_telegram_limit(
                                &rendered,
                                "",
                                if has_attachment { 1024 } else { 4096 },
                            )
                        } else {
                            rendered
                        };
                        // 与批量群发、频道搬运共享同一群组慢速桶键（纯 group_id），防止跨任务连续撞上同群 SLOWMODE_WAIT
                        let target_key = broadcast_slowmode_target_key(gt.group_id);
                        let mut hit_fatal_reason: Option<String> = None;

                        let send_res: AutoReplySendOutcome = if let Some(ref img_raw) = rule
                            .image_path
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            match crate::config::resolve_safe_upload_path(&mgr.uploads_dir, img_raw) {
                                Ok(safe_p) => match read_auto_reply_media_limited(
                                    &safe_p,
                                    25 * 1024 * 1024,
                                    "配图",
                                    cancel,
                                )
                                .await
                                {
                                    Ok(bytes) => {
                                        let fname = safe_p
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("reply.jpg")
                                            .to_string();
                                        let cached_media = sess.photo_cache.get(*img_raw).cloned();
                                        let wres = request_with_wait_policy(
                                            &mgr.limiter,
                                            &sess.account_id,
                                            &target_key,
                                            Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                            Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                            cancel,
                                            |label, rem| {
                                                if rem > 0 {
                                                    task.countdown = format!("{label} {rem}s");
                                                    mgr.emit_task_countdown(task);
                                                }
                                            },
                                            || {
                                                let client = sess_client.clone();
                                                let rendered_c = rendered.clone();
                                                let fname_c = fname.clone();
                                                let bytes_ref = &bytes;
                                                let cached_ref = cached_media.as_ref();
                                                async move {
                                                    send_photo_with_cache(
                                                        &client,
                                                        g_peer,
                                                        &rendered_c,
                                                        parse_mode,
                                                        &fname_c,
                                                        bytes_ref,
                                                        cached_ref,
                                                        Some(g_mid),
                                                        rule.no_webpage,
                                                        false,
                                                    )
                                                    .await
                                                    .map(|(_, m)| m)
                                                }
                                            },
                                        )
                                        .await;
                                        task.countdown.clear();
                                        match wres {
                                            Ok(new_media) => {
                                                if let Some(m) = new_media {
                                                    if sess.photo_cache.len() >= 128 {
                                                        sess.photo_cache.clear();
                                                    }
                                                    sess.photo_cache.insert(img_raw.to_string(), m);
                                                }
                                                AutoReplySendOutcome::Ok
                                            }
                                            Err(PolicyWaitOutcome::Stopped) => {
                                                AutoReplySendOutcome::Stopped
                                            }
                                            Err(PolicyWaitOutcome::FloodDeferred(secs)) => {
                                                AutoReplySendOutcome::FloodDeferred(secs)
                                            }
                                            Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => {
                                                AutoReplySendOutcome::SlowModeDeferred(secs)
                                            }
                                            Err(PolicyWaitOutcome::Error(e)) => {
                                                let msg = safe_invocation_error(&e);
                                                if is_fatal_auto_reply_error(&e) {
                                                    hit_fatal_reason = Some(msg.clone());
                                                }
                                                AutoReplySendOutcome::Err(msg)
                                            }
                                        }
                                    }
                                    Err(e) => AutoReplySendOutcome::Err(e),
                                },
                                Err(e) => AutoReplySendOutcome::Err(e.to_string()),
                            }
                        } else if let Some(ref doc_raw) = rule
                            .file_path
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            match crate::config::resolve_safe_upload_path(&mgr.uploads_dir, doc_raw) {
                                Ok(safe_p) => match read_auto_reply_media_limited(
                                    &safe_p,
                                    50 * 1024 * 1024,
                                    "附件",
                                    cancel,
                                )
                                .await
                                {
                                    Ok(bytes) => {
                                        let fname = safe_p
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("attachment.bin")
                                            .to_string();
                                        let cached_media = sess.photo_cache.get(*doc_raw).cloned();
                                        let wres = request_with_wait_policy(
                                            &mgr.limiter,
                                            &sess.account_id,
                                            &target_key,
                                            Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                            Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                            cancel,
                                            |label, rem| {
                                                if rem > 0 {
                                                    task.countdown = format!("{label} {rem}s");
                                                    mgr.emit_task_countdown(task);
                                                }
                                            },
                                            || {
                                                let client = sess_client.clone();
                                                let rendered_c = rendered.clone();
                                                let fname_c = fname.clone();
                                                let bytes_ref = &bytes;
                                                let cached_ref = cached_media.as_ref();
                                                let no_wp = rule.no_webpage;
                                                async move {
                                                    send_document_with_cache(
                                                        &client,
                                                        g_peer,
                                                        &rendered_c,
                                                        parse_mode,
                                                        &fname_c,
                                                        bytes_ref,
                                                        cached_ref,
                                                        Some(g_mid),
                                                        no_wp,
                                                        false,
                                                    )
                                                    .await
                                                    .map(|(_, m)| m)
                                                }
                                            },
                                        )
                                        .await;
                                        task.countdown.clear();
                                        match wres {
                                            Ok(new_media) => {
                                                if let Some(m) = new_media {
                                                    if sess.photo_cache.len() >= 128 {
                                                        sess.photo_cache.clear();
                                                    }
                                                    sess.photo_cache.insert(doc_raw.to_string(), m);
                                                }
                                                AutoReplySendOutcome::Ok
                                            }
                                            Err(PolicyWaitOutcome::Stopped) => {
                                                AutoReplySendOutcome::Stopped
                                            }
                                            Err(PolicyWaitOutcome::FloodDeferred(secs)) => {
                                                AutoReplySendOutcome::FloodDeferred(secs)
                                            }
                                            Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => {
                                                AutoReplySendOutcome::SlowModeDeferred(secs)
                                            }
                                            Err(PolicyWaitOutcome::Error(e)) => {
                                                let msg = safe_invocation_error(&e);
                                                if is_fatal_auto_reply_error(&e) {
                                                    hit_fatal_reason = Some(msg.clone());
                                                }
                                                AutoReplySendOutcome::Err(msg)
                                            }
                                        }
                                    }
                                    Err(e) => AutoReplySendOutcome::Err(e),
                                },
                                Err(e) => AutoReplySendOutcome::Err(e.to_string()),
                            }
                        } else if rendered.trim().is_empty() {
                            AutoReplySendOutcome::Err(
                                "渲染后的群聊自动答疑正文为空（请检查动态变量或话术模板）".to_string(),
                            )
                        } else {
                            let wres = request_with_wait_policy(
                                &mgr.limiter,
                                &sess.account_id,
                                &target_key,
                                Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                Some(AUTO_REPLY_MAX_INLINE_WAIT_SECS),
                                cancel,
                                |label, rem| {
                                    if rem > 0 {
                                        task.countdown = format!("{label} {rem}s");
                                        mgr.emit_task_countdown(task);
                                    }
                                },
                                || {
                                    let client = sess_client.clone();
                                    let input = apply_message_options(
                                        build_formatted_message(&rendered, parse_mode),
                                        rule.no_webpage,
                                        false,
                                    )
                                    .reply_to(Some(g_mid));
                                    async move { client.send_message(g_peer, input).await }
                                },
                            )
                            .await;
                            task.countdown.clear();
                            match wres {
                                Ok(_) => AutoReplySendOutcome::Ok,
                                Err(PolicyWaitOutcome::Stopped) => AutoReplySendOutcome::Stopped,
                                Err(PolicyWaitOutcome::FloodDeferred(secs)) => {
                                    AutoReplySendOutcome::FloodDeferred(secs)
                                }
                                Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => {
                                    AutoReplySendOutcome::SlowModeDeferred(secs)
                                }
                                Err(PolicyWaitOutcome::Error(e)) => {
                                    let msg = safe_invocation_error(&e);
                                    if is_fatal_auto_reply_error(&e) {
                                        hit_fatal_reason = Some(msg.clone());
                                    }
                                    AutoReplySendOutcome::Err(msg)
                                }
                            }
                        };

                        let target_label = format!("[群] {} · {}", gt.group_title, s_name);
                        match send_res {
                            AutoReplySendOutcome::Stopped => {
                                break 'group_loop;
                            }
                            AutoReplySendOutcome::FloodDeferred(secs) => {
                                let w = sess.last_seen_groups.entry(gkey).or_insert(prev_gid_mid);
                                if g_mid > *w {
                                    *w = g_mid;
                                }
                                let wait_s = secs.clamp(5, 600);
                                sess.poll_backoff_until =
                                    Some(Instant::now() + Duration::from_secs(wait_s));
                                task.skipped = task.skipped.saturating_add(1);
                                mgr.append_log(
                                    &sess.phone,
                                    "群聊自动答疑",
                                    "跳过",
                                    &format!(
                                        "群「{}」答疑触发平台限流 {secs} 秒，单号退避 {wait_s} 秒后恢复（不影响同任务其余账号）",
                                        gt.group_title
                                    ),
                                );
                                mgr.save_task_snapshot(task);
                                break 'group_loop;
                            }
                            AutoReplySendOutcome::SlowModeDeferred(secs) => {
                                group_batch_completed = false;
                                let w = sess.last_seen_groups.entry(gkey).or_insert(prev_gid_mid);
                                if g_mid > *w {
                                    *w = g_mid;
                                }
                                task.skipped = task.skipped.saturating_add(1);
                                mgr.append_log(
                                    &sess.phone,
                                    "群聊自动答疑",
                                    "跳过",
                                    &format!(
                                        "群「{}」处于慢速冷却（剩余 {secs} 秒），跳过本轮群答疑以避免阻塞同号其余群聊与私聊",
                                        gt.group_title
                                    ),
                                );
                                mgr.save_task_snapshot(task);
                                break;
                            }
                            AutoReplySendOutcome::Ok => {
                                let w = sess.last_seen_groups.entry(gkey).or_insert(prev_gid_mid);
                                if g_mid > *w {
                                    *w = g_mid;
                                }
                                item_seq = item_seq.saturating_add(1);
                                task.processed = task.processed.saturating_add(1);
                                task.total = task.total.max(task.processed);
                                let now_ts = Utc::now().timestamp();
                                cooldowns.insert(cd_key, now_ts);
                                let _ = mgr.storage.set_auto_reply_cooldown(
                                    &sess.account_id,
                                    gt.group_id,
                                    &rule_cd_key,
                                    now_ts,
                                );
                                let prev_grp_lead_opt = if s_uid > 0 {
                                    mgr.storage
                                        .get_lead_by_user_id(s_uid)
                                        .ok()
                                        .flatten()
                                } else {
                                    None
                                };
                                let prev_grp_lead_exists = prev_grp_lead_opt.is_some();
                                let prev_grp_lead_status = prev_grp_lead_opt
                                    .map(|l| l.status)
                                    .unwrap_or_default();
                                let crm_summary = if s_uid > 0 {
                                    let admin_name = mgr.admin_username();
                                    apply_rule_crm_and_assign_actions_with_admin(
                                        &mgr.storage,
                                        &sess.account_id,
                                        &gt.group_title,
                                        s_uid,
                                        &s_uname,
                                        &s_name,
                                        rule,
                                        Some(&admin_name),
                                    )
                                } else {
                                    String::new()
                                };
                                if s_uid > 0
                                    && (!rule.auto_lead_tag.trim().is_empty()
                                        || !rule.auto_lead_status.trim().is_empty())
                                {
                                    if let Ok(Some(after_lead)) = mgr.storage.get_lead_by_user_id(s_uid) {
                                        if !prev_grp_lead_exists {
                                            emit_business_event_async(
                                                mgr.storage.clone(),
                                                "lead_created",
                                                serde_json::json!({
                                                    "user_id": s_uid,
                                                    "username": after_lead.username,
                                                    "name": after_lead.name,
                                                    "status": after_lead.status,
                                                    "tag": after_lead.tag,
                                                    "source": "auto_reply_group_rule",
                                                    "rule_name": rule.name,
                                                    "group_title": gt.group_title,
                                                    "account_id": sess.account_id,
                                                }),
                                            );
                                        } else if !rule.auto_lead_status.trim().is_empty()
                                            && after_lead.status != prev_grp_lead_status
                                        {
                                            emit_business_event_async(
                                                mgr.storage.clone(),
                                                "lead_status_changed",
                                                serde_json::json!({
                                                    "user_id": s_uid,
                                                    "previous_status": prev_grp_lead_status,
                                                    "status": after_lead.status,
                                                    "tag": after_lead.tag,
                                                    "source": "auto_reply_group_rule",
                                                    "rule_name": rule.name,
                                                    "group_title": gt.group_title,
                                                    "account_id": sess.account_id,
                                                }),
                                            );
                                        }
                                    }
                                }
                                task.succeeded = task.succeeded.saturating_add(1);
                                let _ = mgr
                                    .storage
                                    .clear_engage_write_blocks(&[(sess.account_id.clone(), gt.group_id)]);
                                record_auto_reply_rule_hit(
                                    &mgr.storage,
                                    &rule.id,
                                    ai_reply_tag.starts_with("[AI]"),
                                    true,
                                );
                                let preview_in: String = g_text.chars().take(40).collect();
                                let note = if crm_summary.is_empty() {
                                    format!(
                                        "{ai_reply_tag}群聊命中「{}」· 提问：{}",
                                        rule.name, preview_in
                                    )
                                } else {
                                    format!(
                                        "{ai_reply_tag}群聊命中「{}」· 提问：{} · 联动：{}",
                                        rule.name, preview_in, crm_summary
                                    )
                                };
                                mgr.record_item(
                                    &task.id,
                                    &format!("ar:grp:{}:{}:{}", sess.account_id, gt.group_id, g_mid),
                                    item_seq,
                                    &sess.label,
                                    &target_label,
                                    "成功",
                                    &note,
                                );
                                mgr.append_log(&sess.phone, "群聊自动答疑", "成功", &note);
                                if rule.notify_on_hit {
                                    emit_alert_async(
                                        Arc::clone(&mgr.storage),
                                        "keyword_hit",
                                        format!("群聊命中自动答疑「{}」", rule.name),
                                        format!(
                                            "值守号：{}\n群组：{}\n提问人：{}\n问题：{}\n已自动答复：{}",
                                            sess.phone, gt.group_title, s_name, preview_in, rendered
                                        ),
                                    );
                                }
                            }
                            AutoReplySendOutcome::Err(err_msg) => {
                                let w = sess.last_seen_groups.entry(gkey).or_insert(prev_gid_mid);
                                if g_mid > *w {
                                    *w = g_mid;
                                }
                                item_seq = item_seq.saturating_add(1);
                                task.processed = task.processed.saturating_add(1);
                                task.total = task.total.max(task.processed);
                                task.failed = task.failed.saturating_add(1);
                                mgr.record_item(
                                    &task.id,
                                    &format!("ar:grp:{}:{}:{}", sess.account_id, gt.group_id, g_mid),
                                    item_seq,
                                    &sess.label,
                                    &target_label,
                                    "失败",
                                    &err_msg,
                                );
                                mgr.append_log(&sess.phone, "群聊自动答疑", "失败", &err_msg);
                                if let Some(fatal) = hit_fatal_reason {
                                    mgr.record_account_runtime_issue_from_note(&sess.account_id, &fatal);
                                    if let Some(l) = sess.lease.take() {
                                        l.invalidate().await;
                                    }
                                    sess.retired_reason = Some(fatal.clone());
                                    active_sessions = active_sessions.saturating_sub(1);
                                    standby_replacements_needed.push((
                                        sess.label.clone(),
                                        sess.group_peers.iter().map(|(gt, _)| gt.clone()).collect(),
                                    ));
                                    emit_alert_async(
                                        Arc::clone(&mgr.storage),
                                        "account_error",
                                        format!("自动回复账号异常隔离 ({})", sess.label),
                                        format!("群聊答疑时检测到账号受限或掉线：{fatal}"),
                                    );
                                    task.summary = format!(
                                        "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                                        active_sessions,
                                        task.succeeded,
                                        task.skipped,
                                        task.failed,
                                        rules.len()
                                    );
                                    mgr.save_task_snapshot(task);
                                    break 'group_loop;
                                }
                                if is_permanent_group_loss_note(&err_msg) {
                                    if is_topic_only_loss_note(&err_msg) {
                                        sess.group_peers.retain(|(g, _)| {
                                            !(g.group_id == gt.group_id
                                                && g.topic_id == gt.topic_id)
                                        });
                                    } else {
                                        sess.group_peers.retain(|(g, _)| g.group_id != gt.group_id);
                                        let _ = mgr.storage.record_engage_write_block(
                                            &sess.account_id,
                                            gt.group_id,
                                            &err_msg,
                                        );
                                    }
                                    mgr.append_log(
                                        &sess.phone,
                                        "群聊自动答疑",
                                        "跳过",
                                        &format!(
                                            "群「{}」禁言或无发言权限（{err_msg}），已移出本号群聊答疑监听列表{}",
                                            gt.group_title,
                                            if is_topic_only_loss_note(&err_msg) {
                                                ""
                                            } else {
                                                "并同步记入7日禁言账本"
                                            }
                                        ),
                                    );
                                    group_batch_completed = false;
                                    break;
                                }
                            }
                        }
                        task.summary = format!(
                            "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                            active_sessions,
                            task.succeeded,
                            task.skipped,
                            task.failed,
                            rules.len()
                        );
                        mgr.save_task_snapshot(task);
                    }
                    if group_batch_completed {
                        let w = sess.last_seen_groups.entry(gkey).or_insert(prev_gid_mid);
                        if max_mid > *w {
                            *w = max_mid;
                        }
                    }
                }
            }
        }

        // 7×24 热备池自动接管：若有监听账号因异常隔离且配置了热备标签池，立即拉起健康替补号无缝接入（并继承原号群答疑目标）
        if !standby_replacements_needed.is_empty() && !cfg.standby_tag.trim().is_empty() {
            let cur_settings = mgr.storage.get_settings().unwrap_or_default();
            for (dead_label, dead_groups) in standby_replacements_needed {
                if cancel.is_cancelled() {
                    break;
                }
                while let Some(standby_acc) =
                    super::pick_standby_account(&mgr.storage, &cfg.standby_tag, &used_account_ids)
                {
                    if cancel.is_cancelled() {
                        break;
                    }
                    used_account_ids.insert(standby_acc.id.clone());
                    let standby_label = standby_acc.display_label();
                    let mut rebound_groups: Vec<BroadcastTarget> = dead_groups
                        .iter()
                        .cloned()
                        .map(|mut gt| {
                            gt.account_id = standby_acc.id.clone();
                            gt.account_label = standby_label.clone();
                            // 清除旧号的 access_hash，迫使新号按自身已加群对话解析真实 PeerRef
                            gt.access_hash = None;
                            gt
                        })
                        .collect();
                    for gt in &cfg.group_targets {
                        if gt.account_id == standby_acc.id
                            && !rebound_groups
                                .iter()
                                .any(|x| x.group_id == gt.group_id && x.topic_id == gt.topic_id)
                        {
                            rebound_groups.push(gt.clone());
                        }
                    }
                    match open_auto_reply_session(
                        mgr,
                        &standby_acc,
                        &cur_settings,
                        &rebound_groups,
                        cancel,
                    )
                    .await
                    {
                        Ok(new_sess) => {
                            let new_label = new_sess.label.clone();
                            let new_phone = new_sess.phone.clone();
                            let inherited_groups = new_sess.group_peers.len();
                            sessions.push(new_sess);
                            active_sessions = active_sessions.saturating_add(1);
                            item_seq = item_seq.saturating_add(1);
                            let grp_suffix = if inherited_groups > 0 {
                                format!("（已同步接管 {inherited_groups} 个答疑群）")
                            } else {
                                String::new()
                            };
                            let note = format!(
                                "原号 {dead_label} 异常隔离，热备池「#{}」已自动拉起 {new_label} 接管监听{grp_suffix}",
                                cfg.standby_tag.trim()
                            );
                            mgr.record_item(
                                &task.id,
                                &format!("ar:failover:{}:{}", standby_acc.id, item_seq),
                                item_seq,
                                &new_label,
                                "热备自动接管",
                                "成功",
                                &note,
                            );
                            mgr.append_log(&new_phone, "自动回复热备切换", "成功", &note);
                            emit_alert_async(
                                Arc::clone(&mgr.storage),
                                "account_error",
                                format!("自动回复热备账号已接管 ({new_label})"),
                                note,
                            );
                            task.summary = format!(
                                "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                                active_sessions,
                                task.succeeded,
                                task.skipped,
                                task.failed,
                                rules.len()
                            );
                            mgr.save_task_snapshot(task);
                            break;
                        }
                        Err(err_str) => {
                            if cancel.is_cancelled() {
                                break;
                            }
                            mgr.record_account_runtime_issue_from_note(&standby_acc.id, &err_str);
                            mgr.append_log(
                                &standby_acc.phone,
                                "自动回复热备切换",
                                "失败",
                                &format!("热备号连接失败，继续顺延尝试下一健康备用号：{err_str}"),
                            );
                        }
                    }
                }
            }
        }

        // 在释放退役会话前保留最后一条退役原因，确保全部账号离线时任务终态与根因精准归类（如限流/失效/冻结）
        let last_retired_reason = sessions
            .iter()
            .rev()
            .find_map(|s| s.retired_reason.clone());
        // 释放已退役异常会话的内存（last_seen / photo_cache），避免 7×24 多次热备切换后常驻内存缓慢增长
        sessions.retain(|s| s.retired_reason.is_none() && s.lease.is_some());

        if cancel.is_cancelled() {
            break;
        }
        if active_sessions == 0 {
            let reason = last_retired_reason
                .unwrap_or_else(|| "全部自动回复监听账号均已断线".to_string());
            let stop_status = super::broadcast_tasks::classify_broadcast_stop_status(&reason);
            mgr.finish_worker(
                task,
                stop_status,
                &format!("全部自动回复监听账号已停用：{reason}"),
            );
            return;
        }

        let cont = sleep_with_countdown(poll_secs, cancel, |rem| {
            task.countdown = format!("监控私聊中 · {rem}s 后轮询");
            mgr.emit_task_countdown(task);
        })
        .await;
        task.countdown.clear();
        if !cont {
            break;
        }
    }

    let status = if cancel.is_cancelled() {
        "已停止"
    } else {
        "已完成"
    };
    let summary = format!(
        "自动回复已结束（{}）：共回复 {}，冷却跳过 {}，失败 {} · {}",
        status,
        task.succeeded,
        task.skipped,
        task.failed,
        now_str()
    );
    mgr.finish_worker(task, status, &summary);
}
