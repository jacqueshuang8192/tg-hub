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
                    is_forum: raw.forum,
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
                            is_forum: raw.forum,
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
                            is_forum: false,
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
    on_item: F,
) -> AppResult<String>
where
    F: FnMut(i64, &str, &str, &str),
{
    let empty_skip = HashSet::new();
    mute_and_archive_account_with_skip(
        account,
        exclusions,
        &empty_skip,
        settings,
        history_pool,
        limiter,
        cancel,
        on_item,
    )
    .await
}

/// Mute all joined groups/channels and archive them, skipping `skip_gids` (already finished on resume)
/// and keeping excluded links unarchived (still muted).
#[allow(clippy::too_many_arguments)]
pub async fn mute_and_archive_account_with_skip<F>(
    account: &AccountRecord,
    exclusions: &[String],
    skip_gids: &HashSet<i64>,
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
                            if is_auth_invalid_error(&e)
                                || is_account_frozen_error(&e)
                                || matches!(
                                    e,
                                    grammers_mtsender::InvocationError::Dropped(_)
                                        | grammers_mtsender::InvocationError::Transport(_)
                                )
                            {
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
                            if is_auth_invalid_error(&e)
                                || is_account_frozen_error(&e)
                                || matches!(
                                    e,
                                    grammers_mtsender::InvocationError::Dropped(_)
                                        | grammers_mtsender::InvocationError::Transport(_)
                                )
                            {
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
        if skip_gids.contains(&gid) {
            continue;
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
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(
                        e,
                        grammers_mtsender::InvocationError::Dropped(_)
                            | grammers_mtsender::InvocationError::Transport(_)
                    )
                {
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
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(
                        e,
                        grammers_mtsender::InvocationError::Dropped(_)
                            | grammers_mtsender::InvocationError::Transport(_)
                    )
                {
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
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(
                        e,
                        grammers_mtsender::InvocationError::Dropped(_)
                            | grammers_mtsender::InvocationError::Transport(_)
                    ) =>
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

            // Build lookup from (is_channel, bare_id) -> Chat to avoid Channel vs Chat bare ID collisions
            let mut input_peers: Vec<tl::enums::InputPeer> = Vec::new();
            let mut titles: Vec<String> = Vec::new();
            let mut chat_map: HashMap<(bool, i64), &tl::enums::Chat> = HashMap::new();
            for c in &chats {
                match c {
                    tl::enums::Chat::Channel(ch) => {
                        chat_map.insert((true, ch.id), c);
                    }
                    tl::enums::Chat::Chat(ch) => {
                        chat_map.insert((false, ch.id), c);
                    }
                    _ => {}
                }
            }

            for p in &peers_to_join {
                match p {
                    tl::enums::Peer::Channel(pc) => {
                        if let Some(tl::enums::Chat::Channel(ch)) =
                            chat_map.get(&(true, pc.channel_id))
                        {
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
                        if let Some(tl::enums::Chat::Chat(ch)) = chat_map.get(&(false, pc.chat_id))
                        {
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
    if id == 0 || id == i64::MIN {
        return None;
    }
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
    #[serde(default)]
    pub is_forum: bool,
    pub note: String,
}

fn chat_meta_from_tl(chat: &tl::enums::Chat) -> (String, String, bool, bool, Option<i32>) {
    match chat {
        tl::enums::Chat::Channel(c) => {
            let is_bc = c.broadcast;
            let et = if is_bc { "频道" } else { "群组" }.to_string();
            (c.title.clone(), et, is_bc, c.forum, c.participants_count)
        }
        tl::enums::Chat::Chat(c) => (
            c.title.clone(),
            "群组".to_string(),
            false,
            false,
            Some(c.participants_count),
        ),
        _ => (String::new(), "未知".to_string(), false, false, None),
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
                is_forum: false,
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
                    is_forum: false,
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
                        is_forum: false,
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
                            is_forum: c.raw.forum,
                            note,
                        }
                    }
                    Ok(Ok(Some(Peer::Group(g)))) => {
                        let (title, et, is_bc, is_forum, cnt) = chat_meta_from_tl(&g.raw);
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
                            is_forum,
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
                        is_forum: false,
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
                        is_forum: false,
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
                            is_forum: false,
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
                        is_forum: false,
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
                        is_forum: false,
                        note: reason,
                    });
                    continue;
                };
                match res {
                    Ok(Ok(tl::enums::ChatInvite::Already(a))) => {
                        let (title, et, is_bc, is_forum, cnt) = chat_meta_from_tl(&a.chat);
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
                            is_forum,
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
                            is_forum: false,
                            note,
                        }
                    }
                    Ok(Ok(tl::enums::ChatInvite::Peek(p))) => {
                        let (title, et, is_bc, is_forum, cnt) = chat_meta_from_tl(&p.chat);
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
                            is_forum,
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
                            is_forum: false,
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
                        is_forum: false,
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
                        is_forum: false,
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
                            is_forum: false,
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
                            is_forum: false,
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
                            is_forum: false,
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
                        is_forum: false,
                        note: "探测超时".into(),
                    },
                }
            }
        };
        out.push(item);
    }
    out
}

/// 从 Telegram `messages.ForumTopics` 原始响应中提取并排序子话题列表（置顶优先，其余按话题 ID 升序，自动跳过已删除占位项）。
pub(crate) fn extract_forum_topics_from_tl(
    resp: tl::enums::messages::ForumTopics,
) -> Vec<crate::models::ForumTopicInfo> {
    let tl::enums::messages::ForumTopics::Topics(ft) = resp;
    let mut out = Vec::new();
    for item in ft.topics {
        if let tl::enums::ForumTopic::Topic(t) = item {
            let title = if t.title.trim().is_empty() {
                if t.id == 1 {
                    "General".to_string()
                } else {
                    format!("话题 #{}", t.id)
                }
            } else {
                t.title.trim().to_string()
            };
            out.push(crate::models::ForumTopicInfo {
                id: t.id,
                title,
                closed: t.closed,
                pinned: t.pinned,
                hidden: t.hidden,
                icon_color: t.icon_color,
                unread_count: t.unread_count,
            });
        }
    }
    out.sort_by(|a, b| b.pinned.cmp(&a.pinned).then_with(|| a.id.cmp(&b.id)));
    out
}

/// 实时拉取指定话题超级群（Forum Supergroup）的子话题列表。
///
/// 返回 `(is_forum, topics)`：若目标群未开启话题功能（`CHANNEL_FORUM_MISSING`），
/// 优雅降级返回 `Ok((false, vec![]))` 而不报错。
pub async fn fetch_forum_topics(
    client: &Client,
    peer: PeerRef,
    query: Option<&str>,
    limit: i32,
    cancel: &CancellationToken,
) -> AppResult<(bool, Vec<crate::models::ForumTopicInfo>)> {
    let req = tl::functions::messages::GetForumTopics {
        peer: peer.into(),
        q: query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(100).collect()),
        offset_date: 0,
        offset_id: 0,
        offset_topic: 0,
        limit: limit.clamp(1, 100),
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(AppError::bad_request("服务正在关闭，已取消读取群子话题"));
        }
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(ft)) => Ok((true, extract_forum_topics_from_tl(ft))),
        Ok(Err(e)) => {
            if let grammers_mtsender::InvocationError::Rpc(ref rpc) = e {
                if matches!(
                    rpc.name.as_str(),
                    "CHANNEL_FORUM_MISSING" | "CHAT_ID_INVALID" | "PEER_ID_INVALID"
                ) {
                    return Ok((false, Vec::new()));
                }
            }
            Err(AppError::bad_request(format!(
                "读取话题列表失败: {}",
                safe_invocation_error(&e)
            )))
        }
        Err(_) => Err(AppError::bad_request("读取群子话题超时（15s），请稍后重试")),
    }
}

/// 生成的 Telegram 群组/频道邀请链接信息（含实际进群人数 `usage`、待审批申请人数 `requested` 与 Stars 包月订阅定价）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExportedGroupInviteInfo {
    pub link: String,
    pub title: String,
    pub expire_date: Option<i32>,
    pub usage_limit: Option<i32>,
    pub usage: i32,
    pub requested: i32,
    pub request_needed: bool,
    pub permanent: bool,
    pub revoked: bool,
    /// Telegram Stars 包月订阅收费金额（频道付费订阅邀请链接，单位：Stars；免费链接为 None）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_stars: Option<i64>,
    /// Telegram Stars 订阅周期（秒，常规包月为 2592000）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_period: Option<i32>,
}

/// 从 MTProto `StarsSubscriptionPricing` 提取 `(subscription_stars, subscription_period)`。
fn extract_invite_subscription_pricing(
    pricing: Option<tl::enums::StarsSubscriptionPricing>,
) -> (Option<i64>, Option<i32>) {
    match pricing {
        Some(tl::enums::StarsSubscriptionPricing::Pricing(p)) if p.amount > 0 => {
            (Some(p.amount), Some(p.period))
        }
        _ => (None, None),
    }
}

/// 为指定群组或频道生成新的 Telegram 私有邀请链接（`messages.exportChatInvite`，要求操作账号具备群主或管理邀请权限，支持频道 Stars 包月订阅收费链接）。
pub async fn export_group_invite_link(
    client: &Client,
    peer: PeerRef,
    title: Option<&str>,
    expire_date: Option<i32>,
    usage_limit: Option<i32>,
    request_needed: bool,
    subscription_pricing: Option<tl::enums::StarsSubscriptionPricing>,
    cancel: &CancellationToken,
) -> AppResult<ExportedGroupInviteInfo> {
    if let Some(lim) = usage_limit {
        if !(1..=99_999).contains(&lim) {
            return Err(AppError::bad_request("邀请链接使用人数上限需在 1–99999 之间"));
        }
    }
    if let Some(exp) = expire_date {
        if exp <= 0 {
            return Err(AppError::bad_request("邀请链接过期时间无效"));
        }
    }
    let clean_title = title
        .map(|s| s.chars().filter(|c| !c.is_control()).collect::<String>())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| crate::telegram::parser::truncate_telegram_text(&s, 32).into_owned());
    let is_paid_sub = subscription_pricing.is_some();
    let req = tl::functions::messages::ExportChatInvite {
        legacy_revoke_permanent: false,
        request_needed: if is_paid_sub { false } else { request_needed },
        peer: peer.into(),
        expire_date,
        usage_limit: if request_needed || is_paid_sub {
            None
        } else {
            usage_limit
        },
        title: clean_title,
        subscription_pricing,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断生成邀请链接")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(tl::enums::ExportedChatInvite::ChatInviteExported(inv))) => {
            let (subscription_stars, subscription_period) =
                extract_invite_subscription_pricing(inv.subscription_pricing);
            Ok(ExportedGroupInviteInfo {
                link: inv.link,
                title: inv.title.unwrap_or_default(),
                expire_date: inv.expire_date,
                usage_limit: inv.usage_limit,
                usage: inv.usage.unwrap_or(0),
                requested: inv.requested.unwrap_or(0),
                request_needed: inv.request_needed,
                permanent: inv.permanent,
                revoked: inv.revoked,
                subscription_stars,
                subscription_period,
            })
        }
        Ok(Ok(tl::enums::ExportedChatInvite::ChatInvitePublicJoinRequests)) => {
            Err(AppError::bad_request("该群组当前仅支持公开入群申请，未返回独立邀请链接"))
        }
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("生成群组邀请链接超时")),
    }
}

/// 从 `channels.createChannel` 返回的 `Updates` 中提取新建的 `Channel` 元数据并组装 `JoinedGroupInfo`。
pub(crate) fn extract_created_channel_from_updates(
    updates: &tl::enums::Updates,
) -> Option<(i64, Option<i64>, crate::models::JoinedGroupInfo)> {
    let chats = match updates {
        tl::enums::Updates::Updates(u) => u.chats.as_slice(),
        tl::enums::Updates::Combined(u) => u.chats.as_slice(),
        _ => return None,
    };
    for chat in chats {
        if let tl::enums::Chat::Channel(ch) = chat {
            let raw_id = ch.id;
            let ah = ch.access_hash;
            let bot_id = (-1_000_000_000_000i64).saturating_sub(raw_id);
            let username = ch.username.clone().unwrap_or_default();
            let link = if username.is_empty() {
                String::new()
            } else {
                format!("https://t.me/{username}")
            };
            let group_type = if ch.broadcast {
                "频道"
            } else {
                "群组（超级群）"
            };
            let info = crate::models::JoinedGroupInfo {
                id: bot_id,
                access_hash: ch.access_hash,
                peer_kind: "channel".into(),
                title: ch.title.clone(),
                username,
                link,
                group_type: group_type.into(),
                participants_count: ch.participants_count.or(Some(1)),
                role: "群主".into(),
                archived: false,
                is_creator: true,
                is_broadcast: ch.broadcast,
                is_forum: ch.forum,
                can_post: true,
            };
            return Some((raw_id, ah, info));
        }
    }
    None
}

