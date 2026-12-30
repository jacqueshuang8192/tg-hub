//! 高级增长与运维执行器集合：
//! - [`run_invite_group`]：多号轮询批量拉人进群（集成每日拉人配额护栏、新号折算、隐私跳过与 PEER_FLOOD 切号）
//! - [`run_post_engage`]：定向频道帖子氛围组与互动增温（刷浏览 / 指定 Emoji 表情反应 / 投票 / 讨论区评论）
//! - [`run_spam_appeal`]：受限账号向 `@SpamBot` 一键自动申诉解封
//! - [`run_clean_dialogs`]：回收账号批量清理私聊/机器人/已注销对话（内置 777000 与收藏夹安全保护）

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::Local;
use grammers_client::peer::Peer;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{
    extract_wait_error, is_account_frozen_error, is_auth_invalid_error, is_peer_flood_error,
    safe_invocation_error,
};
use crate::models::{
    DailyQuotaKind, TaskRecord, effective_account_daily_limit,
};
use crate::storage::now_str;
use crate::tasks::TaskManager;
use crate::telegram::account_ops::classify_spambot_reply_detailed;
use crate::telegram::group_ops::load_dialog_map;
use crate::telegram::limiter::{WaitOutcome, pick_interval, request_with_wait, sleep_with_countdown};
use crate::telegram::parser::{MessageSource, parse_message_link, render_spintax};

// ============================================================================
// 1. 批量拉人进群（Group Member Inviter）
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InviteGroupTaskConfig {
    /// 执行拉人的操作账号轮询池（至少 1 个，账号需已在目标群内且具备邀人权限）
    pub account_ids: Vec<String>,
    /// 主目标群组链接或 `@username` 或已加群数字 ID
    #[serde(default)]
    pub group_link: String,
    /// 可选多目标群组列表（填写多个群时将待拉入目标均匀轮换分流至各群，降低单群触发邀人风控概率）
    #[serde(default)]
    pub group_links: Vec<String>,
    /// 目标用户列表（支持 `@username`、`t.me/username`、`+国际手机号`、`TG UID` 及筛号交接令牌 `uid:<id>:ah:<hash>:acc:<aid>`）
    pub targets: Vec<String>,
    /// 单次拉人间隔（秒，默认 20）
    #[serde(default = "default_invite_interval")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
    /// 单账号每日拉人上限（0 表示仅受全局护栏限制；建议 10–30）
    #[serde(default = "default_invite_daily_limit")]
    pub daily_limit_per_account: usize,
    /// 可选热备替补标签池：当拉人操作号触发 PEER_FLOOD / 掉线 / 冻结退役时自动从该标签拉起健康号顶替入池
    #[serde(default)]
    pub standby_tag: String,
    /// 通过 `+手机号` 临时导入通讯录拉群后，是否自动清理该临时通讯录联系人（默认 true）
    #[serde(default = "default_true_invite")]
    pub cleanup_imported_contacts: bool,
    /// 可选：当目标用户因隐私限制拒绝直接拉群（`USER_PRIVACY_RESTRICTED`）时，自动改发一条带 Spintax 的私信邀请文案
    #[serde(default)]
    pub fallback_dm_text: String,
}

fn default_invite_interval() -> u64 {
    20
}
fn default_invite_daily_limit() -> usize {
    20
}
fn default_true_invite() -> bool {
    true
}

pub(crate) fn extract_clean_username(raw: &str) -> Option<String> {
    let mut s = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'
            )
        })
        .trim();
    // 剥离常见项目符号与成对包裹标点，与前端名单解析保持一致
    for bullet in ["- ", "* ", "• ", "· "] {
        if let Some(rest) = s.strip_prefix(bullet) {
            s = rest.trim();
            break;
        }
    }
    s = s
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '（' | '）' | '[' | ']' | '【' | '】' | '<' | '>' | '{' | '}' | '「' | '」' | ',' | '，' | ';' | '；' | '.' | '。' | '!' | '！' | '?' | '？'
            )
        })
        .trim();
    fn strip_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
        let head = input.get(..prefix.len())?;
        if head.eq_ignore_ascii_case(prefix) {
            Some(&input[prefix.len()..])
        } else {
            None
        }
    }
    if let Some(rest) = strip_ci(s, "tg://resolve?") {
        let mut found = None;
        for kv in rest.split('&') {
            if let Some(val) = strip_ci(kv, "domain=") {
                found = Some(val);
                break;
            }
        }
        s = found?;
    } else {
        let had_scheme = s.contains("://");
        if had_scheme {
            s = strip_ci(s, "https://").or_else(|| strip_ci(s, "http://"))?;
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
                .filter(|sub| {
                    !sub.is_empty() && !sub.contains('.') && !sub.eq_ignore_ascii_case("www")
                })
                .map(str::len);
            if let Some(n) = sub_len {
                s = &host_part[..n];
                matched_tg_domain = true;
            }
        }
        if had_scheme && !matched_tg_domain {
            return None;
        }
    }
    s = s.trim_start_matches('@');
    let clean = s
        .split(['/', '?', '#', '&', ',', ' ', '\t'])
        .next()
        .unwrap_or("")
        .trim_end_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | ')' | '）' | ']' | '】' | '>' | '}' | '」' | ',' | '，' | ';' | '；' | '.' | '。'
            )
        })
        .trim();
    let Some(first) = clean.bytes().next() else {
        return None;
    };
    if (4..=32).contains(&clean.len())
        && first.is_ascii_alphabetic()
        && !crate::tasks::workers::is_telegram_reserved_path_segment(clean)
        && clean.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        Some(clean.to_string())
    } else {
        None
    }
}

/// 解析目标群组数字 ID 或私有超级群链接 `t.me/c/<bare_id>[/<msg_id>]`（转换为标准 Bot API `-100<id>` 或保留原始数字 ID）。
pub(crate) fn parse_invite_group_id(raw: &str) -> Option<i64> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '\u{feff}' | '\u{200b}' | '"' | '\'' | '(' | ')' | '（' | '）' | '[' | ']'))
        .trim();
    if let Ok(id) = trimmed.parse::<i64>() {
        return if id != 0 && id != i64::MIN {
            Some(id)
        } else {
            None
        };
    }
    fn strip_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
        let head = input.get(..prefix.len())?;
        if head.eq_ignore_ascii_case(prefix) {
            Some(&input[prefix.len()..])
        } else {
            None
        }
    }
    let mut s = trimmed;
    if s.contains("://") {
        s = strip_ci(s, "https://").or_else(|| strip_ci(s, "http://"))?;
    }
    if let Some(rest) = strip_ci(s, "www.") {
        s = rest;
    }
    for marker in ["t.me/c/", "telegram.me/c/", "telegram.dog/c/"] {
        if let Some(after) = strip_ci(s, marker) {
            let id_part = after.split(['/', '?', '#']).next().unwrap_or("").trim();
            if let Ok(bare) = id_part.parse::<i64>() {
                if bare > 0 {
                    return bare
                        .checked_add(1_000_000_000_000i64)
                        .and_then(|v| v.checked_neg());
                }
            }
            return None;
        }
    }
    None
}

/// 在 `load_dialog_map`（以 Bot API 群 ID 为键）中按原始数字 ID、`-100<id>` 或裸正频道 ID 双向查找目标群 `PeerRef`。
pub(crate) fn lookup_dialog_peer_by_id<T: Copy>(
    map: &HashMap<i64, T>,
    raw_id: i64,
) -> Option<T> {
    if let Some(v) = map.get(&raw_id) {
        return Some(*v);
    }
    if raw_id > 0 {
        if let Some(bot_id) = raw_id
            .checked_add(1_000_000_000_000i64)
            .and_then(|v| v.checked_neg())
        {
            if let Some(v) = map.get(&bot_id) {
                return Some(*v);
            }
        }
        if let Some(neg_id) = raw_id.checked_neg() {
            if let Some(v) = map.get(&neg_id) {
                return Some(*v);
            }
        }
    } else if raw_id < -1_000_000_000_000i64 {
        if let Some(bare) = raw_id
            .checked_add(1_000_000_000_000i64)
            .and_then(|v| v.checked_neg())
        {
            if let Some(v) = map.get(&bare) {
                return Some(*v);
            }
        }
    }
    None
}

/// 判断拉人进群失败是否属于目标用户侧可安全跳过的 RPC 错误（对方已在群、隐私限制、已注销等，不计入任务失败）。
pub(crate) fn classify_invite_target_skip_rpc(rpc_name: &str) -> Option<&'static str> {
    match rpc_name {
        "USER_ALREADY_PARTICIPANT" => Some("对方已在群内，跳过"),
        "USER_PRIVACY_RESTRICTED" => Some("对方开启了禁止被陌生人拉群隐私设置，跳过"),
        "USER_NOT_MUTUAL_CONTACT" => Some("对方限制仅双向联系人可拉群，跳过"),
        "USER_CHANNELS_TOO_MUCH" => Some("对方加群数量已满，跳过"),
        "USER_KICKED" => Some("对方曾被移出该群无法拉入，跳过"),
        "USER_BOT" => Some("机器人不可拉入，跳过"),
        "INPUT_USER_DEACTIVATED" => Some("目标用户已注销，跳过"),
        "USER_ID_INVALID" => Some("目标用户无效或已不存在，跳过"),
        _ => None,
    }
}

/// 判断拉人进群失败是否属于「对方隐私设置拦截，适合改用私信发送进群邀请链接补救」的 RPC 错误。
pub(crate) fn is_invite_privacy_dm_fallback_rpc(rpc_name: &str) -> bool {
    matches!(
        rpc_name,
        "USER_PRIVACY_RESTRICTED" | "USER_NOT_MUTUAL_CONTACT"
    )
}

/// 渲染拉群隐私拦截降级私信文案：支持 `{{group}}`（目标群标识）、`{{group_url}}`（公开群自动补 `https://t.me/...`）与 `{A|B}` Spintax。
pub(crate) fn render_invite_fallback_dm_text(template: &str, group_raw: &str) -> String {
    let clean_group = group_raw.trim();
    let group_url = if clean_group.starts_with("http://") || clean_group.starts_with("https://") {
        clean_group.to_string()
    } else if let Some(uname) = extract_clean_username(clean_group) {
        format!("https://t.me/{uname}")
    } else {
        clean_group.to_string()
    };
    let replaced = template
        .trim()
        .replace("{{group_url}}", &group_url)
        .replace("{{group}}", clean_group);
    render_spintax(&replaced)
}

/// 判断拉人进群失败是否属于目标用户侧「已注销 / 无效 / 机器人」永久不可拉群的 RPC 错误（可自动将 CRM 中的 `new`/`contacted` 线索归档为 `ignored`）。
pub(crate) fn is_invite_permanent_unreachable_rpc(rpc_name: &str) -> bool {
    matches!(
        rpc_name,
        "INPUT_USER_DEACTIVATED" | "USER_ID_INVALID" | "USER_BOT"
    )
}

/// 判断拉人进群发送号侧报错是否属于全群禁言/被踢/私有不可达（写入 7 日 `engage_write_block` 台账；排除仅限邀人权限的 `CHAT_ADMIN_REQUIRED`）。
pub(crate) fn is_invite_group_write_block_rpc(rpc_name: &str) -> bool {
    matches!(
        rpc_name,
        "CHAT_WRITE_FORBIDDEN"
            | "USER_BANNED_IN_CHANNEL"
            | "CHANNEL_BANNED"
            | "CHAT_RESTRICTED"
            | "CHANNEL_PRIVATE"
    )
}

/// 将拉人跳过结果（隐私受限 / 已在目标群 / 注销无效或机器人）自动回写至 CRM 线索池时间线与漏斗状态（绝不降级 `replied`/`converted` 线索）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_invite_skip_crm_feedback(
    storage: &crate::storage::Storage,
    uid: i64,
    rpc_name: &str,
    reason: &str,
    group_raw: &str,
    actor_label: &str,
    role_id_opt: Option<&str>,
    role_mark_lead_tag: &str,
) {
    if uid <= 0 {
        return;
    }
    if is_invite_privacy_dm_fallback_rpc(rpc_name) {
        record_invite_crm_outcome(
            storage,
            uid,
            group_raw,
            actor_label,
            role_id_opt,
            role_mark_lead_tag,
            false,
            Some(reason),
        );
        return;
    }
    let Ok(Some(lead)) = storage.get_lead_by_user_id(uid) else {
        return;
    };
    if is_invite_permanent_unreachable_rpc(rpc_name) {
        if matches!(lead.status.as_str(), "new" | "contacted") {
            let _ = storage.update_lead_crm(uid, Some("ignored"), None, None);
        }
        let _ = storage.append_lead_timeline_event(
            uid,
            "invite_unreachable",
            "拉群永久不可达 · 已自动归档",
            &format!("目标群：{group_raw} · {reason} ({rpc_name})"),
            actor_label,
        );
    } else if rpc_name == "USER_ALREADY_PARTICIPANT" {
        let _ = storage.advance_lead_status_if_present(uid, "contacted");
        if !role_mark_lead_tag.is_empty() {
            let _ = storage.update_lead_crm(uid, None, Some(role_mark_lead_tag), None);
        }
        let _ = storage.append_lead_timeline_event(
            uid,
            "invite_already_in_group",
            "客户已在目标群内",
            &format!("目标群：{group_raw}"),
            actor_label,
        );
    }
}

