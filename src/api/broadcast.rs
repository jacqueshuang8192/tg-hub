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
use crate::telegram::broadcast_ops::{
    apply_message_options, build_formatted_message, forward_message_with_options,
    preload_content_images, resolve_forward_source, send_document_with_cache_opts,
    send_photo_album_with_cache, send_photo_with_cache_opts, send_poll_message,
};
use crate::telegram::group_ops::load_dialog_map;
use crate::telegram::parser::{
    MessageSource, TemplateContext, parse_message_link, render_message_template_for_mode,
    validate_broadcast_content,
};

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
        if field.file_name().is_none() {
            continue;
        }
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
            let _ = std::fs::create_dir_all(&uploads_dir);
            let dest = uploads_dir.join(&fname);
            crate::config::write_private_file_atomic(&dest, &raw)?;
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
        let Some(raw_name_ref) = field.file_name() else {
            continue;
        };
        let raw_name = raw_name_ref.to_string();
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
            crate::config::write_private_file_atomic(&dest, &raw)?;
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
    /// 跨号同群防撞车（同轮同群仅派 1 健康号并按轮次自动轮换）
    #[serde(default)]
    pub dedup_group_across_accounts: bool,
    /// 发后定时自毁秒数（0 表示不自动撤回，上限 86400 秒）
    #[serde(default)]
    pub auto_delete_after_secs: u64,
    /// 单号每日群发上限（0 表示不限制）
    #[serde(default)]
    pub daily_limit_per_account: usize,
    /// 可选 7×24 异常掉号热备替补标签池
    #[serde(default)]
    pub standby_tag: String,
    /// 发送成功后自动置顶该条消息（无权限群自动跳过）
    #[serde(default)]
    pub pin_after_send: bool,
    /// 自动置顶时是否静默置顶（默认 true）
    #[serde(default = "default_pin_silent_req")]
    pub pin_silent: bool,
}

fn default_pin_silent_req() -> bool {
    true
}

/// 解析群发随机发送间隔上限：
/// - 显式传入 `req_interval_max` 时始终采用传入值；
/// - 仅在调用方同时未传 `req_interval` 与 `req_interval_max` 时，才回退继承全局 `settings.send_interval_max`；
/// - 若调用方显式指定固定间隔 `req_interval = Some(x)` 且未填 `req_interval_max`，绝不复活更小的全局默认上限导致误报 400。
pub(crate) fn resolve_broadcast_interval_max(
    req_interval: Option<u64>,
    req_interval_max: Option<u64>,
    default_max: Option<u64>,
) -> Option<u64> {
    if req_interval_max.is_some() {
        req_interval_max
    } else if req_interval.is_none() {
        default_max
    } else {
        None
    }
}

