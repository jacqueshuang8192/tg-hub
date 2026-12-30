//! 全渠道社媒与统一收件箱 HTTP API（参考 Chatwoot `Inboxes` / `Contacts` / `Conversations` / `Messages` / `Macros` / `WebWidget` / `Webhooks` 设计）。
//!
//! 覆盖：
//! - 11 大渠道接入管理（WhatsApp / Facebook Messenger / Instagram / LINE / TikTok / X / 企业微信 / QQ 官方 Bot / QQ OneBot v11 / 官网在线客服组件 / Custom API 万能通道）
//! - 公开 Webhook 挑战验证与签名入站接收（`GET/POST /api/webhooks/channels/{inbox_id}`）
//! - 公开官网在线客服小组件脚本与访客消息收发（`GET /api/widget/{token}/embed.js`, `GET/POST /api/widget/{token}/messages`）
//! - 三栏全渠道收件箱、对外回复 / 内部私密备注（Private Note）、会话状态机（open/pending/snoozed/resolved）、优先级/标签/CSAT、AI 拟稿与翻译
//! - 跨渠道联系人档案编辑与合并（Contact Merge）
//! - Chatwoot 风格一键多动作客服宏（Macros）

use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Duration as ChronoDuration, Local};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::AuthPrincipal;
use crate::channels::{
    ParsedInboundMessage, dispatch_outbound_message, handle_webhook_get_challenge,
    ingest_inbound_messages, probe_inbox_connection, verify_and_parse_webhook,
    widget::render_web_widget_embed_js,
};
use crate::error::{AppError, AppResult};
use crate::models::{
    OmniAttachment, OmniChannelType, OmniContact, OmniContactInbox, OmniConversation, OmniInbox,
    OmniInboxConfig, OmniInboxView, OmniMacro, OmniMacroAction, OmniMessage, SseEvent,
};
use crate::notify::{
    format_kb_context, generate_ai_auto_reply, select_relevant_kb_entries_for_categories,
    summarize_inbox_conversation, translate_text_with_settings,
};
use crate::storage::now_str;

use super::AppState;

// ======================== RBAC 与辅助函数 ========================

fn require_operator_or_admin(p: &AuthPrincipal) -> AppResult<()> {
    if matches!(p.role.as_str(), "admin" | "operator") {
        Ok(())
    } else {
        Err(AppError::forbidden("该操作需要管理员或运营权限"))
    }
}

fn require_agent_write(p: &AuthPrincipal) -> AppResult<()> {
    if matches!(p.role.as_str(), "admin" | "operator" | "support") {
        Ok(())
    } else {
        Err(AppError::forbidden("只读角色无权执行写入或回复操作"))
    }
}

fn normalize_tags(tags: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in tags {
        let clean: String = raw
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .take(32)
            .collect();
        if clean.is_empty() {
            continue;
        }
        let low = clean.to_ascii_lowercase();
        if seen.insert(low) {
            out.push(clean);
        }
    }
    out
}

pub(crate) fn inbox_visible_to_principal(p: &AuthPrincipal, inbox: &OmniInbox) -> bool {
    if !p.is_account_scoped() {
        return true;
    }
    if inbox.tags.is_empty() {
        return false;
    }
    inbox.tags.iter().any(|t| {
        let norm = t.trim().trim_start_matches('#').trim();
        !norm.is_empty()
            && p.allowed_tags.iter().any(|at| {
                let na = at.trim().trim_start_matches('#').trim();
                !na.is_empty() && na.eq_ignore_ascii_case(norm)
            })
    })
}

fn apply_optional_secret(target: &mut String, incoming: Option<String>) {
    if let Some(val) = incoming {
        let trimmed = val.trim();
        if trimmed == "******" || trimmed == "***" || trimmed == "••••••••" {
            return;
        }
        *target = trimmed.to_string();
    }
}

fn generate_random_hex_token() -> String {
    format!("{}", uuid::Uuid::new_v4().simple())
}

/// 渲染全渠道坐席回复与快捷宏文本中的动态客户变量与 Spintax（`{{name}}` / `{{phone}}` / `{{email}}` / `{{channel}}` / `{{agent}}` / `{A|B}`）。
pub(crate) fn render_omni_message_template(
    raw: &str,
    contact: Option<&OmniContact>,
    inbox: &OmniInbox,
    agent_name: &str,
) -> String {
    let customer_name = contact
        .map(|c| c.name.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("客户");
    let customer_phone = contact.map(|c| c.phone.trim()).unwrap_or("");
    let customer_email = contact.map(|c| c.email.trim()).unwrap_or("");
    let channel_label = inbox.channel_type.display_name();
    let substituted = raw
        .replace("{{name}}", customer_name)
        .replace("{{phone}}", customer_phone)
        .replace("{{email}}", customer_email)
        .replace("{{channel}}", channel_label)
        .replace("{{agent}}", agent_name.trim());
    crate::telegram::parser::render_spintax(&substituted)
}

fn build_inbox_view(
    inbox: &OmniInbox,
    convs: &[OmniConversation],
) -> OmniInboxView {
    let mut open_conversations = 0usize;
    let mut unread_messages = 0u64;
    for c in convs {
        if c.inbox_id == inbox.id {
            if c.status != "resolved" {
                open_conversations += 1;
            }
            unread_messages = unread_messages.saturating_add(u64::from(c.unread_count));
        }
    }
    let webhook_path = if inbox.channel_type == OmniChannelType::WebWidget {
        format!("/api/widget/{}/embed.js", inbox.config.widget_token)
    } else {
        format!("/api/webhooks/channels/{}", inbox.id)
    };
    OmniInboxView {
        id: inbox.id.clone(),
        name: inbox.name.clone(),
        channel_type: inbox.channel_type,
        channel_label: inbox.channel_type.display_name().to_string(),
        enabled: inbox.enabled,
        config: inbox.config.redacted_summary(),
        tags: inbox.tags.clone(),
        greeting_enabled: inbox.greeting_enabled,
        greeting_message: inbox.greeting_message.clone(),
        working_hours_enabled: inbox.working_hours_enabled,
        working_hours_start: inbox.working_hours_start.clone(),
        working_hours_end: inbox.working_hours_end.clone(),
        out_of_office_message: inbox.out_of_office_message.clone(),
        auto_assign_mode: inbox.auto_assign_mode.clone(),
        auto_assign_agent: inbox.auto_assign_agent.clone(),
        ai_auto_reply_enabled: inbox.ai_auto_reply_enabled,
        ai_prompt: inbox.ai_prompt.clone(),
        kb_categories: inbox.kb_categories.clone(),
        ai_cooldown_secs: inbox.ai_cooldown_secs,
        status: if inbox.status.trim().is_empty() {
            "正常".to_string()
        } else {
            inbox.status.clone()
        },
        last_error: inbox.last_error.clone(),
        last_event_at: inbox.last_event_at.clone(),
        total_received: inbox.total_received,
        total_sent: inbox.total_sent,
        webhook_path,
        open_conversations,
        unread_messages,
        created_at: inbox.created_at.clone(),
        updated_at: inbox.updated_at.clone(),
    }
}

fn infer_api_origin(headers: &HeaderMap, trust_proxy: bool) -> String {
    let proto = if trust_proxy {
        headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
            .filter(|s| matches!(*s, "http" | "https"))
            .unwrap_or("http")
    } else {
        "http"
    };
    let host = if trust_proxy {
        headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit(',').find(|p| !p.trim().is_empty()))
            .map(str::trim)
            .or_else(|| headers.get(header::HOST).and_then(|v| v.to_str().ok()))
            .unwrap_or("127.0.0.1:8080")
    } else {
        headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("127.0.0.1:8080")
    };
    format!("{proto}://{host}")
}

fn resolve_widget_cors_origin(inbox: &OmniInbox, headers: &HeaderMap) -> Result<String, AppError> {
    let req_origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    if inbox.config.widget_allowed_origins.is_empty() {
        return Ok(if req_origin.is_empty() {
            "*".to_string()
        } else {
            req_origin.to_string()
        });
    }
    if req_origin.is_empty() {
        return Ok("*".to_string());
    }
    let matched = inbox.config.widget_allowed_origins.iter().any(|allowed| {
        let a = allowed.trim().trim_end_matches('/');
        !a.is_empty()
            && (a == "*" || a.eq_ignore_ascii_case(req_origin.trim_end_matches('/')))
    });
    if matched {
        Ok(req_origin.to_string())
    } else {
        Err(AppError::forbidden("该站点域名不在在线客服组件允许白名单内"))
    }
}

fn attach_cors_headers(resp: &mut Response, allow_origin: &str) {
    if let Ok(hv) = HeaderValue::from_str(allow_origin) {
        resp.headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
    }
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type"),
    );
}

// ======================== 公开 Webhook 与 WebWidget 接口 ========================

/// `GET /api/webhooks/channels/{inbox_id}`：处理 Meta `hub.challenge`、X `crc_token`、企业微信 `echostr` 握手验证。
pub async fn verify_channel_webhook_handler(
    State(state): State<AppState>,
    Path(inbox_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let Some(inbox) = state.storage.get_omni_inbox(&inbox_id)? else {
        return Err(AppError::not_found("全渠道收件箱不存在"));
    };
    let (body, content_type) = handle_webhook_get_challenge(&inbox, &query)?;
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        body,
    )
        .into_response())
}

/// `POST /api/webhooks/channels/{inbox_id}`：接收全部社媒与自定义 API 通道的入站 Webhook 事件。
pub async fn receive_channel_webhook_handler(
    State(state): State<AppState>,
    Path(inbox_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Json<Value>> {
    let Some(inbox) = state.storage.get_omni_inbox(&inbox_id)? else {
        return Err(AppError::not_found("全渠道收件箱不存在"));
    };
    if !inbox.enabled {
        return Ok(Json(json!({ "ok": true, "ignored": "inbox_disabled" })));
    }
    let parsed = match verify_and_parse_webhook(&inbox, &headers, &query, &body) {
        Ok(list) => list,
        Err(e) => {
            state
                .storage
                .bump_omni_inbox_stats(&inbox.id, 0, 0, Some("异常"), Some(&e.to_string()));
            return Err(e);
        }
    };
    let (accepted, conv_id) = ingest_inbound_messages(&state, &inbox, parsed).await?;
    Ok(Json(json!({
        "ok": true,
        "accepted": accepted,
        "conversation_id": conv_id,
    })))
}

/// `GET /api/widget/{token}/embed.js`：输出官网实时在线客服嵌入脚本。
pub async fn serve_web_widget_embed_js_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let Some(inbox) = state.storage.find_omni_inbox_by_widget_token(&token)? else {
        return Err(AppError::not_found("在线客服组件不存在或已停用"));
    };
    let origin = infer_api_origin(&headers, state.config.trust_proxy);
    let js = render_web_widget_embed_js(&inbox, &origin);
    let mut resp = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=60"),
        ],
        js,
    )
        .into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("cross-origin"),
    );
    Ok(resp)
}

#[derive(Debug, Deserialize)]
pub struct WidgetMessagesQuery {
    pub source_id: String,
}

#[derive(Debug, Deserialize)]
pub struct WidgetSendMessageReq {
    pub source_id: String,
    pub content: String,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub phone: String,
}

/// `OPTIONS /api/widget/{token}/messages`：处理跨站官网小组件 CORS 预检请求。
pub async fn widget_messages_options_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let Some(inbox) = state.storage.find_omni_inbox_by_widget_token(&token)? else {
        return Err(AppError::not_found("在线客服组件不存在或已停用"));
    };
    let allow = resolve_widget_cors_origin(&inbox, &headers)?;
    let mut resp = StatusCode::NO_CONTENT.into_response();
    attach_cors_headers(&mut resp, &allow);
    Ok(resp)
}

/// `GET /api/widget/{token}/messages`：官网访客拉取本会话可见消息（严格隐藏内部私密备注 `private_note` 与系统流水 `activity`）。
pub async fn widget_list_messages_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(q): Query<WidgetMessagesQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let Some(inbox) = state.storage.find_omni_inbox_by_widget_token(&token)? else {
        return Err(AppError::not_found("在线客服组件不存在或已停用"));
    };
    let allow = resolve_widget_cors_origin(&inbox, &headers)?;
    let sid = q.source_id.trim();
    if sid.is_empty() || sid.len() > 128 {
        return Err(AppError::bad_request("无效的访客 source_id"));
    }
    let convs = state.storage.list_omni_conversations()?;
    let matched_conv = convs
        .iter()
        .find(|c| c.inbox_id == inbox.id && c.source_id == sid);
    let (conv_id, conv_status, csat_rating, visible_msgs): (String, String, Option<u8>, Vec<Value>) =
        if let Some(conv) = matched_conv {
            let msgs = state
                .storage
                .list_omni_messages_for_conversation(&conv.id, 100)?
                .into_iter()
                .filter(|m| matches!(m.message_type.as_str(), "incoming" | "outgoing"))
                .map(|m| {
                    json!({
                        "id": m.id,
                        "message_type": m.message_type,
                        "sender_name": m.sender_name,
                        "content": m.content,
                        "attachments": m.attachments,
                        "created_at": m.created_at,
                    })
                })
                .collect();
            (conv.id.clone(), conv.status.clone(), conv.csat_rating, msgs)
        } else {
            (String::new(), "open".to_string(), None, Vec::new())
        };
    let mut resp = Json(json!({
        "ok": true,
        "conversation_id": conv_id,
        "conversation_status": conv_status,
        "csat_rating": csat_rating,
        "messages": visible_msgs,
    }))
    .into_response();
    attach_cors_headers(&mut resp, &allow);
    Ok(resp)
}

