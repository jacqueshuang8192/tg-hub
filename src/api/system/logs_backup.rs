//! 操作日志检索与导出、磁盘缓存统计/清理，以及 SQLite/MySQL 跨库 ZIP 备份恢复接口。

use axum::Json;
use axum::extract::{Extension, Multipart, Path, Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::config::AppConfig;
use crate::error::{AppError, AppResult};
use crate::models::{ConnectionMode, LogEntry};
use crate::storage::{
    LogFilter, Storage, clean_cache_dirs_with_protected, compute_storage_usage, format_logs_as_csv,
};

/// 日志多维查询参数（支持手机号、状态、日期起止与关键字过滤）。
#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    pub limit: Option<usize>,
    pub phone: Option<String>,
    pub state: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub q: Option<String>,
}

fn to_log_filter(q: &LogsQuery) -> LogFilter {
    LogFilter {
        phone: q.phone.clone(),
        state: q.state.clone(),
        date_from: q.date_from.clone(),
        date_to: q.date_to.clone(),
        q: q.q.clone(),
    }
}

pub async fn list_logs(
    State(state): State<AppState>,
    Query(q): Query<LogsQuery>,
) -> AppResult<Json<Vec<LogEntry>>> {
    let limit = q.limit.unwrap_or(500).min(5000);
    let filter = to_log_filter(&q);
    let storage = state.storage.clone();
    let rows = tokio::task::spawn_blocking(move || storage.query_logs(&filter, limit))
        .await
        .map_err(|e| AppError::internal(format!("查询日志线程异常: {e}")))??;
    Ok(Json(rows))
}

pub async fn clear_logs(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    state.storage.clear_logs()?;
    state.tasks.append_audit_log(
        "-",
        "清空历史日志",
        "成功",
        "操作日志已手动清空",
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

/// 导出最多 50,000 条筛选后的操作日志为 JSON（数据库查询与大体积序列化下放阻塞线程池）。
pub async fn export_logs(
    State(state): State<AppState>,
    Query(q): Query<LogsQuery>,
) -> AppResult<impl IntoResponse> {
    let filter = to_log_filter(&q);
    let storage = state.storage.clone();
    let body = tokio::task::spawn_blocking(move || -> AppResult<String> {
        let logs = storage.query_logs(&filter, 50_000)?;
        Ok(serde_json::to_string_pretty(&logs).unwrap_or_else(|_| "[]".into()))
    })
    .await
    .map_err(|e| AppError::internal(format!("导出 JSON 日志线程异常: {e}")))??;
    Ok((
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"task-logs.json\"",
            ),
        ],
        body,
    ))
}

/// 导出最多 50,000 条筛选后的操作日志为防公式注入 CSV（下放阻塞线程池）。
pub async fn export_logs_csv(
    State(state): State<AppState>,
    Query(q): Query<LogsQuery>,
) -> AppResult<impl IntoResponse> {
    let filter = to_log_filter(&q);
    let storage = state.storage.clone();
    let csv = tokio::task::spawn_blocking(move || -> AppResult<String> {
        let logs = storage.query_logs(&filter, 50_000)?;
        Ok(format_logs_as_csv(&logs))
    })
    .await
    .map_err(|e| AppError::internal(format!("导出 CSV 日志线程异常: {e}")))??;
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"task-logs.csv\"",
            ),
        ],
        csv,
    ))
}


/// 统计媒体缓存、上传目录及数据库磁盘占用（目录遍历与库体积统计均在阻塞线程池完成）。
pub async fn get_storage_stats(
    State(state): State<AppState>,
) -> AppResult<Json<crate::models::StorageUsageStats>> {
    let storage = state.storage.clone();
    let media_dir = state.config.media_cache_dir();
    let uploads_dir = state.config.uploads_dir();
    let db_path = state.config.db_path();
    let dedup_path = state.config.dedup_db_path();
    let logs_path = state.config.logs_path();

    let stats = tokio::task::spawn_blocking(move || {
        let override_db = if storage.is_mysql() {
            Some(storage.mysql_db_bytes())
        } else {
            None
        };
        compute_storage_usage(
            &media_dir,
            &uploads_dir,
            &db_path,
            &dedup_path,
            &logs_path,
            override_db,
        )
    })
    .await
    .map_err(|e| AppError::internal(format!("磁盘占用统计线程异常: {e}")))?;
    Ok(Json(stats))
}

