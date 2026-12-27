//! Telegram 多 Bot 矩阵管理 HTTP API 模块。
//!
//! 支持多 Bot 添加/批量导入、在线 `getMe` / `getWebhookInfo` / `getMyCommands` / 简介全量同步、
//! 在线修改 Bot 资料与斜杠命令菜单、HTTPS Webhook 绑定/清除、内置 7×24 长轮询自动回复与内联键盘菜单、
//! AI + 企业知识库私聊兜底、单发/全量订阅者群发广播、订阅者与关联群组目录管理，以及一键设为系统告警 Bot。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{
    AppSettings, BotAutoReplyRule, BotCommandItem, BotInlineArticle, BotInlineButton,
    BotSubscriberRecord, ManagedBotPublicView, ManagedBotRecord,
};
use crate::notify::validate_telegram_bot_token;
use crate::storage::now_str;
use crate::telegram::bot_ops::{
    BotActivityEvent, BotAlbumPhotoPart, BotApiError, BotDefaultAdminRights, BotMenuButtonConfig, BotPollConfig,
    BotRunnerManager, BotStarsInvoiceConfig, audit_single_bot_group,
    build_self_hosted_bot_webhook_url, compute_bot_analytics, compute_bot_campaign_stats,
    compute_bot_matrix_analytics, create_bot_stars_invoice_link,
    create_bot_subscription_invite_link, delete_bot_webhook_on_tg,
    evaluate_bot_group_antispam_with_whitelist, fetch_bot_chat_administrators,
    fetch_bot_chat_info, fetch_bot_commands_on_tg, fetch_bot_default_admin_rights,
    fetch_bot_full_snapshot, fetch_bot_menu_button, fetch_bot_profile_on_tg,
    fetch_bot_star_transactions, filter_bot_broadcast_targets_with_tag,
    generate_bot_webhook_secret, is_harmless_webhook_probe,
    normalize_admin_forward_config, normalize_bot_antispam_whitelist, normalize_bot_command_scope,
    normalize_bot_duty_window, normalize_bot_language_code, normalize_bot_react_emoji,
    normalize_group_captcha_timeout_mins, parse_batch_bot_import_lines, parse_bot_chat_target_and_thread,
    parse_bot_relay_source,
    parse_bot_subscribers_import_lines, perform_bot_chat_action_ext, perform_bot_chat_governance,
    perform_bot_forum_topic_action, perform_bot_message_action, perform_bot_set_chat_permissions,
    pin_bot_chat_message, process_bot_updates_batch_with_mode,
    refund_bot_star_payment, relay_bot_message, resolve_multi_bot_target_reply_markup,
    resolve_send_bot_reply_markup,
    revoke_bot_chat_invite_link, sanitize_bot_reply_keyboard,
    select_bot_group_subscribers_for_audit, send_bot_document_bytes, send_bot_document_file_id,
    send_bot_media_group, send_bot_media_group_bytes, send_bot_message_ext,
    send_bot_message_full_with_effect,
    send_bot_photo_bytes_ext, send_bot_photo_file_id, send_bot_poll,
    send_bot_stars_invoice,
    set_bot_chat_photo_bytes, set_bot_default_admin_rights_on_tg, set_bot_menu_button_on_tg,
    set_bot_webhook_on_tg, should_skip_matrix_broadcast_duplicate,
    simulate_bot_auto_reply_in_chat, simulate_bot_inline_query, sync_bot_commands_on_tg,
    sync_bot_commands_with_scope_on_tg, test_bot_webhook_endpoint, to_public_view,
    update_bot_profile_on_tg, validate_and_build_bot_poll_payload, validate_bot_antispam_config,
    validate_bot_auto_replies, validate_bot_chat_action_params_ext,
    validate_bot_force_sub_config, validate_bot_inline_articles,
    validate_bot_keyboard_mode_for_batch, validate_bot_media_group_photos,
    validate_bot_stars_invoice, validate_bot_stars_refund, validate_bot_text_and_photo_url,
    validate_bot_token_rotation_identity,
    validate_inline_buttons,
    verify_bot_webhook_secret,
};

/// 单个面板最多托管的 Telegram Bot 数量上限。
pub const MAX_MANAGED_BOTS: usize = 200;

/// 自托管 Bot Webhook 并发处理上限与待处理排队容量（防止恶意洪泛或上游抖动导致任务无限堆积 OOM）。
const BOT_WEBHOOK_MAX_CONCURRENCY: usize = 64;
const BOT_WEBHOOK_MAX_PENDING: usize = 256;

static BOT_WEBHOOK_SEMAPHORE: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(BOT_WEBHOOK_MAX_CONCURRENCY)));
static BOT_WEBHOOK_PENDING: AtomicUsize = AtomicUsize::new(0);

/// Webhook 后台派发队列占位守卫（离开作用域时自动归还 pending 计数，确保 panic 安全）。
pub struct BotWebhookPendingGuard {
    counter: &'static AtomicUsize,
}

impl Drop for BotWebhookPendingGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 原子预占一个 Webhook 处理配额；超过 `max_pending` 上限时拒绝并返回 `None`（交由 Telegram 官方重试）。
pub fn try_reserve_bot_webhook_slot(
    counter: &'static AtomicUsize,
    max_pending: usize,
) -> Option<BotWebhookPendingGuard> {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        if cur >= max_pending {
            return None;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(BotWebhookPendingGuard { counter }),
            Err(actual) => cur = actual,
        }
    }
}

/// 清洗用户上传 multipart 文件名：剥离路径分隔符（`/`、`\`）与控制字符/引号，防 Header 注入与日志伪造。
pub(crate) fn sanitize_bot_upload_filename(raw: &str, fallback: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\'' | ';'))
        .take(120)
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 严格校验并归一化上传字段的 MIME `Content-Type`（仅允许标准 `type/subtype`，彻底阻断 `\r\n` 头注入与任意参数污染）。
pub(crate) fn sanitize_bot_upload_content_type(raw: &str, fallback: &str) -> String {
    let base = raw.split(';').next().unwrap_or("").trim();
    if base.len() < 3 || base.len() > 80 {
        return fallback.to_string();
    }
    let Some((major, minor)) = base.split_once('/') else {
        return fallback.to_string();
    };
    let is_token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'+' | b'_'))
    };
    if is_token(major) && is_token(minor) {
        format!("{}/{}", major.to_ascii_lowercase(), minor.to_ascii_lowercase())
    } else {
        fallback.to_string()
    }
}

/// 从标准 Telegram Bot Token（`<bot_user_id>:<secret>`）提取正向数字 Bot User ID。
pub fn extract_bot_user_id_from_token(token: &str) -> Option<i64> {
    let (id_part, secret) = token.trim().split_once(':')?;
    if id_part.is_empty() || secret.is_empty() || !id_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id_part.parse::<i64>().ok().filter(|&id| id > 0)
}

/// 检查目标 Token 或解析出的 `bot_user_id` 是否与现有托管 Bot 冲突（同时拦截同 Token 重复及同 Bot 轮换 Token 后重复添加）。
pub fn find_duplicate_managed_bot<'a>(
    existing: &'a [ManagedBotRecord],
    token: &str,
    resolved_bot_user_id: Option<i64>,
    ignore_record_id: Option<&str>,
) -> Option<&'a ManagedBotRecord> {
    let clean_token = token.trim();
    let candidate_uid = resolved_bot_user_id
        .filter(|&id| id > 0)
        .or_else(|| extract_bot_user_id_from_token(clean_token));
    existing.iter().find(|b| {
        if ignore_record_id.is_some_and(|ig| b.id == ig) {
            return false;
        }
        if b.token == clean_token {
            return true;
        }
        if let Some(uid) = candidate_uid {
            let existing_uid = if b.bot_user_id > 0 {
                Some(b.bot_user_id)
            } else {
                extract_bot_user_id_from_token(&b.token)
            };
            if existing_uid == Some(uid) {
                return true;
            }
        }
        false
    })
}

/// 可取消的异步等待；返回 `true` 表示等待正常完成，`false` 表示期间系统停机取消。
async fn sleep_cancel_aware(
    cancel: &tokio_util::sync::CancellationToken,
    dur: Duration,
) -> bool {
    if dur.is_zero() {
        return !cancel.is_cancelled();
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(dur) => true,
    }
}

/// 执行单次 Bot API 投递，并在命中 Telegram `429 Too Many Requests` 时可取消退避重试一次。
///
/// - 返回 `None`：退避期间收到停机取消信号，调用方应立刻中止剩余广播循环；
/// - 返回 `Some(res)`：首次成功、非 429 错误或 429 重试后的最终结果。
pub async fn send_bot_with_429_retry<T, F, Fut>(
    cancel: &tokio_util::sync::CancellationToken,
    mut op: F,
) -> Option<Result<T, crate::telegram::bot_ops::BotApiError>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, crate::telegram::bot_ops::BotApiError>>,
{
    let first = op().await;
    if let Err(ref err) = first {
        if err.code == 429 {
            let wait = err.retry_after.unwrap_or(2).clamp(1, 20);
            if !sleep_cancel_aware(cancel, Duration::from_secs(wait)).await {
                return None;
            }
            return Some(op().await);
        }
    }
    Some(first)
}

/// 自动处理 Telegram Bot API 429 频控重试 + 普通群升级超级群（`migrate_to_chat_id`）自动原子迁移与透明重投：
/// - 返回 `None`：退避期间收到停机取消信号；
/// - 返回 `Some((res, effective_chat_id))`：包含最终发送结果与生效的 chat_id（若发生超级群升级则返回新 ID）。
pub async fn send_bot_to_subscriber_resilient<T, F, Fut>(
    cancel: &tokio_util::sync::CancellationToken,
    storage: &Arc<crate::storage::Storage>,
    bot_id: &str,
    chat_id: i64,
    mut send_fn: F,
) -> Option<(Result<T, crate::telegram::bot_ops::BotApiError>, i64)>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, crate::telegram::bot_ops::BotApiError>>,
{
    let orig_target = chat_id.to_string();
    let first = send_bot_with_429_retry(cancel, || send_fn(orig_target.clone())).await?;
    if let Err(ref err) = first {
        if let Some(new_cid) = err
            .migrate_to_chat_id
            .filter(|&cid| cid < 0 && cid != chat_id)
        {
            let st_mig = Arc::clone(storage);
            let bid_mig = bot_id.to_string();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = st_mig.migrate_bot_subscriber_chat_id(&bid_mig, chat_id, new_cid);
            })
            .await;
            let new_target = new_cid.to_string();
            let second = send_bot_with_429_retry(cancel, || send_fn(new_target.clone())).await?;
            return Some((second, new_cid));
        }
    }
    Some((first, chat_id))
}

fn normalize_bot_tags(principal: &AuthPrincipal, raw_tags: &[String]) -> AppResult<Vec<String>> {
    if raw_tags.len() > 100 {
        return Err(AppError::bad_request("单次提交 Bot 分组标签不能超过 100 项"));
    }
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
        if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
            out.push(clean);
            if out.len() >= 10 {
                break;
            }
        }
    }
    if !raw_tags.is_empty() && out.is_empty() {
        return Err(AppError::bad_request(
            "Bot 分组标签不能全部为空白、纯 # 或控制字符；如需不设标签请传空数组 []",
        ));
    }
    if principal.is_account_scoped() {
        for t in &out {
            if !principal.allows_tag(t) {
                return Err(AppError::forbidden(format!(
                    "当前子账号无权使用未授权分组标签「#{t}」"
                )));
            }
        }
        if out.is_empty() {
            if let Some(first) = principal.first_normalized_allowed_tag() {
                out.push(first);
            }
        }
    }
    Ok(out)
}

/// 校验并归一化已存在托管 Bot 的分组标签修改：
/// - 受分组标签隔离约束的子账号在编辑共享 Bot 时，允许原样保留既有外租户标签（避免保存其他配置时误报 403）；
/// - 严禁新增未授权标签、严禁移除归属其他隔离租户的受保护标签（防跨租户踢出共享 Bot），且至少须保留 1 个本人授权标签。
pub(crate) fn normalize_and_validate_bot_tag_update(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    existing_tags: &[String],
    raw_next_tags: &[String],
) -> AppResult<Vec<String>> {
    if raw_next_tags.len() > 100 {
        return Err(AppError::bad_request("单次提交 Bot 分组标签不能超过 100 项"));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_next_tags {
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
        if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
            out.push(clean);
            if out.len() >= 10 {
                break;
            }
        }
    }
    if !raw_next_tags.is_empty() && out.is_empty() {
        return Err(AppError::bad_request(
            "Bot 分组标签不能全部为空白、纯 # 或控制字符；如需清空标签请传空数组 []",
        ));
    }
    if principal.is_account_scoped() {
        let existing_lower: HashSet<String> = existing_tags
            .iter()
            .map(|t| t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        for t in &out {
            if !principal.allows_tag(t) && !existing_lower.contains(&t.to_ascii_lowercase()) {
                return Err(AppError::forbidden(format!(
                    "当前子账号无权添加未授权分组标签「#{t}」"
                )));
            }
        }
        if !out.iter().any(|t| principal.allows_tag(t)) {
            return Err(AppError::forbidden(
                "受分组隔离约束的子账号至少须为该 Bot 保留 1 个已授权分组标签，防止自我锁死",
            ));
        }
        crate::api::accounts::ensure_no_cross_tenant_tag_tampering(
            storage,
            principal,
            existing_tags,
            &out,
        )?;
    }
    Ok(out)
}

pub(crate) fn principal_allows_bot(principal: &AuthPrincipal, bot: &ManagedBotRecord) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    bot.tags.iter().any(|t| principal.allows_tag(t))
}

fn ensure_bot_access(principal: &AuthPrincipal, bot: &ManagedBotRecord) -> AppResult<()> {
    if principal_allows_bot(principal, bot) {
        return Ok(());
    }
    Err(AppError::forbidden(format!(
        "当前子账号仅授权访问标签 [{}] 下的 Bot，无权操作 {}",
        principal.allowed_tags.join(" / "),
        bot.display_label()
    )))
}

fn load_authorized_bot(
    state: &AppState,
    principal: &AuthPrincipal,
    bot_id: &str,
) -> AppResult<ManagedBotRecord> {
    let bot = state
        .storage
        .get_managed_bot(bot_id.trim())?
        .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?;
    ensure_bot_access(principal, &bot)?;
    Ok(bot)
}

fn build_bot_view(state: &AppState, bot: &ManagedBotRecord) -> ManagedBotPublicView {
    let running = BotRunnerManager::global().is_running(&bot.id);
    let subs = state.storage.list_bot_subscribers(&bot.id).unwrap_or_default();
    to_public_view(bot, running, &subs)
}

/// 列出当前账号可见的全部托管 Telegram Bot（严格隐藏明文 Token）。
pub async fn list_bots_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let all_bots = state.storage.list_managed_bots()?;
    let all_subs = state.storage.list_all_bot_subscribers()?;
    let mut subs_by_bot: HashMap<String, Vec<BotSubscriberRecord>> = HashMap::new();
    for s in all_subs {
        subs_by_bot.entry(s.bot_id.clone()).or_default().push(s);
    }
    let runner = BotRunnerManager::global();
    let empty_subs: Vec<BotSubscriberRecord> = Vec::new();
    let items: Vec<ManagedBotPublicView> = all_bots
        .iter()
        .filter(|b| principal_allows_bot(&principal, b))
        .map(|b| {
            let subs = subs_by_bot.get(&b.id).unwrap_or(&empty_subs);
            to_public_view(b, runner.is_running(&b.id), subs)
        })
        .collect();
    let online_count = items.iter().filter(|b| b.status == "正常").count();
    let polling_count = items.iter().filter(|b| b.polling_running).count();
    let total_subscribers: usize = items.iter().map(|b| b.subscriber_count).sum();
    Ok(Json(json!({
        "bots": items,
        "summary": {
            "total": items.len(),
            "online": online_count,
            "polling": polling_count,
            "total_subscribers": total_subscribers,
        }
    })))
}

#[derive(Debug, Deserialize)]
pub struct CreateBotReq {
    pub token: String,
    #[serde(default)]
    pub remark: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub polling_enabled: bool,
}

/// 添加单个 Telegram Bot 并立即通过 `getMe` / `getWebhookInfo` / `getMyCommands` 验证入库。
pub async fn create_bot_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateBotReq>,
) -> AppResult<Json<serde_json::Value>> {
    let token = req.token.trim().to_string();
    if token.is_empty() {
        return Err(AppError::bad_request("请输入 Telegram Bot Token"));
    }
    validate_telegram_bot_token(&token)?;
    let tags = normalize_bot_tags(&principal, &req.tags)?;
    let remark: String = req
        .remark
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_string();

    // 防止同 Token 或同一 Bot 轮换 Token 后重复添加（避免双实例长轮询触发 409 Conflict）
    let existing = state.storage.list_managed_bots()?;
    if let Some(dup) = find_duplicate_managed_bot(&existing, &token, None, None) {
        if dup.token == token {
            return Err(AppError::bad_request("该 Bot Token 已存在于托管列表中"));
        }
        return Err(AppError::bad_request(format!(
            "该 Telegram Bot 已托管为 {}（如已通过 BotFather 轮换 Token，请直接编辑原记录更新 Token）",
            dup.display_label()
        )));
    }
    if existing.len() >= MAX_MANAGED_BOTS {
        return Err(AppError::bad_request(format!(
            "单个面板最多托管 {MAX_MANAGED_BOTS} 个 Telegram Bot"
        )));
    }

    let settings = state.storage.get_settings()?;
    let snap = fetch_bot_full_snapshot(&settings, &token).await?;
    // 网络校验耗时期间可能有并发导入，落盘前基于最新存储快照复核唯一性与总数上限（消除 TOCTOU 竞态）
    let latest_existing = state.storage.list_managed_bots()?;
    if let Some(dup) =
        find_duplicate_managed_bot(&latest_existing, &token, Some(snap.bot_user_id), None)
    {
        return Err(AppError::bad_request(format!(
            "该 Telegram Bot（ID {}）已托管为 {}，请勿重复添加",
            snap.bot_user_id,
            dup.display_label()
        )));
    }
    if latest_existing.len() >= MAX_MANAGED_BOTS {
        return Err(AppError::bad_request(format!(
            "单个面板最多托管 {MAX_MANAGED_BOTS} 个 Telegram Bot"
        )));
    }
    let now = now_str();
    let can_start_polling = req.polling_enabled && snap.webhook_url.is_empty();
    let bot = ManagedBotRecord {
        id: uuid::Uuid::new_v4().to_string(),
        token,
        bot_user_id: snap.bot_user_id,
        username: snap.username,
        name: snap.name,
        short_description: snap.short_description,
        description: snap.description,
        can_join_groups: snap.can_join_groups,
        can_read_all_group_messages: snap.can_read_all_group_messages,
        supports_inline_queries: snap.supports_inline_queries,
        webhook_url: snap.webhook_url,
        webhook_pending_count: snap.webhook_pending_count,
        webhook_last_error: snap.webhook_last_error,
        polling_enabled: can_start_polling,
        last_update_id: 0,
        commands: snap.commands,
        auto_replies: Vec::new(),
        ai_fallback_enabled: false,
        ai_prompt: String::new(),
        kb_categories: Vec::new(),
        status: "正常".to_string(),
        last_error: if req.polling_enabled && !can_start_polling {
            "该 Bot 当前已配置 Webhook，已暂缓自动开启长轮询（清除 Webhook 后可一键开启）".to_string()
        } else {
            String::new()
        },
        tags,
        remark,
        total_sent: 0,
        total_received: 0,
        created_at: now.clone(),
        updated_at: now,
        ..ManagedBotRecord::default()
    };
    state.storage.upsert_managed_bot(&bot)?;
    if can_start_polling {
        BotRunnerManager::global().start_bot(
            Arc::clone(&state.storage),
            bot.id.clone(),
            state.shutdown_cancel.clone(),
        );
    }
    state.tasks.append_audit_log(
        "-",
        "添加 Telegram Bot",
        "成功",
        &bot.display_label(),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "bot": build_bot_view(&state, &bot),
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchImportBotsReq {
    pub raw_text: String,
    #[serde(default)]
    pub default_tags: Vec<String>,
    #[serde(default)]
    pub polling_enabled: bool,
}

/// 批量导入多个 Telegram Bot（每行支持 `token | 备注 | #标签1,#标签2`，逐个在线 `getMe` 校验）。
pub async fn batch_import_bots_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchImportBotsReq>,
) -> AppResult<Json<serde_json::Value>> {
    let parsed = parse_batch_bot_import_lines(&req.raw_text)?;
    let default_tags = normalize_bot_tags(&principal, &req.default_tags)?;
    let settings = state.storage.get_settings()?;
    let existing = state.storage.list_managed_bots()?;
    let mut existing_tokens: HashSet<String> = existing.iter().map(|b| b.token.clone()).collect();
    let mut existing_bot_ids: HashSet<i64> = existing
        .iter()
        .filter_map(|b| {
            if b.bot_user_id > 0 {
                Some(b.bot_user_id)
            } else {
                extract_bot_user_id_from_token(&b.token)
            }
        })
        .collect();
    let mut current_total = existing.len();
    let mut added = Vec::new();
    let mut skipped = 0usize;
    let mut errors: Vec<serde_json::Value> = Vec::new();

    for (token, remark, line_tags) in parsed {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let token_uid = extract_bot_user_id_from_token(&token);
        if existing_tokens.contains(&token)
            || token_uid.is_some_and(|uid| existing_bot_ids.contains(&uid))
        {
            skipped += 1;
            continue;
        }
        if current_total >= MAX_MANAGED_BOTS {
            errors.push(json!({
                "token_masked": crate::telegram::bot_ops::mask_bot_token(&token),
                "error": format!("已达到单个面板最多托管 {MAX_MANAGED_BOTS} 个 Telegram Bot 的上限"),
            }));
            continue;
        }
        let mut merged_tags = line_tags;
        for dt in &default_tags {
            if !merged_tags.iter().any(|t| t.eq_ignore_ascii_case(dt)) {
                merged_tags.push(dt.clone());
            }
        }
        let clean_tags = match normalize_bot_tags(&principal, &merged_tags) {
            Ok(t) => t,
            Err(e) => {
                errors.push(json!({
                    "token_masked": crate::telegram::bot_ops::mask_bot_token(&token),
                    "error": e.to_string(),
                }));
                continue;
            }
        };
        match fetch_bot_full_snapshot(&settings, &token).await {
            Ok(snap) => {
                // 逐条网络校验完成后基于实时存储复核并发写入，避免双请求同时导入同 Bot 或突破总上限
                let live_bots = state.storage.list_managed_bots().unwrap_or_default();
                if find_duplicate_managed_bot(&live_bots, &token, Some(snap.bot_user_id), None)
                    .is_some()
                    || (snap.bot_user_id > 0 && existing_bot_ids.contains(&snap.bot_user_id))
                {
                    skipped += 1;
                    continue;
                }
                if live_bots.len() >= MAX_MANAGED_BOTS {
                    errors.push(json!({
                        "token_masked": crate::telegram::bot_ops::mask_bot_token(&token),
                        "error": format!("已达到单个面板最多托管 {MAX_MANAGED_BOTS} 个 Telegram Bot 的上限"),
                    }));
                    continue;
                }
                let now = now_str();
                let can_poll = req.polling_enabled && snap.webhook_url.is_empty();
                let bot = ManagedBotRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    token: token.clone(),
                    bot_user_id: snap.bot_user_id,
                    username: snap.username,
                    name: snap.name,
                    short_description: snap.short_description,
                    description: snap.description,
                    can_join_groups: snap.can_join_groups,
                    can_read_all_group_messages: snap.can_read_all_group_messages,
                    supports_inline_queries: snap.supports_inline_queries,
                    webhook_url: snap.webhook_url,
                    webhook_pending_count: snap.webhook_pending_count,
                    webhook_last_error: snap.webhook_last_error,
                    polling_enabled: can_poll,
                    last_update_id: 0,
                    commands: snap.commands,
                    auto_replies: Vec::new(),
                    ai_fallback_enabled: false,
                    ai_prompt: String::new(),
                    kb_categories: Vec::new(),
                    status: "正常".to_string(),
                    last_error: String::new(),
                    tags: clean_tags,
                    remark,
                    total_sent: 0,
                    total_received: 0,
                    created_at: now.clone(),
                    updated_at: now,
                    ..ManagedBotRecord::default()
                };
                if let Err(e) = state.storage.upsert_managed_bot(&bot) {
                    errors.push(json!({
                        "token_masked": crate::telegram::bot_ops::mask_bot_token(&token),
                        "error": e.to_string(),
                    }));
                    continue;
                }
                existing_tokens.insert(token);
                if snap.bot_user_id > 0 {
                    existing_bot_ids.insert(snap.bot_user_id);
                }
                if let Some(uid) = token_uid {
                    existing_bot_ids.insert(uid);
                }
                current_total += 1;
                if can_poll {
                    BotRunnerManager::global().start_bot(
                        Arc::clone(&state.storage),
                        bot.id.clone(),
                        state.shutdown_cancel.clone(),
                    );
                }
                added.push(build_bot_view(&state, &bot));
            }
            Err(e) => {
                errors.push(json!({
                    "token_masked": crate::telegram::bot_ops::mask_bot_token(&token),
                    "error": e.to_string(),
                }));
            }
        }
    }

    if !added.is_empty() {
        state.tasks.append_audit_log(
            "-",
            "批量导入 Telegram Bot",
            "成功",
            &format!(
                "成功导入 {} 个 Bot（跳过重复 {} / 失败 {}）",
                added.len(),
                skipped,
                errors.len()
            ),
            &principal.username,
        );
    }

    Ok(Json(json!({
        "ok": true,
        "added_count": added.len(),
        "skipped_count": skipped,
        "failed_count": errors.len(),
        "added": added,
        "errors": errors,
    })))
}

/// 记录广播中的可重试失败目标 ID（自动跳过 403 永久拉黑与 401 Token 失效目标，去重并限制最多保留 500 条）。
pub(crate) fn push_retryable_failed_chat(out: &mut Vec<i64>, err_code: u16, chat_id: i64) {
    if err_code == 403
        || err_code == 401
        || chat_id == 0
        || chat_id == i64::MIN
        || out.len() >= 500
        || out.contains(&chat_id)
    {
        return;
    }
    out.push(chat_id);
}

/// 当 Bot 广播/推送/巡检命中 HTTP 401（Token 已被 `@BotFather` 吊销或篡改）时：
/// 1. 原子标记状态为 `"Token异常"` 并关闭 `polling_enabled`（防止重启后继续拉起失效轮询）；
/// 2. 立即停止运行中的长轮询协程，避免后台继续无意义轰炸 401 请求。
pub(crate) fn mark_bot_token_unauthorized(
    storage: &crate::storage::Storage,
    bot_id: &str,
    err_desc: &str,
) {
    let reason: String = err_desc.trim().chars().take(240).collect();
    let _ = storage.update_managed_bot_in_place(bot_id, |b| {
        b.status = "Token异常".to_string();
        b.polling_enabled = false;
        b.last_error = if reason.is_empty() {
            "Bot Token 已失效或被撤销 (401)".to_string()
        } else {
            reason.clone()
        };
        b.updated_at = now_str();
    });
    BotRunnerManager::global().stop_bot(bot_id);
}

/// 严格解析 multipart 广播表单中的 `chat_ids` 字段（支持 JSON 数组如 `[1001, -1002]` 或逗号/空格分隔列表）：
/// - 空字符串或 `"[]"` 返回空集合（表示不按白名单过滤）；
/// - 非空但包含非法字符、全为 0 或超出上限时直接报错返回 400，彻底杜绝解析失败后静默退化为全量广播！
pub(crate) fn parse_multipart_bot_chat_ids(raw: &str) -> AppResult<Vec<i64>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return Ok(Vec::new());
    }
    let parsed: Vec<i64> = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<i64>>(trimmed).map_err(|_| {
            AppError::bad_request("定向目标 chat_ids JSON 数组格式无效（示例：[1001, -1002]）")
        })?
    } else {
        let mut out = Vec::new();
        for tok in trimmed.split([',', '，', ';', '；', ' ', '\n', '\r', '\t']) {
            let t = tok.trim();
            if t.is_empty() {
                continue;
            }
            let id = t.parse::<i64>().map_err(|_| {
                AppError::bad_request(format!("定向目标 chat_ids 包含无效数字 ID：「{t}」"))
            })?;
            out.push(id);
        }
        out
    };
    if parsed.len() > crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT {
        return Err(AppError::bad_request(format!(
            "单次定向目标 chat_ids 最多支持 {} 条",
            crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT
        )));
    }
    let mut seen = HashSet::new();
    let mut clean = Vec::with_capacity(parsed.len());
    for id in parsed {
        if id == 0 || id == i64::MIN {
            return Err(AppError::bad_request("定向目标 chat_ids 包含无效数字 ID"));
        }
        if seen.insert(id) {
            clean.push(id);
        }
    }
    if clean.is_empty() {
        return Err(AppError::bad_request(
            "定向目标 chat_ids 未解析到任何有效数字 Chat ID",
        ));
    }
    Ok(clean)
}

/// 校验 Bot 广播 / 同步接口的 `scope` 与可选 `tag_filter`：
/// - `scope` 仅允许空 / `all` / `private` / `groups`，防止拼写错误（如 `privte`）静默放宽为全量群发；
/// - `tag_filter` 若传入非空但剥离 `#` 与控制字符后为空（如 `"###"`），直接返回 HTTP 400，防止静默忽略筛选条件误群发全员。
pub(crate) fn validate_bot_broadcast_filters(
    raw_scope: &str,
    raw_tag_filter: Option<&str>,
) -> AppResult<(String, Option<String>)> {
    let scope = match raw_scope.trim().to_ascii_lowercase().as_str() {
        "" | "all" => "all".to_string(),
        "private" => "private".to_string(),
        "groups" => "groups".to_string(),
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的广播范围「{other}」（仅支持 all / private / groups）"
            )));
        }
    };
    let clean_tag = match raw_tag_filter {
        Some(raw) if !raw.trim().is_empty() => {
            let cleaned: String = raw
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect::<String>()
                .trim()
                .to_string();
            if cleaned.is_empty() {
                return Err(AppError::bad_request(
                    "分群标签筛选条件无效（请勿仅包含 # 或控制字符）",
                ));
            }
            Some(cleaned)
        }
        _ => None,
    };
    Ok((scope, clean_tag))
}

/// 校验单发/广播双模接口的 `mode` 字段（仅允许空 / `single` / `broadcast`，防止拼写错误静默走错分支）。
pub(crate) fn validate_bot_delivery_mode(raw_mode: &str) -> AppResult<&'static str> {
    match raw_mode.trim().to_ascii_lowercase().as_str() {
        "" | "single" => Ok("single"),
        "broadcast" => Ok("broadcast"),
        other => Err(AppError::bad_request(format!(
            "不支持的发送模式「{other}」（仅支持 single / broadcast）"
        ))),
    }
}

/// 校验 JSON 广播请求中可选的 `chat_ids` 白名单数组（与 `parse_multipart_bot_chat_ids` 保持完全一致）：
/// - `None` 或空数组 `[]` 表示不启用白名单筛选；
/// - 超过单 Bot 订阅者上限或包含 `0` / `i64::MIN` 时立即返回 HTTP 400，避免非法 ID 静默失配或大数组 DoS。
pub(crate) fn validate_optional_bot_chat_ids_filter(
    raw: Option<&[i64]>,
) -> AppResult<Option<Vec<i64>>> {
    let Some(ids) = raw else {
        return Ok(None);
    };
    if ids.is_empty() {
        return Ok(None);
    }
    if ids.len() > crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT {
        return Err(AppError::bad_request(format!(
            "单次定向目标 chat_ids 最多支持 {} 条",
            crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT
        )));
    }
    let mut seen = HashSet::with_capacity(ids.len());
    let mut clean = Vec::with_capacity(ids.len());
    for &id in ids {
        if id == 0 || id == i64::MIN {
            return Err(AppError::bad_request("定向目标 chat_ids 包含无效数字 ID"));
        }
        if seen.insert(id) {
            clean.push(id);
        }
    }
    Ok(Some(clean))
}

/// 校验 Bot 当前 Token 是否可用（快速拦截已标红 `"Token异常"` 或空 Token 的 Bot，避免继续发起注定 401 的上游请求）。
pub(crate) fn ensure_bot_token_usable(bot: &ManagedBotRecord) -> AppResult<()> {
    if bot.status == "Token异常" || bot.token.trim().is_empty() {
        return Err(AppError::bad_request(
            "该 Bot Token 当前处于异常/吊销状态，请先在配置中更换有效 Token 或点击「同步状态」验证恢复后再执行此操作",
        ));
    }
    Ok(())
}

/// 当返回 `AppError` 的 Bot API 上游调用命中 401/吊销错误时，自动触发熔断标记 `"Token异常"` 并停止轮询。
pub(crate) fn maybe_mark_bot_unauthorized_from_err(
    storage: &crate::storage::Storage,
    bot_id: &str,
    err: &AppError,
) {
    let err_s = err.to_string();
    if crate::telegram::bot_ops::classify_bot_sync_error_status(&err_s) == "Token异常" {
        mark_bot_token_unauthorized(storage, bot_id, &err_s);
    }
}