#[derive(Debug, Deserialize)]
pub struct WidgetSubmitCsatReq {
    pub source_id: String,
    pub rating: u8,
    #[serde(default)]
    pub feedback: String,
}

/// `POST /api/widget/{token}/csat`：官网访客提交 1–5 星客服满意度评分与评价留言（结单后自动弹出）。
pub async fn widget_submit_csat_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
    Json(req): Json<WidgetSubmitCsatReq>,
) -> AppResult<Response> {
    let Some(inbox) = state.storage.find_omni_inbox_by_widget_token(&token)? else {
        return Err(AppError::not_found("在线客服组件不存在或已停用"));
    };
    let allow = resolve_widget_cors_origin(&inbox, &headers)?;
    let sid = req.source_id.trim();
    if sid.is_empty() || sid.len() > 128 {
        return Err(AppError::bad_request("无效的访客 source_id"));
    }
    if !(1..=5).contains(&req.rating) {
        return Err(AppError::bad_request("满意度评分范围须为 1–5 星"));
    }
    let Some(mut conv) = state
        .storage
        .list_omni_conversations()?
        .into_iter()
        .find(|c| c.inbox_id == inbox.id && c.source_id == sid)
    else {
        return Err(AppError::not_found("未找到该访客的客服会话"));
    };

    let clean_feedback: String = req.feedback.trim().chars().take(400).collect();
    let now = now_str();
    conv.csat_rating = Some(req.rating);
    conv.csat_feedback = clean_feedback.clone();
    conv.updated_at = now.clone();
    state.storage.upsert_omni_conversation(&conv)?;

    let act_text = if clean_feedback.is_empty() {
        format!("官网访客提交了满意度评价：{} / 5 星", req.rating)
    } else {
        format!(
            "官网访客提交了满意度评价：{} / 5 星（{}）",
            req.rating, clean_feedback
        )
    };
    let _ = state.storage.append_omni_message(&OmniMessage {
        id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
        conversation_id: conv.id.clone(),
        inbox_id: inbox.id.clone(),
        message_type: "activity".to_string(),
        sender_type: "system".to_string(),
        sender_name: "系统".to_string(),
        content: act_text,
        attachments: Vec::new(),
        external_msg_id: String::new(),
        delivery_status: "local".to_string(),
        error_message: String::new(),
        created_at: now,
    });
    let _ = state.sse_tx.send(SseEvent::OmniUpdated {
        inbox_id: inbox.id.clone(),
        conversation_id: conv.id.clone(),
        inbox_tags: inbox.tags.clone(),
    });
    crate::notify::emit_business_event_async(
        state.storage.clone(),
        "omni_csat_submitted",
        json!({
            "inbox_id": inbox.id,
            "inbox_name": inbox.name,
            "conversation_id": conv.id,
            "source_id": sid,
            "rating": req.rating,
            "feedback": clean_feedback,
        }),
    );

    let mut resp = Json(json!({
        "ok": true,
        "conversation_id": conv.id,
        "csat_rating": req.rating,
        "csat_feedback": clean_feedback,
    }))
    .into_response();
    attach_cors_headers(&mut resp, &allow);
    Ok(resp)
}

/// `POST /api/widget/{token}/messages`：官网访客发送消息，实时进入全渠道收件箱并触发欢迎语/AI 自动答疑。
pub async fn widget_send_message_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
    Json(req): Json<WidgetSendMessageReq>,
) -> AppResult<Response> {
    let Some(inbox) = state.storage.find_omni_inbox_by_widget_token(&token)? else {
        return Err(AppError::not_found("在线客服组件不存在或已停用"));
    };
    let allow = resolve_widget_cors_origin(&inbox, &headers)?;
    let sid = req.source_id.trim();
    let content = req.content.trim();
    if sid.is_empty() || sid.len() > 128 {
        return Err(AppError::bad_request("无效的访客 source_id"));
    }
    if content.is_empty() || content.chars().count() > 2000 {
        return Err(AppError::bad_request("消息内容不能为空且不超过 2000 字"));
    }
    let parsed = vec![ParsedInboundMessage {
        source_id: sid.to_string(),
        display_name: if req.sender_name.trim().is_empty() {
            format!("官网访客 {}", &sid.chars().take(6).collect::<String>())
        } else {
            req.sender_name.trim().chars().take(40).collect()
        },
        email: req.email.trim().chars().take(120).collect(),
        phone: req.phone.trim().chars().take(32).collect(),
        content: content.to_string(),
        ..Default::default()
    }];
    let (accepted, conv_id) = ingest_inbound_messages(&state, &inbox, parsed).await?;
    let mut resp = Json(json!({
        "ok": true,
        "accepted": accepted,
        "conversation_id": conv_id,
    }))
    .into_response();
    attach_cors_headers(&mut resp, &allow);
    Ok(resp)
}

// ======================== 全渠道收件箱（Inboxes）管理 ========================

