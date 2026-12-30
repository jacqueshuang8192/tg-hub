//! 私信触达类后台任务执行器（批量单发、多群发言者监控、关键词触发私信）。
//!
//! 采用生产者（读取号采集成员/监听群消息）与消费者（多发送号轮询池发信）异步解耦架构，
//! 通过共享 `Arc<Mutex<TaskRecord>>` 节流持久化任务统计，并依托全局防重账本避免重复触达。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use chrono::Local;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::models::{
    AccountRecord, DailyQuotaKind, DirectRecipient, LeadPoolEntry, TaskKind, TaskRecord,
};
use grammers_tl_types as tl;
use crate::scheduler::{is_within_active_window, seconds_until_window_start};
use crate::storage::now_str;
use crate::tasks::TaskManager;
use crate::telegram::broadcast_ops::{
    ResolvedForward, preload_content_images, resolve_forward_source,
};
use crate::telegram::direct_ops::{
    DirectSendOutcome, find_group_in_dialogs_with_cancel, resolve_recipient_peer, send_one_direct,
    should_precheck_watch_dedup, stream_group_members, watch_chat_authors,
};
use crate::telegram::group_ops::load_dialog_map;
use crate::telegram::history_ops::AccountSessionLease;
use crate::telegram::limiter::{pick_interval, seconds_until_next_midnight, sleep_with_countdown};

use super::DirectTaskConfig;
use super::broadcast_tasks::classify_broadcast_stop_status;

/// 单发私信投递前去重与黑名单门禁结论。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DirectSendGate {
    Allow,
    Skip(String),
}

/// 计算单发/监控任务的终态标签：
/// - 7×24 监控/关键词模式结束统一为 `已停止`；
/// - 有限批次/指定名单模式下，只要在通道自然耗尽前收到用户手动取消信号，即使当前 `processed == total`
///   （例如在条间间隔休眠期间点击停止），也必须标为 `已停止` 以允许后续断点续跑；
/// - 自然跑完时按是否存在明确失败项返回 `完成（有失败）` 或 `已完成`。
pub(crate) fn direct_task_final_status(
    is_watch: bool,
    user_cancelled: bool,
    failed: usize,
) -> &'static str {
    if is_watch || user_cancelled {
        "已停止"
    } else if failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    }
}

/// 多发送号池中某号因认证失效/冻结/PEER_FLOOD 等明确未发出的账号级故障被隔离时，
/// 若号池仍有健康或待冷却恢复的发送号且当前结果并非 `结果未知`（避免网络超时引发重复发送），
/// 返回 `true` 指示由下一健康号立即接力重试当前收件人，防止漏掉该线索。
pub(crate) fn should_retry_direct_recipient_on_sender_failover(
    item_state: &str,
    remaining_recoverable: usize,
) -> bool {
    item_state != "结果未知" && remaining_recoverable > 0
}

/// 只读前置门禁（兼容 4 参入口，默认拦截 `replied` 客户）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn precheck_direct_send_gate(
    storage: &crate::storage::Storage,
    user_id: i64,
    use_ledger: bool,
    followup_mode: bool,
) -> crate::error::AppResult<DirectSendGate> {
    precheck_direct_send_gate_with_options(storage, user_id, use_ledger, followup_mode, false)
}

/// 只读前置门禁：在选发送号、条间休眠与调用 `ResolveUsername` RPC 之前快速判定是否必然跳过
/// （命中全局黑名单、防重账本已存在、或追单模式下客户已转化/已忽略，以及未启用 `followup_include_replied` 时的已回复客户），
/// 避免对已跳过目标白等几十秒并白耗限流配额。
/// 注意：实际发送前仍保留原子 `evaluate_direct_send_gate_with_options`（`dedup_reserve`）防并发竞态。
pub(crate) fn precheck_direct_send_gate_with_options(
    storage: &crate::storage::Storage,
    user_id: i64,
    use_ledger: bool,
    followup_mode: bool,
    followup_include_replied: bool,
) -> crate::error::AppResult<DirectSendGate> {
    if followup_mode {
        if storage.dedup_is_blacklisted(user_id)? {
            return Ok(DirectSendGate::Skip("位于全局黑名单，追单已拦截".to_string()));
        }
        if let Ok(Some(lead)) = storage.get_lead_by_user_id(user_id) {
            let blocked_stage = if followup_include_replied {
                matches!(lead.status.as_str(), "converted" | "ignored")
            } else {
                matches!(lead.status.as_str(), "replied" | "converted" | "ignored")
            };
            if blocked_stage {
                return Ok(DirectSendGate::Skip(format!(
                    "CRM 状态为「{}」，二次追单自动跳过以免打扰",
                    lead.status
                )));
            }
        }
        return Ok(DirectSendGate::Allow);
    }
    if use_ledger {
        if storage.dedup_contains(user_id)? {
            return Ok(DirectSendGate::Skip(
                "全局防重账本或黑名单显示已触达/已屏蔽".to_string(),
            ));
        }
        return Ok(DirectSendGate::Allow);
    }
    if storage.dedup_is_blacklisted(user_id)? {
        return Ok(DirectSendGate::Skip("位于全局黑名单，已强制拦截发送".to_string()));
    }
    Ok(DirectSendGate::Allow)
}

/// 判定某次单发结果是否应当释放本次 `dedup_reserve` 写入的 `pending` 占位：
/// - `Sent` 已成功送达（应转 `sent`，不释放）；
/// - `StopWithReason("结果未知", _)` 属不确定网络中断（必须保留 `pending` 防重复发送）；
/// - 其余明确未送达结局（含 `FailedContinue` 明确 RPC 拒收、`Stopped`、`Skipped`、`FloodCooldown` 等）一律释放 `pending`，
///   避免无效/待确认计数虚高并防止被误锁死。
pub(crate) fn should_release_dedup_on_direct_outcome(outcome: &DirectSendOutcome) -> bool {
    match outcome {
        DirectSendOutcome::Sent(_) => false,
        DirectSendOutcome::StopWithReason(st, _) => st != "结果未知",
        DirectSendOutcome::Stopped
        | DirectSendOutcome::Skipped(_)
        | DirectSendOutcome::FailedContinue(_)
        | DirectSendOutcome::FloodCooldown { .. } => true,
    }
}

/// 统一执行私信投递前的黑名单 / 全局防重账本 / 二次追单 CRM 状态门禁（兼容 5 参入口，默认拦截 `replied` 客户）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn evaluate_direct_send_gate(
    storage: &crate::storage::Storage,
    user_id: i64,
    sender_uid: i64,
    use_ledger: bool,
    followup_mode: bool,
) -> crate::error::AppResult<DirectSendGate> {
    evaluate_direct_send_gate_with_options(
        storage,
        user_id,
        sender_uid,
        use_ledger,
        followup_mode,
        false,
    )
}

/// 统一执行私信投递前的黑名单 / 全局防重账本 / 二次追单 CRM 状态门禁：
/// - 无论 `use_ledger` 是否开启，全局黑名单始终最高优先级强制拦截，绝不向已拉黑目标发信；
/// - `followup_mode == true` 时放行历史已触达沉默线索（开启 `followup_include_replied` 时亦放行 `replied` 沉默升温客），始终拦截黑名单与 `converted`/`ignored`；
/// - `followup_mode == false && use_ledger == true` 时走原子 `dedup_reserve`（同时防重与防黑名单）。
pub(crate) fn evaluate_direct_send_gate_with_options(
    storage: &crate::storage::Storage,
    user_id: i64,
    sender_uid: i64,
    use_ledger: bool,
    followup_mode: bool,
    followup_include_replied: bool,
) -> crate::error::AppResult<DirectSendGate> {
    if followup_mode {
        if storage.dedup_is_blacklisted(user_id)? {
            return Ok(DirectSendGate::Skip("位于全局黑名单，追单已拦截".to_string()));
        }
        if let Ok(Some(lead)) = storage.get_lead_by_user_id(user_id) {
            let blocked_stage = if followup_include_replied {
                matches!(lead.status.as_str(), "converted" | "ignored")
            } else {
                matches!(lead.status.as_str(), "replied" | "converted" | "ignored")
            };
            if blocked_stage {
                return Ok(DirectSendGate::Skip(format!(
                    "CRM 状态为「{}」，二次追单自动跳过以免打扰",
                    lead.status
                )));
            }
        }
        return Ok(DirectSendGate::Allow);
    }
    if use_ledger {
        return if storage.dedup_reserve(user_id, sender_uid)? {
            Ok(DirectSendGate::Allow)
        } else {
            Ok(DirectSendGate::Skip(
                "全局防重账本或黑名单显示已触达/已屏蔽".to_string(),
            ))
        };
    }
    // 即使手动关闭已发防重账本，仍强制拦截全局黑名单用户（防止误触已拉黑的管理员/投诉客户）
    if storage.dedup_is_blacklisted(user_id)? {
        return Ok(DirectSendGate::Skip("位于全局黑名单，已强制拦截发送".to_string()));
    }
    Ok(DirectSendGate::Allow)
}

/// 判定目标用户 ID 是否属于本任务自身号池（读取账号或发送账号池中任一已知账号），
/// 避免多发送号轮询监听群聊时我方矩阵账号互相私信（自发自收）。
pub(crate) fn is_own_direct_pool_uid(
    user_id: i64,
    reader_uid: i64,
    pool_uids: &[i64],
) -> bool {
    if user_id <= 0 {
        return false;
    }
    (reader_uid > 0 && user_id == reader_uid)
        || pool_uids.iter().any(|&uid| uid > 0 && uid == user_id)
}

