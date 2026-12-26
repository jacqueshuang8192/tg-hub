//! 批量资料修改 HTTP 接口（头像上传裁剪、随机用户名生成与预检、应用批量资料修改计划）。

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Extension, Multipart, State};
use base64::Engine;
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{ProfilePlan, TaskKind, UsernameRule};
use crate::tasks::workers::{ProfileEditTaskConfig, UsernameCheckTaskConfig};
use crate::telegram::account_ops::{
    generate_unique_username, process_avatar_square_jpeg, validate_username_rule,
};

/// 上传头像图片：在阻塞线程池中完成居中正方形裁切、JPEG 编码与落盘，避免阻塞 Tokio 异步线程。
pub async fn upload_avatar(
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
            .map_err(|e| AppError::bad_request(format!("读取头像失败: {e}")))?;
        if bytes.is_empty() {
            continue;
        }
        // 单张头像在解码前即限制为 20 MB，避免超大非图文件进入阻塞线程池消耗内存
        if bytes.len() > 20 * 1024 * 1024 {
            return Err(AppError::bad_request("单张头像文件不能超过 20 MB"));
        }
        let uploads_dir = state.config.uploads_dir();
        let raw = bytes.to_vec();
        let (path_str, preview_data_url, size) = tokio::task::spawn_blocking(move || {
            let jpeg = process_avatar_square_jpeg(&raw)?;
            let _ = std::fs::create_dir_all(&uploads_dir);
            let fname = format!("avatar_{}.jpg", uuid::Uuid::new_v4());
            let dest = uploads_dir.join(&fname);
            crate::config::write_private_file_atomic(&dest, &jpeg)?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
            Ok::<_, AppError>((
                dest.to_string_lossy().to_string(),
                format!("data:image/jpeg;base64,{b64}"),
                jpeg.len(),
            ))
        })
        .await
        .map_err(|e| AppError::internal(format!("头像处理线程异常: {e}")))??;
        return Ok(Json(json!({
            "path": path_str,
            "preview_data_url": preview_data_url,
            "size": size
        })));
    }
    Err(AppError::bad_request("请上传 PNG / JPG / WebP 头像图片"))
}

#[derive(Debug, Deserialize)]
pub struct GenerateUsernamesReq {
    pub account_ids: Vec<String>,
    pub rule: UsernameRule,
}

/// 保序去重账号 ID 列表，防止重复提交同一账号触发并发或重复计数。
fn dedup_account_ids(ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 校验 Telegram 用户名格式：5–32 位 ASCII 字母/数字/下划线，必须以字母开头、不能以下划线结尾且不含连续 `__`。
pub(crate) fn is_valid_telegram_username(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if !(5..=32).contains(&bytes.len()) {
        return false;
    }
    if !bytes[0].is_ascii_alphabetic() || bytes[bytes.len() - 1] == b'_' {
        return false;
    }
    if raw.contains("__") || crate::tasks::workers::is_telegram_reserved_path_segment(raw) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

pub async fn generate_usernames(
    Json(req): Json<GenerateUsernamesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.account_ids.len() > 2_000 {
        return Err(AppError::bad_request("单次最多为 2000 个账号批量生成用户名。"));
    }
    let account_ids = dedup_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选账号。"));
    }
    validate_username_rule(&req.rule, account_ids.len())?;
    let mut used = HashSet::new();
    let mut map = HashMap::new();
    for aid in &account_ids {
        let u = generate_unique_username(&req.rule, &mut used)?;
        map.insert(aid.clone(), u);
    }
    Ok(Json(json!({ "candidates": map })))
}

#[derive(Debug, Deserialize)]
pub struct CheckUsernamesReq {
    pub account_ids: Vec<String>,
    pub candidates: HashMap<String, String>,
    pub rule: Option<UsernameRule>,
    pub interval: Option<u64>,
}

pub async fn check_usernames(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CheckUsernamesReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.account_ids.len() > 2_000 {
        return Err(AppError::bad_request("单次最多检测 2000 个账号的用户名。"));
    }
    if req.candidates.len() > 2_000 {
        return Err(AppError::bad_request("候选用户名映射单次最多提交 2000 项。"));
    }
    let account_ids = dedup_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选账号。"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;
    let interval = req.interval.unwrap_or(2);
    if interval > 86_400 {
        return Err(AppError::bad_request("用户名检测间隔不能超过 86400 秒。"));
    }
    if let Some(ref r) = req.rule {
        validate_username_rule(r, account_ids.len())?;
    }
    let count = account_ids.len();
    let allowed_set: HashSet<&str> = account_ids.iter().map(String::as_str).collect();
    let candidates = sanitize_and_validate_profile_usernames(&allowed_set, req.candidates)?;
    if req.rule.is_none() && candidates.len() < account_ids.len() {
        return Err(AppError::bad_request(
            "未提供随机用户名生成规则时，请为所有勾选账号填写有效的候选用户名。",
        ));
    }
    let cfg = UsernameCheckTaskConfig {
        account_ids,
        candidates,
        rule: req.rule,
        interval,
    };
    let name = format!("用户名检测 {}", chrono::Local::now().format("%H:%M:%S"));
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::UsernameCheck,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        count,
    )?;
    state.tasks.append_audit_log(
        "-",
        "创建用户名检测",
        "成功",
        &format!("{name}（共 {count} 个账号）"),
        &principal.username,
    );
    Ok(Json(task))
}