pub async fn list_omni_inboxes_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<Value>> {
    let all_inboxes = state.storage.list_omni_inboxes()?;
    let convs = state.storage.list_omni_conversations()?;
    let visible: Vec<OmniInboxView> = all_inboxes
        .iter()
        .filter(|i| inbox_visible_to_principal(&principal, i))
        .map(|i| build_inbox_view(i, &convs))
        .collect();
    let total_unread: u64 = visible.iter().map(|v| v.unread_messages).sum();
    let total_open: usize = visible.iter().map(|v| v.open_conversations).sum();
    Ok(Json(json!({
        "inboxes": visible,
        "total_unread": total_unread,
        "total_open": total_open,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SaveOmniInboxReq {
    pub name: String,
    pub channel_type: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub greeting_enabled: Option<bool>,
    #[serde(default)]
    pub greeting_message: Option<String>,
    #[serde(default)]
    pub working_hours_enabled: Option<bool>,
    #[serde(default)]
    pub working_hours_start: Option<String>,
    #[serde(default)]
    pub working_hours_end: Option<String>,
    #[serde(default)]
    pub out_of_office_message: Option<String>,
    #[serde(default)]
    pub auto_assign_mode: Option<String>,
    #[serde(default)]
    pub auto_assign_agent: Option<String>,
    #[serde(default)]
    pub ai_auto_reply_enabled: Option<bool>,
    #[serde(default)]
    pub ai_prompt: Option<String>,
    #[serde(default)]
    pub kb_categories: Option<Vec<String>>,
    #[serde(default)]
    pub ai_cooldown_secs: Option<u64>,
    // Channel config fields (secrets masked-preserved on update)
    #[serde(default)]
    pub phone_number_id: Option<String>,
    #[serde(default)]
    pub page_id: Option<String>,
    #[serde(default)]
    pub ig_account_id: Option<String>,
    #[serde(default)]
    pub business_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub app_secret: Option<String>,
    #[serde(default)]
    pub verify_token: Option<String>,
    #[serde(default)]
    pub corp_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub encoding_aes_key: Option<String>,
    #[serde(default)]
    pub open_kfid: Option<String>,
    #[serde(default)]
    pub webhook_url: Option<String>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub widget_accent_color: Option<String>,
    #[serde(default)]
    pub widget_title: Option<String>,
    #[serde(default)]
    pub widget_welcome_text: Option<String>,
    #[serde(default)]
    pub widget_allowed_origins: Option<Vec<String>>,
    #[serde(default)]
    pub sandbox: Option<bool>,
}

fn apply_inbox_fields(
    inbox: &mut OmniInbox,
    req: SaveOmniInboxReq,
    principal: &AuthPrincipal,
) -> AppResult<()> {
    let clean_name: String = req.name.trim().chars().take(64).collect();
    if clean_name.is_empty() {
        return Err(AppError::bad_request("渠道收件箱名称不能为空"));
    }
    inbox.name = clean_name;
    if let Some(en) = req.enabled {
        inbox.enabled = en;
    }
    if let Some(tags) = req.tags {
        let norm = normalize_tags(&tags);
        if principal.is_account_scoped() {
            let allowed_set: HashSet<String> = principal
                .allowed_tags
                .iter()
                .map(|t| t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty())
                .collect();
            let filtered: Vec<String> = norm
                .into_iter()
                .filter(|t| allowed_set.contains(&t.to_ascii_lowercase()))
                .collect();
            if filtered.is_empty() {
                if let Some(first) = principal.allowed_tags.first() {
                    inbox.tags = vec![first.trim().trim_start_matches('#').to_string()];
                }
            } else {
                inbox.tags = filtered;
            }
        } else {
            inbox.tags = norm;
        }
    } else if principal.is_account_scoped() && inbox.tags.is_empty() {
        if let Some(first) = principal.allowed_tags.first() {
            inbox.tags = vec![first.trim().trim_start_matches('#').to_string()];
        }
    }

    if let Some(v) = req.greeting_enabled {
        inbox.greeting_enabled = v;
    }
    if let Some(v) = req.greeting_message {
        inbox.greeting_message = v.trim().chars().take(1000).collect();
    }
    if let Some(v) = req.working_hours_enabled {
        inbox.working_hours_enabled = v;
    }
    if let Some(v) = req.working_hours_start {
        inbox.working_hours_start = v.trim().chars().take(10).collect();
    }
    if let Some(v) = req.working_hours_end {
        inbox.working_hours_end = v.trim().chars().take(10).collect();
    }
    if let Some(v) = req.out_of_office_message {
        inbox.out_of_office_message = v.trim().chars().take(1000).collect();
    }
    if let Some(v) = req.auto_assign_mode {
        let mode = match v.trim() {
            "round_robin" => "round_robin",
            "specific" => "specific",
            _ => "none",
        };
        inbox.auto_assign_mode = mode.to_string();
    }
    if let Some(v) = req.auto_assign_agent {
        inbox.auto_assign_agent = v.trim().trim_start_matches('@').chars().take(48).collect();
    }
    if let Some(v) = req.ai_auto_reply_enabled {
        inbox.ai_auto_reply_enabled = v;
    }
    if let Some(v) = req.ai_prompt {
        inbox.ai_prompt = v.trim().chars().take(2000).collect();
    }
    if let Some(v) = req.kb_categories {
        inbox.kb_categories = normalize_tags(&v);
    }
    if let Some(v) = req.ai_cooldown_secs {
        inbox.ai_cooldown_secs = v.clamp(0, 3600);
    }

    let c = &mut inbox.config;
    if let Some(v) = req.phone_number_id {
        c.phone_number_id = v.trim().chars().take(64).collect();
    }
    if let Some(v) = req.page_id {
        c.page_id = v.trim().chars().take(64).collect();
    }
    if let Some(v) = req.ig_account_id {
        c.ig_account_id = v.trim().chars().take(64).collect();
    }
    if let Some(v) = req.business_id {
        c.business_id = v.trim().chars().take(64).collect();
    }
    if let Some(v) = req.account_id {
        c.account_id = v.trim().chars().take(64).collect();
    }
    apply_optional_secret(&mut c.access_token, req.access_token);
    apply_optional_secret(&mut c.app_secret, req.app_secret);
    apply_optional_secret(&mut c.verify_token, req.verify_token);
    if let Some(v) = req.corp_id {
        c.corp_id = v.trim().chars().take(64).collect();
    }
    if let Some(v) = req.agent_id {
        c.agent_id = v.trim().chars().take(64).collect();
    }
    apply_optional_secret(&mut c.encoding_aes_key, req.encoding_aes_key);
    if let Some(v) = req.open_kfid {
        c.open_kfid = v.trim().chars().take(64).collect();
    }
    if let Some(v) = req.webhook_url {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            crate::notify::validate_webhook_url(trimmed)?;
        }
        c.webhook_url = trimmed.to_string();
    }
    if let Some(v) = req.api_base {
        let trimmed = v.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with("http://")
            && !trimmed.starts_with("https://")
        {
            return Err(AppError::bad_request("API 地址必须以 http:// 或 https:// 开头"));
        }
        c.api_base = trimmed.trim_end_matches('/').to_string();
    }
    if let Some(v) = req.widget_accent_color {
        c.widget_accent_color = v.trim().chars().take(16).collect();
    }
    if let Some(v) = req.widget_title {
        c.widget_title = v.trim().chars().take(64).collect();
    }
    if let Some(v) = req.widget_welcome_text {
        c.widget_welcome_text = v.trim().chars().take(400).collect();
    }
    if let Some(v) = req.widget_allowed_origins {
        c.widget_allowed_origins = v
            .into_iter()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .take(30)
            .collect();
    }
    if let Some(v) = req.sandbox {
        c.sandbox = v;
    }

    if inbox.channel_type == OmniChannelType::WebWidget && c.widget_token.trim().is_empty() {
        c.widget_token = generate_random_hex_token();
    }
    if matches!(
        inbox.channel_type,
        OmniChannelType::Whatsapp
            | OmniChannelType::Facebook
            | OmniChannelType::Instagram
            | OmniChannelType::CustomApi
    ) && c.verify_token.trim().is_empty()
    {
        c.verify_token = format!("asp_vrf_{}", &generate_random_hex_token()[..16]);
    }
    Ok(())
}

pub async fn create_omni_inbox_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveOmniInboxReq>,
) -> AppResult<Json<Value>> {
    require_operator_or_admin(&principal)?;
    let ch_raw = req
        .channel_type
        .as_deref()
        .ok_or_else(|| AppError::bad_request("必须指定渠道类型 channel_type"))?;
    let channel_type = OmniChannelType::from_str_loose(ch_raw)
        .ok_or_else(|| AppError::bad_request(format!("不支持的社媒渠道类型: {ch_raw}")))?;
    let now = now_str();
    let mut inbox = OmniInbox {
        id: format!("oi_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
        name: String::new(),
        channel_type,
        enabled: true,
        config: OmniInboxConfig::default(),
        tags: Vec::new(),
        greeting_enabled: false,
        greeting_message: String::new(),
        working_hours_enabled: false,
        working_hours_start: "09:00".to_string(),
        working_hours_end: "18:00".to_string(),
        out_of_office_message: String::new(),
        auto_assign_mode: "none".to_string(),
        auto_assign_agent: String::new(),
        ai_auto_reply_enabled: false,
        ai_prompt: String::new(),
        kb_categories: Vec::new(),
        ai_cooldown_secs: 15,
        status: "正常".to_string(),
        last_error: String::new(),
        last_event_at: String::new(),
        total_received: 0,
        total_sent: 0,
        created_at: now.clone(),
        updated_at: now,
    };
    apply_inbox_fields(&mut inbox, req, &principal)?;
    let created_verify_token = inbox.config.verify_token.clone();
    state.storage.upsert_omni_inbox(&inbox)?;
    state.tasks.append_audit_log(
        "-",
        &format!("新增社媒渠道 · {}", inbox.name),
        "成功",
        inbox.channel_type.display_name(),
        &principal.username,
    );
    let view = build_inbox_view(&inbox, &[]);
    Ok(Json(json!({
        "ok": true,
        "inbox": view,
        "generated_verify_token": created_verify_token,
    })))
}

pub async fn update_omni_inbox_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<SaveOmniInboxReq>,
) -> AppResult<Json<Value>> {
    require_operator_or_admin(&principal)?;
    let Some(mut inbox) = state.storage.get_omni_inbox(&id)? else {
        return Err(AppError::not_found("全渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权修改该标签分组外的社媒收件箱"));
    }
    apply_inbox_fields(&mut inbox, req, &principal)?;
    inbox.updated_at = now_str();
    state.storage.upsert_omni_inbox(&inbox)?;
    state.tasks.append_audit_log(
        "-",
        &format!("更新社媒渠道 · {}", inbox.name),
        "成功",
        inbox.channel_type.display_name(),
        &principal.username,
    );
    let convs = state.storage.list_omni_conversations()?;
    Ok(Json(json!({
        "ok": true,
        "inbox": build_inbox_view(&inbox, &convs),
    })))
}

pub async fn delete_omni_inbox_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    require_operator_or_admin(&principal)?;
    let Some(inbox) = state.storage.get_omni_inbox(&id)? else {
        return Err(AppError::not_found("全渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权删除该标签分组外的社媒收件箱"));
    }
    state.storage.delete_omni_inbox(&id)?;
    state.tasks.append_audit_log(
        "-",
        &format!("删除社媒渠道 · {}", inbox.name),
        "成功",
        inbox.channel_type.display_name(),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

pub async fn test_omni_inbox_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    require_operator_or_admin(&principal)?;
    let Some(inbox) = state.storage.get_omni_inbox(&id)? else {
        return Err(AppError::not_found("全渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权检测该社媒收件箱"));
    }
    let settings = state.storage.get_settings().unwrap_or_default();
    match probe_inbox_connection(&settings, &inbox).await {
        Ok(msg) => {
            state
                .storage
                .bump_omni_inbox_stats(&inbox.id, 0, 0, Some("正常"), Some(""));
            Ok(Json(json!({ "ok": true, "message": msg })))
        }
        Err(err) => {
            state
                .storage
                .bump_omni_inbox_stats(&inbox.id, 0, 0, Some("异常"), Some(&err));
            Ok(Json(json!({ "ok": false, "message": err })))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SimulateOmniInboundReq {
    #[serde(default)]
    pub source_id: String,
    #[serde(default)]
    pub sender_name: String,
    pub content: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub email: String,
}

/// 离线模拟客户从指定社媒渠道发送入站消息（用于上线前演练欢迎语、AI 知识库回复、派单与三栏收件箱体验）。
pub async fn simulate_omni_inbound_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<SimulateOmniInboundReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let Some(inbox) = state.storage.get_omni_inbox(&id)? else {
        return Err(AppError::not_found("全渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权操作该社媒收件箱"));
    }
    let content = req.content.trim();
    if content.is_empty() {
        return Err(AppError::bad_request("模拟消息内容不能为空"));
    }
    let sid = if req.source_id.trim().is_empty() {
        format!("sim_{}_demo", inbox.channel_type.as_str())
    } else {
        req.source_id.trim().to_string()
    };
    let name = if req.sender_name.trim().is_empty() {
        format!("{} 模拟客户", inbox.channel_type.display_name())
    } else {
        req.sender_name.trim().to_string()
    };
    let parsed = vec![ParsedInboundMessage {
        source_id: sid,
        display_name: name,
        phone: req.phone.trim().to_string(),
        email: req.email.trim().to_string(),
        content: content.to_string(),
        ..Default::default()
    }];
    let (accepted, conv_id) = ingest_inbound_messages(&state, &inbox, parsed).await?;
    Ok(Json(json!({
        "ok": true,
        "accepted": accepted,
        "conversation_id": conv_id,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BroadcastOmniInboxReq {
    pub content: String,
    #[serde(default)]
    pub source_ids: Vec<String>,
}

/// 向指定社媒渠道的选定联系人/群组（或企业微信群机器人 Webhook）一键推送消息。
pub async fn broadcast_omni_inbox_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<BroadcastOmniInboxReq>,
) -> AppResult<Json<Value>> {
    require_operator_or_admin(&principal)?;
    let Some(inbox) = state.storage.get_omni_inbox(&id)? else {
        return Err(AppError::not_found("全渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权向该社媒收件箱推送消息"));
    }
    let text = req.content.trim();
    if text.is_empty() {
        return Err(AppError::bad_request("推送正文不能为空"));
    }
    let settings = state.storage.get_settings().unwrap_or_default();
    let mut seen_targets = HashSet::new();
    let mut targets: Vec<String> = req
        .source_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_targets.insert(s.clone()))
        .collect();
    let cibs = state.storage.list_omni_contact_inboxes()?;
    if targets.is_empty() {
        if inbox.channel_type == OmniChannelType::Wecom
            && !inbox.config.webhook_url.trim().is_empty()
        {
            targets.push("wecom_group_robot".to_string());
        } else {
            targets = cibs
                .iter()
                .filter(|ci| ci.inbox_id == inbox.id)
                .map(|ci| ci.source_id.clone())
                .filter(|s| seen_targets.insert(s.clone()))
                .take(100)
                .collect();
        }
    }
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "当前通道暂无历史联系人目标，请手动填写目标 ID 或先收到客户消息",
        ));
    }

    let contacts_by_id: HashMap<String, OmniContact> = state
        .storage
        .list_omni_contacts()
        .unwrap_or_default()
        .into_iter()
        .map(|c| (c.id.clone(), c))
        .collect();
    let contact_by_source: HashMap<String, OmniContact> = cibs
        .iter()
        .filter(|ci| ci.inbox_id == inbox.id)
        .filter_map(|ci| {
            contacts_by_id
                .get(&ci.contact_id)
                .map(|c| (ci.source_id.clone(), c.clone()))
        })
        .collect();
    let mut conv_by_source: HashMap<String, OmniConversation> = state
        .storage
        .list_omni_conversations()
        .unwrap_or_default()
        .into_iter()
        .filter(|cv| cv.inbox_id == inbox.id)
        .map(|cv| (cv.source_id.clone(), cv))
        .collect();

    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut errors = Vec::new();
    let mut timeline_logged = 0usize;
    let now = now_str();
    let dummy_conv = OmniConversation {
        id: String::new(),
        inbox_id: inbox.id.clone(),
        channel_type: inbox.channel_type,
        contact_id: String::new(),
        contact_inbox_id: String::new(),
        source_id: String::new(),
        status: "open".to_string(),
        priority: "none".to_string(),
        assignee: String::new(),
        labels: Vec::new(),
        unread_count: 0,
        snooze_until: String::new(),
        first_reply_at: String::new(),
        last_incoming_at: String::new(),
        last_message_at: now.clone(),
        last_message_preview: String::new(),
        last_ai_replied_at: 0,
        csat_rating: None,
        csat_feedback: String::new(),
        created_at: now.clone(),
        updated_at: now.clone(),
    };

    for sid in targets.iter().take(100) {
        let recipient_contact = contact_by_source.get(sid);
        let rendered =
            render_omni_message_template(text, recipient_contact, &inbox, &principal.username);
        let conv_ref = conv_by_source.get(sid).unwrap_or(&dummy_conv);
        match dispatch_outbound_message(
            &settings,
            &inbox,
            sid,
            &rendered,
            &[],
            conv_ref,
            recipient_contact,
        )
        .await
        {
            Ok((delivery_status, ext_id)) => {
                succeeded += 1;
                if let Some(existing_conv) = conv_by_source.get_mut(sid) {
                    let msg_now = now_str();
                    let _ = state.storage.append_omni_message(&OmniMessage {
                        id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
                        conversation_id: existing_conv.id.clone(),
                        inbox_id: inbox.id.clone(),
                        message_type: "outgoing".to_string(),
                        sender_type: "agent".to_string(),
                        sender_name: format!("{} (广播)", principal.username),
                        content: rendered.clone(),
                        attachments: Vec::new(),
                        external_msg_id: ext_id,
                        delivery_status,
                        error_message: String::new(),
                        created_at: msg_now.clone(),
                    });
                    existing_conv.last_message_at = msg_now.clone();
                    existing_conv.last_message_preview = rendered.chars().take(120).collect();
                    existing_conv.updated_at = msg_now;
                    let _ = state.storage.upsert_omni_conversation(existing_conv);
                    let _ = state.sse_tx.send(SseEvent::OmniUpdated {
                        inbox_id: inbox.id.clone(),
                        conversation_id: existing_conv.id.clone(),
                        inbox_tags: inbox.tags.clone(),
                    });
                    timeline_logged += 1;
                }
            }
            Err(e) => {
                failed += 1;
                if errors.len() < 5 {
                    errors.push(format!("{sid}: {e}"));
                }
            }
        }
    }
    state.storage.bump_omni_inbox_stats(
        &inbox.id,
        0,
        succeeded as u64,
        None,
        errors.first().map(String::as_str),
    );
    state.tasks.append_audit_log(
        "-",
        &format!("社媒广播 · {}", inbox.name),
        if failed == 0 { "成功" } else { "部分失败" },
        &format!("成功 {succeeded} / 失败 {failed}（已回写 {timeline_logged} 条会话时间线）"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": failed == 0,
        "succeeded": succeeded,
        "failed": failed,
        "timeline_logged": timeline_logged,
        "errors": errors,
    })))
}

// ======================== 全渠道会话与消息（Chatwoot 三栏收件箱） ========================

#[derive(Debug, Deserialize, Default)]
pub struct ListOmniConversationsQuery {
    #[serde(default)]
    pub channel_type: String,
    #[serde(default)]
    pub inbox_id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub assignee_scope: String,
    #[serde(default)]
    pub priority: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub unread_only: bool,
    #[serde(default)]
    pub search: String,
}

#[derive(Debug, Serialize)]
pub struct OmniConversationRow {
    #[serde(flatten)]
    pub conversation: OmniConversation,
    pub inbox_name: String,
    pub channel_label: String,
    pub contact_name: String,
    pub contact_phone: String,
    pub contact_email: String,
    pub contact_crm_status: String,
    pub contact_tags: Vec<String>,
}

pub async fn list_omni_conversations_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<ListOmniConversationsQuery>,
) -> AppResult<Json<Value>> {
    let all_inboxes = state.storage.list_omni_inboxes()?;
    let visible_inboxes: HashMap<String, OmniInbox> = all_inboxes
        .into_iter()
        .filter(|i| inbox_visible_to_principal(&principal, i))
        .map(|i| (i.id.clone(), i))
        .collect();
    let contacts: HashMap<String, OmniContact> = state
        .storage
        .list_omni_contacts()?
        .into_iter()
        .map(|c| (c.id.clone(), c))
        .collect();
    let all_convs = state.storage.list_omni_conversations()?;

    let mut total_unread = 0u64;
    let mut open_count = 0usize;
    let mut pending_count = 0usize;
    let mut snoozed_count = 0usize;
    let mut resolved_count = 0usize;
    let mut mine_count = 0usize;
    let mut unassigned_count = 0usize;

    let want_channel = q.channel_type.trim().to_ascii_lowercase();
    let want_inbox = q.inbox_id.trim();
    let want_status = q.status.trim().to_ascii_lowercase();
    let want_scope = q.assignee_scope.trim().to_ascii_lowercase();
    let want_priority = q.priority.trim().to_ascii_lowercase();
    let want_label = q.label.trim().to_ascii_lowercase();
    let want_search = q.search.trim().to_ascii_lowercase();

    let mut label_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut rows = Vec::new();
    for c in all_convs {
        let Some(inbox) = visible_inboxes.get(&c.inbox_id) else {
            continue;
        };
        for l in &c.labels {
            let clean = l.trim();
            if !clean.is_empty() {
                label_set.insert(clean.to_string());
            }
        }
        total_unread = total_unread.saturating_add(u64::from(c.unread_count));
        match c.status.as_str() {
            "open" => open_count += 1,
            "pending" => pending_count += 1,
            "snoozed" => snoozed_count += 1,
            "resolved" => resolved_count += 1,
            _ => open_count += 1,
        }
        if c.status != "resolved" {
            if c.assignee.eq_ignore_ascii_case(&principal.username) {
                mine_count += 1;
            }
            if c.assignee.trim().is_empty() {
                unassigned_count += 1;
            }
        }

        if q.unread_only && c.unread_count == 0 {
            continue;
        }

        if !want_channel.is_empty()
            && want_channel != "all"
            && c.channel_type.as_str() != want_channel
        {
            continue;
        }
        if !want_inbox.is_empty() && c.inbox_id != want_inbox {
            continue;
        }
        if !want_status.is_empty() && want_status != "all" && c.status != want_status {
            continue;
        }
        if want_scope == "mine" && !c.assignee.eq_ignore_ascii_case(&principal.username) {
            continue;
        }
        if want_scope == "unassigned" && !c.assignee.trim().is_empty() {
            continue;
        }
        if !want_priority.is_empty() && want_priority != "all" && c.priority != want_priority {
            continue;
        }
        if !want_label.is_empty()
            && !c
                .labels
                .iter()
                .any(|l| l.to_ascii_lowercase() == want_label)
        {
            continue;
        }

        let contact = contacts.get(&c.contact_id);
        let contact_name = contact
            .map(|x| x.name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| c.source_id.clone());
        let contact_phone = contact.map(|x| x.phone.clone()).unwrap_or_default();
        let contact_email = contact.map(|x| x.email.clone()).unwrap_or_default();
        let contact_crm_status = contact
            .map(|x| x.crm_status.clone())
            .unwrap_or_else(|| "new".to_string());
        let contact_tags = contact.map(|x| x.tags.clone()).unwrap_or_default();

        if !want_search.is_empty() {
            let hay = format!(
                "{} {} {} {} {} {} {}",
                contact_name,
                c.source_id,
                contact_phone,
                contact_email,
                c.last_message_preview,
                inbox.name,
                c.labels.join(" ")
            )
            .to_ascii_lowercase();
            if !hay.contains(&want_search) {
                continue;
            }
        }

        rows.push(OmniConversationRow {
            conversation: c,
            inbox_name: inbox.name.clone(),
            channel_label: inbox.channel_type.display_name().to_string(),
            contact_name,
            contact_phone,
            contact_email,
            contact_crm_status,
            contact_tags,
        });
    }

    rows.sort_by(|a, b| {
        b.conversation
            .last_message_at
            .cmp(&a.conversation.last_message_at)
    });
    rows.truncate(300);

    let available_labels: Vec<String> = label_set.into_iter().take(100).collect();

    Ok(Json(json!({
        "conversations": rows,
        "available_labels": available_labels,
        "summary": {
            "total_unread": total_unread,
            "open_count": open_count,
            "pending_count": pending_count,
            "snoozed_count": snoozed_count,
            "resolved_count": resolved_count,
            "mine_count": mine_count,
            "unassigned_count": unassigned_count,
        }
    })))
}

fn extract_phone_digits(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// 按规范化手机号跨库自动关联已筛出的 Telegram UID 档案与 CRM 线索，打通「外部社媒客户 ↔ Telegram 私域」身份图谱。
fn resolve_linked_tg_profile(
    state: &AppState,
    principal: &AuthPrincipal,
    contact: Option<&OmniContact>,
    conv: &OmniConversation,
) -> Option<Value> {
    let mut candidate_digits = contact
        .map(|c| extract_phone_digits(&c.phone))
        .unwrap_or_default();
    if candidate_digits.len() < 7 && conv.channel_type == OmniChannelType::Whatsapp {
        let from_src = extract_phone_digits(&conv.source_id);
        if from_src.len() >= 7 {
            candidate_digits = from_src;
        }
    }
    if candidate_digits.len() < 7 {
        return None;
    }

    let allowed_pr_tasks: Option<HashSet<String>> = if principal.is_account_scoped() {
        let tasks = state
            .storage
            .list_tasks(Some(&[crate::models::TaskKind::PhoneResolve]))
            .unwrap_or_default();
        Some(
            tasks
                .into_iter()
                .filter(|t| super::system::ensure_task_record_allowed(state, principal, t).is_ok())
                .map(|t| t.id)
                .collect(),
        )
    } else {
        None
    };

    let mut matched_pr: Option<crate::models::PhoneResolveResultRecord> = None;
    if let Ok(all_pr) = state.storage.list_all_phone_resolve_results() {
        for (tid, rows) in all_pr {
            if let Some(ref allowed) = allowed_pr_tasks {
                if !allowed.contains(&tid) {
                    continue;
                }
            }
            for row in rows {
                if row.status != "matched" || row.user_id.is_none() {
                    continue;
                }
                if extract_phone_digits(&row.phone) == candidate_digits {
                    let take = matched_pr
                        .as_ref()
                        .map(|prev| row.resolved_at >= prev.resolved_at)
                        .unwrap_or(true);
                    if take {
                        matched_pr = Some(row);
                    }
                }
            }
        }
    }

    let matched_lead = if let Some(uid) = matched_pr.as_ref().and_then(|r| r.user_id) {
        state.storage.get_lead_by_user_id(uid).ok().flatten()
    } else {
        state
            .storage
            .list_leads(None, None, None, 2_000)
            .ok()
            .and_then(|leads| {
                leads
                    .into_iter()
                    .find(|l| extract_phone_digits(&l.phone) == candidate_digits)
            })
    };

    match (matched_pr, matched_lead) {
        (None, None) => None,
        (pr, lead) => {
            let source = match (pr.is_some(), lead.is_some()) {
                (true, true) => "both",
                (true, false) => "phone_resolve",
                _ => "crm_lead",
            };
            let user_id = pr
                .as_ref()
                .and_then(|r| r.user_id)
                .or_else(|| lead.as_ref().map(|l| l.user_id))
                .unwrap_or(0);
            if user_id <= 0 {
                return None;
            }
            let username = pr
                .as_ref()
                .map(|r| r.username.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| lead.as_ref().map(|l| l.username.trim().to_string()))
                .unwrap_or_default();
            let name = pr
                .as_ref()
                .map(|r| r.name.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| lead.as_ref().map(|l| l.name.trim().to_string()))
                .unwrap_or_default();
            let phone = pr
                .as_ref()
                .map(|r| r.phone.clone())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| lead.as_ref().map(|l| l.phone.clone()))
                .unwrap_or_else(|| format!("+{candidate_digits}"));
            Some(json!({
                "user_id": user_id,
                "access_hash": pr.as_ref().and_then(|r| r.access_hash.clone()).unwrap_or_default(),
                "username": username,
                "name": name,
                "phone": phone,
                "is_premium": pr.as_ref().map(|r| r.is_premium).unwrap_or(false)
                    || lead.as_ref().map(|l| l.is_premium).unwrap_or(false),
                "last_seen_label": pr
                    .as_ref()
                    .map(|r| r.last_seen_label.clone())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| lead.as_ref().map(|l| l.last_seen_label.clone()))
                    .unwrap_or_default(),
                "resolved_by_account_id": pr
                    .as_ref()
                    .map(|r| r.resolved_by_account_id.clone())
                    .unwrap_or_default(),
                "crm_status": lead.as_ref().map(|l| l.status.clone()).unwrap_or_default(),
                "crm_tag": lead.as_ref().map(|l| l.tag.clone()).unwrap_or_default(),
                "source": source,
            }))
        }
    }
}

pub async fn get_omni_conversation_messages_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let Some(conv) = state.storage.get_omni_conversation(&id)? else {
        return Err(AppError::not_found("全渠道会话不存在"));
    };
    let Some(inbox) = state.storage.get_omni_inbox(&conv.inbox_id)? else {
        return Err(AppError::not_found("所属渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权查看该全渠道会话"));
    }
    let messages = state
        .storage
        .list_omni_messages_for_conversation(&conv.id, 200)?;
    let contact = state.storage.get_omni_contact(&conv.contact_id)?;
    let contact_inboxes: Vec<OmniContactInbox> = state
        .storage
        .list_omni_contact_inboxes()?
        .into_iter()
        .filter(|ci| ci.contact_id == conv.contact_id)
        .collect();
    let linked_tg_profile = resolve_linked_tg_profile(&state, &principal, contact.as_ref(), &conv);
    Ok(Json(json!({
        "conversation": conv,
        "inbox": build_inbox_view(&inbox, &[]),
        "contact": contact,
        "contact_inboxes": contact_inboxes,
        "messages": messages,
        "linked_tg_profile": linked_tg_profile,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SendOmniMessageReq {
    pub content: String,
    /// `true` 表示 Chatwoot 内部私密协作备注（仅团队坐席可见，绝不发送给外部社媒客户）
    #[serde(default)]
    pub private_note: bool,
    #[serde(default)]
    pub attachments: Vec<OmniAttachment>,
}

pub async fn send_omni_message_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<SendOmniMessageReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let Some(mut conv) = state.storage.get_omni_conversation(&id)? else {
        return Err(AppError::not_found("全渠道会话不存在"));
    };
    let Some(inbox) = state.storage.get_omni_inbox(&conv.inbox_id)? else {
        return Err(AppError::not_found("所属渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权回复该全渠道会话"));
    }
    let content = req.content.trim();
    if content.is_empty() && req.attachments.is_empty() {
        return Err(AppError::bad_request("消息内容或附件不能为空"));
    }
    let now = now_str();

    if req.private_note {
        let msg = OmniMessage {
            id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: conv.id.clone(),
            inbox_id: inbox.id.clone(),
            message_type: "private_note".to_string(),
            sender_type: "agent".to_string(),
            sender_name: principal.username.clone(),
            content: content.to_string(),
            attachments: req.attachments,
            external_msg_id: String::new(),
            delivery_status: "local".to_string(),
            error_message: String::new(),
            created_at: now.clone(),
        };
        state.storage.append_omni_message(&msg)?;
        conv.updated_at = now;
        state.storage.upsert_omni_conversation(&conv)?;
        let _ = state.sse_tx.send(SseEvent::OmniUpdated {
            inbox_id: inbox.id.clone(),
            conversation_id: conv.id.clone(),
            inbox_tags: inbox.tags.clone(),
        });
        return Ok(Json(json!({ "ok": true, "message": msg })));
    }

    let settings = state.storage.get_settings().unwrap_or_default();
    let contact = state.storage.get_omni_contact(&conv.contact_id)?;
    let rendered_content =
        render_omni_message_template(content, contact.as_ref(), &inbox, &principal.username);
    let (delivery_status, external_msg_id, error_message) = match dispatch_outbound_message(
        &settings,
        &inbox,
        &conv.source_id,
        &rendered_content,
        &req.attachments,
        &conv,
        contact.as_ref(),
    )
    .await
    {
        Ok((st, eid)) => (st, eid, String::new()),
        Err(e) => ("failed".to_string(), String::new(), e),
    };

    let msg = OmniMessage {
        id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
        conversation_id: conv.id.clone(),
        inbox_id: inbox.id.clone(),
        message_type: "outgoing".to_string(),
        sender_type: "agent".to_string(),
        sender_name: principal.username.clone(),
        content: rendered_content.clone(),
        attachments: req.attachments,
        external_msg_id,
        delivery_status: delivery_status.clone(),
        error_message: error_message.clone(),
        created_at: now.clone(),
    };
    state.storage.append_omni_message(&msg)?;

    if conv.first_reply_at.trim().is_empty() {
        conv.first_reply_at = now.clone();
    }
    conv.unread_count = 0;
    conv.last_message_at = now.clone();
    conv.last_message_preview = rendered_content.chars().take(120).collect();
    if conv.assignee.trim().is_empty() {
        conv.assignee = principal.username.clone();
    }
    conv.updated_at = now;
    state.storage.upsert_omni_conversation(&conv)?;
    state.storage.bump_omni_inbox_stats(
        &inbox.id,
        0,
        if delivery_status == "failed" { 0 } else { 1 },
        if delivery_status == "failed" {
            None
        } else {
            Some("正常")
        },
        if error_message.is_empty() {
            Some("")
        } else {
            Some(error_message.as_str())
        },
    );
    state.tasks.append_audit_log(
        "-",
        "全渠道回复",
        if delivery_status == "failed" { "失败" } else { "成功" },
        &format!(
            "{} · {} ({})",
            inbox.name,
            contact
                .as_ref()
                .map(|c| c.name.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&conv.source_id),
            if error_message.is_empty() {
                inbox.channel_type.display_name()
            } else {
                error_message.as_str()
            }
        ),
        &principal.username,
    );
    let _ = state.sse_tx.send(SseEvent::OmniUpdated {
        inbox_id: inbox.id.clone(),
        conversation_id: conv.id.clone(),
        inbox_tags: inbox.tags.clone(),
    });
    Ok(Json(json!({
        "ok": delivery_status != "failed",
        "message": msg,
        "error": if error_message.is_empty() { Value::Null } else { Value::String(error_message) },
    })))
}

/// 原位重试一条投递失败的对外回复消息（不产生重复气泡，成功后同步更新收件箱计数与「全渠道回复」审计日志）。
pub async fn retry_omni_message_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((conv_id, msg_id)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let Some(mut conv) = state.storage.get_omni_conversation(&conv_id)? else {
        return Err(AppError::not_found("全渠道会话不存在"));
    };
    let Some(inbox) = state.storage.get_omni_inbox(&conv.inbox_id)? else {
        return Err(AppError::not_found("所属渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权操作该全渠道会话"));
    }
    let Some(orig_msg) = state
        .storage
        .get_omni_message_in_conversation(&conv.id, &msg_id)?
    else {
        return Err(AppError::not_found("目标消息不存在于当前会话"));
    };
    if orig_msg.message_type != "outgoing" || orig_msg.delivery_status != "failed" {
        return Err(AppError::bad_request(
            "仅支持重试投递失败的对外回复消息",
        ));
    }

    let settings = state.storage.get_settings().unwrap_or_default();
    let contact = state.storage.get_omni_contact(&conv.contact_id)?;
    let (delivery_status, external_msg_id, error_message) = match dispatch_outbound_message(
        &settings,
        &inbox,
        &conv.source_id,
        &orig_msg.content,
        &orig_msg.attachments,
        &conv,
        contact.as_ref(),
    )
    .await
    {
        Ok((st, eid)) => (st, eid, String::new()),
        Err(e) => ("failed".to_string(), String::new(), e),
    };

    let updated_msg = state
        .storage
        .update_omni_message_delivery(
            &conv.id,
            &orig_msg.id,
            &delivery_status,
            &external_msg_id,
            &error_message,
        )?
        .unwrap_or(orig_msg);

    let now = now_str();
    if delivery_status != "failed" {
        if conv.first_reply_at.trim().is_empty() {
            conv.first_reply_at = now.clone();
        }
        conv.unread_count = 0;
        conv.updated_at = now;
        state.storage.upsert_omni_conversation(&conv)?;
    }
    state.storage.bump_omni_inbox_stats(
        &inbox.id,
        0,
        if delivery_status == "failed" { 0 } else { 1 },
        if delivery_status == "failed" {
            None
        } else {
            Some("正常")
        },
        if error_message.is_empty() {
            Some("")
        } else {
            Some(error_message.as_str())
        },
    );
    state.tasks.append_audit_log(
        "-",
        "全渠道回复",
        if delivery_status == "failed" { "失败" } else { "成功" },
        &format!(
            "重试发送 · {} · {} ({})",
            inbox.name,
            contact
                .as_ref()
                .map(|c| c.name.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&conv.source_id),
            if error_message.is_empty() {
                inbox.channel_type.display_name()
            } else {
                error_message.as_str()
            }
        ),
        &principal.username,
    );
    let _ = state.sse_tx.send(SseEvent::OmniUpdated {
        inbox_id: inbox.id.clone(),
        conversation_id: conv.id.clone(),
        inbox_tags: inbox.tags.clone(),
    });
    Ok(Json(json!({
        "ok": delivery_status != "failed",
        "message": updated_msg,
        "error": if error_message.is_empty() { Value::Null } else { Value::String(error_message) },
    })))
}

/// 校验并规范化全渠道延后唤醒时间（兼容 `YYYY-MM-DD HH:MM`、`YYYY-MM-DD HH:MM:SS` 与 HTML5 `datetime-local` 的 `YYYY-MM-DDTHH:MM`），
/// 统一落盘为 `YYYY-MM-DD HH:MM`，避免因 ASCII `'T' > ' '` 或非法文本导致调度器字典序比较永久不唤醒。
pub(crate) fn normalize_omni_snooze_until(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    const FORMATS: &[&str] = &[
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%dT%H:%M:%S",
    ];
    for fmt in FORMATS {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Ok(dt.format("%Y-%m-%d %H:%M").to_string());
        }
    }
    Err(AppError::bad_request(
        "延后唤醒时间格式无效，请使用 YYYY-MM-DD HH:MM（例如 2026-12-31 09:00）",
    ))
}

#[derive(Debug, Deserialize)]
pub struct UpdateOmniConversationReq {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub assignee: Option<String>,
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    #[serde(default)]
    pub snooze_until: Option<String>,
    #[serde(default)]
    pub mark_read: Option<bool>,
    #[serde(default)]
    pub csat_rating: Option<u8>,
    #[serde(default)]
    pub csat_feedback: Option<String>,
}

pub async fn update_omni_conversation_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UpdateOmniConversationReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let Some(mut conv) = state.storage.get_omni_conversation(&id)? else {
        return Err(AppError::not_found("全渠道会话不存在"));
    };
    let Some(inbox) = state.storage.get_omni_inbox(&conv.inbox_id)? else {
        return Err(AppError::not_found("所属渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权操作该全渠道会话"));
    }

    let now = now_str();
    let mut activities = Vec::new();
    if let Some(st) = req.status {
        let norm = match st.trim() {
            "open" | "pending" | "snoozed" | "resolved" => st.trim().to_string(),
            other => return Err(AppError::bad_request(format!("无效会话状态: {other}"))),
        };
        if conv.status != norm {
            conv.status = norm.clone();
            if norm != "snoozed" {
                conv.snooze_until.clear();
            }
            if norm == "resolved" {
                conv.unread_count = 0;
            }
            activities.push(format!("{} 将会话状态改为「{norm}」", principal.username));
        }
    }
    if let Some(pr) = req.priority {
        let norm = match pr.trim() {
            "none" | "low" | "medium" | "high" | "urgent" => pr.trim().to_string(),
            other => return Err(AppError::bad_request(format!("无效优先级: {other}"))),
        };
        if conv.priority != norm {
            conv.priority = norm.clone();
            activities.push(format!("{} 将优先级设为「{norm}」", principal.username));
        }
    }
    if let Some(assignee) = req.assignee {
        let clean: String = assignee
            .trim()
            .trim_start_matches('@')
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect::<String>()
            .trim()
            .to_string();
        if conv.assignee != clean {
            conv.assignee = clean.clone();
            if clean.is_empty() {
                activities.push(format!("{} 释放了会话归属", principal.username));
            } else {
                activities.push(format!("{} 将会话指派给 @{clean}", principal.username));
            }
        }
    }
    if let Some(labels) = req.labels {
        conv.labels = normalize_tags(&labels);
    }
    if let Some(snooze) = req.snooze_until {
        let clean = normalize_omni_snooze_until(&snooze)?;
        conv.snooze_until = clean.clone();
        if !clean.is_empty() {
            conv.status = "snoozed".to_string();
            activities.push(format!("{} 将会话延后至 {clean} 自动唤醒", principal.username));
        }
    }
    if let Some(mark_read) = req.mark_read {
        if mark_read {
            conv.unread_count = 0;
        } else if conv.unread_count == 0 {
            conv.unread_count = 1;
        }
    }
    if let Some(rating) = req.csat_rating {
        if !(1..=5).contains(&rating) {
            return Err(AppError::bad_request("满意度评分范围须为 1–5"));
        }
        conv.csat_rating = Some(rating);
        activities.push(format!("记录客户满意度评分：{rating} / 5 星"));
    }
    if let Some(fb) = req.csat_feedback {
        conv.csat_feedback = fb.trim().chars().take(400).collect();
    }

    conv.updated_at = now.clone();
    state.storage.upsert_omni_conversation(&conv)?;
    for act in activities {
        let _ = state.storage.append_omni_message(&OmniMessage {
            id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: conv.id.clone(),
            inbox_id: inbox.id.clone(),
            message_type: "activity".to_string(),
            sender_type: "system".to_string(),
            sender_name: "系统".to_string(),
            content: act,
            attachments: Vec::new(),
            external_msg_id: String::new(),
            delivery_status: "local".to_string(),
            error_message: String::new(),
            created_at: now.clone(),
        });
    }
    let _ = state.sse_tx.send(SseEvent::OmniUpdated {
        inbox_id: inbox.id.clone(),
        conversation_id: conv.id.clone(),
        inbox_tags: inbox.tags.clone(),
    });
    Ok(Json(json!({ "ok": true, "conversation": conv })))
}

/// 删除单条全渠道会话及其消息记录（仅管理员/运营可用，常用于清理垃圾/沙盒测试会话）。
pub async fn delete_omni_conversation_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    require_operator_or_admin(&principal)?;
    let Some(conv) = state.storage.get_omni_conversation(&id)? else {
        return Err(AppError::not_found("全渠道会话不存在"));
    };
    let Some(inbox) = state.storage.get_omni_inbox(&conv.inbox_id)? else {
        return Err(AppError::not_found("所属渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权删除该全渠道会话"));
    }
    state.storage.delete_omni_conversation(&conv.id)?;
    state.tasks.append_audit_log(
        "-",
        "删除全渠道会话",
        "成功",
        &format!("{} · {} ({})", inbox.name, conv.source_id, conv.id),
        &principal.username,
    );
    let _ = state.sse_tx.send(SseEvent::OmniUpdated {
        inbox_id: inbox.id.clone(),
        conversation_id: conv.id.clone(),
        inbox_tags: inbox.tags.clone(),
    });
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct BatchUpdateOmniConversationsReq {
    pub ids: Vec<String>,
    /// `"resolve"` | `"reopen"` | `"pending"` | `"mark_read"` | `"mark_unread"` | `"assign"` | `"add_label"` | `"set_priority"` | `"delete"`
    pub action: String,
    #[serde(default)]
    pub value: String,
}

/// 批量处置多条全渠道客服会话（支持一键解决/重开/等待/标为已读或未读/指派坐席/加标签/调优先级/批量删除，遵守标签范围权限隔离）。
pub async fn batch_update_omni_conversations_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchUpdateOmniConversationsReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    if req.ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个全渠道会话"));
    }
    if req.ids.len() > 200 {
        return Err(AppError::bad_request("单次批量处置最多支持 200 个会话"));
    }
    let action = req.action.trim().to_ascii_lowercase();
    if !matches!(
        action.as_str(),
        "resolve"
            | "reopen"
            | "pending"
            | "mark_read"
            | "mark_unread"
            | "assign"
            | "add_label"
            | "set_priority"
            | "delete"
    ) {
        return Err(AppError::bad_request(
            "不支持的批量处置动作（可选：resolve/reopen/pending/mark_read/mark_unread/assign/add_label/set_priority/delete）",
        ));
    }
    if action == "delete" {
        require_operator_or_admin(&principal)?;
    }
    if action == "set_priority" {
        let p = req.value.trim().to_ascii_lowercase();
        if !matches!(p.as_str(), "none" | "low" | "medium" | "high" | "urgent") {
            return Err(AppError::bad_request(
                "优先级须为 none / low / medium / high / urgent",
            ));
        }
    }
    if action == "add_label" && req.value.trim().trim_start_matches('#').trim().is_empty() {
        return Err(AppError::bad_request("请填写要批量添加的标签名"));
    }

    let inboxes: HashMap<String, OmniInbox> = state
        .storage
        .list_omni_inboxes()?
        .into_iter()
        .map(|i| (i.id.clone(), i))
        .collect();
    let now = now_str();
    let mut seen = HashSet::new();
    let mut updated = 0usize;
    let mut skipped = 0usize;

    for raw_id in &req.ids {
        let cid = raw_id.trim();
        if cid.is_empty() || !seen.insert(cid.to_string()) {
            continue;
        }
        let Some(mut conv) = state.storage.get_omni_conversation(cid)? else {
            skipped += 1;
            continue;
        };
        let Some(inbox) = inboxes.get(&conv.inbox_id) else {
            skipped += 1;
            continue;
        };
        if !inbox_visible_to_principal(&principal, inbox) {
            skipped += 1;
            continue;
        }

        if action == "delete" {
            if state.storage.delete_omni_conversation(&conv.id)? {
                let _ = state.sse_tx.send(SseEvent::OmniUpdated {
                    inbox_id: inbox.id.clone(),
                    conversation_id: conv.id.clone(),
                    inbox_tags: inbox.tags.clone(),
                });
                updated += 1;
            }
            continue;
        }

        let mut act_msg: Option<String> = None;
        let mut changed = false;
        match action.as_str() {
            "resolve" => {
                if conv.status != "resolved" || conv.unread_count > 0 {
                    conv.status = "resolved".to_string();
                    conv.snooze_until.clear();
                    conv.unread_count = 0;
                    act_msg = Some(format!("{} 批量将状态修改为「resolved」", principal.username));
                    changed = true;
                }
            }
            "reopen" => {
                if conv.status != "open" {
                    conv.status = "open".to_string();
                    conv.snooze_until.clear();
                    act_msg = Some(format!("{} 批量重新打开会话", principal.username));
                    changed = true;
                }
            }
            "pending" => {
                if conv.status != "pending" {
                    conv.status = "pending".to_string();
                    conv.snooze_until.clear();
                    act_msg = Some(format!("{} 批量将状态修改为「pending」", principal.username));
                    changed = true;
                }
            }
            "mark_read" => {
                if conv.unread_count > 0 {
                    conv.unread_count = 0;
                    changed = true;
                }
            }
            "mark_unread" => {
                if conv.unread_count == 0 {
                    conv.unread_count = 1;
                    changed = true;
                }
            }
            "assign" => {
                let clean: String = req
                    .value
                    .trim()
                    .trim_start_matches('@')
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect::<String>()
                    .trim()
                    .to_string();
                if conv.assignee != clean {
                    conv.assignee = clean.clone();
                    act_msg = Some(if clean.is_empty() {
                        format!("{} 批量释放了会话归属", principal.username)
                    } else {
                        format!("{} 批量将会话指派给 @{clean}", principal.username)
                    });
                    changed = true;
                }
            }
            "add_label" => {
                let clean: String = req
                    .value
                    .trim()
                    .trim_start_matches('#')
                    .trim()
                    .chars()
                    .take(32)
                    .collect();
                if !clean.is_empty()
                    && !conv
                        .labels
                        .iter()
                        .any(|x| x.eq_ignore_ascii_case(&clean))
                {
                    conv.labels.push(clean.clone());
                    act_msg = Some(format!("{} 批量添加标签 #{clean}", principal.username));
                    changed = true;
                }
            }
            "set_priority" => {
                let norm = req.value.trim().to_ascii_lowercase();
                if conv.priority != norm {
                    conv.priority = norm.clone();
                    act_msg = Some(format!("{} 批量将优先级设为「{norm}」", principal.username));
                    changed = true;
                }
            }
            _ => {}
        }

        if changed {
            conv.updated_at = now.clone();
            state.storage.upsert_omni_conversation(&conv)?;
            if let Some(act) = act_msg {
                let _ = state.storage.append_omni_message(&OmniMessage {
                    id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
                    conversation_id: conv.id.clone(),
                    inbox_id: inbox.id.clone(),
                    message_type: "activity".to_string(),
                    sender_type: "system".to_string(),
                    sender_name: "系统".to_string(),
                    content: act,
                    attachments: Vec::new(),
                    external_msg_id: String::new(),
                    delivery_status: "local".to_string(),
                    error_message: String::new(),
                    created_at: now.clone(),
                });
            }
            let _ = state.sse_tx.send(SseEvent::OmniUpdated {
                inbox_id: inbox.id.clone(),
                conversation_id: conv.id.clone(),
                inbox_tags: inbox.tags.clone(),
            });
            updated += 1;
        }
    }

    if updated > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量处置全渠道会话",
            "成功",
            &format!("动作={action} · 生效 {updated} 条 / 跳过 {skipped} 条"),
            &principal.username,
        );
    }

    Ok(Json(json!({
        "ok": true,
        "updated": updated,
        "skipped": skipped,
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct OmniAiSummarizeReq {
    #[serde(default)]
    pub save_as_note: bool,
}

/// 借助全局 OpenAI 兼容模型对全渠道会话做一键中文摘要、意向评级、标签建议与下一步行动建议（可选写入内部私密备注）。
pub async fn omni_ai_summarize_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<OmniAiSummarizeReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let Some(conv) = state.storage.get_omni_conversation(&id)? else {
        return Err(AppError::not_found("全渠道会话不存在"));
    };
    let Some(inbox) = state.storage.get_omni_inbox(&conv.inbox_id)? else {
        return Err(AppError::not_found("所属渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权操作该全渠道会话"));
    }
    let settings = state.storage.get_settings()?;
    let msgs = state
        .storage
        .list_omni_messages_for_conversation(&conv.id, 30)?;
    let turns: Vec<(bool, String)> = msgs
        .into_iter()
        .filter(|m| matches!(m.message_type.as_str(), "incoming" | "outgoing"))
        .map(|m| (m.message_type == "outgoing", m.content))
        .collect();
    if turns.is_empty() {
        return Err(AppError::bad_request("当前全渠道会话暂无客户/坐席对话记录可供 AI 总结"));
    }
    let customer_name = state
        .storage
        .get_omni_contact(&conv.contact_id)?
        .map(|c| c.name)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| conv.source_id.clone());

    let result = summarize_inbox_conversation(&settings, &customer_name, &turns).await?;
    let mut note_saved = false;
    if req.save_as_note {
        let intent_zh = match result.intent_level.as_str() {
            "high" => "高意向",
            "low" => "低意向",
            _ => "中等意向",
        };
        let tags_str = if result.suggested_tags.is_empty() {
            String::new()
        } else {
            format!("\n建议标签：{}", result.suggested_tags.join("、"))
        };
        let next_str = if result.next_action.trim().is_empty() {
            String::new()
        } else {
            format!("\n下一步建议：{}", result.next_action.trim())
        };
        let note_body = format!(
            "【AI 会话洞察 · {intent_zh}】\n{}{tags_str}{next_str}",
            result.summary.trim()
        );
        let _ = state.storage.append_omni_message(&OmniMessage {
            id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: conv.id.clone(),
            inbox_id: inbox.id.clone(),
            message_type: "private_note".to_string(),
            sender_type: "agent".to_string(),
            sender_name: format!("{} (AI摘要)", principal.username),
            content: note_body,
            attachments: Vec::new(),
            external_msg_id: String::new(),
            delivery_status: "local".to_string(),
            error_message: String::new(),
            created_at: now_str(),
        });
        let _ = state.sse_tx.send(SseEvent::OmniUpdated {
            inbox_id: inbox.id.clone(),
            conversation_id: conv.id.clone(),
            inbox_tags: inbox.tags.clone(),
        });
        note_saved = true;
    }

    Ok(Json(json!({
        "ok": true,
        "summary": result.summary,
        "intent_level": result.intent_level,
        "suggested_status": result.suggested_status,
        "suggested_tags": result.suggested_tags,
        "next_action": result.next_action,
        "model": result.model,
        "note_saved": note_saved,
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct OmniAiDraftReq {
    #[serde(default)]
    pub hint: String,
}

/// 复用 Asp AI 引擎与企业知识库为当前全渠道会话一键生成专业回复草稿。
pub async fn omni_ai_draft_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<OmniAiDraftReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let Some(conv) = state.storage.get_omni_conversation(&id)? else {
        return Err(AppError::not_found("全渠道会话不存在"));
    };
    let Some(inbox) = state.storage.get_omni_inbox(&conv.inbox_id)? else {
        return Err(AppError::not_found("所属渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权操作该全渠道会话"));
    }
    let settings = state.storage.get_settings()?;
    let msgs = state
        .storage
        .list_omni_messages_for_conversation(&conv.id, 14)?;
    let latest_incoming = msgs
        .iter()
        .rev()
        .find(|m| m.message_type == "incoming")
        .map(|m| m.content.clone())
        .unwrap_or_default();
    if latest_incoming.trim().is_empty() && req.hint.trim().is_empty() {
        return Err(AppError::bad_request("当前会话暂无客户来信内容可供 AI 拟稿"));
    }
    let kb_all = state.storage.list_kb_entries().unwrap_or_default();
    let kb_hits = select_relevant_kb_entries_for_categories(
        &kb_all,
        &latest_incoming,
        &inbox.kb_categories,
        5,
    );
    let kb_ctx = format_kb_context(&kb_hits);
    let history: Vec<(bool, String)> = msgs
        .iter()
        .filter(|m| matches!(m.message_type.as_str(), "incoming" | "outgoing"))
        .map(|m| (m.message_type == "outgoing", m.content.clone()))
        .collect();
    let prompt = if req.hint.trim().is_empty() {
        inbox.ai_prompt.clone()
    } else {
        format!("{}\n坐席补充意图：{}", inbox.ai_prompt, req.hint.trim())
    };
    let contact_name = state
        .storage
        .get_omni_contact(&conv.contact_id)?
        .map(|c| c.name)
        .unwrap_or_else(|| conv.source_id.clone());
    let draft = generate_ai_auto_reply(
        &settings,
        &prompt,
        &kb_ctx,
        &history,
        &contact_name,
        &latest_incoming,
    )
    .await?;
    Ok(Json(json!({
        "ok": true,
        "draft": draft,
        "kb_matched": kb_hits.len(),
    })))
}

#[derive(Debug, Deserialize)]
pub struct OmniTranslateReq {
    pub text: String,
    #[serde(default)]
    pub target_lang: String,
}

pub async fn omni_translate_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<OmniTranslateReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let Some(conv) = state.storage.get_omni_conversation(&id)? else {
        return Err(AppError::not_found("全渠道会话不存在"));
    };
    let Some(inbox) = state.storage.get_omni_inbox(&conv.inbox_id)? else {
        return Err(AppError::not_found("所属渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权操作该全渠道会话"));
    }
    let settings = state.storage.get_settings()?;
    let target = if req.target_lang.trim().is_empty() {
        "zh-CN"
    } else {
        req.target_lang.trim()
    };
    let translated = translate_text_with_settings(&settings, req.text.trim(), target).await?;
    Ok(Json(json!({ "ok": true, "translated": translated })))
}

// ======================== 跨渠道联系人管理与合并 ========================

#[derive(Debug, Deserialize, Default)]
pub struct ListOmniContactsQuery {
    #[serde(default)]
    pub search: String,
    #[serde(default)]
    pub crm_status: String,
}

fn filter_visible_omni_contacts(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    q: &ListOmniContactsQuery,
) -> AppResult<Vec<(OmniContact, Vec<OmniContactInbox>, Option<String>)>> {
    let all_inboxes = storage.list_omni_inboxes()?;
    let visible_ids: HashSet<String> = all_inboxes
        .into_iter()
        .filter(|i| inbox_visible_to_principal(principal, i))
        .map(|i| i.id)
        .collect();
    let all_cibs = storage.list_omni_contact_inboxes()?;
    let mut by_contact: HashMap<String, Vec<OmniContactInbox>> = HashMap::new();
    for ci in all_cibs {
        if visible_ids.contains(&ci.inbox_id) {
            by_contact.entry(ci.contact_id.clone()).or_default().push(ci);
        }
    }
    let mut latest_conv_by_contact: HashMap<String, (String, String)> = HashMap::new();
    for conv in storage.list_omni_conversations().unwrap_or_default() {
        if !visible_ids.contains(&conv.inbox_id) {
            continue;
        }
        let replace = latest_conv_by_contact
            .get(&conv.contact_id)
            .is_none_or(|(ts, _)| conv.last_message_at > *ts);
        if replace {
            latest_conv_by_contact.insert(
                conv.contact_id.clone(),
                (conv.last_message_at.clone(), conv.id.clone()),
            );
        }
    }
    let search = q.search.trim().to_ascii_lowercase();
    let want_crm = q.crm_status.trim().to_ascii_lowercase();
    let contacts = storage.list_omni_contacts()?;
    let mut out = Vec::new();
    for c in contacts {
        let bindings = by_contact.remove(&c.id).unwrap_or_default();
        if principal.is_account_scoped() && bindings.is_empty() {
            continue;
        }
        if !want_crm.is_empty()
            && want_crm != "all"
            && !c.crm_status.eq_ignore_ascii_case(&want_crm)
        {
            continue;
        }
        if !search.is_empty() {
            let hay = format!(
                "{} {} {} {} {} {}",
                c.name,
                c.email,
                c.phone,
                c.company,
                c.tags.join(" "),
                bindings
                    .iter()
                    .map(|b| b.source_id.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            )
            .to_ascii_lowercase();
            if !hay.contains(&search) {
                continue;
            }
        }
        let latest_conv_id = latest_conv_by_contact.get(&c.id).map(|(_, id)| id.clone());
        out.push((c, bindings, latest_conv_id));
    }
    Ok(out)
}

pub async fn list_omni_contacts_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<ListOmniContactsQuery>,
) -> AppResult<Json<Value>> {
    let rows = filter_visible_omni_contacts(&state.storage, &principal, &q)?;
    let out: Vec<Value> = rows
        .into_iter()
        .map(|(c, bindings, latest_conv_id)| {
            json!({
                "contact": c,
                "contact_inboxes": bindings,
                "latest_conversation_id": latest_conv_id,
            })
        })
        .collect();
    Ok(Json(json!({ "contacts": out })))
}

/// 导出全渠道统一客户名录为公式注入安全的 UTF-8 BOM CSV（遵守多租户标签范围隔离）。
pub async fn export_omni_contacts_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<ListOmniContactsQuery>,
) -> AppResult<Response> {
    let rows = filter_visible_omni_contacts(&state.storage, &principal, &q)?;
    let mut csv = String::from(
        "\u{feff}name,crm_status,phone,email,company,tags,channels,note,created_at,updated_at\n",
    );
    for (c, bindings, _) in rows {
        let channels_str = bindings
            .iter()
            .map(|b| format!("{}:{}", b.channel_type.as_str(), b.source_id))
            .collect::<Vec<_>>()
            .join(" | ");
        let tags_str = c.tags.join(", ");
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{}\n",
            crate::api::direct::csv_escape_cell(&c.name),
            crate::api::direct::csv_escape_cell(&c.crm_status),
            crate::api::direct::csv_escape_cell(&c.phone),
            crate::api::direct::csv_escape_cell(&c.email),
            crate::api::direct::csv_escape_cell(&c.company),
            crate::api::direct::csv_escape_cell(&tags_str),
            crate::api::direct::csv_escape_cell(&channels_str),
            crate::api::direct::csv_escape_cell(&c.note),
            crate::api::direct::csv_escape_cell(&c.created_at),
            crate::api::direct::csv_escape_cell(&c.updated_at),
        ));
    }
    let today = Local::now().format("%Y-%m-%d");
    let filename = format!("asp-omni-contacts-{today}.csv");
    let mut resp = csv.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
    }
    Ok(resp)
}

#[derive(Debug, Deserialize)]
pub struct UpdateOmniContactReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub phone: Option<String>,
    #[serde(default)]
    pub company: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub crm_status: Option<String>,
    #[serde(default)]
    pub custom_attributes: Option<HashMap<String, String>>,
}

