//! 管理后台鉴权、密码拉伸哈希、JWT 会话签发与登录防爆破限流模块。
//!
//! - 密码哈希采用标准 `v3` PBKDF2-HMAC-SHA256（100,000 轮随机盐），向后兼容旧版 `v1` / `v2` 并在登录成功时自动无感升级；
//! - JWT 载荷携带全局 `ver`（令牌版本号），管理员在线修改密码后递增版本号即可令全网旧会话即时失效；
//! - [`LoginRateLimiter`] 默认按真实 TCP 对端 IP 统计连续失败次数（仅在 `TRUST_PROXY=true` 时读取反代转发头），防止客户端伪造请求头绕过限流。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use chrono::Utc;
use hmac::Hmac;
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::api::AppState;
use crate::config::AppConfig;
use crate::error::{AppError, AppResult};
use crate::storage::Storage;

pub const AUTH_COOKIE_NAME: &str = "tg_panel_token";

const RATE_WINDOW_SECS: u64 = 600;
const MAX_FAILED_ATTEMPTS: usize = 5;
const LOCKOUT_SECS: u64 = 300;

#[derive(Debug, Default)]
struct AttemptRecord {
    failed_at: Vec<Instant>,
    locked_until: Option<Instant>,
}

/// Per-client-IP login rate limiter to prevent brute-force attacks when exposed on a server.
#[derive(Default)]
pub struct LoginRateLimiter {
    records: Mutex<HashMap<String, AttemptRecord>>,
}

impl LoginRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check_locked(&self, key: &str) -> Option<u64> {
        let mut map = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(rec) = map.get_mut(key) {
            if let Some(until) = rec.locked_until {
                if until > now {
                    return Some((until - now).as_secs().max(1));
                }
                rec.locked_until = None;
                rec.failed_at.clear();
            }
        }
        None
    }

    pub fn record_failure(&self, key: &str) -> Option<u64> {
        const MAX_TRACKED_KEYS: usize = 16_384;
        let mut map = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let window = Duration::from_secs(RATE_WINDOW_SECS);
        if map.len() > 1024 {
            map.retain(|_, rec| {
                let locked = rec.locked_until.map(|u| u > now).unwrap_or(false);
                let recent = rec.failed_at.iter().any(|t| now.duration_since(*t) < window);
                locked || recent
            });
        }
        // 分布式爆破防内存膨胀：过期清理后若仍达上限，优先驱逐非锁定/最旧条目
        if map.len() >= MAX_TRACKED_KEYS && !map.contains_key(key) {
            let victim = map
                .iter()
                .min_by_key(|(_, rec)| {
                    let locked_prio = u8::from(rec.locked_until.is_some_and(|u| u > now));
                    let last_ts = rec.failed_at.last().copied().unwrap_or(now);
                    (locked_prio, last_ts)
                })
                .map(|(k, _)| k.clone());
            if let Some(k) = victim {
                map.remove(&k);
            }
        }
        let rec = map.entry(key.to_string()).or_default();
        rec.failed_at.retain(|t| now.duration_since(*t) < window);
        rec.failed_at.push(now);
        if rec.failed_at.len() >= MAX_FAILED_ATTEMPTS {
            rec.locked_until = Some(now + Duration::from_secs(LOCKOUT_SECS));
            return Some(LOCKOUT_SECS);
        }
        None
    }

    pub fn clear(&self, key: &str) {
        let mut map = self.records.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(key);
    }
}

fn sanitize_forwarded_ip_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return Some(ip.to_string());
    }
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return Some(sa.ip().to_string());
    }
    // 严格拒绝非 IP 任意伪造字符串，防止攻击者构造无限随机限流键绕过防爆破锁定
    None
}

fn is_trusted_proxy_peer(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                mapped.is_loopback() || mapped.is_private() || mapped.is_link_local()
            } else {
                let seg0 = v6.segments()[0];
                v6.is_loopback() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
            }
        }
    }
}

/// 根据配置与对端 TCP 地址解析限流客户端键：
/// - 仅在 `trust_proxy == true` 且直连对端为可信内网/本机反代（或单元测试未传 peer_addr）时读取转发头；
/// - 优先取 `X-Forwarded-For` 最右侧由可信反代追加的合法 IP（防止在仅追加 XFF 的 Caddy/Traefik/ALB/Cloudflare 反代后伪造 `X-Real-IP` 绕过防爆破），
///   仅当缺少合法 XFF 时再回退 `X-Real-IP`；
/// - 未开启 `trust_proxy`、直连来自公网直达或转发头无效时，始终使用内核提供的真实 TCP 对端 IP。
pub fn resolve_client_ip_key(
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
    trust_proxy: bool,
) -> String {
    let peer_is_trusted_proxy = peer_addr.map(|a| is_trusted_proxy_peer(a.ip())).unwrap_or(true);
    if trust_proxy && peer_is_trusted_proxy {
        // 逆序遍历全部同名转发头（兼容 HTTP/2 多帧重复 X-Forwarded-For / X-Real-IP 头），
        // 严格读取最右侧由可信反代追加的合法 IP，防止客户端伪造首个转发头绕过登录防爆破限流。
        for hv in headers.get_all("x-forwarded-for").iter().rev() {
            if let Ok(xff) = hv.to_str() {
                if let Some(last) = xff.rsplit(',').find_map(sanitize_forwarded_ip_token) {
                    return last;
                }
            }
        }
        for hv in headers.get_all("x-real-ip").iter().rev() {
            if let Ok(xri) = hv.to_str() {
                if let Some(clean) = sanitize_forwarded_ip_token(xri) {
                    return clean;
                }
            }
        }
    }
    peer_addr
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|| "direct".to_string())
}

fn default_token_ver() -> i64 {
    1
}

fn default_role_admin() -> String {
    "admin".to_string()
}

