//! 私信单发、群成员流式采集与多群实时发言/关键词监听器。
//!
//! - 支持 `contains` 与正则 (`regex`) 双模式关键词匹配及负面排除词过滤；
//! - 监听循环内置连续 8 次拉取失败/超时自动断线熔断，并将内存去重集合 `seen_users` 上限约束在 20,000 条。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use grammers_client::Client;
use grammers_client::media::Media;
use grammers_client::peer::{Peer, User};
use grammers_session::types::{PeerAuth, PeerId, PeerKind, PeerRef};
use grammers_tl_types as tl;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::{
    AppError, AppResult, extract_wait_error, is_account_frozen_error, is_auth_invalid_error,
    is_peer_flood_error, is_uncertain_network_error, safe_invocation_error,
};
use crate::models::{
    AutoReplyRule, BroadcastContent, DirectRecipient, JoinedGroupInfo, ScrapedLead, WatchOptions,
};
use crate::storage::Storage;
use crate::telegram::broadcast_ops::{
    ResolvedForward, apply_message_options, build_formatted_message, forward_message_with_options,
    send_document_with_cache_opts, send_photo_album_with_cache, send_photo_with_cache_opts,
};
use crate::telegram::group_ops::load_dialog_map;
use crate::telegram::limiter::{BroadcastLimiter, PolicyWaitOutcome, request_with_wait_policy};
use crate::telegram::parser::{TemplateContext, render_message_template_for_mode};

/// 有界 FIFO 去重集合（供 7×24 发言监控/关键词私发及群监听任务去重，按最老顺序增量淘汰而不整表清空）。
pub(crate) struct BoundedSeenSet {
    set: HashSet<i64>,
    order: VecDeque<i64>,
    cap: usize,
}

impl BoundedSeenSet {
    pub(crate) fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            set: HashSet::with_capacity(cap.min(4096)),
            order: VecDeque::with_capacity(cap.min(4096)),
            cap,
        }
    }

    pub(crate) fn contains(&self, id: i64) -> bool {
        self.set.contains(&id)
    }

    pub(crate) fn insert(&mut self, id: i64) -> bool {
        if !self.set.insert(id) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.set.len()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReadProgress {
    pub phase: String,
    pub scanned: usize,
    pub filtered: usize,
    pub duplicate: usize,
    pub bots: usize,
    pub unavailable: usize,
    pub matched: usize,
    pub unmatched: usize,
    pub read_complete: bool,
}

/// 带可选取消信号的群组权限校验（校验目标群组存在、拒绝广播频道，并在 `require_members` 为真时检查 `can_view_participants`；支持秒级取消）。
pub async fn find_group_in_dialogs_with_cancel(
    client: &Client,
    dialogs: &HashMap<i64, (JoinedGroupInfo, PeerRef)>,
    group_id: i64,
    require_members: bool,
    cancel: Option<&CancellationToken>,
) -> AppResult<(JoinedGroupInfo, PeerRef)> {
    let (info, peer_ref) = dialogs
        .get(&group_id)
        .cloned()
        .ok_or_else(|| AppError::bad_request("当前账号未加入该群，或读取已停止"))?;

    if info.is_broadcast {
        return Err(AppError::bad_request(
            "频道不能作为此功能的成员或聊天读取目标，请选择群组；频道评论请选关联的讨论群。",
        ));
    }

    if require_members && peer_ref.id.kind() == PeerKind::Channel {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(AppError::bad_request("读取已停止"));
        }
        let full_req = tl::functions::channels::GetFullChannel {
            channel: peer_ref.into(),
        };
        let full_res = if let Some(tok) = cancel {
            tokio::select! {
                biased;
                _ = tok.cancelled() => return Err(AppError::bad_request("读取已停止")),
                res = tokio::time::timeout(Duration::from_secs(20), client.invoke(&full_req)) => res,
            }
        } else {
            tokio::time::timeout(Duration::from_secs(20), client.invoke(&full_req)).await
        };
        let full = full_res
            .map_err(|_| AppError::bad_request("检查群组权限超时"))?
            .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;

        let tl::enums::messages::ChatFull::Full(cf) = full;
        if let tl::enums::ChatFull::ChannelFull(chf) = cf.full_chat {
            if !chf.can_view_participants {
                return Err(AppError::bad_request(
                    "当前账号无权查看该群成员，不尝试绕过隐藏设置",
                ));
            }
        }
    }

    Ok((info, peer_ref))
}

/// Find target group in account's dialogs and verify permissions (refuses broadcast channels;
/// when `require_members` is true, verifies `can_view_participants` without bypassing hidden lists).
#[allow(dead_code)]
pub async fn find_group_for_direct(
    client: &Client,
    group_id: i64,
    require_members: bool,
    cancel: &CancellationToken,
) -> AppResult<(JoinedGroupInfo, PeerRef)> {
    let dialogs = load_dialog_map(client, cancel).await?;
    find_group_in_dialogs_with_cancel(client, &dialogs, group_id, require_members, Some(cancel))
        .await
}

fn user_to_recipient(
    user: &User,
    own_id: i64,
    source_group_title: &str,
) -> Result<DirectRecipient, &'static str> {
    if user.is_bot() {
        return Err("bot");
    }
    if user.deleted() || user.is_self() {
        return Err("filtered");
    }
    let bare_id = user.id().bare_id().ok_or("unavailable")?;
    if bare_id == own_id {
        return Err("filtered");
    }
    let (access_hash, min) = match &user.raw {
        tl::enums::User::User(u) => (u.access_hash, u.min),
        tl::enums::User::Empty(_) => return Err("unavailable"),
    };
    let name = {
        let f = user.full_name();
        if f.trim().is_empty() {
            "未设置姓名".to_string()
        } else {
            f
        }
    };
    let username = user.username().unwrap_or_default().to_string();
    Ok(DirectRecipient {
        user_id: bare_id,
        access_hash,
        name,
        username,
        min,
        source_group_title: source_group_title.to_string(),
        matched_keyword: String::new(),
    })
}

