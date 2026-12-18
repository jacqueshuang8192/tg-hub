//! 批量群发单条投递与图片复用引擎。
//!
//! - 预加载本地配图字节流（经上传沙箱校验），首条上传后缓存 Telegram `Media` 句柄；
//! - 同账号后续群发直接复用 [`InputMessage::copy_media`] 免重复上传，遇到 `FILE_REFERENCE_*` 过期时自动回退重传；
//! - 支持 Markdown / HTML 富文本解析以及隐藏原频道来源的复制转发模式。

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

use grammers_client::Client;
use grammers_client::media::Media;
use grammers_client::message::InputMessage;
use grammers_mtsender::InvocationError;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use rand::Rng;
use tokio_util::sync::CancellationToken;

use crate::error::{
    AppError, AppResult, is_definitive_send_error, is_uncertain_network_error,
    safe_invocation_error,
};
use crate::models::{BroadcastContent, JoinedGroupInfo};
use crate::telegram::group_ops::leave_one_group;
use crate::telegram::limiter::{BroadcastLimiter, WaitOutcome, request_with_wait};
use crate::telegram::parser::{MessageSource, parse_message_link, render_spintax};

#[derive(Debug, Clone)]
pub struct ResolvedForward {
    pub source_peer: PeerRef,
    pub msg_id: i32,
}

/// Build an `InputMessage` honoring plain / markdown / html parse mode.
pub fn build_formatted_message(text: &str, parse_mode: &str) -> InputMessage {
    match parse_mode.trim() {
        "markdown" => InputMessage::new().markdown(text),
        "html" => InputMessage::new().html(text),
        _ => InputMessage::new().text(text),
    }
}

/// Forward a single message, optionally dropping the original channel/sender attribution (`drop_author`).
pub async fn forward_message_with_options(
    client: &Client,
    target_peer: PeerRef,
    src: &ResolvedForward,
    drop_author: bool,
) -> Result<(), InvocationError> {
    if !drop_author {
        return client
            .forward_messages(target_peer, &[src.msg_id], src.source_peer)
            .await
            .map(|_| ());
    }
    let rand_id: i64 = rand::rng().random();
    let req = tl::functions::messages::ForwardMessages {
        silent: false,
        background: false,
        with_my_score: false,
        drop_author: true,
        drop_media_captions: false,
        noforwards: false,
        allow_paid_floodskip: false,
        from_ephemeral: false,
        from_peer: src.source_peer.into(),
        id: vec![src.msg_id],
        random_id: vec![rand_id],
        to_peer: target_peer.into(),
        top_msg_id: None,
        reply_to: None,
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        video_timestamp: None,
        allow_paid_stars: None,
        suggested_post: None,
    };
    client.invoke(&req).await.map(|_| ())
}

/// Pre-load all configured photo files (supports single `image_path` or multi-image `image_paths` pool),
/// enforcing strict sandbox containment under `uploads_dir`.
pub async fn preload_content_images(
    uploads_dir: &Path,
    content: &BroadcastContent,
) -> AppResult<Vec<(String, Vec<u8>)>> {
    if content.kind != "photo" {
        return Ok(Vec::new());
    }
    let mut paths: Vec<String> = content
        .image_paths
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if paths.is_empty() {
        if let Some(ref single) = content.image_path {
            let t = single.trim();
            if !t.is_empty() {
                paths.push(t.to_string());
            }
        }
    }
    if paths.is_empty() {
        return Err(AppError::bad_request("未配置待发送图片文件"));
    }

    let mut out = Vec::with_capacity(paths.len());
    for (idx, p) in paths.iter().enumerate() {
        let safe_path = crate::config::resolve_safe_upload_path(uploads_dir, p)?;
        let bytes = tokio::fs::read(&safe_path)
            .await
            .map_err(|e| AppError::bad_request(format!("无法读取待发送图片文件: {e}")))?;
        let fname = safe_path
            .file_name()
            .and_then(|s| s.to_str())
            .map(String::from)
            .unwrap_or_else(|| format!("announcement_{}.jpg", idx + 1));
        out.push((fname, bytes));
    }
    Ok(out)
}

