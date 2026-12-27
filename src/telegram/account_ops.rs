//! 账号协议操作模块（登录检测、SpamBot 双向识别、资料/头像更新、手机号交互登录、活跃设备与 2FA）。
//!
//! - [`PhoneLoginManager`] 维护多步交互式登录会话状态，支持验证码、二步密码与超时自动清理；
//! - 内置方形头像自动居中裁剪压缩（JPEG）与 `@SpamBot` 回复智能分类。

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime, NaiveTime};
use grammers_client::SignInError;
use grammers_client::client::LoginToken;
use grammers_client::message::InputMessage;
use grammers_client::peer::{Peer, User};
use grammers_mtsender::InvocationError;
use grammers_session::Session;
use grammers_tl_types as tl;
use hmac::Hmac;
use image::{ImageFormat, ImageReader, Limits, Rgb, RgbImage};
use num_bigint::BigUint;
use rand::Rng;
use regex::Regex;
use sha2::{Digest, Sha256, Sha512};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::error::{
    AppError, AppResult, is_account_frozen_error, is_auth_invalid_error, safe_invocation_error,
};
use crate::models::{
    AccountConnection, AccountRecord, ActiveDeviceInfo, AppSettings, ProfilePlan, ProxyConfig,
    TwoFaStatus, UsernameRule,
};
use crate::storage::now_str;
use crate::telegram::client::ManagedClient;
use crate::telegram::history_ops::{AccountSessionLease, HistoryClientPool};
use crate::telegram::limiter::{BroadcastLimiter, WaitOutcome, request_with_wait};
use crate::telegram::session::{
    DeviceProfile, pick_random_device_profile, save_as_telethon_files_with_profile,
};

#[derive(Debug, Clone)]
pub struct AccountCheckResult {
    pub valid: bool,
    pub status: String,
    pub name: String,
    pub username: String,
    pub phone: String,
    pub about: Option<String>,
    pub note: String,
}

/// 区分真正的账号登录失效（需重导协议号）、疑似冻结与临时网络/代理超时（避免代理抖动、对方注销或失效邀请链接把健康账号误标为「登录失效」）。
pub fn classify_auth_check_error(err_msg: &str) -> &'static str {
    let lower = err_msg.to_lowercase();
    if err_msg.contains("对方账号已注销") || lower.contains("input_user_deactivated") {
        return "连接失败";
    }
    if err_msg.contains("冻结限制")
        || err_msg.contains("已冻结")
        || err_msg.contains("疑似冻结")
        || lower.contains("frozen_")
        || lower.contains("account_frozen")
    {
        "疑似冻结"
    } else if err_msg.contains("登录失效")
        || err_msg.contains("登录已失效")
        || err_msg.contains("会话失效")
        || err_msg.contains("会话已过期")
        || err_msg.contains("认证失效")
        || err_msg.contains("授权失效")
        || err_msg.contains("授权已失效")
        || err_msg.contains("账号已注销")
        || err_msg.contains("账号注销")
        || err_msg.contains("停用")
        || err_msg.contains("封禁")
        || err_msg.contains("未登录")
        || err_msg.contains("已撤销")
        || err_msg.contains("被撤销")
        || err_msg.contains("多处同时使用")
        || lower.contains("auth_key")
        || lower.contains("session_revoked")
        || lower.contains("session_expired")
        || lower.contains("user_deactivated")
    {
        "登录失效"
    } else if err_msg.contains("超时") || lower.contains("timeout") {
        "连接超时"
    } else {
        "连接失败"
    }
}

pub async fn check_account_login(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
) -> AccountCheckResult {
    let lease = match history_pool.acquire_task_session(account, settings).await {
        Ok(l) => l,
        Err(e) => {
            let msg = e.to_string();
            let st = classify_auth_check_error(&msg);
            if matches!(st, "登录失效" | "疑似冻结") {
                history_pool.force_evict(&account.id).await;
            }
            return AccountCheckResult {
                valid: false,
                status: st.into(),
                name: account.name.clone(),
                username: account.username.clone(),
                phone: account.phone.clone(),
                about: account.about.clone(),
                note: msg,
            };
        }
    };

    let me = match tokio::time::timeout(Duration::from_secs(20), lease.client().get_me()).await {
        Ok(Ok(u)) => u,
        Ok(Err(e)) => {
            let msg = safe_invocation_error(&e);
            let st = if is_auth_invalid_error(&e) {
                lease.invalidate().await;
                "登录失效"
            } else if is_account_frozen_error(&e) {
                lease.invalidate().await;
                "疑似冻结"
            } else {
                if matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) {
                    lease.invalidate().await;
                }
                "检测失败"
            };
            return AccountCheckResult {
                valid: false,
                status: st.into(),
                name: account.name.clone(),
                username: account.username.clone(),
                phone: account.phone.clone(),
                about: account.about.clone(),
                note: msg,
            };
        }
        Err(_) => {
            return AccountCheckResult {
                valid: false,
                status: "连接超时".into(),
                name: account.name.clone(),
                username: account.username.clone(),
                phone: account.phone.clone(),
                about: account.about.clone(),
                note: "读取账号资料超时".into(),
            };
        }
    };

    let full_about = match tokio::time::timeout(
        Duration::from_secs(15),
        lease.client().invoke(&tl::functions::users::GetFullUser {
            id: tl::enums::InputUser::UserSelf,
        }),
    )
    .await
    {
        Ok(Ok(tl::enums::users::UserFull::Full(full))) => {
            let tl::enums::UserFull::Full(uf) = full.full_user;
            Some(uf.about.unwrap_or_default())
        }
        Ok(Err(e)) if is_auth_invalid_error(&e) || is_account_frozen_error(&e) => {
            lease.invalidate().await;
            let st = if is_auth_invalid_error(&e) {
                "登录失效"
            } else {
                "疑似冻结"
            };
            return AccountCheckResult {
                valid: false,
                status: st.into(),
                name: me.full_name(),
                username: me.username().unwrap_or_default().to_string(),
                phone: account.phone.clone(),
                about: account.about.clone(),
                note: safe_invocation_error(&e),
            };
        }
        Ok(Err(e)) if matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) => {
            lease.invalidate().await;
            account.about.clone()
        }
        _ => account.about.clone(),
    };

    let name = me.full_name();
    let username = me.username().unwrap_or_default().to_string();
    let phone = me
        .phone()
        .map(|p| {
            if p.starts_with('+') {
                p.to_string()
            } else {
                format!("+{p}")
            }
        })
        .unwrap_or_else(|| account.phone.clone());

    AccountCheckResult {
        valid: true,
        status: "可用".into(),
        name,
        username,
        phone,
        about: full_about,
        note: "登录有效，资料已读取".into(),
    }
}

#[derive(Debug, Clone)]
pub struct RestrictionCheckResult {
    pub status: String,
    pub note: String,
    pub raw: String,
    pub until: String,
    pub checked_at: String,
}

/// Query official @SpamBot with `/start` and classify the reply (never probes strangers).
pub async fn check_account_restriction(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    cancel: &CancellationToken,
) -> RestrictionCheckResult {
    let checked_at = now_str();
    if cancel.is_cancelled() {
        return RestrictionCheckResult {
            status: "已停止".into(),
            note: "未执行检测。".into(),
            raw: String::new(),
            until: String::new(),
            checked_at,
        };
    }

    let lease_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return RestrictionCheckResult {
                status: "已停止".into(),
                note: "未执行检测。".into(),
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
        r = history_pool.acquire_task_session(account, settings) => r,
    };
    let lease = match lease_res {
        Ok(l) => l,
        Err(e) => {
            let msg = e.to_string();
            let st = match classify_auth_check_error(&msg) {
                "登录失效" => {
                    history_pool.force_evict(&account.id).await;
                    "登录失效"
                }
                "疑似冻结" => {
                    history_pool.force_evict(&account.id).await;
                    "疑似冻结"
                }
                _ => "检测失败",
            };
            return RestrictionCheckResult {
                status: st.into(),
                note: msg,
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
    };
    let client = lease.client().clone();

    let bot_resolve = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return RestrictionCheckResult {
                status: "已停止".into(),
                note: "未发送查询。".into(),
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
        r = tokio::time::timeout(
            Duration::from_secs(20),
            client.resolve_username("SpamBot"),
        ) => r,
    };
    let bot_peer = match bot_resolve
    {
        Ok(Ok(Some(Peer::User(u))))
            if u.is_bot()
                && u.username()
                    .map(|s| s.eq_ignore_ascii_case("spambot"))
                    .unwrap_or(false) =>
        {
            let ref_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return RestrictionCheckResult {
                        status: "已停止".into(),
                        note: "未发送查询。".into(),
                        raw: String::new(),
                        until: String::new(),
                        checked_at,
                    };
                }
                r = tokio::time::timeout(Duration::from_secs(10), u.to_ref()) => r,
            };
            match ref_res {
                Ok(Ok(Some(r))) => r,
                _ => {
                    return RestrictionCheckResult {
                        status: "检测失败".into(),
                        note: "无法确认 @SpamBot 身份，未发送查询。".into(),
                        raw: String::new(),
                        until: String::new(),
                        checked_at,
                    };
                }
            }
        }
        Ok(Ok(_)) => {
            return RestrictionCheckResult {
                status: "检测失败".into(),
                note: "无法确认 @SpamBot 身份，未发送查询。".into(),
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
        Ok(Err(e)) => {
            let st = if is_auth_invalid_error(&e) {
                lease.invalidate().await;
                "登录失效"
            } else if is_account_frozen_error(&e) {
                lease.invalidate().await;
                "疑似冻结"
            } else {
                if matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) {
                    lease.invalidate().await;
                }
                "检测失败"
            };
            return RestrictionCheckResult {
                status: st.into(),
                note: safe_invocation_error(&e),
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
        Err(_) => {
            return RestrictionCheckResult {
                status: "检测失败".into(),
                note: "解析 @SpamBot 超时，未发送查询。".into(),
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
    };

    if cancel.is_cancelled() {
        return RestrictionCheckResult {
            status: "已停止".into(),
            note: "未发送查询。".into(),
            raw: String::new(),
            until: String::new(),
            checked_at,
        };
    }

    let sent_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return RestrictionCheckResult {
                status: "已停止".into(),
                note: "未发送查询。".into(),
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
        r = tokio::time::timeout(
            Duration::from_secs(20),
            client.send_message(bot_peer, InputMessage::new().text("/start")),
        ) => r,
    };
    let sent = match sent_res
    {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => {
            let st = if is_auth_invalid_error(&e) {
                lease.invalidate().await;
                "登录失效"
            } else if is_account_frozen_error(&e) {
                lease.invalidate().await;
                "疑似冻结"
            } else {
                if matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) {
                    lease.invalidate().await;
                }
                "检测失败"
            };
            let note = match &e {
                grammers_mtsender::InvocationError::Rpc(rpc)
                    if rpc.name == "YOU_BLOCKED_USER" =>
                {
                    "请先在 Telegram 中解除对 @SpamBot 的屏蔽，再重试。".to_string()
                }
                _ => safe_invocation_error(&e),
            };
            return RestrictionCheckResult {
                status: st.into(),
                note,
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
        Err(_) => {
            return RestrictionCheckResult {
                status: "检测失败".into(),
                note: "发送查询超时，可能已发出，未完成读取回复。".into(),
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
    };

    let sent_id = sent.id();
    let start = Instant::now();
    let max_wait = Duration::from_secs(15);
    let mut replies: Vec<(i32, String)> = Vec::new();
    let mut last_new: Option<Instant> = None;

    while start.elapsed() < max_wait {
        if cancel.is_cancelled() {
            return RestrictionCheckResult {
                status: "已停止".into(),
                note: "查询可能已发出，未完成读取回复。".into(),
                raw: String::new(),
                until: String::new(),
                checked_at,
            };
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return RestrictionCheckResult {
                    status: "已停止".into(),
                    note: "查询可能已发出，未完成读取回复。".into(),
                    raw: String::new(),
                    until: String::new(),
                    checked_at,
                };
            }
            _ = tokio::time::sleep(Duration::from_millis(900)) => {}
        }

        let mut iter = client.iter_messages(bot_peer).limit(8);
        let mut found_new = false;
        loop {
            let next_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return RestrictionCheckResult {
                        status: "已停止".into(),
                        note: "查询可能已发出，未完成读取回复。".into(),
                        raw: String::new(),
                        until: String::new(),
                        checked_at,
                    };
                }
                r = tokio::time::timeout(Duration::from_secs(10), iter.next()) => r,
            };
            match next_res {
                Ok(Ok(Some(msg))) => {
                    if msg.id() <= sent_id {
                        break;
                    }
                    if !msg.outgoing() {
                        let txt = msg.text().trim().to_string();
                        if !txt.is_empty() && !replies.iter().any(|(id, _)| *id == msg.id()) {
                            replies.push((msg.id(), txt));
                            found_new = true;
                        }
                    }
                }
                Ok(Ok(None)) | Err(_) => break,
                Ok(Err(e)) => {
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        lease.invalidate().await;
                        return RestrictionCheckResult {
                            status: if is_auth_invalid_error(&e) {
                                "登录失效".into()
                            } else {
                                "疑似冻结".into()
                            },
                            note: safe_invocation_error(&e),
                            raw: String::new(),
                            until: String::new(),
                            checked_at,
                        };
                    }
                    if matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) {
                        lease.invalidate().await;
                        if replies.is_empty() {
                            return RestrictionCheckResult {
                                status: "检测失败".into(),
                                note: safe_invocation_error(&e),
                                raw: String::new(),
                                until: String::new(),
                                checked_at,
                            };
                        }
                        break;
                    }
                    break;
                }
            }
        }
        if found_new {
            last_new = Some(Instant::now());
        } else if let Some(t) = last_new {
            if t.elapsed() >= Duration::from_millis(1400) {
                break;
            }
        }
    }

    if replies.is_empty() {
        return RestrictionCheckResult {
            status: "检测失败".into(),
            note: "@SpamBot 未在等待时间内回复，请稍后重试。".into(),
            raw: String::new(),
            until: String::new(),
            checked_at,
        };
    }

    replies.sort_by_key(|(id, _)| *id);
    let raw = replies
        .into_iter()
        .map(|(_, t)| t)
        .collect::<Vec<_>>()
        .join("\n\n");
    let (status, note, until) = classify_spambot_reply_detailed(&raw);

    RestrictionCheckResult {
        status,
        note,
        raw,
        until,
        checked_at,
    }
}

fn parse_month_name(token: &str) -> Option<u32> {
    match token.trim().trim_end_matches('.').to_lowercase().as_str() {
        "jan" | "january" | "januari" | "ene" | "enero" | "янв" | "января" => Some(1),
        "feb" | "february" | "februari" | "febrero" | "фев" | "февраля" => Some(2),
        "mar" | "march" | "maret" | "marzo" | "мар" | "марта" => Some(3),
        "apr" | "april" | "abr" | "abril" | "апр" | "апреля" => Some(4),
        "may" | "mayo" | "mei" | "май" | "мая" => Some(5),
        "jun" | "june" | "juni" | "junio" | "июн" | "июня" => Some(6),
        "jul" | "july" | "juli" | "julio" | "июл" | "июля" => Some(7),
        "aug" | "august" | "agustus" | "ago" | "agosto" | "авг" | "августа" => Some(8),
        "sep" | "sept" | "september" | "septiembre" | "сен" | "сент" | "сентября" => Some(9),
        "oct" | "october" | "okt" | "oktober" | "octubre" | "окт" | "октября" => Some(10),
        "nov" | "november" | "noviembre" | "ноя" | "ноября" => Some(11),
        "dec" | "december" | "des" | "desember" | "dic" | "diciembre" | "дек" | "декабря" => {
            Some(12)
        }
        _ => None,
    }
}

/// 从 `@SpamBot` 回复原文中提取临时解限时间（支持英文/中文/俄文常见格式），
/// 若原文标注 `UTC`/`GMT` 则按给定 `tz_offset_secs` 转换为本地时间并格式化为 `YYYY-MM-DD HH:MM`。
pub fn parse_spambot_release_until_with_offset(raw: &str, tz_offset_secs: i32) -> Option<String> {
    use std::sync::OnceLock;

    static RE_DMY_WORD: OnceLock<Regex> = OnceLock::new();
    static RE_MDY_WORD: OnceLock<Regex> = OnceLock::new();
    static RE_YMD_NUM: OnceLock<Regex> = OnceLock::new();
    static RE_DMY_DOT: OnceLock<Regex> = OnceLock::new();

    let format_dt = |year: i32,
                     month: u32,
                     day: u32,
                     hour: u32,
                     min: u32,
                     is_utc: bool|
     -> Option<String> {
        let d = NaiveDate::from_ymd_opt(year, month, day)?;
        let t = NaiveTime::from_hms_opt(hour, min, 0)?;
        let mut dt = NaiveDateTime::new(d, t);
        if is_utc {
            dt += ChronoDuration::seconds(tz_offset_secs as i64);
        }
        Some(dt.format("%Y-%m-%d %H:%M").to_string())
    };

    // 1. "15 Apr 2026, 14:30 UTC" / "15 апр 2026 в 14:30 UTC" / "15 de abril de 2026 a las 14:30 UTC" / "15 Agustus 2026 pukul 14:30 UTC"
    let re_dmy = RE_DMY_WORD.get_or_init(|| {
        Regex::new(
            r"(?i)\b([0-3]?\d)\s+(?:de\s+)?([A-Za-z\u{0400}-\u{04FF}]{3,12})\.?\s+(?:de\s+)?(20\d{2})(?:[\s,]+(?:(?:at|в|pukul|a\s+las)\s+|于\s*)?([0-2]?\d):([0-5]\d)(?::[0-5]\d)?)?(?:\s*(UTC|GMT))?",
        )
        .expect("valid dmy regex")
    });
    for c in re_dmy.captures_iter(raw) {
        if let (Ok(day), Some(mon), Ok(year)) = (
            c[1].parse::<u32>(),
            parse_month_name(&c[2]),
            c[3].parse::<i32>(),
        ) {
            let hour = c.get(4).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
            let min = c.get(5).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
            let is_utc = c.get(6).is_some();
            if let Some(out) = format_dt(year, mon, day, hour, min, is_utc) {
                return Some(out);
            }
        }
    }

    // 2. "April 15, 2026, 14:30 UTC" / "April 15, 2026, 14:30:00 UTC" / "April 15, 2026 at 14:30 UTC" / "Apr 15 2026"
    let re_mdy = RE_MDY_WORD.get_or_init(|| {
        Regex::new(
            r"(?i)\b([A-Za-z]{3,12})\.?\s+([0-3]?\d),?\s+(20\d{2})(?:[\s,]+(?:(?:at|в)\s+|于\s*)?([0-2]?\d):([0-5]\d)(?::[0-5]\d)?)?(?:\s*(UTC|GMT))?",
        )
        .expect("valid mdy regex")
    });
    for c in re_mdy.captures_iter(raw) {
        if let (Some(mon), Ok(day), Ok(year)) = (
            parse_month_name(&c[1]),
            c[2].parse::<u32>(),
            c[3].parse::<i32>(),
        ) {
            let hour = c.get(4).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
            let min = c.get(5).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
            let is_utc = c.get(6).is_some();
            if let Some(out) = format_dt(year, mon, day, hour, min, is_utc) {
                return Some(out);
            }
        }
    }

    // 3. "2026-04-15 14:30" / "2026/04/15 14:30:00 UTC" / "2026-04-15T14:30:00Z" / "2026年4月15日 于 14:30"
    let re_ymd = RE_YMD_NUM.get_or_init(|| {
        Regex::new(
            r"(?i)(20\d{2})[-/年]([01]?\d)[-/月]([0-3]?\d)日?(?:[\s,T]+(?:(?:at|в)\s+|于\s*)?([0-2]?\d):([0-5]\d)(?::[0-5]\d)?)?(?:\s*(UTC|GMT|Z)\b)?",
        )
        .expect("valid ymd regex")
    });
    for c in re_ymd.captures_iter(raw) {
        if let (Ok(year), Ok(mon), Ok(day)) = (
            c[1].parse::<i32>(),
            c[2].parse::<u32>(),
            c[3].parse::<u32>(),
        ) {
            let hour = c.get(4).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
            let min = c.get(5).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
            let is_utc = c.get(6).is_some();
            if let Some(out) = format_dt(year, mon, day, hour, min, is_utc) {
                return Some(out);
            }
        }
    }

    // 4. "15.04.2026, 14:30 UTC" / "15.04.2026, 14:30:00 UTC" / "15.04.2026 в 14:30 UTC"
    let re_dot = RE_DMY_DOT.get_or_init(|| {
        Regex::new(
            r"(?i)\b([0-3]?\d)\.([01]?\d)\.(20\d{2})(?:[\s,]+(?:(?:at|в)\s+|于\s*)?([0-2]?\d):([0-5]\d)(?::[0-5]\d)?)?(?:\s*(UTC|GMT))?",
        )
        .expect("valid dmy dot regex")
    });
    for c in re_dot.captures_iter(raw) {
        if let (Ok(day), Ok(mon), Ok(year)) = (
            c[1].parse::<u32>(),
            c[2].parse::<u32>(),
            c[3].parse::<i32>(),
        ) {
            let hour = c.get(4).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
            let min = c.get(5).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
            let is_utc = c.get(6).is_some();
            if let Some(out) = format_dt(year, mon, day, hour, min, is_utc) {
                return Some(out);
            }
        }
    }

    None
}

/// 从 `@SpamBot` 回复原文解析临时解限本地时间（使用本机时区偏移）。
pub fn parse_spambot_release_until(raw: &str) -> Option<String> {
    let offset_secs = Local::now().offset().local_minus_utc();
    parse_spambot_release_until_with_offset(raw, offset_secs)
}

pub fn classify_spambot_reply_detailed(raw: &str) -> (String, String, String) {
    let norm = raw.replace('’', "'").to_lowercase();
    let free_markers = [
        "good news, no limits are currently applied",
        "your account is free as a bird",
        "no limits are currently applied to your account",
        "ваш аккаунт свободен от каких-либо ограничений",
        "хорошие новости",
        "ограничений не наложено",
        "tu cuenta está libre de limitaciones",
        "buenas noticias, no hay límites",
        "akun anda bebas dari batasan",
        "kabar baik, tidak ada batasan",
        "好消息",
        "目前没有任何限制",
        "目前沒有任何限制",
        "自由的鸟",
        "自由的鳥",
        "像鸟一样自由",
        "像鳥一樣自由",
    ];
    if free_markers.iter().any(|m| norm.contains(m)) {
        return (
            "正常".into(),
            "@SpamBot 反馈当前无账号限制（不保证所有私聊均可送达）".into(),
            String::new(),
        );
    }

    let perm_markers = [
        "permanently limited",
        "permanently restricted",
        "restricted permanently",
        "limited forever",
        "account is limited indefinitely",
        "your account is frozen",
        "your account was frozen",
        "account has been frozen",
        "account is currently frozen",
        "ограничен навсегда",
        "бессрочные ограничения",
        "аккаунт заморожен",
        "tu cuenta ha sido congelada",
        "limitada permanentemente",
        "akun anda dibekukan",
        "dibatasi secara permanen",
        "永久限制",
        "无限期限制",
        "無限期限制",
        "账号已被冻结",
        "帳號已被凍結",
        "账户已被冻结",
        "帳戶已被凍結",
    ];
    if perm_markers.iter().any(|m| norm.contains(m)) {
        let note = if norm.contains("frozen")
            || norm.contains("заморожен")
            || norm.contains("congelada")
            || norm.contains("dibekukan")
            || norm.contains("冻结")
            || norm.contains("凍結")
        {
            "账号被 @SpamBot 标记为冻结/永久限制"
        } else {
            "账号被 @SpamBot 标记为永久/无限期限制"
        };
        return ("永久受限".into(), note.into(), String::new());
    }

    let limited_markers = [
        "while the account is limited",
        "while your account is limited",
        "your account is limited",
        "your account is now limited",
        "your account is currently limited",
        "can't send messages to non-contacts",
        "can only send messages to mutual contacts",
        "who don't have your number",
        "who don't have your phone number",
        "i'm afraid some telegram users",
        "i'm afraid your account",
        "limited until",
        "released on",
        "automatically removed on",
        "unfortunately",
        "some actions can trigger",
        "на ваш аккаунт наложены ограничения",
        "ограничения будут автоматически сняты",
        "к сожалению",
        "вы не можете писать",
        "только взаимным контактам",
        "tu cuenta está limitada",
        "tu cuenta tiene limitaciones",
        "akun anda dibatasi",
        "akun anda sedang dibatasi",
        "账号目前受到限制",
        "帳號目前受到限制",
        "只能给双向联系人",
        "只能給雙向聯絡人",
        "无法向陌生人",
        "無法向陌生人",
        "限制将于",
        "限制將於",
    ];
    if limited_markers.iter().any(|m| norm.contains(m)) {
        let until = parse_spambot_release_until(raw).unwrap_or_default();
        let note = if until.is_empty() {
            "账号存在双向/陌生人私聊限制，请双击查看 @SpamBot 原文".into()
        } else {
            format!("临时双向受限，预计于 {until} 自动解除（到期后系统将自动复检）")
        };
        return ("双向受限".into(), note, until);
    }

    (
        "待核实".into(),
        "已收到 @SpamBot 回复，但未匹配已知模板，请查看回复原文".into(),
        String::new(),
    )
}

#[cfg(test)]
pub fn classify_spambot_reply(raw: &str) -> (String, String) {
    let (status, note, _until) = classify_spambot_reply_detailed(raw);
    (status, note)
}

// ---------- Avatar Square JPEG Processing ----------

/// 安全校验并解码上传图片（含宽高上限与内存上限，防止超大图解压炸弹耗尽内存）。
pub fn decode_image_safely(raw_bytes: &[u8]) -> AppResult<(ImageFormat, image::DynamicImage)> {
    const MAX_DIM: u32 = 8192;
    const MAX_PIXELS: u64 = 32_000_000;

    let mut reader = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|e| AppError::bad_request(format!("无法读取图片格式: {e}")))?;
    let fmt = reader
        .format()
        .ok_or_else(|| AppError::bad_request("无法识别的图片格式（支持 JPG / PNG / WebP / GIF）"))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIM);
    limits.max_image_height = Some(MAX_DIM);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);

    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| AppError::bad_request(format!("图片尺寸异常或超过安全限制（上限 {MAX_DIM}×{MAX_DIM}）: {e}")))?;
    if w == 0 || h == 0 || (w as u64).saturating_mul(h as u64) > MAX_PIXELS {
        return Err(AppError::bad_request(format!(
            "图片尺寸过大或无效（{w}×{h}，上限 3200 万像素）"
        )));
    }

    let mut dec_reader = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|e| AppError::bad_request(format!("无法读取图片格式: {e}")))?;
    let mut dec_limits = Limits::default();
    dec_limits.max_image_width = Some(MAX_DIM);
    dec_limits.max_image_height = Some(MAX_DIM);
    dec_limits.max_alloc = Some(128 * 1024 * 1024);
    dec_reader.limits(dec_limits);

    let img = dec_reader
        .decode()
        .map_err(|e| AppError::bad_request(format!("不支持或已损坏的图片: {e}")))?;
    Ok((fmt, img))
}

