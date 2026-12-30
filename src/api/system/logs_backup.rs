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

/// 日志多维查询参数（支持手机号、状态、操作人、快捷预设、日期起止与关键字过滤）。
#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    pub limit: Option<usize>,
    pub phone: Option<String>,
    pub state: Option<String>,
    pub operator: Option<String>,
    /// 可选快捷视图预设：`"errors"`（仅异常/失败）、`"audit"`（管理审计）、`"bot"`（Bot 矩阵流水）、`"roles"`（账号角色流水）、`"nurture"`（养号孵化流水）或 `"self_heal"`（自愈与熔断流水）
    pub preset: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub q: Option<String>,
}

fn normalize_log_preset(raw: Option<&str>) -> AppResult<Option<String>> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None | Some("") | Some("all") => Ok(None),
        Some("errors") => Ok(Some("errors".to_string())),
        Some("audit") => Ok(Some("audit".to_string())),
        Some("bot") => Ok(Some("bot".to_string())),
        Some("roles") => Ok(Some("roles".to_string())),
        Some("nurture") => Ok(Some("nurture".to_string())),
        Some("self_heal") => Ok(Some("self_heal".to_string())),
        Some(other) => Err(AppError::bad_request(format!(
            "不支持的日志预设视图「{other}」，仅允许 errors / audit / bot / roles / nurture / self_heal"
        ))),
    }
}

pub(crate) fn validate_log_filter(q: &LogsQuery) -> AppResult<LogFilter> {
    let date_from = q
        .date_from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let date_to = q
        .date_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let parsed_from = match date_from.as_deref() {
        Some(d) => Some(
            chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").map_err(|_| {
                AppError::bad_request("开始日期格式无效，请使用 YYYY-MM-DD（如 2026-05-01）")
            })?,
        ),
        None => None,
    };
    let parsed_to = match date_to.as_deref() {
        Some(d) => Some(
            chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").map_err(|_| {
                AppError::bad_request("结束日期格式无效，请使用 YYYY-MM-DD（如 2026-05-01）")
            })?,
        ),
        None => None,
    };
    if let (Some(from), Some(to)) = (parsed_from, parsed_to) {
        if from > to {
            return Err(AppError::bad_request("开始日期不能晚于结束日期"));
        }
    }
    let preset = normalize_log_preset(q.preset.as_deref())?;
    Ok(LogFilter {
        phone: q.phone.clone(),
        state: q.state.clone(),
        operator: q.operator.clone(),
        preset,
        date_from: parsed_from.map(|d| d.format("%Y-%m-%d").to_string()),
        date_to: parsed_to.map(|d| d.format("%Y-%m-%d").to_string()),
        q: q.q.clone(),
    })
}

/// 按账号标签隔离策略过滤操作日志：仅保留属于受权账号手机号或当前操作人自身产生的日志条目，透传底层存储异常。
fn filter_logs_for_principal(
    storage: &Storage,
    principal: &AuthPrincipal,
    logs: Vec<LogEntry>,
) -> AppResult<Vec<LogEntry>> {
    if !principal.is_account_scoped() {
        return Ok(logs);
    }
    let allowed_phones: std::collections::HashSet<String> = storage
        .list_accounts()?
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .map(|a| a.phone.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    let me = principal.username.trim().to_ascii_lowercase();
    Ok(logs
        .into_iter()
        .filter(|entry| {
            let p = entry.phone.trim().to_ascii_lowercase();
            let op_match = !me.is_empty() && entry.operator.trim().to_ascii_lowercase() == me;
            if p.is_empty() || p == "-" {
                op_match
            } else {
                allowed_phones.contains(&p)
            }
        })
        .collect())
}

pub async fn list_logs(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<LogsQuery>,
) -> AppResult<Json<Vec<LogEntry>>> {
    let limit = q.limit.unwrap_or(500).clamp(1, 5000);
    let filter = validate_log_filter(&q)?;
    let storage = state.storage.clone();
    let is_scoped = principal.is_account_scoped();
    let fetch_limit = if is_scoped {
        (limit.saturating_mul(4)).min(10_000)
    } else {
        limit
    };
    let rows = tokio::task::spawn_blocking(move || -> AppResult<Vec<LogEntry>> {
        let raw = storage.query_logs(&filter, fetch_limit)?;
        let mut filtered = filter_logs_for_principal(&storage, &principal, raw)?;
        filtered.truncate(limit);
        Ok(filtered)
    })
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

/// 导出最多 50,000 条筛选后的操作日志为 JSON（数据库查询与大体积序列化下放阻塞线程池，遵守标签隔离，并附带 `X-Total-Count` / `X-Truncated` 响应头）。
pub async fn export_logs(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<LogsQuery>,
) -> AppResult<impl IntoResponse> {
    let filter = validate_log_filter(&q)?;
    let preset_slug = filter.preset.clone();
    let storage = state.storage.clone();
    let principal_for_query = principal.clone();
    let (body, exported_count, truncated) =
        tokio::task::spawn_blocking(move || -> AppResult<(String, usize, bool)> {
            let raw = storage.query_logs(&filter, 50_001)?;
            let raw_hit_cap = raw.len() > 50_000;
            let mut logs = filter_logs_for_principal(&storage, &principal_for_query, raw)?;
            let truncated =
                logs.len() > 50_000 || (principal_for_query.is_account_scoped() && raw_hit_cap);
            if logs.len() > 50_000 {
                logs.truncate(50_000);
            }
            let count = logs.len();
            Ok((
                serde_json::to_string_pretty(&logs).unwrap_or_else(|_| "[]".into()),
                count,
                truncated,
            ))
        })
        .await
        .map_err(|e| AppError::internal(format!("导出 JSON 日志线程异常: {e}")))??;
    let preset_note = match preset_slug.as_deref() {
        Some("errors") => "（仅异常）",
        Some("audit") => "（管理审计）",
        Some("bot") => "（Bot 矩阵）",
        Some("roles") => "（账号角色）",
        Some("nurture") => "（养号孵化）",
        Some("self_heal") => "（自愈与熔断）",
        _ => "",
    };
    let filename = match preset_slug.as_deref() {
        Some(slug) => format!("task-logs-{slug}.json"),
        None => "task-logs.json".to_string(),
    };
    state.tasks.append_audit_log(
        "-",
        "导出操作日志",
        "成功",
        &format!(
            "格式：JSON{preset_note}，导出 {} 条{}",
            exported_count,
            if truncated { "（已达 50000 条导出上限）" } else { "" }
        ),
        &principal.username,
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (
                header::HeaderName::from_static("x-total-count"),
                exported_count.to_string(),
            ),
            (
                header::HeaderName::from_static("x-truncated"),
                if truncated { "true" } else { "false" }.to_string(),
            ),
        ],
        body,
    ))
}

