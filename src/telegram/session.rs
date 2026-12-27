//! Telethon `.session`（SQLite）、`StringSession` 及 Telegram Desktop `tdata.zip` 编解码模块。
//!
//! - 支持在内存 `grammers_session::MemorySession` 与标准 Telethon `.session` + `.json` 元数据文件之间无损互转；
//! - 计算稳定 `session_fingerprint` 用于导入去重，避免同一协议号被重复录入。

use std::collections::HashMap;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::path::Path;
use std::sync::Arc;

use base64::Engine;
use grammers_session::Session;
use grammers_session::SessionData;
use grammers_session::storages::MemorySession;
use grammers_session::types::DcOption;
use hmac::Hmac;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

use crate::error::{AppError, AppResult};

pub fn default_dc_ip(dc_id: i32) -> &'static str {
    match dc_id {
        1 => "149.154.175.53",
        2 => "149.154.167.51",
        3 => "149.154.175.100",
        4 => "149.154.167.91",
        5 => "91.108.56.130",
        _ => "149.154.167.51",
    }
}

/// 检查会话中声明的 DC IP 是否为禁止拨号的内网/回环/链路本地/保留地址（防导入恶意 `.session` 探测内网端口 SSRF）。
pub fn is_disallowed_session_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || a == 0
                || (a == 100 && (64..=127).contains(&b))
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            // 拦截 NAT64 知名合成前缀 (64:ff9b::/96) 与本地合成前缀 (64:ff9b:1::/48) 嵌入的禁连 IPv4
            if seg[0] == 0x0064
                && seg[1] == 0xff9b
                && ((seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0)
                    || seg[2] == 0x0001)
            {
                let embedded = Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    (seg[6] & 0xff) as u8,
                    (seg[7] >> 8) as u8,
                    (seg[7] & 0xff) as u8,
                );
                if is_disallowed_session_ip(IpAddr::V4(embedded)) {
                    return true;
                }
            }
            // 拦截 6to4 (2002::/16) 中嵌入的禁连 IPv4
            if seg[0] == 0x2002 {
                let embedded = Ipv4Addr::new(
                    (seg[1] >> 8) as u8,
                    (seg[1] & 0xff) as u8,
                    (seg[2] >> 8) as u8,
                    (seg[2] & 0xff) as u8,
                );
                if is_disallowed_session_ip(IpAddr::V4(embedded)) {
                    return true;
                }
            }
            // 拦截 Teredo (2001:0000::/32) 中按位取反嵌入的禁连 IPv4
            if seg[0] == 0x2001 && seg[1] == 0x0000 {
                let s6 = !seg[6];
                let s7 = !seg[7];
                let embedded = Ipv4Addr::new(
                    (s6 >> 8) as u8,
                    (s6 & 0xff) as u8,
                    (s7 >> 8) as u8,
                    (s7 & 0xff) as u8,
                );
                if is_disallowed_session_ip(IpAddr::V4(embedded)) {
                    return true;
                }
            }
            // 拦截 IPv4-translated (::ffff:0:a.b.c.d, RFC 2765) 中嵌入的禁连 IPv4
            if seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0xffff
                && seg[5] == 0
            {
                let embedded = Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    (seg[6] & 0xff) as u8,
                    (seg[7] >> 8) as u8,
                    (seg[7] & 0xff) as u8,
                );
                if is_disallowed_session_ip(IpAddr::V4(embedded)) {
                    return true;
                }
            }
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_disallowed_session_ip(IpAddr::V4(mapped));
            }
            if let Some(compat) = v6.to_ipv4() {
                if !v6.is_loopback() && !v6.is_unspecified() {
                    return is_disallowed_session_ip(IpAddr::V4(compat));
                }
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (seg[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (seg[0] & 0xffc0) == 0xfec0 // deprecated site-local fec0::/10
                || (seg[0] == 0x2001 && seg[1] == 0x0db8) // documentation
        }
    }
}

/// 校验并规范化导入会话中的 DC 服务器地址与端口：仅允许公网 IP 与 Telegram MTProto 端口（80 / 443 / 5222）。
pub fn validate_session_dc_endpoint(
    dc_id: i32,
    raw_addr: &str,
    raw_port: u16,
) -> AppResult<(String, u16)> {
    let port = if raw_port == 0 { 443 } else { raw_port };
    if !matches!(port, 80 | 443 | 5222) {
        return Err(AppError::bad_request(format!(
            "安全限制：session 包含非法的 Telegram 服务器端口（{port}，仅允许 80/443/5222）"
        )));
    }
    let trimmed = raw_addr.trim();
    if trimmed.is_empty() {
        return Ok((default_dc_ip(dc_id).to_string(), port));
    }
    let ip: IpAddr = trimmed.parse().map_err(|_| {
        AppError::bad_request("安全限制：session 服务器地址必须为合法公网 IP")
    })?;
    if is_disallowed_session_ip(ip) {
        return Err(AppError::bad_request(
            "安全限制：session 不允许指向内网、本机回环或链路本地地址",
        ));
    }
    Ok((ip.to_string(), port))
}

#[derive(Debug, Clone)]
pub struct TelethonSessionData {
    pub dc_id: i32,
    pub server_address: String,
    pub port: u16,
    pub auth_key: [u8; 256],
}

#[derive(Debug, Clone)]
pub struct AccountMetadata {
    pub api_id: i32,
    pub api_hash: String,
    pub phone: String,
    pub name: String,
    pub username: String,
    pub device_model: String,
    pub system_version: String,
    pub app_version: String,
    pub lang_code: String,
    pub system_lang_code: String,
}

