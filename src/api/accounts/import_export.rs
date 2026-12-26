//! 账号批量导入（`.session` + `.json` / `tdata.zip` / Telethon StringSession）与 ZIP 导出接口。

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Write};

use axum::Json;
use axum::extract::{Extension, Multipart, State};
use axum::http::header;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{AccountConnection, AccountRecord, ConnectionMode};
use crate::storage::{now_str, read_zip_entry_limited};
use crate::telegram::proxy::validate_proxy;
use crate::telegram::session::{
    build_account_metadata_json, encode_telethon_string_session, is_tdata_key_data_file,
    parse_tdata_zip, parse_telethon_string_session, pick_deterministic_device_profile,
    read_account_metadata, read_telethon_session, save_raw_telethon_files, session_fingerprint,
};

use super::{
    TDESKTOP_FALLBACK_API_HASH, TDESKTOP_FALLBACK_API_ID, ensure_scoped_tags_retained,
    resolve_managed_session_file,
};

/// 账号标签隔离导入保护：
/// - 未启用标签隔离的主体原样保留初始标签；
/// - 标签隔离主体未填初始标签时，自动归入其首个授权标签，避免刚导入的账号立即从视野消失；
/// - 标签隔离主体显式填写标签时，须至少包含一个授权标签，禁止向未授权分组注入孤立账号。
pub(crate) fn enforce_scoped_import_tags(
    principal: &AuthPrincipal,
    raw_tags: Vec<String>,
) -> AppResult<Vec<String>> {
    if !principal.is_account_scoped() {
        return Ok(raw_tags);
    }
    if raw_tags.is_empty() {
        return Ok(principal
            .first_normalized_allowed_tag()
            .into_iter()
            .collect());
    }
    ensure_scoped_tags_retained(principal, &raw_tags)?;
    Ok(raw_tags)
}

/// 清洗并保序去重导入时附带的初始账号标签（最多 10 个，单个最长 24 字符，自动剥离控制字符）。
pub(crate) fn sanitize_import_tags(raw: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in raw {
        let clean: String = t
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(24)
            .collect::<String>()
            .trim()
            .to_string();
        let norm = clean.to_ascii_lowercase();
        if !clean.is_empty() && seen.insert(norm) {
            out.push(clean);
            if out.len() >= 10 {
                break;
            }
        }
    }
    out
}

/// 解析 multipart 中的 `tags` 字段（兼容 JSON 字符串数组或逗号/空格/换行分隔），拒绝仅含空白/`#`/控制字符的非空输入。
fn parse_import_tags_field(raw: &str) -> AppResult<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(trimmed) {
            if arr.len() > 100 {
                return Err(AppError::bad_request("导入初始标签单次最多提交 100 项"));
            }
            let cleaned = sanitize_import_tags(&arr);
            if !arr.is_empty() && cleaned.is_empty() {
                return Err(AppError::bad_request(
                    "导入初始标签格式无效（请勿仅包含空白、控制字符或 # 符号）",
                ));
            }
            return Ok(cleaned);
        }
    }
    let parts: Vec<String> = trimmed
        .split(|c: char| matches!(c, ',' | '，' | '\n' | '\r' | ';'))
        .map(String::from)
        .collect();
    if parts.len() > 100 {
        return Err(AppError::bad_request("导入初始标签单次最多提交 100 项"));
    }
    let cleaned = sanitize_import_tags(&parts);
    if cleaned.is_empty() {
        return Err(AppError::bad_request(
            "导入初始标签格式无效（请勿仅包含空白、控制字符或 # 符号）",
        ));
    }
    Ok(cleaned)
}