#[derive(Debug, Deserialize)]
pub struct CleanStorageReq {
    #[serde(default)]
    pub clear_all_media: bool,
    #[serde(default)]
    pub clear_uploads: bool,
}

/// 清理过期或全量缓存与未引用上传素材，并记录操作人审计日志。
pub async fn clean_storage(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CleanStorageReq>,
) -> AppResult<Json<serde_json::Value>> {
    let settings = state.storage.get_settings()?;
    let storage_for_clean = state.storage.clone();
    let media_dir = state.config.media_cache_dir();
    let uploads_dir = state.config.uploads_dir();
    let db_path = state.config.db_path();
    let dedup_path = state.config.dedup_db_path();
    let logs_path = state.config.logs_path();
    let max_mb = settings.media_cache_max_mb;
    let max_days = settings.media_cache_max_days;
    let clear_all = req.clear_all_media;
    let stale_days = if req.clear_uploads { Some(0) } else { Some(30) };

    // 在阻塞线程池中收集在用素材白名单、执行磁盘清理并重算占用统计，避免阻塞 Tokio 异步工作线程
    let (removed, freed, stats) = tokio::task::spawn_blocking(move || {
        let protected = storage_for_clean.collect_referenced_upload_paths();
        let (removed, freed) = clean_cache_dirs_with_protected(
            &media_dir,
            &uploads_dir,
            max_mb,
            max_days,
            clear_all,
            stale_days,
            Some(&protected),
        );
        let override_db = if storage_for_clean.is_mysql() {
            Some(storage_for_clean.mysql_db_bytes())
        } else {
            None
        };
        let stats = compute_storage_usage(
            &media_dir,
            &uploads_dir,
            &db_path,
            &dedup_path,
            &logs_path,
            override_db,
        );
        (removed, freed, stats)
    })
    .await
    .map_err(|e| AppError::internal(format!("磁盘缓存清理线程异常: {e}")))?;

    state.tasks.append_audit_log(
        "-",
        "清理磁盘缓存",
        "成功",
        &format!(
            "清理 {removed} 个文件，释放 {freed} 字节（全清媒体={}）",
            clear_all
        ),
        &principal.username,
    );

    Ok(Json(json!({
        "removed_files": removed,
        "freed_bytes": freed,
        "stats": stats,
    })))
}

/// 下载整库备份 ZIP（SQLite 原子热备 / MySQL 全量 JSON 快照）并记录操作人审计日志。
pub async fn download_backup_zip(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<impl IntoResponse> {
    let storage = state.storage.clone();
    let cfg = state.config.clone();
    let is_mysql = storage.is_mysql();
    let bytes = tokio::task::spawn_blocking(move || storage.build_backup_zip_for_config(&cfg))
        .await
        .map_err(|e| AppError::internal(format!("后台打包备份任务异常: {e}")))??;
    let prefix = if is_mysql {
        "tg-panel-mysql-backup"
    } else {
        "tg-panel-backup"
    };
    let fname = format!(
        "{prefix}-{}.zip",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    );
    state.tasks.append_audit_log(
        "-",
        "下载整库备份",
        "成功",
        &format!("{fname}（{} 字节）", bytes.len()),
        &principal.username,
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{fname}\""),
            ),
        ],
        bytes,
    ))
}

// ---------- MySQL Connectivity Test & SQLite Migration ----------