pub fn process_avatar_square_jpeg(raw_bytes: &[u8]) -> AppResult<Vec<u8>> {
    let (_fmt, img) = decode_image_safely(raw_bytes)?;

    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return Err(AppError::bad_request("图片尺寸无效"));
    }

    // Center crop to square
    let side = w.min(h);
    let x0 = (w - side) / 2;
    let y0 = (h - side) / 2;

    // Composite onto white background (matching original RGBA -> white RGB logic)
    let mut rgb = RgbImage::new(side, side);
    for y in 0..side {
        for x in 0..side {
            let p = rgba.get_pixel(x0 + x, y0 + y).0;
            let a = p[3] as f32 / 255.0;
            let r = (p[0] as f32 * a + 255.0 * (1.0 - a)).round() as u8;
            let g = (p[1] as f32 * a + 255.0 * (1.0 - a)).round() as u8;
            let b = (p[2] as f32 * a + 255.0 * (1.0 - a)).round() as u8;
            rgb.put_pixel(x, y, Rgb([r, g, b]));
        }
    }

    let dyn_img = image::DynamicImage::ImageRgb8(rgb);
    let final_img = if side > 800 {
        dyn_img.resize(800, 800, image::imageops::FilterType::Lanczos3)
    } else {
        dyn_img
    };

    let mut out = Cursor::new(Vec::new());
    final_img
        .write_to(&mut out, ImageFormat::Jpeg)
        .map_err(|e| AppError::internal(format!("编码头像 JPEG 失败: {e}")))?;
    Ok(out.into_inner())
}

// ---------- Random Username Generation & Checking ----------

pub fn validate_username_rule(rule: &UsernameRule, count: usize) -> AppResult<()> {
    static PREFIX_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let prefix = rule.prefix.trim();
    let re = PREFIX_RE.get_or_init(|| Regex::new(r"^[A-Za-z]+$").expect("valid prefix regex"));
    if !re.is_match(prefix) {
        return Err(AppError::bad_request("固定前缀只能填写英文字母，不需要 @。"));
    }
    if !(5..=32).contains(&rule.length) {
        return Err(AppError::bad_request(
            "用户名总长度必须在 5–32 位之间（包含前缀）。",
        ));
    }
    if rule.length <= prefix.len() {
        return Err(AppError::bad_request(
            "前缀后至少保留 1 位随机字符，请增加总长度。",
        ));
    }
    let suffix_len = rule.length - prefix.len();
    let alphabet_size: u128 = if rule.suffix_mode == "digits" { 10 } else { 36 };
    let capacity = alphabet_size.saturating_pow(suffix_len as u32);
    if capacity < count.max(1) as u128 {
        return Err(AppError::bad_request(
            "此规则可生成的不同用户名不足，请增加长度。",
        ));
    }
    Ok(())
}

pub fn generate_unique_username(
    rule: &UsernameRule,
    used: &mut HashSet<String>,
) -> AppResult<String> {
    let prefix = rule.prefix.trim().to_ascii_lowercase();
    let suffix_len = rule.length.saturating_sub(prefix.len());
    let charset: &[u8] = if rule.suffix_mode == "digits" {
        b"0123456789"
    } else {
        b"abcdefghijklmnopqrstuvwxyz0123456789"
    };
    let mut rng = rand::rng();
    for _ in 0..2000 {
        let mut candidate = String::with_capacity(rule.length);
        candidate.push_str(&prefix);
        for _ in 0..suffix_len {
            let idx = rng.random_range(0..charset.len());
            candidate.push(charset[idx] as char);
        }
        if used.insert(candidate.clone()) {
            return Ok(candidate);
        }
    }
    Err(AppError::bad_request(
        "可用的随机组合不足，请增加用户名长度后重试。",
    ))
}

/// Check username availability (retrying up to `attempts` newly generated candidates if occupied),
/// sharing the process-wide account session pool and honoring `FLOOD_WAIT` via [`BroadcastLimiter`].
#[allow(clippy::too_many_arguments)]
pub async fn check_username_for_account(
    account: &AccountRecord,
    initial_candidate: &str,
    rule: Option<&UsernameRule>,
    reserved: &mut HashSet<String>,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
) -> (bool, String, String) {
    let lease_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return (false, initial_candidate.to_string(), "已停止".into()),
        r = history_pool.acquire_task_session(account, settings) => r,
    };
    let lease = match lease_res {
        Ok(l) => l,
        Err(e) => {
            let msg = e.to_string();
            if matches!(classify_auth_check_error(&msg), "登录失效" | "疑似冻结") {
                history_pool.force_evict(&account.id).await;
            }
            return (false, initial_candidate.to_string(), msg);
        }
    };
    let client = lease.client().clone();

    let mut candidate = initial_candidate.trim().trim_start_matches('@').to_string();
    let max_attempts = if rule.is_some() { 5 } else { 1 };

    for attempt in 0..max_attempts {
        if cancel.is_cancelled() {
            return (false, candidate, "已停止".into());
        }
        if attempt > 0 || candidate.is_empty() {
            if let Some(r) = rule {
                match generate_unique_username(r, reserved) {
                    Ok(c) => candidate = c,
                    Err(e) => return (false, candidate, e.to_string()),
                }
            }
        }
        let wres = request_with_wait(
            limiter,
            &account.id,
            &format!("check_uname:{candidate}"),
            cancel,
            |_, _| {},
            || {
                let c = client.clone();
                let u = candidate.clone();
                async move {
                    c.invoke(&tl::functions::account::CheckUsername { username: u })
                        .await
                }
            },
        )
        .await;
        match wres {
            Ok(true) => return (true, candidate, "可用（检测时）".into()),
            Ok(false) => {
                if attempt + 1 >= max_attempts {
                    return (
                        false,
                        candidate,
                        format!("尝试 {max_attempts} 次仍不可用，请修改前缀或增加长度"),
                    );
                }
            }
            Err(WaitOutcome::Stopped) => return (false, candidate, "已停止".into()),
            Err(WaitOutcome::Error(e)) => {
                let msg = safe_invocation_error(&e);
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                    return (false, candidate, msg);
                }
                if matches!(&e, grammers_mtsender::InvocationError::Rpc(rpc) if rpc.name == "USERNAME_OCCUPIED" || rpc.name == "USERNAME_PURCHASE_AVAILABLE")
                    && attempt + 1 < max_attempts
                {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return (false, candidate, "已停止".into()),
                        _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
                    }
                }
                return (false, candidate, msg);
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return (false, candidate, "已停止".into()),
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }

    (
        false,
        candidate,
        format!("尝试 {max_attempts} 次仍不可用，请修改前缀或增加长度"),
    )
}

/// Apply profile updates per-field with explicit per-field reporting, shared session pooling,
/// and `FLOOD_WAIT` backoff via [`BroadcastLimiter`].
#[allow(clippy::too_many_arguments)]
/// 判断 RPC 报错是否为非大会员简介超过 70 UTF-16 字符上限触发的 `ABOUT_TOO_LONG`。
pub fn is_about_too_long_error(err: &InvocationError) -> bool {
    matches!(err, InvocationError::Rpc(rpc) if rpc.name == "ABOUT_TOO_LONG")
}

/// 当非大会员账号触发 `ABOUT_TOO_LONG` 时，按 Telegram 普通账号 70 UTF-16 单元上限安全裁剪简介（已 <=70 则返回 `None` 避免无效重试）。
pub fn truncate_about_for_non_premium(about: &str) -> Option<String> {
    if about.encode_utf16().count() <= 70 {
        return None;
    }
    let shortened = crate::telegram::parser::truncate_telegram_text(about.trim(), 70).into_owned();
    if shortened.is_empty() || shortened == about {
        None
    } else {
        Some(shortened)
    }
}