/// 将导入协议号的主干名规范化为安全文件名片段（仅保留 `[A-Za-z0-9_+-]` 并限制最长 64 字符，防止超长文件名触发 `ENAMETOOLONG`）。
pub(crate) fn sanitize_import_stem(stem: &str) -> String {
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "account".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 账号导入汇总结果（新增数、跳过数、错误明细及新增账号列表）。
#[derive(Debug, Serialize)]
pub struct ImportSummary {
    pub added: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
    pub accounts: Vec<AccountRecord>,
    #[serde(default)]
    pub auto_assigned_proxies: usize,
}

/// Multipart 批量导入 `.session` + `.json` 文件对或 `.zip`（含 `tdata`）压缩包。
///
/// 先在异步任务中读取上传流，随后将 ZIP 解压、Telethon/tdata 解析与磁盘落盘全部卸载至 `spawn_blocking` 线程池，并记录 RBAC 审计日志。
/// 进程内敏感字符串包装器：在作用域结束、错误提前返回或 panic 退栈时自动使用 `write_volatile` 清零底层字节，
/// 防止 `tdata` 解密密码、StringSession auth_key 等高敏凭据长期残留在堆内存中。
struct ZeroizingString(String);

impl ZeroizingString {
    fn as_str(&self) -> &str {
        self.0.as_str()
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for ZeroizingString {
    fn drop(&mut self) {
        // SAFETY: 清零为全 0x00（合法 UTF-8），且对象即将销毁不再被读取
        unsafe {
            crate::telegram::account_ops::zeroize_slice(self.0.as_bytes_mut());
        }
    }
}

struct ZeroizingLines(Vec<String>);

impl Drop for ZeroizingLines {
    fn drop(&mut self) {
        for s in &mut self.0 {
            unsafe {
                crate::telegram::account_ops::zeroize_slice(s.as_bytes_mut());
            }
        }
    }
}

pub async fn import_accounts(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    mut multipart: Multipart,
) -> AppResult<Json<ImportSummary>> {
    let mut remark = String::new();
    let mut import_tags: Vec<String> = Vec::new();
    let mut tdata_passcode = ZeroizingString(String::new());
    let mut connection = AccountConnection::default();
    let mut auto_assign_proxy = false;
    let mut raw_uploads: Vec<(String, Vec<u8>)> = Vec::new();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传解析失败: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        if name == "remark" {
            let txt = field
                .text()
                .await
                .map_err(|e| AppError::bad_request(format!("读取账号备注字段失败: {e}")))?;
            remark = txt
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(100)
                .collect::<String>()
                .trim()
                .to_string();
            continue;
        }
        if name == "tags" {
            let txt = field
                .text()
                .await
                .map_err(|e| AppError::bad_request(format!("读取初始标签字段失败: {e}")))?;
            import_tags = parse_import_tags_field(&txt)?;
            continue;
        }
        if name == "passcode" {
            let txt = field
                .text()
                .await
                .map_err(|e| AppError::bad_request(format!("读取 tdata 解密密码字段失败: {e}")))?;
            if txt.len() > 256 {
                let mut oversz = txt;
                unsafe {
                    crate::telegram::account_ops::zeroize_slice(oversz.as_bytes_mut());
                }
                return Err(AppError::bad_request("tdata 解密密码长度不能超过 256 字节"));
            }
            tdata_passcode = ZeroizingString(txt);
            continue;
        }
        if name == "connection" {
            let txt = field
                .text()
                .await
                .map_err(|e| AppError::bad_request(format!("读取账号连接配置失败: {e}")))?;
            if !txt.trim().is_empty() {
                connection = serde_json::from_str::<AccountConnection>(&txt)
                    .map_err(|e| AppError::bad_request(format!("账号连接配置 JSON 格式无效: {e}")))?;
            }
            continue;
        }
        if name == "auto_assign_proxy" {
            let txt = field
                .text()
                .await
                .map_err(|e| AppError::bad_request(format!("读取自动分配代理开关失败: {e}")))?;
            let low = txt.trim().to_ascii_lowercase();
            auto_assign_proxy = matches!(low.as_str(), "1" | "true" | "yes" | "on");
            continue;
        }
        let filename = field
            .file_name()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if filename.is_empty() {
            continue;
        }
        let base_name = std::path::Path::new(&filename)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&filename)
            .to_string();
        if raw_uploads.len() >= 2_000 {
            return Err(AppError::bad_request(
                "单次最多上传 2000 个协议号文件，请分批导入或打包为 ZIP",
            ));
        }
        let data = field
            .bytes()
            .await
            .map_err(|e| AppError::bad_request(format!("读取上传文件失败 ({base_name}): {e}")))?;
        raw_uploads.push((base_name, data.to_vec()));
    }

    if connection.mode == ConnectionMode::Proxy {
        connection.addr = connection.addr.trim().to_string();
        connection.username = connection.username.trim().to_string();
        connection.password_required = false;
        validate_proxy(&crate::models::ProxyConfig {
            proxy_type: connection.proxy_type,
            addr: connection.addr.clone(),
            port: connection.port,
            username: connection.username.clone(),
            password: connection.password.clone(),
        })?;
    }
    let mut import_tags = enforce_scoped_import_tags(&principal, import_tags)?;
    if let Ok(cur_settings) = state.storage.get_settings() {
        let ntag = cur_settings.auto_nurture_tag.trim().trim_start_matches('#').trim();
        if cur_settings.auto_nurture_enabled
            && !ntag.is_empty()
            && principal.allows_tag(ntag)
            && !import_tags.iter().any(|t| t.eq_ignore_ascii_case(ntag))
            && import_tags.len() < 12
        {
            import_tags.push(ntag.to_string());
        }
    }
    super::ensure_no_cross_tenant_tag_tampering(&state.storage, &principal, &[], &import_tags)?;

    let sessions_dir = state.config.sessions_dir();
    let storage = state.storage.clone();
    let tasks = state.tasks.clone();
    let principal_for_scope = principal.clone();

    let summary = tokio::task::spawn_blocking(move || -> AppResult<ImportSummary> {
        // 按 `(来源/目录前缀小写, 小写主干名)` 配对 `.session` 与 `.json`，彻底避免 ZIP 内多子目录同名文件互相覆盖
        let mut stems: HashMap<
            (String, String),
            (Option<(String, Vec<u8>)>, Option<(String, Vec<u8>)>),
        > = HashMap::new();
        let mut tdata_zips: Vec<(String, Vec<u8>)> = Vec::new();
        // 请求级全局配额（跨多 ZIP 累加），防止多小包组合触发 RAM 解压炸弹或 PBKDF2-SHA512 CPU 耗尽
        const MAX_ENTRY_BYTES: u64 = 20 * 1024 * 1024;
        const MAX_TOTAL_UNPACKED_BYTES: u64 = 100 * 1024 * 1024;
        const MAX_TOTAL_IMPORT_STEMS: usize = 2_000;
        const MAX_TOTAL_ZIP_ENTRIES: usize = 50_000;
        let max_tdata_zips: usize = if tdata_passcode.is_empty() { 16 } else { 4 };
        let mut total_unpacked: u64 = 0;
        let mut total_zip_entries: usize = 0;

        for (upload_idx, (base_name, data)) in raw_uploads.into_iter().enumerate() {
            if base_name.to_lowercase().ends_with(".zip") {
                let mut archive = zip::ZipArchive::new(Cursor::new(data.as_slice())).map_err(|e| {
                    AppError::bad_request(format!("解析 ZIP 压缩包失败 ({base_name}): {e}"))
                })?;
                // 扫描目录头单包上限 20,000、跨包累计上限 50,000，阻断多小 ZIP 放大遍历 DoS
                let remaining_entries = MAX_TOTAL_ZIP_ENTRIES.saturating_sub(total_zip_entries);
                if remaining_entries == 0 {
                    return Err(AppError::bad_request(
                        "本次导入所有 ZIP 累计条目数超过 50,000 安全上限，请分批上传",
                    ));
                }
                let max_entries = archive.len().min(20_000).min(remaining_entries);
                total_zip_entries = total_zip_entries.saturating_add(max_entries);
                let mut looks_like_tdata = false;
                for i in 0..max_entries {
                    let entry = match archive.by_index(i) {
                        Ok(e) => e,
                        Err(_) => continue,
                    };
                    if entry.is_dir() {
                        continue;
                    }
                    let raw_name = entry.name().replace('\\', "/");
                    if raw_name.contains("__MACOSX/") {
                        continue;
                    }
                    let (dir_part, entry_base) = match raw_name.rsplit_once('/') {
                        Some((d, f)) => (d.trim_matches('/').to_lowercase(), f.to_string()),
                        None => (String::new(), raw_name.clone()),
                    };
                    if entry_base.is_empty() || entry_base.starts_with("._") {
                        continue;
                    }
                    let lower = entry_base.to_lowercase();
                    if is_tdata_key_data_file(&lower) {
                        looks_like_tdata = true;
                    }
                    if !lower.ends_with(".session") && !lower.ends_with(".json") {
                        continue;
                    }
                    let remaining = MAX_TOTAL_UNPACKED_BYTES.saturating_sub(total_unpacked);
                    let limit = MAX_ENTRY_BYTES.min(remaining);
                    if limit == 0 {
                        return Err(AppError::bad_request(format!(
                            "本次导入累计解压体积超过 100 MB 安全上限（处理至 {base_name}），请分批导入"
                        )));
                    }
                    let buf = read_zip_entry_limited(entry, limit, &entry_base)?;
                    total_unpacked = total_unpacked.saturating_add(buf.len() as u64);
                    let scope = format!("zip:{upload_idx}:{dir_part}");
                    if let Some(stem) = lower.strip_suffix(".session") {
                        let key = (scope, stem.to_string());
                        if !stems.contains_key(&key) && stems.len() >= MAX_TOTAL_IMPORT_STEMS {
                            return Err(AppError::bad_request(
                                "单次导入最多提取 2000 组协议号文件，请分批导入",
                            ));
                        }
                        stems.entry(key).or_default().0 = Some((entry_base, buf));
                    } else if let Some(stem) = lower.strip_suffix(".json") {
                        let key = (scope, stem.to_string());
                        if !stems.contains_key(&key) && stems.len() >= MAX_TOTAL_IMPORT_STEMS {
                            return Err(AppError::bad_request(
                                "单次导入最多提取 2000 组协议号文件，请分批导入",
                            ));
                        }
                        stems.entry(key).or_default().1 = Some((entry_base, buf));
                    }
                }
                // 支持混合 ZIP（同时含 .session/.json 与多个 tdata 目录）：只要检测到 key_datas 即交给多目录 tdata 解析器处理
                if looks_like_tdata {
                    if tdata_zips.len() >= max_tdata_zips {
                        return Err(AppError::bad_request(format!(
                            "单次最多同时导入 {max_tdata_zips} 个 tdata 压缩包，请分批上传"
                        )));
                    }
                    // 将 tdata ZIP 体积计入共享 100 MB 预算，防止多包 tdata 绕过总内存配额
                    let next_total = total_unpacked.saturating_add(data.len() as u64);
                    if next_total > MAX_TOTAL_UNPACKED_BYTES {
                        return Err(AppError::bad_request(format!(
                            "本次导入累计体积超过 100 MB 安全上限（处理至 {base_name}），请分批导入"
                        )));
                    }
                    total_unpacked = next_total;
                    tdata_zips.push((base_name, data));
                }
            } else {
                let lower = base_name.to_lowercase();
                if let Some(stem) = lower.strip_suffix(".session") {
                    let key = ("direct".to_string(), stem.to_string());
                    if !stems.contains_key(&key) && stems.len() >= MAX_TOTAL_IMPORT_STEMS {
                        return Err(AppError::bad_request(
                            "单次导入最多提取 2000 组协议号文件，请分批导入",
                        ));
                    }
                    total_unpacked = total_unpacked.saturating_add(data.len() as u64);
                    if total_unpacked > MAX_TOTAL_UNPACKED_BYTES {
                        return Err(AppError::bad_request(
                            "本次导入累计文件体积超过 100 MB 安全上限，请分批导入",
                        ));
                    }
                    stems.entry(key).or_default().0 = Some((base_name, data));
                } else if let Some(stem) = lower.strip_suffix(".json") {
                    let key = ("direct".to_string(), stem.to_string());
                    if !stems.contains_key(&key) && stems.len() >= MAX_TOTAL_IMPORT_STEMS {
                        return Err(AppError::bad_request(
                            "单次导入最多提取 2000 组协议号文件，请分批导入",
                        ));
                    }
                    total_unpacked = total_unpacked.saturating_add(data.len() as u64);
                    if total_unpacked > MAX_TOTAL_UNPACKED_BYTES {
                        return Err(AppError::bad_request(
                            "本次导入累计文件体积超过 100 MB 安全上限，请分批导入",
                        ));
                    }
                    stems.entry(key).or_default().1 = Some((base_name, data));
                }
            }
        }

        if stems.is_empty() && tdata_zips.is_empty() {
            return Err(AppError::bad_request(
                "请上传 .session（可选配对 .json）账号文件，或包含协议号 / tdata 的 .zip 压缩包",
            ));
        }

        std::fs::create_dir_all(&sessions_dir)?;

        let existing = storage.list_accounts()?;
        // 预先查一次默认 API 凭据（仅从当前主体有权访问的账号配置中读取，防止标签隔离下跨分组泄漏 api_id/api_hash）
        let (fallback_api_id, fallback_api_hash) = existing
            .iter()
            .filter(|a| principal_for_scope.allows_account(a))
            .find_map(|a| {
                read_account_metadata(std::path::Path::new(&a.json_path))
                    .ok()
                    .map(|m| (m.api_id, m.api_hash))
            })
            .unwrap_or((
                TDESKTOP_FALLBACK_API_ID,
                TDESKTOP_FALLBACK_API_HASH.to_string(),
            ));

        let mut existing_fps: HashMap<String, String> = existing
            .iter()
            .map(|a| (a.fingerprint.clone(), a.id.clone()))
            .collect();

        let mut added = 0usize;
        let mut skipped = 0usize;
        let mut errors = Vec::new();
        let mut new_accounts = Vec::new();

        for ((_scope, stem), (sess_opt, json_opt)) in stems {
            let Some((sess_name, sess_bytes)) = sess_opt else {
                let jn = json_opt.map(|(n, _)| n).unwrap_or(stem);
                errors.push(format!("{jn}: 缺少同名 .session 文件"));
                continue;
            };

            let safe_stem = sanitize_import_stem(&stem);
            let uid_short = &uuid::Uuid::new_v4().to_string()[..8];
            let tmp_sess = sessions_dir.join(format!("tmp_{uid_short}_{safe_stem}.session"));
            let tmp_json = sessions_dir.join(format!("tmp_{uid_short}_{safe_stem}.json"));

            if let Err(e) = crate::config::write_private_file(&tmp_sess, &sess_bytes) {
                errors.push(format!("{sess_name}: 写入临时文件失败 ({e})"));
                continue;
            }

            let telethon = match read_telethon_session(&tmp_sess) {
                Ok(t) => t,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp_sess);
                    errors.push(format!("{sess_name}: {e}"));
                    continue;
                }
            };

            // 若未提供同名 .json，自动按 auth_key 分配独立桌面端指纹并回退默认 API 凭据合成标准 .json
            let json_bytes_final = match json_opt {
                Some((_json_name, jb)) => jb,
                None => {
                    let profile = pick_deterministic_device_profile(&telethon.auth_key);
                    let guessed_phone = if stem.chars().all(|c| c.is_ascii_digit() || c == '+')
                        && stem.trim_start_matches('+').len() >= 7
                    {
                        if stem.starts_with('+') {
                            stem.clone()
                        } else {
                            format!("+{stem}")
                        }
                    } else {
                        String::new()
                    };
                    let val = build_account_metadata_json(
                        fallback_api_id,
                        &fallback_api_hash,
                        &guessed_phone,
                        "",
                        "",
                        "",
                        &profile,
                    );
                    match serde_json::to_vec_pretty(&val) {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = std::fs::remove_file(&tmp_sess);
                            errors.push(format!("{sess_name}: 生成账号元数据失败 ({e})"));
                            continue;
                        }
                    }
                }
            };
            if let Err(e) = crate::config::write_private_file(&tmp_json, &json_bytes_final) {
                let _ = std::fs::remove_file(&tmp_sess);
                errors.push(format!("{sess_name}: 写入 JSON 临时文件失败 ({e})"));
                continue;
            }

            let meta = match read_account_metadata(&tmp_json) {
                Ok(m) => m,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp_sess);
                    let _ = std::fs::remove_file(&tmp_json);
                    errors.push(format!("{sess_name}: {e}"));
                    continue;
                }
            };

            let fp = session_fingerprint(&telethon.auth_key);
            if existing_fps.contains_key(&fp) {
                let _ = std::fs::remove_file(&tmp_sess);
                let _ = std::fs::remove_file(&tmp_json);
                skipped += 1;
                continue;
            }

            let final_sess = sessions_dir.join(format!("{safe_stem}_{uid_short}.session"));
            let final_json = sessions_dir.join(format!("{safe_stem}_{uid_short}.json"));
            #[cfg(unix)]
            {
                // 导入的协议号包含 256 字节 auth_key，收紧文件权限至 0600
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp_sess, std::fs::Permissions::from_mode(0o600));
                let _ = std::fs::set_permissions(&tmp_json, std::fs::Permissions::from_mode(0o600));
            }
            if let Err(e) = std::fs::rename(&tmp_sess, &final_sess) {
                let _ = std::fs::remove_file(&tmp_sess);
                let _ = std::fs::remove_file(&tmp_json);
                errors.push(format!("{sess_name}: 保存 .session 文件失败 ({e})"));
                continue;
            }
            if let Err(e) = std::fs::rename(&tmp_json, &final_json) {
                let _ = std::fs::remove_file(&final_sess);
                let _ = std::fs::remove_file(&tmp_json);
                errors.push(format!("{sess_name}: 保存 .json 文件失败 ({e})"));
                continue;
            }

            let clean_meta_phone: String = meta
                .phone
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_string();
            let phone = if !clean_meta_phone.is_empty() {
                if clean_meta_phone.starts_with('+') {
                    clean_meta_phone
                } else {
                    format!("+{clean_meta_phone}")
                }
            } else {
                safe_stem.clone()
            };

            let now = now_str();
            let acc = AccountRecord {
                id: uuid::Uuid::new_v4().to_string(),
                session_path: final_sess.to_string_lossy().to_string(),
                json_path: final_json.to_string_lossy().to_string(),
                phone,
                fingerprint: fp.clone(),
                name: meta.name,
                username: meta.username,
                status: "未检测".into(),
                about: None,
                restriction_status: String::new(),
                restriction_checked_at: String::new(),
                restriction_note: String::new(),
                restriction_raw: String::new(),
                restriction_until: String::new(),
                connection: connection.clone(),
                remark: remark.clone(),
                tags: import_tags.clone(),
                is_master: false,
                created_at: now.clone(),
                updated_at: now,
            };

            if let Err(e) = storage.upsert_account(&acc) {
                let _ = std::fs::remove_file(&final_sess);
                let _ = std::fs::remove_file(&final_json);
                errors.push(format!("{sess_name}: 写入账号库失败 ({e})"));
                continue;
            }
            tasks.emit_account(&acc);
            existing_fps.insert(fp, acc.id.clone());
            new_accounts.push(acc);
            added += 1;
        }

        // 解析上传的 Telegram Desktop `tdata` ZIP 压缩包
        for (zip_name, zip_bytes) in tdata_zips {
            match parse_tdata_zip(&zip_bytes, tdata_passcode.as_str()) {
                Ok(sessions) => {
                    for (i, telethon) in sessions.iter().enumerate() {
                        let fp = session_fingerprint(&telethon.auth_key);
                        if existing_fps.contains_key(&fp) {
                            skipped += 1;
                            continue;
                        }
                        let uid_short = &uuid::Uuid::new_v4().to_string()[..8];
                        let stem = format!("tdata_{uid_short}_{}", i + 1);
                        let phone_label = format!("tdata_{uid_short}");
                        match save_raw_telethon_files(
                            &sessions_dir,
                            &stem,
                            telethon,
                            TDESKTOP_FALLBACK_API_ID,
                            TDESKTOP_FALLBACK_API_HASH,
                            &phone_label,
                            "",
                            "",
                            "",
                        ) {
                            Ok((sess_p, json_p, saved_fp)) => {
                                let now = now_str();
                                let acc = AccountRecord {
                                    id: uuid::Uuid::new_v4().to_string(),
                                    session_path: sess_p.to_string_lossy().to_string(),
                                    json_path: json_p.to_string_lossy().to_string(),
                                    phone: phone_label,
                                    fingerprint: saved_fp.clone(),
                                    name: String::new(),
                                    username: String::new(),
                                    status: "未检测".into(),
                                    about: None,
                                    restriction_status: String::new(),
                                    restriction_checked_at: String::new(),
                                    restriction_note: String::new(),
                                    restriction_raw: String::new(),
                                    restriction_until: String::new(),
                                    connection: connection.clone(),
                                    remark: if remark.is_empty() {
                                        "tdata 导入".into()
                                    } else {
                                        remark.clone()
                                    },
                                    tags: import_tags.clone(),
                                    is_master: false,
                                    created_at: now.clone(),
                                    updated_at: now,
                                };
                                if let Err(e) = storage.upsert_account(&acc) {
                                    let _ = std::fs::remove_file(&sess_p);
                                    let _ = std::fs::remove_file(&json_p);
                                    errors.push(format!("{zip_name}: 写入账号库失败 ({e})"));
                                    continue;
                                }
                                tasks.emit_account(&acc);
                                existing_fps.insert(saved_fp, acc.id.clone());
                                new_accounts.push(acc);
                                added += 1;
                            }
                            Err(e) => errors.push(format!("{zip_name}: {e}")),
                        }
                    }
                }
                Err(e) => errors.push(format!("{zip_name}: {e}")),
            }
        }

        let auto_assigned_proxies = if auto_assign_proxy && !new_accounts.is_empty() {
            crate::api::system::proxies::assign_least_loaded_proxies_sync(
                &storage,
                &tasks,
                &mut new_accounts,
            )
        } else {
            0
        };

        let redacted_accounts = new_accounts
            .into_iter()
            .map(|a| super::redact_account_for_role(a, &principal_for_scope.role))
            .collect();
        Ok(ImportSummary {
            added,
            skipped,
            errors,
            accounts: redacted_accounts,
            auto_assigned_proxies,
        })
    })
    .await
    .map_err(|e| AppError::internal(format!("导入账号工作线程异常: {e}")))??;

    if summary.added > 0 {
        let proxy_note = if summary.auto_assigned_proxies > 0 {
            format!("，自动均衡绑定代理 {} 个", summary.auto_assigned_proxies)
        } else {
            String::new()
        };
        state.tasks.append_audit_log(
            "-",
            "批量导入协议号",
            "成功",
            &format!(
                "新增 {} 个，跳过重复 {} 个，失败 {} 个{proxy_note}",
                summary.added,
                summary.skipped,
                summary.errors.len()
            ),
            &principal.username,
        );
    }

    Ok(Json(summary))
}

