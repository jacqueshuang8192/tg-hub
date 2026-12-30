//! MySQL / MariaDB (`utf8mb4` + InnoDB) 外部数据库持久化实现。
//!
//! - 启动时自动建表并按需补齐缺失索引，支持崩溃恢复、SQL 级日志条件筛选下推与定期清理；
//! - 使用事务和原子 `INSERT IGNORE` 保证多任务并发私信防重与幂等迁移；
//! - 针对密码协议不匹配、权限拒绝、库不存在等常见连接错误提供精准中文诊断提示。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use mysql::prelude::Queryable;
use mysql::{Conn, Opts, OptsBuilder, Pool, PoolConstraints, PoolOpts, PooledConn, Row, TxOpts, Value};

use crate::error::{AppError, AppResult};
use crate::models::{
    AccountConnection, AccountRecord, ApiKeyRecord, AppSettings, AutoReplyRule, BroadcastTarget,
    DailyQuotaKind, DailyQuotaRow, DedupEntry, DialogNoteRecord, JoinedGroupInfo,
    KnowledgeBaseEntry, LeadFunnelStats, LeadPoolEntry, LogEntry, MessageTemplate, PanelUser,
    ProxyPoolEntry, ProxyType, ScheduledJob, TargetPreset, TaskItemRecord, TaskKind, TaskRecord,
};

use super::sqlite_store::SqliteSnapshot;
use super::{MysqlTestResult, SqliteMigrationReport, Storage, escape_like_pattern, now_str};

/// 按 Unicode 字符数安全截断写入 MySQL `VARCHAR(N)` 列的文本，避免严格模式（`STRICT_TRANS_TABLES`）下因超长报错中止更新。
fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars).collect()
    }
}

pub struct MysqlStore {
    pool: Pool,
}

pub fn normalize_mysql_dsn(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("MySQL 连接地址不能为空"));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("mariadb://") {
        Ok(format!("mysql://{}", &trimmed["mariadb://".len()..]))
    } else if lower.starts_with("mysql://") {
        Ok(format!("mysql://{}", &trimmed["mysql://".len()..]))
    } else {
        Err(AppError::bad_request(
            "MySQL 连接地址需以 mysql:// 或 mariadb:// 开头",
        ))
    }
}

fn build_opts(dsn: &str, connect_secs: u64, io_secs: u64, pooled: bool) -> AppResult<OptsBuilder> {
    let normalized = normalize_mysql_dsn(dsn)?;
    let opts = Opts::from_url(&normalized)
        .map_err(|e| AppError::bad_request(format!("MySQL 连接地址解析失败: {e}")))?;
    let mut builder = OptsBuilder::from_opts(opts)
        .tcp_connect_timeout(Some(Duration::from_secs(connect_secs)))
        .read_timeout(Some(Duration::from_secs(io_secs)))
        .write_timeout(Some(Duration::from_secs(io_secs)))
        .tcp_keepalive_time_ms(Some(60_000))
        .stmt_cache_size(Some(64))
        .init(vec!["SET NAMES utf8mb4".to_string()]);
    if pooled {
        if let Some(constraints) = PoolConstraints::new(1, 16) {
            // 启用连接池复用重置与 TCP Keepalive，降低空闲断链与脏会话风险
            builder = builder.pool_opts(
                PoolOpts::new()
                    .with_constraints(constraints)
                    .with_reset_connection(true),
            );
        }
    }
    Ok(builder)
}

fn format_mysql_connect_error(e: &mysql::Error) -> String {
    let raw = e.to_string();
    if raw.contains("sha256_password") {
        return "连接 MySQL 失败：账号不存在或该用户启用了旧版 sha256_password 认证（请核对用户名/密码，或改用 caching_sha2_password / mysql_native_password）".to_string();
    }
    if raw.contains("Access denied") {
        return format!("MySQL 认证被拒绝（请检查用户名、密码及远程访问权限）: {raw}");
    }
    if raw.contains("Unknown database") {
        return format!("目标数据库不存在，请先在 MySQL 中执行 CREATE DATABASE 后再试: {raw}");
    }
    format!("连接 MySQL 失败: {raw}")
}

/// Test a MySQL / MariaDB DSN without leaving a background pool running.
pub fn test_mysql_dsn(dsn: &str) -> AppResult<MysqlTestResult> {
    let started = Instant::now();
    let builder = build_opts(dsn, 8, 10, false)?;
    let mut conn = match Conn::new(builder) {
        Ok(c) => c,
        Err(e) => {
            return Ok(MysqlTestResult {
                ok: false,
                latency_ms: started.elapsed().as_millis() as u64,
                server_version: String::new(),
                database: String::new(),
                message: format_mysql_connect_error(&e),
            });
        }
    };
    let row: Option<(String, String)> = conn
        .query_first("SELECT VERSION(), COALESCE(DATABASE(), '')")
        .map_err(|e| AppError::internal(format!("MySQL 握手查询失败: {e}")))?;
    let latency_ms = started.elapsed().as_millis() as u64;
    let (server_version, database) = row.unwrap_or_default();
    let message = if database.is_empty() {
        format!(
            "连接成功（{server_version}，{latency_ms}ms），但连接串未指定数据库名，请在地址末尾加上 /tg_panel"
        )
    } else {
        format!("连接成功 · {server_version} · 数据库 {database} · {latency_ms}ms")
    };
    Ok(MysqlTestResult {
        ok: true,
        latency_ms,
        server_version,
        database,
        message,
    })
}

impl MysqlStore {
    pub fn open(dsn: &str) -> AppResult<Self> {
        let builder = build_opts(dsn, 10, 30, true)?;
        let pool = Pool::new(builder)?;
        let mut conn = pool.try_get_conn(Duration::from_secs(15))?;

        let db_name: Option<String> = conn
            .query_first::<String, _>("SELECT COALESCE(DATABASE(), '')")?
            .filter(|s| !s.trim().is_empty());
        if db_name.is_none() {
            return Err(AppError::bad_request(
                "MySQL 连接地址必须指定数据库名，例如 mysql://user:pass@127.0.0.1:3306/tg_panel",
            ));
        }

        Self::init_schema(&mut conn)?;
        Self::run_crash_recovery(&mut conn)?;

        Ok(Self { pool })
    }

    fn conn(&self) -> AppResult<PooledConn> {
        Ok(self.pool.try_get_conn(Duration::from_secs(15))?)
    }

