//! 群组与频道协议操作模块（全量对话同步、批量加群、安全退群与一键静音归档）。
//!
//! - 同步群组时精准区分超级群、普通群与广播频道，提取 `access_hash`、`peer_kind` 与发言权限；
//! - 退群前自动校验群主身份并保护跳过，防止误解散自建群组。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use grammers_client::Client;
use grammers_client::peer::{Dialog, Peer};
use grammers_session::types::{PeerAuth, PeerId, PeerKind, PeerRef};
use grammers_tl_types as tl;
use tokio_util::sync::CancellationToken;

use crate::error::{
    AppError, AppResult, extract_wait_error, is_account_frozen_error, is_auth_invalid_error,
    safe_invocation_error,
};
use crate::models::{AccountRecord, AppSettings, GroupTarget, GroupTargetKind, JoinedGroupInfo};
use crate::telegram::history_ops::HistoryClientPool;
use crate::telegram::limiter::{BroadcastLimiter, WaitOutcome, request_with_wait};
use crate::telegram::parser::parse_group_targets;

/// 判断 Telegram `ChatBannedRights` 当前是否禁止发送消息（永久封禁或仍在禁言有效期内）。
pub(crate) fn rights_forbid_sending(
    rights: &Option<tl::enums::ChatBannedRights>,
    now_ts: i64,
) -> bool {
    let Some(tl::enums::ChatBannedRights::Rights(r)) = rights else {
        return false;
    };
    if !r.send_messages {
        return false;
    }
    r.until_date == 0 || r.until_date == i32::MAX || (r.until_date as i64) > now_ts
}

/// 精确计算当前账号在超级群/频道内是否允许发言（综合广播频道权限、大群只读模式、个人禁言与全员禁言）。
pub(crate) fn channel_can_post(raw: &tl::types::Channel, now_ts: i64) -> bool {
    if raw.broadcast {
        return raw.creator
            || raw
                .admin_rights
                .as_ref()
                .map(|tl::enums::ChatAdminRights::Rights(r)| r.post_messages)
                .unwrap_or(false);
    }
    if raw.creator || raw.admin_rights.is_some() {
        return true;
    }
    if raw.gigagroup {
        return false;
    }
    !rights_forbid_sending(&raw.banned_rights, now_ts)
        && !rights_forbid_sending(&raw.default_banned_rights, now_ts)
}

/// 精确计算当前账号在普通群组内是否允许发言（综合群主/管理员豁免与全员禁言状态）。
pub(crate) fn chat_can_post(raw: &tl::types::Chat, now_ts: i64) -> bool {
    if raw.creator || raw.admin_rights.is_some() {
        return true;
    }
    !rights_forbid_sending(&raw.default_banned_rights, now_ts)
}