pub async fn update_omni_contact_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UpdateOmniContactReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let Some(mut contact) = state.storage.get_omni_contact(&id)? else {
        return Err(AppError::not_found("全渠道联系人不存在"));
    };
    if principal.is_account_scoped() {
        let visible_ids: HashSet<String> = state
            .storage
            .list_omni_inboxes()?
            .into_iter()
            .filter(|i| inbox_visible_to_principal(&principal, i))
            .map(|i| i.id)
            .collect();
        let has_visible_binding = state
            .storage
            .list_omni_contact_inboxes()?
            .into_iter()
            .any(|ci| ci.contact_id == contact.id && visible_ids.contains(&ci.inbox_id));
        if !has_visible_binding {
            return Err(AppError::forbidden("无权修改未授权标签范围外的全渠道联系人"));
        }
    }
    if let Some(v) = req.name {
        contact.name = v.trim().chars().take(80).collect();
    }
    if let Some(v) = req.email {
        contact.email = v.trim().chars().take(120).collect();
    }
    if let Some(v) = req.phone {
        contact.phone = v.trim().chars().take(32).collect();
    }
    if let Some(v) = req.company {
        contact.company = v.trim().chars().take(80).collect();
    }
    if let Some(v) = req.tags {
        contact.tags = normalize_tags(&v);
    }
    if let Some(v) = req.note {
        contact.note = v.trim().chars().take(2000).collect();
    }
    if let Some(v) = req.crm_status {
        let st = match v.trim() {
            "new" | "contacted" | "replied" | "converted" | "ignored" => v.trim().to_string(),
            other => return Err(AppError::bad_request(format!("无效 CRM 阶段: {other}"))),
        };
        contact.crm_status = st;
    }
    if let Some(attrs) = req.custom_attributes {
        let mut cleaned = HashMap::new();
        for (k, v) in attrs.into_iter().take(30) {
            let ck: String = k.trim().chars().take(48).collect();
            let cv: String = v.trim().chars().take(240).collect();
            if !ck.is_empty() && !cv.is_empty() {
                cleaned.insert(ck, cv);
            }
        }
        contact.custom_attributes = cleaned;
    }
    contact.updated_at = now_str();
    state.storage.upsert_omni_contact(&contact)?;
    Ok(Json(json!({ "ok": true, "contact": contact })))
}

