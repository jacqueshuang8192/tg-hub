//! 外部告警通知模块（通用 Webhook 与 Telegram Bot 推送）。
//!
//! - 复用全局 HTTP 客户端并支持遵循全局 SOCKS5 / HTTP 代理访问 Telegram Bot API；
//! - 内置 30 秒同事件去重冷却窗口（[`should_emit_alert`]），避免账号异常或群发失败高峰期触发告警风暴；
//! - 后台异步触发，绝不阻塞主任务调度循环。

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::json;
use tracing::{debug, warn};
use url::Url;

use crate::error::{AppError, AppResult};
use crate::models::{AppSettings, ProxyType};
use crate::storage::{Storage, now_str};
use crate::telegram::proxy::global_proxy_from_settings;

/// 同类告警冷却时间（秒）：防止异常高峰期重复轰炸通知渠道。
const ALERT_COOLDOWN_SECS: u64 = 30;

/// 判断给定 IP 地址是否属于 Webhook 禁止访问的高危地址（回环、链路本地/云元数据、阿里云/AWS IMDSv2 元数据、广播/组播与未指定地址）。
pub fn is_forbidden_webhook_ip(ip: IpAddr) -> bool {
    const ALIYUN_METADATA_V4: std::net::Ipv4Addr = std::net::Ipv4Addr::new(100, 100, 100, 200);
    const AWS_IMDS_V6: std::net::Ipv6Addr = std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
    let is_forbidden_v4 = |v4: std::net::Ipv4Addr| {
        v4.octets()[0] == 0
            || v4.is_loopback()
            || v4.is_link_local()
            || v4.is_unspecified()
            || v4.is_broadcast()
            || v4.is_multicast()
            || v4 == ALIYUN_METADATA_V4
    };
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            // 拦截 NAT64 知名合成前缀 (64:ff9b::/96) 与本地合成前缀 (64:ff9b:1::/48) 映射的高危 IPv4 地址
            if segs[0] == 0x0064
                && segs[1] == 0xff9b
                && ((segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0)
                    || segs[2] == 0x0001)
            {
                let embedded = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                if is_forbidden_v4(embedded) {
                    return true;
                }
            }
            // 拦截 6to4 (2002::/16) 中嵌入的高危 IPv4 地址（如 2002:7f00:0001:: / 2002:a9fe:a9fe::）
            if segs[0] == 0x2002 {
                let embedded = std::net::Ipv4Addr::new(
                    (segs[1] >> 8) as u8,
                    (segs[1] & 0xff) as u8,
                    (segs[2] >> 8) as u8,
                    (segs[2] & 0xff) as u8,
                );
                if is_forbidden_v4(embedded) {
                    return true;
                }
            }
            // 拦截 Teredo (2001:0000::/32) 中按位取反嵌入的高危 IPv4 地址（如回环/元数据隧道绕过）
            if segs[0] == 0x2001 && segs[1] == 0x0000 {
                let s6 = !segs[6];
                let s7 = !segs[7];
                let embedded = std::net::Ipv4Addr::new(
                    (s6 >> 8) as u8,
                    (s6 & 0xff) as u8,
                    (s7 >> 8) as u8,
                    (s7 & 0xff) as u8,
                );
                if is_forbidden_v4(embedded) {
                    return true;
                }
            }
            // 拦截 IPv4-translated (::ffff:0:a.b.c.d, RFC 2765) 中嵌入的高危 IPv4 地址
            if segs[0] == 0
                && segs[1] == 0
                && segs[2] == 0
                && segs[3] == 0
                && segs[4] == 0xffff
                && segs[5] == 0
            {
                let embedded = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                if is_forbidden_v4(embedded) {
                    return true;
                }
            }
            if let Some(mapped) = v6.to_ipv4_mapped() {
                is_forbidden_v4(mapped)
            } else if let Some(compat) = v6.to_ipv4() {
                // 同时拦截废弃的 IPv4-compatible IPv6 形式（如 ::127.0.0.1 / ::169.254.169.254）
                v6.is_loopback() || v6.is_unspecified() || is_forbidden_v4(compat)
            } else {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (segs[0] & 0xffc0) == 0xfe80
                    || (segs[0] & 0xffc0) == 0xfec0
                    || v6 == AWS_IMDS_V6
            }
        }
    }
}

/// 校验 Webhook 目标地址合法性并阻断高危 SSRF 目标。
///
/// 规则：
/// 1. 仅允许 `http://` 或 `https://` 协议；
/// 2. 拒绝本机回环地址（`127.0.0.0/8`、`::1`、`localhost`）、未指定地址（`0.0.0.0`、`::`）
///    以及云厂商元数据/链路本地网段（`169.254.0.0/16`、`fe80::/10`、`metadata.google.internal`）；
/// 3. 保留普通局域网私有网段（如 `10.x` / `192.168.x`）以兼容企业内网自建通知网关。
pub fn validate_webhook_url(raw: &str) -> AppResult<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.len() > 2048 {
        return Err(AppError::bad_request("Webhook 地址长度不能超过 2048 字节"));
    }
    let parsed =
        Url::parse(trimmed).map_err(|_| AppError::bad_request("Webhook 地址格式无效，请填写完整的 http(s):// 链接"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => {
            return Err(AppError::bad_request(
                "Webhook 仅支持 http:// 或 https:// 协议",
            ));
        }
    }
    let Some(host_raw) = parsed.host_str() else {
        return Err(AppError::bad_request("Webhook 地址缺少有效主机名"));
    };
    let host_clean = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host_clean == "localhost"
        || host_clean.ends_with(".localhost")
        || host_clean == "ip6-localhost"
        || host_clean == "ip6-loopback"
        || host_clean == "metadata"
        || host_clean == "metadata.google.internal"
        || host_clean == "metadata.goog"
        || host_clean == "metadata.tencentyun.com"
        || host_clean == "metadata.aliyun.com"
        || host_clean == "instance-data"
    {
        return Err(AppError::bad_request(
            "安全限制：Webhook 不允许指向本机回环或云元数据域名",
        ));
    }
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        if is_forbidden_webhook_ip(ip) {
            return Err(AppError::bad_request(
                "安全限制：Webhook 不允许指向本机回环（127.0.0.1/::1）或云元数据链路本地地址（169.254.x.x）",
            ));
        }
    }
    Ok(())
}

/// 发起 Webhook 请求前的 DNS 解析防重绑定校验：检查域名实际解析出的所有 IP，阻断指向回环或云元数据网段的恶意域名。
pub(crate) async fn validate_webhook_resolved_ips(raw: &str) -> AppResult<()> {
    let parsed = Url::parse(raw.trim())
        .map_err(|_| AppError::bad_request("Webhook 地址格式无效"))?;
    let Some(host_raw) = parsed.host_str() else {
        return Err(AppError::bad_request("Webhook 地址缺少有效主机名"));
    };
    let host_clean = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if host_clean.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    if let Ok(Ok(addrs)) = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host_clean, port)),
    )
    .await
    {
        for sa in addrs {
            if is_forbidden_webhook_ip(sa.ip()) {
                return Err(AppError::bad_request(
                    "安全限制：Webhook 域名解析到了本机回环或云元数据地址，已拒绝推送",
                ));
            }
        }
    }
    Ok(())
}

/// 校验 Telegram Bot Token 格式安全性，严格匹配 `<纯数字 BotID>:<字母数字下划线连字符密钥>`，防止路径遍历、百分号编码或控制字符注入。
pub fn validate_telegram_bot_token(token: &str) -> AppResult<()> {
    let t = token.trim();
    if t.is_empty() {
        return Ok(());
    }
    let valid_parts = t.split_once(':').is_some_and(|(bot_id, secret)| {
        !bot_id.is_empty()
            && !secret.is_empty()
            && bot_id.bytes().all(|b| b.is_ascii_digit())
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    });
    if t.len() > 128 || !valid_parts {
        return Err(AppError::bad_request(
            "Telegram Bot Token 格式无效（标准格式如 123456:ABC-DEF...，不可包含空白或路径符号）",
        ));
    }
    Ok(())
}

/// 校验直连出站请求 DNS 解析结果的自定义 `reqwest` 解析器：
/// 直接将已核验非回环/非云元数据的 `SocketAddr` 交给连接层，彻底消除预检与拨号之间的 DNS Rebinding TOCTOU 窗口，
/// 并在解析超时、失败或空结果时 fail-closed 拒绝连接。
struct SsrfSafeDnsResolver;

impl reqwest::dns::Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> = match tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((host.as_str(), 0)),
            )
            .await
            {
                Ok(Ok(iter)) => iter.collect(),
                Ok(Err(e)) => {
                    return Err(Box::new(std::io::Error::other(format!(
                        "DNS 解析失败: {e}"
                    ))) as Box<dyn std::error::Error + Send + Sync>);
                }
                Err(_) => {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "DNS 解析超时",
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
            };
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::other(
                    "DNS 未返回任何可用地址",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            for sa in &addrs {
                if is_forbidden_webhook_ip(sa.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "安全限制：目标域名解析到了本机回环或云元数据地址，已拒绝连接",
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// 返回进程级复用的直连 HTTP 客户端（禁用环境代理与自动重定向防止绕过 SSRF 解析器或 302 跳转内网；注入防 DNS 重绑定解析器；设置 30 秒兜底超时）。
pub(crate) fn shared_direct_client() -> AppResult<reqwest::Client> {
    static DIRECT_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    match DIRECT_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(SsrfSafeDnsResolver))
            .build()
            .map_err(|e| e.to_string())
    }) {
        Ok(c) => Ok(c.clone()),
        Err(e) => Err(AppError::internal(format!("创建通知客户端失败: {e}"))),
    }
}

/// 判断目标 URL 是否应绕过全局海外 Telegram 代理直连：
/// - 内网/容器内部服务（RFC1918 私网 IP、ULA IPv6、Docker Compose 无点服务名如 `ollama`/`n8n`/`one-api` 或 `.internal`/`.local`/`.lan` 域名）；
/// - 国内主流办公告警 Webhook 网关（钉钉、企业微信、国内飞书），避免国内服务器经海外代理绕路抖动；
/// - 其余公网目标（含 Discord / Slack / 国际 Lark / OpenAI / Telegram Bot API）均自动遵循全局代理配置。
pub(crate) fn should_bypass_proxy_for_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let Some(host_raw) = parsed.host_str() else {
        return false;
    };
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_private(),
            IpAddr::V6(v6) => {
                if let Some(mapped) = v6.to_ipv4_mapped() {
                    mapped.is_private()
                } else {
                    (v6.segments()[0] & 0xfe00) == 0xfc00
                }
            }
        };
    }
    !host.contains('.')
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
        || matches!(
            host.as_str(),
            "oapi.dingtalk.com" | "qyapi.weixin.qq.com" | "open.feishu.cn"
        )
}

/// 按目标 URL 自动选择直连或全局代理客户端（内网/Docker 内部服务自动直连，公网 API 遵循全局代理设置）。
pub(crate) fn build_http_client_for_url(
    settings: &AppSettings,
    target_url: &str,
) -> AppResult<reqwest::Client> {
    if should_bypass_proxy_for_url(target_url) {
        shared_direct_client()
    } else {
        build_telegram_bot_client(settings)
    }
}

/// 构造长度前缀化代理客户端缓存键，避免用户名或密码包含 `|` 分隔符时发生键碰撞。
pub(crate) fn build_proxy_client_cache_key(
    proxy_url: &str,
    username: &str,
    password: &str,
) -> String {
    format!(
        "{proxy_url}|{}:{username}|{}:{password}",
        username.len(),
        password.len()
    )
}

/// 构建并按代理签名进程级缓存用于访问外部 API / Telegram Bot API 的 HTTP 客户端
/// （避免高频 AI 自动回复 / 频道洗稿 / Webhook 每次请求重建 TLS 与连接池；
/// 当显式开启全局代理但配置无效或建连器构造失败时严格 fail-closed 报错，绝不静默降级直连泄露源站真实 IP）。
pub(crate) fn build_telegram_bot_client(settings: &AppSettings) -> AppResult<reqwest::Client> {
    static PROXY_CLIENT_CACHE: OnceLock<Mutex<Option<(String, reqwest::Client)>>> = OnceLock::new();
    if let Some(proxy_cfg) = global_proxy_from_settings(settings)? {
        let scheme = match proxy_cfg.proxy_type {
            ProxyType::Socks5 => "socks5h",
            ProxyType::Http => "http",
        };
        let host = if proxy_cfg.addr.contains(':') && !proxy_cfg.addr.starts_with('[') {
            format!("[{}]", proxy_cfg.addr)
        } else {
            proxy_cfg.addr.clone()
        };
        let proxy_url = format!("{scheme}://{host}:{}", proxy_cfg.port);
        let cache_key =
            build_proxy_client_cache_key(&proxy_url, &proxy_cfg.username, &proxy_cfg.password);
        let cache = PROXY_CLIENT_CACHE.get_or_init(|| Mutex::new(None));
        {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref cached_key, ref client)) = *guard {
                if cached_key == &cache_key {
                    return Ok(client.clone());
                }
            }
        }
        let mut p = reqwest::Proxy::all(&proxy_url)
            .map_err(|e| AppError::bad_request(format!("全局代理配置无法用于外部请求: {e}")))?;
        if !proxy_cfg.username.is_empty() || !proxy_cfg.password.is_empty() {
            let (escaped_user, escaped_pass) =
                crate::telegram::proxy::escape_reqwest_proxy_basic_auth(
                    &proxy_cfg.username,
                    &proxy_cfg.password,
                );
            p = p.basic_auth(&escaped_user, &escaped_pass);
        }
        let c = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .proxy(p)
            .build()
            .map_err(|e| AppError::internal(format!("创建全局代理 HTTP 客户端失败: {e}")))?;
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((cache_key, c.clone()));
        return Ok(c);
    }
    shared_direct_client()
}

/// 在字节上限与读取超时约束下安全读取外部 HTTP 响应体，防止慢速流式响应挂死或超大响应体 OOM。
pub(crate) async fn read_bounded_response_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
    timeout_secs: u64,
) -> Result<Vec<u8>, String> {
    let cap = max_bytes.max(1024);
    let mut out = Vec::with_capacity(cap.min(64 * 1024));
    let res = tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), async {
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            let remain = cap.saturating_sub(out.len());
            if remain == 0 {
                break;
            }
            if chunk.len() <= remain {
                out.extend_from_slice(&chunk);
            } else {
                out.extend_from_slice(&chunk[..remain]);
                break;
            }
        }
        Ok::<(), String>(())
    })
    .await;
    match res {
        Ok(Ok(())) => Ok(out),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!("读取外部响应体超时 ({timeout_secs}s)")),
    }
}

/// 有界读取错误摘要文本（上限 16 KiB，超时 5 秒），截断至 `max_chars` 字符供日志与前端提示。
async fn read_bounded_error_snippet(resp: reqwest::Response, max_chars: usize) -> String {
    match read_bounded_response_bytes(resp, 16 * 1024, 5).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes)
            .chars()
            .take(max_chars)
            .collect(),
        Err(e) => e.chars().take(max_chars).collect(),
    }
}

/// 有界读取外部 JSON 响应体（默认上限 2 MiB，带体读取超时），防止恶意或异常大响应触发 OOM。
async fn read_bounded_json(
    resp: reqwest::Response,
    label: &str,
    timeout_secs: u64,
) -> AppResult<serde_json::Value> {
    const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;
    let bytes = read_bounded_response_bytes(resp, MAX_JSON_BYTES, timeout_secs)
        .await
        .map_err(|e| AppError::bad_request(format!("读取{label}失败: {e}")))?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .map_err(|e| AppError::bad_request(format!("解析{label}失败: {e}")))
}

/// 剥离推理模型（如 DeepSeek-R1 / Qwen3 / vLLM 预填模板）响应中的 `<think>...</think>` 与 `<thinking>...</thinking>` 思维链块，
/// 同时兼容模板预填起始标签导致响应仅含孤立闭合标签（`...推理草稿...</think>正式回复`）的场景，
/// 防止内部思考草稿直接发给 Telegram 客户、泄露到频道搬运正文或干扰 JSON 提取。
pub(crate) fn strip_reasoning_think_blocks(raw: &str) -> String {
    fn strip_tag_pair(input: &str, open_tag: &str, close_tag: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut rest = input;
        loop {
            let lower = rest.to_ascii_lowercase();
            let Some(start) = lower.find(open_tag) else {
                out.push_str(rest);
                break;
            };
            out.push_str(&rest[..start]);
            let after_open = &lower[start + open_tag.len()..];
            if let Some(rel_end) = after_open.find(close_tag) {
                rest = &rest[start + open_tag.len() + rel_end + close_tag.len()..];
            } else {
                // 未闭合的起始思维链标签（常见于推理模型触达 max_tokens 被截断）：
                // 严禁把未闭合的内部思考草稿与系统提示词规则暴露给客户，直接截断该未闭合尾部。
                break;
            }
        }
        // 兼容聊天模板预填 `<think>` 导致输出仅出现前置草稿 + 孤立闭合 `</think>` + 正式正文的场景
        let trimmed = out.trim();
        let lower_out = trimmed.to_ascii_lowercase();
        if let Some(close_idx) = lower_out.rfind(close_tag) {
            let suffix = trimmed[close_idx + close_tag.len()..].trim();
            if !suffix.is_empty() {
                return suffix.to_string();
            }
        }
        trimmed.to_string()
    }
    let step1 = strip_tag_pair(raw, "<think>", "</think>");
    strip_tag_pair(&step1, "<thinking>", "</thinking>")
}

/// 兼容标准 OpenAI 字符串 `message.content` 与多段式数组 `[{"type":"text","text":"..."}]`，
/// 自动过滤 `thinking`/`reasoning`/`thought` 等非正文段并剥离 `<think>` 思维链。
pub(crate) fn extract_openai_message_text(val: &serde_json::Value) -> Option<String> {
    let content = val
        .get("choices")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))?;
    let raw = if let Some(s) = content.as_str() {
        s.to_string()
    } else if let Some(parts) = content.as_array() {
        let mut buf = String::new();
        for p in parts {
            // 仅采纳未声明 type 或显式声明为 text/output_text 的正文段，跳过 thinking/reasoning/thought 等推理段
            if let Some(ty) = p.get("type").and_then(|v| v.as_str()) {
                let ty_low = ty.trim().to_ascii_lowercase();
                if !ty_low.is_empty() && !matches!(ty_low.as_str(), "text" | "output_text") {
                    continue;
                }
            }
            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                if !buf.is_empty() && !buf.ends_with('\n') {
                    buf.push('\n');
                }
                buf.push_str(t);
            }
        }
        buf
    } else {
        return None;
    };
    let cleaned = strip_reasoning_think_blocks(&raw);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// 按字符数安全截断外部通知正文（避免战报或批量回访告警超限触发 Discord 2000 字 HTTP 400）。