/// Stream visible members of a group into `tx`, honoring `cancel` and reporting `ReadProgress`.
pub async fn stream_group_members<F>(
    client: Client,
    peer_ref: PeerRef,
    source_group_title: String,
    own_id: i64,
    tx: mpsc::Sender<DirectRecipient>,
    cancel: CancellationToken,
    mut on_progress: F,
) -> AppResult<()>
where
    F: FnMut(&ReadProgress),
{
    let mut prog = ReadProgress {
        phase: "读取成员".into(),
        ..Default::default()
    };
    on_progress(&prog);

    let mut seen = HashSet::new();
    let mut iter = client.iter_participants(peer_ref);

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let next_part = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            res = tokio::time::timeout(Duration::from_secs(25), iter.next()) => res,
        };
        match next_part {
            Ok(Ok(Some(part))) => {
                prog.scanned += 1;
                match user_to_recipient(&part.user, own_id, &source_group_title) {
                    Ok(rec) => {
                        if !seen.insert(rec.user_id) {
                            prog.duplicate += 1;
                        } else {
                            let sent = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break,
                                res = tx.send(rec) => res.is_ok(),
                            };
                            if !sent {
                                break;
                            }
                        }
                    }
                    Err("bot") => {
                        prog.bots += 1;
                        prog.filtered += 1;
                    }
                    Err("unavailable") => {
                        prog.unavailable += 1;
                        prog.filtered += 1;
                    }
                    Err(_) => {
                        prog.filtered += 1;
                    }
                }
                if prog.scanned % 10 == 0 {
                    on_progress(&prog);
                }
            }
            Ok(Ok(None)) => {
                prog.read_complete = true;
                prog.phase = "读取结束".into();
                on_progress(&prog);
                break;
            }
            Ok(Err(e)) => {
                if let Some(wait) = extract_wait_error(&e) {
                    let secs = match wait {
                        crate::error::WaitKind::FloodWait(s)
                        | crate::error::WaitKind::SlowModeWait(s) => s,
                    };
                    if secs <= 120 {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(secs)) => continue,
                        }
                    }
                }
                return Err(AppError::bad_request(safe_invocation_error(&e)));
            }
            Err(_) => {
                return Err(AppError::bad_request("读取群成员超时"));
            }
        }
    }

    Ok(())
}

/// 编译并缓存大小写不敏感关键词正则表达式（进程级上限 512 条），避免高频消息流每条重编 DFA。
fn compile_cached_regex(pat: &str) -> AppResult<Arc<Regex>> {
    static REGEX_CACHE: OnceLock<Mutex<HashMap<String, Arc<Regex>>>> = OnceLock::new();
    let cache = REGEX_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(re) = guard.get(pat) {
            return Ok(Arc::clone(re));
        }
    }
    // 限制单条正则 NFA 与 DFA 编译体积上限（2 MB），防止恶意超大重复表达式耗尽内存
    let compiled = Arc::new(
        RegexBuilder::new(pat)
            .case_insensitive(true)
            .size_limit(2 * 1024 * 1024)
            .dfa_size_limit(2 * 1024 * 1024)
            .build()
            .map_err(|e| AppError::bad_request(format!("关键词正则表达式无效 ({pat}): {e}")))?,
    );
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 512 {
        guard.clear();
    }
    guard.insert(pat.to_string(), Arc::clone(&compiled));
    Ok(compiled)
}

/// Match text against include keywords (substring or regex) and exclude keywords.
pub struct KeywordMatcher {
    pub active: bool,
    pub is_regex: bool,
    pub include_plain: Vec<String>,
    pub include_regex: Vec<Arc<Regex>>,
    pub exclude_plain: Vec<String>,
}

impl KeywordMatcher {
    pub fn build(watch: &WatchOptions) -> AppResult<Self> {
        let include_raw: Vec<String> = watch
            .keywords
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        let exclude_plain: Vec<String> = watch
            .exclude_keywords
            .iter()
            .map(|k| k.trim().to_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        let active = !include_raw.is_empty();
        let is_regex = watch.match_mode.eq_ignore_ascii_case("regex");
        let mut include_regex = Vec::new();
        let mut include_plain = Vec::new();

        if is_regex {
            for pat in &include_raw {
                include_regex.push(compile_cached_regex(pat)?);
            }
        } else {
            include_plain = include_raw.into_iter().map(|s| s.to_lowercase()).collect();
        }

        Ok(Self {
            active,
            is_regex,
            include_plain,
            include_regex,
            exclude_plain,
        })
    }

    /// 返回命中的具体关键词片段（若未开启关键词规则则返回 `Some("")` 表示无词放行，未命中返回 `None`）。
    pub fn find_matched_keyword(&self, text: &str) -> Option<String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return if self.active { None } else { Some(String::new()) };
        }
        let lower = trimmed.to_lowercase();
        if !self.exclude_plain.is_empty()
            && self.exclude_plain.iter().any(|ex| lower.contains(ex))
        {
            return None;
        }
        if !self.active {
            return Some(String::new());
        }
        if self.is_regex {
            for re in &self.include_regex {
                if let Some(m) = re.find(trimmed) {
                    return Some(m.as_str().to_string());
                }
            }
            None
        } else {
            self.include_plain
                .iter()
                .find(|kw| lower.contains(kw.as_str()))
                .cloned()
        }
    }

    /// 评估消息文本是否命中规则：
    /// - 若存在排除词且文本非空并包含排除词，直接拒绝；
    /// - 若未开启关键词触发（仅配置排除词），纯媒体/无文本消息不含排除词，默认放行；
    /// - 若开启关键词触发，则空文本无法命中，返回 `false`。
    pub fn is_match(&self, text: &str) -> bool {
        self.find_matched_keyword(text).is_some()
    }
}

/// 判断群聊监听拉取消息时遇到的 RPC 错误是否属于不可恢复的目标群失效（被踢/封禁/群已解散）。
pub(crate) fn is_fatal_watch_group_loss_error(err: &grammers_mtsender::InvocationError) -> bool {
    matches!(
        err,
        grammers_mtsender::InvocationError::Rpc(rpc)
            if matches!(
                rpc.name.as_str(),
                "CHANNEL_PRIVATE"
                    | "USER_BANNED_IN_CHANNEL"
                    | "CHAT_FORBIDDEN"
                    | "CHANNEL_INVALID"
                    | "CHAT_ID_INVALID"
                    | "CHAT_INVALID"
                    | "PEER_ID_INVALID"
            )
    )
}

/// 判定本次倒序拉取的新消息批次是否完整可提交：
/// 由于 Telegram `iter_messages` 按消息 ID 从新到旧返回，若拉取中途遇到超时、网络错误或 `FloodWait` 中断，
/// 仅包含最新端残片时推进 `cursor_id` 会永久跳过中间未读消息；必须丢弃不完整批次待下次轮询完整补齐。
pub(crate) fn should_commit_watch_batch(batch_len: usize, batch_incomplete: bool) -> bool {
    batch_len > 0 && !batch_incomplete
}

/// 决定群聊发言监控生产者是否前置过滤全局已发账本：
/// - 仅在启用防重账本且非二次追单、非纯采集模式时提前拦截已发用户；
/// - 关闭防重、二次追单或仅采集入库模式下放行至消费端，由消费端严格执行黑名单 / CRM 进度 / 入库逻辑。
pub(crate) fn should_precheck_watch_dedup(
    use_dedup_ledger: bool,
    followup_mode: bool,
    capture_only: bool,
) -> bool {
    use_dedup_ledger && !followup_mode && !capture_only
}

