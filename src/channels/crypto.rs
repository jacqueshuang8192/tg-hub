//! 全渠道社媒 Webhook 验签、纯 Rust FIPS-197 AES-256-CBC（企业微信 `EncodingAESKey`）与安全 XML 标签解析工具。
//!
//! 零额外外部依赖：直接复用项目内置 `hmac` / `sha2` / `sha1` / `base64` / `hex`，
//! 为 Meta（WhatsApp/Messenger/Instagram）、LINE、TikTok、X/Twitter、企业微信、QQ OneBot 与 Custom API 提供常量时间安全验签。

use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;
type HmacSha1 = Hmac<Sha1>;

/// 常量时间字节比对，防签名时间侧信道泄露。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 计算 HMAC-SHA256 十六进制小写签名。
pub fn compute_hmac_sha256_hex(secret: &str, payload: &[u8]) -> String {
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(payload);
    hex::encode(mac.finalize().into_bytes())
}

/// 校验十六进制 HMAC-SHA256 签名（自动剥离可选 `sha256=` 前缀，忽略大小写）。
pub fn verify_hmac_sha256_hex(secret: &str, payload: &[u8], header_val: &str) -> bool {
    let sig = header_val
        .trim()
        .strip_prefix("sha256=")
        .or_else(|| header_val.trim().strip_prefix("SHA256="))
        .unwrap_or(header_val.trim())
        .to_ascii_lowercase();
    if sig.len() != 64 || !sig.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let expected = compute_hmac_sha256_hex(secret, payload);
    constant_time_eq(expected.as_bytes(), sig.as_bytes())
}