pub async fn apply_profile_plan<F>(
    account: &AccountRecord,
    plan: &ProfilePlan,
    avatar_jpeg: Option<&[u8]>,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    limiter: &BroadcastLimiter,
    cancel: &CancellationToken,
    mut emit: F,
) -> (Option<AccountCheckResult>, bool)
where
    F: FnMut(&str, &str, &str),
{
    let lease_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            emit("连接", "已停止", "已停止");
            return (None, false);
        }
        r = history_pool.acquire_task_session(account, settings) => r,
    };
    let lease = match lease_res {
        Ok(l) => l,
        Err(e) => {
            let msg = e.to_string();
            let field = match classify_auth_check_error(&msg) {
                "登录失效" => {
                    history_pool.force_evict(&account.id).await;
                    "登录"
                }
                "疑似冻结" => {
                    history_pool.force_evict(&account.id).await;
                    "风控"
                }
                _ => "连接",
            };
            emit(field, "失败", &msg);
            // 连接或登录失效必须返回 any_failed = true，禁止汇总误判为成功
            return (None, true);
        }
    };
    let client = lease.client().clone();

    let mut any_failed = false;

    // 1. Pre-check target username if requested (before modifying any field);
    //    skip if the account already owns the exact target username so retries/re-runs don't falsely fail with USERNAME_OCCUPIED.
    let target_username = plan
        .usernames
        .get(&account.id)
        .map(|s| s.trim().trim_start_matches('@').to_string())
        .filter(|s| !s.is_empty());
    let already_same_username = target_username.as_deref().is_some_and(|u| {
        let cur = account.username.trim().trim_start_matches('@');
        !cur.is_empty() && cur.eq_ignore_ascii_case(u)
    });

    if let Some(ref uname) = target_username {
        if !already_same_username {
            if cancel.is_cancelled() {
                emit("用户名检测", "已停止", "已停止");
                return (None, false);
            }
            let wres = request_with_wait(
                limiter,
                &account.id,
                &format!("profile_chk_uname:{uname}"),
                cancel,
                |_, _| {},
                || {
                    let c = client.clone();
                    let u = uname.clone();
                    async move {
                        c.invoke(&tl::functions::account::CheckUsername { username: u })
                            .await
                    }
                },
            )
            .await;
            match wres {
                Ok(true) => {}
                Ok(false) => {
                    emit(
                        "用户名检测",
                        "失败",
                        "用户名已不可用，请重新生成并检测；本账号未修改",
                    );
                    return (None, true);
                }
                Err(WaitOutcome::Stopped) => {
                    emit("用户名检测", "已停止", "已停止");
                    return (None, false);
                }
                Err(WaitOutcome::Error(e)) => {
                    if is_auth_invalid_error(&e)
                        || crate::error::is_account_frozen_error(&e)
                        || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                    {
                        lease.invalidate().await;
                    }
                    emit(
                        "用户名检测",
                        "失败",
                        &format!("{}；本账号未修改", safe_invocation_error(&e)),
                    );
                    return (None, true);
                }
            }
        }
    }

    // 2. Update first_name / last_name
    if let Some(ref first_name) = plan.first_name {
        if cancel.is_cancelled() {
            emit("姓名", "已停止", "已停止；已完成的修改仍然生效");
            return (None, any_failed);
        }
        emit("姓名", "执行中", "正在修改；如意外中断请先核实结果");
        let wres = request_with_wait(
            limiter,
            &account.id,
            "profile_name",
            cancel,
            |_, _| {},
            || {
                let c = client.clone();
                let fn_c = first_name.clone();
                let ln_c = plan.last_name.clone();
                async move {
                    c.invoke(&tl::functions::account::UpdateProfile {
                        first_name: Some(fn_c),
                        last_name: Some(ln_c),
                        about: None,
                    })
                    .await
                }
            },
        )
        .await;
        match wres {
            Ok(_) => emit("姓名", "成功", "已修改"),
            Err(WaitOutcome::Stopped) => {
                emit("姓名", "已停止", "已停止；已完成的修改仍然生效");
                return (None, any_failed);
            }
            Err(WaitOutcome::Error(e)) => {
                any_failed = true;
                emit("姓名", "失败", &safe_invocation_error(&e));
                if is_auth_invalid_error(&e)
                    || crate::error::is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                    return (None, true);
                }
            }
        }
    }

    // 3. Update bio / about
    if let Some(ref about) = plan.about {
        if cancel.is_cancelled() {
            emit("简介", "已停止", "已停止；已完成的修改仍然生效");
            return (None, any_failed);
        }
        emit("简介", "执行中", "正在修改；如意外中断请先核实结果");
        let wres = request_with_wait(
            limiter,
            &account.id,
            "profile_about",
            cancel,
            |_, _| {},
            || {
                let c = client.clone();
                let ab_c = about.clone();
                async move {
                    c.invoke(&tl::functions::account::UpdateProfile {
                        first_name: None,
                        last_name: None,
                        about: Some(ab_c),
                    })
                    .await
                }
            },
        )
        .await;
        match wres {
            Ok(_) => emit("简介", "成功", "已修改"),
            Err(WaitOutcome::Stopped) => {
                emit("简介", "已停止", "已停止；已完成的修改仍然生效");
                return (None, any_failed);
            }
            Err(WaitOutcome::Error(e)) => {
                // 非大会员账号上限为 70 UTF-16 字符；若批量混合池简介在 71–140 字区间触发 ABOUT_TOO_LONG，自动裁剪至 ≤70 字透明重试
                if is_about_too_long_error(&e) {
                    if let Some(short_about) = truncate_about_for_non_premium(about) {
                        let retry_res = request_with_wait(
                            limiter,
                            &account.id,
                            "profile_about_short",
                            cancel,
                            |_, _| {},
                            || {
                                let c = client.clone();
                                let ab_c = short_about.clone();
                                async move {
                                    c.invoke(&tl::functions::account::UpdateProfile {
                                        first_name: None,
                                        last_name: None,
                                        about: Some(ab_c),
                                    })
                                    .await
                                }
                            },
                        )
                        .await;
                        match retry_res {
                            Ok(_) => {
                                emit("简介", "成功", "已修改（非大会员自动适配 ≤70 字上限）");
                                // 无需记为失败
                            }
                            Err(WaitOutcome::Stopped) => {
                                emit("简介", "已停止", "已停止；已完成的修改仍然生效");
                                return (None, any_failed);
                            }
                            Err(WaitOutcome::Error(e2)) => {
                                any_failed = true;
                                emit("简介", "失败", &safe_invocation_error(&e2));
                                if is_auth_invalid_error(&e2)
                                    || crate::error::is_account_frozen_error(&e2)
                                    || matches!(
                                        e2,
                                        InvocationError::Dropped(_)
                                            | InvocationError::Transport(_)
                                    )
                                {
                                    lease.invalidate().await;
                                    return (None, true);
                                }
                            }
                        }
                    } else {
                        any_failed = true;
                        emit("简介", "失败", &safe_invocation_error(&e));
                    }
                } else {
                    any_failed = true;
                    emit("简介", "失败", &safe_invocation_error(&e));
                    if is_auth_invalid_error(&e)
                        || crate::error::is_account_frozen_error(&e)
                        || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                    {
                        lease.invalidate().await;
                        return (None, true);
                    }
                }
            }
        }
    }

    // 3.5. Optional: clear all historical profile avatars before uploading new ones (prevents recycled account avatar leaks)
    if plan.clear_old_avatars {
        if cancel.is_cancelled() {
            emit("清理旧头像", "已停止", "已停止；已完成的修改仍然生效");
            return (None, any_failed);
        }
        emit("清理旧头像", "执行中", "正在拉取历史头像列表");
        let list_res = request_with_wait(
            limiter,
            &account.id,
            "profile_get_photos",
            cancel,
            |_, _| {},
            || {
                let c = client.clone();
                async move {
                    c.invoke(&tl::functions::photos::GetUserPhotos {
                        user_id: tl::enums::InputUser::UserSelf,
                        offset: 0,
                        max_id: 0,
                        limit: 100,
                    })
                    .await
                }
            },
        )
        .await;
        match list_res {
            Ok(photos_enum) => {
                let raw_photos = match photos_enum {
                    tl::enums::photos::Photos::Photos(p) => p.photos,
                    tl::enums::photos::Photos::Slice(p) => p.photos,
                };
                let input_photos: Vec<tl::enums::InputPhoto> = raw_photos
                    .into_iter()
                    .filter_map(|p| match p {
                        tl::enums::Photo::Photo(photo) => {
                            Some(tl::enums::InputPhoto::Photo(tl::types::InputPhoto {
                                id: photo.id,
                                access_hash: photo.access_hash,
                                file_reference: photo.file_reference,
                            }))
                        }
                        tl::enums::Photo::Empty(_) => None,
                    })
                    .collect();
                if input_photos.is_empty() {
                    emit("清理旧头像", "成功", "当前无历史头像");
                } else {
                    let count = input_photos.len();
                    let del_res = request_with_wait(
                        limiter,
                        &account.id,
                        "profile_del_photos",
                        cancel,
                        |_, _| {},
                        || {
                            let c = client.clone();
                            let ids = input_photos.clone();
                            async move {
                                c.invoke(&tl::functions::photos::DeletePhotos { id: ids })
                                    .await
                            }
                        },
                    )
                    .await;
                    match del_res {
                        Ok(_) => emit("清理旧头像", "成功", &format!("已清理 {count} 张历史头像")),
                        Err(WaitOutcome::Stopped) => {
                            emit("清理旧头像", "已停止", "已停止；已完成的修改仍然生效");
                            return (None, any_failed);
                        }
                        Err(WaitOutcome::Error(e)) => {
                            any_failed = true;
                            emit("清理旧头像", "失败", &safe_invocation_error(&e));
                            if is_auth_invalid_error(&e)
                                || crate::error::is_account_frozen_error(&e)
                                || matches!(
                                    e,
                                    InvocationError::Dropped(_) | InvocationError::Transport(_)
                                )
                            {
                                lease.invalidate().await;
                                return (None, true);
                            }
                        }
                    }
                }
            }
            Err(WaitOutcome::Stopped) => {
                emit("清理旧头像", "已停止", "已停止；已完成的修改仍然生效");
                return (None, any_failed);
            }
            Err(WaitOutcome::Error(e)) => {
                any_failed = true;
                emit("清理旧头像", "失败", &safe_invocation_error(&e));
                if is_auth_invalid_error(&e)
                    || crate::error::is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                    return (None, true);
                }
            }
        }
    }

    // 4. Update avatar
    if let Some(jpeg) = avatar_jpeg {
        if cancel.is_cancelled() {
            emit("头像", "已停止", "已停止；已完成的修改仍然生效");
            return (None, any_failed);
        }
        emit("头像", "执行中", "正在上传头像");
        let mut cursor = Cursor::new(jpeg);
        let upload_outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            res = tokio::time::timeout(
                Duration::from_secs(30),
                client.upload_stream(&mut cursor, jpeg.len(), "avatar.jpg".to_string()),
            ) => Some(res),
        };
        match upload_outcome {
            None => {
                emit("头像", "已停止", "已停止；已完成的修改仍然生效");
                return (None, any_failed);
            }
            Some(Ok(Ok(uploaded))) => {
                let raw_file = uploaded.raw;
                let wres = request_with_wait(
                    limiter,
                    &account.id,
                    "profile_avatar",
                    cancel,
                    |_, _| {},
                    || {
                        let c = client.clone();
                        let rf = raw_file.clone();
                        async move {
                            c.invoke(&tl::functions::photos::UploadProfilePhoto {
                                fallback: false,
                                bot: None,
                                file: Some(rf),
                                video: None,
                                video_start_ts: None,
                                video_emoji_markup: None,
                            })
                            .await
                        }
                    },
                )
                .await;
                match wres {
                    Ok(_) => emit("头像", "成功", "已修改"),
                    Err(WaitOutcome::Stopped) => {
                        emit("头像", "已停止", "已停止；已完成的修改仍然生效");
                        return (None, any_failed);
                    }
                    Err(WaitOutcome::Error(e)) => {
                        any_failed = true;
                        emit("头像", "失败", &safe_invocation_error(&e));
                        if is_auth_invalid_error(&e)
                            || crate::error::is_account_frozen_error(&e)
                            || matches!(
                                e,
                                InvocationError::Dropped(_) | InvocationError::Transport(_)
                            )
                        {
                            lease.invalidate().await;
                            return (None, true);
                        }
                    }
                }
            }
            Some(Ok(Err(e))) => {
                any_failed = true;
                let inv = crate::telegram::broadcast_ops::unwrap_upload_stream_error(e);
                let err_s = safe_invocation_error(&inv);
                emit("头像", "失败", &format!("头像上传失败: {err_s}"));
                if is_auth_invalid_error(&inv)
                    || is_account_frozen_error(&inv)
                    || matches!(inv, InvocationError::Dropped(_) | InvocationError::Transport(_))
                    || matches!(classify_auth_check_error(&err_s), "登录失效" | "疑似冻结")
                {
                    lease.invalidate().await;
                    return (None, true);
                }
            }
            Some(Err(_)) => {
                any_failed = true;
                emit("头像", "失败", "头像上传超时");
            }
        }
    }

    // 5. Update username
    if let Some(ref uname) = target_username {
        if already_same_username {
            emit("用户名", "成功", &format!("当前已为 @{uname}（无需重复修改）"));
        } else {
            if cancel.is_cancelled() {
                emit("用户名", "已停止", "已停止；已完成的修改仍然生效");
                return (None, any_failed);
            }
            emit("用户名", "执行中", "正在修改用户名");
            let wres = request_with_wait(
                limiter,
                &account.id,
                &format!("profile_uname:{uname}"),
                cancel,
                |_, _| {},
                || {
                    let c = client.clone();
                    let u = uname.clone();
                    async move {
                        c.invoke(&tl::functions::account::UpdateUsername { username: u })
                            .await
                    }
                },
            )
            .await;
            match wres {
                Ok(_) => emit("用户名", "成功", &format!("已修改为 @{uname}")),
                Err(WaitOutcome::Stopped) => {
                    emit("用户名", "已停止", "已停止；已完成的修改仍然生效");
                    return (None, any_failed);
                }
                Err(WaitOutcome::Error(InvocationError::Rpc(ref rpc)))
                    if rpc.name == "USERNAME_NOT_MODIFIED" =>
                {
                    emit("用户名", "成功", &format!("当前已为 @{uname}（无需重复修改）"));
                }
                Err(WaitOutcome::Error(e)) => {
                    any_failed = true;
                    emit("用户名", "失败", &safe_invocation_error(&e));
                    if is_auth_invalid_error(&e)
                        || crate::error::is_account_frozen_error(&e)
                        || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                    {
                        lease.invalidate().await;
                        return (None, true);
                    }
                }
            }
        }
    }

    // Read updated profile back (cancel-aware so stopping exits immediately)
    let me_res = if cancel.is_cancelled() {
        None
    } else {
        match tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = tokio::time::timeout(Duration::from_secs(15), client.get_me()) => Some(r),
        } {
            Some(Ok(Ok(u))) => Some(u),
            Some(Ok(Err(e))) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                None
            }
            _ => None,
        }
    };
    let updated = if let Some(me) = me_res {
        let full_req = tl::functions::users::GetFullUser {
            id: tl::enums::InputUser::UserSelf,
        };
        let full_res = if cancel.is_cancelled() {
            None
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                r = tokio::time::timeout(Duration::from_secs(10), client.invoke(&full_req)) => Some(r),
            }
        };
        let about = match full_res {
            Some(Ok(Ok(tl::enums::users::UserFull::Full(full)))) => {
                let tl::enums::UserFull::Full(uf) = full.full_user;
                Some(uf.about.unwrap_or_default())
            }
            _ => plan.about.clone().or_else(|| account.about.clone()),
        };
        Some(AccountCheckResult {
            valid: true,
            status: "可用".into(),
            name: me.full_name(),
            username: me.username().unwrap_or_default().to_string(),
            phone: account.phone.clone(),
            about,
            note: if any_failed { "部分完成".into() } else { "修改成功".into() },
        })
    } else {
        None
    };

    (updated, any_failed)
}

// ---------- Interactive Web Phone Login Manager (Phone -> Code -> Optional 2FA) ----------

pub struct PendingLogin {
    pub managed: ManagedClient,
    pub owner: String,
    pub phone: String,
    pub api_id: i32,
    pub api_hash: String,
    pub device_profile: DeviceProfile,
    pub is_qr: bool,
    pub login_token: Option<LoginToken>,
    /// 缓存已校验通过的 `account.Password` SRP 挑战参数（校验前先严格校验 `p`/`g`/`srp_b` 防 panic，并下放阻塞线程池算 PBKDF2）
    pub pending_password: Option<tl::types::account::Password>,
    /// 标记已进入 2FA 云密码阶段：若 `check_password` 因网络超时/限流失败消费了旧 SRP 参数，重试时自动调用 `GetPassword` 刷新
    pub awaiting_password: bool,
    /// 标记登录会话已终结（已完成、已取消或已失效），防止并发等待同一互斥锁的重复提交/轮询二次落盘
    pub completed: bool,
    pub connection: AccountConnection,
    pub created_at: Instant,
}

/// 校验多用户在线登录会话归属：仅允许发起该会话的操作人或超级管理员推进/取消，防止跨账号劫持。
pub fn ensure_pending_login_owner(owner: &str, actor: &str, is_admin: bool) -> AppResult<()> {
    if is_admin || owner.trim().is_empty() || owner.trim().eq_ignore_ascii_case(actor.trim()) {
        return Ok(());
    }
    Err(AppError::forbidden("无权操作其他成员发起的在线登录会话"))
}

#[derive(Default)]
pub struct PhoneLoginManager {
    sessions: Mutex<HashMap<String, Arc<Mutex<PendingLogin>>>>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PhoneLoginStepResult {
    pub login_id: String,
    /// "code_sent" | "password_required" | "completed"
    pub stage: String,
    pub note: String,
    pub hint: Option<String>,
    pub account: Option<AccountRecord>,
}

/// 原生二维码扫码登录状态返回体。
#[derive(Debug, Clone, serde::Serialize)]
pub struct QrLoginStepResult {
    pub login_id: String,
    /// `"waiting"` | `"password_required"` | `"completed"`
    pub stage: String,
    pub qr_url: Option<String>,
    pub expires_at: Option<i32>,
    pub note: String,
    pub hint: Option<String>,
    pub account: Option<AccountRecord>,
}

/// 将 Telegram `auth.exportLoginToken` 返回的二进制 token 编码为官方扫码 URI（`tg://login?token=...`）。
pub fn format_qr_login_url(token: &[u8]) -> String {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    format!("tg://login?token={encoded}")
}

/// 严格校验 Telegram 2FA SRP 模数、生成元与服务端公钥 `g_b` 参数（符合 Telegram SRP-6a 规范 `2^2047 < p < 2^2048` 且 `0 < g_b < p`），
/// 避免 `grammers-crypto` 内部 `pad_to_256` / `check_p_and_g` 发生 panic 或接受退化群元素。
pub(crate) fn validate_srp_algo_params(
    p: &[u8],
    g: i32,
    srp_b: Option<&[u8]>,
) -> AppResult<()> {
    if p.len() != 256 || (p[0] & 0x80) == 0 || !(2..=7).contains(&g) {
        return Err(AppError::bad_request(
            "Telegram 返回了异常的 2FA SRP 模数或生成元参数",
        ));
    }
    if let Some(b) = srp_b {
        if b.is_empty() || b.len() > 256 {
            return Err(AppError::bad_request(
                "Telegram 返回了异常的 2FA SRP 挑战参数 B",
            ));
        }
        let big_p = BigUint::from_bytes_be(p);
        let big_b = BigUint::from_bytes_be(b);
        if big_b == BigUint::from(0u8) || big_b >= big_p {
            return Err(AppError::bad_request(
                "Telegram 返回了非法的 2FA SRP 挑战参数 B（需满足 0 < g_b < p）",
            ));
        }
    }
    if !grammers_crypto::two_factor_auth::check_p_and_g(p, &g) {
        return Err(AppError::bad_request(
            "Telegram 2FA SRP 素数模数校验未通过",
        ));
    }
    Ok(())
}

/// 判断缓存的 2FA SRP 挑战参数提交 `auth.CheckPassword` 时遇到的 RPC 错误是否属于过期/失效挑战，
/// 若命中且本次使用的是扫码阶段缓存的旧 `pending_password`，应自动调用 `account.GetPassword` 刷新一次后无感重试。
pub(crate) fn is_retryable_cached_srp_error(err: &InvocationError) -> bool {
    matches!(
        err,
        InvocationError::Rpc(rpc)
            if matches!(rpc.name.as_str(), "SRP_ID_INVALID" | "SRP_PASSWORD_CHANGED")
    )
}

/// 校验 `account.Password` 是否处于可用 2FA SRP 状态，并在阻塞线程池完成安全参数校验（防 `check_password` panic）。
fn extract_validated_srp_challenge(
    pw: tl::types::account::Password,
) -> AppResult<(
    tl::types::PasswordKdfAlgoSha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow,
    i64,
    Vec<u8>,
)> {
    if !pw.has_password {
        return Err(AppError::bad_request(
            "该账号的两步验证已在其他设备关闭，请重新开始登录",
        ));
    }
    let Some(tl::enums::PasswordKdfAlgo::Sha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow(algo)) =
        pw.current_algo
    else {
        return Err(AppError::bad_request("不支持当前账号的两步验证加密算法"));
    };
    let srp_id = pw
        .srp_id
        .ok_or_else(|| AppError::bad_request("缺少两步验证 SRP 会话标识，请重试"))?;
    let srp_b = pw
        .srp_b
        .ok_or_else(|| AppError::bad_request("缺少两步验证 SRP 挑战参数，请重试"))?;
    Ok((algo, srp_id, srp_b))
}

/// 从 `auth.Authorization` 直接提取已授权 `User`，避免额外 `get_me()` 超时导致已授权会话被卡死；仅 `User::Empty` 时回退 `get_me()`。
async fn extract_authorized_user(
    client: &grammers_client::Client,
    auth: tl::enums::auth::Authorization,
) -> AppResult<User> {
    match auth {
        tl::enums::auth::Authorization::SignUpRequired(_) => Err(AppError::bad_request(
            "该账号尚未完成注册，无法导入。",
        )),
        tl::enums::auth::Authorization::Authorization(a) => match a.user {
            tl::enums::User::Empty(_) => tokio::time::timeout(
                Duration::from_secs(20),
                client.get_me(),
            )
            .await
            .map_err(|_| AppError::bad_request("登录已授权但读取账号资料超时"))?
            .map_err(|e| AppError::bad_request(safe_invocation_error(&e))),
            raw_user => Ok(User::from_raw(client, raw_user)),
        },
    }
}

/// 将已通过验证的交互式登录会话安全落盘为标准 Telethon `.session` + `.json` 主号文件。
async fn finalize_logged_in_user(
    guard: &PendingLogin,
    user: &grammers_client::peer::User,
    masters_dir: &Path,
    remark: &str,
) -> AppResult<AccountRecord> {
    let logged_phone = user
        .phone()
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            if p.starts_with('+') {
                p.to_string()
            } else {
                format!("+{p}")
            }
        })
        .unwrap_or_else(|| {
            if !guard.phone.is_empty() {
                guard.phone.clone()
            } else {
                format!("+id{}", user.id().bare_id_unchecked())
            }
        });

    let safe_phone_stem: String = logged_phone
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(24)
        .collect();
    let stem = format!(
        "master_{}_{}",
        if safe_phone_stem.is_empty() {
            "user"
        } else {
            safe_phone_stem.as_str()
        },
        &uuid::Uuid::new_v4().to_string()[..8]
    );
    let first = user.first_name().unwrap_or_default().to_string();
    let last = user.last_name().unwrap_or_default().to_string();
    let uname = user.username().unwrap_or_default().to_string();

    let dir_owned = masters_dir.to_path_buf();
    let stem_owned = stem.clone();
    let session_arc = Arc::clone(&guard.managed.session);
    let api_id_val = guard.api_id;
    let api_hash_owned = guard.api_hash.clone();
    let phone_owned = logged_phone.clone();
    let first_owned = first.clone();
    let last_owned = last.clone();
    let uname_owned = uname.clone();
    let device_profile_val = guard.device_profile;
    let (session_path, json_path, fp) = tokio::task::spawn_blocking(move || {
        save_as_telethon_files_with_profile(
            &dir_owned,
            &stem_owned,
            &session_arc,
            api_id_val,
            &api_hash_owned,
            &phone_owned,
            &first_owned,
            &last_owned,
            &uname_owned,
            Some(&device_profile_val),
        )
    })
    .await
    .map_err(|e| AppError::internal(format!("会话落盘线程异常: {e}")))??;

    let now = now_str();
    let default_remark = if guard.is_qr {
        "扫码登录主号"
    } else {
        "手动登录主号"
    };
    Ok(AccountRecord {
        id: uuid::Uuid::new_v4().to_string(),
        session_path: session_path.to_string_lossy().to_string(),
        json_path: json_path.to_string_lossy().to_string(),
        phone: logged_phone,
        fingerprint: fp,
        name: user.full_name(),
        username: uname,
        status: "可用".into(),
        about: None,
        restriction_status: String::new(),
        restriction_checked_at: String::new(),
        restriction_note: String::new(),
        restriction_raw: String::new(),
        restriction_until: String::new(),
        connection: guard.connection.clone(),
        remark: {
            let clean: String = remark.trim().chars().take(100).collect();
            if clean.is_empty() {
                default_remark.into()
            } else {
                clean
            }
        },
        tags: vec!["主号".into()],
        is_master: true,
        created_at: now.clone(),
        updated_at: now,
    })
}