/// 原生创建 Telegram 超级群组、话题超级群（Forum）或广播频道，可选同时绑定公开 `@username`。
pub async fn create_telegram_group_or_channel(
    client: &Client,
    kind: &str,
    title: &str,
    about: &str,
    username: Option<&str>,
    cancel: &CancellationToken,
) -> AppResult<(crate::models::JoinedGroupInfo, Option<String>)> {
    let (broadcast, megagroup, forum) = match kind {
        "channel" => (true, false, false),
        "forum" => (false, true, true),
        _ => (false, true, false),
    };
    let req = tl::functions::channels::CreateChannel {
        broadcast,
        megagroup,
        for_import: false,
        forum,
        title: crate::telegram::parser::truncate_telegram_text(title.trim(), 128).into_owned(),
        about: crate::telegram::parser::truncate_telegram_text(about.trim(), 255).into_owned(),
        geo_point: None,
        address: None,
        ttl_period: None,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断创建群组/频道")),
        r = tokio::time::timeout(Duration::from_secs(20), client.invoke(&req)) => r,
    };
    let updates = match res {
        Ok(Ok(u)) => u,
        Ok(Err(e)) => return Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => return Err(AppError::bad_request("创建群组/频道超时")),
    };
    let (raw_id, access_hash, mut info) = extract_created_channel_from_updates(&updates)
        .ok_or_else(|| AppError::bad_request("Telegram 已响应但未返回新建群组/频道元数据，请刷新群组缓存确认"))?;
    let mut username_warning: Option<String> = None;
    if let Some(uname) = username
        .map(|s| s.trim().trim_start_matches('@').trim())
        .filter(|s| !s.is_empty())
    {
        if let Some(ah) = access_hash {
            let ureq = tl::functions::channels::UpdateUsername {
                channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: raw_id,
                    access_hash: ah,
                }),
                username: uname.to_string(),
            };
            let ures = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&ureq)) => Some(r),
            };
            match ures {
                Some(Ok(Ok(true))) => {
                    info.username = uname.to_string();
                    info.link = format!("https://t.me/{uname}");
                }
                Some(Ok(Ok(false))) => {
                    username_warning = Some("群组已创建，但公开用户名未绑定成功".into());
                }
                Some(Ok(Err(e))) => {
                    username_warning = Some(format!(
                        "群组已创建，但绑定 @{uname} 失败：{}",
                        safe_invocation_error(&e)
                    ));
                }
                Some(Err(_)) => {
                    username_warning = Some(format!("群组已创建，但绑定 @{uname} 超时"));
                }
                None => {
                    username_warning = Some("服务正在关闭，未完成公开用户名绑定".into());
                }
            }
        } else {
            username_warning = Some(format!(
                "群组已创建，但服务端未返回访问哈希，未能自动绑定 @{uname}"
            ));
        }
    }
    Ok((info, username_warning))
}

/// 从 `messages.createForumTopic` 返回的 `Updates` 中精确提取新建子话题 ID：
/// 优先按本次请求 `random_id` 匹配 `Update::MessageId`，其次仅匹配 `MessageAction::TopicCreate` 服务消息，
/// 杜绝活跃论坛大群并发推送他人的普通入站消息时误把他人消息 ID 当作新建子话题 ID。
pub(crate) fn extract_created_topic_id_from_updates_with_random_id(
    updates: &tl::enums::Updates,
    expected_random_id: Option<i64>,
) -> Option<i32> {
    let list: &[tl::enums::Update] = match updates {
        tl::enums::Updates::Updates(u) => &u.updates,
        tl::enums::Updates::Combined(u) => &u.updates,
        _ => return None,
    };
    if let Some(rid) = expected_random_id {
        if let Some(id) = list.iter().find_map(|u| match u {
            tl::enums::Update::MessageId(m) if m.random_id == rid => Some(m.id),
            _ => None,
        }) {
            return Some(id);
        }
    } else if let Some(id) = list.iter().find_map(|u| match u {
        tl::enums::Update::MessageId(m) => Some(m.id),
        _ => None,
    }) {
        return Some(id);
    }
    let find_topic_service = |u: &tl::enums::Update| -> Option<i32> {
        let msg = match u {
            tl::enums::Update::NewChannelMessage(m) => &m.message,
            tl::enums::Update::NewMessage(m) => &m.message,
            _ => return None,
        };
        match msg {
            tl::enums::Message::Service(s)
                if matches!(s.action, tl::enums::MessageAction::TopicCreate(_)) =>
            {
                Some(s.id)
            }
            _ => None,
        }
    };
    if let Some(id) = list.iter().find_map(find_topic_service) {
        return Some(id);
    }
    list.iter().find_map(|u| {
        let msg = match u {
            tl::enums::Update::NewChannelMessage(m) => &m.message,
            tl::enums::Update::NewMessage(m) => &m.message,
            _ => return None,
        };
        match msg {
            tl::enums::Message::Service(s) if s.out => Some(s.id),
            tl::enums::Message::Message(m) if m.out => Some(m.id),
            _ => None,
        }
    })
}

/// 从 `messages.createForumTopic` 返回的 `Updates` 中提取新建子话题 ID（兼容未传 `random_id` 的旧调用）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn extract_created_topic_id_from_updates(updates: &tl::enums::Updates) -> Option<i32> {
    extract_created_topic_id_from_updates_with_random_id(updates, None)
}

/// 在话题超级群（Forum Supergroup）中原生新建一个子话题（`messages.createForumTopic`）。
pub async fn create_forum_topic(
    client: &Client,
    peer: PeerRef,
    title: &str,
    icon_color: Option<i32>,
    cancel: &CancellationToken,
) -> AppResult<crate::models::ForumTopicInfo> {
    let title_no_ctrl: String = title.chars().filter(|c| !c.is_control()).collect();
    let clean_title =
        crate::telegram::parser::truncate_telegram_text(title_no_ctrl.trim(), 128).into_owned();
    if clean_title.is_empty() {
        return Err(AppError::bad_request("请填写子话题名称"));
    }
    let random_id = rand::random::<i64>();
    let req = tl::functions::messages::CreateForumTopic {
        title_missing: false,
        peer: peer.into(),
        title: clean_title.clone(),
        icon_color,
        icon_emoji_id: None,
        random_id,
        send_as: None,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断创建子话题")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    let updates = match res {
        Ok(Ok(u)) => u,
        Ok(Err(e)) => return Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => return Err(AppError::bad_request("创建子话题超时")),
    };
    let id = extract_created_topic_id_from_updates_with_random_id(&updates, Some(random_id))
        .unwrap_or(0);
    Ok(crate::models::ForumTopicInfo {
        id,
        title: clean_title,
        closed: false,
        pinned: false,
        hidden: false,
        icon_color: icon_color.unwrap_or(0x6FB9F0),
        unread_count: 0,
    })
}

/// 判断 Telegram RPC 错误是否属于幂等「内容/状态未变更」（如 `CHAT_NOT_MODIFIED` / `CHAT_ABOUT_NOT_MODIFIED` / `USERNAME_NOT_MODIFIED` / `TOPIC_NOT_MODIFIED`）。
pub(crate) fn is_telegram_not_modified_error(err: &grammers_mtsender::InvocationError) -> bool {
    matches!(
        err,
        grammers_mtsender::InvocationError::Rpc(rpc)
            if matches!(
                rpc.name.as_str(),
                "CHAT_NOT_MODIFIED"
                    | "CHAT_ABOUT_NOT_MODIFIED"
                    | "USERNAME_NOT_MODIFIED"
                    | "TOPIC_NOT_MODIFIED"
                    | "MESSAGE_NOT_MODIFIED"
            )
    )
}

/// 修改话题超级群中已有子话题的名称或开关状态（`messages.editForumTopic`）。
pub async fn edit_forum_topic(
    client: &Client,
    peer: PeerRef,
    topic_id: i32,
    title: Option<&str>,
    closed: Option<bool>,
    cancel: &CancellationToken,
) -> AppResult<()> {
    if topic_id <= 0 {
        return Err(AppError::bad_request("无效的子话题 ID"));
    }
    let clean_title = title
        .map(|s| s.chars().filter(|c| !c.is_control()).collect::<String>())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| crate::telegram::parser::truncate_telegram_text(&s, 128).into_owned());
    let req = tl::functions::messages::EditForumTopic {
        peer: peer.into(),
        topic_id,
        title: clean_title,
        icon_emoji_id: None,
        closed,
        hidden: None,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断编辑子话题")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) if is_telegram_not_modified_error(&e) => Ok(()),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("编辑子话题超时")),
    }
}

/// 多步骤修改群组/频道资料的执行结果（支持在后续步骤失败时仍精确上报已落盘到 Telegram 的标题与用户名变更）。
pub struct EditGroupInfoOutcome {
    pub updated_parts: Vec<&'static str>,
    pub title_applied: bool,
    pub username_applied: bool,
    pub error: Option<AppError>,
}

/// 原生修改 Telegram 群组/超级群/频道的名称、简介（`about`）、公开 `@username`（空串转为私有）及超级群慢速模式间隔秒数；
/// 幂等吞并 Telegram `*_NOT_MODIFIED`，并在中途步骤失败时返回已生效字段以便调用方同步本地缓存。
pub async fn edit_telegram_group_info_detailed(
    client: &Client,
    peer: PeerRef,
    title: Option<&str>,
    about: Option<&str>,
    slowmode_seconds: Option<i32>,
    username: Option<&str>,
    cancel: &CancellationToken,
) -> EditGroupInfoOutcome {
    let input_peer: tl::enums::InputPeer = peer.into();
    let mut out = EditGroupInfoOutcome {
        updated_parts: Vec::new(),
        title_applied: false,
        username_applied: false,
        error: None,
    };

    if let Some(new_title) = title.map(str::trim).filter(|s| !s.is_empty()) {
        let title_str = crate::telegram::parser::truncate_telegram_text(new_title, 128).into_owned();
        match &input_peer {
            tl::enums::InputPeer::Channel(ch) => {
                let req = tl::functions::channels::EditTitle {
                    channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
                        channel_id: ch.channel_id,
                        access_hash: ch.access_hash,
                    }),
                    title: title_str,
                };
                let res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        out.error = Some(AppError::bad_request("服务正在关闭，已中断修改群名称"));
                        return out;
                    }
                    r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
                };
                match res {
                    Ok(Ok(_)) => {
                        out.updated_parts.push("名称");
                        out.title_applied = true;
                    }
                    Ok(Err(e)) if is_telegram_not_modified_error(&e) => {
                        out.updated_parts.push("名称");
                        out.title_applied = true;
                    }
                    Ok(Err(e)) => {
                        out.error = Some(AppError::bad_request(safe_invocation_error(&e)));
                        return out;
                    }
                    Err(_) => {
                        out.error = Some(AppError::bad_request("修改群名称超时"));
                        return out;
                    }
                }
            }
            tl::enums::InputPeer::Chat(chat) => {
                let req = tl::functions::messages::EditChatTitle {
                    chat_id: chat.chat_id,
                    title: title_str,
                };
                let res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        out.error = Some(AppError::bad_request("服务正在关闭，已中断修改群名称"));
                        return out;
                    }
                    r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
                };
                match res {
                    Ok(Ok(_)) => {
                        out.updated_parts.push("名称");
                        out.title_applied = true;
                    }
                    Ok(Err(e)) if is_telegram_not_modified_error(&e) => {
                        out.updated_parts.push("名称");
                        out.title_applied = true;
                    }
                    Ok(Err(e)) => {
                        out.error = Some(AppError::bad_request(safe_invocation_error(&e)));
                        return out;
                    }
                    Err(_) => {
                        out.error = Some(AppError::bad_request("修改群名称超时"));
                        return out;
                    }
                }
            }
            _ => {
                out.error = Some(AppError::bad_request("目标不是有效的群组或频道"));
                return out;
            }
        }
    }

    if let Some(new_about) = about {
        let about_str = crate::telegram::parser::truncate_telegram_text(new_about.trim(), 255).into_owned();
        let req = tl::functions::messages::EditChatAbout {
            peer: input_peer.clone(),
            about: about_str,
        };
        let res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                out.error = Some(AppError::bad_request("服务正在关闭，已中断修改群简介"));
                return out;
            }
            r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
        };
        match res {
            Ok(Ok(_)) => out.updated_parts.push("简介"),
            Ok(Err(e)) if is_telegram_not_modified_error(&e) => out.updated_parts.push("简介"),
            Ok(Err(e)) => {
                out.error = Some(AppError::bad_request(safe_invocation_error(&e)));
                return out;
            }
            Err(_) => {
                out.error = Some(AppError::bad_request("修改群简介超时"));
                return out;
            }
        }
    }

    if let Some(secs) = slowmode_seconds {
        match &input_peer {
            tl::enums::InputPeer::Channel(ch) => {
                let req = tl::functions::channels::ToggleSlowMode {
                    channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
                        channel_id: ch.channel_id,
                        access_hash: ch.access_hash,
                    }),
                    seconds: secs,
                };
                let res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        out.error = Some(AppError::bad_request("服务正在关闭，已中断设置慢速模式"));
                        return out;
                    }
                    r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
                };
                match res {
                    Ok(Ok(_)) => out.updated_parts.push("慢速模式"),
                    Ok(Err(e)) if is_telegram_not_modified_error(&e) => {
                        out.updated_parts.push("慢速模式");
                    }
                    Ok(Err(e)) => {
                        out.error = Some(AppError::bad_request(safe_invocation_error(&e)));
                        return out;
                    }
                    Err(_) => {
                        out.error = Some(AppError::bad_request("设置慢速模式超时"));
                        return out;
                    }
                }
            }
            _ => {
                out.error = Some(AppError::bad_request("仅超级群组支持设置慢速模式（SlowMode）"));
                return out;
            }
        }
    }

    if let Some(raw_uname) = username {
        let clean_u = raw_uname.trim().trim_start_matches('@').to_string();
        match &input_peer {
            tl::enums::InputPeer::Channel(ch) => {
                let req = tl::functions::channels::UpdateUsername {
                    channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
                        channel_id: ch.channel_id,
                        access_hash: ch.access_hash,
                    }),
                    username: clean_u.clone(),
                };
                let res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        out.error = Some(AppError::bad_request("服务正在关闭，已中断修改公开用户名"));
                        return out;
                    }
                    r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
                };
                match res {
                    Ok(Ok(_)) => {
                        out.updated_parts.push(if clean_u.is_empty() {
                            "已转为私有群/频道"
                        } else {
                            "公开用户名"
                        });
                        out.username_applied = true;
                    }
                    Ok(Err(e)) if is_telegram_not_modified_error(&e) => {
                        out.updated_parts.push(if clean_u.is_empty() {
                            "已转为私有群/频道"
                        } else {
                            "公开用户名"
                        });
                        out.username_applied = true;
                    }
                    Ok(Err(e)) => {
                        out.error = Some(AppError::bad_request(safe_invocation_error(&e)));
                        return out;
                    }
                    Err(_) => {
                        out.error = Some(AppError::bad_request("修改公开用户名超时"));
                        return out;
                    }
                }
            }
            _ => {
                out.error = Some(AppError::bad_request("仅超级群组或频道支持设置公开 @username"));
                return out;
            }
        }
    }

    out
}