/// Read Telethon OR Pyrogram SQLite `.session` (read-only) -> dc_id, server_address, port, 256-byte auth_key.
pub fn read_telethon_session(session_path: &Path) -> AppResult<TelethonSessionData> {
    if !session_path.is_file() {
        return Err(AppError::bad_request("session 文件不存在"));
    }
    if let Ok(meta) = std::fs::metadata(session_path) {
        if meta.len() > 64 * 1024 * 1024 {
            return Err(AppError::bad_request("session 文件体积超过 64 MB 安全上限"));
        }
    }
    let conn = Connection::open_with_flags(
        session_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| AppError::bad_request("不支持或已损坏的 session（支持 Telethon / Pyrogram SQLite 格式）"))?;

    // 防御不可信 SQLite session DoS（递归 VIEW 死循环、虚拟表/触发器、生成列 zeroblob OOM 炸弹）
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true);
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false);
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false);
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false);
    let _ = conn.execute_batch("PRAGMA query_only = ON;");

    let schema_row: Option<(String, String)> = conn
        .query_row(
            "SELECT type, COALESCE(sql, '') FROM sqlite_master WHERE lower(name) = 'sessions' LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|_| AppError::bad_request("不支持或已损坏的 session（无法校验 sessions 表结构）"))?;
    let Some((obj_type, create_sql)) = schema_row else {
        return Err(AppError::bad_request("不支持或已损坏的 session（缺少 sessions 表或记录）"));
    };
    let upper_sql = create_sql.to_ascii_uppercase();
    if !obj_type.eq_ignore_ascii_case("table")
        || upper_sql.starts_with("CREATE VIRTUAL TABLE")
        || upper_sql.contains("VIRTUAL TABLE")
        || upper_sql.contains("GENERATED ALWAYS")
    {
        return Err(AppError::bad_request(
            "拒绝解析包含视图、虚拟表或生成列的非标准 session 文件",
        ));
    }

    // 校验真实列结构：拒绝任何虚拟/持久化生成列（hidden != 0），并探测 Telethon / Pyrogram 列集
    let mut has_server_addr = false;
    let mut has_port = false;
    let mut has_dc_id = false;
    let mut has_auth_key = false;
    {
        let mut stmt = conn
            .prepare("PRAGMA table_xinfo(sessions)")
            .map_err(|_| AppError::bad_request("不支持或已损坏的 session（无法读取列定义）"))?;
        let mut rows = stmt
            .query([])
            .map_err(|_| AppError::bad_request("不支持或已损坏的 session（无法读取列定义）"))?;
        while let Some(r) = rows
            .next()
            .map_err(|_| AppError::bad_request("不支持或已损坏的 session（列定义损坏）"))?
        {
            let col_name: String = r.get(1).unwrap_or_default();
            let hidden: i32 = r.get(6).unwrap_or(0);
            if hidden != 0 {
                return Err(AppError::bad_request(
                    "拒绝解析包含隐藏或生成列的非标准 session 文件",
                ));
            }
            match col_name.to_ascii_lowercase().as_str() {
                "dc_id" => has_dc_id = true,
                "auth_key" => has_auth_key = true,
                "server_address" => has_server_addr = true,
                "port" => has_port = true,
                _ => {}
            }
        }
    }
    if !has_dc_id || !has_auth_key {
        return Err(AppError::bad_request("不支持或已损坏的 session（缺少 dc_id 或 auth_key 列）"));
    }

    // 预检 auth_key 与 server_address 的类型及字节长度，阻止超大 BLOB/TEXT 直接加载进内存触发 OOM；
    // 按 rowid 锁定同一条非空 auth_key 记录，兼容存在 NULL 占位行或 server_address/port 为 NULL 的合法 Telethon 会话。
    let (target_rowid, key_type, key_len): (i64, String, i64) = conn
        .query_row(
            "SELECT rowid, typeof(auth_key), COALESCE(length(auth_key), 0) FROM sessions WHERE auth_key IS NOT NULL LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| AppError::bad_request("session 缺少有效 256 字节登录密钥"))?;
    if key_type != "blob" || key_len != 256 {
        return Err(AppError::bad_request("session 缺少有效 256 字节登录密钥"));
    }

    let (dc_id, server_address, port_raw, key_bytes) = if has_server_addr && has_port {
        let addr_len: i64 = conn
            .query_row(
                "SELECT COALESCE(length(server_address), 0) FROM sessions WHERE rowid = ?1",
                params![target_rowid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if addr_len > 256 {
            return Err(AppError::bad_request("session 中的服务器地址长度异常"));
        }
        conn.query_row(
            "SELECT dc_id, COALESCE(server_address, ''), COALESCE(port, 443), auth_key FROM sessions WHERE rowid = ?1",
            params![target_rowid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|_| AppError::bad_request("不支持或已损坏的 session（Telethon 记录字段损坏）"))?
    } else {
        // Fallback: Pyrogram SQLite schema (`dc_id, auth_key`)
        let pyro: (i32, Vec<u8>) = conn
            .query_row(
                "SELECT dc_id, auth_key FROM sessions WHERE rowid = ?1",
                params![target_rowid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| {
                AppError::bad_request("不支持或已损坏的 session（缺少 sessions 表或记录）")
            })?;
        (pyro.0, default_dc_ip(pyro.0).to_string(), 443, pyro.1)
    };

    if !(1..=5).contains(&dc_id) {
        return Err(AppError::bad_request(format!(
            "session 包含无效的 DC 编号（{dc_id}，仅支持 1–5）"
        )));
    }
    if key_bytes.len() != 256 || key_bytes.iter().all(|&b| b == 0) {
        return Err(AppError::bad_request("session 缺少有效 256 字节登录密钥"));
    }
    let mut auth_key = [0u8; 256];
    auth_key.copy_from_slice(&key_bytes);

    let raw_port = u16::try_from(port_raw)
        .ok()
        .filter(|p| *p > 0)
        .unwrap_or(443);
    let (server_address, port) = validate_session_dc_endpoint(dc_id, &server_address, raw_port)?;

    Ok(TelethonSessionData {
        dc_id,
        server_address,
        port,
        auth_key,
    })
}

fn decode_flexible_base64(input: &str) -> Result<Vec<u8>, AppError> {
    base64::engine::general_purpose::URL_SAFE
        .decode(input)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(input))
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(input))
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(input))
        .map_err(|_| AppError::bad_request("StringSession Base64 解码失败"))
}

/// 尝试将 Base64 字节流解析为 Pyrogram v2 (`>BI?256sQ?`, 271B) 或 Pyrogram v1 (`>B?256sQ?` 267B / `>B?256sI?` 263B) StringSession。
/// 明确拦截测试环境（`test_mode == 1`）与 Bot 账号（`is_bot == 1`）会话，防止导入后永久无法在生产 MTProto 协议号链路使用。
fn try_parse_pyrogram_string_session(raw: &str) -> AppResult<Option<TelethonSessionData>> {
    let Ok(decoded) = decode_flexible_base64(raw) else {
        return Ok(None);
    };
    let (dc_id, test_mode, key_slice, is_bot) = match decoded.len() {
        // Pyrogram v2: dc_id(1) + api_id(4) + test_mode(1) + auth_key(256) + user_id(8) + is_bot(1) = 271
        271 => (decoded[0] as i32, decoded[5], &decoded[6..262], decoded[270]),
        // Pyrogram v1 (64-bit user_id): dc_id(1) + test_mode(1) + auth_key(256) + user_id(8) + is_bot(1) = 267
        267 => (decoded[0] as i32, decoded[1], &decoded[2..258], decoded[266]),
        // Pyrogram v1 (32-bit user_id): dc_id(1) + test_mode(1) + auth_key(256) + user_id(4) + is_bot(1) = 263
        263 => (decoded[0] as i32, decoded[1], &decoded[2..258], decoded[262]),
        _ => return Ok(None),
    };
    if !(1..=5).contains(&dc_id) || test_mode > 1 || is_bot > 1 || key_slice.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    if test_mode == 1 {
        return Err(AppError::bad_request(
            "不支持 Telegram 测试环境（Test DC）的 Pyrogram StringSession",
        ));
    }
    if is_bot == 1 {
        return Err(AppError::bad_request(
            "检测到 Bot 类型的 Pyrogram StringSession，请使用 Bot Token 在「Bot 矩阵」中托管",
        ));
    }
    let mut auth_key = [0u8; 256];
    auth_key.copy_from_slice(key_slice);
    Ok(Some(TelethonSessionData {
        dc_id,
        server_address: default_dc_ip(dc_id).to_string(),
        port: 443,
        auth_key,
    }))
}

/// Parse a Telethon v1 OR Pyrogram v1/v2 StringSession (tolerating BOM, zero-width chars, `.env` `KEY=` prefix, surrounding quotes, trailing comma/semicolon, and pasted line wraps).
pub fn parse_telethon_string_session(raw: &str) -> AppResult<TelethonSessionData> {
    if raw.len() > 4096 {
        return Err(AppError::bad_request("StringSession 长度超出有效范围"));
    }
    let mut cleaned: String = raw
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'
            ) && !c.is_whitespace()
        })
        .collect();
    // 兼容从 .env / 脚本直接整行粘贴的 `STRING_SESSION="..."` / `SESSION_STRING=...`（避免误伤尾部 Base64 `=` 填充符）
    if let Some(eq_idx) = cleaned.find('=') {
        if eq_idx > 0
            && eq_idx <= 40
            && cleaned.len().saturating_sub(eq_idx + 1) >= 100
            && cleaned[..eq_idx]
                .bytes()
                .enumerate()
                .all(|(i, b)| {
                    if i == 0 {
                        b.is_ascii_alphabetic() || b == b'_'
                    } else {
                        b.is_ascii_alphanumeric() || b == b'_'
                    }
                })
        {
            cleaned = cleaned[eq_idx + 1..].to_string();
        }
    }
    let trimmed = cleaned
        .trim_end_matches([',', ';'])
        .trim_matches(['"', '\'', '`']);
    if trimmed.len() < 100 {
        return Err(AppError::bad_request("StringSession 长度无效"));
    }
    if let Some(body) = trimmed.strip_prefix('1') {
        if let Ok(decoded) = decode_flexible_base64(body) {
            // Valid Telethon v1 lengths: 1 + 4 + 2 + 256 = 263 (IPv4) OR 1 + 16 + 2 + 256 = 275 (IPv6)
            if decoded.len() == 263 || decoded.len() == 275 {
                let dc_id = decoded[0] as i32;
                if !(1..=5).contains(&dc_id) {
                    return Err(AppError::bad_request(format!(
                        "StringSession 包含无效的 DC 编号（{dc_id}，仅支持 1–5）"
                    )));
                }
                let (server_address, port_offset) = if decoded.len() == 263 {
                    let ip = Ipv4Addr::new(decoded[1], decoded[2], decoded[3], decoded[4]);
                    (ip.to_string(), 5)
                } else {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&decoded[1..17]);
                    (Ipv6Addr::from(octets).to_string(), 17)
                };
                let port = u16::from_be_bytes([decoded[port_offset], decoded[port_offset + 1]]);
                let mut auth_key = [0u8; 256];
                auth_key.copy_from_slice(&decoded[port_offset + 2..port_offset + 258]);
                if auth_key.iter().all(|&b| b == 0) {
                    return Err(AppError::bad_request("StringSession 登录密钥为空或未授权"));
                }

                let (server_address, port) =
                    validate_session_dc_endpoint(dc_id, &server_address, port)?;

                return Ok(TelethonSessionData {
                    dc_id,
                    server_address,
                    port,
                    auth_key,
                });
            }
        }
    }
    if let Some(pyro) = try_parse_pyrogram_string_session(trimmed)? {
        return Ok(pyro);
    }
    if let Some(body) = trimmed.strip_prefix('1') {
        let decoded = decode_flexible_base64(body)?;
        return Err(AppError::bad_request(format!(
            "StringSession 数据结构长度异常（{} 字节）",
            decoded.len()
        )));
    }
    Err(AppError::bad_request(
        "仅支持 Telethon v1 或 Pyrogram v1/v2 StringSession",
    ))
}