#[derive(Debug, Deserialize)]
pub struct ApplyProfileReq {
    #[serde(default)]
    pub name: Option<String>,
    pub account_ids: Vec<String>,
    pub plan: ProfilePlan,
    pub interval: Option<u64>,
}

/// 裁剪并规范化批量资料修改中的目标用户名映射：
/// - 对键名（account_id）执行 trim，与 `check_usernames` 保持一致并过滤非勾选账号；
/// - 去除前导 `@` 与空白，忽略空值；
/// - 拦截跨账号重复分配同一目标用户名（不区分大小写），提前返回 HTTP 400 避免提交注定冲突的批量任务。
pub(crate) fn sanitize_and_validate_profile_usernames(
    allowed_set: &HashSet<&str>,
    raw: HashMap<String, String>,
) -> AppResult<HashMap<String, String>> {
    let mut cleaned: HashMap<String, String> = raw
        .into_iter()
        .filter_map(|(k, v)| {
            let clean_k = k.trim().to_string();
            if !allowed_set.contains(clean_k.as_str()) {
                return None;
            }
            let clean_v = v.trim().trim_start_matches('@').trim().to_string();
            if clean_v.is_empty() {
                None
            } else {
                Some((clean_k, clean_v))
            }
        })
        .collect();
    let mut keys: Vec<String> = cleaned.keys().cloned().collect();
    keys.sort();
    let mut seen_usernames: HashSet<String> = HashSet::with_capacity(keys.len());
    for k in keys {
        if let Some(v) = cleaned.get(&k) {
            if !is_valid_telegram_username(v) {
                return Err(AppError::bad_request(format!(
                    "目标用户名 @{v} 格式无效（需 5–32 位字母/数字/下划线，字母开头且不能以下划线结尾或含连续下划线）。"
                )));
            }
            let lower = v.to_ascii_lowercase();
            if !seen_usernames.insert(lower) {
                return Err(AppError::bad_request(format!(
                    "多个账号分配了相同的目标用户名 @{v}，请修改后再提交。"
                )));
            }
        }
    }
    cleaned.shrink_to_fit();
    Ok(cleaned)
}

/// 清理多行资料素材池中的纯空白行并做首尾裁剪，避免末尾空行触发「缺少名字」误拦截或污染任务配置。
pub(crate) fn sanitize_profile_plan_pools(plan: &mut ProfilePlan) {
    plan.first_names = plan
        .first_names
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    plan.abouts = plan
        .abouts
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    plan.avatar_paths = plan
        .avatar_paths
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
}