/// 导出最多 50,000 条筛选后的操作日志为防公式注入 CSV（下放阻塞线程池，遵守标签隔离，并附带 `X-Total-Count` / `X-Truncated` 响应头）。
pub async fn export_logs_csv(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<LogsQuery>,
) -> AppResult<impl IntoResponse> {
    let filter = validate_log_filter(&q)?;
    let preset_slug = filter.preset.clone();
    let storage = state.storage.clone();
    let principal_for_query = principal.clone();
    let (csv, exported_count, truncated) =
        tokio::task::spawn_blocking(move || -> AppResult<(String, usize, bool)> {
            let raw = storage.query_logs(&filter, 50_001)?;
            let raw_hit_cap = raw.len() > 50_000;
            let mut logs = filter_logs_for_principal(&storage, &principal_for_query, raw)?;
            let truncated =
                logs.len() > 50_000 || (principal_for_query.is_account_scoped() && raw_hit_cap);
            if logs.len() > 50_000 {
                logs.truncate(50_000);
            }
            let count = logs.len();
            Ok((format_logs_as_csv(&logs), count, truncated))
        })
        .await
        .map_err(|e| AppError::internal(format!("导出 CSV 日志线程异常: {e}")))??;
    let preset_note = match preset_slug.as_deref() {
        Some("errors") => "（仅异常）",
        Some("audit") => "（管理审计）",
        Some("bot") => "（Bot 矩阵）",
        Some("roles") => "（账号角色）",
        Some("nurture") => "（养号孵化）",
        Some("self_heal") => "（自愈与熔断）",
        _ => "",
    };
    let filename = match preset_slug.as_deref() {
        Some(slug) => format!("task-logs-{slug}.csv"),
        None => "task-logs.csv".to_string(),
    };
    state.tasks.append_audit_log(
        "-",
        "导出操作日志",
        "成功",
        &format!(
            "格式：CSV{preset_note}，导出 {} 条{}",
            exported_count,
            if truncated { "（已达 50000 条导出上限）" } else { "" }
        ),
        &principal.username,
    );
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (
                header::HeaderName::from_static("x-total-count"),
                exported_count.to_string(),
            ),
            (
                header::HeaderName::from_static("x-truncated"),
                if truncated { "true" } else { "false" }.to_string(),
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
    let (removed, freed, stats) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let protected = storage_for_clean.collect_referenced_upload_paths()?;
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
        Ok((removed, freed, stats))
    })
    .await
    .map_err(|e| AppError::internal(format!("磁盘缓存清理线程异常: {e}")))??;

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

/// 在线压缩整理数据库碎片（SQLite WAL 截断 + VACUUM + optimize / MySQL ANALYZE TABLE）并刷新磁盘占用统计。
pub async fn compact_storage_db(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    let media_dir = state.config.media_cache_dir();
    let uploads_dir = state.config.uploads_dir();
    let db_path = state.config.db_path();
    let dedup_path = state.config.dedup_db_path();
    let logs_path = state.config.logs_path();

    let (report, stats) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let report = storage.compact_storage()?;
        let override_db = if storage.is_mysql() {
            Some(storage.mysql_db_bytes())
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
        Ok((report, stats))
    })
    .await
    .map_err(|e| AppError::internal(format!("数据库压缩整理线程异常: {e}")))??;

    state.tasks.append_audit_log(
        "-",
        "压缩优化数据库",
        "成功",
        &report.message,
        &principal.username,
    );

    Ok(Json(json!({
        "ok": true,
        "report": report,
        "stats": stats,
    })))
}

/// 单份备份 ZIP 读写上限（128 MiB），防止超大本地文件或异常上传耗尽进程内存。
pub(crate) const MAX_BACKUP_ZIP_BYTES: u64 = 128 * 1024 * 1024;