/// 将拉群结果（成功入群 / 隐私受限待私信补邀）同步写入 CRM 线索池时间线（仅当客户已在 CRM 池中时写入，零噪音）。
pub(crate) fn record_invite_crm_outcome(
    storage: &crate::storage::Storage,
    uid: i64,
    group_raw: &str,
    actor_label: &str,
    role_id_opt: Option<&str>,
    role_mark_lead_tag: &str,
    invited_ok: bool,
    privacy_reason: Option<&str>,
) {
    if uid <= 0 {
        return;
    }
    let has_lead = storage.get_lead_by_user_id(uid).ok().flatten().is_some();
    if invited_ok {
        if role_id_opt.is_some() || !role_mark_lead_tag.is_empty() || has_lead {
            let _ = storage.advance_lead_status_if_present(uid, "contacted");
            if !role_mark_lead_tag.is_empty() {
                let _ = storage.update_lead_crm(uid, None, Some(role_mark_lead_tag), None);
            }
            if has_lead {
                let (ev_type, ev_title) = if role_id_opt.is_some() {
                    ("role_invited", "拉群专员成功拉入目标群")
                } else {
                    ("group_invited", "批量拉群成功拉入目标群")
                };
                let _ = storage.append_lead_timeline_event(
                    uid,
                    ev_type,
                    ev_title,
                    &format!("目标群：{group_raw}"),
                    actor_label,
                );
            }
        }
    } else if let Some(reason) = privacy_reason {
        if has_lead {
            let _ = storage.append_lead_timeline_event(
                uid,
                "invite_privacy_skipped",
                "拉群受隐私限制 · 待私信补发群链接",
                &format!("目标群：{group_raw} · {reason}"),
                actor_label,
            );
        }
    }
}

