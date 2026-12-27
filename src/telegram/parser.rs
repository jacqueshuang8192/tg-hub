//! Telegram 链接解析器与 Spintax 话术随机化引擎。
//!
//! - 支持解析公开 `@username`、`t.me/+invite` 私有邀请、`t.me/addlist/...` 共享文件夹与频道单条消息链接；
//! - 支持嵌套 `{选项A|选项B}` 随机话术展开及群发/私信内容长度与合法性校验。

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use url::Url;

use crate::error::{AppError, AppResult};
use crate::models::{BroadcastContent, GroupTarget, GroupTargetKind};

/// 剥离粘贴清单常见序号或项目符号前缀（如 `1. `、`2) `、`3、`、`4）`、`- `、`• `），
/// 同时兼容中文清单无空格写法（如 `1、@group`、`2.https://t.me/foo`、`3)@bar`），不误伤裸用户名。
fn strip_target_list_prefix(line: &str) -> &str {
    let s = line.trim();
    for bullet in ["- ", "* ", "• ", "· ", "▪ ", "▸ "] {
        if let Some(rest) = s.strip_prefix(bullet) {
            return rest.trim_start();
        }
    }
    let digit_len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=4).contains(&digit_len) && digit_len < s.len() {
        let after = &s[digit_len..];
        if let Some(rest) = after.strip_prefix('、').or_else(|| after.strip_prefix('）')) {
            return rest.trim_start();
        }
        if let Some(rest) = after.strip_prefix('.').or_else(|| after.strip_prefix(')')) {
            if rest.starts_with(char::is_whitespace) {
                return rest.trim_start();
            }
            let lower_rest = rest.to_ascii_lowercase();
            if rest.starts_with('@')
                || lower_rest.starts_with("http://")
                || lower_rest.starts_with("https://")
                || lower_rest.starts_with("tg://")
                || lower_rest.starts_with("t.me/")
                || lower_rest.starts_with("www.t.me/")
                || lower_rest.starts_with("telegram.me/")
                || lower_rest.starts_with("telegram.dog/")
            {
                return rest;
            }
        }
    }
    s
}

/// 剥离单条链接外层包裹的引号、括号与句末中英文标点。
fn strip_link_wrappers(mut s: &str) -> &str {
    loop {
        let next = s
            .trim()
            .trim_matches(|c| {
                matches!(
                    c,
                    '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | '【' | '】' | '（' | '）'
                )
            })
            .trim_end_matches(|c| matches!(c, '.' | '。' | '!' | '！' | ',' | '，' | ';' | '；'))
            .trim();
        if next.len() == s.len() {
            return next;
        }
        s = next;
    }
}

/// Parse and deduplicate group/channel/folder targets from user text.
/// Supports:
/// - `@username` or bare `username`
/// - `https://t.me/username`, `t.me/username`
/// - `https://t.me/+inviteHash`, `https://t.me/joinchat/inviteHash`
/// - `https://t.me/addlist/folderSlug`
/// - `tg://join?invite=...`, `tg://addlist?slug=...`, `tg://resolve?domain=...`
pub fn parse_group_targets(text: &str) -> AppResult<Vec<GroupTarget>> {
    if text.len() > 2 * 1024 * 1024 {
        return Err(AppError::bad_request("单次解析链接文本不能超过 2 MB，请分批提交。"));
    }
    // 预编译并缓存高频链接解析正则，避免每次请求重复编译 DFA
    static SPLIT_RE: OnceLock<Regex> = OnceLock::new();
    static USERNAME_RE: OnceLock<Regex> = OnceLock::new();
    static BARE_USERNAME_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();

    let cleaned = text.replace(['\u{feff}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}'], "");
    // 预处理常见粘贴清单前缀（如 `1. https://t.me/foo`、`2、@bar`、`3.https://t.me/+hash`、`• @baz`）
    let preprocessed: String = cleaned
        .lines()
        .map(strip_target_list_prefix)
        .collect::<Vec<_>>()
        .join("\n");
    let split_re = SPLIT_RE.get_or_init(|| Regex::new(r"[\s,，;；、\\]+").expect("valid split regex"));
    // 显式 @username / t.me/username / tg://resolve?domain= 兼容 4 字符 Fragment 收藏用户名（4..=32 字符）
    let username_re = USERNAME_RE
        .get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]{3,31}$").expect("valid username regex"));
    // 裸文本用户名保持 5..=32 字符，避免普通 4 字母英文词被误判为频道名
    let bare_username_re = BARE_USERNAME_RE
        .get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]{4,31}$").expect("valid bare username regex"));
    let token_re =
        TOKEN_RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]+$").expect("valid token regex"));

    let mut targets = Vec::new();
    let mut seen = HashSet::new();

    for (idx, raw) in split_re
        .split(&preprocessed)
        .map(strip_link_wrappers)
        .filter(|s| !s.is_empty())
        .enumerate()
    {
        let line_no = idx + 1;
        let parsed = parse_single_target(raw, line_no, username_re, bare_username_re, token_re)?;
        // 仅公开 @username 不区分大小写；私有邀请 hash 与共享文件夹 slug 严格区分大小写
        let dedup_key = match parsed.kind {
            GroupTargetKind::Public => format!("public:{}", parsed.value.to_ascii_lowercase()),
            GroupTargetKind::Invite => format!("invite:{}", parsed.value),
            GroupTargetKind::Folder => format!("folder:{}", parsed.value),
        };
        if seen.insert(dedup_key) {
            targets.push(parsed);
        }
    }

    if targets.is_empty() {
        return Err(AppError::bad_request("请先填写群组或频道链接，每行一个。"));
    }
    Ok(targets)
}

