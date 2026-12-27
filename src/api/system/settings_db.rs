//! 全局设置、代理测速、告警通知测试、MySQL 连通检测及 SQLite → MySQL 数据迁移接口。

use axum::Json;
use axum::extract::{Extension, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{AppSettings, ConnectionMode, ProxyConfig, ProxyType};
use crate::notify::{
    send_notification, translate_text_with_settings, validate_telegram_bot_token,
    validate_webhook_url,
};
use crate::storage::{MysqlTestResult, normalize_mysql_dsn, test_mysql_dsn};
use crate::telegram::proxy::{
    ProxyTestResult, global_proxy_from_settings, test_direct_connectivity, test_proxy_connectivity,
};

/// 按角色对全局设置做脱敏：
/// - 非 `admin` 角色屏蔽全局代理账密、Webhook/翻译上游地址、告警 Bot Token 与 API Key；
/// - `support` 客服角色额外屏蔽全局代理主机与端口，与账号代理脱敏保持一致。
pub fn redact_settings_for_role(mut settings: AppSettings, role: &str) -> AppSettings {
    if role != "admin" {
        settings.proxy_user.clear();
        settings.proxy_pass.clear();
        settings.notify_webhook_url.clear();
        settings.notify_tg_bot_token.clear();
        settings.notify_tg_chat_id.clear();
        settings.translate_api_url.clear();
        settings.translate_api_key.clear();
        settings.event_webhook_url.clear();
        settings.event_webhook_secret.clear();
        if role == "support" {
            settings.proxy_host.clear();
            settings.proxy_port = 0;
        }
    }
    settings
}

fn parse_strict_hhmm(raw: &str, err_msg: &str) -> AppResult<String> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() != 5
        || !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || bytes[2] != b':'
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return Err(AppError::bad_request(err_msg));
    }
    let t = chrono::NaiveTime::parse_from_str(s, "%H:%M")
        .map_err(|_| AppError::bad_request(err_msg))?;
    Ok(t.format("%H:%M").to_string())
}

fn webhook_replay_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// 读取全局设置（非超级管理员自动脱敏敏感代理账密与告警密钥）。
pub async fn get_settings(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<AppSettings>> {
    let settings = state.storage.get_settings()?;
    Ok(Json(redact_settings_for_role(settings, &principal.role)))
}

/// 若入参字段为纯 `*` 脱敏占位符（例如自动化脚本回传脱敏快照），回填数据库中已保存的真实密钥避免意外覆写损坏。
pub(crate) fn preserve_masked_secret_on_save(incoming: &mut String, persisted: &str) {
    let trimmed = incoming.trim();
    if !trimmed.is_empty() && trimmed.chars().all(|c| c == '*') {
        *incoming = persisted.to_string();
    }
}

/// 校验全局设置中的 Telegram 告警接收目标 Chat ID：
/// - 留空表示未配置；
/// - 支持非零数字 Chat ID（如 `-1001234567890` / `123456789`）或公开频道 `@username`；
/// - 支持可选论坛超级群子话题后缀 `#topic_id`（必须为正整数，拒绝 `#0`、`#abc` 或缺失主目标的 `#42`）。
pub(crate) fn validate_notify_tg_chat_id(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) || trimmed.chars().count() > 64
    {
        return Err(AppError::bad_request(
            "Telegram 告警 Chat ID 不能包含空格或控制字符，且长度不超过 64 字符",
        ));
    }
    let (base, topic_opt) = match trimmed.split_once('#') {
        Some((b, t)) => {
            if t.is_empty() || !t.bytes().all(|ch| ch.is_ascii_digit()) {
                return Err(AppError::bad_request(
                    "Telegram 告警论坛话题 ID 格式无效，请使用 -100...#正整数话题ID",
                ));
            }
            let tid = t.parse::<i64>().unwrap_or(0);
            if tid <= 0 {
                return Err(AppError::bad_request(
                    "Telegram 告警论坛话题 ID 必须为正整数（如 -1001234567890#42）",
                ));
            }
            (b, Some(tid))
        }
        None => (trimmed, None),
    };
    if base.is_empty() {
        return Err(AppError::bad_request(
            "Telegram 告警 Chat ID 缺少主群/频道标识（如 -1001234567890#42）",
        ));
    }
    let valid_base = if let Ok(num) = base.parse::<i64>() {
        num != 0 && num != i64::MIN
    } else if let Some(uname) = base.strip_prefix('@') {
        (3..=64).contains(&uname.len())
            && !crate::tasks::workers::is_telegram_reserved_path_segment(uname)
            && uname
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    } else {
        false
    };
    if !valid_base {
        return Err(AppError::bad_request(
            "Telegram 告警 Chat ID 格式无效（请填写非零数字 Chat ID 如 -100...、公开频道 @username，或带话题后缀 -100...#话题ID）",
        ));
    }
    Ok(match topic_opt {
        Some(tid) => format!("{base}#{tid}"),
        None => base.to_string(),
    })
}

