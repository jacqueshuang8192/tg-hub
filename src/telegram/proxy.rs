//! 代理地址解析、连通性测速与本地 HTTP CONNECT → SOCKS5/TCP 透明桥接。
//!
//! - 支持标准 SOCKS5 与 HTTP(S) 代理（含账密认证），并支持多行代理池解析；
//! - 桥接器对上游握手与双向拷贝设置 15 秒超时，并绑定子 `CancellationToken` 确保随客户端销毁立即释放端口。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use url::Url;

use crate::error::{AppError, AppResult};
use crate::models::{AccountConnection, AppSettings, ConnectionMode, ProxyConfig, ProxyType};

pub fn validate_proxy(cfg: &ProxyConfig) -> AppResult<()> {
    let addr = cfg.addr.trim();
    if addr.is_empty() {
        return Err(AppError::bad_request("请填写代理地址"));
    }
    if addr.len() > 255 {
        return Err(AppError::bad_request("代理地址长度不能超过 255 字符"));
    }
    if addr
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '@' | '?' | '#' | '\\'))
    {
        return Err(AppError::bad_request(
            "代理地址只填写 IP 或域名，不包含协议、端口或账号密码",
        ));
    }
    // Check accidental host:port in IPv4/domain and malformed bracket syntax (only balanced single `[ipv6]` allowed)
    let stripped = if addr.contains('[') || addr.contains(']') {
        let Some(inner) = addr.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
            return Err(AppError::bad_request(
                "代理地址格式无效，IPv6 地址请填写合法地址",
            ));
        };
        if inner.is_empty()
            || inner.contains('[')
            || inner.contains(']')
            || inner.parse::<Ipv6Addr>().is_err()
        {
            return Err(AppError::bad_request(
                "代理地址格式无效，IPv6 地址请填写合法地址",
            ));
        }
        inner
    } else {
        addr
    };
    if stripped.contains(':') && stripped.parse::<Ipv6Addr>().is_err() {
        return Err(AppError::bad_request(
            "地址和端口请分开填写；IPv6 地址可直接填写",
        ));
    }
    if cfg.port == 0 {
        return Err(AppError::bad_request("代理端口范围为 1–65535"));
    }
    if cfg.username.chars().any(|c| c.is_control())
        || cfg.password.chars().any(|c| c.is_control())
    {
        return Err(AppError::bad_request("代理用户名或密码不能包含换行或控制字符"));
    }
    if cfg.proxy_type == ProxyType::Socks5
        && (cfg.username.len() > 255 || cfg.password.len() > 255)
    {
        return Err(AppError::bad_request(
            "SOCKS5 代理用户名或密码长度不能超过 255 字节",
        ));
    }
    if cfg.username.len() > 512 || cfg.password.len() > 512 {
        return Err(AppError::bad_request(
            "代理用户名或密码长度不能超过 512 字节",
        ));
    }
    Ok(())
}

pub fn global_proxy_from_settings(settings: &AppSettings) -> AppResult<Option<ProxyConfig>> {
    if settings.proxy_mode != "proxy" {
        return Ok(None);
    }
    let cfg = ProxyConfig {
        proxy_type: settings.proxy_type,
        addr: settings.proxy_host.trim().to_string(),
        port: settings.proxy_port,
        username: settings.proxy_user.trim().to_string(),
        password: settings.proxy_pass.clone(),
    };
    validate_proxy(&cfg)?;
    Ok(Some(cfg))
}

pub fn resolve_account_proxy(
    conn: &AccountConnection,
    settings: &AppSettings,
) -> AppResult<Option<ProxyConfig>> {
    match conn.mode {
        ConnectionMode::Direct => Ok(None),
        ConnectionMode::Global => global_proxy_from_settings(settings),
        ConnectionMode::Proxy => {
            if conn.password_required && conn.password.is_empty() {
                return Err(AppError::bad_request("此账号的代理需要重新填写密码"));
            }
            let cfg = ProxyConfig {
                proxy_type: conn.proxy_type,
                addr: conn.addr.trim().to_string(),
                port: conn.port,
                username: conn.username.trim().to_string(),
                password: conn.password.clone(),
            };
            validate_proxy(&cfg)?;
            Ok(Some(cfg))
        }
    }
}

/// Build a `socks5://...` URL usable by `grammers-mtsender`.
/// If the user configured an HTTP proxy, spawns a tiny in-process local SOCKS5 -> HTTP CONNECT bridge
/// whose lifecycle is tied to the returned `ProxyGuard`.
pub struct ProxyGuard {
    pub socks5_url: String,
    cancel: Option<CancellationToken>,
    _bridge_task: Option<JoinHandle<()>>,
}

impl Drop for ProxyGuard {
    fn drop(&mut self) {
        if let Some(tok) = self.cancel.take() {
            tok.cancel();
        }
        if let Some(handle) = self._bridge_task.take() {
            handle.abort();
        }
    }
}

#[derive(Clone)]
enum LocalBridgeUpstream {
    Http(ProxyConfig),
    Socks5(ProxyConfig),
}

fn generate_local_bridge_token(len: usize) -> String {
    use rand::Rng;
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
}

fn socks5_creds_need_local_bridge(cfg: &ProxyConfig) -> bool {
    if cfg.username.is_empty() && cfg.password.is_empty() {
        return false;
    }
    // grammers-mtsender 0.12 不对 URL 中的 %XX 用户名/密码做解码，且对单边空账密不走 RFC 1929 鉴权
    cfg.username.is_empty() != cfg.password.is_empty()
        || urlencoding_component(&cfg.username) != cfg.username
        || urlencoding_component(&cfg.password) != cfg.password
}

