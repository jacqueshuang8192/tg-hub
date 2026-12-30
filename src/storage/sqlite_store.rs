//! 内置 SQLite + JSONL 本地持久化实现。
//!
//! - 启用 WAL 日志模式与 `busy_timeout = 5000ms`，兼顾高并发读写与崩溃安全性；
//! - 备份打包前自动执行 `PRAGMA wal_checkpoint(TRUNCATE)`，确保快照文件完整自包含；
//! - 私信防重账本单独存于 `detection_sent.sqlite3`，支持跨任务原子占位（`reserve` / `release` / `mark_sent`）。

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::error::{AppError, AppResult};
use crate::models::{
    AccountConnection, AccountRecord, ApiKeyRecord, AppSettings, AutoReplyRule, BroadcastTarget,
    DailyQuotaKind, DailyQuotaRow, DedupEntry, DialogNoteRecord, JoinedGroupInfo,
    KnowledgeBaseEntry, LeadFunnelStats, LeadPoolEntry, LogEntry, MessageTemplate, PanelUser,
    ProxyPoolEntry, ProxyType, ScheduledJob, TargetPreset, TaskItemRecord, TaskKind, TaskRecord,
};

use super::{escape_like_pattern, now_str};

pub struct SqliteStore {
    db: Mutex<Connection>,
    dedup_db: Mutex<Connection>,
    db_path: PathBuf,
    dedup_db_path: PathBuf,
    logs_path: PathBuf,
    logs_lock: Mutex<()>,
}

/// Read-only snapshot loaded from existing local SQLite/JSONL files for SQLite -> MySQL migration.
pub struct SqliteSnapshot {
    pub app_settings: Option<AppSettings>,
    pub admin_password_hash: Option<String>,
    pub admin_token_version: Option<i64>,
    pub accounts: Vec<AccountRecord>,
    pub joined_groups_caches: Vec<(String, String, bool, String, Vec<JoinedGroupInfo>)>,
    pub templates: Vec<MessageTemplate>,
    pub target_presets: Vec<TargetPreset>,
    pub scheduled_jobs: Vec<ScheduledJob>,
    pub auto_reply_rules: Vec<AutoReplyRule>,
    pub panel_users: Vec<PanelUser>,
    pub tasks: Vec<TaskRecord>,
    pub task_items: Vec<TaskItemRecord>,
    pub dedup_entries: Vec<DedupEntry>,
    pub logs: Vec<LogEntry>,
    pub daily_quotas: Vec<DailyQuotaRow>,
    pub lead_pool: Vec<LeadPoolEntry>,
    pub dialog_notes: Vec<DialogNoteRecord>,
    pub proxy_pool: Vec<ProxyPoolEntry>,
    pub knowledge_base: Vec<KnowledgeBaseEntry>,
    pub api_keys: Vec<ApiKeyRecord>,
    pub relay_presets: Vec<crate::models::RelayPreset>,
    pub group_annotations: Vec<crate::models::GroupAnnotation>,
    pub account_roles: Vec<crate::models::AccountRoleProfile>,
    pub role_digest_seen: HashMap<String, Vec<(String, i64)>>,
    pub role_engage_memory: HashMap<String, Vec<(String, i64, String)>>,
    pub engage_write_block: HashMap<String, (i64, String)>,
    pub role_invite_ledger: HashMap<String, Vec<(String, i64)>>,
    pub role_digest_drafts: Vec<crate::models::RoleDigestDraft>,
    pub warmup_runs: HashMap<String, u32>,
    pub auto_reply_rule_stats: HashMap<String, crate::models::AutoReplyRuleHitStats>,
    pub auto_reply_cooldowns: Vec<(String, i64, String, i64)>,
    pub pending_auto_deletes: Vec<crate::scheduler::PendingAutoDelete>,
    pub pending_bot_auto_deletes: Vec<crate::scheduler::PendingBotAutoDelete>,
    pub managed_bots: Vec<crate::models::ManagedBotRecord>,
    pub bot_subscribers: Vec<crate::models::BotSubscriberRecord>,
    pub bot_chat_messages: Vec<crate::models::BotChatMessageRecord>,
    pub lead_timeline: HashMap<i64, Vec<crate::models::LeadTimelineEvent>>,
    pub auto_reply_unmatched: Vec<crate::models::AutoReplyUnmatchedEntry>,
    pub relay_source_health: Vec<crate::models::RelaySourceHealthRecord>,
    pub role_source_health: HashMap<String, Vec<crate::models::RoleSourceHealthRecord>>,
    pub scheduled_job_fail_streaks: HashMap<String, u32>,
    pub proxy_patrol_last_summary: Option<serde_json::Value>,
    pub omni_inboxes: Vec<crate::models::OmniInbox>,
    pub omni_contacts: Vec<crate::models::OmniContact>,
    pub omni_contact_inboxes: Vec<crate::models::OmniContactInbox>,
    pub omni_conversations: Vec<crate::models::OmniConversation>,
    pub omni_messages: Vec<crate::models::OmniMessage>,
    pub omni_macros: Vec<crate::models::OmniMacro>,
    pub phone_resolve_results: HashMap<String, Vec<crate::models::PhoneResolveResultRecord>>,
}

/// 逐行宽容读取 JSONL 日志（使用字节级 `read_until(b'\n')` + `from_utf8_lossy`）：
/// 单行存在损坏 UTF-8 字节时仅替换该行非法字符而不中断整个文件读取，防止后续所有新日志丢失或在裁剪时被误删。
fn read_jsonl_lines_lossy(file: File, mut on_line: impl FnMut(&str)) -> std::io::Result<()> {
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            on_line(trimmed);
        }
    }
    Ok(())
}

/// 将已存在的敏感本地数据文件权限收紧至 `0600`（Unix 仅属主可读写）。
fn tighten_private_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// 在打开 SQLite 数据库前先以 `0600`（Unix 仅属主可读写）权限预创建或收紧权限，避免保存哈希、代理凭据和线索的数据库以 `0644` 暴露。
fn ensure_private_sqlite_file(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let _ = opts.open(path);
    tighten_private_file_permissions(path);
}