/// 将 [`TelethonSessionData`] 编码为标准 Telethon v1 StringSession（`1` + URL-safe Base64）。
pub fn encode_telethon_string_session(data: &TelethonSessionData) -> AppResult<String> {
    let dc_byte = u8::try_from(data.dc_id)
        .map_err(|_| AppError::bad_request(format!("无效的 DC 编号: {}", data.dc_id)))?;
    let port = if data.port == 0 { 443 } else { data.port };
    let mut raw = Vec::with_capacity(275);
    raw.push(dc_byte);

    let ip_str = if data.server_address.trim().is_empty() {
        default_dc_ip(data.dc_id)
    } else {
        data.server_address.trim()
    };
    if let Ok(v4) = ip_str.parse::<Ipv4Addr>() {
        raw.extend_from_slice(&v4.octets());
    } else if let Ok(v6) = ip_str.parse::<Ipv6Addr>() {
        raw.extend_from_slice(&v6.octets());
    } else if let Ok(v4) = default_dc_ip(data.dc_id).parse::<Ipv4Addr>() {
        raw.extend_from_slice(&v4.octets());
    } else {
        return Err(AppError::bad_request("无法解析会话服务器 IP 地址"));
    }

    raw.extend_from_slice(&port.to_be_bytes());
    raw.extend_from_slice(&data.auth_key);

    let encoded = base64::engine::general_purpose::URL_SAFE.encode(&raw);
    Ok(format!("1{encoded}"))
}

/// Write raw `TelethonSessionData` to a standard Telethon `.session` + `.json` pair.
pub fn save_raw_telethon_files(
    dir: &Path,
    stem: &str,
    telethon: &TelethonSessionData,
    api_id: i32,
    api_hash: &str,
    phone: &str,
    first_name: &str,
    last_name: &str,
    username: &str,
) -> AppResult<(std::path::PathBuf, std::path::PathBuf, String)> {
    let mem = build_grammers_session(telethon);
    save_as_telethon_files(
        dir,
        stem,
        &mem,
        api_id,
        api_hash,
        phone,
        first_name,
        last_name,
        username,
    )
}

// ---------- Telegram Desktop `tdata` ZIP Parser ----------

fn read_tdf_payload(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 24 || &bytes[0..4] != b"TDF$" {
        return None;
    }
    Some(&bytes[8..bytes.len() - 16])
}