/// 原生修改 Telegram 群组/超级群/频道的名称、简介（`about`）、公开 `@username`（空串转为私有）及超级群慢速模式间隔秒数。
pub async fn edit_telegram_group_info(
    client: &Client,
    peer: PeerRef,
    title: Option<&str>,
    about: Option<&str>,
    slowmode_seconds: Option<i32>,
    username: Option<&str>,
    cancel: &CancellationToken,
) -> AppResult<Vec<&'static str>> {
    let outcome = edit_telegram_group_info_detailed(
        client,
        peer,
        title,
        about,
        slowmode_seconds,
        username,
        cancel,
    )
    .await;
    if let Some(err) = outcome.error {
        return Err(err);
    }
    Ok(outcome.updated_parts)
}

/// 解析 `messages.getExportedChatInvites` 返回的邀请链接列表（含进群人数与待审批数归因）。
pub(crate) fn extract_exported_invites_from_tl(
    resp: tl::enums::messages::ExportedChatInvites,
) -> Vec<ExportedGroupInviteInfo> {
    let tl::enums::messages::ExportedChatInvites::Invites(list) = resp;
    list.invites
        .into_iter()
        .filter_map(|item| match item {
            tl::enums::ExportedChatInvite::ChatInviteExported(inv) => {
                let (subscription_stars, subscription_period) =
                    extract_invite_subscription_pricing(inv.subscription_pricing);
                Some(ExportedGroupInviteInfo {
                    link: inv.link,
                    title: inv.title.unwrap_or_default(),
                    expire_date: inv.expire_date,
                    usage_limit: inv.usage_limit,
                    usage: inv.usage.unwrap_or(0),
                    requested: inv.requested.unwrap_or(0),
                    request_needed: inv.request_needed,
                    permanent: inv.permanent,
                    revoked: inv.revoked,
                    subscription_stars,
                    subscription_period,
                })
            }
            _ => None,
        })
        .collect()
}

/// 读取当前管理员在指定群组/频道下创建的私有邀请链接及其进群/待审统计（`messages.getExportedChatInvites`）。
pub async fn list_exported_group_invites(
    client: &Client,
    peer: PeerRef,
    revoked: bool,
    limit: i32,
    cancel: &CancellationToken,
) -> AppResult<Vec<ExportedGroupInviteInfo>> {
    let req = tl::functions::messages::GetExportedChatInvites {
        revoked,
        peer: peer.into(),
        admin_id: tl::enums::InputUser::UserSelf,
        offset_date: None,
        offset_link: None,
        limit: limit.clamp(1, 50),
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取邀请链接列表")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(resp)) => Ok(extract_exported_invites_from_tl(resp)),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("读取群组邀请链接列表超时")),
    }
}

/// 立即撤销作废指定群组/频道的某条私有邀请链接（`messages.editExportedChatInvite(revoked=true)`）。
pub async fn revoke_exported_group_invite(
    client: &Client,
    peer: PeerRef,
    link: &str,
    cancel: &CancellationToken,
) -> AppResult<()> {
    let req = tl::functions::messages::EditExportedChatInvite {
        revoked: true,
        peer: peer.into(),
        link: link.trim().to_string(),
        expire_date: None,
        usage_limit: None,
        request_needed: None,
        title: None,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断撤销邀请链接")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("撤销群组邀请链接超时")),
    }
}

/// 批量通过或拒绝指定群组/频道的全部待审入群申请（`messages.hideAllChatJoinRequests`，可按单条邀请链接筛选）。
pub async fn resolve_all_group_join_requests(
    client: &Client,
    peer: PeerRef,
    approved: bool,
    link: Option<&str>,
    cancel: &CancellationToken,
) -> AppResult<()> {
    let clean_link = link
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let req = tl::functions::messages::HideAllChatJoinRequests {
        approved,
        peer: peer.into(),
        link: clean_link,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断入群审批")),
        r = tokio::time::timeout(Duration::from_secs(20), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("批量处理入群申请超时")),
    }
}

/// Telegram 全网关键词搜索发现的公开群组/频道条目。
#[derive(Debug, Clone, serde::Serialize)]
pub struct PublicGroupSearchItem {
    pub id: i64,
    pub title: String,
    pub username: String,
    pub link: String,
    /// `"群组"` | `"频道"`
    pub entity_type: String,
    pub participants_count: Option<i32>,
    pub is_broadcast: bool,
    pub is_forum: bool,
    pub already_joined: bool,
    pub verified: bool,
}

/// 从任意 `Vec<tl::enums::Chat>` 提取带公开 `@username` 的群组/频道列表并按成员数倒序排列（供全网搜索与相似频道推荐复用）。
pub(crate) fn extract_public_groups_from_chats(
    chats: Vec<tl::enums::Chat>,
) -> Vec<PublicGroupSearchItem> {
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for chat in chats {
        if let tl::enums::Chat::Channel(c) = chat {
            let uname = c.username.unwrap_or_default().trim().to_string();
            if uname.is_empty() || !seen.insert(c.id) {
                continue;
            }
            let bot_id = (-1_000_000_000_000i64).saturating_sub(c.id);
            let is_bc = c.broadcast;
            items.push(PublicGroupSearchItem {
                id: bot_id,
                title: c.title,
                link: format!("https://t.me/{uname}"),
                username: uname,
                entity_type: if is_bc { "频道" } else { "群组" }.into(),
                participants_count: c.participants_count,
                is_broadcast: is_bc,
                is_forum: c.forum,
                already_joined: !c.left,
                verified: c.verified,
            });
        }
    }
    items.sort_by(|a, b| {
        b.participants_count
            .unwrap_or(0)
            .cmp(&a.participants_count.unwrap_or(0))
            .then_with(|| a.title.cmp(&b.title))
    });
    items
}

/// 从 `contacts.search` 响应中提取所有带公开 `@username` 的群组/频道并按人数倒序排列。
pub(crate) fn extract_public_groups_from_contacts_found(
    resp: tl::enums::contacts::Found,
) -> Vec<PublicGroupSearchItem> {
    let tl::enums::contacts::Found::Found(found) = resp;
    extract_public_groups_from_chats(found.chats)
}

/// 标准化相似频道推荐种子输入（支持 `@username`、`username`、`t.me/s/username`、`telegram.me`、`telegram.dog`、`tg://resolve?domain=` 等全形态，同时拦截私有邀请链接与官方保留路径）。
pub(crate) fn normalize_seed_channel_username(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("/+")
        || lower.contains("joinchat/")
        || lower.contains("addlist/")
        || lower.contains("/share/")
        || lower.contains("/proxy?")
        || lower.contains("/socks?")
    {
        return None;
    }
    let clean = crate::telegram::history_ops::normalize_telegram_username_input(trimmed);
    if clean.len() >= 3
        && clean.len() <= 64
        && !clean.starts_with('+')
        && !crate::tasks::workers::is_telegram_reserved_path_segment(&clean)
        && clean.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        Some(clean)
    } else {
        None
    }
}

/// 调用 Telegram 官方 `channels.getChannelRecommendations` 发现相似频道（传入种子频道则按该频道裂变相似频道，留空则返回账号个性化推荐频道）。
pub async fn fetch_channel_recommendations(
    client: &Client,
    seed_peer: Option<PeerRef>,
    seed_username: Option<&str>,
    cancel: &CancellationToken,
) -> AppResult<Vec<PublicGroupSearchItem>> {
    let input_channel = if let Some(peer) = seed_peer {
        match tl::enums::InputPeer::from(peer) {
            tl::enums::InputPeer::Channel(ch) => {
                Some(tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: ch.channel_id,
                    access_hash: ch.access_hash,
                }))
            }
            _ => {
                return Err(AppError::bad_request(
                    "相似频道推荐仅支持广播频道或超级群作为种子",
                ));
            }
        }
    } else if let Some(raw_uname) = seed_username.map(str::trim).filter(|s| !s.is_empty()) {
        let uname = normalize_seed_channel_username(raw_uname).ok_or_else(|| {
            AppError::bad_request("种子频道用户名无效，请输入如 @telegram 或 https://t.me/telegram")
        })?;
        let resolve_req = tl::functions::contacts::ResolveUsername {
            username: uname,
            referer: None,
        };
        let resolved = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断解析种子频道")),
            r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&resolve_req)) => r,
        };
        let tl::enums::contacts::ResolvedPeer::Peer(rp) = match resolved {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(AppError::bad_request(safe_invocation_error(&e))),
            Err(_) => return Err(AppError::bad_request("解析种子频道超时")),
        };
        let found_ch = rp.chats.into_iter().find_map(|c| match c {
            tl::enums::Chat::Channel(ch) => ch.access_hash.map(|ah| {
                tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: ch.id,
                    access_hash: ah,
                })
            }),
            _ => None,
        });
        Some(found_ch.ok_or_else(|| AppError::bad_request("目标用户名不是公开频道，无法查找相似频道"))?)
    } else {
        None
    };

    let req = tl::functions::channels::GetChannelRecommendations {
        channel: input_channel,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断获取相似频道")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(chats_resp)) => Ok(extract_public_groups_from_chats(chats_resp.chats())),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("获取 Telegram 相似频道推荐超时")),
    }
}

/// 调用 Telegram 原生全局检索（`contacts.search`）按关键词发现公开群组与广播频道。
pub async fn search_public_groups(
    client: &Client,
    query: &str,
    limit: i32,
    cancel: &CancellationToken,
) -> AppResult<Vec<PublicGroupSearchItem>> {
    let clean_q: String = query.trim().chars().take(64).collect();
    if clean_q.chars().count() < 2 {
        return Err(AppError::bad_request("搜索关键词至少需要 2 个字符"));
    }
    let req = tl::functions::contacts::Search {
        broadcasts: false,
        bots: false,
        q: clean_q,
        limit: limit.clamp(1, 50),
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断公开群检索")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(found)) => Ok(extract_public_groups_from_contacts_found(found)),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("检索公开群组/频道超时")),
    }
}