/// Extract `JoinedGroupInfo` from a grammers `Dialog` if it represents a joined group or channel.
pub fn dialog_to_joined_group(dialog: &Dialog) -> Option<(JoinedGroupInfo, PeerRef)> {
    let archived = match &dialog.raw {
        tl::enums::Dialog::Dialog(d) => d.folder_id == Some(1),
        _ => false,
    };
    let now_ts = chrono::Utc::now().timestamp();

    match dialog.peer() {
        Peer::Channel(ch) => {
            let raw = &ch.raw;
            if raw.left {
                return None;
            }
            let peer_ref = dialog.peer_ref();
            let id = peer_ref.id.bot_api_dialog_id()?;
            let username = ch.username().unwrap_or_default().to_string();
            let link = if username.is_empty() {
                String::new()
            } else {
                format!("https://t.me/{username}")
            };
            let is_creator = raw.creator;
            let is_admin = raw.admin_rights.is_some();
            let role = if is_creator {
                "群主"
            } else if is_admin {
                "管理员"
            } else {
                "成员"
            };
            let can_post = channel_can_post(raw, now_ts);
            let group_type = if raw.broadcast {
                "频道"
            } else {
                "群组（超级群）"
            };

            Some((
                JoinedGroupInfo {
                    id,
                    access_hash: raw.access_hash,
                    peer_kind: "channel".into(),
                    title: if raw.title.is_empty() {
                        "未命名频道".into()
                    } else {
                        raw.title.clone()
                    },
                    username,
                    link,
                    group_type: group_type.into(),
                    participants_count: raw.participants_count,
                    role: role.into(),
                    archived,
                    is_creator,
                    is_broadcast: raw.broadcast,
                    can_post,
                },
                peer_ref,
            ))
        }
        Peer::Group(g) => {
            let peer_ref = dialog.peer_ref();
            let id = peer_ref.id.bot_api_dialog_id()?;
            match &g.raw {
                tl::enums::Chat::Channel(raw) => {
                    if raw.left {
                        return None;
                    }
                    let username = g.username().unwrap_or_default().to_string();
                    let link = if username.is_empty() {
                        String::new()
                    } else {
                        format!("https://t.me/{username}")
                    };
                    let is_creator = raw.creator;
                    let role = if is_creator {
                        "群主"
                    } else if raw.admin_rights.is_some() {
                        "管理员"
                    } else {
                        "成员"
                    };
                    Some((
                        JoinedGroupInfo {
                            id,
                            access_hash: raw.access_hash,
                            peer_kind: "channel".into(),
                            title: if raw.title.is_empty() {
                                "未命名群组".into()
                            } else {
                                raw.title.clone()
                            },
                            username,
                            link,
                            group_type: "群组（超级群）".into(),
                            participants_count: raw.participants_count,
                            role: role.into(),
                            archived,
                            is_creator,
                            is_broadcast: raw.broadcast,
                            can_post: channel_can_post(raw, now_ts),
                        },
                        peer_ref,
                    ))
                }
                tl::enums::Chat::Chat(raw) => {
                    if raw.left || raw.deactivated || raw.migrated_to.is_some() {
                        return None;
                    }
                    let is_creator = raw.creator;
                    let role = if is_creator {
                        "群主"
                    } else if raw.admin_rights.is_some() {
                        "管理员"
                    } else {
                        "成员"
                    };
                    Some((
                        JoinedGroupInfo {
                            id,
                            access_hash: None,
                            peer_kind: "chat".into(),
                            title: if raw.title.is_empty() {
                                "未命名群组".into()
                            } else {
                                raw.title.clone()
                            },
                            username: String::new(),
                            link: String::new(),
                            group_type: "群组（普通群）".into(),
                            participants_count: Some(raw.participants_count),
                            role: role.into(),
                            archived,
                            is_creator,
                            is_broadcast: false,
                            can_post: chat_can_post(raw, now_ts),
                        },
                        peer_ref,
                    ))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// 在已建立的共享 `Client` 上拉取账号全部已加入群组与频道。
pub async fn fetch_joined_groups_with_client(
    client: &Client,
    cancel: &CancellationToken,
) -> AppResult<(bool, String, Vec<JoinedGroupInfo>)> {
    let mut groups = Vec::new();
    let mut seen = HashSet::new();
    let mut iter = client.iter_dialogs();
    let mut flood_waits = 0u8;

    loop {
        if cancel.is_cancelled() {
            return Ok((false, "读取已停止".into(), groups));
        }
        let step = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok((false, "读取已停止".into(), groups)),
            res = tokio::time::timeout(Duration::from_secs(25), iter.next()) => res,
        };
        match step {
            Ok(Ok(Some(dialog))) => {
                if let Some((info, _)) = dialog_to_joined_group(&dialog) {
                    if seen.insert(info.id) {
                        groups.push(info);
                    }
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                if let Some(wait) = extract_wait_error(&e) {
                    let secs = match wait {
                        crate::error::WaitKind::FloodWait(s)
                        | crate::error::WaitKind::SlowModeWait(s) => s,
                    };
                    if secs <= 60 && flood_waits < 3 {
                        flood_waits += 1;
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Ok((false, "读取已停止".into(), groups)),
                            _ = tokio::time::sleep(Duration::from_secs(secs)) => continue,
                        }
                    }
                }
                let msg = safe_invocation_error(&e);
                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) || groups.is_empty() {
                    return Err(AppError::bad_request(msg));
                }
                return Ok((false, msg, groups));
            }
            Err(_) => {
                if groups.is_empty() {
                    return Err(AppError::bad_request("读取群组列表超时"));
                }
                return Ok((false, "读取群组列表超时".into(), groups));
            }
        }
    }

    Ok((true, "读取完成".into(), groups))
}

pub async fn fetch_joined_groups(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &std::sync::Arc<HistoryClientPool>,
    cancel: &CancellationToken,
) -> AppResult<(bool, String, Vec<JoinedGroupInfo>)> {
    if cancel.is_cancelled() {
        return Ok((false, "读取已停止".into(), Vec::new()));
    }
    let lease = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok((false, "读取已停止".into(), Vec::new())),
        res = history_pool.acquire_task_session(account, settings) => res?,
    };
    match fetch_joined_groups_with_client(lease.client(), cancel).await {
        Ok(v) => Ok(v),
        Err(e) => {
            if matches!(
                crate::tasks::classify_runtime_issue_from_note(&e.to_string()),
                Some(
                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                        | crate::tasks::AccountRuntimeIssue::Frozen
                )
            ) {
                lease.invalidate().await;
            }
            Err(e)
        }
    }
}

/// Build an in-memory map of dialog `bot_api_dialog_id -> (JoinedGroupInfo, PeerRef)` on an existing client.
pub async fn load_dialog_map(
    client: &Client,
    cancel: &CancellationToken,
) -> AppResult<HashMap<i64, (JoinedGroupInfo, PeerRef)>> {
    let mut map = HashMap::new();
    let mut iter = client.iter_dialogs();
    let mut flood_waits = 0u8;
    loop {
        if cancel.is_cancelled() {
            return Err(AppError::bad_request("任务已停止"));
        }
        let step = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::bad_request("任务已停止")),
            res = tokio::time::timeout(Duration::from_secs(25), iter.next()) => res,
        };
        match step {
            Ok(Ok(Some(d))) => {
                if let Some((info, pref)) = dialog_to_joined_group(&d) {
                    map.insert(info.id, (info, pref));
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                if let Some(wait) = extract_wait_error(&e) {
                    let secs = match wait {
                        crate::error::WaitKind::FloodWait(s)
                        | crate::error::WaitKind::SlowModeWait(s) => s,
                    };
                    if secs <= 60 && flood_waits < 3 {
                        flood_waits += 1;
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(AppError::bad_request("任务已停止")),
                            _ = tokio::time::sleep(Duration::from_secs(secs)) => continue,
                        }
                    }
                }
                return Err(AppError::bad_request(safe_invocation_error(&e)));
            }
            Err(_) => return Err(AppError::bad_request("读取已加入群组超时")),
        }
    }
    Ok(map)
}

