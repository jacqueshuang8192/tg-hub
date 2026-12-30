//! 全渠道社媒接入适配器引擎（参考 Chatwoot `Channel::*` + `IncomingMessage*Service` + `SendReplyJob` 设计）。
//!
//! 统一封装 11 种渠道的：
//! - 回调挑战验证（Meta `hub.challenge` / X `crc_token` / 企业微信 `echostr` AES-256-CBC 解密）
//! - 常量时间 Webhook 验签与标准化入站消息解析（WhatsApp / Facebook / Instagram / LINE / TikTok / X / 企业微信 / QQ 官方 Bot / QQ OneBot v11 / Web Widget / Custom API）
//! - 统一入站消息总线（建客与跨渠道归并 → 幂等入库 → 坐席自动分配 → SSE 实时广播 → 出站业务事件 Webhook → 欢迎语 / 离岗语 / AI 知识库自动客服）
//! - 真实平台 HTTP 出站发送与在线连通性自检（含企业微信与 QQ `access_token` 进程级缓存）

pub mod crypto;
pub mod widget;

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use chrono::Utc;
use serde_json::{Value, json};
use tracing::warn;

use crate::api::AppState;
use crate::error::{AppError, AppResult};
use crate::models::{
    AppSettings, OmniAttachment, OmniChannelType, OmniContact, OmniConversation, OmniInbox,
    OmniMessage, SseEvent,
};
use crate::notify::{
    build_http_client_for_url, emit_business_event_async, format_kb_context,
    generate_ai_auto_reply, select_relevant_kb_entries_for_categories,
    validate_webhook_resolved_ips, validate_webhook_url,
};
use crate::scheduler::is_within_active_window;
use crate::storage::now_str;

/// 跨渠道标准化入站消息信封。
#[derive(Debug, Clone, Default)]
pub struct ParsedInboundMessage {
    pub source_id: String,
    pub display_name: String,
    pub handle: String,
    pub phone: String,
    pub email: String,
    pub avatar_url: String,
    pub content: String,
    pub attachments: Vec<OmniAttachment>,
    pub external_msg_id: String,
    pub is_echo: bool,
}

/// 进程级第三方 OAuth Token 缓存（用于企业微信 `gettoken` 与 QQ 官方 Bot `getAppAccessToken`，避免每次回复重复换取令牌）。
fn token_cache() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
}

/// 处理 `GET /api/webhooks/channels/{inbox_id}` 平台首次绑定回调握手验证：
/// - WhatsApp / Facebook / Instagram：`hub.mode=subscribe` + `hub.verify_token` → 返回 `hub.challenge` 纯文本；
/// - X (Twitter)：`crc_token` → 返回 `{ "response_token": "sha256=<base64>" }` JSON；
/// - 企业微信：`msg_signature` + `timestamp` + `nonce` + `echostr` → 校验 SHA1 并用 `EncodingAESKey` 解密返回明文 `echostr`。
pub fn handle_webhook_get_challenge(
    inbox: &OmniInbox,
    query: &HashMap<String, String>,
) -> AppResult<(String, &'static str)> {
    match inbox.channel_type {
        OmniChannelType::Whatsapp | OmniChannelType::Facebook | OmniChannelType::Instagram => {
            let mode = query.get("hub.mode").map(String::as_str).unwrap_or("");
            let token = query
                .get("hub.verify_token")
                .map(String::as_str)
                .unwrap_or("");
            let challenge = query
                .get("hub.challenge")
                .map(String::as_str)
                .unwrap_or("");
            let expected = inbox.config.verify_token.trim();
            if mode == "subscribe"
                && !expected.is_empty()
                && crypto::constant_time_eq(expected.as_bytes(), token.as_bytes())
            {
                Ok((challenge.to_string(), "text/plain; charset=utf-8"))
            } else {
                Err(AppError::forbidden("Meta Webhook Verify Token 校验未通过"))
            }
        }
        OmniChannelType::Twitter => {
            let crc = query.get("crc_token").map(String::as_str).unwrap_or("").trim();
            let secret = inbox.config.app_secret.trim();
            if crc.is_empty() || secret.is_empty() {
                return Err(AppError::bad_request(
                    "缺少 crc_token 或未配置 X Consumer Secret",
                ));
            }
            let digest = crypto::compute_hmac_sha256_base64(secret, crc.as_bytes());
            let body = json!({ "response_token": format!("sha256={digest}") }).to_string();
            Ok((body, "application/json; charset=utf-8"))
        }
        OmniChannelType::Wecom => {
            let sig = query
                .get("msg_signature")
                .map(String::as_str)
                .unwrap_or("");
            let ts = query.get("timestamp").map(String::as_str).unwrap_or("");
            let nonce = query.get("nonce").map(String::as_str).unwrap_or("");
            let echostr = query.get("echostr").map(String::as_str).unwrap_or("");
            let token = inbox.config.verify_token.trim();
            let aes_key = inbox.config.encoding_aes_key.trim();
            if token.is_empty() || echostr.is_empty() {
                return Err(AppError::bad_request(
                    "企业微信回调验证缺少 Token 或 echostr 参数",
                ));
            }
            if !crypto::verify_wecom_signature(token, ts, nonce, echostr, sig) {
                return Err(AppError::forbidden("企业微信 msg_signature 验签失败"));
            }
            if aes_key.is_empty() {
                Ok((echostr.to_string(), "text/plain; charset=utf-8"))
            } else {
                let decrypted = crypto::wecom_decrypt_message(aes_key, echostr, &inbox.config.corp_id)
                    .map_err(AppError::bad_request)?;
                Ok((decrypted, "text/plain; charset=utf-8"))
            }
        }
        _ => Ok((
            json!({ "ok": true, "channel": inbox.channel_type.as_str(), "inbox_id": inbox.id })
                .to_string(),
            "application/json; charset=utf-8",
        )),
    }
}