/// 校验并归一化新号自动孵化标签与公开养号频道列表：
/// - 阻断孵化标签与毕业转正标签同名（忽略大小写与 `#`），防止账号每日重复毕业死循环；
/// - 拒绝私有邀请链接（`+hash` / `joinchat` / `addlist`）与保留路径，将公开频道链接统一归一化为 `@username` 并大小写无关去重。
pub(crate) fn validate_and_normalize_auto_nurture_settings(
    raw_nurture_tag: &str,
    raw_graduate_tag: &str,
    raw_channels: &[String],
) -> AppResult<(String, String, Vec<String>)> {
    let mut nurture_tag = raw_nurture_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if nurture_tag.is_empty() {
        nurture_tag = "孵化中".to_string();
    }
    let graduate_tag = raw_graduate_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !graduate_tag.is_empty() && nurture_tag.eq_ignore_ascii_case(&graduate_tag) {
        return Err(AppError::bad_request(
            "新号孵化标签与毕业转正标签不能相同，否则会导致账号每日重复毕业死循环",
        ));
    }

    let mut seen = std::collections::HashSet::new();
    let mut clean_channels = Vec::new();
    for raw in raw_channels {
        let s: String = raw
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(128)
            .collect::<String>()
            .trim()
            .to_string();
        if s.is_empty() {
            continue;
        }
        let lower = s.to_ascii_lowercase();
        if lower.contains("joinchat")
            || lower.contains("addlist")
            || lower.contains("t.me/+")
            || lower.contains("telegram.me/+")
            || lower.contains("tg://join")
            || lower.contains("tg://addlist")
            || s.starts_with('+')
        {
            return Err(AppError::bad_request(format!(
                "自动孵化养号频道仅支持公开频道 @username 或 t.me/公开名，不支持私有邀请或文件夹链接（{s}）"
            )));
        }
        let mut tail = s.as_str();
        for prefix in [
            "https://t.me/s/",
            "http://t.me/s/",
            "https://t.me/",
            "http://t.me/",
            "https://www.t.me/",
            "http://www.t.me/",
            "t.me/s/",
            "t.me/",
            "https://telegram.me/",
            "http://telegram.me/",
            "telegram.me/",
            "https://telegram.dog/",
            "telegram.dog/",
            "tg://resolve?domain=",
        ] {
            if tail.len() >= prefix.len() && tail[..prefix.len()].eq_ignore_ascii_case(prefix) {
                tail = &tail[prefix.len()..];
                break;
            }
        }
        let uname = tail
            .trim_start_matches('@')
            .split(['/', '?', '&', '#', ' '])
            .next()
            .unwrap_or("")
            .trim();
        let valid_uname = (4..=32).contains(&uname.len())
            && uname.as_bytes()[0].is_ascii_alphabetic()
            && uname
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !crate::tasks::workers::is_telegram_reserved_path_segment(uname);
        if !valid_uname {
            return Err(AppError::bad_request(format!(
                "自动孵化养号频道格式无效（{s}），请填写公开频道 @username 或 https://t.me/公开名"
            )));
        }
        if seen.insert(uname.to_ascii_lowercase()) {
            clean_channels.push(format!("@{uname}"));
            if clean_channels.len() >= 30 {
                break;
            }
        }
    }
    if clean_channels.is_empty() {
        clean_channels = vec!["@telegram".to_string(), "@durov".to_string()];
    }
    Ok((nurture_tag, graduate_tag, clean_channels))
}