/// 删除全渠道统一联系人并级联清理其身份映射、历史会话与聊天记录（仅管理员/运营可用）。
pub async fn delete_omni_contact_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    require_operator_or_admin(&principal)?;
    let Some(contact) = state.storage.get_omni_contact(&id)? else {
        return Err(AppError::not_found("联系人不存在"));
    };
    if principal.is_account_scoped() {
        let visible_inbox_ids: HashSet<String> = state
            .storage
            .list_omni_inboxes()?
            .into_iter()
            .filter(|i| inbox_visible_to_principal(&principal, i))
            .map(|i| i.id)
            .collect();
        let belongs_to_visible = state
            .storage
            .list_omni_contact_inboxes()?
            .into_iter()
            .any(|ci| ci.contact_id == contact.id && visible_inbox_ids.contains(&ci.inbox_id));
        if !belongs_to_visible {
            return Err(AppError::forbidden("无权删除未授权标签范围外的联系人"));
        }
    }
    state.storage.delete_omni_contact(&contact.id)?;
    state.tasks.append_audit_log(
        "-",
        "删除全渠道联系人",
        "成功",
        &format!("{} ({})", contact.name, contact.id),
        &principal.username,
    );
    let _ = state.sse_tx.send(SseEvent::OmniUpdated {
        inbox_id: String::new(),
        conversation_id: String::new(),
        inbox_tags: Vec::new(),
    });
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct MergeOmniContactsReq {
    pub base_id: String,
    pub mergee_id: String,
}