    fn init_schema(conn: &mut PooledConn) -> AppResult<()> {
        let ddls = [
            "CREATE TABLE IF NOT EXISTS accounts (
                id VARCHAR(191) NOT NULL PRIMARY KEY,
                session_path VARCHAR(512) NOT NULL,
                json_path VARCHAR(512) NOT NULL DEFAULT '',
                phone VARCHAR(64) NOT NULL DEFAULT '',
                fingerprint VARCHAR(191) NOT NULL DEFAULT '',
                name VARCHAR(255) NOT NULL DEFAULT '',
                username VARCHAR(255) NOT NULL DEFAULT '',
                status VARCHAR(64) NOT NULL DEFAULT '未检测',
                about TEXT NULL,
                restriction_status VARCHAR(64) NOT NULL DEFAULT '',
                restriction_checked_at VARCHAR(32) NOT NULL DEFAULT '',
                restriction_note TEXT NOT NULL,
                restriction_raw LONGTEXT NOT NULL,
                restriction_until VARCHAR(32) NOT NULL DEFAULT '',
                connection_json LONGTEXT NOT NULL,
                remark VARCHAR(255) NOT NULL DEFAULT '',
                is_master TINYINT(1) NOT NULL DEFAULT 0,
                tags_json LONGTEXT NULL,
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                UNIQUE KEY uk_accounts_session_path (session_path),
                KEY idx_accounts_phone (phone),
                KEY idx_accounts_created (created_at)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS settings (
                `key` VARCHAR(191) NOT NULL PRIMARY KEY,
                value LONGTEXT NOT NULL
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS joined_groups_cache (
                account_id VARCHAR(191) NOT NULL PRIMARY KEY,
                fetched_at VARCHAR(32) NOT NULL,
                complete TINYINT(1) NOT NULL DEFAULT 0,
                note TEXT NOT NULL,
                groups_json LONGTEXT NOT NULL
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS tasks (
                id VARCHAR(191) NOT NULL PRIMARY KEY,
                name VARCHAR(255) NOT NULL,
                kind VARCHAR(64) NOT NULL,
                status VARCHAR(64) NOT NULL,
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                hold_until DOUBLE NOT NULL DEFAULT 0,
                summary TEXT NOT NULL,
                countdown VARCHAR(128) NOT NULL DEFAULT '',
                total BIGINT NOT NULL DEFAULT 0,
                processed BIGINT NOT NULL DEFAULT 0,
                succeeded BIGINT NOT NULL DEFAULT 0,
                failed BIGINT NOT NULL DEFAULT 0,
                skipped BIGINT NOT NULL DEFAULT 0,
                config_json LONGTEXT NOT NULL,
                stats_json LONGTEXT NOT NULL,
                KEY idx_tasks_created (created_at),
                KEY idx_tasks_status (status)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS task_items (
                task_id VARCHAR(191) NOT NULL,
                item_key VARCHAR(191) NOT NULL,
                seq BIGINT NOT NULL DEFAULT 0,
                account_label VARCHAR(255) NOT NULL DEFAULT '',
                target_label VARCHAR(255) NOT NULL DEFAULT '',
                state VARCHAR(64) NOT NULL DEFAULT '',
                note LONGTEXT NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                PRIMARY KEY (task_id, item_key),
                KEY idx_task_items_task_seq (task_id, seq),
                CONSTRAINT fk_task_items_task FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS message_templates (
                id VARCHAR(191) NOT NULL PRIMARY KEY,
                name VARCHAR(255) NOT NULL,
                category VARCHAR(64) NOT NULL DEFAULT 'all',
                content LONGTEXT NOT NULL,
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                KEY idx_templates_updated (updated_at)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS target_presets (
                id VARCHAR(191) NOT NULL PRIMARY KEY,
                name VARCHAR(255) NOT NULL,
                targets_json LONGTEXT NOT NULL,
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                KEY idx_presets_updated (updated_at)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS scheduled_jobs (
                id VARCHAR(191) NOT NULL PRIMARY KEY,
                name VARCHAR(255) NOT NULL,
                job_type VARCHAR(64) NOT NULL,
                schedule_kind VARCHAR(32) NOT NULL,
                run_at VARCHAR(32) NOT NULL DEFAULT '',
                daily_time VARCHAR(16) NOT NULL DEFAULT '',
                enabled TINYINT(1) NOT NULL DEFAULT 1,
                payload_json LONGTEXT NOT NULL,
                last_run_at VARCHAR(32) NOT NULL DEFAULT '',
                last_status VARCHAR(255) NOT NULL DEFAULT '',
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                KEY idx_schedules_created (created_at)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS dedup_recipients (
                user_id BIGINT NOT NULL PRIMARY KEY,
                status VARCHAR(32) NOT NULL,
                sender_id BIGINT NOT NULL DEFAULT 0,
                updated VARCHAR(32) NOT NULL,
                KEY idx_dedup_updated (updated),
                KEY idx_dedup_status (status)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS task_logs (
                seq BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
                id VARCHAR(64) NOT NULL,
                time VARCHAR(32) NOT NULL,
                phone VARCHAR(64) NOT NULL DEFAULT '',
                op VARCHAR(255) NOT NULL DEFAULT '',
                state VARCHAR(64) NOT NULL DEFAULT '',
                note LONGTEXT NOT NULL,
                operator VARCHAR(128) NOT NULL DEFAULT '',
                UNIQUE KEY uk_task_logs_id (id),
                KEY idx_task_logs_time (time),
                KEY idx_task_logs_operator_time (operator, time)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS panel_users (
                id VARCHAR(191) NOT NULL PRIMARY KEY,
                username VARCHAR(191) NOT NULL,
                password_hash VARCHAR(255) NOT NULL,
                role VARCHAR(32) NOT NULL DEFAULT 'operator',
                enabled TINYINT(1) NOT NULL DEFAULT 1,
                remark VARCHAR(255) NOT NULL DEFAULT '',
                token_version BIGINT NOT NULL DEFAULT 1,
                allowed_tags_json LONGTEXT NULL,
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                UNIQUE KEY uk_panel_users_username (username)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS auto_reply_rules (
                id VARCHAR(191) NOT NULL PRIMARY KEY,
                name VARCHAR(255) NOT NULL,
                enabled TINYINT(1) NOT NULL DEFAULT 1,
                priority INT NOT NULL DEFAULT 10,
                match_mode VARCHAR(32) NOT NULL DEFAULT 'contains',
                keywords_json LONGTEXT NOT NULL,
                exclude_keywords_json LONGTEXT NOT NULL,
                reply_text LONGTEXT NOT NULL,
                parse_mode VARCHAR(32) NOT NULL DEFAULT 'plain',
                image_path TEXT NULL,
                file_path TEXT NULL,
                no_webpage TINYINT(1) NOT NULL DEFAULT 0,
                notify_on_hit TINYINT(1) NOT NULL DEFAULT 0,
                cooldown_minutes BIGINT NOT NULL DEFAULT 60,
                ai_enabled TINYINT(1) NOT NULL DEFAULT 0,
                ai_prompt LONGTEXT NULL,
                auto_lead_tag VARCHAR(64) NOT NULL DEFAULT '',
                auto_lead_status VARCHAR(32) NOT NULL DEFAULT '',
                auto_assign_to VARCHAR(64) NOT NULL DEFAULT '',
                scene VARCHAR(16) NOT NULL DEFAULT 'all',
                account_tags_json TEXT NULL,
                kb_categories_json TEXT NULL,
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                KEY idx_auto_reply_priority (priority)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS auto_reply_cooldowns (
                account_id VARCHAR(191) NOT NULL,
                user_id BIGINT NOT NULL,
                rule_id VARCHAR(191) NOT NULL,
                last_replied_at_ts BIGINT NOT NULL,
                PRIMARY KEY (account_id, user_id, rule_id),
                KEY idx_ar_cooldowns_ts (last_replied_at_ts)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS lead_pool (
                user_id BIGINT NOT NULL PRIMARY KEY,
                username VARCHAR(191) NOT NULL DEFAULT '',
                name VARCHAR(255) NOT NULL DEFAULT '',
                phone VARCHAR(64) NOT NULL DEFAULT '',
                source_group VARCHAR(255) NOT NULL DEFAULT '',
                source VARCHAR(64) NOT NULL DEFAULT '',
                last_seen_label VARCHAR(64) NOT NULL DEFAULT '',
                is_premium TINYINT(1) NOT NULL DEFAULT 0,
                tag VARCHAR(64) NOT NULL DEFAULT '',
                status VARCHAR(32) NOT NULL DEFAULT 'new',
                note VARCHAR(512) NOT NULL DEFAULT '',
                follow_up_count INT NOT NULL DEFAULT 0,
                last_contacted_at VARCHAR(32) NOT NULL DEFAULT '',
                last_variant VARCHAR(128) NOT NULL DEFAULT '',
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                KEY idx_lead_pool_tag (tag),
                KEY idx_lead_pool_status (status),
                KEY idx_lead_pool_premium (is_premium),
                KEY idx_lead_pool_updated (updated_at)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS dialog_notes (
                account_id VARCHAR(191) NOT NULL,
                dialog_id BIGINT NOT NULL,
                assignee VARCHAR(64) NOT NULL DEFAULT '',
                note VARCHAR(512) NOT NULL DEFAULT '',
                status VARCHAR(32) NOT NULL DEFAULT 'open',
                follow_up_at VARCHAR(32) NOT NULL DEFAULT '',
                updated_at VARCHAR(32) NOT NULL,
                PRIMARY KEY (account_id, dialog_id),
                KEY idx_dialog_notes_updated (updated_at),
                KEY idx_dialog_notes_follow_up (follow_up_at),
                KEY idx_dialog_notes_assignee (assignee)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS proxy_pool (
                id VARCHAR(64) NOT NULL PRIMARY KEY,
                name VARCHAR(128) NOT NULL DEFAULT '',
                proxy_type VARCHAR(16) NOT NULL DEFAULT 'socks5',
                addr VARCHAR(255) NOT NULL,
                port INT NOT NULL,
                username VARCHAR(512) NOT NULL DEFAULT '',
                password VARCHAR(512) NOT NULL DEFAULT '',
                status VARCHAR(32) NOT NULL DEFAULT 'untested',
                latency_ms BIGINT NOT NULL DEFAULT 0,
                last_checked_at VARCHAR(32) NOT NULL DEFAULT '',
                last_error VARCHAR(255) NOT NULL DEFAULT '',
                note VARCHAR(255) NOT NULL DEFAULT '',
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                KEY idx_proxy_pool_status (status)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS account_daily_quotas (
                account_id VARCHAR(191) NOT NULL,
                day VARCHAR(16) NOT NULL,
                direct_sent BIGINT NOT NULL DEFAULT 0,
                broadcast_sent BIGINT NOT NULL DEFAULT 0,
                group_joins BIGINT NOT NULL DEFAULT 0,
                group_invites BIGINT NOT NULL DEFAULT 0,
                updated_at VARCHAR(32) NOT NULL,
                PRIMARY KEY (account_id, day),
                KEY idx_daily_quotas_day (day)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS knowledge_base (
                id VARCHAR(191) NOT NULL PRIMARY KEY,
                title VARCHAR(255) NOT NULL,
                category VARCHAR(64) NOT NULL DEFAULT '',
                keywords_json LONGTEXT NOT NULL,
                content LONGTEXT NOT NULL,
                always_include TINYINT(1) NOT NULL DEFAULT 0,
                enabled TINYINT(1) NOT NULL DEFAULT 1,
                priority INT NOT NULL DEFAULT 10,
                created_at VARCHAR(32) NOT NULL,
                updated_at VARCHAR(32) NOT NULL,
                KEY idx_kb_priority (priority)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
            "CREATE TABLE IF NOT EXISTS api_keys (
                id VARCHAR(191) NOT NULL PRIMARY KEY,
                name VARCHAR(255) NOT NULL,
                key_prefix VARCHAR(32) NOT NULL,
                key_hash VARCHAR(128) NOT NULL,
                role VARCHAR(32) NOT NULL DEFAULT 'operator',
                allowed_tags_json LONGTEXT NULL,
                enabled TINYINT(1) NOT NULL DEFAULT 1,
                last_used_at VARCHAR(32) NOT NULL DEFAULT '',
                created_at VARCHAR(32) NOT NULL,
                UNIQUE KEY uk_api_keys_hash (key_hash)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci",
        ];

        for ddl in ddls {
            conn.query_drop(ddl)?;
        }
        // 幂等列迁移：兼容旧库结构（若列已存在则忽略 Duplicate column 错误）
        let _ = conn.query_drop("ALTER TABLE accounts ADD COLUMN tags_json LONGTEXT NULL");
        let _ = conn.query_drop(
            "ALTER TABLE accounts ADD COLUMN restriction_until VARCHAR(32) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE task_logs ADD COLUMN operator VARCHAR(64) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE panel_users ADD COLUMN token_version BIGINT NOT NULL DEFAULT 1",
        );
        let _ = conn.query_drop(
            "ALTER TABLE panel_users ADD COLUMN allowed_tags_json VARCHAR(1024) NOT NULL DEFAULT '[]'",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN parse_mode VARCHAR(32) NOT NULL DEFAULT 'plain'",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN ai_enabled TINYINT(1) NOT NULL DEFAULT 0",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN ai_prompt LONGTEXT NULL",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN file_path TEXT NULL",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN no_webpage TINYINT(1) NOT NULL DEFAULT 0",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN auto_lead_tag VARCHAR(64) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN auto_lead_status VARCHAR(32) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN auto_assign_to VARCHAR(64) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN scene VARCHAR(16) NOT NULL DEFAULT 'all'",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN account_tags_json TEXT NULL",
        );
        let _ = conn.query_drop(
            "ALTER TABLE auto_reply_rules ADD COLUMN kb_categories_json TEXT NULL",
        );
        let _ = conn.query_drop(
            "ALTER TABLE account_daily_quotas ADD COLUMN group_invites BIGINT NOT NULL DEFAULT 0",
        );
        let _ = conn.query_drop(
            "ALTER TABLE lead_pool ADD COLUMN status VARCHAR(32) NOT NULL DEFAULT 'new'",
        );
        let _ = conn.query_drop(
            "ALTER TABLE lead_pool ADD COLUMN note VARCHAR(512) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE lead_pool ADD COLUMN follow_up_count INT NOT NULL DEFAULT 0",
        );
        let _ = conn.query_drop(
            "ALTER TABLE lead_pool ADD COLUMN last_contacted_at VARCHAR(32) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE lead_pool ADD COLUMN last_variant VARCHAR(128) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE dialog_notes ADD COLUMN follow_up_at VARCHAR(32) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop("ALTER TABLE lead_pool ADD KEY idx_lead_pool_status (status)");
        let _ = conn.query_drop("ALTER TABLE lead_pool ADD KEY idx_lead_pool_premium (is_premium)");
        let _ = conn.query_drop("ALTER TABLE dialog_notes ADD KEY idx_dialog_notes_follow_up (follow_up_at)");
        let _ = conn.query_drop("ALTER TABLE dialog_notes ADD KEY idx_dialog_notes_assignee (assignee)");
        let _ = conn.query_drop("ALTER TABLE task_logs ADD KEY idx_task_logs_operator_time (operator, time)");
        let _ = conn.query_drop(
            "ALTER TABLE api_keys ADD COLUMN allowed_tags_json LONGTEXT NULL",
        );
        // 升级旧库的 allowed_tags_json 为 LONGTEXT，防止大量标签 JSON 超过 VARCHAR(1024) 触发严格模式截断报错
        let _ = conn.query_drop(
            "ALTER TABLE panel_users MODIFY COLUMN allowed_tags_json LONGTEXT NULL",
        );
        let _ = conn.query_drop(
            "ALTER TABLE api_keys MODIFY COLUMN allowed_tags_json LONGTEXT NULL",
        );
        // 同步放宽旧库 proxy_pool 鉴权凭据至 VARCHAR(512)（对齐 validate_proxy 512 字节上限）及 task_logs.operator 至 VARCHAR(128)
        let _ = conn.query_drop(
            "ALTER TABLE proxy_pool MODIFY COLUMN username VARCHAR(512) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE proxy_pool MODIFY COLUMN password VARCHAR(512) NOT NULL DEFAULT ''",
        );
        let _ = conn.query_drop(
            "ALTER TABLE task_logs MODIFY COLUMN operator VARCHAR(128) NOT NULL DEFAULT ''",
        );
        Ok(())
    }

    fn run_crash_recovery(conn: &mut PooledConn) -> AppResult<()> {
        let now = now_str();
        let mut tx = conn.start_transaction(TxOpts::default())?;
        tx.exec_drop(
            "UPDATE task_items ti
             INNER JOIN tasks t ON ti.task_id = t.id
             SET ti.state = '结果未知',
                 ti.note = '任务中断时未收到确认，请核实；不会自动重做此项',
                 ti.updated_at = ?
             WHERE ti.state IN ('发送中', '执行中', '加入中')
               AND t.status IN ('执行中', '正在停止')",
            (&now,),
        )?;
        // 连接/准备阶段尚未发起实际发送的明细重置为「未完成」，避免永久卡在「准备中」并支持安全续跑
        tx.exec_drop(
            "UPDATE task_items ti
             INNER JOIN tasks t ON ti.task_id = t.id
             SET ti.state = '未完成',
                 ti.note = '任务中断时仍处于连接准备阶段，尚未发送，可安全续跑',
                 ti.updated_at = ?
             WHERE ti.state = '准备中'
               AND t.status IN ('执行中', '正在停止')",
            (&now,),
        )?;
        tx.exec_drop(
            "UPDATE tasks
             SET status = '已中断，待继续',
                 countdown = '',
                 updated_at = ?
             WHERE status IN ('执行中', '正在停止')",
            (&now,),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn db_size_bytes_on(conn: &mut PooledConn) -> u64 {
        let row: Result<Option<Row>, _> = conn.query_first(
            "SELECT CAST(COALESCE(SUM(data_length + index_length), 0) AS UNSIGNED)
             FROM information_schema.tables
             WHERE table_schema = DATABASE()",
        );
        match row {
            Ok(Some(mut r)) => r.take_opt::<u64, usize>(0).and_then(Result::ok).unwrap_or(0),
            _ => 0,
        }
    }

    pub fn db_size_bytes(&self) -> u64 {
        let Ok(mut conn) = self.pool.try_get_conn(Duration::from_secs(15)) else {
            return 0;
        };
        Self::db_size_bytes_on(&mut conn)
    }

    /// 刷新核心业务表的 InnoDB 索引统计信息（`ANALYZE TABLE`），提升慢查询计划准确度（非阻塞锁表，复用同一连接杜绝连接池自死锁）。
    pub fn optimize_tables(&self) -> AppResult<super::DbCompactReport> {
        let mut conn = self.conn()?;
        let before_bytes = Self::db_size_bytes_on(&mut conn);
        let core_tables = [
            "accounts",
            "tasks",
            "task_items",
            "dedup_recipients",
            "task_logs",
            "lead_pool",
            "dialog_notes",
            "proxy_pool",
            "account_daily_quotas",
            "scheduled_jobs",
            "auto_reply_rules",
            "knowledge_base",
            "panel_users",
            "api_keys",
        ];
        let mut optimized = 0usize;
        for tbl in core_tables {
            if conn.query_drop(format!("ANALYZE TABLE `{tbl}`")).is_ok() {
                optimized += 1;
            }
        }
        let after_bytes = Self::db_size_bytes_on(&mut conn);
        let reclaimed_bytes = before_bytes.saturating_sub(after_bytes);
        Ok(super::DbCompactReport {
            backend: "mysql".to_string(),
            before_bytes,
            after_bytes,
            reclaimed_bytes,
            freelist_pages_before: 0,
            freelist_pages_after: 0,
            tables_optimized: optimized,
            message: format!("已完成 {optimized} 张 MySQL 核心表的索引统计信息刷新（ANALYZE TABLE）"),
        })
    }

    // ---------- Settings ----------

    pub fn get_settings(&self) -> AppResult<AppSettings> {
        let mut conn = self.conn()?;
        let val: Option<String> =
            conn.query_first("SELECT value FROM settings WHERE `key` = 'app_settings'")?;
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
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO settings(`key`, value) VALUES('app_settings', ?)
             ON DUPLICATE KEY UPDATE value = ?",
            (&json, &json),
        )?;
        Ok(())
    }

    pub fn get_admin_password_hash(&self) -> AppResult<Option<String>> {
        let mut conn = self.conn()?;
        let val: Option<String> =
            conn.query_first("SELECT value FROM settings WHERE `key` = 'admin_password_hash'")?;
        Ok(val.filter(|s| !s.trim().is_empty()))
    }

    pub fn set_admin_password_hash(&self, hash: &str) -> AppResult<()> {
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO settings(`key`, value) VALUES('admin_password_hash', ?)
             ON DUPLICATE KEY UPDATE value = ?",
            (hash, hash),
        )?;
        Ok(())
    }

    // ---------- Message Templates ----------

    pub fn list_templates(&self) -> AppResult<Vec<MessageTemplate>> {
        let mut conn = self.conn()?;
        let rows: Vec<MessageTemplate> = conn.query_map(
            "SELECT id, name, category, content, created_at, updated_at
             FROM message_templates ORDER BY updated_at DESC",
            |mut r: Row| MessageTemplate {
                id: col_str(&mut r, 0),
                name: col_str(&mut r, 1),
                category: col_str(&mut r, 2),
                content: col_str(&mut r, 3),
                created_at: col_str(&mut r, 4),
                updated_at: col_str(&mut r, 5),
            },
        )?;
        Ok(rows)
    }

    pub fn upsert_template(&self, tpl: &MessageTemplate) -> AppResult<()> {
        let safe_id = truncate_chars(&tpl.id, 191);
        let safe_name = truncate_chars(&tpl.name, 255);
        let safe_cat = truncate_chars(&tpl.category, 64);
        let safe_created = truncate_chars(&tpl.created_at, 32);
        let safe_updated = truncate_chars(&tpl.updated_at, 32);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO message_templates (id, name, category, content, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
               name = ?,
               category = ?,
               content = ?,
               updated_at = ?",
            (
                &safe_id,
                &safe_name,
                &safe_cat,
                &tpl.content,
                &safe_created,
                &safe_updated,
                &safe_name,
                &safe_cat,
                &tpl.content,
                &safe_updated,
            ),
        )?;
        Ok(())
    }

    pub fn delete_template(&self, id: &str) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop("DELETE FROM message_templates WHERE id = ?", (id,))?;
        Ok(conn.affected_rows() > 0)
    }

    // ---------- Target Presets ----------

    pub fn list_target_presets(&self) -> AppResult<Vec<TargetPreset>> {
        let mut conn = self.conn()?;
        let rows: Vec<TargetPreset> = conn.query_map(
            "SELECT id, name, targets_json, created_at, updated_at
             FROM target_presets ORDER BY updated_at DESC",
            |mut r: Row| {
                let tj = col_str(&mut r, 2);
                let targets: Vec<BroadcastTarget> = serde_json::from_str(&tj).unwrap_or_default();
                TargetPreset {
                    id: col_str(&mut r, 0),
                    name: col_str(&mut r, 1),
                    targets,
                    created_at: col_str(&mut r, 3),
                    updated_at: col_str(&mut r, 4),
                }
            },
        )?;
        Ok(rows)
    }

    pub fn upsert_target_preset(&self, preset: &TargetPreset) -> AppResult<()> {
        let tj = serde_json::to_string(&preset.targets).unwrap_or_else(|_| "[]".into());
        let safe_id = truncate_chars(&preset.id, 191);
        let safe_name = truncate_chars(&preset.name, 255);
        let safe_created = truncate_chars(&preset.created_at, 32);
        let safe_updated = truncate_chars(&preset.updated_at, 32);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO target_presets (id, name, targets_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
               name = ?,
               targets_json = ?,
               updated_at = ?",
            (
                &safe_id,
                &safe_name,
                &tj,
                &safe_created,
                &safe_updated,
                &safe_name,
                &tj,
                &safe_updated,
            ),
        )?;
        Ok(())
    }

    pub fn delete_target_preset(&self, id: &str) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop("DELETE FROM target_presets WHERE id = ?", (id,))?;
        Ok(conn.affected_rows() > 0)
    }

    // ---------- Scheduled Jobs ----------

    pub fn list_scheduled_jobs(&self) -> AppResult<Vec<ScheduledJob>> {
        let mut conn = self.conn()?;
        let rows: Vec<ScheduledJob> = conn.query_map(
            "SELECT id, name, job_type, schedule_kind, run_at, daily_time, enabled,
                    payload_json, last_run_at, last_status, created_at, updated_at
             FROM scheduled_jobs ORDER BY created_at DESC",
            map_scheduled_job_row,
        )?;
        Ok(rows)
    }

    pub fn get_scheduled_job(&self, id: &str) -> AppResult<Option<ScheduledJob>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, job_type, schedule_kind, run_at, daily_time, enabled,
                    payload_json, last_run_at, last_status, created_at, updated_at
             FROM scheduled_jobs WHERE id = ?",
            (id,),
        )?;
        Ok(row.map(map_scheduled_job_row))
    }

    pub fn upsert_scheduled_job(&self, job: &ScheduledJob) -> AppResult<()> {
        let pj = serde_json::to_string(&job.payload).unwrap_or_else(|_| "{}".into());
        let en = if job.enabled { 1i64 } else { 0i64 };
        let safe_id = truncate_chars(&job.id, 191);
        let safe_name = truncate_chars(&job.name, 255);
        let safe_job_type = truncate_chars(&job.job_type, 64);
        let safe_sched_kind = truncate_chars(&job.schedule_kind, 32);
        let safe_run_at = truncate_chars(&job.run_at, 32);
        let safe_daily_time = truncate_chars(&job.daily_time, 16);
        let safe_last_run_at = truncate_chars(&job.last_run_at, 32);
        let safe_status = truncate_chars(&job.last_status, 255);
        let safe_created = truncate_chars(&job.created_at, 32);
        let safe_updated = truncate_chars(&job.updated_at, 32);
        let mut conn = self.conn()?;
        let params: Vec<Value> = vec![
            safe_id.into(),
            safe_name.clone().into(),
            safe_job_type.clone().into(),
            safe_sched_kind.clone().into(),
            safe_run_at.clone().into(),
            safe_daily_time.clone().into(),
            en.into(),
            pj.clone().into(),
            safe_last_run_at.clone().into(),
            safe_status.clone().into(),
            safe_created.into(),
            safe_updated.clone().into(),
            // ON DUPLICATE KEY UPDATE params:
            safe_name.into(),
            safe_job_type.into(),
            safe_sched_kind.into(),
            safe_run_at.into(),
            safe_daily_time.into(),
            en.into(),
            pj.into(),
            safe_last_run_at.into(),
            safe_status.into(),
            safe_updated.into(),
        ];
        conn.exec_drop(
            "INSERT INTO scheduled_jobs (
                id, name, job_type, schedule_kind, run_at, daily_time, enabled,
                payload_json, last_run_at, last_status, created_at, updated_at
             ) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)
             ON DUPLICATE KEY UPDATE
                name = ?,
                job_type = ?,
                schedule_kind = ?,
                run_at = ?,
                daily_time = ?,
                enabled = ?,
                payload_json = ?,
                last_run_at = ?,
                last_status = ?,
                updated_at = ?",
            params,
        )?;
        Ok(())
    }

    pub fn delete_scheduled_job(&self, id: &str) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop("DELETE FROM scheduled_jobs WHERE id = ?", (id,))?;
        Ok(conn.affected_rows() > 0)
    }

    /// 原子仅切换定时计划启停状态，避免全行覆盖回滚调度器并发写入的 `last_run_at`/`last_status` 或复活已删除计划。
    pub fn set_scheduled_job_enabled(
        &self,
        id: &str,
        enabled: bool,
        updated_at: &str,
    ) -> AppResult<bool> {
        let mut conn = self.conn()?;
        let en = if enabled { 1i64 } else { 0i64 };
        let safe_updated = truncate_chars(updated_at, 32);
        conn.exec_drop(
            "UPDATE scheduled_jobs SET enabled = ?, updated_at = ? WHERE id = ?",
            (en, &safe_updated, id),
        )?;
        if conn.affected_rows() > 0 {
            return Ok(true);
        }
        // MySQL 未启用 CLIENT_FOUND_ROWS 时同秒幂等切换返回 0，需再查行确认记录是否存在
        let exists: Option<i64> =
            conn.exec_first("SELECT 1 FROM scheduled_jobs WHERE id = ? LIMIT 1", (id,))?;
        Ok(exists.is_some())
    }

    pub fn mark_scheduled_job_ran(
        &self,
        id: &str,
        last_run_at: &str,
        last_status: &str,
        disable_after: bool,
    ) -> AppResult<()> {
        let safe_last_run = truncate_chars(last_run_at, 32);
        let safe_status = truncate_chars(last_status, 255);
        let mut conn = self.conn()?;
        if disable_after {
            conn.exec_drop(
                "UPDATE scheduled_jobs SET last_run_at=?, last_status=?, enabled=0, updated_at=? WHERE id=?",
                (&safe_last_run, &safe_status, now_str(), id),
            )?;
        } else {
            conn.exec_drop(
                "UPDATE scheduled_jobs SET last_run_at=?, last_status=?, updated_at=? WHERE id=?",
                (&safe_last_run, &safe_status, now_str(), id),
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
        let mut conn = self.conn()?;
        let safe_status = truncate_chars(last_status, 255);
        let safe_updated = truncate_chars(updated_at, 32);
        conn.exec_drop(
            "UPDATE scheduled_jobs SET last_status = ?, updated_at = ? WHERE id = ?",
            (&safe_status, &safe_updated, id),
        )?;
        Ok(())
    }

    // ---------- Accounts ----------

    pub fn list_accounts(&self) -> AppResult<Vec<AccountRecord>> {
        let mut conn = self.conn()?;
        let rows: Vec<AccountRecord> = conn.query_map(
            "SELECT id, session_path, json_path, phone, fingerprint, name, username, status, about,
                    restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                    connection_json, remark, is_master, created_at, updated_at, COALESCE(tags_json, '[]'),
                    COALESCE(restriction_until, '')
             FROM accounts ORDER BY created_at DESC",
            map_account_row,
        )?;
        Ok(rows)
    }

    fn get_account_on_conn(
        conn: &mut mysql::PooledConn,
        id: &str,
    ) -> AppResult<Option<AccountRecord>> {
        let row: Option<Row> = conn.exec_first(
            "SELECT id, session_path, json_path, phone, fingerprint, name, username, status, about,
                    restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                    connection_json, remark, is_master, created_at, updated_at, COALESCE(tags_json, '[]'),
                    COALESCE(restriction_until, '')
             FROM accounts WHERE id = ?",
            (id,),
        )?;
        Ok(row.map(map_account_row))
    }

    pub fn get_account(&self, id: &str) -> AppResult<Option<AccountRecord>> {
        let mut conn = self.conn()?;
        Self::get_account_on_conn(&mut conn, id)
    }

    /// 仅定向更新账号备注列，防止并发覆写后台任务写入的状态/风控/资料字段或复活已删除账号。
    pub fn update_account_remark(
        &self,
        id: &str,
        remark: &str,
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        let safe_id = truncate_chars(id, 191);
        let safe_remark = truncate_chars(remark, 255);
        let safe_updated = truncate_chars(updated_at, 32);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "UPDATE accounts SET remark = ?, updated_at = ? WHERE id = ?",
            (&safe_remark, &safe_updated, &safe_id),
        )?;
        Self::get_account_on_conn(&mut conn, &safe_id)
    }

    /// 仅定向更新账号标签列，防止并发覆写连接配置/状态/风控字段或复活已删除账号。
    pub fn update_account_tags(
        &self,
        id: &str,
        tags: &[String],
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        let safe_id = truncate_chars(id, 191);
        let tags_json = serde_json::to_string(tags).unwrap_or_else(|_| "[]".into());
        let safe_updated = truncate_chars(updated_at, 32);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "UPDATE accounts SET tags_json = ?, updated_at = ? WHERE id = ?",
            (&tags_json, &safe_updated, &safe_id),
        )?;
        Self::get_account_on_conn(&mut conn, &safe_id)
    }

    /// 仅定向更新账号代理连接列，防止并发覆写状态/备注/标签字段或复活已删除账号。
    pub fn update_account_connection(
        &self,
        id: &str,
        connection: &crate::models::AccountConnection,
        updated_at: &str,
    ) -> AppResult<Option<AccountRecord>> {
        let safe_id = truncate_chars(id, 191);
        let conn_json =
            serde_json::to_string(connection).unwrap_or_else(|_| r#"{"mode":"global"}"#.into());
        let safe_updated = truncate_chars(updated_at, 32);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "UPDATE accounts SET connection_json = ?, updated_at = ? WHERE id = ?",
            (&conn_json, &safe_updated, &safe_id),
        )?;
        Self::get_account_on_conn(&mut conn, &safe_id)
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
        let safe_id = truncate_chars(id, 191);
        let safe_status = truncate_chars(status, 64);
        let safe_rstatus = truncate_chars(restriction_status, 64);
        let safe_rchecked = truncate_chars(restriction_checked_at, 32);
        let safe_runtil = truncate_chars(restriction_until, 32);
        let safe_updated = truncate_chars(updated_at, 32);
        let mut conn = self.conn()?;
        if let Some(raw) = restriction_raw {
            conn.exec_drop(
                "UPDATE accounts SET
                    status = ?,
                    restriction_status = ?,
                    restriction_checked_at = ?,
                    restriction_note = ?,
                    restriction_raw = ?,
                    restriction_until = ?,
                    updated_at = ?
                 WHERE id = ?",
                (
                    &safe_status,
                    &safe_rstatus,
                    &safe_rchecked,
                    restriction_note,
                    raw,
                    &safe_runtil,
                    &safe_updated,
                    &safe_id,
                ),
            )?;
        } else {
            conn.exec_drop(
                "UPDATE accounts SET
                    status = ?,
                    restriction_status = ?,
                    restriction_checked_at = ?,
                    restriction_note = ?,
                    restriction_until = ?,
                    updated_at = ?
                 WHERE id = ?",
                (
                    &safe_status,
                    &safe_rstatus,
                    &safe_rchecked,
                    restriction_note,
                    &safe_runtil,
                    &safe_updated,
                    &safe_id,
                ),
            )?;
        }
        Self::get_account_on_conn(&mut conn, &safe_id)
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
        let safe_id = truncate_chars(id, 191);
        let mut set_clauses: Vec<&'static str> = Vec::new();
        let mut params: Vec<Value> = Vec::new();

        if let Some(v) = name {
            set_clauses.push("name = ?");
            params.push(truncate_chars(v, 255).into());
        }
        if let Some(v) = username {
            set_clauses.push("username = ?");
            params.push(truncate_chars(v, 255).into());
        }
        if let Some(v) = phone {
            set_clauses.push("phone = ?");
            params.push(truncate_chars(v, 64).into());
        }
        if let Some(ab_opt) = about {
            set_clauses.push("about = ?");
            params.push(match ab_opt {
                Some(s) => s.to_string().into(),
                None => Value::NULL,
            });
        }
        if let Some(st) = status {
            if preserve_dead_status {
                set_clauses.push(
                    "status = CASE WHEN status IN ('登录失效', '疑似冻结') THEN status ELSE ? END",
                );
            } else {
                set_clauses.push("status = ?");
            }
            params.push(truncate_chars(st, 64).into());
        }
        let mut conn = self.conn()?;
        if set_clauses.is_empty() {
            return Self::get_account_on_conn(&mut conn, &safe_id);
        }
        set_clauses.push("updated_at = ?");
        params.push(truncate_chars(updated_at, 32).into());
        params.push(safe_id.clone().into());
        let sql = format!("UPDATE accounts SET {} WHERE id = ?", set_clauses.join(", "));
        conn.exec_drop(&sql, mysql::Params::Positional(params))?;
        Self::get_account_on_conn(&mut conn, &safe_id)
    }

    pub fn find_account_by_phone_or_path(
        &self,
        phone: &str,
        session_path: &str,
    ) -> AppResult<Option<AccountRecord>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT id, session_path, json_path, phone, fingerprint, name, username, status, about,
                    restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                    connection_json, remark, is_master, created_at, updated_at, COALESCE(tags_json, '[]'),
                    COALESCE(restriction_until, '')
             FROM accounts WHERE session_path = ? OR (phone != '' AND phone = ?) LIMIT 1",
            (session_path, phone),
        )?;
        Ok(row.map(map_account_row))
    }

    pub fn upsert_account(&self, acc: &AccountRecord) -> AppResult<()> {
        let conn_json =
            serde_json::to_string(&acc.connection).unwrap_or_else(|_| r#"{"mode":"global"}"#.into());
        let tags_json = serde_json::to_string(&acc.tags).unwrap_or_else(|_| "[]".into());
        let is_master = if acc.is_master { 1i64 } else { 0i64 };
        let about_val: Value = match &acc.about {
            Some(s) => s.clone().into(),
            None => Value::NULL,
        };
        let safe_id = truncate_chars(&acc.id, 191);
        let safe_session = truncate_chars(&acc.session_path, 512);
        let safe_json = truncate_chars(&acc.json_path, 512);
        let safe_phone = truncate_chars(&acc.phone, 64);
        let safe_fp = truncate_chars(&acc.fingerprint, 191);
        let safe_name = truncate_chars(&acc.name, 255);
        let safe_username = truncate_chars(&acc.username, 255);
        let safe_status = truncate_chars(&acc.status, 64);
        let safe_rstatus = truncate_chars(&acc.restriction_status, 64);
        let safe_rchecked = truncate_chars(&acc.restriction_checked_at, 32);
        let safe_runtil = truncate_chars(&acc.restriction_until, 32);
        let safe_remark = truncate_chars(&acc.remark, 255);
        let safe_created = truncate_chars(&acc.created_at, 32);
        let safe_updated = truncate_chars(&acc.updated_at, 32);
        // 事务内按主键 id 判重执行 UPDATE 或 INSERT，杜绝 ON DUPLICATE KEY UPDATE 命中次级唯一键 uk_accounts_session_path 时静默覆写异 ID 账号（对齐 SQLite ON CONFLICT(id)）
        let mut conn = self.conn()?;
        let mut tx = conn.start_transaction(TxOpts::default())?;
        let exists: Option<i64> = tx.exec_first(
            "SELECT 1 FROM accounts WHERE id = ? FOR UPDATE",
            (&safe_id,),
        )?;
        if exists.is_some() {
            let params: Vec<Value> = vec![
                safe_session.into(),
                safe_json.into(),
                safe_phone.into(),
                safe_fp.into(),
                safe_name.into(),
                safe_username.into(),
                safe_status.into(),
                about_val,
                safe_rstatus.into(),
                safe_rchecked.into(),
                acc.restriction_note.clone().into(),
                acc.restriction_raw.clone().into(),
                safe_runtil.into(),
                conn_json.into(),
                safe_remark.into(),
                is_master.into(),
                safe_updated.into(),
                tags_json.into(),
                safe_id.into(),
            ];
            tx.exec_drop(
                "UPDATE accounts SET
                    session_path=?,
                    json_path=?,
                    phone=?,
                    fingerprint=?,
                    name=?,
                    username=?,
                    status=?,
                    about=?,
                    restriction_status=?,
                    restriction_checked_at=?,
                    restriction_note=?,
                    restriction_raw=?,
                    restriction_until=?,
                    connection_json=?,
                    remark=?,
                    is_master=?,
                    updated_at=?,
                    tags_json=?
                 WHERE id=?",
                params,
            )?;
        } else {
            let params: Vec<Value> = vec![
                safe_id.into(),
                safe_session.into(),
                safe_json.into(),
                safe_phone.into(),
                safe_fp.into(),
                safe_name.into(),
                safe_username.into(),
                safe_status.into(),
                about_val,
                safe_rstatus.into(),
                safe_rchecked.into(),
                acc.restriction_note.clone().into(),
                acc.restriction_raw.clone().into(),
                safe_runtil.into(),
                conn_json.into(),
                safe_remark.into(),
                is_master.into(),
                safe_created.into(),
                safe_updated.into(),
                tags_json.into(),
            ];
            tx.exec_drop(
                "INSERT INTO accounts (
                    id, session_path, json_path, phone, fingerprint, name, username, status, about,
                    restriction_status, restriction_checked_at, restriction_note, restriction_raw,
                    restriction_until, connection_json, remark, is_master, created_at, updated_at, tags_json
                 ) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                params,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_accounts(&self, ids: &[String]) -> AppResult<usize> {
        let clean_ids: Vec<&str> = ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if clean_ids.is_empty() {
            return Ok(0);
        }
        // 按每 500 个账号分批事务原子删除账号、已加群缓存、每日配额、收件箱标注与自动回复冷却记录，避免大批量长事务锁表与孤儿数据
        let mut conn = self.conn()?;
        let mut count = 0usize;
        for chunk in clean_ids.chunks(500) {
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let del_acc = tx.prep("DELETE FROM accounts WHERE id = ?")?;
            let del_grp = tx.prep("DELETE FROM joined_groups_cache WHERE account_id = ?")?;
            let del_quota = tx.prep("DELETE FROM account_daily_quotas WHERE account_id = ?")?;
            let del_notes = tx.prep("DELETE FROM dialog_notes WHERE account_id = ?")?;
            let del_cd = tx.prep("DELETE FROM auto_reply_cooldowns WHERE account_id = ?")?;
            for &id in chunk {
                tx.exec_drop(&del_acc, (id,))?;
                count += tx.affected_rows() as usize;
                tx.exec_drop(&del_grp, (id,))?;
                tx.exec_drop(&del_quota, (id,))?;
                tx.exec_drop(&del_notes, (id,))?;
                tx.exec_drop(&del_cd, (id,))?;
            }
            tx.commit()?;
        }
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
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO account_daily_quotas(account_id, day, direct_sent, broadcast_sent, group_joins, group_invites, updated_at)
             VALUES(?, ?, ?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
                direct_sent = direct_sent + ?,
                broadcast_sent = broadcast_sent + ?,
                group_joins = group_joins + ?,
                group_invites = group_invites + ?,
                updated_at = ?",
            (
                account_id,
                day,
                d_direct,
                d_broadcast,
                d_join,
                d_invite,
                &now,
                d_direct,
                d_broadcast,
                d_join,
                d_invite,
                &now,
            ),
        )?;
        let col = match kind {
            DailyQuotaKind::Direct => "direct_sent",
            DailyQuotaKind::Broadcast => "broadcast_sent",
            DailyQuotaKind::GroupJoin => "group_joins",
            DailyQuotaKind::GroupInvite => "group_invites",
        };
        let val: Option<i64> = conn.exec_first(
            &format!("SELECT {col} FROM account_daily_quotas WHERE account_id = ? AND day = ?"),
            (account_id, day),
        )?;
        Ok(val.unwrap_or(0).max(0) as usize)
    }

    pub fn get_daily_quotas_for_day(
        &self,
        day: &str,
    ) -> AppResult<std::collections::HashMap<String, DailyQuotaRow>> {
        let mut conn = self.conn()?;
        let rows: Vec<DailyQuotaRow> = conn.exec_map(
            "SELECT account_id, day, direct_sent, broadcast_sent, group_joins, COALESCE(group_invites, 0), updated_at
             FROM account_daily_quotas WHERE day = ?",
            (day,),
            |mut r: Row| DailyQuotaRow {
                account_id: col_str(&mut r, 0),
                day: col_str(&mut r, 1),
                direct_sent: col_i64(&mut r, 2).max(0) as usize,
                broadcast_sent: col_i64(&mut r, 3).max(0) as usize,
                group_joins: col_i64(&mut r, 4).max(0) as usize,
                group_invites: col_i64(&mut r, 5).max(0) as usize,
                updated_at: col_str(&mut r, 6),
            },
        )?;
        let mut map = std::collections::HashMap::new();
        for q in rows {
            map.insert(q.account_id.clone(), q);
        }
        Ok(map)
    }

    pub fn prune_old_daily_quotas(&self, cutoff_day: &str) -> AppResult<usize> {
        let mut conn = self.conn()?;
        conn.exec_drop(
            "DELETE FROM account_daily_quotas WHERE day < ?",
            (cutoff_day,),
        )?;
        Ok(conn.affected_rows() as usize)
    }

    pub fn list_all_daily_quotas(&self) -> AppResult<Vec<DailyQuotaRow>> {
        let mut conn = self.conn()?;
        let rows: Vec<DailyQuotaRow> = conn.query_map(
            "SELECT account_id, day, direct_sent, broadcast_sent, group_joins, COALESCE(group_invites, 0), updated_at
             FROM account_daily_quotas ORDER BY day DESC",
            |mut r: Row| DailyQuotaRow {
                account_id: col_str(&mut r, 0),
                day: col_str(&mut r, 1),
                direct_sent: col_i64(&mut r, 2).max(0) as usize,
                broadcast_sent: col_i64(&mut r, 3).max(0) as usize,
                group_joins: col_i64(&mut r, 4).max(0) as usize,
                group_invites: col_i64(&mut r, 5).max(0) as usize,
                updated_at: col_str(&mut r, 6),
            },
        )?;
        Ok(rows)
    }

    pub fn upsert_daily_quota_row(&self, row: &DailyQuotaRow) -> AppResult<()> {
        let clean_aid = row.account_id.trim();
        let clean_day = row.day.trim();
        if clean_aid.is_empty() || clean_day.is_empty() {
            return Ok(());
        }
        let safe_aid = truncate_chars(clean_aid, 191);
        let safe_day = truncate_chars(clean_day, 16);
        let safe_updated = truncate_chars(&row.updated_at, 32);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO account_daily_quotas(account_id, day, direct_sent, broadcast_sent, group_joins, group_invites, updated_at)
             VALUES(?, ?, ?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
                direct_sent = GREATEST(direct_sent, ?),
                broadcast_sent = GREATEST(broadcast_sent, ?),
                group_joins = GREATEST(group_joins, ?),
                group_invites = GREATEST(group_invites, ?),
                updated_at = ?",
            (
                &safe_aid,
                &safe_day,
                row.direct_sent as i64,
                row.broadcast_sent as i64,
                row.group_joins as i64,
                row.group_invites as i64,
                &safe_updated,
                row.direct_sent as i64,
                row.broadcast_sent as i64,
                row.group_joins as i64,
                row.group_invites as i64,
                &safe_updated,
            ),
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
        self.save_joined_groups_with_time(account_id, &now_str(), complete, note, groups)
    }

    fn save_joined_groups_with_time(
        &self,
        account_id: &str,
        fetched_at: &str,
        complete: bool,
        note: &str,
        groups: &[JoinedGroupInfo],
    ) -> AppResult<()> {
        let json = serde_json::to_string(groups).unwrap_or_else(|_| "[]".into());
        let comp = if complete { 1i64 } else { 0i64 };
        let safe_aid = truncate_chars(account_id, 191);
        let safe_fetched = truncate_chars(fetched_at, 32);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO joined_groups_cache(account_id, fetched_at, complete, note, groups_json)
             VALUES(?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
               fetched_at = ?,
               complete = ?,
               note = ?,
               groups_json = ?",
            (
                &safe_aid,
                &safe_fetched,
                comp,
                note,
                &json,
                &safe_fetched,
                comp,
                note,
                &json,
            ),
        )?;
        Ok(())
    }

    pub fn get_joined_groups_cache(
        &self,
        account_id: &str,
    ) -> AppResult<Option<(String, bool, String, Vec<JoinedGroupInfo>)>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT fetched_at, complete, note, groups_json FROM joined_groups_cache WHERE account_id = ?",
            (account_id,),
        )?;
        Ok(row.map(|mut r| {
            let fetched_at = col_str(&mut r, 0);
            let complete = col_bool(&mut r, 1);
            let note = col_str(&mut r, 2);
            let groups_json = col_str(&mut r, 3);
            let groups: Vec<JoinedGroupInfo> =
                serde_json::from_str(&groups_json).unwrap_or_default();
            (fetched_at, complete, note, groups)
        }))
    }

    // ---------- Tasks & Task Items ----------

    pub fn create_task(&self, task: &TaskRecord) -> AppResult<()> {
        let cfg = serde_json::to_string(&task.config).unwrap_or_else(|_| "{}".into());
        let stats = serde_json::to_string(&task.stats).unwrap_or_else(|_| "{}".into());
        let params: Vec<Value> = vec![
            truncate_chars(&task.id, 191).into(),
            truncate_chars(&task.name, 255).into(),
            task.kind.as_str().into(),
            truncate_chars(&task.status, 64).into(),
            truncate_chars(&task.created_at, 32).into(),
            truncate_chars(&task.updated_at, 32).into(),
            task.hold_until.into(),
            task.summary.clone().into(),
            truncate_chars(&task.countdown, 128).into(),
            (task.total as i64).into(),
            (task.processed as i64).into(),
            (task.succeeded as i64).into(),
            (task.failed as i64).into(),
            (task.skipped as i64).into(),
            cfg.into(),
            stats.into(),
        ];
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO tasks(
                id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                total, processed, succeeded, failed, skipped, config_json, stats_json
             ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params,
        )?;
        Ok(())
    }

    fn upsert_task_for_migration(&self, task: &TaskRecord) -> AppResult<()> {
        let cfg = serde_json::to_string(&task.config).unwrap_or_else(|_| "{}".into());
        let stats = serde_json::to_string(&task.stats).unwrap_or_else(|_| "{}".into());
        let safe_id = truncate_chars(&task.id, 191);
        let safe_name = truncate_chars(&task.name, 255);
        let safe_status = truncate_chars(&task.status, 64);
        let safe_created = truncate_chars(&task.created_at, 32);
        let safe_updated = truncate_chars(&task.updated_at, 32);
        let safe_countdown = truncate_chars(&task.countdown, 128);
        let params: Vec<Value> = vec![
            safe_id.into(),
            safe_name.clone().into(),
            task.kind.as_str().into(),
            safe_status.clone().into(),
            safe_created.into(),
            safe_updated.clone().into(),
            task.hold_until.into(),
            task.summary.clone().into(),
            safe_countdown.clone().into(),
            (task.total as i64).into(),
            (task.processed as i64).into(),
            (task.succeeded as i64).into(),
            (task.failed as i64).into(),
            (task.skipped as i64).into(),
            cfg.clone().into(),
            stats.clone().into(),
            // ON DUPLICATE KEY UPDATE
            safe_name.into(),
            safe_status.into(),
            safe_updated.into(),
            task.hold_until.into(),
            task.summary.clone().into(),
            safe_countdown.into(),
            (task.total as i64).into(),
            (task.processed as i64).into(),
            (task.succeeded as i64).into(),
            (task.failed as i64).into(),
            (task.skipped as i64).into(),
            cfg.into(),
            stats.into(),
        ];
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO tasks(
                id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                total, processed, succeeded, failed, skipped, config_json, stats_json
             ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
             ON DUPLICATE KEY UPDATE
                name=?, status=?, updated_at=?, hold_until=?, summary=?, countdown=?,
                total=?, processed=?, succeeded=?, failed=?, skipped=?,
                config_json=?, stats_json=?",
            params,
        )?;
        Ok(())
    }

    pub fn update_task(&self, task: &TaskRecord) -> AppResult<()> {
        let cfg = serde_json::to_string(&task.config).unwrap_or_else(|_| "{}".into());
        let stats = serde_json::to_string(&task.stats).unwrap_or_else(|_| "{}".into());
        let params: Vec<Value> = vec![
            truncate_chars(&task.name, 255).into(),
            truncate_chars(&task.status, 64).into(),
            truncate_chars(&task.updated_at, 32).into(),
            task.hold_until.into(),
            task.summary.clone().into(),
            truncate_chars(&task.countdown, 128).into(),
            (task.total as i64).into(),
            (task.processed as i64).into(),
            (task.succeeded as i64).into(),
            (task.failed as i64).into(),
            (task.skipped as i64).into(),
            cfg.into(),
            stats.into(),
            truncate_chars(&task.id, 191).into(),
        ];
        let mut conn = self.conn()?;
        conn.exec_drop(
            "UPDATE tasks SET
                name=?, status=?, updated_at=?, hold_until=?, summary=?, countdown=?,
                total=?, processed=?, succeeded=?, failed=?, skipped=?,
                config_json=?, stats_json=?
             WHERE id=?",
            params,
        )?;
        Ok(())
    }

    pub fn rename_task(&self, id: &str, name: &str) -> AppResult<bool> {
        let safe_name = truncate_chars(name, 255);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "UPDATE tasks SET name=?, updated_at=? WHERE id=?",
            (&safe_name, now_str(), id),
        )?;
        if conn.affected_rows() > 0 {
            return Ok(true);
        }
        // MySQL 默认返回实际变更行数而非匹配行数，同秒改回同名时需按主键确认存在性，与 SQLite 保持幂等一致
        let exists: Option<u8> =
            conn.exec_first("SELECT 1 FROM tasks WHERE id = ?", (id,))?;
        Ok(exists.is_some())
    }

    /// 原子条件将仍处于「执行中」的任务标记为「正在停止」；若任务已先一步进入终态（如「已停止」「已完成」）则不做覆盖并返回 `None`。
    pub fn mark_task_stopping(&self, id: &str) -> AppResult<Option<TaskRecord>> {
        let mut conn = self.conn()?;
        conn.exec_drop(
            "UPDATE tasks SET status='正在停止', countdown='等待当前请求结束', updated_at=?
             WHERE id=? AND status='执行中'",
            (now_str(), id),
        )?;
        if conn.affected_rows() == 0 {
            return Ok(None);
        }
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                    total, processed, succeeded, failed, skipped, config_json, stats_json
             FROM tasks WHERE id=?",
            (id,),
        )?;
        Ok(row.map(map_task_row))
    }

    pub fn get_task(&self, id: &str) -> AppResult<Option<TaskRecord>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                    total, processed, succeeded, failed, skipped, config_json, stats_json
             FROM tasks WHERE id=?",
            (id,),
        )?;
        Ok(row.map(map_task_row))
    }

    pub fn list_tasks(&self, kinds: Option<&[TaskKind]>) -> AppResult<Vec<TaskRecord>> {
        let mut conn = self.conn()?;
        let rows: Vec<TaskRecord> = conn.query_map(
            "SELECT id, name, kind, status, created_at, updated_at, hold_until, summary, countdown,
                    total, processed, succeeded, failed, skipped, config_json, stats_json
             FROM tasks ORDER BY created_at DESC",
            map_task_row,
        )?;
        if let Some(filter) = kinds {
            Ok(rows
                .into_iter()
                .filter(|t| filter.contains(&t.kind))
                .collect())
        } else {
            Ok(rows)
        }
    }

    pub fn delete_task(&self, id: &str) -> AppResult<bool> {
        // 单事务同时清理任务明细与主记录，防止产生孤立 task_items
        let mut conn = self.conn()?;
        let mut tx = conn.start_transaction(TxOpts::default())?;
        tx.exec_drop("DELETE FROM task_items WHERE task_id=?", (id,))?;
        tx.exec_drop("DELETE FROM tasks WHERE id=?", (id,))?;
        let deleted = tx.affected_rows() > 0;
        tx.commit()?;
        Ok(deleted)
    }

    pub fn upsert_task_item(&self, item: &TaskItemRecord) -> AppResult<()> {
        let safe_task_id = truncate_chars(&item.task_id, 191);
        let safe_acc = truncate_chars(&item.account_label, 255);
        let safe_tgt = truncate_chars(&item.target_label, 255);
        let safe_state = truncate_chars(&item.state, 64);
        let safe_updated = truncate_chars(&item.updated_at, 32);
        let params: Vec<Value> = vec![
            safe_task_id.into(),
            truncate_chars(&item.item_key, 191).into(),
            item.seq.into(),
            safe_acc.clone().into(),
            safe_tgt.clone().into(),
            safe_state.clone().into(),
            item.note.clone().into(),
            safe_updated.clone().into(),
            // ON DUPLICATE KEY UPDATE
            item.seq.into(),
            safe_acc.clone().into(),
            safe_acc.into(),
            safe_tgt.clone().into(),
            safe_tgt.into(),
            safe_state.into(),
            item.note.clone().into(),
            safe_updated.into(),
        ];
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO task_items(task_id, item_key, seq, account_label, target_label, state, note, updated_at)
             VALUES(?,?,?,?,?,?,?,?)
             ON DUPLICATE KEY UPDATE
                seq=?,
                account_label=IF(? != '', ?, account_label),
                target_label=IF(? != '', ?, target_label),
                state=?,
                note=?,
                updated_at=?",
            params,
        )?;
        Ok(())
    }

    pub fn list_task_items(&self, task_id: &str) -> AppResult<Vec<TaskItemRecord>> {
        let mut conn = self.conn()?;
        let rows: Vec<TaskItemRecord> = conn.exec_map(
            "SELECT task_id, item_key, seq, account_label, target_label, state, note, updated_at
             FROM task_items WHERE task_id=? ORDER BY seq ASC, updated_at ASC",
            (task_id,),
            |mut r: Row| TaskItemRecord {
                task_id: col_str(&mut r, 0),
                item_key: col_str(&mut r, 1),
                seq: col_i64(&mut r, 2),
                account_label: col_str(&mut r, 3),
                target_label: col_str(&mut r, 4),
                state: col_str(&mut r, 5),
                note: col_str(&mut r, 6),
                updated_at: col_str(&mut r, 7),
            },
        )?;
        Ok(rows)
    }

    pub fn list_all_task_items(&self) -> AppResult<Vec<TaskItemRecord>> {
        let mut conn = self.conn()?;
        let rows: Vec<TaskItemRecord> = conn.query_map(
            "SELECT task_id, item_key, seq, account_label, target_label, state, note, updated_at
             FROM task_items ORDER BY task_id ASC, seq ASC",
            |mut r: Row| TaskItemRecord {
                task_id: col_str(&mut r, 0),
                item_key: col_str(&mut r, 1),
                seq: col_i64(&mut r, 2),
                account_label: col_str(&mut r, 3),
                target_label: col_str(&mut r, 4),
                state: col_str(&mut r, 5),
                note: col_str(&mut r, 6),
                updated_at: col_str(&mut r, 7),
            },
        )?;
        Ok(rows)
    }

    /// 单条 SQL 查询近期群发任务的失败明细，替代 N+1 往返查询。
    pub fn list_failed_broadcast_items(
        &self,
        since_ts: &str,
        max_tasks: usize,
    ) -> AppResult<Vec<TaskItemRecord>> {
        let mut conn = self.conn()?;
        let cap = max_tasks.clamp(1, 200) as i64;
        let rows: Vec<TaskItemRecord> = conn.exec_map(
            "SELECT ti.task_id, ti.item_key, ti.seq, ti.account_label, ti.target_label, ti.state, ti.note, ti.updated_at
             FROM task_items ti
             INNER JOIN (
                 SELECT id FROM tasks
                 WHERE kind = 'broadcast'
                 ORDER BY created_at DESC
                 LIMIT ?
             ) recent ON ti.task_id = recent.id
             WHERE ti.state = '失败' AND ti.updated_at >= ?
             ORDER BY ti.updated_at DESC",
            (cap, since_ts),
            |mut r: Row| TaskItemRecord {
                task_id: col_str(&mut r, 0),
                item_key: col_str(&mut r, 1),
                seq: col_i64(&mut r, 2),
                account_label: col_str(&mut r, 3),
                target_label: col_str(&mut r, 4),
                state: col_str(&mut r, 5),
                note: col_str(&mut r, 6),
                updated_at: col_str(&mut r, 7),
            },
        )?;
        Ok(rows)
    }

    // ---------- Direct Message Dedup Ledger ----------

    pub fn dedup_contains(&self, user_id: i64) -> AppResult<bool> {
        let mut conn = self.conn()?;
        let found: Option<i64> = conn.exec_first(
            "SELECT 1 FROM dedup_recipients WHERE user_id=?",
            (user_id,),
        )?;
        Ok(found.is_some())
    }

    pub fn dedup_is_blacklisted(&self, user_id: i64) -> AppResult<bool> {
        let mut conn = self.conn()?;
        let found: Option<i64> = conn.exec_first(
            "SELECT 1 FROM dedup_recipients WHERE user_id=? AND status='blacklist'",
            (user_id,),
        )?;
        Ok(found.is_some())
    }

    pub fn dedup_reserve(&self, user_id: i64, sender_id: i64) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT IGNORE INTO dedup_recipients(user_id, status, sender_id, updated)
             VALUES(?, 'sending', ?, ?)",
            (user_id, sender_id, now_str()),
        )?;
        Ok(conn.affected_rows() > 0)
    }

    pub fn dedup_mark_sent(&self, user_id: i64) -> AppResult<()> {
        let mut conn = self.conn()?;
        // 保护并发加入的黑名单记录：飞行中的私信发送完成后绝不将 'blacklist' 覆盖回 'sent'
        conn.exec_drop(
            "UPDATE dedup_recipients SET status='sent', updated=? WHERE user_id=? AND status != 'blacklist'",
            (now_str(), user_id),
        )?;
        Ok(())
    }

    pub fn dedup_release(&self, user_id: i64) -> AppResult<()> {
        let mut conn = self.conn()?;
        conn.exec_drop(
            "DELETE FROM dedup_recipients WHERE user_id=? AND status='sending'",
            (user_id,),
        )?;
        Ok(())
    }

    pub fn dedup_stats(&self) -> AppResult<(usize, usize)> {
        let mut conn = self.conn()?;
        let rows: Vec<(String, i64)> =
            conn.query("SELECT status, COUNT(*) FROM dedup_recipients GROUP BY status")?;
        let mut sent = 0usize;
        let mut pending = 0usize;
        for (st, cnt) in rows {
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
        let mut conn = self.conn()?;
        conn.query_drop("DELETE FROM dedup_recipients")?;
        Ok(conn.affected_rows() as usize)
    }

    pub fn dedup_list_filtered(
        &self,
        search: Option<&str>,
        status: Option<&str>,
        limit: usize,
    ) -> AppResult<Vec<DedupEntry>> {
        let mut conn = self.conn()?;
        let cap = limit.clamp(1, 50_001) as i64;
        let q = search.map(str::trim).filter(|s| !s.is_empty());
        let st = status
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
        let map_row = |mut r: Row| DedupEntry {
            user_id: col_i64(&mut r, 0),
            status: col_str(&mut r, 1),
            sender_id: col_i64(&mut r, 2),
            updated: col_str(&mut r, 3),
        };
        let rows: Vec<DedupEntry> = match (q, st) {
            (Some(kw), Some(st_val)) => {
                let pat = escape_like_pattern(kw);
                conn.exec_map(
                    "SELECT user_id, status, sender_id, updated FROM dedup_recipients
                     WHERE status = ?
                       AND (CAST(user_id AS CHAR) LIKE ? ESCAPE '!' OR CAST(sender_id AS CHAR) LIKE ? ESCAPE '!')
                     ORDER BY updated DESC LIMIT ?",
                    (st_val, &pat, &pat, cap),
                    map_row,
                )?
            }
            (Some(kw), None) => {
                let pat = escape_like_pattern(&kw.to_lowercase());
                conn.exec_map(
                    "SELECT user_id, status, sender_id, updated FROM dedup_recipients
                     WHERE LOWER(CAST(user_id AS CHAR)) LIKE ? ESCAPE '!' OR LOWER(status) LIKE ? ESCAPE '!' OR LOWER(CAST(sender_id AS CHAR)) LIKE ? ESCAPE '!'
                     ORDER BY updated DESC LIMIT ?",
                    (&pat, &pat, &pat, cap),
                    map_row,
                )?
            }
            (None, Some(st_val)) => conn.exec_map(
                "SELECT user_id, status, sender_id, updated FROM dedup_recipients
                 WHERE status = ?
                 ORDER BY updated DESC LIMIT ?",
                (st_val, cap),
                map_row,
            )?,
            (None, None) => conn.exec_map(
                "SELECT user_id, status, sender_id, updated FROM dedup_recipients
                 ORDER BY updated DESC LIMIT ?",
                (cap,),
                map_row,
            )?,
        };
        Ok(rows)
    }

    pub fn dedup_add_blacklist(&self, user_ids: &[i64]) -> AppResult<usize> {
        let mut seen = std::collections::HashSet::new();
        let valid_ids: Vec<i64> = user_ids
            .iter()
            .copied()
            .filter(|&uid| uid > 0 && seen.insert(uid))
            .collect();
        if valid_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let now = now_str();
        let mut added = 0usize;
        // 按每 1000 条分批事务 + 预编译语句写入黑名单，兼顾高吞吐与大批量导入稳定性
        for chunk in valid_ids.chunks(1000) {
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let stmt = tx.prep(
                "INSERT INTO dedup_recipients(user_id, status, sender_id, updated)
                 VALUES(?, 'blacklist', 0, ?)
                 ON DUPLICATE KEY UPDATE status='blacklist', sender_id=0, updated=?",
            )?;
            for &uid in chunk {
                tx.exec_drop(&stmt, (uid, &now, &now))?;
                added += 1;
            }
            tx.commit()?;
        }
        Ok(added)
    }

    pub fn dedup_remove(&self, user_id: i64) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop("DELETE FROM dedup_recipients WHERE user_id=?", (user_id,))?;
        Ok(conn.affected_rows() > 0)
    }

    /// 原子移除单条黑名单记录（仅当 `status='blacklist'` 时删除，避免并发窗口误删已发防重账本）。
    pub fn dedup_remove_blacklisted(&self, user_id: i64) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop(
            "DELETE FROM dedup_recipients WHERE user_id=? AND status='blacklist'",
            (user_id,),
        )?;
        Ok(conn.affected_rows() > 0)
    }

    pub fn dedup_remove_batch(&self, user_ids: &[i64]) -> AppResult<usize> {
        if user_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let mut removed = 0usize;
        for chunk in user_ids.chunks(500) {
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let stmt = tx.prep("DELETE FROM dedup_recipients WHERE user_id=?")?;
            for &uid in chunk {
                tx.exec_drop(&stmt, (uid,))?;
                removed += tx.affected_rows() as usize;
            }
            tx.commit()?;
        }
        Ok(removed)
    }

    /// 供整库备份导出全量私信防重账本（避免 50,000 行查询上限静默截断）。
    pub fn list_all_dedup_entries(&self) -> AppResult<Vec<DedupEntry>> {
        let mut conn = self.conn()?;
        let rows: Vec<DedupEntry> = conn.query_map(
            "SELECT user_id, status, sender_id, updated FROM dedup_recipients ORDER BY updated DESC",
            |mut r: Row| DedupEntry {
                user_id: col_i64(&mut r, 0),
                status: col_str(&mut r, 1),
                sender_id: col_i64(&mut r, 2),
                updated: col_str(&mut r, 3),
            },
        )?;
        Ok(rows)
    }

    /// 批量查询多个 `user_id` 的防重账本状态映射（每 500 个 ID 一批 `IN (...)`，消除列表筛选 N+1 网络往返）。
    pub fn dedup_lookup_statuses(&self, user_ids: &[i64]) -> AppResult<HashMap<i64, String>> {
        let valid_ids: Vec<i64> = user_ids.iter().copied().filter(|&id| id > 0).collect();
        if valid_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut conn = self.conn()?;
        let mut out = HashMap::new();
        for chunk in valid_ids.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT user_id, status FROM dedup_recipients WHERE user_id IN ({placeholders})"
            );
            let params: Vec<Value> = chunk.iter().map(|&id| id.into()).collect();
            let rows: Vec<(i64, String)> = conn.exec_map(&sql, params, |mut r: Row| {
                (col_i64(&mut r, 0), col_str(&mut r, 1))
            })?;
            for (uid, st) in rows {
                out.insert(uid, st);
            }
        }
        Ok(out)
    }

    /// 按 1000 条分批事务 + 预编译语句幂等导入防重账本记录，避免单次大事务撑爆 undo 日志或网络往返瓶颈。
    pub fn dedup_import_batch(&self, entries: &[DedupEntry]) -> AppResult<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let mut inserted = 0usize;
        for chunk in entries.chunks(1000) {
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let stmt_ignore = tx.prep(
                "INSERT IGNORE INTO dedup_recipients(user_id, status, sender_id, updated) VALUES(?, ?, ?, ?)",
            )?;
            // 备份恢复/迁移时若备份携带 blacklist 而现库仅记录 sent/sending，原子升级为 blacklist 防后续误触达拉黑用户
            let stmt_blacklist = tx.prep(
                "INSERT INTO dedup_recipients(user_id, status, sender_id, updated) VALUES(?, 'blacklist', ?, ?)
                 ON DUPLICATE KEY UPDATE
                   updated = IF(status != 'blacklist', ?, updated),
                   status = IF(status != 'blacklist', 'blacklist', status)",
            )?;
            for entry in chunk {
                if entry.user_id <= 0 {
                    continue;
                }
                let st = if matches!(entry.status.as_str(), "sent" | "sending" | "blacklist") {
                    entry.status.as_str()
                } else {
                    "sent"
                };
                let safe_updated = truncate_chars(&entry.updated, 32);
                if st == "blacklist" {
                    tx.exec_drop(
                        &stmt_blacklist,
                        (entry.user_id, entry.sender_id, &safe_updated, &safe_updated),
                    )?;
                } else {
                    tx.exec_drop(&stmt_ignore, (entry.user_id, st, entry.sender_id, &safe_updated))?;
                }
                if tx.affected_rows() > 0 {
                    inserted += 1;
                }
            }
            tx.commit()?;
        }
        Ok(inserted)
    }

