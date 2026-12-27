//! 7×24 频道 / 群组实时搬运与 AI 洗稿转发执行器（`TaskKind::ChannelRelay`）。
//!
//! 特性：
//! - 持久化记录每个源频道/群的高水位 `last_msg_id`（存放在 `task.stats.watermarks`），容器重启自动断点续传；
//! - 支持关键词白名单、广告/排除词拦截、顺序文本替换、去外链/水印、追加自有尾部文案以及 OpenAI 兼容 AI 自动洗稿；
//! - 未改写正文时优先使用原生 `ForwardMessages`（支持 `drop_author` 无痕转发并完整保留原图/视频/文件/相册）；
//! - 改写正文或 AI 洗稿后支持 `copy_media` 附带改写配文或纯文发送至多个自有频道/群组。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::Local;
use grammers_client::Client;
use grammers_client::media::Media;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::error::{WaitKind, extract_wait_error, safe_invocation_error};
use crate::models::{BotInlineButton, BroadcastTarget, TaskRecord};
use crate::notify::rewrite_relay_text_with_ai;
use crate::scheduler::is_within_active_window;
use crate::storage::now_str;
use crate::tasks::TaskManager;
use crate::tasks::workers::auto_reply_tasks::{
    compute_poll_flood_backoff_secs, message_matches_forum_topic,
};
use crate::telegram::bot_ops::{
    BotActivityEvent, BotAlbumPhotoPart, BotRunnerManager, send_bot_document_bytes,
    send_bot_document_file_id, send_bot_media_group, send_bot_media_group_bytes,
    send_bot_message_protected, send_bot_photo_bytes_protected,
};
use crate::telegram::broadcast_ops::{
    apply_message_options, build_formatted_caption, build_formatted_message,
    forward_messages_batch_with_options, send_document_with_cache, send_photo_with_cache,
};
use crate::telegram::group_ops::{load_dialog_map, peer_ref_from_parts};
use crate::telegram::limiter::{WaitOutcome, pick_interval, request_with_wait, sleep_with_countdown};
use crate::telegram::parser::{TemplateContext, render_message_template};

/// 单条文本替换规则（定义于 [`crate::models::TextReplacementRule`] 并在此再导出以兼容现有引用）。
pub use crate::models::TextReplacementRule;

/// 频道 / 群组 7×24 实时搬运任务配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChannelRelayTaskConfig {
    /// 监听的源频道 / 群组列表（均使用首个源的 `account_id` 作为读取号）
    pub sources: Vec<BroadcastTarget>,
    /// 搬运发布的目标频道 / 群组列表（支持多账号或与源同账号）
    pub targets: Vec<BroadcastTarget>,
    /// 轮询检查新消息间隔（秒，默认 15，最低 5）
    #[serde(default = "default_relay_poll")]
    pub poll_interval_secs: u64,
    /// 发送至多个目标时的间隔（秒，默认 3）
    #[serde(default = "default_relay_send_interval")]
    pub send_interval: u64,
    #[serde(default)]
    pub send_interval_max: Option<u64>,
    /// 关键词白名单（非空时仅搬运包含任一关键词的消息）
    #[serde(default)]
    pub include_keywords: Vec<String>,
    /// 排除词 / 广告屏蔽词（命中任一词即跳过不搬运）
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    /// 顺序文本替换规则（如将源频道 `@old` 替换为 `@my_brand`）
    #[serde(default)]
    pub replacements: Vec<TextReplacementRule>,
    /// 自动剥离原文中的 `http(s)://...` / `t.me/...` 链接与 `@username` 引流词
    #[serde(default)]
    pub strip_links: bool,
    /// 搬运后统一拼接在正文顶部的头部前缀（支持 Spintax 与 `{{group_title}}`）
    #[serde(default)]
    pub prepend_header: String,
    /// 搬运后追加在底部的自有品牌/客服尾部文案（支持 Spintax 与 `{{group_title}}`）
    #[serde(default)]
    pub append_footer: String,
    /// 无痕复制转发（隐藏原频道转发标识）
    #[serde(default = "default_relay_true")]
    pub drop_author: bool,
    /// 启用 AI 大模型自动洗稿 / 跨语种改写（复用系统设置的 OpenAI 兼容接口）
    #[serde(default)]
    pub ai_rewrite: bool,
    /// AI 洗稿 / 翻译要求提示词
    #[serde(default)]
    pub ai_prompt: String,
    /// 禁用网页链接预览
    #[serde(default)]
    pub no_webpage: bool,
    /// 静默发送（无通知提示音）
    #[serde(default)]
    pub silent: bool,
    /// 可选值守活跃时段（本地 `HH:MM`）
    #[serde(default)]
    pub active_start: Option<String>,
    #[serde(default)]
    pub active_end: Option<String>,
    /// 可选 7×24 热备替补标签池：发布号发生登录失效/封禁/受限时，自动从该标签拉起健康号接管目标发布
    #[serde(default)]
    pub standby_tag: String,
    /// 首次启动无历史水位时自动回溯搬运的源频道最近历史帖条数（0 表示跳过历史仅搬新帖，最大 30）
    #[serde(default)]
    pub backfill_count: usize,
    /// 是否跳过源频道中的二手转发帖（含 `forward_header`）
    #[serde(default)]
    pub skip_forwarded: bool,
    /// 是否跳过无文字配文的纯图片/贴纸/语音等纯媒体帖
    #[serde(default)]
    pub skip_media_only: bool,
    /// 是否仅搬运含图片/视频/文档等媒体附件的帖子（跳过纯文字消息）
    #[serde(default)]
    pub require_media: bool,
    /// 跨源内容指纹去重窗口（分钟，0 表示关闭，上限 10080 = 7 天）
    #[serde(default)]
    pub dedup_window_mins: u64,
    /// 清洗后正文最短字数门槛（0 表示不限，上限 2000，用于过滤短噪音消息）
    #[serde(default)]
    pub min_text_len: usize,
    /// 可选：托管 Bot 协同发布 ID（非空时通过官方 Bot API 发布至目标频道/群组，支持贴底 CTA 按钮与防转发保护）
    #[serde(default)]
    pub publish_bot_id: String,
    /// Bot 协同发布的目标频道/群组列表（支持 `@channel` 或 `-100...` 数字 Chat ID，最多 50 个）
    #[serde(default)]
    pub publish_bot_targets: Vec<String>,
    /// Bot 协同发布每条帖子贴底附带的多行官方 CTA 内联按钮
    #[serde(default)]
    pub publish_bot_buttons: Vec<Vec<BotInlineButton>>,
    /// Bot 协同发布是否启用防转发/防保存保护（`protect_content`）
    #[serde(default)]
    pub publish_bot_protect_content: bool,
    /// Bot 协同发布成功后是否静默自动置顶该帖（`pinChatMessage`）
    #[serde(default)]
    pub publish_bot_pin_after_send: bool,
    /// Bot 协同发布后持久化定时自动撤回分钟数（0=不撤回，1–1440 分钟，跨容器重启生效）
    #[serde(default)]
    pub publish_bot_auto_delete_after_mins: u64,
}

pub(crate) fn rewrite_bot_relay_target_for_migration(orig: &str, new_cid: i64) -> String {
    let (_, topic_id) = crate::telegram::bot_ops::parse_bot_chat_target_and_thread(orig);
    match topic_id {
        Some(tid) if tid > 0 => format!("{new_cid}#{tid}"),
        _ => new_cid.to_string(),
    }
}

/// 渲染频道搬运 Bot 协同发布的贴底内联按钮：先展开按钮文案 Spintax，再单遍替换 `{{group_title}}` / `{source_title}` / `{date}` / `{time}`（杜绝源频道名触发二次注入）。
pub(crate) fn render_relay_bot_buttons(
    rows: &[Vec<BotInlineButton>],
    source_title: &str,
) -> Vec<Vec<BotInlineButton>> {
    let clean_src = source_title.trim();
    let now = chrono::Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let time_str = now.format("%H:%M").to_string();
    let render_one = |raw: &str| {
        let spun = crate::telegram::parser::render_spintax(raw);
        crate::telegram::bot_ops::render_bot_tokens_single_pass(&spun, |key| match key {
            "group_title" | "source_title" => Some(clean_src),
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
                        let rendered_lbl = render_one(&out.text);
                        let trimmed_lbl = crate::telegram::parser::truncate_telegram_text(
                            rendered_lbl.trim(),
                            64,
                        )
                        .into_owned();
                        if !trimmed_lbl.is_empty() {
                            out.text = trimmed_lbl;
                        }
                    }
                    if !out.copy_text.trim().is_empty() {
                        let rendered_copy = render_one(&out.copy_text);
                        out.copy_text = crate::telegram::parser::truncate_telegram_text(
                            rendered_copy.trim(),
                            256,
                        )
                        .into_owned();
                    }
                    out
                })
                .collect()
        })
        .collect()
}

/// 归一化 Bot 频道搬运发布目标列表：支持 `-100...` 数字 Chat ID、`@username` 或 `t.me/username` 链接，自动去重并限制最多 50 个。
pub fn normalize_bot_relay_targets(raw: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        let s = item.trim();
        if s.is_empty() {
            continue;
        }
        let (base_raw, topic_opt) =
            crate::telegram::bot_ops::parse_bot_chat_target_and_thread(s);
        let base_norm = if let Some(num) = super::parse_invite_group_id(&base_raw) {
            num.to_string()
        } else {
            let trimmed = crate::telegram::history_ops::normalize_telegram_username_input(&base_raw);
            if trimmed.len() < 3
                || trimmed.len() > 64
                || trimmed.starts_with('+')
                || super::is_telegram_reserved_path_segment(&trimmed)
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                continue;
            }
            format!("@{trimmed}")
        };
        let normalized = match topic_opt {
            Some(tid) if tid > 0 => format!("{base_norm}#{tid}"),
            _ => base_norm,
        };
        if seen.insert(normalized.to_ascii_lowercase()) {
            out.push(normalized);
            if out.len() >= 50 {
                break;
            }
        }
    }
    out
}

/// 纯函数：检测 Bot 协同发布目标中的数字 Chat ID（含 `-100{id}` 频道完整格式）是否与监听源 `group_id` 重叠，防止 7×24 自转发死循环。
pub fn find_bot_relay_self_loop(
    sources: &[BroadcastTarget],
    bot_targets: &[String],
) -> Vec<String> {
    let mut src_ids: HashSet<i64> = HashSet::new();
    for s in sources {
        if s.group_id == 0 || s.group_id == i64::MIN {
            continue;
        }
        let abs = s.group_id.abs();
        src_ids.insert(s.group_id);
        src_ids.insert(abs);
        src_ids.insert(-abs);
        if abs < 1_000_000_000_000 {
            if let Some(bot_id) = 1_000_000_000_000i64
                .checked_add(abs)
                .and_then(i64::checked_neg)
            {
                src_ids.insert(bot_id);
            }
        } else if abs > 1_000_000_000_000 {
            src_ids.insert(abs - 1_000_000_000_000);
        }
    }
    let mut overlaps = Vec::new();
    for raw in bot_targets {
        let (base_raw, _) = crate::telegram::bot_ops::parse_bot_chat_target_and_thread(raw);
        if let Ok(cid) = base_raw.parse::<i64>() {
            if src_ids.contains(&cid) {
                overlaps.push(raw.trim().to_string());
            }
        }
    }
    overlaps
}

/// 结合持久化群组缓存检测 Bot 协同发布目标是否与监听源频道重叠：
/// 同时拦截数字 Chat ID（含 `-100{id}`）与公开 `@channel_username`（含 `#topic_id` 后缀），彻底杜绝 7×24 自转发死循环。
pub fn find_bot_relay_self_loop_with_storage(
    storage: &crate::storage::Storage,
    sources: &[BroadcastTarget],
    bot_targets: &[String],
) -> Vec<String> {
    let mut overlaps = find_bot_relay_self_loop(sources, bot_targets);
    let mut seen_overlaps: HashSet<String> = overlaps
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let mut src_usernames: HashSet<String> = HashSet::new();
    let mut by_acc: HashMap<&str, HashSet<i64>> = HashMap::new();
    for s in sources {
        let aid = s.account_id.trim();
        if !aid.is_empty() && s.group_id != 0 {
            by_acc.entry(aid).or_default().insert(s.group_id);
        }
    }
    for (aid, gids) in by_acc {
        if let Ok(Some((_, _, _, groups))) = storage.get_joined_groups_cache(aid) {
            for g in groups {
                if gids.contains(&g.id) {
                    let u = g.username.trim().trim_start_matches('@').to_ascii_lowercase();
                    if !u.is_empty() {
                        src_usernames.insert(u);
                    }
                }
            }
        }
    }
    if src_usernames.is_empty() {
        return overlaps;
    }

    for raw in bot_targets {
        let (base_raw, _) = crate::telegram::bot_ops::parse_bot_chat_target_and_thread(raw);
        if base_raw.parse::<i64>().is_ok() {
            continue;
        }
        let uname = base_raw
            .trim()
            .trim_start_matches('@')
            .to_ascii_lowercase();
        if !uname.is_empty() && src_usernames.contains(&uname) {
            let trimmed = raw.trim().to_string();
            if seen_overlaps.insert(trimmed.to_ascii_lowercase()) {
                overlaps.push(trimmed);
            }
        }
    }
    overlaps
}