/// Mute all joined groups/channels and archive them, keeping excluded links unarchived (still muted).
pub async fn mute_and_archive_account<F>(
    account: &AccountRecord,
    exclusions: &[String],
    settings: &AppSettings,
    history_pool: &std::sync::Arc<HistoryClientPool>,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
    mut on_item: F,
) -> AppResult<String>
where
    F: FnMut(i64, &str, &str, &str),
{
    let lease = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok("已停止".into()),
        res = history_pool.acquire_task_session(account, settings) => res?,
    };
    let client = lease.client().clone();

    // Resolve excluded targets first before making any changes
    let mut excluded_ids: HashSet<i64> = HashSet::new();
    let joined_excl = exclusions
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    if !joined_excl.is_empty() {
        let parsed = parse_group_targets(&joined_excl)?;
        for target in parsed {
            if cancel.is_cancelled() {
                return Ok("已停止".into());
            }
            if target.kind == GroupTargetKind::Folder {
                return Err(AppError::bad_request(
                    "不归档排除设置只支持单个群组或频道链接，不支持文件夹链接。",
                ));
            }
            match target.kind {
                GroupTargetKind::Public => {
                    let res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Ok("已停止".into()),
                        r = tokio::time::timeout(
                            Duration::from_secs(20),
                            client.resolve_username(&target.value),
                        ) => r,
                    };
                    let res = match res {
                        Ok(Ok(r)) => r,
                        Ok(Err(e)) => {
                            if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                lease.invalidate().await;
                            }
                            return Err(AppError::bad_request(format!(
                                "排除链接核对失败（@{}），本次未执行：{}",
                                target.value,
                                safe_invocation_error(&e)
                            )));
                        }
                        Err(_) => {
                            return Err(AppError::bad_request(format!(
                                "排除链接核对超时（@{}），本次未执行",
                                target.value
                            )));
                        }
                    };
                    match res {
                        Some(Peer::Channel(c)) => {
                            if let Some(id) = c.id().bot_api_dialog_id() {
                                excluded_ids.insert(id);
                            }
                        }
                        Some(Peer::Group(g)) => {
                            if let Some(id) = g.id().bot_api_dialog_id() {
                                excluded_ids.insert(id);
                            }
                        }
                        _ => {
                            return Err(AppError::bad_request(format!(
                                "排除链接 @{} 无法确认是群组或频道，本次未执行。",
                                target.value
                            )));
                        }
                    }
                }
                GroupTargetKind::Invite => {
                    let check_req = tl::functions::messages::CheckChatInvite {
                        hash: target.value.clone(),
                    };
                    let res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Ok("已停止".into()),
                        r = tokio::time::timeout(
                            Duration::from_secs(20),
                            client.invoke(&check_req),
                        ) => r,
                    };
                    let res = match res {
                        Ok(Ok(r)) => r,
                        Ok(Err(e)) => {
                            if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                lease.invalidate().await;
                            }
                            return Err(AppError::bad_request(format!(
                                "排除链接核对失败，本次未执行：{}",
                                safe_invocation_error(&e)
                            )));
                        }
                        Err(_) => {
                            return Err(AppError::bad_request("排除邀请链接核对超时，本次未执行"));
                        }
                    };
                    match res {
                        tl::enums::ChatInvite::Already(a) => {
                            let peer = Peer::from_raw(&client, a.chat);
                            if let Some(id) = peer.id().bot_api_dialog_id() {
                                excluded_ids.insert(id);
                            }
                        }
                        tl::enums::ChatInvite::Peek(p) => {
                            let peer = Peer::from_raw(&client, p.chat);
                            if let Some(id) = peer.id().bot_api_dialog_id() {
                                excluded_ids.insert(id);
                            }
                        }
                        tl::enums::ChatInvite::Invite(_) => {
                            // Not joined yet, so won't appear in dialogs anyway
                        }
                    }
                }
                GroupTargetKind::Folder => unreachable!(),
            }
        }
    }

    let dialogs = match load_dialog_map(&client, cancel).await {
        Ok(d) => d,
        Err(e) => {
            if matches!(
                crate::tasks::classify_runtime_issue_from_note(&e.to_string()),
                Some(
                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                        | crate::tasks::AccountRuntimeIssue::Frozen
                )
            ) {
                lease.invalidate().await;
            }
            return Err(e);
        }
    };
    for (gid, (info, peer_ref)) in dialogs {
        if cancel.is_cancelled() {
            return Ok("已停止".into());
        }
        let tkey = gid.to_string();
        let mute_req = tl::functions::account::UpdateNotifySettings {
            peer: tl::enums::InputNotifyPeer::Peer(tl::types::InputNotifyPeer {
                peer: peer_ref.into(),
            }),
            settings: tl::enums::InputPeerNotifySettings::Settings(
                tl::types::InputPeerNotifySettings {
                    show_previews: None,
                    silent: Some(true),
                    mute_until: Some(i32::MAX),
                    sound: None,
                    stories_muted: None,
                    stories_hide_sender: None,
                    stories_sound: None,
                },
            ),
        };

        let mute_res = request_with_wait(
            limiter,
            &account.id,
            &tkey,
            cancel,
            |_, _| {},
            || client.invoke(&mute_req),
        )
        .await;

        match mute_res {
            Err(WaitOutcome::Stopped) => return Ok("已停止".into()),
            Err(WaitOutcome::Error(e)) => {
                let err_msg = safe_invocation_error(&e);
                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                    lease.invalidate().await;
                    on_item(gid, &info.title, "失败", &format!("静音失败：{err_msg}"));
                    return Err(AppError::bad_request(err_msg));
                }
                on_item(
                    gid,
                    &info.title,
                    "失败",
                    &format!("静音失败：{err_msg}"),
                );
                continue;
            }
            Ok(_) => {}
        }

        if excluded_ids.contains(&gid) {
            on_item(gid, &info.title, "成功", "已静音；按排除设置不归档");
            continue;
        }

        let archive_req = tl::functions::folders::EditPeerFolders {
            folder_peers: vec![tl::enums::InputFolderPeer::Peer(
                tl::types::InputFolderPeer {
                    peer: peer_ref.into(),
                    folder_id: 1,
                },
            )],
        };
        let arch_res = request_with_wait(
            limiter,
            &account.id,
            &tkey,
            cancel,
            |_, _| {},
            || client.invoke(&archive_req),
        )
        .await;

        match arch_res {
            Err(WaitOutcome::Stopped) => {
                on_item(gid, &info.title, "未完成", "已停止；静音成功");
                return Ok("已停止".into());
            }
            Err(WaitOutcome::Error(e)) => {
                let err_msg = safe_invocation_error(&e);
                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                    lease.invalidate().await;
                    on_item(
                        gid,
                        &info.title,
                        "未完成",
                        &format!("静音成功；归档失败：{err_msg}"),
                    );
                    return Err(AppError::bad_request(err_msg));
                }
                on_item(
                    gid,
                    &info.title,
                    "未完成",
                    &format!("静音成功；归档失败：{err_msg}"),
                );
            }
            Ok(_) => {
                on_item(gid, &info.title, "成功", "已静音并归档");
            }
        }
    }

    Ok("处理结束".into())
}

/// 从 `Updates` 响应中提取新加入的群组/频道 `InputPeer` 列表，供加群后立即静音并归档使用。
fn extract_input_peers_from_updates(updates: &tl::enums::Updates) -> Vec<tl::enums::InputPeer> {
    let chats = match updates {
        tl::enums::Updates::Updates(u) => &u.chats,
        tl::enums::Updates::Combined(u) => &u.chats,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for c in chats {
        match c {
            tl::enums::Chat::Channel(ch) => {
                if let Some(ah) = ch.access_hash {
                    out.push(tl::enums::InputPeer::Channel(
                        tl::types::InputPeerChannel {
                            channel_id: ch.id,
                            access_hash: ah,
                        },
                    ));
                }
            }
            tl::enums::Chat::Chat(ch) if !ch.deactivated => {
                out.push(tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
                    chat_id: ch.id,
                }));
            }
            _ => {}
        }
    }
    out
}