/// 校验规范化后的批量资料修改文本字段（名字/姓氏/简介及多行库长度与必填约束）。
pub(crate) fn validate_profile_plan_text_fields(plan: &ProfilePlan) -> AppResult<()> {
    let has_name_pool = !plan.first_names.is_empty();
    if let Some(ref fnm) = plan.first_name {
        if fnm.chars().any(char::is_control) {
            return Err(AppError::bad_request("名字不能包含换行或控制字符。"));
        }
        let trimmed = fnm.trim();
        if !has_name_pool && trimmed.is_empty() {
            return Err(AppError::bad_request("已勾选姓名，请输入名字或姓名库。"));
        }
        if fnm.chars().count() > 128 {
            return Err(AppError::bad_request("名字长度不能超过 128 字符。"));
        }
    }
    if plan.first_names.iter().any(|s| s.chars().any(|c| c.is_control())) {
        return Err(AppError::bad_request("多行姓名库条目不能包含换行或控制字符。"));
    }
    if plan.first_names.iter().any(|s| {
        let left = s.split_once('|').map(|(l, _)| l).unwrap_or(s.as_str());
        left.trim().is_empty()
            && plan
                .first_name
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
    }) {
        return Err(AppError::bad_request(
            "多行姓名库存在仅含「| 姓氏」而名字为空的条目，请补全名字或填写统一兜底名字。",
        ));
    }
    if plan.last_name.chars().any(char::is_control) {
        return Err(AppError::bad_request("姓氏不能包含换行或控制字符。"));
    }
    if plan.last_name.chars().count() > 128 {
        return Err(AppError::bad_request("姓氏长度不能超过 128 字符。"));
    }
    // 校验统一简介与多行简介池中每一条的长度上限及非法控制字符，避免超长或异常模板入库
    if let Some(ref about) = plan.about {
        if about
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\r')
        {
            return Err(AppError::bad_request("简介不能包含非法控制字符。"));
        }
        if about.chars().count() > 200 {
            return Err(AppError::bad_request(
                "简介模板请控制在合理长度内（渲染后普通号限 70 字，大会员 140 字）。",
            ));
        }
    }
    if plan.abouts.iter().any(|s| {
        s.chars()
            .any(|c| c.is_control() && c != '\n' && c != '\r')
    }) {
        return Err(AppError::bad_request("多行简介库中存在包含非法控制字符的条目，请检查后重试。"));
    }
    if plan.abouts.iter().any(|s| s.chars().count() > 200) {
        return Err(AppError::bad_request(
            "多行简介库中存在超过 200 字的条目，请精简后再提交。",
        ));
    }
    if plan.first_names.iter().any(|s| s.chars().count() > 128) {
        return Err(AppError::bad_request(
            "多行姓名库中存在超过 128 字符的条目，请检查后重试。",
        ));
    }
    Ok(())
}