async fn spawn_local_socks5_bridge(upstream: LocalBridgeUpstream) -> AppResult<ProxyGuard> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| AppError::internal(format!("启动本地代理桥接失败: {e}")))?;
    let local_addr = listener.local_addr()?;
    let local_user = generate_local_bridge_token(16);
    let local_pass = generate_local_bridge_token(24);
    let auth_user = Arc::new(local_user.clone());
    let auth_pass = Arc::new(local_pass.clone());
    let cancel = CancellationToken::new();
    let loop_cancel = cancel.clone();
    // 限制单条代理桥接器的最大并发隧道数，避免异常重连风暴派生无限协程
    let bridge_sem = Arc::new(Semaphore::new(64));

    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = loop_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let Ok(permit) = Arc::clone(&bridge_sem).try_acquire_owned() else {
                                debug!("local proxy bridge reached concurrent tunnel limit (64), dropping connection");
                                continue;
                            };
                            let up = upstream.clone();
                            let u = Arc::clone(&auth_user);
                            let p = Arc::clone(&auth_pass);
                            let child_cancel = loop_cancel.child_token();
                            tokio::spawn(async move {
                                let _permit = permit;
                                tokio::select! {
                                    biased;
                                    _ = child_cancel.cancelled() => {},
                                    res = handle_local_socks5_bridge(stream, up, &u, &p) => {
                                        if let Err(e) = res {
                                            debug!("local proxy bridge session ended: {e}");
                                        }
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            // 瞬态 accept 错误（如 ECONNABORTED / 临时 fd 紧张）不永久杀死本地代理桥接
                            debug!("local proxy bridge accept transient error: {e}");
                            tokio::select! {
                                biased;
                                _ = loop_cancel.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                            }
                        }
                    }
                }
            }
        }
    });

    Ok(ProxyGuard {
        socks5_url: format!("socks5://{local_user}:{local_pass}@127.0.0.1:{}", local_addr.port()),
        cancel: Some(cancel),
        _bridge_task: Some(task),
    })
}

pub async fn prepare_proxy_url(cfg: &ProxyConfig) -> AppResult<ProxyGuard> {
    validate_proxy(cfg)?;
    match cfg.proxy_type {
        ProxyType::Socks5 => {
            if socks5_creds_need_local_bridge(cfg) {
                return spawn_local_socks5_bridge(LocalBridgeUpstream::Socks5(cfg.clone())).await;
            }
            let host = format_url_host(&cfg.addr);
            let url = if cfg.username.is_empty() && cfg.password.is_empty() {
                format!("socks5://{host}:{}", cfg.port)
            } else {
                format!("socks5://{}:{}@{host}:{}", cfg.username, cfg.password, cfg.port)
            };
            Ok(ProxyGuard {
                socks5_url: url,
                cancel: None,
                _bridge_task: None,
            })
        }
        ProxyType::Http => {
            spawn_local_socks5_bridge(LocalBridgeUpstream::Http(cfg.clone())).await
        }
    }
}