/// 上传本系统导出的备份 ZIP（自动识别 SQLite 备份或 MySQL JSON 快照）并恢复配置与防重账本。
pub async fn restore_backup_zip(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    mut multipart: Multipart,
) -> AppResult<Json<serde_json::Value>> {
    let mut zip_bytes: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传备份解析失败: {e}")))?
    {
        let data = field
            .bytes()
            .await
            .map_err(|e| AppError::bad_request(format!("读取备份文件失败: {e}")))?;
        if !data.is_empty() {
            zip_bytes = Some(data.to_vec());
            break;
        }
    }
    let Some(bytes) = zip_bytes else {
        return Err(AppError::bad_request("请选择要恢复的备份 ZIP 文件"));
    };

    let storage = state.storage.clone();
    let uploads_dir = state.config.uploads_dir();
    let admin_username = state.config.admin_username.clone();
    let report = tokio::task::spawn_blocking(move || {
        storage.restore_from_backup_zip_safe(&bytes, Some(&uploads_dir), &admin_username)
    })
    .await
    .map_err(|e| AppError::internal(format!("后台恢复备份线程异常: {e}")))??;

    // 若备份中包含全局设置，可能变更了全局代理配置，立即逐出跟随全局代理的聊天连接池会话
    if report.settings > 0 {
        if let Ok(accounts) = state.storage.list_accounts() {
            for acc in accounts {
                if acc.connection.mode == ConnectionMode::Global {
                    state.history_pool.evict(&acc.id).await;
                }
            }
        }
    }

    let msg = format!(
        "恢复完成（{}）：全局设置 {} 项、模板 {} 条、目标组 {} 条、定时计划 {} 条、自动回复规则 {} 条、团队子账号 {} 个、防重记录 {} 条、每日配额 {} 条、线索池 {} 条、客服会话备注 {} 条、代理资产池 {} 条",
        if report.source_format == "json_snapshot" {
            "MySQL JSON 快照"
        } else {
            "SQLite 备份"
        },
        report.settings,
        report.templates,
        report.target_presets,
        report.scheduled_jobs,
        report.auto_reply_rules,
        report.panel_users,
        report.dedup_entries,
        report.daily_quotas,
        report.lead_pool,
        report.dialog_notes,
        report.proxy_pool
    );
    state.tasks.append_audit_log(
        "-",
        "上传恢复备份",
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

// ---------- 本地定时滚动备份管理（列表 / 立即生成 / 下载 / 恢复 / 删除） ----------

#[derive(Debug, Clone, Serialize)]
pub struct LocalBackupInfo {
    pub filename: String,
    pub size_bytes: u64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalBackupCreated {
    pub filename: String,
    pub size_bytes: u64,
    pub pruned_count: usize,
}

/// 严格校验本地备份文件名，仅允许 `[A-Za-z0-9._-]` 且以 `.zip` 结尾，杜绝目录穿越。
pub fn validate_backup_filename(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 120
        || !trimmed.ends_with(".zip")
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(AppError::bad_request("备份文件名不合法"));
    }
    Ok(trimmed.to_string())
}

/// 生成一份本地整库快照 ZIP 写入 `DATA_DIR/backups/`，并按 `keep_latest` 自动裁剪多余旧快照。
pub fn create_and_prune_local_backup(
    storage: &Storage,
    cfg: &AppConfig,
    prefix: &str,
    keep_latest: usize,
) -> AppResult<LocalBackupCreated> {
    let dir = cfg.backups_dir();
    std::fs::create_dir_all(&dir)?;
    let bytes = storage.build_backup_zip_for_config(cfg)?;
    let engine_tag = if storage.is_mysql() { "mysql" } else { "sqlite" };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let filename = format!("{prefix}-{engine_tag}-{stamp}.zip");
    let dest = dir.join(&filename);
    std::fs::write(&dest, &bytes)?;
    let size_bytes = bytes.len() as u64;

    // 滚动裁剪：仅保留最新的 keep_latest 份 .zip 快照
    let keep = keep_latest.clamp(1, 30);
    let mut entries: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .map(|e| e.eq_ignore_ascii_case("zip"))
                    .unwrap_or(false)
            {
                let mtime = ent
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                entries.push((mtime, p));
            }
        }
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut pruned_count = 0usize;
    for (_, old_path) in entries.into_iter().skip(keep) {
        if old_path != dest && std::fs::remove_file(&old_path).is_ok() {
            pruned_count += 1;
        }
    }

    Ok(LocalBackupCreated {
        filename,
        size_bytes,
        pruned_count,
    })
}

/// 列出服务器 `DATA_DIR/backups/` 下全部已保存的本地整库快照（按修改时间倒序）。
pub async fn list_local_backups(
    State(state): State<AppState>,
) -> AppResult<Json<Vec<LocalBackupInfo>>> {
    let dir = state.config.backups_dir();
    let list = tokio::task::spawn_blocking(move || -> AppResult<Vec<LocalBackupInfo>> {
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut rows: Vec<(std::time::SystemTime, LocalBackupInfo)> = Vec::new();
        for ent in std::fs::read_dir(&dir)?.flatten() {
            let p = ent.path();
            if !p.is_file() {
                continue;
            }
            let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if validate_backup_filename(fname).is_err() {
                continue;
            }
            let meta = match ent.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            let created_at = chrono::DateTime::<chrono::Local>::from(mtime)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            rows.push((
                mtime,
                LocalBackupInfo {
                    filename: fname.to_string(),
                    size_bytes: meta.len(),
                    created_at,
                },
            ));
        }
        rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.filename.cmp(&a.1.filename)));
        Ok(rows.into_iter().map(|(_, info)| info).collect())
    })
    .await
    .map_err(|e| AppError::internal(format!("列举本地备份线程异常: {e}")))??;
    Ok(Json(list))
}