/// 计算 Base64 编码的 HMAC-SHA256（用于 LINE `X-Line-Signature` 与 X/Twitter `crc_token`）。
pub fn compute_hmac_sha256_base64(secret: &str, payload: &[u8]) -> String {
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(payload);
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// 校验 Base64 编码的 HMAC-SHA256 签名（可选剥离 `sha256=` 前缀）。
pub fn verify_hmac_sha256_base64(secret: &str, payload: &[u8], header_val: &str) -> bool {
    let sig = header_val
        .trim()
        .strip_prefix("sha256=")
        .or_else(|| header_val.trim().strip_prefix("SHA256="))
        .unwrap_or(header_val.trim());
    if sig.is_empty() {
        return false;
    }
    let expected = compute_hmac_sha256_base64(secret, payload);
    constant_time_eq(expected.as_bytes(), sig.as_bytes())
}

/// 校验 OneBot v11 `X-Signature: sha1=<hex>` 签名。
pub fn verify_hmac_sha1_hex(secret: &str, payload: &[u8], header_val: &str) -> bool {
    let sig = header_val
        .trim()
        .strip_prefix("sha1=")
        .or_else(|| header_val.trim().strip_prefix("SHA1="))
        .unwrap_or(header_val.trim())
        .to_ascii_lowercase();
    if sig.len() != 40 || !sig.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(mut mac) = HmacSha1::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(payload);
    let expected = hex::encode(mac.finalize().into_bytes());
    constant_time_eq(expected.as_bytes(), sig.as_bytes())
}

/// 计算企业微信回调 SHA1 签名：`sha1(sort([token, timestamp, nonce, encrypt]).join(""))`。
pub fn compute_wecom_sha1_signature(
    token: &str,
    timestamp: &str,
    nonce: &str,
    encrypt: &str,
) -> String {
    let mut parts = [token, timestamp, nonce, encrypt];
    parts.sort();
    let mut hasher = Sha1::new();
    for p in parts {
        hasher.update(p.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// 校验企业微信 `msg_signature`。
pub fn verify_wecom_signature(
    token: &str,
    timestamp: &str,
    nonce: &str,
    encrypt: &str,
    msg_signature: &str,
) -> bool {
    let sig = msg_signature.trim().to_ascii_lowercase();
    if sig.len() != 40 {
        return false;
    }
    let expected = compute_wecom_sha1_signature(token, timestamp, nonce, encrypt);
    constant_time_eq(expected.as_bytes(), sig.as_bytes())
}

/// 从简单 XML 中提取 `<Tag><![CDATA[...]]></Tag>` 或 `<Tag>...</Tag>` 内容（无外部 XML 依赖，安全抗 XXE）。
pub fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rest = &xml[start..];
    let end = rest.find(&close)?;
    let inner = rest[..end].trim();
    if let Some(stripped) = inner
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
    {
        return Some(stripped.to_string());
    }
    Some(
        inner
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

// ======================== Pure-Rust FIPS-197 AES-256-CBC (WeCom EncodingAESKey) ========================

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const RCON: [u8; 8] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80];

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    p
}

fn aes256_expand_key(key: &[u8; 32]) -> [[u8; 16]; 15] {
    let mut w = [0u8; 240];
    w[..32].copy_from_slice(key);
    let mut rcon_idx = 0usize;
    let mut i = 32usize;
    while i < 240 {
        let mut t = [w[i - 4], w[i - 3], w[i - 2], w[i - 1]];
        if i % 32 == 0 {
            t.rotate_left(1);
            for b in &mut t {
                *b = SBOX[*b as usize];
            }
            t[0] ^= RCON[rcon_idx];
            rcon_idx += 1;
        } else if i % 32 == 16 {
            for b in &mut t {
                *b = SBOX[*b as usize];
            }
        }
        for j in 0..4 {
            w[i + j] = w[i - 32 + j] ^ t[j];
        }
        i += 4;
    }
    let mut rk = [[0u8; 16]; 15];
    for r in 0..15 {
        rk[r].copy_from_slice(&w[r * 16..(r + 1) * 16]);
    }
    rk
}

#[cfg(test)]
pub(crate) fn aes256_encrypt_block(key: &[u8; 32], block: &[u8; 16]) -> [u8; 16] {
    let rk = aes256_expand_key(key);
    let mut s = *block;
    for i in 0..16 {
        s[i] ^= rk[0][i];
    }
    for round in 1..=14 {
        for b in &mut s {
            *b = SBOX[*b as usize];
        }
        // ShiftRows (column-major)
        let t = s;
        s[1] = t[5];
        s[5] = t[9];
        s[9] = t[13];
        s[13] = t[1];
        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];
        s[3] = t[15];
        s[7] = t[3];
        s[11] = t[7];
        s[15] = t[11];
        if round < 14 {
            for c in 0..4 {
                let idx = c * 4;
                let (a0, a1, a2, a3) = (s[idx], s[idx + 1], s[idx + 2], s[idx + 3]);
                s[idx] = gf_mul(a0, 2) ^ gf_mul(a1, 3) ^ a2 ^ a3;
                s[idx + 1] = a0 ^ gf_mul(a1, 2) ^ gf_mul(a2, 3) ^ a3;
                s[idx + 2] = a0 ^ a1 ^ gf_mul(a2, 2) ^ gf_mul(a3, 3);
                s[idx + 3] = gf_mul(a0, 3) ^ a1 ^ a2 ^ gf_mul(a3, 2);
            }
        }
        for i in 0..16 {
            s[i] ^= rk[round][i];
        }
    }
    s
}

pub(crate) fn aes256_decrypt_block(key: &[u8; 32], block: &[u8; 16]) -> [u8; 16] {
    let rk = aes256_expand_key(key);
    let mut s = *block;
    for i in 0..16 {
        s[i] ^= rk[14][i];
    }
    for round in (0..14).rev() {
        // InvShiftRows
        let t = s;
        s[1] = t[13];
        s[5] = t[1];
        s[9] = t[5];
        s[13] = t[9];
        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];
        s[3] = t[7];
        s[7] = t[11];
        s[11] = t[15];
        s[15] = t[3];
        for b in &mut s {
            *b = INV_SBOX[*b as usize];
        }
        for i in 0..16 {
            s[i] ^= rk[round][i];
        }
        if round > 0 {
            for c in 0..4 {
                let idx = c * 4;
                let (a0, a1, a2, a3) = (s[idx], s[idx + 1], s[idx + 2], s[idx + 3]);
                s[idx] = gf_mul(a0, 14) ^ gf_mul(a1, 11) ^ gf_mul(a2, 13) ^ gf_mul(a3, 9);
                s[idx + 1] = gf_mul(a0, 9) ^ gf_mul(a1, 14) ^ gf_mul(a2, 11) ^ gf_mul(a3, 13);
                s[idx + 2] = gf_mul(a0, 13) ^ gf_mul(a1, 9) ^ gf_mul(a2, 14) ^ gf_mul(a3, 11);
                s[idx + 3] = gf_mul(a0, 11) ^ gf_mul(a1, 13) ^ gf_mul(a2, 9) ^ gf_mul(a3, 14);
            }
        }
    }
    s
}

/// 解密企业微信 / 微信公众平台 `EncodingAESKey` 加密的 `echostr` 或 `<Encrypt>` 密文。
///
/// 遵循企业微信官方协议：
/// - `AESKey = Base64Decode(EncodingAESKey + "=")`（32 字节），`IV = AESKey[0..16]`；
/// - AES-256-CBC 解密后按 PKCS#7（块大小 32 字节）去填充；
/// - 帧格式：`16B random | 4B big-endian msg_len | msg_bytes | receive_id`；
/// - 若配置了非空 `expected_receive_id`（`corp_id`），严格校验尾部 `receive_id` 防止跨企业伪造。
/// 按企业微信规范宽容解码 43 位 `EncodingAESKey`（企业微信官方生成的 43 位随机字母数字密钥末尾常含非零尾比特，
/// 需显式启用 `with_decode_allow_trailing_bits(true)` 与 `Indifferent` padding 才兼容全部真实企业微信密钥）。
fn decode_wecom_aes_key(encoding_aes_key: &str) -> Result<[u8; 32], String> {
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let key_b64 = format!("{}=", encoding_aes_key.trim().trim_end_matches('='));
    let key_vec = engine
        .decode(key_b64.as_bytes())
        .map_err(|_| "EncodingAESKey 不是有效的 43 位 Base64 密钥".to_string())?;
    key_vec
        .try_into()
        .map_err(|_| "EncodingAESKey 解码长度必须为 32 字节".to_string())
}

pub fn wecom_decrypt_message(
    encoding_aes_key: &str,
    cipher_b64: &str,
    expected_receive_id: &str,
) -> Result<String, String> {
    let key = decode_wecom_aes_key(encoding_aes_key)?;
    let cipher = base64::engine::general_purpose::STANDARD
        .decode(cipher_b64.trim().as_bytes())
        .map_err(|_| "企业微信密文 Base64 解码失败".to_string())?;
    if cipher.is_empty() || cipher.len() % 16 != 0 {
        return Err("企业微信密文长度不是 16 字节整数倍".to_string());
    }
    let mut prev: [u8; 16] = key[..16].try_into().unwrap();
    let mut plain = Vec::with_capacity(cipher.len());
    for chunk in cipher.chunks_exact(16) {
        let blk: [u8; 16] = chunk.try_into().unwrap();
        let dec = aes256_decrypt_block(&key, &blk);
        for i in 0..16 {
            plain.push(dec[i] ^ prev[i]);
        }
        prev = blk;
    }
    let pad = *plain.last().ok_or_else(|| "解密结果为空".to_string())? as usize;
    if pad == 0 || pad > 32 || pad > plain.len() {
        return Err("企业微信密文 PKCS#7 填充无效（请核对 EncodingAESKey）".to_string());
    }
    if !plain[plain.len() - pad..].iter().all(|&b| b as usize == pad) {
        return Err("企业微信密文填充校验失败".to_string());
    }
    plain.truncate(plain.len() - pad);
    if plain.len() < 20 {
        return Err("企业微信明文帧长度异常".to_string());
    }
    let msg_len = u32::from_be_bytes([plain[16], plain[17], plain[18], plain[19]]) as usize;
    if 20 + msg_len > plain.len() {
        return Err("企业微信明文消息长度越界".to_string());
    }
    let msg_bytes = &plain[20..20 + msg_len];
    let receive_id = std::str::from_utf8(&plain[20 + msg_len..]).unwrap_or("");
    let exp = expected_receive_id.trim();
    if !exp.is_empty() && !receive_id.is_empty() && receive_id != exp {
        return Err(format!(
            "企业微信 ReceiveId 不匹配（期望 {exp}，实际 {receive_id}）"
        ));
    }
    String::from_utf8(msg_bytes.to_vec()).map_err(|_| "企业微信明文非合法 UTF-8".to_string())
}

/// 测试辅助：按企业微信官方协议加密消息（用于回归测试真实密文解码）。
#[cfg(test)]
pub(crate) fn wecom_encrypt_message_for_test(
    encoding_aes_key: &str,
    plaintext: &str,
    receive_id: &str,
) -> String {
    let key = decode_wecom_aes_key(encoding_aes_key).unwrap();
    let mut buf = Vec::new();
    buf.extend_from_slice(b"0123456789abcdef"); // 16B random
    buf.extend_from_slice(&(plaintext.len() as u32).to_be_bytes());
    buf.extend_from_slice(plaintext.as_bytes());
    buf.extend_from_slice(receive_id.as_bytes());
    let pad = 32 - (buf.len() % 32);
    buf.extend(std::iter::repeat_n(pad as u8, pad));
    let mut prev: [u8; 16] = key[..16].try_into().unwrap();
    let mut out = Vec::with_capacity(buf.len());
    for chunk in buf.chunks_exact(16) {
        let mut xored = [0u8; 16];
        for i in 0..16 {
            xored[i] = chunk[i] ^ prev[i];
        }
        let enc = aes256_encrypt_block(&key, &xored);
        out.extend_from_slice(&enc);
        prev = enc;
    }
    base64::engine::general_purpose::STANDARD.encode(out)
}