pub async fn save_settings(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(mut settings): Json<AppSettings>,
) -> AppResult<Json<AppSettings>> {
    let prev = state.storage.get_settings()?;
    preserve_masked_secret_on_save(&mut settings.proxy_pass, &prev.proxy_pass);
    preserve_masked_secret_on_save(&mut settings.notify_webhook_url, &prev.notify_webhook_url);
    preserve_masked_secret_on_save(&mut settings.notify_tg_bot_token, &prev.notify_tg_bot_token);
    preserve_masked_secret_on_save(&mut settings.translate_api_key, &prev.translate_api_key);
    preserve_masked_secret_on_save(&mut settings.event_webhook_url, &prev.event_webhook_url);
    preserve_masked_secret_on_save(&mut settings.event_webhook_secret, &prev.event_webhook_secret);

    settings.proxy_mode = match settings.proxy_mode.trim().to_ascii_lowercase().as_str() {
        "" | "direct" => "direct".to_string(),
        "proxy" => "proxy".to_string(),
        _ => return Err(AppError::bad_request("全局代理模式仅支持 direct 或 proxy")),
    };
    settings.proxy_host = settings.proxy_host.trim().to_string();
    settings.proxy_user = settings.proxy_user.trim().to_string();
    if settings.proxy_host.chars().any(|c| c.is_control()) || settings.proxy_host.len() > 255 {
        return Err(AppError::bad_request(
            "全局代理地址不能包含换行或控制字符，且长度不超过 255 字符",
        ));
    }
    if settings.proxy_user.chars().any(|c| c.is_control())
        || settings.proxy_pass.chars().any(|c| c.is_control())
        || settings.proxy_user.len() > 512
        || settings.proxy_pass.len() > 512
    {
        return Err(AppError::bad_request(
            "全局代理用户名或密码不能包含换行或控制字符，且长度不超过 512 字节",
        ));
    }
    settings.notify_webhook_url = settings.notify_webhook_url.trim().to_string();
    settings.notify_tg_bot_token = settings.notify_tg_bot_token.trim().to_string();
    settings.notify_tg_chat_id = validate_notify_tg_chat_id(&settings.notify_tg_chat_id)?;
    settings.translate_provider = match settings.translate_provider.trim().to_ascii_lowercase().as_str() {
        "" | "openai" => "openai".to_string(),
        "deepl" => "deepl".to_string(),
        _ => return Err(AppError::bad_request("AI / 翻译引擎类型仅支持 openai 或 deepl")),
    };
    settings.translate_api_url = settings.translate_api_url.trim().to_string();
    settings.translate_api_key = settings.translate_api_key.trim().to_string();
    if settings.translate_api_key.chars().any(|c| c.is_control())
        || settings.translate_api_key.len() > 512
    {
        return Err(AppError::bad_request(
            "AI / 翻译 API Key 不能包含换行或控制字符，且长度不超过 512 字节",
        ));
    }
    settings.translate_model = settings.translate_model.trim().to_string();
    if settings.translate_model.chars().any(|c| c.is_control())
        || settings.translate_model.chars().count() > 128
    {
        return Err(AppError::bad_request(
            "AI / 翻译模型名不能包含控制字符且长度不超过 128 字符",
        ));
    }
    settings.translate_default_target = settings.translate_default_target.trim().to_string();
    if settings.translate_default_target.chars().any(|c| c.is_control())
        || settings.translate_default_target.chars().count() > 32
    {
        return Err(AppError::bad_request(
            "默认翻译目标语种标识不能包含控制字符且长度不超过 32 字符",
        ));
    }
    settings.username_suffix = match settings.username_suffix.trim().to_ascii_lowercase().as_str() {
        "" | "digits" => "digits".to_string(),
        "alnum" => "alnum".to_string(),
        _ => return Err(AppError::bad_request("随机用户名后缀类型仅支持 digits 或 alnum")),
    };
    if !(4..=32).contains(&settings.username_length) {
        return Err(AppError::bad_request("默认随机用户名长度需在 4–32 字符之间"));
    }
    settings.event_webhook_url = settings.event_webhook_url.trim().to_string();
    if settings.event_webhook_secret.chars().any(|c| c.is_control())
        || settings.event_webhook_secret.len() > 512
    {
        return Err(AppError::bad_request(
            "Webhook 签名密钥不能包含控制字符且长度不超过 512 字节",
        ));
    }
    if settings.notify_events.len() > 50 || settings.event_webhook_events.len() > 50 {
        return Err(AppError::bad_request("订阅事件类型数量不能超过 50 项"));
    }
    let mut seen_notify_ev = std::collections::HashSet::new();
    let mut clean_notify_ev = Vec::with_capacity(settings.notify_events.len());
    for ev in settings.notify_events {
        let trimmed = ev.trim().to_string();
        if trimmed.chars().any(|c| c.is_control()) || trimmed.chars().count() > 64 {
            return Err(AppError::bad_request("告警事件标识不能包含控制字符且长度不超过 64 字符"));
        }
        if !trimmed.is_empty() && seen_notify_ev.insert(trimmed.clone()) {
            clean_notify_ev.push(trimmed);
        }
    }
    settings.notify_events = clean_notify_ev;
    let mut seen_wh_ev = std::collections::HashSet::new();
    let mut clean_wh_ev = Vec::with_capacity(settings.event_webhook_events.len());
    for ev in settings.event_webhook_events {
        let trimmed = ev.trim().to_string();
        if trimmed.chars().any(|c| c.is_control()) || trimmed.chars().count() > 64 {
            return Err(AppError::bad_request("Webhook 事件标识不能包含控制字符且长度不超过 64 字符"));
        }
        if !trimmed.is_empty() && seen_wh_ev.insert(trimmed.clone()) {
            clean_wh_ev.push(trimmed);
        }
    }
    settings.event_webhook_events = clean_wh_ev;
    settings.auto_backup_time = settings.auto_backup_time.trim().to_string();
    settings.daily_digest_time = settings.daily_digest_time.trim().to_string();
    if settings.archive_exclusions.len() > 2_000 {
        return Err(AppError::bad_request("静音归档白名单最多保留 2000 条记录"));
    }
    if settings
        .archive_exclusions
        .iter()
        .any(|s| s.chars().count() > 128)
    {
        return Err(AppError::bad_request("静音归档白名单单条长度不能超过 128 字符"));
    }
    settings.archive_exclusions = settings
        .archive_exclusions
        .into_iter()
        .map(|s| {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect();

    // 保存前统一校验全局代理、Webhook SSRF 安全、Telegram Bot Token 格式及各任务默认参数边界
    let _ = global_proxy_from_settings(&settings)?;
    validate_webhook_url(&settings.notify_webhook_url)?;
    validate_telegram_bot_token(&settings.notify_tg_bot_token)?;
    if !settings.translate_api_url.trim().is_empty() {
        validate_webhook_url(&settings.translate_api_url)?;
    }
    if !settings.event_webhook_url.trim().is_empty() {
        validate_webhook_url(&settings.event_webhook_url)?;
    }
    if settings.auto_backup_enabled || !settings.auto_backup_time.is_empty() {
        settings.auto_backup_time = parse_strict_hhmm(
            &settings.auto_backup_time,
            "每日自动备份时间格式无效，请使用 HH:MM",
        )?;
    }
    if settings.auto_backup_keep == 0 || settings.auto_backup_keep > 30 {
        return Err(AppError::bad_request("本地滚动备份保留份数需在 1–30 份之间"));
    }
    if settings.daily_digest_enabled || !settings.daily_digest_time.is_empty() {
        settings.daily_digest_time = parse_strict_hhmm(
            &settings.daily_digest_time,
            "每日运营战报推送时间格式无效，请使用 HH:MM",
        )?;
    }
    if settings.global_daily_direct_limit > 100_000
        || settings.global_daily_broadcast_limit > 100_000
        || settings.global_daily_join_limit > 10_000
        || settings.global_daily_invite_limit > 10_000
    {
        return Err(AppError::bad_request("全局单号每日安全配额上限数值超出允许范围"));
    }
    if settings.new_account_protect_days > 365 {
        return Err(AppError::bad_request("新号孵化保护天数不能超过 365 天"));
    }
    let (clean_nurture_tag, clean_grad_tag, clean_nurture_channels) =
        validate_and_normalize_auto_nurture_settings(
            &settings.auto_nurture_tag,
            &settings.auto_nurture_graduate_tag,
            &settings.auto_nurture_channels,
        )?;
    settings.auto_nurture_tag = clean_nurture_tag;
    settings.auto_nurture_graduate_tag = clean_grad_tag;
    settings.auto_nurture_channels = clean_nurture_channels;
    settings.auto_nurture_graduate_days = settings.auto_nurture_graduate_days.clamp(1, 90);
    settings.auto_nurture_daily_time = settings.auto_nurture_daily_time.trim().to_string();
    if settings.auto_nurture_enabled || !settings.auto_nurture_daily_time.is_empty() {
        settings.auto_nurture_daily_time = parse_strict_hhmm(
            &settings.auto_nurture_daily_time,
            "新号自动孵化每日执行时间格式无效，请使用 HH:MM",
        )?;
    }
    if settings.proxy_patrol_interval_mins == 0 {
        settings.proxy_patrol_interval_mins = 60;
    } else if !(15..=1440).contains(&settings.proxy_patrol_interval_mins) {
        return Err(AppError::bad_request(
            "代理池定时巡检周期需在 15–1440 分钟之间",
        ));
    }
    if settings.proxy_failover_threshold == 0 {
        settings.proxy_failover_threshold = 2;
    } else if !(1..=5).contains(&settings.proxy_failover_threshold) {
        return Err(AppError::bad_request(
            "坏代理自动切换连续失败阈值需在 1–5 次之间",
        ));
    }
    if !(10..=100).contains(&settings.new_account_quota_percent) {
        return Err(AppError::bad_request("新号保护配额折算比例需在 10%–100% 之间"));
    }
    if settings.account_interval > 86_400
        || settings.group_interval > 86_400
        || !(1..=86_400).contains(&settings.send_interval)
        || settings.round_interval > 86_400
    {
        return Err(AppError::bad_request(
            "默认执行间隔设置超出允许范围（发送间隔 1–86400 秒，其余 0–86400 秒）",
        ));
    }
    if settings.send_rounds > 10_000 {
        return Err(AppError::bad_request("默认群发轮数上限为 10000 轮（0 表示无限循环）"));
    }
    if settings.media_cache_max_mb > 100_000 || settings.media_cache_max_days > 3650 {
        return Err(AppError::bad_request("媒体缓存容量/天数上限参数不合理"));
    }
    if let Some(mx) = settings.group_interval_max {
        if mx < settings.group_interval || mx > 86400 {
            return Err(AppError::bad_request("默认加群随机间隔上限必须不小于下限且不超过 86400 秒"));
        }
    }
    if let Some(mx) = settings.send_interval_max {
        if mx < settings.send_interval || mx > 86400 {
            return Err(AppError::bad_request("默认群发随机间隔上限必须不小于下限且不超过 86400 秒"));
        }
    }
    state.storage.save_settings(&settings)?;
    // 若全局代理配置发生变化，立即驱逐聊天连接池中所有“跟随全局”的账号，确保新代理即时生效
    let proxy_changed = prev.proxy_mode != settings.proxy_mode
        || prev.proxy_type != settings.proxy_type
        || prev.proxy_host != settings.proxy_host
        || prev.proxy_port != settings.proxy_port
        || prev.proxy_user != settings.proxy_user
        || prev.proxy_pass != settings.proxy_pass;
    if proxy_changed {
        if let Ok(accounts) = state.storage.list_accounts() {
            for acc in accounts {
                if acc.connection.mode == ConnectionMode::Global {
                    let _ = state.history_pool.evict(&acc.id).await;
                }
            }
        }
    }
    state.tasks.append_audit_log(
        "-",
        "修改全局设置",
        "成功",
        if proxy_changed {
            "已保存全局设置并同步重置全局代理连接池"
        } else {
            "已保存全局系统参数"
        },
        &principal.username,
    );
    Ok(Json(state.storage.get_settings()?))
}

#[derive(Debug, Deserialize)]
pub struct TestProxyReq {
    /// "direct" | "proxy" | "global"
    pub mode: String,
    #[serde(default)]
    pub proxy_type: ProxyType,
    #[serde(default)]
    pub addr: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// 可选持久化代理资产池节点 ID（由后端安全解析真实认证凭据进行连通性测速）
    #[serde(default)]
    pub proxy_id: Option<String>,
}

pub async fn test_proxy_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<TestProxyReq>,
) -> AppResult<Json<ProxyTestResult>> {
    match req.mode.trim().to_ascii_lowercase().as_str() {
        "direct" => Ok(Json(test_direct_connectivity().await)),
        "global" => {
            let settings = state.storage.get_settings()?;
            match global_proxy_from_settings(&settings)? {
                Some(cfg) => Ok(Json(test_proxy_connectivity(&cfg).await)),
                None => Ok(Json(test_direct_connectivity().await)),
            }
        }
        "proxy" => {
            let pool_id = req
                .proxy_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let cfg = if let Some(pid) = pool_id.as_deref() {
                let entry = state
                    .storage
                    .get_proxy_pool_entry(pid)?
                    .ok_or_else(|| AppError::not_found("所选代理资产池节点不存在或已被删除"))?;
                ProxyConfig {
                    proxy_type: entry.proxy_type,
                    addr: entry.addr.trim().to_string(),
                    port: entry.port,
                    username: entry.username.trim().to_string(),
                    password: entry.password,
                }
            } else {
                ProxyConfig {
                    proxy_type: req.proxy_type,
                    addr: req.addr.trim().to_string(),
                    port: req.port,
                    username: req.username.trim().to_string(),
                    password: req.password,
                }
            };
            let res = test_proxy_connectivity(&cfg).await;
            // 标签隔离主体仅执行只读连通性测速，禁止篡改全局共享代理池健康状态
            if !principal.is_account_scoped() {
                if let Some(pid) = pool_id.as_deref() {
                    let status = if res.ok { "ok" } else { "failed" };
                    let err = if res.ok {
                        String::new()
                    } else {
                        res.message.clone()
                    };
                    let _ = state
                        .storage
                        .update_proxy_pool_health(pid, status, res.latency_ms, &err);
                }
            }
            Ok(Json(res))
        }
        _ => Err(AppError::bad_request("不支持的连接测速模式")),
    }
}

// ---------- Message Templates & Spintax Preview ----------


/// 告警渠道测试请求体（Webhook / Telegram Bot）。
#[derive(Debug, Deserialize)]
pub struct TestNotifyReq {
    pub notify_webhook_url: Option<String>,
    pub notify_tg_bot_token: Option<String>,
    pub notify_tg_chat_id: Option<String>,
}

/// 将请求中的可选通知凭据应用到草稿设置：若传入脱敏占位符（纯 `*`），保留数据库已保存的真实密钥避免被覆盖。
pub(crate) fn apply_optional_notify_secret(target: &mut String, incoming: Option<String>) {
    if let Some(v) = incoming {
        let trimmed = v.trim();
        if trimmed.is_empty() || !trimmed.chars().all(|c| c == '*') {
            *target = v;
        }
    }
}

pub async fn test_notification(
    State(state): State<AppState>,
    Json(req): Json<TestNotifyReq>,
) -> AppResult<Json<serde_json::Value>> {
    let mut settings = state.storage.get_settings()?;
    apply_optional_notify_secret(&mut settings.notify_webhook_url, req.notify_webhook_url);
    apply_optional_notify_secret(&mut settings.notify_tg_bot_token, req.notify_tg_bot_token);
    if let Some(c) = req.notify_tg_chat_id {
        settings.notify_tg_chat_id = validate_notify_tg_chat_id(&c)?;
    }
    let msg = send_notification(
        &settings,
        "test",
        "告警推送通道测试",
        "这是一条来自 TG 运营控制台的测试通知，通道配置正常工作。",
    )
    .await?;
    Ok(Json(json!({ "ok": true, "message": msg })))
}

/// 立即生成并推送一份「每日运营战报」至已配置的 Webhook / Telegram Bot 渠道（支持传入页面草稿通道参数）。
pub async fn send_daily_digest_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<TestNotifyReq>,
) -> AppResult<Json<serde_json::Value>> {
    let mut settings = state.storage.get_settings()?;
    apply_optional_notify_secret(&mut settings.notify_webhook_url, req.notify_webhook_url);
    apply_optional_notify_secret(&mut settings.notify_tg_bot_token, req.notify_tg_bot_token);
    if let Some(c) = req.notify_tg_chat_id {
        settings.notify_tg_chat_id = validate_notify_tg_chat_id(&c)?;
    }
    let storage = state.storage.clone();
    let (title, body) = tokio::task::spawn_blocking(move || {
        crate::notify::build_daily_digest_report(&storage)
    })
    .await
    .map_err(|e| AppError::internal(format!("生成每日运营战报线程异常: {e}")))??;

    let msg = send_notification(&settings, "daily_digest", &title, &body).await?;
    state.tasks.append_audit_log(
        "-",
        "手动推送运营战报",
        "成功",
        &msg,
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "message": msg,
        "title": title,
        "preview": body,
    })))
}