/// 保序去重并清洗账号 ID 列表，防止重复账号造成重复连接槽位或 `task.total` 虚高卡住进度条。
pub(crate) fn dedup_account_ids_ordered(raw: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for id in raw {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 判断拉人进群失败是否属于发送号侧确定性退役错误（可安全切换至池内其他健康号重试当前目标，不含超时/不确定网络错误）。
pub(crate) fn is_invite_sender_retire_error(err: &grammers_mtsender::InvocationError) -> bool {
    let rpc_name = match err {
        grammers_mtsender::InvocationError::Rpc(r) => r.name.as_str(),
        _ => "",
    };
    is_peer_flood_error(err)
        || is_auth_invalid_error(err)
        || is_account_frozen_error(err)
        || matches!(
            rpc_name,
            "CHAT_ADMIN_REQUIRED"
                | "CHAT_WRITE_FORBIDDEN"
                | "USER_BANNED_IN_CHANNEL"
                | "CHANNEL_BANNED"
                | "CHANNEL_PRIVATE"
                | "USER_NOT_PARTICIPANT"
                | "CHAT_RESTRICTED"
        )
}

/// 为单个拉群操作账号解析其可访问的目标群列表（支持数字群 ID 与公开 `@username` 混合多群配置）。
async fn resolve_inviter_target_peers(
    mgr: &Arc<TaskManager>,
    acc: &crate::models::AccountRecord,
    lease: &crate::telegram::history_ops::AccountSessionLease,
    target_groups: &[String],
    cancel: &CancellationToken,
) -> HashMap<String, PeerRef> {
    let mut resolved = HashMap::new();
    let needs_dialogs = target_groups.iter().any(|g| parse_invite_group_id(g).is_some());
    let mut dialog_peers: Option<HashMap<i64, PeerRef>> = None;

    if needs_dialogs {
        match load_dialog_map(lease.client(), cancel).await {
            Ok(m) => {
                dialog_peers = Some(m.into_iter().map(|(k, (_, p))| (k, p)).collect());
            }
            Err(e) => {
                if cancel.is_cancelled() {
                    return resolved;
                }
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                if matches!(
                    crate::tasks::classify_runtime_issue_from_note(&err_str),
                    Some(
                        crate::tasks::AccountRuntimeIssue::AuthInvalid
                            | crate::tasks::AccountRuntimeIssue::Frozen
                    )
                ) {
                    lease.invalidate().await;
                    return resolved;
                }
                mgr.append_log(&acc.phone, "批量拉人进群", "失败", &err_str);
            }
        }
    }

    for g in target_groups {
        if cancel.is_cancelled() {
            break;
        }
        if let Some(gid) = parse_invite_group_id(g) {
            if let Some(ref map) = dialog_peers {
                if let Some(p) = lookup_dialog_peer_by_id(map, gid) {
                    resolved.insert(g.clone(), p);
                }
            }
        } else if let Some(uname) = extract_clean_username(g) {
            match tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = tokio::time::timeout(
                    Duration::from_secs(15),
                    lease.client().resolve_username(&uname),
                ) => res,
            } {
                Ok(Ok(Some(peer))) if matches!(peer, Peer::Group(_) | Peer::Channel(_)) => {
                    if let Some(pref) = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        res = tokio::time::timeout(Duration::from_secs(10), peer.to_ref()) => {
                            res.ok().and_then(|r| r.ok()).flatten()
                        }
                    } {
                        resolved.insert(g.clone(), pref);
                    }
                }
                Ok(Err(e)) => {
                    let err_str = safe_invocation_error(&e);
                    mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        lease.invalidate().await;
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    resolved
}

pub(crate) async fn run_invite_group(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: InviteGroupTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("拉人进群配置损坏: {e}"));
            return;
        }
    };
    let unique_account_ids = dedup_account_ids_ordered(&cfg.account_ids);
    let mut target_groups_raw: Vec<String> = Vec::new();
    let mut seen_grp = HashSet::new();
    for g in std::iter::once(cfg.group_link.as_str()).chain(cfg.group_links.iter().map(String::as_str)) {
        let clean = g.trim();
        if !clean.is_empty() && seen_grp.insert(clean.to_ascii_lowercase()) {
            target_groups_raw.push(clean.to_string());
        }
    }
    if unique_account_ids.is_empty() || cfg.targets.is_empty() || target_groups_raw.is_empty() {
        mgr.finish_worker(task, "异常结束", "缺少操作账号、目标群组或被邀请用户名单");
        return;
    }
    task.total = cfg.targets.len();
    mgr.save_task_snapshot(task);

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let mut acc_map = super::load_account_map(mgr);
    let mut today_str = Local::now().format("%Y-%m-%d").to_string();
    let now_dt = Local::now().naive_local();
    let mut today_counts: HashMap<String, usize> = mgr
        .storage
        .get_daily_quotas_for_day(&today_str)
        .unwrap_or_default()
        .into_iter()
        .map(|(k, v)| (k, v.group_invites))
        .collect();

    struct InviterSlot {
        account_id: String,
        phone: String,
        label: String,
        /// 用 `Option` 包裹租约，操作号退役时立即释放长连接避免多小时任务期间阻塞连接池驱逐或代理修改
        lease: Option<crate::telegram::history_ops::AccountSessionLease>,
        /// 该账号已解析的各目标群 PeerRef（键为 `target_groups_raw` 原始标识）
        target_peers: HashMap<String, PeerRef>,
        /// 惰性缓存的通讯录 `(user_id -> access_hash)`（仅在按纯 UID 拉群时每号拉取一次）
        contacts_cache: Option<HashMap<i64, i64>>,
        effective_limit: usize,
        retired: Option<String>,
    }

    let mut used_account_ids: HashSet<String> = unique_account_ids.iter().cloned().collect();
    let standby_tag_clean = cfg.standby_tag.trim().trim_start_matches('#').trim().to_string();
    let mut pool: Vec<InviterSlot> = Vec::new();
    for aid in &unique_account_ids {
        if cancel.is_cancelled() {
            break;
        }
        let Some(acc) = acc_map.get(aid) else {
            continue;
        };
        let lease = match tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            res = mgr.acquire_account_session(acc, &settings) => res,
        } {
            Ok(l) => l,
            Err(e) => {
                if cancel.is_cancelled() {
                    break;
                }
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                mgr.append_log(&acc.phone, "批量拉人进群", "失败", &err_str);
                continue;
            }
        };
        if cancel.is_cancelled() {
            break;
        }
        let target_peers =
            resolve_inviter_target_peers(mgr, acc, &lease, &target_groups_raw, cancel).await;
        if target_peers.is_empty() {
            mgr.append_log(
                &acc.phone,
                "批量拉人进群",
                "跳过",
                &format!("账号未能解析或尚未加入任一目标群组（{}）", target_groups_raw.join("、")),
            );
            continue;
        }
        let effective_limit = effective_account_daily_limit(
            cfg.daily_limit_per_account,
            settings.global_daily_invite_limit,
            acc,
            &settings,
            now_dt,
        );
        pool.push(InviterSlot {
            account_id: acc.id.clone(),
            phone: acc.phone.clone(),
            label: acc.display_label(),
            lease: Some(lease),
            target_peers,
            contacts_cache: None,
            effective_limit,
            retired: None,
        });
    }

    // 若初始操作号全部连接失败或未进目标群，且配置了热备标签池，启动阶段即自动拉起最多 3 个健康热备号接管任务
    if pool.is_empty() && !standby_tag_clean.is_empty() && !cancel.is_cancelled() {
        for _init_sb_try in 0..6 {
            if cancel.is_cancelled() || pool.len() >= 3 {
                break;
            }
            let Some(standby_acc) = super::pick_standby_account(
                &mgr.storage,
                &standby_tag_clean,
                &used_account_ids,
            ) else {
                break;
            };
            used_account_ids.insert(standby_acc.id.clone());
            let sb_limit = effective_account_daily_limit(
                cfg.daily_limit_per_account,
                settings.global_daily_invite_limit,
                &standby_acc,
                &settings,
                now_dt,
            );
            let sb_used = today_counts.get(&standby_acc.id).copied().unwrap_or(0);
            if sb_limit > 0 && sb_used >= sb_limit {
                continue;
            }
            let sb_lease = match tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = mgr.acquire_account_session(&standby_acc, &settings) => res,
            } {
                Ok(l) => l,
                Err(e) => {
                    let err_str = e.to_string();
                    mgr.record_account_runtime_issue_from_note(&standby_acc.id, &err_str);
                    mgr.append_log(&standby_acc.phone, "拉人热备接管", "失败", &err_str);
                    continue;
                }
            };
            let sb_peers =
                resolve_inviter_target_peers(mgr, &standby_acc, &sb_lease, &target_groups_raw, cancel)
                    .await;
            if sb_peers.is_empty() {
                mgr.append_log(
                    &standby_acc.phone,
                    "拉人热备接管",
                    "跳过",
                    &format!("热备号未能解析或未加入目标群组（{}）", target_groups_raw.join("、")),
                );
                continue;
            }
            let sb_label = standby_acc.display_label();
            mgr.append_log(
                &standby_acc.phone,
                "拉人热备接管",
                "成功",
                &format!("初始操作号不可用，启动阶段已从热备池 #{standby_tag_clean} 接管：{sb_label}"),
            );
            acc_map.insert(standby_acc.id.clone(), standby_acc.clone());
            pool.push(InviterSlot {
                account_id: standby_acc.id.clone(),
                phone: standby_acc.phone.clone(),
                label: sb_label,
                lease: Some(sb_lease),
                target_peers: sb_peers,
                contacts_cache: None,
                effective_limit: sb_limit,
                retired: None,
            });
        }
    }

    if cancel.is_cancelled() {
        mgr.finish_worker(task, "已停止", "批量拉人进群在初始化阶段已手动停止");
        return;
    }
    if pool.is_empty() {
        mgr.finish_worker(
            task,
            "异常结束",
            "所选操作号及热备池均无法连接或未能解析目标群组（请确认号已进群并填写正确 @群用户名 或群 ID）",
        );
        return;
    }

    let mut rr_cursor = 0usize;
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());
    // 若该拉群任务由「账号角色矩阵 · 拉群专员」发起，提取关联角色元数据以实现跨天防重拉与 CRM 状态/标签回写
    let role_id_opt: Option<String> = task
        .config
        .get("role_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let role_mark_lead_tag: String = task
        .config
        .get("role_mark_lead_tag")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    for (idx, raw_target) in cfg.targets.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let item_key = format!("inv:{idx}:{}", raw_target.trim().to_ascii_lowercase());
        if skip_keys.contains(&item_key) {
            continue;
        }

        // 跨午夜自动重置当日拉人配额并按新日期重算新号保护档位
        let cur_now = Local::now().naive_local();
        let cur_day = cur_now.format("%Y-%m-%d").to_string();
        if cur_day != today_str {
            today_str = cur_day;
            today_counts = mgr
                .storage
                .get_daily_quotas_for_day(&today_str)
                .unwrap_or_default()
                .into_iter()
                .map(|(k, v)| (k, v.group_invites))
                .collect();
            for slot in &mut pool {
                if let Some(acc) = acc_map.get(&slot.account_id) {
                    slot.effective_limit = effective_account_daily_limit(
                        cfg.daily_limit_per_account,
                        settings.global_daily_invite_limit,
                        acc,
                        &settings,
                        cur_now,
                    );
                }
            }
        }

        let Some(parsed_target) = super::phone_resolve_tasks::parse_invite_target_entry(raw_target)
        else {
            let fallback_lbl = pool
                .iter()
                .find(|s| s.retired.is_none())
                .or_else(|| pool.first())
                .map(|s| s.label.as_str())
                .unwrap_or("-");
            seq += 1;
            mgr.record_item(
                &task.id,
                &item_key,
                seq,
                fallback_lbl,
                raw_target,
                "跳过",
                "无效拉群目标（支持 @用户名、t.me/username、+国际手机号 或 TG UID）",
            );
            mgr.recount_task_from_items(task);
            task.summary = format!(
                "拉人进度 {}/{}：成功 {} / 失败 {} / 跳过 {}",
                task.processed, task.total, task.succeeded, task.failed, task.skipped
            );
            mgr.save_task_snapshot(task);
            continue;
        };

        let target_label = parsed_target.display_label();
        let role_target_token = match &parsed_target {
            super::phone_resolve_tasks::InviteTargetKind::Username(u) => u.clone(),
            super::phone_resolve_tasks::InviteTargetKind::Phone(p) => p.clone(),
            super::phone_resolve_tasks::InviteTargetKind::UserId { uid, .. } => uid.to_string(),
        };
        // 多群模式下按序号均匀轮换分配目标群，若无账号拥有该群则回退到有存活号覆盖的群
        let preferred_group = &target_groups_raw[idx % target_groups_raw.len()];
        let group_raw: &str = if pool
            .iter()
            .any(|s| s.retired.is_none() && s.target_peers.contains_key(preferred_group))
        {
            preferred_group.as_str()
        } else {
            target_groups_raw
                .iter()
                .find(|g| pool.iter().any(|s| s.retired.is_none() && s.target_peers.contains_key(*g)))
                .map(String::as_str)
                .unwrap_or(preferred_group.as_str())
        };

        let preferred_acc_id_opt: Option<&str> = match &parsed_target {
            super::phone_resolve_tasks::InviteTargetKind::UserId {
                preferred_account_id,
                ..
            } => preferred_account_id.as_deref(),
            _ => None,
        };

        // 支持多操作号无缝故障切换 + 热备标签池自动补位
        let max_failover_attempts =
            (pool.len() + if standby_tag_clean.is_empty() { 0 } else { 10 }).max(1);
        let mut target_done = false;
        let mut stopped_during_target = false;
        let mut last_failover_err: Option<(String, String)> = None;
        let mut tried_slots_for_uid: HashSet<String> = HashSet::new();

        for _attempt in 0..max_failover_attempts {
            if cancel.is_cancelled() {
                stopped_during_target = true;
                break;
            }
            let mut chosen_idx: Option<usize> = None;
            // 若该纯 UID 来自某个筛号原账号，优先路由给原账号（天然持有其 access_hash）
            if let Some(pref_aid) = preferred_acc_id_opt {
                if !tried_slots_for_uid.contains(pref_aid) {
                    if let Some(pos) = pool.iter().position(|s| {
                        s.account_id == pref_aid
                            && s.retired.is_none()
                            && s.target_peers.contains_key(group_raw)
                            && (s.effective_limit == 0
                                || today_counts.get(&s.account_id).copied().unwrap_or(0)
                                    < s.effective_limit)
                    }) {
                        chosen_idx = Some(pos);
                    }
                }
            }
            if chosen_idx.is_none() {
                for step in 0..pool.len() {
                    let cand = (rr_cursor + step) % pool.len();
                    let slot = &pool[cand];
                    if slot.retired.is_some()
                        || !slot.target_peers.contains_key(group_raw)
                        || tried_slots_for_uid.contains(&slot.account_id)
                    {
                        continue;
                    }
                    let used = today_counts.get(&slot.account_id).copied().unwrap_or(0);
                    if slot.effective_limit > 0 && used >= slot.effective_limit {
                        continue;
                    }
                    chosen_idx = Some(cand);
                    rr_cursor = (cand + 1) % pool.len();
                    break;
                }
            }

            // 若当前存活池已无可用操作号且配置了热备标签池，尝试自动从热备池拉起健康未用账号顶替入池
            if chosen_idx.is_none() && !standby_tag_clean.is_empty() && tried_slots_for_uid.is_empty() {
                for _recruit_try in 0..5 {
                    if cancel.is_cancelled() {
                        stopped_during_target = true;
                        break;
                    }
                    let Some(standby_acc) = super::pick_standby_account(
                        &mgr.storage,
                        &standby_tag_clean,
                        &used_account_ids,
                    ) else {
                        break;
                    };
                    used_account_ids.insert(standby_acc.id.clone());
                    let sb_limit = effective_account_daily_limit(
                        cfg.daily_limit_per_account,
                        settings.global_daily_invite_limit,
                        &standby_acc,
                        &settings,
                        cur_now,
                    );
                    let sb_used = today_counts.get(&standby_acc.id).copied().unwrap_or(0);
                    if sb_limit > 0 && sb_used >= sb_limit {
                        continue;
                    }
                    let sb_lease = match tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            stopped_during_target = true;
                            break;
                        }
                        res = mgr.acquire_account_session(&standby_acc, &settings) => res,
                    } {
                        Ok(l) => l,
                        Err(e) => {
                            let err_str = e.to_string();
                            mgr.record_account_runtime_issue_from_note(&standby_acc.id, &err_str);
                            mgr.append_log(&standby_acc.phone, "拉人热备接管", "失败", &err_str);
                            continue;
                        }
                    };
                    let sb_peers = resolve_inviter_target_peers(
                        mgr,
                        &standby_acc,
                        &sb_lease,
                        &target_groups_raw,
                        cancel,
                    )
                    .await;
                    if !sb_peers.contains_key(group_raw) {
                        mgr.append_log(
                            &standby_acc.phone,
                            "拉人热备接管",
                            "跳过",
                            &format!("热备号未能解析或未加入目标群组 {group_raw}"),
                        );
                        continue;
                    }
                    let sb_label = standby_acc.display_label();
                    mgr.append_log(
                        &standby_acc.phone,
                        "拉人热备接管",
                        "成功",
                        &format!("已从热备池 #{standby_tag_clean} 自动顶替入池：{sb_label}"),
                    );
                    let new_idx = pool.len();
                    acc_map.insert(standby_acc.id.clone(), standby_acc.clone());
                    pool.push(InviterSlot {
                        account_id: standby_acc.id.clone(),
                        phone: standby_acc.phone.clone(),
                        label: sb_label,
                        lease: Some(sb_lease),
                        target_peers: sb_peers,
                        contacts_cache: None,
                        effective_limit: sb_limit,
                        retired: None,
                    });
                    chosen_idx = Some(new_idx);
                    rr_cursor = (new_idx + 1) % pool.len();
                    break;
                }
                if stopped_during_target {
                    break;
                }
            }

            let Some(pidx) = chosen_idx else {
                // 若只是纯 UID 在所有存活号通讯录中均未命中，仅跳过该条而不中止整场任务
                if !tried_slots_for_uid.is_empty() {
                    let fallback_lbl = pool
                        .iter()
                        .find(|s| s.retired.is_none())
                        .map(|s| s.label.as_str())
                        .unwrap_or("-");
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        fallback_lbl,
                        &target_label,
                        "跳过",
                        "所选操作号通讯录中未找到该 UID（纯 UID 拉群需由原筛号账号执行或直接传入 +手机号）",
                    );
                    target_done = true;
                    break;
                }
                if let Some((prev_lbl, prev_note)) = last_failover_err.take() {
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &prev_lbl,
                        &target_label,
                        "失败",
                        &prev_note,
                    );
                    mgr.recount_task_from_items(task);
                }
                let any_daily_capped = pool.iter().any(|s| s.retired.is_none());
                if any_daily_capped {
                    mgr.finish_worker(
                        task,
                        "已达每日上限",
                        &format!(
                            "所有存活操作号均已达今日拉人上限：成功 {} / 失败 {} / 跳过 {}",
                            task.succeeded, task.failed, task.skipped
                        ),
                    );
                } else {
                    let first_reason = pool
                        .iter()
                        .filter_map(|s| s.retired.as_deref())
                        .next()
                        .unwrap_or("所有操作号均已受限或掉线");
                    let stop_st = super::broadcast_tasks::classify_broadcast_stop_status(first_reason);
                    mgr.finish_worker(
                        task,
                        stop_st,
                        &format!(
                            "所有操作号均已受限隔离（{first_reason}）：成功 {} / 失败 {} / 跳过 {}",
                            task.succeeded, task.failed, task.skipped
                        ),
                    );
                }
                return;
            };

            let slot = &mut pool[pidx];
            let Some(client) = slot.lease.as_ref().map(|l| l.client().clone()) else {
                slot.retired = Some("操作号连接已释放".into());
                continue;
            };
            let Some(&slot_target_peer) = slot.target_peers.get(group_raw) else {
                continue;
            };
            let tkey = format!("inv:{}", group_raw);

            // 解析目标用户 -> (InputUser, Option<InputPeer> 供隐私降级私信, Option<i64> UID, bool 是否临时导入的手机号联系人)
            let mut resolved_user_uid: Option<i64> = None;
            let mut resolved_input_user: Option<tl::enums::InputUser> = None;
            let mut resolved_dm_peer: Option<tl::enums::InputPeer> = None;
            let mut imported_temp_contact_for_cleanup: Option<tl::enums::InputUser> = None;
            let mut imported_temp_phone_for_cleanup: Option<String> = None;

            match &parsed_target {
                super::phone_resolve_tasks::InviteTargetKind::Username(uname) => {
                    let resolve_res = request_with_wait(
                        &mgr.limiter,
                        &slot.account_id,
                        &tkey,
                        cancel,
                        |wlabel, rem| {
                            if rem > 0 {
                                task.countdown = format!("{wlabel} {rem}s");
                                mgr.emit_task_countdown(task);
                            }
                        },
                        || {
                            let c = client.clone();
                            let u_c = uname.clone();
                            async move { c.resolve_username(&u_c).await }
                        },
                    )
                    .await;
                    task.countdown.clear();
                    match resolve_res {
                        Ok(Some(Peer::User(u))) => {
                            if u.is_self() || u.is_bot() || u.deleted() {
                                let skip_msg = if u.is_self() {
                                    "目标为当前操作号自身，跳过"
                                } else if u.is_bot() {
                                    "机器人不可拉入，跳过"
                                } else {
                                    "目标用户已注销，跳过"
                                };
                                seq += 1;
                                mgr.record_item(
                                    &task.id,
                                    &item_key,
                                    seq,
                                    &slot.label,
                                    &target_label,
                                    "跳过",
                                    skip_msg,
                                );
                                target_done = true;
                                break;
                            }
                            resolved_user_uid = u.id().bare_id();
                            let pref_opt = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    stopped_during_target = true;
                                    break;
                                }
                                res = tokio::time::timeout(Duration::from_secs(10), u.to_ref()) => {
                                    res.ok().and_then(|r| r.ok()).flatten()
                                }
                            };
                            if let Some(pref) = pref_opt {
                                resolved_input_user = Some(pref.into());
                                resolved_dm_peer = Some(pref.into());
                            }
                        }
                        Ok(_) => {}
                        Err(WaitOutcome::Stopped) => {
                            stopped_during_target = true;
                            break;
                        }
                        Err(WaitOutcome::Error(e)) => {
                            let note = safe_invocation_error(&e);
                            mgr.record_account_runtime_issue_from_note(&slot.account_id, &note);
                            if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                if let Some(l) = slot.lease.take() {
                                    l.invalidate().await;
                                }
                            }
                            if is_invite_sender_retire_error(&e) {
                                slot.retired = Some(note.clone());
                                slot.lease = None;
                                mgr.append_log(
                                    &slot.phone,
                                    "批量拉人进群",
                                    "失败",
                                    &format!("操作号触发退役隔离，尝试切换其他健康号重试 {target_label}：{note}"),
                                );
                                last_failover_err = Some((slot.label.clone(), note));
                                continue;
                            }
                            seq += 1;
                            mgr.record_item(&task.id, &item_key, seq, &slot.label, &target_label, "失败", &note);
                            target_done = true;
                            break;
                        }
                    }
                    if resolved_input_user.is_none() {
                        seq += 1;
                        mgr.record_item(
                            &task.id,
                            &item_key,
                            seq,
                            &slot.label,
                            &target_label,
                            "跳过",
                            "未找到对应个人用户（用户名不存在或为频道/群组）",
                        );
                        target_done = true;
                        break;
                    }
                }

                super::phone_resolve_tasks::InviteTargetKind::Phone(phone) => {
                    let imp_res = request_with_wait(
                        &mgr.limiter,
                        &slot.account_id,
                        &tkey,
                        cancel,
                        |wlabel, rem| {
                            if rem > 0 {
                                task.countdown = format!("{wlabel} {rem}s");
                                mgr.emit_task_countdown(task);
                            }
                        },
                        || {
                            let c = client.clone();
                            let p_clone = phone.clone();
                            async move {
                                let req = tl::functions::contacts::ImportContacts {
                                    contacts: vec![tl::enums::InputContact::InputPhoneContact(
                                        tl::types::InputPhoneContact {
                                            client_id: chrono::Utc::now().timestamp_millis(),
                                            phone: p_clone,
                                            first_name: "Invite".to_string(),
                                            last_name: String::new(),
                                            note: None,
                                        },
                                    )],
                                };
                                c.invoke(&req).await
                            }
                        },
                    )
                    .await;
                    task.countdown.clear();
                    match imp_res {
                        Ok(tl::enums::contacts::ImportedContacts::Contacts(imported)) => {
                            let matched_usr = imported.users.into_iter().find_map(|u| match u {
                                tl::enums::User::User(usr) if !usr.deleted && !usr.bot && !usr.is_self => Some(usr),
                                _ => None,
                            });
                            if let Some(usr) = matched_usr {
                                if let Some(ah) = usr.access_hash {
                                    resolved_user_uid = Some(usr.id);
                                    let iu = tl::enums::InputUser::User(tl::types::InputUser {
                                        user_id: usr.id,
                                        access_hash: ah,
                                    });
                                    resolved_input_user = Some(iu.clone());
                                    resolved_dm_peer = Some(tl::enums::InputPeer::User(
                                        tl::types::InputPeerUser {
                                            user_id: usr.id,
                                            access_hash: ah,
                                        },
                                    ));
                                    if cfg.cleanup_imported_contacts {
                                        imported_temp_contact_for_cleanup = Some(iu);
                                        imported_temp_phone_for_cleanup = Some(phone.clone());
                                    }
                                }
                            } else if !imported.retry_contacts.is_empty() {
                                seq += 1;
                                mgr.record_item(
                                    &task.id,
                                    &item_key,
                                    seq,
                                    &slot.label,
                                    &target_label,
                                    "失败",
                                    "手机号导入触发 Telegram 频控（retry_contacts），可稍后重跑失败项",
                                );
                                target_done = true;
                                break;
                            }
                        }
                        Err(WaitOutcome::Stopped) => {
                            stopped_during_target = true;
                            break;
                        }
                        Err(WaitOutcome::Error(e)) => {
                            let note = safe_invocation_error(&e);
                            mgr.record_account_runtime_issue_from_note(&slot.account_id, &note);
                            if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                if let Some(l) = slot.lease.take() {
                                    l.invalidate().await;
                                }
                            }
                            if is_invite_sender_retire_error(&e) {
                                slot.retired = Some(note.clone());
                                slot.lease = None;
                                last_failover_err = Some((slot.label.clone(), note));
                                continue;
                            }
                            seq += 1;
                            mgr.record_item(&task.id, &item_key, seq, &slot.label, &target_label, "失败", &note);
                            target_done = true;
                            break;
                        }
                    }
                    if resolved_input_user.is_none() {
                        seq += 1;
                        mgr.record_item(
                            &task.id,
                            &item_key,
                            seq,
                            &slot.label,
                            &target_label,
                            "跳过",
                            "该手机号未注册 Telegram 或用户已隐藏手机号查找",
                        );
                        target_done = true;
                        break;
                    }
                }

                super::phone_resolve_tasks::InviteTargetKind::UserId {
                    uid,
                    access_hash,
                    preferred_account_id,
                } => {
                    resolved_user_uid = Some(*uid);
                    let direct_ah = if let Some(ah) = *access_hash {
                        match preferred_account_id.as_deref() {
                            Some(pref_aid) if pref_aid != slot.account_id => None,
                            _ => Some(ah),
                        }
                    } else {
                        None
                    };
                    let effective_ah = if let Some(ah) = direct_ah {
                        Some(ah)
                    } else {
                        if slot.contacts_cache.is_none() {
                            let mut map = HashMap::new();
                            if let Ok(Ok(tl::enums::contacts::Contacts::Contacts(cs))) =
                                tokio::time::timeout(
                                    Duration::from_secs(15),
                                    client.invoke(&tl::functions::contacts::GetContacts { hash: 0 }),
                                )
                                .await
                            {
                                for u in cs.users {
                                    if let tl::enums::User::User(usr) = u {
                                        if let Some(ah) = usr.access_hash {
                                            map.insert(usr.id, ah);
                                        }
                                    }
                                }
                            }
                            slot.contacts_cache = Some(map);
                        }
                        slot.contacts_cache.as_ref().and_then(|m| m.get(uid).copied())
                    };
                    if let Some(ah) = effective_ah {
                        resolved_input_user = Some(tl::enums::InputUser::User(
                            tl::types::InputUser {
                                user_id: *uid,
                                access_hash: ah,
                            },
                        ));
                        resolved_dm_peer = Some(tl::enums::InputPeer::User(
                            tl::types::InputPeerUser {
                                user_id: *uid,
                                access_hash: ah,
                            },
                        ));
                    } else {
                        tried_slots_for_uid.insert(slot.account_id.clone());
                        continue;
                    }
                }
            }

            let Some(input_user) = resolved_input_user else {
                continue;
            };
            let input_peer: tl::enums::InputPeer = slot_target_peer.into();

            let inv_res = request_with_wait(
                &mgr.limiter,
                &slot.account_id,
                &tkey,
                cancel,
                |label, rem| {
                    if rem > 0 {
                        task.countdown = format!("{label} {rem}s");
                        mgr.emit_task_countdown(task);
                    }
                },
                || {
                    let c = client.clone();
                    let ip = input_peer.clone();
                    let iu = input_user.clone();
                    async move {
                        match ip {
                            tl::enums::InputPeer::Channel(ch) => {
                                let req = tl::functions::channels::InviteToChannel {
                                    channel: tl::enums::InputChannel::Channel(
                                        tl::types::InputChannel {
                                            channel_id: ch.channel_id,
                                            access_hash: ch.access_hash,
                                        },
                                    ),
                                    users: vec![iu],
                                };
                                c.invoke(&req).await.map(|_| ())
                            }
                            tl::enums::InputPeer::Chat(chat) => {
                                let req = tl::functions::messages::AddChatUser {
                                    chat_id: chat.chat_id,
                                    user_id: iu,
                                    fwd_limit: 50,
                                };
                                c.invoke(&req).await.map(|_| ())
                            }
                            _ => Err(grammers_mtsender::InvocationError::Dropped(
                                "目标不是有效的群组或频道",
                            )),
                        }
                    }
                },
            )
            .await;
            task.countdown.clear();

            // 清理通过 +手机号 临时导入的联系人（同时清理已匹配联系人与云端号码队列）
            if let Some(cleanup_iu) = imported_temp_contact_for_cleanup {
                let _ = tokio::time::timeout(
                    Duration::from_secs(10),
                    client.invoke(&tl::functions::contacts::DeleteContacts {
                        id: vec![cleanup_iu],
                    }),
                )
                .await;
            }
            if let Some(cleanup_phone) = imported_temp_phone_for_cleanup {
                let _ = tokio::time::timeout(
                    Duration::from_secs(10),
                    client.invoke(&tl::functions::contacts::DeleteByPhones {
                        phones: vec![cleanup_phone],
                    }),
                )
                .await;
            }

            match inv_res {
                Ok(()) => {
                    seq += 1;
                    let actual_now = Local::now().naive_local();
                    let actual_day = actual_now.format("%Y-%m-%d").to_string();
                    let slot_acc_id = slot.account_id.clone();
                    let slot_label = slot.label.clone();
                    let slot_phone = slot.phone.clone();
                    if actual_day != today_str {
                        today_str = actual_day;
                        today_counts = mgr
                            .storage
                            .get_daily_quotas_for_day(&today_str)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|(k, v)| (k, v.group_invites))
                            .collect();
                        for s in &mut pool {
                            if let Some(acc) = acc_map.get(&s.account_id) {
                                s.effective_limit = effective_account_daily_limit(
                                    cfg.daily_limit_per_account,
                                    settings.global_daily_invite_limit,
                                    acc,
                                    &settings,
                                    actual_now,
                                );
                            }
                        }
                    }
                    let cur = mgr
                        .storage
                        .increment_daily_quota(
                            &slot_acc_id,
                            &today_str,
                            DailyQuotaKind::GroupInvite,
                            1,
                        )
                        .unwrap_or_else(|_| today_counts.get(&slot_acc_id).copied().unwrap_or(0) + 1);
                    today_counts.insert(slot_acc_id, cur);
                    let group_note = if target_groups_raw.len() > 1 {
                        format!("已邀请进入 {group_raw}（今日已拉 {cur} 人）")
                    } else {
                        format!("已邀请进群（今日已拉 {cur} 人）")
                    };
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &slot_label,
                        &target_label,
                        "成功",
                        &group_note,
                    );
                    mgr.append_log(
                        &slot_phone,
                        "批量拉人进群",
                        "成功",
                        &format!("邀请 {target_label} 进入 {group_raw}"),
                    );
                    if let Some(ref rid) = role_id_opt {
                        let _ = mgr
                            .storage
                            .record_role_invite_attempt(rid, group_raw, &role_target_token);
                    }
                    if let Some(uid) = resolved_user_uid.filter(|&id| id > 0) {
                        record_invite_crm_outcome(
                            &mgr.storage,
                            uid,
                            group_raw,
                            &slot_label,
                            role_id_opt.as_deref(),
                            &role_mark_lead_tag,
                            true,
                            None,
                        );
                    }
                    target_done = true;
                    break;
                }
                Err(WaitOutcome::Stopped) => {
                    stopped_during_target = true;
                    break;
                }
                Err(WaitOutcome::Error(e)) => {
                    let rpc_name = match &e {
                        grammers_mtsender::InvocationError::Rpc(r) => r.name.as_str(),
                        _ => "",
                    };
                    if let Some(reason) = classify_invite_target_skip_rpc(rpc_name) {
                        let mut final_note = reason.to_string();
                        // 若用户开启了拉群隐私保护且配置了降级私信邀请语，先校验全局黑名单再补发私信邀请链接并计入私信配额
                        let is_blacklisted = resolved_user_uid
                            .filter(|&id| id > 0)
                            .and_then(|uid| mgr.storage.dedup_is_blacklisted(uid).ok())
                            .unwrap_or(false);
                        if is_invite_privacy_dm_fallback_rpc(rpc_name)
                            && !cfg.fallback_dm_text.trim().is_empty()
                            && !is_blacklisted
                        {
                            if let Some(dm_peer) = resolved_dm_peer {
                                let dm_body =
                                    render_invite_fallback_dm_text(&cfg.fallback_dm_text, group_raw);
                                let rnd: i64 = rand::rng().random();
                                let dm_req = tl::functions::messages::SendMessage {
                                    no_webpage: false,
                                    silent: false,
                                    background: false,
                                    clear_draft: false,
                                    noforwards: false,
                                    update_stickersets_order: false,
                                    invert_media: false,
                                    allow_paid_floodskip: false,
                                    peer: dm_peer,
                                    reply_to: None,
                                    message: dm_body,
                                    random_id: rnd,
                                    reply_markup: None,
                                    entities: None,
                                    schedule_date: None,
                                    schedule_repeat_period: None,
                                    send_as: None,
                                    quick_reply_shortcut: None,
                                    effect: None,
                                    allow_paid_stars: None,
                                    suggested_post: None,
                                    rich_message: None,
                                };
                                if tokio::time::timeout(
                                    Duration::from_secs(12),
                                    client.invoke(&dm_req),
                                )
                                .await
                                .is_ok_and(|r| r.is_ok())
                                {
                                    let dm_day = Local::now().format("%Y-%m-%d").to_string();
                                    let _ = mgr.storage.increment_daily_quota(
                                        &slot.account_id,
                                        &dm_day,
                                        DailyQuotaKind::Direct,
                                        1,
                                    );
                                    final_note = format!("{reason} · 已自动降级发送私信邀请");
                                }
                            }
                        } else if is_blacklisted
                            && is_invite_privacy_dm_fallback_rpc(rpc_name)
                            && !cfg.fallback_dm_text.trim().is_empty()
                        {
                            final_note = format!("{reason} · 命中全局黑名单已拦截降级私信");
                        }
                        if let Some(ref rid) = role_id_opt {
                            let _ = mgr
                                .storage
                                .record_role_invite_attempt(rid, group_raw, &role_target_token);
                        }
                        if let Some(uid) = resolved_user_uid.filter(|&id| id > 0) {
                            apply_invite_skip_crm_feedback(
                                &mgr.storage,
                                uid,
                                rpc_name,
                                &final_note,
                                group_raw,
                                &slot.label,
                                role_id_opt.as_deref(),
                                &role_mark_lead_tag,
                            );
                        }
                        seq += 1;
                        mgr.record_item(
                            &task.id,
                            &item_key,
                            seq,
                            &slot.label,
                            &target_label,
                            "跳过",
                            &final_note,
                        );
                        target_done = true;
                        break;
                    }
                    let note = safe_invocation_error(&e);
                    mgr.append_log(&slot.phone, "批量拉人进群", "失败", &note);
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        if let Some(l) = slot.lease.take() {
                            l.invalidate().await;
                        }
                    }
                    if is_invite_group_write_block_rpc(rpc_name) {
                        if let Some(target_gid) =
                            slot_target_peer.id.bot_api_dialog_id().filter(|&g| g < 0)
                        {
                            let _ = mgr.storage.record_engage_write_block(
                                &slot.account_id,
                                target_gid,
                                &note,
                            );
                        }
                    }
                    if is_invite_sender_retire_error(&e) {
                        slot.retired = Some(note.clone());
                        slot.lease = None;
                        if let Some(issue) = crate::tasks::classify_runtime_issue_from_note(&note) {
                            mgr.record_account_runtime_issue(&slot.account_id, issue, &note);
                        }
                        last_failover_err = Some((slot.label.clone(), note));
                        continue;
                    }
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &slot.label,
                        &target_label,
                        "失败",
                        &note,
                    );
                    target_done = true;
                    break;
                }
            }
        }

        if stopped_during_target {
            break;
        }
        if !target_done {
            if let Some((prev_lbl, prev_note)) = last_failover_err {
                seq += 1;
                mgr.record_item(
                    &task.id,
                    &item_key,
                    seq,
                    &prev_lbl,
                    &target_label,
                    "失败",
                    &prev_note,
                );
            }
        }
        mgr.recount_task_from_items(task);
        task.summary = format!(
            "拉人进度 {}/{}：成功 {} / 失败 {} / 跳过 {}",
            task.processed, task.total, task.succeeded, task.failed, task.skipped
        );
        mgr.save_task_snapshot(task);

        if idx + 1 < cfg.targets.len() {
            let wait_s = pick_interval(cfg.interval, cfg.interval_max);
            if wait_s > 0
                && !sleep_with_countdown(wait_s, cancel, |rem| {
                    task.countdown = format!("拉人间隔等待 {rem}s");
                    mgr.emit_task_countdown(task);
                })
                .await
            {
                break;
            }
            task.countdown.clear();
        }
    }

    mgr.recount_task_from_items(task);
    let final_status = if cancel.is_cancelled() {
        "已停止"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    mgr.finish_worker(
        task,
        final_status,
        &format!(
            "批量拉人进群{final_status}：成功 {} / 失败 {} / 跳过 {}",
            task.succeeded, task.failed, task.skipped
        ),
    );
}