/// 构造超级群成员处罚权限结构体（支持 `ban` 永久封禁踢出、`mute_24h` 禁言 24 小时、`mute_forever` 永久禁言、`unban` 解除限制）。
pub(crate) fn build_moderation_banned_rights(
    action: &str,
    now_ts: i64,
) -> AppResult<tl::enums::ChatBannedRights> {
    let base = |until_date: i32, view_messages: bool, mute_all: bool| {
        tl::enums::ChatBannedRights::Rights(tl::types::ChatBannedRights {
            view_messages,
            send_messages: mute_all,
            send_media: mute_all,
            send_stickers: mute_all,
            send_gifs: mute_all,
            send_games: mute_all,
            send_inline: mute_all,
            embed_links: mute_all,
            send_polls: mute_all,
            change_info: mute_all,
            invite_users: mute_all,
            pin_messages: mute_all,
            manage_topics: mute_all,
            send_photos: mute_all,
            send_videos: mute_all,
            send_roundvideos: mute_all,
            send_audios: mute_all,
            send_voices: mute_all,
            send_docs: mute_all,
            send_plain: mute_all,
            edit_rank: mute_all,
            send_reactions: mute_all,
            manage_linked_peers: mute_all,
            until_date,
        })
    };
    match action {
        "ban" => Ok(base(0, true, true)),
        "mute_24h" => {
            let until = i32::try_from(now_ts.saturating_add(86_400)).unwrap_or(i32::MAX);
            Ok(base(until, false, true))
        }
        "mute_forever" => Ok(base(0, false, true)),
        "unban" => Ok(base(0, false, false)),
        _ => Err(AppError::bad_request(
            "不支持的群管处罚动作，仅支持 ban / mute_24h / mute_forever / unban",
        )),
    }
}

/// 在超级群/频道内对目标用户执行原生禁言、封禁踢出或解封（`channels.editBanned`）；
/// 优先使用直接传入的 `user_access_hash`，其次通过源消息 `msg_id` 或 `@username` 解析对方 `InputPeer::User` 访问哈希。
#[allow(clippy::too_many_arguments)]
pub async fn moderate_supergroup_member(
    client: &Client,
    group_peer: PeerRef,
    user_id: i64,
    user_access_hash: Option<i64>,
    username: Option<&str>,
    msg_id: Option<i32>,
    action: &str,
    cancel: &CancellationToken,
) -> AppResult<&'static str> {
    if user_id <= 0 {
        return Err(AppError::bad_request("无效的成员用户 ID"));
    }
    let tl::enums::InputPeer::Channel(ch) = tl::enums::InputPeer::from(group_peer) else {
        return Err(AppError::bad_request("仅超级群组或频道支持成员封禁/禁言管理"));
    };
    let input_channel = tl::enums::InputChannel::Channel(tl::types::InputChannel {
        channel_id: ch.channel_id,
        access_hash: ch.access_hash,
    });

    // 解析目标成员 InputPeer（优先使用显式 access_hash，其次从所在群消息的 users 表或 @username 解析；
    // 若消息返回的是 min 构造体则优先尝试 resolve_username 补全非 min 凭据，避免 USER_ID_INVALID）
    let mut participant_peer: Option<tl::enums::InputPeer> = user_access_hash.map(|ah| {
        tl::enums::InputPeer::User(tl::types::InputPeerUser {
            user_id,
            access_hash: ah,
        })
    });
    let mut min_fallback_peer: Option<tl::enums::InputPeer> = None;
    if participant_peer.is_none() {
        if let Some(mid) = msg_id.filter(|&id| id > 0) {
            let gm_req = tl::functions::channels::GetMessages {
                channel: input_channel.clone(),
                id: vec![tl::enums::InputMessage::Id(tl::types::InputMessageId {
                    id: mid,
                })],
            };
            let gm_outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断群管操作")),
                r = tokio::time::timeout(Duration::from_secs(12), client.invoke(&gm_req)) => r,
            };
            if let Ok(Ok(msgs_resp)) = gm_outcome {
                let users = match msgs_resp {
                    tl::enums::messages::Messages::ChannelMessages(cm) => cm.users,
                    tl::enums::messages::Messages::Messages(m) => m.users,
                    tl::enums::messages::Messages::Slice(s) => s.users,
                    tl::enums::messages::Messages::NotModified(_) => Vec::new(),
                };
                for u in users {
                    if let tl::enums::User::User(usr) = u {
                        if usr.id == user_id {
                            if let Some(ah) = usr.access_hash {
                                let p = tl::enums::InputPeer::User(tl::types::InputPeerUser {
                                    user_id: usr.id,
                                    access_hash: ah,
                                });
                                if usr.min {
                                    min_fallback_peer = Some(p);
                                } else {
                                    participant_peer = Some(p);
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    if participant_peer.is_none() {
        if let Some(uname) = username
            .map(|s| s.trim().trim_start_matches('@'))
            .filter(|s| !s.is_empty())
        {
            let resolve_outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断群管操作")),
                r = tokio::time::timeout(Duration::from_secs(12), client.resolve_username(uname)) => r,
            };
            if let Ok(Ok(Some(Peer::User(u)))) = resolve_outcome {
                if let tl::enums::User::User(raw_u) = u.raw {
                    if raw_u.id == user_id {
                        if let Some(ah) = raw_u.access_hash {
                            participant_peer =
                                Some(tl::enums::InputPeer::User(tl::types::InputPeerUser {
                                    user_id: raw_u.id,
                                    access_hash: ah,
                                }));
                        }
                    }
                }
            }
        }
    }
    let participant = participant_peer.or(min_fallback_peer).ok_or_else(|| {
        AppError::bad_request("未能解析该成员的 Telegram 访问哈希（请确认源消息未被删除或该成员存在公开用户名）")
    })?;

    let banned_rights = build_moderation_banned_rights(action, chrono::Utc::now().timestamp())?;
    let req = tl::functions::channels::EditBanned {
        channel: input_channel,
        participant,
        banned_rights,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断群管操作")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(match action {
            "ban" => "超级群永久封禁踢出",
            "mute_24h" => "超级群禁言 24 小时",
            "mute_forever" => "超级群永久禁言",
            _ => "超级群解除成员限制",
        }),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("超级群成员管理操作超时")),
    }
}

/// Telegram 群组/频道实时深度遥测信息（由 `channels.getFullChannel` / `messages.getFullChat` 拉取）。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct GroupFullTelemetry {
    pub about: String,
    pub participants_count: Option<i32>,
    pub online_count: Option<i32>,
    pub admins_count: Option<i32>,
    pub banned_count: Option<i32>,
    pub kicked_count: Option<i32>,
    pub slowmode_seconds: Option<i32>,
    pub requests_pending: Option<i32>,
    pub linked_chat_id: Option<i64>,
    pub antispam: bool,
    pub participants_hidden: bool,
    pub noforwards: bool,
    pub hidden_prehistory: bool,
    pub forum: bool,
    pub signatures: bool,
    pub join_to_send: bool,
    pub join_request: bool,
    pub boosts_applied: Option<i32>,
    pub send_paid_messages_stars: Option<i64>,
    pub exported_invite_link: Option<String>,
    /// 频道/超级群当前 Boost 助力等级（`premium.getBoostsStatus.level`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_level: Option<i32>,
    /// 当前累计助力总数（`premium.getBoostsStatus.boosts`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boosts_total: Option<i32>,
    /// 升至下一等级所需的总助力数（`premium.getBoostsStatus.next_level_boosts`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_level_boosts: Option<i32>,
    /// 频道/群内 Premium 会员精准占比百分比（0.0–100.0，保留 1 位小数）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub premium_audience_pct: Option<f64>,
    /// 官方助力推广直链（`https://t.me/boost/...`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_url: Option<String>,
}

/// 将 `premium.getBoostsStatus` 响应中的助力等级、进度、Premium 观众占比与官方助力直链合并进 `GroupFullTelemetry`。
pub fn apply_boosts_status_to_telemetry(
    t: &mut GroupFullTelemetry,
    status: &tl::enums::premium::BoostsStatus,
) {
    let tl::enums::premium::BoostsStatus::Status(bs) = status;
    t.boost_level = Some(bs.level.max(0));
    t.boosts_total = Some(bs.boosts.max(0));
    t.next_level_boosts = bs.next_level_boosts.filter(|&n| n > 0);
    if let Some(tl::enums::StatsPercentValue::Value(pv)) = &bs.premium_audience {
        if pv.total > 0.0 && pv.part.is_finite() && pv.total.is_finite() {
            let pct = ((pv.part / pv.total) * 1000.0).round() / 10.0;
            t.premium_audience_pct = Some(pct.clamp(0.0, 100.0));
        }
    }
    let clean_url = bs.boost_url.trim();
    if !clean_url.is_empty() {
        t.boost_url = Some(clean_url.to_string());
    }
}

/// 从 `messages::ChatFull` 响应提取群组/频道完整遥测信息（同时兼容超级群/频道与传统普通群）。
pub(crate) fn extract_group_full_telemetry(resp: tl::enums::messages::ChatFull) -> GroupFullTelemetry {
    let tl::enums::messages::ChatFull::Full(wrapper) = resp;
    let extract_link = |inv: Option<tl::enums::ExportedChatInvite>| -> Option<String> {
        match inv {
            Some(tl::enums::ExportedChatInvite::ChatInviteExported(e)) if !e.revoked => {
                Some(e.link)
            }
            _ => None,
        }
    };
    let find_channel_flags = |want_channel: bool, target_id: i64| -> (bool, bool, bool, bool, bool) {
        for c in &wrapper.chats {
            match c {
                tl::enums::Chat::Channel(ch) if want_channel && ch.id == target_id => {
                    return (
                        ch.noforwards,
                        ch.forum,
                        ch.signatures,
                        ch.join_to_send,
                        ch.join_request,
                    );
                }
                tl::enums::Chat::Chat(ch) if !want_channel && ch.id == target_id => {
                    return (ch.noforwards, false, false, false, false);
                }
                _ => {}
            }
        }
        (false, false, false, false, false)
    };
    match wrapper.full_chat {
        tl::enums::ChatFull::ChannelFull(cf) => {
            let (nf, forum, signatures, join_to_send, join_request) =
                find_channel_flags(true, cf.id);
            GroupFullTelemetry {
                about: cf.about,
                participants_count: cf.participants_count,
                online_count: cf.online_count,
                admins_count: cf.admins_count,
                banned_count: cf.banned_count,
                kicked_count: cf.kicked_count,
                slowmode_seconds: cf.slowmode_seconds,
                requests_pending: cf.requests_pending,
                linked_chat_id: cf
                    .linked_chat_id
                    .map(|id| (-1_000_000_000_000i64).saturating_sub(id)),
                antispam: cf.antispam,
                participants_hidden: cf.participants_hidden,
                noforwards: nf,
                hidden_prehistory: cf.hidden_prehistory,
                forum,
                signatures,
                join_to_send,
                join_request,
                boosts_applied: cf.boosts_applied,
                send_paid_messages_stars: cf.send_paid_messages_stars,
                exported_invite_link: extract_link(cf.exported_invite),
                ..Default::default()
            }
        }
        tl::enums::ChatFull::Full(chat) => {
            let (nf, _, _, _, _) = find_channel_flags(false, chat.id);
            let p_count = match chat.participants {
                tl::enums::ChatParticipants::Participants(p) => {
                    Some(i32::try_from(p.participants.len()).unwrap_or(i32::MAX))
                }
                tl::enums::ChatParticipants::Forbidden(_) => None,
            };
            GroupFullTelemetry {
                about: chat.about,
                participants_count: p_count,
                online_count: None,
                admins_count: None,
                banned_count: None,
                kicked_count: None,
                slowmode_seconds: None,
                requests_pending: chat.requests_pending,
                linked_chat_id: None,
                antispam: false,
                participants_hidden: false,
                noforwards: nf,
                hidden_prehistory: false,
                forum: false,
                signatures: false,
                join_to_send: false,
                join_request: false,
                boosts_applied: None,
                send_paid_messages_stars: None,
                exported_invite_link: extract_link(chat.exported_invite),
                ..Default::default()
            }
        }
        tl::enums::ChatFull::CommunityFull(_) => GroupFullTelemetry::default(),
    }
}

/// 读取群组/频道的 Telegram 服务端实时完整详情（实时在线人数、简介、慢速模式、待审入群数、是否隐藏成员列表、是否开启付费发言等）。
pub async fn fetch_group_full_info(
    client: &Client,
    peer: PeerRef,
    cancel: &CancellationToken,
) -> AppResult<GroupFullTelemetry> {
    let input_peer = tl::enums::InputPeer::from(peer);
    let is_channel = matches!(input_peer, tl::enums::InputPeer::Channel(_));
    let res = match &input_peer {
        tl::enums::InputPeer::Channel(ch) => {
            let req = tl::functions::channels::GetFullChannel {
                channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: ch.channel_id,
                    access_hash: ch.access_hash,
                }),
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取群组详情")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        tl::enums::InputPeer::Chat(ch) => {
            let req = tl::functions::messages::GetFullChat {
                chat_id: ch.chat_id,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取群组详情")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        _ => return Err(AppError::bad_request("仅群组或频道支持读取完整遥测详情")),
    };
    let mut telemetry = match res {
        Ok(Ok(full)) => extract_group_full_telemetry(full),
        Ok(Err(e)) => return Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => return Err(AppError::bad_request("读取群组完整详情超时")),
    };
    if is_channel {
        let boost_req = tl::functions::premium::GetBoostsStatus { peer: input_peer };
        let boost_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = tokio::time::timeout(Duration::from_secs(6), client.invoke(&boost_req)) => Some(r),
        };
        if let Some(Ok(Ok(bs))) = boost_res {
            apply_boosts_status_to_telemetry(&mut telemetry, &bs);
        }
    }
    Ok(telemetry)
}

/// 超级群治理名单行（管理员 / 永久封禁 / 禁言受限成员）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SupergroupMemberRow {
    pub user_id: i64,
    pub access_hash: Option<String>,
    pub name: String,
    pub username: String,
    pub phone: String,
    /// `"creator"` | `"admin"` | `"kicked"` | `"banned"`
    pub role: String,
    pub rank: String,
    pub until_date: Option<i32>,
    pub until_label: String,
    pub is_bot: bool,
}