#[derive(Debug, Deserialize)]
pub struct ImportStringSessionReq {
    /// One or more Telethon StringSessions (one per line)
    pub sessions_text: String,
    pub api_id: Option<i32>,
    pub api_hash: Option<String>,
    #[serde(default)]
    pub remark: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub connection: Option<AccountConnection>,
    /// 导入完成后自动从持久化代理池按最少绑号 + 低延迟分配健康代理
    #[serde(default)]
    pub auto_assign_proxy: bool,
}

impl Drop for ImportStringSessionReq {
    fn drop(&mut self) {
        unsafe {
            crate::telegram::account_ops::zeroize_slice(self.sessions_text.as_bytes_mut());
        }
    }
}

/// 按行提取粘贴的 Telethon / Pyrogram StringSession 列表（自动剔除 BOM/零宽字符、空白行与 `#`/`//` 注释行）。
pub(crate) fn parse_string_session_lines(raw: &str) -> Vec<String> {
    raw.lines()
        .map(|s| {
            s.trim_matches(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'
                    )
            })
        })
        .filter(|s| !s.is_empty() && !s.starts_with('#') && !s.starts_with("//"))
        .map(String::from)
        .collect()
}

/// 校验 StringSession 导入时可选提交的自定义 `api_id` / `api_hash`：
/// - 两者同时留空或传 0 表示自动继承已有账号凭据或官方桌面端默认值；
/// - 若显式传入非法负数 `api_id`、非 32 位十六进制 `api_hash` 或仅填写其中一项（半截凭据），立即返回 HTTP 400 提示纠错而非静默丢弃。
pub(crate) fn validate_optional_import_api_creds(
    api_id: Option<i32>,
    api_hash: Option<&str>,
) -> AppResult<(i32, String)> {
    if let Some(id) = api_id {
        if id < 0 {
            return Err(AppError::bad_request("自定义 api_id 必须为正整数"));
        }
    }
    let clean_id = api_id.unwrap_or(0);
    let clean_hash = api_hash.unwrap_or("").trim().to_string();
    if !clean_hash.is_empty()
        && (clean_hash.len() != 32 || !clean_hash.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(AppError::bad_request(
            "自定义 api_hash 格式无效（需为 32 位十六进制字符串，或留空使用默认凭据）",
        ));
    }
    if (clean_id > 0) != !clean_hash.is_empty() {
        return Err(AppError::bad_request(
            "自定义 api_id 与 api_hash 必须同时填写，或同时留空使用默认凭据",
        ));
    }
    Ok((clean_id, clean_hash))
}

