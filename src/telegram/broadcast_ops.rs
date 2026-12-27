//! 批量群发单条投递与图片复用引擎。
//!
//! - 预加载本地配图字节流（经上传沙箱校验），首条上传后缓存 Telegram `Media` 句柄；
//! - 同账号后续群发直接复用 [`InputMessage::copy_media`] 免重复上传，遇到 `FILE_REFERENCE_*` 过期时自动回退重传；
//! - 支持 Markdown / HTML 富文本解析以及隐藏原频道来源的复制转发模式。

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

use grammers_client::Client;
use grammers_client::media::{InputMedia, Media};
use grammers_client::message::InputMessage;
use grammers_mtsender::InvocationError;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use rand::Rng;
use tokio_util::sync::CancellationToken;

use crate::error::{
    AppError, AppResult, is_account_frozen_error, is_auth_invalid_error, is_definitive_send_error,
    is_peer_flood_error, is_uncertain_network_error, safe_invocation_error,
    should_auto_leave_on_send_error,
};
use crate::models::{BroadcastContent, JoinedGroupInfo};
use crate::telegram::group_ops::leave_one_group;
use crate::telegram::limiter::{BroadcastLimiter, PolicyWaitOutcome, request_with_wait_policy};
use crate::telegram::parser::{
    MessageSource, TELEGRAM_MAX_CAPTION_UTF16, TELEGRAM_MAX_TEXT_UTF16, TemplateContext,
    parse_message_link, render_message_template_for_mode, truncate_telegram_text,
};

/// 从 `grammers_client::Client::upload_stream` 返回的 `io::Error` 中解包还原底层 `InvocationError`
/// （如 `FLOOD_WAIT`、`AUTH_KEY_UNREGISTERED`、`FROZEN_*`），避免被误判为普通网络 I/O 异常或 `UncertainStop`。
pub fn unwrap_upload_stream_error(err: std::io::Error) -> InvocationError {
    if err.get_ref().is_some_and(|e| e.is::<InvocationError>()) {
        if let Some(inner) = err.into_inner() {
            if let Ok(inv) = inner.downcast::<InvocationError>() {
                return *inv;
            }
        }
        return InvocationError::Dropped("上传媒体流底层协议异常");
    }
    InvocationError::Io(err)
}

#[derive(Debug, Clone)]
pub struct ResolvedForward {
    pub source_peer: PeerRef,
    pub msg_id: i32,
}

fn build_formatted_with_limit(text: &str, parse_mode: &str, max_utf16: usize) -> InputMessage {
    let safe = truncate_telegram_text(text, max_utf16);
    // 若触发了超长截断，在 HTML/Markdown 模式下回退为纯文本，防止截断到未闭合标签导致 ENTITY_BOUNDS_INVALID
    let effective_mode = if matches!(safe, Cow::Owned(_)) {
        String::from("plain")
    } else {
        parse_mode.trim().to_ascii_lowercase()
    };
    let s = safe.as_ref();
    match effective_mode.as_str() {
        "markdown" => {
            // 防止 grammers-client 0.12 在解析畸形 `tg://user?id=非数字` 链接时 panic 击穿后台任务
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                InputMessage::new().markdown(s)
            }))
            .unwrap_or_else(|_| InputMessage::new().text(s))
        }
        "html" => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            InputMessage::new().html(s)
        }))
        .unwrap_or_else(|_| InputMessage::new().text(s)),
        _ => InputMessage::new().text(s),
    }
}

/// Build an `InputMessage` honoring plain / markdown / html parse mode, guarded by Telegram's 4096 UTF-16 limit.
pub fn build_formatted_message(text: &str, parse_mode: &str) -> InputMessage {
    build_formatted_with_limit(text, parse_mode, TELEGRAM_MAX_TEXT_UTF16)
}

/// Build a media caption `InputMessage`, guarded by Telegram's 1024 UTF-16 caption limit.
pub fn build_formatted_caption(text: &str, parse_mode: &str) -> InputMessage {
    build_formatted_with_limit(text, parse_mode, TELEGRAM_MAX_CAPTION_UTF16)
}

/// Apply optional `no_webpage` (disable link preview) and `silent` (no notification sound) flags.
pub fn apply_message_options(mut msg: InputMessage, no_webpage: bool, silent: bool) -> InputMessage {
    if no_webpage {
        msg = msg.link_preview(false);
    }
    if silent {
        msg = msg.silent(true);
    }
    msg
}

/// 从 Telegram `Updates` 响应中精准提取本端新发出消息的 `msg_id`（用于发新删旧覆盖模式与定时自毁）。
/// 优先按 `random_ids` 精确匹配 `Update::MessageId`，其次仅接受己方发出的（`msg.out == true`）新消息事件，
/// 杜绝活跃大群并发推送他人的入站消息时误把他人消息 ID 当作己方消息撤回。
pub(crate) fn extract_sent_msg_id_from_updates(
    updates: &tl::enums::Updates,
    random_ids: &[i64],
) -> Option<i32> {
    let inspect_list = |list: &[tl::enums::Update]| -> Option<i32> {
        // 1. 最精确：命中本次请求携带的 random_id 对应的 Update::MessageId
        if !random_ids.is_empty() {
            if let Some(id) = list.iter().find_map(|u| match u {
                tl::enums::Update::MessageId(m) if random_ids.contains(&m.random_id) => Some(m.id),
                _ => None,
            }) {
                return Some(id);
            }
        }
        // 2. 次优：未传 random_id 时匹配首个 Update::MessageId
        if let Some(id) = list.iter().find_map(|u| match u {
            tl::enums::Update::MessageId(m) => Some(m.id),
            _ => None,
        }) {
            return Some(id);
        }
        // 3. 兜底：仅接受己方发出的 NewMessage / NewChannelMessage（msg.out == true）
        list.iter().find_map(|u| match u {
            tl::enums::Update::NewMessage(m) => match &m.message {
                tl::enums::Message::Message(msg) if msg.out => Some(msg.id),
                _ => None,
            },
            tl::enums::Update::NewChannelMessage(m) => match &m.message {
                tl::enums::Message::Message(msg) if msg.out => Some(msg.id),
                _ => None,
            },
            _ => None,
        })
    };
    match updates {
        tl::enums::Updates::UpdateShortSentMessage(s) => Some(s.id),
        tl::enums::Updates::Updates(u) => inspect_list(&u.updates),
        tl::enums::Updates::Combined(u) => inspect_list(&u.updates),
        _ => None,
    }
}