/// 对刚加入的一组 `InputPeer` 立即执行静音并归档到归档文件夹（`folder_id = 1`），返回成功处理的群数。
pub async fn mute_and_archive_peers(
    client: &Client,
    account_id: &str,
    peers: &[tl::enums::InputPeer],
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
) -> usize {
    if peers.is_empty() || cancel.is_cancelled() {
        return 0;
    }
    let mut ok_count = 0usize;
    let mut folder_peers = Vec::with_capacity(peers.len());
    let mut fatal_abort = false;
    for (i, peer) in peers.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let tkey = format!("auto_mute:{i}");
        let mute_req = tl::functions::account::UpdateNotifySettings {
            peer: tl::enums::InputNotifyPeer::Peer(tl::types::InputNotifyPeer {
                peer: peer.clone(),
            }),
            settings: tl::enums::InputPeerNotifySettings::Settings(
                tl::types::InputPeerNotifySettings {
                    show_previews: None,
                    silent: Some(true),
                    mute_until: Some(i32::MAX),
                    sound: None,
                    stories_muted: None,
                    stories_hide_sender: None,
                    stories_sound: None,
                },
            ),
        };
        match request_with_wait(limiter, account_id, &tkey, cancel, |_, _| {}, || {
            client.invoke(&mute_req)
        })
        .await
        {
            Ok(_) => {
                ok_count += 1;
            }
            Err(WaitOutcome::Stopped) => {
                fatal_abort = true;
                break;
            }
            Err(WaitOutcome::Error(e))
                if is_auth_invalid_error(&e) || is_account_frozen_error(&e) =>
            {
                fatal_abort = true;
                break;
            }
            Err(_) => {}
        }
        folder_peers.push(tl::enums::InputFolderPeer::Peer(
            tl::types::InputFolderPeer {
                peer: peer.clone(),
                folder_id: 1,
            },
        ));
    }
    if !fatal_abort && !folder_peers.is_empty() && !cancel.is_cancelled() {
        let archive_req = tl::functions::folders::EditPeerFolders { folder_peers };
        let _ = request_with_wait(limiter, account_id, "auto_archive", cancel, |_, _| {}, || {
            client.invoke(&archive_req)
        })
        .await;
    }
    ok_count
}

/// Join one group/channel/folder target using an already connected & authorized client.
/// Returns `(state, note, joined_peers)` where `joined_peers` are the newly joined `InputPeer`s (for optional auto mute & archive).
pub async fn join_one_target_with_peers<R>(
    client: &Client,
    account_id: &str,
    target: &GroupTarget,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
    mut report_wait: R,
) -> (String, String, Vec<tl::enums::InputPeer>)
where
    R: FnMut(&str, u64),
{
    let tkey = format!("{:?}:{}", target.kind, target.value);

    match target.kind {
        GroupTargetKind::Public => {
            let resolved = match request_with_wait(
                limiter,
                account_id,
                &tkey,
                cancel,
                &mut report_wait,
                || client.resolve_username(&target.value),
            )
            .await
            {
                Ok(Some(p)) => p,
                Ok(None) => return ("失败".into(), "群用户名不存在".into(), Vec::new()),
                Err(WaitOutcome::Stopped) => return ("已停止".into(), "已停止".into(), Vec::new()),
                Err(WaitOutcome::Error(e)) => {
                    return ("失败".into(), safe_invocation_error(&e), Vec::new());
                }
            };

            let (kind_label, already_in, peer_ref) = match &resolved {
                Peer::Channel(c) => {
                    let left = c.raw.left;
                    let r = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return ("已停止".into(), "已停止".into(), Vec::new()),
                        res = tokio::time::timeout(Duration::from_secs(10), c.to_ref()) => {
                            res.ok().and_then(|v| v.ok()).flatten()
                        }
                    };
                    ("频道", !left, r)
                }
                Peer::Group(g) => {
                    let left = match &g.raw {
                        tl::enums::Chat::Channel(ch) => ch.left,
                        tl::enums::Chat::Chat(ch) => ch.left,
                        _ => true,
                    };
                    let r = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return ("已停止".into(), "已停止".into(), Vec::new()),
                        res = tokio::time::timeout(Duration::from_secs(10), g.to_ref()) => {
                            res.ok().and_then(|v| v.ok()).flatten()
                        }
                    };
                    ("群组", !left, r)
                }
                _ => return ("失败".into(), "目标不是群组或频道".into(), Vec::new()),
            };

            if already_in {
                return (
                    "跳过".into(),
                    format!("已在{kind_label}内 · 无需重复加入"),
                    Vec::new(),
                );
            }
            let Some(pref) = peer_ref else {
                return ("失败".into(), "群组不可访问或缺少访问凭据".into(), Vec::new());
            };

            let join_req = tl::functions::channels::JoinChannel {
                channel: pref.into(),
            };
            let join_res = request_with_wait(
                limiter,
                account_id,
                &tkey,
                cancel,
                &mut report_wait,
                || client.invoke(&join_req),
            )
            .await;

            match join_res {
                Ok(_) => (
                    "成功".into(),
                    format!("{kind_label} · 加入成功"),
                    vec![pref.into()],
                ),
                Err(WaitOutcome::Stopped) => ("已停止".into(), "已停止".into(), Vec::new()),
                Err(WaitOutcome::Error(e)) => {
                    let (s, n) = classify_join_error(&e);
                    (s, n, Vec::new())
                }
            }
        }
        GroupTargetKind::Invite => {
            let check_req = tl::functions::messages::CheckChatInvite {
                hash: target.value.clone(),
            };
            let check = match request_with_wait(
                limiter,
                account_id,
                &tkey,
                cancel,
                &mut report_wait,
                || client.invoke(&check_req),
            )
            .await
            {
                Ok(v) => v,
                Err(WaitOutcome::Stopped) => return ("已停止".into(), "已停止".into(), Vec::new()),
                Err(WaitOutcome::Error(e)) => {
                    let (s, n) = classify_join_error(&e);
                    return (s, n, Vec::new());
                }
            };

            match check {
                tl::enums::ChatInvite::Already(a) => {
                    let title = match &a.chat {
                        tl::enums::Chat::Channel(c) => c.title.clone(),
                        tl::enums::Chat::Chat(c) => c.title.clone(),
                        _ => String::new(),
                    };
                    return (
                        "跳过".into(),
                        if title.is_empty() {
                            "已在群内 · 无需重复加入".into()
                        } else {
                            format!("已在群内（{title}）· 无需重复加入")
                        },
                        Vec::new(),
                    );
                }
                tl::enums::ChatInvite::Invite(inv) if inv.subscription_pricing.is_some() => {
                    return (
                        "失败".into(),
                        "该邀请为付费订阅频道，未自动加入".into(),
                        Vec::new(),
                    );
                }
                _ => {}
            }

            let import_req = tl::functions::messages::ImportChatInvite {
                hash: target.value.clone(),
            };
            let import_res = request_with_wait(
                limiter,
                account_id,
                &tkey,
                cancel,
                &mut report_wait,
                || client.invoke(&import_req),
            )
            .await;

            match import_res {
                Ok(tl::enums::messages::ChatInviteJoinResult::Ok(ok)) => {
                    let peers = extract_input_peers_from_updates(&ok.updates);
                    ("成功".into(), "私有邀请 · 加入成功".into(), peers)
                }
                Ok(tl::enums::messages::ChatInviteJoinResult::WebView(_)) => (
                    "待审核".into(),
                    "该私有邀请需在 Telegram 小程序完成验证后方可入群".into(),
                    Vec::new(),
                ),
                Err(WaitOutcome::Stopped) => ("已停止".into(), "已停止".into(), Vec::new()),
                Err(WaitOutcome::Error(e)) => {
                    let (s, n) = classify_join_error(&e);
                    (s, n, Vec::new())
                }
            }
        }
        GroupTargetKind::Folder => {
            let check_folder_req = tl::functions::chatlists::CheckChatlistInvite {
                slug: target.value.clone(),
            };
            let check = match request_with_wait(
                limiter,
                account_id,
                &tkey,
                cancel,
                &mut report_wait,
                || client.invoke(&check_folder_req),
            )
            .await
            {
                Ok(v) => v,
                Err(WaitOutcome::Stopped) => return ("已停止".into(), "已停止".into(), Vec::new()),
                Err(WaitOutcome::Error(e)) => {
                    let (s, n) = classify_join_error(&e);
                    return (s, n, Vec::new());
                }
            };

            let (peers_to_join, chats) = match check {
                tl::enums::chatlists::ChatlistInvite::Already(a) => (a.missing_peers, a.chats),
                tl::enums::chatlists::ChatlistInvite::Invite(i) => (i.peers, i.chats),
            };

            if peers_to_join.is_empty() {
                return ("跳过".into(), "共享文件夹内目标已全部加入".into(), Vec::new());
            }

            // Build lookup from bare id -> InputPeer & title
            let mut input_peers: Vec<tl::enums::InputPeer> = Vec::new();
            let mut titles: Vec<String> = Vec::new();
            let mut chat_map: HashMap<i64, &tl::enums::Chat> = HashMap::new();
            for c in &chats {
                match c {
                    tl::enums::Chat::Channel(ch) => {
                        chat_map.insert(ch.id, c);
                    }
                    tl::enums::Chat::Chat(ch) => {
                        chat_map.insert(ch.id, c);
                    }
                    _ => {}
                }
            }

            for p in &peers_to_join {
                match p {
                    tl::enums::Peer::Channel(pc) => {
                        if let Some(tl::enums::Chat::Channel(ch)) = chat_map.get(&pc.channel_id) {
                            if let Some(ah) = ch.access_hash {
                                input_peers.push(tl::enums::InputPeer::Channel(
                                    tl::types::InputPeerChannel {
                                        channel_id: ch.id,
                                        access_hash: ah,
                                    },
                                ));
                                let kind = if ch.broadcast { "频道" } else { "群组" };
                                titles.push(format!("{}（{kind}）", ch.title));
                            }
                        }
                    }
                    tl::enums::Peer::Chat(pc) => {
                        if let Some(tl::enums::Chat::Chat(ch)) = chat_map.get(&pc.chat_id) {
                            if !ch.deactivated {
                                input_peers.push(tl::enums::InputPeer::Chat(
                                    tl::types::InputPeerChat { chat_id: ch.id },
                                ));
                                titles.push(format!("{}（群组）", ch.title));
                            }
                        }
                    }
                    _ => {}
                }
            }

            if input_peers.is_empty() {
                return ("跳过".into(), "共享文件夹中没有可加入的目标".into(), Vec::new());
            }

            let count = input_peers.len();
            let peers_for_mute = input_peers.clone();
            let join_folder_req = tl::functions::chatlists::JoinChatlistInvite {
                slug: target.value.clone(),
                peers: input_peers,
            };
            let join_res = request_with_wait(
                limiter,
                account_id,
                &tkey,
                cancel,
                &mut report_wait,
                || client.invoke(&join_folder_req),
            )
            .await;

            match join_res {
                Ok(_) => {
                    let preview = if titles.len() > 8 {
                        format!(
                            "{} 等（共 {count} 个）",
                            titles[..8].join("、")
                        )
                    } else {
                        titles.join("、")
                    };
                    (
                        "成功".into(),
                        format!("共享文件夹 · 已加入 {count} 个目标；{preview}"),
                        peers_for_mute,
                    )
                }
                Err(WaitOutcome::Stopped) => ("已停止".into(), "已停止".into(), Vec::new()),
                Err(WaitOutcome::Error(e)) => {
                    let (s, n) = classify_join_error(&e);
                    (s, n, Vec::new())
                }
            }
        }
    }
}