fn format_url_host(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.parse::<Ipv6Addr>().is_ok() {
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    }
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

enum Socks5TargetAddr {
    V4([u8; 4]),
    Domain(String),
    V6([u8; 16]),
}

impl Socks5TargetAddr {
    fn as_authority_host(&self) -> String {
        match self {
            Self::V4(ip) => IpAddr::V4(Ipv4Addr::from(*ip)).to_string(),
            Self::Domain(d) => d.clone(),
            Self::V6(ip) => format!("[{}]", Ipv6Addr::from(*ip)),
        }
    }
}

/// Minimal authenticated RFC 1928/1929 SOCKS5 CONNECT server that tunnels traffic through an upstream
/// HTTP CONNECT proxy OR upstream SOCKS5 proxy (preserving raw special-character credentials).
async fn handle_local_socks5_bridge(
    mut client: TcpStream,
    upstream: LocalBridgeUpstream,
    expected_user: &str,
    expected_pass: &str,
) -> std::io::Result<()> {
    let hs_timeout = Duration::from_secs(15);

    // 1. Local SOCKS5 greeting + mandatory RFC 1929 per-instance auth + CONNECT request
    let (target_addr, target_port) = tokio::time::timeout(hs_timeout, async {
        let mut hdr = [0u8; 2];
        client.read_exact(&mut hdr).await?;
        if hdr[0] != 0x05 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "not socks5",
            ));
        }
        if hdr[1] == 0 {
            let _ = client.write_all(&[0x05, 0xFF]).await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "socks5 empty auth methods",
            ));
        }
        let mut methods = vec![0u8; hdr[1] as usize];
        client.read_exact(&mut methods).await?;
        if !methods.contains(&0x02) {
            let _ = client.write_all(&[0x05, 0xFF]).await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "socks5 bridge requires RFC 1929 auth",
            ));
        }
        client.write_all(&[0x05, 0x02]).await?;

        let mut auth_ver_ulen = [0u8; 2];
        client.read_exact(&mut auth_ver_ulen).await?;
        if auth_ver_ulen[0] != 0x01 {
            let _ = client.write_all(&[0x01, 0x01]).await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid rfc1929 version",
            ));
        }
        let mut ubuf = vec![0u8; auth_ver_ulen[1] as usize];
        client.read_exact(&mut ubuf).await?;
        let mut plen = [0u8; 1];
        client.read_exact(&mut plen).await?;
        let mut pbuf = vec![0u8; plen[0] as usize];
        client.read_exact(&mut pbuf).await?;
        let user_ok = constant_time_bytes_eq(ubuf.as_slice(), expected_user.as_bytes());
        let pass_ok = constant_time_bytes_eq(pbuf.as_slice(), expected_pass.as_bytes());
        crate::telegram::account_ops::zeroize_slice(&mut ubuf);
        crate::telegram::account_ops::zeroize_slice(&mut pbuf);
        if !(user_ok && pass_ok) {
            let _ = client.write_all(&[0x01, 0x01]).await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "invalid local bridge credentials",
            ));
        }
        client.write_all(&[0x01, 0x00]).await?;

        let mut req = [0u8; 4];
        client.read_exact(&mut req).await?;
        if req[0] != 0x05 || req[1] != 0x01 {
            let _ = client
                .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "only CONNECT supported",
            ));
        }

        let target_addr = match req[3] {
            0x01 => {
                let mut ip = [0u8; 4];
                client.read_exact(&mut ip).await?;
                Socks5TargetAddr::V4(ip)
            }
            0x03 => {
                let mut len = [0u8; 1];
                client.read_exact(&mut len).await?;
                let mut buf = vec![0u8; len[0] as usize];
                client.read_exact(&mut buf).await?;
                let domain = String::from_utf8_lossy(&buf).to_string();
                // 拒绝域名中包含 CRLF 或空白字符，防止拼接上游 HTTP CONNECT 请求头时发生头注入
                if domain.is_empty()
                    || domain
                        .chars()
                        .any(|c| c.is_control() || c.is_whitespace())
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid socks5 domain",
                    ));
                }
                Socks5TargetAddr::Domain(domain)
            }
            0x04 => {
                let mut ip = [0u8; 16];
                client.read_exact(&mut ip).await?;
                Socks5TargetAddr::V6(ip)
            }
            _ => {
                let _ = client
                    .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "bad atyp",
                ));
            }
        };
        let mut port_buf = [0u8; 2];
        client.read_exact(&mut port_buf).await?;
        let target_port = u16::from_be_bytes(port_buf);
        if target_port == 0 {
            let _ = client
                .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid socks5 target port 0",
            ));
        }
        Ok((target_addr, target_port))
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "socks5 handshake timeout"))??;

    // 2. Connect to upstream proxy and establish tunnel
    let mut up_stream = match upstream {
        LocalBridgeUpstream::Http(cfg) => {
            let up_host = format_url_host(&cfg.addr);
            let mut s = match tokio::time::timeout(
                hs_timeout,
                TcpStream::connect(format!("{up_host}:{}", cfg.port)),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    let _ = client
                        .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return Err(e);
                }
                Err(_) => {
                    let _ = client
                        .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "upstream HTTP proxy connect timeout",
                    ));
                }
            };
            let target_authority = format!("{}:{target_port}", target_addr.as_authority_host());
            let mut connect_req = format!(
                "CONNECT {target_authority} HTTP/1.1\r\nHost: {target_authority}\r\nProxy-Connection: Keep-Alive\r\n"
            );
            if !cfg.username.is_empty() || !cfg.password.is_empty() {
                let mut cred = format!("{}:{}", cfg.username, cfg.password);
                let mut b64 = base64::engine::general_purpose::STANDARD.encode(cred.as_bytes());
                // SAFETY: 清零栈/堆缓冲后立刻释放，不再作为 UTF-8 读取
                unsafe {
                    crate::telegram::account_ops::zeroize_slice(cred.as_bytes_mut());
                }
                connect_req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
                unsafe {
                    crate::telegram::account_ops::zeroize_slice(b64.as_bytes_mut());
                }
            }
            connect_req.push_str("\r\n");

            let header_str = tokio::time::timeout(hs_timeout, async {
                let write_res = s.write_all(connect_req.as_bytes()).await;
                unsafe {
                    crate::telegram::account_ops::zeroize_slice(connect_req.as_bytes_mut());
                }
                write_res?;
                let mut resp_buf = Vec::with_capacity(512);
                let mut byte = [0u8; 1];
                let mut header_complete = false;
                while resp_buf.len() < 8192 {
                    let n = s.read(&mut byte).await?;
                    if n == 0 {
                        break;
                    }
                    resp_buf.push(byte[0]);
                    if resp_buf.ends_with(b"\r\n\r\n") || resp_buf.ends_with(b"\n\n") {
                        header_complete = true;
                        break;
                    }
                }
                if !header_complete {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "HTTP proxy CONNECT response header truncated or exceeded 8 KiB",
                    ));
                }
                Ok::<String, std::io::Error>(String::from_utf8_lossy(&resp_buf).into_owned())
            })
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "HTTP proxy CONNECT handshake timeout",
                )
            })??;

            let status_line = header_str.lines().next().unwrap_or("").trim();
            if !is_http_connect_ok_status(status_line) {
                let _ = client
                    .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    format!("HTTP proxy CONNECT failed: {status_line}"),
                ));
            }
            s
        }
        LocalBridgeUpstream::Socks5(cfg) => {
            let up_host = format_url_host(&cfg.addr);
            let mut s = match tokio::time::timeout(
                hs_timeout,
                TcpStream::connect(format!("{up_host}:{}", cfg.port)),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    let _ = client
                        .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return Err(e);
                }
                Err(_) => {
                    let _ = client
                        .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "upstream SOCKS5 proxy connect timeout",
                    ));
                }
            };
            let up_res: std::io::Result<()> = tokio::time::timeout(hs_timeout, async {
                let has_auth = !cfg.username.is_empty() || !cfg.password.is_empty();
                if has_auth {
                    s.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
                } else {
                    s.write_all(&[0x05, 0x01, 0x00]).await?;
                }
                let mut greet = [0u8; 2];
                s.read_exact(&mut greet).await?;
                if greet[0] != 0x05 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "upstream is not socks5",
                    ));
                }
                match greet[1] {
                    0x00 => {}
                    0x02 => {
                        let u = cfg.username.as_bytes();
                        let p = cfg.password.as_bytes();
                        if u.len() > 255 || p.len() > 255 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "socks5 credentials too long",
                            ));
                        }
                        let mut pkt = Vec::with_capacity(3 + u.len() + p.len());
                        pkt.push(0x01);
                        pkt.push(u.len() as u8);
                        pkt.extend_from_slice(u);
                        pkt.push(p.len() as u8);
                        pkt.extend_from_slice(p);
                        let write_res = s.write_all(&pkt).await;
                        crate::telegram::account_ops::zeroize_slice(&mut pkt);
                        write_res?;
                        let mut aresp = [0u8; 2];
                        s.read_exact(&mut aresp).await?;
                        if aresp[0] != 0x01 || aresp[1] != 0x00 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::PermissionDenied,
                                "upstream socks5 auth rejected",
                            ));
                        }
                    }
                    _ => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "upstream socks5 rejected auth methods",
                        ));
                    }
                }
                let mut creq = Vec::with_capacity(24);
                creq.extend_from_slice(&[0x05, 0x01, 0x00]);
                match &target_addr {
                    Socks5TargetAddr::V4(ip) => {
                        creq.push(0x01);
                        creq.extend_from_slice(ip);
                    }
                    Socks5TargetAddr::Domain(d) => {
                        let db = d.as_bytes();
                        if db.len() > 255 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "target domain too long",
                            ));
                        }
                        creq.push(0x03);
                        creq.push(db.len() as u8);
                        creq.extend_from_slice(db);
                    }
                    Socks5TargetAddr::V6(ip) => {
                        creq.push(0x04);
                        creq.extend_from_slice(ip);
                    }
                }
                creq.extend_from_slice(&target_port.to_be_bytes());
                s.write_all(&creq).await?;

                let mut rep_hdr = [0u8; 4];
                s.read_exact(&mut rep_hdr).await?;
                if rep_hdr[0] != 0x05 || rep_hdr[1] != 0x00 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        format!("upstream socks5 CONNECT failed: 0x{:02x}", rep_hdr[1]),
                    ));
                }
                match rep_hdr[3] {
                    0x01 => {
                        let mut skip = [0u8; 6];
                        s.read_exact(&mut skip).await?;
                    }
                    0x03 => {
                        let mut dlen = [0u8; 1];
                        s.read_exact(&mut dlen).await?;
                        let mut skip = vec![0u8; dlen[0] as usize + 2];
                        s.read_exact(&mut skip).await?;
                    }
                    0x04 => {
                        let mut skip = [0u8; 18];
                        s.read_exact(&mut skip).await?;
                    }
                    _ => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "upstream socks5 invalid bind atyp",
                        ));
                    }
                }
                Ok(())
            })
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "upstream SOCKS5 handshake timeout",
                )
            })?;
            if let Err(e) = up_res {
                let _ = client
                    .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                return Err(e);
            }
            s
        }
    };

    // 3. Reply SOCKS5 success
    let local: SocketAddr = up_stream
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
    let (ip_bytes, port_bytes) = match local {
        SocketAddr::V4(v4) => (v4.ip().octets(), v4.port().to_be_bytes()),
        SocketAddr::V6(_) => ([0, 0, 0, 0], [0, 0]),
    };
    client
        .write_all(&[
            0x05,
            0x00,
            0x00,
            0x01,
            ip_bytes[0],
            ip_bytes[1],
            ip_bytes[2],
            ip_bytes[3],
            port_bytes[0],
            port_bytes[1],
        ])
        .await?;

    // 4. 双向透传隧道并在结束后显式半关闭连接释放上游代理资源
    let _ = tokio::io::copy_bidirectional(&mut client, &mut up_stream).await;
    let _ = client.shutdown().await;
    let _ = up_stream.shutdown().await;
    Ok(())
}