/// Forward a single message, optionally dropping original attribution (`drop_author`),
/// sending silently (`silent`), and/or posting into a specific forum topic (`top_msg_id`),
/// returning the newly sent `msg_id` if known.
pub async fn forward_message_with_options(
    client: &Client,
    target_peer: PeerRef,
    src: &ResolvedForward,
    drop_author: bool,
    top_msg_id: Option<i32>,
    silent: bool,
) -> Result<Option<i32>, InvocationError> {
    forward_messages_batch_with_options(
        client,
        target_peer,
        src.source_peer,
        &[src.msg_id],
        drop_author,
        top_msg_id,
        silent,
    )
    .await
}

/// 批量原生转发同一源频道的一条或多条消息（支持相册组 `grouped_id` 合并转发、无痕去来源、话题 ID 与静默发送）。
pub async fn forward_messages_batch_with_options(
    client: &Client,
    target_peer: PeerRef,
    source_peer: PeerRef,
    msg_ids: &[i32],
    drop_author: bool,
    top_msg_id: Option<i32>,
    silent: bool,
) -> Result<Option<i32>, InvocationError> {
    if msg_ids.is_empty() {
        return Ok(None);
    }
    if !drop_author && top_msg_id.is_none() && !silent {
        let msgs = client
            .forward_messages(target_peer, msg_ids, source_peer)
            .await?;
        let sent_id = msgs.into_iter().flatten().next().map(|m| m.id());
        return Ok(sent_id);
    }
    let random_id: Vec<i64> = (0..msg_ids.len()).map(|_| rand::rng().random()).collect();
    let req = tl::functions::messages::ForwardMessages {
        silent,
        background: false,
        with_my_score: false,
        drop_author,
        drop_media_captions: false,
        noforwards: false,
        allow_paid_floodskip: false,
        from_ephemeral: false,
        from_peer: source_peer.into(),
        id: msg_ids.to_vec(),
        random_id: random_id.clone(),
        to_peer: target_peer.into(),
        top_msg_id,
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
    let updates = client.invoke(&req).await?;
    Ok(extract_sent_msg_id_from_updates(&updates, &random_id))
}

/// 清洗待发送附件文件名：仅保留安全基名、去除路径分隔符与控制字符并限制在 128 字符以内。
pub(crate) fn sanitize_attachment_filename(raw: &str, fallback: &str) -> String {
    let base = raw
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\0' | '/' | '\\'))
        .take(128)
        .collect::<String>();
    let cleaned = base.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        fallback.to_string()
    } else {
        cleaned.to_string()
    }
}

/// Pre-load configured photo pool OR single document/video file, enforcing strict sandbox containment under `uploads_dir`.
pub async fn preload_content_images(
    uploads_dir: &Path,
    content: &BroadcastContent,
) -> AppResult<Vec<(String, Vec<u8>)>> {
    const MAX_SINGLE_FILE_BYTES: u64 = 25 * 1024 * 1024;
    const MAX_POOL_TOTAL_BYTES: u64 = 100 * 1024 * 1024;
    if content.kind == "document" {
        let raw_path = content
            .file_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::bad_request("未配置待发送视频或文档附件"))?;
        let safe_path = crate::config::resolve_safe_upload_path(uploads_dir, raw_path)?;
        let meta = tokio::fs::metadata(&safe_path)
            .await
            .map_err(|e| AppError::bad_request(format!("无法读取待发送附件信息: {e}")))?;
        if meta.len() == 0 {
            return Err(AppError::bad_request("待发送附件为空文件，请重新上传"));
        }
        if meta.len() > MAX_SINGLE_FILE_BYTES {
            return Err(AppError::bad_request("待发送附件超过 25 MB 上限，请压缩后重新上传"));
        }
        let bytes = tokio::fs::read(&safe_path)
            .await
            .map_err(|e| AppError::bad_request(format!("无法读取待发送附件: {e}")))?;
        let disk_fallback = safe_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("attachment.bin");
        let fname = sanitize_attachment_filename(&content.file_name, disk_fallback);
        return Ok(vec![(fname, bytes)]);
    }
    if content.kind != "photo" {
        return Ok(Vec::new());
    }
    let mut seen_paths = std::collections::HashSet::new();
    let mut paths: Vec<String> = content
        .image_paths
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_paths.insert(s.clone()))
        .take(20)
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
    let mut total_bytes: u64 = 0;
    for (idx, p) in paths.iter().enumerate() {
        let safe_path = crate::config::resolve_safe_upload_path(uploads_dir, p)?;
        let meta = tokio::fs::metadata(&safe_path)
            .await
            .map_err(|e| AppError::bad_request(format!("无法读取待发送图片信息: {e}")))?;
        if meta.len() == 0 {
            return Err(AppError::bad_request("待发送图片为空文件，请重新上传"));
        }
        if meta.len() > MAX_SINGLE_FILE_BYTES {
            return Err(AppError::bad_request("待发送图片超过 25 MB 上限，请重新上传"));
        }
        total_bytes = total_bytes.saturating_add(meta.len());
        if total_bytes > MAX_POOL_TOTAL_BYTES {
            return Err(AppError::bad_request(
                "图片轮播池总大小超过 100 MB 安全上限，请减少图片数量或压缩体积",
            ));
        }
        let bytes = tokio::fs::read(&safe_path)
            .await
            .map_err(|e| AppError::bad_request(format!("无法读取待发送图片文件: {e}")))?;
        let fallback = format!("announcement_{}.jpg", idx + 1);
        let raw_name = safe_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let fname = sanitize_attachment_filename(raw_name, &fallback);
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
            let protected = match &peer {
                grammers_client::peer::Peer::Channel(ch) => ch.raw.noforwards,
                grammers_client::peer::Peer::Group(g) => match &g.raw {
                    tl::enums::Chat::Channel(ch) => ch.noforwards,
                    tl::enums::Chat::Chat(ch) => ch.noforwards,
                    _ => false,
                },
                _ => false,
            };
            if protected {
                return Err(AppError::bad_request("该来源频道/群组已开启内容保护，禁止转发"));
            }
            let pref = tokio::time::timeout(Duration::from_secs(10), peer.to_ref())
                .await
                .map_err(|_| AppError::bad_request("解析来源频道标识超时"))?
                .ok()
                .flatten()
                .ok_or_else(|| AppError::bad_request("无法解析来源频道标识"))?;
            (pref, msg_id)
        }
        MessageSource::ChannelId {
            bare_channel_id,
            msg_id,
        } => {
            let bot_id = bare_channel_id
                .checked_add(1_000_000_000_000i64)
                .and_then(i64::checked_neg)
                .ok_or_else(|| AppError::bad_request("私有来源频道编号超出合法范围"))?;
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
        tl::enums::Message::Service(_) => {
            return Err(AppError::bad_request(
                "该编号对应的是系统服务消息（如修改群名、置顶等通知），Telegram 不支持转发，请选择普通内容消息",
            ));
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
    Sent {
        note: String,
        /// 已发送成功的全部消息 ID（单条消息为 1 项，多图相册为完整相册全部消息 ID，确保覆盖撤回与定时自毁全量清理不残留）
        msg_ids: Vec<i32>,
    },
    Stopped,
    /// 该群触发长时慢速模式（超过内联等待阈值），本条延后/跳过以防阻塞该账号其余目标群
    SlowModeDeferred {
        wait_secs: u64,
    },
    DefinitiveFailure {
        note: String,
        auto_left: bool,
        /// 是否属于整群级确定性禁言/封禁/无发言权限（用于写入跨模块 7 日「账号 × 群」禁言账本）
        write_blocked: bool,
    },
    UncertainStop(String),
    FatalStop(String),
}

/// 为底层 `tl::enums::InputMedia` 设置或清除剧透模糊遮罩（Spoiler），支持已缓存句柄与新上传图片/视频/文档。
pub(crate) fn apply_input_media_spoiler(
    media: tl::enums::InputMedia,
    spoiler: bool,
) -> tl::enums::InputMedia {
    if !spoiler {
        return media;
    }
    match media {
        tl::enums::InputMedia::Photo(mut p) => {
            p.spoiler = true;
            tl::enums::InputMedia::Photo(p)
        }
        tl::enums::InputMedia::UploadedPhoto(mut p) => {
            p.spoiler = true;
            tl::enums::InputMedia::UploadedPhoto(p)
        }
        tl::enums::InputMedia::Document(mut d) => {
            d.spoiler = true;
            tl::enums::InputMedia::Document(d)
        }
        tl::enums::InputMedia::UploadedDocument(mut d) => {
            d.spoiler = true;
            tl::enums::InputMedia::UploadedDocument(d)
        }
        other => other,
    }
}

/// 按 `parse_mode` 与 1024 UTF-16 配文上限构造相册单项 `InputMedia`（防畸形 Markdown/HTML 触发 panic）。
fn build_formatted_album_item(text: &str, parse_mode: &str) -> InputMedia {
    let safe = truncate_telegram_text(text, TELEGRAM_MAX_CAPTION_UTF16);
    let effective_mode = if matches!(safe, Cow::Owned(_)) {
        String::from("plain")
    } else {
        parse_mode.trim().to_ascii_lowercase()
    };
    let s = safe.as_ref();
    match effective_mode.as_str() {
        "markdown" => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            InputMedia::new().markdown(s)
        }))
        .unwrap_or_else(|_| InputMedia::new().caption(s)),
        "html" => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            InputMedia::new().html(s)
        }))
        .unwrap_or_else(|_| InputMedia::new().caption(s)),
        _ => InputMedia::new().caption(s),
    }
}