    // ---------- Panel Sub-Users (RBAC) ----------

    pub fn list_panel_users(&self) -> AppResult<Vec<PanelUser>> {
        let mut conn = self.conn()?;
        let rows: Vec<PanelUser> = conn.query_map(
            "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                    COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
             FROM panel_users ORDER BY created_at ASC",
            map_panel_user_row,
        )?;
        Ok(rows)
    }

    pub fn get_panel_user(&self, id: &str) -> AppResult<Option<PanelUser>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                    COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
             FROM panel_users WHERE id = ?",
            (id,),
        )?;
        Ok(row.map(map_panel_user_row))
    }

    pub fn get_panel_user_by_username(&self, username: &str) -> AppResult<Option<PanelUser>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                    COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
             FROM panel_users WHERE LOWER(username) = LOWER(?)",
            (username.trim(),),
        )?;
        Ok(row.map(map_panel_user_row))
    }

    pub fn upsert_panel_user(&self, user: &PanelUser) -> AppResult<()> {
        let enabled = if user.enabled { 1i64 } else { 0i64 };
        let ver = user.token_version.max(1);
        let tags_json = serde_json::to_string(&user.allowed_tags).unwrap_or_else(|_| "[]".into());
        let safe_id = truncate_chars(&user.id, 191);
        let safe_username = truncate_chars(&user.username, 191);
        let safe_pw_hash = truncate_chars(&user.password_hash, 255);
        let safe_role = truncate_chars(&user.role, 32);
        let safe_remark = truncate_chars(&user.remark, 255);
        let safe_created = truncate_chars(&user.created_at, 32);
        let safe_updated = truncate_chars(&user.updated_at, 32);
        // 事务内按主键 id 判重执行 UPDATE 或 INSERT，防止命中 uk_panel_users_username 时静默覆写异 ID 用户密码与权限
        let mut conn = self.conn()?;
        let mut tx = conn.start_transaction(TxOpts::default())?;
        let exists: Option<i64> = tx.exec_first(
            "SELECT 1 FROM panel_users WHERE id = ? FOR UPDATE",
            (&safe_id,),
        )?;
        if exists.is_some() {
            let params: Vec<Value> = vec![
                safe_username.into(),
                safe_pw_hash.into(),
                safe_role.into(),
                enabled.into(),
                safe_remark.into(),
                ver.into(),
                tags_json.into(),
                safe_updated.into(),
                safe_id.into(),
            ];
            tx.exec_drop(
                "UPDATE panel_users
                 SET username=?, password_hash=?, role=?, enabled=?, remark=?, token_version=?, allowed_tags_json=?, updated_at=?
                 WHERE id=?",
                params,
            )?;
        } else {
            let params: Vec<Value> = vec![
                safe_id.into(),
                safe_username.into(),
                safe_pw_hash.into(),
                safe_role.into(),
                enabled.into(),
                safe_remark.into(),
                ver.into(),
                tags_json.into(),
                safe_created.into(),
                safe_updated.into(),
            ];
            tx.exec_drop(
                "INSERT INTO panel_users(id, username, password_hash, role, enabled, remark, token_version, allowed_tags_json, created_at, updated_at)
                 VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert_panel_user(&self, user: &PanelUser) -> AppResult<()> {
        let enabled = if user.enabled { 1i64 } else { 0i64 };
        let ver = user.token_version.max(1);
        let tags_json = serde_json::to_string(&user.allowed_tags).unwrap_or_else(|_| "[]".into());
        let params: Vec<Value> = vec![
            truncate_chars(&user.id, 191).into(),
            truncate_chars(&user.username, 191).into(),
            truncate_chars(&user.password_hash, 255).into(),
            truncate_chars(&user.role, 32).into(),
            enabled.into(),
            truncate_chars(&user.remark, 255).into(),
            ver.into(),
            tags_json.into(),
            truncate_chars(&user.created_at, 32).into(),
            truncate_chars(&user.updated_at, 32).into(),
        ];
        let mut conn = self.conn()?;
        match conn.exec_drop(
            "INSERT INTO panel_users(id, username, password_hash, role, enabled, remark, token_version, allowed_tags_json, created_at, updated_at)
             VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params,
        ) {
            Ok(()) => Ok(()),
            Err(mysql::Error::MySqlError(e)) if e.code == 1062 => {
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
        let mut sets: Vec<&str> = Vec::new();
        let mut params: Vec<Value> = Vec::new();
        if let Some(ref role) = patch.role {
            sets.push("role=?");
            params.push(truncate_chars(role, 32).into());
        }
        if let Some(enabled) = patch.enabled {
            sets.push("enabled=?");
            params.push((if enabled { 1i64 } else { 0i64 }).into());
        }
        if let Some(ref remark) = patch.remark {
            sets.push("remark=?");
            params.push(truncate_chars(remark, 255).into());
        }
        if let Some(ref pw_hash) = patch.password_hash {
            sets.push("password_hash=?");
            params.push(truncate_chars(pw_hash, 255).into());
        }
        if let Some(ref tags) = patch.allowed_tags {
            let tags_json = serde_json::to_string(tags).unwrap_or_else(|_| "[]".into());
            sets.push("allowed_tags_json=?");
            params.push(tags_json.into());
        }
        if patch.bump_token_version {
            sets.push(
                "token_version = CASE WHEN COALESCE(token_version, 1) < 1 THEN 2 ELSE token_version + 1 END",
            );
        }
        sets.push("updated_at=?");
        params.push(truncate_chars(&patch.updated_at, 32).into());
        let safe_id = truncate_chars(id, 191);
        params.push(safe_id.clone().into());
        let sql = format!("UPDATE panel_users SET {} WHERE id = ?", sets.join(", "));
        let mut conn = self.conn()?;
        conn.exec_drop(sql, params)?;
        if conn.affected_rows() == 0 {
            // MySQL CLIENT_FOUND_ROWS 未开启时值未变更也返回 0，需再查行确认是否存在
            let existing: Option<Row> = conn.exec_first(
                "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                        COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
                 FROM panel_users WHERE id = ?",
                (&safe_id,),
            )?;
            return Ok(existing.map(map_panel_user_row));
        }
        let row: Option<Row> = conn.exec_first(
            "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                    COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
             FROM panel_users WHERE id = ?",
            (&safe_id,),
        )?;
        Ok(row.map(map_panel_user_row))
    }

    /// 原子仅更新启用中子账号的密码哈希（及可选递增 `token_version`），绝不覆盖并发管理修改的 `role`/`allowed_tags`/`enabled`，也绝不复活已删除或禁用账号。
    pub fn change_panel_user_password_atomic(
        &self,
        id: &str,
        new_password_hash: &str,
        updated_at: &str,
        bump_token_version: bool,
    ) -> AppResult<Option<PanelUser>> {
        let mut conn = self.conn()?;
        let safe_hash = truncate_chars(new_password_hash, 255);
        let safe_updated = truncate_chars(updated_at, 32);
        let safe_id = truncate_chars(id, 191);
        let mut tx = conn.start_transaction(TxOpts::default())?;
        if bump_token_version {
            tx.exec_drop(
                "UPDATE panel_users
                 SET password_hash = ?,
                     token_version = CASE WHEN COALESCE(token_version, 1) < 1 THEN 2 ELSE token_version + 1 END,
                     updated_at = ?
                 WHERE id = ? AND enabled = 1",
                (&safe_hash, &safe_updated, &safe_id),
            )?;
        } else {
            tx.exec_drop(
                "UPDATE panel_users
                 SET password_hash = ?, updated_at = ?
                 WHERE id = ? AND enabled = 1",
                (&safe_hash, &safe_updated, &safe_id),
            )?;
        }
        // 新密码每次均带独立随机盐，若 affected_rows() == 0 说明目标账号不存在或已禁用，严禁继续 SELECT 误报成功
        if tx.affected_rows() == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let row: Option<Row> = tx.exec_first(
            "SELECT id, username, password_hash, role, enabled, remark, created_at, updated_at,
                    COALESCE(token_version, 1), COALESCE(allowed_tags_json, '[]')
             FROM panel_users WHERE id = ? AND enabled = 1",
            (&safe_id,),
        )?;
        tx.commit()?;
        Ok(row.map(map_panel_user_row))
    }

    pub fn delete_panel_user(&self, id: &str) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop("DELETE FROM panel_users WHERE id = ?", (id,))?;
        Ok(conn.affected_rows() > 0)
    }

    // ---------- Auto-Reply Rules ----------

    pub fn list_auto_reply_rules(&self) -> AppResult<Vec<AutoReplyRule>> {
        let mut conn = self.conn()?;
        let rows: Vec<AutoReplyRule> = conn.query_map(
            "SELECT id, name, enabled, priority, match_mode, keywords_json, exclude_keywords_json,
                    reply_text, image_path, notify_on_hit, cooldown_minutes, created_at, updated_at,
                    COALESCE(parse_mode, 'plain'), COALESCE(ai_enabled, 0), COALESCE(ai_prompt, ''),
                    file_path, COALESCE(no_webpage, 0),
                    COALESCE(auto_lead_tag, ''), COALESCE(auto_lead_status, ''), COALESCE(auto_assign_to, ''),
                    COALESCE(scene, 'all'), COALESCE(account_tags_json, '[]'), COALESCE(kb_categories_json, '[]')
             FROM auto_reply_rules ORDER BY priority ASC, updated_at DESC",
            map_auto_reply_rule_row,
        )?;
        Ok(rows)
    }

    pub fn upsert_auto_reply_rule(&self, rule: &AutoReplyRule) -> AppResult<()> {
        let kw_json = serde_json::to_string(&rule.keywords).unwrap_or_else(|_| "[]".into());
        let ex_json = serde_json::to_string(&rule.exclude_keywords).unwrap_or_else(|_| "[]".into());
        let acc_tags_json =
            serde_json::to_string(&rule.account_tags).unwrap_or_else(|_| "[]".into());
        let kb_cats_json =
            serde_json::to_string(&rule.kb_categories).unwrap_or_else(|_| "[]".into());
        let enabled = if rule.enabled { 1i64 } else { 0i64 };
        let notify = if rule.notify_on_hit { 1i64 } else { 0i64 };
        let ai_en = if rule.ai_enabled { 1i64 } else { 0i64 };
        let no_wp = if rule.no_webpage { 1i64 } else { 0i64 };
        let pm = if matches!(rule.parse_mode.as_str(), "markdown" | "html") {
            rule.parse_mode.clone()
        } else {
            "plain".to_string()
        };
        let sc = match rule.scene.trim() {
            "dm" => "dm".to_string(),
            "group" => "group".to_string(),
            _ => "all".to_string(),
        };
        let img_val: Value = match &rule.image_path {
            Some(s) => s.clone().into(),
            None => Value::NULL,
        };
        let file_val: Value = match &rule.file_path {
            Some(s) => s.clone().into(),
            None => Value::NULL,
        };
        let safe_id = truncate_chars(&rule.id, 191);
        let safe_name = truncate_chars(&rule.name, 255);
        let safe_mode = truncate_chars(&rule.match_mode, 32);
        let safe_lead_tag = truncate_chars(&rule.auto_lead_tag, 64);
        let safe_lead_status = truncate_chars(&rule.auto_lead_status, 32);
        let safe_assign = truncate_chars(&rule.auto_assign_to, 64);
        let safe_created = truncate_chars(&rule.created_at, 32);
        let safe_updated = truncate_chars(&rule.updated_at, 32);
        let params: Vec<Value> = vec![
            safe_id.into(),
            safe_name.clone().into(),
            enabled.into(),
            (rule.priority as i64).into(),
            safe_mode.clone().into(),
            kw_json.clone().into(),
            ex_json.clone().into(),
            rule.reply_text.clone().into(),
            pm.clone().into(),
            img_val.clone(),
            file_val.clone(),
            no_wp.into(),
            notify.into(),
            (rule.cooldown_minutes as i64).into(),
            ai_en.into(),
            rule.ai_prompt.clone().into(),
            safe_lead_tag.clone().into(),
            safe_lead_status.clone().into(),
            safe_assign.clone().into(),
            sc.clone().into(),
            acc_tags_json.clone().into(),
            kb_cats_json.clone().into(),
            safe_created.into(),
            safe_updated.clone().into(),
            // ON DUPLICATE KEY UPDATE:
            safe_name.into(),
            enabled.into(),
            (rule.priority as i64).into(),
            safe_mode.into(),
            kw_json.into(),
            ex_json.into(),
            rule.reply_text.clone().into(),
            pm.into(),
            img_val,
            file_val,
            no_wp.into(),
            notify.into(),
            (rule.cooldown_minutes as i64).into(),
            ai_en.into(),
            rule.ai_prompt.clone().into(),
            safe_lead_tag.into(),
            safe_lead_status.into(),
            safe_assign.into(),
            sc.into(),
            acc_tags_json.into(),
            kb_cats_json.into(),
            safe_updated.into(),
        ];
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO auto_reply_rules(
                id, name, enabled, priority, match_mode, keywords_json, exclude_keywords_json,
                reply_text, parse_mode, image_path, file_path, no_webpage, notify_on_hit, cooldown_minutes,
                ai_enabled, ai_prompt, auto_lead_tag, auto_lead_status, auto_assign_to,
                scene, account_tags_json, kb_categories_json, created_at, updated_at
             ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
             ON DUPLICATE KEY UPDATE
                name=?, enabled=?, priority=?, match_mode=?, keywords_json=?, exclude_keywords_json=?,
                reply_text=?, parse_mode=?, image_path=?, file_path=?, no_webpage=?, notify_on_hit=?, cooldown_minutes=?,
                ai_enabled=?, ai_prompt=?, auto_lead_tag=?, auto_lead_status=?, auto_assign_to=?,
                scene=?, account_tags_json=?, kb_categories_json=?, updated_at=?",
            params,
        )?;
        Ok(())
    }

    pub fn toggle_auto_reply_rule(&self, id: &str, enabled: bool) -> AppResult<Option<AutoReplyRule>> {
        let mut conn = self.conn()?;
        let en = if enabled { 1i64 } else { 0i64 };
        conn.exec_drop(
            "UPDATE auto_reply_rules SET enabled = ?, updated_at = ? WHERE id = ?",
            (en, now_str(), id),
        )?;
        // 直接在同一连接上按主键点查更新后的规则：既避免全表扫描，也防止同秒幂等启停时 MySQL affected_rows()==0 误判 404
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, enabled, priority, match_mode, keywords_json, exclude_keywords_json,
                    reply_text, image_path, notify_on_hit, cooldown_minutes, created_at, updated_at,
                    COALESCE(parse_mode, 'plain'), COALESCE(ai_enabled, 0), COALESCE(ai_prompt, ''),
                    file_path, COALESCE(no_webpage, 0),
                    COALESCE(auto_lead_tag, ''), COALESCE(auto_lead_status, ''), COALESCE(auto_assign_to, ''),
                    COALESCE(scene, 'all'), COALESCE(account_tags_json, '[]'), COALESCE(kb_categories_json, '[]')
             FROM auto_reply_rules WHERE id = ?",
            (id,),
        )?;
        Ok(row.map(map_auto_reply_rule_row))
    }

    pub fn delete_auto_reply_rule(&self, id: &str) -> AppResult<bool> {
        let mut conn = self.conn()?;
        let mut tx = conn.start_transaction(TxOpts::default())?;
        tx.exec_drop("DELETE FROM auto_reply_cooldowns WHERE rule_id = ?", (id,))?;
        tx.exec_drop("DELETE FROM auto_reply_rules WHERE id = ?", (id,))?;
        let deleted = tx.affected_rows() > 0;
        tx.commit()?;
        Ok(deleted)
    }

    // ---------- Persistent Auto-Reply Cooldowns ----------

    pub fn get_auto_reply_cooldown(
        &self,
        account_id: &str,
        user_id: i64,
        rule_id: &str,
    ) -> AppResult<Option<i64>> {
        let mut conn = self.conn()?;
        let res: Option<i64> = conn.exec_first(
            "SELECT last_replied_at_ts FROM auto_reply_cooldowns
             WHERE account_id = ? AND user_id = ? AND rule_id = ?",
            (account_id, user_id, rule_id),
        )?;
        Ok(res)
    }

    pub fn set_auto_reply_cooldown(
        &self,
        account_id: &str,
        user_id: i64,
        rule_id: &str,
        ts: i64,
    ) -> AppResult<()> {
        let safe_aid = truncate_chars(account_id, 191);
        let safe_rid = truncate_chars(rule_id, 191);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO auto_reply_cooldowns(account_id, user_id, rule_id, last_replied_at_ts)
             VALUES(?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE last_replied_at_ts = ?",
            (&safe_aid, user_id, &safe_rid, ts, ts),
        )?;
        Ok(())
    }

    pub fn list_all_auto_reply_cooldowns(&self) -> AppResult<Vec<(String, i64, String, i64)>> {
        let mut conn = self.conn()?;
        let rows: Vec<(String, i64, String, i64)> = conn.query_map(
            "SELECT account_id, user_id, rule_id, last_replied_at_ts FROM auto_reply_cooldowns",
            |mut r: Row| (col_str(&mut r, 0), col_i64(&mut r, 1), col_str(&mut r, 2), col_i64(&mut r, 3)),
        )?;
        Ok(rows)
    }

    pub fn prune_old_auto_reply_cooldowns(&self, cutoff_ts: i64) -> AppResult<usize> {
        let mut conn = self.conn()?;
        conn.exec_drop(
            "DELETE FROM auto_reply_cooldowns WHERE last_replied_at_ts < ?",
            (cutoff_ts,),
        )?;
        Ok(conn.affected_rows() as usize)
    }

    // ---------- Persistent Lead Pool & CRM Funnel ----------

    pub fn upsert_leads(&self, entries: &[LeadPoolEntry]) -> AppResult<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let mut count = 0usize;
        for chunk in entries.chunks(500) {
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let stmt = tx.prep(
                "INSERT INTO lead_pool(
                    user_id, username, name, phone, source_group, source, last_seen_label,
                    is_premium, tag, status, note, follow_up_count, last_contacted_at, last_variant, created_at, updated_at
                 ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
                 ON DUPLICATE KEY UPDATE
                    username = IF(? != '', ?, username),
                    name = IF(? != '', ?, name),
                    phone = IF(? != '', ?, phone),
                    source_group = IF(? != '', ?, source_group),
                    source = IF(? != '', ?, source),
                    last_seen_label = IF(? != '', ?, last_seen_label),
                    is_premium = GREATEST(is_premium, ?),
                    tag = IF(? != '', ?, tag),
                    status = IF(
                        (CASE ?
                            WHEN 'converted' THEN 4
                            WHEN 'ignored' THEN 3
                            WHEN 'replied' THEN 2
                            WHEN 'contacted' THEN 1
                            ELSE 0 END)
                        > (CASE status
                            WHEN 'converted' THEN 4
                            WHEN 'ignored' THEN 3
                            WHEN 'replied' THEN 2
                            WHEN 'contacted' THEN 1
                            ELSE 0 END),
                        ?,
                        status
                    ),
                    note = IF(? != '', ?, note),
                    follow_up_count = GREATEST(COALESCE(follow_up_count, 0), ?),
                    last_contacted_at = IF(? != '', ?, COALESCE(last_contacted_at, '')),
                    last_variant = IF(? != '', ?, COALESCE(last_variant, '')),
                    updated_at = ?",
            )?;
            for e in chunk {
                if e.user_id <= 0 {
                    continue;
                }
                let st = super::normalize_lead_status(&e.status).to_string();
                let username = truncate_chars(&e.username, 191);
                let name = truncate_chars(&e.name, 255);
                let phone = truncate_chars(&e.phone, 64);
                let source_group = truncate_chars(&e.source_group, 255);
                let source = truncate_chars(&e.source, 64);
                let last_seen = truncate_chars(&e.last_seen_label, 64);
                let is_prem = if e.is_premium { 1i64 } else { 0i64 };
                let tag = truncate_chars(&e.tag, 64);
                let note = truncate_chars(&e.note, 512);
                let fu_cnt = e.follow_up_count as i64;
                let last_contacted = truncate_chars(&e.last_contacted_at, 32);
                let last_variant = truncate_chars(&e.last_variant, 128);
                let safe_created = truncate_chars(&e.created_at, 32);
                let safe_updated = truncate_chars(&e.updated_at, 32);
                let params: Vec<Value> = vec![
                    e.user_id.into(),
                    username.clone().into(),
                    name.clone().into(),
                    phone.clone().into(),
                    source_group.clone().into(),
                    source.clone().into(),
                    last_seen.clone().into(),
                    is_prem.into(),
                    tag.clone().into(),
                    st.clone().into(),
                    note.clone().into(),
                    fu_cnt.into(),
                    last_contacted.clone().into(),
                    last_variant.clone().into(),
                    safe_created.into(),
                    safe_updated.clone().into(),
                    // ON DUPLICATE KEY UPDATE params (MySQL 8.4/9.x & MariaDB 兼容，无 VALUES() 弃用告警):
                    username.clone().into(),
                    username.into(),
                    name.clone().into(),
                    name.into(),
                    phone.clone().into(),
                    phone.into(),
                    source_group.clone().into(),
                    source_group.into(),
                    source.clone().into(),
                    source.into(),
                    last_seen.clone().into(),
                    last_seen.into(),
                    is_prem.into(),
                    tag.clone().into(),
                    tag.into(),
                    st.clone().into(),
                    st.into(),
                    note.clone().into(),
                    note.into(),
                    fu_cnt.into(),
                    last_contacted.clone().into(),
                    last_contacted.into(),
                    last_variant.clone().into(),
                    last_variant.into(),
                    safe_updated.into(),
                ];
                tx.exec_drop(&stmt, params)?;
                count += 1;
            }
            tx.commit()?;
        }
        Ok(count)
    }

    /// 供整库备份导出全量 CRM 线索池（避免查询上限截断）。
    pub fn list_all_leads(&self) -> AppResult<Vec<LeadPoolEntry>> {
        let mut conn = self.conn()?;
        let rows: Vec<LeadPoolEntry> = conn.query_map(
            "SELECT user_id, username, name, phone, source_group, source, last_seen_label,
                    is_premium, tag, status, note, created_at, updated_at,
                    COALESCE(follow_up_count, 0), COALESCE(last_contacted_at, ''), COALESCE(last_variant, '')
             FROM lead_pool ORDER BY updated_at DESC",
            map_lead_pool_row,
        )?;
        Ok(rows)
    }

    pub fn list_leads(
        &self,
        tag: Option<&str>,
        status: Option<&str>,
        q: Option<&str>,
        limit: usize,
    ) -> AppResult<Vec<LeadPoolEntry>> {
        let mut sql = String::from(
            "SELECT user_id, username, name, phone, source_group, source, last_seen_label,
                    is_premium, tag, status, note, created_at, updated_at,
                    COALESCE(follow_up_count, 0), COALESCE(last_contacted_at, ''), COALESCE(last_variant, '')
             FROM lead_pool WHERE 1=1",
        );
        let mut params: Vec<Value> = Vec::new();
        if let Some(t) = tag
            .map(|s| s.trim().trim_start_matches('#').trim())
            .filter(|s| !s.is_empty())
        {
            sql.push_str(" AND LOWER(TRIM(TRIM(LEADING '#' FROM TRIM(tag)))) = LOWER(?)");
            params.push(t.to_string().into());
        }
        if let Some(st) = status.map(str::trim).filter(|s| !s.is_empty() && *s != "all") {
            sql.push_str(" AND status = ?");
            params.push(st.to_string().into());
        }
        if let Some(kw) = q.map(str::trim).filter(|s| !s.is_empty()) {
            let pat = escape_like_pattern(&kw.to_lowercase());
            sql.push_str(
                " AND (LOWER(CAST(user_id AS CHAR)) LIKE ? ESCAPE '!' OR LOWER(username) LIKE ? ESCAPE '!' OR LOWER(name) LIKE ? ESCAPE '!' OR LOWER(phone) LIKE ? ESCAPE '!' OR LOWER(source_group) LIKE ? ESCAPE '!' OR LOWER(tag) LIKE ? ESCAPE '!' OR LOWER(note) LIKE ? ESCAPE '!' OR LOWER(last_variant) LIKE ? ESCAPE '!')",
            );
            for _ in 0..8 {
                params.push(pat.clone().into());
            }
        }
        sql.push_str(" ORDER BY updated_at DESC LIMIT ?");
        params.push((limit.clamp(1, 50_001) as i64).into());
        let mut conn = self.conn()?;
        let rows: Vec<LeadPoolEntry> = conn.exec_map(&sql, params, map_lead_pool_row)?;
        Ok(rows)
    }

    pub fn update_lead_crm(
        &self,
        user_id: i64,
        status: Option<&str>,
        tag: Option<&str>,
        note: Option<&str>,
    ) -> AppResult<bool> {
        let mut conn = self.conn()?;
        let now = now_str();
        let mut sets = vec!["updated_at = ?".to_string()];
        let mut params: Vec<Value> = vec![now.into()];
        if let Some(st) = status {
            sets.push("status = ?".to_string());
            params.push(truncate_chars(st, 32).into());
        }
        if let Some(t) = tag {
            sets.push("tag = ?".to_string());
            params.push(truncate_chars(t, 64).into());
        }
        if let Some(n) = note {
            sets.push("note = ?".to_string());
            params.push(truncate_chars(n, 512).into());
        }
        params.push(user_id.into());
        let sql = format!("UPDATE lead_pool SET {} WHERE user_id = ?", sets.join(", "));
        conn.exec_drop(&sql, params)?;
        if conn.affected_rows() > 0 {
            return Ok(true);
        }
        let exists: Option<u8> =
            conn.exec_first("SELECT 1 FROM lead_pool WHERE user_id = ?", (user_id,))?;
        Ok(exists.is_some())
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
        let clean_note: Option<String> = note.map(|n| truncate_chars(n.trim(), 500));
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
        let mut sets = vec!["updated_at = ?"];
        let clean_status = status.map(|st| truncate_chars(st, 32));
        let clean_tag = tag.map(|t| truncate_chars(t, 64));
        if clean_status.is_some() {
            sets.push("status = ?");
        }
        if clean_tag.is_some() {
            sets.push("tag = ?");
        }
        if apply_note {
            sets.push("note = ?");
        }
        let sql = format!("UPDATE lead_pool SET {} WHERE user_id = ?", sets.join(", "));
        let mut conn = self.conn()?;
        let now = now_str();
        let mut updated = 0usize;
        for chunk in unique_ids.chunks(500) {
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let stmt = tx.prep(&sql)?;
            let exists_stmt = tx.prep("SELECT 1 FROM lead_pool WHERE user_id = ?")?;
            let sel_note_stmt = if apply_note && norm_mode == "append" {
                Some(tx.prep("SELECT note FROM lead_pool WHERE user_id = ?")?)
            } else {
                None
            };
            for &uid in chunk {
                let merged_note = if apply_note {
                    let incoming = clean_note.as_deref().unwrap_or("");
                    if let Some(ref q) = sel_note_stmt {
                        let Some(existing) = tx.exec_first::<String, _, _>(q, (uid,))? else {
                            continue;
                        };
                        Some(super::Storage::merge_crm_batch_note(
                            &existing, incoming, "append",
                        ))
                    } else {
                        Some(super::Storage::merge_crm_batch_note("", incoming, "replace"))
                    }
                } else {
                    None
                };
                let mut params: Vec<Value> = vec![now.clone().into()];
                if let Some(ref st) = clean_status {
                    params.push(st.clone().into());
                }
                if let Some(ref t) = clean_tag {
                    params.push(t.clone().into());
                }
                if let Some(ref n) = merged_note {
                    params.push(n.clone().into());
                }
                params.push(uid.into());
                tx.exec_drop(&stmt, params)?;
                if tx.affected_rows() > 0 {
                    updated += 1;
                } else {
                    // MySQL 默认返回实际变更行数：同秒幂等更新为相同值时 affected_rows()==0，补查主键存在性与 SQLite 保持一致
                    let exists: Option<u8> = tx.exec_first(&exists_stmt, (uid,))?;
                    if exists.is_some() {
                        updated += 1;
                    }
                }
            }
            tx.commit()?;
        }
        Ok(updated)
    }

    pub fn get_lead_by_user_id(&self, user_id: i64) -> AppResult<Option<LeadPoolEntry>> {
        if user_id <= 0 {
            return Ok(None);
        }
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT user_id, username, name, phone, source_group, source, last_seen_label,
                    is_premium, tag, status, note, created_at, updated_at,
                    COALESCE(follow_up_count, 0), COALESCE(last_contacted_at, ''), COALESCE(last_variant, '')
             FROM lead_pool WHERE user_id = ?",
            (user_id,),
        )?;
        Ok(row.map(map_lead_pool_row))
    }

    pub fn record_lead_contacted_with_variant(
        &self,
        user_id: i64,
        is_followup: bool,
        variant: Option<&str>,
    ) -> AppResult<bool> {
        if user_id <= 0 {
            return Ok(false);
        }
        let mut conn = self.conn()?;
        let now = now_str();
        let clean_variant: String = variant
            .map(|s| s.trim().chars().take(80).collect())
            .unwrap_or_default();
        let sql = if is_followup {
            "UPDATE lead_pool
             SET status = IF(status = 'new', 'contacted', status),
                 follow_up_count = COALESCE(follow_up_count, 0) + 1,
                 last_contacted_at = ?,
                 last_variant = IF(? != '', ?, COALESCE(last_variant, '')),
                 updated_at = ?
             WHERE user_id = ?"
        } else {
            "UPDATE lead_pool
             SET status = IF(status = 'new', 'contacted', status),
                 last_contacted_at = ?,
                 last_variant = IF(? != '', ?, COALESCE(last_variant, '')),
                 updated_at = ?
             WHERE user_id = ?"
        };
        conn.exec_drop(sql, (&now, &clean_variant, &clean_variant, &now, user_id))?;
        if conn.affected_rows() > 0 {
            return Ok(true);
        }
        // 同秒重复记录非追单触达且状态/变体未变时 MySQL affected_rows()==0，补查主键确认存在性与 SQLite 一致
        let exists: Option<u8> =
            conn.exec_first("SELECT 1 FROM lead_pool WHERE user_id = ?", (user_id,))?;
        Ok(exists.is_some())
    }

    pub fn advance_lead_status_if_present(&self, user_id: i64, next_status: &str) -> AppResult<bool> {
        if user_id <= 0 {
            return Ok(false);
        }
        let mut conn = self.conn()?;
        let now = now_str();
        match next_status {
            "contacted" => {
                conn.exec_drop(
                    "UPDATE lead_pool SET status = 'contacted', last_contacted_at = ?, updated_at = ? WHERE user_id = ? AND status = 'new'",
                    (&now, &now, user_id),
                )?;
            }
            "replied" => {
                conn.exec_drop(
                    "UPDATE lead_pool SET status = 'replied', updated_at = ? WHERE user_id = ? AND status IN ('new', 'contacted')",
                    (&now, user_id),
                )?;
            }
            _ => return Ok(false),
        }
        Ok(conn.affected_rows() > 0)
    }

    pub fn lead_funnel_stats(&self) -> AppResult<LeadFunnelStats> {
        let mut conn = self.conn()?;
        let rows: Vec<(String, i64)> =
            conn.query("SELECT status, COUNT(*) FROM lead_pool GROUP BY status")?;
        let mut stats = LeadFunnelStats::default();
        for (st, cnt) in rows {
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
        let mut conn = self.conn()?;
        let n: Option<i64> = conn.query_first("SELECT COUNT(*) FROM lead_pool")?;
        Ok(n.unwrap_or(0).max(0) as usize)
    }

    pub fn delete_leads(&self, user_ids: &[i64]) -> AppResult<usize> {
        if user_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let mut removed = 0usize;
        for chunk in user_ids.chunks(500) {
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let stmt = tx.prep("DELETE FROM lead_pool WHERE user_id = ?")?;
            for &uid in chunk {
                tx.exec_drop(&stmt, (uid,))?;
                removed += tx.affected_rows() as usize;
            }
            tx.commit()?;
        }
        Ok(removed)
    }

    pub fn clear_leads(&self) -> AppResult<usize> {
        let mut conn = self.conn()?;
        conn.query_drop("DELETE FROM lead_pool")?;
        Ok(conn.affected_rows() as usize)
    }

    pub fn list_lead_tag_counts_raw(&self) -> AppResult<Vec<(String, usize)>> {
        let mut conn = self.conn()?;
        let rows: Vec<(String, i64)> =
            conn.query("SELECT tag, COUNT(*) FROM lead_pool WHERE TRIM(tag) != '' GROUP BY tag")?;
        Ok(rows
            .into_iter()
            .filter_map(|(tag, cnt)| if cnt > 0 { Some((tag, cnt as usize)) } else { None })
            .collect())
    }

    /// 跨全表重命名/合并或清空 CRM 线索池分组标签（使用 `BINARY` 比较确保纯大小写规范化如 `vip` -> `VIP` 在 ci 排序规则下也能落库）。
    pub fn rewrite_lead_tag(&self, from_tag: &str, to_tag: &str) -> AppResult<usize> {
        let norm_from = from_tag.trim().trim_start_matches('#').trim();
        if norm_from.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let safe_to = truncate_chars(to_tag.trim().trim_start_matches('#').trim(), 64);
        conn.exec_drop(
            "UPDATE lead_pool
             SET tag = ?, updated_at = ?
             WHERE LOWER(TRIM(TRIM(LEADING '#' FROM TRIM(tag)))) = LOWER(?)
               AND CAST(tag AS BINARY) != CAST(? AS BINARY)",
            (&safe_to, now_str(), norm_from, &safe_to),
        )?;
        Ok(conn.affected_rows() as usize)
    }

    // ---------- Support Inbox Dialog Claims & Notes ----------

    pub fn list_dialog_notes(&self, account_id: Option<&str>) -> AppResult<Vec<DialogNoteRecord>> {
        let mut conn = self.conn()?;
        let rows: Vec<DialogNoteRecord> =
            if let Some(aid) = account_id.map(str::trim).filter(|s| !s.is_empty()) {
                conn.exec_map(
                    "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
                     FROM dialog_notes WHERE account_id = ? ORDER BY updated_at DESC LIMIT 2000",
                    (aid,),
                    |mut r: Row| DialogNoteRecord {
                        account_id: col_str(&mut r, 0),
                        dialog_id: col_i64(&mut r, 1),
                        assignee: col_str(&mut r, 2),
                        note: col_str(&mut r, 3),
                        status: col_str(&mut r, 4),
                        follow_up_at: col_str(&mut r, 5),
                        updated_at: col_str(&mut r, 6),
                    },
                )?
            } else {
                conn.query_map(
                    "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
                     FROM dialog_notes ORDER BY updated_at DESC LIMIT 5000",
                    |mut r: Row| DialogNoteRecord {
                        account_id: col_str(&mut r, 0),
                        dialog_id: col_i64(&mut r, 1),
                        assignee: col_str(&mut r, 2),
                        note: col_str(&mut r, 3),
                        status: col_str(&mut r, 4),
                        follow_up_at: col_str(&mut r, 5),
                        updated_at: col_str(&mut r, 6),
                    },
                )?
            };
        Ok(rows)
    }

    pub fn get_dialog_note(
        &self,
        account_id: &str,
        dialog_id: i64,
    ) -> AppResult<Option<DialogNoteRecord>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
             FROM dialog_notes WHERE account_id = ? AND dialog_id = ?",
            (account_id, dialog_id),
        )?;
        Ok(row.map(|mut r| DialogNoteRecord {
            account_id: col_str(&mut r, 0),
            dialog_id: col_i64(&mut r, 1),
            assignee: col_str(&mut r, 2),
            note: col_str(&mut r, 3),
            status: col_str(&mut r, 4),
            follow_up_at: col_str(&mut r, 5),
            updated_at: col_str(&mut r, 6),
        }))
    }

    /// 供整库备份导出全量客服会话认领与备注（避免 5,000 行查询上限截断）。
    pub fn list_all_dialog_notes(&self) -> AppResult<Vec<DialogNoteRecord>> {
        let mut conn = self.conn()?;
        let rows: Vec<DialogNoteRecord> = conn.query_map(
            "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
             FROM dialog_notes ORDER BY updated_at DESC",
            |mut r: Row| DialogNoteRecord {
                account_id: col_str(&mut r, 0),
                dialog_id: col_i64(&mut r, 1),
                assignee: col_str(&mut r, 2),
                note: col_str(&mut r, 3),
                status: col_str(&mut r, 4),
                follow_up_at: col_str(&mut r, 5),
                updated_at: col_str(&mut r, 6),
            },
        )?;
        Ok(rows)
    }

    pub fn upsert_dialog_note(&self, rec: &DialogNoteRecord) -> AppResult<()> {
        let safe_aid = truncate_chars(&rec.account_id, 191);
        let safe_assignee = truncate_chars(&rec.assignee, 64);
        let safe_note = truncate_chars(&rec.note, 512);
        let safe_status = truncate_chars(&rec.status, 32);
        let safe_fu = truncate_chars(&rec.follow_up_at, 32);
        let safe_updated = truncate_chars(&rec.updated_at, 32);
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO dialog_notes(account_id, dialog_id, assignee, note, status, follow_up_at, updated_at)
             VALUES(?, ?, ?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
                assignee = ?,
                note = ?,
                status = ?,
                follow_up_at = ?,
                updated_at = ?",
            (
                &safe_aid,
                rec.dialog_id,
                &safe_assignee,
                &safe_note,
                &safe_status,
                &safe_fu,
                &safe_updated,
                &safe_assignee,
                &safe_note,
                &safe_status,
                &safe_fu,
                &safe_updated,
            ),
        )?;
        Ok(())
    }

    /// 事务内行锁原子认领未认领对话：仅当记录不存在或 `TRIM(assignee) == ''` 时写入认领坐席并推进状态至 `following`，
    /// 若并发已被其他坐席抢先认领则返回 `Ok(None)` 绝不覆写。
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
        let safe_aid = truncate_chars(account_id, 191);
        let safe_assignee = truncate_chars(clean_assignee, 64);
        let safe_updated = truncate_chars(updated_at, 32);
        let mut conn = self.conn()?;
        let mut tx = conn.start_transaction(TxOpts::default())?;
        let existing_row: Option<Row> = tx.exec_first(
            "SELECT account_id, dialog_id, assignee, note, status, follow_up_at, updated_at
             FROM dialog_notes WHERE account_id = ? AND dialog_id = ? FOR UPDATE",
            (&safe_aid, dialog_id),
        )?;
        let result = match existing_row {
            Some(mut r) => {
                let dn = DialogNoteRecord {
                    account_id: col_str(&mut r, 0),
                    dialog_id: col_i64(&mut r, 1),
                    assignee: col_str(&mut r, 2),
                    note: col_str(&mut r, 3),
                    status: col_str(&mut r, 4),
                    follow_up_at: col_str(&mut r, 5),
                    updated_at: col_str(&mut r, 6),
                };
                if !dn.assignee.trim().is_empty() {
                    None
                } else {
                    let next_status = if dn.status.trim().is_empty()
                        || dn.status == "open"
                        || dn.status == "resolved"
                    {
                        "following".to_string()
                    } else {
                        dn.status
                    };
                    tx.exec_drop(
                        "UPDATE dialog_notes
                         SET assignee = ?, status = ?, updated_at = ?
                         WHERE account_id = ? AND dialog_id = ? AND TRIM(assignee) = ''",
                        (&safe_assignee, &next_status, &safe_updated, &safe_aid, dialog_id),
                    )?;
                    if tx.affected_rows() == 0 {
                        None
                    } else {
                        Some(DialogNoteRecord {
                            account_id: safe_aid.clone(),
                            dialog_id,
                            assignee: safe_assignee.clone(),
                            note: dn.note,
                            status: next_status,
                            follow_up_at: dn.follow_up_at,
                            updated_at: safe_updated.clone(),
                        })
                    }
                }
            }
            None => {
                // 使用 INSERT IGNORE 避免多坐席并发抢占同一新对话时在 READ COMMITTED 下触发 1062 主键冲突或 1213 间隙死锁
                tx.exec_drop(
                    "INSERT IGNORE INTO dialog_notes(account_id, dialog_id, assignee, note, status, follow_up_at, updated_at)
                     VALUES(?, ?, ?, '', 'following', '', ?)",
                    (&safe_aid, dialog_id, &safe_assignee, &safe_updated),
                )?;
                if tx.affected_rows() == 0 {
                    None
                } else {
                    Some(DialogNoteRecord {
                        account_id: safe_aid.clone(),
                        dialog_id,
                        assignee: safe_assignee.clone(),
                        note: String::new(),
                        status: "following".to_string(),
                        follow_up_at: String::new(),
                        updated_at: safe_updated.clone(),
                    })
                }
            }
        };
        tx.commit()?;
        Ok(result)
    }

    pub fn delete_dialog_note(&self, account_id: &str, dialog_id: i64) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop(
            "DELETE FROM dialog_notes WHERE account_id = ? AND dialog_id = ?",
            (account_id, dialog_id),
        )?;
        Ok(conn.affected_rows() > 0)
    }

    // ---------- Persistent Proxy Asset Pool ----------

    pub fn list_proxy_pool(&self) -> AppResult<Vec<ProxyPoolEntry>> {
        let mut conn = self.conn()?;
        let rows: Vec<ProxyPoolEntry> = conn.query_map(
            "SELECT id, name, proxy_type, addr, port, username, password,
                    status, latency_ms, last_checked_at, last_error, note, created_at, updated_at
             FROM proxy_pool ORDER BY created_at DESC",
            map_proxy_pool_row,
        )?;
        Ok(rows)
    }

    pub fn get_proxy_pool_entry(&self, id: &str) -> AppResult<Option<ProxyPoolEntry>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, proxy_type, addr, port, username, password,
                    status, latency_ms, last_checked_at, last_error, note, created_at, updated_at
             FROM proxy_pool WHERE id = ?",
            (id,),
        )?;
        Ok(row.map(map_proxy_pool_row))
    }

    pub fn upsert_proxy_pool_entries(&self, entries: &[ProxyPoolEntry]) -> AppResult<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let mut count = 0usize;
        for chunk in entries.chunks(500) {
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let stmt = tx.prep(
                "INSERT INTO proxy_pool(
                    id, name, proxy_type, addr, port, username, password,
                    status, latency_ms, last_checked_at, last_error, note, created_at, updated_at
                 ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)
                 ON DUPLICATE KEY UPDATE
                    name = ?,
                    proxy_type = ?,
                    addr = ?,
                    port = ?,
                    username = ?,
                    password = ?,
                    status = ?,
                    latency_ms = ?,
                    last_checked_at = ?,
                    last_error = ?,
                    note = ?,
                    updated_at = ?",
            )?;
            for e in chunk {
                let safe_name = truncate_chars(&e.name, 128);
                let safe_pt = e.proxy_type.as_str().to_string();
                let safe_addr = truncate_chars(&e.addr, 255);
                let safe_user = truncate_chars(&e.username, 512);
                let safe_pass = truncate_chars(&e.password, 512);
                let safe_status = truncate_chars(&e.status, 32);
                let safe_checked = truncate_chars(&e.last_checked_at, 32);
                let safe_err = truncate_chars(&e.last_error, 255);
                let safe_note = truncate_chars(&e.note, 255);
                let safe_created = truncate_chars(&e.created_at, 32);
                let safe_updated = truncate_chars(&e.updated_at, 32);
                let params: Vec<Value> = vec![
                    truncate_chars(&e.id, 64).into(),
                    safe_name.clone().into(),
                    safe_pt.clone().into(),
                    safe_addr.clone().into(),
                    (e.port as i64).into(),
                    safe_user.clone().into(),
                    safe_pass.clone().into(),
                    safe_status.clone().into(),
                    (e.latency_ms as i64).into(),
                    safe_checked.clone().into(),
                    safe_err.clone().into(),
                    safe_note.clone().into(),
                    safe_created.into(),
                    safe_updated.clone().into(),
                    // ON DUPLICATE KEY UPDATE params:
                    safe_name.into(),
                    safe_pt.into(),
                    safe_addr.into(),
                    (e.port as i64).into(),
                    safe_user.into(),
                    safe_pass.into(),
                    safe_status.into(),
                    (e.latency_ms as i64).into(),
                    safe_checked.into(),
                    safe_err.into(),
                    safe_note.into(),
                    safe_updated.into(),
                ];
                tx.exec_drop(&stmt, params)?;
                count += 1;
            }
            tx.commit()?;
        }
        Ok(count)
    }

    pub fn update_proxy_pool_health(
        &self,
        id: &str,
        status: &str,
        latency_ms: u64,
        last_error: &str,
    ) -> AppResult<()> {
        let mut conn = self.conn()?;
        let now = now_str();
        let safe_status = truncate_chars(status, 32);
        let safe_err = truncate_chars(last_error, 255);
        conn.exec_drop(
            "UPDATE proxy_pool
             SET status = ?, latency_ms = ?, last_checked_at = ?, last_error = ?, updated_at = ?
             WHERE id = ?",
            (&safe_status, latency_ms as i64, &now, &safe_err, &now, id),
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
        let mut conn = self.conn()?;
        let safe_updated = truncate_chars(updated_at, 32);
        match (name, note) {
            (Some(n), Some(nt)) => {
                let safe_name = truncate_chars(n, 128);
                let safe_note = truncate_chars(nt, 255);
                conn.exec_drop(
                    "UPDATE proxy_pool SET name = ?, note = ?, updated_at = ? WHERE id = ?",
                    (&safe_name, &safe_note, &safe_updated, id),
                )?;
            }
            (Some(n), None) => {
                let safe_name = truncate_chars(n, 128);
                conn.exec_drop(
                    "UPDATE proxy_pool SET name = ?, updated_at = ? WHERE id = ?",
                    (&safe_name, &safe_updated, id),
                )?;
            }
            (None, Some(nt)) => {
                let safe_note = truncate_chars(nt, 255);
                conn.exec_drop(
                    "UPDATE proxy_pool SET note = ?, updated_at = ? WHERE id = ?",
                    (&safe_note, &safe_updated, id),
                )?;
            }
            (None, None) => return Ok(None),
        }
        // MySQL 未启用 CLIENT_FOUND_ROWS 时同秒相同内容写回 affected_rows 为 0，直接在当前连接查行返回真实存在性，避免二次借用连接池
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, proxy_type, addr, port, username, password,
                    status, latency_ms, last_checked_at, last_error, note, created_at, updated_at
             FROM proxy_pool WHERE id = ?",
            (id,),
        )?;
        Ok(row.map(map_proxy_pool_row))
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
        let mut conn = self.conn()?;
        let safe_note = truncate_chars(note, 255);
        let safe_updated = truncate_chars(updated_at, 32);
        let mut updated = 0usize;
        for chunk in ids.chunks(500) {
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let stmt = tx.prep("UPDATE proxy_pool SET note = ?, updated_at = ? WHERE id = ?")?;
            let exists_stmt = tx.prep("SELECT 1 FROM proxy_pool WHERE id = ? LIMIT 1")?;
            for id in chunk {
                tx.exec_drop(&stmt, (&safe_note, &safe_updated, id))?;
                if tx.affected_rows() > 0 {
                    updated += 1;
                } else {
                    let exists: Option<i64> = tx.exec_first(&exists_stmt, (id,))?;
                    if exists.is_some() {
                        updated += 1;
                    }
                }
            }
            tx.commit()?;
        }
        Ok(updated)
    }

    pub fn delete_proxy_pool_entry(&self, id: &str) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop("DELETE FROM proxy_pool WHERE id = ?", (id,))?;
        Ok(conn.affected_rows() > 0)
    }

    // ---------- Task Logs ----------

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
            phone: truncate_chars(phone, 64),
            op: truncate_chars(op, 255),
            state: truncate_chars(state, 64),
            note: note.to_string(),
            operator: truncate_chars(operator, 128),
        };
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO task_logs(id, time, phone, op, state, note, operator) VALUES(?, ?, ?, ?, ?, ?, ?)",
            (
                &entry.id,
                &entry.time,
                &entry.phone,
                &entry.op,
                &entry.state,
                &entry.note,
                &entry.operator,
            ),
        )?;
        Ok(entry)
    }

    pub fn read_logs(&self, limit: usize) -> AppResult<Vec<LogEntry>> {
        let mut conn = self.conn()?;
        let rows: Vec<LogEntry> = if limit > 0 {
            conn.exec_map(
                "SELECT id, time, phone, op, state, note, COALESCE(operator, '') FROM task_logs ORDER BY seq DESC LIMIT ?",
                (limit as i64,),
                map_log_row,
            )?
        } else {
            conn.query_map(
                "SELECT id, time, phone, op, state, note, COALESCE(operator, '') FROM task_logs ORDER BY seq DESC",
                map_log_row,
            )?
        };
        Ok(rows)
    }

    pub fn clear_logs(&self) -> AppResult<()> {
        let mut conn = self.conn()?;
        conn.query_drop("DELETE FROM task_logs")?;
        Ok(())
    }

    pub fn ping(&self) -> AppResult<()> {
        let mut conn = self.conn()?;
        let _: Option<i64> = conn.query_first("SELECT 1")?;
        Ok(())
    }

    pub fn get_meta_value(&self, key: &str) -> AppResult<Option<String>> {
        let mut conn = self.conn()?;
        let val: Option<String> = conn.exec_first(
            "SELECT value FROM settings WHERE `key` = ?",
            (key,),
        )?;
        Ok(val)
    }

    pub fn set_meta_value(&self, key: &str, value: &str) -> AppResult<()> {
        let mut conn = self.conn()?;
        if value.is_empty() {
            conn.exec_drop("DELETE FROM settings WHERE `key` = ?", (key,))?;
        } else {
            conn.exec_drop(
                "INSERT INTO settings(`key`, value) VALUES(?, ?)
                 ON DUPLICATE KEY UPDATE value = ?",
                (key, value, value),
            )?;
        }
        Ok(())
    }

    pub fn get_token_version(&self) -> AppResult<i64> {
        let mut conn = self.conn()?;
        let val: Option<String> =
            conn.query_first("SELECT value FROM settings WHERE `key` = 'auth_token_version'")?;
        Ok(val
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(1)
            .max(1))
    }

    pub fn bump_token_version(&self) -> AppResult<i64> {
        let mut conn = self.conn()?;
        let mut tx = conn.start_transaction(TxOpts::default())?;
        // 单条原子语句递增版本（利用 InnoDB 行排他锁防并发丢失递增）
        tx.query_drop(
            "INSERT INTO settings(`key`, value) VALUES('auth_token_version', '2')
             ON DUPLICATE KEY UPDATE
                value = CAST(GREATEST(1, COALESCE(CAST(value AS SIGNED), 1)) + 1 AS CHAR)",
        )?;
        let next: i64 = tx
            .query_first::<String, _>(
                "SELECT value FROM settings WHERE `key` = 'auth_token_version'",
            )?
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(2);
        tx.commit()?;
        Ok(next)
    }

    pub fn delete_finished_tasks(&self, protected_ids: &[String]) -> AppResult<Vec<String>> {
        let mut conn = self.conn()?;
        let ids: Vec<String> = conn.query_map(
            "SELECT id FROM tasks WHERE status NOT IN ('执行中', '正在停止', '已中断，待继续')",
            |mut r: Row| col_str(&mut r, 0),
        )?;
        let targets: Vec<String> = ids
            .into_iter()
            .filter(|id| !protected_ids.iter().any(|p| p == id))
            .collect();
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        // 单事务内先按状态条件原子删除任务行，再级联清理 task_items，防止并发恢复为执行中的任务被误删明细
        let mut tx = conn.start_transaction(TxOpts::default())?;
        let del_task = tx.prep(
            "DELETE FROM tasks WHERE id = ? AND status NOT IN ('执行中', '正在停止', '已中断，待继续')",
        )?;
        let del_items = tx.prep("DELETE FROM task_items WHERE task_id = ?")?;
        let mut deleted = Vec::new();
        for id in targets {
            tx.exec_drop(&del_task, (&id,))?;
            if tx.affected_rows() > 0 {
                tx.exec_drop(&del_items, (&id,))?;
                deleted.push(id);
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
        let mut sql = String::from(
            "SELECT id, time, phone, op, state, note, COALESCE(operator, '') FROM task_logs WHERE 1=1",
        );
        let mut params: Vec<Value> = Vec::new();

        if let Some(preset) = filter
            .preset
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match preset.to_ascii_lowercase().as_str() {
                "errors" => {
                    let placeholders = vec!["?"; super::LOG_ERROR_STATES.len()].join(", ");
                    sql.push_str(&format!(" AND state IN ({placeholders})"));
                    for s in super::LOG_ERROR_STATES {
                        params.push((*s).to_string().into());
                    }
                }
                "audit" => {
                    let kw_clauses =
                        vec!["LOWER(op) LIKE ? ESCAPE '!'"; super::LOG_AUDIT_OP_KEYWORDS.len()]
                            .join(" OR ");
                    sql.push_str(&format!(
                        " AND (TRIM(COALESCE(operator, '')) <> '' OR {kw_clauses})"
                    ));
                    for kw in super::LOG_AUDIT_OP_KEYWORDS {
                        params.push(escape_like_pattern(&kw.to_ascii_lowercase()).into());
                    }
                }
                "bot" => {
                    let kw_clauses =
                        vec!["LOWER(op) LIKE ? ESCAPE '!'"; super::LOG_BOT_OP_KEYWORDS.len()]
                            .join(" OR ");
                    sql.push_str(&format!(" AND ({kw_clauses})"));
                    for kw in super::LOG_BOT_OP_KEYWORDS {
                        params.push(escape_like_pattern(kw).into());
                    }
                }
                "roles" => {
                    let kw_clauses =
                        vec!["LOWER(op) LIKE ? ESCAPE '!'"; super::LOG_ROLE_OP_KEYWORDS.len()]
                            .join(" OR ");
                    sql.push_str(&format!(" AND ({kw_clauses})"));
                    for kw in super::LOG_ROLE_OP_KEYWORDS {
                        params.push(escape_like_pattern(&kw.to_lowercase()).into());
                    }
                }
                "nurture" => {
                    let kw_clauses =
                        vec!["LOWER(op) LIKE ? ESCAPE '!'"; super::LOG_NURTURE_OP_KEYWORDS.len()]
                            .join(" OR ");
                    sql.push_str(&format!(" AND ({kw_clauses})"));
                    for kw in super::LOG_NURTURE_OP_KEYWORDS {
                        params.push(escape_like_pattern(&kw.to_lowercase()).into());
                    }
                }
                "self_heal" => {
                    let kw_clauses =
                        vec!["LOWER(op) LIKE ? ESCAPE '!'"; super::LOG_SELF_HEAL_OP_KEYWORDS.len()]
                            .join(" OR ");
                    sql.push_str(&format!(" AND ({kw_clauses})"));
                    for kw in super::LOG_SELF_HEAL_OP_KEYWORDS {
                        params.push(escape_like_pattern(&kw.to_lowercase()).into());
                    }
                }
                _ => {}
            }
        }
        if let Some(p) = filter.phone.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if p == "-" {
                sql.push_str(" AND (TRIM(COALESCE(phone, '')) = '' OR TRIM(phone) = '-')");
            } else {
                sql.push_str(" AND LOWER(phone) LIKE ? ESCAPE '!'");
                params.push(escape_like_pattern(&p.to_ascii_lowercase()).into());
            }
        }
        if let Some(st) = filter.state.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND state = ?");
            params.push(st.to_string().into());
        }
        if let Some(op) = filter
            .operator
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            sql.push_str(" AND LOWER(TRIM(COALESCE(operator, ''))) = LOWER(?)");
            params.push(op.to_string().into());
        }
        if let Some(bound_from) = super::normalize_log_date_bound(filter.date_from.as_deref(), false)
        {
            sql.push_str(" AND time >= ?");
            params.push(bound_from.into());
        }
        if let Some(bound_to) = super::normalize_log_date_bound(filter.date_to.as_deref(), true) {
            sql.push_str(" AND time <= ?");
            params.push(bound_to.into());
        }
        if let Some(kw) = filter.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let pat = escape_like_pattern(&kw.to_lowercase());
            sql.push_str(
                " AND (LOWER(phone) LIKE ? ESCAPE '!' OR LOWER(op) LIKE ? ESCAPE '!' OR LOWER(state) LIKE ? ESCAPE '!' OR LOWER(note) LIKE ? ESCAPE '!' OR LOWER(operator) LIKE ? ESCAPE '!')",
            );
            params.push(pat.clone().into());
            params.push(pat.clone().into());
            params.push(pat.clone().into());
            params.push(pat.clone().into());
            params.push(pat.into());
        }

        sql.push_str(" ORDER BY seq DESC");
        if limit > 0 {
            sql.push_str(" LIMIT ?");
            params.push((limit as i64).into());
        }

        let mut conn = self.conn()?;
        let rows: Vec<LogEntry> = conn.exec_map(&sql, params, map_log_row)?;
        Ok(rows)
    }

    pub fn prune_old_logs(&self, max_keep: usize) -> AppResult<usize> {
        if max_keep == 0 {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let cutoff: Option<i64> = conn.exec_first(
            "SELECT seq FROM task_logs ORDER BY seq DESC LIMIT 1 OFFSET ?",
            (max_keep as i64,),
        )?;
        let Some(seq) = cutoff else {
            return Ok(0);
        };
        conn.exec_drop("DELETE FROM task_logs WHERE seq <= ?", (seq,))?;
        Ok(conn.affected_rows() as usize)
    }

    // ---------- SQLite -> MySQL Idempotent Migration ----------

    pub fn import_sqlite_snapshot(
        &self,
        snap: SqliteSnapshot,
        admin_username: &str,
        uploads_dir: Option<&std::path::Path>,
    ) -> AppResult<SqliteMigrationReport> {
        let mut report = SqliteMigrationReport::default();

        if let Some(s) = snap.app_settings {
            let safe_s = Storage::sanitize_restored_settings(s);
            self.save_settings(&safe_s)?;
            report.settings += 1;
        }
        if let Some(ref hash) = snap.admin_password_hash {
            if self.get_admin_password_hash()?.is_none() {
                self.set_admin_password_hash(hash)?;
                report.settings += 1;
            }
        }
        if let Some(migrated_ver) = snap.admin_token_version.filter(|&v| v > 1) {
            let cur_ver = self.get_token_version()?;
            if migrated_ver > cur_ver {
                self.set_meta_value("auth_token_version", &migrated_ver.to_string())?;
            }
        }

        {
            // 一次性拉取现有 session_path -> id 映射并立即归还连接，消除 N 次循环查库与嵌套双连接占用
            let mut existing_sessions: HashMap<String, String> = {
                let mut conn = self.conn()?;
                conn.query_map(
                    "SELECT session_path, id FROM accounts",
                    |mut r: Row| (col_str(&mut r, 0), col_str(&mut r, 1)),
                )?
                .into_iter()
                .collect()
            };
            for acc in &snap.accounts {
                let safe_id = truncate_chars(&acc.id, 191);
                let safe_session = truncate_chars(&acc.session_path, 512);
                if safe_id.trim().is_empty() || safe_session.trim().is_empty() {
                    continue;
                }
                // 防 uk_accounts_session_path 次级唯一键碰撞：若目标 MySQL 已有异 ID 同 session_path 账号则跳过，避免错位覆写产生孤儿子记录
                if let Some(eid) = existing_sessions.get(&safe_session) {
                    if eid != &safe_id {
                        continue;
                    }
                }
                self.upsert_account(acc)?;
                existing_sessions.insert(safe_session, safe_id);
                report.accounts += 1;
            }
        }

        for (account_id, fetched_at, complete, note, groups) in &snap.joined_groups_caches {
            if account_id.trim().is_empty() {
                continue;
            }
            self.save_joined_groups_with_time(account_id, fetched_at, *complete, note, groups)?;
            report.joined_groups_caches += 1;
        }

        for tpl in snap
            .templates
            .into_iter()
            .filter_map(Storage::sanitize_restored_template)
        {
            self.upsert_template(&tpl)?;
            report.templates += 1;
        }

        for preset in snap
            .target_presets
            .into_iter()
            .filter_map(Storage::sanitize_restored_target_preset)
        {
            self.upsert_target_preset(&preset)?;
            report.target_presets += 1;
        }

        // 先合并托管 Bot 并记录身份去重映射（旧 ID → 规范 ID），供定时计划、历史搬运任务、搬运预设、订阅者及待撤回队列联动重写
        let mut bot_id_remap: HashMap<String, String> = HashMap::new();
        if !snap.managed_bots.is_empty() {
            let _guard = Storage::managed_bots_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::ManagedBotRecord> = self
                .get_meta_value("managed_bots_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let valid_bots: Vec<_> = snap
                .managed_bots
                .into_iter()
                .filter_map(Storage::sanitize_restored_managed_bot)
                .collect();
            let (added_bots, remap) =
                Storage::merge_managed_bots_into_list(&mut merged, valid_bots);
            bot_id_remap = remap;
            if added_bots > 0 {
                let raw = serde_json::to_string(&merged)
                    .map_err(|e| AppError::internal(format!("序列化 Bot 列表失败: {e}")))?;
                self.set_meta_value("managed_bots_json", &raw)?;
                report.managed_bots += added_bots;
            }
        }

        for job in snap.scheduled_jobs {
            if let Some(mut safe_job) = Storage::sanitize_restored_job(job, uploads_dir) {
                Storage::remap_scheduled_job_bot_ids(&mut safe_job, &bot_id_remap);
                self.upsert_scheduled_job(&safe_job)?;
                report.scheduled_jobs += 1;
            }
        }

        for rule in snap.auto_reply_rules {
            if let Some(safe_rule) = Storage::sanitize_restored_rule(rule, uploads_dir) {
                self.upsert_auto_reply_rule(&safe_rule)?;
                report.auto_reply_rules += 1;
            }
        }

        for user in snap.panel_users {
            let mut clean_user = user;
            clean_user.username = clean_user.username.trim().to_string();
            if !Storage::is_restored_panel_user_valid(&clean_user, admin_username) {
                continue;
            }
            if let Some(existing) = self.get_panel_user_by_username(&clean_user.username)? {
                if existing.id != clean_user.id {
                    continue;
                }
            }
            clean_user.allowed_tags = if clean_user.role == "admin" {
                Vec::new()
            } else {
                Storage::normalize_restored_tags(clean_user.allowed_tags)
            };
            self.upsert_panel_user(&clean_user)?;
            report.panel_users += 1;
        }

        let mut migrated_task_ids: std::collections::HashSet<String> =
            std::collections::HashSet::with_capacity(snap.tasks.len());
        for task in &snap.tasks {
            if task.id.trim().is_empty() {
                continue;
            }
            if bot_id_remap.is_empty() {
                self.upsert_task_for_migration(task)?;
            } else {
                let mut remapped = task.clone();
                Storage::remap_task_config_bot_id(&mut remapped, &bot_id_remap);
                self.upsert_task_for_migration(&remapped)?;
            }
            migrated_task_ids.insert(truncate_chars(&task.id, 191));
            report.tasks += 1;
        }

        // 每 1,000 条为一个事务并复用预编译语句导入任务明细；过滤 SQLite 遗留孤儿明细，避免触发 MySQL 外键报错中断整次迁移
        let valid_task_items: Vec<&TaskItemRecord> = snap
            .task_items
            .iter()
            .filter(|it| migrated_task_ids.contains(&truncate_chars(&it.task_id, 191)))
            .collect();
        if !valid_task_items.is_empty() {
            let mut conn = self.conn()?;
            for chunk in valid_task_items.chunks(1000) {
                let mut tx = conn.start_transaction(TxOpts::default())?;
                let stmt = tx.prep(
                    "INSERT INTO task_items(task_id, item_key, seq, account_label, target_label, state, note, updated_at)
                     VALUES(?,?,?,?,?,?,?,?)
                     ON DUPLICATE KEY UPDATE
                        seq=?,
                        account_label=IF(? != '', ?, account_label),
                        target_label=IF(? != '', ?, target_label),
                        state=?,
                        note=?,
                        updated_at=?",
                )?;
                for item in chunk {
                    let safe_task_id = truncate_chars(&item.task_id, 191);
                    let safe_acc = truncate_chars(&item.account_label, 255);
                    let safe_tgt = truncate_chars(&item.target_label, 255);
                    let safe_state = truncate_chars(&item.state, 64);
                    let safe_updated = truncate_chars(&item.updated_at, 32);
                    let params: Vec<Value> = vec![
                        safe_task_id.into(),
                        truncate_chars(&item.item_key, 191).into(),
                        item.seq.into(),
                        safe_acc.clone().into(),
                        safe_tgt.clone().into(),
                        safe_state.clone().into(),
                        item.note.clone().into(),
                        safe_updated.clone().into(),
                        item.seq.into(),
                        safe_acc.clone().into(),
                        safe_acc.into(),
                        safe_tgt.clone().into(),
                        safe_tgt.into(),
                        safe_state.into(),
                        item.note.clone().into(),
                        safe_updated.into(),
                    ];
                    tx.exec_drop(&stmt, params)?;
                    report.task_items += 1;
                }
                tx.commit()?;
            }
        }

        // 每 1,000 条为一个事务并复用预编译语句，大幅提升大账本 SQLite -> MySQL 迁移速度
        if !snap.dedup_entries.is_empty() {
            report.dedup_entries += self.dedup_import_batch(&snap.dedup_entries)?;
        }

        if !snap.logs.is_empty() {
            let mut conn = self.conn()?;
            for chunk in snap.logs.chunks(1000) {
                let mut tx = conn.start_transaction(TxOpts::default())?;
                let stmt = tx.prep(
                    "INSERT IGNORE INTO task_logs(id, time, phone, op, state, note, operator)
                     VALUES(?, ?, ?, ?, ?, ?, ?)",
                )?;
                for entry in chunk {
                    let safe_phone = truncate_chars(&entry.phone, 64);
                    let safe_op = truncate_chars(&entry.op, 255);
                    let safe_state = truncate_chars(&entry.state, 64);
                    let safe_operator = truncate_chars(&entry.operator, 128);
                    tx.exec_drop(
                        &stmt,
                        (
                            truncate_chars(&entry.id, 64),
                            truncate_chars(&entry.time, 32),
                            &safe_phone,
                            &safe_op,
                            &safe_state,
                            &entry.note,
                            &safe_operator,
                        ),
                    )?;
                    if tx.affected_rows() > 0 {
                        report.logs += 1;
                    }
                }
                tx.commit()?;
            }
        }

        let clean_leads = Storage::sanitize_restored_leads(snap.lead_pool);
        if !clean_leads.is_empty() {
            report.lead_pool += self.upsert_leads(&clean_leads).unwrap_or(0);
        }
        for dn in snap
            .dialog_notes
            .into_iter()
            .filter_map(Storage::sanitize_restored_dialog_note)
        {
            if self.upsert_dialog_note(&dn).is_ok() {
                report.dialog_notes += 1;
            }
        }
        let valid_proxies = Storage::filter_valid_restored_proxies(snap.proxy_pool);
        if !valid_proxies.is_empty() {
            report.proxy_pool += self.upsert_proxy_pool_entries(&valid_proxies).unwrap_or(0);
        }
        for kb in snap
            .knowledge_base
            .into_iter()
            .filter_map(Storage::sanitize_restored_kb_entry)
        {
            if self.upsert_kb_entry(&kb).is_ok() {
                report.knowledge_base += 1;
            }
        }
        for mut clean_key in snap.api_keys {
            clean_key.key_hash = clean_key.key_hash.trim().to_string();
            if clean_key.id.trim().is_empty() || !Storage::is_restored_api_key_valid(&clean_key) {
                continue;
            }
            // 防 key_hash 唯一键冲突：显式传播数据库错误，禁止 fail-open 覆写异 ID 既有密钥角色
            if let Some(existing) = self.get_api_key_by_hash(&clean_key.key_hash)? {
                if existing.id != clean_key.id {
                    continue;
                }
            }
            clean_key.allowed_tags = if clean_key.role == "admin" {
                Vec::new()
            } else {
                Storage::normalize_restored_tags(clean_key.allowed_tags)
            };
            if self.upsert_api_key(&clean_key).is_ok() {
                report.api_keys += 1;
            }
        }
        if !snap.relay_presets.is_empty() {
            let _guard = Storage::relay_presets_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::RelayPreset> = self
                .get_meta_value("relay_presets_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut added_presets = 0usize;
            for mut p in snap
                .relay_presets
                .into_iter()
                .filter_map(Storage::sanitize_restored_relay_preset)
            {
                Storage::remap_relay_preset_bot_id(&mut p, &bot_id_remap);
                if let Some(pos) = merged.iter().position(|x| x.id == p.id) {
                    merged[pos] = p;
                } else {
                    merged.push(p);
                }
                added_presets += 1;
            }
            if merged.len() > 100 {
                merged.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
                merged.truncate(100);
            }
            if added_presets > 0 {
                let raw = serde_json::to_string(&merged)
                    .map_err(|e| AppError::internal(format!("序列化搬运预设失败: {e}")))?;
                self.set_meta_value("relay_presets_json", &raw)?;
                report.relay_presets += added_presets;
            }
        }
        if !snap.bot_subscribers.is_empty() {
            let _guard = Storage::bot_subscribers_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::BotSubscriberRecord> = self
                .get_meta_value("bot_subscribers_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut incoming_subs = snap.bot_subscribers;
            if !bot_id_remap.is_empty() {
                for sub in &mut incoming_subs {
                    if let Some(canonical) = bot_id_remap.get(sub.bot_id.trim()) {
                        sub.bot_id = canonical.clone();
                    }
                }
            }
            let added_subs = Storage::merge_bot_subscribers_into_list(&mut merged, incoming_subs);
            if added_subs > 0 {
                let raw = serde_json::to_string(&merged)
                    .map_err(|e| AppError::internal(format!("序列化 Bot 订阅者失败: {e}")))?;
                self.set_meta_value("bot_subscribers_json", &raw)?;
                report.bot_subscribers += added_subs;
            }
        }
        if !snap.group_annotations.is_empty() {
            let _guard = Storage::group_annotations_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::GroupAnnotation> = self
                .get_meta_value("group_annotations_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut added_anns = 0usize;
            for ann in snap
                .group_annotations
                .into_iter()
                .filter_map(Storage::sanitize_restored_group_annotation)
            {
                if let Some(pos) = merged.iter().position(|x| x.group_id == ann.group_id) {
                    merged[pos] = ann;
                } else {
                    merged.push(ann);
                }
                added_anns += 1;
            }
            if merged.len() > 5000 {
                merged.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
                merged.truncate(5000);
            }
            if added_anns > 0 {
                let raw = serde_json::to_string(&merged)
                    .map_err(|e| AppError::internal(format!("序列化群组标注失败: {e}")))?;
                self.set_meta_value("group_annotations_json", &raw)?;
                report.group_annotations += added_anns;
            }
        }
        if !snap.account_roles.is_empty() {
            let _guard = Storage::account_roles_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::AccountRoleProfile> = self
                .get_meta_value("account_roles_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut added_roles = 0usize;
            for mut role in snap.account_roles {
                if role.id.trim().is_empty() || role.name.trim().is_empty() {
                    continue;
                }
                Storage::remap_account_role_bot_id(&mut role, &bot_id_remap);
                if let Some(pos) = merged.iter().position(|x| x.id == role.id) {
                    merged[pos] = role;
                    added_roles += 1;
                } else if merged.len() < Storage::MAX_ACCOUNT_ROLES {
                    merged.push(role);
                    added_roles += 1;
                }
            }
            if added_roles > 0 {
                let raw = serde_json::to_string(&merged)
                    .map_err(|e| AppError::internal(format!("序列化账号角色配置失败: {e}")))?;
                self.set_meta_value("account_roles_json", &raw)?;
                report.account_roles += added_roles;
            }
        }
        if !snap.role_digest_seen.is_empty() {
            let _guard = Storage::role_digest_seen_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: HashMap<String, Vec<(String, i64)>> = self
                .get_meta_value("role_digest_seen_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for (rid, entries) in snap.role_digest_seen {
                let bucket = merged.entry(rid).or_default();
                for (fp, ts) in entries {
                    if let Some(pos) = bucket.iter().position(|(k, _)| k == &fp) {
                        bucket[pos].1 = bucket[pos].1.max(ts);
                    } else if bucket.len() < 240 {
                        bucket.push((fp, ts));
                    }
                }
            }
            if let Ok(raw) = serde_json::to_string(&merged) {
                let _ = self.set_meta_value("role_digest_seen_json", &raw);
            }
        }
        if !snap.role_engage_memory.is_empty() {
            let _guard = Storage::role_engage_memory_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cutoff = chrono::Utc::now().timestamp() - Storage::ROLE_ENGAGE_MEMORY_TTL_SECS;
            let mut merged: HashMap<String, Vec<(String, i64, String)>> = self
                .get_meta_value("role_engage_memory_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for (rid, entries) in snap.role_engage_memory {
                let bucket = merged.entry(rid).or_default();
                for (k, ts, preview) in entries {
                    if ts < cutoff || k.trim().is_empty() {
                        continue;
                    }
                    if let Some(pos) = bucket.iter().position(|(ek, _, _)| ek == &k) {
                        if ts > bucket[pos].1 {
                            bucket[pos].1 = ts;
                            if !preview.trim().is_empty() {
                                bucket[pos].2 = preview.trim().chars().take(120).collect();
                            }
                        }
                    } else if bucket.len() < 600 {
                        bucket.push((k, ts, preview.trim().chars().take(120).collect()));
                    }
                }
            }
            if let Ok(raw) = serde_json::to_string(&merged) {
                let _ = self.set_meta_value("role_engage_memory_json", &raw);
            }
        }
        if !snap.engage_write_block.is_empty() {
            let _guard = Storage::role_engage_memory_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cutoff = chrono::Utc::now().timestamp() - Storage::ENGAGE_WRITE_BLOCK_TTL_SECS;
            let mut merged: HashMap<String, (i64, String)> = self
                .get_meta_value("engage_write_block_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            merged.retain(|_, (ts, _)| *ts >= cutoff);
            for (k, (ts, reason)) in snap.engage_write_block {
                if ts < cutoff {
                    continue;
                }
                let clean: String = reason.trim().chars().take(160).collect();
                if let Some(existing) = merged.get_mut(&k) {
                    if ts > existing.0 {
                        existing.0 = ts;
                        existing.1 = clean;
                    }
                } else if merged.len() < 3000 {
                    merged.insert(k, (ts, clean));
                }
            }
            if let Ok(raw) = serde_json::to_string(&merged) {
                let _ = self.set_meta_value("engage_write_block_json", &raw);
            }
        }
        if !snap.scheduled_job_fail_streaks.is_empty() {
            let mut merged: HashMap<String, u32> = self
                .get_meta_value(crate::scheduler::SCHEDULED_JOB_FAIL_STREAKS_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for (jid, streak) in snap.scheduled_job_fail_streaks {
                if streak == 0 {
                    continue;
                }
                let entry = merged.entry(jid).or_insert(0);
                if streak > *entry {
                    *entry = streak;
                }
            }
            if let Ok(raw) = serde_json::to_string(&merged) {
                let _ = self.set_meta_value(
                    crate::scheduler::SCHEDULED_JOB_FAIL_STREAKS_META_KEY,
                    &raw,
                );
            }
        }
        if !snap.role_source_health.is_empty() {
            let _guard = Storage::role_source_health_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: HashMap<String, Vec<crate::models::RoleSourceHealthRecord>> = self
                .get_meta_value("role_source_health_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for (rid, recs) in snap.role_source_health {
                if rid.trim().is_empty() || recs.is_empty() {
                    continue;
                }
                let bucket = merged.entry(rid).or_default();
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
                        }
                    } else {
                        bucket.push(rec);
                    }
                }
            }
            if let Ok(raw) = serde_json::to_string(&merged) {
                let _ = self.set_meta_value("role_source_health_json", &raw);
            }
        }
        if let Some(patrol) = snap.proxy_patrol_last_summary.filter(|v| v.is_object()) {
            let cur_ts = self
                .get_meta_value(crate::api::system::proxies::PROXY_PATROL_LAST_SUMMARY_META_KEY)?
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v.get("checked_at").and_then(|x| x.as_str()).map(String::from))
                .unwrap_or_default();
            let new_ts = patrol
                .get("checked_at")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if cur_ts.is_empty() || new_ts >= cur_ts.as_str() {
                if let Ok(raw) = serde_json::to_string(&patrol) {
                    let _ = self.set_meta_value(
                        crate::api::system::proxies::PROXY_PATROL_LAST_SUMMARY_META_KEY,
                        &raw,
                    );
                }
            }
        }
        if !snap.role_invite_ledger.is_empty() {
            let _guard = Storage::role_invite_ledger_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: HashMap<String, Vec<(String, i64)>> = self
                .get_meta_value("role_invite_ledger_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for (rid, entries) in snap.role_invite_ledger {
                let bucket = merged.entry(rid).or_default();
                for (k, ts) in entries {
                    if let Some(pos) = bucket.iter().position(|(ek, _)| ek == &k) {
                        bucket[pos].1 = bucket[pos].1.max(ts);
                    } else if bucket.len() < 3000 {
                        bucket.push((k, ts));
                    }
                }
            }
            if let Ok(raw) = serde_json::to_string(&merged) {
                let _ = self.set_meta_value("role_invite_ledger_json", &raw);
            }
        }
        if !snap.role_digest_drafts.is_empty() {
            let _guard = Storage::role_digest_drafts_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::RoleDigestDraft> = self
                .get_meta_value("role_digest_drafts_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut added_drafts = 0usize;
            for draft in snap.role_digest_drafts {
                if draft.id.trim().is_empty()
                    || draft.role_id.trim().is_empty()
                    || merged.iter().any(|d| d.id == draft.id)
                {
                    continue;
                }
                merged.push(draft);
                added_drafts += 1;
            }
            if added_drafts > 0 {
                merged.sort_by(|a, b| b.created_at.cmp(&a.created_at));
                if merged.len() > 60 {
                    merged.truncate(60);
                }
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ = self.set_meta_value("role_digest_drafts_json", &raw);
                    report.role_digest_drafts += added_drafts;
                }
            }
        }
        if !snap.bot_chat_messages.is_empty() {
            let _guard = Storage::bot_chat_messages_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::BotChatMessageRecord> = self
                .get_meta_value("bot_chat_messages_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut seen_ids: std::collections::HashSet<String> =
                merged.iter().map(|m| m.id.clone()).collect();
            let mut added_msgs = 0usize;
            for mut msg in snap.bot_chat_messages {
                if msg.id.trim().is_empty()
                    || msg.bot_id.trim().is_empty()
                    || msg.chat_id == 0
                    || seen_ids.contains(&msg.id)
                {
                    continue;
                }
                if let Some(canonical) = bot_id_remap.get(msg.bot_id.trim()) {
                    msg.bot_id = canonical.clone();
                }
                seen_ids.insert(msg.id.clone());
                merged.push(msg);
                added_msgs += 1;
            }
            if added_msgs > 0 {
                merged.sort_by(|a, b| a.created_at.cmp(&b.created_at));
                if merged.len() > 4000 {
                    let drop_n = merged.len() - 4000;
                    merged.drain(0..drop_n);
                }
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ = self.set_meta_value("bot_chat_messages_json", &raw);
                    report.bot_chat_messages += added_msgs;
                }
            }
        }
        if !snap.omni_inboxes.is_empty() {
            let _guard = Storage::omni_inboxes_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::OmniInbox> = self
                .get_meta_value(super::omni_store::OMNI_INBOXES_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut added = 0usize;
            for item in snap.omni_inboxes {
                if item.id.trim().is_empty() || merged.iter().any(|x| x.id == item.id) {
                    continue;
                }
                merged.push(item);
                added += 1;
            }
            if added > 0 {
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ = self.set_meta_value(super::omni_store::OMNI_INBOXES_META_KEY, &raw);
                    report.omni_inboxes += added;
                }
            }
        }
        if !snap.omni_contacts.is_empty() {
            let _guard = Storage::omni_crm_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::OmniContact> = self
                .get_meta_value(super::omni_store::OMNI_CONTACTS_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut seen: std::collections::HashSet<String> =
                merged.iter().map(|x| x.id.clone()).collect();
            let mut added = 0usize;
            for item in snap.omni_contacts {
                if item.id.trim().is_empty() || !seen.insert(item.id.clone()) {
                    continue;
                }
                merged.push(item);
                added += 1;
            }
            if added > 0 {
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ = self.set_meta_value(super::omni_store::OMNI_CONTACTS_META_KEY, &raw);
                }
            }
        }
        if !snap.omni_contact_inboxes.is_empty() {
            let _guard = Storage::omni_crm_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::OmniContactInbox> = self
                .get_meta_value(super::omni_store::OMNI_CONTACT_INBOXES_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut seen: std::collections::HashSet<(String, String)> = merged
                .iter()
                .map(|x| (x.inbox_id.clone(), x.source_id.clone()))
                .collect();
            let mut added = 0usize;
            for item in snap.omni_contact_inboxes {
                if item.id.trim().is_empty()
                    || !seen.insert((item.inbox_id.clone(), item.source_id.clone()))
                {
                    continue;
                }
                merged.push(item);
                added += 1;
            }
            if added > 0 {
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ = self
                        .set_meta_value(super::omni_store::OMNI_CONTACT_INBOXES_META_KEY, &raw);
                }
            }
        }
        if !snap.omni_conversations.is_empty() {
            let _guard = Storage::omni_crm_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::OmniConversation> = self
                .get_meta_value(super::omni_store::OMNI_CONVERSATIONS_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut seen: std::collections::HashSet<String> =
                merged.iter().map(|x| x.id.clone()).collect();
            let mut added = 0usize;
            for item in snap.omni_conversations {
                if item.id.trim().is_empty() || !seen.insert(item.id.clone()) {
                    continue;
                }
                merged.push(item);
                added += 1;
            }
            if added > 0 {
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ =
                        self.set_meta_value(super::omni_store::OMNI_CONVERSATIONS_META_KEY, &raw);
                    report.omni_conversations += added;
                }
            }
        }
        if !snap.omni_messages.is_empty() {
            let _guard = Storage::omni_messages_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::OmniMessage> = self
                .get_meta_value(super::omni_store::OMNI_MESSAGES_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut seen: std::collections::HashSet<String> =
                merged.iter().map(|x| x.id.clone()).collect();
            let mut added = 0usize;
            for item in snap.omni_messages {
                if item.id.trim().is_empty() || !seen.insert(item.id.clone()) {
                    continue;
                }
                merged.push(item);
                added += 1;
            }
            if added > 0 {
                merged.sort_by(|a, b| a.created_at.cmp(&b.created_at));
                if merged.len() > 12_000 {
                    let drop_n = merged.len() - 12_000;
                    merged.drain(0..drop_n);
                }
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ = self.set_meta_value(super::omni_store::OMNI_MESSAGES_META_KEY, &raw);
                    report.omni_messages += added;
                }
            }
        }
        if !snap.omni_macros.is_empty() {
            let _guard = Storage::omni_macros_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::OmniMacro> = self
                .get_meta_value(super::omni_store::OMNI_MACROS_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut seen: std::collections::HashSet<String> =
                merged.iter().map(|x| x.id.clone()).collect();
            let mut added = 0usize;
            for item in snap.omni_macros {
                if item.id.trim().is_empty() || !seen.insert(item.id.clone()) {
                    continue;
                }
                merged.push(item);
                added += 1;
            }
            if added > 0 {
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ = self.set_meta_value(super::omni_store::OMNI_MACROS_META_KEY, &raw);
                }
            }
        }
        if !snap.phone_resolve_results.is_empty() {
            let _guard = Storage::phone_resolve_results_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: HashMap<String, Vec<crate::models::PhoneResolveResultRecord>> = self
                .get_meta_value(super::omni_store::PHONE_RESOLVE_RESULTS_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut added = 0usize;
            for (tid, rows) in snap.phone_resolve_results {
                let clean_tid = tid.trim();
                if clean_tid.is_empty() || rows.is_empty() {
                    continue;
                }
                let entry = merged.entry(clean_tid.to_string()).or_default();
                for row in rows {
                    if row.phone.trim().is_empty() || entry.iter().any(|x| x.phone == row.phone) {
                        continue;
                    }
                    if entry.len() < 5_000 {
                        entry.push(row);
                        added += 1;
                    }
                }
            }
            if merged.len() > 30 {
                let mut keys: Vec<(String, String)> = merged
                    .iter()
                    .map(|(k, v)| {
                        let latest = v
                            .iter()
                            .map(|r| r.resolved_at.as_str())
                            .max()
                            .unwrap_or("")
                            .to_string();
                        (k.clone(), latest)
                    })
                    .collect();
                keys.sort_by(|a, b| b.1.cmp(&a.1));
                let keep: std::collections::HashSet<String> =
                    keys.into_iter().take(30).map(|(k, _)| k).collect();
                merged.retain(|k, _| keep.contains(k));
            }
            if added > 0 {
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ = self
                        .set_meta_value(super::omni_store::PHONE_RESOLVE_RESULTS_META_KEY, &raw);
                    report.phone_resolve_results += added;
                }
            }
        }
        if !snap.lead_timeline.is_empty() {
            let _guard = Storage::lead_timeline_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: HashMap<i64, Vec<crate::models::LeadTimelineEvent>> = self
                .get_meta_value("lead_timeline_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut added_events = 0usize;
            for (uid, events) in snap.lead_timeline {
                if uid == 0 {
                    continue;
                }
                let bucket = merged.entry(uid).or_default();
                for ev in events {
                    if ev.id.trim().is_empty() || bucket.iter().any(|x| x.id == ev.id) {
                        continue;
                    }
                    bucket.push(ev);
                    added_events += 1;
                }
                if bucket.len() > 40 {
                    bucket.sort_by(|a, b| a.created_at.cmp(&b.created_at));
                    let drop_n = bucket.len() - 40;
                    bucket.drain(0..drop_n);
                }
            }
            if added_events > 0 {
                if let Ok(raw) = serde_json::to_string(&merged) {
                    let _ = self.set_meta_value("lead_timeline_json", &raw);
                    report.lead_timeline_events += added_events;
                }
            }
        }
        if !snap.auto_reply_unmatched.is_empty() {
            let _guard = Storage::auto_reply_unmatched_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::AutoReplyUnmatchedEntry> = self
                .get_meta_value("auto_reply_unmatched_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for item in snap.auto_reply_unmatched {
                if item.norm_key.trim().is_empty() {
                    continue;
                }
                if let Some(existing) = merged.iter_mut().find(|x| x.norm_key == item.norm_key) {
                    existing.hit_count = existing.hit_count.max(item.hit_count);
                    if item.last_seen_at > existing.last_seen_at {
                        existing.last_seen_at = item.last_seen_at;
                        existing.sample_text = item.sample_text;
                    }
                } else if merged.len() < 100 {
                    merged.push(item);
                }
            }
            if let Ok(raw) = serde_json::to_string(&merged) {
                let _ = self.set_meta_value("auto_reply_unmatched_json", &raw);
            }
        }
        if !snap.relay_source_health.is_empty() {
            let _guard = Storage::relay_source_health_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: Vec<crate::models::RelaySourceHealthRecord> = self
                .get_meta_value("relay_source_health_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for item in snap.relay_source_health {
                if item.source_key.trim().is_empty() {
                    continue;
                }
                if let Some(existing) = merged.iter_mut().find(|x| x.source_key == item.source_key)
                {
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
                } else if merged.len() < 200 {
                    merged.push(item);
                }
            }
            if let Ok(raw) = serde_json::to_string(&merged) {
                let _ = self.set_meta_value("relay_source_health_json", &raw);
            }
        }
        if !snap.warmup_runs.is_empty() {
            let _guard = Storage::warmup_runs_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: HashMap<String, u32> = self
                .get_meta_value("account_warmup_runs_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for (k, &v) in &snap.warmup_runs {
                let clean_k = k.trim();
                if clean_k.is_empty() || v == 0 {
                    continue;
                }
                let e = merged.entry(clean_k.to_string()).or_insert(0);
                if v > *e {
                    *e = v;
                }
            }
            let raw = serde_json::to_string(&merged)
                .map_err(|e| AppError::internal(format!("序列化养号次数台账失败: {e}")))?;
            self.set_meta_value("account_warmup_runs_json", &raw)?;
        }
        if !snap.auto_reply_rule_stats.is_empty() {
            let _guard = Storage::auto_reply_rule_stats_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut merged: HashMap<String, crate::models::AutoReplyRuleHitStats> = self
                .get_meta_value("auto_reply_rule_stats_json")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for (k, v) in &snap.auto_reply_rule_stats {
                let clean_k = k.trim();
                if clean_k.is_empty() {
                    continue;
                }
                let e = merged.entry(clean_k.to_string()).or_default();
                e.hit_count = e.hit_count.max(v.hit_count);
                e.ai_hit_count = e.ai_hit_count.max(v.ai_hit_count);
                e.group_hit_count = e.group_hit_count.max(v.group_hit_count);
                if v.last_hit_at > e.last_hit_at {
                    e.last_hit_at = v.last_hit_at.clone();
                }
            }
            let raw = serde_json::to_string(&merged)
                .map_err(|e| AppError::internal(format!("序列化自动回复统计失败: {e}")))?;
            self.set_meta_value("auto_reply_rule_stats_json", &raw)?;
        }
        if !snap.pending_auto_deletes.is_empty() {
            let _guard = crate::scheduler::pending_auto_delete_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cur: Vec<crate::scheduler::PendingAutoDelete> = self
                .get_meta_value(crate::scheduler::PENDING_AUTO_DELETES_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let (merged, valid_count) =
                crate::scheduler::merge_pending_auto_deletes_list(cur, &snap.pending_auto_deletes);
            if valid_count > 0 {
                let raw = serde_json::to_string(&merged)
                    .map_err(|e| AppError::internal(format!("序列化待撤回队列失败: {e}")))?;
                self.set_meta_value(crate::scheduler::PENDING_AUTO_DELETES_META_KEY, &raw)?;
                report.pending_auto_deletes += valid_count;
            }
        }
        if !snap.pending_bot_auto_deletes.is_empty() {
            let _guard = crate::scheduler::pending_bot_auto_delete_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cur: Vec<crate::scheduler::PendingBotAutoDelete> = self
                .get_meta_value(crate::scheduler::PENDING_BOT_AUTO_DELETES_META_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut incoming_bot_del = snap.pending_bot_auto_deletes;
            if !bot_id_remap.is_empty() {
                for item in &mut incoming_bot_del {
                    if let Some(canonical) = bot_id_remap.get(item.bot_id.trim()) {
                        item.bot_id = canonical.clone();
                    }
                }
            }
            let (merged, valid_count) =
                crate::scheduler::merge_pending_bot_auto_deletes_list(cur, &incoming_bot_del);
            if valid_count > 0 {
                let raw = serde_json::to_string(&merged)
                    .map_err(|e| AppError::internal(format!("序列化 Bot 待撤回队列失败: {e}")))?;
                self.set_meta_value(crate::scheduler::PENDING_BOT_AUTO_DELETES_META_KEY, &raw)?;
                report.pending_bot_auto_deletes += valid_count;
            }
        }

        if !snap.daily_quotas.is_empty() {
            let mut conn = self.conn()?;
            for chunk in snap.daily_quotas.chunks(1000) {
                let mut tx = conn.start_transaction(TxOpts::default())?;
                let stmt = tx.prep(
                    "INSERT INTO account_daily_quotas(account_id, day, direct_sent, broadcast_sent, group_joins, group_invites, updated_at)
                     VALUES(?, ?, ?, ?, ?, ?, ?)
                     ON DUPLICATE KEY UPDATE
                        direct_sent = GREATEST(direct_sent, ?),
                        broadcast_sent = GREATEST(broadcast_sent, ?),
                        group_joins = GREATEST(group_joins, ?),
                        group_invites = GREATEST(group_invites, ?),
                        updated_at = ?",
                )?;
                for q in chunk {
                    let clean_aid = q.account_id.trim();
                    let clean_day = q.day.trim();
                    if clean_aid.is_empty()
                        || chrono::NaiveDate::parse_from_str(clean_day, "%Y-%m-%d").is_err()
                    {
                        continue;
                    }
                    let safe_aid = truncate_chars(clean_aid, 191);
                    let safe_day = truncate_chars(clean_day, 16);
                    let safe_updated = truncate_chars(&q.updated_at, 32);
                    tx.exec_drop(
                        &stmt,
                        (
                            &safe_aid,
                            &safe_day,
                            q.direct_sent as i64,
                            q.broadcast_sent as i64,
                            q.group_joins as i64,
                            q.group_invites as i64,
                            &safe_updated,
                            q.direct_sent as i64,
                            q.broadcast_sent as i64,
                            q.group_joins as i64,
                            q.group_invites as i64,
                            &safe_updated,
                        ),
                    )?;
                    report.daily_quotas += 1;
                }
                tx.commit()?;
            }
        }

        // 迁移活跃自动回复冷却记录，避免切换到 MySQL 后立即重复回复近期刚触发过的客户
        if !snap.auto_reply_cooldowns.is_empty() {
            let mut conn = self.conn()?;
            for chunk in snap.auto_reply_cooldowns.chunks(1000) {
                let mut tx = conn.start_transaction(TxOpts::default())?;
                let stmt = tx.prep(
                    "INSERT INTO auto_reply_cooldowns(account_id, user_id, rule_id, last_replied_at_ts)
                     VALUES(?, ?, ?, ?)
                     ON DUPLICATE KEY UPDATE last_replied_at_ts = GREATEST(last_replied_at_ts, ?)",
                )?;
                for (aid, uid, rid, ts) in chunk {
                    let clean_aid = aid.trim();
                    let clean_rid = rid.trim();
                    if !Storage::is_valid_auto_reply_cooldown_entry(clean_aid, *uid, clean_rid, *ts)
                    {
                        continue;
                    }
                    let safe_aid = truncate_chars(clean_aid, 191);
                    let safe_rid = truncate_chars(clean_rid, 191);
                    tx.exec_drop(&stmt, (&safe_aid, *uid, &safe_rid, *ts, *ts))?;
                    report.auto_reply_cooldowns += 1;
                }
                tx.commit()?;
            }
        }

        Ok(report)
    }

    // ---------- AI Knowledge Base (FAQ) ----------

    pub fn list_kb_entries(&self) -> AppResult<Vec<KnowledgeBaseEntry>> {
        let mut conn = self.conn()?;
        let rows: Vec<KnowledgeBaseEntry> = conn.query_map(
            "SELECT id, title, category, keywords_json, content, always_include, enabled, priority, created_at, updated_at
             FROM knowledge_base ORDER BY priority ASC, updated_at DESC",
            map_kb_row,
        )?;
        Ok(rows)
    }

    pub fn upsert_kb_entry(&self, entry: &KnowledgeBaseEntry) -> AppResult<()> {
        let kw_json = serde_json::to_string(&entry.keywords).unwrap_or_else(|_| "[]".into());
        let always_inc = if entry.always_include { 1i64 } else { 0i64 };
        let enabled = if entry.enabled { 1i64 } else { 0i64 };
        let safe_id = truncate_chars(&entry.id, 191);
        let safe_title = truncate_chars(&entry.title, 255);
        let safe_cat = truncate_chars(&entry.category, 64);
        let safe_created = truncate_chars(&entry.created_at, 32);
        let safe_updated = truncate_chars(&entry.updated_at, 32);
        let params: Vec<Value> = vec![
            safe_id.into(),
            safe_title.clone().into(),
            safe_cat.clone().into(),
            kw_json.clone().into(),
            entry.content.clone().into(),
            always_inc.into(),
            enabled.into(),
            (entry.priority as i64).into(),
            safe_created.into(),
            safe_updated.clone().into(),
            safe_title.into(),
            safe_cat.into(),
            kw_json.into(),
            entry.content.clone().into(),
            always_inc.into(),
            enabled.into(),
            (entry.priority as i64).into(),
            safe_updated.into(),
        ];
        let mut conn = self.conn()?;
        conn.exec_drop(
            "INSERT INTO knowledge_base(
                id, title, category, keywords_json, content, always_include, enabled, priority, created_at, updated_at
             ) VALUES(?,?,?,?,?,?,?,?,?,?)
             ON DUPLICATE KEY UPDATE
                title=?, category=?, keywords_json=?, content=?, always_include=?, enabled=?, priority=?, updated_at=?",
            params,
        )?;
        Ok(())
    }

    pub fn delete_kb_entry(&self, id: &str) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop("DELETE FROM knowledge_base WHERE id = ?", (id,))?;
        Ok(conn.affected_rows() > 0)
    }

    // ---------- Open API Keys ----------

    pub fn list_api_keys(&self) -> AppResult<Vec<ApiKeyRecord>> {
        let mut conn = self.conn()?;
        let rows: Vec<ApiKeyRecord> = conn.query_map(
            "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
             FROM api_keys ORDER BY created_at DESC",
            map_api_key_row,
        )?;
        Ok(rows)
    }

    pub fn upsert_api_key(&self, rec: &ApiKeyRecord) -> AppResult<()> {
        let tags_json = serde_json::to_string(&rec.allowed_tags).unwrap_or_else(|_| "[]".into());
        let enabled = if rec.enabled { 1i64 } else { 0i64 };
        let safe_id = truncate_chars(&rec.id, 191);
        let safe_name = truncate_chars(&rec.name, 255);
        let safe_prefix = truncate_chars(&rec.key_prefix, 32);
        let safe_hash = truncate_chars(&rec.key_hash, 128);
        let safe_role = truncate_chars(&rec.role, 32);
        let safe_last_used = truncate_chars(&rec.last_used_at, 32);
        let safe_created = truncate_chars(&rec.created_at, 32);
        // 事务内按主键 id 判重执行 UPDATE 或 INSERT，防止命中 uk_api_keys_hash 时静默覆写异 ID 密钥权限
        let mut conn = self.conn()?;
        let mut tx = conn.start_transaction(TxOpts::default())?;
        let exists: Option<i64> = tx.exec_first(
            "SELECT 1 FROM api_keys WHERE id = ? FOR UPDATE",
            (&safe_id,),
        )?;
        if exists.is_some() {
            let params: Vec<Value> = vec![
                safe_name.into(),
                safe_role.into(),
                tags_json.into(),
                enabled.into(),
                safe_id.into(),
            ];
            tx.exec_drop(
                "UPDATE api_keys SET name=?, role=?, allowed_tags_json=?, enabled=? WHERE id=?",
                params,
            )?;
        } else {
            let params: Vec<Value> = vec![
                safe_id.into(),
                safe_name.into(),
                safe_prefix.into(),
                safe_hash.into(),
                safe_role.into(),
                tags_json.into(),
                enabled.into(),
                safe_last_used.into(),
                safe_created.into(),
            ];
            tx.exec_drop(
                "INSERT INTO api_keys(id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at)
                 VALUES(?,?,?,?,?,?,?,?,?)",
                params,
            )?;
        }
        tx.commit()?;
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
        let mut sets: Vec<&str> = Vec::new();
        let mut params: Vec<Value> = Vec::new();
        if let Some(n) = name {
            sets.push("name=?");
            params.push(truncate_chars(n, 255).into());
        }
        if let Some(r) = role {
            sets.push("role=?");
            params.push(truncate_chars(r, 32).into());
        }
        if let Some(tags) = allowed_tags {
            let tags_json = serde_json::to_string(tags).unwrap_or_else(|_| "[]".into());
            sets.push("allowed_tags_json=?");
            params.push(tags_json.into());
        }
        if let Some(en) = enabled {
            sets.push("enabled=?");
            params.push((if en { 1i64 } else { 0i64 }).into());
        }
        let safe_id = truncate_chars(id, 191);
        let mut conn = self.conn()?;
        if !sets.is_empty() {
            params.push(safe_id.clone().into());
            let sql = format!("UPDATE api_keys SET {} WHERE id = ?", sets.join(", "));
            conn.exec_drop(sql, params)?;
        }
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
             FROM api_keys WHERE id = ?",
            (&safe_id,),
        )?;
        Ok(row.map(map_api_key_row))
    }

    pub fn get_api_key(&self, id: &str) -> AppResult<Option<ApiKeyRecord>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
             FROM api_keys WHERE id = ?",
            (id,),
        )?;
        Ok(row.map(map_api_key_row))
    }

    pub fn get_api_key_by_hash(&self, key_hash: &str) -> AppResult<Option<ApiKeyRecord>> {
        let mut conn = self.conn()?;
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
             FROM api_keys WHERE key_hash = ?",
            (key_hash,),
        )?;
        Ok(row.map(map_api_key_row))
    }

    /// 原子轮换开放 API Key 的明文密钥哈希与前缀，并清零最近调用时间；保留原 ID、名称、角色与标签范围。
    pub fn rotate_api_key(
        &self,
        id: &str,
        key_prefix: &str,
        key_hash: &str,
    ) -> AppResult<Option<ApiKeyRecord>> {
        let mut conn = self.conn()?;
        let safe_prefix = truncate_chars(key_prefix, 32);
        conn.exec_drop(
            "UPDATE api_keys SET key_prefix = ?, key_hash = ?, last_used_at = '' WHERE id = ?",
            (&safe_prefix, key_hash, id),
        )?;
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
             FROM api_keys WHERE id = ?",
            (id,),
        )?;
        Ok(row.map(map_api_key_row))
    }

    pub fn touch_api_key_last_used(&self, id: &str) -> AppResult<()> {
        let mut conn = self.conn()?;
        conn.exec_drop(
            "UPDATE api_keys SET last_used_at = ? WHERE id = ?",
            (now_str(), id),
        )?;
        Ok(())
    }

    pub fn toggle_api_key(&self, id: &str, enabled: bool) -> AppResult<Option<ApiKeyRecord>> {
        let mut conn = self.conn()?;
        let en = if enabled { 1i64 } else { 0i64 };
        conn.exec_drop("UPDATE api_keys SET enabled = ? WHERE id = ?", (en, id))?;
        // 直接按主键点查：幂等切换到相同状态时 MySQL affected_rows()==0 仍可返回既有记录，真正不存在才返回 None
        let row: Option<Row> = conn.exec_first(
            "SELECT id, name, key_prefix, key_hash, role, allowed_tags_json, enabled, last_used_at, created_at
             FROM api_keys WHERE id = ?",
            (id,),
        )?;
        Ok(row.map(map_api_key_row))
    }

    pub fn delete_api_key(&self, id: &str) -> AppResult<bool> {
        let mut conn = self.conn()?;
        conn.exec_drop("DELETE FROM api_keys WHERE id = ?", (id,))?;
        Ok(conn.affected_rows() > 0)
    }
}