/// 兼容旧调用签名的单目标加群封装。
#[allow(dead_code)]
pub async fn join_one_target<R>(
    client: &Client,
    account_id: &str,
    target: &GroupTarget,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
    report_wait: R,
) -> (String, String)
where
    R: FnMut(&str, u64),
{
    let (s, n, _) =
        join_one_target_with_peers(client, account_id, target, limiter, cancel, report_wait).await;
    (s, n)
}

fn classify_join_error(err: &grammers_mtsender::InvocationError) -> (String, String) {
    if let grammers_mtsender::InvocationError::Rpc(rpc) = err {
        match rpc.name.as_str() {
            "USER_ALREADY_PARTICIPANT" => {
                return ("跳过".into(), "已在群内 · 无需重复加入".into());
            }
            "INVITE_REQUEST_SENT" => {
                return ("待审核".into(), "已提交入群申请，等待管理员审核".into());
            }
            _ => {}
        }
    }
    ("失败".into(), safe_invocation_error(err))
}

/// Leave a single group/channel (skips if creator or already left).
pub async fn leave_one_group(
    client: &Client,
    info: &JoinedGroupInfo,
    peer_ref: PeerRef,
) -> (String, String) {
    if info.is_creator {
        return (
            "跳过".into(),
            "当前账号为群主，请先在 Telegram 中处理群主身份".into(),
        );
    }

    let res = match peer_ref.id.kind() {
        PeerKind::Channel => tokio::time::timeout(
            Duration::from_secs(20),
            client.invoke(&tl::functions::channels::LeaveChannel {
                channel: peer_ref.into(),
            }),
        )
        .await
        .map(|r| r.map(|_| ())),
        PeerKind::Chat => tokio::time::timeout(
            Duration::from_secs(20),
            client.invoke(&tl::functions::messages::DeleteChatUser {
                revoke_history: false,
                chat_id: peer_ref.into(),
                user_id: tl::enums::InputUser::UserSelf,
            }),
        )
        .await
        .map(|r| r.map(|_| ())),
        _ => return ("跳过".into(), "不是群组或频道".into()),
    };

    match res {
        Ok(Ok(())) => ("成功".into(), "Telegram 已确认退出群组".into()),
        Ok(Err(grammers_mtsender::InvocationError::Rpc(ref rpc)))
            if rpc.name == "USER_NOT_PARTICIPANT" =>
        {
            ("跳过".into(), "当前账号已不在该群组内".into())
        }
        Ok(Err(e)) if crate::error::is_uncertain_network_error(&e) => (
            "结果未知".into(),
            format!("{}；请核实群组状态，未自动重试", safe_invocation_error(&e)),
        ),
        Ok(Err(e)) => ("失败".into(), safe_invocation_error(&e)),
        Err(_) => (
            "结果未知".into(),
            "请求超时或连接中断，请核实群组状态；未自动重试".into(),
        ),
    }
}