/// 批量导入 Telethon v1 / Pyrogram v1·v2 StringSession（所有 SQLite 会话落盘卸载至阻塞线程池并记录审计日志）。
pub async fn import_string_sessions(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(mut req): Json<ImportStringSessionReq>,
) -> AppResult<Json<ImportSummary>> {
    if req.sessions_text.len() > 2 * 1024 * 1024 {
        return Err(AppError::bad_request(
            "单次粘贴的 StringSession 文本不能超过 2 MB",
        ));
    }
    let lines = ZeroizingLines(parse_string_session_lines(&req.sessions_text));
    if lines.0.is_empty() {
        return Err(AppError::bad_request(
            "请粘贴至少一条 Telethon 或 Pyrogram StringSession",
        ));
    }
    if lines.0.len() > 2000 {
        return Err(AppError::bad_request("单次最多批量导入 2000 条 StringSession"));
    }

    let mut conn = req.connection.take().unwrap_or_default();
    if conn.mode == ConnectionMode::Proxy {
        conn.addr = conn.addr.trim().to_string();
        conn.username = conn.username.trim().to_string();
        conn.password_required = false;
        validate_proxy(&crate::models::ProxyConfig {
            proxy_type: conn.proxy_type,
            addr: conn.addr.clone(),
            port: conn.port,
            username: conn.username.clone(),
            password: conn.password.clone(),
        })?;
    }

    let (req_api_id, req_api_hash) =
        validate_optional_import_api_creds(req.api_id, req.api_hash.as_deref())?;
    let remark_clean: String = req
        .remark
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect::<String>()
        .trim()
        .to_string();
    if req.tags.len() > 100 {
        return Err(AppError::bad_request("单次导入初始标签不能超过 100 项"));
    }
    let clean_req_tags = sanitize_import_tags(&req.tags);
    if !req.tags.is_empty() && clean_req_tags.is_empty() {
        return Err(AppError::bad_request(
            "导入初始标签格式无效（请勿仅包含空白、控制字符或 # 符号；不打标签请传空数组 []）",
        ));
    }
    let mut import_tags = enforce_scoped_import_tags(&principal, clean_req_tags)?;
    if let Ok(cur_settings) = state.storage.get_settings() {
        let ntag = cur_settings.auto_nurture_tag.trim().trim_start_matches('#').trim();
        if cur_settings.auto_nurture_enabled
            && !ntag.is_empty()
            && principal.allows_tag(ntag)
            && !import_tags.iter().any(|t| t.eq_ignore_ascii_case(ntag))
            && import_tags.len() < 12
        {
            import_tags.push(ntag.to_string());
        }
    }
    super::ensure_no_cross_tenant_tag_tampering(&state.storage, &principal, &[], &import_tags)?;
    let auto_assign_proxy = req.auto_assign_proxy;
    let sessions_dir = state.config.sessions_dir();
    let storage = state.storage.clone();
    let tasks = state.tasks.clone();
    let principal_for_scope = principal.clone();

    let summary = tokio::task::spawn_blocking(move || -> AppResult<ImportSummary> {
        let existing = storage.list_accounts()?;
        let is_valid_hash =
            |h: &str| h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit());
        let (mut api_id, mut api_hash) = (req_api_id, req_api_hash);
        if api_id <= 0 || !is_valid_hash(&api_hash) {
            for acc in existing
                .iter()
                .filter(|a| principal_for_scope.allows_account(a))
            {
                if let Ok(meta) = read_account_metadata(std::path::Path::new(&acc.json_path)) {
                    api_id = meta.api_id;
                    api_hash = meta.api_hash;
                    break;
                }
            }
        }
        if api_id <= 0 || !is_valid_hash(&api_hash) {
            api_id = TDESKTOP_FALLBACK_API_ID;
            api_hash = TDESKTOP_FALLBACK_API_HASH.to_string();
        }

        std::fs::create_dir_all(&sessions_dir)?;

        let mut existing_fps: HashSet<String> =
            existing.into_iter().map(|a| a.fingerprint).collect();

        let mut added = 0usize;
        let mut skipped = 0usize;
        let mut errors = Vec::new();
        let mut new_accounts = Vec::new();

        for (idx, line) in lines.0.iter().enumerate() {
            match parse_telethon_string_session(line) {
                Ok(telethon) => {
                    let fp = session_fingerprint(&telethon.auth_key);
                    if existing_fps.contains(&fp) {
                        skipped += 1;
                        continue;
                    }
                    let uid_short = &uuid::Uuid::new_v4().to_string()[..8];
                    let stem = format!("str_{uid_short}");
                    let phone_label = format!("session_{uid_short}");
                    match save_raw_telethon_files(
                        &sessions_dir,
                        &stem,
                        &telethon,
                        api_id,
                        &api_hash,
                        &phone_label,
                        "",
                        "",
                        "",
                    ) {
                        Ok((sess_p, json_p, saved_fp)) => {
                            let now = now_str();
                            let acc = AccountRecord {
                                id: uuid::Uuid::new_v4().to_string(),
                                session_path: sess_p.to_string_lossy().to_string(),
                                json_path: json_p.to_string_lossy().to_string(),
                                phone: phone_label,
                                fingerprint: saved_fp.clone(),
                                name: String::new(),
                                username: String::new(),
                                status: "未检测".into(),
                                about: None,
                                restriction_status: String::new(),
                                restriction_checked_at: String::new(),
                                restriction_note: String::new(),
                                restriction_raw: String::new(),
                                restriction_until: String::new(),
                                connection: conn.clone(),
                                remark: if remark_clean.is_empty() {
                                    "StringSession".into()
                                } else {
                                    remark_clean.clone()
                                },
                                tags: import_tags.clone(),
                                is_master: false,
                                created_at: now.clone(),
                                updated_at: now,
                            };
                            if let Err(e) = storage.upsert_account(&acc) {
                                let _ = std::fs::remove_file(&sess_p);
                                let _ = std::fs::remove_file(&json_p);
                                errors.push(format!("第 {} 行写入账号库失败: {e}", idx + 1));
                                continue;
                            }
                            tasks.emit_account(&acc);
                            existing_fps.insert(saved_fp);
                            new_accounts.push(acc);
                            added += 1;
                        }
                        Err(e) => errors.push(format!("第 {} 行保存失败: {e}", idx + 1)),
                    }
                }
                Err(e) => errors.push(format!("第 {} 行: {e}", idx + 1)),
            }
        }

        let auto_assigned_proxies = if auto_assign_proxy && !new_accounts.is_empty() {
            crate::api::system::proxies::assign_least_loaded_proxies_sync(
                &storage,
                &tasks,
                &mut new_accounts,
            )
        } else {
            0
        };

        let redacted_accounts = new_accounts
            .into_iter()
            .map(|a| super::redact_account_for_role(a, &principal_for_scope.role))
            .collect();
        Ok(ImportSummary {
            added,
            skipped,
            errors,
            accounts: redacted_accounts,
            auto_assigned_proxies,
        })
    })
    .await
    .map_err(|e| AppError::internal(format!("导入 StringSession 线程异常: {e}")))??;

    if summary.added > 0 {
        let proxy_note = if summary.auto_assigned_proxies > 0 {
            format!("，自动均衡绑定代理 {} 个", summary.auto_assigned_proxies)
        } else {
            String::new()
        };
        state.tasks.append_audit_log(
            "-",
            "导入 StringSession",
            "成功",
            &format!(
                "新增 {} 个，跳过重复 {} 个，失败 {} 个{proxy_note}",
                summary.added,
                summary.skipped,
                summary.errors.len()
            ),
            &principal.username,
        );
    }

    Ok(Json(summary))
}