/// Scan group message history (per `watch.history_limit`) then poll forward continuously for new messages.
/// Extracts human message authors, optionally filters by include/exclude keywords (substring or regex),
/// deduplicates via `Storage` (`detection_sent.sqlite3`), and pushes eligible recipients to `tx`.
#[allow(clippy::too_many_arguments)]
pub async fn watch_chat_authors<F>(
    client: Client,
    peer_ref: PeerRef,
    source_group_title: String,
    own_ids: HashSet<i64>,
    watch: WatchOptions,
    precheck_dedup_ledger: bool,
    filter_blacklist: bool,
    storage: Arc<Storage>,
    tx: mpsc::Sender<DirectRecipient>,
    cancel: CancellationToken,
    mut on_progress: F,
) -> AppResult<()>
where
    F: FnMut(&ReadProgress),
{
    let matcher = KeywordMatcher::build(&watch)?;
    let keyword_mode = matcher.active;

    if keyword_mode && watch.history_limit != Some(0) {
        return Err(AppError::bad_request("关键词检测仅支持新消息"));
    }

    let mut prog = ReadProgress {
        phase: "准备读取".into(),
        ..Default::default()
    };
    on_progress(&prog);

    let mut seen_users = BoundedSeenSet::new(20_000);

    // 1. Establish latest message ID boundary (never default watermark to 0 on transient RPC/timeout error)
    let mut boundary_id: i32 = 0;
    let mut cursor_initialized = false;
    if cancel.is_cancelled() {
        return Ok(());
    }
    {
        let mut latest_iter = client.iter_messages(peer_ref).limit(1);
        let latest_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(Duration::from_secs(20), latest_iter.next()) => res,
        };
        match latest_res {
            Ok(Ok(Some(msg))) => {
                boundary_id = msg.id();
                cursor_initialized = true;
            }
            Ok(Ok(None)) => {
                // Group has no messages yet
                cursor_initialized = true;
            }
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || is_fatal_watch_group_loss_error(&e)
                {
                    return Err(AppError::bad_request(safe_invocation_error(&e)));
                }
            }
            Err(_) => {}
        }
    }

    // 2. Read historical messages if requested (None = all history, Some(n>0) = recent n)
    if watch.history_limit != Some(0) {
        prog.phase = "读取历史聊天".into();
        on_progress(&prog);

        let mut iter = client.iter_messages(peer_ref);
        if let Some(lim) = watch.history_limit {
            if lim > 0 {
                iter = iter.limit(lim as usize);
            }
        }

        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let hist_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(()),
                res = tokio::time::timeout(Duration::from_secs(25), iter.next()) => res,
            };
            match hist_res {
                Ok(Ok(Some(msg))) => {
                    if msg.id() > boundary_id {
                        boundary_id = msg.id();
                    }
                    prog.scanned += 1;
                    if !process_message_author(
                        &msg,
                        &source_group_title,
                        &own_ids,
                        &matcher,
                        false,
                        precheck_dedup_ledger,
                        filter_blacklist,
                        &storage,
                        &mut seen_users,
                        &mut prog,
                        &tx,
                        &cancel,
                    )
                    .await
                    {
                        return Ok(());
                    }
                    if prog.scanned % 20 == 0 {
                        on_progress(&prog);
                    }
                }
                Ok(Ok(None)) => {
                    cursor_initialized = true;
                    break;
                }
                Ok(Err(e)) => {
                    if let Some(wait) = extract_wait_error(&e) {
                        let secs = match wait {
                            crate::error::WaitKind::FloodWait(s)
                            | crate::error::WaitKind::SlowModeWait(s) => s,
                        };
                        if secs <= 300 {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => return Ok(()),
                                _ = tokio::time::sleep(Duration::from_secs(secs)) => continue,
                            }
                        }
                    }
                    return Err(AppError::bad_request(safe_invocation_error(&e)));
                }
                Err(_) => return Err(AppError::bad_request("读取历史聊天超时")),
            }
        }
    }

    // 3. Continuous forward polling for new messages (id > cursor_id)
    let mut cursor_id = boundary_id;
    let mut consecutive_poll_errors: u32 = 0;
    let mut last_poll_err = String::new();
    prog.phase = if keyword_mode {
        "检测关键词".into()
    } else {
        "检测新消息".into()
    };
    on_progress(&prog);

    while !cancel.is_cancelled() {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
        if cancel.is_cancelled() || tx.is_closed() {
            break;
        }

        // 若冷启动水位尚未成功锚定（例如启动瞬时超时），先做轻量 limit(1) 锚定，绝不将历史旧消息误当新消息触发私发
        if !cursor_initialized {
            let mut probe = client.iter_messages(peer_ref).limit(1);
            let probe_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = tokio::time::timeout(Duration::from_secs(20), probe.next()) => res,
            };
            match probe_res {
                Ok(Ok(Some(msg))) => {
                    cursor_id = msg.id();
                    cursor_initialized = true;
                    consecutive_poll_errors = 0;
                }
                Ok(Ok(None)) => {
                    cursor_id = 0;
                    cursor_initialized = true;
                    consecutive_poll_errors = 0;
                }
                Ok(Err(e)) => {
                    if let Some(wait) = extract_wait_error(&e) {
                        let secs = match wait {
                            crate::error::WaitKind::FloodWait(s)
                            | crate::error::WaitKind::SlowModeWait(s) => s,
                        };
                        if secs > 300 {
                            return Err(AppError::bad_request(safe_invocation_error(&e)));
                        }
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
                        }
                        continue;
                    }
                    let msg = safe_invocation_error(&e);
                    if is_auth_invalid_error(&e)
                        || is_account_frozen_error(&e)
                        || is_fatal_watch_group_loss_error(&e)
                    {
                        return Err(AppError::bad_request(msg));
                    }
                    consecutive_poll_errors = consecutive_poll_errors.saturating_add(1);
                    last_poll_err = msg;
                    if consecutive_poll_errors >= 8 {
                        return Err(AppError::bad_request(format!(
                            "群聊监听连续 {consecutive_poll_errors} 次网络异常，已停止监听以防假活（最后错误：{last_poll_err}）"
                        )));
                    }
                }
                Err(_) => {
                    consecutive_poll_errors = consecutive_poll_errors.saturating_add(1);
                    last_poll_err = "初始化群聊水位超时".to_string();
                    if consecutive_poll_errors >= 8 {
                        return Err(AppError::bad_request(format!(
                            "群聊监听连续 {consecutive_poll_errors} 次网络异常，已停止监听以防假活（最后错误：{last_poll_err}）"
                        )));
                    }
                }
            }
            continue;
        }

        // 按单调升序拉取 id > cursor_id 的新消息，避免轮询间隙涌入 >100 条消息时跳过未读断层
        let mut batch = Vec::new();
        let mut iter = client
            .iter_messages(peer_ref)
            .reverse(true)
            .offset_id(cursor_id)
            .limit(100);
        let mut fetch_err: Option<String> = None;
        let mut poll_failed = false;
        let mut batch_incomplete = false;

        loop {
            if cancel.is_cancelled() {
                break;
            }
            let poll_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = tokio::time::timeout(Duration::from_secs(20), iter.next()) => res,
            };
            match poll_res {
                Ok(Ok(Some(msg))) => {
                    if msg.id() <= cursor_id {
                        continue;
                    }
                    batch.push(msg);
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    batch_incomplete = true;
                    if let Some(wait) = extract_wait_error(&e) {
                        let secs = match wait {
                            crate::error::WaitKind::FloodWait(s)
                            | crate::error::WaitKind::SlowModeWait(s) => s,
                        };
                        if secs > 300 {
                            fetch_err = Some(safe_invocation_error(&e));
                            break;
                        }
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(secs)) => break,
                        }
                    }
                    let msg = safe_invocation_error(&e);
                    if is_auth_invalid_error(&e)
                        || is_account_frozen_error(&e)
                        || is_fatal_watch_group_loss_error(&e)
                    {
                        fetch_err = Some(msg);
                    } else {
                        poll_failed = true;
                        last_poll_err = msg;
                    }
                    break;
                }
                Err(_) => {
                    batch_incomplete = true;
                    poll_failed = true;
                    last_poll_err = "拉取新消息超时".to_string();
                    break;
                }
            }
        }

        if cancel.is_cancelled() {
            break;
        }
        if let Some(err_msg) = fetch_err {
            return Err(AppError::bad_request(err_msg));
        }

        if poll_failed {
            consecutive_poll_errors = consecutive_poll_errors.saturating_add(1);
            if consecutive_poll_errors >= 8 {
                return Err(AppError::bad_request(format!(
                    "群聊监听连续 {consecutive_poll_errors} 次网络异常，已停止监听以防假活（最后错误：{last_poll_err}）"
                )));
            }
        } else {
            consecutive_poll_errors = 0;
        }

        if should_commit_watch_batch(batch.len(), batch_incomplete) {
            // 已经由 reverse(true) 按旧→新顺序返回，确保单调推进 cursor_id 不漏消息
            let mut receiver_closed = false;
            for msg in &batch {
                if msg.id() > cursor_id {
                    cursor_id = msg.id();
                }
                prog.scanned += 1;
                if !process_message_author(
                    msg,
                    &source_group_title,
                    &own_ids,
                    &matcher,
                    keyword_mode,
                    precheck_dedup_ledger,
                    filter_blacklist,
                    &storage,
                    &mut seen_users,
                    &mut prog,
                    &tx,
                    &cancel,
                )
                .await
                {
                    receiver_closed = true;
                    break;
                }
            }
            on_progress(&prog);
            if receiver_closed {
                break;
            }
        }
    }

    Ok(())
}