fn read_qbytearray<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    if *pos + 4 > buf.len() {
        return None;
    }
    let len = u32::from_be_bytes(buf[*pos..*pos + 4].try_into().ok()?);
    *pos += 4;
    if len == 0xFFFF_FFFF {
        return Some(&[]);
    }
    let n = len as usize;
    let end = pos.checked_add(n)?;
    if end > buf.len() {
        return None;
    }
    let slice = &buf[*pos..end];
    *pos = end;
    Some(slice)
}

fn tdata_create_local_key(passcode: &[u8], salt: &[u8]) -> [u8; 256] {
    let mut h = Sha512::new();
    h.update(salt);
    h.update(passcode);
    h.update(salt);
    let digest = h.finalize();
    let iters = if passcode.is_empty() { 1 } else { 100_000 };
    let mut key = [0u8; 256];
    let _ = pbkdf2::pbkdf2::<Hmac<Sha512>>(&digest, salt, iters, &mut key);
    key
}

fn tdata_decrypt_local(encrypted: &[u8], key: &[u8; 256]) -> Option<Vec<u8>> {
    if encrypted.len() < 32 || (encrypted.len() - 16) % 16 != 0 {
        return None;
    }
    let msg_key = &encrypted[0..16];
    let x = 8usize;

    let mut ha = Sha1::new();
    ha.update(msg_key);
    ha.update(&key[x..x + 32]);
    let sha1_a = ha.finalize();

    let mut hb = Sha1::new();
    hb.update(&key[32 + x..48 + x]);
    hb.update(msg_key);
    hb.update(&key[48 + x..64 + x]);
    let sha1_b = hb.finalize();

    let mut hc = Sha1::new();
    hc.update(&key[64 + x..96 + x]);
    hc.update(msg_key);
    let sha1_c = hc.finalize();

    let mut hd = Sha1::new();
    hd.update(msg_key);
    hd.update(&key[96 + x..128 + x]);
    let sha1_d = hd.finalize();

    let mut aes_key = [0u8; 32];
    aes_key[0..8].copy_from_slice(&sha1_a[0..8]);
    aes_key[8..20].copy_from_slice(&sha1_b[8..20]);
    aes_key[20..32].copy_from_slice(&sha1_c[4..16]);

    let mut aes_iv = [0u8; 32];
    aes_iv[0..12].copy_from_slice(&sha1_a[8..20]);
    aes_iv[12..20].copy_from_slice(&sha1_b[0..8]);
    aes_iv[20..24].copy_from_slice(&sha1_c[16..20]);
    aes_iv[24..32].copy_from_slice(&sha1_d[0..8]);

    let mut plain = encrypted[16..].to_vec();
    grammers_crypto::aes::ige_decrypt(&mut plain, &aes_key, &aes_iv);
    crate::telegram::account_ops::zeroize_slice(&mut aes_key);
    crate::telegram::account_ops::zeroize_slice(&mut aes_iv);

    let mut check = Sha1::new();
    check.update(&plain);
    let check_hash = check.finalize();
    if &check_hash[0..16] != msg_key {
        crate::telegram::account_ops::zeroize_slice(&mut plain);
        return None;
    }
    if plain.len() < 4 {
        crate::telegram::account_ops::zeroize_slice(&mut plain);
        return None;
    }
    let data_len = u32::from_le_bytes(plain[0..4].try_into().ok()?) as usize;
    if data_len < 4 || data_len > plain.len() {
        crate::telegram::account_ops::zeroize_slice(&mut plain);
        return None;
    }
    let out = plain[4..data_len].to_vec();
    crate::telegram::account_ops::zeroize_slice(&mut plain);
    Some(out)
}

fn parse_tdata_mtp_block(data: &[u8]) -> Option<TelethonSessionData> {
    let mut pos = 0usize;
    if data.len() < 8 {
        return None;
    }
    let block_id = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?);
    pos += 4;
    // 75 (0x4B) = dbiMtpAuthorization
    if block_id != 75 {
        return None;
    }
    let inner = read_qbytearray(data, &mut pos)?;
    if inner.len() < 12 {
        return None;
    }
    let mut ipos = 0usize;
    let first = u32::from_be_bytes(inner[ipos..ipos + 4].try_into().ok()?);
    let second = u32::from_be_bytes(inner[ipos + 4..ipos + 8].try_into().ok()?);
    let main_dc_id: i32 = if first == 0xFFFF_FFFF && second == 0xFFFF_FFFF {
        // Modern 64-bit user_id layout: [u32::MAX, u32::MAX, u64 user_id, i32 main_dc_id]
        ipos += 8;
        if ipos + 12 > inner.len() {
            return None;
        }
        ipos += 8; // skip user_id
        let dc = i32::from_be_bytes(inner[ipos..ipos + 4].try_into().ok()?);
        ipos += 4;
        dc
    } else {
        // Legacy 32-bit user_id layout: [i32 user_id, i32 main_dc_id]
        ipos += 4;
        let dc = i32::from_be_bytes(inner[ipos..ipos + 4].try_into().ok()?);
        ipos += 4;
        dc
    };

    if ipos + 4 > inner.len() {
        return None;
    }
    let key_count = u32::from_be_bytes(inner[ipos..ipos + 4].try_into().ok()?) as usize;
    ipos += 4;

    let mut keys: HashMap<i32, [u8; 256]> = HashMap::new();
    for _ in 0..key_count.min(16) {
        if ipos + 4 + 256 > inner.len() {
            break;
        }
        let dc = i32::from_be_bytes(inner[ipos..ipos + 4].try_into().ok()?);
        ipos += 4;
        let mut ak = [0u8; 256];
        ak.copy_from_slice(&inner[ipos..ipos + 256]);
        ipos += 256;
        if !ak.iter().all(|&b| b == 0) {
            keys.insert(dc, ak);
        }
    }

    let (chosen_dc, chosen_key) = if (1..=5).contains(&main_dc_id) {
        if let Some(&k) = keys.get(&main_dc_id) {
            (main_dc_id, k)
        } else {
            let (&dc, &k) = keys
                .iter()
                .filter(|&(&dc, _)| (1..=5).contains(&dc))
                .min_by_key(|&(&dc, _)| dc)?;
            (dc, k)
        }
    } else {
        let (&dc, &k) = keys
            .iter()
            .filter(|&(&dc, _)| (1..=5).contains(&dc))
            .min_by_key(|&(&dc, _)| dc)?;
        (dc, k)
    };

    Some(TelethonSessionData {
        dc_id: chosen_dc,
        server_address: default_dc_ip(chosen_dc).to_string(),
        port: 443,
        auth_key: chosen_key,
    })
}