impl PhoneLoginManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn start_login(
        &self,
        raw_phone: &str,
        api_id: i32,
        api_hash: &str,
        proxy: Option<ProxyConfig>,
        connection: AccountConnection,
        owner: &str,
    ) -> AppResult<PhoneLoginStepResult> {
        let phone = normalize_phone(raw_phone)?;
        let trimmed_hash = api_hash.trim();
        if api_id <= 0
            || trimmed_hash.len() != 32
            || !trimmed_hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(AppError::bad_request("请填写有效的 API ID 和 API Hash"));
        }

        self.cleanup_expired().await;
        // 限制同时挂起的交互式登录会话上限，防止大量未完成连接泄漏 Socket 与内存
        if self.sessions.lock().await.len() >= 20 {
            return Err(AppError::bad_request(
                "当前进行中的手机号登录会话过多（上限 20 个），请先完成或取消已有登录窗口后再试",
            ));
        }

        let device_profile = pick_random_device_profile();
        let managed =
            ManagedClient::connect_fresh(api_id, trimmed_hash, proxy, Some(&device_profile))
                .await?;
        let token = tokio::time::timeout(
            Duration::from_secs(30),
            managed.client.request_login_code(&phone, trimmed_hash),
        )
        .await
        .map_err(|_| AppError::bad_request("请求验证码超时，请检查网络或代理设置"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;

        let login_id = uuid::Uuid::new_v4().to_string();
        let pending = Arc::new(Mutex::new(PendingLogin {
            managed,
            owner: owner.trim().to_string(),
            phone,
            api_id,
            api_hash: trimmed_hash.to_string(),
            device_profile,
            is_qr: false,
            login_token: Some(token),
            pending_password: None,
            awaiting_password: false,
            completed: false,
            connection,
            created_at: Instant::now(),
        }));
        {
            let mut map = self.sessions.lock().await;
            if map.len() >= 20 {
                let expired: Vec<String> = map
                    .iter()
                    .filter_map(|(k, v)| {
                        v.try_lock()
                            .ok()
                            .filter(|g| g.created_at.elapsed() > Duration::from_secs(600))
                            .map(|_| k.clone())
                    })
                    .collect();
                for k in expired {
                    map.remove(&k);
                }
            }
            if map.len() >= 20 {
                return Err(AppError::bad_request(
                    "当前进行中的手机号登录会话过多（上限 20 个），请先完成或取消已有登录窗口后再试",
                ));
            }
            map.insert(login_id.clone(), pending);
        }

        Ok(PhoneLoginStepResult {
            login_id,
            stage: "code_sent".into(),
            note: "验证码已请求，请查看 Telegram 应用内通知或短信。".into(),
            hint: None,
            account: None,
        })
    }

    /// 提交手机号登录的验证码或 2FA 两步验证密码（严格校验会话类型为手机号登录）。
    pub async fn submit_secret(
        &self,
        login_id: &str,
        secret: &str,
        masters_dir: &Path,
        remark: &str,
        actor: &str,
        is_admin: bool,
    ) -> AppResult<PhoneLoginStepResult> {
        self.submit_secret_inner(login_id, secret, masters_dir, remark, actor, is_admin, false)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn submit_secret_inner(
        &self,
        login_id: &str,
        secret: &str,
        masters_dir: &Path,
        remark: &str,
        actor: &str,
        is_admin: bool,
        expect_qr: bool,
    ) -> AppResult<PhoneLoginStepResult> {
        let entry = {
            let map = self.sessions.lock().await;
            map.get(login_id).cloned()
        }
        .ok_or_else(|| {
            AppError::bad_request(if expect_qr {
                "扫码登录会话不存在或已过期，请重新生成二维码"
            } else {
                "登录会话不存在或已过期，请重新请求验证码"
            })
        })?;

        let mut guard = entry.lock().await;
        ensure_pending_login_owner(&guard.owner, actor, is_admin)?;
        if expect_qr && !guard.is_qr {
            return Err(AppError::bad_request(
                "该会话属于手机号验证码登录流程，请勿调用二维码密码提交接口",
            ));
        }
        if !expect_qr && guard.is_qr {
            return Err(AppError::bad_request(
                "该会话属于二维码扫码登录流程，请通过扫码登录界面提交两步验证密码",
            ));
        }
        if guard.completed {
            return Err(AppError::bad_request("该登录会话已完成或已取消，请勿重复提交"));
        }
        if guard.created_at.elapsed() > Duration::from_secs(600) {
            guard.completed = true;
            drop(guard);
            self.sessions.lock().await.remove(login_id);
            return Err(AppError::bad_request(
                "登录会话已过期（超过 10 分钟），请重新开始登录",
            ));
        }

        if secret.len() > 256 {
            return Err(AppError::bad_request("输入的验证码或两步验证密码长度超出限制"));
        }
        let in_password_stage = guard.pending_password.is_some() || guard.awaiting_password;
        if guard.is_qr && !in_password_stage {
            return Err(AppError::bad_request(
                "请先使用手机 Telegram 完成扫码确认，再输入两步验证密码",
            ));
        }
        if in_password_stage {
            // Telegram 2FA 云密码允许首尾空格，不得 trim 篡改原始密码
            if secret.is_empty() {
                return Err(AppError::bad_request("请输入两步验证密码"));
            }
        } else if secret.trim().is_empty() {
            return Err(AppError::bad_request("请输入登录验证码"));
        }

        let user = if in_password_stage {
            let mut srp_attempt = 0u8;
            loop {
                let (pw, used_cached_pw) = match guard.pending_password.take() {
                    Some(cached) => (cached, true),
                    None => {
                        // 拉取最新一次性 SRP 参数（校验参数合法性，避免 grammers-client check_password 内部 unwrap/panic）
                        let pw_res = match tokio::time::timeout(
                            Duration::from_secs(20),
                            guard
                                .managed
                                .client
                                .invoke(&tl::functions::account::GetPassword {}),
                        )
                        .await
                        {
                            Ok(Ok(r)) => r,
                            Ok(Err(e)) => {
                                if !guard.managed.is_alive() || is_auth_invalid_error(&e) {
                                    guard.completed = true;
                                    drop(guard);
                                    self.sessions.lock().await.remove(login_id);
                                }
                                return Err(AppError::bad_request(safe_invocation_error(&e)));
                            }
                            Err(_) => {
                                return Err(AppError::bad_request("刷新两步验证参数超时，请重试"));
                            }
                        };
                        let tl::enums::account::Password::Password(pw) = pw_res;
                        (pw, false)
                    }
                };
                let (algo, srp_id, srp_b) = extract_validated_srp_challenge(pw)?;
                let pw_bytes = ZeroizeBytes::new(secret.as_bytes().to_vec());
                // 将 10 万次 PBKDF2 + 2048-bit 模幂 + 素数校验完整下放阻塞线程池，避免卡死 Tokio 工作线程及规避 panic
                let (m1, g_a) = tokio::task::spawn_blocking(move || -> AppResult<_> {
                    validate_srp_algo_params(&algo.p, algo.g, Some(&srp_b))?;
                    let mut a_rand = vec![0u8; 256];
                    rand::rng().fill(&mut a_rand[..]);
                    Ok(grammers_crypto::two_factor_auth::calculate_2fa(
                        &algo.salt1,
                        &algo.salt2,
                        &algo.p,
                        &algo.g,
                        srp_b,
                        a_rand,
                        pw_bytes.as_slice(),
                    ))
                })
                .await
                .map_err(|e| AppError::internal(format!("2FA SRP 校验计算线程异常: {e}")))??;

                let check_req = tl::functions::auth::CheckPassword {
                    password: tl::enums::InputCheckPasswordSrp::Srp(
                        tl::types::InputCheckPasswordSrp {
                            srp_id,
                            a: g_a.to_vec(),
                            m1: m1.to_vec(),
                        },
                    ),
                };
                match tokio::time::timeout(
                    Duration::from_secs(25),
                    guard.managed.client.invoke(&check_req),
                )
                .await
                {
                    Ok(Ok(auth)) => match extract_authorized_user(&guard.managed.client, auth).await
                    {
                        Ok(u) => break u,
                        Err(e) => {
                            // auth.CheckPassword 已经在 Telegram 远端成功完成，即使后续拉取资料超时也必须立刻回收登录槽位防止泄漏
                            guard.completed = true;
                            drop(guard);
                            self.sessions.lock().await.remove(login_id);
                            return Err(e);
                        }
                    },
                    Ok(Err(ref e))
                        if used_cached_pw
                            && srp_attempt == 0
                            && is_retryable_cached_srp_error(e) =>
                    {
                        // 扫码阶段预缓存的 SRP 挑战（srp_id）已过期：立刻现拉一次最新 GetPassword 并无感重试
                        srp_attempt += 1;
                        continue;
                    }
                    Ok(Err(InvocationError::Rpc(rpc))) if rpc.name == "PASSWORD_HASH_INVALID" => {
                        return Err(AppError::bad_request("两步验证密码不正确，请重新输入。"));
                    }
                    Ok(Err(e)) => {
                        let should_evict = !guard.managed.is_alive()
                            || is_auth_invalid_error(&e)
                            || matches!(
                                &e,
                                InvocationError::Rpc(rpc)
                                    if matches!(
                                        rpc.name.as_str(),
                                        "PHONE_CODE_EXPIRED"
                                            | "CODE_HASH_EXPIRED"
                                            | "PHONE_CODE_HASH_EMPTY"
                                            | "AUTH_RESTART"
                                    )
                            );
                        if should_evict {
                            guard.completed = true;
                            drop(guard);
                            self.sessions.lock().await.remove(login_id);
                        }
                        return Err(AppError::bad_request(safe_invocation_error(&e)));
                    }
                    Err(_) => {
                        return Err(AppError::bad_request(
                            "验证两步验证密码超时，可直接重试提交",
                        ));
                    }
                }
            }
        } else if let Some(ref code_tok) = guard.login_token {
            let trimmed_code = secret.trim();
            match tokio::time::timeout(
                Duration::from_secs(25),
                guard.managed.client.sign_in(code_tok, trimmed_code),
            )
            .await
            {
                Ok(Ok(u)) => u,
                Ok(Err(SignInError::PasswordRequired(pw_tok))) => {
                    let hint = pw_tok.hint().map(|s| s.to_string());
                    // 验证码阶段已完成，立即清空 login_token；提交密码时现拉并校验最新 SRP 参数，防止旧 token 过期或 panic
                    guard.login_token = None;
                    guard.pending_password = None;
                    guard.awaiting_password = true;
                    return Ok(PhoneLoginStepResult {
                        login_id: login_id.to_string(),
                        stage: "password_required".into(),
                        note: "此账号开启了两步验证，请输入密码。".into(),
                        hint,
                        account: None,
                    });
                }
                Ok(Err(SignInError::InvalidCode)) => {
                    return Err(AppError::bad_request("验证码不正确，请重新输入。"));
                }
                Ok(Err(SignInError::SignUpRequired)) => {
                    guard.completed = true;
                    drop(guard);
                    self.sessions.lock().await.remove(login_id);
                    return Err(AppError::bad_request(
                        "该手机号未注册；此入口只支持登录已有账号。",
                    ));
                }
                Ok(Err(SignInError::Other(e))) => {
                    let should_evict = !guard.managed.is_alive()
                        || is_auth_invalid_error(&e)
                        || matches!(
                            &e,
                            InvocationError::Rpc(rpc)
                                if matches!(
                                    rpc.name.as_str(),
                                    "PHONE_CODE_EXPIRED"
                                        | "CODE_HASH_EXPIRED"
                                        | "PHONE_CODE_HASH_EMPTY"
                                        | "AUTH_RESTART"
                                )
                        );
                    if should_evict {
                        guard.completed = true;
                        drop(guard);
                        self.sessions.lock().await.remove(login_id);
                    }
                    return Err(AppError::bad_request(safe_invocation_error(&e)));
                }
                Ok(Err(_)) => {
                    return Err(AppError::bad_request("验证码登录未通过，请确认验证码后重试"));
                }
                Err(_) => return Err(AppError::bad_request("验证登录验证码超时")),
            }
        } else {
            return Err(AppError::bad_request("登录状态已失效，请重新开始"));
        };

        let finalize_res = finalize_logged_in_user(&guard, &user, masters_dir, remark).await;

        // 远端授权已经完成，无论本地会话落盘是否发生 I/O 异常都必须回收登录槽位并标记完成，防止泄漏活跃会话
        guard.completed = true;
        drop(guard);
        self.sessions.lock().await.remove(login_id);

        let acc = finalize_res?;

        Ok(PhoneLoginStepResult {
            login_id: login_id.to_string(),
            stage: "completed".into(),
            note: "登录成功，已保存并加入账号管理".into(),
            hint: None,
            account: Some(acc),
        })
    }

    /// 发起原生 Telegram 二维码扫码登录（调用 `auth.exportLoginToken`，返回 `tg://login?token=...`）。
    pub async fn start_qr_login(
        &self,
        api_id: i32,
        api_hash: &str,
        proxy: Option<ProxyConfig>,
        connection: AccountConnection,
        owner: &str,
    ) -> AppResult<QrLoginStepResult> {
        let trimmed_hash = api_hash.trim();
        if api_id <= 0
            || trimmed_hash.len() != 32
            || !trimmed_hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(AppError::bad_request("请填写有效的 API ID 和 API Hash"));
        }

        self.cleanup_expired().await;
        if self.sessions.lock().await.len() >= 20 {
            return Err(AppError::bad_request(
                "当前进行中的在线登录会话过多（上限 20 个），请先完成或取消已有登录窗口后再试",
            ));
        }

        let device_profile = pick_random_device_profile();
        let managed =
            ManagedClient::connect_fresh(api_id, trimmed_hash, proxy, Some(&device_profile))
                .await?;

        let export_req = tl::functions::auth::ExportLoginToken {
            api_id,
            api_hash: trimmed_hash.to_string(),
            except_ids: Vec::new(),
        };

        let mut token_res = tokio::time::timeout(
            Duration::from_secs(30),
            managed.client.invoke(&export_req),
        )
        .await
        .map_err(|_| AppError::bad_request("获取登录二维码超时，请检查网络或代理设置"))?;

        // 若当前默认 DC 要求迁移（303），立即切换 home DC 并重试一次
        if let Err(InvocationError::Rpc(ref err)) = token_res {
            if err.code == 303 {
                if let Some(new_dc) = err.value.map(|v| v as i32).filter(|d| (1..=5).contains(d)) {
                    managed
                        .session
                        .set_home_dc_id(new_dc)
                        .await
                        .map_err(|e| AppError::internal(format!("切换 DC 失败: {e}")))?;
                    token_res = tokio::time::timeout(
                        Duration::from_secs(25),
                        managed.client.invoke(&export_req),
                    )
                    .await
                    .map_err(|_| AppError::bad_request("迁移 DC 后获取二维码超时"))?;
                }
            }
        }

        let exported = token_res.map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
        let (qr_url, expires_at) = match exported {
            tl::enums::auth::LoginToken::Token(tok) => {
                (format_qr_login_url(&tok.token), tok.expires)
            }
            tl::enums::auth::LoginToken::MigrateTo(m) => {
                if !(1..=5).contains(&m.dc_id) {
                    return Err(AppError::bad_request(format!(
                        "Telegram 返回了无效的目标 DC 编号（{}）",
                        m.dc_id
                    )));
                }
                managed
                    .session
                    .set_home_dc_id(m.dc_id)
                    .await
                    .map_err(|e| AppError::internal(format!("切换 DC 失败: {e}")))?;
                match tokio::time::timeout(
                    Duration::from_secs(25),
                    managed.client.invoke(&export_req),
                )
                .await
                .map_err(|_| AppError::bad_request("迁移数据中心后获取二维码超时"))?
                .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?
                {
                    tl::enums::auth::LoginToken::Token(tok) => {
                        (format_qr_login_url(&tok.token), tok.expires)
                    }
                    _ => {
                        return Err(AppError::bad_request(
                            "Telegram 返回了异常的二维码令牌状态，请重试。",
                        ));
                    }
                }
            }
            tl::enums::auth::LoginToken::Success(_) => {
                return Err(AppError::bad_request("新会话状态异常，请重新获取二维码。"));
            }
        };

        let login_id = uuid::Uuid::new_v4().to_string();
        let pending = Arc::new(Mutex::new(PendingLogin {
            managed,
            owner: owner.trim().to_string(),
            phone: String::new(),
            api_id,
            api_hash: trimmed_hash.to_string(),
            device_profile,
            is_qr: true,
            login_token: None,
            pending_password: None,
            awaiting_password: false,
            completed: false,
            connection,
            created_at: Instant::now(),
        }));
        {
            let mut map = self.sessions.lock().await;
            if map.len() >= 20 {
                let expired: Vec<String> = map
                    .iter()
                    .filter_map(|(k, v)| {
                        v.try_lock()
                            .ok()
                            .filter(|g| g.created_at.elapsed() > Duration::from_secs(600))
                            .map(|_| k.clone())
                    })
                    .collect();
                for k in expired {
                    map.remove(&k);
                }
            }
            if map.len() >= 20 {
                return Err(AppError::bad_request(
                    "当前进行中的在线登录会话过多（上限 20 个），请先完成或取消已有登录窗口后再试",
                ));
            }
            map.insert(login_id.clone(), pending);
        }

        Ok(QrLoginStepResult {
            login_id,
            stage: "waiting".into(),
            qr_url: Some(qr_url),
            expires_at: Some(expires_at),
            note: "请使用手机端 Telegram（设置 → 设备 → 连接桌面设备）扫描二维码".into(),
            hint: None,
            account: None,
        })
    }

    /// 轮询二维码扫码状态：自动处理 30 秒令牌刷新、跨 DC 迁移（`auth.importLoginToken`）与 2FA 密码承接。
    pub async fn poll_qr_login(
        &self,
        login_id: &str,
        masters_dir: &Path,
        remark: &str,
        actor: &str,
        is_admin: bool,
    ) -> AppResult<QrLoginStepResult> {
        let entry = {
            let map = self.sessions.lock().await;
            map.get(login_id).cloned()
        }
        .ok_or_else(|| AppError::bad_request("扫码登录会话不存在或已过期，请重新生成二维码"))?;

        let mut guard = entry.lock().await;
        ensure_pending_login_owner(&guard.owner, actor, is_admin)?;
        if !guard.is_qr {
            return Err(AppError::bad_request(
                "该会话属于手机号验证码登录流程，请勿调用二维码轮询接口",
            ));
        }
        if guard.completed {
            return Err(AppError::bad_request("该登录会话已完成或已取消，请勿重复提交"));
        }
        if guard.created_at.elapsed() > Duration::from_secs(600) {
            guard.completed = true;
            drop(guard);
            self.sessions.lock().await.remove(login_id);
            return Err(AppError::bad_request(
                "扫码登录会话已过期（超过 10 分钟），请重新生成二维码",
            ));
        }
        if guard.pending_password.is_some() || guard.awaiting_password {
            return Ok(QrLoginStepResult {
                login_id: login_id.to_string(),
                stage: "password_required".into(),
                qr_url: None,
                expires_at: None,
                note: "扫码已确认，该账号开启了两步验证（2FA），请输入云密码完成登录。".into(),
                hint: guard
                    .pending_password
                    .as_ref()
                    .and_then(|p| p.hint.clone())
                    .filter(|s| !s.is_empty()),
                account: None,
            });
        }

        let export_req = tl::functions::auth::ExportLoginToken {
            api_id: guard.api_id,
            api_hash: guard.api_hash.clone(),
            except_ids: Vec::new(),
        };

        let poll_res = tokio::time::timeout(
            Duration::from_secs(20),
            guard.managed.client.invoke(&export_req),
        )
        .await
        .map_err(|_| AppError::bad_request("轮询扫码状态超时，请检查网络或代理"))?;

        let outcome = match poll_res {
            Ok(tl::enums::auth::LoginToken::MigrateTo(m)) => {
                if !(1..=5).contains(&m.dc_id) {
                    return Err(AppError::bad_request(format!(
                        "Telegram 返回了无效的目标 DC 编号（{}）",
                        m.dc_id
                    )));
                }
                // 手机端扫码账号位于其他 DC：先切换 home_dc_id，再向目标 DC 提交 importLoginToken
                guard
                    .managed
                    .session
                    .set_home_dc_id(m.dc_id)
                    .await
                    .map_err(|e| AppError::internal(format!("迁移目标 DC {} 失败: {e}", m.dc_id)))?;
                let import_req = tl::functions::auth::ImportLoginToken { token: m.token };
                tokio::time::timeout(
                    Duration::from_secs(25),
                    guard.managed.client.invoke(&import_req),
                )
                .await
                .map_err(|_| AppError::bad_request("跨数据中心确认扫码登录超时"))?
            }
            other => other,
        };

        match outcome {
            Ok(tl::enums::auth::LoginToken::Token(tok)) => Ok(QrLoginStepResult {
                login_id: login_id.to_string(),
                stage: "waiting".into(),
                qr_url: Some(format_qr_login_url(&tok.token)),
                expires_at: Some(tok.expires),
                note: "等待手机端 Telegram 扫码确认（二维码每 30 秒自动刷新）".into(),
                hint: None,
                account: None,
            }),
            Ok(tl::enums::auth::LoginToken::MigrateTo(_)) => Ok(QrLoginStepResult {
                login_id: login_id.to_string(),
                stage: "waiting".into(),
                qr_url: None,
                expires_at: None,
                note: "正在切换 Telegram 数据中心，请稍候…".into(),
                hint: None,
                account: None,
            }),
            Ok(tl::enums::auth::LoginToken::Success(succ)) => {
                // 直接从 succ.authorization 提取已授权 User（仅 User::Empty 时回退 get_me），防止多余 get_me 超时卡死已授权会话
                let user_res =
                    extract_authorized_user(&guard.managed.client, succ.authorization).await;
                let finalize_res = match user_res {
                    Ok(user) => finalize_logged_in_user(&guard, &user, masters_dir, remark).await,
                    Err(e) => Err(e),
                };
                // 扫码已成功授权，无论资料读取或本地落盘是否失败均立即释放登录槽位
                guard.completed = true;
                drop(guard);
                self.sessions.lock().await.remove(login_id);
                let acc = finalize_res?;
                Ok(QrLoginStepResult {
                    login_id: login_id.to_string(),
                    stage: "completed".into(),
                    qr_url: None,
                    expires_at: None,
                    note: "扫码登录成功，已自动转换为标准协议号并加入账号管理".into(),
                    hint: None,
                    account: Some(acc),
                })
            }
            Err(InvocationError::Rpc(rpc)) if rpc.name == "SESSION_PASSWORD_NEEDED" => {
                // 手机端已完成扫码确认，先拉取并校验 SRP 参数；仅当参数有效或遇到瞬时网络超时时锁入 2FA 密码阶段，
                // 若账号 2FA 已被关闭或算法不支持则立即回滚/清理，防止会话永久卡死在 password_required 状态。
                let mut hint: Option<String> = None;
                match tokio::time::timeout(
                    Duration::from_secs(20),
                    guard
                        .managed
                        .client
                        .invoke(&tl::functions::account::GetPassword {}),
                )
                .await
                {
                    Ok(Ok(tl::enums::account::Password::Password(pw))) => {
                        if let Err(err) = extract_validated_srp_challenge(pw.clone()) {
                            guard.awaiting_password = false;
                            guard.pending_password = None;
                            return Err(err);
                        }
                        guard.awaiting_password = true;
                        hint = pw.hint.clone().filter(|s| !s.is_empty());
                        guard.pending_password = Some(pw);
                    }
                    Ok(Err(e)) => {
                        if !guard.managed.is_alive() || is_auth_invalid_error(&e) {
                            guard.completed = true;
                            drop(guard);
                            self.sessions.lock().await.remove(login_id);
                            return Err(AppError::bad_request(safe_invocation_error(&e)));
                        }
                        // 临时限流/网络波动：保留 awaiting_password = true，交由提交密码阶段重新拉取 SRP 参数
                        guard.awaiting_password = true;
                    }
                    Err(_) => {
                        // GetPassword 超时：保留 awaiting_password = true，无 hint 提示下直接进入密码输入框
                        guard.awaiting_password = true;
                    }
                }
                Ok(QrLoginStepResult {
                    login_id: login_id.to_string(),
                    stage: "password_required".into(),
                    qr_url: None,
                    expires_at: None,
                    note: "扫码已确认，此账号开启了两步验证（2FA），请输入密码。".into(),
                    hint,
                    account: None,
                })
            }
            Err(InvocationError::Rpc(rpc)) if rpc.code == 303 => {
                if let Some(new_dc) = rpc.value.map(|v| v as i32).filter(|d| (1..=5).contains(d)) {
                    let _ = guard.managed.session.set_home_dc_id(new_dc).await;
                }
                Ok(QrLoginStepResult {
                    login_id: login_id.to_string(),
                    stage: "waiting".into(),
                    qr_url: None,
                    expires_at: None,
                    note: "正在重定向至账号所属数据中心…".into(),
                    hint: None,
                    account: None,
                })
            }
            Err(e) => {
                let should_evict = !guard.managed.is_alive()
                    || is_auth_invalid_error(&e)
                    || matches!(
                        &e,
                        InvocationError::Rpc(rpc)
                            if matches!(
                                rpc.name.as_str(),
                                "AUTH_RESTART" | "AUTH_TOKEN_EXPIRED" | "AUTH_TOKEN_INVALID"
                            )
                    );
                if should_evict {
                    guard.completed = true;
                    drop(guard);
                    self.sessions.lock().await.remove(login_id);
                }
                Err(AppError::bad_request(safe_invocation_error(&e)))
            }
        }
    }

    /// 扫码确认后提交 2FA 两步验证云密码，复用 `submit_secret_inner` 的安全 SRP 校验与落盘链路。
    pub async fn submit_qr_password(
        &self,
        login_id: &str,
        password: &str,
        masters_dir: &Path,
        remark: &str,
        actor: &str,
        is_admin: bool,
    ) -> AppResult<QrLoginStepResult> {
        let step = self
            .submit_secret_inner(login_id, password, masters_dir, remark, actor, is_admin, true)
            .await?;
        Ok(QrLoginStepResult {
            login_id: step.login_id,
            stage: step.stage,
            qr_url: None,
            expires_at: None,
            note: step.note,
            hint: step.hint,
            account: step.account,
        })
    }

    pub async fn cancel(&self, login_id: &str, actor: &str, is_admin: bool) -> AppResult<()> {
        let entry = {
            let map = self.sessions.lock().await;
            map.get(login_id).cloned()
        };
        if let Some(entry) = entry {
            let mut guard = entry.lock().await;
            ensure_pending_login_owner(&guard.owner, actor, is_admin)?;
            guard.completed = true;
            drop(guard);
            self.sessions.lock().await.remove(login_id);
        }
        Ok(())
    }

    /// 优雅停机时清空全部挂起的交互式登录连接，避免残留 MTProto Socket。
    pub async fn clear_all(&self) {
        self.sessions.lock().await.clear();
    }

    pub async fn cleanup_expired(&self) {
        let mut map = self.sessions.lock().await;
        let mut expired = Vec::new();
        for (k, v) in map.iter() {
            if let Ok(g) = v.try_lock() {
                if g.created_at.elapsed() > Duration::from_secs(600) {
                    expired.push(k.clone());
                }
            }
        }
        for k in expired {
            map.remove(&k);
        }
    }
}

