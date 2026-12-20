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
    is_account_frozen_error, is_auth_invalid_error, is_peer_flood_error, safe_invocation_error,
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
    /// 目标群组链接或 `@username` 或已加群数字 ID
    pub group_link: String,
    /// 目标用户列表（`@username`、`t.me/username`）
    pub targets: Vec<String>,
    /// 单次拉人间隔（秒，默认 20）
    #[serde(default = "default_invite_interval")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
    /// 单账号每日拉人上限（0 表示仅受全局护栏限制；建议 10–30）
    #[serde(default = "default_invite_daily_limit")]
    pub daily_limit_per_account: usize,
}

fn default_invite_interval() -> u64 {
    20
}
fn default_invite_daily_limit() -> usize {
    20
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
    fn strip_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
        let head = input.get(..prefix.len())?;
        if head.eq_ignore_ascii_case(prefix) {
            Some(&input[prefix.len()..])
        } else {
            None
        }
    }
    for p in ["https://", "http://"] {
        if let Some(rest) = strip_ci(s, p) {
            s = rest;
            break;
        }
    }
    if let Some(rest) = strip_ci(s, "www.") {
        s = rest;
    }
    for dom in ["t.me/", "telegram.me/", "telegram.dog/"] {
        if let Some(rest) = strip_ci(s, dom) {
            s = rest;
            break;
        }
    }
    s = s.trim_start_matches('@');
    let clean = s
        .split(['/', '?', '#', ',', ' ', '\t'])
        .next()
        .unwrap_or("")
        .trim();
    let Some(first) = clean.bytes().next() else {
        return None;
    };
    if (4..=32).contains(&clean.len())
        && first.is_ascii_alphabetic()
        && clean.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        Some(clean.to_string())
    } else {
        None
    }
}