pub async fn create_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateBroadcastReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.targets.is_empty() {
        return Err(AppError::bad_request("请先选择账号与已加入的群组 / 频道。"));
    }
    if req.targets.len() > 10_000 {
        return Err(AppError::bad_request("单次群发任务最多支持 10000 个目标，请分批创建。"));
    }
    let mut seen_targets = std::collections::HashSet::new();
    let targets: Vec<BroadcastTarget> = req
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
                && seen_targets.insert((t.account_id.clone(), t.group_id, t.topic_id))
        })
        .take(10_000)
        .collect();
    if targets.is_empty() {
        return Err(AppError::bad_request("请先选择账号与已加入的群组 / 频道。"));
    }
    let mut seen_acc = std::collections::HashSet::new();
    let target_acc_ids: Vec<String> = targets
        .iter()
        .filter(|t| seen_acc.insert(t.account_id.as_str()))
        .map(|t| t.account_id.clone())
        .collect();
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &target_acc_ids)?;
    validate_broadcast_content(&req.content, true)?;
    crate::config::validate_content_upload_paths(&state.config.uploads_dir(), &req.content)?;
    let settings = state.storage.get_settings()?;
    let interval = req.interval.unwrap_or(settings.send_interval);
    if !(1..=86400).contains(&interval) {
        return Err(AppError::bad_request("发送间隔必须为 1–86400 秒。"));
    }
    let interval_max =
        resolve_broadcast_interval_max(req.interval, req.interval_max, settings.send_interval_max);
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
    // 校验活跃时段格式（必须成对配置或同时留空，且严格匹配 HH:MM ASCII 数字以对齐 scheduler::NaiveTime 解析）
    let parse_hhmm = |raw: &str| -> bool {
        let mut parts = raw.split(':');
        let Some(hs) = parts.next() else {
            return false;
        };
        let Some(ms) = parts.next() else {
            return false;
        };
        if parts.next().is_some()
            || hs.is_empty()
            || ms.is_empty()
            || !hs.bytes().all(|b| b.is_ascii_digit())
            || !ms.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
        chrono::NaiveTime::parse_from_str(raw, "%H:%M").is_ok()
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
    if req.alt_texts.len() > 200 {
        return Err(AppError::bad_request("轮播候选文案单次最多提交 200 条。"));
    }
    let alt_texts: Vec<String> = req
        .alt_texts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(50)
        .collect();
    for (idx, txt) in alt_texts.iter().enumerate() {
        if txt.encode_utf16().count() > max_units {
            return Err(AppError::bad_request(format!(
                "第 {} 条轮播候选文案超过 {max_units} 字符单位上限。",
                idx + 1
            )));
        }
    }
    let total = if rounds == 0 {
        targets.len()
    } else {
        targets.len().saturating_mul(rounds as usize)
    };
    let standby_tag: String = req
        .standby_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .take(40)
        .collect();
    if !standby_tag.is_empty() && !principal.allows_tag(&standby_tag) {
        return Err(AppError::forbidden(format!(
            "当前账号无权绑定未授权的热备标签池「#{standby_tag}」"
        )));
    }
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
        dedup_group_across_accounts: req.dedup_group_across_accounts,
        auto_delete_after_secs: req.auto_delete_after_secs.min(86_400),
        daily_limit_per_account: req.daily_limit_per_account.min(100_000),
        standby_tag,
        pin_after_send: req.pin_after_send,
        pin_silent: req.pin_silent,
    };
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(80).collect::<String>())
        .unwrap_or_else(|| format!("群发任务 {}", chrono::Local::now().format("%H:%M:%S")));

    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::Broadcast,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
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

#[derive(Debug, Deserialize)]
pub struct TestSendBroadcastReq {
    pub account_id: String,
    pub content: BroadcastContent,
    #[serde(default)]
    pub sample_group_title: String,
    #[serde(default)]
    pub sample_name: String,
    #[serde(default)]
    pub sample_username: String,
}