pub fn normalize_phone(raw: &str) -> AppResult<String> {
    static PHONE_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let cleaned: String = raw
        .chars()
        .filter(|c| {
            !matches!(
                c,
                ' ' | '\t'
                    | '\n'
                    | '\r'
                    | '('
                    | ')'
                    | '-'
                    | '\u{feff}'
                    | '\u{200b}'
                    | '\u{200c}'
                    | '\u{200d}'
                    | '\u{2060}'
            )
        })
        .map(|c| if c == '\u{ff0b}' { '+' } else { c })
        .collect();
    let re = PHONE_RE
        .get_or_init(|| Regex::new(r"^\+[1-9][0-9]{6,14}$").expect("valid phone regex"));
    if !re.is_match(&cleaned) {
        return Err(AppError::bad_request(
            "手机号需包含国家区号，例如 +8613800000000",
        ));
    }
    Ok(cleaned)
}

// ---------- Active Devices & 2FA Password Management ----------

fn format_ts_local(ts: i32) -> String {
    DateTime::from_timestamp(ts as i64, 0)
        .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// 活跃设备与不活跃会话自动下线周期快照（`account.getAuthorizations`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ActiveDevicesSnapshot {
    pub authorization_ttl_days: i32,
    pub devices: Vec<ActiveDeviceInfo>,
}

/// 第三方网站 Telegram Login Widget 授权会话详情（`account.getWebAuthorizations`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct WebAuthorizationInfo {
    pub hash: String,
    pub bot_id: i64,
    pub bot_name: String,
    pub bot_username: String,
    pub domain: String,
    pub browser: String,
    pub platform: String,
    pub ip: String,
    pub region: String,
    pub date_created: String,
    pub date_active: String,
}

/// 校验不活跃会话自动下线天数（Telegram `account.setAuthorizationTTL` 官方允许范围：7–365 天）。
pub fn validate_authorization_ttl_days(days: i32) -> AppResult<i32> {
    if !(7..=365).contains(&days) {
        return Err(AppError::bad_request(
            "不活跃会话自动下线周期需在 7–365 天之间（推荐 7 / 30 / 90 / 180 / 365 天）",
        ));
    }
    Ok(days)
}

/// 纯函数解析 `account.WebAuthorizations` TL 结构体，并从 `users` 映射关联 Bot 名称与 `@username`。
pub fn parse_web_authorizations_from_tl(
    res: tl::enums::account::WebAuthorizations,
) -> Vec<WebAuthorizationInfo> {
    let tl::enums::account::WebAuthorizations::Authorizations(wa) = res;
    let mut bot_meta: std::collections::HashMap<i64, (String, String)> =
        std::collections::HashMap::new();
    for u in wa.users {
        if let tl::enums::User::User(user) = u {
            let name = format!(
                "{} {}",
                user.first_name.as_deref().unwrap_or(""),
                user.last_name.as_deref().unwrap_or("")
            )
            .trim()
            .to_string();
            let uname = user.username.unwrap_or_default();
            bot_meta.insert(user.id, (name, uname));
        }
    }
    wa.authorizations
        .into_iter()
        .map(|a| {
            let tl::enums::WebAuthorization::Authorization(w) = a;
            let (bot_name, bot_username) = bot_meta
                .get(&w.bot_id)
                .cloned()
                .unwrap_or_else(|| (format!("Bot #{}", w.bot_id), String::new()));
            WebAuthorizationInfo {
                hash: w.hash.to_string(),
                bot_id: w.bot_id,
                bot_name,
                bot_username,
                domain: w.domain,
                browser: w.browser,
                platform: w.platform,
                ip: w.ip,
                region: w.region,
                date_created: format_ts_local(w.date_created),
                date_active: format_ts_local(w.date_active),
            }
        })
        .collect()
}

pub async fn list_active_devices(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
) -> AppResult<ActiveDevicesSnapshot> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let res = match tokio::time::timeout(
        Duration::from_secs(20),
        lease.client().invoke(&tl::functions::account::GetAuthorizations {}),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        Err(_) => return Err(AppError::bad_request("读取登录设备超时")),
    };

    let tl::enums::account::Authorizations::Authorizations(auths) = res;
    let ttl_days = auths.authorization_ttl_days;
    let out = auths
        .authorizations
        .into_iter()
        .map(|a| {
            let tl::enums::Authorization::Authorization(d) = a;
            ActiveDeviceInfo {
                hash: d.hash.to_string(),
                current: d.current,
                official_app: d.official_app,
                device_model: d.device_model,
                platform: d.platform,
                system_version: d.system_version,
                app_name: d.app_name,
                app_version: d.app_version,
                ip: d.ip,
                country: d.country,
                region: d.region,
                date_created: format_ts_local(d.date_created),
                date_active: format_ts_local(d.date_active),
            }
        })
        .collect();
    Ok(ActiveDevicesSnapshot {
        authorization_ttl_days: ttl_days,
        devices: out,
    })
}

/// 修改当前账号不活跃会话自动下线周期（`account.setAuthorizationTTL`，7–365 天）。
pub async fn set_account_authorization_ttl(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    ttl_days: i32,
) -> AppResult<i32> {
    let valid_days = validate_authorization_ttl_days(ttl_days)?;
    let lease = history_pool.acquire_task_session(account, settings).await?;
    match tokio::time::timeout(
        Duration::from_secs(20),
        lease
            .client()
            .invoke(&tl::functions::account::SetAuthorizationTtl {
                authorization_ttl_days: valid_days,
            }),
    )
    .await
    {
        Ok(Ok(_)) => Ok(valid_days),
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            Err(AppError::bad_request(safe_invocation_error(&e)))
        }
        Err(_) => Err(AppError::bad_request("更新不活跃会话自动下线周期超时")),
    }
}

/// 读取当前账号已通过 Telegram Login Widget 授权登录的全部第三方网站列表（`account.getWebAuthorizations`）。
pub async fn list_account_web_authorizations(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
) -> AppResult<Vec<WebAuthorizationInfo>> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let res = match tokio::time::timeout(
        Duration::from_secs(20),
        lease
            .client()
            .invoke(&tl::functions::account::GetWebAuthorizations {}),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        Err(_) => return Err(AppError::bad_request("读取第三方网站授权会话超时")),
    };
    Ok(parse_web_authorizations_from_tl(res))
}

/// 断开单个或全部第三方网站 Telegram Login 授权会话（`account.resetWebAuthorization` / `resetWebAuthorizations`）。
pub async fn kick_account_web_authorizations(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    hash_str: Option<&str>,
) -> AppResult<()> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    if let Some(raw) = hash_str.map(str::trim).filter(|s| !s.is_empty()) {
        let hash: i64 = raw
            .parse()
            .map_err(|_| AppError::bad_request("无效的网站授权 Hash"))?;
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease
                .client()
                .invoke(&tl::functions::account::ResetWebAuthorization { hash }),
        )
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                Err(AppError::bad_request(safe_invocation_error(&e)))
            }
            Err(_) => Err(AppError::bad_request("断开第三方网站授权超时")),
        }
    } else {
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease
                .client()
                .invoke(&tl::functions::account::ResetWebAuthorizations {}),
        )
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                Err(AppError::bad_request(safe_invocation_error(&e)))
            }
            Err(_) => Err(AppError::bad_request("批量断开第三方网站授权超时")),
        }
    }
}

/// Terminate either one specific device (`Some(hash_str)`) or ALL other devices (`None`).
pub async fn kick_account_devices(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    hash_str: Option<&str>,
) -> AppResult<()> {
    let lease = history_pool.acquire_task_session(account, settings).await?;

    if let Some(raw) = hash_str.map(str::trim).filter(|s| !s.is_empty()) {
        let hash: i64 = raw
            .parse()
            .map_err(|_| AppError::bad_request("无效的设备 Hash"))?;
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease
                .client()
                .invoke(&tl::functions::account::ResetAuthorization { hash }),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(safe_invocation_error(&e)));
            }
            Err(_) => return Err(AppError::bad_request("踢出设备超时")),
        }
    } else {
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease
                .client()
                .invoke(&tl::functions::auth::ResetAuthorizations {}),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(safe_invocation_error(&e)));
            }
            Err(_) => return Err(AppError::bad_request("踢出全部其他设备超时")),
        }
    }
    Ok(())
}

pub async fn get_twofa_status(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
) -> AppResult<TwoFaStatus> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let res = match tokio::time::timeout(
        Duration::from_secs(20),
        lease.client().invoke(&tl::functions::account::GetPassword {}),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        Err(_) => return Err(AppError::bad_request("读取两步验证状态超时")),
    };

    let tl::enums::account::Password::Password(pw) = res;
    Ok(parse_twofa_status_from_tl(&pw))
}

/// 纯函数：从 Telegram `account.Password` 结构提取完整的 2FA 状态、找回/登录邮箱及 7 天强制重置高危倒计时。
pub fn parse_twofa_status_from_tl(pw: &tl::types::account::Password) -> TwoFaStatus {
    let pending_reset_date = pw.pending_reset_date.filter(|&ts| ts > 0);
    let pending_reset_at = pending_reset_date
        .and_then(|ts| chrono::DateTime::<chrono::Utc>::from_timestamp(ts as i64, 0))
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default();
    TwoFaStatus {
        has_password: pw.has_password,
        has_recovery: pw.has_recovery,
        hint: pw.hint.clone().unwrap_or_default(),
        email_unconfirmed_pattern: pw.email_unconfirmed_pattern.clone().unwrap_or_default(),
        pending_reset_date,
        pending_reset_at,
        login_email_pattern: pw.login_email_pattern.clone().unwrap_or_default(),
        has_secure_values: pw.has_secure_values,
    }
}

/// 一键中止/拒绝正在进行的 Telegram 7 天强制重置 2FA 倒计时（`account.declinePasswordReset`，防止号商或黑产强拆回收）。
pub async fn decline_password_reset(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
) -> AppResult<()> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    match tokio::time::timeout(
        Duration::from_secs(20),
        lease
            .client()
            .invoke(&tl::functions::account::DeclinePasswordReset {}),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            Err(AppError::bad_request(safe_invocation_error(&e)))
        }
        Err(_) => Err(AppError::bad_request("中止 2FA 密码重置请求超时")),
    }
}

/// 一键清空指定 Telegram 账号云端所有对话中残留的未发送草稿（`messages.clearAllDrafts`）。
pub async fn clear_account_all_drafts(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
) -> AppResult<()> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    match tokio::time::timeout(
        Duration::from_secs(20),
        lease
            .client()
            .invoke(&tl::functions::messages::ClearAllDrafts {}),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            Err(AppError::bad_request(safe_invocation_error(&e)))
        }
        Err(_) => Err(AppError::bad_request("清空云端草稿超时")),
    }
}

/// RAII 敏感字节缓冲：离开作用域时通过 `write_volatile` + 内存屏障强制覆写清零（防 2FA 明文密码与 SRP 中间密钥残留内存）。
pub(crate) struct ZeroizeBytes(pub(crate) Vec<u8>);