/// 通过跨任务共享限流器退出单个群组/频道（命中 `FLOOD_WAIT` 时自动等待并重试，而不是直接报错失败）。
pub async fn leave_one_group_with_limiter<R>(
    client: &Client,
    account_id: &str,
    info: &JoinedGroupInfo,
    peer_ref: PeerRef,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
    report_wait: R,
) -> (String, String)
where
    R: FnMut(&str, u64),
{
    if info.is_creator {
        return (
            "跳过".into(),
            "当前账号为群主，请先在 Telegram 中处理群主身份".into(),
        );
    }
    if !matches!(peer_ref.id.kind(), PeerKind::Channel | PeerKind::Chat) {
        return ("跳过".into(), "不是群组或频道".into());
    }

    let tkey = format!("leave:{}", info.id);
    let res = request_with_wait(limiter, account_id, &tkey, cancel, report_wait, || async {
        match peer_ref.id.kind() {
            PeerKind::Channel => client
                .invoke(&tl::functions::channels::LeaveChannel {
                    channel: peer_ref.into(),
                })
                .await
                .map(|_| ()),
            PeerKind::Chat => client
                .invoke(&tl::functions::messages::DeleteChatUser {
                    revoke_history: false,
                    chat_id: peer_ref.into(),
                    user_id: tl::enums::InputUser::UserSelf,
                })
                .await
                .map(|_| ()),
            _ => Ok(()),
        }
    })
    .await;

    match res {
        Ok(()) => ("成功".into(), "Telegram 已确认退出群组".into()),
        Err(WaitOutcome::Stopped) => ("已停止".into(), "退群任务已停止".into()),
        Err(WaitOutcome::Error(e)) => {
            if matches!(
                &e,
                grammers_mtsender::InvocationError::Rpc(rpc) if rpc.name == "USER_NOT_PARTICIPANT"
            ) {
                ("跳过".into(), "当前账号已不在该群组内".into())
            } else if crate::error::is_uncertain_network_error(&e) {
                (
                    "结果未知".into(),
                    format!("{}；请核实群组状态，未自动重试", safe_invocation_error(&e)),
                )
            } else {
                ("失败".into(), safe_invocation_error(&e))
            }
        }
    }
}

/// 按 Bot API 风格 `dialog_id` 与可选 `access_hash` 构造 `PeerRef`：
/// - 超级群/频道（`Channel`）与个人用户（`User`）必须携带有效 `access_hash`，缺失时返回 `None`，严禁伪造 `0` 触发 `CHANNEL_INVALID`；
/// - 传统普通群（`Chat`）无需 `access_hash`，允许 `None`。
#[allow(dead_code)]
pub fn peer_ref_from_parts(id: i64, access_hash: Option<i64>) -> Option<PeerRef> {
    let pid = PeerId::from_bot_api_dialog_id(id)?;
    let auth = match pid.kind() {
        PeerKind::Chat => PeerAuth::default(),
        PeerKind::Channel | PeerKind::User => PeerAuth::from_hash(access_hash?),
    };
    Some(PeerRef { id: pid, auth })
}

/// 单条待加群/频道/共享文件夹链接的轻量化预检验活结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LinkPrecheckItem {
    pub link: String,
    pub label: String,
    /// `"public"` | `"invite"` | `"folder"`
    pub target_kind: String,
    /// `"ok"` | `"already_joined"` | `"approval_required"` | `"paid"` | `"invalid"` | `"error"`
    pub status: String,
    /// `"群组"` | `"频道"` | `"文件夹"` | `"未知"`
    pub entity_type: String,
    pub title: String,
    pub participants_count: Option<i32>,
    pub request_needed: bool,
    pub is_broadcast: bool,
    pub note: String,
}

fn chat_meta_from_tl(chat: &tl::enums::Chat) -> (String, String, bool, Option<i32>) {
    match chat {
        tl::enums::Chat::Channel(c) => {
            let is_bc = c.broadcast;
            let et = if is_bc { "频道" } else { "群组" }.to_string();
            (c.title.clone(), et, is_bc, c.participants_count)
        }
        tl::enums::Chat::Chat(c) => (
            c.title.clone(),
            "群组".to_string(),
            false,
            Some(c.participants_count),
        ),
        _ => (String::new(), "未知".to_string(), false, None),
    }
}