#[derive(Debug, Deserialize)]
pub struct TestEventWebhookReq {
    pub event_webhook_url: Option<String>,
    pub event_webhook_secret: Option<String>,
}

/// 立即向配置的出站 JSON 业务事件 Webhook 发送一条带 HMAC-SHA256 签名的测试事件（供 n8n / ERP / 自建 CRM 联调验证）。
pub async fn test_event_webhook_handler(
    State(state): State<AppState>,
    Json(req): Json<TestEventWebhookReq>,
) -> AppResult<Json<serde_json::Value>> {
    let mut settings = state.storage.get_settings()?;
    apply_optional_notify_secret(&mut settings.event_webhook_url, req.event_webhook_url);
    apply_optional_notify_secret(&mut settings.event_webhook_secret, req.event_webhook_secret);
    let msg = crate::notify::send_business_event_webhook(
        &settings,
        "test",
        json!({
            "message": "TG-Hub 结构化 JSON 业务事件 Webhook 联调测试成功",
            "signed": !settings.event_webhook_secret.trim().is_empty(),
        }),
    )
    .await?;
    Ok(Json(json!({ "ok": true, "message": msg })))
}

/// 查询最近 50 条出站 JSON 业务事件 Webhook 投递流水（含 HTTP 状态码、耗时、错误信息与原始载荷）。
pub async fn list_event_webhook_logs() -> AppResult<Json<Vec<crate::notify::WebhookDeliveryRecord>>> {
    Ok(Json(crate::notify::list_webhook_deliveries()))
}