/// 注入到已鉴权请求扩展中的当前登录操作者身份（供权限校验、SSE 会话吊销核验、账号标签隔离与操作日志审计使用）。
#[derive(Debug, Clone)]
pub struct AuthPrincipal {
    pub username: String,
    pub role: String,
    /// 是否为环境变量/默认主管理员账号（区分主管理员全局版本号与子账号独立版本号）
    pub is_primary_admin: bool,
    /// 签发该 JWT 时的主体令牌版本号，供长连接 SSE 心跳周期复核是否已被改密/禁用/改角色吊销
    pub token_version: i64,
    /// 若通过开放 API Key 鉴权则记录对应密钥 ID（供 SSE 存活复核及禁止改密校验）
    pub api_key_id: Option<String>,
    /// 子账号允许访问的 Telegram 账号分组标签白名单（`admin` 或空数组表示不限）
    pub allowed_tags: Vec<String>,
}

impl AuthPrincipal {
    /// 判断当前登录主体是否处于账号标签分组隔离模式（非超级管理员且配置了标签白名单）。
    pub fn is_account_scoped(&self) -> bool {
        self.role != "admin" && !self.allowed_tags.is_empty()
    }

    /// 判断指定分组标签（自动剥离前导 `#` 与空白并忽略大小写）是否位于当前主体的授权标签白名单内。
    /// 非标签隔离模式（`admin` 或空 `allowed_tags`）恒返回 `true`；空标签恒返回 `false`。
    pub fn allows_tag(&self, raw_tag: &str) -> bool {
        let needle = raw_tag.trim().trim_start_matches('#').trim();
        if needle.is_empty() {
            return false;
        }
        if !self.is_account_scoped() {
            return true;
        }
        self.allowed_tags.iter().any(|allowed| {
            let norm = allowed.trim().trim_start_matches('#').trim();
            !norm.is_empty() && norm.eq_ignore_ascii_case(needle)
        })
    }

    /// 返回当前标签隔离主体的首个规范化授权标签（已剥离前导 `#` 与空白），用于导入/在线登录兜底归组。
    pub fn first_normalized_allowed_tag(&self) -> Option<String> {
        self.allowed_tags
            .iter()
            .map(|t| t.trim().trim_start_matches('#').trim())
            .find(|t| !t.is_empty())
            .map(String::from)
    }

    /// 判断当前主体是否有权查看/操作指定 Telegram 账号。
    pub fn allows_account(&self, acc: &crate::models::AccountRecord) -> bool {
        if !self.is_account_scoped() {
            return true;
        }
        acc.tags.iter().any(|t| self.allows_tag(t))
    }

    /// 校验单个账号访问权限，越权时返回 `403 Forbidden`。
    pub fn ensure_account_access(&self, acc: &crate::models::AccountRecord) -> AppResult<()> {
        if self.allows_account(acc) {
            return Ok(());
        }
        Err(AppError::forbidden(format!(
            "当前子账号仅授权访问标签 [{}] 下的账号，无权操作账号 {}",
            self.allowed_tags.join(" / "),
            acc.display_label()
        )))
    }

    /// 批量校验一组账号 ID 是否全部处于当前主体的标签授权范围内。
    pub fn ensure_account_ids_access(&self, storage: &Storage, ids: &[String]) -> AppResult<()> {
        if !self.is_account_scoped() || ids.is_empty() {
            return Ok(());
        }
        for id in ids {
            if let Some(acc) = storage.get_account(id)? {
                self.ensure_account_access(&acc)?;
            }
        }
        Ok(())
    }