/// 统一处理 Bot 单发接口返回的 Telegram Bot API 错误：
/// - HTTP 401：原子标记 Bot 状态为 `"Token异常"`；
/// - HTTP 403：兼容 `chat_id#topic_id` 论坛格式解析目标 Chat ID 并标记该订阅者为已拉黑/失效。
pub(crate) fn handle_single_bot_send_error(
    storage: &crate::storage::Storage,
    bot_id: &str,
    chat_target: &str,
    err: BotApiError,
) -> AppError {
    if err.code == 401 {
        mark_bot_token_unauthorized(storage, bot_id, &err.description);
    } else if err.code == 403 {
        let (parsed_chat, _) = parse_bot_chat_target_and_thread(chat_target);
        if let Ok(cid) = parsed_chat.parse::<i64>() {
            let _ = storage.mark_bot_subscriber_blocked(bot_id, cid, true);
        }
    } else if let Some(new_cid) = err.migrate_to_chat_id {
        let (parsed_chat, _) = parse_bot_chat_target_and_thread(chat_target);
        if let Ok(old_cid) = parsed_chat.parse::<i64>() {
            let _ = storage.migrate_bot_subscriber_chat_id(bot_id, old_cid, new_cid);
        }
    }
    err.into_app_error()
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateBotReq {
    /// 可选：轮换新 Bot Token（留空保持原 Token 不变）
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub remark: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub auto_replies: Option<Vec<BotAutoReplyRule>>,
    #[serde(default)]
    pub ai_fallback_enabled: Option<bool>,
    #[serde(default)]
    pub ai_prompt: Option<String>,
    #[serde(default)]
    pub kb_categories: Option<Vec<String>>,
    #[serde(default)]
    pub auto_approve_join_requests: Option<bool>,
    #[serde(default)]
    pub join_request_welcome_text: Option<String>,
    #[serde(default)]
    pub join_request_welcome_photo_url: Option<String>,
    #[serde(default)]
    pub join_request_welcome_buttons: Option<Vec<Vec<BotInlineButton>>>,
    #[serde(default)]
    pub join_request_auto_crm: Option<bool>,
    #[serde(default)]
    pub group_welcome_enabled: Option<bool>,
    #[serde(default)]
    pub group_welcome_text: Option<String>,
    #[serde(default)]
    pub group_welcome_photo_url: Option<String>,
    #[serde(default)]
    pub group_welcome_buttons: Option<Vec<Vec<BotInlineButton>>>,
    #[serde(default)]
    pub group_welcome_auto_delete_mins: Option<u64>,
    #[serde(default)]
    pub group_delete_service_messages: Option<bool>,
    #[serde(default)]
    pub inline_articles: Option<Vec<BotInlineArticle>>,
    #[serde(default)]
    pub group_antispam_enabled: Option<bool>,
    #[serde(default)]
    pub group_antispam_block_links: Option<bool>,
    #[serde(default)]
    pub group_antispam_whitelist_domains: Option<Vec<String>>,
    #[serde(default)]
    pub group_antispam_block_forwards: Option<bool>,
    #[serde(default)]
    pub group_antispam_keywords: Option<Vec<String>>,
    #[serde(default)]
    pub group_antispam_action: Option<String>,
    #[serde(default)]
    pub group_antispam_warn_text: Option<String>,
    #[serde(default)]
    pub group_antispam_warn_auto_delete_mins: Option<u64>,
    #[serde(default)]
    pub group_antiflood_max_msgs: Option<u32>,
    #[serde(default)]
    pub group_captcha_enabled: Option<bool>,
    #[serde(default)]
    pub group_captcha_timeout_mins: Option<u64>,
    #[serde(default)]
    pub group_captcha_prompt: Option<String>,
    #[serde(default)]
    pub force_sub_enabled: Option<bool>,
    #[serde(default)]
    pub force_sub_chat_id: Option<String>,
    #[serde(default)]
    pub force_sub_invite_url: Option<String>,
    #[serde(default)]
    pub force_sub_prompt: Option<String>,
    #[serde(default)]
    pub stars_fulfillment_text: Option<String>,
    #[serde(default)]
    pub stars_fulfillment_buttons: Option<Vec<Vec<BotInlineButton>>>,
    #[serde(default)]
    pub stars_auto_crm: Option<bool>,
    #[serde(default)]
    pub admin_forward_chat_id: Option<String>,
    #[serde(default)]
    pub admin_forward_mode: Option<String>,
    #[serde(default)]
    pub persistent_keyboard: Option<Vec<Vec<String>>>,
    #[serde(default)]
    pub persistent_keyboard_placeholder: Option<String>,
    #[serde(default)]
    pub channel_auto_buttons_enabled: Option<bool>,
    #[serde(default)]
    pub channel_auto_buttons: Option<Vec<Vec<BotInlineButton>>>,
    #[serde(default)]
    pub channel_auto_react_emoji: Option<String>,
    #[serde(default)]
    pub duty_active_start: Option<String>,
    #[serde(default)]
    pub duty_active_end: Option<String>,
    #[serde(default)]
    pub off_hours_reply_text: Option<String>,
    #[serde(default)]
    pub off_hours_cooldown_mins: Option<u32>,
}

/// 更新 Bot 配置（备注、分组标签、Token 轮换、自动回复与内联菜单规则、AI + 知识库兜底设置）。
pub async fn update_bot_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<UpdateBotReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;

    let new_token_opt = match req.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => {
            validate_telegram_bot_token(t)?;
            if t != existing.token {
                let all = state.storage.list_managed_bots()?;
                if let Some(dup) =
                    find_duplicate_managed_bot(&all, t, None, Some(&existing.id))
                {
                    return Err(AppError::bad_request(format!(
                        "目标 Bot Token 或同 Bot 身份已被另一条托管记录 {} 使用",
                        dup.display_label()
                    )));
                }
                let settings = state.storage.get_settings()?;
                let snap = fetch_bot_full_snapshot(&settings, t).await?;
                let latest_all = state.storage.list_managed_bots()?;
                if let Some(dup) = find_duplicate_managed_bot(
                    &latest_all,
                    t,
                    Some(snap.bot_user_id),
                    Some(&existing.id),
                ) {
                    return Err(AppError::bad_request(format!(
                        "目标 Bot（ID {}）已被另一条托管记录 {} 使用",
                        snap.bot_user_id,
                        dup.display_label()
                    )));
                }
                validate_bot_token_rotation_identity(
                    existing.bot_user_id,
                    snap.bot_user_id,
                    &existing.username,
                    &snap.username,
                )?;
                Some((t.to_string(), snap))
            } else {
                None
            }
        }
        None => None,
    };

    let clean_tags = match req.tags.as_deref() {
        Some(t) => Some(normalize_and_validate_bot_tag_update(
            &state.storage,
            &principal,
            &existing.tags,
            t,
        )?),
        None => None,
    };
    let clean_rules = match req.auto_replies.as_deref() {
        Some(r) => Some(validate_bot_auto_replies(r)?),
        None => None,
    };
    let clean_jr_btns = match req.join_request_welcome_buttons.as_deref() {
        Some(b) => Some(validate_inline_buttons(b)?),
        None => None,
    };
    let clean_gw_btns = match req.group_welcome_buttons.as_deref() {
        Some(b) => Some(validate_inline_buttons(b)?),
        None => None,
    };
    let clean_stars_btns = match req.stars_fulfillment_buttons.as_deref() {
        Some(b) => Some(validate_inline_buttons(b)?),
        None => None,
    };
    let clean_ch_auto_btns = match req.channel_auto_buttons.as_deref() {
        Some(b) => Some(validate_inline_buttons(b)?),
        None => None,
    };
    let clean_duty_window = if req.duty_active_start.is_some() || req.duty_active_end.is_some() {
        let s_eff = req
            .duty_active_start
            .as_deref()
            .unwrap_or(&existing.duty_active_start);
        let e_eff = req
            .duty_active_end
            .as_deref()
            .unwrap_or(&existing.duty_active_end);
        Some(normalize_bot_duty_window(s_eff, e_eff)?)
    } else {
        None
    };
    if let Some(ref txt) = req.off_hours_reply_text {
        if txt.trim().encode_utf16().count() > 2048 {
            return Err(AppError::bad_request("非工作时段自动回复文案不能超过 2048 字符"));
        }
    }
    if let Some(ref txt) = req.stars_fulfillment_text {
        if txt.trim().encode_utf16().count() > 4096 {
            return Err(AppError::bad_request("Stars 自动发货文案不能超过 4096 字符"));
        }
    }
    let clean_inline_articles = match req.inline_articles.as_deref() {
        Some(a) => Some(validate_bot_inline_articles(a)?),
        None => None,
    };
    let (clean_as_action, clean_as_keywords, clean_as_warn) = validate_bot_antispam_config(
        req.group_antispam_action.as_deref(),
        req.group_antispam_keywords.as_deref(),
        req.group_antispam_warn_text.as_deref(),
    )?;
    if req
        .group_antispam_whitelist_domains
        .as_ref()
        .is_some_and(|w| w.len() > 200)
    {
        return Err(AppError::bad_request("防广告白名单域名最多提交 200 项"));
    }
    let has_force_sub_patch = req.force_sub_enabled.is_some()
        || req.force_sub_chat_id.is_some()
        || req.force_sub_invite_url.is_some()
        || req.force_sub_prompt.is_some();
    let clean_force_sub = if has_force_sub_patch {
        let next_en = req.force_sub_enabled.unwrap_or(existing.force_sub_enabled);
        let next_chat = req
            .force_sub_chat_id
            .as_deref()
            .unwrap_or(&existing.force_sub_chat_id);
        let next_url = req
            .force_sub_invite_url
            .as_deref()
            .unwrap_or(&existing.force_sub_invite_url);
        let next_prompt = req
            .force_sub_prompt
            .as_deref()
            .unwrap_or(&existing.force_sub_prompt);
        let (c_chat, c_url, c_prompt) =
            validate_bot_force_sub_config(next_en, next_chat, next_url, next_prompt)?;
        Some((next_en, c_chat, c_url, c_prompt))
    } else {
        None
    };
    if let Some(ref txt) = req.join_request_welcome_text {
        if txt.trim().encode_utf16().count() > 4096 {
            return Err(AppError::bad_request("入群申请私聊欢迎词不能超过 4096 字符"));
        }
    }
    if let Some(ref raw_url) = req.join_request_welcome_photo_url {
        let u = raw_url.trim();
        if !u.is_empty() {
            if !u.to_ascii_lowercase().starts_with("https://") {
                return Err(AppError::bad_request("入群申请欢迎配图必须为公网 https:// URL"));
            }
            crate::notify::validate_webhook_url(u)?;
        }
    }
    if req.join_request_welcome_text.is_some() || req.join_request_welcome_photo_url.is_some() {
        let eff_photo = req
            .join_request_welcome_photo_url
            .as_deref()
            .unwrap_or(&existing.join_request_welcome_photo_url)
            .trim();
        let eff_text = req
            .join_request_welcome_text
            .as_deref()
            .unwrap_or(&existing.join_request_welcome_text)
            .trim();
        if !eff_photo.is_empty() && eff_text.encode_utf16().count() > 1024 {
            return Err(AppError::bad_request(
                "入群申请图文欢迎卡的配文（Caption）不可超过 1024 字符",
            ));
        }
    }
    if let Some(ref txt) = req.group_welcome_text {
        if txt.trim().encode_utf16().count() > 4096 {
            return Err(AppError::bad_request("群新成员欢迎词不能超过 4096 字符"));
        }
    }
    if let Some(ref raw_url) = req.group_welcome_photo_url {
        let u = raw_url.trim();
        if !u.is_empty() {
            if !u.to_ascii_lowercase().starts_with("https://") {
                return Err(AppError::bad_request("群新成员欢迎配图必须为公网 https:// URL"));
            }
            crate::notify::validate_webhook_url(u)?;
        }
    }
    if req.group_welcome_text.is_some() || req.group_welcome_photo_url.is_some() {
        let eff_photo = req
            .group_welcome_photo_url
            .as_deref()
            .unwrap_or(&existing.group_welcome_photo_url)
            .trim();
        let eff_text = req
            .group_welcome_text
            .as_deref()
            .unwrap_or(&existing.group_welcome_text)
            .trim();
        if !eff_photo.is_empty() && eff_text.encode_utf16().count() > 1024 {
            return Err(AppError::bad_request(
                "群新成员图文欢迎卡的配文（Caption）不可超过 1024 字符",
            ));
        }
    }
    let has_admin_fwd_patch =
        req.admin_forward_mode.is_some() || req.admin_forward_chat_id.is_some();
    let clean_admin_fwd = if has_admin_fwd_patch {
        let mode_eff = req
            .admin_forward_mode
            .as_deref()
            .unwrap_or(&existing.admin_forward_mode);
        let cid_eff = req
            .admin_forward_chat_id
            .as_deref()
            .unwrap_or(&existing.admin_forward_chat_id);
        Some(normalize_admin_forward_config(mode_eff, cid_eff)?)
    } else {
        None
    };
    let clean_kb_cats = match req.kb_categories {
        Some(cats) => {
            if cats.len() > 200 {
                return Err(AppError::bad_request("知识库分类筛选最多提交 200 项"));
            }
            let raw_non_empty = !cats.is_empty();
            let mut seen_kb = HashSet::new();
            let mut out_kb = Vec::new();
            for raw_cat in cats {
                let c: String = raw_cat
                    .trim()
                    .trim_start_matches('#')
                    .trim()
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(32)
                    .collect::<String>()
                    .trim()
                    .to_string();
                if !c.is_empty() && seen_kb.insert(c.to_ascii_lowercase()) {
                    out_kb.push(c);
                    if out_kb.len() >= 30 {
                        break;
                    }
                }
            }
            if raw_non_empty && out_kb.is_empty() {
                return Err(AppError::bad_request(
                    "知识库分类筛选不能全部为空白、纯 # 或控制字符；如需匹配全部分类请传空数组 []",
                ));
            }
            Some(out_kb)
        }
        None => None,
    };

    let token_rotated = new_token_opt.is_some();
    let updated = state
        .storage
        .update_managed_bot_in_place(&existing.id, |b| {
            if let Some((tok, snap)) = new_token_opt {
                b.token = tok;
                let _ = crate::telegram::bot_ops::apply_bot_live_snapshot(b, snap);
            }
            if let Some(rm) = req.remark {
                b.remark = rm
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(120)
                    .collect::<String>()
                    .trim()
                    .to_string();
            }
            if let Some(t) = clean_tags {
                b.tags = t;
            }
            if let Some(rules) = clean_rules {
                b.auto_replies = rules;
            }
            if let Some(ai) = req.ai_fallback_enabled {
                b.ai_fallback_enabled = ai;
            }
            if let Some(prompt) = req.ai_prompt {
                b.ai_prompt = prompt
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .take(3000)
                    .collect();
            }
            if let Some(cats) = clean_kb_cats {
                b.kb_categories = cats;
            }
            if let Some(v) = req.auto_approve_join_requests {
                b.auto_approve_join_requests = v;
            }
            if let Some(v) = req.join_request_welcome_text {
                b.join_request_welcome_text = v
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect();
            }
            if let Some(v) = req.join_request_welcome_photo_url {
                b.join_request_welcome_photo_url = v.trim().to_string();
            }
            if let Some(v) = clean_jr_btns {
                b.join_request_welcome_buttons = v;
            }
            if let Some(v) = req.join_request_auto_crm {
                b.join_request_auto_crm = v;
            }
            if let Some(v) = req.group_welcome_enabled {
                b.group_welcome_enabled = v;
            }
            if let Some(v) = req.group_welcome_text {
                b.group_welcome_text = v
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect();
            }
            if let Some(v) = req.group_welcome_photo_url {
                b.group_welcome_photo_url = v.trim().to_string();
            }
            if let Some(v) = clean_gw_btns {
                b.group_welcome_buttons = v;
            }
            if let Some(v) = req.group_welcome_auto_delete_mins {
                b.group_welcome_auto_delete_mins = v.min(60);
            }
            if let Some(v) = req.group_delete_service_messages {
                b.group_delete_service_messages = v;
            }
            if let Some(v) = clean_inline_articles {
                b.inline_articles = v;
            }
            if let Some(v) = req.group_antispam_enabled {
                b.group_antispam_enabled = v;
            }
            if let Some(v) = req.group_antispam_block_links {
                b.group_antispam_block_links = v;
            }
            if let Some(ref raw_wl) = req.group_antispam_whitelist_domains {
                b.group_antispam_whitelist_domains = normalize_bot_antispam_whitelist(raw_wl);
            }
            if let Some(v) = req.group_antispam_block_forwards {
                b.group_antispam_block_forwards = v;
            }
            if let Some(v) = clean_as_keywords {
                b.group_antispam_keywords = v;
            }
            if let Some(v) = clean_as_action {
                b.group_antispam_action = v;
            }
            if let Some(v) = clean_as_warn {
                b.group_antispam_warn_text = v;
            }
            if let Some(v) = req.group_antispam_warn_auto_delete_mins {
                b.group_antispam_warn_auto_delete_mins = v.min(60);
            }
            if let Some(v) = req.group_antiflood_max_msgs {
                b.group_antiflood_max_msgs = if v == 0 { 0 } else { v.clamp(2, 30) };
            }
            if let Some(v) = req.group_captcha_enabled {
                b.group_captcha_enabled = v;
            }
            if let Some(v) = req.group_captcha_timeout_mins {
                b.group_captcha_timeout_mins = normalize_group_captcha_timeout_mins(v);
            }
            if let Some(ref p) = req.group_captcha_prompt {
                b.group_captcha_prompt = p
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .take(1024)
                    .collect();
            }
            if let Some((en, cid, url, pr)) = clean_force_sub {
                b.force_sub_enabled = en;
                b.force_sub_chat_id = cid;
                b.force_sub_invite_url = url;
                b.force_sub_prompt = pr;
            }
            if let Some(ref txt) = req.stars_fulfillment_text {
                b.stars_fulfillment_text = txt
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect();
            }
            if let Some(v) = clean_stars_btns {
                b.stars_fulfillment_buttons = v;
            }
            if let Some(v) = req.stars_auto_crm {
                b.stars_auto_crm = v;
            }
            if let Some((mode, cid)) = clean_admin_fwd {
                b.admin_forward_mode = mode;
                b.admin_forward_chat_id = cid;
            }
            if let Some(ref kb) = req.persistent_keyboard {
                b.persistent_keyboard = sanitize_bot_reply_keyboard(kb);
            }
            if let Some(ref ph) = req.persistent_keyboard_placeholder {
                b.persistent_keyboard_placeholder = ph
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect::<String>()
                    .trim()
                    .to_string();
            }
            if let Some(v) = req.channel_auto_buttons_enabled {
                b.channel_auto_buttons_enabled = v;
            }
            if let Some(v) = clean_ch_auto_btns {
                b.channel_auto_buttons = v;
            }
            if let Some(ref em) = req.channel_auto_react_emoji {
                b.channel_auto_react_emoji = normalize_bot_react_emoji(em);
            }
            if let Some((ds, de)) = clean_duty_window {
                b.duty_active_start = ds;
                b.duty_active_end = de;
            }
            if let Some(ref txt) = req.off_hours_reply_text {
                b.off_hours_reply_text = txt
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect();
            }
            if let Some(cd) = req.off_hours_cooldown_mins {
                b.off_hours_cooldown_mins = cd.min(1440);
            }
            b.updated_at = now_str();
        })?
        .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?;

    if token_rotated {
        if updated.polling_enabled && updated.webhook_url.is_empty() {
            BotRunnerManager::global().stop_bot(&updated.id);
            BotRunnerManager::global().start_bot(
                Arc::clone(&state.storage),
                updated.id.clone(),
                state.shutdown_cancel.clone(),
            );
        } else if !updated.webhook_url.is_empty() {
            BotRunnerManager::global().stop_bot(&updated.id);
        }
    }

    state.tasks.append_audit_log(
        "-",
        "更新 Bot 配置",
        "成功",
        &if token_rotated {
            format!("{}（含 Token 热轮换）", updated.display_label())
        } else {
            updated.display_label()
        },
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "bot": build_bot_view(&state, &updated),
    })))
}

/// 删除指定托管 Bot（先即时停止其后台长轮询协程，并级联清理其订阅者列表）。
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct BotDeleteCascadeSummary {
    pub cleaned_relay_presets: usize,
    pub cleaned_account_roles: usize,
    pub updated_schedules: usize,
    pub paused_schedules: usize,
}

/// 删除一个或多个托管 Bot 后级联清理悬空引用：
/// 1. 解绑引用已删 Bot 的频道搬运预设 `publish_bot_id`（保留 `publish_bot_targets` 与贴底按钮便于一键换绑新 Bot）；
/// 2. 从 `bot_broadcast` / `bot_sync` 定时计划的 `payload.bot_ids` / `bot_id` 剔除已删 Bot；
///    若剔除后 `bot_ids` 变空且未配置 `bot_tags` 动态标签，强制自动暂停该计划，严防 `bot_sync` 静默扩大为全矩阵扫描或每日无效报错。
pub(crate) fn cleanup_deleted_bot_references(
    storage: &crate::storage::Storage,
    deleted_ids: &HashSet<String>,
) -> AppResult<BotDeleteCascadeSummary> {
    if deleted_ids.is_empty() {
        return Ok(BotDeleteCascadeSummary::default());
    }
    let now = now_str();
    let mut summary = BotDeleteCascadeSummary::default();

    for mut preset in storage.list_relay_presets()? {
        if !preset.publish_bot_id.trim().is_empty()
            && deleted_ids.contains(preset.publish_bot_id.trim())
        {
            preset.publish_bot_id.clear();
            preset.updated_at = now.clone();
            storage.upsert_relay_preset(&preset)?;
            summary.cleaned_relay_presets += 1;
        }
    }

    for mut job in storage.list_scheduled_jobs()? {
        if !matches!(job.job_type.as_str(), "bot_broadcast" | "bot_sync") {
            continue;
        }
        let Some(obj) = job.payload.as_object_mut() else {
            continue;
        };
        let mut changed = false;
        let mut had_explicit_bot = false;
        let mut remaining_explicit_bots = 0usize;

        if let Some(arr) = obj.get_mut("bot_ids").and_then(|v| v.as_array_mut()) {
            let before = arr.len();
            if before > 0 {
                had_explicit_bot = true;
            }
            arr.retain(|v| {
                v.as_str()
                    .map(|s| !deleted_ids.contains(s.trim()))
                    .unwrap_or(true)
            });
            remaining_explicit_bots += arr.len();
            if arr.len() != before {
                changed = true;
            }
        }
        if let Some(single_id) = obj
            .get("bot_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
        {
            had_explicit_bot = true;
            if deleted_ids.contains(&single_id) {
                obj.insert("bot_id".to_string(), serde_json::Value::String(String::new()));
                changed = true;
            } else {
                remaining_explicit_bots += 1;
            }
        }
        if !changed {
            continue;
        }

        let has_bot_tags = obj
            .get("bot_tags")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .any(|v| v.as_str().map(|s| !s.trim().is_empty()).unwrap_or(false))
            })
            .unwrap_or(false);
        if had_explicit_bot && remaining_explicit_bots == 0 && !has_bot_tags && job.enabled {
            job.enabled = false;
            job.last_status = "关联 Bot 已删除，计划已自动暂停".to_string();
            summary.paused_schedules += 1;
        }
        job.updated_at = now.clone();
        storage.upsert_scheduled_job(&job)?;
        summary.updated_schedules += 1;
    }

    if let Ok(cleaned_roles) = storage.update_account_roles_batch(|roles| {
        let mut changed = 0usize;
        for role in roles.iter_mut() {
            if !role.collector_notify_bot_id.trim().is_empty()
                && deleted_ids.contains(role.collector_notify_bot_id.trim())
            {
                role.collector_notify_bot_id.clear();
                role.updated_at = now.clone();
                changed += 1;
            }
        }
        changed
    }) {
        summary.cleaned_account_roles = cleaned_roles;
    }

    Ok(summary)
}

pub async fn delete_bot_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    crate::api::accounts::ensure_can_delete_shared_tagged_resource(
        &state.storage,
        &principal,
        &existing.tags,
        &format!("托管 Bot {}", existing.display_label()),
    )?;
    BotRunnerManager::global().purge_bot_runtime_state(&existing.id);
    crate::scheduler::prune_pending_bot_auto_deletes_for_bot(&state.storage, &existing.id);
    let removed = state.storage.delete_managed_bot(&existing.id)?;
    let cascade = if removed {
        let deleted_set = HashSet::from([existing.id.clone()]);
        cleanup_deleted_bot_references(&state.storage, &deleted_set).unwrap_or_default()
    } else {
        BotDeleteCascadeSummary::default()
    };
    let mut extras = Vec::new();
    if cascade.cleaned_relay_presets > 0 {
        extras.push(format!("解绑 {} 条搬运预设", cascade.cleaned_relay_presets));
    }
    if cascade.cleaned_account_roles > 0 {
        extras.push(format!("解绑 {} 条角色同步 Bot", cascade.cleaned_account_roles));
    }
    if cascade.paused_schedules > 0 {
        extras.push(format!("自动暂停 {} 条无目标 Bot 计划", cascade.paused_schedules));
    } else if cascade.updated_schedules > 0 {
        extras.push(format!("精简 {} 条 Bot 定时计划", cascade.updated_schedules));
    }
    let detail = if extras.is_empty() {
        existing.display_label()
    } else {
        format!("{}（{}）", existing.display_label(), extras.join("，"))
    };
    state.tasks.append_audit_log(
        "-",
        "删除 Telegram Bot",
        "成功",
        &detail,
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "id": existing.id,
        "cleaned_relay_presets": cascade.cleaned_relay_presets,
        "cleaned_account_roles": cascade.cleaned_account_roles,
        "updated_schedules": cascade.updated_schedules,
        "paused_schedules": cascade.paused_schedules,
    })))
}

/// 在线刷新单个 Bot 的 `getMe` / `getWebhookInfo` / `getMyCommands` / 简介与说明。
pub async fn sync_bot_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let settings = state.storage.get_settings()?;
    match fetch_bot_full_snapshot(&settings, &existing.token).await {
        Ok(snap) => {
            let mut stopped_polling = false;
            let updated = state
                .storage
                .update_managed_bot_in_place(&existing.id, |b| {
                    stopped_polling = crate::telegram::bot_ops::apply_bot_live_snapshot(b, snap);
                })?
                .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?;
            if stopped_polling {
                BotRunnerManager::global().stop_bot(&updated.id);
            }
            Ok(Json(json!({
                "ok": true,
                "bot": build_bot_view(&state, &updated),
            })))
        }
        Err(e) => {
            let err_text = e.to_string();
            let err_status = crate::telegram::bot_ops::classify_bot_sync_error_status(&err_text);
            if err_status == "Token异常" {
                mark_bot_token_unauthorized(&state.storage, &existing.id, &err_text);
            } else {
                let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
                    b.status = err_status.to_string();
                    b.last_error = err_text.clone();
                    b.updated_at = now_str();
                });
            }
            Err(e)
        }
    }
}

/// 批量在线体检并刷新全部授权 Bot 的运行态与 Webhook 状态。
pub async fn sync_all_bots_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let settings = state.storage.get_settings()?;
    let bots: Vec<ManagedBotRecord> = state
        .storage
        .list_managed_bots()?
        .into_iter()
        .filter(|b| principal_allows_bot(&principal, b))
        .collect();
    let mut ok_count = 0usize;
    let mut fail_count = 0usize;
    for b in bots {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        match fetch_bot_full_snapshot(&settings, &b.token).await {
            Ok(snap) => {
                ok_count += 1;
                let mut stopped_polling = false;
                let _ = state.storage.update_managed_bot_in_place(&b.id, |x| {
                    stopped_polling = crate::telegram::bot_ops::apply_bot_live_snapshot(x, snap);
                });
                if stopped_polling {
                    BotRunnerManager::global().stop_bot(&b.id);
                }
            }
            Err(e) => {
                fail_count += 1;
                let msg = e.to_string();
                let err_status = crate::telegram::bot_ops::classify_bot_sync_error_status(&msg);
                if err_status == "Token异常" {
                    mark_bot_token_unauthorized(&state.storage, &b.id, &msg);
                } else {
                    let _ = state.storage.update_managed_bot_in_place(&b.id, |x| {
                        x.status = err_status.to_string();
                        x.last_error = msg;
                        x.updated_at = now_str();
                    });
                }
            }
        }
    }
    state.tasks.append_audit_log(
        "-",
        "批量检测 Bot 状态",
        "成功",
        &format!("正常 {ok_count} / 异常 {fail_count}"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "ok_count": ok_count,
        "fail_count": fail_count,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotProfileQuery {
    #[serde(default)]
    pub language_code: Option<String>,
}

/// 在线读取指定语言版本的 Bot 名称、简介与启动欢迎说明（`GET /api/bots/{id}/profile?language_code=en`）。
pub async fn get_bot_profile_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Query(query): Query<BotProfileQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let lang = normalize_bot_language_code(query.language_code.as_deref())?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let (name, short_description, description) =
        fetch_bot_profile_on_tg(&settings, &existing.token, &lang)
            .await
            .map_err(|e| {
                maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
                e
            })?;
    if lang.is_empty() {
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            if !name.is_empty() {
                b.name = name.clone();
            }
            b.short_description = short_description.clone();
            b.description = description.clone();
            b.updated_at = now_str();
        });
    }
    Ok(Json(json!({
        "ok": true,
        "language_code": lang,
        "name": name,
        "short_description": short_description,
        "description": description,
    })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateBotProfileReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub short_description: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// 可选：2 位小写 ISO 639-1 语言代码（如 `en` / `ru` / `zh`），留空表示全局默认资料
    #[serde(default)]
    pub language_code: Option<String>,
}

/// 在线更新 Bot 名称、简介（About）与启动欢迎说明（Description），即时同步至 Telegram（支持多语言本地化版本）。
pub async fn update_bot_profile_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<UpdateBotProfileReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let lang = normalize_bot_language_code(req.language_code.as_deref())?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let updated_fields = update_bot_profile_on_tg(
        &settings,
        &existing.token,
        req.name.as_deref(),
        req.short_description.as_deref(),
        req.description.as_deref(),
        &lang,
    )
    .await
    .map_err(|e| {
        maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
        e
    })?;
    let updated = if lang.is_empty() {
        state
            .storage
            .update_managed_bot_in_place(&existing.id, |b| {
                if let Some(ref n) = req.name {
                    b.name = n.trim().to_string();
                }
                if let Some(ref sd) = req.short_description {
                    b.short_description = sd.trim().to_string();
                }
                if let Some(ref d) = req.description {
                    b.description = d.trim().to_string();
                }
                b.updated_at = now_str();
            })?
            .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?
    } else {
        existing.clone()
    };
    let summary = updated_fields.join("、");
    let lang_badge = if lang.is_empty() {
        "全局默认".to_string()
    } else {
        format!("语言:{lang}")
    };
    state.tasks.append_audit_log(
        "-",
        "修改 Bot 在线资料",
        "成功",
        &format!("{} · [{lang_badge}] {summary}", updated.display_label()),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "language_code": lang,
        "updated": updated_fields,
        "bot": build_bot_view(&state, &updated),
        "message": format!("已同步更新 Bot [{lang_badge}] {summary}"),
    })))
}

#[derive(Debug, Deserialize)]
pub struct BotCommandsQuery {
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub language_code: Option<String>,
}