/// 恒定时间字节切片比较（用于本地 SOCKS5 桥接账密校验，避免逐字节短路时序侧信道）。
fn constant_time_bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 统一判断 HTTP 代理 `CONNECT` 响应状态行是否为 200 成功（兼容无原因短语的 `HTTP/1.1 200`）。
pub fn is_http_connect_ok_status(status_line: &str) -> bool {
    let mut parts = status_line.split_whitespace();
    let Some(proto) = parts.next() else {
        return false;
    };
    let Some(code) = parts.next() else {
        return false;
    };
    proto.to_ascii_uppercase().starts_with("HTTP/") && code == "200"
}

// ---------- Proxy Connectivity & Latency Test ----------

const TELEGRAM_DC2_IPV4: [u8; 4] = [149, 154, 167, 50];
const TELEGRAM_DC2_TARGET: &str = "149.154.167.50:443";

#[derive(Debug, Clone, Serialize)]
pub struct ProxyTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub target: String,
    pub message: String,
}

/// Test direct TCP reachability to Telegram DC2 (`149.154.167.50:443`).
pub async fn test_direct_connectivity() -> ProxyTestResult {
    let start = Instant::now();
    match tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(TELEGRAM_DC2_TARGET)).await
    {
        Ok(Ok(_stream)) => ProxyTestResult {
            ok: true,
            latency_ms: start.elapsed().as_millis() as u64,
            target: format!("Telegram DC2 ({TELEGRAM_DC2_TARGET})"),
            message: "直连 Telegram DC2 成功".into(),
        },
        Ok(Err(e)) => ProxyTestResult {
            ok: false,
            latency_ms: start.elapsed().as_millis() as u64,
            target: format!("Telegram DC2 ({TELEGRAM_DC2_TARGET})"),
            message: format!("直连失败：{e}"),
        },
        Err(_) => ProxyTestResult {
            ok: false,
            latency_ms: start.elapsed().as_millis() as u64,
            target: format!("Telegram DC2 ({TELEGRAM_DC2_TARGET})"),
            message: "直连超时（8 秒），服务器网络可能无法直连 Telegram，建议配置代理".into(),
        },
    }
}