    /// 面向任务/预设创建接口的严格批量账号授权校验：
    /// 当主体启用标签隔离时，若提交的账号 ID 中包含不存在或已删除的陈旧记录则直接拒绝，
    /// 避免任务启动后因 `task_allowed_for_principal` 要求全部引用账号均属于当前可见集而导致创建者反被 403 锁死。
    pub fn ensure_scoped_existing_account_ids_access(
        &self,
        storage: &Storage,
        ids: &[String],
    ) -> AppResult<()> {
        if !self.is_account_scoped() || ids.is_empty() {
            return Ok(());
        }
        for id in ids {
            let Some(acc) = storage.get_account(id)? else {
                return Err(AppError::bad_request(
                    "所选账号中包含不存在或已被删除的账号，请刷新账号列表后重试",
                ));
            };
            self.ensure_account_access(&acc)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub iat: i64,
    pub exp: i64,
    #[serde(default = "default_token_ver")]
    pub ver: i64,
    #[serde(default = "default_role_admin")]
    pub role: String,
}

#[derive(Debug, Deserialize)]
pub struct LoginPayload {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Deserialize)]
pub struct ChangePasswordPayload {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub username: String,
    pub role: String,
    pub allowed_tags: Vec<String>,
    pub token: String,
    pub expires_at: i64,
    pub is_default_password: bool,
}

const HASH_V2_ITERATIONS: u32 = 60_000;
const HASH_V3_PBKDF2_ITERATIONS: u32 = 100_000;

/// 生成标准 `v3` PBKDF2-HMAC-SHA256（100,000 轮随机盐）密码哈希。
pub fn hash_password(password: &str) -> String {
    let mut salt_bytes = [0u8; 16];
    rand::rng().fill(&mut salt_bytes);
    let salt = hex::encode(salt_bytes);
    let digest = compute_pbkdf2_sha256(&salt, password, HASH_V3_PBKDF2_ITERATIONS);
    format!("v3:{salt}:{digest}")
}

/// 判断存储的密码哈希是否需要无感升级到最新 `v3` PBKDF2-HMAC-SHA256 格式。
pub fn password_hash_needs_upgrade(stored: &str) -> bool {
    !stored.starts_with("v3:")
}

/// 校验候选密码是否匹配存储哈希（兼容 `v3` PBKDF2 与历史 `v2` / `v1` 格式，使用常量时间比对）。
pub fn verify_password_hash(stored: &str, candidate: &str) -> bool {
    let mut parts = stored.splitn(3, ':');
    let Some(ver) = parts.next() else {
        return false;
    };
    let Some(salt) = parts.next() else {
        return false;
    };
    let Some(expected) = parts.next() else {
        return false;
    };
    if salt.is_empty() || expected.is_empty() {
        return false;
    }
    let actual = match ver {
        "v3" => compute_pbkdf2_sha256(salt, candidate, HASH_V3_PBKDF2_ITERATIONS),
        "v2" => compute_stretched_sha256(salt, candidate, HASH_V2_ITERATIONS),
        "v1" => compute_salted_sha256(salt, candidate),
        _ => return false,
    };
    constant_time_eq(actual.as_bytes(), expected.as_bytes())
}

fn compute_pbkdf2_sha256(salt: &str, password: &str, iterations: u32) -> String {
    let mut dk = [0u8; 32];
    let _ = pbkdf2::pbkdf2::<Hmac<Sha256>>(password.as_bytes(), salt.as_bytes(), iterations, &mut dk);
    let encoded = hex::encode(dk);
    crate::telegram::account_ops::zeroize_slice(&mut dk);
    encoded
}

fn compute_salted_sha256(salt: &str, password: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    hasher.update(b":");
    hasher.update(password.as_bytes());
    hex::encode(hasher.finalize())
}

fn compute_stretched_sha256(salt: &str, password: &str, iterations: u32) -> String {
    let mut digest = {
        let mut h = Sha256::new();
        h.update(b"tgpanel-v2:");
        h.update(salt.as_bytes());
        h.update(b":");
        h.update(password.as_bytes());
        h.finalize()
    };
    for i in 1..iterations {
        let mut h = Sha256::new();
        h.update(digest);
        h.update(salt.as_bytes());
        h.update(password.as_bytes());
        h.update(i.to_le_bytes());
        digest = h.finalize();
    }
    hex::encode(digest)
}

#[allow(dead_code)]
pub fn issue_token(cfg: &AppConfig, username: &str) -> AppResult<(String, i64)> {
    issue_token_versioned(cfg, username, 1)
}

pub fn issue_token_versioned(
    cfg: &AppConfig,
    username: &str,
    token_version: i64,
) -> AppResult<(String, i64)> {
    issue_token_with_role(cfg, username, "admin", token_version)
}

/// 签发携带用户名、角色与全局版本号的 JWT 会话令牌。
pub fn issue_token_with_role(
    cfg: &AppConfig,
    username: &str,
    role: &str,
    token_version: i64,
) -> AppResult<(String, i64)> {
    let now = Utc::now().timestamp();
    let exp = now + cfg.session_ttl_hours * 3600;
    let claims = Claims {
        sub: username.to_string(),
        iat: now,
        exp,
        ver: token_version,
        role: role.to_string(),
    };
    let token = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(cfg.jwt_secret.as_bytes()),
    )
    .map_err(|e| AppError::internal(format!("生成登录令牌失败: {e}")))?;
    Ok((token, exp))
}

#[allow(dead_code)]
pub fn verify_token(cfg: &AppConfig, token: &str) -> Option<Claims> {
    verify_token_with_version(cfg, token, 1)
}

/// 仅校验 JWT 签名（显式锁定 HS256）与有效期并解析载荷（供主管理员全局版本号与子账号独立版本号分别核验）。
pub fn verify_token_claims(cfg: &AppConfig, token: &str) -> Option<Claims> {
    let validation = Validation::new(jsonwebtoken::Algorithm::HS256);
    decode::<Claims>(
        token,
        &DecodingKey::from_secret(cfg.jwt_secret.as_bytes()),
        &validation,
    )
    .ok()
    .map(|d| d.claims)
}

/// 校验 JWT 签名并比对指定令牌版本号（供单测与兼容调用使用）。
#[allow(dead_code)]
pub fn verify_token_with_version(
    cfg: &AppConfig,
    token: &str,
    expected_version: i64,
) -> Option<Claims> {
    let claims = verify_token_claims(cfg, token)?;
    if claims.ver != expected_version {
        return None;
    }
    Some(claims)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[allow(dead_code)]
pub fn verify_credentials(cfg: &AppConfig, username: &str, password: &str) -> bool {
    constant_time_eq(username.trim().as_bytes(), cfg.admin_username.as_bytes())
        && constant_time_eq(password.as_bytes(), cfg.admin_password.as_bytes())
}

pub fn verify_credentials_with_storage(
    cfg: &AppConfig,
    storage: &Storage,
    username: &str,
    password: &str,
) -> bool {
    if !constant_time_eq(username.trim().as_bytes(), cfg.admin_username.as_bytes()) {
        return false;
    }
    match storage.get_admin_password_hash() {
        Ok(Some(stored_hash)) => verify_password_hash(&stored_hash, password),
        Ok(None) => constant_time_eq(password.as_bytes(), cfg.admin_password.as_bytes()),
        Err(e) => {
            tracing::error!("读取管理员密码哈希失败，按安全 fail-closed 策略拒绝校验: {e}");
            false
        }
    }
}

pub fn is_using_default_password(cfg: &AppConfig, storage: &Storage) -> bool {
    if !cfg.is_default_password {
        return false;
    }
    storage
        .get_admin_password_hash()
        .ok()
        .flatten()
        .is_none()
}

/// 生成长期开放 API Key（格式 `tghub_<48位随机十六进制>`），返回 `(明文密钥, 展示前缀, SHA-256 哈希)`。
pub fn generate_api_key() -> (String, String, String) {
    let mut raw_bytes = [0u8; 24];
    rand::rng().fill(&mut raw_bytes);
    let body = hex::encode(raw_bytes);
    crate::telegram::account_ops::zeroize_slice(&mut raw_bytes);
    let raw = format!("tghub_{body}");
    let short_body: String = body.chars().take(8).collect();
    let prefix = format!("tghub_{short_body}");
    let hash = hash_api_key(&raw);
    (raw, prefix, hash)
}

/// 计算 API Key 的 SHA-256 十六进制哈希（数据库绝不存明文密钥）。
pub fn hash_api_key(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.trim().as_bytes());
    hex::encode(h.finalize())
}