/// 一键重放指定的历史出站 JSON 业务事件至当前配置的 Webhook URL，并写入操作人审计日志。
pub async fn replay_event_webhook_log(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let rec = crate::notify::get_webhook_delivery(&id)
        .ok_or_else(|| AppError::not_found("该 Webhook 投递记录不存在或已过期滚动清除"))?;
    let event_name = rec.event.clone();
    let settings = state.storage.get_settings()?;
    let msg = crate::notify::send_business_event_webhook(&settings, &rec.event, rec.data).await?;
    if !rec.ok {
        crate::notify::mark_webhook_delivery_replayed(&id);
    }
    state.tasks.append_audit_log(
        "-",
        "重放业务事件 Webhook",
        "成功",
        &format!("事件 {event_name} ({id}) -> {msg}"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "message": msg })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ReplayFailedWebhookLogsReq {
    #[serde(default)]
    pub ids: Vec<String>,
}

/// 批量按时间先后顺序重放所有（或指定 ID 列表中的）待补发失败 Webhook 事件；若连续失败 3 次自动熔断止损。
pub async fn replay_failed_event_webhook_logs(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    req: Option<Json<ReplayFailedWebhookLogsReq>>,
) -> AppResult<Json<serde_json::Value>> {
    let raw_ids = req.map(|Json(body)| body.ids).unwrap_or_default();
    let raw_non_empty = !raw_ids.is_empty();
    if raw_ids.len() > 200 {
        return Err(AppError::bad_request("单次最多指定 200 条 Webhook 记录执行批量重放"));
    }
    let filter_ids: Vec<String> = raw_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_non_empty && filter_ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的待补发 Webhook 记录 ID"));
    }
    let settings = state.storage.get_settings()?;
    let url = settings.event_webhook_url.trim();
    if url.is_empty() {
        return Err(AppError::bad_request(
            "请先配置并保存外部业务事件 Webhook URL 后再执行批量重放",
        ));
    }
    validate_webhook_url(url)?;

    let _replay_guard = webhook_replay_lock().try_lock().map_err(|_| {
        AppError::conflict("已有 Webhook 批量重放任务正在执行，请等待完成后再试")
    })?;

    let snapshot = crate::notify::list_webhook_deliveries();
    let candidates =
        crate::notify::select_failed_webhook_deliveries_for_replay(&snapshot, &filter_ids);
    if candidates.is_empty() {
        return Ok(Json(json!({
            "ok": true,
            "attempted": 0,
            "succeeded": 0,
            "failed": 0,
            "aborted": false,
            "remaining": 0,
            "message": "当前没有待补发的失败 Webhook 记录",
        })));
    }

    let total = candidates.len();
    let mut attempted = 0usize;
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut consecutive_failures = 0usize;
    let mut aborted = false;
    let mut shutdown_aborted = false;
    let mut remaining = 0usize;
    let mut first_error: Option<String> = None;

    for (idx, rec) in candidates.into_iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            aborted = true;
            shutdown_aborted = true;
            remaining = total.saturating_sub(idx);
            break;
        }
        attempted += 1;
        let send_res = tokio::select! {
            biased;
            _ = state.shutdown_cancel.cancelled() => {
                aborted = true;
                shutdown_aborted = true;
                remaining = total.saturating_sub(idx);
                attempted = attempted.saturating_sub(1);
                break;
            }
            res = crate::notify::send_business_event_webhook(&settings, &rec.event, rec.data) => res,
        };
        match send_res {
            Ok(_) => {
                crate::notify::mark_webhook_delivery_replayed(&rec.id);
                succeeded += 1;
                consecutive_failures = 0;
            }
            Err(e) => {
                failed += 1;
                consecutive_failures += 1;
                if first_error.is_none() {
                    first_error = Some(e.to_string());
                }
                if consecutive_failures >= 3 && idx + 1 < total {
                    aborted = true;
                    remaining = total - (idx + 1);
                    break;
                }
            }
        }
    }

    let message = if shutdown_aborted {
        format!(
            "服务正在关闭，已中止剩余 Webhook 重放（已补发 {succeeded} 条，失败 {failed} 条，未重放 {remaining} 条）"
        )
    } else if aborted {
        format!(
            "已补发 {succeeded} 条，连续失败 {consecutive_failures} 次触发熔断止损（失败 {failed} 条，未重放 {remaining} 条）：{}",
            first_error.as_deref().unwrap_or("接收端不可达")
        )
    } else if failed > 0 {
        format!(
            "批量重放完成：成功 {succeeded} 条，失败 {failed} 条（首个错误：{}）",
            first_error.as_deref().unwrap_or("未知错误")
        )
    } else {
        format!("批量重放成功：已按原时间顺序补发全部 {succeeded} 条失败事件")
    };

    state.tasks.append_audit_log(
        "-",
        "批量重放失败 Webhook",
        if failed == 0 { "成功" } else { "部分失败" },
        &message,
        &principal.username,
    );

    Ok(Json(json!({
        "ok": failed == 0 && !aborted,
        "attempted": attempted,
        "succeeded": succeeded,
        "failed": failed,
        "aborted": aborted,
        "remaining": remaining,
        "message": message,
    })))
}