// ============================================================================
// 2. 定向频道帖子氛围组 / 互动增温（Post Engage）
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostEngageTaskConfig {
    pub account_ids: Vec<String>,
    /// 目标帖子链接（兼容单帖旧配置，如 `https://t.me/channel/123`）
    #[serde(default)]
    pub post_link: String,
    /// 可选多帖批量队列（最多 20 条，非空时按顺序依次对每条帖子执行互动；为空则回退 `post_link`）
    #[serde(default)]
    pub post_links: Vec<String>,
    /// 递增帖子浏览阅读量（`messages.GetMessagesViews`）
    #[serde(default = "default_true_ops")]
    pub increment_view: bool,
    /// 发送正向表情反应（`messages.SendReaction`）
    #[serde(default = "default_true_ops")]
    pub send_reaction: bool,
    /// 候选表情列表（按账号随机挑选）
    #[serde(default = "default_engage_emojis")]
    pub reaction_emojis: Vec<String>,
    /// 表情互动触发概率（0..=100，默认 90）
    #[serde(default = "default_engage_prob")]
    pub reaction_probability: u8,
    /// 若帖子包含投票，可选投票选项序号（从 0 开始，None 表示不投票）
    #[serde(default)]
    pub vote_option_index: Option<usize>,
    /// 在频道关联讨论组发表评论（氛围组）
    #[serde(default)]
    pub enable_comment: bool,
    /// 评论话术池（每行一条，支持 `{词A|词B}` Spintax，按账号轮换）
    #[serde(default)]
    pub comment_texts: Vec<String>,
    /// 账号间错峰间隔（秒，默认 5）
    #[serde(default = "default_engage_interval")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
}