/// 从 API Key 的 SHA-256 哈希派生稳定的 60-bit 正整数版本指纹，供长连接 SSE 心跳核验密钥是否已被轮换。
pub(crate) fn api_key_hash_version(key_hash: &str) -> i64 {
    let prefix: String = key_hash.trim().chars().take(15).collect();
    i64::from_str_radix(&prefix, 16)
        .ok()
        .filter(|v| *v > 0)
        .unwrap_or(1)
}

/// 按 RFC 6750 提取 `Authorization: Bearer <token>` 中的凭据（忽略方案大小写并兼容多余空格）。
fn extract_bearer_value(req: &Request) -> Option<&str> {
    let auth = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())?;
    let trimmed = auth.trim_start();
    let (scheme, rest) = trimmed.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        let val = rest.trim();
        if !val.is_empty() {
            return Some(val);
        }
    }
    None
}

/// 判断请求是否显式携带了非空 `X-API-Key` 头（即使格式不合法也绝不回退到 Cookie 鉴权，
/// 确保与 CSRF 中间件对 `X-API-Key` 的豁免语义严格一致）。
pub fn has_non_empty_api_key_header(req: &Request) -> bool {
    req.headers()
        .get("x-api-key")
        .and_then(|h| h.to_str().ok())
        .is_some_and(|v| !v.trim().is_empty())
}

/// 从请求头提取长期 API Key（支持 `X-API-Key: tghub_...` 或 `Authorization: Bearer tghub_...`）。
pub fn extract_api_key_from_request(req: &Request) -> Option<String> {
    if let Some(v) = req.headers().get("x-api-key").and_then(|h| h.to_str().ok()) {
        let t = v.trim();
        if t.starts_with("tghub_") && t.len() >= 20 {
            return Some(t.to_string());
        }
    }
    if let Some(t) = extract_bearer_value(req) {
        if t.starts_with("tghub_") && t.len() >= 20 {
            return Some(t.to_string());
        }
    }
    None
}