/// 判断文件名是否为 Telegram Desktop 本地主密钥文件（不区分大小写，兼容双缓冲原子写出的 `key_datas` / `key_data` / `key_data0` / `key_data1`）。
pub(crate) fn is_tdata_key_data_file(fname: &str) -> bool {
    fname.eq_ignore_ascii_case("key_datas")
        || fname.eq_ignore_ascii_case("key_data")
        || fname.eq_ignore_ascii_case("key_data0")
        || fname.eq_ignore_ascii_case("key_data1")
}

/// 判断文件名是否为 Telegram Desktop 账号授权密钥文件（不区分大小写，匹配 16 位十六进制 + `s`/`0`/`1` 双缓冲后缀，如 `D877F783D5D3EF8Cs`）。
pub(crate) fn is_tdata_account_key_file(fname: &str) -> bool {
    if fname.len() >= 8 && fname[..8].eq_ignore_ascii_case("key_data") {
        return false;
    }
    fname.len() == 17
        && matches!(fname.as_bytes().last(), Some(b's' | b'S' | b'0' | b'1'))
        && fname[..16].chars().all(|c| c.is_ascii_hexdigit())
}

/// 真实 Telegram Desktop 设备指纹模板（分散导入/登录指纹，降低批量风控关联特征）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceProfile {
    pub device_model: &'static str,
    pub system_version: &'static str,
    pub app_version: &'static str,
    pub lang_code: &'static str,
    pub system_lang_code: &'static str,
}

const DEVICE_PROFILES: &[DeviceProfile] = &[
    DeviceProfile { device_model: "Desktop", system_version: "Windows 11", app_version: "5.11.1 x64", lang_code: "en", system_lang_code: "en-US" },
    DeviceProfile { device_model: "PC 64bit", system_version: "Windows 10", app_version: "5.10.3 x64", lang_code: "en", system_lang_code: "en-US" },
    DeviceProfile { device_model: "ThinkPad X1 Carbon", system_version: "Windows 11", app_version: "5.12.3 x64", lang_code: "en", system_lang_code: "en-GB" },
    DeviceProfile { device_model: "Dell XPS 15", system_version: "Windows 11", app_version: "5.10.7 x64", lang_code: "en", system_lang_code: "en-US" },
    DeviceProfile { device_model: "Surface Laptop 5", system_version: "Windows 11", app_version: "5.9.0 x64", lang_code: "en", system_lang_code: "en-US" },
    DeviceProfile { device_model: "ASUS ZenBook 14", system_version: "Windows 10", app_version: "5.11.1 x64", lang_code: "en", system_lang_code: "en-CA" },
    DeviceProfile { device_model: "HP EliteBook 840", system_version: "Windows 11", app_version: "5.12.0 x64", lang_code: "en", system_lang_code: "en-AU" },
    DeviceProfile { device_model: "Lenovo Legion 5", system_version: "Windows 11", app_version: "5.10.3 x64", lang_code: "en", system_lang_code: "en-US" },
    DeviceProfile { device_model: "MacBook Pro", system_version: "macOS 15.1", app_version: "5.12.3", lang_code: "en", system_lang_code: "en-US" },
    DeviceProfile { device_model: "MacBook Air", system_version: "macOS 14.7", app_version: "5.11.1", lang_code: "en", system_lang_code: "en-GB" },
    DeviceProfile { device_model: "Mac mini", system_version: "macOS 14.5", app_version: "5.10.7", lang_code: "en", system_lang_code: "en-US" },
    DeviceProfile { device_model: "iMac", system_version: "macOS 13.6", app_version: "5.9.0", lang_code: "en", system_lang_code: "en-AU" },
    DeviceProfile { device_model: "MacBook Pro 14", system_version: "macOS 15.2", app_version: "5.12.3", lang_code: "en", system_lang_code: "en-CA" },
    DeviceProfile { device_model: "MS-7D25", system_version: "Windows 10", app_version: "5.8.3 x64", lang_code: "en", system_lang_code: "en-US" },
    DeviceProfile { device_model: "ROG Strix G16", system_version: "Windows 11", app_version: "5.11.1 x64", lang_code: "en", system_lang_code: "en-US" },
    DeviceProfile { device_model: "Desktop", system_version: "Ubuntu 24.04", app_version: "5.10.3 x64", lang_code: "en", system_lang_code: "en-US" },
];

/// 随机抽取一套真实桌面端设备指纹（用于新手机号交互式登录）。
pub fn pick_random_device_profile() -> DeviceProfile {
    use rand::Rng;
    let idx = rand::rng().random_range(0..DEVICE_PROFILES.len());
    DEVICE_PROFILES[idx]
}

/// 按密钥种子确定性分配一套桌面端设备指纹（确保同号反复导入指纹保持稳定，同时多号自然分散）。
pub fn pick_deterministic_device_profile(seed: &[u8]) -> DeviceProfile {
    let digest = Sha256::digest(seed);
    let n = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as usize;
    DEVICE_PROFILES[n % DEVICE_PROFILES.len()]
}