/// 立即在服务端生成一份本地整库滚动备份快照并按保留上限清理旧文件。
pub async fn run_local_backup(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<LocalBackupCreated>> {
    let storage = state.storage.clone();
    let cfg = state.config.clone();
    let keep = state
        .storage
        .get_settings()
        .map(|s| s.auto_backup_keep)
        .unwrap_or(7)
        .clamp(1, 30);
    let created = tokio::task::spawn_blocking(move || {
        create_and_prune_local_backup(&storage, &cfg, "manual-backup", keep)
    })
    .await
    .map_err(|e| AppError::internal(format!("生成本地快照线程异常: {e}")))??;

    state.tasks.append_audit_log(
        "-",
        "生成本地快照备份",
        "成功",
        &format!(
            "{}（{} KB，清理 {} 份旧快照）",
            created.filename,
            (created.size_bytes / 1024).max(1),
            created.pruned_count
        ),
        &principal.username,
    );
    Ok(Json(created))
}

/// 下载服务端 `DATA_DIR/backups/` 中的指定快照 ZIP。
pub async fn download_local_backup(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<impl IntoResponse> {
    let safe_name = validate_backup_filename(&name)?;
    let full = state.config.backups_dir().join(&safe_name);
    if !full.is_file() {
        return Err(AppError::not_found("指定的本地备份快照不存在"));
    }
    let bytes = tokio::fs::read(&full).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{safe_name}\""),
            ),
        ],
        bytes,
    ))
}

/// 删除服务端 `DATA_DIR/backups/` 中的指定快照 ZIP。
pub async fn delete_local_backup(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(name): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let safe_name = validate_backup_filename(&name)?;
    let full = state.config.backups_dir().join(&safe_name);
    if !full.is_file() {
        return Err(AppError::not_found("指定的本地备份快照不存在"));
    }
    tokio::fs::remove_file(&full).await?;
    state.tasks.append_audit_log(
        "-",
        "删除本地快照备份",
        "成功",
        &safe_name,
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

/// 直接从服务端 `DATA_DIR/backups/` 中的指定快照 ZIP 执行一键恢复。
pub async fn restore_local_backup(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(name): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let safe_name = validate_backup_filename(&name)?;
    let full = state.config.backups_dir().join(&safe_name);
    if !full.is_file() {
        return Err(AppError::not_found("指定的本地备份快照不存在"));
    }
    let bytes = tokio::fs::read(&full).await?;
    let storage = state.storage.clone();
    let uploads_dir = state.config.uploads_dir();
    let admin_username = state.config.admin_username.clone();
    let report = tokio::task::spawn_blocking(move || {
        storage.restore_from_backup_zip_safe(&bytes, Some(&uploads_dir), &admin_username)
    })
    .await
    .map_err(|e| AppError::internal(format!("恢复本地快照线程异常: {e}")))??;

    if report.settings > 0 {
        if let Ok(accounts) = state.storage.list_accounts() {
            for acc in accounts {
                if acc.connection.mode == ConnectionMode::Global {
                    state.history_pool.evict(&acc.id).await;
                }
            }
        }
    }
    let msg = format!(
        "已从本地快照 {safe_name} 恢复：设置 {}、模板 {}、预设 {}、定时 {}、自动回复 {}、子账号 {}、防重 {}、配额 {}、线索池 {}、会话备注 {}、代理池 {}",
        report.settings,
        report.templates,
        report.target_presets,
        report.scheduled_jobs,
        report.auto_reply_rules,
        report.panel_users,
        report.dedup_entries,
        report.daily_quotas,
        report.lead_pool,
        report.dialog_notes,
        report.proxy_pool
    );
    state.tasks.append_audit_log(
        "-",
        "恢复本地快照备份",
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