/// 返回 `false` 表示下游发送通道已关闭或任务已取消，调用方可立即退出监听循环以防空转。
#[allow(clippy::too_many_arguments)]
async fn process_message_author(
    msg: &grammers_client::message::Message,
    source_group_title: &str,
    own_ids: &HashSet<i64>,
    matcher: &KeywordMatcher,
    keyword_mode: bool,
    precheck_dedup_ledger: bool,
    filter_blacklist: bool,
    storage: &Arc<Storage>,
    seen_users: &mut BoundedSeenSet,
    prog: &mut ReadProgress,
    tx: &mpsc::Sender<DirectRecipient>,
    cancel: &CancellationToken,
) -> bool {
    // Skip service messages
    if msg.action().is_some() {
        prog.filtered += 1;
        return true;
    }

    // Keyword & exclude-keyword filter
    let matched_kw = if keyword_mode {
        match matcher.find_matched_keyword(msg.text()) {
            Some(kw) => {
                prog.matched += 1;
                kw
            }
            None => {
                prog.unmatched += 1;
                return true;
            }
        }
    } else if !matcher.exclude_plain.is_empty() && !matcher.is_match(msg.text()) {
        prog.filtered += 1;
        return true;
    } else {
        String::new()
    };

    let sender = match msg.sender() {
        Some(Peer::User(u)) => u,
        _ => {
            prog.unavailable += 1;
            prog.filtered += 1;
            return true;
        }
    };

    if sender.is_bot() {
        prog.bots += 1;
        prog.filtered += 1;
        return true;
    }
    if sender.deleted() || sender.is_self() {
        prog.filtered += 1;
        return true;
    }
    let Some(uid) = sender.id().bare_id() else {
        prog.unavailable += 1;
        prog.filtered += 1;
        return true;
    };
    if own_ids.contains(&uid) {
        prog.filtered += 1;
        return true;
    }

    // Deduplicate in-memory first; offload ledger SQLite/MySQL check to blocking pool so Tokio workers never stall
    if seen_users.contains(uid) {
        prog.duplicate += 1;
        return true;
    }
    let blocked_by_ledger = if precheck_dedup_ledger || filter_blacklist {
        let st = Arc::clone(storage);
        let check_full = precheck_dedup_ledger;
        tokio::task::spawn_blocking(move || {
            if check_full {
                st.dedup_contains(uid).unwrap_or(false)
            } else {
                st.dedup_is_blacklisted(uid).unwrap_or(false)
            }
        })
        .await
        .unwrap_or(false)
    } else {
        false
    };
    if blocked_by_ledger {
        prog.duplicate += 1;
        return true;
    }

    let (access_hash, min) = match &sender.raw {
        tl::enums::User::User(u) => (u.access_hash, u.min),
        tl::enums::User::Empty(_) => {
            prog.unavailable += 1;
            prog.filtered += 1;
            return true;
        }
    };

    let name = {
        let f = sender.full_name();
        if f.trim().is_empty() {
            "未设置姓名".to_string()
        } else {
            f
        }
    };
    let username = sender.username().unwrap_or_default().to_string();

    // Bound in-memory seen_users cache via FIFO eviction in 7x24 runs (persistent dedup ledger remains authoritative)
    seen_users.insert(uid);
    let rec = DirectRecipient {
        user_id: uid,
        access_hash,
        name,
        username,
        min,
        source_group_title: source_group_title.to_string(),
        matched_keyword: matched_kw,
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        res = tx.send(rec) => res.is_ok(),
    }
}

/// 收件人 `PeerRef` 解析结果（显式区分限流冷却与取消，避免 `resolve_username` 撞上 FloodWait 后持续空打同账号）。
pub enum ResolvePeerOutcome {
    Resolved(PeerRef),
    Stopped,
    FloodCooldown { wait_secs: u64, note: String },
    Failed(String),
}