pub async fn merge_omni_contacts_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<MergeOmniContactsReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    if principal.is_account_scoped() {
        let visible_inbox_ids: HashSet<String> = state
            .storage
            .list_omni_inboxes()?
            .into_iter()
            .filter(|i| inbox_visible_to_principal(&principal, i))
            .map(|i| i.id)
            .collect();
        let all_ci = state.storage.list_omni_contact_inboxes()?;
        let allowed_cids: HashSet<String> = all_ci
            .into_iter()
            .filter(|ci| visible_inbox_ids.contains(&ci.inbox_id))
            .map(|ci| ci.contact_id)
            .collect();
        if !allowed_cids.contains(req.base_id.trim()) || !allowed_cids.contains(req.mergee_id.trim())
        {
            return Err(AppError::forbidden("无权合并未授权标签范围外的联系人"));
        }
    }
    let merged = state
        .storage
        .merge_omni_contacts(&req.base_id, &req.mergee_id)?;
    state.tasks.append_audit_log(
        "-",
        "合并跨渠道联系人",
        "成功",
        &format!("{} ← {}", req.base_id, req.mergee_id),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "contact": merged })))
}

// ======================== Chatwoot 一键多动作客服宏（Macros） ========================

pub async fn list_omni_macros_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<Value>> {
    let all = state.storage.list_omni_macros()?;
    let visible: Vec<OmniMacro> = all
        .into_iter()
        .filter(|m| m.visibility != "personal" || m.created_by == principal.username)
        .collect();
    Ok(Json(json!({ "macros": visible })))
}