fn infer_relay_media_mime(filename: &str, is_photo: bool) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    if is_photo {
        if lower.ends_with(".png") {
            "image/png"
        } else if lower.ends_with(".webp") {
            "image/webp"
        } else {
            "image/jpeg"
        }
    } else if lower.ends_with(".mp4") {
        "video/mp4"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else if lower.ends_with(".zip") {
        "application/zip"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else {
        "application/octet-stream"
    }
}

fn default_relay_poll() -> u64 {
    15
}
fn default_relay_send_interval() -> u64 {
    3
}
fn default_relay_true() -> bool {
    true
}

/// 根据源频道按时间倒序（最新在前）拉取到的消息 ID 列表与冷启动回溯条数，计算初始高水位。
///
/// 后续轮询只搬运 `msg_id > watermark` 的消息：
/// - `backfill_count == 0`：水位即最新一条 ID，跳过全部历史帖；
/// - `backfill_count > 0` 且总条数 > `backfill_count`：水位设为第 `backfill_count` 条（0-based），
///   从而首轮刚好回溯最新的 `backfill_count` 条历史帖；
/// - `backfill_count > 0` 且频道总消息数 <= `backfill_count`：水位为 0，回溯当前全部消息。
pub fn compute_backfill_watermark(newest_ids: &[i32], backfill_count: usize) -> i32 {
    if newest_ids.is_empty() {
        return 0;
    }
    let bf = backfill_count.min(30);
    if bf == 0 {
        return newest_ids[0];
    }
    newest_ids.get(bf).copied().unwrap_or(0)
}

/// 为新拉起的热备账号解析源/目标频道的 `PeerRef`：
/// - 优先从热备账号自身对话列表匹配真实 `PeerRef`；
/// - 严禁复用已失效旧账号的频道 `access_hash`（MTProto 中 `access_hash` 按账号隔离，跨号复用必定触发 `CHANNEL_INVALID`），
///   仅对不依赖 `access_hash` 的传统普通群（`peer_kind == "chat"`）允许按群 ID 回退。
pub(crate) fn resolve_standby_peer<T>(
    dialog_map: &HashMap<i64, (T, PeerRef)>,
    target: &BroadcastTarget,
) -> Option<PeerRef> {
    if let Some((_, p)) = dialog_map.get(&target.group_id) {
        return Some(*p);
    }
    if target.peer_kind == "chat" {
        return peer_ref_from_parts(target.group_id, None);
    }
    None
}

/// 生成频道搬运任务明细唯一键（包含可选论坛子话题 ID，避免同群不同话题发生明细覆盖冲突）。
pub(crate) fn format_relay_item_key(
    source_group_id: i64,
    primary_mid: i32,
    target_group_id: i64,
    topic_id: Option<i32>,
) -> String {
    match topic_id {
        Some(tid) => format!("relay:{source_group_id}:{primary_mid}:{target_group_id}:t{tid}"),
        None => format!("relay:{source_group_id}:{primary_mid}:{target_group_id}"),
    }
}

/// 纯函数：筛出搬运目标中已命中近 7 日禁言/拒发账本的 `(account_id, group_id, group_title, reason)` 列表。
pub(crate) fn find_relay_write_blocked_targets(
    targets: &[BroadcastTarget],
    write_blocks: &HashMap<(String, i64), (i64, String)>,
) -> Vec<(String, i64, String, String)> {
    let mut blocked = Vec::new();
    for t in targets {
        if let Some((_, reason)) = write_blocks.get(&(t.account_id.clone(), t.group_id)) {
            blocked.push((
                t.account_id.clone(),
                t.group_id,
                t.group_title.clone(),
                reason.clone(),
            ));
        }
    }
    blocked
}

/// 内容类型前置过滤（在关键词/替换管线之前执行），返回跳过原因 `Some(...)` 或允许继续 `None`。
#[cfg(test)]
pub fn should_skip_relay_content(
    raw_text: &str,
    has_media: bool,
    is_forwarded: bool,
    skip_forwarded: bool,
    skip_media_only: bool,
) -> Option<&'static str> {
    should_skip_relay_content_ext(
        raw_text,
        has_media,
        is_forwarded,
        skip_forwarded,
        skip_media_only,
        false,
    )
}

/// 扩展版内容类型前置过滤（含 `require_media` 仅搬运含媒体帖过滤）。
pub fn should_skip_relay_content_ext(
    raw_text: &str,
    has_media: bool,
    is_forwarded: bool,
    skip_forwarded: bool,
    skip_media_only: bool,
    require_media: bool,
) -> Option<&'static str> {
    if skip_forwarded && is_forwarded {
        return Some("已开启「跳过二手转发帖」，该条原为转发消息已拦截跳过");
    }
    if require_media && !has_media {
        return Some("已开启「仅搬运含媒体帖」，该条为纯文字消息已拦截跳过");
    }
    if skip_media_only && raw_text.trim().is_empty() && has_media {
        return Some("已开启「跳过纯媒体无文案帖」，该条无文字配文已拦截跳过");
    }
    None
}

fn strip_relay_links_and_mentions(text: &str) -> String {
    static RE_HTTP_URL: OnceLock<regex::Regex> = OnceLock::new();
    static RE_TG_LINK: OnceLock<regex::Regex> = OnceLock::new();
    static RE_TG_MENTION: OnceLock<regex::Regex> = OnceLock::new();

    let re_http = RE_HTTP_URL.get_or_init(|| {
        regex::Regex::new(r#"(?i)(?:https?|tg)://[^\s<>"'()\[\]{}，。；：！？（）【】《》]+"#)
            .expect("valid http/tg url regex")
    });
    let re_tg = RE_TG_LINK.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)(?P<pre>^|[^A-Za-z0-9._/-])(?:www\.)?(?:t\.me|telegram\.me|telegram\.dog)/[A-Za-z0-9_+/?=&%.-]+"#,
        )
        .expect("valid telegram link regex")
    });
    let re_mention = RE_TG_MENTION.get_or_init(|| {
        regex::Regex::new(r#"(?P<pre>^|[^A-Za-z0-9._-])(?P<mention>@[A-Za-z][A-Za-z0-9_]+)"#)
            .expect("valid telegram mention regex")
    });

    let step1 = re_http.replace_all(text, "");
    let step2 = re_tg.replace_all(&step1, "$pre");
    let step3 = re_mention.replace_all(&step2, |caps: &regex::Captures| {
        let pre = caps.name("pre").map(|m| m.as_str()).unwrap_or("");
        let mention = caps.name("mention").map(|m| m.as_str()).unwrap_or("");
        let uname_len = mention.len().saturating_sub(1);
        if (4..=32).contains(&uname_len) {
            pre.to_string()
        } else {
            caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
        }
    });

    step3
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// 校验频道搬运文本替换规则中的正则表达式合法性与编译复杂度上限，在保存/启动前拦截非法正则。
pub fn validate_relay_replacements(rules: &[TextReplacementRule]) -> crate::error::AppResult<()> {
    for (idx, r) in rules.iter().enumerate() {
        let pat = r.find.trim();
        if r.is_regex && !pat.is_empty() {
            regex::RegexBuilder::new(pat)
                .size_limit(1 << 20)
                .dfa_size_limit(1 << 20)
                .build()
                .map_err(|e| {
                    crate::error::AppError::bad_request(format!(
                        "第 {} 条正则替换规则语法无效（{pat}）：{e}",
                        idx + 1
                    ))
                })?;
        }
    }
    Ok(())
}

/// 生成跨源内容去重指纹（剥离链接/@提及/标点空白并统一小写后取 SHA-256 前 24 位十六进制）；
/// 有效字符不足 12 位时返回 `None`（避免极短通用配文如「最新通知」触发误杀）。
pub fn compute_relay_dedup_fingerprint(body_text: &str) -> Option<String> {
    let stripped = strip_relay_links_and_mentions(body_text);
    let norm: String = stripped
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .take(512)
        .collect();
    if norm.chars().count() < 12 {
        return None;
    }
    let digest = Sha256::digest(norm.as_bytes());
    Some(hex::encode(&digest[..12]))
}

fn load_seen_hashes(stats: &serde_json::Value) -> HashMap<String, i64> {
    let mut out = HashMap::new();
    if let Some(obj) = stats.get("seen_hashes").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(ts) = v.as_i64() {
                out.insert(k.clone(), ts);
            }
        }
    }
    out
}

fn prune_and_save_seen_hashes(
    stats: &mut serde_json::Value,
    seen: &mut HashMap<String, i64>,
    now_ts: i64,
    window_secs: i64,
) {
    let cutoff = now_ts.saturating_sub(window_secs.max(60));
    seen.retain(|_, ts| *ts >= cutoff);
    if seen.len() > 2000 {
        let mut pairs: Vec<(String, i64)> = seen.drain().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1));
        pairs.truncate(1500);
        for (k, ts) in pairs {
            seen.insert(k, ts);
        }
    }
    let mut map = serde_json::Map::new();
    for (k, v) in seen.iter() {
        map.insert(k.clone(), serde_json::json!(v));
    }
    if let Some(obj) = stats.as_object_mut() {
        obj.insert("seen_hashes".into(), serde_json::Value::Object(map));
    } else {
        *stats = serde_json::json!({ "seen_hashes": map });
    }
}

/// 纯函数正文过滤与预处理管线（排除词 / 白名单 / 顺序替换含可选正则 / 剥离外链与 @提及，不含头尾文案）：
/// - 返回 `None` 表示被白名单或排除词拦截跳过；
/// - 返回 `Some((body_text, was_modified))` 表示允许进入后续 AI 洗稿与头尾拼接。
pub fn apply_relay_body_pipeline(
    raw_text: &str,
    include_keywords: &[String],
    exclude_keywords: &[String],
    replacements: &[TextReplacementRule],
    strip_links: bool,
) -> Option<(String, bool)> {
    let lower = raw_text.to_lowercase();
    for ex in exclude_keywords {
        let k = ex.trim().to_lowercase();
        if !k.is_empty() && lower.contains(&k) {
            return None;
        }
    }
    let active_inc: Vec<String> = include_keywords
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if !active_inc.is_empty() && !active_inc.iter().any(|k| lower.contains(k)) {
        return None;
    }

    const MAX_RELAY_BODY_BYTES: usize = 64 * 1024;
    let mut text = if raw_text.len() > MAX_RELAY_BODY_BYTES {
        let mut cut = MAX_RELAY_BODY_BYTES;
        while cut > 0 && !raw_text.is_char_boundary(cut) {
            cut -= 1;
        }
        raw_text[..cut].to_string()
    } else {
        raw_text.to_string()
    };
    let mut modified = false;

    for r in replacements {
        let find = r.find.trim();
        if find.is_empty() {
            continue;
        }
        if r.is_regex {
            if let Ok(re) = regex::RegexBuilder::new(find)
                .size_limit(1 << 20)
                .dfa_size_limit(1 << 20)
                .build()
            {
                if re.is_match(&text) {
                    let replaced = re.replace_all(&text, r.replace.as_str()).into_owned();
                    let bounded = if replaced.len() > MAX_RELAY_BODY_BYTES {
                        let mut c = MAX_RELAY_BODY_BYTES;
                        while c > 0 && !replaced.is_char_boundary(c) {
                            c -= 1;
                        }
                        replaced[..c].to_string()
                    } else {
                        replaced
                    };
                    if bounded != text {
                        text = bounded;
                        modified = true;
                    }
                }
            }
            continue;
        }
        if text.contains(find) {
            // 有界替换，杜绝多条链式替换触发指数级字符串膨胀导致 OOM 进程崩溃
            let mut out = String::with_capacity(text.len().min(MAX_RELAY_BODY_BYTES));
            let mut last = 0usize;
            for (idx, _) in text.match_indices(find) {
                let seg = &text[last..idx];
                if out.len().saturating_add(seg.len()) > MAX_RELAY_BODY_BYTES {
                    let rem = MAX_RELAY_BODY_BYTES.saturating_sub(out.len());
                    let mut c = rem.min(seg.len());
                    while c > 0 && !seg.is_char_boundary(c) {
                        c -= 1;
                    }
                    out.push_str(&seg[..c]);
                    last = text.len();
                    break;
                }
                out.push_str(seg);
                if out.len().saturating_add(r.replace.len()) > MAX_RELAY_BODY_BYTES {
                    let rem = MAX_RELAY_BODY_BYTES.saturating_sub(out.len());
                    let mut c = rem.min(r.replace.len());
                    while c > 0 && !r.replace.is_char_boundary(c) {
                        c -= 1;
                    }
                    out.push_str(&r.replace[..c]);
                    last = text.len();
                    break;
                }
                out.push_str(&r.replace);
                last = idx + find.len();
            }
            if last < text.len() {
                let tail = &text[last..];
                if out.len().saturating_add(tail.len()) > MAX_RELAY_BODY_BYTES {
                    let rem = MAX_RELAY_BODY_BYTES.saturating_sub(out.len());
                    let mut c = rem.min(tail.len());
                    while c > 0 && !tail.is_char_boundary(c) {
                        c -= 1;
                    }
                    out.push_str(&tail[..c]);
                } else {
                    out.push_str(tail);
                }
            }
            text = out;
            modified = true;
        }
    }

    if strip_links && !text.is_empty() {
        let joined = strip_relay_links_and_mentions(&text);
        if joined != text.trim() {
            text = joined;
            modified = true;
        }
    }

    Some((text, modified))
}

/// 渲染搬运尾部品牌文案（支持 Spintax 与 `{{group_title}}`）。
pub fn render_relay_footer(append_footer: &str, source_title: &str) -> String {
    let footer_raw = append_footer.trim();
    if footer_raw.is_empty() {
        return String::new();
    }
    let ctx = TemplateContext {
        group_title: source_title,
        ..Default::default()
    };
    render_message_template(footer_raw, &ctx).trim().to_string()
}

/// 将已渲染的顶部前缀与底部品牌尾巴拼接至正文首尾，返回 `(最终文本, 是否发生了拼接改动)`。
pub fn combine_relay_affixes(
    rendered_header: &str,
    body: &str,
    rendered_footer: &str,
) -> (String, bool) {
    let h = rendered_header.trim();
    let b = body.trim();
    let f = rendered_footer.trim();
    let modified = !h.is_empty() || !f.is_empty();
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if !h.is_empty() {
        parts.push(h);
    }
    if !b.is_empty() {
        parts.push(b);
    }
    if !f.is_empty() {
        parts.push(f);
    }
    if parts.is_empty() {
        (body.to_string(), false)
    } else {
        (parts.join("\n\n"), modified)
    }
}

/// 将已渲染的品牌尾部文案拼接至正文末尾，返回 `(最终文本, 是否发生了拼接改动)`。
#[cfg(test)]
pub fn append_rendered_relay_footer(body: &str, rendered_footer: &str) -> (String, bool) {
    combine_relay_affixes("", body, rendered_footer)
}

fn truncate_to_utf16_units(s: &str, max_units: usize) -> String {
    if max_units == 0 {
        return String::new();
    }
    let mut used = 0usize;
    let mut out = String::new();
    for ch in s.chars() {
        let u = ch.len_utf16();
        if used + u > max_units {
            break;
        }
        out.push(ch);
        used += u;
    }
    out
}

/// 按 Telegram MTProto UTF-16 码元上限（媒体配文 1024、纯文本 4096）安全裁剪搬运文本，
/// 在超长时优先完整保留顶部品牌前缀与底部品牌尾巴并裁剪过长正文。
pub fn fit_relay_text_with_affixes(
    rendered_header: &str,
    body: &str,
    rendered_footer: &str,
    max_utf16_units: usize,
) -> String {
    if max_utf16_units == 0 {
        return String::new();
    }
    let h = rendered_header.trim();
    let b = body.trim();
    let f = rendered_footer.trim();
    if h.is_empty() && b.is_empty() && f.is_empty() {
        return String::new();
    }
    let (combined, _) = combine_relay_affixes(h, b, f);
    if combined.encode_utf16().count() <= max_utf16_units {
        return combined;
    }
    if h.is_empty() && f.is_empty() {
        let clipped = truncate_to_utf16_units(b, max_utf16_units.saturating_sub(1));
        return format!("{}…", clipped.trim_end());
    }
    let h_units = h.encode_utf16().count();
    let f_units = f.encode_utf16().count();
    let sep_units = (if !h.is_empty() && !b.is_empty() { 2 } else { 0 })
        + (if !f.is_empty() && (!b.is_empty() || !h.is_empty()) { 2 } else { 0 });
    let affix_total = h_units + f_units + sep_units;
    if !b.is_empty() && affix_total + 2 <= max_utf16_units {
        let body_budget = max_utf16_units - affix_total - 1;
        let clipped_b = format!("{}…", truncate_to_utf16_units(b, body_budget).trim_end());
        return combine_relay_affixes(h, &clipped_b, f).0;
    }
    // 极端场景：头尾本身超出上限，优先保留尾部与截断头部
    let (affix_only, _) = combine_relay_affixes(h, "", f);
    if affix_only.encode_utf16().count() <= max_utf16_units {
        return affix_only;
    }
    if !f.is_empty() && f_units <= max_utf16_units {
        return f.to_string();
    }
    let clipped = truncate_to_utf16_units(&affix_only, max_utf16_units.saturating_sub(1));
    format!("{}…", clipped.trim_end())
}