/// Resolve a recipient's `PeerRef` on the sender client, coordinated through `BroadcastLimiter`
/// so `contacts.resolveUsername` honors server `FloodWait` cooldowns and task cancellation.
/// If `same_account` is false (read/send split), resolves strictly via sender's own `resolve_username`
/// and verifies user_id match — never borrowing the reader account's `access_hash`.
pub async fn resolve_recipient_peer(
    sender_client: &Client,
    account_id: &str,
    recipient: &DirectRecipient,
    same_account: bool,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
) -> ResolvePeerOutcome {
    if same_account {
        if let (Some(pid), Some(ah)) = (PeerId::user(recipient.user_id), recipient.access_hash) {
            if !recipient.min {
                return ResolvePeerOutcome::Resolved(PeerRef {
                    id: pid,
                    auth: PeerAuth::from_hash(ah),
                });
            }
        }
        if recipient.username.is_empty() {
            return ResolvePeerOutcome::Failed("发送账号无法识别该成员".into());
        }
    } else if recipient.username.is_empty() {
        return ResolvePeerOutcome::Failed(
            "发送账号无法独立识别该成员（无公开用户名，未使用读取账号的访问凭据）".into(),
        );
    }

    let uname = recipient.username.as_str();
    let res = request_with_wait_policy(
        limiter,
        account_id,
        "resolve_username",
        Some(DIRECT_MAX_INLINE_FLOOD_SECS),
        Some(60),
        cancel,
        |_, _| {},
        || async {
            match tokio::time::timeout(
                Duration::from_secs(15),
                sender_client.resolve_username(uname),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err(grammers_mtsender::InvocationError::Dropped(
                    "解析目标成员超时",
                )),
            }
        },
    )
    .await;

    match res {
        Ok(Some(Peer::User(u))) => {
            if u.id().bare_id() != Some(recipient.user_id) {
                return ResolvePeerOutcome::Failed("发送账号解析到的成员身份不匹配或不可用".into());
            }
            let ref_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return ResolvePeerOutcome::Stopped,
                r = tokio::time::timeout(Duration::from_secs(10), u.to_ref()) => r,
            };
            match ref_res {
                Ok(Ok(Some(r))) => ResolvePeerOutcome::Resolved(r),
                Ok(_) => ResolvePeerOutcome::Failed(if same_account {
                    "发送账号解析到的成员身份不匹配或不可用".into()
                } else {
                    "发送账号无法独立识别该成员".into()
                }),
                Err(_) => ResolvePeerOutcome::Failed("获取目标访问凭据超时".into()),
            }
        }
        Ok(_) => ResolvePeerOutcome::Failed(if same_account {
            "发送账号无法识别该成员".into()
        } else {
            "发送账号解析到的目标不是用户".into()
        }),
        Err(PolicyWaitOutcome::Stopped) => ResolvePeerOutcome::Stopped,
        Err(PolicyWaitOutcome::FloodDeferred(secs))
        | Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => ResolvePeerOutcome::FloodCooldown {
            wait_secs: secs,
            note: format!(
                "用户名解析触发平台限流需等待 {secs} 秒，该号已进入定时冷却并自动切换其他健康号"
            ),
        },
        Err(PolicyWaitOutcome::Error(e)) => ResolvePeerOutcome::Failed(safe_invocation_error(&e)),
    }
}

pub enum DirectSendOutcome {
    Sent(String),
    Stopped,
    #[allow(dead_code)]
    Skipped(String),
    FailedContinue(String),
    /// 遇到较长 FloodWait（超过单条内联等待阈值）：记录冷却并返回等待秒数，由号池自动切号接力
    FloodCooldown {
        wait_secs: u64,
        note: String,
    },
    StopWithReason(String, String), // (item_state, note)
}

/// 单条私信最大内联等待 `FloodWait` 秒数；超过此值立即交由多发送号池切号接力，避免单个限流号卡住全队列。
const DIRECT_MAX_INLINE_FLOOD_SECS: u64 = 120;