pub(crate) fn truncate_notification_text(raw: &str, max_chars: usize) -> String {
    let total = raw.chars().count();
    if total <= max_chars {
        return raw.to_string();
    }
    const SUFFIX: &str = "\n…（内容过长已截断）";
    let suffix_len = SUFFIX.chars().count();
    let keep = max_chars.saturating_sub(suffix_len);
    let prefix: String = raw.chars().take(keep).collect();
    format!("{prefix}{SUFFIX}")
}

/// 按 UTF-8 字节数安全截断通知正文（适配企业微信 2048 字节文本硬限制，绝不切碎多字节字符）。
pub(crate) fn truncate_notification_utf8_bytes(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    const SUFFIX: &str = "\n…（内容过长已截断）";
    let keep_budget = max_bytes.saturating_sub(SUFFIX.len());
    let mut end = 0usize;
    for (idx, ch) in raw.char_indices() {
        let next = idx + ch.len_utf8();
        if next > keep_budget {
            break;
        }
        end = next;
    }
    format!("{}{SUFFIX}", &raw[..end])
}

/// 按 UTF-16 代码单元安全截断通知正文（严格对齐 Telegram Bot `sendMessage` 4096 UTF-16 单元上限）。
pub(crate) fn truncate_notification_utf16(raw: &str, max_units: usize) -> String {
    let total: usize = raw.chars().map(char::len_utf16).sum();
    if total <= max_units {
        return raw.to_string();
    }
    const SUFFIX: &str = "\n…（内容过长已截断）";
    let suffix_units: usize = SUFFIX.chars().map(char::len_utf16).sum();
    let keep_budget = max_units.saturating_sub(suffix_units);
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in raw.char_indices() {
        let u = ch.len_utf16();
        if used + u > keep_budget {
            break;
        }
        used += u;
        end = idx + ch.len_utf8();
    }
    format!("{}{SUFFIX}", &raw[..end])
}

/// 识别钉钉 / 企业微信 / 飞书 Webhook 在 HTTP 200 响应体中返回的业务拒绝错误（如关键词不匹配、超长或签名失效），
/// 防止告警推送静默失败却误报成功。
pub(crate) fn inspect_webhook_logical_error(
    webhook_url: &str,
    body_bytes: &[u8],
) -> Option<String> {
    if body_bytes.is_empty() {
        return None;
    }
    let val = serde_json::from_slice::<serde_json::Value>(body_bytes).ok()?;
    let obj = val.as_object()?;
    let host_clean = Url::parse(webhook_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()))
        .unwrap_or_default();
    let is_ding_wecom =
        host_clean == "oapi.dingtalk.com" || host_clean == "qyapi.weixin.qq.com";
    let is_feishu =
        host_clean == "open.feishu.cn" || host_clean == "open.larksuite.com";

    if let Some(errcode) = obj.get("errcode").and_then(|v| v.as_i64()) {
        if errcode != 0 {
            let msg = obj
                .get("errmsg")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            return Some(format!("Webhook 业务拒收 (errcode={errcode}): {msg}"));
        }
        return None;
    }
    if is_feishu {
        if let Some(code) = obj
            .get("code")
            .or_else(|| obj.get("StatusCode"))
            .and_then(|v| v.as_i64())
        {
            if code != 0 {
                let msg = obj
                    .get("msg")
                    .or_else(|| obj.get("StatusMessage"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error");
                return Some(format!("飞书 Webhook 业务拒收 (code={code}): {msg}"));
            }
        }
    }
    let _ = is_ding_wecom;
    None
}

/// 清理拼入大模型 System Prompt 的称呼字符串（剥离换行与控制字符并截断长度，降低提示词注入风险）。
pub(crate) fn sanitize_prompt_name(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(64)
        .collect();
    if clean.is_empty() {
        "客户".to_string()
    } else {
        clean
    }
}

/// 判断 `(event, title)` 告警是否应当立即发送；若在 30 秒冷却期内则返回 `false` 抑制风暴（进程级硬上限 1024 条）。
pub fn should_emit_alert(event: &str, title: &str) -> bool {
    const MAX_COOLDOWN_ENTRIES: usize = 1024;
    static COOLDOWN_MAP: OnceLock<Mutex<HashMap<(String, String), Instant>>> = OnceLock::new();
    let map_lock = COOLDOWN_MAP.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_lock.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let cooldown = Duration::from_secs(ALERT_COOLDOWN_SECS);
    if map.len() > 256 {
        map.retain(|_, ts| now.duration_since(*ts) < cooldown);
    }
    let key = (event.to_string(), title.to_string());
    if let Some(prev) = map.get(&key) {
        if now.duration_since(*prev) < cooldown {
            return false;
        }
    }
    if map.len() >= MAX_COOLDOWN_ENTRIES && !map.contains_key(&key) {
        if let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, ts)| **ts)
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        }
    }
    map.insert(key, now);
    true
}

/// RAII 待发异步通知计数守卫：确保后台任务正常结束、提前返回或异常取消时均归还配额。
pub(crate) struct AsyncDispatchPendingGuard(&'static AtomicUsize);
impl Drop for AsyncDispatchPendingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 尝试预占一个异步通知排队槽位（超过上限时返回 `None` 丢弃，防止外部 Webhook 故障期间无限堆积后台任务）。
pub(crate) fn try_reserve_dispatch_slot(
    counter: &'static AtomicUsize,
    limit: usize,
) -> Option<AsyncDispatchPendingGuard> {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        if cur >= limit {
            return None;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(AsyncDispatchPendingGuard(counter)),
            Err(actual) => cur = actual,
        }
    }
}

/// 异步非阻塞告警派发入口（不阻塞主任务，内置并发与排队上限防告警风暴堆积），支持以下事件类型：
/// - `"account_error"`：账号会话失效 / 封禁 / 连接失败
/// - `"rate_limit"`：触发 `PEER_FLOOD` 或严重限流中止
/// - `"task_done"`：任务执行结束
/// - `"keyword_hit"`：关键词监控命中目标用户
pub fn emit_alert_async(
    storage: Arc<Storage>,
    event: &'static str,
    title: String,
    body: String,
) {
    const MAX_ALERT_CONCURRENCY: usize = 8;
    const MAX_ALERT_PENDING: usize = 64;
    static ALERT_SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    static ALERT_PENDING: AtomicUsize = AtomicUsize::new(0);

    if !should_emit_alert(event, &title) {
        debug!("alert suppressed by 30s cooldown: ({event}) {title}");
        return;
    }
    let Some(pending_guard) = try_reserve_dispatch_slot(&ALERT_PENDING, MAX_ALERT_PENDING) else {
        warn!("alert async queue full ({MAX_ALERT_PENDING}), dropping ({event}) {title}");
        return;
    };
    let sem = Arc::clone(ALERT_SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_ALERT_CONCURRENCY))));
    tokio::spawn(async move {
        let _pending = pending_guard;
        let Ok(_permit) = sem.acquire_owned().await else {
            return;
        };
        let Ok(Ok(settings)) =
            tokio::task::spawn_blocking(move || storage.get_settings()).await
        else {
            return;
        };
        if !settings.notify_enabled {
            return;
        }
        if !settings.notify_events.is_empty()
            && !settings.notify_events.iter().any(|e| e == event)
        {
            return;
        }
        if let Err(e) = send_notification(&settings, event, &title, &body).await {
            warn!("alert notification ({event}) failed: {e}");
        }
    });
}

/// 根据解析后的精确 URL 主机名（及 Discord 路径前缀）识别 Webhook 厂商协议格式，
/// 避免通用 Webhook 查询参数中偶含厂商域名时被误判为飞书/企微/钉钉/Discord 载荷结构。
pub(crate) fn classify_webhook_vendor(webhook_url: &str) -> &'static str {
    let Ok(parsed) = Url::parse(webhook_url.trim()) else {
        return "generic";
    };
    let host = parsed
        .host_str()
        .map(|h| {
            h.trim_start_matches('[')
                .trim_end_matches(']')
                .trim_end_matches('.')
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    let path_lower = parsed.path().to_ascii_lowercase();
    match host.as_str() {
        "open.feishu.cn" | "open.larksuite.com" => "feishu",
        "qyapi.weixin.qq.com" => "wecom",
        "oapi.dingtalk.com" => "dingtalk",
        "discord.com" | "discordapp.com" if path_lower.starts_with("/api/webhooks") => "discord",
        _ => "generic",
    }
}

/// 构造 Telegram Bot 告警/每日战报推送载荷（支持 `-100xxx#thread_id` / `@forum#thread_id` 论坛超级群话题定向推送；非数字频道名自动补齐 `@` 前缀）。
pub(crate) fn build_telegram_alert_payload(chat_id: &str, full_text: &str) -> serde_json::Value {
    let (target_chat, thread_id) =
        crate::telegram::bot_ops::parse_bot_chat_target_and_thread(chat_id);
    let base = if target_chat.is_empty() {
        chat_id.trim()
    } else {
        target_chat.as_str()
    };
    let normalized_chat = if base.is_empty()
        || base.parse::<i64>().is_ok()
        || base.starts_with('@')
    {
        base.to_string()
    } else {
        format!("@{base}")
    };
    let mut payload = json!({
        "chat_id": normalized_chat,
        "text": truncate_notification_utf16(full_text, 4050),
        "disable_web_page_preview": true
    });
    if let Some(tid) = thread_id {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("message_thread_id".into(), json!(tid));
        }
    }
    payload
}

/// Synchronously deliver a notification using configured Webhook and/or Telegram Bot.
/// Telegram Bot requests automatically honor the configured global SOCKS5/HTTP proxy.
pub async fn send_notification(
    settings: &AppSettings,
    event: &str,
    title: &str,
    body: &str,
) -> AppResult<String> {
    let webhook = settings.notify_webhook_url.trim();
    let bot_token = settings.notify_tg_bot_token.trim();
    let chat_id = settings.notify_tg_chat_id.trim();

    if webhook.is_empty() && (bot_token.is_empty() || chat_id.is_empty()) {
        return Err(AppError::bad_request(
            "请至少配置一个 Webhook 地址或 Telegram Bot Token + Chat ID",
        ));
    }

    let now = now_str();
    let full_text = format!("【Asp · {title}】\n{body}\n时间：{now}");
    let mut delivered = Vec::new();
    let mut errors = Vec::new();

    if !webhook.is_empty() {
        let wh_valid = match validate_webhook_url(webhook) {
            Ok(()) => validate_webhook_resolved_ips(webhook).await,
            Err(e) => Err(e),
        };
        match wh_valid {
            Err(e) => errors.push(e.to_string()),
            Ok(()) => {
                let payload = match classify_webhook_vendor(webhook) {
                    "feishu" => json!({
                        "msg_type": "text",
                        "content": { "text": truncate_notification_utf8_bytes(&full_text, 8000) }
                    }),
                    "wecom" => json!({
                        "msgtype": "text",
                        "text": { "content": truncate_notification_utf8_bytes(&full_text, 2000) }
                    }),
                    "dingtalk" => json!({
                        "msgtype": "text",
                        "text": { "content": truncate_notification_utf8_bytes(&full_text, 8000) }
                    }),
                    "discord" => json!({ "content": truncate_notification_text(&full_text, 1980) }),
                    _ => json!({
                        "event": event,
                        "title": title,
                        "message": body,
                        "text": full_text,
                        "time": now
                    }),
                };

                // 按目标域名智能路由：内网与国内钉钉/企微/飞书直连，海外 Discord/Slack/Lark 自动遵循全局代理
                // 客户端构造失败记入 errors 而不 `?` 短路，确保另一通道（如 Telegram Bot）仍可独立投递。
                match build_http_client_for_url(settings, webhook) {
                    Err(e) => errors.push(format!("Webhook 客户端初始化失败: {e}")),
                    Ok(wh_client) => {
                        let via_proxy =
                            settings.proxy_mode == "proxy" && !should_bypass_proxy_for_url(webhook);
                        match wh_client
                            .post(webhook)
                            .timeout(Duration::from_secs(12))
                            .json(&payload)
                            .send()
                            .await
                        {
                            Ok(resp) if resp.status().is_success() => {
                                let body_bytes = read_bounded_response_bytes(resp, 8 * 1024, 5)
                                    .await
                                    .unwrap_or_default();
                                if let Some(logical_err) =
                                    inspect_webhook_logical_error(webhook, &body_bytes)
                                {
                                    errors.push(logical_err);
                                } else {
                                    let suffix = if via_proxy { "（经全局代理）" } else { "" };
                                    delivered.push(format!("Webhook 推送成功{suffix}"));
                                }
                            }
                            Ok(resp) => {
                                let code = resp.status().as_u16();
                                let snippet = read_bounded_error_snippet(resp, 120).await;
                                errors.push(format!("Webhook 返回 HTTP {code}: {snippet}"));
                            }
                            Err(e) => errors.push(format!("Webhook 请求失败: {}", e.without_url())),
                        }
                    }
                }
            }
        }
    }

    if !bot_token.is_empty() && !chat_id.is_empty() {
        if let Err(e) = validate_telegram_bot_token(bot_token) {
            errors.push(e.to_string());
        } else {
            match build_telegram_bot_client(settings) {
                Err(e) => errors.push(format!("Telegram Bot 客户端初始化失败: {e}")),
                Ok(tg_client) => {
                    let url = format!("https://api.telegram.org/bot{bot_token}/sendMessage");
                    let payload = build_telegram_alert_payload(chat_id, &full_text);
                    match tg_client
                        .post(&url)
                        .timeout(Duration::from_secs(15))
                        .json(&payload)
                        .send()
                        .await
                    {
                        Ok(resp) if resp.status().is_success() => {
                            // 消费小体积响应体以核验 Telegram Bot 逻辑状态并复用底层 HTTPS Keep-Alive 连接
                            let body_bytes = read_bounded_response_bytes(resp, 4 * 1024, 5)
                                .await
                                .unwrap_or_default();
                            let logical_err =
                                serde_json::from_slice::<serde_json::Value>(&body_bytes)
                                    .ok()
                                    .filter(|v| v.get("ok").and_then(|o| o.as_bool()) == Some(false))
                                    .map(|v| {
                                        v.get("description")
                                            .and_then(|d| d.as_str())
                                            .unwrap_or("Telegram Bot 返回失败状态")
                                            .to_string()
                                    });
                            if let Some(desc) = logical_err {
                                errors.push(format!("Telegram Bot 拒绝发送: {desc}"));
                            } else {
                                let suffix = if settings.proxy_mode == "proxy" {
                                    "（经全局代理）"
                                } else {
                                    ""
                                };
                                delivered.push(format!("Telegram Bot 推送成功{suffix}"));
                            }
                        }
                        Ok(resp) => {
                            let code = resp.status().as_u16();
                            let snippet = read_bounded_error_snippet(resp, 120).await;
                            errors.push(format!("Telegram Bot 返回 HTTP {code}: {snippet}"));
                        }
                        // 使用 without_url() 剥离请求 URL 中的明文 Bot Token，防止凭据泄露至日志或界面报错
                        Err(e) => {
                            errors.push(format!("Telegram Bot 请求失败: {}", e.without_url()))
                        }
                    }
                }
            }
        }
    }

    if delivered.is_empty() {
        return Err(AppError::bad_request(errors.join("；")));
    }
    if !errors.is_empty() {
        return Ok(format!(
            "{}（部分失败：{}）",
            delivered.join("，"),
            errors.join("；")
        ));
    }
    Ok(delivered.join("，"))
}

/// 为 OpenAI 兼容网关自动补全 `/chat/completions` 路径：
/// 许多用户直接复制 SDK 的 Base URL（如 `https://api.openai.com/v1`、`https://api.deepseek.com/v1`、
/// `https://openrouter.ai/api/v1`、`https://dashscope.aliyuncs.com/compatible-mode/v1`、`http://ollama:11434/v1`），
/// 当路径精确命中常见兼容根路径时自动补齐 `/chat/completions`，避免收到莫名 404；自定义完整端点原样保留。
pub(crate) fn resolve_openai_chat_completions_url(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if let Ok(mut parsed) = Url::parse(trimmed) {
        let path_trim = parsed.path().trim_end_matches('/');
        let path_lower = path_trim.to_ascii_lowercase();
        let is_known_base = matches!(
            path_lower.as_str(),
            "/v1"
                | "/api/v1"
                | "/openai/v1"
                | "/v1beta/openai"
                | "/compatible-mode/v1"
                | "/api/paas/v4"
                | "/api/v3"
        );
        if is_known_base {
            parsed.set_path(&format!("{path_trim}/chat/completions"));
            return parsed.to_string();
        }
    }
    trimmed.to_string()
}