/// 在线读取 Bot 指定作用域与语言版本下的斜杠命令菜单（`GET /api/bots/{id}/commands?scope=...&language_code=...`）。
pub async fn get_bot_commands_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Query(query): Query<BotCommandsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let scope = normalize_bot_command_scope(query.scope.as_deref())?;
    let lang = normalize_bot_language_code(query.language_code.as_deref())?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let commands = fetch_bot_commands_on_tg(&settings, &existing.token, scope, &lang)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    if scope == "default" && lang.is_empty() {
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.commands = commands.clone();
            b.updated_at = now_str();
        });
    }
    Ok(Json(json!({
        "ok": true,
        "scope": scope,
        "language_code": lang,
        "commands": commands,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SetBotCommandsReq {
    #[serde(default)]
    pub commands: Vec<BotCommandItem>,
    /// 可选作用域：`"default"` | `"all_private_chats"` | `"all_group_chats"` | `"all_chat_administrators"`
    #[serde(default)]
    pub scope: Option<String>,
    /// 可选语言版本（ISO 639-1 两位小写，如 `zh` / `en` / `ru`）
    #[serde(default)]
    pub language_code: Option<String>,
}

/// 在线同步或清空 Bot 斜杠命令菜单（`setMyCommands` / `deleteMyCommands`，支持按作用域与多语言独立配置）。
pub async fn set_bot_commands_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<SetBotCommandsReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let scope = normalize_bot_command_scope(req.scope.as_deref())?;
    let lang = normalize_bot_language_code(req.language_code.as_deref())?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let synced = sync_bot_commands_with_scope_on_tg(
        &settings,
        &existing.token,
        &req.commands,
        scope,
        &lang,
    )
    .await
    .map_err(|e| {
        maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
        e
    })?;
    let count = synced.len();
    let updated = if scope == "default" && lang.is_empty() {
        state
            .storage
            .update_managed_bot_in_place(&existing.id, |b| {
                b.commands = synced.clone();
                b.updated_at = now_str();
            })?
            .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?
    } else {
        existing.clone()
    };
    let scope_label = match scope {
        "all_private_chats" => "仅私聊",
        "all_group_chats" => "仅群聊",
        "all_chat_administrators" => "仅群管理员",
        _ => "默认全局",
    };
    let lang_suffix = if lang.is_empty() {
        String::new()
    } else {
        format!(" / 语言:{lang}")
    };
    state.tasks.append_audit_log(
        "-",
        "同步 Bot 命令菜单",
        "成功",
        &format!(
            "{} · 作用域[{scope_label}{lang_suffix}] · 共 {count} 条命令",
            updated.display_label()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "scope": scope,
        "language_code": lang,
        "count": count,
        "commands": synced,
        "bot": build_bot_view(&state, &updated),
        "message": if count == 0 {
            format!("已清空 Bot [{scope_label}{lang_suffix}] 斜杠命令菜单")
        } else {
            format!("已同步 {count} 条 [{scope_label}{lang_suffix}] 斜杠命令至 Telegram")
        },
    })))
}

#[derive(Debug, Deserialize)]
pub struct SetBotWebhookReq {
    pub url: String,
    #[serde(default)]
    pub secret_token: Option<String>,
    #[serde(default)]
    pub max_connections: Option<u32>,
    #[serde(default)]
    pub drop_pending_updates: bool,
}

/// 为 Bot 绑定外部 HTTPS Webhook（绑定时自动暂停内置长轮询避免 409 冲突）。
pub async fn set_bot_webhook_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<SetBotWebhookReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    // 待 Telegram 侧 setWebhook 真正成功后再停止本地长轮询并更新持久化状态，避免 setWebhook 失败导致原轮询被提前杀死
    set_bot_webhook_on_tg(
        &settings,
        &existing.token,
        &req.url,
        req.secret_token.as_deref(),
        req.max_connections,
        req.drop_pending_updates,
    )
    .await
    .map_err(|e| {
        maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
        e
    })?;
    BotRunnerManager::global().stop_bot(&existing.id);
    let clean_url = req.url.trim().to_string();
    let clean_secret = req
        .secret_token
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let updated = state
        .storage
        .update_managed_bot_in_place(&existing.id, |b| {
            b.webhook_url = clean_url.clone();
            b.webhook_secret = clean_secret.clone();
            b.webhook_last_error.clear();
            b.polling_enabled = false;
            b.status = "正常".to_string();
            b.last_error.clear();
            b.updated_at = now_str();
        })?
        .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?;
    state.tasks.append_audit_log(
        "-",
        "设置 Bot Webhook",
        "成功",
        &format!("{} -> {clean_url}", updated.display_label()),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "bot": build_bot_view(&state, &updated),
        "message": "已绑定 HTTPS Webhook 并自动停止内置长轮询",
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct DeleteWebhookQuery {
    #[serde(default)]
    pub drop_pending_updates: bool,
}

/// 清除 Bot 已绑定的 Webhook。
pub async fn delete_bot_webhook_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Query(q): Query<DeleteWebhookQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let settings = state.storage.get_settings()?;
    delete_bot_webhook_on_tg(&settings, &existing.token, q.drop_pending_updates)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    let updated = state
        .storage
        .update_managed_bot_in_place(&existing.id, |b| {
            b.webhook_url.clear();
            b.webhook_secret.clear();
            b.webhook_pending_count = 0;
            b.webhook_last_error.clear();
            b.last_error.clear();
            b.updated_at = now_str();
        })?
        .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?;
    state.tasks.append_audit_log(
        "-",
        "清除 Bot Webhook",
        "成功",
        &updated.display_label(),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "bot": build_bot_view(&state, &updated),
        "message": "已清除 Webhook，现在可随时开启内置 7×24 长轮询托管",
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct TestBotWebhookReq {
    /// 可选：临时指定待探测的 HTTPS Webhook URL；留空则使用该 Bot 已保存的 `webhook_url`
    #[serde(default)]
    pub url: Option<String>,
    /// 可选：临时指定待探测的 Secret Token；留空则自动复用该 Bot 已保存的 `webhook_secret`
    #[serde(default)]
    pub secret_token: Option<String>,
}

/// 在线探测 Bot HTTPS Webhook 连通性、延迟、3xx 拦截与 `X-Telegram-Bot-Api-Secret-Token` 验签（`POST /api/bots/{id}/webhook/test`）。
pub async fn test_bot_webhook_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<TestBotWebhookReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let target_url = req
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(existing.webhook_url.trim());
    let target_secret = req
        .secret_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let saved = existing.webhook_secret.trim();
            if saved.is_empty() { None } else { Some(saved) }
        });
    let probe = test_bot_webhook_endpoint(target_url, target_secret).await?;
    state.tasks.append_audit_log(
        "-",
        "自测 Bot Webhook",
        if probe.reachable { "成功" } else { "失败" },
        &format!(
            "{} · HTTP {} ({}ms)",
            existing.display_label(),
            probe.status_code,
            probe.latency_ms
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": probe.reachable,
        "probe": probe,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ToggleBotPollingReq {
    pub enabled: bool,
    /// 若该 Bot 当前已挂有 Webhook，传 `true` 时先自动执行 `deleteWebhook` 再启动长轮询。
    #[serde(default)]
    pub drop_webhook: bool,
}

/// 一键开启或停止指定 Bot 的内置 7×24 长轮询自动回复与订阅者收集引擎。
pub async fn toggle_bot_polling_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<ToggleBotPollingReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    if req.enabled && (existing.status == "Token异常" || existing.token.trim().is_empty()) {
        return Err(AppError::bad_request(
            "该 Bot Token 当前处于异常/吊销状态，请先在配置中更换有效 Token 或点击「同步状态」验证恢复后再开启长轮询",
        ));
    }
    if req.enabled && !existing.webhook_url.is_empty() {
        if req.drop_webhook {
            let settings = state.storage.get_settings()?;
            delete_bot_webhook_on_tg(&settings, &existing.token, false)
                .await
                .map_err(|e| {
                    maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
                    e
                })?;
        } else {
            return Err(AppError::bad_request(
                "该 Bot 当前已配置 Webhook，请勾选「先自动清除 Webhook」或先手动删除 Webhook 再启用长轮询",
            ));
        }
    }

    let updated = state
        .storage
        .update_managed_bot_in_place(&existing.id, |b| {
            b.polling_enabled = req.enabled;
            if req.enabled && req.drop_webhook {
                b.webhook_url.clear();
                b.webhook_secret.clear();
                b.webhook_pending_count = 0;
                b.webhook_last_error.clear();
            }
            b.last_error.clear();
            b.updated_at = now_str();
        })?
        .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?;

    if req.enabled {
        BotRunnerManager::global().start_bot(
            Arc::clone(&state.storage),
            updated.id.clone(),
            state.shutdown_cancel.clone(),
        );
    } else {
        BotRunnerManager::global().stop_bot(&updated.id);
    }
    state.tasks.append_audit_log(
        "-",
        if req.enabled {
            "开启 Bot 长轮询托管"
        } else {
            "停止 Bot 长轮询托管"
        },
        "成功",
        &updated.display_label(),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "bot": build_bot_view(&state, &updated),
        "message": if req.enabled {
            "已启动 7×24 内置长轮询托管引擎"
        } else {
            "已停止长轮询托管"
        },
    })))
}

#[derive(Debug, Deserialize)]
pub struct BotSendMessageReq {
    /// 目标 Chat ID（数字）或公开 `@channelusername`
    pub chat_id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub parse_mode: String,
    #[serde(default)]
    pub photo_url: Option<String>,
    #[serde(default)]
    pub inline_buttons: Vec<Vec<BotInlineButton>>,
    /// 底部常驻键盘控制：`"none"`（默认）| `"persistent"`（附带 Bot 常驻快捷菜单）| `"remove"`（移除用户旧底部键盘）
    #[serde(default)]
    pub keyboard_mode: String,
    #[serde(default)]
    pub disable_web_page_preview: bool,
    #[serde(default)]
    pub disable_notification: bool,
    #[serde(default)]
    pub protect_content: bool,
    #[serde(default)]
    pub pin_after_send: bool,
    /// 可选：发后定时自动撤回（分钟，1–1440；持久化队列跨容器重启生效）
    #[serde(default)]
    pub auto_delete_after_mins: Option<u64>,
    /// 可选：引用回复原消息 ID（通过 Telegram Bot API `reply_parameters` 发送，原消息若已被删自动降级正常发出）
    #[serde(default)]
    pub reply_to_message_id: Option<i64>,
    /// 可选：当发送配图（`photo_url`）时为图片启用剧透模糊遮罩（`has_spoiler`）
    #[serde(default)]
    pub has_spoiler: bool,
    /// 可选：Telegram Bot API 7.4+ 私聊全屏动效 ID（仅对私聊生效，群/频道自动忽略）
    #[serde(default)]
    pub message_effect_id: Option<String>,
    /// 可选：Telegram Business 商业号托管连接 ID（Bot API 7.2+，非空时通过该商业号私人会话回复客户）
    #[serde(default)]
    pub business_connection_id: Option<String>,
}

/// 通过指定 Bot 向单个用户、群组或频道实时发送富文本/配图及内联键盘按钮消息（支持防转发保护、商业号代回与发后自动置顶）。
pub async fn send_bot_message_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotSendMessageReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    validate_bot_text_and_photo_url(
        &req.text,
        req.photo_url.as_deref(),
        "请输入消息内容或填写配图 URL",
    )?;
    let bcid_opt = req
        .business_connection_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let clean_buttons = validate_inline_buttons(&req.inline_buttons)?;
    let eff_kb_mode = if bcid_opt.is_some() {
        "none"
    } else {
        req.keyboard_mode.as_str()
    };
    let reply_markup = resolve_send_bot_reply_markup(
        &clean_buttons,
        eff_kb_mode,
        &existing.persistent_keyboard,
        &existing.persistent_keyboard_placeholder,
    )?;
    let (parsed_chat_target, parsed_thread_id) = parse_bot_chat_target_and_thread(&req.chat_id);
    let reply_to_mid = req.reply_to_message_id.filter(|&id| id > 0);
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let msg_id = send_bot_message_ext(
        &settings,
        &existing.token,
        &req.chat_id,
        &req.text,
        &req.parse_mode,
        req.photo_url.as_deref(),
        reply_markup,
        req.disable_web_page_preview,
        req.disable_notification,
        req.protect_content,
        reply_to_mid,
        req.has_spoiler,
        req.message_effect_id.as_deref(),
        bcid_opt,
    )
    .await
    .map_err(|err| handle_single_bot_send_error(&state.storage, &existing.id, &req.chat_id, err))?;
    let pinned = if req.pin_after_send && msg_id > 0 {
        pin_bot_chat_message(&settings, &existing.token, &req.chat_id, msg_id)
            .await
            .is_ok()
    } else {
        false
    };
    let auto_del_mins = req.auto_delete_after_mins.unwrap_or(0).min(1440);
    if auto_del_mins > 0 && msg_id > 0 {
        crate::scheduler::enqueue_pending_bot_auto_delete(
            &state.storage,
            crate::scheduler::PendingBotAutoDelete {
                bot_id: existing.id.clone(),
                chat_target: req.chat_id.trim().to_string(),
                message_id: msg_id,
                delete_at_ts: chrono::Utc::now().timestamp() + (auto_del_mins as i64) * 60,
                retry_count: 0,
            },
        );
    }

    let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
        b.total_sent = b.total_sent.saturating_add(1);
        b.updated_at = now_str();
    });
    let mut manual_note = if bcid_opt.is_some() {
        format!("商业号代回 (msg #{msg_id})")
    } else {
        format!("手动推送 (msg #{msg_id})")
    };
    if let Some(rmid) = reply_to_mid {
        manual_note.push_str(&format!(" · 引用 #{rmid}"));
    }
    BotRunnerManager::global().record_event(BotActivityEvent {
        id: uuid::Uuid::new_v4().to_string(),
        bot_id: existing.id.clone(),
        direction: "out".to_string(),
        kind: "manual".to_string(),
        chat_id: parsed_chat_target.parse::<i64>().unwrap_or(0),
        message_id: msg_id,
        thread_id: parsed_thread_id.unwrap_or(0),
        group_chat_id: 0,
        sender_user_id: 0,
        business_connection_id: bcid_opt.unwrap_or("").to_string(),
        chat_type: "manual".to_string(),
        sender_name: req.chat_id.trim().to_string(),
        username: String::new(),
        text: req.text.chars().take(400).collect(),
        note: manual_note,
        created_at: now_str(),
    });
    state.tasks.append_audit_log(
        "-",
        "Bot 单发推送",
        "成功",
        &format!("{} -> {} (msg #{msg_id})", existing.display_label(), req.chat_id.trim()),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "message_id": msg_id,
        "pinned": pinned,
        "auto_delete_after_mins": auto_del_mins,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotBroadcastReq {
    /// `"all"` | `"private"` | `"groups"`
    #[serde(default)]
    pub scope: String,
    /// 可选：按 Deep-Link 首触渠道参数精准筛选（`"__direct__"` 仅推自然无深链用户）
    #[serde(default)]
    pub campaign_filter: Option<String>,
    /// 可选：按订阅者分群业务标签精准筛选（如 `VIP询盘` / `Stars付费`）
    #[serde(default)]
    pub tag_filter: Option<String>,
    /// 可选：显式指定定向广播的 Chat ID 白名单
    #[serde(default)]
    pub chat_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub parse_mode: String,
    #[serde(default)]
    pub photo_url: Option<String>,
    #[serde(default)]
    pub inline_buttons: Vec<Vec<BotInlineButton>>,
    /// 底部常驻键盘控制：`"none"`（默认）| `"persistent"`（群发刷新底部菜单）| `"remove"`（批量清理旧键盘）
    #[serde(default)]
    pub keyboard_mode: String,
    #[serde(default)]
    pub disable_web_page_preview: bool,
    #[serde(default)]
    pub disable_notification: bool,
    #[serde(default)]
    pub protect_content: bool,
    #[serde(default)]
    pub pin_after_send: bool,
    /// 可选：发后定时自动撤回（分钟，1–1440；持久化队列跨容器重启生效）
    #[serde(default)]
    pub auto_delete_after_mins: Option<u64>,
    /// 单条发送间隔（毫秒，默认 80ms，限制 50..=5000ms 防触发 Bot API 30 msg/s 上限）
    #[serde(default)]
    pub delay_ms: Option<u64>,
    /// 可选：当广播携带配图（`photo_url`）时为图片启用剧透模糊遮罩（`has_spoiler`）
    #[serde(default)]
    pub has_spoiler: bool,
    /// 可选：Telegram Bot API 7.4+ 私聊全屏动效 ID（群组/频道目标自动忽略）
    #[serde(default)]
    pub message_effect_id: Option<String>,
}

/// 一键向指定 Bot 已收录的活跃订阅者/群组/频道批量广播富文本与内联按钮消息（自动跳过并标红 403 拉黑用户）。
pub async fn broadcast_bot_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotBroadcastReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    validate_bot_text_and_photo_url(
        &req.text,
        req.photo_url.as_deref(),
        "请输入广播文案或填写配图 URL",
    )?;
    let clean_buttons = validate_inline_buttons(&req.inline_buttons)?;
    let broadcast_reply_markup = resolve_send_bot_reply_markup(
        &clean_buttons,
        &req.keyboard_mode,
        &existing.persistent_keyboard,
        &existing.persistent_keyboard_placeholder,
    )?;
    let kb_mode_norm = req.keyboard_mode.trim().to_ascii_lowercase();
    let (scope, clean_tag_filter) =
        validate_bot_broadcast_filters(&req.scope, req.tag_filter.as_deref())?;
    let clean_chat_ids = validate_optional_bot_chat_ids_filter(req.chat_ids.as_deref())?;
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        req.campaign_filter.as_deref(),
        clean_tag_filter.as_deref(),
        clean_chat_ids.as_deref(),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前筛选范围下没有活跃可发送的订阅者或关联群组（可先开启长轮询收集用户或手动添加目标群/频道）",
        ));
    }
    ensure_bot_token_usable(&existing)?;

    let settings = state.storage.get_settings()?;
    let delay = Duration::from_millis(req.delay_ms.unwrap_or(80).clamp(50, 5000));
    let total = targets.len();
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
    let mut failed_chat_ids: Vec<i64> = Vec::new();
    let mut sample_errors: Vec<String> = Vec::new();

    for (idx, sub) in targets.into_iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        if idx > 0 {
            tokio::select! {
                biased;
                _ = state.shutdown_cancel.cancelled() => break,
                _ = tokio::time::sleep(delay) => {}
            }
        }
        let rendered = crate::telegram::bot_ops::render_bot_reply_template_with_context_for_mode(
            &req.text,
            &sub.title,
            &sub.username,
            sub.chat_id,
            &existing.name,
            &sub.start_param,
            "",
            &req.parse_mode,
        );
        let per_target_markup = if sub.chat_type == "channel"
            && (kb_mode_norm == "persistent" || kb_mode_norm == "remove")
        {
            None
        } else if kb_mode_norm != "persistent" && kb_mode_norm != "remove" && !clean_buttons.is_empty() {
            let rendered_btns = crate::telegram::bot_ops::render_bot_rule_inline_buttons(
                &clean_buttons,
                &sub.title,
                &sub.username,
                sub.chat_id,
                &existing.name,
                &sub.start_param,
                "",
            );
            crate::telegram::bot_ops::build_inline_keyboard_markup(&rendered_btns)
        } else {
            broadcast_reply_markup.clone()
        };
        let Some((send_res, effective_chat_id)) = send_bot_to_subscriber_resilient(
            &state.shutdown_cancel,
            &state.storage,
            &existing.id,
            sub.chat_id,
            |target_str| {
                let settings_c = settings.clone();
                let token_c = existing.token.clone();
                let rendered_c = rendered.clone();
                let parse_mode_c = req.parse_mode.clone();
                let photo_c = req.photo_url.clone();
                let markup_c = per_target_markup.clone();
                let effect_c = req.message_effect_id.clone();
                let disable_preview = req.disable_web_page_preview;
                let disable_notify = req.disable_notification;
                let protect = req.protect_content;
                let spoiler = req.has_spoiler;
                async move {
                    send_bot_message_full_with_effect(
                        &settings_c,
                        &token_c,
                        &target_str,
                        &rendered_c,
                        &parse_mode_c,
                        photo_c.as_deref(),
                        markup_c,
                        disable_preview,
                        disable_notify,
                        protect,
                        None,
                        spoiler,
                        effect_c.as_deref(),
                    )
                    .await
                }
            },
        )
        .await
        else {
            break;
        };
        let target_chat_str = effective_chat_id.to_string();
        match send_res {
            Ok(mid) => {
                sent += 1;
                let auto_del_mins = req.auto_delete_after_mins.unwrap_or(0).min(1440);
                if auto_del_mins > 0 && mid > 0 {
                    crate::scheduler::enqueue_pending_bot_auto_delete(
                        &state.storage,
                        crate::scheduler::PendingBotAutoDelete {
                            bot_id: existing.id.clone(),
                            chat_target: target_chat_str.clone(),
                            message_id: mid,
                            delete_at_ts: chrono::Utc::now().timestamp()
                                + (auto_del_mins as i64) * 60,
                            retry_count: 0,
                        },
                    );
                }
                if req.pin_after_send && sub.chat_type != "private" && mid > 0 {
                    let _ = pin_bot_chat_message(
                        &settings,
                        &existing.token,
                        &target_chat_str,
                        mid,
                    )
                    .await;
                }
            }
            Err(err) => {
                failed += 1;
                push_retryable_failed_chat(&mut failed_chat_ids, err.code, effective_chat_id);
                if err.code == 401 {
                    mark_bot_token_unauthorized(&state.storage, &existing.id, &err.description);
                    if sample_errors.len() < 10 {
                        sample_errors.push(format!("Bot Token 已失效 (401)，已中止剩余广播: {}", err.description));
                    }
                    break;
                } else if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, effective_chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    if !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_secs(wait)).await
                    {
                        break;
                    }
                }
                if sample_errors.len() < 10 {
                    sample_errors.push(format!("{} ({}): {}", sub.title, effective_chat_id, err.description));
                }
            }
        }
    }

    if sent > 0 {
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(sent as u64);
            b.updated_at = now_str();
        });
    }
    state.tasks.append_audit_log(
        "-",
        "Bot 订阅者批量广播",
        if sent > 0 { "成功" } else { "失败" },
        &format!(
            "{} · 目标 {total} / 成功 {sent} / 失败 {failed}（新标拉黑 {blocked_newly}）",
            existing.display_label()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "total": total,
        "sent": sent,
        "failed": failed,
        "blocked_newly": blocked_newly,
        "failed_chat_ids": failed_chat_ids,
        "errors": sample_errors,
    })))
}

/// 列出指定 Bot 已收集或手动登记的全部私聊订阅者、群组与频道（附带 Deep-Link 渠道归因统计）。
pub async fn list_bot_subscribers_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let subscribers = state.storage.list_bot_subscribers(&existing.id)?;
    let active = subscribers.iter().filter(|s| !s.blocked).count();
    let campaigns = compute_bot_campaign_stats(&subscribers);
    Ok(Json(json!({
        "total": subscribers.len(),
        "active": active,
        "subscribers": subscribers,
        "campaigns": campaigns,
    })))
}

#[derive(Debug, Deserialize)]
pub struct AddBotSubscriberReq {
    /// Chat ID（如 `-1001234567890` / `12345678`）或公开 `@channelusername`
    pub chat_id: String,
}

/// 通过 Bot API `getChat` 验证并登记一个已知的群组、频道或用户到 Bot 推送目标列表。
pub async fn add_bot_subscriber_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<AddBotSubscriberReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let sub = fetch_bot_chat_info(&settings, &existing.token, &existing.id, &req.chat_id)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    state.storage.upsert_bot_subscriber(sub.clone())?;
    state.tasks.append_audit_log(
        "-",
        "登记 Bot 推送目标",
        "成功",
        &format!("{} -> {} ({})", existing.display_label(), sub.title, sub.chat_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "subscriber": sub,
    })))
}

/// 从 Bot 订阅者/推送目标目录移除指定 Chat ID。
pub async fn delete_bot_subscriber_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((bot_id, chat_id)): Path<(String, i64)>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    if chat_id == 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request("无效的 Chat ID"));
    }
    let removed = state.storage.delete_bot_subscriber(&existing.id, chat_id)?;
    if removed {
        state.tasks.append_audit_log(
            "-",
            "移除 Bot 订阅者",
            "成功",
            &format!("{} -> chat_id {chat_id}", existing.display_label()),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "removed": removed,
        "chat_id": chat_id,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct PruneBlockedBotSubscribersReq {
    /// 清理范围：`"all"`（默认）| `"private"`（仅私聊 403 拉黑用户）| `"groups"`（仅已被移出的群组/频道）
    #[serde(default)]
    pub scope: Option<String>,
}

/// 校验并归一化一键清理 Bot 失效/拉黑订阅者的范围参数。
pub fn normalize_prune_blocked_scope(raw: Option<&str>) -> AppResult<&'static str> {
    match raw.map(str::trim).unwrap_or("").to_ascii_lowercase().as_str() {
        "" | "all" => Ok("all"),
        "private" => Ok("private"),
        "groups" => Ok("groups"),
        other => Err(AppError::bad_request(format!(
            "不支持的清理范围 '{other}'（仅支持 all / private / groups）"
        ))),
    }
}

/// 批量一键体检指定 Bot 下全部活跃关联群组/频道（刷新群名、实时成员数、Bot 6 项管理员权限位并自动标红已被移出群，`POST /api/bots/{id}/groups/audit`）。
pub async fn audit_bot_groups_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let all_subs = state.storage.list_bot_subscribers(&existing.id)?;
    let targets = select_bot_group_subscribers_for_audit(all_subs, 50);
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前 Bot 暂无活跃的关联群组或频道可供批量体检",
        ));
    }
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let total = targets.len();
    let mut admin_ok = 0usize;
    let mut non_admin = 0usize;
    let mut removed_newly = 0usize;
    let mut failed = 0usize;
    let mut total_members = 0i64;
    let mut items = Vec::with_capacity(total);

    for (idx, sub) in targets.iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        if idx > 0 {
            tokio::select! {
                biased;
                _ = state.shutdown_cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(150)) => {}
            }
        }
        let resolved_buid =
            crate::telegram::bot_ops::resolve_bot_user_id(existing.bot_user_id, &existing.token);
        let entry = audit_single_bot_group(&settings, &existing.token, resolved_buid, sub).await;
        if let Some(mc) = entry.member_count {
            total_members = total_members.saturating_add(mc);
        }
        if entry.status_label == "Token异常" {
            failed += 1;
            mark_bot_token_unauthorized(&state.storage, &existing.id, &entry.error);
            items.push(entry);
            break;
        }
        if entry.removed {
            removed_newly += 1;
            let _ = state
                .storage
                .mark_bot_subscriber_blocked(&existing.id, sub.chat_id, true);
        } else if let Some(ref r) = entry.rights {
            if r.is_admin {
                admin_ok += 1;
            } else {
                non_admin += 1;
            }
            if entry.title != sub.title || entry.username != sub.username || entry.chat_type != sub.chat_type {
                let mut refreshed = sub.clone();
                refreshed.title = entry.title.clone();
                refreshed.username = entry.username.clone();
                refreshed.chat_type = entry.chat_type.clone();
                refreshed.last_seen_at = now_str();
                let _ = state.storage.upsert_bot_subscriber(refreshed);
            }
        } else {
            failed += 1;
        }
        items.push(entry);
    }

    state.tasks.append_audit_log(
        "-",
        "Bot 关联群组批量体检",
        if failed == 0 { "成功" } else { "部分失败" },
        &format!(
            "{} · 共 {total} 群（管理员正常 {admin_ok} / 非管理 {non_admin} / 已移出 {removed_newly} / 失败 {failed} · 覆盖 {total_members} 人）",
            existing.display_label()
        ),
        &principal.username,
    );

    Ok(Json(json!({
        "ok": true,
        "total": total,
        "admin_ok": admin_ok,
        "non_admin": non_admin,
        "removed_newly": removed_newly,
        "failed": failed,
        "total_members": total_members,
        "items": items,
    })))
}

