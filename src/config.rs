//! 全局配置加载、数据目录规划与上传路径沙箱校验模块。
//!
//! - 负责从环境变量读取监听地址、数据目录、`DATABASE_URL`、管理员凭据、JWT 密钥与上传体积上限；
//! - 自动初始化 `sessions/`、`uploads/`、`media_cache/` 子目录；
//! - 提供 [`resolve_safe_upload_path`] 及批量校验函数，防止通过任务配置注入目录穿越路径。

use std::path::{Path, PathBuf};

use rand::Rng;
use url::Url;

/// 服务端全局运行配置（从 `.env` 与进程环境变量解析）。
#[derive(Clone, Debug)]
pub struct AppConfig {
    /// HTTP 服务监听主机（默认 `0.0.0.0`）
    pub host: String,
    /// HTTP 服务监听端口（默认 `8080`）
    pub port: u16,
    /// 持久化数据根目录（存放数据库、协议号、上传素材及媒体缓存）
    pub data_dir: PathBuf,
    /// 可选外部 MySQL/MariaDB 连接串（如 `mysql://user:pass@127.0.0.1:3306/tg_panel`）。
    /// 未配置或以 `sqlite://` 开头时，自动使用 `DATA_DIR` 下的内置 SQLite。
    pub database_url: Option<String>,
    /// 管理员登录用户名
    pub admin_username: String,
    /// 管理员初始密码（首次登录或环境变量提供，在线改密后优先使用数据库哈希）
    pub admin_password: String,
    /// 是否仍在使用默认兜底密码 `admin123`
    pub is_default_password: bool,
    /// JWT 签名密钥（未配置时在 `DATA_DIR/.jwt_secret` 自动生成并持久化）
    pub jwt_secret: String,
    /// 登录会话有效期（小时，默认 168 小时即 7 天）
    pub session_ttl_hours: i64,
    /// 单次 HTTP 请求与文件上传最大体积（MB，默认 50 MB）
    pub upload_limit_mb: usize,
    /// 是否为登录 Cookie 开启 `Secure` 属性（仅 HTTPS 传输）
    pub cookie_secure: bool,
    /// 是否信任反向代理传入的 `X-Forwarded-For` / `X-Real-IP` 请求头（默认 `false`，防客户端伪造 IP 绕过限流）
    pub trust_proxy: bool,
}

impl AppConfig {
    /// 从 `.env` 与环境变量加载配置，并自动创建必需的持久化子目录。
    pub fn load() -> anyhow::Result<Self> {
        let _ = dotenvy::dotenv();

        let host = std::env::var("HOST")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_string());
        let port = std::env::var("PORT")
            .ok()
            .and_then(|v| v.trim().parse::<u16>().ok())
            .filter(|p| *p > 0)
            .unwrap_or(8080);

        let data_dir = match std::env::var("DATA_DIR") {
            Ok(v) if !v.trim().is_empty() => PathBuf::from(v.trim()),
            _ => {
                if Path::new("/.dockerenv").exists() || Path::new("/data").exists() {
                    PathBuf::from("/data")
                } else {
                    PathBuf::from("./data")
                }
            }
        };

        std::fs::create_dir_all(&data_dir)?;
        std::fs::create_dir_all(data_dir.join("sessions"))?;
        std::fs::create_dir_all(data_dir.join("manual_masters"))?;
        std::fs::create_dir_all(data_dir.join("uploads"))?;
        std::fs::create_dir_all(data_dir.join("media_cache"))?;
        std::fs::create_dir_all(data_dir.join("backups"))?;