/// 解析 `channels.getParticipants` 响应中的管理员、永久封禁或禁言受限成员列表。
pub(crate) fn extract_supergroup_members_from_tl(
    resp: tl::enums::channels::ChannelParticipants,
) -> (i32, Vec<SupergroupMemberRow>) {
    let tl::enums::channels::ChannelParticipants::Participants(data) = resp else {
        return (0, Vec::new());
    };
    let mut user_map: HashMap<i64, &tl::types::User> = HashMap::new();
    for u in &data.users {
        if let tl::enums::User::User(raw) = u {
            user_map.insert(raw.id, raw);
        }
    }
    let resolve_user = |uid: i64| -> (Option<String>, String, String, String, bool) {
        if let Some(u) = user_map.get(&uid) {
            let full = [
                u.first_name.as_deref().unwrap_or(""),
                u.last_name.as_deref().unwrap_or(""),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            (
                u.access_hash.map(|h| h.to_string()),
                if full.is_empty() {
                    format!("用户 {uid}")
                } else {
                    full
                },
                u.username.clone().unwrap_or_default(),
                u.phone.clone().unwrap_or_default(),
                u.bot,
            )
        } else {
            (None, format!("用户 {uid}"), String::new(), String::new(), false)
        }
    };

    let mut out = Vec::with_capacity(data.participants.len());
    for p in data.participants {
        match p {
            tl::enums::ChannelParticipant::Creator(c) => {
                let (ah, name, username, phone, is_bot) = resolve_user(c.user_id);
                out.push(SupergroupMemberRow {
                    user_id: c.user_id,
                    access_hash: ah,
                    name,
                    username,
                    phone,
                    role: "creator".into(),
                    rank: c.rank.unwrap_or_default(),
                    until_date: None,
                    until_label: String::new(),
                    is_bot,
                });
            }
            tl::enums::ChannelParticipant::Admin(a) => {
                let (ah, name, username, phone, is_bot) = resolve_user(a.user_id);
                out.push(SupergroupMemberRow {
                    user_id: a.user_id,
                    access_hash: ah,
                    name,
                    username,
                    phone,
                    role: "admin".into(),
                    rank: a.rank.unwrap_or_default(),
                    until_date: None,
                    until_label: String::new(),
                    is_bot,
                });
            }
            tl::enums::ChannelParticipant::Banned(b) => {
                let uid = match b.peer {
                    tl::enums::Peer::User(pu) => pu.user_id,
                    _ => continue,
                };
                let (ah, name, username, phone, is_bot) = resolve_user(uid);
                let tl::enums::ChatBannedRights::Rights(r) = b.banned_rights;
                let role = if r.view_messages || b.left {
                    "kicked"
                } else {
                    "banned"
                };
                let (until_date, until_label) = if r.until_date > 0 && r.until_date < 2_147_483_000 {
                    let lbl = chrono::DateTime::from_timestamp(r.until_date as i64, 0)
                        .map(|dt| {
                            dt.with_timezone(&chrono::Local)
                                .format("%Y-%m-%d %H:%M")
                                .to_string()
                        })
                        .unwrap_or_else(|| "定时解除".into());
                    (Some(r.until_date), format!("至 {lbl}"))
                } else {
                    (None, "永久".into())
                };
                out.push(SupergroupMemberRow {
                    user_id: uid,
                    access_hash: ah,
                    name,
                    username,
                    phone,
                    role: role.into(),
                    rank: b.rank.unwrap_or_default(),
                    until_date,
                    until_label,
                    is_bot,
                });
            }
            _ => {}
        }
    }
    (data.count, out)
}

/// 读取超级群/频道的管理员、永久封禁（`kicked`）或禁言受限（`banned`）成员名单（`channels.getParticipants`）。
pub async fn list_supergroup_members(
    client: &Client,
    peer: PeerRef,
    kind: &str,
    limit: i32,
    cancel: &CancellationToken,
) -> AppResult<(i32, Vec<SupergroupMemberRow>)> {
    let tl::enums::InputPeer::Channel(ch) = tl::enums::InputPeer::from(peer) else {
        return Err(AppError::bad_request("仅超级群组或频道支持查看管理/封禁/禁言成员名单"));
    };
    let filter = match kind {
        "admins" => tl::enums::ChannelParticipantsFilter::ChannelParticipantsAdmins,
        "kicked" => tl::enums::ChannelParticipantsFilter::ChannelParticipantsKicked(
            tl::types::ChannelParticipantsKicked { q: String::new() },
        ),
        "banned" => tl::enums::ChannelParticipantsFilter::ChannelParticipantsBanned(
            tl::types::ChannelParticipantsBanned { q: String::new() },
        ),
        _ => {
            return Err(AppError::bad_request(
                "不支持的成员名单类型，仅支持 admins / kicked / banned",
            ));
        }
    };
    let req = tl::functions::channels::GetParticipants {
        channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
            channel_id: ch.channel_id,
            access_hash: ch.access_hash,
        }),
        filter,
        offset: 0,
        limit: limit.clamp(1, 100),
        hash: 0,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取成员名单")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(resp)) => Ok(extract_supergroup_members_from_tl(resp)),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("读取群组成员名单超时")),
    }
}

/// 构造群组全员默认发言权限（`lockdown` 全群禁言 / `text_only` 仅限纯文字禁媒体与外链 / `open` 恢复全群自由发言）。
pub(crate) fn build_group_default_permissions(
    preset: &str,
) -> AppResult<(tl::enums::ChatBannedRights, &'static str)> {
    let make = |block_plain: bool, block_media: bool, block_invite: bool| {
        tl::enums::ChatBannedRights::Rights(tl::types::ChatBannedRights {
            view_messages: false,
            send_messages: block_plain,
            send_media: block_media,
            send_stickers: block_media,
            send_gifs: block_media,
            send_games: block_media,
            send_inline: block_media,
            embed_links: block_media,
            send_polls: block_media,
            change_info: true,
            invite_users: block_invite,
            pin_messages: true,
            manage_topics: true,
            send_photos: block_media,
            send_videos: block_media,
            send_roundvideos: block_media,
            send_audios: block_media,
            send_voices: block_media,
            send_docs: block_media,
            send_plain: block_plain,
            edit_rank: true,
            send_reactions: block_plain,
            manage_linked_peers: true,
            until_date: 0,
        })
    };
    match preset.trim().to_ascii_lowercase().as_str() {
        "lockdown" => Ok((make(true, true, true), "全群禁言（应急锁定）")),
        "text_only" => Ok((make(false, true, false), "仅限纯文字（禁发媒体与外链）")),
        "open" => Ok((make(false, false, false), "恢复全群自由发言")),
        _ => Err(AppError::bad_request(
            "不支持的群权限预设，仅支持 lockdown / text_only / open",
        )),
    }
}

/// 一键调整群组/超级群的默认全员发言权限（`messages.editChatDefaultBannedRights`）。
pub async fn set_group_default_permissions(
    client: &Client,
    peer: PeerRef,
    preset: &str,
    cancel: &CancellationToken,
) -> AppResult<&'static str> {
    let input_peer = tl::enums::InputPeer::from(peer);
    if !matches!(
        input_peer,
        tl::enums::InputPeer::Channel(_) | tl::enums::InputPeer::Chat(_)
    ) {
        return Err(AppError::bad_request("仅群组支持修改全员默认发言权限"));
    }
    let (banned_rights, label) = build_group_default_permissions(preset)?;
    let req = tl::functions::messages::EditChatDefaultBannedRights {
        peer: input_peer,
        banned_rights,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断修改群权限")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(label),
        Ok(Err(e)) if is_telegram_not_modified_error(&e) => Ok(label),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("修改群组全员发言权限超时")),
    }
}

/// 构造超级群/频道管理员权限预设（`poster` 发帖专员 / `moderator` 群管专员 / `full` 全权管理不含任免权 / `demote` 撤销管理）。
pub(crate) fn build_admin_rights_preset(
    role: &str,
) -> AppResult<(tl::enums::ChatAdminRights, &'static str)> {
    let empty = || tl::types::ChatAdminRights {
        change_info: false,
        post_messages: false,
        edit_messages: false,
        delete_messages: false,
        ban_users: false,
        invite_users: false,
        pin_messages: false,
        add_admins: false,
        anonymous: false,
        manage_call: false,
        other: false,
        manage_topics: false,
        post_stories: false,
        edit_stories: false,
        delete_stories: false,
        manage_direct_messages: false,
        manage_ranks: false,
        manage_linked_peers: false,
        manage_welcome_messages: false,
    };
    match role.trim().to_ascii_lowercase().as_str() {
        "poster" => {
            let mut r = empty();
            r.post_messages = true;
            r.edit_messages = true;
            r.delete_messages = true;
            r.pin_messages = true;
            r.manage_topics = true;
            r.other = true;
            Ok((tl::enums::ChatAdminRights::Rights(r), "设为发帖管理员"))
        }
        "moderator" => {
            let mut r = empty();
            r.delete_messages = true;
            r.ban_users = true;
            r.invite_users = true;
            r.pin_messages = true;
            r.manage_topics = true;
            r.manage_call = true;
            r.other = true;
            Ok((tl::enums::ChatAdminRights::Rights(r), "设为群管专员"))
        }
        "full" => {
            let mut r = empty();
            r.change_info = true;
            r.post_messages = true;
            r.edit_messages = true;
            r.delete_messages = true;
            r.ban_users = true;
            r.invite_users = true;
            r.pin_messages = true;
            r.manage_call = true;
            r.manage_topics = true;
            r.manage_welcome_messages = true;
            r.other = true;
            Ok((tl::enums::ChatAdminRights::Rights(r), "设为全权管理员"))
        }
        "demote" => Ok((tl::enums::ChatAdminRights::Rights(empty()), "撤销管理员身份")),
        _ => Err(AppError::bad_request(
            "不支持的管理员权限预设，仅支持 poster / moderator / full / demote",
        )),
    }
}

/// 在超级群/频道内提拔成员为管理员或撤销其管理员身份（`channels.editAdmin`），支持自定义头衔（≤16 字符）。
#[allow(clippy::too_many_arguments)]
pub async fn edit_supergroup_admin(
    client: &Client,
    group_peer: PeerRef,
    user_id: Option<i64>,
    user_access_hash: Option<i64>,
    username: Option<&str>,
    role: &str,
    rank: Option<&str>,
    cancel: &CancellationToken,
) -> AppResult<&'static str> {
    let tl::enums::InputPeer::Channel(ch) = tl::enums::InputPeer::from(group_peer) else {
        return Err(AppError::bad_request("仅超级群组或频道支持在线提拔/撤销管理员"));
    };
    let input_channel = tl::enums::InputChannel::Channel(tl::types::InputChannel {
        channel_id: ch.channel_id,
        access_hash: ch.access_hash,
    });
    let mut target_user: Option<tl::enums::InputUser> = match (user_id, user_access_hash) {
        (Some(uid), Some(ah)) if uid > 0 => Some(tl::enums::InputUser::User(tl::types::InputUser {
            user_id: uid,
            access_hash: ah,
        })),
        _ => None,
    };
    if target_user.is_none() {
        if let Some(uname) = username
            .map(|s| s.trim().trim_start_matches('@'))
            .filter(|s| !s.is_empty())
        {
            let resolve_outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断管理员设置")),
                r = tokio::time::timeout(Duration::from_secs(12), client.resolve_username(uname)) => r,
            };
            if let Ok(Ok(Some(Peer::User(u)))) = resolve_outcome {
                if let tl::enums::User::User(raw_u) = u.raw {
                    // 若调用方同时显式指定了 user_id，必须校验解析出的用户名归属同一用户，杜绝更名/改绑误提拔他人为管理员
                    let id_matches = user_id.filter(|&uid| uid > 0).is_none_or(|uid| uid == raw_u.id);
                    if id_matches {
                        if let Some(ah) = raw_u.access_hash {
                            target_user = Some(tl::enums::InputUser::User(tl::types::InputUser {
                                user_id: raw_u.id,
                                access_hash: ah,
                            }));
                        }
                    }
                }
            }
        }
    }
    let input_user = target_user.ok_or_else(|| {
        AppError::bad_request("未能解析目标用户（请提供有效 @用户名 或从管理员列表中操作）")
    })?;
    let (admin_rights, label) = build_admin_rights_preset(role)?;
    let clean_rank = if role.trim().eq_ignore_ascii_case("demote") {
        None
    } else {
        rank.map(|s| s.chars().filter(|c| !c.is_control()).collect::<String>())
            .map(|s| crate::telegram::parser::truncate_telegram_text(s.trim(), 16).into_owned())
            .filter(|s| !s.is_empty())
    };
    let req = tl::functions::channels::EditAdmin {
        channel: input_channel,
        user_id: input_user,
        admin_rights,
        rank: clean_rank,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断管理员设置")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(label),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("设置管理员权限超时")),
    }
}