fn default_true_ops() -> bool {
    true
}
fn default_engage_emojis() -> Vec<String> {
    vec!["👍".into(), "❤️".into(), "🔥".into(), "👏".into()]
}
fn default_engage_prob() -> u8 {
    90
}
fn default_engage_interval() -> u64 {
    5
}

/// 解析帖子氛围组任务的有效帖子链接队列（优先使用 `post_links`，按规范化 `(频道/用户名, msg_id)` 跨格式保序去重上限 20 条，为空时回退单帖 `post_link`）。
pub(crate) fn resolve_engage_post_links(cfg: &PostEngageTaskConfig) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in &cfg.post_links {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        let dedup_key = match parse_message_link(t) {
            Ok(MessageSource::Username { username, msg_id }) => {
                format!("u:{}:{msg_id}", username.to_ascii_lowercase())
            }
            Ok(MessageSource::ChannelId {
                bare_channel_id,
                msg_id,
            }) => format!("c:{bare_channel_id}:{msg_id}"),
            Err(_) => t.to_ascii_lowercase(),
        };
        if seen.insert(dedup_key) {
            out.push(t.to_string());
            if out.len() >= 20 {
                break;
            }
        }
    }
    if out.is_empty() {
        let t = cfg.post_link.trim();
        if !t.is_empty() {
            out.push(t.to_string());
        }
    }
    out
}

/// 从 `messages.getDiscussionMessage` 响应中精准解析关联讨论组 `PeerRef` 与线程顶帖 `msg_id`：
/// 严格按 `dm.messages[0].peer_id` 匹配对应讨论群（避免误选 `dm.chats` 中排在前面的源广播频道），且拒绝缺失 `access_hash` 的频道。
pub(crate) fn resolve_discussion_target(
    dm: &tl::types::messages::DiscussionMessage,
) -> Option<(PeerRef, i32)> {
    let (reply_id, target_peer) = dm.messages.first().and_then(|m| match m {
        tl::enums::Message::Message(mm) => Some((mm.id, &mm.peer_id)),
        _ => None,
    })?;
    let peer_ref = match target_peer {
        tl::enums::Peer::Channel(pc) => dm.chats.iter().find_map(|c| match c {
            tl::enums::Chat::Channel(ch) if ch.id == pc.channel_id => {
                let ah = ch.access_hash?;
                let id = grammers_session::types::PeerId::channel(ch.id)?;
                Some(PeerRef {
                    id,
                    auth: grammers_session::types::PeerAuth::from_hash(ah),
                })
            }
            _ => None,
        }),
        tl::enums::Peer::Chat(pc) => dm.chats.iter().find_map(|c| match c {
            tl::enums::Chat::Chat(ch) if ch.id == pc.chat_id => {
                let id = grammers_session::types::PeerId::chat(ch.id)?;
                Some(PeerRef {
                    id,
                    auth: grammers_session::types::PeerAuth::default(),
                })
            }
            _ => None,
        }),
        _ => None,
    }?;
    Some((peer_ref, reply_id))
}

/// 生成帖子互动子项的断点续跑唯一键（单帖沿用 `engage:{aid}` 兼容历史记录，多帖按 `engage:{aid}:{pidx}` 区分）。
pub(crate) fn post_engage_item_key(multi_post: bool, account_id: &str, post_idx: usize) -> String {
    if multi_post {
        format!("engage:{account_id}:{post_idx}")
    } else {
        format!("engage:{account_id}")
    }
}

/// 归类定向帖子互动的单号执行结果（避免开启互动概率时自然跳过被误判为「失败」且说明为空；支持手动停止标记为可续跑「未完成」）。
pub(crate) fn classify_post_engage_result_with_cancel(
    cancelled: bool,
    actions_done: &[String],
    errors: &[String],
    skipped_by_prob: bool,
) -> (&'static str, String) {
    if cancelled {
        let note = if actions_done.is_empty() {
            "互动在执行中途被手动停止（可点击继续续跑）".to_string()
        } else {
            format!("已手动停止（已完成：{}，可继续补齐剩余动作）", actions_done.join(" · "))
        };
        return ("未完成", note);
    }
    if !actions_done.is_empty() {
        let note = if errors.is_empty() {
            actions_done.join(" · ")
        } else {
            format!("{}（部分异常：{}）", actions_done.join(" · "), errors.join("；"))
        };
        return ("成功", note);
    }
    if !errors.is_empty() {
        return ("失败", errors.join("；"));
    }
    if skipped_by_prob {
        ("跳过", "按互动概率自然跳过本次反应".to_string())
    } else {
        ("跳过", "未启用可执行互动项，已跳过".to_string())
    }
}

/// 兼容旧签名的定向帖子互动结果归类包装（默认未取消）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn classify_post_engage_result(
    actions_done: &[String],
    errors: &[String],
    skipped_by_prob: bool,
) -> (&'static str, String) {
    classify_post_engage_result_with_cancel(false, actions_done, errors, skipped_by_prob)
}

fn is_spam_appeal_captcha_reply(lower: &str, raw: &str) -> bool {
    lower.contains("captcha")
        || lower.contains("confirm you are a human")
        || lower.contains("confirm that you are human")
        || lower.contains("confirm you're human")
        || lower.contains("not a robot")
        || lower.contains("not a bot")
        || lower.contains("human verification")
        || lower.contains("капч")
        || lower.contains("вы не робот")
        || raw.contains("人机验证")
        || raw.contains("图形验证码")
}

fn is_spam_appeal_no_limits_reply(lower: &str, raw: &str) -> bool {
    lower.contains("good news, no limits")
        || lower.contains("free as a bird")
        || lower.contains("no limits are currently applied")
        || lower.contains("ваш аккаунт свободен")
        || lower.contains("buenas noticias, no hay límites")
        || lower.contains("bebas dari batasan")
        || raw.contains("没有任何限制")
}

fn is_spam_appeal_already_submitted_reply(lower: &str, raw: &str) -> bool {
    lower.contains("already submitted")
        || lower.contains("already sent")
        || lower.contains("already reviewing")
        || lower.contains("already under review")
        || lower.contains("уже отправили")
        || lower.contains("на рассмотрении")
        || lower.contains("ya enviaste")
        || lower.contains("en revisión")
        || lower.contains("sudah mengirim")
        || lower.contains("sedang ditinjau")
        || raw.contains("已提交")
        || raw.contains("审核中")
}

fn is_spam_appeal_rejected_reply(lower: &str, raw: &str) -> bool {
    lower.contains("can't appeal")
        || lower.contains("cannot appeal")
        || lower.contains("can not appeal")
        || lower.contains("no longer possible to appeal")
        || lower.contains("unable to lift")
        || lower.contains("blocked permanently")
        || lower.contains("permanently restricted")
        || lower.contains("permanent restriction")
        || lower.contains("permanently limited")
        || lower.contains("account was frozen")
        || lower.contains("violated our terms")
        || lower.contains("невозможно")
        || lower.contains("заблокирован навсегда")
        || lower.contains("no es posible apelar")
        || lower.contains("tidak dapat mengajukan banding")
        || raw.contains("无法申诉")
        || raw.contains("永久限制")
}

/// 判断 `@SpamBot` 中途回复是否已属于终态结论（人机验证门禁、已无限制、已有审核中申诉或明确拒绝/永久冻结），
/// 命中后立即停止继续发送后续问答与长申诉正文，避免覆盖真实回复并触发误判成功。
pub(crate) fn is_spam_appeal_terminal_reply(reply_text: &str) -> bool {
    let trimmed = reply_text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    is_spam_appeal_captcha_reply(&lower, trimmed)
        || is_spam_appeal_no_limits_reply(&lower, trimmed)
        || is_spam_appeal_already_submitted_reply(&lower, trimmed)
        || is_spam_appeal_rejected_reply(&lower, trimmed)
}