fn col_str(r: &mut Row, idx: usize) -> String {
    r.take_opt::<Option<String>, usize>(idx)
        .and_then(Result::ok)
        .flatten()
        .unwrap_or_default()
}

fn col_opt_str(r: &mut Row, idx: usize) -> Option<String> {
    r.take_opt::<Option<String>, usize>(idx)
        .and_then(Result::ok)
        .flatten()
}

fn col_i64(r: &mut Row, idx: usize) -> i64 {
    r.take_opt::<i64, usize>(idx)
        .and_then(Result::ok)
        .unwrap_or(0)
}

fn col_f64(r: &mut Row, idx: usize) -> f64 {
    r.take_opt::<f64, usize>(idx)
        .and_then(Result::ok)
        .unwrap_or(0.0)
}

fn col_bool(r: &mut Row, idx: usize) -> bool {
    col_i64(r, idx) != 0
}

fn map_account_row(mut r: Row) -> AccountRecord {
    let conn_json = col_str(&mut r, 13);
    let connection: AccountConnection = serde_json::from_str(&conn_json).unwrap_or_default();
    let tags_json = col_str(&mut r, 18);
    let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
    let restriction_until = col_str(&mut r, 19);
    AccountRecord {
        id: col_str(&mut r, 0),
        session_path: col_str(&mut r, 1),
        json_path: col_str(&mut r, 2),
        phone: col_str(&mut r, 3),
        fingerprint: col_str(&mut r, 4),
        name: col_str(&mut r, 5),
        username: col_str(&mut r, 6),
        status: col_str(&mut r, 7),
        about: col_opt_str(&mut r, 8),
        restriction_status: col_str(&mut r, 9),
        restriction_checked_at: col_str(&mut r, 10),
        restriction_note: col_str(&mut r, 11),
        restriction_raw: col_str(&mut r, 12),
        restriction_until,
        connection,
        remark: col_str(&mut r, 14),
        tags,
        is_master: col_bool(&mut r, 15),
        created_at: col_str(&mut r, 16),
        updated_at: col_str(&mut r, 17),
    }
}