/// 清空内存中保留的出站 JSON 业务事件投递流水，并写入操作人审计日志。
pub async fn clear_event_webhook_logs(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let cleared = crate::notify::clear_webhook_deliveries();
    state.tasks.append_audit_log(
        "-",
        "清空 Webhook 投递流水",
        "成功",
        &format!("已清空 {cleared} 条出站事件投递记录"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "cleared": cleared,
    })))
}

#[derive(Debug, Deserialize)]
pub struct TestTranslateReq {
    pub translate_provider: Option<String>,
    pub translate_api_url: Option<String>,
    pub translate_api_key: Option<String>,
    pub translate_model: Option<String>,
    pub target_lang: Option<String>,
    pub sample_text: Option<String>,
}

/// 管理员在线测试翻译引擎连通性与输出质量（支持直接传入未保存的草稿参数测试）。
pub async fn test_translate_handler(
    State(state): State<AppState>,
    Json(req): Json<TestTranslateReq>,
) -> AppResult<Json<serde_json::Value>> {
    let mut settings = state.storage.get_settings()?;
    if let Some(p) = req.translate_provider {
        settings.translate_provider = match p.trim().to_ascii_lowercase().as_str() {
            "" | "openai" => "openai".to_string(),
            "deepl" => "deepl".to_string(),
            _ => return Err(AppError::bad_request("AI / 翻译引擎类型仅支持 openai 或 deepl")),
        };
    }
    if let Some(u) = req.translate_api_url {
        settings.translate_api_url = u.trim().to_string();
    }
    apply_optional_notify_secret(&mut settings.translate_api_key, req.translate_api_key);
    settings.translate_api_key = settings.translate_api_key.trim().to_string();
    if settings.translate_api_key.chars().any(|c| c.is_control())
        || settings.translate_api_key.len() > 512
    {
        return Err(AppError::bad_request(
            "AI / 翻译 API Key 不能包含换行或控制字符，且长度不超过 512 字节",
        ));
    }
    if let Some(m) = req.translate_model {
        let model = m.trim().to_string();
        if model.chars().any(|c| c.is_control()) || model.chars().count() > 128 {
            return Err(AppError::bad_request(
                "AI / 翻译模型名不能包含控制字符且长度不超过 128 字符",
            ));
        }
        settings.translate_model = model;
    }
    let sample = req
        .sample_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Hello, how much is the monthly plan?");
    if sample.chars().count() > 2000 {
        return Err(AppError::bad_request("测试翻译示例文本不能超过 2000 字符"));
    }
    let target = req
        .target_lang
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("zh-CN");
    if target.chars().any(|c| c.is_control()) || target.chars().count() > 32 {
        return Err(AppError::bad_request("目标语种标识不能包含控制字符且长度不超过 32 字符"));
    }
    let translated = translate_text_with_settings(&settings, sample, target).await?;
    Ok(Json(json!({
        "ok": true,
        "translated": translated,
        "message": format!("翻译连通正常：{translated}"),
    })))
}