/// 归类 `@SpamBot` 自动申诉的最终子项结果（绝不吞掉手动停止、RPC 异常、人机验证门禁或明确拒申诉/重复申诉回复）。
pub(crate) fn classify_spam_appeal_outcome(
    cancelled: bool,
    submit_err: Option<&str>,
    reply_text: &str,
) -> (&'static str, String) {
    if cancelled {
        return ("未完成", "申诉在提交中途被手动停止（可点击继续续跑）".to_string());
    }
    if let Some(err) = submit_err {
        return ("失败", format!("提交申诉失败：{err}"));
    }
    let snippet: String = reply_text
        .replace('\n', " ")
        .trim()
        .chars()
        .take(180)
        .collect();
    if snippet.is_empty() {
        return ("失败", "提交申诉后未收到 @SpamBot 确认回复，请稍后复检".to_string());
    }
    let lower = snippet.to_lowercase();
    if is_spam_appeal_captcha_reply(&lower, &snippet) {
        return (
            "失败",
            format!("SpamBot 要求人工完成人机验证，请在 Telegram 客户端手动打开 @SpamBot 处理 · 回复：{snippet}"),
        );
    }
    if is_spam_appeal_no_limits_reply(&lower, &snippet) {
        return ("跳过", format!("账号当前无限制，无需继续申诉 · 回复：{snippet}"));
    }
    if is_spam_appeal_already_submitted_reply(&lower, &snippet) {
        return ("跳过", format!("该账号已有审核中的申诉 · SpamBot 回复：{snippet}"));
    }
    if is_spam_appeal_rejected_reply(&lower, &snippet) {
        return ("失败", format!("SpamBot 拒绝/不支持申诉 · 回复：{snippet}"));
    }
    ("成功", format!("申诉已提交 · SpamBot 回复：{snippet}"))
}

/// 判断对话清理任务中必须无条件受保护的官方/自身对话（777000 官方通知、42777 官方支持、收藏夹 self、@SpamBot）。
pub(crate) fn is_protected_clean_dialog_user(
    uid: Option<i64>,
    is_self: bool,
    username: Option<&str>,
) -> bool {
    is_self
        || matches!(uid, Some(777_000) | Some(42_777))
        || username
            .is_some_and(|n| n.trim().trim_start_matches('@').eq_ignore_ascii_case("spambot"))
}

pub(crate) async fn run_post_engage(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: PostEngageTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("帖子互动配置损坏: {e}"));
            return;
        }
    };
    let effective_links = resolve_engage_post_links(&cfg);
    if effective_links.is_empty() {
        mgr.finish_worker(task, "异常结束", "未配置目标频道帖子链接");
        return;
    }
    let mut parsed_posts: Vec<(String, MessageSource)> = Vec::with_capacity(effective_links.len());
    for link in effective_links {
        match parse_message_link(&link) {
            Ok(s) => parsed_posts.push((link, s)),
            Err(e) => {
                mgr.finish_worker(task, "异常结束", &format!("帖子链接无效（{link}）: {e}"));
                return;
            }
        }
    }
    let unique_account_ids = dedup_account_ids_ordered(&cfg.account_ids);
    if unique_account_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "未选择参与互动的账号");
        return;
    }

    let multi_post = parsed_posts.len() > 1;
    task.total = unique_account_ids.len().saturating_mul(parsed_posts.len());
    mgr.save_task_snapshot(task);

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = super::load_account_map(mgr);
    let emojis: Vec<String> = cfg
        .reaction_emojis
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let comments: Vec<String> = cfg
        .comment_texts
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());

    'acc_loop: for (idx, aid) in unique_account_ids.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        // 若该账号下所有目标帖均已在断点续跑中完成，跳过拉起会话连接
        let pending_posts: Vec<(usize, &(String, MessageSource))> = parsed_posts
            .iter()
            .enumerate()
            .filter(|(pidx, _)| {
                let ik = if multi_post {
                    format!("engage:{aid}:{pidx}")
                } else {
                    format!("engage:{aid}")
                };
                !skip_keys.contains(&ik)
            })
            .collect();
        if pending_posts.is_empty() {
            continue;
        }

        let Some(acc) = acc_map.get(aid) else {
            for (pidx, (plink, _)) in pending_posts {
                let ik = if multi_post {
                    format!("engage:{aid}:{pidx}")
                } else {
                    format!("engage:{aid}")
                };
                seq += 1;
                mgr.record_item(&task.id, &ik, seq, aid, plink, "失败", "账号已移除");
            }
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        };
        let label = acc.display_label();

        let lease = match tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            res = mgr.acquire_account_session(acc, &settings) => res,
        } {
            Ok(l) => l,
            Err(e) => {
                if cancel.is_cancelled() {
                    break;
                }
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                for (pidx, (plink, _)) in pending_posts {
                    let ik = if multi_post {
                        format!("engage:{aid}:{pidx}")
                    } else {
                        format!("engage:{aid}")
                    };
                    seq += 1;
                    mgr.record_item(&task.id, &ik, seq, &label, plink, "失败", &err_str);
                }
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        if cancel.is_cancelled() {
            break;
        }
        let client = lease.client();
        let mut peer_cache: HashMap<String, PeerRef> = HashMap::new();
        let mut dialogs_cache: Option<HashMap<i64, PeerRef>> = None;

        for (step_in_acc, (pidx, (post_link, parsed_src))) in pending_posts.iter().enumerate() {
            if cancel.is_cancelled() {
                break 'acc_loop;
            }
            let item_key = if multi_post {
                format!("engage:{aid}:{pidx}")
            } else {
                format!("engage:{aid}")
            };

            let mut resolve_err_note: Option<String> = None;
            let mut resolve_fatal = false;
            let (peer_ref_opt, msg_id) = match parsed_src {
                MessageSource::Username { username, msg_id } => {
                    let uk = username.to_ascii_lowercase();
                    if let Some(&cached) = peer_cache.get(&uk) {
                        (Some(cached), *msg_id)
                    } else {
                        let pr = match tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break 'acc_loop,
                            res = tokio::time::timeout(
                                Duration::from_secs(15),
                                client.resolve_username(username),
                            ) => res,
                        } {
                            Ok(Ok(Some(peer))) => tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break 'acc_loop,
                                res = tokio::time::timeout(Duration::from_secs(10), peer.to_ref()) => {
                                    res.ok().and_then(|r| r.ok()).flatten()
                                }
                            },
                            Ok(Err(e)) => {
                                let err_str = safe_invocation_error(&e);
                                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                    lease.invalidate().await;
                                    resolve_fatal = true;
                                }
                                resolve_err_note = Some(err_str);
                                None
                            }
                            _ => None,
                        };
                        if let Some(p) = pr {
                            peer_cache.insert(uk, p);
                        }
                        (pr, *msg_id)
                    }
                }
                MessageSource::ChannelId {
                    bare_channel_id,
                    msg_id,
                } => {
                    if let Some(bot_id) = bare_channel_id
                        .checked_add(1_000_000_000_000i64)
                        .and_then(|v| v.checked_neg())
                    {
                        if dialogs_cache.is_none() {
                            match load_dialog_map(client, cancel).await {
                                Ok(m) => {
                                    dialogs_cache = Some(
                                        m.into_iter().map(|(k, (_, p))| (k, p)).collect(),
                                    );
                                }
                                Err(e) => {
                                    if cancel.is_cancelled() {
                                        break 'acc_loop;
                                    }
                                    let err_str = e.to_string();
                                    mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                                    if matches!(
                                        crate::tasks::classify_runtime_issue_from_note(&err_str),
                                        Some(
                                            crate::tasks::AccountRuntimeIssue::AuthInvalid
                                                | crate::tasks::AccountRuntimeIssue::Frozen
                                        )
                                    ) {
                                        lease.invalidate().await;
                                        resolve_fatal = true;
                                    }
                                    resolve_err_note = Some(err_str);
                                }
                            }
                        }
                        let pr = dialogs_cache.as_ref().and_then(|m| m.get(&bot_id).copied());
                        (pr, *msg_id)
                    } else {
                        resolve_err_note = Some("私有频道 ID 超出有效范围".into());
                        (None, *msg_id)
                    }
                }
            };

            if cancel.is_cancelled() {
                break 'acc_loop;
            }

            let Some(peer_ref) = peer_ref_opt else {
                seq += 1;
                let err_note = resolve_err_note
                    .unwrap_or_else(|| "无法解析目标频道（私有频道请确保该账号已加入）".to_string());
                mgr.record_item(
                    &task.id,
                    &item_key,
                    seq,
                    &label,
                    post_link,
                    "失败",
                    &err_note,
                );
                mgr.recount_task_from_items(task);
                task.summary = format!(
                    "帖子互动进度 {}/{}：成功 {} / 失败 {}",
                    task.processed, task.total, task.succeeded, task.failed
                );
                mgr.save_task_snapshot(task);
                if resolve_fatal {
                    for (rem_pidx, (rem_link, _)) in pending_posts.iter().skip(step_in_acc + 1) {
                        let rem_key = post_engage_item_key(multi_post, aid, *rem_pidx);
                        seq += 1;
                        mgr.record_item(
                            &task.id,
                            &rem_key,
                            seq,
                            &label,
                            rem_link,
                            "跳过",
                            &format!("该账号在解析阶段已异常隔离，跳过后续帖子互动：{err_note}"),
                        );
                    }
                    mgr.recount_task_from_items(task);
                    task.summary = format!(
                        "帖子互动进度 {}/{}：成功 {} / 失败 {}",
                        task.processed, task.total, task.succeeded, task.failed
                    );
                    mgr.save_task_snapshot(task);
                    break;
                }
                continue;
            };

            let mut actions_done: Vec<String> = Vec::new();
            let mut errors: Vec<String> = Vec::new();
            let mut account_fatal = false;
            let mut account_rate_limited = false;
            let mut skipped_by_prob = false;
            let limiter_target_key = format!("engage:{msg_id}");

            // 1. 刷阅读量
            if cfg.increment_view && !cancel.is_cancelled() {
                let req = tl::functions::messages::GetMessagesViews {
                    peer: peer_ref.into(),
                    id: vec![msg_id],
                    increment: true,
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {}
                    res = tokio::time::timeout(Duration::from_secs(12), client.invoke(&req)) => {
                        match res {
                            Ok(Ok(_)) => actions_done.push("浏览+1".into()),
                            Ok(Err(e)) => {
                                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                    account_fatal = true;
                                } else if let Some(wk) = extract_wait_error(&e) {
                                    mgr.limiter.defer(&acc.id, &limiter_target_key, wk);
                                    account_rate_limited = true;
                                }
                                errors.push(format!("浏览失败:{}", safe_invocation_error(&e)));
                            }
                            Err(_) => errors.push("浏览超时".into()),
                        }
                    }
                }
            }

            // 2. Emoji 表情反应
            if !account_fatal
                && !account_rate_limited
                && !cancel.is_cancelled()
                && cfg.send_reaction
                && !emojis.is_empty()
            {
                let roll: u8 = rand::rng().random_range(0..100);
                if roll < cfg.reaction_probability.min(100) {
                    let emo = emojis[rand::rng().random_range(0..emojis.len())].clone();
                    let req = tl::functions::messages::SendReaction {
                        big: false,
                        add_to_recent: true,
                        peer: peer_ref.into(),
                        msg_id,
                        reaction: Some(vec![tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
                            emoticon: emo.clone(),
                        })]),
                    };
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {}
                        res = tokio::time::timeout(Duration::from_secs(12), client.invoke(&req)) => {
                            match res {
                                Ok(Ok(_)) => actions_done.push(format!("反应 {emo}")),
                                Ok(Err(e)) => {
                                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                        account_fatal = true;
                                    } else if let Some(wk) = extract_wait_error(&e) {
                                        mgr.limiter.defer(&acc.id, &limiter_target_key, wk);
                                        account_rate_limited = true;
                                    }
                                    errors.push(format!("反应失败:{}", safe_invocation_error(&e)));
                                }
                                Err(_) => errors.push("反应超时".into()),
                            }
                        }
                    }
                } else {
                    skipped_by_prob = true;
                }
            }

            // 3. 投票参与
            if !account_fatal && !account_rate_limited && !cancel.is_cancelled() {
                if let Some(opt_idx) = cfg.vote_option_index {
                    let msg_ids = [msg_id];
                    let poll_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        res = tokio::time::timeout(
                            Duration::from_secs(12),
                            client.get_messages_by_id(peer_ref, &msg_ids),
                        ) => Some(res),
                    };
                    if let Some(res) = poll_res {
                        match res {
                            Ok(Ok(msgs)) => {
                                if let Some(Some(m)) = msgs.into_iter().next() {
                                    let poll_opt_bytes = match &m.raw {
                                        tl::enums::Message::Message(mm) => match &mm.media {
                                            Some(tl::enums::MessageMedia::Poll(mp)) => match &mp.poll {
                                                tl::enums::Poll::Poll(p) => {
                                                    p.answers.get(opt_idx).and_then(|ans| match ans {
                                                        tl::enums::PollAnswer::Answer(a) => {
                                                            Some(a.option.clone())
                                                        }
                                                        _ => None,
                                                    })
                                                }
                                            },
                                            _ => None,
                                        },
                                        _ => None,
                                    };
                                    if let Some(opt_bytes) = poll_opt_bytes {
                                        let req = tl::functions::messages::SendVote {
                                            peer: peer_ref.into(),
                                            msg_id,
                                            options: vec![opt_bytes],
                                        };
                                        tokio::select! {
                                            biased;
                                            _ = cancel.cancelled() => {}
                                            vres = tokio::time::timeout(
                                                Duration::from_secs(12),
                                                client.invoke(&req),
                                            ) => {
                                                match vres {
                                                    Ok(Ok(_)) => {
                                                        actions_done.push(format!("投票 #{}", opt_idx + 1))
                                                    }
                                                    Ok(Err(e)) => {
                                                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e)
                                                        {
                                                            account_fatal = true;
                                                        } else if let Some(wk) = extract_wait_error(&e) {
                                                            mgr.limiter.defer(&acc.id, &limiter_target_key, wk);
                                                            account_rate_limited = true;
                                                        }
                                                        errors.push(format!(
                                                            "投票失败:{}",
                                                            safe_invocation_error(&e)
                                                        ));
                                                    }
                                                    Err(_) => errors.push("投票超时".into()),
                                                }
                                            }
                                        }
                                    } else {
                                        errors.push("该帖不是投票或选项索引越界".into());
                                    }
                                } else {
                                    errors.push("未找到对应帖子或帖子已被删除".into());
                                }
                            }
                            Ok(Err(e)) => {
                                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                    account_fatal = true;
                                } else if let Some(wk) = extract_wait_error(&e) {
                                    mgr.limiter.defer(&acc.id, &limiter_target_key, wk);
                                    account_rate_limited = true;
                                }
                                errors.push(format!("获取投票帖失败:{}", safe_invocation_error(&e)));
                            }
                            Err(_) => errors.push("获取投票帖超时".into()),
                        }
                    }
                }
            }

            // 4. 关联讨论区评论（氛围组）
            if !account_fatal
                && !account_rate_limited
                && !cancel.is_cancelled()
                && cfg.enable_comment
                && !comments.is_empty()
            {
                let comment_tpl = &comments[(idx + *pidx) % comments.len()];
                let rendered_comment = crate::telegram::parser::truncate_telegram_text(
                    render_spintax(comment_tpl).trim(),
                    4096,
                )
                .into_owned();
                if !rendered_comment.is_empty() {
                    let disc_req = tl::functions::messages::GetDiscussionMessage {
                        peer: peer_ref.into(),
                        msg_id,
                    };
                    let disc_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        res = tokio::time::timeout(Duration::from_secs(15), client.invoke(&disc_req)) => Some(res),
                    };
                    if let Some(res) = disc_res {
                        match res {
                            Ok(Ok(tl::enums::messages::DiscussionMessage::Message(dm))) => {
                                if let Some((dp, reply_id)) = resolve_discussion_target(&dm) {
                                    let dp_gid = dp.id.bot_api_dialog_id();
                                    let blocked_in_disc = dp_gid.is_some_and(|gid| {
                                        mgr.storage
                                            .get_engage_write_blocks()
                                            .contains_key(&(acc.id.clone(), gid))
                                    });
                                    if blocked_in_disc {
                                        errors.push("该号近7日在关联讨论群已被禁言，自动跳过评论".into());
                                    } else {
                                        let input = crate::telegram::broadcast_ops::build_formatted_message(
                                            &rendered_comment,
                                            "plain",
                                        )
                                        .reply_to(Some(reply_id));
                                        tokio::select! {
                                            biased;
                                            _ = cancel.cancelled() => {}
                                            sres = tokio::time::timeout(
                                                Duration::from_secs(15),
                                                client.send_message(dp, input),
                                            ) => {
                                                match sres {
                                                    Ok(Ok(_)) => {
                                                        if let Some(gid) = dp_gid {
                                                            let _ = mgr
                                                                .storage
                                                                .clear_engage_write_blocks(&[(acc.id.clone(), gid)]);
                                                        }
                                                        actions_done.push("评论成功".into());
                                                    }
                                                    Ok(Err(e)) => {
                                                        let err_msg = safe_invocation_error(&e);
                                                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                                            account_fatal = true;
                                                        } else if is_peer_flood_error(&e) {
                                                            account_rate_limited = true;
                                                        } else if let Some(wk) = extract_wait_error(&e) {
                                                            mgr.limiter.defer(&acc.id, &limiter_target_key, wk);
                                                            account_rate_limited = true;
                                                        } else if crate::error::should_auto_leave_on_send_error(&e) {
                                                            if let Some(gid) = dp_gid {
                                                                let _ = mgr.storage.record_engage_write_block(
                                                                    &acc.id,
                                                                    gid,
                                                                    &err_msg,
                                                                );
                                                            }
                                                        }
                                                        errors.push(format!("评论失败:{err_msg}"))
                                                    }
                                                    Err(_) => errors.push("评论超时".into()),
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    errors.push("该频道未开启关联讨论区".into());
                                }
                            }
                            Ok(Err(e)) => {
                                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                    account_fatal = true;
                                } else if let Some(wk) = extract_wait_error(&e) {
                                    mgr.limiter.defer(&acc.id, &limiter_target_key, wk);
                                    account_rate_limited = true;
                                }
                                errors.push(format!("获取评论区失败:{}", safe_invocation_error(&e)))
                            }
                            Err(_) => errors.push("获取评论区超时".into()),
                        }
                    }
                }
            }

            seq += 1;
            let (item_state, note) = classify_post_engage_result_with_cancel(
                cancel.is_cancelled(),
                &actions_done,
                &errors,
                skipped_by_prob,
            );
            let mut any_invalidate = account_fatal;
            for err in &errors {
                mgr.record_account_runtime_issue_from_note(&acc.id, err);
                if matches!(
                    crate::tasks::classify_runtime_issue_from_note(err),
                    Some(
                        crate::tasks::AccountRuntimeIssue::AuthInvalid
                            | crate::tasks::AccountRuntimeIssue::Frozen
                    )
                ) {
                    any_invalidate = true;
                }
            }
            if any_invalidate {
                lease.invalidate().await;
            }
            mgr.record_item(
                &task.id,
                &item_key,
                seq,
                &label,
                post_link,
                item_state,
                &note,
            );
            mgr.append_log(
                &acc.phone,
                "定向帖子互动",
                item_state,
                &format!("{post_link} · {note}"),
            );
            mgr.recount_task_from_items(task);
            task.summary = format!(
                "帖子互动进度 {}/{}：成功 {} / 失败 {}",
                task.processed, task.total, task.succeeded, task.failed
            );
            mgr.save_task_snapshot(task);

            if any_invalidate || account_rate_limited {
                // 账号已认证失效/冻结或触发 FloodWait 限流中止：将其名下剩余帖子标记为跳过，保持进度条 processed/total 精确收口
                let skip_reason = if any_invalidate {
                    format!("该账号已提前停止后续帖子互动：{note}")
                } else {
                    format!("该账号触发平台限流已提前停止后续帖子互动：{note}")
                };
                for (rem_pidx, (rem_link, _)) in pending_posts.iter().skip(step_in_acc + 1) {
                    let rem_key = post_engage_item_key(multi_post, aid, *rem_pidx);
                    seq += 1;
                    mgr.record_item(
                        &task.id,
                        &rem_key,
                        seq,
                        &label,
                        rem_link,
                        "跳过",
                        &skip_reason,
                    );
                }
                mgr.recount_task_from_items(task);
                task.summary = format!(
                    "帖子互动进度 {}/{}：成功 {} / 失败 {}",
                    task.processed, task.total, task.succeeded, task.failed
                );
                mgr.save_task_snapshot(task);
                break;
            }
            if step_in_acc + 1 < pending_posts.len() {
                let inner_wait = rand::rng().random_range(1u64..=3u64);
                if !sleep_with_countdown(inner_wait, cancel, |rem| {
                    task.countdown = format!("同号切换下一帖等待 {rem}s");
                    mgr.emit_task_countdown(task);
                })
                .await
                {
                    break 'acc_loop;
                }
                task.countdown.clear();
            }
        }

        if idx + 1 < unique_account_ids.len() {
            let wait_s = pick_interval(cfg.interval, cfg.interval_max);
            if wait_s > 0
                && !sleep_with_countdown(wait_s, cancel, |rem| {
                    task.countdown = format!("下个账号互动等待 {rem}s");
                    mgr.emit_task_countdown(task);
                })
                .await
            {
                break;
            }
            task.countdown.clear();
        }
    }

    mgr.recount_task_from_items(task);
    let final_status = if cancel.is_cancelled() {
        "已停止"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    mgr.finish_worker(
        task,
        final_status,
        &format!(
            "定向帖子互动{final_status}：成功 {} / 失败 {}",
            task.succeeded, task.failed
        ),
    );
}