/// 按 Telegram MTProto 的 UTF-16 码元上限（媒体配文 1024、纯文本 4096）安全裁剪搬运文本，
/// 在超长时优先完整保留底部自有品牌尾巴并截断过长正文，防止触发 `MEDIA_CAPTION_TOO_LONG` / `MESSAGE_TOO_LONG`。
pub fn fit_relay_text_to_telegram_limit(
    body: &str,
    rendered_footer: &str,
    max_utf16_units: usize,
) -> String {
    fit_relay_text_with_affixes("", body, rendered_footer, max_utf16_units)
}

/// 纯函数文本过滤与洗稿预处理管线（供单元测试兼容调用）：
/// - 返回 `None` 表示被白名单/排除词拦截跳过；
/// - 返回 `Some((transformed_text, was_modified))` 表示允许搬运。
#[cfg(test)]
pub fn apply_relay_text_pipeline(
    raw_text: &str,
    include_keywords: &[String],
    exclude_keywords: &[String],
    replacements: &[TextReplacementRule],
    strip_links: bool,
    append_footer: &str,
    source_title: &str,
) -> Option<(String, bool)> {
    let (body, body_modified) = apply_relay_body_pipeline(
        raw_text,
        include_keywords,
        exclude_keywords,
        replacements,
        strip_links,
    )?;
    let rendered_footer = render_relay_footer(append_footer, source_title);
    let (text, footer_modified) = append_rendered_relay_footer(&body, &rendered_footer);
    Some((text, body_modified || footer_modified))
}

/// 将源频道按时间正序排列的新消息按相册组（`grouped_id`）归并成投递单元：
/// - 相邻且共享同一 `Some(grouped_id)` 的消息归为同一相册单元，避免多图相册被关键词过滤拆碎或重复拼接页脚；
/// - 普通单条消息（`None`）各自独立为单元素单元。
pub fn group_relay_units<T, F>(items: Vec<T>, mut grouped_id_of: F) -> Vec<Vec<T>>
where
    F: FnMut(&T) -> Option<i64>,
{
    let mut out: Vec<Vec<T>> = Vec::new();
    let mut active_gid: Option<i64> = None;
    for item in items {
        let gid = grouped_id_of(&item);
        if let (Some(cur), Some(prev)) = (gid, active_gid) {
            if cur == prev {
                if let Some(last) = out.last_mut() {
                    last.push(item);
                    continue;
                }
            }
        }
        active_gid = gid;
        out.push(vec![item]);
    }
    out
}

const MAX_RELAY_CROSS_MEDIA_BYTES: usize = 25 * 1024 * 1024;

struct DownloadedRelayMedia {
    is_photo: bool,
    filename: String,
    bytes: Vec<u8>,
}

/// 跨账号搬运媒体时，由监听读取号单次流式下载源图/视频/文件（上限 25 MB，纯内存传输无临时文件残留）。
/// 清洗跨号搬运远程文档附件文件名，去除路径穿越字符与控制字符，异常或空值回退为 `relay_{msg_id}.bin`。
pub(crate) fn sanitize_relay_document_filename(raw_name: Option<&str>, msg_id: i32) -> String {
    let fallback = format!("relay_{msg_id}.bin");
    match raw_name {
        Some(name) => crate::telegram::broadcast_ops::sanitize_attachment_filename(name, &fallback),
        None => fallback,
    }
}