/// Send one direct message (text, photo+caption with `copy_media` reuse, or forward with optional drop_author),
/// coordinated through the shared cross-task [`BroadcastLimiter`] to prevent same-account rate-limit collisions.
#[allow(clippy::too_many_arguments)]
pub async fn send_one_direct<R>(
    sender_client: &Client,
    account_id: &str,
    target_key: &str,
    recipient: &DirectRecipient,
    recipient_peer: PeerRef,
    content: &BroadcastContent,
    text_override: Option<&str>,
    preloaded_images: &[(String, Vec<u8>)],
    image_seq: usize,
    photo_cache: &mut HashMap<usize, Media>,
    forward_src: Option<&ResolvedForward>,
    simulate_typing: bool,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
    mut report_wait: R,
) -> DirectSendOutcome
where
    R: FnMut(&str, u64),
{
    let parse_mode = content.parse_mode.as_str();
    let photo_idx = if !preloaded_images.is_empty() {
        Some(image_seq % preloaded_images.len())
    } else {
        None
    };
    let cached_media = photo_idx.and_then(|idx| photo_cache.get(&idx).cloned());
    let tpl_ctx = TemplateContext {
        name: &recipient.name,
        username: &recipient.username,
        group_title: &recipient.source_group_title,
        keyword: &recipient.matched_keyword,
    };
    let raw_text = text_override.unwrap_or(&content.text);
    let rendered_text =
        if content.kind == "text" || content.kind == "photo" || content.kind == "document" {
            render_message_template_for_mode(raw_text, &tpl_ctx, parse_mode)
        } else {
            String::new()
        };
    if content.kind == "text" && rendered_text.trim().is_empty() {
        return DirectSendOutcome::FailedContinue(
            "渲染后的发送文字为空（请检查动态变量或 Spintax 模板）".into(),
        );
    }

    let flood_rem = limiter.flood_remaining_secs(account_id);
    if flood_rem > DIRECT_MAX_INLINE_FLOOD_SECS {
        return DirectSendOutcome::FloodCooldown {
            wait_secs: flood_rem,
            note: format!(
                "账号仍处于平台限流冷却（剩余 {flood_rem} 秒），跳过输入态交由号池切号接力"
            ),
        };
    }

    if simulate_typing && flood_rem == 0 && !cancel.is_cancelled() {
        let typing_req = tl::functions::messages::SetTyping {
            peer: recipient_peer.into(),
            top_msg_id: None,
            action: tl::enums::SendMessageAction::SendMessageTypingAction,
        };
        let typing_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return DirectSendOutcome::Stopped,
            r = tokio::time::timeout(
                Duration::from_secs(5),
                sender_client.invoke(&typing_req),
            ) => r,
        };
        let mut typing_ok = true;
        if let Ok(Err(e)) = typing_res {
            typing_ok = false;
            if let Some(wk) = extract_wait_error(&e) {
                limiter.defer(account_id, target_key, wk);
                if let crate::error::WaitKind::FloodWait(secs) = wk {
                    if secs > DIRECT_MAX_INLINE_FLOOD_SECS {
                        return DirectSendOutcome::FloodCooldown {
                            wait_secs: secs,
                            note: format!(
                                "输入态触发平台限流 {secs} 秒，该号已进入定时冷却并自动切换其他健康号"
                            ),
                        };
                    }
                }
            } else if is_auth_invalid_error(&e)
                || is_peer_flood_error(&e)
                || is_account_frozen_error(&e)
            {
                return DirectSendOutcome::StopWithReason("失败".into(), safe_invocation_error(&e));
            }
        } else if typing_res.is_err() {
            typing_ok = false;
        }
        if typing_ok {
            let pause_ms = rand::Rng::random_range(&mut rand::rng(), 900u64..=2100u64);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return DirectSendOutcome::Stopped,
                _ = tokio::time::sleep(Duration::from_millis(pause_ms)) => {}
            }
        }
    }

    let res = request_with_wait_policy(
        limiter,
        account_id,
        target_key,
        Some(DIRECT_MAX_INLINE_FLOOD_SECS),
        Some(60),
        cancel,
        &mut report_wait,
        || async {
            match content.kind.as_str() {
                "text" => sender_client
                    .send_message(
                        recipient_peer,
                        apply_message_options(
                            build_formatted_message(&rendered_text, parse_mode),
                            content.no_webpage,
                            content.silent,
                        ),
                    )
                    .await
                    .map(|_| Vec::new()),
                "photo" => {
                    if content.send_as_album && preloaded_images.len() >= 2 {
                        send_photo_album_with_cache(
                            sender_client,
                            recipient_peer,
                            &rendered_text,
                            parse_mode,
                            preloaded_images,
                            photo_cache,
                            None,
                            content.silent,
                            content.spoiler,
                        )
                        .await
                        .map(|(_, fresh)| fresh)
                    } else {
                        let Some(idx) = photo_idx else {
                            return Err(grammers_mtsender::InvocationError::Dropped(
                                "未找到待发送图片",
                            ));
                        };
                        let (fname, bytes) = &preloaded_images[idx];
                        send_photo_with_cache_opts(
                            sender_client,
                            recipient_peer,
                            &rendered_text,
                            parse_mode,
                            fname,
                            bytes,
                            cached_media.as_ref(),
                            None,
                            content.no_webpage,
                            content.silent,
                            content.spoiler,
                        )
                        .await
                        .map(|(_, med)| med.map(|m| vec![(idx, m)]).unwrap_or_default())
                    }
                }
                "document" => {
                    let Some(idx) = photo_idx else {
                        return Err(grammers_mtsender::InvocationError::Dropped("未找到待发送附件"));
                    };
                    let (fname, bytes) = &preloaded_images[idx];
                    send_document_with_cache_opts(
                        sender_client,
                        recipient_peer,
                        &rendered_text,
                        parse_mode,
                        fname,
                        bytes,
                        cached_media.as_ref(),
                        None,
                        content.no_webpage,
                        content.silent,
                        content.spoiler,
                    )
                    .await
                    .map(|(_, med)| med.map(|m| vec![(idx, m)]).unwrap_or_default())
                }
                "forward" => {
                    // 安全判空，避免异常状态触发工作线程 panic
                    let Some(src) = forward_src else {
                        return Err(grammers_mtsender::InvocationError::Dropped(
                            "转发源消息尚未解析",
                        ));
                    };
                    forward_message_with_options(
                        sender_client,
                        recipient_peer,
                        src,
                        content.drop_author,
                        None,
                        content.silent,
                    )
                    .await
                    .map(|_| Vec::new())
                }
                _ => Err(grammers_mtsender::InvocationError::Dropped(
                    "仅支持文字、图片+配文或转发频道消息",
                )),
            }
        },
    )
    .await;

    match res {
        Ok(fresh_media) => {
            for (idx, m) in fresh_media {
                photo_cache.insert(idx, m);
            }
            DirectSendOutcome::Sent("Telegram 已确认发送".into())
        }
        Err(PolicyWaitOutcome::Stopped) => DirectSendOutcome::Stopped,
        Err(PolicyWaitOutcome::FloodDeferred(secs))
        | Err(PolicyWaitOutcome::SlowModeDeferred(secs)) => DirectSendOutcome::FloodCooldown {
            wait_secs: secs,
            note: format!("平台限流需等待 {secs} 秒，该号已进入定时冷却并自动切换其他健康号"),
        },
        Err(PolicyWaitOutcome::Error(e)) => {
            let msg = safe_invocation_error(&e);
            if is_auth_invalid_error(&e) || is_peer_flood_error(&e) || is_account_frozen_error(&e) {
                return DirectSendOutcome::StopWithReason("失败".into(), msg);
            }
            if is_uncertain_network_error(&e) {
                return DirectSendOutcome::StopWithReason(
                    "结果未知".into(),
                    format!("{msg}；可能已送达；已停止，未自动重发"),
                );
            }
            // 其余确定性 RPC 拒收（含隐私拦截、拉黑、注销、文本过长等）明确未送达，继续下一目标并释放 pending 防重占位
            DirectSendOutcome::FailedContinue(msg)
        }
    }
}