/// MySQL / MariaDB 连通性测试与一键 SQLite 迁移接口。
#[derive(Debug, Deserialize)]
pub struct TestMysqlReq {
    #[serde(default)]
    pub dsn: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_mysql_port")]
    pub port: u16,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub database: String,
}

fn default_mysql_port() -> u16 {
    3306
}

pub(crate) fn build_dsn_from_test_req(req: &TestMysqlReq) -> AppResult<String> {
    if !req.dsn.trim().is_empty() {
        return normalize_mysql_dsn(&req.dsn);
    }
    let host = req.host.trim();
    if host.is_empty() {
        return Err(AppError::bad_request("请填写 MySQL 主机地址或完整连接串"));
    }
    if host
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '/' | '?' | '#'))
    {
        return Err(AppError::bad_request(
            "MySQL 主机地址不能包含空白、控制字符或 @/?# 特殊字符",
        ));
    }
    let port = if req.port == 0 { 3306 } else { req.port };
    let user = if req.user.trim().is_empty() {
        "root"
    } else {
        req.user.trim()
    };
    let db = req.database.trim().trim_start_matches('/');
    if db
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#'))
    {
        return Err(AppError::bad_request(
            "MySQL 数据库名称不能包含空白、控制字符或 /?# 特殊字符",
        ));
    }
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let base = if db.is_empty() {
        format!("mysql://{host_part}:{port}")
    } else {
        format!("mysql://{host_part}:{port}/{db}")
    };
    let mut u = url::Url::parse(&base)
        .map_err(|e| AppError::bad_request(format!("MySQL 主机或数据库名格式无效: {e}")))?;
    let encoded_user = crate::config::escape_url_userinfo_percent(user);
    let _ = u.set_username(&encoded_user);
    if !req.password.is_empty() {
        let encoded_pass = crate::config::escape_url_userinfo_percent(&req.password);
        let _ = u.set_password(Some(&encoded_pass));
    }
    Ok(u.to_string())
}