/// 批量打包导出选中账号（`.session` + `.json`）为 ZIP 下载。
#[derive(Debug, Deserialize)]
pub struct ExportAccountsReq {
    #[serde(default)]
    pub ids: Vec<String>,
}

/// 规范化导出请求中的账号 ID 列表（去除首尾空白并保序去重）。
fn normalize_export_account_ids(raw: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for id in raw {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 当本地 `.json` 元数据文件缺失时，按账号记录合成兼容 Telethon 且含确定性桌面端设备指纹的兜底 `.json`，
/// 避免打包备份静默丢弃仍具效力的 `.session` 密钥或丢失设备指纹字段。
fn synthesize_fallback_account_json(acc: &AccountRecord) -> Vec<u8> {
    let seed = if acc.fingerprint.is_empty() {
        acc.id.as_bytes()
    } else {
        acc.fingerprint.as_bytes()
    };
    let profile = pick_deterministic_device_profile(seed);
    let body = build_account_metadata_json(
        TDESKTOP_FALLBACK_API_ID,
        TDESKTOP_FALLBACK_API_HASH,
        &acc.phone,
        &acc.name,
        "",
        &acc.username,
        &profile,
    );
    serde_json::to_vec_pretty(&body).unwrap_or_else(|_| b"{}".to_vec())
}

/// 将选中（或全部）账号的 `.session` + `.json` 文件打包为 ZIP 下载（磁盘读取与压缩卸载至 `spawn_blocking`）。
pub async fn export_accounts(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ExportAccountsReq>,
) -> AppResult<impl IntoResponse> {
    if req.ids.len() > 5_000 {
        return Err(AppError::bad_request("单次最多导出 5000 个账号"));
    }
    let raw_non_empty = !req.ids.is_empty();
    let ids = normalize_export_account_ids(&req.ids);
    if raw_non_empty && ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的待导出账号 ID"));
    }
    if !ids.is_empty() {
        principal.ensure_account_ids_access(&state.storage, &ids)?;
    }
    let storage = state.storage.clone();
    let principal_for_scope = principal.clone();
    let sessions_dir = state.config.sessions_dir();
    let masters_dir = state.config.manual_masters_dir();

    let (bytes, exported_count) = tokio::task::spawn_blocking(move || -> AppResult<(Vec<u8>, usize)> {
        let all: Vec<AccountRecord> = storage
            .list_accounts()?
            .into_iter()
            .filter(|a| principal_for_scope.allows_account(a))
            .collect();
        let target_accounts: Vec<AccountRecord> = if ids.is_empty() {
            all
        } else {
            let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
            all.into_iter()
                .filter(|a| wanted.contains(a.id.as_str()))
                .collect()
        };

        if target_accounts.is_empty() {
            return Err(AppError::bad_request("没有可导出的账号"));
        }

        let allowed_roots = [sessions_dir.as_path(), masters_dir.as_path()];
        let mut cursor = Cursor::new(Vec::new());
        let mut exported = 0usize;
        {
            let mut zip_writer = zip::ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            let mut used_stems: HashSet<String> = HashSet::new();

            for acc in &target_accounts {
                let Some(sess_path) = resolve_managed_session_file(&allowed_roots, &acc.session_path)
                else {
                    continue;
                };
                let sess_bytes = match std::fs::read(&sess_path) {
                    Ok(b) => b,
                    Err(_) => continue,
                };
                let json_bytes = resolve_managed_session_file(&allowed_roots, &acc.json_path)
                    .and_then(|p| std::fs::read(&p).ok())
                    .unwrap_or_else(|| synthesize_fallback_account_json(acc));
                let base: String = acc
                    .phone
                    .trim_start_matches('+')
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                    .collect();
                let base = if base.is_empty() {
                    acc.id.chars().take(8).collect()
                } else {
                    base
                };
                let mut stem = base.clone();
                let mut n = 2usize;
                while !used_stems.insert(stem.clone()) {
                    stem = format!("{base}_{n}");
                    n += 1;
                }

                zip_writer
                    .start_file(format!("{stem}.session"), opts)
                    .map_err(|e| AppError::internal(format!("打包 .session 失败: {e}")))?;
                zip_writer.write_all(&sess_bytes)?;

                zip_writer
                    .start_file(format!("{stem}.json"), opts)
                    .map_err(|e| AppError::internal(format!("打包 .json 失败: {e}")))?;
                zip_writer.write_all(&json_bytes)?;
                exported += 1;
            }

            if exported == 0 {
                return Err(AppError::bad_request("选中账号的本地 .session / .json 文件不存在"));
            }
            zip_writer
                .finish()
                .map_err(|e| AppError::internal(format!("完成 ZIP 打包失败: {e}")))?;
        }
        Ok((cursor.into_inner(), exported))
    })
    .await
    .map_err(|e| AppError::internal(format!("打包导出协议号线程异常: {e}")))??;

    let filename = format!(
        "tg-accounts-{}.zip",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    );
    state.tasks.append_audit_log(
        "-",
        "导出协议号备份",
        "成功",
        &format!("打包导出 {exported_count} 个账号 → {filename}"),
        &principal.username,
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        bytes,
    ))
}