/// Resolve and verify the source channel message for forwarding (checks existence and `noforwards`).
pub async fn resolve_forward_source(
    client: &Client,
    link: &str,
    dialogs: &HashMap<i64, (JoinedGroupInfo, PeerRef)>,
) -> AppResult<ResolvedForward> {
    let source = parse_message_link(link)?;
    let (source_peer, msg_id) = match source {
        MessageSource::Username { username, msg_id } => {
            let peer = tokio::time::timeout(
                Duration::from_secs(20),
                client.resolve_username(&username),
            )
            .await
            .map_err(|_| AppError::bad_request("解析来源频道超时"))?
            .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?
            .ok_or_else(|| {
                AppError::bad_request("无法读取该频道，请确认链接以及当前账号的访问权限")
            })?;
            let pref = peer
                .to_ref()
                .await
                .ok()
                .flatten()
                .ok_or_else(|| AppError::bad_request("无法解析来源频道标识"))?;
            (pref, msg_id)
        }
        MessageSource::ChannelId {
            bare_channel_id,
            msg_id,
        } => {
            let bot_id = -(1_000_000_000_000i64 + bare_channel_id);
            let (_, pref) = dialogs.get(&bot_id).ok_or_else(|| {
                AppError::bad_request("无法访问私有来源频道，请确认当前账号已加入该频道")
            })?;
            (*pref, msg_id)
        }
    };

    let msgs = tokio::time::timeout(
        Duration::from_secs(20),
        client.get_messages_by_id(source_peer, &[msg_id]),
    )
    .await
    .map_err(|_| AppError::bad_request("读取转发来源消息超时"))?
    .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;

    let msg = msgs
        .into_iter()
        .next()
        .flatten()
        .ok_or_else(|| AppError::bad_request("频道消息不存在或不可访问"))?;

    match &msg.raw {
        tl::enums::Message::Empty(_) => {
            return Err(AppError::bad_request("频道消息不存在或不可访问"));
        }
        tl::enums::Message::Message(m) if m.noforwards => {
            return Err(AppError::bad_request("该频道消息禁止转发"));
        }
        _ => {}
    }

    Ok(ResolvedForward {
        source_peer,
        msg_id,
    })
}

pub enum SendOutcome {
    Sent(String),
    Stopped,
    DefinitiveFailure {
        note: String,
        auto_left: bool,
    },
    UncertainStop(String),
    FatalStop(String),
}

/// Send a photo message, reusing an account-scoped cached `Media` via `copy_media` when available
/// to avoid re-uploading identical bytes on every target (falls back to fresh upload if file_reference expired).
pub async fn send_photo_with_cache(
    client: &Client,
    target_peer: PeerRef,
    rendered_text: &str,
    parse_mode: &str,
    fname: &str,
    bytes: &[u8],
    cached: Option<&Media>,
) -> Result<Option<Media>, InvocationError> {
    if let Some(media) = cached {
        let msg_req = build_formatted_message(rendered_text, parse_mode).copy_media(media);
        match client.send_message(target_peer, msg_req).await {
            Ok(sent) => return Ok(sent.media().or_else(|| Some(media.clone()))),
            Err(InvocationError::Rpc(ref rpc))
                if rpc.name.contains("FILE_REFERENCE")
                    || rpc.name == "MEDIA_EMPTY"
                    || rpc.name == "PHOTO_INVALID" =>
            {
                // Reference expired or rejected; fall through to fresh upload below
            }
            Err(e) => return Err(e),
        }
    }
    let mut cursor = Cursor::new(bytes);
    let uploaded = client
        .upload_stream(&mut cursor, bytes.len(), fname.to_string())
        .await
        .map_err(InvocationError::Io)?;
    let sent = client
        .send_message(
            target_peer,
            build_formatted_message(rendered_text, parse_mode).photo(uploaded),
        )
        .await?;
    Ok(sent.media())
}