/// 解析单个 `tdata` 目录中的 `key_datas` 与账号授权文件（支持双缓冲主密钥逐级降级容灾与确定性优先读取活跃 `*s` 密钥文件）。
fn parse_single_tdata_dir(
    files: &HashMap<String, Vec<u8>>,
    passcode: &str,
) -> AppResult<Vec<TelethonSessionData>> {
    // 按优先级依次尝试双缓冲主密钥副本（若主文件断电截断损坏，自动降级尝试 `key_data` / `key_data0` / `key_data1`）
    let mut local_key_opt: Option<[u8; 256]> = None;
    let mut last_key_err: Option<AppError> = None;
    let mut found_any_key_file = false;
    for candidate in ["key_datas", "key_data", "key_data0", "key_data1"] {
        let Some((_, key_file)) = files
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(candidate))
        else {
            continue;
        };
        found_any_key_file = true;
        let Some(payload) = read_tdf_payload(key_file) else {
            last_key_err = Some(AppError::bad_request("tdata key_datas 文件头无效"));
            continue;
        };
        let mut pos = 0usize;
        let Some(salt) = read_qbytearray(payload, &mut pos) else {
            last_key_err = Some(AppError::bad_request("无法读取 tdata salt"));
            continue;
        };
        let Some(key_enc) = read_qbytearray(payload, &mut pos) else {
            last_key_err = Some(AppError::bad_request("无法读取 tdata 加密密钥"));
            continue;
        };
        // 在执行 100,000 轮 PBKDF2-HMAC-SHA512 前先校验 salt 与 AES-IGE 密文长度，拦截畸形数据导致的无谓 CPU 消耗
        if salt.is_empty() || key_enc.len() < 32 || (key_enc.len() - 16) % 16 != 0 {
            last_key_err = Some(AppError::bad_request("tdata key_datas 密钥块格式无效"));
            continue;
        }
        let mut pass_key = tdata_create_local_key(passcode.as_bytes(), salt);
        let decrypted_lk = tdata_decrypt_local(key_enc, &pass_key);
        crate::telegram::account_ops::zeroize_slice(&mut pass_key);
        let Some(mut local_key_vec) = decrypted_lk else {
            last_key_err = Some(AppError::bad_request(
                "tdata 解密失败（如设置了本地密码请先清除或提供密码）",
            ));
            continue;
        };
        if local_key_vec.len() < 256 {
            crate::telegram::account_ops::zeroize_slice(&mut local_key_vec);
            last_key_err = Some(AppError::bad_request("tdata 本地密钥长度不足 256 字节"));
            continue;
        }
        let mut lk = [0u8; 256];
        lk.copy_from_slice(&local_key_vec[0..256]);
        crate::telegram::account_ops::zeroize_slice(&mut local_key_vec);
        local_key_opt = Some(lk);
        break;
    }

    let mut local_key = match local_key_opt {
        Some(k) => k,
        None => {
            if !found_any_key_file {
                return Err(AppError::bad_request("tdata 目录中未找到 key_datas 文件"));
            }
            return Err(last_key_err
                .unwrap_or_else(|| AppError::bad_request("tdata key_datas 解析失败")));
        }
    };

    // 确定性排序账号密钥文件：活跃主文件 `*s` 优先于双缓冲备份 `*0`/`*1`
    let mut account_files: Vec<(&String, &Vec<u8>)> = files
        .iter()
        .filter(|(fname, _)| is_tdata_account_key_file(fname))
        .collect();
    account_files.sort_by(|(a, _), (b, _)| {
        let rank = |name: &str| -> u8 {
            match name.as_bytes().last() {
                Some(b's' | b'S') => 0,
                Some(b'0') => 1,
                _ => 2,
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
    });

    const MAX_TDATA_BLOCKS_PER_FILE: usize = 64;
    let mut found = Vec::new();
    let mut seen_fps = std::collections::HashSet::new();
    for (_fname, raw) in account_files {
        let Some(tdf) = read_tdf_payload(raw) else {
            continue;
        };
        let mut p = 0usize;
        let mut scanned_blocks = 0usize;
        while p < tdf.len() && scanned_blocks < MAX_TDATA_BLOCKS_PER_FILE {
            scanned_blocks += 1;
            let Some(enc_block) = read_qbytearray(tdf, &mut p) else {
                break;
            };
            if let Some(mut plain_block) = tdata_decrypt_local(enc_block, &local_key) {
                let parsed = parse_tdata_mtp_block(&plain_block);
                crate::telegram::account_ops::zeroize_slice(&mut plain_block);
                if let Some(sess) = parsed {
                    let fp = session_fingerprint(&sess.auth_key);
                    if seen_fps.insert(fp) {
                        found.push(sess);
                    }
                    break;
                }
            }
        }
    }
    crate::telegram::account_ops::zeroize_slice(&mut local_key);
    Ok(found)
}

/// Extract Telegram Desktop `tdata` accounts from a ZIP archive (supports empty passcode by default).
/// 支持单包内包含多个独立子目录的 `tdata`（按父目录路径大小写不敏感分组隔离，杜绝同名 `key_datas` 互相覆盖与 Windows/FAT32 大小写差异失配），
/// 同时仅解压关键密钥文件，自动跳过 `user_data/cache`、`emoji` 等大体积缓存。
pub fn parse_tdata_zip(zip_bytes: &[u8], passcode: &str) -> AppResult<Vec<TelethonSessionData>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes))
        .map_err(|e| AppError::bad_request(format!("无法打开 tdata ZIP: {e}")))?;

    const MAX_TDATA_SCAN_ENTRIES: usize = 20_000;
    const MAX_TDATA_ENTRY_BYTES: u64 = 8 * 1024 * 1024;
    const MAX_TDATA_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
    let mut total_unpacked: u64 = 0;
    // 按归一化小写父目录分组存放关键文件，确保 `acc1/tdata/key_datas` 与 `acc2/tdata/key_datas` 互不覆盖，同时兼容 `Tdata/KEY_DATAS` 与 `tdata/D877...S`
    let mut dir_groups: HashMap<String, HashMap<String, Vec<u8>>> = HashMap::new();
    for i in 0..archive.len().min(MAX_TDATA_SCAN_ENTRIES) {
        let Ok(entry) = archive.by_index(i) else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let norm = entry.name().replace('\\', "/");
        if norm.contains("__MACOSX/") {
            continue;
        }
        let (dir_prefix, base) = match norm.rsplit_once('/') {
            Some((dir, fname)) => (
                dir.trim_matches('/').to_ascii_lowercase(),
                fname.to_string(),
            ),
            None => (String::new(), norm.clone()),
        };
        if base.is_empty() || base.starts_with("._") {
            continue;
        }
        let is_needed = is_tdata_key_data_file(&base) || is_tdata_account_key_file(&base);
        if !is_needed {
            continue;
        }
        let remaining = MAX_TDATA_TOTAL_BYTES.saturating_sub(total_unpacked);
        let limit = MAX_TDATA_ENTRY_BYTES.min(remaining);
        if limit == 0 {
            return Err(AppError::bad_request(
                "tdata 压缩包中关键密钥文件累计体积超过 64 MB 安全上限，已拒绝解析",
            ));
        }
        let buf = crate::storage::read_zip_entry_limited(entry, limit, &base)?;
        total_unpacked = total_unpacked.saturating_add(buf.len() as u64);
        dir_groups
            .entry(dir_prefix)
            .or_default()
            .insert(base.to_ascii_lowercase(), buf);
    }

    let mut tdata_dirs: Vec<(String, HashMap<String, Vec<u8>>)> = dir_groups
        .into_iter()
        .filter(|(_, m)| m.keys().any(|k| is_tdata_key_data_file(k)))
        .collect();
    if tdata_dirs.is_empty() {
        return Err(AppError::bad_request("tdata 压缩包中未找到 key_datas 文件"));
    }
    const MAX_TDATA_DIRS: usize = 200;
    const MAX_TDATA_PASSCODE_DIRS: usize = 32;
    let dir_cap = if passcode.is_empty() {
        MAX_TDATA_DIRS
    } else {
        MAX_TDATA_PASSCODE_DIRS
    };
    if tdata_dirs.len() > dir_cap {
        return Err(AppError::bad_request(format!(
            "单次 tdata 压缩包最多支持 {dir_cap} 个独立账号目录（当前包含 {} 个），请分批导入",
            tdata_dirs.len()
        )));
    }
    tdata_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut found = Vec::new();
    let mut seen_fps = std::collections::HashSet::new();
    let mut last_err: Option<AppError> = None;

    for (_dir, files) in &tdata_dirs {
        match parse_single_tdata_dir(files, passcode) {
            Ok(sessions) => {
                for sess in sessions {
                    let fp = session_fingerprint(&sess.auth_key);
                    if seen_fps.insert(fp) {
                        found.push(sess);
                    }
                }
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    if found.is_empty() {
        if let Some(e) = last_err {
            return Err(e);
        }
        return Err(AppError::bad_request(
            "未在 tdata 压缩包中解析到有效账号授权文件（请确认包含 key_datas 与 D877F783D5D3EF8Cs）",
        ));
    }
    Ok(found)
}

/// Read companion `.json` metadata file alongside `.session`.
pub fn read_account_metadata(json_path: &Path) -> AppResult<AccountMetadata> {
    if !json_path.is_file() {
        return Err(AppError::bad_request("缺少同名 JSON 文件"));
    }
    let meta_len = std::fs::metadata(json_path)
        .map_err(|_| AppError::bad_request("无法读取同名 JSON 文件"))?
        .len();
    if meta_len > 1024 * 1024 {
        return Err(AppError::bad_request("同名 JSON 元数据文件体积超过 1 MB 上限"));
    }
    let raw = std::fs::read_to_string(json_path)
        .map_err(|_| AppError::bad_request("无法读取同名 JSON 文件"))?;
    let trimmed = raw.trim_start_matches('\u{feff}');
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|_| AppError::bad_request("JSON 格式无效"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| AppError::bad_request("JSON 根节点必须为对象"))?;

    let api_id = obj
        .get("app_id")
        .or_else(|| obj.get("api_id"))
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        })
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| AppError::bad_request("JSON 缺少有效 app_id / api_id"))?;

    let api_hash = obj
        .get("app_hash")
        .or_else(|| obj.get("api_hash"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    // 校验 32 位十六进制 API Hash（无正则编译开销）
    if api_hash.len() != 32 || !api_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AppError::bad_request("JSON 无效或缺少有效 app_hash / api_hash（需 32 位十六进制）"));
    }

    let get_str = |k: &str| {
        obj.get(k)
            .and_then(|v| match v {
                Value::String(s) => Some(s.trim().to_string()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .unwrap_or_default()
    };
    let get_first_str = |keys: &[&str], fallback: &str| {
        for k in keys {
            let v = get_str(k);
            if !v.is_empty() {
                return v;
            }
        }
        fallback.to_string()
    };

    let sanitize_meta_field = |raw: String, max_chars: usize| -> String {
        raw.chars()
            .filter(|c| !c.is_control())
            .take(max_chars)
            .collect::<String>()
            .trim()
            .to_string()
    };

    let phone = sanitize_meta_field(get_str("phone"), 64);
    let first = sanitize_meta_field(get_str("first_name"), 128);
    let last = sanitize_meta_field(get_str("last_name"), 128);
    let name = [first, last]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let username = sanitize_meta_field(get_str("username"), 64);
    // 识别第三方 Telethon/TData 厂商 JSON 中的 MTProto 客户端包名（如 "tdesktop" / "android"），
    // 防止误将其当作 ISO 语言码写入 initConnection.lang_code 触发风控异常。
    let is_mtproto_client_lang_pack = |val: &str| -> bool {
        matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "tdesktop"
                | "android"
                | "android_x"
                | "ios"
                | "macos"
                | "weba"
                | "webk"
                | "webz"
                | "unigram"
                | "tweb"
        )
    };
    let get_first_lang = |keys: &[&str], fallback: &str| -> String {
        for k in keys {
            let v = sanitize_meta_field(get_str(k), 16);
            if !v.is_empty() && !is_mtproto_client_lang_pack(&v) {
                return v;
            }
        }
        fallback.to_string()
    };

    // 兼容 Telethon 厂商格式（device/sdk/lang_pack）与标准字段名（device_model/system_version/lang_code）
    let device_model = sanitize_meta_field(get_first_str(&["device", "device_model"], "Desktop"), 128);
    let device_model = if device_model.is_empty() { "Desktop".to_string() } else { device_model };
    let system_version = sanitize_meta_field(get_first_str(&["sdk", "system_version"], "Windows 11"), 128);
    let system_version = if system_version.is_empty() { "Windows 11".to_string() } else { system_version };
    let app_version = sanitize_meta_field(get_first_str(&["app_version"], "5.8.3"), 64);
    let app_version = if app_version.is_empty() { "5.8.3".to_string() } else { app_version };
    let lang_code = get_first_lang(&["lang_code", "lang_pack"], "en");
    let system_lang_code = get_first_lang(&["system_lang_code", "system_lang_pack"], &lang_code);

    Ok(AccountMetadata {
        api_id,
        api_hash,
        phone,
        name,
        username,
        device_model,
        system_version,
        app_version,
        lang_code,
        system_lang_code,
    })
}

pub fn session_fingerprint(auth_key: &[u8; 256]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(auth_key);
    hex::encode(hasher.finalize())
}

/// Convert Telethon SQLite session into a grammers `MemorySession` with the DC auth_key pre-loaded.
pub fn build_grammers_session(telethon: &TelethonSessionData) -> Arc<MemorySession> {
    let mut data = SessionData::default();
    data.home_dc = telethon.dc_id;

    let default_v4: Ipv4Addr = default_dc_ip(telethon.dc_id)
        .parse()
        .unwrap_or(Ipv4Addr::new(149, 154, 167, 51));
    // 纵深防御：即使旧库已持久化异常内网地址或非常规端口，建连时仍强制回退至官方 DC 端点
    let safe_port = if matches!(telethon.port, 80 | 443 | 5222) {
        telethon.port
    } else {
        443
    };
    let parsed_ip: Option<IpAddr> = telethon
        .server_address
        .trim()
        .parse::<IpAddr>()
        .ok()
        .filter(|ip| !is_disallowed_session_ip(*ip));
    let entry = data
        .dc_options
        .entry(telethon.dc_id)
        .or_insert_with(|| {
            let v4 = match parsed_ip {
                Some(IpAddr::V4(ip)) => SocketAddrV4::new(ip, safe_port),
                _ => SocketAddrV4::new(default_v4, safe_port),
            };
            let v6 = match parsed_ip {
                Some(IpAddr::V6(ip)) => SocketAddrV6::new(ip, safe_port, 0, 0),
                _ => SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0),
            };
            DcOption {
                id: telethon.dc_id,
                ipv4: v4,
                ipv6: v6,
                auth_key: None,
            }
        });

    if let Some(ip) = parsed_ip {
        match ip {
            IpAddr::V4(v4) => {
                entry.ipv4 = SocketAddrV4::new(v4, safe_port);
            }
            IpAddr::V6(v6) => {
                entry.ipv6 = SocketAddrV6::new(v6, safe_port, 0, 0);
            }
        }
    } else {
        entry.ipv4 = SocketAddrV4::new(default_v4, safe_port);
        entry.ipv6 = SocketAddrV6::new(default_v4.to_ipv6_mapped(), safe_port, 0, 0);
    }
    entry.auth_key = Some(telethon.auth_key);

    Arc::new(MemorySession::from(data))
}