/// 根据线索当前 `follow_up_count`（本次发送前已追次数：0 表示第 1 次追单，1 表示第 2 次追单……）
/// 从多步递进追单话术列表 `step_texts` 中选择对应阶段文案。
/// 若当前阶段留空，依次向下回退至最近一个非空阶段；若全部为空则返回 `None` 交由主文案/轮播池兜底。
pub(crate) fn select_followup_step_text<'a>(
    step_texts: &'a [String],
    follow_up_count: u32,
) -> Option<(usize, &'a str)> {
    if step_texts.is_empty() {
        return None;
    }
    let target_idx = (follow_up_count as usize).min(step_texts.len() - 1);
    for idx in (0..=target_idx).rev() {
        let trimmed = step_texts[idx].trim();
        if !trimmed.is_empty() {
            return Some((idx + 1, trimmed));
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectRecipientFailureKind {
    Deactivated,
    PrivacyOrPaidDm,
    BlockedByUser,
}

/// 识别确定性私信收件人拒收类型（账号注销 / 隐私与付费私信墙 / 被单号拉黑），供 CRM 自动回写与避免后续追单白烧配额。
pub(crate) fn classify_direct_recipient_crm_failure(note: &str) -> Option<DirectRecipientFailureKind> {
    let up = note.to_ascii_uppercase();
    if up.contains("INPUT_USER_DEACTIVATED") || note.contains("对方账号已注销") {
        return Some(DirectRecipientFailureKind::Deactivated);
    }
    if up.contains("ALLOW_PAYMENT_REQUIRED")
        || up.contains("PRIVACY_PREMIUM_REQUIRED")
        || up.contains("USER_PRIVACY_RESTRICTED")
        || note.contains("付费消息限制")
        || note.contains("仅允许 Telegram Premium")
        || note.contains("对方隐私设置限制")
    {
        return Some(DirectRecipientFailureKind::PrivacyOrPaidDm);
    }
    if up.contains("USER_IS_BLOCKED") || note.contains("对方已屏蔽当前账号") {
        return Some(DirectRecipientFailureKind::BlockedByUser);
    }
    None
}

/// 将单发/追单命中的确定性收件人拒收结果回写到 CRM 线索池与全渠道跟进轨迹：
/// - 若目标在 CRM 线索池中，记录 `direct_failed` 轨迹事件；
/// - 针对「账号已注销」或「隐私/Telegram Stars 付费私信墙」，仅当线索仍处于 `new` / `contacted` 阶段时自动归档为 `ignored`，
///   阻止每日自动追单重复浪费日配额，且绝不降级 `replied` / `converted` 高价值客户；
/// - 针对「对方屏蔽当前号」仅记入轨迹不自动归档（可能仅屏蔽了单个发送号）。
pub(crate) fn apply_direct_failure_crm_feedback(
    storage: &crate::storage::Storage,
    user_id: i64,
    note: &str,
    task_name: &str,
    sender_label: &str,
) -> Option<&'static str> {
    if user_id <= 0 {
        return None;
    }
    let kind = classify_direct_recipient_crm_failure(note)?;
    let mut lead = storage.get_lead_by_user_id(user_id).ok().flatten()?;
    let (title, archive_tag) = match kind {
        DirectRecipientFailureKind::Deactivated => {
            ("私信失败：对方账号已注销", Some("[自动归档] 对方账号已注销"))
        }
        DirectRecipientFailureKind::PrivacyOrPaidDm => (
            "私信失败：对方开启隐私/付费私信限制",
            Some("[自动归档] 隐私/付费私信墙拦截"),
        ),
        DirectRecipientFailureKind::BlockedByUser => ("私信失败：对方已屏蔽该发送号", None),
    };
    let mut archived = false;
    if let Some(tag_note) = archive_tag {
        if matches!(lead.status.as_str(), "new" | "contacted") {
            lead.status = "ignored".to_string();
            if !lead.note.contains(tag_note) {
                lead.note = if lead.note.trim().is_empty() {
                    tag_note.to_string()
                } else {
                    format!("{} · {tag_note}", lead.note.trim())
                };
            }
            lead.updated_at = now_str();
            if storage.upsert_leads(&[lead]).is_ok() {
                archived = true;
            }
        }
    }
    let detail = if archived {
        format!("任务「{task_name}」· {note}（已自动归档为忽略，避免后续定时追单重复消耗配额）")
    } else {
        format!("任务「{task_name}」· {note}")
    };
    let _ = storage.append_lead_timeline_event(
        user_id,
        "direct_failed",
        title,
        &detail,
        sender_label,
    );
    if archived {
        Some("已同步归档 CRM 不可达线索")
    } else {
        Some("已记录至 CRM 跟进轨迹")
    }
}

fn lock_or_recover<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) use crate::telegram::direct_ops::BoundedSeenSet;

/// 当发送池中某账号发生永久故障/掉线/受限时，若配置了热备标签池，自动拉起一个健康备用号加入 `sender_pool`。
#[allow(clippy::too_many_arguments)]
fn try_recruit_standby_sender(
    mgr: &TaskManager,
    standby_tag: &str,
    used_sender_ids: &mut HashSet<String>,
    sender_pool: &mut Vec<SenderPoolEntry>,
    cur_day: &str,
    dead_sender_label: &str,
    stage: &str,
    send_alert: bool,
) -> bool {
    if standby_tag.trim().is_empty() {
        return false;
    }
    let Some(standby_acc) =
        super::pick_standby_account(&mgr.storage, standby_tag, used_sender_ids)
    else {
        return false;
    };
    used_sender_ids.insert(standby_acc.id.clone());
    let standby_label = standby_acc.display_label();
    let standby_phone = standby_acc.phone.clone();
    let standby_sent = mgr
        .storage
        .get_daily_quotas_for_day(cur_day)
        .ok()
        .and_then(|m| m.get(&standby_acc.id).map(|q| q.direct_sent))
        .unwrap_or(0);
    sender_pool.push(SenderPoolEntry {
        account: standby_acc,
        same_as_reader: false,
        lease: None,
        client: None,
        uid: 0,
        forward_src: None,
        photo_cache: HashMap::new(),
        sent_today: standby_sent,
        sent_day: cur_day.to_string(),
        retire_state: SenderRetireState::Active,
    });
    let fo_note = format!(
        "原发送号 {dead_sender_label} {stage}异常隔离，热备池「#{}」已自动顶替加入 {standby_label}",
        standby_tag.trim()
    );
    mgr.append_log(&standby_phone, "单发号池热备切换", "成功", &fo_note);
    if send_alert {
        mgr.notify_alert(
            "account_error",
            format!("私信发送池热备已顶替 ({standby_label})"),
            fo_note,
        );
    }
    true
}

/// 从 `DirectList` 已落盘任务明细中提取所有已跳过（`skip_keys` 命中 `user:*`）的目标 `@username` 小写集合：
/// 断点恢复或「仅重跑失败项」时，生产者在调用 `resolve_username` RPC 之前即可直接跳过已触达/已处理的用户名，
/// 彻底消除数百次冗余 `ResolveUsername` 请求及其引发的 FloodWait 风险。
pub(crate) fn extract_skipped_direct_list_usernames(
    items: &[crate::models::TaskItemRecord],
    skip_keys: &HashSet<String>,
) -> HashSet<String> {
    let mut out = HashSet::new();
    if skip_keys.is_empty() {
        return out;
    }
    for it in items {
        if !it.item_key.starts_with("user:") || !skip_keys.contains(&it.item_key) {
            continue;
        }
        let trimmed = it.target_label.trim();
        if let Some(inner) = trimmed.strip_suffix(')') {
            if let Some(pos) = inner.rfind("(@") {
                let uname = &inner[pos + 2..];
                if !uname.is_empty()
                    && uname
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    out.insert(uname.to_ascii_lowercase());
                }
            }
        }
    }
    out
}

/// 规范化批量指定名单中的单行目标（剥离 BOM/零宽字符、常见列表序号/项目符号、括号包裹、`tg://resolve?domain=`、大小写不敏感 `t.me`/`telegram.me`/`telegram.dog`/`www.` 与 `@` 前缀）。
pub(crate) fn parse_direct_list_target(raw: &str) -> Option<String> {
    let mut s = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'
            )
        })
        .trim();
    if s.is_empty() {
        return None;
    }
    // 剥离常见项目符号（`- `, `* `, `• `）或数字序号前缀（`1. `, `2) `, `3、`, `4：`）
    loop {
        let before = s;
        if let Some(rest) = s
            .strip_prefix("- ")
            .or_else(|| s.strip_prefix("* "))
            .or_else(|| s.strip_prefix("• "))
            .or_else(|| s.strip_prefix("· "))
        {
            s = rest.trim_start();
        } else {
            let digits_end = s
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digits_end > 0 && digits_end < s.len() {
                let after_digits = &s[digits_end..];
                if let Some(rest) = after_digits
                    .strip_prefix('.')
                    .or_else(|| after_digits.strip_prefix(')'))
                    .or_else(|| after_digits.strip_prefix('、'))
                    .or_else(|| after_digits.strip_prefix('）'))
                    .or_else(|| after_digits.strip_prefix(':'))
                    .or_else(|| after_digits.strip_prefix('：'))
                {
                    if !rest.trim().is_empty() {
                        s = rest.trim_start();
                    }
                }
            }
        }
        if s == before {
            break;
        }
    }
    // 剥离包裹引号/括号（如 `(@alice)`、`（@alice）`、`"@alice"`、`<'https://t.me/alice'>`）
    s = s
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '（' | '）' | '[' | ']' | '<' | '>' | '《' | '》'
            )
        })
        .trim();
    if s.is_empty() {
        return None;
    }
    fn strip_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
        let head = input.get(..prefix.len())?;
        if head.eq_ignore_ascii_case(prefix) {
            Some(&input[prefix.len()..])
        } else {
            None
        }
    }
    // 支持筛号结果一键交接的带 access_hash 令牌：`uid:<uid>:ah:<access_hash>[:acc:<acc_id>]`
    if strip_ci(s, "uid:").is_some() {
        if let Some(super::phone_resolve_tasks::InviteTargetKind::UserId {
            uid,
            access_hash,
            preferred_account_id,
        }) = super::phone_resolve_tasks::parse_invite_target_entry(s)
        {
            return Some(super::phone_resolve_tasks::serialize_invite_target_entry(
                &super::phone_resolve_tasks::InviteTargetKind::UserId {
                    uid,
                    access_hash,
                    preferred_account_id,
                },
            ));
        }
    }
    // 支持独立国际手机号（`+8613800138000` / `tel:+86...` / `phone:+86...`），严格排除 `t.me/+InviteHash` 等链接
    if !s.contains("://")
        && (s.starts_with('+') || strip_ci(s, "tel:").is_some() || strip_ci(s, "phone:").is_some())
    {
        if let Ok(e164) =
            super::phone_resolve_tasks::normalize_e164_phone_with_default_cc(s, "")
        {
            return Some(e164);
        }
        return None;
    }
    // 支持 `tg://resolve?domain=alice` 深链
    if let Some(rest) = strip_ci(s, "tg://resolve") {
        let query = rest.trim_start_matches('/').trim_start_matches('?');
        for pair in query.split('&') {
            if let Some(val) = strip_ci(pair.trim(), "domain=") {
                let dom = val
                    .trim_start_matches('@')
                    .split(['/', '?', '#', ',', ' ', '\t', ')', '）', '>', '"', '\''])
                    .next()
                    .unwrap_or("")
                    .trim();
                return if dom.is_empty() {
                    None
                } else {
                    Some(dom.to_string())
                };
            }
        }
        return None;
    }
    let had_scheme = s.contains("://");
    if had_scheme {
        let Some(rest) = strip_ci(s, "https://").or_else(|| strip_ci(s, "http://")) else {
            return None;
        };
        s = rest;
    }
    if let Some(rest) = strip_ci(s, "www.") {
        s = rest;
    }
    let mut matched_tg_domain = false;
    for dom in ["t.me/", "telegram.me/", "telegram.dog/"] {
        if let Some(rest) = strip_ci(s, dom) {
            s = rest;
            matched_tg_domain = true;
            if let Some(after_s) = strip_ci(s, "s/") {
                s = after_s;
            }
            break;
        }
    }
    if !matched_tg_domain {
        let host_part = s.split(['/', '?', '#']).next().unwrap_or("");
        let host_lower = host_part.to_ascii_lowercase();
        let sub_len = host_lower
            .strip_suffix(".t.me")
            .or_else(|| host_lower.strip_suffix(".telegram.me"))
            .or_else(|| host_lower.strip_suffix(".telegram.dog"))
            .filter(|sub| !sub.is_empty() && !sub.contains('.') && !sub.eq_ignore_ascii_case("www"))
            .map(str::len);
        if let Some(n) = sub_len {
            s = &host_part[..n];
            matched_tg_domain = true;
        }
    }
    if had_scheme && !matched_tg_domain {
        return None;
    }
    s = s.trim_start_matches('@');
    let token = s
        .split(['/', '?', '#', ',', '，', ';', '；', ' ', '\t', ')', '）', '>', '"', '\''])
        .next()
        .unwrap_or("")
        .trim();
    if token.is_empty()
        || token.starts_with('+')
        || super::is_telegram_reserved_path_segment(token)
        || (matched_tg_domain && matches!(token.to_ascii_lowercase().as_str(), "c" | "s"))
    {
        None
    } else {
        Some(token.to_string())
    }
}

/// 解析 `parse_direct_list_target` 返回的纯正整数 UID 或 `uid:<uid>:ah:<access_hash>[:acc:...]` 令牌。
pub(crate) fn parse_direct_list_uid_token(token: &str) -> Option<(i64, Option<i64>)> {
    if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(uid) = token.parse::<i64>() {
            return (uid > 0).then_some((uid, None));
        }
    }
    if token.len() > 4 && token[..4].eq_ignore_ascii_case("uid:") {
        if let Some(super::phone_resolve_tasks::InviteTargetKind::UserId {
            uid, access_hash, ..
        }) = super::phone_resolve_tasks::parse_invite_target_entry(token)
        {
            return (uid > 0).then_some((uid, access_hash));
        }
    }
    None
}

// ---------- 9. Direct Messages (Batch Members / Multi-Group Chat Watch / Keyword Watch / Sender Pool) ----------