#[derive(Debug, Deserialize)]
pub struct SaveOmniMacroReq {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub visibility: String,
    pub actions: Vec<OmniMacroAction>,
}

pub async fn save_omni_macro_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveOmniMacroReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let name: String = req.name.trim().chars().take(64).collect();
    if name.is_empty() {
        return Err(AppError::bad_request("客服宏名称不能为空"));
    }
    if req.actions.is_empty() || req.actions.len() > 12 {
        return Err(AppError::bad_request("客服宏至少包含 1 个动作且不超过 12 个"));
    }
    let vis = if req.visibility.trim() == "personal" {
        "personal"
    } else {
        if principal.role == "support" {
            "personal"
        } else {
            "global"
        }
    };
    let now = now_str();
    let id = if req.id.trim().is_empty() {
        format!("omac_{}", &uuid::Uuid::new_v4().simple().to_string()[..10])
    } else {
        let req_id = req.id.trim().to_string();
        let existing_all = state.storage.list_omni_macros()?;
        if let Some(prev) = existing_all.iter().find(|x| x.id == req_id) {
            if prev.visibility == "global" && !matches!(principal.role.as_str(), "admin" | "operator")
            {
                return Err(AppError::forbidden("仅管理员或运营可修改全局客服宏"));
            }
            if prev.visibility == "personal"
                && prev.created_by != principal.username
                && principal.role != "admin"
            {
                return Err(AppError::forbidden("无权覆盖他人的个人客服宏"));
            }
        }
        req_id
    };
    let item = OmniMacro {
        id,
        name,
        description: req.description.trim().chars().take(240).collect(),
        visibility: vis.to_string(),
        created_by: principal.username.clone(),
        actions: req.actions,
        created_at: now.clone(),
        updated_at: now,
    };
    state.storage.upsert_omni_macro(&item)?;
    Ok(Json(json!({ "ok": true, "macro": item })))
}

pub async fn delete_omni_macro_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let all = state.storage.list_omni_macros()?;
    if let Some(m) = all.iter().find(|x| x.id == id.trim()) {
        if m.visibility == "global" && !matches!(principal.role.as_str(), "admin" | "operator") {
            return Err(AppError::forbidden("仅管理员或运营可删除全局客服宏"));
        }
        if m.visibility == "personal"
            && m.created_by != principal.username
            && principal.role != "admin"
        {
            return Err(AppError::forbidden("无权删除他人的个人客服宏"));
        }
    }
    state.storage.delete_omni_macro(&id)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct RunOmniMacroReq {
    pub macro_id: String,
}