/// Send one broadcast message to `target_peer`, honoring server waits, rich text formatting,
/// multi-image pool rotation with `copy_media` reuse, drop-author forwarding, and optional auto-leaving.
#[allow(clippy::too_many_arguments)]
pub async fn send_broadcast_item<R>(
    client: &Client,
    account_id: &str,
    info: &JoinedGroupInfo,
    target_peer: PeerRef,
    content: &BroadcastContent,
    preloaded_images: &[(String, Vec<u8>)],
    image_seq: usize,
    photo_cache: &mut HashMap<usize, Media>,
    forward_src: Option<&ResolvedForward>,
    auto_leave: bool,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
    mut report_wait: R,
) -> SendOutcome
where
    R: FnMut(&str, u64),
{
    if info.is_broadcast && !info.can_post {
        return SendOutcome::DefinitiveFailure {
            note: "频道 · 当前账号没有发布消息权限".into(),
            auto_left: false,
        };
    }

    let tkey = info.id.to_string();

    let chosen_photo: Option<(usize, &str, &[u8])> = if content.kind == "photo" {
        if preloaded_images.is_empty() {
            return SendOutcome::FatalStop("待发送图片列表为空".into());
        }
        let idx = image_seq % preloaded_images.len();
        let (ref name, ref bytes) = preloaded_images[idx];
        Some((idx, name.as_str(), bytes.as_slice()))
    } else {
        None
    };

    let cached_media: Option<Media> = chosen_photo
        .as_ref()
        .and_then(|(idx, _, _)| photo_cache.get(idx).cloned());

    let rendered_text = if content.kind == "text" || content.kind == "photo" {
        render_spintax(&content.text)
    } else {
        String::new()
    };
    let parse_mode = content.parse_mode.as_str();
    let drop_author = content.drop_author;

    let send_res = request_with_wait(
        limiter,
        account_id,
        &tkey,
        cancel,
        &mut report_wait,
        || async {
            match content.kind.as_str() {
                "text" => client
                    .send_message(target_peer, build_formatted_message(&rendered_text, parse_mode))
                    .await
                    .map(|_| None),
                "photo" => {
                    let (_, fname, bytes) = chosen_photo.unwrap_or((0, "announcement.jpg", &[]));
                    send_photo_with_cache(
                        client,
                        target_peer,
                        &rendered_text,
                        parse_mode,
                        fname,
                        bytes,
                        cached_media.as_ref(),
                    )
                    .await
                }
                "forward" => {
                    // 安全判空，避免异常配置下 unwrap/expect 引发工作线程 panic
                    let Some(src) = forward_src else {
                        return Err(InvocationError::Dropped("转发源消息尚未解析"));
                    };
                    forward_message_with_options(client, target_peer, src, drop_author)
                        .await
                        .map(|_| None)
                }
                _ => Err(InvocationError::Dropped("unsupported content mode")),
            }
        },
    )
    .await;

    match send_res {
        Ok(maybe_media) => {
            if let (Some((idx, _, _)), Some(m)) = (chosen_photo, maybe_media) {
                photo_cache.insert(idx, m);
            }
            SendOutcome::Sent("Telegram 已确认发送".into())
        }
        Err(WaitOutcome::Stopped) => SendOutcome::Stopped,
        Err(WaitOutcome::Error(e)) => {
            let base = safe_invocation_error(&e);
            if is_uncertain_network_error(&e) {
                return SendOutcome::UncertainStop(format!(
                    "{base}；结果未知，可能已发送。为避免重复发送，该账号本任务已停止；请在 Telegram 核实后再操作。"
                ));
            }
            if crate::error::is_auth_invalid_error(&e) {
                return SendOutcome::FatalStop(base);
            }
            if matches!(&e, InvocationError::Rpc(rpc) if rpc.name == "PEER_FLOOD") {
                return SendOutcome::FatalStop(base);
            }
            if is_definitive_send_error(&e) {
                if auto_leave && !info.is_broadcast {
                    if info.is_creator {
                        return SendOutcome::DefinitiveFailure {
                            note: format!("{base}；当前账号为群主，未自动退出"),
                            auto_left: false,
                        };
                    }
                    let (leave_state, leave_note) =
                        leave_one_group(client, info, target_peer).await;
                    let suffix = match leave_state.as_str() {
                        "成功" => "；Telegram 已确认自动退出群聊".to_string(),
                        "结果未知" => "；退群结果未知，请核实，未重试".to_string(),
                        _ => format!("；自动退群失败：{leave_note}"),
                    };
                    return SendOutcome::DefinitiveFailure {
                        note: format!("{base}{suffix}"),
                        auto_left: leave_state == "成功",
                    };
                }
                return SendOutcome::DefinitiveFailure {
                    note: format!("{base}；本条未重试，保留群聊，继续下一个目标"),
                    auto_left: false,
                };
            }

            SendOutcome::DefinitiveFailure {
                note: format!("{base}；继续下一个目标"),
                auto_left: false,
            }
        }
    }
}