/// 发送号池中单个发送账号的运行健康状态。
#[derive(Debug, Clone)]
enum SenderRetireState {
    Active,
    /// 已达当日私信配额上限（7×24 监控模式次日 00:00 自动重置恢复）
    DailyCapReached(String),
    /// 遇到长时 `FloodWait`，到达 `until` 后自动重回发送池
    FloodCooldown { until: Instant, note: String },
    /// 账号掉线、封禁、触发 `PEER_FLOOD` 或冻结等不可恢复故障
    PermanentFailure(String),
}

impl SenderRetireState {
    fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }

    fn is_permanent_failure(&self) -> bool {
        matches!(self, Self::PermanentFailure(_))
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Self::Active => None,
            Self::DailyCapReached(s)
            | Self::FloodCooldown { note: s, .. }
            | Self::PermanentFailure(s) => Some(s.as_str()),
        }
    }
}

/// 发送账号轮询池中的单账号运行状态（含懒连接共享租约、今日已发计数、图片复用缓存与健康状态）。
struct SenderPoolEntry {
    account: AccountRecord,
    same_as_reader: bool,
    lease: Option<AccountSessionLease>,
    client: Option<grammers_client::Client>,
    uid: i64,
    forward_src: Option<ResolvedForward>,
    photo_cache: HashMap<usize, grammers_client::media::Media>,
    sent_today: usize,
    sent_day: String,
    retire_state: SenderRetireState,
}

/// 若私信任务配置了活跃发送窗口，在静默时段内自动休眠等待并实时推送倒计时。
async fn wait_direct_active_window(
    active_start: Option<&str>,
    active_end: Option<&str>,
    cancel: &CancellationToken,
    mgr: &TaskManager,
    task_lock: &StdMutex<TaskRecord>,
) -> bool {
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let now_time = Local::now().time();
        if is_within_active_window(active_start, active_end, now_time) {
            return true;
        }
        let start_label = active_start.unwrap_or("09:00").trim();
        let rem_secs = seconds_until_window_start(start_label, now_time);
        let mins = (rem_secs + 59) / 60;
        {
            let mut t = lock_or_recover(task_lock);
            t.countdown = format!("静默休眠 · 等待 {start_label} 恢复私信（约 {mins} 分钟）");
            mgr.emit_task_countdown(&t);
        }
        let step = Duration::from_secs(rem_secs.min(15));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return false,
            _ = tokio::time::sleep(step) => {}
        }
    }
}