fn map_panel_user_row(mut r: Row) -> PanelUser {
    let tags_json = col_str(&mut r, 9);
    PanelUser {
        id: col_str(&mut r, 0),
        username: col_str(&mut r, 1),
        password_hash: col_str(&mut r, 2),
        role: col_str(&mut r, 3),
        enabled: col_bool(&mut r, 4),
        remark: col_str(&mut r, 5),
        token_version: col_i64(&mut r, 8).max(1),
        allowed_tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        created_at: col_str(&mut r, 6),
        updated_at: col_str(&mut r, 7),
    }
}

fn map_auto_reply_rule_row(mut r: Row) -> AutoReplyRule {
    let kw_json = col_str(&mut r, 5);
    let ex_json = col_str(&mut r, 6);
    AutoReplyRule {
        id: col_str(&mut r, 0),
        name: col_str(&mut r, 1),
        enabled: col_bool(&mut r, 2),
        priority: col_i64(&mut r, 3) as i32,
        match_mode: col_str(&mut r, 4),
        keywords: serde_json::from_str(&kw_json).unwrap_or_default(),
        exclude_keywords: serde_json::from_str(&ex_json).unwrap_or_default(),
        reply_text: col_str(&mut r, 7),
        parse_mode: {
            let pm = col_str(&mut r, 13);
            if pm.trim().is_empty() {
                "plain".to_string()
            } else {
                pm
            }
        },
        image_path: col_opt_str(&mut r, 8),
        file_path: col_opt_str(&mut r, 16),
        no_webpage: col_bool(&mut r, 17),
        notify_on_hit: col_bool(&mut r, 9),
        cooldown_minutes: col_i64(&mut r, 10).max(0) as u64,
        ai_enabled: col_bool(&mut r, 14),
        ai_prompt: col_str(&mut r, 15),
        auto_lead_tag: col_str(&mut r, 18),
        auto_lead_status: col_str(&mut r, 19),
        auto_assign_to: col_str(&mut r, 20),
        scene: {
            let sc = col_str(&mut r, 21);
            match sc.trim() {
                "dm" => "dm".to_string(),
                "group" => "group".to_string(),
                _ => "all".to_string(),
            }
        },
        account_tags: {
            let raw = col_str(&mut r, 22);
            serde_json::from_str(&raw).unwrap_or_default()
        },
        kb_categories: {
            let raw = col_str(&mut r, 23);
            serde_json::from_str(&raw).unwrap_or_default()
        },
        created_at: col_str(&mut r, 11),
        updated_at: col_str(&mut r, 12),
    }
}