/// 从 Telegram 官方子域主机名（如 `durov.t.me` / `durov.telegram.me` / `durov.telegram.dog`）提取合法用户名；
/// 排除 `www` 与保留路径，返回 `Some(username)`。
fn extract_tme_subdomain_host(host: &str) -> Option<&str> {
    let sub = host
        .strip_suffix(".t.me")
        .or_else(|| host.strip_suffix(".telegram.me"))
        .or_else(|| host.strip_suffix(".telegram.dog"))?;
    if sub.is_empty()
        || sub.contains('.')
        || sub.eq_ignore_ascii_case("www")
        || crate::tasks::workers::is_telegram_reserved_path_segment(sub)
    {
        return None;
    }
    let bytes = sub.as_bytes();
    if (4..=32).contains(&bytes.len())
        && bytes[0].is_ascii_alphabetic()
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        Some(sub)
    } else {
        None
    }
}

/// 判断无协议文本是否以 Telegram 官方子域短链开头（如 `durov.t.me` / `durov.t.me/42`）。
fn is_bare_tme_subdomain_url(lower: &str) -> bool {
    let host_part = lower.split(['/', '?', '#']).next().unwrap_or("");
    extract_tme_subdomain_host(host_part).is_some()
}

fn parse_single_target(
    raw: &str,
    line_no: usize,
    username_re: &Regex,
    bare_username_re: &Regex,
    token_re: &Regex,
) -> AppResult<GroupTarget> {
    // 1. @username
    if let Some(u) = raw.strip_prefix('@') {
        if username_re.is_match(u) && !crate::tasks::workers::is_telegram_reserved_path_segment(u) {
            return Ok(make_target(GroupTargetKind::Public, u));
        }
        return Err(AppError::bad_request(format!(
            "第 {line_no} 行格式无效（{raw}），请填写有效的 @群组或频道用户名。"
        )));
    }

    // 2. tg:// links
    if raw.to_ascii_lowercase().starts_with("tg://") {
        let url = Url::parse(raw)
            .map_err(|_| AppError::bad_request(format!("第 {line_no} 行不是有效的 tg:// 链接。")))?;
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        let qp = |k: &str| {
            url.query_pairs()
                .find(|(key, _)| key.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.into_owned())
        };
        match host.as_str() {
            "join" => {
                if let Some(inv) = qp("invite")
                    .map(|s| s.trim().trim_start_matches('+').to_string())
                    .filter(|s| token_re.is_match(s))
                {
                    return Ok(make_target(GroupTargetKind::Invite, &inv));
                }
            }
            "addlist" => {
                if let Some(slug) = qp("slug")
                    .map(|s| s.trim().to_string())
                    .filter(|s| token_re.is_match(s))
                {
                    return Ok(make_target(GroupTargetKind::Folder, &slug));
                }
            }
            "resolve" => {
                if let Some(dom) = qp("domain")
                    .map(|s| s.trim().trim_start_matches('@').to_string())
                    .filter(|s| {
                        username_re.is_match(s)
                            && !crate::tasks::workers::is_telegram_reserved_path_segment(s)
                    })
                {
                    return Ok(make_target(GroupTargetKind::Public, &dom));
                }
            }
            _ => {}
        }
        return Err(AppError::bad_request(format!(
            "第 {line_no} 行不是群组或频道链接。"
        )));
    }

    // 3. URL (t.me / telegram.me / telegram.dog，兼容带 www. 前缀的无协议链接与官方 <username>.t.me 子域链接)
    let lower = raw.to_ascii_lowercase();
    if lower.contains("://")
        || lower.starts_with("t.me/")
        || lower.starts_with("www.t.me/")
        || lower.starts_with("telegram.me/")
        || lower.starts_with("www.telegram.me/")
        || lower.starts_with("telegram.dog/")
        || lower.starts_with("www.telegram.dog/")
        || is_bare_tme_subdomain_url(&lower)
    {
        let normalized = if lower.contains("://") {
            raw.to_string()
        } else {
            format!("https://{raw}")
        };
        let url = Url::parse(&normalized)
            .map_err(|_| AppError::bad_request(format!("第 {line_no} 行链接格式无效。")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(AppError::bad_request(format!(
                "第 {line_no} 行仅支持 http/https 或 tg:// 协议的 Telegram 链接。"
            )));
        }
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        let segs: Vec<&str> = url
            .path_segments()
            .map(|s| s.filter(|p| !p.is_empty()).collect())
            .unwrap_or_default();
        if let Some(sub_user) = extract_tme_subdomain_host(&host) {
            if segs.is_empty() {
                return Ok(make_target(GroupTargetKind::Public, sub_user));
            }
            return Err(AppError::bad_request(format!(
                "第 {line_no} 行请填写群组或频道链接，不是消息链接。"
            )));
        }
        if !matches!(
            host.as_str(),
            "t.me"
                | "www.t.me"
                | "telegram.me"
                | "www.telegram.me"
                | "telegram.dog"
                | "www.telegram.dog"
        ) {
            return Err(AppError::bad_request(format!(
                "第 {line_no} 行请使用 Telegram 群组或频道链接。"
            )));
        }

        match segs.as_slice() {
            [first] => {
                if let Some(hash) = first.strip_prefix('+') {
                    if token_re.is_match(hash) {
                        return Ok(make_target(GroupTargetKind::Invite, hash));
                    }
                }
                if crate::tasks::workers::is_telegram_reserved_path_segment(first) {
                    return Err(AppError::bad_request(format!(
                        "第 {line_no} 行是 Telegram 系统保留路径，请填写群组或频道链接。"
                    )));
                }
                if username_re.is_match(first) {
                    return Ok(make_target(GroupTargetKind::Public, first));
                }
            }
            [kw, hash] if kw.eq_ignore_ascii_case("joinchat") => {
                let clean_hash = hash.trim_start_matches('+');
                if token_re.is_match(clean_hash) {
                    return Ok(make_target(GroupTargetKind::Invite, clean_hash));
                }
                return Err(AppError::bad_request(format!(
                    "第 {line_no} 行请填写有效的群组邀请链接。"
                )));
            }
            [kw, slug] if kw.eq_ignore_ascii_case("addlist") && token_re.is_match(slug) => {
                return Ok(make_target(GroupTargetKind::Folder, slug));
            }
            [kw, user]
                if kw.eq_ignore_ascii_case("s")
                    && username_re.is_match(user)
                    && !crate::tasks::workers::is_telegram_reserved_path_segment(user) =>
            {
                return Ok(make_target(GroupTargetKind::Public, user));
            }
            _ => {
                return Err(AppError::bad_request(format!(
                    "第 {line_no} 行请填写群组或频道链接，不是消息链接。"
                )));
            }
        }
    }

    // 4. Bare username (5..=32 chars)
    if bare_username_re.is_match(raw)
        && !crate::tasks::workers::is_telegram_reserved_path_segment(raw)
    {
        return Ok(make_target(GroupTargetKind::Public, raw));
    }

    Err(AppError::bad_request(format!(
        "第 {line_no} 行格式无效（{raw}），请填写 @群组或频道用户名 或 t.me 邀请链接。"
    )))
}

fn make_target(kind: GroupTargetKind, value: &str) -> GroupTarget {
    let (link, label) = match kind {
        GroupTargetKind::Public => (format!("https://t.me/{value}"), format!("@{value}")),
        GroupTargetKind::Invite => {
            let short = if value.chars().count() > 10 {
                let head: String = value.chars().take(10).collect();
                format!("{head}…")
            } else {
                value.to_string()
            };
            (format!("https://t.me/+{value}"), format!("邀请链接 {short}"))
        }
        GroupTargetKind::Folder => (
            format!("https://t.me/addlist/{value}"),
            format!("共享文件夹 {value}"),
        ),
    };
    GroupTarget {
        kind,
        value: value.to_string(),
        link,
        label,
    }
}

pub fn format_group_targets(targets: &[GroupTarget]) -> String {
    targets
        .iter()
        .map(|t| match t.kind {
            GroupTargetKind::Public => format!("@{}", t.value),
            _ => t.link.clone(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone)]
pub enum MessageSource {
    Username { username: String, msg_id: i32 },
    ChannelId { bare_channel_id: i64, msg_id: i32 },
}

/// Parse single channel/group message link:
/// - `https://t.me/channelname/123`
/// - `https://t.me/s/channelname/123`
/// - `https://t.me/c/1234567890/123`
/// - `tg://privatepost?channel=1234567890&post=123`
/// - `tg://resolve?domain=channelname&post=123`
pub fn parse_message_link(link: &str) -> AppResult<MessageSource> {
    if link.len() > 2048 {
        return Err(AppError::bad_request("消息链接长度超出限制"));
    }
    let cleaned = link.replace(['\u{feff}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}'], "");
    let raw = strip_link_wrappers(cleaned.trim());
    if raw.is_empty() {
        return Err(AppError::bad_request(
            "请输入单条频道消息链接，例如 https://t.me/channelname/123",
        ));
    }
    let lower = raw.to_ascii_lowercase();
    // 兼容 Telegram 客户端深链：tg://privatepost?channel=...&post=... / tg://resolve?domain=...&post=...
    if lower.starts_with("tg://") {
        static TG_DOMAIN_RE: OnceLock<Regex> = OnceLock::new();
        let domain_re = TG_DOMAIN_RE.get_or_init(|| {
            Regex::new(r"^[A-Za-z][A-Za-z0-9_]{3,31}$").expect("valid tg domain regex")
        });
        let url = Url::parse(raw).map_err(|_| {
            AppError::bad_request("请输入单条频道消息链接，例如 https://t.me/channelname/123")
        })?;
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        let qp = |k: &str| {
            url.query_pairs()
                .find(|(key, _)| key.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.into_owned())
        };
        match host.as_str() {
            "privatepost" => {
                let chan = qp("channel")
                    .and_then(|v| v.trim().parse::<i64>().ok())
                    .filter(|&v| v > 0)
                    .ok_or_else(|| AppError::bad_request("私有频道编号无效"))?;
                let post = qp("post")
                    .and_then(|v| v.trim().parse::<i32>().ok())
                    .filter(|&v| v > 0)
                    .ok_or_else(|| AppError::bad_request("消息编号无效"))?;
                return Ok(MessageSource::ChannelId {
                    bare_channel_id: chan,
                    msg_id: post,
                });
            }
            "resolve" => {
                let dom = qp("domain")
                    .map(|v| v.trim().trim_start_matches('@').to_string())
                    .filter(|s| {
                        domain_re.is_match(s)
                            && !crate::tasks::workers::is_telegram_reserved_path_segment(s)
                    })
                    .ok_or_else(|| {
                        AppError::bad_request(
                            "请输入单条频道消息链接，例如 https://t.me/channelname/123",
                        )
                    })?;
                let post = qp("post")
                    .and_then(|v| v.trim().parse::<i32>().ok())
                    .filter(|&v| v > 0)
                    .ok_or_else(|| {
                        AppError::bad_request(
                            "链接必须包含消息编号；频道首页链接无法指定要转发的消息。",
                        )
                    })?;
                return Ok(MessageSource::Username {
                    username: dom,
                    msg_id: post,
                });
            }
            _ => {
                return Err(AppError::bad_request(
                    "请输入单条频道消息链接，例如 https://t.me/channelname/123",
                ));
            }
        }
    }
    let normalized = if raw.contains("://") {
        raw.to_string()
    } else if lower.starts_with("t.me/")
        || lower.starts_with("www.t.me/")
        || lower.starts_with("telegram.me/")
        || lower.starts_with("www.telegram.me/")
        || lower.starts_with("telegram.dog/")
        || lower.starts_with("www.telegram.dog/")
        || is_bare_tme_subdomain_url(&lower)
    {
        format!("https://{raw}")
    } else {
        return Err(AppError::bad_request(
            "请输入单条频道消息链接，例如 https://t.me/channelname/123",
        ));
    };

    let url = Url::parse(&normalized).map_err(|_| {
        AppError::bad_request("请输入单条频道消息链接，例如 https://t.me/channelname/123")
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AppError::bad_request(
            "请输入单条频道消息链接，例如 https://t.me/channelname/123",
        ));
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if let Some(sub_user) = extract_tme_subdomain_host(&host) {
        static SUBDOMAIN_MSG_RE: OnceLock<Regex> = OnceLock::new();
        let sub_msg_re = SUBDOMAIN_MSG_RE.get_or_init(|| {
            Regex::new(r"^/(?:[1-9][0-9]*/)?([1-9][0-9]*)/?$").expect("valid subdomain msg regex")
        });
        if let Some(caps) = sub_msg_re.captures(url.path()) {
            let msg_id: i32 = caps[1]
                .parse()
                .map_err(|_| AppError::bad_request("消息编号无效"))?;
            return Ok(MessageSource::Username {
                username: sub_user.to_string(),
                msg_id,
            });
        }
        return Err(AppError::bad_request(
            "链接必须包含消息编号；频道首页链接无法指定要转发的消息。",
        ));
    }
    if !matches!(
        host.as_str(),
        "t.me"
            | "www.t.me"
            | "telegram.me"
            | "www.telegram.me"
            | "telegram.dog"
            | "www.telegram.dog"
    ) {
        return Err(AppError::bad_request(
            "请输入单条频道消息链接，例如 https://t.me/channelname/123",
        ));
    }

    static PRIVATE_MSG_RE: OnceLock<Regex> = OnceLock::new();
    static PUBLIC_MSG_RE: OnceLock<Regex> = OnceLock::new();

    let path = url.path();
    // 兼容普通私有频道/群组（/c/<id>/<msg>）与论坛话题群组（/c/<id>/<topic>/<msg>），忽略 /c/ 大小写
    let private_re = PRIVATE_MSG_RE.get_or_init(|| {
        Regex::new(r"^/[cC]/([1-9][0-9]*)(?:/[1-9][0-9]*)?/([1-9][0-9]*)/?$")
            .expect("valid private msg regex")
    });
    if let Some(caps) = private_re.captures(path) {
        let bare_id: i64 = caps[1]
            .parse()
            .map_err(|_| AppError::bad_request("私有频道编号无效"))?;
        let msg_id: i32 = caps[2]
            .parse()
            .map_err(|_| AppError::bad_request("消息编号无效"))?;
        return Ok(MessageSource::ChannelId {
            bare_channel_id: bare_id,
            msg_id,
        });
    }

    // 兼容公开频道/群组（/<user>/<msg>、/s/<user>/<msg>）与公开话题群（/<user>/<topic>/<msg>），忽略 /s/ 大小写，
    // 同时拦截 Telegram 保留功能路径（joinchat/addlist/share 等）避免邀请链接或文件夹链接被误判为频道单条消息链接
    let public_re = PUBLIC_MSG_RE.get_or_init(|| {
        Regex::new(r"^/(?:[sS]/)?([A-Za-z][A-Za-z0-9_]{3,31})(?:/[1-9][0-9]*)?/([1-9][0-9]*)/?$")
            .expect("valid public msg regex")
    });
    if let Some(caps) = public_re.captures(path) {
        let username = caps[1].to_string();
        if crate::tasks::workers::is_telegram_reserved_path_segment(&username) {
            return Err(AppError::bad_request(
                "请输入单条频道或群组消息链接，而非邀请链接/功能链接。",
            ));
        }
        let msg_id: i32 = caps[2]
            .parse()
            .map_err(|_| AppError::bad_request("消息编号无效"))?;
        return Ok(MessageSource::Username { username, msg_id });
    }

    Err(AppError::bad_request(
        "链接必须包含消息编号；频道首页链接无法指定要转发的消息。",
    ))
}

pub fn validate_broadcast_content(content: &BroadcastContent, allow_photo: bool) -> AppResult<()> {
    let pm = content.parse_mode.trim().to_ascii_lowercase();
    if !pm.is_empty() && !matches!(pm.as_str(), "plain" | "markdown" | "html") {
        return Err(AppError::bad_request("不支持的富文本格式（仅支持 plain / markdown / html）。"));
    }
    match content.kind.as_str() {
        "text" => {
            if content.text.trim().is_empty() {
                return Err(AppError::bad_request("请输入发送文字。"));
            }
            let units: usize = content.text.encode_utf16().count();
            if units > 4096 {
                return Err(AppError::bad_request(
                    "文字最多 4096 个字符单位（部分表情占 2 个）。",
                ));
            }
            Ok(())
        }
        "forward" => {
            parse_message_link(&content.link)?;
            Ok(())
        }
        "photo" if allow_photo => {
            if content.image_paths.len() > 100 {
                return Err(AppError::bad_request("图片轮播池最多支持 100 张图片。"));
            }
            let has_single = content
                .image_path
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            let has_pool = content.image_paths.iter().any(|s| !s.trim().is_empty());
            if !has_single && !has_pool {
                return Err(AppError::bad_request("请先上传至少一张图片。"));
            }
            let units: usize = content.text.encode_utf16().count();
            if units > 1024 {
                return Err(AppError::bad_request(
                    "图片配文最多 1024 个字符单位（部分表情占 2 个）。",
                ));
            }
            Ok(())
        }
        "document" if allow_photo => {
            let has_doc = content
                .file_path
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !has_doc {
                return Err(AppError::bad_request("请先上传视频、PDF 或文档附件。"));
            }
            let units: usize = content.text.encode_utf16().count();
            if units > 1024 {
                return Err(AppError::bad_request(
                    "附件配文最多 1024 个字符单位（部分表情占 2 个）。",
                ));
            }
            Ok(())
        }
        "poll" => {
            let poll = content
                .poll
                .as_ref()
                .ok_or_else(|| AppError::bad_request("请填写投票问题与至少 2 个选项。"))?;
            validate_poll_config(poll)
        }
        _ => Err(AppError::bad_request("不支持的发送模式。")),
    }
}

/// 校验 Telegram 原生投票/知识问答（`InputMediaPoll`）参数合法性与 UTF-16 上限。
pub fn validate_poll_config(poll: &crate::models::BroadcastPollConfig) -> AppResult<()> {
    let q = poll.question.trim();
    if q.is_empty() {
        return Err(AppError::bad_request("请填写投票问题标题。"));
    }
    if q.encode_utf16().count() > 255 {
        return Err(AppError::bad_request(
            "投票问题最多 255 个字符单位（Telegram 协议限制）。",
        ));
    }
    let clean_opts: Vec<&str> = poll
        .options
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if clean_opts.len() < 2 {
        return Err(AppError::bad_request("投票至少需要填写 2 个非空选项。"));
    }
    if clean_opts.len() > 10 {
        return Err(AppError::bad_request("Telegram 投票最多支持 10 个选项。"));
    }
    let mut seen = std::collections::HashSet::new();
    for opt in &clean_opts {
        if opt.encode_utf16().count() > 100 {
            return Err(AppError::bad_request(
                "单个投票选项最多 100 个字符单位（Telegram 协议限制）。",
            ));
        }
        if !seen.insert(opt.to_lowercase()) {
            return Err(AppError::bad_request(format!(
                "投票选项存在重复内容：「{opt}」"
            )));
        }
    }
    if poll.quiz {
        if poll.multiple_choice {
            return Err(AppError::bad_request(
                "知识问答模式（Quiz）不支持多选，请关闭「允许多选」。",
            ));
        }
        match poll.correct_option {
            Some(idx) if idx < clean_opts.len() => {}
            _ => {
                return Err(AppError::bad_request(
                    "知识问答模式（Quiz）必须指定一个有效的正确答案选项。",
                ));
            }
        }
        if poll.solution.trim().encode_utf16().count() > 200 {
            return Err(AppError::bad_request(
                "知识问答解析说明最多 200 个字符单位。",
            ));
        }
    }
    Ok(())
}

/// Render Spintax randomization `{option1|option2|option3}` (including nested braces)
/// and `{{rand4}}` random alphanumeric tokens. Blocks without `|` are preserved verbatim.
pub fn render_spintax(input: &str) -> String {
    use rand::Rng;

    let mut rng = rand::rng();
    let mut current = input.to_string();

    // Replace {{rand4}} / {{rand6}} / {{rand8}} placeholders first (bounded at 128 total expansions)
    const ALPHANUM: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    for (needle, width) in [("{{rand4}}", 4usize), ("{{rand6}}", 6usize), ("{{rand8}}", 8usize)] {
        for _ in 0..128 {
            let Some(pos) = current.find(needle) else {
                break;
            };
            let tag: String = (0..width)
                .map(|_| ALPHANUM[rng.random_range(0..ALPHANUM.len())] as char)
                .collect();
            current.replace_range(pos..pos + needle.len(), &tag);
        }
    }

    // 使用栈结构迭代展开最内层 `{a|b|...}`（支持最多 128 处展开），
    // 自动跳过不含 `|` 的 `{{变量}}` 与普通 `{字面量}`，确保 `{欢迎 {{name}}|您好 {{name}}}` 等混合模板正确展开。
    for _ in 0..128 {
        let bytes = current.as_bytes();
        let mut stack: Vec<usize> = Vec::new();
        let mut chosen_span: Option<(usize, usize)> = None;
        let mut i = 0usize;

        while i < bytes.len() {
            if bytes[i] == b'{' {
                // 检查是否为不含嵌套花括号与 `|` 的模板占位符 `{{var}}`，若是则原子跳过
                if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                    let mut j = i + 2;
                    let mut is_placeholder = false;
                    while j + 1 < bytes.len() {
                        match bytes[j] {
                            b'{' | b'|' => break,
                            b'}' if bytes[j + 1] == b'}' => {
                                is_placeholder = j > i + 2;
                                j += 2;
                                break;
                            }
                            b'}' => break,
                            _ => j += 1,
                        }
                    }
                    if is_placeholder {
                        i = j;
                        continue;
                    }
                }
                stack.push(i);
                i += 1;
            } else if bytes[i] == b'}' {
                if let Some(open_idx) = stack.pop() {
                    let inner = &current[open_idx + 1..i];
                    if inner.contains('|') {
                        chosen_span = Some((open_idx, i));
                        break;
                    }
                    // 普通 `{字面量}` 不含 `|`，保留原样同时保持外层栈帧不丢失
                }
                i += 1;
            } else {
                i += 1;
            }
        }

        let Some((start, end)) = chosen_span else {
            break;
        };
        let picked = {
            let options: Vec<&str> = current[start + 1..end].split('|').collect();
            options[rng.random_range(0..options.len())].to_string()
        };
        current.replace_range(start..=end, &picked);
    }

    current
}

/// 话术上下文动态变量集合（用于私信、自动回复与群发的个性化渲染）。
#[derive(Debug, Clone, Default)]
pub struct TemplateContext<'a> {
    pub name: &'a str,
    pub username: &'a str,
    pub group_title: &'a str,
    pub keyword: &'a str,
}

/// 渲染 Spintax 随机话术并替换上下文动态变量：
/// `{{name}}` / `{{first_name}}` / `{{username}}` / `{{group_title}}` / `{{group}}` / `{{keyword}}` / `{{date}}` / `{{time}}`。
pub fn render_message_template(input: &str, ctx: &TemplateContext<'_>) -> String {
    let rendered = render_spintax(input);
    if !rendered.contains("{{") {
        return rendered;
    }

    let trimmed_name = ctx.name.trim();
    let display_name = if trimmed_name.is_empty() || trimmed_name == "未设置姓名" {
        "朋友"
    } else {
        trimmed_name
    };
    let first_name = display_name
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(display_name);

    let uname_clean = ctx.username.trim().trim_start_matches('@');
    let uname_display = if uname_clean.is_empty() {
        String::new()
    } else {
        format!("@{uname_clean}")
    };

    let now = chrono::Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let time_str = now.format("%H:%M").to_string();

    // 单遍线性扫描替换模板变量：杜绝客户昵称或群名中自带 `{{date}}` / `{{group_title}}` 时触发二次模板注入。
    let mut out = String::with_capacity(rendered.len() + 32);
    let mut rest = rendered.as_str();
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        };
        let key = &after_open[..close];
        match key {
            "name" => out.push_str(display_name),
            "first_name" => out.push_str(first_name),
            "username" => out.push_str(uname_display.as_str()),
            "group_title" | "group" => out.push_str(ctx.group_title.trim()),
            "keyword" => out.push_str(ctx.keyword.trim()),
            "date" => out.push_str(date_str.as_str()),
            "time" => out.push_str(time_str.as_str()),
            _ => {
                // 保留未知 `{{...}}` 原样，继续扫描剩余部分（不跳过内部的 `{{`）
                out.push_str("{{");
                rest = after_open;
                continue;
            }
        }
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    out
}

/// 对来自 Telegram 对端的不可信动态变量按目标解析模式做安全转义，防止昵称/群名中包含
/// 畸形 `tg://user?id=bad` 链接或未闭合标记导致 HTML/Markdown 解析器异常或排版破坏。
pub fn escape_for_parse_mode<'a>(text: &'a str, parse_mode: &str) -> Cow<'a, str> {
    match parse_mode.trim().to_ascii_lowercase().as_str() {
        "html" => {
            if !text.bytes().any(|b| matches!(b, b'&' | b'<' | b'>' | b'"')) {
                return Cow::Borrowed(text);
            }
            let mut out = String::with_capacity(text.len() + 16);
            for ch in text.chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '"' => out.push_str("&quot;"),
                    _ => out.push(ch),
                }
            }
            Cow::Owned(out)
        }
        "markdown" => {
            if !text
                .bytes()
                .any(|b| matches!(b, b'\\' | b'[' | b']' | b'(' | b')' | b'`' | b'*' | b'_' | b'~'))
            {
                return Cow::Borrowed(text);
            }
            let mut out = String::with_capacity(text.len() + 16);
            for ch in text.chars() {
                if matches!(ch, '\\' | '[' | ']' | '(' | ')' | '`' | '*' | '_' | '~') {
                    out.push('\\');
                }
                out.push(ch);
            }
            Cow::Owned(out)
        }
        _ => Cow::Borrowed(text),
    }
}

