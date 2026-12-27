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
    preload_content_images, render_poll_solution, render_validated_poll_content,
    resolve_forward_source, send_document_with_cache_opts, send_photo_album_with_cache,
    send_photo_with_cache_opts, send_poll_message,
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
        let display_name = if matches!(clean_name.trim(), "" | "." | "..") {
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
                && t.group_id != i64::MIN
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
    let (active_start, active_end) = crate::api::growth::validate_optional_hhmm_window(
        &req.active_start,
        &req.active_end,
    )?;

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
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.standby_tag.trim().is_empty() && standby_tag.is_empty() {
        return Err(AppError::bad_request(
            "热备替补标签池格式无效（请勿仅包含 # 或控制字符；不启用热备请留空）。",
        ));
    }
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
        .map(|s| {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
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
                                req.content.silent,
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
                let (q, opts) = render_validated_poll_content(poll, &ctx)?;
                let mut effective_poll = poll.clone();
                if effective_poll.quiz {
                    effective_poll.solution = render_poll_solution(poll, &ctx);
                }
                let step = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中止试投预览")),
                    r = tokio::time::timeout(
                        std::time::Duration::from_secs(20),
                        send_poll_message(
                            client,
                            me_peer,
                            &effective_poll,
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

// ============================================================================
// 批量群发起跑前智能健康与禁言/配额/撞车预检（Pre-flight Health Precheck）
// ============================================================================

#[derive(Debug, Default, Deserialize)]
pub struct PrecheckBroadcastReq {
    #[serde(default)]
    pub targets: Vec<BroadcastTarget>,
    #[serde(default)]
    pub dedup_group_across_accounts: bool,
    #[serde(default)]
    pub daily_limit_per_account: Option<usize>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BroadcastPrecheckIssue {
    pub index: usize,
    pub account_id: String,
    pub account_label: String,
    pub group_id: i64,
    pub group_title: String,
    /// `"error"`（必然失败/不可发，建议剔除）| `"warn"`（潜在风险，建议留意）
    pub severity: String,
    /// `"dead_account"` | `"restricted_account"` | `"quota_exhausted"` | `"cannot_post"` | `"not_in_group"` | `"duplicate_group"`
    pub code: String,
    pub reason: String,
}

/// 纯函数/无网络开销：基于本地账号存活态、双向受限态、今日群发配额与群组缓存发言权限对群发目标列表执行秒级预检。
pub fn evaluate_broadcast_precheck(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    targets: &[BroadcastTarget],
    dedup_across_accounts: bool,
    task_daily_limit: usize,
) -> AppResult<serde_json::Value> {
    use std::collections::{HashMap, HashSet};
    let settings = storage.get_settings().unwrap_or_default();
    let now_dt = chrono::Local::now().naive_local();
    let today_str = now_dt.format("%Y-%m-%d").to_string();
    let acc_map: HashMap<String, crate::models::AccountRecord> = storage
        .list_accounts()?
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .map(|a| (a.id.clone(), a))
        .collect();
    let quota_map = storage
        .get_daily_quotas_for_day(&today_str)
        .unwrap_or_default();
    let write_blocks = storage.get_engage_write_blocks();

    let mut group_cache: HashMap<
        String,
        Option<(bool, HashMap<i64, crate::models::JoinedGroupInfo>)>,
    > = HashMap::new();
    let mut seen_group_owners: HashMap<(i64, i32), String> = HashMap::new();
    let mut planned_per_acc: HashMap<String, usize> = HashMap::new();

    let mut issues: Vec<BroadcastPrecheckIssue> = Vec::new();
    let mut blocking_indices: HashSet<usize> = HashSet::new();
    let mut warning_count = 0usize;
    let mut duplicate_collisions = 0usize;

    for (idx, t) in targets.iter().enumerate() {
        let aid = t.account_id.trim();
        let Some(acc) = acc_map.get(aid) else {
            blocking_indices.insert(idx);
            issues.push(BroadcastPrecheckIssue {
                index: idx,
                account_id: aid.to_string(),
                account_label: t.account_label.clone(),
                group_id: t.group_id,
                group_title: t.group_title.clone(),
                severity: "error".into(),
                code: "dead_account".into(),
                reason: "执行账号不存在或无访问权限".into(),
            });
            continue;
        };
        let acc_lbl = acc.display_label();
        if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
            blocking_indices.insert(idx);
            issues.push(BroadcastPrecheckIssue {
                index: idx,
                account_id: acc.id.clone(),
                account_label: acc_lbl,
                group_id: t.group_id,
                group_title: t.group_title.clone(),
                severity: "error".into(),
                code: "dead_account".into(),
                reason: format!("执行账号当前状态为「{}」，无法发送", acc.status),
            });
            continue;
        }

        // 1. 先检查跨模块 7 日「账号 × 群」禁言/封禁账本（优先于配额检查，避免禁言群被误报为配额耗尽或虚耗健康群配额）
        if let Some((_, wb_reason)) = write_blocks.get(&(acc.id.clone(), t.group_id)) {
            blocking_indices.insert(idx);
            issues.push(BroadcastPrecheckIssue {
                index: idx,
                account_id: acc.id.clone(),
                account_label: acc_lbl,
                group_id: t.group_id,
                group_title: t.group_title.clone(),
                severity: "error".into(),
                code: "write_blocked".into(),
                reason: format!("近 7 天记录显示该号在此群被禁言/封禁或无发言权限（{wb_reason}）"),
            });
            continue;
        }

        // 2. 再检查缓存的群组发言权限（禁言群 / 无管理员权限的广播频道）
        let mut not_in_group_warn = false;
        let gmap_opt = group_cache
            .entry(acc.id.clone())
            .or_insert_with(|| {
                storage
                    .get_joined_groups_cache(&acc.id)
                    .ok()
                    .flatten()
                    .map(|(_fetched_at, complete, _note, list)| {
                        (complete, list.into_iter().map(|g| (g.id, g)).collect())
                    })
            });
        if let Some((complete, gmap)) = gmap_opt {
            if let Some(ginfo) = gmap.get(&t.group_id) {
                if !ginfo.can_post {
                    blocking_indices.insert(idx);
                    issues.push(BroadcastPrecheckIssue {
                        index: idx,
                        account_id: acc.id.clone(),
                        account_label: acc_lbl,
                        group_id: t.group_id,
                        group_title: t.group_title.clone(),
                        severity: "error".into(),
                        code: "cannot_post".into(),
                        reason: if ginfo.is_broadcast {
                            "该目标为只读广播频道且当前账号无发帖管理员权限".into()
                        } else {
                            "群组缓存显示该账号在此群无发言权限（全群禁言或被限制发言）".into()
                        },
                    });
                    continue;
                }
            } else if *complete && !gmap.is_empty() {
                not_in_group_warn = true;
            }
        }

        // 3. 识别跨号防撞车跳过场景：开启 `dedup_across_accounts` 且前置健康号已认领该群时，运行期将自动跳过不消耗本号每日配额
        let gkey = (t.group_id, t.topic_id.unwrap_or(0));
        let existing_owner = seen_group_owners.get(&gkey).cloned();
        let skipped_by_cross_dedup = dedup_across_accounts
            && existing_owner
                .as_deref()
                .is_some_and(|owner| owner != acc.id.as_str());

        // 4. 检查单号每日群发安全配额余量（跨号防撞车将自动跳过的冗余项不占用配额）
        if !skipped_by_cross_dedup {
            let eff_limit = crate::models::effective_account_daily_limit(
                task_daily_limit,
                settings.global_daily_broadcast_limit,
                acc,
                &settings,
                now_dt,
            );
            let used_today = quota_map.get(&acc.id).map(|q| q.broadcast_sent).unwrap_or(0);
            let planned = planned_per_acc.entry(acc.id.clone()).or_insert(0);
            if eff_limit > 0 && used_today.saturating_add(*planned) >= eff_limit {
                blocking_indices.insert(idx);
                issues.push(BroadcastPrecheckIssue {
                    index: idx,
                    account_id: acc.id.clone(),
                    account_label: acc_lbl,
                    group_id: t.group_id,
                    group_title: t.group_title.clone(),
                    severity: "error".into(),
                    code: "quota_exhausted".into(),
                    reason: format!(
                        "账号今日群发配额已触顶（已发 {used_today} + 本批已排 {} >= 上限 {eff_limit}）",
                        *planned
                    ),
                });
                continue;
            }
            *planned += 1;
        }

        if not_in_group_warn {
            warning_count += 1;
            issues.push(BroadcastPrecheckIssue {
                index: idx,
                account_id: acc.id.clone(),
                account_label: acc_lbl.clone(),
                group_id: t.group_id,
                group_title: t.group_title.clone(),
                severity: "warn".into(),
                code: "not_in_group".into(),
                reason: "最近一次群组缓存中未找到该群（可能已退群或尚未刷新缓存）".into(),
            });
        }

        if crate::models::is_restricted_account_status(&acc.restriction_status) {
            warning_count += 1;
            issues.push(BroadcastPrecheckIssue {
                index: idx,
                account_id: acc.id.clone(),
                account_label: acc_lbl.clone(),
                group_id: t.group_id,
                group_title: t.group_title.clone(),
                severity: "warn".into(),
                code: "restricted_account".into(),
                reason: format!("账号处于「{}」，陌生群发言可能受阻", acc.restriction_status),
            });
        }

        if let Some(first_owner) = existing_owner {
            if first_owner == acc.id {
                warning_count += 1;
                issues.push(BroadcastPrecheckIssue {
                    index: idx,
                    account_id: acc.id.clone(),
                    account_label: acc_lbl,
                    group_id: t.group_id,
                    group_title: t.group_title.clone(),
                    severity: "warn".into(),
                    code: "duplicate_same_account".into(),
                    reason: "同一账号重复勾选了相同群组，建议去重以免连续重复发言".into(),
                });
            } else if !dedup_across_accounts {
                duplicate_collisions += 1;
                warning_count += 1;
                issues.push(BroadcastPrecheckIssue {
                    index: idx,
                    account_id: acc.id.clone(),
                    account_label: acc_lbl,
                    group_id: t.group_id,
                    group_title: t.group_title.clone(),
                    severity: "warn".into(),
                    code: "duplicate_group".into(),
                    reason: "多个账号同时指向同一群组但未开启「跨号同群防撞车」，存在刷屏风控风险".into(),
                });
            }
        } else {
            seen_group_owners.insert(gkey, acc.id.clone());
        }
    }

    let clean_indices: Vec<usize> = (0..targets.len())
        .filter(|i| !blocking_indices.contains(i))
        .collect();
    Ok(json!({
        "ok": true,
        "total_targets": targets.len(),
        "healthy_ready": clean_indices.len(),
        "blocking_count": blocking_indices.len(),
        "warning_count": warning_count,
        "duplicate_collisions": duplicate_collisions,
        "clean_indices": clean_indices,
        "issues": issues,
    }))
}

/// 批量群发起跑前智能预检接口（`POST /api/broadcast/precheck`）。
pub async fn precheck_broadcast_targets_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<PrecheckBroadcastReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.targets.is_empty() {
        return Err(AppError::bad_request("请先选择至少 1 个群发目标群组"));
    }
    if req.targets.len() > 10_000 {
        return Err(AppError::bad_request("单次预检目标数不能超过 10000 个"));
    }
    let storage = state.storage.clone();
    let dedup_across = req.dedup_group_across_accounts;
    let daily_lim = req.daily_limit_per_account.unwrap_or(0);
    let targets = req.targets;
    let res = tokio::task::spawn_blocking(move || {
        evaluate_broadcast_precheck(&storage, &principal, &targets, dedup_across, daily_lim)
    })
    .await
    .map_err(|e| AppError::internal(format!("群发预检线程异常: {e}")))??;
    Ok(Json(res))
}