impl SqliteStore {
    fn db_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn dedup_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.dedup_db.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn logs_guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.logs_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn open(db_path: PathBuf, dedup_db_path: PathBuf, logs_path: PathBuf) -> AppResult<Self> {
        ensure_private_sqlite_file(&db_path);
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-16000;
             PRAGMA busy_timeout=5000;
             PRAGMA foreign_keys=ON;

             CREATE TABLE IF NOT EXISTS accounts (
                 id TEXT PRIMARY KEY,
                 session_path TEXT NOT NULL UNIQUE,
                 json_path TEXT NOT NULL,
                 phone TEXT NOT NULL,
                 fingerprint TEXT NOT NULL,
                 name TEXT NOT NULL DEFAULT '',
                 username TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL DEFAULT '未检测',
                 about TEXT,
                 restriction_status TEXT NOT NULL DEFAULT '',
                 restriction_checked_at TEXT NOT NULL DEFAULT '',
                 restriction_note TEXT NOT NULL DEFAULT '',
                 restriction_raw TEXT NOT NULL DEFAULT '',
                 restriction_until TEXT NOT NULL DEFAULT '',
                 connection_json TEXT NOT NULL,
                 remark TEXT NOT NULL DEFAULT '',
                 is_master INTEGER NOT NULL DEFAULT 0,
                 tags_json TEXT NOT NULL DEFAULT '[]',
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS settings (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS joined_groups_cache (
                 account_id TEXT PRIMARY KEY,
                 fetched_at TEXT NOT NULL,
                 complete INTEGER NOT NULL,
                 note TEXT NOT NULL,
                 groups_json TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS tasks (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 status TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 hold_until REAL NOT NULL DEFAULT 0,
                 summary TEXT NOT NULL DEFAULT '',
                 countdown TEXT NOT NULL DEFAULT '',
                 total INTEGER NOT NULL DEFAULT 0,
                 processed INTEGER NOT NULL DEFAULT 0,
                 succeeded INTEGER NOT NULL DEFAULT 0,
                 failed INTEGER NOT NULL DEFAULT 0,
                 skipped INTEGER NOT NULL DEFAULT 0,
                 config_json TEXT NOT NULL,
                 stats_json TEXT NOT NULL DEFAULT '{}'
             );

             CREATE TABLE IF NOT EXISTS task_items (
                 task_id TEXT NOT NULL,
                 item_key TEXT NOT NULL,
                 seq INTEGER NOT NULL DEFAULT 0,
                 account_label TEXT NOT NULL DEFAULT '',
                 target_label TEXT NOT NULL DEFAULT '',
                 state TEXT NOT NULL DEFAULT '',
                 note TEXT NOT NULL DEFAULT '',
                 updated_at TEXT NOT NULL,
                 PRIMARY KEY (task_id, item_key),
                 FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
             );

             CREATE INDEX IF NOT EXISTS idx_task_items_task_seq ON task_items(task_id, seq);

             CREATE TABLE IF NOT EXISTS message_templates (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 category TEXT NOT NULL DEFAULT 'all',
                 content TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS target_presets (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 targets_json TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS scheduled_jobs (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 job_type TEXT NOT NULL,
                 schedule_kind TEXT NOT NULL,
                 run_at TEXT NOT NULL DEFAULT '',
                 daily_time TEXT NOT NULL DEFAULT '',
                 enabled INTEGER NOT NULL DEFAULT 1,
                 payload_json TEXT NOT NULL,
                 last_run_at TEXT NOT NULL DEFAULT '',
                 last_status TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS panel_users (
                 id TEXT PRIMARY KEY,
                 username TEXT NOT NULL UNIQUE,
                 password_hash TEXT NOT NULL,
                 role TEXT NOT NULL DEFAULT 'operator',
                 enabled INTEGER NOT NULL DEFAULT 1,
                 remark TEXT NOT NULL DEFAULT '',
                 token_version INTEGER NOT NULL DEFAULT 1,
                 allowed_tags_json TEXT NOT NULL DEFAULT '[]',
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS auto_reply_rules (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 priority INTEGER NOT NULL DEFAULT 10,
                 match_mode TEXT NOT NULL DEFAULT 'contains',
                 keywords_json TEXT NOT NULL DEFAULT '[]',
                 exclude_keywords_json TEXT NOT NULL DEFAULT '[]',
                 reply_text TEXT NOT NULL DEFAULT '',
                 parse_mode TEXT NOT NULL DEFAULT 'plain',
                 image_path TEXT,
                 file_path TEXT,
                 no_webpage INTEGER NOT NULL DEFAULT 0,
                 notify_on_hit INTEGER NOT NULL DEFAULT 0,
                 cooldown_minutes INTEGER NOT NULL DEFAULT 60,
                 ai_enabled INTEGER NOT NULL DEFAULT 0,
                 ai_prompt TEXT NOT NULL DEFAULT '',
                 auto_lead_tag TEXT NOT NULL DEFAULT '',
                 auto_lead_status TEXT NOT NULL DEFAULT '',
                 auto_assign_to TEXT NOT NULL DEFAULT '',
                 scene TEXT NOT NULL DEFAULT 'all',
                 account_tags_json TEXT NOT NULL DEFAULT '[]',
                 kb_categories_json TEXT NOT NULL DEFAULT '[]',
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS auto_reply_cooldowns (
                 account_id TEXT NOT NULL,
                 user_id INTEGER NOT NULL,
                 rule_id TEXT NOT NULL,
                 last_replied_at_ts INTEGER NOT NULL,
                 PRIMARY KEY (account_id, user_id, rule_id)
             );
             CREATE INDEX IF NOT EXISTS idx_ar_cooldowns_ts ON auto_reply_cooldowns(last_replied_at_ts);

             CREATE TABLE IF NOT EXISTS lead_pool (
                 user_id INTEGER PRIMARY KEY,
                 username TEXT NOT NULL DEFAULT '',
                 name TEXT NOT NULL DEFAULT '',
                 phone TEXT NOT NULL DEFAULT '',
                 source_group TEXT NOT NULL DEFAULT '',
                 source TEXT NOT NULL DEFAULT '',
                 last_seen_label TEXT NOT NULL DEFAULT '',
                 is_premium INTEGER NOT NULL DEFAULT 0,
                 tag TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL DEFAULT 'new',
                 note TEXT NOT NULL DEFAULT '',
                 follow_up_count INTEGER NOT NULL DEFAULT 0,
                 last_contacted_at TEXT NOT NULL DEFAULT '',
                 last_variant TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_lead_pool_tag ON lead_pool(tag);
             CREATE INDEX IF NOT EXISTS idx_lead_pool_updated ON lead_pool(updated_at);

             CREATE TABLE IF NOT EXISTS dialog_notes (
                 account_id TEXT NOT NULL,
                 dialog_id INTEGER NOT NULL,
                 assignee TEXT NOT NULL DEFAULT '',
                 note TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL DEFAULT 'open',
                 follow_up_at TEXT NOT NULL DEFAULT '',
                 updated_at TEXT NOT NULL,
                 PRIMARY KEY (account_id, dialog_id)
             );
             CREATE INDEX IF NOT EXISTS idx_dialog_notes_updated ON dialog_notes(updated_at);

             CREATE TABLE IF NOT EXISTS proxy_pool (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL DEFAULT '',
                 proxy_type TEXT NOT NULL DEFAULT 'socks5',
                 addr TEXT NOT NULL,
                 port INTEGER NOT NULL,
                 username TEXT NOT NULL DEFAULT '',
                 password TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL DEFAULT 'untested',
                 latency_ms INTEGER NOT NULL DEFAULT 0,
                 last_checked_at TEXT NOT NULL DEFAULT '',
                 last_error TEXT NOT NULL DEFAULT '',
                 note TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_proxy_pool_status ON proxy_pool(status);

             CREATE TABLE IF NOT EXISTS account_daily_quotas (
                 account_id TEXT NOT NULL,
                 day TEXT NOT NULL,
                 direct_sent INTEGER NOT NULL DEFAULT 0,
                 broadcast_sent INTEGER NOT NULL DEFAULT 0,
                 group_joins INTEGER NOT NULL DEFAULT 0,
                 group_invites INTEGER NOT NULL DEFAULT 0,
                 updated_at TEXT NOT NULL,
                 PRIMARY KEY (account_id, day)
             );
             CREATE INDEX IF NOT EXISTS idx_daily_quotas_day ON account_daily_quotas(day);

             CREATE TABLE IF NOT EXISTS knowledge_base (
                 id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 category TEXT NOT NULL DEFAULT '',
                 keywords_json TEXT NOT NULL DEFAULT '[]',
                 content TEXT NOT NULL DEFAULT '',
                 always_include INTEGER NOT NULL DEFAULT 0,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 priority INTEGER NOT NULL DEFAULT 10,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_kb_priority ON knowledge_base(priority);

             CREATE TABLE IF NOT EXISTS api_keys (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 key_prefix TEXT NOT NULL,
                 key_hash TEXT NOT NULL UNIQUE,
                 role TEXT NOT NULL DEFAULT 'operator',
                 allowed_tags_json TEXT NOT NULL DEFAULT '[]',
                 enabled INTEGER NOT NULL DEFAULT 1,
                 last_used_at TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_api_keys_hash ON api_keys(key_hash);
             ",
        )?;

        // 幂等补齐高频查询索引（与 MySQL 引擎索引保持一致，避免大数据量下全表扫描）
        let _ = conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_accounts_phone ON accounts(phone);
             CREATE INDEX IF NOT EXISTS idx_accounts_created ON accounts(created_at);
             CREATE INDEX IF NOT EXISTS idx_tasks_created ON tasks(created_at);
             CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks(status);
             CREATE INDEX IF NOT EXISTS idx_auto_reply_priority ON auto_reply_rules(priority);
             CREATE UNIQUE INDEX IF NOT EXISTS uk_panel_users_username_lower ON panel_users(lower(username));",
        );

        // 幂等列迁移：为已有 accounts / panel_users / auto_reply_rules 表补齐新增字段（旧库平滑升级）
        let _ = conn.execute(
            "ALTER TABLE accounts ADD COLUMN tags_json TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE accounts ADD COLUMN restriction_until TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE panel_users ADD COLUMN token_version INTEGER NOT NULL DEFAULT 1",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE panel_users ADD COLUMN allowed_tags_json TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN parse_mode TEXT NOT NULL DEFAULT 'plain'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN ai_enabled INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN ai_prompt TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN file_path TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN no_webpage INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN auto_lead_tag TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN auto_lead_status TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN auto_assign_to TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN scene TEXT NOT NULL DEFAULT 'all'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN account_tags_json TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE auto_reply_rules ADD COLUMN kb_categories_json TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE account_daily_quotas ADD COLUMN group_invites INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE lead_pool ADD COLUMN status TEXT NOT NULL DEFAULT 'new'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE lead_pool ADD COLUMN last_variant TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE dialog_notes ADD COLUMN follow_up_at TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE lead_pool ADD COLUMN note TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE lead_pool ADD COLUMN follow_up_count INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE lead_pool ADD COLUMN last_contacted_at TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_lead_pool_status ON lead_pool(status)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_lead_pool_premium ON lead_pool(is_premium)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_dialog_notes_follow_up ON dialog_notes(follow_up_at)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_dialog_notes_assignee ON dialog_notes(assignee)",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE api_keys ADD COLUMN allowed_tags_json TEXT NOT NULL DEFAULT '[]'",
            [],
        );

        // Crash recovery on startup: atomically mark interrupted tasks and uncertain in-flight items
        let now = now_str();
        {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE task_items
                 SET state = '结果未知',
                     note = '任务中断时未收到确认，请核实；不会自动重做此项',
                     updated_at = ?1
                 WHERE state IN ('发送中', '执行中', '加入中')
                   AND task_id IN (SELECT id FROM tasks WHERE status IN ('执行中', '正在停止'))",
                params![&now],
            )?;
            // 连接/准备阶段尚未发起实际发送的明细重置为「未完成」，避免永久卡在「准备中」并支持安全续跑
            tx.execute(
                "UPDATE task_items
                 SET state = '未完成',
                     note = '任务中断时仍处于连接准备阶段，尚未发送，可安全续跑',
                     updated_at = ?1
                 WHERE state = '准备中'
                   AND task_id IN (SELECT id FROM tasks WHERE status IN ('执行中', '正在停止'))",
                params![&now],
            )?;
            tx.execute(
                "UPDATE tasks
                 SET status = '已中断，待继续',
                     countdown = '',
                     updated_at = ?1
                 WHERE status IN ('执行中', '正在停止')",
                params![&now],
            )?;
            tx.commit()?;
        }

        ensure_private_sqlite_file(&dedup_db_path);
        let dedup = Connection::open(&dedup_db_path)?;
        dedup.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-8000;
             PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS recipients (
                 user_id INTEGER PRIMARY KEY,
                 status TEXT NOT NULL,
                 sender_id INTEGER NOT NULL,
                 updated TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_recipients_updated ON recipients(updated);
             CREATE INDEX IF NOT EXISTS idx_recipients_status ON recipients(status);",
        )?;

        if logs_path.is_file() {
            tighten_private_file_permissions(&logs_path);
        }

        Ok(Self {
            db: Mutex::new(conn),
            dedup_db: Mutex::new(dedup),
            db_path,
            dedup_db_path,
            logs_path,
            logs_lock: Mutex::new(()),
        })
    }

    /// Non-destructively read existing local SQLite & JSONL files for migration into MySQL.
    pub fn read_snapshot(
        db_path: &Path,
        dedup_db_path: &Path,
        logs_path: &Path,
    ) -> AppResult<SqliteSnapshot> {
        let mut snap = SqliteSnapshot {
            app_settings: None,
            admin_password_hash: None,
            admin_token_version: None,
            accounts: Vec::new(),
            joined_groups_caches: Vec::new(),
            templates: Vec::new(),
            target_presets: Vec::new(),
            scheduled_jobs: Vec::new(),
            auto_reply_rules: Vec::new(),
            panel_users: Vec::new(),
            tasks: Vec::new(),
            task_items: Vec::new(),
            dedup_entries: Vec::new(),
            logs: Vec::new(),
            daily_quotas: Vec::new(),
            lead_pool: Vec::new(),
            dialog_notes: Vec::new(),
            proxy_pool: Vec::new(),
            knowledge_base: Vec::new(),
            api_keys: Vec::new(),
            relay_presets: Vec::new(),
            group_annotations: Vec::new(),
            account_roles: Vec::new(),
            role_digest_seen: HashMap::new(),
            role_engage_memory: HashMap::new(),
            engage_write_block: HashMap::new(),
            role_invite_ledger: HashMap::new(),
            role_digest_drafts: Vec::new(),
            warmup_runs: HashMap::new(),
            auto_reply_rule_stats: HashMap::new(),
            auto_reply_cooldowns: Vec::new(),
            pending_auto_deletes: Vec::new(),
            pending_bot_auto_deletes: Vec::new(),
            managed_bots: Vec::new(),
            bot_subscribers: Vec::new(),
            bot_chat_messages: Vec::new(),
            lead_timeline: HashMap::new(),
            auto_reply_unmatched: Vec::new(),
            relay_source_health: Vec::new(),
            role_source_health: HashMap::new(),
            scheduled_job_fail_streaks: HashMap::new(),
            proxy_patrol_last_summary: None,
            omni_inboxes: Vec::new(),
            omni_contacts: Vec::new(),
            omni_contact_inboxes: Vec::new(),
            omni_conversations: Vec::new(),
            omni_messages: Vec::new(),
            omni_macros: Vec::new(),
            phone_resolve_results: HashMap::new(),
        };

        if db_path.is_file() {
            let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            // 显式探针校验文件确为有效 SQLite 数据库（open_with_flags 延迟打开，避免损坏文件静默返回空快照）
            let _: i64 =
                conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))?;

            let table_exists = |name: &str| -> bool {
                conn.query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
                    params![name],
                    |_| Ok(true),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or(false)
            };

            if table_exists("settings") {
                if let Ok(Some(val)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'app_settings'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(s) = serde_json::from_str::<AppSettings>(&val) {
                        snap.app_settings = Some(s);
                    }
                }
                if let Ok(Some(val)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'admin_password_hash'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if !val.trim().is_empty() {
                        snap.admin_password_hash = Some(val);
                    }
                }
                if let Ok(Some(val)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'auth_token_version'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(ver) = val.trim().parse::<i64>() {
                        if ver >= 1 {
                            snap.admin_token_version = Some(ver);
                        }
                    }
                }
            }

            if table_exists("accounts") {
                let cols: std::collections::HashSet<String> = conn
                    .prepare("PRAGMA table_info(accounts)")
                    .ok()
                    .and_then(|mut s| {
                        s.query_map([], |r| r.get::<_, String>(1))
                            .ok()
                            .map(|it| it.flatten().collect())
                    })
                    .unwrap_or_default();
                let tags_expr = if cols.contains("tags_json") {
                    "COALESCE(tags_json, '[]')"
                } else {
                    "'[]'"
                };
                let until_expr = if cols.contains("restriction_until") {
                    "COALESCE(restriction_until, '')"
                } else {
                    "''"
                };
                let sql = format!(
                    "SELECT id, session_path, json_path, phone, fingerprint, name, username, status, about,
                            restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                            connection_json, remark, is_master, created_at, updated_at, {tags_expr}, {until_expr}
                     FROM accounts ORDER BY created_at ASC"
                );
                let mut stmt = conn.prepare(&sql)?;
                for row in stmt.query_map([], map_account_row)? {
                    snap.accounts.push(row?);
                }
            }

            if table_exists("auto_reply_rules") {
                let ar_cols: Vec<String> = conn
                    .prepare("PRAGMA table_info(auto_reply_rules)")
                    .ok()
                    .and_then(|mut s| {
                        s.query_map([], |r| r.get::<_, String>(1))
                            .ok()
                            .map(|it| it.flatten().collect())
                    })
                    .unwrap_or_default();
                let pm_expr = if ar_cols.iter().any(|c| c == "parse_mode") {
                    "COALESCE(parse_mode, 'plain')"
                } else {
                    "'plain'"
                };
                let ai_en_expr = if ar_cols.iter().any(|c| c == "ai_enabled") {
                    "COALESCE(ai_enabled, 0)"
                } else {
                    "0"
                };
                let ai_pr_expr = if ar_cols.iter().any(|c| c == "ai_prompt") {
                    "COALESCE(ai_prompt, '')"
                } else {
                    "''"
                };
                let fp_expr = if ar_cols.iter().any(|c| c == "file_path") {
                    "file_path"
                } else {
                    "NULL"
                };
                let nwp_expr = if ar_cols.iter().any(|c| c == "no_webpage") {
                    "COALESCE(no_webpage, 0)"
                } else {
                    "0"
                };
                let alt_expr = if ar_cols.iter().any(|c| c == "auto_lead_tag") {
                    "COALESCE(auto_lead_tag, '')"
                } else {
                    "''"
                };
                let als_expr = if ar_cols.iter().any(|c| c == "auto_lead_status") {
                    "COALESCE(auto_lead_status, '')"
                } else {
                    "''"
                };
                let aas_expr = if ar_cols.iter().any(|c| c == "auto_assign_to") {
                    "COALESCE(auto_assign_to, '')"
                } else {
                    "''"
                };
                let sc_expr = if ar_cols.iter().any(|c| c == "scene") {
                    "COALESCE(scene, 'all')"
                } else {
                    "'all'"
                };
                let at_expr = if ar_cols.iter().any(|c| c == "account_tags_json") {
                    "COALESCE(account_tags_json, '[]')"
                } else {
                    "'[]'"
                };
                let kbc_expr = if ar_cols.iter().any(|c| c == "kb_categories_json") {
                    "COALESCE(kb_categories_json, '[]')"
                } else {
                    "'[]'"
                };
                let sql = format!(
                    "SELECT id, name, enabled, priority, match_mode, keywords_json, exclude_keywords_json,
                            reply_text, image_path, notify_on_hit, cooldown_minutes, created_at, updated_at,
                            {pm_expr}, {ai_en_expr}, {ai_pr_expr}, {fp_expr}, {nwp_expr},
                            {alt_expr}, {als_expr}, {aas_expr}, {sc_expr}, {at_expr}, {kbc_expr}
                     FROM auto_reply_rules ORDER BY priority ASC, updated_at DESC"
                );
                let mut stmt = conn.prepare(&sql)?;
                for row in stmt.query_map([], map_auto_reply_rule_row)? {
                    snap.auto_reply_rules.push(row?);
                }
            }

            if table_exists("panel_users") {
                let pu_cols: std::collections::HashSet<String> = conn
                    .prepare("PRAGMA table_info(panel_users)")
                    .ok()
                    .and_then(|mut s| {
                        s.query_map([], |r| r.get::<_, String>(1))
                            .ok()
                            .map(|it| it.flatten().collect())
                    })
                    .unwrap_or_default();
                let tv_expr = if pu_cols.contains("token_version") {
                    "COALESCE(token_version, 1)"
                } else {
                    "1"
                };
                let tags_expr = if pu_cols.contains("allowed_tags_json") {
                    "COALESCE(allowed_tags_json, '[]')"
                } else {
                    "'[]'"
                };
                let sql = format!(
                    "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at, {tv_expr}, {tags_expr}
                     FROM panel_users ORDER BY created_at ASC"
                );
                let mut stmt = conn.prepare(&sql)?;
                for row in stmt.query_map([], map_panel_user_row)? {
                    snap.panel_users.push(row?);
                }
            }

            if table_exists("joined_groups_cache") {
                let mut stmt = conn.prepare(
                    "SELECT account_id, fetched_at, complete, note, groups_json FROM joined_groups_cache",
                )?;
                let rows = stmt.query_map([], |r| {
                    let account_id: String = r.get(0)?;
                    let fetched_at: String = r.get(1)?;
                    let complete: i32 = r.get(2)?;
                    let note: String = r.get(3)?;
                    let groups_json: String = r.get(4)?;
                    let groups: Vec<JoinedGroupInfo> =
                        serde_json::from_str(&groups_json).unwrap_or_default();
                    Ok((account_id, fetched_at, complete != 0, note, groups))
                })?;
                for row in rows {
                    snap.joined_groups_caches.push(row?);
                }
            }

            if table_exists("message_templates") {
                let mut stmt = conn.prepare(
                    "SELECT id, name, category, content, created_at, updated_at FROM message_templates",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok(MessageTemplate {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        category: r.get(2)?,
                        content: r.get(3)?,
                        created_at: r.get(4)?,
                        updated_at: r.get(5)?,
                    })
                })?;
                for row in rows {
                    snap.templates.push(row?);
                }
            }

            if table_exists("target_presets") {
                let mut stmt = conn.prepare(
                    "SELECT id, name, targets_json, created_at, updated_at FROM target_presets",
                )?;
                let rows = stmt.query_map([], |r| {
                    let tj: String = r.get(2)?;
                    let targets: Vec<BroadcastTarget> =
                        serde_json::from_str(&tj).unwrap_or_default();
                    Ok(TargetPreset {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        targets,
                        created_at: r.get(3)?,
                        updated_at: r.get(4)?,
                    })
                })?;
                for row in rows {
                    snap.target_presets.push(row?);
                }
            }

            if table_exists("scheduled_jobs") {
                let mut stmt = conn.prepare(
                    "SELECT id, name, job_type, schedule_kind, run_at, daily_time, enabled,
                            payload_json, last_run_at, last_status, created_at, updated_at
                     FROM scheduled_jobs",
                )?;
                for row in stmt.query_map([], map_scheduled_job_row)? {
                    snap.scheduled_jobs.push(row?);
                }
            }

            if table_exists("tasks") {
                let mut stmt = conn.prepare(
                    "SELECT id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                            total, processed, succeeded, failed, skipped, config_json, stats_json
                     FROM tasks ORDER BY created_at ASC",
                )?;
                for row in stmt.query_map([], map_task_row)? {
                    snap.tasks.push(row?);
                }
            }

            if table_exists("task_items") {
                let mut stmt = conn.prepare(
                    "SELECT task_id, item_key, seq, account_label, target_label, state, note, updated_at
                     FROM task_items ORDER BY task_id ASC, seq ASC",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok(TaskItemRecord {
                        task_id: r.get(0)?,
                        item_key: r.get(1)?,
                        seq: r.get(2)?,
                        account_label: r.get(3)?,
                        target_label: r.get(4)?,
                        state: r.get(5)?,
                        note: r.get(6)?,
                        updated_at: r.get(7)?,
                    })
                })?;
                for row in rows {
                    snap.task_items.push(row?);
                }
            }

            if table_exists("account_daily_quotas") {
                let has_invites_col = conn
                    .prepare("PRAGMA table_info(account_daily_quotas)")
                    .ok()
                    .and_then(|mut s| {
                        s.query_map([], |r| r.get::<_, String>(1))
                            .ok()
                            .map(|it| it.flatten().any(|c| c == "group_invites"))
                    })
                    .unwrap_or(false);
                let sql = if has_invites_col {
                    "SELECT account_id, day, direct_sent, broadcast_sent, group_joins, COALESCE(group_invites, 0), updated_at
                     FROM account_daily_quotas ORDER BY day DESC"
                } else {
                    "SELECT account_id, day, direct_sent, broadcast_sent, group_joins, 0, updated_at
                     FROM account_daily_quotas ORDER BY day DESC"
                };
                let mut stmt = conn.prepare(sql)?;
                let rows = stmt.query_map([], |r| {
                    Ok(DailyQuotaRow {
                        account_id: r.get(0)?,
                        day: r.get(1)?,
                        direct_sent: r.get::<_, i64>(2)?.max(0) as usize,
                        broadcast_sent: r.get::<_, i64>(3)?.max(0) as usize,
                        group_joins: r.get::<_, i64>(4)?.max(0) as usize,
                        group_invites: r.get::<_, i64>(5)?.max(0) as usize,
                        updated_at: r.get(6)?,
                    })
                })?;
                for row in rows {
                    snap.daily_quotas.push(row?);
                }
            }

            if table_exists("lead_pool") {
                let mut has_crm_cols = false;
                let mut has_followup_cols = false;
                let mut has_variant_col = false;
                if let Ok(mut p) = conn.prepare("PRAGMA table_info(lead_pool)") {
                    if let Ok(cols) = p.query_map([], |r| r.get::<_, String>(1)) {
                        for c in cols.flatten() {
                            if c == "status" {
                                has_crm_cols = true;
                            } else if c == "last_contacted_at" {
                                has_followup_cols = true;
                            } else if c == "last_variant" {
                                has_variant_col = true;
                            }
                        }
                    }
                }
                let sql = if has_crm_cols && has_followup_cols && has_variant_col {
                    "SELECT user_id, username, name, phone, source_group, source, last_seen_label,
                            is_premium, tag, status, note, created_at, updated_at,
                            COALESCE(follow_up_count, 0), COALESCE(last_contacted_at, ''), COALESCE(last_variant, '')
                     FROM lead_pool ORDER BY updated_at DESC"
                } else if has_crm_cols && has_followup_cols {
                    "SELECT user_id, username, name, phone, source_group, source, last_seen_label,
                            is_premium, tag, status, note, created_at, updated_at,
                            COALESCE(follow_up_count, 0), COALESCE(last_contacted_at, ''), ''
                     FROM lead_pool ORDER BY updated_at DESC"
                } else if has_crm_cols {
                    "SELECT user_id, username, name, phone, source_group, source, last_seen_label,
                            is_premium, tag, status, note, created_at, updated_at, 0, '', ''
                     FROM lead_pool ORDER BY updated_at DESC"
                } else {
                    "SELECT user_id, username, name, phone, source_group, source, last_seen_label,
                            is_premium, tag, 'new', '', created_at, updated_at, 0, '', ''
                     FROM lead_pool ORDER BY updated_at DESC"
                };
                let mut stmt = conn.prepare(sql)?;
                for row in stmt.query_map([], map_lead_pool_row)? {
                    snap.lead_pool.push(row?);
                }
            }

            if table_exists("dialog_notes") {
                let has_follow_up = conn
                    .prepare("SELECT follow_up_at FROM dialog_notes LIMIT 1")
                    .is_ok();
                let sql = if has_follow_up {
                    "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
                     FROM dialog_notes ORDER BY updated_at DESC"
                } else {
                    "SELECT account_id, dialog_id, assignee, note, status, '', updated_at
                     FROM dialog_notes ORDER BY updated_at DESC"
                };
                let mut stmt = conn.prepare(sql)?;
                for row in stmt.query_map([], |r| {
                    Ok(DialogNoteRecord {
                        account_id: r.get(0)?,
                        dialog_id: r.get(1)?,
                        assignee: r.get(2)?,
                        note: r.get(3)?,
                        status: r.get(4)?,
                        follow_up_at: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        updated_at: r.get(6)?,
                    })
                })? {
                    snap.dialog_notes.push(row?);
                }
            }

            if table_exists("proxy_pool") {
                let mut stmt = conn.prepare(
                    "SELECT id, name, proxy_type, addr, port, username, password,
                            status, latency_ms, last_checked_at, last_error, note, created_at, updated_at
                     FROM proxy_pool ORDER BY created_at DESC",
                )?;
                for row in stmt.query_map([], map_proxy_pool_row)? {
                    snap.proxy_pool.push(row?);
                }
            }

            if table_exists("knowledge_base") {
                let mut stmt = conn.prepare(
                    "SELECT id, title, category, keywords_json, content, always_include, enabled, priority, created_at, updated_at
                     FROM knowledge_base ORDER BY priority ASC, updated_at DESC",
                )?;
                for row in stmt.query_map([], map_kb_row)? {
                    snap.knowledge_base.push(row?);
                }
            }

            if table_exists("api_keys") {
                let ak_cols: std::collections::HashSet<String> = conn
                    .prepare("PRAGMA table_info(api_keys)")
                    .ok()
                    .and_then(|mut s| {
                        s.query_map([], |r| r.get::<_, String>(1))
                            .ok()
                            .map(|it| it.flatten().collect())
                    })
                    .unwrap_or_default();
                let tags_expr = if ak_cols.contains("allowed_tags_json") {
                    "COALESCE(allowed_tags_json, '[]')"
                } else {
                    "'[]'"
                };
                let sql = format!(
                    "SELECT id, name, key_prefix, key_hash, role, {tags_expr}, enabled, last_used_at, created_at
                     FROM api_keys ORDER BY created_at DESC"
                );
                let mut stmt = conn.prepare(&sql)?;
                for row in stmt.query_map([], map_api_key_row)? {
                    snap.api_keys.push(row?);
                }
            }

            if table_exists("auto_reply_cooldowns") {
                let mut stmt = conn.prepare(
                    "SELECT account_id, user_id, rule_id, last_replied_at_ts FROM auto_reply_cooldowns",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?;
                for row in rows {
                    snap.auto_reply_cooldowns.push(row?);
                }
            }

            if table_exists("settings") {
                if let Ok(Some(raw_presets)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'relay_presets_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<Vec<crate::models::RelayPreset>>(&raw_presets) {
                        snap.relay_presets = list;
                    }
                }
                if let Ok(Some(raw_ann)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'group_annotations_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<Vec<crate::models::GroupAnnotation>>(&raw_ann) {
                        snap.group_annotations = list;
                    }
                }
                if let Ok(Some(raw_roles)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'account_roles_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<Vec<crate::models::AccountRoleProfile>>(&raw_roles) {
                        snap.account_roles = list;
                    }
                }
                if let Ok(Some(raw_seen)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'role_digest_seen_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) =
                        serde_json::from_str::<HashMap<String, Vec<(String, i64)>>>(&raw_seen)
                    {
                        snap.role_digest_seen = map;
                    }
                }
                if let Ok(Some(raw_eng)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'role_engage_memory_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) = serde_json::from_str::<
                        HashMap<String, Vec<(String, i64, String)>>,
                    >(&raw_eng)
                    {
                        snap.role_engage_memory = map;
                    }
                }
                if let Ok(Some(raw_wb)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'engage_write_block_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) =
                        serde_json::from_str::<HashMap<String, (i64, String)>>(&raw_wb)
                    {
                        snap.engage_write_block = map;
                    }
                }
                if let Ok(Some(raw_sj)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'scheduled_job_fail_streaks_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) = serde_json::from_str::<HashMap<String, u32>>(&raw_sj) {
                        snap.scheduled_job_fail_streaks = map;
                    }
                }
                if let Ok(Some(raw_rsh)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'role_source_health_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) = serde_json::from_str::<
                        HashMap<String, Vec<crate::models::RoleSourceHealthRecord>>,
                    >(&raw_rsh)
                    {
                        snap.role_source_health = map;
                    }
                }
                if let Ok(Some(raw_pp)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'proxy_patrol_last_summary_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_pp) {
                        if val.is_object() {
                            snap.proxy_patrol_last_summary = Some(val);
                        }
                    }
                }
                if let Ok(Some(raw_inv)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'role_invite_ledger_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) =
                        serde_json::from_str::<HashMap<String, Vec<(String, i64)>>>(&raw_inv)
                    {
                        snap.role_invite_ledger = map;
                    }
                }
                if let Ok(Some(raw_drafts)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'role_digest_drafts_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) =
                        serde_json::from_str::<Vec<crate::models::RoleDigestDraft>>(&raw_drafts)
                    {
                        snap.role_digest_drafts = list;
                    }
                }
                if let Ok(Some(raw_bots)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'managed_bots_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) =
                        serde_json::from_str::<Vec<crate::models::ManagedBotRecord>>(&raw_bots)
                    {
                        snap.managed_bots = list;
                    }
                }
                if let Ok(Some(raw_bcm)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'bot_chat_messages_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) =
                        serde_json::from_str::<Vec<crate::models::BotChatMessageRecord>>(&raw_bcm)
                    {
                        snap.bot_chat_messages = list;
                    }
                }
                if let Ok(Some(raw_ltl)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'lead_timeline_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) =
                        serde_json::from_str::<HashMap<i64, Vec<crate::models::LeadTimelineEvent>>>(
                            &raw_ltl,
                        )
                    {
                        snap.lead_timeline = map;
                    }
                }
                if let Ok(Some(raw)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'omni_inboxes_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<Vec<crate::models::OmniInbox>>(&raw) {
                        snap.omni_inboxes = list;
                    }
                }
                if let Ok(Some(raw)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'omni_contacts_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<Vec<crate::models::OmniContact>>(&raw)
                    {
                        snap.omni_contacts = list;
                    }
                }
                if let Ok(Some(raw)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'omni_contact_inboxes_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) =
                        serde_json::from_str::<Vec<crate::models::OmniContactInbox>>(&raw)
                    {
                        snap.omni_contact_inboxes = list;
                    }
                }
                if let Ok(Some(raw)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'omni_conversations_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) =
                        serde_json::from_str::<Vec<crate::models::OmniConversation>>(&raw)
                    {
                        snap.omni_conversations = list;
                    }
                }
                if let Ok(Some(raw)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'omni_messages_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<Vec<crate::models::OmniMessage>>(&raw)
                    {
                        snap.omni_messages = list;
                    }
                }
                if let Ok(Some(raw)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'omni_macros_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<Vec<crate::models::OmniMacro>>(&raw) {
                        snap.omni_macros = list;
                    }
                }
                if let Ok(Some(raw)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'phone_resolve_results_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) = serde_json::from_str::<
                        HashMap<String, Vec<crate::models::PhoneResolveResultRecord>>,
                    >(&raw)
                    {
                        snap.phone_resolve_results = map;
                    }
                }
                if let Ok(Some(raw_unm)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'auto_reply_unmatched_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<
                        Vec<crate::models::AutoReplyUnmatchedEntry>,
                    >(&raw_unm)
                    {
                        snap.auto_reply_unmatched = list;
                    }
                }
                if let Ok(Some(raw_rsh)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'relay_source_health_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<
                        Vec<crate::models::RelaySourceHealthRecord>,
                    >(&raw_rsh)
                    {
                        snap.relay_source_health = list;
                    }
                }
                if let Ok(Some(raw_subs)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'bot_subscribers_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) =
                        serde_json::from_str::<Vec<crate::models::BotSubscriberRecord>>(&raw_subs)
                    {
                        snap.bot_subscribers = list;
                    }
                }
                if let Ok(Some(raw_wu)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'account_warmup_runs_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) = serde_json::from_str::<HashMap<String, u32>>(&raw_wu) {
                        snap.warmup_runs = map;
                    }
                }
                if let Ok(Some(raw_ar)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'auto_reply_rule_stats_json'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(map) = serde_json::from_str::<
                        HashMap<String, crate::models::AutoReplyRuleHitStats>,
                    >(&raw_ar)
                    {
                        snap.auto_reply_rule_stats = map;
                    }
                }
                if let Ok(Some(raw_del)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = ?1",
                        params![crate::scheduler::PENDING_AUTO_DELETES_META_KEY],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) =
                        serde_json::from_str::<Vec<crate::scheduler::PendingAutoDelete>>(&raw_del)
                    {
                        snap.pending_auto_deletes = list;
                    }
                }
                if let Ok(Some(raw_bdel)) = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = ?1",
                        params![crate::scheduler::PENDING_BOT_AUTO_DELETES_META_KEY],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    if let Ok(list) = serde_json::from_str::<
                        Vec<crate::scheduler::PendingBotAutoDelete>,
                    >(&raw_bdel)
                    {
                        snap.pending_bot_auto_deletes = list;
                    }
                }
            }
        }

        if dedup_db_path.is_file() {
            let conn =
                Connection::open_with_flags(dedup_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            // 显式探针校验防重库确为有效 SQLite 数据库，避免仅含损坏防重库的备份静默成功返回空账本
            let _: i64 =
                conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))?;
            let has_recipients = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='recipients'",
                    [],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if has_recipients {
                let mut stmt = conn.prepare(
                    "SELECT user_id, status, sender_id, updated FROM recipients ORDER BY updated ASC",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok(DedupEntry {
                        user_id: r.get(0)?,
                        status: r.get(1)?,
                        sender_id: r.get(2)?,
                        updated: r.get(3)?,
                    })
                })?;
                for row in rows {
                    snap.dedup_entries.push(row?);
                }
            }
        }

        if logs_path.is_file() {
            if let Ok(file) = File::open(logs_path) {
                let _ = read_jsonl_lines_lossy(file, |trimmed| {
                    if let Ok(entry) = serde_json::from_str::<LogEntry>(trimmed) {
                        snap.logs.push(entry);
                    }
                });
            }
        }

        Ok(snap)
    }

    // ---------- Settings ----------

    pub fn get_settings(&self) -> AppResult<AppSettings> {
        let conn = self.db_conn();
        let val: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'app_settings'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match val {
            Some(s) => Ok(serde_json::from_str(&s).unwrap_or_default()),
            None => Ok(AppSettings::default()),
        }
    }

    pub fn save_settings(&self, settings: &AppSettings) -> AppResult<()> {
        let mut to_save = settings.clone();
        if !to_save.save_proxy_password {
            to_save.proxy_pass.clear();
        }
        let json = serde_json::to_string(&to_save).unwrap_or_else(|_| "{}".into());
        let conn = self.db_conn();
        conn.execute(
            "INSERT OR REPLACE INTO settings(key, value) VALUES('app_settings', ?1)",
            params![json],
        )?;
        Ok(())
    }

    pub fn get_admin_password_hash(&self) -> AppResult<Option<String>> {
        let conn = self.db_conn();
        let val: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'admin_password_hash'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(val.filter(|s| !s.trim().is_empty()))
    }

    pub fn set_admin_password_hash(&self, hash: &str) -> AppResult<()> {
        let conn = self.db_conn();
        conn.execute(
            "INSERT OR REPLACE INTO settings(key, value) VALUES('admin_password_hash', ?1)",
            params![hash],
        )?;
        Ok(())
    }

    // ---------- Message Templates ----------

    pub fn list_templates(&self) -> AppResult<Vec<MessageTemplate>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, category, content, created_at, updated_at
             FROM message_templates
             ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(MessageTemplate {
                id: r.get(0)?,
                name: r.get(1)?,
                category: r.get(2)?,
                content: r.get(3)?,
                created_at: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_template(&self, tpl: &MessageTemplate) -> AppResult<()> {
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO message_templates (id, name, category, content, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               category = excluded.category,
               content = excluded.content,
               updated_at = excluded.updated_at",
            params![
                tpl.id,
                tpl.name,
                tpl.category,
                tpl.content,
                tpl.created_at,
                tpl.updated_at
            ],
        )?;
        Ok(())
    }

    pub fn delete_template(&self, id: &str) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute("DELETE FROM message_templates WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---------- Target Presets ----------

    pub fn list_target_presets(&self) -> AppResult<Vec<TargetPreset>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, targets_json, created_at, updated_at
             FROM target_presets ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            let tj: String = r.get(2)?;
            let targets: Vec<BroadcastTarget> = serde_json::from_str(&tj).unwrap_or_default();
            Ok(TargetPreset {
                id: r.get(0)?,
                name: r.get(1)?,
                targets,
                created_at: r.get(3)?,
                updated_at: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_target_preset(&self, preset: &TargetPreset) -> AppResult<()> {
        let tj = serde_json::to_string(&preset.targets).unwrap_or_else(|_| "[]".into());
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO target_presets (id, name, targets_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               targets_json = excluded.targets_json,
               updated_at = excluded.updated_at",
            params![
                preset.id,
                preset.name,
                tj,
                preset.created_at,
                preset.updated_at
            ],
        )?;
        Ok(())
    }

    pub fn delete_target_preset(&self, id: &str) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute("DELETE FROM target_presets WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---------- Scheduled Jobs ----------

    pub fn list_scheduled_jobs(&self) -> AppResult<Vec<ScheduledJob>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, job_type, schedule_kind, run_at, daily_time, enabled,
                    payload_json, last_run_at, last_status, created_at, updated_at
             FROM scheduled_jobs ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], map_scheduled_job_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_scheduled_job(&self, id: &str) -> AppResult<Option<ScheduledJob>> {
        let conn = self.db_conn();
        let row = conn
            .query_row(
                "SELECT id, name, job_type, schedule_kind, run_at, daily_time, enabled,
                        payload_json, last_run_at, last_status, created_at, updated_at
                 FROM scheduled_jobs WHERE id = ?1",
                params![id],
                map_scheduled_job_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_scheduled_job(&self, job: &ScheduledJob) -> AppResult<()> {
        let pj = serde_json::to_string(&job.payload).unwrap_or_else(|_| "{}".into());
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO scheduled_jobs (
                id, name, job_type, schedule_kind, run_at, daily_time, enabled,
                payload_json, last_run_at, last_status, created_at, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                job_type = excluded.job_type,
                schedule_kind = excluded.schedule_kind,
                run_at = excluded.run_at,
                daily_time = excluded.daily_time,
                enabled = excluded.enabled,
                payload_json = excluded.payload_json,
                last_run_at = excluded.last_run_at,
                last_status = excluded.last_status,
                updated_at = excluded.updated_at",
            params![
                job.id,
                job.name,
                job.job_type,
                job.schedule_kind,
                job.run_at,
                job.daily_time,
                if job.enabled { 1 } else { 0 },
                pj,
                job.last_run_at,
                job.last_status,
                job.created_at,
                job.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn delete_scheduled_job(&self, id: &str) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute("DELETE FROM scheduled_jobs WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    /// 原子仅切换定时计划启停状态，避免全行覆盖回滚调度器并发写入的 `last_run_at`/`last_status` 或复活已删除计划。
    pub fn set_scheduled_job_enabled(
        &self,
        id: &str,
        enabled: bool,
        updated_at: &str,
    ) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute(
            "UPDATE scheduled_jobs SET enabled = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, if enabled { 1 } else { 0 }, updated_at],
        )?;
        Ok(n > 0)
    }

    pub fn mark_scheduled_job_ran(
        &self,
        id: &str,
        last_run_at: &str,
        last_status: &str,
        disable_after: bool,
    ) -> AppResult<()> {
        let conn = self.db_conn();
        if disable_after {
            conn.execute(
                "UPDATE scheduled_jobs SET last_run_at=?2, last_status=?3, enabled=0, updated_at=?4 WHERE id=?1",
                params![id, last_run_at, last_status, now_str()],
            )?;
        } else {
            conn.execute(
                "UPDATE scheduled_jobs SET last_run_at=?2, last_status=?3, updated_at=?4 WHERE id=?1",
                params![id, last_run_at, last_status, now_str()],
            )?;
        }
        Ok(())
    }

    /// 仅定向更新定时计划的 `last_status` 与 `updated_at`（用于手动试跑，绝不覆盖并发自动调度写入的 `last_run_at` 或 `enabled`）。
    pub fn update_scheduled_job_last_status(
        &self,
        id: &str,
        last_status: &str,
        updated_at: &str,
    ) -> AppResult<()> {
        let conn = self.db_conn();
        conn.execute(
            "UPDATE scheduled_jobs SET last_status = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, last_status, updated_at],
        )?;
        Ok(())
    }

    // ---------- Accounts ----------

    pub fn list_accounts(&self) -> AppResult<Vec<AccountRecord>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, session_path, json_path, phone, fingerprint, name, username, status, about,
                    restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                    connection_json, remark, is_master, created_at, updated_at, COALESCE(tags_json, '[]'),
                    COALESCE(restriction_until, '')
             FROM accounts
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], map_account_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_account(&self, id: &str) -> AppResult<Option<AccountRecord>> {
        let conn = self.db_conn();
        let res = conn
            .query_row(
                "SELECT id, session_path, json_path, phone, fingerprint, name, username, status, about,
                        restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                        connection_json, remark, is_master, created_at, updated_at, COALESCE(tags_json, '[]'),
                        COALESCE(restriction_until, '')
                 FROM accounts WHERE id = ?1",
                params![id],
                map_account_row,
            )
            .optional()?;
        Ok(res)
    }

    pub fn find_account_by_phone_or_path(
        &self,
        phone: &str,
        session_path: &str,
    ) -> AppResult<Option<AccountRecord>> {
        let conn = self.db_conn();
        let res = conn
            .query_row(
                "SELECT id, session_path, json_path, phone, fingerprint, name, username, status, about,
                        restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                        connection_json, remark, is_master, created_at, updated_at, COALESCE(tags_json, '[]'),
                        COALESCE(restriction_until, '')
                 FROM accounts WHERE session_path = ?1 OR (phone != '' AND phone = ?2) LIMIT 1",
                params![session_path, phone],
                map_account_row,
            )
            .optional()?;
        Ok(res)
    }

    pub fn upsert_account(&self, acc: &AccountRecord) -> AppResult<()> {
        let conn_json =
            serde_json::to_string(&acc.connection).unwrap_or_else(|_| r#"{"mode":"global"}"#.into());
        let tags_json = serde_json::to_string(&acc.tags).unwrap_or_else(|_| "[]".into());
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO accounts (
                id, session_path, json_path, phone, fingerprint, name, username, status, about,
                restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                restriction_until, connection_json, remark, is_master, created_at, updated_at, tags_json
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)
             ON CONFLICT(id) DO UPDATE SET
                session_path=excluded.session_path,
                json_path=excluded.json_path,
                phone=excluded.phone,
                fingerprint=excluded.fingerprint,
                name=excluded.name,
                username=excluded.username,
                status=excluded.status,
                about=excluded.about,
                restriction_status=excluded.restriction_status,
                restriction_checked_at=excluded.restriction_checked_at,
                restriction_note=excluded.restriction_note,
                restriction_raw=excluded.restriction_raw,
                restriction_until=excluded.restriction_until,
                connection_json=excluded.connection_json,
                remark=excluded.remark,
                is_master=excluded.is_master,
                updated_at=excluded.updated_at,
                tags_json=excluded.tags_json",
            params![
                acc.id,
                acc.session_path,
                acc.json_path,
                acc.phone,
                acc.fingerprint,
                acc.name,
                acc.username,
                acc.status,
                acc.about,
                acc.restriction_status,
                acc.restriction_checked_at,
                acc.restriction_note,
                acc.restriction_raw,
                acc.restriction_until,
                conn_json,
                acc.remark,
                if acc.is_master { 1 } else { 0 },
                acc.created_at,
                acc.updated_at,
                tags_json,
            ],
        )?;
        Ok(())
    }

    fn get_account_on(conn: &Connection, id: &str) -> AppResult<Option<AccountRecord>> {
        let res = conn
            .query_row(
                "SELECT id, session_path, json_path, phone, fingerprint, name, username, status, about,
                        restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                        connection_json, remark, is_master, created_at, updated_at, COALESCE(tags_json, '[]'),
                        COALESCE(restriction_until, '')
                 FROM accounts WHERE id = ?1",
                params![id],
                map_account_row,
            )
            .optional()?;
        Ok(res)
    }

    /// 仅定向更新账号备注列，防止并发覆写后台任务写入的状态/风控/资料字段或复活已删除账号。
    pub fn update_account_remark(
        &self,
        id: &str,
        remark: &str,
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        let conn = self.db_conn();
        conn.execute(
            "UPDATE accounts SET remark = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, remark, updated_at],
        )?;
        Self::get_account_on(&conn, id)
    }

    /// 仅定向更新账号标签列，防止并发覆写连接配置/状态/风控字段或复活已删除账号。
    pub fn update_account_tags(
        &self,
        id: &str,
        tags: &[String],
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        let tags_json = serde_json::to_string(tags).unwrap_or_else(|_| "[]".into());
        let conn = self.db_conn();
        conn.execute(
            "UPDATE accounts SET tags_json = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, tags_json, updated_at],
        )?;
        Self::get_account_on(&conn, id)
    }

    /// 仅定向更新账号代理连接列，防止并发覆写状态/备注/标签字段或复活已删除账号。
    pub fn update_account_connection(
        &self,
        id: &str,
        connection: &crate::models::AccountConnection,
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        let conn_json =
            serde_json::to_string(connection).unwrap_or_else(|_| r#"{"mode":"global"}"#.into());
        let conn = self.db_conn();
        conn.execute(
            "UPDATE accounts SET connection_json = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, conn_json, updated_at],
        )?;
        Self::get_account_on(&conn, id)
    }

    /// 仅定向更新账号运行时状态与受限诊断列，防止后台异常熔断覆盖并发修改的备注/标签/代理配置或复活已删账号。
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
        let conn = self.db_conn();
        if let Some(raw) = restriction_raw {
            conn.execute(
                "UPDATE accounts SET
                    status = ?2,
                    restriction_status = ?3,
                    restriction_checked_at = ?4,
                    restriction_note = ?5,
                    restriction_raw = ?6,
                    restriction_until = ?7,
                    updated_at = ?8
                 WHERE id = ?1",
                params![
                    id,
                    status,
                    restriction_status,
                    restriction_checked_at,
                    restriction_note,
                    raw,
                    restriction_until,
                    updated_at,
                ],
            )?;
        } else {
            conn.execute(
                "UPDATE accounts SET
                    status = ?2,
                    restriction_status = ?3,
                    restriction_checked_at = ?4,
                    restriction_note = ?5,
                    restriction_until = ?6,
                    updated_at = ?7
                 WHERE id = ?1",
                params![
                    id,
                    status,
                    restriction_status,
                    restriction_checked_at,
                    restriction_note,
                    restriction_until,
                    updated_at,
                ],
            )?;
        }
        Self::get_account_on(&conn, id)
    }

    /// 仅定向更新账号资料与状态列（姓名/用户名/手机号/简介/主状态），防止并发覆写标签/备注/代理连接/风控诊断或复活已删账号；
    /// 当 `preserve_dead_status` 为 `true` 时，若库中已处于「登录失效」或「疑似冻结」则绝不被覆盖回「可用」。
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
        let mut set_clauses: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        values.push(rusqlite::types::Value::Text(id.to_string()));

        let push_text = |col: &str, val: &str, clauses: &mut Vec<String>, vals: &mut Vec<rusqlite::types::Value>| {
            vals.push(rusqlite::types::Value::Text(val.to_string()));
            clauses.push(format!("{col} = ?{}", vals.len()));
        };

        if let Some(v) = name {
            push_text("name", v, &mut set_clauses, &mut values);
        }
        if let Some(v) = username {
            push_text("username", v, &mut set_clauses, &mut values);
        }
        if let Some(v) = phone {
            push_text("phone", v, &mut set_clauses, &mut values);
        }
        if let Some(ab_opt) = about {
            match ab_opt {
                Some(s) => push_text("about", s, &mut set_clauses, &mut values),
                None => {
                    values.push(rusqlite::types::Value::Null);
                    set_clauses.push(format!("about = ?{}", values.len()));
                }
            }
        }
        if let Some(st) = status {
            values.push(rusqlite::types::Value::Text(st.to_string()));
            if preserve_dead_status {
                set_clauses.push(format!(
                    "status = CASE WHEN status IN ('登录失效', '疑似冻结') THEN status ELSE ?{} END",
                    values.len()
                ));
            } else {
                set_clauses.push(format!("status = ?{}", values.len()));
            }
        }
        if set_clauses.is_empty() {
            let conn = self.db_conn();
            return Self::get_account_on(&conn, id);
        }
        push_text("updated_at", updated_at, &mut set_clauses, &mut values);
        let sql = format!("UPDATE accounts SET {} WHERE id = ?1", set_clauses.join(", "));
        let conn = self.db_conn();
        conn.execute(&sql, rusqlite::params_from_iter(values.iter()))?;
        Self::get_account_on(&conn, id)
    }

    pub fn delete_accounts(&self, ids: &[String]) -> AppResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        // 单事务原子批量删除账号、已加群缓存、每日配额、收件箱会话标注与自动回复冷却记录，彻底杜绝孤儿数据与幽灵坐席负载
        let conn = self.db_conn();
        let tx = conn.unchecked_transaction()?;
        let mut count = 0usize;
        {
            let mut del_acc = tx.prepare_cached("DELETE FROM accounts WHERE id = ?1")?;
            let mut del_grp =
                tx.prepare_cached("DELETE FROM joined_groups_cache WHERE account_id = ?1")?;
            let mut del_quota =
                tx.prepare_cached("DELETE FROM account_daily_quotas WHERE account_id = ?1")?;
            let mut del_notes =
                tx.prepare_cached("DELETE FROM dialog_notes WHERE account_id = ?1")?;
            let mut del_cd =
                tx.prepare_cached("DELETE FROM auto_reply_cooldowns WHERE account_id = ?1")?;
            for id in ids {
                let clean = id.trim();
                if clean.is_empty() {
                    continue;
                }
                count += del_acc.execute(params![clean])?;
                del_grp.execute(params![clean])?;
                del_quota.execute(params![clean])?;
                del_notes.execute(params![clean])?;
                del_cd.execute(params![clean])?;
            }
        }
        tx.commit()?;
        Ok(count)
    }

    // ---------- Account Daily Quotas ----------

    pub fn increment_daily_quota(
        &self,
        account_id: &str,
        day: &str,
        kind: DailyQuotaKind,
        delta: usize,
    ) -> AppResult<usize> {
        if delta == 0 || account_id.trim().is_empty() || day.trim().is_empty() {
            return Ok(0);
        }
        let d_direct = if kind == DailyQuotaKind::Direct { delta as i64 } else { 0 };
        let d_broadcast = if kind == DailyQuotaKind::Broadcast { delta as i64 } else { 0 };
        let d_join = if kind == DailyQuotaKind::GroupJoin { delta as i64 } else { 0 };
        let d_invite = if kind == DailyQuotaKind::GroupInvite { delta as i64 } else { 0 };
        let now = now_str();
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO account_daily_quotas(account_id, day, direct_sent, broadcast_sent, group_joins, group_invites, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(account_id, day) DO UPDATE SET
                direct_sent = direct_sent + excluded.direct_sent,
                broadcast_sent = broadcast_sent + excluded.broadcast_sent,
                group_joins = group_joins + excluded.group_joins,
                group_invites = group_invites + excluded.group_invites,
                updated_at = excluded.updated_at",
            params![account_id, day, d_direct, d_broadcast, d_join, d_invite, now],
        )?;
        let col = match kind {
            DailyQuotaKind::Direct => "direct_sent",
            DailyQuotaKind::Broadcast => "broadcast_sent",
            DailyQuotaKind::GroupJoin => "group_joins",
            DailyQuotaKind::GroupInvite => "group_invites",
        };
        let val: i64 = conn
            .query_row(
                &format!("SELECT {col} FROM account_daily_quotas WHERE account_id = ?1 AND day = ?2"),
                params![account_id, day],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok(val.max(0) as usize)
    }

    pub fn get_daily_quotas_for_day(
        &self,
        day: &str,
    ) -> AppResult<std::collections::HashMap<String, DailyQuotaRow>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT account_id, day, direct_sent, broadcast_sent, group_joins, COALESCE(group_invites, 0), updated_at
             FROM account_daily_quotas WHERE day = ?1",
        )?;
        let rows = stmt.query_map(params![day], |r| {
            Ok(DailyQuotaRow {
                account_id: r.get(0)?,
                day: r.get(1)?,
                direct_sent: r.get::<_, i64>(2)?.max(0) as usize,
                broadcast_sent: r.get::<_, i64>(3)?.max(0) as usize,
                group_joins: r.get::<_, i64>(4)?.max(0) as usize,
                group_invites: r.get::<_, i64>(5)?.max(0) as usize,
                updated_at: r.get(6)?,
            })
        })?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let q = row?;
            map.insert(q.account_id.clone(), q);
        }
        Ok(map)
    }

    pub fn prune_old_daily_quotas(&self, cutoff_day: &str) -> AppResult<usize> {
        let conn = self.db_conn();
        let n = conn.execute(
            "DELETE FROM account_daily_quotas WHERE day < ?1",
            params![cutoff_day],
        )?;
        Ok(n)
    }

    pub fn list_all_daily_quotas(&self) -> AppResult<Vec<DailyQuotaRow>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT account_id, day, direct_sent, broadcast_sent, group_joins, COALESCE(group_invites, 0), updated_at
             FROM account_daily_quotas ORDER BY day DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DailyQuotaRow {
                account_id: r.get(0)?,
                day: r.get(1)?,
                direct_sent: r.get::<_, i64>(2)?.max(0) as usize,
                broadcast_sent: r.get::<_, i64>(3)?.max(0) as usize,
                group_joins: r.get::<_, i64>(4)?.max(0) as usize,
                group_invites: r.get::<_, i64>(5)?.max(0) as usize,
                updated_at: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_daily_quota_row(&self, row: &DailyQuotaRow) -> AppResult<()> {
        if row.account_id.trim().is_empty() || row.day.trim().is_empty() {
            return Ok(());
        }
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO account_daily_quotas(account_id, day, direct_sent, broadcast_sent, group_joins, group_invites, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(account_id, day) DO UPDATE SET
                direct_sent = MAX(direct_sent, excluded.direct_sent),
                broadcast_sent = MAX(broadcast_sent, excluded.broadcast_sent),
                group_joins = MAX(group_joins, excluded.group_joins),
                group_invites = MAX(group_invites, excluded.group_invites),
                updated_at = excluded.updated_at",
            params![
                row.account_id.trim(),
                row.day.trim(),
                row.direct_sent as i64,
                row.broadcast_sent as i64,
                row.group_joins as i64,
                row.group_invites as i64,
                row.updated_at
            ],
        )?;
        Ok(())
    }

    // ---------- Joined Groups Cache ----------

    pub fn save_joined_groups(
        &self,
        account_id: &str,
        complete: bool,
        note: &str,
        groups: &[JoinedGroupInfo],
    ) -> AppResult<()> {
        let json = serde_json::to_string(groups).unwrap_or_else(|_| "[]".into());
        let conn = self.db_conn();
        conn.execute(
            "INSERT OR REPLACE INTO joined_groups_cache(account_id, fetched_at, complete, note, groups_json)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![account_id, now_str(), if complete { 1 } else { 0 }, note, json],
        )?;
        Ok(())
    }

    pub fn get_joined_groups_cache(
        &self,
        account_id: &str,
    ) -> AppResult<Option<(String, bool, String, Vec<JoinedGroupInfo>)>> {
        let conn = self.db_conn();
        let row = conn
            .query_row(
                "SELECT fetched_at, complete, note, groups_json FROM joined_groups_cache WHERE account_id = ?1",
                params![account_id],
                |r| {
                    let fetched_at: String = r.get(0)?;
                    let complete: i32 = r.get(1)?;
                    let note: String = r.get(2)?;
                    let groups_json: String = r.get(3)?;
                    let groups: Vec<JoinedGroupInfo> =
                        serde_json::from_str(&groups_json).unwrap_or_default();
                    Ok((fetched_at, complete != 0, note, groups))
                },
            )
            .optional()?;
        Ok(row)
    }

    // ---------- Tasks & Task Items ----------

    pub fn create_task(&self, task: &TaskRecord) -> AppResult<()> {
        let cfg = serde_json::to_string(&task.config).unwrap_or_else(|_| "{}".into());
        let stats = serde_json::to_string(&task.stats).unwrap_or_else(|_| "{}".into());
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO tasks(
                id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                total, processed, succeeded, failed, skipped, config_json, stats_json
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                task.id,
                task.name,
                task.kind.as_str(),
                task.status,
                task.created_at,
                task.updated_at,
                task.hold_until,
                task.summary,
                task.countdown,
                task.total as i64,
                task.processed as i64,
                task.succeeded as i64,
                task.failed as i64,
                task.skipped as i64,
                cfg,
                stats,
            ],
        )?;
        Ok(())
    }

    pub fn update_task(&self, task: &TaskRecord) -> AppResult<()> {
        let cfg = serde_json::to_string(&task.config).unwrap_or_else(|_| "{}".into());
        let stats = serde_json::to_string(&task.stats).unwrap_or_else(|_| "{}".into());
        let conn = self.db_conn();
        conn.execute(
            "UPDATE tasks SET
                name=?2, status=?3, updated_at=?4, hold_until=?5, summary=?6, countdown=?7,
                total=?8, processed=?9, succeeded=?10, failed=?11, skipped=?12,
                config_json=?13, stats_json=?14
             WHERE id=?1",
            params![
                task.id,
                task.name,
                task.status,
                task.updated_at,
                task.hold_until,
                task.summary,
                task.countdown,
                task.total as i64,
                task.processed as i64,
                task.succeeded as i64,
                task.failed as i64,
                task.skipped as i64,
                cfg,
                stats,
            ],
        )?;
        Ok(())
    }

    pub fn rename_task(&self, id: &str, name: &str) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute(
            "UPDATE tasks SET name=?2, updated_at=?3 WHERE id=?1",
            params![id, name, now_str()],
        )?;
        Ok(n > 0)
    }

    /// 原子条件将仍处于「执行中」的任务标记为「正在停止」；若任务已先一步进入终态（如「已停止」「已完成」）则不做覆盖并返回 `None`。
    pub fn mark_task_stopping(&self, id: &str) -> AppResult<Option<TaskRecord>> {
        let conn = self.db_conn();
        let n = conn.execute(
            "UPDATE tasks SET status='正在停止', countdown='等待当前请求结束', updated_at=?2
             WHERE id=?1 AND status='执行中'",
            params![id, now_str()],
        )?;
        if n == 0 {
            return Ok(None);
        }
        let row = conn
            .query_row(
                "SELECT id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                        total, processed, succeeded, failed, skipped, config_json, stats_json
                 FROM tasks WHERE id=?1",
                params![id],
                map_task_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_task(&self, id: &str) -> AppResult<Option<TaskRecord>> {
        let conn = self.db_conn();
        let row = conn
            .query_row(
                "SELECT id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                        total, processed, succeeded, failed, skipped, config_json, stats_json
                 FROM tasks WHERE id=?1",
                params![id],
                map_task_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_tasks(&self, kinds: Option<&[TaskKind]>) -> AppResult<Vec<TaskRecord>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                    total, processed, succeeded, failed, skipped, config_json, stats_json
             FROM tasks ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], map_task_row)?;
        let mut out = Vec::new();
        for row in rows {
            let t = row?;
            if let Some(filter) = kinds {
                if !filter.contains(&t.kind) {
                    continue;
                }
            }
            out.push(t);
        }
        Ok(out)
    }

    pub fn delete_task(&self, id: &str) -> AppResult<bool> {
        // 单事务同步删除任务明细与主记录，保证一致性
        let conn = self.db_conn();
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM task_items WHERE task_id=?1", params![id])?;
        let n = tx.execute("DELETE FROM tasks WHERE id=?1", params![id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    pub fn upsert_task_item(&self, item: &TaskItemRecord) -> AppResult<()> {
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO task_items(task_id, item_key, seq, account_label, target_label, state, note, updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(task_id, item_key) DO UPDATE SET
                seq=excluded.seq,
                account_label=CASE WHEN excluded.account_label != '' THEN excluded.account_label ELSE task_items.account_label END,
                target_label=CASE WHEN excluded.target_label != '' THEN excluded.target_label ELSE task_items.target_label END,
                state=excluded.state,
                note=excluded.note,
                updated_at=excluded.updated_at",
            params![
                item.task_id,
                item.item_key,
                item.seq,
                item.account_label,
                item.target_label,
                item.state,
                item.note,
                item.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_task_items(&self, task_id: &str) -> AppResult<Vec<TaskItemRecord>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT task_id, item_key, seq, account_label, target_label, state, note, updated_at
             FROM task_items WHERE task_id=?1 ORDER BY seq ASC, updated_at ASC",
        )?;
        let rows = stmt.query_map(params![task_id], |r| {
            Ok(TaskItemRecord {
                task_id: r.get(0)?,
                item_key: r.get(1)?,
                seq: r.get(2)?,
                account_label: r.get(3)?,
                target_label: r.get(4)?,
                state: r.get(5)?,
                note: r.get(6)?,
                updated_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 单条 SQL 聚合查询近期群发任务的失败明细，替代按任务循环 N+1 查询。
    pub fn list_failed_broadcast_items(
        &self,
        since_ts: &str,
        max_tasks: usize,
    ) -> AppResult<Vec<TaskItemRecord>> {
        let conn = self.db_conn();
        let cap = max_tasks.clamp(1, 200) as i64;
        let mut stmt = conn.prepare(
            "SELECT ti.task_id, ti.item_key, ti.seq, ti.account_label, ti.target_label, ti.state, ti.note, ti.updated_at
             FROM task_items ti
             INNER JOIN (
                 SELECT id FROM tasks
                 WHERE kind = 'broadcast'
                 ORDER BY created_at DESC
                 LIMIT ?2
             ) recent ON ti.task_id = recent.id
             WHERE ti.state = '失败' AND ti.updated_at >= ?1
             ORDER BY ti.updated_at DESC",
        )?;
        let rows = stmt.query_map(params![since_ts, cap], |r| {
            Ok(TaskItemRecord {
                task_id: r.get(0)?,
                item_key: r.get(1)?,
                seq: r.get(2)?,
                account_label: r.get(3)?,
                target_label: r.get(4)?,
                state: r.get(5)?,
                note: r.get(6)?,
                updated_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---------- Direct Message Dedup Ledger ----------

    pub fn dedup_contains(&self, user_id: i64) -> AppResult<bool> {
        let conn = self.dedup_conn();
        let found: Option<i32> = conn
            .query_row(
                "SELECT 1 FROM recipients WHERE user_id=?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn dedup_is_blacklisted(&self, user_id: i64) -> AppResult<bool> {
        let conn = self.dedup_conn();
        let found: Option<i32> = conn
            .query_row(
                "SELECT 1 FROM recipients WHERE user_id=?1 AND status='blacklist'",
                params![user_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn dedup_reserve(&self, user_id: i64, sender_id: i64) -> AppResult<bool> {
        let conn = self.dedup_conn();
        let n = conn.execute(
            "INSERT OR IGNORE INTO recipients(user_id, status, sender_id, updated) VALUES(?1, 'sending', ?2, ?3)",
            params![user_id, sender_id, now_str()],
        )?;
        Ok(n > 0)
    }

    pub fn dedup_mark_sent(&self, user_id: i64) -> AppResult<()> {
        let conn = self.dedup_conn();
        // 保护并发加入的黑名单记录：飞行中的私信发送完成后绝不将 'blacklist' 覆盖回 'sent'
        conn.execute(
            "UPDATE recipients SET status='sent', updated=?2 WHERE user_id=?1 AND status != 'blacklist'",
            params![user_id, now_str()],
        )?;
        Ok(())
    }

    pub fn dedup_release(&self, user_id: i64) -> AppResult<()> {
        let conn = self.dedup_conn();
        conn.execute(
            "DELETE FROM recipients WHERE user_id=?1 AND status='sending'",
            params![user_id],
        )?;
        Ok(())
    }

    pub fn dedup_stats(&self) -> AppResult<(usize, usize)> {
        let conn = self.dedup_conn();
        let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM recipients GROUP BY status")?;
        let mut sent = 0usize;
        let mut pending = 0usize;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (st, cnt) = row?;
            let c = cnt.max(0) as usize;
            if st == "sent" {
                sent = sent.saturating_add(c);
            } else {
                pending = pending.saturating_add(c);
            }
        }
        Ok((sent, pending))
    }

    pub fn dedup_clear(&self) -> AppResult<usize> {
        let conn = self.dedup_conn();
        let n = conn.execute("DELETE FROM recipients", [])?;
        Ok(n)
    }

    pub fn dedup_list_filtered(
        &self,
        search: Option<&str>,
        status: Option<&str>,
        limit: usize,
    ) -> AppResult<Vec<DedupEntry>> {
        let conn = self.dedup_conn();
        let cap = limit.clamp(1, 50_001) as i64;
        let q = search.map(str::trim).filter(|s| !s.is_empty());
        let st = status
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
        let mut out = Vec::new();
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<DedupEntry> {
            Ok(DedupEntry {
                user_id: r.get(0)?,
                status: r.get(1)?,
                sender_id: r.get(2)?,
                updated: r.get(3)?,
            })
        };
        match (q, st) {
            (Some(kw), Some(st_val)) => {
                let pat = escape_like_pattern(kw);
                let mut stmt = conn.prepare(
                    "SELECT user_id, status, sender_id, updated FROM recipients
                     WHERE status = ?1
                       AND (CAST(user_id AS TEXT) LIKE ?2 ESCAPE '!' OR CAST(sender_id AS TEXT) LIKE ?2 ESCAPE '!')
                     ORDER BY updated DESC LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![st_val, pat, cap], map_row)?;
                for r in rows {
                    out.push(r?);
                }
            }
            (Some(kw), None) => {
                let pat = escape_like_pattern(kw);
                let mut stmt = conn.prepare(
                    "SELECT user_id, status, sender_id, updated FROM recipients
                     WHERE CAST(user_id AS TEXT) LIKE ?1 ESCAPE '!' OR status LIKE ?1 ESCAPE '!' OR CAST(sender_id AS TEXT) LIKE ?1 ESCAPE '!'
                     ORDER BY updated DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![pat, cap], map_row)?;
                for r in rows {
                    out.push(r?);
                }
            }
            (None, Some(st_val)) => {
                let mut stmt = conn.prepare(
                    "SELECT user_id, status, sender_id, updated FROM recipients
                     WHERE status = ?1
                     ORDER BY updated DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![st_val, cap], map_row)?;
                for r in rows {
                    out.push(r?);
                }
            }
            (None, None) => {
                let mut stmt = conn.prepare(
                    "SELECT user_id, status, sender_id, updated FROM recipients
                     ORDER BY updated DESC LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![cap], map_row)?;
                for r in rows {
                    out.push(r?);
                }
            }
        }
        Ok(out)
    }

    pub fn dedup_add_blacklist(&self, user_ids: &[i64]) -> AppResult<usize> {
        let mut seen = std::collections::HashSet::new();
        let unique_ids: Vec<i64> = user_ids
            .iter()
            .copied()
            .filter(|&uid| uid > 0 && seen.insert(uid))
            .collect();
        if unique_ids.is_empty() {
            return Ok(0);
        }
        // 单事务 + 预编译语句批量写入去重后的黑名单，避免千条级导入触发千次 WAL 提交或重复计数
        let conn = self.dedup_conn();
        let tx = conn.unchecked_transaction()?;
        let now = now_str();
        let mut added = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO recipients(user_id, status, sender_id, updated)
                 VALUES(?1, 'blacklist', 0, ?2)",
            )?;
            for uid in unique_ids {
                added += stmt.execute(params![uid, &now])?;
            }
        }
        tx.commit()?;
        Ok(added)
    }

    pub fn dedup_remove(&self, user_id: i64) -> AppResult<bool> {
        let conn = self.dedup_conn();
        let n = conn.execute("DELETE FROM recipients WHERE user_id=?1", params![user_id])?;
        Ok(n > 0)
    }

    /// 原子移除单条黑名单记录（仅当 `status='blacklist'` 时删除，彻底避免并发窗口误删正常已发防重账本）。
    pub fn dedup_remove_blacklisted(&self, user_id: i64) -> AppResult<bool> {
        let conn = self.dedup_conn();
        let n = conn.execute(
            "DELETE FROM recipients WHERE user_id=?1 AND status='blacklist'",
            params![user_id],
        )?;
        Ok(n > 0)
    }

    pub fn dedup_remove_batch(&self, user_ids: &[i64]) -> AppResult<usize> {
        if user_ids.is_empty() {
            return Ok(0);
        }
        let conn = self.dedup_conn();
        let tx = conn.unchecked_transaction()?;
        let mut removed = 0usize;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM recipients WHERE user_id=?1")?;
            for &uid in user_ids {
                removed += stmt.execute(params![uid])?;
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    /// 批量查询多个 `user_id` 的防重账本状态映射（每 500 个 ID 一批 `IN (...)`，避免 N+1 锁竞争）。
    pub fn dedup_lookup_statuses(&self, user_ids: &[i64]) -> AppResult<HashMap<i64, String>> {
        let valid_ids: Vec<i64> = user_ids.iter().copied().filter(|&id| id > 0).collect();
        if valid_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.dedup_conn();
        let mut out = HashMap::new();
        for chunk in valid_ids.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT user_id, status FROM recipients WHERE user_id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let params: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|&id| rusqlite::types::Value::Integer(id))
                .collect();
            let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (uid, st) = row?;
                out.insert(uid, st);
            }
        }
        Ok(out)
    }

    /// 在单个 SQLite 事务中批量幂等导入防重账本记录（万条级备份恢复从数十秒提速至毫秒级）。
    pub fn dedup_import_batch(&self, entries: &[DedupEntry]) -> AppResult<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let conn = self.dedup_conn();
        let tx = conn.unchecked_transaction()?;
        let mut inserted = 0usize;
        {
            // 备份恢复/迁移时若备份携带 blacklist 而现库仅记录 sent/sending，原子升级为 blacklist，同时绝不把 blacklist 降级为 sent
            let mut stmt = tx.prepare_cached(
                "INSERT INTO recipients(user_id, status, sender_id, updated) VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT(user_id) DO UPDATE SET
                     status = 'blacklist',
                     updated = excluded.updated
                 WHERE excluded.status = 'blacklist' AND recipients.status != 'blacklist'",
            )?;
            for entry in entries {
                if entry.user_id <= 0 {
                    continue;
                }
                let st = if matches!(entry.status.as_str(), "sent" | "sending" | "blacklist") {
                    entry.status.as_str()
                } else {
                    "sent"
                };
                let n = stmt.execute(params![
                    entry.user_id,
                    st,
                    entry.sender_id,
                    entry.updated
                ])?;
                if n > 0 {
                    inserted += 1;
                }
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    // ---------- Panel Sub-Users (RBAC) ----------

    pub fn list_panel_users(&self) -> AppResult<Vec<PanelUser>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                    COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
             FROM panel_users ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], map_panel_user_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_panel_user(&self, id: &str) -> AppResult<Option<PanelUser>> {
        let conn = self.db_conn();
        let res = conn
            .query_row(
                "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                        COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
                 FROM panel_users WHERE id = ?1",
                params![id],
                map_panel_user_row,
            )
            .optional()?;
        Ok(res)
    }

    pub fn get_panel_user_by_username(&self, username: &str) -> AppResult<Option<PanelUser>> {
        let conn = self.db_conn();
        let res = conn
            .query_row(
                "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                        COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
                 FROM panel_users WHERE lower(username) = lower(?1)",
                params![username.trim()],
                map_panel_user_row,
            )
            .optional()?;
        Ok(res)
    }

    pub fn upsert_panel_user(&self, user: &PanelUser) -> AppResult<()> {
        let conn = self.db_conn();
        let ver = user.token_version.max(1);
        let tags_json = serde_json::to_string(&user.allowed_tags).unwrap_or_else(|_| "[]".into());
        conn.execute(
            "INSERT INTO panel_users(id, username, password_hash, role, enabled, remark, token_version, allowed_tags_json, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                username=excluded.username,
                password_hash=excluded.password_hash,
                role=excluded.role,
                enabled=excluded.enabled,
                remark=excluded.remark,
                token_version=excluded.token_version,
                allowed_tags_json=excluded.allowed_tags_json,
                updated_at=excluded.updated_at",
            params![
                user.id,
                user.username,
                user.password_hash,
                user.role,
                if user.enabled { 1 } else { 0 },
                user.remark,
                ver,
                tags_json,
                user.created_at,
                user.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn insert_panel_user(&self, user: &PanelUser) -> AppResult<()> {
        let conn = self.db_conn();
        let ver = user.token_version.max(1);
        let tags_json = serde_json::to_string(&user.allowed_tags).unwrap_or_else(|_| "[]".into());
        match conn.execute(
            "INSERT INTO panel_users(id, username, password_hash, role, enabled, remark, token_version, allowed_tags_json, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                user.id,
                user.username,
                user.password_hash,
                user.role,
                if user.enabled { 1 } else { 0 },
                user.remark,
                ver,
                tags_json,
                user.created_at,
                user.updated_at,
            ],
        ) {
            Ok(_) => Ok(()),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(AppError::bad_request("该用户名已存在"))
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn update_panel_user_atomic(
        &self,
        id: &str,
        patch: &super::PanelUserPatch,
    ) -> AppResult<Option<PanelUser>> {
        let conn = self.db_conn();
        let mut sets: Vec<String> = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(ref role) = patch.role {
            vals.push(rusqlite::types::Value::Text(role.clone()));
            sets.push(format!("role = ?{}", vals.len()));
        }
        if let Some(enabled) = patch.enabled {
            vals.push(rusqlite::types::Value::Integer(if enabled { 1 } else { 0 }));
            sets.push(format!("enabled = ?{}", vals.len()));
        }
        if let Some(ref remark) = patch.remark {
            vals.push(rusqlite::types::Value::Text(remark.clone()));
            sets.push(format!("remark = ?{}", vals.len()));
        }
        if let Some(ref pw_hash) = patch.password_hash {
            vals.push(rusqlite::types::Value::Text(pw_hash.clone()));
            sets.push(format!("password_hash = ?{}", vals.len()));
        }
        if let Some(ref tags) = patch.allowed_tags {
            let tags_json = serde_json::to_string(tags).unwrap_or_else(|_| "[]".into());
            vals.push(rusqlite::types::Value::Text(tags_json));
            sets.push(format!("allowed_tags_json = ?{}", vals.len()));
        }
        if patch.bump_token_version {
            sets.push(
                "token_version = CASE WHEN COALESCE(token_version, 1) < 1 THEN 2 ELSE token_version + 1 END"
                    .to_string(),
            );
        }
        vals.push(rusqlite::types::Value::Text(patch.updated_at.clone()));
        sets.push(format!("updated_at = ?{}", vals.len()));
        vals.push(rusqlite::types::Value::Text(id.to_string()));
        let sql = format!(
            "UPDATE panel_users SET {} WHERE id = ?{}",
            sets.join(", "),
            vals.len()
        );
        let n = conn.execute(&sql, rusqlite::params_from_iter(vals.iter()))?;
        if n == 0 {
            return Ok(None);
        }
        let res = conn
            .query_row(
                "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                        COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
                 FROM panel_users WHERE id = ?1",
                params![id],
                map_panel_user_row,
            )
            .optional()?;
        Ok(res)
    }

    /// 原子仅更新启用中子账号的密码哈希（及可选递增 `token_version`），绝不覆盖并发管理修改的 `role`/`allowed_tags`/`enabled`，也绝不复活已删除或禁用账号。
    pub fn change_panel_user_password_atomic(
        &self,
        id: &str,
        new_password_hash: &str,
        updated_at: &str,
        bump_token_version: bool,
    ) -> AppResult<Option<PanelUser>> {
        let conn = self.db_conn();
        let affected = if bump_token_version {
            conn.execute(
                "UPDATE panel_users
                 SET password_hash = ?1,
                     token_version = CASE WHEN COALESCE(token_version, 1) < 1 THEN 2 ELSE token_version + 1 END,
                     updated_at = ?2
                 WHERE id = ?3 AND enabled = 1",
                params![new_password_hash, updated_at, id],
            )?
        } else {
            conn.execute(
                "UPDATE panel_users
                 SET password_hash = ?1, updated_at = ?2
                 WHERE id = ?3 AND enabled = 1",
                params![new_password_hash, updated_at, id],
            )?
        };
        if affected == 0 {
            return Ok(None);
        }
        let row = conn
            .query_row(
                "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                        COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
                 FROM panel_users WHERE id = ?1 AND enabled = 1",
                params![id],
                map_panel_user_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn delete_panel_user(&self, id: &str) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute("DELETE FROM panel_users WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---------- Auto-Reply Rules ----------

    pub fn list_auto_reply_rules(&self) -> AppResult<Vec<AutoReplyRule>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, enabled, priority, match_mode, keywords_json, exclude_keywords_json,
                    reply_text, image_path, notify_on_hit, cooldown_minutes, created_at, updated_at,
                    COALESCE(parse_mode, 'plain'), COALESCE(ai_enabled, 0), COALESCE(ai_prompt, ''),
                    file_path, COALESCE(no_webpage, 0),
                    COALESCE(auto_lead_tag, ''), COALESCE(auto_lead_status, ''), COALESCE(auto_assign_to, ''),
                    COALESCE(scene, 'all'), COALESCE(account_tags_json, '[]'), COALESCE(kb_categories_json, '[]')
             FROM auto_reply_rules ORDER BY priority ASC, updated_at DESC",
        )?;
        let rows = stmt.query_map([], map_auto_reply_rule_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_auto_reply_rule(&self, rule: &AutoReplyRule) -> AppResult<()> {
        let kw_json = serde_json::to_string(&rule.keywords).unwrap_or_else(|_| "[]".into());
        let ex_json = serde_json::to_string(&rule.exclude_keywords).unwrap_or_else(|_| "[]".into());
        let acc_tags_json =
            serde_json::to_string(&rule.account_tags).unwrap_or_else(|_| "[]".into());
        let kb_cats_json =
            serde_json::to_string(&rule.kb_categories).unwrap_or_else(|_| "[]".into());
        let pm = if matches!(rule.parse_mode.as_str(), "markdown" | "html") {
            rule.parse_mode.as_str()
        } else {
            "plain"
        };
        let sc = match rule.scene.trim() {
            "dm" | "group" => rule.scene.trim(),
            _ => "all",
        };
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO auto_reply_rules(
                id, name, enabled, priority, match_mode, keywords_json, exclude_keywords_json,
                reply_text, parse_mode, image_path, file_path, no_webpage, notify_on_hit, cooldown_minutes,
                ai_enabled, ai_prompt, auto_lead_tag, auto_lead_status, auto_assign_to,
                scene, account_tags_json, kb_categories_json, created_at, updated_at
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)
             ON CONFLICT(id) DO UPDATE SET
                name=excluded.name,
                enabled=excluded.enabled,
                priority=excluded.priority,
                match_mode=excluded.match_mode,
                keywords_json=excluded.keywords_json,
                exclude_keywords_json=excluded.exclude_keywords_json,
                reply_text=excluded.reply_text,
                parse_mode=excluded.parse_mode,
                image_path=excluded.image_path,
                file_path=excluded.file_path,
                no_webpage=excluded.no_webpage,
                notify_on_hit=excluded.notify_on_hit,
                cooldown_minutes=excluded.cooldown_minutes,
                ai_enabled=excluded.ai_enabled,
                ai_prompt=excluded.ai_prompt,
                auto_lead_tag=excluded.auto_lead_tag,
                auto_lead_status=excluded.auto_lead_status,
                auto_assign_to=excluded.auto_assign_to,
                scene=excluded.scene,
                account_tags_json=excluded.account_tags_json,
                kb_categories_json=excluded.kb_categories_json,
                updated_at=excluded.updated_at",
            params![
                rule.id,
                rule.name,
                if rule.enabled { 1 } else { 0 },
                rule.priority,
                rule.match_mode,
                kw_json,
                ex_json,
                rule.reply_text,
                pm,
                rule.image_path,
                rule.file_path,
                if rule.no_webpage { 1 } else { 0 },
                if rule.notify_on_hit { 1 } else { 0 },
                rule.cooldown_minutes as i64,
                if rule.ai_enabled { 1 } else { 0 },
                rule.ai_prompt,
                rule.auto_lead_tag,
                rule.auto_lead_status,
                rule.auto_assign_to,
                sc,
                acc_tags_json,
                kb_cats_json,
                rule.created_at,
                rule.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn toggle_auto_reply_rule(&self, id: &str, enabled: bool) -> AppResult<Option<AutoReplyRule>> {
        let conn = self.db_conn();
        let n = conn.execute(
            "UPDATE auto_reply_rules SET enabled = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, if enabled { 1 } else { 0 }, now_str()],
        )?;
        if n == 0 {
            return Ok(None);
        }
        // 同锁内按主键直接点查更新后的规则，避免全表扫描与释放锁后的并发竞态
        let row = conn
            .query_row(
                "SELECT id, name, enabled, priority, match_mode, keywords_json, exclude_keywords_json,
                        reply_text, image_path, notify_on_hit, cooldown_minutes, created_at, updated_at,
                        COALESCE(parse_mode, 'plain'), COALESCE(ai_enabled, 0), COALESCE(ai_prompt, ''),
                        file_path, COALESCE(no_webpage, 0),
                        COALESCE(auto_lead_tag, ''), COALESCE(auto_lead_status, ''), COALESCE(auto_assign_to, ''),
                        COALESCE(scene, 'all'), COALESCE(account_tags_json, '[]'), COALESCE(kb_categories_json, '[]')
                 FROM auto_reply_rules WHERE id = ?1",
                params![id],
                map_auto_reply_rule_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn delete_auto_reply_rule(&self, id: &str) -> AppResult<bool> {
        let conn = self.db_conn();
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM auto_reply_cooldowns WHERE rule_id = ?1", params![id])?;
        let n = tx.execute("DELETE FROM auto_reply_rules WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    // ---------- Persistent Auto-Reply Cooldowns ----------

    pub fn get_auto_reply_cooldown(
        &self,
        account_id: &str,
        user_id: i64,
        rule_id: &str,
    ) -> AppResult<Option<i64>> {
        let conn = self.db_conn();
        let res = conn
            .query_row(
                "SELECT last_replied_at_ts FROM auto_reply_cooldowns
                 WHERE account_id = ?1 AND user_id = ?2 AND rule_id = ?3",
                params![account_id, user_id, rule_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(res)
    }

    pub fn set_auto_reply_cooldown(
        &self,
        account_id: &str,
        user_id: i64,
        rule_id: &str,
        ts: i64,
    ) -> AppResult<()> {
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO auto_reply_cooldowns(account_id, user_id, rule_id, last_replied_at_ts)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(account_id, user_id, rule_id) DO UPDATE SET last_replied_at_ts = excluded.last_replied_at_ts",
            params![account_id, user_id, rule_id, ts],
        )?;
        Ok(())
    }

    pub fn prune_old_auto_reply_cooldowns(&self, cutoff_ts: i64) -> AppResult<usize> {
        let conn = self.db_conn();
        let n = conn.execute(
            "DELETE FROM auto_reply_cooldowns WHERE last_replied_at_ts < ?1",
            params![cutoff_ts],
        )?;
        Ok(n)
    }

    // ---------- Persistent Lead Pool & CRM Funnel ----------

    pub fn upsert_leads(&self, entries: &[LeadPoolEntry]) -> AppResult<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let conn = self.db_conn();
        let tx = conn.unchecked_transaction()?;
        let mut count = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO lead_pool(
                    user_id, username, name, phone, source_group, source, last_seen_label,
                    is_premium, tag, status, note, follow_up_count, last_contacted_at, last_variant, created_at, updated_at
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
                 ON CONFLICT(user_id) DO UPDATE SET
                    username = CASE WHEN excluded.username != '' THEN excluded.username ELSE lead_pool.username END,
                    name = CASE WHEN excluded.name != '' THEN excluded.name ELSE lead_pool.name END,
                    phone = CASE WHEN excluded.phone != '' THEN excluded.phone ELSE lead_pool.phone END,
                    source_group = CASE WHEN excluded.source_group != '' THEN excluded.source_group ELSE lead_pool.source_group END,
                    source = CASE WHEN excluded.source != '' THEN excluded.source ELSE lead_pool.source END,
                    last_seen_label = CASE WHEN excluded.last_seen_label != '' THEN excluded.last_seen_label ELSE lead_pool.last_seen_label END,
                    is_premium = MAX(lead_pool.is_premium, excluded.is_premium),
                    tag = CASE WHEN excluded.tag != '' THEN excluded.tag ELSE lead_pool.tag END,
                    status = CASE
                        WHEN (CASE excluded.status
                            WHEN 'converted' THEN 4
                            WHEN 'ignored' THEN 3
                            WHEN 'replied' THEN 2
                            WHEN 'contacted' THEN 1
                            ELSE 0 END)
                          > (CASE lead_pool.status
                            WHEN 'converted' THEN 4
                            WHEN 'ignored' THEN 3
                            WHEN 'replied' THEN 2
                            WHEN 'contacted' THEN 1
                            ELSE 0 END)
                        THEN excluded.status
                        ELSE lead_pool.status
                    END,
                    note = CASE WHEN excluded.note != '' THEN excluded.note ELSE lead_pool.note END,
                    follow_up_count = MAX(COALESCE(lead_pool.follow_up_count, 0), excluded.follow_up_count),
                    last_contacted_at = CASE WHEN excluded.last_contacted_at != '' THEN excluded.last_contacted_at ELSE COALESCE(lead_pool.last_contacted_at, '') END,
                    last_variant = CASE WHEN excluded.last_variant != '' THEN excluded.last_variant ELSE COALESCE(lead_pool.last_variant, '') END,
                    updated_at = excluded.updated_at",
            )?;
            for e in entries {
                if e.user_id <= 0 {
                    continue;
                }
                let st = super::normalize_lead_status(&e.status);
                stmt.execute(params![
                    e.user_id,
                    e.username,
                    e.name,
                    e.phone,
                    e.source_group,
                    e.source,
                    e.last_seen_label,
                    if e.is_premium { 1 } else { 0 },
                    e.tag,
                    st,
                    e.note,
                    e.follow_up_count as i64,
                    e.last_contacted_at,
                    e.last_variant,
                    e.created_at,
                    e.updated_at,
                ])?;
                count += 1;
            }
        }
        tx.commit()?;
        Ok(count)
    }

    pub fn list_leads(
        &self,
        tag: Option<&str>,
        status: Option<&str>,
        q: Option<&str>,
        limit: usize,
    ) -> AppResult<Vec<LeadPoolEntry>> {
        let conn = self.db_conn();
        let cap = limit.clamp(1, 50_001) as i64;
        let tag_f = tag
            .map(|s| s.trim().trim_start_matches('#').trim())
            .filter(|s| !s.is_empty());
        let status_f = status.map(str::trim).filter(|s| !s.is_empty() && *s != "all");
        let q_f = q.map(str::trim).filter(|s| !s.is_empty());
        let mut sql = String::from(
            "SELECT user_id, username, name, phone, source_group, source, last_seen_label,
                    is_premium, tag, status, note, created_at, updated_at,
                    COALESCE(follow_up_count, 0), COALESCE(last_contacted_at, ''), COALESCE(last_variant, '')
             FROM lead_pool WHERE 1=1",
        );
        let mut dyn_params: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(t) = tag_f {
            sql.push_str(" AND LOWER(TRIM(LTRIM(TRIM(tag), '#'))) = LOWER(?)");
            dyn_params.push(rusqlite::types::Value::Text(t.to_string()));
        }
        if let Some(st) = status_f {
            sql.push_str(" AND status = ?");
            dyn_params.push(rusqlite::types::Value::Text(st.to_string()));
        }
        if let Some(kw) = q_f {
            let pat = escape_like_pattern(kw);
            sql.push_str(
                " AND (CAST(user_id AS TEXT) LIKE ? ESCAPE '!' OR username LIKE ? ESCAPE '!' OR name LIKE ? ESCAPE '!' OR phone LIKE ? ESCAPE '!' OR source_group LIKE ? ESCAPE '!' OR tag LIKE ? ESCAPE '!' OR note LIKE ? ESCAPE '!' OR last_variant LIKE ? ESCAPE '!')",
            );
            for _ in 0..8 {
                dyn_params.push(rusqlite::types::Value::Text(pat.clone()));
            }
        }
        sql.push_str(" ORDER BY updated_at DESC LIMIT ?");
        dyn_params.push(rusqlite::types::Value::Integer(cap));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(dyn_params), map_lead_pool_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn update_lead_crm(
        &self,
        user_id: i64,
        status: Option<&str>,
        tag: Option<&str>,
        note: Option<&str>,
    ) -> AppResult<bool> {
        let conn = self.db_conn();
        let now = now_str();
        let mut sets = vec!["updated_at = ?".to_string()];
        let mut vals: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(now)];
        if let Some(st) = status {
            sets.push("status = ?".to_string());
            vals.push(rusqlite::types::Value::Text(st.to_string()));
        }
        if let Some(t) = tag {
            sets.push("tag = ?".to_string());
            vals.push(rusqlite::types::Value::Text(t.to_string()));
        }
        if let Some(n) = note {
            sets.push("note = ?".to_string());
            vals.push(rusqlite::types::Value::Text(n.to_string()));
        }
        vals.push(rusqlite::types::Value::Integer(user_id));
        let sql = format!("UPDATE lead_pool SET {} WHERE user_id = ?", sets.join(", "));
        let n = conn.execute(&sql, rusqlite::params_from_iter(vals))?;
        Ok(n > 0)
    }

    pub fn batch_update_leads_crm_with_note(
        &self,
        user_ids: &[i64],
        status: Option<&str>,
        tag: Option<&str>,
        note: Option<&str>,
        note_mode: &str,
    ) -> AppResult<usize> {
        let norm_mode = if note_mode == "replace" { "replace" } else { "append" };
        let clean_note: Option<String> = note.map(|n| n.trim().chars().take(500).collect());
        let apply_note = match clean_note.as_deref() {
            Some(n) => norm_mode == "replace" || !n.is_empty(),
            None => false,
        };
        if user_ids.is_empty() || (status.is_none() && tag.is_none() && !apply_note) {
            return Ok(0);
        }
        let mut seen = std::collections::HashSet::new();
        let unique_ids: Vec<i64> = user_ids
            .iter()
            .copied()
            .filter(|&uid| uid > 0 && seen.insert(uid))
            .collect();
        if unique_ids.is_empty() {
            return Ok(0);
        }
        let conn = self.db_conn();
        let tx = conn.unchecked_transaction()?;
        let now = now_str();
        let mut sets = vec!["updated_at = ?"];
        if status.is_some() {
            sets.push("status = ?");
        }
        if tag.is_some() {
            sets.push("tag = ?");
        }
        if apply_note {
            sets.push("note = ?");
        }
        let sql = format!("UPDATE lead_pool SET {} WHERE user_id = ?", sets.join(", "));
        let mut updated = 0usize;
        {
            let mut stmt = tx.prepare(&sql)?;
            let mut sel_note = if apply_note && norm_mode == "append" {
                Some(tx.prepare("SELECT note FROM lead_pool WHERE user_id = ?")?)
            } else {
                None
            };
            for uid in unique_ids {
                let merged_note = if apply_note {
                    let incoming = clean_note.as_deref().unwrap_or("");
                    if let Some(ref mut q) = sel_note {
                        match q.query_row([uid], |r| r.get::<_, String>(0)) {
                            Ok(existing) => Some(super::Storage::merge_crm_batch_note(
                                &existing, incoming, "append",
                            )),
                            Err(rusqlite::Error::QueryReturnedNoRows) => continue,
                            Err(e) => return Err(e.into()),
                        }
                    } else {
                        Some(super::Storage::merge_crm_batch_note("", incoming, "replace"))
                    }
                } else {
                    None
                };
                let mut vals: Vec<rusqlite::types::Value> =
                    vec![rusqlite::types::Value::Text(now.clone())];
                if let Some(st) = status {
                    vals.push(rusqlite::types::Value::Text(st.to_string()));
                }
                if let Some(t) = tag {
                    vals.push(rusqlite::types::Value::Text(t.to_string()));
                }
                if let Some(n) = merged_note {
                    vals.push(rusqlite::types::Value::Text(n));
                }
                vals.push(rusqlite::types::Value::Integer(uid));
                updated += stmt.execute(rusqlite::params_from_iter(vals))?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// 按 Telegram `user_id` 精确查询单条 CRM 线索（用于聚合收件箱头部直显客户档案及追单前状态核验）。
    pub fn get_lead_by_user_id(&self, user_id: i64) -> AppResult<Option<LeadPoolEntry>> {
        if user_id <= 0 {
            return Ok(None);
        }
        let conn = self.db_conn();
        let res = conn
            .query_row(
                "SELECT user_id, username, name, phone, source_group, source, last_seen_label,
                        is_premium, tag, status, note, created_at, updated_at,
                        COALESCE(follow_up_count, 0), COALESCE(last_contacted_at, ''), COALESCE(last_variant, '')
                 FROM lead_pool WHERE user_id = ?1",
                params![user_id],
                map_lead_pool_row,
            )
            .optional()?;
        Ok(res)
    }

    /// 记录私信触达 / 二次追单成功：更新 `last_contacted_at` 及可选话术变体归因 `last_variant`，必要时推进 `new -> contacted` 并累加 `follow_up_count`。
    pub fn record_lead_contacted_with_variant(
        &self,
        user_id: i64,
        is_followup: bool,
        variant: Option<&str>,
    ) -> AppResult<bool> {
        if user_id <= 0 {
            return Ok(false);
        }
        let conn = self.db_conn();
        let now = now_str();
        let clean_variant: String = variant
            .map(|s| s.trim().chars().take(80).collect())
            .unwrap_or_default();
        let sql = if is_followup {
            "UPDATE lead_pool
             SET status = CASE WHEN status = 'new' THEN 'contacted' ELSE status END,
                 follow_up_count = COALESCE(follow_up_count, 0) + 1,
                 last_contacted_at = ?1,
                 last_variant = CASE WHEN ?2 != '' THEN ?2 ELSE COALESCE(last_variant, '') END,
                 updated_at = ?1
             WHERE user_id = ?3"
        } else {
            "UPDATE lead_pool
             SET status = CASE WHEN status = 'new' THEN 'contacted' ELSE status END,
                 last_contacted_at = ?1,
                 last_variant = CASE WHEN ?2 != '' THEN ?2 ELSE COALESCE(last_variant, '') END,
                 updated_at = ?1
             WHERE user_id = ?3"
        };
        let n = conn.execute(sql, params![now, clean_variant, user_id])?;
        Ok(n > 0)
    }

    /// 漏斗状态单调自动推进：私信触达将 `new -> contacted`，收到客户回复/自动回复命中将 `new|contacted -> replied`，绝不降级已转化/无效线索。
    pub fn advance_lead_status_if_present(&self, user_id: i64, next_status: &str) -> AppResult<bool> {
        if user_id <= 0 {
            return Ok(false);
        }
        let conn = self.db_conn();
        let now = now_str();
        let sql = match next_status {
            "contacted" => "UPDATE lead_pool SET status = 'contacted', last_contacted_at = ?1, updated_at = ?1 WHERE user_id = ?2 AND status = 'new'",
            "replied" => "UPDATE lead_pool SET status = 'replied', updated_at = ?1 WHERE user_id = ?2 AND status IN ('new', 'contacted')",
            _ => return Ok(false),
        };
        let n = conn.execute(sql, params![now, user_id])?;
        Ok(n > 0)
    }

    pub fn lead_funnel_stats(&self) -> AppResult<LeadFunnelStats> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM lead_pool GROUP BY status")?;
        let mut stats = LeadFunnelStats::default();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (st, cnt) = row?;
            let c = cnt.max(0) as usize;
            stats.total += c;
            match st.as_str() {
                "contacted" => stats.contacted += c,
                "replied" => stats.replied += c,
                "converted" => stats.converted += c,
                "ignored" => stats.ignored += c,
                _ => stats.new_count += c,
            }
        }
        let reached = stats.contacted + stats.replied + stats.converted;
        let responded = stats.replied + stats.converted;
        if reached > 0 {
            stats.reply_rate_pct = ((responded as f64 / reached as f64) * 1000.0).round() / 10.0;
            stats.conversion_rate_pct =
                ((stats.converted as f64 / reached as f64) * 1000.0).round() / 10.0;
        }
        Ok(stats)
    }

    pub fn count_leads(&self) -> AppResult<usize> {
        let conn = self.db_conn();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM lead_pool", [], |r| r.get(0))?;
        Ok(n.max(0) as usize)
    }

    pub fn delete_leads(&self, user_ids: &[i64]) -> AppResult<usize> {
        if user_ids.is_empty() {
            return Ok(0);
        }
        let conn = self.db_conn();
        let tx = conn.unchecked_transaction()?;
        let mut removed = 0usize;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM lead_pool WHERE user_id = ?1")?;
            for &uid in user_ids {
                removed += stmt.execute(params![uid])?;
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn clear_leads(&self) -> AppResult<usize> {
        let conn = self.db_conn();
        let n = conn.execute("DELETE FROM lead_pool", [])?;
        Ok(n)
    }

    pub fn list_lead_tag_counts_raw(&self) -> AppResult<Vec<(String, usize)>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT tag, COUNT(*) FROM lead_pool WHERE TRIM(tag) != '' GROUP BY tag",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (tag, cnt) = row?;
            if cnt > 0 {
                out.push((tag, cnt as usize));
            }
        }
        Ok(out)
    }

    /// 跨全表重命名/合并或清空 CRM 线索池分组标签（`to_tag = ""` 表示清空标签；忽略 `#` 前缀与 ASCII 大小写）。
    pub fn rewrite_lead_tag(&self, from_tag: &str, to_tag: &str) -> AppResult<usize> {
        let norm_from = from_tag.trim().trim_start_matches('#').trim();
        if norm_from.is_empty() {
            return Ok(0);
        }
        let norm_to: String = to_tag
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .take(64)
            .collect();
        let conn = self.db_conn();
        let n = conn.execute(
            "UPDATE lead_pool
             SET tag = ?2, updated_at = ?3
             WHERE LOWER(TRIM(LTRIM(TRIM(tag), '#'))) = LOWER(?1)
               AND tag != ?2",
            params![norm_from, norm_to, now_str()],
        )?;
        Ok(n)
    }

    // ---------- Support Inbox Dialog Claims & Notes ----------

    pub fn list_dialog_notes(&self, account_id: Option<&str>) -> AppResult<Vec<DialogNoteRecord>> {
        let conn = self.db_conn();
        let mut out = Vec::new();
        if let Some(aid) = account_id.map(str::trim).filter(|s| !s.is_empty()) {
            let mut stmt = conn.prepare(
                "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
                 FROM dialog_notes WHERE account_id = ?1 ORDER BY updated_at DESC LIMIT 2000",
            )?;
            for row in stmt.query_map(params![aid], |r| {
                Ok(DialogNoteRecord {
                    account_id: r.get(0)?,
                    dialog_id: r.get(1)?,
                    assignee: r.get(2)?,
                    note: r.get(3)?,
                    status: r.get(4)?,
                    follow_up_at: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    updated_at: r.get(6)?,
                })
            })? {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
                 FROM dialog_notes ORDER BY updated_at DESC LIMIT 5000",
            )?;
            for row in stmt.query_map([], |r| {
                Ok(DialogNoteRecord {
                    account_id: r.get(0)?,
                    dialog_id: r.get(1)?,
                    assignee: r.get(2)?,
                    note: r.get(3)?,
                    status: r.get(4)?,
                    follow_up_at: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    updated_at: r.get(6)?,
                })
            })? {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn get_dialog_note(
        &self,
        account_id: &str,
        dialog_id: i64,
    ) -> AppResult<Option<DialogNoteRecord>> {
        let conn = self.db_conn();
        let res = conn
            .query_row(
                "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
                 FROM dialog_notes WHERE account_id = ?1 AND dialog_id = ?2",
                params![account_id, dialog_id],
                |r| {
                    Ok(DialogNoteRecord {
                        account_id: r.get(0)?,
                        dialog_id: r.get(1)?,
                        assignee: r.get(2)?,
                        note: r.get(3)?,
                        status: r.get(4)?,
                        follow_up_at: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        updated_at: r.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(res)
    }

    pub fn upsert_dialog_note(&self, rec: &DialogNoteRecord) -> AppResult<()> {
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO dialog_notes(account_id, dialog_id, assignee, note, status, follow_up_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(account_id, dialog_id) DO UPDATE SET
                assignee = excluded.assignee,
                note = excluded.note,
                status = excluded.status,
                follow_up_at = excluded.follow_up_at,
                updated_at = excluded.updated_at",
            params![
                rec.account_id,
                rec.dialog_id,
                rec.assignee,
                rec.note,
                rec.status,
                rec.follow_up_at,
                rec.updated_at,
            ],
        )?;
        Ok(())
    }

    /// 原子条件认领未认领对话：仅当记录不存在或 `TRIM(assignee) == ''` 时写入认领坐席并推进状态至 `following`
    /// （保留原有备注与回访时间），若并发已被其他坐席抢先认领则返回 `Ok(None)` 绝不覆写。
    pub fn claim_unclaimed_dialog_note(
        &self,
        account_id: &str,
        dialog_id: i64,
        assignee: &str,
        updated_at: &str,
    ) -> AppResult<Option<DialogNoteRecord>> {
        let clean_assignee = assignee.trim();
        if clean_assignee.is_empty() {
            return Ok(None);
        }
        let conn = self.db_conn();
        let existing: Option<DialogNoteRecord> = conn
            .query_row(
                "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
                 FROM dialog_notes WHERE account_id = ?1 AND dialog_id = ?2",
                params![account_id, dialog_id],
                |r| {
                    Ok(DialogNoteRecord {
                        account_id: r.get(0)?,
                        dialog_id: r.get(1)?,
                        assignee: r.get(2)?,
                        note: r.get(3)?,
                        status: r.get(4)?,
                        follow_up_at: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        updated_at: r.get(6)?,
                    })
                },
            )
            .optional()?;
        match existing {
            Some(dn) if !dn.assignee.trim().is_empty() => Ok(None),
            Some(dn) => {
                let next_status = if dn.status.trim().is_empty()
                    || dn.status == "open"
                    || dn.status == "resolved"
                {
                    "following".to_string()
                } else {
                    dn.status
                };
                let n = conn.execute(
                    "UPDATE dialog_notes
                     SET assignee = ?3, status = ?4, updated_at = ?5
                     WHERE account_id = ?1 AND dialog_id = ?2 AND TRIM(assignee) = ''",
                    params![account_id, dialog_id, clean_assignee, next_status, updated_at],
                )?;
                if n == 0 {
                    return Ok(None);
                }
                Ok(Some(DialogNoteRecord {
                    account_id: account_id.to_string(),
                    dialog_id,
                    assignee: clean_assignee.to_string(),
                    note: dn.note,
                    status: next_status,
                    follow_up_at: dn.follow_up_at,
                    updated_at: updated_at.to_string(),
                }))
            }
            None => {
                let n = conn.execute(
                    "INSERT OR IGNORE INTO dialog_notes(account_id, dialog_id, assignee, note, status, follow_up_at, updated_at)
                     VALUES(?1, ?2, ?3, '', 'following', '', ?4)",
                    params![account_id, dialog_id, clean_assignee, updated_at],
                )?;
                if n == 0 {
                    return Ok(None);
                }
                Ok(Some(DialogNoteRecord {
                    account_id: account_id.to_string(),
                    dialog_id,
                    assignee: clean_assignee.to_string(),
                    note: String::new(),
                    status: "following".to_string(),
                    follow_up_at: String::new(),
                    updated_at: updated_at.to_string(),
                }))
            }
        }
    }

    pub fn delete_dialog_note(&self, account_id: &str, dialog_id: i64) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute(
            "DELETE FROM dialog_notes WHERE account_id = ?1 AND dialog_id = ?2",
            params![account_id, dialog_id],
        )?;
        Ok(n > 0)
    }

    // ---------- Persistent Proxy Asset Pool ----------

    pub fn list_proxy_pool(&self) -> AppResult<Vec<ProxyPoolEntry>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, proxy_type, addr, port, username, password,
                    status, latency_ms, last_checked_at, last_error, note, created_at, updated_at
             FROM proxy_pool ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], map_proxy_pool_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_proxy_pool_entry(&self, id: &str) -> AppResult<Option<ProxyPoolEntry>> {
        let conn = self.db_conn();
        let row = conn
            .query_row(
                "SELECT id, name, proxy_type, addr, port, username, password,
                        status, latency_ms, last_checked_at, last_error, note, created_at, updated_at
                 FROM proxy_pool WHERE id = ?1",
                params![id],
                map_proxy_pool_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_proxy_pool_entries(&self, entries: &[ProxyPoolEntry]) -> AppResult<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let conn = self.db_conn();
        let tx = conn.unchecked_transaction()?;
        let mut count = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO proxy_pool(
                    id, name, proxy_type, addr, port, username, password,
                    status, latency_ms, last_checked_at, last_error, note, created_at, updated_at
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    proxy_type = excluded.proxy_type,
                    addr = excluded.addr,
                    port = excluded.port,
                    username = excluded.username,
                    password = excluded.password,
                    status = excluded.status,
                    latency_ms = excluded.latency_ms,
                    last_checked_at = excluded.last_checked_at,
                    last_error = excluded.last_error,
                    note = excluded.note,
                    updated_at = excluded.updated_at",
            )?;
            for e in entries {
                stmt.execute(params![
                    e.id,
                    e.name,
                    e.proxy_type.as_str(),
                    e.addr,
                    e.port as i64,
                    e.username,
                    e.password,
                    e.status,
                    e.latency_ms as i64,
                    e.last_checked_at,
                    e.last_error,
                    e.note,
                    e.created_at,
                    e.updated_at,
                ])?;
                count += 1;
            }
        }
        tx.commit()?;
        Ok(count)
    }

    pub fn update_proxy_pool_health(
        &self,
        id: &str,
        status: &str,
        latency_ms: u64,
        last_error: &str,
    ) -> AppResult<()> {
        let conn = self.db_conn();
        let now = now_str();
        conn.execute(
            "UPDATE proxy_pool
             SET status = ?1, latency_ms = ?2, last_checked_at = ?3, last_error = ?4, updated_at = ?3
             WHERE id = ?5",
            params![status, latency_ms as i64, now, last_error, id],
        )?;
        Ok(())
    }

    /// 原子定向更新代理节点名称/备注，绝不覆写并发测速写入的健康字段，也绝不复活已被删除的节点。
    pub fn update_proxy_pool_meta(
        &self,
        id: &str,
        name: Option<&str>,
        note: Option<&str>,
        updated_at: &str,
    ) -> AppResult<Option<ProxyPoolEntry>> {
        let conn = self.db_conn();
        let affected = match (name, note) {
            (Some(n), Some(nt)) => conn.execute(
                "UPDATE proxy_pool SET name = ?1, note = ?2, updated_at = ?3 WHERE id = ?4",
                params![n, nt, updated_at, id],
            )?,
            (Some(n), None) => conn.execute(
                "UPDATE proxy_pool SET name = ?1, updated_at = ?2 WHERE id = ?3",
                params![n, updated_at, id],
            )?,
            (None, Some(nt)) => conn.execute(
                "UPDATE proxy_pool SET note = ?1, updated_at = ?2 WHERE id = ?3",
                params![nt, updated_at, id],
            )?,
            (None, None) => return Ok(None),
        };
        if affected == 0 {
            return Ok(None);
        }
        let row = conn
            .query_row(
                "SELECT id, name, proxy_type, addr, port, username, password,
                        status, latency_ms, last_checked_at, last_error, note, created_at, updated_at
                 FROM proxy_pool WHERE id = ?1",
                params![id],
                map_proxy_pool_row,
            )
            .optional()?;
        Ok(row)
    }

    /// 事务化批量仅更新代理节点备注与 `updated_at`，不影响并发测速状态与延迟。
    pub fn batch_update_proxy_pool_note(
        &self,
        ids: &[String],
        note: &str,
        updated_at: &str,
    ) -> AppResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let conn = self.db_conn();
        let tx = conn.unchecked_transaction()?;
        let mut updated = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE proxy_pool SET note = ?1, updated_at = ?2 WHERE id = ?3",
            )?;
            for id in ids {
                updated += stmt.execute(params![note, updated_at, id])?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    pub fn delete_proxy_pool_entry(&self, id: &str) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute("DELETE FROM proxy_pool WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---------- AI Knowledge Base (FAQ) ----------

    pub fn list_kb_entries(&self) -> AppResult<Vec<KnowledgeBaseEntry>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, title, category, keywords_json, content, always_include, enabled, priority, created_at, updated_at
             FROM knowledge_base ORDER BY priority ASC, updated_at DESC",
        )?;
        let rows = stmt.query_map([], map_kb_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_kb_entry(&self, entry: &KnowledgeBaseEntry) -> AppResult<()> {
        let kw_json = serde_json::to_string(&entry.keywords).unwrap_or_else(|_| "[]".into());
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO knowledge_base(
                id, title, category, keywords_json, content, always_include, enabled, priority, created_at, updated_at
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
             ON CONFLICT(id) DO UPDATE SET
                title=excluded.title,
                category=excluded.category,
                keywords_json=excluded.keywords_json,
                content=excluded.content,
                always_include=excluded.always_include,
                enabled=excluded.enabled,
                priority=excluded.priority,
                updated_at=excluded.updated_at",
            params![
                entry.id,
                entry.title,
                entry.category,
                kw_json,
                entry.content,
                if entry.always_include { 1 } else { 0 },
                if entry.enabled { 1 } else { 0 },
                entry.priority,
                entry.created_at,
                entry.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn delete_kb_entry(&self, id: &str) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute("DELETE FROM knowledge_base WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---------- Open API Keys ----------

    pub fn list_api_keys(&self) -> AppResult<Vec<ApiKeyRecord>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
             FROM api_keys ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], map_api_key_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_api_key(&self, rec: &ApiKeyRecord) -> AppResult<()> {
        let tags_json = serde_json::to_string(&rec.allowed_tags).unwrap_or_else(|_| "[]".into());
        let conn = self.db_conn();
        conn.execute(
            "INSERT INTO api_keys(id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(id) DO UPDATE SET
                name=excluded.name,
                role=excluded.role,
                allowed_tags_json=excluded.allowed_tags_json,
                enabled=excluded.enabled",
            params![
                rec.id,
                rec.name,
                rec.key_prefix,
                rec.key_hash,
                rec.role,
                tags_json,
                if rec.enabled { 1 } else { 0 },
                rec.last_used_at,
                rec.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn update_api_key_atomic(
        &self,
        id: &str,
        name: Option<&str>,
        role: Option<&str>,
        allowed_tags: Option<&[String]>,
        enabled: Option<bool>,
    ) -> AppResult<Option<ApiKeyRecord>> {
        let conn = self.db_conn();
        let mut sets: Vec<String> = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(n) = name {
            vals.push(rusqlite::types::Value::Text(n.to_string()));
            sets.push(format!("name = ?{}", vals.len()));
        }
        if let Some(r) = role {
            vals.push(rusqlite::types::Value::Text(r.to_string()));
            sets.push(format!("role = ?{}", vals.len()));
        }
        if let Some(tags) = allowed_tags {
            let tags_json = serde_json::to_string(tags).unwrap_or_else(|_| "[]".into());
            vals.push(rusqlite::types::Value::Text(tags_json));
            sets.push(format!("allowed_tags_json = ?{}", vals.len()));
        }
        if let Some(en) = enabled {
            vals.push(rusqlite::types::Value::Integer(if en { 1 } else { 0 }));
            sets.push(format!("enabled = ?{}", vals.len()));
        }
        if sets.is_empty() {
            return conn
                .query_row(
                    "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
                     FROM api_keys WHERE id = ?1",
                    params![id],
                    map_api_key_row,
                )
                .optional()
                .map_err(Into::into);
        }
        vals.push(rusqlite::types::Value::Text(id.to_string()));
        let sql = format!(
            "UPDATE api_keys SET {} WHERE id = ?{}",
            sets.join(", "),
            vals.len()
        );
        let n = conn.execute(&sql, rusqlite::params_from_iter(vals.iter()))?;
        if n == 0 {
            return Ok(None);
        }
        let row = conn
            .query_row(
                "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
                 FROM api_keys WHERE id = ?1",
                params![id],
                map_api_key_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_api_key(&self, id: &str) -> AppResult<Option<ApiKeyRecord>> {
        let conn = self.db_conn();
        let row = conn
            .query_row(
                "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
                 FROM api_keys WHERE id = ?1",
                params![id],
                map_api_key_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_api_key_by_hash(&self, key_hash: &str) -> AppResult<Option<ApiKeyRecord>> {
        let conn = self.db_conn();
        let row = conn
            .query_row(
                "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
                 FROM api_keys WHERE key_hash = ?1",
                params![key_hash],
                map_api_key_row,
            )
            .optional()?;
        Ok(row)
    }

    /// 原子轮换开放 API Key 的明文密钥哈希与前缀，并清零最近调用时间；保留原 ID、名称、角色与标签范围。
    pub fn rotate_api_key(
        &self,
        id: &str,
        key_prefix: &str,
        key_hash: &str,
    ) -> AppResult<Option<ApiKeyRecord>> {
        let conn = self.db_conn();
        let n = conn.execute(
            "UPDATE api_keys SET key_prefix = ?2, key_hash = ?3, last_used_at = '' WHERE id = ?1",
            params![id, key_prefix, key_hash],
        )?;
        if n == 0 {
            return Ok(None);
        }
        let row = conn
            .query_row(
                "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
                 FROM api_keys WHERE id = ?1",
                params![id],
                map_api_key_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn touch_api_key_last_used(&self, id: &str) -> AppResult<()> {
        let conn = self.db_conn();
        conn.execute(
            "UPDATE api_keys SET last_used_at = ?2 WHERE id = ?1",
            params![id, now_str()],
        )?;
        Ok(())
    }

    pub fn toggle_api_key(&self, id: &str, enabled: bool) -> AppResult<Option<ApiKeyRecord>> {
        let conn = self.db_conn();
        let n = conn.execute(
            "UPDATE api_keys SET enabled = ?2 WHERE id = ?1",
            params![id, if enabled { 1 } else { 0 }],
        )?;
        if n == 0 {
            return Ok(None);
        }
        let row = conn
            .query_row(
                "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
                 FROM api_keys WHERE id = ?1",
                params![id],
                map_api_key_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn delete_api_key(&self, id: &str) -> AppResult<bool> {
        let conn = self.db_conn();
        let n = conn.execute("DELETE FROM api_keys WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---------- Task Logs (tasks.jsonl) ----------

    pub fn append_log(&self, phone: &str, op: &str, state: &str, note: &str) -> AppResult<LogEntry> {
        self.append_log_with_operator(phone, op, state, note, "")
    }

    pub fn append_log_with_operator(
        &self,
        phone: &str,
        op: &str,
        state: &str,
        note: &str,
        operator: &str,
    ) -> AppResult<LogEntry> {
        let entry = LogEntry {
            id: uuid::Uuid::new_v4().to_string(),
            time: now_str(),
            phone: phone.to_string(),
            op: op.to_string(),
            state: state.to_string(),
            note: note.to_string(),
            operator: operator.to_string(),
        };
        let line = serde_json::to_string(&entry).unwrap_or_else(|_| "{}".into());
        let _guard = self.logs_guard();
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&self.logs_path)?;
        writeln!(f, "{line}")?;
        Ok(entry)
    }

    pub fn read_logs(&self, limit: usize) -> AppResult<Vec<LogEntry>> {
        let _guard = self.logs_guard();
        if !self.logs_path.is_file() {
            return Ok(Vec::new());
        }
        let file = File::open(&self.logs_path)?;
        // 字节级宽容读取，防止单行非法 UTF-8 截断后续新日志；指定 limit 时用定长环形队列仅保留最新 N 条。
        if limit > 0 {
            let mut ring: VecDeque<LogEntry> = VecDeque::with_capacity(limit.min(4096));
            let _ = read_jsonl_lines_lossy(file, |trimmed| {
                if let Ok(entry) = serde_json::from_str::<LogEntry>(trimmed) {
                    if ring.len() == limit {
                        ring.pop_front();
                    }
                    ring.push_back(entry);
                }
            });
            let mut out: Vec<LogEntry> = ring.into_iter().collect();
            out.reverse();
            return Ok(out);
        }
        let mut all = Vec::new();
        let _ = read_jsonl_lines_lossy(file, |trimmed| {
            if let Ok(entry) = serde_json::from_str::<LogEntry>(trimmed) {
                all.push(entry);
            }
        });
        all.reverse();
        Ok(all)
    }

    pub fn clear_logs(&self) -> AppResult<()> {
        let _guard = self.logs_guard();
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let _f = opts.open(&self.logs_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.logs_path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn ping(&self) -> AppResult<()> {
        let conn = self.db_conn();
        let _: i64 = conn.query_row("SELECT 1", [], |r| r.get(0))?;
        Ok(())
    }

    /// 刷新 SQLite WAL 日志页到主 `.sqlite3` 文件。
    pub fn checkpoint_wal(&self) -> AppResult<()> {
        {
            let conn = self.db_conn();
            let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        }
        {
            let dedup = self.dedup_conn();
            let _ = dedup.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        }
        Ok(())
    }

    /// 在线压缩整理主库与防重库（`PRAGMA wal_checkpoint(TRUNCATE)` + `VACUUM` + `PRAGMA optimize`），
    /// 回收已删除任务/日志/防重记录留下的空闲页并汇报精确释放字节数。
    pub fn compact_databases(&self) -> AppResult<super::DbCompactReport> {
        let bundle_bytes = |p: &Path| -> u64 {
            let mut sum = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            for suffix in ["-wal", "-shm"] {
                let mut os = p.as_os_str().to_os_string();
                os.push(suffix);
                sum = sum.saturating_add(
                    std::fs::metadata(PathBuf::from(os))
                        .map(|m| m.len())
                        .unwrap_or(0),
                );
            }
            sum
        };
        let query_freelist = |c: &Connection| -> u64 {
            c.query_row("PRAGMA freelist_count", [], |r| r.get::<_, i64>(0))
                .ok()
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0)
        };

        let before_bytes = bundle_bytes(&self.db_path)
            .saturating_add(bundle_bytes(&self.dedup_db_path));

        let (freelist_before, freelist_after) = {
            let mut fl_before = 0u64;
            let mut fl_after = 0u64;
            {
                let conn = self.db_conn();
                fl_before = fl_before.saturating_add(query_freelist(&conn));
                let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
                conn.execute_batch("VACUUM;")?;
                let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
                let _ = conn.execute_batch("PRAGMA optimize;");
                fl_after = fl_after.saturating_add(query_freelist(&conn));
            }
            {
                let dedup = self.dedup_conn();
                fl_before = fl_before.saturating_add(query_freelist(&dedup));
                let _ = dedup.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
                dedup.execute_batch("VACUUM;")?;
                let _ = dedup.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
                let _ = dedup.execute_batch("PRAGMA optimize;");
                fl_after = fl_after.saturating_add(query_freelist(&dedup));
            }
            (fl_before, fl_after)
        };

        let after_bytes = bundle_bytes(&self.db_path)
            .saturating_add(bundle_bytes(&self.dedup_db_path));
        let reclaimed_bytes = before_bytes.saturating_sub(after_bytes);
        let message = if reclaimed_bytes > 0 {
            format!(
                "SQLite 数据库压缩完成（主库 + 防重库），回收 {} 字节（空闲页 {} → {}）",
                reclaimed_bytes, freelist_before, freelist_after
            )
        } else {
            format!(
                "SQLite WAL 截断与 VACUUM 整理完成（主库 + 防重库当前已紧凑，空闲页 {} → {}）",
                freelist_before, freelist_after
            )
        };

        Ok(super::DbCompactReport {
            backend: "sqlite".to_string(),
            before_bytes,
            after_bytes,
            reclaimed_bytes,
            freelist_pages_before: freelist_before,
            freelist_pages_after: freelist_after,
            tables_optimized: 2,
            message,
        })
    }

    /// 使用 SQLite 原生 `VACUUM INTO` 生成事务一致且已去碎片的热备份快照文件。
    ///
    /// 在持有连接锁期间执行在线快照导出，避免并发写入导致直接读取文件时产生半页损坏。
    pub fn snapshot_databases_to(&self, panel_dest: &Path, dedup_dest: &Path) -> AppResult<()> {
        let _ = std::fs::remove_file(panel_dest);
        let _ = std::fs::remove_file(dedup_dest);
        {
            let conn = self.db_conn();
            conn.execute(
                "VACUUM INTO ?1",
                params![panel_dest.to_string_lossy().as_ref()],
            )?;
        }
        tighten_private_file_permissions(panel_dest);
        {
            let dedup = self.dedup_conn();
            dedup.execute(
                "VACUUM INTO ?1",
                params![dedup_dest.to_string_lossy().as_ref()],
            )?;
        }
        tighten_private_file_permissions(dedup_dest);
        Ok(())
    }

    /// 回退备份方案：全程持有 SQLite 连接锁执行 `wal_checkpoint(TRUNCATE)` 并复制主库与去重库文件，防止无锁复制产生半页损坏。
    pub fn fallback_snapshot_databases_to(&self, panel_dest: &Path, dedup_dest: &Path) -> AppResult<()> {
        let _ = std::fs::remove_file(panel_dest);
        let _ = std::fs::remove_file(dedup_dest);
        {
            let conn = self.db_conn();
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            if self.db_path.is_file() {
                std::fs::copy(&self.db_path, panel_dest)?;
                tighten_private_file_permissions(panel_dest);
            }
        }
        {
            let dedup = self.dedup_conn();
            let _ = dedup.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            if self.dedup_db_path.is_file() {
                std::fs::copy(&self.dedup_db_path, dedup_dest)?;
                tighten_private_file_permissions(dedup_dest);
            }
        }
        Ok(())
    }

    /// 在 `logs_lock` 保护下复制 `tasks.jsonl` 快照，避免备份读取与并发追加或日志裁剪原子重命名产生竞态。
    pub fn copy_logs_snapshot_to(&self, dest: &Path) -> AppResult<()> {
        let _guard = self.logs_guard();
        let _ = std::fs::remove_file(dest);
        if self.logs_path.is_file() {
            std::fs::copy(&self.logs_path, dest)?;
            tighten_private_file_permissions(dest);
        }
        Ok(())
    }

    pub fn get_meta_value(&self, key: &str) -> AppResult<Option<String>> {
        let conn = self.db_conn();
        let val: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn set_meta_value(&self, key: &str, value: &str) -> AppResult<()> {
        let conn = self.db_conn();
        if value.is_empty() {
            conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        } else {
            conn.execute(
                "INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)",
                params![key, value],
            )?;
        }
        Ok(())
    }

    pub fn get_token_version(&self) -> AppResult<i64> {
        let conn = self.db_conn();
        let val: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'auth_token_version'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(val
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(1)
            .max(1))
    }

    pub fn bump_token_version(&self) -> AppResult<i64> {
        let conn = self.db_conn();
        let cur: i64 = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'auth_token_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(1)
            .max(1);
        let next = cur.saturating_add(1);
        conn.execute(
            "INSERT OR REPLACE INTO settings(key, value) VALUES('auth_token_version', ?1)",
            params![next.to_string()],
        )?;
        Ok(next)
    }

    pub fn delete_finished_tasks(&self, protected_ids: &[String]) -> AppResult<Vec<String>> {
        let conn = self.db_conn();
        let mut stmt = conn.prepare(
            "SELECT id FROM tasks WHERE status NOT IN ('执行中', '正在停止', '已中断，待继续')",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut candidates = Vec::new();
        for r in rows {
            let id = r?;
            if !protected_ids.iter().any(|p| p == &id) {
                candidates.push(id);
            }
        }
        drop(stmt);
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        // 单事务内先按状态条件原子删除任务行，再级联清理 task_items，防止并发恢复为执行中的任务被误删明细
        let tx = conn.unchecked_transaction()?;
        let mut deleted = Vec::new();
        {
            let mut del_task = tx.prepare_cached(
                "DELETE FROM tasks WHERE id=?1 AND status NOT IN ('执行中', '正在停止', '已中断，待继续')",
            )?;
            let mut del_items = tx.prepare_cached("DELETE FROM task_items WHERE task_id=?1")?;
            for id in candidates {
                if del_task.execute(params![&id])? > 0 {
                    del_items.execute(params![&id])?;
                    deleted.push(id);
                }
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn query_logs(
        &self,
        filter: &super::LogFilter,
        limit: usize,
    ) -> AppResult<Vec<LogEntry>> {
        let _guard = self.logs_guard();
        if !self.logs_path.is_file() {
            return Ok(Vec::new());
        }
        let file = File::open(&self.logs_path)?;
        // 边流式宽容解析边过滤；指定 limit 时仅维护最新 N 条命中记录的环形队列，避免全文件未命中日志常驻内存
        if limit > 0 {
            let mut ring: VecDeque<LogEntry> = VecDeque::with_capacity(limit.min(4096));
            let _ = read_jsonl_lines_lossy(file, |trimmed| {
                if let Ok(entry) = serde_json::from_str::<LogEntry>(trimmed) {
                    if filter.matches(&entry) {
                        if ring.len() == limit {
                            ring.pop_front();
                        }
                        ring.push_back(entry);
                    }
                }
            });
            let mut out: Vec<LogEntry> = ring.into_iter().collect();
            out.reverse();
            return Ok(out);
        }
        let mut out = Vec::new();
        let _ = read_jsonl_lines_lossy(file, |trimmed| {
            if let Ok(entry) = serde_json::from_str::<LogEntry>(trimmed) {
                if filter.matches(&entry) {
                    out.push(entry);
                }
            }
        });
        out.reverse();
        Ok(out)
    }

    pub fn prune_old_logs(&self, max_keep: usize) -> AppResult<usize> {
        if max_keep == 0 {
            return Ok(0);
        }
        let _guard = self.logs_guard();
        if !self.logs_path.is_file() {
            return Ok(0);
        }
        let file = File::open(&self.logs_path)?;
        // 使用定长环形队列 + 字节级宽容读取仅保留最新 max_keep 条非空日志，防止单行损坏 UTF-8 导致所有后续新日志被裁剪销毁
        let mut ring: VecDeque<String> = VecDeque::with_capacity(max_keep.min(16_384));
        let mut total_lines = 0usize;
        read_jsonl_lines_lossy(file, |trimmed| {
            total_lines += 1;
            if ring.len() == max_keep {
                ring.pop_front();
            }
            ring.push_back(trimmed.to_string());
        })?;
        if total_lines <= max_keep {
            return Ok(0);
        }
        let drop_count = total_lines - ring.len();
        let tmp = self
            .logs_path
            .with_extension(format!("jsonl.{}.tmp", uuid::Uuid::new_v4()));
        let write_res = (|| -> std::io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut out = opts.open(&tmp)?;
            for line in &ring {
                writeln!(out, "{line}")?;
            }
            out.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        if let Err(e) = std::fs::rename(&tmp, &self.logs_path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(drop_count)
    }
}

fn map_account_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AccountRecord> {
    let conn_json: String = r.get(13)?;
    let connection: AccountConnection = serde_json::from_str(&conn_json).unwrap_or_default();
    let is_master: i32 = r.get(15)?;
    let tags: Vec<String> = r
        .get::<_, String>(18)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let restriction_until: String = r.get::<_, String>(19).unwrap_or_default();
    Ok(AccountRecord {
        id: r.get(0)?,
        session_path: r.get(1)?,
        json_path: r.get(2)?,
        phone: r.get(3)?,
        fingerprint: r.get(4)?,
        name: r.get(5)?,
        username: r.get(6)?,
        status: r.get(7)?,
        about: r.get(8)?,
        restriction_status: r.get(9)?,
        restriction_checked_at: r.get(10)?,
        restriction_note: r.get(11)?,
        restriction_raw: r.get(12)?,
        restriction_until,
        connection,
        remark: r.get(14)?,
        tags,
        is_master: is_master != 0,
        created_at: r.get(16)?,
        updated_at: r.get(17)?,
    })
}

fn map_panel_user_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PanelUser> {
    let enabled: i32 = r.get(4)?;
    let token_version: i64 = r.get(8).unwrap_or(1).max(1);
    let tags_json: String = r.get(9).unwrap_or_else(|_| "[]".to_string());
    Ok(PanelUser {
        id: r.get(0)?,
        username: r.get(1)?,
        password_hash: r.get(2)?,
        role: r.get(3)?,
        enabled: enabled != 0,
        remark: r.get(5)?,
        token_version,
        allowed_tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

fn map_auto_reply_rule_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AutoReplyRule> {
    let enabled: i32 = r.get(2)?;
    let kw_json: String = r.get(5)?;
    let ex_json: String = r.get(6)?;
    let notify: i32 = r.get(9)?;
    let cd: i64 = r.get(10)?;
    let parse_mode: String = r.get(13).unwrap_or_else(|_| "plain".to_string());
    let ai_enabled: i32 = r.get(14).unwrap_or(0);
    let ai_prompt: String = r.get(15).unwrap_or_default();
    let file_path: Option<String> = r.get(16).unwrap_or(None);
    let no_webpage: i32 = r.get(17).unwrap_or(0);
    let auto_lead_tag: String = r.get(18).unwrap_or_default();
    let auto_lead_status: String = r.get(19).unwrap_or_default();
    let auto_assign_to: String = r.get(20).unwrap_or_default();
    let scene_raw: String = r.get(21).unwrap_or_else(|_| "all".to_string());
    let scene = match scene_raw.trim() {
        "dm" => "dm".to_string(),
        "group" => "group".to_string(),
        _ => "all".to_string(),
    };
    let acc_tags_json: String = r.get(22).unwrap_or_else(|_| "[]".to_string());
    let kb_cats_json: String = r.get(23).unwrap_or_else(|_| "[]".to_string());
    Ok(AutoReplyRule {
        id: r.get(0)?,
        name: r.get(1)?,
        enabled: enabled != 0,
        priority: r.get(3)?,
        match_mode: r.get(4)?,
        keywords: serde_json::from_str(&kw_json).unwrap_or_default(),
        exclude_keywords: serde_json::from_str(&ex_json).unwrap_or_default(),
        reply_text: r.get(7)?,
        parse_mode: if parse_mode.trim().is_empty() {
            "plain".to_string()
        } else {
            parse_mode
        },
        image_path: r.get(8)?,
        file_path,
        no_webpage: no_webpage != 0,
        notify_on_hit: notify != 0,
        cooldown_minutes: cd.max(0) as u64,
        ai_enabled: ai_enabled != 0,
        ai_prompt,
        auto_lead_tag,
        auto_lead_status,
        auto_assign_to,
        scene,
        account_tags: serde_json::from_str(&acc_tags_json).unwrap_or_default(),
        kb_categories: serde_json::from_str(&kb_cats_json).unwrap_or_default(),
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

fn map_kb_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<KnowledgeBaseEntry> {
    let kw_json: String = r.get(3)?;
    let always_inc: i32 = r.get(5)?;
    let enabled: i32 = r.get(6)?;
    Ok(KnowledgeBaseEntry {
        id: r.get(0)?,
        title: r.get(1)?,
        category: r.get(2)?,
        keywords: serde_json::from_str(&kw_json).unwrap_or_default(),
        content: r.get(4)?,
        always_include: always_inc != 0,
        enabled: enabled != 0,
        priority: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

fn map_api_key_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeyRecord> {
    let tags_json: String = r.get(5)?;
    let enabled: i32 = r.get(6)?;
    Ok(ApiKeyRecord {
        id: r.get(0)?,
        name: r.get(1)?,
        key_prefix: r.get(2)?,
        key_hash: r.get(3)?,
        role: r.get(4)?,
        allowed_tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        enabled: enabled != 0,
        last_used_at: r.get(7)?,
        created_at: r.get(8)?,
    })
}

fn map_proxy_pool_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ProxyPoolEntry> {
    let pt_str: String = r.get(2)?;
    let port: i64 = r.get(4)?;
    let lat: i64 = r.get(8)?;
    Ok(ProxyPoolEntry {
        id: r.get(0)?,
        name: r.get(1)?,
        proxy_type: if pt_str.eq_ignore_ascii_case("http") {
            ProxyType::Http
        } else {
            ProxyType::Socks5
        },
        addr: r.get(3)?,
        port: port.clamp(1, 65535) as u16,
        username: r.get(5)?,
        password: r.get(6)?,
        status: r.get(7)?,
        latency_ms: lat.max(0) as u64,
        last_checked_at: r.get(9)?,
        last_error: r.get(10)?,
        note: r.get(11)?,
        created_at: r.get(12)?,
        updated_at: r.get(13)?,
    })
}

fn map_lead_pool_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LeadPoolEntry> {
    let prem: i32 = r.get(7)?;
    let status: String = r.get(9)?;
    let follow_up_count: i64 = r.get(13).unwrap_or(0);
    let last_contacted_at: String = r.get(14).unwrap_or_default();
    let last_variant: String = r.get(15).unwrap_or_default();
    Ok(LeadPoolEntry {
        user_id: r.get(0)?,
        username: r.get(1)?,
        name: r.get(2)?,
        phone: r.get(3)?,
        source_group: r.get(4)?,
        source: r.get(5)?,
        last_seen_label: r.get(6)?,
        is_premium: prem != 0,
        tag: r.get(8)?,
        status: if status.trim().is_empty() {
            "new".to_string()
        } else {
            status
        },
        note: r.get(10)?,
        follow_up_count: follow_up_count.max(0) as u32,
        last_contacted_at,
        last_variant,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

fn map_scheduled_job_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledJob> {
    let enabled: i32 = r.get(6)?;
    let pj: String = r.get(7)?;
    Ok(ScheduledJob {
        id: r.get(0)?,
        name: r.get(1)?,
        job_type: r.get(2)?,
        schedule_kind: r.get(3)?,
        run_at: r.get(4)?,
        daily_time: r.get(5)?,
        enabled: enabled != 0,
        payload: serde_json::from_str(&pj).unwrap_or_else(|_| serde_json::json!({})),
        last_run_at: r.get(8)?,
        last_status: r.get(9)?,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

fn map_task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    let kind_str: String = r.get(2)?;
    let kind = TaskKind::from_str(&kind_str).unwrap_or(TaskKind::Broadcast);
    let cfg_str: String = r.get(14)?;
    let stats_str: String = r.get(15)?;
    Ok(TaskRecord {
        id: r.get(0)?,
        name: r.get(1)?,
        kind,
        status: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
        hold_until: r.get(6)?,
        summary: r.get(7)?,
        countdown: r.get(8)?,
        total: r.get::<_, i64>(9)?.max(0) as usize,
        processed: r.get::<_, i64>(10)?.max(0) as usize,
        succeeded: r.get::<_, i64>(11)?.max(0) as usize,
        failed: r.get::<_, i64>(12)?.max(0) as usize,
        skipped: r.get::<_, i64>(13)?.max(0) as usize,
        config: serde_json::from_str(&cfg_str).unwrap_or(serde_json::Value::Null),
        stats: serde_json::from_str(&stats_str).unwrap_or(serde_json::Value::Null),
    })
}