fn map_kb_row(mut r: Row) -> KnowledgeBaseEntry {
    let kw_json = col_str(&mut r, 3);
    KnowledgeBaseEntry {
        id: col_str(&mut r, 0),
        title: col_str(&mut r, 1),
        category: col_str(&mut r, 2),
        keywords: serde_json::from_str(&kw_json).unwrap_or_default(),
        content: col_str(&mut r, 4),
        always_include: col_bool(&mut r, 5),
        enabled: col_bool(&mut r, 6),
        priority: col_i64(&mut r, 7) as i32,
        created_at: col_str(&mut r, 8),
        updated_at: col_str(&mut r, 9),
    }
}

fn map_api_key_row(mut r: Row) -> ApiKeyRecord {
    let tags_json = col_str(&mut r, 5);
    ApiKeyRecord {
        id: col_str(&mut r, 0),
        name: col_str(&mut r, 1),
        key_prefix: col_str(&mut r, 2),
        key_hash: col_str(&mut r, 3),
        role: col_str(&mut r, 4),
        allowed_tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        enabled: col_bool(&mut r, 6),
        last_used_at: col_str(&mut r, 7),
        created_at: col_str(&mut r, 8),
    }
}

fn map_proxy_pool_row(mut r: Row) -> ProxyPoolEntry {
    let pt_str = col_str(&mut r, 2);
    ProxyPoolEntry {
        id: col_str(&mut r, 0),
        name: col_str(&mut r, 1),
        proxy_type: if pt_str.eq_ignore_ascii_case("http") {
            ProxyType::Http
        } else {
            ProxyType::Socks5
        },
        addr: col_str(&mut r, 3),
        port: col_i64(&mut r, 4).clamp(1, 65535) as u16,
        username: col_str(&mut r, 5),
        password: col_str(&mut r, 6),
        status: col_str(&mut r, 7),
        latency_ms: col_i64(&mut r, 8).max(0) as u64,
        last_checked_at: col_str(&mut r, 9),
        last_error: col_str(&mut r, 10),
        note: col_str(&mut r, 11),
        created_at: col_str(&mut r, 12),
        updated_at: col_str(&mut r, 13),
    }
}