/// Send a photo message, reusing an account-scoped cached `Media` via `copy_media` when available
/// to avoid re-uploading identical bytes on every target (falls back to fresh upload if file_reference expired).
/// Supports optional `reply_to_id` (message quote or forum topic `top_msg_id`) and returns `(sent_msg_id, media)`.
#[allow(clippy::too_many_arguments)]
pub async fn send_photo_with_cache(
    client: &Client,
    target_peer: PeerRef,
    rendered_text: &str,
    parse_mode: &str,
    fname: &str,
    bytes: &[u8],
    cached: Option<&Media>,
    reply_to_id: Option<i32>,
    no_webpage: bool,
    silent: bool,
) -> Result<(i32, Option<Media>), InvocationError> {
    send_photo_with_cache_opts(
        client,
        target_peer,
        rendered_text,
        parse_mode,
        fname,
        bytes,
        cached,
        reply_to_id,
        no_webpage,
        silent,
        false,
    )
    .await
}

/// 支持可选剧透遮罩（`spoiler`）的单图缓存复用投递函数。
#[allow(clippy::too_many_arguments)]
pub async fn send_photo_with_cache_opts(
    client: &Client,
    target_peer: PeerRef,
    rendered_text: &str,
    parse_mode: &str,
    fname: &str,
    bytes: &[u8],
    cached: Option<&Media>,
    reply_to_id: Option<i32>,
    no_webpage: bool,
    silent: bool,
    spoiler: bool,
) -> Result<(i32, Option<Media>), InvocationError> {
    if let Some(media) = cached {
        let base_msg = build_formatted_caption(rendered_text, parse_mode);
        let with_media = if spoiler {
            match media.to_raw_input_media() {
                Some(raw) => base_msg.media(apply_input_media_spoiler(raw, true)),
                None => base_msg.copy_media(media),
            }
        } else {
            base_msg.copy_media(media)
        };
        let mut msg_req = apply_message_options(with_media, no_webpage, silent);
        if reply_to_id.is_some() {
            msg_req = msg_req.reply_to(reply_to_id);
        }
        match client.send_message(target_peer, msg_req).await {
            Ok(sent) => return Ok((sent.id(), sent.media().or_else(|| Some(media.clone())))),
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
        .map_err(unwrap_upload_stream_error)?;
    let base_msg = build_formatted_caption(rendered_text, parse_mode);
    let with_media = if spoiler {
        base_msg.media(tl::enums::InputMedia::UploadedPhoto(
            tl::types::InputMediaUploadedPhoto {
                spoiler: true,
                file: uploaded.raw,
                stickers: None,
                ttl_seconds: None,
                live_photo: false,
                video: None,
            },
        ))
    } else {
        base_msg.photo(uploaded)
    };
    let mut msg_req = apply_message_options(with_media, no_webpage, silent);
    if reply_to_id.is_some() {
        msg_req = msg_req.reply_to(reply_to_id);
    }
    let sent = client.send_message(target_peer, msg_req).await?;
    Ok((sent.id(), sent.media()))
}

/// 渲染并校验广播/试投投票的动态变量与 Spintax 结果：
/// - 严格按 Telegram 协议 UTF-16 码元上限裁剪问题（255）与选项（100），避免含代理对表情时触发 `POLL_QUESTION_INVALID` / `POLL_OPTION_INVALID`；
/// - 知识问答模式（Quiz）严格保留非空选项索引，拦截渲染为空或渲染后重名的选项，杜绝 `correct_option` 静默偏移错指答案；
/// - 普通投票模式自动对大小写无关的重复渲染选项保序去重（避免 Spintax 碰撞触发 `POLL_OPTION_DUPLICATE`），去重后少于 2 项时明确报错。
pub fn render_validated_poll_content(
    poll: &crate::models::BroadcastPollConfig,
    ctx: &TemplateContext<'_>,
) -> AppResult<(String, Vec<String>)> {
    let raw_q = render_message_template_for_mode(&poll.question, ctx, "plain");
    let q = truncate_telegram_text(raw_q.trim(), 255).trim().to_string();
    if q.is_empty() {
        return Err(AppError::bad_request(
            "渲染后的投票问题为空（请检查动态变量或 Spintax 模板）",
        ));
    }
    let configured_opts: Vec<&str> = poll
        .options
        .iter()
        .map(|o| o.trim())
        .filter(|o| !o.is_empty())
        .take(10)
        .collect();
    let mut opts: Vec<String> = Vec::with_capacity(configured_opts.len());
    let mut seen_lower = std::collections::HashSet::new();
    for raw_opt in configured_opts {
        let rendered = render_message_template_for_mode(raw_opt, ctx, "plain");
        let clean = truncate_telegram_text(rendered.trim(), 100)
            .trim()
            .to_string();
        if clean.is_empty() {
            if poll.quiz {
                return Err(AppError::bad_request(
                    "知识问答模式下有选项渲染结果为空（请检查动态变量或 Spintax 模板）",
                ));
            }
            continue;
        }
        let key = clean.to_lowercase();
        if !seen_lower.insert(key) {
            if poll.quiz {
                return Err(AppError::bad_request(format!(
                    "知识问答模式下渲染后的选项存在重复内容：「{clean}」"
                )));
            }
            continue;
        }
        opts.push(clean);
    }
    if opts.len() < 2 {
        return Err(AppError::bad_request(
            "渲染后的有效且不重复投票选项不足 2 个（请检查选项模板或 Spintax 语法）",
        ));
    }
    if poll.quiz && poll.correct_option.is_none_or(|idx| idx >= opts.len()) {
        return Err(AppError::bad_request(
            "知识问答模式（Quiz）的正确答案索引超出有效选项范围",
        ));
    }
    Ok((q, opts))
}

/// 渲染知识问答（Quiz）的答案解析说明中的动态变量与 Spintax，并按 Telegram 200 UTF-16 码元上限安全裁剪。
pub fn render_poll_solution(
    poll: &crate::models::BroadcastPollConfig,
    ctx: &TemplateContext<'_>,
) -> String {
    if !poll.quiz {
        return String::new();
    }
    let raw = poll.solution.trim();
    if raw.is_empty() {
        return String::new();
    }
    let rendered = render_message_template_for_mode(raw, ctx, "plain");
    truncate_telegram_text(rendered.trim(), 200)
        .trim()
        .to_string()
}

/// 按 Telegram 1024 UTF-16 配文上限解析相册首图富文本配文及实体（防畸形 Markdown/HTML 触发 panic，并过滤无法本地补齐 access_hash 的 `MentionName` 实体）。
pub(crate) fn parse_album_caption_entities(
    text: &str,
    parse_mode: &str,
) -> (String, Option<Vec<tl::enums::MessageEntity>>) {
    let safe = truncate_telegram_text(text, TELEGRAM_MAX_CAPTION_UTF16);
    let effective_mode = if matches!(safe, Cow::Owned(_)) {
        String::from("plain")
    } else {
        parse_mode.trim().to_ascii_lowercase()
    };
    let s = safe.as_ref();
    let (plain, entities) = match effective_mode.as_str() {
        "markdown" => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            grammers_client::parsers::parse_markdown_message(s)
        }))
        .unwrap_or_else(|_| (s.to_string(), Vec::new())),
        "html" => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            grammers_client::parsers::parse_html_message(s)
        }))
        .unwrap_or_else(|_| (s.to_string(), Vec::new())),
        _ => (s.to_string(), Vec::new()),
    };
    let filtered: Vec<tl::enums::MessageEntity> = entities
        .into_iter()
        .filter(|e| !matches!(e, tl::enums::MessageEntity::MentionName(_)))
        .collect();
    let ents = if filtered.is_empty() {
        None
    } else {
        Some(filtered)
    };
    (plain, ents)
}