/// 启动批量资料修改任务，并写入带 RBAC 操作人的审计记录。
pub async fn apply_profile(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ApplyProfileReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.account_ids.len() > 2_000 {
        return Err(AppError::bad_request("单次批量改资料最多支持 2000 个账号。"));
    }
    let account_ids = dedup_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请先导入并勾选账号。"));
    }
    if req.plan.first_names.len() > 2_000 || req.plan.abouts.len() > 2_000 {
        return Err(AppError::bad_request("多行姓名库与简介库单次最多包含 2000 条。"));
    }
    if req.plan.avatar_paths.len() > 500 {
        return Err(AppError::bad_request("批量轮换头像库单次最多包含 500 张图片。"));
    }
    if req.plan.usernames.len() > 2_000 {
        return Err(AppError::bad_request("目标用户名映射单次最多提交 2000 项。"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;
    // 先按已勾选账号集合裁剪并规范化候选用户名（去除前导 @ 与空白），并清理多行素材池中的空白行，
    // 再校验跨号重名及是否至少存在一项有效修改，防止因遗留候选用户名或末尾空行导致误报 400 或空跑。
    let allowed_set: HashSet<&str> = account_ids.iter().map(String::as_str).collect();
    let mut plan = req.plan;
    sanitize_profile_plan_pools(&mut plan);
    plan.usernames = sanitize_and_validate_profile_usernames(&allowed_set, plan.usernames)?;
    let has_name_pool = !plan.first_names.is_empty();
    let has_about_pool = !plan.abouts.is_empty();
    let has_avatar_pool = !plan.avatar_paths.is_empty();
    let has_any = plan.first_name.is_some()
        || has_name_pool
        || plan.about.is_some()
        || has_about_pool
        || plan
            .avatar_path
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        || has_avatar_pool
        || plan.clear_old_avatars
        || !plan.usernames.is_empty();
    if !has_any {
        return Err(AppError::bad_request(
            "请至少勾选一个有效修改项目（若仅修改用户名，请先为当前所选账号生成候选用户名）。",
        ));
    }
    validate_profile_plan_text_fields(&plan)?;
    plan.first_name = plan.first_name.map(|s| s.trim().to_string());
    plan.last_name = plan.last_name.trim().to_string();
    plan.about = plan.about.map(|s| s.trim().to_string());
    crate::config::validate_profile_upload_paths(&state.config.uploads_dir(), &plan)?;

    let settings = state.storage.get_settings()?;
    let interval = req.interval.unwrap_or(settings.account_interval);
    if interval > 86_400 {
        return Err(AppError::bad_request("资料修改间隔不能超过 86400 秒。"));
    }
    let count = account_ids.len();
    let cfg = ProfileEditTaskConfig {
        account_ids,
        plan,
        interval,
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
        .unwrap_or_else(|| format!("批量修改资料 {}", chrono::Local::now().format("%H:%M:%S")));
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::ProfileEdit,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        count,
    )?;
    state.tasks.append_audit_log(
        "-",
        "创建批量修改资料",
        "成功",
        &format!("{name}（共 {count} 个账号）"),
        &principal.username,
    );
    Ok(Json(task))
}

#[derive(Debug, Deserialize)]
pub struct GenerateAiPersonasReq {
    #[serde(default)]
    pub style: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub count: Option<usize>,
    #[serde(default)]
    pub instruction: String,
}

/// 批量生成拟真账号人设池（姓名行 + <=70 字符简介行），可直接一键填充至「批量改资料」。
pub async fn generate_ai_personas_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<GenerateAiPersonasReq>,
) -> AppResult<Json<serde_json::Value>> {
    let count = req.count.unwrap_or(10);
    if !(1..=30).contains(&count) {
        return Err(AppError::bad_request("单次生成人设数量需在 1 ~ 30 之间"));
    }
    if req.style.chars().count() > 80 {
        return Err(AppError::bad_request("人设风格描述不能超过 80 字符"));
    }
    if req.language.chars().count() > 40 {
        return Err(AppError::bad_request("语言风格不能超过 40 字符"));
    }
    if req.instruction.chars().count() > 600 {
        return Err(AppError::bad_request("补充要求不能超过 600 字符"));
    }
    let settings = state.storage.get_settings()?;
    let personas = crate::notify::generate_ai_personas(
        &settings,
        &req.style,
        &req.language,
        count,
        &req.instruction,
    )
    .await?;
    let name_lines: Vec<String> = personas
        .iter()
        .map(|p| {
            if p.last_name.is_empty() {
                p.first_name.clone()
            } else {
                format!("{} | {}", p.first_name, p.last_name)
            }
        })
        .collect();
    let about_lines: Vec<String> = personas
        .iter()
        .map(|p| p.about.clone())
        .filter(|s| !s.is_empty())
        .collect();
    state.tasks.append_audit_log(
        "-",
        "AI 生成账号人设池",
        "成功",
        &format!(
            "生成 {} 组拟真人设（风格={}，语言={}）",
            personas.len(),
            if req.style.trim().is_empty() {
                "默认"
            } else {
                req.style.trim()
            },
            if req.language.trim().is_empty() {
                "默认"
            } else {
                req.language.trim()
            }
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "count": personas.len(),
        "personas": personas,
        "name_lines": name_lines,
        "about_lines": about_lines,
    })))
}