/// 一键批量清理指定 Bot 目录下所有已拉黑（403）或已移出群组的失效订阅者，瘦身账本与提升广播留存精度（`POST /api/bots/{id}/subscribers/prune-blocked`）。
pub async fn prune_blocked_bot_subscribers_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<PruneBlockedBotSubscribersReq>,
) -> AppResult<Json<serde_json::Value>> {
    let scope = normalize_prune_blocked_scope(req.scope.as_deref())?;
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let (pruned_count, remaining_count) = state
        .storage
        .prune_blocked_bot_subscribers(&existing.id, scope)?;
    if pruned_count > 0 {
        state.tasks.append_audit_log(
            "-",
            "清理 Bot 失效/拉黑订阅者",
            "成功",
            &format!(
                "{} · 范围[{scope}] · 已清理 {pruned_count} 条，剩余 {remaining_count} 条",
                existing.display_label()
            ),
            &principal.username,
        );
    }
    let message = if pruned_count == 0 {
        "当前范围内没有已拉黑或已移出的失效订阅者".to_string()
    } else {
        format!("已批量清理 {pruned_count} 条失效/拉黑订阅者（剩余 {remaining_count} 条）")
    };
    Ok(Json(json!({
        "ok": true,
        "scope": scope,
        "pruned_count": pruned_count,
        "remaining_count": remaining_count,
        "message": message,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateBotSubscriberMetaReq {
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub note: Option<String>,
}

/// 在线编辑单个 Bot 订阅者的分群标签与运营备注（`PATCH /api/bots/{id}/subscribers/{chat_id}`）。
pub async fn update_bot_subscriber_meta_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((bot_id, chat_id)): Path<(String, i64)>,
    Json(req): Json<UpdateBotSubscriberMetaReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    if chat_id == 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request("无效的 Chat ID"));
    }
    if req.tags.as_ref().is_some_and(|t| t.len() > 50) {
        return Err(AppError::bad_request("单次提交的标签列表不能超过 50 项"));
    }
    if let Some(ref raw_tags) = req.tags {
        if !raw_tags.is_empty()
            && crate::storage::Storage::normalize_bot_subscriber_tags(raw_tags.clone()).is_empty()
        {
            return Err(AppError::bad_request(
                "订阅者标签不能全部为空白、纯 # 或控制字符；如需清空标签请传空数组 []",
            ));
        }
    }
    let updated = state
        .storage
        .update_bot_subscriber_meta(&existing.id, chat_id, req.tags, req.note)?
        .ok_or_else(|| AppError::not_found("未找到指定的 Bot 订阅者记录"))?;
    Ok(Json(json!({
        "ok": true,
        "subscriber": updated,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BatchBotSubscriberTagsReq {
    #[serde(default)]
    pub chat_ids: Vec<i64>,
    /// `"add"` | `"remove"` | `"set"`
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// 批量为勾选的多个 Bot 订阅者追加/移除/覆写分群标签（`POST /api/bots/{id}/subscribers/batch-tags`）。
pub async fn batch_update_bot_subscriber_tags_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BatchBotSubscriberTagsReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    if req.chat_ids.is_empty() {
        return Err(AppError::bad_request("请至少勾选一个订阅者或群组"));
    }
    if req.chat_ids.len() > crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT {
        return Err(AppError::bad_request(format!(
            "单次批量打标最多支持 {} 个订阅者或群组",
            crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT
        )));
    }
    if req.tags.len() > 50 {
        return Err(AppError::bad_request("单次批量打标最多提交 50 个标签"));
    }
    let clean_chat_ids: Vec<i64> = req
        .chat_ids
        .into_iter()
        .filter(|&id| id != 0 && id != i64::MIN)
        .collect();
    if clean_chat_ids.is_empty() {
        return Err(AppError::bad_request("请至少勾选一个有效的订阅者或群组 Chat ID"));
    }
    let mode = {
        let m = req.mode.trim().to_ascii_lowercase();
        if m.is_empty() {
            "add".to_string()
        } else {
            m
        }
    };
    if !matches!(mode.as_str(), "add" | "remove" | "set") {
        return Err(AppError::bad_request(
            "订阅者批量打标模式仅支持 add / remove / set",
        ));
    }
    let clean_tags = crate::storage::Storage::normalize_bot_subscriber_tags(req.tags.clone());
    if mode != "set" && clean_tags.is_empty() {
        return Err(AppError::bad_request("请至少输入一个有效标签名"));
    }
    if mode == "set" && !req.tags.is_empty() && clean_tags.is_empty() {
        return Err(AppError::bad_request(
            "目标分群标签不能全部为空白、纯 # 或控制字符；如需清空全部标签请传空数组 []",
        ));
    }
    let updated = state.storage.batch_update_bot_subscriber_tags(
        &existing.id,
        &clean_chat_ids,
        &mode,
        &clean_tags,
    )?;
    state.tasks.append_audit_log(
        "-",
        "Bot 订阅者批量打标",
        "成功",
        &format!("{} ({mode}) · 更新 {updated} 条订阅者", existing.display_label()),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "updated": updated,
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct ImportBotSubscribersReq {
    /// 批量导入的多行文本：支持纯 Chat ID、逗号/Tab 多列、或本系统导出的完整订阅者 CSV
    pub lines: String,
    /// 可选：为本次导入的订阅者统一追加的分群标签（如 `["老客迁移"]`）
    #[serde(default)]
    pub default_tags: Vec<String>,
    /// 可选：为无深链归因的导入记录统一补全来源渠道标识
    #[serde(default)]
    pub default_campaign: Option<String>,
}

/// 批量导入迁移历史 Bot 订阅者与群组目录（`POST /api/bots/{id}/subscribers/import`）：
/// 智能合并已有订阅者，不覆盖已有深链归因、客户备注或历史标签。
pub async fn import_bot_subscribers_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<ImportBotSubscribersReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    if req.default_tags.len() > 50 {
        return Err(AppError::bad_request("默认导入标签最多提交 50 项"));
    }
    if !req.default_tags.is_empty()
        && crate::storage::Storage::normalize_bot_subscriber_tags(req.default_tags.clone())
            .is_empty()
    {
        return Err(AppError::bad_request(
            "默认导入标签无效（请勿仅包含空白、纯 # 或控制字符）",
        ));
    }
    let (parsed, skipped, errors) = parse_bot_subscribers_import_lines(
        &existing.id,
        &req.lines,
        &req.default_tags,
        req.default_campaign.as_deref(),
    )?;
    let prev_ids: HashSet<i64> = state
        .storage
        .list_bot_subscribers(&existing.id)?
        .into_iter()
        .map(|s| s.chat_id)
        .collect();
    let imported = parsed.len();
    let updated = parsed.iter().filter(|s| prev_ids.contains(&s.chat_id)).count();
    let added = imported.saturating_sub(updated);
    let _ = state.storage.merge_bot_subscribers(parsed)?;
    let total_subscribers = state.storage.list_bot_subscribers(&existing.id)?.len();
    state.tasks.append_audit_log(
        "-",
        "批量导入 Bot 订阅者",
        "成功",
        &format!(
            "{} · 导入 {imported} 条（新增 {added} / 合并 {updated} / 跳过 {skipped}）",
            existing.display_label()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "imported": imported,
        "added": added,
        "updated": updated,
        "skipped": skipped,
        "total_subscribers": total_subscribers,
        "errors": errors,
        "message": format!("成功导入 {imported} 条订阅者（新增 {added}，合并更新 {updated}，跳过异常行 {skipped}）"),
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct SetAlertBotReq {
    /// 可选：同步更新接收系统告警的管理员/群组 Chat ID
    #[serde(default)]
    pub chat_id: Option<String>,
}

/// 一键将指定托管 Bot 设为全局系统告警推送 Bot（仅超级管理员可用）。
pub async fn set_alert_bot_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<SetAlertBotReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.role != "admin" {
        return Err(AppError::forbidden("仅超级管理员可修改全局系统告警 Bot"));
    }
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    ensure_bot_token_usable(&existing)?;
    let validated_chat_id = if let Some(raw_cid) = req.chat_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if raw_cid.len() > 64 || raw_cid.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(AppError::bad_request(
                "告警接收 Chat ID 格式无效（需为数字 Chat ID 或公开 @群/频道用户名）",
            ));
        }
        let (base_raw, thread_opt) = parse_bot_chat_target_and_thread(raw_cid);
        let clean_base = if let Ok(n) = base_raw.parse::<i64>() {
            if n == 0 || n == i64::MIN {
                return Err(AppError::bad_request("告警接收 Chat ID 无效"));
            }
            n.to_string()
        } else {
            let uname = base_raw.trim_start_matches('@');
            if uname.len() < 3
                || uname.len() > 64
                || !uname.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(AppError::bad_request(
                    "告警接收 Chat ID 需为数字（如 -100... 或个人 ID）或有效 @公开群/频道名",
                ));
            }
            format!("@{uname}")
        };
        Some(match thread_opt {
            Some(tid) => format!("{clean_base}#{tid}"),
            None => clean_base,
        })
    } else {
        None
    };
    let mut settings = state.storage.get_settings()?;
    settings.notify_tg_bot_token = existing.token.clone();
    if let Some(cid) = validated_chat_id {
        settings.notify_tg_chat_id = cid;
    }
    settings.notify_enabled = true;
    state.storage.save_settings(&settings)?;
    state.tasks.append_audit_log(
        "-",
        "设为全局告警 Bot",
        "成功",
        &existing.display_label(),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "message": format!("已将 {} 设为系统告警通知 Bot", existing.display_label()),
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchTogglePollingReq {
    pub enabled: bool,
    /// 可选：指定要批量启停的 Bot ID 列表（留空表示当前账号可见的全部 Bot）。
    #[serde(default)]
    pub bot_ids: Vec<String>,
    /// 开启长轮询时，若存在 Webhook 是否自动清除。
    #[serde(default)]
    pub drop_webhook: bool,
}

/// 批量一键启动或停止多个 Telegram Bot 的内置 7×24 长轮询引擎（`POST /api/bots/batch-polling`）。
pub async fn batch_toggle_polling_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchTogglePollingReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.bot_ids.len() > 500 {
        return Err(AppError::bad_request("单次批量启停最多提交 500 个 Bot ID"));
    }
    let filter_set: HashSet<String> = req
        .bot_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !req.bot_ids.is_empty() && filter_set.is_empty() {
        return Err(AppError::bad_request("未指定有效的目标 Bot ID"));
    }
    let bots: Vec<ManagedBotRecord> = state
        .storage
        .list_managed_bots()?
        .into_iter()
        .filter(|b| {
            principal_allows_bot(&principal, b)
                && (filter_set.is_empty() || filter_set.contains(&b.id))
        })
        .collect();
    if bots.is_empty() {
        return Err(AppError::bad_request("未找到可操作的托管 Bot"));
    }
    let settings = state.storage.get_settings()?;
    let runner = BotRunnerManager::global();
    let mut updated_count = 0usize;
    let mut skipped_webhook = 0usize;
    let mut errors: Vec<String> = Vec::new();

    for b in bots {
        if req.enabled && (b.status == "Token异常" || b.token.trim().is_empty()) {
            errors.push(format!(
                "{}: Token 异常/已吊销，请先更换有效 Token 或同步恢复状态",
                b.display_label()
            ));
            continue;
        }
        if req.enabled && !b.webhook_url.is_empty() {
            if req.drop_webhook {
                if let Err(e) = delete_bot_webhook_on_tg(&settings, &b.token, false).await {
                    maybe_mark_bot_unauthorized_from_err(&state.storage, &b.id, &e);
                    errors.push(format!("{}: 清除 Webhook 失败 ({e})", b.display_label()));
                    continue;
                }
            } else {
                skipped_webhook += 1;
                continue;
            }
        }
        let _ = state.storage.update_managed_bot_in_place(&b.id, |x| {
            x.polling_enabled = req.enabled;
            if req.enabled && req.drop_webhook {
                x.webhook_url.clear();
                x.webhook_secret.clear();
                x.webhook_pending_count = 0;
                x.webhook_last_error.clear();
            }
            x.last_error.clear();
            x.updated_at = now_str();
        });
        if req.enabled {
            runner.start_bot(
                Arc::clone(&state.storage),
                b.id.clone(),
                state.shutdown_cancel.clone(),
            );
        } else {
            runner.stop_bot(&b.id);
        }
        updated_count += 1;
    }

    state.tasks.append_audit_log(
        "-",
        if req.enabled {
            "批量启动 Bot 托管"
        } else {
            "批量停止 Bot 托管"
        },
        "成功",
        &format!("已处理 {updated_count} 个 Bot（跳过 Webhook {skipped_webhook} / 失败 {}）", errors.len()),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "updated_count": updated_count,
        "skipped_webhook": skipped_webhook,
        "errors": errors,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchBotWebhookReq {
    #[serde(default)]
    pub bot_ids: Vec<String>,
    /// `"self_hosted"`（一键切换至本系统自托管 HTTPS Webhook 并每 Bot 独立随机 Secret）| `"delete"`（批量清除 Webhook）
    pub mode: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub max_connections: Option<u32>,
    #[serde(default)]
    pub drop_pending_updates: bool,
}

/// 批量为多个托管 Bot 一键配置本系统自托管 HTTPS Webhook（每 Bot 自动生成 48 位随机 Secret）或批量清除 Webhook（`POST /api/bots/batch-webhook`）。
pub async fn batch_bot_webhook_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchBotWebhookReq>,
) -> AppResult<Json<serde_json::Value>> {
    let mode = req.mode.trim().to_ascii_lowercase();
    if !matches!(mode.as_str(), "self_hosted" | "delete") {
        return Err(AppError::bad_request(
            "不支持的批量 Webhook 模式，仅支持 self_hosted 或 delete",
        ));
    }
    let clean_base = req.base_url.as_deref().unwrap_or("").trim().to_string();
    if mode == "self_hosted" {
        let _ = build_self_hosted_bot_webhook_url(&clean_base, "probe")?;
    }
    if req.bot_ids.len() > 500 {
        return Err(AppError::bad_request("单次批量 Webhook 最多提交 500 个 Bot ID"));
    }
    let filter_set: HashSet<String> = req
        .bot_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !req.bot_ids.is_empty() && filter_set.is_empty() {
        return Err(AppError::bad_request("未指定有效的目标 Bot ID"));
    }
    if filter_set.is_empty() {
        return Err(AppError::bad_request("请至少勾选一个要操作的托管 Bot"));
    }
    if filter_set.len() > 100 {
        return Err(AppError::bad_request("单次批量 Webhook 最多支持 100 个 Bot"));
    }
    let bots: Vec<ManagedBotRecord> = state
        .storage
        .list_managed_bots()?
        .into_iter()
        .filter(|b| principal_allows_bot(&principal, b) && filter_set.contains(&b.id))
        .collect();
    if bots.is_empty() {
        return Err(AppError::bad_request("未找到可操作的授权托管 Bot"));
    }

    let settings = state.storage.get_settings()?;
    let runner = BotRunnerManager::global();
    let total = bots.len();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut results: Vec<serde_json::Value> = Vec::with_capacity(total);

    for (idx, b) in bots.iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        if idx > 0
            && !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_millis(150)).await
        {
            break;
        }
        let label = b.display_label();
        if mode == "self_hosted" {
            if b.status == "Token异常" || b.token.trim().is_empty() {
                failed += 1;
                results.push(json!({
                    "bot_id": b.id,
                    "bot_label": label,
                    "ok": false,
                    "webhook_url": "",
                    "message": "Token 异常/已吊销，已跳过，请先更换有效 Token 或同步状态",
                }));
                continue;
            }
            let target_url = match build_self_hosted_bot_webhook_url(&clean_base, &b.id) {
                Ok(u) => u,
                Err(e) => {
                    failed += 1;
                    results.push(json!({
                        "bot_id": b.id,
                        "bot_label": label,
                        "ok": false,
                        "webhook_url": "",
                        "message": e.to_string(),
                    }));
                    continue;
                }
            };
            let secret = generate_bot_webhook_secret();
            match set_bot_webhook_on_tg(
                &settings,
                &b.token,
                &target_url,
                Some(&secret),
                req.max_connections,
                req.drop_pending_updates,
            )
            .await
            {
                Ok(()) => {
                    runner.stop_bot(&b.id);
                    let _ = state.storage.update_managed_bot_in_place(&b.id, |rec| {
                        rec.webhook_url = target_url.clone();
                        rec.webhook_secret = secret.clone();
                        rec.webhook_last_error.clear();
                        rec.polling_enabled = false;
                        rec.status = "正常".to_string();
                        rec.last_error.clear();
                        rec.updated_at = now_str();
                    });
                    succeeded += 1;
                    results.push(json!({
                        "bot_id": b.id,
                        "bot_label": label,
                        "ok": true,
                        "webhook_url": target_url,
                        "message": "已切换自托管 HTTPS Webhook（独立随机 Secret 已启用）",
                    }));
                }
                Err(e) => {
                    maybe_mark_bot_unauthorized_from_err(&state.storage, &b.id, &e);
                    failed += 1;
                    results.push(json!({
                        "bot_id": b.id,
                        "bot_label": label,
                        "ok": false,
                        "webhook_url": target_url,
                        "message": e.to_string(),
                    }));
                }
            }
        } else {
            match delete_bot_webhook_on_tg(&settings, &b.token, req.drop_pending_updates).await {
                Ok(()) => {
                    let _ = state.storage.update_managed_bot_in_place(&b.id, |rec| {
                        rec.webhook_url.clear();
                        rec.webhook_secret.clear();
                        rec.webhook_last_error.clear();
                        rec.webhook_pending_count = 0;
                        rec.updated_at = now_str();
                    });
                    succeeded += 1;
                    results.push(json!({
                        "bot_id": b.id,
                        "bot_label": label,
                        "ok": true,
                        "webhook_url": "",
                        "message": "已清除 Webhook",
                    }));
                }
                Err(e) => {
                    maybe_mark_bot_unauthorized_from_err(&state.storage, &b.id, &e);
                    failed += 1;
                    results.push(json!({
                        "bot_id": b.id,
                        "bot_label": label,
                        "ok": false,
                        "webhook_url": b.webhook_url,
                        "message": e.to_string(),
                    }));
                }
            }
        }
    }

    let action_name = if mode == "self_hosted" {
        "批量配置 Bot Webhook"
    } else {
        "批量清除 Bot Webhook"
    };
    state.tasks.append_audit_log(
        "-",
        action_name,
        if failed == 0 { "成功" } else { "部分失败" },
        &format!(
            "共 {total} 个 Bot，成功 {succeeded}，失败 {failed}{}",
            if mode == "self_hosted" {
                format!("（域名 {clean_base}）")
            } else {
                String::new()
            }
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "mode": mode,
        "total": total,
        "succeeded": succeeded,
        "failed": failed,
        "results": results,
    })))
}

#[derive(Debug, Deserialize)]
pub struct CloneBotConfigReq {
    pub target_bot_ids: Vec<String>,
    #[serde(default = "default_clone_true")]
    pub copy_auto_replies: bool,
    #[serde(default = "default_clone_true")]
    pub copy_ai_config: bool,
    #[serde(default = "default_clone_true")]
    pub copy_commands: bool,
}

fn default_clone_true() -> bool {
    true
}

/// 一键将当前 Bot 的自动回复规则、AI 知识库配置及斜杠命令菜单批量克隆到其他多个托管 Bot（`POST /api/bots/{id}/clone-config`）。
pub async fn clone_bot_config_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(source_bot_id): Path<String>,
    Json(req): Json<CloneBotConfigReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !req.copy_auto_replies && !req.copy_ai_config && !req.copy_commands {
        return Err(AppError::bad_request("请至少勾选一项要克隆的配置（自动回复 / AI 设置 / 命令菜单）"));
    }
    if req.target_bot_ids.len() > 500 {
        return Err(AppError::bad_request("单次最多提交 500 个目标 Bot ID"));
    }
    let source = load_authorized_bot(&state, &principal, &source_bot_id)?;
    let mut target_ids = Vec::new();
    let mut seen = HashSet::new();
    for raw in &req.target_bot_ids {
        let id = raw.trim();
        if !id.is_empty() && id != source.id && seen.insert(id.to_string()) {
            target_ids.push(id.to_string());
        }
    }
    if target_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个不同的目标 Bot"));
    }
    if target_ids.len() > MAX_MANAGED_BOTS {
        return Err(AppError::bad_request(format!(
            "单次最多克隆配置到 {MAX_MANAGED_BOTS} 个目标 Bot"
        )));
    }
    let settings = state.storage.get_settings()?;
    let mut cloned_count = 0usize;
    let mut cmd_warnings: Vec<String> = Vec::new();

    for tid in target_ids {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let Ok(target) = load_authorized_bot(&state, &principal, &tid) else {
            continue;
        };
        let mut synced_cmds = None;
        if req.copy_commands {
            if target.status == "Token异常" || target.token.trim().is_empty() {
                cmd_warnings.push(format!(
                    "{}: Token 异常/已吊销，已跳过在线命令同步",
                    target.display_label()
                ));
            } else {
                match sync_bot_commands_on_tg(&settings, &target.token, &source.commands).await {
                    Ok(c) => synced_cmds = Some(c),
                    Err(e) => {
                        maybe_mark_bot_unauthorized_from_err(&state.storage, &target.id, &e);
                        cmd_warnings
                            .push(format!("{}: 命令同步失败 ({e})", target.display_label()));
                    }
                }
            }
        }
        let cloned_rules: Option<Vec<BotAutoReplyRule>> = if req.copy_auto_replies {
            Some(
                source
                    .auto_replies
                    .iter()
                    .map(|r| {
                        let mut copy = r.clone();
                        copy.id = uuid::Uuid::new_v4().to_string();
                        copy.hit_count = 0;
                        copy
                    })
                    .collect(),
            )
        } else {
            None
        };
        let _ = state.storage.update_managed_bot_in_place(&target.id, |b| {
            if let Some(rules) = cloned_rules {
                b.auto_replies = rules;
                b.auto_approve_join_requests = source.auto_approve_join_requests;
                b.join_request_welcome_text = source.join_request_welcome_text.clone();
                b.join_request_welcome_photo_url = source.join_request_welcome_photo_url.clone();
                b.join_request_welcome_buttons = source.join_request_welcome_buttons.clone();
                b.join_request_auto_crm = source.join_request_auto_crm;
                b.group_welcome_enabled = source.group_welcome_enabled;
                b.group_welcome_text = source.group_welcome_text.clone();
                b.group_welcome_photo_url = source.group_welcome_photo_url.clone();
                b.group_welcome_buttons = source.group_welcome_buttons.clone();
                b.group_welcome_auto_delete_mins = source.group_welcome_auto_delete_mins;
                b.group_delete_service_messages = source.group_delete_service_messages;
                b.inline_articles = source
                    .inline_articles
                    .iter()
                    .map(|a| {
                        let mut c = a.clone();
                        c.id = format!("art_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
                        c
                    })
                    .collect();
                b.group_antispam_enabled = source.group_antispam_enabled;
                b.group_antispam_block_links = source.group_antispam_block_links;
                b.group_antispam_whitelist_domains = source.group_antispam_whitelist_domains.clone();
                b.group_antispam_block_forwards = source.group_antispam_block_forwards;
                b.group_antispam_keywords = source.group_antispam_keywords.clone();
                b.group_antispam_action = source.group_antispam_action.clone();
                b.group_antispam_warn_text = source.group_antispam_warn_text.clone();
                b.group_antispam_warn_auto_delete_mins = source.group_antispam_warn_auto_delete_mins;
                b.group_antiflood_max_msgs = source.group_antiflood_max_msgs;
                b.group_captcha_enabled = source.group_captcha_enabled;
                b.group_captcha_timeout_mins = source.group_captcha_timeout_mins;
                b.group_captcha_prompt = source.group_captcha_prompt.clone();
                b.force_sub_enabled = source.force_sub_enabled;
                b.force_sub_chat_id = source.force_sub_chat_id.clone();
                b.force_sub_invite_url = source.force_sub_invite_url.clone();
                b.force_sub_prompt = source.force_sub_prompt.clone();
                b.stars_fulfillment_text = source.stars_fulfillment_text.clone();
                b.stars_fulfillment_buttons = source.stars_fulfillment_buttons.clone();
                b.stars_auto_crm = source.stars_auto_crm;
                b.admin_forward_chat_id = source.admin_forward_chat_id.clone();
                b.admin_forward_mode = source.admin_forward_mode.clone();
                b.persistent_keyboard = source.persistent_keyboard.clone();
                b.persistent_keyboard_placeholder = source.persistent_keyboard_placeholder.clone();
                b.channel_auto_buttons_enabled = source.channel_auto_buttons_enabled;
                b.channel_auto_buttons = source.channel_auto_buttons.clone();
                b.channel_auto_react_emoji = source.channel_auto_react_emoji.clone();
                b.duty_active_start = source.duty_active_start.clone();
                b.duty_active_end = source.duty_active_end.clone();
                b.off_hours_reply_text = source.off_hours_reply_text.clone();
                b.off_hours_cooldown_mins = source.off_hours_cooldown_mins;
            }
            if req.copy_ai_config {
                b.ai_fallback_enabled = source.ai_fallback_enabled;
                b.ai_prompt = source.ai_prompt.clone();
                b.kb_categories = source.kb_categories.clone();
            }
            if let Some(cmds) = synced_cmds {
                b.commands = cmds;
            }
            b.updated_at = now_str();
        });
        cloned_count += 1;
    }

    if cloned_count == 0 {
        return Err(AppError::forbidden(
            "目标 Bot 均不存在或不在当前账号权限范围内",
        ));
    }

    state.tasks.append_audit_log(
        "-",
        "克隆 Bot 配置",
        "成功",
        &format!(
            "从 {} 克隆配置至 {cloned_count} 个目标 Bot",
            source.display_label()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "cloned_count": cloned_count,
        "warnings": cmd_warnings,
        "message": format!("已成功将配置克隆到 {cloned_count} 个 Bot"),
    })))
}

/// 读取 Bot 聊天框左下角菜单按钮（`GET /api/bots/{id}/menu-button`，检测是否绑定了 Mini App）。
pub async fn get_bot_menu_button_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let menu_button = fetch_bot_menu_button(&settings, &existing.token)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    Ok(Json(json!({
        "ok": true,
        "menu_button": menu_button,
    })))
}

/// 配置 Bot 聊天框左下角菜单按钮（`POST /api/bots/{id}/menu-button`，支持绑定 HTTPS Telegram Mini App / WebApp）。
pub async fn set_bot_menu_button_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotMenuButtonConfig>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    set_bot_menu_button_on_tg(&settings, &existing.token, &req)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    let desc = match req.kind.trim().to_ascii_lowercase().as_str() {
        "web_app" => format!("Mini App「{}」({})", req.text.trim(), req.web_app_url.trim()),
        "commands" => "斜杠命令菜单 (/)".to_string(),
        _ => "Telegram 默认菜单".to_string(),
    };
    state.tasks.append_audit_log(
        "-",
        "设置 Bot 菜单按钮",
        "成功",
        &format!("{} -> {desc}", existing.display_label()),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "menu_button": req,
        "message": format!("已同步菜单按钮：{desc}"),
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotDefaultAdminRightsQuery {
    #[serde(default)]
    pub for_channels: bool,
}

/// 读取 Bot 被添加进群组或频道时的推荐默认管理员权限（`GET /api/bots/{id}/default-admin-rights`）。
pub async fn get_bot_default_admin_rights_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Query(q): Query<BotDefaultAdminRightsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let rights = fetch_bot_default_admin_rights(&settings, &existing.token, q.for_channels)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    Ok(Json(json!({
        "ok": true,
        "rights": rights,
    })))
}

/// 同步配置 Bot 被添加进群组或频道时的推荐默认管理员权限（`POST /api/bots/{id}/default-admin-rights`）。
pub async fn set_bot_default_admin_rights_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotDefaultAdminRights>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let saved = set_bot_default_admin_rights_on_tg(&settings, &existing.token, &req)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    let target_label = if saved.for_channels { "频道" } else { "群组" };
    state.tasks.append_audit_log(
        "-",
        "设置 Bot 默认管理权限",
        "成功",
        &format!("{} -> {target_label}默认推荐管理员权限已更新", existing.display_label()),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "rights": saved,
        "message": format!("已将 {target_label} 推荐默认管理员权限同步至 Telegram"),
    })))
}

/// 读取指定 Bot 最近的实时收信、按钮回调与回复事件流（`GET /api/bots/{id}/events`）。
pub async fn list_bot_events_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let events = BotRunnerManager::global().list_events(&existing.id);
    Ok(Json(json!({
        "total": events.len(),
        "events": events,
    })))
}