// ============================================================================
// 3. 受限号向 @SpamBot 一键自动申诉解封（SpamAppeal）
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpamAppealTaskConfig {
    pub account_ids: Vec<String>,
    /// 自定义英文申诉说明（留空使用标准礼貌申诉词）
    #[serde(default)]
    pub appeal_text: String,
    #[serde(default = "default_appeal_interval")]
    pub interval: u64,
}

fn default_appeal_interval() -> u64 {
    5
}

pub(crate) async fn run_spam_appeal(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: SpamAppealTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("SpamBot 申诉配置损坏: {e}"));
            return;
        }
    };
    let unique_account_ids = dedup_account_ids_ordered(&cfg.account_ids);
    if unique_account_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "未选择要提交申诉的账号");
        return;
    }
    task.total = unique_account_ids.len();
    mgr.save_task_snapshot(task);
    let appeal_body = if cfg.appeal_text.trim().is_empty() {
        "Hello Telegram team, I believe this restriction was applied by mistake. I only use this account for normal communication with colleagues and friends, and I strictly follow Telegram Terms of Service. Could you please review and lift the limitation? Thank you very much."
            .to_string()
    } else {
        cfg.appeal_text.trim().chars().take(600).collect()
    };

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = super::load_account_map(mgr);
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());

    for (idx, aid) in unique_account_ids.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let item_key = format!("appeal:{aid}");
        if skip_keys.contains(&item_key) {
            continue;
        }
        let Some(acc) = acc_map.get(aid).cloned() else {
            seq += 1;
            mgr.record_item(&task.id, &item_key, seq, aid, "@SpamBot", "失败", "账号已移除");
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        };
        let label = acc.display_label();

        let lease = match tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            res = mgr.acquire_account_session(&acc, &settings) => res,
        } {
            Ok(l) => l,
            Err(e) => {
                if cancel.is_cancelled() {
                    break;
                }
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                seq += 1;
                mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "失败", &err_str);
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        if cancel.is_cancelled() {
            break;
        }
        let client = lease.client();
        let mut resolve_err_note: Option<String> = None;
        let bot_peer = match tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            res = tokio::time::timeout(
                Duration::from_secs(15),
                client.resolve_username("SpamBot"),
            ) => res,
        } {
            Ok(Ok(Some(p))) => tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = tokio::time::timeout(Duration::from_secs(10), p.to_ref()) => {
                    res.ok().and_then(|r| r.ok()).flatten()
                }
            },
            Ok(Err(e)) => {
                let err_str = safe_invocation_error(&e);
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                    lease.invalidate().await;
                }
                resolve_err_note = Some(err_str);
                None
            }
            _ => None,
        };
        let Some(bot_ref) = bot_peer else {
            seq += 1;
            let err_note = resolve_err_note.unwrap_or_else(|| "无法解析 @SpamBot".to_string());
            mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "失败", &err_note);
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        };

        let send_and_wait = |text: String| async move {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let sent = match tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                res = tokio::time::timeout(
                    Duration::from_secs(12),
                    client.send_message(bot_ref, text),
                ) => res,
            } {
                Ok(Ok(m)) => m,
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(grammers_mtsender::InvocationError::Dropped(
                        "向 @SpamBot 发送申诉消息超时",
                    ));
                }
            };
            let sent_id = sent.id();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                _ = tokio::time::sleep(Duration::from_millis(2200)) => {}
            }
            let mut iter = client.iter_messages(bot_ref).limit(3);
            loop {
                let next_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(None),
                    res = tokio::time::timeout(Duration::from_secs(8), iter.next()) => res,
                };
                match next_res {
                    Ok(Ok(Some(m))) => {
                        if !m.outgoing() && m.id() > sent_id {
                            return Ok(Some(m.text().to_string()));
                        }
                    }
                    _ => break,
                }
            }
            Ok(None)
        };

        let first_reply = match send_and_wait("/start".to_string()).await {
            Ok(r) => r.unwrap_or_default(),
            Err(e) => {
                if cancel.is_cancelled() {
                    break;
                }
                let err_str = safe_invocation_error(&e);
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                    lease.invalidate().await;
                } else if let Some(wk) = extract_wait_error(&e) {
                    mgr.limiter.defer(&acc.id, "spambot_appeal", wk);
                }
                seq += 1;
                mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "失败", &err_str);
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        let (r_status, r_note, r_until) = classify_spambot_reply_detailed(&first_reply);
        if !first_reply.trim().is_empty()
            && matches!(r_status.as_str(), "正常" | "双向受限" | "永久受限")
        {
            if let Some(fresh_acc) = super::account_tasks::persist_restriction_check_outcome(
                &mgr.storage,
                &acc.id,
                &r_status,
                now_str(),
                &r_note,
                first_reply.clone(),
                r_until.clone(),
            ) {
                mgr.emit(crate::models::SseEvent::AccountUpdated(Box::new(fresh_acc)));
            }
        }
        seq += 1;

        if r_status == "正常" {
            mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "跳过", "账号当前无任何限制，无需申诉");
        } else if first_reply.trim().is_empty() {
            let (st, note) = classify_spam_appeal_outcome(
                cancel.is_cancelled(),
                if cancel.is_cancelled() {
                    None
                } else {
                    Some("未收到 @SpamBot 初始回复")
                },
                "",
            );
            mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", st, &note);
        } else if is_spam_appeal_terminal_reply(&first_reply) {
            // /start 初始回复已明确提示「已有审核中申诉」或「无法/永久禁止申诉」，立即按终态归类并跳过冗余后续对话
            let (item_state, note) = classify_spam_appeal_outcome(false, None, &first_reply);
            mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", item_state, &note);
            mgr.append_log(&acc.phone, "SpamBot 申诉解封", item_state, &note);
        } else {
            // 依次走标准申诉问答分支，严禁吞掉取消或 RPC 异常误报成功
            let mut submit_err: Option<String> = None;
            let mut latest_reply = String::new();

            let apply_step = |res: Result<Option<String>, grammers_mtsender::InvocationError>,
                              submit_err: &mut Option<String>|
             -> Option<String> {
                match res {
                    Ok(opt) => opt,
                    Err(e) => {
                        if let Some(wk) = extract_wait_error(&e) {
                            mgr.limiter.defer(&acc.id, "spambot_appeal", wk);
                        }
                        let err_str = safe_invocation_error(&e);
                        mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                        *submit_err = Some(err_str);
                        None
                    }
                }
            };

            let step1_res = send_and_wait("This is a mistake".to_string()).await;
            if let Err(ref e) = step1_res {
                if is_auth_invalid_error(e) || is_account_frozen_error(e) {
                    lease.invalidate().await;
                }
            }
            if let Some(r1) = apply_step(step1_res, &mut submit_err) {
                latest_reply = r1;
            }

            if submit_err.is_none()
                && !cancel.is_cancelled()
                && !is_spam_appeal_terminal_reply(&latest_reply)
            {
                let low1 = latest_reply.to_ascii_lowercase();
                if low1.contains("yes") || low1.contains("sure") || low1.contains("complaint") {
                    let step2_res = send_and_wait("Yes".to_string()).await;
                    if let Err(ref e) = step2_res {
                        if is_auth_invalid_error(e) || is_account_frozen_error(e) {
                            lease.invalidate().await;
                        }
                    }
                    if let Some(r2) = apply_step(step2_res, &mut submit_err) {
                        latest_reply = r2;
                    }
                }
            }

            if submit_err.is_none()
                && !cancel.is_cancelled()
                && !is_spam_appeal_terminal_reply(&latest_reply)
            {
                let low2 = latest_reply.to_ascii_lowercase();
                if low2.contains("never") || low2.contains("mistake") || low2.contains("why") {
                    let step3_res = send_and_wait("No! Never did any of this!".to_string()).await;
                    if let Err(ref e) = step3_res {
                        if is_auth_invalid_error(e) || is_account_frozen_error(e) {
                            lease.invalidate().await;
                        }
                    }
                    if let Some(r3) = apply_step(step3_res, &mut submit_err) {
                        latest_reply = r3;
                    }
                }
            }

            if submit_err.is_none()
                && !cancel.is_cancelled()
                && !is_spam_appeal_terminal_reply(&latest_reply)
            {
                // 清空前序引导步骤的回复文本，确保最终申诉正文必须收到 @SpamBot 新回执才能判定提交成功
                latest_reply.clear();
                let final_res = send_and_wait(appeal_body.clone()).await;
                if let Err(ref e) = final_res {
                    if is_auth_invalid_error(e) || is_account_frozen_error(e) {
                        lease.invalidate().await;
                    }
                }
                if let Some(r4) = apply_step(final_res, &mut submit_err) {
                    latest_reply = r4;
                }
            }

            let (item_state, note) = classify_spam_appeal_outcome(
                cancel.is_cancelled(),
                submit_err.as_deref(),
                &latest_reply,
            );
            mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", item_state, &note);
            mgr.append_log(&acc.phone, "SpamBot 申诉解封", item_state, &note);
        }

        mgr.recount_task_from_items(task);
        mgr.save_task_snapshot(task);
        if cancel.is_cancelled() {
            break;
        }
        if idx + 1 < unique_account_ids.len() && cfg.interval > 0 {
            if !sleep_with_countdown(cfg.interval, cancel, |rem| {
                task.countdown = format!("下个账号申诉等待 {rem}s");
                mgr.emit_task_countdown(task);
            })
            .await
            {
                break;
            }
            task.countdown.clear();
        }
    }

    mgr.recount_task_from_items(task);
    let final_status = if cancel.is_cancelled() {
        "已停止"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    mgr.finish_worker(
        task,
        final_status,
        &format!(
            "SpamBot 自动申诉{final_status}：已提交 {} / 失败 {} / 无需申诉 {}",
            task.succeeded, task.failed, task.skipped
        ),
    );
}