/// 构造带真实桌面端设备指纹的伴生 `.json` 元数据内容（供导入/手机号登录/单独 `.session` 合成统一调用）。
pub fn build_account_metadata_json(
    api_id: i32,
    api_hash: &str,
    phone: &str,
    first_name: &str,
    last_name: &str,
    username: &str,
    profile: &DeviceProfile,
) -> Value {
    json!({
        "app_id": api_id,
        "app_hash": api_hash,
        "phone": phone,
        "first_name": first_name,
        "last_name": last_name,
        "username": username,
        "device": profile.device_model,
        "sdk": profile.system_version,
        "app_version": profile.app_version,
        "lang_pack": profile.lang_code,
        "system_lang_pack": profile.system_lang_code
    })
}

/// Export an authorized grammers `MemorySession` into a standard Telethon-compatible SQLite `.session` + `.json`.
#[allow(clippy::too_many_arguments)]
pub fn save_as_telethon_files(
    dir: &Path,
    stem: &str,
    session: &MemorySession,
    api_id: i32,
    api_hash: &str,
    phone: &str,
    first_name: &str,
    last_name: &str,
    username: &str,
) -> AppResult<(std::path::PathBuf, std::path::PathBuf, String)> {
    save_as_telethon_files_with_profile(
        dir, stem, session, api_id, api_hash, phone, first_name, last_name, username, None,
    )
}