/// 清空指定 Bot 内存中的实时消息交互流水（`DELETE /api/bots/{id}/events`）。
pub async fn clear_bot_events_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    BotRunnerManager::global().clear_events(&existing.id);
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListAllBotEventsQuery {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 跨全矩阵授权 Bot 实时聚合消息/回调/入群申请/防广告/强关事件监控流（`GET /api/bots/events/all`）。
pub async fn list_all_bots_events_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(query): Query<ListAllBotEventsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let bots: Vec<ManagedBotRecord> = state
        .storage
        .list_managed_bots()?
        .into_iter()
        .filter(|b| principal_allows_bot(&principal, b))
        .collect();
    let bot_map: std::collections::HashMap<String, &ManagedBotRecord> =
        bots.iter().map(|b| (b.id.clone(), b)).collect();
    let allowed_ids: std::collections::HashSet<String> = bot_map.keys().cloned().collect();

    let limit = query.limit.unwrap_or(100).clamp(1, 200);
    let raw_events = BotRunnerManager::global().list_all_events(
        &allowed_ids,
        query.kind.as_deref(),
        query.direction.as_deref(),
        query.q.as_deref(),
        limit,
    );

    let mut inbound_count = 0usize;
    let mut antispam_count = 0usize;
    let mut join_request_count = 0usize;
    let mut force_sub_count = 0usize;
    let events: Vec<serde_json::Value> = raw_events
        .into_iter()
        .map(|ev| {
            if ev.direction == "in" {
                inbound_count += 1;
            }
            match ev.kind.as_str() {
                "antispam" => antispam_count += 1,
                "join_request" => join_request_count += 1,
                "force_sub" => force_sub_count += 1,
                _ => {}
            }
            let bot_meta = bot_map.get(&ev.bot_id);
            let bot_name = bot_meta.map(|b| b.name.as_str()).unwrap_or("");
            let bot_username = bot_meta.map(|b| b.username.as_str()).unwrap_or("");
            let bot_label = bot_meta
                .map(|b| b.display_label())
                .unwrap_or_else(|| ev.bot_id.clone());
            json!({
                "id": ev.id,
                "bot_id": ev.bot_id,
                "bot_name": bot_name,
                "bot_username": bot_username,
                "bot_label": bot_label,
                "direction": ev.direction,
                "kind": ev.kind,
                "chat_id": ev.chat_id,
                "message_id": ev.message_id,
                "thread_id": ev.thread_id,
                "group_chat_id": ev.group_chat_id,
                "sender_user_id": ev.sender_user_id,
                "business_connection_id": ev.business_connection_id,
                "chat_type": ev.chat_type,
                "sender_name": ev.sender_name,
                "username": ev.username,
                "text": ev.text,
                "note": ev.note,
                "created_at": ev.created_at,
            })
        })
        .collect();

    Ok(Json(json!({
        "total": events.len(),
        "bots_covered": bots.len(),
        "counts": {
            "inbound": inbound_count,
            "antispam": antispam_count,
            "join_request": join_request_count,
            "force_sub": force_sub_count,
        },
        "events": events,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct CancelBotAutoDeleteQuery {
    #[serde(default)]
    pub chat_target: Option<String>,
    #[serde(default)]
    pub message_id: Option<i64>,
}

/// 查看指定 Bot 待执行的持久化定时自毁撤回队列（`GET /api/bots/{id}/auto-deletes`）。
pub async fn list_bot_auto_deletes_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let now_ts = chrono::Utc::now().timestamp();
    let items: Vec<serde_json::Value> =
        crate::scheduler::list_pending_bot_auto_deletes_for_bot(&state.storage, &existing.id)
            .into_iter()
            .map(|item| {
                let remaining_secs = (item.delete_at_ts - now_ts).max(0);
                let delete_at = chrono::DateTime::from_timestamp(item.delete_at_ts, 0)
                    .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                    .unwrap_or_default();
                json!({
                    "bot_id": item.bot_id,
                    "chat_target": item.chat_target,
                    "message_id": item.message_id,
                    "delete_at_ts": item.delete_at_ts,
                    "delete_at": delete_at,
                    "remaining_secs": remaining_secs,
                    "retry_count": item.retry_count,
                })
            })
            .collect();
    Ok(Json(json!({
        "total": items.len(),
        "items": items,
    })))
}

/// 取消指定 Bot 的单条或全部待定时自毁任务（`DELETE /api/bots/{id}/auto-deletes`）。
pub async fn cancel_bot_auto_deletes_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Query(query): Query<CancelBotAutoDeleteQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let validated_chat_target = match query.chat_target.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(AppError::bad_request(
                    "chat_target 筛选参数不能为空白；如需清空该 Bot 全部待自毁任务，请省略 chat_target 与 message_id 参数",
                ));
            }
            Some(trimmed)
        }
        None => None,
    };
    if let Some(mid) = query.message_id {
        if mid <= 0 {
            return Err(AppError::bad_request(
                "message_id 筛选参数必须为正整数；如需清空该 Bot 全部待自毁任务，请省略筛选参数",
            ));
        }
    }
    let removed = crate::scheduler::cancel_pending_bot_auto_delete(
        &state.storage,
        &existing.id,
        validated_chat_target,
        query.message_id,
    );
    if removed > 0 {
        state.tasks.append_audit_log(
            "-",
            "取消 Bot 定时自毁",
            "成功",
            &format!(
                "{} 取消了 {removed} 条待定时自毁消息",
                existing.display_label()
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "removed": removed,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotStarsInvoiceReq {
    /// `"link"`（生成 `https://t.me/$...` 分享直链） | `"send"`（直接发送到指定 `chat_id`）
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub chat_id: String,
    #[serde(flatten)]
    pub invoice: BotStarsInvoiceConfig,
}

/// 生成 Telegram Stars (`XTR`) 可分享收款链接或直接向对话发送原生付款卡片（`POST /api/bots/{id}/stars/invoice`）。
pub async fn create_or_send_bot_stars_invoice_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotStarsInvoiceReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let _ = validate_bot_stars_invoice(&req.invoice)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let mode = match req.mode.trim().to_ascii_lowercase().as_str() {
        "" | "link" => "link",
        "send" => "send",
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的 Stars 账单模式「{other}」（仅支持 link / send）"
            )));
        }
    };

    if mode == "send" {
        let target = req.chat_id.trim();
        if target.is_empty() {
            return Err(AppError::bad_request(
                "直接发送 Stars 付款卡片时必须填写目标 Chat ID 或 @频道名",
            ));
        }
        let (parsed_inv_chat, parsed_inv_tid) = parse_bot_chat_target_and_thread(target);
        let msg_id = send_bot_stars_invoice(&settings, &existing.token, target, &req.invoice)
            .await
            .map_err(|err| handle_single_bot_send_error(&state.storage, &existing.id, target, err))?;
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(1);
            b.updated_at = now_str();
        });
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "payment".to_string(),
            chat_id: parsed_inv_chat.parse::<i64>().unwrap_or(0),
            message_id: msg_id,
            thread_id: parsed_inv_tid.unwrap_or(0),
            group_chat_id: 0,
            sender_user_id: 0,
            chat_type: "invoice".to_string(),
            sender_name: target.to_string(),
            username: String::new(),
            text: format!(
                "[Stars 账单 · {} XTR] {}",
                req.invoice.amount,
                req.invoice.title.trim()
            ),
            note: format!("已发出原生 Stars 付款卡 (msg #{msg_id})"),
            created_at: now_str(),
            ..Default::default()
        });
        state.tasks.append_audit_log(
            "-",
            "Bot 发送 Stars 账单",
            "成功",
            &format!(
                "{} -> {target} · {} XTR ({})",
                existing.display_label(),
                req.invoice.amount,
                req.invoice.title.trim()
            ),
            &principal.username,
        );
        return Ok(Json(json!({
            "ok": true,
            "mode": "send",
            "message_id": msg_id,
            "message": format!("已发送 {} Stars 付款卡片（消息 #{msg_id}）", req.invoice.amount),
        })));
    }

    let invoice_link = create_bot_stars_invoice_link(&settings, &existing.token, &req.invoice)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    state.tasks.append_audit_log(
        "-",
        "Bot 生成 Stars 收款直链",
        "成功",
        &format!(
            "{} · {} XTR ({})",
            existing.display_label(),
            req.invoice.amount,
            req.invoice.title.trim()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "mode": "link",
        "invoice_link": invoice_link,
        "message": format!("已生成 {} Stars 原生收款直链", req.invoice.amount),
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotStarsTransactionsQuery {
    #[serde(default)]
    pub offset: Option<u32>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// 实时查询指定 Bot 的 Telegram Stars 收入流水与净余额（`GET /api/bots/{id}/stars/transactions`）。
pub async fn list_bot_star_transactions_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Query(query): Query<BotStarsTransactionsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let ledger = fetch_bot_star_transactions(
        &settings,
        &existing.token,
        query.offset.unwrap_or(0),
        query.limit.unwrap_or(50),
    )
    .await
    .map_err(|e| {
        maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
        e
    })?;
    Ok(Json(json!({
        "ok": true,
        "ledger": ledger,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotStarsRefundReq {
    pub user_id: i64,
    #[serde(default)]
    pub telegram_payment_charge_id: String,
}

/// 通过官方 `refundStarPayment` 向买家原路退还指定 Telegram Stars 订单（`POST /api/bots/{id}/stars/refund`）。
pub async fn refund_bot_star_payment_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotStarsRefundReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let cid = validate_bot_stars_refund(req.user_id, &req.telegram_payment_charge_id)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    refund_bot_star_payment(&settings, &existing.token, req.user_id, &cid)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    BotRunnerManager::global().record_event(BotActivityEvent {
        id: uuid::Uuid::new_v4().to_string(),
        bot_id: existing.id.clone(),
        direction: "out".to_string(),
        kind: "payment".to_string(),
        chat_id: req.user_id,
        message_id: 0,
        thread_id: 0,
        group_chat_id: 0,
        sender_user_id: req.user_id,
        chat_type: "private".to_string(),
        sender_name: format!("User {}", req.user_id),
        username: String::new(),
        text: format!("已原路退还 Stars 订单 #{cid}"),
        note: "Stars 订单退款 (refundStarPayment)".to_string(),
        created_at: now_str(),
        ..Default::default()
    });
    state.tasks.append_audit_log(
        "-",
        "Bot Stars 订单退款",
        "成功",
        &format!("{} -> User {} (charge={cid})", existing.display_label(), req.user_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "user_id": req.user_id,
        "telegram_payment_charge_id": cid,
        "message": "已成功向买家原路退还 Telegram Stars",
    })))
}

/// 自托管 Telegram Bot HTTPS Webhook 实时推送接收端点（`POST /api/webhooks/telegram-bot/{bot_id}`）：
/// - 公开给 Telegram 官方回调服务器，不依赖管理面板 JWT；
/// - 先完成 `bot_id` 合法性与常量时间 `X-Telegram-Bot-Api-Secret-Token` 验签，再解析 JSON 载荷（防未鉴权大/畸形 JSON CPU 与堆内存消耗）；
/// - 秒级返回 `200 OK` 并在后台协程复用完整自动化引擎处理（自动回复/内联卡片/入群审批/防广告/强关/Stars 结账发货/AI 知识库）。
pub async fn receive_telegram_bot_webhook_handler(
    State(state): State<AppState>,
    Path(bot_id): Path<String>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> AppResult<Json<serde_json::Value>> {
    let bid = bot_id.trim();
    if bid.is_empty() || bid.len() > 80 {
        return Err(AppError::forbidden("Webhook 密钥校验未通过"));
    }
    let storage_lookup = Arc::clone(&state.storage);
    let bid_owned = bid.to_string();
    let lookup = tokio::task::spawn_blocking(
        move || -> AppResult<Option<(ManagedBotRecord, AppSettings)>> {
            let Some(bot) = storage_lookup.get_managed_bot(&bid_owned)? else {
                return Ok(None);
            };
            let settings = storage_lookup.get_settings().unwrap_or_default();
            Ok(Some((bot, settings)))
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("Webhook 读取托管配置失败: {e}")))??;
    let Some((bot, settings)) = lookup else {
        return Err(AppError::forbidden("Webhook 密钥校验未通过"));
    };
    let provided_secret = headers
        .get("x-telegram-bot-api-secret-token")
        .and_then(|v| v.to_str().ok());
    if bot.webhook_url.trim().is_empty()
        || !verify_bot_webhook_secret(&bot.webhook_secret, provided_secret)
    {
        return Err(AppError::forbidden("Webhook 密钥校验未通过"));
    }
    let update: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|_| AppError::bad_request("无效的 Telegram Update JSON 载荷"))?;
    if !update.is_object() {
        return Err(AppError::bad_request("无效的 Telegram Update JSON 载荷"));
    }
    if is_harmless_webhook_probe(&update) {
        return Ok(Json(json!({
            "ok": true,
            "probe": true,
            "bot_id": bot.id,
            "secret_verified": true,
        })));
    }
    if bot.token.trim().is_empty() || bot.status == "Token异常" {
        return Ok(Json(json!({
            "ok": true,
            "ignored": "token_unavailable",
        })));
    }
    let Some(pending_guard) =
        try_reserve_bot_webhook_slot(&BOT_WEBHOOK_PENDING, BOT_WEBHOOK_MAX_PENDING)
    else {
        return Err(AppError::too_many_requests(
            "Webhook 异步处理队列繁忙，请稍后重试",
        ));
    };
    let storage = Arc::clone(&state.storage);
    let cancel = state.shutdown_cancel.clone();
    let sem = Arc::clone(&BOT_WEBHOOK_SEMAPHORE);
    tokio::spawn(async move {
        let _pending_guard = pending_guard;
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            p = sem.acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return,
            }
        };
        let _permit = permit;
        process_bot_updates_batch_with_mode(&storage, &bot, &settings, &[update], &cancel, true)
            .await;
    });
    Ok(Json(json!({ "ok": true })))
}

/// 通过 `multipart/form-data` 上传本地图片直发或广播图文消息（`POST /api/bots/{id}/send-photo`）：
/// 广播模式下仅首条上传原图并自动复用 Telegram 返回的 `file_id` 极速群发其余订阅者！
pub async fn send_bot_local_photo_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    mut multipart: axum::extract::Multipart,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let mut mode = "single".to_string();
    let mut chat_id = String::new();
    let mut scope = "all".to_string();
    let mut campaign_filter = String::new();
    let mut tag_filter = String::new();
    let mut chat_ids_filter: Vec<i64> = Vec::new();
    let mut caption = String::new();
    let mut parse_mode = "html".to_string();
    let mut inline_buttons_raw = String::new();
    let mut disable_notification = false;
    let mut protect_content = false;
    let mut pin_after_send = false;
    let mut has_spoiler = false;
    let mut auto_delete_after_mins = 0u64;
    let mut delay_ms = 80u64;
    let mut photo_bytes: Option<Vec<u8>> = None;
    let mut photo_filename = "photo.jpg".to_string();
    let mut photo_ct = "image/jpeg".to_string();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传解析失败: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        if field.file_name().is_some() || name == "file" || name == "photo" {
            if let Some(fname) = field.file_name() {
                photo_filename = sanitize_bot_upload_filename(fname, "photo.jpg");
            }
            if let Some(ct) = field.content_type() {
                let safe_ct = sanitize_bot_upload_content_type(ct, "image/jpeg");
                if safe_ct.starts_with("image/") {
                    photo_ct = safe_ct;
                }
            }
            let bytes = field
                .bytes()
                .await
                .map_err(|e| AppError::bad_request(format!("读取上传图片失败: {e}")))?;
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > 10 * 1024 * 1024 {
                return Err(AppError::bad_request("上传图片不能超过 10 MB"));
            }
            // 安全解码校验图片合法性（防非图片或解压炸弹）
            let check_bytes = bytes.to_vec();
            tokio::task::spawn_blocking(move || {
                crate::telegram::account_ops::decode_image_safely(&check_bytes).map(|_| ())
            })
            .await
            .map_err(|e| AppError::internal(format!("校验图片线程异常: {e}")))??;
            photo_bytes = Some(bytes.to_vec());
        } else {
            let txt = field
                .text()
                .await
                .map_err(|e| AppError::bad_request(format!("表单字段「{name}」读取失败: {e}")))?;
            match name.as_str() {
                "mode" => mode = txt.trim().to_ascii_lowercase(),
                "chat_id" => chat_id = txt.trim().to_string(),
                "scope" => scope = txt.trim().to_ascii_lowercase(),
                "campaign_filter" => campaign_filter = txt.trim().to_string(),
                "tag_filter" => tag_filter = txt.trim().to_string(),
                "chat_ids" => {
                    chat_ids_filter = parse_multipart_bot_chat_ids(&txt)?;
                }
                "text" | "caption" => caption = txt,
                "parse_mode" => parse_mode = txt.trim().to_string(),
                "inline_buttons" => inline_buttons_raw = txt,
                "disable_notification" => {
                    disable_notification = matches!(txt.trim().to_ascii_lowercase().as_str(), "1" | "true");
                }
                "protect_content" => {
                    protect_content = matches!(txt.trim().to_ascii_lowercase().as_str(), "1" | "true");
                }
                "pin_after_send" => {
                    pin_after_send = matches!(txt.trim().to_ascii_lowercase().as_str(), "1" | "true");
                }
                "has_spoiler" => {
                    has_spoiler = matches!(txt.trim().to_ascii_lowercase().as_str(), "1" | "true");
                }
                "auto_delete_after_mins" => {
                    if let Ok(v) = txt.trim().parse::<u64>() {
                        auto_delete_after_mins = v.min(1440);
                    }
                }
                "delay_ms" => {
                    if let Ok(v) = txt.trim().parse::<u64>() {
                        delay_ms = v.clamp(50, 5000);
                    }
                }
                _ => {}
            }
        }
    }

    let delivery_mode = validate_bot_delivery_mode(&mode)?;
    let parse_mode = normalize_bot_inbox_parse_mode(&parse_mode)?.to_string();
    let raw_photo = photo_bytes.ok_or_else(|| AppError::bad_request("请上传 PNG / JPG / WebP / GIF 图片文件"))?;
    if caption.trim().encode_utf16().count() > 1024 {
        return Err(AppError::bad_request(
            "图片配文（Caption）超过 Telegram 1024 字符单位上限",
        ));
    }
    let parsed_btns: Vec<Vec<BotInlineButton>> = if inline_buttons_raw.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(&inline_buttons_raw)
            .map_err(|e| AppError::bad_request(format!("内联按钮格式错误: {e}")))?
    };
    let clean_buttons = validate_inline_buttons(&parsed_btns)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;

    if delivery_mode != "broadcast" {
        if chat_id.is_empty() {
            return Err(AppError::bad_request("请输入目标 Chat ID 或公开 @频道名"));
        }
        let (msg_id, _) = send_bot_photo_bytes_ext(
            &settings,
            &existing.token,
            &chat_id,
            &caption,
            &parse_mode,
            &clean_buttons,
            disable_notification,
            protect_content,
            has_spoiler,
            &photo_filename,
            &photo_ct,
            &raw_photo,
        )
        .await
        .map_err(|err| handle_single_bot_send_error(&state.storage, &existing.id, &chat_id, err))?;
        let pinned = if pin_after_send && msg_id > 0 {
            pin_bot_chat_message(&settings, &existing.token, &chat_id, msg_id)
                .await
                .is_ok()
        } else {
            false
        };
        if auto_delete_after_mins > 0 && msg_id > 0 {
            crate::scheduler::enqueue_pending_bot_auto_delete(
                &state.storage,
                crate::scheduler::PendingBotAutoDelete {
                    bot_id: existing.id.clone(),
                    chat_target: chat_id.clone(),
                    message_id: msg_id,
                    delete_at_ts: chrono::Utc::now().timestamp()
                        + (auto_delete_after_mins as i64) * 60,
                    retry_count: 0,
                },
            );
        }
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(1);
            b.updated_at = now_str();
        });
        let (parsed_cid_str, parsed_tid) = parse_bot_chat_target_and_thread(&chat_id);
        let parsed_cid_num = parsed_cid_str.parse::<i64>().unwrap_or(0);
        if parsed_cid_num != 0 {
            let _ = state.storage.mark_bot_chat_read(&existing.id, parsed_cid_num);
            let (resolved_title, resolved_uname) = resolve_bot_subscriber_identity(
                &state.storage,
                &existing.id,
                parsed_cid_num,
                &chat_id,
            );
            let _ = state.storage.append_bot_chat_message(
                crate::models::BotChatMessageRecord {
                    id: format!("bcm_{}", uuid::Uuid::new_v4().simple()),
                    bot_id: existing.id.clone(),
                    chat_id: parsed_cid_num,
                    chat_title: resolved_title,
                    username: resolved_uname,
                    direction: "out".to_string(),
                    sender_name: principal.username.clone(),
                    kind: "agent_reply".to_string(),
                    text: caption.chars().take(1000).collect(),
                    media_label: format!("图片: {photo_filename}"),
                    tg_message_id: if msg_id > 0 { Some(msg_id) } else { None },
                    read: true,
                    created_at: now_str(),
                },
            );
        }
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "agent_reply".to_string(),
            chat_id: parsed_cid_num,
            message_id: msg_id,
            thread_id: parsed_tid.unwrap_or(0),
            group_chat_id: 0,
            sender_user_id: 0,
            chat_type: "photo".to_string(),
            sender_name: chat_id.clone(),
            username: String::new(),
            text: format!(
                "[本地图片: {photo_filename}{}] {}",
                if has_spoiler { " · 剧透" } else { "" },
                caption.chars().take(300).collect::<String>()
            ),
            note: format!("本地传图推送 (msg #{msg_id})"),
            created_at: now_str(),
            ..Default::default()
        });
        state.tasks.append_audit_log(
            "-",
            "Bot 本地传图推送",
            "成功",
            &format!("{} -> {chat_id} (msg #{msg_id})", existing.display_label()),
            &principal.username,
        );
        return Ok(Json(json!({
            "ok": true,
            "mode": "single",
            "message_id": msg_id,
            "pinned": pinned,
            "auto_delete_after_mins": auto_delete_after_mins,
        })));
    }

    // 广播模式：首条 multipart 上传获取 Telegram file_id，后续全部直接复用 file_id 极速群发
    let (clean_scope, clean_tag_filter) =
        validate_bot_broadcast_filters(&scope, Some(tag_filter.as_str()))?;
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &clean_scope,
        Some(campaign_filter.as_str()),
        clean_tag_filter.as_deref(),
        Some(&chat_ids_filter),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request("当前筛选范围下没有活跃可发送的订阅者或群组"));
    }

    let delay = Duration::from_millis(delay_ms);
    let total = targets.len();
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
    let mut cached_file_id: Option<String> = None;
    let mut failed_chat_ids: Vec<i64> = Vec::new();
    let mut sample_errors: Vec<String> = Vec::new();

    for (idx, sub) in targets.into_iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        if idx > 0 {
            tokio::select! {
                biased;
                _ = state.shutdown_cancel.cancelled() => break,
                _ = tokio::time::sleep(delay) => {}
            }
        }
        let rendered = crate::telegram::bot_ops::render_bot_reply_template_with_context_for_mode(
            &caption,
            &sub.title,
            &sub.username,
            sub.chat_id,
            &existing.name,
            &sub.start_param,
            "",
            &parse_mode,
        );
        let rendered_btns = crate::telegram::bot_ops::render_bot_rule_inline_buttons(
            &clean_buttons,
            &sub.title,
            &sub.username,
            sub.chat_id,
            &existing.name,
            &sub.start_param,
            "",
        );
        let Some((res, effective_chat_id)) = send_bot_to_subscriber_resilient(
            &state.shutdown_cancel,
            &state.storage,
            &existing.id,
            sub.chat_id,
            |target_chat_str| {
                let settings_c = settings.clone();
                let token_c = existing.token.clone();
                let cached_fid_c = cached_file_id.clone();
                let rendered_c = rendered.clone();
                let parse_mode_c = parse_mode.clone();
                let rendered_btns_c = rendered_btns.clone();
                let photo_filename_c = photo_filename.clone();
                let photo_ct_c = photo_ct.clone();
                let raw_photo_c = raw_photo.clone();
                async move {
                    if let Some(ref fid) = cached_fid_c {
                        send_bot_photo_file_id(
                            &settings_c,
                            &token_c,
                            &target_chat_str,
                            fid,
                            &rendered_c,
                            &parse_mode_c,
                            &rendered_btns_c,
                            disable_notification,
                            protect_content,
                            has_spoiler,
                        )
                        .await
                        .map(|mid| (mid, None))
                    } else {
                        send_bot_photo_bytes_ext(
                            &settings_c,
                            &token_c,
                            &target_chat_str,
                            &rendered_c,
                            &parse_mode_c,
                            &rendered_btns_c,
                            disable_notification,
                            protect_content,
                            has_spoiler,
                            &photo_filename_c,
                            &photo_ct_c,
                            &raw_photo_c,
                        )
                        .await
                    }
                }
            },
        )
        .await
        else {
            break;
        };
        let target_chat_str = effective_chat_id.to_string();
        match res {
            Ok((mid, fid_opt)) => {
                if cached_file_id.is_none() && fid_opt.is_some() {
                    cached_file_id = fid_opt;
                }
                sent += 1;
                if auto_delete_after_mins > 0 && mid > 0 {
                    crate::scheduler::enqueue_pending_bot_auto_delete(
                        &state.storage,
                        crate::scheduler::PendingBotAutoDelete {
                            bot_id: existing.id.clone(),
                            chat_target: target_chat_str.clone(),
                            message_id: mid,
                            delete_at_ts: chrono::Utc::now().timestamp()
                                + (auto_delete_after_mins as i64) * 60,
                            retry_count: 0,
                        },
                    );
                }
                if pin_after_send && sub.chat_type != "private" && mid > 0 {
                    let _ = pin_bot_chat_message(
                        &settings,
                        &existing.token,
                        &target_chat_str,
                        mid,
                    )
                    .await;
                }
            }
            Err(err) => {
                failed += 1;
                push_retryable_failed_chat(&mut failed_chat_ids, err.code, effective_chat_id);
                if err.code == 401 {
                    mark_bot_token_unauthorized(&state.storage, &existing.id, &err.description);
                    if sample_errors.len() < 10 {
                        sample_errors.push(format!("Bot Token 已失效 (401)，已中止剩余广播: {}", err.description));
                    }
                    break;
                } else if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, effective_chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    if !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_secs(wait)).await
                    {
                        break;
                    }
                }
                if sample_errors.len() < 10 {
                    sample_errors.push(format!("{} ({}): {}", sub.title, effective_chat_id, err.description));
                }
            }
        }
    }

    if sent > 0 {
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(sent as u64);
            b.updated_at = now_str();
        });
    }
    state.tasks.append_audit_log(
        "-",
        "Bot 本地传图批量广播",
        if sent > 0 { "成功" } else { "失败" },
        &format!(
            "{} · 目标 {total} / 成功 {sent} / 失败 {failed}（新标拉黑 {blocked_newly}）",
            existing.display_label()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "mode": "broadcast",
        "total": total,
        "sent": sent,
        "failed": failed,
        "blocked_newly": blocked_newly,
        "failed_chat_ids": failed_chat_ids,
        "reused_file_id": cached_file_id.is_some(),
        "errors": sample_errors,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct MatrixBotBroadcastReq {
    /// 参与本次矩阵协同广播的 Bot ID 列表（可与 `bot_tags` 二选一或并集，总计 1–50 个）
    #[serde(default)]
    pub bot_ids: Vec<String>,
    /// 可选：按 Bot 分组标签动态匹配参与广播的 Bot（如 `["海外出海", "客服组"]`）
    #[serde(default)]
    pub bot_tags: Vec<String>,
    /// `"all"` | `"private"` | `"groups"`
    #[serde(default)]
    pub scope: String,
    /// 可选：按 Deep-Link 首触推广渠道参数精准筛选（`"__direct__"` 仅推自然无深链用户）
    #[serde(default)]
    pub campaign_filter: Option<String>,
    /// 可选：按订阅者分群业务标签精准筛选
    #[serde(default)]
    pub tag_filter: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub parse_mode: String,
    #[serde(default)]
    pub photo_url: Option<String>,
    #[serde(default)]
    pub inline_buttons: Vec<Vec<BotInlineButton>>,
    #[serde(default)]
    pub disable_web_page_preview: bool,
    #[serde(default)]
    pub disable_notification: bool,
    #[serde(default)]
    pub protect_content: bool,
    #[serde(default)]
    pub has_spoiler: bool,
    /// 可选：Telegram Bot API 7.4+ 私聊全屏动效 ID（群组/频道目标自动忽略）
    #[serde(default)]
    pub message_effect_id: Option<String>,
    #[serde(default)]
    pub pin_after_send: bool,
    /// 可选：发后定时自动撤回（分钟，1–1440；持久化队列跨容器重启生效）
    #[serde(default)]
    pub auto_delete_after_mins: Option<u64>,
    /// 可选：底部常驻快捷键盘控制（`none` / `persistent` 推送各 Bot 常驻菜单 / `remove` 移除旧键盘；与内联按钮互斥，自动跳过频道目标）
    #[serde(default)]
    pub keyboard_mode: String,
    /// 单条推送间隔毫秒（50..=5000，默认 80ms）
    #[serde(default)]
    pub delay_ms: Option<u64>,
    /// 单个 Bot 单次最多推送目标数（1..=5000，默认 200）
    #[serde(default)]
    pub max_targets_per_bot: Option<usize>,
    /// 跨 Bot 全局受众去重：同一用户/群聊被前面 Bot 成功触达后后续 Bot 自动跳过（前置 Bot 403/失败时自动由后续 Bot 补发）
    #[serde(default)]
    pub dedup_across_bots: bool,
}

/// 跨多 Bot 矩阵一键协同广播（`POST /api/bots/matrix-broadcast`）：
/// 将同一套富文本/配图/内联 CTA 按钮活动并发/依次投递到多个勾选 Bot 各自的活跃订阅者与群组，返回分 Bot 战报。
pub async fn matrix_broadcast_bots_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<MatrixBotBroadcastReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.bot_ids.len() > 500 {
        return Err(AppError::bad_request("单次协同广播最多提交 500 个 Bot ID"));
    }
    if req.bot_tags.len() > 100 {
        return Err(AppError::bad_request("单次协同广播最多提交 100 个 Bot 分组标签"));
    }
    let mut selected_ids = Vec::new();
    let mut seen = HashSet::new();
    for raw in &req.bot_ids {
        let id = raw.trim();
        if !id.is_empty() && seen.insert(id.to_string()) {
            selected_ids.push(id.to_string());
        }
    }
    if !req.bot_ids.is_empty() && selected_ids.is_empty() {
        return Err(AppError::bad_request("bot_ids 不能全部为空白字符串"));
    }
    let wanted_tags: HashSet<String> = req
        .bot_tags
        .iter()
        .map(|t| {
            t.trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|t| !t.is_empty())
        .collect();
    if !req.bot_tags.is_empty() && wanted_tags.is_empty() {
        return Err(AppError::bad_request(
            "bot_tags 不能全部为空白、纯 # 或控制字符",
        ));
    }
    if !wanted_tags.is_empty() {
        for b in state.storage.list_managed_bots()? {
            if !principal_allows_bot(&principal, &b) {
                continue;
            }
            if b.tags.iter().any(|t| {
                wanted_tags.contains(
                    &t.trim()
                        .trim_start_matches('#')
                        .trim()
                        .to_ascii_lowercase(),
                )
            }) && seen.insert(b.id.clone())
            {
                selected_ids.push(b.id);
            }
        }
    }
    if selected_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个参与协同广播的 Bot 或有效的 Bot 分组标签"));
    }
    if selected_ids.len() > 50 {
        return Err(AppError::bad_request("单次跨 Bot 协同广播最多选择 50 个 Bot"));
    }

    validate_bot_text_and_photo_url(
        &req.text,
        req.photo_url.as_deref(),
        "请输入协同广播正文或填写配图 URL",
    )?;
    let clean_buttons = validate_inline_buttons(&req.inline_buttons)?;
    let kb_mode_norm = validate_bot_keyboard_mode_for_batch(&req.keyboard_mode, &clean_buttons)?;

    let mut authorized_bots = Vec::new();
    for bid in &selected_ids {
        let bot = load_authorized_bot(&state, &principal, bid)?;
        authorized_bots.push(bot);
    }
    if authorized_bots
        .iter()
        .all(|b| b.status == "Token异常" || b.token.trim().is_empty())
    {
        return Err(AppError::bad_request(
            "所选 Bot 的 Token 均处于异常/吊销状态，请先更换有效 Token 或点击「同步状态」恢复后再发起协同广播",
        ));
    }

    let (scope, clean_tag_filter) =
        validate_bot_broadcast_filters(&req.scope, req.tag_filter.as_deref())?;
    let delay = Duration::from_millis(req.delay_ms.unwrap_or(80).clamp(50, 5000));
    let cap_per_bot = req
        .max_targets_per_bot
        .unwrap_or(200)
        .clamp(1, crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT);
    let settings = state.storage.get_settings()?;

    let mut total_targets = 0usize;
    let mut total_sent = 0usize;
    let mut total_failed = 0usize;
    let mut total_blocked_newly = 0usize;
    let mut total_dedup_skipped = 0usize;
    let mut bots_with_targets = 0usize;
    let mut globally_delivered: HashSet<i64> = HashSet::new();
    let mut per_bot_reports: Vec<serde_json::Value> = Vec::with_capacity(authorized_bots.len());

    for bot in authorized_bots {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
            state.storage.list_bot_subscribers(&bot.id)?,
            &scope,
            req.campaign_filter.as_deref(),
            clean_tag_filter.as_deref(),
            None,
        )
        .into_iter()
        .take(cap_per_bot)
        .collect();

        let bot_total = targets.len();
        if bot_total > 0 {
            bots_with_targets += 1;
        }
        if bot.status == "Token异常" || bot.token.trim().is_empty() {
            total_targets += bot_total;
            total_failed += bot_total;
            per_bot_reports.push(json!({
                "bot_id": bot.id,
                "bot_label": bot.display_label(),
                "total": bot_total,
                "sent": 0,
                "failed": bot_total,
                "blocked_newly": 0,
                "dedup_skipped": 0,
                "skipped_revoked": true,
                "errors": ["Bot Token 当前处于异常/吊销状态，已自动跳过，请先更换有效 Token 或同步状态"],
            }));
            continue;
        }
        let mut bot_sent = 0usize;
        let mut bot_failed = 0usize;
        let mut bot_blocked = 0usize;
        let mut bot_dedup_skipped = 0usize;
        let mut bot_attempted = 0usize;
        let mut bot_errors: Vec<String> = Vec::new();

        for sub in targets {
            if state.shutdown_cancel.is_cancelled() {
                break;
            }
            if should_skip_matrix_broadcast_duplicate(
                req.dedup_across_bots,
                &globally_delivered,
                sub.chat_id,
            ) {
                bot_dedup_skipped += 1;
                continue;
            }
            if bot_attempted > 0 {
                tokio::select! {
                    biased;
                    _ = state.shutdown_cancel.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            bot_attempted += 1;
            let rendered =
                crate::telegram::bot_ops::render_bot_reply_template_with_context_for_mode(
                    &req.text,
                    &sub.title,
                    &sub.username,
                    sub.chat_id,
                    &bot.name,
                    &sub.start_param,
                    "",
                    &req.parse_mode,
                );
            let rendered_btns = crate::telegram::bot_ops::render_bot_rule_inline_buttons(
                &clean_buttons,
                &sub.title,
                &sub.username,
                sub.chat_id,
                &bot.name,
                &sub.start_param,
                "",
            );
            let per_target_markup = resolve_multi_bot_target_reply_markup(
                &rendered_btns,
                &kb_mode_norm,
                &bot,
                &sub.chat_type,
            );
            let Some((send_res, effective_chat_id)) = send_bot_to_subscriber_resilient(
                &state.shutdown_cancel,
                &state.storage,
                &bot.id,
                sub.chat_id,
                |target_str| {
                    let settings_c = settings.clone();
                    let token_c = bot.token.clone();
                    let rendered_c = rendered.clone();
                    let parse_mode_c = req.parse_mode.clone();
                    let photo_c = req.photo_url.clone();
                    let markup_c = per_target_markup.clone();
                    let effect_c = req.message_effect_id.clone();
                    let disable_preview = req.disable_web_page_preview;
                    let disable_notify = req.disable_notification;
                    let protect = req.protect_content;
                    let spoiler = req.has_spoiler;
                    async move {
                        send_bot_message_full_with_effect(
                            &settings_c,
                            &token_c,
                            &target_str,
                            &rendered_c,
                            &parse_mode_c,
                            photo_c.as_deref(),
                            markup_c,
                            disable_preview,
                            disable_notify,
                            protect,
                            None,
                            spoiler,
                            effect_c.as_deref(),
                        )
                        .await
                    }
                },
            )
            .await
            else {
                break;
            };
            let target_chat_str = effective_chat_id.to_string();
            match send_res {
                Ok(mid) => {
                    bot_sent += 1;
                    if req.dedup_across_bots {
                        if sub.chat_id != 0 {
                            globally_delivered.insert(sub.chat_id);
                        }
                        if effective_chat_id != 0 {
                            globally_delivered.insert(effective_chat_id);
                        }
                    }
                    let auto_del_mins = req.auto_delete_after_mins.unwrap_or(0).min(1440);
                    if auto_del_mins > 0 && mid > 0 {
                        crate::scheduler::enqueue_pending_bot_auto_delete(
                            &state.storage,
                            crate::scheduler::PendingBotAutoDelete {
                                bot_id: bot.id.clone(),
                                chat_target: target_chat_str.clone(),
                                message_id: mid,
                                delete_at_ts: chrono::Utc::now().timestamp()
                                    + (auto_del_mins as i64) * 60,
                                retry_count: 0,
                            },
                        );
                    }
                    if req.pin_after_send && sub.chat_type != "private" && mid > 0 {
                        let _ = pin_bot_chat_message(
                            &settings,
                            &bot.token,
                            &target_chat_str,
                            mid,
                        )
                        .await;
                    }
                }
                Err(err) => {
                    bot_failed += 1;
                    if err.code == 401 {
                        mark_bot_token_unauthorized(&state.storage, &bot.id, &err.description);
                        if bot_errors.len() < 5 {
                            bot_errors.push(format!("Bot Token 已失效 (401)，已跳过该 Bot 剩余目标: {}", err.description));
                        }
                        break;
                    } else if err.code == 403 {
                        bot_blocked += 1;
                        let _ = state
                            .storage
                            .mark_bot_subscriber_blocked(&bot.id, effective_chat_id, true);
                    } else if err.code == 429 {
                        let wait = err.retry_after.unwrap_or(3).min(15);
                        if !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_secs(wait))
                            .await
                        {
                            break;
                        }
                    }
                    if bot_errors.len() < 5 {
                        bot_errors.push(format!("{} ({}): {}", sub.title, effective_chat_id, err.description));
                    }
                }
            }
        }

        if bot_sent > 0 {
            let _ = state.storage.update_managed_bot_in_place(&bot.id, |b| {
                b.total_sent = b.total_sent.saturating_add(bot_sent as u64);
                b.updated_at = now_str();
            });
        }
        if bot_sent > 0 || bot_failed > 0 {
            BotRunnerManager::global().record_event(BotActivityEvent {
                id: uuid::Uuid::new_v4().to_string(),
                bot_id: bot.id.clone(),
                direction: "out".to_string(),
                kind: "manual".to_string(),
                chat_id: 0,
                message_id: 0,
                thread_id: 0,
                group_chat_id: 0,
                sender_user_id: 0,
                chat_type: "broadcast".to_string(),
                sender_name: "多 Bot 协同广播".to_string(),
                username: String::new(),
                text: req.text.chars().take(400).collect(),
                note: format!("矩阵协同投递：成功 {bot_sent} / 失败 {bot_failed}"),
                created_at: now_str(),
                ..Default::default()
            });
        }

        total_targets += bot_total;
        total_sent += bot_sent;
        total_failed += bot_failed;
        total_blocked_newly += bot_blocked;
        total_dedup_skipped += bot_dedup_skipped;
        per_bot_reports.push(json!({
            "bot_id": bot.id,
            "bot_label": bot.display_label(),
            "total": bot_total,
            "sent": bot_sent,
            "failed": bot_failed,
            "blocked_newly": bot_blocked,
            "dedup_skipped": bot_dedup_skipped,
            "errors": bot_errors,
        }));
    }

    if total_targets == 0 {
        return Err(AppError::bad_request(
            "所选 Bot 在当前目标范围下均暂无活跃可发送的订阅者或群组",
        ));
    }

    state.tasks.append_audit_log(
        "-",
        "多 Bot 协同广播",
        if total_sent > 0 { "成功" } else { "失败" },
        &format!(
            "{} 个 Bot · 总目标 {total_targets} / 成功 {total_sent} / 失败 {total_failed}（新标拉黑 {total_blocked_newly}{}）",
            per_bot_reports.len(),
            if total_dedup_skipped > 0 {
                format!("，跨 Bot 去重跳过 {total_dedup_skipped}")
            } else {
                String::new()
            }
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "bots_targeted": per_bot_reports.len(),
        "bots_with_targets": bots_with_targets,
        "total_targets": total_targets,
        "sent": total_sent,
        "failed": total_failed,
        "blocked_newly": total_blocked_newly,
        "dedup_skipped": total_dedup_skipped,
        "per_bot": per_bot_reports,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotSendPollReq {
    /// `"single"` | `"broadcast"`
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub chat_id: String,
    /// `"all"` | `"private"` | `"groups"`（广播模式生效）
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub campaign_filter: Option<String>,
    #[serde(default)]
    pub tag_filter: Option<String>,
    #[serde(default)]
    pub chat_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub delay_ms: Option<u64>,
    #[serde(flatten)]
    pub poll: BotPollConfig,
}

/// 通过指定 Bot 发送原生投票或有奖测验（`POST /api/bots/{id}/send-poll`，支持单发与批量广播）。
pub async fn send_bot_poll_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotSendPollReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let mode = validate_bot_delivery_mode(&req.mode)?;
    let settings = state.storage.get_settings()?;

    if mode != "broadcast" {
        let target = req.chat_id.trim();
        let (parsed_poll_chat, parsed_poll_tid) = parse_bot_chat_target_and_thread(target);
        let _ = validate_and_build_bot_poll_payload(target, &req.poll)?;
        ensure_bot_token_usable(&existing)?;
        let msg_id = send_bot_poll(&settings, &existing.token, target, &req.poll)
            .await
            .map_err(|err| handle_single_bot_send_error(&state.storage, &existing.id, target, err))?;
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(1);
            b.updated_at = now_str();
        });
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "manual".to_string(),
            chat_id: parsed_poll_chat.parse::<i64>().unwrap_or(0),
            message_id: msg_id,
            thread_id: parsed_poll_tid.unwrap_or(0),
            group_chat_id: 0,
            sender_user_id: 0,
            chat_type: "poll".to_string(),
            sender_name: target.to_string(),
            username: String::new(),
            text: format!("[投票] {}", req.poll.question.trim()),
            note: format!("原生投票推送 (msg #{msg_id})"),
            created_at: now_str(),
            ..Default::default()
        });
        state.tasks.append_audit_log(
            "-",
            "Bot 发起原生投票",
            "成功",
            &format!("{} -> {target} (msg #{msg_id})", existing.display_label()),
            &principal.username,
        );
        return Ok(Json(json!({
            "ok": true,
            "mode": "single",
            "message_id": msg_id,
        })));
    }

    // 广播前先预校验投票问题与选项合法性
    let _ = validate_and_build_bot_poll_payload("1", &req.poll)?;
    let (scope, clean_tag_filter) =
        validate_bot_broadcast_filters(&req.scope, req.tag_filter.as_deref())?;
    let clean_chat_ids = validate_optional_bot_chat_ids_filter(req.chat_ids.as_deref())?;
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        req.campaign_filter.as_deref(),
        clean_tag_filter.as_deref(),
        clean_chat_ids.as_deref(),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前筛选范围下没有活跃可发送投票的订阅者或群组",
        ));
    }
    ensure_bot_token_usable(&existing)?;

    let delay = Duration::from_millis(req.delay_ms.unwrap_or(100).clamp(50, 5000));
    let total = targets.len();
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
    let mut failed_chat_ids: Vec<i64> = Vec::new();
    let mut sample_errors: Vec<String> = Vec::new();

    for (idx, sub) in targets.into_iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        if idx > 0 {
            tokio::select! {
                biased;
                _ = state.shutdown_cancel.cancelled() => break,
                _ = tokio::time::sleep(delay) => {}
            }
        }
        let Some((poll_res, effective_chat_id)) = send_bot_to_subscriber_resilient(
            &state.shutdown_cancel,
            &state.storage,
            &existing.id,
            sub.chat_id,
            |target_chat_str| {
                let settings_c = settings.clone();
                let token_c = existing.token.clone();
                let poll_c = req.poll.clone();
                async move {
                    send_bot_poll(&settings_c, &token_c, &target_chat_str, &poll_c).await
                }
            },
        )
        .await
        else {
            break;
        };
        match poll_res {
            Ok(_) => sent += 1,
            Err(err) => {
                failed += 1;
                push_retryable_failed_chat(&mut failed_chat_ids, err.code, effective_chat_id);
                if err.code == 401 {
                    mark_bot_token_unauthorized(&state.storage, &existing.id, &err.description);
                    if sample_errors.len() < 10 {
                        sample_errors.push(format!("Bot Token 已失效 (401)，已中止剩余投票广播: {}", err.description));
                    }
                    break;
                } else if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, effective_chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    if !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_secs(wait)).await
                    {
                        break;
                    }
                }
                if sample_errors.len() < 10 {
                    sample_errors.push(format!("{} ({}): {}", sub.title, effective_chat_id, err.description));
                }
            }
        }
    }

    if sent > 0 {
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(sent as u64);
            b.updated_at = now_str();
        });
    }
    state.tasks.append_audit_log(
        "-",
        "Bot 批量广播投票",
        if sent > 0 { "成功" } else { "失败" },
        &format!(
            "{} · 目标 {total} / 成功 {sent} / 失败 {failed}",
            existing.display_label()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "mode": "broadcast",
        "total": total,
        "sent": sent,
        "failed": failed,
        "blocked_newly": blocked_newly,
        "failed_chat_ids": failed_chat_ids,
        "errors": sample_errors,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotChatActionReq {
    pub chat_id: i64,
    /// `"member_count"` | `"create_invite"` | `"leave"` | `"refresh"` | `"mute_1h"` | `"mute_24h"` | `"ban_member"` | `"unban_member"`
    pub action: String,
    #[serde(default)]
    pub invite_name: Option<String>,
    #[serde(default)]
    pub member_limit: Option<u32>,
    #[serde(default)]
    pub creates_join_request: bool,
    #[serde(default)]
    pub expire_seconds: Option<u64>,
    /// `leave` 时是否同步从目录移除该记录（默认仅标红 `blocked = true`）
    #[serde(default)]
    pub remove_record: bool,
    /// 群成员执法动作（`mute_1h` / `mute_24h` / `ban_member` / `unban_member`）的目标成员 User ID
    #[serde(default)]
    pub user_id: Option<i64>,
    /// `set_title` 时的群组/频道新标题（1–128 字）
    #[serde(default)]
    pub title: Option<String>,
    /// `set_description` 时的群组/频道新简介（0–255 字）
    #[serde(default)]
    pub description: Option<String>,
    /// `create_subscription_invite` 时的包月 Stars 订阅价格（1–10000 XTR）
    #[serde(default)]
    pub subscription_price: Option<u32>,
    /// `create_subscription_invite` 时的自动续费周期秒数（默认 2592000 = 30 天）
    #[serde(default)]
    pub subscription_period: Option<u64>,
    /// `revoke_invite` 时要作废的泄露/旧邀请链接（如 `https://t.me/+...`）
    #[serde(default)]
    pub invite_link: Option<String>,
    /// `create_forum_topic` 时的子话题名称（1–128 字）
    #[serde(default)]
    pub topic_name: Option<String>,
    /// `create_forum_topic` 时的官方 6 色话题图标 RGB 值（可选）
    #[serde(default)]
    pub icon_color: Option<u32>,
    /// `close_forum_topic` / `reopen_forum_topic` / `delete_forum_topic` 时的子话题 ID
    #[serde(default)]
    pub message_thread_id: Option<i64>,
    /// `set_permissions` 时的全群发言权限预设：`"mute_all"` | `"text_only"` | `"allow_all"`
    #[serde(default)]
    pub permissions_preset: Option<String>,
}

/// 对 Bot 关联的群组/频道在线上传并更换居中裁切后的正方形头像（`POST /api/bots/{id}/chat-photo`，`setChatPhoto`）。
pub async fn set_bot_chat_photo_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    mut multipart: axum::extract::Multipart,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let mut chat_id: i64 = 0;
    let mut raw_photo: Option<Vec<u8>> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传表单解析失败: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        if field.file_name().is_some() || name == "file" || name == "photo" {
            let bytes = field
                .bytes()
                .await
                .map_err(|e| AppError::bad_request(format!("读取头像图片失败: {e}")))?;
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > 10 * 1024 * 1024 {
                return Err(AppError::bad_request("头像图片不能超过 10 MB"));
            }
            raw_photo = Some(bytes.to_vec());
        } else if name == "chat_id" {
            if let Ok(txt) = field.text().await {
                chat_id = txt.trim().parse::<i64>().unwrap_or(0);
            }
        }
    }

    if chat_id >= 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request(
            "请选择有效的目标群组或频道（负数 Chat ID）",
        ));
    }
    let raw = raw_photo.ok_or_else(|| AppError::bad_request("请选择要上传的群组/频道头像图片"))?;
    ensure_bot_token_usable(&existing)?;
    let jpeg = tokio::task::spawn_blocking(move || {
        crate::telegram::account_ops::process_avatar_square_jpeg(&raw)
    })
    .await
    .map_err(|e| AppError::internal(format!("头像裁切线程异常: {e}")))??;

    let settings = state.storage.get_settings()?;
    set_bot_chat_photo_bytes(&settings, &existing.token, chat_id, &jpeg)
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
    state.tasks.append_audit_log(
        "-",
        "Bot 更换群/频道头像",
        "成功",
        &format!("{} @ chat {chat_id}", existing.display_label()),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "chat_id": chat_id,
        "message": "已居中裁切并同步更换群组/频道头像",
    })))
}