/// Test SOCKS5 or HTTP CONNECT proxy handshake and end-to-end tunnel establishment to Telegram DC2.
pub async fn test_proxy_connectivity(cfg: &ProxyConfig) -> ProxyTestResult {
    if let Err(e) = validate_proxy(cfg) {
        return ProxyTestResult {
            ok: false,
            latency_ms: 0,
            target: format!("Telegram DC2 ({TELEGRAM_DC2_TARGET})"),
            message: e.to_string(),
        };
    }

    let start = Instant::now();
    let res = tokio::time::timeout(Duration::from_secs(10), async {
        match cfg.proxy_type {
            ProxyType::Socks5 => probe_socks5(cfg).await,
            ProxyType::Http => probe_http_connect(cfg).await,
        }
    })
    .await;

    let latency_ms = start.elapsed().as_millis() as u64;
    let target = format!("Telegram DC2 ({TELEGRAM_DC2_TARGET})");
    match res {
        Ok(Ok(())) => ProxyTestResult {
            ok: true,
            latency_ms,
            target,
            message: format!(
                "{} 代理连通 Telegram DC2 成功（{latency_ms} ms）",
                match cfg.proxy_type {
                    ProxyType::Socks5 => "SOCKS5",
                    ProxyType::Http => "HTTP CONNECT",
                }
            ),
        },
        Ok(Err(msg)) => ProxyTestResult {
            ok: false,
            latency_ms,
            target,
            message: msg,
        },
        Err(_) => ProxyTestResult {
            ok: false,
            latency_ms,
            target,
            message: "代理握手或连接 Telegram 超时（10 秒），请检查地址、端口及宿主机防火墙".into(),
        },
    }
}

async fn probe_socks5(cfg: &ProxyConfig) -> Result<(), String> {
    let host = format_url_host(&cfg.addr);
    let mut stream = TcpStream::connect(format!("{host}:{}", cfg.port))
        .await
        .map_err(|e| format!("无法连接到代理服务器 {host}:{}（{e}）", cfg.port))?;

    let has_auth = !cfg.username.is_empty() || !cfg.password.is_empty();
    if has_auth {
        stream
            .write_all(&[0x05, 0x02, 0x00, 0x02])
            .await
            .map_err(|e| format!("SOCKS5 握手发送失败：{e}"))?;
    } else {
        stream
            .write_all(&[0x05, 0x01, 0x00])
            .await
            .map_err(|e| format!("SOCKS5 握手发送失败：{e}"))?;
    }

    let mut choice = [0u8; 2];
    stream
        .read_exact(&mut choice)
        .await
        .map_err(|e| format!("SOCKS5 握手响应失败：{e}"))?;
    if choice[0] != 0x05 {
        return Err("目标端口返回的不是有效 SOCKS5 协议（请检查是否应选择 HTTP CONNECT）".into());
    }

    match choice[1] {
        0x00 => {}
        0x02 => {
            let ub = cfg.username.as_bytes();
            let pb = cfg.password.as_bytes();
            if ub.len() > 255 || pb.len() > 255 {
                return Err("SOCKS5 用户名或密码超过 255 字节限制".into());
            }
            let mut auth_req = Vec::with_capacity(3 + ub.len() + pb.len());
            auth_req.push(0x01);
            auth_req.push(ub.len() as u8);
            auth_req.extend_from_slice(ub);
            auth_req.push(pb.len() as u8);
            auth_req.extend_from_slice(pb);
            let write_res = stream.write_all(&auth_req).await;
            crate::telegram::account_ops::zeroize_slice(&mut auth_req);
            write_res.map_err(|e| format!("SOCKS5 认证发送失败：{e}"))?;
            let mut auth_resp = [0u8; 2];
            stream
                .read_exact(&mut auth_resp)
                .await
                .map_err(|e| format!("SOCKS5 认证响应失败：{e}"))?;
            if auth_resp[0] != 0x01 || auth_resp[1] != 0x00 {
                return Err("SOCKS5 代理用户名或密码认证失败".into());
            }
        }
        0xFF => return Err("SOCKS5 代理拒绝认证方式（可能需要填写用户名和密码）".into()),
        other => return Err(format!("SOCKS5 代理返回不支持的认证方式：0x{other:02X}")),
    }

    // CONNECT to Telegram DC2 IPv4:443
    let port_bytes = 443u16.to_be_bytes();
    let req = [
        0x05,
        0x01,
        0x00,
        0x01,
        TELEGRAM_DC2_IPV4[0],
        TELEGRAM_DC2_IPV4[1],
        TELEGRAM_DC2_IPV4[2],
        TELEGRAM_DC2_IPV4[3],
        port_bytes[0],
        port_bytes[1],
    ];
    stream
        .write_all(&req)
        .await
        .map_err(|e| format!("SOCKS5 CONNECT 发送失败：{e}"))?;

    let mut hdr = [0u8; 4];
    stream
        .read_exact(&mut hdr)
        .await
        .map_err(|e| format!("SOCKS5 CONNECT 响应失败：{e}"))?;
    if hdr[0] != 0x05 {
        return Err("SOCKS5 CONNECT 返回非法响应".into());
    }
    if hdr[1] != 0x00 {
        let reason = match hdr[1] {
            0x01 => "代理服务器内部错误",
            0x02 => "代理规则禁止访问目标地址",
            0x03 => "目标网络不可达",
            0x04 => "目标主机不可达",
            0x05 => "目标拒绝连接",
            0x06 => "TTL 超时",
            _ => "连接建立失败",
        };
        return Err(format!("代理连通失败：{reason}（SOCKS5 code 0x{:02X}）", hdr[1]));
    }
    Ok(())
}