/// 借助全局配置的 OpenAI 兼容或 DeepL API 为客服收件箱提供多语实时翻译（强制 SSRF 校验并遵循全局代理）。
pub async fn translate_text_with_settings(
    settings: &AppSettings,
    text: &str,
    target_lang: &str,
) -> AppResult<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("请输入需要翻译的文本"));
    }
    if trimmed.chars().count() > 4096 {
        return Err(AppError::bad_request("单次翻译文本不能超过 4096 字符"));
    }
    let api_url = settings.translate_api_url.trim();
    if api_url.is_empty() {
        return Err(AppError::bad_request("请先在系统设置中配置翻译 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("翻译 / AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;
    let provider = settings.translate_provider.trim().to_ascii_lowercase();
    let lang = if target_lang.trim().is_empty() {
        settings.translate_default_target.trim()
    } else {
        target_lang.trim()
    };
    let lang = if lang.is_empty() { "zh-CN" } else { lang };
    let client = build_http_client_for_url(settings, api_url)?;

    let lang_lower = lang.to_ascii_lowercase();
    if provider == "deepl" {
        if api_key.is_empty() {
            return Err(AppError::bad_request("DeepL 翻译需要填写 API Key"));
        }
        let deepl_lang = match lang_lower.as_str() {
            "zh" | "zh-cn" | "zh-hans" => "ZH",
            "zh-tw" | "zh-hant" | "zh-hk" => "ZH-HANT",
            "en" | "en-us" => "EN-US",
            "en-gb" => "EN-GB",
            "ja" => "JA",
            "ko" => "KO",
            "ru" => "RU",
            "es" => "ES",
            "fr" => "FR",
            "de" => "DE",
            "pt-br" => "PT-BR",
            "pt" => "PT-PT",
            other => other,
        };
        let payload = json!({
            "text": [trimmed],
            "target_lang": deepl_lang.to_ascii_uppercase(),
        });
        let resp = client
            .post(api_url)
            .timeout(Duration::from_secs(20))
            .header("Authorization", format!("DeepL-Auth-Key {api_key}"))
            .json(&payload)
            .send()
            .await
            .map_err(|e| AppError::bad_request(format!("DeepL 请求失败: {}", e.without_url())))?;
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            let snippet = read_bounded_error_snippet(resp, 160).await;
            return Err(AppError::bad_request(format!(
                "DeepL 返回 HTTP {code}: {snippet}"
            )));
        }
        let val = read_bounded_json(resp, "DeepL 响应", 15).await?;
        let translated = val
            .get("translations")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("text"))
            .and_then(|t| t.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::bad_request("DeepL 未返回译文内容"))?;
        return Ok(translated.to_string());
    }

    // 默认按 OpenAI 兼容 Chat Completions 协议调用（兼容 OpenAI / DeepSeek / OpenRouter / OneAPI / 本地 Ollama）
    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let lang_desc = match lang_lower.as_str() {
        "zh" | "zh-cn" | "zh-hans" => "Simplified Chinese (简体中文)",
        "zh-tw" | "zh-hant" => "Traditional Chinese (繁體中文)",
        "en" | "en-us" => "English",
        "ru" => "Russian",
        "es" => "Spanish",
        "ja" => "Japanese",
        "ko" => "Korean",
        "vi" => "Vietnamese",
        "th" => "Thai",
        "id" => "Indonesian",
        "pt" => "Portuguese",
        "fr" => "French",
        "de" => "German",
        "ar" => "Arabic",
        other => other,
    };
    let payload = json!({
        "model": model,
        "temperature": 0.2,
        "messages": [
            {
                "role": "system",
                "content": format!(
                    "You are a concise, natural customer-service translator. Translate the user's message into {lang_desc}. Preserve tone, emojis, usernames, numbers, URLs, and line breaks. Output ONLY the translated text without quotes or explanations."
                )
            },
            {
                "role": "user",
                "content": trimmed
            }
        ]
    });
    let chat_url = resolve_openai_chat_completions_url(api_url);
    let mut req_builder = client
        .post(&chat_url)
        .timeout(Duration::from_secs(20))
        .json(&payload);
    if !api_key.is_empty() {
        req_builder = req_builder.bearer_auth(api_key);
    }
    let resp = req_builder
        .send()
        .await
        .map_err(|e| AppError::bad_request(format!("翻译接口请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 160).await;
        return Err(AppError::bad_request(format!(
            "翻译接口返回 HTTP {code}: {snippet}"
        )));
    }
    let val = read_bounded_json(resp, "翻译接口响应", 15).await?;
    let translated = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("翻译接口未返回有效译文内容"))?;
    Ok(translated)
}

/// 判断字符是否属于无需空格分词的东亚文字（中文/日文汉字、日文平/片假名、韩文音节）。
#[inline]
fn is_east_asian_script_char(c: char) -> bool {
    matches!(
        c,
        '\u{4e00}'..='\u{9fff}'
            | '\u{3040}'..='\u{309f}'
            | '\u{30a0}'..='\u{30ff}'
            | '\u{ac00}'..='\u{d7af}'
    )
}

/// 提取中/日/韩连续片段的 2 字滑动窗口词元（去重且上限 64 组），解决无空格问句无法召回 FAQ 知识库的问题。
fn extract_cjk_bigrams(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut run: Vec<char> = Vec::new();
    let mut flush = |buf: &mut Vec<char>| -> bool {
        if buf.len() >= 2 {
            for w in buf.windows(2) {
                if out.len() >= 64 {
                    break;
                }
                let bg: String = w.iter().collect();
                if seen.insert(bg.clone()) {
                    out.push(bg);
                }
            }
        }
        buf.clear();
        out.len() >= 64
    };
    for c in text.chars() {
        if is_east_asian_script_char(c) {
            run.push(c);
        } else if flush(&mut run) {
            break;
        }
    }
    let _ = flush(&mut run);
    out
}

/// 按客户提问检索最相关的企业 AI 知识库 / FAQ 条目：
/// - 所有启用的 `always_include` 条目优先入选；
/// - 其余启用条目按关键词精确命中数、标题/正文词汇重叠度（含中/日/韩二元切分）与优先级综合排序，返回前 `max_items` 条。
#[cfg(test)]
pub fn select_relevant_kb_entries(
    entries: &[crate::models::KnowledgeBaseEntry],
    query: &str,
    max_items: usize,
) -> Vec<crate::models::KnowledgeBaseEntry> {
    select_relevant_kb_entries_for_categories(entries, query, &[], max_items)
}

/// 按规则指定的知识库分类白名单筛选并检索最相关的 FAQ 条目：
/// - `categories` 为空时检索全量启用知识库；
/// - `categories` 非空时，仅检索分类命中白名单的条目，以及未设置分类的全局 `always_include` 红线/背景条目，
///   防止多品牌/多产品线并发挂机时跨业务串库报价。
pub fn select_relevant_kb_entries_for_categories(
    entries: &[crate::models::KnowledgeBaseEntry],
    query: &str,
    categories: &[String],
    max_items: usize,
) -> Vec<crate::models::KnowledgeBaseEntry> {
    let cap = max_items.clamp(1, 12);
    let wanted_cats: Vec<String> = categories
        .iter()
        .map(|c| c.trim().trim_start_matches('#').trim().to_lowercase())
        .filter(|c| !c.is_empty())
        .collect();
    let q_low = query.trim().to_lowercase();
    let q_tokens: Vec<&str> = q_low
        .split(|c: char| !c.is_alphanumeric() && !is_east_asian_script_char(c))
        .map(str::trim)
        .filter(|t| t.chars().count() >= 2)
        .collect();
    let cjk_bigrams = extract_cjk_bigrams(&q_low);

    let mut always: Vec<crate::models::KnowledgeBaseEntry> = Vec::new();
    let mut scored: Vec<(i32, i32, crate::models::KnowledgeBaseEntry)> = Vec::new();

    for e in entries {
        if !e.enabled || e.content.trim().is_empty() {
            continue;
        }
        if !wanted_cats.is_empty() {
            let e_cat = e.category.trim().trim_start_matches('#').trim().to_lowercase();
            let cat_ok = if e_cat.is_empty() {
                e.always_include
            } else {
                wanted_cats.iter().any(|c| c == &e_cat)
            };
            if !cat_ok {
                continue;
            }
        }
        if e.always_include {
            always.push(e.clone());
            continue;
        }
        if q_low.is_empty() {
            continue;
        }
        let mut score = 0i32;
        for kw in &e.keywords {
            let k = kw.trim().to_lowercase();
            if !k.is_empty() && q_low.contains(&k) {
                score += 20;
            }
        }
        let title_low = e.title.to_lowercase();
        let body_low = e.content.to_lowercase();
        if !title_low.is_empty() && q_low.contains(&title_low) {
            score += 15;
        }
        for tok in &q_tokens {
            if title_low.contains(tok) {
                score += 8;
            }
            if body_low.contains(tok) {
                score += 3;
            }
        }
        for bg in &cjk_bigrams {
            if title_low.contains(bg.as_str()) {
                score += 4;
            }
            if body_low.contains(bg.as_str()) {
                score += 2;
            }
        }
        if score > 0 {
            scored.push((score, -e.priority, e.clone()));
        }
    }

    always.sort_by_key(|e| e.priority);
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut out = Vec::new();
    for e in always {
        if out.len() >= cap {
            break;
        }
        out.push(e);
    }
    for (_, _, e) in scored {
        if out.len() >= cap {
            break;
        }
        out.push(e);
    }
    out
}

/// 将命中的知识库条目格式化为结构化 Prompt 片段（总长度限制 2600 字符，防止撑爆模型上下文；
/// 单条超长权威知识按剩余预算安全截断并保留 `…`，避免高优条目因单条超限导致整个知识库上下文变空）。
pub fn format_kb_context(entries: &[crate::models::KnowledgeBaseEntry]) -> String {
    const MAX_KB_CONTEXT_CHARS: usize = 2600;
    if entries.is_empty() {
        return String::new();
    }
    let mut buf = String::new();
    let mut used_chars = 0usize;
    for (idx, e) in entries.iter().enumerate() {
        let cat = if e.category.trim().is_empty() {
            String::new()
        } else {
            format!("[{}] ", e.category.trim())
        };
        let snippet = format!("{}. {}{}：{}\n", idx + 1, cat, e.title.trim(), e.content.trim());
        let snip_chars = snippet.chars().count();
        if used_chars + snip_chars <= MAX_KB_CONTEXT_CHARS {
            buf.push_str(&snippet);
            used_chars += snip_chars;
            continue;
        }
        let remain = MAX_KB_CONTEXT_CHARS.saturating_sub(used_chars);
        // 首条无论多长必须截断注入；后续条目若剩余预算 >= 80 字符也做截断保留，否则停止追加
        if buf.is_empty() || remain >= 80 {
            let take_n = remain.saturating_sub(1);
            let clipped: String = snippet.chars().take(take_n).collect();
            buf.push_str(clipped.trim_end());
            buf.push('…');
        }
        break;
    }
    buf.trim().to_string()
}

/// 构造 OpenAI 兼容自动回复消息数组：保留最近 8 轮对话，若末尾已是同一条客户超长消息（>500 字符）则直接升级至 1000 字符上限而非重复追加。
pub(crate) fn build_ai_reply_messages(
    sys_content: String,
    history: &[(bool, String)],
    latest_message: &str,
) -> Vec<serde_json::Value> {
    let mut messages = vec![json!({ "role": "system", "content": sys_content })];
    let recent: Vec<&(bool, String)> = history
        .iter()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let latest_raw = latest_message.trim();
    let latest_trimmed: String = latest_raw.chars().take(1000).collect();

    let last_non_empty_idx = recent.iter().rposition(|(_, b)| !b.trim().is_empty());
    let mut latest_merged = false;

    for (idx, (outgoing, body)) in recent.iter().enumerate() {
        let raw = body.trim();
        if raw.is_empty() {
            continue;
        }
        let is_same_as_latest = last_non_empty_idx == Some(idx)
            && !*outgoing
            && !latest_raw.is_empty()
            && (raw == latest_raw || raw == latest_trimmed);
        let content: String = if is_same_as_latest {
            latest_merged = true;
            latest_trimmed.clone()
        } else {
            raw.chars().take(500).collect()
        };
        messages.push(json!({
            "role": if *outgoing { "assistant" } else { "user" },
            "content": content
        }));
    }
    if !latest_merged && !latest_trimmed.is_empty() {
        messages.push(json!({ "role": "user", "content": latest_trimmed }));
    }
    messages
}

/// 借助系统设置中配置的 OpenAI 兼容大模型生成拟人私聊自动回复（结合最近对话上下文、单规则指令与企业共享知识库 FAQ）。
pub async fn generate_ai_auto_reply(
    settings: &AppSettings,
    rule_prompt: &str,
    kb_context: &str,
    history: &[(bool, String)],
    sender_name: &str,
    latest_message: &str,
) -> AppResult<String> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request("系统设置未启用 AI / 翻译大模型引擎"));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request(
            "AI 智能回复需在系统设置中选择 OpenAI 兼容协议（DeepL 仅支持翻译）",
        ));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("翻译 / AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let custom_prompt: String = rule_prompt.trim().chars().take(3000).collect();
    let kb_trimmed: String = kb_context.trim().chars().take(2600).collect();
    let safe_sender = sanitize_prompt_name(sender_name);
    let mut sys_parts = vec![format!(
        "你是一名专业友好的 Telegram 人工客服。当前客户称呼：{safe_sender}。请使用与客户相同的语言进行简洁、自然的纯文本回复（不要暴露你是 AI 模型，不要编造未在知识库中出现的价格、优惠或链接）。"
    )];
    if !kb_trimmed.is_empty() {
        sys_parts.push(format!("【企业权威产品知识库 / FAQ（请优先严格遵循）】\n{kb_trimmed}"));
    }
    if !custom_prompt.is_empty() {
        sys_parts.push(format!("【当前场景回复要求】\n{custom_prompt}"));
    }
    let sys_content = sys_parts.join("\n\n");
    let messages = build_ai_reply_messages(sys_content, history, latest_message);

    let payload = json!({
        "model": model,
        "temperature": 0.5,
        "max_tokens": 400,
        "messages": messages,
    });

    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(18), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 回复接口超时 (18s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 回复请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 120).await;
        return Err(AppError::bad_request(format!("AI 回复 HTTP {code}: {snippet}")));
    }
    let val = read_bounded_json(resp, "AI 回复响应", 15).await?;
    let reply = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 接口未返回有效回复正文"))?;
    Ok(reply.chars().take(2000).collect())
}

/// 从带前后说明文字的文本中扫描提取从 `offset` 起的下一个括号配对平衡的 JSON 数组片段及结束偏移
/// （防止前文含 `[3套]`、孤立未闭合 `[` 或尾注含 `[1]` 干扰提取）。
fn extract_balanced_json_array_from(s: &str, mut offset: usize) -> Option<(&str, usize)> {
    for _ in 0..16 {
        let tail = s.get(offset..)?;
        let start = offset + tail.find('[')?;
        let mut depth = 0usize;
        let mut in_str = false;
        let mut escape = false;
        for (rel, ch) in s[start..].char_indices() {
            if in_str {
                if escape {
                    escape = false;
                } else if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                '"' => in_str = true,
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let end = start + rel + 1;
                        return Some((&s[start..end], end));
                    }
                }
                _ => {}
            }
        }
        // 前文存在未闭合的孤立 `[`：跳过该字符继续探测后续真正成对的 JSON 数组
        offset = start + 1;
    }
    None
}

/// 剥离大模型输出外层的 Markdown 代码围栏（兼容 ```json / ```JSON / ```Json / ```text / 裸 ``` 等大小写与语言标记）。
fn strip_markdown_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(after_open) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let inner = if let Some(nl) = after_open.find('\n') {
        let lang = after_open[..nl].trim();
        // 仅当首行是纯语言标识符（如 json / Json / text / markdown）或为空时剥离首行，避免误伤单行 JSON
        if lang.is_empty()
            || lang
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+'))
        {
            &after_open[nl + 1..]
        } else {
            after_open
        }
    } else if after_open
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("json"))
        && after_open
            .get(4..)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_whitespace() || matches!(c, '[' | '{')))
    {
        &after_open[4..]
    } else {
        after_open
    };
    inner.trim().trim_end_matches("```").trim()
}

/// 剥离常见列表编号前缀（如 `1. `、`10. `、`1) `、`1、`、`- `、`* `），安全按 UTF-8 字符边界切片。
fn strip_list_item_prefix(raw: &str) -> &str {
    let s = raw.trim();
    if let Some(rest) = s
        .strip_prefix("- ")
        .or_else(|| s.strip_prefix("* "))
        .or_else(|| s.strip_prefix("• "))
    {
        return rest.trim();
    }
    let digit_end = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=3).contains(&digit_end) {
        let after_digits = &s[digit_end..];
        if let Some(rest) = after_digits
            .strip_prefix(". ")
            .or_else(|| after_digits.strip_prefix(") "))
            .or_else(|| after_digits.strip_prefix(": "))
            .or_else(|| after_digits.strip_prefix('、'))
            .or_else(|| after_digits.strip_prefix('．'))
        {
            return rest.trim();
        }
    }
    s
}