/// 对 Bot 关联的群组/频道执行原生治理与群成员执法操作（`POST /api/bots/{id}/chat-action`）。
pub async fn bot_chat_action_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotChatActionReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let norm = validate_bot_chat_action_params_ext(
        req.chat_id,
        &req.action,
        req.invite_name.as_deref(),
        req.member_limit,
        req.creates_join_request,
        req.user_id,
    )?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let outcome = if norm == "list_admins" {
        fetch_bot_chat_administrators(&settings, &existing.token, req.chat_id)
            .await
            .map_err(|e| {
                maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
                e
            })?
    } else if norm == "set_permissions" {
        let out = perform_bot_set_chat_permissions(
            &settings,
            &existing.token,
            req.chat_id,
            req.permissions_preset.as_deref().unwrap_or(""),
        )
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
        state.tasks.append_audit_log(
            "-",
            "Bot 全群发言权限切换",
            "成功",
            &format!("{} @ chat {} -> {}", existing.display_label(), req.chat_id, out.message),
            &principal.username,
        );
        out
    } else if matches!(
        norm,
        "create_forum_topic" | "close_forum_topic" | "reopen_forum_topic" | "delete_forum_topic"
    ) {
        let out = perform_bot_forum_topic_action(
            &settings,
            &existing.token,
            req.chat_id,
            norm,
            req.topic_name.as_deref(),
            req.icon_color,
            req.message_thread_id,
        )
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
        state.tasks.append_audit_log(
            "-",
            "Bot 论坛话题管理",
            "成功",
            &format!("{} @ chat {} -> {}", existing.display_label(), req.chat_id, out.message),
            &principal.username,
        );
        out
    } else if norm == "revoke_invite" {
        let out = revoke_bot_chat_invite_link(
            &settings,
            &existing.token,
            req.chat_id,
            req.invite_link.as_deref().unwrap_or(""),
        )
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
        state.tasks.append_audit_log(
            "-",
            "Bot 作废群组/频道邀请链接",
            "成功",
            &format!("{} @ chat {} -> {}", existing.display_label(), req.chat_id, out.message),
            &principal.username,
        );
        out
    } else if norm == "create_subscription_invite" {
        let out = create_bot_subscription_invite_link(
            &settings,
            &existing.token,
            req.chat_id,
            req.invite_name.as_deref(),
            req.subscription_price,
            req.subscription_period,
        )
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
        state.tasks.append_audit_log(
            "-",
            "Bot 生成 Stars 订阅频道链接",
            "成功",
            &format!("{} @ chat {} -> {}", existing.display_label(), req.chat_id, out.message),
            &principal.username,
        );
        out
    } else if matches!(
        norm,
        "set_title" | "set_description" | "unpin_all" | "delete_photo"
    ) {
        let out = perform_bot_chat_governance(
            &settings,
            &existing.token,
            req.chat_id,
            norm,
            req.title.as_deref(),
            req.description.as_deref(),
        )
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?;
        if norm == "set_title" {
            if let Some(new_t) = req.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(mut sub) = state
                    .storage
                    .list_bot_subscribers(&existing.id)?
                    .into_iter()
                    .find(|s| s.chat_id == req.chat_id)
                {
                    sub.title = new_t.chars().take(120).collect();
                    let _ = state.storage.upsert_bot_subscriber(sub);
                }
            }
        }
        state.tasks.append_audit_log(
            "-",
            "Bot 群组治理",
            "成功",
            &format!("{} @ chat {} -> {}", existing.display_label(), req.chat_id, out.message),
            &principal.username,
        );
        out
    } else {
        let eff_user_id = if norm == "check_rights" {
            Some(crate::telegram::bot_ops::resolve_bot_user_id(
                existing.bot_user_id,
                &existing.token,
            ))
        } else {
            req.user_id
        };
        perform_bot_chat_action_ext(
            &settings,
            &existing.token,
            &existing.id,
            req.chat_id,
            norm,
            req.invite_name.as_deref(),
            req.member_limit,
            req.creates_join_request,
            req.expire_seconds,
            eff_user_id,
        )
        .await
        .map_err(|e| {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            e
        })?
    };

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
        state.tasks.append_audit_log(
            "-",
            "Bot 群成员管理执法",
            "成功",
            &format!(
                "{} @ chat {} -> {}",
                existing.display_label(),
                req.chat_id,
                outcome.message
            ),
            &principal.username,
        );
    } else if norm == "leave" {
        if req.remove_record {
            let _ = state.storage.delete_bot_subscriber(&existing.id, req.chat_id);
        } else {
            let _ = state
                .storage
                .mark_bot_subscriber_blocked(&existing.id, req.chat_id, true);
        }
        state.tasks.append_audit_log(
            "-",
            "Bot 退出群组/频道",
            "成功",
            &format!("{} <- chat_id {}", existing.display_label(), req.chat_id),
            &principal.username,
        );
    } else if norm == "create_invite" {
        state.tasks.append_audit_log(
            "-",
            "Bot 生成群组邀请链接",
            "成功",
            &format!("{} -> chat_id {}", existing.display_label(), req.chat_id),
            &principal.username,
        );
    } else if norm == "refresh" {
        if let Some(ref sub) = outcome.subscriber {
            let _ = state.storage.upsert_bot_subscriber(sub.clone());
        }
    }

    Ok(Json(json!({
        "ok": true,
        "result": outcome,
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct SyncBotSubscribersToCrmReq {
    /// 写入 CRM 线索池的业务标签（留空默认 `bot:<Bot用户名>`）
    #[serde(default)]
    pub tag: Option<String>,
    /// 初始 CRM 阶段：`"replied"`（默认）| `"new"` | `"contacted"`
    #[serde(default)]
    pub initial_status: Option<String>,
    /// 仅同步包含 `@username` 的私聊用户
    #[serde(default)]
    pub only_with_username: bool,
    /// 可选指定要同步的 `chat_id` 子集（留空表示该 Bot 全部活跃私聊订阅者）
    #[serde(default)]
    pub chat_ids: Vec<i64>,
    /// 可选按 Deep-Link 渠道参数 `start_param` 仅同步该渠道带来的订阅者
    #[serde(default)]
    pub campaign_filter: Option<String>,
    /// 可选按订阅者分群业务标签（如 `VIP询盘` / `Stars付费`）仅同步该分群人群
    #[serde(default)]
    pub tag_filter: Option<String>,
}

/// 将指定 Bot 收集到的活跃私聊订阅者一键沉淀到全局 CRM 线索池（`POST /api/bots/{id}/subscribers/sync-crm`），
/// 实现「Bot 公域引流获客 → CRM 线索池统一跟进/单号私聊/递进追单」闭环。
pub async fn sync_bot_subscribers_to_crm_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<SyncBotSubscribersToCrmReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let status = match req
        .initial_status
        .as_deref()
        .map(str::trim)
        .unwrap_or("replied")
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "replied" => "replied".to_string(),
        "new" => "new".to_string(),
        "contacted" => "contacted".to_string(),
        _ => {
            return Err(AppError::bad_request(
                "初始 CRM 阶段仅支持 new / contacted / replied",
            ));
        }
    };
    let default_tag = if !existing.username.trim().is_empty() {
        format!("bot:{}", existing.username.trim())
    } else {
        format!("bot:{}", existing.name.trim())
    };
    let raw_explicit_tag = req.tag.as_deref().unwrap_or("").trim();
    let explicit_tag: String = raw_explicit_tag
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !raw_explicit_tag.is_empty() && explicit_tag.is_empty() {
        return Err(AppError::bad_request(
            "CRM 目标标签无效（请勿仅包含 # 或控制字符；留空可自动使用默认 Bot 标签）",
        ));
    }
    let clean_tag: String = if !explicit_tag.is_empty() {
        explicit_tag
    } else {
        default_tag
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect::<String>()
            .trim()
            .to_string()
    };

    if req.chat_ids.len() > crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT {
        return Err(AppError::bad_request(format!(
            "单次定向同步最多支持 {} 条 chat_ids",
            crate::storage::Storage::MAX_BOT_SUBSCRIBERS_PER_BOT
        )));
    }
    let has_explicit_chat_ids = !req.chat_ids.is_empty();
    let wanted_ids: HashSet<i64> = req.chat_ids.into_iter().filter(|id| *id > 0).collect();
    if has_explicit_chat_ids && wanted_ids.is_empty() {
        return Err(AppError::bad_request(
            "所选 chat_ids 中未包含有效的私聊用户 ID（群组/频道无法同步至 CRM 线索池）",
        ));
    }
    let campaign_filter_clean = req
        .campaign_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let raw_tag_filter = req.tag_filter.as_deref().unwrap_or("").trim();
    let tag_filter_clean = if raw_tag_filter.is_empty() {
        None
    } else {
        let cleaned: String = raw_tag_filter
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect::<String>()
            .trim()
            .to_ascii_lowercase();
        if cleaned.is_empty() {
            return Err(AppError::bad_request(
                "分群标签筛选条件无效（请勿仅包含 # 或控制字符）",
            ));
        }
        Some(cleaned)
    };
    let all_subs = state.storage.list_bot_subscribers(&existing.id)?;
    let now = now_str();
    let source_label: String = format!("Bot {}", existing.display_label())
        .chars()
        .take(120)
        .collect();

    let mut skipped_non_private = 0usize;
    let mut skipped_blocked = 0usize;
    let mut entries: Vec<crate::models::LeadPoolEntry> = Vec::new();

    for sub in all_subs {
        if !wanted_ids.is_empty() && !wanted_ids.contains(&sub.chat_id) {
            continue;
        }
        if let Some(ref cf) = campaign_filter_clean {
            let sp = sub.start_param.trim();
            if cf == "__direct__" {
                if !sp.is_empty() {
                    continue;
                }
            } else if sp.to_ascii_lowercase() != *cf {
                continue;
            }
        }
        if let Some(ref tf) = tag_filter_clean {
            if !sub.tags.iter().any(|t| t.trim().eq_ignore_ascii_case(tf)) {
                continue;
            }
        }
        if sub.chat_type != "private" || sub.chat_id <= 0 {
            skipped_non_private += 1;
            continue;
        }
        if sub.blocked {
            skipped_blocked += 1;
            continue;
        }
        let clean_un = sub.username.trim().trim_start_matches('@').to_string();
        if req.only_with_username && clean_un.is_empty() {
            continue;
        }
        let campaign = sub.start_param.trim();
        let mut note_parts = Vec::new();
        if !campaign.is_empty() {
            note_parts.push(format!("[深链渠道: {campaign}]"));
        }
        if !sub.tags.is_empty() {
            let tag_str = sub
                .tags
                .iter()
                .map(|t| format!("#{t}"))
                .collect::<Vec<_>>()
                .join(" ");
            note_parts.push(format!("[Bot标签: {tag_str}]"));
        }
        if !sub.note.trim().is_empty() {
            note_parts.push(format!(
                "客户备注: {}",
                sub.note.trim().chars().take(120).collect::<String>()
            ));
        }
        if !sub.last_text.trim().is_empty() {
            note_parts.push(format!(
                "Bot 互动: {}",
                sub.last_text.trim().chars().take(120).collect::<String>()
            ));
        }
        let note = note_parts.join(" ");
        let lead_source_group = if campaign.is_empty() {
            source_label.clone()
        } else {
            format!("{source_label} · 渠道:{campaign}")
                .chars()
                .take(120)
                .collect()
        };
        entries.push(crate::models::LeadPoolEntry {
            user_id: sub.chat_id,
            username: clean_un,
            name: sub.title.trim().chars().take(120).collect(),
            phone: String::new(),
            source_group: lead_source_group,
            source: "bot_subscriber".to_string(),
            last_seen_label: "近期活跃".to_string(),
            is_premium: false,
            tag: clean_tag.clone(),
            status: status.clone(),
            note,
            follow_up_count: 0,
            last_contacted_at: String::new(),
            last_variant: String::new(),
            created_at: if sub.first_seen_at.is_empty() {
                now.clone()
            } else {
                sub.first_seen_at
            },
            updated_at: now.clone(),
        });
    }

    if entries.is_empty() {
        return Err(AppError::bad_request(
            "当前没有符合条件的活跃私聊订阅者可同步到 CRM 线索池（群组/频道与已拉黑用户会自动跳过）",
        ));
    }

    let total_candidates = entries.len();
    let synced = state.storage.upsert_leads(&entries)?;
    state.tasks.append_audit_log(
        "-",
        "Bot 订阅者同步至 CRM",
        "成功",
        &format!(
            "{} -> CRM 线索池 {synced} 人（标签 #{clean_tag}，阶段 {status}）",
            existing.display_label()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "synced": synced,
        "total_candidates": total_candidates,
        "skipped_non_private": skipped_non_private,
        "skipped_blocked": skipped_blocked,
        "tag": clean_tag,
        "status": status,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct TestBotRuleReq {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub is_callback: bool,
    /// 为 true 时模拟 Inline Mode（`@bot 关键词`）内联查询（允许空字符串触发默认卡片）
    #[serde(default)]
    pub is_inline_query: bool,
    /// 为 true 时模拟 7×24 群防广告/违禁词守护判定
    #[serde(default)]
    pub is_antispam: bool,
    /// 防广告模拟时标记该条消息是否为群内转发帖
    #[serde(default)]
    pub is_forwarded: bool,
    /// 可选：传入前端尚未保存的草稿规则集进行即时预览测试
    #[serde(default)]
    pub rules_override: Option<Vec<BotAutoReplyRule>>,
    /// 可选：传入前端尚未保存的 Inline Mode 卡片草稿进行即时预览测试
    #[serde(default)]
    pub inline_articles_override: Option<Vec<BotInlineArticle>>,
    #[serde(default)]
    pub antispam_enabled_override: Option<bool>,
    #[serde(default)]
    pub antispam_block_links_override: Option<bool>,
    #[serde(default)]
    pub antispam_whitelist_domains_override: Option<Vec<String>>,
    #[serde(default)]
    pub antispam_block_forwards_override: Option<bool>,
    #[serde(default)]
    pub antispam_keywords_override: Option<Vec<String>>,
    #[serde(default)]
    pub antispam_action_override: Option<String>,
    #[serde(default)]
    pub antispam_warn_text_override: Option<String>,
    #[serde(default)]
    pub ai_fallback_override: Option<bool>,
    /// 可选：模拟目标会话类型（`"private"` 默认 | `"group"`）用于校验规则 `chat_scope` 与群聊兜底防刷屏护栏
    #[serde(default)]
    pub chat_type: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

/// 离线沙盒模拟测试 Bot 自动回复、内联按钮回调、Inline Mode（`@bot 关键词`）或群防广告风控规则（`POST /api/bots/{id}/test-rule`，零 Telegram 网络请求）。
pub async fn test_bot_rule_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<TestBotRuleReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    if req.text.len() > 16_384 {
        return Err(AppError::bad_request("模拟测试输入文本不能超过 16 KB"));
    }
    if req
        .antispam_keywords_override
        .as_ref()
        .is_some_and(|k| k.len() > 200)
    {
        return Err(AppError::bad_request("防广告违禁词覆盖列表最多提交 200 条"));
    }
    if req
        .antispam_whitelist_domains_override
        .as_ref()
        .is_some_and(|w| w.len() > 200)
    {
        return Err(AppError::bad_request("防广告白名单域名覆盖列表最多提交 200 条"));
    }
    let input = req.text.trim();
    if req.is_antispam {
        let enabled = req
            .antispam_enabled_override
            .unwrap_or(existing.group_antispam_enabled);
        let block_links = req
            .antispam_block_links_override
            .unwrap_or(existing.group_antispam_block_links);
        let block_forwards = req
            .antispam_block_forwards_override
            .unwrap_or(existing.group_antispam_block_forwards);
        let kws = req
            .antispam_keywords_override
            .unwrap_or_else(|| existing.group_antispam_keywords.clone());
        let whitelist_domains = req
            .antispam_whitelist_domains_override
            .as_deref()
            .map(normalize_bot_antispam_whitelist)
            .unwrap_or_else(|| existing.group_antispam_whitelist_domains.clone());
        let action = req
            .antispam_action_override
            .unwrap_or_else(|| existing.group_antispam_action.clone());
        let warn_text = req
            .antispam_warn_text_override
            .unwrap_or_else(|| existing.group_antispam_warn_text.clone());
        let outcome = evaluate_bot_group_antispam_with_whitelist(
            enabled,
            block_links,
            block_forwards,
            &kws,
            &whitelist_domains,
            &action,
            &warn_text,
            &existing.username,
            &existing.name,
            input,
            req.is_forwarded,
            &[],
            req.first_name.as_deref().unwrap_or("测试群友"),
            req.username.as_deref().unwrap_or("demo_member"),
            "核心交流群",
        );
        return Ok(Json(json!({
            "ok": true,
            "mode": "antispam",
            "antispam_result": outcome,
        })));
    }
    if req.is_inline_query {
        let articles = match req.inline_articles_override.as_deref() {
            Some(raw) => validate_bot_inline_articles(raw)?,
            None => existing.inline_articles.clone(),
        };
        let previews = simulate_bot_inline_query(
            &articles,
            &existing.name,
            input,
            req.first_name.as_deref().unwrap_or("测试客户"),
            req.username.as_deref().unwrap_or("demo_user"),
        );
        return Ok(Json(json!({
            "ok": true,
            "mode": "inline_query",
            "supports_inline_queries": existing.supports_inline_queries,
            "count": previews.len(),
            "inline_results": previews,
        })));
    }
    if input.is_empty() {
        return Err(AppError::bad_request("请输入要模拟测试的用户消息或回调 callback_data"));
    }
    let rules = match req.rules_override.as_deref() {
        Some(raw) => validate_bot_auto_replies(raw)?,
        None => existing.auto_replies.clone(),
    };
    let ai_on = req
        .ai_fallback_override
        .unwrap_or(existing.ai_fallback_enabled);
    let outcome = simulate_bot_auto_reply_in_chat(
        &rules,
        ai_on,
        &existing.username,
        &existing.name,
        input,
        req.is_callback,
        req.chat_type.as_deref().unwrap_or("private"),
        req.first_name.as_deref().unwrap_or("测试客户"),
        req.username.as_deref().unwrap_or("demo_user"),
    );
    Ok(Json(json!({
        "ok": true,
        "mode": "rule",
        "result": outcome,
    })))
}

/// 通过 `multipart/form-data` 上传本地 PDF / 视频 / 压缩包等附件（≤25MB）直发或广播（`POST /api/bots/{id}/send-document`），
/// 广播模式下仅首条上传原文件并自动复用 Telegram 返回的 `file_id` 极速群发其余目标。
pub async fn send_bot_document_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    mut multipart: axum::extract::Multipart,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let mut mode = "single".to_string();
    let mut chat_id = String::new();
    let mut scope = "all".to_string();
    let mut caption = String::new();
    let mut parse_mode = "html".to_string();
    let mut inline_buttons_raw = String::new();
    let mut disable_notification = false;
    let mut protect_content = false;
    let mut pin_after_send = false;
    let mut auto_delete_after_mins = 0u64;
    let mut delay_ms = 100u64;
    let mut campaign_filter = String::new();
    let mut tag_filter = String::new();
    let mut chat_ids_filter: Vec<i64> = Vec::new();
    let mut doc_bytes: Option<Vec<u8>> = None;
    let mut doc_filename = "attachment.bin".to_string();
    let mut doc_ct = "application/octet-stream".to_string();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传解析失败: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        if field.file_name().is_some() || name == "file" || name == "document" {
            if let Some(fname) = field.file_name() {
                doc_filename = sanitize_bot_upload_filename(fname, "attachment.bin");
            }
            if let Some(ct) = field.content_type() {
                doc_ct = sanitize_bot_upload_content_type(ct, "application/octet-stream");
            }
            let bytes = field
                .bytes()
                .await
                .map_err(|e| AppError::bad_request(format!("读取上传附件失败: {e}")))?;
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > 25 * 1024 * 1024 {
                return Err(AppError::bad_request("上传文件附件不能超过 25 MB"));
            }
            doc_bytes = Some(bytes.to_vec());
        } else {
            let txt = field
                .text()
                .await
                .map_err(|e| AppError::bad_request(format!("表单字段「{name}」读取失败: {e}")))?;
            match name.as_str() {
                "mode" => mode = txt.trim().to_ascii_lowercase(),
                "chat_id" => chat_id = txt.trim().to_string(),
                "scope" => scope = txt.trim().to_ascii_lowercase(),
                "campaign_filter" => campaign_filter = txt.trim().to_string(),
                "tag_filter" => tag_filter = txt.trim().to_string(),
                "chat_ids" => {
                    chat_ids_filter = parse_multipart_bot_chat_ids(&txt)?;
                }
                "text" | "caption" => caption = txt,
                "parse_mode" => parse_mode = txt.trim().to_string(),
                "inline_buttons" => inline_buttons_raw = txt,
                "disable_notification" => {
                    disable_notification = matches!(txt.trim().to_ascii_lowercase().as_str(), "1" | "true");
                }
                "protect_content" => {
                    protect_content = matches!(txt.trim().to_ascii_lowercase().as_str(), "1" | "true");
                }
                "pin_after_send" => {
                    pin_after_send = matches!(txt.trim().to_ascii_lowercase().as_str(), "1" | "true");
                }
                "auto_delete_after_mins" => {
                    if let Ok(v) = txt.trim().parse::<u64>() {
                        auto_delete_after_mins = v.min(1440);
                    }
                }
                "delay_ms" => {
                    if let Ok(v) = txt.trim().parse::<u64>() {
                        delay_ms = v.clamp(50, 5000);
                    }
                }
                _ => {}
            }
        }
    }

    let delivery_mode = validate_bot_delivery_mode(&mode)?;
    let parse_mode = normalize_bot_inbox_parse_mode(&parse_mode)?.to_string();
    let raw_doc = doc_bytes.ok_or_else(|| AppError::bad_request("请上传 PDF / MP4 / ZIP 等文件附件（≤25MB）"))?;
    if caption.trim().encode_utf16().count() > 1024 {
        return Err(AppError::bad_request(
            "附件配文（Caption）超过 Telegram 1024 字符单位上限",
        ));
    }
    let parsed_btns: Vec<Vec<BotInlineButton>> = if inline_buttons_raw.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(&inline_buttons_raw)
            .map_err(|e| AppError::bad_request(format!("内联按钮格式错误: {e}")))?
    };
    let clean_buttons = validate_inline_buttons(&parsed_btns)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;

    if delivery_mode != "broadcast" {
        if chat_id.is_empty() {
            return Err(AppError::bad_request("请输入目标 Chat ID 或公开 @频道名"));
        }
        let (msg_id, _) = send_bot_document_bytes(
            &settings,
            &existing.token,
            &chat_id,
            &caption,
            &parse_mode,
            &clean_buttons,
            disable_notification,
            protect_content,
            &doc_filename,
            &doc_ct,
            &raw_doc,
        )
        .await
        .map_err(|err| handle_single_bot_send_error(&state.storage, &existing.id, &chat_id, err))?;
        let pinned = if pin_after_send && msg_id > 0 {
            pin_bot_chat_message(&settings, &existing.token, &chat_id, msg_id)
                .await
                .is_ok()
        } else {
            false
        };
        if auto_delete_after_mins > 0 && msg_id > 0 {
            crate::scheduler::enqueue_pending_bot_auto_delete(
                &state.storage,
                crate::scheduler::PendingBotAutoDelete {
                    bot_id: existing.id.clone(),
                    chat_target: chat_id.clone(),
                    message_id: msg_id,
                    delete_at_ts: chrono::Utc::now().timestamp()
                        + (auto_delete_after_mins as i64) * 60,
                    retry_count: 0,
                },
            );
        }
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(1);
            b.updated_at = now_str();
        });
        let (parsed_doc_cid, parsed_doc_tid) = parse_bot_chat_target_and_thread(&chat_id);
        let parsed_doc_num = parsed_doc_cid.parse::<i64>().unwrap_or(0);
        if parsed_doc_num != 0 {
            let _ = state.storage.mark_bot_chat_read(&existing.id, parsed_doc_num);
            let (resolved_title, resolved_uname) = resolve_bot_subscriber_identity(
                &state.storage,
                &existing.id,
                parsed_doc_num,
                &chat_id,
            );
            let _ = state.storage.append_bot_chat_message(
                crate::models::BotChatMessageRecord {
                    id: format!("bcm_{}", uuid::Uuid::new_v4().simple()),
                    bot_id: existing.id.clone(),
                    chat_id: parsed_doc_num,
                    chat_title: resolved_title,
                    username: resolved_uname,
                    direction: "out".to_string(),
                    sender_name: principal.username.clone(),
                    kind: "agent_reply".to_string(),
                    text: caption.chars().take(1000).collect(),
                    media_label: format!("附件: {doc_filename}"),
                    tg_message_id: if msg_id > 0 { Some(msg_id) } else { None },
                    read: true,
                    created_at: now_str(),
                },
            );
        }
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "agent_reply".to_string(),
            chat_id: parsed_doc_num,
            message_id: msg_id,
            thread_id: parsed_doc_tid.unwrap_or(0),
            group_chat_id: 0,
            sender_user_id: 0,
            chat_type: "document".to_string(),
            sender_name: chat_id.clone(),
            username: String::new(),
            text: format!("[附件: {doc_filename}] {}", caption.chars().take(300).collect::<String>()),
            note: format!("文档直传推送 (msg #{msg_id})"),
            created_at: now_str(),
            ..Default::default()
        });
        state.tasks.append_audit_log(
            "-",
            "Bot 本地附件推送",
            "成功",
            &format!("{} -> {chat_id} ({doc_filename}, msg #{msg_id})", existing.display_label()),
            &principal.username,
        );
        return Ok(Json(json!({
            "ok": true,
            "mode": "single",
            "message_id": msg_id,
            "pinned": pinned,
            "auto_delete_after_mins": auto_delete_after_mins,
        })));
    }

    let (clean_scope, clean_tag_filter) =
        validate_bot_broadcast_filters(&scope, Some(tag_filter.as_str()))?;
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &clean_scope,
        Some(campaign_filter.as_str()),
        clean_tag_filter.as_deref(),
        Some(&chat_ids_filter),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request("当前筛选范围下没有活跃可发送的订阅者或群组"));
    }

    let delay = Duration::from_millis(delay_ms);
    let total = targets.len();
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
    let mut cached_file_id: Option<String> = None;
    let mut failed_chat_ids: Vec<i64> = Vec::new();
    let mut sample_errors: Vec<String> = Vec::new();

    for (idx, sub) in targets.into_iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        if idx > 0 {
            tokio::select! {
                biased;
                _ = state.shutdown_cancel.cancelled() => break,
                _ = tokio::time::sleep(delay) => {}
            }
        }
        let rendered = crate::telegram::bot_ops::render_bot_reply_template_with_context_for_mode(
            &caption,
            &sub.title,
            &sub.username,
            sub.chat_id,
            &existing.name,
            &sub.start_param,
            "",
            &parse_mode,
        );
        let rendered_btns = crate::telegram::bot_ops::render_bot_rule_inline_buttons(
            &clean_buttons,
            &sub.title,
            &sub.username,
            sub.chat_id,
            &existing.name,
            &sub.start_param,
            "",
        );
        let Some((res, effective_chat_id)) = send_bot_to_subscriber_resilient(
            &state.shutdown_cancel,
            &state.storage,
            &existing.id,
            sub.chat_id,
            |target_chat_str| {
                let settings_c = settings.clone();
                let token_c = existing.token.clone();
                let cached_fid_c = cached_file_id.clone();
                let rendered_c = rendered.clone();
                let parse_mode_c = parse_mode.clone();
                let rendered_btns_c = rendered_btns.clone();
                let doc_filename_c = doc_filename.clone();
                let doc_ct_c = doc_ct.clone();
                let raw_doc_c = raw_doc.clone();
                async move {
                    if let Some(ref fid) = cached_fid_c {
                        send_bot_document_file_id(
                            &settings_c,
                            &token_c,
                            &target_chat_str,
                            fid,
                            &rendered_c,
                            &parse_mode_c,
                            &rendered_btns_c,
                            disable_notification,
                            protect_content,
                        )
                        .await
                        .map(|mid| (mid, None))
                    } else {
                        send_bot_document_bytes(
                            &settings_c,
                            &token_c,
                            &target_chat_str,
                            &rendered_c,
                            &parse_mode_c,
                            &rendered_btns_c,
                            disable_notification,
                            protect_content,
                            &doc_filename_c,
                            &doc_ct_c,
                            &raw_doc_c,
                        )
                        .await
                    }
                }
            },
        )
        .await
        else {
            break;
        };
        let target_chat_str = effective_chat_id.to_string();
        match res {
            Ok((mid, fid_opt)) => {
                if cached_file_id.is_none() && fid_opt.is_some() {
                    cached_file_id = fid_opt;
                }
                sent += 1;
                if auto_delete_after_mins > 0 && mid > 0 {
                    crate::scheduler::enqueue_pending_bot_auto_delete(
                        &state.storage,
                        crate::scheduler::PendingBotAutoDelete {
                            bot_id: existing.id.clone(),
                            chat_target: target_chat_str.clone(),
                            message_id: mid,
                            delete_at_ts: chrono::Utc::now().timestamp()
                                + (auto_delete_after_mins as i64) * 60,
                            retry_count: 0,
                        },
                    );
                }
                if pin_after_send && sub.chat_type != "private" && mid > 0 {
                    let _ = pin_bot_chat_message(
                        &settings,
                        &existing.token,
                        &target_chat_str,
                        mid,
                    )
                    .await;
                }
            }
            Err(err) => {
                failed += 1;
                push_retryable_failed_chat(&mut failed_chat_ids, err.code, effective_chat_id);
                if err.code == 401 {
                    mark_bot_token_unauthorized(&state.storage, &existing.id, &err.description);
                    if sample_errors.len() < 10 {
                        sample_errors.push(format!("Bot Token 已失效 (401)，已中止剩余附件广播: {}", err.description));
                    }
                    break;
                } else if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, effective_chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    if !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_secs(wait)).await
                    {
                        break;
                    }
                }
                if sample_errors.len() < 10 {
                    sample_errors.push(format!("{} ({}): {}", sub.title, effective_chat_id, err.description));
                }
            }
        }
    }

    if sent > 0 {
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(sent as u64);
            b.updated_at = now_str();
        });
    }
    state.tasks.append_audit_log(
        "-",
        "Bot 附件批量广播",
        if sent > 0 { "成功" } else { "失败" },
        &format!(
            "{} ({doc_filename}) · 目标 {total} / 成功 {sent} / 失败 {failed}",
            existing.display_label()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "mode": "broadcast",
        "total": total,
        "sent": sent,
        "failed": failed,
        "blocked_newly": blocked_newly,
        "failed_chat_ids": failed_chat_ids,
        "reused_file_id": cached_file_id.is_some(),
        "errors": sample_errors,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchUpdateBotTagsReq {
    pub bot_ids: Vec<String>,
    /// `"add"` | `"remove"` | `"set"`
    pub mode: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// 批量为多个选定 Bot 添加、移除或覆盖分组标签（`POST /api/bots/batch-tags`，严格遵守多租户分组隔离）。
pub async fn batch_update_bot_tags_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchUpdateBotTagsReq>,
) -> AppResult<Json<serde_json::Value>> {
    let mode = req.mode.trim().to_ascii_lowercase();
    if !matches!(mode.as_str(), "add" | "remove" | "set") {
        return Err(AppError::bad_request("标签批量操作模式仅支持 add / remove / set"));
    }
    if req.bot_ids.len() > 500 {
        return Err(AppError::bad_request("单次批量治理最多提交 500 个 Bot ID"));
    }
    if req.tags.len() > 100 {
        return Err(AppError::bad_request("单次提交 Bot 标签列表不能超过 100 项"));
    }
    let mut ids = Vec::new();
    let mut seen_ids = HashSet::new();
    for raw in &req.bot_ids {
        let id = raw.trim();
        if !id.is_empty() && seen_ids.insert(id.to_string()) {
            ids.push(id.to_string());
        }
    }
    if ids.is_empty() {
        return Err(AppError::bad_request("请至少勾选 1 个托管 Bot"));
    }
    if ids.len() > 200 {
        return Err(AppError::bad_request("单次批量治理最多支持 200 个 Bot"));
    }

    let mut clean_input_tags = Vec::new();
    let mut seen_t = HashSet::new();
    for raw in &req.tags {
        let t: String = raw
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(24)
            .collect::<String>()
            .trim()
            .to_string();
        if !t.is_empty() && seen_t.insert(t.to_ascii_lowercase()) {
            clean_input_tags.push(t);
            if clean_input_tags.len() >= 10 {
                break;
            }
        }
    }
    if matches!(mode.as_str(), "add" | "remove") && clean_input_tags.is_empty() {
        return Err(AppError::bad_request("请填写至少 1 个标签名"));
    }
    if mode == "set" && !req.tags.is_empty() && clean_input_tags.is_empty() {
        return Err(AppError::bad_request(
            "目标分组标签不能全部为空白、纯 # 或控制字符；如需清空全部标签请传空数组 []",
        ));
    }
    if principal.is_account_scoped() {
        for t in &clean_input_tags {
            if !principal.allows_tag(t) {
                return Err(AppError::forbidden(format!(
                    "当前子账号无权操作未授权分组标签「#{t}」"
                )));
            }
        }
    }

    // 两阶段原子校验：先验证全部目标 Bot 满足标签保留与防跨租户篡改约束，再统一落盘
    let mut planned: Vec<(String, Vec<String>)> = Vec::new();
    let mut skipped_count = 0usize;
    for id in &ids {
        let Ok(bot) = load_authorized_bot(&state, &principal, id) else {
            skipped_count += 1;
            continue;
        };
        let candidate_tags: Vec<String> = match mode.as_str() {
            "set" => {
                if principal.is_account_scoped() && clean_input_tags.is_empty() {
                    return Err(AppError::forbidden(
                        "受分组隔离约束的子账号不能清空 Bot 全部标签（至少保留一个授权标签）",
                    ));
                }
                clean_input_tags.clone()
            }
            "add" => {
                let mut merged = bot.tags.clone();
                let mut low_set: HashSet<String> =
                    merged.iter().map(|x| x.to_ascii_lowercase()).collect();
                for t in &clean_input_tags {
                    if low_set.insert(t.to_ascii_lowercase()) && merged.len() < 10 {
                        merged.push(t.clone());
                    }
                }
                merged
            }
            "remove" => {
                let rm_set: HashSet<String> = clean_input_tags
                    .iter()
                    .map(|x| x.to_ascii_lowercase())
                    .collect();
                let kept: Vec<String> = bot
                    .tags
                    .iter()
                    .filter(|t| !rm_set.contains(&t.to_ascii_lowercase()))
                    .cloned()
                    .collect();
                if principal.is_account_scoped()
                    && !kept.iter().any(|t| principal.allows_tag(t))
                {
                    return Err(AppError::forbidden(format!(
                        "移除后 Bot {} 将脱离您的授权分组，已拦截该操作",
                        bot.display_label()
                    )));
                }
                kept
            }
            _ => bot.tags.clone(),
        };
        let validated = normalize_and_validate_bot_tag_update(
            &state.storage,
            &principal,
            &bot.tags,
            &candidate_tags,
        )?;
        planned.push((bot.id, validated));
    }

    let mut updated_count = 0usize;
    let now = now_str();
    for (bid, next_tags) in planned {
        let _ = state.storage.update_managed_bot_in_place(&bid, |b| {
            b.tags = next_tags;
            b.updated_at = now.clone();
        });
        updated_count += 1;
    }

    if updated_count > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量修改 Bot 标签",
            "成功",
            &format!(
                "模式[{mode}] · 标签 [{}] · 更新 {updated_count} / 跳过 {skipped_count}",
                clean_input_tags.join(", ")
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "updated": updated_count,
        "skipped": skipped_count,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeleteBotsReq {
    pub bot_ids: Vec<String>,
}

/// 批量停止长轮询并删除多个选定托管 Bot（`POST /api/bots/batch-delete`）。
pub async fn batch_delete_bots_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchDeleteBotsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.bot_ids.len() > 500 {
        return Err(AppError::bad_request("单次批量删除最多提交 500 个 Bot ID"));
    }
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for raw in &req.bot_ids {
        let id = raw.trim();
        if !id.is_empty() && seen.insert(id.to_string()) {
            ids.push(id.to_string());
        }
    }
    if ids.is_empty() {
        return Err(AppError::bad_request("请至少勾选 1 个要删除的托管 Bot"));
    }
    if ids.len() > 200 {
        return Err(AppError::bad_request("单次批量删除最多支持 200 个 Bot"));
    }
    let mut deleted = 0usize;
    let mut skipped = 0usize;
    let mut deleted_ids = HashSet::new();
    for id in &ids {
        let Ok(bot) = load_authorized_bot(&state, &principal, id) else {
            skipped += 1;
            continue;
        };
        if crate::api::accounts::ensure_can_delete_shared_tagged_resource(
            &state.storage,
            &principal,
            &bot.tags,
            &format!("托管 Bot {}", bot.display_label()),
        )
        .is_err()
        {
            skipped += 1;
            continue;
        }
        BotRunnerManager::global().purge_bot_runtime_state(&bot.id);
        crate::scheduler::prune_pending_bot_auto_deletes_for_bot(&state.storage, &bot.id);
        if state.storage.delete_managed_bot(&bot.id)? {
            deleted += 1;
            deleted_ids.insert(bot.id);
        }
    }
    let cascade = if !deleted_ids.is_empty() {
        cleanup_deleted_bot_references(&state.storage, &deleted_ids).unwrap_or_default()
    } else {
        BotDeleteCascadeSummary::default()
    };
    let mut extras = Vec::new();
    if cascade.cleaned_relay_presets > 0 {
        extras.push(format!("解绑 {} 条搬运预设", cascade.cleaned_relay_presets));
    }
    if cascade.cleaned_account_roles > 0 {
        extras.push(format!("解绑 {} 条角色同步 Bot", cascade.cleaned_account_roles));
    }
    if cascade.paused_schedules > 0 {
        extras.push(format!("自动暂停 {} 条计划", cascade.paused_schedules));
    } else if cascade.updated_schedules > 0 {
        extras.push(format!("精简 {} 条计划", cascade.updated_schedules));
    }
    let extra_str = if extras.is_empty() {
        String::new()
    } else {
        format!(" · {}", extras.join("，"))
    };
    if deleted > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量删除托管 Bot",
            "成功",
            &format!("已删除 {deleted} 个 Bot（跳过无权/不存在 {skipped} 个）{extra_str}"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "deleted": deleted,
        "skipped": skipped,
        "cleaned_relay_presets": cascade.cleaned_relay_presets,
        "updated_schedules": cascade.updated_schedules,
        "paused_schedules": cascade.paused_schedules,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BotMessageActionReq {
    /// 目标 Chat ID（如 `-1001234567890` / `123456`）或公开 `@channel`
    pub chat_id: String,
    pub message_id: i64,
    /// `"edit"` | `"delete"` | `"pin"` | `"unpin"`
    pub action: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub parse_mode: String,
    #[serde(default)]
    pub inline_buttons: Option<Vec<Vec<BotInlineButton>>>,
    #[serde(default)]
    pub disable_web_page_preview: bool,
}

/// 对 Bot 已发送的消息执行原地编辑、远程撤回、置顶或取消置顶（`POST /api/bots/{id}/message-action`）。
pub async fn bot_message_action_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotMessageActionReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let clean_buttons = match req.inline_buttons.as_deref() {
        Some(b) => Some(validate_inline_buttons(b)?),
        None => None,
    };
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let norm = match perform_bot_message_action(
        &settings,
        &existing.token,
        &req.chat_id,
        req.message_id,
        &req.action,
        req.text.as_deref(),
        &req.parse_mode,
        clean_buttons.as_deref(),
        req.disable_web_page_preview,
    )
    .await
    {
        Ok(n) => n,
        Err(e) => {
            maybe_mark_bot_unauthorized_from_err(&state.storage, &existing.id, &e);
            return Err(e);
        }
    };
    if norm == "delete" {
        BotRunnerManager::global().patch_event_by_message_id(&existing.id, req.message_id, None, true);
        let raw_chat = req.chat_id.trim();
        let (base_chat, _) = parse_bot_chat_target_and_thread(raw_chat);
        let _ = crate::scheduler::cancel_pending_bot_auto_delete(
            &state.storage,
            &existing.id,
            Some(raw_chat),
            Some(req.message_id),
        );
        if !base_chat.is_empty() && base_chat != raw_chat {
            let _ = crate::scheduler::cancel_pending_bot_auto_delete(
                &state.storage,
                &existing.id,
                Some(&base_chat),
                Some(req.message_id),
            );
        }
    } else if norm == "edit" {
        BotRunnerManager::global().patch_event_by_message_id(
            &existing.id,
            req.message_id,
            req.text.as_deref(),
            false,
        );
    }
    let label = match norm {
        "edit" => "原地编辑已发消息",
        "delete" => "远程撤回已发消息",
        "pin" => "置顶已发消息",
        "unpin" => "取消置顶消息",
        _ => "消息管理",
    };
    state.tasks.append_audit_log(
        "-",
        &format!("Bot {label}"),
        "成功",
        &format!(
            "{} -> {} (msg #{})",
            existing.display_label(),
            req.chat_id.trim(),
            req.message_id
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "action": norm,
        "message_id": req.message_id,
        "message": format!("已执行 Bot {label} (msg #{})", req.message_id),
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotSendMediaGroupReq {
    /// `"single"` | `"broadcast"`
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub chat_id: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub campaign_filter: Option<String>,
    #[serde(default)]
    pub tag_filter: Option<String>,
    #[serde(default)]
    pub chat_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub photo_urls: Vec<String>,
    #[serde(default)]
    pub caption: String,
    #[serde(default)]
    pub parse_mode: String,
    #[serde(default)]
    pub disable_notification: bool,
    #[serde(default)]
    pub protect_content: bool,
    #[serde(default)]
    pub has_spoiler: bool,
    #[serde(default)]
    pub auto_delete_after_mins: Option<u64>,
    #[serde(default)]
    pub delay_ms: Option<u64>,
}

/// 通过官方 `sendMediaGroup` 单发或批量广播 2–10 张图片组成的原生 Telegram 相册（广播自动缓存 `file_id` 加速）。
pub async fn send_bot_media_group_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotSendMediaGroupReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let clean_urls = validate_bot_media_group_photos(&req.photo_urls, &req.caption)?;
    let parse_mode = if req.parse_mode.trim().is_empty() {
        "html"
    } else {
        req.parse_mode.trim()
    };
    let auto_del_mins = req.auto_delete_after_mins.unwrap_or(0).min(1440);
    let settings = state.storage.get_settings()?;
    let mode = validate_bot_delivery_mode(&req.mode)?;

    if mode != "broadcast" {
        let target = req.chat_id.trim();
        if target.is_empty() {
            return Err(AppError::bad_request("请输入目标 Chat ID 或公开 @频道名"));
        }
        ensure_bot_token_usable(&existing)?;
        let (parsed_mg_chat, parsed_mg_tid) = parse_bot_chat_target_and_thread(target);
        let (msg_ids, _fids) = send_bot_media_group(
            &settings,
            &existing.token,
            target,
            &clean_urls,
            &req.caption,
            parse_mode,
            req.disable_notification,
            req.protect_content,
            req.has_spoiler,
        )
        .await
        .map_err(|err| handle_single_bot_send_error(&state.storage, &existing.id, target, err))?;
        if auto_del_mins > 0 {
            let del_ts = chrono::Utc::now().timestamp() + (auto_del_mins as i64) * 60;
            for &mid in &msg_ids {
                crate::scheduler::enqueue_pending_bot_auto_delete(
                    &state.storage,
                    crate::scheduler::PendingBotAutoDelete {
                        bot_id: existing.id.clone(),
                        chat_target: target.to_string(),
                        message_id: mid,
                        delete_at_ts: del_ts,
                        retry_count: 0,
                    },
                );
            }
        }
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(1);
            b.updated_at = now_str();
        });
        let first_mid = msg_ids.first().copied().unwrap_or(0);
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "manual".to_string(),
            chat_id: parsed_mg_chat.parse::<i64>().unwrap_or(0),
            message_id: first_mid,
            thread_id: parsed_mg_tid.unwrap_or(0),
            group_chat_id: 0,
            sender_user_id: 0,
            chat_type: "manual".to_string(),
            sender_name: target.to_string(),
            username: String::new(),
            text: format!(
                "[相册 {} 图] {}",
                clean_urls.len(),
                req.caption.trim().chars().take(320).collect::<String>()
            ),
            note: if auto_del_mins > 0 {
                format!("sendMediaGroup · {auto_del_mins}分钟后自毁")
            } else {
                "sendMediaGroup 多图相册".to_string()
            },
            created_at: now_str(),
            ..Default::default()
        });
        state.tasks.append_audit_log(
            "-",
            "Bot 多图相册推送",
            "成功",
            &format!("{} -> {} ({} 张图)", existing.display_label(), target, clean_urls.len()),
            &principal.username,
        );
        return Ok(Json(json!({
            "ok": true,
            "mode": "single",
            "photo_count": clean_urls.len(),
            "message_ids": msg_ids,
            "message_id": first_mid,
        })));
    }

    // 广播模式：首条成功后若拿到全部 file_id，后续目标直接复用 Telegram file_id 加速推送
    let (scope, clean_tag_filter) =
        validate_bot_broadcast_filters(&req.scope, req.tag_filter.as_deref())?;
    let clean_chat_ids = validate_optional_bot_chat_ids_filter(req.chat_ids.as_deref())?;
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        req.campaign_filter.as_deref(),
        clean_tag_filter.as_deref(),
        clean_chat_ids.as_deref(),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前范围/渠道/标签筛选下暂无活跃订阅者或群组",
        ));
    }
    ensure_bot_token_usable(&existing)?;
    let delay_ms = req.delay_ms.unwrap_or(120).clamp(50, 5000);
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
    let mut failed_chat_ids: Vec<i64> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut cached_file_ids: Option<Vec<String>> = None;

    for (idx, sub) in targets.iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let rendered_caption =
            crate::telegram::bot_ops::render_bot_reply_template_with_context_for_mode(
                &req.caption,
                &sub.title,
                &sub.username,
                sub.chat_id,
                &existing.name,
                &sub.start_param,
                "",
                parse_mode,
            );
        let refs_vec: Vec<String> = cached_file_ids
            .as_ref()
            .cloned()
            .unwrap_or_else(|| clean_urls.clone());
        let Some((res, effective_chat_id)) = send_bot_to_subscriber_resilient(
            &state.shutdown_cancel,
            &state.storage,
            &existing.id,
            sub.chat_id,
            |target_str| {
                let settings_c = settings.clone();
                let token_c = existing.token.clone();
                let refs_c = refs_vec.clone();
                let caption_c = rendered_caption.clone();
                let parse_mode_c = parse_mode.to_string();
                let disable_notify = req.disable_notification;
                let protect = req.protect_content;
                let spoiler = req.has_spoiler;
                async move {
                    send_bot_media_group(
                        &settings_c,
                        &token_c,
                        &target_str,
                        &refs_c,
                        &caption_c,
                        &parse_mode_c,
                        disable_notify,
                        protect,
                        spoiler,
                    )
                    .await
                }
            },
        )
        .await
        else {
            break;
        };
        let target_str = effective_chat_id.to_string();
        match res {
            Ok((mids, fids)) => {
                sent += 1;
                if cached_file_ids.is_none() && fids.len() == clean_urls.len() {
                    cached_file_ids = Some(fids);
                }
                if auto_del_mins > 0 {
                    let del_ts = chrono::Utc::now().timestamp() + (auto_del_mins as i64) * 60;
                    for mid in mids {
                        crate::scheduler::enqueue_pending_bot_auto_delete(
                            &state.storage,
                            crate::scheduler::PendingBotAutoDelete {
                                bot_id: existing.id.clone(),
                                chat_target: target_str.clone(),
                                message_id: mid,
                                delete_at_ts: del_ts,
                                retry_count: 0,
                            },
                        );
                    }
                }
            }
            Err(err) => {
                failed += 1;
                push_retryable_failed_chat(&mut failed_chat_ids, err.code, effective_chat_id);
                if err.code == 401 {
                    mark_bot_token_unauthorized(&state.storage, &existing.id, &err.description);
                    if errors.len() < 10 {
                        errors.push(format!("Bot Token 已失效 (401)，已中止剩余广播: {}", err.description));
                    }
                    break;
                } else if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, effective_chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    if !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_secs(wait)).await
                    {
                        break;
                    }
                }
                if errors.len() < 10 {
                    errors.push(format!("{} ({}): {}", sub.title, effective_chat_id, err.description));
                }
            }
        }
        if idx + 1 < targets.len()
            && !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_millis(delay_ms)).await
        {
            break;
        }
    }

    if sent > 0 {
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(sent as u64);
            b.updated_at = now_str();
        });
    }
    state.tasks.append_audit_log(
        "-",
        "Bot 多图相册广播",
        if sent > 0 { "成功" } else { "失败" },
        &format!(
            "{} · {} 张图相册 · 目标 {} / 成功 {sent} / 失败 {failed}",
            existing.display_label(),
            clean_urls.len(),
            targets.len()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "mode": "broadcast",
        "photo_count": clean_urls.len(),
        "reused_file_ids": cached_file_ids.is_some(),
        "total": targets.len(),
        "sent": sent,
        "failed": failed,
        "blocked_newly": blocked_newly,
        "failed_chat_ids": failed_chat_ids,
        "errors": errors,
    })))
}

