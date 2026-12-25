//! Telegram 多 Bot 矩阵管理 HTTP API 模块。
//!
//! 支持多 Bot 添加/批量导入、在线 `getMe` / `getWebhookInfo` / `getMyCommands` / 简介全量同步、
//! 在线修改 Bot 资料与斜杠命令菜单、HTTPS Webhook 绑定/清除、内置 7×24 长轮询自动回复与内联键盘菜单、
//! AI + 企业知识库私聊兜底、单发/全量订阅者群发广播、订阅者与关联群组目录管理，以及一键设为系统告警 Bot。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{
    BotAutoReplyRule, BotCommandItem, BotInlineArticle, BotInlineButton, BotSubscriberRecord,
    ManagedBotPublicView, ManagedBotRecord,
};
use crate::notify::validate_telegram_bot_token;
use crate::storage::now_str;
use crate::telegram::bot_ops::{
    BotActivityEvent, BotAlbumPhotoPart, BotDefaultAdminRights, BotMenuButtonConfig, BotPollConfig,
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
    normalize_bot_language_code,
    normalize_group_captcha_timeout_mins, parse_batch_bot_import_lines, parse_bot_chat_target_and_thread,
    parse_bot_relay_source,
    parse_bot_subscribers_import_lines, perform_bot_chat_action_ext, perform_bot_chat_governance,
    perform_bot_forum_topic_action, perform_bot_message_action, perform_bot_set_chat_permissions,
    pin_bot_chat_message, process_bot_updates_batch,
    refund_bot_star_payment, relay_bot_message, resolve_multi_bot_target_reply_markup,
    resolve_send_bot_reply_markup,
    revoke_bot_chat_invite_link, sanitize_bot_reply_keyboard,
    select_bot_group_subscribers_for_audit, send_bot_document_bytes, send_bot_document_file_id,
    send_bot_media_group, send_bot_media_group_bytes, send_bot_message_full,
    send_bot_message_with_markup, send_bot_photo_bytes_ext, send_bot_photo_file_id, send_bot_poll,
    send_bot_stars_invoice,
    set_bot_chat_photo_bytes, set_bot_default_admin_rights_on_tg, set_bot_menu_button_on_tg,
    set_bot_webhook_on_tg, should_skip_matrix_broadcast_duplicate,
    simulate_bot_auto_reply_in_chat, simulate_bot_inline_query, sync_bot_commands_on_tg,
    sync_bot_commands_with_scope_on_tg, test_bot_webhook_endpoint, to_public_view,
    update_bot_profile_on_tg, validate_and_build_bot_poll_payload, validate_bot_antispam_config,
    validate_bot_auto_replies, validate_bot_chat_action_params_ext,
    validate_bot_force_sub_config, validate_bot_inline_articles,
    validate_bot_keyboard_mode_for_batch, validate_bot_media_group_photos,
    validate_bot_stars_invoice, validate_bot_stars_refund, validate_bot_token_rotation_identity,
    validate_inline_buttons,
    verify_bot_webhook_secret,
};