/// 解析大模型返回的营销多变体文案（兼容标准 JSON 数组、JSON 对象包装如 `{"variants":[...]}`、Markdown 代码块包裹、尾注含 `[1]` 或 `---` / 编号分隔文本）。
pub fn parse_ai_variants_response(raw: &str, max_count: usize) -> Vec<String> {
    let cap = max_count.clamp(1, 6);
    let cleaned_think = strip_reasoning_think_blocks(raw);
    let trimmed = cleaned_think.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    // 1. 尝试直接或剥离任意大小写 Markdown 代码围栏后按 JSON 数组或对象包装数组解析
    let stripped = strip_markdown_code_fence(trimmed);
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let collect_strings = |arr: &[serde_json::Value],
                           out: &mut Vec<String>,
                           seen: &mut std::collections::HashSet<String>| {
        for item in arr {
            if let Some(s) = item.as_str() {
                let clean: String = s.trim().chars().take(2000).collect();
                if !clean.is_empty() && seen.insert(clean.clone()) {
                    out.push(clean);
                    if out.len() >= cap {
                        break;
                    }
                }
            }
        }
    };
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(stripped) {
        if let Some(arr) = val.as_array() {
            collect_strings(arr, &mut out, &mut seen);
        } else if let Some(obj) = val.as_object() {
            for v in obj.values() {
                if let Some(arr) = v.as_array() {
                    collect_strings(arr, &mut out, &mut seen);
                    if !out.is_empty() {
                        break;
                    }
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    let mut scan_offset = 0usize;
    for _ in 0..16 {
        let Some((arr_slice, next_offset)) = extract_balanced_json_array_from(stripped, scan_offset)
        else {
            break;
        };
        if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(arr_slice) {
            collect_strings(&arr, &mut out, &mut seen);
            if !out.is_empty() {
                return out;
            }
        }
        scan_offset = next_offset;
    }
    // 2. 回退：按 `---` 分隔符拆分
    let parts: Vec<&str> = if stripped.contains("\n---") {
        stripped.split("\n---").collect()
    } else {
        stripped.split("\n\n").collect()
    };
    for p in parts {
        let s = strip_list_item_prefix(p);
        let clean: String = s.trim_matches('"').trim().chars().take(2000).collect();
        if !clean.is_empty() && seen.insert(clean.clone()) {
            out.push(clean);
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

/// 借助 OpenAI 兼容大模型将单条营销/私信原始文案一键改写为多套防重复风控的自然表达变体。
pub async fn generate_copy_variants(
    settings: &AppSettings,
    source_text: &str,
    count: usize,
    scene: &str,
) -> AppResult<Vec<String>> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request(
            "请先在「系统设置 → AI 大模型与多语翻译引擎」中开启并配置 OpenAI 兼容接口",
        ));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request(
            "AI 文案改写需在系统设置中选择 OpenAI 兼容协议（DeepL 仅支持翻译）",
        ));
    }
    let src: String = source_text.trim().chars().take(2000).collect();
    if src.is_empty() {
        return Err(AppError::bad_request("请先填写原始主文案后再使用 AI 扩写变体"));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("翻译 / AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let n = count.clamp(2, 5);
    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let scene_label = if scene == "direct" {
        "一对一私信沟通"
    } else {
        "Telegram 群组广播推广"
    };
    let sys_prompt = format!(
        "你是资深 Telegram 运营文案专家，擅长将一条{scene_label}文案改写为 {n} 套高度自然、措辞和句式明显不同、但核心卖点与原语种完全一致的备选文案，以规避平台重复文本风控。\n\
        硬性要求：\n\
        1. 保留原文中的链接、@用户名、价格数字以及 {{{{name}}}} / {{{{group_title}}}} / {{{{keyword}}}} / {{{{date}}}} / {{{{time}}}} 等占位变量不变；\n\
        2. 每条变体均用不同开场白和句式表达，不要机械替换同义词；\n\
        3. 仅输出标准 JSON 字符串数组（例如 [\"变体1\", \"变体2\", ...]），不要包含解释或 Markdown 标题。"
    );

    let payload = json!({
        "model": model,
        "temperature": 0.75,
        "max_tokens": 1200,
        "messages": [
            { "role": "system", "content": sys_prompt },
            { "role": "user", "content": src }
        ]
    });

    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(24), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 文案扩写超时 (24s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 接口请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 160).await;
        return Err(AppError::bad_request(format!("AI 接口返回 HTTP {code}: {snippet}")));
    }
    let val = read_bounded_json(resp, "AI 响应", 15).await?;
    let content = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 接口未返回有效变体内容"))?;
    let variants = parse_ai_variants_response(&content, n);
    if variants.is_empty() {
        return Err(AppError::bad_request("未能从 AI 响应中解析出有效文案变体，请重试"));
    }
    Ok(variants)
}

/// 纯函数：清洗 AI 生成的暖群话术并与现有话术池去重（忽略大小写/空白/标点），返回去重后的新增短句列表。
pub(crate) fn merge_generated_engage_scripts(
    existing: &[String],
    generated: &[String],
    max_new: usize,
) -> Vec<String> {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation() && !"，。！？、；：“”‘’（）【】《》".contains(*c))
            .flat_map(|c| c.to_lowercase())
            .collect()
    };
    let mut seen: std::collections::HashSet<String> = existing
        .iter()
        .map(|s| norm(s))
        .filter(|k| !k.is_empty())
        .collect();
    let mut out = Vec::new();
    for raw in generated {
        let cleaned = raw
            .trim()
            .trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | '、' | ')' | '-' | '*' | '•' | ' '))
            .trim()
            .trim_matches('"')
            .trim_matches('“')
            .trim_matches('”')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(180)
            .collect::<String>();
        if cleaned.chars().count() < 2 {
            continue;
        }
        let key = norm(&cleaned);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        out.push(cleaned);
        if out.len() >= max_new {
            break;
        }
    }
    out
}

/// 借助全局 OpenAI 兼容大模型为「活跃气氛员」角色批量扩写/生成一批口语化暖群话术（自动规避与现有话术池重复）。
pub async fn generate_role_engage_scripts(
    settings: &AppSettings,
    persona: &str,
    existing_scripts: &[String],
    count: usize,
) -> AppResult<Vec<String>> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request(
            "请先在「系统设置 → AI 大模型与多语翻译引擎」中开启并配置 OpenAI 兼容接口",
        ));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request(
            "AI 扩写暖群话术需使用 OpenAI 兼容协议（DeepL 仅支持翻译）",
        ));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("翻译 / AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let n = count.clamp(3, 15);
    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let clean_persona: String = persona.trim().chars().take(600).collect();
    let persona_desc = if clean_persona.is_empty() {
        "热情友善、说话自然的普通群友，偶尔抛话题或附和讨论，不发硬广".to_string()
    } else {
        clean_persona
    };
    let existing_sample: String = existing_scripts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .take(25)
        .collect::<Vec<_>>()
        .join("\n");
    let user_prompt = if existing_sample.is_empty() {
        format!("请根据人设「{persona_desc}」，生成 {n} 条自然口语化的 Telegram 群聊暖场/互动短句。")
    } else {
        format!(
            "角色人设：{persona_desc}\n\n已有话术池（请勿重复以下意思与句式）：\n{existing_sample}\n\n请新生成 {n} 条风格一致但句式和话题全新的暖群短句。"
        )
    };
    let sys_prompt = format!(
        "你是资深 Telegram 社群运营专家，负责为「群活跃气氛员」编写高度拟人、自然口语化的群聊短句。\n\
        硬性要求：\n\
        1. 每条控制在 6–40 个字之间，像真实群友随口聊天（可适度使用 Spintax 如 {{早安|上午好}} 或 1 个常见 Emoji），禁止官腔、禁止推销硬广；\n\
        2. 覆盖不同场景（开场问候、抛轻松话题、回应点赞、行业/日常闲聊过渡）；\n\
        3. 绝不与用户提供的已有话术重复；\n\
        4. 仅输出标准 JSON 字符串数组（例如 [\"短句1\", \"短句2\", ...]），不要输出编号、解释或 Markdown 代码块以外的文字。"
    );

    let payload = json!({
        "model": model,
        "temperature": 0.85,
        "max_tokens": 1200,
        "messages": [
            { "role": "system", "content": sys_prompt },
            { "role": "user", "content": user_prompt }
        ]
    });

    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(24), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 扩写暖群话术超时 (24s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 接口请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 160).await;
        return Err(AppError::bad_request(format!("AI 接口返回 HTTP {code}: {snippet}")));
    }
    let val = read_bounded_json(resp, "AI 响应", 15).await?;
    let content = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 接口未返回有效暖群话术"))?;
    let raw_list = parse_ai_variants_response(&content, n + 4);
    let merged = merge_generated_engage_scripts(existing_scripts, &raw_list, n);
    if merged.is_empty() {
        return Err(AppError::bad_request(
            "AI 生成的话术与现有池全部重复或解析为空，请调整人设后重试",
        ));
    }
    Ok(merged)
}

/// 生成「每日运营战报」标题与正文（汇总今日群发/私信/加群成效、CRM 漏斗、号池健康、代理池风险与客服工作量）。
pub fn build_daily_digest_report(storage: &Storage) -> AppResult<(String, String)> {
    let now = chrono::Local::now();
    let today_str = now.format("%Y-%m-%d").to_string();
    let accounts = storage.list_accounts()?;
    let presets = storage.list_target_presets().unwrap_or_default();
    let analytics = storage.compute_dashboard_analytics(1, &accounts, &presets)?;
    let funnel = storage.lead_funnel_stats().unwrap_or_default();
    let proxies = storage.list_proxy_pool().unwrap_or_default();
    let dialog_notes = storage.list_dialog_notes(None).unwrap_or_default();
    let due_follow_ups = crate::scheduler::find_due_dialog_follow_ups(
        &dialog_notes,
        now.naive_local(),
        &std::collections::HashSet::new(),
    );

    let total_acc = accounts.len();
    let valid_acc = accounts.iter().filter(|a| a.status == "可用").count();
    let restricted_acc = accounts
        .iter()
        .filter(|a| {
            !matches!(a.status.as_str(), "登录失效" | "疑似冻结")
                && crate::models::is_restricted_account_status(&a.restriction_status)
        })
        .count();
    let invalid_acc = accounts
        .iter()
        .filter(|a| a.status == "登录失效" || a.status == "疑似冻结")
        .count();
    let frozen_acc = accounts
        .iter()
        .filter(|a| a.status == "疑似冻结")
        .count();

    let (day_total, day_ok, day_fail) = analytics
        .daily_stats
        .last()
        .map(|d| (d.total, d.succeeded, d.failed))
        .unwrap_or((0, 0, 0));
    let ok_rate = if day_total > 0 {
        ((day_ok as f64 / day_total as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    let today_direct_sum: usize = analytics.today_quotas.iter().map(|q| q.direct_sent).sum();
    let today_bc_sum: usize = analytics.today_quotas.iter().map(|q| q.broadcast_sent).sum();
    let today_join_sum: usize = analytics.today_quotas.iter().map(|q| q.group_joins).sum();
    let today_invite_sum: usize = analytics.today_quotas.iter().map(|q| q.group_invites).sum();

    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "1. 今日执行概览：共 {day_total} 次（成功 {day_ok} / 失败 {day_fail}，成功率 {ok_rate:.1}%）"
    ));
    lines.push(format!(
        "   - 群发 {today_bc_sum} 条 · 私信 {today_direct_sum} 条 · 加群 {today_join_sum} 次 · 拉人 {today_invite_sum} 人"
    ));
    if !analytics.op_breakdown.is_empty() {
        let parts: Vec<String> = analytics
            .op_breakdown
            .iter()
            .map(|r| format!("{} {}/{}", r.category, r.succeeded, r.total))
            .collect();
        lines.push(format!("   - 分类明细：{}", parts.join(" | ")));
    }
    lines.push(format!(
        "2. CRM 线索漏斗：总计 {}（新线索 {} / 已触达 {} / 已回复 {} / 已转化 {}）",
        funnel.total, funnel.new_count, funnel.contacted, funnel.replied, funnel.converted
    ));
    lines.push(format!(
        "   - 回复率 {:.1}% · 转化率 {:.1}%",
        funnel.reply_rate_pct, funnel.conversion_rate_pct
    ));
    if frozen_acc > 0 {
        lines.push(format!(
            "3. 号池健康：共 {total_acc} 号（可用 {valid_acc} / 受限 {restricted_acc} / 失效 {invalid_acc}，含疑似冻结 {frozen_acc}）"
        ));
    } else {
        lines.push(format!(
            "3. 号池健康：共 {total_acc} 号（可用 {valid_acc} / 受限 {restricted_acc} / 失效 {invalid_acc}）"
        ));
    }
    let abnormal: Vec<String> = accounts
        .iter()
        .filter(|a| {
            a.status == "登录失效"
                || a.status == "疑似冻结"
                || crate::models::is_restricted_account_status(&a.restriction_status)
        })
        .take(6)
        .map(|a| {
            let tag = if a.status == "登录失效" {
                "失效"
            } else if a.status == "疑似冻结" {
                "疑似冻结"
            } else {
                a.restriction_status.as_str()
            };
            format!("{}[{}]", a.display_label(), tag)
        })
        .collect();
    if !abnormal.is_empty() {
        lines.push(format!("   - 需关注账号：{}", abnormal.join("、")));
    }

    let bad_proxies = proxies.iter().filter(|p| p.status == "failed").count();
    let overloaded_cnt = analytics.proxy_overloads.len();
    if !proxies.is_empty() || overloaded_cnt > 0 {
        lines.push(format!(
            "4. 代理风控：共 {} 个节点（故障 {} 个 / 同 IP 超载预警 {} 个）",
            proxies.len(),
            bad_proxies,
            overloaded_cnt
        ));
    }

    if !analytics.failure_reasons.is_empty() {
        let top_fails: Vec<String> = analytics
            .failure_reasons
            .iter()
            .take(3)
            .map(|f| format!("{} {}次({:.0}%)", f.reason, f.count, f.pct))
            .collect();
        lines.push(format!("5. 失败根因 Top：{}", top_fails.join(" · ")));
    }

    if !analytics.operator_workload.is_empty() {
        let top_ops: Vec<String> = analytics
            .operator_workload
            .iter()
            .take(5)
            .map(|o| format!("{}(回复{}/认领{})", o.operator, o.replies, o.claimed_dialogs))
            .collect();
        lines.push(format!("6. 团队今日活跃：{}", top_ops.join(" · ")));
    }

    if !due_follow_ups.is_empty() {
        lines.push(format!(
            "7. 待处理到期回访：{} 条（请前往「聚合收件箱 → 待回访」优先跟进）",
            due_follow_ups.len()
        ));
    }

    if !analytics.variant_roi.is_empty() {
        let top_vars: Vec<String> = analytics
            .variant_roi
            .iter()
            .take(3)
            .map(|v| {
                format!(
                    "{}(触达{}/回复{}/转化{}, {:.1}%)",
                    v.variant, v.contacted, v.replied, v.converted, v.reply_rate_pct
                )
            })
            .collect();
        lines.push(format!("8. 文案 A/B 转化 Top：{}", top_vars.join(" · ")));
    }

    // 自动回复规则累计命中与 AI 接管概况（仅统计现存规则，排除历史孤儿统计并与 Prometheus 指标对齐）
    let ar_stats = crate::tasks::workers::load_auto_reply_rule_stats(storage);
    let rules = storage.list_auto_reply_rules().unwrap_or_default();
    let valid_rule_ids: std::collections::HashSet<&str> =
        rules.iter().map(|r| r.id.as_str()).collect();
    let (ar_total_hits, ar_ai_hits, ar_group_hits) = ar_stats
        .iter()
        .filter(|(rid, _)| valid_rule_ids.contains(rid.as_str()))
        .fold((0u64, 0u64, 0u64), |acc, (_, s)| {
            (
                acc.0.saturating_add(s.hit_count),
                acc.1.saturating_add(s.ai_hit_count),
                acc.2.saturating_add(s.group_hit_count),
            )
        });
    if ar_total_hits > 0 {
        let top_rule_hint = rules
            .iter()
            .filter_map(|r| ar_stats.get(&r.id).filter(|s| s.hit_count > 0).map(|s| (r.name.as_str(), s.hit_count)))
            .max_by_key(|(_, cnt)| *cnt)
            .map(|(name, cnt)| format!("，最热规则「{name}」{cnt} 次"))
            .unwrap_or_default();
        lines.push(format!(
            "9. 自动回复累计成效：共命中 {ar_total_hits} 次（AI 拟稿 {ar_ai_hits} / 群答疑 {ar_group_hits}{top_rule_hint}）"
        ));
    }

    // 号池养号孵化进度汇总
    let wu_map = storage.list_warmup_runs();
    let warmed_accounts = accounts
        .iter()
        .filter(|a| wu_map.get(&a.id).copied().unwrap_or(0) > 0)
        .count();
    let wu_total_runs: u64 = accounts
        .iter()
        .fold(0u64, |acc, a| {
            acc.saturating_add(wu_map.get(&a.id).copied().unwrap_or(0) as u64)
        });
    if wu_total_runs > 0 {
        lines.push(format!(
            "10. 号池养号孵化：已养号 {warmed_accounts}/{total_acc} 个，累计成功 {wu_total_runs} 次"
        ));
    }

    // 多 Bot 矩阵运行概况、活跃订阅规模、累计交互量与今日新增增长（单次全表聚合，避免 N+1 查询）
    let managed_bots = storage.list_managed_bots().unwrap_or_default();
    if !managed_bots.is_empty() {
        let total_bots = managed_bots.len();
        let online_bots = managed_bots.iter().filter(|b| b.status == "正常").count();
        let err_bots = managed_bots
            .iter()
            .filter(|b| matches!(b.status.as_str(), "Token异常" | "连接异常"))
            .count();
        let polling_bots = managed_bots
            .iter()
            .filter(|b| {
                b.polling_enabled
                    && !b.token.trim().is_empty()
                    && b.status != "Token异常"
                    && b.webhook_url.trim().is_empty()
            })
            .count();
        let webhook_bots = managed_bots
            .iter()
            .filter(|b| !b.webhook_url.trim().is_empty() && b.status != "Token异常")
            .count();
        let total_received: u64 = managed_bots
            .iter()
            .fold(0u64, |acc, b| acc.saturating_add(b.total_received));
        let total_sent: u64 = managed_bots
            .iter()
            .fold(0u64, |acc, b| acc.saturating_add(b.total_sent));

        let all_subs = storage.list_all_bot_subscribers().unwrap_or_default();
        let mut subs_by_bot: std::collections::HashMap<String, (usize, usize, usize)> =
            std::collections::HashMap::with_capacity(managed_bots.len());
        for s in &all_subs {
            let entry = subs_by_bot.entry(s.bot_id.clone()).or_insert((0, 0, 0));
            entry.0 += 1;
            if !s.blocked {
                entry.1 += 1;
            }
            if s.first_seen_at.starts_with(&today_str) {
                entry.2 += 1;
            }
        }

        let mut total_subs = 0usize;
        let mut active_subs = 0usize;
        let mut today_new_subs = 0usize;
        let mut top_bot_label = String::new();
        let mut top_bot_active = 0usize;
        for b in &managed_bots {
            let (cnt, act, new_today) = subs_by_bot.get(&b.id).copied().unwrap_or((0, 0, 0));
            total_subs += cnt;
            active_subs += act;
            today_new_subs += new_today;
            if act > top_bot_active {
                top_bot_active = act;
                top_bot_label = b.display_label();
            }
        }
        let mut bot_line = format!(
            "11. 多 Bot 矩阵：共 {total_bots} 个（正常 {online_bots} / 异常 {err_bots} · 长轮询 {polling_bots} / Webhook {webhook_bots}），订阅 {active_subs}/{total_subs} 活跃，今日新增 +{today_new_subs}"
        );
        if total_received > 0 || total_sent > 0 {
            bot_line.push_str(&format!("，累计收 {total_received} / 发 {total_sent}"));
        }
        if !top_bot_label.is_empty() {
            bot_line.push_str(&format!("，主力 Bot「{top_bot_label}」({top_bot_active} 活跃)"));
        }
        let all_bot_ids: std::collections::HashSet<&str> =
            managed_bots.iter().map(|b| b.id.as_str()).collect();
        let bot_unread = storage.count_bot_chat_unread_for_bots(&all_bot_ids);
        if bot_unread > 0 {
            bot_line.push_str(&format!("，待回未读客服 {bot_unread} 条"));
        }
        lines.push(bot_line);
    }

    // 账号角色矩阵值守概况与待审日报草稿提醒（无角色时零噪音隐藏，保持基线战报简洁）
    let account_roles = storage.list_account_roles().unwrap_or_default();
    if !account_roles.is_empty() {
        let total_roles = account_roles.len();
        let scheduled_roles = account_roles
            .iter()
            .filter(|r| r.enabled && r.schedule_enabled)
            .count();
        let today_ran = account_roles
            .iter()
            .filter(|r| r.last_run_at.starts_with(&today_str))
            .count();
        let pending_drafts = storage
            .list_role_digest_drafts()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.status == "pending")
            .count();
        let mut role_line = format!(
            "12. 账号角色矩阵：共 {total_roles} 套（定时值守 {scheduled_roles} 套 · 今日已触发 {today_ran} 套）"
        );
        if pending_drafts > 0 {
            role_line.push_str(&format!("，待审核日报草稿 {pending_drafts} 份"));
        }
        lines.push(role_line);
    }

    // 全渠道社媒客服收件箱与筛号留存概况（零常态噪音：仅接入后才展示）
    let omni_inboxes = storage.list_omni_inboxes().unwrap_or_default();
    if !omni_inboxes.is_empty() {
        let omni_total = omni_inboxes.len();
        let omni_err = omni_inboxes
            .iter()
            .filter(|i| i.enabled && i.is_error_status())
            .count();
        let omni_ok = omni_inboxes
            .iter()
            .filter(|i| i.enabled && !i.is_error_status())
            .count();
        let omni_convs_all = storage.list_omni_conversations().unwrap_or_default();
        let mut omni_open = 0usize;
        let mut omni_unass = 0usize;
        let mut omni_unread = 0u64;
        let mut csat_sum = 0u64;
        let mut csat_cnt = 0usize;
        for c in &omni_convs_all {
            omni_unread = omni_unread.saturating_add(u64::from(c.unread_count));
            if c.status == "open" {
                omni_open += 1;
                if c.assignee.trim().is_empty() {
                    omni_unass += 1;
                }
            }
            if let Some(r) = c.csat_rating {
                if (1..=5).contains(&r) {
                    csat_sum += u64::from(r);
                    csat_cnt += 1;
                }
            }
        }
        let omni_sla_overdue = crate::scheduler::find_overdue_omni_conversations(
            &omni_convs_all,
            chrono::Local::now().naive_local(),
            30,
            &std::collections::HashSet::new(),
        )
        .len();
        let mut omni_line = format!(
            "13. 全渠道社媒客服：共 {omni_total} 个渠道（在线 {omni_ok} / 异常 {omni_err}），待处理 {omni_open} · 未认领 {omni_unass} · 未读 {omni_unread}"
        );
        if omni_sla_overdue > 0 {
            omni_line.push_str(&format!(" · 超30m未回 {omni_sla_overdue}"));
        }
        if csat_cnt > 0 {
            let avg = ((csat_sum as f64) / (csat_cnt as f64) * 10.0).round() / 10.0;
            omni_line.push_str(&format!(" · CSAT {avg:.1}/5 ({csat_cnt}评)"));
        }
        lines.push(omni_line);
    }
    let all_pr_results = storage
        .list_all_phone_resolve_results()
        .unwrap_or_default();
    if !all_pr_results.is_empty() {
        let mut pr_checked = 0usize;
        let mut pr_matched = 0usize;
        let mut pr_with_u = 0usize;
        for rows in all_pr_results.values() {
            pr_checked += rows.len();
            for r in rows {
                if r.status == "matched" {
                    pr_matched += 1;
                    if !r.username.trim().is_empty() {
                        pr_with_u += 1;
                    }
                }
            }
        }
        if pr_checked > 0 {
            let pct = ((pr_matched as f64) * 1000.0 / (pr_checked as f64)).round() / 10.0;
            lines.push(format!(
                "14. 手机号筛号留存：已检测 {pr_checked} 个号码，命中 TG {pr_matched} 个（命中率 {pct:.1}%，含 @用户名 {pr_with_u} 个）"
            ));
        }
    }

    // 实时盲区雷达（未命中高频私信问题 + 7×24 频道搬运报错 + 配额触顶 + 冷却高意向线索 + 跨模块禁言拒发群）
    let unmatched_high_freq = storage
        .list_auto_reply_unmatched()
        .unwrap_or_default()
        .into_iter()
        .filter(|u| u.hit_count >= 3)
        .count();
    let broken_relay_sources = storage
        .list_relay_source_health()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.consecutive_errors >= 2)
        .count();
    let now_local = chrono::Local::now().naive_local();
    let settings = storage.get_settings().unwrap_or_default();
    let today_quotas = storage
        .get_daily_quotas_for_day(&today_str)
        .unwrap_or_default();
    let quota_exhausted_accounts = crate::api::system::count_quota_exhausted_accounts(
        &accounts,
        &today_quotas,
        &settings,
        now_local,
    );
    let cooling_hot_leads = crate::scheduler::select_due_silent_lead_targets_with_options(
        storage,
        48,
        100,
        "",
        1000,
        65,
        true,
        "intent_desc",
        now_local,
    )
    .len();
    let wb_entries = storage.get_engage_write_blocks();
    let wb_pairs = wb_entries.len();
    let wb_groups: std::collections::HashSet<i64> = wb_entries.keys().map(|(_, gid)| *gid).collect();
    let all_scheds_digest = storage.list_scheduled_jobs().unwrap_or_default();
    let circuit_broken_schedules = all_scheds_digest
        .iter()
        .filter(|j| !j.enabled && j.last_status.contains("自动熔断暂停"))
        .count();
    let degraded_role_sources: usize = storage
        .list_all_role_source_health()
        .unwrap_or_default()
        .values()
        .flat_map(|v| v.iter())
        .filter(|r| r.consecutive_failures >= 2)
        .count();
    let depleted_standby = crate::api::system::detect_depleted_standby_pools(
        &accounts,
        &all_scheds_digest,
        &storage.list_relay_presets().unwrap_or_default(),
        &storage.list_tasks(None).unwrap_or_default(),
        &account_roles,
    );
    let role_membership_gaps =
        crate::api::system::count_role_membership_gaps(storage, &accounts, &account_roles);
    if unmatched_high_freq > 0
        || broken_relay_sources > 0
        || quota_exhausted_accounts > 0
        || cooling_hot_leads > 0
        || !wb_groups.is_empty()
        || !depleted_standby.is_empty()
        || role_membership_gaps > 0
        || circuit_broken_schedules > 0
        || degraded_role_sources > 0
    {
        let mut alerts = Vec::new();
        if unmatched_high_freq > 0 {
            alerts.push(format!("高频未命中私信盲区 {unmatched_high_freq} 类"));
        }
        if broken_relay_sources > 0 {
            alerts.push(format!("7×24 搬运连续报错监听源 {broken_relay_sources} 个"));
        }
        if quota_exhausted_accounts > 0 {
            alerts.push(format!("今日安全配额触顶账号 {quota_exhausted_accounts} 个"));
        }
        if cooling_hot_leads > 0 {
            alerts.push(format!("超48h冷却高意向线索 {cooling_hot_leads} 条"));
        }
        if !wb_groups.is_empty() {
            alerts.push(format!(
                "近7日禁言拒发群 {} 个({wb_pairs}对)",
                wb_groups.len()
            ));
        }
        if !depleted_standby.is_empty() {
            let tags_preview = depleted_standby
                .iter()
                .take(3)
                .map(|(t, _)| format!("#{t}"))
                .collect::<Vec<_>>()
                .join(",");
            alerts.push(format!(
                "枯竭热备池 {} 个({tags_preview})",
                depleted_standby.len()
            ));
        }
        if role_membership_gaps > 0 {
            alerts.push(format!("角色缺群 {role_membership_gaps} 处"));
        }
        if circuit_broken_schedules > 0 {
            alerts.push(format!("定时熔断暂停 {circuit_broken_schedules} 条"));
        }
        if degraded_role_sources > 0 {
            alerts.push(format!("收集员降级源 {degraded_role_sources} 个"));
        }
        lines.push(format!("⚠️ 运维盲区提醒：{}", alerts.join(" · ")));
    }
    if let Some(patrol) = storage
        .get_meta_value(crate::api::system::proxies::PROXY_PATROL_LAST_SUMMARY_META_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .filter(|v| v.is_object())
    {
        let checked_at = patrol["checked_at"].as_str().unwrap_or("");
        let fail_cnt = patrol["fail_count"].as_u64().unwrap_or(0);
        let migrated = patrol["migrated_accounts"].as_u64().unwrap_or(0);
        if checked_at.starts_with(&today_str) || fail_cnt > 0 || migrated > 0 {
            lines.push(format!(
                "🛡️ 代理池巡检自愈：健康 {}/{} · 失联 {} · 自动热迁 {} 号 ({})",
                patrol["ok_count"].as_u64().unwrap_or(0),
                patrol["total"].as_u64().unwrap_or(0),
                fail_cnt,
                migrated,
                if checked_at.is_empty() { "-" } else { checked_at },
            ));
        }
    }

    let title = format!("每日运营战报 ({today_str})");
    Ok((title, lines.join("\n")))
}