pub(super) async fn run_invite_group(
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
    if cfg.account_ids.is_empty() || cfg.targets.is_empty() || cfg.group_link.trim().is_empty() {
        mgr.finish_worker(task, "异常结束", "缺少操作账号、目标群组或被邀请用户名单");
        return;
    }

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = super::load_account_map(mgr);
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
        lease: crate::telegram::history_ops::AccountSessionLease,
        target_peer: PeerRef,
        effective_limit: usize,
        retired: Option<String>,
    }

    let group_raw = cfg.group_link.trim();
    let group_id_opt = group_raw.parse::<i64>().ok();
    let group_uname_opt = extract_clean_username(group_raw);

    let mut pool: Vec<InviterSlot> = Vec::new();
    for aid in &cfg.account_ids {
        if cancel.is_cancelled() {
            break;
        }
        let Some(acc) = acc_map.get(aid) else {
            continue;
        };
        let lease = match mgr.acquire_account_session(acc, &settings).await {
            Ok(l) => l,
            Err(e) => {
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                mgr.append_log(&acc.phone, "批量拉人进群", "失败", &err_str);
                continue;
            }
        };
        let target_peer = if let Some(gid) = group_id_opt {
            match load_dialog_map(lease.client(), cancel).await {
                Ok(m) => m.get(&gid).map(|(_, p)| *p),
                Err(e) => {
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
                    }
                    mgr.append_log(&acc.phone, "批量拉人进群", "失败", &err_str);
                    continue;
                }
            }
        } else if let Some(ref uname) = group_uname_opt {
            match tokio::time::timeout(
                Duration::from_secs(15),
                lease.client().resolve_username(uname),
            )
            .await
            {
                Ok(Ok(Some(peer))) => tokio::time::timeout(Duration::from_secs(10), peer.to_ref())
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .flatten(),
                Ok(Err(e)) => {
                    let err_str = safe_invocation_error(&e);
                    mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        lease.invalidate().await;
                    }
                    mgr.append_log(&acc.phone, "批量拉人进群", "失败", &err_str);
                    continue;
                }
                _ => None,
            }
        } else {
            None
        };
        let Some(tp) = target_peer else {
            mgr.append_log(
                &acc.phone,
                "批量拉人进群",
                "跳过",
                &format!("账号未能解析或尚未加入目标群组 {group_raw}"),
            );
            continue;
        };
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
            lease,
            target_peer: tp,
            effective_limit,
            retired: None,
        });
    }

    if cancel.is_cancelled() {
        mgr.finish_worker(task, "已停止", "批量拉人进群在初始化阶段已手动停止");
        return;
    }
    if pool.is_empty() {
        mgr.finish_worker(
            task,
            "异常结束",
            "所选操作号均无法连接或未能解析目标群组（请确认号已进群并填写正确 @群用户名 或群 ID）",
        );
        return;
    }

    let mut rr_cursor = 0usize;
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());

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

        // 选取下一个健康且未达今日配额的邀请号
        let mut chosen_idx: Option<usize> = None;
        for step in 0..pool.len() {
            let cand = (rr_cursor + step) % pool.len();
            let slot = &pool[cand];
            if slot.retired.is_some() {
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

        let Some(pidx) = chosen_idx else {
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

        let Some(uname) = extract_clean_username(raw_target) else {
            seq += 1;
            task.processed += 1;
            task.skipped += 1;
            mgr.record_item(
                &task.id,
                &item_key,
                seq,
                &pool[pidx].label,
                raw_target,
                "跳过",
                "邀请进群需提供有效 @用户名（不支持仅凭陌生数字 ID 拉群）",
            );
            mgr.save_task_snapshot(task);
            continue;
        };

        let slot = &mut pool[pidx];
        let client = slot.lease.client();
        let resolved_user = match tokio::time::timeout(
            Duration::from_secs(15),
            client.resolve_username(&uname),
        )
        .await
        {
            Ok(Ok(Some(Peer::User(u)))) => tokio::time::timeout(Duration::from_secs(10), u.to_ref())
                .await
                .ok()
                .and_then(|r| r.ok())
                .flatten(),
            Ok(Ok(_)) => None,
            Ok(Err(e)) => {
                seq += 1;
                task.processed += 1;
                task.failed += 1;
                let note = safe_invocation_error(&e);
                mgr.record_item(&task.id, &item_key, seq, &slot.label, raw_target, "失败", &note);
                mgr.record_account_runtime_issue_from_note(&slot.account_id, &note);
                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                    slot.lease.invalidate().await;
                }
                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) || is_peer_flood_error(&e) {
                    slot.retired = Some(note);
                }
                mgr.save_task_snapshot(task);
                continue;
            }
            Err(_) => {
                seq += 1;
                task.processed += 1;
                task.failed += 1;
                mgr.record_item(&task.id, &item_key, seq, &slot.label, raw_target, "失败", "解析目标用户名超时");
                mgr.save_task_snapshot(task);
                continue;
            }
        };

        let Some(user_ref) = resolved_user else {
            seq += 1;
            task.processed += 1;
            task.skipped += 1;
            mgr.record_item(
                &task.id,
                &item_key,
                seq,
                &slot.label,
                raw_target,
                "跳过",
                "未找到对应个人用户（用户名不存在或为频道/群组）",
            );
            mgr.save_task_snapshot(task);
            continue;
        };

        let input_user: tl::enums::InputUser = user_ref.into();
        let input_peer: tl::enums::InputPeer = slot.target_peer.into();
        let tkey = format!("inv:{}", group_raw);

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
                            client.invoke(&req).await.map(|_| ())
                        }
                        tl::enums::InputPeer::Chat(chat) => {
                            let req = tl::functions::messages::AddChatUser {
                                chat_id: chat.chat_id,
                                user_id: iu,
                                fwd_limit: 50,
                            };
                            client.invoke(&req).await.map(|_| ())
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

        match inv_res {
            Ok(()) => {
                seq += 1;
                task.processed += 1;
                task.succeeded += 1;
                let cur = mgr
                    .storage
                    .increment_daily_quota(&slot.account_id, &today_str, DailyQuotaKind::GroupInvite, 1)
                    .unwrap_or_else(|_| today_counts.get(&slot.account_id).copied().unwrap_or(0) + 1);
                today_counts.insert(slot.account_id.clone(), cur);
                mgr.record_item(
                    &task.id,
                    &item_key,
                    seq,
                    &slot.label,
                    &format!("@{uname}"),
                    "成功",
                    &format!("已邀请进群（今日已拉 {cur} 人）"),
                );
                mgr.append_log(
                    &slot.phone,
                    "批量拉人进群",
                    "成功",
                    &format!("邀请 @{uname} 进入 {group_raw}"),
                );
            }
            Err(WaitOutcome::Stopped) => break,
            Err(WaitOutcome::Error(e)) => {
                seq += 1;
                task.processed += 1;
                let rpc_name = match &e {
                    grammers_mtsender::InvocationError::Rpc(r) => r.name.as_str(),
                    _ => "",
                };
                if matches!(
                    rpc_name,
                    "USER_ALREADY_PARTICIPANT"
                        | "USER_PRIVACY_RESTRICTED"
                        | "USER_NOT_MUTUAL_CONTACT"
                        | "USER_CHANNELS_TOO_MUCH"
                        | "USER_KICKED"
                        | "USER_BOT"
                ) {
                    task.skipped += 1;
                    let reason = match rpc_name {
                        "USER_ALREADY_PARTICIPANT" => "对方已在群内，跳过",
                        "USER_PRIVACY_RESTRICTED" => "对方开启了禁止被陌生人拉群隐私设置，跳过",
                        "USER_NOT_MUTUAL_CONTACT" => "对方限制仅双向联系人可拉群，跳过",
                        "USER_CHANNELS_TOO_MUCH" => "对方加群数量已满，跳过",
                        "USER_KICKED" => "对方曾被移出该群无法拉入，跳过",
                        _ => "机器人不可拉入，跳过",
                    };
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &slot.label,
                        &format!("@{uname}"),
                        "跳过",
                        reason,
                    );
                } else {
                    task.failed += 1;
                    let note = safe_invocation_error(&e);
                    mgr.record_item(
                        &task.id,
                        &item_key,
                        seq,
                        &slot.label,
                        &format!("@{uname}"),
                        "失败",
                        &note,
                    );
                    mgr.append_log(&slot.phone, "批量拉人进群", "失败", &note);
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        slot.lease.invalidate().await;
                    }
                    if is_peer_flood_error(&e)
                        || is_auth_invalid_error(&e)
                        || is_account_frozen_error(&e)
                        || matches!(rpc_name, "CHAT_ADMIN_REQUIRED" | "CHAT_WRITE_FORBIDDEN" | "USER_BANNED_IN_CHANNEL")
                    {
                        slot.retired = Some(note.clone());
                        if let Some(issue) = crate::tasks::classify_runtime_issue_from_note(&note) {
                            mgr.record_account_runtime_issue(&slot.account_id, issue, &note);
                        }
                    }
                }
            }
        }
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
    /// 目标帖子链接（如 `https://t.me/channel/123`）
    pub post_link: String,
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