/// 解析 CQ 码（OneBot v11）为可读文本与附件列表（如 `[CQ:image,url=https://...]`）。
pub fn parse_onebot_cq_message(raw: &str) -> (String, Vec<OmniAttachment>) {
    let mut text = String::new();
    let mut attachments = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find("[CQ:") {
        text.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let Some(end) = after.find(']') else {
            text.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let body = &after[..end];
        let mut parts = body.split(',');
        let kind = parts.next().unwrap_or("").trim();
        let mut kv: HashMap<&str, String> = HashMap::new();
        for p in parts {
            if let Some((k, v)) = p.split_once('=') {
                let decoded = v
                    .replace("&amp;", "&")
                    .replace("&#91;", "[")
                    .replace("&#93;", "]")
                    .replace("&#44;", ",");
                kv.insert(k.trim(), decoded);
            }
        }
        match kind {
            "image" => {
                if let Some(u) = kv.get("url").or_else(|| kv.get("file")) {
                    attachments.push(OmniAttachment {
                        kind: "image".to_string(),
                        url: u.clone(),
                        name: kv.get("file").cloned().unwrap_or_else(|| "image".to_string()),
                        mime_type: "image/*".to_string(),
                    });
                }
                if text.is_empty() {
                    text.push_str("[图片]");
                }
            }
            "at" => {
                if let Some(qq) = kv.get("qq") {
                    text.push_str(&format!("@{qq} "));
                }
            }
            "record" => text.push_str("[语音]"),
            "video" => text.push_str("[视频]"),
            "face" => text.push_str("[表情]"),
            _ => {}
        }
        rest = &after[end + 1..];
    }
    text.push_str(rest);
    (text.trim().to_string(), attachments)
}

/// 解析 OneBot v11 消息体（同时兼容 NapCat/LLOneBot 默认 JSON 数组消息段 `[{type, data}]` 与传统 CQ 码字符串）。
pub fn parse_onebot_message_value(val: &Value) -> (String, Vec<OmniAttachment>) {
    if let Some(arr) = val["message"].as_array() {
        let mut text = String::new();
        let mut attachments = Vec::new();
        for seg in arr {
            let stype = seg["type"].as_str().unwrap_or("");
            let data = &seg["data"];
            match stype {
                "text" => {
                    if let Some(t) = data["text"].as_str() {
                        text.push_str(t);
                    }
                }
                "image" => {
                    let url = data["url"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| data["file"].as_str())
                        .unwrap_or("")
                        .trim();
                    if !url.is_empty() {
                        attachments.push(OmniAttachment {
                            kind: "image".to_string(),
                            url: url.to_string(),
                            name: data["file"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or("image")
                                .to_string(),
                            mime_type: "image/*".to_string(),
                        });
                    }
                }
                "at" => {
                    let qq = data["qq"]
                        .as_str()
                        .map(String::from)
                        .or_else(|| data["qq"].as_i64().map(|n| n.to_string()))
                        .unwrap_or_default();
                    if !qq.is_empty() {
                        text.push_str(&format!("@{qq} "));
                    }
                }
                "file" => {
                    let url = data["url"]
                        .as_str()
                        .or_else(|| data["file"].as_str())
                        .unwrap_or("")
                        .trim();
                    let name = data["name"]
                        .as_str()
                        .or_else(|| data["file"].as_str())
                        .unwrap_or("文件");
                    if !url.is_empty() {
                        attachments.push(OmniAttachment {
                            kind: "file".to_string(),
                            url: url.to_string(),
                            name: name.to_string(),
                            mime_type: "application/octet-stream".to_string(),
                        });
                    }
                    if text.trim().is_empty() {
                        text.push_str(&format!("[文件] {name}"));
                    }
                }
                "record" => text.push_str("[语音]"),
                "video" => text.push_str("[视频]"),
                "face" => text.push_str("[表情]"),
                _ => {}
            }
        }
        let cleaned = text.trim().to_string();
        let final_text = if cleaned.is_empty() && !attachments.is_empty() {
            if attachments[0].kind == "image" {
                "[图片]".to_string()
            } else {
                format!("[文件] {}", attachments[0].name)
            }
        } else {
            cleaned
        };
        return (final_text, attachments);
    }
    let raw_msg = val["raw_message"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| val["message"].as_str())
        .unwrap_or("");
    parse_onebot_cq_message(raw_msg)
}

fn verify_shared_inbox_token(
    expected_tok: &str,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> bool {
    let auth_hdr = header_str(headers, "authorization");
    let bearer = auth_hdr
        .strip_prefix("Bearer ")
        .or_else(|| auth_hdr.strip_prefix("bearer "))
        .unwrap_or("");
    let x_tok = header_str(headers, "x-inbox-token");
    let q_tok = query.get("token").map(String::as_str).unwrap_or("");
    let provided = if !x_tok.is_empty() {
        x_tok
    } else if !bearer.is_empty() {
        bearer
    } else {
        q_tok
    };
    !provided.is_empty() && crypto::constant_time_eq(expected_tok.as_bytes(), provided.as_bytes())
}

/// 校验入站 Webhook 签名并将各平台原始载荷解析为统一的 [`ParsedInboundMessage`] 列表。
pub fn verify_and_parse_webhook(
    inbox: &OmniInbox,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    raw_body: &[u8],
) -> AppResult<Vec<ParsedInboundMessage>> {
    match inbox.channel_type {
        OmniChannelType::Whatsapp => {
            if !inbox.config.app_secret.trim().is_empty() {
                let sig = header_str(headers, "x-hub-signature-256");
                if !crypto::verify_hmac_sha256_hex(inbox.config.app_secret.trim(), raw_body, sig) {
                    return Err(AppError::forbidden("WhatsApp X-Hub-Signature-256 验签失败"));
                }
            }
            let val: Value = serde_json::from_slice(raw_body)
                .map_err(|_| AppError::bad_request("WhatsApp Webhook JSON 格式无效"))?;
            let mut out = Vec::new();
            for entry in val["entry"].as_array().into_iter().flatten() {
                for change in entry["changes"].as_array().into_iter().flatten() {
                    let v = &change["value"];
                    let mut names: HashMap<String, String> = HashMap::new();
                    for c in v["contacts"].as_array().into_iter().flatten() {
                        if let Some(wa_id) = c["wa_id"].as_str() {
                            let name = c["profile"]["name"].as_str().unwrap_or(wa_id);
                            names.insert(wa_id.to_string(), name.to_string());
                        }
                    }
                    for m in v["messages"].as_array().into_iter().flatten() {
                        let from = m["from"].as_str().unwrap_or("").trim();
                        if from.is_empty() {
                            continue;
                        }
                        let mid = m["id"].as_str().unwrap_or("").to_string();
                        let mtype = m["type"].as_str().unwrap_or("text");
                        let mut attachments = Vec::new();
                        let content = match mtype {
                            "text" => m["text"]["body"].as_str().unwrap_or("").to_string(),
                            "button" => m["button"]["text"].as_str().unwrap_or("[按钮回复]").to_string(),
                            "interactive" => m["interactive"]["button_reply"]["title"]
                                .as_str()
                                .or_else(|| m["interactive"]["list_reply"]["title"].as_str())
                                .unwrap_or("[交互选项]")
                                .to_string(),
                            "image" => {
                                let cap = m["image"]["caption"].as_str().unwrap_or("");
                                attachments.push(OmniAttachment {
                                    kind: "image".into(),
                                    url: m["image"]["id"].as_str().unwrap_or("").into(),
                                    name: "whatsapp-image".into(),
                                    mime_type: m["image"]["mime_type"]
                                        .as_str()
                                        .unwrap_or("image/jpeg")
                                        .into(),
                                });
                                if cap.is_empty() { "[图片]".into() } else { cap.into() }
                            }
                            "document" => {
                                let fname = m["document"]["filename"].as_str().unwrap_or("文件");
                                attachments.push(OmniAttachment {
                                    kind: "file".into(),
                                    url: m["document"]["id"].as_str().unwrap_or("").into(),
                                    name: fname.into(),
                                    mime_type: m["document"]["mime_type"]
                                        .as_str()
                                        .unwrap_or("application/octet-stream")
                                        .into(),
                                });
                                m["document"]["caption"]
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| format!("[文件] {fname}"))
                            }
                            "audio" => "[语音消息]".into(),
                            "video" => m["video"]["caption"]
                                .as_str()
                                .map(String::from)
                                .unwrap_or_else(|| "[视频消息]".into()),
                            "location" => format!(
                                "[位置] {}, {}",
                                m["location"]["latitude"], m["location"]["longitude"]
                            ),
                            other => format!("[{other} 消息]"),
                        };
                        let phone = if from.starts_with('+') {
                            from.to_string()
                        } else {
                            format!("+{from}")
                        };
                        out.push(ParsedInboundMessage {
                            source_id: from.to_string(),
                            display_name: names
                                .get(from)
                                .cloned()
                                .unwrap_or_else(|| phone.clone()),
                            handle: phone.clone(),
                            phone,
                            content,
                            attachments,
                            external_msg_id: mid,
                            ..Default::default()
                        });
                    }
                }
            }
            Ok(out)
        }

        OmniChannelType::Facebook | OmniChannelType::Instagram => {
            if !inbox.config.app_secret.trim().is_empty() {
                let sig = header_str(headers, "x-hub-signature-256");
                if !crypto::verify_hmac_sha256_hex(inbox.config.app_secret.trim(), raw_body, sig) {
                    return Err(AppError::forbidden("Meta X-Hub-Signature-256 验签失败"));
                }
            }
            let val: Value = serde_json::from_slice(raw_body)
                .map_err(|_| AppError::bad_request("Meta Messenger/IG JSON 格式无效"))?;
            let mut out = Vec::new();
            for entry in val["entry"].as_array().into_iter().flatten() {
                for ev in entry["messaging"].as_array().into_iter().flatten() {
                    let sender_id = ev["sender"]["id"].as_str().unwrap_or("").trim();
                    if sender_id.is_empty() {
                        continue;
                    }
                    if ev["message"]["is_echo"].as_bool().unwrap_or(false) {
                        continue;
                    }
                    let mid = ev["message"]["mid"].as_str().unwrap_or("").to_string();
                    let mut attachments = Vec::new();
                    for att in ev["message"]["attachments"].as_array().into_iter().flatten() {
                        attachments.push(OmniAttachment {
                            kind: att["type"].as_str().unwrap_or("file").to_string(),
                            url: att["payload"]["url"].as_str().unwrap_or("").to_string(),
                            name: att["type"].as_str().unwrap_or("attachment").to_string(),
                            mime_type: String::new(),
                        });
                    }
                    let text = ev["message"]["text"]
                        .as_str()
                        .or_else(|| ev["postback"]["title"].as_str())
                        .or_else(|| ev["postback"]["payload"].as_str())
                        .unwrap_or("");
                    let content = if !text.trim().is_empty() {
                        text.trim().to_string()
                    } else if !attachments.is_empty() {
                        format!("[{}]", attachments[0].kind)
                    } else {
                        continue;
                    };
                    let label = if inbox.channel_type == OmniChannelType::Instagram {
                        format!("IG用户 {sender_id}")
                    } else {
                        format!("FB用户 {sender_id}")
                    };
                    out.push(ParsedInboundMessage {
                        source_id: sender_id.to_string(),
                        display_name: label,
                        content,
                        attachments,
                        external_msg_id: mid,
                        ..Default::default()
                    });
                }
            }
            Ok(out)
        }

        OmniChannelType::Line => {
            if !inbox.config.app_secret.trim().is_empty() {
                let sig = header_str(headers, "x-line-signature");
                if !crypto::verify_hmac_sha256_base64(inbox.config.app_secret.trim(), raw_body, sig)
                {
                    return Err(AppError::forbidden("LINE X-Line-Signature 验签失败"));
                }
            }
            let val: Value = serde_json::from_slice(raw_body)
                .map_err(|_| AppError::bad_request("LINE Webhook JSON 格式无效"))?;
            let mut out = Vec::new();
            for ev in val["events"].as_array().into_iter().flatten() {
                if ev["type"].as_str() != Some("message") {
                    continue;
                }
                let src = &ev["source"];
                let source_id = src["groupId"]
                    .as_str()
                    .or_else(|| src["roomId"].as_str())
                    .or_else(|| src["userId"].as_str())
                    .unwrap_or("")
                    .trim();
                if source_id.is_empty() {
                    continue;
                }
                let msg = &ev["message"];
                let mid = msg["id"].as_str().unwrap_or("").to_string();
                let mtype = msg["type"].as_str().unwrap_or("text");
                let content = match mtype {
                    "text" => msg["text"].as_str().unwrap_or("").to_string(),
                    "image" => "[LINE 图片]".to_string(),
                    "video" => "[LINE 视频]".to_string(),
                    "audio" => "[LINE 语音]".to_string(),
                    "file" => format!("[文件] {}", msg["fileName"].as_str().unwrap_or("attachment")),
                    "sticker" => "[LINE 贴纸]".to_string(),
                    other => format!("[LINE {other}]"),
                };
                out.push(ParsedInboundMessage {
                    source_id: source_id.to_string(),
                    display_name: format!("LINE {}", &source_id.chars().take(10).collect::<String>()),
                    content,
                    external_msg_id: mid,
                    ..Default::default()
                });
            }
            Ok(out)
        }

        OmniChannelType::Tiktok => {
            if !inbox.config.app_secret.trim().is_empty() {
                let sig_hdr = header_str(headers, "tiktok-signature");
                let verified = if let Some((t_part, s_part)) = parse_tiktok_sig_parts(sig_hdr) {
                    let mut signed = Vec::with_capacity(t_part.len() + 1 + raw_body.len());
                    signed.extend_from_slice(t_part.as_bytes());
                    signed.push(b'.');
                    signed.extend_from_slice(raw_body);
                    crypto::verify_hmac_sha256_hex(inbox.config.app_secret.trim(), &signed, s_part)
                } else {
                    let alt = header_str(headers, "x-tiktok-signature");
                    crypto::verify_hmac_sha256_hex(
                        inbox.config.app_secret.trim(),
                        raw_body,
                        if alt.is_empty() { sig_hdr } else { alt },
                    )
                };
                if !verified {
                    return Err(AppError::forbidden("TikTok Webhook 签名校验失败"));
                }
            }
            let val: Value = serde_json::from_slice(raw_body)
                .map_err(|_| AppError::bad_request("TikTok Webhook JSON 格式无效"))?;
            let content_obj = if val["content"].is_string() {
                serde_json::from_str::<Value>(val["content"].as_str().unwrap_or("{}"))
                    .unwrap_or(Value::Null)
            } else {
                val["content"].clone()
            };
            let src = content_obj["conversation_id"]
                .as_str()
                .or_else(|| content_obj["sender"]["open_id"].as_str())
                .or_else(|| val["user_openid"].as_str())
                .unwrap_or("")
                .trim();
            if src.is_empty() {
                return Ok(Vec::new());
            }
            let text = content_obj["text"]["body"]
                .as_str()
                .or_else(|| content_obj["text"].as_str())
                .or_else(|| val["text"].as_str())
                .unwrap_or("[TikTok 消息]")
                .to_string();
            let mid = content_obj["message_id"]
                .as_str()
                .or_else(|| val["event_id"].as_str())
                .unwrap_or("")
                .to_string();
            let name = content_obj["sender"]["display_name"]
                .as_str()
                .unwrap_or("TikTok 用户")
                .to_string();
            Ok(vec![ParsedInboundMessage {
                source_id: src.to_string(),
                display_name: name,
                content: text,
                external_msg_id: mid,
                ..Default::default()
            }])
        }

        OmniChannelType::Twitter => {
            if !inbox.config.app_secret.trim().is_empty() {
                let sig = header_str(headers, "x-twitter-webhooks-signature");
                if !crypto::verify_hmac_sha256_base64(inbox.config.app_secret.trim(), raw_body, sig)
                {
                    return Err(AppError::forbidden("X / Twitter Webhook 签名校验失败"));
                }
            }
            let val: Value = serde_json::from_slice(raw_body)
                .map_err(|_| AppError::bad_request("X / Twitter JSON 格式无效"))?;
            let self_uid = val["for_user_id"]
                .as_str()
                .unwrap_or(inbox.config.account_id.trim());
            let mut out = Vec::new();
            for ev in val["direct_message_events"].as_array().into_iter().flatten() {
                let sender = ev["message_create"]["sender_id"].as_str().unwrap_or("").trim();
                if sender.is_empty() || (!self_uid.is_empty() && sender == self_uid) {
                    continue;
                }
                let text = ev["message_create"]["message_data"]["text"]
                    .as_str()
                    .unwrap_or("")
                    .trim();
                if text.is_empty() {
                    continue;
                }
                let user_obj = &val["users"][sender];
                let name = user_obj["name"]
                    .as_str()
                    .unwrap_or(sender)
                    .to_string();
                let handle = user_obj["screen_name"]
                    .as_str()
                    .map(|s| format!("@{s}"))
                    .unwrap_or_default();
                out.push(ParsedInboundMessage {
                    source_id: sender.to_string(),
                    display_name: name,
                    handle,
                    content: text.to_string(),
                    external_msg_id: ev["id"].as_str().unwrap_or("").to_string(),
                    ..Default::default()
                });
            }
            Ok(out)
        }

        OmniChannelType::Wecom => {
            let body_str = std::str::from_utf8(raw_body)
                .map_err(|_| AppError::bad_request("企业微信回调正非合法 UTF-8"))?;
            let trimmed = body_str.trim();
            // 支持两种企业微信入站格式：官方 XML（含明文/AES-256-CBC 加密）及 JSON 桥接格式
            if trimmed.starts_with('<') {
                let decrypted_xml = if let Some(enc) = crypto::extract_xml_tag(trimmed, "Encrypt") {
                    let token = inbox.config.verify_token.trim();
                    if !token.is_empty() {
                        let sig = query.get("msg_signature").map(String::as_str).unwrap_or("");
                        let ts = query.get("timestamp").map(String::as_str).unwrap_or("");
                        let nonce = query.get("nonce").map(String::as_str).unwrap_or("");
                        if !crypto::verify_wecom_signature(token, ts, nonce, &enc, sig) {
                            return Err(AppError::forbidden("企业微信 XML msg_signature 验签失败"));
                        }
                    }
                    let aes = inbox.config.encoding_aes_key.trim();
                    if aes.is_empty() {
                        return Err(AppError::bad_request(
                            "收到企业微信加密回调但未配置 EncodingAESKey",
                        ));
                    }
                    crypto::wecom_decrypt_message(aes, &enc, &inbox.config.corp_id)
                        .map_err(AppError::bad_request)?
                } else {
                    trimmed.to_string()
                };
                let from = crypto::extract_xml_tag(&decrypted_xml, "FromUserName")
                    .or_else(|| crypto::extract_xml_tag(&decrypted_xml, "ExternalUserId"))
                    .unwrap_or_default();
                if from.trim().is_empty() {
                    return Ok(Vec::new());
                }
                let msg_type = crypto::extract_xml_tag(&decrypted_xml, "MsgType")
                    .unwrap_or_else(|| "text".to_string());
                let msg_id = crypto::extract_xml_tag(&decrypted_xml, "MsgId").unwrap_or_default();
                let mut attachments = Vec::new();
                let content = match msg_type.as_str() {
                    "text" => crypto::extract_xml_tag(&decrypted_xml, "Content").unwrap_or_default(),
                    "image" => {
                        if let Some(pic) = crypto::extract_xml_tag(&decrypted_xml, "PicUrl") {
                            attachments.push(OmniAttachment {
                                kind: "image".into(),
                                url: pic,
                                name: "wecom-image".into(),
                                mime_type: "image/jpeg".into(),
                            });
                        }
                        "[企业微信图片]".to_string()
                    }
                    "voice" => "[企业微信语音]".to_string(),
                    "video" | "shortvideo" => "[企业微信视频]".to_string(),
                    "location" => {
                        let lbl = crypto::extract_xml_tag(&decrypted_xml, "Label").unwrap_or_default();
                        if lbl.trim().is_empty() {
                            "[企业微信位置]".to_string()
                        } else {
                            format!("[位置] {}", lbl.trim())
                        }
                    }
                    "link" => {
                        let title = crypto::extract_xml_tag(&decrypted_xml, "Title").unwrap_or_default();
                        let url = crypto::extract_xml_tag(&decrypted_xml, "Url").unwrap_or_default();
                        if title.trim().is_empty() && url.trim().is_empty() {
                            "[企业微信链接]".to_string()
                        } else {
                            format!("[链接] {} {}", title.trim(), url.trim()).trim().to_string()
                        }
                    }
                    "event" => {
                        let ev = crypto::extract_xml_tag(&decrypted_xml, "Event").unwrap_or_default();
                        if ev == "kf_msg_or_event" {
                            "[微信客服新消息事件：请在企微后台配置拉取同步]".to_string()
                        } else {
                            return Ok(Vec::new());
                        }
                    }
                    other => format!("[企业微信 {other} 消息]"),
                };
                if content.trim().is_empty() {
                    return Ok(Vec::new());
                }
                return Ok(vec![ParsedInboundMessage {
                    source_id: from.trim().to_string(),
                    display_name: format!("企微客户 {}", from.trim()),
                    content,
                    attachments,
                    external_msg_id: msg_id,
                    ..Default::default()
                }]);
            }

            // JSON 格式（支持微信客服中间件或桥接器）：若配置了 verify_token 则强制校验共享令牌，防止绕过 XML 验签
            let expected_tok = inbox.config.verify_token.trim();
            if !expected_tok.is_empty() && !verify_shared_inbox_token(expected_tok, headers, query) {
                return Err(AppError::forbidden(
                    "企业微信 JSON 桥接缺少有效 X-Inbox-Token / Bearer 鉴权令牌",
                ));
            }
            let val: Value = serde_json::from_slice(raw_body)
                .map_err(|_| AppError::bad_request("企业微信回调体既非有效 XML 也非 JSON"))?;
            let src = val["external_userid"]
                .as_str()
                .or_else(|| val["userid"].as_str())
                .or_else(|| val["source_id"].as_str())
                .unwrap_or("")
                .trim();
            let text = val["text"]["content"]
                .as_str()
                .or_else(|| val["content"].as_str())
                .unwrap_or("")
                .trim();
            if src.is_empty() || text.is_empty() {
                return Ok(Vec::new());
            }
            Ok(vec![ParsedInboundMessage {
                source_id: src.to_string(),
                display_name: val["sender_name"]
                    .as_str()
                    .unwrap_or(src)
                    .to_string(),
                content: text.to_string(),
                external_msg_id: val["msgid"].as_str().unwrap_or("").to_string(),
                ..Default::default()
            }])
        }

        OmniChannelType::QqOfficial => {
            let expected_tok = inbox.config.verify_token.trim();
            if !expected_tok.is_empty() && !verify_shared_inbox_token(expected_tok, headers, query) {
                return Err(AppError::forbidden("QQ 官方 Bot Webhook 鉴权令牌校验失败"));
            }
            let val: Value = serde_json::from_slice(raw_body)
                .map_err(|_| AppError::bad_request("QQ 官方 Bot Webhook JSON 格式无效"))?;
            let event_type = val["t"].as_str().unwrap_or("");
            let d = &val["d"];
            let (source_id, display_name) = match event_type {
                "C2C_MESSAGE_CREATE" => {
                    let openid = d["author"]["user_openid"]
                        .as_str()
                        .or_else(|| d["author"]["id"].as_str())
                        .unwrap_or("")
                        .trim();
                    (openid.to_string(), format!("QQ用户 {}", &openid.chars().take(8).collect::<String>()))
                }
                "GROUP_AT_MESSAGE_CREATE" => {
                    let gid = d["group_openid"].as_str().unwrap_or("").trim();
                    (
                        if gid.is_empty() { String::new() } else { format!("group:{gid}") },
                        format!("QQ群 {}", &gid.chars().take(8).collect::<String>()),
                    )
                }
                "AT_MESSAGE_CREATE" | "DIRECT_MESSAGE_CREATE" => {
                    let cid = d["channel_id"].as_str().unwrap_or("").trim();
                    let uname = d["author"]["username"].as_str().unwrap_or("QQ频道用户");
                    (
                        if cid.is_empty() { String::new() } else { format!("channel:{cid}") },
                        uname.to_string(),
                    )
                }
                _ => {
                    let src = d["source_id"].as_str().or_else(|| val["source_id"].as_str()).unwrap_or("").trim();
                    (src.to_string(), val["sender_name"].as_str().unwrap_or(src).to_string())
                }
            };
            let mut attachments = Vec::new();
            for att in d["attachments"].as_array().into_iter().flatten() {
                let raw_url = att["url"].as_str().unwrap_or("").trim();
                if raw_url.is_empty() {
                    continue;
                }
                let norm_url = if raw_url.starts_with("//") {
                    format!("https:{raw_url}")
                } else if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
                    raw_url.to_string()
                } else {
                    format!("https://{raw_url}")
                };
                let ctype = att["content_type"].as_str().unwrap_or("");
                let kind = if ctype.starts_with("image/") {
                    "image"
                } else {
                    "file"
                };
                attachments.push(OmniAttachment {
                    kind: kind.to_string(),
                    url: norm_url,
                    name: att["filename"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(if kind == "image" { "qq-image" } else { "qq-file" })
                        .to_string(),
                    mime_type: ctype.to_string(),
                });
            }
            let text_raw = d["content"]
                .as_str()
                .or_else(|| val["content"].as_str())
                .unwrap_or("")
                .trim();
            let content = if !text_raw.is_empty() {
                text_raw.to_string()
            } else if !attachments.is_empty() {
                if attachments[0].kind == "image" {
                    "[QQ 图片]".to_string()
                } else {
                    format!("[文件] {}", attachments[0].name)
                }
            } else {
                String::new()
            };
            if source_id.is_empty() || (content.is_empty() && attachments.is_empty()) {
                return Ok(Vec::new());
            }
            Ok(vec![ParsedInboundMessage {
                source_id,
                display_name,
                content,
                attachments,
                external_msg_id: d["id"].as_str().unwrap_or("").to_string(),
                ..Default::default()
            }])
        }

        OmniChannelType::QqOnebot => {
            if !inbox.config.app_secret.trim().is_empty() {
                let sig = header_str(headers, "x-signature");
                if !crypto::verify_hmac_sha1_hex(inbox.config.app_secret.trim(), raw_body, sig) {
                    return Err(AppError::forbidden("OneBot X-Signature (SHA1) 验签失败"));
                }
            }
            let val: Value = serde_json::from_slice(raw_body)
                .map_err(|_| AppError::bad_request("OneBot v11 事件 JSON 格式无效"))?;
            if val["post_type"].as_str() != Some("message") {
                return Ok(Vec::new());
            }
            let msg_type = val["message_type"].as_str().unwrap_or("private");
            let uid = val["user_id"].as_i64().unwrap_or(0);
            let gid = val["group_id"].as_i64().unwrap_or(0);
            let sender_nick = val["sender"]["card"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| val["sender"]["nickname"].as_str())
                .unwrap_or("");
            let (source_id, display_name) = if msg_type == "group" && gid > 0 {
                (
                    format!("group:{gid}"),
                    format!("QQ群 {gid}"),
                )
            } else if uid > 0 {
                (
                    format!("private:{uid}"),
                    if sender_nick.is_empty() {
                        format!("QQ {uid}")
                    } else {
                        sender_nick.to_string()
                    },
                )
            } else {
                return Ok(Vec::new());
            };
            let (mut content, attachments) = parse_onebot_message_value(&val);
            if msg_type == "group" && !sender_nick.is_empty() && !content.is_empty() {
                content = format!("{sender_nick}: {content}");
            }
            if content.is_empty() && attachments.is_empty() {
                return Ok(Vec::new());
            }
            let mid = val["message_id"]
                .as_i64()
                .map(|n| n.to_string())
                .or_else(|| val["message_id"].as_str().map(String::from))
                .unwrap_or_default();
            Ok(vec![ParsedInboundMessage {
                source_id,
                display_name,
                handle: if uid > 0 { uid.to_string() } else { String::new() },
                content,
                attachments,
                external_msg_id: mid,
                ..Default::default()
            }])
        }

        OmniChannelType::WebWidget => Err(AppError::forbidden(
            "官网在线客服组件仅支持通过 /api/widget/{token}/messages 接入",
        )),

        OmniChannelType::CustomApi => {
            let expected_tok = inbox.config.verify_token.trim();
            if !expected_tok.is_empty() && !verify_shared_inbox_token(expected_tok, headers, query) {
                return Err(AppError::forbidden("Custom API 通道鉴权令牌无效"));
            }
            let val: Value = serde_json::from_slice(raw_body)
                .map_err(|_| AppError::bad_request("Custom API JSON 格式无效"))?;
            let src = val["source_id"]
                .as_str()
                .or_else(|| val["sender_id"].as_str())
                .unwrap_or("")
                .trim();
            let content = val["content"]
                .as_str()
                .or_else(|| val["text"].as_str())
                .unwrap_or("")
                .trim();
            if src.is_empty() || content.is_empty() {
                return Err(AppError::bad_request("Custom API 入站缺少 source_id 或 content"));
            }
            let attachments: Vec<OmniAttachment> = val["attachments"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| serde_json::from_value(a.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            Ok(vec![ParsedInboundMessage {
                source_id: src.to_string(),
                display_name: val["sender_name"]
                    .as_str()
                    .or_else(|| val["name"].as_str())
                    .unwrap_or(src)
                    .to_string(),
                handle: val["handle"].as_str().unwrap_or("").to_string(),
                phone: val["phone"].as_str().unwrap_or("").to_string(),
                email: val["email"].as_str().unwrap_or("").to_string(),
                avatar_url: val["avatar_url"].as_str().unwrap_or("").to_string(),
                content: content.to_string(),
                attachments,
                external_msg_id: val["external_msg_id"]
                    .as_str()
                    .or_else(|| val["message_id"].as_str())
                    .unwrap_or("")
                    .to_string(),
                ..Default::default()
            }])
        }
    }
}

fn parse_tiktok_sig_parts(header: &str) -> Option<(&str, &str)> {
    let mut ts = None;
    let mut sig = None;
    for part in header.split(',') {
        let p = part.trim();
        if let Some(v) = p.strip_prefix("t=") {
            ts = Some(v.trim());
        } else if let Some(v) = p.strip_prefix("s=") {
            sig = Some(v.trim());
        }
    }
    Some((ts?, sig?))
}

/// 获取并缓存企业微信 `access_token`。
async fn fetch_wecom_access_token(
    settings: &AppSettings,
    corp_id: &str,
    corp_secret: &str,
) -> Result<String, String> {
    let cache_key = format!("wecom:{}:{}", corp_id.trim(), corp_secret.len());
    {
        let guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((tok, exp)) = guard.get(&cache_key) {
            if Instant::now() < *exp {
                return Ok(tok.clone());
            }
        }
    }
    let url = format!(
        "https://qyapi.weixin.qq.com/cgi-bin/gettoken?corpid={}&corpsecret={}",
        urlencoding_component(corp_id.trim()),
        urlencoding_component(corp_secret.trim()),
    );
    let client = build_http_client_for_url(settings, &url).map_err(|e| e.to_string())?;
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| format!("请求企业微信 gettoken 失败: {}", e.without_url()))?;
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析企业微信 gettoken 响应失败: {e}"))?;
    let errcode = val["errcode"].as_i64().unwrap_or(-1);
    if errcode != 0 {
        return Err(format!(
            "企业微信认证失败 ({errcode}): {}",
            val["errmsg"].as_str().unwrap_or("unknown")
        ));
    }
    let token = val["access_token"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if token.is_empty() {
        return Err("企业微信返回空 access_token".to_string());
    }
    let ttl = val["expires_in"].as_u64().unwrap_or(7200).saturating_sub(300).max(60);
    let mut guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(cache_key, (token.clone(), Instant::now() + Duration::from_secs(ttl)));
    Ok(token)
}

/// 获取并缓存 QQ 官方开放平台 Bot `AppAccessToken`。
async fn fetch_qq_official_access_token(
    settings: &AppSettings,
    app_id: &str,
    client_secret: &str,
) -> Result<String, String> {
    let cache_key = format!("qq_official:{}:{}", app_id.trim(), client_secret.len());
    {
        let guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((tok, exp)) = guard.get(&cache_key) {
            if Instant::now() < *exp {
                return Ok(tok.clone());
            }
        }
    }
    let url = "https://bots.qq.com/app/getAppAccessToken";
    let client = build_http_client_for_url(settings, url).map_err(|e| e.to_string())?;
    let resp = client
        .post(url)
        .timeout(Duration::from_secs(12))
        .json(&json!({
            "appId": app_id.trim(),
            "clientSecret": client_secret.trim(),
        }))
        .send()
        .await
        .map_err(|e| format!("请求 QQ Bot AppAccessToken 失败: {}", e.without_url()))?;
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 QQ Bot Token 响应失败: {e}"))?;
    let token = val["access_token"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if token.is_empty() {
        return Err(format!("QQ Bot 获取令牌失败: {val}"));
    }
    let ttl = val["expires_in"]
        .as_u64()
        .or_else(|| val["expires_in"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(7200)
        .saturating_sub(180)
        .max(60);
    let mut guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(cache_key, (token.clone(), Instant::now() + Duration::from_secs(ttl)));
    Ok(token)
}

fn urlencoding_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 通过目标社媒渠道的官方/标准协议真实投递出站回复（返回外部平台消息 ID；`WebWidget` 为本地直存交付）。
pub async fn dispatch_outbound_message(
    settings: &AppSettings,
    inbox: &OmniInbox,
    source_id: &str,
    content: &str,
    attachments: &[OmniAttachment],
    conv: &OmniConversation,
    contact: Option<&OmniContact>,
) -> Result<(String, String), String> {
    let target = source_id.trim();
    match inbox.channel_type {
        OmniChannelType::WebWidget => Ok(("delivered".to_string(), String::new())),

        OmniChannelType::Whatsapp => {
            let pid = inbox.config.phone_number_id.trim();
            let tok = inbox.config.access_token.trim();
            if pid.is_empty() || tok.is_empty() {
                return Err("WhatsApp 通道未配置 Phone Number ID 或 Access Token".to_string());
            }
            let url = format!("https://graph.facebook.com/v21.0/{pid}/messages");
            let client = build_http_client_for_url(settings, &url).map_err(|e| e.to_string())?;
            let payload = if let Some(att) = attachments.first().filter(|a| !a.url.trim().is_empty()) {
                if att.kind == "image" {
                    json!({
                        "messaging_product": "whatsapp",
                        "to": target,
                        "type": "image",
                        "image": { "link": att.url, "caption": content }
                    })
                } else {
                    json!({
                        "messaging_product": "whatsapp",
                        "to": target,
                        "type": "document",
                        "document": { "link": att.url, "caption": content, "filename": att.name }
                    })
                }
            } else {
                json!({
                    "messaging_product": "whatsapp",
                    "to": target,
                    "type": "text",
                    "text": { "body": content }
                })
            };
            let resp = client
                .post(&url)
                .bearer_auth(tok)
                .timeout(Duration::from_secs(15))
                .json(&payload)
                .send()
                .await
                .map_err(|e| format!("WhatsApp 发送请求失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!(
                    "WhatsApp API HTTP {}: {}",
                    status.as_u16(),
                    val["error"]["message"].as_str().unwrap_or("发送失败")
                ));
            }
            let ext_id = val["messages"][0]["id"].as_str().unwrap_or("").to_string();
            Ok(("sent".to_string(), ext_id))
        }

        OmniChannelType::Facebook => {
            let tok = inbox.config.access_token.trim();
            if tok.is_empty() {
                return Err("Facebook Messenger 未配置 Page Access Token".to_string());
            }
            let url = "https://graph.facebook.com/v21.0/me/messages";
            let client = build_http_client_for_url(settings, url).map_err(|e| e.to_string())?;
            let msg_obj = if let Some(att) = attachments.first().filter(|a| !a.url.trim().is_empty()) {
                json!({
                    "attachment": {
                        "type": if att.kind == "image" { "image" } else { "file" },
                        "payload": { "url": att.url, "is_reusable": true }
                    }
                })
            } else {
                json!({ "text": content })
            };
            let resp = client
                .post(url)
                .bearer_auth(tok)
                .timeout(Duration::from_secs(15))
                .json(&json!({
                    "recipient": { "id": target },
                    "messaging_type": "RESPONSE",
                    "message": msg_obj,
                }))
                .send()
                .await
                .map_err(|e| format!("Messenger 发送失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!(
                    "Messenger API HTTP {}: {}",
                    status.as_u16(),
                    val["error"]["message"].as_str().unwrap_or("发送失败")
                ));
            }
            Ok((
                "sent".to_string(),
                val["message_id"].as_str().unwrap_or("").to_string(),
            ))
        }

        OmniChannelType::Instagram => {
            let tok = inbox.config.access_token.trim();
            if tok.is_empty() {
                return Err("Instagram Direct 未配置 Access Token".to_string());
            }
            let url = if inbox.config.ig_account_id.trim().is_empty() {
                "https://graph.instagram.com/v21.0/me/messages".to_string()
            } else {
                format!(
                    "https://graph.facebook.com/v21.0/{}/messages",
                    inbox.config.ig_account_id.trim()
                )
            };
            let client = build_http_client_for_url(settings, &url).map_err(|e| e.to_string())?;
            let resp = client
                .post(&url)
                .bearer_auth(tok)
                .timeout(Duration::from_secs(15))
                .json(&json!({
                    "recipient": { "id": target },
                    "message": { "text": content }
                }))
                .send()
                .await
                .map_err(|e| format!("Instagram DM 发送失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!(
                    "Instagram API HTTP {}: {}",
                    status.as_u16(),
                    val["error"]["message"].as_str().unwrap_or("发送失败")
                ));
            }
            Ok((
                "sent".to_string(),
                val["message_id"].as_str().unwrap_or("").to_string(),
            ))
        }

        OmniChannelType::Line => {
            let tok = inbox.config.access_token.trim();
            if tok.is_empty() {
                return Err("LINE 未配置 Channel Access Token".to_string());
            }
            let url = "https://api.line.me/v2/bot/message/push";
            let client = build_http_client_for_url(settings, url).map_err(|e| e.to_string())?;
            let mut msgs = vec![json!({ "type": "text", "text": content })];
            if let Some(att) = attachments
                .first()
                .filter(|a| a.kind == "image" && a.url.starts_with("https://"))
            {
                msgs.push(json!({
                    "type": "image",
                    "originalContentUrl": att.url,
                    "previewImageUrl": att.url,
                }));
            }
            let resp = client
                .post(url)
                .bearer_auth(tok)
                .timeout(Duration::from_secs(15))
                .json(&json!({ "to": target, "messages": msgs }))
                .send()
                .await
                .map_err(|e| format!("LINE Push 发送失败: {}", e.without_url()))?;
            let status = resp.status();
            if !status.is_success() {
                let txt = resp.text().await.unwrap_or_default();
                return Err(format!("LINE API HTTP {}: {txt}", status.as_u16()));
            }
            Ok(("sent".to_string(), String::new()))
        }

        OmniChannelType::Tiktok => {
            let tok = inbox.config.access_token.trim();
            let bid = inbox.config.business_id.trim();
            if tok.is_empty() || bid.is_empty() {
                return Err("TikTok Business 未配置 Business ID 或 Access Token".to_string());
            }
            let url = "https://business-api.tiktok.com/open_api/v1.3/business/message/send/";
            let client = build_http_client_for_url(settings, url).map_err(|e| e.to_string())?;
            let resp = client
                .post(url)
                .header("Access-Token", tok)
                .timeout(Duration::from_secs(15))
                .json(&json!({
                    "business_id": bid,
                    "recipient_type": "CONVERSATION",
                    "recipient": target,
                    "message_type": "TEXT",
                    "text": { "body": content },
                }))
                .send()
                .await
                .map_err(|e| format!("TikTok Business 发送失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() || val["code"].as_i64().unwrap_or(0) != 0 {
                return Err(format!(
                    "TikTok API 错误: {}",
                    val["message"].as_str().unwrap_or("发送失败")
                ));
            }
            Ok((
                "sent".to_string(),
                val["data"]["message_id"].as_str().unwrap_or("").to_string(),
            ))
        }

        OmniChannelType::Twitter => {
            let tok = inbox.config.access_token.trim();
            if tok.is_empty() {
                return Err("X (Twitter) DM 未配置 OAuth 2.0 Access Token".to_string());
            }
            let url = format!(
                "https://api.x.com/2/dm_conversations/with/{}/messages",
                urlencoding_component(target)
            );
            let client = build_http_client_for_url(settings, &url).map_err(|e| e.to_string())?;
            let resp = client
                .post(&url)
                .bearer_auth(tok)
                .timeout(Duration::from_secs(15))
                .json(&json!({ "text": content }))
                .send()
                .await
                .map_err(|e| format!("X DM 发送失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!(
                    "X API HTTP {}: {}",
                    status.as_u16(),
                    val["detail"].as_str().unwrap_or("发送失败")
                ));
            }
            Ok((
                "sent".to_string(),
                val["data"]["dm_event_id"].as_str().unwrap_or("").to_string(),
            ))
        }

        OmniChannelType::Wecom => {
            let webhook = inbox.config.webhook_url.trim();
            if !webhook.is_empty() {
                validate_webhook_url(webhook).map_err(|e| e.to_string())?;
                validate_webhook_resolved_ips(webhook)
                    .await
                    .map_err(|e| e.to_string())?;
                let client =
                    build_http_client_for_url(settings, webhook).map_err(|e| e.to_string())?;
                let resp = client
                    .post(webhook)
                    .timeout(Duration::from_secs(12))
                    .json(&json!({
                        "msgtype": "text",
                        "text": { "content": content }
                    }))
                    .send()
                    .await
                    .map_err(|e| format!("企业微信群机器人推送失败: {}", e.without_url()))?;
                let val: Value = resp.json().await.unwrap_or(Value::Null);
                if val["errcode"].as_i64().unwrap_or(-1) != 0 {
                    return Err(format!(
                        "企业微信群机器人返回错误: {}",
                        val["errmsg"].as_str().unwrap_or("发送失败")
                    ));
                }
                return Ok(("sent".to_string(), String::new()));
            }
            let corp_id = inbox.config.corp_id.trim();
            let secret = inbox.config.access_token.trim();
            if corp_id.is_empty() || secret.is_empty() {
                return Err(
                    "企业微信通道未配置群机器人 Webhook，也未配置 CorpID + Secret".to_string(),
                );
            }
            let token = fetch_wecom_access_token(settings, corp_id, secret).await?;
            let (url, payload) = if !inbox.config.open_kfid.trim().is_empty() {
                (
                    format!(
                        "https://qyapi.weixin.qq.com/cgi-bin/kf/send_msg?access_token={}",
                        urlencoding_component(&token)
                    ),
                    json!({
                        "touser": target,
                        "open_kfid": inbox.config.open_kfid.trim(),
                        "msgtype": "text",
                        "text": { "content": content }
                    }),
                )
            } else {
                let agent_id: i64 = inbox.config.agent_id.trim().parse().unwrap_or(0);
                (
                    format!(
                        "https://qyapi.weixin.qq.com/cgi-bin/message/send?access_token={}",
                        urlencoding_component(&token)
                    ),
                    json!({
                        "touser": target,
                        "msgtype": "text",
                        "agentid": agent_id,
                        "text": { "content": content }
                    }),
                )
            };
            let client = build_http_client_for_url(settings, &url).map_err(|e| e.to_string())?;
            let resp = client
                .post(&url)
                .timeout(Duration::from_secs(15))
                .json(&payload)
                .send()
                .await
                .map_err(|e| format!("企业微信发送失败: {}", e.without_url()))?;
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if val["errcode"].as_i64().unwrap_or(-1) != 0 {
                return Err(format!(
                    "企业微信 API 错误 ({}): {}",
                    val["errcode"],
                    val["errmsg"].as_str().unwrap_or("发送失败")
                ));
            }
            Ok((
                "sent".to_string(),
                val["msgid"].as_str().unwrap_or("").to_string(),
            ))
        }

        OmniChannelType::QqOfficial => {
            let app_id = inbox.config.agent_id.trim();
            let secret = inbox.config.app_secret.trim();
            if app_id.is_empty() || secret.is_empty() {
                return Err("QQ 官方机器人未配置 AppID 或 ClientSecret".to_string());
            }
            let token = fetch_qq_official_access_token(settings, app_id, secret).await?;
            let host = if inbox.config.sandbox {
                "https://sandbox.api.sgroup.qq.com"
            } else {
                "https://api.sgroup.qq.com"
            };
            let msg_seq = ((Utc::now().timestamp_millis() % 900_000) + 1) as i64;
            let (url, payload) = if let Some(gid) = target.strip_prefix("group:") {
                (
                    format!("{host}/v2/groups/{}/messages", urlencoding_component(gid)),
                    json!({ "content": content, "msg_type": 0, "msg_seq": msg_seq }),
                )
            } else if let Some(cid) = target.strip_prefix("channel:") {
                (
                    format!("{host}/channels/{}/messages", urlencoding_component(cid)),
                    json!({ "content": content }),
                )
            } else {
                (
                    format!("{host}/v2/users/{}/messages", urlencoding_component(target)),
                    json!({ "content": content, "msg_type": 0, "msg_seq": msg_seq }),
                )
            };
            let client = build_http_client_for_url(settings, &url).map_err(|e| e.to_string())?;
            let resp = client
                .post(&url)
                .header("Authorization", format!("QQBot {token}"))
                .timeout(Duration::from_secs(15))
                .json(&payload)
                .send()
                .await
                .map_err(|e| format!("QQ 官方 Bot 发送失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!(
                    "QQ Bot API HTTP {}: {}",
                    status.as_u16(),
                    val["message"].as_str().unwrap_or("发送失败")
                ));
            }
            Ok((
                "sent".to_string(),
                val["id"].as_str().unwrap_or("").to_string(),
            ))
        }

        OmniChannelType::QqOnebot => {
            let base = inbox.config.api_base.trim().trim_end_matches('/');
            if base.is_empty() {
                return Err("QQ OneBot v11 未配置 HTTP API 地址（如 http://127.0.0.1:3000）".to_string());
            }
            let onebot_message: Value = if let Some(img_att) = attachments
                .iter()
                .find(|a| a.kind == "image" && (a.url.starts_with("https://") || a.url.starts_with("http://")))
            {
                let mut segs = Vec::new();
                if !content.trim().is_empty() && content.trim() != "[附件]" {
                    segs.push(json!({ "type": "text", "data": { "text": content } }));
                }
                segs.push(json!({ "type": "image", "data": { "file": img_att.url } }));
                Value::Array(segs)
            } else {
                Value::String(content.to_string())
            };
            let (endpoint, payload) = if let Some(gid_str) = target.strip_prefix("group:") {
                let gid: i64 = gid_str
                    .parse()
                    .map_err(|_| format!("无效的 OneBot 群号: {gid_str}"))?;
                (
                    format!("{base}/send_group_msg"),
                    json!({ "group_id": gid, "message": onebot_message }),
                )
            } else {
                let uid_str = target.strip_prefix("private:").unwrap_or(target);
                let uid: i64 = uid_str
                    .parse()
                    .map_err(|_| format!("无效的 OneBot QQ 号: {uid_str}"))?;
                (
                    format!("{base}/send_private_msg"),
                    json!({ "user_id": uid, "message": onebot_message }),
                )
            };
            let client = build_http_client_for_url(settings, &endpoint).map_err(|e| e.to_string())?;
            let mut req = client
                .post(&endpoint)
                .timeout(Duration::from_secs(12))
                .json(&payload);
            if !inbox.config.access_token.trim().is_empty() {
                req = req.bearer_auth(inbox.config.access_token.trim());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("OneBot 发送失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() || val["status"].as_str() == Some("failed") {
                return Err(format!(
                    "OneBot API 失败 ({}): {}",
                    status.as_u16(),
                    val["wording"]
                        .as_str()
                        .or_else(|| val["message"].as_str())
                        .unwrap_or("发送失败")
                ));
            }
            let mid = val["data"]["message_id"]
                .as_i64()
                .map(|n| n.to_string())
                .unwrap_or_default();
            Ok(("sent".to_string(), mid))
        }

        OmniChannelType::CustomApi => {
            let cb = inbox.config.webhook_url.trim();
            if cb.is_empty() {
                // 未配置出站回调时按本地拉取模式留存（桥接器可通过 REST 轮询）
                return Ok(("local".to_string(), String::new()));
            }
            validate_webhook_url(cb).map_err(|e| e.to_string())?;
            validate_webhook_resolved_ips(cb)
                .await
                .map_err(|e| e.to_string())?;
            let envelope = json!({
                "event": "message_created",
                "message_type": "outgoing",
                "content": content,
                "attachments": attachments,
                "inbox": {
                    "id": inbox.id,
                    "name": inbox.name,
                    "channel_type": inbox.channel_type.as_str(),
                },
                "contact": contact.map(|c| json!({
                    "id": c.id,
                    "name": c.name,
                    "phone": c.phone,
                    "email": c.email,
                })),
                "conversation": {
                    "id": conv.id,
                    "status": conv.status,
                    "contact_inbox": {
                        "source_id": target,
                    }
                },
                "timestamp": Utc::now().to_rfc3339(),
            });
            let body_bytes = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
            let client = build_http_client_for_url(settings, cb).map_err(|e| e.to_string())?;
            let mut req = client
                .post(cb)
                .timeout(Duration::from_secs(12))
                .header("Content-Type", "application/json")
                .header("X-Asp-Event", "message_created");
            if !inbox.config.access_token.trim().is_empty() {
                req = req.bearer_auth(inbox.config.access_token.trim());
            }
            if !inbox.config.app_secret.trim().is_empty() {
                let sig = format!(
                    "sha256={}",
                    crypto::compute_hmac_sha256_hex(inbox.config.app_secret.trim(), &body_bytes)
                );
                req = req
                    .header("X-Asp-Signature-256", &sig)
                    .header("X-TGHub-Signature-256", &sig);
            }
            let resp = req
                .body(body_bytes)
                .send()
                .await
                .map_err(|e| format!("Custom API 出站回调失败: {}", e.without_url()))?;
            if !resp.status().is_success() {
                return Err(format!("Custom API 回调返回 HTTP {}", resp.status().as_u16()));
            }
            Ok(("sent".to_string(), String::new()))
        }
    }
}

/// 在线检测指定全渠道收件箱的凭据与平台连通性。
pub async fn probe_inbox_connection(
    settings: &AppSettings,
    inbox: &OmniInbox,
) -> Result<String, String> {
    match inbox.channel_type {
        OmniChannelType::WebWidget => {
            if inbox.config.widget_token.trim().is_empty() {
                Err("Widget Token 为空".to_string())
            } else {
                Ok("官网在线客服组件已就绪，复制嵌入脚本即可上线".to_string())
            }
        }
        OmniChannelType::Whatsapp => {
            let pid = inbox.config.phone_number_id.trim();
            let tok = inbox.config.access_token.trim();
            if pid.is_empty() || tok.is_empty() {
                return Err("请先填写 Phone Number ID 与 Access Token".to_string());
            }
            let url = format!(
                "https://graph.facebook.com/v21.0/{pid}?fields=display_phone_number,verified_name,quality_rating"
            );
            let client = build_http_client_for_url(settings, &url).map_err(|e| e.to_string())?;
            let resp = client
                .get(&url)
                .bearer_auth(tok)
                .timeout(Duration::from_secs(12))
                .send()
                .await
                .map_err(|e| format!("连接 Meta Graph API 失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!(
                    "WhatsApp 验证失败 ({}): {}",
                    status.as_u16(),
                    val["error"]["message"].as_str().unwrap_or("invalid token")
                ));
            }
            Ok(format!(
                "WhatsApp 连通成功：{} ({})",
                val["verified_name"].as_str().unwrap_or("已认证"),
                val["display_phone_number"].as_str().unwrap_or(pid)
            ))
        }
        OmniChannelType::Facebook => {
            let tok = inbox.config.access_token.trim();
            if tok.is_empty() {
                return Err("请先填写 Page Access Token".to_string());
            }
            let url = "https://graph.facebook.com/v21.0/me?fields=id,name";
            let client = build_http_client_for_url(settings, url).map_err(|e| e.to_string())?;
            let resp = client
                .get(url)
                .bearer_auth(tok)
                .timeout(Duration::from_secs(12))
                .send()
                .await
                .map_err(|e| format!("连接 Facebook Graph 失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!(
                    "Facebook 验证失败 ({}): {}",
                    status.as_u16(),
                    val["error"]["message"].as_str().unwrap_or("invalid token")
                ));
            }
            Ok(format!(
                "Facebook 主页连通成功：{} (ID: {})",
                val["name"].as_str().unwrap_or("-"),
                val["id"].as_str().unwrap_or("-")
            ))
        }
        OmniChannelType::Instagram => {
            let tok = inbox.config.access_token.trim();
            if tok.is_empty() {
                return Err("请先填写 Instagram Access Token".to_string());
            }
            let url = "https://graph.instagram.com/v21.0/me?fields=id,username";
            let client = build_http_client_for_url(settings, url).map_err(|e| e.to_string())?;
            let resp = client
                .get(url)
                .bearer_auth(tok)
                .timeout(Duration::from_secs(12))
                .send()
                .await
                .map_err(|e| format!("连接 Instagram Graph 失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!(
                    "Instagram 验证失败 ({}): {}",
                    status.as_u16(),
                    val["error"]["message"].as_str().unwrap_or("invalid token")
                ));
            }
            Ok(format!(
                "Instagram 连通成功：@{}",
                val["username"].as_str().unwrap_or("-")
            ))
        }
        OmniChannelType::Line => {
            let tok = inbox.config.access_token.trim();
            if tok.is_empty() {
                return Err("请先填写 LINE Channel Access Token".to_string());
            }
            let url = "https://api.line.me/v2/bot/info";
            let client = build_http_client_for_url(settings, url).map_err(|e| e.to_string())?;
            let resp = client
                .get(url)
                .bearer_auth(tok)
                .timeout(Duration::from_secs(12))
                .send()
                .await
                .map_err(|e| format!("连接 LINE API 失败: {}", e.without_url()))?;
            let status = resp.status();
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!("LINE 验证失败 (HTTP {})", status.as_u16()));
            }
            Ok(format!(
                "LINE 官方号连通成功：{} ({})",
                val["displayName"].as_str().unwrap_or("-"),
                val["basicId"].as_str().unwrap_or("-")
            ))
        }
        OmniChannelType::Wecom => {
            if !inbox.config.webhook_url.trim().is_empty() {
                validate_webhook_url(inbox.config.webhook_url.trim()).map_err(|e| e.to_string())?;
                validate_webhook_resolved_ips(inbox.config.webhook_url.trim())
                    .await
                    .map_err(|e| e.to_string())?;
                return Ok("企业微信群机器人 Webhook 地址合法（已通过 SSRF 校验）".to_string());
            }
            let corp_id = inbox.config.corp_id.trim();
            let secret = inbox.config.access_token.trim();
            if corp_id.is_empty() || secret.is_empty() {
                return Err("请配置群机器人 Webhook URL，或填写 CorpID + Secret".to_string());
            }
            let _ = fetch_wecom_access_token(settings, corp_id, secret).await?;
            Ok(format!("企业微信认证成功（CorpID: {corp_id}），已获取有效 access_token"))
        }
        OmniChannelType::QqOfficial => {
            let app_id = inbox.config.agent_id.trim();
            let secret = inbox.config.app_secret.trim();
            if app_id.is_empty() || secret.is_empty() {
                return Err("请先填写 QQ 开放平台 AppID 与 ClientSecret".to_string());
            }
            let _ = fetch_qq_official_access_token(settings, app_id, secret).await?;
            Ok(format!("QQ 官方机器人认证成功（AppID: {app_id}）"))
        }
        OmniChannelType::QqOnebot => {
            let base = inbox.config.api_base.trim().trim_end_matches('/');
            if base.is_empty() {
                return Err("请先填写 OneBot HTTP API 地址".to_string());
            }
            let url = format!("{base}/get_login_info");
            let client = build_http_client_for_url(settings, &url).map_err(|e| e.to_string())?;
            let mut req = client.post(&url).timeout(Duration::from_secs(10));
            if !inbox.config.access_token.trim().is_empty() {
                req = req.bearer_auth(inbox.config.access_token.trim());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("连接 OneBot 失败: {}", e.without_url()))?;
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            if val["status"].as_str() == Some("failed") {
                return Err("OneBot get_login_info 返回失败".to_string());
            }
            Ok(format!(
                "OneBot v11 连通成功：{} ({})",
                val["data"]["nickname"].as_str().unwrap_or("已登录"),
                val["data"]["user_id"]
            ))
        }
        OmniChannelType::Tiktok => {
            if inbox.config.business_id.trim().is_empty() || inbox.config.access_token.trim().is_empty()
            {
                Err("请先填写 TikTok Business ID 与 Access Token".to_string())
            } else {
                Ok("TikTok Business 凭据配置完整，Webhook 回调就绪".to_string())
            }
        }
        OmniChannelType::Twitter => {
            if inbox.config.access_token.trim().is_empty() {
                Err("请先填写 X (Twitter) OAuth 2.0 Access Token".to_string())
            } else {
                let url = "https://api.x.com/2/users/me";
                let client = build_http_client_for_url(settings, url).map_err(|e| e.to_string())?;
                let resp = client
                    .get(url)
                    .bearer_auth(inbox.config.access_token.trim())
                    .timeout(Duration::from_secs(12))
                    .send()
                    .await
                    .map_err(|e| format!("连接 X API 失败: {}", e.without_url()))?;
                let status = resp.status();
                let val: Value = resp.json().await.unwrap_or(Value::Null);
                if !status.is_success() {
                    return Err(format!("X API 验证失败 (HTTP {})", status.as_u16()));
                }
                Ok(format!(
                    "X (Twitter) 连通成功：@{}",
                    val["data"]["username"].as_str().unwrap_or("-")
                ))
            }
        }
        OmniChannelType::CustomApi => {
            let cb = inbox.config.webhook_url.trim();
            if cb.is_empty() {
                Ok("Custom API 入站通道已就绪（未配置出站回调，坐席回复将保存在本地队列）".to_string())
            } else {
                validate_webhook_url(cb).map_err(|e| e.to_string())?;
                validate_webhook_resolved_ips(cb)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok("Custom API 双向通道与出站回调地址校验通过".to_string())
            }
        }
    }
}