/// 借助系统设置的 OpenAI 兼容模型对频道搬运原文做 AI 洗稿或跨语种改写。
pub async fn rewrite_relay_text_with_ai(
    settings: &AppSettings,
    raw_text: &str,
    instruction: &str,
) -> AppResult<String> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request("未开启 AI 大模型引擎"));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request("频道 AI 洗稿需使用 OpenAI 兼容协议"));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("翻译 / AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let src: String = raw_text.trim().chars().take(3200).collect();
    if src.is_empty() {
        return Ok(String::new());
    }
    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let custom: String = instruction.trim().chars().take(1200).collect();
    let sys_prompt = if custom.is_empty() {
        "你是专业的 Telegram 频道内容编辑。请将原文自然洗稿改写为更清晰、紧凑、原创度更高的风格，保留核心事实与关键数据，去除冗余水印词，仅输出改写后的正文。".to_string()
    } else {
        format!(
            "你是专业的 Telegram 频道内容编辑。请严格按以下要求改写或翻译原文，仅输出最终可直接发布的正文，不要添加多余解释：\n{custom}"
        )
    };
    let payload = json!({
        "model": model,
        "temperature": 0.55,
        "max_tokens": 1200,
        "messages": [
            { "role": "system", "content": sys_prompt },
            { "role": "user", "content": src }
        ]
    });
    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(24), req.send())
        .await
        .map_err(|_| AppError::bad_request("频道 AI 洗稿超时 (24s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 洗稿请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 120).await;
        return Err(AppError::bad_request(format!("AI 洗稿 HTTP {code}: {snippet}")));
    }
    let val = read_bounded_json(resp, "AI 洗稿响应", 15).await?;
    let out = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 洗稿未返回正文"))?;
    Ok(out.chars().take(3800).collect())
}

/// AI 批量生成的 Telegram 账号拟真人设条目（姓名 + <=70 字符简介）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AiPersonaItem {
    pub first_name: String,
    pub last_name: String,
    pub about: String,
}

fn sanitize_single_line_field(raw: &str, max_utf16: usize) -> String {
    let collapsed: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let joined = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::telegram::parser::truncate_telegram_text(&joined, max_utf16).into_owned()
}