/// 更新或清除 Telegram 群组/超级群/频道的头像照片（`channels.editPhoto` / `messages.editChatPhoto`）。
pub async fn update_group_photo(
    client: &Client,
    peer: PeerRef,
    jpeg_bytes: Option<&[u8]>,
    cancel: &CancellationToken,
) -> AppResult<&'static str> {
    let input_peer = tl::enums::InputPeer::from(peer);
    if !matches!(
        input_peer,
        tl::enums::InputPeer::Channel(_) | tl::enums::InputPeer::Chat(_)
    ) {
        return Err(AppError::bad_request("仅群组或频道支持修改群头像"));
    }

    let (photo_tl, action_label) = match jpeg_bytes {
        Some(jpeg) => {
            let mut cursor = std::io::Cursor::new(jpeg);
            let uploaded = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断上传群头像")),
                r = tokio::time::timeout(
                    Duration::from_secs(30),
                    client.upload_stream(&mut cursor, jpeg.len(), "group_photo.jpg".to_string()),
                ) => r
                    .map_err(|_| AppError::bad_request("上传群头像图片超时"))?
                    .map_err(|e| {
                        let inv = crate::telegram::broadcast_ops::unwrap_upload_stream_error(e);
                        AppError::bad_request(format!(
                            "上传群头像图片失败: {}",
                            safe_invocation_error(&inv)
                        ))
                    })?,
            };
            (
                tl::enums::InputChatPhoto::InputChatUploadedPhoto(
                    tl::types::InputChatUploadedPhoto {
                        file: Some(uploaded.raw),
                        video: None,
                        video_start_ts: None,
                        video_emoji_markup: None,
                    },
                ),
                "更新群头像",
            )
        }
        None => (tl::enums::InputChatPhoto::Empty, "清除群头像"),
    };

    let res = match input_peer {
        tl::enums::InputPeer::Channel(ch) => {
            let req = tl::functions::channels::EditPhoto {
                channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: ch.channel_id,
                    access_hash: ch.access_hash,
                }),
                photo: photo_tl,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断更新群头像")),
                r = tokio::time::timeout(Duration::from_secs(20), client.invoke(&req)) => r,
            }
        }
        tl::enums::InputPeer::Chat(ch) => {
            let req = tl::functions::messages::EditChatPhoto {
                chat_id: ch.chat_id,
                photo: photo_tl,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断更新群头像")),
                r = tokio::time::timeout(Duration::from_secs(20), client.invoke(&req)) => r,
            }
        }
        _ => unreachable!(),
    };
    match res {
        Ok(Ok(_)) => Ok(action_label),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("提交群头像变更超时")),
    }
}

/// 群组/频道待审批入群申请者明细（由 `messages.getChatInviteImporters(requested=true)` 返回）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct JoinRequestItem {
    pub user_id: i64,
    pub access_hash: Option<String>,
    pub name: String,
    pub username: String,
    pub about: String,
    pub is_premium: bool,
    pub is_scam: bool,
    pub is_fake: bool,
    pub via_chatlist: bool,
    pub requested_at: String,
    pub requested_ts: i32,
}