/// 为新会话解析自动分配坐席（严格遵循收件箱多租户标签范围与角色受理权限）。
fn pick_auto_assignee_for_inbox(state: &AppState, inbox: &OmniInbox) -> Option<String> {
    let mode = inbox.auto_assign_mode.trim();
    if mode.is_empty() || mode == "none" {
        return None;
    }
    let users = state.storage.list_panel_users().unwrap_or_default();
    let inbox_tags_norm: Vec<String> = inbox
        .tags
        .iter()
        .map(|t| t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let can_access = |u: &crate::models::PanelUser| -> bool {
        if !u.enabled || !matches!(u.role.as_str(), "admin" | "operator" | "support") {
            return false;
        }
        if u.role == "admin" || u.allowed_tags.is_empty() {
            return true;
        }
        if inbox_tags_norm.is_empty() {
            return false;
        }
        u.allowed_tags.iter().any(|at| {
            let norm = at.trim().trim_start_matches('#').trim().to_ascii_lowercase();
            !norm.is_empty() && inbox_tags_norm.contains(&norm)
        })
    };

    if mode == "specific" {
        let want = inbox.auto_assign_agent.trim().trim_start_matches('@');
        if want.eq_ignore_ascii_case(&state.config.admin_username) {
            return Some(state.config.admin_username.clone());
        }
        if let Some(u) = users
            .iter()
            .find(|u| u.username.eq_ignore_ascii_case(want) && can_access(u))
        {
            return Some(u.username.clone());
        }
    }

    // round_robin：按当前开放全渠道会话最轻负载挑坐席
    let mut eligible: Vec<String> = users
        .iter()
        .filter(|u| matches!(u.role.as_str(), "support" | "operator") && can_access(u))
        .map(|u| u.username.clone())
        .collect();
    if eligible.is_empty() {
        eligible = users
            .iter()
            .filter(|u| can_access(u))
            .map(|u| u.username.clone())
            .collect();
    }
    if eligible.is_empty() {
        return Some(state.config.admin_username.clone());
    }
    let convs = state.storage.list_omni_conversations().unwrap_or_default();
    let mut load: HashMap<String, usize> = eligible.iter().map(|u| (u.clone(), 0usize)).collect();
    for c in &convs {
        if c.status != "resolved" {
            if let Some(cnt) = load.get_mut(c.assignee.as_str()) {
                *cnt += 1;
            }
        }
    }
    eligible.sort_by(|a, b| {
        let la = load.get(a.as_str()).copied().unwrap_or(0);
        let lb = load.get(b.as_str()).copied().unwrap_or(0);
        la.cmp(&lb).then_with(|| a.cmp(b))
    });
    eligible.into_iter().next()
}

fn omni_priority_rank(priority: &str) -> u8 {
    match priority.trim() {
        "urgent" => 4,
        "high" => 3,
        "medium" => 2,
        "low" => 1,
        _ => 0,
    }
}

fn contains_ascii_word(haystack_lower: &str, needle_lower: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let nbytes = needle_lower.as_bytes();
    if nbytes.is_empty() || nbytes.len() > bytes.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = haystack_lower[start..].find(needle_lower) {
        let abs = start + pos;
        let end = abs + nbytes.len();
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
        if start >= bytes.len() {
            break;
        }
    }
    false
}

/// 纯函数：识别全渠道客户入站消息中的紧急投诉/高意向采购信号，返回 `(建议优先级, 建议标签)`。
pub(crate) fn classify_omni_inbound_intent(content: &str) -> Option<(&'static str, &'static str)> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    const URGENT_CN: &[&str] = &[
        "投诉", "退款", "退钱", "骗子", "诈骗", "报警", "维权", "差评", "举报", "拉黑", "假货",
        "紧急", "立刻处理", "马上处理", "封号了",
    ];
    if URGENT_CN.iter().any(|k| trimmed.contains(k)) {
        return Some(("urgent", "投诉退款"));
    }
    let lower = trimmed.to_ascii_lowercase();
    const URGENT_EN: &[&str] = &[
        "refund",
        "chargeback",
        "scam",
        "fraud",
        "complaint",
        "urgent",
        "lawsuit",
    ];
    if URGENT_EN.iter().any(|k| contains_ascii_word(&lower, k)) {
        return Some(("urgent", "投诉退款"));
    }

    const HIGH_CN: &[&str] = &[
        "报价", "多少钱", "什么价", "怎么买", "购买", "付款", "支付", "下单", "充值", "套餐",
        "代理", "合作", "批发", "开户", "试用", "收款", "转账", "打款",
    ];
    if HIGH_CN.iter().any(|k| trimmed.contains(k)) {
        return Some(("high", "高意向"));
    }
    const HIGH_EN: &[&str] = &[
        "pricing",
        "price",
        "quote",
        "how much",
        "buy",
        "purchase",
        "order",
        "payment",
        "usdt",
        "invoice",
        "wholesale",
        "reseller",
    ];
    if HIGH_EN.iter().any(|k| contains_ascii_word(&lower, k)) {
        return Some(("high", "高意向"));
    }
    None
}