async fn download_relay_media_bytes(
    client: &Client,
    media: &Media,
    msg_id: i32,
) -> Option<DownloadedRelayMedia> {
    let (is_photo, filename) = match media {
        Media::Photo(_) => (true, format!("relay_{msg_id}.jpg")),
        Media::Document(doc) => {
            if doc.size().is_some_and(|sz| sz > MAX_RELAY_CROSS_MEDIA_BYTES) {
                return None;
            }
            let fname = sanitize_relay_document_filename(doc.name(), msg_id);
            (false, fname)
        }
        _ => return None,
    };
    let mut dl = client.iter_download(media);
    let mut bytes = Vec::new();
    let ok = tokio::time::timeout(Duration::from_secs(35), async {
        loop {
            match dl.next().await {
                Ok(Some(chunk)) => {
                    if bytes.len() + chunk.len() > MAX_RELAY_CROSS_MEDIA_BYTES {
                        return false;
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => return !bytes.is_empty(),
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    if !ok {
        return None;
    }
    Some(DownloadedRelayMedia {
        is_photo,
        filename,
        bytes,
    })
}

fn message_grouped_id(msg: &grammers_client::message::Message) -> Option<i64> {
    match &msg.raw {
        tl::enums::Message::Message(m) => m.grouped_id,
        _ => None,
    }
}

/// 构造频道搬运源水位键：无子话题时沿用纯 `group_id` 字符串以 100% 兼容历史持久化水位，
/// 绑定论坛子话题时编码为 `"{group_id}#t{topic_id}"` 实现同群多子话题独立水位跟踪。
pub(crate) fn relay_watermark_key(group_id: i64, topic_id: Option<i32>) -> String {
    match topic_id {
        Some(tid) if tid > 0 => format!("{group_id}#t{tid}"),
        _ => group_id.to_string(),
    }
}

/// 解析持久化水位键（兼容旧版 `"-100123"` 与新版 `"-100123#t42"`）。
pub(crate) fn parse_relay_watermark_key(key: &str) -> Option<(i64, Option<i32>)> {
    if let Some((g, t)) = key.split_once("#t") {
        let gid = g.parse::<i64>().ok()?;
        let tid = t.parse::<i32>().ok()?;
        if tid > 0 {
            return Some((gid, Some(tid)));
        }
        return None;
    }
    key.parse::<i64>().ok().map(|gid| (gid, None))
}

/// 判定本轮频道搬运是否需要为托管 Bot 协同发布预下载媒体字节流：
/// - 常规存活状态下直接需要；
/// - 若此前曾因 HTTP 401 吊销暂停发布，但运维人员已在后台轮换为新非空 Token，则立即恢复预下载，
///   避免恢复后的首条纯媒体/图文帖因 `downloaded_media` 为空被误跳过或丢失配图。
pub(crate) fn should_preload_relay_media_for_bot(
    has_bot_publish_targets: bool,
    bot_publisher_alive: bool,
    bot_revoked_token: Option<&str>,
    current_bot_token: Option<&str>,
) -> bool {
    if !has_bot_publish_targets {
        return false;
    }
    if bot_publisher_alive {
        return true;
    }
    let Some(cur_tok) = current_bot_token.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    bot_revoked_token != Some(cur_tok)
}

/// 判定 Bot API 返回码是否属于 Token 被吊销/无效（HTTP 401 Unauthorized）。
pub(crate) fn is_bot_token_unauthorized(status_code: u16) -> bool {
    status_code == 401
}

pub(crate) fn load_watermarks(stats: &serde_json::Value) -> HashMap<String, i32> {
    let mut out = HashMap::new();
    if let Some(obj) = stats.get("watermarks").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let (Some((gid, tid)), Some(mid)) = (parse_relay_watermark_key(k), v.as_i64()) {
                out.insert(relay_watermark_key(gid, tid), mid as i32);
            }
        }
    }
    out
}

pub(crate) fn save_watermarks(stats: &mut serde_json::Value, wm: &HashMap<String, i32>) {
    let mut map = serde_json::Map::new();
    for (k, v) in wm {
        map.insert(k.clone(), serde_json::json!(v));
    }
    if let Some(obj) = stats.as_object_mut() {
        obj.insert("watermarks".into(), serde_json::Value::Object(map));
    } else {
        *stats = serde_json::json!({ "watermarks": map });
    }
}

/// 判定搬运单元在文本替换/去外链/AI 洗稿与品牌尾巴拼接后是否变为空内容（无媒体且正文为空），
/// 避免向 Telegram 发送空消息触发 `MESSAGE_EMPTY` 失败或被误报为「跨号跳过不可下载媒体」。
pub(crate) fn should_skip_empty_relay_unit(has_media: bool, final_text: &str) -> bool {
    !has_media && final_text.trim().is_empty()
}

/// 判定本轮频道搬运拉取的新消息批次是否完整可提交：
/// 由于 `iter_messages` 按消息 ID 从新到旧倒序拉取，若中途遇到超时或非限流网络错误（`src_ok == false`），
/// 仅处理最新端残片并推进 `watermarks` 会永久跳过中间未拉取到的旧帖；必须放弃残片待下次完整重拉。
pub(crate) fn should_commit_relay_poll(src_ok: bool, newer_len: usize) -> bool {
    src_ok && newer_len > 0
}

/// 计算本轮频道搬运轮询后的休眠秒数：若读取号触发平台 `FloodWait` / `SlowModeWait` 退避，
/// 取退避秒数与基础轮询间隔的较大值，避免在限流窗口内空转重试并误触连续失败熔断。
pub(crate) fn compute_relay_poll_sleep_secs(
    poll_secs: u64,
    flood_backoff_secs: Option<u64>,
) -> u64 {
    flood_backoff_secs
        .map(|s| s.max(poll_secs))
        .unwrap_or(poll_secs)
}

enum WatermarkProbe {
    Ready(i32),
    Stopped,
    FloodWait(WaitKind),
    Fatal(String),
    Transient(String),
}

/// 根据目标论坛子话题按倒序筛选出的消息 ID 列表、整群最新消息 ID 与回溯条数，计算初始高水位：
/// - `backfill_count == 0`：优先对齐整群最新 ID（或匹配 ID 首条），不回溯任何历史帖；
/// - `backfill_count > 0`：按目标子话题匹配 ID 列表截断第 `backfill_count` 条之后的水位，避免活跃论坛中其他子话题冲刷导致回溯失效。
pub(crate) fn compute_topic_backfill_watermark(
    matched_topic_ids: &[i32],
    latest_any_id: Option<i32>,
    backfill_count: usize,
) -> i32 {
    let bf = backfill_count.min(30);
    if bf == 0 {
        return latest_any_id
            .or_else(|| matched_topic_ids.first().copied())
            .unwrap_or(0);
    }
    if matched_topic_ids.is_empty() {
        return latest_any_id.unwrap_or(0);
    }
    matched_topic_ids
        .get(bf)
        .copied()
        .unwrap_or_else(|| matched_topic_ids.last().copied().unwrap_or(1).saturating_sub(1))
}

async fn probe_source_watermark(
    client: &Client,
    peer: PeerRef,
    topic_id: Option<i32>,
    backfill_n: usize,
    cancel: &CancellationToken,
) -> WatermarkProbe {
    let has_topic = topic_id.is_some_and(|t| t > 0);
    let target_needed = if backfill_n == 0 { 1 } else { backfill_n + 1 };
    let scan_limit = if has_topic && backfill_n > 0 {
        (target_needed * 4).clamp(20, 100)
    } else {
        target_needed
    };
    let mut iter = client.iter_messages(peer).limit(scan_limit);
    let mut newest_ids = Vec::with_capacity(target_needed);
    let mut latest_any_id: Option<i32> = None;
    loop {
        if cancel.is_cancelled() {
            return WatermarkProbe::Stopped;
        }
        let next_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return WatermarkProbe::Stopped,
            res = tokio::time::timeout(Duration::from_secs(12), iter.next()) => res,
        };
        match next_res {
            Ok(Ok(Some(m))) => {
                if latest_any_id.is_none() {
                    latest_any_id = Some(m.id());
                }
                if !has_topic || backfill_n == 0 || message_matches_forum_topic(&m.raw, topic_id) {
                    newest_ids.push(m.id());
                    if newest_ids.len() >= target_needed {
                        break;
                    }
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                if let Some(wk) = extract_wait_error(&e) {
                    return WatermarkProbe::FloodWait(wk);
                }
                let note = safe_invocation_error(&e);
                if crate::tasks::classify_runtime_issue_from_note(&note).is_some() {
                    return WatermarkProbe::Fatal(note);
                }
                return WatermarkProbe::Transient(note);
            }
            Err(_) => {
                return WatermarkProbe::Transient("初始化源频道水位超时（12s）".to_string());
            }
        }
    }
    let wm = if has_topic {
        compute_topic_backfill_watermark(&newest_ids, latest_any_id, backfill_n)
    } else {
        compute_backfill_watermark(&newest_ids, backfill_n)
    };
    WatermarkProbe::Ready(wm)
}

/// 判定频道搬运任务当前是否仍存在至少一个可投递发布通道：
/// - 个人号发布目标中仍有属于当前读取号（同号）或持有活跃连接租约（跨号）的目标；
/// - 或启用了托管 Bot 协同发布且目标 Bot 仍存活有效（支持纯 Bot 搬运与混合搬运，防止纯 Bot 搬运在发出首帖后误判失效中止）。
pub(crate) fn has_deliverable_relay_target(
    target_account_ids: &[&str],
    reader_id: &str,
    live_target_account_ids: &HashSet<&str>,
    has_active_bot_publisher: bool,
) -> bool {
    has_active_bot_publisher
        || target_account_ids
            .iter()
            .any(|aid| *aid == reader_id || live_target_account_ids.contains(aid))
}

/// 判定频道搬运当前是否真正存在**活跃**跨号个人发布目标（仅统计持有有效连接租约的非读取号发布目标），
/// 避免已掉线发布号或热备切换残留目标误触发 25MB 媒体预下载浪费带宽与内存。
pub(crate) fn has_live_cross_account_relay_target(
    target_account_ids: &[&str],
    reader_id: &str,
    live_target_account_ids: &HashSet<&str>,
) -> bool {
    target_account_ids
        .iter()
        .any(|aid| *aid != reader_id && live_target_account_ids.contains(aid))
}

/// 读取号热备切换时同步重绑原读取号名下的目标频道，并将新热备号尚未加入的旧读取号孤儿目标从 `resolved_targets` 中裁剪移除，
/// 杜绝旧读取号死目标残留列表导致后续每帖误判跨号或持续占位。返回被裁剪跳过的目标群名列表。
pub(crate) fn rebind_and_prune_relay_reader_targets<P>(
    resolved_targets: &mut Vec<(BroadcastTarget, P)>,
    old_reader_id: &str,
    standby_id: &str,
    standby_label: &str,
    mut resolve_peer: impl FnMut(&BroadcastTarget) -> Option<P>,
) -> Vec<String> {
    let mut unmatched_targets = Vec::new();
    let mut kept = Vec::with_capacity(resolved_targets.len());
    for (mut tgt, mut tgt_peer) in std::mem::take(resolved_targets) {
        if tgt.account_id == old_reader_id {
            if let Some(np) = resolve_peer(&tgt) {
                tgt.account_id = standby_id.to_string();
                tgt.account_label = standby_label.to_string();
                tgt.access_hash = None;
                tgt_peer = np;
                kept.push((tgt, tgt_peer));
            } else {
                unmatched_targets.push(tgt.group_title);
            }
        } else {
            kept.push((tgt, tgt_peer));
        }
    }
    *resolved_targets = kept;
    unmatched_targets
}

pub(crate) async fn run_channel_relay(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    cancel: &CancellationToken,
) {
    let cfg: ChannelRelayTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("频道搬运配置损坏: {e}"));
            return;
        }
    };
    let bot_id_clean = cfg.publish_bot_id.trim().to_string();
    let bot_targets_clean = if bot_id_clean.is_empty() {
        Vec::new()
    } else {
        normalize_bot_relay_targets(&cfg.publish_bot_targets)
    };
    let has_bot_publish_targets = !bot_id_clean.is_empty() && !bot_targets_clean.is_empty();
    if cfg.sources.is_empty() || (cfg.targets.is_empty() && !has_bot_publish_targets) {
        mgr.finish_worker(
            task,
            "异常结束",
            "请至少配置 1 个监听源频道和 1 个搬运目标频道/群组（个人号目标或托管 Bot 目标）",
        );
        return;
    }
    if has_bot_publish_targets {
        match mgr.storage.get_managed_bot(&bot_id_clean) {
            Ok(Some(b)) if !b.token.trim().is_empty() => {}
            _ => {
                mgr.finish_worker(
                    task,
                    "异常结束",
                    "配置的协同发布 Bot 不存在或 Token 为空，请检查 Bot 矩阵管理",
                );
                return;
            }
        }
    }

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let mut accounts = super::load_account_map(mgr);
    let mut reader_id = cfg.sources[0].account_id.clone();
    let mut used_relay_ids: HashSet<String> = HashSet::from([reader_id.clone()]);
    let Some(mut reader_acc) = accounts.get(&reader_id).cloned() else {
        mgr.finish_worker(task, "异常结束", "监听读取账号不存在");
        return;
    };

    let mut reader_lease = match tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            mgr.finish_worker(task, "已停止", "搬运任务在初始化连接阶段被取消");
            return;
        }
        res = mgr.acquire_account_session(&reader_acc, &settings) => res,
    } {
        Ok(l) => l,
        Err(e) => {
            if cancel.is_cancelled() {
                mgr.finish_worker(task, "已停止", "搬运任务在初始化连接阶段被取消");
                return;
            }
            let err_str = e.to_string();
            mgr.record_account_runtime_issue_from_note(&reader_acc.id, &err_str);
            let stop_st = super::broadcast_tasks::classify_broadcast_stop_status(&err_str);
            mgr.finish_worker(task, stop_st, &format!("读取号连接失败: {err_str}"));
            return;
        }
    };
    if cancel.is_cancelled() {
        mgr.finish_worker(task, "已停止", "搬运任务在初始化连接阶段被取消");
        return;
    }
    let reader_dialogs = match load_dialog_map(reader_lease.client(), cancel).await {
        Ok(d) => d,
        Err(e) => {
            if cancel.is_cancelled() {
                mgr.finish_worker(task, "已停止", "搬运任务在初始化监听源阶段被取消");
                return;
            }
            let err_str = e.to_string();
            mgr.record_account_runtime_issue_from_note(&reader_id, &err_str);
            if matches!(
                crate::tasks::classify_runtime_issue_from_note(&err_str),
                Some(
                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                        | crate::tasks::AccountRuntimeIssue::Frozen
                )
            ) {
                reader_lease.invalidate().await;
                let stop_st = super::broadcast_tasks::classify_broadcast_stop_status(&err_str);
                mgr.finish_worker(task, stop_st, &format!("读取号加载对话列表失败: {err_str}"));
                return;
            }
            HashMap::new()
        }
    };
    if cancel.is_cancelled() {
        mgr.finish_worker(task, "已停止", "搬运任务在初始化监听源阶段被取消");
        return;
    }

    // 解析各监听源 PeerRef（按 (group_id, topic_id) 去重，避免重复配置导致每轮重复拉取同一源频道）
    let mut source_peers: Vec<(BroadcastTarget, PeerRef)> = Vec::new();
    let mut seen_src_keys: HashSet<(i64, Option<i32>)> = HashSet::new();
    for src in &cfg.sources {
        let norm_tid = src.topic_id.filter(|&t| t > 0);
        if !seen_src_keys.insert((src.group_id, norm_tid)) {
            continue;
        }
        let pref = reader_dialogs
            .get(&src.group_id)
            .map(|(_, p)| *p)
            .or_else(|| peer_ref_from_parts(src.group_id, src.access_hash));
        if let Some(p) = pref {
            source_peers.push((src.clone(), p));
        }
    }
    if source_peers.is_empty() {
        mgr.finish_worker(task, "异常结束", "未能解析任何有效监听源频道/群组，请先刷新账号群组列表");
        return;
    }

    // 预连接所有发布目标账号并解析目标 PeerRef
    let mut target_account_ids: Vec<String> = Vec::new();
    let mut seen_tacc = HashSet::new();
    for t in &cfg.targets {
        used_relay_ids.insert(t.account_id.clone());
        if seen_tacc.insert(t.account_id.clone()) {
            target_account_ids.push(t.account_id.clone());
        }
    }
    let mut target_leases = HashMap::new();
    let mut target_dialog_maps = HashMap::new();
    for aid in &target_account_ids {
        if cancel.is_cancelled() {
            mgr.finish_worker(task, "已停止", "搬运任务在初始化连接阶段被取消");
            return;
        }
        if aid == &reader_id {
            continue;
        }
        let Some(acc) = accounts.get(aid) else {
            continue;
        };
        match tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                mgr.finish_worker(task, "已停止", "搬运任务在初始化连接阶段被取消");
                return;
            }
            res = mgr.acquire_account_session(acc, &settings) => res,
        } {
            Ok(lease) => {
                if cancel.is_cancelled() {
                    mgr.finish_worker(task, "已停止", "搬运任务在初始化连接阶段被取消");
                    return;
                }
                let dm = match load_dialog_map(lease.client(), cancel).await {
                    Ok(d) => d,
                    Err(e) => {
                        if cancel.is_cancelled() {
                            mgr.finish_worker(task, "已停止", "搬运任务在初始化连接阶段被取消");
                            return;
                        }
                        let err_str = e.to_string();
                        mgr.record_account_runtime_issue_from_note(aid, &err_str);
                        if matches!(
                            crate::tasks::classify_runtime_issue_from_note(&err_str),
                            Some(
                                crate::tasks::AccountRuntimeIssue::AuthInvalid
                                    | crate::tasks::AccountRuntimeIssue::Frozen
                            )
                        ) {
                            lease.invalidate().await;
                            continue;
                        }
                        HashMap::new()
                    }
                };
                if cancel.is_cancelled() {
                    mgr.finish_worker(task, "已停止", "搬运任务在初始化连接阶段被取消");
                    return;
                }
                target_dialog_maps.insert(aid.clone(), dm);
                target_leases.insert(aid.clone(), lease);
            }
            Err(e) => {
                if cancel.is_cancelled() {
                    mgr.finish_worker(task, "已停止", "搬运任务在初始化连接阶段被取消");
                    return;
                }
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(aid, &err_str);
                mgr.append_log(
                    &acc.phone,
                    "频道搬运目标号连接",
                    "失败",
                    &format!("发布号 {} 连接失败: {err_str}", acc.display_label()),
                );
            }
        }
    }

    let source_gids: HashSet<i64> = source_peers.iter().map(|(s, _)| s.group_id).collect();
    let mut resolved_targets: Vec<(BroadcastTarget, PeerRef)> = Vec::new();
    let mut seen_tgt_keys: HashSet<(String, i64, Option<i32>)> = HashSet::new();
    for t in &cfg.targets {
        // 运行期纵深防御：禁止将消息发布回任何正在监听的源 group_id，防止历史旧任务重启后形成死循环自转发
        if source_gids.contains(&t.group_id) {
            mgr.append_log(
                &reader_acc.phone,
                "频道实时搬运",
                "跳过",
                &format!(
                    "目标「{}」({}) 与监听源重叠，运行期自动剔除以防死循环自转发",
                    t.group_title, t.group_id
                ),
            );
            continue;
        }
        let norm_tid = t.topic_id.filter(|&v| v > 0);
        if !seen_tgt_keys.insert((t.account_id.clone(), t.group_id, norm_tid)) {
            continue;
        }
        let dm = if t.account_id == reader_id {
            Some(&reader_dialogs)
        } else {
            target_dialog_maps.get(&t.account_id)
        };
        let pref = dm
            .and_then(|m| m.get(&t.group_id).map(|(_, p)| *p))
            .or_else(|| peer_ref_from_parts(t.group_id, t.access_hash));
        if let Some(p) = pref {
            if t.account_id == reader_id || target_leases.contains_key(&t.account_id) {
                resolved_targets.push((t.clone(), p));
            }
        }
    }
    // 运行期剔除与监听源重叠的 Bot 数字目标与 @username 公开目标
    let bot_self_loops: HashSet<String> =
        find_bot_relay_self_loop_with_storage(&mgr.storage, &cfg.sources, &bot_targets_clean)
            .into_iter()
            .collect();
    let mut active_bot_targets: Vec<String> = bot_targets_clean
        .into_iter()
        .filter(|t| !bot_self_loops.contains(t))
        .collect();
    let has_bot_publish_targets = !bot_id_clean.is_empty() && !active_bot_targets.is_empty();
    let mut bot_publisher_alive = has_bot_publish_targets;
    let mut bot_revoked_token: Option<String> = None;

    if resolved_targets.is_empty() && !has_bot_publish_targets {
        mgr.finish_worker(
            task,
            "异常结束",
            "所有有效搬运目标频道/群组均不可达、与监听源重叠或账号连接失败",
        );
        return;
    }

    // 初始化高水位（首次启动按 backfill_count 决定是否冷启动回溯最近历史帖；断点重启沿用已有水位）
    let backfill_n = cfg.backfill_count.min(30);
    let dedup_window_secs = (cfg.dedup_window_mins.min(10080) as i64).saturating_mul(60);
    let mut seen_hashes = if dedup_window_secs > 0 {
        load_seen_hashes(&task.stats)
    } else {
        HashMap::new()
    };
    let mut watermarks = load_watermarks(&task.stats);
    for (src, pref) in &source_peers {
        if cancel.is_cancelled() {
            mgr.finish_worker(task, "已停止", "搬运任务在初始化水位阶段被取消");
            return;
        }
        let src_wm_key = relay_watermark_key(src.group_id, src.topic_id);
        if watermarks.contains_key(&src_wm_key) {
            continue;
        }
        match probe_source_watermark(
            reader_lease.client(),
            *pref,
            src.topic_id,
            backfill_n,
            cancel,
        )
        .await
        {
            WatermarkProbe::Ready(init_wm) => {
                watermarks.insert(src_wm_key, init_wm);
            }
            WatermarkProbe::Stopped => {
                mgr.finish_worker(task, "已停止", "搬运任务在初始化水位阶段被取消");
                return;
            }
            WatermarkProbe::FloodWait(wk) => {
                mgr.limiter.defer(&reader_id, "relay_poll", wk);
                let wait_s = compute_poll_flood_backoff_secs(wk);
                mgr.append_log(
                    &reader_acc.phone,
                    "频道搬运水位初始化",
                    "跳过",
                    &format!(
                        "初始化源频道「{}」水位触发平台限流，将在退避 {wait_s} 秒后惰性补齐剩余频道水位",
                        src.group_title
                    ),
                );
                break;
            }
            WatermarkProbe::Fatal(note) => {
                mgr.record_account_runtime_issue_from_note(&reader_id, &note);
                reader_lease.invalidate().await;
                let stop_st = super::broadcast_tasks::classify_broadcast_stop_status(&note);
                mgr.finish_worker(
                    task,
                    stop_st,
                    &format!("读取号初始化源频道「{}」水位失败: {note}", src.group_title),
                );
                return;
            }
            WatermarkProbe::Transient(note) => {
                mgr.append_log(
                    &reader_acc.phone,
                    "频道搬运水位初始化",
                    "失败",
                    &format!(
                        "源频道「{}」暂未获取初始水位（将在下轮自动重试，不回退到 0 避免误刷历史）: {note}",
                        src.group_title
                    ),
                );
            }
        }
    }
    save_watermarks(&mut task.stats, &watermarks);
    let total_targets_count = resolved_targets.len() + active_bot_targets.len();
    task.summary = if backfill_n > 0 {
        format!(
            "监听中：{} 个源频道 → {} 个目标（冷启动回溯最近 {} 条历史帖，随后持续监听新帖）",
            source_peers.len(),
            total_targets_count,
            backfill_n
        )
    } else {
        format!(
            "监听中：{} 个源频道 → {} 个目标（已记录最新水位，等待新帖）",
            source_peers.len(),
            total_targets_count
        )
    };
    mgr.save_task_snapshot(task);

    let poll_secs = cfg.poll_interval_secs.max(5);
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, task.processed);
    let mut reader_fail_streak: u32 = 0;
    let mut last_src_health_hb: HashMap<String, std::time::Instant> = HashMap::new();
    let mut src_had_error: HashSet<String> = HashSet::new();

    loop {
        if cancel.is_cancelled() {
            break;
        }

        let now_time = Local::now().time();
        let in_window = is_within_active_window(
            cfg.active_start.as_deref(),
            cfg.active_end.as_deref(),
            now_time,
        );

        let mut reader_flood_wait_secs: Option<u64> = None;

        if in_window {
            let cur_settings = mgr.storage.get_settings().unwrap_or_default();
            let mut reader_fatal_reason: Option<String> = None;
            let mut reader_poll_err_note: Option<String> = None;
            let mut reader_poll_any_ok = false;

            for (src, src_peer) in &source_peers {
                if cancel.is_cancelled() {
                    break;
                }
                let src_wm_key = relay_watermark_key(src.group_id, src.topic_id);
                let prev_wm = match watermarks.get(&src_wm_key).copied() {
                    Some(w) => w,
                    None => match probe_source_watermark(
                        reader_lease.client(),
                        *src_peer,
                        src.topic_id,
                        backfill_n,
                        cancel,
                    )
                    .await
                    {
                        WatermarkProbe::Ready(init_wm) => {
                            watermarks.insert(src_wm_key.clone(), init_wm);
                            save_watermarks(&mut task.stats, &watermarks);
                            mgr.save_task_snapshot(task);
                            reader_poll_any_ok = true;
                            if backfill_n == 0 {
                                continue;
                            }
                            init_wm
                        }
                        WatermarkProbe::Stopped => {
                            break;
                        }
                        WatermarkProbe::FloodWait(wk) => {
                            mgr.limiter.defer(&reader_id, "relay_poll", wk);
                            let wait_s = compute_poll_flood_backoff_secs(wk);
                            reader_flood_wait_secs = Some(wait_s);
                            mgr.append_log(
                                &reader_acc.phone,
                                "频道实时搬运",
                                "跳过",
                                &format!(
                                    "初始化源频道「{}」水位触发平台限流，读取号退避 {wait_s} 秒后自动恢复（不计入断线计数）",
                                    src.group_title
                                ),
                            );
                            break;
                        }
                        WatermarkProbe::Fatal(note) => {
                            reader_poll_err_note = Some(note.clone());
                            reader_fatal_reason = Some(note);
                            break;
                        }
                        WatermarkProbe::Transient(note) => {
                            reader_poll_err_note = Some(note);
                            continue;
                        }
                    },
                };
                let mut newer = Vec::new();
                // 论坛子话题监听需放大单轮扫描窗口，避免活跃大群中其他话题消息刷屏挤出当前目标话题
                let poll_limit = if src.topic_id.is_some_and(|t| t > 0) {
                    backfill_n.max(40).min(80)
                } else {
                    backfill_n.max(20).min(35)
                };
                let mut iter = reader_lease.client().iter_messages(*src_peer).limit(poll_limit);
                let mut src_ok = true;
                loop {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let next_msg = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        res = tokio::time::timeout(Duration::from_secs(12), iter.next()) => res,
                    };
                    match next_msg {
                        Ok(Ok(Some(msg))) => {
                            if msg.id() <= prev_wm {
                                break;
                            }
                            newer.push(msg);
                        }
                        Ok(Ok(None)) => break,
                        Ok(Err(e)) => {
                            if let Some(wk) = extract_wait_error(&e) {
                                mgr.limiter.defer(&reader_id, "relay_poll", wk);
                                let wait_s = compute_poll_flood_backoff_secs(wk);
                                reader_flood_wait_secs = Some(wait_s);
                                src_ok = false;
                                mgr.append_log(
                                    &reader_acc.phone,
                                    "频道实时搬运",
                                    "跳过",
                                    &format!(
                                        "轮询源频道「{}」触发平台限流，读取号退避 {wait_s} 秒后自动恢复（不计入断线计数）",
                                        src.group_title
                                    ),
                                );
                                break;
                            }
                            let err_note = safe_invocation_error(&e);
                            src_ok = false;
                            reader_poll_err_note = Some(err_note.clone());
                            if crate::tasks::classify_runtime_issue_from_note(&err_note).is_some() {
                                reader_fatal_reason = Some(err_note);
                            }
                            break;
                        }
                        Err(_) => {
                            src_ok = false;
                            reader_poll_err_note = Some("拉取源频道消息超时（12s）".to_string());
                            break;
                        }
                    }
                }
                if reader_flood_wait_secs.is_some() {
                    break;
                }
                if src_ok {
                    reader_poll_any_ok = true;
                } else {
                    src_had_error.insert(src_wm_key.clone());
                    let _ = mgr.storage.record_relay_source_poll(
                        src,
                        &reader_id,
                        &reader_acc.display_label(),
                        0,
                        0,
                        reader_poll_err_note.as_deref().or(Some("拉取监听源消息异常")),
                    );
                }
                if reader_fatal_reason.is_some() {
                    break;
                }
                if !should_commit_relay_poll(src_ok, newer.len()) {
                    if src_ok {
                        let recovered = src_had_error.remove(&src_wm_key);
                        let hb_due = last_src_health_hb
                            .get(&src_wm_key)
                            .map(|t| t.elapsed() >= Duration::from_secs(300))
                            .unwrap_or(true);
                        if recovered || hb_due {
                            last_src_health_hb
                                .insert(src_wm_key.clone(), std::time::Instant::now());
                            let _ = mgr.storage.record_relay_source_poll(
                                src,
                                &reader_id,
                                &reader_acc.display_label(),
                                0,
                                0,
                                None,
                            );
                        }
                    }
                    continue;
                }
                // 按时间先后顺序归并相册组（grouped_id）后逐单元搬运
                newer.reverse();
                let mut new_max_id = prev_wm;
                let mut src_relayed_units = 0u64;
                let src_skipped_before = task.skipped;
                let units = group_relay_units(newer, message_grouped_id);

                for unit in units {
                    if cancel.is_cancelled() || reader_fatal_reason.is_some() {
                        break;
                    }
                    let unit_msg_ids: Vec<i32> = unit.iter().map(|m| m.id()).collect();
                    let primary_mid = unit_msg_ids[0];
                    let unit_max_id = unit_msg_ids.iter().copied().max().unwrap_or(prev_wm);

                    // 跳过系统服务消息（如修改群头像/置顶/改群名等 MessageService）以及非目标论坛子话题消息，同时推进水位防止重复扫描
                    if unit.iter().all(|m| m.action().is_some())
                        || (src.topic_id.is_some()
                            && !unit
                                .iter()
                                .any(|m| message_matches_forum_topic(&m.raw, src.topic_id)))
                    {
                        new_max_id = new_max_id.max(unit_max_id);
                        continue;
                    }

                    // 取相册或单帖首个非空正文作为搬运文案（过滤混入的服务消息）
                    let raw_text = unit
                        .iter()
                        .filter(|m| m.action().is_none())
                        .map(|m| m.text().trim())
                        .find(|t| !t.is_empty())
                        .unwrap_or("")
                        .to_string();
                    let unit_medias: Vec<(i32, Media)> = unit
                        .iter()
                        .filter(|m| m.action().is_none())
                        .filter_map(|m| m.media().map(|med| (m.id(), med)))
                        .collect();
                    let has_media = !unit_medias.is_empty();
                    let is_forwarded = unit.iter().any(|m| m.forward_header().is_some());
                    if raw_text.trim().is_empty() && !has_media {
                        new_max_id = new_max_id.max(unit_max_id);
                        continue;
                    }
                    if let Some(skip_reason) = should_skip_relay_content_ext(
                        &raw_text,
                        has_media,
                        is_forwarded,
                        cfg.skip_forwarded,
                        cfg.skip_media_only,
                        cfg.require_media,
                    ) {
                        task.skipped = task.skipped.saturating_add(1);
                        new_max_id = new_max_id.max(unit_max_id);
                        mgr.append_log(
                            &reader_acc.phone,
                            "频道实时搬运",
                            "跳过",
                            &format!("{} #{} · {skip_reason}", src.group_title, primary_mid),
                        );
                        mgr.save_task_snapshot(task);
                        continue;
                    }

                    let Some((mut body_text, mut text_modified)) = apply_relay_body_pipeline(
                        &raw_text,
                        &cfg.include_keywords,
                        &cfg.exclude_keywords,
                        &cfg.replacements,
                        cfg.strip_links,
                    ) else {
                        task.skipped = task.skipped.saturating_add(1);
                        new_max_id = new_max_id.max(unit_max_id);
                        mgr.save_task_snapshot(task);
                        continue;
                    };

                    // 最短正文字数门槛：拦截清洗后字数过短的灌水/噪音消息
                    let min_len = cfg.min_text_len.min(2000);
                    if min_len > 0 && body_text.trim().chars().count() < min_len {
                        task.skipped = task.skipped.saturating_add(1);
                        new_max_id = new_max_id.max(unit_max_id);
                        mgr.append_log(
                            &reader_acc.phone,
                            "频道实时搬运",
                            "跳过",
                            &format!(
                                "{} #{} · 清洗后正文不足 {min_len} 字，已按最短字数门槛跳过",
                                src.group_title, primary_mid
                            ),
                        );
                        mgr.save_task_snapshot(task);
                        continue;
                    }

                    // 跨源内容指纹去重（在 AI 洗稿前拦截重复快讯，节省大模型 token 并杜绝多源刷屏）
                    let dedup_fp = if dedup_window_secs > 0 {
                        compute_relay_dedup_fingerprint(&body_text)
                    } else {
                        None
                    };
                    if let Some(ref fp) = dedup_fp {
                        let now_ts = chrono::Utc::now().timestamp();
                        if seen_hashes
                            .get(fp)
                            .is_some_and(|&ts| now_ts.saturating_sub(ts) < dedup_window_secs)
                        {
                            task.skipped = task.skipped.saturating_add(1);
                            new_max_id = new_max_id.max(unit_max_id);
                            mgr.append_log(
                                &reader_acc.phone,
                                "频道实时搬运",
                                "跳过",
                                &format!(
                                    "{} #{} · {} 分钟去重窗口内已搬运过高度雷同内容，跨源防重跳过",
                                    src.group_title, primary_mid, cfg.dedup_window_mins
                                ),
                            );
                            mgr.save_task_snapshot(task);
                            continue;
                        }
                    }

                    // AI 洗稿仅处理源帖正文，严禁将头尾品牌文案一并送入大模型改写/破坏（亦不对无文案纯媒体帖空耗 AI 调用）
                    let mut ai_tag = "";
                    if cfg.ai_rewrite && !body_text.trim().is_empty() {
                        let ai_res = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => None,
                            res = rewrite_relay_text_with_ai(&cur_settings, &body_text, &cfg.ai_prompt) => Some(res),
                        };
                        match ai_res {
                            None => break,
                            Some(Ok(rewritten)) if !rewritten.trim().is_empty() => {
                                body_text = rewritten;
                                text_modified = true;
                                ai_tag = "[AI洗稿] ";
                            }
                            Some(Err(e)) => {
                                mgr.append_log(
                                    &reader_acc.phone,
                                    "频道实时搬运",
                                    "跳过",
                                    &format!("AI 洗稿失败已回退原文 ({}): {e}", src.group_title),
                                );
                            }
                            _ => {}
                        }
                    }

                    // 顶部前缀与底部品牌尾巴在 AI 洗稿之后原样拼接，并按 Telegram UTF-16 限制（媒体配文 1024 / 纯文 4096）自动保头保尾防超长报错
                    let rendered_header = render_relay_footer(&cfg.prepend_header, &src.group_title);
                    let rendered_footer = render_relay_footer(&cfg.append_footer, &src.group_title);
                    let (final_text, affix_modified) =
                        combine_relay_affixes(&rendered_header, &body_text, &rendered_footer);
                    if affix_modified {
                        text_modified = true;
                    }
                    let caption_text = fit_relay_text_with_affixes(
                        &rendered_header,
                        &body_text,
                        &rendered_footer,
                        1024,
                    );
                    let plain_text = fit_relay_text_with_affixes(
                        &rendered_header,
                        &body_text,
                        &rendered_footer,
                        4096,
                    );
                    if should_skip_empty_relay_unit(has_media, &plain_text) {
                        task.skipped = task.skipped.saturating_add(1);
                        new_max_id = new_max_id.max(unit_max_id);
                        mgr.append_log(
                            &reader_acc.phone,
                            "频道实时搬运",
                            "跳过",
                            &format!(
                                "{} #{} · 文本清洗/替换后正文为空且无媒体，跳过搬运",
                                src.group_title, primary_mid
                            ),
                        );
                        mgr.save_task_snapshot(task);
                        continue;
                    }

                    // 若存在活跃跨号发布目标或托管 Bot 发布目标且原帖含图片/视频/文件，由读取号提前下载一次供所有目标复用上传
                    let cur_target_aids: Vec<&str> = resolved_targets
                        .iter()
                        .map(|(t, _)| t.account_id.as_str())
                        .collect();
                    let cur_live_leases: HashSet<&str> =
                        target_leases.keys().map(String::as_str).collect();
                    let has_cross_account_target = has_live_cross_account_relay_target(
                        &cur_target_aids,
                        &reader_id,
                        &cur_live_leases,
                    );
                    let bot_media_needed = if has_bot_publish_targets {
                        if bot_publisher_alive {
                            true
                        } else {
                            let fresh_tok = mgr
                                .storage
                                .get_managed_bot(&bot_id_clean)
                                .ok()
                                .flatten()
                                .map(|b| b.token);
                            should_preload_relay_media_for_bot(
                                has_bot_publish_targets,
                                bot_publisher_alive,
                                bot_revoked_token.as_deref(),
                                fresh_tok.as_deref(),
                            )
                        }
                    } else {
                        false
                    };
                    let mut downloaded_media: Vec<DownloadedRelayMedia> = Vec::new();
                    if (has_cross_account_target || bot_media_needed) && has_media {
                        for (m_id, med) in &unit_medias {
                            if cancel.is_cancelled() {
                                break;
                            }
                            let dl_opt = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break,
                                dl = download_relay_media_bytes(reader_lease.client(), med, *m_id) => dl,
                            };
                            if let Some(dl) = dl_opt {
                                downloaded_media.push(dl);
                            }
                        }
                    }
                    if cancel.is_cancelled() {
                        break;
                    }
                    // 跨号发布目标按 (account_id, media_idx) 缓存已上传 Media，实现同发布号多目标 copy_media 免重复上传
                    let mut cross_upload_cache: HashMap<(String, usize), Media> = HashMap::new();
                    let album_tag = if unit_msg_ids.len() > 1 {
                        format!("[相册{}项] ", unit_msg_ids.len())
                    } else {
                        String::new()
                    };

                    let mut unit_aborted = false;
                    let mut unit_any_delivered = false;
                    let mut unit_attempted_any = false;
                    // 每条新帖动态刷新一次近 7 日禁言/拒发账本快照，支持在群组资产库手动解除后下条即生效
                    let relay_write_blocks = mgr.storage.get_engage_write_blocks();

                    for t_idx in 0..resolved_targets.len() {
                        if cancel.is_cancelled() {
                            unit_aborted = true;
                            break;
                        }
                        let (tgt_account_id, tgt_group_id, tgt_group_title, tgt_account_label, tgt_topic_id, peer_val) = {
                            let (t, p) = &resolved_targets[t_idx];
                            (
                                t.account_id.clone(),
                                t.group_id,
                                t.group_title.clone(),
                                t.account_label.clone(),
                                t.topic_id,
                                *p,
                            )
                        };

                        let item_key = format_relay_item_key(
                            src.group_id,
                            primary_mid,
                            tgt_group_id,
                            tgt_topic_id,
                        );
                        let tgt_label = format!("{} → {}", src.group_title, tgt_group_title);

                        // 近 7 日禁言/拒发账本零网络请求快跳，防止 7×24 搬运反复撞墙拉高风控
                        if let Some((_, wb_reason)) =
                            relay_write_blocks.get(&(tgt_account_id.clone(), tgt_group_id))
                        {
                            seq = seq.saturating_add(1);
                            task.processed = task.processed.saturating_add(1);
                            task.skipped = task.skipped.saturating_add(1);
                            task.total = task.total.max(task.processed);
                            mgr.record_item(
                                &task.id,
                                &item_key,
                                seq,
                                &tgt_account_label,
                                &tgt_label,
                                "跳过",
                                &format!(
                                    "近7日禁言/拒发账本自动跳过（{wb_reason}），可在群组资产库解除"
                                ),
                            );
                            continue;
                        }

                        let same_account = tgt_account_id == reader_id;
                        let send_client_owned = if same_account {
                            reader_lease.client().clone()
                        } else if let Some(l) = target_leases.get(&tgt_account_id) {
                            l.client().clone()
                        } else {
                            continue;
                        };
                        if unit_attempted_any {
                            let iv = pick_interval(cfg.send_interval, cfg.send_interval_max);
                            if iv > 0
                                && !sleep_with_countdown(iv, cancel, |rem| {
                                    task.countdown = format!("下个目标等待 {rem}s");
                                    mgr.emit_task_countdown(task);
                                })
                                .await
                            {
                                unit_aborted = true;
                                break;
                            }
                            task.countdown.clear();
                        }
                        unit_attempted_any = true;
                        let send_client = &send_client_owned;
                        let tkey =
                            crate::telegram::broadcast_ops::broadcast_slowmode_target_key(tgt_group_id);

                        // 跨号纯不可下载媒体且无正文：明确记为跳过，不再静默误报成功
                        if !same_account
                            && downloaded_media.is_empty()
                            && final_text.trim().is_empty()
                        {
                            seq = seq.saturating_add(1);
                            task.processed = task.processed.saturating_add(1);
                            task.skipped = task.skipped.saturating_add(1);
                            task.total = task.total.max(task.processed);
                            mgr.record_item(
                                &task.id,
                                &item_key,
                                seq,
                                &tgt_account_label,
                                &tgt_label,
                                "跳过",
                                "跨号搬运跳过不可下载媒体（超 25MB 或投票/贴纸等特殊类型）",
                            );
                            continue;
                        }

                        let mut sent_ok = true;
                        let mut fail_note: Option<String> = None;
                        let mut fail_is_write_blocked = false;
                        let mut stopped = false;
                        let topic_val = tgt_topic_id;

                        if !text_modified && same_account {
                            // 同号无改写：批量原生转发（完整保留单帖或相册组，并遵守无痕去来源与静默发送）
                            let res = request_with_wait(
                                &mgr.limiter,
                                &tgt_account_id,
                                &tkey,
                                cancel,
                                |label, rem| {
                                    if rem > 0 {
                                        task.countdown = format!("{label} {rem}s");
                                        mgr.emit_task_countdown(task);
                                    }
                                },
                                || {
                                    let ids_c = unit_msg_ids.clone();
                                    async move {
                                        forward_messages_batch_with_options(
                                            send_client,
                                            peer_val,
                                            *src_peer,
                                            &ids_c,
                                            cfg.drop_author,
                                            topic_val,
                                            cfg.silent,
                                        )
                                        .await
                                        .map(|_| ())
                                    }
                                },
                            )
                            .await;
                            task.countdown.clear();
                            match res {
                                Ok(()) => {}
                                Err(WaitOutcome::Stopped) => stopped = true,
                                Err(WaitOutcome::Error(e)) => {
                                    sent_ok = false;
                                    fail_is_write_blocked =
                                        crate::error::should_auto_leave_on_send_error(&e);
                                    fail_note = Some(safe_invocation_error(&e));
                                }
                            }
                        } else if same_account && has_media {
                            // 同号改写文案/洗稿 + 媒体：首个媒体附带改写配文，相册其余媒体逐项 copy_media
                            for (m_idx, (_, med)) in unit_medias.iter().enumerate() {
                                if cancel.is_cancelled() {
                                    stopped = true;
                                    break;
                                }
                                let cap = if m_idx == 0 {
                                    caption_text.as_str()
                                } else {
                                    ""
                                };
                                let res = request_with_wait(
                                    &mgr.limiter,
                                    &tgt_account_id,
                                    &tkey,
                                    cancel,
                                    |label, rem| {
                                        if rem > 0 {
                                            task.countdown = format!("{label} {rem}s");
                                            mgr.emit_task_countdown(task);
                                        }
                                    },
                                    || {
                                        let cap_c = cap.to_string();
                                        let med_c = med.clone();
                                        async move {
                                            let mut input = apply_message_options(
                                                build_formatted_caption(&cap_c, "plain")
                                                    .copy_media(&med_c),
                                                cfg.no_webpage,
                                                cfg.silent,
                                            );
                                            if topic_val.is_some() {
                                                input = input.reply_to(topic_val);
                                            }
                                            send_client
                                                .send_message(peer_val, input)
                                                .await
                                                .map(|_| ())
                                        }
                                    },
                                )
                                .await;
                                task.countdown.clear();
                                match res {
                                    Ok(()) => {}
                                    Err(WaitOutcome::Stopped) => {
                                        stopped = true;
                                        break;
                                    }
                                    Err(WaitOutcome::Error(e)) => {
                                        sent_ok = false;
                                        fail_is_write_blocked =
                                            crate::error::should_auto_leave_on_send_error(&e);
                                        fail_note = Some(safe_invocation_error(&e));
                                        break;
                                    }
                                }
                            }
                        } else if !same_account && !downloaded_media.is_empty() {
                            // 跨号搬运含媒体：使用预下载字节流通过发布号上传并按发布号缓存 copy_media
                            for (m_idx, dl) in downloaded_media.iter().enumerate() {
                                if cancel.is_cancelled() {
                                    stopped = true;
                                    break;
                                }
                                let cap = if m_idx == 0 {
                                    caption_text.as_str()
                                } else {
                                    ""
                                };
                                let cached = cross_upload_cache
                                    .get(&(tgt_account_id.clone(), m_idx))
                                    .cloned();
                                let res = request_with_wait(
                                    &mgr.limiter,
                                    &tgt_account_id,
                                    &tkey,
                                    cancel,
                                    |label, rem| {
                                        if rem > 0 {
                                            task.countdown = format!("{label} {rem}s");
                                            mgr.emit_task_countdown(task);
                                        }
                                    },
                                    || {
                                        let cap_c = cap.to_string();
                                        let cached_ref = cached.as_ref();
                                        async move {
                                            if dl.is_photo {
                                                send_photo_with_cache(
                                                    send_client,
                                                    peer_val,
                                                    &cap_c,
                                                    "plain",
                                                    &dl.filename,
                                                    &dl.bytes,
                                                    cached_ref,
                                                    topic_val,
                                                    cfg.no_webpage,
                                                    cfg.silent,
                                                )
                                                .await
                                                .map(|(_, m)| m)
                                            } else {
                                                send_document_with_cache(
                                                    send_client,
                                                    peer_val,
                                                    &cap_c,
                                                    "plain",
                                                    &dl.filename,
                                                    &dl.bytes,
                                                    cached_ref,
                                                    topic_val,
                                                    cfg.no_webpage,
                                                    cfg.silent,
                                                )
                                                .await
                                                .map(|(_, m)| m)
                                            }
                                        }
                                    },
                                )
                                .await;
                                task.countdown.clear();
                                match res {
                                    Ok(maybe_m) => {
                                        if let Some(m) = maybe_m {
                                            cross_upload_cache
                                                .insert((tgt_account_id.clone(), m_idx), m);
                                        }
                                    }
                                    Err(WaitOutcome::Stopped) => {
                                        stopped = true;
                                        break;
                                    }
                                    Err(WaitOutcome::Error(e)) => {
                                        sent_ok = false;
                                        fail_is_write_blocked =
                                            crate::error::should_auto_leave_on_send_error(&e);
                                        fail_note = Some(safe_invocation_error(&e));
                                        break;
                                    }
                                }
                            }
                        } else {
                            // 纯文本发送
                            let res = request_with_wait(
                                &mgr.limiter,
                                &tgt_account_id,
                                &tkey,
                                cancel,
                                |label, rem| {
                                    if rem > 0 {
                                        task.countdown = format!("{label} {rem}s");
                                        mgr.emit_task_countdown(task);
                                    }
                                },
                                || {
                                    let final_text_c = plain_text.clone();
                                    async move {
                                        let mut input = apply_message_options(
                                            build_formatted_message(&final_text_c, "plain"),
                                            cfg.no_webpage,
                                            cfg.silent,
                                        );
                                        if topic_val.is_some() {
                                            input = input.reply_to(topic_val);
                                        }
                                        send_client
                                            .send_message(peer_val, input)
                                            .await
                                            .map(|_| ())
                                    }
                                },
                            )
                            .await;
                            task.countdown.clear();
                            match res {
                                Ok(()) => {}
                                Err(WaitOutcome::Stopped) => stopped = true,
                                Err(WaitOutcome::Error(e)) => {
                                    sent_ok = false;
                                    fail_is_write_blocked =
                                        crate::error::should_auto_leave_on_send_error(&e);
                                    fail_note = Some(safe_invocation_error(&e));
                                }
                            }
                        }

                        if stopped {
                            unit_aborted = true;
                            break;
                        }

                        seq = seq.saturating_add(1);
                        task.processed = task.processed.saturating_add(1);
                        task.total = task.total.max(task.processed);
                        if sent_ok {
                            unit_any_delivered = true;
                            task.succeeded = task.succeeded.saturating_add(1);
                            let _ = mgr
                                .storage
                                .clear_engage_write_blocks(&[(tgt_account_id.clone(), tgt_group_id)]);
                            let cross_tag = if !same_account && !downloaded_media.is_empty() {
                                "[跨号媒体] "
                            } else {
                                ""
                            };
                            let note = format!("{ai_tag}{album_tag}{cross_tag}已搬运消息 #{primary_mid}");
                            mgr.record_item(
                                &task.id,
                                &item_key,
                                seq,
                                &tgt_account_label,
                                &tgt_label,
                                "成功",
                                &note,
                            );
                            mgr.append_log(
                                accounts
                                    .get(&tgt_account_id)
                                    .map(|a| a.phone.as_str())
                                    .unwrap_or("-"),
                                "频道实时搬运",
                                "成功",
                                &format!("{tgt_label} · {note}"),
                            );
                        } else {
                            task.failed = task.failed.saturating_add(1);
                            let mut err_note = fail_note.unwrap_or_else(|| "发送失败".into());
                            if fail_is_write_blocked {
                                let _ = mgr.storage.record_engage_write_block(
                                    &tgt_account_id,
                                    tgt_group_id,
                                    &err_note,
                                );
                                err_note.push_str("（已记入7日禁言账本，后续新帖自动跳过）");
                            }
                            mgr.record_item(
                                &task.id,
                                &item_key,
                                seq,
                                &tgt_account_label,
                                &tgt_label,
                                "失败",
                                &err_note,
                            );
                            mgr.append_log(
                                accounts
                                    .get(&tgt_account_id)
                                    .map(|a| a.phone.as_str())
                                    .unwrap_or("-"),
                                "频道实时搬运",
                                "失败",
                                &format!("{tgt_label} · {err_note}"),
                            );
                            // 发布账号触发掉线/封号/受限时按严重程度处置：
                            // - AuthInvalid / Frozen：会话已死，立即驱逐并失效租约；
                            // - PeerFlood：会话仍有效，保留原租约直到热备成功接管全部目标后再释放，避免空热备池场景误毁共享连接。
                            if let Some(issue) = crate::tasks::classify_runtime_issue_from_note(&err_note) {
                                mgr.record_account_runtime_issue_from_note(&tgt_account_id, &err_note);
                                if !same_account {
                                    let is_session_dead = matches!(
                                        issue,
                                        crate::tasks::AccountRuntimeIssue::AuthInvalid
                                            | crate::tasks::AccountRuntimeIssue::Frozen
                                    );
                                    if is_session_dead {
                                        if let Some(old_lease) = target_leases.remove(&tgt_account_id) {
                                            old_lease.invalidate().await;
                                        }
                                    }
                                    if !cfg.standby_tag.trim().is_empty() {
                                        while let Some(standby_acc) = super::pick_standby_account(
                                            &mgr.storage,
                                            &cfg.standby_tag,
                                            &used_relay_ids,
                                        ) {
                                            if cancel.is_cancelled() {
                                                break;
                                            }
                                            used_relay_ids.insert(standby_acc.id.clone());
                                            let new_lease = match tokio::select! {
                                                biased;
                                                _ = cancel.cancelled() => break,
                                                res = mgr.acquire_account_session(&standby_acc, &cur_settings) => res,
                                            } {
                                                Ok(l) => l,
                                                Err(e) => {
                                                    if cancel.is_cancelled() {
                                                        break;
                                                    }
                                                    mgr.record_account_runtime_issue_from_note(
                                                        &standby_acc.id,
                                                        &e.to_string(),
                                                    );
                                                    continue;
                                                }
                                            };
                                            if cancel.is_cancelled() {
                                                break;
                                            }
                                            let dm = match load_dialog_map(new_lease.client(), cancel).await {
                                                Ok(d) => d,
                                                Err(e) => {
                                                    if cancel.is_cancelled() {
                                                        break;
                                                    }
                                                    let err_str = e.to_string();
                                                    mgr.record_account_runtime_issue_from_note(
                                                        &standby_acc.id,
                                                        &err_str,
                                                    );
                                                    if matches!(
                                                        crate::tasks::classify_runtime_issue_from_note(&err_str),
                                                        Some(
                                                            crate::tasks::AccountRuntimeIssue::AuthInvalid
                                                                | crate::tasks::AccountRuntimeIssue::Frozen
                                                        )
                                                    ) {
                                                        new_lease.invalidate().await;
                                                        continue;
                                                    }
                                                    HashMap::new()
                                                }
                                            };
                                            if cancel.is_cancelled() {
                                                break;
                                            }
                                            // 严禁复用旧号的频道 access_hash，仅接受热备号自身可访问的目标
                                            let Some(_) =
                                                resolve_standby_peer(&dm, &resolved_targets[t_idx].0)
                                            else {
                                                continue;
                                            };
                                            let new_lbl = standby_acc.display_label();
                                            let new_phone = standby_acc.phone.clone();
                                            let standby_id = standby_acc.id.clone();
                                            // 同步迁移该异常发布号名下的所有目标频道至新热备号，避免其余目标变成无租约孤儿
                                            let mut rebound_cnt = 0usize;
                                            for (other_tgt, other_peer) in resolved_targets.iter_mut() {
                                                if other_tgt.account_id == tgt_account_id {
                                                    if let Some(np) = resolve_standby_peer(&dm, other_tgt) {
                                                        other_tgt.account_id = standby_id.clone();
                                                        other_tgt.account_label = new_lbl.clone();
                                                        other_tgt.access_hash = None;
                                                        *other_peer = np;
                                                        rebound_cnt += 1;
                                                    }
                                                }
                                            }
                                            // 仅当旧发布号已不再绑定任何目标时安全释放其租约（PeerFlood 会话未失效，无需 invalidate）
                                            if !is_session_dead
                                                && !resolved_targets
                                                    .iter()
                                                    .any(|(t, _)| t.account_id == tgt_account_id)
                                            {
                                                target_leases.remove(&tgt_account_id);
                                            }
                                            target_leases.insert(standby_id.clone(), new_lease);
                                            accounts.insert(standby_id, standby_acc);
                                            let fo_note = format!(
                                                "发布号 {tgt_account_label} 异常，热备池「#{}」已自动切换 {new_lbl} 接管其 {rebound_cnt} 个发布目标（含「{tgt_group_title}」）",
                                                cfg.standby_tag.trim()
                                            );
                                            mgr.append_log(
                                                &new_phone,
                                                "频道搬运热备切换",
                                                "成功",
                                                &fo_note,
                                            );
                                            mgr.notify_alert(
                                                "account_error",
                                                format!("频道搬运热备已接管 ({new_lbl})"),
                                                fo_note,
                                            );
                                            break;
                                        }
                                    }
                                } else if matches!(
                                    issue,
                                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                                        | crate::tasks::AccountRuntimeIssue::Frozen
                                ) || !cfg.standby_tag.trim().is_empty()
                                {
                                    reader_fatal_reason = Some(err_note.clone());
                                    unit_aborted = true;
                                    break;
                                }
                            }
                        }
                    }

                    // 托管 Bot 官方通道协同发布（支持贴底 CTA 按钮、Spintax/来源变量、防转发保护与跨频道 file_id 复用）
                    if !unit_aborted && has_bot_publish_targets {
                        match mgr.storage.get_managed_bot(&bot_id_clean) {
                            Ok(Some(pub_bot)) if !pub_bot.token.trim().is_empty() => {
                            if bot_revoked_token.as_deref() == Some(pub_bot.token.trim()) {
                                bot_publisher_alive = false;
                            } else {
                            bot_revoked_token = None;
                            bot_publisher_alive = true;
                            let latest_settings = mgr.storage.get_settings().unwrap_or_default();
                            let bot_label = format!("🤖 {}", pub_bot.display_label());
                            let rendered_bot_buttons = render_relay_bot_buttons(
                                &cfg.publish_bot_buttons,
                                &src.group_title,
                            );
                            let mut bot_file_id_cache: HashMap<usize, String> = HashMap::new();
                            let mut bot_album_file_ids: Option<Vec<String>> = None;
                            let mut bot_sent_ok_count = 0u64;
                            let mut bot_token_revoked = false;
                            let mut migrated_bot_targets: Vec<(usize, String, Option<i64>, i64)> =
                                Vec::new();

                            for (b_idx, b_target) in active_bot_targets.iter().enumerate() {
                                if cancel.is_cancelled() {
                                    unit_aborted = true;
                                    break;
                                }
                                if unit_attempted_any {
                                    let iv = pick_interval(cfg.send_interval, cfg.send_interval_max);
                                    if iv > 0
                                        && !sleep_with_countdown(iv, cancel, |rem| {
                                            task.countdown = format!("Bot 下个目标等待 {rem}s");
                                            mgr.emit_task_countdown(task);
                                        })
                                        .await
                                    {
                                        unit_aborted = true;
                                        break;
                                    }
                                    task.countdown.clear();
                                }
                                unit_attempted_any = true;
                                let item_key = format!(
                                    "bot:{}:{}:{}:{}",
                                    pub_bot.id, src.group_id, primary_mid, b_target
                                );
                                let tgt_label = format!("{} → {} (Bot)", src.group_title, b_target);

                                if downloaded_media.is_empty() && plain_text.trim().is_empty() {
                                    seq = seq.saturating_add(1);
                                    task.processed = task.processed.saturating_add(1);
                                    task.skipped = task.skipped.saturating_add(1);
                                    task.total = task.total.max(task.processed);
                                    mgr.record_item(
                                        &task.id,
                                        &item_key,
                                        seq,
                                        &bot_label,
                                        &tgt_label,
                                        "跳过",
                                        "Bot 协同发布跳过不可下载媒体（超 25MB 或特殊消息类型）",
                                    );
                                    continue;
                                }

                                let mut bot_ok = true;
                                let mut bot_err_msg: Option<String> = None;
                                let mut bot_migrated_to: Option<i64> = None;
                                let mut published_mids: Vec<i64> = Vec::new();

                                if downloaded_media.len() >= 2
                                    && downloaded_media.len() <= 10
                                    && downloaded_media.iter().all(|d| d.is_photo)
                                    && cfg.publish_bot_buttons.is_empty()
                                {
                                    // 多图相册直接调用官方 sendMediaGroup 合并发布，首目标直传后缓存 file_id 复用加速后续目标
                                    let parts: Vec<BotAlbumPhotoPart<'_>> = downloaded_media
                                        .iter()
                                        .map(|dl| BotAlbumPhotoPart {
                                            filename: &dl.filename,
                                            content_type: infer_relay_media_mime(
                                                &dl.filename,
                                                dl.is_photo,
                                            ),
                                            bytes: &dl.bytes,
                                        })
                                        .collect();
                                    let send_album = || async {
                                        if let Some(ref fids) = bot_album_file_ids {
                                            send_bot_media_group(
                                                &latest_settings,
                                                &pub_bot.token,
                                                b_target,
                                                fids,
                                                &caption_text,
                                                "plain",
                                                cfg.silent,
                                                cfg.publish_bot_protect_content,
                                                false,
                                            )
                                            .await
                                        } else {
                                            send_bot_media_group_bytes(
                                                &latest_settings,
                                                &pub_bot.token,
                                                b_target,
                                                &parts,
                                                &caption_text,
                                                "plain",
                                                cfg.silent,
                                                cfg.publish_bot_protect_content,
                                                false,
                                            )
                                            .await
                                        }
                                    };
                                    let mut res = tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => {
                                            unit_aborted = true;
                                            break;
                                        }
                                        r = send_album() => r,
                                    };
                                    if let Err(ref err) = res {
                                        if err.code == 429 {
                                            let wait = err.retry_after.unwrap_or(3).min(30);
                                            if sleep_with_countdown(wait, cancel, |rem| {
                                                task.countdown = format!("Bot 限流退避 {rem}s");
                                                mgr.emit_task_countdown(task);
                                            })
                                            .await
                                            {
                                                task.countdown.clear();
                                                res = tokio::select! {
                                                    biased;
                                                    _ = cancel.cancelled() => {
                                                        unit_aborted = true;
                                                        break;
                                                    }
                                                    r = send_album() => r,
                                                };
                                            } else {
                                                unit_aborted = true;
                                            }
                                        }
                                    }
                                    if !unit_aborted {
                                        match res {
                                            Ok((mids, fids)) => {
                                                for m in mids {
                                                    if m > 0 {
                                                        published_mids.push(m);
                                                    }
                                                }
                                                if bot_album_file_ids.is_none()
                                                    && fids.len() == downloaded_media.len()
                                                {
                                                    bot_album_file_ids = Some(fids);
                                                }
                                            }
                                            Err(err) => {
                                                bot_ok = false;
                                                if is_bot_token_unauthorized(err.code) {
                                                    bot_token_revoked = true;
                                                }
                                                if let Some(new_cid) = err.migrate_to_chat_id {
                                                    bot_migrated_to = Some(new_cid);
                                                }
                                                bot_err_msg = Some(format!(
                                                    "Bot API {}: {}",
                                                    err.code, err.description
                                                ));
                                            }
                                        }
                                    }
                                } else if !downloaded_media.is_empty() {
                                    for (m_idx, dl) in downloaded_media.iter().enumerate() {
                                        if cancel.is_cancelled() {
                                            unit_aborted = true;
                                            break;
                                        }
                                        let cap = if m_idx == 0 {
                                            caption_text.as_str()
                                        } else {
                                            ""
                                        };
                                        let btns: &[Vec<BotInlineButton>] = if m_idx == 0 {
                                            &rendered_bot_buttons
                                        } else {
                                            &[]
                                        };
                                        let mime = infer_relay_media_mime(&dl.filename, dl.is_photo);
                                        let send_attempt = || async {
                                            if let Some(fid) = bot_file_id_cache.get(&m_idx) {
                                                if dl.is_photo {
                                                    send_bot_message_protected(
                                                        &latest_settings,
                                                        &pub_bot.token,
                                                        b_target,
                                                        cap,
                                                        "plain",
                                                        Some(fid.as_str()),
                                                        btns,
                                                        cfg.no_webpage,
                                                        cfg.silent,
                                                        cfg.publish_bot_protect_content,
                                                    )
                                                    .await
                                                    .map(|mid| (mid, None))
                                                } else {
                                                    send_bot_document_file_id(
                                                        &latest_settings,
                                                        &pub_bot.token,
                                                        b_target,
                                                        fid,
                                                        cap,
                                                        "plain",
                                                        btns,
                                                        cfg.silent,
                                                        cfg.publish_bot_protect_content,
                                                    )
                                                    .await
                                                    .map(|mid| (mid, None))
                                                }
                                            } else if dl.is_photo {
                                                send_bot_photo_bytes_protected(
                                                    &latest_settings,
                                                    &pub_bot.token,
                                                    b_target,
                                                    cap,
                                                    "plain",
                                                    btns,
                                                    cfg.silent,
                                                    cfg.publish_bot_protect_content,
                                                    &dl.filename,
                                                    mime,
                                                    &dl.bytes,
                                                )
                                                .await
                                            } else {
                                                send_bot_document_bytes(
                                                    &latest_settings,
                                                    &pub_bot.token,
                                                    b_target,
                                                    cap,
                                                    "plain",
                                                    btns,
                                                    cfg.silent,
                                                    cfg.publish_bot_protect_content,
                                                    &dl.filename,
                                                    mime,
                                                    &dl.bytes,
                                                )
                                                .await
                                            }
                                        };
                                        let mut res = tokio::select! {
                                            biased;
                                            _ = cancel.cancelled() => {
                                                unit_aborted = true;
                                                break;
                                            }
                                            r = send_attempt() => r,
                                        };
                                        if let Err(ref err) = res {
                                            if err.code == 429 {
                                                let wait = err.retry_after.unwrap_or(3).min(30);
                                                if sleep_with_countdown(wait, cancel, |rem| {
                                                    task.countdown = format!("Bot 限流退避 {rem}s");
                                                    mgr.emit_task_countdown(task);
                                                })
                                                .await
                                                {
                                                    task.countdown.clear();
                                                    res = tokio::select! {
                                                        biased;
                                                        _ = cancel.cancelled() => {
                                                            unit_aborted = true;
                                                            break;
                                                        }
                                                        r = send_attempt() => r,
                                                    };
                                                } else {
                                                    unit_aborted = true;
                                                    break;
                                                }
                                            }
                                        }
                                        match res {
                                            Ok((mid, maybe_fid)) => {
                                                if mid > 0 {
                                                    published_mids.push(mid);
                                                }
                                                if let Some(fid) = maybe_fid {
                                                    bot_file_id_cache.insert(m_idx, fid);
                                                }
                                            }
                                            Err(err) => {
                                                bot_ok = false;
                                                if is_bot_token_unauthorized(err.code) {
                                                    bot_token_revoked = true;
                                                }
                                                if let Some(new_cid) = err.migrate_to_chat_id {
                                                    bot_migrated_to = Some(new_cid);
                                                }
                                                bot_err_msg = Some(format!(
                                                    "Bot API {}: {}",
                                                    err.code, err.description
                                                ));
                                                break;
                                            }
                                        }
                                    }
                                } else {
                                    let send_txt = || async {
                                        send_bot_message_protected(
                                            &latest_settings,
                                            &pub_bot.token,
                                            b_target,
                                            &plain_text,
                                            "plain",
                                            None,
                                            &rendered_bot_buttons,
                                            cfg.no_webpage,
                                            cfg.silent,
                                            cfg.publish_bot_protect_content,
                                        )
                                        .await
                                    };
                                    let mut res = tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => {
                                            unit_aborted = true;
                                            break;
                                        }
                                        r = send_txt() => r,
                                    };
                                    if let Err(ref err) = res {
                                        if err.code == 429 {
                                            let wait = err.retry_after.unwrap_or(3).min(30);
                                            if sleep_with_countdown(wait, cancel, |rem| {
                                                task.countdown = format!("Bot 限流退避 {rem}s");
                                                mgr.emit_task_countdown(task);
                                            })
                                            .await
                                            {
                                                task.countdown.clear();
                                                res = tokio::select! {
                                                    biased;
                                                    _ = cancel.cancelled() => {
                                                        unit_aborted = true;
                                                        break;
                                                    }
                                                    r = send_txt() => r,
                                                };
                                            } else {
                                                unit_aborted = true;
                                            }
                                        }
                                    }
                                    if !unit_aborted {
                                        match res {
                                            Ok(mid) => {
                                                if mid > 0 {
                                                    published_mids.push(mid);
                                                }
                                            }
                                            Err(err) => {
                                                bot_ok = false;
                                                if is_bot_token_unauthorized(err.code) {
                                                    bot_token_revoked = true;
                                                }
                                                if let Some(new_cid) = err.migrate_to_chat_id {
                                                    bot_migrated_to = Some(new_cid);
                                                }
                                                bot_err_msg = Some(format!(
                                                    "Bot API {}: {}",
                                                    err.code, err.description
                                                ));
                                            }
                                        }
                                    }
                                }

                                if unit_aborted {
                                    break;
                                }

                                seq = seq.saturating_add(1);
                                task.processed = task.processed.saturating_add(1);
                                task.total = task.total.max(task.processed);
                                if bot_ok {
                                    unit_any_delivered = true;
                                    bot_sent_ok_count += 1;
                                    task.succeeded = task.succeeded.saturating_add(1);
                                    let first_mid = published_mids.first().copied().unwrap_or(0);
                                    let mut pinned_ok = false;
                                    if cfg.publish_bot_pin_after_send && first_mid > 0 {
                                        pinned_ok = tokio::select! {
                                            biased;
                                            _ = cancel.cancelled() => false,
                                            r = crate::telegram::bot_ops::pin_bot_chat_message(
                                                &latest_settings,
                                                &pub_bot.token,
                                                b_target,
                                                first_mid,
                                            ) => r.is_ok(),
                                        };
                                    }
                                    let auto_del_mins =
                                        cfg.publish_bot_auto_delete_after_mins.min(1440);
                                    if auto_del_mins > 0 && !published_mids.is_empty() {
                                        let del_at = chrono::Utc::now().timestamp()
                                            + (auto_del_mins as i64) * 60;
                                        for &m in &published_mids {
                                            crate::scheduler::enqueue_pending_bot_auto_delete(
                                                &mgr.storage,
                                                crate::scheduler::PendingBotAutoDelete {
                                                    bot_id: pub_bot.id.clone(),
                                                    chat_target: b_target.clone(),
                                                    message_id: m,
                                                    delete_at_ts: del_at,
                                                    retry_count: 0,
                                                },
                                            );
                                        }
                                    }
                                    let cta_tag = if cfg.publish_bot_buttons.is_empty() {
                                        ""
                                    } else {
                                        "[含CTA按钮] "
                                    };
                                    let extra_tag = format!(
                                        "{}{}",
                                        if pinned_ok { "[已置顶] " } else { "" },
                                        if auto_del_mins > 0 {
                                            format!("[{auto_del_mins}分后自毁] ")
                                        } else {
                                            String::new()
                                        }
                                    );
                                    let note = format!(
                                        "{ai_tag}{album_tag}[Bot协同] {cta_tag}{extra_tag}已搬运消息 #{primary_mid}"
                                    );
                                    mgr.record_item(
                                        &task.id,
                                        &item_key,
                                        seq,
                                        &bot_label,
                                        &tgt_label,
                                        "成功",
                                        &note,
                                    );
                                    mgr.append_log(
                                        &bot_label,
                                        "频道实时搬运",
                                        "成功",
                                        &format!("{tgt_label} · {note}"),
                                    );
                                    let (relay_chat_str, relay_tid) =
                                        crate::telegram::bot_ops::parse_bot_chat_target_and_thread(&b_target);
                                    BotRunnerManager::global().record_event(BotActivityEvent {
                                        id: uuid::Uuid::new_v4().to_string(),
                                        bot_id: pub_bot.id.clone(),
                                        direction: "out".to_string(),
                                        kind: "relay".to_string(),
                                        chat_id: relay_chat_str.parse::<i64>().unwrap_or(0),
                                        message_id: first_mid,
                                        thread_id: relay_tid.unwrap_or(0),
                                        group_chat_id: 0,
                                        sender_user_id: 0,
                                        chat_type: "channel".to_string(),
                                        sender_name: b_target.clone(),
                                        username: String::new(),
                                        text: plain_text.chars().take(360).collect(),
                                        note: format!(
                                            "频道搬运协同发布 · 源「{}」#{primary_mid}{}",
                                            src.group_title,
                                            if first_mid > 0 {
                                                format!(" -> #{first_mid}")
                                            } else {
                                                String::new()
                                            }
                                        ),
                                        created_at: now_str(),
                                        ..Default::default()
                                    });
                                } else {
                                    task.failed = task.failed.saturating_add(1);
                                    let mut err_note =
                                        bot_err_msg.unwrap_or_else(|| "Bot 发布失败".into());
                                    if let Some(new_cid) = bot_migrated_to {
                                        let (old_chat_str, _) =
                                            crate::telegram::bot_ops::parse_bot_chat_target_and_thread(
                                                b_target,
                                            );
                                        let old_cid_opt = old_chat_str.parse::<i64>().ok();
                                        let rewritten =
                                            rewrite_bot_relay_target_for_migration(b_target, new_cid);
                                        migrated_bot_targets.push((
                                            b_idx,
                                            rewritten.clone(),
                                            old_cid_opt,
                                            new_cid,
                                        ));
                                        err_note.push_str(&format!(
                                            "（已自动将搬运目标升级为超级群 {rewritten}，后续新帖无缝续发）"
                                        ));
                                    }
                                    mgr.record_item(
                                        &task.id,
                                        &item_key,
                                        seq,
                                        &bot_label,
                                        &tgt_label,
                                        "失败",
                                        &err_note,
                                    );
                                    mgr.append_log(
                                        &bot_label,
                                        "频道实时搬运",
                                        "失败",
                                        &format!("{tgt_label} · {err_note}"),
                                    );
                                    if bot_token_revoked {
                                        bot_publisher_alive = false;
                                        bot_revoked_token = Some(pub_bot.token.trim().to_string());
                                        crate::api::bots::mark_bot_token_unauthorized(
                                            &mgr.storage,
                                            &pub_bot.id,
                                            &err_note,
                                        );
                                        if !unit_any_delivered {
                                            unit_aborted = true;
                                        }
                                        break;
                                    }
                                }
                            }

                            if !migrated_bot_targets.is_empty() {
                                let mut targets_changed = false;
                                for (b_idx, new_target, old_cid_opt, new_cid) in
                                    migrated_bot_targets
                                {
                                    if let Some(slot) = active_bot_targets.get_mut(b_idx) {
                                        let prev = slot.clone();
                                        if *slot != new_target {
                                            *slot = new_target.clone();
                                            targets_changed = true;
                                        }
                                        if let Some(old_cid) = old_cid_opt {
                                            let _ = mgr.storage.migrate_bot_subscriber_chat_id(
                                                &pub_bot.id,
                                                old_cid,
                                                new_cid,
                                            );
                                        }
                                        mgr.append_log(
                                            &bot_label,
                                            "频道搬运 Bot 目标超级群升级自愈",
                                            "成功",
                                            &format!("普通群 {prev} 已升级为超级群 {new_target}，已自动热更新并持久化发布目标"),
                                        );
                                    }
                                }
                                if targets_changed {
                                    let mut seen_targets = std::collections::HashSet::new();
                                    active_bot_targets
                                        .retain(|t| seen_targets.insert(t.to_ascii_lowercase()));
                                    if let Some(obj) = task.config.as_object_mut() {
                                        obj.insert(
                                            "publish_bot_targets".to_string(),
                                            serde_json::json!(active_bot_targets),
                                        );
                                    }
                                    mgr.save_task_snapshot(task);
                                }
                            }

                            if bot_sent_ok_count > 0 {
                                let _ = mgr.storage.update_managed_bot_in_place(&pub_bot.id, |b| {
                                    b.total_sent = b.total_sent.saturating_add(bot_sent_ok_count);
                                    b.updated_at = now_str();
                                });
                            }
                            }
                            }
                            _ => {
                                bot_publisher_alive = false;
                                mgr.append_log(
                                    "-",
                                    "频道实时搬运",
                                    "失败",
                                    &format!("协同发布 Bot ({bot_id_clean}) 已被删除或 Token 为空，跳过 Bot 推送"),
                                );
                            }
                        }
                    }

                    if unit_any_delivered {
                        src_relayed_units = src_relayed_units.saturating_add(1);
                        if let Some(fp) = dedup_fp {
                            let now_ts = chrono::Utc::now().timestamp();
                            seen_hashes.insert(fp, now_ts);
                            prune_and_save_seen_hashes(
                                &mut task.stats,
                                &mut seen_hashes,
                                now_ts,
                                dedup_window_secs,
                            );
                        }
                    }
                    if (!unit_aborted && unit_attempted_any) || unit_any_delivered {
                        new_max_id = new_max_id.max(unit_max_id);
                    }
                    // 若全部个人号发布目标均已失去有效连接租约且无可用托管 Bot 协同发布通道，立即中止任务防静默吞帖推进水位
                    let target_aids: Vec<&str> = resolved_targets
                        .iter()
                        .map(|(t, _)| t.account_id.as_str())
                        .collect();
                    let live_target_aids: HashSet<&str> =
                        target_leases.keys().map(String::as_str).collect();
                    let any_deliverable_target = has_deliverable_relay_target(
                        &target_aids,
                        &reader_id,
                        &live_target_aids,
                        bot_publisher_alive,
                    );
                    if !any_deliverable_target {
                        // 提前返回前先落盘本轮已成功搬运单元的水位，防止重启恢复后对已发帖重复搬运
                        if new_max_id > prev_wm {
                            watermarks.insert(src_wm_key.clone(), new_max_id);
                            save_watermarks(&mut task.stats, &watermarks);
                        }
                        let stop_note = if has_bot_publish_targets && !bot_publisher_alive && resolved_targets.is_empty() {
                            if bot_revoked_token.is_some() {
                                "协同发布 Bot Token 已失效或被吊销（HTTP 401），且无其余个人号发布目标，搬运任务已自动停止"
                            } else {
                                "协同发布 Bot 已被删除或 Token 为空，且无其余个人号发布目标，搬运任务已自动停止"
                            }
                        } else {
                            "所有目标发布账号均已异常失效且无可用热备接管，搬运任务已自动停止以防漏帖"
                        };
                        mgr.notify_alert(
                            "account_error",
                            format!("频道搬运全部发布通道失效 ({})", task.name),
                            stop_note.to_string(),
                        );
                        mgr.finish_worker(task, "账号异常停止", stop_note);
                        return;
                    }
                    if reader_fatal_reason.is_some() || cancel.is_cancelled() {
                        break;
                    }
                }

                src_had_error.remove(&src_wm_key);
                last_src_health_hb.insert(src_wm_key.clone(), std::time::Instant::now());
                let _ = mgr.storage.record_relay_source_poll(
                    src,
                    &reader_id,
                    &reader_acc.display_label(),
                    src_relayed_units,
                    task.skipped.saturating_sub(src_skipped_before) as u64,
                    None,
                );
                if new_max_id > prev_wm {
                    watermarks.insert(src_wm_key, new_max_id);
                    save_watermarks(&mut task.stats, &watermarks);
                    task.summary = format!(
                        "监听中：已搬运 {} 条，跳过 {} 条，失败 {} 条",
                        task.succeeded, task.skipped, task.failed
                    );
                    mgr.save_task_snapshot(task);
                }
                if reader_fatal_reason.is_some() {
                    break;
                }
            }

            if cancel.is_cancelled() {
                break;
            }
            // 读取号健康检测与 7×24 热备读取号接管（杜绝读取号掉线/封号后任务静默“假活着”，同时豁免正常平台 FloodWait 退避）
            if reader_flood_wait_secs.is_some() {
                // 正常限流退避不累计连续断线计数，等待本轮末尾退避倒计时结束后自动恢复
            } else if reader_poll_any_ok && reader_fatal_reason.is_none() {
                reader_fail_streak = 0;
            } else if reader_fatal_reason.is_some() || reader_poll_err_note.is_some() {
                reader_fail_streak += 1;
                let trigger_failover = reader_fatal_reason.is_some() || reader_fail_streak >= 6;
                if trigger_failover {
                    let reason = reader_fatal_reason
                        .or(reader_poll_err_note)
                        .unwrap_or_else(|| "连续 6 轮拉取源频道失败".to_string());
                    let old_reader_id = reader_id.clone();
                    let old_reader_label = reader_acc.display_label();
                    let old_reader_phone = reader_acc.phone.clone();
                    mgr.record_account_runtime_issue_from_note(&old_reader_id, &reason);
                    mgr.append_log(
                        &old_reader_phone,
                        "频道搬运读取号异常",
                        "失败",
                        &reason,
                    );

                    // 尝试从热备标签池自动拉起新读取号并重新解析源频道 PeerRef（保留全部 watermarks）
                    let mut switched_reader = false;
                    if !cfg.standby_tag.trim().is_empty() {
                        while let Some(standby_acc) = super::pick_standby_account(
                            &mgr.storage,
                            &cfg.standby_tag,
                            &used_relay_ids,
                        ) {
                            if cancel.is_cancelled() {
                                break;
                            }
                            used_relay_ids.insert(standby_acc.id.clone());
                            let new_lease = match tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break,
                                res = mgr.acquire_account_session(&standby_acc, &cur_settings) => res,
                            } {
                                Ok(l) => l,
                                Err(e) => {
                                    if cancel.is_cancelled() {
                                        break;
                                    }
                                    mgr.record_account_runtime_issue_from_note(
                                        &standby_acc.id,
                                        &e.to_string(),
                                    );
                                    continue;
                                }
                            };
                            if cancel.is_cancelled() {
                                break;
                            }
                            let new_dm = match load_dialog_map(new_lease.client(), cancel).await {
                                Ok(d) => d,
                                Err(e) => {
                                    if cancel.is_cancelled() {
                                        break;
                                    }
                                    let err_str = e.to_string();
                                    mgr.record_account_runtime_issue_from_note(
                                        &standby_acc.id,
                                        &err_str,
                                    );
                                    if matches!(
                                        crate::tasks::classify_runtime_issue_from_note(&err_str),
                                        Some(
                                            crate::tasks::AccountRuntimeIssue::AuthInvalid
                                                | crate::tasks::AccountRuntimeIssue::Frozen
                                        )
                                    ) {
                                        new_lease.invalidate().await;
                                        continue;
                                    }
                                    HashMap::new()
                                }
                            };
                            if cancel.is_cancelled() {
                                break;
                            }
                            let mut next_sources: Vec<(BroadcastTarget, PeerRef)> = Vec::new();
                            for src in &cfg.sources {
                                if let Some(p) = resolve_standby_peer(&new_dm, src) {
                                    let mut cloned_src = src.clone();
                                    cloned_src.account_id = standby_acc.id.clone();
                                    cloned_src.account_label = standby_acc.display_label();
                                    cloned_src.access_hash = None;
                                    next_sources.push((cloned_src, p));
                                }
                            }
                            if next_sources.is_empty() {
                                continue;
                            }
                            // 确认切换后仍至少保留 1 个可投递发布通道（含托管 Bot 协同发布，避免单号/纯Bot场景误拒健康热备读取号）
                            let has_other_publisher = resolved_targets.iter().any(|(t, _)| {
                                t.account_id != old_reader_id
                                    && target_leases.contains_key(&t.account_id)
                            });
                            let new_reader_deliverable_cnt = resolved_targets
                                .iter()
                                .filter(|(t, _)| {
                                    t.account_id == old_reader_id
                                        && resolve_standby_peer(&new_dm, t).is_some()
                                })
                                .count();
                            if !has_other_publisher && new_reader_deliverable_cnt == 0 && !bot_publisher_alive {
                                continue;
                            }
                            // 将原本复用原读取号发送的目标同步切换到新读取号（严禁复用旧号频道 access_hash），并裁剪新号未加入的旧读取号死目标
                            let standby_label = standby_acc.display_label();
                            let unmatched_targets = rebind_and_prune_relay_reader_targets(
                                &mut resolved_targets,
                                &old_reader_id,
                                &standby_acc.id,
                                &standby_label,
                                |tgt| resolve_standby_peer(&new_dm, tgt),
                            );
                            if !unmatched_targets.is_empty() {
                                mgr.append_log(
                                    &standby_acc.phone,
                                    "频道搬运读取号热备切换",
                                    "跳过",
                                    &format!(
                                        "新热备读取号 {} 尚未加入以下原同号发布目标，将暂跳过投递：{}",
                                        standby_acc.display_label(),
                                        unmatched_targets.join("、")
                                    ),
                                );
                            }
                            let old_lease = std::mem::replace(&mut reader_lease, new_lease);
                            old_lease.invalidate().await;
                            reader_id = standby_acc.id.clone();
                            let new_label = standby_acc.display_label();
                            let new_phone = standby_acc.phone.clone();
                            reader_acc = standby_acc.clone();
                            accounts.insert(standby_acc.id.clone(), standby_acc);
                            source_peers = next_sources;
                            reader_fail_streak = 0;
                            switched_reader = true;
                            seq += 1;
                            let fo_note = format!(
                                "原读取号 {old_reader_label} 异常（{reason}），热备池「#{}」已自动切换 {new_label} 接管监听",
                                cfg.standby_tag.trim()
                            );
                            mgr.record_item(
                                &task.id,
                                &format!("relay:reader-failover:{}:{}", reader_id, seq),
                                seq,
                                &new_label,
                                "读取号热备接管",
                                "成功",
                                &fo_note,
                            );
                            mgr.append_log(&new_phone, "频道搬运读取号热备切换", "成功", &fo_note);
                            mgr.notify_alert(
                                "account_error",
                                format!("频道搬运读取号热备已接管 ({new_label})"),
                                fo_note,
                            );
                            break;
                        }
                    }

                    if cancel.is_cancelled() {
                        break;
                    }
                    if !switched_reader {
                        reader_lease.invalidate().await;
                        let stop_note = format!(
                            "监听读取号 {old_reader_label} 异常中断且无可用热备号接管：{reason}"
                        );
                        mgr.notify_alert(
                            "account_error",
                            format!("频道搬运读取号中断 ({})", task.name),
                            stop_note.clone(),
                        );
                        let stop_st = super::broadcast_tasks::classify_broadcast_stop_status(&reason);
                        mgr.finish_worker(task, stop_st, &stop_note);
                        return;
                    }
                }
            }
        }

        let sleep_secs = compute_relay_poll_sleep_secs(poll_secs, reader_flood_wait_secs);
        if !sleep_with_countdown(sleep_secs, cancel, |rem| {
            task.countdown = if reader_flood_wait_secs.is_some() {
                format!("读取号限流退避 · {rem}s")
            } else if in_window {
                format!("下次轮询源频道 · {rem}s")
            } else {
                format!("非活跃时段休眠 · {rem}s")
            };
            mgr.emit_task_countdown(task);
        })
        .await
        {
            break;
        }
        task.countdown.clear();
    }

    let prev_skipped = task.skipped;
    mgr.recount_task_from_items(task);
    if task.skipped < prev_skipped {
        task.skipped = prev_skipped;
    }
    mgr.finish_worker(
        task,
        "已停止",
        &format!(
            "搬运已停止：累计成功 {} / 失败 {} / 跳过 {}",
            task.succeeded, task.failed, task.skipped
        ),
    );
}