/// 批量导出选中（或全部）账号为标准 Telethon v1 StringSession（仅超级管理员可用）。
pub async fn export_string_sessions(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ExportAccountsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.ids.len() > 5_000 {
        return Err(AppError::bad_request("单次最多导出 5000 个账号的 StringSession"));
    }
    let raw_non_empty = !req.ids.is_empty();
    let ids = normalize_export_account_ids(&req.ids);
    if raw_non_empty && ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的待导出账号 ID"));
    }
    if !ids.is_empty() {
        principal.ensure_account_ids_access(&state.storage, &ids)?;
    }
    let storage = state.storage.clone();
    let principal_for_scope = principal.clone();
    let sessions_dir = state.config.sessions_dir();
    let masters_dir = state.config.manual_masters_dir();
    let items = tokio::task::spawn_blocking(move || -> AppResult<Vec<serde_json::Value>> {
        let all: Vec<AccountRecord> = storage
            .list_accounts()?
            .into_iter()
            .filter(|a| principal_for_scope.allows_account(a))
            .collect();
        let targets: Vec<AccountRecord> = if ids.is_empty() {
            all
        } else {
            let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
            all.into_iter()
                .filter(|a| wanted.contains(a.id.as_str()))
                .collect()
        };
        if targets.is_empty() {
            return Err(AppError::bad_request("没有可导出的账号"));
        }
        let allowed_roots = [sessions_dir.as_path(), masters_dir.as_path()];
        let mut out = Vec::new();
        for acc in targets {
            let Some(sess_path) = resolve_managed_session_file(&allowed_roots, &acc.session_path)
            else {
                continue;
            };
            let Ok(telethon) = read_telethon_session(&sess_path) else {
                continue;
            };
            let Ok(ss) = encode_telethon_string_session(&telethon) else {
                continue;
            };
            out.push(serde_json::json!({
                "id": acc.id,
                "phone": acc.phone,
                "remark": acc.remark,
                "string_session": ss,
            }));
        }
        if out.is_empty() {
            return Err(AppError::bad_request("选中账号均无法读取有效的本地 .session 文件"));
        }
        Ok(out)
    })
    .await
    .map_err(|e| AppError::internal(format!("导出 StringSession 线程异常: {e}")))??;

    let text = items
        .iter()
        .filter_map(|v| v.get("string_session").and_then(|s| s.as_str()))
        .collect::<Vec<_>>()
        .join("\n");

    state.tasks.append_audit_log(
        "-",
        "导出 StringSession",
        "成功",
        &format!("已导出 {} 条 Telethon v1 StringSession", items.len()),
        &principal.username,
    );

    Ok(Json(serde_json::json!({
        "count": items.len(),
        "items": items,
        "text": text,
    })))
}