/// 执行批量单发 / 多群发言监控 / 关键词触发私信任务（生产者-消费者管线 + 全局防重账本）。
pub(crate) async fn run_direct(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: DirectTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    let preloaded_images = if cfg.capture_only {
        Vec::new()
    } else {
        let preload_opt = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = preload_content_images(&mgr.uploads_dir, &cfg.content) => Some(r),
        };
        match preload_opt {
            None => {
                mgr.finish_worker(task, "已停止", "任务已手动停止");
                return;
            }
            Some(Ok(imgs)) => imgs,
            Some(Err(e)) => {
                mgr.finish_worker(task, "异常结束", &e.to_string());
                return;
            }
        }
    };
    let mut text_pool: Vec<String> = Vec::new();
    if !cfg.content.text.trim().is_empty() {
        text_pool.push(cfg.content.text.clone());
    }
    for alt in &cfg.alt_texts {
        if !alt.trim().is_empty() {
            text_pool.push(alt.clone());
        }
    }

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let Some(reader_acc) = mgr.storage.get_account(&cfg.reader_account_id).ok().flatten() else {
        mgr.finish_worker(task, "异常结束", "读取账号不存在或已移除");
        return;
    };

    // Build sender account pool (multi-account pool OR fallback single sender_account_id)
    let mut raw_sender_ids: Vec<String> = cfg
        .sender_account_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_sender_ids.is_empty() {
        if cfg.sender_account_id.trim().is_empty() {
            raw_sender_ids.push(cfg.reader_account_id.clone());
        } else {
            raw_sender_ids.push(cfg.sender_account_id.clone());
        }
    }
    let mut unique_sender_ids = Vec::new();
    let mut seen_sids = HashSet::new();
    for sid in raw_sender_ids {
        if seen_sids.insert(sid.clone()) {
            unique_sender_ids.push(sid);
        }
    }

    // Connect reader via unified shared session pool (prevents AUTH_KEY_DUPLICATED across tasks/inbox)
    let reader_lease_opt = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        r = mgr.acquire_account_session(&reader_acc, &settings) => Some(r),
    };
    let reader_lease = match reader_lease_opt {
        None => {
            mgr.finish_worker(task, "已停止", "任务已手动停止");
            return;
        }
        Some(Ok(l)) => l,
        Some(Err(e)) => {
            if cancel.is_cancelled() {
                mgr.finish_worker(task, "已停止", "任务已手动停止");
                return;
            }
            let err_str = e.to_string();
            mgr.record_account_runtime_issue_from_note(&reader_acc.id, &err_str);
            let st = classify_broadcast_stop_status(&err_str);
            mgr.finish_worker(task, st, &format!("读取账号连接/鉴权失败: {err_str}"));
            return;
        }
    };
    let reader_client = reader_lease.client().clone();
    let reader_me_opt = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        r = tokio::time::timeout(
            Duration::from_secs(20),
            reader_client.get_me(),
        ) => Some(r),
    };
    let reader_me = match reader_me_opt {
        None => {
            mgr.finish_worker(task, "已停止", "任务已手动停止");
            return;
        }
        Some(Ok(Ok(u))) => u,
        Some(Ok(Err(e))) => {
            if cancel.is_cancelled() {
                mgr.finish_worker(task, "已停止", "任务已手动停止");
                return;
            }
            let msg = crate::error::safe_invocation_error(&e);
            mgr.record_account_runtime_issue_from_note(&reader_acc.id, &msg);
            if crate::error::is_auth_invalid_error(&e) || crate::error::is_account_frozen_error(&e)
            {
                reader_lease.invalidate().await;
            }
            let st = classify_broadcast_stop_status(&msg);
            mgr.finish_worker(task, st, &format!("读取账号信息失败: {msg}"));
            return;
        }
        Some(Err(_)) => {
            mgr.finish_worker(task, "连接异常停止", "读取账号信息超时（20s）");
            return;
        }
    };
    let reader_uid = reader_me.id().bare_id().unwrap_or(0);

    // 从独立持久化每日配额表读取今日已发私信计数，彻底不受操作日志清空或 5 万条自动裁剪影响
    let today_ymd = Local::now().format("%Y-%m-%d").to_string();
    let today_quotas = mgr
        .storage
        .get_daily_quotas_for_day(&today_ymd)
        .unwrap_or_default();

    // Initialize sender pool entries
    let mut sender_pool: Vec<SenderPoolEntry> = Vec::new();
    let mut used_sender_ids: HashSet<String> = HashSet::new();
    for sid in unique_sender_ids {
        let same = sid == cfg.reader_account_id;
        let Some(acc) = (if same {
            Some(reader_acc.clone())
        } else {
            mgr.storage.get_account(&sid).ok().flatten()
        }) else {
            continue;
        };
        used_sender_ids.insert(acc.id.clone());
        let initial_sent = today_quotas
            .get(&acc.id)
            .map(|q| q.direct_sent)
            .unwrap_or(0);
        sender_pool.push(SenderPoolEntry {
            account: acc,
            same_as_reader: same,
            lease: None,
            client: if same {
                Some(reader_client.clone())
            } else {
                None
            },
            uid: if same { reader_uid } else { 0 },
            forward_src: None,
            photo_cache: HashMap::new(),
            sent_today: initial_sent,
            sent_day: today_ymd.clone(),
            retire_state: SenderRetireState::Active,
        });
    }
    if sender_pool.is_empty() {
        mgr.finish_worker(task, "异常结束", "发送账号均不存在或已移除");
        return;
    }

    let is_custom_list = task.kind == TaskKind::DirectList;
    let is_watch = cfg.watch_options.is_some();

    let mut resolved_groups = Vec::new();
    if !is_custom_list {
        // Locate all target groups on reader client (primary + extra_groups)
        let mut group_specs: Vec<(i64, String)> = vec![(cfg.group_id, cfg.group_title.clone())];
        let mut seen_gids: HashSet<i64> = HashSet::from([cfg.group_id]);
        for (gid, gtitle) in &cfg.extra_groups {
            if seen_gids.insert(*gid) {
                group_specs.push((*gid, gtitle.clone()));
            }
        }

        // 一次性拉取读取号全部对话并复用于所有目标群校验，避免多群监控/关键词启动时重复 N 次 GetDialogs 触发限流
        let reader_dialogs = match load_dialog_map(&reader_client, cancel).await {
            Ok(d) => d,
            Err(e) => {
                if cancel.is_cancelled() {
                    mgr.finish_worker(task, "已停止", "任务已手动停止");
                    return;
                }
                let err_str = e.to_string();
                let issue = crate::tasks::classify_runtime_issue_from_note(&err_str);
                if let Some(iss) = issue {
                    mgr.record_account_runtime_issue(&reader_acc.id, iss, &err_str);
                    if matches!(
                        iss,
                        crate::tasks::AccountRuntimeIssue::AuthInvalid
                            | crate::tasks::AccountRuntimeIssue::Frozen
                    ) {
                        reader_lease.invalidate().await;
                    }
                }
                let st = classify_broadcast_stop_status(&err_str);
                mgr.finish_worker(task, st, &err_str);
                return;
            }
        };

        for (gid, gtitle) in &group_specs {
            if cancel.is_cancelled() {
                mgr.finish_worker(task, "已停止", "任务已手动停止");
                return;
            }
            match find_group_in_dialogs_with_cancel(
                &reader_client,
                &reader_dialogs,
                *gid,
                !is_watch,
                Some(cancel),
            )
            .await
            {
                Ok((info, peer)) => {
                    let eff_title = if info.title.trim().is_empty() {
                        gtitle.clone()
                    } else {
                        info.title
                    };
                    resolved_groups.push((*gid, eff_title, peer));
                }
                Err(e) => {
                    if cancel.is_cancelled() {
                        mgr.finish_worker(task, "已停止", "任务已手动停止");
                        return;
                    }
                    let err_str = e.to_string();
                    let issue = crate::tasks::classify_runtime_issue_from_note(&err_str);
                    if let Some(iss) = issue {
                        mgr.record_account_runtime_issue(&reader_acc.id, iss, &err_str);
                        if matches!(
                            iss,
                            crate::tasks::AccountRuntimeIssue::AuthInvalid
                                | crate::tasks::AccountRuntimeIssue::Frozen
                        ) {
                            reader_lease.invalidate().await;
                            let st = classify_broadcast_stop_status(&err_str);
                            mgr.finish_worker(task, st, &err_str);
                            return;
                        }
                    }
                    if resolved_groups.is_empty() && group_specs.len() == 1 {
                        mgr.finish_worker(task, "失败停止", &err_str);
                        return;
                    }
                }
            }
        }
        if cancel.is_cancelled() {
            mgr.finish_worker(task, "已停止", "任务已手动停止");
            return;
        }
        if resolved_groups.is_empty() {
            mgr.finish_worker(task, "失败停止", "所选群组均不可读取");
            return;
        }
    }

    let (tx, mut rx) = mpsc::channel::<DirectRecipient>(1024);
    let prod_cancel = cancel.child_token();

    // Collect own UIDs (reader + already-known senders)
    let mut own_ids = HashSet::new();
    if reader_uid > 0 {
        own_ids.insert(reader_uid);
    }

    // Shared task state between producer(s) and consumer to prevent read-modify-write overwrite races
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    // 使用 Option<Instant> 替代 `Instant::now() - 10s`，避免刚开机不满 10 秒的容器/主机出现下溢 Panic
    let last_stats_persist = Arc::new(StdMutex::new(None::<std::time::Instant>));

    // Spawn producer task(s) (custom target list OR multi-group watch OR single-group member streaming)
    let mut producer_handles = Vec::new();
    let agg_stats = Arc::new(StdMutex::new(HashMap::<i64, crate::telegram::direct_ops::ReadProgress>::new()));

    if is_custom_list {
        let mgr_prod = Arc::clone(mgr);
        let task_lock_prod = Arc::clone(&task_lock);
        let task_id_prod = task.id.clone();
        let reader_acc_id_prod = reader_acc.id.clone();
        let reader_label_prod = reader_acc.display_label();
        let reader_client_clone = reader_client.clone();
        let targets_list = cfg.custom_targets.clone();
        let skip_keys_prod = skip_keys.clone();
        let skipped_usernames_prod = if skip_keys.is_empty() {
            HashSet::new()
        } else {
            mgr.storage
                .list_task_items(&task.id)
                .map(|items| extract_skipped_direct_list_usernames(&items, skip_keys))
                .unwrap_or_default()
        };
        let tx_clone = tx.clone();
        let p_cancel = prod_cancel.clone();
        producer_handles.push(tokio::spawn(async move {
            let mut prog = crate::telegram::direct_ops::ReadProgress {
                phase: "解析指定名单".into(),
                ..Default::default()
            };
            let mut seen_uid = HashSet::new();
            let mut resolve_calls = 0usize;
            for (list_idx, raw) in targets_list.into_iter().enumerate() {
                if p_cancel.is_cancelled() {
                    break;
                }
                if raw.trim().is_empty() {
                    continue;
                }
                prog.scanned += 1;
                let Some(token_owned) = parse_direct_list_target(&raw) else {
                    prog.filtered += 1;
                    continue;
                };
                let token = token_owned.as_str();
                if let Some((uid, access_hash)) = parse_direct_list_uid_token(token) {
                    if uid <= 0 || uid == reader_uid || !seen_uid.insert(uid) {
                        prog.duplicate += 1;
                        continue;
                    }
                    if skip_keys_prod.contains(&format!("user:{uid}")) {
                        prog.duplicate += 1;
                        continue;
                    }
                    let rec = DirectRecipient {
                        user_id: uid,
                        access_hash,
                        name: format!("用户 {uid}"),
                        username: String::new(),
                        min: false,
                        source_group_title: String::new(),
                        matched_keyword: String::new(),
                    };
                    let sent = tokio::select! {
                        biased;
                        _ = p_cancel.cancelled() => false,
                        res = tx_clone.send(rec) => res.is_ok(),
                    };
                    if !sent {
                        break;
                    }
                } else if token.starts_with('+') {
                    let item_key = format!("list_phone:{list_idx}:{token}");
                    if skip_keys_prod.contains(&item_key) {
                        prog.duplicate += 1;
                        continue;
                    }
                    if resolve_calls > 0 {
                        tokio::select! {
                            biased;
                            _ = p_cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                        }
                    }
                    resolve_calls += 1;
                    let phone_no_plus = token.trim_start_matches('+').to_string();
                    // 优先零写入直查 contacts.resolvePhone，失败时回退单条 contacts.importContacts 并立刻清理临时联系人
                    let resolve_req = tl::functions::contacts::ResolvePhone {
                        phone: phone_no_plus,
                    };
                    let mut resolved_user: Option<tl::types::User> = None;
                    let direct_res = tokio::select! {
                        biased;
                        _ = p_cancel.cancelled() => None,
                        r = tokio::time::timeout(
                            Duration::from_secs(15),
                            reader_client_clone.invoke(&resolve_req),
                        ) => Some(r),
                    };
                    let Some(direct_res) = direct_res else {
                        break;
                    };
                    if let Ok(Ok(tl::enums::contacts::ResolvedPeer::Peer(rp))) = direct_res {
                        for u in rp.users {
                            if let tl::enums::User::User(tu) = u {
                                if !tu.is_self {
                                    resolved_user = Some(tu);
                                    break;
                                }
                            }
                        }
                    }
                    if resolved_user.is_none() {
                        let imp_req = tl::functions::contacts::ImportContacts {
                            contacts: vec![tl::enums::InputContact::InputPhoneContact(
                                tl::types::InputPhoneContact {
                                    client_id: (list_idx as i64).saturating_add(1),
                                    phone: token.to_string(),
                                    first_name: "Lead".to_string(),
                                    last_name: String::new(),
                                    note: None,
                                },
                            )],
                        };
                        let imp_res = tokio::select! {
                            biased;
                            _ = p_cancel.cancelled() => None,
                            r = tokio::time::timeout(
                                Duration::from_secs(15),
                                reader_client_clone.invoke(&imp_req),
                            ) => Some(r),
                        };
                        let Some(imp_res) = imp_res else {
                            break;
                        };
                        if let Ok(Ok(tl::enums::contacts::ImportedContacts::Contacts(ic))) = imp_res
                        {
                            for u in ic.users {
                                if let tl::enums::User::User(tu) = u {
                                    if !tu.is_self {
                                        if let Some(ah) = tu.access_hash {
                                            let del_req = tl::functions::contacts::DeleteContacts {
                                                id: vec![tl::enums::InputUser::User(
                                                    tl::types::InputUser {
                                                        user_id: tu.id,
                                                        access_hash: ah,
                                                    },
                                                )],
                                            };
                                            let _ = tokio::time::timeout(
                                                Duration::from_secs(8),
                                                reader_client_clone.invoke(&del_req),
                                            )
                                            .await;
                                        }
                                        let del_phone_req = tl::functions::contacts::DeleteByPhones {
                                            phones: vec![token.to_string()],
                                        };
                                        let _ = tokio::time::timeout(
                                            Duration::from_secs(8),
                                            reader_client_clone.invoke(&del_phone_req),
                                        )
                                        .await;
                                        resolved_user = Some(tu);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let Some(tu) = resolved_user else {
                        prog.unavailable += 1;
                        prog.filtered += 1;
                        mgr_prod.record_item(
                            &task_id_prod,
                            &item_key,
                            (list_idx + 1) as i64,
                            &reader_label_prod,
                            token,
                            "失败",
                            "该手机号未注册 Telegram 或用户已隐藏手机号查找",
                        );
                        continue;
                    };
                    if tu.bot || tu.deleted {
                        prog.filtered += 1;
                        mgr_prod.record_item(
                            &task_id_prod,
                            &item_key,
                            (list_idx + 1) as i64,
                            &reader_label_prod,
                            token,
                            "跳过",
                            if tu.bot {
                                "目标是机器人账号，已自动跳过"
                            } else {
                                "目标账号已注销，已自动跳过"
                            },
                        );
                        continue;
                    }
                    let uid = tu.id;
                    if uid <= 0
                        || uid == reader_uid
                        || !seen_uid.insert(uid)
                        || skip_keys_prod.contains(&format!("user:{uid}"))
                    {
                        prog.duplicate += 1;
                        continue;
                    }
                    let full_name = [
                        tu.first_name.as_deref().unwrap_or(""),
                        tu.last_name.as_deref().unwrap_or(""),
                    ]
                    .into_iter()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                    let rec = DirectRecipient {
                        user_id: uid,
                        access_hash: tu.access_hash,
                        name: if full_name.is_empty() {
                            token.to_string()
                        } else {
                            full_name
                        },
                        username: tu.username.unwrap_or_default(),
                        min: false,
                        source_group_title: String::new(),
                        matched_keyword: String::new(),
                    };
                    let sent = tokio::select! {
                        biased;
                        _ = p_cancel.cancelled() => false,
                        res = tx_clone.send(rec) => res.is_ok(),
                    };
                    if !sent {
                        break;
                    }
                } else {
                    let item_key = format!("list_resolve:{list_idx}:{token}");
                    // 断点续跑/重跑失败时跳过已处理（list_resolve:* 或 user:* 关联的 @username）项，避免重复消耗 ResolveUsername 限流配额
                    if skip_keys_prod.contains(&item_key)
                        || skipped_usernames_prod.contains(&token.to_ascii_lowercase())
                    {
                        prog.duplicate += 1;
                        continue;
                    }
                    // 连续批量解析 @username 时增加 350ms 轻量节流，防止短时间密集调用 ResolveUsername 触发限流
                    if resolve_calls > 0 {
                        tokio::select! {
                            biased;
                            _ = p_cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_millis(350)) => {}
                        }
                    }
                    resolve_calls += 1;
                    // 若解析 @用户名 命中 FloodWait，同步写入限流器并按服务端要求退避后自动重试一次，避免整份名单批量报错
                    let mut attempt = 0u8;
                    let resolved_res = loop {
                        let r_opt = tokio::select! {
                            biased;
                            _ = p_cancel.cancelled() => None,
                            r = tokio::time::timeout(
                                Duration::from_secs(15),
                                reader_client_clone.resolve_username(token),
                            ) => Some(r),
                        };
                        let Some(r) = r_opt else {
                            break None;
                        };
                        if let Ok(Err(ref inv_err)) = r {
                            if attempt == 0 {
                                if let Some(wk) = crate::error::extract_wait_error(inv_err) {
                                    mgr_prod.limiter.defer(&reader_acc_id_prod, token, wk);
                                    let wait_secs = match wk {
                                        crate::error::WaitKind::FloodWait(s)
                                        | crate::error::WaitKind::SlowModeWait(s) => s.min(120),
                                    };
                                    let cont = sleep_with_countdown(wait_secs, &p_cancel, |rem| {
                                        let mut t = lock_or_recover(&task_lock_prod);
                                        t.countdown = if rem > 0 {
                                            format!("解析用户名限流等待 {rem}s")
                                        } else {
                                            String::new()
                                        };
                                        mgr_prod.emit_task_countdown(&t);
                                    })
                                    .await;
                                    if cont {
                                        attempt += 1;
                                        continue;
                                    }
                                    break None;
                                }
                            }
                        }
                        break Some(r);
                    };
                    let Some(resolved_res) = resolved_res else {
                        break;
                    };
                    match resolved_res
                    {
                        Ok(Ok(Some(grammers_client::peer::Peer::User(u)))) => {
                            if u.is_bot() {
                                prog.bots += 1;
                                prog.filtered += 1;
                                mgr_prod.record_item(
                                    &task_id_prod,
                                    &item_key,
                                    (list_idx + 1) as i64,
                                    &reader_label_prod,
                                    format!("@{token}"),
                                    "跳过",
                                    "目标是机器人账号，已自动跳过",
                                );
                                continue;
                            }
                            if u.deleted() {
                                prog.unavailable += 1;
                                prog.filtered += 1;
                                mgr_prod.record_item(
                                    &task_id_prod,
                                    &item_key,
                                    (list_idx + 1) as i64,
                                    &reader_label_prod,
                                    format!("@{token}"),
                                    "跳过",
                                    "目标账号已注销，已自动跳过",
                                );
                                continue;
                            }
                            let Some(uid) = u.id().bare_id() else {
                                prog.unavailable += 1;
                                continue;
                            };
                            if uid == reader_uid
                                || !seen_uid.insert(uid)
                                || skip_keys_prod.contains(&format!("user:{uid}"))
                            {
                                prog.duplicate += 1;
                                continue;
                            }
                            let access_hash = match &u.raw {
                                grammers_tl_types::enums::User::User(raw) => raw.access_hash,
                                grammers_tl_types::enums::User::Empty(_) => None,
                            };
                            let rec = DirectRecipient {
                                user_id: uid,
                                access_hash,
                                name: u.full_name(),
                                username: u.username().unwrap_or(token).to_string(),
                                min: false,
                                source_group_title: String::new(),
                                matched_keyword: String::new(),
                            };
                            let sent = tokio::select! {
                                biased;
                                _ = p_cancel.cancelled() => false,
                                res = tx_clone.send(rec) => res.is_ok(),
                            };
                            if !sent {
                                break;
                            }
                        }
                        Ok(Ok(Some(_))) => {
                            prog.unavailable += 1;
                            prog.filtered += 1;
                            mgr_prod.record_item(
                                &task_id_prod,
                                &item_key,
                                (list_idx + 1) as i64,
                                &reader_label_prod,
                                format!("@{token}"),
                                "跳过",
                                "目标为群组或频道，非个人用户",
                            );
                        }
                        Ok(Ok(None)) => {
                            prog.unavailable += 1;
                            prog.filtered += 1;
                            mgr_prod.record_item(
                                &task_id_prod,
                                &item_key,
                                (list_idx + 1) as i64,
                                &reader_label_prod,
                                format!("@{token}"),
                                "失败",
                                "未找到该 @用户名（可能不存在或已更名）",
                            );
                        }
                        Ok(Err(e)) => {
                            prog.unavailable += 1;
                            prog.filtered += 1;
                            let reason = crate::error::safe_invocation_error(&e);
                            mgr_prod.record_item(
                                &task_id_prod,
                                &item_key,
                                (list_idx + 1) as i64,
                                &reader_label_prod,
                                format!("@{token}"),
                                "失败",
                                format!("解析用户名失败：{reason}"),
                            );
                            if crate::error::is_auth_invalid_error(&e)
                                || crate::error::is_account_frozen_error(&e)
                            {
                                mgr_prod.record_account_runtime_issue_from_note(
                                    &reader_acc_id_prod,
                                    &reason,
                                );
                                mgr_prod.invalidate_account_session(&reader_acc_id_prod).await;
                                return Err(crate::error::AppError::Internal(format!(
                                    "读取号解析名单时异常中止：{reason}"
                                )));
                            }
                        }
                        Err(_) => {
                            prog.unavailable += 1;
                            prog.filtered += 1;
                            mgr_prod.record_item(
                                &task_id_prod,
                                &item_key,
                                (list_idx + 1) as i64,
                                &reader_label_prod,
                                format!("@{token}"),
                                "失败",
                                "解析用户名超时（15s）",
                            );
                        }
                    }
                }
                let mut t = lock_or_recover(&task_lock_prod);
                if let Ok(v) = serde_json::to_value(&prog) {
                    t.stats = v;
                }
                mgr_prod.emit_task_countdown(&t);
            }
            if !p_cancel.is_cancelled() {
                prog.read_complete = true;
                prog.phase = "名单解析完成".into();
            } else {
                prog.phase = "名单解析已停止".into();
            }
            let mut t = lock_or_recover(&task_lock_prod);
            if let Ok(v) = serde_json::to_value(&prog) {
                t.stats = v;
            }
            mgr_prod.recount_task_from_items(&mut t);
            t.total = t.total.max(t.processed);
            mgr_prod.save_task_snapshot(&mut t);
            Ok::<(), crate::error::AppError>(())
        }));
    } else {
    for (gid, gtitle, group_peer) in resolved_groups {
        let mgr_prod = Arc::clone(mgr);
        let task_lock_prod = Arc::clone(&task_lock);
        let last_persist_prod = Arc::clone(&last_stats_persist);
        let reader_client_clone = reader_client.clone();
        let watch_opts = cfg.watch_options.clone();
        let precheck_watch_dedup =
            should_precheck_watch_dedup(cfg.use_dedup_ledger, cfg.followup_mode, cfg.capture_only);
        let filter_watch_blacklist = !cfg.capture_only;
        let own_ids_clone = own_ids.clone();
        let tx_clone = tx.clone();
        let p_cancel = prod_cancel.clone();
        let agg_clone = Arc::clone(&agg_stats);

        producer_handles.push(tokio::spawn(async move {
            let update_prog = |prog: &crate::telegram::direct_ops::ReadProgress| {
                let merged = {
                    let mut map = lock_or_recover(&agg_clone);
                    map.insert(gid, prog.clone());
                    let mut total = crate::telegram::direct_ops::ReadProgress {
                        phase: prog.phase.clone(),
                        read_complete: map.values().all(|p| p.read_complete),
                        ..Default::default()
                    };
                    for p in map.values() {
                        total.scanned += p.scanned;
                        total.filtered += p.filtered;
                        total.duplicate += p.duplicate;
                        total.bots += p.bots;
                        total.unavailable += p.unavailable;
                        total.matched += p.matched;
                        total.unmatched += p.unmatched;
                    }
                    total
                };
                let should_persist = {
                    let mut lp = lock_or_recover(&last_persist_prod);
                    if merged.read_complete
                        || lp
                            .map(|t| t.elapsed() >= Duration::from_secs(2))
                            .unwrap_or(true)
                    {
                        *lp = Some(std::time::Instant::now());
                        true
                    } else {
                        false
                    }
                };
                let mut t = lock_or_recover(&task_lock_prod);
                if let Ok(v) = serde_json::to_value(&merged) {
                    t.stats = v;
                }
                if should_persist {
                    mgr_prod.save_task_snapshot(&mut t);
                } else {
                    mgr_prod.emit_task_countdown(&t);
                }
            };

            if let Some(watch) = watch_opts {
                watch_chat_authors(
                    reader_client_clone,
                    group_peer,
                    gtitle,
                    own_ids_clone,
                    watch,
                    precheck_watch_dedup,
                    filter_watch_blacklist,
                    Arc::clone(&mgr_prod.storage),
                    tx_clone,
                    p_cancel,
                    update_prog,
                )
                .await
            } else {
                stream_group_members(
                    reader_client_clone,
                    group_peer,
                    gtitle,
                    reader_uid,
                    tx_clone,
                    p_cancel,
                    update_prog,
                )
                .await
            }
        }));
    }
    }
    drop(tx);

    // 断点恢复时从该任务已有明细最大 seq 接续递增，防止序号回零与进度总数回退
    let mut seq: i64 = mgr
        .storage
        .list_task_items(&task.id)
        .ok()
        .and_then(|v| v.iter().map(|i| i.seq).max())
        .unwrap_or(skip_keys.len() as i64);
    let mut sent_any = false;
    let mut seen_this_task = BoundedSeenSet::new(50_000);
    // 批量单发、发言者监控、关键词检测与指定名单私发默认统一接入全局防重账本与黑名单保护
    let use_ledger = cfg.use_dedup_ledger;
    let mut rr_cursor: usize = 0;
    let mut logged_daily_sleep_day = String::new();

    // Consumer loop with multi-sender pool rotation, daily cap cross-day resume & FloodWait failover
    'recv_loop: loop {
        let maybe_rec = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = rx.recv() => r,
        };
        let Some(rec) = maybe_rec else {
            break;
        };

        let key = format!("user:{}", rec.user_id);
        if skip_keys.contains(&key) || !seen_this_task.insert(rec.user_id) {
            continue;
        }
        seq = seq.saturating_add(1);
        {
            let mut t = lock_or_recover(&task_lock);
            t.total = t.total.max(seq as usize);
        }
        let rec_label = if rec.username.is_empty() {
            format!("{} ({})", rec.name, rec.user_id)
        } else {
            format!("{} (@{})", rec.name, rec.username)
        };

        // 若开启「自动沉淀线索池」或「仅采集入库不冷发」，优先将命中目标幂等写入 lead_pool（保留既有 CRM 进度不降级）；
        // 非仅采集模式下若目标位于全局黑名单，跳过线索入库以免脏数据污染线索池
        let should_save_lead = cfg.capture_only
            || (cfg.save_to_lead_pool
                && !mgr.storage.dedup_is_blacklisted(rec.user_id).unwrap_or(false));
        if should_save_lead {
            let now_ts_str = now_str();
            let cleaned_cfg_tag = cfg.lead_tag.trim().trim_start_matches('#').trim();
            let auto_tag = if !cleaned_cfg_tag.is_empty() {
                cleaned_cfg_tag.chars().take(40).collect()
            } else if !rec.matched_keyword.trim().is_empty() {
                rec.matched_keyword.trim().chars().take(40).collect()
            } else if task.kind == TaskKind::DirectWatch {
                "发言监控".to_string()
            } else {
                "私信获客".to_string()
            };
            let source_kind = match task.kind {
                TaskKind::DirectKeyword => "keyword_hit",
                TaskKind::DirectWatch => "chat_watch",
                _ => "direct_batch",
            };
            let lead_note = if !rec.matched_keyword.trim().is_empty() {
                format!("命中词：{}", rec.matched_keyword.trim())
            } else {
                String::new()
            };
            let _ = mgr.storage.upsert_leads(&[LeadPoolEntry {
                user_id: rec.user_id,
                username: rec.username.clone(),
                name: rec.name.clone(),
                phone: String::new(),
                source_group: rec.source_group_title.clone(),
                source: source_kind.into(),
                last_seen_label: "刚发言".into(),
                is_premium: false,
                tag: auto_tag,
                status: "new".into(),
                note: lead_note,
                follow_up_count: 0,
                last_contacted_at: String::new(),
                last_variant: String::new(),
                created_at: now_ts_str.clone(),
                updated_at: now_ts_str,
            }]);
        }

        // 「仅采集入线索池 + 告警，不自动冷发」模式：零私信零 PEER_FLOOD 风险
        if cfg.capture_only {
            let hit_note = if rec.matched_keyword.trim().is_empty() {
                format!("已沉淀至线索池（来源群：{}，仅采集未私发）", rec.source_group_title)
            } else {
                format!(
                    "命中「{}」并已沉淀至线索池（来源群：{}，仅采集未私发）",
                    rec.matched_keyword, rec.source_group_title
                )
            };
            mgr.record_item(
                &task.id,
                &key,
                seq,
                &reader_acc.display_label(),
                &rec_label,
                "成功",
                &hit_note,
            );
            mgr.append_log(&reader_acc.phone, &format!("线索采集 · {rec_label}"), "成功", &hit_note);
            if task.kind == TaskKind::DirectKeyword {
                mgr.notify_alert(
                    "keyword_hit",
                    format!("关键词命中并已入线索池 ({})", task.name),
                    format!(
                        "目标用户：{rec_label}\n来源群：{}\n命中词：{}\n已自动写入线索池，请客服/主号人工跟进。",
                        rec.source_group_title, rec.matched_keyword
                    ),
                );
            }
            {
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!(
                    "仅采集模式 · 已捕获入库 {} 条线索",
                    t.succeeded
                );
                mgr.save_task_snapshot(&mut t);
            }
            continue;
        }

        // 只读前置门禁：在选发送号、休眠等待和调用 ResolveUsername RPC 前优先跳过已触达/黑名单/已回复客户，零等待零额外 RPC
        match precheck_direct_send_gate_with_options(
            &mgr.storage,
            rec.user_id,
            use_ledger,
            cfg.followup_mode,
            cfg.followup_include_replied,
        ) {
            Ok(DirectSendGate::Allow) => {}
            Ok(DirectSendGate::Skip(reason)) => {
                mgr.record_item(
                    &task.id,
                    &key,
                    seq,
                    &reader_acc.display_label(),
                    &rec_label,
                    "跳过",
                    &reason,
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!(
                    "已处理 {} · 成功 {} · 失败/跳过 {}",
                    t.processed,
                    t.succeeded,
                    t.failed + t.skipped
                );
                mgr.save_task_snapshot(&mut t);
                continue;
            }
            Err(e) => {
                // 先关闭接收端并通知生产者取消，消除有界通道满载时的 AB-BA 死锁，再等待生产者退出
                drop(rx);
                cancel.cancel();
                for h in producer_handles {
                    let _ = h.await;
                }
                let mut t = lock_or_recover(&task_lock).clone();
                mgr.finish_worker(&mut t, "异常结束", &format!("去重库预检失败: {e}"));
                *task = t;
                return;
            }
        }

        // 单条收件人的发送/切号接力循环（支持活跃窗口休眠、长时 FloodWait 切号与 7×24 跨日配额自动恢复）
        let mut item_marked_sending = false;
        let mut item_last_sender_label = reader_acc.display_label();
        // 每条收件人最多休眠一次条间发送间隔，避免号池切号接力（FloodCooldown / 故障切号）重复空等
        let mut waited_for_recipient = false;
        loop {
            if cancel.is_cancelled() {
                if item_marked_sending {
                    mgr.record_item(
                        &task.id,
                        &key,
                        seq,
                        &item_last_sender_label,
                        &rec_label,
                        "未完成",
                        "任务已停止，未发送",
                    );
                }
                break 'recv_loop;
            }
            if !wait_direct_active_window(
                cfg.active_start.as_deref(),
                cfg.active_end.as_deref(),
                cancel,
                mgr,
                &task_lock,
            )
            .await
            {
                if item_marked_sending {
                    mgr.record_item(
                        &task.id,
                        &key,
                        seq,
                        &item_last_sender_label,
                        &rec_label,
                        "未完成",
                        "任务已停止，未发送",
                    );
                }
                break 'recv_loop;
            }

            // 每次投递动态读取系统设置，确保 7×24 监控/关键词私信实时生效最新全局日配额与新号保护护栏
            let live_settings = mgr.storage.get_settings().unwrap_or_default();

            // Pick next healthy sender from pool (rotating round-robin)
            let now_dt = Local::now().naive_local();
            let cur_day = now_dt.format("%Y-%m-%d").to_string();
            let now_inst = Instant::now();
            let mut chosen_idx: Option<usize> = None;
            let mut day_quotas_cache: Option<HashMap<String, crate::models::DailyQuotaRow>> = None;

            let mut checked_slots = 0usize;
            while checked_slots < sender_pool.len() {
                let idx = (rr_cursor + checked_slots) % sender_pool.len();
                checked_slots += 1;
                let entry = &mut sender_pool[idx];
                if entry.sent_day != cur_day {
                    let qmap = day_quotas_cache.get_or_insert_with(|| {
                        mgr.storage
                            .get_daily_quotas_for_day(&cur_day)
                            .unwrap_or_default()
                    });
                    entry.sent_day = cur_day.clone();
                    entry.sent_today = qmap
                        .get(&entry.account.id)
                        .map(|q| q.direct_sent)
                        .unwrap_or(0);
                    if matches!(entry.retire_state, SenderRetireState::DailyCapReached(_)) {
                        entry.retire_state = SenderRetireState::Active;
                    }
                }
                if let SenderRetireState::FloodCooldown { until, .. } = entry.retire_state {
                    if now_inst >= until {
                        entry.retire_state = SenderRetireState::Active;
                    }
                }
                if !entry.retire_state.is_active() {
                    continue;
                }
                let eff_daily_limit = crate::models::effective_account_daily_limit(
                    cfg.daily_limit_per_account,
                    live_settings.global_daily_direct_limit,
                    &entry.account,
                    &live_settings,
                    now_dt,
                );
                if eff_daily_limit > 0 && entry.sent_today >= eff_daily_limit {
                    let is_new_p = crate::models::is_account_new_protected(
                        &entry.account,
                        &live_settings,
                        now_dt,
                    );
                    entry.retire_state = SenderRetireState::DailyCapReached(format!(
                        "已达今日私信上限 ({eff_daily_limit} 条{})",
                        if is_new_p { "·新号保护" } else { "" }
                    ));
                    if !entry.same_as_reader {
                        entry.lease = None;
                        entry.client = None;
                    }
                    continue;
                }
                // Lazily connect non-reader senders via shared session pool & resolve forward source
                if entry.client.is_none() {
                    let acquire_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            if item_marked_sending {
                                mgr.record_item(
                                    &task.id,
                                    &key,
                                    seq,
                                    &item_last_sender_label,
                                    &rec_label,
                                    "未完成",
                                    "任务在连接发送账号期间被停止，未发送",
                                );
                            }
                            break 'recv_loop;
                        }
                        res = mgr.acquire_account_session(&entry.account, &live_settings) => res,
                    };
                    match acquire_res {
                        Ok(lease) => {
                            let c = lease.client().clone();
                            let me_res = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    if item_marked_sending {
                                        mgr.record_item(
                                            &task.id,
                                            &key,
                                            seq,
                                            &item_last_sender_label,
                                            &rec_label,
                                            "未完成",
                                            "任务在校验发送账号身份期间被停止，未发送",
                                        );
                                    }
                                    break 'recv_loop;
                                }
                                res = tokio::time::timeout(Duration::from_secs(20), c.get_me()) => res,
                            };
                            match me_res {
                                Ok(Ok(me)) => {
                                    entry.uid = me.id().bare_id().unwrap_or(0);
                                    entry.client = Some(c);
                                    entry.lease = Some(lease);
                                }
                                Ok(Err(e))
                                    if crate::error::is_auth_invalid_error(&e)
                                        || crate::error::is_account_frozen_error(&e) =>
                                {
                                    lease.invalidate().await;
                                    let err_str = crate::error::safe_invocation_error(&e);
                                    let dead_lbl = entry.account.display_label();
                                    mgr.record_account_runtime_issue_from_note(
                                        &entry.account.id,
                                        &err_str,
                                    );
                                    entry.retire_state = SenderRetireState::PermanentFailure(
                                        format!("发送账号认证异常: {err_str}"),
                                    );
                                    mgr.notify_alert(
                                        "account_error",
                                        format!("单发账号异常 ({dead_lbl})"),
                                        err_str,
                                    );
                                    if try_recruit_standby_sender(
                                        mgr,
                                        &cfg.standby_tag,
                                        &mut used_sender_ids,
                                        &mut sender_pool,
                                        &cur_day,
                                        &dead_lbl,
                                        "校验身份",
                                        true,
                                    ) {
                                        rr_cursor = sender_pool.len() - 1;
                                        checked_slots = 0;
                                    }
                                    continue;
                                }
                                _ => {
                                    entry.client = Some(c);
                                    entry.lease = Some(lease);
                                }
                            }
                        }
                        Err(e) => {
                            if cancel.is_cancelled() {
                                if item_marked_sending {
                                    mgr.record_item(
                                        &task.id,
                                        &key,
                                        seq,
                                        &item_last_sender_label,
                                        &rec_label,
                                        "未完成",
                                        "任务在连接发送账号期间被停止，未发送",
                                    );
                                }
                                break 'recv_loop;
                            }
                            let err_str = e.to_string();
                            let dead_lbl = entry.account.display_label();
                            mgr.record_account_runtime_issue_from_note(&entry.account.id, &err_str);
                            entry.retire_state =
                                SenderRetireState::PermanentFailure(format!("连接/鉴权失败: {err_str}"));
                            mgr.notify_alert(
                                "account_error",
                                format!("单发账号异常 ({dead_lbl})"),
                                err_str,
                            );
                            // 懒连接失败同样支持热备池顺延顶替，避免备用号首个异常就提前终止整池任务
                            if try_recruit_standby_sender(
                                mgr,
                                &cfg.standby_tag,
                                &mut used_sender_ids,
                                &mut sender_pool,
                                &cur_day,
                                &dead_lbl,
                                "连接初始化",
                                true,
                            ) {
                                rr_cursor = sender_pool.len() - 1;
                                checked_slots = 0;
                            }
                            continue;
                        }
                    }
                }
                if cfg.content.kind == "forward" && entry.forward_src.is_none() {
                    let Some(c) = entry.client.as_ref() else {
                        continue;
                    };
                    match load_dialog_map(c, cancel).await {
                        Ok(dmap) => {
                            let fwd_res = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    if item_marked_sending {
                                        mgr.record_item(
                                            &task.id,
                                            &key,
                                            seq,
                                            &item_last_sender_label,
                                            &rec_label,
                                            "未完成",
                                            "任务在解析转发来源期间被停止，未发送",
                                        );
                                    }
                                    break 'recv_loop;
                                }
                                res = resolve_forward_source(c, &cfg.content.link, &dmap) => res,
                            };
                            match fwd_res {
                                Ok(f) => entry.forward_src = Some(f),
                                Err(e) => {
                                    if cancel.is_cancelled() {
                                        if item_marked_sending {
                                            mgr.record_item(
                                                &task.id,
                                                &key,
                                                seq,
                                                &item_last_sender_label,
                                                &rec_label,
                                                "未完成",
                                                "任务在解析转发来源期间被停止，未发送",
                                            );
                                        }
                                        break 'recv_loop;
                                    }
                                    let err_str = e.to_string();
                                    let dead_lbl = entry.account.display_label();
                                    mgr.record_account_runtime_issue_from_note(
                                        &entry.account.id,
                                        &err_str,
                                    );
                                    if matches!(
                                        crate::tasks::classify_runtime_issue_from_note(&err_str),
                                        Some(
                                            crate::tasks::AccountRuntimeIssue::AuthInvalid
                                                | crate::tasks::AccountRuntimeIssue::Frozen
                                        )
                                    ) {
                                        mgr.invalidate_account_session(&entry.account.id).await;
                                    }
                                    entry.retire_state = SenderRetireState::PermanentFailure(format!(
                                        "无法读取转发来源: {err_str}"
                                    ));
                                    if !entry.same_as_reader {
                                        entry.lease = None;
                                        entry.client = None;
                                    }
                                    if try_recruit_standby_sender(
                                        mgr,
                                        &cfg.standby_tag,
                                        &mut used_sender_ids,
                                        &mut sender_pool,
                                        &cur_day,
                                        &dead_lbl,
                                        "读取转发来源",
                                        false,
                                    ) {
                                        rr_cursor = sender_pool.len() - 1;
                                        checked_slots = 0;
                                    }
                                    continue;
                                }
                            }
                        }
                        Err(e) => {
                            if cancel.is_cancelled() {
                                if item_marked_sending {
                                    mgr.record_item(
                                        &task.id,
                                        &key,
                                        seq,
                                        &item_last_sender_label,
                                        &rec_label,
                                        "未完成",
                                        "任务在拉取发送号对话列表期间被停止，未发送",
                                    );
                                }
                                break 'recv_loop;
                            }
                            let err_str = e.to_string();
                            let dead_lbl = entry.account.display_label();
                            mgr.record_account_runtime_issue_from_note(&entry.account.id, &err_str);
                            if matches!(
                                crate::tasks::classify_runtime_issue_from_note(&err_str),
                                Some(
                                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                                        | crate::tasks::AccountRuntimeIssue::Frozen
                                )
                            ) {
                                mgr.invalidate_account_session(&entry.account.id).await;
                            }
                            entry.retire_state = SenderRetireState::PermanentFailure(err_str);
                            if !entry.same_as_reader {
                                entry.lease = None;
                                entry.client = None;
                            }
                            if try_recruit_standby_sender(
                                mgr,
                                &cfg.standby_tag,
                                &mut used_sender_ids,
                                &mut sender_pool,
                                &cur_day,
                                &dead_lbl,
                                "拉取对话列表",
                                false,
                            ) {
                                rr_cursor = sender_pool.len() - 1;
                                checked_slots = 0;
                            }
                            continue;
                        }
                    }
                }
                chosen_idx = Some(idx);
                rr_cursor = (idx + 1) % sender_pool.len();
                break;
            }

            let Some(s_idx) = chosen_idx else {
                // 1) 若存在处于限流冷却中的发送号，等待最早解冻的号恢复后继续投递本条线索
                let min_flood_wait = sender_pool
                    .iter()
                    .filter_map(|e| match e.retire_state {
                        SenderRetireState::FloodCooldown { until, .. } => Some(
                            until
                                .saturating_duration_since(Instant::now())
                                .as_secs()
                                .max(1),
                        ),
                        _ => None,
                    })
                    .min();
                if let Some(wait_secs) = min_flood_wait {
                    {
                        let mut t = lock_or_recover(&task_lock);
                        t.summary = format!(
                            "发送池全员限流冷却中（约 {wait_secs}s 后恢复）· 已成功 {}",
                            t.succeeded
                        );
                        mgr.save_task_snapshot(&mut t);
                    }
                    let cont = sleep_with_countdown(wait_secs, cancel, |rem| {
                        let mut t = lock_or_recover(&task_lock);
                        t.countdown = if rem > 0 {
                            format!("等待发送池限流冷却恢复 · {rem} 秒")
                        } else {
                            String::new()
                        };
                        mgr.emit_task_countdown(&t);
                    })
                    .await;
                    if !cont {
                        if item_marked_sending {
                            mgr.record_item(
                                &task.id,
                                &key,
                                seq,
                                &item_last_sender_label,
                                &rec_label,
                                "未完成",
                                "任务在限流冷却等待期间被停止，未发送",
                            );
                        }
                        break 'recv_loop;
                    }
                    continue;
                }

                // 2) 若有发送号因达到今日私信上限而停发：
                //    - 7×24 监控/关键词模式：休眠至本地次日 00:00 自动清零配额并无缝继续；
                //    - 有限名单/批量单发模式：以「已停止」保存断点，次日点击「继续」自动跳过已发成员续跑。
                let any_daily_capped = sender_pool
                    .iter()
                    .any(|e| matches!(e.retire_state, SenderRetireState::DailyCapReached(_)));
                if any_daily_capped {
                    let cap_hint = super::format_daily_cap_hint(
                        cfg.daily_limit_per_account,
                        live_settings.global_daily_direct_limit,
                    );
                    if is_watch {
                        if logged_daily_sleep_day != cur_day {
                            logged_daily_sleep_day = cur_day.clone();
                            mgr.append_log(
                                &reader_acc.phone,
                                &format!("{} · 跨日休眠", task.kind.display_name()),
                                "跳过",
                                &format!(
                                    "发送池全部账号已达今日上限（{cap_hint}），任务保持在线并等待次日 00:00 自动恢复"
                                ),
                            );
                        }
                        {
                            let mut t = lock_or_recover(&task_lock);
                            t.summary = format!(
                                "今日配额已满（{cap_hint}）· 休眠等待次日 00:00 自动恢复 · 已成功 {}",
                                t.succeeded
                            );
                            mgr.save_task_snapshot(&mut t);
                        }
                        loop {
                            if cancel.is_cancelled() {
                                if item_marked_sending {
                                    mgr.record_item(
                                        &task.id,
                                        &key,
                                        seq,
                                        &item_last_sender_label,
                                        &rec_label,
                                        "未完成",
                                        "任务在跨日配额等待期间被停止，未发送",
                                    );
                                }
                                break 'recv_loop;
                            }
                            let now_local = Local::now();
                            if now_local.format("%Y-%m-%d").to_string() != cur_day {
                                break;
                            }
                            let rem_secs = seconds_until_next_midnight(now_local.time()) + 2;
                            let hrs = rem_secs / 3600;
                            let mins = (rem_secs % 3600 + 59) / 60;
                            {
                                let mut t = lock_or_recover(&task_lock);
                                t.countdown = format!(
                                    "今日配额已满 · 距次日 00:00 自动恢复约 {hrs} 小时 {mins} 分"
                                );
                                mgr.emit_task_countdown(&t);
                            }
                            let step = Duration::from_secs(rem_secs.min(15));
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    if item_marked_sending {
                                        mgr.record_item(
                                            &task.id,
                                            &key,
                                            seq,
                                            &item_last_sender_label,
                                            &rec_label,
                                            "未完成",
                                            "任务在跨日配额等待期间被停止，未发送",
                                        );
                                    }
                                    break 'recv_loop;
                                }
                                _ = tokio::time::sleep(step) => {}
                            }
                        }
                        {
                            let mut t = lock_or_recover(&task_lock);
                            t.countdown.clear();
                            t.summary = "已进入新的一天，每日私信配额已自动重置，继续监控发送…".into();
                            mgr.save_task_snapshot(&mut t);
                        }
                        continue;
                    }

                    if item_marked_sending {
                        mgr.record_item(
                            &task.id,
                            &key,
                            seq,
                            &item_last_sender_label,
                            &rec_label,
                            "未完成",
                            &format!("发送池已达今日私信上限（{cap_hint}），留待次日续跑"),
                        );
                    }
                    drop(rx);
                    cancel.cancel();
                    for h in producer_handles {
                        let _ = h.await;
                    }
                    let mut t = lock_or_recover(&task_lock).clone();
                    mgr.finish_worker(
                        &mut t,
                        "已停止",
                        &format!(
                            "发送池已达今日私信上限（{cap_hint}），任务已暂停；次日点击「继续」将自动跳过已发成员续跑"
                        ),
                    );
                    *task = t;
                    return;
                }

                // 3) 全部发送账号均已永久故障/受限
                let summary_reason = sender_pool
                    .iter()
                    .filter_map(|e| e.retire_state.reason())
                    .next()
                    .unwrap_or("所有发送账号均已受限或掉线");
                if item_marked_sending {
                    mgr.record_item(
                        &task.id,
                        &key,
                        seq,
                        &item_last_sender_label,
                        &rec_label,
                        "未完成",
                        &format!("全部发送账号已停用：{summary_reason}"),
                    );
                }
                drop(rx);
                cancel.cancel();
                for h in producer_handles {
                    let _ = h.await;
                }
                let st = classify_broadcast_stop_status(summary_reason);
                let mut t = lock_or_recover(&task_lock).clone();
                mgr.finish_worker(&mut t, st, &format!("全部发送账号已停用：{summary_reason}"));
                *task = t;
                return;
            };

            let sender_account_id = sender_pool[s_idx].account.id.clone();
            let sender_label = sender_pool[s_idx].account.display_label();
            let sender_phone = sender_pool[s_idx].account.phone.clone();
            let sender_uid = sender_pool[s_idx].uid;
            let same_account = sender_pool[s_idx].same_as_reader;

            let pool_uids: Vec<i64> = sender_pool.iter().map(|e| e.uid).collect();
            if is_own_direct_pool_uid(rec.user_id, reader_uid, &pool_uids) {
                mgr.record_item(
                    &task.id,
                    &key,
                    seq,
                    &sender_label,
                    &rec_label,
                    "跳过",
                    "成员属于本任务自身号池账号",
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                mgr.save_task_snapshot(&mut t);
                break;
            }

            if sent_any && !waited_for_recipient {
                waited_for_recipient = true;
                let wait_secs = pick_interval(cfg.interval, cfg.interval_max);
                if wait_secs > 0 {
                    if !sleep_with_countdown(wait_secs, cancel, |rem| {
                        let mut t = lock_or_recover(&task_lock);
                        t.countdown = if rem > 0 {
                            format!("{rem} 秒")
                        } else {
                            String::new()
                        };
                        mgr.emit_task_countdown(&t);
                    })
                    .await
                    {
                        if item_marked_sending {
                            mgr.record_item(
                                &task.id,
                                &key,
                                seq,
                                &item_last_sender_label,
                                &rec_label,
                                "未完成",
                                "任务在发送间隔等待期间被停止，未发送",
                            );
                        }
                        break 'recv_loop;
                    }
                }
            }

            let recipient_peer = {
                let Some(sc) = sender_pool[s_idx].client.as_ref() else {
                    continue;
                };
                let peer_res = resolve_recipient_peer(
                    sc,
                    &sender_account_id,
                    &rec,
                    same_account,
                    &mgr.limiter,
                    cancel,
                )
                .await;
                match peer_res {
                    crate::telegram::direct_ops::ResolvePeerOutcome::Resolved(p) => p,
                    crate::telegram::direct_ops::ResolvePeerOutcome::Stopped => {
                        if item_marked_sending {
                            mgr.record_item(
                                &task.id,
                                &key,
                                seq,
                                &item_last_sender_label,
                                &rec_label,
                                "未完成",
                                "任务在解析收件人期间被停止，未发送",
                            );
                        }
                        break 'recv_loop;
                    }
                    crate::telegram::direct_ops::ResolvePeerOutcome::FloodCooldown {
                        wait_secs,
                        note,
                    } => {
                        let bounded_wait = wait_secs.min(7 * 86_400);
                        let until = Instant::now()
                            .checked_add(Duration::from_secs(bounded_wait))
                            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
                        sender_pool[s_idx].retire_state = SenderRetireState::FloodCooldown {
                            until,
                            note: note.clone(),
                        };
                        mgr.record_item(
                            &task.id,
                            &key,
                            seq,
                            &sender_label,
                            &rec_label,
                            "限流等待",
                            &note,
                        );
                        mgr.append_log(
                            &sender_phone,
                            &format!("单发解析冷却 · {rec_label}"),
                            "限流等待",
                            &note,
                        );
                        // 立刻尝试切换号池中其他健康号接力解析本条收件人
                        continue;
                    }
                    crate::telegram::direct_ops::ResolvePeerOutcome::Failed(reason) => {
                        if cancel.is_cancelled() {
                            if item_marked_sending {
                                mgr.record_item(
                                    &task.id,
                                    &key,
                                    seq,
                                    &item_last_sender_label,
                                    &rec_label,
                                    "未完成",
                                    "任务在解析收件人期间被停止，未发送",
                                );
                            }
                            break 'recv_loop;
                        }
                        if let Some(issue) = crate::tasks::classify_runtime_issue_from_note(&reason) {
                            mgr.record_account_runtime_issue_from_note(&sender_account_id, &reason);
                            if matches!(
                                issue,
                                crate::tasks::AccountRuntimeIssue::AuthInvalid
                                    | crate::tasks::AccountRuntimeIssue::Frozen
                            ) {
                                mgr.invalidate_account_session(&sender_account_id).await;
                            }
                            sender_pool[s_idx].retire_state =
                                SenderRetireState::PermanentFailure(reason.clone());
                            if !sender_pool[s_idx].same_as_reader {
                                sender_pool[s_idx].lease = None;
                                sender_pool[s_idx].client = None;
                            }
                            mgr.append_log(
                                &sender_phone,
                                &format!("单发解析隔离 · {rec_label}"),
                                "失败",
                                &reason,
                            );
                            try_recruit_standby_sender(
                                mgr,
                                &cfg.standby_tag,
                                &mut used_sender_ids,
                                &mut sender_pool,
                                &cur_day,
                                &sender_label,
                                "解析阶段",
                                false,
                            );
                            // 立刻切到号池下一健康发送号重试本条收件人
                            continue;
                        }
                        mgr.record_item(
                            &task.id,
                            &key,
                            seq,
                            &sender_label,
                            &rec_label,
                            "跳过",
                            &reason,
                        );
                        let mut t = lock_or_recover(&task_lock);
                        mgr.recount_task_from_items(&mut t);
                        mgr.save_task_snapshot(&mut t);
                        break;
                    }
                }
            };

            // 统一去重、黑名单与二次追单 CRM 状态门禁（关闭已发防重时仍强制拦截黑名单）
            match evaluate_direct_send_gate_with_options(
                &mgr.storage,
                rec.user_id,
                sender_uid,
                use_ledger,
                cfg.followup_mode,
                cfg.followup_include_replied,
            ) {
                Ok(DirectSendGate::Allow) => {}
                Ok(DirectSendGate::Skip(reason)) => {
                    mgr.record_item(
                        &task.id,
                        &key,
                        seq,
                        &sender_label,
                        &rec_label,
                        "跳过",
                        &reason,
                    );
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    break;
                }
                Err(e) => {
                    if item_marked_sending {
                        mgr.record_item(
                            &task.id,
                            &key,
                            seq,
                            &item_last_sender_label,
                            &rec_label,
                            "未完成",
                            &format!("去重库校验异常中止：{e}"),
                        );
                    }
                    // 先关闭接收端并停止回收生产者，消除有界通道满载时的 AB-BA 死锁
                    drop(rx);
                    cancel.cancel();
                    for h in producer_handles {
                        let _ = h.await;
                    }
                    let mut t = lock_or_recover(&task_lock).clone();
                    mgr.finish_worker(&mut t, "异常结束", &format!("去重库校验失败: {e}"));
                    *task = t;
                    return;
                }
            }

            mgr.record_item(
                &task.id,
                &key,
                seq,
                &sender_label,
                &rec_label,
                "发送中",
                "等待 Telegram 返回结果",
            );
            item_marked_sending = true;
            item_last_sender_label = sender_label.clone();

            let target_key = format!("dm:{}", rec.user_id);
            let campaign_prefix: String = task.name.trim().chars().take(24).collect();
            let drip_selection = if cfg.followup_mode
                && !cfg.followup_step_texts.is_empty()
                && cfg.content.kind != "forward"
            {
                let cur_fu = mgr
                    .storage
                    .get_lead_by_user_id(rec.user_id)
                    .ok()
                    .flatten()
                    .map(|l| l.follow_up_count)
                    .unwrap_or(0);
                select_followup_step_text(&cfg.followup_step_texts, cur_fu)
            } else {
                None
            };
            let (text_override, variant_label): (Option<&str>, String) =
                if let Some((step_no, step_txt)) = drip_selection {
                    let v_tag = format!("第{step_no}次追单");
                    let lbl = if campaign_prefix.is_empty() {
                        v_tag
                    } else {
                        format!("{campaign_prefix} · {v_tag}")
                    };
                    (Some(step_txt), lbl)
                } else if text_pool.len() > 1 {
                    let v_idx = (seq as usize).saturating_sub(1) % text_pool.len();
                    let v_tag = if v_idx == 0 {
                        "主文案".to_string()
                    } else {
                        format!("变体 #{}", v_idx + 1)
                    };
                    let lbl = if campaign_prefix.is_empty() {
                        v_tag
                    } else {
                        format!("{campaign_prefix} · {v_tag}")
                    };
                    (text_pool.get(v_idx).map(String::as_str), lbl)
                } else {
                    let lbl = if campaign_prefix.is_empty() {
                        "主文案".to_string()
                    } else {
                        format!("{campaign_prefix} · 主文案")
                    };
                    (None, lbl)
                };
            let outcome = {
                let entry = &mut sender_pool[s_idx];
                if let Some(sc) = entry.client.as_ref().cloned() {
                    let fwd = entry.forward_src.clone();
                    send_one_direct(
                        &sc,
                        &sender_account_id,
                        &target_key,
                        &rec,
                        recipient_peer,
                        &cfg.content,
                        text_override,
                        &preloaded_images,
                        seq as usize,
                        &mut entry.photo_cache,
                        fwd.as_ref(),
                        cfg.simulate_typing,
                        &mgr.limiter,
                        cancel,
                        |wstate, rem| {
                            let mut t = lock_or_recover(&task_lock);
                            t.countdown = if rem > 0 {
                                format!("{sender_label} · {wstate} {rem} 秒")
                            } else {
                                String::new()
                            };
                            mgr.emit_task_countdown(&t);
                        },
                    )
                    .await
                } else {
                    DirectSendOutcome::StopWithReason(
                        "失败".to_string(),
                        "发送账号连接已断开".to_string(),
                    )
                }
            };

            let release_dedup = use_ledger
                && !cfg.followup_mode
                && should_release_dedup_on_direct_outcome(&outcome);
            if release_dedup {
                let _ = mgr.storage.dedup_release(rec.user_id);
            }
            match outcome {
                DirectSendOutcome::Sent(note) => {
                    sent_any = true;
                    // 使用发送完成时刻的真实自然日累加并同步跨任务持久化配额，避免跨午夜或并发任务导致本地计数漂移
                    let actual_day = Local::now().format("%Y-%m-%d").to_string();
                    let db_sent = mgr
                        .storage
                        .increment_daily_quota(
                            &sender_account_id,
                            &actual_day,
                            DailyQuotaKind::Direct,
                            1,
                        )
                        .unwrap_or_else(|_| {
                            if sender_pool[s_idx].sent_day == actual_day {
                                sender_pool[s_idx].sent_today + 1
                            } else {
                                1
                            }
                        });
                    sender_pool[s_idx].sent_day = actual_day;
                    sender_pool[s_idx].sent_today = db_sent;
                    if use_ledger && !cfg.followup_mode {
                        let _ = mgr.storage.dedup_mark_sent(rec.user_id);
                    }
                    // 若该用户在本地线索池中，记录触达时间、本次命中的话术变体归因并自动推进 new -> contacted（追单模式累加 follow_up_count）
                    let _ = mgr.storage.record_lead_contacted_with_variant(
                        rec.user_id,
                        cfg.followup_mode,
                        Some(&variant_label),
                    );
                    if mgr.storage.get_lead_by_user_id(rec.user_id).ok().flatten().is_some() {
                        let _ = mgr.storage.append_lead_timeline_event(
                            rec.user_id,
                            if cfg.followup_mode { "followup_sent" } else { "direct_sent" },
                            if cfg.followup_mode {
                                "沉默线索自动追单已发出"
                            } else {
                                "私信触达已发出"
                            },
                            &format!("任务「{}」 · 话术：{variant_label}", task.name),
                            &sender_label,
                        );
                    }
                    let final_note = if cfg.followup_mode {
                        format!("[二次追单] {note}")
                    } else {
                        note
                    };
                    mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, "成功", &final_note);
                    mgr.append_log(&sender_phone, &format!("单发 · {rec_label}"), "成功", &final_note);
                    if task.kind == TaskKind::DirectKeyword {
                        mgr.notify_alert(
                            "keyword_hit",
                            format!("关键词命中并已私发 ({})", task.name),
                            format!("目标用户：{rec_label}\n发送账号：{sender_label}"),
                        );
                    }
                    break;
                }
                DirectSendOutcome::Stopped => {
                    mgr.record_item(
                        &task.id,
                        &key,
                        seq,
                        &sender_label,
                        &rec_label,
                        "未完成",
                        "任务已停止，未发送",
                    );
                    break 'recv_loop;
                }
                DirectSendOutcome::Skipped(note) => {
                    mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, "跳过", &note);
                    break;
                }
                DirectSendOutcome::FailedContinue(note) => {
                    sent_any = true;
                    let crm_fb = apply_direct_failure_crm_feedback(
                        &mgr.storage,
                        rec.user_id,
                        &note,
                        &task.name,
                        &sender_label,
                    );
                    let final_note = if let Some(fb) = crm_fb {
                        format!("{note}（{fb}）")
                    } else {
                        note
                    };
                    mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, "失败", &final_note);
                    mgr.append_log(&sender_phone, &format!("单发 · {rec_label}"), "失败", &final_note);
                    break;
                }
                DirectSendOutcome::FloodCooldown { wait_secs, note } => {
                    // 未实际送达：上方已按规则释放防重占位，仅将该号置入定时冷却，立刻由号池其余健康号接力发送本条线索
                    let bounded_wait = wait_secs.min(7 * 86_400);
                    let until = Instant::now()
                        .checked_add(Duration::from_secs(bounded_wait))
                        .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
                    sender_pool[s_idx].retire_state = SenderRetireState::FloodCooldown {
                        until,
                        note: note.clone(),
                    };
                    mgr.record_item(
                        &task.id,
                        &key,
                        seq,
                        &sender_label,
                        &rec_label,
                        "限流等待",
                        &note,
                    );
                    mgr.append_log(&sender_phone, &format!("单发限流冷却 · {rec_label}"), "跳过", &note);
                    let remaining_active = sender_pool
                        .iter()
                        .filter(|e| e.retire_state.is_active())
                        .count();
                    if remaining_active > 0 {
                        mgr.notify_alert(
                            "rate_limit",
                            format!("单发号限流冷却并自动切号 ({sender_label})"),
                            format!("{note}\n当前剩余活跃发送号：{remaining_active} 个，本条目标将由下一健康号继续投递。"),
                        );
                    }
                    continue;
                }
                DirectSendOutcome::StopWithReason(st, note) => {
                    if st != "结果未知" {
                        mgr.record_account_runtime_issue_from_note(&sender_account_id, &note);
                    }
                    mgr.append_log(&sender_phone, &format!("单发 · {rec_label}"), &st, &note);

                    // 仅隔离当前异常发送号并立即释放其长连接租约；若认证失效或冻结同步驱逐全局连接池；有可恢复健康号则无缝接力
                    sender_pool[s_idx].retire_state =
                        SenderRetireState::PermanentFailure(note.clone());
                    if st != "结果未知"
                        && matches!(
                            crate::tasks::classify_runtime_issue_from_note(&note),
                            Some(
                                crate::tasks::AccountRuntimeIssue::AuthInvalid
                                    | crate::tasks::AccountRuntimeIssue::Frozen
                            )
                        )
                    {
                        mgr.invalidate_account_session(&sender_account_id).await;
                    }
                    if !sender_pool[s_idx].same_as_reader {
                        sender_pool[s_idx].lease = None;
                        sender_pool[s_idx].client = None;
                    }
                    // 7×24 热备发送池自动顶替：若配置了热备标签池，拉起新健康号无缝加入发送池接续投递
                    try_recruit_standby_sender(
                        mgr,
                        &cfg.standby_tag,
                        &mut used_sender_ids,
                        &mut sender_pool,
                        &cur_day,
                        &sender_label,
                        "发送阶段",
                        true,
                    );
                    let remaining_recoverable = sender_pool
                        .iter()
                        .filter(|e| !e.retire_state.is_permanent_failure())
                        .count();
                    if remaining_recoverable == 0 {
                        mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, &st, &note);
                        drop(rx);
                        cancel.cancel();
                        for h in producer_handles {
                            let _ = h.await;
                        }
                        let final_st = classify_broadcast_stop_status(&note);
                        let mut t = lock_or_recover(&task_lock).clone();
                        mgr.finish_worker(&mut t, final_st, &note);
                        *task = t;
                        return;
                    }

                    let ev = if note.contains("限流") || note.contains("反垃圾") {
                        "rate_limit"
                    } else {
                        "account_error"
                    };
                    mgr.notify_alert(
                        ev,
                        format!("单发号池自动切换 ({sender_label})"),
                        format!(
                            "原因：{note}\n剩余可用/待恢复发送账号：{remaining_recoverable} 个，任务继续运行。"
                        ),
                    );
                    if should_retry_direct_recipient_on_sender_failover(&st, remaining_recoverable) {
                        // 原发送号明确未发出（掉线/冻结/PEER_FLOOD）：由下一健康号立刻接力重试当前收件人，避免白丢线索
                        mgr.record_item(
                            &task.id,
                            &key,
                            seq,
                            &sender_label,
                            &rec_label,
                            "切号重试",
                            format!("原发送号异常（{note}），已切换号池下一健康号重试"),
                        );
                        continue;
                    }
                    sent_any = true;
                    mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, &st, &note);
                    break;
                }
            }
        }

        {
            let mut t = lock_or_recover(&task_lock);
            mgr.recount_task_from_items(&mut t);
            t.summary = format!(
                "已处理 {} · 成功 {} · 失败/跳过 {}",
                t.processed,
                t.succeeded,
                t.failed + t.skipped
            );
            mgr.save_task_snapshot(&mut t);
        }
    }

    // 必须在向 producer 广播 cancel 前记录是否由用户手动触发取消，
    // 否则有限名单/批量单发在条间休眠期点击「停止」时 `processed == total` 会被误判为「已完成」导致无法断点续跑。
    let user_cancelled = cancel.is_cancelled();
    drop(rx);
    cancel.cancel();
    let mut first_prod_err = None;
    for h in producer_handles {
        if let Ok(Err(e)) = h.await {
            if first_prod_err.is_none() {
                first_prod_err = Some(e);
            }
        }
    }

    *task = lock_or_recover(&task_lock).clone();

    if let Some(prod_err) = first_prod_err {
        let err_s = prod_err.to_string();
        mgr.record_account_runtime_issue_from_note(&reader_acc.id, &err_s);
        let st = classify_broadcast_stop_status(&err_s);
        mgr.finish_worker(task, st, &err_s);
        return;
    }

    mgr.recount_task_from_items(task);
    task.total = task.total.max(task.processed);
    let final_st = direct_task_final_status(is_watch, user_cancelled, task.failed);
    if is_watch {
        mgr.finish_worker(
            task,
            final_st,
            &format!(
                "监控任务已停止：成功 {}，失败 {}，跳过 {}",
                task.succeeded, task.failed, task.skipped
            ),
        );
    } else if user_cancelled {
        mgr.finish_worker(
            task,
            final_st,
            &format!(
                "批量单发已停止：成功 {}，失败 {}，跳过 {}",
                task.succeeded, task.failed, task.skipped
            ),
        );
    } else {
        mgr.finish_worker(
            task,
            final_st,
            &format!(
                "批量单发结束：成功 {}，失败 {}，跳过 {}",
                task.succeeded, task.failed, task.skipped
            ),
        );
    }
}