fn normalize_bot_tags(principal: &AuthPrincipal, raw_tags: &[String]) -> AppResult<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_tags {
        let clean: String = raw
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .take(24)
            .collect();
        if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
            out.push(clean);
            if out.len() >= 10 {
                break;
            }
        }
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
    let remark: String = req.remark.trim().chars().take(120).collect();

    // 防止同 Token 重复添加
    let existing = state.storage.list_managed_bots()?;
    if existing.iter().any(|b| b.token == token) {
        return Err(AppError::bad_request("该 Bot Token 已存在于托管列表中"));
    }
    if existing.len() >= 200 {
        return Err(AppError::bad_request("单个面板最多托管 200 个 Telegram Bot"));
    }

    let settings = state.storage.get_settings()?;
    let snap = fetch_bot_full_snapshot(&settings, &token).await?;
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
    let mut added = Vec::new();
    let mut skipped = 0usize;
    let mut errors: Vec<serde_json::Value> = Vec::new();

    for (token, remark, line_tags) in parsed {
        if existing_tokens.contains(&token) {
            skipped += 1;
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
                if all.iter().any(|b| b.id != existing.id && b.token == t) {
                    return Err(AppError::bad_request("目标 Bot Token 已被另一条托管记录使用"));
                }
                let settings = state.storage.get_settings()?;
                let snap = fetch_bot_full_snapshot(&settings, t).await?;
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
        Some(t) => Some(normalize_bot_tags(&principal, t)?),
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
            let cap = req
                .join_request_welcome_text
                .as_deref()
                .unwrap_or(&existing.join_request_welcome_text)
                .trim();
            if cap.encode_utf16().count() > 1024 {
                return Err(AppError::bad_request(
                    "入群申请图文欢迎卡的配文（Caption）不可超过 1024 字符",
                ));
            }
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
            let cap = req
                .group_welcome_text
                .as_deref()
                .unwrap_or(&existing.group_welcome_text)
                .trim();
            if cap.encode_utf16().count() > 1024 {
                return Err(AppError::bad_request(
                    "群新成员图文欢迎卡的配文（Caption）不可超过 1024 字符",
                ));
            }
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
    let clean_kb_cats = req.kb_categories.map(|cats| {
        cats.into_iter()
            .map(|c| c.trim().chars().take(32).collect::<String>())
            .filter(|c| !c.is_empty())
            .take(20)
            .collect::<Vec<_>>()
    });

    let token_rotated = new_token_opt.is_some();
    let updated = state
        .storage
        .update_managed_bot_in_place(&existing.id, |b| {
            if let Some((tok, snap)) = new_token_opt {
                b.token = tok;
                b.bot_user_id = snap.bot_user_id;
                b.username = snap.username;
                b.name = snap.name;
                b.short_description = snap.short_description;
                b.description = snap.description;
                b.can_join_groups = snap.can_join_groups;
                b.can_read_all_group_messages = snap.can_read_all_group_messages;
                b.supports_inline_queries = snap.supports_inline_queries;
                b.webhook_url = snap.webhook_url;
                b.webhook_pending_count = snap.webhook_pending_count;
                b.webhook_last_error = snap.webhook_last_error;
                b.commands = snap.commands;
                b.status = "正常".to_string();
                b.last_error.clear();
            }
            if let Some(rm) = req.remark {
                b.remark = rm.trim().chars().take(120).collect();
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
                b.ai_prompt = prompt.trim().chars().take(3000).collect();
            }
            if let Some(cats) = clean_kb_cats {
                b.kb_categories = cats;
            }
            if let Some(v) = req.auto_approve_join_requests {
                b.auto_approve_join_requests = v;
            }
            if let Some(v) = req.join_request_welcome_text {
                b.join_request_welcome_text = v.trim().to_string();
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
                b.group_welcome_text = v.trim().to_string();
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
                b.group_captcha_prompt = p.trim().chars().take(1024).collect();
            }
            if let Some((en, cid, url, pr)) = clean_force_sub {
                b.force_sub_enabled = en;
                b.force_sub_chat_id = cid;
                b.force_sub_invite_url = url;
                b.force_sub_prompt = pr;
            }
            if let Some(ref txt) = req.stars_fulfillment_text {
                b.stars_fulfillment_text = txt.trim().to_string();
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
                b.persistent_keyboard_placeholder = ph.trim().chars().take(64).collect();
            }
            b.updated_at = now_str();
        })?
        .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?;

    if token_rotated && updated.polling_enabled && updated.webhook_url.is_empty() {
        BotRunnerManager::global().stop_bot(&updated.id);
        BotRunnerManager::global().start_bot(
            Arc::clone(&state.storage),
            updated.id.clone(),
            state.shutdown_cancel.clone(),
        );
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
pub async fn delete_bot_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    BotRunnerManager::global().stop_bot(&existing.id);
    BotRunnerManager::global().clear_events(&existing.id);
    crate::scheduler::prune_pending_bot_auto_deletes_for_bot(&state.storage, &existing.id);
    state.storage.delete_managed_bot(&existing.id)?;
    state.tasks.append_audit_log(
        "-",
        "删除 Telegram Bot",
        "成功",
        &existing.display_label(),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "id": existing.id })))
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
            let updated = state
                .storage
                .update_managed_bot_in_place(&existing.id, |b| {
                    b.bot_user_id = snap.bot_user_id;
                    b.username = snap.username;
                    b.name = snap.name;
                    b.short_description = snap.short_description;
                    b.description = snap.description;
                    b.can_join_groups = snap.can_join_groups;
                    b.can_read_all_group_messages = snap.can_read_all_group_messages;
                    b.supports_inline_queries = snap.supports_inline_queries;
                    b.webhook_url = snap.webhook_url;
                    b.webhook_pending_count = snap.webhook_pending_count;
                    b.webhook_last_error = snap.webhook_last_error;
                    b.commands = snap.commands;
                    b.status = "正常".to_string();
                    b.last_error.clear();
                    b.updated_at = now_str();
                })?
                .ok_or_else(|| AppError::not_found("未找到指定的 Telegram Bot"))?;
            Ok(Json(json!({
                "ok": true,
                "bot": build_bot_view(&state, &updated),
            })))
        }
        Err(e) => {
            let err_text = e.to_string();
            let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
                b.status = "Token异常".to_string();
                b.last_error = err_text.clone();
                b.updated_at = now_str();
            });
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
        match fetch_bot_full_snapshot(&settings, &b.token).await {
            Ok(snap) => {
                ok_count += 1;
                let _ = state.storage.update_managed_bot_in_place(&b.id, |x| {
                    x.bot_user_id = snap.bot_user_id;
                    x.username = snap.username;
                    x.name = snap.name;
                    x.short_description = snap.short_description;
                    x.description = snap.description;
                    x.can_join_groups = snap.can_join_groups;
                    x.can_read_all_group_messages = snap.can_read_all_group_messages;
                    x.supports_inline_queries = snap.supports_inline_queries;
                    x.webhook_url = snap.webhook_url;
                    x.webhook_pending_count = snap.webhook_pending_count;
                    x.webhook_last_error = snap.webhook_last_error;
                    x.commands = snap.commands;
                    x.status = "正常".to_string();
                    x.last_error.clear();
                    x.updated_at = now_str();
                });
            }
            Err(e) => {
                fail_count += 1;
                let msg = e.to_string();
                let _ = state.storage.update_managed_bot_in_place(&b.id, |x| {
                    x.status = "Token异常".to_string();
                    x.last_error = msg;
                    x.updated_at = now_str();
                });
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
    let settings = state.storage.get_settings()?;
    let (name, short_description, description) =
        fetch_bot_profile_on_tg(&settings, &existing.token, &lang).await?;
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
    let settings = state.storage.get_settings()?;
    let updated_fields = update_bot_profile_on_tg(
        &settings,
        &existing.token,
        req.name.as_deref(),
        req.short_description.as_deref(),
        req.description.as_deref(),
        &lang,
    )
    .await?;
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
    let settings = state.storage.get_settings()?;
    let commands = fetch_bot_commands_on_tg(&settings, &existing.token, scope, &lang).await?;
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
    let settings = state.storage.get_settings()?;
    let synced = sync_bot_commands_with_scope_on_tg(
        &settings,
        &existing.token,
        &req.commands,
        scope,
        &lang,
    )
    .await?;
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
    let settings = state.storage.get_settings()?;
    // 先停内置轮询再设 Webhook，避免 409
    BotRunnerManager::global().stop_bot(&existing.id);
    set_bot_webhook_on_tg(
        &settings,
        &existing.token,
        &req.url,
        req.secret_token.as_deref(),
        req.max_connections,
        req.drop_pending_updates,
    )
    .await?;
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
    delete_bot_webhook_on_tg(&settings, &existing.token, q.drop_pending_updates).await?;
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
    if req.enabled && !existing.webhook_url.is_empty() {
        if req.drop_webhook {
            let settings = state.storage.get_settings()?;
            delete_bot_webhook_on_tg(&settings, &existing.token, false).await?;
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
}

/// 通过指定 Bot 向单个用户、群组或频道实时发送富文本/配图及内联键盘按钮消息（支持防转发保护与发后自动置顶）。
pub async fn send_bot_message_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotSendMessageReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let has_photo = req
        .photo_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if req.text.trim().is_empty() && !has_photo {
        return Err(AppError::bad_request("请输入消息内容或填写配图 URL"));
    }
    if has_photo {
        let purl = req.photo_url.as_deref().unwrap_or("").trim();
        let lower = purl.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err(AppError::bad_request("配图地址需为有效的 http(s):// 图片链接"));
        }
    }
    let clean_buttons = validate_inline_buttons(&req.inline_buttons)?;
    let reply_markup = resolve_send_bot_reply_markup(
        &clean_buttons,
        &req.keyboard_mode,
        &existing.persistent_keyboard,
        &existing.persistent_keyboard_placeholder,
    )?;
    let (parsed_chat_target, parsed_thread_id) = parse_bot_chat_target_and_thread(&req.chat_id);
    let reply_to_mid = req.reply_to_message_id.filter(|&id| id > 0);
    let settings = state.storage.get_settings()?;
    let msg_id = send_bot_message_full(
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
    )
    .await
    .map_err(|err| {
        if err.code == 403 {
            if let Ok(cid) = parsed_chat_target.parse::<i64>() {
                let _ = state.storage.mark_bot_subscriber_blocked(&existing.id, cid, true);
            }
        }
        err.into_app_error()
    })?;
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
    let mut manual_note = format!("手动推送 (msg #{msg_id})");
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
}

/// 一键向指定 Bot 已收录的活跃订阅者/群组/频道批量广播富文本与内联按钮消息（自动跳过并标红 403 拉黑用户）。
pub async fn broadcast_bot_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(bot_id): Path<String>,
    Json(req): Json<BotBroadcastReq>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = load_authorized_bot(&state, &principal, &bot_id)?;
    let has_photo = req
        .photo_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if req.text.trim().is_empty() && !has_photo {
        return Err(AppError::bad_request("请输入广播文案或填写配图 URL"));
    }
    if has_photo {
        let purl = req.photo_url.as_deref().unwrap_or("").trim();
        let lower = purl.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err(AppError::bad_request("配图地址需为有效的 http(s):// 图片链接"));
        }
    }
    let clean_buttons = validate_inline_buttons(&req.inline_buttons)?;
    let broadcast_reply_markup = resolve_send_bot_reply_markup(
        &clean_buttons,
        &req.keyboard_mode,
        &existing.persistent_keyboard,
        &existing.persistent_keyboard_placeholder,
    )?;
    let kb_mode_norm = req.keyboard_mode.trim().to_ascii_lowercase();
    let scope = req.scope.trim().to_ascii_lowercase();
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        req.campaign_filter.as_deref(),
        req.tag_filter.as_deref(),
        req.chat_ids.as_deref(),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前筛选范围下没有活跃可发送的订阅者或关联群组（可先开启长轮询收集用户或手动添加目标群/频道）",
        ));
    }

    let settings = state.storage.get_settings()?;
    let delay = Duration::from_millis(req.delay_ms.unwrap_or(80).clamp(50, 5000));
    let total = targets.len();
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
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
        let rendered = crate::telegram::bot_ops::render_bot_reply_template(
            &req.text,
            &sub.title,
            &sub.username,
            sub.chat_id,
            &existing.name,
        );
        let per_target_markup = if sub.chat_type == "channel"
            && (kb_mode_norm == "persistent" || kb_mode_norm == "remove")
        {
            None
        } else {
            broadcast_reply_markup.clone()
        };
        match send_bot_message_full(
            &settings,
            &existing.token,
            &sub.chat_id.to_string(),
            &rendered,
            &req.parse_mode,
            req.photo_url.as_deref(),
            per_target_markup,
            req.disable_web_page_preview,
            req.disable_notification,
            req.protect_content,
            None,
            req.has_spoiler,
        )
        .await
        {
            Ok(mid) => {
                sent += 1;
                let auto_del_mins = req.auto_delete_after_mins.unwrap_or(0).min(1440);
                if auto_del_mins > 0 && mid > 0 {
                    crate::scheduler::enqueue_pending_bot_auto_delete(
                        &state.storage,
                        crate::scheduler::PendingBotAutoDelete {
                            bot_id: existing.id.clone(),
                            chat_target: sub.chat_id.to_string(),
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
                        &sub.chat_id.to_string(),
                        mid,
                    )
                    .await;
                }
            }
            Err(err) => {
                failed += 1;
                if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, sub.chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                if sample_errors.len() < 10 {
                    sample_errors.push(format!("{} ({}): {}", sub.title, sub.chat_id, err.description));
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
    let settings = state.storage.get_settings()?;
    let sub = fetch_bot_chat_info(&settings, &existing.token, &existing.id, &req.chat_id).await?;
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
    let removed = state.storage.delete_bot_subscriber(&existing.id, chat_id)?;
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
        let entry = audit_single_bot_group(&settings, &existing.token, existing.bot_user_id, sub).await;
        if let Some(mc) = entry.member_count {
            total_members = total_members.saturating_add(mc);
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
    let mode = if req.mode.trim().is_empty() {
        "add"
    } else {
        req.mode.trim()
    };
    if mode != "set" && req.tags.iter().all(|t| t.trim().trim_start_matches('#').is_empty()) {
        return Err(AppError::bad_request("请至少输入一个有效标签名"));
    }
    let updated = state.storage.batch_update_bot_subscriber_tags(
        &existing.id,
        &req.chat_ids,
        mode,
        &req.tags,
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
    let mut settings = state.storage.get_settings()?;
    settings.notify_tg_bot_token = existing.token.clone();
    if let Some(cid) = req.chat_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        settings.notify_tg_chat_id = cid.to_string();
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
    let filter_set: HashSet<String> = req
        .bot_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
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
        if req.enabled && !b.webhook_url.is_empty() {
            if req.drop_webhook {
                if let Err(e) = delete_bot_webhook_on_tg(&settings, &b.token, false).await {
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
    let filter_set: HashSet<String> = req
        .bot_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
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
        if idx > 0 {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let label = b.display_label();
        if mode == "self_hosted" {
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
            runner.stop_bot(&b.id);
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
                    let _ = state.storage.update_managed_bot_in_place(&b.id, |rec| {
                        rec.webhook_url = target_url.clone();
                        rec.webhook_secret = secret.clone();
                        rec.webhook_last_error.clear();
                        rec.polling_enabled = false;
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
    let settings = state.storage.get_settings()?;
    let mut cloned_count = 0usize;
    let mut cmd_warnings: Vec<String> = Vec::new();

    for tid in target_ids {
        let Ok(target) = load_authorized_bot(&state, &principal, &tid) else {
            continue;
        };
        let mut synced_cmds = None;
        if req.copy_commands {
            match sync_bot_commands_on_tg(&settings, &target.token, &source.commands).await {
                Ok(c) => synced_cmds = Some(c),
                Err(e) => cmd_warnings.push(format!("{}: 命令同步失败 ({e})", target.display_label())),
            }
        }
        let cloned_rules: Vec<BotAutoReplyRule> = source
            .auto_replies
            .iter()
            .map(|r| {
                let mut copy = r.clone();
                copy.id = uuid::Uuid::new_v4().to_string();
                copy.hit_count = 0;
                copy
            })
            .collect();
        let _ = state.storage.update_managed_bot_in_place(&target.id, |b| {
            if req.copy_auto_replies {
                b.auto_replies = cloned_rules;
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
    let settings = state.storage.get_settings()?;
    let menu_button = fetch_bot_menu_button(&settings, &existing.token).await?;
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
    let settings = state.storage.get_settings()?;
    set_bot_menu_button_on_tg(&settings, &existing.token, &req).await?;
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
    let settings = state.storage.get_settings()?;
    let rights = fetch_bot_default_admin_rights(&settings, &existing.token, q.for_channels).await?;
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
    let settings = state.storage.get_settings()?;
    let saved = set_bot_default_admin_rights_on_tg(&settings, &existing.token, &req).await?;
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
    let removed = crate::scheduler::cancel_pending_bot_auto_delete(
        &state.storage,
        &existing.id,
        query.chat_target.as_deref(),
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
    let settings = state.storage.get_settings()?;
    let mode = req.mode.trim().to_ascii_lowercase();

    if mode == "send" {
        let target = req.chat_id.trim();
        if target.is_empty() {
            return Err(AppError::bad_request(
                "直接发送 Stars 付款卡片时必须填写目标 Chat ID 或 @频道名",
            ));
        }
        let msg_id = send_bot_stars_invoice(&settings, &existing.token, target, &req.invoice)
            .await
            .map_err(|err| {
                if err.code == 403 {
                    if let Ok(cid) = target.parse::<i64>() {
                        let _ = state
                            .storage
                            .mark_bot_subscriber_blocked(&existing.id, cid, true);
                    }
                }
                err.into_app_error()
            })?;
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(1);
            b.updated_at = now_str();
        });
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "payment".to_string(),
            chat_id: target.parse::<i64>().unwrap_or(0),
            message_id: msg_id,
            thread_id: 0,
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

    let invoice_link = create_bot_stars_invoice_link(&settings, &existing.token, &req.invoice).await?;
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
    let settings = state.storage.get_settings()?;
    let ledger = fetch_bot_star_transactions(
        &settings,
        &existing.token,
        query.offset.unwrap_or(0),
        query.limit.unwrap_or(50),
    )
    .await?;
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
    let settings = state.storage.get_settings()?;
    refund_bot_star_payment(&settings, &existing.token, req.user_id, &cid).await?;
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
/// - 强制使用常量时间比对校验 `X-Telegram-Bot-Api-Secret-Token` 请求头，未配置密钥或校验失败统一返回 403；
/// - 秒级返回 `200 OK` 并在后台协程复用完整自动化引擎处理（自动回复/内联卡片/入群审批/防广告/强关/Stars 结账发货/AI 知识库）。
pub async fn receive_telegram_bot_webhook_handler(
    State(state): State<AppState>,
    Path(bot_id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(update): Json<serde_json::Value>,
) -> AppResult<Json<serde_json::Value>> {
    let bid = bot_id.trim();
    if bid.is_empty() || bid.len() > 80 {
        return Err(AppError::forbidden("Webhook 密钥校验未通过"));
    }
    let Some(bot) = state.storage.get_managed_bot(bid)? else {
        return Err(AppError::forbidden("Webhook 密钥校验未通过"));
    };
    let provided_secret = headers
        .get("x-telegram-bot-api-secret-token")
        .and_then(|v| v.to_str().ok());
    if !verify_bot_webhook_secret(&bot.webhook_secret, provided_secret) {
        return Err(AppError::forbidden("Webhook 密钥校验未通过"));
    }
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
    let storage = Arc::clone(&state.storage);
    let cancel = state.shutdown_cancel.clone();
    let settings = storage.get_settings().unwrap_or_default();
    tokio::spawn(async move {
        process_bot_updates_batch(&storage, &bot, &settings, &[update], &cancel).await;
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
                if !fname.trim().is_empty() {
                    photo_filename = fname.trim().to_string();
                }
            }
            if let Some(ct) = field.content_type() {
                if ct.starts_with("image/") {
                    photo_ct = ct.to_string();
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
        } else if let Ok(txt) = field.text().await {
            match name.as_str() {
                "mode" => mode = txt.trim().to_ascii_lowercase(),
                "chat_id" => chat_id = txt.trim().to_string(),
                "scope" => scope = txt.trim().to_ascii_lowercase(),
                "campaign_filter" => campaign_filter = txt.trim().to_string(),
                "tag_filter" => tag_filter = txt.trim().to_string(),
                "chat_ids" => {
                    if let Ok(arr) = serde_json::from_str::<Vec<i64>>(txt.trim()) {
                        chat_ids_filter = arr;
                    } else {
                        chat_ids_filter = txt
                            .split([',', ';', ' '])
                            .filter_map(|p| p.trim().parse::<i64>().ok())
                            .collect();
                    }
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

    let raw_photo = photo_bytes.ok_or_else(|| AppError::bad_request("请上传 PNG / JPG / WebP / GIF 图片文件"))?;
    let parsed_btns: Vec<Vec<BotInlineButton>> = if inline_buttons_raw.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(&inline_buttons_raw)
            .map_err(|e| AppError::bad_request(format!("内联按钮格式错误: {e}")))?
    };
    let clean_buttons = validate_inline_buttons(&parsed_btns)?;
    let settings = state.storage.get_settings()?;

    if mode != "broadcast" {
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
        .map_err(|e| e.into_app_error())?;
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
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "manual".to_string(),
            chat_id: parsed_cid_str.parse::<i64>().unwrap_or(0),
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
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        Some(campaign_filter.as_str()),
        Some(tag_filter.as_str()),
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
        let rendered = crate::telegram::bot_ops::render_bot_reply_template(
            &caption,
            &sub.title,
            &sub.username,
            sub.chat_id,
            &existing.name,
        );
        let res: Result<i64, crate::telegram::bot_ops::BotApiError> = if let Some(ref fid) = cached_file_id {
            send_bot_photo_file_id(
                &settings,
                &existing.token,
                &sub.chat_id.to_string(),
                fid,
                &rendered,
                &parse_mode,
                &clean_buttons,
                disable_notification,
                protect_content,
                has_spoiler,
            )
            .await
        } else {
            match send_bot_photo_bytes_ext(
                &settings,
                &existing.token,
                &sub.chat_id.to_string(),
                &rendered,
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
            {
                Ok((mid, fid_opt)) => {
                    if fid_opt.is_some() {
                        cached_file_id = fid_opt;
                    }
                    Ok(mid)
                }
                Err(e) => Err(e),
            }
        };
        match res {
            Ok(mid) => {
                sent += 1;
                if auto_delete_after_mins > 0 && mid > 0 {
                    crate::scheduler::enqueue_pending_bot_auto_delete(
                        &state.storage,
                        crate::scheduler::PendingBotAutoDelete {
                            bot_id: existing.id.clone(),
                            chat_target: sub.chat_id.to_string(),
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
                        &sub.chat_id.to_string(),
                        mid,
                    )
                    .await;
                }
            }
            Err(err) => {
                failed += 1;
                if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, sub.chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                if sample_errors.len() < 10 {
                    sample_errors.push(format!("{} ({}): {}", sub.title, sub.chat_id, err.description));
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
    let mut selected_ids = Vec::new();
    let mut seen = HashSet::new();
    for raw in &req.bot_ids {
        let id = raw.trim();
        if !id.is_empty() && seen.insert(id.to_string()) {
            selected_ids.push(id.to_string());
        }
    }
    let wanted_tags: HashSet<String> = req
        .bot_tags
        .iter()
        .map(|t| t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if !wanted_tags.is_empty() {
        for b in state.storage.list_managed_bots()? {
            if !principal_allows_bot(&principal, &b) {
                continue;
            }
            if b.tags
                .iter()
                .any(|t| wanted_tags.contains(&t.trim().to_ascii_lowercase()))
                && seen.insert(b.id.clone())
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

    let has_photo = req
        .photo_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if req.text.trim().is_empty() && !has_photo {
        return Err(AppError::bad_request("请输入协同广播正文或填写配图 URL"));
    }
    if has_photo {
        let purl = req.photo_url.as_deref().unwrap_or("").trim();
        let lower = purl.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err(AppError::bad_request("配图地址需为有效的 http(s):// 图片链接"));
        }
    }
    let clean_buttons = validate_inline_buttons(&req.inline_buttons)?;
    let kb_mode_norm = validate_bot_keyboard_mode_for_batch(&req.keyboard_mode, &clean_buttons)?;

    let mut authorized_bots = Vec::new();
    for bid in &selected_ids {
        let bot = load_authorized_bot(&state, &principal, bid)?;
        authorized_bots.push(bot);
    }

    let scope = req.scope.trim().to_ascii_lowercase();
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
            req.tag_filter.as_deref(),
            None,
        )
        .into_iter()
        .take(cap_per_bot)
        .collect();

        let bot_total = targets.len();
        if bot_total > 0 {
            bots_with_targets += 1;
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
            let rendered = crate::telegram::bot_ops::render_bot_reply_template(
                &req.text,
                &sub.title,
                &sub.username,
                sub.chat_id,
                &bot.name,
            );
            let per_target_markup = resolve_multi_bot_target_reply_markup(
                &clean_buttons,
                &kb_mode_norm,
                &bot,
                &sub.chat_type,
            );
            match send_bot_message_with_markup(
                &settings,
                &bot.token,
                &sub.chat_id.to_string(),
                &rendered,
                &req.parse_mode,
                req.photo_url.as_deref(),
                per_target_markup,
                req.disable_web_page_preview,
                req.disable_notification,
                req.protect_content,
            )
            .await
            {
                Ok(mid) => {
                    bot_sent += 1;
                    if req.dedup_across_bots && sub.chat_id != 0 {
                        globally_delivered.insert(sub.chat_id);
                    }
                    let auto_del_mins = req.auto_delete_after_mins.unwrap_or(0).min(1440);
                    if auto_del_mins > 0 && mid > 0 {
                        crate::scheduler::enqueue_pending_bot_auto_delete(
                            &state.storage,
                            crate::scheduler::PendingBotAutoDelete {
                                bot_id: bot.id.clone(),
                                chat_target: sub.chat_id.to_string(),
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
                            &sub.chat_id.to_string(),
                            mid,
                        )
                        .await;
                    }
                }
                Err(err) => {
                    bot_failed += 1;
                    if err.code == 403 {
                        bot_blocked += 1;
                        let _ = state
                            .storage
                            .mark_bot_subscriber_blocked(&bot.id, sub.chat_id, true);
                    } else if err.code == 429 {
                        let wait = err.retry_after.unwrap_or(3).min(15);
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                    }
                    if bot_errors.len() < 5 {
                        bot_errors.push(format!("{} ({}): {}", sub.title, sub.chat_id, err.description));
                    }
                }
            }
        }

        if bot_sent > 0 {
            let _ = state.storage.update_managed_bot_in_place(&bot.id, |b| {
                b.total_sent = b.total_sent.saturating_add(bot_sent as u64);
                b.updated_at = now_str();
            });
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
    let mode = req.mode.trim().to_ascii_lowercase();
    let settings = state.storage.get_settings()?;

    if mode != "broadcast" {
        let target = req.chat_id.trim();
        let _ = validate_and_build_bot_poll_payload(target, &req.poll)?;
        let msg_id = send_bot_poll(&settings, &existing.token, target, &req.poll)
            .await
            .map_err(|err| {
                if err.code == 403 {
                    if let Ok(cid) = target.parse::<i64>() {
                        let _ = state.storage.mark_bot_subscriber_blocked(&existing.id, cid, true);
                    }
                }
                err.into_app_error()
            })?;
        let _ = state.storage.update_managed_bot_in_place(&existing.id, |b| {
            b.total_sent = b.total_sent.saturating_add(1);
            b.updated_at = now_str();
        });
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "manual".to_string(),
            chat_id: target.parse::<i64>().unwrap_or(0),
            message_id: msg_id,
            thread_id: 0,
            group_chat_id: 0,
            sender_user_id: 0,
            chat_type: "poll".to_string(),
            sender_name: target.to_string(),
            username: String::new(),
            text: format!("[投票] {}", req.poll.question.trim()),
            note: format!("原生投票推送 (msg #{msg_id})"),
            created_at: now_str(),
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
    let scope = req.scope.trim().to_ascii_lowercase();
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        req.campaign_filter.as_deref(),
        req.tag_filter.as_deref(),
        req.chat_ids.as_deref(),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前筛选范围下没有活跃可发送投票的订阅者或群组",
        ));
    }

    let delay = Duration::from_millis(req.delay_ms.unwrap_or(100).clamp(50, 5000));
    let total = targets.len();
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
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
        match send_bot_poll(&settings, &existing.token, &sub.chat_id.to_string(), &req.poll).await {
            Ok(_) => sent += 1,
            Err(err) => {
                failed += 1;
                if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, sub.chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                if sample_errors.len() < 10 {
                    sample_errors.push(format!("{} ({}): {}", sub.title, sub.chat_id, err.description));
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

    if chat_id >= 0 {
        return Err(AppError::bad_request(
            "请选择有效的目标群组或频道（负数 Chat ID）",
        ));
    }
    let raw = raw_photo.ok_or_else(|| AppError::bad_request("请选择要上传的群组/频道头像图片"))?;
    let jpeg = tokio::task::spawn_blocking(move || {
        crate::telegram::account_ops::process_avatar_square_jpeg(&raw)
    })
    .await
    .map_err(|e| AppError::internal(format!("头像裁切线程异常: {e}")))??;

    let settings = state.storage.get_settings()?;
    set_bot_chat_photo_bytes(&settings, &existing.token, chat_id, &jpeg).await?;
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
    let settings = state.storage.get_settings()?;
    let outcome = if norm == "list_admins" {
        fetch_bot_chat_administrators(&settings, &existing.token, req.chat_id).await?
    } else if norm == "set_permissions" {
        let out = perform_bot_set_chat_permissions(
            &settings,
            &existing.token,
            req.chat_id,
            req.permissions_preset.as_deref().unwrap_or(""),
        )
        .await?;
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
        .await?;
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
        .await?;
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
        .await?;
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
        .await?;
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
            Some(existing.bot_user_id)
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
        .await?
    };

    if matches!(
        norm,
        "mute_1h" | "mute_24h" | "unmute_member" | "ban_member" | "unban_member"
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
    let clean_tag: String = req
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_tag)
        .trim_start_matches('#')
        .trim()
        .chars()
        .take(40)
        .collect();

    let wanted_ids: HashSet<i64> = req.chat_ids.into_iter().filter(|id| *id > 0).collect();
    let campaign_filter_clean = req
        .campaign_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let tag_filter_clean = req
        .tag_filter
        .as_deref()
        .map(|s| s.trim().trim_start_matches('#').trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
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
            if sub.start_param.trim().to_ascii_lowercase() != *cf {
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
                if !fname.trim().is_empty() {
                    doc_filename = fname.trim().to_string();
                }
            }
            if let Some(ct) = field.content_type() {
                if !ct.trim().is_empty() {
                    doc_ct = ct.trim().to_string();
                }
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
        } else if let Ok(txt) = field.text().await {
            match name.as_str() {
                "mode" => mode = txt.trim().to_ascii_lowercase(),
                "chat_id" => chat_id = txt.trim().to_string(),
                "scope" => scope = txt.trim().to_ascii_lowercase(),
                "campaign_filter" => campaign_filter = txt.trim().to_string(),
                "tag_filter" => tag_filter = txt.trim().to_string(),
                "chat_ids" => {
                    if let Ok(arr) = serde_json::from_str::<Vec<i64>>(txt.trim()) {
                        chat_ids_filter = arr;
                    } else {
                        chat_ids_filter = txt
                            .split([',', ';', ' '])
                            .filter_map(|p| p.trim().parse::<i64>().ok())
                            .collect();
                    }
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

    let raw_doc = doc_bytes.ok_or_else(|| AppError::bad_request("请上传 PDF / MP4 / ZIP 等文件附件（≤25MB）"))?;
    let parsed_btns: Vec<Vec<BotInlineButton>> = if inline_buttons_raw.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(&inline_buttons_raw)
            .map_err(|e| AppError::bad_request(format!("内联按钮格式错误: {e}")))?
    };
    let clean_buttons = validate_inline_buttons(&parsed_btns)?;
    let settings = state.storage.get_settings()?;

    if mode != "broadcast" {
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
        .map_err(|e| e.into_app_error())?;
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
        BotRunnerManager::global().record_event(BotActivityEvent {
            id: uuid::Uuid::new_v4().to_string(),
            bot_id: existing.id.clone(),
            direction: "out".to_string(),
            kind: "manual".to_string(),
            chat_id: parsed_doc_cid.parse::<i64>().unwrap_or(0),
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

    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        Some(campaign_filter.as_str()),
        Some(tag_filter.as_str()),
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
        let rendered = crate::telegram::bot_ops::render_bot_reply_template(
            &caption,
            &sub.title,
            &sub.username,
            sub.chat_id,
            &existing.name,
        );
        let res: Result<i64, crate::telegram::bot_ops::BotApiError> = if let Some(ref fid) = cached_file_id {
            send_bot_document_file_id(
                &settings,
                &existing.token,
                &sub.chat_id.to_string(),
                fid,
                &rendered,
                &parse_mode,
                &clean_buttons,
                disable_notification,
                protect_content,
            )
            .await
        } else {
            match send_bot_document_bytes(
                &settings,
                &existing.token,
                &sub.chat_id.to_string(),
                &rendered,
                &parse_mode,
                &clean_buttons,
                disable_notification,
                protect_content,
                &doc_filename,
                &doc_ct,
                &raw_doc,
            )
            .await
            {
                Ok((mid, fid_opt)) => {
                    if fid_opt.is_some() {
                        cached_file_id = fid_opt;
                    }
                    Ok(mid)
                }
                Err(e) => Err(e),
            }
        };
        match res {
            Ok(mid) => {
                sent += 1;
                if auto_delete_after_mins > 0 && mid > 0 {
                    crate::scheduler::enqueue_pending_bot_auto_delete(
                        &state.storage,
                        crate::scheduler::PendingBotAutoDelete {
                            bot_id: existing.id.clone(),
                            chat_target: sub.chat_id.to_string(),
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
                        &sub.chat_id.to_string(),
                        mid,
                    )
                    .await;
                }
            }
            Err(err) => {
                failed += 1;
                if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, sub.chat_id, true);
                } else if err.code == 429 {
                    let wait = err.retry_after.unwrap_or(3).min(15);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                if sample_errors.len() < 10 {
                    sample_errors.push(format!("{} ({}): {}", sub.title, sub.chat_id, err.description));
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
            .take(24)
            .collect();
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
    if principal.is_account_scoped() {
        for t in &clean_input_tags {
            if !principal.allows_tag(t) {
                return Err(AppError::forbidden(format!(
                    "当前子账号无权操作未授权分组标签「#{t}」"
                )));
            }
        }
    }

    let mut updated_count = 0usize;
    let mut skipped_count = 0usize;
    for id in &ids {
        let Ok(bot) = load_authorized_bot(&state, &principal, id) else {
            skipped_count += 1;
            continue;
        };
        let next_tags: Vec<String> = match mode.as_str() {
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
        let _ = state.storage.update_managed_bot_in_place(&bot.id, |b| {
            b.tags = next_tags;
            b.updated_at = now_str();
        });
        updated_count += 1;
    }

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
    for id in &ids {
        let Ok(bot) = load_authorized_bot(&state, &principal, id) else {
            skipped += 1;
            continue;
        };
        BotRunnerManager::global().stop_bot(&bot.id);
        BotRunnerManager::global().clear_events(&bot.id);
        crate::scheduler::prune_pending_bot_auto_deletes_for_bot(&state.storage, &bot.id);
        if state.storage.delete_managed_bot(&bot.id)? {
            deleted += 1;
        }
    }
    state.tasks.append_audit_log(
        "-",
        "批量删除托管 Bot",
        "成功",
        &format!("已删除 {deleted} 个 Bot（跳过无权/不存在 {skipped} 个）"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "deleted": deleted,
        "skipped": skipped,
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
    let settings = state.storage.get_settings()?;
    let norm = perform_bot_message_action(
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
    .await?;
    if norm == "delete" {
        BotRunnerManager::global().patch_event_by_message_id(&existing.id, req.message_id, None, true);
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
    let mode = req.mode.trim().to_ascii_lowercase();

    if mode != "broadcast" {
        let target = req.chat_id.trim();
        if target.is_empty() {
            return Err(AppError::bad_request("请输入目标 Chat ID 或公开 @频道名"));
        }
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
        .map_err(|err| {
            if err.code == 403 {
                if let Ok(cid) = target.parse::<i64>() {
                    let _ = state.storage.mark_bot_subscriber_blocked(&existing.id, cid, true);
                }
            }
            err.into_app_error()
        })?;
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
            chat_id: target.parse::<i64>().unwrap_or(0),
            message_id: first_mid,
            thread_id: 0,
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
    let scope = req.scope.trim().to_ascii_lowercase();
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        req.campaign_filter.as_deref(),
        req.tag_filter.as_deref(),
        req.chat_ids.as_deref(),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前范围/渠道/标签筛选下暂无活跃订阅者或群组",
        ));
    }
    let delay_ms = req.delay_ms.unwrap_or(120).clamp(50, 5000);
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut cached_file_ids: Option<Vec<String>> = None;

    for (idx, sub) in targets.iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let target_str = sub.chat_id.to_string();
        let rendered_caption = req
            .caption
            .replace("{first_name}", &sub.title)
            .replace("{username}", &sub.username)
            .replace("{bot_name}", &existing.name);
        let refs: &[String] = cached_file_ids.as_deref().unwrap_or(&clean_urls);
        let mut res = send_bot_media_group(
            &settings,
            &existing.token,
            &target_str,
            refs,
            &rendered_caption,
            parse_mode,
            req.disable_notification,
            req.protect_content,
            req.has_spoiler,
        )
        .await;
        if let Err(ref err) = res {
            if err.code == 429 {
                let wait = err.retry_after.unwrap_or(2).clamp(1, 30);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                res = send_bot_media_group(
                    &settings,
                    &existing.token,
                    &target_str,
                    refs,
                    &rendered_caption,
                    parse_mode,
                    req.disable_notification,
                    req.protect_content,
                    req.has_spoiler,
                )
                .await;
            }
        }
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
                if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, sub.chat_id, true);
                }
                if errors.len() < 10 {
                    errors.push(format!("{} ({}): {}", sub.title, sub.chat_id, err.description));
                }
            }
        }
        if idx + 1 < targets.len() {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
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
    let mode = req.mode.trim().to_ascii_lowercase();
    let method_label = if req.drop_author { "无痕复制" } else { "保留来源转发" };

    if mode != "broadcast" {
        let target = req.chat_id.trim();
        if target.is_empty() {
            return Err(AppError::bad_request("请输入目标 Chat ID 或公开 @频道名"));
        }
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
        .map_err(|err| {
            if err.code == 403 {
                if let Ok(cid) = target.parse::<i64>() {
                    let _ = state.storage.mark_bot_subscriber_blocked(&existing.id, cid, true);
                }
            }
            err.into_app_error()
        })?;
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
            chat_id: target.parse::<i64>().unwrap_or(0),
            message_id: sent_mid,
            thread_id: 0,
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

    let scope = req.scope.trim().to_ascii_lowercase();
    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        req.campaign_filter.as_deref(),
        req.tag_filter.as_deref(),
        req.chat_ids.as_deref(),
    );
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前范围/渠道/标签筛选下暂无活跃订阅者或群组",
        ));
    }
    let delay_ms = req.delay_ms.unwrap_or(80).clamp(50, 5000);
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut blocked_newly = 0usize;
    let mut errors: Vec<String> = Vec::new();

    for (idx, sub) in targets.iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let target_str = sub.chat_id.to_string();
        let mut res = relay_bot_message(
            &settings,
            &existing.token,
            &target_str,
            &from_chat,
            src_msg_id,
            req.drop_author,
            &clean_buttons,
            req.disable_notification,
            req.protect_content,
        )
        .await;
        if let Err(ref err) = res {
            if err.code == 429 {
                let wait = err.retry_after.unwrap_or(2).clamp(1, 30);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                res = relay_bot_message(
                    &settings,
                    &existing.token,
                    &target_str,
                    &from_chat,
                    src_msg_id,
                    req.drop_author,
                    &clean_buttons,
                    req.disable_notification,
                    req.protect_content,
                )
                .await;
            }
        }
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
                if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, sub.chat_id, true);
                }
                if errors.len() < 10 {
                    errors.push(format!("{} ({}): {}", sub.title, sub.chat_id, err.description));
                }
            }
        }
        if idx + 1 < targets.len() {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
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
    let ct_filter = query
        .chat_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let tag_filter = query
        .tag
        .as_deref()
        .map(|s| s.trim().trim_start_matches('#').trim().to_ascii_lowercase())
        .unwrap_or_default();
    let camp_filter = query
        .campaign
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let status_filter = query
        .status
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let limit = query.limit.unwrap_or(200).clamp(1, 500);

    let mut matched: Vec<(&ManagedBotRecord, BotSubscriberRecord)> = Vec::new();
    for sub in state.storage.list_all_bot_subscribers()? {
        let Some(bot) = allowed_bots.get(&sub.bot_id) else {
            continue;
        };
        match ct_filter.as_str() {
            "private" if sub.chat_type != "private" => continue,
            "group" | "groups" if !matches!(sub.chat_type.as_str(), "group" | "supergroup") => {
                continue;
            }
            "channel" if sub.chat_type != "channel" => continue,
            _ => {}
        }
        match status_filter.as_str() {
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
            let fname = field.file_name().unwrap_or("photo.jpg").to_string();
            let ctype = field
                .content_type()
                .unwrap_or("image/jpeg")
                .to_ascii_lowercase();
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
            uploaded.push((fname, final_ct, bytes.to_vec()));
            if uploaded.len() > 10 {
                return Err(AppError::bad_request(
                    "Telegram 单组相册最多包含 10 张图片",
                ));
            }
        } else if let Ok(txt) = field.text().await {
            match name.as_str() {
                "mode" => mode = txt.trim().to_ascii_lowercase(),
                "chat_id" => chat_id = txt.trim().to_string(),
                "scope" => scope = txt.trim().to_ascii_lowercase(),
                "campaign_filter" if !txt.trim().is_empty() => campaign_filter = Some(txt),
                "tag_filter" if !txt.trim().is_empty() => tag_filter = Some(txt),
                "chat_ids" if !txt.trim().is_empty() => {
                    if let Ok(ids) = serde_json::from_str::<Vec<i64>>(&txt) {
                        if !ids.is_empty() {
                            chat_ids = Some(ids);
                        }
                    }
                }
                "caption" | "text" => caption = txt,
                "parse_mode" if !txt.trim().is_empty() => parse_mode = txt.trim().to_string(),
                "disable_notification" => {
                    disable_notification = matches!(txt.trim(), "true" | "1" | "yes");
                }
                "protect_content" => {
                    protect_content = matches!(txt.trim(), "true" | "1" | "yes");
                }
                "has_spoiler" => {
                    has_spoiler = matches!(txt.trim(), "true" | "1" | "yes");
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

    if uploaded.len() < 2 || uploaded.len() > 10 {
        return Err(AppError::bad_request(
            "请上传 2 到 10 张本地图片以组成原生 Telegram 相册",
        ));
    }
    if caption.trim().encode_utf16().count() > 1024 {
        return Err(AppError::bad_request("相册首图配文不能超过 1024 个字符"));
    }

    let settings = state.storage.get_settings()?;
    let parts: Vec<BotAlbumPhotoPart<'_>> = uploaded
        .iter()
        .map(|(f, ct, b)| BotAlbumPhotoPart {
            filename: f.as_str(),
            content_type: ct.as_str(),
            bytes: b.as_slice(),
        })
        .collect();

    if mode != "broadcast" {
        let target = chat_id.trim();
        if target.is_empty() {
            return Err(AppError::bad_request("请输入目标 Chat ID 或公开 @频道名"));
        }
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
        .map_err(|err| {
            if err.code == 403 {
                if let Ok(cid) = target.parse::<i64>() {
                    let _ = state.storage.mark_bot_subscriber_blocked(&existing.id, cid, true);
                }
            }
            err.into_app_error()
        })?;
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
            chat_id: target.parse::<i64>().unwrap_or(0),
            message_id: first_mid,
            thread_id: 0,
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

    let targets: Vec<BotSubscriberRecord> = filter_bot_broadcast_targets_with_tag(
        state.storage.list_bot_subscribers(&existing.id)?,
        &scope,
        campaign_filter.as_deref(),
        tag_filter.as_deref(),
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
    let mut errors: Vec<String> = Vec::new();
    let mut cached_file_ids: Option<Vec<String>> = None;

    for (idx, sub) in targets.iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let target_str = sub.chat_id.to_string();
        let rendered_caption = crate::telegram::bot_ops::render_bot_reply_template(
            &caption,
            &sub.title,
            &sub.username,
            sub.chat_id,
            &existing.name,
        );
        let send_once = || async {
            if let Some(ref fids) = cached_file_ids {
                send_bot_media_group(
                    &settings,
                    &existing.token,
                    &target_str,
                    fids,
                    &rendered_caption,
                    &parse_mode,
                    disable_notification,
                    protect_content,
                    has_spoiler,
                )
                .await
            } else {
                send_bot_media_group_bytes(
                    &settings,
                    &existing.token,
                    &target_str,
                    &parts,
                    &rendered_caption,
                    &parse_mode,
                    disable_notification,
                    protect_content,
                    has_spoiler,
                )
                .await
            }
        };
        let mut res = send_once().await;
        if let Err(ref err) = res {
            if err.code == 429 {
                let wait = err.retry_after.unwrap_or(3).min(20);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                res = send_once().await;
            }
        }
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
                if err.code == 403 {
                    blocked_newly += 1;
                    let _ = state
                        .storage
                        .mark_bot_subscriber_blocked(&existing.id, sub.chat_id, true);
                }
                if errors.len() < 10 {
                    errors.push(format!("{} ({}): {}", sub.title, sub.chat_id, err.description));
                }
            }
        }
        if idx + 1 < targets.len() {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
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
        "reused_file_ids": cached_file_ids.is_some(),
        "errors": errors,
    })))
}