        let admin_username = std::env::var("ADMIN_USERNAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "admin".to_string());

        let env_password = std::env::var("ADMIN_PASSWORD")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let admin_password = env_password
            .clone()
            .unwrap_or_else(|| "admin123".to_string());
        // 同时将未设置环境变量（回退 admin123）以及 compose/示例占位密码识别为默认弱口令
        let is_default_password = is_default_placeholder_password(env_password.as_deref());

        let jwt_secret = match std::env::var("JWT_SECRET") {
            Ok(v) if v.trim().chars().count() >= 16 => v.trim().to_string(),
            Ok(v) if !v.trim().is_empty() => {
                tracing::warn!(
                    "检测到环境变量 JWT_SECRET 长度不足 16 位（当前 {} 位），已忽略并改用持久化随机密钥",
                    v.trim().chars().count()
                );
                load_or_create_secret(&data_dir.join(".jwt_secret"))?
            }
            _ => load_or_create_secret(&data_dir.join(".jwt_secret"))?,
        };

        // 限制会话有效期与单次请求体上限在安全区间内，避免极端环境变量导致字节乘法或时间戳溢出
        let session_ttl_hours = std::env::var("SESSION_TTL_HOURS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(168)
            .clamp(1, 24 * 365);

        let upload_limit_mb = std::env::var("UPLOAD_LIMIT_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(50)
            .clamp(1, 2048);

        let cookie_secure = std::env::var("COOKIE_SECURE")
            .ok()
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);

        let trust_proxy = std::env::var("TRUST_PROXY")
            .ok()
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);

        let database_url = resolve_database_url_from_env()?;

        Ok(Self {
            host,
            port,
            data_dir,
            database_url,
            admin_username,
            admin_password,
            is_default_password,
            jwt_secret,
            session_ttl_hours,
            upload_limit_mb,
            cookie_secure,
            trust_proxy,
        })
    }

    /// 判断当前是否启用了外部 MySQL / MariaDB 后端。
    pub fn is_mysql(&self) -> bool {
        self.database_url
            .as_deref()
            .map(|u| {
                let low = u.trim().to_ascii_lowercase();
                low.starts_with("mysql://") || low.starts_with("mariadb://")
            })
            .unwrap_or(false)
    }

    /// 返回脱敏后的可读存储后端描述（绝不暴露数据库密码）。
    pub fn db_backend_label(&self) -> String {
        if let Some(ref raw) = self.database_url {
            if self.is_mysql() {
                return redact_mysql_url(raw);
            }
        }
        format!("SQLite · {}", self.db_path().display())
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    pub fn manual_masters_dir(&self) -> PathBuf {
        self.data_dir.join("manual_masters")
    }

    pub fn uploads_dir(&self) -> PathBuf {
        self.data_dir.join("uploads")
    }

    pub fn media_cache_dir(&self) -> PathBuf {
        self.data_dir.join("media_cache")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("tg_panel.sqlite3")
    }

    pub fn dedup_db_path(&self) -> PathBuf {
        self.data_dir.join("detection_sent.sqlite3")
    }

    pub fn logs_path(&self) -> PathBuf {
        self.data_dir.join("tasks.jsonl")
    }
}

/// 判断环境变量管理员密码是否仍为未修改的公开默认弱口令（未设置、`admin123` 或 compose 模板占位密码）。
pub fn is_default_placeholder_password(env_password: Option<&str>) -> bool {
    match env_password.map(str::trim) {
        None | Some("") => true,
        Some(pw) => matches!(pw, "admin123" | "change_me_strong_password"),
    }
}

/// 在 Unix 系统上将敏感密钥文件权限收敛为 `0600`（仅属主可读写），防止同宿主机其他用户读取。
#[cfg(unix)]
fn restrict_secret_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_secret_file_permissions(_path: &Path) {}

/// 以 `0600`（仅属主可读写，Unix）权限新建并写入单个敏感文件，避免文件在落盘瞬间以默认 `0644` 权限暴露给同宿主机其他用户。
pub(crate) fn write_private_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(data)?;
    f.flush()?;
    restrict_secret_file_permissions(path);
    Ok(())
}