/// 评估单条私聊自动回复规则并返回命中的关键词（`any` 模式返回 `Some("")`，未命中返回 `None`）。
pub fn match_auto_reply_rule_with_keyword(rule: &AutoReplyRule, text: &str) -> Option<String> {
    if !rule.enabled {
        return None;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if rule
        .exclude_keywords
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .any(|ex| lower.contains(&ex))
    {
        return None;
    }
    if rule.match_mode.eq_ignore_ascii_case("any") {
        return Some(String::new());
    }
    if rule.match_mode.eq_ignore_ascii_case("regex") {
        for pat in rule.keywords.iter().map(|k| k.trim()).filter(|k| !k.is_empty()) {
            if let Ok(re) = compile_cached_regex(pat) {
                if let Some(m) = re.find(trimmed) {
                    return Some(m.as_str().to_string());
                }
            }
        }
        return None;
    }
    rule.keywords
        .iter()
        .map(|k| k.trim().to_lowercase())
        .filter(|k| !k.is_empty())
        .find(|kw| lower.contains(kw.as_str()))
}

/// 评估单条私聊自动回复规则是否命中来信正文（支持 `any` 兜底欢迎语、`contains` 与 `regex` 及排除词）。
#[allow(dead_code)]
pub fn match_auto_reply_rule(rule: &AutoReplyRule, text: &str) -> bool {
    match_auto_reply_rule_with_keyword(rule, text).is_some()
}

/// 解析用户的活跃度等级与可读标签（用于线索采集按活跃度过滤）。
/// 返回 `(tier, label)`：1=在线/近期活跃（3天内），2=一周内，3=一月内，4=更早，5=未知。
pub fn classify_user_activity(user: &User, now_ts: i64) -> (u8, &'static str) {
    let tl::enums::User::User(raw) = &user.raw else {
        return (5, "未知");
    };
    match raw.status.as_ref() {
        Some(tl::enums::UserStatus::Online(_)) => (1, "在线"),
        Some(tl::enums::UserStatus::Recently(_)) => (1, "近期活跃"),
        Some(tl::enums::UserStatus::Offline(off)) => {
            let age = now_ts.saturating_sub(off.was_online as i64);
            if age <= 3 * 86_400 {
                (1, "近期活跃")
            } else if age <= 7 * 86_400 {
                (2, "一周内")
            } else if age <= 30 * 86_400 {
                (3, "一月内")
            } else {
                (4, "更早")
            }
        }
        Some(tl::enums::UserStatus::LastWeek(_)) => (2, "一周内"),
        Some(tl::enums::UserStatus::LastMonth(_)) => (3, "一月内"),
        _ => (5, "未知"),
    }
}

/// 判断用户活跃等级是否满足筛选条件（`"all"` / `"online_or_recently"` / `"within_week"` / `"within_month"`）。
pub fn activity_tier_matches_filter(tier: u8, filter: &str) -> bool {
    match filter.trim().to_ascii_lowercase().as_str() {
        "" | "all" => true,
        "online_or_recently" | "recent" => tier <= 1,
        "within_week" | "week" => tier <= 2,
        "within_month" | "month" => tier <= 3,
        _ => true,
    }
}

/// 群成员 / 活跃发言者线索采集参数。
#[derive(Debug, Clone)]
pub struct ScrapeOptions {
    /// `"members"`（可见群成员）或 `"active_senders"`（近期消息活跃发言者）
    pub source: String,
    pub limit: usize,
    pub require_username: bool,
    pub exclude_bots: bool,
    pub exclude_admins: bool,
    pub exclude_dedup: bool,
    /// 活跃度过滤：`"all"` | `"online_or_recently"` | `"within_week"` | `"within_month"`
    pub activity_filter: String,
    /// 仅保留 Telegram Premium 会员
    pub premium_only: bool,
}

/// 线索采集汇总统计。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScrapeStats {
    pub scanned: usize,
    pub kept: usize,
    pub filtered_bot: usize,
    pub filtered_admin: usize,
    pub filtered_no_username: usize,
    pub filtered_dedup: usize,
    #[serde(default)]
    pub filtered_inactive: usize,
    #[serde(default)]
    pub filtered_non_premium: usize,
}

/// 从超级群/频道参与者列表中提取当前群主与管理员 ID 集合（仅匹配 Creator/Admin，避免把 `promoted_by` 误判为管理员）。
pub(crate) fn extract_channel_admin_ids(
    participants: &[tl::enums::ChannelParticipant],
) -> HashSet<i64> {
    let mut admins = HashSet::new();
    for p in participants {
        match p {
            tl::enums::ChannelParticipant::Creator(c) => {
                admins.insert(c.user_id);
            }
            tl::enums::ChannelParticipant::Admin(a) => {
                admins.insert(a.user_id);
            }
            _ => {}
        }
    }
    admins
}

/// 从普通群完整成员列表中提取当前群主与管理员 ID 集合。
pub(crate) fn extract_chat_admin_ids(participants: &[tl::enums::ChatParticipant]) -> HashSet<i64> {
    let mut admins = HashSet::new();
    for p in participants {
        match p {
            tl::enums::ChatParticipant::Creator(c) => {
                admins.insert(c.user_id);
            }
            tl::enums::ChatParticipant::Admin(a) => {
                admins.insert(a.user_id);
            }
            _ => {}
        }
    }
    admins
}

/// 轻量获取群组当前群主与管理员 ID（单次 RPC，超时或无权限时安全降级为空集合，不阻断线索采集）。
async fn fetch_group_admin_ids(client: &Client, peer_ref: PeerRef) -> HashSet<i64> {
    match peer_ref.id.kind() {
        PeerKind::Channel => {
            if let Ok(Ok(tl::enums::channels::ChannelParticipants::Participants(cp))) =
                tokio::time::timeout(
                    Duration::from_secs(10),
                    client.invoke(&tl::functions::channels::GetParticipants {
                        channel: peer_ref.into(),
                        filter: tl::enums::ChannelParticipantsFilter::ChannelParticipantsAdmins,
                        offset: 0,
                        limit: 200,
                        hash: 0,
                    }),
                )
                .await
            {
                return extract_channel_admin_ids(&cp.participants);
            }
            HashSet::new()
        }
        PeerKind::Chat => {
            if let Some(chat_id) = peer_ref.id.bare_id() {
                if let Ok(Ok(tl::enums::messages::ChatFull::Full(cf))) = tokio::time::timeout(
                    Duration::from_secs(10),
                    client.invoke(&tl::functions::messages::GetFullChat { chat_id }),
                )
                .await
                {
                    if let tl::enums::ChatFull::Full(full) = cf.full_chat {
                        if let tl::enums::ChatParticipants::Participants(ps) = full.participants {
                            return extract_chat_admin_ids(&ps.participants);
                        }
                    }
                }
            }
            HashSet::new()
        }
        _ => HashSet::new(),
    }
}