pub fn extract_token_from_request(req: &Request) -> Option<String> {
    // 1. Authorization: Bearer <token>
    if let Some(t) = extract_bearer_value(req) {
        return Some(t.to_string());
    }

    // 2. Cookie header（遍历全部 Cookie 头帧以兼容 HTTP/2 RFC 9113 多 cookie 头拆分）
    let cookie_prefix = format!("{AUTH_COOKIE_NAME}=");
    for hv in req.headers().get_all(header::COOKIE) {
        if let Ok(cookie_hdr) = hv.to_str() {
            for part in cookie_hdr.split(';') {
                let trimmed = part.trim();
                if let Some(val) = trimmed.strip_prefix(&cookie_prefix) {
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
    }

    // 3. Query param ?token=... 仅限 SSE 端点（防止普通 API 请求 URL 携带 JWT 泄漏到反向代理/服务端访问日志）
    let req_path = req.uri().path();
    if matches!(req_path, "/events" | "/api/events") {
        if let Some(q) = req.uri().query() {
            for pair in q.split('&') {
                if let Some(val) = pair.strip_prefix("token=") {
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
    }

    None
}

fn build_auth_cookie(cfg: &AppConfig, token: String) -> Cookie<'static> {
    let mut cookie = Cookie::new(AUTH_COOKIE_NAME, token);
    cookie.set_path("/");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(cfg.cookie_secure);
    cookie.set_max_age(time::Duration::hours(cfg.session_ttl_hours));
    cookie
}

/// 按密钥 ID 节流 `touch_api_key_last_used`（每 60 秒最多落库一次），
/// 防止 Prometheus / 外部集成高频轮询在 SQLite 模式下触发写锁放大。
pub(crate) fn should_touch_api_key_last_used(key_id: &str) -> bool {
    const TOUCH_INTERVAL_SECS: u64 = 60;
    const MAX_KEYS: usize = 1024;
    static LAST_TOUCH: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let map_lock = LAST_TOUCH.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_lock.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let ttl = Duration::from_secs(TOUCH_INTERVAL_SECS);
    if map.len() > 256 {
        map.retain(|_, ts| now.duration_since(*ts) < ttl);
    }
    if let Some(prev) = map.get(key_id) {
        if now.duration_since(*prev) < ttl {
            return false;
        }
    }
    if map.len() >= MAX_KEYS && !map.contains_key(key_id) {
        if let Some(oldest) = map.iter().min_by_key(|(_, ts)| **ts).map(|(k, _)| k.clone()) {
            map.remove(&oldest);
        }
    }
    map.insert(key_id.to_string(), now);
    true
}

/// 基础登录鉴权中间件：校验 JWT 签名及对应主体版本号（主管理员校验全局版本、子账号校验专属版本），
/// 并将操作者身份注入请求扩展；同时按角色强制执行 RBAC 访问边界。
pub async fn require_auth_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    // 0. 优先识别开放 API Key（`X-API-Key: tghub_...` 或 `Authorization: Bearer tghub_...`）
    let explicit_api_key_hdr = has_non_empty_api_key_header(&req);
    if let Some(raw_key) = extract_api_key_from_request(&req) {
        let key_hash = hash_api_key(&raw_key);
        let st_lookup = state.storage.clone();
        let rec_opt = tokio::task::spawn_blocking(move || st_lookup.get_api_key_by_hash(&key_hash))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        let Some(rec) = rec_opt else {
            return AppError::unauthorized("无效的 API Key，请检查密钥是否已吊销或拼写错误")
                .into_response();
        };
        if !rec.enabled {
            return AppError::unauthorized("该 API Key 已被禁用，请在控制台重新启用")
                .into_response();
        }
        let method = req.method().as_str().to_string();
        let path = req.uri().path().to_string();
        if !role_allows_route(&rec.role, &method, &path) {
            return (
                axum::http::StatusCode::FORBIDDEN,
                Json(json!({
                    "error": format!("当前 API Key 角色（{}）无权访问此接口", role_label(&rec.role))
                })),
            )
                .into_response();
        }
        if should_touch_api_key_last_used(&rec.id) {
            let st_touch = state.storage.clone();
            let key_id = rec.id.clone();
            tokio::task::spawn_blocking(move || {
                let _ = st_touch.touch_api_key_last_used(&key_id);
            });
        }
        let allowed_tags = if rec.role == "admin" {
            Vec::new()
        } else {
            rec.allowed_tags
        };
        let key_ver = api_key_hash_version(&rec.key_hash);
        req.extensions_mut().insert(AuthPrincipal {
            username: format!("apikey:{}", rec.name),
            role: rec.role,
            is_primary_admin: false,
            token_version: key_ver,
            api_key_id: Some(rec.id),
            allowed_tags,
        });
        return next.run(req).await;
    } else if explicit_api_key_hdr {
        return AppError::unauthorized("无效的 API Key，请检查密钥是否已吊销或拼写错误")
            .into_response();
    }

    let token = extract_token_from_request(&req);
    let Some(tok) = token else {
        return AppError::unauthorized("未登录或登录已过期，请重新登录").into_response();
    };
    let Some(claims) = verify_token_claims(&state.config, &tok) else {
        return AppError::unauthorized("未登录或登录已过期，请重新登录").into_response();
    };

    // 按主体分别校验令牌版本：主管理员须同时满足 sub 匹配且 claims.role == "admin"，防止重名或配置变更导致子账号 JWT 提权为主管理员
    let is_primary_admin = claims.role == "admin"
        && constant_time_eq(claims.sub.trim().as_bytes(), state.config.admin_username.as_bytes());
    let (effective_role, allowed_tags) = if is_primary_admin {
        let expected_ver = state.token_version.load(Ordering::Acquire);
        if claims.ver != expected_ver {
            return AppError::unauthorized("未登录或登录已过期，请重新登录").into_response();
        }
        ("admin".to_string(), Vec::new())
    } else {
        let storage_for_user = state.storage.clone();
        let sub_username = claims.sub.clone();
        let lookup = tokio::task::spawn_blocking(move || {
            storage_for_user.get_panel_user_by_username(&sub_username)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
        match lookup {
            Some(u) if u.enabled && claims.ver == u.token_version => {
                let tags = if u.role == "admin" {
                    Vec::new()
                } else {
                    u.allowed_tags
                };
                (u.role, tags)
            }
            Some(u) if !u.enabled => {
                return AppError::unauthorized("当前子账号已被管理员禁用，请重新登录")
                    .into_response();
            }
            _ => {
                return AppError::unauthorized("登录会话已失效或权限已变更，请重新登录")
                    .into_response();
            }
        }
    };

    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    if !role_allows_route(&effective_role, &method, &path) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            Json(json!({
                "error": format!("当前角色（{}）无权执行此操作，请联系超级管理员", role_label(&effective_role))
            })),
        )
            .into_response();
    }

    req.extensions_mut().insert(AuthPrincipal {
        username: claims.sub,
        role: effective_role,
        is_primary_admin,
        token_version: claims.ver,
        api_key_id: None,
        allowed_tags,
    });
    next.run(req).await
}

/// 将角色枚举转为中文标签，用于提示与审计展示。
pub fn role_label(role: &str) -> &'static str {
    match role {
        "admin" => "超级管理员",
        "operator" => "运营员",
        "support" => "仅客服回复",
        _ => "受限用户",
    }
}

/// 统一 RBAC 路由权限策略表（`path` 为 Axum 嵌套后的 `/...` 相对路径或 `/api/...` 路径）：
/// - `admin`：全权限；
/// - `operator`：允许全部日常运营操作，但禁止子账号管理、导出协议号 ZIP、修改全局数据库/系统备份恢复；
/// - `support`：仅允许查看概览/账号列表/模板/自动回复规则、修改自己密码，以及完整使用聚合收件箱与聊天历史回复。
pub fn role_allows_route(role: &str, method: &str, raw_path: &str) -> bool {
    if role == "admin" {
        return true;
    }
    let path = raw_path.strip_prefix("/api").unwrap_or(raw_path);

    // 超级管理员专属路由（子账号管理、API Key 管理、协议号导出、批量安全加固、系统级存储/MySQL/备份恢复、审计日志清空、告警与翻译探针、单号二步验证/踢设备）
    if path.starts_with("/users")
        || path.starts_with("/api-keys")
        || path.starts_with("/accounts/export")
        || path == "/accounts/batch-security"
        || path.starts_with("/system/backup")
        || path.starts_with("/system/mysql")
        || path.starts_with("/system/metrics")
        || path.starts_with("/system/auto-deletes")
        || path.starts_with("/system/storage")
        || (path == "/logs" && method == "DELETE")
        || path == "/notifications/test"
        || path == "/notifications/daily-digest"
        || path == "/notifications/event-webhook-test"
        || path.starts_with("/notifications/event-webhook-logs")
        || path == "/settings/translate-test"
        || (path.starts_with("/bots/") && path.ends_with("/set-alert-bot"))
        || path
            .strip_prefix("/accounts/")
            .and_then(|rest| rest.split_once('/'))
            .is_some_and(|(id, tail)| {
                !id.is_empty()
                    && matches!(
                        tail,
                        "2fa"
                            | "2fa/decline-reset"
                            | "devices"
                            | "devices/kick"
                            | "devices/ttl"
                            | "web-sessions"
                            | "web-sessions/kick"
                            | "privacy"
                    )
            })
    {
        return false;
    }
    if role == "operator" {
        // 运营员可读设置但不可修改全局系统设置
        if path == "/settings" && method != "GET" {
            return false;
        }
        return true;
    }
    // 严格 fail-closed：未知或异常角色一律拒绝访问，防止越权落入 support 白名单
    if role != "support" {
        return false;
    }

    // support（仅客服回复）：白名单放行（聚合收件箱、聊天历史回复、私聊自动回复规则、只读知识库与个人改密）
    if path == "/events"
        || path == "/auth/password"
        || path == "/dashboard"
        || path == "/inbox"
        || path.starts_with("/inbox/")
        || path.starts_with("/auto-reply")
        || path == "/broadcast/image"
        || path == "/broadcast/media"
        || path == "/templates/preview"
        || (path == "/kb" && method == "GET")
        || (path == "/kb/test" && method == "POST")
        || (path == "/accounts" && method == "GET")
        || (path == "/settings" && method == "GET")
        || (path == "/templates" && (method == "GET" || method == "POST"))
        || (path == "/templates/batch-delete" && method == "POST")
        || (path.starts_with("/templates/") && method == "DELETE")
        || (path.starts_with("/tasks") && method == "GET")
        || (path == "/omni/inboxes" && method == "GET")
        || (path == "/omni/conversations" && method == "GET")
        || (path.starts_with("/omni/conversations/")
            && matches!(method, "GET" | "POST" | "PATCH"))
        || (path == "/omni/contacts" && method == "GET")
        || (path == "/omni/contacts/export" && method == "GET")
        || (path == "/omni/contacts/merge" && method == "POST")
        || (path.starts_with("/omni/contacts/") && method == "PATCH")
        || (path == "/omni/macros" && (method == "GET" || method == "POST"))
        || (path.starts_with("/omni/macros/") && method == "DELETE")
        || (path == "/omni/analytics" && method == "GET")
    {
        return true;
    }
    // 放行聊天历史相关全部子路径：/accounts/{id}/dialogs* 与 /accounts/{id}/messages*（按精确路径段校验，防特殊账号 ID 绕过）
    if let Some((id, tail)) = path
        .strip_prefix("/accounts/")
        .and_then(|rest| rest.split_once('/'))
    {
        if !id.is_empty()
            && (tail == "dialogs"
                || tail.starts_with("dialogs/")
                || tail == "messages"
                || tail.starts_with("messages/"))
        {
            if method != "GET"
                && (tail == "dialogs/folders" || tail.starts_with("dialogs/folders/"))
            {
                return false;
            }
            return true;
        }
    }
    // 放行单条/批量任务的启停/改名/删除路由进入 Handler，由资源级校验限制 support 仅可操作 AutoReply 任务
    if path.starts_with("/tasks/")
        && !matches!(path, "/tasks/stop-all" | "/tasks/purge-finished")
        && (method == "DELETE"
            || method == "PATCH"
            || (method == "POST"
                && (path == "/tasks/batch"
                    || path.ends_with("/stop")
                    || path.ends_with("/resume"))))
    {
        return true;
    }
    false
}

pub async fn login_handler(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(payload): Json<LoginPayload>,
) -> AppResult<(CookieJar, Json<LoginResponse>)> {
    let client_key = resolve_client_ip_key(&headers, Some(peer_addr), state.config.trust_proxy);
    if let Some(rem) = state.login_limiter.check_locked(&client_key) {
        return Err(AppError::too_many_requests(format!(
            "登录失败次数过多，请 {rem} 秒后再试"
        )));
    }

    if payload.username.len() > 128
        || payload.password.len() > 512
        || payload.password.chars().count() > 128
    {
        return Err(AppError::bad_request("用户名或密码长度超出限制"));
    }
    let input_user = payload.username.trim().to_string();
    let input_pass = payload.password.clone();
    if input_user.is_empty() || input_pass.is_empty() {
        return Err(AppError::bad_request("请输入用户名和密码"));
    }
    let cfg_for_auth = state.config.clone();
    let storage_for_auth = state.storage.clone();
    let global_ver = state.token_version.load(Ordering::Acquire);

    // 将 100,000 轮 PBKDF2 密码校验、哈希无感升级及默认口令状态检查一并卸载至阻塞线程池，防止卡顿 Tokio 异步工作线程
    enum AuthOutcome {
        Ok {
            username: String,
            role: String,
            allowed_tags: Vec<String>,
            token_ver: i64,
            is_default_password: bool,
        },
        Disabled,
        Invalid,
    }

    let outcome = tokio::task::spawn_blocking(move || {
        // 1. 优先校验主管理员账号（无落库哈希时同样对错密执行等量 PBKDF2 拉伸，消除基于响应耗时的管理员用户名探测侧信道）
        if constant_time_eq(input_user.as_bytes(), cfg_for_auth.admin_username.as_bytes()) {
            let stored_hash = match storage_for_auth.get_admin_password_hash() {
                Ok(h) => h,
                Err(e) => {
                    tracing::error!("读取管理员密码哈希失败，按安全 fail-closed 策略拒绝校验: {e}");
                    let _ = compute_pbkdf2_sha256(
                        "tg_panel_timing_equalize_salt",
                        &input_pass,
                        HASH_V3_PBKDF2_ITERATIONS,
                    );
                    return AuthOutcome::Invalid;
                }
            };
            let matched = match stored_hash.as_deref() {
                Some(h) => verify_password_hash(h, &input_pass),
                None => {
                    let eq = constant_time_eq(
                        input_pass.as_bytes(),
                        cfg_for_auth.admin_password.as_bytes(),
                    );
                    if !eq {
                        let _ = compute_pbkdf2_sha256(
                            "tg_panel_timing_equalize_salt",
                            &input_pass,
                            HASH_V3_PBKDF2_ITERATIONS,
                        );
                    }
                    eq
                }
            };
            if matched {
                if let Some(existing_hash) = stored_hash.as_deref() {
                    if password_hash_needs_upgrade(existing_hash) {
                        let upgraded = hash_password(&input_pass);
                        let _ = storage_for_auth.set_admin_password_hash(&upgraded);
                    }
                }
                let is_default_password =
                    is_using_default_password(&cfg_for_auth, &storage_for_auth);
                return AuthOutcome::Ok {
                    username: cfg_for_auth.admin_username.clone(),
                    role: "admin".to_string(),
                    allowed_tags: Vec::new(),
                    token_ver: global_ver,
                    is_default_password,
                };
            }
            return AuthOutcome::Invalid;
        }
        // 2. 校验团队子账号（先验密再判禁用，防止未认证用户名枚举并确保错误密码计入 IP 限流）
        if let Ok(Some(mut sub_user)) = storage_for_auth.get_panel_user_by_username(&input_user) {
            if verify_password_hash(&sub_user.password_hash, &input_pass) {
                if !sub_user.enabled {
                    return AuthOutcome::Disabled;
                }
                if password_hash_needs_upgrade(&sub_user.password_hash) {
                    let upgraded = hash_password(&input_pass);
                    let now = crate::storage::now_str();
                    match storage_for_auth.change_panel_user_password_atomic(
                        &sub_user.id,
                        &upgraded,
                        &now,
                        false,
                    ) {
                        Ok(Some(live)) => sub_user = live,
                        Ok(None) => return AuthOutcome::Disabled,
                        Err(_) => {}
                    }
                }
                let allowed_tags = if sub_user.role == "admin" {
                    Vec::new()
                } else {
                    sub_user.allowed_tags
                };
                return AuthOutcome::Ok {
                    username: sub_user.username,
                    role: sub_user.role,
                    allowed_tags,
                    token_ver: sub_user.token_version.max(1),
                    is_default_password: false,
                };
            }
            return AuthOutcome::Invalid;
        }
        // 不存在的用户名同样执行一轮等量 PBKDF2 拉伸，消除基于响应耗时的子账号用户名枚举侧信道
        let _ = compute_pbkdf2_sha256(
            "tg_panel_timing_equalize_salt",
            &input_pass,
            HASH_V3_PBKDF2_ITERATIONS,
        );
        AuthOutcome::Invalid
    })
    .await
    .map_err(|e| AppError::internal(format!("登录密码校验线程异常: {e}")))?;

    let (username, authed_role, allowed_tags, token_ver, is_default_password) = match outcome {
        AuthOutcome::Ok {
            username,
            role,
            allowed_tags,
            token_ver,
            is_default_password,
        } => (username, role, allowed_tags, token_ver, is_default_password),
        AuthOutcome::Disabled => {
            return Err(AppError::unauthorized("该账号已被管理员禁用"));
        }
        AuthOutcome::Invalid => {
            if let Some(lock_secs) = state.login_limiter.record_failure(&client_key) {
                return Err(AppError::too_many_requests(format!(
                    "连续登录失败次数过多，已临时锁定 {lock_secs} 秒"
                )));
            }
            return Err(AppError::unauthorized("用户名或密码不正确"));
        }
    };

    state.login_limiter.clear(&client_key);
    let (token, expires_at) =
        issue_token_with_role(&state.config, &username, &authed_role, token_ver)?;
    let cookie = build_auth_cookie(&state.config, token.clone());

    state.tasks.append_audit_log(
        "-",
        "控制台登录",
        "成功",
        &format!("角色：{} · IP：{client_key}", role_label(&authed_role)),
        &username,
    );

    Ok((
        jar.add(cookie),
        Json(LoginResponse {
            username,
            role: authed_role,
            allowed_tags,
            token,
            expires_at,
            is_default_password,
        }),
    ))
}

/// 退出登录并清除认证 Cookie（对齐 `http_only` / `same_site` / `secure` 属性，确保 HTTPS 反代下也能可靠清除）。
pub async fn logout_handler(State(state): State<AppState>, jar: CookieJar) -> impl IntoResponse {
    let mut cookie = Cookie::from(AUTH_COOKIE_NAME);
    cookie.set_path("/");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(state.config.cookie_secure);
    (jar.remove(cookie), Json(json!({ "ok": true })))
}

pub async fn me_handler(State(state): State<AppState>, req: Request) -> impl IntoResponse {
    // 优先支持开放 API Key 自检（供 n8n / 外部脚本验证密钥角色与授权标签范围）
    let explicit_api_key_hdr = has_non_empty_api_key_header(&req);
    if let Some(raw_key) = extract_api_key_from_request(&req) {
        let key_hash = hash_api_key(&raw_key);
        let st_lookup = state.storage.clone();
        let rec_opt = tokio::task::spawn_blocking(move || st_lookup.get_api_key_by_hash(&key_hash))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        if let Some(rec) = rec_opt {
            if rec.enabled {
                let allowed_tags = if rec.role == "admin" {
                    Vec::new()
                } else {
                    rec.allowed_tags
                };
                return Json(json!({
                    "authenticated": true,
                    "auth_kind": "api_key",
                    "username": format!("apikey:{}", rec.name),
                    "role": rec.role,
                    "allowed_tags": allowed_tags,
                    "is_default_password": false,
                }));
            }
        }
        return Json(json!({
            "authenticated": false,
            "username": null,
            "role": null,
            "allowed_tags": Vec::<String>::new(),
            "is_default_password": false,
        }));
    } else if explicit_api_key_hdr {
        return Json(json!({
            "authenticated": false,
            "username": null,
            "role": null,
            "allowed_tags": Vec::<String>::new(),
            "is_default_password": false,
        }));
    }

    let expected_ver = state.token_version.load(Ordering::Acquire);
    if let Some(tok) = extract_token_from_request(&req) {
        if let Some(claims) = verify_token_claims(&state.config, &tok) {
            let is_primary = claims.role == "admin"
                && constant_time_eq(
                    claims.sub.trim().as_bytes(),
                    state.config.admin_username.as_bytes(),
                );
            if is_primary {
                if claims.ver == expected_ver {
                    let cfg_dp = state.config.clone();
                    let st_dp = state.storage.clone();
                    let is_def = tokio::task::spawn_blocking(move || {
                        is_using_default_password(&cfg_dp, &st_dp)
                    })
                    .await
                    .unwrap_or(false);
                    return Json(json!({
                        "authenticated": true,
                        "username": claims.sub,
                        "role": "admin",
                        "allowed_tags": Vec::<String>::new(),
                        "is_default_password": is_def,
                    }));
                }
            } else {
                let storage_for_me = state.storage.clone();
                let sub_username = claims.sub.clone();
                let user_opt = tokio::task::spawn_blocking(move || {
                    storage_for_me.get_panel_user_by_username(&sub_username)
                })
                .await
                .ok()
                .and_then(Result::ok)
                .flatten();
                if let Some(u) = user_opt {
                    if u.enabled && claims.ver == u.token_version {
                        let allowed_tags = if u.role == "admin" {
                            Vec::new()
                        } else {
                            u.allowed_tags
                        };
                        return Json(json!({
                            "authenticated": true,
                            "username": u.username,
                            "role": u.role,
                            "allowed_tags": allowed_tags,
                            "is_default_password": false,
                        }));
                    }
                }
            }
        }
    }
    // 未登录态禁止泄露实例是否仍在使用默认密码（防止公网匿名探测弱口令实例）
    Json(json!({
        "authenticated": false,
        "username": null,
        "role": null,
        "allowed_tags": Vec::<String>::new(),
        "is_default_password": false,
    }))
}

pub async fn change_password_handler(
    State(state): State<AppState>,
    axum::extract::Extension(principal): axum::extract::Extension<AuthPrincipal>,
    jar: CookieJar,
    Json(payload): Json<ChangePasswordPayload>,
) -> AppResult<(CookieJar, Json<serde_json::Value>)> {
    if principal.api_key_id.is_some() {
        return Err(AppError::forbidden("开放 API Key 不支持调用改密接口"));
    }
    if payload.current_password.len() > 512
        || payload.current_password.chars().count() > 128
        || payload.new_password.len() > 512
    {
        return Err(AppError::bad_request("密码长度超出限制"));
    }
    let new_pw = payload.new_password.trim().to_string();
    if new_pw.chars().count() < 6 {
        return Err(AppError::bad_request("新密码长度至少 6 位"));
    }
    if new_pw.chars().count() > 128 {
        return Err(AppError::bad_request("新密码长度不能超过 128 位"));
    }

    let is_primary = principal.is_primary_admin;

    let cfg_clone = state.config.clone();
    let storage_clone = state.storage.clone();
    let username_clone = principal.username.clone();
    let current_pw = payload.current_password.clone();

    // 将旧密码 PBKDF2 校验与新密码哈希生成卸载至阻塞线程池，且仅原子定向更新当前主体的密码与令牌版本（绝不覆写并发管理变更的 role/tags/enabled）
    let (next_ver, effective_role) = tokio::task::spawn_blocking(move || -> AppResult<(i64, String)> {
        if is_primary {
            if !verify_credentials_with_storage(
                &cfg_clone,
                &storage_clone,
                &cfg_clone.admin_username,
                &current_pw,
            ) {
                return Err(AppError::bad_request("当前密码不正确"));
            }
            let hashed = hash_password(&new_pw);
            storage_clone.set_admin_password_hash(&hashed)?;
            let ver = storage_clone.bump_token_version()?;
            Ok((ver, "admin".to_string()))
        } else {
            let user = storage_clone
                .get_panel_user_by_username(&username_clone)?
                .ok_or_else(|| AppError::not_found("子账号不存在"))?;
            if !user.enabled {
                return Err(AppError::unauthorized("当前子账号已被管理员禁用"));
            }
            if !verify_password_hash(&user.password_hash, &current_pw) {
                return Err(AppError::bad_request("当前密码不正确"));
            }
            let new_hash = hash_password(&new_pw);
            let now = crate::storage::now_str();
            let updated = storage_clone
                .change_panel_user_password_atomic(&user.id, &new_hash, &now, true)?
                .ok_or_else(|| AppError::unauthorized("当前子账号已被管理员禁用或删除"))?;
            Ok((updated.token_version.max(1), updated.role))
        }
    })
    .await
    .map_err(|e| AppError::internal(format!("改密密码哈希线程异常: {e}")))??;

    if is_primary {
        state.token_version.store(next_ver, Ordering::Release);
    }
    let (token, _) = issue_token_with_role(
        &state.config,
        &principal.username,
        &effective_role,
        next_ver,
    )?;
    let cookie = build_auth_cookie(&state.config, token);
    state.tasks.append_audit_log(
        "-",
        "修改登录密码",
        "成功",
        "已更新密码并强制注销当前账号在其他设备的旧会话",
        &principal.username,
    );
    Ok((
        jar.add(cookie),
        Json(json!({
            "ok": true,
            "is_default_password": false
        })),
    ))
}