/// 按目标消息解析模式（`plain` / `html` / `markdown`）渲染 Spintax 与动态变量，
/// 自动对来自外部的昵称、群名、命中关键词做对应格式转义。
pub fn render_message_template_for_mode(
    template: &str,
    ctx: &TemplateContext<'_>,
    parse_mode: &str,
) -> String {
    let mode = parse_mode.trim().to_ascii_lowercase();
    if mode != "html" && mode != "markdown" {
        return render_message_template(template, ctx);
    }
    let esc_name = escape_for_parse_mode(ctx.name, &mode);
    let esc_user = escape_for_parse_mode(ctx.username, &mode);
    let esc_group = escape_for_parse_mode(ctx.group_title, &mode);
    let esc_kw = escape_for_parse_mode(ctx.keyword, &mode);
    let safe_ctx = TemplateContext {
        name: esc_name.as_ref(),
        username: esc_user.as_ref(),
        group_title: esc_group.as_ref(),
        keyword: esc_kw.as_ref(),
    };
    render_message_template(template, &safe_ctx)
}

/// Telegram 普通文本消息最大长度（UTF-16 代码单元）。
pub const TELEGRAM_MAX_TEXT_UTF16: usize = 4096;
/// Telegram 图片/视频/文档配文最大长度（UTF-16 代码单元，普通账号硬上限）。
pub const TELEGRAM_MAX_CAPTION_UTF16: usize = 1024;

