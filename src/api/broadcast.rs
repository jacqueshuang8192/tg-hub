//! 批量群发 HTTP 接口（群发配图上传校验、创建并启动多轮并发群发任务）。

use axum::Json;
use axum::extract::{Extension, Multipart, State};
use base64::Engine;
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{BroadcastContent, BroadcastTarget, TaskKind};
use crate::tasks::workers::BroadcastTaskConfig;
use crate::telegram::parser::validate_broadcast_content;

/// 上传群发/私信/自动回复配图：在阻塞线程池完成格式校验、解码验证、磁盘落盘与 Base64 预览生成。
pub async fn upload_image(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> AppResult<Json<serde_json::Value>> {
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传解析失败: {e}")))?
    {
        let bytes = field
            .bytes()
            .await
            .map_err(|e| AppError::bad_request(format!("读取图片失败: {e}")))?;
        if bytes.is_empty() {
            continue;
        }
        // 单张配图在进入阻塞线程解码前先限制 20 MB 上限，避免超大非图载荷占用内存
        if bytes.len() > 20 * 1024 * 1024 {
            return Err(AppError::bad_request("单张配图文件不能超过 20 MB"));
        }
        let uploads_dir = state.config.uploads_dir();
        let raw = bytes.to_vec();
        let (path_str, preview_data_url, size) = tokio::task::spawn_blocking(move || {
            // 通过带尺寸与内存上限的安全解码器校验图片（防解压炸弹 OOM）并保留真实格式与 MIME 类型
            let (fmt, _img) = crate::telegram::account_ops::decode_image_safely(&raw)?;
            let (ext, mime) = match fmt {
                image::ImageFormat::Png => ("png", "image/png"),
                image::ImageFormat::WebP => ("webp", "image/webp"),
                image::ImageFormat::Gif => ("gif", "image/gif"),
                _ => ("jpg", "image/jpeg"),
            };

            let fname = format!("broadcast_{}.{ext}", uuid::Uuid::new_v4());
            let dest = uploads_dir.join(&fname);
            std::fs::write(&dest, &raw)?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
            Ok::<_, AppError>((
                dest.to_string_lossy().to_string(),
                format!("data:{mime};base64,{b64}"),
                raw.len(),
            ))
        })
        .await
        .map_err(|e| AppError::internal(format!("图片校验处理线程异常: {e}")))??;

        return Ok(Json(json!({
            "path": path_str,
            "preview_data_url": preview_data_url,
            "size": size
        })));
    }
    Err(AppError::bad_request("请选择要发送的图片"))
}

/// 上传群发/私信/自动回复通用的视频、PDF 或文档附件（上限 25 MB，安全落盘至 `DATA_DIR/uploads/`）。
pub async fn upload_media(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> AppResult<Json<serde_json::Value>> {
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传解析失败: {e}")))?
    {
        let raw_name = field.file_name().unwrap_or("attachment.bin").to_string();
        let bytes = field
            .bytes()
            .await
            .map_err(|e| AppError::bad_request(format!("读取附件失败: {e}")))?;
        if bytes.is_empty() {
            continue;
        }
        if bytes.len() > 25 * 1024 * 1024 {
            return Err(AppError::bad_request("单个附件体积不能超过 25 MB"));
        }
        let clean_name: String = raw_name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("attachment.bin")
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            .take(100)
            .collect();
        let display_name = if clean_name.trim().is_empty() {
            "attachment.bin".to_string()
        } else {
            clean_name
        };
        let ext = std::path::Path::new(&display_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| s.len() <= 8 && s.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or_else(|| "bin".to_string());
        let is_video = matches!(ext.as_str(), "mp4" | "mov" | "mkv" | "webm" | "avi");
        let uploads_dir = state.config.uploads_dir();
        let raw = bytes.to_vec();
        let size = raw.len();
        let stored_fname = format!("media_{}.{ext}", uuid::Uuid::new_v4());
        let dest = uploads_dir.join(&stored_fname);
        tokio::task::spawn_blocking(move || {
            let _ = std::fs::create_dir_all(&uploads_dir);
            std::fs::write(&dest, &raw)?;
            Ok::<_, AppError>(dest.to_string_lossy().to_string())
        })
        .await
        .map_err(|e| AppError::internal(format!("写入附件线程异常: {e}")))??;

        return Ok(Json(json!({
            "path": state.config.uploads_dir().join(&stored_fname).to_string_lossy().to_string(),
            "filename": display_name,
            "size": size,
            "is_video": is_video,
        })));
    }
    Err(AppError::bad_request("请选择要上传的视频或文档文件"))
}

#[derive(Debug, Deserialize)]
pub struct CreateBroadcastReq {
    pub name: Option<String>,
    pub targets: Vec<BroadcastTarget>,
    pub content: BroadcastContent,
    pub interval: Option<u64>,
    pub interval_max: Option<u64>,
    pub rounds: Option<u32>,
    pub round_interval: Option<u64>,
    #[serde(default)]
    pub auto_leave: bool,
    pub concurrency: Option<usize>,
    pub active_start: Option<String>,
    pub active_end: Option<String>,
    /// 单群慢速模式超过该秒数时先跳过/延后不阻塞整号（默认 60 秒；0 表示原地死等）
    pub slowmode_skip_secs: Option<u64>,
    /// 每轮随机打乱目标顺序
    #[serde(default)]
    pub shuffle_targets: bool,
    /// 可选多文案轮播候选池
    #[serde(default)]
    pub alt_texts: Vec<String>,
    /// 覆盖式群发（发新删旧）
    #[serde(default)]
    pub delete_previous: bool,
    /// 单号每日群发上限（0 表示不限制）
    #[serde(default)]
    pub daily_limit_per_account: usize,
}

pub async fn create_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateBroadcastReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.targets.is_empty() {
        return Err(AppError::bad_request("请先选择账号与已加入的群组 / 频道。"));
    }
    let target_acc_ids: Vec<String> = req.targets.iter().map(|t| t.account_id.clone()).collect();
    principal.ensure_account_ids_access(&state.storage, &target_acc_ids)?;
    validate_broadcast_content(&req.content, true)?;
    crate::config::validate_content_upload_paths(&state.config.uploads_dir(), &req.content)?;
    let settings = state.storage.get_settings()?;
    let interval = req.interval.unwrap_or(settings.send_interval);
    if !(1..=86400).contains(&interval) {
        return Err(AppError::bad_request("发送间隔必须为 1–86400 秒。"));
    }
    let interval_max = req.interval_max.or(settings.send_interval_max);
    if let Some(mx) = interval_max {
        if mx < interval || mx > 86400 {
            return Err(AppError::bad_request("随机间隔上限必须不小于下限且不超过 86400 秒。"));
        }
    }
    let rounds = req.rounds.unwrap_or(settings.send_rounds);
    if rounds > 10_000 {
        return Err(AppError::bad_request("群发轮数上限为 10000 轮（0 表示无限循环）。"));
    }
    let round_interval = req.round_interval.unwrap_or(settings.round_interval);
    if round_interval > 86_400 {
        return Err(AppError::bad_request("轮次等待间隔不能超过 86400 秒。"));
    }
    let concurrency = req.concurrency.unwrap_or(1).clamp(1, 5);
    let active_start = req.active_start.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let active_end = req.active_end.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    // 校验活跃时段格式（必须成对配置或同时留空，且为有效 HH:MM）
    let parse_hhmm = |raw: &str| -> bool {
        let mut parts = raw.split(':');
        let Some(h) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
            return false;
        };
        let Some(m) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
            return false;
        };
        parts.next().is_none() && h <= 23 && m <= 59
    };
    if active_start.is_some() != active_end.is_some() {
        return Err(AppError::bad_request("活跃时段需同时填写开始和结束时间（或同时留空表示全天）。"));
    }
    if let (Some(st), Some(ed)) = (&active_start, &active_end) {
        if !parse_hhmm(st) || !parse_hhmm(ed) {
            return Err(AppError::bad_request("活跃时段格式无效，需为 HH:MM（如 09:00 ~ 22:30）。"));
        }
    }

    let slowmode_skip_secs = req.slowmode_skip_secs.unwrap_or(60).min(86_400);
    let max_units = if req.content.kind == "photo" || req.content.kind == "document" {
        1024
    } else {
        4096
    };
    let alt_texts: Vec<String> = req
        .alt_texts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(20)
        .collect();
    for (idx, txt) in alt_texts.iter().enumerate() {
        if txt.encode_utf16().count() > max_units {
            return Err(AppError::bad_request(format!(
                "第 {} 条轮播候选文案超过 {max_units} 字符单位上限。",
                idx + 1
            )));
        }
    }
    let targets: Vec<BroadcastTarget> = req
        .targets
        .into_iter()
        .map(|mut t| {
            if t.topic_id.is_some_and(|v| v <= 0) {
                t.topic_id = None;
            }
            t
        })
        .collect();
    let total = if rounds == 0 {
        targets.len()
    } else {
        targets.len().saturating_mul(rounds as usize)
    };
    let cfg = BroadcastTaskConfig {
        targets,
        content: req.content,
        interval,
        interval_max,
        rounds,
        round_interval,
        auto_leave: req.auto_leave,
        concurrency,
        active_start,
        active_end,
        slowmode_skip_secs,
        shuffle_targets: req.shuffle_targets,
        alt_texts,
        delete_previous: req.delete_previous,
        daily_limit_per_account: req.daily_limit_per_account.min(100_000),
    };
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("群发任务 {}", chrono::Local::now().format("%H:%M:%S")));

    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::Broadcast,
        serde_json::to_value(cfg).unwrap(),
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "创建批量群发",
        "成功",
        &format!("{name}（预计 {total} 项）"),
        &principal.username,
    );
    Ok(Json(task))
}