/// 获取指定 Bot 的 14 天新增趋势、留存漏斗、自动回复规则命中排行、分群标签分布与渠道归因分析（`GET /api/bots/{id}/analytics`）。
pub async fn get_bot_analytics_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let subs = state.storage.list_bot_subscribers(&existing.id)?;
    let analytics = compute_bot_analytics(&existing, &subs);
    Ok(Json(json!({
        "ok": true,
        "analytics": analytics,
    })))
}

/// 获取当前权限范围内全部 Bot 的横向对比排行榜与高流失预警大屏（`GET /api/bots/analytics/matrix`）。
pub async fn get_bot_matrix_analytics_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let scoped_bots: Vec<ManagedBotRecord> = state
        .storage
        .list_managed_bots()?
        .into_iter()
        .filter(|b| principal_allows_bot(&principal, b))
        .collect();
    let allowed_ids: HashSet<String> = scoped_bots.iter().map(|b| b.id.clone()).collect();
    let all_subs: Vec<BotSubscriberRecord> = state
        .storage
        .list_all_bot_subscribers()?
        .into_iter()
        .filter(|s| allowed_ids.contains(&s.bot_id))
        .collect();
    let running_ids: HashSet<String> = scoped_bots
        .iter()
        .filter(|b| BotRunnerManager::global().is_running(&b.id))
        .map(|b| b.id.clone())
        .collect();
    let matrix = compute_bot_matrix_analytics(&scoped_bots, &all_subs, &running_ids);
    Ok(Json(json!({
        "ok": true,
        "matrix": matrix,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotRelayMessageReq {
    /// `"single"` | `"broadcast"`
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub chat_id: String,
    /// 可选：直接粘贴 Telegram 频道/群组贴文链接（`https://t.me/channel/123` 或 `https://t.me/c/123/456`）
    #[serde(default)]
    pub post_link: Option<String>,
    /// 可选：显式来源 Chat ID / `@频道名`（未提供 `post_link` 时使用）
    #[serde(default)]
    pub from_chat_id: Option<String>,
    /// 可选：显式来源消息 ID（未提供 `post_link` 时使用）
    #[serde(default)]
    pub message_id: Option<i64>,
    /// `true` 使用无痕复制 `copyMessage`（隐藏原转发来源且可附加全新内联按钮），`false` 使用 `forwardMessage`（保留频道来源导流）
    #[serde(default = "default_true_relay_copy")]
    pub drop_author: bool,
    #[serde(default)]
    pub inline_buttons: Vec<Vec<BotInlineButton>>,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub campaign_filter: Option<String>,
    #[serde(default)]
    pub tag_filter: Option<String>,
    #[serde(default)]
    pub chat_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub disable_notification: bool,
    #[serde(default)]
    pub protect_content: bool,
    #[serde(default)]
    pub pin_after_send: bool,
    #[serde(default)]
    pub auto_delete_after_mins: Option<u64>,
    #[serde(default)]
    pub delay_ms: Option<u64>,
}

fn default_true_relay_copy() -> bool {
    true
}

/// 将指定频道/群组贴文全介质无损无痕复制（`copyMessage`）或保留来源转发（`forwardMessage`）给单个目标或定向广播全矩阵订阅者（`POST /api/bots/{id}/relay-message`）。
pub async fn relay_bot_message_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotRelayMessageReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let (from_chat, src_msg_id) = parse_bot_relay_source(
        req.post_link.as_deref(),
        req.from_chat_id.as_deref(),
        req.message_id,
    )?;
    let clean_buttons = if req.drop_author {
        validate_inline_buttons(&req.inline_buttons)?
    } else {
        Vec::new()
    };
    let auto_del_mins = req.auto_delete_after_mins.unwrap_or(0).min(1440);
    let settings = state.storage.get_settings()?;
    let mode = validate_bot_delivery_mode(&req.mode)?;
    let method_label = if req.drop_author { "无痕复制" } else { "保留来源转发" };

    if mode != "broadcast" {
        let target = req.chat_id.trim();
        if target.is_empty() {
            return Err(AppError::bad_request("请输入目标 Chat ID 或公开 @频道名"));
        }
        ensure_bot_token_usable(&existing)?;
        let (parsed_rel_chat, parsed_rel_tid) = parse_bot_chat_target_and_thread(target);
        let sent_mid = relay_bot_message(
            &settings,
            &existing.token,
            target,
            &from_chat,
            src_msg_id,
            req.drop_author,
            &clean_buttons,
            req.disable_notification,
            req.protect_content,
        )
        .await
        .map_err(|err| handle_single_bot_send_error(&state.storage, &existing.id, target, err))?;
        let pinned = if req.pin_after_send && sent_mid > 0 {
            pin_bot_chat_message(&settings, &existing.token, target, sent_mid)
                .await
                .is_ok()
        } else {
            false
        };
        if auto_del_mins > 0 && sent_mid > 0 {
            crate::scheduler::enqueue_pending_bot_auto_delete(
                &state.storage,
                crate::scheduler::PendingBotAutoDelete {
                    bot_id: existing.id.clone(),
                    chat_target: target.to_string(),
                    message_id: sent_mid,
                    delete_at_ts: chrono::Utc::now().timestamp() + (auto_del_mins as i64) * 60,
                    retry_count: 0,
                },
            );
        }
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(1);
            b.updated_at = now_str();
        });
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "relay".to_string(),
            chat_id: parsed_rel_chat.parse::<i64>().unwrap_or(0),
            message_id: sent_mid,
            thread_id: parsed_rel_tid.unwrap_or(0),
            group_chat_id: 0,
            sender_user_id: 0,
            chat_type: "manual".to_string(),
            sender_name: target.to_string(),
            username: String::new(),
            text: format!("[{method_label}] {from_chat}/{src_msg_id}"),
            note: if pinned {
                format!("{method_label} · 已置顶")
            } else {
                method_label.to_string()
            },
            created_at: now_str(),
            ..Default::default()
        });
        state.tasks.append_audit_log(
            "-",
            &format!("Bot 贴文{method_label}"),
            "成功",
            &format!(
                "{} : {from_chat}/{src_msg_id} -> {target} (msg #{sent_mid})",
                existing.display_label()
            ),
            &principal.username,
        );
        return Ok(Json(json!({
            "ok": true,
            "mode": "single",
            "from_chat_id": from_chat,
            "source_message_id": src_msg_id,
            "message_id": sent_mid,
            "pinned": pinned,
        })));
    }

    let (scope, clean_tag_filter) =
        validate_bot_broadcast_filters(&req.scope, req.tag_filter.as_deref())?;
    let clean_chat_ids = validate_optional_bot_chat_ids_filter(req.chat_ids.as_deref())?;
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        req.campaign_filter.as_deref(),
        clean_tag_filter.as_deref(),
        clean_chat_ids.as_deref(),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前范围/渠道/标签筛选下暂无活跃订阅者或群组",
        ));
    }
    ensure_bot_token_usable(&existing)?;
    let delay_ms = req.delay_ms.unwrap_or(80).clamp(50, 5000);
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
    let mut failed_chat_ids: Vec<i64> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    for (idx, sub) in targets.iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let per_target_btns = if req.drop_author && !clean_buttons.is_empty() {
            crate::telegram::bot_ops::render_bot_rule_inline_buttons(
                &clean_buttons,
                &sub.title,
                &sub.username,
                sub.chat_id,
                &existing.name,
                &sub.start_param,
                "",
            )
        } else {
            Vec::new()
        };
        let Some((res, effective_chat_id)) = send_bot_to_subscriber_resilient(
            &state.shutdown_cancel,
            &state.storage,
            &existing.id,
            sub.chat_id,
            |target_str| {
                let settings_c = settings.clone();
                let token_c = existing.token.clone();
                let from_chat_c = from_chat.clone();
                let btns_c = per_target_btns.clone();
                let drop_author = req.drop_author;
                let disable_notify = req.disable_notification;
                let protect = req.protect_content;
                async move {
                    relay_bot_message(
                        &settings_c,
                        &token_c,
                        &target_str,
                        &from_chat_c,
                        src_msg_id,
                        drop_author,
                        &btns_c,
                        disable_notify,
                        protect,
                    )
                    .await
                }
            },
        )
        .await
        else {
            break;
        };
        let target_str = effective_chat_id.to_string();
        match res {
            Ok(mid) => {
                sent += 1;
                if req.pin_after_send && sub.chat_type != "private" && mid > 0 {
                    let _ = pin_bot_chat_message(&settings, &existing.token, &target_str, mid)
                        .await;
                }
                if auto_del_mins > 0 && mid > 0 {
                    crate::scheduler::enqueue_pending_bot_auto_delete(
                        &state.storage,
                        crate::scheduler::PendingBotAutoDelete {
                            bot_id: existing.id.clone(),
                            chat_target: target_str,
                            message_id: mid,
                            delete_at_ts: chrono::Utc::now().timestamp()
                                + (auto_del_mins as i64) * 60,
                            retry_count: 0,
                        },
                    );
                }
            }
            Err(err) => {
                failed += 1;
                push_retryable_failed_chat(&mut failed_chat_ids, err.code, effective_chat_id);
                if err.code == 401 {
                    mark_bot_token_unauthorized(&state.storage, &existing.id, &err.description);
                    if errors.len() < 10 {
                        errors.push(format!("Bot Token 已失效 (401)，已中止剩余广播: {}", err.description));
                    }
                    break;
                } else if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, effective_chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    if !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_secs(wait)).await
                    {
                        break;
                    }
                }
                if errors.len() < 10 {
                    errors.push(format!("{} ({}): {}", sub.title, effective_chat_id, err.description));
                }
            }
        }
        if idx + 1 < targets.len()
            && !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_millis(delay_ms)).await
        {
            break;
        }
    }

    if sent > 0 {
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(sent as u64);
            b.updated_at = now_str();
        });
    }
    state.tasks.append_audit_log(
        "-",
        &format!("Bot 贴文{method_label}广播"),
        if sent > 0 { "成功" } else { "失败" },
        &format!(
            "{} : {from_chat}/{src_msg_id} · 目标 {} / 成功 {sent} / 失败 {failed}",
            existing.display_label(),
            targets.len()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "mode": "broadcast",
        "from_chat_id": from_chat,
        "source_message_id": src_msg_id,
        "total": targets.len(),
        "sent": sent,
        "failed": failed,
        "blocked_newly": blocked_newly,
        "failed_chat_ids": failed_chat_ids,
        "errors": errors,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct MatrixBotSubscriberSearchQuery {
    /// 模糊搜索关键词（匹配 chat_id / 昵称或群名 / @用户名 / 备注 / 渠道 / 标签 / 所属 Bot 名）
    #[serde(default)]
    pub q: Option<String>,
    /// 会话类型过滤：`all` | `private` | `group` | `channel`
    #[serde(default)]
    pub chat_type: Option<String>,
    /// 按订阅者业务分群标签精确过滤（忽略前导 `#` 与大小写）
    #[serde(default)]
    pub tag: Option<String>,
    /// 按首触 Deep-Link 推广渠道参数过滤（`"__direct__"` 表示无深链自然流量）
    #[serde(default)]
    pub campaign: Option<String>,
    /// 活跃态过滤：`all` | `active` | `blocked`
    #[serde(default)]
    pub status: Option<String>,
    /// 返回条数上限（1–500，默认 200）
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 跨全矩阵多 Bot 订阅者与群组资产全局检索接口（`GET /api/bots/subscribers/search`）：
/// 严格执行多租户标签隔离，支持按关键词/会话类型/标签/渠道/拉黑态精准检索，并返回跨 Bot 去重独立目标数（`unique_chats`）。
pub async fn search_matrix_bot_subscribers_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    axum::extract::Query(query): axum::extract::Query<MatrixBotSubscriberSearchQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let allowed_bots: std::collections::HashMap<String, ManagedBotRecord> = state
        .storage
        .list_managed_bots()?
        .into_iter()
        .filter(|b| principal_allows_bot(&principal, b))
        .map(|b| (b.id.clone(), b))
        .collect();

    let q_lower = query
        .q
        .as_deref()
        .map(|s| s.trim().trim_start_matches('@').to_lowercase())
        .unwrap_or_default();
    let ct_filter = match query
        .chat_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
        .as_str()
    {
        "" | "all" => "",
        "private" => "private",
        "group" | "groups" => "group",
        "channel" => "channel",
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的会话类型筛选「{other}」（仅支持 all / private / group / channel）"
            )));
        }
    };
    let raw_tag_query = query.tag.as_deref().unwrap_or("").trim();
    let tag_filter = if raw_tag_query.is_empty() {
        String::new()
    } else {
        let cleaned: String = raw_tag_query
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect::<String>()
            .trim()
            .to_ascii_lowercase();
        if cleaned.is_empty() {
            return Err(AppError::bad_request(
                "标签筛选参数无效（请勿仅包含 # 或控制字符）",
            ));
        }
        cleaned
    };
    let camp_filter = query
        .campaign
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let status_filter = match query
        .status
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
        .as_str()
    {
        "" | "all" => "",
        "active" => "active",
        "blocked" => "blocked",
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的活跃态筛选「{other}」（仅支持 all / active / blocked）"
            )));
        }
    };
    let limit = query.limit.unwrap_or(200).clamp(1, 500);

    let mut matched: Vec<(&ManagedBotRecord, BotSubscriberRecord)> = Vec::new();
    for sub in state.storage.list_all_bot_subscribers()? {
        let Some(bot) = allowed_bots.get(&sub.bot_id) else {
            continue;
        };
        match ct_filter {
            "private" if sub.chat_type != "private" => continue,
            "group" if !matches!(sub.chat_type.as_str(), "group" | "supergroup") => {
                continue;
            }
            "channel" if sub.chat_type != "channel" => continue,
            _ => {}
        }
        match status_filter {
            "active" if sub.blocked => continue,
            "blocked" if !sub.blocked => continue,
            _ => {}
        }
        if !tag_filter.is_empty()
            && !sub
                .tags
                .iter()
                .any(|t| t.trim().to_ascii_lowercase() == tag_filter)
        {
            continue;
        }
        if !camp_filter.is_empty() {
            let sp = sub.start_param.trim().to_ascii_lowercase();
            if camp_filter == "__direct__" {
                if !sp.is_empty() {
                    continue;
                }
            } else if sp != camp_filter {
                continue;
            }
        }
        if !q_lower.is_empty() {
            let cid_s = sub.chat_id.to_string();
            let hit = cid_s.contains(&q_lower)
                || sub.title.to_lowercase().contains(&q_lower)
                || sub.username.to_lowercase().contains(&q_lower)
                || sub.note.to_lowercase().contains(&q_lower)
                || sub.start_param.to_lowercase().contains(&q_lower)
                || sub.tags.iter().any(|t| t.to_lowercase().contains(&q_lower))
                || bot.name.to_lowercase().contains(&q_lower)
                || bot.username.to_lowercase().contains(&q_lower);
            if !hit {
                continue;
            }
        }
        matched.push((bot, sub));
    }

    matched.sort_by(|a, b| b.1.last_seen_at.cmp(&a.1.last_seen_at));
    let total_matched = matched.len();
    let active_matched = matched.iter().filter(|(_, s)| !s.blocked).count();
    let blocked_matched = total_matched.saturating_sub(active_matched);
    let unique_chats: HashSet<i64> = matched.iter().map(|(_, s)| s.chat_id).collect();
    let bots_matched: HashSet<&str> = matched.iter().map(|(b, _)| b.id.as_str()).collect();

    let items: Vec<serde_json::Value> = matched
        .into_iter()
        .take(limit)
        .map(|(bot, sub)| {
            json!({
                "bot_id": bot.id,
                "bot_name": bot.name,
                "bot_username": bot.username,
                "bot_label": bot.display_label(),
                "chat_id": sub.chat_id,
                "chat_type": sub.chat_type,
                "title": sub.title,
                "username": sub.username,
                "last_text": sub.last_text,
                "start_param": sub.start_param,
                "tags": sub.tags,
                "note": sub.note,
                "blocked": sub.blocked,
                "first_seen_at": sub.first_seen_at,
                "last_seen_at": sub.last_seen_at,
            })
        })
        .collect();

    Ok(Json(json!({
        "ok": true,
        "total_matched": total_matched,
        "active_matched": active_matched,
        "blocked_matched": blocked_matched,
        "unique_chats": unique_chats.len(),
        "bots_matched": bots_matched.len(),
        "returned": items.len(),
        "items": items,
    })))
}