pub async fn test_mysql_handler(
    Json(req): Json<TestMysqlReq>,
) -> AppResult<Json<MysqlTestResult>> {
    let dsn = build_dsn_from_test_req(&req)?;
    let res = tokio::task::spawn_blocking(move || test_mysql_dsn(&dsn))
        .await
        .map_err(|e| AppError::internal(format!("MySQL 测试线程异常: {e}")))??;
    Ok(Json(res))
}

pub async fn migrate_from_sqlite_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    if !state.storage.is_mysql() {
        return Err(AppError::bad_request(
            "当前运行在 SQLite 模式下，请先通过 DATABASE_URL 切换到 MySQL 启动后再执行迁移",
        ));
    }
    let storage = state.storage.clone();
    let db_path = state.config.db_path();
    let dedup_path = state.config.dedup_db_path();
    let logs_path = state.config.logs_path();
    let uploads_dir = state.config.uploads_dir();
    let admin_username = state.config.admin_username.clone();

    let report = tokio::task::spawn_blocking(move || {
        let _guard = crate::api::system::logs_backup::backup_io_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        storage.migrate_from_sqlite_for_admin_with_uploads(
            &db_path,
            &dedup_path,
            &logs_path,
            &admin_username,
            Some(&uploads_dir),
        )
    })
    .await
    .map_err(|e| AppError::internal(format!("SQLite 迁移线程异常: {e}")))??;

    // 迁移会批量覆盖账号连接与全局设置，安全逐出聊天连接池全部旧会话避免残留失效代理或旧凭据
    if let Ok(accounts) = state.storage.list_accounts() {
        for acc in accounts {
            let _ = state.history_pool.evict(&acc.id).await;
        }
    }
    if report.managed_bots > 0 {
        let st_rec = state.storage.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::telegram::bot_ops::BotRunnerManager::global().reconcile_with_storage(&st_rec);
        })
        .await;
    }

    let mut bot_parts: Vec<String> = Vec::new();
    if report.account_roles > 0 {
        bot_parts.push(format!("账号角色 {} 个", report.account_roles));
    }
    if report.role_digest_drafts > 0 {
        bot_parts.push(format!("日报草稿 {} 条", report.role_digest_drafts));
    }
    if report.managed_bots > 0 {
        bot_parts.push(format!("托管 Bot {} 个", report.managed_bots));
    }
    if report.bot_subscribers > 0 {
        bot_parts.push(format!("Bot 订阅者 {} 条", report.bot_subscribers));
    }
    if report.bot_chat_messages > 0 {
        bot_parts.push(format!("Bot 客服消息 {} 条", report.bot_chat_messages));
    }
    if report.lead_timeline_events > 0 {
        bot_parts.push(format!("跟进轨迹 {} 条", report.lead_timeline_events));
    }
    if report.pending_bot_auto_deletes > 0 {
        bot_parts.push(format!("Bot 待自毁 {} 条", report.pending_bot_auto_deletes));
    }
    let bot_suffix = if bot_parts.is_empty() {
        String::new()
    } else {
        format!("、{}", bot_parts.join("、"))
    };
    let msg = format!(
        "迁移完成：账号 {} 条、群缓存 {} 条、群资产标注 {} 条、模板 {} 条、目标组 {} 条、搬运预设 {} 条、定时任务 {} 条、自动回复规则 {} 条、知识库 {} 条、API Key {} 个、团队子账号 {} 个、任务 {} 条（明细 {} 条）、防重记录 {} 条、线索池 {} 条、会话备注 {} 条、代理池 {} 条、待自毁队列 {} 条{bot_suffix}、日志 {} 条",
        report.accounts,
        report.joined_groups_caches,
        report.group_annotations,
        report.templates,
        report.target_presets,
        report.relay_presets,
        report.scheduled_jobs,
        report.auto_reply_rules,
        report.knowledge_base,
        report.api_keys,
        report.panel_users,
        report.tasks,
        report.task_items,
        report.dedup_entries,
        report.lead_pool,
        report.dialog_notes,
        report.proxy_pool,
        report.pending_auto_deletes,
        report.logs
    );
    state.tasks.append_audit_log(
        "-",
        "SQLite 迁移至 MySQL",
        "成功",
        &msg,
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "report": report,
        "message": msg,
    })))
}