// ============================================================================
// 4. 回收号一键批量清理会话（CleanDialogs）
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanDialogsTaskConfig {
    pub account_ids: Vec<String>,
    /// 清理范围：`"deleted_users"`（仅已注销死号）| `"bots_only"`（仅机器人对话）| `"private_all"`（全部私聊，自动保护 777000/收藏夹）
    #[serde(default = "default_clean_scope")]
    pub scope: String,
    /// 是否尝试双方同步删除（revoke=true）
    #[serde(default)]
    pub revoke: bool,
    /// 单号最多清理对话数上限（默认 200）
    #[serde(default = "default_clean_limit")]
    pub max_per_account: usize,
}

fn default_clean_scope() -> String {
    "deleted_users".to_string()
}
fn default_clean_limit() -> usize {
    200
}

pub(crate) async fn run_clean_dialogs(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: CleanDialogsTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("清理会话配置损坏: {e}"));
            return;
        }
    };
    let unique_account_ids = dedup_account_ids_ordered(&cfg.account_ids);
    if unique_account_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "未选择要清理会话的账号");
        return;
    }
    task.total = unique_account_ids.len();
    mgr.save_task_snapshot(task);
    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = super::load_account_map(mgr);
    let max_per_acc = cfg.max_per_account.clamp(1, 1000);
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());

    for aid in &unique_account_ids {
        if cancel.is_cancelled() {
            break;
        }
        let item_key = format!("clean:{aid}");
        if skip_keys.contains(&item_key) {
            continue;
        }
        let Some(acc) = acc_map.get(aid) else {
            seq += 1;
            mgr.record_item(&task.id, &item_key, seq, aid, &cfg.scope, "失败", "账号已移除");
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        };
        let label = acc.display_label();

        let lease = match tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            res = mgr.acquire_account_session(acc, &settings) => res,
        } {
            Ok(l) => l,
            Err(e) => {
                if cancel.is_cancelled() {
                    break;
                }
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                seq += 1;
                mgr.record_item(&task.id, &item_key, seq, &label, &cfg.scope, "失败", &err_str);
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        if cancel.is_cancelled() {
            break;
        }
        let client = lease.client();

        let mut to_clean: Vec<PeerRef> = Vec::new();
        let mut iter = client.iter_dialogs();
        let mut fatal_clean_err: Option<String> = None;
        let mut scan_timed_out = false;
        loop {
            if cancel.is_cancelled() || to_clean.len() >= max_per_acc {
                break;
            }
            let next_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = tokio::time::timeout(Duration::from_secs(15), iter.next()) => res,
            };
            match next_res {
                Ok(Ok(Some(dialog))) => {
                    let Peer::User(u) = dialog.peer() else {
                        continue;
                    };
                    let uid = u.id().bare_id();
                    // 始终保护 Telegram 官方通知 777000、官方支持 42777、收藏夹（self）与 @SpamBot
                    if is_protected_clean_dialog_user(uid, u.is_self(), u.username()) {
                        continue;
                    }
                    let matched = match cfg.scope.as_str() {
                        "deleted_users" => u.deleted(),
                        "bots_only" => u.is_bot(),
                        "private_all" => true,
                        _ => u.deleted(),
                    };
                    if matched {
                        to_clean.push(dialog.peer_ref());
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    let err_str = safe_invocation_error(&e);
                    mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        lease.invalidate().await;
                    } else if let Some(wk) = extract_wait_error(&e) {
                        mgr.limiter.defer(&acc.id, "clean_dialogs", wk);
                    }
                    fatal_clean_err = Some(format!("拉取对话列表失败：{err_str}"));
                    break;
                }
                Err(_) => {
                    if to_clean.is_empty() {
                        fatal_clean_err = Some("拉取对话列表超时（15s）".to_string());
                    } else {
                        scan_timed_out = true;
                    }
                    break;
                }
            }
        }

        let mut cleaned = 0usize;
        let mut clean_errs = 0usize;
        if fatal_clean_err.is_none() {
            let tkey = format!("clean:{}", acc.id);
            'clean_dialogs: for pref in to_clean {
                if cancel.is_cancelled() {
                    break;
                }
                // Telegram `messages.DeleteHistory` 对超长私聊按块删除（`offset != 0` 表示仍有剩余历史块，需继续调用直至清零或达安全上限）
                let mut dialog_ok = false;
                for _chunk in 0..25 {
                    if cancel.is_cancelled() {
                        break 'clean_dialogs;
                    }
                    let del_res = request_with_wait(
                        &mgr.limiter,
                        &acc.id,
                        &tkey,
                        cancel,
                        |wlabel, rem| {
                            if rem > 0 {
                                task.countdown = format!("{wlabel} {rem}s");
                                mgr.emit_task_countdown(task);
                            }
                        },
                        || {
                            let req = tl::functions::messages::DeleteHistory {
                                just_clear: false,
                                revoke: cfg.revoke,
                                peer: pref.into(),
                                max_id: 0,
                                min_date: None,
                                max_date: None,
                            };
                            async move { client.invoke(&req).await }
                        },
                    )
                    .await;
                    task.countdown.clear();
                    match del_res {
                        Ok(tl::enums::messages::AffectedHistory::History(h)) => {
                            dialog_ok = true;
                            if h.offset == 0 {
                                break;
                            }
                        }
                        Err(WaitOutcome::Stopped) => break 'clean_dialogs,
                        Err(WaitOutcome::Error(e)) => {
                            clean_errs += 1;
                            let err_str = safe_invocation_error(&e);
                            mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                            if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                lease.invalidate().await;
                                fatal_clean_err = Some(err_str);
                                break 'clean_dialogs;
                            }
                            dialog_ok = false;
                            break;
                        }
                    }
                }
                if dialog_ok {
                    cleaned += 1;
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(350)) => {}
                }
            }
        }

        seq += 1;
        if let Some(fatal_msg) = fatal_clean_err {
            let note = format!("已清理 {cleaned} 个后账号异常中止：{fatal_msg}");
            mgr.record_item(&task.id, &item_key, seq, &label, &cfg.scope, "失败", &note);
            mgr.append_log(&acc.phone, "回收号清理会话", "失败", &note);
        } else if cancel.is_cancelled() {
            let note = format!("已手动停止（本次已清理 {cleaned} 个对话，可后续断点续跑）");
            mgr.record_item(&task.id, &item_key, seq, &label, &cfg.scope, "未完成", &note);
        } else if cleaned == 0 && clean_errs > 0 {
            let note = format!("清理失败：共 {clean_errs} 个目标对话均清理失败（已清理 0 个）");
            mgr.record_item(&task.id, &item_key, seq, &label, &cfg.scope, "失败", &note);
            mgr.append_log(&acc.phone, "回收号清理会话", "失败", &note);
        } else {
            let note = format!(
                "已清理 {cleaned} 个对话{}{}",
                if clean_errs > 0 {
                    format!("（{clean_errs} 个失败）")
                } else {
                    String::new()
                },
                if scan_timed_out {
                    "（扫描后续对话列表超时，可重跑补齐）"
                } else {
                    ""
                }
            );
            mgr.record_item(&task.id, &item_key, seq, &label, &cfg.scope, "成功", &note);
            mgr.append_log(&acc.phone, "回收号清理会话", "成功", &note);
        }
        mgr.recount_task_from_items(task);
        mgr.save_task_snapshot(task);
    }

    mgr.recount_task_from_items(task);
    let final_status = if cancel.is_cancelled() {
        "已停止"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    mgr.finish_worker(
        task,
        final_status,
        &format!(
            "批量清理会话{final_status}：完成 {} 号 / 失败 {} 号",
            task.succeeded, task.failed
        ),
    );
}