async fn probe_http_connect(cfg: &ProxyConfig) -> Result<(), String> {
    let host = format_url_host(&cfg.addr);
    let mut stream = TcpStream::connect(format!("{host}:{}", cfg.port))
        .await
        .map_err(|e| format!("无法连接到 HTTP 代理 {host}:{}（{e}）", cfg.port))?;

    let mut req = format!(
        "CONNECT {TELEGRAM_DC2_TARGET} HTTP/1.1\r\nHost: {TELEGRAM_DC2_TARGET}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if !cfg.username.is_empty() || !cfg.password.is_empty() {
        let mut cred = format!("{}:{}", cfg.username, cfg.password);
        let mut b64 = base64::engine::general_purpose::STANDARD.encode(cred.as_bytes());
        unsafe {
            crate::telegram::account_ops::zeroize_slice(cred.as_bytes_mut());
        }
        req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
        unsafe {
            crate::telegram::account_ops::zeroize_slice(b64.as_bytes_mut());
        }
    }
    req.push_str("\r\n");
    let write_res = stream.write_all(req.as_bytes()).await;
    unsafe {
        crate::telegram::account_ops::zeroize_slice(req.as_bytes_mut());
    }
    write_res.map_err(|e| format!("HTTP CONNECT 请求发送失败：{e}"))?;

    let mut resp_buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    let mut header_complete = false;
    while resp_buf.len() < 4096 {
        let n = stream
            .read(&mut byte)
            .await
            .map_err(|e| format!("读取 HTTP 代理响应失败：{e}"))?;
        if n == 0 {
            break;
        }
        resp_buf.push(byte[0]);
        if resp_buf.ends_with(b"\r\n\r\n") || resp_buf.ends_with(b"\n\n") {
            header_complete = true;
            break;
        }
    }
    let header_str = String::from_utf8_lossy(&resp_buf);
    let raw_status_line = header_str.lines().next().unwrap_or("").trim();
    if header_complete && is_http_connect_ok_status(raw_status_line) {
        return Ok(());
    }
    if raw_status_line.split_whitespace().nth(1) == Some("407") {
        return Err("HTTP 代理需要鉴权或用户名/密码错误（407 Proxy Authentication Required）".into());
    }
    let safe_status_line: String = raw_status_line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(160)
        .collect::<String>()
        .trim()
        .to_string();
    if safe_status_line.is_empty() {
        return Err("HTTP 代理未返回有效状态行（请确认该端口是否为 SOCKS5 协议）".into());
    }
    if !header_complete {
        return Err(format!("HTTP 代理响应头未完整结束或超过 4 KiB：{safe_status_line}"));
    }
    Err(format!("HTTP 代理 CONNECT 被拒绝：{safe_status_line}"))
}

// ---------- Batch Proxy Pool Parser ----------

/// 剥离批量代理清单中常见的序号前缀（`1. `、`2、`、`- `、`• `）、外层成对引号与行尾逗号/分号。
fn sanitize_proxy_line_wrappers(raw: &str) -> &str {
    let mut s = raw.trim();
    for bullet in ["- ", "* ", "• ", "· "] {
        if let Some(rest) = s.strip_prefix(bullet) {
            s = rest.trim_start();
            break;
        }
    }
    let digit_len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=4).contains(&digit_len) && digit_len < s.len() {
        let after = &s[digit_len..];
        if let Some(rest) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
            .or_else(|| after.strip_prefix('、'))
            .or_else(|| after.strip_prefix('）'))
        {
            s = rest.trim_start();
        }
    }
    s = s.trim_end_matches(|c| matches!(c, ',' | ';')).trim();
    for q in ['"', '\'', '`'] {
        if let Some(inner) = s.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            s = inner.trim();
            break;
        }
    }
    s
}

/// 尝试解析 `host:port|user:pass`、`host:port;user:pass`、`host:port\tuser:pass` 或 `host:port user:pass` 代理商导出格式。
fn try_parse_delimited_host_port_auth(
    s: &str,
    proxy_type: ProxyType,
) -> Option<ProxyConfig> {
    for sep in ['|', ';', '\t', ' '] {
        if let Some((left, right)) = s.split_once(sep) {
            let left_clean = left.trim();
            let right_clean = right.trim();
            if left_clean.is_empty() || right_clean.is_empty() {
                continue;
            }
            if let Ok((addr, port)) = split_host_port(left_clean) {
                if !addr.is_empty() && port > 0 {
                    if let Some((u, p)) = right_clean.split_once(':') {
                        return Some(ProxyConfig {
                            proxy_type,
                            addr,
                            port,
                            username: u.to_string(),
                            password: p.to_string(),
                        });
                    }
                }
            }
        }
    }
    None
}

/// Parse multi-line proxy list supporting:
/// - `socks5://user:pass@host:port` / `socks5://host:port`
/// - `http://user:pass@host:port` / `http://host:port`
/// - `socks5://host:port:user:pass` / `http://host:port:user:pass`
/// - `user:pass@host:port`
/// - `host:port:user:pass`
/// - `host:port|user:pass` / `host:port;user:pass` / `host:port user:pass`
/// - `host:port`
pub fn parse_proxy_lines(raw: &str, default_type: ProxyType) -> AppResult<Vec<ProxyConfig>> {
    let cleaned = raw.replace(
        ['\u{feff}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}'],
        "",
    );
    let mut out = Vec::new();
    for (idx, line) in cleaned.lines().enumerate() {
        let raw_trimmed = line.trim();
        if raw_trimmed.is_empty() || raw_trimmed.starts_with('#') || raw_trimmed.starts_with("//") {
            continue;
        }
        let trimmed = sanitize_proxy_line_wrappers(raw_trimmed);
        if trimmed.is_empty() {
            continue;
        }
        let cfg = parse_single_proxy_line(trimmed, default_type).map_err(|e| {
            AppError::bad_request(format!("第 {} 行代理格式无效（{}）：{}", idx + 1, trimmed, e))
        })?;
        validate_proxy(&cfg)?;
        out.push(cfg);
    }
    if out.is_empty() {
        return Err(AppError::bad_request("请至少输入一条有效代理地址"));
    }
    Ok(out)
}

/// 判断字符串是否像真实外网主机名（IPv4、IPv6、带点域名或 `localhost`），用于在同时含 `@` 与多冒号时消歧。
fn looks_like_routable_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.contains('.')
        || h.parse::<IpAddr>().is_ok()
}