/// 从 `messages.SendMultiMedia` 返回的 `Updates`（兼容 `Updates` 与 `Combined`）中提取全部相册消息 ID 与最新 `Media` 句柄。
pub(crate) fn extract_album_sent_from_updates(
    random_ids: &[i64],
    updates: &tl::enums::Updates,
) -> (Vec<i32>, Vec<(usize, Media)>) {
    let update_list: &[tl::enums::Update] = match updates {
        tl::enums::Updates::Updates(u) => &u.updates,
        tl::enums::Updates::Combined(u) => &u.updates,
        _ => &[],
    };
    let mut rnd_to_id: HashMap<i64, i32> = HashMap::new();
    let mut id_to_media: HashMap<i32, Option<Media>> = HashMap::new();
    let mut outgoing_ids: std::collections::HashSet<i32> = std::collections::HashSet::new();
    for u in update_list {
        match u {
            tl::enums::Update::MessageId(m) => {
                rnd_to_id.insert(m.random_id, m.id);
            }
            tl::enums::Update::NewMessage(m) => {
                if let tl::enums::Message::Message(msg) = &m.message {
                    let med = msg.media.clone().and_then(Media::from_raw);
                    id_to_media.insert(msg.id, med);
                    if msg.out {
                        outgoing_ids.insert(msg.id);
                    }
                }
            }
            tl::enums::Update::NewChannelMessage(m) => {
                if let tl::enums::Message::Message(msg) = &m.message {
                    let med = msg.media.clone().and_then(Media::from_raw);
                    id_to_media.insert(msg.id, med);
                    if msg.out {
                        outgoing_ids.insert(msg.id);
                    }
                }
            }
            _ => {}
        }
    }
    let mut sent_ids = Vec::with_capacity(random_ids.len());
    let mut fresh_media = Vec::new();
    for (idx, rnd) in random_ids.iter().enumerate() {
        if let Some(&mid) = rnd_to_id.get(rnd) {
            sent_ids.push(mid);
            if let Some(Some(med)) = id_to_media.remove(&mid) {
                fresh_media.push((idx, med));
            }
        }
    }
    if sent_ids.is_empty() && !outgoing_ids.is_empty() {
        let mut fallback: Vec<(i32, Option<Media>)> = id_to_media
            .into_iter()
            .filter(|(id, _)| outgoing_ids.contains(id))
            .collect();
        fallback.sort_by_key(|(id, _)| *id);
        for (idx, (mid, med)) in fallback.into_iter().enumerate() {
            sent_ids.push(mid);
            if let Some(m) = med {
                fresh_media.push((idx, m));
            }
        }
    }
    (sent_ids, fresh_media)
}