pub(super) async fn run_post_engage(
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
    let parsed_src = match parse_message_link(&cfg.post_link) {
        Ok(s) => s,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("帖子链接无效: {e}"));
            return;
        }
    };
    if cfg.account_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "未选择参与互动的账号");
        return;
    }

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

    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let item_key = format!("engage:{aid}");
        if skip_keys.contains(&item_key) {
            continue;
        }
        let Some(acc) = acc_map.get(aid) else {
            seq += 1;
            task.processed += 1;
            task.failed += 1;
            mgr.record_item(&task.id, &item_key, seq, aid, &cfg.post_link, "失败", "账号已移除");
            mgr.save_task_snapshot(task);
            continue;
        };
        let label = acc.display_label();

        let lease = match mgr.acquire_account_session(acc, &settings).await {
            Ok(l) => l,
            Err(e) => {
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                seq += 1;
                task.processed += 1;
                task.failed += 1;
                mgr.record_item(&task.id, &item_key, seq, &label, &cfg.post_link, "失败", &err_str);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        let client = lease.client();

        let mut resolve_err_note: Option<String> = None;
        let (peer_ref_opt, msg_id) = match &parsed_src {
            MessageSource::Username { username, msg_id } => {
                let pr = match tokio::time::timeout(
                    Duration::from_secs(15),
                    client.resolve_username(username),
                )
                .await
                {
                    Ok(Ok(Some(peer))) => tokio::time::timeout(Duration::from_secs(10), peer.to_ref())
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .flatten(),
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
                (pr, *msg_id)
            }
            MessageSource::ChannelId {
                bare_channel_id,
                msg_id,
            } => {
                let bot_id = -(1_000_000_000_000i64 + bare_channel_id);
                let pr = match load_dialog_map(client, cancel).await {
                    Ok(m) => m.get(&bot_id).map(|(_, p)| *p),
                    Err(e) => {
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
                        }
                        resolve_err_note = Some(err_str);
                        None
                    }
                };
                (pr, *msg_id)
            }
        };

        let Some(peer_ref) = peer_ref_opt else {
            seq += 1;
            task.processed += 1;
            task.failed += 1;
            let err_note = resolve_err_note
                .unwrap_or_else(|| "无法解析目标频道（私有频道请确保该账号已加入）".to_string());
            mgr.record_item(
                &task.id,
                &item_key,
                seq,
                &label,
                &cfg.post_link,
                "失败",
                &err_note,
            );
            mgr.save_task_snapshot(task);
            continue;
        };

        let mut actions_done: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut account_fatal = false;

        // 1. 刷阅读量
        if cfg.increment_view {
            let req = tl::functions::messages::GetMessagesViews {
                peer: peer_ref.into(),
                id: vec![msg_id],
                increment: true,
            };
            match tokio::time::timeout(Duration::from_secs(12), client.invoke(&req)).await {
                Ok(Ok(_)) => actions_done.push("浏览+1".into()),
                Ok(Err(e)) => {
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        account_fatal = true;
                    }
                    errors.push(format!("浏览失败:{}", safe_invocation_error(&e)));
                }
                Err(_) => errors.push("浏览超时".into()),
            }
        }

        // 2. Emoji 表情反应
        if !account_fatal && cfg.send_reaction && !emojis.is_empty() {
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
                match tokio::time::timeout(Duration::from_secs(12), client.invoke(&req)).await {
                    Ok(Ok(_)) => actions_done.push(format!("反应 {emo}")),
                    Ok(Err(e)) => {
                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                            account_fatal = true;
                        }
                        errors.push(format!("反应失败:{}", safe_invocation_error(&e)));
                    }
                    Err(_) => errors.push("反应超时".into()),
                }
            }
        }

        // 3. 投票参与
        if !account_fatal {
            if let Some(opt_idx) = cfg.vote_option_index {
                if let Ok(Ok(msgs)) = tokio::time::timeout(
                    Duration::from_secs(12),
                    client.get_messages_by_id(peer_ref, &[msg_id]),
                )
                .await
                {
                    if let Some(Some(m)) = msgs.into_iter().next() {
                        let poll_opt_bytes = match &m.raw {
                            tl::enums::Message::Message(mm) => match &mm.media {
                                Some(tl::enums::MessageMedia::Poll(mp)) => match &mp.poll {
                                    tl::enums::Poll::Poll(p) => p.answers.get(opt_idx).and_then(|ans| {
                                        match ans {
                                            tl::enums::PollAnswer::Answer(a) => Some(a.option.clone()),
                                            _ => None,
                                        }
                                    }),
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
                            match tokio::time::timeout(Duration::from_secs(12), client.invoke(&req)).await
                            {
                                Ok(Ok(_)) => actions_done.push(format!("投票 #{}", opt_idx + 1)),
                                Ok(Err(e)) => {
                                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                        account_fatal = true;
                                    }
                                    errors.push(format!("投票失败:{}", safe_invocation_error(&e)));
                                }
                                Err(_) => errors.push("投票超时".into()),
                            }
                        } else {
                            errors.push("该帖不是投票或选项索引越界".into());
                        }
                    }
                }
            }
        }

        // 4. 关联讨论区评论（氛围组）
        if !account_fatal && cfg.enable_comment && !comments.is_empty() {
            let comment_tpl = &comments[idx % comments.len()];
            let rendered_comment = render_spintax(comment_tpl);
            if !rendered_comment.trim().is_empty() {
                let disc_req = tl::functions::messages::GetDiscussionMessage {
                    peer: peer_ref.into(),
                    msg_id,
                };
                match tokio::time::timeout(Duration::from_secs(15), client.invoke(&disc_req)).await {
                    Ok(Ok(tl::enums::messages::DiscussionMessage::Message(dm))) => {
                        if let Some((dp, reply_id)) = resolve_discussion_target(&dm) {
                            let input = grammers_client::message::InputMessage::new()
                                .text(&rendered_comment)
                                .reply_to(Some(reply_id));
                            match tokio::time::timeout(
                                Duration::from_secs(15),
                                client.send_message(dp, input),
                            )
                            .await
                            {
                                Ok(Ok(_)) => actions_done.push("评论成功".into()),
                                Ok(Err(e)) => {
                                    errors.push(format!("评论失败:{}", safe_invocation_error(&e)))
                                }
                                Err(_) => errors.push("评论超时".into()),
                            }
                        } else {
                            errors.push("该频道未开启关联讨论区".into());
                        }
                    }
                    Ok(Err(e)) => errors.push(format!("获取评论区失败:{}", safe_invocation_error(&e))),
                    Err(_) => errors.push("获取评论区超时".into()),
                }
            }
        }

        seq += 1;
        task.processed += 1;
        let note = if errors.is_empty() {
            actions_done.join(" · ")
        } else if !actions_done.is_empty() {
            format!("{}（部分异常：{}）", actions_done.join(" · "), errors.join("；"))
        } else {
            errors.join("；")
        };
        let ok = !actions_done.is_empty();
        if ok {
            task.succeeded += 1;
        } else {
            task.failed += 1;
        }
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
            &cfg.post_link,
            if ok { "成功" } else { "失败" },
            &note,
        );
        mgr.append_log(
            &acc.phone,
            "定向帖子互动",
            if ok { "成功" } else { "失败" },
            &format!("{} · {note}", cfg.post_link),
        );
        task.summary = format!(
            "帖子互动进度 {}/{}：成功 {} / 失败 {}",
            task.processed, task.total, task.succeeded, task.failed
        );
        mgr.save_task_snapshot(task);

        if idx + 1 < cfg.account_ids.len() {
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

pub(super) async fn run_spam_appeal(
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
    let appeal_body = if cfg.appeal_text.trim().is_empty() {
        "Hello Telegram team, I believe this restriction was applied by mistake. I only use this account for normal communication with colleagues and friends, and I strictly follow Telegram Terms of Service. Could you please review and lift the limitation? Thank you very much."
            .to_string()
    } else {
        cfg.appeal_text.trim().chars().take(600).collect()
    };

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = super::load_account_map(mgr);
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());

    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let item_key = format!("appeal:{aid}");
        if skip_keys.contains(&item_key) {
            continue;
        }
        let Some(acc) = acc_map.get(aid).cloned() else {
            seq += 1;
            task.processed += 1;
            task.failed += 1;
            mgr.record_item(&task.id, &item_key, seq, aid, "@SpamBot", "失败", "账号已移除");
            mgr.save_task_snapshot(task);
            continue;
        };
        let label = acc.display_label();

        let lease = match mgr.acquire_account_session(&acc, &settings).await {
            Ok(l) => l,
            Err(e) => {
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                seq += 1;
                task.processed += 1;
                task.failed += 1;
                mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "失败", &err_str);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        let client = lease.client();
        let mut resolve_err_note: Option<String> = None;
        let bot_peer = match tokio::time::timeout(
            Duration::from_secs(15),
            client.resolve_username("SpamBot"),
        )
        .await
        {
            Ok(Ok(Some(p))) => tokio::time::timeout(Duration::from_secs(10), p.to_ref())
                .await
                .ok()
                .and_then(|r| r.ok())
                .flatten(),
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
            task.processed += 1;
            task.failed += 1;
            let err_note = resolve_err_note.unwrap_or_else(|| "无法解析 @SpamBot".to_string());
            mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "失败", &err_note);
            mgr.save_task_snapshot(task);
            continue;
        };

        let send_and_wait = |text: String| async move {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let sent = match tokio::time::timeout(
                Duration::from_secs(12),
                client.send_message(bot_ref, text),
            )
            .await
            {
                Ok(Ok(m)) => m,
                Ok(Err(e)) => return Err(e),
                Err(_) => return Ok(None),
            };
            let sent_id = sent.id();
            tokio::select! {
                _ = cancel.cancelled() => return Ok(None),
                _ = tokio::time::sleep(Duration::from_millis(2200)) => {}
            }
            let mut iter = client.iter_messages(bot_ref).limit(3);
            while let Ok(Ok(Some(m))) =
                tokio::time::timeout(Duration::from_secs(8), iter.next()).await
            {
                if !m.outgoing() && m.id() > sent_id {
                    return Ok(Some(m.text().to_string()));
                }
            }
            Ok(None)
        };

        let first_reply = match send_and_wait("/start".to_string()).await {
            Ok(r) => r.unwrap_or_default(),
            Err(e) => {
                let err_str = safe_invocation_error(&e);
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                    lease.invalidate().await;
                }
                seq += 1;
                task.processed += 1;
                task.failed += 1;
                mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "失败", &err_str);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        let (r_status, r_note, r_until) = classify_spambot_reply_detailed(&first_reply);
        seq += 1;
        task.processed += 1;

        if r_status == "正常" {
            if let Ok(Some(mut fresh_acc)) = mgr.storage.get_account(&acc.id) {
                fresh_acc.restriction_status = r_status;
                fresh_acc.restriction_note = r_note.clone();
                fresh_acc.restriction_until = r_until;
                fresh_acc.restriction_checked_at = now_str();
                fresh_acc.updated_at = now_str();
                let _ = mgr.storage.upsert_account(&fresh_acc);
                mgr.emit(crate::models::SseEvent::AccountUpdated(Box::new(fresh_acc)));
            }
            task.skipped += 1;
            mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "跳过", "账号当前无任何限制，无需申诉");
        } else if first_reply.trim().is_empty() {
            task.failed += 1;
            mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "失败", "未收到 @SpamBot 回复");
        } else {
            // 依次走标准申诉问答分支
            let step1 = send_and_wait("This is a mistake".to_string())
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            let step2 = if step1.to_ascii_lowercase().contains("yes")
                || step1.to_ascii_lowercase().contains("sure")
                || step1.to_ascii_lowercase().contains("complaint")
            {
                send_and_wait("Yes".to_string())
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            } else {
                step1.clone()
            };
            let step3 = if step2.to_ascii_lowercase().contains("never")
                || step2.to_ascii_lowercase().contains("mistake")
                || step2.to_ascii_lowercase().contains("why")
            {
                send_and_wait("No! Never did any of this!".to_string())
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            } else {
                step2.clone()
            };
            let final_reply = send_and_wait(appeal_body.clone())
                .await
                .ok()
                .flatten()
                .unwrap_or(step3);
            let snippet: String = final_reply
                .replace('\n', " ")
                .trim()
                .chars()
                .take(180)
                .collect();
            let note = if snippet.is_empty() {
                "已提交申诉文案至 @SpamBot，请稍后复检".to_string()
            } else {
                format!("申诉已提交 · SpamBot 回复：{snippet}")
            };
            task.succeeded += 1;
            mgr.record_item(&task.id, &item_key, seq, &label, "@SpamBot", "成功", &note);
            mgr.append_log(&acc.phone, "SpamBot 申诉解封", "成功", &note);
        }

        mgr.save_task_snapshot(task);
        if idx + 1 < cfg.account_ids.len() && cfg.interval > 0 {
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

pub(super) async fn run_clean_dialogs(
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
    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = super::load_account_map(mgr);
    let max_per_acc = cfg.max_per_account.clamp(1, 1000);
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());

    for aid in &cfg.account_ids {
        if cancel.is_cancelled() {
            break;
        }
        let item_key = format!("clean:{aid}");
        if skip_keys.contains(&item_key) {
            continue;
        }
        let Some(acc) = acc_map.get(aid) else {
            seq += 1;
            task.processed += 1;
            task.failed += 1;
            mgr.record_item(&task.id, &item_key, seq, aid, &cfg.scope, "失败", "账号已移除");
            mgr.save_task_snapshot(task);
            continue;
        };
        let label = acc.display_label();

        let lease = match mgr.acquire_account_session(acc, &settings).await {
            Ok(l) => l,
            Err(e) => {
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                seq += 1;
                task.processed += 1;
                task.failed += 1;
                mgr.record_item(&task.id, &item_key, seq, &label, &cfg.scope, "失败", &err_str);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        let client = lease.client();

        let mut to_clean: Vec<PeerRef> = Vec::new();
        let mut iter = client.iter_dialogs();
        let mut fatal_clean_err: Option<String> = None;
        loop {
            if cancel.is_cancelled() || to_clean.len() >= max_per_acc {
                break;
            }
            match tokio::time::timeout(Duration::from_secs(15), iter.next()).await {
                Ok(Ok(Some(dialog))) => {
                    let Peer::User(u) = dialog.peer() else {
                        continue;
                    };
                    let uid = u.id().bare_id();
                    // 始终保护 Telegram 官方通知 777000、收藏夹（self）与 SpamBot
                    if uid == Some(777_000)
                        || u.is_self()
                        || u.username().is_some_and(|n| n.eq_ignore_ascii_case("spambot"))
                    {
                        continue;
                    }
                    let matched = match cfg.scope.as_str() {
                        "deleted_users" => u.deleted(),
                        "bots_only" => u.is_bot(),
                        "private_all" => true,
                        _ => u.deleted(),
                    };
                    if matched {
                        if let Ok(Ok(Some(pr))) =
                            tokio::time::timeout(Duration::from_secs(10), dialog.peer().to_ref())
                                .await
                        {
                            to_clean.push(pr);
                        }
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    let err_str = safe_invocation_error(&e);
                    mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        lease.invalidate().await;
                    }
                    fatal_clean_err = Some(format!("拉取对话列表失败：{err_str}"));
                    break;
                }
                Err(_) => {
                    if to_clean.is_empty() {
                        fatal_clean_err = Some("拉取对话列表超时（15s）".to_string());
                    }
                    break;
                }
            }
        }

        let mut cleaned = 0usize;
        let mut clean_errs = 0usize;
        if fatal_clean_err.is_none() {
            for pref in to_clean {
                if cancel.is_cancelled() {
                    break;
                }
                let req = tl::functions::messages::DeleteHistory {
                    just_clear: false,
                    revoke: cfg.revoke,
                    peer: pref.into(),
                    max_id: 0,
                    min_date: None,
                    max_date: None,
                };
                match tokio::time::timeout(Duration::from_secs(12), client.invoke(&req)).await {
                    Ok(Ok(_)) => cleaned += 1,
                    Ok(Err(e)) => {
                        clean_errs += 1;
                        let err_str = safe_invocation_error(&e);
                        mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                            lease.invalidate().await;
                            fatal_clean_err = Some(err_str);
                            break;
                        }
                    }
                    Err(_) => clean_errs += 1,
                }
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(350)) => {}
                }
            }
        }

        seq += 1;
        task.processed += 1;
        if let Some(fatal_msg) = fatal_clean_err {
            task.failed += 1;
            let note = format!("已清理 {cleaned} 个后账号异常中止：{fatal_msg}");
            mgr.record_item(&task.id, &item_key, seq, &label, &cfg.scope, "失败", &note);
            mgr.append_log(&acc.phone, "回收号清理会话", "失败", &note);
        } else if cancel.is_cancelled() {
            let note = format!("已手动停止（本次已清理 {cleaned} 个对话，可后续断点续跑）");
            mgr.record_item(&task.id, &item_key, seq, &label, &cfg.scope, "未完成", &note);
        } else {
            task.succeeded += 1;
            let note = format!(
                "已清理 {cleaned} 个对话{}",
                if clean_errs > 0 {
                    format!("（{clean_errs} 个失败）")
                } else {
                    String::new()
                }
            );
            mgr.record_item(&task.id, &item_key, seq, &label, &cfg.scope, "成功", &note);
            mgr.append_log(&acc.phone, "回收号清理会话", "成功", &note);
        }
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