/// 尝试按 `host:port:user:pass` 解析（兼容密码自带冒号、`@` 或 `#`），当同时存在 `@` 时仅在左侧像真实主机且右侧不像真实主机时优先采纳。
fn try_parse_colon4_host_port_auth(s: &str, proxy_type: ProxyType) -> Option<ProxyConfig> {
    if s.starts_with('[') {
        return None;
    }
    let parts: Vec<&str> = s.splitn(4, ':').collect();
    if parts.len() != 4 || parts[0].contains('#') || parts[0].contains('@') {
        return None;
    }
    let port = parts[1].parse::<u16>().ok().filter(|&p| p > 0)?;
    let addr = parts[0].trim();
    if addr.is_empty() {
        return None;
    }
    if s.contains('@') {
        // 若存在 `@` 且右侧是合法真实主机:端口（例如 `user:1080:pwd@proxy.example.com:8080`），让位给 `user:pass@host:port`
        let at_has_real_host = s.rmatch_indices('@').any(|(at_idx, _)| {
            let host_clean = s[at_idx + 1..]
                .split(['/', '?', '#'])
                .next()
                .unwrap_or("");
            split_host_port(host_clean)
                .map(|(h, p)| p > 0 && looks_like_routable_host(&h))
                .unwrap_or(false)
        });
        if at_has_real_host || !looks_like_routable_host(addr) {
            return None;
        }
    }
    Some(ProxyConfig {
        proxy_type,
        addr: addr.to_string(),
        port,
        username: parts[2].to_string(),
        password: parts[3].to_string(),
    })
}

fn parse_single_proxy_line(line: &str, default_type: ProxyType) -> Result<ProxyConfig, String> {
    if let Some((scheme_raw, rest_raw)) = line.split_once("://") {
        let proxy_type = match scheme_raw.trim().to_ascii_lowercase().as_str() {
            "socks5" | "socks5h" | "socks" => ProxyType::Socks5,
            "http" | "https" => ProxyType::Http,
            other => return Err(format!("不支持的协议 {other}")),
        };
        let trimmed_rest = rest_raw.trim_end_matches('/');
        // 先判断明确为 `scheme://host:port:user:pass` 且 `@` 仅在密码内部的情况（如 `socks5://10.20.30.40:1080:alice:p@ss:123`），
        // 避免 RFC 3986 `Url::parse` 把 `10.20.30.40:1080:alice:p` 误吞为 user:pass 而把密码后半截 `ss:123` 当作 host:port。
        if let Some(cfg) = try_parse_colon4_host_port_auth(trimmed_rest, proxy_type) {
            return Ok(cfg);
        }
        // 优先走标准 RFC 3986 Url::parse；若密码含未转义的 `@` / `#` / `?` 导致解析失败或错切成 query/fragment，
        // 则按最后一个 `@` 拆出 `user:pass` 与 `host:port`（住宅代理常见含特殊字符密码）。
        if let Ok(u) = Url::parse(line) {
            if u.fragment().is_none() && u.query().is_none() {
                let host = u
                    .host_str()
                    .ok_or_else(|| "缺少主机地址".to_string())?
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_string();
                let port = match u.port() {
                    Some(p) => Some(p),
                    None => {
                        let authority = rest_raw.split('/').next().unwrap_or("");
                        let host_port = authority
                            .rsplit_once('@')
                            .map(|(_, hp)| hp)
                            .unwrap_or(authority);
                        let explicit_port = if let Some(after_bracket) = host_port.strip_prefix('[') {
                            after_bracket
                                .split_once("]:")
                                .map(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                                .unwrap_or(false)
                        } else {
                            host_port
                                .rsplit_once(':')
                                .map(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                                .unwrap_or(false)
                        };
                        if explicit_port {
                            u.port_or_known_default()
                        } else {
                            None
                        }
                    }
                };
                if let Some(port) = port {
                    let username = percent_decode(u.username());
                    let password = u.password().map(percent_decode).unwrap_or_default();
                    return Ok(ProxyConfig {
                        proxy_type,
                        addr: host,
                        port,
                        username,
                        password,
                    });
                }
            }
        }

        // 回退解析：支持密码中含未编码 `@` / `#` / `?` 的 `scheme://user:pass@host:port[/][?query][#remark]`，
        // 以及备注/查询片段自身含 `@`（如 `scheme://user:pass@host:port#US@Node1` 或 `scheme://host:port#US@Node1`）的链接。
        // 从右向左扫描每个 `@`，命中首个右侧主体（剥离 `/`/`?`/`#` 后）可解析为合法 `host:port` 的分隔位。
        for (at_idx, _) in trimmed_rest.rmatch_indices('@') {
            let auth_part = &trimmed_rest[..at_idx];
            let host_part = &trimmed_rest[at_idx + 1..];
            let host_clean = host_part
                .split(['/', '?', '#'])
                .next()
                .unwrap_or(host_part);
            if let Ok((addr, port)) = split_host_port(host_clean) {
                if !addr.is_empty() && port > 0 {
                    let (username, password) = auth_part
                        .split_once(':')
                        .map(|(u, p)| (percent_decode(u), percent_decode(p)))
                        .unwrap_or_else(|| (percent_decode(auth_part), String::new()));
                    return Ok(ProxyConfig {
                        proxy_type,
                        addr,
                        port,
                        username,
                        password,
                    });
                }
            }
        }
        if let Some(cfg) = try_parse_delimited_host_port_auth(trimmed_rest, proxy_type) {
            return Ok(cfg);
        }
        let host_clean = trimmed_rest
            .split(['/', '?', '#'])
            .next()
            .unwrap_or(trimmed_rest);
        if let Ok((addr, port)) = split_host_port(host_clean) {
            return Ok(ProxyConfig {
                proxy_type,
                addr,
                port,
                username: String::new(),
                password: String::new(),
            });
        }
        return Err("缺少端口号或 URL 格式无效".to_string());
    }

    // 先判断无协议前缀的 `host:port:user:pass`（兼容密码自带 `@` / `:` / `#` 的场景）
    if let Some(cfg) = try_parse_colon4_host_port_auth(line, default_type) {
        return Ok(cfg);
    }

    // 兼容无协议前缀的 `user:pass@host:port[#remark]`（含密码或备注中自带 `@` / `#` 的场景）
    for (at_idx, _) in line.rmatch_indices('@') {
        let auth_part = &line[..at_idx];
        let host_part = &line[at_idx + 1..];
        let host_clean = host_part
            .split(['/', '?', '#'])
            .next()
            .unwrap_or(host_part);
        if let Ok((addr, port)) = split_host_port(host_clean) {
            if !addr.is_empty() && port > 0 {
                let (username, password) = auth_part
                    .split_once(':')
                    .map(|(u, p)| (u.to_string(), p.to_string()))
                    .unwrap_or_else(|| (auth_part.to_string(), String::new()));
                return Ok(ProxyConfig {
                    proxy_type: default_type,
                    addr,
                    port,
                    username,
                    password,
                });
            }
        }
    }

    // host:port|user:pass / host:port;user:pass / host:port user:pass（常见住宅代理商导出格式）
    if let Some(cfg) = try_parse_delimited_host_port_auth(line, default_type) {
        return Ok(cfg);
    }

    let host_clean = line.split(['/', '?', '#']).next().unwrap_or(line);
    let (addr, port) = split_host_port(host_clean)?;
    Ok(ProxyConfig {
        proxy_type: default_type,
        addr,
        port,
        username: String::new(),
        password: String::new(),
    })
}

fn split_host_port(s: &str) -> Result<(String, u16), String> {
    if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest
            .split_once("]:")
            .ok_or_else(|| "IPv6 地址需使用 [host]:port 格式".to_string())?;
        let port: u16 = after
            .parse()
            .map_err(|_| "端口必须为 1–65535 的数字".to_string())?;
        return Ok((host.trim().to_string(), port));
    }
    let (host, port_str) = s
        .rsplit_once(':')
        .ok_or_else(|| "缺少端口号（格式如 host:port）".to_string())?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| "端口必须为 1–65535 的数字".to_string())?;
    Ok((host.trim().to_string(), port))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

// ---------- Proxy Real Exit-IP Probe ----------

/// 将 [`ProxyConfig`] 构造为 `reqwest::Proxy` 可直接使用的上游 URL（SOCKS5 统一使用 `socks5h://` 避免本地 DNS 泄露）。
pub fn build_reqwest_proxy_url(cfg: &ProxyConfig) -> Result<String, String> {
    validate_proxy(cfg).map_err(|e| e.to_string())?;
    let scheme = match cfg.proxy_type {
        ProxyType::Socks5 => "socks5h",
        ProxyType::Http => "http",
    };
    let host = format_url_host(&cfg.addr);
    Ok(format!("{scheme}://{host}:{}", cfg.port))
}

/// 从 `api.ipify.org`（JSON `{"ip":"..."}`）或 `ifconfig.me/ip`（纯文本）响应中安全提取并校验合法 `IpAddr`。
pub fn parse_exit_ip_response(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(ip_str) = val.get("ip").and_then(|v| v.as_str()) {
            let clean = ip_str.trim();
            if let Ok(parsed) = clean.parse::<IpAddr>() {
                return Some(parsed.to_string());
            }
        }
    }
    let first_line = trimmed.lines().next().unwrap_or("").trim();
    first_line.parse::<IpAddr>().ok().map(|ip| ip.to_string())
}