/// 进程级备份/恢复/跨库迁移串行互斥锁（仅在同步阻塞线程内持有，绝不跨 `.await`）：
/// 防止并发打包、同秒滚动落盘重名覆盖、或恢复/迁移交错写入导致数据不一致。
pub(crate) fn backup_io_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// 同步防软链 TOCTOU 且带体积上限读取本地常规备份文件：
/// 校验 `symlink_metadata` 为常规文件 -> 打开句柄 -> 核验句柄 `metadata` 与 Unix `(dev, ino)` 一致 -> `take(MAX + 1)` 限长读入。
pub(crate) fn read_regular_backup_file_bounded(path: &std::path::Path) -> AppResult<Vec<u8>> {
    use std::io::Read;

    let sym_meta = std::fs::symlink_metadata(path)
        .map_err(|_| AppError::not_found("指定的本地备份快照不存在"))?;
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return Err(AppError::not_found("指定的本地备份快照不存在"));
    }
    if sym_meta.len() > MAX_BACKUP_ZIP_BYTES {
        return Err(AppError::bad_request(
            "本地备份快照体积超过 128 MB 安全上限，拒绝读入内存",
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|_| AppError::not_found("指定的本地备份快照不存在"))?;
    let opened_meta = file.metadata()?;
    if !opened_meta.file_type().is_file() {
        return Err(AppError::not_found("指定的本地备份快照不存在"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if sym_meta.dev() != opened_meta.dev() || sym_meta.ino() != opened_meta.ino() {
            return Err(AppError::bad_request("本地备份文件在读取期间发生变更，已中止"));
        }
    }
    if opened_meta.len() > MAX_BACKUP_ZIP_BYTES {
        return Err(AppError::bad_request(
            "本地备份快照体积超过 128 MB 安全上限，拒绝读入内存",
        ));
    }
    let mut buf = Vec::with_capacity((opened_meta.len() as usize).min(16 * 1024 * 1024));
    file.take(MAX_BACKUP_ZIP_BYTES + 1).read_to_end(&mut buf)?;
    if (buf.len() as u64) > MAX_BACKUP_ZIP_BYTES {
        return Err(AppError::bad_request(
            "本地备份快照体积超过 128 MB 安全上限，拒绝读入内存",
        ));
    }
    Ok(buf)
}

/// 下载整库备份 ZIP（SQLite 原子热备 / MySQL 全量 JSON 快照）并记录操作人审计日志。
pub async fn download_backup_zip(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<impl IntoResponse> {
    let storage = state.storage.clone();
    let cfg = state.config.clone();
    let is_mysql = storage.is_mysql();
    let bytes = tokio::task::spawn_blocking(move || {
        let _guard = backup_io_lock().lock().unwrap_or_else(|e| e.into_inner());
        storage.build_backup_zip_for_config(&cfg)
    })
    .await
    .map_err(|e| AppError::internal(format!("后台打包备份任务异常: {e}")))??;
    let prefix = if is_mysql {
        "asp-mysql-backup"
    } else {
        "asp-backup"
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


/// 预检上传的备份 ZIP 内容（只读解析格式、导出时间与各模块记录数，不写入实时库）。
pub async fn inspect_uploaded_backup_zip(
    mut multipart: Multipart,
) -> AppResult<Json<crate::storage::BackupInspectReport>> {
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
        return Err(AppError::bad_request("请选择要预检的备份 ZIP 文件"));
    };
    if (bytes.len() as u64) > MAX_BACKUP_ZIP_BYTES {
        return Err(AppError::bad_request("上传的备份 ZIP 体积不能超过 128 MB"));
    }
    let report = tokio::task::spawn_blocking(move || Storage::inspect_backup_zip(&bytes))
        .await
        .map_err(|e| AppError::internal(format!("备份预检线程异常: {e}")))??;
    Ok(Json(report))
}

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
    if (bytes.len() as u64) > MAX_BACKUP_ZIP_BYTES {
        return Err(AppError::bad_request("上传的备份 ZIP 体积不能超过 128 MB"));
    }

    let storage = state.storage.clone();
    let uploads_dir = state.config.uploads_dir();
    let admin_username = state.config.admin_username.clone();
    let report = tokio::task::spawn_blocking(move || {
        let _guard = backup_io_lock().lock().unwrap_or_else(|e| e.into_inner());
        storage.restore_from_backup_zip_safe(&bytes, Some(&uploads_dir), &admin_username)
    })
    .await
    .map_err(|e| AppError::internal(format!("后台恢复备份线程异常: {e}")))??;

    // 若备份中包含全局设置，可能变更了全局代理配置，安全逐出空闲的跟随全局代理聊天会话（不破坏运行中后台任务租约）
    if report.settings > 0 {
        if let Ok(accounts) = state.storage.list_accounts() {
            for acc in accounts {
                if acc.connection.mode == ConnectionMode::Global {
                    let _ = state.history_pool.evict(&acc.id).await;
                }
            }
        }
    }
    // 若备份中包含托管 Bot，核对并停止已暂停/Token 异常的旧轮询协程，防止幽灵轮询
    if report.managed_bots > 0 {
        let st_rec = state.storage.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::telegram::bot_ops::BotRunnerManager::global().reconcile_with_storage(&st_rec);
        })
        .await;
    }

    let mut extra_parts: Vec<String> = Vec::new();
    if report.account_roles > 0 {
        extra_parts.push(format!("账号角色 {} 个", report.account_roles));
    }
    if report.role_digest_drafts > 0 {
        extra_parts.push(format!("日报草稿 {} 条", report.role_digest_drafts));
    }
    if report.managed_bots > 0 {
        extra_parts.push(format!("托管 Bot {} 个", report.managed_bots));
    }
    if report.bot_subscribers > 0 {
        extra_parts.push(format!("Bot 订阅者 {} 条", report.bot_subscribers));
    }
    if report.bot_chat_messages > 0 {
        extra_parts.push(format!("Bot 客服消息 {} 条", report.bot_chat_messages));
    }
    if report.lead_timeline_events > 0 {
        extra_parts.push(format!("跟进轨迹 {} 条", report.lead_timeline_events));
    }
    if report.pending_auto_deletes > 0 {
        extra_parts.push(format!("待自毁队列 {} 条", report.pending_auto_deletes));
    }
    if report.pending_bot_auto_deletes > 0 {
        extra_parts.push(format!("Bot 待自毁 {} 条", report.pending_bot_auto_deletes));
    }
    let extra_suffix = if extra_parts.is_empty() {
        String::new()
    } else {
        format!("、{}", extra_parts.join("、"))
    };
    let msg = format!(
        "恢复完成（{}）：全局设置 {} 项、模板 {} 条、目标组 {} 条、搬运预设 {} 条、群资产标注 {} 条、定时计划 {} 条、自动回复规则 {} 条、AI 知识库 {} 条、API Key {} 个、团队子账号 {} 个、防重记录 {} 条、每日配额 {} 条、线索池 {} 条、客服会话备注 {} 条、代理资产池 {} 条{extra_suffix}",
        if report.source_format == "json_snapshot" {
            "MySQL JSON 快照"
        } else {
            "SQLite 备份"
        },
        report.settings,
        report.templates,
        report.target_presets,
        report.relay_presets,
        report.group_annotations,
        report.scheduled_jobs,
        report.auto_reply_rules,
        report.knowledge_base,
        report.api_keys,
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
    let _guard = backup_io_lock().lock().unwrap_or_else(|e| e.into_inner());
    let dir = cfg.backups_dir();
    std::fs::create_dir_all(&dir)?;
    let bytes = storage.build_backup_zip_for_config(cfg)?;
    let engine_tag = if storage.is_mysql() { "mysql" } else { "sqlite" };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut filename = format!("{prefix}-{engine_tag}-{stamp}.zip");
    let mut dest = dir.join(&filename);
    if dest.exists() {
        for seq in 1..=99u32 {
            let candidate = format!("{prefix}-{engine_tag}-{stamp}-{seq:02}.zip");
            let cand_path = dir.join(&candidate);
            if !cand_path.exists() {
                filename = candidate;
                dest = cand_path;
                break;
            }
        }
        if dest.exists() {
            let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
            filename = format!("{prefix}-{engine_tag}-{stamp}-{suffix}.zip");
            dest = dir.join(&filename);
        }
    }
    // 原子落盘：创建时即设 0600 权限（消除写后 chmod 的 TOCTOU 暴露窗口），刷盘后再 rename
    let tmp_path = dir.join(format!(".{filename}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let write_res: std::io::Result<()> = (|| {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp_path, &dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    let size_bytes = bytes.len() as u64;

    // 滚动裁剪：仅保留最新的 keep_latest 份常规 .zip 快照（不跟随符号链接）
    let keep = keep_latest.clamp(1, 30);
    let mut entries: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for ent in rd.flatten() {
            let is_reg = ent.file_type().map(|ft| ft.is_file()).unwrap_or(false);
            let p = ent.path();
            if is_reg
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

/// 异步校验本地备份目标路径为常规文件（使用 `symlink_metadata` 拒绝符号链接，防止目录内恶意软链越界读取或删除）。
#[cfg(test)]
pub(crate) async fn ensure_regular_backup_file(path: &std::path::Path) -> AppResult<()> {
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| AppError::not_found("指定的本地备份快照不存在"))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(AppError::not_found("指定的本地备份快照不存在"));
    }
    Ok(())
}

/// 列出服务器 `DATA_DIR/backups/` 下全部已保存的本地整库快照（按修改时间倒序，跳过符号链接）。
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
            if !ent.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                continue;
            }
            let p = ent.path();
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

/// 下载服务端 `DATA_DIR/backups/` 中的指定快照 ZIP，并写入操作人审计日志。
pub async fn download_local_backup(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(name): Path<String>,
) -> AppResult<impl IntoResponse> {
    let safe_name = validate_backup_filename(&name)?;
    let full = state.config.backups_dir().join(&safe_name);
    let bytes = tokio::task::spawn_blocking(move || read_regular_backup_file_bounded(&full))
        .await
        .map_err(|e| AppError::internal(format!("读取本地快照线程异常: {e}")))??;
    state.tasks.append_audit_log(
        "-",
        "下载本地快照备份",
        "成功",
        &format!("{safe_name}（{} 字节）", bytes.len()),
        &principal.username,
    );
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
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let _guard = backup_io_lock().lock().unwrap_or_else(|e| e.into_inner());
        let meta = std::fs::symlink_metadata(&full)
            .map_err(|_| AppError::not_found("指定的本地备份快照不存在"))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(AppError::not_found("指定的本地备份快照不存在"));
        }
        std::fs::remove_file(&full)?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::internal(format!("删除本地快照线程异常: {e}")))??;
    state.tasks.append_audit_log(
        "-",
        "删除本地快照备份",
        "成功",
        &safe_name,
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeleteLocalBackupsReq {
    pub filenames: Vec<String>,
}

/// 批量删除服务端 `DATA_DIR/backups/` 中勾选的多份本地快照 ZIP（原子校验全部文件名合法性并拒绝符号链接）。
pub async fn batch_delete_local_backups(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchDeleteLocalBackupsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.filenames.len() > 50 {
        return Err(AppError::bad_request("单次最多批量删除 50 份本地快照"));
    }
    let mut seen = std::collections::HashSet::new();
    let mut safe_names = Vec::new();
    for raw in &req.filenames {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        // 前置原子校验全部文件名合法性，若混入非法/路径穿越名整批返回 400 不做部分删除
        let valid = validate_backup_filename(trimmed)?;
        if seen.insert(valid.clone()) {
            safe_names.push(valid);
        }
    }
    if safe_names.is_empty() {
        return Err(AppError::bad_request("请先勾选要删除的本地备份快照"));
    }
    let dir = state.config.backups_dir();
    let (deleted, skipped, removed_names) =
        tokio::task::spawn_blocking(move || -> (usize, usize, Vec<String>) {
            let _guard = backup_io_lock().lock().unwrap_or_else(|e| e.into_inner());
            let mut deleted = 0usize;
            let mut skipped = 0usize;
            let mut removed_names = Vec::new();
            for fname in safe_names {
                let full = dir.join(&fname);
                let is_reg = std::fs::symlink_metadata(&full)
                    .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                    .unwrap_or(false);
                if !is_reg {
                    skipped += 1;
                    continue;
                }
                if std::fs::remove_file(&full).is_ok() {
                    deleted += 1;
                    removed_names.push(fname);
                } else {
                    skipped += 1;
                }
            }
            (deleted, skipped, removed_names)
        })
        .await
        .map_err(|e| AppError::internal(format!("批量删除本地快照线程异常: {e}")))?;
    if deleted > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量删除本地快照备份",
            "成功",
            &format!(
                "已删除 {} 份本地快照（{}）",
                deleted,
                removed_names
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("、")
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "deleted": deleted,
        "skipped": skipped,
    })))
}

/// 预检服务端 `DATA_DIR/backups/` 中的指定快照 ZIP 内容（只读解析格式与各模块条数，便于恢复前核对）。
pub async fn inspect_local_backup(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<Json<crate::storage::BackupInspectReport>> {
    let safe_name = validate_backup_filename(&name)?;
    let full = state.config.backups_dir().join(&safe_name);
    let report = tokio::task::spawn_blocking(move || -> AppResult<crate::storage::BackupInspectReport> {
        let bytes = read_regular_backup_file_bounded(&full)?;
        Storage::inspect_backup_zip(&bytes)
    })
    .await
    .map_err(|e| AppError::internal(format!("本地快照预检线程异常: {e}")))??;
    Ok(Json(report))
}

/// 直接从服务端 `DATA_DIR/backups/` 中的指定快照 ZIP 执行一键恢复。
pub async fn restore_local_backup(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(name): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let safe_name = validate_backup_filename(&name)?;
    let full = state.config.backups_dir().join(&safe_name);
    let storage = state.storage.clone();
    let uploads_dir = state.config.uploads_dir();
    let admin_username = state.config.admin_username.clone();
    let report = tokio::task::spawn_blocking(move || -> AppResult<crate::storage::BackupRestoreReport> {
        let _guard = backup_io_lock().lock().unwrap_or_else(|e| e.into_inner());
        let bytes = read_regular_backup_file_bounded(&full)?;
        storage.restore_from_backup_zip_safe(&bytes, Some(&uploads_dir), &admin_username)
    })
    .await
    .map_err(|e| AppError::internal(format!("恢复本地快照线程异常: {e}")))??;

    if report.settings > 0 {
        if let Ok(accounts) = state.storage.list_accounts() {
            for acc in accounts {
                if acc.connection.mode == ConnectionMode::Global {
                    let _ = state.history_pool.evict(&acc.id).await;
                }
            }
        }
    }
    if report.managed_bots > 0 {
        let st_rec = state.storage.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::telegram::bot_ops::BotRunnerManager::global().reconcile_with_storage(&st_rec);
        })
        .await;
    }
    let mut extra_parts: Vec<String> = Vec::new();
    if report.account_roles > 0 {
        extra_parts.push(format!("账号角色 {}", report.account_roles));
    }
    if report.role_digest_drafts > 0 {
        extra_parts.push(format!("日报草稿 {}", report.role_digest_drafts));
    }
    if report.managed_bots > 0 {
        extra_parts.push(format!("托管 Bot {}", report.managed_bots));
    }
    if report.bot_subscribers > 0 {
        extra_parts.push(format!("Bot 订阅者 {}", report.bot_subscribers));
    }
    if report.bot_chat_messages > 0 {
        extra_parts.push(format!("Bot 客服消息 {}", report.bot_chat_messages));
    }
    if report.lead_timeline_events > 0 {
        extra_parts.push(format!("跟进轨迹 {}", report.lead_timeline_events));
    }
    if report.pending_auto_deletes > 0 {
        extra_parts.push(format!("待自毁 {}", report.pending_auto_deletes));
    }
    if report.pending_bot_auto_deletes > 0 {
        extra_parts.push(format!("Bot 待自毁 {}", report.pending_bot_auto_deletes));
    }
    let extra_suffix = if extra_parts.is_empty() {
        String::new()
    } else {
        format!("、{}", extra_parts.join("、"))
    };
    let msg = format!(
        "已从本地快照 {safe_name} 恢复：设置 {}、模板 {}、预设 {}、搬运预设 {}、群标注 {}、定时 {}、自动回复 {}、知识库 {}、API Key {}、子账号 {}、防重 {}、配额 {}、线索池 {}、会话备注 {}、代理池 {}{extra_suffix}",
        report.settings,
        report.templates,
        report.target_presets,
        report.relay_presets,
        report.group_annotations,
        report.scheduled_jobs,
        report.auto_reply_rules,
        report.knowledge_base,
        report.api_keys,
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

// ---------- 运行时监控指标（JSON / Prometheus 文本格式，供 1Panel / Grafana / Uptime Kuma 采集） ----------

#[derive(Debug, Deserialize)]
pub struct MetricsQuery {
    #[serde(default)]
    pub format: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SystemMetricsSnapshot {
    pub version: String,
    pub uptime_seconds: u64,
    pub db_backend: String,
    pub accounts_total: usize,
    pub accounts_valid: usize,
    pub accounts_restricted: usize,
    pub accounts_frozen: usize,
    pub accounts_invalid: usize,
    pub tasks_running: usize,
    pub tasks_total: usize,
    pub schedules_enabled: usize,
    pub pool_connections: usize,
    pub pool_active_leases: usize,
    pub proxies_total: usize,
    pub proxies_ok: usize,
    pub proxies_failed: usize,
    pub leads_total: usize,
    pub leads_replied: usize,
    pub leads_converted: usize,
    pub dedup_sent: usize,
    pub dedup_pending: usize,
    pub webhook_recent_ok: usize,
    pub webhook_recent_failed: usize,
    pub due_follow_ups: usize,
    pub pending_auto_deletes: usize,
    pub auto_reply_rules_enabled: usize,
    pub kb_entries_enabled: usize,
    pub relay_presets_total: usize,
    pub group_annotations_total: usize,
    pub auto_reply_hits_total: u64,
    pub auto_reply_ai_hits_total: u64,
    pub auto_reply_group_hits_total: u64,
    pub warmup_warmed_accounts: usize,
    pub warmup_runs_total: u64,
    pub bots_total: usize,
    pub bots_online: usize,
    pub bots_polling: usize,
    pub bots_webhook_hosted: usize,
    pub bots_high_churn: usize,
    pub bot_subscribers_total: usize,
    pub pending_bot_auto_deletes: usize,
    pub bot_inbox_unread_total: usize,
    pub account_roles_total: usize,
    pub account_roles_scheduled: usize,
    pub role_pending_drafts_total: usize,
    pub auto_reply_unmatched_queries_total: usize,
    pub relay_broken_sources_total: usize,
    pub accounts_quota_exhausted: usize,
    pub leads_cooling_hot: usize,
    pub write_blocked_groups_total: usize,
    pub write_blocked_pairs_total: usize,
    pub schedules_circuit_broken: usize,
    pub bot_unique_active_subscribers: usize,
    pub standby_pools_depleted: usize,
    pub role_membership_gaps_total: usize,
    pub degraded_role_sources_total: usize,
    #[serde(default)]
    pub omni_inboxes_total: usize,
    #[serde(default)]
    pub omni_inboxes_error: usize,
    #[serde(default)]
    pub omni_open_conversations: usize,
    #[serde(default)]
    pub omni_unassigned_conversations: usize,
    #[serde(default)]
    pub omni_sla_overdue_conversations: usize,
    #[serde(default)]
    pub omni_unread_messages: u64,
    #[serde(default)]
    pub phone_resolve_checked_total: usize,
    #[serde(default)]
    pub phone_resolve_matched_total: usize,
}

/// 将运行时监控快照格式化为标准 Prometheus / OpenMetrics 文本格式（0 第三方依赖）。
pub(crate) fn format_prometheus_metrics(m: &SystemMetricsSnapshot) -> String {
    format!(
        "# HELP tghub_uptime_seconds Process uptime in seconds.\n\
         # TYPE tghub_uptime_seconds gauge\n\
         tghub_uptime_seconds {}\n\
         # HELP tghub_accounts_total Total managed Telegram accounts by health state.\n\
         # TYPE tghub_accounts_total gauge\n\
         tghub_accounts_total{{state=\"all\"}} {}\n\
         tghub_accounts_total{{state=\"valid\"}} {}\n\
         tghub_accounts_total{{state=\"restricted\"}} {}\n\
         tghub_accounts_total{{state=\"frozen\"}} {}\n\
         tghub_accounts_total{{state=\"invalid\"}} {}\n\
         # HELP tghub_tasks_running Currently active background tasks.\n\
         # TYPE tghub_tasks_running gauge\n\
         tghub_tasks_running {}\n\
         # HELP tghub_tasks_total Total persisted background task records.\n\
         # TYPE tghub_tasks_total gauge\n\
         tghub_tasks_total {}\n\
         # HELP tghub_schedules_enabled Currently enabled recurring scheduled jobs.\n\
         # TYPE tghub_schedules_enabled gauge\n\
         tghub_schedules_enabled {}\n\
         # HELP tghub_mtproto_pool_connections Cached MTProto client connections in pool.\n\
         # TYPE tghub_mtproto_pool_connections gauge\n\
         tghub_mtproto_pool_connections {}\n\
         # HELP tghub_mtproto_pool_active_leases Active task leases checked out from MTProto pool.\n\
         # TYPE tghub_mtproto_pool_active_leases gauge\n\
         tghub_mtproto_pool_active_leases {}\n\
         # HELP tghub_proxies_total Proxy pool nodes by health status.\n\
         # TYPE tghub_proxies_total gauge\n\
         tghub_proxies_total{{status=\"all\"}} {}\n\
         tghub_proxies_total{{status=\"ok\"}} {}\n\
         tghub_proxies_total{{status=\"failed\"}} {}\n\
         # HELP tghub_crm_leads_total CRM lead funnel counters.\n\
         # TYPE tghub_crm_leads_total gauge\n\
         tghub_crm_leads_total{{stage=\"all\"}} {}\n\
         tghub_crm_leads_total{{stage=\"replied\"}} {}\n\
         tghub_crm_leads_total{{stage=\"converted\"}} {}\n\
         # HELP tghub_dedup_entries_total Global direct-message dedup ledger entries.\n\
         # TYPE tghub_dedup_entries_total gauge\n\
         tghub_dedup_entries_total{{state=\"sent\"}} {}\n\
         tghub_dedup_entries_total{{state=\"pending\"}} {}\n\
         # HELP tghub_webhook_recent_deliveries Recent outbound business webhook outcomes (last 50).\n\
         # TYPE tghub_webhook_recent_deliveries gauge\n\
         tghub_webhook_recent_deliveries{{outcome=\"ok\"}} {}\n\
         tghub_webhook_recent_deliveries{{outcome=\"failed\"}} {}\n\
         # HELP tghub_due_follow_ups Overdue unresolved customer follow-up reminders.\n\
         # TYPE tghub_due_follow_ups gauge\n\
         tghub_due_follow_ups {}\n\
         # HELP tghub_pending_auto_deletes Queued durable broadcast self-destruct deletions.\n\
         # TYPE tghub_pending_auto_deletes gauge\n\
         tghub_pending_auto_deletes {}\n\
         # HELP tghub_assets_total Enabled auto-reply rules, KB FAQs, relay presets and group annotations.\n\
         # TYPE tghub_assets_total gauge\n\
         tghub_assets_total{{kind=\"auto_reply_rules\"}} {}\n\
         tghub_assets_total{{kind=\"kb_entries\"}} {}\n\
         tghub_assets_total{{kind=\"relay_presets\"}} {}\n\
         tghub_assets_total{{kind=\"group_annotations\"}} {}\n\
         # HELP tghub_auto_reply_hits_total Cumulative auto-reply rule hits.\n\
         # TYPE tghub_auto_reply_hits_total counter\n\
         tghub_auto_reply_hits_total{{kind=\"all\"}} {}\n\
         tghub_auto_reply_hits_total{{kind=\"ai\"}} {}\n\
         tghub_auto_reply_hits_total{{kind=\"group\"}} {}\n\
         # HELP tghub_warmup_accounts_warmed Accounts with at least one successful warmup run.\n\
         # TYPE tghub_warmup_accounts_warmed gauge\n\
         tghub_warmup_accounts_warmed {}\n\
         # HELP tghub_warmup_runs_total Cumulative successful warmup runs across managed accounts.\n\
         # TYPE tghub_warmup_runs_total counter\n\
         tghub_warmup_runs_total {}\n\
         # HELP tghub_bots_total Managed Telegram Bots by status.\n\
         # TYPE tghub_bots_total gauge\n\
         tghub_bots_total{{state=\"all\"}} {}\n\
         tghub_bots_total{{state=\"online\"}} {}\n\
         tghub_bots_total{{state=\"polling\"}} {}\n\
         tghub_bots_total{{state=\"webhook\"}} {}\n\
         # HELP tghub_bots_high_churn Managed Telegram Bots with high block/churn warning.\n\
         # TYPE tghub_bots_high_churn gauge\n\
         tghub_bots_high_churn {}\n\
         # HELP tghub_bot_subscribers_total Total discovered and registered Bot subscriber chats.\n\
         # TYPE tghub_bot_subscribers_total gauge\n\
         tghub_bot_subscribers_total {}\n\
         # HELP tghub_pending_bot_auto_deletes Queued durable Bot self-destruct message deletions.\n\
         # TYPE tghub_pending_bot_auto_deletes gauge\n\
         tghub_pending_bot_auto_deletes {}\n\
         # HELP tghub_bot_inbox_unread_total Unread customer chat messages across managed Bots.\n\
         # TYPE tghub_bot_inbox_unread_total gauge\n\
         tghub_bot_inbox_unread_total {}\n\
         # HELP tghub_account_roles_total Configured account role playbooks by scheduling state.\n\
         # TYPE tghub_account_roles_total gauge\n\
         tghub_account_roles_total{{state=\"all\"}} {}\n\
         tghub_account_roles_total{{state=\"scheduled\"}} {}\n\
         # HELP tghub_role_pending_drafts_total Pending daily digest drafts awaiting operator review.\n\
         # TYPE tghub_role_pending_drafts_total gauge\n\
         tghub_role_pending_drafts_total {}\n\
         # HELP tghub_auto_reply_unmatched_queries_total High-frequency unanswered incoming query clusters (hits >= 2).\n\
         # TYPE tghub_auto_reply_unmatched_queries_total gauge\n\
         tghub_auto_reply_unmatched_queries_total {}\n\
         # HELP tghub_relay_broken_sources_total Channel relay sources with consecutive fetch failures (>= 2).\n\
         # TYPE tghub_relay_broken_sources_total gauge\n\
         tghub_relay_broken_sources_total {}\n\
         # HELP tghub_accounts_quota_exhausted Active accounts that have hit at least one daily safety quota cap today.\n\
         # TYPE tghub_accounts_quota_exhausted gauge\n\
         tghub_accounts_quota_exhausted {}\n\
         # HELP tghub_leads_cooling_hot High-intent CRM leads (score >= 65) silent for over 48h.\n\
         # TYPE tghub_leads_cooling_hot gauge\n\
         tghub_leads_cooling_hot {}\n\
         # HELP tghub_write_blocked_groups_total Distinct groups with active 7-day muted/banned write-block records.\n\
         # TYPE tghub_write_blocked_groups_total gauge\n\
         tghub_write_blocked_groups_total {}\n\
         # HELP tghub_write_blocked_pairs_total Total (account, group) pairs in the 7-day write-block ledger.\n\
         # TYPE tghub_write_blocked_pairs_total gauge\n\
         tghub_write_blocked_pairs_total {}\n\
         # HELP tghub_schedules_circuit_broken Scheduled jobs auto-paused after consecutive trigger failures.\n\
         # TYPE tghub_schedules_circuit_broken gauge\n\
         tghub_schedules_circuit_broken {}\n\
         # HELP tghub_bot_unique_active_subscribers Deduplicated unique active subscribers across all managed Bots.\n\
         # TYPE tghub_bot_unique_active_subscribers gauge\n\
         tghub_bot_unique_active_subscribers {}\n\
         # HELP tghub_standby_pools_depleted Active standby account pools referenced by jobs/relays/roles with zero healthy accounts left.\n\
         # TYPE tghub_standby_pools_depleted gauge\n\
         tghub_standby_pools_depleted {}\n\
         # HELP tghub_role_membership_gaps_total Enabled account role (account, target_group) membership gaps where bound accounts have not joined the target group.\n\
         # TYPE tghub_role_membership_gaps_total gauge\n\
         tghub_role_membership_gaps_total {}\n\
         # HELP tghub_role_degraded_sources_total Collector role RSS/Web/TG sources with consecutive fetch failures (>= 2).\n\
         # TYPE tghub_role_degraded_sources_total gauge\n\
         tghub_role_degraded_sources_total {}\n\
         # HELP tghub_omni_inboxes_total Omnichannel social media inboxes by health state.\n\
         # TYPE tghub_omni_inboxes_total gauge\n\
         tghub_omni_inboxes_total{{state=\"all\"}} {}\n\
         tghub_omni_inboxes_total{{state=\"error\"}} {}\n\
         # HELP tghub_omni_conversations_open Open and unassigned omnichannel support conversations.\n\
         # TYPE tghub_omni_conversations_open gauge\n\
         tghub_omni_conversations_open{{scope=\"all\"}} {}\n\
         tghub_omni_conversations_open{{scope=\"unassigned\"}} {}\n\
         tghub_omni_conversations_open{{scope=\"sla_overdue\"}} {}\n\
         # HELP tghub_omni_unread_messages_total Unread customer messages across all omnichannel social inboxes.\n\
         # TYPE tghub_omni_unread_messages_total gauge\n\
         tghub_omni_unread_messages_total {}\n\
         # HELP tghub_phone_resolve_results_total Retained international phone-to-Telegram-UID resolution counts.\n\
         # TYPE tghub_phone_resolve_results_total gauge\n\
         tghub_phone_resolve_results_total{{outcome=\"checked\"}} {}\n\
         tghub_phone_resolve_results_total{{outcome=\"matched\"}} {}\n",
        m.uptime_seconds,
        m.accounts_total,
        m.accounts_valid,
        m.accounts_restricted,
        m.accounts_frozen,
        m.accounts_invalid,
        m.tasks_running,
        m.tasks_total,
        m.schedules_enabled,
        m.pool_connections,
        m.pool_active_leases,
        m.proxies_total,
        m.proxies_ok,
        m.proxies_failed,
        m.leads_total,
        m.leads_replied,
        m.leads_converted,
        m.dedup_sent,
        m.dedup_pending,
        m.webhook_recent_ok,
        m.webhook_recent_failed,
        m.due_follow_ups,
        m.pending_auto_deletes,
        m.auto_reply_rules_enabled,
        m.kb_entries_enabled,
        m.relay_presets_total,
        m.group_annotations_total,
        m.auto_reply_hits_total,
        m.auto_reply_ai_hits_total,
        m.auto_reply_group_hits_total,
        m.warmup_warmed_accounts,
        m.warmup_runs_total,
        m.bots_total,
        m.bots_online,
        m.bots_polling,
        m.bots_webhook_hosted,
        m.bots_high_churn,
        m.bot_subscribers_total,
        m.pending_bot_auto_deletes,
        m.bot_inbox_unread_total,
        m.account_roles_total,
        m.account_roles_scheduled,
        m.role_pending_drafts_total,
        m.auto_reply_unmatched_queries_total,
        m.relay_broken_sources_total,
        m.accounts_quota_exhausted,
        m.leads_cooling_hot,
        m.write_blocked_groups_total,
        m.write_blocked_pairs_total,
        m.schedules_circuit_broken,
        m.bot_unique_active_subscribers,
        m.standby_pools_depleted,
        m.role_membership_gaps_total,
        m.degraded_role_sources_total,
        m.omni_inboxes_total,
        m.omni_inboxes_error,
        m.omni_open_conversations,
        m.omni_unassigned_conversations,
        m.omni_sla_overdue_conversations,
        m.omni_unread_messages,
        m.phone_resolve_checked_total,
        m.phone_resolve_matched_total,
    )
}

/// 管理员监控指标接口：默认返回 JSON，传 `?format=prometheus` 返回 Prometheus 文本格式（便于 1Panel / Grafana / Uptime Kuma 接入）。
pub async fn system_metrics(
    State(state): State<AppState>,
    Query(q): Query<MetricsQuery>,
) -> AppResult<axum::response::Response> {
    use axum::response::IntoResponse as _;

    let uptime_seconds = state.started_at.elapsed().as_secs();
    let tasks_running = state.tasks.running_ids().len();
    let (pool_connections, pool_active_leases) = state.history_pool.pool_stats().await;
    let webhook_logs = crate::notify::list_webhook_deliveries();
    let webhook_recent_ok = webhook_logs.iter().filter(|d| d.ok).count();
    let webhook_recent_failed = webhook_logs.len().saturating_sub(webhook_recent_ok);
    let storage = state.storage.clone();

    let snap = tokio::task::spawn_blocking(move || -> AppResult<SystemMetricsSnapshot> {
        // 核心存储探针直接透传数据库错误（返回 HTTP 500），防止 MySQL/SQLite 故障时被监控系统误判为 200 OK 全零健康指标
        let accounts = storage.list_accounts()?;
        let accounts_valid = accounts.iter().filter(|a| a.status == "可用").count();
        let accounts_restricted = accounts
            .iter()
            .filter(|a| {
                !matches!(a.status.as_str(), "登录失效" | "疑似冻结")
                    && crate::models::is_restricted_account_status(&a.restriction_status)
            })
            .count();
        let accounts_frozen = accounts
            .iter()
            .filter(|a| a.status == "疑似冻结")
            .count();
        let accounts_invalid = accounts
            .iter()
            .filter(|a| {
                matches!(
                    a.status.as_str(),
                    "登录失效" | "疑似冻结" | "连接失败" | "检测失败" | "连接超时"
                )
            })
            .count();
        let tasks_total = storage.list_tasks(None)?.len();
        let schedules_enabled = storage
            .list_scheduled_jobs()?
            .into_iter()
            .filter(|j| j.enabled)
            .count();
        let proxies = storage.list_proxy_pool()?;
        let proxies_ok = proxies.iter().filter(|p| p.status == "ok").count();
        let proxies_failed = proxies.iter().filter(|p| p.status == "failed").count();
        let funnel = storage.lead_funnel_stats().ok();
        let (dedup_sent, dedup_pending) = storage.dedup_stats()?;
        let dialog_notes = storage.list_dialog_notes(None).unwrap_or_default();
        let due_follow_ups = crate::scheduler::find_due_dialog_follow_ups(
            &dialog_notes,
            chrono::Local::now().naive_local(),
            &std::collections::HashSet::new(),
        )
        .len();
        let pending_auto_deletes = crate::scheduler::pending_auto_delete_count(&storage);
        let auto_reply_rules = storage.list_auto_reply_rules().unwrap_or_default();
        let auto_reply_rules_enabled = auto_reply_rules.iter().filter(|r| r.enabled).count();
        let valid_rule_ids: std::collections::HashSet<&str> =
            auto_reply_rules.iter().map(|r| r.id.as_str()).collect();
        let kb_entries_enabled = storage
            .list_kb_entries()
            .map(|v| v.into_iter().filter(|k| k.enabled).count())
            .unwrap_or(0);
        let relay_presets_total = storage.list_relay_presets().map(|v| v.len()).unwrap_or(0);
        let group_annotations_total = storage
            .list_group_annotations()
            .map(|v| v.len())
            .unwrap_or(0);
        let ar_stats = crate::tasks::workers::load_auto_reply_rule_stats(&storage);
        let (auto_reply_hits_total, auto_reply_ai_hits_total, auto_reply_group_hits_total) =
            ar_stats
                .iter()
                .filter(|(rid, _)| valid_rule_ids.contains(rid.as_str()))
                .fold((0u64, 0u64, 0u64), |acc, (_, s)| {
                    (
                        acc.0.saturating_add(s.hit_count),
                        acc.1.saturating_add(s.ai_hit_count),
                        acc.2.saturating_add(s.group_hit_count),
                    )
                });
        let wu_map = storage.list_warmup_runs();
        let warmup_warmed_accounts = accounts
            .iter()
            .filter(|a| wu_map.get(&a.id).copied().unwrap_or(0) > 0)
            .count();
        let warmup_runs_total: u64 = accounts
            .iter()
            .map(|a| wu_map.get(&a.id).copied().unwrap_or(0) as u64)
            .sum();
        let managed_bots = storage.list_managed_bots().unwrap_or_default();
        let bots_total = managed_bots.len();
        let bots_online = managed_bots.iter().filter(|b| b.status == "正常").count();
        let bots_polling = crate::telegram::bot_ops::BotRunnerManager::global().active_count();
        let bots_webhook_hosted = managed_bots
            .iter()
            .filter(|b| b.status != "Token异常" && !b.webhook_url.trim().is_empty())
            .count();
        let all_bot_subs = storage.list_all_bot_subscribers().unwrap_or_default();
        let bot_subscribers_total = all_bot_subs.len();
        let bot_matrix = crate::telegram::bot_ops::compute_bot_matrix_analytics(
            &managed_bots,
            &all_bot_subs,
            &std::collections::HashSet::new(),
        );
        let bots_high_churn = bot_matrix.high_churn_bots;
        let bot_unique_active_subscribers = bot_matrix.unique_active_subscribers;
        let pending_bot_auto_deletes =
            crate::scheduler::list_pending_bot_auto_deletes(&storage).len();
        let all_bot_ids: std::collections::HashSet<&str> =
            managed_bots.iter().map(|b| b.id.as_str()).collect();
        let bot_inbox_unread_total = storage.count_bot_chat_unread_for_bots(&all_bot_ids);
        let account_roles = storage.list_account_roles().unwrap_or_default();
        let account_roles_total = account_roles.len();
        let account_roles_scheduled = account_roles
            .iter()
            .filter(|r| r.enabled && r.schedule_enabled)
            .count();
        let role_pending_drafts_total = storage
            .list_role_digest_drafts()
            .unwrap_or_default()
            .iter()
            .filter(|d| d.status == "pending")
            .count();
        let auto_reply_unmatched_queries_total = storage
            .list_auto_reply_unmatched()
            .unwrap_or_default()
            .iter()
            .filter(|u| u.hit_count >= 2)
            .count();
        let relay_broken_sources_total = storage
            .list_relay_source_health()
            .unwrap_or_default()
            .iter()
            .filter(|s| s.consecutive_errors >= 2)
            .count();
        let now_local = chrono::Local::now().naive_local();
        let today_ymd = now_local.format("%Y-%m-%d").to_string();
        let settings_m = storage.get_settings().unwrap_or_default();
        let today_quotas = storage
            .get_daily_quotas_for_day(&today_ymd)
            .unwrap_or_default();
        let accounts_quota_exhausted = super::count_quota_exhausted_accounts(
            &accounts,
            &today_quotas,
            &settings_m,
            now_local,
        );
        let leads_cooling_hot = crate::scheduler::select_due_silent_lead_targets_with_options(
            &storage,
            48,
            100,
            "",
            1000,
            65,
            true,
            "intent_desc",
            now_local,
        )
        .len();
        let wb_entries = storage.get_engage_write_blocks();
        let write_blocked_pairs_total = wb_entries.len();
        let write_blocked_groups_total: usize = wb_entries
            .keys()
            .map(|(_, gid)| *gid)
            .collect::<std::collections::HashSet<i64>>()
            .len();
        let all_scheds_m = storage.list_scheduled_jobs().unwrap_or_default();
        let schedules_circuit_broken = all_scheds_m
            .iter()
            .filter(|j| !j.enabled && j.last_status.contains("自动熔断暂停"))
            .count();
        let all_relays_m = storage.list_relay_presets().unwrap_or_default();
        let all_tasks_m = storage.list_tasks(None).unwrap_or_default();
        let standby_pools_depleted = super::detect_depleted_standby_pools(
            &accounts,
            &all_scheds_m,
            &all_relays_m,
            &all_tasks_m,
            &account_roles,
        )
        .len();
        let role_membership_gaps_total =
            super::count_role_membership_gaps(&storage, &accounts, &account_roles);
        let degraded_role_sources_total: usize = storage
            .list_all_role_source_health()
            .unwrap_or_default()
            .values()
            .flat_map(|v| v.iter())
            .filter(|s| s.consecutive_failures >= 2)
            .count();
        let omni_inboxes_all = storage.list_omni_inboxes().unwrap_or_default();
        let omni_inboxes_total = omni_inboxes_all.len();
        let omni_inboxes_error = omni_inboxes_all
            .iter()
            .filter(|i| i.enabled && i.is_error_status())
            .count();
        let omni_convs_all = storage.list_omni_conversations().unwrap_or_default();
        let mut omni_open_conversations = 0usize;
        let mut omni_unassigned_conversations = 0usize;
        let mut omni_unread_messages = 0u64;
        for c in &omni_convs_all {
            omni_unread_messages = omni_unread_messages.saturating_add(u64::from(c.unread_count));
            if c.status == "open" {
                omni_open_conversations += 1;
                if c.assignee.trim().is_empty() {
                    omni_unassigned_conversations += 1;
                }
            }
        }
        let omni_sla_overdue_conversations = crate::scheduler::find_overdue_omni_conversations(
            &omni_convs_all,
            chrono::Local::now().naive_local(),
            30,
            &std::collections::HashSet::new(),
        )
        .len();
        let mut phone_resolve_checked_total = 0usize;
        let mut phone_resolve_matched_total = 0usize;
        for rows in storage
            .list_all_phone_resolve_results()
            .unwrap_or_default()
            .values()
        {
            phone_resolve_checked_total += rows.len();
            phone_resolve_matched_total += rows.iter().filter(|r| r.status == "matched").count();
        }

        Ok(SystemMetricsSnapshot {
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_seconds,
            db_backend: if storage.is_mysql() {
                "mysql".to_string()
            } else {
                "sqlite".to_string()
            },
            accounts_total: accounts.len(),
            accounts_valid,
            accounts_restricted,
            accounts_frozen,
            accounts_invalid,
            tasks_running,
            tasks_total,
            schedules_enabled,
            pool_connections,
            pool_active_leases,
            proxies_total: proxies.len(),
            proxies_ok,
            proxies_failed,
            leads_total: funnel.as_ref().map(|f| f.total).unwrap_or(0),
            leads_replied: funnel.as_ref().map(|f| f.replied).unwrap_or(0),
            leads_converted: funnel.as_ref().map(|f| f.converted).unwrap_or(0),
            dedup_sent,
            dedup_pending,
            webhook_recent_ok,
            webhook_recent_failed,
            due_follow_ups,
            pending_auto_deletes,
            auto_reply_rules_enabled,
            kb_entries_enabled,
            relay_presets_total,
            group_annotations_total,
            auto_reply_hits_total,
            auto_reply_ai_hits_total,
            auto_reply_group_hits_total,
            warmup_warmed_accounts,
            warmup_runs_total,
            bots_total,
            bots_online,
            bots_polling,
            bots_webhook_hosted,
            bots_high_churn,
            bot_subscribers_total,
            pending_bot_auto_deletes,
            bot_inbox_unread_total,
            account_roles_total,
            account_roles_scheduled,
            role_pending_drafts_total,
            auto_reply_unmatched_queries_total,
            relay_broken_sources_total,
            accounts_quota_exhausted,
            leads_cooling_hot,
            write_blocked_groups_total,
            write_blocked_pairs_total,
            schedules_circuit_broken,
            bot_unique_active_subscribers,
            standby_pools_depleted,
            role_membership_gaps_total,
            degraded_role_sources_total,
            omni_inboxes_total,
            omni_inboxes_error,
            omni_open_conversations,
            omni_unassigned_conversations,
            omni_sla_overdue_conversations,
            omni_unread_messages,
            phone_resolve_checked_total,
            phone_resolve_matched_total,
        })
    })
    .await
    .map_err(|e| AppError::internal(format!("系统指标聚合线程异常: {e}")))??;

    if q.format
        .as_deref()
        .map(|f| matches!(f.trim().to_ascii_lowercase().as_str(), "prometheus" | "prom" | "text"))
        .unwrap_or(false)
    {
        let body = format_prometheus_metrics(&snap);
        return Ok((
            [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
            body,
        )
            .into_response());
    }
    Ok(Json(snap).into_response())
}

// ---------- 持久化群发定时自毁队列（查看与取消） ----------

#[derive(Debug, Clone, Serialize)]
pub struct PendingAutoDeleteView {
    pub account_id: String,
    pub account_label: String,
    pub group_id: i64,
    pub group_title: String,
    pub msg_id: i32,
    pub delay_secs: u64,
    pub delete_at_ts: i64,
    pub delete_at: String,
    pub remaining_secs: i64,
    pub retries: u8,
}

/// 列出持久化待自毁队列中的全部待撤回群发消息（附带账号展示名与距离撤回剩余秒数，仅超级管理员）。
pub async fn list_pending_auto_deletes_handler(
    State(state): State<AppState>,
) -> AppResult<Json<Vec<PendingAutoDeleteView>>> {
    let storage = state.storage.clone();
    let rows = tokio::task::spawn_blocking(move || -> AppResult<Vec<PendingAutoDeleteView>> {
        let now_ts = chrono::Utc::now().timestamp();
        let acc_labels: std::collections::HashMap<String, String> = storage
            .list_accounts()?
            .into_iter()
            .map(|a| {
                let lbl = a.display_label();
                (a.id, lbl)
            })
            .collect();
        let items = crate::scheduler::list_pending_auto_deletes_checked(&storage)?;
        Ok(items
            .into_iter()
            .map(|item| {
                let delete_at = chrono::DateTime::from_timestamp(item.delete_at_ts, 0)
                    .map(|dt| {
                        dt.with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_else(|| item.delete_at_ts.to_string());
                let account_label = acc_labels
                    .get(&item.account_id)
                    .cloned()
                    .unwrap_or_else(|| item.account_id.clone());
                PendingAutoDeleteView {
                    account_id: item.account_id,
                    account_label,
                    group_id: item.group_id,
                    group_title: item.group_title,
                    msg_id: item.msg_id,
                    delay_secs: item.delay_secs,
                    delete_at_ts: item.delete_at_ts,
                    delete_at,
                    remaining_secs: item.delete_at_ts.saturating_sub(now_ts),
                    retries: item.retries,
                }
            })
            .collect())
    })
    .await
    .map_err(|e| AppError::internal(format!("读取待自毁队列线程异常: {e}")))??;
    Ok(Json(rows))
}

#[derive(Debug, Deserialize)]
pub struct AutoDeleteKeyReq {
    pub account_id: String,
    pub group_id: i64,
    pub msg_id: i32,
}

#[derive(Debug, Default, Deserialize)]
pub struct CancelAutoDeletesReq {
    #[serde(default)]
    pub items: Vec<AutoDeleteKeyReq>,
    #[serde(default)]
    pub clear_all: bool,
}

/// 取消指定条目的群发定时自毁计划（或清空全部待自毁队列），已发出消息将保留在目标群中。
pub async fn cancel_pending_auto_deletes_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CancelAutoDeletesReq>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    if req.clear_all {
        let removed = tokio::task::spawn_blocking(move || {
            crate::scheduler::clear_pending_auto_deletes(&storage)
        })
        .await
        .map_err(|e| AppError::internal(format!("清空待自毁队列线程异常: {e}")))??;
        if removed > 0 {
            state.tasks.append_audit_log(
                "-",
                "清空定时自毁队列",
                "成功",
                &format!("已取消全部 {removed} 条待撤回消息（已发消息将永久保留）"),
                &principal.username,
            );
        }
        return Ok(Json(json!({
            "ok": true,
            "removed": removed,
            "remaining": 0,
        })));
    }

    let raw_non_empty = !req.items.is_empty();
    if req.items.len() > 500 {
        return Err(AppError::bad_request("单次最多取消 500 条定时自毁记录"));
    }
    let keys: Vec<(String, i64, i32)> = req
        .items
        .into_iter()
        .filter(|it| {
            !it.account_id.trim().is_empty()
                && it.group_id != 0
                && it.group_id != i64::MIN
                && it.msg_id > 0
        })
        .map(|it| (it.account_id.trim().to_string(), it.group_id, it.msg_id))
        .collect();
    if raw_non_empty && keys.is_empty() {
        return Err(AppError::bad_request("请提供有效的待取消定时自毁记录"));
    }
    let (removed, remaining) = tokio::task::spawn_blocking(move || {
        crate::scheduler::remove_pending_auto_deletes(&storage, &keys)
    })
    .await
    .map_err(|e| AppError::internal(format!("取消待自毁记录线程异常: {e}")))??;

    if removed > 0 {
        state.tasks.append_audit_log(
            "-",
            "取消定时自毁条目",
            "成功",
            &format!("已取消 {removed} 条待撤回消息，队列剩余 {remaining} 条"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "removed": removed,
        "remaining": remaining,
    })))
}