/// 按 Telegram 协议的 UTF-16 代码单元上限安全截断文本（Emoji 代理对按 2 单位计）。
///
/// - 未超限时零拷贝返回 `Cow::Borrowed(text)`；
/// - 超限时严格按 Unicode 字符边界截断并追加省略号 `…`，杜绝 `MESSAGE_TOO_LONG`、`MEDIA_CAPTION_TOO_LONG` 及 UTF-8 切片 panic。
pub fn truncate_telegram_text(text: &str, max_utf16_units: usize) -> Cow<'_, str> {
    if text.encode_utf16().count() <= max_utf16_units {
        return Cow::Borrowed(text);
    }
    if max_utf16_units == 0 {
        return Cow::Owned(String::new());
    }
    if max_utf16_units == 1 {
        let mut out = String::new();
        if let Some(ch) = text.chars().next() {
            if ch.len_utf16() <= 1 {
                out.push(ch);
            } else {
                out.push('…');
            }
        }
        return Cow::Owned(out);
    }
    let budget = max_utf16_units - 1;
    let mut used = 0usize;
    let mut end_byte = 0usize;
    for (idx, ch) in text.char_indices() {
        let u = ch.len_utf16();
        if used + u > budget {
            break;
        }
        used += u;
        end_byte = idx + ch.len_utf8();
    }
    let trimmed = text[..end_byte].trim_end();
    let mut out = String::with_capacity(trimmed.len() + '…'.len_utf8());
    out.push_str(trimmed);
    out.push('…');
    Cow::Owned(out)
}