/// 将 2–10 张配图合并为单条 Telegram 原生相册组（`SendMultiMedia`）发出，支持按账号索引复用已上传 `Media` 缓存、
/// 仅首图附带富文本配文、论坛子话题 `reply_to_id`、静默无声（`silent`）与可选剧透遮罩（`spoiler`，首传即生效），遇到 `FILE_REFERENCE` 过期自动重传。
#[allow(clippy::too_many_arguments)]
pub async fn send_photo_album_with_cache(
    client: &Client,
    target_peer: PeerRef,
    rendered_text: &str,
    parse_mode: &str,
    images: &[(String, Vec<u8>)],
    cached_map: &HashMap<usize, Media>,
    reply_to_id: Option<i32>,
    silent: bool,
    spoiler: bool,
) -> Result<(Vec<i32>, Vec<(usize, Media)>), InvocationError> {
    let slice = if images.len() > 10 {
        &images[..10]
    } else {
        images
    };
    if slice.is_empty() {
        return Err(InvocationError::Dropped("相册配图列表为空"));
    }

    for attempt in 0..2 {
        let use_cache = attempt == 0;
        let mut resolved_raws: Vec<(usize, tl::enums::InputMedia)> = Vec::with_capacity(slice.len());
        let mut uploaded_cache: HashMap<usize, Media> = HashMap::new();
        let mut used_any_cache = false;
        for (idx, (fname, bytes)) in slice.iter().enumerate() {
            let cached_raw = if use_cache {
                cached_map.get(&idx).and_then(|m| m.to_raw_input_media())
            } else {
                None
            };
            if let Some(raw) = cached_raw {
                used_any_cache = true;
                resolved_raws.push((idx, apply_input_media_spoiler(raw, spoiler)));
            } else {
                let mut cursor = Cursor::new(bytes.as_slice());
                let uploaded = client
                    .upload_stream(&mut cursor, bytes.len(), fname.clone())
                    .await
                    .map_err(unwrap_upload_stream_error)?;
                let raw_uploaded = tl::enums::InputMedia::UploadedPhoto(
                    tl::types::InputMediaUploadedPhoto {
                        spoiler,
                        file: uploaded.raw,
                        stickers: None,
                        ttl_seconds: None,
                        live_photo: false,
                        video: None,
                    },
                );
                // 先通过 `client.upload_media` 解析为 `InputMedia::Photo` 再重新施加 `spoiler` 标志：
                // 修复 grammers-client `send_album` 内部调用 `Media::to_raw_input_media()` 硬编码 `spoiler: false` 导致首传剧透遮罩丢失的问题，
                // 同时为 `SendMultiMedia`（silent 模式）准备好已解析媒体句柄。
                let final_raw = if let Some(med) = client.upload_media(target_peer, raw_uploaded.clone()).await? {
                    let raw_photo = med
                        .to_raw_input_media()
                        .map(|r| apply_input_media_spoiler(r, spoiler))
                        .unwrap_or(raw_uploaded);
                    uploaded_cache.insert(idx, med);
                    raw_photo
                } else {
                    raw_uploaded
                };
                resolved_raws.push((idx, final_raw));
            }
        }

        let send_res: Result<(Vec<i32>, Vec<(usize, Media)>), InvocationError> = if silent {
            let (first_caption, first_entities) =
                parse_album_caption_entities(rendered_text, parse_mode);
            let mut random_ids = Vec::with_capacity(resolved_raws.len());
            let mut multi_media = Vec::with_capacity(resolved_raws.len());
            for (pos, (_idx, raw_media)) in resolved_raws.into_iter().enumerate() {
                let rid: i64 = rand::rng().random();
                random_ids.push(rid);
                let (message, entities) = if pos == 0 {
                    (first_caption.clone(), first_entities.clone())
                } else {
                    (String::new(), None)
                };
                multi_media.push(tl::enums::InputSingleMedia::Media(
                    tl::types::InputSingleMedia {
                        media: raw_media,
                        random_id: rid,
                        message,
                        entities,
                    },
                ));
            }
            let reply_to = reply_to_id.map(|reply_to_msg_id| {
                tl::enums::InputReplyTo::Message(tl::types::InputReplyToMessage {
                    reply_to_msg_id,
                    top_msg_id: None,
                    reply_to_peer_id: None,
                    quote_text: None,
                    quote_entities: None,
                    quote_offset: None,
                    monoforum_peer_id: None,
                    todo_item_id: None,
                    poll_option: None,
                    quote_rich: None,
                })
            });
            let req = tl::functions::messages::SendMultiMedia {
                silent: true,
                background: false,
                clear_draft: false,
                peer: target_peer.into(),
                reply_to,
                schedule_date: None,
                multi_media,
                send_as: None,
                noforwards: false,
                update_stickersets_order: false,
                invert_media: false,
                quick_reply_shortcut: None,
                effect: None,
                allow_paid_floodskip: false,
                allow_paid_stars: None,
            };
            client.invoke(&req).await.map(|updates| {
                let (sent_ids, mut fresh_media) =
                    extract_album_sent_from_updates(&random_ids, &updates);
                let covered: std::collections::HashSet<usize> =
                    fresh_media.iter().map(|(i, _)| *i).collect();
                for (idx, med) in uploaded_cache {
                    if !covered.contains(&idx) {
                        fresh_media.push((idx, med));
                    }
                }
                (sent_ids, fresh_media)
            })
        } else {
            let mut items: Vec<InputMedia> = Vec::with_capacity(resolved_raws.len());
            for (pos, (_idx, raw_media)) in resolved_raws.into_iter().enumerate() {
                let mut item = if pos == 0 {
                    let mut first = build_formatted_album_item(rendered_text, parse_mode);
                    if reply_to_id.is_some() {
                        first = first.reply_to(reply_to_id);
                    }
                    first
                } else {
                    InputMedia::new()
                };
                item = item.media(raw_media);
                items.push(item);
            }
            client.send_album(target_peer, items).await.map(|sent_msgs| {
                let mut sent_ids = Vec::with_capacity(sent_msgs.len());
                let mut fresh_media = Vec::new();
                let mut covered = std::collections::HashSet::new();
                for (idx, maybe_msg) in sent_msgs.into_iter().enumerate() {
                    if let Some(m) = maybe_msg {
                        sent_ids.push(m.id());
                        if let Some(med) = m.media() {
                            covered.insert(idx);
                            fresh_media.push((idx, med));
                        }
                    }
                }
                for (idx, med) in uploaded_cache {
                    if !covered.contains(&idx) {
                        fresh_media.push((idx, med));
                    }
                }
                (sent_ids, fresh_media)
            })
        };

        match send_res {
            Ok(res) => return Ok(res),
            Err(InvocationError::Rpc(ref rpc))
                if used_any_cache
                    && (rpc.name.contains("FILE_REFERENCE")
                        || rpc.name == "MEDIA_EMPTY"
                        || rpc.name == "PHOTO_INVALID") =>
            {
                // 缓存引用过期，下一轮跳过缓存全部重传
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err(InvocationError::Dropped("相册发送重试失败"))
}

/// Send a video / PDF / document message, reusing an account-scoped cached `Media` via `copy_media`
/// to avoid re-uploading large files across targets (falls back to fresh upload if `FILE_REFERENCE` expired).
#[allow(clippy::too_many_arguments)]
pub async fn send_document_with_cache(
    client: &Client,
    target_peer: PeerRef,
    rendered_text: &str,
    parse_mode: &str,
    fname: &str,
    bytes: &[u8],
    cached: Option<&Media>,
    reply_to_id: Option<i32>,
    no_webpage: bool,
    silent: bool,
) -> Result<(i32, Option<Media>), InvocationError> {
    send_document_with_cache_opts(
        client,
        target_peer,
        rendered_text,
        parse_mode,
        fname,
        bytes,
        cached,
        reply_to_id,
        no_webpage,
        silent,
        false,
    )
    .await
}

/// 支持可选剧透遮罩（`spoiler`）的视频/文档附件缓存复用投递函数。
#[allow(clippy::too_many_arguments)]
pub async fn send_document_with_cache_opts(
    client: &Client,
    target_peer: PeerRef,
    rendered_text: &str,
    parse_mode: &str,
    fname: &str,
    bytes: &[u8],
    cached: Option<&Media>,
    reply_to_id: Option<i32>,
    no_webpage: bool,
    silent: bool,
    spoiler: bool,
) -> Result<(i32, Option<Media>), InvocationError> {
    if let Some(media) = cached {
        let base_msg = build_formatted_caption(rendered_text, parse_mode);
        let with_media = if spoiler {
            match media.to_raw_input_media() {
                Some(raw) => base_msg.media(apply_input_media_spoiler(raw, true)),
                None => base_msg.copy_media(media),
            }
        } else {
            base_msg.copy_media(media)
        };
        let mut msg_req = apply_message_options(with_media, no_webpage, silent);
        if reply_to_id.is_some() {
            msg_req = msg_req.reply_to(reply_to_id);
        }
        match client.send_message(target_peer, msg_req).await {
            Ok(sent) => return Ok((sent.id(), sent.media().or_else(|| Some(media.clone())))),
            Err(InvocationError::Rpc(ref rpc))
                if rpc.name.contains("FILE_REFERENCE")
                    || rpc.name == "MEDIA_EMPTY"
                    || rpc.name == "DOCUMENT_INVALID" =>
            {
                // Reference expired; re-upload below
            }
            Err(e) => return Err(e),
        }
    }
    let mut cursor = Cursor::new(bytes);
    let uploaded = client
        .upload_stream(&mut cursor, bytes.len(), fname.to_string())
        .await
        .map_err(unwrap_upload_stream_error)?;
    let base_msg = build_formatted_caption(rendered_text, parse_mode);
    let with_media = if spoiler {
        let mime_type = mime_guess::from_path(fname)
            .first_or_octet_stream()
            .essence_str()
            .to_string();
        base_msg.media(tl::enums::InputMedia::UploadedDocument(
            tl::types::InputMediaUploadedDocument {
                nosound_video: false,
                force_file: false,
                spoiler: true,
                file: uploaded.raw,
                thumb: None,
                mime_type,
                attributes: vec![tl::enums::DocumentAttribute::Filename(
                    tl::types::DocumentAttributeFilename {
                        file_name: fname.to_string(),
                    },
                )],
                stickers: None,
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
            },
        ))
    } else {
        base_msg.document(uploaded)
    };
    let mut msg_req = apply_message_options(with_media, no_webpage, silent);
    if reply_to_id.is_some() {
        msg_req = msg_req.reply_to(reply_to_id);
    }
    let sent = client.send_message(target_peer, msg_req).await?;
    Ok((sent.id(), sent.media()))
}

/// 构造 Telegram 原生投票/问答（`InputMedia::Poll`）协议载体；在广播频道中自动降级为匿名投票防报错。
pub(crate) fn build_input_media_poll(
    poll: &crate::models::BroadcastPollConfig,
    rendered_question: &str,
    rendered_options: &[String],
    force_anonymous: bool,
) -> tl::enums::InputMedia {
    let q_text = truncate_telegram_text(rendered_question.trim(), 255)
        .trim()
        .to_string();
    let answers: Vec<tl::enums::PollAnswer> = rendered_options
        .iter()
        .enumerate()
        .take(10)
        .map(|(idx, opt)| {
            tl::enums::PollAnswer::Answer(tl::types::PollAnswer {
                text: tl::enums::TextWithEntities::Entities(tl::types::TextWithEntities {
                    text: truncate_telegram_text(opt.trim(), 100).trim().to_string(),
                    entities: Vec::new(),
                }),
                option: idx.to_string().into_bytes(),
                media: None,
                added_by: None,
                date: None,
            })
        })
        .collect();
    let public_voters = if force_anonymous {
        false
    } else {
        poll.public_voters
    };
    let multiple_choice = if poll.quiz { false } else { poll.multiple_choice };
    let correct_answers = if poll.quiz {
        poll.correct_option
            .filter(|&idx| idx < answers.len())
            .map(|idx| vec![idx as i32])
    } else {
        None
    };
    let solution = if poll.quiz {
        let s = poll.solution.trim();
        if s.is_empty() {
            None
        } else {
            Some(truncate_telegram_text(s, 200).trim().to_string())
        }
    } else {
        None
    };
    tl::enums::InputMedia::Poll(Box::new(tl::types::InputMediaPoll {
        poll: tl::enums::Poll::Poll(tl::types::Poll {
            id: 0,
            closed: false,
            public_voters,
            multiple_choice,
            quiz: poll.quiz,
            open_answers: false,
            revoting_disabled: false,
            shuffle_answers: false,
            hide_results_until_close: false,
            creator: false,
            subscribers_only: false,
            question: tl::enums::TextWithEntities::Entities(tl::types::TextWithEntities {
                text: q_text,
                entities: Vec::new(),
            }),
            answers,
            close_period: None,
            close_date: None,
            countries_iso2: None,
            hash: 0,
        }),
        correct_answers,
        attached_media: None,
        solution,
        solution_entities: None,
        solution_media: None,
    }))
}

/// 向群组、超级群、频道或收藏夹发送一条 Telegram 原生投票/知识问答消息（支持子话题、静默发送与原生定时发送）。
#[allow(clippy::too_many_arguments)]
pub async fn send_poll_message(
    client: &Client,
    target_peer: PeerRef,
    poll: &crate::models::BroadcastPollConfig,
    rendered_question: &str,
    rendered_options: &[String],
    force_anonymous: bool,
    reply_to_id: Option<i32>,
    silent: bool,
    schedule_date: Option<std::time::SystemTime>,
) -> Result<i32, InvocationError> {
    let media = build_input_media_poll(poll, rendered_question, rendered_options, force_anonymous);
    let mut msg_req = InputMessage::new().media(media).silent(silent);
    if reply_to_id.is_some() {
        msg_req = msg_req.reply_to(reply_to_id);
    }
    if let Some(ts) = schedule_date {
        msg_req = msg_req.schedule_date(Some(ts));
    }
    let sent = client.send_message(target_peer, msg_req).await?;
    Ok(sent.id())
}

/// 构造 Telegram 慢速模式（`SLOWMODE_WAIT`）限流桶键：
/// Telegram 对论坛超级群的慢速冷却按整个群组 `group_id` 统一计数而非分话题独立计数，
/// 因此同群不同话题必须共享同一慢速桶，避免连续向同群多话题发信直接撞上 `SLOWMODE_WAIT`。
pub(crate) fn broadcast_slowmode_target_key(group_id: i64) -> String {
    group_id.to_string()
}

/// Send one broadcast message to `target_peer`, honoring server waits, rich text formatting,
/// multi-text & multi-image/document pool rotation with `copy_media` reuse, forum topics (`topic_id`),
/// drop-author forwarding, and optional auto-leaving.
#[allow(clippy::too_many_arguments)]
pub async fn send_broadcast_item<R>(
    client: &Client,
    account_id: &str,
    info: &JoinedGroupInfo,
    target_peer: PeerRef,
    topic_id: Option<i32>,
    content: &BroadcastContent,
    text_override: Option<&str>,
    preloaded_images: &[(String, Vec<u8>)],
    image_seq: usize,
    photo_cache: &mut HashMap<usize, Media>,
    forward_src: Option<&ResolvedForward>,
    auto_leave: bool,
    max_inline_slowmode_secs: Option<u64>,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
    mut report_wait: R,
) -> SendOutcome
where
    R: FnMut(&str, u64),
{
    if !info.can_post {
        if info.is_broadcast {
            return SendOutcome::DefinitiveFailure {
                note: "频道 · 当前账号没有发布消息权限".into(),
                auto_left: false,
                write_blocked: true,
            };
        }
        if auto_leave && !info.is_creator {
            let (leave_state, leave_note) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return SendOutcome::Stopped,
                res = leave_one_group(client, info, target_peer) => res,
            };
            let suffix = match leave_state.as_str() {
                "成功" => "；Telegram 已确认自动退出禁言/只读群聊".to_string(),
                "跳过" => format!("；{leave_note}"),
                "结果未知" => "；退群结果未知，请核实，未重试".to_string(),
                _ => format!("；自动退群失败：{leave_note}"),
            };
            return SendOutcome::DefinitiveFailure {
                note: format!("群组 · 当前账号已被禁言或无发言权限{suffix}"),
                auto_left: leave_state == "成功",
                write_blocked: true,
            };
        }
        return SendOutcome::DefinitiveFailure {
            note: "群组 · 当前账号已被禁言或无发言权限（已跳过发送）".into(),
            auto_left: false,
            write_blocked: true,
        };
    }

    let tkey = broadcast_slowmode_target_key(info.id);

    let chosen_photo: Option<(usize, &str, &[u8])> =
        if content.kind == "photo" || content.kind == "document" {
            if preloaded_images.is_empty() {
                return SendOutcome::FatalStop("待发送图片或附件列表为空".into());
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

    let raw_text = text_override.unwrap_or(&content.text);
    let tpl_ctx = TemplateContext {
        group_title: &info.title,
        ..Default::default()
    };
    let rendered_text =
        if content.kind == "text" || content.kind == "photo" || content.kind == "document" {
            render_message_template_for_mode(raw_text, &tpl_ctx, &content.parse_mode)
        } else {
            String::new()
        };
    if content.kind == "text" && rendered_text.trim().is_empty() {
        return SendOutcome::DefinitiveFailure {
            note: "渲染后的发送文字为空（请检查动态变量或 Spintax 模板）".into(),
            auto_left: false,
            write_blocked: false,
        };
    }
    let rendered_poll: Option<(String, Vec<String>, String)> = if content.kind == "poll" {
        let Some(ref poll) = content.poll else {
            return SendOutcome::FatalStop("投票内容配置缺失".into());
        };
        match render_validated_poll_content(poll, &tpl_ctx) {
            Ok((q, opts)) => {
                let sol = render_poll_solution(poll, &tpl_ctx);
                Some((q, opts, sol))
            }
            Err(err) => {
                return SendOutcome::DefinitiveFailure {
                    note: err.to_string(),
                    auto_left: false,
                    write_blocked: false,
                };
            }
        }
    } else {
        None
    };
    let is_broadcast_channel = info.is_broadcast;
    let parse_mode = content.parse_mode.as_str();
    let drop_author = content.drop_author;
    let no_webpage = content.no_webpage;
    let silent = content.silent;
    let spoiler = content.spoiler;
    let is_album = content.kind == "photo" && content.send_as_album && preloaded_images.len() >= 2;
    let album_cache_snapshot: HashMap<usize, Media> = if is_album {
        photo_cache.clone()
    } else {
        HashMap::new()
    };

    let send_res = request_with_wait_policy(
        limiter,
        account_id,
        &tkey,
        None,
        max_inline_slowmode_secs,
        cancel,
        &mut report_wait,
        || async {
            match content.kind.as_str() {
                "text" => {
                    let mut msg_req = apply_message_options(
                        build_formatted_message(&rendered_text, parse_mode),
                        no_webpage,
                        silent,
                    );
                    if topic_id.is_some() {
                        msg_req = msg_req.reply_to(topic_id);
                    }
                    client
                        .send_message(target_peer, msg_req)
                        .await
                        .map(|m| (vec![m.id()], Vec::new()))
                }
                "photo" if is_album => send_photo_album_with_cache(
                    client,
                    target_peer,
                    &rendered_text,
                    parse_mode,
                    preloaded_images,
                    &album_cache_snapshot,
                    topic_id,
                    silent,
                    spoiler,
                )
                .await,
                "photo" => {
                    let (idx, fname, bytes) = chosen_photo.unwrap_or((0, "announcement.jpg", &[]));
                    send_photo_with_cache_opts(
                        client,
                        target_peer,
                        &rendered_text,
                        parse_mode,
                        fname,
                        bytes,
                        cached_media.as_ref(),
                        topic_id,
                        no_webpage,
                        silent,
                        spoiler,
                    )
                    .await
                    .map(|(mid, med)| (vec![mid], med.map(|m| vec![(idx, m)]).unwrap_or_default()))
                }
                "document" => {
                    let (idx, fname, bytes) = chosen_photo.unwrap_or((0, "attachment.bin", &[]));
                    send_document_with_cache_opts(
                        client,
                        target_peer,
                        &rendered_text,
                        parse_mode,
                        fname,
                        bytes,
                        cached_media.as_ref(),
                        topic_id,
                        no_webpage,
                        silent,
                        spoiler,
                    )
                    .await
                    .map(|(mid, med)| (vec![mid], med.map(|m| vec![(idx, m)]).unwrap_or_default()))
                }
                "forward" => {
                    // 安全判空，避免异常配置下 unwrap/expect 引发工作线程 panic
                    let Some(src) = forward_src else {
                        return Err(InvocationError::Dropped("转发源消息尚未解析"));
                    };
                    forward_message_with_options(
                        client,
                        target_peer,
                        src,
                        drop_author,
                        topic_id,
                        silent,
                    )
                    .await
                    .map(|mid| (mid.into_iter().collect(), Vec::new()))
                }
                "poll" => {
                    let Some(ref poll) = content.poll else {
                        return Err(InvocationError::Dropped("投票配置缺失"));
                    };
                    let Some((ref q, ref opts, ref sol)) = rendered_poll else {
                        return Err(InvocationError::Dropped("投票渲染内容缺失"));
                    };
                    let mut effective_poll = poll.clone();
                    if effective_poll.quiz {
                        effective_poll.solution = sol.clone();
                    }
                    send_poll_message(
                        client,
                        target_peer,
                        &effective_poll,
                        q,
                        opts,
                        is_broadcast_channel,
                        topic_id,
                        silent,
                        None,
                    )
                    .await
                    .map(|mid| (vec![mid], Vec::new()))
                }
                _ => Err(InvocationError::Dropped("unsupported content mode")),
            }
        },
    )
    .await;

    match send_res {
        Ok((sent_msg_ids, fresh_media_list)) => {
            for (idx, m) in fresh_media_list {
                photo_cache.insert(idx, m);
            }
            SendOutcome::Sent {
                note: if is_album {
                    format!("Telegram 已确认发送相册组（{} 张）", preloaded_images.len().min(10))
                } else {
                    "Telegram 已确认发送".into()
                },
                msg_ids: sent_msg_ids,
            }
        }
        Err(PolicyWaitOutcome::Stopped) | Err(PolicyWaitOutcome::FloodDeferred(_)) => {
            SendOutcome::Stopped
        }
        Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => {
            SendOutcome::SlowModeDeferred { wait_secs: secs }
        }
        Err(PolicyWaitOutcome::Error(e)) => {
            let base = safe_invocation_error(&e);
            if is_uncertain_network_error(&e) {
                return SendOutcome::UncertainStop(format!(
                    "{base}；结果未知，可能已发送。为避免重复发送，该账号本任务已停止；请在 Telegram 核实后再操作。"
                ));
            }
            if is_auth_invalid_error(&e) || is_peer_flood_error(&e) || is_account_frozen_error(&e) {
                return SendOutcome::FatalStop(base);
            }
            if is_definitive_send_error(&e) {
                let is_group_write_blocked = should_auto_leave_on_send_error(&e);
                if auto_leave && !info.is_broadcast {
                    if !is_group_write_blocked {
                        return SendOutcome::DefinitiveFailure {
                            note: format!("{base}；仅当前话题不可用，保留群聊，继续下一个目标"),
                            auto_left: false,
                            write_blocked: false,
                        };
                    }
                    if info.is_creator {
                        return SendOutcome::DefinitiveFailure {
                            note: format!("{base}；当前账号为群主，未自动退出"),
                            auto_left: false,
                            write_blocked: true,
                        };
                    }
                    let (leave_state, leave_note) = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return SendOutcome::Stopped,
                        res = leave_one_group(client, info, target_peer) => res,
                    };
                    let suffix = match leave_state.as_str() {
                        "成功" => "；Telegram 已确认自动退出群聊".to_string(),
                        "结果未知" => "；退群结果未知，请核实，未重试".to_string(),
                        _ => format!("；自动退群失败：{leave_note}"),
                    };
                    return SendOutcome::DefinitiveFailure {
                        note: format!("{base}{suffix}"),
                        auto_left: leave_state == "成功",
                        write_blocked: true,
                    };
                }
                return SendOutcome::DefinitiveFailure {
                    note: format!("{base}；本条未重试，保留群聊，继续下一个目标"),
                    auto_left: false,
                    write_blocked: is_group_write_blocked,
                };
            }

            SendOutcome::DefinitiveFailure {
                note: format!("{base}；继续下一个目标"),
                auto_left: false,
                write_blocked: false,
            }
        }
    }
}