/// 为 `reqwest::Proxy::basic_auth` 统一转义凭证中的字面 `%`（`%` -> `%25`）：
/// `hyper-util` 对代理账密执行 percent-decode，未转义的 `%20` / `%AB` 等常见代理密码会被篡改并导致 407 鉴权失败。
pub(crate) fn escape_reqwest_proxy_basic_auth(username: &str, password: &str) -> (String, String) {
    (
        crate::config::escape_url_userinfo_percent(username),
        crate::config::escape_url_userinfo_percent(password),
    )
}

/// 经由指定代理主动请求公网出口 IP 探测端点，返回 `(真实公网出口 IP, 耗时毫秒)`，用于排查“不同代理端口背后共用同一真实出口 IP”的连坐风控隐患。
pub async fn probe_proxy_exit_ip(cfg: &ProxyConfig) -> Result<(String, u64), String> {
    let proxy_url = build_reqwest_proxy_url(cfg)?;
    let mut proxy = reqwest::Proxy::all(&proxy_url).map_err(|e| format!("代理 URL 无效: {e}"))?;
    if !cfg.username.is_empty() || !cfg.password.is_empty() {
        let (escaped_user, escaped_pass) =
            escape_reqwest_proxy_basic_auth(&cfg.username, &cfg.password);
        proxy = proxy.basic_auth(&escaped_user, &escaped_pass);
    }
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(Duration::from_secs(8))
        .connect_timeout(Duration::from_secs(6))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("TG-Hub/0.5 ProxyExitProbe")
        .build()
        .map_err(|e| format!("初始化探测客户端失败: {e}"))?;

    let endpoints = [
        "https://api.ipify.org?format=json",
        "https://ifconfig.me/ip",
    ];
    let started = Instant::now();
    let mut last_err = String::from("未能获取公网出口 IP");
    for ep in endpoints {
        match client.get(ep).send().await {
            Ok(resp) => {
                if !resp.status().is_success() {
                    last_err = format!("探测服务返回 HTTP {}", resp.status().as_u16());
                    continue;
                }
                match crate::notify::read_bounded_response_bytes(resp, 4096, 5).await {
                    Ok(bytes) => {
                        let body = String::from_utf8_lossy(&bytes);
                        if let Some(ip) = parse_exit_ip_response(&body) {
                            return Ok((ip, started.elapsed().as_millis() as u64));
                        }
                        last_err = "探测服务返回内容不是合法 IP 地址".to_string();
                    }
                    Err(e) => {
                        last_err = format!("读取探测响应失败: {e}");
                    }
                }
            }
            Err(e) => {
                last_err = format!("经代理连接公网探测失败: {}", e.without_url());
            }
        }
    }
    Err(last_err)
}