/// 使用单个探测账号的共享 `Client` 批量轻量化验活目标链接（不实际加群），
/// 识别公开/私有群组、广播频道、管理员审批群、付费订阅频道及失效链接；监听 `cancel` 以便服务关闭时立即中止。
pub async fn precheck_group_targets(
    client: &Client,
    targets: &[GroupTarget],
    cancel: &CancellationToken,
) -> Vec<LinkPrecheckItem> {
    let mut out = Vec::with_capacity(targets.len());
    let mut abort_reason: Option<String> = None;
    for (idx, target) in targets.iter().enumerate() {
        if cancel.is_cancelled() && abort_reason.is_none() {
            abort_reason = Some("服务正在关闭，已中止后续验活".into());
        }
        let target_kind = match target.kind {
            GroupTargetKind::Public => "public",
            GroupTargetKind::Invite => "invite",
            GroupTargetKind::Folder => "folder",
        }
        .to_string();
        if let Some(ref reason) = abort_reason {
            out.push(LinkPrecheckItem {
                link: target.link.clone(),
                label: target.label.clone(),
                target_kind,
                status: "error".into(),
                entity_type: if target.kind == GroupTargetKind::Folder {
                    "文件夹"
                } else {
                    "未知"
                }
                .into(),
                title: String::new(),
                participants_count: None,
                request_needed: false,
                is_broadcast: false,
                note: reason.clone(),
            });
            continue;
        }
        if idx > 0 {
            let cancelled = tokio::select! {
                biased;
                _ = cancel.cancelled() => true,
                _ = tokio::time::sleep(Duration::from_millis(350)) => false,
            };
            if cancelled {
                let reason = "服务正在关闭，已中止后续验活".to_string();
                abort_reason = Some(reason.clone());
                out.push(LinkPrecheckItem {
                    link: target.link.clone(),
                    label: target.label.clone(),
                    target_kind,
                    status: "error".into(),
                    entity_type: if target.kind == GroupTargetKind::Folder {
                        "文件夹"
                    } else {
                        "未知"
                    }
                    .into(),
                    title: String::new(),
                    participants_count: None,
                    request_needed: false,
                    is_broadcast: false,
                    note: reason,
                });
                continue;
            }
        }

        let item = match target.kind {
            GroupTargetKind::Public => {
                let res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    r = tokio::time::timeout(
                        Duration::from_secs(15),
                        client.resolve_username(&target.value),
                    ) => Some(r),
                };
                let Some(res) = res else {
                    let reason = "服务正在关闭，已中止后续验活".to_string();
                    abort_reason = Some(reason.clone());
                    out.push(LinkPrecheckItem {
                        link: target.link.clone(),
                        label: target.label.clone(),
                        target_kind,
                        status: "error".into(),
                        entity_type: "未知".into(),
                        title: String::new(),
                        participants_count: None,
                        request_needed: false,
                        is_broadcast: false,
                        note: reason,
                    });
                    continue;
                };
                match res {
                    Ok(Ok(Some(Peer::Channel(c)))) => {
                        let is_bc = c.raw.broadcast;
                        let et = if is_bc { "频道" } else { "群组" };
                        let already = !c.raw.left;
                        let req_needed = c.raw.join_request;
                        let (status, note) = if already {
                            ("already_joined", format!("探测号已在该{et}内"))
                        } else if req_needed {
                            ("approval_required", format!("公开{et}需管理员审批加入"))
                        } else {
                            ("ok", format!("有效公开{et}"))
                        };
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: status.into(),
                            entity_type: et.into(),
                            title: c.raw.title.clone(),
                            participants_count: c.raw.participants_count,
                            request_needed: req_needed,
                            is_broadcast: is_bc,
                            note,
                        }
                    }
                    Ok(Ok(Some(Peer::Group(g)))) => {
                        let (title, et, is_bc, cnt) = chat_meta_from_tl(&g.raw);
                        let (left, req_needed) = match &g.raw {
                            tl::enums::Chat::Channel(ch) => (ch.left, ch.join_request),
                            tl::enums::Chat::Chat(ch) => (ch.left, false),
                            _ => (true, false),
                        };
                        let (status, note) = if !left {
                            ("already_joined", "探测号已在该群内".to_string())
                        } else if req_needed {
                            ("approval_required", "公开群组需管理员审批加入".to_string())
                        } else {
                            ("ok", "有效公开群组".to_string())
                        };
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: status.into(),
                            entity_type: et,
                            title,
                            participants_count: cnt,
                            request_needed: req_needed,
                            is_broadcast: is_bc,
                            note,
                        }
                    }
                    Ok(Ok(Some(_))) => LinkPrecheckItem {
                        link: target.link.clone(),
                        label: target.label.clone(),
                        target_kind,
                        status: "invalid".into(),
                        entity_type: "未知".into(),
                        title: String::new(),
                        participants_count: None,
                        request_needed: false,
                        is_broadcast: false,
                        note: "目标为个人/机器人或非标准群组实体".into(),
                    },
                    Ok(Ok(None)) => LinkPrecheckItem {
                        link: target.link.clone(),
                        label: target.label.clone(),
                        target_kind,
                        status: "invalid".into(),
                        entity_type: "未知".into(),
                        title: String::new(),
                        participants_count: None,
                        request_needed: false,
                        is_broadcast: false,
                        note: "用户名不存在或已注销".into(),
                    },
                    Ok(Err(e)) => {
                        let is_invalid = matches!(
                            &e,
                            grammers_mtsender::InvocationError::Rpc(rpc)
                                if matches!(
                                    rpc.name.as_str(),
                                    "USERNAME_NOT_OCCUPIED" | "USERNAME_INVALID"
                                )
                        );
                        let note = safe_invocation_error(&e);
                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                            abort_reason = Some("探测账号状态异常，已中止后续验活".into());
                        } else if let Some(wait) = extract_wait_error(&e) {
                            let secs = match wait {
                                crate::error::WaitKind::FloodWait(s)
                                | crate::error::WaitKind::SlowModeWait(s) => s,
                            };
                            abort_reason = Some(format!(
                                "探测账号触发限流（需等待 {secs}s），已中止后续验活以防封控"
                            ));
                        }
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: if is_invalid { "invalid" } else { "error" }.into(),
                            entity_type: "未知".into(),
                            title: String::new(),
                            participants_count: None,
                            request_needed: false,
                            is_broadcast: false,
                            note,
                        }
                    }
                    Err(_) => LinkPrecheckItem {
                        link: target.link.clone(),
                        label: target.label.clone(),
                        target_kind,
                        status: "error".into(),
                        entity_type: "未知".into(),
                        title: String::new(),
                        participants_count: None,
                        request_needed: false,
                        is_broadcast: false,
                        note: "探测超时".into(),
                    },
                }
            }
            GroupTargetKind::Invite => {
                let req = tl::functions::messages::CheckChatInvite {
                    hash: target.value.clone(),
                };
                let res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => Some(r),
                };
                let Some(res) = res else {
                    let reason = "服务正在关闭，已中止后续验活".to_string();
                    abort_reason = Some(reason.clone());
                    out.push(LinkPrecheckItem {
                        link: target.link.clone(),
                        label: target.label.clone(),
                        target_kind,
                        status: "error".into(),
                        entity_type: "未知".into(),
                        title: String::new(),
                        participants_count: None,
                        request_needed: false,
                        is_broadcast: false,
                        note: reason,
                    });
                    continue;
                };
                match res {
                    Ok(Ok(tl::enums::ChatInvite::Already(a))) => {
                        let (title, et, is_bc, cnt) = chat_meta_from_tl(&a.chat);
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: "already_joined".into(),
                            entity_type: et,
                            title,
                            participants_count: cnt,
                            request_needed: false,
                            is_broadcast: is_bc,
                            note: "探测号已在群内（邀请链接仍有效）".into(),
                        }
                    }
                    Ok(Ok(tl::enums::ChatInvite::Invite(inv))) => {
                        let is_bc = inv.broadcast && !inv.megagroup;
                        let et = if is_bc { "频道" } else { "群组" };
                        let (status, note) = if inv.subscription_pricing.is_some() {
                            ("paid", "付费订阅频道，无法自动加入".to_string())
                        } else if inv.request_needed {
                            ("approval_required", format!("需管理员审批入{et}"))
                        } else {
                            ("ok", format!("有效私有{et}邀请"))
                        };
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: status.into(),
                            entity_type: et.into(),
                            title: inv.title,
                            participants_count: Some(inv.participants_count),
                            request_needed: inv.request_needed,
                            is_broadcast: is_bc,
                            note,
                        }
                    }
                    Ok(Ok(tl::enums::ChatInvite::Peek(p))) => {
                        let (title, et, is_bc, cnt) = chat_meta_from_tl(&p.chat);
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: "ok".into(),
                            entity_type: et,
                            title,
                            participants_count: cnt,
                            request_needed: false,
                            is_broadcast: is_bc,
                            note: "有效预览邀请链接".into(),
                        }
                    }
                    Ok(Err(e)) => {
                        let is_invalid = matches!(
                            &e,
                            grammers_mtsender::InvocationError::Rpc(rpc)
                                if matches!(
                                    rpc.name.as_str(),
                                    "INVITE_HASH_EXPIRED"
                                        | "INVITE_HASH_INVALID"
                                        | "INVITE_HASH_EMPTY"
                                )
                        );
                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                            abort_reason = Some("探测账号状态异常，已中止后续验活".into());
                        } else if let Some(wait) = extract_wait_error(&e) {
                            let secs = match wait {
                                crate::error::WaitKind::FloodWait(s)
                                | crate::error::WaitKind::SlowModeWait(s) => s,
                            };
                            abort_reason = Some(format!(
                                "探测账号触发限流（需等待 {secs}s），已中止后续验活以防封控"
                            ));
                        }
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: if is_invalid { "invalid" } else { "error" }.into(),
                            entity_type: "未知".into(),
                            title: String::new(),
                            participants_count: None,
                            request_needed: false,
                            is_broadcast: false,
                            note: if is_invalid {
                                "邀请链接已过期或已被撤销".into()
                            } else {
                                safe_invocation_error(&e)
                            },
                        }
                    }
                    Err(_) => LinkPrecheckItem {
                        link: target.link.clone(),
                        label: target.label.clone(),
                        target_kind,
                        status: "error".into(),
                        entity_type: "未知".into(),
                        title: String::new(),
                        participants_count: None,
                        request_needed: false,
                        is_broadcast: false,
                        note: "探测超时".into(),
                    },
                }
            }
            GroupTargetKind::Folder => {
                let req = tl::functions::chatlists::CheckChatlistInvite {
                    slug: target.value.clone(),
                };
                let res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => Some(r),
                };
                let Some(res) = res else {
                    let reason = "服务正在关闭，已中止后续验活".to_string();
                    abort_reason = Some(reason.clone());
                    out.push(LinkPrecheckItem {
                        link: target.link.clone(),
                        label: target.label.clone(),
                        target_kind,
                        status: "error".into(),
                        entity_type: "文件夹".into(),
                        title: String::new(),
                        participants_count: None,
                        request_needed: false,
                        is_broadcast: false,
                        note: reason,
                    });
                    continue;
                };
                match res {
                    Ok(Ok(tl::enums::chatlists::ChatlistInvite::Already(a))) => {
                        let total = a.chats.len();
                        let missing = a.missing_peers.len();
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: if missing == 0 { "already_joined" } else { "ok" }.into(),
                            entity_type: "文件夹".into(),
                            title: format!("共享文件夹（共 {total} 群）"),
                            participants_count: Some(total as i32),
                            request_needed: false,
                            is_broadcast: false,
                            note: if missing == 0 {
                                "探测号已加入文件夹内全部目标".into()
                            } else {
                                format!("有效共享文件夹（待加 {missing} / 共 {total}）")
                            },
                        }
                    }
                    Ok(Ok(tl::enums::chatlists::ChatlistInvite::Invite(i))) => {
                        let total = i.chats.len();
                        let tl::enums::TextWithEntities::Entities(t) = &i.title;
                        let title = if t.text.trim().is_empty() {
                            format!("共享文件夹（共 {total} 群）")
                        } else {
                            format!("{}（共 {total} 群）", t.text.trim())
                        };
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: "ok".into(),
                            entity_type: "文件夹".into(),
                            title,
                            participants_count: Some(total as i32),
                            request_needed: false,
                            is_broadcast: false,
                            note: format!("有效共享文件夹（含 {total} 个群组/频道）"),
                        }
                    }
                    Ok(Err(e)) => {
                        let is_invalid = matches!(
                            &e,
                            grammers_mtsender::InvocationError::Rpc(rpc)
                                if matches!(
                                    rpc.name.as_str(),
                                    "INVITE_SLUG_EXPIRED"
                                        | "INVITE_SLUG_INVALID"
                                        | "INVITE_SLUG_EMPTY"
                                )
                        );
                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                            abort_reason = Some("探测账号状态异常，已中止后续验活".into());
                        } else if let Some(wait) = extract_wait_error(&e) {
                            let secs = match wait {
                                crate::error::WaitKind::FloodWait(s)
                                | crate::error::WaitKind::SlowModeWait(s) => s,
                            };
                            abort_reason = Some(format!(
                                "探测账号触发限流（需等待 {secs}s），已中止后续验活以防封控"
                            ));
                        }
                        LinkPrecheckItem {
                            link: target.link.clone(),
                            label: target.label.clone(),
                            target_kind,
                            status: if is_invalid { "invalid" } else { "error" }.into(),
                            entity_type: "文件夹".into(),
                            title: String::new(),
                            participants_count: None,
                            request_needed: false,
                            is_broadcast: false,
                            note: if is_invalid {
                                "共享文件夹链接已失效".into()
                            } else {
                                safe_invocation_error(&e)
                            },
                        }
                    }
                    Err(_) => LinkPrecheckItem {
                        link: target.link.clone(),
                        label: target.label.clone(),
                        target_kind,
                        status: "error".into(),
                        entity_type: "文件夹".into(),
                        title: String::new(),
                        participants_count: None,
                        request_needed: false,
                        is_broadcast: false,
                        note: "探测超时".into(),
                    },
                }
            }
        };
        out.push(item);
    }
    out
}