/// 解析 `messages.getChatInviteImporters` 返回的待审批入群申请队列。
pub(crate) fn extract_join_requests_from_tl(
    resp: tl::enums::messages::ChatInviteImporters,
) -> (i32, Vec<JoinRequestItem>) {
    let tl::enums::messages::ChatInviteImporters::Importers(data) = resp;
    let mut user_map: HashMap<i64, &tl::types::User> = HashMap::new();
    for u in &data.users {
        if let tl::enums::User::User(raw) = u {
            user_map.insert(raw.id, raw);
        }
    }
    let mut items = Vec::with_capacity(data.importers.len());
    for imp in data.importers {
        let tl::enums::ChatInviteImporter::Importer(row) = imp;
        let (ah, name, username, is_premium, is_scam, is_fake) =
            if let Some(u) = user_map.get(&row.user_id) {
                let full = [
                    u.first_name.as_deref().unwrap_or(""),
                    u.last_name.as_deref().unwrap_or(""),
                ]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
                (
                    u.access_hash.map(|h| h.to_string()),
                    if full.is_empty() {
                        format!("用户 {}", u.id)
                    } else {
                        full
                    },
                    u.username.clone().unwrap_or_default(),
                    u.premium,
                    u.scam,
                    u.fake,
                )
            } else {
                (
                    None,
                    format!("用户 {}", row.user_id),
                    String::new(),
                    false,
                    false,
                    false,
                )
            };
        let requested_at = chrono::DateTime::from_timestamp(row.date as i64, 0)
            .map(|dt| {
                dt.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        items.push(JoinRequestItem {
            user_id: row.user_id,
            access_hash: ah,
            name,
            username,
            about: row.about.unwrap_or_default(),
            is_premium,
            is_scam,
            is_fake,
            via_chatlist: row.via_chatlist,
            requested_at,
            requested_ts: row.date,
        });
    }
    (data.count, items)
}

/// 读取群组/频道当前的逐条待审批入群申请名单（含申请者简介、会员/风控标记与申请时间）。
pub async fn list_group_join_requests(
    client: &Client,
    peer: PeerRef,
    link: Option<&str>,
    limit: i32,
    cancel: &CancellationToken,
) -> AppResult<(i32, Vec<JoinRequestItem>)> {
    let clean_link = link
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let req = tl::functions::messages::GetChatInviteImporters {
        requested: true,
        subscription_expired: false,
        peer: peer.into(),
        link: clean_link,
        q: None,
        offset_date: 0,
        offset_user: tl::enums::InputUser::Empty,
        limit: limit.clamp(1, 50),
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取待审入群名单")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(resp)) => Ok(extract_join_requests_from_tl(resp)),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("读取待审入群名单超时")),
    }
}

/// 针对单个申请者精准通过或拒绝入群申请（`messages.hideChatJoinRequest`）。
pub async fn resolve_one_group_join_request(
    client: &Client,
    peer: PeerRef,
    user_id: i64,
    user_access_hash: Option<i64>,
    approved: bool,
    cancel: &CancellationToken,
) -> AppResult<()> {
    if user_id <= 0 {
        return Err(AppError::bad_request("无效的申请者用户 ID"));
    }
    let mut resolved_ah = user_access_hash;
    if resolved_ah.is_none() {
        match list_group_join_requests(client, peer, None, 50, cancel).await {
            Ok((_, rows)) => {
                if let Some(hit) = rows.into_iter().find(|r| r.user_id == user_id) {
                    resolved_ah = hit.access_hash.and_then(|s| s.parse::<i64>().ok());
                }
            }
            Err(e) => {
                if cancel.is_cancelled()
                    || matches!(
                        crate::tasks::classify_runtime_issue_from_note(&e.to_string()),
                        Some(
                            crate::tasks::AccountRuntimeIssue::AuthInvalid
                                | crate::tasks::AccountRuntimeIssue::Frozen
                        )
                    )
                {
                    return Err(e);
                }
            }
        }
    }
    let ah = resolved_ah
        .ok_or_else(|| AppError::bad_request("缺少申请者访问哈希，请刷新待审名单后重试"))?;
    let req = tl::functions::messages::HideChatJoinRequest {
        approved,
        peer: peer.into(),
        user_id: tl::enums::InputUser::User(tl::types::InputUser {
            user_id,
            access_hash: ah,
        }),
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断单条入群审批")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("单条入群审批超时")),
    }
}

/// Telegram 超级群/频道 48 小时原生管理操作审计日志条目（`channels.getAdminLog`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AdminLogEventItem {
    pub id: String,
    pub date: String,
    pub date_ts: i32,
    pub actor_id: i64,
    pub actor_name: String,
    pub actor_username: String,
    pub action_kind: String,
    pub summary: String,
}

fn preview_tl_message_snippet(msg: &tl::enums::Message) -> String {
    match msg {
        tl::enums::Message::Message(m) => {
            let trimmed = m.message.trim();
            if trimmed.is_empty() {
                format!("媒体/附件消息 #{}", m.id)
            } else {
                let s: String = trimmed.chars().take(120).collect();
                if trimmed.chars().count() > 120 {
                    format!("{s}…")
                } else {
                    s
                }
            }
        }
        tl::enums::Message::Service(s) => format!("系统服务消息 #{}", s.id),
        tl::enums::Message::Empty(e) => format!("空消息 #{}", e.id),
    }
}

fn preview_tl_topic_title(topic: &tl::enums::ForumTopic) -> String {
    match topic {
        tl::enums::ForumTopic::Topic(t) => format!("「{}」(#{})", t.title, t.id),
        tl::enums::ForumTopic::Deleted(d) => format!("#{}", d.id),
    }
}

/// 解析 `channels.getAdminLog` 返回的近 48 小时管理员操作审计日志（包含被删消息原文、权限变更与进退群明细）。
pub(crate) fn extract_admin_log_events_from_tl(
    resp: tl::enums::channels::AdminLogResults,
) -> Vec<AdminLogEventItem> {
    let tl::enums::channels::AdminLogResults::Results(data) = resp;
    let mut user_map: HashMap<i64, &tl::types::User> = HashMap::new();
    for u in &data.users {
        if let tl::enums::User::User(raw) = u {
            user_map.insert(raw.id, raw);
        }
    }
    let resolve_user = |uid: i64| -> (String, String) {
        if let Some(u) = user_map.get(&uid) {
            let full = [
                u.first_name.as_deref().unwrap_or(""),
                u.last_name.as_deref().unwrap_or(""),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            (
                if full.is_empty() {
                    format!("用户 {uid}")
                } else {
                    full
                },
                u.username.clone().unwrap_or_default(),
            )
        } else {
            (format!("用户 {uid}"), String::new())
        }
    };

    let mut out = Vec::with_capacity(data.events.len());
    for ev_enum in data.events {
        let tl::enums::ChannelAdminLogEvent::Event(ev) = ev_enum;
        let (actor_name, actor_username) = resolve_user(ev.user_id);
        let date = chrono::DateTime::from_timestamp(ev.date as i64, 0)
            .map(|dt| {
                dt.with_timezone(&chrono::Local)
                    .format("%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_default();

        use tl::enums::ChannelAdminLogEventAction as Act;
        let (action_kind, summary) = match &ev.action {
            Act::DeleteMessage(a) => (
                "删消息",
                format!("删除消息：{}", preview_tl_message_snippet(&a.message)),
            ),
            Act::EditMessage(a) => (
                "改消息",
                format!(
                    "编辑消息：「{}」→「{}」",
                    preview_tl_message_snippet(&a.prev_message),
                    preview_tl_message_snippet(&a.new_message)
                ),
            ),
            Act::ChangeTitle(a) => (
                "改群名",
                format!("修改群名：「{}」→「{}」", a.prev_value, a.new_value),
            ),
            Act::ChangeAbout(a) => (
                "改简介",
                format!(
                    "修改简介：「{}」",
                    a.new_value.chars().take(100).collect::<String>()
                ),
            ),
            Act::ChangeUsername(a) => (
                "改链接",
                format!("修改公开用户名：@{} → @{}", a.prev_value, a.new_value),
            ),
            Act::ChangePhoto(_) => ("改头像", "更新或清除了群组/频道头像".into()),
            Act::UpdatePinned(a) => (
                "置顶",
                format!("更新置顶消息：{}", preview_tl_message_snippet(&a.message)),
            ),
            Act::ToggleSlowMode(a) => (
                "慢速",
                format!("调整慢速模式：{}s → {}s", a.prev_value, a.new_value),
            ),
            Act::DefaultBannedRights(_) => ("全员权限", "修改了群组全员默认发言权限".into()),
            Act::ParticipantJoin => ("入群", "加入了群组/频道".into()),
            Act::ParticipantLeave => ("退群", "退出了群组/频道".into()),
            Act::ParticipantInvite(_) => ("邀人", "邀请了新成员加入群组".into()),
            Act::ParticipantToggleBan(_) => ("成员处罚", "调整了群成员的封禁/禁言权限".into()),
            Act::ParticipantToggleAdmin(_) => ("管理任免", "调整了群管理员权限或头衔".into()),
            Act::ParticipantJoinByInvite(_) => ("链接入群", "通过私有邀请链接加入群组".into()),
            Act::ParticipantJoinByRequest(a) => {
                let (approver, _) = resolve_user(a.approved_by);
                ("审批入群", format!("入群申请获管理员「{approver}」通过"))
            }
            Act::ExportedInviteRevoke(a) => {
                let link = match &a.invite {
                    tl::enums::ExportedChatInvite::ChatInviteExported(inv) => inv.link.as_str(),
                    _ => "私有链接",
                };
                ("作废链接", format!("撤销了邀请链接：{link}"))
            }
            Act::ExportedInviteEdit(_) => ("改链接", "编辑了私有邀请链接配置".into()),
            Act::ExportedInviteDelete(_) => ("删链接", "删除了已作废的邀请链接".into()),
            Act::CreateTopic(a) => ("建话题", format!("新建子话题 {}", preview_tl_topic_title(&a.topic))),
            Act::EditTopic(a) => (
                "改话题",
                format!("更新子话题 {}", preview_tl_topic_title(&a.new_topic)),
            ),
            Act::DeleteTopic(a) => ("删话题", format!("删除子话题 {}", preview_tl_topic_title(&a.topic))),
            Act::PinTopic(_) => ("置顶话题", "修改了子话题置顶状态".into()),
            Act::ToggleAntiSpam(a) => (
                "反垃圾",
                if a.new_value {
                    "开启了官方激进反垃圾保护".into()
                } else {
                    "关闭了官方激进反垃圾保护".into()
                },
            ),
            Act::ToggleNoForwards(a) => (
                "防转发",
                if a.new_value {
                    "开启了内容防转发/防保存保护".into()
                } else {
                    "关闭了内容防转发保护".into()
                },
            ),
            Act::ToggleForum(a) => (
                "话题开关",
                if a.new_value {
                    "开启了论坛话题分区模式".into()
                } else {
                    "关闭了论坛话题分区模式".into()
                },
            ),
            Act::StopPoll(_) => ("结束投票", "关闭了一条群组投票".into()),
            Act::SendMessage(a) => (
                "发消息",
                format!("发送消息：{}", preview_tl_message_snippet(&a.message)),
            ),
            _ => ("其他管理", "执行了群组/频道管理变更".into()),
        };

        out.push(AdminLogEventItem {
            id: ev.id.to_string(),
            date,
            date_ts: ev.date,
            actor_id: ev.user_id,
            actor_name,
            actor_username,
            action_kind: action_kind.into(),
            summary,
        });
    }
    out
}

/// 读取超级群/频道最近 48 小时的 Telegram 原生管理员操作审计日志（`channels.getAdminLog`）。
pub async fn fetch_group_admin_log(
    client: &Client,
    peer: PeerRef,
    query: Option<&str>,
    limit: i32,
    cancel: &CancellationToken,
) -> AppResult<Vec<AdminLogEventItem>> {
    let tl::enums::InputPeer::Channel(ch) = tl::enums::InputPeer::from(peer) else {
        return Err(AppError::bad_request("仅超级群组或频道支持查看 48 小时管理审计日志"));
    };
    let req = tl::functions::channels::GetAdminLog {
        channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
            channel_id: ch.channel_id,
            access_hash: ch.access_hash,
        }),
        q: query
            .map(|s| {
                s.chars()
                    .filter(|c| !c.is_control())
                    .collect::<String>()
                    .trim()
                    .chars()
                    .take(64)
                    .collect::<String>()
            })
            .unwrap_or_default(),
        events_filter: None,
        admins: None,
        max_id: 0,
        min_id: 0,
        limit: limit.clamp(1, 50),
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取管理日志")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(resp)) => Ok(extract_admin_log_events_from_tl(resp)),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("读取群组管理审计日志超时")),
    }
}

/// 校验并映射群组/频道原生保护与特性开关名（`noforwards` / `participants_hidden` / `antispam` / `hidden_prehistory` / `forum` / `signatures` / `signature_profiles`）。
pub(crate) fn group_security_toggle_label(setting: &str, enabled: bool) -> AppResult<&'static str> {
    match (setting.trim().to_ascii_lowercase().as_str(), enabled) {
        ("noforwards", true) => Ok("开启防转发/防保存内容保护"),
        ("noforwards", false) => Ok("关闭防转发/防保存内容保护"),
        ("participants_hidden", true) => Ok("隐藏群成员列表（防采集挖粉）"),
        ("participants_hidden", false) => Ok("恢复公开群成员列表"),
        ("antispam", true) => Ok("开启官方激进反垃圾保护"),
        ("antispam", false) => Ok("关闭官方激进反垃圾保护"),
        ("hidden_prehistory", true) => Ok("隐藏新成员入群前历史消息"),
        ("hidden_prehistory", false) => Ok("允许新成员查看入群前历史消息"),
        ("forum", true) => Ok("升级超级群为多话题论坛群 (Forum)"),
        ("forum", false) => Ok("关闭超级群多话题论坛模式"),
        ("signatures", true) => Ok("开启频道帖尾管理员署名"),
        ("signatures", false) => Ok("关闭频道帖尾管理员署名"),
        ("signature_profiles", true) => Ok("开启频道署名附带管理员头像链接"),
        ("signature_profiles", false) => Ok("关闭频道署名附带管理员头像链接"),
        ("join_to_send", true) => Ok("开启「必须先加群才可评论/发言」防外部刷屏"),
        ("join_to_send", false) => Ok("关闭「必须先加群才可发言」限制"),
        ("join_request", true) => Ok("开启「新成员入群需管理员审批」门禁"),
        ("join_request", false) => Ok("关闭「新成员入群需管理员审批」门禁"),
        _ => Err(AppError::bad_request(
            "不支持的群组保护开关，仅支持 noforwards / participants_hidden / antispam / hidden_prehistory / forum / signatures / signature_profiles / join_to_send / join_request",
        )),
    }
}

/// 切换 Telegram 群组/频道的原生安全与防挖粉开关（`messages.toggleNoForwards` / `channels.toggleParticipantsHidden` / `toggleAntiSpam` / `togglePreHistoryHidden`）。
pub async fn toggle_group_security_setting(
    client: &Client,
    peer: PeerRef,
    setting: &str,
    enabled: bool,
    cancel: &CancellationToken,
) -> AppResult<&'static str> {
    let key = setting.trim().to_ascii_lowercase();
    let label = group_security_toggle_label(&key, enabled)?;
    let input_peer = tl::enums::InputPeer::from(peer);
    let channel_only = || -> AppResult<tl::enums::InputChannel> {
        match &input_peer {
            tl::enums::InputPeer::Channel(ch) => {
                Ok(tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: ch.channel_id,
                    access_hash: ch.access_hash,
                }))
            }
            _ => Err(AppError::bad_request("该保护开关仅适用于超级群组或频道")),
        }
    };

    let res = match key.as_str() {
        "noforwards" => {
            if !matches!(
                input_peer,
                tl::enums::InputPeer::Channel(_) | tl::enums::InputPeer::Chat(_)
            ) {
                return Err(AppError::bad_request("仅群组或频道支持防转发保护"));
            }
            let req = tl::functions::messages::ToggleNoForwards {
                peer: input_peer,
                enabled,
                request_msg_id: None,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断修改防转发设置")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        "participants_hidden" => {
            let req = tl::functions::channels::ToggleParticipantsHidden {
                channel: channel_only()?,
                enabled,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断修改隐藏成员列表")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        "antispam" => {
            let req = tl::functions::channels::ToggleAntiSpam {
                channel: channel_only()?,
                enabled,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断修改反垃圾开关")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        "hidden_prehistory" => {
            let req = tl::functions::channels::TogglePreHistoryHidden {
                channel: channel_only()?,
                enabled,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断修改历史可见性")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        "forum" => {
            let req = tl::functions::channels::ToggleForum {
                channel: channel_only()?,
                enabled,
                tabs: false,
                sidebar: false,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断切换话题论坛模式")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        "signatures" => {
            let req = tl::functions::channels::ToggleSignatures {
                signatures_enabled: enabled,
                profiles_enabled: false,
                channel: channel_only()?,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断切换频道署名")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        "signature_profiles" => {
            let req = tl::functions::channels::ToggleSignatures {
                signatures_enabled: true,
                profiles_enabled: enabled,
                channel: channel_only()?,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断切换频道署名头像")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        "join_to_send" => {
            let req = tl::functions::channels::ToggleJoinToSend {
                channel: channel_only()?,
                enabled,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断切换加群发言门禁")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        "join_request" => {
            let req = tl::functions::channels::ToggleJoinRequest {
                apply_to_invites: false,
                channel: channel_only()?,
                enabled,
                guard_bot: None,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断切换入群审批开关")),
                r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
            }
        }
        _ => unreachable!(),
    };
    match res {
        Ok(Ok(_)) => Ok(label),
        Ok(Err(e)) if is_telegram_not_modified_error(&e) => Ok(label),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("切换群组保护开关超时")),
    }
}

/// Telegram 官方频道 / 超级群周期指标项（对应 `StatsAbsValueAndPrev`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct GroupStatMetricItem {
    pub key: String,
    pub label: String,
    pub current: f64,
    pub previous: f64,
    pub delta: f64,
    pub delta_pct: Option<f64>,
}

/// 广播频道近期帖子互动数据行（对应 `PostInteractionCountersMessage`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct GroupStatPostItem {
    pub msg_id: i32,
    pub views: i32,
    pub forwards: i32,
    pub reactions: i32,
}

/// 超级群周期活跃发言榜成员（对应 `StatsGroupTopPoster`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct GroupStatTopPosterItem {
    pub user_id: i64,
    pub name: String,
    pub username: String,
    pub messages: i32,
    pub avg_chars: i32,
}

/// Telegram 原生频道 / 超级群统计快照（`stats.getBroadcastStats` / `stats.getMegagroupStats`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct GroupNativeStats {
    /// `"broadcast"` | `"megagroup"`
    pub kind: String,
    pub period_start: String,
    pub period_end: String,
    pub metrics: Vec<GroupStatMetricItem>,
    pub enabled_notifications_pct: Option<f64>,
    pub recent_posts: Vec<GroupStatPostItem>,
    pub top_posters: Vec<GroupStatTopPosterItem>,
}

fn build_stat_metric(
    key: &str,
    label: &str,
    val: tl::enums::StatsAbsValueAndPrev,
) -> GroupStatMetricItem {
    let tl::enums::StatsAbsValueAndPrev::Prev(v) = val;
    let cur = if v.current.is_finite() { v.current } else { 0.0 };
    let prev = if v.previous.is_finite() { v.previous } else { 0.0 };
    let delta = cur - prev;
    let delta_pct = if prev.abs() > f64::EPSILON {
        let pct = ((delta / prev) * 1000.0).round() / 10.0;
        if pct.is_finite() { Some(pct) } else { None }
    } else {
        None
    };
    GroupStatMetricItem {
        key: key.to_string(),
        label: label.to_string(),
        current: (cur * 10.0).round() / 10.0,
        previous: (prev * 10.0).round() / 10.0,
        delta: (delta * 10.0).round() / 10.0,
        delta_pct,
    }
}

fn format_stats_day(ts: i32) -> String {
    chrono::DateTime::from_timestamp(i64::from(ts), 0)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// 从 `stats::BroadcastStats` 提取频道核心运营指标与近期帖子互动表。
pub(crate) fn extract_broadcast_stats_from_tl(
    resp: tl::enums::stats::BroadcastStats,
) -> GroupNativeStats {
    let tl::enums::stats::BroadcastStats::Stats(s) = resp;
    let tl::enums::StatsDateRangeDays::Days(period) = s.period;
    let tl::enums::StatsPercentValue::Value(notif) = s.enabled_notifications;
    let enabled_notifications_pct =
        if notif.total > f64::EPSILON && notif.part.is_finite() && notif.total.is_finite() {
            Some((((notif.part / notif.total) * 1000.0).round() / 10.0).clamp(0.0, 100.0))
        } else {
            None
        };
    let mut recent_posts: Vec<GroupStatPostItem> = s
        .recent_posts_interactions
        .into_iter()
        .filter_map(|p| match p {
            tl::enums::PostInteractionCounters::Message(m) => Some(GroupStatPostItem {
                msg_id: m.msg_id,
                views: m.views,
                forwards: m.forwards,
                reactions: m.reactions,
            }),
            tl::enums::PostInteractionCounters::Story(_) => None,
        })
        .collect();
    recent_posts.sort_by(|a, b| b.msg_id.cmp(&a.msg_id));
    recent_posts.truncate(20);

    GroupNativeStats {
        kind: "broadcast".to_string(),
        period_start: format_stats_day(period.min_date),
        period_end: format_stats_day(period.max_date),
        metrics: vec![
            build_stat_metric("followers", "订阅粉丝数", s.followers),
            build_stat_metric("views_per_post", "单帖均浏览", s.views_per_post),
            build_stat_metric("shares_per_post", "单帖均转发", s.shares_per_post),
            build_stat_metric("reactions_per_post", "单帖均互动", s.reactions_per_post),
        ],
        enabled_notifications_pct,
        recent_posts,
        top_posters: Vec::new(),
    }
}

/// 从 `stats::MegagroupStats` 提取超级群核心活跃指标与 Top 发言成员榜。
pub(crate) fn extract_megagroup_stats_from_tl(
    resp: tl::enums::stats::MegagroupStats,
) -> GroupNativeStats {
    let tl::enums::stats::MegagroupStats::Stats(s) = resp;
    let tl::enums::StatsDateRangeDays::Days(period) = s.period;
    let mut user_map: std::collections::HashMap<i64, (String, String)> =
        std::collections::HashMap::new();
    for u in s.users {
        if let tl::enums::User::User(user) = u {
            let full = format!(
                "{} {}",
                user.first_name.as_deref().unwrap_or(""),
                user.last_name.as_deref().unwrap_or("")
            )
            .trim()
            .to_string();
            let uname = user.username.unwrap_or_default();
            user_map.insert(
                user.id,
                (
                    if full.is_empty() {
                        format!("User {}", user.id)
                    } else {
                        full
                    },
                    uname,
                ),
            );
        }
    }
    let top_posters: Vec<GroupStatTopPosterItem> = s
        .top_posters
        .into_iter()
        .take(15)
        .map(|p| {
            let tl::enums::StatsGroupTopPoster::Poster(tp) = p;
            let (name, username) = user_map
                .get(&tp.user_id)
                .cloned()
                .unwrap_or_else(|| (format!("User {}", tp.user_id), String::new()));
            GroupStatTopPosterItem {
                user_id: tp.user_id,
                name,
                username,
                messages: tp.messages,
                avg_chars: tp.avg_chars,
            }
        })
        .collect();

    GroupNativeStats {
        kind: "megagroup".to_string(),
        period_start: format_stats_day(period.min_date),
        period_end: format_stats_day(period.max_date),
        metrics: vec![
            build_stat_metric("members", "群成员总数", s.members),
            build_stat_metric("messages", "周期消息量", s.messages),
            build_stat_metric("viewers", "日均浏览人数", s.viewers),
            build_stat_metric("posters", "日均发言人数", s.posters),
        ],
        enabled_notifications_pct: None,
        recent_posts: Vec::new(),
        top_posters,
    }
}

/// 读取频道或超级群的 Telegram 官方统计分析数据（`stats.getBroadcastStats` / `stats.getMegagroupStats`）。
pub async fn fetch_group_native_stats(
    client: &Client,
    peer: PeerRef,
    is_broadcast: bool,
    cancel: &CancellationToken,
) -> AppResult<GroupNativeStats> {
    let input_peer = tl::enums::InputPeer::from(peer);
    let channel = match input_peer {
        tl::enums::InputPeer::Channel(ch) => {
            tl::enums::InputChannel::Channel(tl::types::InputChannel {
                channel_id: ch.channel_id,
                access_hash: ch.access_hash,
            })
        }
        _ => {
            return Err(AppError::bad_request(
                "仅超级群组与广播频道支持 Telegram 官方数据分析",
            ));
        }
    };

    let friendly_stats_err = |raw: &str| -> String {
        let up = raw.to_ascii_uppercase();
        if up.contains("CHAT_ADMIN_REQUIRED") || up.contains("CHANNEL_PRIVATE") {
            "当前账号无权查看该频道/群组官方统计（需群主或具备统计权限的管理员）".to_string()
        } else if up.contains("BROADCAST_REQUIRED")
            || up.contains("MEGAGROUP_REQUIRED")
            || up.contains("CHANNEL_INVALID")
            || up.contains("STATS_MIGRATE")
        {
            format!(
                "Telegram 服务端暂未开放该目标统计数据（官方门槛：频道 ≥50 订阅 / 超级群 ≥500 成员；原始提示: {raw}）"
            )
        } else {
            raw.to_string()
        }
    };

    if is_broadcast {
        let req = tl::functions::stats::GetBroadcastStats {
            dark: false,
            channel,
        };
        let res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取频道官方统计")),
            r = tokio::time::timeout(Duration::from_secs(20), client.invoke(&req)) => r,
        };
        match res {
            Ok(Ok(stats)) => Ok(extract_broadcast_stats_from_tl(stats)),
            Ok(Err(e)) => Err(AppError::bad_request(friendly_stats_err(&safe_invocation_error(&e)))),
            Err(_) => Err(AppError::bad_request("读取频道官方统计超时")),
        }
    } else {
        let req = tl::functions::stats::GetMegagroupStats {
            dark: false,
            channel,
        };
        let res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取超级群官方统计")),
            r = tokio::time::timeout(Duration::from_secs(20), client.invoke(&req)) => r,
        };
        match res {
            Ok(Ok(stats)) => Ok(extract_megagroup_stats_from_tl(stats)),
            Ok(Err(e)) => Err(AppError::bad_request(friendly_stats_err(&safe_invocation_error(&e)))),
            Err(_) => Err(AppError::bad_request("读取超级群官方统计超时")),
        }
    }
}

/// 生成的 Telegram 官方共享文件夹（`t.me/addlist/...`）结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExportedShareFolderInfo {
    pub filter_id: i32,
    pub title: String,
    pub url: String,
    pub peer_count: usize,
}