/// 从指定群组采集高质量用户线索（支持跨多群共享去重集合 `seen`、活跃度过滤与 Premium 筛选，不绕过群成员隐藏设置）。
#[allow(clippy::too_many_arguments)]
pub async fn scrape_group_leads(
    client: &Client,
    group_peer: PeerRef,
    source_group_title: &str,
    own_id: i64,
    opts: &ScrapeOptions,
    storage: &Arc<Storage>,
    seen: &mut HashSet<i64>,
    cancel: &CancellationToken,
) -> AppResult<(Vec<ScrapedLead>, ScrapeStats)> {
    if cancel.is_cancelled() {
        return Err(AppError::bad_request("服务正在关闭，已中止线索采集"));
    }
    let limit = opts.limit.clamp(1, 1000);
    let mut leads = Vec::new();
    let mut stats = ScrapeStats::default();
    let now_ts = chrono::Utc::now().timestamp();

    let extract_user_meta = |u: &User| -> (Option<i64>, bool, u8, &'static str) {
        let (ah, prem) = match &u.raw {
            // min 构造体携带的 access_hash 无法用于直接构造 InputPeerUser，避免落库误用
            tl::enums::User::User(raw) => (if raw.min { None } else { raw.access_hash }, raw.premium),
            tl::enums::User::Empty(_) => (None, false),
        };
        let (tier, label) = classify_user_activity(u, now_ts);
        (ah, prem, tier, label)
    };

    if opts.source.eq_ignore_ascii_case("active_senders") {
        let admin_ids = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止线索采集")),
            ids = fetch_group_admin_ids(client, group_peer) => ids,
        };
        let mut iter = client.iter_messages(group_peer).limit(limit.saturating_mul(3).min(2000));
        while leads.len() < limit {
            if cancel.is_cancelled() {
                if leads.is_empty() {
                    return Err(AppError::bad_request("服务正在关闭，已中止线索采集"));
                }
                break;
            }
            let next_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                r = tokio::time::timeout(Duration::from_secs(20), iter.next()) => Some(r),
            };
            let Some(next_res) = next_res else {
                if leads.is_empty() {
                    return Err(AppError::bad_request("服务正在关闭，已中止线索采集"));
                }
                break;
            };
            match next_res {
                Ok(Ok(Some(msg))) => {
                    stats.scanned += 1;
                    // 跳过入群/退群/置顶等系统服务消息，仅采集真实活跃发言者
                    if msg.action().is_some() {
                        continue;
                    }
                    let Some(Peer::User(u)) = msg.sender() else {
                        continue;
                    };
                    if u.deleted() || u.is_self() {
                        continue;
                    }
                    let Some(uid) = u.id().bare_id() else {
                        continue;
                    };
                    if uid == own_id || !seen.insert(uid) {
                        continue;
                    }
                    if opts.exclude_bots && u.is_bot() {
                        stats.filtered_bot += 1;
                        continue;
                    }
                    let is_admin = admin_ids.contains(&uid);
                    if opts.exclude_admins && is_admin {
                        stats.filtered_admin += 1;
                        continue;
                    }
                    let (access_hash, is_premium, tier, last_seen_label) = extract_user_meta(&u);
                    if opts.premium_only && !is_premium {
                        stats.filtered_non_premium += 1;
                        continue;
                    }
                    if !activity_tier_matches_filter(tier, &opts.activity_filter) {
                        stats.filtered_inactive += 1;
                        continue;
                    }
                    let username = u.username().unwrap_or_default().to_string();
                    if opts.require_username && username.is_empty() {
                        stats.filtered_no_username += 1;
                        continue;
                    }
                    if opts.exclude_dedup {
                        let st = Arc::clone(storage);
                        let is_dup = tokio::task::spawn_blocking(move || {
                            st.dedup_contains(uid).unwrap_or(false)
                        })
                        .await
                        .unwrap_or(false);
                        if is_dup {
                            stats.filtered_dedup += 1;
                            continue;
                        }
                    }
                    let phone_norm = u
                        .phone()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(|p| {
                            if p.starts_with('+') {
                                p.to_string()
                            } else {
                                format!("+{p}")
                            }
                        })
                        .unwrap_or_default();
                    leads.push(ScrapedLead {
                        user_id: uid,
                        access_hash,
                        username,
                        name: u.full_name(),
                        phone: phone_norm,
                        is_admin,
                        source: "active_sender".to_string(),
                        last_seen_label: last_seen_label.to_string(),
                        is_premium,
                        source_group: source_group_title.to_string(),
                    });
                    stats.kept += 1;
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    if !leads.is_empty()
                        && !is_auth_invalid_error(&e)
                        && !is_account_frozen_error(&e)
                        && extract_wait_error(&e).is_some()
                    {
                        break;
                    }
                    return Err(AppError::bad_request(safe_invocation_error(&e)));
                }
                Err(_) => {
                    if leads.is_empty() {
                        return Err(AppError::bad_request("读取群消息超时，请检查网络或代理后重试"));
                    }
                    break;
                }
            }
        }
    } else {
        let mut iter = client.iter_participants(group_peer);
        while leads.len() < limit && stats.scanned < limit.saturating_mul(4).min(4000) {
            if cancel.is_cancelled() {
                if leads.is_empty() {
                    return Err(AppError::bad_request("服务正在关闭，已中止线索采集"));
                }
                break;
            }
            let next_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                r = tokio::time::timeout(Duration::from_secs(20), iter.next()) => Some(r),
            };
            let Some(next_res) = next_res else {
                if leads.is_empty() {
                    return Err(AppError::bad_request("服务正在关闭，已中止线索采集"));
                }
                break;
            };
            match next_res {
                Ok(Ok(Some(part))) => {
                    stats.scanned += 1;
                    let u = &part.user;
                    if u.deleted() || u.is_self() {
                        continue;
                    }
                    let Some(uid) = u.id().bare_id() else {
                        continue;
                    };
                    if uid == own_id || !seen.insert(uid) {
                        continue;
                    }
                    if opts.exclude_bots && u.is_bot() {
                        stats.filtered_bot += 1;
                        continue;
                    }
                    // 跳过已退群成员，并仅将 Creator/Admin 计为管理员（避免误把被禁言/受限的普通成员 Role::Banned 标为管理员）
                    if matches!(part.role, grammers_client::peer::Role::Left(_)) {
                        continue;
                    }
                    let is_admin = matches!(
                        part.role,
                        grammers_client::peer::Role::Creator(_)
                            | grammers_client::peer::Role::Admin(_)
                    );
                    if opts.exclude_admins && is_admin {
                        stats.filtered_admin += 1;
                        continue;
                    }
                    let (access_hash, is_premium, tier, last_seen_label) = extract_user_meta(u);
                    if opts.premium_only && !is_premium {
                        stats.filtered_non_premium += 1;
                        continue;
                    }
                    if !activity_tier_matches_filter(tier, &opts.activity_filter) {
                        stats.filtered_inactive += 1;
                        continue;
                    }
                    let username = u.username().unwrap_or_default().to_string();
                    if opts.require_username && username.is_empty() {
                        stats.filtered_no_username += 1;
                        continue;
                    }
                    if opts.exclude_dedup {
                        let st = Arc::clone(storage);
                        let is_dup = tokio::task::spawn_blocking(move || {
                            st.dedup_contains(uid).unwrap_or(false)
                        })
                        .await
                        .unwrap_or(false);
                        if is_dup {
                            stats.filtered_dedup += 1;
                            continue;
                        }
                    }
                    let phone_norm = u
                        .phone()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(|p| {
                            if p.starts_with('+') {
                                p.to_string()
                            } else {
                                format!("+{p}")
                            }
                        })
                        .unwrap_or_default();
                    leads.push(ScrapedLead {
                        user_id: uid,
                        access_hash,
                        username,
                        name: u.full_name(),
                        phone: phone_norm,
                        is_admin,
                        source: "member".to_string(),
                        last_seen_label: last_seen_label.to_string(),
                        is_premium,
                        source_group: source_group_title.to_string(),
                    });
                    stats.kept += 1;
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    if !leads.is_empty()
                        && !is_auth_invalid_error(&e)
                        && !is_account_frozen_error(&e)
                        && extract_wait_error(&e).is_some()
                    {
                        break;
                    }
                    return Err(AppError::bad_request(safe_invocation_error(&e)));
                }
                Err(_) => {
                    if leads.is_empty() {
                        return Err(AppError::bad_request("读取群成员超时，请检查网络或代理后重试"));
                    }
                    break;
                }
            }
        }
    }

    Ok((leads, stats))
}