/// 解析大模型输出的拟真人设池（支持 JSON 数组、对象包裹数组、Markdown 代码围栏及 `First | Last | Bio` 降级格式），
/// 自动去重并按 Telegram 规范截断 `first_name`/`last_name`（<=64）和 `about`（<=70）。
pub fn parse_ai_personas_response(raw: &str, max_count: usize) -> Vec<AiPersonaItem> {
    let cap = max_count.clamp(1, 30);
    let cleaned_think = strip_reasoning_think_blocks(raw);
    let trimmed = cleaned_think.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let stripped = strip_markdown_code_fence(trimmed);
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let push_item = |first: &str,
                     last: &str,
                     about: &str,
                     out: &mut Vec<AiPersonaItem>,
                     seen: &mut std::collections::HashSet<String>| {
        if out.len() >= cap {
            return;
        }
        let mut fn_clean = sanitize_single_line_field(first, 64);
        let mut ln_clean = sanitize_single_line_field(last, 64);
        if fn_clean.is_empty() && !ln_clean.is_empty() {
            fn_clean = ln_clean;
            ln_clean = String::new();
        }
        if fn_clean.is_empty() {
            return;
        }
        let about_clean = sanitize_single_line_field(about, 70);
        let key = format!(
            "{}\u{1f}{}",
            fn_clean.to_lowercase(),
            ln_clean.to_lowercase()
        );
        if seen.insert(key) {
            out.push(AiPersonaItem {
                first_name: fn_clean,
                last_name: ln_clean,
                about: about_clean,
            });
        }
    };

    let collect_arr = |arr: &[serde_json::Value],
                       out: &mut Vec<AiPersonaItem>,
                       seen: &mut std::collections::HashSet<String>| {
        for item in arr {
            if out.len() >= cap {
                break;
            }
            if let Some(obj) = item.as_object() {
                let first_opt = obj
                    .get("first_name")
                    .or_else(|| obj.get("firstName"))
                    .or_else(|| obj.get("first"))
                    .and_then(|v| v.as_str());
                let last_opt = obj
                    .get("last_name")
                    .or_else(|| obj.get("lastName"))
                    .or_else(|| obj.get("last"))
                    .and_then(|v| v.as_str());
                let about_str = obj
                    .get("about")
                    .or_else(|| obj.get("bio"))
                    .or_else(|| obj.get("intro"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if let Some(f) = first_opt {
                    push_item(f, last_opt.unwrap_or(""), about_str, out, seen);
                } else if let Some(full) = obj.get("name").and_then(|v| v.as_str()) {
                    let parts: Vec<&str> = full.split_whitespace().collect();
                    if parts.len() >= 2 {
                        push_item(parts[0], &parts[1..].join(" "), about_str, out, seen);
                    } else if let Some(only) = parts.first() {
                        push_item(only, "", about_str, out, seen);
                    }
                }
            }
        }
    };

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(stripped) {
        if let Some(arr) = val.as_array() {
            collect_arr(arr, &mut out, &mut seen);
        } else if let Some(obj) = val.as_object() {
            for v in obj.values() {
                if let Some(arr) = v.as_array() {
                    collect_arr(arr, &mut out, &mut seen);
                    if !out.is_empty() {
                        break;
                    }
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    let mut scan_offset = 0usize;
    for _ in 0..16 {
        let Some((arr_slice, next_offset)) = extract_balanced_json_array_from(stripped, scan_offset)
        else {
            break;
        };
        scan_offset = next_offset;
        if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(arr_slice)
        {
            collect_arr(&arr, &mut out, &mut seen);
            if !out.is_empty() {
                return out;
            }
        }
    }

    // 兜底：兼容 `First | Last | Bio` 或 `Full Name | Bio` 逐行文本
    for raw_line in stripped.lines() {
        if out.len() >= cap {
            break;
        }
        let line = strip_list_item_prefix(raw_line);
        if !line.contains('|') {
            continue;
        }
        let parts: Vec<&str> = line.split('|').map(str::trim).collect();
        if parts.len() >= 3 {
            push_item(parts[0], parts[1], parts[2], &mut out, &mut seen);
        } else if parts.len() == 2 {
            let names: Vec<&str> = parts[0].split_whitespace().collect();
            if names.len() >= 2 {
                push_item(names[0], &names[1..].join(" "), parts[1], &mut out, &mut seen);
            } else if let Some(only) = names.first() {
                push_item(only, "", parts[1], &mut out, &mut seen);
            }
        }
    }
    out
}

/// 借助系统设置的 OpenAI 兼容大模型批量生成差异化 Telegram 账号拟真人设池（姓名 + <=70 字符简介）。
pub async fn generate_ai_personas(
    settings: &AppSettings,
    style: &str,
    language: &str,
    count: usize,
    instruction: &str,
) -> AppResult<Vec<AiPersonaItem>> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request(
            "请先在「系统设置 → 翻译与 AI 引擎」中启用并配置 OpenAI 兼容大模型",
        ));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request(
            "AI 人设生成需使用 OpenAI 兼容协议，暂不支持 DeepL",
        ));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("翻译 / AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let cap = count.clamp(1, 30);
    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let clean_style: String = style.trim().chars().take(80).collect();
    let clean_lang: String = language.trim().chars().take(40).collect();
    let clean_inst: String = instruction.trim().chars().take(600).collect();
    let sys_prompt = format!(
        "你是 Telegram 运营矩阵人设策划助手。请生成 {cap} 个互不重复、自然真实、不像机器人的 Telegram 账号资料。\n\
        严格只输出 JSON 数组，每个元素包含 3 个字符串字段：\"first_name\"、\"last_name\"（中文或单名可留空字符串）、\"about\"。\n\
        硬性约束：\n\
        1. 每个 \"about\" 必须严格不超过 65 个字符（Telegram 简介上限 70 字符），禁止堆砌广告/外链/敏感词；\n\
        2. 风格与语气多样自然，避免流水线雷同模板；\n\
        3. 不要输出任何 Markdown 解释文字，仅返回合法 JSON 数组。"
    );
    let mut user_lines = vec![format!("生成数量：{cap}")];
    if !clean_style.is_empty() {
        user_lines.push(format!("目标人设/行业风格：{clean_style}"));
    }
    if !clean_lang.is_empty() {
        user_lines.push(format!("主要语言与地区风格：{clean_lang}"));
    }
    if !clean_inst.is_empty() {
        user_lines.push(format!("补充要求：{clean_inst}"));
    }
    let payload = json!({
        "model": model,
        "temperature": 0.85,
        "max_tokens": (cap * 75).clamp(500, 2600),
        "messages": [
            { "role": "system", "content": sys_prompt },
            { "role": "user", "content": user_lines.join("\n") }
        ]
    });
    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(28), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 人设生成超时 (28s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 人设生成请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 120).await;
        return Err(AppError::bad_request(format!(
            "AI 人设生成 HTTP {code}: {snippet}"
        )));
    }
    let val = read_bounded_json(resp, "AI 人设生成响应", 15).await?;
    let out = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 人设生成未返回内容"))?;
    let personas = parse_ai_personas_response(&out, cap);
    if personas.is_empty() {
        return Err(AppError::bad_request(
            "AI 返回结果未能解析出有效人设条目，请重试或精简提示词",
        ));
    }
    Ok(personas)
}

/// AI 从原始产品文档/报价单/SOP 自动拆解出的结构化知识库 FAQ 条目。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AiExtractedKbItem {
    pub title: String,
    pub category: String,
    pub keywords: Vec<String>,
    pub content: String,
}

/// 解析大模型输出的 FAQ JSON 数组（兼容 `<think>` 块、Markdown 代码围栏、对象包裹与字段别名），按标题去重并严格限长。
pub fn parse_ai_kb_extract_response(
    raw: &str,
    default_category: &str,
    max_count: usize,
) -> Vec<AiExtractedKbItem> {
    let cap = max_count.clamp(1, 20);
    let cleaned_think = strip_reasoning_think_blocks(raw);
    let trimmed = cleaned_think.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let stripped = strip_markdown_code_fence(trimmed);
    let fallback_cat =
        sanitize_single_line_field(default_category.trim().trim_start_matches('#'), 40);
    let mut out = Vec::new();
    let mut seen_titles = std::collections::HashSet::new();

    let collect_arr = |arr: &[serde_json::Value],
                       out: &mut Vec<AiExtractedKbItem>,
                       seen: &mut std::collections::HashSet<String>| {
        for item in arr {
            if out.len() >= cap {
                break;
            }
            let Some(obj) = item.as_object() else {
                continue;
            };
            let title_raw = obj
                .get("title")
                .or_else(|| obj.get("question"))
                .or_else(|| obj.get("q"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let content_raw = obj
                .get("content")
                .or_else(|| obj.get("answer"))
                .or_else(|| obj.get("a"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let title = sanitize_single_line_field(title_raw, 120);
            let content: String = content_raw.trim().chars().take(2000).collect();
            if title.is_empty() || content.is_empty() {
                continue;
            }
            if !seen.insert(title.to_lowercase()) {
                continue;
            }
            let cat_raw = obj
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mut category =
                sanitize_single_line_field(cat_raw.trim().trim_start_matches('#'), 40);
            if category.is_empty() {
                category = fallback_cat.clone();
            }
            let mut keywords = Vec::new();
            let mut kw_seen = std::collections::HashSet::new();
            if let Some(kw_arr) = obj.get("keywords").and_then(|v| v.as_array()) {
                for kw_v in kw_arr {
                    if let Some(s) = kw_v.as_str() {
                        let clean_kw = sanitize_single_line_field(s, 40);
                        if !clean_kw.is_empty() && kw_seen.insert(clean_kw.to_lowercase()) {
                            keywords.push(clean_kw);
                            if keywords.len() >= 10 {
                                break;
                            }
                        }
                    }
                }
            } else if let Some(kw_str) = obj.get("keywords").and_then(|v| v.as_str()) {
                for part in kw_str.split([',', '，', ';', '；', '\n']) {
                    let clean_kw = sanitize_single_line_field(part, 40);
                    if !clean_kw.is_empty() && kw_seen.insert(clean_kw.to_lowercase()) {
                        keywords.push(clean_kw);
                        if keywords.len() >= 10 {
                            break;
                        }
                    }
                }
            }
            out.push(AiExtractedKbItem {
                title,
                category,
                keywords,
                content,
            });
        }
    };

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(stripped) {
        if let Some(arr) = val.as_array() {
            collect_arr(arr, &mut out, &mut seen_titles);
        } else if let Some(obj) = val.as_object() {
            for v in obj.values() {
                if let Some(arr) = v.as_array() {
                    collect_arr(arr, &mut out, &mut seen_titles);
                    if !out.is_empty() {
                        break;
                    }
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    let mut scan_offset = 0usize;
    for _ in 0..16 {
        let Some((arr_slice, next_offset)) = extract_balanced_json_array_from(stripped, scan_offset)
        else {
            break;
        };
        scan_offset = next_offset;
        if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(arr_slice)
        {
            collect_arr(&arr, &mut out, &mut seen_titles);
            if !out.is_empty() {
                return out;
            }
        }
    }
    out
}

/// 借助系统设置的 OpenAI 兼容大模型，将原始产品说明/报价表/SOP 文本自动拆解为结构化企业知识库 FAQ 条目。
pub async fn extract_kb_entries_with_ai(
    settings: &AppSettings,
    raw_doc: &str,
    default_category: &str,
    max_count: usize,
) -> AppResult<Vec<AiExtractedKbItem>> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request(
            "请先在「系统设置 → 翻译与 AI 引擎」中启用并配置 OpenAI 兼容大模型",
        ));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request(
            "AI 文档拆解 FAQ 需使用 OpenAI 兼容协议，暂不支持 DeepL",
        ));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("翻译 / AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let cap = max_count.clamp(1, 20);
    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let doc_slice: String = raw_doc.trim().chars().take(12_000).collect();
    if doc_slice.is_empty() {
        return Err(AppError::bad_request("请提供非空的原始产品文档或 SOP 文本"));
    }
    let cat_hint = if default_category.trim().is_empty() {
        "自动归纳简洁分类名（如：报价、售后、产品、发货）".to_string()
    } else {
        format!("默认分类优先使用「{}」", default_category.trim())
    };
    let sys_prompt = format!(
        "你是企业客服知识库构建专家。请从用户提供的原始产品说明、价格表或业务文档中，提炼最多 {cap} 条高质量、可直接用于客服自动答疑的 FAQ 知识条目。\n\
        严格只输出 JSON 数组，每个元素包含 4 个字段：\n\
        - \"title\": 清晰简洁的问题/主题标题（<= 60 字）\n\
        - \"category\": 业务分类（{cat_hint}）\n\
        - \"keywords\": 字符串数组，3–6 个客户常问触发词/同义词\n\
        - \"content\": 准确、口吻专业且可直接给客服引用的标准解答正文（保留关键价格/规则/数字，不要编造文档中不存在的承诺）\n\
        不要输出多余解释，仅返回合法 JSON 数组。"
    );
    let payload = json!({
        "model": model,
        "temperature": 0.3,
        "max_tokens": (cap * 220).clamp(800, 3800),
        "messages": [
            { "role": "system", "content": sys_prompt },
            { "role": "user", "content": doc_slice }
        ]
    });
    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(32), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 文档拆解 FAQ 超时 (32s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 文档拆解请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 120).await;
        return Err(AppError::bad_request(format!(
            "AI 文档拆解 HTTP {code}: {snippet}"
        )));
    }
    let val = read_bounded_json(resp, "AI 文档拆解响应", 15).await?;
    let out = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 文档拆解未返回内容"))?;
    let items = parse_ai_kb_extract_response(&out, default_category, cap);
    if items.is_empty() {
        return Err(AppError::bad_request(
            "AI 返回结果未能解析出有效 FAQ 条目，请精简原文后重试",
        ));
    }
    Ok(items)
}

/// 出站结构化 JSON 业务事件 Webhook 投递记录（保留最近 50 条供控制台联调排错与一键重放）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WebhookDeliveryRecord {
    pub id: String,
    pub time: String,
    pub event: String,
    pub url: String,
    pub ok: bool,
    pub http_status: Option<u16>,
    pub latency_ms: u64,
    pub error: String,
    pub data: serde_json::Value,
    /// 该失败记录是否已通过手动/批量重放成功补发（防止二次批量重放重复推送同一事件）。
    #[serde(default)]
    pub replayed: bool,
}

const MAX_WEBHOOK_DELIVERY_LOGS: usize = 50;

fn webhook_delivery_ring() -> &'static Mutex<std::collections::VecDeque<WebhookDeliveryRecord>> {
    static RING: OnceLock<Mutex<std::collections::VecDeque<WebhookDeliveryRecord>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(std::collections::VecDeque::with_capacity(MAX_WEBHOOK_DELIVERY_LOGS)))
}

/// 脱敏展示 URL（去除 query 参数与 Basic Auth 用户名/密码，仅保留 scheme://host[:port]/path）。
pub(crate) fn redact_webhook_url_for_log(raw: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(raw.trim()) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.to_string()
    } else {
        raw.trim().chars().take(120).collect()
    }
}

pub(crate) fn record_webhook_delivery(rec: WebhookDeliveryRecord) {
    let mut ring = webhook_delivery_ring()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if ring.len() >= MAX_WEBHOOK_DELIVERY_LOGS {
        ring.pop_back();
    }
    ring.push_front(rec);
}

/// 返回最近 50 条出站 JSON 业务事件投递流水（按时间倒序）。
pub fn list_webhook_deliveries() -> Vec<WebhookDeliveryRecord> {
    let ring = webhook_delivery_ring()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ring.iter().cloned().collect()
}

/// 按 ID 查找单条出站 JSON 业务事件投递记录（用于一键重试重放）。
pub fn get_webhook_delivery(id: &str) -> Option<WebhookDeliveryRecord> {
    let ring = webhook_delivery_ring()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ring.iter().find(|r| r.id == id).cloned()
}

/// 将指定历史失败投递记录标记为“已补发成功”，防止批量重放失败时重复投递同一事件。
pub fn mark_webhook_delivery_replayed(id: &str) -> bool {
    let mut ring = webhook_delivery_ring()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(rec) = ring.iter_mut().find(|r| r.id == id) {
        rec.replayed = true;
        true
    } else {
        false
    }
}

/// 清空内存中保留的出站 JSON 业务事件投递流水，返回实际清除条数。
pub fn clear_webhook_deliveries() -> usize {
    let mut ring = webhook_delivery_ring()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let n = ring.len();
    ring.clear();
    n
}

/// 从按时间倒序排列的投递流水中筛选“待补发失败事件”（排除已成功与已补发记录），并按发生先后顺序（旧→新）返回。
pub fn select_failed_webhook_deliveries_for_replay(
    logs: &[WebhookDeliveryRecord],
    filter_ids: &[String],
) -> Vec<WebhookDeliveryRecord> {
    let id_set: std::collections::HashSet<&str> = filter_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !filter_ids.is_empty() && id_set.is_empty() {
        return Vec::new();
    }
    let mut selected: Vec<WebhookDeliveryRecord> = logs
        .iter()
        .filter(|r| !r.ok && !r.replayed)
        .filter(|r| id_set.is_empty() || id_set.contains(r.id.as_str()))
        .take(MAX_WEBHOOK_DELIVERY_LOGS)
        .cloned()
        .collect();
    // 环状队列头部为最新记录；按原事件产生顺序（旧 → 新）依次重放，保证下游 CRM/n8n 状态流转顺序一致
    selected.reverse();
    selected
}

/// 使用 HMAC-SHA256 对出站业务事件 JSON 请求体签名，返回 `sha256=<hex>`（供 n8n / 自建 ERP / CRM 验签）。
pub fn sign_webhook_payload(secret: &str, body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    type HmacSha256 = Hmac<Sha256>;
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(body);
    let result = mac.finalize().into_bytes();
    format!("sha256={}", hex::encode(result))
}

/// 判断出站业务事件 Webhook 失败是否属于瞬态错误（网络/超时、`408`/`429`/`5xx`），适合短退避自动重试一次。
pub fn should_retry_webhook_status(http_status: Option<u16>) -> bool {
    match http_status {
        None => true,
        Some(408 | 429) => true,
        Some(code) if (500..=599).contains(&code) => true,
        _ => false,
    }
}

/// 内部单次投递实现：返回 `Ok(摘要)` 或 `Err((AppError, 可选 HTTP 状态码, 可选失败流水 ID))`。
async fn send_business_event_webhook_once(
    settings: &AppSettings,
    event: &str,
    data: serde_json::Value,
) -> Result<String, (AppError, Option<u16>, Option<String>)> {
    let url = settings.event_webhook_url.trim();
    if url.is_empty() {
        return Err((
            AppError::bad_request("请先填写外部业务事件 Webhook URL"),
            Some(400),
            None,
        ));
    }
    validate_webhook_url(url).map_err(|e| (e, Some(400), None))?;
    validate_webhook_resolved_ips(url)
        .await
        .map_err(|e| (e, Some(400), None))?;

    let started = Instant::now();
    let safe_url = redact_webhook_url_for_log(url);
    let envelope = json!({
        "event": event,
        "source": "asp",
        "version": env!("CARGO_PKG_VERSION"),
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "data": data,
    });
    let body_bytes = serde_json::to_vec(&envelope).map_err(|e| {
        (
            AppError::internal(format!("序列化业务事件失败: {e}")),
            Some(400),
            None,
        )
    })?;

    let client = build_http_client_for_url(settings, url).map_err(|e| (e, Some(400), None))?;
    let safe_event_hdr: String = event
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-TGHub-Event", safe_event_hdr);
    let secret = settings.event_webhook_secret.trim();
    if !secret.is_empty() {
        let sig = sign_webhook_payload(secret, &body_bytes);
        req = req.header("X-TGHub-Signature-256", sig);
    }
    let send_res = tokio::time::timeout(Duration::from_secs(12), req.body(body_bytes).send()).await;
    let latency_ms = started.elapsed().as_millis() as u64;

    let resp = match send_res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let msg = format!("业务事件 Webhook 投递失败: {}", e.without_url());
            let rec_id = uuid::Uuid::new_v4().to_string();
            record_webhook_delivery(WebhookDeliveryRecord {
                id: rec_id.clone(),
                time: crate::storage::now_str(),
                event: event.to_string(),
                url: safe_url,
                ok: false,
                http_status: None,
                latency_ms,
                error: msg.clone(),
                data,
                replayed: false,
            });
            return Err((AppError::bad_request(msg), None, Some(rec_id)));
        }
        Err(_) => {
            let msg = "业务事件 Webhook 投递超时 (12s)".to_string();
            let rec_id = uuid::Uuid::new_v4().to_string();
            record_webhook_delivery(WebhookDeliveryRecord {
                id: rec_id.clone(),
                time: crate::storage::now_str(),
                event: event.to_string(),
                url: safe_url,
                ok: false,
                http_status: None,
                latency_ms,
                error: msg.clone(),
                data,
                replayed: false,
            });
            return Err((AppError::bad_request(msg), None, Some(rec_id)));
        }
    };
    let status = resp.status();
    let code = status.as_u16();
    if !status.is_success() {
        let snippet = read_bounded_error_snippet(resp, 160).await;
        let msg = format!("业务事件 Webhook 返回 HTTP {code}: {snippet}");
        let rec_id = uuid::Uuid::new_v4().to_string();
        record_webhook_delivery(WebhookDeliveryRecord {
            id: rec_id.clone(),
            time: crate::storage::now_str(),
            event: event.to_string(),
            url: safe_url,
            ok: false,
            http_status: Some(code),
            latency_ms,
            error: msg.clone(),
            data,
            replayed: false,
        });
        return Err((AppError::bad_request(msg), Some(code), Some(rec_id)));
    }
    // 消费小体积响应体以复用底层 HTTP/HTTPS Keep-Alive 连接池，避免高频事件推送反复新建 TLS 连接
    let _ = read_bounded_response_bytes(resp, 4 * 1024, 3).await;
    record_webhook_delivery(WebhookDeliveryRecord {
        id: uuid::Uuid::new_v4().to_string(),
        time: crate::storage::now_str(),
        event: event.to_string(),
        url: safe_url,
        ok: true,
        http_status: Some(code),
        latency_ms,
        error: String::new(),
        data,
        replayed: false,
    });
    Ok(format!("业务事件 [{event}] 已投递成功 (HTTP {code} · {latency_ms}ms)"))
}

/// 同步投递一条结构化 JSON 业务事件至 `settings.event_webhook_url`（内置 SSRF 校验、HMAC-SHA256 签名头与投递审计流水）。
pub async fn send_business_event_webhook(
    settings: &AppSettings,
    event: &str,
    data: serde_json::Value,
) -> AppResult<String> {
    send_business_event_webhook_once(settings, event, data)
        .await
        .map_err(|(err, _, _)| err)
}

/// 非阻塞异步投递结构化 JSON 业务事件（若未配置 URL 或未订阅该事件则静默忽略；内置 16 并发 / 128 排队上限防慢端堆积；遇到瞬态网络/5xx/429 错误 2 秒后自动重试一次并在成功后自动回标原失败流水为已补发）。
pub fn emit_business_event_async(
    storage: std::sync::Arc<Storage>,
    event: impl Into<String>,
    data: serde_json::Value,
) {
    const MAX_EVENT_CONCURRENCY: usize = 16;
    const MAX_EVENT_PENDING: usize = 128;
    static EVENT_SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    static EVENT_PENDING: AtomicUsize = AtomicUsize::new(0);

    let event = event.into();
    let Some(pending_guard) = try_reserve_dispatch_slot(&EVENT_PENDING, MAX_EVENT_PENDING) else {
        tracing::warn!("business event webhook queue full ({MAX_EVENT_PENDING}), dropping [{event}]");
        return;
    };
    let Ok(rt_handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let sem = Arc::clone(
        EVENT_SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_EVENT_CONCURRENCY))),
    );
    rt_handle.spawn(async move {
        let _pending = pending_guard;
        let Ok(_permit) = sem.acquire_owned().await else {
            return;
        };
        let Ok(Ok(settings)) =
            tokio::task::spawn_blocking(move || storage.get_settings()).await
        else {
            return;
        };
        if settings.event_webhook_url.trim().is_empty() {
            return;
        }
        if !settings.event_webhook_events.is_empty()
            && !settings.event_webhook_events.iter().any(|e| e == &event)
        {
            return;
        }
        match send_business_event_webhook_once(&settings, &event, data.clone()).await {
            Ok(_) => {}
            Err((e, code, first_rec_id)) if should_retry_webhook_status(code) => {
                tracing::warn!("business event webhook [{event}] transient failure ({e}), retrying once in 2s");
                tokio::time::sleep(Duration::from_secs(2)).await;
                match send_business_event_webhook_once(&settings, &event, data).await {
                    Ok(_) => {
                        if let Some(ref rid) = first_rec_id {
                            mark_webhook_delivery_replayed(rid);
                        }
                    }
                    Err((e2, _, _)) => {
                        tracing::warn!("business event webhook [{event}] retry failed: {e2}");
                    }
                }
            }
            Err((e, _, _)) => {
                tracing::warn!("business event webhook [{event}] failed: {e}");
            }
        }
    });
}

/// 聚合收件箱 AI 对话摘要与客户线索意向评级结果。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InboxSummaryResult {
    pub summary: String,
    /// `high` | `medium` | `low`
    pub intent_level: String,
    /// `replied` | `converted` | `ignored` | `contacted`
    pub suggested_status: String,
    pub suggested_tags: Vec<String>,
    pub next_action: String,
    pub model: String,
}