/// 统一全渠道入站消息管线（所有 Webhook / 官网小组件 / 模拟测试共享同一条原子处理链路）。
///
/// 返回成功写入的新消息数量与命中的最后一个会话 ID。
pub async fn ingest_inbound_messages(
    state: &AppState,
    inbox: &OmniInbox,
    parsed: Vec<ParsedInboundMessage>,
) -> AppResult<(usize, Option<String>)> {
    let settings = state.storage.get_settings().unwrap_or_default();
    let mut accepted = 0usize;
    let mut last_conv_id: Option<String> = None;

    for item in parsed {
        if item.is_echo || item.source_id.trim().is_empty() {
            continue;
        }
        let (contact, _cib, mut conv, is_new_conv) = state.storage.resolve_or_create_omni_session(
            inbox,
            &item.source_id,
            &item.display_name,
            &item.handle,
            &item.phone,
            &item.email,
            &item.avatar_url,
        )?;
        let now = now_str();
        let msg = OmniMessage {
            id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: conv.id.clone(),
            inbox_id: inbox.id.clone(),
            message_type: "incoming".to_string(),
            sender_type: "contact".to_string(),
            sender_name: if item.display_name.trim().is_empty() {
                contact.name.clone()
            } else {
                item.display_name.clone()
            },
            content: item.content.clone(),
            attachments: item.attachments.clone(),
            external_msg_id: item.external_msg_id.clone(),
            delivery_status: "delivered".to_string(),
            error_message: String::new(),
            created_at: now.clone(),
        };
        if !state.storage.append_omni_message(&msg)? {
            // 命中幂等去重，跳过重复投递
            continue;
        }
        accepted += 1;
        last_conv_id = Some(conv.id.clone());

        conv.unread_count = conv.unread_count.saturating_add(1);
        conv.last_incoming_at = now.clone();
        conv.last_message_at = now.clone();
        conv.last_message_preview = item.content.chars().take(120).collect();
        conv.updated_at = now.clone();

        // 智能意向 / 紧急投诉分诊：自动向上提权并打标，触发业务 Webhook 通知
        if let Some((suggested_pri, intent_label)) = classify_omni_inbound_intent(&item.content) {
            let mut upgraded_pri = false;
            if omni_priority_rank(suggested_pri) > omni_priority_rank(&conv.priority) {
                conv.priority = suggested_pri.to_string();
                upgraded_pri = true;
            }
            let has_label = conv
                .labels
                .iter()
                .any(|l| l.trim().eq_ignore_ascii_case(intent_label));
            if !has_label && conv.labels.len() < 12 {
                conv.labels.push(intent_label.to_string());
            }
            if upgraded_pri || !has_label {
                let pri_cn = if conv.priority == "urgent" {
                    "紧急"
                } else {
                    "高优先"
                };
                let _ = state.storage.append_omni_message(&OmniMessage {
                    id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
                    conversation_id: conv.id.clone(),
                    inbox_id: inbox.id.clone(),
                    message_type: "activity".to_string(),
                    sender_type: "system".to_string(),
                    sender_name: "系统".to_string(),
                    content: format!(
                        "智能分诊识别到「{intent_label}」信号，已自动标记并提升为 {pri_cn}"
                    ),
                    attachments: Vec::new(),
                    external_msg_id: String::new(),
                    delivery_status: "local".to_string(),
                    error_message: String::new(),
                    created_at: now.clone(),
                });
                emit_business_event_async(
                    state.storage.clone(),
                    "omni_high_intent",
                    json!({
                        "inbox_id": inbox.id,
                        "inbox_name": inbox.name,
                        "channel_type": inbox.channel_type.as_str(),
                        "conversation_id": conv.id,
                        "contact_id": contact.id,
                        "contact_name": contact.name,
                        "priority": conv.priority,
                        "intent_label": intent_label,
                        "content": item.content,
                    }),
                );
            }
        }

        if (is_new_conv || conv.assignee.trim().is_empty())
            && inbox.auto_assign_mode != "none"
        {
            if let Some(agent) = pick_auto_assignee_for_inbox(state, inbox) {
                conv.assignee = agent.clone();
                let _ = state.storage.append_omni_message(&OmniMessage {
                    id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
                    conversation_id: conv.id.clone(),
                    inbox_id: inbox.id.clone(),
                    message_type: "activity".to_string(),
                    sender_type: "system".to_string(),
                    sender_name: "系统".to_string(),
                    content: format!("已自动分配给坐席 @{agent}"),
                    attachments: Vec::new(),
                    external_msg_id: String::new(),
                    delivery_status: "local".to_string(),
                    error_message: String::new(),
                    created_at: now.clone(),
                });
            }
        }
        state.storage.upsert_omni_conversation(&conv)?;
        state
            .storage
            .bump_omni_inbox_stats(&inbox.id, 1, 0, Some("正常"), Some(""));

        let _ = state.sse_tx.send(SseEvent::OmniUpdated {
            inbox_id: inbox.id.clone(),
            conversation_id: conv.id.clone(),
            inbox_tags: inbox.tags.clone(),
        });

        emit_business_event_async(
            state.storage.clone(),
            "omni_inbound_message",
            json!({
                "inbox_id": inbox.id,
                "inbox_name": inbox.name,
                "channel_type": inbox.channel_type.as_str(),
                "conversation_id": conv.id,
                "contact_id": contact.id,
                "contact_name": contact.name,
                "source_id": item.source_id,
                "content": item.content,
            }),
        );

        // 自动欢迎语 / 非工作时段离岗回复 / AI 知识库自动答疑
        let mut auto_reply_text: Option<(String, &'static str)> = None;
        if inbox.working_hours_enabled
            && !inbox.out_of_office_message.trim().is_empty()
            && !is_within_active_window(
                Some(inbox.working_hours_start.as_str()),
                Some(inbox.working_hours_end.as_str()),
                chrono::Local::now().time(),
            )
        {
            let rendered = crate::api::omnichannel::render_omni_message_template(
                inbox.out_of_office_message.trim(),
                Some(&contact),
                inbox,
                "离岗助手",
            );
            auto_reply_text = Some((rendered, "离岗助手"));
        } else if is_new_conv
            && inbox.greeting_enabled
            && !inbox.greeting_message.trim().is_empty()
        {
            let rendered = crate::api::omnichannel::render_omni_message_template(
                inbox.greeting_message.trim(),
                Some(&contact),
                inbox,
                "欢迎助手",
            );
            auto_reply_text = Some((rendered, "欢迎助手"));
        } else if inbox.ai_auto_reply_enabled && settings.translate_enabled {
            let now_ts = Utc::now().timestamp();
            let cd = inbox.ai_cooldown_secs.min(3600) as i64;
            if now_ts - conv.last_ai_replied_at >= cd {
                let kb_all = state.storage.list_kb_entries().unwrap_or_default();
                let kb_hits = select_relevant_kb_entries_for_categories(
                    &kb_all,
                    &item.content,
                    &inbox.kb_categories,
                    5,
                );
                let kb_ctx = format_kb_context(&kb_hits);
                let recent = state
                    .storage
                    .list_omni_messages_for_conversation(&conv.id, 10)
                    .unwrap_or_default();
                let hist: Vec<(bool, String)> = recent
                    .iter()
                    .filter(|m| matches!(m.message_type.as_str(), "incoming" | "outgoing"))
                    .map(|m| (m.message_type == "outgoing", m.content.clone()))
                    .collect();
                match generate_ai_auto_reply(
                    &settings,
                    &inbox.ai_prompt,
                    &kb_ctx,
                    &hist,
                    &contact.name,
                    &item.content,
                )
                .await
                {
                    Ok(reply) if !reply.trim().is_empty() => {
                        conv.last_ai_replied_at = now_ts;
                        auto_reply_text = Some((reply.trim().to_string(), "AI 客服"));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        warn!("omnichannel AI auto-reply failed on inbox {}: {e}", inbox.id);
                    }
                }
            }
        }

        if let Some((reply_text, bot_label)) = auto_reply_text {
            let (delivery_status, ext_id, err_msg) = match dispatch_outbound_message(
                &settings,
                inbox,
                &conv.source_id,
                &reply_text,
                &[],
                &conv,
                Some(&contact),
            )
            .await
            {
                Ok((st, eid)) => (st, eid, String::new()),
                Err(e) => ("failed".to_string(), String::new(), e),
            };
            let out_now = now_str();
            let _ = state.storage.append_omni_message(&OmniMessage {
                id: format!("omsg_{}", uuid::Uuid::new_v4().simple()),
                conversation_id: conv.id.clone(),
                inbox_id: inbox.id.clone(),
                message_type: "outgoing".to_string(),
                sender_type: "bot".to_string(),
                sender_name: bot_label.to_string(),
                content: reply_text.clone(),
                attachments: Vec::new(),
                external_msg_id: ext_id,
                delivery_status: delivery_status.clone(),
                error_message: err_msg.clone(),
                created_at: out_now.clone(),
            });
            if conv.first_reply_at.trim().is_empty() {
                conv.first_reply_at = out_now.clone();
            }
            conv.last_message_at = out_now.clone();
            conv.last_message_preview = reply_text.chars().take(120).collect();
            conv.updated_at = out_now;
            let _ = state.storage.upsert_omni_conversation(&conv);
            state.storage.bump_omni_inbox_stats(
                &inbox.id,
                0,
                if delivery_status == "failed" { 0 } else { 1 },
                None,
                if err_msg.is_empty() {
                    None
                } else {
                    Some(err_msg.as_str())
                },
            );
            let _ = state.sse_tx.send(SseEvent::OmniUpdated {
                inbox_id: inbox.id.clone(),
                conversation_id: conv.id.clone(),
                inbox_tags: inbox.tags.clone(),
            });
        }
    }

    Ok((accepted, last_conv_id))
}