/// 群发/私信发前试投预览：将完整渲染后的文本、配图、视频/PDF 或频道转发消息单次发往所选账号的「收藏夹 (Saved Messages)」，零群组/客户打扰。
pub async fn test_send_to_saved_messages(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<TestSendBroadcastReq>,
) -> AppResult<Json<serde_json::Value>> {
    let acc_id = req.account_id.trim();
    if acc_id.is_empty() {
        return Err(AppError::bad_request("请选择用于接收预览消息的账号"));
    }
    let acc = state
        .storage
        .get_account(acc_id)?
        .ok_or_else(|| AppError::not_found("所选预览账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "所选预览账号已登录失效或疑似冻结，请更换健康账号后重试",
        ));
    }
    validate_broadcast_content(&req.content, true)?;
    crate::config::validate_content_upload_paths(&state.config.uploads_dir(), &req.content)?;

    let settings = state.storage.get_settings()?;
    let preloaded = preload_content_images(&state.config.uploads_dir(), &req.content).await?;
    let lease = match state.tasks.acquire_account_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let client = lease.client();

    let cancel = state.shutdown_cancel.clone();
    let me_step = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
        r = tokio::time::timeout(std::time::Duration::from_secs(15), client.get_me()) => r,
    };
    let me = match me_step {
        Ok(Ok(u)) => u,
        Ok(Err(e)) => {
            let msg = crate::error::safe_invocation_error(&e);
            if crate::error::is_auth_invalid_error(&e) || crate::error::is_account_frozen_error(&e) {
                lease.invalidate().await;
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(AppError::bad_request(msg));
        }
        Err(_) => return Err(AppError::bad_request("读取账号自身会话超时")),
    };
    let me_peer_step = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
        r = tokio::time::timeout(std::time::Duration::from_secs(10), me.to_ref()) => r,
    };
    let me_peer = me_peer_step
        .map_err(|_| AppError::bad_request("定位收藏夹 (Saved Messages) 超时"))?
        .ok()
        .flatten()
        .ok_or_else(|| AppError::bad_request("无法定位该账号的收藏夹 (Saved Messages)"))?;

    let sample_group: String = if req.sample_group_title.trim().is_empty() {
        "测试目标群组".to_string()
    } else {
        req.sample_group_title.trim().chars().take(128).collect()
    };
    let sample_name: String = if req.sample_name.trim().is_empty() {
        "测试客户".to_string()
    } else {
        req.sample_name.trim().chars().take(128).collect()
    };
    let sample_uname: String = if req.sample_username.trim().is_empty() {
        "demo_user".to_string()
    } else {
        req.sample_username
            .trim()
            .trim_start_matches('@')
            .chars()
            .take(64)
            .collect()
    };
    let ctx = TemplateContext {
        name: &sample_name,
        username: &sample_uname,
        group_title: &sample_group,
        keyword: "示例词",
    };
    let parse_mode = req.content.parse_mode.as_str();
    let rendered = if req.content.kind != "forward" {
        render_message_template_for_mode(&req.content.text, &ctx, parse_mode)
    } else {
        String::new()
    };

    let send_res: AppResult<()> = async {
        match req.content.kind.as_str() {
            "text" => {
                if rendered.trim().is_empty() {
                    return Err(AppError::bad_request(
                        "渲染后的试投消息正文为空，请检查文案模板或 Spintax 语法",
                    ));
                }
                let input = apply_message_options(
                    build_formatted_message(&rendered, parse_mode),
                    req.content.no_webpage,
                    req.content.silent,
                );
                let step = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
                    r = tokio::time::timeout(
                        std::time::Duration::from_secs(20),
                        client.send_message(me_peer, input),
                    ) => r,
                };
                step.map_err(|_| AppError::bad_request("试投预览发送超时"))?
                    .map_err(|e| AppError::bad_request(crate::error::safe_invocation_error(&e)))?;
            }
            "photo" => {
                if req.content.send_as_album && preloaded.len() >= 2 {
                    let empty_cache = std::collections::HashMap::new();
                    let step = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
                        r = tokio::time::timeout(
                            std::time::Duration::from_secs(60),
                            send_photo_album_with_cache(
                                client,
                                me_peer,
                                &rendered,
                                parse_mode,
                                &preloaded,
                                &empty_cache,
                                None,
                                req.content.spoiler,
                            ),
                        ) => r,
                    };
                    step.map_err(|_| AppError::bad_request("试投相册组上传超时"))?
                        .map_err(|e| AppError::bad_request(crate::error::safe_invocation_error(&e)))?;
                } else {
                    let (fname, bytes) = preloaded
                        .first()
                        .ok_or_else(|| AppError::bad_request("请先上传至少一张配图"))?;
                    let step = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
                        r = tokio::time::timeout(
                            std::time::Duration::from_secs(45),
                            send_photo_with_cache_opts(
                                client,
                                me_peer,
                                &rendered,
                                parse_mode,
                                fname,
                                bytes,
                                None,
                                None,
                                req.content.no_webpage,
                                req.content.silent,
                                req.content.spoiler,
                            ),
                        ) => r,
                    };
                    step.map_err(|_| AppError::bad_request("试投配图上传超时"))?
                        .map_err(|e| AppError::bad_request(crate::error::safe_invocation_error(&e)))?;
                }
            }
            "document" => {
                let (fname, bytes) = preloaded
                    .first()
                    .ok_or_else(|| AppError::bad_request("请先上传视频或文档附件"))?;
                let step = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
                    r = tokio::time::timeout(
                        std::time::Duration::from_secs(60),
                        send_document_with_cache_opts(
                            client,
                            me_peer,
                            &rendered,
                            parse_mode,
                            fname,
                            bytes,
                            None,
                            None,
                            req.content.no_webpage,
                            req.content.silent,
                            req.content.spoiler,
                        ),
                    ) => r,
                };
                step.map_err(|_| AppError::bad_request("试投附件上传超时"))?
                    .map_err(|e| AppError::bad_request(crate::error::safe_invocation_error(&e)))?;
            }
            "forward" => {
                // 仅私有频道 `/c/<id>/<msg>` 链接需要加载全量对话表；公开用户名频道直接 resolve_username，免去无谓拉取数百对话的开销与限频
                // 显式透传加载失败（如登录失效/冻结/限流/停机），避免静默返回空表造成误报且漏刷新账号状态
                let dialogs = match parse_message_link(&req.content.link) {
                    Ok(MessageSource::ChannelId { .. }) => {
                        load_dialog_map(client, &cancel).await?
                    }
                    _ => std::collections::HashMap::new(),
                };
                let src = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
                    r = resolve_forward_source(client, &req.content.link, &dialogs) => r?,
                };
                let step = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
                    r = tokio::time::timeout(
                        std::time::Duration::from_secs(25),
                        forward_message_with_options(
                            client,
                            me_peer,
                            &src,
                            req.content.drop_author,
                            None,
                            req.content.silent,
                        ),
                    ) => r,
                };
                step.map_err(|_| AppError::bad_request("试投转发超时"))?
                    .map_err(|e| AppError::bad_request(crate::error::safe_invocation_error(&e)))?;
            }
            "poll" => {
                let poll = req
                    .content
                    .poll
                    .as_ref()
                    .ok_or_else(|| AppError::bad_request("缺少投票配置"))?;
                let q = render_message_template_for_mode(&poll.question, &ctx, "plain");
                let opts: Vec<String> = poll
                    .options
                    .iter()
                    .map(|o| render_message_template_for_mode(o, &ctx, "plain").trim().to_string())
                    .filter(|o| !o.is_empty())
                    .take(10)
                    .collect();
                let step = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
                    r = tokio::time::timeout(
                        std::time::Duration::from_secs(20),
                        send_poll_message(
                            client,
                            me_peer,
                            poll,
                            &q,
                            &opts,
                            true,
                            None,
                            req.content.silent,
                            None,
                        ),
                    ) => r,
                };
                step.map_err(|_| AppError::bad_request("试投投票预览超时"))?
                    .map_err(|e| AppError::bad_request(crate::error::safe_invocation_error(&e)))?;
            }
            _ => return Err(AppError::bad_request("不支持的消息内容类型")),
        }
        Ok(())
    }
    .await;
    if let Err(e) = send_res {
        let msg = e.to_string();
        if matches!(
            crate::tasks::classify_runtime_issue_from_note(&msg),
            Some(
                crate::tasks::AccountRuntimeIssue::AuthInvalid
                    | crate::tasks::AccountRuntimeIssue::Frozen
            )
        ) {
            lease.invalidate().await;
        }
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &msg);
        return Err(e);
    }

    state.tasks.append_audit_log(
        &acc.phone,
        "收藏夹试投预览",
        "成功",
        &format!("已向 {} 收藏夹发送 {} 预览消息", acc.display_label(), req.content.kind),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "account_label": acc.display_label(),
        "rendered_preview": rendered,
        "message": format!("已将渲染预览消息发往「{}」的收藏夹 (Saved Messages)，请在 Telegram 中核验排版与附件效果", acc.display_label()),
    })))
}
