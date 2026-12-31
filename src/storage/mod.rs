//! 双引擎存储抽象层 [`Storage`]（透明切换内置 SQLite 与外部 MySQL / MariaDB）。
//!
//! - 对外提供完全一致的账号、群组缓存、任务/明细、私信防重账本、日志、模板、预设与定时计划接口；
//! - 负责跨引擎数据迁移（SQLite → MySQL 幂等导入）与跨引擎 ZIP 备份/恢复（兼容 SQLite 文件备份与 MySQL JSON 快照）；
//! - 提供媒体缓存 / 上传目录磁盘占用统计、清理及 CSV 导出格式化工具。

mod mysql_store;
mod omni_store;
mod sqlite_store;

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{Duration as ChronoDuration, Local};
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;

use crate::config::AppConfig;
use crate::error::{AppError, AppResult};
use crate::models::{
    AccountDailyQuotaSummary, AccountRecord, AccountStatRow, ApiKeyRecord, AppSettings,
    AutoReplyRule, ConnectionMode, DailyQuotaKind, DailyQuotaRow, DailyStatPoint,
    DeadGroupDiagnostic, DedupEntry, DialogNoteRecord, FailureReasonRow, JoinedGroupInfo,
    KnowledgeBaseEntry, LeadFunnelStats, LeadPoolEntry, LogEntry, MessageTemplate, OpBreakdownRow,
    OperatorWorkloadRow, PanelUser, ProxyOverloadRow, ProxyPoolEntry, ScheduledJob, SourceRoiRow,
    StorageUsageStats, TagHealthRow, TargetPreset, TaskItemRecord, TaskKind, TaskRecord,
    effective_account_daily_limit, is_account_new_protected,
};

pub use mysql_store::{normalize_mysql_dsn, test_mysql_dsn};
use mysql_store::MysqlStore;
pub(crate) use sqlite_store::SqliteStore;

/// 转义 SQL `LIKE` 通配符（配合 `ESCAPE '!'`，在 SQLite 与 MySQL 任意 SQL 模式下行为 100% 一致），
/// 避免搜索含下划线 `_` 的 Telegram 用户名（如 `vip_alice`）或百分号 `%` 时触发模糊通配误匹配。
pub(crate) fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    out.push('%');
    for ch in raw.chars() {
        if matches!(ch, '!' | '%' | '_') {
            out.push('!');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MysqlTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub server_version: String,
    pub database: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SqliteMigrationReport {
    pub settings: usize,
    pub accounts: usize,
    pub joined_groups_caches: usize,
    pub templates: usize,
    pub target_presets: usize,
    pub scheduled_jobs: usize,
    #[serde(default)]
    pub auto_reply_rules: usize,
    #[serde(default)]
    pub panel_users: usize,
    pub tasks: usize,
    pub task_items: usize,
    pub dedup_entries: usize,
    pub logs: usize,
    #[serde(default)]
    pub lead_pool: usize,
    #[serde(default)]
    pub dialog_notes: usize,
    #[serde(default)]
    pub proxy_pool: usize,
    #[serde(default)]
    pub knowledge_base: usize,
    #[serde(default)]
    pub api_keys: usize,
    #[serde(default)]
    pub relay_presets: usize,
    #[serde(default)]
    pub group_annotations: usize,
    #[serde(default)]
    pub daily_quotas: usize,
    #[serde(default)]
    pub auto_reply_cooldowns: usize,
    #[serde(default)]
    pub pending_auto_deletes: usize,
    #[serde(default)]
    pub pending_bot_auto_deletes: usize,
    #[serde(default)]
    pub managed_bots: usize,
    #[serde(default)]
    pub bot_subscribers: usize,
    #[serde(default)]
    pub account_roles: usize,
    #[serde(default)]
    pub role_digest_drafts: usize,
    #[serde(default)]
    pub bot_chat_messages: usize,
    #[serde(default)]
    pub lead_timeline_events: usize,
    #[serde(default)]
    pub omni_inboxes: usize,
    #[serde(default)]
    pub omni_conversations: usize,
    #[serde(default)]
    pub omni_messages: usize,
    #[serde(default)]
    pub phone_resolve_results: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupRestoreReport {
    pub source_format: String,
    pub settings: usize,
    pub templates: usize,
    pub target_presets: usize,
    pub scheduled_jobs: usize,
    #[serde(default)]
    pub auto_reply_rules: usize,
    #[serde(default)]
    pub panel_users: usize,
    pub dedup_entries: usize,
    #[serde(default)]
    pub daily_quotas: usize,
    #[serde(default)]
    pub lead_pool: usize,
    #[serde(default)]
    pub dialog_notes: usize,
    #[serde(default)]
    pub proxy_pool: usize,
    #[serde(default)]
    pub knowledge_base: usize,
    #[serde(default)]
    pub api_keys: usize,
    #[serde(default)]
    pub relay_presets: usize,
    #[serde(default)]
    pub group_annotations: usize,
    #[serde(default)]
    pub pending_auto_deletes: usize,
    #[serde(default)]
    pub pending_bot_auto_deletes: usize,
    #[serde(default)]
    pub managed_bots: usize,
    #[serde(default)]
    pub bot_subscribers: usize,
    #[serde(default)]
    pub account_roles: usize,
    #[serde(default)]
    pub role_digest_drafts: usize,
    #[serde(default)]
    pub bot_chat_messages: usize,
    #[serde(default)]
    pub lead_timeline_events: usize,
    #[serde(default)]
    pub omni_inboxes: usize,
    #[serde(default)]
    pub omni_conversations: usize,
    #[serde(default)]
    pub omni_messages: usize,
    #[serde(default)]
    pub phone_resolve_results: usize,
}

/// 数据库在线整理与碎片压缩报告（SQLite 执行 WAL 截断 + VACUUM + optimize；MySQL 执行核心表 ANALYZE TABLE）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DbCompactReport {
    pub backend: String,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub reclaimed_bytes: u64,
    pub freelist_pages_before: u64,
    pub freelist_pages_after: u64,
    pub tables_optimized: usize,
    pub message: String,
}

/// 备份 ZIP 恢复前只读体检报告（预览格式、导出时间及各业务表条目数量，不改动实时数据库）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupInspectReport {
    pub source_format: String,
    pub exported_at: String,
    pub file_count: usize,
    pub total_uncompressed_bytes: u64,
    pub has_settings: bool,
    pub accounts: usize,
    pub templates: usize,
    pub target_presets: usize,
    pub relay_presets: usize,
    pub group_annotations: usize,
    #[serde(default)]
    pub account_roles: usize,
    pub scheduled_jobs: usize,
    pub auto_reply_rules: usize,
    pub knowledge_base: usize,
    pub api_keys: usize,
    pub panel_users: usize,
    pub dedup_entries: usize,
    pub daily_quotas: usize,
    pub lead_pool: usize,
    pub dialog_notes: usize,
    pub proxy_pool: usize,
    pub pending_auto_deletes: usize,
    #[serde(default)]
    pub pending_bot_auto_deletes: usize,
    #[serde(default)]
    pub managed_bots: usize,
    #[serde(default)]
    pub bot_subscribers: usize,
    #[serde(default)]
    pub role_digest_drafts: usize,
    #[serde(default)]
    pub bot_chat_messages: usize,
    #[serde(default)]
    pub lead_timeline_events: usize,
    #[serde(default)]
    pub omni_inboxes: usize,
    #[serde(default)]
    pub omni_conversations: usize,
    #[serde(default)]
    pub omni_messages: usize,
    #[serde(default)]
    pub phone_resolve_results: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiKeyBackupRecord {
    id: String,
    name: String,
    key_prefix: String,
    key_hash: String,
    role: String,
    #[serde(default)]
    allowed_tags: Vec<String>,
    enabled: bool,
    #[serde(default)]
    last_used_at: String,
    created_at: String,
}

impl From<&ApiKeyRecord> for ApiKeyBackupRecord {
    fn from(k: &ApiKeyRecord) -> Self {
        Self {
            id: k.id.clone(),
            name: k.name.clone(),
            key_prefix: k.key_prefix.clone(),
            key_hash: k.key_hash.clone(),
            role: k.role.clone(),
            allowed_tags: k.allowed_tags.clone(),
            enabled: k.enabled,
            last_used_at: k.last_used_at.clone(),
            created_at: k.created_at.clone(),
        }
    }
}

impl From<ApiKeyBackupRecord> for ApiKeyRecord {
    fn from(r: ApiKeyBackupRecord) -> Self {
        Self {
            id: r.id,
            name: r.name,
            key_prefix: r.key_prefix,
            key_hash: r.key_hash,
            role: r.role,
            allowed_tags: r.allowed_tags,
            enabled: r.enabled,
            last_used_at: r.last_used_at,
            created_at: r.created_at,
        }
    }
}

/// 仅供整库备份 ZIP 序列化使用的团队子账号快照结构（包含密码哈希与令牌版本，区别于对外 HTTP API 的脱敏 [`PanelUser`]）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PanelUserBackupRecord {
    id: String,
    username: String,
    password_hash: String,
    role: String,
    enabled: bool,
    remark: String,
    #[serde(default = "default_backup_token_ver")]
    token_version: i64,
    #[serde(default)]
    allowed_tags: Vec<String>,
    created_at: String,
    updated_at: String,
}

fn default_backup_token_ver() -> i64 {
    1
}

impl From<&PanelUser> for PanelUserBackupRecord {
    fn from(u: &PanelUser) -> Self {
        Self {
            id: u.id.clone(),
            username: u.username.clone(),
            password_hash: u.password_hash.clone(),
            role: u.role.clone(),
            enabled: u.enabled,
            remark: u.remark.clone(),
            token_version: u.token_version.max(1),
            allowed_tags: u.allowed_tags.clone(),
            created_at: u.created_at.clone(),
            updated_at: u.updated_at.clone(),
        }
    }
}

impl From<PanelUserBackupRecord> for PanelUser {
    fn from(r: PanelUserBackupRecord) -> Self {
        Self {
            id: r.id,
            username: r.username,
            password_hash: r.password_hash,
            role: r.role,
            enabled: r.enabled,
            remark: r.remark,
            token_version: r.token_version.max(1),
            allowed_tags: r.allowed_tags,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

/// 服务端「仅异常/失败」快捷日志预设匹配的状态集合（与前端 `LogsView.vue` 保持严格一致）。
pub const LOG_ERROR_STATES: &[&str] = &[
    "失败",
    "结果未知",
    "双向受限",
    "永久受限",
    "受限",
    "限时受限",
    "登录失效",
    "疑似冻结",
    "连接失败",
    "检测失败",
    "连接超时",
];

/// 服务端「管理审计」快捷日志预设匹配的操作关键词集合（或带有显式 `operator` 的任意审计日志）。
pub const LOG_AUDIT_OP_KEYWORDS: &[&str] = &[
    "登录", "改密", "备份", "恢复", "删除", "清空", "导出", "子账号", "API", "加固", "设置", "迁移", "Bot", "Webhook",
];

/// 服务端「Bot 矩阵流水」快捷日志预设匹配的操作关键词集合（忽略大小写）。
pub const LOG_BOT_OP_KEYWORDS: &[&str] = &["bot", "webhook"];

/// 服务端「账号角色流水」快捷日志预设匹配的操作关键词集合（忽略大小写）。
pub const LOG_ROLE_OP_KEYWORDS: &[&str] = &["角色", "信息收集", "早报联动", "拉群", "简报草稿", "禁言跳过"];

/// 服务端「养号孵化流水」快捷日志预设匹配的操作关键词集合（忽略大小写）。
pub const LOG_NURTURE_OP_KEYWORDS: &[&str] = &["养号", "孵化", "毕业", "氛围组"];

/// 服务端「自愈与熔断」快捷日志预设匹配的操作关键词集合（忽略大小写）。
pub const LOG_SELF_HEAL_OP_KEYWORDS: &[&str] = &[
    "自愈", "熔断", "故障迁移", "故障切换", "热备", "治理", "禁言跳过", "清理失效", "自动接管",
    "坏代理自动切换", "代理过载均衡", "自动解限",
];

#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    pub phone: Option<String>,
    pub state: Option<String>,
    pub operator: Option<String>,
    /// 可选快捷视图预设：`"errors"`（仅异常/失败）、`"audit"`（管理审计）或 `"bot"`（Bot 矩阵流水）
    pub preset: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub q: Option<String>,
}

/// 归一化日志筛选起止日期/时间戳边界，同时兼容 `YYYY-MM-DD`、`YYYY-MM-DD HH:MM`、`YYYY-MM-DDTHH:MM` 与完整 `YYYY-MM-DD HH:MM:SS`，
/// 确保 SQLite 内存匹配与 MySQL SQL 范围过滤行为 100% 一致。
pub(crate) fn normalize_log_date_bound(raw: Option<&str>, is_end: bool) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('T', " ");
    let out = match normalized.len() {
        10 => {
            if is_end {
                format!("{normalized} 23:59:59")
            } else {
                format!("{normalized} 00:00:00")
            }
        }
        16 => {
            if is_end {
                format!("{normalized}:59")
            } else {
                format!("{normalized}:00")
            }
        }
        _ => normalized,
    };
    Some(out)
}

impl LogFilter {
    pub fn matches(&self, l: &LogEntry) -> bool {
        if let Some(preset) = self
            .preset
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match preset.to_ascii_lowercase().as_str() {
                "errors" => {
                    if !LOG_ERROR_STATES.contains(&l.state.trim()) {
                        return false;
                    }
                }
                "audit" => {
                    let has_op = !l.operator.trim().is_empty();
                    let op_lower = l.op.to_ascii_lowercase();
                    let kw_hit = LOG_AUDIT_OP_KEYWORDS
                        .iter()
                        .any(|kw| op_lower.contains(&kw.to_ascii_lowercase()));
                    if !has_op && !kw_hit {
                        return false;
                    }
                }
                "bot" => {
                    let op_lower = l.op.to_ascii_lowercase();
                    if !LOG_BOT_OP_KEYWORDS.iter().any(|kw| op_lower.contains(kw)) {
                        return false;
                    }
                }
                "roles" => {
                    let op_lower = l.op.to_lowercase();
                    if !LOG_ROLE_OP_KEYWORDS
                        .iter()
                        .any(|kw| op_lower.contains(&kw.to_lowercase()))
                    {
                        return false;
                    }
                }
                "nurture" => {
                    let op_lower = l.op.to_lowercase();
                    if !LOG_NURTURE_OP_KEYWORDS
                        .iter()
                        .any(|kw| op_lower.contains(&kw.to_lowercase()))
                    {
                        return false;
                    }
                }
                "self_heal" => {
                    let op_lower = l.op.to_lowercase();
                    if !LOG_SELF_HEAL_OP_KEYWORDS
                        .iter()
                        .any(|kw| op_lower.contains(&kw.to_lowercase()))
                    {
                        return false;
                    }
                }
                _ => {}
            }
        }
        if let Some(p) = self.phone.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if p == "-" {
                let lp = l.phone.trim();
                if !lp.is_empty() && lp != "-" {
                    return false;
                }
            } else if !l.phone.to_ascii_lowercase().contains(&p.to_ascii_lowercase()) {
                return false;
            }
        }
        if let Some(st) = self.state.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if l.state != st {
                return false;
            }
        }
        if let Some(op) = self
            .operator
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !l.operator.trim().eq_ignore_ascii_case(op) {
                return false;
            }
        }
        if let Some(bound_from) = normalize_log_date_bound(self.date_from.as_deref(), false) {
            if l.time.as_str() < bound_from.as_str() {
                return false;
            }
        }
        if let Some(bound_to) = normalize_log_date_bound(self.date_to.as_deref(), true) {
            if l.time.as_str() > bound_to.as_str() {
                return false;
            }
        }
        if let Some(kw) = self
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
        {
            let hit = l.phone.to_lowercase().contains(&kw)
                || l.op.to_lowercase().contains(&kw)
                || l.state.to_lowercase().contains(&kw)
                || l.note.to_lowercase().contains(&kw)
                || l.operator.to_lowercase().contains(&kw);
            if !hit {
                return false;
            }
        }
        true
    }
}

enum DbBackend {
    /// 装箱避免枚举整体体积膨胀至 296 字节
    Sqlite(Box<SqliteStore>),
    Mysql(MysqlStore),
}

pub struct Storage {
    backend: DbBackend,
}

/// 规范化 CRM 线索状态枚举（去除首尾空白并忽略大小写，非法值统一回退为 `"new"`）。
pub(crate) fn normalize_lead_status(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "contacted" => "contacted",
        "replied" => "replied",
        "converted" => "converted",
        "ignored" => "ignored",
        _ => "new",
    }
}

#[derive(Debug, Default, Clone)]
pub struct PanelUserPatch {
    pub role: Option<String>,
    pub enabled: Option<bool>,
    pub remark: Option<String>,
    pub password_hash: Option<String>,
    pub allowed_tags: Option<Vec<String>>,
    pub bump_token_version: bool,
    pub updated_at: String,
}

impl Storage {
    /// Open embedded SQLite backend (default mode, also used by unit tests).
    pub fn open(db_path: PathBuf, dedup_db_path: PathBuf, logs_path: PathBuf) -> AppResult<Self> {
        Ok(Self {
            backend: DbBackend::Sqlite(Box::new(SqliteStore::open(
                db_path,
                dedup_db_path,
                logs_path,
            )?)),
        })
    }

    /// Open MySQL / MariaDB backend. Automatically creates all 10 tables & runs crash recovery.
    pub fn open_mysql(dsn: &str) -> AppResult<Self> {
        Ok(Self {
            backend: DbBackend::Mysql(MysqlStore::open(dsn)?),
        })
    }

    /// Open whichever database backend is configured in `AppConfig`.
    pub fn open_from_config(cfg: &AppConfig) -> AppResult<Self> {
        if cfg.is_mysql() {
            if let Some(ref dsn) = cfg.database_url {
                return Self::open_mysql(dsn);
            }
        }
        Self::open(cfg.db_path(), cfg.dedup_db_path(), cfg.logs_path())
    }

    pub fn is_mysql(&self) -> bool {
        matches!(self.backend, DbBackend::Mysql(_))
    }

    pub fn ping(&self) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.ping(),
            DbBackend::Mysql(m) => m.ping(),
        }
    }

    pub fn get_meta_value(&self, key: &str) -> AppResult<Option<String>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_meta_value(key),
            DbBackend::Mysql(m) => m.get_meta_value(key),
        }
    }

    pub fn set_meta_value(&self, key: &str, value: &str) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.set_meta_value(key, value),
            DbBackend::Mysql(m) => m.set_meta_value(key, value),
        }
    }

    pub fn get_token_version(&self) -> AppResult<i64> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_token_version(),
            DbBackend::Mysql(m) => m.get_token_version(),
        }
    }

    pub fn bump_token_version(&self) -> AppResult<i64> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.bump_token_version(),
            DbBackend::Mysql(m) => m.bump_token_version(),
        }
    }

    pub fn delete_finished_tasks(&self, protected_ids: &[String]) -> AppResult<Vec<String>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_finished_tasks(protected_ids),
            DbBackend::Mysql(m) => m.delete_finished_tasks(protected_ids),
        }
    }

    pub fn query_logs(&self, filter: &LogFilter, limit: usize) -> AppResult<Vec<LogEntry>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.query_logs(filter, limit),
            DbBackend::Mysql(m) => m.query_logs(filter, limit),
        }
    }

    pub fn prune_old_logs(&self, max_keep: usize) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.prune_old_logs(max_keep),
            DbBackend::Mysql(m) => m.prune_old_logs(max_keep),
        }
    }

    // ---------- Account Daily Quotas ----------

    /// 原子累加指定账号当日的持久化配额计数（私信 / 群发 / 加群），不受日志清空或裁剪影响。
    pub fn increment_daily_quota(
        &self,
        account_id: &str,
        day: &str,
        kind: DailyQuotaKind,
        delta: usize,
    ) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.increment_daily_quota(account_id, day, kind, delta),
            DbBackend::Mysql(m) => m.increment_daily_quota(account_id, day, kind, delta),
        }
    }

    /// 读取指定日期（`YYYY-MM-DD`）全部账号的持久化配额计数映射（`account_id -> DailyQuotaRow`）。
    pub fn get_daily_quotas_for_day(&self, day: &str) -> AppResult<HashMap<String, DailyQuotaRow>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_daily_quotas_for_day(day),
            DbBackend::Mysql(m) => m.get_daily_quotas_for_day(day),
        }
    }

    /// 清理早于 `cutoff_day`（`YYYY-MM-DD`）的历史配额行，保持配额表轻量。
    pub fn prune_old_daily_quotas(&self, cutoff_day: &str) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.prune_old_daily_quotas(cutoff_day),
            DbBackend::Mysql(m) => m.prune_old_daily_quotas(cutoff_day),
        }
    }

    pub fn mysql_db_bytes(&self) -> u64 {
        match &self.backend {
            DbBackend::Mysql(m) => m.db_size_bytes(),
            DbBackend::Sqlite(_) => 0,
        }
    }

    /// 优雅停机或备份前触发 SQLite WAL 截断落盘（MySQL 模式下为空操作）。
    pub fn checkpoint_wal(&self) {
        if let DbBackend::Sqlite(s) = &self.backend {
            let _ = s.checkpoint_wal();
        }
    }

    /// 在线压缩整理数据库碎片并优化查询统计信息（SQLite 执行 WAL 截断 + VACUUM + optimize；MySQL 刷新核心表统计信息）。
    pub fn compact_storage(&self) -> AppResult<DbCompactReport> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.compact_databases(),
            DbBackend::Mysql(m) => m.optimize_tables(),
        }
    }

    /// Import data from existing local SQLite + JSONL files into the active MySQL database.
    #[allow(dead_code)]
    pub fn migrate_from_sqlite(
        &self,
        db_path: &Path,
        dedup_db_path: &Path,
        logs_path: &Path,
    ) -> AppResult<SqliteMigrationReport> {
        self.migrate_from_sqlite_for_admin(db_path, dedup_db_path, logs_path, "admin")
    }

    /// 将本地 SQLite + JSONL 数据幂等迁移至当前激活的 MySQL 数据库（按主管理员用户名剔除重名子账号并校验角色/哈希/外键完整性）。
    #[allow(dead_code)]
    pub fn migrate_from_sqlite_for_admin(
        &self,
        db_path: &Path,
        dedup_db_path: &Path,
        logs_path: &Path,
        admin_username: &str,
    ) -> AppResult<SqliteMigrationReport> {
        self.migrate_from_sqlite_for_admin_with_uploads(
            db_path,
            dedup_db_path,
            logs_path,
            admin_username,
            None,
        )
    }

    /// 将本地 SQLite + JSONL 数据幂等迁移至当前激活的 MySQL 数据库，并在指定 `uploads_dir` 时同步校验定时任务与自动回复规则的上传路径沙箱边界。
    pub fn migrate_from_sqlite_for_admin_with_uploads(
        &self,
        db_path: &Path,
        dedup_db_path: &Path,
        logs_path: &Path,
        admin_username: &str,
        uploads_dir: Option<&Path>,
    ) -> AppResult<SqliteMigrationReport> {
        let DbBackend::Mysql(mysql) = &self.backend else {
            return Err(AppError::bad_request(
                "当前运行在 SQLite 模式下，请先配置 DATABASE_URL 切换到 MySQL 后再执行一键迁移",
            ));
        };
        if !db_path.is_file() && !dedup_db_path.is_file() && !logs_path.is_file() {
            return Err(AppError::not_found(
                "数据目录下未检测到可导入的本地 SQLite 数据库或日志文件",
            ));
        }
        let snap = SqliteStore::read_snapshot(db_path, dedup_db_path, logs_path)?;
        mysql.import_sqlite_snapshot(snap, admin_username, uploads_dir)
    }

    /// 生成适配当前存储后端的整库备份 ZIP（SQLite 优先使用 `VACUUM INTO` 原子热备份快照；MySQL 生成全量 JSON 快照包）。
    pub fn build_backup_zip_for_config(&self, cfg: &AppConfig) -> AppResult<Vec<u8>> {
        match &self.backend {
            DbBackend::Sqlite(s) => {
                struct TempDirGuard(PathBuf);
                impl Drop for TempDirGuard {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let tmp = Self::create_private_temp_dir("tg_panel_bak")?;
                let _tmp_guard = TempDirGuard(tmp.clone());
                let snap_panel = tmp.join("panel.sqlite3");
                let snap_dedup = tmp.join("detection_sent.sqlite3");
                let snap_logs = tmp.join("tasks.jsonl");
                s.copy_logs_snapshot_to(&snap_logs)?;
                if s.snapshot_databases_to(&snap_panel, &snap_dedup).is_err() {
                    // 回退：在持锁状态下执行 WAL checkpoint 并复制完整快照文件，避免无锁读取产生半页损坏
                    s.fallback_snapshot_databases_to(&snap_panel, &snap_dedup)?;
                }
                build_backup_zip(&snap_panel, &snap_dedup, &snap_logs)
            }
            DbBackend::Mysql(mysql) => {
                let settings = mysql.get_settings()?;
                let accounts = mysql.list_accounts()?;
                let templates = mysql.list_templates()?;
                let target_presets = mysql.list_target_presets()?;
                let scheduled_jobs = mysql.list_scheduled_jobs()?;
                let auto_reply_rules = mysql.list_auto_reply_rules()?;
                let panel_users = mysql.list_panel_users()?;
                let tasks = mysql.list_tasks(None)?;
                let task_items = mysql.list_all_task_items()?;
                let dedup = mysql.list_all_dedup_entries()?;
                let logs = mysql.read_logs(50_000)?;
                let daily_quotas = mysql.list_all_daily_quotas()?;
                let lead_pool = mysql.list_all_leads()?;
                let dialog_notes = mysql.list_all_dialog_notes()?;
                let proxy_pool = mysql.list_proxy_pool()?;
                let knowledge_base = mysql.list_kb_entries()?;
                let api_keys = mysql.list_api_keys()?;
                let relay_presets: Vec<crate::models::RelayPreset> = mysql
                    .get_meta_value("relay_presets_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let group_annotations: Vec<crate::models::GroupAnnotation> = mysql
                    .get_meta_value("group_annotations_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let account_roles: Vec<crate::models::AccountRoleProfile> = mysql
                    .get_meta_value("account_roles_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let role_digest_seen: HashMap<String, Vec<(String, i64)>> = mysql
                    .get_meta_value("role_digest_seen_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let role_engage_memory: HashMap<String, Vec<(String, i64, String)>> = mysql
                    .get_meta_value("role_engage_memory_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let engage_write_block: HashMap<String, (i64, String)> = mysql
                    .get_meta_value("engage_write_block_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let role_invite_ledger: HashMap<String, Vec<(String, i64)>> = mysql
                    .get_meta_value("role_invite_ledger_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let role_digest_drafts: Vec<crate::models::RoleDigestDraft> = mysql
                    .get_meta_value("role_digest_drafts_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let warmup_runs: HashMap<String, u32> = mysql
                    .get_meta_value("account_warmup_runs_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let auto_reply_rule_stats: HashMap<String, crate::models::AutoReplyRuleHitStats> =
                    mysql
                        .get_meta_value("auto_reply_rule_stats_json")?
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default();
                let auto_reply_cooldowns = mysql.list_all_auto_reply_cooldowns()?;
                let pending_auto_deletes: Vec<crate::scheduler::PendingAutoDelete> = mysql
                    .get_meta_value(crate::scheduler::PENDING_AUTO_DELETES_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let pending_bot_auto_deletes: Vec<crate::scheduler::PendingBotAutoDelete> = mysql
                    .get_meta_value(crate::scheduler::PENDING_BOT_AUTO_DELETES_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let managed_bots: Vec<crate::models::ManagedBotRecord> = mysql
                    .get_meta_value("managed_bots_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let bot_subscribers: Vec<crate::models::BotSubscriberRecord> = mysql
                    .get_meta_value("bot_subscribers_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let bot_chat_messages: Vec<crate::models::BotChatMessageRecord> = mysql
                    .get_meta_value("bot_chat_messages_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let lead_timeline: HashMap<i64, Vec<crate::models::LeadTimelineEvent>> = mysql
                    .get_meta_value("lead_timeline_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let auto_reply_unmatched: Vec<crate::models::AutoReplyUnmatchedEntry> = mysql
                    .get_meta_value("auto_reply_unmatched_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let relay_source_health: Vec<crate::models::RelaySourceHealthRecord> = mysql
                    .get_meta_value("relay_source_health_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let role_source_health: HashMap<String, Vec<crate::models::RoleSourceHealthRecord>> =
                    mysql
                        .get_meta_value("role_source_health_json")?
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default();
                let scheduled_job_fail_streaks: HashMap<String, u32> = mysql
                    .get_meta_value(crate::scheduler::SCHEDULED_JOB_FAIL_STREAKS_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let proxy_patrol_last_summary: Option<serde_json::Value> = mysql
                    .get_meta_value(
                        crate::api::system::proxies::PROXY_PATROL_LAST_SUMMARY_META_KEY,
                    )?
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .filter(|v| v.is_object());
                let omni_inboxes: Vec<crate::models::OmniInbox> = mysql
                    .get_meta_value(omni_store::OMNI_INBOXES_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let omni_contacts: Vec<crate::models::OmniContact> = mysql
                    .get_meta_value(omni_store::OMNI_CONTACTS_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let omni_contact_inboxes: Vec<crate::models::OmniContactInbox> = mysql
                    .get_meta_value(omni_store::OMNI_CONTACT_INBOXES_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let omni_conversations: Vec<crate::models::OmniConversation> = mysql
                    .get_meta_value(omni_store::OMNI_CONVERSATIONS_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let omni_messages: Vec<crate::models::OmniMessage> = mysql
                    .get_meta_value(omni_store::OMNI_MESSAGES_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let omni_macros: Vec<crate::models::OmniMacro> = mysql
                    .get_meta_value(omni_store::OMNI_MACROS_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let phone_resolve_results: HashMap<
                    String,
                    Vec<crate::models::PhoneResolveResultRecord>,
                > = mysql
                    .get_meta_value(omni_store::PHONE_RESOLVE_RESULTS_META_KEY)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();

                let meta = serde_json::json!({
                    "engine": "mysql",
                    "backend_label": cfg.db_backend_label(),
                    "exported_at": now_str(),
                    "counts": {
                        "accounts": accounts.len(),
                        "templates": templates.len(),
                        "target_presets": target_presets.len(),
                        "scheduled_jobs": scheduled_jobs.len(),
                        "auto_reply_rules": auto_reply_rules.len(),
                        "panel_users": panel_users.len(),
                        "tasks": tasks.len(),
                        "task_items": task_items.len(),
                        "dedup_entries": dedup.len(),
                        "daily_quotas": daily_quotas.len(),
                        "lead_pool": lead_pool.len(),
                        "dialog_notes": dialog_notes.len(),
                        "proxy_pool": proxy_pool.len(),
                        "knowledge_base": knowledge_base.len(),
                        "api_keys": api_keys.len(),
                        "relay_presets": relay_presets.len(),
                        "group_annotations": group_annotations.len(),
                        "account_roles": account_roles.len(),
                        "auto_reply_cooldowns": auto_reply_cooldowns.len(),
                        "pending_auto_deletes": pending_auto_deletes.len(),
                        "pending_bot_auto_deletes": pending_bot_auto_deletes.len(),
                        "managed_bots": managed_bots.len(),
                        "bot_subscribers": bot_subscribers.len(),
                        "omni_inboxes": omni_inboxes.len(),
                        "omni_conversations": omni_conversations.len(),
                        "omni_messages": omni_messages.len(),
                        "phone_resolve_results": phone_resolve_results.values().map(|v| v.len()).sum::<usize>(),
                        "logs": logs.len(),
                    }
                });

                let mut cursor = Cursor::new(Vec::new());
                {
                    let mut zw = zip::ZipWriter::new(&mut cursor);
                    let opts = SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated);

                    fn write_json<T: Serialize>(
                        zw: &mut zip::ZipWriter<&mut Cursor<Vec<u8>>>,
                        opts: SimpleFileOptions,
                        name: &str,
                        val: &T,
                    ) -> AppResult<()> {
                        let bytes = serde_json::to_vec_pretty(val).map_err(|e| {
                            AppError::internal(format!("序列化备份文件 {name} 失败: {e}"))
                        })?;
                        zw.start_file(name, opts)
                            .map_err(|e| AppError::internal(format!("写入备份 {name} 失败: {e}")))?;
                        zw.write_all(&bytes)?;
                        Ok(())
                    }

                    let panel_user_records: Vec<PanelUserBackupRecord> =
                        panel_users.iter().map(PanelUserBackupRecord::from).collect();
                    write_json(&mut zw, opts, "backup_meta.json", &meta)?;
                    write_json(&mut zw, opts, "settings.json", &settings)?;
                    write_json(&mut zw, opts, "accounts.json", &accounts)?;
                    write_json(&mut zw, opts, "templates.json", &templates)?;
                    write_json(&mut zw, opts, "target_presets.json", &target_presets)?;
                    write_json(&mut zw, opts, "scheduled_jobs.json", &scheduled_jobs)?;
                    write_json(&mut zw, opts, "auto_reply_rules.json", &auto_reply_rules)?;
                    write_json(&mut zw, opts, "panel_users.json", &panel_user_records)?;
                    write_json(&mut zw, opts, "tasks.json", &tasks)?;
                    write_json(&mut zw, opts, "task_items.json", &task_items)?;
                    write_json(&mut zw, opts, "dedup.json", &dedup)?;
                    write_json(&mut zw, opts, "daily_quotas.json", &daily_quotas)?;
                    write_json(&mut zw, opts, "lead_pool.json", &lead_pool)?;
                    write_json(&mut zw, opts, "dialog_notes.json", &dialog_notes)?;
                    write_json(&mut zw, opts, "proxy_pool.json", &proxy_pool)?;
                    write_json(&mut zw, opts, "knowledge_base.json", &knowledge_base)?;
                    let api_key_records: Vec<ApiKeyBackupRecord> =
                        api_keys.iter().map(ApiKeyBackupRecord::from).collect();
                    write_json(&mut zw, opts, "api_keys.json", &api_key_records)?;
                    write_json(&mut zw, opts, "relay_presets.json", &relay_presets)?;
                    write_json(&mut zw, opts, "group_annotations.json", &group_annotations)?;
                    write_json(&mut zw, opts, "account_roles.json", &account_roles)?;
                    write_json(&mut zw, opts, "role_digest_seen.json", &role_digest_seen)?;
                    write_json(&mut zw, opts, "role_engage_memory.json", &role_engage_memory)?;
                    write_json(&mut zw, opts, "engage_write_block.json", &engage_write_block)?;
                    write_json(&mut zw, opts, "role_invite_ledger.json", &role_invite_ledger)?;
                    write_json(&mut zw, opts, "role_digest_drafts.json", &role_digest_drafts)?;
                    write_json(&mut zw, opts, "bot_chat_messages.json", &bot_chat_messages)?;
                    write_json(&mut zw, opts, "lead_timeline.json", &lead_timeline)?;
                    write_json(&mut zw, opts, "auto_reply_unmatched.json", &auto_reply_unmatched)?;
                    write_json(&mut zw, opts, "relay_source_health.json", &relay_source_health)?;
                    write_json(&mut zw, opts, "role_source_health.json", &role_source_health)?;
                    write_json(
                        &mut zw,
                        opts,
                        "scheduled_job_fail_streaks.json",
                        &scheduled_job_fail_streaks,
                    )?;
                    if let Some(ref patrol) = proxy_patrol_last_summary {
                        write_json(&mut zw, opts, "proxy_patrol_last_summary.json", patrol)?;
                    }
                    write_json(&mut zw, opts, "omni_inboxes.json", &omni_inboxes)?;
                    write_json(&mut zw, opts, "omni_contacts.json", &omni_contacts)?;
                    write_json(
                        &mut zw,
                        opts,
                        "omni_contact_inboxes.json",
                        &omni_contact_inboxes,
                    )?;
                    write_json(&mut zw, opts, "omni_conversations.json", &omni_conversations)?;
                    write_json(&mut zw, opts, "omni_messages.json", &omni_messages)?;
                    write_json(&mut zw, opts, "omni_macros.json", &omni_macros)?;
                    write_json(
                        &mut zw,
                        opts,
                        "phone_resolve_results.json",
                        &phone_resolve_results,
                    )?;
                    write_json(&mut zw, opts, "warmup_runs.json", &warmup_runs)?;
                    write_json(
                        &mut zw,
                        opts,
                        "auto_reply_rule_stats.json",
                        &auto_reply_rule_stats,
                    )?;
                    write_json(
                        &mut zw,
                        opts,
                        "auto_reply_cooldowns.json",
                        &auto_reply_cooldowns,
                    )?;
                    write_json(
                        &mut zw,
                        opts,
                        "pending_auto_deletes.json",
                        &pending_auto_deletes,
                    )?;
                    write_json(
                        &mut zw,
                        opts,
                        "pending_bot_auto_deletes.json",
                        &pending_bot_auto_deletes,
                    )?;
                    write_json(&mut zw, opts, "managed_bots.json", &managed_bots)?;
                    write_json(&mut zw, opts, "bot_subscribers.json", &bot_subscribers)?;

                    let mut logs_jsonl = String::new();
                    for l in logs.iter().rev() {
                        if let Ok(line) = serde_json::to_string(l) {
                            logs_jsonl.push_str(&line);
                            logs_jsonl.push('\n');
                        }
                    }
                    zw.start_file("tasks.jsonl", opts)
                        .map_err(|e| AppError::internal(format!("写入日志备份失败: {e}")))?;
                    zw.write_all(logs_jsonl.as_bytes())?;

                    zw.finish()
                        .map_err(|e| AppError::internal(format!("完成备份 ZIP 失败: {e}")))?;
                }
                Ok(cursor.into_inner())
            }
        }
    }

    // ---------- Settings ----------

    pub fn get_settings(&self) -> AppResult<AppSettings> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_settings(),
            DbBackend::Mysql(m) => m.get_settings(),
        }
    }

    pub fn save_settings(&self, settings: &AppSettings) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.save_settings(settings),
            DbBackend::Mysql(m) => m.save_settings(settings),
        }
    }

    pub fn get_admin_password_hash(&self) -> AppResult<Option<String>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_admin_password_hash(),
            DbBackend::Mysql(m) => m.get_admin_password_hash(),
        }
    }

    pub fn set_admin_password_hash(&self, hash: &str) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.set_admin_password_hash(hash),
            DbBackend::Mysql(m) => m.set_admin_password_hash(hash),
        }
    }

    // ---------- Message Templates ----------

    pub fn list_templates(&self) -> AppResult<Vec<MessageTemplate>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_templates(),
            DbBackend::Mysql(m) => m.list_templates(),
        }
    }

    pub fn upsert_template(&self, tpl: &MessageTemplate) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_template(tpl),
            DbBackend::Mysql(m) => m.upsert_template(tpl),
        }
    }

    pub fn delete_template(&self, id: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_template(id),
            DbBackend::Mysql(m) => m.delete_template(id),
        }
    }

    // ---------- Target Presets ----------

    pub fn list_target_presets(&self) -> AppResult<Vec<TargetPreset>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_target_presets(),
            DbBackend::Mysql(m) => m.list_target_presets(),
        }
    }

    pub fn upsert_target_preset(&self, preset: &TargetPreset) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_target_preset(preset),
            DbBackend::Mysql(m) => m.upsert_target_preset(preset),
        }
    }

    pub fn delete_target_preset(&self, id: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_target_preset(id),
            DbBackend::Mysql(m) => m.delete_target_preset(id),
        }
    }

    // ---------- Scheduled Jobs ----------

    pub fn list_scheduled_jobs(&self) -> AppResult<Vec<ScheduledJob>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_scheduled_jobs(),
            DbBackend::Mysql(m) => m.list_scheduled_jobs(),
        }
    }

    pub fn get_scheduled_job(&self, id: &str) -> AppResult<Option<ScheduledJob>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_scheduled_job(id),
            DbBackend::Mysql(m) => m.get_scheduled_job(id),
        }
    }

    pub fn upsert_scheduled_job(&self, job: &ScheduledJob) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_scheduled_job(job),
            DbBackend::Mysql(m) => m.upsert_scheduled_job(job),
        }
    }

    pub fn delete_scheduled_job(&self, id: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_scheduled_job(id),
            DbBackend::Mysql(m) => m.delete_scheduled_job(id),
        }
    }

    pub fn set_scheduled_job_enabled(
        &self,
        id: &str,
        enabled: bool,
        updated_at: &str,
    ) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.set_scheduled_job_enabled(id, enabled, updated_at),
            DbBackend::Mysql(m) => m.set_scheduled_job_enabled(id, enabled, updated_at),
        }
    }

    pub fn mark_scheduled_job_ran(
        &self,
        id: &str,
        last_run_at: &str,
        last_status: &str,
        disable_after: bool,
    ) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => {
                s.mark_scheduled_job_ran(id, last_run_at, last_status, disable_after)
            }
            DbBackend::Mysql(m) => {
                m.mark_scheduled_job_ran(id, last_run_at, last_status, disable_after)
            }
        }
    }

    pub fn update_scheduled_job_last_status(
        &self,
        id: &str,
        last_status: &str,
        updated_at: &str,
    ) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_scheduled_job_last_status(id, last_status, updated_at),
            DbBackend::Mysql(m) => m.update_scheduled_job_last_status(id, last_status, updated_at),
        }
    }

    // ---------- Accounts ----------

    pub fn list_accounts(&self) -> AppResult<Vec<AccountRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_accounts(),
            DbBackend::Mysql(m) => m.list_accounts(),
        }
    }

    pub fn get_account(&self, id: &str) -> AppResult<Option<AccountRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_account(id),
            DbBackend::Mysql(m) => m.get_account(id),
        }
    }

    pub fn find_account_by_phone_or_path(
        &self,
        phone: &str,
        session_path: &str,
    ) -> AppResult<Option<AccountRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.find_account_by_phone_or_path(phone, session_path),
            DbBackend::Mysql(m) => m.find_account_by_phone_or_path(phone, session_path),
        }
    }

    pub fn upsert_account(&self, acc: &AccountRecord) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_account(acc),
            DbBackend::Mysql(m) => m.upsert_account(acc),
        }
    }

    pub fn update_account_remark(
        &self,
        id: &str,
        remark: &str,
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_account_remark(id, remark, updated_at),
            DbBackend::Mysql(m) => m.update_account_remark(id, remark, updated_at),
        }
    }

    pub fn update_account_tags(
        &self,
        id: &str,
        tags: &[String],
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_account_tags(id, tags, updated_at),
            DbBackend::Mysql(m) => m.update_account_tags(id, tags, updated_at),
        }
    }

    pub fn update_account_connection(
        &self,
        id: &str,
        connection: &crate::models::AccountConnection,
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_account_connection(id, connection, updated_at),
            DbBackend::Mysql(m) => m.update_account_connection(id, connection, updated_at),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_account_runtime_status(
        &self,
        id: &str,
        status: &str,
        restriction_status: &str,
        restriction_checked_at: &str,
        restriction_note: &str,
        restriction_raw: Option<&str>,
        restriction_until: &str,
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_account_runtime_status(
                id,
                status,
                restriction_status,
                restriction_checked_at,
                restriction_note,
                restriction_raw,
                restriction_until,
                updated_at,
            ),
            DbBackend::Mysql(m) => m.update_account_runtime_status(
                id,
                status,
                restriction_status,
                restriction_checked_at,
                restriction_note,
                restriction_raw,
                restriction_until,
                updated_at,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_account_profile_fields(
        &self,
        id: &str,
        name: Option<&str>,
        username: Option<&str>,
        phone: Option<&str>,
        about: Option<Option<&str>>,
        status: Option<&str>,
        preserve_dead_status: bool,
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_account_profile_fields(
                id,
                name,
                username,
                phone,
                about,
                status,
                preserve_dead_status,
                updated_at,
            ),
            DbBackend::Mysql(m) => m.update_account_profile_fields(
                id,
                name,
                username,
                phone,
                about,
                status,
                preserve_dead_status,
                updated_at,
            ),
        }
    }

    pub fn delete_accounts(&self, ids: &[String]) -> AppResult<usize> {
        let count = match &self.backend {
            DbBackend::Sqlite(s) => s.delete_accounts(ids)?,
            DbBackend::Mysql(m) => m.delete_accounts(ids)?,
        };
        if !ids.is_empty() {
            let _ = crate::tasks::workers::prune_warmup_runs_for_accounts(self, ids);
            let _ = crate::scheduler::prune_pending_auto_deletes_for_accounts(self, ids);
            let deleted_set: HashSet<String> = ids.iter().cloned().collect();
            let _ = self.remove_relay_source_health(None, Some(&deleted_set));
            let _ = self.clear_engage_write_blocks_for_accounts(&deleted_set);
        }
        Ok(count)
    }

    // ---------- Joined Groups Cache ----------

    pub fn save_joined_groups(
        &self,
        account_id: &str,
        complete: bool,
        note: &str,
        groups: &[JoinedGroupInfo],
    ) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.save_joined_groups(account_id, complete, note, groups)?,
            DbBackend::Mysql(m) => m.save_joined_groups(account_id, complete, note, groups)?,
        }
        // 全量同步已加群快照成功时，自动清理该号已不在群内的幽灵禁言记录（如被踢或外部客户端退群）
        if complete {
            let active_gids: HashSet<i64> = groups.iter().map(|g| g.id).collect();
            let _ = self.prune_engage_write_blocks_not_in_groups(account_id, &active_gids);
        }
        Ok(())
    }

    pub fn get_joined_groups_cache(
        &self,
        account_id: &str,
    ) -> AppResult<Option<(String, bool, String, Vec<JoinedGroupInfo>)>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_joined_groups_cache(account_id),
            DbBackend::Mysql(m) => m.get_joined_groups_cache(account_id),
        }
    }

    // ---------- Tasks & Task Items ----------

    pub fn create_task(&self, task: &TaskRecord) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.create_task(task),
            DbBackend::Mysql(m) => m.create_task(task),
        }
    }

    pub fn update_task(&self, task: &TaskRecord) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_task(task),
            DbBackend::Mysql(m) => m.update_task(task),
        }
    }

    pub fn rename_task(&self, id: &str, name: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.rename_task(id, name),
            DbBackend::Mysql(m) => m.rename_task(id, name),
        }
    }

    /// 原子条件将仍处于「执行中」的任务标记为「正在停止」，避免并发停止与 worker 收尾竞争覆盖终态。
    pub fn mark_task_stopping(&self, id: &str) -> AppResult<Option<TaskRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.mark_task_stopping(id),
            DbBackend::Mysql(m) => m.mark_task_stopping(id),
        }
    }

    pub fn get_task(&self, id: &str) -> AppResult<Option<TaskRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_task(id),
            DbBackend::Mysql(m) => m.get_task(id),
        }
    }

    pub fn list_tasks(&self, kinds: Option<&[TaskKind]>) -> AppResult<Vec<TaskRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_tasks(kinds),
            DbBackend::Mysql(m) => m.list_tasks(kinds),
        }
    }

    pub fn delete_task(&self, id: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_task(id),
            DbBackend::Mysql(m) => m.delete_task(id),
        }
    }

    pub fn upsert_task_item(&self, item: &TaskItemRecord) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_task_item(item),
            DbBackend::Mysql(m) => m.upsert_task_item(item),
        }
    }

    pub fn list_task_items(&self, task_id: &str) -> AppResult<Vec<TaskItemRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_task_items(task_id),
            DbBackend::Mysql(m) => m.list_task_items(task_id),
        }
    }

    pub fn list_failed_broadcast_items(
        &self,
        since_ts: &str,
        max_tasks: usize,
    ) -> AppResult<Vec<TaskItemRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_failed_broadcast_items(since_ts, max_tasks),
            DbBackend::Mysql(m) => m.list_failed_broadcast_items(since_ts, max_tasks),
        }
    }

    // ---------- Direct Message Dedup Ledger ----------

    pub fn dedup_contains(&self, user_id: i64) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_contains(user_id),
            DbBackend::Mysql(m) => m.dedup_contains(user_id),
        }
    }

    pub fn dedup_is_blacklisted(&self, user_id: i64) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_is_blacklisted(user_id),
            DbBackend::Mysql(m) => m.dedup_is_blacklisted(user_id),
        }
    }

    /// Atomically reserve a user_id before sending. Returns true if newly reserved, false if already sent/sending.
    pub fn dedup_reserve(&self, user_id: i64, sender_id: i64) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_reserve(user_id, sender_id),
            DbBackend::Mysql(m) => m.dedup_reserve(user_id, sender_id),
        }
    }

    pub fn dedup_mark_sent(&self, user_id: i64) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_mark_sent(user_id),
            DbBackend::Mysql(m) => m.dedup_mark_sent(user_id),
        }
    }

    /// Release reservation ONLY when we know for sure the message was NOT sent.
    pub fn dedup_release(&self, user_id: i64) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_release(user_id),
            DbBackend::Mysql(m) => m.dedup_release(user_id),
        }
    }

    pub fn dedup_stats(&self) -> AppResult<(usize, usize)> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_stats(),
            DbBackend::Mysql(m) => m.dedup_stats(),
        }
    }

    pub fn dedup_clear(&self) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_clear(),
            DbBackend::Mysql(m) => m.dedup_clear(),
        }
    }

    #[cfg(test)]
    pub fn dedup_list(&self, search: Option<&str>, limit: usize) -> AppResult<Vec<DedupEntry>> {
        self.dedup_list_filtered(search, None, limit)
    }

    pub fn dedup_list_filtered(
        &self,
        search: Option<&str>,
        status: Option<&str>,
        limit: usize,
    ) -> AppResult<Vec<DedupEntry>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_list_filtered(search, status, limit),
            DbBackend::Mysql(m) => m.dedup_list_filtered(search, status, limit),
        }
    }

    pub fn dedup_add_blacklist(&self, user_ids: &[i64]) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_add_blacklist(user_ids),
            DbBackend::Mysql(m) => m.dedup_add_blacklist(user_ids),
        }
    }

    pub fn dedup_remove(&self, user_id: i64) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_remove(user_id),
            DbBackend::Mysql(m) => m.dedup_remove(user_id),
        }
    }

    /// 原子仅移除 `status='blacklist'` 的防重账本记录（消除检查-再删除之间的 TOCTOU 竞态）。
    pub fn dedup_remove_blacklisted(&self, user_id: i64) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_remove_blacklisted(user_id),
            DbBackend::Mysql(m) => m.dedup_remove_blacklisted(user_id),
        }
    }

    pub fn dedup_remove_batch(&self, user_ids: &[i64]) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_remove_batch(user_ids),
            DbBackend::Mysql(m) => m.dedup_remove_batch(user_ids),
        }
    }

    /// 批量查询多个 `user_id` 在私信防重账本中的状态映射（`user_id -> "sent" | "sending" | "blacklist"`），消除列表筛选 N+1 查询。
    pub fn dedup_lookup_statuses(&self, user_ids: &[i64]) -> AppResult<HashMap<i64, String>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_lookup_statuses(user_ids),
            DbBackend::Mysql(m) => m.dedup_lookup_statuses(user_ids),
        }
    }

    /// 批量幂等导入防重账本记录（单事务提交，显著加速大体积备份恢复与迁移）。
    pub fn dedup_import_batch(&self, entries: &[DedupEntry]) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.dedup_import_batch(entries),
            DbBackend::Mysql(m) => m.dedup_import_batch(entries),
        }
    }

    /// 清理待恢复的全局设置：拦截恶意 SSRF Webhook、非法 Bot Token、异常代理配置及越界间隔/缓存参数。
    pub(crate) fn sanitize_restored_settings(mut settings: AppSettings) -> AppSettings {
        settings.proxy_mode = settings.proxy_mode.trim().to_ascii_lowercase();
        if !matches!(settings.proxy_mode.as_str(), "direct" | "proxy") {
            settings.proxy_mode = "direct".to_string();
        }
        settings.proxy_host = settings.proxy_host.trim().to_string();
        settings.proxy_user = settings.proxy_user.trim().to_string();
        if settings.proxy_mode == "proxy" {
            let proxy_cfg = crate::models::ProxyConfig {
                proxy_type: settings.proxy_type,
                addr: settings.proxy_host.clone(),
                port: settings.proxy_port,
                username: settings.proxy_user.clone(),
                password: settings.proxy_pass.clone(),
            };
            if crate::telegram::proxy::validate_proxy(&proxy_cfg).is_err() {
                settings.proxy_mode = "direct".to_string();
                settings.proxy_host.clear();
                settings.proxy_port = 1080;
                settings.proxy_user.clear();
                settings.proxy_pass.clear();
            }
        }
        settings.translate_provider = settings.translate_provider.trim().to_ascii_lowercase();
        if !matches!(settings.translate_provider.as_str(), "openai" | "deepl") {
            settings.translate_provider = "openai".to_string();
        }
        settings.username_suffix = settings.username_suffix.trim().to_ascii_lowercase();
        if !matches!(settings.username_suffix.as_str(), "digits" | "alnum") {
            settings.username_suffix = "digits".to_string();
        }
        settings.username_length = settings.username_length.clamp(4, 32);
        settings.notify_webhook_url = settings.notify_webhook_url.trim().to_string();
        if crate::notify::validate_webhook_url(&settings.notify_webhook_url).is_err() {
            settings.notify_webhook_url.clear();
        }
        settings.notify_tg_bot_token = settings.notify_tg_bot_token.trim().to_string();
        if crate::notify::validate_telegram_bot_token(&settings.notify_tg_bot_token).is_err() {
            settings.notify_tg_bot_token.clear();
        }
        settings.notify_tg_chat_id = settings.notify_tg_chat_id.trim().to_string();
        settings.account_interval = settings.account_interval.min(86_400);
        settings.group_interval = settings.group_interval.min(86_400);
        settings.send_interval = settings.send_interval.clamp(1, 86_400);
        settings.round_interval = settings.round_interval.min(86_400);
        settings.send_rounds = settings.send_rounds.min(10_000);
        settings.media_cache_max_mb = settings.media_cache_max_mb.min(100_000);
        settings.media_cache_max_days = settings.media_cache_max_days.min(3650);
        if let Some(mx) = settings.group_interval_max {
            if mx < settings.group_interval || mx > 86_400 {
                settings.group_interval_max = None;
            }
        }
        if let Some(mx) = settings.send_interval_max {
            if mx < settings.send_interval || mx > 86_400 {
                settings.send_interval_max = None;
            }
        }
        settings.auto_backup_keep = settings.auto_backup_keep.clamp(1, 30);
        settings.auto_backup_time = settings.auto_backup_time.trim().to_string();
        if chrono::NaiveTime::parse_from_str(&settings.auto_backup_time, "%H:%M").is_err() {
            settings.auto_backup_time = "03:30".into();
        }
        settings.daily_digest_time = settings.daily_digest_time.trim().to_string();
        if chrono::NaiveTime::parse_from_str(&settings.daily_digest_time, "%H:%M").is_err() {
            settings.daily_digest_time = "21:00".into();
        }
        settings.global_daily_direct_limit = settings.global_daily_direct_limit.min(100_000);
        settings.global_daily_broadcast_limit = settings.global_daily_broadcast_limit.min(100_000);
        settings.global_daily_join_limit = settings.global_daily_join_limit.min(100_000);
        settings.global_daily_invite_limit = settings.global_daily_invite_limit.min(100_000);
        settings.new_account_protect_days = settings.new_account_protect_days.min(365);
        settings.new_account_quota_percent = settings.new_account_quota_percent.clamp(10, 100);
        settings.archive_exclusions.truncate(2_000);
        settings.notify_events.truncate(50);
        settings.event_webhook_events.truncate(50);
        settings.translate_api_url = settings.translate_api_url.trim().to_string();
        if crate::notify::validate_webhook_url(&settings.translate_api_url).is_err() {
            settings.translate_api_url = "https://api.openai.com/v1/chat/completions".into();
            settings.translate_enabled = false;
        }
        settings.translate_model = settings.translate_model.trim().chars().take(128).collect();
        settings.translate_default_target = settings
            .translate_default_target
            .trim()
            .chars()
            .take(32)
            .collect();
        settings.event_webhook_url = settings.event_webhook_url.trim().to_string();
        if crate::notify::validate_webhook_url(&settings.event_webhook_url).is_err() {
            settings.event_webhook_url.clear();
        }
        settings
    }

    /// 清理待恢复/迁移的定时计划：校验非空 ID/名称/调度时间、仅放行受支持的类型，限制多图轮播池上限为 100，
    /// 且若指定了 `uploads_dir` 则剥离沙箱外的图片/附件路径，防越权读取宿主文件。
    pub(crate) fn sanitize_restored_job(
        mut job: ScheduledJob,
        uploads_dir: Option<&Path>,
    ) -> Option<ScheduledJob> {
        job.id = job.id.trim().chars().take(128).collect();
        job.name = job.name.trim().chars().take(120).collect();
        if job.id.is_empty() || job.name.is_empty() {
            return None;
        }
        if !matches!(
            job.job_type.as_str(),
            "broadcast"
                | "warmup"
                | "join_groups"
                | "login_check"
                | "restriction_check"
                | "sync_groups"
                | "proxy_check"
                | "lead_followup"
                | "bot_broadcast"
                | "bot_sync"
        ) || !matches!(job.schedule_kind.as_str(), "once" | "daily")
        {
            return None;
        }
        if job.schedule_kind == "daily" {
            job.daily_time = job.daily_time.trim().to_string();
            if chrono::NaiveTime::parse_from_str(&job.daily_time, "%H:%M").is_err() {
                return None;
            }
        } else {
            job.run_at = job.run_at.trim().replace('T', " ");
            let valid_once =
                chrono::NaiveDateTime::parse_from_str(&job.run_at, "%Y-%m-%d %H:%M").is_ok()
                    || chrono::NaiveDateTime::parse_from_str(&job.run_at, "%Y-%m-%d %H:%M:%S")
                        .is_ok();
            if !valid_once {
                return None;
            }
        }
        if job.job_type == "bot_broadcast" {
            if let Some(obj) = job.payload.as_object_mut() {
                if let Some(raw_url) = obj.get("photo_url").and_then(|v| v.as_str()) {
                    let trimmed = raw_url.trim();
                    if !trimmed.is_empty() && crate::notify::validate_webhook_url(trimmed).is_err()
                    {
                        obj.insert("photo_url".into(), serde_json::Value::Null);
                    }
                }
                if let Some(raw_btns) = obj.get("inline_buttons").cloned() {
                    if let Ok(parsed_btns) = serde_json::from_value::<
                        Vec<Vec<crate::models::BotInlineButton>>,
                    >(raw_btns)
                    {
                        let clean_btns = Self::sanitize_restored_inline_buttons(parsed_btns);
                        if let Ok(v) = serde_json::to_value(clean_btns) {
                            obj.insert("inline_buttons".into(), v);
                        }
                    } else {
                        obj.insert("inline_buttons".into(), serde_json::json!([]));
                    }
                }
                // 拦截备份中被篡改的非法 scope 或仅含 `#`/控制字符的 tag_filter，避免恢复后静默扩大成全量群发
                let raw_scope = obj.get("scope").and_then(|v| v.as_str()).unwrap_or("");
                let raw_tag = obj.get("tag_filter").and_then(|v| v.as_str());
                if crate::api::bots::validate_bot_broadcast_filters(raw_scope, raw_tag).is_err() {
                    return None;
                }
            }
        }
        if matches!(job.job_type.as_str(), "broadcast" | "lead_followup") {
            if let Some(content) = job
                .payload
                .get_mut("content")
                .and_then(|v| v.as_object_mut())
            {
                if let Some(dir) = uploads_dir {
                    for key in ["image_path", "file_path"] {
                        if let Some(p) = content.get(key).and_then(|v| v.as_str()) {
                            let trimmed = p.trim();
                            if !trimmed.is_empty()
                                && crate::config::resolve_safe_upload_path(dir, trimmed).is_err()
                            {
                                content.insert(key.into(), serde_json::Value::Null);
                            }
                        }
                    }
                    if let Some(arr) = content.get_mut("image_paths").and_then(|v| v.as_array_mut())
                    {
                        arr.retain(|item| {
                            item.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|s| crate::config::resolve_safe_upload_path(dir, s).is_ok())
                                .unwrap_or(false)
                        });
                    }
                }
                if let Some(arr) = content.get_mut("image_paths").and_then(|v| v.as_array_mut()) {
                    arr.truncate(100);
                }
            }
        }
        Some(job)
    }

    /// 清理待恢复/迁移的自动回复规则：校验非空 ID/名称并限长；若配图或附件路径逃逸 `uploads_dir` 沙箱则自动置空，并规范化匹配/富文本模式与自动标签。
    pub(crate) fn sanitize_restored_rule(
        mut rule: AutoReplyRule,
        uploads_dir: Option<&Path>,
    ) -> Option<AutoReplyRule> {
        rule.id = rule.id.trim().chars().take(128).collect();
        rule.name = rule.name.trim().chars().take(120).collect();
        if rule.id.is_empty() || rule.name.is_empty() {
            return None;
        }
        rule.image_path = rule
            .image_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        rule.file_path = rule
            .file_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if let Some(dir) = uploads_dir {
            if let Some(img) = &rule.image_path {
                if crate::config::resolve_safe_upload_path(dir, img).is_err() {
                    rule.image_path = None;
                }
            }
            if let Some(fp) = &rule.file_path {
                if crate::config::resolve_safe_upload_path(dir, fp).is_err() {
                    rule.file_path = None;
                }
            }
        }
        if rule.image_path.is_some() && rule.file_path.is_some() {
            rule.file_path = None;
        }
        rule.priority = rule.priority.clamp(1, 999);
        if rule.reply_text.chars().count() > 8192 {
            rule.reply_text = rule.reply_text.chars().take(8192).collect();
        }
        if rule.ai_prompt.chars().count() > 4000 {
            rule.ai_prompt = rule.ai_prompt.chars().take(4000).collect();
        }
        if !matches!(rule.match_mode.as_str(), "contains" | "regex" | "any") {
            rule.match_mode = "contains".to_string();
        }
        rule.keywords = rule
            .keywords
            .into_iter()
            .map(|k| k.trim().chars().take(200).collect::<String>())
            .filter(|k| !k.is_empty())
            .take(200)
            .collect();
        rule.exclude_keywords = rule
            .exclude_keywords
            .into_iter()
            .map(|k| k.trim().chars().take(200).collect::<String>())
            .filter(|k| !k.is_empty())
            .take(200)
            .collect();
        if rule.match_mode == "regex" {
            let wo = crate::models::WatchOptions {
                history_limit: None,
                keywords: rule.keywords.clone(),
                exclude_keywords: rule.exclude_keywords.clone(),
                match_mode: "regex".into(),
            };
            let exclude_invalid = rule.exclude_keywords.iter().any(|kw| {
                regex::RegexBuilder::new(kw)
                    .size_limit(256 * 1024)
                    .dfa_size_limit(256 * 1024)
                    .build()
                    .is_err()
            });
            if crate::telegram::direct_ops::KeywordMatcher::build(&wo).is_err() || exclude_invalid {
                rule.match_mode = "contains".to_string();
            }
        }
        // 限制冷却分钟上限为 1 年（525,600 分钟），防止超大 u64 强转 i64 溢出为负数
        rule.cooldown_minutes = rule.cooldown_minutes.min(525_600);
        if !matches!(rule.parse_mode.as_str(), "plain" | "markdown" | "html") {
            rule.parse_mode = "plain".to_string();
        }
        rule.auto_lead_tag = rule
            .auto_lead_tag
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .take(40)
            .collect();
        if !matches!(
            rule.auto_lead_status.as_str(),
            "" | "contacted" | "replied" | "converted"
        ) {
            rule.auto_lead_status.clear();
        }
        let assign_trim = rule.auto_assign_to.trim();
        rule.auto_assign_to = if assign_trim == "__round_robin__" {
            "__round_robin__".to_string()
        } else {
            assign_trim
                .trim_start_matches('@')
                .trim()
                .chars()
                .take(64)
                .collect()
        };
        rule.scene = match rule.scene.trim().to_ascii_lowercase().as_str() {
            "dm" => "dm".to_string(),
            "group" if rule.match_mode != "any" => "group".to_string(),
            _ => "all".to_string(),
        };
        rule.account_tags = Self::normalize_restored_tags(rule.account_tags);
        let mut seen_kb_cats = HashSet::new();
        rule.kb_categories = rule
            .kb_categories
            .into_iter()
            .map(|c| {
                c.trim()
                    .trim_start_matches('#')
                    .trim()
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(40)
                    .collect::<String>()
                    .trim()
                    .to_string()
            })
            .filter(|c| !c.is_empty() && seen_kb_cats.insert(c.to_ascii_lowercase()))
            .take(20)
            .collect();
        Some(rule)
    }

    /// 规范化恢复出的标签列表（去前导 `#`、去控制字符、去重、单条截断 32 字符，上限 20 条）。
    pub(crate) fn normalize_restored_tags(tags: Vec<String>) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for raw in tags {
            let clean: String = raw
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(32)
                .collect::<String>()
                .trim()
                .to_string();
            if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
                out.push(clean);
                if out.len() >= 20 {
                    break;
                }
            }
        }
        out
    }

    /// 校验待恢复 API Key 合法性（必须为 64 位十六进制 SHA-256 哈希且角色合法）。
    pub(crate) fn is_restored_api_key_valid(key: &ApiKeyRecord) -> bool {
        let h = key.key_hash.trim();
        h.len() == 64
            && h.bytes().all(|b| b.is_ascii_hexdigit())
            && matches!(key.role.as_str(), "admin" | "operator" | "support")
    }

    /// 过滤备份中的非法代理池节点（防止篡改备份注入非法端口或含控制字符的主机地址）。
    pub(crate) fn filter_valid_restored_proxies(entries: Vec<ProxyPoolEntry>) -> Vec<ProxyPoolEntry> {
        entries
            .into_iter()
            .filter(|p| {
                let cfg = crate::models::ProxyConfig {
                    proxy_type: p.proxy_type,
                    addr: p.addr.trim().to_string(),
                    port: p.port,
                    username: p.username.clone(),
                    password: p.password.clone(),
                };
                crate::telegram::proxy::validate_proxy(&cfg).is_ok()
            })
            .collect()
    }

    /// 校验待恢复子账号合法性（禁止空 ID、超长用户名截断碰撞、非法角色、伪造哈希或与主管理员重名）。
    pub(crate) fn is_restored_panel_user_valid(user: &PanelUser, admin_username: &str) -> bool {
        let uid = user.id.trim();
        let uname = user.username.trim();
        let hash = user.password_hash.trim();
        if uid.is_empty()
            || uid.chars().count() > 191
            || uname.is_empty()
            || uname.chars().count() > 191
            || hash.is_empty()
        {
            return false;
        }
        if !admin_username.is_empty() && uname.eq_ignore_ascii_case(admin_username.trim()) {
            return false;
        }
        if matches!(
            uname.to_ascii_lowercase().as_str(),
            "__self__" | "__round_robin__" | "__unassigned__"
        ) {
            return false;
        }
        if !matches!(user.role.as_str(), "admin" | "operator" | "support") {
            return false;
        }
        hash.starts_with("v3:") || hash.starts_with("v2:") || hash.starts_with("v1:")
    }

    /// 规范化待恢复的 CRM 线索记录（剔除非法 `user_id`、清洗并限长文本字段，约束状态枚举）。
    pub(crate) fn sanitize_restored_leads(entries: Vec<LeadPoolEntry>) -> Vec<LeadPoolEntry> {
        entries
            .into_iter()
            .filter(|e| e.user_id > 0)
            .map(|mut e| {
                e.username = e
                    .username
                    .trim()
                    .trim_start_matches('@')
                    .chars()
                    .take(64)
                    .collect();
                e.name = e.name.trim().chars().take(120).collect();
                e.phone = e.phone.trim().chars().take(40).collect();
                e.source_group = e.source_group.trim().chars().take(120).collect();
                e.source = e.source.trim().chars().take(40).collect();
                e.last_seen_label = e.last_seen_label.trim().chars().take(40).collect();
                e.tag = e
                    .tag
                    .trim()
                    .trim_start_matches('#')
                    .trim()
                    .chars()
                    .take(40)
                    .collect();
                e.note = e.note.trim().chars().take(400).collect();
                e.status = normalize_lead_status(&e.status).to_string();
                e.follow_up_count = e.follow_up_count.min(i32::MAX as u32);
                e
            })
            .collect()
    }

    /// 规范化待恢复的客服会话备注（要求 `account_id` 非空且 `dialog_id != 0`，清洗坐席/备注长度，约束状态枚举）。
    pub(crate) fn sanitize_restored_dialog_note(mut dn: DialogNoteRecord) -> Option<DialogNoteRecord> {
        dn.account_id = dn.account_id.trim().to_string();
        if dn.account_id.is_empty() || dn.dialog_id == 0 || dn.dialog_id == i64::MIN {
            return None;
        }
        dn.assignee = dn
            .assignee
            .trim()
            .trim_start_matches('@')
            .trim()
            .chars()
            .take(64)
            .collect();
        dn.note = dn.note.trim().chars().take(480).collect();
        dn.follow_up_at = dn.follow_up_at.trim().chars().take(32).collect();
        if !matches!(dn.status.as_str(), "open" | "following" | "resolved") {
            dn.status = "open".to_string();
        }
        Some(dn)
    }

    /// 规范化待恢复的话术模板（剔除空 ID/名称/正文并限长，保持与在线创建接口一致）。
    pub(crate) fn sanitize_restored_template(mut tpl: MessageTemplate) -> Option<MessageTemplate> {
        tpl.id = tpl.id.trim().chars().take(128).collect();
        tpl.name = tpl.name.trim().chars().take(120).collect();
        tpl.category = tpl.category.trim().chars().take(64).collect();
        tpl.content = tpl.content.trim().chars().take(16_384).collect();
        if tpl.id.is_empty() || tpl.name.is_empty() || tpl.content.is_empty() {
            return None;
        }
        Some(tpl)
    }

    /// 规范化待恢复的知识库条目（剔除空 ID/标题/正文并限长，裁剪关键词列表与优先级）。
    pub(crate) fn sanitize_restored_kb_entry(
        mut kb: KnowledgeBaseEntry,
    ) -> Option<KnowledgeBaseEntry> {
        kb.id = kb.id.trim().chars().take(128).collect();
        kb.title = kb.title.trim().chars().take(120).collect();
        kb.category = kb.category.trim().chars().take(64).collect();
        kb.content = kb.content.trim().chars().take(8192).collect();
        if kb.id.is_empty() || kb.title.is_empty() || kb.content.is_empty() {
            return None;
        }
        kb.keywords = kb
            .keywords
            .into_iter()
            .map(|k| k.trim().chars().take(200).collect::<String>())
            .filter(|k| !k.is_empty())
            .take(200)
            .collect();
        kb.priority = kb.priority.clamp(1, 999);
        Some(kb)
    }

    /// 规范化待恢复的群发目标预设（剔除空 ID/名称与 `group_id == 0`/空账号无效目标，清洗非法 `topic_id <= 0` 并限制目标数上限）。
    pub(crate) fn sanitize_restored_target_preset(mut preset: TargetPreset) -> Option<TargetPreset> {
        preset.id = preset.id.trim().to_string();
        preset.name = preset.name.trim().to_string();
        if preset.id.is_empty() || preset.name.is_empty() {
            return None;
        }
        let mut clean_targets = Vec::with_capacity(preset.targets.len().min(10_000));
        for mut t in preset.targets {
            t.account_id = t.account_id.trim().to_string();
            if t.account_id.is_empty() || t.group_id == 0 || t.group_id == i64::MIN {
                continue;
            }
            if matches!(t.topic_id, Some(tid) if tid <= 0) {
                t.topic_id = None;
            }
            clean_targets.push(t);
            if clean_targets.len() >= 10_000 {
                break;
            }
        }
        if clean_targets.is_empty() {
            return None;
        }
        preset.targets = clean_targets;
        Some(preset)
    }

    /// 规范化待恢复的频道搬运预设：清洗空账号/零群 ID/非法话题 ID、限制长度与规模，并拦截源与目标重合的自转发死循环预设。
    pub(crate) fn sanitize_restored_relay_preset(
        mut preset: crate::models::RelayPreset,
    ) -> Option<crate::models::RelayPreset> {
        preset.id = preset.id.trim().chars().take(128).collect();
        preset.name = preset.name.trim().chars().take(80).collect();
        if preset.id.is_empty() || preset.name.is_empty() {
            return None;
        }
        let mut seen_src = HashSet::new();
        preset.sources = preset
            .sources
            .into_iter()
            .map(|mut s| {
                s.account_id = s.account_id.trim().to_string();
                if s.topic_id.is_some_and(|v| v <= 0) {
                    s.topic_id = None;
                }
                s
            })
            .filter(|s| {
                !s.account_id.is_empty()
                    && s.group_id != 0
                    && s.group_id != i64::MIN
                    && seen_src.insert((s.account_id.clone(), s.group_id, s.topic_id))
            })
            .take(20)
            .collect();
        let mut seen_tgt = HashSet::new();
        preset.targets = preset
            .targets
            .into_iter()
            .map(|mut t| {
                t.account_id = t.account_id.trim().to_string();
                if t.topic_id.is_some_and(|v| v <= 0) {
                    t.topic_id = None;
                }
                t
            })
            .filter(|t| {
                !t.account_id.is_empty()
                    && t.group_id != 0
                    && t.group_id != i64::MIN
                    && seen_tgt.insert((t.account_id.clone(), t.group_id, t.topic_id))
            })
            .take(50)
            .collect();
        if !preset.sources.is_empty()
            && !preset.targets.is_empty()
            && !crate::api::growth::find_self_relay_overlap(&preset.sources, &preset.targets)
                .is_empty()
        {
            return None;
        }
        preset.poll_interval_secs = preset.poll_interval_secs.clamp(5, 3600);
        preset.send_interval = preset.send_interval.min(3600);
        preset.send_interval_max = preset
            .send_interval_max
            .filter(|&m| m > 0)
            .map(|m| m.clamp(preset.send_interval, 3600));
        preset.include_keywords.truncate(50);
        preset.exclude_keywords.truncate(50);
        preset.replacements.truncate(40);
        for rep in &mut preset.replacements {
            rep.find = rep.find.trim().chars().take(200).collect();
            rep.replace = rep.replace.chars().take(500).collect();
            if rep.is_regex
                && regex::RegexBuilder::new(&rep.find)
                    .size_limit(256 * 1024)
                    .dfa_size_limit(256 * 1024)
                    .build()
                    .is_err()
            {
                rep.is_regex = false;
            }
        }
        preset.replacements.retain(|r| !r.find.is_empty());
        preset.prepend_header = preset.prepend_header.trim().chars().take(500).collect();
        preset.append_footer = preset.append_footer.trim().chars().take(1000).collect();
        preset.ai_prompt = preset.ai_prompt.trim().chars().take(1200).collect();
        preset.standby_tag = preset
            .standby_tag
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .take(40)
            .collect();
        preset.backfill_count = preset.backfill_count.min(30);
        preset.dedup_window_mins = preset.dedup_window_mins.min(10_080);
        preset.min_text_len = preset.min_text_len.min(2_000);
        preset.publish_bot_id = preset.publish_bot_id.trim().chars().take(64).collect();
        preset.publish_bot_targets =
            crate::tasks::workers::normalize_bot_relay_targets(&preset.publish_bot_targets);
        if !preset.sources.is_empty()
            && !preset.publish_bot_targets.is_empty()
            && !crate::tasks::workers::find_bot_relay_self_loop(
                &preset.sources,
                &preset.publish_bot_targets,
            )
            .is_empty()
        {
            return None;
        }
        let raw_bot_btns = std::mem::take(&mut preset.publish_bot_buttons);
        preset.publish_bot_buttons = Self::sanitize_restored_inline_buttons(raw_bot_btns);
        preset.publish_bot_auto_delete_after_mins =
            preset.publish_bot_auto_delete_after_mins.min(1_440);
        Some(preset)
    }

    /// 规范化待恢复的群组资产标注（清洗标签 `#` 前缀并限制标签数 ≤10、备注 ≤200 字）。
    pub(crate) fn sanitize_restored_group_annotation(
        mut ann: crate::models::GroupAnnotation,
    ) -> Option<crate::models::GroupAnnotation> {
        if ann.group_id == 0 || ann.group_id == i64::MIN {
            return None;
        }
        let mut tags = Self::normalize_restored_tags(ann.tags);
        tags.truncate(10);
        ann.tags = tags;
        ann.note = ann.note.trim().chars().take(200).collect();
        Some(ann)
    }

    /// 创建仅当前用户可读写的临时目录（Unix 下从创建伊始即设 `0700` 权限，消除 `/tmp` 权限竞争窗口）。
    fn create_private_temp_dir(prefix: &str) -> AppResult<PathBuf> {
        let tmp = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&tmp)?;
        Ok(tmp)
    }

    /// 从本系统导出的 MySQL JSON 快照 ZIP 或 SQLite 备份 ZIP 幂等恢复核心配置与防重账本（仅单测便捷入口；生产请调用 [`Self::restore_from_backup_zip_safe`]）。
    #[cfg(test)]
    pub fn restore_from_backup_zip(&self, zip_bytes: &[u8]) -> AppResult<BackupRestoreReport> {
        self.restore_from_backup_zip_safe(zip_bytes, None, "")
    }

    /// 只读预检备份 ZIP 内容与格式（执行与正式恢复一致的 64 MB / 128 MB ZIP 炸弹安全边界），
    /// 返回快照格式、导出时间及各模块记录数，绝不修改当前线上数据库。
    pub fn inspect_backup_zip(zip_bytes: &[u8]) -> AppResult<BackupInspectReport> {
        const MAX_BACKUP_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
        const MAX_BACKUP_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes))
            .map_err(|e| AppError::bad_request(format!("无效的备份 ZIP 文件: {e}")))?;

        let file_count = archive.len();
        let mut total_extracted: u64 = 0;
        let mut read_entry = |arc: &mut zip::ZipArchive<Cursor<&[u8]>>,
                              name: &str|
         -> AppResult<Option<Vec<u8>>> {
            let file = match arc.by_name(name) {
                Ok(f) => f,
                Err(_) => return Ok(None),
            };
            let remaining = MAX_BACKUP_TOTAL_BYTES.saturating_sub(total_extracted);
            let limit = MAX_BACKUP_ENTRY_BYTES.min(remaining);
            if limit == 0 {
                return Err(AppError::bad_request(
                    "备份 ZIP 累计解压体积超过安全上限（128 MB），已拒绝读取",
                ));
            }
            let bytes = read_zip_entry_limited(file, limit, name)?;
            total_extracted = total_extracted.saturating_add(bytes.len() as u64);
            Ok(Some(bytes))
        };

        let is_json_snapshot = archive.by_name("backup_meta.json").is_ok()
            || archive.by_name("settings.json").is_ok()
            || archive.by_name("templates.json").is_ok();

        let mut report = BackupInspectReport {
            file_count,
            ..Default::default()
        };

        if is_json_snapshot {
            report.source_format = "json_snapshot".to_string();
            if let Some(bytes) = read_entry(&mut archive, "backup_meta.json")? {
                if let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if let Some(ts) = meta.get("exported_at").and_then(|v| v.as_str()) {
                        report.exported_at = ts.to_string();
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "settings.json")? {
                report.has_settings = serde_json::from_slice::<AppSettings>(&bytes).is_ok();
            }
            let count_json_array = |opt: Option<Vec<u8>>| -> usize {
                opt.and_then(|b| serde_json::from_slice::<Vec<serde_json::Value>>(&b).ok())
                    .map(|v| v.len())
                    .unwrap_or(0)
            };
            report.accounts = count_json_array(read_entry(&mut archive, "accounts.json")?);
            report.templates = count_json_array(read_entry(&mut archive, "templates.json")?);
            report.target_presets =
                count_json_array(read_entry(&mut archive, "target_presets.json")?);
            report.relay_presets =
                count_json_array(read_entry(&mut archive, "relay_presets.json")?);
            report.group_annotations =
                count_json_array(read_entry(&mut archive, "group_annotations.json")?);
            report.account_roles =
                count_json_array(read_entry(&mut archive, "account_roles.json")?);
            report.scheduled_jobs =
                count_json_array(read_entry(&mut archive, "scheduled_jobs.json")?);
            report.auto_reply_rules =
                count_json_array(read_entry(&mut archive, "auto_reply_rules.json")?);
            report.knowledge_base =
                count_json_array(read_entry(&mut archive, "knowledge_base.json")?);
            report.api_keys = count_json_array(read_entry(&mut archive, "api_keys.json")?);
            report.panel_users = count_json_array(read_entry(&mut archive, "panel_users.json")?);
            report.dedup_entries = count_json_array(read_entry(&mut archive, "dedup.json")?);
            report.daily_quotas =
                count_json_array(read_entry(&mut archive, "daily_quotas.json")?);
            report.lead_pool = count_json_array(read_entry(&mut archive, "lead_pool.json")?);
            report.dialog_notes =
                count_json_array(read_entry(&mut archive, "dialog_notes.json")?);
            report.proxy_pool = count_json_array(read_entry(&mut archive, "proxy_pool.json")?);
            report.pending_auto_deletes =
                count_json_array(read_entry(&mut archive, "pending_auto_deletes.json")?);
            report.pending_bot_auto_deletes =
                count_json_array(read_entry(&mut archive, "pending_bot_auto_deletes.json")?);
            report.managed_bots =
                count_json_array(read_entry(&mut archive, "managed_bots.json")?);
            report.bot_subscribers =
                count_json_array(read_entry(&mut archive, "bot_subscribers.json")?);
            report.role_digest_drafts =
                count_json_array(read_entry(&mut archive, "role_digest_drafts.json")?);
            report.bot_chat_messages =
                count_json_array(read_entry(&mut archive, "bot_chat_messages.json")?);
            if let Some(bytes) = read_entry(&mut archive, "lead_timeline.json")? {
                if let Ok(map) =
                    serde_json::from_slice::<HashMap<String, Vec<serde_json::Value>>>(&bytes)
                {
                    report.lead_timeline_events = map.values().map(|v| v.len()).sum();
                }
            }
            report.omni_inboxes =
                count_json_array(read_entry(&mut archive, "omni_inboxes.json")?);
            report.omni_conversations =
                count_json_array(read_entry(&mut archive, "omni_conversations.json")?);
            report.omni_messages =
                count_json_array(read_entry(&mut archive, "omni_messages.json")?);
            if let Some(bytes) = read_entry(&mut archive, "phone_resolve_results.json")? {
                if let Ok(map) =
                    serde_json::from_slice::<HashMap<String, Vec<serde_json::Value>>>(&bytes)
                {
                    report.phone_resolve_results = map.values().map(|v| v.len()).sum();
                }
            }
            report.total_uncompressed_bytes = total_extracted;
            return Ok(report);
        }

        let panel_bytes = match read_entry(&mut archive, "panel.sqlite3")? {
            Some(b) => Some(b),
            None => read_entry(&mut archive, "tg_panel.sqlite3")?,
        };
        let dedup_bytes = read_entry(&mut archive, "detection_sent.sqlite3")?;
        if panel_bytes.is_none() && dedup_bytes.is_none() {
            return Err(AppError::bad_request(
                "备份 ZIP 中未识别到有效的 JSON 快照或 SQLite 数据库文件",
            ));
        }

        report.source_format = "sqlite_backup".to_string();
        report.total_uncompressed_bytes = total_extracted;
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let tmp = Self::create_private_temp_dir("tg_panel_inspect")?;
        let _tmp_guard = TempDirGuard(tmp.clone());
        let db_path = tmp.join("panel.sqlite3");
        let dedup_path = tmp.join("detection_sent.sqlite3");
        let logs_path = tmp.join("tasks.jsonl");
        if let Some(b) = panel_bytes {
            crate::config::write_private_file(&db_path, &b)?;
        }
        if let Some(b) = dedup_bytes {
            crate::config::write_private_file(&dedup_path, &b)?;
        }
        let snap = SqliteStore::read_snapshot(&db_path, &dedup_path, &logs_path).map_err(|e| {
            AppError::bad_request(format!("备份 ZIP 中的 SQLite 数据库文件损坏或不可读: {e}"))
        })?;
        drop(_tmp_guard);

        report.has_settings = snap.app_settings.is_some();
        report.accounts = snap.accounts.len();
        report.templates = snap.templates.len();
        report.target_presets = snap.target_presets.len();
        report.relay_presets = snap.relay_presets.len();
        report.group_annotations = snap.group_annotations.len();
        report.account_roles = snap.account_roles.len();
        report.scheduled_jobs = snap.scheduled_jobs.len();
        report.auto_reply_rules = snap.auto_reply_rules.len();
        report.knowledge_base = snap.knowledge_base.len();
        report.api_keys = snap.api_keys.len();
        report.panel_users = snap.panel_users.len();
        report.dedup_entries = snap.dedup_entries.len();
        report.daily_quotas = snap.daily_quotas.len();
        report.lead_pool = snap.lead_pool.len();
        report.dialog_notes = snap.dialog_notes.len();
        report.proxy_pool = snap.proxy_pool.len();
        report.pending_auto_deletes = snap.pending_auto_deletes.len();
        report.pending_bot_auto_deletes = snap.pending_bot_auto_deletes.len();
        report.managed_bots = snap.managed_bots.len();
        report.bot_subscribers = snap.bot_subscribers.len();
        report.role_digest_drafts = snap.role_digest_drafts.len();
        report.bot_chat_messages = snap.bot_chat_messages.len();
        report.lead_timeline_events = snap.lead_timeline.values().map(|v| v.len()).sum();
        report.omni_inboxes = snap.omni_inboxes.len();
        report.omni_conversations = snap.omni_conversations.len();
        report.omni_messages = snap.omni_messages.len();
        report.phone_resolve_results = snap.phone_resolve_results.values().map(|v| v.len()).sum();
        Ok(report)
    }

    /// 从备份 ZIP 安全恢复核心配置与防重账本：
    /// - 限制单文件 64 MB / 整包 128 MB 真实解压字节，抵御 ZIP 炸弹；
    /// - 对恢复出的设置（Webhook/Bot Token）、定时任务/自动回复配图路径与 RBAC 子账号角色执行与在线接口一致的安全清理。
    pub fn restore_from_backup_zip_safe(
        &self,
        zip_bytes: &[u8],
        uploads_dir: Option<&Path>,
        admin_username: &str,
    ) -> AppResult<BackupRestoreReport> {
        const MAX_BACKUP_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
        const MAX_BACKUP_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes))
            .map_err(|e| AppError::bad_request(format!("无效的备份 ZIP 文件: {e}")))?;

        let mut total_extracted: u64 = 0;
        let mut read_entry = |arc: &mut zip::ZipArchive<Cursor<&[u8]>>,
                              name: &str|
         -> AppResult<Option<Vec<u8>>> {
            let file = match arc.by_name(name) {
                Ok(f) => f,
                Err(_) => return Ok(None),
            };
            let remaining = MAX_BACKUP_TOTAL_BYTES.saturating_sub(total_extracted);
            let limit = MAX_BACKUP_ENTRY_BYTES.min(remaining);
            if limit == 0 {
                return Err(AppError::bad_request(
                    "备份 ZIP 累计解压体积超过安全上限（128 MB），已拒绝恢复",
                ));
            }
            let bytes = read_zip_entry_limited(file, limit, name)?;
            total_extracted = total_extracted.saturating_add(bytes.len() as u64);
            Ok(Some(bytes))
        };

        let is_json_snapshot = archive.by_name("backup_meta.json").is_ok()
            || archive.by_name("settings.json").is_ok()
            || archive.by_name("templates.json").is_ok();

        let mut report = BackupRestoreReport::default();

        if is_json_snapshot {
            report.source_format = "json_snapshot".to_string();
            if let Some(bytes) = read_entry(&mut archive, "settings.json")? {
                if let Ok(settings) = serde_json::from_slice::<AppSettings>(&bytes) {
                    let safe_settings = Self::sanitize_restored_settings(settings);
                    self.save_settings(&safe_settings)?;
                    report.settings += 1;
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "templates.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<MessageTemplate>>(&bytes) {
                    for tpl in list.into_iter().filter_map(Self::sanitize_restored_template) {
                        self.upsert_template(&tpl)?;
                        report.templates += 1;
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "target_presets.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<TargetPreset>>(&bytes) {
                    for preset in list
                        .into_iter()
                        .filter_map(Self::sanitize_restored_target_preset)
                    {
                        self.upsert_target_preset(&preset)?;
                        report.target_presets += 1;
                    }
                }
            }
            // 先合并托管 Bot 并记录身份去重映射（旧 ID → 规范 ID），供定时计划、频道搬运预设、订阅者及待撤回队列联动重写
            let mut bot_id_remap: HashMap<String, String> = HashMap::new();
            if let Some(bytes) = read_entry(&mut archive, "managed_bots.json")? {
                if let Ok(list) =
                    serde_json::from_slice::<Vec<crate::models::ManagedBotRecord>>(&bytes)
                {
                    let valid: Vec<_> = list
                        .into_iter()
                        .filter_map(Self::sanitize_restored_managed_bot)
                        .collect();
                    if let Ok((added, remap)) = self.merge_managed_bots_with_remap(valid) {
                        report.managed_bots += added;
                        bot_id_remap = remap;
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "scheduled_jobs.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<ScheduledJob>>(&bytes) {
                    for job in list {
                        if let Some(mut safe_job) = Self::sanitize_restored_job(job, uploads_dir) {
                            Self::remap_scheduled_job_bot_ids(&mut safe_job, &bot_id_remap);
                            self.upsert_scheduled_job(&safe_job)?;
                            report.scheduled_jobs += 1;
                        }
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "dedup.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<DedupEntry>>(&bytes) {
                    report.dedup_entries += self.dedup_import_batch(&list)?;
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "auto_reply_rules.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<AutoReplyRule>>(&bytes) {
                    for rule in list {
                        if let Some(safe_rule) = Self::sanitize_restored_rule(rule, uploads_dir) {
                            if self.upsert_auto_reply_rule(&safe_rule).is_ok() {
                                report.auto_reply_rules += 1;
                            }
                        }
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "panel_users.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<PanelUserBackupRecord>>(&bytes) {
                    for rec in list {
                        let mut user: PanelUser = rec.into();
                        user.username = user.username.trim().to_string();
                        // 仅恢复角色合法、密码哈希有效、不与主管理员重名且无唯一键冲突的子账号
                        if !Self::is_restored_panel_user_valid(&user, admin_username) {
                            continue;
                        }
                        user.allowed_tags = if user.role == "admin" {
                            Vec::new()
                        } else {
                            Self::normalize_restored_tags(user.allowed_tags)
                        };
                        if let Some(existing) = self.get_panel_user_by_username(&user.username)? {
                            if existing.id != user.id {
                                continue;
                            }
                        }
                        if self.upsert_panel_user(&user).is_ok() {
                            report.panel_users += 1;
                        }
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "daily_quotas.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<DailyQuotaRow>>(&bytes) {
                    for q in &list {
                        if q.account_id.trim().is_empty()
                            || chrono::NaiveDate::parse_from_str(q.day.trim(), "%Y-%m-%d").is_err()
                        {
                            continue;
                        }
                        if self.upsert_daily_quota_row(q).is_ok() {
                            report.daily_quotas += 1;
                        }
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "lead_pool.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<LeadPoolEntry>>(&bytes) {
                    let clean = Self::sanitize_restored_leads(list);
                    if !clean.is_empty() {
                        report.lead_pool += self.upsert_leads(&clean).unwrap_or(0);
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "dialog_notes.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<DialogNoteRecord>>(&bytes) {
                    for dn in list.into_iter().filter_map(Self::sanitize_restored_dialog_note) {
                        if self.upsert_dialog_note(&dn).is_ok() {
                            report.dialog_notes += 1;
                        }
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "proxy_pool.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<ProxyPoolEntry>>(&bytes) {
                    let valid = Self::filter_valid_restored_proxies(list);
                    if !valid.is_empty() {
                        report.proxy_pool += self.upsert_proxy_pool_entries(&valid).unwrap_or(0);
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "knowledge_base.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<KnowledgeBaseEntry>>(&bytes) {
                    for kb in list.into_iter().filter_map(Self::sanitize_restored_kb_entry) {
                        if self.upsert_kb_entry(&kb).is_ok() {
                            report.knowledge_base += 1;
                        }
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "api_keys.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<ApiKeyBackupRecord>>(&bytes) {
                    for rec in list {
                        let mut key: ApiKeyRecord = rec.into();
                        key.key_hash = key.key_hash.trim().to_string();
                        if key.id.trim().is_empty() || !Self::is_restored_api_key_valid(&key) {
                            continue;
                        }
                        // 防 key_hash 唯一键碰撞：与子账号同名校验一致，禁止异 ID 覆盖既有密钥权限
                        if let Some(existing) = self.get_api_key_by_hash(&key.key_hash)? {
                            if existing.id != key.id {
                                continue;
                            }
                        }
                        key.allowed_tags = if key.role == "admin" {
                            Vec::new()
                        } else {
                            Self::normalize_restored_tags(key.allowed_tags)
                        };
                        if self.upsert_api_key(&key).is_ok() {
                            report.api_keys += 1;
                        }
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "relay_presets.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<crate::models::RelayPreset>>(&bytes) {
                    let valid: Vec<_> = list
                        .into_iter()
                        .filter_map(Self::sanitize_restored_relay_preset)
                        .map(|mut p| {
                            Self::remap_relay_preset_bot_id(&mut p, &bot_id_remap);
                            p
                        })
                        .collect();
                    report.relay_presets += self.merge_relay_presets(valid).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "group_annotations.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<crate::models::GroupAnnotation>>(&bytes) {
                    let valid: Vec<_> = list
                        .into_iter()
                        .filter_map(Self::sanitize_restored_group_annotation)
                        .collect();
                    report.group_annotations += self.merge_group_annotations(valid).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "account_roles.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<crate::models::AccountRoleProfile>>(&bytes) {
                    let valid: Vec<_> = list
                        .into_iter()
                        .filter(|r| !r.id.trim().is_empty() && !r.name.trim().is_empty())
                        .map(|mut r| {
                            Self::remap_account_role_bot_id(&mut r, &bot_id_remap);
                            r
                        })
                        .collect();
                    report.account_roles += self.merge_account_roles(valid).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "role_digest_seen.json")? {
                if let Ok(map) =
                    serde_json::from_slice::<HashMap<String, Vec<(String, i64)>>>(&bytes)
                {
                    let _ = self.merge_role_digest_seen_map(map);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "role_engage_memory.json")? {
                if let Ok(map) =
                    serde_json::from_slice::<HashMap<String, Vec<(String, i64, String)>>>(&bytes)
                {
                    let _ = self.merge_role_engage_memory_map(map);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "engage_write_block.json")? {
                if let Ok(map) = serde_json::from_slice::<HashMap<String, (i64, String)>>(&bytes) {
                    let _ = self.merge_engage_write_block_map(map);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "scheduled_job_fail_streaks.json")? {
                if let Ok(map) = serde_json::from_slice::<HashMap<String, u32>>(&bytes) {
                    let _ = self.merge_scheduled_job_fail_streaks_map(map);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "role_source_health.json")? {
                if let Ok(map) = serde_json::from_slice::<
                    HashMap<String, Vec<crate::models::RoleSourceHealthRecord>>,
                >(&bytes)
                {
                    let _ = self.merge_role_source_health_map(map);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "proxy_patrol_last_summary.json")? {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if val.is_object() {
                        let _ = self.merge_proxy_patrol_last_summary(val);
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "role_invite_ledger.json")? {
                if let Ok(map) =
                    serde_json::from_slice::<HashMap<String, Vec<(String, i64)>>>(&bytes)
                {
                    let _ = self.merge_role_invite_ledger_map(map);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "role_digest_drafts.json")? {
                if let Ok(list) =
                    serde_json::from_slice::<Vec<crate::models::RoleDigestDraft>>(&bytes)
                {
                    report.role_digest_drafts += self.merge_role_digest_drafts(list).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "bot_chat_messages.json")? {
                if let Ok(mut list) =
                    serde_json::from_slice::<Vec<crate::models::BotChatMessageRecord>>(&bytes)
                {
                    if !bot_id_remap.is_empty() {
                        for m in &mut list {
                            if let Some(canonical) = bot_id_remap.get(m.bot_id.trim()) {
                                m.bot_id = canonical.clone();
                            }
                        }
                    }
                    report.bot_chat_messages += self.merge_bot_chat_messages(list).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "lead_timeline.json")? {
                if let Ok(map) = serde_json::from_slice::<
                    HashMap<i64, Vec<crate::models::LeadTimelineEvent>>,
                >(&bytes)
                {
                    report.lead_timeline_events += self.merge_lead_timeline_map(map).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "omni_inboxes.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<crate::models::OmniInbox>>(&bytes) {
                    report.omni_inboxes += self.merge_omni_inboxes(list).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "omni_contacts.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<crate::models::OmniContact>>(&bytes)
                {
                    let _ = self.merge_omni_contacts_batch(list);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "omni_contact_inboxes.json")? {
                if let Ok(list) =
                    serde_json::from_slice::<Vec<crate::models::OmniContactInbox>>(&bytes)
                {
                    let _ = self.merge_omni_contact_inboxes_batch(list);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "omni_conversations.json")? {
                if let Ok(list) =
                    serde_json::from_slice::<Vec<crate::models::OmniConversation>>(&bytes)
                {
                    report.omni_conversations +=
                        self.merge_omni_conversations_batch(list).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "omni_messages.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<crate::models::OmniMessage>>(&bytes)
                {
                    report.omni_messages += self.merge_omni_messages_batch(list).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "omni_macros.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<crate::models::OmniMacro>>(&bytes) {
                    let _ = self.merge_omni_macros_batch(list);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "phone_resolve_results.json")? {
                if let Ok(map) = serde_json::from_slice::<
                    HashMap<String, Vec<crate::models::PhoneResolveResultRecord>>,
                >(&bytes)
                {
                    report.phone_resolve_results +=
                        self.merge_phone_resolve_results_map(map).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "auto_reply_unmatched.json")? {
                if let Ok(list) = serde_json::from_slice::<
                    Vec<crate::models::AutoReplyUnmatchedEntry>,
                >(&bytes)
                {
                    let _ = self.merge_auto_reply_unmatched(list);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "relay_source_health.json")? {
                if let Ok(list) = serde_json::from_slice::<
                    Vec<crate::models::RelaySourceHealthRecord>,
                >(&bytes)
                {
                    let _ = self.merge_relay_source_health(list);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "bot_subscribers.json")? {
                if let Ok(mut list) =
                    serde_json::from_slice::<Vec<crate::models::BotSubscriberRecord>>(&bytes)
                {
                    if !bot_id_remap.is_empty() {
                        for sub in &mut list {
                            if let Some(canonical) = bot_id_remap.get(sub.bot_id.trim()) {
                                sub.bot_id = canonical.clone();
                            }
                        }
                    }
                    report.bot_subscribers += self.merge_bot_subscribers(list).unwrap_or(0);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "warmup_runs.json")? {
                if let Ok(map) = serde_json::from_slice::<HashMap<String, u32>>(&bytes) {
                    let _ = self.merge_warmup_runs(&map);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "auto_reply_rule_stats.json")? {
                if let Ok(map) = serde_json::from_slice::<
                    HashMap<String, crate::models::AutoReplyRuleHitStats>,
                >(&bytes)
                {
                    let _ = self.merge_auto_reply_rule_stats(&map);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "auto_reply_cooldowns.json")? {
                if let Ok(list) = serde_json::from_slice::<Vec<(String, i64, String, i64)>>(&bytes)
                {
                    for (aid, peer_id, rid, ts) in &list {
                        let clean_aid = aid.trim();
                        let clean_rid = rid.trim();
                        if !Self::is_valid_auto_reply_cooldown_entry(
                            clean_aid, *peer_id, clean_rid, *ts,
                        ) {
                            continue;
                        }
                        let existing = self
                            .get_auto_reply_cooldown(clean_aid, *peer_id, clean_rid)
                            .ok()
                            .flatten()
                            .unwrap_or(0);
                        if *ts > existing {
                            let _ =
                                self.set_auto_reply_cooldown(clean_aid, *peer_id, clean_rid, *ts);
                        }
                    }
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "pending_auto_deletes.json")? {
                if let Ok(list) =
                    serde_json::from_slice::<Vec<crate::scheduler::PendingAutoDelete>>(&bytes)
                {
                    report.pending_auto_deletes +=
                        crate::scheduler::merge_pending_auto_deletes(self, &list);
                }
            }
            if let Some(bytes) = read_entry(&mut archive, "pending_bot_auto_deletes.json")? {
                if let Ok(mut list) =
                    serde_json::from_slice::<Vec<crate::scheduler::PendingBotAutoDelete>>(&bytes)
                {
                    if !bot_id_remap.is_empty() {
                        for item in &mut list {
                            if let Some(canonical) = bot_id_remap.get(item.bot_id.trim()) {
                                item.bot_id = canonical.clone();
                            }
                        }
                    }
                    report.pending_bot_auto_deletes +=
                        crate::scheduler::merge_pending_bot_auto_deletes(self, &list);
                }
            }
            return Ok(report);
        }

        // 否则按 SQLite 备份 ZIP 解析（`panel.sqlite3` / `tg_panel.sqlite3` 与 `detection_sent.sqlite3`）
        let panel_bytes = match read_entry(&mut archive, "panel.sqlite3")? {
            Some(b) => Some(b),
            None => read_entry(&mut archive, "tg_panel.sqlite3")?,
        };
        let dedup_bytes = read_entry(&mut archive, "detection_sent.sqlite3")?;
        if panel_bytes.is_none() && dedup_bytes.is_none() {
            return Err(AppError::bad_request(
                "备份 ZIP 中未识别到有效的 JSON 快照或 SQLite 数据库文件",
            ));
        }

        report.source_format = "sqlite_backup".to_string();
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let tmp = Self::create_private_temp_dir("tg_panel_restore")?;
        let _tmp_guard = TempDirGuard(tmp.clone());
        let db_path = tmp.join("panel.sqlite3");
        let dedup_path = tmp.join("detection_sent.sqlite3");
        let logs_path = tmp.join("tasks.jsonl");
        if let Some(b) = panel_bytes {
            crate::config::write_private_file(&db_path, &b)?;
        }
        if let Some(b) = dedup_bytes {
            crate::config::write_private_file(&dedup_path, &b)?;
        }

        let snap = SqliteStore::read_snapshot(&db_path, &dedup_path, &logs_path).map_err(|e| {
            AppError::bad_request(format!("备份 ZIP 中的 SQLite 数据库文件损坏或不可读: {e}"))
        })?;
        drop(_tmp_guard);

        if let Some(s) = snap.app_settings {
            let safe_settings = Self::sanitize_restored_settings(s);
            self.save_settings(&safe_settings)?;
            report.settings += 1;
        }
        for tpl in snap
            .templates
            .into_iter()
            .filter_map(Self::sanitize_restored_template)
        {
            self.upsert_template(&tpl)?;
            report.templates += 1;
        }
        for preset in snap
            .target_presets
            .into_iter()
            .filter_map(Self::sanitize_restored_target_preset)
        {
            self.upsert_target_preset(&preset)?;
            report.target_presets += 1;
        }
        // 先合并托管 Bot 并记录身份去重映射（旧 ID → 规范 ID），确保定时计划、频道搬运预设、订阅者及待撤回队列均指向规范 Bot ID
        let mut bot_id_remap: HashMap<String, String> = HashMap::new();
        if !snap.managed_bots.is_empty() {
            let valid_bots: Vec<_> = snap
                .managed_bots
                .into_iter()
                .filter_map(Self::sanitize_restored_managed_bot)
                .collect();
            if let Ok((added, remap)) = self.merge_managed_bots_with_remap(valid_bots) {
                report.managed_bots += added;
                bot_id_remap = remap;
            }
        }
        for job in snap.scheduled_jobs {
            if let Some(mut safe_job) = Self::sanitize_restored_job(job, uploads_dir) {
                Self::remap_scheduled_job_bot_ids(&mut safe_job, &bot_id_remap);
                self.upsert_scheduled_job(&safe_job)?;
                report.scheduled_jobs += 1;
            }
        }
        report.dedup_entries += self.dedup_import_batch(&snap.dedup_entries)?;
        for rule in snap.auto_reply_rules {
            if let Some(safe_rule) = Self::sanitize_restored_rule(rule, uploads_dir) {
                if self.upsert_auto_reply_rule(&safe_rule).is_ok() {
                    report.auto_reply_rules += 1;
                }
            }
        }
        for mut user in snap.panel_users {
            user.username = user.username.trim().to_string();
            if !Self::is_restored_panel_user_valid(&user, admin_username) {
                continue;
            }
            user.allowed_tags = if user.role == "admin" {
                Vec::new()
            } else {
                Self::normalize_restored_tags(user.allowed_tags)
            };
            if let Some(existing) = self.get_panel_user_by_username(&user.username)? {
                if existing.id != user.id {
                    continue;
                }
            }
            if self.upsert_panel_user(&user).is_ok() {
                report.panel_users += 1;
            }
        }
        for q in &snap.daily_quotas {
            if q.account_id.trim().is_empty()
                || chrono::NaiveDate::parse_from_str(q.day.trim(), "%Y-%m-%d").is_err()
            {
                continue;
            }
            if self.upsert_daily_quota_row(q).is_ok() {
                report.daily_quotas += 1;
            }
        }
        let clean_leads = Self::sanitize_restored_leads(snap.lead_pool);
        if !clean_leads.is_empty() {
            report.lead_pool += self.upsert_leads(&clean_leads).unwrap_or(0);
        }
        for dn in snap
            .dialog_notes
            .into_iter()
            .filter_map(Self::sanitize_restored_dialog_note)
        {
            if self.upsert_dialog_note(&dn).is_ok() {
                report.dialog_notes += 1;
            }
        }
        let valid_proxies = Self::filter_valid_restored_proxies(snap.proxy_pool);
        if !valid_proxies.is_empty() {
            report.proxy_pool += self.upsert_proxy_pool_entries(&valid_proxies).unwrap_or(0);
        }
        for kb in snap
            .knowledge_base
            .into_iter()
            .filter_map(Self::sanitize_restored_kb_entry)
        {
            if self.upsert_kb_entry(&kb).is_ok() {
                report.knowledge_base += 1;
            }
        }
        for mut key in snap.api_keys {
            key.key_hash = key.key_hash.trim().to_string();
            if key.id.trim().is_empty() || !Self::is_restored_api_key_valid(&key) {
                continue;
            }
            if let Some(existing) = self.get_api_key_by_hash(&key.key_hash)? {
                if existing.id != key.id {
                    continue;
                }
            }
            key.allowed_tags = if key.role == "admin" {
                Vec::new()
            } else {
                Self::normalize_restored_tags(key.allowed_tags)
            };
            if self.upsert_api_key(&key).is_ok() {
                report.api_keys += 1;
            }
        }
        let valid_relay_presets: Vec<_> = snap
            .relay_presets
            .into_iter()
            .filter_map(Self::sanitize_restored_relay_preset)
            .map(|mut p| {
                Self::remap_relay_preset_bot_id(&mut p, &bot_id_remap);
                p
            })
            .collect();
        report.relay_presets += self.merge_relay_presets(valid_relay_presets).unwrap_or(0);
        let valid_group_anns: Vec<_> = snap
            .group_annotations
            .into_iter()
            .filter_map(Self::sanitize_restored_group_annotation)
            .collect();
        report.group_annotations += self.merge_group_annotations(valid_group_anns).unwrap_or(0);
        if !snap.account_roles.is_empty() {
            let valid_roles: Vec<_> = snap
                .account_roles
                .into_iter()
                .filter(|r| !r.id.trim().is_empty() && !r.name.trim().is_empty())
                .map(|mut r| {
                    Self::remap_account_role_bot_id(&mut r, &bot_id_remap);
                    r
                })
                .collect();
            report.account_roles += self.merge_account_roles(valid_roles).unwrap_or(0);
        }
        if !snap.role_digest_seen.is_empty() {
            let _ = self.merge_role_digest_seen_map(snap.role_digest_seen);
        }
        if !snap.role_engage_memory.is_empty() {
            let _ = self.merge_role_engage_memory_map(snap.role_engage_memory);
        }
        if !snap.engage_write_block.is_empty() {
            let _ = self.merge_engage_write_block_map(snap.engage_write_block);
        }
        if !snap.scheduled_job_fail_streaks.is_empty() {
            let _ = self.merge_scheduled_job_fail_streaks_map(snap.scheduled_job_fail_streaks);
        }
        if !snap.role_source_health.is_empty() {
            let _ = self.merge_role_source_health_map(snap.role_source_health);
        }
        if let Some(patrol) = snap.proxy_patrol_last_summary {
            if patrol.is_object() {
                let _ = self.merge_proxy_patrol_last_summary(patrol);
            }
        }
        if !snap.role_invite_ledger.is_empty() {
            let _ = self.merge_role_invite_ledger_map(snap.role_invite_ledger);
        }
        if !snap.role_digest_drafts.is_empty() {
            report.role_digest_drafts += self
                .merge_role_digest_drafts(snap.role_digest_drafts)
                .unwrap_or(0);
        }
        if !snap.bot_chat_messages.is_empty() {
            let mut msgs = snap.bot_chat_messages;
            if !bot_id_remap.is_empty() {
                for m in &mut msgs {
                    if let Some(canonical) = bot_id_remap.get(m.bot_id.trim()) {
                        m.bot_id = canonical.clone();
                    }
                }
            }
            report.bot_chat_messages += self.merge_bot_chat_messages(msgs).unwrap_or(0);
        }
        if !snap.lead_timeline.is_empty() {
            report.lead_timeline_events += self
                .merge_lead_timeline_map(snap.lead_timeline)
                .unwrap_or(0);
        }
        if !snap.omni_inboxes.is_empty() {
            report.omni_inboxes += self.merge_omni_inboxes(snap.omni_inboxes).unwrap_or(0);
        }
        if !snap.omni_contacts.is_empty() {
            let _ = self.merge_omni_contacts_batch(snap.omni_contacts);
        }
        if !snap.omni_contact_inboxes.is_empty() {
            let _ = self.merge_omni_contact_inboxes_batch(snap.omni_contact_inboxes);
        }
        if !snap.omni_conversations.is_empty() {
            report.omni_conversations += self
                .merge_omni_conversations_batch(snap.omni_conversations)
                .unwrap_or(0);
        }
        if !snap.omni_messages.is_empty() {
            report.omni_messages += self
                .merge_omni_messages_batch(snap.omni_messages)
                .unwrap_or(0);
        }
        if !snap.omni_macros.is_empty() {
            let _ = self.merge_omni_macros_batch(snap.omni_macros);
        }
        if !snap.phone_resolve_results.is_empty() {
            report.phone_resolve_results += self
                .merge_phone_resolve_results_map(snap.phone_resolve_results)
                .unwrap_or(0);
        }
        if !snap.auto_reply_unmatched.is_empty() {
            let _ = self.merge_auto_reply_unmatched(snap.auto_reply_unmatched);
        }
        if !snap.relay_source_health.is_empty() {
            let _ = self.merge_relay_source_health(snap.relay_source_health);
        }
        if !snap.warmup_runs.is_empty() {
            let _ = self.merge_warmup_runs(&snap.warmup_runs);
        }
        if !snap.auto_reply_rule_stats.is_empty() {
            let _ = self.merge_auto_reply_rule_stats(&snap.auto_reply_rule_stats);
        }
        // 单调恢复有效自动回复冷却记录（与 MySQL 迁移保持一致，仅保留更大时间戳防止恢复后立即重复触达）
        for (aid, peer_id, rid, ts) in &snap.auto_reply_cooldowns {
            let clean_aid = aid.trim();
            let clean_rid = rid.trim();
            if !Self::is_valid_auto_reply_cooldown_entry(clean_aid, *peer_id, clean_rid, *ts) {
                continue;
            }
            let existing = self
                .get_auto_reply_cooldown(clean_aid, *peer_id, clean_rid)
                .ok()
                .flatten()
                .unwrap_or(0);
            if *ts > existing {
                let _ = self.set_auto_reply_cooldown(clean_aid, *peer_id, clean_rid, *ts);
            }
        }
        if !snap.pending_auto_deletes.is_empty() {
            report.pending_auto_deletes +=
                crate::scheduler::merge_pending_auto_deletes(self, &snap.pending_auto_deletes);
        }
        if !snap.bot_subscribers.is_empty() {
            let mut subs = snap.bot_subscribers;
            if !bot_id_remap.is_empty() {
                for sub in &mut subs {
                    if let Some(canonical) = bot_id_remap.get(sub.bot_id.trim()) {
                        sub.bot_id = canonical.clone();
                    }
                }
            }
            report.bot_subscribers += self.merge_bot_subscribers(subs).unwrap_or(0);
        }
        if !snap.pending_bot_auto_deletes.is_empty() {
            let mut pending_bot = snap.pending_bot_auto_deletes;
            if !bot_id_remap.is_empty() {
                for item in &mut pending_bot {
                    if let Some(canonical) = bot_id_remap.get(item.bot_id.trim()) {
                        item.bot_id = canonical.clone();
                    }
                }
            }
            report.pending_bot_auto_deletes +=
                crate::scheduler::merge_pending_bot_auto_deletes(self, &pending_bot);
        }
        Ok(report)
    }

    /// 全局互斥锁：协调养号任务累加、账号删除清理与备份恢复/迁移对 `account_warmup_runs_json` 的并发读写。
    pub(crate) fn warmup_runs_lock() -> &'static std::sync::Mutex<()> {
        static WARMUP_RUNS_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        WARMUP_RUNS_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调自动回复规则命中累加、重置与备份恢复/迁移对 `auto_reply_rule_stats_json` 的并发读写。
    pub(crate) fn auto_reply_rule_stats_lock() -> &'static std::sync::Mutex<()> {
        static AUTO_REPLY_RULE_STATS_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        AUTO_REPLY_RULE_STATS_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调群组资产标注保存与迁移合并。
    pub(crate) fn group_annotations_lock() -> &'static std::sync::Mutex<()> {
        static GROUP_ANNOTATIONS_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        GROUP_ANNOTATIONS_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调账号角色矩阵配置保存、定时触发更新、删号级联与备份恢复。
    pub(crate) fn account_roles_lock() -> &'static std::sync::Mutex<()> {
        static ACCOUNT_ROLES_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        ACCOUNT_ROLES_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调每日信息收集员跨运行去重指纹账本的读写与清理。
    pub(crate) fn role_digest_seen_lock() -> &'static std::sync::Mutex<()> {
        static ROLE_DIGEST_SEEN_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        ROLE_DIGEST_SEEN_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调气氛活跃员跨天按群发言防复读记忆。
    pub(crate) fn role_engage_memory_lock() -> &'static std::sync::Mutex<()> {
        static ROLE_ENGAGE_MEMORY_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        ROLE_ENGAGE_MEMORY_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调拉群专员跨天已邀请/隐私拒绝去重账本。
    pub(crate) fn role_invite_ledger_lock() -> &'static std::sync::Mutex<()> {
        static ROLE_INVITE_LEDGER_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        ROLE_INVITE_LEDGER_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调每日信息收集员待审核草稿箱。
    pub(crate) fn role_digest_drafts_lock() -> &'static std::sync::Mutex<()> {
        static ROLE_DIGEST_DRAFTS_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        ROLE_DIGEST_DRAFTS_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调信息收集员单源健康度追踪状态。
    pub(crate) fn role_source_health_lock() -> &'static std::sync::Mutex<()> {
        static ROLE_SOURCE_HEALTH_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        ROLE_SOURCE_HEALTH_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调信息收集员当日累计热榜/资讯快照池（供 TrendRadar `daily` 模式与频次加权）。
    pub(crate) fn role_daily_pool_lock() -> &'static std::sync::Mutex<()> {
        static ROLE_DAILY_POOL_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        ROLE_DAILY_POOL_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调 30 日历史情报归档库（站内检索 / 话题热度走势 / AI 专题周报）。
    pub(crate) fn role_intel_archive_lock() -> &'static std::sync::Mutex<()> {
        static ROLE_INTEL_ARCHIVE_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        ROLE_INTEL_ARCHIVE_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调持久化 Bot 双向客服对话消息读写与清理。
    pub(crate) fn bot_chat_messages_lock() -> &'static std::sync::Mutex<()> {
        static BOT_CHAT_MESSAGES_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        BOT_CHAT_MESSAGES_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调 CRM 线索全周期跟进时间线读写与清理。
    pub(crate) fn lead_timeline_lock() -> &'static std::sync::Mutex<()> {
        static LEAD_TIMELINE_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        LEAD_TIMELINE_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调自动回复未命中盲区问题雷达台账。
    pub(crate) fn auto_reply_unmatched_lock() -> &'static std::sync::Mutex<()> {
        static AUTO_REPLY_UNMATCHED_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        AUTO_REPLY_UNMATCHED_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 全局互斥锁：协调 7×24 频道搬运监听源健康度与断更台账。
    pub(crate) fn relay_source_health_lock() -> &'static std::sync::Mutex<()> {
        static RELAY_SOURCE_HEALTH_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        RELAY_SOURCE_HEALTH_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 读取全部账号的累计养号成功次数台账（供账号资产页进度展示与自动毕业判断共用）。
    pub fn list_warmup_runs(&self) -> HashMap<String, u32> {
        self.get_meta_value("account_warmup_runs_json")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// 幂等合并养号累计次数台账（取更大值，确保恢复/迁移绝不倒退新号毕业进度；读取异常时 fail-closed 绝不覆盖清空既有记录）。
    pub fn merge_warmup_runs(&self, incoming: &HashMap<String, u32>) -> AppResult<()> {
        if incoming.is_empty() {
            return Ok(());
        }
        let _guard = Self::warmup_runs_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cur: HashMap<String, u32> = self
            .get_meta_value("account_warmup_runs_json")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        for (k, &v) in incoming {
            let clean_k = k.trim();
            if clean_k.is_empty() || v == 0 {
                continue;
            }
            let e = cur.entry(clean_k.to_string()).or_insert(0);
            if v > *e {
                *e = v;
            }
        }
        if let Ok(raw) = serde_json::to_string(&cur) {
            self.set_meta_value("account_warmup_runs_json", &raw)?;
        }
        Ok(())
    }

    /// 幂等合并自动回复规则命中统计台账（取更大计数值与更新触发时间；读取异常时 fail-closed 绝不覆盖清空既有记录）。
    pub fn merge_auto_reply_rule_stats(
        &self,
        incoming: &HashMap<String, crate::models::AutoReplyRuleHitStats>,
    ) -> AppResult<()> {
        if incoming.is_empty() {
            return Ok(());
        }
        let _guard = Self::auto_reply_rule_stats_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cur: HashMap<String, crate::models::AutoReplyRuleHitStats> = self
            .get_meta_value("auto_reply_rule_stats_json")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        for (k, v) in incoming {
            let clean_k = k.trim();
            if clean_k.is_empty() {
                continue;
            }
            let e = cur.entry(clean_k.to_string()).or_default();
            e.hit_count = e.hit_count.max(v.hit_count);
            e.ai_hit_count = e.ai_hit_count.max(v.ai_hit_count);
            e.group_hit_count = e.group_hit_count.max(v.group_hit_count);
            if v.last_hit_at > e.last_hit_at {
                e.last_hit_at = v.last_hit_at.clone();
            }
        }
        if let Ok(raw) = serde_json::to_string(&cur) {
            self.set_meta_value("auto_reply_rule_stats_json", &raw)?;
        }
        Ok(())
    }

    // ---------- Channel Relay Presets (stored in app_meta across SQLite & MySQL) ----------

    pub fn list_relay_presets(&self) -> AppResult<Vec<crate::models::RelayPreset>> {
        let Some(raw) = self.get_meta_value("relay_presets_json")? else {
            return Ok(Vec::new());
        };
        let mut list: Vec<crate::models::RelayPreset> =
            serde_json::from_str(&raw).unwrap_or_default();
        list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.name.cmp(&b.name)));
        Ok(list)
    }

    pub(crate) fn relay_presets_lock() -> &'static std::sync::Mutex<()> {
        static RELAY_PRESETS_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        RELAY_PRESETS_LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    pub fn upsert_relay_preset(&self, preset: &crate::models::RelayPreset) -> AppResult<()> {
        let _guard = Self::relay_presets_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_relay_presets()?;
        if let Some(pos) = list.iter().position(|x| x.id == preset.id) {
            list[pos] = preset.clone();
        } else {
            list.push(preset.clone());
        }
        if list.len() > 100 {
            list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            list.truncate(100);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化搬运预设失败: {e}")))?;
        self.set_meta_value("relay_presets_json", &raw)
    }

    /// 批量原子合并搬运预设（单次读-合-写，消除备份恢复时 O(N^2) 重复全量 JSON 读写）。
    pub fn merge_relay_presets(&self, incoming: Vec<crate::models::RelayPreset>) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::relay_presets_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_relay_presets()?;
        let mut applied = 0usize;
        for preset in incoming {
            if let Some(pos) = list.iter().position(|x| x.id == preset.id) {
                list[pos] = preset;
            } else {
                list.push(preset);
            }
            applied += 1;
        }
        if list.len() > 100 {
            list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            list.truncate(100);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化搬运预设失败: {e}")))?;
        self.set_meta_value("relay_presets_json", &raw)?;
        Ok(applied)
    }

    pub fn delete_relay_preset(&self, id: &str) -> AppResult<bool> {
        let _guard = Self::relay_presets_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_relay_presets()?;
        let before = list.len();
        list.retain(|x| x.id != id);
        if list.len() == before {
            return Ok(false);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化搬运预设失败: {e}")))?;
        self.set_meta_value("relay_presets_json", &raw)?;
        Ok(true)
    }

    // ---------- Multi-Bot Management (stored in app_meta across SQLite & MySQL) ----------

    pub(crate) fn managed_bots_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    pub(crate) fn bot_subscribers_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    pub(crate) fn sanitize_restored_inline_buttons(
        rows: Vec<Vec<crate::models::BotInlineButton>>,
    ) -> Vec<Vec<crate::models::BotInlineButton>> {
        let mut out = Vec::new();
        for row in rows.into_iter().take(8) {
            let mut clean_row = Vec::new();
            for mut b in row.into_iter().take(8) {
                b.text = b
                    .text
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect::<String>()
                    .trim()
                    .chars()
                    .take(64)
                    .collect();
                b.url = b.url.trim().to_string();
                b.callback_data = b
                    .callback_data
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect::<String>()
                    .trim()
                    .chars()
                    .take(64)
                    .collect();
                b.web_app_url = b.web_app_url.trim().to_string();
                b.copy_text = b
                    .copy_text
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect::<String>()
                    .trim()
                    .chars()
                    .take(256)
                    .collect();
                if b.text.is_empty() {
                    continue;
                }
                if !b.url.is_empty() {
                    let lower = b.url.to_ascii_lowercase();
                    let no_ws_ctrl = !b.url.chars().any(|c| c.is_control() || c.is_whitespace());
                    let safe_url = no_ws_ctrl
                        && if lower.starts_with("tg://") {
                            b.url.len() <= 512
                        } else if lower.starts_with("https://") || lower.starts_with("http://") {
                            crate::notify::validate_webhook_url(&b.url).is_ok()
                        } else {
                            false
                        };
                    if !safe_url {
                        b.url.clear();
                    }
                }
                if !b.web_app_url.is_empty() {
                    let lower = b.web_app_url.to_ascii_lowercase();
                    let no_ws_ctrl = !b
                        .web_app_url
                        .chars()
                        .any(|c| c.is_control() || c.is_whitespace());
                    let safe_wa = no_ws_ctrl
                        && lower.starts_with("https://")
                        && b.web_app_url.len() <= 1024
                        && crate::notify::validate_webhook_url(&b.web_app_url).is_ok();
                    if !safe_wa {
                        b.web_app_url.clear();
                    }
                }
                // Telegram InlineKeyboardButton 严格限定单按钮仅允许携带一种动作，互斥清理防恢复后发送报 400
                if !b.url.is_empty() {
                    b.web_app_url.clear();
                    b.copy_text.clear();
                    b.callback_data.clear();
                    clean_row.push(b);
                } else if !b.web_app_url.is_empty() {
                    b.copy_text.clear();
                    b.callback_data.clear();
                    clean_row.push(b);
                } else if !b.copy_text.is_empty() {
                    b.callback_data.clear();
                    clean_row.push(b);
                } else if !b.callback_data.is_empty() {
                    clean_row.push(b);
                }
            }
            if !clean_row.is_empty() {
                out.push(clean_row);
            }
        }
        out
    }

    pub(crate) fn sanitize_restored_managed_bot(
        mut bot: crate::models::ManagedBotRecord,
    ) -> Option<crate::models::ManagedBotRecord> {
        bot.id = bot.id.trim().chars().take(64).collect();
        bot.token = bot.token.trim().to_string();
        if bot.id.is_empty() || bot.token.is_empty() {
            return None;
        }
        if crate::notify::validate_telegram_bot_token(&bot.token).is_err() {
            return None;
        }
        bot.bot_user_id =
            crate::telegram::bot_ops::resolve_bot_user_id(bot.bot_user_id, &bot.token);
        let strip_line_ctrl = |raw: &str, max_chars: usize| -> String {
            raw.chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .chars()
                .take(max_chars)
                .collect()
        };
        let strip_multiline_ctrl = |raw: &str, max_chars: usize| -> String {
            raw.chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .collect::<String>()
                .trim()
                .chars()
                .take(max_chars)
                .collect()
        };
        bot.name = strip_line_ctrl(&bot.name, 128);
        bot.username = bot
            .username
            .trim()
            .trim_start_matches('@')
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect();
        bot.remark = strip_line_ctrl(&bot.remark, 200);
        bot.short_description = strip_line_ctrl(&bot.short_description, 256);
        bot.description = strip_multiline_ctrl(&bot.description, 1024);
        bot.ai_prompt = strip_multiline_ctrl(&bot.ai_prompt, 4096);
        bot.join_request_welcome_text = strip_multiline_ctrl(&bot.join_request_welcome_text, 4096);
        bot.group_welcome_text = strip_multiline_ctrl(&bot.group_welcome_text, 4096);
        bot.group_antispam_warn_text = strip_multiline_ctrl(&bot.group_antispam_warn_text, 1024);
        bot.force_sub_chat_id = strip_line_ctrl(&bot.force_sub_chat_id, 128);
        bot.force_sub_prompt = strip_multiline_ctrl(&bot.force_sub_prompt, 2048);
        bot.stars_fulfillment_text = strip_multiline_ctrl(&bot.stars_fulfillment_text, 4096);
        bot.last_error = strip_line_ctrl(&bot.last_error, 500);
        if !matches!(
            bot.status.trim(),
            "正常" | "Token异常" | "连接异常" | "待检测"
        ) {
            bot.status = "待检测".to_string();
        }
        {
            let mut seen_kb = std::collections::HashSet::new();
            let mut clean_kb = Vec::new();
            for raw_cat in std::mem::take(&mut bot.kb_categories) {
                let c: String = raw_cat
                    .trim()
                    .trim_start_matches('#')
                    .trim()
                    .chars()
                    .take(32)
                    .collect();
                if !c.is_empty() && seen_kb.insert(c.to_ascii_lowercase()) {
                    clean_kb.push(c);
                    if clean_kb.len() >= 30 {
                        break;
                    }
                }
            }
            bot.kb_categories = clean_kb;
        }
        bot.tags = Self::normalize_restored_tags(bot.tags);
        // 清理备份中携带的非法或 SSRF 风险 Webhook URL / 密钥（无有效 Webhook URL 时同步清空陈旧密钥）
        bot.webhook_url = bot.webhook_url.trim().to_string();
        if !bot.webhook_url.is_empty() {
            let lower = bot.webhook_url.to_ascii_lowercase();
            if !lower.starts_with("https://")
                || crate::notify::validate_webhook_url(&bot.webhook_url).is_err()
            {
                bot.webhook_url.clear();
                bot.webhook_secret.clear();
            }
        }
        if bot.webhook_url.is_empty() {
            bot.webhook_secret.clear();
        } else {
            bot.webhook_secret = bot.webhook_secret.trim().chars().take(256).collect();
        }
        {
            let mut seen_cmds = HashSet::new();
            let mut clean_cmds = Vec::new();
            for mut cmd in std::mem::take(&mut bot.commands) {
                let norm = cmd
                    .command
                    .trim()
                    .trim_start_matches('/')
                    .to_ascii_lowercase();
                if norm.is_empty()
                    || norm.len() > 32
                    || !norm
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                {
                    continue;
                }
                if !seen_cmds.insert(norm.clone()) {
                    continue;
                }
                cmd.command = norm;
                cmd.description = strip_line_ctrl(&cmd.description, 256);
                if cmd.description.is_empty() {
                    continue;
                }
                clean_cmds.push(cmd);
                if clean_cmds.len() >= 100 {
                    break;
                }
            }
            bot.commands = clean_cmds;
        }
        bot.auto_replies.truncate(200);
        for r in &mut bot.auto_replies {
            let norm_mt = r.match_type.trim().to_ascii_lowercase();
            r.match_type = if matches!(
                norm_mt.as_str(),
                "command" | "callback" | "contains" | "exact" | "regex" | "fallback"
            ) {
                norm_mt
            } else {
                "contains".to_string()
            };
            r.pattern = strip_line_ctrl(&r.pattern, 256);
            if r.match_type == "regex"
                && crate::telegram::bot_ops::compile_bot_regex_cached(&r.pattern).is_err()
            {
                r.match_type = "contains".to_string();
            }
            let norm_pm = r.parse_mode.trim().to_ascii_lowercase();
            r.parse_mode = if matches!(norm_pm.as_str(), "markdown" | "html") {
                norm_pm
            } else {
                "plain".to_string()
            };
            r.reply_text = strip_multiline_ctrl(&r.reply_text, 4096);
            r.photo_url = r.photo_url.trim().to_string();
            if !r.photo_url.is_empty()
                && (!r.photo_url.to_ascii_lowercase().starts_with("https://")
                    || crate::notify::validate_webhook_url(&r.photo_url).is_err())
            {
                r.photo_url.clear();
            }
            r.auto_tag = strip_line_ctrl(r.auto_tag.trim().trim_start_matches('#'), 24);
            r.react_emoji = crate::telegram::bot_ops::normalize_bot_react_emoji(&r.react_emoji);
            r.reply_keyboard =
                crate::telegram::bot_ops::sanitize_bot_reply_keyboard(&r.reply_keyboard);
            r.chat_scope = crate::telegram::bot_ops::normalize_bot_rule_chat_scope(&r.chat_scope);
            r.cooldown_secs = r.cooldown_secs.min(86_400);
            r.auto_delete_after_mins = r.auto_delete_after_mins.min(60);
            let is_cb = r.match_type.trim().eq_ignore_ascii_case("callback");
            r.edit_in_place = is_cb && r.edit_in_place;
            r.callback_toast = if is_cb {
                crate::telegram::bot_ops::clip_bot_callback_toast(&strip_line_ctrl(
                    &r.callback_toast,
                    200,
                ))
            } else {
                String::new()
            };
            r.message_effect_id =
                crate::telegram::bot_ops::normalize_bot_message_effect_id(&r.message_effect_id);
            let btns = std::mem::take(&mut r.inline_buttons);
            r.inline_buttons = Self::sanitize_restored_inline_buttons(btns);
        }
        bot.join_request_welcome_photo_url = bot.join_request_welcome_photo_url.trim().to_string();
        if !bot.join_request_welcome_photo_url.is_empty()
            && (!bot
                .join_request_welcome_photo_url
                .to_ascii_lowercase()
                .starts_with("https://")
                || crate::notify::validate_webhook_url(&bot.join_request_welcome_photo_url)
                    .is_err())
        {
            bot.join_request_welcome_photo_url.clear();
        }
        bot.group_welcome_photo_url = bot.group_welcome_photo_url.trim().to_string();
        if !bot.group_welcome_photo_url.is_empty()
            && (!bot
                .group_welcome_photo_url
                .to_ascii_lowercase()
                .starts_with("https://")
                || crate::notify::validate_webhook_url(&bot.group_welcome_photo_url).is_err())
        {
            bot.group_welcome_photo_url.clear();
        }
        bot.inline_articles.truncate(50);
        for a in &mut bot.inline_articles {
            a.id = strip_line_ctrl(&a.id, 64);
            a.title = strip_line_ctrl(&a.title, 128);
            a.description = strip_line_ctrl(&a.description, 256);
            a.keywords = strip_multiline_ctrl(&a.keywords, 256);
            a.message_text = strip_multiline_ctrl(&a.message_text, 4096);
            let norm_pm = a.parse_mode.trim().to_ascii_lowercase();
            a.parse_mode = if matches!(norm_pm.as_str(), "markdown" | "html") {
                norm_pm
            } else {
                "plain".to_string()
            };
            a.thumb_url = a.thumb_url.trim().to_string();
            if !a.thumb_url.is_empty()
                && (!a.thumb_url.to_ascii_lowercase().starts_with("https://")
                    || crate::notify::validate_webhook_url(&a.thumb_url).is_err())
            {
                a.thumb_url.clear();
            }
            let btns = std::mem::take(&mut a.inline_buttons);
            a.inline_buttons = Self::sanitize_restored_inline_buttons(btns);
        }
        let jr_btns = std::mem::take(&mut bot.join_request_welcome_buttons);
        bot.join_request_welcome_buttons = Self::sanitize_restored_inline_buttons(jr_btns);
        let gw_btns = std::mem::take(&mut bot.group_welcome_buttons);
        bot.group_welcome_buttons = Self::sanitize_restored_inline_buttons(gw_btns);
        let st_btns = std::mem::take(&mut bot.stars_fulfillment_buttons);
        bot.stars_fulfillment_buttons = Self::sanitize_restored_inline_buttons(st_btns);
        let ch_btns = std::mem::take(&mut bot.channel_auto_buttons);
        bot.channel_auto_buttons = Self::sanitize_restored_inline_buttons(ch_btns);
        bot.channel_auto_react_emoji =
            crate::telegram::bot_ops::normalize_bot_react_emoji(&bot.channel_auto_react_emoji);
        if let Ok((ds, de)) = crate::telegram::bot_ops::normalize_bot_duty_window(
            &bot.duty_active_start,
            &bot.duty_active_end,
        ) {
            bot.duty_active_start = ds;
            bot.duty_active_end = de;
        } else {
            bot.duty_active_start.clear();
            bot.duty_active_end.clear();
        }
        bot.off_hours_reply_text = strip_multiline_ctrl(&bot.off_hours_reply_text, 2048);
        bot.off_hours_cooldown_mins = bot.off_hours_cooldown_mins.min(1440);

        bot.force_sub_invite_url = bot.force_sub_invite_url.trim().to_string();
        if !bot.force_sub_invite_url.is_empty()
            && (!bot
                .force_sub_invite_url
                .to_ascii_lowercase()
                .starts_with("https://")
                || crate::notify::validate_webhook_url(&bot.force_sub_invite_url).is_err())
        {
            bot.force_sub_invite_url.clear();
        }
        // 若被清理后缺少目标频道，或私有数字频道缺失可点击的 HTTPS 邀请链接，自动关闭强关门禁防锁死全部私聊用户
        if bot.force_sub_enabled
            && (bot.force_sub_chat_id.is_empty()
                || (!bot.force_sub_chat_id.starts_with('@')
                    && bot.force_sub_invite_url.is_empty()))
        {
            bot.force_sub_enabled = false;
        }
        bot.group_antispam_keywords = bot
            .group_antispam_keywords
            .into_iter()
            .map(|k| k.trim().chars().take(64).collect::<String>())
            .filter(|k| !k.is_empty())
            .take(100)
            .collect();
        bot.group_antispam_whitelist_domains =
            crate::telegram::bot_ops::normalize_bot_antispam_whitelist(
                &bot.group_antispam_whitelist_domains,
            );
        if !matches!(
            bot.group_antispam_action.trim(),
            "delete" | "delete_mute_1h" | "delete_mute_24h" | "delete_ban"
        ) {
            bot.group_antispam_action = "delete".to_string();
        }
        bot.group_welcome_auto_delete_mins = bot.group_welcome_auto_delete_mins.min(60);
        bot.group_antispam_warn_auto_delete_mins =
            bot.group_antispam_warn_auto_delete_mins.min(60);
        bot.group_antiflood_max_msgs = if bot.group_antiflood_max_msgs == 0 {
            0
        } else {
            bot.group_antiflood_max_msgs.clamp(2, 30)
        };
        bot.group_captcha_timeout_mins =
            crate::telegram::bot_ops::normalize_group_captcha_timeout_mins(
                bot.group_captcha_timeout_mins,
            );
        bot.group_captcha_prompt = strip_multiline_ctrl(&bot.group_captcha_prompt, 1024);
        if let Ok((clean_mode, clean_cid)) =
            crate::telegram::bot_ops::normalize_admin_forward_config(
                &bot.admin_forward_mode,
                &bot.admin_forward_chat_id,
            )
        {
            bot.admin_forward_mode = clean_mode;
            bot.admin_forward_chat_id = clean_cid;
        } else {
            bot.admin_forward_mode = "off".to_string();
            bot.admin_forward_chat_id.clear();
        }
        bot.persistent_keyboard =
            crate::telegram::bot_ops::sanitize_bot_reply_keyboard(&bot.persistent_keyboard);
        bot.persistent_keyboard_placeholder =
            strip_line_ctrl(&bot.persistent_keyboard_placeholder, 64);
        // 恢复备份时默认暂停自动轮询，防止旧环境恢复后意外争抢正在运行的实例
        bot.polling_enabled = false;
        Some(bot)
    }

    pub fn list_managed_bots(&self) -> AppResult<Vec<crate::models::ManagedBotRecord>> {
        let Some(raw) = self.get_meta_value("managed_bots_json")? else {
            return Ok(Vec::new());
        };
        let mut list: Vec<crate::models::ManagedBotRecord> =
            serde_json::from_str(&raw).unwrap_or_default();
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.name.cmp(&b.name)));
        Ok(list)
    }

    pub fn get_managed_bot(&self, id: &str) -> AppResult<Option<crate::models::ManagedBotRecord>> {
        let target = id.trim();
        if target.is_empty() {
            return Ok(None);
        }
        Ok(self.list_managed_bots()?.into_iter().find(|b| b.id == target))
    }

    pub fn upsert_managed_bot(&self, bot: &crate::models::ManagedBotRecord) -> AppResult<()> {
        let _guard = Self::managed_bots_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_managed_bots()?;
        if let Some(pos) = list.iter().position(|x| x.id == bot.id) {
            list[pos] = bot.clone();
        } else {
            list.push(bot.clone());
        }
        if list.len() > 200 {
            return Err(AppError::bad_request("单个面板最多托管 200 个 Telegram Bot"));
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化 Bot 列表失败: {e}")))?;
        self.set_meta_value("managed_bots_json", &raw)
    }

    /// 在单把全局互斥锁下原地原子修改指定 Bot（用于长轮询更新 `last_update_id` / 收发计数 / 规则命中数，避免覆盖并发配置变更）。
    pub fn update_managed_bot_in_place<F>(
        &self,
        bot_id: &str,
        mutator: F,
    ) -> AppResult<Option<crate::models::ManagedBotRecord>>
    where
        F: FnOnce(&mut crate::models::ManagedBotRecord),
    {
        let _guard = Self::managed_bots_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_managed_bots()?;
        let Some(pos) = list.iter().position(|x| x.id == bot_id) else {
            return Ok(None);
        };
        mutator(&mut list[pos]);
        let updated = list[pos].clone();
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化 Bot 列表失败: {e}")))?;
        self.set_meta_value("managed_bots_json", &raw)?;
        Ok(Some(updated))
    }

    pub fn delete_managed_bot(&self, id: &str) -> AppResult<bool> {
        let removed = {
            let _guard = Self::managed_bots_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut list = self.list_managed_bots()?;
            let before = list.len();
            list.retain(|x| x.id != id);
            if list.len() == before {
                false
            } else {
                let raw = serde_json::to_string(&list)
                    .map_err(|e| AppError::internal(format!("序列化 Bot 列表失败: {e}")))?;
                self.set_meta_value("managed_bots_json", &raw)?;
                true
            }
        };
        if removed {
            let _ = self.delete_bot_subscribers_for_bot(id);
            let _ = self.delete_bot_chat_messages_for_bot(id);
            let _ = crate::scheduler::prune_pending_bot_auto_deletes_for_bot(self, id);
        }
        Ok(removed)
    }


    /// 内存级 Bot 身份去重合并（供 SQLite / MySQL 恢复与迁移共用）：
    /// - 优先按 `id` 匹配，其次按 Telegram Bot 唯一身份（相同 `token` 或相同非零 `bot_user_id`）归并，杜绝双实例 `409 Conflict` 轮询冲突；
    /// - 归并时保留既有规范 `id`、单调不回退 `total_sent`/`total_received`/`last_update_id`，并返回 `(合入条数, 旧ID→规范ID映射)` 供定时计划、频道搬运预设/任务、订阅者与待撤回队列重映射。
    pub(crate) fn merge_managed_bots_into_list(
        list: &mut Vec<crate::models::ManagedBotRecord>,
        incoming: Vec<crate::models::ManagedBotRecord>,
    ) -> (usize, HashMap<String, String>) {
        let mut applied = 0usize;
        let mut id_remap: HashMap<String, String> = HashMap::new();
        for mut bot in incoming {
            bot.bot_user_id =
                crate::telegram::bot_ops::resolve_bot_user_id(bot.bot_user_id, &bot.token);
            let matched_pos = list.iter().position(|x| x.id == bot.id).or_else(|| {
                list.iter().position(|x| {
                    let ex_uid =
                        crate::telegram::bot_ops::resolve_bot_user_id(x.bot_user_id, &x.token);
                    x.token == bot.token || (bot.bot_user_id > 0 && ex_uid == bot.bot_user_id)
                })
            });
            if let Some(pos) = matched_pos {
                let canonical_id = list[pos].id.clone();
                let incoming_id = bot.id.clone();
                bot.id = canonical_id.clone();
                bot.total_sent = bot.total_sent.max(list[pos].total_sent);
                bot.total_received = bot.total_received.max(list[pos].total_received);
                bot.last_update_id = bot.last_update_id.max(list[pos].last_update_id);
                if incoming_id != canonical_id {
                    id_remap.insert(incoming_id, canonical_id);
                }
                list[pos] = bot;
            } else if list.len() < 200 {
                list.push(bot);
            } else {
                continue;
            }
            applied += 1;
        }
        (applied, id_remap)
    }

    /// 备份恢复或 SQLite → MySQL 迁移发生 `旧 Bot ID → 规范 Bot ID` 去重重映射时，
    /// 同步改写定时计划（`bot_broadcast` / `bot_sync` 的 `bot_ids` / `bot_id` 及可选 `publish_bot_id`）并按规范 ID 去重，
    /// 防止产生悬空引用或重复推送同一 Bot。
    pub(crate) fn remap_scheduled_job_bot_ids(
        job: &mut ScheduledJob,
        bot_id_remap: &HashMap<String, String>,
    ) {
        if bot_id_remap.is_empty() {
            return;
        }
        let Some(obj) = job.payload.as_object_mut() else {
            return;
        };
        if matches!(job.job_type.as_str(), "bot_broadcast" | "bot_sync") {
            if let Some(arr) = obj.get_mut("bot_ids").and_then(|v| v.as_array_mut()) {
                let mut seen = HashSet::new();
                let mut next: Vec<serde_json::Value> = Vec::with_capacity(arr.len());
                for item in arr.iter() {
                    if let Some(s) = item.as_str() {
                        let trimmed = s.trim();
                        let mapped = bot_id_remap
                            .get(trimmed)
                            .map(String::as_str)
                            .unwrap_or(trimmed);
                        if !mapped.is_empty() && seen.insert(mapped.to_string()) {
                            next.push(serde_json::Value::String(mapped.to_string()));
                        }
                    }
                }
                *arr = next;
            }
            if let Some(single) = obj
                .get("bot_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Some(canonical) = bot_id_remap.get(single) {
                    obj.insert(
                        "bot_id".to_string(),
                        serde_json::Value::String(canonical.clone()),
                    );
                }
            }
        }
        if let Some(pub_id) = obj
            .get("publish_bot_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(canonical) = bot_id_remap.get(pub_id) {
                obj.insert(
                    "publish_bot_id".to_string(),
                    serde_json::Value::String(canonical.clone()),
                );
            }
        }
    }

    /// 备份恢复或迁移发生 Bot ID 去重重映射时，同步改写频道搬运预设的协同发布 Bot ID。
    pub(crate) fn remap_relay_preset_bot_id(
        preset: &mut crate::models::RelayPreset,
        bot_id_remap: &HashMap<String, String>,
    ) {
        if bot_id_remap.is_empty() {
            return;
        }
        let cur = preset.publish_bot_id.trim();
        if !cur.is_empty() {
            if let Some(canonical) = bot_id_remap.get(cur) {
                preset.publish_bot_id = canonical.clone();
            }
        }
    }

    /// SQLite → MySQL 迁移发生 Bot ID 去重重映射时，同步改写历史搬运任务配置中的 `publish_bot_id`。
    pub(crate) fn remap_task_config_bot_id(
        task: &mut TaskRecord,
        bot_id_remap: &HashMap<String, String>,
    ) {
        if bot_id_remap.is_empty() {
            return;
        }
        if let Some(obj) = task.config.as_object_mut() {
            if let Some(pub_id) = obj
                .get("publish_bot_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Some(canonical) = bot_id_remap.get(pub_id) {
                    obj.insert(
                        "publish_bot_id".to_string(),
                        serde_json::Value::String(canonical.clone()),
                    );
                }
            }
        }
    }

    pub fn merge_managed_bots_with_remap(
        &self,
        incoming: Vec<crate::models::ManagedBotRecord>,
    ) -> AppResult<(usize, HashMap<String, String>)> {
        if incoming.is_empty() {
            return Ok((0, HashMap::new()));
        }
        let _guard = Self::managed_bots_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_managed_bots()?;
        let (applied, id_remap) = Self::merge_managed_bots_into_list(&mut list, incoming);
        if applied > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 列表失败: {e}")))?;
            self.set_meta_value("managed_bots_json", &raw)?;
        }
        Ok((applied, id_remap))
    }

    #[allow(dead_code)]
    pub fn merge_managed_bots(
        &self,
        incoming: Vec<crate::models::ManagedBotRecord>,
    ) -> AppResult<usize> {
        let (applied, _) = self.merge_managed_bots_with_remap(incoming)?;
        Ok(applied)
    }

    pub fn list_all_bot_subscribers(&self) -> AppResult<Vec<crate::models::BotSubscriberRecord>> {
        let Some(raw) = self.get_meta_value("bot_subscribers_json")? else {
            return Ok(Vec::new());
        };
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub fn list_bot_subscribers(
        &self,
        bot_id: &str,
    ) -> AppResult<Vec<crate::models::BotSubscriberRecord>> {
        let mut list: Vec<_> = self
            .list_all_bot_subscribers()?
            .into_iter()
            .filter(|s| s.bot_id == bot_id)
            .collect();
        list.sort_by(|a, b| b.last_seen_at.cmp(&a.last_seen_at));
        Ok(list)
    }

    pub(crate) fn normalize_bot_subscriber_tags(tags: Vec<String>) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for raw in tags {
            let clean: String = raw
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(24)
                .collect::<String>()
                .trim()
                .to_string();
            if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
                out.push(clean);
                if out.len() >= 10 {
                    break;
                }
            }
        }
        out
    }

    /// 单个 Bot 最多持久化保留的订阅者/关联群组条目数（5,000；超出时优先淘汰已拉黑/移出失效条目，再淘汰最久未活跃条目）
    pub const MAX_BOT_SUBSCRIBERS_PER_BOT: usize = 5_000;

    fn sanitize_bot_start_param(raw: &str) -> String {
        raw.trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(64)
            .collect()
    }

    /// 单个 Bot 超出上限时智能淘汰：优先清理已拉黑/失效（`blocked == true`）最久未活跃条目，仅当活跃条目本身超限时再淘汰最久未活跃条目。
    pub(crate) fn evict_bot_subscribers_over_cap(
        list: &mut Vec<crate::models::BotSubscriberRecord>,
        bot_id: &str,
        max_per_bot: usize,
    ) {
        let bot_indices: Vec<usize> = list
            .iter()
            .enumerate()
            .filter(|(_, s)| s.bot_id == bot_id)
            .map(|(i, _)| i)
            .collect();
        if bot_indices.len() <= max_per_bot {
            return;
        }
        // 元组：(is_active, last_seen_at, index) —— blocked=true 的 is_active=false 排最前面优先淘汰
        let mut ranked: Vec<(bool, String, usize)> = bot_indices
            .into_iter()
            .map(|i| (!list[i].blocked, list[i].last_seen_at.clone(), i))
            .collect();
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let drop_n = ranked.len() - max_per_bot;
        let mut drop_idx: Vec<usize> = ranked.into_iter().take(drop_n).map(|(_, _, i)| i).collect();
        drop_idx.sort_unstable_by(|a, b| b.cmp(a));
        for idx in drop_idx {
            list.remove(idx);
        }
    }

    /// 规范化单条导入/恢复的 Bot 订阅者字段长度与会话类型，防止篡改备份包或异常 CSV 注入超长垃圾字段。
    fn sanitize_bot_subscriber_record(
        mut sub: crate::models::BotSubscriberRecord,
    ) -> Option<crate::models::BotSubscriberRecord> {
        sub.bot_id = sub.bot_id.trim().chars().take(128).collect();
        if sub.bot_id.is_empty() || sub.chat_id == 0 || sub.chat_id == i64::MIN {
            return None;
        }
        let ct_norm = sub.chat_type.trim().to_ascii_lowercase();
        sub.chat_type = match ct_norm.as_str() {
            "private" | "group" | "supergroup" | "channel" => ct_norm,
            _ => {
                if sub.chat_id < 0 {
                    "group".to_string()
                } else {
                    "private".to_string()
                }
            }
        };
        sub.title = sub.title.trim().chars().take(128).collect();
        sub.username = sub
            .username
            .trim()
            .trim_start_matches('@')
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect();
        sub.last_text = sub.last_text.trim().chars().take(400).collect();
        sub.start_param = Self::sanitize_bot_start_param(&sub.start_param);
        sub.tags = Self::normalize_bot_subscriber_tags(sub.tags);
        sub.note = sub.note.trim().chars().take(300).collect();
        sub.first_seen_at = sub.first_seen_at.trim().chars().take(32).collect();
        sub.last_seen_at = sub.last_seen_at.trim().chars().take(32).collect();
        Some(sub)
    }

    /// 内存级 O(N) 智能合并 Bot 订阅者集合（供 SQLite / MySQL 迁移、备份恢复与批量 CSV 导入共享）：
    /// 严格保留首触归因 `start_param`、`first_seen_at`、人工备注（300 字上限）与历史标签并集，并按单 Bot 5,000 上限执行失效优先淘汰。
    pub(crate) fn merge_bot_subscribers_into_list(
        list: &mut Vec<crate::models::BotSubscriberRecord>,
        incoming: Vec<crate::models::BotSubscriberRecord>,
    ) -> usize {
        if incoming.is_empty() {
            return 0;
        }
        let mut index_map: HashMap<(String, i64), usize> = list
            .iter()
            .enumerate()
            .map(|(i, s)| ((s.bot_id.clone(), s.chat_id), i))
            .collect();
        let mut touched_bots: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut applied = 0usize;
        for raw_sub in incoming {
            let Some(sub) = Self::sanitize_bot_subscriber_record(raw_sub) else {
                continue;
            };
            let bid = sub.bot_id.clone();
            let key = (bid.clone(), sub.chat_id);
            if let Some(&pos) = index_map.get(&key) {
                let mut merged = sub;
                // 首触归因（First-Touch Attribution）：已有渠道来源非空时严格保留，不被迁移/后续导入覆盖
                if !list[pos].start_param.trim().is_empty() {
                    merged.start_param = list[pos].start_param.clone();
                }
                if !list[pos].first_seen_at.trim().is_empty() {
                    if merged.first_seen_at.trim().is_empty()
                        || list[pos].first_seen_at <= merged.first_seen_at
                    {
                        merged.first_seen_at = list[pos].first_seen_at.clone();
                    }
                }
                if merged.last_seen_at < list[pos].last_seen_at {
                    merged.last_seen_at = list[pos].last_seen_at.clone();
                }
                if merged.title.trim().is_empty() && !list[pos].title.trim().is_empty() {
                    merged.title = list[pos].title.clone();
                }
                if merged.last_text.trim().is_empty() && !list[pos].last_text.trim().is_empty() {
                    merged.last_text = list[pos].last_text.clone();
                }
                if merged.username.trim().is_empty() && !list[pos].username.trim().is_empty() {
                    merged.username = list[pos].username.clone();
                }
                let mut combined_tags = list[pos].tags.clone();
                combined_tags.extend(merged.tags);
                merged.tags = Self::normalize_bot_subscriber_tags(combined_tags);
                // 已有非空人工客户备注优先保留，避免导入覆盖
                if !list[pos].note.trim().is_empty() {
                    merged.note = list[pos].note.clone();
                }
                list[pos] = merged;
            } else {
                let new_pos = list.len();
                list.push(sub);
                index_map.insert(key, new_pos);
            }
            touched_bots.insert(bid);
            applied += 1;
        }
        for bid in touched_bots {
            Self::evict_bot_subscribers_over_cap(list, &bid, Self::MAX_BOT_SUBSCRIBERS_PER_BOT);
        }
        applied
    }

    pub fn upsert_bot_subscriber(&self, sub: crate::models::BotSubscriberRecord) -> AppResult<()> {
        let _guard = Self::bot_subscribers_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(clean_sub) = Self::sanitize_bot_subscriber_record(sub) else {
            return Ok(());
        };
        let mut list = self.list_all_bot_subscribers()?;
        if let Some(existing) = list
            .iter_mut()
            .find(|s| s.bot_id == clean_sub.bot_id && s.chat_id == clean_sub.chat_id)
        {
            existing.chat_type = clean_sub.chat_type;
            if !clean_sub.title.is_empty() {
                existing.title = clean_sub.title;
            }
            if !clean_sub.username.is_empty() {
                existing.username = clean_sub.username;
            }
            if !clean_sub.last_text.is_empty() {
                existing.last_text = clean_sub.last_text;
            }
            // 首触归因优先（First-Touch Attribution）：首次未记录渠道时补录，已有首触渠道则保留
            if existing.start_param.trim().is_empty() && !clean_sub.start_param.is_empty() {
                existing.start_param = clean_sub.start_param;
            }
            if !clean_sub.tags.is_empty() {
                let mut merged = existing.tags.clone();
                merged.extend(clean_sub.tags);
                existing.tags = Self::normalize_bot_subscriber_tags(merged);
            }
            if !clean_sub.note.is_empty() {
                existing.note = clean_sub.note;
            }
            existing.blocked = clean_sub.blocked;
            existing.last_seen_at = clean_sub.last_seen_at;
        } else {
            let target_bot_id = clean_sub.bot_id.clone();
            list.push(clean_sub);
            Self::evict_bot_subscribers_over_cap(
                &mut list,
                &target_bot_id,
                Self::MAX_BOT_SUBSCRIBERS_PER_BOT,
            );
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
        self.set_meta_value("bot_subscribers_json", &raw)
    }

    pub fn mark_bot_subscriber_blocked(
        &self,
        bot_id: &str,
        chat_id: i64,
        blocked: bool,
    ) -> AppResult<()> {
        let _guard = Self::bot_subscribers_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_all_bot_subscribers()?;
        let Some(existing) = list
            .iter_mut()
            .find(|s| s.bot_id == bot_id && s.chat_id == chat_id)
        else {
            return Ok(());
        };
        if existing.blocked == blocked {
            return Ok(());
        }
        existing.blocked = blocked;
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
        self.set_meta_value("bot_subscribers_json", &raw)
    }

    /// 判断 Bot 群组目标（支持 `-12345` 或 `-12345#99` 话题后缀）是否指向 `old_chat_id`；命中则返回改写后的超级群目标。
    pub(crate) fn rewrite_bot_chat_target_if_matches(
        raw: &str,
        old_chat_id: i64,
        new_chat_id: i64,
        preserve_thread: bool,
    ) -> Option<String> {
        let (chat_part, maybe_tid) =
            crate::telegram::bot_ops::parse_bot_chat_target_and_thread(raw);
        let parsed = chat_part.parse::<i64>().ok()?;
        if parsed != old_chat_id {
            return None;
        }
        if preserve_thread {
            if let Some(tid) = maybe_tid {
                return Some(format!("{new_chat_id}#{tid}"));
            }
        }
        Some(new_chat_id.to_string())
    }

    /// 级联迁移所有绑定指定 Bot 的频道搬运预设中已升级超级群的 `publish_bot_targets`（保留 `#topic_id` 并去重）。
    pub fn migrate_relay_presets_bot_chat_id(
        &self,
        bot_id: &str,
        old_chat_id: i64,
        new_chat_id: i64,
    ) -> AppResult<usize> {
        if bot_id.trim().is_empty() || old_chat_id == 0 || new_chat_id == 0 || old_chat_id == new_chat_id {
            return Ok(0);
        }
        let _guard = Self::relay_presets_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_relay_presets()?;
        let mut changed_presets = 0usize;
        let now = now_str();
        for preset in &mut list {
            if preset.publish_bot_id.trim() != bot_id {
                continue;
            }
            let mut modified = false;
            for target in &mut preset.publish_bot_targets {
                if let Some(rewritten) =
                    Self::rewrite_bot_chat_target_if_matches(target, old_chat_id, new_chat_id, true)
                {
                    *target = rewritten;
                    modified = true;
                }
            }
            if modified {
                let mut seen = std::collections::HashSet::new();
                preset
                    .publish_bot_targets
                    .retain(|t| seen.insert(t.to_ascii_lowercase()));
                preset.updated_at = now.clone();
                changed_presets += 1;
            }
        }
        if changed_presets == 0 {
            return Ok(0);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化搬运预设失败: {e}")))?;
        self.set_meta_value("relay_presets_json", &raw)?;
        Ok(changed_presets)
    }

    /// 级联迁移指定托管 Bot 自身的群组引用字段（`admin_forward_chat_id` 保留 `#topic_id`、`force_sub_chat_id` 精确匹配数值 ID）。
    pub fn migrate_managed_bot_chat_refs(
        &self,
        bot_id: &str,
        old_chat_id: i64,
        new_chat_id: i64,
    ) -> AppResult<bool> {
        if bot_id.trim().is_empty() || old_chat_id == 0 || new_chat_id == 0 || old_chat_id == new_chat_id {
            return Ok(false);
        }
        let _guard = Self::managed_bots_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_managed_bots()?;
        let Some(bot) = list.iter_mut().find(|b| b.id == bot_id) else {
            return Ok(false);
        };
        let mut changed = false;
        if let Some(rewritten) = Self::rewrite_bot_chat_target_if_matches(
            &bot.admin_forward_chat_id,
            old_chat_id,
            new_chat_id,
            true,
        ) {
            bot.admin_forward_chat_id = rewritten;
            changed = true;
        }
        if let Some(rewritten) = Self::rewrite_bot_chat_target_if_matches(
            &bot.force_sub_chat_id,
            old_chat_id,
            new_chat_id,
            false,
        ) {
            bot.force_sub_chat_id = rewritten;
            changed = true;
        }
        if !changed {
            return Ok(false);
        }
        bot.updated_at = now_str();
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化 Bot 列表失败: {e}")))?;
        self.set_meta_value("managed_bots_json", &raw)?;
        Ok(true)
    }

    /// 普通群升级超级群（Telegram Bot API `migrate_to_chat_id`）自动原子迁移订阅目录记录：
    /// - 若目标 `new_chat_id` 尚不存在，直接原地换绑 `chat_id` 并更新 `chat_type = "supergroup"`、清除 `blocked`；
    /// - 若目标 `new_chat_id` 已存在，将旧群标签、备注与较早 `first_seen_at` 无损合并入新群记录并删除旧群冗余行；
    /// - 同步级联迁移持久化 Bot 客服聊天记录（`bot_chat_messages_json`）、待自毁撤回队列（`pending_bot_auto_deletes`）、频道搬运预设目标（`relay_presets_json`）与托管 Bot 自身的 `admin_forward_chat_id` / `force_sub_chat_id`。
    pub fn migrate_bot_subscriber_chat_id(
        &self,
        bot_id: &str,
        old_chat_id: i64,
        new_chat_id: i64,
    ) -> AppResult<bool> {
        if old_chat_id == 0 || new_chat_id == 0 || old_chat_id == new_chat_id {
            return Ok(false);
        }
        let sub_migrated = {
            let _guard = Self::bot_subscribers_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut list = self.list_all_bot_subscribers()?;
            if let Some(old_idx) = list
                .iter()
                .position(|s| s.bot_id == bot_id && s.chat_id == old_chat_id)
            {
                let now = now_str();
                if let Some(new_idx) = list
                    .iter()
                    .position(|s| s.bot_id == bot_id && s.chat_id == new_chat_id)
                {
                    let old = list[old_idx].clone();
                    let target = &mut list[new_idx];
                    target.chat_type = "supergroup".to_string();
                    target.blocked = false;
                    if target.title.trim().is_empty() && !old.title.trim().is_empty() {
                        target.title = old.title;
                    }
                    if target.username.trim().is_empty() && !old.username.trim().is_empty() {
                        target.username = old.username;
                    }
                    if target.start_param.trim().is_empty() && !old.start_param.trim().is_empty() {
                        target.start_param = old.start_param;
                    }
                    if !old.tags.is_empty() {
                        let mut merged = target.tags.clone();
                        merged.extend(old.tags);
                        target.tags = Self::normalize_bot_subscriber_tags(merged);
                    }
                    if target.note.trim().is_empty() && !old.note.trim().is_empty() {
                        target.note = old.note;
                    }
                    if !old.first_seen_at.is_empty()
                        && (target.first_seen_at.is_empty()
                            || old.first_seen_at < target.first_seen_at)
                    {
                        target.first_seen_at = old.first_seen_at;
                    }
                    if now > target.last_seen_at {
                        target.last_seen_at = now;
                    }
                    list.remove(old_idx);
                } else {
                    let entry = &mut list[old_idx];
                    entry.chat_id = new_chat_id;
                    entry.chat_type = "supergroup".to_string();
                    entry.blocked = false;
                    entry.last_seen_at = now;
                }
                let raw = serde_json::to_string(&list)
                    .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
                self.set_meta_value("bot_subscribers_json", &raw)?;
                true
            } else {
                false
            }
        };
        let msgs_migrated = self
            .migrate_bot_chat_messages_chat_id(bot_id, old_chat_id, new_chat_id)
            .unwrap_or(0);
        let auto_del_migrated = crate::scheduler::migrate_pending_bot_auto_deletes_chat_id(
            self,
            bot_id,
            old_chat_id,
            new_chat_id,
        );
        let presets_migrated = self
            .migrate_relay_presets_bot_chat_id(bot_id, old_chat_id, new_chat_id)
            .unwrap_or(0);
        let bot_refs_migrated = self
            .migrate_managed_bot_chat_refs(bot_id, old_chat_id, new_chat_id)
            .unwrap_or(false);
        Ok(sub_migrated
            || msgs_migrated > 0
            || auto_del_migrated > 0
            || presets_migrated > 0
            || bot_refs_migrated)
    }

    pub fn delete_bot_subscriber(&self, bot_id: &str, chat_id: i64) -> AppResult<bool> {
        let _guard = Self::bot_subscribers_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_all_bot_subscribers()?;
        let before = list.len();
        list.retain(|s| !(s.bot_id == bot_id && s.chat_id == chat_id));
        if list.len() == before {
            return Ok(false);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
        self.set_meta_value("bot_subscribers_json", &raw)?;
        Ok(true)
    }

    pub fn delete_bot_subscribers_for_bot(&self, bot_id: &str) -> AppResult<usize> {
        let _guard = Self::bot_subscribers_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_all_bot_subscribers()?;
        let before = list.len();
        list.retain(|s| s.bot_id != bot_id);
        let removed = before - list.len();
        if removed > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
            self.set_meta_value("bot_subscribers_json", &raw)?;
        }
        Ok(removed)
    }


    /// 原子单次读-筛-写清理指定 Bot 下已拉黑/移出的失效订阅者（`scope`: `"all"` | `"private"` | `"groups"`），
    /// 返回 `(pruned_count, remaining_for_bot)`。
    pub fn prune_blocked_bot_subscribers(
        &self,
        bot_id: &str,
        scope: &str,
    ) -> AppResult<(usize, usize)> {
        let _guard = Self::bot_subscribers_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_all_bot_subscribers()?;
        let mut pruned = 0usize;
        list.retain(|s| {
            if s.bot_id != bot_id || !s.blocked {
                return true;
            }
            let drop_it = match scope {
                "private" => s.chat_type == "private",
                "groups" => s.chat_type != "private",
                _ => true,
            };
            if drop_it {
                pruned += 1;
                false
            } else {
                true
            }
        });
        let remaining = list.iter().filter(|s| s.bot_id == bot_id).count();
        if pruned > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
            self.set_meta_value("bot_subscribers_json", &raw)?;
        }
        Ok((pruned, remaining))
    }

    pub fn merge_bot_subscribers(
        &self,
        incoming: Vec<crate::models::BotSubscriberRecord>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::bot_subscribers_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_all_bot_subscribers()?;
        let applied = Self::merge_bot_subscribers_into_list(&mut list, incoming);
        if applied > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
            self.set_meta_value("bot_subscribers_json", &raw)?;
        }
        Ok(applied)
    }

    /// 自动给指定 Bot 下的订阅者追加 1 个业务分群标签（幂等去重，供自动回复规则命中与 Stars 付款成交调用）。
    pub fn add_bot_subscriber_tag(
        &self,
        bot_id: &str,
        chat_id: i64,
        raw_tag: &str,
    ) -> AppResult<bool> {
        let clean_tags = Self::normalize_bot_subscriber_tags(vec![raw_tag.to_string()]);
        let Some(tag) = clean_tags.into_iter().next() else {
            return Ok(false);
        };
        let _guard = Self::bot_subscribers_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_all_bot_subscribers()?;
        if let Some(sub) = list
            .iter_mut()
            .find(|s| s.bot_id == bot_id && s.chat_id == chat_id)
        {
            if sub.tags.iter().any(|t| t.eq_ignore_ascii_case(&tag)) {
                return Ok(false);
            }
            sub.tags.push(tag);
            sub.tags = Self::normalize_bot_subscriber_tags(std::mem::take(&mut sub.tags));
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
            self.set_meta_value("bot_subscribers_json", &raw)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// 更新单个 Bot 订阅者的标签与备注。
    pub fn update_bot_subscriber_meta(
        &self,
        bot_id: &str,
        chat_id: i64,
        tags: Option<Vec<String>>,
        note: Option<String>,
    ) -> AppResult<Option<crate::models::BotSubscriberRecord>> {
        let _guard = Self::bot_subscribers_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_all_bot_subscribers()?;
        let mut out = None;
        if let Some(sub) = list
            .iter_mut()
            .find(|s| s.bot_id == bot_id && s.chat_id == chat_id)
        {
            if let Some(t) = tags {
                sub.tags = Self::normalize_bot_subscriber_tags(t);
            }
            if let Some(n) = note {
                sub.note = n
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .take(300)
                    .collect::<String>()
                    .trim()
                    .to_string();
            }
            out = Some(sub.clone());
        }
        if out.is_some() {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
            self.set_meta_value("bot_subscribers_json", &raw)?;
        }
        Ok(out)
    }

    /// 批量增删或覆盖指定 Bot 多个订阅者的分群标签（`mode`: `"add"` | `"remove"` | `"set"`）。
    pub fn batch_update_bot_subscriber_tags(
        &self,
        bot_id: &str,
        chat_ids: &[i64],
        mode: &str,
        raw_tags: &[String],
    ) -> AppResult<usize> {
        let id_set: std::collections::HashSet<i64> = chat_ids.iter().copied().collect();
        if id_set.is_empty() {
            return Ok(0);
        }
        let clean = Self::normalize_bot_subscriber_tags(raw_tags.to_vec());
        let mode_norm = mode.trim().to_ascii_lowercase();
        let _guard = Self::bot_subscribers_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_all_bot_subscribers()?;
        let mut updated = 0usize;
        for sub in list.iter_mut() {
            if sub.bot_id != bot_id || !id_set.contains(&sub.chat_id) {
                continue;
            }
            match mode_norm.as_str() {
                "remove" => {
                    let rm: std::collections::HashSet<String> =
                        clean.iter().map(|t| t.to_ascii_lowercase()).collect();
                    sub.tags.retain(|t| !rm.contains(&t.to_ascii_lowercase()));
                }
                "set" => {
                    sub.tags = clean.clone();
                }
                _ => {
                    let mut merged = sub.tags.clone();
                    merged.extend(clean.iter().cloned());
                    sub.tags = Self::normalize_bot_subscriber_tags(merged);
                }
            }
            updated += 1;
        }
        if updated > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
            self.set_meta_value("bot_subscribers_json", &raw)?;
        }
        Ok(updated)
    }

    // ---------- Group Asset Directory Annotations (stored in settings meta across SQLite & MySQL) ----------

    pub fn list_group_annotations(&self) -> AppResult<Vec<crate::models::GroupAnnotation>> {
        let Some(raw) = self.get_meta_value("group_annotations_json")? else {
            return Ok(Vec::new());
        };
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub fn upsert_group_annotation(&self, ann: &crate::models::GroupAnnotation) -> AppResult<()> {
        let _guard = Self::group_annotations_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_group_annotations()?;
        if ann.tags.is_empty() && ann.note.trim().is_empty() {
            list.retain(|x| x.group_id != ann.group_id);
        } else if let Some(pos) = list.iter().position(|x| x.group_id == ann.group_id) {
            list[pos] = ann.clone();
        } else {
            list.push(ann.clone());
        }
        if list.len() > 5000 {
            list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            list.truncate(5000);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化群组标注失败: {e}")))?;
        self.set_meta_value("group_annotations_json", &raw)
    }

    /// 批量原子合并群组资产标注（单次读-合-写，将 5000 条级备份恢复从 O(N^2) 降至 O(N)）。
    pub fn merge_group_annotations(
        &self,
        incoming: Vec<crate::models::GroupAnnotation>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::group_annotations_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_group_annotations()?;
        let mut index_by_gid: HashMap<i64, usize> = list
            .iter()
            .enumerate()
            .map(|(i, x)| (x.group_id, i))
            .collect();
        let mut applied = 0usize;
        for ann in incoming {
            if ann.tags.is_empty() && ann.note.trim().is_empty() {
                if let Some(pos) = index_by_gid.remove(&ann.group_id) {
                    list[pos].group_id = 0;
                }
            } else if let Some(&pos) = index_by_gid.get(&ann.group_id) {
                list[pos] = ann;
            } else {
                index_by_gid.insert(ann.group_id, list.len());
                list.push(ann);
            }
            applied += 1;
        }
        list.retain(|x| x.group_id != 0);
        if list.len() > 5000 {
            list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            list.truncate(5000);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化群组标注失败: {e}")))?;
        self.set_meta_value("group_annotations_json", &raw)?;
        Ok(applied)
    }

    /// 在单一 `group_annotations_lock()` 互斥锁下执行原子读-改-写批量更新：
    /// 回调接收当前全量标注可变切片并可就地修改/追加，返回实际发生变更的群组数；仅当返回值 > 0 时回写数据库，
    /// 消除 `batch_update_group_tags` / `manage_group_tag` 中的 O(N²) 写放大与并发丢更新竞态。
    pub fn update_group_annotations_batch<F>(&self, mutator: F) -> AppResult<usize>
    where
        F: FnOnce(&mut Vec<crate::models::GroupAnnotation>) -> usize,
    {
        let _guard = Self::group_annotations_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_group_annotations()?;
        let changed = mutator(&mut list);
        if changed == 0 {
            return Ok(0);
        }
        list.retain(|x| !(x.tags.is_empty() && x.note.trim().is_empty()));
        if list.len() > 5000 {
            list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            list.truncate(5000);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化群组标注失败: {e}")))?;
        self.set_meta_value("group_annotations_json", &raw)?;
        Ok(changed)
    }

    // ---------- Account Role Profiles (stored in settings meta across SQLite & MySQL) ----------

    pub const MAX_ACCOUNT_ROLES: usize = 200;

    pub fn list_account_roles(&self) -> AppResult<Vec<crate::models::AccountRoleProfile>> {
        let Some(raw) = self.get_meta_value("account_roles_json")? else {
            return Ok(Vec::new());
        };
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub fn get_account_role(&self, id: &str) -> AppResult<Option<crate::models::AccountRoleProfile>> {
        let want = id.trim();
        if want.is_empty() {
            return Ok(None);
        }
        Ok(self.list_account_roles()?.into_iter().find(|r| r.id == want))
    }

    pub fn upsert_account_role(&self, role: &crate::models::AccountRoleProfile) -> AppResult<()> {
        let _guard = Self::account_roles_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_account_roles()?;
        if let Some(pos) = list.iter().position(|r| r.id == role.id) {
            list[pos] = role.clone();
        } else {
            if list.len() >= Self::MAX_ACCOUNT_ROLES {
                return Err(AppError::bad_request(format!(
                    "最多支持配置 {} 个账号角色方案",
                    Self::MAX_ACCOUNT_ROLES
                )));
            }
            list.push(role.clone());
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化账号角色配置失败: {e}")))?;
        self.set_meta_value("account_roles_json", &raw)
    }

    pub fn update_account_role_in_place<F>(
        &self,
        id: &str,
        mutator: F,
    ) -> AppResult<Option<crate::models::AccountRoleProfile>>
    where
        F: FnOnce(&mut crate::models::AccountRoleProfile),
    {
        let want = id.trim();
        if want.is_empty() {
            return Ok(None);
        }
        let _guard = Self::account_roles_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_account_roles()?;
        let Some(pos) = list.iter().position(|r| r.id == want) else {
            return Ok(None);
        };
        mutator(&mut list[pos]);
        let updated = list[pos].clone();
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化账号角色配置失败: {e}")))?;
        self.set_meta_value("account_roles_json", &raw)?;
        Ok(Some(updated))
    }

    pub(crate) fn remap_account_role_bot_id(
        role: &mut crate::models::AccountRoleProfile,
        remap: &HashMap<String, String>,
    ) {
        if remap.is_empty() {
            return;
        }
        let bid = role.collector_notify_bot_id.trim();
        if !bid.is_empty() {
            if let Some(canonical) = remap.get(bid) {
                role.collector_notify_bot_id = canonical.clone();
            }
        }
    }

    pub fn delete_account_role(&self, id: &str) -> AppResult<bool> {
        let want = id.trim();
        if want.is_empty() {
            return Ok(false);
        }
        let deleted = {
            let _guard = Self::account_roles_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut list = self.list_account_roles()?;
            let before = list.len();
            list.retain(|r| r.id != want);
            if list.len() == before {
                false
            } else {
                let ts = now_str();
                for r in list.iter_mut() {
                    if r.collector_followup_role_id.trim() == want {
                        r.collector_followup_role_id.clear();
                        r.updated_at = ts.clone();
                    }
                }
                let raw = serde_json::to_string(&list)
                    .map_err(|e| AppError::internal(format!("序列化账号角色配置失败: {e}")))?;
                self.set_meta_value("account_roles_json", &raw)?;
                true
            }
        };
        if deleted {
            let _ = self.clear_role_digest_seen(want);
            let _ = self.clear_role_daily_pool(want);
            let _ = self.clear_role_intel_archive(want);
            let _ = self.clear_role_engage_memory(want);
            let _ = self.clear_role_invite_ledger(want);
            let _ = self.delete_role_digest_drafts_for_role(want);
            let _ = self.clear_role_source_health(want);
        }
        Ok(deleted)
    }

    const ROLE_DIGEST_SEEN_TTL_SECS: i64 = 7 * 86_400;
    const MAX_ROLE_DIGEST_SEEN_PER_ROLE: usize = 240;

    fn load_role_digest_seen_map(&self) -> HashMap<String, Vec<(String, i64)>> {
        let Some(raw) = self
            .get_meta_value("role_digest_seen_json")
            .ok()
            .flatten()
        else {
            return HashMap::new();
        };
        serde_json::from_str::<HashMap<String, Vec<(String, i64)>>>(&raw).unwrap_or_default()
    }

    /// 读取指定收集员角色近 7 天内已发群的资讯去重指纹集合（自动过滤过期项）。
    pub fn get_role_digest_seen_set(&self, role_id: &str) -> AppResult<HashSet<String>> {
        let want = role_id.trim();
        if want.is_empty() {
            return Ok(HashSet::new());
        }
        let _guard = Self::role_digest_seen_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ROLE_DIGEST_SEEN_TTL_SECS;
        let map = self.load_role_digest_seen_map();
        let set = map
            .get(want)
            .map(|entries| {
                entries
                    .iter()
                    .filter(|(_, ts)| *ts >= cutoff)
                    .map(|(fp, _)| fp.clone())
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        Ok(set)
    }

    /// 记录指定收集员角色本轮已成功发群的资讯指纹（自动淘汰 7 天前过期项并限制单角色最多保留 240 条）。
    pub fn record_role_digest_seen(
        &self,
        role_id: &str,
        fingerprints: &[String],
    ) -> AppResult<usize> {
        let want = role_id.trim();
        if want.is_empty() || fingerprints.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_digest_seen_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now_ts = chrono::Utc::now().timestamp();
        let cutoff = now_ts - Self::ROLE_DIGEST_SEEN_TTL_SECS;
        let mut map = self.load_role_digest_seen_map();
        // 顺带裁剪所有角色中已过期的历史指纹，避免长期堆积
        for entries in map.values_mut() {
            entries.retain(|(_, ts)| *ts >= cutoff);
        }
        map.retain(|_, entries| !entries.is_empty());

        let bucket = map.entry(want.to_string()).or_default();
        let mut added = 0usize;
        for fp in fingerprints {
            let clean = fp.trim();
            if clean.is_empty() {
                continue;
            }
            if let Some(pos) = bucket.iter().position(|(k, _)| k == clean) {
                bucket[pos].1 = now_ts;
            } else {
                bucket.push((clean.to_string(), now_ts));
                added += 1;
            }
        }
        if bucket.len() > Self::MAX_ROLE_DIGEST_SEEN_PER_ROLE {
            bucket.sort_by_key(|(_, ts)| *ts);
            let drop_n = bucket.len() - Self::MAX_ROLE_DIGEST_SEEN_PER_ROLE;
            bucket.drain(0..drop_n);
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化资讯去重指纹失败: {e}")))?;
        self.set_meta_value("role_digest_seen_json", &raw)?;
        Ok(added)
    }

    /// 统计指定收集员角色近 7 天内仍在有效期内的资讯去重指纹数量（供卡片展示与一键清空提示）。
    pub fn count_role_digest_seen(&self, role_id: &str) -> usize {
        let want = role_id.trim();
        if want.is_empty() {
            return 0;
        }
        let _guard = Self::role_digest_seen_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ROLE_DIGEST_SEEN_TTL_SECS;
        let map = self.load_role_digest_seen_map();
        map.get(want)
            .map(|entries| entries.iter().filter(|(_, ts)| *ts >= cutoff).count())
            .unwrap_or(0)
    }

    /// 清空指定收集员角色的跨运行资讯去重历史（便于运营手动重新发布测试或重推日报）。
    pub fn clear_role_digest_seen(&self, role_id: &str) -> AppResult<usize> {
        let want = role_id.trim();
        if want.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_digest_seen_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_role_digest_seen_map();
        let removed = map.remove(want).map(|v| v.len()).unwrap_or(0);
        if removed > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化资讯去重指纹失败: {e}")))?;
            self.set_meta_value("role_digest_seen_json", &raw)?;
        }
        let _ = self.clear_role_daily_pool(want);
        Ok(removed)
    }

    // ---- 信息收集员当日累计快照池（TrendRadar `daily` 模式与频次追踪） ----
    const MAX_ROLE_DAILY_POOL_PER_ROLE: usize = 80;

    fn load_role_daily_pool_map(
        &self,
    ) -> HashMap<String, crate::models::RoleDailyPoolBucket> {
        let Some(raw) = self
            .get_meta_value("role_digest_daily_pool_json")
            .ok()
            .flatten()
        else {
            return HashMap::new();
        };
        serde_json::from_str::<HashMap<String, crate::models::RoleDailyPoolBucket>>(&raw)
            .unwrap_or_default()
    }

    /// 读取指定角色今日的累计资讯快照条目（自动忽略昨日及更早过期数据）。
    pub fn get_role_daily_pool_entries(
        &self,
        role_id: &str,
        today: &str,
    ) -> Vec<crate::models::RoleDailyPoolEntry> {
        let want = role_id.trim();
        if want.is_empty() {
            return Vec::new();
        }
        let _guard = Self::role_daily_pool_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let map = self.load_role_daily_pool_map();
        match map.get(want) {
            Some(bucket) if bucket.date == today => bucket.entries.clone(),
            _ => Vec::new(),
        }
    }

    /// 将本轮抓取结果合并写入角色当日快照池（累计出现频次与最佳名次），返回合并后的今日全量池。
    pub fn upsert_role_daily_pool(
        &self,
        role_id: &str,
        today: &str,
        items_with_fp: &[(String, crate::models::CollectedInfoItem)],
    ) -> AppResult<Vec<crate::models::RoleDailyPoolEntry>> {
        let want = role_id.trim();
        if want.is_empty() {
            return Ok(Vec::new());
        }
        let _guard = Self::role_daily_pool_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_role_daily_pool_map();
        // 自动淘汰所有非今日的历史桶，保持持久化体积极小
        map.retain(|_, b| b.date == today && !b.entries.is_empty());
        let bucket = map
            .entry(want.to_string())
            .or_insert_with(|| crate::models::RoleDailyPoolBucket {
                date: today.to_string(),
                entries: Vec::new(),
            });
        if bucket.date != today {
            bucket.date = today.to_string();
            bucket.entries.clear();
        }
        let now_hm = chrono::Local::now().format("%H:%M").to_string();
        for (fp, it) in items_with_fp {
            if fp.trim().is_empty() {
                continue;
            }
            if let Some(pos) = bucket.entries.iter().position(|e| e.fingerprint == *fp) {
                let ent = &mut bucket.entries[pos];
                ent.appearances = ent.appearances.saturating_add(1);
                if let Some(r_new) = it.rank {
                    ent.prev_rank = ent.last_rank;
                    ent.last_rank = Some(r_new);
                    ent.best_rank = Some(match ent.best_rank {
                        Some(r_old) => r_old.min(r_new),
                        None => r_new,
                    });
                    if ent.rank_history.last().map(|(_, r)| *r) != Some(r_new)
                        || ent.rank_history.is_empty()
                    {
                        ent.rank_history.push((now_hm.clone(), r_new));
                        if ent.rank_history.len() > 12 {
                            let drop_n = ent.rank_history.len() - 12;
                            ent.rank_history.drain(0..drop_n);
                        }
                    }
                }
                if ent.first_seen_at.is_empty() {
                    ent.first_seen_at = now_hm.clone();
                }
                if it.hot_score >= ent.item.hot_score || ent.item.summary.is_empty() {
                    let mut updated = it.clone();
                    updated.first_seen_at = ent.first_seen_at.clone();
                    updated.appearances = ent.appearances;
                    updated.prev_rank = ent.prev_rank;
                    if let (Some(pr), Some(cr)) = (ent.prev_rank, it.rank) {
                        updated.rank_delta = Some(pr as i32 - cr as i32);
                    }
                    ent.item = updated;
                }
            } else {
                let mut stored_item = it.clone();
                let first_hm = if stored_item.first_seen_at.trim().is_empty() {
                    now_hm.clone()
                } else {
                    stored_item.first_seen_at.clone()
                };
                stored_item.first_seen_at = first_hm.clone();
                stored_item.appearances = stored_item.appearances.max(1);
                let rank_history = it
                    .rank
                    .map(|r| vec![(first_hm.clone(), r)])
                    .unwrap_or_default();
                bucket.entries.push(crate::models::RoleDailyPoolEntry {
                    fingerprint: fp.clone(),
                    appearances: 1,
                    best_rank: it.rank,
                    prev_rank: None,
                    last_rank: it.rank,
                    first_seen_at: first_hm,
                    rank_history,
                    item: stored_item,
                });
            }
        }
        if bucket.entries.len() > Self::MAX_ROLE_DAILY_POOL_PER_ROLE {
            bucket.entries.sort_by(|a, b| {
                b.item
                    .hot_score
                    .partial_cmp(&a.item.hot_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.appearances.cmp(&a.appearances))
                    .then_with(|| b.item.published_ts.cmp(&a.item.published_ts))
            });
            bucket.entries.truncate(Self::MAX_ROLE_DAILY_POOL_PER_ROLE);
        }
        let result = bucket.entries.clone();
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化每日资讯快照池失败: {e}")))?;
        self.set_meta_value("role_digest_daily_pool_json", &raw)?;
        Ok(result)
    }

    pub fn clear_role_daily_pool(&self, role_id: &str) -> AppResult<usize> {
        let want = role_id.trim();
        if want.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_daily_pool_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_role_daily_pool_map();
        let removed = map.remove(want).map(|b| b.entries.len()).unwrap_or(0);
        if removed > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化每日资讯快照池失败: {e}")))?;
            self.set_meta_value("role_digest_daily_pool_json", &raw)?;
        }
        Ok(removed)
    }

    // ---- 信息收集员 30 日历史情报归档库（站内检索 / 话题趋势 / AI 专题周报） ----
    const ROLE_INTEL_ARCHIVE_RETENTION_DAYS: i64 = 30;
    const MAX_ROLE_INTEL_ARCHIVE_ENTRIES: usize = 1_500;

    fn load_role_intel_archive_unlocked(&self) -> Vec<crate::models::RoleIntelArchiveEntry> {
        let Some(raw) = self
            .get_meta_value("role_intel_archive_json")
            .ok()
            .flatten()
        else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<crate::models::RoleIntelArchiveEntry>>(&raw).unwrap_or_default()
    }

    /// 归档一轮信息收集条目至 30 日历史情报库（按 `role_id + date + fingerprint` 幂等合并累计在榜次数与最佳名次）。
    pub fn record_role_intel_archive(
        &self,
        role_id: &str,
        role_name: &str,
        date: &str,
        items_with_fp: &[(String, crate::models::CollectedInfoItem)],
    ) -> AppResult<usize> {
        let rid = role_id.trim();
        if rid.is_empty() || items_with_fp.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_intel_archive_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff_date = (chrono::Local::now()
            - chrono::Duration::days(Self::ROLE_INTEL_ARCHIVE_RETENTION_DAYS))
        .format("%Y-%m-%d")
        .to_string();
        let now_s = now_str();
        let mut list = self.load_role_intel_archive_unlocked();
        list.retain(|e| e.date.as_str() >= cutoff_date.as_str());

        let mut upserted = 0usize;
        for (fp, it) in items_with_fp {
            if fp.trim().is_empty() || it.title.trim().is_empty() {
                continue;
            }
            if let Some(pos) = list
                .iter()
                .position(|e| e.role_id == rid && e.date == date && e.fingerprint == *fp)
            {
                let ent = &mut list[pos];
                ent.role_name = role_name.to_string();
                ent.appearances = ent.appearances.saturating_add(1).max(it.appearances);
                if let Some(r) = it.rank {
                    ent.best_rank = Some(match ent.best_rank {
                        Some(old) => old.min(r),
                        None => r,
                    });
                    ent.last_rank = Some(r);
                }
                if it.rank_delta.is_some() {
                    ent.rank_delta = it.rank_delta;
                }
                if it.hot_score > ent.hot_score {
                    ent.hot_score = it.hot_score;
                }
                if it.cross_source_count > ent.cross_source_count {
                    ent.cross_source_count = it.cross_source_count;
                }
                if ent.topic_group.is_empty() && !it.topic_group.is_empty() {
                    ent.topic_group = it.topic_group.clone();
                }
                if ent.summary.is_empty() && !it.summary.is_empty() {
                    ent.summary = it.summary.chars().take(280).collect();
                }
                if it.ai_relevance_score.is_some() {
                    ent.ai_relevance_score = it.ai_relevance_score;
                }
                ent.last_seen_at = now_s.clone();
            } else {
                list.push(crate::models::RoleIntelArchiveEntry {
                    id: format!("intel_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
                    role_id: rid.to_string(),
                    role_name: role_name.to_string(),
                    date: date.to_string(),
                    fingerprint: fp.clone(),
                    source_kind: it.source_kind.clone(),
                    source_label: it.source_label.chars().take(64).collect(),
                    topic_group: it.topic_group.chars().take(48).collect(),
                    title: it.title.chars().take(180).collect(),
                    summary: it.summary.chars().take(280).collect(),
                    url: it.url.chars().take(400).collect(),
                    best_rank: it.rank,
                    last_rank: it.rank,
                    rank_delta: it.rank_delta,
                    hot_value: it.hot_value.chars().take(40).collect(),
                    hot_score: it.hot_score,
                    cross_source_count: it.cross_source_count.max(1),
                    appearances: it.appearances.max(1),
                    ai_relevance_score: it.ai_relevance_score,
                    first_seen_at: now_s.clone(),
                    last_seen_at: now_s.clone(),
                });
            }
            upserted += 1;
        }

        if list.len() > Self::MAX_ROLE_INTEL_ARCHIVE_ENTRIES {
            list.sort_by(|a, b| {
                b.date
                    .cmp(&a.date)
                    .then_with(|| {
                        b.hot_score
                            .partial_cmp(&a.hot_score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
            });
            list.truncate(Self::MAX_ROLE_INTEL_ARCHIVE_ENTRIES);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化历史情报归档库失败: {e}")))?;
        self.set_meta_value("role_intel_archive_json", &raw)?;
        Ok(upserted)
    }

    /// 检索近 `days` 天内的历史情报归档记录（支持 RBAC 角色隔离 + 关键词/角色/来源/主题多维筛选）。
    #[allow(clippy::too_many_arguments)]
    pub fn query_role_intel_archive(
        &self,
        allowed_role_ids: Option<&HashSet<String>>,
        role_id: Option<&str>,
        q: Option<&str>,
        source_kind: Option<&str>,
        topic_group: Option<&str>,
        days: u32,
        limit: usize,
    ) -> AppResult<Vec<crate::models::RoleIntelArchiveEntry>> {
        let _guard = Self::role_intel_archive_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff_date = (chrono::Local::now()
            - chrono::Duration::days(i64::from(days.clamp(1, 30).saturating_sub(1))))
        .format("%Y-%m-%d")
        .to_string();
        let rid_filter = role_id.map(str::trim).filter(|s| !s.is_empty());
        let kw_lower = q
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        let sk_filter = source_kind
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
        let tg_filter = topic_group
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));

        let mut list = self.load_role_intel_archive_unlocked();
        list.retain(|e| {
            if e.date.as_str() < cutoff_date.as_str() {
                return false;
            }
            if let Some(allowed) = allowed_role_ids {
                if !allowed.contains(&e.role_id) {
                    return false;
                }
            }
            if let Some(rid) = rid_filter {
                if e.role_id != rid {
                    return false;
                }
            }
            if let Some(sk) = sk_filter {
                if !e.source_kind.eq_ignore_ascii_case(sk) {
                    return false;
                }
            }
            if let Some(tg) = tg_filter {
                if !e.topic_group.eq_ignore_ascii_case(tg) {
                    return false;
                }
            }
            if let Some(ref kw) = kw_lower {
                let hit = e.title.to_ascii_lowercase().contains(kw)
                    || e.summary.to_ascii_lowercase().contains(kw)
                    || e.topic_group.to_ascii_lowercase().contains(kw)
                    || e.source_label.to_ascii_lowercase().contains(kw)
                    || e.role_name.to_ascii_lowercase().contains(kw);
                if !hit {
                    return false;
                }
            }
            true
        });
        list.sort_by(|a, b| {
            b.date
                .cmp(&a.date)
                .then_with(|| {
                    b.hot_score
                        .partial_cmp(&a.hot_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
        });
        list.truncate(limit.clamp(1, 500));
        Ok(list)
    }

    pub fn clear_role_intel_archive(&self, role_id: &str) -> AppResult<usize> {
        let want = role_id.trim();
        if want.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_intel_archive_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_role_intel_archive_unlocked();
        let before = list.len();
        list.retain(|e| e.role_id != want);
        let removed = before.saturating_sub(list.len());
        if removed > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化历史情报归档库失败: {e}")))?;
            self.set_meta_value("role_intel_archive_json", &raw)?;
        }
        Ok(removed)
    }

    // ---- 气氛活跃员跨天按群发言防复读记忆 ----
    pub const ROLE_ENGAGE_MEMORY_TTL_SECS: i64 = 5 * 86_400;
    const MAX_ROLE_ENGAGE_MEMORY_PER_ROLE: usize = 600;

    /// 发言文本归一化指纹：小写化并仅保留字母/数字/CJK 等文字字符（忽略空白、标点与表情差异），截取前 64 字。
    pub fn engage_line_fingerprint(text: &str) -> String {
        text.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .take(64)
            .collect()
    }

    fn load_role_engage_memory_map(&self) -> HashMap<String, Vec<(String, i64, String)>> {
        let Some(raw) = self
            .get_meta_value("role_engage_memory_json")
            .ok()
            .flatten()
        else {
            return HashMap::new();
        };
        serde_json::from_str::<HashMap<String, Vec<(String, i64, String)>>>(&raw).unwrap_or_default()
    }

    /// 读取指定气氛活跃员角色在某目标群近 5 天内已发过的发言 `(指纹, 原文预览)`，按发送时间从旧到新排列。
    pub fn get_role_engage_memory(&self, role_id: &str, group_id: i64) -> Vec<(String, String)> {
        let rid = role_id.trim();
        if rid.is_empty() || group_id == 0 {
            return Vec::new();
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ROLE_ENGAGE_MEMORY_TTL_SECS;
        let prefix = format!("{group_id}::");
        let mut rows: Vec<(i64, String, String)> = self
            .load_role_engage_memory_map()
            .remove(rid)
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, ts, _)| *ts >= cutoff)
            .filter_map(|(k, ts, text)| k.strip_prefix(&prefix).map(|fp| (ts, fp.to_string(), text)))
            .collect();
        rows.sort_by_key(|(ts, _, _)| *ts);
        rows.into_iter().map(|(_, fp, text)| (fp, text)).collect()
    }

    /// 记录气氛活跃员在某目标群成功发出的一条发言（`fingerprint_src` 用于计算防复读指纹，`text` 为供 AI 规避参考的原文预览）。
    pub fn record_role_engage_line(
        &self,
        role_id: &str,
        group_id: i64,
        fingerprint_src: &str,
        text: &str,
    ) -> AppResult<bool> {
        let rid = role_id.trim();
        let fp = Self::engage_line_fingerprint(fingerprint_src);
        if rid.is_empty() || group_id == 0 || fp.is_empty() {
            return Ok(false);
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now_ts = chrono::Utc::now().timestamp();
        let cutoff = now_ts - Self::ROLE_ENGAGE_MEMORY_TTL_SECS;
        let mut map = self.load_role_engage_memory_map();
        for entries in map.values_mut() {
            entries.retain(|(_, ts, _)| *ts >= cutoff);
        }
        map.retain(|_, entries| !entries.is_empty());

        let composite = format!("{group_id}::{fp}");
        let preview: String = text.trim().chars().take(120).collect();
        let bucket = map.entry(rid.to_string()).or_default();
        let inserted = if let Some(pos) = bucket.iter().position(|(k, _, _)| k == &composite) {
            bucket[pos].1 = now_ts;
            bucket[pos].2 = preview;
            false
        } else {
            bucket.push((composite, now_ts, preview));
            true
        };
        if bucket.len() > Self::MAX_ROLE_ENGAGE_MEMORY_PER_ROLE {
            bucket.sort_by_key(|(_, ts, _)| *ts);
            let drop_n = bucket.len() - Self::MAX_ROLE_ENGAGE_MEMORY_PER_ROLE;
            bucket.drain(0..drop_n);
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化活跃发言记忆失败: {e}")))?;
        self.set_meta_value("role_engage_memory_json", &raw)?;
        Ok(inserted)
    }

    /// 统计指定气氛活跃员角色近 5 天仍有效的防复读发言记忆条数。
    pub fn count_role_engage_memory(&self, role_id: &str) -> usize {
        let rid = role_id.trim();
        if rid.is_empty() {
            return 0;
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ROLE_ENGAGE_MEMORY_TTL_SECS;
        self.load_role_engage_memory_map()
            .get(rid)
            .map(|entries| entries.iter().filter(|(_, ts, _)| *ts >= cutoff).count())
            .unwrap_or(0)
    }

    /// 清空指定气氛活跃员角色的跨天防复读发言记忆。
    pub fn clear_role_engage_memory(&self, role_id: &str) -> AppResult<usize> {
        let rid = role_id.trim();
        if rid.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_role_engage_memory_map();
        let removed = map.remove(rid).map(|v| v.len()).unwrap_or(0);
        if removed > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化活跃发言记忆失败: {e}")))?;
            self.set_meta_value("role_engage_memory_json", &raw)?;
        }
        Ok(removed)
    }

    // ---- 气氛活跃员「账号 × 群」禁言/无发言权限账本 ----
    pub const ENGAGE_WRITE_BLOCK_TTL_SECS: i64 = 7 * 86_400;
    const MAX_ENGAGE_WRITE_BLOCKS: usize = 3000;

    fn load_engage_write_block_map(&self) -> HashMap<String, (i64, String)> {
        let Some(raw) = self
            .get_meta_value("engage_write_block_json")
            .ok()
            .flatten()
        else {
            return HashMap::new();
        };
        serde_json::from_str::<HashMap<String, (i64, String)>>(&raw).unwrap_or_default()
    }

    /// 读取 7 天内仍有效的「账号在某群被禁言 / 封禁 / 无发言权限」记录：`(account_id, group_id) -> (记录时间戳, 原因)`。
    pub fn get_engage_write_blocks(&self) -> HashMap<(String, i64), (i64, String)> {
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ENGAGE_WRITE_BLOCK_TTL_SECS;
        self.load_engage_write_block_map()
            .into_iter()
            .filter(|(_, (ts, _))| *ts >= cutoff)
            .filter_map(|(k, v)| {
                let (acc, gid) = k.rsplit_once("::")?;
                let gid = gid.parse::<i64>().ok()?;
                Some(((acc.to_string(), gid), v))
            })
            .collect()
    }

    /// 记录账号在某群发言被确定性拒绝（禁言/封禁/无权限），7 天内活跃员自动跳过该「账号 × 群」组合。
    pub fn record_engage_write_block(
        &self,
        account_id: &str,
        group_id: i64,
        reason: &str,
    ) -> AppResult<()> {
        let acc = account_id.trim();
        if acc.is_empty() || group_id == 0 {
            return Ok(());
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now_ts = chrono::Utc::now().timestamp();
        let cutoff = now_ts - Self::ENGAGE_WRITE_BLOCK_TTL_SECS;
        let mut map = self.load_engage_write_block_map();
        map.retain(|_, (ts, _)| *ts >= cutoff);
        let clean_reason: String = reason.trim().chars().take(160).collect();
        map.insert(format!("{acc}::{group_id}"), (now_ts, clean_reason));
        if map.len() > Self::MAX_ENGAGE_WRITE_BLOCKS {
            let mut entries: Vec<(String, i64)> = map.iter().map(|(k, (ts, _))| (k.clone(), *ts)).collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let drop_n = map.len() - Self::MAX_ENGAGE_WRITE_BLOCKS;
            for (k, _) in entries.into_iter().take(drop_n) {
                map.remove(&k);
            }
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化禁言账本失败: {e}")))?;
        self.set_meta_value("engage_write_block_json", &raw)
    }

    /// 解除指定「账号 × 群」组合的禁言跳过记录（运营确认已解禁后手动恢复），返回解除数量。
    pub fn clear_engage_write_blocks(&self, pairs: &[(String, i64)]) -> AppResult<usize> {
        if pairs.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_engage_write_block_map();
        let mut removed = 0usize;
        for (acc, gid) in pairs {
            if map.remove(&format!("{}::{gid}", acc.trim())).is_some() {
                removed += 1;
            }
        }
        if removed > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化禁言账本失败: {e}")))?;
            self.set_meta_value("engage_write_block_json", &raw)?;
        }
        Ok(removed)
    }

    /// 账号删除级联清理：移除已删账号在禁言/无发言权限账本中的悬空条目，避免长期残留孤儿数据。
    pub fn clear_engage_write_blocks_for_accounts(
        &self,
        deleted_account_ids: &HashSet<String>,
    ) -> AppResult<usize> {
        if deleted_account_ids.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_engage_write_block_map();
        let before = map.len();
        map.retain(|k, _| {
            k.rsplit_once("::")
                .map(|(acc, _)| !deleted_account_ids.contains(acc.trim()))
                .unwrap_or(true)
        });
        let removed = before.saturating_sub(map.len());
        if removed > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化禁言账本失败: {e}")))?;
            self.set_meta_value("engage_write_block_json", &raw)?;
        }
        Ok(removed)
    }

    /// 当账号全量刷新已加群缓存（`complete == true`）时，自动清除该账号已不再所属群组的幽灵禁言记录（被踢/外部退群）。
    pub fn prune_engage_write_blocks_not_in_groups(
        &self,
        account_id: &str,
        active_group_ids: &HashSet<i64>,
    ) -> AppResult<usize> {
        let acc = account_id.trim();
        if acc.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_engage_write_block_map();
        let before = map.len();
        map.retain(|k, _| {
            let Some((entry_acc, gid_str)) = k.rsplit_once("::") else {
                return true;
            };
            if entry_acc.trim() != acc {
                return true;
            }
            gid_str
                .parse::<i64>()
                .map(|gid| active_group_ids.contains(&gid))
                .unwrap_or(true)
        });
        let removed = before.saturating_sub(map.len());
        if removed > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化禁言账本失败: {e}")))?;
            self.set_meta_value("engage_write_block_json", &raw)?;
        }
        Ok(removed)
    }

    // ---- 拉群专员跨天已邀请/隐私拒绝去重账本 ----
    const ROLE_INVITE_LEDGER_TTL_SECS: i64 = 30 * 86_400;
    const MAX_ROLE_INVITE_LEDGER_PER_ROLE: usize = 3000;

    fn load_role_invite_ledger_map(&self) -> HashMap<String, Vec<(String, i64)>> {
        let Some(raw) = self
            .get_meta_value("role_invite_ledger_json")
            .ok()
            .flatten()
        else {
            return HashMap::new();
        };
        serde_json::from_str::<HashMap<String, Vec<(String, i64)>>>(&raw).unwrap_or_default()
    }

    /// 读取指定拉群角色针对某目标群（30 天内）已成功拉入或终态隐私拒绝的 `@username` 集合（小写无 `@`）。
    pub fn get_role_invite_ledger_set(
        &self,
        role_id: &str,
        group_key: &str,
    ) -> AppResult<HashSet<String>> {
        let rid = role_id.trim();
        let gkey = group_key.trim().to_ascii_lowercase();
        if rid.is_empty() || gkey.is_empty() {
            return Ok(HashSet::new());
        }
        let _guard = Self::role_invite_ledger_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ROLE_INVITE_LEDGER_TTL_SECS;
        let map = self.load_role_invite_ledger_map();
        let prefix = format!("{gkey}::");
        let set = map
            .get(rid)
            .map(|entries| {
                entries
                    .iter()
                    .filter(|(_, ts)| *ts >= cutoff)
                    .filter_map(|(k, _)| k.strip_prefix(&prefix).map(String::from))
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        Ok(set)
    }

    /// 返回指定拉群角色当前有效去重账本条目总数。
    pub fn count_role_invite_ledger(&self, role_id: &str) -> usize {
        let rid = role_id.trim();
        if rid.is_empty() {
            return 0;
        }
        let _guard = Self::role_invite_ledger_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ROLE_INVITE_LEDGER_TTL_SECS;
        self.load_role_invite_ledger_map()
            .get(rid)
            .map(|entries| entries.iter().filter(|(_, ts)| *ts >= cutoff).count())
            .unwrap_or(0)
    }

    /// 记录单次拉群结果（成功或终态跳过）到该角色的去重账本（按 `(group_key, username)` 30 天去重）。
    pub fn record_role_invite_attempt(
        &self,
        role_id: &str,
        group_key: &str,
        username: &str,
    ) -> AppResult<bool> {
        let rid = role_id.trim();
        let gkey = group_key.trim().to_ascii_lowercase();
        let uname = username.trim().trim_start_matches('@').to_ascii_lowercase();
        if rid.is_empty() || gkey.is_empty() || uname.is_empty() {
            return Ok(false);
        }
        let _guard = Self::role_invite_ledger_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now_ts = chrono::Utc::now().timestamp();
        let cutoff = now_ts - Self::ROLE_INVITE_LEDGER_TTL_SECS;
        let mut map = self.load_role_invite_ledger_map();
        for entries in map.values_mut() {
            entries.retain(|(_, ts)| *ts >= cutoff);
        }
        map.retain(|_, entries| !entries.is_empty());

        let composite = format!("{gkey}::{uname}");
        let bucket = map.entry(rid.to_string()).or_default();
        let inserted = if let Some(pos) = bucket.iter().position(|(k, _)| k == &composite) {
            bucket[pos].1 = now_ts;
            false
        } else {
            bucket.push((composite, now_ts));
            true
        };
        if bucket.len() > Self::MAX_ROLE_INVITE_LEDGER_PER_ROLE {
            bucket.sort_by_key(|(_, ts)| *ts);
            let drop_n = bucket.len() - Self::MAX_ROLE_INVITE_LEDGER_PER_ROLE;
            bucket.drain(0..drop_n);
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化拉群去重账本失败: {e}")))?;
        self.set_meta_value("role_invite_ledger_json", &raw)?;
        Ok(inserted)
    }

    /// 清空指定拉群专员角色的跨天去重账本。
    pub fn clear_role_invite_ledger(&self, role_id: &str) -> AppResult<usize> {
        let rid = role_id.trim();
        if rid.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_invite_ledger_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_role_invite_ledger_map();
        let removed = map.remove(rid).map(|v| v.len()).unwrap_or(0);
        if removed > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化拉群去重账本失败: {e}")))?;
            self.set_meta_value("role_invite_ledger_json", &raw)?;
        }
        Ok(removed)
    }

    // ---- 信息收集员「先审后发」草稿箱 ----
    const MAX_ROLE_DIGEST_DRAFTS: usize = 60;

    pub fn list_role_digest_drafts(&self) -> AppResult<Vec<crate::models::RoleDigestDraft>> {
        let Some(raw) = self.get_meta_value("role_digest_drafts_json")? else {
            return Ok(Vec::new());
        };
        let mut drafts: Vec<crate::models::RoleDigestDraft> =
            serde_json::from_str(&raw).unwrap_or_default();
        drafts.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(drafts)
    }

    pub fn get_role_digest_draft(
        &self,
        draft_id: &str,
    ) -> AppResult<Option<crate::models::RoleDigestDraft>> {
        let want = draft_id.trim();
        if want.is_empty() {
            return Ok(None);
        }
        Ok(self
            .list_role_digest_drafts()?
            .into_iter()
            .find(|d| d.id == want))
    }

    pub fn upsert_role_digest_draft(
        &self,
        draft: &crate::models::RoleDigestDraft,
    ) -> AppResult<()> {
        let _guard = Self::role_digest_drafts_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_role_digest_drafts()?;
        if let Some(pos) = list.iter().position(|d| d.id == draft.id) {
            list[pos] = draft.clone();
        } else {
            list.insert(0, draft.clone());
        }
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        if list.len() > Self::MAX_ROLE_DIGEST_DRAFTS {
            list.truncate(Self::MAX_ROLE_DIGEST_DRAFTS);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化日报草稿失败: {e}")))?;
        self.set_meta_value("role_digest_drafts_json", &raw)?;
        Ok(())
    }

    pub fn delete_role_digest_draft(&self, draft_id: &str) -> AppResult<bool> {
        let want = draft_id.trim();
        if want.is_empty() {
            return Ok(false);
        }
        let _guard = Self::role_digest_drafts_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_role_digest_drafts()?;
        let before = list.len();
        list.retain(|d| d.id != want);
        if list.len() == before {
            return Ok(false);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化日报草稿失败: {e}")))?;
        self.set_meta_value("role_digest_drafts_json", &raw)?;
        Ok(true)
    }

    pub fn delete_role_digest_drafts_for_role(&self, role_id: &str) -> AppResult<usize> {
        let want = role_id.trim();
        if want.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_digest_drafts_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_role_digest_drafts()?;
        let before = list.len();
        list.retain(|d| d.role_id != want);
        let removed = before.saturating_sub(list.len());
        if removed > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化日报草稿失败: {e}")))?;
            self.set_meta_value("role_digest_drafts_json", &raw)?;
        }
        Ok(removed)
    }

    /// 批量清理已处理（`status != "pending"`，即已发布或已丢弃）的历史日报草稿，严格保留待审草稿与其他租户草稿。
    pub fn clear_processed_role_digest_drafts(
        &self,
        visible_role_ids: Option<&HashSet<String>>,
    ) -> AppResult<usize> {
        let _guard = Self::role_digest_drafts_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_role_digest_drafts()?;
        let before = list.len();
        list.retain(|d| {
            if d.status == "pending" {
                return true;
            }
            if let Some(vis) = visible_role_ids {
                if !vis.contains(&d.role_id) {
                    return true;
                }
            }
            false
        });
        let removed = before.saturating_sub(list.len());
        if removed > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化日报草稿失败: {e}")))?;
            self.set_meta_value("role_digest_drafts_json", &raw)?;
        }
        Ok(removed)
    }

    // ---- 信息收集员单源健康度追踪 ----

    pub fn list_all_role_source_health(
        &self,
    ) -> AppResult<HashMap<String, Vec<crate::models::RoleSourceHealthRecord>>> {
        let Some(raw) = self.get_meta_value("role_source_health_json")? else {
            return Ok(HashMap::new());
        };
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    /// 批量更新某个收集员角色下各信息源的最新健康状态（`(source_key, source_kind, Result<item_count, err_msg>)`）。
    pub fn record_role_source_health_batch(
        &self,
        role_id: &str,
        outcomes: &[(String, String, Result<usize, String>)],
    ) -> AppResult<()> {
        let rid = role_id.trim();
        if rid.is_empty() || outcomes.is_empty() {
            return Ok(());
        }
        let _guard = Self::role_source_health_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = now_str();
        let mut map = self.list_all_role_source_health()?;
        let bucket = map.entry(rid.to_string()).or_default();
        for (src_key, src_kind, res) in outcomes {
            let clean_key = src_key.trim();
            if clean_key.is_empty() {
                continue;
            }
            let entry = if let Some(pos) = bucket
                .iter()
                .position(|r| r.source_key.eq_ignore_ascii_case(clean_key))
            {
                &mut bucket[pos]
            } else {
                bucket.push(crate::models::RoleSourceHealthRecord {
                    source_key: clean_key.to_string(),
                    source_kind: src_kind.clone(),
                    ..Default::default()
                });
                bucket.last_mut().expect("just pushed")
            };
            entry.source_kind = src_kind.clone();
            match res {
                Ok(cnt) => {
                    entry.consecutive_failures = 0;
                    entry.last_ok_at = now.clone();
                    entry.last_error.clear();
                    entry.last_item_count = *cnt;
                }
                Err(err_msg) => {
                    entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                    entry.last_error_at = now.clone();
                    entry.last_error = err_msg.chars().take(180).collect();
                }
            }
        }
        if bucket.len() > 60 {
            bucket.truncate(60);
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化信息源健康状态失败: {e}")))?;
        self.set_meta_value("role_source_health_json", &raw)?;
        Ok(())
    }

    pub fn clear_role_source_health(&self, role_id: &str) -> AppResult<()> {
        let rid = role_id.trim();
        if rid.is_empty() {
            return Ok(());
        }
        let _guard = Self::role_source_health_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.list_all_role_source_health()?;
        if map.remove(rid).is_some() {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化信息源健康状态失败: {e}")))?;
            self.set_meta_value("role_source_health_json", &raw)?;
        }
        Ok(())
    }

    /// 当收集员角色更新了配置的信息源列表时，自动剔除已被移除源的陈旧报错记录。
    pub fn retain_role_source_health(
        &self,
        role_id: &str,
        active_keys_lower: &HashSet<String>,
    ) -> AppResult<usize> {
        let rid = role_id.trim();
        if rid.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_source_health_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.list_all_role_source_health()?;
        let Some(bucket) = map.get_mut(rid) else {
            return Ok(0);
        };
        let before = bucket.len();
        bucket.retain(|r| active_keys_lower.contains(&r.source_key.trim().to_ascii_lowercase()));
        let removed = before.saturating_sub(bucket.len());
        if bucket.is_empty() {
            map.remove(rid);
        }
        if removed > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化信息源健康状态失败: {e}")))?;
            self.set_meta_value("role_source_health_json", &raw)?;
        }
        Ok(removed)
    }

    /// 合并备份或跨库迁移中的收集员信息源健康度台账（同角色同源保留最新时间戳记录）。
    pub fn merge_role_source_health_map(
        &self,
        incoming: HashMap<String, Vec<crate::models::RoleSourceHealthRecord>>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_source_health_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.list_all_role_source_health()?;
        let mut applied = 0usize;
        for (rid, recs) in incoming {
            let clean_rid = rid.trim().to_string();
            if clean_rid.is_empty() || recs.is_empty() {
                continue;
            }
            let bucket = map.entry(clean_rid).or_default();
            for rec in recs {
                let key_l = rec.source_key.trim().to_ascii_lowercase();
                if key_l.is_empty() {
                    continue;
                }
                if let Some(cur) = bucket
                    .iter_mut()
                    .find(|x| x.source_key.trim().eq_ignore_ascii_case(&key_l))
                {
                    let cur_ts = cur.last_ok_at.as_str().max(cur.last_error_at.as_str());
                    let new_ts = rec.last_ok_at.as_str().max(rec.last_error_at.as_str());
                    if new_ts >= cur_ts {
                        *cur = rec;
                        applied += 1;
                    }
                } else {
                    bucket.push(rec);
                    applied += 1;
                }
            }
        }
        if applied > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化信息源健康状态失败: {e}")))?;
            self.set_meta_value("role_source_health_json", &raw)?;
        }
        Ok(applied)
    }

    pub fn merge_role_digest_seen_map(
        &self,
        incoming: HashMap<String, Vec<(String, i64)>>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_digest_seen_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ROLE_DIGEST_SEEN_TTL_SECS;
        let mut map = self.load_role_digest_seen_map();
        let mut added = 0usize;
        for (rid, entries) in incoming {
            let clean_rid = rid.trim().to_string();
            if clean_rid.is_empty() {
                continue;
            }
            let bucket = map.entry(clean_rid).or_default();
            for (fp, ts) in entries {
                if ts < cutoff || fp.trim().is_empty() {
                    continue;
                }
                if let Some(pos) = bucket.iter().position(|(k, _)| k == &fp) {
                    bucket[pos].1 = bucket[pos].1.max(ts);
                } else {
                    bucket.push((fp, ts));
                    added += 1;
                }
            }
            if bucket.len() > Self::MAX_ROLE_DIGEST_SEEN_PER_ROLE {
                bucket.sort_by_key(|(_, ts)| *ts);
                let drop_n = bucket.len() - Self::MAX_ROLE_DIGEST_SEEN_PER_ROLE;
                bucket.drain(0..drop_n);
            }
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化资讯去重指纹失败: {e}")))?;
        self.set_meta_value("role_digest_seen_json", &raw)?;
        Ok(added)
    }

    pub fn merge_role_invite_ledger_map(
        &self,
        incoming: HashMap<String, Vec<(String, i64)>>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_invite_ledger_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ROLE_INVITE_LEDGER_TTL_SECS;
        let mut map = self.load_role_invite_ledger_map();
        let mut added = 0usize;
        for (rid, entries) in incoming {
            let clean_rid = rid.trim().to_string();
            if clean_rid.is_empty() {
                continue;
            }
            let bucket = map.entry(clean_rid).or_default();
            for (k, ts) in entries {
                if ts < cutoff || k.trim().is_empty() {
                    continue;
                }
                if let Some(pos) = bucket.iter().position(|(ek, _)| ek == &k) {
                    bucket[pos].1 = bucket[pos].1.max(ts);
                } else {
                    bucket.push((k, ts));
                    added += 1;
                }
            }
            if bucket.len() > Self::MAX_ROLE_INVITE_LEDGER_PER_ROLE {
                bucket.sort_by_key(|(_, ts)| *ts);
                let drop_n = bucket.len() - Self::MAX_ROLE_INVITE_LEDGER_PER_ROLE;
                bucket.drain(0..drop_n);
            }
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化拉群去重账本失败: {e}")))?;
        self.set_meta_value("role_invite_ledger_json", &raw)?;
        Ok(added)
    }

    pub fn merge_role_engage_memory_map(
        &self,
        incoming: HashMap<String, Vec<(String, i64, String)>>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ROLE_ENGAGE_MEMORY_TTL_SECS;
        let mut map = self.load_role_engage_memory_map();
        let mut added = 0usize;
        for (rid, entries) in incoming {
            let clean_rid = rid.trim().to_string();
            if clean_rid.is_empty() {
                continue;
            }
            let bucket = map.entry(clean_rid).or_default();
            for (k, ts, preview) in entries {
                if ts < cutoff || k.trim().is_empty() {
                    continue;
                }
                let clean_preview: String = preview.trim().chars().take(120).collect();
                if let Some(pos) = bucket.iter().position(|(ek, _, _)| ek == &k) {
                    if ts > bucket[pos].1 {
                        bucket[pos].1 = ts;
                        if !clean_preview.is_empty() {
                            bucket[pos].2 = clean_preview;
                        }
                    }
                } else {
                    bucket.push((k, ts, clean_preview));
                    added += 1;
                }
            }
            if bucket.len() > Self::MAX_ROLE_ENGAGE_MEMORY_PER_ROLE {
                bucket.sort_by_key(|(_, ts, _)| *ts);
                let drop_n = bucket.len() - Self::MAX_ROLE_ENGAGE_MEMORY_PER_ROLE;
                bucket.drain(0..drop_n);
            }
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化活跃发言记忆失败: {e}")))?;
        self.set_meta_value("role_engage_memory_json", &raw)?;
        Ok(added)
    }

    pub fn merge_engage_write_block_map(
        &self,
        incoming: HashMap<String, (i64, String)>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_engage_memory_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cutoff = chrono::Utc::now().timestamp() - Self::ENGAGE_WRITE_BLOCK_TTL_SECS;
        let mut map = self.load_engage_write_block_map();
        map.retain(|_, (ts, _)| *ts >= cutoff);
        let mut added = 0usize;
        for (k, (ts, reason)) in incoming {
            if ts < cutoff {
                continue;
            }
            let Some((acc, gid)) = k.rsplit_once("::") else {
                continue;
            };
            if acc.trim().is_empty() || gid.parse::<i64>().map(|v| v == 0).unwrap_or(true) {
                continue;
            }
            let clean_reason: String = reason.trim().chars().take(160).collect();
            match map.get_mut(&k) {
                Some(existing) => {
                    if ts > existing.0 {
                        existing.0 = ts;
                        existing.1 = clean_reason;
                    }
                }
                None => {
                    map.insert(k, (ts, clean_reason));
                    added += 1;
                }
            }
        }
        if map.len() > Self::MAX_ENGAGE_WRITE_BLOCKS {
            let mut entries: Vec<(String, i64)> =
                map.iter().map(|(k, (ts, _))| (k.clone(), *ts)).collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let drop_n = map.len() - Self::MAX_ENGAGE_WRITE_BLOCKS;
            for (k, _) in entries.into_iter().take(drop_n) {
                map.remove(&k);
            }
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化禁言账本失败: {e}")))?;
        self.set_meta_value("engage_write_block_json", &raw)?;
        Ok(added)
    }

    pub fn merge_scheduled_job_fail_streaks_map(
        &self,
        incoming: HashMap<String, u32>,
    ) -> AppResult<()> {
        if incoming.is_empty() {
            return Ok(());
        }
        let mut merged = crate::scheduler::load_scheduled_job_fail_streaks(self);
        for (jid, streak) in incoming {
            let clean = jid.trim();
            if clean.is_empty() || streak == 0 {
                continue;
            }
            let entry = merged.entry(clean.to_string()).or_insert(0);
            if streak > *entry {
                *entry = streak;
            }
        }
        if let Ok(raw) = serde_json::to_string(&merged) {
            self.set_meta_value(crate::scheduler::SCHEDULED_JOB_FAIL_STREAKS_META_KEY, &raw)?;
        }
        Ok(())
    }

    pub fn merge_proxy_patrol_last_summary(&self, incoming: serde_json::Value) -> AppResult<()> {
        if !incoming.is_object() {
            return Ok(());
        }
        let cur_ts = self
            .get_meta_value(crate::api::system::proxies::PROXY_PATROL_LAST_SUMMARY_META_KEY)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("checked_at").and_then(|x| x.as_str()).map(String::from))
            .unwrap_or_default();
        let new_ts = incoming
            .get("checked_at")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        if cur_ts.is_empty() || new_ts >= cur_ts.as_str() {
            if let Ok(raw) = serde_json::to_string(&incoming) {
                self.set_meta_value(
                    crate::api::system::proxies::PROXY_PATROL_LAST_SUMMARY_META_KEY,
                    &raw,
                )?;
            }
        }
        Ok(())
    }

    /// 汇总当前所有处于启用或运行中的业务模块（账号角色矩阵、7×24 频道搬运预设/运行中搬运任务、启用中的定时群发）
    /// 所绑定的 `(account_id, group_id) -> 业务用途说明列表`，供批量退群、重合群精简与死群清理作防误退护栏保护。
    pub fn collect_protected_group_bindings(&self) -> HashMap<(String, i64), Vec<String>> {
        self.collect_protected_group_bindings_excluding_task(None)
    }

    /// 汇总当前处于启用/活跃状态的业务群组绑定（可选排除某个指定任务 ID，供群发 `auto_leave` 在排除自身任务后
    /// 仍严格保护账号角色、频道搬运、群答疑、群监听、定时群发及其他在跑群发所依赖的群/频道不被误退）。
    pub fn collect_protected_group_bindings_excluding_task(
        &self,
        exclude_task_id: Option<&str>,
    ) -> HashMap<(String, i64), Vec<String>> {
        let mut map: HashMap<(String, i64), Vec<String>> = HashMap::new();
        let mut push_reason = |account_id: &str, group_id: i64, reason: String| {
            let aid = account_id.trim();
            if aid.is_empty() || group_id == 0 || group_id == i64::MIN {
                return;
            }
            let entry = map.entry((aid.to_string(), group_id)).or_default();
            if !entry.contains(&reason) && entry.len() < 6 {
                entry.push(reason);
            }
        };

        let extract_tg_uname = |raw: &str| -> Option<String> {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let lower = trimmed.to_ascii_lowercase();
            let mut s = lower.as_str();
            for prefix in [
                "https://t.me/s/",
                "http://t.me/s/",
                "https://t.me/",
                "http://t.me/",
                "t.me/s/",
                "t.me/",
                "https://telegram.me/",
                "http://telegram.me/",
                "telegram.me/",
                "https://telegram.dog/",
                "http://telegram.dog/",
                "telegram.dog/",
                "tg://resolve?domain=",
            ] {
                if let Some(rest) = s.strip_prefix(prefix) {
                    s = rest;
                    break;
                }
            }
            let first = s
                .trim_start_matches('@')
                .split(['/', '?', '&', '#', ' '])
                .next()
                .unwrap_or("")
                .trim();
            if first.is_empty() || first.starts_with('+') || first == "joinchat" {
                None
            } else {
                Some(first.to_string())
            }
        };

        let normalize_invite_link = |raw: &str| -> Option<String> {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let lower = trimmed.to_ascii_lowercase();
            // 仅归一化私有邀请链接（+hash 或 joinchat/hash）以大小写保留 hash 部分
            let rest = if let Some(pos) = lower.find("t.me/+") {
                &trimmed[pos + "t.me/+".len()..]
            } else if let Some(pos) = lower.find("t.me/joinchat/") {
                &trimmed[pos + "t.me/joinchat/".len()..]
            } else if let Some(pos) = lower.find("telegram.me/+") {
                &trimmed[pos + "telegram.me/+".len()..]
            } else if let Some(pos) = lower.find("telegram.me/joinchat/") {
                &trimmed[pos + "telegram.me/joinchat/".len()..]
            } else if let Some(pos) = lower.find("tg://join?invite=") {
                &trimmed[pos + "tg://join?invite=".len()..]
            } else {
                return None;
            };
            let hash = rest
                .split(['/', '?', '&', '#', ' '])
                .next()
                .unwrap_or("")
                .trim();
            if hash.is_empty() {
                None
            } else {
                Some(hash.to_string())
            }
        };

        if let Ok(roles) = self.list_account_roles() {
            let enabled_roles: Vec<_> = roles.into_iter().filter(|r| r.enabled).collect();
            let mut role_acc_uname_gids: HashMap<(String, String), i64> = HashMap::new();
            let mut role_acc_invite_gids: HashMap<(String, String), i64> = HashMap::new();
            let mut loaded_accs: HashSet<String> = HashSet::new();
            for r in &enabled_roles {
                if r.invite_group_link.trim().is_empty() && r.collector_tg_channels.is_empty() {
                    continue;
                }
                for aid in &r.account_ids {
                    let clean_aid = aid.trim();
                    if clean_aid.is_empty() || !loaded_accs.insert(clean_aid.to_string()) {
                        continue;
                    }
                    if let Ok(Some((_, _, _, groups))) = self.get_joined_groups_cache(clean_aid) {
                        for g in groups {
                            let uname = g.username.trim().trim_start_matches('@');
                            if !uname.is_empty() {
                                role_acc_uname_gids
                                    .insert((clean_aid.to_string(), uname.to_ascii_lowercase()), g.id);
                            }
                            if let Some(inv_hash) = normalize_invite_link(&g.link) {
                                role_acc_invite_gids
                                    .insert((clean_aid.to_string(), inv_hash), g.id);
                            }
                        }
                    }
                }
            }

            let resolve_role_ref_gid = |clean_aid: &str, raw_ref: &str| -> Option<i64> {
                let trimmed = raw_ref.trim();
                if let Ok(num_gid) = trimmed.parse::<i64>() {
                    if num_gid != 0 && num_gid != i64::MIN {
                        return Some(num_gid);
                    }
                }
                if let Some(inv_hash) = normalize_invite_link(trimmed) {
                    if let Some(&gid) =
                        role_acc_invite_gids.get(&(clean_aid.to_string(), inv_hash))
                    {
                        return Some(gid);
                    }
                }
                if let Some(uname) = extract_tg_uname(trimmed) {
                    if let Some(&gid) = role_acc_uname_gids.get(&(clean_aid.to_string(), uname)) {
                        return Some(gid);
                    }
                }
                None
            };

            for r in enabled_roles {
                let mut distinct_target_gids: Vec<i64> = Vec::new();
                for t in &r.target_groups {
                    push_reason(&t.account_id, t.group_id, format!("角色「{}」目标群", r.name));
                    if t.group_id != 0
                        && t.group_id != i64::MIN
                        && !distinct_target_gids.contains(&t.group_id)
                    {
                        distinct_target_gids.push(t.group_id);
                    }
                }
                for aid in &r.account_ids {
                    let clean_aid = aid.trim();
                    for &gid in &distinct_target_gids {
                        push_reason(clean_aid, gid, format!("角色「{}」执行号", r.name));
                    }
                    if let Some(gid) = resolve_role_ref_gid(clean_aid, &r.invite_group_link) {
                        push_reason(clean_aid, gid, format!("角色「{}」拉群目标", r.name));
                    }
                    for ch in &r.collector_tg_channels {
                        if let Some(gid) = resolve_role_ref_gid(clean_aid, ch) {
                            push_reason(clean_aid, gid, format!("角色「{}」采集源", r.name));
                        }
                    }
                }
            }
        }

        if let Ok(relay_presets) = self.list_relay_presets() {
            for p in relay_presets {
                for s in &p.sources {
                    push_reason(&s.account_id, s.group_id, format!("搬运预设「{}」监听源", p.name));
                }
                for t in &p.targets {
                    push_reason(&t.account_id, t.group_id, format!("搬运预设「{}」发布群", p.name));
                }
            }
        }

        if let Ok(tasks) = self.list_tasks(Some(&[
            crate::models::TaskKind::ChannelRelay,
            crate::models::TaskKind::AutoReply,
            crate::models::TaskKind::DirectWatch,
            crate::models::TaskKind::DirectKeyword,
            crate::models::TaskKind::Broadcast,
        ])) {
            for task in tasks {
                if exclude_task_id.is_some_and(|ex| task.id == ex) {
                    continue;
                }
                if !matches!(
                    task.status.as_str(),
                    "执行中" | "等待中" | "正在停止" | "已中断，待继续"
                ) {
                    continue;
                }
                match task.kind {
                    crate::models::TaskKind::ChannelRelay => {
                        for (field, tag) in [("sources", "监听源"), ("targets", "发布群")] {
                            if let Some(arr) = task.config.get(field).and_then(|v| v.as_array()) {
                                for item in arr {
                                    let aid = item
                                        .get("account_id")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    let gid =
                                        item.get("group_id").and_then(|v| v.as_i64()).unwrap_or(0);
                                    push_reason(aid, gid, format!("实时搬运「{}」{tag}", task.name));
                                }
                            }
                        }
                    }
                    crate::models::TaskKind::AutoReply => {
                        if let Some(arr) =
                            task.config.get("group_targets").and_then(|v| v.as_array())
                        {
                            for item in arr {
                                let aid = item
                                    .get("account_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let gid =
                                    item.get("group_id").and_then(|v| v.as_i64()).unwrap_or(0);
                                push_reason(aid, gid, format!("自动回复「{}」群答疑", task.name));
                            }
                        }
                    }
                    crate::models::TaskKind::DirectWatch
                    | crate::models::TaskKind::DirectKeyword => {
                        let reader_aid = task
                            .config
                            .get("reader_account_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if !reader_aid.trim().is_empty() {
                            let primary_gid = task
                                .config
                                .get("group_id")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            push_reason(
                                reader_aid,
                                primary_gid,
                                format!("群监听「{}」采集源", task.name),
                            );
                            if let Some(arr) =
                                task.config.get("extra_groups").and_then(|v| v.as_array())
                            {
                                for pair in arr {
                                    if let Some(gid) = pair
                                        .as_array()
                                        .and_then(|a| a.first())
                                        .and_then(|v| v.as_i64())
                                    {
                                        push_reason(
                                            reader_aid,
                                            gid,
                                            format!("群监听「{}」采集源", task.name),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    crate::models::TaskKind::Broadcast => {
                        if let Some(arr) = task.config.get("targets").and_then(|v| v.as_array()) {
                            for item in arr {
                                let aid = item
                                    .get("account_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let gid =
                                    item.get("group_id").and_then(|v| v.as_i64()).unwrap_or(0);
                                push_reason(aid, gid, format!("运行中群发「{}」", task.name));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Ok(jobs) = self.list_scheduled_jobs() {
            for j in jobs.into_iter().filter(|j| j.enabled && j.job_type == "broadcast") {
                if let Some(arr) = j.payload.get("targets").and_then(|v| v.as_array()) {
                    for item in arr {
                        let aid = item
                            .get("account_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let gid = item.get("group_id").and_then(|v| v.as_i64()).unwrap_or(0);
                        push_reason(aid, gid, format!("定时群发「{}」", j.name));
                    }
                }
            }
        }

        map
    }

    pub fn merge_role_digest_drafts(
        &self,
        incoming: Vec<crate::models::RoleDigestDraft>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::role_digest_drafts_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_role_digest_drafts()?;
        let mut added = 0usize;
        for d in incoming {
            if d.id.trim().is_empty() || d.role_id.trim().is_empty() {
                continue;
            }
            if !list.iter().any(|x| x.id == d.id) {
                list.push(d);
                added += 1;
            }
        }
        if added > 0 {
            list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            if list.len() > Self::MAX_ROLE_DIGEST_DRAFTS {
                list.truncate(Self::MAX_ROLE_DIGEST_DRAFTS);
            }
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化日报草稿失败: {e}")))?;
            self.set_meta_value("role_digest_drafts_json", &raw)?;
        }
        Ok(added)
    }

    pub fn merge_account_roles(
        &self,
        incoming: Vec<crate::models::AccountRoleProfile>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::account_roles_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_account_roles()?;
        let mut applied = 0usize;
        for role in incoming {
            if role.id.trim().is_empty() || role.name.trim().is_empty() {
                continue;
            }
            if let Some(pos) = list.iter().position(|r| r.id == role.id) {
                list[pos] = role;
                applied += 1;
            } else if list.len() < Self::MAX_ACCOUNT_ROLES {
                list.push(role);
                applied += 1;
            }
        }
        if applied > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化账号角色配置失败: {e}")))?;
            self.set_meta_value("account_roles_json", &raw)?;
        }
        Ok(applied)
    }

    pub fn update_account_roles_batch<F>(&self, mutator: F) -> AppResult<usize>
    where
        F: FnOnce(&mut Vec<crate::models::AccountRoleProfile>) -> usize,
    {
        let _guard = Self::account_roles_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_account_roles()?;
        let changed = mutator(&mut list);
        if changed == 0 {
            return Ok(0);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化账号角色配置失败: {e}")))?;
        self.set_meta_value("account_roles_json", &raw)?;
        Ok(changed)
    }

    const MAX_BOT_CHAT_MESSAGES_TOTAL: usize = 4000;
    const MAX_BOT_CHAT_MESSAGES_PER_THREAD: usize = 120;
    const MAX_LEAD_TIMELINE_LEADS: usize = 5000;
    const MAX_LEAD_TIMELINE_PER_LEAD: usize = 40;

    fn load_bot_chat_messages_unlocked(&self) -> Vec<crate::models::BotChatMessageRecord> {
        self.get_meta_value("bot_chat_messages_json")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// 追加一条持久化的托管 Bot 双向对话消息（跨重启留存，按会话与全局双层上限滚动裁剪）。
    pub fn append_bot_chat_message(
        &self,
        mut msg: crate::models::BotChatMessageRecord,
    ) -> AppResult<crate::models::BotChatMessageRecord> {
        if msg.bot_id.trim().is_empty() || msg.chat_id == 0 {
            return Err(AppError::bad_request("Bot 对话消息缺少 bot_id 或 chat_id"));
        }
        if msg.id.trim().is_empty() {
            msg.id = format!("bcm_{}", uuid::Uuid::new_v4().simple());
        }
        if msg.created_at.trim().is_empty() {
            msg.created_at = now_str();
        }
        msg.text = msg.text.chars().take(2000).collect();
        msg.chat_title = msg.chat_title.chars().take(120).collect();
        msg.sender_name = msg.sender_name.chars().take(120).collect();
        msg.username = msg.username.trim().trim_start_matches('@').chars().take(64).collect();
        if msg.direction == "out" {
            msg.read = true;
        }

        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_bot_chat_messages_unlocked();
        // 当人工坐席/手机端客服群/商业号主回复客户时，自动将同一会话此前的未读入站消息清零为已读
        if msg.direction == "out" && msg.kind == "agent_reply" {
            for m in &mut list {
                if m.bot_id == msg.bot_id && m.chat_id == msg.chat_id && m.direction == "in" && !m.read {
                    m.read = true;
                }
            }
        }
        list.push(msg.clone());

        // 单会话上限裁剪（保留最新 120 条）
        let mut thread_count = 0usize;
        for m in &list {
            if m.bot_id == msg.bot_id && m.chat_id == msg.chat_id {
                thread_count += 1;
            }
        }
        if thread_count > Self::MAX_BOT_CHAT_MESSAGES_PER_THREAD {
            let mut to_drop = thread_count - Self::MAX_BOT_CHAT_MESSAGES_PER_THREAD;
            list.retain(|m| {
                if to_drop > 0 && m.bot_id == msg.bot_id && m.chat_id == msg.chat_id {
                    to_drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
        if list.len() > Self::MAX_BOT_CHAT_MESSAGES_TOTAL {
            let drop_n = list.len() - Self::MAX_BOT_CHAT_MESSAGES_TOTAL;
            list.drain(0..drop_n);
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化 Bot 对话消息失败: {e}")))?;
        self.set_meta_value("bot_chat_messages_json", &raw)?;
        Ok(msg)
    }

    pub fn list_all_bot_chat_messages(&self) -> AppResult<Vec<crate::models::BotChatMessageRecord>> {
        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(self.load_bot_chat_messages_unlocked())
    }

    /// 统计给定授权 Bot ID 集合当前共有多少条未读客户入站消息（供驾驶舱与侧边栏全局角标使用）。
    pub fn count_bot_chat_unread_for_bots(&self, allowed_bot_ids: &HashSet<&str>) -> usize {
        if allowed_bot_ids.is_empty() {
            return 0;
        }
        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.load_bot_chat_messages_unlocked()
            .into_iter()
            .filter(|m| {
                m.direction == "in"
                    && !m.read
                    && allowed_bot_ids.contains(m.bot_id.as_str())
            })
            .count()
    }

    pub fn list_bot_chat_messages(
        &self,
        bot_id: &str,
        chat_id: i64,
        limit: usize,
    ) -> AppResult<Vec<crate::models::BotChatMessageRecord>> {
        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cap = limit.clamp(1, Self::MAX_BOT_CHAT_MESSAGES_PER_THREAD);
        let mut filtered: Vec<_> = self
            .load_bot_chat_messages_unlocked()
            .into_iter()
            .filter(|m| m.bot_id == bot_id && m.chat_id == chat_id)
            .collect();
        if filtered.len() > cap {
            let drop_n = filtered.len() - cap;
            filtered.drain(0..drop_n);
        }
        Ok(filtered)
    }

    /// 将指定 Bot 某会话的全部未读入站消息标为已读。
    pub fn mark_bot_chat_read(&self, bot_id: &str, chat_id: i64) -> AppResult<usize> {
        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_bot_chat_messages_unlocked();
        let mut marked = 0usize;
        for m in &mut list {
            if m.bot_id == bot_id && m.chat_id == chat_id && m.direction == "in" && !m.read {
                m.read = true;
                marked += 1;
            }
        }
        if marked > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 已读状态失败: {e}")))?;
            self.set_meta_value("bot_chat_messages_json", &raw)?;
        }
        Ok(marked)
    }

    /// 批量将给定授权 Bot ID 集合下的全部未读入站客服消息一键标为已读，返回 `(已标记消息数, 涉及会话数)`。
    pub fn mark_all_bot_chat_read_for_bots(
        &self,
        allowed_bot_ids: &HashSet<&str>,
    ) -> AppResult<(usize, usize)> {
        if allowed_bot_ids.is_empty() {
            return Ok((0, 0));
        }
        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_bot_chat_messages_unlocked();
        let mut marked = 0usize;
        let mut threads: HashSet<(String, i64)> = HashSet::new();
        for m in &mut list {
            if m.direction == "in" && !m.read && allowed_bot_ids.contains(m.bot_id.as_str()) {
                m.read = true;
                marked += 1;
                threads.insert((m.bot_id.clone(), m.chat_id));
            }
        }
        if marked > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 批量已读状态失败: {e}")))?;
            self.set_meta_value("bot_chat_messages_json", &raw)?;
        }
        Ok((marked, threads.len()))
    }

    /// 普通群升级超级群后，将持久化 Bot 客服聊天记录的 `chat_id` 原子改绑为新超级群 ID，防止客服会话分裂成两条记录。
    pub fn migrate_bot_chat_messages_chat_id(
        &self,
        bot_id: &str,
        old_chat_id: i64,
        new_chat_id: i64,
    ) -> AppResult<usize> {
        if old_chat_id == 0 || new_chat_id == 0 || old_chat_id == new_chat_id {
            return Ok(0);
        }
        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_bot_chat_messages_unlocked();
        let mut updated = 0usize;
        for m in &mut list {
            if m.bot_id == bot_id && m.chat_id == old_chat_id {
                m.chat_id = new_chat_id;
                updated += 1;
            }
        }
        if updated > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 聊天迁移结果失败: {e}")))?;
            self.set_meta_value("bot_chat_messages_json", &raw)?;
        }
        Ok(updated)
    }

    pub fn delete_bot_chat_messages_for_bot(&self, bot_id: &str) -> AppResult<usize> {
        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_bot_chat_messages_unlocked();
        let before = list.len();
        list.retain(|m| m.bot_id != bot_id);
        let removed = before.saturating_sub(list.len());
        if removed > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 消息清理结果失败: {e}")))?;
            self.set_meta_value("bot_chat_messages_json", &raw)?;
        }
        Ok(removed)
    }

    /// 删除指定 Bot 下某个单聊/群会话（`chat_id`）的全部持久化客服对话消息记录。
    pub fn delete_bot_chat_thread(&self, bot_id: &str, chat_id: i64) -> AppResult<usize> {
        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_bot_chat_messages_unlocked();
        let before = list.len();
        list.retain(|m| !(m.bot_id == bot_id && m.chat_id == chat_id));
        let removed = before.saturating_sub(list.len());
        if removed > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 会话删除结果失败: {e}")))?;
            self.set_meta_value("bot_chat_messages_json", &raw)?;
        }
        Ok(removed)
    }

    pub fn merge_bot_chat_messages(
        &self,
        incoming: Vec<crate::models::BotChatMessageRecord>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::bot_chat_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_bot_chat_messages_unlocked();
        let mut seen: HashSet<String> = list.iter().map(|m| m.id.clone()).collect();
        let mut added = 0usize;
        for m in incoming {
            if m.id.trim().is_empty() || m.bot_id.trim().is_empty() || m.chat_id == 0 {
                continue;
            }
            if seen.insert(m.id.clone()) {
                list.push(m);
                added += 1;
            }
        }
        if added > 0 {
            list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            if list.len() > Self::MAX_BOT_CHAT_MESSAGES_TOTAL {
                let drop_n = list.len() - Self::MAX_BOT_CHAT_MESSAGES_TOTAL;
                list.drain(0..drop_n);
            }
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化 Bot 合并消息失败: {e}")))?;
            self.set_meta_value("bot_chat_messages_json", &raw)?;
        }
        Ok(added)
    }

    fn load_lead_timeline_map_unlocked(&self) -> HashMap<i64, Vec<crate::models::LeadTimelineEvent>> {
        self.get_meta_value("lead_timeline_json")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// 追加一条 CRM 线索全周期跟进时间线事件（自动去噪、单线索保留最近 40 条）。
    pub fn append_lead_timeline_event(
        &self,
        user_id: i64,
        event_type: &str,
        title: &str,
        detail: &str,
        actor: &str,
    ) -> AppResult<crate::models::LeadTimelineEvent> {
        if user_id == 0 {
            return Err(AppError::bad_request("无效的线索 user_id"));
        }
        let ev = crate::models::LeadTimelineEvent {
            id: format!("lt_{}", uuid::Uuid::new_v4().simple()),
            user_id,
            event_type: event_type.trim().chars().take(32).collect(),
            title: title.trim().chars().take(120).collect(),
            detail: detail.trim().chars().take(360).collect(),
            actor: actor.trim().chars().take(80).collect(),
            created_at: now_str(),
        };
        let _guard = Self::lead_timeline_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_lead_timeline_map_unlocked();
        let bucket = map.entry(user_id).or_default();
        bucket.push(ev.clone());
        if bucket.len() > Self::MAX_LEAD_TIMELINE_PER_LEAD {
            let drop_n = bucket.len() - Self::MAX_LEAD_TIMELINE_PER_LEAD;
            bucket.drain(0..drop_n);
        }
        if map.len() > Self::MAX_LEAD_TIMELINE_LEADS {
            // 按最旧事件淘汰最不活跃线索的时间线桶，保持总容量可控
            if let Some((&oldest_uid, _)) = map.iter().min_by(|a, b| {
                let ta = a.1.last().map(|x| x.created_at.as_str()).unwrap_or("");
                let tb = b.1.last().map(|x| x.created_at.as_str()).unwrap_or("");
                ta.cmp(tb)
            }) {
                if oldest_uid != user_id {
                    map.remove(&oldest_uid);
                }
            }
        }
        let raw = serde_json::to_string(&map)
            .map_err(|e| AppError::internal(format!("序列化 CRM 时间线失败: {e}")))?;
        self.set_meta_value("lead_timeline_json", &raw)?;
        Ok(ev)
    }

    /// 读取指定线索的完整时间线（按时间倒序，最新事件在最前）。
    pub fn list_lead_timeline(&self, user_id: i64) -> AppResult<Vec<crate::models::LeadTimelineEvent>> {
        let _guard = Self::lead_timeline_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut items = self
            .load_lead_timeline_map_unlocked()
            .remove(&user_id)
            .unwrap_or_default();
        items.reverse();
        Ok(items)
    }

    /// 返回每条线索的累计时间线事件条数映射（用于列表页 O(1) 计算意向评分）。
    pub fn lead_timeline_counts(&self) -> HashMap<i64, usize> {
        let _guard = Self::lead_timeline_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.load_lead_timeline_map_unlocked()
            .into_iter()
            .map(|(uid, evs)| (uid, evs.len()))
            .collect()
    }

    pub fn delete_lead_timelines(&self, user_ids: &[i64]) -> AppResult<usize> {
        if user_ids.is_empty() {
            return Ok(0);
        }
        let _guard = Self::lead_timeline_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_lead_timeline_map_unlocked();
        let mut removed = 0usize;
        for uid in user_ids {
            if map.remove(uid).is_some() {
                removed += 1;
            }
        }
        if removed > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化 CRM 时间线清理结果失败: {e}")))?;
            self.set_meta_value("lead_timeline_json", &raw)?;
        }
        Ok(removed)
    }

    pub fn clear_lead_timelines(&self) -> AppResult<()> {
        let _guard = Self::lead_timeline_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.set_meta_value("lead_timeline_json", "{}")?;
        Ok(())
    }

    pub fn merge_lead_timeline_map(
        &self,
        incoming: HashMap<i64, Vec<crate::models::LeadTimelineEvent>>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::lead_timeline_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = self.load_lead_timeline_map_unlocked();
        let mut added = 0usize;
        for (uid, events) in incoming {
            if uid == 0 {
                continue;
            }
            let bucket = map.entry(uid).or_default();
            for ev in events {
                if ev.id.trim().is_empty() || bucket.iter().any(|x| x.id == ev.id) {
                    continue;
                }
                bucket.push(ev);
                added += 1;
            }
            if bucket.len() > Self::MAX_LEAD_TIMELINE_PER_LEAD {
                bucket.sort_by(|a, b| a.created_at.cmp(&b.created_at));
                let drop_n = bucket.len() - Self::MAX_LEAD_TIMELINE_PER_LEAD;
                bucket.drain(0..drop_n);
            }
        }
        if added > 0 {
            let raw = serde_json::to_string(&map)
                .map_err(|e| AppError::internal(format!("序列化 CRM 时间线合并结果失败: {e}")))?;
            self.set_meta_value("lead_timeline_json", &raw)?;
        }
        Ok(added)
    }

    const MAX_AUTO_REPLY_UNMATCHED: usize = 100;

    fn load_auto_reply_unmatched_unlocked(&self) -> Vec<crate::models::AutoReplyUnmatchedEntry> {
        self.get_meta_value("auto_reply_unmatched_json")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// 记录一条未命中任何自动回复规则的真实客户提问（自动去噪归并，保留高频 Top 100）。
    pub fn record_auto_reply_unmatched(
        &self,
        text: &str,
        scene: &str,
        sender: &str,
        account_id: &str,
        account_label: &str,
    ) -> AppResult<bool> {
        let Some(norm_key) = crate::models::normalize_unmatched_query_key(text) else {
            return Ok(false);
        };
        let now = now_str();
        let sample: String = text.trim().chars().take(240).collect();
        let _guard = Self::auto_reply_unmatched_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_auto_reply_unmatched_unlocked();
        if let Some(pos) = list.iter().position(|x| x.norm_key == norm_key) {
            list[pos].hit_count = list[pos].hit_count.saturating_add(1);
            list[pos].sample_text = sample;
            list[pos].scene = scene.trim().chars().take(16).collect();
            list[pos].last_sender = sender.trim().chars().take(80).collect();
            list[pos].last_account_id = account_id.trim().chars().take(64).collect();
            list[pos].last_account_label = account_label.trim().chars().take(80).collect();
            list[pos].last_seen_at = now;
        } else {
            if list.len() >= Self::MAX_AUTO_REPLY_UNMATCHED {
                // 淘汰频次最低且最久未出现的条目
                if let Some((drop_idx, _)) = list.iter().enumerate().min_by(|a, b| {
                    a.1.hit_count
                        .cmp(&b.1.hit_count)
                        .then_with(|| a.1.last_seen_at.cmp(&b.1.last_seen_at))
                }) {
                    list.remove(drop_idx);
                }
            }
            list.push(crate::models::AutoReplyUnmatchedEntry {
                norm_key,
                sample_text: sample,
                hit_count: 1,
                scene: scene.trim().chars().take(16).collect(),
                last_sender: sender.trim().chars().take(80).collect(),
                last_account_id: account_id.trim().chars().take(64).collect(),
                last_account_label: account_label.trim().chars().take(80).collect(),
                first_seen_at: now.clone(),
                last_seen_at: now,
            });
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化未命中盲区问题失败: {e}")))?;
        self.set_meta_value("auto_reply_unmatched_json", &raw)?;
        Ok(true)
    }

    pub fn list_auto_reply_unmatched(&self) -> AppResult<Vec<crate::models::AutoReplyUnmatchedEntry>> {
        let _guard = Self::auto_reply_unmatched_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_auto_reply_unmatched_unlocked();
        list.sort_by(|a, b| {
            b.hit_count
                .cmp(&a.hit_count)
                .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
        });
        Ok(list)
    }

    /// 移除单条或清空指定集合的未命中盲区问题（`norm_key == None` 且 `allowed_acc_ids == None` 时全库清空）。
    pub fn remove_auto_reply_unmatched(
        &self,
        norm_key: Option<&str>,
        allowed_acc_ids: Option<&HashSet<String>>,
    ) -> AppResult<usize> {
        let _guard = Self::auto_reply_unmatched_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_auto_reply_unmatched_unlocked();
        let before = list.len();
        list.retain(|item| {
            let in_scope = match allowed_acc_ids {
                None => true,
                Some(set) => !item.last_account_id.is_empty() && set.contains(&item.last_account_id),
            };
            if !in_scope {
                return true;
            }
            match norm_key {
                Some(want) => item.norm_key != want,
                None => false,
            }
        });
        let removed = before.saturating_sub(list.len());
        if removed > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化盲区问题清理结果失败: {e}")))?;
            self.set_meta_value("auto_reply_unmatched_json", &raw)?;
        }
        Ok(removed)
    }

    pub fn merge_auto_reply_unmatched(
        &self,
        incoming: Vec<crate::models::AutoReplyUnmatchedEntry>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::auto_reply_unmatched_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_auto_reply_unmatched_unlocked();
        let mut applied = 0usize;
        for item in incoming {
            if item.norm_key.trim().is_empty() {
                continue;
            }
            if let Some(existing) = list.iter_mut().find(|x| x.norm_key == item.norm_key) {
                existing.hit_count = existing.hit_count.max(item.hit_count);
                if item.last_seen_at > existing.last_seen_at {
                    existing.last_seen_at = item.last_seen_at;
                    existing.sample_text = item.sample_text;
                }
                applied += 1;
            } else if list.len() < Self::MAX_AUTO_REPLY_UNMATCHED {
                list.push(item);
                applied += 1;
            }
        }
        if applied > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化未命中盲区问题合并失败: {e}")))?;
            self.set_meta_value("auto_reply_unmatched_json", &raw)?;
        }
        Ok(applied)
    }

    const MAX_RELAY_SOURCE_HEALTH_ENTRIES: usize = 200;

    fn load_relay_source_health_unlocked(&self) -> Vec<crate::models::RelaySourceHealthRecord> {
        self.get_meta_value("relay_source_health_json")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// 记录一次频道搬运监听源轮询结果（`error == None` 表示连接/拉取正常并累加产出计数；`error == Some(...)` 累加连续报错计数）。
    pub fn record_relay_source_poll(
        &self,
        src: &crate::models::BroadcastTarget,
        account_id: &str,
        account_label: &str,
        relayed_delta: u64,
        skipped_delta: u64,
        error: Option<&str>,
    ) -> AppResult<()> {
        if src.group_id == 0 {
            return Ok(());
        }
        let norm_tid = src.topic_id.filter(|&t| t > 0);
        let skey = crate::models::relay_source_health_key(src.group_id, norm_tid);
        let now = now_str();
        let clean_title: String = src.group_title.trim().chars().take(120).collect();
        let clean_aid: String = account_id.trim().chars().take(64).collect();
        let clean_albl: String = account_label.trim().chars().take(80).collect();
        let clean_err: Option<String> = error
            .map(|e| e.trim().chars().take(240).collect::<String>())
            .filter(|e| !e.is_empty());

        let _guard = Self::relay_source_health_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_relay_source_health_unlocked();
        if let Some(rec) = list.iter_mut().find(|x| x.source_key == skey) {
            if !clean_title.is_empty() {
                rec.group_title = clean_title;
            }
            if !clean_aid.is_empty() {
                rec.account_id = clean_aid;
            }
            if !clean_albl.is_empty() {
                rec.account_label = clean_albl;
            }
            rec.last_checked_at = now.clone();
            if let Some(err_msg) = clean_err {
                rec.consecutive_errors = rec.consecutive_errors.saturating_add(1);
                rec.last_error = err_msg;
            } else {
                rec.consecutive_errors = 0;
                rec.last_error.clear();
                rec.relayed_count = rec.relayed_count.saturating_add(relayed_delta);
                rec.skipped_count = rec.skipped_count.saturating_add(skipped_delta);
                if relayed_delta > 0 {
                    rec.last_post_at = now;
                }
            }
        } else {
            if list.len() >= Self::MAX_RELAY_SOURCE_HEALTH_ENTRIES {
                if let Some((drop_idx, _)) = list
                    .iter()
                    .enumerate()
                    .min_by(|a, b| a.1.last_checked_at.cmp(&b.1.last_checked_at))
                {
                    list.remove(drop_idx);
                }
            }
            list.push(crate::models::RelaySourceHealthRecord {
                source_key: skey,
                group_id: src.group_id,
                topic_id: norm_tid,
                group_title: clean_title,
                account_id: clean_aid,
                account_label: clean_albl,
                relayed_count: if clean_err.is_none() { relayed_delta } else { 0 },
                skipped_count: if clean_err.is_none() { skipped_delta } else { 0 },
                consecutive_errors: if clean_err.is_some() { 1 } else { 0 },
                last_post_at: if clean_err.is_none() && relayed_delta > 0 {
                    now.clone()
                } else {
                    String::new()
                },
                last_checked_at: now,
                last_error: clean_err.unwrap_or_default(),
            });
        }
        let raw = serde_json::to_string(&list)
            .map_err(|e| AppError::internal(format!("序列化频道搬运源健康度失败: {e}")))?;
        self.set_meta_value("relay_source_health_json", &raw)?;
        Ok(())
    }

    pub fn list_relay_source_health(
        &self,
    ) -> AppResult<Vec<crate::models::RelaySourceHealthRecord>> {
        let _guard = Self::relay_source_health_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_relay_source_health_unlocked();
        list.sort_by(|a, b| {
            b.consecutive_errors
                .cmp(&a.consecutive_errors)
                .then_with(|| b.relayed_count.cmp(&a.relayed_count))
                .then_with(|| b.last_checked_at.cmp(&a.last_checked_at))
        });
        Ok(list)
    }

    pub fn remove_relay_source_health(
        &self,
        source_key: Option<&str>,
        allowed_acc_ids: Option<&HashSet<String>>,
    ) -> AppResult<usize> {
        let _guard = Self::relay_source_health_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_relay_source_health_unlocked();
        let before = list.len();
        list.retain(|item| {
            let in_scope = match allowed_acc_ids {
                None => true,
                Some(set) => !item.account_id.is_empty() && set.contains(&item.account_id),
            };
            if !in_scope {
                return true;
            }
            match source_key {
                Some(want) => item.source_key != want,
                None => false,
            }
        });
        let removed = before.saturating_sub(list.len());
        if removed > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化频道搬运源健康度清理结果失败: {e}")))?;
            self.set_meta_value("relay_source_health_json", &raw)?;
        }
        Ok(removed)
    }

    pub fn merge_relay_source_health(
        &self,
        incoming: Vec<crate::models::RelaySourceHealthRecord>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::relay_source_health_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.load_relay_source_health_unlocked();
        let mut applied = 0usize;
        for item in incoming {
            if item.source_key.trim().is_empty() {
                continue;
            }
            if let Some(existing) = list.iter_mut().find(|x| x.source_key == item.source_key) {
                existing.relayed_count = existing.relayed_count.max(item.relayed_count);
                existing.skipped_count = existing.skipped_count.max(item.skipped_count);
                if item.last_post_at > existing.last_post_at {
                    existing.last_post_at = item.last_post_at;
                }
                if item.last_checked_at > existing.last_checked_at {
                    existing.last_checked_at = item.last_checked_at;
                    existing.consecutive_errors = item.consecutive_errors;
                    existing.last_error = item.last_error;
                }
                applied += 1;
            } else if list.len() < Self::MAX_RELAY_SOURCE_HEALTH_ENTRIES {
                list.push(item);
                applied += 1;
            }
        }
        if applied > 0 {
            let raw = serde_json::to_string(&list)
                .map_err(|e| AppError::internal(format!("序列化频道搬运源健康度合并失败: {e}")))?;
            self.set_meta_value("relay_source_health_json", &raw)?;
        }
        Ok(applied)
    }

    /// 轮询负载均衡选人（Round-Robin / Least-Loaded）：从已启用的团队客服/运营成员中挑出当前在手活跃会话最少的坐席用户名。
    /// 若无活跃子账号则返回 `fallback_admin`（或 `None`）。
    pub fn pick_least_loaded_agent(
        &self,
        candidate_usernames: Option<&[String]>,
        fallback_admin: Option<&str>,
    ) -> Option<String> {
        let raw_agents: Vec<String> = if let Some(explicit) = candidate_usernames {
            explicit
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            let users = self.list_panel_users().unwrap_or_default();
            let mut active: Vec<String> = users
                .iter()
                .filter(|u| u.enabled && matches!(u.role.as_str(), "support" | "operator"))
                .map(|u| u.username.clone())
                .collect();
            if active.is_empty() {
                active = users
                    .into_iter()
                    .filter(|u| u.enabled)
                    .map(|u| u.username)
                    .collect();
            }
            if active.is_empty() {
                if let Some(adm) = fallback_admin.map(str::trim).filter(|s| !s.is_empty()) {
                    active.push(adm.to_string());
                }
            }
            active
        };
        // 与 panel_users 登录查重保持一致：按 ASCII 小写去重并累计负载，避免 "Alice" 与 "alice" 负载失准
        let mut seen_lower = HashSet::new();
        let mut agents: Vec<String> = Vec::with_capacity(raw_agents.len());
        for name in raw_agents {
            let lower = name.to_ascii_lowercase();
            if seen_lower.insert(lower) {
                agents.push(name);
            }
        }
        if agents.is_empty() {
            return None;
        }
        let notes = self.list_dialog_notes(None).unwrap_or_default();
        let mut load: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for n in notes {
            let who = n.assignee.trim();
            if !who.is_empty() && n.status != "resolved" {
                *load.entry(who.to_ascii_lowercase()).or_insert(0) += 1;
            }
        }
        agents.into_iter().min_by_key(|name| {
            let lower = name.to_ascii_lowercase();
            (load.get(&lower).copied().unwrap_or(0), lower, name.clone())
        })
    }

    // ---------- Panel Sub-Users (RBAC) ----------

    pub fn list_panel_users(&self) -> AppResult<Vec<PanelUser>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_panel_users(),
            DbBackend::Mysql(m) => m.list_panel_users(),
        }
    }

    pub fn get_panel_user(&self, id: &str) -> AppResult<Option<PanelUser>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_panel_user(id),
            DbBackend::Mysql(m) => m.get_panel_user(id),
        }
    }

    pub fn get_panel_user_by_username(&self, username: &str) -> AppResult<Option<PanelUser>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_panel_user_by_username(username),
            DbBackend::Mysql(m) => m.get_panel_user_by_username(username),
        }
    }

    pub fn upsert_panel_user(&self, user: &PanelUser) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_panel_user(user),
            DbBackend::Mysql(m) => m.upsert_panel_user(user),
        }
    }

    pub fn insert_panel_user(&self, user: &PanelUser) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.insert_panel_user(user),
            DbBackend::Mysql(m) => m.insert_panel_user(user),
        }
    }

    pub fn update_panel_user_atomic(
        &self,
        id: &str,
        patch: &PanelUserPatch,
    ) -> AppResult<Option<PanelUser>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_panel_user_atomic(id, patch),
            DbBackend::Mysql(m) => m.update_panel_user_atomic(id, patch),
        }
    }

    pub fn change_panel_user_password_atomic(
        &self,
        id: &str,
        new_password_hash: &str,
        updated_at: &str,
        bump_token_version: bool,
    ) -> AppResult<Option<PanelUser>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.change_panel_user_password_atomic(
                id,
                new_password_hash,
                updated_at,
                bump_token_version,
            ),
            DbBackend::Mysql(m) => m.change_panel_user_password_atomic(
                id,
                new_password_hash,
                updated_at,
                bump_token_version,
            ),
        }
    }

    pub fn delete_panel_user(&self, id: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_panel_user(id),
            DbBackend::Mysql(m) => m.delete_panel_user(id),
        }
    }

    // ---------- Auto-Reply Rules ----------

    pub fn list_auto_reply_rules(&self) -> AppResult<Vec<AutoReplyRule>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_auto_reply_rules(),
            DbBackend::Mysql(m) => m.list_auto_reply_rules(),
        }
    }

    pub fn upsert_auto_reply_rule(&self, rule: &AutoReplyRule) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_auto_reply_rule(rule),
            DbBackend::Mysql(m) => m.upsert_auto_reply_rule(rule),
        }
    }

    pub fn toggle_auto_reply_rule(&self, id: &str, enabled: bool) -> AppResult<Option<AutoReplyRule>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.toggle_auto_reply_rule(id, enabled),
            DbBackend::Mysql(m) => m.toggle_auto_reply_rule(id, enabled),
        }
    }

    pub fn delete_auto_reply_rule(&self, id: &str) -> AppResult<bool> {
        let deleted = match &self.backend {
            DbBackend::Sqlite(s) => s.delete_auto_reply_rule(id)?,
            DbBackend::Mysql(m) => m.delete_auto_reply_rule(id)?,
        };
        if deleted {
            let _ = crate::tasks::workers::reset_auto_reply_rule_stats(self, Some(id));
        }
        Ok(deleted)
    }

    // ---------- Persistent Auto-Reply Cooldowns ----------

    pub fn get_auto_reply_cooldown(
        &self,
        account_id: &str,
        user_id: i64,
        rule_id: &str,
    ) -> AppResult<Option<i64>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_auto_reply_cooldown(account_id, user_id, rule_id),
            DbBackend::Mysql(m) => m.get_auto_reply_cooldown(account_id, user_id, rule_id),
        }
    }

    pub fn set_auto_reply_cooldown(
        &self,
        account_id: &str,
        user_id: i64,
        rule_id: &str,
        ts: i64,
    ) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.set_auto_reply_cooldown(account_id, user_id, rule_id, ts),
            DbBackend::Mysql(m) => m.set_auto_reply_cooldown(account_id, user_id, rule_id, ts),
        }
    }

    /// 校验单条持久化自动回复冷却记录是否有效：
    /// 允许正数私聊 `user_id` 与负数群聊 `group_id`（群聊自动答疑使用负向 `group_id` 与私聊隔离），仅拒绝 `0`、空键或非法时间戳。
    pub(crate) fn is_valid_auto_reply_cooldown_entry(
        account_id: &str,
        peer_id: i64,
        rule_id: &str,
        ts: i64,
    ) -> bool {
        !account_id.trim().is_empty()
            && !rule_id.trim().is_empty()
            && peer_id != 0
            && peer_id != i64::MIN
            && ts > 0
    }

    /// 统计活跃账号（排除登录失效/疑似冻结）中单代理出口绑定 >= 4 个账号的过载节点数：
    /// 统一使用 `format_proxy_endpoint_key(proxy_type, addr, port, username)` 与全局代理口径，
    /// 兼容动态住宅代理网关（同 host:port 但按不同 sticky session 用户名区分出口），与首页报表保持 100% 一致。
    pub(crate) fn count_overloaded_proxy_endpoints(
        accounts: &[AccountRecord],
        settings: &AppSettings,
    ) -> usize {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for acc in accounts {
            if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
                continue;
            }
            let ep_opt = match acc.connection.mode {
                ConnectionMode::Proxy
                    if !acc.connection.addr.trim().is_empty() && acc.connection.port > 0 =>
                {
                    Some(crate::models::format_proxy_endpoint_key(
                        acc.connection.proxy_type,
                        &acc.connection.addr,
                        acc.connection.port,
                        &acc.connection.username,
                    ))
                }
                ConnectionMode::Global
                    if settings.proxy_mode == "proxy"
                        && !settings.proxy_host.trim().is_empty()
                        && settings.proxy_port > 0 =>
                {
                    Some(format!(
                        "{} (全局)",
                        crate::models::format_proxy_endpoint_key(
                            settings.proxy_type,
                            &settings.proxy_host,
                            settings.proxy_port,
                            &settings.proxy_user,
                        )
                    ))
                }
                _ => None,
            };
            if let Some(ep) = ep_opt {
                *counts.entry(ep).or_insert(0) += 1;
            }
        }
        counts.values().filter(|&&c| c >= 4).count()
    }

    pub fn prune_old_auto_reply_cooldowns(&self, cutoff_ts: i64) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.prune_old_auto_reply_cooldowns(cutoff_ts),
            DbBackend::Mysql(m) => m.prune_old_auto_reply_cooldowns(cutoff_ts),
        }
    }

    // ---------- Daily Quota Backup Helpers ----------

    #[allow(dead_code)]
    pub fn list_all_daily_quotas(&self) -> AppResult<Vec<DailyQuotaRow>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_all_daily_quotas(),
            DbBackend::Mysql(m) => m.list_all_daily_quotas(),
        }
    }

    pub fn upsert_daily_quota_row(&self, row: &DailyQuotaRow) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_daily_quota_row(row),
            DbBackend::Mysql(m) => m.upsert_daily_quota_row(row),
        }
    }

    // ---------- Persistent Lead Pool & CRM Funnel ----------

    pub fn upsert_leads(&self, entries: &[LeadPoolEntry]) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_leads(entries),
            DbBackend::Mysql(m) => m.upsert_leads(entries),
        }
    }

    pub fn list_leads(
        &self,
        tag: Option<&str>,
        status: Option<&str>,
        q: Option<&str>,
        limit: usize,
    ) -> AppResult<Vec<LeadPoolEntry>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_leads(tag, status, q, limit),
            DbBackend::Mysql(m) => m.list_leads(tag, status, q, limit),
        }
    }

    pub fn update_lead_crm(
        &self,
        user_id: i64,
        status: Option<&str>,
        tag: Option<&str>,
        note: Option<&str>,
    ) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_lead_crm(user_id, status, tag, note),
            DbBackend::Mysql(m) => m.update_lead_crm(user_id, status, tag, note),
        }
    }

    #[cfg(test)]
    pub fn batch_update_leads_crm(
        &self,
        user_ids: &[i64],
        status: Option<&str>,
        tag: Option<&str>,
    ) -> AppResult<usize> {
        self.batch_update_leads_crm_with_note(user_ids, status, tag, None, "append")
    }

    /// 批量更新线索 CRM 状态、分组标签及跟进备注（支持 `note_mode`: `"append"` 追加去重 | `"replace"` 覆盖清空），双引擎一致。
    pub fn batch_update_leads_crm_with_note(
        &self,
        user_ids: &[i64],
        status: Option<&str>,
        tag: Option<&str>,
        note: Option<&str>,
        note_mode: &str,
    ) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => {
                s.batch_update_leads_crm_with_note(user_ids, status, tag, note, note_mode)
            }
            DbBackend::Mysql(m) => {
                m.batch_update_leads_crm_with_note(user_ids, status, tag, note, note_mode)
            }
        }
    }

    /// 合并批量 CRM 备注：`replace` 直接覆盖（允许空串清空）；`append` 用 ` | ` 追加并幂等防重，限长 500 字。
    pub(crate) fn merge_crm_batch_note(existing: &str, incoming: &str, mode: &str) -> String {
        let clean_in: String = incoming.trim().chars().take(500).collect();
        if mode == "replace" {
            return clean_in;
        }
        let ex = existing.trim();
        if ex.is_empty() {
            clean_in
        } else if clean_in.is_empty() || ex.contains(&clean_in) {
            ex.chars().take(500).collect()
        } else {
            format!("{ex} | {clean_in}").chars().take(500).collect()
        }
    }

    pub fn get_lead_by_user_id(&self, user_id: i64) -> AppResult<Option<LeadPoolEntry>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_lead_by_user_id(user_id),
            DbBackend::Mysql(m) => m.get_lead_by_user_id(user_id),
        }
    }

    #[allow(dead_code)]
    pub fn record_lead_contacted(&self, user_id: i64, is_followup: bool) -> AppResult<bool> {
        self.record_lead_contacted_with_variant(user_id, is_followup, None)
    }

    pub fn record_lead_contacted_with_variant(
        &self,
        user_id: i64,
        is_followup: bool,
        variant: Option<&str>,
    ) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.record_lead_contacted_with_variant(user_id, is_followup, variant),
            DbBackend::Mysql(m) => m.record_lead_contacted_with_variant(user_id, is_followup, variant),
        }
    }

    pub fn advance_lead_status_if_present(&self, user_id: i64, next_status: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.advance_lead_status_if_present(user_id, next_status),
            DbBackend::Mysql(m) => m.advance_lead_status_if_present(user_id, next_status),
        }
    }

    pub fn lead_funnel_stats(&self) -> AppResult<LeadFunnelStats> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.lead_funnel_stats(),
            DbBackend::Mysql(m) => m.lead_funnel_stats(),
        }
    }

    pub fn count_leads(&self) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.count_leads(),
            DbBackend::Mysql(m) => m.count_leads(),
        }
    }

    pub fn delete_leads(&self, user_ids: &[i64]) -> AppResult<usize> {
        let deleted = match &self.backend {
            DbBackend::Sqlite(s) => s.delete_leads(user_ids)?,
            DbBackend::Mysql(m) => m.delete_leads(user_ids)?,
        };
        if deleted > 0 && !user_ids.is_empty() {
            let _ = self.delete_lead_timelines(user_ids);
        }
        Ok(deleted)
    }

    pub fn clear_leads(&self) -> AppResult<usize> {
        let deleted = match &self.backend {
            DbBackend::Sqlite(s) => s.clear_leads()?,
            DbBackend::Mysql(m) => m.clear_leads()?,
        };
        let _ = self.clear_lead_timelines();
        Ok(deleted)
    }

    /// 汇总全库 CRM 线索池非空标签分布（清洗 `#` 前缀并按忽略大小写归并，按数量降序排列）。
    pub fn list_lead_tag_counts(&self) -> AppResult<Vec<(String, usize)>> {
        let raw = match &self.backend {
            DbBackend::Sqlite(s) => s.list_lead_tag_counts_raw()?,
            DbBackend::Mysql(m) => m.list_lead_tag_counts_raw()?,
        };
        let mut merged: HashMap<String, (String, usize, usize)> = HashMap::new();
        for (tag, cnt) in raw {
            let clean = tag.trim().trim_start_matches('#').trim();
            if clean.is_empty() || cnt == 0 {
                continue;
            }
            let key = clean.to_ascii_lowercase();
            merged
                .entry(key)
                .and_modify(|(best_label, best_cnt, total)| {
                    *total += cnt;
                    if cnt > *best_cnt {
                        *best_label = clean.to_string();
                        *best_cnt = cnt;
                    }
                })
                .or_insert_with(|| (clean.to_string(), cnt, cnt));
        }
        let mut out: Vec<(String, usize)> = merged
            .into_values()
            .map(|(label, _, total)| (label, total))
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(out)
    }

    pub fn rewrite_lead_tag(&self, from_tag: &str, to_tag: &str) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.rewrite_lead_tag(from_tag, to_tag),
            DbBackend::Mysql(m) => m.rewrite_lead_tag(from_tag, to_tag),
        }
    }

    // ---------- Support Inbox Dialog Claims & Notes ----------

    pub fn list_dialog_notes(&self, account_id: Option<&str>) -> AppResult<Vec<DialogNoteRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_dialog_notes(account_id),
            DbBackend::Mysql(m) => m.list_dialog_notes(account_id),
        }
    }

    pub fn get_dialog_note(
        &self,
        account_id: &str,
        dialog_id: i64,
    ) -> AppResult<Option<DialogNoteRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_dialog_note(account_id, dialog_id),
            DbBackend::Mysql(m) => m.get_dialog_note(account_id, dialog_id),
        }
    }

    pub fn upsert_dialog_note(&self, rec: &DialogNoteRecord) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_dialog_note(rec),
            DbBackend::Mysql(m) => m.upsert_dialog_note(rec),
        }
    }

    pub fn claim_unclaimed_dialog_note(
        &self,
        account_id: &str,
        dialog_id: i64,
        assignee: &str,
        updated_at: &str,
    ) -> AppResult<Option<DialogNoteRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => {
                s.claim_unclaimed_dialog_note(account_id, dialog_id, assignee, updated_at)
            }
            DbBackend::Mysql(m) => {
                m.claim_unclaimed_dialog_note(account_id, dialog_id, assignee, updated_at)
            }
        }
    }

    pub fn delete_dialog_note(&self, account_id: &str, dialog_id: i64) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_dialog_note(account_id, dialog_id),
            DbBackend::Mysql(m) => m.delete_dialog_note(account_id, dialog_id),
        }
    }

    // ---------- Persistent Proxy Asset Pool ----------

    pub fn list_proxy_pool(&self) -> AppResult<Vec<ProxyPoolEntry>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_proxy_pool(),
            DbBackend::Mysql(m) => m.list_proxy_pool(),
        }
    }

    pub fn get_proxy_pool_entry(&self, id: &str) -> AppResult<Option<ProxyPoolEntry>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_proxy_pool_entry(id),
            DbBackend::Mysql(m) => m.get_proxy_pool_entry(id),
        }
    }

    pub fn upsert_proxy_pool_entries(&self, entries: &[ProxyPoolEntry]) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_proxy_pool_entries(entries),
            DbBackend::Mysql(m) => m.upsert_proxy_pool_entries(entries),
        }
    }

    pub fn update_proxy_pool_health(
        &self,
        id: &str,
        status: &str,
        latency_ms: u64,
        last_error: &str,
    ) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_proxy_pool_health(id, status, latency_ms, last_error),
            DbBackend::Mysql(m) => m.update_proxy_pool_health(id, status, latency_ms, last_error),
        }
    }

    pub fn update_proxy_pool_meta(
        &self,
        id: &str,
        name: Option<&str>,
        note: Option<&str>,
        updated_at: &str,
    ) -> AppResult<Option<ProxyPoolEntry>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_proxy_pool_meta(id, name, note, updated_at),
            DbBackend::Mysql(m) => m.update_proxy_pool_meta(id, name, note, updated_at),
        }
    }

    pub fn batch_update_proxy_pool_note(
        &self,
        ids: &[String],
        note: &str,
        updated_at: &str,
    ) -> AppResult<usize> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.batch_update_proxy_pool_note(ids, note, updated_at),
            DbBackend::Mysql(m) => m.batch_update_proxy_pool_note(ids, note, updated_at),
        }
    }

    pub fn delete_proxy_pool_entry(&self, id: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_proxy_pool_entry(id),
            DbBackend::Mysql(m) => m.delete_proxy_pool_entry(id),
        }
    }

    // ---------- AI Knowledge Base (FAQ) ----------

    pub fn list_kb_entries(&self) -> AppResult<Vec<KnowledgeBaseEntry>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_kb_entries(),
            DbBackend::Mysql(m) => m.list_kb_entries(),
        }
    }

    pub fn upsert_kb_entry(&self, entry: &KnowledgeBaseEntry) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_kb_entry(entry),
            DbBackend::Mysql(m) => m.upsert_kb_entry(entry),
        }
    }

    pub fn delete_kb_entry(&self, id: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_kb_entry(id),
            DbBackend::Mysql(m) => m.delete_kb_entry(id),
        }
    }

    // ---------- Open API Keys ----------

    pub fn list_api_keys(&self) -> AppResult<Vec<ApiKeyRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.list_api_keys(),
            DbBackend::Mysql(m) => m.list_api_keys(),
        }
    }

    pub fn upsert_api_key(&self, rec: &ApiKeyRecord) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.upsert_api_key(rec),
            DbBackend::Mysql(m) => m.upsert_api_key(rec),
        }
    }

    pub fn update_api_key_atomic(
        &self,
        id: &str,
        name: Option<&str>,
        role: Option<&str>,
        allowed_tags: Option<&[String]>,
        enabled: Option<bool>,
    ) -> AppResult<Option<ApiKeyRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.update_api_key_atomic(id, name, role, allowed_tags, enabled),
            DbBackend::Mysql(m) => m.update_api_key_atomic(id, name, role, allowed_tags, enabled),
        }
    }

    pub fn get_api_key(&self, id: &str) -> AppResult<Option<ApiKeyRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_api_key(id),
            DbBackend::Mysql(m) => m.get_api_key(id),
        }
    }

    pub fn get_api_key_by_hash(&self, key_hash: &str) -> AppResult<Option<ApiKeyRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.get_api_key_by_hash(key_hash),
            DbBackend::Mysql(m) => m.get_api_key_by_hash(key_hash),
        }
    }

    pub fn rotate_api_key(
        &self,
        id: &str,
        key_prefix: &str,
        key_hash: &str,
    ) -> AppResult<Option<ApiKeyRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.rotate_api_key(id, key_prefix, key_hash),
            DbBackend::Mysql(m) => m.rotate_api_key(id, key_prefix, key_hash),
        }
    }

    pub fn touch_api_key_last_used(&self, id: &str) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.touch_api_key_last_used(id),
            DbBackend::Mysql(m) => m.touch_api_key_last_used(id),
        }
    }

    pub fn toggle_api_key(&self, id: &str, enabled: bool) -> AppResult<Option<ApiKeyRecord>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.toggle_api_key(id, enabled),
            DbBackend::Mysql(m) => m.toggle_api_key(id, enabled),
        }
    }

    pub fn delete_api_key(&self, id: &str) -> AppResult<bool> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.delete_api_key(id),
            DbBackend::Mysql(m) => m.delete_api_key(id),
        }
    }

    /// 扫描全部自动回复规则、定时任务计划及活跃/待恢复任务中仍在引用的 `uploads/` 素材路径集合。
    ///
    /// 用于在自动/手动清理过期上传文件时形成保护白名单，避免挂机超过 30 天后误删长期在用配图或头像；
    /// 任一数据库查询失败时 fail-closed 返回错误，严禁在白名单残缺时误删活跃素材。
    pub fn collect_referenced_upload_paths(&self) -> AppResult<HashSet<PathBuf>> {
        let mut refs = HashSet::new();

        let mut push_path = |raw: &str| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let p = PathBuf::from(trimmed);
            if let Ok(canon) = std::fs::canonicalize(&p) {
                refs.insert(canon);
            }
            refs.insert(p);
        };

        /// 递归遍历 JSON 配置中的常见上传素材字段（`image_path` / `image_paths` / `avatar_path` / `avatar_paths`）。
        fn visit_json_paths(val: &serde_json::Value, out: &mut dyn FnMut(&str)) {
            match val {
                serde_json::Value::Object(map) => {
                    for (k, v) in map {
                        if matches!(
                            k.as_str(),
                            "image_path" | "image_paths" | "file_path" | "avatar_path" | "avatar_paths"
                        ) {
                            match v {
                                serde_json::Value::String(s) => out(s),
                                serde_json::Value::Array(arr) => {
                                    for item in arr {
                                        if let Some(s) = item.as_str() {
                                            out(s);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        } else {
                            visit_json_paths(v, out);
                        }
                    }
                }
                serde_json::Value::Array(arr) => {
                    for item in arr {
                        visit_json_paths(item, out);
                    }
                }
                _ => {}
            }
        }

        // 1. 保护所有私聊自动回复规则配图与附件
        for r in self.list_auto_reply_rules()? {
            if let Some(ref p) = r.image_path {
                push_path(p);
            }
            if let Some(ref p) = r.file_path {
                push_path(p);
            }
        }
        // 2. 保护所有定时任务计划载荷中的配图
        for job in self.list_scheduled_jobs()? {
            visit_json_paths(&job.payload, &mut push_path);
        }
        // 3. 保护所有尚未完全「已完成」的运行中、已停止、因限流/异常中断或可重跑失败项任务的配图/附件/头像
        for t in self.list_tasks(None)? {
            if t.status != "已完成" {
                visit_json_paths(&t.config, &mut push_path);
            }
        }

        Ok(refs)
    }

    // ---------- Task Logs ----------

    pub fn append_log(&self, phone: &str, op: &str, state: &str, note: &str) -> AppResult<LogEntry> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.append_log(phone, op, state, note),
            DbBackend::Mysql(m) => m.append_log(phone, op, state, note),
        }
    }

    pub fn append_log_with_operator(
        &self,
        phone: &str,
        op: &str,
        state: &str,
        note: &str,
        operator: &str,
    ) -> AppResult<LogEntry> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.append_log_with_operator(phone, op, state, note, operator),
            DbBackend::Mysql(m) => m.append_log_with_operator(phone, op, state, note, operator),
        }
    }

    pub fn read_logs(&self, limit: usize) -> AppResult<Vec<LogEntry>> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.read_logs(limit),
            DbBackend::Mysql(m) => m.read_logs(limit),
        }
    }

    pub fn clear_logs(&self) -> AppResult<()> {
        match &self.backend {
            DbBackend::Sqlite(s) => s.clear_logs(),
            DbBackend::Mysql(m) => m.clear_logs(),
        }
    }

    /// 仅计算按日趋势与账号操作统计（兼容单测调用；生产首页已使用 [`Self::compute_dashboard_analytics`]）。
    #[allow(dead_code)]
    pub fn compute_log_stats(
        &self,
        days: usize,
    ) -> AppResult<(Vec<DailyStatPoint>, Vec<AccountStatRow>)> {
        let logs = self.read_logs(10000)?;
        let n = days.clamp(1, 30);
        let today = Local::now().date_naive();
        let mut date_order = Vec::with_capacity(n);
        let mut by_day: HashMap<String, (usize, usize, usize)> = HashMap::new();
        for offset in (0..n).rev() {
            let d = (today - ChronoDuration::days(offset as i64))
                .format("%Y-%m-%d")
                .to_string();
            by_day.insert(d.clone(), (0, 0, 0));
            date_order.push(d);
        }

        let mut by_acc: HashMap<String, (usize, usize, usize)> = HashMap::new();
        for entry in &logs {
            let day = entry.time.get(0..10).unwrap_or("");
            let is_ok = matches!(entry.state.as_str(), "成功" | "正常" | "可用");
            let is_fail = matches!(
                entry.state.as_str(),
                "失败"
                    | "结果未知"
                    | "未完成"
                    | "登录失效"
                    | "疑似冻结"
                    | "双向受限"
                    | "永久受限"
                    | "受限"
                    | "限时受限"
                    | "检测失败"
                    | "连接失败"
                    | "连接超时"
            );
            if let Some(slot) = by_day.get_mut(day) {
                slot.0 += 1;
                if is_ok {
                    slot.1 += 1;
                } else if is_fail {
                    slot.2 += 1;
                }
            }
            let phone_trim = entry.phone.trim();
            if !phone_trim.is_empty() && phone_trim != "-" && by_day.contains_key(day) {
                let acc = by_acc.entry(phone_trim.to_string()).or_insert((0, 0, 0));
                acc.0 += 1;
                if is_ok {
                    acc.1 += 1;
                } else if is_fail {
                    acc.2 += 1;
                }
            }
        }

        let daily = date_order
            .into_iter()
            .map(|date| {
                let (total, succeeded, failed) = by_day.remove(&date).unwrap_or((0, 0, 0));
                DailyStatPoint {
                    date,
                    total,
                    succeeded,
                    failed,
                }
            })
            .collect();

        let mut accounts: Vec<AccountStatRow> = by_acc
            .into_iter()
            .map(|(phone, (total, succeeded, failed))| AccountStatRow {
                phone,
                total,
                succeeded,
                failed,
            })
            .collect();
        accounts.sort_by(|a, b| b.total.cmp(&a.total));
        accounts.truncate(12);

        Ok((daily, accounts))
    }

    /// 聚合首页深度运营报表：多日趋势（7/14/30 天）、操作分类统计、账号标签健康度、
    /// 今日各账号私信触达数以及智能死群诊断（自动识别连续多次发送失败的群组并匹配目标预设）。
    pub fn compute_dashboard_analytics(
        &self,
        days: usize,
        accounts: &[AccountRecord],
        presets: &[TargetPreset],
    ) -> AppResult<DashboardAnalytics> {
        self.compute_dashboard_analytics_scoped(days, accounts, presets, None)
    }

    /// 带可选标签隔离租户上下文的首页深度运营报表聚合：
    /// 当 `scope` 非空时，严格将趋势日志、账号榜单、操作人工作量、失败根因与死群诊断限定在当前租户授权的账号与任务范围内。
    pub fn compute_dashboard_analytics_scoped(
        &self,
        days: usize,
        accounts: &[AccountRecord],
        presets: &[TargetPreset],
        scope: Option<DashboardAnalyticsScope<'_>>,
    ) -> AppResult<DashboardAnalytics> {
        let logs = self.read_logs(15000)?;
        let settings = self.get_settings().unwrap_or_default();
        let n = days.clamp(1, 30);
        let now_dt = Local::now().naive_local();
        let today = now_dt.date();
        let today_str = today.format("%Y-%m-%d").to_string();

        let scoped_phones: Option<HashSet<String>> = scope.as_ref().map(|_| {
            accounts
                .iter()
                .map(|a| a.phone.trim().to_ascii_lowercase())
                .filter(|p| !p.is_empty())
                .collect()
        });
        let scoped_user_lower: Option<String> = scope
            .as_ref()
            .map(|s| s.principal_username.trim().to_ascii_lowercase());

        let mut date_order = Vec::with_capacity(n);
        let mut by_day: HashMap<String, (usize, usize, usize)> = HashMap::new();
        for offset in (0..n).rev() {
            let d = (today - ChronoDuration::days(offset as i64))
                .format("%Y-%m-%d")
                .to_string();
            by_day.insert(d.clone(), (0, 0, 0));
            date_order.push(d);
        }

        let mut by_acc: HashMap<String, (usize, usize, usize)> = HashMap::new();
        let mut by_op: HashMap<&'static str, (usize, usize, usize)> = HashMap::new();
        let mut today_direct: HashMap<String, usize> = HashMap::new();
        let mut by_operator: HashMap<String, (String, usize, usize)> = HashMap::new(); // lower_key -> (display_name, replies, total_ops)
        let mut by_fail_reason: HashMap<&'static str, usize> = HashMap::new();
        let mut total_fail_classified = 0usize;

        for entry in &logs {
            let day = entry.time.get(0..10).unwrap_or("");
            if !by_day.contains_key(day) {
                continue;
            }
            if let Some(ref phones) = scoped_phones {
                let p = entry.phone.trim().to_ascii_lowercase();
                let visible = if p.is_empty() || p == "-" {
                    scoped_user_lower
                        .as_deref()
                        .filter(|u| !u.is_empty())
                        .is_some_and(|u| entry.operator.trim().to_ascii_lowercase() == u)
                } else {
                    phones.contains(&p)
                };
                if !visible {
                    continue;
                }
            }
            let is_ok = matches!(entry.state.as_str(), "成功" | "正常" | "可用");
            let is_fail = matches!(
                entry.state.as_str(),
                "失败"
                    | "结果未知"
                    | "未完成"
                    | "登录失效"
                    | "疑似冻结"
                    | "双向受限"
                    | "永久受限"
                    | "受限"
                    | "限时受限"
                    | "检测失败"
                    | "连接失败"
                    | "连接超时"
            );
            if let Some(slot) = by_day.get_mut(day) {
                slot.0 += 1;
                if is_ok {
                    slot.1 += 1;
                } else if is_fail {
                    slot.2 += 1;
                }
            }
            let phone_trim = entry.phone.trim();
            if !phone_trim.is_empty() && phone_trim != "-" {
                let acc = by_acc.entry(phone_trim.to_string()).or_insert((0, 0, 0));
                acc.0 += 1;
                if is_ok {
                    acc.1 += 1;
                } else if is_fail {
                    acc.2 += 1;
                }
            }

            let cat = classify_op_category(&entry.op);
            let op_slot = by_op.entry(cat).or_insert((0, 0, 0));
            op_slot.0 += 1;
            if is_ok {
                op_slot.1 += 1;
            } else if is_fail {
                op_slot.2 += 1;
                let reason = classify_failure_reason(&entry.state, &entry.note);
                *by_fail_reason.entry(reason).or_insert(0) += 1;
                total_fail_classified += 1;
            }

            if day == today_str && is_ok && cat == "私信触达" && !phone_trim.is_empty() && phone_trim != "-" {
                *today_direct.entry(phone_trim.to_string()).or_insert(0) += 1;
            }

            let op_user = entry.operator.trim();
            if !op_user.is_empty() && op_user != "-" {
                let op_key = op_user.to_ascii_lowercase();
                let slot = by_operator
                    .entry(op_key)
                    .or_insert_with(|| (op_user.to_string(), 0, 0));
                slot.2 += 1;
                if is_ok
                    && (entry.op.contains("在线回复")
                        || entry.op.contains("在线发附件")
                        || entry.op.contains("自动回复")
                        || entry.op.contains("社媒回复")
                        || entry.op.contains("全渠道回复"))
                {
                    slot.1 += 1;
                }
            }
        }

        // 叠加独立持久化配额表计数（取较大值），汇总今日三维配额（私信 / 群发 / 加群）并附带账号级生效护栏上限
        let mut today_quota_map: HashMap<String, AccountDailyQuotaSummary> = HashMap::new();
        let make_quota_summary = |acc: &AccountRecord| AccountDailyQuotaSummary {
            account_id: acc.id.clone(),
            phone: acc.phone.clone(),
            label: acc.display_label(),
            direct_sent: 0,
            broadcast_sent: 0,
            group_joins: 0,
            direct_limit: effective_account_daily_limit(
                0,
                settings.global_daily_direct_limit,
                acc,
                &settings,
                now_dt,
            ),
            broadcast_limit: effective_account_daily_limit(
                0,
                settings.global_daily_broadcast_limit,
                acc,
                &settings,
                now_dt,
            ),
            join_limit: effective_account_daily_limit(
                0,
                settings.global_daily_join_limit,
                acc,
                &settings,
                now_dt,
            ),
            invite_limit: effective_account_daily_limit(
                0,
                settings.global_daily_invite_limit,
                acc,
                &settings,
                now_dt,
            ),
            group_invites: 0,
            is_new_protected: is_account_new_protected(acc, &settings, now_dt),
        };
        let phone_to_acc: HashMap<&str, &AccountRecord> = accounts
            .iter()
            .filter(|a| !a.phone.trim().is_empty())
            .map(|a| (a.phone.as_str(), a))
            .collect();
        for (phone, cnt) in &today_direct {
            if let Some(&acc) = phone_to_acc.get(phone.as_str()) {
                let mut row = make_quota_summary(acc);
                row.direct_sent = *cnt;
                today_quota_map.insert(acc.id.clone(), row);
            }
        }
        if let Ok(quotas) = self.get_daily_quotas_for_day(&today_str) {
            let id_to_acc: HashMap<&str, &AccountRecord> = accounts
                .iter()
                .map(|a| (a.id.as_str(), a))
                .collect();
            for (aid, row) in quotas {
                if row.direct_sent == 0
                    && row.broadcast_sent == 0
                    && row.group_joins == 0
                    && row.group_invites == 0
                {
                    continue;
                }
                if let Some(&acc) = id_to_acc.get(aid.as_str()) {
                    if row.direct_sent > 0 && !acc.phone.trim().is_empty() {
                        let entry = today_direct.entry(acc.phone.clone()).or_insert(0);
                        if row.direct_sent > *entry {
                            *entry = row.direct_sent;
                        }
                    }
                    let slot = today_quota_map
                        .entry(acc.id.clone())
                        .or_insert_with(|| make_quota_summary(acc));
                    slot.direct_sent = slot.direct_sent.max(row.direct_sent);
                    slot.broadcast_sent = slot.broadcast_sent.max(row.broadcast_sent);
                    slot.group_joins = slot.group_joins.max(row.group_joins);
                    slot.group_invites = slot.group_invites.max(row.group_invites);
                }
            }
        }
        let mut today_quotas: Vec<AccountDailyQuotaSummary> = today_quota_map
            .into_values()
            .filter(|q| {
                q.direct_sent > 0
                    || q.broadcast_sent > 0
                    || q.group_joins > 0
                    || q.group_invites > 0
            })
            .collect();
        today_quotas.sort_by(|a, b| {
            let ta = a.direct_sent + a.broadcast_sent + a.group_joins + a.group_invites;
            let tb = b.direct_sent + b.broadcast_sent + b.group_joins + b.group_invites;
            tb.cmp(&ta).then_with(|| a.phone.cmp(&b.phone))
        });

        let daily_stats = date_order
            .into_iter()
            .map(|date| {
                let (total, succeeded, failed) = by_day.remove(&date).unwrap_or((0, 0, 0));
                DailyStatPoint {
                    date,
                    total,
                    succeeded,
                    failed,
                }
            })
            .collect();

        let mut account_stats: Vec<AccountStatRow> = by_acc
            .into_iter()
            .map(|(phone, (total, succeeded, failed))| AccountStatRow {
                phone,
                total,
                succeeded,
                failed,
            })
            .collect();
        account_stats.sort_by(|a, b| b.total.cmp(&a.total));
        account_stats.truncate(12);

        let category_order = [
            "批量群发",
            "私信触达",
            "私聊自动回复",
            "全渠道社媒",
            "频道搬运",
            "加群/退群",
            "拉人进群",
            "手机号筛号",
            "自动养号",
            "帖子互动",
            "检测与资料",
        ];
        let op_breakdown: Vec<OpBreakdownRow> = category_order
            .into_iter()
            .filter_map(|cat| {
                by_op.get(cat).map(|&(total, succeeded, failed)| OpBreakdownRow {
                    category: cat.to_string(),
                    total,
                    succeeded,
                    failed,
                })
            })
            .collect();

        // 按账号标签统计健康度
        let mut by_tag: HashMap<String, (usize, usize, usize)> = HashMap::new();
        for acc in accounts {
            let is_valid = acc.status == "可用";
            let is_restricted = !matches!(acc.status.as_str(), "登录失效" | "疑似冻结")
                && crate::models::is_restricted_account_status(&acc.restriction_status);
            if acc.tags.is_empty() {
                let slot = by_tag.entry("未分组".to_string()).or_insert((0, 0, 0));
                slot.0 += 1;
                if is_valid {
                    slot.1 += 1;
                }
                if is_restricted {
                    slot.2 += 1;
                }
            } else {
                for tag in &acc.tags {
                    let t = tag.trim();
                    if t.is_empty() {
                        continue;
                    }
                    let slot = by_tag.entry(t.to_string()).or_insert((0, 0, 0));
                    slot.0 += 1;
                    if is_valid {
                        slot.1 += 1;
                    }
                    if is_restricted {
                        slot.2 += 1;
                    }
                }
            }
        }
        let mut tag_health: Vec<TagHealthRow> = by_tag
            .into_iter()
            .map(|(tag, (total, valid, restricted))| TagHealthRow {
                tag,
                total,
                valid,
                restricted,
            })
            .collect();
        tag_health.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.tag.cmp(&b.tag)));

        // 智能死群诊断：单条 SQL 查询近 N 天群发任务失败明细，剥离「第N轮 · 」前缀后按群名归并与预设交叉匹配
        let mut preset_title_to_id: HashMap<String, (i64, usize)> = HashMap::new();
        for p in presets {
            for t in &p.targets {
                let norm_key = t.group_title.trim().to_lowercase();
                if norm_key.is_empty() {
                    continue;
                }
                let entry = preset_title_to_id.entry(norm_key).or_insert((t.group_id, 0));
                entry.1 += 1;
            }
        }

        let since_ts = format!(
            "{} 00:00:00",
            (today - ChronoDuration::days((n as i64).saturating_sub(1))).format("%Y-%m-%d")
        );
        let mut fail_groups: HashMap<String, (String, usize, String, String)> = HashMap::new();
        if let Ok(failed_items) = self.list_failed_broadcast_items(&since_ts, 40) {
            for it in failed_items {
                if let Some(ref sc) = scope {
                    if !sc.allowed_task_ids.contains(&it.task_id) {
                        continue;
                    }
                }
                let clean_title = strip_broadcast_round_prefix(&it.target_label).trim();
                if clean_title.is_empty() {
                    continue;
                }
                // 忽略纯网络超时、平台限流或群组慢速等待，聚焦明确群组权限/禁言/封禁/无效类持续失败
                let note_low = it.note.to_lowercase();
                let transient = note_low.contains("超时")
                    || note_low.contains("timeout")
                    || note_low.contains("flood")
                    || note_low.contains("限流")
                    || note_low.contains("慢速")
                    || note_low.contains("slowmode");
                if transient {
                    continue;
                }
                let norm_key = clean_title.to_lowercase();
                let slot = fail_groups.entry(norm_key).or_insert((
                    clean_title.to_string(),
                    0,
                    String::new(),
                    String::new(),
                ));
                slot.1 += 1;
                if it.updated_at >= slot.3 {
                    slot.0 = clean_title.to_string();
                    slot.2 = it.note.clone();
                    slot.3 = it.updated_at.clone();
                }
            }
        }

        let mut dead_groups: Vec<DeadGroupDiagnostic> = fail_groups
            .into_iter()
            .filter(|(_, (_, cnt, _, _))| *cnt >= 2)
            .map(|(norm_key, (title, fail_count, last_error, last_failed_at))| {
                let (group_id, in_presets) = preset_title_to_id
                    .get(&norm_key)
                    .map(|(gid, c)| (Some(*gid), *c))
                    .unwrap_or((None, 0));
                DeadGroupDiagnostic {
                    group_id,
                    group_title: title,
                    fail_count,
                    last_error,
                    last_failed_at,
                    in_presets,
                }
            })
            .collect();
        dead_groups.sort_by(|a, b| b.fail_count.cmp(&a.fail_count));
        dead_groups.truncate(20);

        // 1. 来源群组 / 渠道转化 ROI 排行 + 话术 A/B 变体转化归因排行
        let mut by_source: HashMap<String, (usize, usize, usize, usize)> = HashMap::new();
        let mut by_variant: HashMap<String, (usize, usize, usize)> = HashMap::new(); // (contacted, replied, converted)
        if let Ok(leads) = self.list_leads(None, None, None, 20_000) {
            for lead in leads {
                let clean_tag = lead.tag.trim().trim_start_matches('#').trim();
                let src = if !lead.source_group.trim().is_empty() {
                    lead.source_group.trim().to_string()
                } else if !clean_tag.is_empty() {
                    format!("#{clean_tag}")
                } else {
                    "未标来源".to_string()
                };
                let slot = by_source.entry(src).or_insert((0, 0, 0, 0));
                slot.0 += 1;
                match lead.status.as_str() {
                    "contacted" => slot.1 += 1,
                    "replied" => slot.2 += 1,
                    "converted" => slot.3 += 1,
                    _ => {}
                }
                let var = lead.last_variant.trim();
                if !var.is_empty() {
                    let vslot = by_variant.entry(var.to_string()).or_insert((0, 0, 0));
                    match lead.status.as_str() {
                        "contacted" => vslot.0 += 1,
                        "replied" => vslot.1 += 1,
                        "converted" => vslot.2 += 1,
                        _ => vslot.0 += 1,
                    }
                }
            }
        }
        let mut variant_roi: Vec<crate::models::VariantRoiRow> = by_variant
            .into_iter()
            .map(|(variant, (contacted, replied, converted))| {
                let reached = contacted + replied + converted;
                let responded = replied + converted;
                let reply_rate_pct = if reached > 0 {
                    ((responded as f64 / reached as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                };
                let conversion_rate_pct = if reached > 0 {
                    ((converted as f64 / reached as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                };
                crate::models::VariantRoiRow {
                    variant,
                    contacted: reached,
                    replied: responded,
                    converted,
                    reply_rate_pct,
                    conversion_rate_pct,
                }
            })
            .collect();
        variant_roi.sort_by(|a, b| {
            b.converted
                .cmp(&a.converted)
                .then_with(|| b.replied.cmp(&a.replied))
                .then_with(|| b.contacted.cmp(&a.contacted))
                .then_with(|| a.variant.cmp(&b.variant))
        });
        variant_roi.truncate(10);
        let mut source_roi: Vec<SourceRoiRow> = by_source
            .into_iter()
            .map(|(source_group, (total, contacted, replied, converted))| {
                let reached = contacted + replied + converted;
                let responded = replied + converted;
                let reply_rate_pct = if reached > 0 {
                    ((responded as f64 / reached as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                };
                let conversion_rate_pct = if reached > 0 {
                    ((converted as f64 / reached as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                };
                SourceRoiRow {
                    source_group,
                    total,
                    contacted: reached,
                    replied: responded,
                    converted,
                    reply_rate_pct,
                    conversion_rate_pct,
                }
            })
            .collect();
        source_roi.sort_by(|a, b| {
            b.converted
                .cmp(&a.converted)
                .then_with(|| b.replied.cmp(&a.replied))
                .then_with(|| b.total.cmp(&a.total))
        });
        source_roi.truncate(10);

        // 2. 团队客服 / 运营工作量汇总（近 N 日日志回复 + 当前认领中对话数；按 ASCII 小写归并与登录/派单口径对齐）
        let mut claimed_by_op: HashMap<String, (String, usize)> = HashMap::new();
        if let Ok(notes) = self.list_dialog_notes(None) {
            let allowed_acc_ids: HashSet<&str> = accounts.iter().map(|a| a.id.as_str()).collect();
            for dn in notes {
                if !allowed_acc_ids.contains(dn.account_id.as_str()) {
                    continue;
                }
                let who = dn.assignee.trim();
                if !who.is_empty() && dn.status != "resolved" {
                    let who_key = who.to_ascii_lowercase();
                    let slot = claimed_by_op
                        .entry(who_key)
                        .or_insert_with(|| (who.to_string(), 0));
                    slot.1 += 1;
                }
            }
        }
        let mut all_op_keys: HashSet<String> = by_operator.keys().cloned().collect();
        all_op_keys.extend(claimed_by_op.keys().cloned());
        let mut operator_workload: Vec<OperatorWorkloadRow> = all_op_keys
            .into_iter()
            .map(|op_key| {
                let (display_from_log, replies, total_ops) = by_operator
                    .get(&op_key)
                    .map(|(n, r, t)| (Some(n.as_str()), *r, *t))
                    .unwrap_or((None, 0, 0));
                let (display_from_claim, claimed_dialogs) = claimed_by_op
                    .get(&op_key)
                    .map(|(n, c)| (Some(n.as_str()), *c))
                    .unwrap_or((None, 0));
                let operator = display_from_claim
                    .or(display_from_log)
                    .unwrap_or(op_key.as_str())
                    .to_string();
                OperatorWorkloadRow {
                    operator,
                    replies,
                    claimed_dialogs,
                    total_ops,
                }
            })
            .collect();
        operator_workload.sort_by(|a, b| {
            b.replies
                .cmp(&a.replies)
                .then_with(|| b.claimed_dialogs.cmp(&a.claimed_dialogs))
                .then_with(|| b.total_ops.cmp(&a.total_ops))
        });
        operator_workload.truncate(12);

        // 3. 失败根因分类占比
        let mut failure_reasons: Vec<FailureReasonRow> = by_fail_reason
            .into_iter()
            .map(|(reason, count)| {
                let pct = if total_fail_classified > 0 {
                    ((count as f64 / total_fail_classified as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                };
                FailureReasonRow {
                    reason: reason.to_string(),
                    count,
                    pct,
                }
            })
            .collect();
        failure_reasons.sort_by(|a, b| b.count.cmp(&a.count));

        // 4. 同代理节点高密度绑号预警（单 IP 绑定 >= 4 个正常账号即触发风控提醒）
        let pool_status_map: HashMap<String, String> = self
            .list_proxy_pool()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.endpoint_key(), p.status))
            .collect();
        let mut ep_accounts: HashMap<String, Vec<String>> = HashMap::new();
        for acc in accounts {
            if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
                continue;
            }
            let ep_opt = match acc.connection.mode {
                ConnectionMode::Proxy
                    if !acc.connection.addr.trim().is_empty() && acc.connection.port > 0 =>
                {
                    Some(crate::models::format_proxy_endpoint_key(
                        acc.connection.proxy_type,
                        &acc.connection.addr,
                        acc.connection.port,
                        &acc.connection.username,
                    ))
                }
                ConnectionMode::Global
                    if settings.proxy_mode == "proxy"
                        && !settings.proxy_host.trim().is_empty()
                        && settings.proxy_port > 0 =>
                {
                    Some(format!(
                        "{} (全局)",
                        crate::models::format_proxy_endpoint_key(
                            settings.proxy_type,
                            &settings.proxy_host,
                            settings.proxy_port,
                            &settings.proxy_user,
                        )
                    ))
                }
                _ => None,
            };
            if let Some(ep) = ep_opt {
                ep_accounts.entry(ep).or_default().push(acc.display_label());
            }
        }
        let mut proxy_overloads: Vec<ProxyOverloadRow> = ep_accounts
            .into_iter()
            .filter(|(_, list)| list.len() >= 4)
            .map(|(endpoint, mut labels)| {
                let base_ep = endpoint.strip_suffix(" (全局)").unwrap_or(&endpoint);
                let pool_status = pool_status_map
                    .get(base_ep)
                    .cloned()
                    .unwrap_or_else(|| "untracked".to_string());
                let bound_accounts = labels.len();
                labels.truncate(8);
                ProxyOverloadRow {
                    endpoint,
                    bound_accounts,
                    account_labels: labels,
                    pool_status,
                }
            })
            .collect();
        proxy_overloads.sort_by(|a, b| b.bound_accounts.cmp(&a.bound_accounts));

        Ok(DashboardAnalytics {
            daily_stats,
            account_stats,
            op_breakdown,
            tag_health,
            today_direct_by_account: today_direct,
            today_quotas,
            dead_groups,
            source_roi,
            variant_roi,
            operator_workload,
            failure_reasons,
            proxy_overloads,
        })
    }
}

/// 首页深度运营分析的租户标签隔离上下文（限定日志、死群诊断与工作量仅统计授权账号与任务）。
#[derive(Debug, Clone, Copy)]
pub struct DashboardAnalyticsScope<'a> {
    pub principal_username: &'a str,
    pub allowed_task_ids: &'a HashSet<String>,
}

/// 首页深度运营分析汇总结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardAnalytics {
    pub daily_stats: Vec<DailyStatPoint>,
    pub account_stats: Vec<AccountStatRow>,
    pub op_breakdown: Vec<OpBreakdownRow>,
    pub tag_health: Vec<TagHealthRow>,
    pub today_direct_by_account: HashMap<String, usize>,
    pub today_quotas: Vec<AccountDailyQuotaSummary>,
    pub dead_groups: Vec<DeadGroupDiagnostic>,
    pub source_roi: Vec<SourceRoiRow>,
    pub variant_roi: Vec<crate::models::VariantRoiRow>,
    pub operator_workload: Vec<OperatorWorkloadRow>,
    pub failure_reasons: Vec<FailureReasonRow>,
    pub proxy_overloads: Vec<ProxyOverloadRow>,
}

/// 将失败日志的状态与备注归类为可指导运营决策的根因桶。
pub fn classify_failure_reason(state: &str, note: &str) -> &'static str {
    let combined = format!("{} {}", state, note).to_ascii_lowercase();
    if combined.contains("peer_flood")
        || combined.contains("双向")
        || combined.contains("永久受限")
        || combined.contains("限时受限")
        || state.trim() == "受限"
        || combined.contains("spam")
        || combined.contains("反垃圾限制")
    {
        "双向受限 / PEER_FLOOD"
    } else if combined.contains("flood")
        || combined.contains("限流")
        || combined.contains("slowmode")
        || combined.contains("慢速")
        || combined.contains("过于频繁")
    {
        "限流 / 慢速等待"
    } else if combined.contains("privacy")
        || combined.contains("隐私")
        || combined.contains("user_is_blocked")
        || combined.contains("拉黑")
        || combined.contains("对方已屏蔽")
        || combined.contains("解除对目标的屏蔽")
    {
        "对方隐私拒收 / 拉黑"
    } else if combined.contains("write_forbidden")
        || combined.contains("banned")
        || combined.contains("禁言")
        || combined.contains("无发言权限")
        || combined.contains("channel_private")
        || combined.contains("chat_admin_required")
        || combined.contains("user_not_participant")
        || combined.contains("chat_guest_send_forbidden")
        || combined.contains("chat_send_media_forbidden")
        || combined.contains("chat_send_plain_forbidden")
        || combined.contains("不允许当前账号")
        || combined.contains("限制当前账号发言")
        || combined.contains("禁止发送")
        || combined.contains("缺少所需管理员权限")
        || combined.contains("被该群组或频道限制")
        || combined.contains("需先加入该群组才能发言")
        || combined.contains("禁止普通成员发帖")
        || combined.contains("禁止转发")
        || combined.contains("已失去访问权限")
        || combined.contains("无效或已解散")
        || combined.contains("论坛话题已关闭")
        || combined.contains("论坛话题已被删除")
    {
        "群禁言 / 无权限"
    } else if combined.contains("登录失效")
        || combined.contains("登录已失效")
        || combined.contains("登录会话已过期失效")
        || combined.contains("登录已被撤销")
        || combined.contains("账号已停用")
        || combined.contains("账号已被封禁")
        || combined.contains("多处同时使用")
        || combined.contains("auth_key")
        || combined.contains("session_revoked")
        || combined.contains("session_expired")
        || combined.contains("user_deactivated")
        || combined.contains("frozen")
        || combined.contains("冻结")
        || combined.contains("封号")
        || combined.contains("掉线")
    {
        "账号失效 / 掉线"
    } else if combined.contains("proxy")
        || combined.contains("代理")
        || combined.contains("timeout")
        || combined.contains("超时")
        || combined.contains("connect")
        || combined.contains("连接")
        || combined.contains("socks")
        || combined.contains("传输层错误")
    {
        "代理 / 网络超时"
    } else {
        "其他失败"
    }
}

/// 剥离群发任务明细中的轮次前缀（例如 `"第1轮 · 某群组"` → `"某群组"`），确保跨轮次死群归并与预设名精确匹配。
pub fn strip_broadcast_round_prefix(label: &str) -> &str {
    let trimmed = label.trim();
    if let Some(rest) = trimmed.strip_prefix('第') {
        if let Some(idx) = rest.find("轮 · ") {
            let digits = &rest[..idx];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                return rest[idx + "轮 · ".len()..].trim();
            }
        }
    }
    trimmed
}

pub(crate) fn classify_op_category(op: &str) -> &'static str {
    if op.contains("群发") {
        "批量群发"
    } else if op.contains("搬运") {
        "频道搬运"
    } else if op.contains("自动回复") {
        "私聊自动回复"
    } else if op.contains("全渠道") || op.contains("社媒") {
        "全渠道社媒"
    } else if op.contains("手机号转") || op.contains("筛号") {
        "手机号筛号"
    } else if op.contains("单发")
        || op.contains("私发")
        || op.contains("关键词")
        || op.contains("在线回复")
        || op.contains("在线发附件")
    {
        "私信触达"
    } else if op.contains("拉人") {
        "拉人进群"
    } else if op.contains("加群") || op.contains("退群") || op.contains("静音") {
        "加群/退群"
    } else if op.contains("养号") {
        "自动养号"
    } else if op.contains("互动") || op.contains("氛围") {
        "帖子互动"
    } else {
        "检测与资料"
    }
}

/// 安全读取 ZIP 条目真实解压字节流：通过 `Read::take(max_bytes + 1)` 强限制解压输出，
/// 防止攻击者伪造 ZIP 文件头中的 `uncompressed_size` 实施 ZIP Bomb 内存耗尽攻击。
pub fn read_zip_entry_limited<R: Read>(
    reader: R,
    max_bytes: u64,
    label: &str,
) -> AppResult<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| AppError::bad_request(format!("读取压缩包条目失败 ({label}): {e}")))?;
    if (buf.len() as u64) > max_bytes {
        let mb = (max_bytes / (1024 * 1024)).max(1);
        return Err(AppError::bad_request(format!(
            "压缩包条目 {label} 实际解压体积超过安全上限（{mb} MB），已拒绝处理"
        )));
    }
    Ok(buf)
}

/// 将操作审计日志格式化为带 UTF-8 BOM 的 Excel 兼容 CSV（包含 RBAC 操作人列）。
pub fn format_logs_as_csv(logs: &[LogEntry]) -> String {
    let mut out = String::from("\u{feff}时间,账号,操作类型,操作人,状态,详细结果\n");
    for l in logs {
        out.push_str(&format!(
            "{},{},{},{},{},{}\n",
            csv_escape(&l.time),
            csv_escape(&l.phone),
            csv_escape(&l.op),
            csv_escape(&l.operator),
            csv_escape(&l.state),
            csv_escape(&l.note)
        ));
    }
    out
}

pub fn format_dedup_as_csv(entries: &[DedupEntry]) -> String {
    let mut out = String::from("\u{feff}用户ID,状态,发送账号ID,更新时间\n");
    for e in entries {
        out.push_str(&format!(
            "{},{},{},{}\n",
            e.user_id,
            csv_escape(&e.status),
            e.sender_id,
            csv_escape(&e.updated)
        ));
    }
    out
}

/// CSV 单元格转义与 Excel 公式注入防护：
/// - 阻断以 `=`、`@`、`\t`、`\r` 开头的值，以及非纯数字/手机号格式的 `+`/`-` 开头表达式（前置单引号 `'`）；
/// - 对包含逗号、引号或换行的单元格执行标准 RFC 4180 双引号包裹。
fn csv_escape(s: &str) -> String {
    let trimmed_start = s.trim_start_matches([' ', '\u{00a0}']);
    let needs_formula_guard = if let Some(first) = trimmed_start.chars().next() {
        match first {
            '=' | '@' | '\t' | '\r' | '\n' => true,
            '+' | '-' => {
                let tail = &trimmed_start[first.len_utf8()..];
                // 放行单独占位符 "-" 以及纯手机号/数字 ID（如 "+8613800138000" / "-10012345"），拦截 "+cmd|..." / "+1+1" 等公式
                !(tail.is_empty() || tail.bytes().all(|b| b.is_ascii_digit()))
            }
            _ => false,
        }
    } else {
        false
    };

    let guarded;
    let effective = if needs_formula_guard {
        guarded = format!("'{s}");
        guarded.as_str()
    } else {
        s
    };

    if effective.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", effective.replace('"', "\"\""))
    } else {
        effective.to_string()
    }
}

fn dir_size_and_count(dir: &Path) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            // 使用不追踪软链接的 file_type()，避免统计目录内恶意符号链接指向的外部文件
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                files += 1;
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    (files, bytes)
}

pub fn compute_storage_usage(
    media_cache_dir: &Path,
    uploads_dir: &Path,
    db_path: &Path,
    dedup_db_path: &Path,
    logs_path: &Path,
    override_db_bytes: Option<u64>,
) -> StorageUsageStats {
    let (media_cache_files, media_cache_bytes) = dir_size_and_count(media_cache_dir);
    let (uploads_files, uploads_bytes) = dir_size_and_count(uploads_dir);
    let file_sz = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let sqlite_with_wal = |p: &Path| {
        let base = p.as_os_str().to_os_string();
        let mut wal = base.clone();
        wal.push("-wal");
        let mut shm = base;
        shm.push("-shm");
        file_sz(p)
            .saturating_add(file_sz(Path::new(&wal)))
            .saturating_add(file_sz(Path::new(&shm)))
    };
    let db_bytes = override_db_bytes.unwrap_or_else(|| {
        sqlite_with_wal(db_path)
            .saturating_add(sqlite_with_wal(dedup_db_path))
            .saturating_add(file_sz(logs_path))
    });
    StorageUsageStats {
        media_cache_files,
        media_cache_bytes,
        uploads_files,
        uploads_bytes,
        db_bytes,
        total_bytes: media_cache_bytes
            .saturating_add(uploads_bytes)
            .saturating_add(db_bytes),
    }
}

/// 按过期天数与容量上限清理媒体缓存（LRU 按修改时间淘汰）及过期上传文件（兼容旧调用签名与单测，生产路径均调用带白名单的 `clean_cache_dirs_with_protected`）。
#[allow(dead_code)]
pub fn clean_cache_dirs(
    media_cache_dir: &Path,
    uploads_dir: &Path,
    max_mb: u64,
    max_days: u64,
    clean_all_media: bool,
    clean_stale_uploads_days: Option<u64>,
) -> (usize, u64) {
    clean_cache_dirs_with_protected(
        media_cache_dir,
        uploads_dir,
        max_mb,
        max_days,
        clean_all_media,
        clean_stale_uploads_days,
        None,
    )
}

/// 按过期天数与容量上限清理媒体缓存，并在清理 `uploads_dir` 时自动保护仍在引用的活跃素材文件。
///
/// 返回 `(已移除文件数, 释放总字节数)`。
pub fn clean_cache_dirs_with_protected(
    media_cache_dir: &Path,
    uploads_dir: &Path,
    max_mb: u64,
    max_days: u64,
    clean_all_media: bool,
    clean_stale_uploads_days: Option<u64>,
    protected_uploads: Option<&HashSet<PathBuf>>,
) -> (usize, u64) {
    let mut removed = 0usize;
    let mut freed = 0u64;
    let now = SystemTime::now();

    if media_cache_dir.is_dir() {
        let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(media_cache_dir) {
            for e in rd.flatten() {
                let Ok(ft) = e.file_type() else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let p = e.path();
                if let Ok(meta) = e.metadata() {
                    let mtime = meta.modified().unwrap_or(now);
                    entries.push((p, meta.len(), mtime));
                }
            }
        }

        if clean_all_media {
            for (p, sz, _) in entries {
                if std::fs::remove_file(&p).is_ok() {
                    removed += 1;
                    freed = freed.saturating_add(sz);
                }
            }
        } else {
            let max_age = Duration::from_secs(max_days.max(1).saturating_mul(86400));
            let mut kept = Vec::new();
            let mut kept_bytes = 0u64;
            for (p, sz, mtime) in entries {
                let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
                if age > max_age {
                    if std::fs::remove_file(&p).is_ok() {
                        removed += 1;
                        freed = freed.saturating_add(sz);
                    }
                } else {
                    kept_bytes = kept_bytes.saturating_add(sz);
                    kept.push((p, sz, mtime));
                }
            }
            let cap_bytes = max_mb.max(10).saturating_mul(1024 * 1024);
            if kept_bytes > cap_bytes {
                kept.sort_by_key(|(_, _, mt)| *mt);
                for (p, sz, _) in kept {
                    if kept_bytes <= cap_bytes {
                        break;
                    }
                    if std::fs::remove_file(&p).is_ok() {
                        removed += 1;
                        freed = freed.saturating_add(sz);
                        kept_bytes = kept_bytes.saturating_sub(sz);
                    }
                }
            }
        }
    }

    if let Some(days) = clean_stale_uploads_days {
        if uploads_dir.is_dir() {
            let max_age = Duration::from_secs(days.saturating_mul(86400));
            if let Ok(rd) = std::fs::read_dir(uploads_dir) {
                for e in rd.flatten() {
                    let Ok(ft) = e.file_type() else {
                        continue;
                    };
                    if !ft.is_file() {
                        continue;
                    }
                    let p = e.path();
                    if let Ok(meta) = e.metadata() {
                        // 若该上传文件仍被自动回复规则、定时计划或未结束任务引用，则跳过删除防止任务报错
                        if let Some(prot) = protected_uploads {
                            let is_protected = prot.contains(&p)
                                || std::fs::canonicalize(&p)
                                    .map(|c| prot.contains(&c))
                                    .unwrap_or(false);
                            if is_protected {
                                continue;
                            }
                        }
                        let mtime = meta.modified().unwrap_or(now);
                        let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
                        if days == 0 || age > max_age {
                            let sz = meta.len();
                            if std::fs::remove_file(&p).is_ok() {
                                removed += 1;
                                freed = freed.saturating_add(sz);
                            }
                        }
                    }
                }
            }
        }
    }

    (removed, freed)
}

/// Create a consistent SQLite + logs backup ZIP in memory.
pub fn build_backup_zip(
    db_path: &Path,
    dedup_db_path: &Path,
    logs_path: &Path,
) -> AppResult<Vec<u8>> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip_writer = zip::ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        let files: [(&str, &Path, bool); 3] = [
            ("panel.sqlite3", db_path, true),
            ("detection_sent.sqlite3", dedup_db_path, false),
            ("tasks.jsonl", logs_path, false),
        ];
        let mut archived = 0usize;
        for (name, path, required) in files {
            match std::fs::read(path) {
                Ok(bytes) => {
                    zip_writer
                        .start_file(name, opts)
                        .map_err(|e| AppError::internal(format!("打包备份失败: {e}")))?;
                    zip_writer.write_all(&bytes)?;
                    archived += 1;
                }
                Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(AppError::internal(format!(
                        "读取备份源文件 {name} 失败: {e}"
                    )));
                }
            }
        }
        if archived == 0 {
            return Err(AppError::internal("未找到任何可打包的备份源数据库文件"));
        }
        zip_writer
            .finish()
            .map_err(|e| AppError::internal(format!("完成备份 ZIP 失败: {e}")))?;
    }
    Ok(cursor.into_inner())
}

pub fn now_str() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}