/// 从带前后说明文字的文本中扫描提取从 `offset` 起的下一个花括号配对平衡的 JSON 对象片段及结束偏移
/// （防止前文含 `{客户}`、孤立未闭合 `{` 或尾注含 `{变量}` 干扰提取）。
fn extract_balanced_json_object_from(s: &str, mut offset: usize) -> Option<(&str, usize)> {
    for _ in 0..16 {
        let tail = s.get(offset..)?;
        let start = offset + tail.find('{')?;
        let mut depth = 0usize;
        let mut in_str = false;
        let mut escape = false;
        for (rel, ch) in s[start..].char_indices() {
            if in_str {
                if escape {
                    escape = false;
                } else if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                '"' => in_str = true,
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let end = start + rel + 1;
                        return Some((&s[start..end], end));
                    }
                }
                _ => {}
            }
        }
        // 前文存在未闭合的孤立 `{`：跳过该字符继续探测后续真正成对的 JSON 对象
        offset = start + 1;
    }
    None
}

/// 解析大模型返回的对话摘要 JSON（兼容 ```json 代码块包裹、前文含 `{客户}`、尾注含 `{变量}` 与非严格格式降级）。
pub fn parse_ai_summary_response(raw: &str, model: &str) -> InboxSummaryResult {
    let no_think = strip_reasoning_think_blocks(raw);
    let cleaned = strip_markdown_code_fence(&no_think);
    let parsed_val: Option<serde_json::Value> =
        serde_json::from_str::<serde_json::Value>(cleaned)
            .ok()
            .filter(|v| v.is_object())
            .or_else(|| {
                let mut scan_offset = 0usize;
                for _ in 0..16 {
                    let (obj_slice, next_offset) =
                        extract_balanced_json_object_from(cleaned, scan_offset)?;
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(obj_slice) {
                        if v.is_object() {
                            return Some(v);
                        }
                    }
                    scan_offset = next_offset;
                }
                None
            });

    if let Some(v) = parsed_val {
        let summary_raw = v
            .get("summary")
            .and_then(|s| s.as_str())
            .map(|s| {
                s.chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect::<String>()
            })
            .unwrap_or_default();
        let summary: String = {
            let trimmed_s = summary_raw.trim();
            if trimmed_s.is_empty() {
                "已读取对话记录，建议人工确认客户最新诉求。".to_string()
            } else {
                trimmed_s.chars().take(500).collect()
            }
        };
        let intent_raw = v
            .get("intent_level")
            .and_then(|s| s.as_str())
            .unwrap_or("medium")
            .trim()
            .to_ascii_lowercase();
        let intent_level = match intent_raw.as_str() {
            "high" | "高" | "高意向" => "high",
            "low" | "低" | "低意向" | "无意向" => "low",
            _ => "medium",
        }
        .to_string();
        let status_raw = v
            .get("suggested_status")
            .and_then(|s| s.as_str())
            .unwrap_or("replied")
            .trim()
            .to_ascii_lowercase();
        let suggested_status = match status_raw.as_str() {
            "converted" | "已转化" => "converted",
            "ignored" | "无效" => "ignored",
            "contacted" | "已私信" => "contacted",
            _ => "replied",
        }
        .to_string();
        let suggested_tags: Vec<String> = v
            .get("suggested_tags")
            .and_then(|a| a.as_array())
            .map(|arr| {
                let mut seen = std::collections::HashSet::new();
                let mut tags = Vec::new();
                for x in arr {
                    let Some(raw_tag) = x.as_str() else {
                        continue;
                    };
                    let clean: String = raw_tag
                        .chars()
                        .filter(|c| !c.is_control())
                        .collect::<String>()
                        .trim()
                        .trim_start_matches('#')
                        .trim()
                        .chars()
                        .take(24)
                        .collect();
                    if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
                        tags.push(clean);
                        if tags.len() >= 5 {
                            break;
                        }
                    }
                }
                tags
            })
            .unwrap_or_default();
        let next_action: String = v
            .get("next_action")
            .and_then(|s| s.as_str())
            .map(|s| sanitize_single_line_field(s, 240))
            .unwrap_or_default();
        return InboxSummaryResult {
            summary,
            intent_level,
            suggested_status,
            suggested_tags,
            next_action,
            model: model.to_string(),
        };
    }

    // 兜底：当模型未严格输出 JSON 时直接把前 400 字作为摘要返回
    InboxSummaryResult {
        summary: cleaned.chars().take(400).collect(),
        intent_level: "medium".into(),
        suggested_status: "replied".into(),
        suggested_tags: Vec::new(),
        next_action: String::new(),
        model: model.to_string(),
    }
}

/// 借助 OpenAI 兼容大模型对当前客户私聊上下文做中文核心摘要、意向评级与下一步跟进建议。
pub async fn summarize_inbox_conversation(
    settings: &AppSettings,
    customer_name: &str,
    recent_turns: &[(bool, String)],
) -> AppResult<InboxSummaryResult> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request(
            "尚未开启 AI / 翻译引擎，请管理员前往「系统设置」配置 OpenAI 兼容模型接口",
        ));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request(
            "AI 对话摘要需使用 OpenAI 兼容大模型协议（DeepL 仅支持翻译）",
        ));
    }
    if recent_turns.is_empty() {
        return Err(AppError::bad_request("当前对话暂无可总结的文本消息"));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("翻译 / AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };

    let mut transcript = String::new();
    for (outgoing, txt) in recent_turns.iter().rev().take(20).rev() {
        let speaker = if *outgoing { "客服" } else { "客户" };
        let clipped: String = txt.trim().chars().take(360).collect();
        if !clipped.is_empty() {
            transcript.push_str(&format!("{speaker}: {clipped}\n"));
        }
    }
    if transcript.trim().is_empty() {
        return Err(AppError::bad_request("当前对话暂无可总结的文本消息"));
    }

    let sys_prompt = "你是资深海外私域销售与客服主管。请阅读客户与客服的 Telegram 聊天记录（可能是外语），输出精炼的中文客户洞察 JSON，便于换班客服或 CRM 一键建档。\n\
严格仅输出单个 JSON 对象，不要包含额外说明，字段定义如下：\n\
{\n\
  \"summary\": \"2-3句中文核心摘要，包含客户诉求、关注点与当前卡点\",\n\
  \"intent_level\": \"high | medium | low\",\n\
  \"suggested_status\": \"replied | converted | ignored | contacted\",\n\
  \"suggested_tags\": [\"最多3个简短中文标签，如 高意向/询价/待付款/竞品对比\"],\n\
  \"next_action\": \"1句具体可执行的下一步跟进建议\"\n\
}";

    let safe_customer = sanitize_prompt_name(customer_name);
    let user_msg = format!("客户称呼：{safe_customer}\n\n最近聊天记录：\n{transcript}");
    let payload = json!({
        "model": model,
        "temperature": 0.3,
        "max_tokens": 500,
        "messages": [
            { "role": "system", "content": sys_prompt },
            { "role": "user", "content": user_msg }
        ]
    });

    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(24), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 对话摘要生成超时 (24s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 接口请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 140).await;
        return Err(AppError::bad_request(format!(
            "AI 摘要接口返回 HTTP {code}: {snippet}"
        )));
    }
    let val = read_bounded_json(resp, "AI 摘要响应", 15).await?;
    let content = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 摘要接口未返回有效内容"))?;
    Ok(parse_ai_summary_response(&content, model))
}

/// 安全抓取外部公网二进制/字节资源（如日报封面图、RSS 原始字节；内置每跳 SSRF 校验、最多 3 次 3xx 跳转、严格字节上限与 15 秒超时，遵循全局代理）。
pub async fn fetch_public_url_bytes_bounded(
    settings: &AppSettings,
    raw_url: &str,
    max_bytes: usize,
) -> AppResult<(String, Vec<u8>)> {
    let mut current_url = raw_url.trim().to_string();
    if current_url.is_empty() {
        return Err(AppError::bad_request("抓取链接不能为空"));
    }
    let cap = max_bytes.clamp(4 * 1024, 6 * 1024 * 1024);

    for hop in 0..=3 {
        validate_webhook_url(&current_url)?;
        validate_webhook_resolved_ips(&current_url).await?;

        let client = build_http_client_for_url(settings, &current_url)?;
        let resp = tokio::time::timeout(
            Duration::from_secs(15),
            client
                .get(&current_url)
                .header(
                    reqwest::header::USER_AGENT,
                    "Mozilla/5.0 (compatible; Asp-Collector/1.0)",
                )
                .header(
                    reqwest::header::ACCEPT,
                    "application/rss+xml, application/atom+xml, application/xml, text/xml, text/html, image/*;q=0.9, */*;q=0.8",
                )
                .send(),
        )
        .await
        .map_err(|_| AppError::bad_request("抓取外部链接超时 (15s)"))?
        .map_err(|e| AppError::bad_request(format!("抓取外部链接失败: {}", e.without_url())))?;

        let status = resp.status();
        if status.is_redirection() {
            if hop >= 3 {
                return Err(AppError::bad_request("抓取外部链接重定向次数过多"));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::bad_request("重定向响应缺少 Location 地址"))?;
            let base = Url::parse(&current_url)
                .map_err(|_| AppError::bad_request("当前抓取地址解析失败"))?;
            let next = base
                .join(loc)
                .map_err(|_| AppError::bad_request("重定向目标地址无效"))?;
            current_url = next.to_string();
            continue;
        }
        if !status.is_success() {
            return Err(AppError::bad_request(format!(
                "抓取外部链接返回 HTTP {}",
                status.as_u16()
            )));
        }

        let mut buf: Vec<u8> = Vec::with_capacity(cap.min(64 * 1024));
        let mut resp = resp;
        let read_res = tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| AppError::bad_request(format!("读取外部响应失败: {}", e.without_url())))?
            {
                let remaining = cap.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                if buf.len() >= cap {
                    break;
                }
            }
            Ok::<(), AppError>(())
        })
        .await;
        match read_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(AppError::bad_request("读取外部链接正文超时 (15s)")),
        }
        return Ok((current_url, buf));
    }
    Err(AppError::bad_request("抓取外部链接重定向次数过多"))
}

/// 安全抓取外部公网 RSS / Atom / 网页文本（内置每跳 SSRF 校验、最多 3 次 3xx 跳转、严格字节上限与 15 秒超时，遵循全局代理）。
pub async fn fetch_public_url_text_bounded(
    settings: &AppSettings,
    raw_url: &str,
    max_bytes: usize,
) -> AppResult<(String, String)> {
    let cap = max_bytes.clamp(4 * 1024, 2 * 1024 * 1024);
    let (final_url, buf) = fetch_public_url_bytes_bounded(settings, raw_url, cap).await?;
    Ok((final_url, String::from_utf8_lossy(&buf).into_owned()))
}

/// 带 SSRF 校验与有界响应读取的公网 JSON POST 请求（供 Tavily / Serper 等外部联网搜索引擎复用）。
pub async fn post_public_json_bounded(
    settings: &AppSettings,
    raw_url: &str,
    extra_headers: &[(&str, &str)],
    payload: &serde_json::Value,
    timeout_secs: u64,
    label: &str,
) -> AppResult<serde_json::Value> {
    let url = raw_url.trim();
    validate_webhook_url(url)?;
    validate_webhook_resolved_ips(url).await?;
    let client = build_http_client_for_url(settings, url)?;
    let mut req = client.post(url).json(payload);
    for (k, v) in extra_headers {
        if k.chars().any(|c| c.is_control()) || v.chars().any(|c| c.is_control()) {
            return Err(AppError::bad_request(format!("{label} 请求头包含非法控制字符")));
        }
        req = req.header(*k, *v);
    }
    let secs = timeout_secs.clamp(5, 45);
    let resp = tokio::time::timeout(Duration::from_secs(secs), req.send())
        .await
        .map_err(|_| AppError::bad_request(format!("{label} 请求超时 ({secs}s)")))?
        .map_err(|e| AppError::bad_request(format!("{label} 请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 140).await;
        return Err(AppError::bad_request(format!("{label} HTTP {code}: {snippet}")));
    }
    read_bounded_json(resp, label, 15).await
}

/// AI 语义兴趣筛选对单条资讯的打分结果。
#[derive(Debug, Clone)]
pub struct AiFilterScore {
    pub idx: usize,
    pub score: f64,
    pub topic: String,
    pub reason: String,
}

/// 借助 OpenAI 兼容大模型按自然语言「AI 兴趣画像」对候选资讯批量语义打分（分块每批 30 条，最多 120 条）。
pub async fn score_collected_items_with_ai(
    settings: &AppSettings,
    interests: &str,
    min_score: f64,
    items: &[crate::models::CollectedInfoItem],
) -> AppResult<Vec<AiFilterScore>> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request("系统设置未启用 AI 大模型引擎"));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request("AI 语义兴趣筛选需配置 OpenAI 兼容模型"));
    }
    let clean_interests: String = interests.trim().chars().take(2000).collect();
    if clean_interests.is_empty() || items.is_empty() {
        return Ok(Vec::new());
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let threshold = min_score.clamp(0.0, 1.0);
    let client = build_http_client_for_url(settings, api_url)?;
    let mut results: Vec<AiFilterScore> = Vec::new();
    let capped = &items[..items.len().min(120)];

    for (chunk_idx, chunk) in capped.chunks(30).enumerate() {
        let base_offset = chunk_idx * 30;
        let mut lines = String::new();
        for (local_i, it) in chunk.iter().enumerate() {
            let t: String = it.title.trim().chars().take(140).collect();
            let s: String = it.summary.trim().chars().take(160).collect();
            let src: String = it.source_label.trim().chars().take(36).collect();
            if s.is_empty() || s.eq_ignore_ascii_case(&t) {
                lines.push_str(&format!("[{}] ({}) {}\n", local_i, src, t));
            } else {
                lines.push_str(&format!("[{}] ({}) {} — {}\n", local_i, src, t, s));
            }
        }
        let sys_prompt = format!(
            "你是资深情报筛选编辑。请根据用户的【自然语言兴趣画像】，对下方编号 0..{} 的候选资讯逐条评估语义相关度（0.00 到 1.00）。\n\
评分标准：\n\
- 0.85–1.00：核心直接命中用户高度关注方向或突发重大动态；\n\
- 0.60–0.84：明确相关且有参考价值；\n\
- 0.30–0.59：弱相关或泛行业背景；\n\
- 0.00–0.29：无关、软广、营销噪音或命中用户明确排除偏好。\n\
输出要求：仅输出严格 JSON 数组，严禁任何解释文字或 Markdown 围栏；只需输出相关度 >= {:.2} 的条目，每项格式为：\n\
{{\"idx\": 编号整数, \"score\": 0.0到1.0小数, \"topic\": \"2-8字简短主题分类\", \"reason\": \"20字内命中理由\"}}。\n\
若本批均不相关，输出空数组 []。",
            chunk.len().saturating_sub(1),
            (threshold - 0.05).max(0.0)
        );
        let user_prompt = format!(
            "【用户兴趣画像】\n{clean_interests}\n\n【候选资讯列表】\n{lines}"
        );
        let payload = json!({
            "model": model,
            "temperature": 0.15,
            "max_tokens": 1400,
            "messages": [
                { "role": "system", "content": sys_prompt },
                { "role": "user", "content": user_prompt }
            ]
        });
        let mut req = client.post(api_url).json(&payload);
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key);
        }
        let resp = tokio::time::timeout(Duration::from_secs(30), req.send())
            .await
            .map_err(|_| AppError::bad_request("AI 语义筛选请求超时 (30s)"))?
            .map_err(|e| AppError::bad_request(format!("AI 语义筛选请求失败: {}", e.without_url())))?;
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            let snippet = read_bounded_error_snippet(resp, 120).await;
            return Err(AppError::bad_request(format!(
                "AI 语义筛选返回 HTTP {code}: {snippet}"
            )));
        }
        let val = read_bounded_json(resp, "AI 语义筛选响应", 15).await?;
        let Some(text) = extract_openai_message_text(&val) else {
            continue;
        };
        let mut scan_offset = 0usize;
        let mut parsed_arr: Option<Vec<serde_json::Value>> = None;
        for _ in 0..8 {
            let Some((slice, next_off)) = extract_balanced_json_array_from(&text, scan_offset)
            else {
                break;
            };
            scan_offset = next_off;
            if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(slice) {
                parsed_arr = Some(arr);
                break;
            }
        }
        let Some(arr) = parsed_arr else {
            continue;
        };
        for entry in arr {
            let Some(local_idx) = entry.get("idx").and_then(|v| v.as_u64()).map(|n| n as usize) else {
                continue;
            };
            if local_idx >= chunk.len() {
                continue;
            }
            let Some(raw_score) = entry.get("score").and_then(|v| v.as_f64()) else {
                continue;
            };
            if !raw_score.is_finite() {
                continue;
            }
            let score = (raw_score.clamp(0.0, 1.0) * 100.0).round() / 100.0;
            let topic: String = entry
                .get("topic")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(24)
                .collect();
            let reason: String = entry
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect();
            results.push(AiFilterScore {
                idx: base_offset + local_idx,
                score,
                topic,
                reason,
            });
        }
    }
    Ok(results)
}

/// 借助 OpenAI 兼容大模型为「气氛活跃员」生成贴合群聊近期上下文的拟人接话内容（严格规避 AI 腔与重复话术）。
pub async fn generate_role_group_chat_reply(
    settings: &AppSettings,
    persona_prompt: &str,
    group_title: &str,
    speaker_name: &str,
    recent_messages: &[(String, String)],
    previous_own_lines: &[String],
) -> AppResult<String> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request("系统设置未启用 AI 大模型引擎"));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request("气氛活跃 AI 拟人发言需配置 OpenAI 兼容模型"));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };

    let safe_group = sanitize_prompt_name(group_title);
    let safe_speaker = sanitize_prompt_name(speaker_name);
    let custom_persona: String = persona_prompt.trim().chars().take(1500).collect();

    let mut sys_parts = vec![format!(
        "你正在扮演 Telegram 社群「{safe_group}」里的真实群友「{safe_speaker}」。\
你的任务是根据群内最近的聊天氛围，发一条简短、自然、口语化、有互动感的消息来活跃群气氛。\
要求：\n\
1. 仅输出你要发送到群里的纯文本消息正文（15–90 字为宜，最多 2 句），严禁加引号、严禁写旁白或角色名；\n\
2. 使用与群聊主要语言一致的语言，语气接地气，绝不能暴露 AI/机器人身份，避免官方套话；\n\
3. 严禁编造虚假中奖/投资收益承诺或外部未知链接。"
    )];
    if !custom_persona.is_empty() {
        sys_parts.push(format!("【你的人设与说话风格】\n{custom_persona}"));
    }
    if !previous_own_lines.is_empty() {
        let avoid: Vec<String> = previous_own_lines
            .iter()
            .rev()
            .take(5)
            .map(|s| s.chars().take(80).collect())
            .collect();
        sys_parts.push(format!(
            "【你近期在本群已发过的内容（请换新角度/新话题，切勿重复或改写复读）】\n- {}",
            avoid.join("\n- ")
        ));
    }

    let mut ctx_lines = Vec::new();
    for (author, txt) in recent_messages.iter().rev().take(12).rev() {
        let a = sanitize_prompt_name(author);
        let t: String = txt.trim().chars().take(260).collect();
        if !t.is_empty() {
            ctx_lines.push(format!("{a}: {t}"));
        }
    }
    let user_msg = if ctx_lines.is_empty() {
        format!("群「{safe_group}」刚刚比较安静，请自然地抛一个轻松的互动话题或问候来暖场。")
    } else {
        format!(
            "以下是群「{safe_group}」最近的聊天记录：\n{}\n\n请以你的人设顺着聊一句或提出有意思的互动问题。",
            ctx_lines.join("\n")
        )
    };

    let payload = json!({
        "model": model,
        "temperature": 0.8,
        "max_tokens": 220,
        "messages": [
            { "role": "system", "content": sys_parts.join("\n\n") },
            { "role": "user", "content": user_msg }
        ]
    });

    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 群聊发言生成超时 (20s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 接口请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 120).await;
        return Err(AppError::bad_request(format!("AI 接口 HTTP {code}: {snippet}")));
    }
    let val = read_bounded_json(resp, "AI 群聊发言响应", 15).await?;
    let reply = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 未返回有效群聊发言内容"))?;
    let trimmed = reply.trim().trim_matches('"').trim_matches('「').trim_matches('」').trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("AI 返回了空白发言内容"));
    }
    Ok(trimmed.chars().take(600).collect())
}