/// 从已有文件夹 ID 集合中分配下一个可用 ID（Telegram 文件夹 ID 合法区间为 2..=255）。
pub(crate) fn pick_next_dialog_filter_id(existing_ids: &[i32]) -> AppResult<i32> {
    let used: HashSet<i32> = existing_ids.iter().copied().collect();
    for cand in 2..=255 {
        if !used.contains(&cand) {
            return Ok(cand);
        }
    }
    Err(AppError::bad_request("该账号已达 Telegram 文件夹数量上限，请先清理闲置文件夹"))
}

/// 校验并规整 Telegram 共享文件夹标题（Telegram 服务端限制 1–12 UTF-16 字符单位）。
pub(crate) fn validate_share_folder_title(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    let len = trimmed.encode_utf16().count();
    if len == 0 {
        return Err(AppError::bad_request("请填写共享文件夹名称（1–12 字符单位）"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(AppError::bad_request("共享文件夹名称不能包含换行或控制字符"));
    }
    if len > 12 {
        return Err(AppError::bad_request("Telegram 文件夹名称最长 12 个字符单位"));
    }
    Ok(trimmed.to_string())
}

/// 将指定账号的若干群组/频道打包为 Telegram 原生共享文件夹并导出 `t.me/addlist/...` 链接
/// （`messages.getDialogFilters` → `messages.updateDialogFilter` → `chatlists.exportChatlistInvite`）。
pub async fn create_and_export_shareable_folder(
    client: &Client,
    title: &str,
    peers: Vec<PeerRef>,
    cancel: &CancellationToken,
) -> AppResult<ExportedShareFolderInfo> {
    let clean_title = validate_share_folder_title(title)?;
    if peers.is_empty() || peers.len() > 100 {
        return Err(AppError::bad_request("共享文件夹需包含 1–100 个公开或可分享的群组/频道"));
    }

    // 1. 读取现有文件夹列表以分配空闲 filter_id
    let existing = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断创建共享文件夹")),
        r = tokio::time::timeout(
            Duration::from_secs(15),
            client.invoke(&tl::functions::messages::GetDialogFilters {}),
        ) => r
            .map_err(|_| AppError::bad_request("读取现有文件夹列表超时"))?
            .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?,
    };
    let tl::enums::messages::DialogFilters::Filters(wrapper) = existing;
    let existing_ids: Vec<i32> = wrapper
        .filters
        .into_iter()
        .filter_map(|f| match f {
            tl::enums::DialogFilter::Filter(df) => Some(df.id),
            tl::enums::DialogFilter::Chatlist(cl) => Some(cl.id),
            tl::enums::DialogFilter::Default => None,
        })
        .collect();
    let filter_id = pick_next_dialog_filter_id(&existing_ids)?;

    // 2. 创建新文件夹（仅显式包含所选群组/频道）
    let input_peers: Vec<tl::enums::InputPeer> = peers.into_iter().map(Into::into).collect();
    let filter_tl = tl::enums::DialogFilter::Filter(tl::types::DialogFilter {
        contacts: false,
        non_contacts: false,
        groups: false,
        broadcasts: false,
        bots: false,
        exclude_muted: false,
        exclude_read: false,
        exclude_archived: false,
        title_noanimate: false,
        id: filter_id,
        title: tl::enums::TextWithEntities::Entities(tl::types::TextWithEntities {
            text: clean_title.clone(),
            entities: Vec::new(),
        }),
        emoticon: None,
        color: None,
        pinned_peers: Vec::new(),
        include_peers: input_peers.clone(),
        exclude_peers: Vec::new(),
    });
    let upd_req = tl::functions::messages::UpdateDialogFilter {
        id: filter_id,
        filter: Some(filter_tl),
    };
    let upd_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断创建共享文件夹")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&upd_req)) => r,
    };
    match upd_res {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => return Err(AppError::bad_request("创建 Telegram 文件夹超时")),
    }

    // 3. 导出官方可分享文件夹邀请链接（t.me/addlist/...）；若导出失败/超时/中断，自动回滚刚创建的临时文件夹防孤儿堆积
    let export_req = tl::functions::chatlists::ExportChatlistInvite {
        chatlist: tl::enums::InputChatlist::DialogFilter(tl::types::InputChatlistDialogFilter {
            filter_id,
        }),
        title: clean_title.clone(),
        peers: input_peers,
    };
    let exp_outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AppError::bad_request("服务正在关闭，已中断导出共享文件夹链接")),
        r = tokio::time::timeout(Duration::from_secs(20), client.invoke(&export_req)) => match r {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
            Err(_) => Err(AppError::bad_request("导出共享文件夹邀请链接超时")),
        },
    };
    let tl::enums::chatlists::ExportedChatlistInvite::Invite(exported) = match exp_outcome {
        Ok(v) => v,
        Err(err) => {
            let rollback_req = tl::functions::messages::UpdateDialogFilter {
                id: filter_id,
                filter: None,
            };
            let _ = tokio::time::timeout(Duration::from_secs(5), client.invoke(&rollback_req)).await;
            return Err(err);
        }
    };
    let tl::enums::ExportedChatlistInvite::Invite(inv) = exported.invite;
    Ok(ExportedShareFolderInfo {
        filter_id,
        title: if inv.title.is_empty() {
            clean_title
        } else {
            inv.title
        },
        url: inv.url,
        peer_count: inv.peers.len(),
    })
}

/// 构造频道评论讨论群绑定所需的 `InputChannel`（支持 `None` 解绑，拒绝将广播频道自身设为讨论群或传入非超级群 ID）。
pub(crate) fn build_discussion_group_input(
    broadcast_id: i64,
    discussion_peer: Option<PeerRef>,
) -> AppResult<tl::enums::InputChannel> {
    let Some(pref) = discussion_peer else {
        return Ok(tl::enums::InputChannel::Empty);
    };
    if pref.id.bot_api_dialog_id() == Some(broadcast_id) {
        return Err(AppError::bad_request("不能将频道自身绑定为评论讨论群"));
    }
    match tl::enums::InputPeer::from(pref) {
        tl::enums::InputPeer::Channel(ch) => Ok(tl::enums::InputChannel::Channel(
            tl::types::InputChannel {
                channel_id: ch.channel_id,
                access_hash: ch.access_hash,
            },
        )),
        _ => Err(AppError::bad_request(
            "仅支持绑定超级群（Supergroup）作为频道评论讨论群",
        )),
    }
}

/// 为广播频道绑定或解绑评论讨论超级群（`channels.setDiscussionGroup`）。
pub async fn set_channel_discussion_group(
    client: &Client,
    broadcast_ref: PeerRef,
    discussion_ref: Option<PeerRef>,
    cancel: &CancellationToken,
) -> AppResult<bool> {
    let broadcast_id = broadcast_ref.id.bot_api_dialog_id().unwrap_or(0);
    let broadcast = match tl::enums::InputPeer::from(broadcast_ref) {
        tl::enums::InputPeer::Channel(ch) => {
            tl::enums::InputChannel::Channel(tl::types::InputChannel {
                channel_id: ch.channel_id,
                access_hash: ch.access_hash,
            })
        }
        _ => return Err(AppError::bad_request("目标不是有效的广播频道")),
    };
    let group = build_discussion_group_input(broadcast_id, discussion_ref)?;
    let linked = !matches!(group, tl::enums::InputChannel::Empty);
    let req = tl::functions::channels::SetDiscussionGroup { broadcast, group };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断讨论群绑定")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(linked),
        Ok(Err(e)) if is_telegram_not_modified_error(&e) => Ok(linked),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("绑定/解绑频道评论讨论群超时")),
    }
}