/// 在当前会话一键执行 Chatwoot 风格多动作客服宏（发话术 + 写私密备注 + 打标 + 改状态/优先级/派单/延后/CRM 推进）。
pub async fn run_omni_macro_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(conv_id): Path<String>,
    Json(req): Json<RunOmniMacroReq>,
) -> AppResult<Json<Value>> {
    require_agent_write(&principal)?;
    let Some(mut conv) = state.storage.get_omni_conversation(&conv_id)? else {
        return Err(AppError::not_found("全渠道会话不存在"));
    };
    let Some(inbox) = state.storage.get_omni_inbox(&conv.inbox_id)? else {
        return Err(AppError::not_found("所属渠道收件箱不存在"));
    };
    if !inbox_visible_to_principal(&principal, &inbox) {
        return Err(AppError::forbidden("无权操作该全渠道会话"));
    }
    let Some(mac) = state
        .storage
        .list_omni_macros()?
        .into_iter()
        .find(|m| m.id == req.macro_id.trim())
    else {
        return Err(AppError::not_found("指定的客服宏不存在"));
    };
    if mac.visibility == "personal"
        && mac.created_by != principal.username
        && principal.role != "admin"
    {
        return Err(AppError::forbidden("无权执行他人的个人客服宏"));
    }

    let settings = state.storage.get_settings().unwrap_or_default();
    let mut contact = state.storage.get_omni_contact(&conv.contact_id)?;
    let now = now_str();
    let mut executed = Vec::new();

    for act in &mac.actions {
        let val = act.value.trim();
        match act.kind.as_str() {
            "send_message" if !val.is_empty() => {
                let rendered = render_omni_message_template(
                    val,
                    contact.as_ref(),
                    &inbox,
                    &principal.username,
                );
                let (st, eid, err) = match dispatch_outbound_message(
                    &settings,
                    &inbox,
                    &conv.source_id,
                    &rendered,
                    &[],
                    &conv,
                    contact.as_ref(),
                )
                .await
                {
                    Ok((s, e)) => (s, e, String::new()),
                    Err(e) => ("failed".to_string(), String::new(), e),
                };
                let _ = state.storage.append_omni_message(&OmniMessage {
                    id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
                    conversation_id: conv.id.clone(),
                    inbox_id: inbox.id.clone(),
                    message_type: "outgoing".to_string(),
                    sender_type: "agent".to_string(),
                    sender_name: principal.username.clone(),
                    content: rendered.clone(),
                    attachments: Vec::new(),
                    external_msg_id: eid,
                    delivery_status: st.clone(),
                    error_message: err.clone(),
                    created_at: now.clone(),
                });
                if conv.first_reply_at.trim().is_empty() {
                    conv.first_reply_at = now.clone();
                }
                conv.unread_count = 0;
                conv.last_message_at = now.clone();
                conv.last_message_preview = rendered.chars().take(120).collect();
                state.storage.bump_omni_inbox_stats(
                    &inbox.id,
                    0,
                    if st == "failed" { 0 } else { 1 },
                    None,
                    if err.is_empty() {
                        None
                    } else {
                        Some(err.as_str())
                    },
                );
                state.tasks.append_audit_log(
                    "-",
                    "全渠道回复",
                    if st == "failed" { "失败" } else { "成功" },
                    &format!(
                        "宏「{}」· {} · {}",
                        mac.name,
                        inbox.name,
                        contact
                            .as_ref()
                            .map(|c| c.name.as_str())
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(&conv.source_id),
                    ),
                    &principal.username,
                );
                executed.push("发送回复");
            }
            "add_private_note" if !val.is_empty() => {
                let rendered = render_omni_message_template(
                    val,
                    contact.as_ref(),
                    &inbox,
                    &principal.username,
                );
                let _ = state.storage.append_omni_message(&OmniMessage {
                    id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
                    conversation_id: conv.id.clone(),
                    inbox_id: inbox.id.clone(),
                    message_type: "private_note".to_string(),
                    sender_type: "agent".to_string(),
                    sender_name: principal.username.clone(),
                    content: rendered,
                    attachments: Vec::new(),
                    external_msg_id: String::new(),
                    delivery_status: "local".to_string(),
                    error_message: String::new(),
                    created_at: now.clone(),
                });
                executed.push("添加内部备注");
            }
            "add_label" if !val.is_empty() => {
                let clean = val.trim_start_matches('#').to_string();
                if !conv.labels.iter().any(|x| x.eq_ignore_ascii_case(&clean)) {
                    conv.labels.push(clean);
                }
                executed.push("添加标签");
            }
            "remove_label" if !val.is_empty() => {
                let clean = val.trim_start_matches('#');
                conv.labels.retain(|x| !x.eq_ignore_ascii_case(clean));
                executed.push("移除标签");
            }
            "set_status"
                if matches!(val, "open" | "pending" | "snoozed" | "resolved") =>
            {
                conv.status = val.to_string();
                if val == "resolved" {
                    conv.unread_count = 0;
                    conv.snooze_until.clear();
                }
                executed.push("更新状态");
            }
            "set_priority"
                if matches!(val, "none" | "low" | "medium" | "high" | "urgent") =>
            {
                conv.priority = val.to_string();
                executed.push("更新优先级");
            }
            "assign_agent" => {
                let target = if val.eq_ignore_ascii_case("self") {
                    principal.username.clone()
                } else {
                    val.trim_start_matches('@').to_string()
                };
                conv.assignee = target;
                executed.push("指派坐席");
            }
            "snooze_mins" => {
                if let Ok(mins) = val.parse::<i64>() {
                    let wake = (Local::now() + ChronoDuration::minutes(mins.clamp(5, 43_200)))
                        .format("%Y-%m-%d %H:%M")
                        .to_string();
                    conv.status = "snoozed".to_string();
                    conv.snooze_until = wake;
                    executed.push("设置延后唤醒");
                }
            }
            "set_crm_status"
                if matches!(val, "new" | "contacted" | "replied" | "converted" | "ignored") =>
            {
                if let Some(ref mut c) = contact {
                    c.crm_status = val.to_string();
                    c.updated_at = now.clone();
                    let _ = state.storage.upsert_omni_contact(c);
                    executed.push("更新CRM阶段");
                }
            }
            _ => {}
        }
    }

    conv.updated_at = now.clone();
    state.storage.upsert_omni_conversation(&conv)?;
    let _ = state.storage.append_omni_message(&OmniMessage {
        id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
        conversation_id: conv.id.clone(),
        inbox_id: inbox.id.clone(),
        message_type: "activity".to_string(),
        sender_type: "system".to_string(),
        sender_name: "系统".to_string(),
        content: format!(
            "{} 执行了快捷宏「{}」（{}）",
            principal.username,
            mac.name,
            executed.join("、")
        ),
        attachments: Vec::new(),
        external_msg_id: String::new(),
        delivery_status: "local".to_string(),
        error_message: String::new(),
        created_at: now,
    });
    let _ = state.sse_tx.send(SseEvent::OmniUpdated {
        inbox_id: inbox.id.clone(),
        conversation_id: conv.id.clone(),
        inbox_tags: inbox.tags.clone(),
    });
    Ok(Json(json!({
        "ok": true,
        "conversation": conv,
        "executed_steps": executed.len(),
    })))
}

/// 全渠道客服效能分析接口（`GET /api/omni/analytics`）：按当前角色可见渠道范围聚合首次响应时长（FRT）、结单解决率、CSAT、分渠道产出与坐席工作量排行。
pub async fn omni_analytics_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<Value>> {
    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let out = tokio::task::spawn_blocking(move || -> AppResult<Value> {
        let vis_inboxes: Vec<OmniInbox> = storage
            .list_omni_inboxes()?
            .into_iter()
            .filter(|i| inbox_visible_to_principal(&principal_b, i))
            .collect();
        let inbox_map: HashMap<String, &OmniInbox> =
            vis_inboxes.iter().map(|i| (i.id.clone(), i)).collect();
        let vis_convs: Vec<OmniConversation> = storage
            .list_omni_conversations()?
            .into_iter()
            .filter(|c| inbox_map.contains_key(&c.inbox_id))
            .collect();

        let total_received: u64 = vis_inboxes.iter().map(|i| i.total_received).sum();
        let total_sent: u64 = vis_inboxes.iter().map(|i| i.total_sent).sum();

        let mut open_convs = 0usize;
        let mut pending_convs = 0usize;
        let mut snoozed_convs = 0usize;
        let mut resolved_convs = 0usize;
        let mut unassigned_open = 0usize;
        let mut total_unread = 0u64;
        let mut frt_sum_secs = 0i64;
        let mut frt_cnt = 0usize;
        let mut csat_sum = 0u64;
        let mut csat_cnt = 0usize;

        #[derive(Default)]
        struct ChAcc {
            inboxes: usize,
            conversations: usize,
            open: usize,
            resolved: usize,
            unread: u64,
            frt_sum: i64,
            frt_cnt: usize,
            csat_sum: u64,
            csat_cnt: usize,
        }
        #[derive(Default)]
        struct AgentAcc {
            open: usize,
            resolved: usize,
            unread: u64,
            frt_sum: i64,
            frt_cnt: usize,
            csat_sum: u64,
            csat_cnt: usize,
        }

        let mut by_channel: HashMap<OmniChannelType, ChAcc> = HashMap::new();
        for ib in &vis_inboxes {
            by_channel.entry(ib.channel_type).or_default().inboxes += 1;
        }
        let mut by_agent: HashMap<String, AgentAcc> = HashMap::new();

        for c in &vis_convs {
            total_unread = total_unread.saturating_add(u64::from(c.unread_count));
            let ch_acc = by_channel.entry(c.channel_type).or_default();
            ch_acc.conversations += 1;
            ch_acc.unread = ch_acc.unread.saturating_add(u64::from(c.unread_count));

            let agent_name = c.assignee.trim();
            match c.status.as_str() {
                "resolved" => {
                    resolved_convs += 1;
                    ch_acc.resolved += 1;
                    if !agent_name.is_empty() {
                        by_agent.entry(agent_name.to_string()).or_default().resolved += 1;
                    }
                }
                "pending" => {
                    pending_convs += 1;
                    ch_acc.open += 1;
                    if !agent_name.is_empty() {
                        let a = by_agent.entry(agent_name.to_string()).or_default();
                        a.open += 1;
                        a.unread = a.unread.saturating_add(u64::from(c.unread_count));
                    }
                }
                "snoozed" => {
                    snoozed_convs += 1;
                    ch_acc.open += 1;
                    if !agent_name.is_empty() {
                        let a = by_agent.entry(agent_name.to_string()).or_default();
                        a.open += 1;
                        a.unread = a.unread.saturating_add(u64::from(c.unread_count));
                    }
                }
                _ => {
                    open_convs += 1;
                    ch_acc.open += 1;
                    if agent_name.is_empty() {
                        unassigned_open += 1;
                    } else {
                        let a = by_agent.entry(agent_name.to_string()).or_default();
                        a.open += 1;
                        a.unread = a.unread.saturating_add(u64::from(c.unread_count));
                    }
                }
            }

            if !c.first_reply_at.trim().is_empty() && !c.created_at.trim().is_empty() {
                if let (Some(dt_start), Some(dt_reply)) = (
                    crate::scheduler::parse_follow_up_at(&c.created_at),
                    crate::scheduler::parse_follow_up_at(&c.first_reply_at),
                ) {
                    let secs = (dt_reply - dt_start).num_seconds();
                    if (0..=30 * 86_400).contains(&secs) {
                        frt_sum_secs += secs;
                        frt_cnt += 1;
                        ch_acc.frt_sum += secs;
                        ch_acc.frt_cnt += 1;
                        if !agent_name.is_empty() {
                            let a = by_agent.entry(agent_name.to_string()).or_default();
                            a.frt_sum += secs;
                            a.frt_cnt += 1;
                        }
                    }
                }
            }
            if let Some(r) = c.csat_rating.filter(|&v| (1..=5).contains(&v)) {
                csat_sum += u64::from(r);
                csat_cnt += 1;
                ch_acc.csat_sum += u64::from(r);
                ch_acc.csat_cnt += 1;
                if !agent_name.is_empty() {
                    let a = by_agent.entry(agent_name.to_string()).or_default();
                    a.csat_sum += u64::from(r);
                    a.csat_cnt += 1;
                }
            }
        }

        let sla_overdue_count = crate::scheduler::find_overdue_omni_conversations(
            &vis_convs,
            Local::now().naive_local(),
            30,
            &HashSet::new(),
        )
        .len();
        let total_convs = vis_convs.len();
        let resolution_rate_pct = if total_convs > 0 {
            ((resolved_convs as f64) * 1000.0 / (total_convs as f64)).round() / 10.0
        } else {
            0.0
        };
        let avg_first_reply_secs = if frt_cnt > 0 {
            Some(frt_sum_secs / (frt_cnt as i64))
        } else {
            None
        };
        let avg_csat = if csat_cnt > 0 {
            Some(((csat_sum as f64) / (csat_cnt as f64) * 10.0).round() / 10.0)
        } else {
            None
        };

        let mut channels_out: Vec<Value> = by_channel
            .into_iter()
            .map(|(ct, a)| {
                let c_csat = if a.csat_cnt > 0 {
                    Some(((a.csat_sum as f64) / (a.csat_cnt as f64) * 10.0).round() / 10.0)
                } else {
                    None
                };
                let c_frt = if a.frt_cnt > 0 {
                    Some(a.frt_sum / (a.frt_cnt as i64))
                } else {
                    None
                };
                json!({
                    "channel_type": ct,
                    "label": ct.display_name(),
                    "inboxes": a.inboxes,
                    "conversations": a.conversations,
                    "open": a.open,
                    "resolved": a.resolved,
                    "unread": a.unread,
                    "avg_csat": c_csat,
                    "avg_first_reply_secs": c_frt,
                })
            })
            .collect();
        channels_out.sort_by(|a, b| {
            b["conversations"]
                .as_u64()
                .unwrap_or(0)
                .cmp(&a["conversations"].as_u64().unwrap_or(0))
        });

        let mut agents_out: Vec<Value> = by_agent
            .into_iter()
            .map(|(name, a)| {
                let a_csat = if a.csat_cnt > 0 {
                    Some(((a.csat_sum as f64) / (a.csat_cnt as f64) * 10.0).round() / 10.0)
                } else {
                    None
                };
                let a_frt = if a.frt_cnt > 0 {
                    Some(a.frt_sum / (a.frt_cnt as i64))
                } else {
                    None
                };
                json!({
                    "agent": name,
                    "open": a.open,
                    "resolved": a.resolved,
                    "total": a.open + a.resolved,
                    "unread": a.unread,
                    "avg_csat": a_csat,
                    "avg_first_reply_secs": a_frt,
                })
            })
            .collect();
        agents_out.sort_by(|a, b| {
            b["total"]
                .as_u64()
                .unwrap_or(0)
                .cmp(&a["total"].as_u64().unwrap_or(0))
        });

        Ok(json!({
            "ok": true,
            "summary": {
                "inboxes_total": vis_inboxes.len(),
                "total_conversations": total_convs,
                "open_conversations": open_convs,
                "pending_conversations": pending_convs,
                "snoozed_conversations": snoozed_convs,
                "resolved_conversations": resolved_convs,
                "unassigned_open": unassigned_open,
                "sla_overdue_count": sla_overdue_count,
                "total_unread": total_unread,
                "resolution_rate_pct": resolution_rate_pct,
                "avg_first_reply_secs": avg_first_reply_secs,
                "avg_csat": avg_csat,
                "csat_count": csat_cnt,
                "total_received": total_received,
                "total_sent": total_sent,
            },
            "channels": channels_out,
            "agents": agents_out,
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("聚合全渠道效能指标异常: {e}")))??;
    Ok(Json(out))
}