/// 通过 `multipart/form-data` 直接上传 2–10 张本地图片并调用 `sendMediaGroup` 单发或广播原生 Telegram 相册（免图床，`POST /api/bots/{id}/send-media-group-upload`）。
/// 广播模式下仅首条上传二进制图片并缓存返回的 Telegram `file_id` 列表，后续目标直接复用极速群发。
pub async fn send_bot_media_group_upload_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    mut multipart: axum::extract::Multipart,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let mut mode = "single".to_string();
    let mut chat_id = String::new();
    let mut scope = "all".to_string();
    let mut campaign_filter: Option<String> = None;
    let mut tag_filter: Option<String> = None;
    let mut chat_ids: Option<Vec<i64>> = None;
    let mut caption = String::new();
    let mut parse_mode = "html".to_string();
    let mut disable_notification = false;
    let mut protect_content = false;
    let mut has_spoiler = false;
    let mut auto_delete_after_mins: u64 = 0;
    let mut delay_ms: u64 = 120;
    let mut uploaded: Vec<(String, String, Vec<u8>)> = Vec::new();
    let mut total_bytes: usize = 0;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传相册表单解析失败: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        if field.file_name().is_some()
            || name == "files"
            || name == "file"
            || name.starts_with("photo")
        {
            if uploaded.len() >= 10 {
                return Err(AppError::bad_request(
                    "Telegram 单组相册最多包含 10 张图片",
                ));
            }
            let fname = field
                .file_name()
                .map(|f| sanitize_bot_upload_filename(f, "photo.jpg"))
                .unwrap_or_else(|| "photo.jpg".to_string());
            let ctype = field
                .content_type()
                .map(|ct| sanitize_bot_upload_content_type(ct, "application/octet-stream"))
                .unwrap_or_else(|| "image/jpeg".to_string());
            let bytes = field
                .bytes()
                .await
                .map_err(|e| AppError::bad_request(format!("读取相册图片失败: {e}")))?;
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > 10 * 1024 * 1024 {
                return Err(AppError::bad_request(format!(
                    "单张相册图片「{fname}」不能超过 10 MB"
                )));
            }
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > 25 * 1024 * 1024 {
                return Err(AppError::bad_request("相册全部图片合计体积不能超过 25 MB"));
            }
            let lower_name = fname.to_ascii_lowercase();
            let valid_img = ctype.starts_with("image/")
                || lower_name.ends_with(".jpg")
                || lower_name.ends_with(".jpeg")
                || lower_name.ends_with(".png")
                || lower_name.ends_with(".webp");
            if !valid_img {
                return Err(AppError::bad_request(format!(
                    "文件「{fname}」不是支持的 JPG / PNG / WebP 图片格式"
                )));
            }
            let final_ct = if ctype.starts_with("image/") {
                ctype
            } else if lower_name.ends_with(".png") {
                "image/png".to_string()
            } else if lower_name.ends_with(".webp") {
                "image/webp".to_string()
            } else {
                "image/jpeg".to_string()
            };
            // 安全解码校验图片字节合法性（防伪造扩展名/多态文件或解压炸弹，与单图上传接口保持一致）
            let check_bytes = bytes.to_vec();
            tokio::task::spawn_blocking(move || {
                crate::telegram::account_ops::decode_image_safely(&check_bytes).map(|_| ())
            })
            .await
            .map_err(|e| AppError::internal(format!("校验相册图片线程异常: {e}")))??;
            uploaded.push((fname, final_ct, bytes.to_vec()));
            if uploaded.len() > 10 {
                return Err(AppError::bad_request(
                    "Telegram 单组相册最多包含 10 张图片",
                ));
            }
        } else {
            let txt = field
                .text()
                .await
                .map_err(|e| AppError::bad_request(format!("表单字段「{name}」读取失败: {e}")))?;
            match name.as_str() {
                "mode" => mode = txt.trim().to_ascii_lowercase(),
                "chat_id" => chat_id = txt.trim().to_string(),
                "scope" => scope = txt.trim().to_ascii_lowercase(),
                "campaign_filter" if !txt.trim().is_empty() => campaign_filter = Some(txt),
                "tag_filter" if !txt.trim().is_empty() => tag_filter = Some(txt),
                "chat_ids" => {
                    let parsed_ids = parse_multipart_bot_chat_ids(&txt)?;
                    chat_ids = if parsed_ids.is_empty() {
                        None
                    } else {
                        Some(parsed_ids)
                    };
                }
                "caption" | "text" => caption = txt,
                "parse_mode" if !txt.trim().is_empty() => parse_mode = txt.trim().to_string(),
                "disable_notification" => {
                    disable_notification = matches!(
                        txt.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes"
                    );
                }
                "protect_content" => {
                    protect_content = matches!(
                        txt.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes"
                    );
                }
                "has_spoiler" => {
                    has_spoiler = matches!(
                        txt.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes"
                    );
                }
                "auto_delete_after_mins" => {
                    auto_delete_after_mins = txt.trim().parse::<u64>().unwrap_or(0).min(1440);
                }
                "delay_ms" => {
                    delay_ms = txt.trim().parse::<u64>().unwrap_or(120).clamp(50, 5000);
                }
                _ => {}
            }
        }
    }

    let delivery_mode = validate_bot_delivery_mode(&mode)?;
    if uploaded.len() < 2 || uploaded.len() > 10 {
        return Err(AppError::bad_request(
            "请上传 2 到 10 张本地图片以组成原生 Telegram 相册",
        ));
    }
    if caption.trim().encode_utf16().count() > 1024 {
        return Err(AppError::bad_request("相册首图配文不能超过 1024 个字符"));
    }
    ensure_bot_token_usable(&existing)?;

    let settings = state.storage.get_settings()?;
    let parts: Vec<BotAlbumPhotoPart<'_>> = uploaded
        .iter()
        .map(|(f, ct, b)| BotAlbumPhotoPart {
            filename: f.as_str(),
            content_type: ct.as_str(),
            bytes: b.as_slice(),
        })
        .collect();

    if delivery_mode != "broadcast" {
        let target = chat_id.trim();
        if target.is_empty() {
            return Err(AppError::bad_request("请输入目标 Chat ID 或公开 @频道名"));
        }
        let (parsed_mgu_chat, parsed_mgu_tid) = parse_bot_chat_target_and_thread(target);
        let (msg_ids, _fids) = send_bot_media_group_bytes(
            &settings,
            &existing.token,
            target,
            &parts,
            &caption,
            &parse_mode,
            disable_notification,
            protect_content,
            has_spoiler,
        )
        .await
        .map_err(|err| handle_single_bot_send_error(&state.storage, &existing.id, target, err))?;
        if auto_delete_after_mins > 0 {
            let del_ts = chrono::Utc::now().timestamp() + (auto_delete_after_mins as i64) * 60;
            for &mid in &msg_ids {
                crate::scheduler::enqueue_pending_bot_auto_delete(
                    &state.storage,
                    crate::scheduler::PendingBotAutoDelete {
                        bot_id: existing.id.clone(),
                        chat_target: target.to_string(),
                        message_id: mid,
                        delete_at_ts: del_ts,
                        retry_count: 0,
                    },
                );
            }
        }
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(1);
            b.updated_at = now_str();
        });
        let first_mid = msg_ids.first().copied().unwrap_or(0);
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "manual".to_string(),
            chat_id: parsed_mgu_chat.parse::<i64>().unwrap_or(0),
            message_id: first_mid,
            thread_id: parsed_mgu_tid.unwrap_or(0),
            group_chat_id: 0,
            sender_user_id: 0,
            chat_type: "manual".to_string(),
            sender_name: target.to_string(),
            username: String::new(),
            text: format!(
                "[本地相册 {} 图] {}",
                uploaded.len(),
                caption.trim().chars().take(320).collect::<String>()
            ),
            note: if auto_delete_after_mins > 0 {
                format!("sendMediaGroup 直传 · {auto_delete_after_mins}分钟后自毁")
            } else {
                "sendMediaGroup 本地多图直传".to_string()
            },
            created_at: now_str(),
            ..Default::default()
        });
        state.tasks.append_audit_log(
            "-",
            "Bot 本地相册直传推送",
            "成功",
            &format!("{} -> {} ({} 张图)", existing.display_label(), target, uploaded.len()),
            &principal.username,
        );
        return Ok(Json(json!({
            "ok": true,
            "mode": "single",
            "photo_count": uploaded.len(),
            "message_ids": msg_ids,
            "message_id": first_mid,
        })));
    }

    let (clean_scope, clean_tag_filter) =
        validate_bot_broadcast_filters(&scope, tag_filter.as_deref())?;
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &clean_scope,
        campaign_filter.as_deref(),
        clean_tag_filter.as_deref(),
        chat_ids.as_deref(),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前范围/渠道/标签筛选下暂无活跃订阅者或群组",
        ));
    }

    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
    let mut failed_chat_ids: Vec<i64> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut cached_file_ids: Option<Vec<String>> = None;

    for (idx, sub) in targets.iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let rendered_caption =
            crate::telegram::bot_ops::render_bot_reply_template_with_context_for_mode(
                &caption,
                &sub.title,
                &sub.username,
                sub.chat_id,
                &existing.name,
                &sub.start_param,
                "",
                &parse_mode,
            );
        let Some((res, effective_chat_id)) = send_bot_to_subscriber_resilient(
            &state.shutdown_cancel,
            &state.storage,
            &existing.id,
            sub.chat_id,
            |target_str| {
                let settings_c = settings.clone();
                let token_c = existing.token.clone();
                let cached_fids_c = cached_file_ids.clone();
                let caption_c = rendered_caption.clone();
                let parse_mode_c = parse_mode.clone();
                let uploaded_c = uploaded.clone();
                async move {
                    if let Some(ref fids) = cached_fids_c {
                        send_bot_media_group(
                            &settings_c,
                            &token_c,
                            &target_str,
                            fids,
                            &caption_c,
                            &parse_mode_c,
                            disable_notification,
                            protect_content,
                            has_spoiler,
                        )
                        .await
                    } else {
                        let local_parts: Vec<BotAlbumPhotoPart<'_>> = uploaded_c
                            .iter()
                            .map(|(n, ct, b)| BotAlbumPhotoPart {
                                filename: n.as_str(),
                                content_type: ct.as_str(),
                                bytes: b.as_slice(),
                            })
                            .collect();
                        send_bot_media_group_bytes(
                            &settings_c,
                            &token_c,
                            &target_str,
                            &local_parts,
                            &caption_c,
                            &parse_mode_c,
                            disable_notification,
                            protect_content,
                            has_spoiler,
                        )
                        .await
                    }
                }
            },
        )
        .await
        else {
            break;
        };
        let target_str = effective_chat_id.to_string();
        match res {
            Ok((msg_ids, fids)) => {
                sent += 1;
                if cached_file_ids.is_none() && fids.len() == uploaded.len() {
                    cached_file_ids = Some(fids);
                }
                if auto_delete_after_mins > 0 {
                    let del_ts =
                        chrono::Utc::now().timestamp() + (auto_delete_after_mins as i64) * 60;
                    for &mid in &msg_ids {
                        crate::scheduler::enqueue_pending_bot_auto_delete(
                            &state.storage,
                            crate::scheduler::PendingBotAutoDelete {
                                bot_id: existing.id.clone(),
                                chat_target: target_str.clone(),
                                message_id: mid,
                                delete_at_ts: del_ts,
                                retry_count: 0,
                            },
                        );
                    }
                }
            }
            Err(err) => {
                failed += 1;
                push_retryable_failed_chat(&mut failed_chat_ids, err.code, effective_chat_id);
                if err.code == 401 {
                    mark_bot_token_unauthorized(&state.storage, &existing.id, &err.description);
                    if errors.len() < 10 {
                        errors.push(format!("Bot Token 已失效 (401)，已中止剩余广播: {}", err.description));
                    }
                    break;
                } else if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, effective_chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    if !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_secs(wait)).await
                    {
                        break;
                    }
                }
                if errors.len() < 10 {
                    errors.push(format!("{} ({}): {}", sub.title, effective_chat_id, err.description));
                }
            }
        }
        if idx + 1 < targets.len()
            && !sleep_cancel_aware(&state.shutdown_cancel, Duration::from_millis(delay_ms)).await
        {
            break;
        }
    }

    if sent > 0 {
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(sent as u64);
            b.updated_at = now_str();
        });
    }
    state.tasks.append_audit_log(
        "-",
        "Bot 本地相册直传广播",
        if sent > 0 { "成功" } else { "失败" },
        &format!(
            "{} · {} 张图 · 目标 {} / 成功 {sent} / 失败 {failed}",
            existing.display_label(),
            uploaded.len(),
            targets.len()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "mode": "broadcast",
        "photo_count": uploaded.len(),
        "total": targets.len(),
        "sent": sent,
        "failed": failed,
        "blocked_newly": blocked_newly,
        "failed_chat_ids": failed_chat_ids,
        "reused_file_ids": cached_file_ids.is_some(),
        "errors": errors,
    })))
}

// ============================================================================
// Persistent Bot Live Chat Inbox (持久化双向客服对话台)
// ============================================================================

#[derive(Debug, Default, Deserialize)]
pub struct BotInboxThreadsQuery {
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub unread_only: Option<bool>,
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 读取跨 Bot 或单 Bot 的持久化双向客服会话列表（`GET /api/bots/inbox/threads`），按未读与最近活跃倒序排列。
pub async fn list_bot_inbox_threads_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(query): Query<BotInboxThreadsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let res = tokio::task::spawn_blocking(move || -> AppResult<serde_json::Value> {
        let bots: Vec<ManagedBotRecord> = storage
            .list_managed_bots()?
            .into_iter()
            .filter(|b| principal_allows_bot(&principal_b, b))
            .collect();
        let bot_filter = query
            .bot_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bot_map: std::collections::HashMap<String, &ManagedBotRecord> = bots
            .iter()
            .filter(|b| bot_filter.is_none_or(|want| b.id == want))
            .map(|b| (b.id.clone(), b))
            .collect();
        if bot_map.is_empty() {
            return Ok(json!({
                "threads": [],
                "total_threads": 0,
                "total_unread": 0,
            }));
        }

        let all_subs = storage.list_all_bot_subscribers().unwrap_or_default();
        let mut sub_map: std::collections::HashMap<(String, i64), crate::models::BotSubscriberRecord> =
            std::collections::HashMap::new();
        for s in all_subs {
            if bot_map.contains_key(&s.bot_id) {
                sub_map.insert((s.bot_id.clone(), s.chat_id), s);
            }
        }

        let msgs = storage.list_all_bot_chat_messages()?;
        let mut grouped: std::collections::HashMap<
            (String, i64),
            crate::models::BotChatThreadSummary,
        > = std::collections::HashMap::new();

        for m in msgs {
            let Some(bot) = bot_map.get(&m.bot_id) else {
                continue;
            };
            let key = (m.bot_id.clone(), m.chat_id);
            let entry = grouped.entry(key.clone()).or_insert_with(|| {
                let sub = sub_map.get(&key);
                let title = sub
                    .map(|s| s.title.clone())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        let t = m.chat_title.trim();
                        if t.is_empty() { None } else { Some(t.to_string()) }
                    })
                    .unwrap_or_else(|| format!("Chat {}", m.chat_id));
                let uname = sub
                    .map(|s| s.username.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| m.username.clone());
                crate::models::BotChatThreadSummary {
                    bot_id: bot.id.clone(),
                    bot_name: bot.name.clone(),
                    bot_username: bot.username.clone(),
                    chat_id: m.chat_id,
                    chat_title: title,
                    username: uname,
                    chat_type: sub
                        .map(|s| s.chat_type.clone())
                        .unwrap_or_else(|| {
                            if m.chat_id < 0 { "group" } else { "private" }.to_string()
                        }),
                    tags: sub.map(|s| s.tags.clone()).unwrap_or_default(),
                    blocked: sub.map(|s| s.blocked).unwrap_or(false),
                    unread_count: 0,
                    last_message: String::new(),
                    last_direction: String::new(),
                    last_at: String::new(),
                    message_count: 0,
                }
            });
            entry.message_count += 1;
            if m.direction == "in" && !m.read {
                entry.unread_count += 1;
            }
            if m.created_at >= entry.last_at {
                entry.last_at = m.created_at.clone();
                entry.last_direction = m.direction.clone();
                entry.last_message = if !m.text.trim().is_empty() {
                    m.text.chars().take(120).collect()
                } else if !m.media_label.is_empty() {
                    format!("[{}]", m.media_label)
                } else {
                    "(交互消息)".to_string()
                };
            }
        }

        // 将最近活跃但尚无持久化对话记录的私聊订阅者也补充为可主动开聊会话（最多补至 200 条）
        for ((bid, cid), sub) in &sub_map {
            if grouped.contains_key(&(bid.clone(), *cid)) || sub.chat_type != "private" {
                continue;
            }
            let Some(bot) = bot_map.get(bid) else {
                continue;
            };
            grouped.insert(
                (bid.clone(), *cid),
                crate::models::BotChatThreadSummary {
                    bot_id: bot.id.clone(),
                    bot_name: bot.name.clone(),
                    bot_username: bot.username.clone(),
                    chat_id: *cid,
                    chat_title: if sub.title.trim().is_empty() {
                        format!("User {cid}")
                    } else {
                        sub.title.clone()
                    },
                    username: sub.username.clone(),
                    chat_type: sub.chat_type.clone(),
                    tags: sub.tags.clone(),
                    blocked: sub.blocked,
                    unread_count: 0,
                    last_message: String::new(),
                    last_direction: String::new(),
                    last_at: sub.last_seen_at.clone(),
                    message_count: 0,
                },
            );
        }

        let unread_only = query.unread_only.unwrap_or(false);
        let q_lower = query
            .q
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        let mut threads: Vec<_> = grouped.into_values().collect();
        let total_unread: usize = threads.iter().map(|t| t.unread_count).sum();
        threads.retain(|t| {
            if unread_only && t.unread_count == 0 {
                return false;
            }
            if let Some(ref ql) = q_lower {
                let hit = t.chat_title.to_lowercase().contains(ql)
                    || t.username.to_lowercase().contains(ql)
                    || t.bot_name.to_lowercase().contains(ql)
                    || t.bot_username.to_lowercase().contains(ql)
                    || t.last_message.to_lowercase().contains(ql)
                    || t.chat_id.to_string().contains(ql)
                    || t.tags.iter().any(|tg| tg.to_lowercase().contains(ql));
                if !hit {
                    return false;
                }
            }
            true
        });
        threads.sort_by(|a, b| {
            let a_u = a.unread_count > 0;
            let b_u = b.unread_count > 0;
            b_u.cmp(&a_u)
                .then_with(|| b.last_at.cmp(&a.last_at))
                .then_with(|| b.message_count.cmp(&a.message_count))
        });
        let total_threads = threads.len();
        let cap = query.limit.unwrap_or(100).clamp(1, 200);
        threads.truncate(cap);
        Ok(json!({
            "threads": threads,
            "total_threads": total_threads,
            "total_unread": total_unread,
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("加载 Bot 客服会话失败: {e}")))??;
    Ok(Json(res))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotInboxMessagesQuery {
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 读取指定 Bot × 指定客户会话的完整持久化气泡消息 + 订阅者档案 + CRM 线索关联（`GET /api/bots/{id}/inbox/{chat_id}/messages`）。
pub async fn list_bot_inbox_messages_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((bot_id, chat_id)): Path<(String, i64)>,
    Query(query): Query<BotInboxMessagesQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let storage = state.storage.clone();
    let bid = existing.id.clone();
    let principal_b = principal.clone();
    let lim = query.limit.unwrap_or(100).clamp(1, 120);
    let res = tokio::task::spawn_blocking(move || -> AppResult<serde_json::Value> {
        let messages = storage.list_bot_chat_messages(&bid, chat_id, lim)?;
        let subscriber = storage
            .list_bot_subscribers(&bid)
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.chat_id == chat_id);
        let crm_lead = if chat_id > 0 {
            if let Some(lead) = storage.get_lead_by_user_id(chat_id).ok().flatten() {
                let timeline = storage.list_lead_timeline(chat_id).unwrap_or_default();
                let is_bl = storage.dedup_is_blacklisted(chat_id).unwrap_or(false);
                let score = crate::models::compute_lead_intent_score(&lead, timeline.len(), is_bl);
                let mut v = serde_json::to_value(&lead).unwrap_or_else(|_| json!({}));
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("intent_score".to_string(), json!(score));
                    obj.insert("timeline_count".to_string(), json!(timeline.len()));
                    let preview: Vec<_> = timeline.into_iter().take(8).collect();
                    obj.insert("recent_timeline".to_string(), json!(preview));
                }
                Some(v)
            } else {
                None
            }
        } else {
            None
        };
        let cross_touchpoints = crate::api::history::collect_customer_cross_touchpoints(
            &storage,
            &principal_b,
            chat_id,
            None,
            Some(&bid),
        );
        Ok(json!({
            "bot_id": bid,
            "chat_id": chat_id,
            "messages": messages,
            "subscriber": subscriber,
            "crm_lead": crm_lead,
            "cross_touchpoints": cross_touchpoints,
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("读取 Bot 会话记录失败: {e}")))??;
    Ok(Json(res))
}

/// 将指定 Bot × 指定会话的全部未读客户来信标记为已读（`POST /api/bots/{id}/inbox/{chat_id}/read`）。
pub async fn mark_bot_inbox_read_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((bot_id, chat_id)): Path<(String, i64)>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let storage = state.storage.clone();
    let bid = existing.id.clone();
    let marked = tokio::task::spawn_blocking(move || storage.mark_bot_chat_read(&bid, chat_id))
        .await
        .map_err(|e| AppError::internal(format!("标记 Bot 会话已读失败: {e}")))??;
    Ok(Json(json!({
        "ok": true,
        "marked": marked,
    })))
}

/// 删除指定托管 Bot 下单个客户会话（`chat_id`）的持久化客服聊天记录（`DELETE /api/bots/{id}/inbox/{chat_id}`）。
pub async fn delete_bot_inbox_thread_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((bot_id, chat_id)): Path<(String, i64)>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let storage = state.storage.clone();
    let bid = existing.id.clone();
    let removed = tokio::task::spawn_blocking(move || storage.delete_bot_chat_thread(&bid, chat_id))
        .await
        .map_err(|e| AppError::internal(format!("删除 Bot 客服会话记录失败: {e}")))??;
    if removed > 0 {
        state.tasks.append_audit_log(
            "-",
            "清理 Bot 客服会话",
            "成功",
            &format!("Bot {} 会话 {} 已清理 {removed} 条消息记录", existing.display_label(), chat_id),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "removed": removed,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct MarkAllBotInboxReadReq {
    #[serde(default)]
    pub bot_id: Option<String>,
}

/// 一键批量将指定托管 Bot（或调用方权限范围内的全部托管 Bot）未读入站客服消息清零标为已读（`POST /api/bots/inbox/read-all`）。
pub async fn mark_all_bot_inbox_read_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<MarkAllBotInboxReadReq>,
) -> AppResult<Json<serde_json::Value>> {
    let target_ids: Vec<String> = if let Some(bid) = req
        .bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let existing = load_authorized_bot(&state, &principal, bid)?;
        vec![existing.id]
    } else {
        state
            .storage
            .list_managed_bots()?
            .into_iter()
            .filter(|b| principal_allows_bot(&principal, b))
            .map(|b| b.id)
            .collect()
    };
    let storage = state.storage.clone();
    let (marked, threads_cleared) = tokio::task::spawn_blocking(move || {
        let allowed_set: HashSet<&str> = target_ids.iter().map(String::as_str).collect();
        storage.mark_all_bot_chat_read_for_bots(&allowed_set)
    })
    .await
    .map_err(|e| AppError::internal(format!("批量标记 Bot 会话已读失败: {e}")))??;
    if marked > 0 {
        state.tasks.append_audit_log(
            "-",
            "Bot 客服批量标已读",
            "成功",
            &format!("清理 {threads_cleared} 个会话共 {marked} 条未读消息"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "marked": marked,
        "threads_cleared": threads_cleared,
    })))
}

fn default_bot_inbox_parse_mode() -> String {
    "html".to_string()
}

/// 校验并归一化 Bot 客服对话台回复的 `parse_mode`（支持 `html` / `markdown` / `plain`，默认 `html`）。
pub(crate) fn normalize_bot_inbox_parse_mode(raw: &str) -> AppResult<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "html" => Ok("html"),
        "markdown" | "md" => Ok("markdown"),
        "plain" | "text" => Ok("plain"),
        other => Err(AppError::bad_request(format!(
            "不支持的 Bot 回复排版模式「{other}」，仅允许 html / markdown / plain"
        ))),
    }
}

/// 解析指定 Bot 会话 `chat_id` 对应的订阅者真实显示名与 `@username`（优先复用已建档订阅者信息，
/// 避免坐席通过传图/传文档回复后用纯数字 `chat_id` 污染双向客服会话列表标题）。
pub(crate) fn resolve_bot_subscriber_identity(
    storage: &crate::storage::Storage,
    bot_id: &str,
    chat_id: i64,
    fallback_title: &str,
) -> (String, String) {
    let sub = storage
        .list_bot_subscribers(bot_id)
        .unwrap_or_default()
        .into_iter()
        .find(|s| s.chat_id == chat_id);
    let title = sub
        .as_ref()
        .map(|s| s.title.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let fb = fallback_title.trim();
            if !fb.is_empty() {
                fb.to_string()
            } else {
                format!("Chat {chat_id}")
            }
        });
    let username = sub
        .as_ref()
        .map(|s| s.username.trim().to_string())
        .unwrap_or_default();
    (title, username)
}

/// 为 Bot 双向客服 AI 拟稿构建按相关性检索的企业知识库上下文（与全站自动回复/人工收件箱共用
/// `select_relevant_kb_entries_for_categories` 排序召回引擎，避免大知识库全量塞入挤掉真正命中的 FAQ）。
pub(crate) fn build_bot_inbox_ai_kb_context(
    all_kb: &[crate::models::KnowledgeBaseEntry],
    customer_text: &str,
    hint: &str,
    kb_categories: &[String],
) -> String {
    let clean_hint: String = hint
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(400)
        .collect();
    let kb_query = if clean_hint.trim().is_empty() {
        customer_text.to_string()
    } else {
        format!("{customer_text} {}", clean_hint.trim())
    };
    let matched = crate::notify::select_relevant_kb_entries_for_categories(
        all_kb,
        &kb_query,
        kb_categories,
        6,
    );
    crate::notify::format_kb_context(&matched)
}

#[derive(Debug, Deserialize)]
pub struct BotInboxReplyReq {
    pub text: String,
    #[serde(default = "default_bot_inbox_parse_mode")]
    pub parse_mode: String,
    #[serde(default)]
    pub reply_to_message_id: Option<i64>,
    #[serde(default)]
    pub photo_url: Option<String>,
}

/// 客服在 Bot 双向对话台直接回复客户（`POST /api/bots/{id}/inbox/{chat_id}/reply`），
/// 严格执行 UTF-16 长度与配图 SSRF 校验、自动处理 429 频控重试与普通群升级超级群迁移重投，
/// 同步持久化消息、清零未读并记录 CRM 时间线。
pub async fn reply_bot_inbox_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((bot_id, chat_id)): Path<(String, i64)>,
    Json(req): Json<BotInboxReplyReq>,
) -> AppResult<Json<serde_json::Value>> {
    if chat_id == 0 || chat_id == i64::MIN {
        return Err(AppError::bad_request("无效的目标会话 chat_id"));
    }
    validate_bot_text_and_photo_url(
        &req.text,
        req.photo_url.as_deref(),
        "请输入回复正文或提供图片链接",
    )?;
    let parse_mode = normalize_bot_inbox_parse_mode(&req.parse_mode)?;
    let clean_text = req.text.trim();
    let photo_url = req
        .photo_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    ensure_bot_token_usable(&existing)?;
    let settings = state.storage.get_settings()?;
    let reply_to_mid = req.reply_to_message_id.filter(|&id| id > 0);
    let Some((send_res, effective_chat_id)) = send_bot_to_subscriber_resilient(
        &state.shutdown_cancel,
        &state.storage,
        &existing.id,
        chat_id,
        |target_str| {
            let settings_ref = &settings;
            let token_ref = &existing.token;
            async move {
                send_bot_message_ext(
                    settings_ref,
                    token_ref,
                    &target_str,
                    clean_text,
                    parse_mode,
                    photo_url,
                    None,
                    false,
                    false,
                    false,
                    reply_to_mid,
                    false,
                    None,
                    None,
                )
                .await
            }
        },
    )
    .await
    else {
        return Err(AppError::bad_request("服务正在关闭，已取消发送回复"));
    };
    let effective_target_str = effective_chat_id.to_string();
    let msg_id = send_res.map_err(|err| {
        handle_single_bot_send_error(&state.storage, &existing.id, &effective_target_str, err)
    })?;

    let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
        b.total_sent = b.total_sent.saturating_add(1);
        b.updated_at = now_str();
    });
    let _ = state.storage.mark_bot_chat_read(&existing.id, effective_chat_id);
    let (chat_title, uname) = resolve_bot_subscriber_identity(
        &state.storage,
        &existing.id,
        effective_chat_id,
        &format!("Chat {effective_chat_id}"),
    );

    let saved = state.storage.append_bot_chat_message(
        crate::models::BotChatMessageRecord {
            id: format!("bcm_{}", uuid::Uuid::new_v4().simple()),
            bot_id: existing.id.clone(),
            chat_id: effective_chat_id,
            chat_title: chat_title.clone(),
            username: uname.clone(),
            direction: "out".to_string(),
            sender_name: principal.username.clone(),
            kind: "agent_reply".to_string(),
            text: clean_text.to_string(),
            media_label: if photo_url.is_some() {
                "图片".to_string()
            } else {
                String::new()
            },
            tg_message_id: if msg_id > 0 { Some(msg_id) } else { None },
            read: true,
            created_at: now_str(),
        },
    )?;

    BotRunnerManager::global().record_event(BotActivityEvent {
        id: saved.id.clone(),
        bot_id: existing.id.clone(),
        direction: "out".to_string(),
        kind: "agent_reply".to_string(),
        chat_id: effective_chat_id,
        message_id: msg_id,
        thread_id: 0,
        group_chat_id: 0,
        sender_user_id: 0,
        business_connection_id: String::new(),
        chat_type: if effective_chat_id < 0 { "group" } else { "private" }.to_string(),
        sender_name: chat_title,
        username: uname,
        text: clean_text.chars().take(160).collect(),
        note: format!("坐席 {} 回复 (msg #{msg_id})", principal.username),
        created_at: saved.created_at.clone(),
    });

    if effective_chat_id > 0
        && state
            .storage
            .get_lead_by_user_id(effective_chat_id)
            .ok()
            .flatten()
            .is_some()
    {
        let _ = state.storage.append_lead_timeline_event(
            effective_chat_id,
            "bot_interact",
            "Bot 客服人工回复",
            &clean_text.chars().take(120).collect::<String>(),
            &format!("{} ({})", principal.username, existing.display_label()),
        );
    }

    Ok(Json(json!({
        "ok": true,
        "message_id": msg_id,
        "effective_chat_id": effective_chat_id,
        "migrated": effective_chat_id != chat_id,
        "message": saved,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct BotInboxAiDraftReq {
    #[serde(default)]
    pub hint: String,
}

/// 基于 Bot 持久化多轮对话 + 企业知识库相关性检索 + Bot 人设提示词生成 AI 回复草稿（`POST /api/bots/{id}/inbox/{chat_id}/ai-draft`）。
pub async fn ai_draft_bot_inbox_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((bot_id, chat_id)): Path<(String, i64)>,
    Json(req): Json<BotInboxAiDraftReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let settings = state.storage.get_settings()?;
    if !settings.translate_enabled
        || settings.translate_api_key.trim().is_empty()
        || settings.translate_api_url.trim().is_empty()
    {
        return Err(AppError::bad_request(
            "尚未在「系统设置」中开启并配置 AI 大模型接口密钥，无法生成 AI 回复草稿",
        ));
    }
    let recent = state.storage.list_bot_chat_messages(&existing.id, chat_id, 10)?;
    let last_in = recent
        .iter()
        .rev()
        .find(|m| m.direction == "in" && !m.text.trim().is_empty());
    let customer_text = last_in
        .map(|m| m.text.as_str())
        .unwrap_or("你好，想了解一下相关服务和报价");
    let customer_name = last_in
        .map(|m| m.chat_title.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("客户");
    let customer_uname = last_in.map(|m| m.username.as_str()).unwrap_or("");

    let clean_hint: String = req
        .hint
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(400)
        .collect();
    let all_kb = state.storage.list_kb_entries().unwrap_or_default();
    let kb_ctx = build_bot_inbox_ai_kb_context(
        &all_kb,
        customer_text,
        &clean_hint,
        &existing.kb_categories,
    );
    let mut sys_prompt = if !existing.ai_prompt.trim().is_empty() {
        existing.ai_prompt.trim().to_string()
    } else {
        format!(
            "你是 Telegram 托管机器人「{}」的人工客服辅助助手，请根据上下文拟定一段专业、礼貌、简短自然的中文回复草稿。",
            existing.name
        )
    };
    if !clean_hint.trim().is_empty() {
        sys_prompt.push_str("\n坐席补充意图：");
        sys_prompt.push_str(clean_hint.trim());
    }
    let history: Vec<(bool, String)> = recent
        .iter()
        .rev()
        .take(8)
        .rev()
        .filter(|m| !m.text.trim().is_empty())
        .map(|m| (m.direction == "out", m.text.trim().to_string()))
        .collect();
    let display_customer = if customer_uname.is_empty() {
        customer_name.to_string()
    } else {
        format!("{customer_name} (@{customer_uname})")
    };
    let draft = crate::notify::generate_ai_auto_reply(
        &settings,
        &sys_prompt,
        &kb_ctx,
        &history,
        &display_customer,
        customer_text,
    )
    .await?;
    Ok(Json(json!({
        "ok": true,
        "draft": draft.trim(),
    })))
}