impl ZeroizeBytes {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

pub(crate) fn zeroize_slice(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` 是有效可写引用，volatile 写确保编译器不会优化掉敏感密钥清零
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

impl Drop for ZeroizeBytes {
    fn drop(&mut self) {
        zeroize_slice(&mut self.0);
    }
}

fn srp_sh(data: &[u8], salt: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(salt);
    h.update(data);
    h.update(salt);
    h.finalize().into()
}

fn srp_ph2(password: &[u8], salt1: &[u8], salt2: &[u8]) -> [u8; 32] {
    let mut inner = srp_sh(password, salt1);
    let mut ph1 = srp_sh(&inner, salt2);
    zeroize_slice(&mut inner);
    let mut dk = [0u8; 64];
    let _ = pbkdf2::pbkdf2::<Hmac<Sha512>>(&ph1, salt1, 100_000, &mut dk);
    zeroize_slice(&mut ph1);
    let out = srp_sh(&dk, salt2);
    zeroize_slice(&mut dk);
    out
}

fn pad_be_256(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() >= 256 {
        return bytes[bytes.len() - 256..].to_vec();
    }
    let mut out = vec![0u8; 256 - bytes.len()];
    out.extend_from_slice(bytes);
    out
}

/// Set, change, or clear (when `new_password` is empty) Telegram 2FA cloud password via official SRP.
pub async fn update_twofa_password(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    current_password: &str,
    new_password: &str,
    hint: &str,
) -> AppResult<()> {
    if current_password.len() > 256 || new_password.len() > 256 {
        return Err(AppError::bad_request("两步验证密码长度不能超过 256 字节"));
    }
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let res = match tokio::time::timeout(
        Duration::from_secs(20),
        lease.client().invoke(&tl::functions::account::GetPassword {}),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        Err(_) => return Err(AppError::bad_request("读取两步验证参数超时")),
    };

    let tl::enums::account::Password::Password(pw) = res;

    // 若当前未开启两步验证且新密码为空，属于幂等清除操作，直接返回成功避免发送无效的空算法请求
    if !pw.has_password && new_password.is_empty() {
        return Ok(());
    }

    // 1. Build current password check proof (在阻塞线程池中执行 100,000 轮 PBKDF2 与 2048 位大数模幂)
    let check_pw = if pw.has_password {
        if current_password.is_empty() {
            return Err(AppError::bad_request("该账号已开启两步验证，请先输入当前密码"));
        }
        let Some(tl::enums::PasswordKdfAlgo::Sha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow(
            cur_algo,
        )) = pw.current_algo
        else {
            return Err(AppError::bad_request("不支持当前账号的密码算法"));
        };
        let srp_id = pw
            .srp_id
            .ok_or_else(|| AppError::bad_request("缺少 SRP 会话 ID"))?;
        let srp_b = pw
            .srp_b
            .ok_or_else(|| AppError::bad_request("缺少 SRP 参数 B"))?;
        let cur_pw_bytes = ZeroizeBytes::new(current_password.as_bytes().to_vec());
        let (m1, g_a) = tokio::task::spawn_blocking(move || -> AppResult<_> {
            validate_srp_algo_params(&cur_algo.p, cur_algo.g, Some(&srp_b))?;
            let mut a_rand = vec![0u8; 256];
            rand::rng().fill(&mut a_rand[..]);
            Ok(grammers_crypto::two_factor_auth::calculate_2fa(
                &cur_algo.salt1,
                &cur_algo.salt2,
                &cur_algo.p,
                &cur_algo.g,
                srp_b,
                a_rand,
                cur_pw_bytes.as_slice(),
            ))
        })
        .await
        .map_err(|e| AppError::internal(format!("2FA SRP 校验计算线程异常: {e}")))??;
        tl::enums::InputCheckPasswordSrp::Srp(tl::types::InputCheckPasswordSrp {
            srp_id,
            a: g_a.to_vec(),
            m1: m1.to_vec(),
        })
    } else {
        tl::enums::InputCheckPasswordSrp::InputCheckPasswordEmpty
    };

    // 2. Build new password settings (empty new_password clears 2FA; 同样在阻塞线程池执行 PBKDF2 + modpow)
    let new_settings = if new_password.is_empty() {
        tl::enums::account::PasswordInputSettings::Settings(
            tl::types::account::PasswordInputSettings {
                new_algo: Some(tl::enums::PasswordKdfAlgo::Unknown),
                new_password_hash: Some(Vec::new()),
                hint: Some(String::new()),
                email: None,
                new_secure_settings: None,
            },
        )
    } else {
        let tl::enums::PasswordKdfAlgo::Sha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow(
            mut new_algo,
        ) = pw.new_algo
        else {
            return Err(AppError::bad_request("Telegram 返回了未知的新密码算法"));
        };
        let new_pw_bytes = ZeroizeBytes::new(new_password.as_bytes().to_vec());
        let (updated_algo, new_hash) = tokio::task::spawn_blocking(move || -> AppResult<_> {
            validate_srp_algo_params(&new_algo.p, new_algo.g, None)?;
            let big_p = BigUint::from_bytes_be(&new_algo.p);
            let mut extra_salt = [0u8; 32];
            rand::rng().fill(&mut extra_salt);
            new_algo.salt1.extend_from_slice(&extra_salt);

            let mut x = srp_ph2(new_pw_bytes.as_slice(), &new_algo.salt1, &new_algo.salt2);
            let big_g = BigUint::from(new_algo.g as u32);
            let big_x = BigUint::from_bytes_be(&x);
            zeroize_slice(&mut x);
            let big_v = big_g.modpow(&big_x, &big_p);
            let hash = pad_be_256(&big_v.to_bytes_be());
            Ok((new_algo, hash))
        })
        .await
        .map_err(|e| AppError::internal(format!("2FA 新密码派生线程异常: {e}")))??;

        tl::enums::account::PasswordInputSettings::Settings(
            tl::types::account::PasswordInputSettings {
                new_algo: Some(
                    tl::enums::PasswordKdfAlgo::Sha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow(
                        updated_algo,
                    ),
                ),
                new_password_hash: Some(new_hash),
                hint: Some(
                    hint.trim()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(64)
                        .collect::<String>()
                        .trim()
                        .to_string(),
                ),
                email: None,
                new_secure_settings: None,
            },
        )
    };

    match tokio::time::timeout(
        Duration::from_secs(20),
        lease
            .client()
            .invoke(&tl::functions::account::UpdatePasswordSettings {
                password: check_pw,
                new_settings,
            }),
    )
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        Err(_) => return Err(AppError::bad_request("更新两步验证密码超时")),
    }

    Ok(())
}

/// 批量/单号设置 Telegram 账号隐私保护、防离线自毁周期与敏感内容解锁。
#[allow(clippy::too_many_arguments)]
pub async fn apply_account_privacy(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    hide_phone: bool,
    restrict_group_invite: bool,
    hide_last_seen: bool,
    hide_forwards: bool,
    archive_stranger_dms: bool,
    hide_read_marks: bool,
    default_ttl_days: Option<i32>,
    account_ttl_days: Option<i32>,
    enable_sensitive_content: bool,
    disable_contact_signup_notify: bool,
) -> AppResult<Vec<String>> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let mut applied = Vec::new();

    if hide_phone {
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease.client().invoke(&tl::functions::account::SetPrivacy {
                key: tl::enums::InputPrivacyKey::PhoneNumber,
                rules: vec![tl::enums::InputPrivacyRule::InputPrivacyValueDisallowAll],
            }),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "隐藏手机号失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置隐藏手机号超时")),
        }

        match tokio::time::timeout(
            Duration::from_secs(15),
            lease.client().invoke(&tl::functions::account::SetPrivacy {
                key: tl::enums::InputPrivacyKey::AddedByPhone,
                rules: vec![tl::enums::InputPrivacyRule::InputPrivacyValueAllowContacts],
            }),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                    return Err(AppError::bad_request(format!(
                        "设置手机号查找权限失败: {}",
                        safe_invocation_error(&e)
                    )));
                }
            }
            Err(_) => {}
        }
        applied.push("隐藏手机号".to_string());
    }

    if restrict_group_invite {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease.client().invoke(&tl::functions::account::SetPrivacy {
                key: tl::enums::InputPrivacyKey::ChatInvite,
                rules: vec![tl::enums::InputPrivacyRule::InputPrivacyValueAllowContacts],
            }),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "禁止陌生人拉群失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置禁止陌生人拉群超时")),
        }
        applied.push("禁止陌生人拉群".to_string());
    }

    if hide_last_seen {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease.client().invoke(&tl::functions::account::SetPrivacy {
                key: tl::enums::InputPrivacyKey::StatusTimestamp,
                rules: vec![tl::enums::InputPrivacyRule::InputPrivacyValueDisallowAll],
            }),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "隐藏上线时间失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置隐藏上线时间超时")),
        }
        applied.push("隐藏上线时间".to_string());
    }

    if hide_forwards {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease.client().invoke(&tl::functions::account::SetPrivacy {
                key: tl::enums::InputPrivacyKey::Forwards,
                rules: vec![tl::enums::InputPrivacyRule::InputPrivacyValueDisallowAll],
            }),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "隐藏转发来源链接失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置隐藏转发来源链接超时")),
        }
        applied.push("隐藏转发来源链接".to_string());
    }

    if archive_stranger_dms || hide_read_marks {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let mut gp = fetch_current_global_privacy_settings(&lease).await?;
        if archive_stranger_dms {
            gp.archive_and_mute_new_noncontact_peers = true;
        }
        if hide_read_marks {
            gp.hide_read_marks = true;
        }
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease
                .client()
                .invoke(&tl::functions::account::SetGlobalPrivacySettings {
                    settings: tl::enums::GlobalPrivacySettings::Settings(gp),
                }),
        )
        .await
        {
            Ok(Ok(_)) => {
                if archive_stranger_dms {
                    applied.push("陌生人私聊自动归档静音".to_string());
                }
                if hide_read_marks {
                    applied.push("隐藏私聊已读时间".to_string());
                }
            }
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "设置全局防骚扰/已读隐私失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置全局防骚扰/已读隐私超时")),
        }
    }

    if let Some(days) = default_ttl_days {
        let period = validate_default_history_ttl_days(days)?;
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease
                .client()
                .invoke(&tl::functions::messages::SetDefaultHistoryTtl { period }),
        )
        .await
        {
            Ok(Ok(_)) => {
                applied.push(if days == 0 {
                    "关闭默认消息自毁".to_string()
                } else {
                    format!("默认消息 {days} 天自毁")
                });
            }
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "设置默认消息自毁失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置默认消息自毁超时")),
        }
    }

    if let Some(acc_days) = account_ttl_days {
        let valid_days = validate_account_ttl_days(acc_days)?;
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease
                .client()
                .invoke(&tl::functions::account::SetAccountTtl {
                    ttl: tl::enums::AccountDaysTtl::Ttl(tl::types::AccountDaysTtl {
                        days: valid_days,
                    }),
                }),
        )
        .await
        {
            Ok(Ok(_)) => {
                applied.push(format!("离线自毁周期 {valid_days} 天"));
            }
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "设置离线自动注销周期失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置离线自动注销周期超时")),
        }
    }

    if enable_sensitive_content {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease
                .client()
                .invoke(&tl::functions::account::SetContentSettings {
                    sensitive_enabled: true,
                }),
        )
        .await
        {
            Ok(Ok(_)) => applied.push("解锁敏感内容过滤".to_string()),
            Ok(Err(e)) => {
                let err_txt = safe_invocation_error(&e);
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                    return Err(AppError::bad_request(format!("解锁敏感内容失败: {err_txt}")));
                }
                if is_sensitive_content_region_restricted(&err_txt) {
                    applied.push("敏感内容解锁跳过(受地区限制)".to_string());
                } else {
                    return Err(AppError::bad_request(format!("解锁敏感内容失败: {err_txt}")));
                }
            }
            Err(_) => return Err(AppError::bad_request("解锁敏感内容超时")),
        }
    }

    if disable_contact_signup_notify {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(20),
            lease
                .client()
                .invoke(&tl::functions::account::SetContactSignUpNotification { silent: true }),
        )
        .await
        {
            Ok(Ok(_)) => applied.push("屏蔽好友注册建聊通知".to_string()),
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "设置屏蔽好友注册建聊通知失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置屏蔽好友注册建聊通知超时")),
        }
    }

    Ok(applied)
}

/// Telegram 账号黑名单中的被拉黑用户/频道条目。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BlockedPeerItem {
    pub peer_id: i64,
    pub access_hash: Option<String>,
    /// `"user"` | `"channel"` | `"chat"`
    pub peer_kind: String,
    pub name: String,
    pub username: String,
    pub phone: String,
    pub is_bot: bool,
    pub blocked_at: String,
    pub blocked_ts: i32,
}

/// 解析 `contacts.getBlocked` 返回的完整黑名单对象列表。
pub(crate) fn extract_blocked_peers_from_tl(
    resp: tl::enums::contacts::Blocked,
) -> (i32, Vec<BlockedPeerItem>) {
    let (total_count, blocked, chats, users) = match resp {
        tl::enums::contacts::Blocked::Blocked(b) => {
            let cnt = i32::try_from(b.blocked.len()).unwrap_or(i32::MAX);
            (cnt, b.blocked, b.chats, b.users)
        }
        tl::enums::contacts::Blocked::Slice(s) => (s.count, s.blocked, s.chats, s.users),
    };
    let mut user_map: HashMap<i64, &tl::types::User> = HashMap::new();
    for u in &users {
        if let tl::enums::User::User(raw) = u {
            user_map.insert(raw.id, raw);
        }
    }
    let mut chat_map: HashMap<(bool, i64), &tl::enums::Chat> = HashMap::new();
    for c in &chats {
        match c {
            tl::enums::Chat::Channel(ch) => {
                chat_map.insert((true, ch.id), c);
            }
            tl::enums::Chat::ChannelForbidden(ch) => {
                chat_map.insert((true, ch.id), c);
            }
            tl::enums::Chat::Chat(ch) => {
                chat_map.insert((false, ch.id), c);
            }
            tl::enums::Chat::Forbidden(ch) => {
                chat_map.insert((false, ch.id), c);
            }
            _ => {}
        }
    }

    let mut out = Vec::with_capacity(blocked.len());
    for entry in blocked {
        let tl::enums::PeerBlocked::Blocked(pb) = entry;
        match pb.peer_id {
            tl::enums::Peer::User(pu) => {
                let (name, username, phone, is_bot, access_hash) =
                    if let Some(u) = user_map.get(&pu.user_id) {
                        let full_name = [
                            u.first_name.as_deref().unwrap_or(""),
                            u.last_name.as_deref().unwrap_or(""),
                        ]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                        (
                            if full_name.is_empty() {
                                format!("用户 {}", u.id)
                            } else {
                                full_name
                            },
                            u.username.clone().unwrap_or_default(),
                            u.phone.clone().unwrap_or_default(),
                            u.bot,
                            u.access_hash.map(|h| h.to_string()),
                        )
                    } else {
                        (
                            format!("用户 {}", pu.user_id),
                            String::new(),
                            String::new(),
                            false,
                            None,
                        )
                    };
                out.push(BlockedPeerItem {
                    peer_id: pu.user_id,
                    access_hash,
                    peer_kind: "user".into(),
                    name,
                    username,
                    phone,
                    is_bot,
                    blocked_at: format_ts_local(pb.date),
                    blocked_ts: pb.date,
                });
            }
            tl::enums::Peer::Channel(pc) => {
                let (name, username, access_hash) = match chat_map.get(&(true, pc.channel_id)) {
                    Some(tl::enums::Chat::Channel(ch)) => (
                        ch.title.clone(),
                        ch.username.clone().unwrap_or_default(),
                        ch.access_hash.map(|h| h.to_string()),
                    ),
                    Some(tl::enums::Chat::ChannelForbidden(ch)) => (
                        ch.title.clone(),
                        String::new(),
                        Some(ch.access_hash.to_string()),
                    ),
                    _ => (format!("频道 {}", pc.channel_id), String::new(), None),
                };
                out.push(BlockedPeerItem {
                    peer_id: (-1_000_000_000_000i64).saturating_sub(pc.channel_id),
                    access_hash,
                    peer_kind: "channel".into(),
                    name,
                    username,
                    phone: String::new(),
                    is_bot: false,
                    blocked_at: format_ts_local(pb.date),
                    blocked_ts: pb.date,
                });
            }
            tl::enums::Peer::Chat(pc) => {
                let name = match chat_map.get(&(false, pc.chat_id)) {
                    Some(tl::enums::Chat::Chat(ch)) => ch.title.clone(),
                    Some(tl::enums::Chat::Forbidden(ch)) => ch.title.clone(),
                    _ => format!("群组 {}", pc.chat_id),
                };
                out.push(BlockedPeerItem {
                    peer_id: pc.chat_id.saturating_neg(),
                    access_hash: None,
                    peer_kind: "chat".into(),
                    name,
                    username: String::new(),
                    phone: String::new(),
                    is_bot: false,
                    blocked_at: format_ts_local(pb.date),
                    blocked_ts: pb.date,
                });
            }
        }
    }
    (total_count, out)
}

/// 读取当前 Telegram 账号已原生拉黑的用户与频道黑名单（`contacts.getBlocked`）。
pub async fn list_account_blocked_peers(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    limit: i32,
) -> AppResult<(i32, Vec<BlockedPeerItem>)> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let req = tl::functions::contacts::GetBlocked {
        my_stories_from: false,
        offset: 0,
        limit: limit.clamp(1, 100),
    };
    let res = match tokio::time::timeout(Duration::from_secs(20), lease.client().invoke(&req)).await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        Err(_) => return Err(AppError::bad_request("读取 Telegram 黑名单列表超时")),
    };
    Ok(extract_blocked_peers_from_tl(res))
}

/// 解除 Telegram 账号对指定用户或频道的原生拉黑状态（`contacts.unblock`）；
/// 缺少 `access_hash` 时自动通过 `contacts.getBlocked` 回查真实访问哈希，即使聊天已删除也能准确解封。
pub async fn unblock_account_peer(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    peer_id: i64,
    peer_kind: &str,
    access_hash: Option<i64>,
) -> AppResult<()> {
    if peer_id == 0 || peer_id == i64::MIN {
        return Err(AppError::bad_request("无效的目标对象 ID"));
    }
    let kind_norm = peer_kind.trim().to_ascii_lowercase();
    let effective_kind = if matches!(kind_norm.as_str(), "user" | "channel" | "chat") {
        kind_norm.as_str()
    } else if peer_id > 0 {
        "user"
    } else if peer_id <= -1_000_000_000_000 {
        "channel"
    } else {
        "chat"
    };
    if effective_kind == "user" && peer_id <= 0 {
        return Err(AppError::bad_request("无效的目标用户 ID"));
    }
    if effective_kind == "channel" {
        let bare_check = if peer_id <= -1_000_000_000_000 {
            (-peer_id).saturating_sub(1_000_000_000_000)
        } else {
            peer_id.abs()
        };
        if bare_check == 0 {
            return Err(AppError::bad_request("无效的目标频道 ID"));
        }
    }
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let mut resolved_ah = access_hash;

    if resolved_ah.is_none() && effective_kind != "chat" {
        match tokio::time::timeout(
            Duration::from_secs(15),
            lease.client().invoke(&tl::functions::contacts::GetBlocked {
                my_stories_from: false,
                offset: 0,
                limit: 100,
            }),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let (_, items) = extract_blocked_peers_from_tl(resp);
                if let Some(hit) = items.into_iter().find(|it| it.peer_id == peer_id) {
                    resolved_ah = hit.access_hash.and_then(|s| s.parse::<i64>().ok());
                }
            }
            Ok(Err(e))
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) =>
            {
                lease.invalidate().await;
                return Err(AppError::bad_request(safe_invocation_error(&e)));
            }
            _ => {}
        }
    }

    let input_peer = match effective_kind {
        "user" => {
            let ah = resolved_ah.ok_or_else(|| {
                AppError::bad_request("缺少目标用户的访问哈希，请先刷新黑名单后重试")
            })?;
            tl::enums::InputPeer::User(tl::types::InputPeerUser {
                user_id: peer_id,
                access_hash: ah,
            })
        }
        "channel" => {
            let ah = resolved_ah.ok_or_else(|| {
                AppError::bad_request("缺少目标频道的访问哈希，请先刷新黑名单后重试")
            })?;
            let bare_id = if peer_id <= -1_000_000_000_000 {
                (-peer_id).saturating_sub(1_000_000_000_000)
            } else {
                peer_id.abs()
            };
            tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                channel_id: bare_id,
                access_hash: ah,
            })
        }
        _ => tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
            chat_id: peer_id.abs(),
        }),
    };

    match tokio::time::timeout(
        Duration::from_secs(20),
        lease.client().invoke(&tl::functions::contacts::Unblock {
            my_stories_from: false,
            id: input_peer,
        }),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            Err(AppError::bad_request(safe_invocation_error(&e)))
        }
        Err(_) => Err(AppError::bad_request("解除原生拉黑超时")),
    }
}

/// 单账号核心隐私规则实时快照（每项归一化为 `"all"` | `"contacts"` | `"nobody"` | `"custom"`）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AccountPrivacySnapshot {
    pub phone_number: String,
    pub chat_invite: String,
    pub last_seen: String,
    pub forwards: String,
    pub profile_photo: String,
    /// 自动归档并静音陌生人新私聊（`GlobalPrivacySettings.archive_and_mute_new_noncontact_peers`）。
    #[serde(default)]
    pub archive_and_mute_new_noncontact_peers: bool,
    /// 隐藏私聊已读时间戳（`GlobalPrivacySettings.hide_read_marks`）。
    #[serde(default)]
    pub hide_read_marks: bool,
    /// 仅限联系人或 Premium 发起新私聊（`GlobalPrivacySettings.new_noncontact_peers_require_premium`）。
    #[serde(default)]
    pub new_noncontact_peers_require_premium: bool,
    /// 新对话默认消息自毁天数（`messages.getDefaultHistoryTTL`，0 表示关闭）。
    #[serde(default)]
    pub default_history_ttl_days: i32,
    /// 账号长期不登录自动销毁周期天数（`account.getAccountTTL`，默认 180 天，支持 30–730 天）。
    #[serde(default)]
    pub account_ttl_days: i32,
    /// 是否已开启显示敏感频道/媒体内容（`account.getContentSettings.sensitive_enabled`）。
    #[serde(default)]
    pub sensitive_enabled: bool,
    /// 当前账号是否允许修改敏感内容过滤设置（部分受限地区号段为 `false`）。
    #[serde(default)]
    pub sensitive_can_change: bool,
    /// 是否屏蔽「通讯录好友加入 Telegram」建聊通知（`account.getContactSignUpNotification`，`true` = 静音屏蔽防刷屏）。
    #[serde(default)]
    pub contact_signup_silent: bool,
    /// 陌生人私聊收费门槛（Telegram Stars，`0` 表示免费，`1–10000` 仅 Premium 账号可开启）。
    #[serde(default)]
    pub noncontact_peers_paid_stars: i64,
}

/// 校验陌生人私聊 Telegram Stars 收费门槛（`0` 映射为 `None` 即关闭收费，`1..=10000` 启用收费）。
pub fn validate_noncontact_paid_stars(stars: i64) -> AppResult<Option<i64>> {
    if stars == 0 {
        return Ok(None);
    }
    if !(1..=10_000).contains(&stars) {
        return Err(AppError::bad_request(
            "陌生人私聊 Stars 收费金额需在 0（免费）或 1–10000 Stars 之间",
        ));
    }
    Ok(Some(stars))
}

/// 提取 `payments.getStarsStatus` 返回的账户 Stars 余额与当前有效付费订阅数量。
pub fn extract_stars_status_summary(status: &tl::enums::payments::StarsStatus) -> (i64, usize) {
    let tl::enums::payments::StarsStatus::Status(st) = status;
    let bal = st.balance.amount().max(0);
    let active_subs = st
        .subscriptions
        .as_ref()
        .map(|list| {
            list.iter()
                .filter(|s| {
                    let tl::enums::StarsSubscription::Subscription(sub) = s;
                    !sub.canceled
                })
                .count()
        })
        .unwrap_or(0);
    (bal, active_subs)
}

/// 校验账号离线自动注销周期天数（Telegram 支持 30–730 天，常见 30/90/180/365/548/730 天）。
pub(crate) fn validate_account_ttl_days(days: i32) -> AppResult<i32> {
    if !(30..=730).contains(&days) {
        return Err(AppError::bad_request(
            "账号离线自动注销周期需在 30–730 天之间（建议 365 / 548 / 730 天防休眠号被系统销毁）",
        ));
    }
    Ok(days)
}

/// 校验新对话默认消息自毁天数（0 表示关闭，1–365 天换算为秒数）。
pub(crate) fn validate_default_history_ttl_days(days: i32) -> AppResult<i32> {
    if days == 0 {
        return Ok(0);
    }
    if !(1..=365).contains(&days) {
        return Err(AppError::bad_request(
            "默认消息自毁天数需为 0（关闭）或 1–365 天",
        ));
    }
    Ok(days * 86_400)
}

/// 将 Telegram `PrivacyRule` 列表归类为易读档位（`"all"` / `"contacts"` / `"nobody"` / `"custom"`）。
pub(crate) fn classify_privacy_rules(rules: &[tl::enums::PrivacyRule]) -> String {
    let mut has_allow_all = false;
    let mut has_allow_contacts = false;
    let mut has_disallow_all = false;
    for r in rules {
        match r {
            tl::enums::PrivacyRule::PrivacyValueAllowAll => has_allow_all = true,
            tl::enums::PrivacyRule::PrivacyValueAllowContacts => has_allow_contacts = true,
            tl::enums::PrivacyRule::PrivacyValueDisallowAll => has_disallow_all = true,
            _ => {}
        }
    }
    if has_allow_all {
        "all".into()
    } else if has_allow_contacts {
        "contacts".into()
    } else if has_disallow_all {
        "nobody".into()
    } else {
        "custom".into()
    }
}

/// 将用户选择的隐私档位（`"all"` / `"contacts"` / `"nobody"`）构造为 Telegram `InputPrivacyRule`。
pub(crate) fn build_input_privacy_rules(level: &str) -> AppResult<Vec<tl::enums::InputPrivacyRule>> {
    match level.trim().to_ascii_lowercase().as_str() {
        "all" => Ok(vec![tl::enums::InputPrivacyRule::InputPrivacyValueAllowAll]),
        "contacts" => Ok(vec![
            tl::enums::InputPrivacyRule::InputPrivacyValueAllowContacts,
        ]),
        "nobody" => Ok(vec![
            tl::enums::InputPrivacyRule::InputPrivacyValueDisallowAll,
        ]),
        _ => Err(AppError::bad_request(
            "不支持的隐私档位，仅支持 all / contacts / nobody",
        )),
    }
}

/// 实时读取单个 Telegram 账号的 5 项核心隐私规则（手机号可见性、拉群权限、上线时间、转发来源、头像可见性）。
pub async fn fetch_account_privacy(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
) -> AppResult<AccountPrivacySnapshot> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let keys = [
        tl::enums::InputPrivacyKey::PhoneNumber,
        tl::enums::InputPrivacyKey::ChatInvite,
        tl::enums::InputPrivacyKey::StatusTimestamp,
        tl::enums::InputPrivacyKey::Forwards,
        tl::enums::InputPrivacyKey::ProfilePhoto,
    ];
    let mut vals: Vec<String> = Vec::with_capacity(keys.len());
    for (idx, key) in keys.into_iter().enumerate() {
        if idx > 0 {
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let res = match tokio::time::timeout(
            Duration::from_secs(15),
            lease
                .client()
                .invoke(&tl::functions::account::GetPrivacy { key }),
        )
        .await
        {
            Ok(Ok(tl::enums::account::PrivacyRules::Rules(pr))) => classify_privacy_rules(&pr.rules),
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(safe_invocation_error(&e)));
            }
            Err(_) => return Err(AppError::bad_request("读取账号隐私规则超时")),
        };
        vals.push(res);
    }
    let mut archive_and_mute = false;
    let mut hide_read_marks = false;
    let mut require_premium = false;
    let mut noncontact_peers_paid_stars = 0i64;
    tokio::time::sleep(Duration::from_millis(80)).await;
    match tokio::time::timeout(
        Duration::from_secs(12),
        lease
            .client()
            .invoke(&tl::functions::account::GetGlobalPrivacySettings {}),
    )
    .await
    {
        Ok(Ok(tl::enums::GlobalPrivacySettings::Settings(gp))) => {
            archive_and_mute = gp.archive_and_mute_new_noncontact_peers;
            hide_read_marks = gp.hide_read_marks;
            require_premium = gp.new_noncontact_peers_require_premium;
            noncontact_peers_paid_stars = gp.noncontact_peers_paid_stars.unwrap_or(0).max(0);
        }
        Ok(Err(e))
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) =>
        {
            lease.invalidate().await;
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        _ => {}
    }

    let mut default_history_ttl_days = 0i32;
    tokio::time::sleep(Duration::from_millis(80)).await;
    match tokio::time::timeout(
        Duration::from_secs(12),
        lease
            .client()
            .invoke(&tl::functions::messages::GetDefaultHistoryTtl {}),
    )
    .await
    {
        Ok(Ok(tl::enums::DefaultHistoryTtl::Ttl(ttl))) => {
            default_history_ttl_days = (ttl.period / 86_400).max(0);
        }
        Ok(Err(e))
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) =>
        {
            lease.invalidate().await;
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        _ => {}
    }

    let mut account_ttl_days = 180i32;
    tokio::time::sleep(Duration::from_millis(80)).await;
    match tokio::time::timeout(
        Duration::from_secs(12),
        lease
            .client()
            .invoke(&tl::functions::account::GetAccountTtl {}),
    )
    .await
    {
        Ok(Ok(tl::enums::AccountDaysTtl::Ttl(attl))) => {
            account_ttl_days = attl.days.max(30);
        }
        Ok(Err(e))
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) =>
        {
            lease.invalidate().await;
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        _ => {}
    }

    let mut sensitive_enabled = false;
    let mut sensitive_can_change = true;
    tokio::time::sleep(Duration::from_millis(80)).await;
    match tokio::time::timeout(
        Duration::from_secs(12),
        lease
            .client()
            .invoke(&tl::functions::account::GetContentSettings {}),
    )
    .await
    {
        Ok(Ok(tl::enums::account::ContentSettings::Settings(cs))) => {
            sensitive_enabled = cs.sensitive_enabled;
            sensitive_can_change = cs.sensitive_can_change;
        }
        Ok(Err(e))
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) =>
        {
            lease.invalidate().await;
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        _ => {}
    }

    let mut contact_signup_silent = false;
    tokio::time::sleep(Duration::from_millis(80)).await;
    match tokio::time::timeout(
        Duration::from_secs(12),
        lease
            .client()
            .invoke(&tl::functions::account::GetContactSignUpNotification {}),
    )
    .await
    {
        Ok(Ok(silent)) => {
            contact_signup_silent = silent;
        }
        Ok(Err(e))
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) =>
        {
            lease.invalidate().await;
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        _ => {}
    }

    Ok(AccountPrivacySnapshot {
        phone_number: vals[0].clone(),
        chat_invite: vals[1].clone(),
        last_seen: vals[2].clone(),
        forwards: vals[3].clone(),
        profile_photo: vals[4].clone(),
        archive_and_mute_new_noncontact_peers: archive_and_mute,
        hide_read_marks,
        new_noncontact_peers_require_premium: require_premium,
        default_history_ttl_days,
        account_ttl_days,
        sensitive_enabled,
        sensitive_can_change,
        contact_signup_silent,
        noncontact_peers_paid_stars,
    })
}

/// 按需更新单个 Telegram 账号的隐私规则、全局陌生人防骚扰开关、默认消息自毁、离线自动注销周期与敏感内容解锁。
#[allow(clippy::too_many_arguments)]
pub async fn update_account_privacy(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    phone_number: Option<&str>,
    chat_invite: Option<&str>,
    last_seen: Option<&str>,
    forwards: Option<&str>,
    profile_photo: Option<&str>,
    archive_and_mute_new_noncontact_peers: Option<bool>,
    hide_read_marks: Option<bool>,
    new_noncontact_peers_require_premium: Option<bool>,
    default_history_ttl_days: Option<i32>,
    account_ttl_days: Option<i32>,
    sensitive_enabled: Option<bool>,
    contact_signup_silent: Option<bool>,
    noncontact_peers_paid_stars: Option<i64>,
) -> AppResult<Vec<&'static str>> {
    let mut ops: Vec<(tl::enums::InputPrivacyKey, Vec<tl::enums::InputPrivacyRule>, &'static str)> =
        Vec::new();
    if let Some(v) = phone_number.map(str::trim).filter(|s| !s.is_empty()) {
        ops.push((
            tl::enums::InputPrivacyKey::PhoneNumber,
            build_input_privacy_rules(v)?,
            "手机号可见性",
        ));
        if v.eq_ignore_ascii_case("nobody") {
            ops.push((
                tl::enums::InputPrivacyKey::AddedByPhone,
                vec![tl::enums::InputPrivacyRule::InputPrivacyValueAllowContacts],
                "手机号查找限制",
            ));
        }
    }
    if let Some(v) = chat_invite.map(str::trim).filter(|s| !s.is_empty()) {
        ops.push((
            tl::enums::InputPrivacyKey::ChatInvite,
            build_input_privacy_rules(v)?,
            "拉群邀请权限",
        ));
    }
    if let Some(v) = last_seen.map(str::trim).filter(|s| !s.is_empty()) {
        ops.push((
            tl::enums::InputPrivacyKey::StatusTimestamp,
            build_input_privacy_rules(v)?,
            "上线时间可见性",
        ));
    }
    if let Some(v) = forwards.map(str::trim).filter(|s| !s.is_empty()) {
        ops.push((
            tl::enums::InputPrivacyKey::Forwards,
            build_input_privacy_rules(v)?,
            "转发来源链接",
        ));
    }
    if let Some(v) = profile_photo.map(str::trim).filter(|s| !s.is_empty()) {
        ops.push((
            tl::enums::InputPrivacyKey::ProfilePhoto,
            build_input_privacy_rules(v)?,
            "头像可见性",
        ));
    }
    let paid_stars_opt = match noncontact_peers_paid_stars {
        Some(v) => Some(validate_noncontact_paid_stars(v)?),
        None => None,
    };
    let has_global_toggle = archive_and_mute_new_noncontact_peers.is_some()
        || hide_read_marks.is_some()
        || new_noncontact_peers_require_premium.is_some()
        || paid_stars_opt.is_some();
    let ttl_secs = match default_history_ttl_days {
        Some(days) => Some(validate_default_history_ttl_days(days)?),
        None => None,
    };
    let valid_account_ttl = match account_ttl_days {
        Some(days) => Some(validate_account_ttl_days(days)?),
        None => None,
    };
    if ops.is_empty()
        && !has_global_toggle
        && ttl_secs.is_none()
        && valid_account_ttl.is_none()
        && sensitive_enabled.is_none()
        && contact_signup_silent.is_none()
    {
        return Err(AppError::bad_request("请至少选择一项需要修改的隐私规则或全局安全设置"));
    }

    let lease = history_pool.acquire_task_session(account, settings).await?;
    let mut applied = Vec::new();
    for (idx, (key, rules, label)) in ops.into_iter().enumerate() {
        if idx > 0 {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(15),
            lease
                .client()
                .invoke(&tl::functions::account::SetPrivacy { key, rules }),
        )
        .await
        {
            Ok(Ok(_)) => {
                if !applied.contains(&label) {
                    applied.push(label);
                }
            }
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "设置{label}失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request(format!("设置{label}超时"))),
        }
    }

    if has_global_toggle {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        let mut gp = fetch_current_global_privacy_settings(&lease).await?;
        if let Some(v) = archive_and_mute_new_noncontact_peers {
            gp.archive_and_mute_new_noncontact_peers = v;
        }
        if let Some(v) = hide_read_marks {
            gp.hide_read_marks = v;
        }
        if let Some(v) = new_noncontact_peers_require_premium {
            gp.new_noncontact_peers_require_premium = v;
        }
        if let Some(stars_val) = paid_stars_opt {
            gp.noncontact_peers_paid_stars = stars_val;
        }
        match tokio::time::timeout(
            Duration::from_secs(15),
            lease
                .client()
                .invoke(&tl::functions::account::SetGlobalPrivacySettings {
                    settings: tl::enums::GlobalPrivacySettings::Settings(gp),
                }),
        )
        .await
        {
            Ok(Ok(_)) => applied.push("全局陌生人/已读隐私开关"),
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "设置全局隐私开关失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置全局隐私开关超时")),
        }
    }

    if let Some(period) = ttl_secs {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(15),
            lease
                .client()
                .invoke(&tl::functions::messages::SetDefaultHistoryTtl { period }),
        )
        .await
        {
            Ok(Ok(_)) => applied.push(if period == 0 {
                "关闭默认消息自毁"
            } else {
                "新对话默认消息自毁"
            }),
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "设置默认消息自毁失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置默认消息自毁超时")),
        }
    }

    if let Some(days) = valid_account_ttl {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(15),
            lease
                .client()
                .invoke(&tl::functions::account::SetAccountTtl {
                    ttl: tl::enums::AccountDaysTtl::Ttl(tl::types::AccountDaysTtl { days }),
                }),
        )
        .await
        {
            Ok(Ok(_)) => applied.push("账号离线自动注销周期"),
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "设置离线自动注销周期失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置离线自动注销周期超时")),
        }
    }

    if let Some(flag) = sensitive_enabled {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(15),
            lease
                .client()
                .invoke(&tl::functions::account::SetContentSettings {
                    sensitive_enabled: flag,
                }),
        )
        .await
        {
            Ok(Ok(_)) => applied.push(if flag {
                "解锁敏感内容过滤"
            } else {
                "恢复敏感内容过滤"
            }),
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "修改敏感内容过滤设置失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("修改敏感内容过滤设置超时")),
        }
    }

    if let Some(silent) = contact_signup_silent {
        if !applied.is_empty() {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(15),
            lease
                .client()
                .invoke(&tl::functions::account::SetContactSignUpNotification { silent }),
        )
        .await
        {
            Ok(Ok(_)) => applied.push(if silent {
                "屏蔽联系人加入提醒"
            } else {
                "开启联系人加入提醒"
            }),
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "设置联系人入网提醒失败: {}",
                    safe_invocation_error(&e)
                )));
            }
            Err(_) => return Err(AppError::bad_request("设置联系人入网提醒超时")),
        }
    }

    Ok(applied)
}

/// Telegram 账号通讯录联系人条目（用于查看、导出 CSV 与一键导入 CRM 线索池）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountContactItem {
    pub user_id: i64,
    pub access_hash: Option<String>,
    pub name: String,
    pub username: String,
    pub phone: String,
    pub is_mutual: bool,
    pub is_premium: bool,
    pub is_bot: bool,
    pub last_seen_label: String,
}

/// 解析 `contacts.getContacts` 响应为标准化联系人列表（含互加状态、Premium 标记与活跃度标签）。
pub(crate) fn extract_account_contacts_from_tl(
    resp: tl::enums::contacts::Contacts,
    now_ts: i64,
) -> Vec<AccountContactItem> {
    let tl::enums::contacts::Contacts::Contacts(data) = resp else {
        return Vec::new();
    };
    let mut mutual_map: HashMap<i64, bool> = HashMap::new();
    for c in data.contacts {
        let tl::enums::Contact::Contact(ct) = c;
        mutual_map.insert(ct.user_id, ct.mutual);
    }
    let mut items = Vec::with_capacity(data.users.len());
    for u in data.users {
        if let tl::enums::User::User(usr) = u {
            if usr.deleted {
                continue;
            }
            let full = [
                usr.first_name.as_deref().unwrap_or(""),
                usr.last_name.as_deref().unwrap_or(""),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            let last_seen_label = match usr.status.as_ref() {
                Some(tl::enums::UserStatus::Online(_)) => "在线",
                Some(tl::enums::UserStatus::Recently(_)) => "近期活跃",
                Some(tl::enums::UserStatus::Offline(off)) => {
                    let age = now_ts.saturating_sub(off.was_online as i64);
                    if age <= 3 * 86_400 {
                        "近期活跃"
                    } else if age <= 7 * 86_400 {
                        "一周内"
                    } else if age <= 30 * 86_400 {
                        "一月内"
                    } else {
                        "更早"
                    }
                }
                Some(tl::enums::UserStatus::LastWeek(_)) => "一周内",
                Some(tl::enums::UserStatus::LastMonth(_)) => "一月内",
                _ => "未知",
            };
            items.push(AccountContactItem {
                user_id: usr.id,
                access_hash: usr.access_hash.map(|h| h.to_string()),
                name: if full.is_empty() {
                    format!("用户 {}", usr.id)
                } else {
                    full
                },
                username: usr.username.unwrap_or_default(),
                phone: usr.phone.unwrap_or_default(),
                is_mutual: mutual_map.get(&usr.id).copied().unwrap_or(false),
                is_premium: usr.premium,
                is_bot: usr.bot,
                last_seen_label: last_seen_label.into(),
            });
        }
    }
    items.sort_by(|a, b| {
        b.is_mutual
            .cmp(&a.is_mutual)
            .then_with(|| b.is_premium.cmp(&a.is_premium))
            .then_with(|| a.name.cmp(&b.name))
    });
    items
}

/// 读取当前 Telegram 账号的原生通讯录好友列表（`contacts.getContacts`）。
pub async fn list_account_contacts(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
) -> AppResult<Vec<AccountContactItem>> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let res = match tokio::time::timeout(
        Duration::from_secs(20),
        lease
            .client()
            .invoke(&tl::functions::contacts::GetContacts { hash: 0 }),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        Err(_) => return Err(AppError::bad_request("读取账号通讯录超时")),
    };
    Ok(extract_account_contacts_from_tl(
        res,
        chrono::Utc::now().timestamp(),
    ))
}

/// 通过国际手机号向 Telegram 账号通讯录导入单个联系人（`contacts.importContacts`）。
/// 返回匹配到的已注册 Telegram 用户详情（若该手机号未注册或对方隐藏手机号查找则返回 `Ok(None)`）。
pub async fn add_account_contact(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    phone: &str,
    first_name: &str,
    last_name: &str,
) -> AppResult<Option<AccountContactItem>> {
    let clean_phone = normalize_phone(phone)?;
    let fn_clean: String = first_name
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(64)
        .collect();
    if fn_clean.is_empty() {
        return Err(AppError::bad_request("请填写联系人名字（first_name）"));
    }
    let ln_clean: String = last_name
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(64)
        .collect();
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let req = tl::functions::contacts::ImportContacts {
        contacts: vec![tl::enums::InputContact::InputPhoneContact(
            tl::types::InputPhoneContact {
                client_id: chrono::Utc::now().timestamp_millis(),
                phone: clean_phone,
                first_name: fn_clean,
                last_name: ln_clean,
                note: None,
            },
        )],
    };
    let res = match tokio::time::timeout(Duration::from_secs(20), lease.client().invoke(&req)).await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        Err(_) => return Err(AppError::bad_request("导入通讯录联系人超时")),
    };
    let tl::enums::contacts::ImportedContacts::Contacts(imported) = res;
    let first = imported.users.into_iter().find_map(|u| match u {
        tl::enums::User::User(usr) if !usr.deleted => {
            let full = [
                usr.first_name.as_deref().unwrap_or(""),
                usr.last_name.as_deref().unwrap_or(""),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            Some(AccountContactItem {
                user_id: usr.id,
                access_hash: usr.access_hash.map(|h| h.to_string()),
                name: if full.is_empty() {
                    format!("用户 {}", usr.id)
                } else {
                    full
                },
                username: usr.username.unwrap_or_default(),
                phone: usr.phone.unwrap_or_default(),
                is_mutual: usr.mutual_contact,
                is_premium: usr.premium,
                is_bot: usr.bot,
                last_seen_label: "未知".into(),
            })
        }
        _ => None,
    });
    Ok(first)
}

/// 从 Telegram 账号通讯录中删除指定联系人（`contacts.deleteContacts`）；缺少 `access_hash` 时自动回查通讯录补齐。
pub async fn delete_account_contact(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    user_id: i64,
    access_hash: Option<i64>,
) -> AppResult<()> {
    if user_id <= 0 {
        return Err(AppError::bad_request("无效的联系人用户 ID"));
    }
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let mut resolved_ah = access_hash;
    if resolved_ah.is_none() {
        match tokio::time::timeout(
            Duration::from_secs(15),
            lease
                .client()
                .invoke(&tl::functions::contacts::GetContacts { hash: 0 }),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let items = extract_account_contacts_from_tl(resp, chrono::Utc::now().timestamp());
                if let Some(hit) = items.into_iter().find(|c| c.user_id == user_id) {
                    resolved_ah = hit.access_hash.and_then(|s| s.parse::<i64>().ok());
                }
            }
            Ok(Err(e))
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) =>
            {
                lease.invalidate().await;
                return Err(AppError::bad_request(safe_invocation_error(&e)));
            }
            _ => {}
        }
    }
    let ah = resolved_ah
        .ok_or_else(|| AppError::bad_request("缺少联系人访问哈希，请先刷新通讯录列表后重试"))?;
    let req = tl::functions::contacts::DeleteContacts {
        id: vec![tl::enums::InputUser::User(tl::types::InputUser {
            user_id,
            access_hash: ah,
        })],
    };
    match tokio::time::timeout(Duration::from_secs(20), lease.client().invoke(&req)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            Err(AppError::bad_request(safe_invocation_error(&e)))
        }
        Err(_) => Err(AppError::bad_request("删除通讯录联系人超时")),
    }
}

/// Telegram 账号生日快照（`year` 为可选年份）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AccountBirthdayInfo {
    pub day: i32,
    pub month: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
}

/// Telegram 账号当前实时在线资料与风控标记快照（由 `users.getFullUser(UserSelf)` 读取）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountLiveProfile {
    pub user_id: i64,
    pub first_name: String,
    pub last_name: String,
    pub username: String,
    pub phone: String,
    pub about: String,
    pub is_premium: bool,
    pub is_verified: bool,
    pub is_scam: bool,
    pub is_fake: bool,
    pub read_dates_private: bool,
    pub contact_require_premium: bool,
    pub ttl_period_days: Option<i32>,
    /// 主页资料卡当前绑定的公开频道 ID（若已绑定）。
    pub personal_channel_id: Option<i64>,
    pub personal_channel_title: String,
    pub personal_channel_username: String,
    /// 账号当前设置的公开生日（由 `account.updateBirthday` 维护）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub birthday: Option<AccountBirthdayInfo>,
    /// 账号当前 Telegram Stars 余额（由 `payments.getStarsStatus` 实时查询）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stars_balance: Option<i64>,
    /// 账号当前生效中的 Telegram Stars 频道/机器人付费订阅数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stars_active_subscriptions: Option<usize>,
}

/// 解析 `users.getFullUser` 响应中的实时资料、简介、主页绑定频道与账号安全标记。
pub(crate) fn extract_account_live_profile(
    resp: tl::enums::users::UserFull,
) -> AppResult<AccountLiveProfile> {
    let tl::enums::users::UserFull::Full(wrapper) = resp;
    let tl::enums::UserFull::Full(uf) = wrapper.full_user;
    let matched_user = wrapper.users.into_iter().find_map(|u| match u {
        tl::enums::User::User(raw) if raw.id == uf.id => Some(raw),
        _ => None,
    });
    let (personal_channel_title, personal_channel_username) =
        if let Some(cid) = uf.personal_channel_id {
            wrapper
                .chats
                .into_iter()
                .find_map(|c| match c {
                    tl::enums::Chat::Channel(ch) if ch.id == cid => {
                        Some((ch.title, ch.username.unwrap_or_default()))
                    }
                    _ => None,
                })
                .unwrap_or_default()
        } else {
            (String::new(), String::new())
        };
    let (first_name, last_name, username, phone, is_premium, is_verified, is_scam, is_fake) =
        if let Some(u) = matched_user {
            (
                u.first_name.unwrap_or_default(),
                u.last_name.unwrap_or_default(),
                u.username.unwrap_or_default(),
                u.phone.unwrap_or_default(),
                u.premium,
                u.verified,
                u.scam,
                u.fake,
            )
        } else {
            (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                false,
                false,
                false,
                false,
            )
        };
    Ok(AccountLiveProfile {
        user_id: uf.id,
        first_name,
        last_name,
        username,
        phone,
        about: uf.about.unwrap_or_default(),
        is_premium,
        is_verified,
        is_scam,
        is_fake,
        read_dates_private: uf.read_dates_private,
        contact_require_premium: uf.contact_require_premium,
        ttl_period_days: uf.ttl_period.map(|s| s / 86_400),
        personal_channel_id: uf.personal_channel_id,
        personal_channel_title,
        personal_channel_username,
        birthday: uf.birthday.map(|b| {
            let tl::enums::Birthday::Birthday(raw) = b;
            AccountBirthdayInfo {
                day: raw.day,
                month: raw.month,
                year: raw.year,
            }
        }),
        stars_balance: None,
        stars_active_subscriptions: None,
    })
}

/// 实时拉取账号在 Telegram 服务器的最新姓名、用户名、个人简介（Bio）与风控/会员状态（`users.getFullUser` + `payments.getStarsStatus`）。
pub async fn fetch_account_live_profile(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
) -> AppResult<AccountLiveProfile> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let res = match tokio::time::timeout(
        Duration::from_secs(15),
        lease.client().invoke(&tl::functions::users::GetFullUser {
            id: tl::enums::InputUser::UserSelf,
        }),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            return Err(AppError::bad_request(safe_invocation_error(&e)));
        }
        Err(_) => return Err(AppError::bad_request("读取账号实时资料超时")),
    };
    let mut profile = extract_account_live_profile(res)?;
    match tokio::time::timeout(
        Duration::from_secs(6),
        lease
            .client()
            .invoke(&tl::functions::payments::GetStarsStatus {
                ton: false,
                peer: tl::enums::InputPeer::PeerSelf,
            }),
    )
    .await
    {
        Ok(Ok(stars_status)) => {
            let (bal, subs) = extract_stars_status_summary(&stars_status);
            profile.stars_balance = Some(bal);
            profile.stars_active_subscriptions = Some(subs);
        }
        Ok(Err(e))
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_)) =>
        {
            lease.invalidate().await;
        }
        _ => {}
    }
    Ok(profile)
}

/// 校验单账号即时修改资料参数（姓名 ≤64 UTF-16、简介 ≤140 UTF-16 以兼容 Premium，用户名留空表示清除或 5–32 位有效 handle）。
pub(crate) fn validate_single_profile_patch(
    first_name: Option<&str>,
    last_name: Option<&str>,
    about: Option<&str>,
    username: Option<&str>,
) -> AppResult<(Option<String>, Option<String>, Option<String>, Option<String>)> {
    let fn_opt = match first_name {
        Some(s) => {
            let t = s.trim();
            if t.is_empty() {
                return Err(AppError::bad_request("名字（First Name）不能为空"));
            }
            if t.chars().any(char::is_control) {
                return Err(AppError::bad_request("名字不能包含换行或控制字符"));
            }
            if t.encode_utf16().count() > 64 {
                return Err(AppError::bad_request("名字长度不能超过 64 字符（按 Telegram UTF-16 计数）"));
            }
            Some(t.to_string())
        }
        None => None,
    };
    let ln_opt = match last_name {
        Some(s) => {
            let t = s.trim();
            if t.chars().any(char::is_control) {
                return Err(AppError::bad_request("姓氏不能包含换行或控制字符"));
            }
            if t.encode_utf16().count() > 64 {
                return Err(AppError::bad_request("姓氏长度不能超过 64 字符（按 Telegram UTF-16 计数）"));
            }
            Some(t.to_string())
        }
        None => None,
    };
    let about_opt = match about {
        Some(s) => {
            let t = s.trim();
            if t.chars().any(|c| c.is_control() && c != '\n' && c != '\r') {
                return Err(AppError::bad_request("个人简介不能包含非法控制字符"));
            }
            if t.encode_utf16().count() > 140 {
                return Err(AppError::bad_request(
                    "个人简介不能超过 140 字符（非会员上限 70 字符，按 Telegram UTF-16 计数）",
                ));
            }
            Some(t.to_string())
        }
        None => None,
    };
    let uname_opt = match username {
        Some(s) => {
            let clean = s.trim().trim_start_matches('@').trim();
            if clean.is_empty() {
                Some(String::new())
            } else {
                let valid = clean.len() >= 5
                    && clean.len() <= 32
                    && clean.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    && clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !clean.ends_with('_')
                    && !clean.contains("__");
                if !valid {
                    return Err(AppError::bad_request(
                        "用户名需为 5–32 位字母/数字/下划线，以字母开头且不能含连续或结尾下划线（留空可清除）",
                    ));
                }
                Some(clean.to_string())
            }
        }
        None => None,
    };
    if fn_opt.is_none() && ln_opt.is_none() && about_opt.is_none() && uname_opt.is_none() {
        return Err(AppError::bad_request("请至少修改姓名、简介或用户名中的一项"));
    }
    Ok((fn_opt, ln_opt, about_opt, uname_opt))
}

/// 从 `account.updateProfile` 返回的 `tl::enums::User` 提取完整姓名（防止仅改名或仅改姓时本地缓存丢失另一半）。
pub(crate) fn extract_full_name_from_tl_user(user: &tl::enums::User) -> Option<String> {
    let tl::enums::User::User(raw) = user else {
        return None;
    };
    let joined = [
        raw.first_name.as_deref().unwrap_or(""),
        raw.last_name.as_deref().unwrap_or(""),
    ]
    .into_iter()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

/// 单账号在线修改姓名/简介/用户名的分步执行结果（若前一步已落盘 Telegram 而后一步失败，仍上报已生效项供本地缓存同步）。
pub struct LiveProfileUpdateResult {
    pub updated: Vec<&'static str>,
    pub profile_applied: bool,
    pub username_applied: bool,
    pub resolved_full_name: Option<String>,
    pub error: Option<AppError>,
}

/// 在线即时更新单个 Telegram 账号的姓名、简介（`account.updateProfile`）与公开 `@username`（`account.updateUsername`），
/// 在多步并发失败场景下保留前序成功状态以避免本地账号库与 Telegram 远端状态漂移。
#[allow(clippy::too_many_arguments)]
pub async fn update_account_live_profile_detailed(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    first_name: Option<String>,
    last_name: Option<String>,
    about: Option<String>,
    username: Option<String>,
) -> AppResult<LiveProfileUpdateResult> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let mut out = LiveProfileUpdateResult {
        updated: Vec::new(),
        profile_applied: false,
        username_applied: false,
        resolved_full_name: None,
        error: None,
    };

    if first_name.is_some() || last_name.is_some() || about.is_some() {
        let req = tl::functions::account::UpdateProfile {
            first_name: first_name.clone(),
            last_name: last_name.clone(),
            about: about.clone(),
        };
        match tokio::time::timeout(Duration::from_secs(15), lease.client().invoke(&req)).await {
            Ok(Ok(tl_user)) => {
                out.profile_applied = true;
                if first_name.is_some() || last_name.is_some() {
                    out.updated.push("姓名");
                    out.resolved_full_name = extract_full_name_from_tl_user(&tl_user);
                }
                if about.is_some() {
                    out.updated.push("简介");
                }
            }
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                out.error = Some(AppError::bad_request(safe_invocation_error(&e)));
                return Ok(out);
            }
            Err(_) => {
                out.error = Some(AppError::bad_request("修改账号姓名/简介超时"));
                return Ok(out);
            }
        }
    }

    if let Some(uname) = username {
        if !out.updated.is_empty() {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        let req = tl::functions::account::UpdateUsername {
            username: uname.clone(),
        };
        match tokio::time::timeout(Duration::from_secs(15), lease.client().invoke(&req)).await {
            Ok(Ok(_)) => {
                out.username_applied = true;
                out.updated.push(if uname.is_empty() {
                    "已清除用户名"
                } else {
                    "用户名"
                });
            }
            Ok(Err(InvocationError::Rpc(ref rpc))) if rpc.name == "USERNAME_NOT_MODIFIED" => {
                out.username_applied = true;
                out.updated.push(if uname.is_empty() {
                    "已清除用户名"
                } else {
                    "用户名"
                });
            }
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                out.error = Some(AppError::bad_request(safe_invocation_error(&e)));
                return Ok(out);
            }
            Err(_) => {
                out.error = Some(AppError::bad_request("修改账号用户名超时"));
                return Ok(out);
            }
        }
    }

    Ok(out)
}

/// 在线即时更新单个 Telegram 账号的姓名、简介（`account.updateProfile`）与公开 `@username`（`account.updateUsername`）。
/// 返回 `(已更新字段中文标签列表, Telegram 确认后的完整姓名)`。
#[allow(dead_code, clippy::too_many_arguments)]
pub async fn update_account_live_profile(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    first_name: Option<String>,
    last_name: Option<String>,
    about: Option<String>,
    username: Option<String>,
) -> AppResult<(Vec<&'static str>, Option<String>)> {
    let res = update_account_live_profile_detailed(
        account,
        settings,
        history_pool,
        first_name,
        last_name,
        about,
        username,
    )
    .await?;
    if let Some(err) = res.error {
        return Err(err);
    }
    Ok((res.updated, res.resolved_full_name))
}

/// 判断 `account.setContentSettings` 错误是否属于 Telegram 官方地区限制（`SENSITIVE_CHANGE_FORBIDDEN`），
/// 仅该错误应温和跳过并继续执行后续加固步骤，避免网络异常或风控错误被误报为受地区限制。
pub(crate) fn is_sensitive_content_region_restricted(err_txt: &str) -> bool {
    err_txt
        .to_ascii_uppercase()
        .contains("SENSITIVE_CHANGE_FORBIDDEN")
}

/// 读取账号当前的 `GlobalPrivacySettings`（fail-closed：读取失败或超时直接返回错误，
/// 严禁以全 `false`/`None` 默认结构体覆盖线上已配置的 Stars 私聊收费、会员门禁与归档策略）。
async fn fetch_current_global_privacy_settings(
    lease: &AccountSessionLease,
) -> AppResult<tl::types::GlobalPrivacySettings> {
    match tokio::time::timeout(
        Duration::from_secs(15),
        lease
            .client()
            .invoke(&tl::functions::account::GetGlobalPrivacySettings {}),
    )
    .await
    {
        Ok(Ok(tl::enums::GlobalPrivacySettings::Settings(cur))) => Ok(cur),
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            Err(AppError::bad_request(format!(
                "读取当前全局隐私设置失败，已中止写入以防覆盖原有配置: {}",
                safe_invocation_error(&e)
            )))
        }
        Err(_) => Err(AppError::bad_request(
            "读取当前全局隐私设置超时，已中止写入以防覆盖原有配置",
        )),
    }
}

/// 校验账号生日合法性（支持公历月份与闰年 2 月 29 日检查，年份可选且限制在 1900–当前年份）。
pub(crate) fn validate_account_birthday(
    day: i32,
    month: i32,
    year: Option<i32>,
) -> AppResult<tl::types::Birthday> {
    use chrono::Datelike;
    if !(1..=12).contains(&month) {
        return Err(AppError::bad_request("生日月份需在 1–12 之间"));
    }
    let max_year = chrono::Utc::now().year().max(2025);
    if let Some(y) = year {
        if !(1900..=max_year).contains(&y) {
            return Err(AppError::bad_request(format!(
                "生日年份需在 1900–{max_year} 之间（或留空隐藏年份）"
            )));
        }
    }
    let is_leap = match year {
        Some(y) => (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0),
        None => true, // 隐藏年份时允许 2 月 29 日
    };
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => 31,
    };
    if !(1..=max_day).contains(&day) {
        return Err(AppError::bad_request(format!(
            "{month} 月的日期需在 1–{max_day} 之间"
        )));
    }
    Ok(tl::types::Birthday { day, month, year })
}

/// 在线设置或清除单个 Telegram 账号的个人生日（`account.updateBirthday`）。
pub async fn update_account_birthday(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    birthday: Option<tl::types::Birthday>,
) -> AppResult<&'static str> {
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let req = tl::functions::account::UpdateBirthday {
        birthday: birthday.clone().map(tl::enums::Birthday::Birthday),
    };
    match tokio::time::timeout(Duration::from_secs(15), lease.client().invoke(&req)).await {
        Ok(Ok(_)) => Ok(if birthday.is_some() {
            "生日"
        } else {
            "已清除生日"
        }),
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            Err(AppError::bad_request(safe_invocation_error(&e)))
        }
        Err(_) => Err(AppError::bad_request("更新账号生日超时")),
    }
}

/// 在线即时更换或清除单个 Telegram 账号的头像（支持先清空全部历史头像再上传新方形 JPEG）。
pub async fn update_account_live_avatar(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    avatar_jpeg: Option<Vec<u8>>,
    clear_old: bool,
) -> AppResult<(usize, bool)> {
    if avatar_jpeg.is_none() && !clear_old {
        return Err(AppError::bad_request("请上传新头像图片或选择清除历史头像"));
    }
    let lease = history_pool.acquire_task_session(account, settings).await?;
    let client = lease.client();
    let mut deleted_count = 0usize;

    if clear_old {
        let photos_enum = match tokio::time::timeout(
            Duration::from_secs(15),
            client.invoke(&tl::functions::photos::GetUserPhotos {
                user_id: tl::enums::InputUser::UserSelf,
                offset: 0,
                max_id: 0,
                limit: 100,
            }),
        )
        .await
        {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(safe_invocation_error(&e)));
            }
            Err(_) => return Err(AppError::bad_request("拉取历史头像列表超时")),
        };
        let raw_photos = match photos_enum {
            tl::enums::photos::Photos::Photos(p) => p.photos,
            tl::enums::photos::Photos::Slice(p) => p.photos,
        };
        let input_photos: Vec<tl::enums::InputPhoto> = raw_photos
            .into_iter()
            .filter_map(|p| match p {
                tl::enums::Photo::Photo(photo) => {
                    Some(tl::enums::InputPhoto::Photo(tl::types::InputPhoto {
                        id: photo.id,
                        access_hash: photo.access_hash,
                        file_reference: photo.file_reference,
                    }))
                }
                tl::enums::Photo::Empty(_) => None,
            })
            .collect();
        if !input_photos.is_empty() {
            deleted_count = input_photos.len();
            match tokio::time::timeout(
                Duration::from_secs(15),
                client.invoke(&tl::functions::photos::DeletePhotos { id: input_photos }),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    if is_auth_invalid_error(&e)
                        || is_account_frozen_error(&e)
                        || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                    {
                        lease.invalidate().await;
                    }
                    return Err(AppError::bad_request(safe_invocation_error(&e)));
                }
                Err(_) => return Err(AppError::bad_request("清理历史头像超时")),
            }
        }
    }

    let mut uploaded_new = false;
    if let Some(jpeg) = avatar_jpeg {
        if clear_old && deleted_count > 0 {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        let mut cursor = Cursor::new(jpeg.as_slice());
        let uploaded = match tokio::time::timeout(
            Duration::from_secs(30),
            client.upload_stream(&mut cursor, jpeg.len(), "avatar.jpg".to_string()),
        )
        .await
        {
            Ok(Ok(u)) => u,
            Ok(Err(e)) => {
                let inv = crate::telegram::broadcast_ops::unwrap_upload_stream_error(e);
                if is_auth_invalid_error(&inv)
                    || is_account_frozen_error(&inv)
                    || matches!(inv, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(format!(
                    "上传头像文件失败: {}",
                    safe_invocation_error(&inv)
                )));
            }
            Err(_) => return Err(AppError::bad_request("上传头像文件超时")),
        };
        match tokio::time::timeout(
            Duration::from_secs(20),
            client.invoke(&tl::functions::photos::UploadProfilePhoto {
                fallback: false,
                bot: None,
                file: Some(uploaded.raw),
                video: None,
                video_start_ts: None,
                video_emoji_markup: None,
            }),
        )
        .await
        {
            Ok(Ok(_)) => uploaded_new = true,
            Ok(Err(e)) => {
                if is_auth_invalid_error(&e)
                    || is_account_frozen_error(&e)
                    || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
                {
                    lease.invalidate().await;
                }
                return Err(AppError::bad_request(safe_invocation_error(&e)));
            }
            Err(_) => return Err(AppError::bad_request("设置新头像超时")),
        }
    }

    Ok((deleted_count, uploaded_new))
}

/// 构造 `account.updatePersonalChannel` 所需的 `InputChannel`（支持 Bot API `-100...` 或裸频道 ID；留空/0 表示解绑）。
pub(crate) fn build_personal_channel_input(
    channel_id: Option<i64>,
    access_hash: Option<i64>,
) -> AppResult<tl::enums::InputChannel> {
    let Some(gid) = channel_id.filter(|&v| v != 0) else {
        return Ok(tl::enums::InputChannel::Empty);
    };
    if gid == i64::MIN {
        return Err(AppError::bad_request("无效的频道 ID"));
    }
    let bare_id = if gid < 0 {
        let pid = grammers_session::types::PeerId::from_bot_api_dialog_id(gid)
            .ok_or_else(|| AppError::bad_request("无效的频道 ID"))?;
        if pid.kind() != grammers_session::types::PeerKind::Channel {
            return Err(AppError::bad_request("仅支持绑定公开广播频道，不能绑定普通群组"));
        }
        pid.bare_id()
            .ok_or_else(|| AppError::bad_request("无效的频道 ID"))?
    } else {
        gid
    };
    let ah = access_hash.ok_or_else(|| {
        AppError::bad_request("缺少频道访问凭据（access_hash），请先刷新该账号群组列表后重试")
    })?;
    Ok(tl::enums::InputChannel::Channel(tl::types::InputChannel {
        channel_id: bare_id,
        access_hash: ah,
    }))
}

/// 绑定或解绑账号个人主页资料卡展示的公开频道（`account.updatePersonalChannel`）。
pub async fn update_account_personal_channel(
    account: &AccountRecord,
    settings: &AppSettings,
    history_pool: &Arc<HistoryClientPool>,
    channel_id: Option<i64>,
    access_hash: Option<i64>,
) -> AppResult<bool> {
    let input_channel = build_personal_channel_input(channel_id, access_hash)?;
    let bound = !matches!(input_channel, tl::enums::InputChannel::Empty);
    let lease = history_pool.acquire_task_session(account, settings).await?;
    match tokio::time::timeout(
        Duration::from_secs(15),
        lease
            .client()
            .invoke(&tl::functions::account::UpdatePersonalChannel {
                channel: input_channel,
            }),
    )
    .await
    {
        Ok(Ok(_)) => Ok(bound),
        Ok(Err(e)) => {
            if is_auth_invalid_error(&e)
                || is_account_frozen_error(&e)
                || matches!(e, InvocationError::Dropped(_) | InvocationError::Transport(_))
            {
                lease.invalidate().await;
            }
            Err(AppError::bad_request(safe_invocation_error(&e)))
        }
        Err(_) => Err(AppError::bad_request("更新主页绑定频道超时")),
    }
}