fn map_lead_pool_row(mut r: Row) -> LeadPoolEntry {
    let status = col_str(&mut r, 9);
    let follow_up_count = col_i64(&mut r, 13).max(0) as u32;
    let last_contacted_at = col_str(&mut r, 14);
    let last_variant = col_str(&mut r, 15);
    LeadPoolEntry {
        user_id: col_i64(&mut r, 0),
        username: col_str(&mut r, 1),
        name: col_str(&mut r, 2),
        phone: col_str(&mut r, 3),
        source_group: col_str(&mut r, 4),
        source: col_str(&mut r, 5),
        last_seen_label: col_str(&mut r, 6),
        is_premium: col_bool(&mut r, 7),
        tag: col_str(&mut r, 8),
        status: if status.trim().is_empty() {
            "new".to_string()
        } else {
            status
        },
        note: col_str(&mut r, 10),
        follow_up_count,
        last_contacted_at,
        last_variant,
        created_at: col_str(&mut r, 11),
        updated_at: col_str(&mut r, 12),
    }
}

fn map_scheduled_job_row(mut r: Row) -> ScheduledJob {
    let enabled = col_bool(&mut r, 6);
    let pj = col_str(&mut r, 7);
    ScheduledJob {
        id: col_str(&mut r, 0),
        name: col_str(&mut r, 1),
        job_type: col_str(&mut r, 2),
        schedule_kind: col_str(&mut r, 3),
        run_at: col_str(&mut r, 4),
        daily_time: col_str(&mut r, 5),
        enabled,
        payload: serde_json::from_str(&pj).unwrap_or_else(|_| serde_json::json!({})),
        last_run_at: col_str(&mut r, 8),
        last_status: col_str(&mut r, 9),
        created_at: col_str(&mut r, 10),
        updated_at: col_str(&mut r, 11),
    }
}

