//! Telegram 多 Bot 矩阵管理与官方 Bot API 协议引擎。
//!
//! - 复用全局代理 HTTP 客户端（[`crate::notify::build_telegram_bot_client`]）与严格 Token / SSRF 校验；
//! - 封装 `getMe` / `setMyName` / `setMyShortDescription` / `setMyDescription` / `getMyCommands` /
//!   `setMyCommands` / `getWebhookInfo` / `setWebhook` / `deleteWebhook` / `getChat` / `sendMessage` /
//!   `sendPhoto` / `answerCallbackQuery` / `getUpdates` 等全量官方 Bot API 能力；
//! - 内置 [`BotRunnerManager`] 7×24 多 Bot 并发长轮询托管引擎：自动收集交互用户与群聊、触发命令/回调/
//!   关键词/正则/兜底自动回复与内联按钮菜单，并支持接入全局 AI 大模型 + 企业知识库回答私聊咨询。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rand::Rng;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::error::{AppError, AppResult};
use crate::models::{
    AppSettings, BotAutoReplyRule, BotCommandItem, BotInlineArticle, BotInlineButton,
    BotSubscriberRecord, ManagedBotPublicView, ManagedBotRecord,
};
use crate::notify::{
    build_telegram_bot_client, generate_ai_auto_reply, validate_telegram_bot_token,
    validate_webhook_url,
};
use crate::storage::{Storage, now_str};

/// Telegram Bot API 结构化错误（保留 HTTP/RPC 错误码、`retry_after` 与普通群升级超级群的 `migrate_to_chat_id`）。
#[derive(Debug, Clone)]
pub struct BotApiError {
    pub code: u16,
    pub description: String,
    pub retry_after: Option<u64>,
    pub migrate_to_chat_id: Option<i64>,
}

/// 从 Telegram Bot API 返回的失败 JSON 解析结构化错误（提取 `error_code`、`description`、`retry_after` 与 `migrate_to_chat_id`）。
pub fn parse_bot_api_error_from_json(v: &Value, status: u16) -> BotApiError {
    let code = v
        .get("error_code")
        .and_then(|c| c.as_u64())
        .map(|c| c as u16)
        .unwrap_or(status);
    let description = v
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or("未知错误")
        .to_string();
    let params = v.get("parameters");
    let retry_after = params
        .and_then(|p| p.get("retry_after"))
        .and_then(|r| r.as_u64());
    let migrate_to_chat_id = params
        .and_then(|p| p.get("migrate_to_chat_id"))
        .and_then(|m| m.as_i64())
        .filter(|&cid| cid < 0);
    BotApiError {
        code,
        description,
        retry_after,
        migrate_to_chat_id,
    }
}

impl BotApiError {
    pub fn into_app_error(self) -> AppError {
        if let Some(new_cid) = self.migrate_to_chat_id {
            return AppError::bad_request(format!(
                "该普通群已升级为超级群（新 ID: {new_cid}），系统已自动更新订阅目录，请重新发送"
            ));
        }
        let friendly = match self.code {
            401 => format!("Bot Token 无效或已被吊销 ({})", self.description),
            403 => format!("Bot 无权限或已被对方拉黑/移出群组 ({})", self.description),
            404 => format!("Bot Token 或接口路径不存在 ({})", self.description),
            409 => format!(
                "检测到该 Bot 已配置 Webhook 或有其他实例正在拉取更新，请先清除 Webhook ({})",
                self.description
            ),
            429 => match self.retry_after {
                Some(secs) => format!("Bot API 触发频率限制，请在 {secs} 秒后重试"),
                None => format!("Bot API 触发频率限制 ({})", self.description),
            },
            _ => format!("Telegram Bot API 返回错误 ({}): {}", self.code, self.description),
        };
        AppError::bad_request(friendly)
    }
}

/// 区分 Bot 在线同步/巡检失败属于「Token 吊销/无效」还是「临时代理/网络/限流故障」，
/// 避免代理抖动或 Telegram 502 把健康 Bot 误标为「Token异常」。
pub fn classify_bot_sync_error_status(err_msg: &str) -> &'static str {
    let lower = err_msg.to_ascii_lowercase();
    if err_msg.contains("Token 无效")
        || err_msg.contains("已被吊销")
        || err_msg.contains("Bot Token 或接口路径不存在")
        || err_msg.contains("Token 格式无效")
        || lower.contains("unauthorized")
        || lower.contains("401")
    {
        "Token异常"
    } else {
        "连接异常"
    }
}

/// 脱敏 Bot API 文本中可能残留的 `/bot<id>:<token>` 明文密钥片段，防止写入日志、数据库或前端报错。
pub fn sanitize_bot_error_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find("/bot") {
        let after = &rest[pos + 4..];
        let id_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if id_len > 0 && after.as_bytes().get(id_len) == Some(&b':') {
            let secret_part = &after[id_len + 1..];
            let sec_len = secret_part
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if sec_len > 0 {
                out.push_str(&rest[..pos]);
                out.push_str("/bot<redacted>");
                rest = &secret_part[sec_len..];
                continue;
            }
        }
        out.push_str(&rest[..pos + 4]);
        rest = after;
    }
    out.push_str(rest);
    out
}

/// 剥离 `reqwest::Error` 中的完整请求 URL（避免暴露 `https://api.telegram.org/bot<TOKEN>/...` 或 Webhook 凭据）并二次兜底脱敏。
fn format_bot_reqwest_error(err: reqwest::Error) -> String {
    sanitize_bot_error_text(&err.without_url().to_string())
}

/// 按 Telegram UTF-16 字符单位安全截断纯文本消息（超限时保留尾部省略号，确保总长严格 ≤ `max_units`）。
pub fn clip_bot_utf16_text(text: &str, max_units: usize) -> String {
    if max_units == 0 {
        return String::new();
    }
    if text.encode_utf16().count() <= max_units {
        return text.to_string();
    }
    let keep = max_units.saturating_sub(1);
    let mut out = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let w = ch.len_utf16();
        if units + w > keep {
            break;
        }
        out.push(ch);
        units += w;
    }
    out.push('…');
    out
}

/// 解析 Bot 的正向数字 Telegram User ID：优先返回已入库的 `stored_id`，若为 0 则回退解析 Token 前缀 `<bot_user_id>:<secret>`。
pub fn resolve_bot_user_id(stored_id: i64, token: &str) -> i64 {
    if stored_id > 0 {
        return stored_id;
    }
    token
        .trim()
        .split_once(':')
        .and_then(|(id_part, secret)| {
            if !id_part.is_empty()
                && !secret.is_empty()
                && id_part.bytes().all(|b| b.is_ascii_digit())
            {
                id_part.parse::<i64>().ok().filter(|&id| id > 0)
            } else {
                None
            }
        })
        .unwrap_or(0)
}

/// 将原始 Bot Token 脱敏为 `123456:AAH0***xyz9` 供前端/日志安全展示，绝不泄露完整密钥。
pub fn mask_bot_token(token: &str) -> String {
    let t = token.trim();
    let Some((id_part, secret)) = t.split_once(':') else {
        return "***".to_string();
    };
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        return format!("{id_part}:***");
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{id_part}:{head}***{tail}")
}

/// 将内部持久化 [`ManagedBotRecord`] 转换为前端脱敏视图（严禁输出明文 `token`）。
pub fn to_public_view(
    bot: &ManagedBotRecord,
    polling_running: bool,
    subscribers: &[BotSubscriberRecord],
) -> ManagedBotPublicView {
    let subscriber_count = subscribers.len();
    let active_subscriber_count = subscribers.iter().filter(|s| !s.blocked).count();
    ManagedBotPublicView {
        id: bot.id.clone(),
        token_masked: mask_bot_token(&bot.token),
        has_token: !bot.token.trim().is_empty(),
        bot_user_id: bot.bot_user_id,
        username: bot.username.clone(),
        name: bot.name.clone(),
        short_description: bot.short_description.clone(),
        description: bot.description.clone(),
        can_join_groups: bot.can_join_groups,
        can_read_all_group_messages: bot.can_read_all_group_messages,
        supports_inline_queries: bot.supports_inline_queries,
        webhook_url: bot.webhook_url.clone(),
        has_webhook_secret: !bot.webhook_secret.trim().is_empty(),
        webhook_pending_count: bot.webhook_pending_count,
        webhook_last_error: bot.webhook_last_error.clone(),
        polling_enabled: bot.polling_enabled,
        polling_running,
        last_update_id: bot.last_update_id,
        commands: bot.commands.clone(),
        auto_replies: bot.auto_replies.clone(),
        ai_fallback_enabled: bot.ai_fallback_enabled,
        ai_prompt: bot.ai_prompt.clone(),
        kb_categories: bot.kb_categories.clone(),
        auto_approve_join_requests: bot.auto_approve_join_requests,
        join_request_welcome_text: bot.join_request_welcome_text.clone(),
        join_request_welcome_photo_url: bot.join_request_welcome_photo_url.clone(),
        join_request_welcome_buttons: bot.join_request_welcome_buttons.clone(),
        join_request_auto_crm: bot.join_request_auto_crm,
        group_welcome_enabled: bot.group_welcome_enabled,
        group_welcome_text: bot.group_welcome_text.clone(),
        group_welcome_photo_url: bot.group_welcome_photo_url.clone(),
        group_welcome_buttons: bot.group_welcome_buttons.clone(),
        group_welcome_auto_delete_mins: bot.group_welcome_auto_delete_mins.min(60),
        group_delete_service_messages: bot.group_delete_service_messages,
        inline_articles: bot.inline_articles.clone(),
        group_antispam_enabled: bot.group_antispam_enabled,
        group_antispam_block_links: bot.group_antispam_block_links,
        group_antispam_whitelist_domains: bot.group_antispam_whitelist_domains.clone(),
        group_antispam_block_forwards: bot.group_antispam_block_forwards,
        group_antispam_keywords: bot.group_antispam_keywords.clone(),
        group_antispam_action: if bot.group_antispam_action.trim().is_empty() {
            "delete".to_string()
        } else {
            bot.group_antispam_action.clone()
        },
        group_antispam_warn_text: bot.group_antispam_warn_text.clone(),
        group_antispam_warn_auto_delete_mins: bot.group_antispam_warn_auto_delete_mins.min(60),
        group_antiflood_max_msgs: if bot.group_antiflood_max_msgs == 0 {
            0
        } else {
            bot.group_antiflood_max_msgs.clamp(2, 30)
        },
        group_captcha_enabled: bot.group_captcha_enabled,
        group_captcha_timeout_mins: normalize_group_captcha_timeout_mins(
            bot.group_captcha_timeout_mins,
        ),
        group_captcha_prompt: bot
            .group_captcha_prompt
            .trim()
            .chars()
            .take(1024)
            .collect(),
        force_sub_enabled: bot.force_sub_enabled,
        force_sub_chat_id: bot.force_sub_chat_id.clone(),
        force_sub_invite_url: bot.force_sub_invite_url.clone(),
        force_sub_prompt: bot.force_sub_prompt.clone(),
        stars_fulfillment_text: bot.stars_fulfillment_text.clone(),
        stars_fulfillment_buttons: bot.stars_fulfillment_buttons.clone(),
        stars_auto_crm: bot.stars_auto_crm,
        admin_forward_chat_id: bot.admin_forward_chat_id.clone(),
        admin_forward_mode: match bot.admin_forward_mode.trim().to_ascii_lowercase().as_str() {
            "unmatched" => "unmatched".to_string(),
            "all" => "all".to_string(),
            _ => "off".to_string(),
        },
        persistent_keyboard: sanitize_bot_reply_keyboard(&bot.persistent_keyboard),
        persistent_keyboard_placeholder: bot
            .persistent_keyboard_placeholder
            .trim()
            .chars()
            .take(64)
            .collect(),
        channel_auto_buttons_enabled: bot.channel_auto_buttons_enabled,
        channel_auto_buttons: bot.channel_auto_buttons.clone(),
        channel_auto_react_emoji: normalize_bot_react_emoji(&bot.channel_auto_react_emoji),
        duty_active_start: bot.duty_active_start.clone(),
        duty_active_end: bot.duty_active_end.clone(),
        off_hours_reply_text: bot.off_hours_reply_text.clone(),
        off_hours_cooldown_mins: bot.off_hours_cooldown_mins.min(1440),
        status: if bot.status.is_empty() {
            "待检测".to_string()
        } else {
            bot.status.clone()
        },
        last_error: bot.last_error.clone(),
        tags: bot.tags.clone(),
        remark: bot.remark.clone(),
        total_sent: bot.total_sent,
        total_received: bot.total_received,
        subscriber_count,
        active_subscriber_count,
        created_at: bot.created_at.clone(),
        updated_at: bot.updated_at.clone(),
    }
}

/// 批量导入文本解析：支持每行 `token` 或 `token | 备注 | #标签1,#标签2`，自动去重与校验格式。
pub fn parse_batch_bot_import_lines(raw: &str) -> AppResult<Vec<(String, String, Vec<String>)>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let raw_no_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    for (idx, raw_line) in raw_no_bom.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        let parts: Vec<&str> = line.split('|').map(str::trim).collect();
        let token = parts.first().copied().unwrap_or("").trim();
        if token.is_empty() {
            continue;
        }
        validate_telegram_bot_token(token).map_err(|_| {
            AppError::bad_request(format!(
                "第 {} 行 Bot Token 格式无效（应为 数字ID:密钥）",
                idx + 1
            ))
        })?;
        let remark: String = parts
            .get(1)
            .copied()
            .unwrap_or("")
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(120)
            .collect::<String>()
            .trim()
            .to_string();
        let mut tags = Vec::new();
        if let Some(raw_tags) = parts.get(2) {
            let mut tseen = HashSet::new();
            for t in raw_tags.split([',', '，', ';', '；', ' ']) {
                let clean: String = t
                    .trim()
                    .trim_start_matches('#')
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(24)
                    .collect::<String>()
                    .trim()
                    .to_string();
                if !clean.is_empty() && tseen.insert(clean.to_ascii_lowercase()) {
                    tags.push(clean);
                    if tags.len() >= 10 {
                        break;
                    }
                }
            }
        }
        if seen.insert(token.to_string()) {
            out.push((token.to_string(), remark, tags));
            if out.len() >= 50 {
                break;
            }
        }
    }
    if out.is_empty() {
        return Err(AppError::bad_request(
            "请输入至少一个有效的 Telegram Bot Token（从 @BotFather 获取）",
        ));
    }
    Ok(out)
}

/// 校验并归一化 Bot 斜杠命令列表（遵循 Telegram Bot API 规范：最多 100 条，命令 1–32 位小写字母/数字/下划线）。
pub fn validate_bot_commands(commands: &[BotCommandItem]) -> AppResult<Vec<BotCommandItem>> {
    if commands.len() > 100 {
        return Err(AppError::bad_request("单个 Bot 最多配置 100 条斜杠命令"));
    }
    let mut seen = HashSet::new();
    let mut clean = Vec::with_capacity(commands.len());
    for item in commands {
        let cmd = item
            .command
            .trim()
            .trim_start_matches('/')
            .trim()
            .to_ascii_lowercase();
        let desc = item.description.trim();
        if cmd.is_empty() && desc.is_empty() {
            continue;
        }
        let valid_cmd = !cmd.is_empty()
            && cmd.len() <= 32
            && cmd
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !valid_cmd {
            return Err(AppError::bad_request(format!(
                "命令 /{cmd} 格式无效：仅允许 1–32 位小写英文字母、数字和下划线"
            )));
        }
        let desc_chars = desc.chars().count();
        if !(1..=256).contains(&desc_chars) {
            return Err(AppError::bad_request(format!(
                "命令 /{cmd} 的说明需为 1–256 个字符"
            )));
        }
        if desc.chars().any(|c| c.is_control()) {
            return Err(AppError::bad_request(format!(
                "命令 /{cmd} 的说明不能包含换行或控制字符"
            )));
        }
        if !seen.insert(cmd.clone()) {
            return Err(AppError::bad_request(format!("存在重复的命令 /{cmd}")));
        }
        clean.push(BotCommandItem {
            command: cmd,
            description: desc.to_string(),
        });
    }
    Ok(clean)
}

/// 校验并归一化 Bot 斜杠命令作用域（Telegram Bot API `BotCommandScope`）。
pub fn normalize_bot_command_scope(raw: Option<&str>) -> AppResult<&'static str> {
    let s = raw.unwrap_or("default").trim().to_ascii_lowercase();
    match s.as_str() {
        "" | "default" => Ok("default"),
        "all_private_chats" | "private" => Ok("all_private_chats"),
        "all_group_chats" | "groups" => Ok("all_group_chats"),
        "all_chat_administrators" | "admins" => Ok("all_chat_administrators"),
        other => Err(AppError::bad_request(format!(
            "不支持的命令作用域「{other}」，可选：default / all_private_chats / all_group_chats / all_chat_administrators"
        ))),
    }
}

/// 构造 Telegram Bot API `scope` JSON 对象（`default` 返回 `None`，采用官方默认全局作用域）。
pub fn bot_command_scope_payload(scope: &str) -> Option<Value> {
    match scope {
        "all_private_chats" => Some(json!({ "type": "all_private_chats" })),
        "all_group_chats" => Some(json!({ "type": "all_group_chats" })),
        "all_chat_administrators" => Some(json!({ "type": "all_chat_administrators" })),
        _ => None,
    }
}

/// 校验并清洗 Inline Mode（`@bot 关键词`）内联卡片列表（单 Bot 最多 50 张，严格校验缩略图 HTTPS 与 SSRF）。
pub fn validate_bot_inline_articles(
    articles: &[BotInlineArticle],
) -> AppResult<Vec<BotInlineArticle>> {
    if articles.len() > 50 {
        return Err(AppError::bad_request(
            "Inline Mode 内联卡片最多配置 50 张（Telegram 单次回答上限）",
        ));
    }
    let mut out = Vec::with_capacity(articles.len());
    let mut seen_ids = HashSet::new();
    for (idx, item) in articles.iter().enumerate() {
        let title: String = item
            .title
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(128)
            .collect::<String>()
            .trim()
            .to_string();
        let message_text = item.message_text.trim().to_string();
        if title.is_empty() && item.title.trim().is_empty() && message_text.is_empty() {
            continue;
        }
        if title.is_empty() {
            return Err(AppError::bad_request(format!(
                "第 {} 张内联卡片缺少有效标题",
                idx + 1
            )));
        }
        if message_text.is_empty() {
            return Err(AppError::bad_request(format!(
                "内联卡片「{title}」缺少发送正文"
            )));
        }
        if message_text.encode_utf16().count() > 4096 {
            return Err(AppError::bad_request(format!(
                "内联卡片「{title}」正文超过 Telegram 4096 字符限制"
            )));
        }
        let description: String = item
            .description
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(256)
            .collect::<String>()
            .trim()
            .to_string();
        let keywords: String = item
            .keywords
            .trim()
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(256)
            .collect::<String>()
            .trim()
            .to_string();
        let thumb_url = item.thumb_url.trim().to_string();
        if !thumb_url.is_empty() {
            if !thumb_url.to_ascii_lowercase().starts_with("https://") {
                return Err(AppError::bad_request(format!(
                    "内联卡片「{title}」的缩略图地址必须以 https:// 开头"
                )));
            }
            if thumb_url.chars().count() > 2048 {
                return Err(AppError::bad_request(format!(
                    "内联卡片「{title}」的缩略图地址不能超过 2048 字符"
                )));
            }
            validate_webhook_url(&thumb_url)?;
        }
        let parse_mode = match item.parse_mode.trim().to_ascii_lowercase().as_str() {
            "markdown" | "md" => "markdown",
            "plain" | "text" | "" => "plain",
            _ => "html",
        }
        .to_string();
        let inline_buttons = validate_inline_buttons(&item.inline_buttons)?;
        let mut id: String = item
            .id
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(64)
            .collect();
        if id.is_empty() || !seen_ids.insert(id.clone()) {
            id = format!("art_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            seen_ids.insert(id.clone());
        }
        out.push(BotInlineArticle {
            id,
            title,
            description,
            keywords,
            message_text,
            parse_mode,
            thumb_url,
            inline_buttons,
            enabled: item.enabled,
        });
    }
    Ok(out)
}

/// 离线 Inline Mode 查询预览单条结果。
#[derive(Debug, Clone, Serialize)]
pub struct BotInlineQueryPreviewItem {
    pub id: String,
    pub title: String,
    pub description: String,
    pub rendered_text: String,
    pub parse_mode: String,
    pub thumb_url: String,
    pub inline_buttons: Vec<Vec<BotInlineButton>>,
    pub score: usize,
}

fn score_inline_article(article: &BotInlineArticle, query_lower: &str) -> Option<usize> {
    if query_lower.is_empty() {
        return Some(1);
    }
    let mut score = 0usize;
    for kw in article.keywords.split([',', '，', '|', '\n', ';', '；']) {
        let k = kw.trim().to_lowercase();
        if k.is_empty() {
            continue;
        }
        if k == query_lower {
            score += 30;
        } else if k.contains(query_lower) || query_lower.contains(&k) {
            score += 15;
        }
    }
    if article.title.to_lowercase().contains(query_lower) {
        score += 10;
    }
    if !article.description.is_empty()
        && article.description.to_lowercase().contains(query_lower)
    {
        score += 5;
    }
    if article.message_text.to_lowercase().contains(query_lower) {
        score += 2;
    }
    if score > 0 { Some(score) } else { None }
}

/// 根据用户输入构造官方 `answerInlineQuery` 的 `InlineQueryResultArticle` 数组与预览项。
pub fn build_inline_query_results_for_user(
    articles: &[BotInlineArticle],
    bot_name: &str,
    query: &str,
    first_name: &str,
    username: &str,
    user_id: i64,
) -> (Vec<Value>, Vec<BotInlineQueryPreviewItem>) {
    let q_lower = query.trim().to_lowercase();
    let mut matched: Vec<(usize, usize, &BotInlineArticle)> = Vec::new();
    for (idx, art) in articles.iter().enumerate() {
        if !art.enabled || art.title.trim().is_empty() || art.message_text.trim().is_empty() {
            continue;
        }
        if let Some(score) = score_inline_article(art, &q_lower) {
            matched.push((score, idx, art));
        }
    }
    if !q_lower.is_empty() {
        matched.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    let mut api_results = Vec::new();
    let mut previews = Vec::new();
    for (score, _, art) in matched.into_iter().take(50) {
        let rendered = render_bot_reply_template_with_context_for_mode(
            &art.message_text,
            first_name,
            username,
            user_id,
            bot_name,
            "",
            query.trim(),
            &art.parse_mode,
        );
        let rendered_buttons = render_bot_rule_inline_buttons(
            &art.inline_buttons,
            first_name,
            username,
            user_id,
            bot_name,
            "",
            query.trim(),
        );
        let mut content = json!({
            "message_text": rendered,
        });
        let pm_opt = match art.parse_mode.trim().to_ascii_lowercase().as_str() {
            "html" => Some("HTML"),
            "markdown" | "md" => Some("Markdown"),
            _ => None,
        };
        if let Some(pm) = pm_opt {
            content["parse_mode"] = json!(pm);
        }
        let mut obj = json!({
            "type": "article",
            "id": art.id,
            "title": art.title,
            "input_message_content": content,
        });
        if !art.description.is_empty() {
            obj["description"] = json!(art.description);
        }
        if !art.thumb_url.is_empty() {
            obj["thumbnail_url"] = json!(art.thumb_url);
        }
        if let Some(markup) = build_inline_keyboard_markup(&rendered_buttons) {
            obj["reply_markup"] = markup;
        }
        api_results.push(obj);
        previews.push(BotInlineQueryPreviewItem {
            id: art.id.clone(),
            title: art.title.clone(),
            description: art.description.clone(),
            rendered_text: rendered,
            parse_mode: art.parse_mode.clone(),
            thumb_url: art.thumb_url.clone(),
            inline_buttons: rendered_buttons,
            score,
        });
    }
    (api_results, previews)
}

/// 离线模拟 `@bot 关键词` Inline Mode 查询结果。
pub fn simulate_bot_inline_query(
    articles: &[BotInlineArticle],
    bot_name: &str,
    query: &str,
    sample_first_name: &str,
    sample_username: &str,
) -> Vec<BotInlineQueryPreviewItem> {
    let fname = if sample_first_name.trim().is_empty() {
        "测试客户"
    } else {
        sample_first_name.trim()
    };
    let uname = sample_username.trim().trim_start_matches('@');
    let (_, previews) =
        build_inline_query_results_for_user(articles, bot_name, query, fname, uname, 100001);
    previews
}
pub fn validate_inline_buttons(
    rows: &[Vec<BotInlineButton>],
) -> AppResult<Vec<Vec<BotInlineButton>>> {
    if rows.len() > 8 {
        return Err(AppError::bad_request("内联键盘最多支持 8 行按钮"));
    }
    let mut out = Vec::new();
    for row in rows {
        if row.len() > 8 {
            return Err(AppError::bad_request("单行最多支持 8 个内联按钮"));
        }
        let mut clean_row = Vec::new();
        for btn in row {
            let text: String = btn
                .text
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect::<String>()
                .trim()
                .to_string();
            let url = btn.url.trim().to_string();
            let cb = btn.callback_data.trim().to_string();
            let web_app_url = btn.web_app_url.trim().to_string();
            let copy_text = btn.copy_text.trim().to_string();
            if text.is_empty()
                && btn.text.trim().is_empty()
                && url.is_empty()
                && cb.is_empty()
                && web_app_url.is_empty()
                && copy_text.is_empty()
            {
                continue;
            }
            if text.is_empty() {
                return Err(AppError::bad_request("内联按钮标题不能为空"));
            }
            let action_count = [!url.is_empty(), !cb.is_empty(), !web_app_url.is_empty(), !copy_text.is_empty()]
                .into_iter()
                .filter(|&x| x)
                .count();
            if action_count > 1 {
                return Err(AppError::bad_request(format!(
                    "按钮「{text}」只能选择一种动作（外链 / 回调 / Mini App / 一键复制不可同时填写）"
                )));
            }
            if !url.is_empty() {
                if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的跳转链接不能包含空格或控制字符"
                    )));
                }
                let lower = url.to_ascii_lowercase();
                if !lower.starts_with("https://")
                    && !lower.starts_with("http://")
                    && !lower.starts_with("tg://")
                {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的跳转链接必须以 https://、http:// 或 tg:// 开头"
                    )));
                }
                if url.len() > 1024 {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的链接长度不能超过 1024 字符"
                    )));
                }
                if !lower.starts_with("tg://") {
                    validate_webhook_url(&url).map_err(|e| {
                        AppError::bad_request(format!("按钮「{text}」的跳转链接无效: {e}"))
                    })?;
                }
                clean_row.push(BotInlineButton {
                    text,
                    url,
                    ..Default::default()
                });
            } else if !web_app_url.is_empty() {
                if web_app_url.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的 Mini App 地址不能包含空格或控制字符"
                    )));
                }
                if !web_app_url.to_ascii_lowercase().starts_with("https://") {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的 Mini App 地址必须以 https:// 开头"
                    )));
                }
                if web_app_url.len() > 1024 {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的 Mini App 地址长度不能超过 1024 字符"
                    )));
                }
                validate_webhook_url(&web_app_url).map_err(|e| {
                    AppError::bad_request(format!("按钮「{text}」的 Mini App 地址无效: {e}"))
                })?;
                clean_row.push(BotInlineButton {
                    text,
                    web_app_url,
                    ..Default::default()
                });
            } else if !copy_text.is_empty() {
                if copy_text.chars().count() > 256 {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的一键复制文本不能超过 256 字符"
                    )));
                }
                if copy_text.chars().any(|c| c.is_control() && c != '\n') {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的一键复制文本不能包含非法控制字符"
                    )));
                }
                clean_row.push(BotInlineButton {
                    text,
                    copy_text,
                    ..Default::default()
                });
            } else if !cb.is_empty() {
                if cb.chars().any(|c| c.is_control()) {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的回调数据 (callback_data) 不能包含换行或控制字符"
                    )));
                }
                if cb.len() > 64 {
                    return Err(AppError::bad_request(format!(
                        "按钮「{text}」的回调数据 (callback_data) 不能超过 64 字节"
                    )));
                }
                clean_row.push(BotInlineButton {
                    text,
                    callback_data: cb,
                    ..Default::default()
                });
            } else {
                return Err(AppError::bad_request(format!(
                    "按钮「{text}」请填写跳转链接 (URL)、回调标识、Mini App 地址或一键复制文本"
                )));
            }
        }
        if !clean_row.is_empty() {
            out.push(clean_row);
        }
    }
    Ok(out)
}

/// 校验并规范化 Bot 客户私聊实时抄送/人工转接客服群配置（防非法 Chat ID 或无效模式入库）。
pub fn normalize_admin_forward_config(
    raw_mode: &str,
    raw_chat_id: &str,
) -> AppResult<(String, String)> {
    let mode = match raw_mode.trim().to_ascii_lowercase().as_str() {
        "" | "off" => "off".to_string(),
        "unmatched" => "unmatched".to_string(),
        "all" => "all".to_string(),
        _ => {
            return Err(AppError::bad_request(
                "客服私聊转发模式仅支持 off / unmatched / all",
            ));
        }
    };
    let raw_cid = raw_chat_id.trim();
    let clean_cid = if raw_cid.is_empty() {
        String::new()
    } else {
        let (base_raw, thread_opt) = parse_bot_chat_target_and_thread(raw_cid);
        let clean_base = if let Ok(n) = base_raw.parse::<i64>() {
            if n == 0 || n == i64::MIN {
                return Err(AppError::bad_request(
                    "管理员/客服通知群 Chat ID 不能为 0 或非法边界值",
                ));
            }
            n.to_string()
        } else {
            let uname = base_raw.trim_start_matches('@');
            if uname.len() < 3
                || uname.len() > 64
                || !uname.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(AppError::bad_request(
                    "管理员/客服通知群 Chat ID 需为数字（如 -100... 或 -100...#话题ID）或有效 @公开群名",
                ));
            }
            format!("@{uname}")
        };
        match thread_opt {
            Some(tid) => format!("{clean_base}#{tid}"),
            None => clean_base,
        }
    };
    if mode != "off" && clean_cid.is_empty() {
        return Err(AppError::bad_request(
            "开启客户来信实时转接客服群前，请填写目标管理员或客服通知群 Chat ID",
        ));
    }
    Ok((mode, clean_cid))
}

/// 纯函数：判断当前入站私聊消息是否需要实时转接抄送至管理员/客服通知群（内置防死循环保护）。
pub fn should_forward_bot_pm_to_admin(
    mode: &str,
    admin_chat_id: &str,
    incoming_chat_type: &str,
    incoming_chat_id: i64,
    matched_rule: bool,
) -> bool {
    let cid = admin_chat_id.trim();
    if cid.is_empty() || incoming_chat_type != "private" || incoming_chat_id <= 0 {
        return false;
    }
    let (base_target, _) = parse_bot_chat_target_and_thread(cid);
    if base_target == incoming_chat_id.to_string() {
        return false;
    }
    match mode.trim().to_ascii_lowercase().as_str() {
        "all" => true,
        "unmatched" => !matched_rule,
        _ => false,
    }
}

fn escape_bot_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn escape_bot_markdown_legacy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '*' | '_' | '`' | '[') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// 按目标消息 `parse_mode` 对动态用户变量值做最小必要转义（HTML 转义 `&<>"`，旧版 Markdown 转义 `*_`[`），
/// 既保留运营人员模板中的合法富文本标签，又防止昵称含 `<3` / `A & B` 导致 Telegram Bot API 返回 HTTP 400 解析失败。
fn escape_bot_var_for_mode(raw: &str, parse_mode: &str) -> String {
    match parse_mode.trim().to_ascii_lowercase().as_str() {
        "html" => escape_bot_html(raw),
        "markdown" | "md" => escape_bot_markdown_legacy(raw),
        _ => raw.to_string(),
    }
}

/// 构造推送给管理员/客服通知群的客户咨询转接卡片（严格 HTML 实体转义防注入，并附带一键直达私聊客户按钮）。
pub fn format_bot_admin_handoff_card(
    bot_label: &str,
    sender_name: &str,
    username: &str,
    chat_id: i64,
    start_param: &str,
    incoming_text: &str,
) -> (String, Vec<Vec<BotInlineButton>>) {
    let safe_bot = escape_bot_html(bot_label);
    let safe_sender = escape_bot_html(if sender_name.trim().is_empty() {
        "未知客户"
    } else {
        sender_name.trim()
    });
    let safe_un = username.trim().trim_start_matches('@');
    let un_part = if safe_un.is_empty() {
        String::new()
    } else {
        format!(" (@{})", escape_bot_html(safe_un))
    };
    let src_part = if start_param.trim().is_empty() {
        String::new()
    } else {
        format!("\n📌 来源渠道：<code>#{}</code>", escape_bot_html(start_param.trim()))
    };
    let body_clip: String = incoming_text.trim().chars().take(1200).collect();
    let safe_body = escape_bot_html(if body_clip.is_empty() {
        "(非文本/媒体消息)"
    } else {
        &body_clip
    });
    let text = format!(
        "📩 <b>Bot 客户咨询转接</b> · {safe_bot}\n👤 客户：<b>{safe_sender}</b>{un_part}\n🆔 Chat ID：<code>{chat_id}</code>{src_part}\n\n💬 咨询内容：\n{safe_body}"
    );
    let contact_url = if !safe_un.is_empty()
        && safe_un
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        format!("https://t.me/{safe_un}")
    } else {
        format!("tg://user?id={chat_id}")
    };
    let buttons = vec![vec![BotInlineButton {
        text: "💬 一键私聊该客户".to_string(),
        url: contact_url,
        ..Default::default()
    }]];
    (text, buttons)
}

/// 判断入站消息所在会话是否为当前 Bot 配置的管理员/客服通知群（支持数字 Chat ID、`@username` 与论坛超级群 `chat_id#thread_id`）。
#[cfg(test)]
pub fn matches_admin_forward_chat(configured: &str, chat_id: i64, chat_username: &str) -> bool {
    let cfg = configured.trim();
    if cfg.is_empty() || chat_id == 0 {
        return false;
    }
    let (base_target, _) = parse_bot_chat_target_and_thread(cfg);
    if let Ok(cfg_id) = base_target.parse::<i64>() {
        return cfg_id == chat_id;
    }
    let cfg_un = base_target.trim_start_matches('@');
    let cur_un = chat_username.trim().trim_start_matches('@');
    !cfg_un.is_empty() && !cur_un.is_empty() && cfg_un.eq_ignore_ascii_case(cur_un)
}

/// 严格校验通知群与论坛子话题（当配置为 `-100xxx#thread_id` 时，要求入站消息必须处于同一子话题，防跨话题误触发代回）。
pub fn matches_admin_forward_chat_strict_thread(
    configured: &str,
    chat_id: i64,
    chat_username: &str,
    incoming_thread_id: Option<i64>,
) -> bool {
    let cfg = configured.trim();
    if cfg.is_empty() || chat_id == 0 {
        return false;
    }
    let (base_target, expected_thread) = parse_bot_chat_target_and_thread(cfg);
    let chat_matches = if let Ok(cfg_id) = base_target.parse::<i64>() {
        cfg_id == chat_id
    } else {
        let cfg_un = base_target.trim_start_matches('@');
        let cur_un = chat_username.trim().trim_start_matches('@');
        !cfg_un.is_empty() && !cur_un.is_empty() && cfg_un.eq_ignore_ascii_case(cur_un)
    };
    if !chat_matches {
        return false;
    }
    match expected_thread {
        Some(exp_tid) => incoming_thread_id == Some(exp_tid),
        None => true,
    }
}

/// 从客服在通知群引用回复的 Bot 转接卡片（`reply_to_message`）中安全提取原客户的数字 Chat ID。
/// 严格要求被引用消息由 Bot 发出（`from.is_bot == true`）且包含 `Chat ID：<正整数>`，防止群内普通闲聊误触发外发。
#[cfg(test)]
pub fn extract_admin_handoff_target_chat_id(reply_msg: &Value) -> Option<i64> {
    extract_admin_handoff_target_chat_id_for_bot(reply_msg, 0)
}

/// 带当前 Bot 自身 `bot_user_id` 校验的转接卡片目标提取：
/// 当 `expected_bot_user_id > 0` 时，额外要求 `reply_to_message.from.id == expected_bot_user_id`，
/// 防止同一通知群中回复其他 Bot 消息时被本 Bot 误解析并向陌生用户代发消息。
pub fn extract_admin_handoff_target_chat_id_for_bot(
    reply_msg: &Value,
    expected_bot_user_id: i64,
) -> Option<i64> {
    let from = reply_msg.get("from")?;
    let is_from_bot = from
        .get("is_bot")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !is_from_bot {
        return None;
    }
    if expected_bot_user_id > 0 {
        let from_id = from.get("id").and_then(Value::as_i64).unwrap_or(0);
        if from_id != expected_bot_user_id {
            return None;
        }
    }
    let body = reply_msg
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| reply_msg.get("caption").and_then(Value::as_str))
        .unwrap_or("");
    if let Some(pos) = body
        .find("Chat ID：")
        .map(|i| i + "Chat ID：".len())
        .or_else(|| body.find("Chat ID:").map(|i| i + "Chat ID:".len()))
    {
        let rest = body[pos..].trim_start();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() && digits.len() <= 18 {
            if let Ok(id) = digits.parse::<i64>() {
                if id > 0 {
                    return Some(id);
                }
            }
        }
    }
    // 也支持客服直接引用回复 Bot 转发过来的客户图片/PDF/语音原件（forward_origin / forward_from）
    if let Some(origin) = reply_msg.get("forward_origin") {
        if origin.get("type").and_then(Value::as_str) == Some("user") {
            let su = origin.get("sender_user");
            let su_is_bot = su
                .and_then(|u| u.get("is_bot"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !su_is_bot {
                if let Some(uid) = su
                    .and_then(|u| u.get("id"))
                    .and_then(Value::as_i64)
                    .filter(|&id| id > 0)
                {
                    return Some(uid);
                }
            }
        }
    }
    if let Some(ff) = reply_msg.get("forward_from") {
        let ff_is_bot = ff.get("is_bot").and_then(Value::as_bool).unwrap_or(false);
        if !ff_is_bot {
            if let Some(uid) = ff.get("id").and_then(Value::as_i64).filter(|&id| id > 0) {
                return Some(uid);
            }
        }
    }
    None
}

/// 识别用户发给 Bot 的非纯文本媒体/附件消息类型，返回 `(media_kind, 可读摘要标签)`；
/// 纯群服务事件（进退群、置顶提示等）返回 `None`，避免污染实时动态流或误触发自动回复。
pub fn extract_bot_inbound_media_summary(msg: &Value) -> Option<(&'static str, String)> {
    if msg.get("photo").is_some() {
        return Some(("photo", "[图片]".to_string()));
    }
    if let Some(doc) = msg.get("document") {
        let fname = doc
            .get("file_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(60).collect::<String>());
        return Some((
            "document",
            match fname {
                Some(n) => format!("[文件: {n}]"),
                None => "[文件]".to_string(),
            },
        ));
    }
    if msg.get("video").is_some() {
        return Some(("video", "[视频]".to_string()));
    }
    if let Some(v) = msg.get("voice") {
        let dur = v.get("duration").and_then(Value::as_i64).unwrap_or(0);
        return Some((
            "voice",
            if dur > 0 {
                format!("[语音 {dur}s]")
            } else {
                "[语音]".to_string()
            },
        ));
    }
    if let Some(a) = msg.get("audio") {
        let title = a
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| a.get("file_name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(60).collect::<String>());
        return Some((
            "audio",
            match title {
                Some(t) => format!("[音频: {t}]"),
                None => "[音频]".to_string(),
            },
        ));
    }
    if msg.get("video_note").is_some() {
        return Some(("video_note", "[圆形视频]".to_string()));
    }
    if msg.get("animation").is_some() {
        return Some(("animation", "[动图 GIF]".to_string()));
    }
    if let Some(st) = msg.get("sticker") {
        let em = st
            .get("emoji")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        return Some((
            "sticker",
            match em {
                Some(e) => format!("[贴纸 {e}]"),
                None => "[贴纸]".to_string(),
            },
        ));
    }
    if let Some(ct) = msg.get("contact") {
        let fname = ct
            .get("first_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let phone = ct
            .get("phone_number")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let detail = format!("{fname} {phone}").trim().to_string();
        return Some((
            "contact",
            if detail.is_empty() {
                "[名片]".to_string()
            } else {
                format!("[名片: {}]", detail.chars().take(64).collect::<String>())
            },
        ));
    }
    if let Some(loc) = msg.get("location") {
        let lat = loc.get("latitude").and_then(Value::as_f64);
        let lon = loc.get("longitude").and_then(Value::as_f64);
        return Some((
            "location",
            match (lat, lon) {
                (Some(la), Some(lo)) => format!("[位置: {la:.4}, {lo:.4}]"),
                _ => "[位置]".to_string(),
            },
        ));
    }
    if let Some(poll) = msg.get("poll") {
        let q = poll
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(60).collect::<String>());
        return Some((
            "poll",
            match q {
                Some(qs) => format!("[投票: {qs}]"),
                None => "[投票]".to_string(),
            },
        ));
    }
    None
}

/// 将客户私聊发来的图片/文件/语音等媒体消息转发至人工客服群（优先 `forwardMessage` 保留原发送人，遇隐私拦截自动回退 `copyMessage`）。
async fn forward_bot_media_to_admin(
    settings: &AppSettings,
    token: &str,
    admin_target: &str,
    from_chat_id: i64,
    message_id: i64,
) {
    if message_id <= 0 {
        return;
    }
    let (clean_target, thread_id) = parse_bot_chat_target_and_thread(admin_target);
    if clean_target.is_empty() {
        return;
    }
    let target_val: Value = if let Ok(num) = clean_target.parse::<i64>() {
        json!(num)
    } else if clean_target.starts_with('@') {
        json!(clean_target)
    } else {
        json!(format!("@{clean_target}"))
    };
    let mut fwd_body = json!({
        "chat_id": target_val.clone(),
        "from_chat_id": from_chat_id,
        "message_id": message_id,
    });
    if let Some(tid) = thread_id {
        fwd_body["message_thread_id"] = json!(tid);
    }
    if call_bot_api(settings, token, "forwardMessage", fwd_body, 15)
        .await
        .is_err()
    {
        let mut copy_body = json!({
            "chat_id": target_val,
            "from_chat_id": from_chat_id,
            "message_id": message_id,
        });
        if let Some(tid) = thread_id {
            copy_body["message_thread_id"] = json!(tid);
        }
        let _ = call_bot_api(settings, token, "copyMessage", copy_body, 15).await;
    }
}

/// 规范化 Telegram Bot API `setMessageReaction` 支持的标准 Emoji（非空非法输入自动归空防报错）。
pub fn normalize_bot_react_emoji(raw: &str) -> String {
    let clean = raw.trim();
    if clean.is_empty() {
        return String::new();
    }
    const ALLOWED: &[&str] = &[
        "👍", "👎", "❤", "❤️", "🔥", "🥰", "👏", "😁", "🤔", "🤯", "😱", "😢", "🎉", "🤩",
        "🙏", "👌", "🕊", "😍", "💯", "🤣", "⚡", "🏆", "🍓", "🍾", "💋", "😈", "😴", "😭",
        "🤓", "👻", "👀", "🙈", "😇", "🤝", "✍", "✍️", "🤗", "🫡", "🆒", "💘", "😘", "😎",
    ];
    if ALLOWED.contains(&clean) {
        if clean == "❤️" {
            "❤".to_string()
        } else {
            clean.to_string()
        }
    } else {
        String::new()
    }
}

/// 调用官方 `setMessageReaction` 给指定消息贴上 Emoji 表情反应（best-effort 拟真互动）。
pub async fn set_bot_message_reaction(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    message_id: i64,
    emoji: &str,
) -> Result<(), BotApiError> {
    let norm = normalize_bot_react_emoji(emoji);
    if norm.is_empty() || chat_id == 0 || message_id <= 0 {
        return Ok(());
    }
    let _ = call_bot_api(
        settings,
        token,
        "setMessageReaction",
        json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reaction": [{ "type": "emoji", "emoji": norm }],
        }),
        10,
    )
    .await?;
    Ok(())
}

/// 调用官方 `editMessageReplyMarkup` 为频道新帖或指定消息挂载内联 CTA 按钮（best-effort）。
pub async fn edit_bot_message_reply_markup(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    message_id: i64,
    inline_buttons: &[Vec<BotInlineButton>],
) -> Result<(), BotApiError> {
    if chat_id == 0 || message_id <= 0 {
        return Ok(());
    }
    let Some(markup) = build_inline_keyboard_markup(inline_buttons) else {
        return Ok(());
    };
    let _ = call_bot_api(
        settings,
        token,
        "editMessageReplyMarkup",
        json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reply_markup": markup,
        }),
        10,
    )
    .await?;
    Ok(())
}

/// 判断是否应当对收到的频道新帖（`channel_post`）自动挂载内联 CTA 按钮：
/// 仅当开启开关、已配置按钮且原帖未携带 `reply_markup` 时生效，避免覆盖定时/手动广播自带的专属按钮。
pub fn should_apply_channel_post_auto_buttons(bot: &ManagedBotRecord, post: &Value) -> bool {
    bot.channel_auto_buttons_enabled
        && !bot.channel_auto_buttons.is_empty()
        && post.get("reply_markup").is_none()
}

/// 解析 `my_chat_member` 更新，构造待自动入库/更新的订阅者记录、是否被拉黑/移出以及中文事件摘要。
pub fn parse_my_chat_member_subscriber(
    bot_id: &str,
    mcm: &Value,
    now: &str,
) -> Option<(BotSubscriberRecord, bool, String)> {
    let chat = mcm.get("chat")?;
    let chat_id = chat.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    if chat_id == 0 {
        return None;
    }
    let chat_type = chat
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("private")
        .to_string();
    let username = chat
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = {
        let raw_title = chat.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !raw_title.is_empty() {
            raw_title.to_string()
        } else {
            let fn_ = chat
                .get("first_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let ln_ = chat
                .get("last_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let full = format!("{fn_} {ln_}").trim().to_string();
            if !full.is_empty() {
                full
            } else if !username.is_empty() {
                format!("@{username}")
            } else {
                chat_id.to_string()
            }
        }
    };
    let new_status = mcm
        .get("new_chat_member")
        .and_then(|m| m.get("status"))
        .and_then(|s| s.as_str())
        .unwrap_or("");
    let is_blocked = matches!(new_status, "kicked" | "left");
    let scope_cn = match chat_type.as_str() {
        "channel" => "频道",
        "group" | "supergroup" => "群组",
        _ => "私聊用户",
    };
    let note = if is_blocked {
        if chat_type == "private" {
            "用户已拉黑或停用 Bot".to_string()
        } else {
            format!("Bot 已被移出或退出{scope_cn} ({new_status})")
        }
    } else if new_status == "administrator" {
        format!("Bot 已成为{scope_cn}管理员并自动入库")
    } else if chat_type == "private" {
        "用户恢复启用 Bot".to_string()
    } else {
        format!("Bot 已加入{scope_cn}并自动入库 ({new_status})")
    };
    let sub = BotSubscriberRecord {
        bot_id: bot_id.to_string(),
        chat_id,
        chat_type,
        title,
        username,
        last_text: note.clone(),
        start_param: String::new(),
        tags: Vec::new(),
        note: String::new(),
        blocked: is_blocked,
        first_seen_at: now.to_string(),
        last_seen_at: now.to_string(),
    };
    Some((sub, is_blocked, note))
}

/// 校验并规范化 Bot 人工/AI 值班工作时段（`HH:MM`–`HH:MM`，两者同为空表示 7×24 全天值班）。
pub fn normalize_bot_duty_window(start_raw: &str, end_raw: &str) -> AppResult<(String, String)> {
    let s = start_raw.trim();
    let e = end_raw.trim();
    if s.is_empty() && e.is_empty() {
        return Ok((String::new(), String::new()));
    }
    if s.is_empty() || e.is_empty() {
        return Err(AppError::bad_request(
            "工作时段开始时间与结束时间（HH:MM）需同时填写或同时留空",
        ));
    }
    let st = chrono::NaiveTime::parse_from_str(s, "%H:%M")
        .map_err(|_| AppError::bad_request("工作时段开始时间格式无效，请使用 HH:MM（如 09:00）"))?;
    let et = chrono::NaiveTime::parse_from_str(e, "%H:%M")
        .map_err(|_| AppError::bad_request("工作时段结束时间格式无效，请使用 HH:MM（如 22:00）"))?;
    Ok((
        st.format("%H:%M").to_string(),
        et.format("%H:%M").to_string(),
    ))
}

/// 判断给定本地时刻是否处于 Bot 非工作时段（工作时段为空时返回 `false`，表示 7×24 在线值班）。
pub fn is_bot_off_hours(start: &str, end: &str, now_time: chrono::NaiveTime) -> bool {
    let s = start.trim();
    let e = end.trim();
    if s.is_empty() || e.is_empty() {
        return false;
    }
    !crate::scheduler::is_within_active_window(Some(s), Some(e), now_time)
}

/// 归一化 Bot 自动回复规则生效会话范围：`all` | `private` | `group`。
pub fn normalize_bot_rule_chat_scope(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "private" | "dm" => "private".to_string(),
        "group" | "groups" | "supergroup" => "group".to_string(),
        _ => "all".to_string(),
    }
}

/// 判断单条 Bot 自动回复规则是否允许在当前 `chat_type` 下触发：
/// - `chat_scope == "private"` 仅私聊生效；
/// - `chat_scope == "group"` 仅群聊/超级群生效；
/// - `chat_scope == "all"` 时普通规则私聊+群聊均生效，但 `fallback`（未命中兜底）默认仅限私聊，防止大群每条闲聊被刷屏！
pub fn bot_rule_matches_chat_type(rule: &BotAutoReplyRule, chat_type: &str) -> bool {
    let is_group = matches!(
        chat_type.trim().to_ascii_lowercase().as_str(),
        "group" | "supergroup"
    );
    match normalize_bot_rule_chat_scope(&rule.chat_scope).as_str() {
        "private" => !is_group,
        "group" => is_group,
        _ => !(rule.match_type == "fallback" && is_group),
    }
}

/// 带 256 KiB NFA/DFA 内存上限与有界缓存（最多 512 条）的 Bot 自动回复正则编译器，
/// 既防止高复杂度正则触发编译期 OOM DoS，又避免每条入站消息重复编译同一正则。
pub fn compile_bot_regex_cached(pattern: &str) -> Result<Regex, regex::Error> {
    static CACHE: OnceLock<Mutex<HashMap<String, Regex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(re) = guard.get(pattern) {
            return Ok(re.clone());
        }
    }
    let compiled = regex::RegexBuilder::new(pattern)
        .size_limit(256 * 1024)
        .dfa_size_limit(256 * 1024)
        .build()?;
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 512 {
            guard.clear();
        }
        guard.insert(pattern.to_string(), compiled.clone());
    }
    Ok(compiled)
}

/// 校验 Bot 自动回复规则列表（编译正则防无效/超限规则入库，并规范化匹配类型与按钮矩阵）。
pub fn validate_bot_auto_replies(rules: &[BotAutoReplyRule]) -> AppResult<Vec<BotAutoReplyRule>> {
    if rules.len() > 200 {
        return Err(AppError::bad_request("单个 Bot 最多配置 200 条自动回复规则"));
    }
    let mut out = Vec::with_capacity(rules.len());
    for (idx, r) in rules.iter().enumerate() {
        let mt = r.match_type.trim().to_ascii_lowercase();
        if !matches!(
            mt.as_str(),
            "command" | "callback" | "contains" | "exact" | "regex" | "fallback"
        ) {
            return Err(AppError::bad_request(format!(
                "第 {} 条规则的触发类型无效（支持 command / callback / contains / exact / regex / fallback）",
                idx + 1
            )));
        }
        let pattern = r.pattern.trim().to_string();
        if mt != "fallback" && pattern.is_empty() {
            return Err(AppError::bad_request(format!(
                "第 {} 条规则缺少触发关键词/命令",
                idx + 1
            )));
        }
        if mt != "fallback" && pattern.chars().count() > 256 {
            return Err(AppError::bad_request(format!(
                "第 {} 条规则的触发关键词/正则不能超过 256 个字符",
                idx + 1
            )));
        }
        if mt == "regex" {
            compile_bot_regex_cached(&pattern).map_err(|e| {
                AppError::bad_request(format!(
                    "第 {} 条规则正则表达式无效或超出安全复杂度上限: {e}",
                    idx + 1
                ))
            })?;
        }
        let reply_text = r.reply_text.trim().to_string();
        let photo_url = r.photo_url.trim().to_string();
        if !photo_url.is_empty() {
            validate_webhook_url(&photo_url).map_err(|e| {
                AppError::bad_request(format!("第 {} 条规则配图地址无效: {e}", idx + 1))
            })?;
        }
        if reply_text.is_empty() && photo_url.is_empty() {
            return Err(AppError::bad_request(format!(
                "第 {} 条规则回复内容与配图不能同时为空",
                idx + 1
            )));
        }
        let max_len = if photo_url.is_empty() { 4096 } else { 1024 };
        if reply_text.encode_utf16().count() > max_len {
            return Err(AppError::bad_request(format!(
                "第 {} 条规则回复内容超过 Telegram {} 字符上限{}",
                idx + 1,
                max_len,
                if photo_url.is_empty() { "" } else { "（带配图 Caption 限制）" }
            )));
        }
        let pm = match r.parse_mode.trim().to_ascii_lowercase().as_str() {
            "html" => "html".to_string(),
            "markdown" => "markdown".to_string(),
            _ => "plain".to_string(),
        };
        let buttons = validate_inline_buttons(&r.inline_buttons)?;
        let id = if r.id.trim().is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            r.id.trim().chars().take(64).collect()
        };
        let raw_auto_tag = r.auto_tag.trim();
        let auto_tag: String = raw_auto_tag
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(24)
            .collect::<String>()
            .trim()
            .to_string();
        if !raw_auto_tag.is_empty() && auto_tag.is_empty() {
            return Err(AppError::bad_request(format!(
                "第 {} 条自动回复规则的自动标签无效（请勿仅包含 # 或控制字符）",
                idx + 1
            )));
        }
        let react_emoji = normalize_bot_react_emoji(&r.react_emoji);
        let reply_keyboard = sanitize_bot_reply_keyboard(&r.reply_keyboard);
        let chat_scope = normalize_bot_rule_chat_scope(&r.chat_scope);
        let cooldown_secs = r.cooldown_secs.min(86_400);
        let auto_delete_after_mins = r.auto_delete_after_mins.min(60);
        let edit_in_place = mt == "callback" && r.edit_in_place;
        let callback_toast = if mt == "callback" {
            clip_bot_callback_toast(&r.callback_toast)
        } else {
            String::new()
        };
        let message_effect_id = normalize_bot_message_effect_id(&r.message_effect_id);
        out.push(BotAutoReplyRule {
            id,
            match_type: mt,
            pattern,
            reply_text,
            photo_url,
            auto_tag,
            react_emoji,
            parse_mode: pm,
            inline_buttons: buttons,
            reply_keyboard,
            chat_scope,
            cooldown_secs,
            reply_to_trigger: r.reply_to_trigger,
            auto_delete_after_mins,
            edit_in_place,
            callback_toast,
            message_effect_id,
            enabled: r.enabled,
            hit_count: r.hit_count,
        });
    }
    Ok(out)
}

/// 标准化 Telegram Bot API 7.4+ 私聊全屏消息动效 ID（支持语义别名与官方 16–22 位纯数字 ID）。
pub fn normalize_bot_message_effect_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "fire" | "flame" | "5104841245755180586" => "5104841245755180586".to_string(),
        "confetti" | "party" | "tada" | "5046509860389126442" => "5046509860389126442".to_string(),
        "hearts" | "heart" | "love" | "5159385139981059251" => "5159385139981059251".to_string(),
        "thumbs_up" | "like" | "5107584321108051014" => "5107584321108051014".to_string(),
        "poop" | "5046589136895476101" => "5046589136895476101".to_string(),
        "thumbs_down" | "dislike" | "5104858069142078462" => "5104858069142078462".to_string(),
        _ => {
            if (16..=22).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                trimmed.to_string()
            } else {
                String::new()
            }
        }
    }
}

/// 仅当目标会话为私聊（正数 `chat_id > 0`）且动效 ID 合法时返回 `Some(effect_id)`；
/// 群组/超级群/频道目标自动返回 `None`，避免 Telegram Bot API 报 HTTP 400。
pub fn resolve_private_message_effect_id(
    chat_target: &str,
    raw_effect: Option<&str>,
) -> Option<String> {
    let raw = raw_effect?.trim();
    if raw.is_empty() {
        return None;
    }
    let (clean_target, _) = parse_bot_chat_target_and_thread(chat_target);
    let is_private_numeric = clean_target.parse::<i64>().is_ok_and(|cid| cid > 0);
    if !is_private_numeric {
        return None;
    }
    let norm = normalize_bot_message_effect_id(raw);
    if norm.is_empty() {
        None
    } else {
        Some(norm)
    }
}

/// 截断内联按钮点击后的 `answerCallbackQuery.text` Toast 文案至 Telegram 200 UTF-16 字符硬上限。
pub fn clip_bot_callback_toast(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut utf16_len = 0usize;
    for ch in trimmed.chars() {
        let w = ch.len_utf16();
        if utf16_len + w > 200 {
            break;
        }
        out.push(ch);
        utf16_len += w;
    }
    out
}

/// 判断命中的规则是否应尝试原位编辑原菜单消息（仅 `callback` 规则、已勾选 `edit_in_place`、无新配图且存在合法 `cb_msg_id`）。
pub fn should_edit_callback_rule_in_place(
    rule: &BotAutoReplyRule,
    is_callback: bool,
    cb_msg_id: i64,
    has_photo: bool,
) -> bool {
    is_callback && rule.edit_in_place && cb_msg_id > 0 && !has_photo
}

/// 将内联按钮矩阵构造为 Telegram Bot API `reply_markup` JSON。
pub fn build_inline_keyboard_markup(rows: &[Vec<BotInlineButton>]) -> Option<Value> {
    let mut kb = Vec::new();
    for row in rows {
        let mut line = Vec::new();
        for b in row {
            let text = b.text.trim();
            if text.is_empty() {
                continue;
            }
            if !b.url.trim().is_empty() {
                line.push(json!({ "text": text, "url": b.url.trim() }));
            } else if !b.web_app_url.trim().is_empty() {
                line.push(json!({ "text": text, "web_app": { "url": b.web_app_url.trim() } }));
            } else if !b.copy_text.trim().is_empty() {
                line.push(json!({ "text": text, "copy_text": { "text": b.copy_text.trim() } }));
            } else if !b.callback_data.trim().is_empty() {
                line.push(json!({ "text": text, "callback_data": b.callback_data.trim() }));
            }
        }
        if !line.is_empty() {
            kb.push(Value::Array(line));
        }
    }
    if kb.is_empty() {
        None
    } else {
        Some(json!({ "inline_keyboard": kb }))
    }
}

/// 清洗并规范化 Bot 底部常驻快捷键盘矩阵（最多 6 行、每行最多 4 个按钮、单按钮最长 48 字符，自动跳过空单元格与空行）。
pub fn sanitize_bot_reply_keyboard(rows: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for row in rows.iter().take(6) {
        let mut clean_row = Vec::new();
        for cell in row.iter().take(4) {
            let label: String = cell.trim().chars().take(48).collect();
            if !label.is_empty() {
                clean_row.push(label);
            }
        }
        if !clean_row.is_empty() {
            out.push(clean_row);
        }
    }
    out
}

/// 构造 Telegram Bot API 原生底部常驻快捷键盘 `ReplyKeyboardMarkup` JSON。
pub fn build_reply_keyboard_markup(
    rows: &[Vec<String>],
    placeholder: Option<&str>,
) -> Option<Value> {
    let clean = sanitize_bot_reply_keyboard(rows);
    if clean.is_empty() {
        return None;
    }
    let kb: Vec<Value> = clean
        .into_iter()
        .map(|row| {
            Value::Array(
                row.into_iter()
                    .map(|text| json!({ "text": text }))
                    .collect(),
            )
        })
        .collect();
    let mut obj = json!({
        "keyboard": kb,
        "resize_keyboard": true,
        "is_persistent": true,
    });
    if let Some(ph) = placeholder {
        let trimmed: String = ph.trim().chars().take(64).collect();
        if !trimmed.is_empty() {
            obj["input_field_placeholder"] = json!(trimmed);
        }
    }
    Some(obj)
}

/// 构造 Telegram Bot API 原生移除旧底部键盘指令 `ReplyKeyboardRemove`。
pub fn build_remove_keyboard_markup() -> Value {
    json!({ "remove_keyboard": true })
}

/// 根据发送请求的内联按钮与 `keyboard_mode`（`none` / `persistent` / `remove`）解析唯一合法的 Telegram `reply_markup`。
pub fn resolve_send_bot_reply_markup(
    inline_buttons: &[Vec<BotInlineButton>],
    keyboard_mode: &str,
    bot_persistent_keyboard: &[Vec<String>],
    bot_persistent_placeholder: &str,
) -> AppResult<Option<Value>> {
    let inline_markup = build_inline_keyboard_markup(inline_buttons);
    match keyboard_mode.trim().to_ascii_lowercase().as_str() {
        "" | "none" => Ok(inline_markup),
        "persistent" => {
            if inline_markup.is_some() {
                return Err(AppError::bad_request(
                    "Telegram 单条消息不支持同时附带内联按钮与底部常驻键盘，请二选一",
                ));
            }
            let kb = build_reply_keyboard_markup(
                bot_persistent_keyboard,
                Some(bot_persistent_placeholder),
            )
            .ok_or_else(|| {
                AppError::bad_request(
                    "当前 Bot 尚未配置底部常驻快捷键盘，请先在「自动化」中配置并保存",
                )
            })?;
            Ok(Some(kb))
        }
        "remove" => {
            if inline_markup.is_some() {
                return Err(AppError::bad_request(
                    "移除用户旧底部键盘不可与内联按钮同时发送，请先清空内联按钮",
                ));
            }
            Ok(Some(build_remove_keyboard_markup()))
        }
        other => Err(AppError::bad_request(format!(
            "不支持的底部键盘控制模式 '{other}'，仅支持 none / persistent / remove"
        ))),
    }
}

/// 校验多 Bot 协同广播 / 定时 Bot 广播的 `keyboard_mode`（`none` / `persistent` / `remove`）并与内联按钮做互斥检查。
pub fn validate_bot_keyboard_mode_for_batch(
    keyboard_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
) -> AppResult<String> {
    let norm = match keyboard_mode.trim().to_ascii_lowercase().as_str() {
        "" | "none" => "none",
        "persistent" => "persistent",
        "remove" => "remove",
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的底部键盘控制模式 '{other}'，仅支持 none / persistent / remove"
            )));
        }
    };
    let has_inline = build_inline_keyboard_markup(inline_buttons).is_some();
    if has_inline && norm == "persistent" {
        return Err(AppError::bad_request(
            "Telegram 单条消息不支持同时附带内联按钮与底部常驻键盘，请二选一",
        ));
    }
    if has_inline && norm == "remove" {
        return Err(AppError::bad_request(
            "移除用户旧底部键盘不可与内联按钮同时发送，请先清空内联按钮",
        ));
    }
    Ok(norm.to_string())
}

/// 为多 Bot 协同广播或定时广播中的单个 `(bot, target_chat_type)` 解析合法 `reply_markup`：
/// - 频道目标自动跳过 `ReplyKeyboardMarkup` / `ReplyKeyboardRemove`；
/// - `persistent` 模式下若某单个 Bot 未配置底部常驻键盘则优雅降级为 `None`（不中断其它已配置 Bot 的广播）。
pub fn resolve_multi_bot_target_reply_markup(
    inline_buttons: &[Vec<BotInlineButton>],
    keyboard_mode_norm: &str,
    bot: &ManagedBotRecord,
    target_chat_type: &str,
) -> Option<Value> {
    match keyboard_mode_norm {
        "persistent" => {
            if target_chat_type == "channel" {
                None
            } else {
                build_reply_keyboard_markup(
                    &bot.persistent_keyboard,
                    Some(&bot.persistent_keyboard_placeholder),
                )
            }
        }
        "remove" => {
            if target_chat_type == "channel" {
                None
            } else {
                Some(build_remove_keyboard_markup())
            }
        }
        _ => build_inline_keyboard_markup(inline_buttons),
    }
}

/// 单遍线性扫描替换 Bot 模板占位符（同时支持 `{key}` 与 `{{key}}`）。
///
/// 替换出的动态值不会被二次扫描，从根源杜绝用户可控字段（如 `first_name` / `username` /
/// `chat_title` / `start_param` / `args`）中包含 `{chat_id}`、`{bot_name}`、`{date}`、`{reason}`
/// 等变量时触发链式二次模板注入。
pub(crate) fn render_bot_tokens_single_pass<'a>(
    input: &str,
    lookup: impl Fn(&str) -> Option<&'a str>,
) -> String {
    if !input.contains('{') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 32);
    let mut rest = input;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open..];
        if let Some(after_dbl) = after.strip_prefix("{{") {
            if let Some(close) = after_dbl.find("}}") {
                let key = &after_dbl[..close];
                if !key.is_empty() && !key.contains('{') && !key.contains('\n') {
                    if let Some(val) = lookup(key) {
                        out.push_str(val);
                        rest = &after_dbl[close + 2..];
                        continue;
                    }
                }
            }
            out.push('{');
            rest = &after[1..];
            continue;
        }
        let after_single = &after[1..];
        if let Some(close) = after_single.find('}') {
            let key = &after_single[..close];
            if !key.is_empty() && !key.contains('{') && !key.contains('\n') {
                if let Some(val) = lookup(key) {
                    out.push_str(val);
                    rest = &after_single[close + 1..];
                    continue;
                }
            }
        }
        out.push('{');
        rest = after_single;
    }
    out.push_str(rest);
    out
}

/// 渲染 Bot 回复模板：先展开 Spintax 变体（`{你好|哈喽|Hi}` / `{{rand4}}`），再单遍替换用户变量
/// （`{first_name}` / `{name}` / `{username}` / `{chat_id}` / `{bot_name}` / `{date}` / `{time}`），
/// 避免用户昵称含 `|` 被误解析或含 `{chat_id}` 时发生二次模板注入。
pub fn render_bot_reply_template(
    tpl: &str,
    first_name: &str,
    username: &str,
    chat_id: i64,
    bot_name: &str,
) -> String {
    render_bot_reply_template_for_mode(tpl, first_name, username, chat_id, bot_name, "plain")
}

/// 按 `parse_mode`（`html` / `markdown` / `plain`）安全渲染 Bot 回复模板，防止用户昵称含 `<`/`&` 破坏 HTML 实体解析。
pub fn render_bot_reply_template_for_mode(
    tpl: &str,
    first_name: &str,
    username: &str,
    chat_id: i64,
    bot_name: &str,
    parse_mode: &str,
) -> String {
    let spun = crate::telegram::parser::render_spintax(tpl);
    let fname = escape_bot_var_for_mode(first_name.trim(), parse_mode);
    let raw_uname = if username.trim().is_empty() {
        first_name.trim().to_string()
    } else {
        format!("@{}", username.trim().trim_start_matches('@'))
    };
    let uname = escape_bot_var_for_mode(&raw_uname, parse_mode);
    let cid_str = chat_id.to_string();
    let bname = escape_bot_var_for_mode(bot_name.trim(), parse_mode);
    let now = chrono::Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let time_str = now.format("%H:%M").to_string();
    render_bot_tokens_single_pass(&spun, |key| match key {
        "first_name" | "name" => Some(fname.as_str()),
        "username" => Some(uname.as_str()),
        "chat_id" | "user_id" => Some(cid_str.as_str()),
        "bot_name" => Some(bname.as_str()),
        "date" => Some(date_str.as_str()),
        "time" => Some(time_str.as_str()),
        _ => None,
    })
}

/// 渲染 Bot 回复模板并注入命令上下文变量（单遍替换，支持 `{start_param}` 深链渠道参数、`{args}` 命令附带参数及 `{date}`/`{time}`）。
pub fn render_bot_reply_template_with_context(
    tpl: &str,
    first_name: &str,
    username: &str,
    chat_id: i64,
    bot_name: &str,
    start_param: &str,
    cmd_args: &str,
) -> String {
    render_bot_reply_template_with_context_for_mode(
        tpl,
        first_name,
        username,
        chat_id,
        bot_name,
        start_param,
        cmd_args,
        "plain",
    )
}

/// 按 `parse_mode` 安全渲染带命令上下文变量的 Bot 回复模板（仅转义动态变量，保留模板内 HTML/Markdown 标记）。
#[allow(clippy::too_many_arguments)]
pub fn render_bot_reply_template_with_context_for_mode(
    tpl: &str,
    first_name: &str,
    username: &str,
    chat_id: i64,
    bot_name: &str,
    start_param: &str,
    cmd_args: &str,
    parse_mode: &str,
) -> String {
    let spun = crate::telegram::parser::render_spintax(tpl);
    let fname = escape_bot_var_for_mode(first_name.trim(), parse_mode);
    let raw_uname = if username.trim().is_empty() {
        first_name.trim().to_string()
    } else {
        format!("@{}", username.trim().trim_start_matches('@'))
    };
    let uname = escape_bot_var_for_mode(&raw_uname, parse_mode);
    let cid_str = chat_id.to_string();
    let bname = escape_bot_var_for_mode(bot_name.trim(), parse_mode);
    let sp = escape_bot_var_for_mode(start_param.trim(), parse_mode);
    let args = escape_bot_var_for_mode(cmd_args.trim(), parse_mode);
    let now = chrono::Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let time_str = now.format("%H:%M").to_string();
    render_bot_tokens_single_pass(&spun, |key| match key {
        "first_name" | "name" => Some(fname.as_str()),
        "username" => Some(uname.as_str()),
        "chat_id" | "user_id" => Some(cid_str.as_str()),
        "bot_name" => Some(bname.as_str()),
        "start_param" => Some(sp.as_str()),
        "args" => Some(args.as_str()),
        "date" => Some(date_str.as_str()),
        "time" => Some(time_str.as_str()),
        _ => None,
    })
}

/// 为自动回复规则中的 Bot API 7.11 `copy_text` 一键复制按钮展开模板变量（如 `VIP-{start_param}`），自动裁剪至 256 字符上限。
pub fn render_bot_rule_inline_buttons(
    rows: &[Vec<BotInlineButton>],
    first_name: &str,
    username: &str,
    chat_id: i64,
    bot_name: &str,
    start_param: &str,
    cmd_args: &str,
) -> Vec<Vec<BotInlineButton>> {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|b| {
                    let mut out = b.clone();
                    if !out.copy_text.trim().is_empty() {
                        let rendered = render_bot_reply_template_with_context(
                            &out.copy_text,
                            first_name,
                            username,
                            chat_id,
                            bot_name,
                            start_param,
                            cmd_args,
                        );
                        out.copy_text = rendered.trim().chars().take(256).collect();
                    }
                    out
                })
                .collect()
        })
        .collect()
}

/// 渲染 Bot 欢迎语模板变量（单遍替换，在基础变量之上额外支持 `{chat_title}` 群/频道标题及 `{date}`/`{time}`）。
#[cfg(test)]
pub fn render_bot_welcome_template(
    tpl: &str,
    first_name: &str,
    username: &str,
    chat_id: i64,
    bot_name: &str,
    chat_title: &str,
) -> String {
    render_bot_welcome_template_for_mode(
        tpl, first_name, username, chat_id, bot_name, chat_title, "plain",
    )
}

/// 按 `parse_mode` 安全渲染 Bot 欢迎语模板（兼容 7 参签名，默认 `{user_id}` 与 `{chat_id}` 相同）。
#[cfg(test)]
pub fn render_bot_welcome_template_for_mode(
    tpl: &str,
    first_name: &str,
    username: &str,
    chat_id: i64,
    bot_name: &str,
    chat_title: &str,
    parse_mode: &str,
) -> String {
    render_bot_welcome_template_with_user_for_mode(
        tpl, first_name, username, chat_id, chat_id, bot_name, chat_title, parse_mode,
    )
}

/// 按 `parse_mode` 安全渲染 Bot 欢迎语模板，精准区分群 `{chat_id}` 与新成员 `{user_id}`，
/// 使群内欢迎卡支持 `<a href="tg://user?id={user_id}">{first_name}</a>` 点名欢迎，同时防止昵称或群名含 `<`/`&` 破坏 HTML 解析。
#[allow(clippy::too_many_arguments)]
pub fn render_bot_welcome_template_with_user_for_mode(
    tpl: &str,
    first_name: &str,
    username: &str,
    chat_id: i64,
    user_id: i64,
    bot_name: &str,
    chat_title: &str,
    parse_mode: &str,
) -> String {
    let spun = crate::telegram::parser::render_spintax(tpl);
    let fname = escape_bot_var_for_mode(first_name.trim(), parse_mode);
    let raw_uname = if username.trim().is_empty() {
        first_name.trim().to_string()
    } else {
        format!("@{}", username.trim().trim_start_matches('@'))
    };
    let uname = escape_bot_var_for_mode(&raw_uname, parse_mode);
    let cid_str = chat_id.to_string();
    let uid_str = user_id.to_string();
    let bname = escape_bot_var_for_mode(bot_name.trim(), parse_mode);
    let ctitle = escape_bot_var_for_mode(chat_title.trim(), parse_mode);
    let now = chrono::Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let time_str = now.format("%H:%M").to_string();
    render_bot_tokens_single_pass(&spun, |key| match key {
        "first_name" | "name" => Some(fname.as_str()),
        "username" => Some(uname.as_str()),
        "chat_id" => Some(cid_str.as_str()),
        "user_id" => Some(uid_str.as_str()),
        "bot_name" => Some(bname.as_str()),
        "chat_title" => Some(ctitle.as_str()),
        "date" => Some(date_str.as_str()),
        "time" => Some(time_str.as_str()),
        _ => None,
    })
}

/// 渲染群防广告/防刷屏警示文案（单遍同时替换 `{first_name}` / `{chat_title}` / `{reason}` / `{{reason}}` 等变量，杜绝昵称注入 `{reason}`）。
#[cfg(test)]
pub fn render_bot_antispam_warning_template(
    tpl: &str,
    first_name: &str,
    username: &str,
    chat_id: i64,
    bot_name: &str,
    chat_title: &str,
    reason: &str,
) -> String {
    render_bot_antispam_warning_template_for_mode(
        tpl, first_name, username, chat_id, bot_name, chat_title, reason, "plain",
    )
}

/// 按 `parse_mode` 安全渲染群防广告警示文案，防止广告号刻意使用 `<b>` 等恶意昵称打断 HTML 警示消息发送。
#[allow(clippy::too_many_arguments)]
pub fn render_bot_antispam_warning_template_for_mode(
    tpl: &str,
    first_name: &str,
    username: &str,
    chat_id: i64,
    bot_name: &str,
    chat_title: &str,
    reason: &str,
    parse_mode: &str,
) -> String {
    let spun = crate::telegram::parser::render_spintax(tpl);
    let fname = escape_bot_var_for_mode(first_name.trim(), parse_mode);
    let raw_uname = if username.trim().is_empty() {
        first_name.trim().to_string()
    } else {
        format!("@{}", username.trim().trim_start_matches('@'))
    };
    let uname = escape_bot_var_for_mode(&raw_uname, parse_mode);
    let cid_str = chat_id.to_string();
    let bname = escape_bot_var_for_mode(bot_name.trim(), parse_mode);
    let ctitle = escape_bot_var_for_mode(chat_title.trim(), parse_mode);
    let r = escape_bot_var_for_mode(reason.trim(), parse_mode);
    let now = chrono::Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let time_str = now.format("%H:%M").to_string();
    render_bot_tokens_single_pass(&spun, |key| match key {
        "first_name" | "name" => Some(fname.as_str()),
        "username" => Some(uname.as_str()),
        "chat_id" => Some(cid_str.as_str()),
        "bot_name" => Some(bname.as_str()),
        "chat_title" => Some(ctitle.as_str()),
        "reason" => Some(r.as_str()),
        "date" => Some(date_str.as_str()),
        "time" => Some(time_str.as_str()),
        _ => None,
    })
}

/// 规则沙盒模拟测试结果（本地离线零开销推演自动回复命中、渲染文案与按钮预览）。
#[derive(Debug, Clone, Serialize)]
pub struct BotRuleTestOutcome {
    pub matched: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<String>,
    #[serde(default)]
    pub photo_url: String,
    pub rendered_reply: String,
    pub inline_buttons: Vec<Vec<BotInlineButton>>,
    pub would_trigger_ai_fallback: bool,
    pub note: String,
}

/// 离线模拟指定消息或内联按钮回调在当前 Bot 规则集上的命中效果（默认按私聊场景推演）。
#[cfg(test)]
pub fn simulate_bot_auto_reply(
    rules: &[BotAutoReplyRule],
    ai_fallback_enabled: bool,
    bot_username: &str,
    bot_name: &str,
    incoming_text: &str,
    is_callback: bool,
    sample_first_name: &str,
    sample_username: &str,
) -> BotRuleTestOutcome {
    simulate_bot_auto_reply_in_chat(
        rules,
        ai_fallback_enabled,
        bot_username,
        bot_name,
        incoming_text,
        is_callback,
        "private",
        sample_first_name,
        sample_username,
    )
}

/// 离线模拟指定消息或内联按钮回调在指定会话场景（`private` / `group`）下的命中效果。
#[allow(clippy::too_many_arguments)]
pub fn simulate_bot_auto_reply_in_chat(
    rules: &[BotAutoReplyRule],
    ai_fallback_enabled: bool,
    bot_username: &str,
    bot_name: &str,
    incoming_text: &str,
    is_callback: bool,
    chat_type: &str,
    sample_first_name: &str,
    sample_username: &str,
) -> BotRuleTestOutcome {
    let fname = if sample_first_name.trim().is_empty() {
        "测试客户"
    } else {
        sample_first_name.trim()
    };
    let uname = sample_username.trim().trim_start_matches('@');
    let is_group = matches!(
        chat_type.trim().to_ascii_lowercase().as_str(),
        "group" | "supergroup"
    );
    if let Some(idx) =
        match_bot_auto_reply_in_chat(rules, incoming_text, is_callback, bot_username, chat_type)
    {
        let r = &rules[idx];
        let sim_start_param = if !is_callback {
            extract_bot_start_param(incoming_text)
        } else {
            String::new()
        };
        let sim_cmd_args = if !is_callback {
            extract_bot_command_args(incoming_text)
        } else {
            String::new()
        };
        let rendered = render_bot_reply_template_with_context_for_mode(
            &r.reply_text,
            fname,
            uname,
            100001,
            bot_name,
            &sim_start_param,
            &sim_cmd_args,
            &r.parse_mode,
        );
        let rendered_buttons = render_bot_rule_inline_buttons(
            &r.inline_buttons,
            fname,
            uname,
            100001,
            bot_name,
            &sim_start_param,
            &sim_cmd_args,
        );
        let cd_hint = if r.cooldown_secs > 0 {
            format!(" · 冷却 {}s", r.cooldown_secs)
        } else {
            String::new()
        };
        let extra_hint = format!(
            "{}{}{}",
            if r.edit_in_place && is_callback { " · 原位编辑菜单" } else { "" },
            if !r.callback_toast.trim().is_empty() && is_callback {
                " · 顶部 Toast"
            } else {
                ""
            },
            if !r.message_effect_id.trim().is_empty() && !is_group {
                " · 私聊全屏动效"
            } else {
                ""
            }
        );
        BotRuleTestOutcome {
            matched: true,
            rule_index: Some(idx + 1),
            rule_id: Some(r.id.clone()),
            match_type: Some(r.match_type.clone()),
            pattern: Some(r.pattern.clone()),
            parse_mode: Some(r.parse_mode.clone()),
            photo_url: r.photo_url.clone(),
            rendered_reply: rendered,
            inline_buttons: rendered_buttons,
            would_trigger_ai_fallback: false,
            note: format!(
                "命中规则 #{}（{} · {}{}{}{}）",
                idx + 1,
                r.match_type,
                r.pattern,
                if r.photo_url.trim().is_empty() { "" } else { " · 图文卡" },
                cd_hint,
                extra_hint
            ),
        }
    } else if !is_callback && !is_group && ai_fallback_enabled {
        BotRuleTestOutcome {
            matched: false,
            rule_index: None,
            rule_id: None,
            match_type: None,
            pattern: None,
            parse_mode: None,
            photo_url: String::new(),
            rendered_reply: String::new(),
            inline_buttons: Vec::new(),
            would_trigger_ai_fallback: true,
            note: "未命中静态规则；私聊场景将自动交由「AI 大模型 + 企业知识库」生成回复".to_string(),
        }
    } else {
        BotRuleTestOutcome {
            matched: false,
            rule_index: None,
            rule_id: None,
            match_type: None,
            pattern: None,
            parse_mode: None,
            photo_url: String::new(),
            rendered_reply: String::new(),
            inline_buttons: Vec::new(),
            would_trigger_ai_fallback: false,
            note: "未命中任何启用规则，且未开启 AI 兜底（将静默收录用户不回复）".to_string(),
        }
    }
}

/// 解析 `/start <payload>` 或 `/start@botname <payload>` 中的 Telegram Deep-Link 渠道归因参数（仅保留 1–64 位 `[A-Za-z0-9_-]`）。
pub fn extract_bot_start_param(incoming_text: &str) -> String {
    let trimmed = incoming_text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut parts = trimmed.split_whitespace();
    let Some(cmd) = parts.next() else {
        return String::new();
    };
    let cmd_base = cmd.split('@').next().unwrap_or("");
    if !cmd_base.eq_ignore_ascii_case("/start") {
        return String::new();
    }
    let Some(raw_param) = parts.next() else {
        return String::new();
    };
    raw_param
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect()
}

/// Deep-Link 渠道归因聚合统计项。
#[derive(Debug, Clone, Serialize)]
pub struct BotCampaignStat {
    pub campaign: String,
    pub total: usize,
    pub active: usize,
    pub blocked: usize,
    pub retention_pct: u32,
    pub last_seen_at: String,
}

/// 按 `start_param` 聚合私聊订阅者的渠道激活量、留存数与留存率，按激活总量降序返回。
pub fn compute_bot_campaign_stats(subscribers: &[BotSubscriberRecord]) -> Vec<BotCampaignStat> {
    let mut map: HashMap<String, (usize, usize, String)> = HashMap::new();
    for s in subscribers {
        if s.chat_type != "private" {
            continue;
        }
        let param = s.start_param.trim();
        if param.is_empty() {
            continue;
        }
        let entry = map
            .entry(param.to_string())
            .or_insert_with(|| (0, 0, String::new()));
        entry.0 += 1;
        if !s.blocked {
            entry.1 += 1;
        }
        if s.last_seen_at > entry.2 {
            entry.2 = s.last_seen_at.clone();
        }
    }
    let mut out: Vec<BotCampaignStat> = map
        .into_iter()
        .map(|(campaign, (total, active, last_seen_at))| {
            let blocked = total.saturating_sub(active);
            let retention_pct = if total > 0 {
                ((active as f64 / total as f64) * 100.0).round() as u32
            } else {
                0
            };
            BotCampaignStat {
                campaign,
                total,
                active,
                blocked,
                retention_pct,
                last_seen_at,
            }
        })
        .collect();
    out.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.campaign.cmp(&b.campaign)));
    out
}

/// 校验并归一化群防广告守护配置（动作枚举、违禁词去重 ≤100 条、警示文案 ≤1024 字符）。
pub fn validate_bot_antispam_config(
    action: Option<&str>,
    keywords: Option<&[String]>,
    warn_text: Option<&str>,
) -> AppResult<(Option<String>, Option<Vec<String>>, Option<String>)> {
    let norm_action = match action {
        Some(raw) => {
            let clean = raw.trim().to_ascii_lowercase();
            let valid = match clean.as_str() {
                "" | "delete" => "delete",
                "delete_mute_1h" => "delete_mute_1h",
                "delete_mute_24h" => "delete_mute_24h",
                "delete_ban" => "delete_ban",
                other => {
                    return Err(AppError::bad_request(format!(
                        "不支持的群防广告处置动作「{other}」，可选：delete / delete_mute_1h / delete_mute_24h / delete_ban"
                    )));
                }
            };
            Some(valid.to_string())
        }
        None => None,
    };
    let norm_kws = keywords.map(|list| {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for raw in list {
            let k: String = raw.trim().chars().take(64).collect();
            if !k.is_empty() && seen.insert(k.to_lowercase()) {
                out.push(k);
                if out.len() >= 100 {
                    break;
                }
            }
        }
        out
    });
    let norm_warn = match warn_text {
        Some(w) => {
            let trimmed = w.trim();
            if trimmed.encode_utf16().count() > 1024 {
                return Err(AppError::bad_request("群防广告警示文案不能超过 1024 字符"));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    Ok((norm_action, norm_kws, norm_warn))
}

/// 群防广告风控判定结果（共用于 7×24 长轮询自动执行与离线沙盒模拟）。
#[derive(Debug, Clone, Serialize)]
pub struct BotAntispamEvalOutcome {
    pub triggered: bool,
    pub reason: String,
    pub action: String,
    pub action_label: String,
    pub rendered_warning: String,
}

fn antispam_action_label(action: &str) -> &'static str {
    match action {
        "delete_mute_1h" => "删帖并禁言 1 小时",
        "delete_mute_24h" => "删帖并禁言 24 小时",
        "delete_ban" => "删帖并永久封禁踢出",
        _ => "仅删除违规消息",
    }
}

/// 规范化群防广告「官方放行域名 / 频道白名单」条目（最多 50 条）：
/// 支持域名（`mybrand.com` / `docs.mybrand.com`）、Telegram 频道路径（`t.me/myofficial`）或句柄（`@myofficial`）。
pub fn normalize_bot_antispam_whitelist(entries: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in entries {
        let mut s = raw.trim().to_ascii_lowercase();
        if s.is_empty() {
            continue;
        }
        if s.starts_with('@') {
            let handle: String = s
                .trim_start_matches('@')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .take(64)
                .collect();
            if handle.len() >= 4 {
                let norm = format!("@{handle}");
                if seen.insert(norm.clone()) {
                    out.push(norm);
                    if out.len() >= 50 {
                        break;
                    }
                }
            }
            continue;
        }
        for prefix in ["https://", "http://"] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.to_string();
                break;
            }
        }
        if let Some(q) = s.find(['?', '#']) {
            s.truncate(q);
        }
        let s = s.trim_end_matches('/').trim();
        if s.is_empty() {
            continue;
        }
        let (raw_host, raw_path) = match s.find('/') {
            Some(pos) => (&s[..pos], s[pos + 1..].trim_matches('/')),
            None => (s, ""),
        };
        let host_no_auth = raw_host.rsplit('@').next().unwrap_or(raw_host);
        let host_no_port = host_no_auth
            .split(':')
            .next()
            .unwrap_or(host_no_auth)
            .trim_end_matches('.');
        let mut host = host_no_port.to_string();
        if let Some(stripped) = host.strip_prefix("www.") {
            if stripped.contains('.') {
                host = stripped.to_string();
            }
        }
        if host == "telegram.me" || host == "telegram.dog" {
            host = "t.me".to_string();
        } else if let Some(sub) = host
            .strip_suffix(".telegram.me")
            .or_else(|| host.strip_suffix(".telegram.dog"))
        {
            host = format!("{sub}.t.me");
        }
        if host.is_empty()
            || !host.contains('.')
            || host.starts_with('.')
            || host.contains("..")
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            continue;
        }
        // 将 `<channel>.t.me` 归并为标准 `t.me/<channel>`（防把 `.t.me` 泛匹配或漏配 `@channel`），并防 `t.me/s/chan` 退化成 `t.me/s` 放行全网频道
        let norm_opt: Option<String> = if let Some(sub) = host.strip_suffix(".t.me") {
            if !sub.is_empty()
                && !sub.contains('.')
                && sub.len() >= 4
                && sub.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                Some(format!("t.me/{sub}"))
            } else {
                None
            }
        } else if raw_path.is_empty() {
            Some(host)
        } else {
            let mut segs = raw_path.split('/').filter(|seg| !seg.trim().is_empty());
            let first_seg = segs.next().unwrap_or("").trim();
            if first_seg.is_empty() {
                Some(host)
            } else if host == "t.me" {
                if first_seg == "s" {
                    segs.next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|chan| format!("t.me/{chan}"))
                } else if first_seg == "c" {
                    segs.next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                        .map(|cid| format!("t.me/c/{cid}"))
                } else if matches!(
                    first_seg,
                    "joinchat" | "addlist" | "share" | "proxy" | "socks" | "iv" | "boost"
                ) {
                    None
                } else {
                    Some(format!("t.me/{first_seg}"))
                }
            } else {
                Some(format!("{host}/{raw_path}"))
            }
        };
        let Some(norm_raw) = norm_opt else {
            continue;
        };
        let norm: String = norm_raw.chars().take(80).collect();
        if !norm.is_empty() && seen.insert(norm.clone()) {
            out.push(norm);
            if out.len() >= 50 {
                break;
            }
        }
    }
    out
}

/// 判断单个解析出的 URL 是否命中官方防广告白名单（严格域边界与路径段边界匹配，防御 `evilmybrand.com` 及 `user@evil.com` 绕过）。
pub fn url_matches_antispam_whitelist(raw_url: &str, whitelist: &[String]) -> bool {
    if whitelist.is_empty() {
        return false;
    }
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed == "__unparseable_entity_url__" {
        return false;
    }
    let mut s = trimmed.to_ascii_lowercase();
    for prefix in ["https://", "http://"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.to_string();
            break;
        }
    }
    if let Some(q) = s.find(['?', '#']) {
        s.truncate(q);
    }
    let s = s.trim_end_matches('/');
    let (raw_host, raw_path) = match s.find('/') {
        Some(pos) => (&s[..pos], s[pos + 1..].trim_matches('/')),
        None => (s, ""),
    };
    // 防御 https://mybrand.com@evil.com 凭据段欺骗，以及 https://evil.com\.mybrand.com / \@mybrand.com / %2f 反斜杠与编码解析差异绕过
    if raw_host.contains('@')
        || raw_host.contains('\\')
        || raw_host.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let host_no_port = match raw_host.split_once(':') {
        Some((h, port)) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            h
        }
        None => raw_host,
    }
    .trim_end_matches('.');
    if host_no_port.is_empty()
        || !host_no_port.contains('.')
        || host_no_port.starts_with('.')
        || host_no_port.contains("..")
        || !host_no_port
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return false;
    }
    // 防御路径段穿越（如 https://docs.partner.io/guide/../phish 或 /guide/%2e%2e/phish 绕过路径前缀白名单）
    if raw_path.contains('\\')
        || raw_path.split('/').any(|seg| {
            let low = seg.to_ascii_lowercase();
            low == ".."
                || low == "."
                || low == "%2e%2e"
                || low == "%2e"
                || low.contains("%2f")
                || low.contains("%5c")
        })
    {
        return false;
    }
    let host_owned: String = if host_no_port == "telegram.me" || host_no_port == "telegram.dog" {
        "t.me".to_string()
    } else if let Some(sub) = host_no_port
        .strip_suffix(".telegram.me")
        .or_else(|| host_no_port.strip_suffix(".telegram.dog"))
    {
        format!("{sub}.t.me")
    } else {
        host_no_port.to_string()
    };
    let host_no_www = host_owned
        .strip_prefix("www.")
        .filter(|h| h.contains('.'))
        .unwrap_or(host_owned.as_str());

    let matches_tme_channel = |w_handle: &str| -> bool {
        if w_handle.is_empty() {
            return false;
        }
        if host_no_www == "t.me" {
            if raw_path == w_handle || raw_path.starts_with(&format!("{w_handle}/")) {
                return true;
            }
            if !w_handle.contains('/')
                && !w_handle.starts_with('+')
                && (raw_path == format!("s/{w_handle}")
                    || raw_path.starts_with(&format!("s/{w_handle}/")))
            {
                return true;
            }
            return false;
        }
        // 仅允许精确 `<w_handle>.t.me` 官方子域链接，严禁 `<scammer>.t.me/<w_handle>` 借泛子域穿透白名单
        !w_handle.contains('/')
            && !w_handle.starts_with('+')
            && host_no_www == format!("{w_handle}.t.me")
    };

    for rule_raw in whitelist {
        let rule = rule_raw.trim().to_ascii_lowercase();
        if rule.is_empty() {
            continue;
        }
        if let Some(h) = rule.strip_prefix('@') {
            if matches_tme_channel(h) {
                return true;
            }
            continue;
        }
        if let Some(slash) = rule.find('/') {
            let w_host = &rule[..slash];
            let w_path = rule[slash + 1..].trim_matches('/');
            let w_host_norm = if w_host == "telegram.me" || w_host == "telegram.dog" {
                "t.me"
            } else {
                w_host.strip_prefix("www.").filter(|h| h.contains('.')).unwrap_or(w_host)
            };
            if w_host_norm == "t.me" {
                if matches_tme_channel(w_path) {
                    return true;
                }
                continue;
            }
            let host_ok = host_no_www == w_host_norm
                || host_no_www.ends_with(&format!(".{w_host_norm}"));
            let path_ok = !w_path.is_empty()
                && (raw_path == w_path || raw_path.starts_with(&format!("{w_path}/")));
            if host_ok && path_ok {
                return true;
            }
        } else {
            let w_host = rule
                .strip_prefix("www.")
                .filter(|h| h.contains('.'))
                .unwrap_or(&rule);
            if host_no_www == w_host || host_no_www.ends_with(&format!(".{w_host}")) {
                return true;
            }
        }
    }
    false
}

fn handle_matches_antispam_whitelist(
    handle_lower: &str,
    bot_username: &str,
    whitelist: &[String],
) -> bool {
    let self_un = bot_username.trim().trim_start_matches('@').to_ascii_lowercase();
    if !self_un.is_empty() && handle_lower == self_un {
        return true;
    }
    let at_form = format!("@{handle_lower}");
    let tme_form = format!("t.me/{handle_lower}");
    whitelist.iter().any(|w| {
        let wl = w.trim().to_ascii_lowercase();
        wl == at_form || wl == tme_form
    })
}

/// 从 Telegram 消息对象的 `entities` / `caption_entities` 中安全提取所有 `url` 和 `text_link` 目标地址（防止隐藏超链接伪装欺骗白名单）。
pub fn extract_message_entity_urls(msg: &Value, text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let utf16_units: Vec<u16> = text.encode_utf16().collect();
    for key in ["entities", "caption_entities"] {
        let Some(arr) = msg.get(key).and_then(|v| v.as_array()) else {
            continue;
        };
        for ent in arr {
            let Some(kind) = ent.get("type").and_then(|v| v.as_str()) else {
                continue;
            };
            if kind == "text_link" {
                let u = ent
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if u.is_empty() {
                    urls.push("__unparseable_entity_url__".to_string());
                } else {
                    urls.push(u.to_string());
                }
            } else if kind == "url" {
                let off = ent.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let len = ent.get("length").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                if len > 0 && off.saturating_add(len) <= utf16_units.len() {
                    let extracted = String::from_utf16_lossy(&utf16_units[off..off + len]);
                    let trimmed = extracted.trim();
                    if !trimmed.is_empty() {
                        urls.push(trimmed.to_string());
                        continue;
                    }
                }
                urls.push("__unparseable_entity_url__".to_string());
            }
        }
    }
    // 审计引用片段（quote.entities）中的隐藏超链接，防止借助引用外部广告帖绕过拦截
    if let Some(quote) = msg.get("quote") {
        let q_text = quote.get("text").and_then(Value::as_str).unwrap_or("");
        let q_utf16: Vec<u16> = q_text.encode_utf16().collect();
        if let Some(arr) = quote.get("entities").and_then(Value::as_array) {
            for ent in arr {
                let Some(kind) = ent.get("type").and_then(Value::as_str) else {
                    continue;
                };
                if kind == "text_link" {
                    let u = ent.get("url").and_then(Value::as_str).map(str::trim).unwrap_or("");
                    urls.push(if u.is_empty() {
                        "__unparseable_entity_url__".to_string()
                    } else {
                        u.to_string()
                    });
                } else if kind == "url" {
                    let off = ent.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let len = ent.get("length").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if len > 0 && off.saturating_add(len) <= q_utf16.len() {
                        let extracted = String::from_utf16_lossy(&q_utf16[off..off + len]);
                        if !extracted.trim().is_empty() {
                            urls.push(extracted.trim().to_string());
                            continue;
                        }
                    }
                    urls.push("__unparseable_entity_url__".to_string());
                }
            }
        }
    }
    // 审计 Inline Bot 广告卡片内联按钮（reply_markup.inline_keyboard[*][*].url / web_app.url）与隐式预览链接
    if let Some(lpo_url) = msg
        .get("link_preview_options")
        .and_then(|v| v.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        urls.push(lpo_url.to_string());
    }
    if let Some(rows) = msg
        .get("reply_markup")
        .and_then(|rm| rm.get("inline_keyboard"))
        .and_then(Value::as_array)
    {
        for row in rows {
            let Some(btns) = row.as_array() else {
                continue;
            };
            for btn in btns {
                if let Some(u) = btn
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    urls.push(u.to_string());
                }
                if let Some(wu) = btn
                    .get("web_app")
                    .and_then(|w| w.get("url"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    urls.push(wu.to_string());
                }
            }
        }
    }
    urls
}

/// 群聊消息 `sender_chat` 身份分类：精准区分合法匿名群管/关联官频 与 外部广告马甲频道（Send as Channel）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotGroupSenderChatKind {
    NormalUser,
    ExemptOfficial,
    ImpersonatingChannel {
        sender_chat_id: i64,
        title: String,
        username: String,
    },
}

/// 渲染频道发帖自动挂载的 CTA 内联按钮：先展开文案 Spintax，再单遍替换 `{chat_title}` / `{bot_name}` / `{date}` / `{time}`（杜绝频道标题触发二次注入）。
pub fn render_bot_channel_auto_buttons(
    rows: &[Vec<BotInlineButton>],
    chat_title: &str,
    bot_name: &str,
) -> Vec<Vec<BotInlineButton>> {
    let clean_title = chat_title.trim();
    let clean_bot = bot_name.trim();
    let now = chrono::Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let time_str = now.format("%H:%M").to_string();
    let render_one = |raw: &str| {
        let spun = crate::telegram::parser::render_spintax(raw);
        render_bot_tokens_single_pass(&spun, |key| match key {
            "chat_title" => Some(clean_title),
            "bot_name" => Some(clean_bot),
            "date" => Some(date_str.as_str()),
            "time" => Some(time_str.as_str()),
            _ => None,
        })
    };
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|b| {
                    let mut out = b.clone();
                    if !out.text.trim().is_empty() {
                        let rendered = render_one(&out.text);
                        let clipped: String = rendered.trim().chars().take(64).collect();
                        if !clipped.is_empty() {
                            out.text = clipped;
                        }
                    }
                    if !out.copy_text.trim().is_empty() {
                        let rendered = render_one(&out.copy_text);
                        out.copy_text = rendered.trim().chars().take(256).collect();
                    }
                    out
                })
                .collect()
        })
        .collect()
}

/// 评估群聊 `edited_message` 是否触发防「先发正常消息再编辑夹带外链/违禁词」反垃圾拦截；
/// 仅在开启 `group_antispam_enabled` 且非官方匿名管/关联官频、命中违规条件时返回执法上下文。
#[allow(clippy::type_complexity)]
pub fn evaluate_bot_edited_message_antispam(
    bot: &ManagedBotRecord,
    edited_msg: &Value,
) -> Option<(
    i64,
    i64,
    String,
    String,
    i64,
    String,
    String,
    String,
    BotGroupSenderChatKind,
    BotAntispamEvalOutcome,
)> {
    if !bot.group_antispam_enabled {
        return None;
    }
    let chat = edited_msg.get("chat")?;
    let chat_id = chat.get("id").and_then(Value::as_i64).unwrap_or(0);
    if chat_id == 0 {
        return None;
    }
    let chat_type = chat
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !matches!(chat_type.as_str(), "group" | "supergroup") {
        return None;
    }
    let sender_chat_kind = classify_bot_group_sender_chat(edited_msg, chat_id);
    if matches!(sender_chat_kind, BotGroupSenderChatKind::ExemptOfficial) {
        return None;
    }
    let msg_id = edited_msg
        .get("message_id")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let chat_title = chat
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let from = edited_msg.get("from");
    let from_uid = from
        .and_then(|u| u.get("id"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let first_name = from
        .and_then(|u| u.get("first_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let username = from
        .and_then(|u| u.get("username"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let edited_text = edited_msg
        .get("text")
        .or_else(|| edited_msg.get("caption"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_forwarded = edited_msg.get("forward_origin").is_some()
        || edited_msg.get("forward_from").is_some()
        || edited_msg.get("forward_from_chat").is_some()
        || edited_msg.get("forward_sender_name").is_some();
    let entity_urls = extract_message_entity_urls(edited_msg, &edited_text);
    let (eff_name, eff_un) = match &sender_chat_kind {
        BotGroupSenderChatKind::ImpersonatingChannel {
            title,
            username: sc_un,
            ..
        } => (title.as_str(), sc_un.as_str()),
        _ => (
            if first_name.is_empty() {
                chat_title.as_str()
            } else {
                first_name.as_str()
            },
            username.as_str(),
        ),
    };
    let eval = evaluate_bot_group_antispam_in_chat(
        bot.group_antispam_enabled,
        bot.group_antispam_block_links,
        bot.group_antispam_block_forwards,
        &bot.group_antispam_keywords,
        &bot.group_antispam_whitelist_domains,
        &bot.group_antispam_action,
        &bot.group_antispam_warn_text,
        &bot.username,
        &bot.name,
        &edited_text,
        is_forwarded,
        &entity_urls,
        eff_name,
        eff_un,
        &chat_title,
        chat_id,
    );
    if !eval.triggered {
        return None;
    }
    Some((
        chat_id,
        msg_id,
        chat_type,
        chat_title,
        from_uid,
        first_name,
        username,
        edited_text,
        sender_chat_kind,
        eval,
    ))
}

/// 判定群内消息的 `sender_chat` 是否应豁免或作为外部马甲频道接受反垃圾审计。
pub fn classify_bot_group_sender_chat(msg: &Value, chat_id: i64) -> BotGroupSenderChatKind {
    let Some(sc) = msg.get("sender_chat") else {
        return BotGroupSenderChatKind::NormalUser;
    };
    if msg
        .get("is_automatic_forward")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return BotGroupSenderChatKind::ExemptOfficial;
    }
    let sc_id = sc.get("id").and_then(Value::as_i64).unwrap_or(0);
    if sc_id == 0 || sc_id == chat_id {
        return BotGroupSenderChatKind::ExemptOfficial;
    }
    let title = sc
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("外部马甲频道")
        .to_string();
    let username = sc
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    BotGroupSenderChatKind::ImpersonatingChannel {
        sender_chat_id: sc_id,
        title,
        username,
    }
}

/// 剥离群发广告常用于规避违禁词/外链检测的零宽不可见混淆字符（ZWSP / ZWNJ / ZWJ / WJ / BOM / SHY）。
fn strip_zero_width_obfuscation(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}' | '\u{00AD}'
            )
        })
        .collect()
}

/// 检测文本及消息超链接实体是否包含「未列入白名单」的外链网址或 `@username` 引流词（所有链接与 @句柄均命中白名单时放行）。
pub fn text_or_entities_contain_unwhitelisted_ad_link(
    text: &str,
    entity_urls: &[String],
    bot_username: &str,
    whitelist: &[String],
) -> bool {
    let norm_wl = normalize_bot_antispam_whitelist(whitelist);
    for u in entity_urls {
        let cleaned_u = strip_zero_width_obfuscation(u);
        if !url_matches_antispam_whitelist(&cleaned_u, &norm_wl) {
            return true;
        }
    }

    let cleaned_text = strip_zero_width_obfuscation(text);
    // 提取文本中所有可见网址 token（http:// / https:// / t.me/ / telegram.me/ / telegram.dog/ / telegra.ph/ / tg:// / www.）
    let lower = cleaned_text.to_lowercase();
    let prefixes = [
        "https://",
        "http://",
        "t.me/",
        "telegram.me/",
        "telegram.dog/",
        "telegra.ph/",
        "tg://",
        "www.",
    ];
    let mut scan_pos = 0usize;
    while scan_pos < lower.len() {
        let mut earliest: Option<(usize, &str)> = None;
        for p in prefixes {
            if let Some(rel) = lower[scan_pos..].find(p) {
                let abs = scan_pos + rel;
                if earliest.is_none_or(|(e, _)| abs < e) {
                    earliest = Some((abs, p));
                }
            }
        }
        let Some((matched_start, matched_prefix)) = earliest else {
            break;
        };
        // 若命中无协议域名前缀（如 `t.me/`）且左侧紧邻子域/主机名字符（如 `myofficial.t.me/99` 或 `about.me/foo`），
        // 必须向左扩展至完整主机名边界，既避免误把白名单子域 `myofficial.t.me/99` 错切为 `t.me/99`，也准确还原完整域名供白名单核验。
        let mut start = matched_start;
        if !matched_prefix.contains("://") {
            let lb = lower.as_bytes();
            while start > 0
                && (lb[start - 1].is_ascii_alphanumeric()
                    || matches!(lb[start - 1], b'.' | b'-' | b'_'))
            {
                start -= 1;
            }
            while start < matched_start && matches!(lb[start], b'.' | b'-') {
                start += 1;
            }
        }
        // 必须在 `lower` 上按偏移切片而非原串 `text`：Unicode 大小写映射（如 'İ' U+0130 2字节 -> "i\u{0307}" 3字节）会改变字节长度，直接切原串会触发 panic 或偏移截断绕过
        let tail = &lower[start..];
        let mut token_len = tail.len();
        for (idx, ch) in tail.char_indices() {
            if ch.is_whitespace()
                || matches!(
                    ch,
                    '<' | '>' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '，' | '。' | '；' | '！' | '？' | '、' | '）' | '】' | '》'
                )
                || (!ch.is_ascii() && !ch.is_alphanumeric())
            {
                token_len = idx;
                break;
            }
        }
        let token = tail[..token_len]
            .trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?'));
        if !token.is_empty() && !url_matches_antispam_whitelist(token, &norm_wl) {
            return true;
        }
        let step = if token_len > 0 {
            token_len
        } else {
            tail.chars().next().map(char::len_utf8).unwrap_or(1)
        };
        scan_pos = start + step;
    }

    // 额外扫描无协议前缀的 Telegram 官方子域短链（如 `spamshop.t.me` / `spamshop.t.me/123`）
    for suffix in [".t.me", ".telegram.me", ".telegram.dog"] {
        let mut pos = 0usize;
        while pos < lower.len() {
            let Some(rel) = lower[pos..].find(suffix) else {
                break;
            };
            let suf_start = pos + rel;
            let suf_end = suf_start + suffix.len();
            // 向左扩展子域标签（至少 4 位字母/数字/下划线）
            let left_bytes = lower.as_bytes();
            let mut label_start = suf_start;
            while label_start > 0
                && (left_bytes[label_start - 1].is_ascii_alphanumeric()
                    || left_bytes[label_start - 1] == b'_')
            {
                label_start -= 1;
            }
            let label = &lower[label_start..suf_start];
            let after_ok = suf_end >= lower.len()
                || matches!(
                    lower.as_bytes()[suf_end],
                    b'/' | b'?' | b'#' | b' ' | b'\t' | b'\n' | b'\r' | b'.' | b',' | b';' | b'!' | b')' | b']' | b'>' | b'"' | b'\''
                )
                || !lower[suf_end..].chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            let before_ok = label_start == 0
                || !matches!(left_bytes[label_start - 1], b'.' | b'-' | b'@' | b'/');
            if label.len() >= 4 && label != "www" && before_ok && after_ok {
                let tail = &lower[label_start..];
                let mut end_rel = tail.len();
                for (idx, ch) in tail.char_indices() {
                    if ch.is_whitespace()
                        || matches!(
                            ch,
                            '<' | '>' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '，' | '。' | '；' | '！' | '？' | '、' | '）' | '】' | '》'
                        )
                        || (!ch.is_ascii() && !ch.is_alphanumeric())
                    {
                        end_rel = idx;
                        break;
                    }
                }
                let tok = tail[..end_rel]
                    .trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?'));
                if !tok.is_empty() && !url_matches_antispam_whitelist(tok, &norm_wl) {
                    return true;
                }
            }
            pos = suf_end;
        }
    }

    // 扫描所有独立 @username / 全角 ＠username 引流词（排除邮箱地址、Bot 自身及白名单频道句柄）
    let normalized_at = cleaned_text.replace('＠', "@");
    let bytes = normalized_at.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let prev_is_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric()
                    || matches!(bytes[i - 1], b'.' | b'_' | b'-'));
            if !prev_is_ident {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end > start + 3 {
                    let handle = normalized_at[start..end].to_ascii_lowercase();
                    if !handle_matches_antispam_whitelist(&handle, bot_username, &norm_wl) {
                        return true;
                    }
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    false
}

/// 检测文本是否包含外链网址（http/https/t.me/telegram.me/www.）或指向他人的 `@username` 引流词（自动排除 Bot 自身 `@bot_username`）。
#[cfg(test)]
pub fn text_contains_group_ad_link(text: &str, bot_username: &str) -> bool {
    text_or_entities_contain_unwhitelisted_ad_link(text, &[], bot_username, &[])
}

/// 确定性群防广告/违禁词规则评估器（无白名单向后兼容版本）。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn evaluate_bot_group_antispam(
    enabled: bool,
    block_links: bool,
    block_forwards: bool,
    keywords: &[String],
    action: &str,
    warn_text: &str,
    bot_username: &str,
    bot_name: &str,
    incoming_text: &str,
    is_forwarded: bool,
    has_link_entity: bool,
    sender_name: &str,
    username: &str,
    chat_title: &str,
) -> BotAntispamEvalOutcome {
    let synthetic_urls: Vec<String> = if has_link_entity {
        vec!["__unparseable_entity_url__".to_string()]
    } else {
        Vec::new()
    };
    evaluate_bot_group_antispam_with_whitelist(
        enabled,
        block_links,
        block_forwards,
        keywords,
        &[],
        action,
        warn_text,
        bot_username,
        bot_name,
        incoming_text,
        is_forwarded,
        &synthetic_urls,
        sender_name,
        username,
        chat_title,
    )
}

/// 确定性群防广告/违禁词规则评估器（支持官方域名/频道白名单及隐藏 `text_link` 超链接反伪造校验）。
#[allow(clippy::too_many_arguments)]
pub fn evaluate_bot_group_antispam_with_whitelist(
    enabled: bool,
    block_links: bool,
    block_forwards: bool,
    keywords: &[String],
    whitelist_domains: &[String],
    action: &str,
    warn_text: &str,
    bot_username: &str,
    bot_name: &str,
    incoming_text: &str,
    is_forwarded: bool,
    entity_urls: &[String],
    sender_name: &str,
    username: &str,
    chat_title: &str,
) -> BotAntispamEvalOutcome {
    evaluate_bot_group_antispam_in_chat(
        enabled,
        block_links,
        block_forwards,
        keywords,
        whitelist_domains,
        action,
        warn_text,
        bot_username,
        bot_name,
        incoming_text,
        is_forwarded,
        entity_urls,
        sender_name,
        username,
        chat_title,
        0,
    )
}

/// 携带真实群 `chat_id` 的群防广告/违禁词规则评估器（确保警示模板中的 `{chat_id}` 渲染为真实群 ID 而非 0）。
#[allow(clippy::too_many_arguments)]
pub fn evaluate_bot_group_antispam_in_chat(
    enabled: bool,
    block_links: bool,
    block_forwards: bool,
    keywords: &[String],
    whitelist_domains: &[String],
    action: &str,
    warn_text: &str,
    bot_username: &str,
    bot_name: &str,
    incoming_text: &str,
    is_forwarded: bool,
    entity_urls: &[String],
    sender_name: &str,
    username: &str,
    chat_title: &str,
    chat_id: i64,
) -> BotAntispamEvalOutcome {
    let norm_act = match action.trim().to_ascii_lowercase().as_str() {
        "delete_mute_1h" => "delete_mute_1h",
        "delete_mute_24h" => "delete_mute_24h",
        "delete_ban" => "delete_ban",
        _ => "delete",
    };
    if !enabled {
        return BotAntispamEvalOutcome {
            triggered: false,
            reason: "未开启群防广告守护".to_string(),
            action: norm_act.to_string(),
            action_label: antispam_action_label(norm_act).to_string(),
            rendered_warning: String::new(),
        };
    }

    let mut hit_reason: Option<String> = None;
    if block_forwards && is_forwarded {
        hit_reason = Some("禁止群内转发外部推广帖".to_string());
    } else if block_links
        && text_or_entities_contain_unwhitelisted_ad_link(
            incoming_text,
            entity_urls,
            bot_username,
            whitelist_domains,
        )
    {
        hit_reason = Some("包含外部网址或 @引流信息".to_string());
    } else if !incoming_text.trim().is_empty() {
        let lower = strip_zero_width_obfuscation(incoming_text).to_lowercase();
        for kw in keywords {
            let k = kw.trim();
            if !k.is_empty() && lower.contains(&strip_zero_width_obfuscation(k).to_lowercase()) {
                hit_reason = Some(format!("命中违禁词「{k}」"));
                break;
            }
        }
    }

    if let Some(reason) = hit_reason {
        let rendered = if warn_text.trim().is_empty() {
            String::new()
        } else {
            render_bot_antispam_warning_template_for_mode(
                warn_text,
                if sender_name.trim().is_empty() {
                    "成员"
                } else {
                    sender_name
                },
                username,
                chat_id,
                bot_name,
                chat_title,
                &reason,
                "html",
            )
        };
        BotAntispamEvalOutcome {
            triggered: true,
            reason,
            action: norm_act.to_string(),
            action_label: antispam_action_label(norm_act).to_string(),
            rendered_warning: rendered,
        }
    } else {
        BotAntispamEvalOutcome {
            triggered: false,
            reason: "未触发任何群防广告规则，正常放行".to_string(),
            action: norm_act.to_string(),
            action_label: antispam_action_label(norm_act).to_string(),
            rendered_warning: String::new(),
        }
    }
}

/// 查询指定用户在群内是否为群主或管理员（`getChatMember`），用于防广告守护自动豁免群管避免误删。
async fn is_bot_chat_admin_or_creator(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    user_id: i64,
) -> bool {
    if user_id <= 0 {
        return true;
    }
    match call_bot_api(
        settings,
        token,
        "getChatMember",
        json!({ "chat_id": chat_id, "user_id": user_id }),
        8,
    )
    .await
    {
        Ok(val) => matches!(
            val.get("status").and_then(|s| s.as_str()),
            Some("creator" | "administrator")
        ),
        Err(_) => false,
    }
}

/// 执行群防广告处置动作（先删违规帖 `deleteMessage`，再按策略执行禁言 `restrictChatMember` 或封禁踢出 `banChatMember`）。
async fn execute_bot_antispam_enforcement(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    msg_id: i64,
    user_id: i64,
    action: &str,
) -> (bool, bool) {
    let deleted = if msg_id > 0 {
        call_bot_api(
            settings,
            token,
            "deleteMessage",
            json!({ "chat_id": chat_id, "message_id": msg_id }),
            10,
        )
        .await
        .is_ok()
    } else {
        false
    };
    let punished = match action {
        "delete_mute_1h" | "delete_mute_24h" if user_id > 0 => {
            let secs = if action == "delete_mute_24h" {
                86_400
            } else {
                3_600
            };
            let until_date = chrono::Utc::now().timestamp() + secs;
            call_bot_api(
                settings,
                token,
                "restrictChatMember",
                json!({
                    "chat_id": chat_id,
                    "user_id": user_id,
                    "permissions": {
                        "can_send_messages": false,
                        "can_send_audios": false,
                        "can_send_documents": false,
                        "can_send_photos": false,
                        "can_send_videos": false,
                        "can_send_video_notes": false,
                        "can_send_voice_notes": false,
                        "can_send_polls": false,
                        "can_send_other_messages": false,
                        "can_add_web_page_previews": false,
                    },
                    "until_date": until_date,
                }),
                10,
            )
            .await
            .is_ok()
        }
        "delete_ban" if user_id > 0 => call_bot_api(
            settings,
            token,
            "banChatMember",
            json!({ "chat_id": chat_id, "user_id": user_id }),
            10,
        )
        .await
        .is_ok(),
        _ => false,
    };
    (deleted, punished)
}

/// 针对外部马甲频道（Send as Channel）违规帖执行删除与 `banChatSenderChat` 封禁（非纯删模式自动封禁该马甲频道）。
async fn execute_bot_antispam_enforcement_for_sender_chat(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    msg_id: i64,
    sender_chat_id: i64,
    action: &str,
) -> (bool, bool) {
    let deleted = if msg_id > 0 {
        call_bot_api(
            settings,
            token,
            "deleteMessage",
            json!({ "chat_id": chat_id, "message_id": msg_id }),
            10,
        )
        .await
        .is_ok()
    } else {
        false
    };
    let punished = if action != "delete" && sender_chat_id != 0 {
        call_bot_api(
            settings,
            token,
            "banChatSenderChat",
            json!({ "chat_id": chat_id, "sender_chat_id": sender_chat_id }),
            10,
        )
        .await
        .is_ok()
    } else {
        false
    };
    (deleted, punished)
}

/// Force-Subscribe 强制关注门禁「我已关注，点击验证」固定回调标识。
pub const FORCE_SUB_VERIFY_CALLBACK: &str = "__tghub_verify_sub__";

/// 群新成员进群真人点击验证按钮回调前缀（格式：`__tghub_gcap__:<chat_id>:<user_id>`）。
pub const GROUP_CAPTCHA_CALLBACK_PREFIX: &str = "__tghub_gcap__:";

/// 归一化进群真人验证提示卡自动清理时间（分钟：0 默认 5 分钟，范围 1–15 分钟）。
pub fn normalize_group_captcha_timeout_mins(raw: u64) -> u64 {
    if raw == 0 {
        5
    } else {
        raw.clamp(1, 15)
    }
}

/// 构造群新成员进群真人点击验证 HTML 卡片与专属按钮（严格 HTML 转义用户名与群名防注入）。
pub fn build_group_captcha_card(
    prompt_tpl: &str,
    first_name: &str,
    chat_title: &str,
    chat_id: i64,
    user_id: i64,
    timeout_mins: u64,
) -> (String, Vec<Vec<BotInlineButton>>) {
    let mins = normalize_group_captcha_timeout_mins(timeout_mins);
    let safe_name = escape_bot_html(if first_name.trim().is_empty() {
        "新朋友"
    } else {
        first_name.trim()
    });
    let safe_title = escape_bot_html(if chat_title.trim().is_empty() {
        "本群"
    } else {
        chat_title.trim()
    });
    let tpl = if prompt_tpl.trim().is_empty() {
        "🛡️ 欢迎 <b>{first_name}</b> 加入 <b>{chat_title}</b>！\n为防止广告机器人进群刷屏，已临时限制发言，请本人点击下方按钮完成真人验证解除禁言（本提示 {timeout_mins} 分钟后自动清理）。"
    } else {
        prompt_tpl.trim()
    };
    let mins_str = mins.to_string();
    let now = chrono::Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let time_str = now.format("%H:%M").to_string();
    let rendered = render_bot_tokens_single_pass(tpl, |key| match key {
        "first_name" | "name" => Some(safe_name.as_str()),
        "chat_title" => Some(safe_title.as_str()),
        "timeout_mins" => Some(mins_str.as_str()),
        "date" => Some(date_str.as_str()),
        "time" => Some(time_str.as_str()),
        _ => None,
    });
    let btns = vec![vec![BotInlineButton {
        text: "✅ 点击验证我是真人（解除发言限制）".to_string(),
        callback_data: format!("{GROUP_CAPTCHA_CALLBACK_PREFIX}{chat_id}:{user_id}"),
        ..Default::default()
    }]];
    (rendered, btns)
}

/// 解析进群真人验证按钮回调数据，仅接受合法的负数群 ID 与正数目标成员 UID。
pub fn parse_group_captcha_callback(data: &str) -> Option<(i64, i64)> {
    let rest = data.trim().strip_prefix(GROUP_CAPTCHA_CALLBACK_PREFIX)?;
    let (cid_s, uid_s) = rest.split_once(':')?;
    let cid = cid_s.parse::<i64>().ok()?;
    let uid = uid_s.parse::<i64>().ok()?;
    if cid < 0 && uid > 0 {
        Some((cid, uid))
    } else {
        None
    }
}

/// 从 Telegram `getChat` 返回的群信息中提取群默认成员权限（`permissions`），
/// 防止入群真人验证解禁时把被群管关闭发图/发链接/发投票权限的成员越权提权；
/// 若 `getChat` 失败或未包含 `permissions` 对象，则回退到常规默认发言权限集合。
pub fn extract_group_default_unmute_permissions(chat_result: Option<&Value>) -> Value {
    if let Some(perms) = chat_result
        .and_then(|c| c.get("permissions"))
        .and_then(|p| p.as_object())
    {
        if !perms.is_empty() {
            return Value::Object(perms.clone());
        }
    }
    json!({
        "can_send_messages": true,
        "can_send_audios": true,
        "can_send_documents": true,
        "can_send_photos": true,
        "can_send_videos": true,
        "can_send_video_notes": true,
        "can_send_voice_notes": true,
        "can_send_polls": true,
        "can_send_other_messages": true,
        "can_add_web_page_previews": true,
    })
}

/// 校验 Telegram Stars `pre_checkout_query` 基本合法性（拒绝金额 `<= 0` 或缺失币种的异常结账请求）。
pub fn validate_stars_pre_checkout_query(pcq: &Value) -> Result<(), &'static str> {
    let amount = pcq
        .get("total_amount")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if amount <= 0 {
        return Err("无效支付金额");
    }
    let currency = pcq
        .get("currency")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if currency.is_empty() {
        return Err("无效支付币种");
    }
    Ok(())
}

/// 校验并归一化强制关注频道/群组门禁配置（含目标 `@channel`/`-100...` 归一化与链接 SSRF 防护）。
pub fn validate_bot_force_sub_config(
    enabled: bool,
    raw_chat_id: &str,
    raw_invite_url: &str,
    raw_prompt: &str,
) -> AppResult<(String, String, String)> {
    let trimmed_chat = raw_chat_id.trim();
    let chat_id = if trimmed_chat.is_empty() {
        String::new()
    } else if let Ok(num) = trimmed_chat.parse::<i64>() {
        if num >= 0 || num == i64::MIN {
            return Err(AppError::bad_request(
                "强制关注目标必须为频道或群组（负数 Chat ID 如 -100... 或公开 @用户名），不支持个人用户 ID",
            ));
        }
        num.to_string()
    } else {
        let mut s = trimmed_chat;
        let had_scheme = s.contains("://");
        if had_scheme {
            let mut stripped = None;
            for prefix in ["https://", "http://"] {
                if s.get(..prefix.len()).is_some_and(|h| h.eq_ignore_ascii_case(prefix)) {
                    stripped = Some(&s[prefix.len()..]);
                    break;
                }
            }
            let Some(rest) = stripped else {
                return Err(AppError::bad_request(
                    "强制关注目标链接仅支持 https://t.me/...、@频道用户名 或 -100... 数字 Chat ID",
                ));
            };
            s = rest;
        }
        if s.get(..4).is_some_and(|h| h.eq_ignore_ascii_case("www.")) {
            s = &s[4..];
        }
        let mut matched_host = false;
        for host in ["t.me/", "telegram.me/", "telegram.dog/"] {
            if s.get(..host.len()).is_some_and(|h| h.eq_ignore_ascii_case(host)) {
                s = &s[host.len()..];
                matched_host = true;
                break;
            }
        }
        if matched_host {
            // 私有频道/超级群内部链接 `t.me/c/<bare_id>[/<msg>]` 自动转为标准 Bot API `-100<bare_id>`
            if s.get(..2).is_some_and(|h| h.eq_ignore_ascii_case("c/")) {
                let id_part = s[2..].split(['/', '?', '#']).next().unwrap_or("").trim();
                let bare = id_part.parse::<i64>().ok().filter(|&v| v > 0).ok_or_else(|| {
                    AppError::bad_request("强制关注私有频道链接 t.me/c/... 缺少有效频道 ID")
                })?;
                let bot_cid = bare
                    .checked_add(1_000_000_000_000i64)
                    .and_then(|v| v.checked_neg())
                    .ok_or_else(|| AppError::bad_request("强制关注目标 Chat ID 超出范围"))?;
                bot_cid.to_string()
            } else {
                if s.get(..2).is_some_and(|h| h.eq_ignore_ascii_case("s/")) {
                    s = &s[2..];
                }
                let handle = s
                    .trim_start_matches('@')
                    .split(['/', '?', '#'])
                    .next()
                    .unwrap_or("")
                    .trim();
                if handle.len() < 4
                    || handle.len() > 32
                    || handle.starts_with('+')
                    || !handle.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                    || crate::tasks::workers::is_telegram_reserved_path_segment(handle)
                    || !handle
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return Err(AppError::bad_request(
                        "强制关注目标格式无效（不支持邀请链接 +hash 或保留路径）：请输入公开 @频道用户名、t.me/频道名 或 -100... 数字 Chat ID",
                    ));
                }
                format!("@{handle}")
            }
        } else {
            // 支持官方子域名格式 `https://<channel>.t.me` / `<channel>.telegram.me` / `<channel>.telegram.dog`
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
            let handle = if let Some(n) = sub_len {
                &host_part[..n]
            } else if had_scheme {
                return Err(AppError::bad_request(
                    "强制关注目标链接必须为 Telegram 频道/群组地址（t.me/... 或 <channel>.t.me）",
                ));
            } else {
                s.trim_start_matches('@')
                    .split(['/', '?', '#'])
                    .next()
                    .unwrap_or("")
                    .trim()
            };
            if handle.len() < 4
                || handle.len() > 32
                || handle.starts_with('+')
                || !handle.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                || crate::tasks::workers::is_telegram_reserved_path_segment(handle)
                || !handle
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(AppError::bad_request(
                    "强制关注目标格式无效：请输入公开 @频道用户名 或 -100... 数字 Chat ID",
                ));
            }
            format!("@{handle}")
        }
    };
    if enabled && chat_id.is_empty() {
        return Err(AppError::bad_request(
            "开启「强制关注门禁」时必须填写必关注的频道/群组（@channel 或 -100...）",
        ));
    }
    let mut invite_url = raw_invite_url.trim().to_string();
    if !invite_url.is_empty() {
        if !invite_url.to_ascii_lowercase().starts_with("https://") {
            return Err(AppError::bad_request(
                "强制关注引导邀请链接必须以 https:// 开头",
            ));
        }
        if invite_url.chars().count() > 2048 {
            return Err(AppError::bad_request("强制关注引导邀请链接不能超过 2048 字符"));
        }
        validate_webhook_url(&invite_url)?;
    } else if chat_id.starts_with('@') {
        invite_url = format!("https://t.me/{}", chat_id.trim_start_matches('@'));
    }
    if enabled && invite_url.is_empty() {
        return Err(AppError::bad_request(
            "使用数字 Chat ID 作为私有频道/群门禁时，请同时填写 https://t.me/+... 邀请链接以便用户跳转关注",
        ));
    }
    let prompt = raw_prompt.trim().to_string();
    if prompt.encode_utf16().count() > 2048 {
        return Err(AppError::bad_request("强制关注引导文案不能超过 2048 字符"));
    }
    Ok((chat_id, invite_url, prompt))
}

/// 构造 Force-Subscribe 未关注用户的引导文案与官方双行内联按钮（立即关注 + 一键验证解锁）。
pub fn build_force_sub_gate_reply(
    bot_name: &str,
    first_name: &str,
    username: &str,
    user_id: i64,
    custom_prompt: &str,
    target_chat: &str,
    invite_url: &str,
) -> (String, Vec<Vec<BotInlineButton>>) {
    let default_prompt = format!(
        "🔒 <b>请先关注官方频道后解锁使用</b>\n\n嗨 {{first_name}}，请点击下方按钮关注 {}，完成后点击「✅ 我已关注，立即验证」即可解锁全部功能！",
        if target_chat.starts_with('@') {
            escape_bot_html(target_chat)
        } else {
            "官方频道".to_string()
        }
    );
    let tpl = if custom_prompt.trim().is_empty() {
        default_prompt.as_str()
    } else {
        custom_prompt
    };
    let rendered =
        render_bot_reply_template_for_mode(tpl, first_name, username, user_id, bot_name, "html");
    let resolved_url = if !invite_url.trim().is_empty() {
        invite_url.trim().to_string()
    } else if target_chat.starts_with('@') {
        format!("https://t.me/{}", target_chat.trim_start_matches('@'))
    } else {
        String::new()
    };
    let mut rows = Vec::new();
    if !resolved_url.is_empty() {
        rows.push(vec![BotInlineButton {
            text: "📢 立即关注官方频道 / 加入群组".to_string(),
            url: resolved_url,
            ..Default::default()
        }]);
    }
    rows.push(vec![BotInlineButton {
        text: "✅ 我已关注，立即验证解锁".to_string(),
        callback_data: FORCE_SUB_VERIFY_CALLBACK.to_string(),
        ..Default::default()
    }]);
    (rendered, rows)
}

/// 具备超级群升级（`migrate_to_chat_id`）自愈能力的 `check_bot_user_is_member` 封装：
/// 若强制关注目标由普通群升级为超级群，自动持久化换绑并立即用新超级群 ID 重试核验，返回 `(核验结果, 生效目标)`。
async fn check_bot_user_is_member_resilient(
    storage: &Arc<Storage>,
    bot_id: &str,
    settings: &AppSettings,
    token: &str,
    target_chat: &str,
    user_id: i64,
) -> (Result<bool, BotApiError>, String) {
    let first = check_bot_user_is_member(settings, token, target_chat, user_id).await;
    if let Err(ref err) = first {
        if let Some(new_cid) = err.migrate_to_chat_id {
            let new_target = new_cid.to_string();
            if let Ok(old_cid) = target_chat.trim().parse::<i64>() {
                let st_mig = Arc::clone(storage);
                let bid_mig = bot_id.to_string();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = st_mig.migrate_bot_subscriber_chat_id(&bid_mig, old_cid, new_cid);
                })
                .await;
            }
            let retry = check_bot_user_is_member(settings, token, &new_target, user_id).await;
            return (retry, new_target);
        }
    }
    (first, target_chat.to_string())
}

/// 调用 `getChatMember` 实时核验用户是否已加入指定频道或群组（返回 `Ok(true)` 已加入、`Ok(false)` 未加入、`Err` 无法核验）。
async fn check_bot_user_is_member(
    settings: &AppSettings,
    token: &str,
    target_chat: &str,
    user_id: i64,
) -> Result<bool, BotApiError> {
    if user_id <= 0 {
        return Ok(false);
    }
    let chat_val: Value = if let Ok(num) = target_chat.trim().parse::<i64>() {
        json!(num)
    } else {
        let h = target_chat.trim();
        json!(if h.starts_with('@') {
            h.to_string()
        } else {
            format!("@{h}")
        })
    };
    match call_bot_api(
        settings,
        token,
        "getChatMember",
        json!({ "chat_id": chat_val, "user_id": user_id }),
        10,
    )
    .await
    {
        Ok(val) => {
            let status = val.get("status").and_then(|s| s.as_str()).unwrap_or("");
            let is_member = match status {
                "creator" | "administrator" | "member" => true,
                "restricted" => val
                    .get("is_member")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                _ => false,
            };
            Ok(is_member)
        }
        Err(err) => {
            if err.description.contains("USER_NOT_PARTICIPANT") {
                Ok(false)
            } else {
                Err(err)
            }
        }
    }
}

/// 校验 Bot 已发消息运维动作（原地编辑 / 远程撤回 / 置顶 / 取消置顶）。
pub fn validate_bot_message_action(
    action: &str,
    chat_target: &str,
    message_id: i64,
    text: Option<&str>,
) -> AppResult<&'static str> {
    let trimmed_target = chat_target.trim();
    if trimmed_target.is_empty() {
        return Err(AppError::bad_request("缺少有效的目标 Chat ID 或 @频道名"));
    }
    let (base_target, _) = parse_bot_chat_target_and_thread(trimmed_target);
    if let Ok(num) = base_target.parse::<i64>() {
        if num == 0 || num == i64::MIN {
            return Err(AppError::bad_request("目标 Chat ID 无效"));
        }
    }
    if message_id <= 0 {
        return Err(AppError::bad_request("缺少有效的消息 ID（message_id 需大于 0）"));
    }
    let norm = match action.trim().to_ascii_lowercase().as_str() {
        "edit" => "edit",
        "delete" => "delete",
        "pin" => "pin",
        "unpin" => "unpin",
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的消息管理动作「{other}」，可选：edit / delete / pin / unpin"
            )));
        }
    };
    if norm == "edit" {
        let t = text.unwrap_or("").trim();
        if t.is_empty() {
            return Err(AppError::bad_request("原地编辑消息时新正文不能为空"));
        }
        if t.encode_utf16().count() > 4096 {
            return Err(AppError::bad_request("消息正文不能超过 Telegram 4096 字符限制"));
        }
    }
    Ok(norm)
}

/// 对 Bot 已发送的消息执行官方运维动作：`editMessageText` / `deleteMessage` / `pinChatMessage` / `unpinChatMessage`。
/// 判断 Telegram `editMessageText` 返回的错误是否是因为目标消息属于图片/附件/视频/相册（无正文文本、需改用 `editMessageCaption`）。
pub fn is_bot_edit_text_media_fallback_error(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    lower.contains("there is no text in the message to edit")
        || lower.contains("message has no text")
}

/// 归一化 Telegram Bot API `parse_mode` 参数（统一支持 HTML / Markdown / MarkdownV2 及短别名 md / md2）。
pub fn normalize_bot_api_parse_mode(parse_mode: &str) -> Option<&'static str> {
    match parse_mode.trim().to_ascii_lowercase().as_str() {
        "html" => Some("HTML"),
        "markdown" | "md" => Some("Markdown"),
        "markdownv2" | "md2" => Some("MarkdownV2"),
        _ => None,
    }
}

/// 统一解析并校验 Bot API 发送/查询目标（自动剥离 `#topic_id`，拦截空目标、`0`、`i64::MIN` 及含空白/控制字符的非法用户名）。
pub fn resolve_bot_api_chat_target(
    chat_target: &str,
) -> Result<(Value, String, Option<i64>), String> {
    let (clean_target, thread_id) = parse_bot_chat_target_and_thread(chat_target);
    if clean_target.is_empty() {
        return Err("目标 Chat ID 或 @频道名不能为空".to_string());
    }
    if let Ok(num) = clean_target.parse::<i64>() {
        if num == 0 || num == i64::MIN {
            return Err("目标 Chat ID 无效（不能为 0 或溢出值）".to_string());
        }
        return Ok((json!(num), num.to_string(), thread_id));
    }
    let handle = clean_target.trim_start_matches('@').trim();
    if handle.is_empty() || handle.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("目标 @用户名/频道名格式无效".to_string());
    }
    let formatted = format!("@{handle}");
    Ok((json!(formatted), formatted, thread_id))
}

/// 构造 `editMessageCaption` 请求载荷（支持 HTML/Markdown/MarkdownV2 解析模式与可选内联按钮键盘更新）。
pub fn build_bot_edit_caption_payload(
    chat_val: Value,
    message_id: i64,
    new_caption: &str,
    parse_mode: &str,
    inline_buttons: Option<&[Vec<BotInlineButton>]>,
) -> Value {
    let mut body = json!({
        "chat_id": chat_val,
        "message_id": message_id,
        "caption": new_caption.trim(),
    });
    if let Some(pm) = normalize_bot_api_parse_mode(parse_mode) {
        body["parse_mode"] = json!(pm);
    }
    if let Some(btns) = inline_buttons {
        if let Some(markup) = build_inline_keyboard_markup(btns) {
            body["reply_markup"] = markup;
        }
    }
    body
}

#[allow(clippy::too_many_arguments)]
pub async fn perform_bot_message_action(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    message_id: i64,
    action: &str,
    new_text: Option<&str>,
    parse_mode: &str,
    inline_buttons: Option<&[Vec<BotInlineButton>]>,
    disable_web_page_preview: bool,
) -> AppResult<&'static str> {
    let norm = validate_bot_message_action(action, chat_target, message_id, new_text)?;
    let (chat_val, _, _) =
        resolve_bot_api_chat_target(chat_target).map_err(AppError::bad_request)?;
    match norm {
        "edit" => {
            let clean_text = new_text.unwrap_or("").trim();
            let mut body = json!({
                "chat_id": chat_val.clone(),
                "message_id": message_id,
                "text": clean_text,
            });
            if let Some(pm) = normalize_bot_api_parse_mode(parse_mode) {
                body["parse_mode"] = json!(pm);
            }
            if disable_web_page_preview {
                body["disable_web_page_preview"] = json!(true);
            }
            if let Some(btns) = inline_buttons {
                if let Some(markup) = build_inline_keyboard_markup(btns) {
                    body["reply_markup"] = markup;
                }
            }
            if let Err(err) = call_bot_api(settings, token, "editMessageText", body, 15).await {
                if !err.description.to_lowercase().contains("message is not modified") {
                    if is_bot_edit_text_media_fallback_error(&err.description) {
                        if clean_text.encode_utf16().count() > 1024 {
                            return Err(AppError::bad_request(
                                "图片/附件/相册配文长度不能超过 1024 字符（UTF-16）",
                            ));
                        }
                        let cap_body = build_bot_edit_caption_payload(
                            chat_val,
                            message_id,
                            clean_text,
                            parse_mode,
                            inline_buttons,
                        );
                        if let Err(cap_err) =
                            call_bot_api(settings, token, "editMessageCaption", cap_body, 15).await
                        {
                            if !cap_err
                                .description
                                .to_lowercase()
                                .contains("message is not modified")
                            {
                                return Err(cap_err.into_app_error());
                            }
                        }
                    } else {
                        return Err(err.into_app_error());
                    }
                }
            }
        }
        "delete" => {
            call_bot_api(
                settings,
                token,
                "deleteMessage",
                json!({ "chat_id": chat_val, "message_id": message_id }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
        }
        "pin" => {
            call_bot_api(
                settings,
                token,
                "pinChatMessage",
                json!({
                    "chat_id": chat_val,
                    "message_id": message_id,
                    "disable_notification": true,
                }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
        }
        "unpin" => {
            call_bot_api(
                settings,
                token,
                "unpinChatMessage",
                json!({ "chat_id": chat_val, "message_id": message_id }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
        }
        _ => {}
    }
    Ok(norm)
}

/// 提取斜杠命令后的附带参数（如 `/start kol_alice` -> `"kol_alice"`，`/order@bot 1001` -> `"1001"`）。
pub fn extract_bot_command_args(incoming_text: &str) -> String {
    let trimmed = incoming_text.trim();
    if !trimmed.starts_with('/') {
        return String::new();
    }
    match trimmed.split_once(char::is_whitespace) {
        Some((_, rest)) => rest.trim().to_string(),
        None => String::new(),
    }
}

/// 匹配带参命令规则的参数表达式（大小写不敏感；支持 `|` / `,` 多值、前缀通配 `kol_*` 以及全参通配 `*`）。
pub fn bot_command_arg_matches(want_arg: &str, incoming_arg: &str) -> bool {
    let inc = incoming_arg.trim().to_ascii_lowercase();
    if inc.is_empty() {
        return false;
    }
    want_arg
        .split(['|', ',', '，'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|pat| {
            let pat_lower = pat.to_ascii_lowercase();
            if pat_lower == "*" {
                true
            } else if let Some(prefix) = pat_lower.strip_suffix('*') {
                !prefix.is_empty() && inc.starts_with(prefix)
            } else {
                inc == pat_lower
            }
        })
}

/// 确定性规则匹配引擎：按顺序匹配启用的 Bot 规则（命令支持 `/start@botname arg` 及带参精确/通配路由，如 `/start vip`、`/start kol_*`；`contains` 支持 `|` 或 `，` 多关键词；`fallback` 仅匹配非回调普通消息）。
#[cfg(test)]
pub fn match_bot_auto_reply(
    rules: &[BotAutoReplyRule],
    incoming_text: &str,
    is_callback: bool,
    bot_username: &str,
) -> Option<usize> {
    match_bot_auto_reply_in_chat(rules, incoming_text, is_callback, bot_username, "private")
}

/// 按规则 `chat_scope`（`all` / `private` / `group`）与群聊兜底防刷屏护栏匹配最优先的 Bot 自动回复规则。
pub fn match_bot_auto_reply_in_chat(
    rules: &[BotAutoReplyRule],
    incoming_text: &str,
    is_callback: bool,
    bot_username: &str,
    chat_type: &str,
) -> Option<usize> {
    let text = incoming_text.trim();
    if text.is_empty() {
        return None;
    }
    let text_lower = text.to_lowercase();
    let bot_un_lower = bot_username.trim().trim_start_matches('@').to_ascii_lowercase();
    let mut fallback_idx: Option<usize> = None;

    for (idx, r) in rules.iter().enumerate() {
        if !r.enabled || !bot_rule_matches_chat_type(r, chat_type) {
            continue;
        }
        match r.match_type.as_str() {
            "callback" => {
                if is_callback && text == r.pattern.trim() {
                    return Some(idx);
                }
            }
            "command" => {
                if is_callback {
                    continue;
                }
                let trimmed_pat = r.pattern.trim();
                let (raw_cmd, want_arg_opt) = match trimmed_pat.split_once(char::is_whitespace) {
                    Some((c, a)) => {
                        let a_trim = a.trim();
                        (c, if a_trim.is_empty() { None } else { Some(a_trim) })
                    }
                    None => (trimmed_pat, None),
                };
                let want_cmd = raw_cmd.trim_start_matches('/').to_ascii_lowercase();
                if want_cmd.is_empty() {
                    continue;
                }
                let (first_token, incoming_arg) = match text.split_once(char::is_whitespace) {
                    Some((f, rest)) => (f, rest.trim()),
                    None => (text, ""),
                };
                if let Some(cmd_part) = first_token.strip_prefix('/') {
                    let (cmd_name, target_bot) = match cmd_part.split_once('@') {
                        Some((c, b)) => (c.to_ascii_lowercase(), Some(b.to_ascii_lowercase())),
                        None => (cmd_part.to_ascii_lowercase(), None),
                    };
                    let bot_ok = match target_bot {
                        None => true,
                        Some(ref tb) => bot_un_lower.is_empty() || tb == &bot_un_lower,
                    };
                    if cmd_name == want_cmd && bot_ok {
                        if let Some(want_arg) = want_arg_opt {
                            if bot_command_arg_matches(want_arg, incoming_arg) {
                                return Some(idx);
                            }
                        } else {
                            // 裸命令（如 `/start`）遇到带参深链输入（如 `/start vip`）时，优先向前探测更精准的带参命令规则
                            if !incoming_arg.is_empty() {
                                for (sub_idx, sub_r) in rules.iter().enumerate().skip(idx + 1) {
                                    if !sub_r.enabled
                                        || sub_r.match_type != "command"
                                        || !bot_rule_matches_chat_type(sub_r, chat_type)
                                    {
                                        continue;
                                    }
                                    if let Some((sc, sa)) =
                                        sub_r.pattern.trim().split_once(char::is_whitespace)
                                    {
                                        let sc_norm =
                                            sc.trim_start_matches('/').to_ascii_lowercase();
                                        let sa_trim = sa.trim();
                                        if sc_norm == cmd_name
                                            && !sa_trim.is_empty()
                                            && bot_command_arg_matches(sa_trim, incoming_arg)
                                        {
                                            return Some(sub_idx);
                                        }
                                    }
                                }
                            }
                            return Some(idx);
                        }
                    }
                }
            }
            "exact" => {
                if !is_callback && text_lower == r.pattern.trim().to_lowercase() {
                    return Some(idx);
                }
            }
            "contains" => {
                if is_callback {
                    continue;
                }
                let matched = r
                    .pattern
                    .split(['|', ',', '，', '\n'])
                    .map(str::trim)
                    .filter(|kw| !kw.is_empty())
                    .any(|kw| text_lower.contains(&kw.to_lowercase()));
                if matched {
                    return Some(idx);
                }
            }
            "regex" => {
                if is_callback {
                    continue;
                }
                if let Ok(re) = compile_bot_regex_cached(r.pattern.trim()) {
                    if re.is_match(text) {
                        return Some(idx);
                    }
                }
            }
            "fallback" => {
                if !is_callback && fallback_idx.is_none() {
                    fallback_idx = Some(idx);
                }
            }
            _ => {}
        }
    }
    fallback_idx
}

/// 在流式字节上限与读取超时约束下读取 Bot API HTTP 响应体，杜绝异常代理返回巨型响应体触发 OOM。
async fn read_bot_api_response_bytes(
    resp: reqwest::Response,
    max_bytes: usize,
    timeout_secs: u64,
    timeout_label: &str,
) -> Result<Vec<u8>, BotApiError> {
    let bytes = crate::notify::read_bounded_response_bytes(
        resp,
        max_bytes.saturating_add(1),
        timeout_secs,
    )
    .await
    .map_err(|e| {
        if e.contains("超时") {
            BotApiError {
                code: 408,
                description: timeout_label.to_string(),
                retry_after: None,
        migrate_to_chat_id: None,
            }
        } else {
            BotApiError {
                code: 502,
                description: format!("读取响应失败: {e}"),
                retry_after: None,
        migrate_to_chat_id: None,
            }
        }
    })?;
    if bytes.len() > max_bytes {
        return Err(BotApiError {
            code: 502,
            description: "Bot API 响应体超过安全上限".to_string(),
            retry_after: None,
        migrate_to_chat_id: None,
        });
    }
    Ok(bytes)
}

/// 调用官方 Telegram Bot API（自动遵循全局 SOCKS5/HTTP 代理设置，带超时与有界响应体保护）。
pub async fn call_bot_api(
    settings: &AppSettings,
    token: &str,
    method: &str,
    payload: Value,
    timeout_secs: u64,
) -> Result<Value, BotApiError> {
    let clean_token = token.trim();
    if let Err(e) = validate_telegram_bot_token(clean_token) {
        return Err(BotApiError {
            code: 400,
            description: e.to_string(),
            retry_after: None,
        migrate_to_chat_id: None,
        });
    }
    let client = build_telegram_bot_client(settings).map_err(|e| BotApiError {
        code: 500,
        description: e.to_string(),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let url = format!("https://api.telegram.org/bot{clean_token}/{method}");
    let resp = tokio::time::timeout(
        Duration::from_secs(timeout_secs.max(5)),
        client.post(&url).json(&payload).send(),
    )
    .await
    .map_err(|_| BotApiError {
        code: 408,
        description: format!("调用 Telegram Bot API ({method}) 超时"),
        retry_after: None,
        migrate_to_chat_id: None,
    })?
    .map_err(|e| BotApiError {
        code: 502,
        description: format!("网络请求失败: {}", format_bot_reqwest_error(e)),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;

    let status = resp.status().as_u16();
    let body_bytes = read_bot_api_response_bytes(
        resp,
        8 * 1024 * 1024,
        15,
        "读取 Bot API 响应体超时",
    )
    .await?;
    let v: Value = serde_json::from_slice(&body_bytes).map_err(|_| BotApiError {
        code: status,
        description: format!(
            "Bot API 返回非 JSON 响应 (HTTP {status})"
        ),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    if v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(parse_bot_api_error_from_json(&v, status))
    }
}

/// 单次全量同步 Bot 在线元数据快照（`getMe` + `getWebhookInfo` + `getMyCommands` + 简介与说明）。
pub struct BotLiveSnapshot {
    pub bot_user_id: i64,
    pub username: String,
    pub name: String,
    pub can_join_groups: bool,
    pub can_read_all_group_messages: bool,
    pub supports_inline_queries: bool,
    pub webhook_url: String,
    pub webhook_pending_count: i64,
    pub webhook_last_error: String,
    pub commands: Vec<BotCommandItem>,
    pub short_description: String,
    pub description: String,
}

/// 将在线拉取的 [`BotLiveSnapshot`] 统一回写至托管 Bot 记录：
/// 1. 同步 Bot 基础元数据、指令集与 Webhook 运行态并将状态复位为 `"正常"`；
/// 2. 若远程 Webhook 已清空，顺带清除本地残留的过期 `webhook_secret`；
/// 3. 若远程已激活 Webhook 且本地仍标记开启长轮询，自动关闭 `polling_enabled` 并返回 `true`，
///    提示调用方同步停止本地长轮询协程，避免 Telegram `409 Conflict` 冲突死循环。
pub fn apply_bot_live_snapshot(
    bot: &mut crate::models::ManagedBotRecord,
    snap: BotLiveSnapshot,
) -> bool {
    bot.bot_user_id = snap.bot_user_id;
    bot.username = snap.username;
    bot.name = snap.name;
    bot.short_description = snap.short_description;
    bot.description = snap.description;
    bot.can_join_groups = snap.can_join_groups;
    bot.can_read_all_group_messages = snap.can_read_all_group_messages;
    bot.supports_inline_queries = snap.supports_inline_queries;
    bot.webhook_url = snap.webhook_url;
    bot.webhook_pending_count = snap.webhook_pending_count;
    bot.webhook_last_error = snap.webhook_last_error;
    bot.commands = snap.commands;
    bot.status = "正常".to_string();
    bot.last_error.clear();
    bot.updated_at = crate::storage::now_str();
    if bot.webhook_url.trim().is_empty() {
        bot.webhook_secret.clear();
        false
    } else if bot.polling_enabled {
        bot.polling_enabled = false;
        true
    } else {
        false
    }
}

pub async fn fetch_bot_full_snapshot(
    settings: &AppSettings,
    token: &str,
) -> AppResult<BotLiveSnapshot> {
    let me = call_bot_api(settings, token, "getMe", json!({}), 15)
        .await
        .map_err(BotApiError::into_app_error)?;
    let bot_user_id = me.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    let username = me
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let name = me
        .get("first_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let can_join_groups = me
        .get("can_join_groups")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let can_read_all_group_messages = me
        .get("can_read_all_group_messages")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let supports_inline_queries = me
        .get("supports_inline_queries")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // 并发拉取 Webhook / 命令菜单 / 简介 / 欢迎说明（单单项失败时容错降级）
    let (wh_res, cmd_res, sdesc_res, desc_res) = tokio::join!(
        call_bot_api(settings, token, "getWebhookInfo", json!({}), 12),
        call_bot_api(settings, token, "getMyCommands", json!({}), 12),
        call_bot_api(settings, token, "getMyShortDescription", json!({}), 12),
        call_bot_api(settings, token, "getMyDescription", json!({}), 12),
    );

    let (webhook_url, webhook_pending_count, webhook_last_error) = match wh_res {
        Ok(wh) => (
            wh.get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            wh.get("pending_update_count")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            wh.get("last_error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        ),
        Err(_) => (String::new(), 0, String::new()),
    };

    let commands: Vec<BotCommandItem> = match cmd_res {
        Ok(Value::Array(arr)) => arr
            .into_iter()
            .filter_map(|item| {
                let c = item.get("command")?.as_str()?.trim().to_string();
                let d = item
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if c.is_empty() {
                    None
                } else {
                    Some(BotCommandItem {
                        command: c,
                        description: d,
                    })
                }
            })
            .collect(),
        _ => Vec::new(),
    };

    let short_description = sdesc_res
        .ok()
        .and_then(|v| v.get("short_description").and_then(|s| s.as_str()).map(String::from))
        .unwrap_or_default();
    let description = desc_res
        .ok()
        .and_then(|v| v.get("description").and_then(|s| s.as_str()).map(String::from))
        .unwrap_or_default();

    Ok(BotLiveSnapshot {
        bot_user_id,
        username,
        name,
        can_join_groups,
        can_read_all_group_messages,
        supports_inline_queries,
        webhook_url,
        webhook_pending_count,
        webhook_last_error,
        commands,
        short_description,
        description,
    })
}

/// 校验并归一化 Telegram Bot API 多语言 ISO 639-1 语言代码（留空表示全局默认，非空须为 2 位小写字母如 `zh` / `en` / `ru` / `es`）。
pub fn normalize_bot_language_code(raw: Option<&str>) -> AppResult<String> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.len() != 2 || !lower.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(AppError::bad_request(
            "语言代码需为 2 位 ISO 639-1 代码（如 zh / en / ru / es / pt / vi / ja），留空表示全局默认",
        ));
    }
    Ok(lower)
}

/// 在线读取指定语言版本的 Bot 名称、简介（About）与启动欢迎说明（Description）。
pub async fn fetch_bot_profile_on_tg(
    settings: &AppSettings,
    token: &str,
    language_code: &str,
) -> AppResult<(String, String, String)> {
    let lang = normalize_bot_language_code(Some(language_code))?;
    let mut body = json!({});
    if !lang.is_empty() {
        body["language_code"] = json!(lang);
    }
    let name = call_bot_api(settings, token, "getMyName", body.clone(), 12)
        .await
        .map_err(BotApiError::into_app_error)?
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let short_description =
        call_bot_api(settings, token, "getMyShortDescription", body.clone(), 12)
            .await
            .map_err(BotApiError::into_app_error)?
            .get("short_description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
    let description = call_bot_api(settings, token, "getMyDescription", body, 12)
        .await
        .map_err(BotApiError::into_app_error)?
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok((name, short_description, description))
}

/// 在线同步修改 Bot 名称、简介（About，≤120 字）与启动欢迎说明（Description，≤512 字，支持按 ISO 639-1 `language_code` 本地化）。
pub async fn update_bot_profile_on_tg(
    settings: &AppSettings,
    token: &str,
    name: Option<&str>,
    short_description: Option<&str>,
    description: Option<&str>,
    language_code: &str,
) -> AppResult<Vec<&'static str>> {
    let lang = normalize_bot_language_code(Some(language_code))?;
    let mut updated = Vec::new();
    if let Some(n) = name {
        let clean = n.trim();
        if (lang.is_empty() && clean.is_empty()) || clean.chars().count() > 64 {
            return Err(AppError::bad_request(if lang.is_empty() {
                "Bot 默认名称需为 1–64 个字符"
            } else {
                "Bot 本地化名称不能超过 64 个字符（留空可清除该语种覆写并回退默认）"
            }));
        }
        let mut body = json!({ "name": clean });
        if !lang.is_empty() {
            body["language_code"] = json!(lang);
        }
        call_bot_api(settings, token, "setMyName", body, 15)
            .await
            .map_err(BotApiError::into_app_error)?;
        updated.push("名称");
    }
    if let Some(sd) = short_description {
        let clean = sd.trim();
        if clean.chars().count() > 120 {
            return Err(AppError::bad_request("Bot 简介（About）不能超过 120 字符"));
        }
        let mut body = json!({ "short_description": clean });
        if !lang.is_empty() {
            body["language_code"] = json!(lang);
        }
        call_bot_api(settings, token, "setMyShortDescription", body, 15)
            .await
            .map_err(BotApiError::into_app_error)?;
        updated.push("简介");
    }
    if let Some(desc) = description {
        let clean = desc.trim();
        if clean.chars().count() > 512 {
            return Err(AppError::bad_request("Bot 欢迎说明（Description）不能超过 512 字符"));
        }
        let mut body = json!({ "description": clean });
        if !lang.is_empty() {
            body["language_code"] = json!(lang);
        }
        call_bot_api(settings, token, "setMyDescription", body, 15)
            .await
            .map_err(BotApiError::into_app_error)?;
        updated.push("启动说明");
    }
    if updated.is_empty() {
        return Err(AppError::bad_request("请至少修改 Bot 名称、简介或启动说明中的一项"));
    }
    Ok(updated)
}

/// 在线拉取指定作用域与语言版本下的 Bot 斜杠命令菜单（`getMyCommands`）。
pub async fn fetch_bot_commands_on_tg(
    settings: &AppSettings,
    token: &str,
    scope: &str,
    language_code: &str,
) -> AppResult<Vec<BotCommandItem>> {
    let lang = normalize_bot_language_code(Some(language_code))?;
    let mut body = json!({});
    if let Some(sc) = bot_command_scope_payload(scope) {
        body["scope"] = sc;
    }
    if !lang.is_empty() {
        body["language_code"] = json!(lang);
    }
    let val = call_bot_api(settings, token, "getMyCommands", body, 15)
        .await
        .map_err(BotApiError::into_app_error)?;
    let cmds = val
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    Some(BotCommandItem {
                        command: c.get("command")?.as_str()?.to_string(),
                        description: c.get("description")?.as_str()?.to_string(),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(cmds)
}

/// 在线同步或清空 Bot 斜杠命令菜单（支持按 `BotCommandScope` 与 ISO 639-1 `language_code` 独立配置）。
pub async fn sync_bot_commands_with_scope_on_tg(
    settings: &AppSettings,
    token: &str,
    commands: &[BotCommandItem],
    scope: &str,
    language_code: &str,
) -> AppResult<Vec<BotCommandItem>> {
    let lang = normalize_bot_language_code(Some(language_code))?;
    let clean = validate_bot_commands(commands)?;
    if clean.is_empty() {
        let mut body = json!({});
        if let Some(sc) = bot_command_scope_payload(scope) {
            body["scope"] = sc;
        }
        if !lang.is_empty() {
            body["language_code"] = json!(lang);
        }
        call_bot_api(settings, token, "deleteMyCommands", body, 15)
            .await
            .map_err(BotApiError::into_app_error)?;
    } else {
        let mut body = json!({ "commands": clean });
        if let Some(sc) = bot_command_scope_payload(scope) {
            body["scope"] = sc;
        }
        if !lang.is_empty() {
            body["language_code"] = json!(lang);
        }
        call_bot_api(settings, token, "setMyCommands", body, 15)
            .await
            .map_err(BotApiError::into_app_error)?;
    }
    Ok(clean)
}

/// 在线同步或清空 Bot 默认作用域斜杠命令菜单（`setMyCommands` / `deleteMyCommands`）。
pub async fn sync_bot_commands_on_tg(
    settings: &AppSettings,
    token: &str,
    commands: &[BotCommandItem],
) -> AppResult<Vec<BotCommandItem>> {
    sync_bot_commands_with_scope_on_tg(settings, token, commands, "default", "").await
}

/// 配置 Bot Webhook 回调地址（强校验 HTTPS + 防 SSRF 域名规则）。
/// 校验 Bot Token 热轮换（`@BotFather /revoke`）时新旧 Token 是否属于同一个 Telegram Bot ID，防止误贴其他 Bot Token 污染现有订阅者与规则。
pub fn validate_bot_token_rotation_identity(
    existing_tg_bot_id: i64,
    new_tg_bot_id: i64,
    existing_username: &str,
    new_username: &str,
) -> AppResult<()> {
    if existing_tg_bot_id > 0 && new_tg_bot_id > 0 && existing_tg_bot_id != new_tg_bot_id {
        let old_u = if existing_username.trim().is_empty() {
            format!("ID {existing_tg_bot_id}")
        } else {
            format!("@{} (ID {existing_tg_bot_id})", existing_username.trim())
        };
        let new_u = if new_username.trim().is_empty() {
            format!("ID {new_tg_bot_id}")
        } else {
            format!("@{} (ID {new_tg_bot_id})", new_username.trim())
        };
        return Err(AppError::bad_request(format!(
            "Token 归属不一致：当前托管记录为 {old_u}，但新 Token 属于 {new_u}；为防订阅者与规则错乱，请确认使用同一 Bot 的 /revoke 新 Token"
        )));
    }
    Ok(())
}

/// 为指定托管 Bot 构造本系统自托管 HTTPS Webhook 地址（严格强制 https:// 并校验防 SSRF）。
pub fn build_self_hosted_bot_webhook_url(base_origin: &str, bot_id: &str) -> AppResult<String> {
    let origin = base_origin.trim().trim_end_matches('/');
    if origin.is_empty() {
        return Err(AppError::bad_request(
            "请填写公网 HTTPS 面板访问域名（例如 https://panel.example.com）",
        ));
    }
    if !origin.to_ascii_lowercase().starts_with("https://") {
        return Err(AppError::bad_request(
            "Telegram Bot Webhook 必须使用 https:// 公网域名",
        ));
    }
    let clean_id = bot_id.trim();
    if clean_id.is_empty()
        || !clean_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(AppError::bad_request("无效的 Bot ID"));
    }
    let full = format!("{origin}/api/webhooks/telegram-bot/{clean_id}");
    validate_webhook_url(&full)?;
    Ok(full)
}

/// 生成 48 位密码学安全随机 Telegram Bot Webhook Secret Token（仅含 `[A-Za-z0-9_-]`，符合官方 1–256 位规范）。
pub fn generate_bot_webhook_secret() -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    let mut raw = [0u8; 48];
    rand::rng().fill(&mut raw);
    raw.iter()
        .map(|&b| ALPHABET[(b as usize) & 63] as char)
        .collect()
}

pub async fn set_bot_webhook_on_tg(
    settings: &AppSettings,
    token: &str,
    raw_url: &str,
    secret_token: Option<&str>,
    max_connections: Option<u32>,
    drop_pending_updates: bool,
) -> AppResult<()> {
    let url = raw_url.trim();
    if !url.to_ascii_lowercase().starts_with("https://") {
        return Err(AppError::bad_request(
            "Telegram Bot Webhook 地址必须使用 https:// 协议",
        ));
    }
    validate_webhook_url(url)?;
    let mut body = json!({
        "url": url,
        "drop_pending_updates": drop_pending_updates,
        "allowed_updates": ["message", "edited_message", "channel_post", "callback_query", "my_chat_member", "chat_join_request", "inline_query", "pre_checkout_query", "business_connection", "business_message"],
    });
    if let Some(mc) = max_connections {
        body["max_connections"] = json!(mc.clamp(1, 100));
    }
    if let Some(sec) = secret_token.map(str::trim).filter(|s| !s.is_empty()) {
        if sec.len() > 256
            || !sec
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(AppError::bad_request(
                "Webhook Secret Token 仅允许 1–256 位字母、数字、下划线或连字符",
            ));
        }
        body["secret_token"] = json!(sec);
    }
    call_bot_api(settings, token, "setWebhook", body, 20)
        .await
        .map_err(BotApiError::into_app_error)?;
    Ok(())
}

/// 清除 Bot Webhook（常用于切换回内置长轮询模式前释放占用）。
pub async fn delete_bot_webhook_on_tg(
    settings: &AppSettings,
    token: &str,
    drop_pending_updates: bool,
) -> AppResult<()> {
    call_bot_api(
        settings,
        token,
        "deleteWebhook",
        json!({ "drop_pending_updates": drop_pending_updates }),
        15,
    )
    .await
    .map_err(BotApiError::into_app_error)?;
    Ok(())
}

/// 通过 `getChat` 验证并解析已知的 `chat_id`（支持自动剥离 `#topic_id`）或 `@channelusername`，返回标准化 [`BotSubscriberRecord`]。
pub async fn fetch_bot_chat_info(
    settings: &AppSettings,
    token: &str,
    bot_id: &str,
    chat_target: &str,
) -> AppResult<BotSubscriberRecord> {
    let (chat_val, _, _) = resolve_bot_api_chat_target(chat_target)
        .map_err(|msg| AppError::bad_request(msg))?;
    let res = call_bot_api(settings, token, "getChat", json!({ "chat_id": chat_val }), 15)
        .await
        .map_err(BotApiError::into_app_error)?;
    let chat_id = res
        .get("id")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| AppError::bad_request("未能从 Telegram 解析到目标 Chat ID"))?;
    let chat_type = res
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("private")
        .to_string();
    let title = res
        .get("title")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| {
            let first = res.get("first_name").and_then(|v| v.as_str()).unwrap_or("");
            let last = res.get("last_name").and_then(|v| v.as_str()).unwrap_or("");
            format!("{first} {last}").trim().to_string()
        });
    let username = res
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let now = now_str();
    Ok(BotSubscriberRecord {
        bot_id: bot_id.to_string(),
        chat_id,
        chat_type,
        title: if title.is_empty() {
            format!("Chat {chat_id}")
        } else {
            title
        },
        username,
        last_text: String::new(),
        start_param: String::new(),
        blocked: false,
        first_seen_at: now.clone(),
        last_seen_at: now,
        ..Default::default()
    })
}

/// 通过指定 Bot 发送文字或配图消息（支持 HTML / Markdown、多行内联按钮、静音与禁用预览）。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_message(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    text: &str,
    parse_mode: &str,
    photo_url: Option<&str>,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_web_page_preview: bool,
    disable_notification: bool,
) -> Result<i64, BotApiError> {
    send_bot_message_protected(
        settings,
        token,
        chat_target,
        text,
        parse_mode,
        photo_url,
        inline_buttons,
        disable_web_page_preview,
        disable_notification,
        false,
    )
    .await
}

/// 通过指定 Bot 发送文字或配图消息，额外支持 `protect_content` 防转发/防保存保护。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_message_protected(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    text: &str,
    parse_mode: &str,
    photo_url: Option<&str>,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_web_page_preview: bool,
    disable_notification: bool,
    protect_content: bool,
) -> Result<i64, BotApiError> {
    let markup = build_inline_keyboard_markup(inline_buttons);
    send_bot_message_with_markup(
        settings,
        token,
        chat_target,
        text,
        parse_mode,
        photo_url,
        markup,
        disable_web_page_preview,
        disable_notification,
        protect_content,
    )
    .await
}

/// 解析 Bot 发送目标与可选的话题超级群子话题 ID（支持 `-1001987654321#42` 或 `@myforum#42` 语法）。
pub fn parse_bot_chat_target_and_thread(raw: &str) -> (String, Option<i64>) {
    let trimmed = raw.trim();
    if let Some((left, right)) = trimmed.rsplit_once('#') {
        let base = left.trim();
        let tid_str = right.trim();
        if !base.is_empty() {
            if let Ok(tid) = tid_str.parse::<i64>() {
                if tid > 0 {
                    return (base.to_string(), Some(tid));
                }
            }
        }
    }
    (trimmed.to_string(), None)
}

/// 将数字 `chat_id` 与可选的话题超级群 `message_thread_id` 组合为统一目标串（无话题时返回纯数字串）。
pub fn format_bot_chat_target_with_thread(chat_id: i64, thread_id: Option<i64>) -> String {
    match thread_id {
        Some(tid) if tid > 0 => format!("{chat_id}#{tid}"),
        _ => chat_id.to_string(),
    }
}

/// 仅当 Telegram `message` 明确标记为话题超级群子话题消息（`is_topic_message == true`）时提取正整数 `message_thread_id`。
pub fn extract_incoming_forum_thread_id(msg: &Value) -> Option<i64> {
    if msg.get("is_topic_message").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    msg.get("message_thread_id")
        .and_then(Value::as_i64)
        .filter(|&t| t > 0)
}

/// 决定 Bot 自动回复规则是否引用回复触发消息 ID（仅对开启 `reply_to_trigger` 且非按钮回调的正整数消息 ID 生效）。
pub fn resolve_rule_reply_to_message_id(
    rule_reply_to_trigger: bool,
    is_callback: bool,
    inbound_msg_id: i64,
) -> Option<i64> {
    if rule_reply_to_trigger && !is_callback && inbound_msg_id > 0 {
        Some(inbound_msg_id)
    } else {
        None
    }
}

/// 为 Telegram Bot API 发送体附加 `reply_parameters` 引用回复参数（仅对正整数消息 ID 生效，原消息若被删自动安全降级正常发出）。
pub fn apply_bot_reply_parameters(body: &mut Value, reply_to_message_id: Option<i64>) {
    if let Some(mid) = reply_to_message_id.filter(|&id| id > 0) {
        body["reply_parameters"] = json!({
            "message_id": mid,
            "allow_sending_without_reply": true,
        });
    }
}

/// 通过指定 Bot 发送文字或配图消息，并支持显式传入任意 Telegram `reply_markup`（内联键盘 / 常驻底部键盘 / 移除键盘）与话题群 `#topic_id`。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_message_with_markup(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    text: &str,
    parse_mode: &str,
    photo_url: Option<&str>,
    reply_markup: Option<Value>,
    disable_web_page_preview: bool,
    disable_notification: bool,
    protect_content: bool,
) -> Result<i64, BotApiError> {
    send_bot_message_with_markup_and_reply(
        settings,
        token,
        chat_target,
        text,
        parse_mode,
        photo_url,
        reply_markup,
        disable_web_page_preview,
        disable_notification,
        protect_content,
        None,
    )
    .await
}

/// 为 Telegram Bot API `sendPhoto` 请求体附加 `has_spoiler: true` 剧透模糊遮罩（仅在存在图片且开启时生效）。
pub fn apply_bot_photo_spoiler(body: &mut Value, has_photo: bool, has_spoiler: bool) {
    if has_photo && has_spoiler {
        body["has_spoiler"] = json!(true);
    }
}

/// 通过指定 Bot 发送文字或配图消息，支持任意 `reply_markup`、话题群 `#topic_id` 以及可选的引用回复原消息 ID（`reply_parameters`）。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_message_with_markup_and_reply(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    text: &str,
    parse_mode: &str,
    photo_url: Option<&str>,
    reply_markup: Option<Value>,
    disable_web_page_preview: bool,
    disable_notification: bool,
    protect_content: bool,
    reply_to_message_id: Option<i64>,
) -> Result<i64, BotApiError> {
    send_bot_message_full(
        settings,
        token,
        chat_target,
        text,
        parse_mode,
        photo_url,
        reply_markup,
        disable_web_page_preview,
        disable_notification,
        protect_content,
        reply_to_message_id,
        false,
    )
    .await
}

/// 通过指定 Bot 发送文字或配图消息的完整底层入口（支持 `reply_markup`、`#topic_id`、`reply_parameters` 与图片 `has_spoiler` 剧透遮罩）。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_message_full(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    text: &str,
    parse_mode: &str,
    photo_url: Option<&str>,
    reply_markup: Option<Value>,
    disable_web_page_preview: bool,
    disable_notification: bool,
    protect_content: bool,
    reply_to_message_id: Option<i64>,
    has_spoiler: bool,
) -> Result<i64, BotApiError> {
    send_bot_message_full_with_effect(
        settings,
        token,
        chat_target,
        text,
        parse_mode,
        photo_url,
        reply_markup,
        disable_web_page_preview,
        disable_notification,
        protect_content,
        reply_to_message_id,
        has_spoiler,
        None,
    )
    .await
}

/// 通过指定 Bot 发送文字或配图消息并附带可选 Telegram Bot API 7.4+ 私聊全屏动效（`message_effect_id`，群/频道自动忽略防止 400）。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_message_full_with_effect(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    text: &str,
    parse_mode: &str,
    photo_url: Option<&str>,
    reply_markup: Option<Value>,
    disable_web_page_preview: bool,
    disable_notification: bool,
    protect_content: bool,
    reply_to_message_id: Option<i64>,
    has_spoiler: bool,
    message_effect_id: Option<&str>,
) -> Result<i64, BotApiError> {
    send_bot_message_ext(
        settings,
        token,
        chat_target,
        text,
        parse_mode,
        photo_url,
        reply_markup,
        disable_web_page_preview,
        disable_notification,
        protect_content,
        reply_to_message_id,
        has_spoiler,
        message_effect_id,
        None,
    )
    .await
}

/// 判断 Bot API 报错是否属于富文本实体解析失败（如未闭合 HTML 标签、未转义 `<` 或残缺 Markdown），
/// 命中时自动剥离 `parse_mode` 降级为纯文本重试一次，防止整批订阅者广播或 AI 早报因单字符畸形全线投递失败。
pub(crate) fn is_bot_parse_entities_error(err: &BotApiError) -> bool {
    if err.code != 400 {
        return false;
    }
    let lower = err.description.to_ascii_lowercase();
    lower.contains("can't parse entities") || lower.contains("cant parse entities")
}

/// 通过指定 Bot 发送文字或配图消息的完整扩展入口：支持 `message_effect_id` 私聊全屏动效与 Telegram Business Bot API 7.2+ `business_connection_id` 商业号代回。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_message_ext(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    text: &str,
    parse_mode: &str,
    photo_url: Option<&str>,
    reply_markup: Option<Value>,
    disable_web_page_preview: bool,
    disable_notification: bool,
    protect_content: bool,
    reply_to_message_id: Option<i64>,
    has_spoiler: bool,
    message_effect_id: Option<&str>,
    business_connection_id: Option<&str>,
) -> Result<i64, BotApiError> {
    let (chat_id_val, _, thread_id) =
        resolve_bot_api_chat_target(chat_target).map_err(|description| BotApiError {
            code: 400,
            description,
            retry_after: None,
        migrate_to_chat_id: None,
        })?;
    let pm_opt = normalize_bot_api_parse_mode(parse_mode);
    let photo = photo_url.map(str::trim).filter(|s| !s.is_empty());
    let bcid_clean = business_connection_id
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (method, mut body) = if let Some(purl) = photo {
        let mut b = json!({
            "chat_id": chat_id_val,
            "photo": purl,
            "disable_notification": disable_notification,
            "protect_content": protect_content,
        });
        if !text.trim().is_empty() {
            b["caption"] = json!(text);
        }
        ("sendPhoto", b)
    } else {
        let b = json!({
            "chat_id": chat_id_val,
            "text": text,
            "disable_web_page_preview": disable_web_page_preview,
            "disable_notification": disable_notification,
            "protect_content": protect_content,
        });
        ("sendMessage", b)
    };
    if let Some(bcid) = bcid_clean {
        body["business_connection_id"] = json!(bcid);
    }
    if let Some(tid) = thread_id {
        body["message_thread_id"] = json!(tid);
    }
    if let Some(pm) = pm_opt {
        body["parse_mode"] = json!(pm);
    }
    if let Some(rm) = reply_markup {
        body["reply_markup"] = rm;
    }
    // Telegram Business 商业号代回不支持 message_effect_id，仅普通私聊附加动效防止 HTTP 400
    if bcid_clean.is_none() {
        if let Some(eid) = resolve_private_message_effect_id(chat_target, message_effect_id) {
            body["message_effect_id"] = json!(eid);
        }
    }
    apply_bot_photo_spoiler(&mut body, photo.is_some(), has_spoiler);
    apply_bot_reply_parameters(&mut body, reply_to_message_id);
    let res = match call_bot_api(settings, token, method, body.clone(), 20).await {
        Ok(v) => v,
        Err(err) if pm_opt.is_some() && is_bot_parse_entities_error(&err) => {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("parse_mode");
            }
            call_bot_api(settings, token, method, body, 20).await?
        }
        Err(err) => return Err(err),
    };
    Ok(res.get("message_id").and_then(|v| v.as_i64()).unwrap_or(0))
}

/// 原位编辑 Bot 已发出的回调菜单消息（先试 `editMessageText`，遇媒体配文自动回退 `editMessageCaption`；无按钮时显式清空旧内联键盘）。
async fn edit_bot_callback_message_in_place(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    message_id: i64,
    text: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
) -> Result<i64, BotApiError> {
    let clean_text = text.trim();
    let markup = build_inline_keyboard_markup(inline_buttons)
        .unwrap_or_else(|| json!({ "inline_keyboard": [] }));
    let mut body = json!({
        "chat_id": chat_id,
        "message_id": message_id,
        "text": clean_text,
        "reply_markup": markup.clone(),
    });
    let pm_opt = normalize_bot_api_parse_mode(parse_mode);
    if let Some(pm) = pm_opt {
        body["parse_mode"] = json!(pm);
    }
    let first_res = match call_bot_api(settings, token, "editMessageText", body.clone(), 15).await {
        Err(err) if pm_opt.is_some() && is_bot_parse_entities_error(&err) => {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("parse_mode");
            }
            call_bot_api(settings, token, "editMessageText", body, 15).await
        }
        other => other,
    };
    match first_res {
        Ok(_) => Ok(message_id),
        Err(err) if err.description.to_lowercase().contains("message is not modified") => {
            Ok(message_id)
        }
        Err(err) if is_bot_edit_text_media_fallback_error(&err.description) => {
            if clean_text.encode_utf16().count() > 1024 {
                return Err(err);
            }
            let mut cap_body = build_bot_edit_caption_payload(
                json!(chat_id),
                message_id,
                clean_text,
                parse_mode,
                Some(inline_buttons),
            );
            cap_body["reply_markup"] = markup;
            let cap_res = match call_bot_api(settings, token, "editMessageCaption", cap_body.clone(), 15).await {
                Err(ce) if pm_opt.is_some() && is_bot_parse_entities_error(&ce) => {
                    if let Some(obj) = cap_body.as_object_mut() {
                        obj.remove("parse_mode");
                    }
                    call_bot_api(settings, token, "editMessageCaption", cap_body, 15).await
                }
                other => other,
            };
            match cap_res {
                Ok(_) => Ok(message_id),
                Err(cap_err)
                    if cap_err
                        .description
                        .to_lowercase()
                        .contains("message is not modified") =>
                {
                    Ok(message_id)
                }
                Err(cap_err) => Err(cap_err),
            }
        }
        Err(err) => Err(err),
    }
}

/// 静默置顶 Bot 刚发出的群组/频道消息（`pinChatMessage`，自动剥离 `#topic_id`，无管理权限时由调用方容错忽略）。
pub async fn pin_bot_chat_message(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    message_id: i64,
) -> Result<(), BotApiError> {
    if message_id <= 0 {
        return Ok(());
    }
    let (chat_id_val, _, _) =
        resolve_bot_api_chat_target(chat_target).map_err(|description| BotApiError {
            code: 400,
            description,
            retry_after: None,
        migrate_to_chat_id: None,
        })?;
    let _ = call_bot_api(
        settings,
        token,
        "pinChatMessage",
        json!({
            "chat_id": chat_id_val,
            "message_id": message_id,
            "disable_notification": true,
        }),
        12,
    )
    .await?;
    Ok(())
}

/// Telegram Bot 聊天输入框左下角菜单按钮配置（`getChatMenuButton` / `setChatMenuButton`，支持 Mini App / WebApp）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotMenuButtonConfig {
    /// `"default"` | `"commands"` | `"web_app"`
    pub kind: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub web_app_url: String,
}

/// 校验并构造 `setChatMenuButton` 所需的官方 JSON（`web_app` 强制要求 HTTPS 并经过 SSRF 校验）。
pub fn build_chat_menu_button_payload(cfg: &BotMenuButtonConfig) -> AppResult<Value> {
    match cfg.kind.trim().to_ascii_lowercase().as_str() {
        "default" => Ok(json!({ "menu_button": { "type": "default" } })),
        "commands" => Ok(json!({ "menu_button": { "type": "commands" } })),
        "web_app" => {
            let text = cfg.text.trim();
            if text.is_empty() || text.chars().count() > 64 {
                return Err(AppError::bad_request("Mini App 按钮文字需为 1–64 个字符"));
            }
            let url = cfg.web_app_url.trim();
            if !url.to_ascii_lowercase().starts_with("https://") {
                return Err(AppError::bad_request(
                    "Telegram Mini App (WebApp) 地址必须使用 https:// 协议",
                ));
            }
            validate_webhook_url(url)?;
            Ok(json!({
                "menu_button": {
                    "type": "web_app",
                    "text": text,
                    "web_app": { "url": url }
                }
            }))
        }
        _ => Err(AppError::bad_request(
            "菜单按钮类型仅支持 default / commands / web_app",
        )),
    }
}

/// 读取 Bot 当前的聊天菜单按钮配置（`getChatMenuButton`）。
pub async fn fetch_bot_menu_button(
    settings: &AppSettings,
    token: &str,
) -> AppResult<BotMenuButtonConfig> {
    let res = call_bot_api(settings, token, "getChatMenuButton", json!({}), 12)
        .await
        .map_err(BotApiError::into_app_error)?;
    let kind = res
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("default")
        .to_string();
    let text = res
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let web_app_url = res
        .get("web_app")
        .and_then(|w| w.get("url"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok(BotMenuButtonConfig {
        kind,
        text,
        web_app_url,
    })
}

/// 设置 Bot 聊天左下角菜单按钮（支持绑定 Telegram Mini App / WebApp 或恢复 `/` 命令菜单）。
pub async fn set_bot_menu_button_on_tg(
    settings: &AppSettings,
    token: &str,
    cfg: &BotMenuButtonConfig,
) -> AppResult<()> {
    let payload = build_chat_menu_button_payload(cfg)?;
    call_bot_api(settings, token, "setChatMenuButton", payload, 15)
        .await
        .map_err(BotApiError::into_app_error)?;
    Ok(())
}

/// 构造符合 RFC 2046 的 `multipart/form-data` 请求体用于直接上传本地图片至 Telegram Bot API `sendPhoto`（零额外依赖）。
#[allow(clippy::too_many_arguments, dead_code)]
pub fn build_multipart_send_photo_body(
    boundary: &str,
    chat_target: &str,
    caption: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    filename: &str,
    content_type: &str,
    photo_bytes: &[u8],
) -> Vec<u8> {
    build_multipart_send_photo_body_protected(
        boundary,
        chat_target,
        caption,
        parse_mode,
        inline_buttons,
        disable_notification,
        false,
        filename,
        content_type,
        photo_bytes,
    )
}

/// 构造符合 RFC 2046 的 `sendPhoto` multipart 请求体（额外支持 `protect_content` 防转发保护）。
#[allow(clippy::too_many_arguments)]
pub fn build_multipart_send_photo_body_protected(
    boundary: &str,
    chat_target: &str,
    caption: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    protect_content: bool,
    filename: &str,
    content_type: &str,
    photo_bytes: &[u8],
) -> Vec<u8> {
    build_multipart_send_photo_body_ext(
        boundary,
        chat_target,
        caption,
        parse_mode,
        inline_buttons,
        disable_notification,
        protect_content,
        false,
        filename,
        content_type,
        photo_bytes,
    )
}

/// 构造 Telegram Bot API `sendPhoto` 的 `multipart/form-data` 请求体（支持 `protect_content` 防转发与 `has_spoiler` 图片剧透遮罩）。
#[allow(clippy::too_many_arguments)]
pub fn build_multipart_send_photo_body_ext(
    boundary: &str,
    chat_target: &str,
    caption: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    protect_content: bool,
    has_spoiler: bool,
    filename: &str,
    content_type: &str,
    photo_bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(photo_bytes.len() + 1024);
    let mut push_field = |name: &str, val: &str| {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    };
    let (clean_target, thread_id) = parse_bot_chat_target_and_thread(chat_target);
    let chat_str = if clean_target.parse::<i64>().is_ok() || clean_target.starts_with('@') {
        clean_target
    } else {
        format!("@{clean_target}")
    };
    push_field("chat_id", &chat_str);
    if let Some(tid) = thread_id {
        push_field("message_thread_id", &tid.to_string());
    }
    if !caption.trim().is_empty() {
        push_field("caption", caption);
    }
    if let Some(pm) = normalize_bot_api_parse_mode(parse_mode) {
        push_field("parse_mode", pm);
    }
    if disable_notification {
        push_field("disable_notification", "true");
    }
    if protect_content {
        push_field("protect_content", "true");
    }
    if has_spoiler {
        push_field("has_spoiler", "true");
    }
    if let Some(rm) = build_inline_keyboard_markup(inline_buttons) {
        if let Ok(s) = serde_json::to_string(&rm) {
            push_field("reply_markup", &s);
        }
    }
    let safe_name: String = filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(64)
        .collect();
    let final_name = if safe_name.is_empty() {
        "photo.jpg".to_string()
    } else {
        safe_name
    };
    let ct = if content_type.trim().is_empty() || content_type.chars().any(|c| c.is_control()) {
        "image/jpeg"
    } else {
        content_type.trim()
    };
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"photo\"; filename=\"{final_name}\"\r\nContent-Type: {ct}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(photo_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// 直接通过 multipart 上传图片并调用 `sendPhoto`（支持 `protect_content` 防转发保护）。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_photo_bytes_protected(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    caption: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    protect_content: bool,
    filename: &str,
    content_type: &str,
    photo_bytes: &[u8],
) -> Result<(i64, Option<String>), BotApiError> {
    send_bot_photo_bytes_ext(
        settings,
        token,
        chat_target,
        caption,
        parse_mode,
        inline_buttons,
        disable_notification,
        protect_content,
        false,
        filename,
        content_type,
        photo_bytes,
    )
    .await
}

/// 直接通过 multipart 上传本地图片并调用 Bot API `sendPhoto`（支持 `protect_content` 防转发与 `has_spoiler` 图片剧透遮罩）。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_photo_bytes_ext(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    caption: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    protect_content: bool,
    has_spoiler: bool,
    filename: &str,
    content_type: &str,
    photo_bytes: &[u8],
) -> Result<(i64, Option<String>), BotApiError> {
    let clean_token = token.trim();
    if let Err(e) = validate_telegram_bot_token(clean_token) {
        return Err(BotApiError {
            code: 400,
            description: e.to_string(),
            retry_after: None,
        migrate_to_chat_id: None,
        });
    }
    resolve_bot_api_chat_target(chat_target).map_err(|description| BotApiError {
        code: 400,
        description,
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let client = build_telegram_bot_client(settings).map_err(|e| BotApiError {
        code: 500,
        description: e.to_string(),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let boundary = format!("----TgHubBotBoundary{}", uuid::Uuid::new_v4().simple());
    let body = build_multipart_send_photo_body_ext(
        &boundary,
        chat_target,
        caption,
        parse_mode,
        inline_buttons,
        disable_notification,
        protect_content,
        has_spoiler,
        filename,
        content_type,
        photo_bytes,
    );
    let url = format!("https://api.telegram.org/bot{clean_token}/sendPhoto");
    let resp = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send(),
    )
    .await
    .map_err(|_| BotApiError {
        code: 408,
        description: "上传本地图片并推送超时".to_string(),
        retry_after: None,
        migrate_to_chat_id: None,
    })?
    .map_err(|e| BotApiError {
        code: 502,
        description: format!("网络请求失败: {}", format_bot_reqwest_error(e)),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let status = resp.status().as_u16();
    let bytes =
        read_bot_api_response_bytes(resp, 4 * 1024 * 1024, 15, "读取上传响应超时").await?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| BotApiError {
        code: status,
        description: format!("Bot API 返回非 JSON 响应 (HTTP {status})"),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    if v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
        let result = v.get("result").cloned().unwrap_or(Value::Null);
        let msg_id = result
            .get("message_id")
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let file_id = result
            .get("photo")
            .and_then(|arr| arr.as_array())
            .and_then(|arr| arr.last())
            .and_then(|p| p.get("file_id"))
            .and_then(|s| s.as_str())
            .map(String::from);
        Ok((msg_id, file_id))
    } else {
        Err(parse_bot_api_error_from_json(&v, status))
    }
}

/// 复用已上传到 Telegram 服务器的图片 `file_id` 发送 `sendPhoto`（完整保留 `protect_content` 与 `has_spoiler`）。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_photo_file_id(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    file_id: &str,
    caption: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    protect_content: bool,
    has_spoiler: bool,
) -> Result<i64, BotApiError> {
    let markup = build_inline_keyboard_markup(inline_buttons);
    send_bot_message_full(
        settings,
        token,
        chat_target,
        caption,
        parse_mode,
        Some(file_id),
        markup,
        false,
        disable_notification,
        protect_content,
        None,
        has_spoiler,
    )
    .await
}

/// 构造符合 RFC 2046 的 `multipart/form-data` 请求体用于直接上传本地 PDF / 视频 / 压缩包等文件至 Telegram Bot API `sendDocument`。
#[allow(clippy::too_many_arguments)]
pub fn build_multipart_send_document_body(
    boundary: &str,
    chat_target: &str,
    caption: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    protect_content: bool,
    filename: &str,
    content_type: &str,
    doc_bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(doc_bytes.len() + 1024);
    let mut push_field = |name: &str, val: &str| {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    };
    let (clean_target, thread_id) = parse_bot_chat_target_and_thread(chat_target);
    let chat_str = if clean_target.parse::<i64>().is_ok() || clean_target.starts_with('@') {
        clean_target
    } else {
        format!("@{clean_target}")
    };
    push_field("chat_id", &chat_str);
    if let Some(tid) = thread_id {
        push_field("message_thread_id", &tid.to_string());
    }
    if !caption.trim().is_empty() {
        push_field("caption", caption);
    }
    if let Some(pm) = normalize_bot_api_parse_mode(parse_mode) {
        push_field("parse_mode", pm);
    }
    if disable_notification {
        push_field("disable_notification", "true");
    }
    if protect_content {
        push_field("protect_content", "true");
    }
    if let Some(rm) = build_inline_keyboard_markup(inline_buttons) {
        if let Ok(s) = serde_json::to_string(&rm) {
            push_field("reply_markup", &s);
        }
    }
    let safe_name: String = filename
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\\' | '/' | '\r' | '\n'))
        .take(96)
        .collect();
    let final_name = if safe_name.trim().is_empty() {
        "attachment.bin".to_string()
    } else {
        safe_name.trim().to_string()
    };
    let ct = if content_type.trim().is_empty() || content_type.chars().any(|c| c.is_control()) {
        "application/octet-stream"
    } else {
        content_type.trim()
    };
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"document\"; filename=\"{final_name}\"\r\nContent-Type: {ct}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(doc_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// 直接通过 multipart 上传本地 PDF / 视频 / 文件附件并调用 `sendDocument`，返回 `(message_id, 可复用 file_id)`。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_document_bytes(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    caption: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    protect_content: bool,
    filename: &str,
    content_type: &str,
    doc_bytes: &[u8],
) -> Result<(i64, Option<String>), BotApiError> {
    let clean_token = token.trim();
    if let Err(e) = validate_telegram_bot_token(clean_token) {
        return Err(BotApiError {
            code: 400,
            description: e.to_string(),
            retry_after: None,
        migrate_to_chat_id: None,
        });
    }
    resolve_bot_api_chat_target(chat_target).map_err(|description| BotApiError {
        code: 400,
        description,
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let client = build_telegram_bot_client(settings).map_err(|e| BotApiError {
        code: 500,
        description: e.to_string(),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let boundary = format!("----TgHubBotDoc{}", uuid::Uuid::new_v4().simple());
    let body = build_multipart_send_document_body(
        &boundary,
        chat_target,
        caption,
        parse_mode,
        inline_buttons,
        disable_notification,
        protect_content,
        filename,
        content_type,
        doc_bytes,
    );
    let url = format!("https://api.telegram.org/bot{clean_token}/sendDocument");
    let resp = tokio::time::timeout(
        Duration::from_secs(60),
        client
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send(),
    )
    .await
    .map_err(|_| BotApiError {
        code: 408,
        description: "上传本地文件附件超时 (60s)".to_string(),
        retry_after: None,
        migrate_to_chat_id: None,
    })?
    .map_err(|e| BotApiError {
        code: 502,
        description: format!("网络请求失败: {}", format_bot_reqwest_error(e)),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let status = resp.status().as_u16();
    let bytes =
        read_bot_api_response_bytes(resp, 4 * 1024 * 1024, 15, "读取上传响应超时").await?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| BotApiError {
        code: status,
        description: format!("Bot API 返回非 JSON 响应 (HTTP {status})"),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    if v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
        let result = v.get("result").cloned().unwrap_or(Value::Null);
        let msg_id = result
            .get("message_id")
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let file_id = result
            .get("document")
            .and_then(|d| d.get("file_id"))
            .and_then(|s| s.as_str())
            .or_else(|| {
                result
                    .get("video")
                    .and_then(|d| d.get("file_id"))
                    .and_then(|s| s.as_str())
            })
            .or_else(|| {
                result
                    .get("audio")
                    .and_then(|d| d.get("file_id"))
                    .and_then(|s| s.as_str())
            })
            .map(String::from);
        Ok((msg_id, file_id))
    } else {
        Err(parse_bot_api_error_from_json(&v, status))
    }
}

/// 复用 Telegram 已上传文档的 `file_id` 极速推送给后续广播目标（零重复带宽消耗）。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_document_file_id(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    file_id: &str,
    caption: &str,
    parse_mode: &str,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    protect_content: bool,
) -> Result<i64, BotApiError> {
    let (chat_id_val, _, thread_id) =
        resolve_bot_api_chat_target(chat_target).map_err(|description| BotApiError {
            code: 400,
            description,
            retry_after: None,
        migrate_to_chat_id: None,
        })?;
    let mut body = json!({
        "chat_id": chat_id_val,
        "document": file_id,
        "disable_notification": disable_notification,
        "protect_content": protect_content,
    });
    if let Some(tid) = thread_id {
        body["message_thread_id"] = json!(tid);
    }
    if !caption.trim().is_empty() {
        body["caption"] = json!(caption);
    }
    if let Some(pm) = normalize_bot_api_parse_mode(parse_mode) {
        body["parse_mode"] = json!(pm);
    }
    if let Some(rm) = build_inline_keyboard_markup(inline_buttons) {
        body["reply_markup"] = rm;
    }
    let res = call_bot_api(settings, token, "sendDocument", body, 20).await?;
    Ok(res.get("message_id").and_then(|v| v.as_i64()).unwrap_or(0))
}

/// Telegram Bot 原生投票 / 测验配置（对应官方 Bot API `sendPoll`）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BotPollConfig {
    pub question: String,
    pub options: Vec<String>,
    #[serde(default = "default_bot_poll_anon")]
    pub is_anonymous: bool,
    /// `"regular"` | `"quiz"`
    #[serde(default = "default_bot_poll_type")]
    pub poll_type: String,
    #[serde(default)]
    pub allows_multiple_answers: bool,
    #[serde(default)]
    pub correct_option_id: Option<usize>,
    #[serde(default)]
    pub explanation: String,
    #[serde(default)]
    pub disable_notification: bool,
    #[serde(default)]
    pub protect_content: bool,
}

fn default_bot_poll_anon() -> bool {
    true
}

fn default_bot_poll_type() -> String {
    "regular".to_string()
}

/// 校验并构造官方 Telegram Bot API `sendPoll` 请求体（使用 Bot API 7.3+ 标准 `InputPollOption` 对象）。
pub fn validate_and_build_bot_poll_payload(
    chat_target: &str,
    cfg: &BotPollConfig,
) -> AppResult<Value> {
    let (chat_id_val, _, thread_id) =
        resolve_bot_api_chat_target(chat_target).map_err(AppError::bad_request)?;
    let question = cfg.question.trim();
    let q_units = question.encode_utf16().count();
    if q_units == 0 || q_units > 300 {
        return Err(AppError::bad_request(
            "投票问题需为 1–300 个 UTF-16 字符单位（部分表情占 2 单位）",
        ));
    }
    let clean_opts: Vec<String> = cfg
        .options
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if clean_opts.len() < 2 || clean_opts.len() > 10 {
        return Err(AppError::bad_request("投票选项数量必须为 2–10 项"));
    }
    let mut seen_opts = std::collections::HashSet::new();
    for (idx, opt) in clean_opts.iter().enumerate() {
        if opt.encode_utf16().count() > 100 {
            return Err(AppError::bad_request(format!(
                "第 {} 个投票选项超过 Telegram 100 个 UTF-16 字符单位上限",
                idx + 1
            )));
        }
        if !seen_opts.insert(opt.to_lowercase()) {
            return Err(AppError::bad_request(format!(
                "投票选项存在重复内容：「{opt}」"
            )));
        }
    }
    let ptype = match cfg.poll_type.trim().to_ascii_lowercase().as_str() {
        "" | "regular" => "regular",
        "quiz" => "quiz",
        _ => return Err(AppError::bad_request("投票类型仅支持 regular（普通投票）或 quiz（有奖测验）")),
    };
    let explanation = cfg.explanation.trim();
    if explanation.encode_utf16().count() > 200 {
        return Err(AppError::bad_request(
            "测验答案解析不能超过 200 个 UTF-16 字符单位",
        ));
    }

    let option_objs: Vec<Value> = clean_opts.iter().map(|t| json!({ "text": t })).collect();
    let mut body = json!({
        "chat_id": chat_id_val,
        "question": question,
        "options": option_objs,
        "is_anonymous": cfg.is_anonymous,
        "type": ptype,
        "disable_notification": cfg.disable_notification,
        "protect_content": cfg.protect_content,
    });
    if let Some(tid) = thread_id {
        body["message_thread_id"] = json!(tid);
    }
    if ptype == "quiz" {
        let correct = cfg.correct_option_id.ok_or_else(|| {
            AppError::bad_request("测验模式（quiz）必须指定正确答案选项索引")
        })?;
        if correct >= clean_opts.len() {
            return Err(AppError::bad_request("正确答案索引超出投票选项范围"));
        }
        body["correct_option_id"] = json!(correct);
        if !explanation.is_empty() {
            body["explanation"] = json!(explanation);
        }
    } else if cfg.allows_multiple_answers {
        body["allows_multiple_answers"] = json!(true);
    }
    Ok(body)
}

/// 通过指定 Bot 发送原生投票 / 测验消息（`sendPoll`），返回 `message_id`。
pub async fn send_bot_poll(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    cfg: &BotPollConfig,
) -> Result<i64, BotApiError> {
    let payload = validate_and_build_bot_poll_payload(chat_target, cfg).map_err(|e| BotApiError {
        code: 400,
        description: e.to_string(),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let res = call_bot_api(settings, token, "sendPoll", payload, 20).await?;
    Ok(res.get("message_id").and_then(|v| v.as_i64()).unwrap_or(0))
}

/// Bot 在指定群组/频道内的实时管理员权限快照（通过官方 `getChatMember` 查询）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct BotChatRightsSnapshot {
    /// `"creator"` | `"administrator"` | `"member"` | `"restricted"` | `"left"` | `"kicked"`
    pub status: String,
    pub is_admin: bool,
    pub can_delete_messages: bool,
    pub can_restrict_members: bool,
    pub can_pin_messages: bool,
    pub can_invite_users: bool,
    pub can_post_messages: bool,
    pub can_manage_chat: bool,
}

/// 纯函数：从 Telegram Bot API `getChatMember` 返回 JSON 中解析 Bot 在群/频道内的真实管理权限。
pub fn parse_bot_chat_rights_value(val: &Value) -> BotChatRightsSnapshot {
    let status = val
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("member")
        .trim()
        .to_ascii_lowercase();
    if status == "creator" {
        return BotChatRightsSnapshot {
            status,
            is_admin: true,
            can_delete_messages: true,
            can_restrict_members: true,
            can_pin_messages: true,
            can_invite_users: true,
            can_post_messages: true,
            can_manage_chat: true,
        };
    }
    let is_admin = status == "administrator";
    if !is_admin {
        return BotChatRightsSnapshot {
            status,
            ..Default::default()
        };
    }
    let flag = |k: &str| val.get(k).and_then(Value::as_bool).unwrap_or(false);
    BotChatRightsSnapshot {
        status,
        is_admin: true,
        can_delete_messages: flag("can_delete_messages"),
        can_restrict_members: flag("can_restrict_members"),
        can_pin_messages: flag("can_pin_messages"),
        can_invite_users: flag("can_invite_users"),
        can_post_messages: flag("can_post_messages"),
        can_manage_chat: flag("can_manage_chat"),
    }
}

/// Bot 群组/频道管理动作返回体。
#[derive(Debug, Clone, Default, Serialize)]
pub struct BotChatActionOutcome {
    pub action: String,
    pub chat_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invite_link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_price: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_period: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forum_topic_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forum_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscriber: Option<BotSubscriberRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rights: Option<BotChatRightsSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admins: Option<Vec<BotChatAdminItem>>,
    pub message: String,
}

/// 群组/频道单个管理员安全审计条目（来自官方 `getChatAdministrators`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotChatAdminItem {
    pub user_id: i64,
    pub name: String,
    pub username: String,
    pub is_bot: bool,
    /// `"creator"` | `"administrator"`
    pub status: String,
    pub custom_title: String,
    pub is_anonymous: bool,
    pub can_promote_members: bool,
    pub can_delete_messages: bool,
    pub can_restrict_members: bool,
    pub can_change_info: bool,
    pub can_invite_users: bool,
    pub can_post_messages: bool,
    pub can_pin_messages: bool,
}

/// 解析官方 Telegram Bot API `getChatAdministrators` 返回数组，并按「群主 → 真人管理员 → Bot 管理员」排序。
pub fn parse_bot_chat_administrators(val: &Value) -> Vec<BotChatAdminItem> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("administrator")
            .to_string();
        let is_creator = status == "creator";
        let Some(user) = item.get("user") else {
            continue;
        };
        let user_id = user.get("id").and_then(Value::as_i64).unwrap_or(0);
        if user_id <= 0 {
            continue;
        }
        let first = user.get("first_name").and_then(Value::as_str).unwrap_or("").trim();
        let last = user.get("last_name").and_then(Value::as_str).unwrap_or("").trim();
        let name = format!("{first} {last}").trim().to_string();
        let username = user
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let is_bot = user.get("is_bot").and_then(Value::as_bool).unwrap_or(false);
        let custom_title = item
            .get("custom_title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let is_anonymous = item
            .get("is_anonymous")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let flag = |k: &str| {
            is_creator || item.get(k).and_then(Value::as_bool).unwrap_or(false)
        };
        out.push(BotChatAdminItem {
            user_id,
            name: if name.is_empty() {
                if username.is_empty() {
                    format!("User {user_id}")
                } else {
                    format!("@{username}")
                }
            } else {
                name
            },
            username,
            is_bot,
            status,
            custom_title,
            is_anonymous,
            can_promote_members: flag("can_promote_members"),
            can_delete_messages: flag("can_delete_messages"),
            can_restrict_members: flag("can_restrict_members"),
            can_change_info: flag("can_change_info"),
            can_invite_users: flag("can_invite_users"),
            can_post_messages: flag("can_post_messages"),
            can_pin_messages: flag("can_pin_messages"),
        });
    }
    out.sort_by(|a, b| {
        let rank = |x: &BotChatAdminItem| -> u8 {
            if x.status == "creator" {
                0
            } else if !x.is_bot {
                1
            } else {
                2
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

/// 调用官方 `getChatAdministrators` 查询目标群组/频道全部管理员花名册与关键高危权限位。
pub async fn fetch_bot_chat_administrators(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
) -> AppResult<BotChatActionOutcome> {
    if chat_id >= 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request(
            "查询管理员花名册仅支持群组/频道（需负数 Chat ID）",
        ));
    }
    let res = call_bot_api(
        settings,
        token,
        "getChatAdministrators",
        json!({ "chat_id": chat_id }),
        15,
    )
    .await
    .map_err(BotApiError::into_app_error)?;
    let admins = parse_bot_chat_administrators(&res);
    let bots_cnt = admins.iter().filter(|a| a.is_bot).count();
    let humans_cnt = admins.len().saturating_sub(bots_cnt);
    Ok(BotChatActionOutcome {
        action: "list_admins".to_string(),
        chat_id,
        message: format!(
            "共查到 {} 名管理员（真人 {humans_cnt} 名 / Bot {bots_cnt} 个）",
            admins.len()
        ),
        admins: Some(admins),
        ..Default::default()
    })
}

/// Telegram Bot API 官方 Stars 包月付费订阅频道周期（固定 30 天 = 2,592,000 秒）。
pub const BOT_STARS_SUBSCRIPTION_PERIOD_SECS: u64 = 2_592_000;

/// Bot 在被管理员拉入群组或频道时的默认推荐管理员权限（`getMyDefaultAdministratorRights` / `setMyDefaultAdministratorRights`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDefaultAdminRights {
    #[serde(default)]
    pub for_channels: bool,
    #[serde(default)]
    pub is_anonymous: bool,
    #[serde(default)]
    pub can_manage_chat: bool,
    #[serde(default)]
    pub can_delete_messages: bool,
    #[serde(default)]
    pub can_manage_video_chats: bool,
    #[serde(default)]
    pub can_restrict_members: bool,
    #[serde(default)]
    pub can_promote_members: bool,
    #[serde(default)]
    pub can_change_info: bool,
    #[serde(default)]
    pub can_invite_users: bool,
    #[serde(default)]
    pub can_post_messages: bool,
    #[serde(default)]
    pub can_edit_messages: bool,
    #[serde(default)]
    pub can_pin_messages: bool,
    #[serde(default)]
    pub can_manage_topics: bool,
}

/// 解析 Telegram Bot API `ChatAdministratorRights` JSON 为强类型权限配置。
pub fn parse_bot_default_admin_rights(v: &Value, for_channels: bool) -> BotDefaultAdminRights {
    let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    BotDefaultAdminRights {
        for_channels,
        is_anonymous: flag("is_anonymous"),
        can_manage_chat: flag("can_manage_chat"),
        can_delete_messages: flag("can_delete_messages"),
        can_manage_video_chats: flag("can_manage_video_chats"),
        can_restrict_members: flag("can_restrict_members"),
        can_promote_members: flag("can_promote_members"),
        can_change_info: flag("can_change_info"),
        can_invite_users: flag("can_invite_users"),
        can_post_messages: flag("can_post_messages"),
        can_edit_messages: flag("can_edit_messages"),
        can_pin_messages: flag("can_pin_messages"),
        can_manage_topics: flag("can_manage_topics"),
    }
}

/// 构造 Telegram Bot API `setMyDefaultAdministratorRights` 请求体。
pub fn build_bot_default_admin_rights_payload(cfg: &BotDefaultAdminRights) -> Value {
    let mut rights = json!({
        "is_anonymous": cfg.is_anonymous,
        "can_manage_chat": cfg.can_manage_chat,
        "can_delete_messages": cfg.can_delete_messages,
        "can_manage_video_chats": cfg.can_manage_video_chats,
        "can_restrict_members": cfg.can_restrict_members,
        "can_promote_members": cfg.can_promote_members,
        "can_change_info": cfg.can_change_info,
        "can_invite_users": cfg.can_invite_users,
    });
    if cfg.for_channels {
        rights["can_post_messages"] = json!(cfg.can_post_messages);
        rights["can_edit_messages"] = json!(cfg.can_edit_messages);
    } else {
        rights["can_pin_messages"] = json!(cfg.can_pin_messages);
        rights["can_manage_topics"] = json!(cfg.can_manage_topics);
    }
    json!({
        "rights": rights,
        "for_channels": cfg.for_channels,
    })
}

/// 读取 Bot 当前在群组或频道上的默认推荐管理员权限（`getMyDefaultAdministratorRights`）。
pub async fn fetch_bot_default_admin_rights(
    settings: &AppSettings,
    token: &str,
    for_channels: bool,
) -> AppResult<BotDefaultAdminRights> {
    let res = call_bot_api(
        settings,
        token,
        "getMyDefaultAdministratorRights",
        json!({ "for_channels": for_channels }),
        12,
    )
    .await
    .map_err(BotApiError::into_app_error)?;
    Ok(parse_bot_default_admin_rights(&res, for_channels))
}

/// 在线同步设置 Bot 被添加进群组或频道时的默认推荐管理员权限（`setMyDefaultAdministratorRights`）。
pub async fn set_bot_default_admin_rights_on_tg(
    settings: &AppSettings,
    token: &str,
    cfg: &BotDefaultAdminRights,
) -> AppResult<BotDefaultAdminRights> {
    let body = build_bot_default_admin_rights_payload(cfg);
    call_bot_api(settings, token, "setMyDefaultAdministratorRights", body, 15)
        .await
        .map_err(BotApiError::into_app_error)?;
    Ok(cfg.clone())
}

/// 校验作废群组/频道泄露邀请链接参数（`revokeChatInviteLink`）。
pub fn validate_bot_revoke_invite_link(chat_id: i64, raw_link: &str) -> AppResult<String> {
    if chat_id >= 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request(
            "作废邀请链接仅支持群组或频道（负数 Chat ID）",
        ));
    }
    let trimmed = raw_link.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 256
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(AppError::bad_request(
            "请粘贴有效的 Telegram 邀请链接（如 https://t.me/+...）",
        ));
    }
    let trimmed_lower = trimmed.to_ascii_lowercase();
    let normalized = if trimmed_lower.starts_with("t.me/")
        || trimmed_lower.starts_with("telegram.me/")
    {
        format!("https://{trimmed}")
    } else {
        trimmed.to_string()
    };
    let lower = normalized.to_ascii_lowercase();
    if !(lower.starts_with("https://t.me/") || lower.starts_with("https://telegram.me/")) {
        return Err(AppError::bad_request(
            "邀请链接必须以 https://t.me/ 或 https://telegram.me/ 开头",
        ));
    }
    Ok(normalized)
}

/// 调用 Telegram Bot API `revokeChatInviteLink` 立即作废泄露或过期的群组/频道邀请链接。
pub async fn revoke_bot_chat_invite_link(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    raw_link: &str,
) -> AppResult<BotChatActionOutcome> {
    let clean_link = validate_bot_revoke_invite_link(chat_id, raw_link)?;
    let res = call_bot_api(
        settings,
        token,
        "revokeChatInviteLink",
        json!({
            "chat_id": chat_id,
            "invite_link": clean_link,
        }),
        15,
    )
    .await
    .map_err(BotApiError::into_app_error)?;
    let revoked = res
        .get("invite_link")
        .and_then(|v| v.as_str())
        .unwrap_or(&clean_link)
        .to_string();
    Ok(BotChatActionOutcome {
        action: "revoke_invite".to_string(),
        chat_id,
        invite_link: Some(revoked),
        message: "已即时作废该邀请链接（原链接立即失效，无法再用于入群/入频道）".to_string(),
        ..Default::default()
    })
}

/// 校验 Bot 包月 Stars 付费订阅频道邀请链接参数（`createChatSubscriptionInviteLink`）。
pub fn validate_bot_subscription_invite_params(
    chat_id: i64,
    invite_name: Option<&str>,
    subscription_price: Option<u32>,
    subscription_period: Option<u64>,
) -> AppResult<(u32, u64, Option<String>)> {
    if chat_id >= 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request(
            "Telegram Stars 包月付费订阅邀请链接仅支持频道（负数 Chat ID，如 -100...）",
        ));
    }
    let price = subscription_price.unwrap_or(0);
    if !(1..=10_000).contains(&price) {
        return Err(AppError::bad_request(
            "Stars 包月订阅定价需在 1–10000 Stars (XTR) 之间",
        ));
    }
    let period = subscription_period.unwrap_or(BOT_STARS_SUBSCRIPTION_PERIOD_SECS);
    if period != BOT_STARS_SUBSCRIPTION_PERIOD_SECS {
        return Err(AppError::bad_request(
            "Telegram 官方目前仅支持 30 天（2592000 秒）包月自动续费周期",
        ));
    }
    let clean_name = invite_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref n) = clean_name {
        if n.chars().count() > 32 {
            return Err(AppError::bad_request("订阅邀请链接名称不能超过 32 个字符"));
        }
    }
    Ok((price, period, clean_name))
}

/// 调用 Telegram Bot API `createChatSubscriptionInviteLink` 为频道生成 Stars 包月自动续费邀请链接。
pub async fn create_bot_subscription_invite_link(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    invite_name: Option<&str>,
    subscription_price: Option<u32>,
    subscription_period: Option<u64>,
) -> AppResult<BotChatActionOutcome> {
    let (price, period, clean_name) = validate_bot_subscription_invite_params(
        chat_id,
        invite_name,
        subscription_price,
        subscription_period,
    )?;
    let mut body = json!({
        "chat_id": chat_id,
        "subscription_period": period,
        "subscription_price": price,
    });
    if let Some(name) = clean_name {
        body["name"] = json!(name);
    }
    let res = call_bot_api(settings, token, "createChatSubscriptionInviteLink", body, 15)
        .await
        .map_err(BotApiError::into_app_error)?;
    let link = res
        .get("invite_link")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if link.is_empty() {
        return Err(AppError::bad_request(
            "未能生成 Stars 订阅邀请链接，请确认目标为频道且 Bot 拥有「通过链接邀请用户」管理员权限",
        ));
    }
    Ok(BotChatActionOutcome {
        action: "create_subscription_invite".to_string(),
        chat_id,
        invite_link: Some(link),
        subscription_price: Some(price),
        subscription_period: Some(period),
        message: format!("已生成包月 {price} ⭐ Stars 付费订阅频道邀请链接（30 天自动续费）"),
        ..Default::default()
    })
}

/// 校验 Bot 群组/频道管理与群成员执法动作参数（支持 `member_count` / `create_invite` / `leave` / `refresh` / `check_rights` / `mute_1h` / `mute_24h` / `ban_member` / `unban_member`）。
pub fn validate_bot_chat_action_params_ext(
    chat_id: i64,
    action: &str,
    invite_name: Option<&str>,
    member_limit: Option<u32>,
    creates_join_request: bool,
    target_user_id: Option<i64>,
) -> AppResult<&'static str> {
    if chat_id == 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request("无效的目标 Chat ID"));
    }
    let normalized = match action.trim().to_ascii_lowercase().as_str() {
        "member_count" => "member_count",
        "create_invite" => "create_invite",
        "create_subscription_invite" => "create_subscription_invite",
        "revoke_invite" => "revoke_invite",
        "leave" => "leave",
        "refresh" => "refresh",
        "check_rights" => "check_rights",
        "list_admins" => "list_admins",
        "unpin_all" => "unpin_all",
        "delete_photo" => "delete_photo",
        "create_forum_topic" => "create_forum_topic",
        "close_forum_topic" => "close_forum_topic",
        "reopen_forum_topic" => "reopen_forum_topic",
        "delete_forum_topic" => "delete_forum_topic",
        "set_title" => "set_title",
        "set_description" => "set_description",
        "set_permissions" => "set_permissions",
        "mute_1h" => "mute_1h",
        "mute_24h" => "mute_24h",
        "unmute_member" => "unmute_member",
        "ban_member" => "ban_member",
        "unban_member" => "unban_member",
        "approve_join_request" => "approve_join_request",
        "decline_join_request" => "decline_join_request",
        _ => {
            return Err(AppError::bad_request(
                "不支持的操作类型（支持 member_count / create_invite / leave / refresh / check_rights / list_admins / unpin_all / set_title / set_description / set_permissions / mute_1h / mute_24h / unmute_member / ban_member / unban_member / approve_join_request / decline_join_request）",
            ));
        }
    };
    if matches!(
        normalized,
        "set_permissions" | "list_admins" | "approve_join_request" | "decline_join_request"
    ) && chat_id >= 0
    {
        return Err(AppError::bad_request(
            "全群发言权限、管理员审计与入群申请审批仅适用于群组/频道（需负数 Chat ID）",
        ));
    }
    if matches!(
        normalized,
        "mute_1h"
            | "mute_24h"
            | "unmute_member"
            | "ban_member"
            | "unban_member"
            | "approve_join_request"
            | "decline_join_request"
    ) && target_user_id.unwrap_or(0) <= 0
    {
        return Err(AppError::bad_request(
            "群成员禁言/解禁/封禁/解封或入群审批操作必须提供有效的目标用户 User ID",
        ));
    }
    if normalized == "create_invite" {
        if let Some(n) = invite_name.map(str::trim).filter(|s| !s.is_empty()) {
            if n.chars().count() > 32 {
                return Err(AppError::bad_request("邀请链接名称不能超过 32 个字符"));
            }
        }
        if creates_join_request && member_limit.is_some() {
            return Err(AppError::bad_request(
                "开启「入群审批（creates_join_request）」时 Telegram 不允许同时设置使用人数上限",
            ));
        }
        if let Some(limit) = member_limit {
            if !(1..=99999).contains(&limit) {
                return Err(AppError::bad_request("邀请链接人数上限需在 1–99999 之间"));
            }
        }
    }
    Ok(normalized)
}

/// 校验 Bot 群组/频道治理文本参数（`set_title`: 1–128 字，`set_description`: 0–255 字，`unpin_all`: 无需文案）。
pub fn validate_bot_chat_governance_text(
    action: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> AppResult<(String, String)> {
    match action {
        "set_title" => {
            let t = title.map(str::trim).unwrap_or("");
            if t.is_empty() || t.chars().count() > 128 {
                return Err(AppError::bad_request(
                    "群组/频道新标题需在 1–128 个字符之间",
                ));
            }
            Ok((t.to_string(), String::new()))
        }
        "set_description" => {
            let d = description.map(str::trim).unwrap_or("");
            if d.chars().count() > 255 {
                return Err(AppError::bad_request("群组/频道简介不能超过 255 个字符"));
            }
            Ok((String::new(), d.to_string()))
        }
        "unpin_all" | "delete_photo" => Ok((String::new(), String::new())),
        _ => Err(AppError::bad_request("不支持的群组治理文本操作")),
    }
}

/// 执行 Bot 群组/频道高级治理动作：`setChatTitle` / `setChatDescription` / `unpinAllChatMessages`。
pub async fn perform_bot_chat_governance(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    action: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> AppResult<BotChatActionOutcome> {
    if chat_id == 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request("无效的目标 Chat ID"));
    }
    let (clean_title, clean_desc) = validate_bot_chat_governance_text(action, title, description)?;
    match action {
        "set_title" => {
            call_bot_api(
                settings,
                token,
                "setChatTitle",
                json!({ "chat_id": chat_id, "title": clean_title }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
            Ok(BotChatActionOutcome {
                action: "set_title".to_string(),
                chat_id,
                member_count: None,
                invite_link: None,
                left: None,
                subscriber: None,
                rights: None,
                message: format!("已将群组/频道名称修改为「{clean_title}」"),
                ..Default::default()
            })
        }
        "set_description" => {
            call_bot_api(
                settings,
                token,
                "setChatDescription",
                json!({ "chat_id": chat_id, "description": clean_desc }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
            Ok(BotChatActionOutcome {
                action: "set_description".to_string(),
                chat_id,
                member_count: None,
                invite_link: None,
                left: None,
                subscriber: None,
                rights: None,
                message: if clean_desc.is_empty() {
                    "已清空群组/频道简介".to_string()
                } else {
                    "已更新群组/频道简介".to_string()
                },
                ..Default::default()
            })
        }
        "unpin_all" => {
            call_bot_api(
                settings,
                token,
                "unpinAllChatMessages",
                json!({ "chat_id": chat_id }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
            Ok(BotChatActionOutcome {
                action: "unpin_all".to_string(),
                chat_id,
                member_count: None,
                invite_link: None,
                left: None,
                subscriber: None,
                rights: None,
                message: "已一键清空该群组/频道的全部历史置顶公告".to_string(),
                ..Default::default()
            })
        }
        "delete_photo" => {
            if chat_id >= 0 {
                return Err(AppError::bad_request("清除头像仅支持群组或频道（负数 Chat ID）"));
            }
            call_bot_api(
                settings,
                token,
                "deleteChatPhoto",
                json!({ "chat_id": chat_id }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
            Ok(BotChatActionOutcome {
                action: "delete_photo".to_string(),
                chat_id,
                message: "已清除该群组/频道的头像".to_string(),
                ..Default::default()
            })
        }
        _ => Err(AppError::bad_request("不支持的群组治理操作")),
    }
}

/// 构造 Telegram Bot API `setChatPhoto` multipart/form-data 请求体（传入居中裁切后的正方形 JPEG 字节流）。
pub fn build_multipart_set_chat_photo_body(
    boundary: &str,
    chat_id: i64,
    jpeg_bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(jpeg_bytes.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n{chat_id}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"avatar.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(jpeg_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// 通过 Bot API `setChatPhoto` 为群组或频道在线更换头像（需 Bot 拥有 `can_change_info` 管理员权限）。
pub async fn set_bot_chat_photo_bytes(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    jpeg_bytes: &[u8],
) -> AppResult<()> {
    if chat_id >= 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request("更换头像仅支持群组或频道（负数 Chat ID）"));
    }
    if jpeg_bytes.is_empty() || jpeg_bytes.len() > 10 * 1024 * 1024 {
        return Err(AppError::bad_request("头像图片为空或超过 10 MB 大小限制"));
    }
    let clean_token = token.trim();
    validate_telegram_bot_token(clean_token)?;
    let client = build_telegram_bot_client(settings)?;
    let boundary = format!("----TgHubChatPhoto{}", uuid::Uuid::new_v4().simple());
    let body = build_multipart_set_chat_photo_body(&boundary, chat_id, jpeg_bytes);
    let url = format!("https://api.telegram.org/bot{clean_token}/setChatPhoto");
    let resp = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send(),
    )
    .await
    .map_err(|_| AppError::bad_request("上传群组/频道头像超时"))?
    .map_err(|e| {
        AppError::bad_request(format!(
            "上传群组/频道头像网络失败: {}",
            format_bot_reqwest_error(e)
        ))
    })?;
    let status = resp.status().as_u16();
    let bytes = read_bot_api_response_bytes(resp, 2 * 1024 * 1024, 15, "读取头像上传响应超时")
        .await
        .map_err(|e| AppError::bad_request(e.description))?;
    let v: Value = serde_json::from_slice(&bytes)
        .map_err(|_| AppError::bad_request(format!("Bot API 返回非 JSON 响应 (HTTP {status})")))?;
    if v.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        Ok(())
    } else {
        let desc = v
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("更换群/频道头像失败，请确认 Bot 拥有「修改群组/频道信息」管理员权限");
        Err(AppError::bad_request(desc))
    }
}

/// Telegram Bot API 官方支持的 6 种话题图标 RGB 色值（`createForumTopic.icon_color`）。
pub const BOT_FORUM_TOPIC_ICON_COLORS: &[u32] =
    &[0x6FB9F0, 0xFFD67E, 0xCB86DB, 0x8EEE98, 0xFF93B2, 0xFB6F5F];

/// 校验 Bot 论坛超级群话题管理参数（`createForumTopic` / `closeForumTopic` / `reopenForumTopic` / `deleteForumTopic`）。
pub fn validate_bot_forum_topic_params(
    chat_id: i64,
    action: &str,
    topic_name: Option<&str>,
    icon_color: Option<u32>,
    thread_id: Option<i64>,
) -> AppResult<(String, Option<u32>, i64)> {
    if chat_id >= 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request(
            "论坛子话题管理仅支持开启话题模式的超级群（负数 Chat ID，如 -100...）",
        ));
    }
    match action {
        "create_forum_topic" => {
            let name = topic_name.map(str::trim).unwrap_or("");
            if name.is_empty() || name.chars().count() > 128 {
                return Err(AppError::bad_request("新建子话题名称需在 1–128 个字符之间"));
            }
            if let Some(c) = icon_color {
                if !BOT_FORUM_TOPIC_ICON_COLORS.contains(&c) {
                    return Err(AppError::bad_request(
                        "不支持的 Telegram 话题图标色值（仅支持官方 6 种色板）",
                    ));
                }
            }
            Ok((name.to_string(), icon_color, 0))
        }
        "close_forum_topic" | "reopen_forum_topic" | "delete_forum_topic" => {
            let tid = thread_id.unwrap_or(0);
            if tid <= 0 {
                return Err(AppError::bad_request("请提供大于 0 的目标子话题 ID（message_thread_id）"));
            }
            Ok((String::new(), None, tid))
        }
        _ => Err(AppError::bad_request("不支持的话题操作类型")),
    }
}

/// 执行 Bot 论坛超级群子话题生命周期管理动作（新建 / 关闭 / 重开 / 删除）。
pub async fn perform_bot_forum_topic_action(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    action: &str,
    topic_name: Option<&str>,
    icon_color: Option<u32>,
    thread_id: Option<i64>,
) -> AppResult<BotChatActionOutcome> {
    let (clean_name, clean_color, clean_tid) =
        validate_bot_forum_topic_params(chat_id, action, topic_name, icon_color, thread_id)?;
    match action {
        "create_forum_topic" => {
            let mut body = json!({
                "chat_id": chat_id,
                "name": clean_name,
            });
            if let Some(c) = clean_color {
                body["icon_color"] = json!(c);
            }
            let res = call_bot_api(settings, token, "createForumTopic", body, 15)
                .await
                .map_err(BotApiError::into_app_error)?;
            let tid = res
                .get("message_thread_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if tid <= 0 {
                return Err(AppError::bad_request(
                    "创建子话题未返回有效话题 ID，请确认该群已开启「话题论坛」且 Bot 拥有「管理话题」管理员权限",
                ));
            }
            let target = format_bot_chat_target_with_thread(chat_id, Some(tid));
            Ok(BotChatActionOutcome {
                action: "create_forum_topic".to_string(),
                chat_id,
                forum_topic_id: Some(tid),
                forum_target: Some(target.clone()),
                message: format!("已新建子话题「{clean_name}」（目标标识 {target}）"),
                ..Default::default()
            })
        }
        "close_forum_topic" => {
            call_bot_api(
                settings,
                token,
                "closeForumTopic",
                json!({ "chat_id": chat_id, "message_thread_id": clean_tid }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
            Ok(BotChatActionOutcome {
                action: "close_forum_topic".to_string(),
                chat_id,
                forum_topic_id: Some(clean_tid),
                message: format!("已关闭子话题 #{clean_tid}（普通成员无法继续在该话题发言）"),
                ..Default::default()
            })
        }
        "reopen_forum_topic" => {
            call_bot_api(
                settings,
                token,
                "reopenForumTopic",
                json!({ "chat_id": chat_id, "message_thread_id": clean_tid }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
            Ok(BotChatActionOutcome {
                action: "reopen_forum_topic".to_string(),
                chat_id,
                forum_topic_id: Some(clean_tid),
                message: format!("已重新开放子话题 #{clean_tid}"),
                ..Default::default()
            })
        }
        "delete_forum_topic" => {
            call_bot_api(
                settings,
                token,
                "deleteForumTopic",
                json!({ "chat_id": chat_id, "message_thread_id": clean_tid }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
            Ok(BotChatActionOutcome {
                action: "delete_forum_topic".to_string(),
                chat_id,
                forum_topic_id: Some(clean_tid),
                message: format!("已永久删除子话题 #{clean_tid} 及其历史消息"),
                ..Default::default()
            })
        }
        _ => Err(AppError::bad_request("不支持的话题操作类型")),
    }
}

/// 兼容旧签名的 Bot 群组/频道管理动作参数校验函数。
#[allow(dead_code)]
pub fn validate_bot_chat_action_params(
    chat_id: i64,
    action: &str,
    invite_name: Option<&str>,
    member_limit: Option<u32>,
    creates_join_request: bool,
) -> AppResult<&'static str> {
    validate_bot_chat_action_params_ext(
        chat_id,
        action,
        invite_name,
        member_limit,
        creates_join_request,
        None,
    )
}

/// 对 Bot 所在群组/频道执行管理与成员执法动作（查人数/邀链/退群/刷新/禁言 1h/24h/封禁踢出/解封）。
#[allow(clippy::too_many_arguments)]
pub async fn perform_bot_chat_action_ext(
    settings: &AppSettings,
    token: &str,
    bot_id: &str,
    chat_id: i64,
    action: &str,
    invite_name: Option<&str>,
    member_limit: Option<u32>,
    creates_join_request: bool,
    expire_seconds: Option<u64>,
    target_user_id: Option<i64>,
) -> AppResult<BotChatActionOutcome> {
    let norm = validate_bot_chat_action_params_ext(
        chat_id,
        action,
        invite_name,
        member_limit,
        creates_join_request,
        target_user_id,
    )?;
    if norm == "check_rights" {
        let bot_uid = target_user_id
            .filter(|&id| id > 0)
            .or_else(|| {
                token
                    .trim()
                    .split(':')
                    .next()
                    .and_then(|p| p.parse::<i64>().ok())
                    .filter(|&id| id > 0)
            })
            .ok_or_else(|| AppError::bad_request("无法识别当前 Bot 的数字用户 ID，请先同步一次状态"))?;
        let val = call_bot_api(
            settings,
            token,
            "getChatMember",
            json!({ "chat_id": chat_id, "user_id": bot_uid }),
            15,
        )
        .await
        .map_err(BotApiError::into_app_error)?;
        let rights = parse_bot_chat_rights_value(&val);
        let mark = |ok: bool| if ok { "✓" } else { "✗" };
        let summary = if rights.is_admin {
            format!(
                "管理员 · 删帖{} 禁言{} 置顶{} 邀链{} 发帖{}",
                mark(rights.can_delete_messages),
                mark(rights.can_restrict_members),
                mark(rights.can_pin_messages),
                mark(rights.can_invite_users),
                mark(rights.can_post_messages),
            )
        } else {
            format!("当前身份：{}（非管理员，防广告/置顶/邀链将不可用）", rights.status)
        };
        return Ok(BotChatActionOutcome {
            action: "check_rights".to_string(),
            chat_id,
            member_count: None,
            invite_link: None,
            left: None,
            subscriber: None,
            rights: Some(rights),
            message: summary,
            ..Default::default()
        });
    }
    if matches!(
        norm,
        "mute_1h"
            | "mute_24h"
            | "unmute_member"
            | "ban_member"
            | "unban_member"
            | "approve_join_request"
            | "decline_join_request"
    ) {
        let uid = target_user_id.unwrap_or(0);
        match norm {
            "unmute_member" => {
                call_bot_api(
                    settings,
                    token,
                    "restrictChatMember",
                    json!({
                        "chat_id": chat_id,
                        "user_id": uid,
                        "use_independent_chat_permissions": true,
                        "permissions": {
                            "can_send_messages": true,
                            "can_send_audios": true,
                            "can_send_documents": true,
                            "can_send_photos": true,
                            "can_send_videos": true,
                            "can_send_video_notes": true,
                            "can_send_voice_notes": true,
                            "can_send_polls": true,
                            "can_send_other_messages": true,
                            "can_add_web_page_previews": true,
                        },
                    }),
                    15,
                )
                .await
                .map_err(BotApiError::into_app_error)?;
                return Ok(BotChatActionOutcome {
                    action: "unmute_member".to_string(),
                    chat_id,
                    message: format!("已解除成员 #{uid} 的群内禁言限制，恢复正常发言权限"),
                    ..Default::default()
                });
            }
            "mute_1h" | "mute_24h" => {
                let secs = if norm == "mute_24h" { 86_400 } else { 3_600 };
                let until_date = chrono::Utc::now().timestamp() + secs;
                call_bot_api(
                    settings,
                    token,
                    "restrictChatMember",
                    json!({
                        "chat_id": chat_id,
                        "user_id": uid,
                        "permissions": {
                            "can_send_messages": false,
                            "can_send_audios": false,
                            "can_send_documents": false,
                            "can_send_photos": false,
                            "can_send_videos": false,
                            "can_send_video_notes": false,
                            "can_send_voice_notes": false,
                            "can_send_polls": false,
                            "can_send_other_messages": false,
                            "can_add_web_page_previews": false,
                        },
                        "until_date": until_date,
                    }),
                    15,
                )
                .await
                .map_err(BotApiError::into_app_error)?;
                let label = if norm == "mute_24h" { "24 小时" } else { "1 小时" };
                return Ok(BotChatActionOutcome {
                    action: norm.to_string(),
                    chat_id,
                    member_count: None,
                    invite_link: None,
                    left: None,
                    subscriber: None,
                    rights: None,
                    message: format!("已禁言成员 #{uid}（{label}）"),
                    ..Default::default()
                });
            }
            "ban_member" => {
                call_bot_api(
                    settings,
                    token,
                    "banChatMember",
                    json!({ "chat_id": chat_id, "user_id": uid }),
                    15,
                )
                .await
                .map_err(BotApiError::into_app_error)?;
                return Ok(BotChatActionOutcome {
                    action: "ban_member".to_string(),
                    chat_id,
                    member_count: None,
                    invite_link: None,
                    left: None,
                    subscriber: None,
                    rights: None,
                    message: format!("已将成员 #{uid} 封禁并移出群组"),
                    ..Default::default()
                });
            }
            "unban_member" => {
                call_bot_api(
                    settings,
                    token,
                    "unbanChatMember",
                    json!({ "chat_id": chat_id, "user_id": uid, "only_if_banned": true }),
                    15,
                )
                .await
                .map_err(BotApiError::into_app_error)?;
                return Ok(BotChatActionOutcome {
                    action: "unban_member".to_string(),
                    chat_id,
                    member_count: None,
                    invite_link: None,
                    left: None,
                    subscriber: None,
                    rights: None,
                    message: format!("已解除成员 #{uid} 的封禁"),
                    ..Default::default()
                });
            }
            "approve_join_request" => {
                call_bot_api(
                    settings,
                    token,
                    "approveChatJoinRequest",
                    json!({ "chat_id": chat_id, "user_id": uid }),
                    15,
                )
                .await
                .map_err(BotApiError::into_app_error)?;
                return Ok(BotChatActionOutcome {
                    action: "approve_join_request".to_string(),
                    chat_id,
                    member_count: None,
                    invite_link: None,
                    left: None,
                    subscriber: None,
                    rights: None,
                    message: format!("已批准用户 #{uid} 的入群/频道申请"),
                    ..Default::default()
                });
            }
            "decline_join_request" => {
                call_bot_api(
                    settings,
                    token,
                    "declineChatJoinRequest",
                    json!({ "chat_id": chat_id, "user_id": uid }),
                    15,
                )
                .await
                .map_err(BotApiError::into_app_error)?;
                return Ok(BotChatActionOutcome {
                    action: "decline_join_request".to_string(),
                    chat_id,
                    member_count: None,
                    invite_link: None,
                    left: None,
                    subscriber: None,
                    rights: None,
                    message: format!("已拒绝用户 #{uid} 的入群/频道申请"),
                    ..Default::default()
                });
            }
            _ => {}
        }
    }
    perform_bot_chat_action(
        settings,
        token,
        bot_id,
        chat_id,
        norm,
        invite_name,
        member_limit,
        creates_join_request,
        expire_seconds,
    )
    .await
}

/// 校验并构造官方 Telegram Bot API `setChatPermissions` 的三档全群发言权限预设：
/// - `"mute_all"`（全群禁言应急防炸群/AMA 控场）
/// - `"text_only"`（仅允许纯文字聊天，禁图片/视频/贴纸/外链预览）
/// - `"allow_all"`（恢复全员自由发言与媒体权限）
pub fn validate_and_build_bot_chat_permissions_preset(
    chat_id: i64,
    preset: &str,
) -> AppResult<(&'static str, &'static str, Value)> {
    if chat_id >= 0 {
        return Err(AppError::bad_request(
            "全群发言权限仅支持群组/超级群（需负数 Chat ID）",
        ));
    }
    let norm = preset.trim().to_ascii_lowercase();
    match norm.as_str() {
        "mute_all" => Ok((
            "mute_all",
            "已切换为「全群禁言」（仅群主与管理员可发言）",
            json!({
                "can_send_messages": false,
                "can_send_audios": false,
                "can_send_documents": false,
                "can_send_photos": false,
                "can_send_videos": false,
                "can_send_video_notes": false,
                "can_send_voice_notes": false,
                "can_send_polls": false,
                "can_send_other_messages": false,
                "can_add_web_page_previews": false,
            }),
        )),
        "text_only" => Ok((
            "text_only",
            "已切换为「仅限纯文字发言」（禁止图片/视频/贴纸/链接预览）",
            json!({
                "can_send_messages": true,
                "can_send_audios": false,
                "can_send_documents": false,
                "can_send_photos": false,
                "can_send_videos": false,
                "can_send_video_notes": false,
                "can_send_voice_notes": false,
                "can_send_polls": false,
                "can_send_other_messages": false,
                "can_add_web_page_previews": false,
            }),
        )),
        "allow_all" => Ok((
            "allow_all",
            "已恢复「全员自由发言与媒体权限」",
            json!({
                "can_send_messages": true,
                "can_send_audios": true,
                "can_send_documents": true,
                "can_send_photos": true,
                "can_send_videos": true,
                "can_send_video_notes": true,
                "can_send_voice_notes": true,
                "can_send_polls": true,
                "can_send_other_messages": true,
                "can_add_web_page_previews": true,
                "can_invite_users": true,
            }),
        )),
        other => Err(AppError::bad_request(format!(
            "不支持的全群权限预设 '{other}'，仅支持 mute_all / text_only / allow_all"
        ))),
    }
}

/// 调用官方 `setChatPermissions`（`use_independent_chat_permissions: true`）一键切换群默认成员发言权限。
pub async fn perform_bot_set_chat_permissions(
    settings: &AppSettings,
    token: &str,
    chat_id: i64,
    preset: &str,
) -> AppResult<BotChatActionOutcome> {
    let (_norm, label, perms) = validate_and_build_bot_chat_permissions_preset(chat_id, preset)?;
    call_bot_api(
        settings,
        token,
        "setChatPermissions",
        json!({
            "chat_id": chat_id,
            "use_independent_chat_permissions": true,
            "permissions": perms,
        }),
        15,
    )
    .await
    .map_err(BotApiError::into_app_error)?;
    Ok(BotChatActionOutcome {
        action: "set_permissions".to_string(),
        chat_id,
        message: label.to_string(),
        ..Default::default()
    })
}

/// Bot 关联群组/频道单条实时批量体检结果（刷新名称、人数、管理权限位与是否已被移出）。
#[derive(Debug, Clone, Serialize)]
pub struct BotGroupAuditEntry {
    pub chat_id: i64,
    pub title: String,
    pub username: String,
    pub chat_type: String,
    pub ok: bool,
    pub removed: bool,
    pub status_label: String,
    pub member_count: Option<i64>,
    pub rights: Option<BotChatRightsSnapshot>,
    pub error: String,
}

/// 筛选某 Bot 下待批量体检的活跃群组/频道条目（仅保留负数群/频道 ID 且未标记拉黑/移出，单批上限 1..=50）。
pub fn select_bot_group_subscribers_for_audit(
    subs: Vec<BotSubscriberRecord>,
    limit: usize,
) -> Vec<BotSubscriberRecord> {
    let cap = limit.clamp(1, 50);
    subs.into_iter()
        .filter(|s| s.chat_type != "private" && !s.blocked && s.chat_id < 0)
        .take(cap)
        .collect()
}

/// 根据 `getChatMember` 权限快照或 Bot API 错误码归类群组体检结论及是否应标记为已移出。
pub fn classify_bot_group_audit_status(
    rights: Option<&BotChatRightsSnapshot>,
    err_code: Option<u16>,
) -> (&'static str, bool) {
    if err_code == Some(401) {
        return ("Token异常", false);
    }
    if err_code == Some(403) {
        return ("已移出/无权限", true);
    }
    if let Some(r) = rights {
        let st = r.status.trim().to_ascii_lowercase();
        if matches!(st.as_str(), "left" | "kicked") {
            return ("已移出/退群", true);
        }
        if r.is_admin {
            return ("管理员正常", false);
        }
        if matches!(st.as_str(), "member" | "restricted") {
            return ("普通成员(非管理)", false);
        }
    }
    ("探测失败", false)
}

/// 对 Bot 关联的单个群组/频道依次执行 `getChat` / `getChatMemberCount` / `getChatMember(bot)` 深度体检。
pub async fn audit_single_bot_group(
    settings: &AppSettings,
    token: &str,
    bot_user_id: i64,
    sub: &BotSubscriberRecord,
) -> BotGroupAuditEntry {
    let mut title = sub.title.clone();
    let mut username = sub.username.clone();
    let mut chat_type = sub.chat_type.clone();
    let mut member_count: Option<i64> = None;
    let mut rights: Option<BotChatRightsSnapshot> = None;
    let mut err_code: Option<u16> = None;
    let mut error_msg = String::new();

    match call_bot_api(settings, token, "getChat", json!({ "chat_id": sub.chat_id }), 12).await {
        Ok(chat) => {
            if let Some(t) = chat.get("title").and_then(Value::as_str).map(str::trim) {
                if !t.is_empty() {
                    title = t.to_string();
                }
            }
            if let Some(u) = chat.get("username").and_then(Value::as_str) {
                username = u.trim().to_string();
            }
            if let Some(ct) = chat.get("type").and_then(Value::as_str) {
                if !ct.trim().is_empty() {
                    chat_type = ct.trim().to_string();
                }
            }
        }
        Err(e) => {
            err_code = Some(e.code);
            error_msg = e.description;
        }
    }

    if !matches!(err_code, Some(401 | 403)) {
        if let Ok(cnt_val) = call_bot_api(
            settings,
            token,
            "getChatMemberCount",
            json!({ "chat_id": sub.chat_id }),
            10,
        )
        .await
        {
            if let Some(cnt) = cnt_val.as_i64() {
                member_count = Some(cnt.max(0));
            }
        }
        let resolved_uid = resolve_bot_user_id(bot_user_id, token);
        if resolved_uid > 0 {
            match call_bot_api(
                settings,
                token,
                "getChatMember",
                json!({ "chat_id": sub.chat_id, "user_id": resolved_uid }),
                12,
            )
            .await
            {
                Ok(val) => {
                    rights = Some(parse_bot_chat_rights_value(&val));
                }
                Err(e) => {
                    if err_code.is_none() {
                        err_code = Some(e.code);
                        error_msg = e.description;
                    }
                }
            }
        }
    }

    let (status_label, removed) = classify_bot_group_audit_status(rights.as_ref(), err_code);
    let ok = !removed && rights.is_some();
    BotGroupAuditEntry {
        chat_id: sub.chat_id,
        title,
        username,
        chat_type,
        ok,
        removed,
        status_label: status_label.to_string(),
        member_count,
        rights,
        error: error_msg,
    }
}

/// 对 Bot 所在群组/频道执行管理动作：`getChatMemberCount` / `createChatInviteLink` / `leaveChat` / `refresh`。
#[allow(clippy::too_many_arguments)]
pub async fn perform_bot_chat_action(
    settings: &AppSettings,
    token: &str,
    bot_id: &str,
    chat_id: i64,
    action: &str,
    invite_name: Option<&str>,
    member_limit: Option<u32>,
    creates_join_request: bool,
    expire_seconds: Option<u64>,
) -> AppResult<BotChatActionOutcome> {
    let norm = validate_bot_chat_action_params(
        chat_id,
        action,
        invite_name,
        member_limit,
        creates_join_request,
    )?;
    match norm {
        "member_count" => {
            let res = call_bot_api(
                settings,
                token,
                "getChatMemberCount",
                json!({ "chat_id": chat_id }),
                15,
            )
            .await
            .map_err(BotApiError::into_app_error)?;
            let count = res.as_i64().unwrap_or(0);
            Ok(BotChatActionOutcome {
                action: "member_count".to_string(),
                chat_id,
                member_count: Some(count),
                invite_link: None,
                left: None,
                subscriber: None,
                rights: None,
                message: format!("实时群/频道人数：{count}"),
                ..Default::default()
            })
        }
        "create_invite" => {
            let mut body = json!({
                "chat_id": chat_id,
                "creates_join_request": creates_join_request,
            });
            if let Some(n) = invite_name.map(str::trim).filter(|s| !s.is_empty()) {
                body["name"] = json!(n);
            }
            if !creates_join_request {
                if let Some(lim) = member_limit {
                    body["member_limit"] = json!(lim);
                }
            }
            if let Some(secs) = expire_seconds {
                if secs > 0 {
                    let now_ts = chrono::Utc::now().timestamp();
                    let clamped = secs.clamp(60, 31_536_000) as i64;
                    body["expire_date"] = json!(now_ts + clamped);
                }
            }
            let res = call_bot_api(settings, token, "createChatInviteLink", body, 15)
                .await
                .map_err(BotApiError::into_app_error)?;
            let link = res
                .get("invite_link")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if link.is_empty() {
                return Err(AppError::bad_request(
                    "未能获取邀请链接，请确认该 Bot 在目标群/频道拥有「通过链接邀请用户」管理员权限",
                ));
            }
            Ok(BotChatActionOutcome {
                action: "create_invite".to_string(),
                chat_id,
                member_count: None,
                invite_link: Some(link),
                left: None,
                subscriber: None,
                rights: None,
                message: "已生成新的官方邀请链接".to_string(),
                ..Default::default()
            })
        }
        "leave" => {
            call_bot_api(settings, token, "leaveChat", json!({ "chat_id": chat_id }), 15)
                .await
                .map_err(BotApiError::into_app_error)?;
            Ok(BotChatActionOutcome {
                action: "leave".to_string(),
                chat_id,
                member_count: None,
                invite_link: None,
                left: Some(true),
                subscriber: None,
                rights: None,
                message: "Bot 已安全退出该群组/频道".to_string(),
                ..Default::default()
            })
        }
        "refresh" => {
            let sub = fetch_bot_chat_info(settings, token, bot_id, &chat_id.to_string()).await?;
            let count = if sub.chat_type != "private" {
                call_bot_api(
                    settings,
                    token,
                    "getChatMemberCount",
                    json!({ "chat_id": chat_id }),
                    12,
                )
                .await
                .ok()
                .and_then(|v| v.as_i64())
            } else {
                None
            };
            Ok(BotChatActionOutcome {
                action: "refresh".to_string(),
                chat_id,
                member_count: count,
                invite_link: None,
                left: None,
                subscriber: Some(sub),
                rights: None,
                message: match count {
                    Some(c) => format!("已刷新资料（当前 {c} 人）"),
                    None => "已刷新目标资料".to_string(),
                },
                ..Default::default()
            })
        }
        _ => Err(AppError::bad_request("不支持的操作类型")),
    }
}

/// Telegram Stars (`XTR`) 原生数字商品账单配置（官方 Bot API `createInvoiceLink` / `sendInvoice`，零第三方支付网关即可变现）。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct BotStarsInvoiceConfig {
    /// 商品标题（1–32 字符）
    #[serde(default)]
    pub title: String,
    /// 商品说明（1–255 字符）
    #[serde(default)]
    pub description: String,
    /// 订单透传业务标识（1–128 字节，如 `vip_30d`，将在 `successful_payment` 与 Webhook 中原样回传）
    #[serde(default)]
    pub payload: String,
    /// 标价标签（留空默认复用商品标题）
    #[serde(default)]
    pub price_label: String,
    /// Telegram Stars 数量（1–100000 颗星）
    #[serde(default)]
    pub amount: u32,
    /// 可选商品封面图 HTTPS 链接（带 SSRF 校验）
    #[serde(default)]
    pub photo_url: Option<String>,
    #[serde(default)]
    pub protect_content: bool,
    #[serde(default)]
    pub disable_notification: bool,
}

/// 校验并构造官方 Telegram Stars (`XTR`) 账单载荷（固定 `currency = "XTR"` 与 `provider_token = ""`）。
pub fn validate_bot_stars_invoice(cfg: &BotStarsInvoiceConfig) -> AppResult<serde_json::Value> {
    let title = cfg.title.trim();
    if title.is_empty() || title.chars().count() > 32 {
        return Err(AppError::bad_request("商品标题不能为空且最多 32 个字符"));
    }
    let desc = cfg.description.trim();
    if desc.is_empty() || desc.chars().count() > 255 {
        return Err(AppError::bad_request("商品说明不能为空且最多 255 个字符"));
    }
    let payload_str = if cfg.payload.trim().is_empty() {
        "stars_order"
    } else {
        cfg.payload.trim()
    };
    if payload_str.len() > 128 {
        return Err(AppError::bad_request("订单业务标识 payload 不能超过 128 字节"));
    }
    if cfg.amount == 0 || cfg.amount > 100_000 {
        return Err(AppError::bad_request(
            "Telegram Stars 金额必须在 1 到 100000 颗星之间",
        ));
    }
    let price_label = if cfg.price_label.trim().is_empty() {
        title
    } else {
        cfg.price_label.trim()
    };
    if price_label.chars().count() > 64 {
        return Err(AppError::bad_request("价格项标签（price_label）不能超过 64 个字符"));
    }
    let mut body = json!({
        "title": title,
        "description": desc,
        "payload": payload_str,
        "provider_token": "",
        "currency": "XTR",
        "prices": [{ "label": price_label, "amount": cfg.amount }],
    });
    if let Some(photo) = cfg.photo_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if photo.chars().count() > 2048 {
            return Err(AppError::bad_request("商品配图链接不能超过 2048 字符"));
        }
        validate_webhook_url(photo)?;
        body["photo_url"] = json!(photo);
    }
    Ok(body)
}

/// 生成官方可分享 Telegram Stars 收款直链（`createInvoiceLink` -> `https://t.me/$...`）。
pub async fn create_bot_stars_invoice_link(
    settings: &AppSettings,
    token: &str,
    cfg: &BotStarsInvoiceConfig,
) -> AppResult<String> {
    let body = validate_bot_stars_invoice(cfg)?;
    let val = call_bot_api(settings, token, "createInvoiceLink", body, 15)
        .await
        .map_err(BotApiError::into_app_error)?;
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| AppError::internal("Telegram 未返回有效的 Stars 收款链接"))
}

/// 直接向指定用户或群/频道发送 Telegram Stars 原生付款卡片（`sendInvoice`），支持论坛话题 `chat_id#topic_id`，返回消息 ID。
pub async fn send_bot_stars_invoice(
    settings: &AppSettings,
    token: &str,
    chat_id: &str,
    cfg: &BotStarsInvoiceConfig,
) -> Result<i64, BotApiError> {
    let mut body = validate_bot_stars_invoice(cfg).map_err(|e| BotApiError {
        code: 400,
        description: e.to_string(),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let (chat_id_val, _, thread_id) =
        resolve_bot_api_chat_target(chat_id).map_err(|description| BotApiError {
            code: 400,
            description,
            retry_after: None,
        migrate_to_chat_id: None,
        })?;
    body["chat_id"] = chat_id_val;
    if let Some(tid) = thread_id {
        body["message_thread_id"] = json!(tid);
    }
    if cfg.protect_content {
        body["protect_content"] = json!(true);
    }
    if cfg.disable_notification {
        body["disable_notification"] = json!(true);
    }
    let val = call_bot_api(settings, token, "sendInvoice", body, 15).await?;
    Ok(val.get("message_id").and_then(|v| v.as_i64()).unwrap_or(0))
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BotStarTransactionItem {
    pub id: String,
    /// `"in"` (收入) | `"out"` (退款/支出)
    pub direction: String,
    pub amount: i64,
    pub date_ts: i64,
    pub date: String,
    pub user_id: i64,
    pub peer_label: String,
    pub username: String,
    pub invoice_payload: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BotStarsLedgerSummary {
    pub net_stars: i64,
    pub total_received_stars: i64,
    pub total_outgoing_stars: i64,
    pub transaction_count: usize,
    pub transactions: Vec<BotStarTransactionItem>,
}

/// 解析官方 `getStarTransactions` 响应，汇总净收入、收款总额与结构化订单明细。
pub fn parse_star_transactions_value(val: &Value) -> BotStarsLedgerSummary {
    let arr = val
        .get("transactions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut total_in = 0i64;
    let mut total_out = 0i64;
    let mut items = Vec::with_capacity(arr.len());
    for tx in arr {
        let id = tx
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let amount = tx.get("amount").and_then(|v| v.as_i64()).unwrap_or(0);
        let date_ts = tx.get("date").and_then(|v| v.as_i64()).unwrap_or(0);
        let date = chrono::DateTime::from_timestamp(date_ts, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_default();
        let is_incoming = tx.get("source").is_some_and(|v| !v.is_null());
        let direction = if is_incoming { "in" } else { "out" }.to_string();
        if is_incoming {
            total_in = total_in.saturating_add(amount);
        } else {
            total_out = total_out.saturating_add(amount);
        }
        let partner = if is_incoming {
            tx.get("source")
        } else {
            tx.get("receiver")
        };
        let user = partner.and_then(|p| p.get("user"));
        let user_id = user
            .and_then(|u| u.get("id"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let first = user
            .and_then(|u| u.get("first_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let last = user
            .and_then(|u| u.get("last_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let username = user
            .and_then(|u| u.get("username"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let p_type = partner
            .and_then(|p| p.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let full_name = format!("{first} {last}").trim().to_string();
        let peer_label = if !full_name.is_empty() {
            full_name
        } else {
            p_type.to_string()
        };
        let invoice_payload = partner
            .and_then(|p| p.get("invoice_payload"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        items.push(BotStarTransactionItem {
            id,
            direction,
            amount,
            date_ts,
            date,
            user_id,
            peer_label,
            username,
            invoice_payload,
        });
    }
    BotStarsLedgerSummary {
        net_stars: total_in.saturating_sub(total_out),
        total_received_stars: total_in,
        total_outgoing_stars: total_out,
        transaction_count: items.len(),
        transactions: items,
    }
}

/// 实时查询指定 Bot 的 Telegram Stars 交易流水账单（`getStarTransactions`）。
pub async fn fetch_bot_star_transactions(
    settings: &AppSettings,
    token: &str,
    offset: u32,
    limit: u32,
) -> AppResult<BotStarsLedgerSummary> {
    let val = call_bot_api(
        settings,
        token,
        "getStarTransactions",
        json!({
            "offset": offset,
            "limit": limit.clamp(1, 100),
        }),
        15,
    )
    .await
    .map_err(BotApiError::into_app_error)?;
    Ok(parse_star_transactions_value(&val))
}

/// 校验 Telegram Stars 订单退款参数（`refundStarPayment` 要求正数买家 `user_id` 与非空 `telegram_payment_charge_id`）。
pub fn validate_bot_stars_refund(user_id: i64, charge_id: &str) -> AppResult<String> {
    if user_id <= 0 {
        return Err(AppError::bad_request("买家 User ID 无效（需为正整数）"));
    }
    let cid = charge_id.trim();
    if cid.is_empty() || cid.len() > 256 {
        return Err(AppError::bad_request(
            "Telegram Stars 交易订单号 (telegram_payment_charge_id) 不能为空且不超过 256 字符",
        ));
    }
    Ok(cid.to_string())
}

/// 调用官方 Bot API `refundStarPayment` 向买家原路退还 Telegram Stars 订单款项。
pub async fn refund_bot_star_payment(
    settings: &AppSettings,
    token: &str,
    user_id: i64,
    charge_id: &str,
) -> AppResult<()> {
    let cid = validate_bot_stars_refund(user_id, charge_id)?;
    call_bot_api(
        settings,
        token,
        "refundStarPayment",
        json!({
            "user_id": user_id,
            "telegram_payment_charge_id": cid,
        }),
        15,
    )
    .await
    .map_err(BotApiError::into_app_error)?;
    Ok(())
}

/// 渲染 Telegram Stars 付款成功自动发货模板（单遍替换防二次注入，额外支持 `{date}` / `{time}`）。
pub fn render_bot_payment_fulfillment_template(
    template: &str,
    first_name: &str,
    username: &str,
    amount: i64,
    currency: &str,
    payload: &str,
    charge_id: &str,
    bot_name: &str,
) -> String {
    render_bot_payment_fulfillment_template_for_mode(
        template, first_name, username, amount, currency, payload, charge_id, bot_name, "plain",
    )
}

/// 按 `parse_mode` 安全渲染 Telegram Stars 付款成功自动发货模板（HTML 模式下转义买家昵称/订单载荷中的 `<`/`&`，避免付完款后发货消息因 HTML 解析失败被拒收）。
#[allow(clippy::too_many_arguments)]
pub fn render_bot_payment_fulfillment_template_for_mode(
    template: &str,
    first_name: &str,
    username: &str,
    amount: i64,
    currency: &str,
    payload: &str,
    charge_id: &str,
    bot_name: &str,
    parse_mode: &str,
) -> String {
    let raw_name = if first_name.trim().is_empty() {
        "朋友"
    } else {
        first_name.trim()
    };
    let safe_name = escape_bot_var_for_mode(raw_name, parse_mode);
    let raw_uname = if username.trim().is_empty() {
        String::new()
    } else {
        format!("@{}", username.trim().trim_start_matches('@'))
    };
    let uname_fmt = escape_bot_var_for_mode(&raw_uname, parse_mode);
    let amount_str = amount.to_string();
    let curr_esc = escape_bot_var_for_mode(currency, parse_mode);
    let payload_esc = escape_bot_var_for_mode(payload, parse_mode);
    let charge_esc = escape_bot_var_for_mode(charge_id, parse_mode);
    let bname_esc = escape_bot_var_for_mode(bot_name, parse_mode);
    let spun = crate::telegram::parser::render_spintax(template);
    let now = chrono::Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let time_str = now.format("%H:%M").to_string();
    render_bot_tokens_single_pass(&spun, |key| match key {
        "first_name" | "name" => Some(safe_name.as_str()),
        "username" => Some(uname_fmt.as_str()),
        "amount" => Some(amount_str.as_str()),
        "currency" => Some(curr_esc.as_str()),
        "payload" => Some(payload_esc.as_str()),
        "charge_id" => Some(charge_esc.as_str()),
        "bot_name" => Some(bname_esc.as_str()),
        "date" => Some(date_str.as_str()),
        "time" => Some(time_str.as_str()),
        _ => None,
    })
}

/// 渲染 Telegram Stars 自动发货按钮中的动态变量（支持在 `copy_text` 一键复制按钮中使用 `{charge_id}` / `{payload}` / `{amount}` 等订单占位符）。
pub fn render_bot_payment_fulfillment_buttons(
    rows: &[Vec<BotInlineButton>],
    first_name: &str,
    username: &str,
    amount: i64,
    currency: &str,
    payload: &str,
    charge_id: &str,
    bot_name: &str,
) -> Vec<Vec<BotInlineButton>> {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|b| {
                    let mut c = b.clone();
                    if !c.copy_text.trim().is_empty() {
                        c.copy_text = render_bot_payment_fulfillment_template(
                            &c.copy_text,
                            first_name,
                            username,
                            amount,
                            currency,
                            payload,
                            charge_id,
                            bot_name,
                        )
                        .chars()
                        .take(256)
                        .collect();
                    }
                    c
                })
                .collect()
        })
        .collect()
}

/// 跨 Bot 矩阵协同广播全局去重决策辅助：
/// - `dedup_across_bots == true` 且目标 `chat_id` 已被前置 Bot 成功触达时返回 `true`（本次应跳过防重复轰炸）；
/// - 若前置 Bot 投递失败（例如该用户拉黑了 Bot A），则该 `chat_id` 不会被加入 `delivered_chats`，后续 Bot B 将自动接管补发触达。
pub fn should_skip_matrix_broadcast_duplicate(
    dedup_across_bots: bool,
    delivered_chats: &HashSet<i64>,
    chat_id: i64,
) -> bool {
    dedup_across_bots && chat_id != 0 && delivered_chats.contains(&chat_id)
}

/// 统一过滤 Bot 广播目标：自动剔除拉黑用户，支持 `scope` (`all`/`private`/`groups`)、
/// Deep-Link 首触渠道归因 `campaign_filter`（支持 `"__direct__"`）、订阅者分群标签 `tag_filter` 与显式勾选 `chat_ids`。
pub fn filter_bot_broadcast_targets_with_tag(
    subs: Vec<BotSubscriberRecord>,
    scope: &str,
    campaign_filter: Option<&str>,
    tag_filter: Option<&str>,
    chat_ids: Option<&[i64]>,
) -> Vec<BotSubscriberRecord> {
    let scope_norm = scope.trim().to_ascii_lowercase();
    let cf = campaign_filter
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tf = tag_filter
        .map(|s| s.trim().trim_start_matches('#').trim())
        .filter(|s| !s.is_empty());
    let id_filter: Option<HashSet<i64>> = chat_ids
        .filter(|ids| !ids.is_empty())
        .map(|ids| ids.iter().copied().collect());
    subs.into_iter()
        .filter(|s| {
            if s.blocked {
                return false;
            }
            if let Some(ref set) = id_filter {
                if !set.contains(&s.chat_id) {
                    return false;
                }
            }
            let scope_ok = match scope_norm.as_str() {
                "private" => s.chat_type == "private",
                "groups" => s.chat_type != "private",
                _ => true,
            };
            if !scope_ok {
                return false;
            }
            if let Some(target_cf) = cf {
                if target_cf.eq_ignore_ascii_case("__direct__") {
                    if !s.start_param.trim().is_empty() {
                        return false;
                    }
                } else if !s.start_param.trim().eq_ignore_ascii_case(target_cf) {
                    return false;
                }
            }
            if let Some(target_tf) = tf {
                if !s.tags.iter().any(|t| t.trim().eq_ignore_ascii_case(target_tf)) {
                    return false;
                }
            }
            true
        })
        .collect()
}

#[cfg(test)]
pub fn filter_bot_broadcast_targets(
    subs: Vec<BotSubscriberRecord>,
    scope: &str,
    campaign_filter: Option<&str>,
    chat_ids: Option<&[i64]>,
) -> Vec<BotSubscriberRecord> {
    filter_bot_broadcast_targets_with_tag(subs, scope, campaign_filter, None, chat_ids)
}

/// 进程内实时消息交互事件（供多 Bot 控制台实时观察收信、回调与自动回复流水，单 Bot 环形保留最新 100 条）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct BotActivityEvent {
    pub id: String,
    pub bot_id: String,
    /// `"in"` | `"out"`
    pub direction: String,
    /// `"message"` | `"callback"` | `"reply"` | `"ai_reply"` | `"manual"` | `"relay"` | `"antispam"` | `"force_sub"`
    pub kind: String,
    pub chat_id: i64,
    /// 对应 Telegram 端真实消息 ID（供实时消息流一键原地编辑、置顶、引用回复或远程撤回）
    #[serde(default)]
    pub message_id: i64,
    /// 对应论坛超级群子话题 ID（`message_thread_id`，供实时消息流自动回发至原话题不串台）
    #[serde(default)]
    pub thread_id: i64,
    /// 入群申请事件关联的目标群组/频道 Chat ID（供实时事件流人工一键批准/拒绝 `approveChatJoinRequest` / `declineChatJoinRequest`）
    #[serde(default)]
    pub group_chat_id: i64,
    /// 入站群聊消息的真实发言人 User ID（供实时消息流一键禁言或封禁踢出）
    #[serde(default)]
    pub sender_user_id: i64,
    /// 可选：Telegram Business 商业号托管连接 ID（Bot API 7.2+，非空时实时快捷回复自动通过该商业号会话发回客户）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub business_connection_id: String,
    pub chat_type: String,
    pub sender_name: String,
    pub username: String,
    pub text: String,
    pub note: String,
    pub created_at: String,
}

/// 解析 Telegram Business `business_connection` 连接/断开事件结构（兼容 Bot API 7.2 `can_reply` 与 Bot API 9.0+ `rights.can_reply`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotBusinessConnectionInfo {
    pub id: String,
    pub owner_user_id: i64,
    pub owner_name: String,
    pub owner_username: String,
    pub is_enabled: bool,
    pub can_reply: bool,
}

pub fn parse_bot_business_connection(bc: &Value) -> Option<BotBusinessConnectionInfo> {
    let id = bc.get("id").and_then(Value::as_str)?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let user = bc.get("user")?;
    let owner_user_id = user.get("id").and_then(Value::as_i64).unwrap_or(0);
    if owner_user_id <= 0 {
        return None;
    }
    let first_name = user
        .get("first_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let last_name = user
        .get("last_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let owner_name = format!("{first_name} {last_name}").trim().to_string();
    let owner_username = user
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let is_enabled = bc
        .get("is_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let can_reply = bc
        .get("rights")
        .and_then(|r| r.get("can_reply"))
        .and_then(Value::as_bool)
        .or_else(|| bc.get("can_reply").and_then(Value::as_bool))
        .unwrap_or(false);
    Some(BotBusinessConnectionInfo {
        id,
        owner_user_id,
        owner_name: if owner_name.is_empty() {
            format!("User {owner_user_id}")
        } else {
            owner_name
        },
        owner_username,
        is_enabled,
        can_reply,
    })
}

/// Telegram Business `business_message` 方向判定（私聊 `chat.id` 恒为客户 ID：`from.id == chat.id` 为客户来信，`from.id != chat.id` 为老板本人手动发言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotBusinessMessageDirection {
    CustomerInbound { business_connection_id: String },
    OwnerOutgoing { business_connection_id: String },
}

pub fn classify_bot_business_message(msg: &Value) -> Option<BotBusinessMessageDirection> {
    let bcid = msg
        .get("business_connection_id")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if bcid.is_empty() {
        return None;
    }
    let chat_id = msg
        .get("chat")
        .and_then(|c| c.get("id"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if chat_id <= 0 {
        return None;
    }
    let from_uid = msg
        .get("from")
        .and_then(|u| u.get("id"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if from_uid > 0 && from_uid == chat_id {
        Some(BotBusinessMessageDirection::CustomerInbound {
            business_connection_id: bcid,
        })
    } else {
        Some(BotBusinessMessageDirection::OwnerOutgoing {
            business_connection_id: bcid,
        })
    }
}

/// 进程级 7×24 多 Bot 长轮询托管调度器（每个开启长轮询的 Bot 拥有独立可即时取消的 Tokio 协程与实时消息流水环形缓冲）。
pub struct BotRunnerManager {
    active: Mutex<HashMap<String, CancellationToken>>,
    event_seq: AtomicU64,
    events: Mutex<HashMap<String, VecDeque<(u64, BotActivityEvent)>>>,
    storage: Mutex<Option<Arc<Storage>>>,
    flood_windows: Mutex<HashMap<(String, i64, i64), VecDeque<i64>>>,
    rule_cooldowns: Mutex<HashMap<(String, i64, String), i64>>,
    ai_memory: Mutex<HashMap<(String, i64), VecDeque<(bool, String)>>>,
    processed_updates: Mutex<HashMap<String, (VecDeque<i64>, HashSet<i64>)>>,
    pending_captchas: Mutex<HashMap<(String, i64, i64), (i64, i64)>>,
    consumed_captchas: Mutex<HashMap<(String, i64, i64), i64>>,
    revoked_captcha_users: Mutex<HashMap<(String, i64, i64), i64>>,
    processed_payment_charges: Mutex<HashMap<String, (VecDeque<String>, HashSet<String>)>>,
}

impl BotRunnerManager {
    pub fn global() -> &'static Arc<Self> {
        static INSTANCE: OnceLock<Arc<BotRunnerManager>> = OnceLock::new();
        INSTANCE.get_or_init(|| {
            Arc::new(BotRunnerManager {
                active: Mutex::new(HashMap::new()),
                event_seq: AtomicU64::new(1),
                events: Mutex::new(HashMap::new()),
                storage: Mutex::new(None),
                flood_windows: Mutex::new(HashMap::new()),
                rule_cooldowns: Mutex::new(HashMap::new()),
                ai_memory: Mutex::new(HashMap::new()),
                processed_updates: Mutex::new(HashMap::new()),
                pending_captchas: Mutex::new(HashMap::new()),
                consumed_captchas: Mutex::new(HashMap::new()),
                revoked_captcha_users: Mutex::new(HashMap::new()),
                processed_payment_charges: Mutex::new(HashMap::new()),
            })
        })
    }

    #[cfg(test)]
    pub(crate) fn new_isolated_for_test() -> Self {
        BotRunnerManager {
            active: Mutex::new(HashMap::new()),
            event_seq: AtomicU64::new(1),
            events: Mutex::new(HashMap::new()),
            storage: Mutex::new(None),
            flood_windows: Mutex::new(HashMap::new()),
            rule_cooldowns: Mutex::new(HashMap::new()),
            ai_memory: Mutex::new(HashMap::new()),
            processed_updates: Mutex::new(HashMap::new()),
            pending_captchas: Mutex::new(HashMap::new()),
            consumed_captchas: Mutex::new(HashMap::new()),
            revoked_captcha_users: Mutex::new(HashMap::new()),
            processed_payment_charges: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn register_dummy_runner_for_test(&self, bot_id: &str) -> CancellationToken {
        let tok = CancellationToken::new();
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(bot_id.to_string(), tok.clone());
        tok
    }

    /// 原子认领一个 Telegram `update_id`（有界 2048 条/Bot 滑动去重窗）：
    /// - 并发 Webhook 重试同一 `update_id` 时，即便前一次异步回复尚未完成写回 `last_update_id`，也会立即拦截避免重复发货/重复自动回复；
    /// - `allow_out_of_order = true`（Webhook 多连接并发推送）允许近 500 个 ID 窗口内轻微乱序到达且尚未处理过的更新，避免先完成的高 `update_id` 吞掉稍晚 5ms 到达的低 `update_id`；
    /// - `allow_out_of_order = false`（长轮询有序拉取）严格拒绝 `update_id <= persisted_last_update_id`。
    pub fn try_claim_update_id(
        &self,
        bot_id: &str,
        update_id: i64,
        persisted_last_update_id: i64,
        allow_out_of_order: bool,
    ) -> bool {
        const MAX_TRACKED_UPDATES_PER_BOT: usize = 2048;
        const WEBHOOK_OUT_OF_ORDER_WINDOW: i64 = 500;
        if update_id <= 0 || bot_id.is_empty() {
            return true;
        }
        let mut map = self
            .processed_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (order, set) = map
            .entry(bot_id.to_string())
            .or_insert_with(|| (VecDeque::with_capacity(256), HashSet::with_capacity(256)));
        if set.contains(&update_id) {
            return false;
        }
        if persisted_last_update_id > 0 && update_id <= persisted_last_update_id {
            if !allow_out_of_order {
                return false;
            }
            if persisted_last_update_id.saturating_sub(update_id) > WEBHOOK_OUT_OF_ORDER_WINDOW {
                return false;
            }
        }
        set.insert(update_id);
        order.push_back(update_id);
        while order.len() > MAX_TRACKED_UPDATES_PER_BOT {
            if let Some(evicted) = order.pop_front() {
                set.remove(&evicted);
            }
        }
        true
    }

    /// 读取指定 Bot × 私聊用户的最近多轮 AI 对话上下文（最多 6 条，用于连续追问记忆）。
    pub fn get_ai_history(&self, bot_id: &str, chat_id: i64) -> Vec<(bool, String)> {
        if bot_id.is_empty() || chat_id == 0 {
            return Vec::new();
        }
        let map = self.ai_memory.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&(bot_id.to_string(), chat_id))
            .map(|dq| dq.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 写入一条 Bot 私聊多轮上下文记录（有界：单会话最多 6 条、单条上限 400 字、全局上限 2000 会话）。
    pub fn push_ai_turn(&self, bot_id: &str, chat_id: i64, outgoing: bool, text: &str) {
        let clean: String = text.trim().chars().take(400).collect();
        if bot_id.is_empty() || chat_id == 0 || clean.is_empty() {
            return;
        }
        let mut map = self.ai_memory.lock().unwrap_or_else(|e| e.into_inner());
        let key = (bot_id.to_string(), chat_id);
        if !map.contains_key(&key) && map.len() >= 2000 {
            // 有界淘汰避免内存无限增长
            let drop_keys: Vec<(String, i64)> = map.keys().take(400).cloned().collect();
            for k in drop_keys {
                map.remove(&k);
            }
        }
        let dq = map.entry(key).or_insert_with(|| VecDeque::with_capacity(6));
        if dq.len() >= 6 {
            dq.pop_front();
        }
        dq.push_back((outgoing, clean));
    }

    /// 检查并登记「单 Bot × 单会话 × 单规则」防刷屏冷却期：
    /// - 返回 `true` 表示允许本次回复（并立即写入下一次解禁时间戳 `now_ts + cooldown_secs`）；
    /// - 返回 `false` 表示仍在冷却期内，应静默跳过重复回复。
    pub fn check_and_mark_rule_cooldown(
        &self,
        bot_id: &str,
        chat_id: i64,
        rule_id: &str,
        cooldown_secs: u64,
        now_ts: i64,
    ) -> bool {
        let cd = cooldown_secs.min(86_400);
        if cd == 0 || chat_id == 0 || rule_id.trim().is_empty() {
            return true;
        }
        let mut map = self
            .rule_cooldowns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.len() > 20_000 {
            map.retain(|_, &mut exp| exp > now_ts);
            if map.len() > 20_000 {
                map.clear();
            }
        }
        let key = (bot_id.to_string(), chat_id, rule_id.to_string());
        if let Some(&expires_at) = map.get(&key) {
            if now_ts < expires_at {
                return false;
            }
        }
        map.insert(key, now_ts + cd as i64);
        true
    }

    /// 10 秒有界滑窗群防炸群频控检测：同一用户（正 UID）或外部马甲频道（负 `sender_chat_id`）
    /// 在 10 秒内发送条数超过 `max_msgs_per_10s` 时返回 `true`。
    pub fn check_group_antiflood(
        &self,
        bot_id: &str,
        chat_id: i64,
        actor_id: i64,
        max_msgs_per_10s: u32,
        now_ts: i64,
    ) -> bool {
        if max_msgs_per_10s == 0 || chat_id == 0 || actor_id == 0 {
            return false;
        }
        let threshold = max_msgs_per_10s.clamp(2, 30) as usize;
        let cutoff = now_ts - 10;
        let mut map = self
            .flood_windows
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.len() > 2000 {
            map.retain(|_, q| q.back().copied().unwrap_or(0) >= cutoff);
            if map.len() > 2000 {
                map.clear();
            }
        }
        let q = map
            .entry((bot_id.to_string(), chat_id, actor_id))
            .or_default();
        while let Some(&front) = q.front() {
            if front < cutoff {
                q.pop_front();
            } else {
                break;
            }
        }
        q.push_back(now_ts);
        q.len() > threshold
    }

    /// 绑定持久化存储实例，使所有 Bot 双向对话自动落盘留存（跨重启不丢失）。
    pub fn attach_storage(&self, storage: Arc<Storage>) {
        let mut guard = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(storage);
    }

    pub fn record_event(&self, ev: BotActivityEvent) {
        const MAX_EVENTS_PER_BOT: usize = 100;
        let persist_msg = if ev.chat_id != 0
            && ev.kind != "agent_reply"
            && matches!(
                ev.kind.as_str(),
                "message"
                    | "callback"
                    | "reply"
                    | "ai_reply"
                    | "manual"
                    | "admin_reply"
                    | "business_owner"
                    | "relay"
                    | "payment"
                    | "join_request"
                    | "business_in"
                    | "business_out"
                    | "off_hours"
            )
        {
            let norm_kind = match ev.kind.as_str() {
                "reply" | "off_hours" => "auto_reply",
                "manual" | "business_out" | "admin_reply" | "business_owner" | "relay" => {
                    "agent_reply"
                }
                "business_in" => "message",
                other => other,
            };
            let body = if !ev.text.trim().is_empty() {
                ev.text.clone()
            } else {
                ev.note.clone()
            };
            let media_lbl = match ev.chat_type.as_str() {
                "photo" => "图片".to_string(),
                "document" => "附件".to_string(),
                "poll" => "投票".to_string(),
                _ => String::new(),
            };
            Some(crate::models::BotChatMessageRecord {
                id: ev.id.clone(),
                bot_id: ev.bot_id.clone(),
                chat_id: ev.chat_id,
                chat_title: ev.sender_name.clone(),
                username: ev.username.clone(),
                direction: ev.direction.clone(),
                sender_name: if ev.direction == "out" {
                    if norm_kind == "ai_reply" {
                        "Bot AI 客服".to_string()
                    } else if norm_kind == "auto_reply" {
                        "Bot 自动回复".to_string()
                    } else if ev.kind == "admin_reply" {
                        "客服群代回".to_string()
                    } else if ev.kind == "business_owner" {
                        "商业号主".to_string()
                    } else {
                        "人工坐席".to_string()
                    }
                } else {
                    ev.sender_name.clone()
                },
                kind: norm_kind.to_string(),
                text: body,
                media_label: media_lbl,
                tg_message_id: if ev.message_id > 0 {
                    Some(ev.message_id)
                } else {
                    None
                },
                read: ev.direction == "out",
                created_at: ev.created_at.clone(),
            })
        } else {
            None
        };

        let seq = self.event_seq.fetch_add(1, Ordering::Relaxed);
        {
            let mut guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
            let q = guard.entry(ev.bot_id.clone()).or_default();
            q.push_front((seq, ev));
            while q.len() > MAX_EVENTS_PER_BOT {
                q.pop_back();
            }
        }

        if let Some(record) = persist_msg {
            let st_opt = self
                .storage
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(st) = st_opt {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || {
                        let _ = st.append_bot_chat_message(record);
                    });
                } else {
                    let _ = st.append_bot_chat_message(record);
                }
            }
        }
    }

    pub fn list_events(&self, bot_id: &str) -> Vec<BotActivityEvent> {
        let guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(bot_id)
            .map(|q| q.iter().map(|(_, e)| e.clone()).collect())
            .unwrap_or_default()
    }

    /// 跨多 Bot 聚合实时活动流（严格按授权 `allowed_bot_ids` 隔离，并按单调写入序号倒序归并）。
    pub fn list_all_events(
        &self,
        allowed_bot_ids: &HashSet<String>,
        kind: Option<&str>,
        direction: Option<&str>,
        q: Option<&str>,
        limit: usize,
    ) -> Vec<BotActivityEvent> {
        if allowed_bot_ids.is_empty() {
            return Vec::new();
        }
        let kind_f = kind.map(str::trim).filter(|s| !s.is_empty() && *s != "all");
        let dir_f = direction
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all");
        let q_lower = q
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase());
        let cap = limit.clamp(1, 200);
        let guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        let mut merged: Vec<(u64, BotActivityEvent)> = Vec::new();
        for (bid, dq) in guard.iter() {
            if !allowed_bot_ids.contains(bid) {
                continue;
            }
            for (seq, ev) in dq.iter() {
                if let Some(kf) = kind_f {
                    let matched = if kf == "business" {
                        ev.kind == "business"
                            || ev.kind == "business_owner"
                            || !ev.business_connection_id.is_empty()
                    } else {
                        ev.kind == kf
                    };
                    if !matched {
                        continue;
                    }
                }
                if let Some(df) = dir_f {
                    if ev.direction != df {
                        continue;
                    }
                }
                if let Some(ref ql) = q_lower {
                    let hit = ev.text.to_lowercase().contains(ql)
                        || ev.sender_name.to_lowercase().contains(ql)
                        || ev.username.to_lowercase().contains(ql)
                        || ev.note.to_lowercase().contains(ql)
                        || ev.business_connection_id.to_lowercase().contains(ql)
                        || ev.chat_id.to_string().contains(ql);
                    if !hit {
                        continue;
                    }
                }
                merged.push((*seq, ev.clone()));
            }
        }
        merged.sort_by(|a, b| b.0.cmp(&a.0));
        merged.truncate(cap);
        merged.into_iter().map(|(_, ev)| ev).collect()
    }

    pub fn clear_events(&self, bot_id: &str) {
        let mut guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(bot_id);
    }

    /// 彻底停止指定 Bot 轮询并清理其全部进程内运行态缓存（事件流、AI 多轮记忆、规则冷却与 10s 防刷屏滑窗），
    /// 防止频繁轮换或删除 Bot 后在内存中遗留僵尸缓存条目。
    pub fn purge_bot_runtime_state(&self, bot_id: &str) {
        self.stop_bot(bot_id);
        {
            let mut guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(bot_id);
        }
        {
            let mut guard = self
                .flood_windows
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|(bid, _, _), _| bid != bot_id);
        }
        {
            let mut guard = self
                .rule_cooldowns
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|(bid, _, _), _| bid != bot_id);
        }
        {
            let mut guard = self.ai_memory.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|(bid, _), _| bid != bot_id);
        }
        {
            let mut guard = self
                .processed_updates
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.remove(bot_id);
        }
        {
            let mut guard = self
                .pending_captchas
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|(bid, _, _), _| bid != bot_id);
        }
        {
            let mut guard = self
                .consumed_captchas
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|(bid, _, _), _| bid != bot_id);
        }
        {
            let mut guard = self
                .revoked_captcha_users
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|(bid, _, _), _| bid != bot_id);
        }
        {
            let mut guard = self
                .processed_payment_charges
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.remove(bot_id);
        }
    }

    /// 登记一张新成员入群验证待通过卡片（有界 4096 条），并在成员合法重入群时清除旧作废标记。
    pub fn register_pending_captcha(
        &self,
        bot_id: &str,
        chat_id: i64,
        user_id: i64,
        msg_id: i64,
        expires_at_ts: i64,
    ) {
        if bot_id.is_empty() || chat_id >= 0 || user_id <= 0 {
            return;
        }
        let now_ts = chrono::Utc::now().timestamp();
        {
            let mut revoked = self
                .revoked_captcha_users
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            revoked.remove(&(bot_id.to_string(), chat_id, user_id));
        }
        let mut pending = self
            .pending_captchas
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.len() >= 4096 {
            pending.retain(|_, (_, exp)| *exp >= now_ts);
            if pending.len() >= 4096 {
                pending.clear();
            }
        }
        pending.insert((bot_id.to_string(), chat_id, user_id), (msg_id, expires_at_ts));
    }

    /// 当群防广告对成员执行禁言/封禁处罚时，立即作废其任何待验证或历史入群验证卡，
    /// 彻底杜绝被反垃圾禁言的用户通过回点旧入群验证按钮「自助解禁」绕过处罚。
    pub fn revoke_pending_captcha(&self, bot_id: &str, chat_id: i64, user_id: i64, now_ts: i64) {
        if bot_id.is_empty() || chat_id >= 0 || user_id <= 0 {
            return;
        }
        let key = (bot_id.to_string(), chat_id, user_id);
        let removed_mid = {
            let mut pending = self
                .pending_captchas
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.remove(&key).map(|(mid, _)| mid).unwrap_or(0)
        };
        if removed_mid > 0 {
            let mut consumed = self
                .consumed_captchas
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if consumed.len() >= 4096 {
                consumed.retain(|_, ts| now_ts.saturating_sub(*ts) < 86_400);
                if consumed.len() >= 4096 {
                    consumed.clear();
                }
            }
            consumed.insert((bot_id.to_string(), chat_id, removed_mid), now_ts);
        }
        let mut revoked = self
            .revoked_captcha_users
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if revoked.len() >= 4096 {
            revoked.retain(|_, ts| now_ts.saturating_sub(*ts) < 86_400);
            if revoked.len() >= 4096 {
                revoked.clear();
            }
        }
        revoked.insert(key, now_ts);
    }

    /// 原子校验并一次性核销入群真人验证回调：
    /// 1. 要求 `captcha_enabled == true` 且回调所在实际群 ID == 载荷 `expected_chat_id` 且点击人 == `target_uid`；
    /// 2. 拒绝已核销（单次有效）、已被反垃圾作废、非最新验证卡或超时过期的验证按钮（即便旧卡删帖失败也绝不可沦为永久自助解禁后门）；
    /// 3. 若进程刚重启导致内存未缓存 pending 记录，仅在消息自身时间戳处于有效验证窗内且未作废/未核销时放行并立即记录单次核销。
    #[allow(clippy::too_many_arguments)]
    pub fn consume_captcha_verification(
        &self,
        bot_id: &str,
        expected_chat_id: i64,
        actual_chat_id: i64,
        target_uid: i64,
        clicker_uid: i64,
        cb_msg_id: i64,
        cb_msg_date_ts: i64,
        timeout_mins: u64,
        now_ts: i64,
        captcha_enabled: bool,
    ) -> Result<(), &'static str> {
        if !captcha_enabled {
            return Err("⚠️ 当前群组未开启入群真人验证");
        }
        if actual_chat_id != expected_chat_id || expected_chat_id >= 0 {
            return Err("⚠️ 验证卡片与当前群组不匹配");
        }
        if clicker_uid <= 0 || clicker_uid != target_uid {
            return Err("⚠️ 此验证按钮仅限刚入群的新成员本人点击！");
        }
        let user_key = (bot_id.to_string(), expected_chat_id, target_uid);
        if cb_msg_id > 0 {
            let consumed = self
                .consumed_captchas
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if consumed.contains_key(&(bot_id.to_string(), expected_chat_id, cb_msg_id)) {
                return Err("ℹ️ 该验证卡片已使用或已失效");
            }
        }
        {
            let revoked = self
                .revoked_captcha_users
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(&revoked_at) = revoked.get(&user_key) {
                if cb_msg_date_ts <= 0 || cb_msg_date_ts <= revoked_at {
                    return Err("⚠️ 该验证卡片已作废，请联系群管理员");
                }
            }
        }
        let window_secs = (normalize_group_captcha_timeout_mins(timeout_mins) as i64) * 60 + 60;
        {
            let mut pending = self
                .pending_captchas
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(&(pending_mid, expires_at)) = pending.get(&user_key) {
                if cb_msg_id > 0 && pending_mid > 0 && cb_msg_id != pending_mid {
                    return Err("⚠️ 该验证卡片已过期，请点击最新发送的验证按钮");
                }
                if now_ts > expires_at {
                    pending.remove(&user_key);
                    return Err("⏰ 验证卡片已超时失效，请联系群管理员");
                }
                pending.remove(&user_key);
            } else {
                // 进程重启兜底：仅放行消息发送时间处于有效期内的鲜活验证卡，阻断历史残留按钮被当作解禁后门重放
                if cb_msg_date_ts <= 0
                    || cb_msg_date_ts > now_ts + 300
                    || now_ts.saturating_sub(cb_msg_date_ts) > window_secs
                {
                    return Err("⏰ 验证卡片已超时或失效，请联系群管理员");
                }
            }
        }
        if cb_msg_id > 0 {
            let mut consumed = self
                .consumed_captchas
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if consumed.len() >= 4096 {
                consumed.retain(|_, ts| now_ts.saturating_sub(*ts) < 86_400);
                if consumed.len() >= 4096 {
                    consumed.clear();
                }
            }
            consumed.insert((bot_id.to_string(), expected_chat_id, cb_msg_id), now_ts);
        }
        Ok(())
    }

    /// 当 `restrictChatMember` 临时网络/权限失败时回滚单次核销，允许管理员补权后新成员再次点击完成验证。
    pub fn restore_captcha_after_rpc_failure(
        &self,
        bot_id: &str,
        chat_id: i64,
        user_id: i64,
        cb_msg_id: i64,
        expires_at_ts: i64,
    ) {
        if cb_msg_id > 0 {
            let mut consumed = self
                .consumed_captchas
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            consumed.remove(&(bot_id.to_string(), chat_id, cb_msg_id));
        }
        let now_ts = chrono::Utc::now().timestamp();
        if !bot_id.is_empty() && chat_id < 0 && user_id > 0 && expires_at_ts > now_ts {
            let mut pending = self
                .pending_captchas
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.insert((bot_id.to_string(), chat_id, user_id), (cb_msg_id, expires_at_ts));
        }
    }

    /// 原子认领 Stars `telegram_payment_charge_id`（有界 1024 条/Bot 滑动去重窗），
    /// 防止 Webhook 重试或轮询/Webhook 切换时对同一笔已支付订单重复发货或重复投递 `bot_payment` 事件。
    pub fn try_claim_payment_charge(&self, bot_id: &str, charge_id: &str) -> bool {
        const MAX_CHARGES_PER_BOT: usize = 1024;
        let cid = charge_id.trim();
        if bot_id.is_empty() || cid.is_empty() {
            return true;
        }
        let mut map = self
            .processed_payment_charges
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (order, set) = map
            .entry(bot_id.to_string())
            .or_insert_with(|| (VecDeque::with_capacity(64), HashSet::with_capacity(64)));
        if set.contains(cid) {
            return false;
        }
        set.insert(cid.to_string());
        order.push_back(cid.to_string());
        while order.len() > MAX_CHARGES_PER_BOT {
            if let Some(evicted) = order.pop_front() {
                set.remove(&evicted);
            }
        }
        true
    }

    /// 当远程编辑或撤回某条 Bot 已发消息成功后，同步更新内存事件流展示状态。
    pub fn patch_event_by_message_id(
        &self,
        bot_id: &str,
        message_id: i64,
        new_text: Option<&str>,
        deleted: bool,
    ) {
        if message_id <= 0 {
            return;
        }
        let mut guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(q) = guard.get_mut(bot_id) {
            for (_, ev) in q.iter_mut() {
                if ev.direction == "out" && ev.message_id == message_id {
                    if deleted {
                        ev.note = format!("{} · [已远程撤回]", ev.note);
                        ev.message_id = 0;
                    } else if let Some(t) = new_text {
                        ev.text = t.chars().take(400).collect();
                        if !ev.note.contains("[已编辑]") {
                            ev.note = format!("{} · [已编辑]", ev.note);
                        }
                    }
                }
            }
        }
    }

    pub fn active_count(&self) -> usize {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        guard.values().filter(|t| !t.is_cancelled()).count()
    }

    pub fn is_running(&self, bot_id: &str) -> bool {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(bot_id)
            .is_some_and(|tok| !tok.is_cancelled())
    }

    pub fn stop_bot(&self, bot_id: &str) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tok) = guard.remove(bot_id) {
            tok.cancel();
        }
    }

    pub fn stop_all(&self) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        for (_, tok) in guard.drain() {
            tok.cancel();
        }
    }

    /// 核对当前运行中的 Bot 长轮询协程与持久化存储记录：
    /// 若某 Bot 在备份恢复/跨库迁移后已被移除、`polling_enabled == false`、Token 为空、状态为 `"Token异常"`，
    /// 或已激活远程 `webhook_url`（避免触发 `409 Conflict`），立即停止该幽灵轮询协程。
    pub fn reconcile_with_storage(&self, storage: &Storage) -> usize {
        let Ok(bots) = storage.list_managed_bots() else {
            return 0;
        };
        let keep_running: HashSet<String> = bots
            .into_iter()
            .filter(|b| {
                b.polling_enabled
                    && !b.token.trim().is_empty()
                    && b.status != "Token异常"
                    && b.webhook_url.trim().is_empty()
            })
            .map(|b| b.id)
            .collect();
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let stale_ids: Vec<String> = guard
            .keys()
            .filter(|id| !keep_running.contains(*id))
            .cloned()
            .collect();
        let mut stopped = 0usize;
        for id in stale_ids {
            if let Some(tok) = guard.remove(&id) {
                tok.cancel();
                stopped += 1;
            }
        }
        stopped
    }

    pub fn start_bot(
        self: &Arc<Self>,
        storage: Arc<Storage>,
        bot_id: String,
        shutdown_cancel: CancellationToken,
    ) {
        let child = shutdown_cancel.child_token();
        {
            let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = guard.insert(bot_id.clone(), child.clone()) {
                prev.cancel();
            }
        }
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            run_single_bot_polling_loop(storage, bot_id.clone(), child.clone()).await;
            let mut guard = mgr.active.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(&bot_id)
                .is_some_and(|cur| cur.is_cancelled() || std::ptr::eq(cur, &child))
            {
                guard.remove(&bot_id);
            }
        });
    }

    /// 服务启动时自动恢复所有 `polling_enabled == true` 且非 `"Token异常"` 的托管 Bot。
    pub fn start_enabled_bots_on_boot(
        self: &Arc<Self>,
        storage: Arc<Storage>,
        shutdown_cancel: CancellationToken,
    ) {
        self.attach_storage(Arc::clone(&storage));
        let Ok(bots) = storage.list_managed_bots() else {
            return;
        };
        let mut started = 0usize;
        for b in bots {
            if b.polling_enabled
                && !b.token.trim().is_empty()
                && b.status != "Token异常"
                && b.webhook_url.trim().is_empty()
            {
                self.start_bot(Arc::clone(&storage), b.id, shutdown_cancel.clone());
                started += 1;
            }
        }
        if started > 0 {
            info!("多 Bot 托管引擎已自动启动 {started} 个常驻长轮询 Bot");
        }
    }
}

/// 复用全站权威 AI 知识库检索引擎（`select_relevant_kb_entries_for_categories`）为 Bot AI 兜底回复构建上下文：
/// 完整支持 `always_include` 全局红线常驻、多产品线分类白名单隔离、中/日/韩 2-gram 与多语种分词检索及优先级排序，
/// 未命中任何相关条目时不注入无关噪音。
pub(crate) fn build_bot_kb_context(
    storage: &Storage,
    kb_categories: &[String],
    incoming_text: &str,
) -> String {
    let Ok(all_kb) = storage.list_kb_entries() else {
        return String::new();
    };
    let matched = crate::notify::select_relevant_kb_entries_for_categories(
        &all_kb,
        incoming_text,
        kb_categories,
        6,
    );
    crate::notify::format_kb_context(&matched)
}

async fn run_single_bot_polling_loop(
    storage: Arc<Storage>,
    bot_id: String,
    cancel: CancellationToken,
) {
    debug!("启动 Bot 长轮询协程: {bot_id}");
    let mut backoff_secs = 2u64;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let bot = match storage.get_managed_bot(&bot_id) {
            Ok(Some(b))
                if b.polling_enabled
                    && !b.token.trim().is_empty()
                    && b.webhook_url.trim().is_empty() =>
            {
                b
            }
            _ => break,
        };
        let settings = storage.get_settings().unwrap_or_default();
        let offset = if bot.last_update_id > 0 {
            bot.last_update_id + 1
        } else {
            0
        };
        let payload = json!({
            "offset": offset,
            "timeout": 20,
            "limit": 50,
            "allowed_updates": ["message", "edited_message", "channel_post", "callback_query", "my_chat_member", "chat_join_request", "inline_query", "pre_checkout_query", "business_connection", "business_message"],
        });

        let poll_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            r = call_bot_api(&settings, &bot.token, "getUpdates", payload, 30) => r,
        };

        match poll_res {
            Ok(Value::Array(updates)) => {
                backoff_secs = 2;
                if bot.status != "正常" || !bot.last_error.is_empty() {
                    let _ = storage.update_managed_bot_in_place(&bot_id, |b| {
                        b.status = "正常".to_string();
                        b.last_error.clear();
                    });
                }
                if updates.is_empty() {
                    continue;
                }
                process_bot_updates_batch_with_mode(
                    &storage, &bot, &settings, &updates, &cancel, false,
                )
                .await;
            }
            Ok(_) => {}
            Err(err) => {
                if err.code == 409 {
                    warn!(
                        "Bot {} 触发 409 Webhook 冲突，已自动暂停长轮询",
                        bot.display_label()
                    );
                    let _ = storage.update_managed_bot_in_place(&bot_id, |b| {
                        b.polling_enabled = false;
                        b.last_error = "检测到已配置 Webhook 或存在其他轮询实例（409 Conflict），已自动暂停托管；请先清空 Webhook 后再开启".to_string();
                        b.updated_at = now_str();
                    });
                    break;
                }
                if err.code == 401 {
                    warn!("Bot {} Token 失效 (401)，已自动暂停长轮询", bot.display_label());
                    let _ = storage.update_managed_bot_in_place(&bot_id, |b| {
                        b.polling_enabled = false;
                        b.status = "Token异常".to_string();
                        b.last_error = format!("Bot Token 无效或已被吊销 ({})", err.description);
                        b.updated_at = now_str();
                    });
                    break;
                }
                let wait = err.retry_after.unwrap_or(backoff_secs).clamp(2, 60);
                backoff_secs = (backoff_secs * 2).min(30);
                let err_msg = err.description.clone();
                let _ = storage.update_managed_bot_in_place(&bot_id, |b| {
                    b.last_error = err_msg;
                });
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                }
            }
        }
    }
    debug!("Bot 长轮询协程已退出: {bot_id}");
}

/// 常量时间比对 Telegram Webhook `X-Telegram-Bot-Api-Secret-Token` 请求头（防止时序侧信道攻击与空密钥绕过）。
pub fn verify_bot_webhook_secret(expected: &str, provided: Option<&str>) -> bool {
    let exp = expected.trim();
    if exp.is_empty() {
        return false;
    }
    let Some(got) = provided.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let a = exp.as_bytes();
    let b = got.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 统一处理一批 Telegram Bot `Update` 事件（兼容长轮询与自托管 Webhook）：
/// 默认依据 `bot.webhook_url` 自动识别是否允许 Webhook 乱序窗口；显式入口推荐使用 [`process_bot_updates_batch_with_mode`]。
#[cfg(test)]
pub async fn process_bot_updates_batch(
    storage: &Arc<Storage>,
    bot: &ManagedBotRecord,
    settings: &AppSettings,
    updates: &[Value],
    cancel: &CancellationToken,
) {
    let allow_out_of_order = !bot.webhook_url.trim().is_empty();
    process_bot_updates_batch_with_mode(storage, bot, settings, updates, cancel, allow_out_of_order)
        .await;
}

/// 统一执行群聊常规消息的防广告/违禁词与防炸群频控守护：
/// - 豁免群主、群管、本群匿名管理与关联官方频道，同时精准拦截外部马甲频道与内联按钮广告卡；
/// - 触发反垃圾处罚时同步作废该成员的入群验证卡，防止被禁言后回点旧验证按钮自助解禁。
/// 返回 `(enforced, extra_sent_messages)`。
async fn enforce_bot_group_antispam_message(
    storage: &Arc<Storage>,
    bot: &ManagedBotRecord,
    settings: &AppSettings,
    bot_id: &str,
    msg: &Value,
) -> (bool, u64) {
    let Some(chat) = msg.get("chat") else {
        return (false, 0);
    };
    let chat_id = chat.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    let chat_type = chat
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("private");
    if chat_id >= 0 || !matches!(chat_type, "group" | "supergroup") {
        return (false, 0);
    }
    if !bot.group_antispam_enabled && bot.group_antiflood_max_msgs == 0 {
        return (false, 0);
    }

    let from_obj = msg.get("from");
    let first_name = from_obj
        .and_then(|u| u.get("first_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = chat
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let username = from_obj
        .and_then(|u| u.get("username"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let incoming_text = msg
        .get("text")
        .or_else(|| msg.get("caption"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let incoming_thread_id = extract_incoming_forum_thread_id(msg);
    let sender_chat_kind = classify_bot_group_sender_chat(msg, chat_id);
    let from_uid = from_obj
        .and_then(|u| u.get("id"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let msg_id = msg
        .get("message_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let is_forwarded = msg.get("forward_origin").is_some()
        || msg.get("forward_from").is_some()
        || msg.get("forward_from_chat").is_some()
        || msg.get("forward_sender_name").is_some();
    let entity_urls = extract_message_entity_urls(msg, &incoming_text);
    let (effective_sender_name, effective_username, flood_actor_id) = match &sender_chat_kind {
        BotGroupSenderChatKind::ImpersonatingChannel {
            sender_chat_id,
            title: sc_title,
            username: sc_un,
        } => (sc_title.as_str(), sc_un.as_str(), *sender_chat_id),
        _ => (
            if first_name.is_empty() {
                title.as_str()
            } else {
                first_name.as_str()
            },
            username.as_str(),
            from_uid,
        ),
    };
    let mut eval = evaluate_bot_group_antispam_in_chat(
        bot.group_antispam_enabled,
        bot.group_antispam_block_links,
        bot.group_antispam_block_forwards,
        &bot.group_antispam_keywords,
        &bot.group_antispam_whitelist_domains,
        &bot.group_antispam_action,
        &bot.group_antispam_warn_text,
        &bot.username,
        &bot.name,
        &incoming_text,
        is_forwarded,
        &entity_urls,
        effective_sender_name,
        effective_username,
        &title,
        chat_id,
    );
    if !eval.triggered
        && bot.group_antiflood_max_msgs > 0
        && !matches!(sender_chat_kind, BotGroupSenderChatKind::ExemptOfficial)
        && flood_actor_id != 0
        && BotRunnerManager::global().check_group_antiflood(
            bot_id,
            chat_id,
            flood_actor_id,
            bot.group_antiflood_max_msgs,
            chrono::Utc::now().timestamp(),
        )
    {
        let flood_reason = format!(
            "10 秒内连发刷屏超过 {} 条",
            bot.group_antiflood_max_msgs.clamp(2, 30)
        );
        eval.triggered = true;
        eval.reason = flood_reason.clone();
        if !bot.group_antispam_warn_text.trim().is_empty() {
            eval.rendered_warning = render_bot_antispam_warning_template_for_mode(
                &bot.group_antispam_warn_text,
                effective_sender_name,
                effective_username,
                chat_id,
                &bot.name,
                &title,
                &flood_reason,
                "html",
            );
        }
    }
    let should_enforce = if !eval.triggered {
        false
    } else {
        match &sender_chat_kind {
            BotGroupSenderChatKind::ExemptOfficial => false,
            BotGroupSenderChatKind::ImpersonatingChannel { .. } => true,
            BotGroupSenderChatKind::NormalUser => {
                from_uid > 0
                    && !is_bot_chat_admin_or_creator(settings, &bot.token, chat_id, from_uid).await
            }
        }
    };
    if !should_enforce {
        return (false, 0);
    }

    let (deleted, punished, sender_label, actor_uid, actor_un) = match &sender_chat_kind {
        BotGroupSenderChatKind::ImpersonatingChannel {
            sender_chat_id,
            title: sc_title,
            username: sc_un,
        } => {
            let (d, p) = execute_bot_antispam_enforcement_for_sender_chat(
                settings,
                &bot.token,
                chat_id,
                msg_id,
                *sender_chat_id,
                &eval.action,
            )
            .await;
            (d, p, format!("频道马甲:{sc_title}"), *sender_chat_id, sc_un.clone())
        }
        _ => {
            let (d, p) = execute_bot_antispam_enforcement(
                settings,
                &bot.token,
                chat_id,
                msg_id,
                from_uid,
                &eval.action,
            )
            .await;
            if from_uid > 0 && (p || eval.action != "delete") {
                BotRunnerManager::global().revoke_pending_captcha(
                    bot_id,
                    chat_id,
                    from_uid,
                    chrono::Utc::now().timestamp(),
                );
            }
            let lbl = if !first_name.is_empty() {
                first_name.clone()
            } else {
                format!("User {from_uid}")
            };
            (d, p, lbl, from_uid, username.clone())
        }
    };

    let mut extra_sent = 0u64;
    let mut warn_mid = 0i64;
    if !eval.rendered_warning.trim().is_empty() {
        let warn_target = format_bot_chat_target_with_thread(chat_id, incoming_thread_id);
        if let Ok(mid) = send_bot_message(
            settings,
            &bot.token,
            &warn_target,
            &eval.rendered_warning,
            "html",
            None,
            &[],
            true,
            true,
        )
        .await
        {
            extra_sent += 1;
            warn_mid = mid;
            let as_del_mins = bot.group_antispam_warn_auto_delete_mins.min(60);
            if as_del_mins > 0 && warn_mid > 0 {
                crate::scheduler::enqueue_pending_bot_auto_delete(
                    storage,
                    crate::scheduler::PendingBotAutoDelete {
                        bot_id: bot_id.to_string(),
                        chat_target: chat_id.to_string(),
                        message_id: warn_mid,
                        delete_at_ts: chrono::Utc::now().timestamp() + (as_del_mins as i64) * 60,
                        retry_count: 0,
                    },
                );
            }
        }
    }
    BotRunnerManager::global().record_event(BotActivityEvent {
        id: uuid::Uuid::new_v4().to_string(),
        bot_id: bot_id.to_string(),
        direction: "out".to_string(),
        kind: "antispam".to_string(),
        chat_id,
        message_id: warn_mid,
        thread_id: incoming_thread_id.unwrap_or(0),
        group_chat_id: 0,
        sender_user_id: actor_uid,
        chat_type: chat_type.to_string(),
        sender_name: format!("{sender_label} @ {title}"),
        username: actor_un.clone(),
        text: if incoming_text.trim().is_empty() {
            "(转发媒体广告帖)".to_string()
        } else {
            incoming_text.chars().take(300).collect()
        },
        note: format!(
            "{} · {} (删帖:{} / 处罚:{})",
            eval.reason,
            eval.action_label,
            if deleted { "成功" } else { "跳过/无权限" },
            if punished { "已执行" } else { "-" }
        ),
        created_at: now_str(),
        ..Default::default()
    });
    crate::notify::emit_business_event_async(
        Arc::clone(storage),
        "bot_antispam",
        json!({
            "bot_id": bot.id,
            "bot_username": bot.username,
            "chat_id": chat_id,
            "chat_title": title,
            "user_id": actor_uid,
            "sender_name": sender_label,
            "username": actor_un,
            "reason": eval.reason,
            "action": eval.action,
            "deleted": deleted,
            "punished": punished,
            "text": incoming_text.chars().take(300).collect::<String>(),
        }),
    );
    (true, extra_sent)
}

/// 统一处理一批 Telegram Bot `Update` 事件（同时驱动「7×24 长轮询模式」与「自托管 HTTPS Webhook 实时推送模式」）：
/// 通过 `BotRunnerManager::try_claim_update_id` 进程级原子去重，彻底消除并发 Webhook 重复自动回复/重复发货以及乱序丢消息。
pub async fn process_bot_updates_batch_with_mode(
    storage: &Arc<Storage>,
    bot: &ManagedBotRecord,
    settings: &AppSettings,
    updates: &[Value],
    cancel: &CancellationToken,
    allow_out_of_order: bool,
) {
    if updates.is_empty() {
        return;
    }
    BotRunnerManager::global().attach_storage(Arc::clone(storage));
    let bot_id = bot.id.clone();
    let mut live_force_sub_chat = bot.force_sub_chat_id.clone();
    let mut live_admin_forward_chat = bot.admin_forward_chat_id.clone();
    let mut max_uid = bot.last_update_id;
    let mut received_delta = 0u64;
    let mut sent_delta = 0u64;
    let mut hit_rule_ids: Vec<String> = Vec::new();

    for upd in updates {
        if cancel.is_cancelled() {
            break;
        }
        if let Some(uid) = upd.get("update_id").and_then(|v| v.as_i64()) {
            if uid > 0
                && !BotRunnerManager::global().try_claim_update_id(
                    &bot_id,
                    uid,
                    bot.last_update_id,
                    allow_out_of_order,
                )
            {
                continue;
            }
            if uid > max_uid {
                max_uid = uid;
            }
        }

                    // 1. 监听用户拉黑/解封或 Bot 加入/移出群组与频道（新入群/频道自动登记入库）
                    if let Some(mcm) = upd.get("my_chat_member") {
                        let now = now_str();
                        if let Some((sub, is_blocked, note)) =
                            parse_my_chat_member_subscriber(&bot_id, mcm, &now)
                        {
                            let chat_id = sub.chat_id;
                            let chat_type = sub.chat_type.clone();
                            let title = sub.title.clone();
                            let username = sub.username.clone();
                            if is_blocked {
                                let _ = storage.mark_bot_subscriber_blocked(&bot_id, chat_id, true);
                            } else {
                                let _ = storage.upsert_bot_subscriber(sub);
                                let _ = storage.mark_bot_subscriber_blocked(&bot_id, chat_id, false);
                            }
                            BotRunnerManager::global().record_event(BotActivityEvent {
                                id: uuid::Uuid::new_v4().to_string(),
                                bot_id: bot_id.clone(),
                                direction: "in".to_string(),
                                kind: "member".to_string(),
                                chat_id,
                                message_id: 0,
                                thread_id: 0,
                                group_chat_id: if chat_type == "private" { 0 } else { chat_id },
                                sender_user_id: if chat_type == "private" { chat_id } else { 0 },
                                chat_type,
                                sender_name: title,
                                username,
                                text: note.clone(),
                                note,
                                created_at: now,
                                ..Default::default()
                            });
                        }
                        continue;
                    }

                    // 1G. 频道新帖自动化（channel_post）：自动发现频道入库、自动挂载官方 CTA 内联按钮与自动贴 Emoji 反应
                    if let Some(post) = upd.get("channel_post") {
                        let now = now_str();
                        let chat = post.get("chat");
                        let chat_id = chat
                            .and_then(|c| c.get("id"))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        let msg_id = post
                            .get("message_id")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        if chat_id != 0 {
                            let chat_title = chat
                                .and_then(|c| c.get("title"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let chat_username = chat
                                .and_then(|c| c.get("username"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let post_preview: String = post
                                .get("text")
                                .or_else(|| post.get("caption"))
                                .and_then(|v| v.as_str())
                                .map(|s| s.trim().chars().take(120).collect::<String>())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "[频道新帖]".to_string());
                            let _ = storage.upsert_bot_subscriber(BotSubscriberRecord {
                                bot_id: bot_id.clone(),
                                chat_id,
                                chat_type: "channel".to_string(),
                                title: if chat_title.is_empty() {
                                    chat_id.to_string()
                                } else {
                                    chat_title.clone()
                                },
                                username: chat_username.clone(),
                                last_text: post_preview.clone(),
                                start_param: String::new(),
                                tags: Vec::new(),
                                note: String::new(),
                                blocked: false,
                                first_seen_at: now.clone(),
                                last_seen_at: now.clone(),
                            });
                            received_delta += 1;

                            let mut action_notes: Vec<String> = Vec::new();
                            if msg_id > 0 && should_apply_channel_post_auto_buttons(bot, post) {
                                let rendered_ch_btns = render_bot_channel_auto_buttons(
                                    &bot.channel_auto_buttons,
                                    &chat_title,
                                    &bot.name,
                                );
                                if edit_bot_message_reply_markup(
                                    settings,
                                    &bot.token,
                                    chat_id,
                                    msg_id,
                                    &rendered_ch_btns,
                                )
                                .await
                                .is_ok()
                                {
                                    sent_delta += 1;
                                    action_notes.push("已自动挂载官方 CTA 按钮".to_string());
                                }
                            }
                            let react_emoji =
                                normalize_bot_react_emoji(&bot.channel_auto_react_emoji);
                            if msg_id > 0 && !react_emoji.is_empty() {
                                if set_bot_message_reaction(
                                    settings,
                                    &bot.token,
                                    chat_id,
                                    msg_id,
                                    &react_emoji,
                                )
                                .await
                                .is_ok()
                                {
                                    action_notes.push(format!("已贴互动反应 {react_emoji}"));
                                }
                            }
                            BotRunnerManager::global().record_event(BotActivityEvent {
                                id: uuid::Uuid::new_v4().to_string(),
                                bot_id: bot_id.clone(),
                                direction: "in".to_string(),
                                kind: "channel_post".to_string(),
                                chat_id,
                                message_id: msg_id,
                                thread_id: 0,
                                group_chat_id: chat_id,
                                sender_user_id: 0,
                                chat_type: "channel".to_string(),
                                sender_name: if chat_title.is_empty() {
                                    format!("频道 {chat_id}")
                                } else {
                                    chat_title
                                },
                                username: chat_username,
                                text: post_preview,
                                note: if action_notes.is_empty() {
                                    "已自动发现并同步频道".to_string()
                                } else {
                                    action_notes.join(" · ")
                                },
                                created_at: now,
                                ..Default::default()
                            });
                        }
                        continue;
                    }

                    // 1A-0. 防「先发正常消息再编辑夹带外链/违禁词」绕过审计（edited_message 仅在群防广告开启时拦截，绝不误触发自动回复）
                    if let Some(edited_msg) = upd.get("edited_message") {
                        if let Some((
                            chat_id,
                            msg_id,
                            chat_type,
                            chat_title,
                            from_uid,
                            first_name,
                            username,
                            edited_text,
                            sender_chat_kind,
                            eval,
                        )) = evaluate_bot_edited_message_antispam(bot, edited_msg)
                        {
                            let should_enforce = match &sender_chat_kind {
                                BotGroupSenderChatKind::ExemptOfficial => false,
                                BotGroupSenderChatKind::ImpersonatingChannel { .. } => true,
                                BotGroupSenderChatKind::NormalUser => {
                                    from_uid > 0
                                        && !is_bot_chat_admin_or_creator(
                                            &settings,
                                            &bot.token,
                                            chat_id,
                                            from_uid,
                                        )
                                        .await
                                }
                            };
                            if should_enforce {
                                let (deleted, punished, sender_label, actor_uid, actor_un) =
                                    match &sender_chat_kind {
                                        BotGroupSenderChatKind::ImpersonatingChannel {
                                            sender_chat_id,
                                            title: sc_title,
                                            username: sc_un,
                                        } => {
                                            let (d, p) =
                                                execute_bot_antispam_enforcement_for_sender_chat(
                                                    &settings,
                                                    &bot.token,
                                                    chat_id,
                                                    msg_id,
                                                    *sender_chat_id,
                                                    &eval.action,
                                                )
                                                .await;
                                            (
                                                d,
                                                p,
                                                format!("频道马甲:{sc_title}"),
                                                *sender_chat_id,
                                                sc_un.clone(),
                                            )
                                        }
                                        _ => {
                                            let (d, p) = execute_bot_antispam_enforcement(
                                                &settings,
                                                &bot.token,
                                                chat_id,
                                                msg_id,
                                                from_uid,
                                                &eval.action,
                                            )
                                            .await;
                                            if from_uid > 0 && (p || eval.action != "delete") {
                                                BotRunnerManager::global().revoke_pending_captcha(
                                                    &bot_id,
                                                    chat_id,
                                                    from_uid,
                                                    chrono::Utc::now().timestamp(),
                                                );
                                            }
                                            let lbl = if !first_name.is_empty() {
                                                first_name.clone()
                                            } else {
                                                format!("User {from_uid}")
                                            };
                                            (d, p, lbl, from_uid, username.clone())
                                        }
                                    };
                                let mut warn_mid = 0i64;
                                let edit_thread_id = extract_incoming_forum_thread_id(edited_msg);
                                if !eval.rendered_warning.trim().is_empty() {
                                    let warn_target =
                                        format_bot_chat_target_with_thread(chat_id, edit_thread_id);
                                    if let Ok(mid) = send_bot_message(
                                        &settings,
                                        &bot.token,
                                        &warn_target,
                                        &eval.rendered_warning,
                                        "html",
                                        None,
                                        &[],
                                        true,
                                        true,
                                    )
                                    .await
                                    {
                                        sent_delta += 1;
                                        warn_mid = mid;
                                        let as_del_mins =
                                            bot.group_antispam_warn_auto_delete_mins.min(60);
                                        if as_del_mins > 0 && warn_mid > 0 {
                                            crate::scheduler::enqueue_pending_bot_auto_delete(
                                                storage,
                                                crate::scheduler::PendingBotAutoDelete {
                                                    bot_id: bot_id.clone(),
                                                    chat_target: chat_id.to_string(),
                                                    message_id: warn_mid,
                                                    delete_at_ts: chrono::Utc::now().timestamp()
                                                        + (as_del_mins as i64) * 60,
                                                    retry_count: 0,
                                                },
                                            );
                                        }
                                    }
                                }
                                BotRunnerManager::global().record_event(BotActivityEvent {
                                    id: uuid::Uuid::new_v4().to_string(),
                                    bot_id: bot_id.clone(),
                                    direction: "out".to_string(),
                                    kind: "antispam".to_string(),
                                    chat_id,
                                    message_id: warn_mid,
                                    thread_id: edit_thread_id.unwrap_or(0),
                                    group_chat_id: 0,
                                    sender_user_id: actor_uid,
                                    chat_type: chat_type.clone(),
                                    sender_name: format!("{sender_label} @ {chat_title}"),
                                    username: actor_un.clone(),
                                    text: edited_text.chars().take(300).collect(),
                                    note: format!(
                                        "【编辑逃避审计】{} · {} (删帖:{} / 处罚:{})",
                                        eval.reason,
                                        eval.action_label,
                                        if deleted { "成功" } else { "跳过/无权限" },
                                        if punished { "已执行" } else { "-" }
                                    ),
                                    created_at: now_str(),
                                    ..Default::default()
                                });
                                crate::notify::emit_business_event_async(
                                    Arc::clone(&storage),
                                    "bot_antispam",
                                    json!({
                                        "bot_id": bot.id,
                                        "bot_username": bot.username,
                                        "chat_id": chat_id,
                                        "chat_title": chat_title,
                                        "user_id": actor_uid,
                                        "sender_name": sender_label,
                                        "username": actor_un,
                                        "reason": eval.reason,
                                        "action": eval.action,
                                        "edited": true,
                                        "deleted": deleted,
                                        "punished": punished,
                                        "text": edited_text.chars().take(300).collect::<String>(),
                                    }),
                                );
                            }
                        }
                        continue;
                    }

                    // 1A-0.5. 监听 Telegram Business Bot API 7.2+ 商业号接入/断开事件（business_connection）
                    if let Some(bc) = upd.get("business_connection") {
                        if let Some(info) = parse_bot_business_connection(bc) {
                            let status_txt = if !info.is_enabled {
                                "商业号已断开该 Bot 托管"
                            } else if info.can_reply {
                                "商业号已启用托管（允许自动/AI代回私聊）"
                            } else {
                                "商业号已连接（仅只读，未授予回复权限）"
                            };
                            BotRunnerManager::global().record_event(BotActivityEvent {
                                id: uuid::Uuid::new_v4().to_string(),
                                bot_id: bot_id.clone(),
                                direction: "in".to_string(),
                                kind: "business".to_string(),
                                chat_id: info.owner_user_id,
                                message_id: 0,
                                thread_id: 0,
                                group_chat_id: 0,
                                sender_user_id: info.owner_user_id,
                                business_connection_id: info.id.clone(),
                                chat_type: "private".to_string(),
                                sender_name: info.owner_name.clone(),
                                username: info.owner_username.clone(),
                                text: status_txt.to_string(),
                                note: format!(
                                    "Telegram Business 连接 {} · enabled={} · can_reply={}",
                                    info.id, info.is_enabled, info.can_reply
                                ),
                                created_at: now_str(),
                            });
                            crate::notify::emit_business_event_async(
                                Arc::clone(&storage),
                                "bot_business_connection",
                                json!({
                                    "bot_id": bot.id,
                                    "bot_username": bot.username,
                                    "business_connection_id": info.id,
                                    "owner_user_id": info.owner_user_id,
                                    "owner_name": info.owner_name,
                                    "owner_username": info.owner_username,
                                    "is_enabled": info.is_enabled,
                                    "can_reply": info.can_reply,
                                }),
                            );
                        }
                        continue;
                    }

                    // 1A. 监听 Inline Mode 全网内联查询（`@bot 关键词` 随打随发营销卡片）
                    if let Some(iq) = upd.get("inline_query") {
                        let iq_id = iq.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let query_text = iq.get("query").and_then(|v| v.as_str()).unwrap_or("");
                        let from = iq.get("from");
                        let uid = from.and_then(|u| u.get("id")).and_then(|v| v.as_i64()).unwrap_or(0);
                        let first_name = from
                            .and_then(|u| u.get("first_name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let last_name = from
                            .and_then(|u| u.get("last_name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let full_name = format!("{first_name} {last_name}").trim().to_string();
                        let username = from
                            .and_then(|u| u.get("username"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if !iq_id.is_empty() {
                            received_delta += 1;
                            if uid > 0 {
                                let now = now_str();
                                let _ = storage.upsert_bot_subscriber(BotSubscriberRecord {
                                    bot_id: bot_id.clone(),
                                    chat_id: uid,
                                    chat_type: "private".to_string(),
                                    title: if full_name.is_empty() {
                                        format!("User {uid}")
                                    } else {
                                        full_name.clone()
                                    },
                                    username: username.clone(),
                                    last_text: format!("@inline: {}", query_text.chars().take(180).collect::<String>()),
                                    start_param: String::new(),
                                    blocked: false,
                                    first_seen_at: now.clone(),
                                    last_seen_at: now,
                                    ..Default::default()
                                });
                            }
                            let (results, _) = build_inline_query_results_for_user(
                                &bot.inline_articles,
                                &bot.name,
                                query_text,
                                if first_name.is_empty() { &full_name } else { &first_name },
                                &username,
                                uid,
                            );
                            let result_count = results.len();
                            let answer_ok = call_bot_api(
                                &settings,
                                &bot.token,
                                "answerInlineQuery",
                                json!({
                                    "inline_query_id": iq_id,
                                    "results": results,
                                    "cache_time": 15,
                                    "is_personal": true,
                                }),
                                12,
                            )
                            .await
                            .is_ok();
                            if answer_ok && result_count > 0 {
                                sent_delta += 1;
                            }
                            BotRunnerManager::global().record_event(BotActivityEvent {
                                id: uuid::Uuid::new_v4().to_string(),
                                bot_id: bot_id.clone(),
                                direction: "in".to_string(),
                                kind: "inline_query".to_string(),
                                chat_id: uid,
                                message_id: 0,
                                thread_id: 0,
                                group_chat_id: 0,
                                sender_user_id: uid,
                                chat_type: "inline".to_string(),
                                sender_name: if full_name.is_empty() {
                                    format!("User {uid}")
                                } else {
                                    full_name.clone()
                                },
                                username: username.clone(),
                                text: if query_text.trim().is_empty() {
                                    "(空关键词 · 触发默认内联推荐)".to_string()
                                } else {
                                    query_text.chars().take(240).collect()
                                },
                                note: format!(
                                    "Inline 查询 · 返回 {result_count} 张卡片{}",
                                    if answer_ok { "" } else { "（应答失败）" }
                                ),
                                created_at: now_str(),
                                ..Default::default()
                            });
                            crate::notify::emit_business_event_async(
                                storage.clone(),
                                "bot_inline_query",
                                json!({
                                    "bot_id": bot_id,
                                    "bot_username": bot.username,
                                    "user_id": uid,
                                    "sender_name": full_name,
                                    "username": username,
                                    "query": query_text.chars().take(256).collect::<String>(),
                                    "result_count": result_count,
                                }),
                            );
                        }
                        continue;
                    }

                    // 1B. 监听入群/入频道申请（chat_join_request）：支持自动审批 + 无需 /start 立即私聊发送欢迎漏斗 + 自动沉淀 CRM 线索
                    if let Some(cjr) = upd.get("chat_join_request") {
                        let req_chat_id = cjr
                            .get("chat")
                            .and_then(|c| c.get("id"))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        let req_chat_title = cjr
                            .get("chat")
                            .and_then(|c| c.get("title"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let from = cjr.get("from");
                        let user_id = cjr
                            .get("user_chat_id")
                            .and_then(|v| v.as_i64())
                            .or_else(|| from.and_then(|u| u.get("id")).and_then(|v| v.as_i64()))
                            .unwrap_or(0);
                        if req_chat_id != 0 && user_id > 0 {
                            let first_name = from
                                .and_then(|u| u.get("first_name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let last_name = from
                                .and_then(|u| u.get("last_name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let full_name = format!("{first_name} {last_name}").trim().to_string();
                            let username = from
                                .and_then(|u| u.get("username"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let now = now_str();
                            let _ = storage.upsert_bot_subscriber(BotSubscriberRecord {
                                bot_id: bot_id.clone(),
                                chat_id: user_id,
                                chat_type: "private".to_string(),
                                title: if full_name.is_empty() {
                                    format!("User {user_id}")
                                } else {
                                    full_name.clone()
                                },
                                username: username.clone(),
                                last_text: format!("申请加入 {req_chat_title}"),
                                start_param: String::new(),
                                blocked: false,
                                first_seen_at: now.clone(),
                                last_seen_at: now.clone(),
                                ..Default::default()
                            });
                            received_delta += 1;

                            let mut approved = false;
                            if bot.auto_approve_join_requests {
                                if call_bot_api(
                                    &settings,
                                    &bot.token,
                                    "approveChatJoinRequest",
                                    json!({ "chat_id": req_chat_id, "user_id": user_id }),
                                    12,
                                )
                                .await
                                .is_ok()
                                {
                                    approved = true;
                                }
                            }

                            BotRunnerManager::global().record_event(BotActivityEvent {
                                id: uuid::Uuid::new_v4().to_string(),
                                bot_id: bot_id.clone(),
                                direction: "in".to_string(),
                                kind: "join_request".to_string(),
                                chat_id: user_id,
                                message_id: 0,
                                thread_id: 0,
                                group_chat_id: req_chat_id,
                                sender_user_id: user_id,
                                chat_type: "private".to_string(),
                                sender_name: if full_name.is_empty() {
                                    format!("User {user_id}")
                                } else {
                                    full_name.clone()
                                },
                                username: username.clone(),
                                text: format!("申请加入「{req_chat_title}」({req_chat_id})"),
                                note: if approved {
                                    "已自动审批通过".to_string()
                                } else {
                                    "入群申请事件".to_string()
                                },
                                created_at: now_str(),
                                ..Default::default()
                            });
                            crate::notify::emit_business_event_async(
                                Arc::clone(&storage),
                                "bot_join_request",
                                json!({
                                    "bot_id": bot.id,
                                    "bot_username": bot.username,
                                    "bot_name": bot.name,
                                    "chat_id": req_chat_id,
                                    "chat_title": req_chat_title,
                                    "user_id": user_id,
                                    "name": full_name,
                                    "username": username,
                                    "auto_approved": approved,
                                }),
                            );

                            if bot.join_request_auto_crm {
                                let default_tag: String = format!(
                                    "bot:{}",
                                    if !bot.username.is_empty() {
                                        bot.username.as_str()
                                    } else {
                                        bot.name.as_str()
                                    }
                                )
                                .chars()
                                .take(40)
                                .collect();
                                let _ = storage.upsert_leads(&[crate::models::LeadPoolEntry {
                                    user_id,
                                    username: username.clone(),
                                    name: full_name.chars().take(120).collect(),
                                    phone: String::new(),
                                    source_group: req_chat_title.chars().take(120).collect(),
                                    source: "bot_join_request".to_string(),
                                    last_seen_label: "近期活跃".to_string(),
                                    is_premium: false,
                                    tag: default_tag,
                                    status: "replied".to_string(),
                                    note: format!("入群申请自动收录（{}）", bot.display_label()),
                                    follow_up_count: 0,
                                    last_contacted_at: String::new(),
                                    last_variant: String::new(),
                                    created_at: now.clone(),
                                    updated_at: now.clone(),
                                }]);
                                let _ = storage.append_lead_timeline_event(
                                    user_id,
                                    "bot_interact",
                                    "Bot 入群申请自动入池",
                                    &format!("申请加入「{req_chat_title}」"),
                                    &bot.display_label(),
                                );
                            }

                            let jr_photo = {
                                let u = bot.join_request_welcome_photo_url.trim();
                                if u.is_empty() { None } else { Some(u) }
                            };
                            if !bot.join_request_welcome_text.trim().is_empty() || jr_photo.is_some() {
                                let jr_fname = if first_name.is_empty() {
                                    &full_name
                                } else {
                                    &first_name
                                };
                                let rendered = render_bot_welcome_template_with_user_for_mode(
                                    &bot.join_request_welcome_text,
                                    jr_fname,
                                    &username,
                                    req_chat_id,
                                    user_id,
                                    &bot.name,
                                    &req_chat_title,
                                    "html",
                                );
                                let rendered_jr_btns = render_bot_rule_inline_buttons(
                                    &bot.join_request_welcome_buttons,
                                    jr_fname,
                                    &username,
                                    user_id,
                                    &bot.name,
                                    "",
                                    "",
                                );
                                if let Ok(mid) = send_bot_message(
                                    &settings,
                                    &bot.token,
                                    &user_id.to_string(),
                                    &rendered,
                                    "html",
                                    jr_photo,
                                    &rendered_jr_btns,
                                    false,
                                    false,
                                )
                                .await
                                {
                                    sent_delta += 1;
                                    BotRunnerManager::global().record_event(BotActivityEvent {
                                        id: uuid::Uuid::new_v4().to_string(),
                                        bot_id: bot_id.clone(),
                                        direction: "out".to_string(),
                                        kind: "reply".to_string(),
                                        chat_id: user_id,
                                        message_id: mid,
                                        thread_id: 0,
                                        group_chat_id: 0,
                                        sender_user_id: 0,
                                        chat_type: "private".to_string(),
                                        sender_name: full_name.clone(),
                                        username: username.clone(),
                                        text: rendered.chars().take(400).collect(),
                                        note: if jr_photo.is_some() {
                                            "入群申请自动图文私聊欢迎".to_string()
                                        } else {
                                            "入群申请自动私聊欢迎".to_string()
                                        },
                                        created_at: now_str(),
                                        ..Default::default()
                                    });
                                }
                            }
                        }
                        continue;
                    }

                    // 1B-2. 监听普通群升级超级群系统通知（message.migrate_to_chat_id），实时换绑订阅目录 chat_id 防止后续广播 400 失败
                    if let Some(msg) = upd.get("message") {
                        if let Some(new_cid) = msg
                            .get("migrate_to_chat_id")
                            .and_then(|v| v.as_i64())
                            .filter(|&id| id < 0)
                        {
                            let old_cid = msg
                                .get("chat")
                                .and_then(|c| c.get("id"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            if old_cid < 0 && old_cid != new_cid {
                                if let Some(rewritten) = Storage::rewrite_bot_chat_target_if_matches(
                                    &live_force_sub_chat,
                                    old_cid,
                                    new_cid,
                                    false,
                                ) {
                                    live_force_sub_chat = rewritten;
                                }
                                if let Some(rewritten) = Storage::rewrite_bot_chat_target_if_matches(
                                    &live_admin_forward_chat,
                                    old_cid,
                                    new_cid,
                                    true,
                                ) {
                                    live_admin_forward_chat = rewritten;
                                }
                                let st_mig = Arc::clone(&storage);
                                let bid_mig = bot_id.clone();
                                let _ = tokio::task::spawn_blocking(move || {
                                    let _ = st_mig.migrate_bot_subscriber_chat_id(
                                        &bid_mig, old_cid, new_cid,
                                    );
                                })
                                .await;
                            }
                            continue;
                        }
                    }

                    // 1C-0. 群新成员进群真人点击验证门禁（进群即临时禁言，仅本人点击按钮验证通过后解禁并自动清理提示卡）
                    let mut captcha_gated_uids: HashSet<i64> = HashSet::new();
                    if bot.group_captcha_enabled {
                        if let Some(msg) = upd.get("message") {
                            if let Some(members) =
                                msg.get("new_chat_members").and_then(|v| v.as_array())
                            {
                                let grp_chat = msg.get("chat");
                                let grp_id = grp_chat
                                    .and_then(|c| c.get("id"))
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(0);
                                let grp_title = grp_chat
                                    .and_then(|c| c.get("title"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let grp_type = grp_chat
                                    .and_then(|c| c.get("type"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("group")
                                    .to_string();
                                if grp_id < 0 && (grp_type == "group" || grp_type == "supergroup") {
                                    let cap_mins = normalize_group_captcha_timeout_mins(
                                        bot.group_captcha_timeout_mins,
                                    );
                                    for member in members.iter().take(5) {
                                        if member
                                            .get("is_bot")
                                            .and_then(|v| v.as_bool())
                                            .unwrap_or(false)
                                        {
                                            continue;
                                        }
                                        let m_uid = member
                                            .get("id")
                                            .and_then(|v| v.as_i64())
                                            .unwrap_or(0);
                                        if m_uid <= 0 {
                                            continue;
                                        }
                                        if is_bot_chat_admin_or_creator(
                                            &settings, &bot.token, grp_id, m_uid,
                                        )
                                        .await
                                        {
                                            continue;
                                        }
                                        let m_fname = member
                                            .get("first_name")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("新朋友");
                                        let m_uname = member
                                            .get("username")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("");
                                        let muted_ok = call_bot_api(
                                            &settings,
                                            &bot.token,
                                            "restrictChatMember",
                                            json!({
                                                "chat_id": grp_id,
                                                "user_id": m_uid,
                                                "permissions": {
                                                    "can_send_messages": false,
                                                    "can_send_audios": false,
                                                    "can_send_documents": false,
                                                    "can_send_photos": false,
                                                    "can_send_videos": false,
                                                    "can_send_video_notes": false,
                                                    "can_send_voice_notes": false,
                                                    "can_send_polls": false,
                                                    "can_send_other_messages": false,
                                                    "can_add_web_page_previews": false,
                                                },
                                            }),
                                            10,
                                        )
                                        .await
                                        .is_ok();
                                        if !muted_ok {
                                            continue;
                                        }
                                        let (cap_html, cap_btns) = build_group_captcha_card(
                                            &bot.group_captcha_prompt,
                                            m_fname,
                                            &grp_title,
                                            grp_id,
                                            m_uid,
                                            cap_mins,
                                        );
                                        let grp_thread_id = extract_incoming_forum_thread_id(msg);
                                        let grp_send_target =
                                            format_bot_chat_target_with_thread(grp_id, grp_thread_id);
                                        if let Ok(mid) = send_bot_message(
                                            &settings,
                                            &bot.token,
                                            &grp_send_target,
                                            &cap_html,
                                            "html",
                                            None,
                                            &cap_btns,
                                            true,
                                            true,
                                        )
                                        .await
                                        {
                                            sent_delta += 1;
                                            captcha_gated_uids.insert(m_uid);
                                            let cap_expire_ts = chrono::Utc::now().timestamp()
                                                + (cap_mins as i64) * 60;
                                            BotRunnerManager::global().register_pending_captcha(
                                                &bot_id,
                                                grp_id,
                                                m_uid,
                                                mid,
                                                cap_expire_ts + 60,
                                            );
                                            if mid > 0 {
                                                crate::scheduler::enqueue_pending_bot_auto_delete(
                                                    storage,
                                                    crate::scheduler::PendingBotAutoDelete {
                                                        bot_id: bot_id.clone(),
                                                        chat_target: grp_id.to_string(),
                                                        message_id: mid,
                                                        delete_at_ts: cap_expire_ts,
                                                        retry_count: 0,
                                                    },
                                                );
                                            }
                                            BotRunnerManager::global().record_event(
                                                BotActivityEvent {
                                                    id: uuid::Uuid::new_v4().to_string(),
                                                    bot_id: bot_id.clone(),
                                                    direction: "out".to_string(),
                                                    kind: "captcha".to_string(),
                                                    chat_id: grp_id,
                                                    message_id: mid,
                                                    thread_id: grp_thread_id.unwrap_or(0),
                                                    group_chat_id: 0,
                                                    sender_user_id: m_uid,
                                                    chat_type: grp_type.clone(),
                                                    sender_name: format!("{m_fname} @ {grp_title}"),
                                                    username: m_uname.to_string(),
                                                    text: format!(
                                                        "已临时限制新成员 {m_fname} ({m_uid}) 发言，等待点击真人验证"
                                                    ),
                                                    note: format!(
                                                        "入群真人门禁 · {cap_mins} 分钟自动清理提示"
                                                    ),
                                                    created_at: now_str(),
                                                    ..Default::default()
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // 1C. 群新成员入群自动欢迎（new_chat_members，自动跳过 Bot 成员，支持图文欢迎卡）
                    let gw_photo = {
                        let u = bot.group_welcome_photo_url.trim();
                        if u.is_empty() { None } else { Some(u) }
                    };
                    if bot.group_welcome_enabled
                        && (!bot.group_welcome_text.trim().is_empty() || gw_photo.is_some())
                    {
                        if let Some(msg) = upd.get("message") {
                            if let Some(members) =
                                msg.get("new_chat_members").and_then(|v| v.as_array())
                            {
                                let grp_chat = msg.get("chat");
                                let grp_id = grp_chat
                                    .and_then(|c| c.get("id"))
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(0);
                                let grp_title = grp_chat
                                    .and_then(|c| c.get("title"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let grp_type = grp_chat
                                    .and_then(|c| c.get("type"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("group")
                                    .to_string();
                                if grp_id != 0 {
                                    for member in members.iter().take(5) {
                                        if member
                                            .get("is_bot")
                                            .and_then(|v| v.as_bool())
                                            .unwrap_or(false)
                                        {
                                            continue;
                                        }
                                        let m_uid = member
                                            .get("id")
                                            .and_then(|v| v.as_i64())
                                            .unwrap_or(0);
                                        // 已被上方入群真人验证门禁临时禁言的新成员，待其点击通过验证后再补发群欢迎卡，避免双卡刷屏或欢迎未验机器人
                                        if captcha_gated_uids.contains(&m_uid) {
                                            continue;
                                        }
                                        let m_fname = member
                                            .get("first_name")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("新朋友");
                                        let m_uname = member
                                            .get("username")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("");
                                        let rendered = render_bot_welcome_template_with_user_for_mode(
                                            &bot.group_welcome_text,
                                            m_fname,
                                            m_uname,
                                            grp_id,
                                            m_uid,
                                            &bot.name,
                                            &grp_title,
                                            "html",
                                        );
                                        let rendered_gw_btns = render_bot_rule_inline_buttons(
                                            &bot.group_welcome_buttons,
                                            m_fname,
                                            m_uname,
                                            m_uid,
                                            &bot.name,
                                            "",
                                            "",
                                        );
                                        let gw_thread_id = extract_incoming_forum_thread_id(msg);
                                        let gw_send_target =
                                            format_bot_chat_target_with_thread(grp_id, gw_thread_id);
                                        if let Ok(mid) = send_bot_message(
                                            &settings,
                                            &bot.token,
                                            &gw_send_target,
                                            &rendered,
                                            "html",
                                            gw_photo,
                                            &rendered_gw_btns,
                                            false,
                                            false,
                                        )
                                        .await
                                        {
                                            sent_delta += 1;
                                            let gw_del_mins = bot.group_welcome_auto_delete_mins.min(60);
                                            if gw_del_mins > 0 && mid > 0 {
                                                crate::scheduler::enqueue_pending_bot_auto_delete(
                                                    storage,
                                                    crate::scheduler::PendingBotAutoDelete {
                                                        bot_id: bot_id.clone(),
                                                        chat_target: grp_id.to_string(),
                                                        message_id: mid,
                                                        delete_at_ts: chrono::Utc::now().timestamp()
                                                            + (gw_del_mins as i64) * 60,
                                                        retry_count: 0,
                                                    },
                                                );
                                            }
                                            BotRunnerManager::global().record_event(
                                                BotActivityEvent {
                                                    id: uuid::Uuid::new_v4().to_string(),
                                                    bot_id: bot_id.clone(),
                                                    direction: "out".to_string(),
                                                    kind: "reply".to_string(),
                                                    chat_id: grp_id,
                                                    message_id: mid,
                                                    thread_id: gw_thread_id.unwrap_or(0),
                                                    group_chat_id: 0,
                                                    sender_user_id: m_uid,
                                                    chat_type: grp_type.clone(),
                                                    sender_name: m_fname.to_string(),
                                                    username: m_uname.to_string(),
                                                    text: rendered.chars().take(400).collect(),
                                                    note: if gw_photo.is_some() {
                                                        format!("群新成员图文欢迎 · {grp_title}")
                                                    } else {
                                                        format!("群新成员欢迎 · {grp_title}")
                                                    },
                                                    created_at: now_str(),
                                                    ..Default::default()
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // 1C-2. 自动秒删群内进退群/置顶/改名等蓝色系统服务消息（先走完上方欢迎卡片再清理，防大群刷屏）
                    if let Some(msg) = upd.get("message") {
                        let chat_type = msg
                            .get("chat")
                            .and_then(|c| c.get("type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if matches!(chat_type, "group" | "supergroup")
                            && is_bot_group_service_message(msg)
                        {
                            let grp_id = msg
                                .get("chat")
                                .and_then(|c| c.get("id"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let mid = msg
                                .get("message_id")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            if bot.group_delete_service_messages && grp_id != 0 && mid > 0 {
                                let _ = call_bot_api(
                                    &settings,
                                    &bot.token,
                                    "deleteMessage",
                                    json!({ "chat_id": grp_id, "message_id": mid }),
                                    10,
                                )
                                .await;
                            }
                            if should_short_circuit_group_service_message(msg) {
                                continue;
                            }
                        }
                    }

                    // 1D. 自动放行 Telegram Stars 结账预检（pre_checkout_query，必须在 10 秒内应答；拒绝金额 <= 0 或空币种）
                    if let Some(pcq) = upd.get("pre_checkout_query") {
                        if let Some(pcq_id) = pcq.get("id").and_then(|v| v.as_str()) {
                            let body = match validate_stars_pre_checkout_query(pcq) {
                                Ok(()) => json!({
                                    "pre_checkout_query_id": pcq_id,
                                    "ok": true,
                                }),
                                Err(err_msg) => json!({
                                    "pre_checkout_query_id": pcq_id,
                                    "ok": false,
                                    "error_message": err_msg,
                                }),
                            };
                            let _ = call_bot_api(
                                &settings,
                                &bot.token,
                                "answerPreCheckoutQuery",
                                body,
                                8,
                            )
                            .await;
                        }
                        continue;
                    }

                    // 1E. Telegram Stars 付款成交自动发货 + 自动写入 CRM「已转化」+ 出站 bot_payment Webhook
                    if let Some((msg, sp)) = upd
                        .get("message")
                        .and_then(|m| m.get("successful_payment").map(|sp| (m, sp)))
                    {
                        let pay_chat_id = msg
                            .get("chat")
                            .and_then(|c| c.get("id"))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        let from = msg.get("from");
                        let uid = from
                            .and_then(|u| u.get("id"))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(pay_chat_id);
                        let fname = from
                            .and_then(|u| u.get("first_name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let lname = from
                            .and_then(|u| u.get("last_name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let full_name = format!("{fname} {lname}").trim().to_string();
                        let uname = from
                            .and_then(|u| u.get("username"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let currency = sp
                            .get("currency")
                            .and_then(|v| v.as_str())
                            .unwrap_or("XTR")
                            .to_string();
                        let total_amount = sp
                            .get("total_amount")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        let inv_payload = sp
                            .get("invoice_payload")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let charge_id = sp
                            .get("telegram_payment_charge_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if !BotRunnerManager::global().try_claim_payment_charge(&bot_id, &charge_id)
                        {
                            continue;
                        }
                        let now = now_str();
                        if pay_chat_id != 0 {
                            let _ = storage.upsert_bot_subscriber(BotSubscriberRecord {
                                bot_id: bot_id.clone(),
                                chat_id: pay_chat_id,
                                chat_type: "private".to_string(),
                                title: if full_name.is_empty() {
                                    format!("User {uid}")
                                } else {
                                    full_name.clone()
                                },
                                username: uname.clone(),
                                last_text: format!("Stars 支付 {total_amount} {currency} ({inv_payload})"),
                                start_param: String::new(),
                                tags: vec!["Stars付费".to_string()],
                                blocked: false,
                                first_seen_at: now.clone(),
                                last_seen_at: now.clone(),
                                ..Default::default()
                            });
                        }
                        received_delta += 1;
                        BotRunnerManager::global().record_event(BotActivityEvent {
                            id: uuid::Uuid::new_v4().to_string(),
                            bot_id: bot_id.clone(),
                            direction: "in".to_string(),
                            kind: "payment".to_string(),
                            chat_id: pay_chat_id,
                            message_id: 0,
                            thread_id: 0,
                            group_chat_id: 0,
                            sender_user_id: uid,
                            chat_type: "private".to_string(),
                            sender_name: if full_name.is_empty() {
                                format!("User {uid}")
                            } else {
                                full_name.clone()
                            },
                            username: uname.clone(),
                            text: format!("成功支付 {total_amount} {currency} · 商品标识: {inv_payload}"),
                            note: format!("订单号 {charge_id}"),
                            created_at: now.clone(),
                            ..Default::default()
                        });
                        crate::notify::emit_business_event_async(
                            Arc::clone(&storage),
                            "bot_payment",
                            json!({
                                "bot_id": bot.id,
                                "bot_username": bot.username,
                                "bot_name": bot.name,
                                "chat_id": pay_chat_id,
                                "user_id": uid,
                                "sender_name": full_name,
                                "username": uname,
                                "currency": currency,
                                "total_amount": total_amount,
                                "invoice_payload": inv_payload,
                                "charge_id": charge_id,
                            }),
                        );
                        if bot.stars_auto_crm && uid > 0 {
                            let default_tag: String = format!(
                                "bot:{}",
                                if !bot.username.is_empty() {
                                    bot.username.as_str()
                                } else {
                                    bot.name.as_str()
                                }
                            )
                            .chars()
                            .take(40)
                            .collect();
                            let _ = storage.upsert_leads(&[crate::models::LeadPoolEntry {
                                user_id: uid,
                                username: uname.clone(),
                                name: full_name.chars().take(120).collect(),
                                phone: String::new(),
                                source_group: format!("Stars:{inv_payload}").chars().take(120).collect(),
                                source: "bot_stars_payment".to_string(),
                                last_seen_label: "已付费转化".to_string(),
                                is_premium: false,
                                tag: default_tag,
                                status: "converted".to_string(),
                                note: format!(
                                    "Telegram Stars 支付成功: {total_amount} {currency} (payload={inv_payload}, charge={charge_id})"
                                ),
                                follow_up_count: 0,
                                last_contacted_at: now.clone(),
                                last_variant: String::new(),
                                created_at: now.clone(),
                                updated_at: now.clone(),
                            }]);
                            let _ = storage.append_lead_timeline_event(
                                uid,
                                "stars_paid",
                                "Telegram Stars 支付成交",
                                &format!("{total_amount} {currency} · {inv_payload}"),
                                &bot.display_label(),
                            );
                        }
                        if pay_chat_id != 0 && !bot.stars_fulfillment_text.trim().is_empty() {
                            let rendered = render_bot_payment_fulfillment_template_for_mode(
                                &bot.stars_fulfillment_text,
                                if fname.is_empty() { &full_name } else { &fname },
                                &uname,
                                total_amount,
                                &currency,
                                &inv_payload,
                                &charge_id,
                                &bot.name,
                                "html",
                            );
                            let rendered_btns = render_bot_payment_fulfillment_buttons(
                                &bot.stars_fulfillment_buttons,
                                if fname.is_empty() { &full_name } else { &fname },
                                &uname,
                                total_amount,
                                &currency,
                                &inv_payload,
                                &charge_id,
                                &bot.name,
                            );
                            if let Ok(mid) = send_bot_message(
                                &settings,
                                &bot.token,
                                &pay_chat_id.to_string(),
                                &rendered,
                                "html",
                                None,
                                &rendered_btns,
                                false,
                                false,
                            )
                            .await
                            {
                                sent_delta += 1;
                                BotRunnerManager::global().record_event(BotActivityEvent {
                                    id: uuid::Uuid::new_v4().to_string(),
                                    bot_id: bot_id.clone(),
                                    direction: "out".to_string(),
                                    kind: "payment".to_string(),
                                    chat_id: pay_chat_id,
                                    message_id: mid,
                                    thread_id: 0,
                                    group_chat_id: 0,
                                    sender_user_id: 0,
                                    chat_type: "private".to_string(),
                                    sender_name: full_name.clone(),
                                    username: uname.clone(),
                                    text: rendered.chars().take(400).collect(),
                                    note: format!("Stars 成交自动发货 ({total_amount} {currency})"),
                                    created_at: now_str(),
                                    ..Default::default()
                                });
                            }
                        }
                        continue;
                    }

                    // 1F. 双向 Bot 客服工单：管理员/客服在通知群引用回复 Bot 的转接通知卡片时，自动通过 copyMessage 全介质匿名代回原客户
                    if !live_admin_forward_chat.trim().is_empty() {
                        if let Some(msg) = upd.get("message") {
                            let admin_chat = msg.get("chat");
                            let admin_cid = admin_chat
                                .and_then(|c| c.get("id"))
                                .and_then(Value::as_i64)
                                .unwrap_or(0);
                            let admin_cun = admin_chat
                                .and_then(|c| c.get("username"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let admin_mid = msg
                                .get("message_id")
                                .and_then(Value::as_i64)
                                .unwrap_or(0);
                            let admin_thread_id = extract_incoming_forum_thread_id(msg);
                            if admin_mid > 0
                                && matches_admin_forward_chat_strict_thread(
                                    &live_admin_forward_chat,
                                    admin_cid,
                                    admin_cun,
                                    admin_thread_id,
                                )
                            {
                                if let Some(reply_to) = msg.get("reply_to_message") {
                                    if let Some(target_uid) =
                                        extract_admin_handoff_target_chat_id_for_bot(
                                            reply_to,
                                            resolve_bot_user_id(bot.bot_user_id, &bot.token),
                                        )
                                    {
                                        if target_uid != admin_cid {
                                            let agent_name = msg
                                                .get("from")
                                                .and_then(|u| u.get("first_name"))
                                                .and_then(Value::as_str)
                                                .unwrap_or("客服");
                                            let reply_preview = msg
                                                .get("text")
                                                .and_then(Value::as_str)
                                                .or_else(|| {
                                                    msg.get("caption").and_then(Value::as_str)
                                                })
                                                .map(String::from)
                                                .or_else(|| {
                                                    extract_bot_inbound_media_summary(msg)
                                                        .map(|(_, s)| s)
                                                })
                                                .unwrap_or_else(|| "(媒体/附件回复)".to_string());
                                            match relay_bot_message(
                                                &settings,
                                                &bot.token,
                                                &target_uid.to_string(),
                                                &admin_cid.to_string(),
                                                admin_mid,
                                                true,
                                                &[],
                                                false,
                                                false,
                                            )
                                            .await
                                            {
                                                Ok(sent_mid) => {
                                                    sent_delta += 1;
                                                    let _ = set_bot_message_reaction(
                                                        &settings,
                                                        &bot.token,
                                                        admin_cid,
                                                        admin_mid,
                                                        "👍",
                                                    )
                                                    .await;
                                                    BotRunnerManager::global().record_event(
                                                        BotActivityEvent {
                                                            id: uuid::Uuid::new_v4().to_string(),
                                                            bot_id: bot_id.clone(),
                                                            direction: "out".to_string(),
                                                            kind: "admin_reply".to_string(),
                                                            chat_id: target_uid,
                                                            message_id: sent_mid,
                                                            thread_id: 0,
                                                            group_chat_id: 0,
                                                            sender_user_id: 0,
                                                            chat_type: "private".to_string(),
                                                            sender_name: format!(
                                                                "客户 #{target_uid}"
                                                            ),
                                                            username: String::new(),
                                                            text: reply_preview
                                                                .chars()
                                                                .take(400)
                                                                .collect(),
                                                            note: format!(
                                                                "客服群双向工单代回（操作人: {agent_name}）"
                                                            ),
                                                            created_at: now_str(),
                                                            ..Default::default()
                                                        },
                                                    );
                                                }
                                                Err(err) => {
                                                    if err.code == 403 {
                                                        let _ = storage.mark_bot_subscriber_blocked(
                                                            &bot_id,
                                                            target_uid,
                                                            true,
                                                        );
                                                    }
                                                    let err_tip = format!(
                                                        "⚠️ 代回客户 <code>{target_uid}</code> 失败：{}",
                                                        escape_bot_html(&err.description)
                                                    );
                                                    let err_target = format_bot_chat_target_with_thread(
                                                        admin_cid,
                                                        admin_thread_id,
                                                    );
                                                    let _ = send_bot_message(
                                                        &settings,
                                                        &bot.token,
                                                        &err_target,
                                                        &err_tip,
                                                        "html",
                                                        None,
                                                        &[],
                                                        true,
                                                        true,
                                                    )
                                                    .await;
                                                }
                                            }
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // 2. 处理内联按钮点击回调（callback_query）、Telegram Business 商业号来信（business_message）或普通消息（message）
                    let incoming_thread_id = upd
                        .get("message")
                        .or_else(|| upd.get("callback_query").and_then(|c| c.get("message")))
                        .and_then(extract_incoming_forum_thread_id);
                    let (
                        mut is_callback,
                        cb_id_opt,
                        cb_msg_id,
                        inbound_msg_id,
                        chat_obj,
                        from_obj,
                        mut incoming_text,
                        inbound_media,
                        business_conn_id,
                    ) = if let Some(cb) = upd.get("callback_query") {
                        let cb_id = cb
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(String::from);
                        let cb_mid = cb
                            .get("message")
                            .and_then(|m| m.get("message_id"))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        let data = cb
                            .get("data")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let msg_chat = cb.get("message").and_then(|m| m.get("chat"));
                        let from = cb.get("from");
                        (true, cb_id, cb_mid, cb_mid, msg_chat, from, data, None, None)
                    } else if let Some(bmsg) = upd.get("business_message") {
                        let Some(dir) = classify_bot_business_message(bmsg) else {
                            continue;
                        };
                        let mid = bmsg
                            .get("message_id")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        let txt = bmsg
                            .get("text")
                            .or_else(|| bmsg.get("caption"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let media_meta = extract_bot_inbound_media_summary(bmsg);
                        match dir {
                            BotBusinessMessageDirection::OwnerOutgoing {
                                business_connection_id: bcid,
                            } => {
                                // 商业号主本人手动回复客户：记入 AI 多轮上下文并回显动态流，绝不对号主触发自动回复
                                let cust_cid = bmsg
                                    .get("chat")
                                    .and_then(|c| c.get("id"))
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                let preview = if !txt.trim().is_empty() {
                                    txt.clone()
                                } else if let Some((_, ref ml)) = media_meta {
                                    ml.clone()
                                } else {
                                    String::new()
                                };
                                if cust_cid > 0 && !preview.is_empty() {
                                    BotRunnerManager::global().push_ai_turn(
                                        &bot_id, cust_cid, true, &preview,
                                    );
                                    let cust_name = bmsg
                                        .get("chat")
                                        .and_then(|c| c.get("first_name"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                    let cust_un = bmsg
                                        .get("chat")
                                        .and_then(|c| c.get("username"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                    BotRunnerManager::global().record_event(BotActivityEvent {
                                        id: uuid::Uuid::new_v4().to_string(),
                                        bot_id: bot_id.clone(),
                                        direction: "out".to_string(),
                                        kind: "business_owner".to_string(),
                                        chat_id: cust_cid,
                                        message_id: mid,
                                        thread_id: 0,
                                        group_chat_id: 0,
                                        sender_user_id: 0,
                                        business_connection_id: bcid,
                                        chat_type: "private".to_string(),
                                        sender_name: if cust_name.is_empty() {
                                            format!("User {cust_cid}")
                                        } else {
                                            cust_name
                                        },
                                        username: cust_un,
                                        text: preview.chars().take(400).collect(),
                                        note: "商业号主手动回复（已同步 AI 记忆）".to_string(),
                                        created_at: now_str(),
                                    });
                                }
                                continue;
                            }
                            BotBusinessMessageDirection::CustomerInbound {
                                business_connection_id: bcid,
                            } => (
                                false,
                                None,
                                0,
                                mid,
                                bmsg.get("chat"),
                                bmsg.get("from"),
                                txt,
                                media_meta,
                                Some(bcid),
                            ),
                        }
                    } else if let Some(msg) = upd.get("message") {
                        let mid = msg
                            .get("message_id")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        let txt = msg
                            .get("text")
                            .or_else(|| msg.get("caption"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let media_meta = extract_bot_inbound_media_summary(msg);
                        (false, None, 0, mid, msg.get("chat"), msg.get("from"), txt, media_meta, None)
                    } else {
                        continue;
                    };

                    // 2A. 处理群新成员进群真人点击验证按钮（严格校验开启态、同群、本人、未作废、单次有效且未超时，通过后按群默认权限解禁并自动删验证卡）
                    if is_callback {
                        if let Some((cap_chat_id, target_uid)) =
                            parse_group_captcha_callback(&incoming_text)
                        {
                            let clicker_uid = from_obj
                                .and_then(|u| u.get("id"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let actual_chat_id = chat_obj
                                .and_then(|c| c.get("id"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let cb_msg_date_ts = upd
                                .get("callback_query")
                                .and_then(|c| c.get("message"))
                                .and_then(|m| m.get("date"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let now_ts = chrono::Utc::now().timestamp();
                            let cap_mins = normalize_group_captcha_timeout_mins(
                                bot.group_captcha_timeout_mins,
                            );
                            if let Err(reject_msg) =
                                BotRunnerManager::global().consume_captcha_verification(
                                    &bot_id,
                                    cap_chat_id,
                                    actual_chat_id,
                                    target_uid,
                                    clicker_uid,
                                    cb_msg_id,
                                    cb_msg_date_ts,
                                    cap_mins,
                                    now_ts,
                                    bot.group_captcha_enabled,
                                )
                            {
                                if let Some(ref cb_id) = cb_id_opt {
                                    let _ = call_bot_api(
                                        &settings,
                                        &bot.token,
                                        "answerCallbackQuery",
                                        json!({
                                            "callback_query_id": cb_id,
                                            "text": reject_msg,
                                            "show_alert": true,
                                        }),
                                        10,
                                    )
                                    .await;
                                }
                                continue;
                            }
                            let chat_info = call_bot_api(
                                &settings,
                                &bot.token,
                                "getChat",
                                json!({ "chat_id": cap_chat_id }),
                                8,
                            )
                            .await
                            .ok();
                            let unmute_perms =
                                extract_group_default_unmute_permissions(chat_info.as_ref());
                            let unmuted = call_bot_api(
                                &settings,
                                &bot.token,
                                "restrictChatMember",
                                json!({
                                    "chat_id": cap_chat_id,
                                    "user_id": target_uid,
                                    "permissions": unmute_perms,
                                }),
                                10,
                            )
                            .await
                            .is_ok();
                            if !unmuted {
                                let restored_exp = if cb_msg_date_ts > 0 {
                                    cb_msg_date_ts.saturating_add((cap_mins as i64) * 60 + 60)
                                } else {
                                    now_ts.saturating_add((cap_mins as i64) * 60 + 60)
                                };
                                BotRunnerManager::global().restore_captcha_after_rpc_failure(
                                    &bot_id,
                                    cap_chat_id,
                                    target_uid,
                                    cb_msg_id,
                                    restored_exp,
                                );
                            }
                            if let Some(ref cb_id) = cb_id_opt {
                                let _ = call_bot_api(
                                    &settings,
                                    &bot.token,
                                    "answerCallbackQuery",
                                    json!({
                                        "callback_query_id": cb_id,
                                        "text": if unmuted {
                                            "✅ 真人验证通过！欢迎加入本群，现在可以正常发言了"
                                        } else {
                                            "⚠️ 解禁失败，请联系群管理员检查 Bot 权限"
                                        },
                                        "show_alert": !unmuted,
                                    }),
                                    10,
                                )
                                .await;
                            }
                            if unmuted {
                                if cb_msg_id > 0 {
                                    let _ = call_bot_api(
                                        &settings,
                                        &bot.token,
                                        "deleteMessage",
                                        json!({
                                            "chat_id": cap_chat_id,
                                            "message_id": cb_msg_id,
                                        }),
                                        8,
                                    )
                                    .await;
                                }
                                let clicker_name = from_obj
                                    .and_then(|u| u.get("first_name"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("新成员")
                                    .to_string();
                                let clicker_uname = from_obj
                                    .and_then(|u| u.get("username"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let grp_title_s = chat_obj
                                    .and_then(|c| c.get("title"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                BotRunnerManager::global().record_event(BotActivityEvent {
                                    id: uuid::Uuid::new_v4().to_string(),
                                    bot_id: bot_id.clone(),
                                    direction: "in".to_string(),
                                    kind: "captcha".to_string(),
                                    chat_id: cap_chat_id,
                                    message_id: cb_msg_id,
                                    thread_id: 0,
                                    group_chat_id: 0,
                                    sender_user_id: target_uid,
                                    chat_type: "supergroup".to_string(),
                                    sender_name: format!("{clicker_name} @ {grp_title_s}"),
                                    username: clicker_uname.clone(),
                                    text: format!(
                                        "新成员 {clicker_name} ({target_uid}) 通过入群真人验证并解除禁言"
                                    ),
                                    note: "入群真人验证通过".to_string(),
                                    created_at: now_str(),
                                    ..Default::default()
                                });
                                crate::notify::emit_business_event_async(
                                    Arc::clone(&storage),
                                    "bot_captcha_verified",
                                    json!({
                                        "bot_id": bot.id,
                                        "bot_username": bot.username,
                                        "chat_id": cap_chat_id,
                                        "chat_title": grp_title_s,
                                        "user_id": target_uid,
                                        "sender_name": clicker_name,
                                        "username": clicker_uname,
                                    }),
                                );
                                // 若同时开启入群欢迎卡，在成员通过真人验证解禁后再补发正式欢迎卡
                                let gw_photo = {
                                    let u = bot.group_welcome_photo_url.trim();
                                    if u.is_empty() { None } else { Some(u) }
                                };
                                if bot.group_welcome_enabled
                                    && (!bot.group_welcome_text.trim().is_empty()
                                        || gw_photo.is_some())
                                {
                                    let rendered_gw = render_bot_welcome_template_with_user_for_mode(
                                        &bot.group_welcome_text,
                                        &clicker_name,
                                        &clicker_uname,
                                        cap_chat_id,
                                        target_uid,
                                        &bot.name,
                                        &grp_title_s,
                                        "html",
                                    );
                                    let rendered_gw_btns = render_bot_rule_inline_buttons(
                                        &bot.group_welcome_buttons,
                                        &clicker_name,
                                        &clicker_uname,
                                        target_uid,
                                        &bot.name,
                                        "",
                                        "",
                                    );
                                    let gw_target = format_bot_chat_target_with_thread(
                                        cap_chat_id,
                                        incoming_thread_id,
                                    );
                                    if let Ok(gw_mid) = send_bot_message(
                                        &settings,
                                        &bot.token,
                                        &gw_target,
                                        &rendered_gw,
                                        "html",
                                        gw_photo,
                                        &rendered_gw_btns,
                                        false,
                                        false,
                                    )
                                    .await
                                    {
                                        sent_delta += 1;
                                        let gw_del_mins = bot.group_welcome_auto_delete_mins.min(60);
                                        if gw_del_mins > 0 && gw_mid > 0 {
                                            crate::scheduler::enqueue_pending_bot_auto_delete(
                                                storage,
                                                crate::scheduler::PendingBotAutoDelete {
                                                    bot_id: bot_id.clone(),
                                                    chat_target: cap_chat_id.to_string(),
                                                    message_id: gw_mid,
                                                    delete_at_ts: chrono::Utc::now().timestamp()
                                                        + (gw_del_mins as i64) * 60,
                                                    retry_count: 0,
                                                },
                                            );
                                        }
                                        BotRunnerManager::global().record_event(BotActivityEvent {
                                            id: uuid::Uuid::new_v4().to_string(),
                                            bot_id: bot_id.clone(),
                                            direction: "out".to_string(),
                                            kind: "reply".to_string(),
                                            chat_id: cap_chat_id,
                                            message_id: gw_mid,
                                            thread_id: incoming_thread_id.unwrap_or(0),
                                            group_chat_id: 0,
                                            sender_user_id: target_uid,
                                            chat_type: "supergroup".to_string(),
                                            sender_name: clicker_name.clone(),
                                            username: clicker_uname.clone(),
                                            text: rendered_gw.chars().take(400).collect(),
                                            note: format!("验证通过后补发群欢迎 · {grp_title_s}"),
                                            created_at: now_str(),
                                            ..Default::default()
                                        });
                                    }
                                }
                            }
                            continue;
                        }
                    }

                    let is_force_sub_verify_cb =
                        is_callback && incoming_text.trim() == FORCE_SUB_VERIFY_CALLBACK;

                    let Some(chat) = chat_obj else {
                        if let Some(ref cb_id) = cb_id_opt {
                            let _ = call_bot_api(
                                &settings,
                                &bot.token,
                                "answerCallbackQuery",
                                json!({ "callback_query_id": cb_id }),
                                10,
                            )
                            .await;
                        }
                        continue;
                    };
                    let chat_id = chat.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                    if chat_id == 0 {
                        if let Some(ref cb_id) = cb_id_opt {
                            let _ = call_bot_api(
                                &settings,
                                &bot.token,
                                "answerCallbackQuery",
                                json!({ "callback_query_id": cb_id }),
                                10,
                            )
                            .await;
                        }
                        continue;
                    }
                    let chat_type = chat
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("private")
                        .to_string();
                    let force_sub_active = chat_type == "private"
                        && business_conn_id.is_none()
                        && bot.force_sub_enabled
                        && !live_force_sub_chat.trim().is_empty();
                    if is_force_sub_verify_cb && !force_sub_active {
                        if let Some(ref cb_id) = cb_id_opt {
                            let _ = call_bot_api(
                                &settings,
                                &bot.token,
                                "answerCallbackQuery",
                                json!({
                                    "callback_query_id": cb_id,
                                    "text": "✅ 频道关注限制已关闭，您现在可以直接使用全部功能",
                                }),
                                10,
                            )
                            .await;
                        }
                        continue;
                    }
                    let first_name = from_obj
                        .and_then(|u| u.get("first_name"))
                        .and_then(|v| v.as_str())
                        .or_else(|| chat.get("first_name").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .to_string();
                    let last_name = from_obj
                        .and_then(|u| u.get("last_name"))
                        .and_then(|v| v.as_str())
                        .or_else(|| chat.get("last_name").and_then(|v| v.as_str()))
                        .unwrap_or("");
                    let title = chat
                        .get("title")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .unwrap_or_else(|| format!("{first_name} {last_name}").trim().to_string());
                    let username = from_obj
                        .and_then(|u| u.get("username"))
                        .and_then(|v| v.as_str())
                        .or_else(|| chat.get("username").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .to_string();

                    // 非强制关注按钮回调在此统一应答；若命中带自定义 callback_toast 的回调规则则附带顶部轻量反馈气泡
                    if !is_force_sub_verify_cb {
                        if let Some(ref cb_id) = cb_id_opt {
                            let mut cb_body = json!({ "callback_query_id": cb_id });
                            if let Some(ridx) = match_bot_auto_reply_in_chat(
                                &bot.auto_replies,
                                &incoming_text,
                                true,
                                &bot.username,
                                &chat_type,
                            ) {
                                let raw_toast = bot.auto_replies[ridx].callback_toast.trim();
                                if !raw_toast.is_empty() {
                                    let rendered_toast = render_bot_reply_template(
                                        raw_toast,
                                        if first_name.is_empty() { &title } else { &first_name },
                                        &username,
                                        chat_id,
                                        &bot.name,
                                    );
                                    let clipped = clip_bot_callback_toast(&rendered_toast);
                                    if !clipped.is_empty() {
                                        cb_body["text"] = json!(clipped);
                                    }
                                }
                            }
                            let _ = call_bot_api(
                                &settings,
                                &bot.token,
                                "answerCallbackQuery",
                                cb_body,
                                10,
                            )
                            .await;
                        }
                    }

                    let start_param = if !is_callback && chat_type == "private" {
                        extract_bot_start_param(&incoming_text)
                    } else {
                        String::new()
                    };
                    let now = now_str();
                    let _ = storage.upsert_bot_subscriber(BotSubscriberRecord {
                        bot_id: bot_id.clone(),
                        chat_id,
                        chat_type: chat_type.clone(),
                        title: if title.is_empty() {
                            format!("User {chat_id}")
                        } else {
                            title.clone()
                        },
                        username: username.clone(),
                        last_text: if !incoming_text.trim().is_empty() {
                            incoming_text.chars().take(120).collect()
                        } else if let Some((_, ref mlabel)) = inbound_media {
                            mlabel.chars().take(120).collect()
                        } else {
                            String::new()
                        },
                        start_param: start_param.clone(),
                        tags: if business_conn_id.is_some() {
                            vec!["Business".to_string()]
                        } else {
                            Vec::new()
                        },
                        blocked: false,
                        first_seen_at: now.clone(),
                        last_seen_at: now,
                        ..Default::default()
                    });
                    received_delta += 1;

                    // 2A. 7×24 群防广告/违禁词 + 防炸群滑窗频控守护（豁免群主、群管、本群匿名管理与关联官频；精准拦截外部马甲频道与内联按钮广告卡）
                    if !is_callback
                        && (bot.group_antispam_enabled || bot.group_antiflood_max_msgs > 0)
                        && matches!(chat_type.as_str(), "group" | "supergroup")
                    {
                        if let Some(msg) = upd.get("message") {
                            let (enforced, extra_sent) = enforce_bot_group_antispam_message(
                                storage, bot, settings, &bot_id, msg,
                            )
                            .await;
                            sent_delta += extra_sent;
                            if enforced {
                                continue;
                            }
                        }
                    }

                    let mut is_pure_media_placeholder = false;
                    if incoming_text.trim().is_empty() {
                        if let Some((_, ref mlabel)) = inbound_media {
                            incoming_text = mlabel.clone();
                            is_pure_media_placeholder = true;
                        } else {
                            continue;
                        }
                    }

                    let event_sender_name = if !first_name.is_empty() {
                        first_name.clone()
                    } else {
                        title.clone()
                    };
                    let inbound_sender_uid = from_obj
                        .and_then(|u| u.get("id"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let inbound_media_kind = inbound_media.as_ref().map(|(k, _)| *k);
                    let event_note = if is_callback {
                        "内联按钮点击".to_string()
                    } else {
                        let mut parts: Vec<String> = Vec::new();
                        if business_conn_id.is_some() {
                            parts.push("Telegram Business 商业号私聊".to_string());
                        }
                        if !start_param.is_empty() {
                            parts.push(format!("深链渠道来源: #{start_param}"));
                        }
                        if let Some((_, ref mlabel)) = inbound_media {
                            if !is_pure_media_placeholder {
                                parts.push(format!("附件: {mlabel}"));
                            }
                        }
                        parts.join(" · ")
                    };
                    BotRunnerManager::global().record_event(BotActivityEvent {
                        id: uuid::Uuid::new_v4().to_string(),
                        bot_id: bot_id.clone(),
                        direction: "in".to_string(),
                        kind: if is_callback {
                            "callback".to_string()
                        } else {
                            "message".to_string()
                        },
                        chat_id,
                        message_id: inbound_msg_id,
                        thread_id: incoming_thread_id.unwrap_or(0),
                        group_chat_id: 0,
                        sender_user_id: inbound_sender_uid,
                        business_connection_id: business_conn_id.clone().unwrap_or_default(),
                        chat_type: chat_type.clone(),
                        sender_name: event_sender_name.clone(),
                        username: username.clone(),
                        text: incoming_text.chars().take(400).collect(),
                        note: event_note,
                        created_at: now_str(),
                    });
                    crate::notify::emit_business_event_async(
                        Arc::clone(&storage),
                        if is_callback {
                            "bot_callback"
                        } else {
                            "bot_message"
                        },
                        json!({
                            "bot_id": bot.id,
                            "bot_username": bot.username,
                            "bot_name": bot.name,
                            "bot_tags": bot.tags,
                            "chat_id": chat_id,
                            "chat_type": chat_type,
                            "sender_name": event_sender_name,
                            "username": username,
                            "text": incoming_text.chars().take(500).collect::<String>(),
                            "media_kind": inbound_media_kind,
                            "business_connection_id": business_conn_id,
                            "is_callback": is_callback,
                            "start_param": start_param,
                        }),
                    );

                    // 2B. Force-Subscribe 私聊强制关注门禁校验（商业号私人对话自动豁免，不拦截老板客户）
                    let mut synthetic_start_from_force_sub = false;
                    if force_sub_active {
                        let check_uid = from_obj
                            .and_then(|u| u.get("id"))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(chat_id);
                        if is_force_sub_verify_cb {
                            let (fs_res, eff_fs_chat) = check_bot_user_is_member_resilient(
                                storage,
                                &bot_id,
                                &settings,
                                &bot.token,
                                &live_force_sub_chat,
                                check_uid,
                            )
                            .await;
                            live_force_sub_chat = eff_fs_chat;
                            match fs_res {
                                Ok(true) => {
                                    if let Some(ref cb_id) = cb_id_opt {
                                        let _ = call_bot_api(
                                            &settings,
                                            &bot.token,
                                            "answerCallbackQuery",
                                            json!({
                                                "callback_query_id": cb_id,
                                                "text": "✅ 验证通过！已为您解锁全部功能",
                                            }),
                                            10,
                                        )
                                        .await;
                                    }
                                    BotRunnerManager::global().record_event(BotActivityEvent {
                                        id: uuid::Uuid::new_v4().to_string(),
                                        bot_id: bot_id.clone(),
                                        direction: "in".to_string(),
                                        kind: "force_sub".to_string(),
                                        chat_id,
                                        message_id: 0,
                                        thread_id: 0,
                                        group_chat_id: 0,
                                        sender_user_id: check_uid,
                                        chat_type: chat_type.clone(),
                                        sender_name: event_sender_name.clone(),
                                        username: username.clone(),
                                        text: format!("已完成关注 {} 验证解锁", live_force_sub_chat),
                                        note: "强制关注门禁通过".to_string(),
                                        created_at: now_str(),
                                        ..Default::default()
                                    });
                                    crate::notify::emit_business_event_async(
                                        Arc::clone(&storage),
                                        "bot_force_sub_verified",
                                        json!({
                                            "bot_id": bot.id,
                                            "bot_username": bot.username,
                                            "chat_id": chat_id,
                                            "sender_name": event_sender_name,
                                            "username": username,
                                            "target_chat": live_force_sub_chat,
                                        }),
                                    );
                                    // 自动转入 /start 菜单规则，若未配置 /start 规则则直接回复解锁提示（并自动挂载底部常驻快捷键盘）
                                    is_callback = false;
                                    synthetic_start_from_force_sub = true;
                                    incoming_text = "/start".to_string();
                                    if match_bot_auto_reply_in_chat(
                                        &bot.auto_replies,
                                        "/start",
                                        false,
                                        &bot.username,
                                        &chat_type,
                                    )
                                    .is_none()
                                    {
                                        let unlock_kb = build_reply_keyboard_markup(
                                            &bot.persistent_keyboard,
                                            Some(&bot.persistent_keyboard_placeholder),
                                        );
                                        if let Ok(mid) = send_bot_message_with_markup(
                                            &settings,
                                            &bot.token,
                                            &chat_id.to_string(),
                                            "✅ 关注验证已通过！现在可以正常发送消息使用全部功能了。",
                                            "html",
                                            None,
                                            unlock_kb,
                                            false,
                                            false,
                                            false,
                                        )
                                        .await
                                        {
                                            sent_delta += 1;
                                            BotRunnerManager::global().record_event(BotActivityEvent {
                                                id: uuid::Uuid::new_v4().to_string(),
                                                bot_id: bot_id.clone(),
                                                direction: "out".to_string(),
                                                kind: "force_sub".to_string(),
                                                chat_id,
                                                message_id: mid,
                                                thread_id: 0,
                                                group_chat_id: 0,
                                                sender_user_id: 0,
                                                chat_type: chat_type.clone(),
                                                sender_name: event_sender_name.clone(),
                                                username: username.clone(),
                                                text: "✅ 关注验证已通过！现在可以正常发送消息使用全部功能了。".to_string(),
                                                note: "强制关注解锁放行".to_string(),
                                                created_at: now_str(),
                                                ..Default::default()
                                            });
                                        }
                                        continue;
                                    }
                                }
                                Ok(false) => {
                                    if let Some(ref cb_id) = cb_id_opt {
                                        let _ = call_bot_api(
                                            &settings,
                                            &bot.token,
                                            "answerCallbackQuery",
                                            json!({
                                                "callback_query_id": cb_id,
                                                "text": "尚未检测到您加入频道，请先点击上方关注按钮后再试！",
                                                "show_alert": true,
                                            }),
                                            10,
                                        )
                                        .await;
                                    }
                                    continue;
                                }
                                Err(_) => {
                                    if let Some(ref cb_id) = cb_id_opt {
                                        let _ = call_bot_api(
                                            &settings,
                                            &bot.token,
                                            "answerCallbackQuery",
                                            json!({
                                                "callback_query_id": cb_id,
                                                "text": "⚠️ 暂时无法核验频道关注状态，请确认 Bot 具备目标频道查看权限或稍后重试",
                                                "show_alert": true,
                                            }),
                                            10,
                                        )
                                        .await;
                                    }
                                    continue;
                                }
                            }
                        } else {
                            let (fs_res, eff_fs_chat) = check_bot_user_is_member_resilient(
                                storage,
                                &bot_id,
                                &settings,
                                &bot.token,
                                &live_force_sub_chat,
                                check_uid,
                            )
                            .await;
                            live_force_sub_chat = eff_fs_chat;
                            if let Ok(false) = fs_res {
                                let (gate_txt, gate_btns) = build_force_sub_gate_reply(
                                    &bot.name,
                                    if first_name.is_empty() { &title } else { &first_name },
                                    &username,
                                    chat_id,
                                    &bot.force_sub_prompt,
                                    &live_force_sub_chat,
                                    &bot.force_sub_invite_url,
                                );
                                if let Ok(mid) = send_bot_message(
                                    &settings,
                                    &bot.token,
                                    &chat_id.to_string(),
                                    &gate_txt,
                                    "html",
                                    None,
                                    &gate_btns,
                                    true,
                                    false,
                                )
                                .await
                                {
                                    sent_delta += 1;
                                    BotRunnerManager::global().record_event(BotActivityEvent {
                                        id: uuid::Uuid::new_v4().to_string(),
                                        bot_id: bot_id.clone(),
                                        direction: "out".to_string(),
                                        kind: "force_sub".to_string(),
                                        chat_id,
                                        message_id: mid,
                                        thread_id: 0,
                                        group_chat_id: 0,
                                        sender_user_id: 0,
                                        chat_type: chat_type.clone(),
                                        sender_name: event_sender_name.clone(),
                                        username: username.clone(),
                                        text: gate_txt.chars().take(400).collect(),
                                        note: format!("拦截未关注用户 · 引导关注 {}", live_force_sub_chat),
                                        created_at: now_str(),
                                        ..Default::default()
                                    });
                                }
                                continue;
                            }
                        }
                    }

                    // 群聊纯媒体/贴纸无文案消息仅做收录与上方反垃圾审计，不触发规则回复以免刷屏
                    if chat_type != "private" && is_pure_media_placeholder {
                        continue;
                    }

                    // 优先匹配静态自动回复 / 命令 / 按钮回调规则（按 chat_scope 与群聊兜底护栏隔离）
                    let matched_rule_idx = match_bot_auto_reply_in_chat(
                        &bot.auto_replies,
                        &incoming_text,
                        is_callback,
                        &bot.username,
                        &chat_type,
                    );
                    if !is_callback
                        && !synthetic_start_from_force_sub
                        && should_forward_bot_pm_to_admin(
                            &bot.admin_forward_mode,
                            &live_admin_forward_chat,
                            &chat_type,
                            chat_id,
                            matched_rule_idx.is_some(),
                        )
                    {
                        let (handoff_html, handoff_btns) = format_bot_admin_handoff_card(
                            &bot.display_label(),
                            if first_name.is_empty() { &title } else { &first_name },
                            &username,
                            chat_id,
                            &start_param,
                            &incoming_text,
                        );
                        let handoff_res = send_bot_message(
                            &settings,
                            &bot.token,
                            live_admin_forward_chat.trim(),
                            &handoff_html,
                            "html",
                            None,
                            &handoff_btns,
                            true,
                            false,
                        )
                        .await;
                        if let Err(ref err) = handoff_res {
                            if let Some(new_cid) = err.migrate_to_chat_id {
                                let (old_part, maybe_tid) =
                                    parse_bot_chat_target_and_thread(live_admin_forward_chat.trim());
                                let new_target = if let Some(tid) = maybe_tid {
                                    format!("{new_cid}#{tid}")
                                } else {
                                    new_cid.to_string()
                                };
                                live_admin_forward_chat = new_target.clone();
                                if let Ok(old_cid) = old_part.parse::<i64>() {
                                    let st_mig = Arc::clone(&storage);
                                    let bid_mig = bot_id.clone();
                                    let _ = tokio::task::spawn_blocking(move || {
                                        let _ = st_mig.migrate_bot_subscriber_chat_id(
                                            &bid_mig, old_cid, new_cid,
                                        );
                                    })
                                    .await;
                                }
                                let _ = send_bot_message(
                                    &settings,
                                    &bot.token,
                                    &new_target,
                                    &handoff_html,
                                    "html",
                                    None,
                                    &handoff_btns,
                                    true,
                                    false,
                                )
                                .await;
                            }
                        }
                        // 若客户发来图片/付款截图/PDF/语音等附件，紧跟通知卡把原媒体转发给客服群便于直接查阅与引用回复
                        // （Telegram Business 商业号私聊无法通过普通 forwardMessage 跨会话转发，跳过以免触发无意义 400 错误）
                        if inbound_media_kind.is_some()
                            && inbound_msg_id > 0
                            && business_conn_id.is_none()
                        {
                            forward_bot_media_to_admin(
                                &settings,
                                &bot.token,
                                live_admin_forward_chat.trim(),
                                chat_id,
                                inbound_msg_id,
                            )
                            .await;
                        }
                    }
                    let is_start_cmd = !is_callback
                        && incoming_text
                            .trim_start()
                            .to_ascii_lowercase()
                            .starts_with("/start");
                    if let Some(ridx) = matched_rule_idx {
                        let rule = &bot.auto_replies[ridx];
                        if rule.cooldown_secs > 0
                            && !BotRunnerManager::global().check_and_mark_rule_cooldown(
                                &bot_id,
                                chat_id,
                                &rule.id,
                                rule.cooldown_secs,
                                chrono::Utc::now().timestamp(),
                            )
                        {
                            continue;
                        }
                        if !rule.auto_tag.trim().is_empty() {
                            let _ = storage.add_bot_subscriber_tag(&bot_id, chat_id, &rule.auto_tag);
                        }
                        if !is_callback
                            && business_conn_id.is_none()
                            && !rule.react_emoji.trim().is_empty()
                        {
                            if inbound_msg_id > 0 {
                                let _ = set_bot_message_reaction(
                                    &settings,
                                    &bot.token,
                                    chat_id,
                                    inbound_msg_id,
                                    &rule.react_emoji,
                                )
                                .await;
                            }
                        }
                        let cmd_args = if !is_callback {
                            extract_bot_command_args(&incoming_text)
                        } else {
                            String::new()
                        };
                        let display_fname = if first_name.is_empty() {
                            &title
                        } else {
                            &first_name
                        };
                        let rendered = render_bot_reply_template_with_context_for_mode(
                            &rule.reply_text,
                            display_fname,
                            &username,
                            chat_id,
                            &bot.name,
                            &start_param,
                            &cmd_args,
                            &rule.parse_mode,
                        );
                        let rendered_buttons = render_bot_rule_inline_buttons(
                            &rule.inline_buttons,
                            display_fname,
                            &username,
                            chat_id,
                            &bot.name,
                            &start_param,
                            &cmd_args,
                        );
                        let rule_photo = if rule.photo_url.trim().is_empty() {
                            None
                        } else {
                            Some(rule.photo_url.trim())
                        };
                        let inline_markup = build_inline_keyboard_markup(&rendered_buttons);
                        // Telegram Business 商业号代回不支持底部 ReplyKeyboardMarkup，仅允许内联按钮
                        let reply_kb_markup =
                            if chat_type == "private" && business_conn_id.is_none() {
                                let rows: &[Vec<String>] = if !rule.reply_keyboard.is_empty() {
                                    &rule.reply_keyboard
                                } else if is_start_cmd && !bot.persistent_keyboard.is_empty() {
                                    &bot.persistent_keyboard
                                } else {
                                    &[]
                                };
                                build_reply_keyboard_markup(
                                    rows,
                                    Some(&bot.persistent_keyboard_placeholder),
                                )
                            } else {
                                None
                            };
                        let (primary_markup, followup_kb) = if inline_markup.is_some() {
                            (inline_markup, reply_kb_markup)
                        } else {
                            (reply_kb_markup, None)
                        };
                        let reply_target =
                            format_bot_chat_target_with_thread(chat_id, incoming_thread_id);
                        let quote_trigger_mid = resolve_rule_reply_to_message_id(
                            rule.reply_to_trigger,
                            is_callback,
                            inbound_msg_id,
                        );
                        let mut edited_in_place = false;
                        let delivery_res = if should_edit_callback_rule_in_place(
                            rule,
                            is_callback,
                            cb_msg_id,
                            rule_photo.is_some(),
                        ) {
                            match edit_bot_callback_message_in_place(
                                &settings,
                                &bot.token,
                                chat_id,
                                cb_msg_id,
                                &rendered,
                                &rule.parse_mode,
                                &rendered_buttons,
                            )
                            .await
                            {
                                Ok(mid) => {
                                    edited_in_place = true;
                                    Ok(mid)
                                }
                                Err(_) => {
                                    send_bot_message_ext(
                                        &settings,
                                        &bot.token,
                                        &reply_target,
                                        &rendered,
                                        &rule.parse_mode,
                                        rule_photo,
                                        primary_markup,
                                        false,
                                        false,
                                        false,
                                        quote_trigger_mid,
                                        false,
                                        Some(&rule.message_effect_id),
                                        business_conn_id.as_deref(),
                                    )
                                    .await
                                }
                            }
                        } else {
                            send_bot_message_ext(
                                &settings,
                                &bot.token,
                                &reply_target,
                                &rendered,
                                &rule.parse_mode,
                                rule_photo,
                                primary_markup,
                                false,
                                false,
                                false,
                                quote_trigger_mid,
                                false,
                                Some(&rule.message_effect_id),
                                business_conn_id.as_deref(),
                            )
                            .await
                        };
                        match delivery_res {
                            Ok(mid) => {
                                sent_delta += 1;
                                hit_rule_ids.push(rule.id.clone());
                                let rule_auto_del_mins = rule.auto_delete_after_mins.min(60);
                                if rule_auto_del_mins > 0 && mid > 0 && business_conn_id.is_none() {
                                    crate::scheduler::enqueue_pending_bot_auto_delete(
                                        &storage,
                                        crate::scheduler::PendingBotAutoDelete {
                                            bot_id: bot_id.clone(),
                                            chat_target: chat_id.to_string(),
                                            message_id: mid,
                                            delete_at_ts: chrono::Utc::now().timestamp()
                                                + (rule_auto_del_mins as i64) * 60,
                                            retry_count: 0,
                                        },
                                    );
                                }
                                if let Some(kb_markup) = followup_kb {
                                    if send_bot_message_with_markup(
                                        &settings,
                                        &bot.token,
                                        &chat_id.to_string(),
                                        "👇 快捷菜单已就绪，点击下方按钮即可快速操作",
                                        "plain",
                                        None,
                                        Some(kb_markup),
                                        true,
                                        true,
                                        false,
                                    )
                                    .await
                                    .is_ok()
                                    {
                                        sent_delta += 1;
                                    }
                                }
                                BotRunnerManager::global().record_event(BotActivityEvent {
                                    id: uuid::Uuid::new_v4().to_string(),
                                    bot_id: bot_id.clone(),
                                    direction: "out".to_string(),
                                    kind: "reply".to_string(),
                                    chat_id,
                                    message_id: mid,
                                    thread_id: incoming_thread_id.unwrap_or(0),
                                    group_chat_id: 0,
                                    sender_user_id: 0,
                                    business_connection_id: business_conn_id.clone().unwrap_or_default(),
                                    chat_type: chat_type.clone(),
                                    sender_name: if !first_name.is_empty() {
                                        first_name.clone()
                                    } else {
                                        title.clone()
                                    },
                                    username: username.clone(),
                                    text: rendered.chars().take(400).collect(),
                                    note: format!(
                                        "规则命中: {} ({}){}{}{}",
                                        rule.match_type,
                                        rule.pattern,
                                        if edited_in_place { " · 原位编辑菜单" } else { "" },
                                        if quote_trigger_mid.is_some() && !edited_in_place {
                                            " · 引用原消息"
                                        } else {
                                            ""
                                        },
                                        if rule_auto_del_mins > 0 {
                                            format!(" · {rule_auto_del_mins}分钟后自毁")
                                        } else {
                                            String::new()
                                        }
                                    ),
                                    created_at: now_str(),
                                });
                                if chat_type == "private" {
                                    BotRunnerManager::global().push_ai_turn(
                                        &bot_id,
                                        chat_id,
                                        false,
                                        &incoming_text,
                                    );
                                    BotRunnerManager::global().push_ai_turn(
                                        &bot_id,
                                        chat_id,
                                        true,
                                        &rendered,
                                    );
                                }
                            }
                            Err(err) => {
                                if err.code == 403 {
                                    let _ = storage.mark_bot_subscriber_blocked(
                                        &bot_id, chat_id, true,
                                    );
                                }
                                debug!("Bot {} 自动回复发送失败: {}", bot.username, err.description);
                            }
                        }
                    } else {
                        let mut replied_private_start = false;
                        let mut handled_off_hours = false;
                        let start_kb_markup =
                            if chat_type == "private" && is_start_cmd && business_conn_id.is_none()
                            {
                                build_reply_keyboard_markup(
                                    &bot.persistent_keyboard,
                                    Some(&bot.persistent_keyboard_placeholder),
                                )
                            } else {
                                None
                            };
                        if !is_callback
                            && chat_type == "private"
                            && !bot.off_hours_reply_text.trim().is_empty()
                            && is_bot_off_hours(
                                &bot.duty_active_start,
                                &bot.duty_active_end,
                                chrono::Local::now().time(),
                            )
                        {
                            handled_off_hours = true;
                            let cd_secs = (bot.off_hours_cooldown_mins.min(1440) as u64) * 60;
                            let allow_send = BotRunnerManager::global()
                                .check_and_mark_rule_cooldown(
                                    &bot_id,
                                    chat_id,
                                    "__off_hours__",
                                    cd_secs,
                                    chrono::Utc::now().timestamp(),
                                );
                            if allow_send {
                                let sender_label = if !first_name.is_empty() {
                                    first_name.as_str()
                                } else {
                                    title.as_str()
                                };
                                let away_rendered = render_bot_reply_template_for_mode(
                                    &bot.off_hours_reply_text,
                                    sender_label,
                                    &username,
                                    chat_id,
                                    &bot.name,
                                    "html",
                                );
                                let away_target = format_bot_chat_target_with_thread(
                                    chat_id,
                                    incoming_thread_id,
                                );
                                match send_bot_message_ext(
                                    &settings,
                                    &bot.token,
                                    &away_target,
                                    &away_rendered,
                                    "html",
                                    None,
                                    start_kb_markup.clone(),
                                    true,
                                    false,
                                    false,
                                    None,
                                    false,
                                    None,
                                    business_conn_id.as_deref(),
                                )
                                .await
                                {
                                    Ok(mid) => {
                                        sent_delta += 1;
                                        replied_private_start = true;
                                        BotRunnerManager::global().record_event(BotActivityEvent {
                                            id: uuid::Uuid::new_v4().to_string(),
                                            bot_id: bot_id.clone(),
                                            direction: "out".to_string(),
                                            kind: "off_hours".to_string(),
                                            chat_id,
                                            message_id: mid,
                                            thread_id: incoming_thread_id.unwrap_or(0),
                                            group_chat_id: 0,
                                            sender_user_id: 0,
                                            business_connection_id: business_conn_id
                                                .clone()
                                                .unwrap_or_default(),
                                            chat_type: chat_type.clone(),
                                            sender_name: sender_label.to_string(),
                                            username: username.clone(),
                                            text: away_rendered.chars().take(400).collect(),
                                            note: format!(
                                                "非工作时段自动值守 ({}–{})",
                                                bot.duty_active_start, bot.duty_active_end
                                            ),
                                            created_at: now_str(),
                                        });
                                    }
                                    Err(err) => {
                                        if err.code == 403 {
                                            let _ = storage.mark_bot_subscriber_blocked(
                                                &bot_id, chat_id, true,
                                            );
                                        }
                                        debug!(
                                            "Bot {} 离岗自动回复发送失败: {}",
                                            bot.username, err.description
                                        );
                                    }
                                }
                            }
                        }
                        let is_bare_sticker =
                            is_pure_media_placeholder && inbound_media_kind == Some("sticker");
                        if !handled_off_hours
                            && !is_callback
                            && !is_bare_sticker
                            && bot.ai_fallback_enabled
                            && chat_type == "private"
                            && settings.translate_enabled
                        {
                            // AI 思考前先发原生 typing 状态，提升用户对话真实感（商业号自动附带 business_connection_id）
                            let mut typing_body = json!({ "chat_id": chat_id, "action": "typing" });
                            if let Some(tid) = incoming_thread_id {
                                typing_body["message_thread_id"] = json!(tid);
                            }
                            if let Some(ref bcid) = business_conn_id {
                                typing_body["business_connection_id"] = json!(bcid);
                            }
                            let _ = call_bot_api(
                                &settings,
                                &bot.token,
                                "sendChatAction",
                                typing_body,
                                5,
                            )
                            .await;
                            let kb_ctx =
                                build_bot_kb_context(&storage, &bot.kb_categories, &incoming_text);
                            let sender_label = if !first_name.is_empty() {
                                first_name.as_str()
                            } else {
                                title.as_str()
                            };
                            let ai_history =
                                BotRunnerManager::global().get_ai_history(&bot_id, chat_id);
                            if let Ok(ai_reply) = generate_ai_auto_reply(
                                &settings,
                                &bot.ai_prompt,
                                &kb_ctx,
                                &ai_history,
                                sender_label,
                                &incoming_text,
                            )
                            .await
                            {
                                let clean_ai = clip_bot_utf16_text(ai_reply.trim(), 4096);
                                if !clean_ai.is_empty() {
                                    let ai_target = format_bot_chat_target_with_thread(
                                        chat_id,
                                        incoming_thread_id,
                                    );
                                    match send_bot_message_ext(
                                        &settings,
                                        &bot.token,
                                        &ai_target,
                                        &clean_ai,
                                        "plain",
                                        None,
                                        start_kb_markup.clone(),
                                        false,
                                        false,
                                        false,
                                        None,
                                        false,
                                        None,
                                        business_conn_id.as_deref(),
                                    )
                                    .await
                                    {
                                        Ok(mid) => {
                                            sent_delta += 1;
                                            replied_private_start = true;
                                            BotRunnerManager::global().push_ai_turn(
                                                &bot_id,
                                                chat_id,
                                                false,
                                                &incoming_text,
                                            );
                                            BotRunnerManager::global().push_ai_turn(
                                                &bot_id,
                                                chat_id,
                                                true,
                                                &clean_ai,
                                            );
                                            BotRunnerManager::global().record_event(BotActivityEvent {
                                                id: uuid::Uuid::new_v4().to_string(),
                                                bot_id: bot_id.clone(),
                                                direction: "out".to_string(),
                                                kind: "ai_reply".to_string(),
                                                chat_id,
                                                message_id: mid,
                                                thread_id: incoming_thread_id.unwrap_or(0),
                                                group_chat_id: 0,
                                                sender_user_id: 0,
                                                business_connection_id: business_conn_id
                                                    .clone()
                                                    .unwrap_or_default(),
                                                chat_type: chat_type.clone(),
                                                sender_name: sender_label.to_string(),
                                                username: username.clone(),
                                                text: clean_ai.chars().take(400).collect(),
                                                note: if ai_history.is_empty() {
                                                    "AI + 知识库兜底".to_string()
                                                } else {
                                                    format!("AI 多轮记忆 ({}条上下文)", ai_history.len())
                                                },
                                                created_at: now_str(),
                                            });
                                        }
                                        Err(err) => {
                                            if err.code == 403 {
                                                let _ = storage.mark_bot_subscriber_blocked(
                                                    &bot_id, chat_id, true,
                                                );
                                            }
                                            debug!(
                                                "Bot {} AI 兜底回复发送失败: {}",
                                                bot.username, err.description
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        // 即便未配 /start 规则且未触发 AI，只要 Bot 配了底部常驻快捷键盘，/start 时仍立即挂载菜单
                        if !replied_private_start {
                            if let Some(kb_markup) = start_kb_markup {
                                let kb_target = format_bot_chat_target_with_thread(
                                    chat_id,
                                    incoming_thread_id,
                                );
                                if let Ok(mid) = send_bot_message_with_markup(
                                    &settings,
                                    &bot.token,
                                    &kb_target,
                                    "👇 欢迎使用，请点击下方快捷菜单继续操作",
                                    "plain",
                                    None,
                                    Some(kb_markup),
                                    true,
                                    false,
                                    false,
                                )
                                .await
                                {
                                    sent_delta += 1;
                                    BotRunnerManager::global().record_event(BotActivityEvent {
                                        id: uuid::Uuid::new_v4().to_string(),
                                        bot_id: bot_id.clone(),
                                        direction: "out".to_string(),
                                        kind: "reply".to_string(),
                                        chat_id,
                                        message_id: mid,
                                        thread_id: incoming_thread_id.unwrap_or(0),
                                        group_chat_id: 0,
                                        sender_user_id: 0,
                                        chat_type: chat_type.clone(),
                                        sender_name: if !first_name.is_empty() {
                                            first_name.clone()
                                        } else {
                                            title.clone()
                                        },
                                        username: username.clone(),
                                        text: "👇 欢迎使用，请点击下方快捷菜单继续操作".to_string(),
                                        note: "底部常驻菜单自动挂载".to_string(),
                                        created_at: now_str(),
                                        ..Default::default()
                                    });
                                }
                            }
                        }
                    }
                }

    if max_uid > bot.last_update_id
        || received_delta > 0
        || sent_delta > 0
        || !hit_rule_ids.is_empty()
    {
        let _ = storage.update_managed_bot_in_place(&bot_id, |b| {
            if max_uid > b.last_update_id {
                b.last_update_id = max_uid;
            }
            b.total_received = b.total_received.saturating_add(received_delta);
            b.total_sent = b.total_sent.saturating_add(sent_delta);
            for rid in &hit_rule_ids {
                if let Some(r) = b.auto_replies.iter_mut().find(|x| &x.id == rid) {
                    r.hit_count = r.hit_count.saturating_add(1);
                }
            }
            b.updated_at = now_str();
        });
    }
}

/// 仅扫描双引号之外的字符来自动探测单行 CSV / TSV / 分号分隔符，避免引号内备注含 `\t` 或 `;` 时劫持整行分隔符。
fn detect_subscriber_import_delimiter(line: &str) -> char {
    let mut in_quotes = false;
    let mut has_tab = false;
    let mut has_comma = false;
    let mut has_semi = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    in_quotes = false;
                }
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '\t' {
            has_tab = true;
        } else if ch == ',' {
            has_comma = true;
        } else if ch == ';' {
            has_semi = true;
        }
    }
    if has_tab {
        '\t'
    } else if has_comma {
        ','
    } else if has_semi {
        ';'
    } else {
        ','
    }
}

/// 拆分单行 CSV / TSV / 分号文本字段（兼容双引号包裹、转义双引号 `""`、引号内分隔符与防公式注入前导 `'`）。
fn split_subscriber_import_row_with_delim(line: &str, forced_delim: Option<char>) -> (Vec<String>, char) {
    let delim = forced_delim.unwrap_or_else(|| detect_subscriber_import_delimiter(line));
    let mut cols = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(ch);
            }
        } else if ch == '"' && cur.trim().is_empty() {
            in_quotes = true;
        } else if ch == delim {
            cols.push(strip_csv_formula_quote(&cur));
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cols.push(strip_csv_formula_quote(&cur));
    (cols, delim)
}

fn strip_csv_formula_quote(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('\'') {
        if let Some(first) = rest.trim_start().chars().next() {
            if matches!(first, '=' | '+' | '-' | '@' | '\t' | '\r' | '\n') {
                return rest.trim().to_string();
            }
        }
    }
    trimmed.to_string()
}

fn normalize_import_tags(raw_tags: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_tags {
        let clean: String = raw
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(24)
            .collect::<String>()
            .trim()
            .to_string();
        if clean.is_empty() {
            continue;
        }
        let key = clean.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(clean);
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

/// 解析存量 Bot 订阅者批量迁移导入文本（支持纯 `chat_id` 列表、简易多列以及本系统导出的完整 CSV 表头）。
///
/// 返回 `(解析去重后的订阅者列表, 跳过的非法行数, 错误示例最多10条)`。单批最多 2000 条。
pub fn parse_bot_subscribers_import_lines(
    bot_id: &str,
    raw: &str,
    default_tags: &[String],
    default_campaign: Option<&str>,
) -> AppResult<(Vec<BotSubscriberRecord>, usize, Vec<String>)> {
    let cleaned_default_tags = normalize_import_tags(default_tags.iter().cloned());
    let cleaned_default_campaign: String = default_campaign
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();

    let mut header_map: Option<HashMap<String, usize>> = None;
    let mut header_delim: Option<char> = None;
    let mut records_by_id: HashMap<i64, BotSubscriberRecord> = HashMap::new();
    let mut order: Vec<i64> = Vec::new();
    let mut skipped = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let ts = now_str();

    let raw_no_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    for (idx, raw_line) in raw_no_bom.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        let (cols, detected_delim) = split_subscriber_import_row_with_delim(line, header_delim);
        if cols.is_empty() {
            continue;
        }
        // 自动探测首行是否为 CSV 表头（包含 chat_id / chatid / id）
        if header_map.is_none() && order.is_empty() && skipped == 0 {
            let c0 = cols[0].trim().to_ascii_lowercase();
            if matches!(c0.as_str(), "chat_id" | "chatid" | "user_id" | "userid" | "id") {
                let mut map = HashMap::new();
                for (ci, name) in cols.iter().enumerate() {
                    map.insert(name.trim().to_ascii_lowercase(), ci);
                }
                header_map = Some(map);
                header_delim = Some(detected_delim);
                continue;
            }
        }

        let get_col = |names: &[&str], fallback_idx: Option<usize>| -> String {
            if let Some(ref map) = header_map {
                for n in names {
                    if let Some(&ci) = map.get(*n) {
                        return cols.get(ci).cloned().unwrap_or_default();
                    }
                }
                String::new()
            } else if let Some(fi) = fallback_idx {
                cols.get(fi).cloned().unwrap_or_default()
            } else {
                String::new()
            }
        };

        let id_str = get_col(&["chat_id", "chatid", "user_id", "userid", "id"], Some(0));
        let Ok(chat_id) = id_str.trim().parse::<i64>() else {
            skipped += 1;
            if errors.len() < 10 {
                errors.push(format!("第 {line_no} 行无法解析为数字 Chat ID：{id_str}"));
            }
            continue;
        };
        if chat_id == 0 || chat_id == i64::MIN {
            skipped += 1;
            if errors.len() < 10 {
                errors.push(format!("第 {line_no} 行 Chat ID 无效"));
            }
            continue;
        }
        if !records_by_id.contains_key(&chat_id) && order.len() >= 2000 {
            return Err(AppError::bad_request(
                "单次批量导入订阅者上限为 2000 条，请分批导入",
            ));
        }

        let raw_type = get_col(&["type", "chat_type"], None).to_ascii_lowercase();
        let chat_type = match raw_type.as_str() {
            "private" | "group" | "supergroup" | "channel" => raw_type,
            _ => {
                if chat_id > 0 {
                    "private".to_string()
                } else if chat_id <= -1_000_000_000_000 {
                    "supergroup".to_string()
                } else {
                    "group".to_string()
                }
            }
        };

        let raw_title: String = get_col(&["title", "name", "first_name"], Some(1))
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(120)
            .collect::<String>()
            .trim()
            .to_string();
        let title: String = if raw_title.is_empty() {
            format!("Chat {chat_id}")
        } else {
            raw_title
        };

        let username: String = get_col(&["username", "user"], Some(2))
            .trim()
            .trim_start_matches('@')
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect();

        let raw_campaign = get_col(&["start_param", "campaign", "source"], None);
        let start_param: String = {
            let cleaned: String = raw_campaign
                .trim()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .take(64)
                .collect();
            if cleaned.is_empty() {
                cleaned_default_campaign.clone()
            } else {
                cleaned
            }
        };

        let raw_tags_str = get_col(&["tags", "tag"], Some(3));
        let mut row_tags: Vec<String> = raw_tags_str
            .split(|c: char| matches!(c, '|' | ';' | '、' | '，'))
            .map(|s| s.to_string())
            .collect();
        row_tags.extend(cleaned_default_tags.iter().cloned());
        let tags = normalize_import_tags(row_tags);

        let note: String = get_col(&["note", "remark"], Some(4))
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect::<String>()
            .trim()
            .to_string();

        let blocked_raw = get_col(&["blocked"], None).to_ascii_lowercase();
        let blocked = matches!(blocked_raw.as_str(), "yes" | "true" | "1");

        let rec = BotSubscriberRecord {
            bot_id: bot_id.to_string(),
            chat_id,
            chat_type,
            title,
            username,
            start_param,
            tags,
            note,
            first_seen_at: ts.clone(),
            last_seen_at: ts.clone(),
            last_text: String::new(),
            blocked,
        };

        if let Some(existing) = records_by_id.get_mut(&chat_id) {
            if (existing.title.starts_with("Chat ") || existing.title.is_empty())
                && !rec.title.starts_with("Chat ")
            {
                existing.title = rec.title;
            }
            if existing.username.is_empty() && !rec.username.is_empty() {
                existing.username = rec.username;
            }
            if existing.start_param.is_empty() && !rec.start_param.is_empty() {
                existing.start_param = rec.start_param;
            }
            if existing.note.is_empty() && !rec.note.is_empty() {
                existing.note = rec.note;
            }
            let mut merged_tags = existing.tags.clone();
            merged_tags.extend(rec.tags);
            existing.tags = normalize_import_tags(merged_tags);
            existing.blocked = existing.blocked && rec.blocked;
        } else {
            order.push(chat_id);
            records_by_id.insert(chat_id, rec);
        }
    }

    let ordered: Vec<BotSubscriberRecord> = order
        .into_iter()
        .filter_map(|cid| records_by_id.remove(&cid))
        .collect();
    if ordered.is_empty() {
        return Err(AppError::bad_request(
            "未解析到任何有效 Chat ID，请检查导入格式（每行至少包含一个数字 Chat ID）",
        ));
    }
    Ok((ordered, skipped, errors))
}

/// 判断入站 Webhook JSON 是否为本系统发出的无害连通性/验签探针心跳（避免污染 `last_update_id` 与实时流水）。
pub fn is_harmless_webhook_probe(update: &Value) -> bool {
    let Some(obj) = update.as_object() else {
        return false;
    };
    if obj.get("update_id").and_then(Value::as_i64) != Some(0) {
        return false;
    }
    const EVENT_KEYS: &[&str] = &[
        "message",
        "edited_message",
        "channel_post",
        "edited_channel_post",
        "callback_query",
        "chat_join_request",
        "inline_query",
        "chosen_inline_result",
        "pre_checkout_query",
        "shipping_query",
        "poll",
        "poll_answer",
        "my_chat_member",
        "chat_member",
        "business_connection",
        "business_message",
        "edited_business_message",
    ];
    !EVENT_KEYS.iter().any(|k| {
        obj.get(*k)
            .map(|v| !v.is_null())
            .unwrap_or(false)
    })
}

/// Webhook 连通性与 Secret 验签在线自测结果。
#[derive(Debug, Clone, Serialize)]
pub struct BotWebhookProbeResult {
    pub url: String,
    pub reachable: bool,
    pub status_code: u16,
    pub latency_ms: u64,
    pub secret_sent: bool,
    pub self_hosted_probe: bool,
    pub secret_verified: bool,
    pub response_preview: String,
    pub message: String,
}

/// 发起带 SSRF 拦截与禁用重定向保护的 HTTPS Webhook 探针测试（发送无害 `{"update_id": 0}` 载荷并携带 Secret Header）。
pub async fn test_bot_webhook_endpoint(
    url: &str,
    secret_token: Option<&str>,
) -> AppResult<BotWebhookProbeResult> {
    let clean_url = url.trim();
    if clean_url.is_empty() {
        return Err(AppError::bad_request("请先填写或绑定 HTTPS Webhook URL"));
    }
    if !clean_url.to_ascii_lowercase().starts_with("https://") {
        return Err(AppError::bad_request(
            "Telegram Bot Webhook 必须使用公网 https:// 地址",
        ));
    }
    validate_webhook_url(clean_url)?;
    crate::notify::validate_webhook_resolved_ips(clean_url).await?;

    // 复用统一 SSRF 安全直连客户端（禁用环境代理、禁用 3xx 重定向并挂载防 DNS 重绑定解析器）
    let client = crate::notify::shared_direct_client()?;

    let secret = secret_token.map(str::trim).unwrap_or("");
    let secret_sent = !secret.is_empty();
    let started = std::time::Instant::now();
    let mut req = client
        .post(clean_url)
        .timeout(Duration::from_secs(8))
        .header("User-Agent", "TG-Panel-Webhook-Probe/1.0")
        .json(&json!({
            "update_id": 0,
            "_tg_panel_probe": true
        }));
    if secret_sent {
        req = req.header("X-Telegram-Bot-Api-Secret-Token", secret);
    }

    match req.send().await {
        Ok(resp) => {
            let status_code = resp.status().as_u16();
            let latency_ms = started.elapsed().as_millis() as u64;
            let body_bytes =
                crate::notify::read_bounded_response_bytes(resp, 64 * 1024, 5)
                    .await
                    .unwrap_or_default();
            let body_text = String::from_utf8_lossy(&body_bytes).into_owned();
            let preview: String = body_text.trim().chars().take(240).collect();
            let parsed = serde_json::from_str::<Value>(&body_text).ok();
            let self_hosted_probe = parsed
                .as_ref()
                .and_then(|v| v.get("probe"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let secret_verified = parsed
                .as_ref()
                .and_then(|v| v.get("secret_verified"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reachable = (200..300).contains(&status_code);
            let message = if reachable && self_hosted_probe && secret_verified {
                format!(
                    "探针通过！已直达本系统自托管 Webhook 接收器且 Secret 验签成功（HTTP {status_code} · {latency_ms}ms）"
                )
            } else if reachable {
                format!(
                    "目标 HTTPS Webhook 端点连通正常（HTTP {status_code} · {latency_ms}ms）"
                )
            } else if status_code == 403 {
                format!(
                    "HTTP 403 拒绝访问（{latency_ms}ms）：请检查反代是否透传 X-Telegram-Bot-Api-Secret-Token 或密钥是否与已保存一致"
                )
            } else if (300..400).contains(&status_code) {
                format!(
                    "HTTP {status_code} 重定向（{latency_ms}ms）：Telegram 官方不支持 3xx 跳转 Webhook，请改用最终直达 URL"
                )
            } else {
                format!("目标返回异常 HTTP {status_code}（{latency_ms}ms），请检查反向代理路由与服务健康状态")
            };
            Ok(BotWebhookProbeResult {
                url: clean_url.to_string(),
                reachable,
                status_code,
                latency_ms,
                secret_sent,
                self_hosted_probe,
                secret_verified,
                response_preview: preview,
                message,
            })
        }
        Err(e) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            Ok(BotWebhookProbeResult {
                url: clean_url.to_string(),
                reachable: false,
                status_code: 0,
                latency_ms,
                secret_sent,
                self_hosted_probe: false,
                secret_verified: false,
                response_preview: String::new(),
                message: format!(
                    "连接 Webhook 失败（{latency_ms}ms）：{}",
                    format_bot_reqwest_error(e)
                ),
            })
        }
    }
}

/// 统一校验 Bot 单发/广播/定时广播的正文文案与可选公网配图 URL：
/// - 至少填写文案或配图之一；
/// - 配图 URL 须为公网 `http(s)://` 地址、长度 ≤ 2048 且通过 SSRF 防护（拦截回环/私网/云元数据 IP）；
/// - 按 Telegram Bot API UTF-16 字符单位校验长度上限（带配图 Caption ≤ 1024，纯文本 ≤ 4096）。
pub fn validate_bot_text_and_photo_url(
    text: &str,
    photo_url: Option<&str>,
    empty_msg: &str,
) -> AppResult<()> {
    let purl = photo_url.map(str::trim).unwrap_or("");
    let has_photo = !purl.is_empty();
    let trimmed_text = text.trim();
    if trimmed_text.is_empty() && !has_photo {
        return Err(AppError::bad_request(empty_msg));
    }
    if has_photo {
        let lower = purl.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err(AppError::bad_request(
                "配图地址需为有效的公网 http(s):// 图片链接",
            ));
        }
        if purl.chars().count() > 2048 {
            return Err(AppError::bad_request("配图地址长度不能超过 2048 字符"));
        }
        validate_webhook_url(purl)?;
    }
    let max_units = if has_photo { 1024 } else { 4096 };
    if trimmed_text.encode_utf16().count() > max_units {
        return Err(AppError::bad_request(format!(
            "{}超过 Telegram {max_units} 字符单位上限",
            if has_photo { "配图说明" } else { "消息文案" }
        )));
    }
    Ok(())
}

/// 校验 Bot 多图相册（`sendMediaGroup`）图片 URL 列表与首图 Caption：
/// - 须提供 2–10 张公网 `https://` 图片地址且全部通过 SSRF 安全防护；
/// - 可选 Caption 按 Telegram 规范限制 ≤1024 UTF-16 字符。
pub fn validate_bot_media_group_photos(
    raw_urls: &[String],
    caption: &str,
) -> AppResult<Vec<String>> {
    let mut clean: Vec<String> = Vec::new();
    for raw in raw_urls {
        let u = raw.trim();
        if u.is_empty() {
            continue;
        }
        if !u.to_ascii_lowercase().starts_with("https://") {
            return Err(AppError::bad_request(
                "相册图片 URL 必须为公网 https:// 地址",
            ));
        }
        if u.chars().count() > 2048 {
            return Err(AppError::bad_request("相册图片 URL 长度不能超过 2048 字符"));
        }
        validate_webhook_url(u)?;
        clean.push(u.to_string());
    }
    if clean.len() < 2 || clean.len() > 10 {
        return Err(AppError::bad_request(
            "Telegram 多图相册需提供 2 到 10 张公网 HTTPS 图片",
        ));
    }
    if caption.trim().encode_utf16().count() > 1024 {
        return Err(AppError::bad_request(
            "相册首图配文（Caption）不可超过 1024 个字符",
        ));
    }
    Ok(clean)
}

/// 从 `sendMediaGroup` 官方返回的消息数组中提取所有 `message_id` 及最高清 `photo.file_id` 列表（用于广播后续目标极速复用）。
pub fn extract_media_group_sent_ids_and_file_ids(resp: &Value) -> (Vec<i64>, Vec<String>) {
    let Some(arr) = resp.as_array() else {
        return (Vec::new(), Vec::new());
    };
    let mut msg_ids = Vec::with_capacity(arr.len());
    let mut file_ids = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(mid) = item.get("message_id").and_then(Value::as_i64) {
            if mid > 0 {
                msg_ids.push(mid);
            }
        }
        if let Some(photos) = item.get("photo").and_then(Value::as_array) {
            if let Some(fid) = photos
                .last()
                .and_then(|p| p.get("file_id"))
                .and_then(Value::as_str)
            {
                if !fid.trim().is_empty() {
                    file_ids.push(fid.to_string());
                }
            }
        }
    }
    (msg_ids, file_ids)
}

/// 通过官方 `sendMediaGroup` 接口发送 2–10 张图片组成的原生 Telegram 相册（支持首图配文、静音、禁止转发保护与每张图剧透模糊遮罩）。
/// `media_refs` 可为公网 `https://` URL 或首条发送后缓存的 Telegram `file_id`。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_media_group(
    settings: &AppSettings,
    token: &str,
    chat_id: &str,
    media_refs: &[String],
    caption: &str,
    parse_mode: &str,
    disable_notification: bool,
    protect_content: bool,
    has_spoiler: bool,
) -> Result<(Vec<i64>, Vec<String>), BotApiError> {
    let (target_val, _, thread_id) =
        resolve_bot_api_chat_target(chat_id).map_err(|description| BotApiError {
            code: 400,
            description,
            retry_after: None,
        migrate_to_chat_id: None,
        })?;
    if media_refs.len() < 2 || media_refs.len() > 10 {
        return Err(BotApiError {
            code: 400,
            description: "相册需包含 2–10 张图片".to_string(),
            retry_after: None,
        migrate_to_chat_id: None,
        });
    }
    let pm = normalize_bot_api_parse_mode(parse_mode);
    let clean_caption = caption.trim();
    let media_arr: Vec<Value> = media_refs
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let mut obj = json!({
                "type": "photo",
                "media": m,
            });
            if has_spoiler {
                obj["has_spoiler"] = json!(true);
            }
            if idx == 0 && !clean_caption.is_empty() {
                obj["caption"] = json!(clean_caption);
                if let Some(p) = pm {
                    obj["parse_mode"] = json!(p);
                }
            }
            obj
        })
        .collect();
    let mut payload = json!({
        "chat_id": target_val,
        "media": media_arr,
        "disable_notification": disable_notification,
    });
    if let Some(tid) = thread_id {
        payload["message_thread_id"] = json!(tid);
    }
    if protect_content {
        payload["protect_content"] = json!(true);
    }
    let res = call_bot_api(settings, token, "sendMediaGroup", payload, 30).await?;
    Ok(extract_media_group_sent_ids_and_file_ids(&res))
}

/// 本地直传相册单张图片分片（供 `sendMediaGroup` multipart `attach://photo_i` 使用）。
#[derive(Debug, Clone, Copy)]
pub struct BotAlbumPhotoPart<'a> {
    pub filename: &'a str,
    pub content_type: &'a str,
    pub bytes: &'a [u8],
}

/// 构造符合 RFC 2046 的 `sendMediaGroup` multipart/form-data 请求体（使用 `attach://photo_0..9` 直传 2–10 张本地图片，无需图床，支持话题群 `#topic_id`、防转发保护与剧透模糊遮罩）。
#[allow(clippy::too_many_arguments)]
pub fn build_multipart_send_media_group_body(
    boundary: &str,
    chat_target: &str,
    photos: &[BotAlbumPhotoPart<'_>],
    caption: &str,
    parse_mode: &str,
    disable_notification: bool,
    protect_content: bool,
    has_spoiler: bool,
) -> Vec<u8> {
    let total_bytes: usize = photos.iter().map(|p| p.bytes.len()).sum();
    let mut body = Vec::with_capacity(total_bytes + 2048);
    let mut push_field = |name: &str, val: &str| {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    };
    let (clean_target, thread_id) = parse_bot_chat_target_and_thread(chat_target);
    let chat_str = if clean_target.parse::<i64>().is_ok() || clean_target.starts_with('@') {
        clean_target
    } else {
        format!("@{clean_target}")
    };
    push_field("chat_id", &chat_str);
    if let Some(tid) = thread_id {
        push_field("message_thread_id", &tid.to_string());
    }
    let pm = normalize_bot_api_parse_mode(parse_mode);
    let clean_caption = caption.trim();
    let media_arr: Vec<Value> = photos
        .iter()
        .enumerate()
        .map(|(idx, _)| {
            let mut obj = json!({
                "type": "photo",
                "media": format!("attach://photo_{idx}"),
            });
            if has_spoiler {
                obj["has_spoiler"] = json!(true);
            }
            if idx == 0 && !clean_caption.is_empty() {
                obj["caption"] = json!(clean_caption);
                if let Some(p) = pm {
                    obj["parse_mode"] = json!(p);
                }
            }
            obj
        })
        .collect();
    if let Ok(media_json) = serde_json::to_string(&media_arr) {
        push_field("media", &media_json);
    }
    if disable_notification {
        push_field("disable_notification", "true");
    }
    if protect_content {
        push_field("protect_content", "true");
    }
    for (idx, p) in photos.iter().enumerate() {
        let safe_name: String = p
            .filename
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            .take(64)
            .collect();
        let final_name = if safe_name.is_empty() {
            format!("photo_{idx}.jpg")
        } else {
            safe_name
        };
        let ct = if p.content_type.trim().is_empty() || p.content_type.chars().any(|c| c.is_control()) {
            "image/jpeg"
        } else {
            p.content_type.trim()
        };
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"photo_{idx}\"; filename=\"{final_name}\"\r\nContent-Type: {ct}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(p.bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// 通过 multipart/form-data 直接上传 2–10 张本地图片并调用官方 `sendMediaGroup`，返回 `(message_ids, 可复用的 telegram file_ids)`。
#[allow(clippy::too_many_arguments)]
pub async fn send_bot_media_group_bytes(
    settings: &AppSettings,
    token: &str,
    chat_target: &str,
    photos: &[BotAlbumPhotoPart<'_>],
    caption: &str,
    parse_mode: &str,
    disable_notification: bool,
    protect_content: bool,
    has_spoiler: bool,
) -> Result<(Vec<i64>, Vec<String>), BotApiError> {
    let clean_token = token.trim();
    if let Err(e) = validate_telegram_bot_token(clean_token) {
        return Err(BotApiError {
            code: 400,
            description: e.to_string(),
            retry_after: None,
        migrate_to_chat_id: None,
        });
    }
    if photos.len() < 2 || photos.len() > 10 {
        return Err(BotApiError {
            code: 400,
            description: "相册需包含 2–10 张本地图片".to_string(),
            retry_after: None,
        migrate_to_chat_id: None,
        });
    }
    resolve_bot_api_chat_target(chat_target).map_err(|description| BotApiError {
        code: 400,
        description,
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let client = build_telegram_bot_client(settings).map_err(|e| BotApiError {
        code: 500,
        description: e.to_string(),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let boundary = format!("----TgHubAlbumBoundary{}", uuid::Uuid::new_v4().simple());
    let body = build_multipart_send_media_group_body(
        &boundary,
        chat_target,
        photos,
        caption,
        parse_mode,
        disable_notification,
        protect_content,
        has_spoiler,
    );
    let url = format!("https://api.telegram.org/bot{clean_token}/sendMediaGroup");
    let resp = tokio::time::timeout(
        Duration::from_secs(60),
        client
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send(),
    )
    .await
    .map_err(|_| BotApiError {
        code: 408,
        description: "上传多图相册并推送超时".to_string(),
        retry_after: None,
        migrate_to_chat_id: None,
    })?
    .map_err(|e| BotApiError {
        code: 502,
        description: format!("网络请求失败: {}", format_bot_reqwest_error(e)),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    let status = resp.status().as_u16();
    let bytes =
        read_bot_api_response_bytes(resp, 4 * 1024 * 1024, 20, "读取多图相册上传响应超时")
            .await?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| BotApiError {
        code: status,
        description: format!("Bot API 返回非 JSON 响应 (HTTP {status})"),
        retry_after: None,
        migrate_to_chat_id: None,
    })?;
    if v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
        let result = v.get("result").cloned().unwrap_or(Value::Null);
        Ok(extract_media_group_sent_ids_and_file_ids(&result))
    } else {
        Err(parse_bot_api_error_from_json(&v, status))
    }
}

/// 解析 Bot 转推来源（支持直接粘贴 `https://t.me/<channel>/<msg_id>`、`https://t.me/s/<channel>/<msg_id>`、`https://t.me/c/<id>/<msg_id>`、话题群三段链接，或显式传入 `from_chat_id + message_id`）。
pub fn parse_bot_relay_source(
    post_link: Option<&str>,
    from_chat_id: Option<&str>,
    message_id: Option<i64>,
) -> AppResult<(String, i64)> {
    if let Some(raw_link) = post_link.map(str::trim).filter(|s| !s.is_empty()) {
        let lower_link = raw_link.to_ascii_lowercase();
        let stripped = if lower_link.starts_with("https://") {
            &raw_link[8..]
        } else if lower_link.starts_with("http://") {
            &raw_link[7..]
        } else {
            raw_link
        };
        let lower_stripped = stripped.to_ascii_lowercase();
        let no_www = if lower_stripped.starts_with("www.") {
            &stripped[4..]
        } else {
            stripped
        };
        let lower_host = no_www.to_ascii_lowercase();
        let rest = if lower_host.starts_with("t.me/") {
            &no_www[5..]
        } else if lower_host.starts_with("telegram.me/") {
            &no_www[12..]
        } else if lower_host.starts_with("telegram.dog/") {
            &no_www[13..]
        } else {
            return Err(AppError::bad_request(
                "贴文链接格式不正确（示例：https://t.me/my_channel/123 或 https://t.me/c/1987654321/123）",
            ));
        };
        let path_only = rest.split(['?', '#']).next().unwrap_or("");
        let segs: Vec<&str> = path_only
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if segs.len() >= 3 && segs[0].eq_ignore_ascii_case("c") {
            let internal_id = segs[1];
            let valid_id = !internal_id.is_empty()
                && internal_id.chars().all(|c| c.is_ascii_digit())
                && internal_id.parse::<u64>().ok().is_some_and(|n| n > 0);
            if !valid_id {
                return Err(AppError::bad_request("私有频道链接中的频道 ID 必须为大于 0 的纯数字"));
            }
            let mid_str = segs[segs.len() - 1];
            let mid = mid_str
                .parse::<i64>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| AppError::bad_request("无法从私有频道链接中解析有效的正整数消息 ID"))?;
            return Ok((format!("-100{internal_id}"), mid));
        }
        let pub_segs: &[&str] = if segs.len() >= 3 && segs[0].eq_ignore_ascii_case("s") {
            &segs[1..]
        } else {
            &segs[..]
        };
        if pub_segs.len() >= 2 {
            let uname = pub_segs[0].trim_start_matches('@');
            if uname.len() < 3
                || uname.len() > 64
                || !uname.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                || crate::tasks::workers::is_telegram_reserved_path_segment(uname)
            {
                return Err(AppError::bad_request("贴文链接中的频道/群组用户名无效"));
            }
            let mid_str = pub_segs[pub_segs.len() - 1];
            let mid = mid_str
                .parse::<i64>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| AppError::bad_request("无法从贴文链接中解析有效的正整数消息 ID"))?;
            return Ok((format!("@{uname}"), mid));
        }
        return Err(AppError::bad_request(
            "贴文链接缺少消息 ID（示例：https://t.me/my_channel/123）",
        ));
    }

    let raw_from = from_chat_id.map(str::trim).unwrap_or("");
    if raw_from.is_empty() {
        return Err(AppError::bad_request(
            "请粘贴 Telegram 贴文链接，或同时填写来源 Chat ID 与消息 ID",
        ));
    }
    let clean_from = if let Ok(n) = raw_from.parse::<i64>() {
        if n == 0 || n == i64::MIN {
            return Err(AppError::bad_request("来源 Chat ID 无效"));
        }
        n.to_string()
    } else {
        let uname = raw_from.trim_start_matches('@');
        if uname.len() < 3
            || uname.len() > 64
            || !uname.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(AppError::bad_request(
                "来源 Chat ID 需为数字（如 -100...）或有效 @公开频道名",
            ));
        }
        format!("@{uname}")
    };
    let mid = message_id
        .filter(|&n| n > 0)
        .ok_or_else(|| AppError::bad_request("请填写大于 0 的来源消息 ID"))?;
    Ok((clean_from, mid))
}

/// 通过官方 `copyMessage`（无痕复制，可挂全新内联按钮）或 `forwardMessage`（保留频道来源导流）全介质无损转推消息。
#[allow(clippy::too_many_arguments)]
pub async fn relay_bot_message(
    settings: &AppSettings,
    token: &str,
    target_chat_id: &str,
    from_chat_id: &str,
    message_id: i64,
    drop_author: bool,
    inline_buttons: &[Vec<BotInlineButton>],
    disable_notification: bool,
    protect_content: bool,
) -> Result<i64, BotApiError> {
    let (target_val, _, thread_id) =
        resolve_bot_api_chat_target(target_chat_id).map_err(|description| BotApiError {
            code: 400,
            description,
            retry_after: None,
        migrate_to_chat_id: None,
        })?;
    let method = if drop_author {
        "copyMessage"
    } else {
        "forwardMessage"
    };
    let mut payload = json!({
        "chat_id": target_val,
        "from_chat_id": from_chat_id,
        "message_id": message_id,
        "disable_notification": disable_notification,
    });
    if let Some(tid) = thread_id {
        payload["message_thread_id"] = json!(tid);
    }
    if protect_content {
        payload["protect_content"] = json!(true);
    }
    if drop_author {
        if let Some(markup) = build_inline_keyboard_markup(inline_buttons) {
            payload["reply_markup"] = markup;
        }
    }
    let res = call_bot_api(settings, token, method, payload, 25).await?;
    Ok(res.get("message_id").and_then(Value::as_i64).unwrap_or(0))
}

/// 判断 Telegram Bot API `message` 对象是否为群内系统服务通知（进群/退群/置顶/改群名头像等，用于防大群刷屏自动秒删）。
pub fn is_bot_group_service_message(msg: &Value) -> bool {
    const SERVICE_KEYS: &[&str] = &[
        "new_chat_members",
        "left_chat_member",
        "pinned_message",
        "new_chat_title",
        "new_chat_photo",
        "delete_chat_photo",
        "group_chat_created",
    ];
    SERVICE_KEYS
        .iter()
        .any(|k| msg.get(*k).map(|v| !v.is_null()).unwrap_or(false))
}

/// 判断群系统服务消息在完成入群门禁/欢迎/自动删服务消息后，是否应短路跳过普通消息入库、计数与防刷屏滑窗。
pub fn should_short_circuit_group_service_message(msg: &Value) -> bool {
    if !is_bot_group_service_message(msg) {
        return false;
    }
    let has_text = msg
        .get("text")
        .or_else(|| msg.get("caption"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    !has_text
}

/// 单 Bot 近 14 天每日新增订阅者趋势数据点。
#[derive(Debug, Clone, Serialize)]
pub struct BotDailyGrowthPoint {
    pub date: String,
    pub new_subscribers: usize,
    pub new_private: usize,
    pub new_groups: usize,
}

/// 单 Bot 自动回复规则命中表现排行项。
#[derive(Debug, Clone, Serialize)]
pub struct BotRulePerformanceItem {
    pub id: String,
    pub match_type: String,
    pub pattern: String,
    pub auto_tag: String,
    pub enabled: bool,
    pub hit_count: u64,
    pub share_pct: u32,
}

/// 单 Bot 订阅者分群标签分布排行项。
#[derive(Debug, Clone, Serialize)]
pub struct BotTagDistributionItem {
    pub tag: String,
    pub total: usize,
    pub active: usize,
    pub share_pct: u32,
}

/// 单 Bot 全维运营数据分析与增长漏斗汇总。
#[derive(Debug, Clone, Serialize)]
pub struct BotAnalyticsSummary {
    pub bot_id: String,
    pub total_subscribers: usize,
    pub active_subscribers: usize,
    pub blocked_subscribers: usize,
    pub retention_pct: u32,
    pub private_active: usize,
    pub group_active: usize,
    pub channel_active: usize,
    pub tagged_subscribers: usize,
    pub total_received: u64,
    pub total_sent: u64,
    pub total_rule_hits: u64,
    pub daily_growth_14d: Vec<BotDailyGrowthPoint>,
    pub top_rules: Vec<BotRulePerformanceItem>,
    pub top_tags: Vec<BotTagDistributionItem>,
    pub top_campaigns: Vec<BotCampaignStat>,
}

/// 纯函数：计算单 Bot 过去 14 天新增趋势、留存漏斗、规则命中占比、分群标签分布与深链渠道表现。
pub fn compute_bot_analytics(
    bot: &ManagedBotRecord,
    subs: &[BotSubscriberRecord],
) -> BotAnalyticsSummary {
    let total_subscribers = subs.len();
    let active_subscribers = subs.iter().filter(|s| !s.blocked).count();
    let blocked_subscribers = total_subscribers.saturating_sub(active_subscribers);
    let retention_pct = if total_subscribers > 0 {
        ((active_subscribers * 100) / total_subscribers) as u32
    } else {
        100
    };
    let private_active = subs
        .iter()
        .filter(|s| !s.blocked && s.chat_type == "private")
        .count();
    let channel_active = subs
        .iter()
        .filter(|s| !s.blocked && s.chat_type == "channel")
        .count();
    let group_active = active_subscribers
        .saturating_sub(private_active)
        .saturating_sub(channel_active);
    let tagged_subscribers = subs.iter().filter(|s| !s.tags.is_empty()).count();

    // 1. 构造最近 14 天（含今日）连续日期桶（使用本地日期 YYYY-MM-DD 与 `now_str()` 格式对齐）
    let today = chrono::Local::now().date_naive();
    let mut day_buckets: HashMap<String, (usize, usize, usize)> = HashMap::new();
    let mut day_keys: Vec<String> = Vec::with_capacity(14);
    for offset in (0..14).rev() {
        if let Some(d) = today.checked_sub_days(chrono::Days::new(offset)) {
            let key = d.format("%Y-%m-%d").to_string();
            day_buckets.insert(key.clone(), (0, 0, 0));
            day_keys.push(key);
        }
    }
    for s in subs {
        let day_prefix: String = s.first_seen_at.trim().chars().take(10).collect();
        if let Some(entry) = day_buckets.get_mut(&day_prefix) {
            entry.0 += 1;
            if s.chat_type == "private" {
                entry.1 += 1;
            } else {
                entry.2 += 1;
            }
        }
    }
    let daily_growth_14d: Vec<BotDailyGrowthPoint> = day_keys
        .into_iter()
        .map(|date| {
            let (total, priv_cnt, grp_cnt) = day_buckets.get(&date).copied().unwrap_or((0, 0, 0));
            BotDailyGrowthPoint {
                date,
                new_subscribers: total,
                new_private: priv_cnt,
                new_groups: grp_cnt,
            }
        })
        .collect();

    // 2. 自动回复规则命中排行榜（Top 10）
    let total_rule_hits: u64 = bot.auto_replies.iter().map(|r| r.hit_count).sum();
    let mut top_rules: Vec<BotRulePerformanceItem> = bot
        .auto_replies
        .iter()
        .map(|r| {
            let share_pct = if total_rule_hits > 0 {
                ((r.hit_count.saturating_mul(100)) / total_rule_hits) as u32
            } else {
                0
            };
            BotRulePerformanceItem {
                id: r.id.clone(),
                match_type: r.match_type.clone(),
                pattern: r.pattern.clone(),
                auto_tag: r.auto_tag.clone(),
                enabled: r.enabled,
                hit_count: r.hit_count,
                share_pct,
            }
        })
        .collect();
    top_rules.sort_by(|a, b| b.hit_count.cmp(&a.hit_count).then_with(|| a.pattern.cmp(&b.pattern)));
    top_rules.truncate(10);

    // 3. 订阅者分群标签分布（Top 12）
    let mut tag_map: HashMap<String, (String, usize, usize)> = HashMap::new();
    for s in subs {
        for raw_tag in &s.tags {
            let t = raw_tag.trim();
            if t.is_empty() {
                continue;
            }
            let key = t.to_ascii_lowercase();
            let entry = tag_map
                .entry(key)
                .or_insert_with(|| (t.to_string(), 0, 0));
            entry.1 += 1;
            if !s.blocked {
                entry.2 += 1;
            }
        }
    }
    let mut top_tags: Vec<BotTagDistributionItem> = tag_map
        .into_values()
        .map(|(tag, total, active)| {
            let share_pct = if total_subscribers > 0 {
                ((total * 100) / total_subscribers) as u32
            } else {
                0
            };
            BotTagDistributionItem {
                tag,
                total,
                active,
                share_pct,
            }
        })
        .collect();
    top_tags.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| b.total.cmp(&a.total)).then_with(|| a.tag.cmp(&b.tag)));
    top_tags.truncate(12);

    // 4. Deep-Link 渠道归因排行（Top 12）
    let mut top_campaigns = compute_bot_campaign_stats(subs);
    top_campaigns.truncate(12);

    BotAnalyticsSummary {
        bot_id: bot.id.clone(),
        total_subscribers,
        active_subscribers,
        blocked_subscribers,
        retention_pct,
        private_active,
        group_active,
        channel_active,
        tagged_subscribers,
        total_received: bot.total_received,
        total_sent: bot.total_sent,
        total_rule_hits,
        daily_growth_14d,
        top_rules,
        top_tags,
        top_campaigns,
    }
}

/// 跨 Bot 全矩阵横向对比排行榜单项。
#[derive(Debug, Clone, Serialize)]
pub struct BotMatrixRankItem {
    pub bot_id: String,
    pub name: String,
    pub username: String,
    pub status: String,
    /// `"polling"` | `"webhook"` | `"idle"`
    pub mode: String,
    pub tags: Vec<String>,
    pub total_subscribers: usize,
    pub active_subscribers: usize,
    pub blocked_subscribers: usize,
    pub retention_pct: u32,
    pub new_7d: usize,
    pub total_received: u64,
    pub total_sent: u64,
    pub total_rule_hits: u64,
    pub warning: String,
}

/// 跨多 Bot 同时活跃的高粘性重合客户条目。
#[derive(Debug, Clone, Serialize)]
pub struct BotMatrixOverlapCustomer {
    pub chat_id: i64,
    pub title: String,
    pub username: String,
    pub bot_count: usize,
    pub bot_ids: Vec<String>,
    pub bot_names: Vec<String>,
    pub last_seen_at: String,
}

/// 跨 Bot 全矩阵聚合运营健康与增长对比大屏报告。
#[derive(Debug, Clone, Serialize)]
pub struct BotMatrixAnalyticsReport {
    pub total_bots: usize,
    pub active_bots: usize,
    pub total_subscribers: usize,
    pub active_subscribers: usize,
    pub blocked_subscribers: usize,
    pub avg_retention_pct: u32,
    pub new_7d_total: usize,
    pub total_received: u64,
    pub total_sent: u64,
    pub total_rule_hits: u64,
    pub high_churn_bots: usize,
    #[serde(default)]
    pub unique_subscribers: usize,
    #[serde(default)]
    pub unique_active_subscribers: usize,
    #[serde(default)]
    pub overlapping_subscribers: usize,
    #[serde(default)]
    pub overlap_rate_pct: u32,
    #[serde(default)]
    pub top_overlapping_customers: Vec<BotMatrixOverlapCustomer>,
    pub ranking: Vec<BotMatrixRankItem>,
}

/// 纯函数：汇总多 Bot 矩阵的活跃盘、近 7 天涨粉、留存率与高流失预警排行。
pub fn compute_bot_matrix_analytics(
    bots: &[ManagedBotRecord],
    all_subs: &[BotSubscriberRecord],
    running_bot_ids: &HashSet<String>,
) -> BotMatrixAnalyticsReport {
    let mut subs_by_bot: HashMap<&str, Vec<&BotSubscriberRecord>> = HashMap::new();
    for s in all_subs {
        subs_by_bot.entry(s.bot_id.as_str()).or_default().push(s);
    }

    let cutoff_7d = chrono::Local::now()
        .date_naive()
        .checked_sub_days(chrono::Days::new(6))
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default();

    let mut total_subscribers = 0usize;
    let mut active_subscribers = 0usize;
    let mut blocked_subscribers = 0usize;
    let mut new_7d_total = 0usize;
    let mut total_received = 0u64;
    let mut total_sent = 0u64;
    let mut total_rule_hits = 0u64;
    let mut active_bots = 0usize;
    let mut high_churn_bots = 0usize;
    let mut ranking: Vec<BotMatrixRankItem> = Vec::with_capacity(bots.len());

    for b in bots {
        let b_subs = subs_by_bot.get(b.id.as_str()).map(Vec::as_slice).unwrap_or(&[]);
        let b_total = b_subs.len();
        let b_active = b_subs.iter().filter(|s| !s.blocked).count();
        let b_blocked = b_total.saturating_sub(b_active);
        let b_retention = if b_total > 0 {
            ((b_active * 100) / b_total) as u32
        } else {
            100
        };
        let b_new_7d = b_subs
            .iter()
            .filter(|s| {
                let d: String = s.first_seen_at.trim().chars().take(10).collect();
                d.len() == 10 && d >= cutoff_7d
            })
            .count();
        let b_hits: u64 = b.auto_replies.iter().map(|r| r.hit_count).sum();
        let mode = if running_bot_ids.contains(&b.id) {
            "polling"
        } else if !b.webhook_url.trim().is_empty() && b.status != "Token异常" {
            "webhook"
        } else {
            "idle"
        };
        if mode != "idle" && b.status != "Token异常" {
            active_bots += 1;
        }
        let is_high_churn = b_total >= 5 && b_retention < 70;
        if is_high_churn {
            high_churn_bots += 1;
        }
        let warning = if b.status != "正常" {
            format!("状态异常({})", b.status)
        } else if !b.webhook_last_error.trim().is_empty() {
            "Webhook 报错".to_string()
        } else if is_high_churn {
            format!("拉黑流失偏高({}%)", 100u32.saturating_sub(b_retention))
        } else {
            String::new()
        };

        total_subscribers += b_total;
        active_subscribers += b_active;
        blocked_subscribers += b_blocked;
        new_7d_total += b_new_7d;
        total_received = total_received.saturating_add(b.total_received);
        total_sent = total_sent.saturating_add(b.total_sent);
        total_rule_hits = total_rule_hits.saturating_add(b_hits);

        ranking.push(BotMatrixRankItem {
            bot_id: b.id.clone(),
            name: b.name.clone(),
            username: b.username.clone(),
            status: b.status.clone(),
            mode: mode.to_string(),
            tags: b.tags.clone(),
            total_subscribers: b_total,
            active_subscribers: b_active,
            blocked_subscribers: b_blocked,
            retention_pct: b_retention,
            new_7d: b_new_7d,
            total_received: b.total_received,
            total_sent: b.total_sent,
            total_rule_hits: b_hits,
            warning,
        });
    }

    ranking.sort_by(|a, b| {
        b.active_subscribers
            .cmp(&a.active_subscribers)
            .then_with(|| b.new_7d.cmp(&a.new_7d))
            .then_with(|| b.total_received.cmp(&a.total_received))
            .then_with(|| a.name.cmp(&b.name))
    });

    let avg_retention_pct = if total_subscribers > 0 {
        ((active_subscribers * 100) / total_subscribers) as u32
    } else {
        100
    };

    // 跨授权 Bot 去重独立受众与多 Bot 重合客户分析（仅统计当前授权 bots 集合内的订阅者，天然遵守 RBAC）
    let bot_name_map: HashMap<&str, String> = bots
        .iter()
        .map(|b| (b.id.as_str(), b.display_label()))
        .collect();
    struct OverlapAcc {
        title: String,
        username: String,
        any_active: bool,
        last_seen_at: String,
        bot_ids: Vec<String>,
        bot_names: Vec<String>,
    }
    let mut by_chat: HashMap<i64, OverlapAcc> = HashMap::new();
    for s in all_subs {
        if s.chat_id == 0 {
            continue;
        }
        let Some(bname) = bot_name_map.get(s.bot_id.as_str()) else {
            continue;
        };
        let acc = by_chat.entry(s.chat_id).or_insert_with(|| OverlapAcc {
            title: s.title.clone(),
            username: s.username.clone(),
            any_active: !s.blocked,
            last_seen_at: s.last_seen_at.clone(),
            bot_ids: Vec::new(),
            bot_names: Vec::new(),
        });
        if !s.blocked {
            acc.any_active = true;
        }
        if acc.title.trim().is_empty() && !s.title.trim().is_empty() {
            acc.title = s.title.clone();
        }
        if acc.username.trim().is_empty() && !s.username.trim().is_empty() {
            acc.username = s.username.clone();
        }
        if s.last_seen_at > acc.last_seen_at {
            acc.last_seen_at = s.last_seen_at.clone();
        }
        if !acc.bot_ids.iter().any(|id| id == &s.bot_id) {
            acc.bot_ids.push(s.bot_id.clone());
            acc.bot_names.push(bname.clone());
        }
    }
    let unique_subscribers = by_chat.len();
    let unique_active_subscribers = by_chat.values().filter(|v| v.any_active).count();
    let overlapping_subscribers = by_chat.values().filter(|v| v.bot_ids.len() >= 2).count();
    let overlap_rate_pct = if unique_subscribers > 0 {
        ((overlapping_subscribers * 100) / unique_subscribers) as u32
    } else {
        0
    };
    let mut top_overlapping_customers: Vec<BotMatrixOverlapCustomer> = by_chat
        .into_iter()
        .filter(|(_, v)| v.bot_ids.len() >= 2 && v.any_active)
        .map(|(chat_id, v)| BotMatrixOverlapCustomer {
            chat_id,
            title: if v.title.trim().is_empty() {
                format!("用户 {chat_id}")
            } else {
                v.title
            },
            username: v.username,
            bot_count: v.bot_ids.len(),
            bot_ids: v.bot_ids,
            bot_names: v.bot_names,
            last_seen_at: v.last_seen_at,
        })
        .collect();
    top_overlapping_customers.sort_by(|a, b| {
        b.bot_count
            .cmp(&a.bot_count)
            .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
            .then_with(|| a.chat_id.cmp(&b.chat_id))
    });
    top_overlapping_customers.truncate(15);

    BotMatrixAnalyticsReport {
        total_bots: bots.len(),
        active_bots,
        total_subscribers,
        active_subscribers,
        blocked_subscribers,
        avg_retention_pct,
        new_7d_total,
        total_received,
        total_sent,
        total_rule_hits,
        high_churn_bots,
        unique_subscribers,
        unique_active_subscribers,
        overlapping_subscribers,
        overlap_rate_pct,
        top_overlapping_customers,
        ranking,
    }
}