/// 借助 OpenAI 兼容大模型将「每日信息收集员」抓取的 RSS / 网页 / 热榜 / 联网搜索 / Telegram 源频道素材提炼整理成可直接发布的群日报或舆情研判报告。
#[allow(clippy::too_many_arguments)]
pub async fn generate_role_daily_digest(
    settings: &AppSettings,
    persona_prompt: &str,
    digest_prompt: &str,
    header_title: &str,
    parse_mode: &str,
    analysis_mode: &str,
    items: &[crate::models::CollectedInfoItem],
    standalone_items: &[crate::models::CollectedInfoItem],
) -> AppResult<String> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request("系统设置未启用 AI 大模型引擎"));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request("AI 每日简报整理需配置 OpenAI 兼容模型"));
    }
    if items.is_empty() && standalone_items.is_empty() {
        return Err(AppError::bad_request("暂无可整理的采集素材"));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };

    let format_hint = match parse_mode.trim().to_ascii_lowercase().as_str() {
        "html" => "输出格式：Telegram HTML（仅可使用 <b>、<i>、<code>、<a href=\"...\">，不要使用其他 HTML 标签）",
        "markdown" => "输出格式：简洁 Markdown（仅使用 *粗体* 与简洁列表，避免复杂嵌套符号）",
        _ => "输出格式：清晰易读的纯文本排版（使用 Emoji 图标与编号，不要输出 Markdown 星号或 HTML 标签）",
    };

    let mode_instruction = match analysis_mode.trim().to_ascii_lowercase().as_str() {
        "sentiment" => "【研判模式：舆情情绪与影响分析】\n\
请按主题分板块输出，并在每条核心动态后附带情绪与影响标签（如「🟢 利好」「🔴 利空」「⚪ 中性」及 1 句简明影响判断），文末增加「📊 整体舆情风向」2–3 句总结；优先突出高热度、名次飙升（🚀）、多源共振与 🆕 新增异动事件。",
        "trend" => "【研判模式：趋势脉络与跨源共振】\n\
请提炼今日最值得关注的核心主线（按主题分板块），重点标出在多个平台/渠道同时出现的「跨源共振」大事件、名次急速飙升（🚀）与持续在榜热点，给出「🔎 趋势观察与后续关注点」，避免流水账式罗列。",
        "translate_zh" => "【研判模式：外文情报精译中文】\n\
请将所有英文/外文资讯标题与核心要点精准、地道地翻译为简体中文（关键专有名词可在括号内保留原文），保留原文链接，按重要性与主题分组排版，便于中文社群快速阅读。",
        _ => "【研判模式：标准早报精选】\n\
请去重合并同类资讯，若素材包含主题分组（[主题]）则按主题分栏排版，重点突出榜首高位（🔥）、名次飙升（🚀）、跨源共振与 🆕 新增动态，每条附简短精炼要点点评。",
    };

    let mut sys_parts = vec![format!(
        "你是一名专业、高效的 Telegram 社群情报编辑与舆情分析师。请将下方采集到的多源最新资讯整理成一篇精炼、有条理、适合直接在 Telegram 群组与全渠道社群发布的简报。\n\
{mode_instruction}\n\
通用要求：\n\
1. 篇幅控制在 2500 字以内（绝不超过 3600 字符）；\n\
2. {format_hint}；\n\
3. 若素材为外文请自然翻译为中文；保留关键原文链接或来源标注；严禁凭空编造素材中不存在的数据、名次或新闻。"
    )];
    if !header_title.trim().is_empty() {
        sys_parts.push(format!("【建议顶部标题】\n{}", header_title.trim()));
    }
    if !persona_prompt.trim().is_empty() {
        sys_parts.push(format!(
            "【编辑角色人设】\n{}",
            persona_prompt.trim().chars().take(1200).collect::<String>()
        ));
    }
    if !digest_prompt.trim().is_empty() {
        sys_parts.push(format!(
            "【用户自定义整理指令（请严格优先遵循）】\n{}",
            digest_prompt.trim().chars().take(1800).collect::<String>()
        ));
    }

    let mut material = String::new();
    for (idx, it) in items.iter().take(30).enumerate() {
        let title: String = it.title.trim().chars().take(180).collect();
        let summary: String = it.summary.trim().chars().take(420).collect();
        let src: String = it.source_label.trim().chars().take(80).collect();
        let mut meta_tags = Vec::new();
        if !it.topic_group.trim().is_empty() {
            meta_tags.push(format!("主题:{}", it.topic_group.trim()));
        }
        if let Some(r) = it.rank {
            meta_tags.push(if it.is_top_rank {
                format!("🔥榜#{r}")
            } else {
                format!("榜#{r}")
            });
        }
        if let Some(delta) = it.rank_delta {
            if delta >= 5 {
                meta_tags.push(format!("🚀飙升↑{delta}"));
            } else if delta > 0 {
                meta_tags.push(format!("📈↑{delta}"));
            } else if delta < 0 {
                meta_tags.push(format!("📉↓{}", delta.abs()));
            }
        }
        if it.is_new {
            meta_tags.push("🆕新增".to_string());
        }
        if it.appearances >= 2 {
            meta_tags.push(format!("在榜×{}", it.appearances));
        }
        if !it.first_seen_at.trim().is_empty() {
            meta_tags.push(format!("首见{}", it.first_seen_at.trim()));
        }
        if it.cross_source_count >= 2 {
            meta_tags.push(format!("跨源×{}", it.cross_source_count));
        }
        if let Some(ai_s) = it.ai_relevance_score {
            meta_tags.push(format!("AI相关:{ai_s:.2}"));
        }
        if it.hot_score > 0.0 {
            meta_tags.push(format!("综合分:{:.1}", it.hot_score));
        }
        if !it.hot_value.trim().is_empty() {
            meta_tags.push(it.hot_value.trim().chars().take(32).collect());
        }
        let meta_suffix = if meta_tags.is_empty() {
            String::new()
        } else {
            format!(" ({})", meta_tags.join(" | "))
        };
        material.push_str(&format!(
            "{}. [{} · {}]{} {}\n",
            idx + 1,
            it.source_kind,
            src,
            meta_suffix,
            if title.is_empty() { "无标题动态" } else { &title }
        ));
        if !it.ai_reason.trim().is_empty() {
            material.push_str(&format!("   AI筛选注记: {}\n", it.ai_reason.trim()));
        }
        if !summary.is_empty() {
            material.push_str(&format!("   摘要: {summary}\n"));
        }
        if !it.url.trim().is_empty() {
            material.push_str(&format!("   链接: {}\n", it.url.trim()));
        }
        if !it.published_at.trim().is_empty() {
            material.push_str(&format!("   时间: {}\n", it.published_at.trim()));
        }
    }

    if !standalone_items.is_empty() {
        material.push_str(
            "\n---\n【独立全网大盘风向标（不受关键词/AI 过滤，请在简报末尾附「🌍 全网大盘风向标」简短速览防信息茧房）】\n",
        );
        for (idx, it) in standalone_items.iter().take(15).enumerate() {
            let r_tag = it.rank.map(|r| format!("#{r} ")).unwrap_or_default();
            let title: String = it.title.trim().chars().take(140).collect();
            let link_part = if !it.url.trim().is_empty() {
                format!(" ({})", it.url.trim())
            } else {
                String::new()
            };
            material.push_str(&format!(
                "{}. [{}] {r_tag}{}{link_part}\n",
                idx + 1,
                it.source_label.trim(),
                title
            ));
        }
    }

    let payload = json!({
        "model": model,
        "temperature": 0.4,
        "max_tokens": 1600,
        "messages": [
            { "role": "system", "content": sys_parts.join("\n\n") },
            { "role": "user", "content": format!("今天采集到的原始素材如下（主精选 {} 条，大盘风向标 {} 条）：\n\n{material}", items.len().min(30), standalone_items.len().min(15)) }
        ]
    });

    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(35), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 日报生成超时 (35s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 日报接口请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 140).await;
        return Err(AppError::bad_request(format!(
            "AI 日报接口返回 HTTP {code}: {snippet}"
        )));
    }
    let val = read_bounded_json(resp, "AI 日报响应", 20).await?;
    let content = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 日报接口未返回有效正文"))?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("AI 返回了空白日报内容"));
    }
    Ok(crate::telegram::parser::truncate_telegram_text(trimmed, 3800).into_owned())
}

/// 借助 OpenAI 兼容大模型基于近 N 日历史情报归档库与话题生命周期统计，一键生成跨天专题周报/深度复盘报告。
#[allow(clippy::too_many_arguments)]
pub async fn summarize_role_intel_archive_with_ai(
    settings: &AppSettings,
    topic_query: &str,
    days: u32,
    parse_mode: &str,
    custom_prompt: &str,
    trend_summary: &str,
    entries: &[crate::models::RoleIntelArchiveEntry],
) -> AppResult<String> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request("系统设置未启用 AI 大模型引擎"));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request("AI 专题研报生成需配置 OpenAI 兼容模型"));
    }
    if entries.is_empty() {
        return Err(AppError::bad_request("暂无可用于生成专题研报的历史情报记录"));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let format_hint = match parse_mode.trim().to_ascii_lowercase().as_str() {
        "html" => "Telegram HTML 格式（仅可使用 <b>、<i>、<code>、<a href=\"...\">）",
        "markdown" => "简洁 Markdown 格式（仅使用 *粗体* 与列表）",
        _ => "清晰纯文本格式（使用 Emoji 图标、分节标题与编号，不要输出 Markdown 星号或 HTML 标签）",
    };
    let topic_title = if topic_query.trim().is_empty() {
        format!("近 {days} 日全量热点专题复盘")
    } else {
        format!("「{}」近 {days} 日专题情报周报", topic_query.trim())
    };
    let mut sys = format!(
        "你是资深行业情报分析师。请根据下方跨天归档的历史热点数据，撰写一篇高密度的《{topic_title}》，适合在 Telegram 社群与团队内部直接发布。\n\
建议结构：\n\
1. 🧭 一句话核心结论与周期生命周期判断；\n\
2. 🗓️ 关键事件时间线演进（按日期串起转折节点，突出最高排名与跨源共振）；\n\
3. 🔥 高频核心议题拆解（合并同类项，提炼实质变化，保留关键原文链接）；\n\
4. 🔮 后续走势预判与实操关注点。\n\
要求：篇幅控制在 2800 字以内；输出采用{format_hint}；严禁编造归档中不存在的事实与数字。"
    );
    if !custom_prompt.trim().is_empty() {
        sys.push_str(&format!(
            "\n\n【附加定制指令】\n{}",
            custom_prompt.trim().chars().take(1200).collect::<String>()
        ));
    }

    let mut material = String::new();
    if !trend_summary.trim().is_empty() {
        material.push_str(&format!("【统计生命周期摘要】\n{}\n\n", trend_summary.trim()));
    }
    material.push_str("【历史情报归档明细】\n");
    for (idx, e) in entries.iter().take(45).enumerate() {
        let rank_tag = e
            .best_rank
            .map(|r| format!("最高榜#{r}"))
            .unwrap_or_default();
        let topic_tag = if e.topic_group.is_empty() {
            String::new()
        } else {
            format!("主题:{}", e.topic_group)
        };
        let meta: Vec<String> = [
            rank_tag,
            topic_tag,
            format!("综合分:{:.1}", e.hot_score),
            if e.appearances >= 2 {
                format!("在榜×{}", e.appearances)
            } else {
                String::new()
            },
            if e.cross_source_count >= 2 {
                format!("跨源×{}", e.cross_source_count)
            } else {
                String::new()
            },
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        material.push_str(&format!(
            "{}. [{} | {} · {}] ({}) {}\n",
            idx + 1,
            e.date,
            e.source_kind,
            e.source_label,
            meta.join(" · "),
            e.title.chars().take(160).collect::<String>()
        ));
        if !e.summary.trim().is_empty() {
            material.push_str(&format!(
                "   摘要: {}\n",
                e.summary.trim().chars().take(240).collect::<String>()
            ));
        }
        if !e.url.trim().is_empty() {
            material.push_str(&format!("   链接: {}\n", e.url.trim()));
        }
    }

    let payload = json!({
        "model": model,
        "temperature": 0.35,
        "max_tokens": 1800,
        "messages": [
            { "role": "system", "content": sys },
            { "role": "user", "content": material }
        ]
    });
    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(40), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 专题周报生成超时 (40s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 专题周报接口请求失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 140).await;
        return Err(AppError::bad_request(format!(
            "AI 专题周报接口 HTTP {code}: {snippet}"
        )));
    }
    let val = read_bounded_json(resp, "AI 专题周报响应", 20).await?;
    let content = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 专题周报接口未返回有效正文"))?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("AI 返回了空白专题周报内容"));
    }
    Ok(crate::telegram::parser::truncate_telegram_text(trimmed, 3800).into_owned())
}

/// 客服输入框与 Bot 客服对话台「AI 润色改写草稿」：在不改变原始语种、核心报价数字、链接、`@handle` 与模板占位符的前提下，
/// 将坐席手打的简略草稿润色为指定风格（`professional` / `persuasive` / `concise` / `polite_decline`）。
pub async fn polish_support_draft_with_ai(
    settings: &AppSettings,
    draft_text: &str,
    style: &str,
) -> AppResult<String> {
    if !settings.translate_enabled {
        return Err(AppError::bad_request(
            "尚未开启 AI 大模型引擎，请前往「系统设置」配置 OpenAI 兼容模型",
        ));
    }
    if settings.translate_provider.trim().eq_ignore_ascii_case("deepl") {
        return Err(AppError::bad_request(
            "AI 草稿润色需使用 OpenAI 兼容大模型协议（DeepL 仅支持翻译）",
        ));
    }
    let api_url_owned = resolve_openai_chat_completions_url(settings.translate_api_url.trim());
    let api_url = api_url_owned.as_str();
    if api_url.is_empty() {
        return Err(AppError::bad_request("未配置 OpenAI 兼容 API 地址"));
    }
    validate_webhook_url(api_url)?;
    let api_key = settings.translate_api_key.trim();
    if api_key.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("AI API Key 不能包含换行或控制字符"));
    }
    validate_webhook_resolved_ips(api_url).await?;

    let src: String = draft_text.trim().chars().take(3600).collect();
    if src.is_empty() {
        return Err(AppError::bad_request("请先在输入框输入需要润色的草稿内容"));
    }
    let style_guide = match style {
        "persuasive" => "高转化促单风格：热情真诚、突出核心价值与行动引导，适合报价跟进与临门一脚促单，但不要浮夸虚假。",
        "concise" => "精简干练口语风格：去套话、句式短促自然，像真人即时聊天回复，1-2 句话直击重点。",
        "polite_decline" => "礼貌婉拒留好感风格：温和得体地表达拒绝或无法满足诉求，同时给出体面的台阶或备选建议，维护长期客户关系。",
        _ => "商务得体客服风格：礼貌专业、条理清晰、语气温暖可信赖，适合正式答疑与方案沟通。",
    };
    let sys_prompt = format!(
        "你是资深 Telegram 私域客服顾问。请将坐席输入的草稿按以下目标风格润色改写：\n{style_guide}\n\
硬性约束：\n\
1. 必须保持与原草稿完全一致的语言（中文仍输出中文，英文仍输出英文）；\n\
2. 严禁篡改或遗漏原草稿中的任何金额数字、折扣、日期、网址 URL、@用户名以及 `{{{{name}}}}` 等模板变量；\n\
3. 仅直接输出润色后的最终可发送消息正文，绝对不要输出引号包裹、前缀说明或多余解释。"
    );
    let model = if settings.translate_model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        settings.translate_model.trim()
    };
    let payload = json!({
        "model": model,
        "temperature": 0.45,
        "max_tokens": 900,
        "messages": [
            { "role": "system", "content": sys_prompt },
            { "role": "user", "content": src }
        ]
    });
    let client = build_http_client_for_url(settings, api_url)?;
    let mut req = client.post(api_url).json(&payload);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(22), req.send())
        .await
        .map_err(|_| AppError::bad_request("AI 草稿润色请求超时 (22s)"))?
        .map_err(|e| AppError::bad_request(format!("AI 草稿润色失败: {}", e.without_url())))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let snippet = read_bounded_error_snippet(resp, 120).await;
        return Err(AppError::bad_request(format!(
            "AI 草稿润色 HTTP {code}: {snippet}"
        )));
    }
    let val = read_bounded_json(resp, "AI 草稿润色响应", 15).await?;
    let out = extract_openai_message_text(&val)
        .ok_or_else(|| AppError::bad_request("AI 未返回有效润色文本"))?;
    let clean = out.trim();
    if clean.is_empty() {
        return Err(AppError::bad_request("AI 返回了空润色文本"));
    }
    Ok(crate::telegram::parser::truncate_telegram_text(clean, 3900).into_owned())
}