/// 导出授权会话为标准 Telethon `.session` + `.json`，支持显式传入设备指纹或按 `auth_key` 确定性分配真实指纹。
#[allow(clippy::too_many_arguments)]
pub fn save_as_telethon_files_with_profile(
    dir: &Path,
    stem: &str,
    session: &MemorySession,
    api_id: i32,
    api_hash: &str,
    phone: &str,
    first_name: &str,
    last_name: &str,
    username: &str,
    profile: Option<&DeviceProfile>,
) -> AppResult<(std::path::PathBuf, std::path::PathBuf, String)> {
    std::fs::create_dir_all(dir)?;
    let dc_id = session
        .home_dc_id()
        .map_err(|e| AppError::internal(format!("读取会话 DC 失败: {e}")))?;
    let dc_opt = session
        .dc_option(dc_id)
        .map_err(|e| AppError::internal(format!("读取 DC 配置失败: {e}")))?
        .ok_or_else(|| AppError::internal("登录会话缺少 DC 配置"))?;
    let auth_key = dc_opt
        .auth_key
        .ok_or_else(|| AppError::internal("登录会话缺少授权密钥"))?;

    let session_path = dir.join(format!("{stem}.session"));
    let json_path = dir.join(format!("{stem}.json"));
    let tmp_suffix = uuid::Uuid::new_v4().simple().to_string();
    let tmp_session = dir.join(format!(".{stem}.{tmp_suffix}.session.tmp"));
    let _ = std::fs::remove_file(&tmp_session);

    let write_res: AppResult<()> = (|| {
        // 先以 0600 原子预建临时文件，避免 SQLite 初始化并写入 256 字节 MTProto auth_key 期间短暂暴露为 0644
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let _ = opts.open(&tmp_session)?;
        }
        let conn = Connection::open(&tmp_session)?;
        conn.execute_batch(
            "CREATE TABLE version (version integer primary key);
             INSERT INTO version VALUES (7);
             CREATE TABLE sessions (
                 dc_id integer primary key,
                 server_address text,
                 port integer,
                 auth_key blob,
                 takeout_id integer
             );
             CREATE TABLE entities (
                 id integer primary key,
                 hash integer not null,
                 username text,
                 phone integer,
                 name text,
                 date integer
             );
             CREATE TABLE sent_files (
                 md5_digest blob,
                 file_size integer,
                 type integer,
                 id integer,
                 hash integer,
                 primary key(md5_digest, file_size, type)
             );
             CREATE TABLE update_state (
                 id integer primary key,
                 pts integer,
                 qts integer,
                 date integer,
                 seq integer
             );",
        )?;
        conn.execute(
            "INSERT INTO sessions(dc_id, server_address, port, auth_key, takeout_id) VALUES (?1, ?2, ?3, ?4, NULL)",
            params![
                dc_id,
                dc_opt.ipv4.ip().to_string(),
                dc_opt.ipv4.port() as i64,
                auth_key.as_slice()
            ],
        )?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_session);
        return Err(e);
    }
    #[cfg(unix)]
    {
        // 会话文件内含 256 字节 MTProto auth_key，收紧至 0600 仅属主可读写
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_session, std::fs::Permissions::from_mode(0o600));
    }

    let chosen_profile = profile
        .copied()
        .unwrap_or_else(|| pick_deterministic_device_profile(&auth_key));
    let meta = build_account_metadata_json(
        api_id,
        api_hash,
        phone,
        first_name,
        last_name,
        username,
        &chosen_profile,
    );
    let tmp_json = dir.join(format!(".{stem}.{tmp_suffix}.json.tmp"));
    let json_bytes = match serde_json::to_string_pretty(&meta) {
        Ok(b) => b,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_session);
            return Err(AppError::internal(format!("序列化账号元数据失败: {e}")));
        }
    };
    let json_write_res: std::io::Result<()> = (|| {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_json)?;
        f.write_all(json_bytes.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = json_write_res {
        let _ = std::fs::remove_file(&tmp_session);
        let _ = std::fs::remove_file(&tmp_json);
        return Err(e.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_json, std::fs::Permissions::from_mode(0o600));
    }
    // 两个临时文件均落盘成功后再顺序原子替换；若第二步替换 .json 失败且 .session 为新建文件则回滚删除防孤儿密钥文件
    let had_existing_session = session_path.exists();
    if let Err(e) = std::fs::rename(&tmp_session, &session_path) {
        let _ = std::fs::remove_file(&tmp_session);
        let _ = std::fs::remove_file(&tmp_json);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp_json, &json_path) {
        let _ = std::fs::remove_file(&tmp_json);
        if !had_existing_session {
            let _ = std::fs::remove_file(&session_path);
        }
        return Err(e.into());
    }

    let fp = session_fingerprint(&auth_key);
    Ok((session_path, json_path, fp))
}