/// 通过同目录临时文件 + 原子重命名安全落盘敏感文件或用户上传素材（Unix 下从创建伊始即为 `0600`，杜绝半写脏读与越权权限窗口）。
pub(crate) fn write_private_file_atomic(dest: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let base_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("asset");
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        base_name.trim_start_matches('.'),
        uuid::Uuid::new_v4().simple()
    ));
    if let Err(e) = write_private_file(&tmp, data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// 读取或原子生成 64 位十六进制持久化 JWT 签名密钥（拒绝符号链接，且 Unix 下从创建伊始即以 `0600` 权限写入，零明文暴露窗口）。
pub(crate) fn load_or_create_secret(path: &Path) -> anyhow::Result<String> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            anyhow::bail!(
                "JWT 密钥路径 {} 不能为符号链接，请清理异常链接后重启",
                path.display()
            );
        }
        if meta.file_type().is_file() {
            restrict_secret_file_permissions(path);
            let content = std::fs::read_to_string(path)?;
            let trimmed = content.trim();
            if trimmed.len() >= 32 {
                return Ok(trimmed.to_string());
            }
        }
    }
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    let secret = hex::encode(bytes);
    crate::telegram::account_ops::zeroize_slice(&mut bytes);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let base_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(".jwt_secret");
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        base_name.trim_start_matches('.'),
        uuid::Uuid::new_v4().simple()
    ));
    let write_res: std::io::Result<()> = (|| {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(secret.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    restrict_secret_file_permissions(&tmp);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(secret)
}

/// 预转义 `Url::set_username` / `Url::set_password` 不会自动转义的字面量 `%`，
/// 防止含 `%`（如 `Pass%20!`）的 MySQL 密码或用户名在解析连接串时被二次 URL 解码破坏。
pub(crate) fn escape_url_userinfo_percent(raw: &str) -> String {
    raw.replace('%', "%25")
}

/// 解析并校验环境变量中的数据库连接配置：
/// - 支持 `DATABASE_URL` / `MYSQL_URL`（`mysql://`、`mariadb://`，以及显式 `sqlite://` 回退内置 SQLite）；
/// - 支持拆分环境变量 `MYSQL_HOST` / `MYSQL_PORT` / `MYSQL_USER` / `MYSQL_PASSWORD` / `MYSQL_DATABASE`（支持 IPv6 字面量与特殊字符密码自动 URL 编码）；
/// - 若用户显式配置了无效协议、端口或主机，立即返回启动错误，避免静默回退到空 SQLite 库。
pub(crate) fn resolve_database_url_from_parts(
    database_url: Option<&str>,
    mysql_url: Option<&str>,
    mysql_host: Option<&str>,
    mysql_port: Option<&str>,
    mysql_user: Option<&str>,
    mysql_password: Option<&str>,
    mysql_database: Option<&str>,
) -> anyhow::Result<Option<String>> {
    for (name, raw_opt) in [("DATABASE_URL", database_url), ("MYSQL_URL", mysql_url)] {
        if let Some(raw) = raw_opt {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("sqlite://") {
                return Ok(None);
            }
            let normalized = if lower.starts_with("mariadb://") {
                format!("mysql://{}", &trimmed["mariadb://".len()..])
            } else if lower.starts_with("mysql://") {
                format!("mysql://{}", &trimmed["mysql://".len()..])
            } else {
                anyhow::bail!(
                    "{name} 协议不支持（仅支持 mysql://、mariadb://、sqlite:// 或留空使用内置 SQLite）"
                );
            };
            let parsed = Url::parse(&normalized)
                .map_err(|e| anyhow::anyhow!("{name} 连接串格式无效: {e}"))?;
            if parsed.host_str().unwrap_or("").is_empty() {
                anyhow::bail!("{name} 缺少有效的数据库主机名");
            }
            return Ok(Some(normalized));
        }
    }

    if let Some(host_raw) = mysql_host {
        let h = host_raw.trim();
        if !h.is_empty() {
            if h.chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '/' | '?' | '#'))
            {
                anyhow::bail!("MYSQL_HOST 格式无效，不能包含空白、控制字符或 @/?# 特殊字符");
            }
            let port_str = mysql_port
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("3306");
            let port: u16 = port_str
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| {
                    anyhow::anyhow!("MYSQL_PORT 无效（'{port_str}'），请提供 1–65535 范围内的端口号")
                })?;
            let user = mysql_user
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("root");
            let pass = mysql_password.unwrap_or_default();
            let db = mysql_database
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("tg_panel")
                .trim_start_matches('/');
            if db.is_empty()
                || db
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#'))
            {
                anyhow::bail!("MYSQL_DATABASE 名称无效（'{db}'），不能包含空白、控制字符或 /?# 特殊字符");
            }
            let host_formatted = if h.contains(':') && !h.starts_with('[') && !h.ends_with(']') {
                format!("[{h}]")
            } else {
                h.to_string()
            };
            let mut url = Url::parse(&format!("mysql://{host_formatted}:{port}/{db}"))
                .map_err(|e| anyhow::anyhow!("MYSQL_HOST / MYSQL_DATABASE 配置无效: {e}"))?;
            let encoded_user = escape_url_userinfo_percent(user);
            url.set_username(&encoded_user)
                .map_err(|_| anyhow::anyhow!("MYSQL_USER 格式无效"))?;
            if !pass.is_empty() {
                let encoded_pass = escape_url_userinfo_percent(pass);
                url.set_password(Some(&encoded_pass))
                    .map_err(|_| anyhow::anyhow!("MYSQL_PASSWORD 编码失败"))?;
            }
            return Ok(Some(url.to_string()));
        }
    }
    Ok(None)
}