fn map_task_row(mut r: Row) -> TaskRecord {
    let kind_str = col_str(&mut r, 2);
    let kind = TaskKind::from_str(&kind_str).unwrap_or(TaskKind::Broadcast);
    let cfg_str = col_str(&mut r, 14);
    let stats_str = col_str(&mut r, 15);
    TaskRecord {
        id: col_str(&mut r, 0),
        name: col_str(&mut r, 1),
        kind,
        status: col_str(&mut r, 3),
        created_at: col_str(&mut r, 4),
        updated_at: col_str(&mut r, 5),
        hold_until: col_f64(&mut r, 6),
        summary: col_str(&mut r, 7),
        countdown: col_str(&mut r, 8),
        total: col_i64(&mut r, 9).max(0) as usize,
        processed: col_i64(&mut r, 10).max(0) as usize,
        succeeded: col_i64(&mut r, 11).max(0) as usize,
        failed: col_i64(&mut r, 12).max(0) as usize,
        skipped: col_i64(&mut r, 13).max(0) as usize,
        config: serde_json::from_str(&cfg_str).unwrap_or(serde_json::Value::Null),
        stats: serde_json::from_str(&stats_str).unwrap_or(serde_json::Value::Null),
    }
}

fn map_log_row(mut r: Row) -> LogEntry {
    LogEntry {
        id: col_str(&mut r, 0),
        time: col_str(&mut r, 1),
        phone: col_str(&mut r, 2),
        op: col_str(&mut r, 3),
        state: col_str(&mut r, 4),
        note: col_str(&mut r, 5),
        operator: col_str(&mut r, 6),
    }
}