fn resolve_database_url_from_env() -> anyhow::Result<Option<String>> {
    let database_url = std::env::var("DATABASE_URL").ok();
    let mysql_url = std::env::var("MYSQL_URL").ok();
    let mysql_host = std::env::var("MYSQL_HOST").ok();
    let mysql_port = std::env::var("MYSQL_PORT").ok();
    let mysql_user = std::env::var("MYSQL_USER").ok();
    let mysql_password = std::env::var("MYSQL_PASSWORD").ok();
    let mysql_database = std::env::var("MYSQL_DATABASE").ok();
    resolve_database_url_from_parts(
        database_url.as_deref(),
        mysql_url.as_deref(),
        mysql_host.as_deref(),
        mysql_port.as_deref(),
        mysql_user.as_deref(),
        mysql_password.as_deref(),
        mysql_database.as_deref(),
    )
}

pub fn redact_mysql_url(raw: &str) -> String {
    let normalized = if raw.trim().to_ascii_lowercase().starts_with("mariadb://") {
        format!("mysql://{}", &raw.trim()["mariadb://".len()..])
    } else {
        raw.trim().to_string()
    };
    if let Ok(u) = Url::parse(&normalized) {
        let host = u.host_str().unwrap_or("localhost");
        let port = u.port().unwrap_or(3306);
        let db = u.path().trim_start_matches('/');
        if db.is_empty() {
            return format!("MySQL · {host}:{port}");
        }
        return format!("MySQL · {host}:{port}/{db}");
    }
    "MySQL".to_string()
}

/// Strictly verify that a client-supplied upload asset path resolves inside `uploads_dir`.
/// Prevents path traversal or arbitrary local file reads via crafted task payloads.
pub fn resolve_safe_upload_path(
    uploads_dir: &Path,
    raw_path: &str,
) -> crate::error::AppResult<PathBuf> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(crate::error::AppError::bad_request("上传文件路径不能为空"));
    }
    if trimmed.contains('\0') {
        return Err(crate::error::AppError::bad_request("上传文件路径包含非法空字节"));
    }
    let _ = std::fs::create_dir_all(uploads_dir);
    let canon_dir = std::fs::canonicalize(uploads_dir).map_err(|e| {
        crate::error::AppError::internal(format!("无法定位上传目录: {e}"))
    })?;
    let candidate = Path::new(trimmed);
    let canon_file = std::fs::canonicalize(candidate).map_err(|_| {
        crate::error::AppError::bad_request("上传文件不存在或已被清理，请重新上传")
    })?;
    if !canon_file.starts_with(&canon_dir) || !canon_file.is_file() {
        return Err(crate::error::AppError::bad_request(
            "文件路径越界：仅允许使用系统上传目录内的素材文件",
        ));
    }
    Ok(canon_file)
}

pub fn validate_content_upload_paths(
    uploads_dir: &Path,
    content: &crate::models::BroadcastContent,
) -> crate::error::AppResult<()> {
    // 无论 content.kind 为何值，均统一校验全部非空本地上传路径字段，防止借非激活字段（如 kind="text" 夹带 image_path）绕过沙箱落库
    if content.image_paths.len() > 100 {
        return Err(crate::error::AppError::bad_request(
            "图片轮播池最多支持 100 张图片",
        ));
    }
    for p in &content.image_paths {
        if !p.trim().is_empty() {
            let _ = resolve_safe_upload_path(uploads_dir, p)?;
        }
    }
    if let Some(ref single) = content.image_path {
        if !single.trim().is_empty() {
            let _ = resolve_safe_upload_path(uploads_dir, single)?;
        }
    }
    if let Some(ref fp) = content.file_path {
        if !fp.trim().is_empty() {
            let _ = resolve_safe_upload_path(uploads_dir, fp)?;
        }
    }
    Ok(())
}

pub fn validate_profile_upload_paths(
    uploads_dir: &Path,
    plan: &crate::models::ProfilePlan,
) -> crate::error::AppResult<()> {
    if plan.avatar_paths.len() > 500 {
        return Err(crate::error::AppError::bad_request(
            "头像池最多支持 500 张图片",
        ));
    }
    for p in &plan.avatar_paths {
        if !p.trim().is_empty() {
            let _ = resolve_safe_upload_path(uploads_dir, p)?;
        }
    }
    if let Some(ref single) = plan.avatar_path {
        if !single.trim().is_empty() {
            let _ = resolve_safe_upload_path(uploads_dir, single)?;
        }
    }
    Ok(())
}
