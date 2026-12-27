//! 账号体检、批量代理测速、群组同步、一键静音归档以及活跃设备 / 2FA 安全管理接口。

use std::collections::HashSet;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{AccountRecord, TaskKind};
use crate::storage::now_str;
use crate::tasks::workers::{
    AccountIdsTaskConfig, MuteArchiveTaskConfig, SecurityHardenTaskConfig, WarmupTaskConfig,
};
use crate::telegram::account_ops::{
    clear_account_all_drafts, decline_password_reset, get_twofa_status, kick_account_devices,
    kick_account_web_authorizations, list_account_web_authorizations, list_active_devices,
    set_account_authorization_ttl, update_twofa_password, validate_authorization_ttl_days,
};
use crate::telegram::group_ops::fetch_joined_groups;
use crate::telegram::proxy::{
    resolve_account_proxy, test_direct_connectivity, test_proxy_connectivity,
};

/// 批量账号体检/操作请求体。
#[derive(Debug, Deserialize)]
pub struct AccountIdsReq {
    pub account_ids: Vec<String>,
    pub interval: Option<u64>,
    pub concurrency: Option<usize>,
}

/// 保序去重账号 ID 列表，防止重复提交同一账号触发并发双连（`AUTH_KEY_DUPLICATED`）或重复计数。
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

pub async fn start_login_check(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<AccountIdsReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次登录检测最多支持 5000 个账号。"));
    }
    let account_ids = dedup_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选账号。"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;
    let settings = state.storage.get_settings()?;
    let interval = req.interval.unwrap_or(settings.account_interval);
    if interval > 86_400 {
        return Err(AppError::bad_request("检测间隔不能超过 86400 秒。"));
    }
    let total = account_ids.len();
    let cfg = AccountIdsTaskConfig {
        account_ids,
        interval,
        concurrency: req.concurrency.unwrap_or(1).clamp(1, 5),
    };
    let name = format!(
        "登录检测 {}",
        chrono::Local::now().format("%H:%M:%S")
    );
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::LoginCheck,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "启动登录检测",
        "成功",
        &format!("{name}（共 {total} 个账号）"),
        &principal.username,
    );
    Ok(Json(task))
}

pub async fn start_restriction_check(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<AccountIdsReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次双向检测最多支持 5000 个账号。"));
    }
    let account_ids = dedup_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选账号。"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;
    let settings = state.storage.get_settings()?;
    let interval = req.interval.unwrap_or(settings.account_interval);
    if interval > 86_400 {
        return Err(AppError::bad_request("检测间隔不能超过 86400 秒。"));
    }
    let total = account_ids.len();
    let cfg = AccountIdsTaskConfig {
        account_ids,
        interval,
        concurrency: req.concurrency.unwrap_or(1).clamp(1, 5),
    };
    let name = format!(
        "双向检测 {}",
        chrono::Local::now().format("%H:%M:%S")
    );
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::RestrictionCheck,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "启动双向检测",
        "成功",
        &format!("{name}（共 {total} 个账号）"),
        &principal.username,
    );
    Ok(Json(task))
}

/// 读取指定账号近 7 日因禁言/拒发被自动记入跳过账本的群组映射（`group_id -> reason`）。
pub(crate) fn account_write_blocks_map(
    storage: &crate::storage::Storage,
    account_id: &str,
) -> std::collections::HashMap<String, String> {
    storage
        .get_engage_write_blocks()
        .into_iter()
        .filter(|((aid, _), _)| aid == account_id)
        .map(|((_, gid), (_, reason))| (gid.to_string(), reason))
        .collect()
}

/// 读取账号已加入群组缓存（若无缓存可调用 POST 刷新接口从 Telegram 实时拉取）。
pub async fn get_joined_groups(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(&id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let write_blocks = account_write_blocks_map(&state.storage, &acc.id);
    let cached = state.storage.get_joined_groups_cache(&id)?;
    match cached {
        Some((fetched_at, complete, note, groups)) => Ok(Json(json!({
            "cached": true,
            "fetched_at": fetched_at,
            "complete": complete,
            "note": note,
            "groups": groups,
            "write_blocks": write_blocks
        }))),
        None => Ok(Json(json!({
            "cached": false,
            "fetched_at": "",
            "complete": false,
            "note": "尚未读取，请点击刷新群组/频道",
            "groups": [],
            "write_blocks": write_blocks
        }))),
    }
}

/// 安全保存已加群实时刷新结果：
/// - 完整拉取（`complete == true`）直接覆写缓存并返回最新列表；
/// - 若拉取中途超时/中断（`complete == false`）且本地已有非空完整缓存，保护原完整缓存不被残缺列表覆写，
///   返回原完整群列表并附加提示说明；
/// - 若此前无完整缓存且本次拉到非空子集，则先暂存本次子集。
pub(crate) fn save_joined_groups_preserving_complete(
    storage: &crate::storage::Storage,
    account_id: &str,
    complete: bool,
    note: &str,
    groups: Vec<crate::models::JoinedGroupInfo>,
) -> AppResult<(bool, String, Vec<crate::models::JoinedGroupInfo>)> {
    if complete {
        storage.save_joined_groups(account_id, true, note, &groups)?;
        return Ok((true, note.to_string(), groups));
    }
    if let Some((_, prev_complete, _, prev_groups)) = storage.get_joined_groups_cache(account_id)? {
        if prev_complete && !prev_groups.is_empty() {
            let preserved_note = format!(
                "{note}（拉取不完整，本次仅读到 {} 个，已保留原有 {} 个群组的完整缓存）",
                groups.len(),
                prev_groups.len()
            );
            return Ok((false, preserved_note, prev_groups));
        }
    }
    if !groups.is_empty() {
        storage.save_joined_groups(account_id, false, note, &groups)?;
    }
    Ok((false, note.to_string(), groups))
}

pub async fn refresh_joined_groups(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(&id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let settings = state.storage.get_settings()?;
    let cancel = state.shutdown_cancel.clone();
    let (complete, note, groups) =
        match fetch_joined_groups(&acc, &settings, &state.history_pool, &cancel).await {
            Ok(v) => v,
            Err(e) => {
                let msg = e.to_string();
                state.tasks.record_account_runtime_issue_from_note(&acc.id, &msg);
                return Err(e);
            }
        };
    let (saved_complete, final_note, final_groups) =
        save_joined_groups_preserving_complete(&state.storage, &acc.id, complete, &note, groups)?;
    let write_blocks = account_write_blocks_map(&state.storage, &acc.id);
    Ok(Json(json!({
        "cached": true,
        "fetched_at": now_str(),
        "complete": saved_complete,
        "note": final_note,
        "groups": final_groups,
        "write_blocks": write_blocks
    })))
}

#[derive(Debug, Deserialize)]
pub struct MuteArchiveReq {
    pub exclusions: Option<Vec<String>>,
    #[serde(default)]
    pub save_exclusions: bool,
}

pub async fn start_mute_archive(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<MuteArchiveReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    let acc = state
        .storage
        .get_account(&id)?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let mut settings = state.storage.get_settings()?;
    let exclusions: Vec<String> = match req.exclusions {
        Some(raw) => {
            if raw.len() > 2_000 {
                return Err(AppError::bad_request("静音归档白名单单次最多提交 2000 条记录"));
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for item in raw {
                let clean: String = item
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(100)
                    .collect::<String>()
                    .trim()
                    .to_string();
                if !clean.is_empty() && seen.insert(clean.to_lowercase()) {
                    out.push(clean);
                    if out.len() >= 500 {
                        break;
                    }
                }
            }
            out
        }
        None => settings.archive_exclusions.clone(),
    };
    if req.save_exclusions {
        if principal.role != "admin" {
            return Err(AppError::forbidden(
                "仅超级管理员可修改全局默认归档白名单；普通运营可直接勾选本次生效",
            ));
        }
        settings.archive_exclusions = exclusions.clone();
        state.storage.save_settings(&settings)?;
    }

    let cfg = MuteArchiveTaskConfig {
        account_id: acc.id.clone(),
        account_ids: Vec::new(),
        exclusions,
        concurrency: 1,
    };
    let name = format!(
        "静音归档 · {} · {}",
        acc.display_label(),
        chrono::Local::now().format("%H:%M:%S")
    );
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::MuteArchive,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        0,
    )?;
    state.tasks.append_audit_log(
        &acc.phone,
        "启动静音归档",
        "成功",
        &name,
        &principal.username,
    );
    Ok(Json(task))
}

#[derive(Debug, Deserialize)]
pub struct BatchMuteArchiveReq {
    pub account_ids: Vec<String>,
    pub exclusions: Option<Vec<String>>,
    #[serde(default)]
    pub save_exclusions: bool,
    #[serde(default = "default_batch_mute_conc")]
    pub concurrency: usize,
}

fn default_batch_mute_conc() -> usize {
    2
}

/// 多账号一键批量静音并归档：对勾选的多个账号并发执行非白名单对话静音归档（支持断点续跑与标签隔离校验）。
pub async fn start_batch_mute_archive(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchMuteArchiveReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.account_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要静音归档的账号"));
    }
    if req.account_ids.len() > 2_000 {
        return Err(AppError::bad_request("单次批量静音归档最多选择 2000 个账号"));
    }
    let mut seen_ids = HashSet::new();
    let mut account_ids = Vec::with_capacity(req.account_ids.len());
    for raw in req.account_ids {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen_ids.insert(trimmed.to_string()) {
            account_ids.push(trimmed.to_string());
        }
    }
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的账号 ID"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;

    let mut settings = state.storage.get_settings()?;
    let exclusions: Vec<String> = match req.exclusions {
        Some(raw) => {
            if raw.len() > 2_000 {
                return Err(AppError::bad_request("静音归档白名单单次最多提交 2000 条记录"));
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for item in raw {
                let clean: String = item
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(100)
                    .collect::<String>()
                    .trim()
                    .to_string();
                if !clean.is_empty() && seen.insert(clean.to_lowercase()) {
                    out.push(clean);
                    if out.len() >= 500 {
                        break;
                    }
                }
            }
            out
        }
        None => settings.archive_exclusions.clone(),
    };
    if req.save_exclusions {
        if principal.role != "admin" {
            return Err(AppError::forbidden(
                "仅超级管理员可修改全局默认归档白名单；普通运营可直接提交本次生效",
            ));
        }
        settings.archive_exclusions = exclusions.clone();
        state.storage.save_settings(&settings)?;
    }

    let total = account_ids.len();
    let concurrency = req.concurrency.clamp(1, 3);
    let cfg = MuteArchiveTaskConfig {
        account_id: account_ids[0].clone(),
        account_ids,
        exclusions,
        concurrency,
    };
    let name = format!(
        "批量静音归档 ({total}号) · {}",
        chrono::Local::now().format("%H:%M:%S")
    );
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::MuteArchive,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "启动批量静音归档",
        "成功",
        &format!("{name}（并发 {concurrency}）"),
        &principal.username,
    );
    Ok(Json(task))
}

// ---------- Batch Proxy Speed Test, Batch Group Refresh, Active Devices & 2FA ----------

/// 持有并发批处理子任务句柄并在 HTTP 请求断开或提前返回时自动中止全部剩余句柄，杜绝孤儿探测堆积。
struct BatchHandlesOnDrop<T>(Vec<tokio::task::JoinHandle<T>>);

impl<T> Drop for BatchHandlesOnDrop<T> {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

pub async fn batch_test_proxy(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<AccountIdsReq>,
) -> AppResult<Json<serde_json::Value>> {
    const MAX_SYNC_BATCH_ACCOUNTS: usize = 200;
    if req.account_ids.len() > MAX_SYNC_BATCH_ACCOUNTS {
        return Err(AppError::bad_request(format!(
            "单次同步批量测速最多支持 {MAX_SYNC_BATCH_ACCOUNTS} 个账号，请分批勾选或在任务面板执行"
        )));
    }
    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let deduped_ids = dedup_account_ids(&req.account_ids);
    if !req.account_ids.is_empty() && deduped_ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的账号 ID"));
    }
    let (settings, target_accounts) =
        tokio::task::spawn_blocking(move || -> AppResult<(crate::models::AppSettings, Vec<AccountRecord>)> {
            let settings = storage.get_settings()?;
            let accounts: Vec<AccountRecord> = if deduped_ids.is_empty() {
                storage
                    .list_accounts()?
                    .into_iter()
                    .filter(|a| principal_b.allows_account(a))
                    .collect()
            } else {
                principal_b.ensure_account_ids_access(&storage, &deduped_ids)?;
                let mut out = Vec::with_capacity(deduped_ids.len());
                for id in &deduped_ids {
                    if let Some(a) = storage.get_account(id)? {
                        out.push(a);
                    }
                }
                out
            };
            if accounts.len() > MAX_SYNC_BATCH_ACCOUNTS {
                return Err(AppError::bad_request(format!(
                    "单次同步批量测速最多支持 {MAX_SYNC_BATCH_ACCOUNTS} 个账号（当前命中 {} 个），请勾选子集分批测试",
                    accounts.len()
                )));
            }
            Ok((settings, accounts))
        })
        .await
        .map_err(|e| AppError::internal(format!("加载批量测速账号线程异常: {e}")))??;
    if target_accounts.is_empty() {
        return Err(AppError::bad_request("没有可测速的账号"));
    }

    let sem = Arc::new(Semaphore::new(6));
    let mut handles = BatchHandlesOnDrop(Vec::with_capacity(target_accounts.len()));
    for acc in target_accounts {
        let sem = Arc::clone(&sem);
        let settings_clone = settings.clone();
        let cancel = state.shutdown_cancel.clone();
        handles.0.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                p = sem.acquire_owned() => p.ok()?,
            };
            let conn_label = acc.connection.label();
            let res = match resolve_account_proxy(&acc.connection, &settings_clone) {
                Ok(Some(cfg)) => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return None,
                    r = test_proxy_connectivity(&cfg) => r,
                },
                Ok(None) => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return None,
                    r = test_direct_connectivity() => r,
                },
                Err(e) => crate::telegram::proxy::ProxyTestResult {
                    ok: false,
                    latency_ms: 0,
                    target: "Telegram DC2".into(),
                    message: e.to_string(),
                },
            };
            Some(json!({
                "account_id": acc.id,
                "phone": acc.phone,
                "label": acc.display_label(),
                "connection": conn_label,
                "ok": res.ok,
                "latency_ms": res.latency_ms,
                "message": res.message,
            }))
        }));
    }

    // 逐个 pop 并响应 shutdown_cancel，确保请求断开或停机退出时 BatchHandlesOnDrop 仍持有其余句柄并可靠 abort
    let mut results = Vec::new();
    while let Some(h) = handles.0.pop() {
        let joined = tokio::select! {
            biased;
            _ = state.shutdown_cancel.cancelled() => break,
            r = h => r,
        };
        if let Ok(Some(item)) = joined {
            results.push(item);
        }
    }
    drop(handles);
    let ok_count = results
        .iter()
        .filter(|r| r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    let total = results.len();
    let fail_count = total.saturating_sub(ok_count);
    if total > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量代理测速",
            "成功",
            &format!("已测速 {total} 个账号（可用 {ok_count} / 失败 {fail_count}）"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "total": total,
        "ok_count": ok_count,
        "fail_count": fail_count,
        "results": results,
    })))
}

pub async fn batch_refresh_groups(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<AccountIdsReq>,
) -> AppResult<Json<serde_json::Value>> {
    const MAX_SYNC_REFRESH_ACCOUNTS: usize = 200;
    if req.account_ids.len() > MAX_SYNC_REFRESH_ACCOUNTS {
        return Err(AppError::bad_request(format!(
            "单次同步批量刷新群组最多支持 {MAX_SYNC_REFRESH_ACCOUNTS} 个账号，请分批勾选或改用后台「同步群组」任务"
        )));
    }
    let deduped_ids = dedup_account_ids(&req.account_ids);
    if !req.account_ids.is_empty() && deduped_ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的账号 ID"));
    }
    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let (settings, target_accounts, skipped_unavailable) = tokio::task::spawn_blocking(
        move || -> AppResult<(crate::models::AppSettings, Vec<AccountRecord>, usize)> {
            let settings = storage.get_settings()?;
            let mut skipped = 0usize;
            let accounts: Vec<AccountRecord> = if deduped_ids.is_empty() {
                let mut out = Vec::new();
                for a in storage.list_accounts()? {
                    if !principal_b.allows_account(&a) {
                        continue;
                    }
                    if matches!(a.status.as_str(), "登录失效" | "疑似冻结") {
                        skipped += 1;
                        continue;
                    }
                    out.push(a);
                }
                out
            } else {
                principal_b.ensure_account_ids_access(&storage, &deduped_ids)?;
                let mut out = Vec::with_capacity(deduped_ids.len());
                for id in &deduped_ids {
                    if let Some(a) = storage.get_account(id)? {
                        out.push(a);
                    }
                }
                out
            };
            if accounts.len() > MAX_SYNC_REFRESH_ACCOUNTS {
                return Err(AppError::bad_request(format!(
                    "单次同步批量刷新群组最多支持 {MAX_SYNC_REFRESH_ACCOUNTS} 个账号（当前命中 {} 个），请勾选子集分批刷新或改用后台同步任务",
                    accounts.len()
                )));
            }
            Ok((settings, accounts, skipped))
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("加载群组同步账号线程异常: {e}")))??;
    if target_accounts.is_empty() {
        return Err(AppError::bad_request(if skipped_unavailable > 0 {
            "当前没有健康的账号可同步群组（已自动跳过登录失效与疑似冻结账号）"
        } else {
            "没有可刷新群组的账号"
        }));
    }

    let sem = Arc::new(Semaphore::new(3));
    let mut handles = BatchHandlesOnDrop(Vec::with_capacity(target_accounts.len()));
    for acc in target_accounts {
        let sem = Arc::clone(&sem);
        let settings_clone = settings.clone();
        let storage = Arc::clone(&state.storage);
        let history_pool = Arc::clone(&state.history_pool);
        let tasks = Arc::clone(&state.tasks);
        let cancel = state.shutdown_cancel.clone();
        handles.0.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                p = sem.acquire_owned() => p.ok()?,
            };
            if cancel.is_cancelled() {
                return None;
            }
            match fetch_joined_groups(&acc, &settings_clone, &history_pool, &cancel).await {
                Ok((complete, note, groups)) => {
                    let acc_id_save = acc.id.clone();
                    let note_save = note.clone();
                    let storage_save = Arc::clone(&storage);
                    let save_res = tokio::task::spawn_blocking(move || {
                        save_joined_groups_preserving_complete(
                            &storage_save,
                            &acc_id_save,
                            complete,
                            &note_save,
                            groups,
                        )
                    })
                    .await;
                    match save_res {
                        Ok(Ok((saved_complete, final_note, final_groups))) => {
                            let write_blocks = account_write_blocks_map(&storage, &acc.id);
                            Some(json!({
                                "account_id": acc.id,
                                "ok": saved_complete,
                                "count": final_groups.len(),
                                "fetched_at": now_str(),
                                "complete": saved_complete,
                                "note": final_note,
                                "groups": final_groups,
                                "write_blocks": write_blocks,
                            }))
                        }
                        Ok(Err(e)) => Some(json!({
                            "account_id": acc.id,
                            "ok": false,
                            "count": 0,
                            "note": format!("写入已加群缓存失败: {e}"),
                            "groups": [],
                        })),
                        Err(e) => Some(json!({
                            "account_id": acc.id,
                            "ok": false,
                            "count": 0,
                            "note": format!("保存已加群缓存线程异常: {e}"),
                            "groups": [],
                        })),
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    tasks.record_account_runtime_issue_from_note(&acc.id, &msg);
                    Some(json!({
                        "account_id": acc.id,
                        "ok": false,
                        "count": 0,
                        "note": msg,
                        "groups": [],
                    }))
                }
            }
        }));
    }

    // 逐个 pop 并响应 shutdown_cancel，确保客户端断开或停机退出时立即 abort 其余同步任务
    let mut results = Vec::new();
    while let Some(h) = handles.0.pop() {
        let joined = tokio::select! {
            biased;
            _ = state.shutdown_cancel.cancelled() => break,
            r = h => r,
        };
        if let Ok(Some(item)) = joined {
            results.push(item);
        }
    }
    drop(handles);
    let ok_count = results
        .iter()
        .filter(|r| r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    if !results.is_empty() {
        state.tasks.append_audit_log(
            "-",
            "批量同步群缓存",
            "成功",
            &format!(
                "已同步 {ok_count} / {} 个账号的已加群缓存{}",
                results.len(),
                if skipped_unavailable > 0 {
                    format!("（自动跳过 {skipped_unavailable} 个失效/冻结号）")
                } else {
                    String::new()
                }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "results": results,
        "skipped_unavailable": skipped_unavailable,
    })))
}

pub async fn list_devices(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法读取登录设备列表",
        ));
    }
    let settings = state.storage.get_settings()?;
    let snap = match list_active_devices(&acc, &settings, &state.history_pool).await {
        Ok(d) => d,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    Ok(Json(json!({
        "devices": snap.devices,
        "authorization_ttl_days": snap.authorization_ttl_days,
    })))
}

#[derive(Debug, Deserialize)]
pub struct KickDeviceReq {
    /// Specific device hash string, or None/empty to kick ALL other devices
    pub hash: Option<String>,
}

/// 校验并解析待踢出设备的 Telegram Authorization Hash：
/// - `None` 或 `Some("")` 表示踢出全部其他设备（返回 `Ok(None)`）；
/// - 仅含空白字符、非合法 `i64` 或为 `0`（当前会话标识）时直接返回 HTTP 400，避免误触发全设备强制下线。
pub(crate) fn parse_kick_device_hash(raw: Option<&str>) -> AppResult<Option<i64>> {
    let Some(s) = raw else {
        return Ok(None);
    };
    if s.is_empty() {
        return Ok(None);
    }
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("无效的设备 Hash（不能为空白字符）"));
    }
    let parsed: i64 = trimmed
        .parse()
        .map_err(|_| AppError::bad_request("无效的设备 Hash"))?;
    if parsed == 0 {
        return Err(AppError::bad_request("不能踢出当前会话设备（Hash 不能为 0）"));
    }
    Ok(Some(parsed))
}

pub async fn kick_devices(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<KickDeviceReq>,
) -> AppResult<Json<serde_json::Value>> {
    let parsed_hash = parse_kick_device_hash(req.hash.as_deref())?;
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法踢出登录设备",
        ));
    }
    let settings = state.storage.get_settings()?;
    let normalized_hash = parsed_hash.map(|h| h.to_string());
    if let Err(e) =
        kick_account_devices(&acc, &settings, &state.history_pool, normalized_hash.as_deref()).await
    {
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
        return Err(e);
    }
    let note = if parsed_hash.is_some() {
        "已踢出指定登录设备"
    } else {
        "已踢出全部其他登录设备"
    };
    state
        .tasks
        .append_audit_log(&acc.phone, "设备安全管理", "成功", note, &principal.username);
    Ok(Json(json!({ "ok": true, "message": note })))
}

#[derive(Debug, Deserialize)]
pub struct SetAuthTtlReq {
    pub ttl_days: i32,
}

/// 修改当前账号不活跃设备会话自动下线天数（`POST /api/accounts/{id}/devices/ttl`，7–365 天，仅管理员）。
pub async fn set_device_ttl(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<SetAuthTtlReq>,
) -> AppResult<Json<serde_json::Value>> {
    let valid_days = validate_authorization_ttl_days(req.ttl_days)?;
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法修改会话自动下线周期",
        ));
    }
    let settings = state.storage.get_settings()?;
    if let Err(e) =
        set_account_authorization_ttl(&acc, &settings, &state.history_pool, valid_days).await
    {
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
        return Err(e);
    }
    let msg = format!("已将不活跃会话自动下线周期设为 {valid_days} 天");
    state
        .tasks
        .append_audit_log(&acc.phone, "设备安全管理", "成功", &msg, &principal.username);
    Ok(Json(json!({
        "ok": true,
        "authorization_ttl_days": valid_days,
        "message": msg,
    })))
}

/// 列出当前账号通过 Telegram Login 授权登录的全部第三方网站（`GET /api/accounts/{id}/web-sessions`，仅管理员）。
pub async fn list_web_sessions(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法读取网站授权列表",
        ));
    }
    let settings = state.storage.get_settings()?;
    let items = match list_account_web_authorizations(&acc, &settings, &state.history_pool).await {
        Ok(v) => v,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    Ok(Json(json!({ "web_sessions": items })))
}

/// 断开单个或全部第三方网站 Telegram Login 授权会话（`POST /api/accounts/{id}/web-sessions/kick`，仅管理员）。
pub async fn kick_web_sessions(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<KickDeviceReq>,
) -> AppResult<Json<serde_json::Value>> {
    let parsed_hash = parse_kick_device_hash(req.hash.as_deref())?;
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法断开网站授权会话",
        ));
    }
    let settings = state.storage.get_settings()?;
    let normalized_hash = parsed_hash.map(|h| h.to_string());
    if let Err(e) = kick_account_web_authorizations(
        &acc,
        &settings,
        &state.history_pool,
        normalized_hash.as_deref(),
    )
    .await
    {
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
        return Err(e);
    }
    let note = if parsed_hash.is_some() {
        "已断开指定第三方网站授权会话"
    } else {
        "已断开全部第三方网站授权会话"
    };
    state
        .tasks
        .append_audit_log(&acc.phone, "网站授权审计", "成功", note, &principal.username);
    Ok(Json(json!({ "ok": true, "message": note })))
}

pub async fn get_twofa(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<crate::models::TwoFaStatus>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法读取 2FA 状态",
        ));
    }
    let settings = state.storage.get_settings()?;
    let st = match get_twofa_status(&acc, &settings, &state.history_pool).await {
        Ok(v) => v,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    Ok(Json(st))
}

/// 一键中止正在进行的 7 天强制重置 2FA 倒计时（`POST /api/accounts/{id}/2fa/decline-reset`，仅超级管理员可用）。
pub async fn decline_twofa_reset(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法中止 2FA 密码重置",
        ));
    }
    let settings = state.storage.get_settings()?;
    if let Err(e) = decline_password_reset(&acc, &settings, &state.history_pool).await {
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
        return Err(e);
    }
    state.tasks.append_audit_log(
        &acc.phone,
        "中止 2FA 强制重置",
        "成功",
        "已通过 account.declinePasswordReset 撤销恶意/待生效 2FA 重置倒计时",
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "message": "已成功中止 7 天 2FA 密码重置倒计时",
    })))
}

/// 一键清空指定账号云端全部对话中的未发送草稿（`POST /api/accounts/{id}/drafts/clear`）。
pub async fn clear_account_drafts(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法清空云端草稿",
        ));
    }
    let settings = state.storage.get_settings()?;
    if let Err(e) = clear_account_all_drafts(&acc, &settings, &state.history_pool).await {
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
        return Err(e);
    }
    state.tasks.append_audit_log(
        &acc.phone,
        "清空云端全部草稿",
        "成功",
        "已通过 messages.clearAllDrafts 清理全部会话残留草稿",
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "message": "已清空该账号云端全部会话草稿",
    })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateTwoFaReq {
    #[serde(default)]
    pub current_password: String,
    /// Empty string disables/clears 2FA password
    #[serde(default)]
    pub new_password: String,
    #[serde(default)]
    pub hint: String,
}

impl Drop for UpdateTwoFaReq {
    fn drop(&mut self) {
        unsafe {
            crate::telegram::account_ops::zeroize_slice(self.current_password.as_bytes_mut());
            crate::telegram::account_ops::zeroize_slice(self.new_password.as_bytes_mut());
        }
    }
}

pub async fn update_twofa(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UpdateTwoFaReq>,
) -> AppResult<Json<serde_json::Value>> {
    let clean_hint: String = req
        .hint
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if clean_hint.chars().count() > 64 {
        return Err(AppError::bad_request("两步验证密码提示语长度不能超过 64 字符"));
    }
    if req.current_password.len() > 256 || req.new_password.len() > 256 {
        return Err(AppError::bad_request("两步验证密码长度不能超过 256 字节"));
    }
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法修改 2FA 密码",
        ));
    }
    let settings = state.storage.get_settings()?;
    if let Err(e) = update_twofa_password(
        &acc,
        &settings,
        &state.history_pool,
        &req.current_password,
        &req.new_password,
        &clean_hint,
    )
    .await
    {
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
        return Err(e);
    }
    let msg = if req.new_password.is_empty() {
        "两步验证密码已关闭"
    } else {
        "两步验证密码已更新"
    };
    state
        .tasks
        .append_audit_log(&acc.phone, "2FA 密码管理", "成功", msg, &principal.username);
    Ok(Json(json!({ "ok": true, "message": msg })))
}

#[derive(Debug, Deserialize)]
pub struct ListBlockedQuery {
    pub limit: Option<i32>,
}

/// 读取当前 Telegram 账号原生黑名单列表（`GET /api/accounts/{id}/blocked`）。
pub async fn list_blocked_peers(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<ListBlockedQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取黑名单"));
    }
    let settings = state.storage.get_settings()?;
    let (total, items) = match crate::telegram::account_ops::list_account_blocked_peers(
        &acc,
        &settings,
        &state.history_pool,
        q.limit.unwrap_or(50),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "total": total,
        "items": items,
    })))
}

#[derive(Debug, Deserialize)]
pub struct UnblockPeerReq {
    pub peer_id: i64,
    #[serde(default)]
    pub peer_kind: String,
    #[serde(default)]
    pub access_hash: Option<String>,
}

/// 解除当前 Telegram 账号对指定目标的原生拉黑状态（`POST /api/accounts/{id}/blocked/unblock`）。
pub async fn unblock_blocked_peer(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UnblockPeerReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.peer_id == 0 || req.peer_id == i64::MIN {
        return Err(AppError::bad_request("缺少有效的目标用户/频道 ID"));
    }
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法解除拉黑"));
    }
    let settings = state.storage.get_settings()?;
    let ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if let Err(e) = crate::telegram::account_ops::unblock_account_peer(
        &acc,
        &settings,
        &state.history_pool,
        req.peer_id,
        &req.peer_kind,
        ah,
    )
    .await
    {
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
        return Err(e);
    }
    state.tasks.append_audit_log(
        &acc.phone,
        "解除原生黑名单",
        "成功",
        &format!("已解除拉黑目标 {}", req.peer_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "peer_id": req.peer_id,
        "message": "已从 Telegram 原生黑名单解除",
    })))
}

/// 读取单个账号的 5 项核心 Telegram 隐私设置快照（`GET /api/accounts/{id}/privacy`，仅管理员）。
pub async fn get_account_privacy(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<crate::telegram::account_ops::AccountPrivacySnapshot>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取隐私设置"));
    }
    let settings = state.storage.get_settings()?;
    let snap = match crate::telegram::account_ops::fetch_account_privacy(
        &acc,
        &settings,
        &state.history_pool,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    Ok(Json(snap))
}

#[derive(Debug, Deserialize)]
pub struct UpdateAccountPrivacyReq {
    #[serde(default)]
    pub phone_number: Option<String>,
    #[serde(default)]
    pub chat_invite: Option<String>,
    #[serde(default)]
    pub last_seen: Option<String>,
    #[serde(default)]
    pub forwards: Option<String>,
    #[serde(default)]
    pub profile_photo: Option<String>,
    #[serde(default)]
    pub archive_and_mute_new_noncontact_peers: Option<bool>,
    #[serde(default)]
    pub hide_read_marks: Option<bool>,
    #[serde(default)]
    pub new_noncontact_peers_require_premium: Option<bool>,
    #[serde(default)]
    pub default_history_ttl_days: Option<i32>,
    #[serde(default)]
    pub account_ttl_days: Option<i32>,
    #[serde(default)]
    pub sensitive_enabled: Option<bool>,
    #[serde(default)]
    pub contact_signup_silent: Option<bool>,
    #[serde(default)]
    pub noncontact_peers_paid_stars: Option<i64>,
}

/// 在线修改单个账号的核心 Telegram 隐私设置、全局防骚扰开关与新对话默认自毁定时器（`PATCH /api/accounts/{id}/privacy`，仅管理员）。
pub async fn patch_account_privacy(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UpdateAccountPrivacyReq>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法修改隐私设置"));
    }
    let settings = state.storage.get_settings()?;
    let updated = match crate::telegram::account_ops::update_account_privacy(
        &acc,
        &settings,
        &state.history_pool,
        req.phone_number.as_deref(),
        req.chat_invite.as_deref(),
        req.last_seen.as_deref(),
        req.forwards.as_deref(),
        req.profile_photo.as_deref(),
        req.archive_and_mute_new_noncontact_peers,
        req.hide_read_marks,
        req.new_noncontact_peers_require_premium,
        req.default_history_ttl_days,
        req.account_ttl_days,
        req.sensitive_enabled,
        req.contact_signup_silent,
        req.noncontact_peers_paid_stars,
    )
    .await
    {
        Ok(u) => u,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let summary = updated.join("、");
    state.tasks.append_audit_log(
        &acc.phone,
        "修改账号隐私",
        "成功",
        &summary,
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "updated": updated,
        "message": format!("已同步更新隐私设置：{summary}"),
    })))
}

/// 读取当前 Telegram 账号的原生通讯录联系人列表（`GET /api/accounts/{id}/contacts`）。
pub async fn list_account_contacts_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取通讯录"));
    }
    let settings = state.storage.get_settings()?;
    let contacts = match crate::telegram::account_ops::list_account_contacts(
        &acc,
        &settings,
        &state.history_pool,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "account_label": acc.display_label(),
        "count": contacts.len(),
        "contacts": contacts,
    })))
}

#[derive(Debug, Deserialize)]
pub struct AddContactReq {
    pub phone: String,
    pub first_name: String,
    #[serde(default)]
    pub last_name: String,
}

/// 按国际手机号添加单个 Telegram 通讯录联系人（`POST /api/accounts/{id}/contacts/add`）。
pub async fn add_account_contact_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<AddContactReq>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法添加联系人"));
    }
    let settings = state.storage.get_settings()?;
    let matched = match crate::telegram::account_ops::add_account_contact(
        &acc,
        &settings,
        &state.history_pool,
        &req.phone,
        &req.first_name,
        &req.last_name,
    )
    .await
    {
        Ok(m) => m,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    state.tasks.append_audit_log(
        &acc.phone,
        "添加通讯录联系人",
        "成功",
        &format!(
            "{}{}",
            req.first_name.trim(),
            matched
                .as_ref()
                .map(|c| format!(" · 匹配 Telegram 用户 {}", c.user_id))
                .unwrap_or_else(|| " · 该手机号未匹配到公开 Telegram 账号".into())
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "matched": matched.is_some(),
        "contact": matched,
    })))
}

#[derive(Debug, Deserialize)]
pub struct DeleteContactReq {
    pub user_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
}

/// 从 Telegram 账号通讯录删除指定联系人（`POST /api/accounts/{id}/contacts/delete`）。
pub async fn delete_account_contact_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<DeleteContactReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.user_id <= 0 {
        return Err(AppError::bad_request("缺少有效的联系人用户 ID"));
    }
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法删除联系人"));
    }
    let settings = state.storage.get_settings()?;
    let ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if let Err(e) = crate::telegram::account_ops::delete_account_contact(
        &acc,
        &settings,
        &state.history_pool,
        req.user_id,
        ah,
    )
    .await
    {
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
        return Err(e);
    }
    state.tasks.append_audit_log(
        &acc.phone,
        "删除通讯录联系人",
        "成功",
        &format!("已移除联系人 {}", req.user_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "user_id": req.user_id,
        "message": "已从通讯录删除该联系人",
    })))
}

/// 仅定向原子回写在线读取或修改后的账号资料列（姓名、用户名、简介）：
/// 通过列级 `UPDATE` 合入已变更字段，彻底杜绝覆盖并发修改的标签、代理连接、风控状态或备注，也不会复活已删除账号。
pub(crate) fn sync_account_profile_fields_preserving_live(
    storage: &crate::storage::Storage,
    account_id: &str,
    name: Option<&str>,
    username: Option<&str>,
    about: Option<Option<&str>>,
) -> AppResult<Option<AccountRecord>> {
    let Some(fresh) = storage.get_account(account_id)? else {
        return Ok(None);
    };
    let next_name = name
        .map(str::trim)
        .filter(|t| !t.is_empty() && fresh.name != *t);
    let next_username = username.filter(|u| fresh.username != *u);
    let next_about_opt: Option<Option<&str>> = about.and_then(|ab_opt| {
        let normalized = ab_opt.and_then(|s| {
            let t = s.trim();
            if t.is_empty() { None } else { Some(t) }
        });
        if fresh.about.as_deref() != normalized {
            Some(normalized)
        } else {
            None
        }
    });
    if next_name.is_none() && next_username.is_none() && next_about_opt.is_none() {
        return Ok(None);
    }
    let now = now_str();
    storage.update_account_profile_fields(
        account_id,
        next_name,
        next_username,
        None,
        next_about_opt,
        None,
        false,
        &now,
    )
}

/// 读取当前账号在 Telegram 服务器的实时完整个人资料（含 Bio 简介、会员/风控标记）并顺便同步姓名与用户名到本地库。
pub async fn get_account_live_profile_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<crate::telegram::account_ops::AccountLiveProfile>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取实时资料"));
    }
    let settings = state.storage.get_settings()?;
    let prof = match crate::telegram::account_ops::fetch_account_live_profile(
        &acc,
        &settings,
        &state.history_pool,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let combined_name = [prof.first_name.as_str(), prof.last_name.as_str()]
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let name_arg = if combined_name.is_empty() {
        None
    } else {
        Some(combined_name.as_str())
    };
    let about_arg = if prof.about.trim().is_empty() {
        Some(None)
    } else {
        Some(Some(prof.about.as_str()))
    };
    if let Ok(Some(fresh)) = sync_account_profile_fields_preserving_live(
        &state.storage,
        &acc.id,
        name_arg,
        Some(prof.username.as_str()),
        about_arg,
    ) {
        state.tasks.emit_account(&fresh);
    }
    Ok(Json(prof))
}

#[derive(Debug, Deserialize)]
pub struct PatchAccountLiveProfileReq {
    #[serde(default)]
    pub first_name: Option<String>,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub about: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    /// 可选：设置或清除账号生日（`clear: true` 清除，否则提供 `month` + `day` + 可选 `year`）
    #[serde(default)]
    pub birthday: Option<PatchAccountBirthdayReq>,
}

#[derive(Debug, Deserialize)]
pub struct PatchAccountBirthdayReq {
    #[serde(default)]
    pub clear: bool,
    #[serde(default)]
    pub day: Option<i32>,
    #[serde(default)]
    pub month: Option<i32>,
    #[serde(default)]
    pub year: Option<i32>,
}

/// 在线即时修改单个 Telegram 账号的姓名、简介、公开 `@username` 与生日（`PATCH /api/accounts/{id}/profile/live`），并同步更新本地缓存与推送 SSE。
pub async fn patch_account_live_profile_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<PatchAccountLiveProfileReq>,
) -> AppResult<Json<serde_json::Value>> {
    let has_profile_fields = req.first_name.is_some()
        || req.last_name.is_some()
        || req.about.is_some()
        || req.username.is_some();
    if !has_profile_fields && req.birthday.is_none() {
        return Err(AppError::bad_request("请至少修改姓名、简介、用户名或生日中的一项"));
    }
    let (fn_opt, ln_opt, about_opt, uname_opt) = if has_profile_fields {
        crate::telegram::account_ops::validate_single_profile_patch(
            req.first_name.as_deref(),
            req.last_name.as_deref(),
            req.about.as_deref(),
            req.username.as_deref(),
        )?
    } else {
        (None, None, None, None)
    };
    let birthday_patch = match req.birthday {
        Some(b) if b.clear => Some(None),
        Some(b) => {
            let day = b.day.ok_or_else(|| AppError::bad_request("请填写生日日期（1–31）"))?;
            let month = b.month.ok_or_else(|| AppError::bad_request("请填写生日月份（1–12）"))?;
            let valid = crate::telegram::account_ops::validate_account_birthday(day, month, b.year)?;
            Some(Some(valid))
        }
        None => None,
    };
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法修改在线资料"));
    }
    let settings = state.storage.get_settings()?;
    let mut updated: Vec<&'static str> = Vec::new();
    let mut partial_err: Option<AppError> = None;
    let mut sync_name_opt: Option<String> = None;
    let mut sync_about_opt: Option<Option<String>> = None;
    let mut sync_uname_opt: Option<String> = None;

    if has_profile_fields {
        match crate::telegram::account_ops::update_account_live_profile_detailed(
            &acc,
            &settings,
            &state.history_pool,
            fn_opt.clone(),
            ln_opt.clone(),
            about_opt.clone(),
            uname_opt.clone(),
        )
        .await
        {
            Ok(res) => {
                updated.extend(res.updated);
                if res.profile_applied {
                    // 优先使用 Telegram `account.updateProfile` 返回的权威完整姓名，防止仅修改姓或仅修改名时把未改另一半覆盖清空
                    sync_name_opt = res.resolved_full_name.or_else(|| {
                        if fn_opt.is_some() && ln_opt.is_some() {
                            let joined = [
                                fn_opt.as_deref().unwrap_or(""),
                                ln_opt.as_deref().unwrap_or(""),
                            ]
                            .into_iter()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                            if joined.is_empty() { None } else { Some(joined) }
                        } else {
                            None
                        }
                    });
                    sync_about_opt = about_opt.as_ref().map(|ab| {
                        if ab.is_empty() {
                            None
                        } else {
                            Some(ab.clone())
                        }
                    });
                }
                if res.username_applied {
                    sync_uname_opt = uname_opt.clone();
                }
                partial_err = res.error;
            }
            Err(e) => {
                state
                    .tasks
                    .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
                return Err(e);
            }
        }
    }

    // 无论后续用户名或生日步骤是否失败，先把已经在 Telegram 远端生效的姓名/简介/用户名落回本地账号库并推送 SSE
    if sync_name_opt.is_some() || sync_uname_opt.is_some() || sync_about_opt.is_some() {
        let about_arg = sync_about_opt.as_ref().map(|opt| opt.as_deref());
        if let Ok(Some(fresh)) = sync_account_profile_fields_preserving_live(
            &state.storage,
            &acc.id,
            sync_name_opt.as_deref(),
            sync_uname_opt.as_deref(),
            about_arg,
        ) {
            state.tasks.emit_account(&fresh);
        }
    }

    if let Some(e) = partial_err {
        let msg = e.to_string();
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &msg);
        if !updated.is_empty() {
            let applied = updated.join("、");
            state.tasks.append_audit_log(
                &acc.phone,
                "在线修改账号资料",
                "部分失败",
                &format!("已生效：{applied}；后续失败：{msg}"),
                &principal.username,
            );
            return Err(AppError::bad_request(format!(
                "{msg}（注意：{applied} 已在 Telegram 生效并同步本地缓存）"
            )));
        }
        return Err(e);
    }

    if let Some(b_opt) = birthday_patch {
        match crate::telegram::account_ops::update_account_birthday(
            &acc,
            &settings,
            &state.history_pool,
            b_opt,
        )
        .await
        {
            Ok(lbl) => updated.push(lbl),
            Err(e) => {
                let msg = e.to_string();
                state
                    .tasks
                    .record_account_runtime_issue_from_note(&acc.id, &msg);
                if !updated.is_empty() {
                    let applied = updated.join("、");
                    state.tasks.append_audit_log(
                        &acc.phone,
                        "在线修改账号资料",
                        "部分失败",
                        &format!("已生效：{applied}；生日更新失败：{msg}"),
                        &principal.username,
                    );
                    return Err(AppError::bad_request(format!(
                        "{msg}（注意：{applied} 已在 Telegram 生效并同步本地缓存）"
                    )));
                }
                return Err(e);
            }
        }
    }

    let summary = updated.join("、");
    state.tasks.append_audit_log(
        &acc.phone,
        "在线修改账号资料",
        "成功",
        &summary,
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "updated": updated,
        "message": format!("已同步更新账号资料：{summary}"),
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateAccountAvatarQuery {
    #[serde(default)]
    pub remove: bool,
    #[serde(default)]
    pub clear_old: bool,
}

/// 在线即时更换或清空单个账号的 Telegram 头像（`POST /api/accounts/{id}/profile/avatar`）。
pub async fn update_account_avatar_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Query(q): Query<UpdateAccountAvatarQuery>,
    multipart: Option<axum::extract::Multipart>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法修改头像"));
    }

    let mut jpeg_opt: Option<Vec<u8>> = None;
    let mut clear_old = q.clear_old || q.remove;
    if !q.remove {
        let mut mp =
            multipart.ok_or_else(|| AppError::bad_request("请上传 PNG / JPG / WebP 头像图片"))?;
        let mut raw_img: Option<Vec<u8>> = None;
        let mut field_count: usize = 0;
        while let Some(field) = mp
            .next_field()
            .await
            .map_err(|e| AppError::bad_request(format!("上传解析失败: {e}")))?
        {
            field_count += 1;
            if field_count > 32 {
                return Err(AppError::bad_request("上传表单字段数量过多"));
            }
            if field.name() == Some("clear_old") && field.file_name().is_none() {
                let txt = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 clear_old 字段失败: {e}")))?;
                let v = txt.trim().to_ascii_lowercase();
                if v == "1" || v == "true" {
                    clear_old = true;
                }
                continue;
            }
            if field.file_name().is_none() || raw_img.is_some() {
                continue;
            }
            let bytes = field
                .bytes()
                .await
                .map_err(|e| AppError::bad_request(format!("读取头像文件失败: {e}")))?;
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > 10 * 1024 * 1024 {
                return Err(AppError::bad_request("头像图片不能超过 10 MB"));
            }
            raw_img = Some(bytes.to_vec());
        }
        let raw = raw_img.ok_or_else(|| AppError::bad_request("请上传有效的头像图片文件"))?;
        let jpeg = tokio::task::spawn_blocking(move || {
            crate::telegram::account_ops::process_avatar_square_jpeg(&raw)
        })
        .await
        .map_err(|e| AppError::internal(format!("裁剪头像线程异常: {e}")))??;
        jpeg_opt = Some(jpeg);
    }

    let settings = state.storage.get_settings()?;
    let (deleted_count, uploaded_new) = match crate::telegram::account_ops::update_account_live_avatar(
        &acc,
        &settings,
        &state.history_pool,
        jpeg_opt,
        clear_old,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let (action, msg) = if uploaded_new {
        let detail = if deleted_count > 0 {
            format!("已清理 {deleted_count} 张旧头像并上传新头像")
        } else {
            "已上传并应用新头像".to_string()
        };
        ("在线更换账号头像", detail)
    } else if deleted_count > 0 {
        ("在线清除账号头像", format!("已清空 {deleted_count} 张历史头像"))
    } else {
        ("在线清除账号头像", "当前账号已无历史头像".to_string())
    };
    state.tasks.append_audit_log(&acc.phone, action, "成功", &msg, &principal.username);
    Ok(Json(json!({
        "ok": true,
        "deleted_count": deleted_count,
        "uploaded": uploaded_new,
        "message": msg,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SetPersonalChannelReq {
    #[serde(default)]
    pub channel_id: Option<i64>,
    #[serde(default)]
    pub access_hash: Option<String>,
}

/// 绑定或解绑账号个人主页资料卡展示的公开频道（`POST /api/accounts/{id}/profile/personal-channel`）。
pub async fn set_account_personal_channel_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<SetPersonalChannelReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.channel_id == Some(i64::MIN) {
        return Err(AppError::bad_request("无效的频道 ID"));
    }
    let acc = state
        .storage
        .get_account(id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法设置主页频道"));
    }
    let mut ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if ah.is_none() {
        if let Some(cid) = req.channel_id.filter(|&v| v != 0) {
            let bare = if cid < 0 {
                grammers_session::types::PeerId::from_bot_api_dialog_id(cid)
                    .and_then(|p| p.bare_id())
                    .unwrap_or(cid)
            } else {
                cid
            };
            if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
                ah = groups
                    .iter()
                    .find(|g| {
                        g.is_broadcast
                            && g.access_hash.is_some()
                            && (g.id == cid
                                || (g.id != i64::MIN
                                    && grammers_session::types::PeerId::from_bot_api_dialog_id(g.id)
                                        .and_then(|p| p.bare_id())
                                        .is_some_and(|b| b == bare)))
                    })
                    .and_then(|g| g.access_hash);
            }
            if ah.is_none() {
                let bot_dialog_id = if cid < 0 {
                    Some(cid)
                } else {
                    cid.checked_add(1_000_000_000_000i64)
                        .and_then(i64::checked_neg)
                };
                if let Some(did) = bot_dialog_id {
                    // 严禁调用 resolve_peer_ref 回退构造 access_hash = 0 的伪 PeerRef，仅复用真实缓存凭据
                    if let Some(pref) = state.history_pool.get_cached_peer_ref(&acc.id, did).await {
                        if pref.id.kind() == grammers_session::types::PeerKind::Channel {
                            ah = Some(pref.auth.hash());
                        }
                    }
                }
            }
        }
    }
    let settings = state.storage.get_settings()?;
    let bound = match crate::telegram::account_ops::update_account_personal_channel(
        &acc,
        &settings,
        &state.history_pool,
        req.channel_id,
        ah,
    )
    .await
    {
        Ok(b) => b,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let msg = if bound {
        "已将该公开频道绑定到账号个人主页资料卡".to_string()
    } else {
        "已解绑账号个人主页展示频道".to_string()
    };
    state.tasks.append_audit_log(
        &acc.phone,
        if bound { "绑定主页频道" } else { "解绑主页频道" },
        "成功",
        &msg,
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "bound": bound,
        "message": msg,
    })))
}

/// 校验养号任务请求的 `account_tags` 清洗去重与标签隔离边界（防止隔离运营号混传未授权标签越权拉起他组账号）。
pub(crate) fn validate_and_normalize_warmup_tags(
    principal: &AuthPrincipal,
    raw_tags: &[String],
) -> AppResult<Vec<String>> {
    let mut seen = HashSet::new();
    let mut clean_tags = Vec::new();
    for raw in raw_tags {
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
            clean_tags.push(clean);
            if clean_tags.len() >= 20 {
                break;
            }
        }
    }
    if !raw_tags.is_empty() && clean_tags.is_empty() {
        return Err(AppError::bad_request(
            "养号分组标签无效（请勿仅包含空白或 # 符号；如需不按标签筛选请传空数组 []）",
        ));
    }
    if principal.is_account_scoped() {
        for tag in &clean_tags {
            let allowed = principal.allowed_tags.iter().any(|a| {
                a.trim()
                    .trim_start_matches('#')
                    .trim()
                    .eq_ignore_ascii_case(tag)
            });
            if !allowed {
                return Err(AppError::forbidden(format!(
                    "当前账号无权按未授权分组标签「#{tag}」启动养号任务"
                )));
            }
        }
    }
    Ok(clean_tags)
}

/// 清洗并按规范化频道用户名保序去重养号频道列表（上限 50 个，避免 `@durov` / `https://t.me/durov` / `DUROV` 重复占用额度）。
pub(crate) fn dedup_warmup_channel_links(raw: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in raw {
        let trimmed: String = s.trim().chars().take(200).collect();
        if let Some(uname) = crate::tasks::workers::clean_channel_username(&trimmed) {
            if seen.insert(uname.to_ascii_lowercase()) {
                out.push(trimmed);
                if out.len() >= 50 {
                    break;
                }
            }
        }
    }
    out
}

/// 启动自动化养号 / 账号保活任务（`POST /api/accounts/warmup`）。
pub async fn start_warmup_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(mut cfg): Json<WarmupTaskConfig>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if cfg.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次养号任务最多支持 5000 个账号"));
    }
    if cfg.account_tags.len() > 50 {
        return Err(AppError::bad_request("单次养号任务动态账号标签最多指定 50 个"));
    }
    if cfg.channel_links.len() > 500 {
        return Err(AppError::bad_request("单次养号公开频道列表最多提交 500 条"));
    }
    if cfg.reaction_emojis.len() > 200 {
        return Err(AppError::bad_request("单次养号表情列表最多提交 200 项"));
    }
    if cfg.self_messages.len() > 500 || cfg.p2p_messages.len() > 500 {
        return Err(AppError::bad_request("单次养号备忘或互聊话术池最多提交 500 条"));
    }
    cfg.account_ids = dedup_account_ids(&cfg.account_ids);
    cfg.account_tags = validate_and_normalize_warmup_tags(&principal, &cfg.account_tags)?;
    if !cfg.account_ids.is_empty() {
        principal.ensure_account_ids_access(&state.storage, &cfg.account_ids)?;
    }
    if !cfg.account_tags.is_empty() {
        let all_accs: Vec<AccountRecord> = state
            .storage
            .list_accounts()?
            .into_iter()
            .filter(|a| principal.allows_account(a))
            .collect();
        cfg.account_ids = crate::tasks::workers::resolve_warmup_account_ids(&cfg, &all_accs);
    }
    if cfg.account_ids.is_empty() {
        return Err(AppError::bad_request(
            "请至少勾选一个需要养号的账号，或选择包含健康账号的分组标签",
        ));
    }
    if cfg.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次养号任务最多支持 5000 个账号"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &cfg.account_ids)?;
    cfg.channel_links = dedup_warmup_channel_links(cfg.channel_links);
    let effective_reaction = cfg.send_reactions && cfg.reaction_probability > 0;
    let has_channel_action =
        !cfg.channel_links.is_empty() && (cfg.read_messages || effective_reaction);
    if !has_channel_action
        && !cfg.save_note_to_self
        && !cfg.browse_joined_groups
        && !cfg.enable_p2p_chat
    {
        if !cfg.channel_links.is_empty()
            && !cfg.read_messages
            && cfg.send_reactions
            && cfg.reaction_probability == 0
        {
            return Err(AppError::bad_request(
                "仅启用频道表情点赞时，点赞概率需大于 0%（否则全部频道均会跳过）",
            ));
        }
        return Err(AppError::bad_request(
            "请至少启用一项有效的养号动作（公开频道阅读/点赞、浏览已加群、收藏夹备忘或池内互聊）",
        ));
    }
    if cfg.enable_p2p_chat
        && !has_channel_action
        && !cfg.save_note_to_self
        && !cfg.browse_joined_groups
        && cfg.account_ids.len() < 2
    {
        return Err(AppError::bad_request(
            "仅启用池内互聊养号时，至少需要勾选 2 个账号",
        ));
    }
    cfg.channels_per_run = cfg.channels_per_run.min(50);
    cfg.reaction_emojis = cfg
        .reaction_emojis
        .into_iter()
        .map(|s| {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(16)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .take(20)
        .collect();
    cfg.self_messages = cfg
        .self_messages
        .into_iter()
        .map(|s| s.trim().chars().take(1000).collect::<String>())
        .filter(|s| !s.is_empty())
        .take(50)
        .collect();
    cfg.p2p_messages = cfg
        .p2p_messages
        .into_iter()
        .map(|s| s.trim().chars().take(1000).collect::<String>())
        .filter(|s| !s.is_empty())
        .take(50)
        .collect();
    if cfg.action_interval_min > 3600
        || cfg.action_interval_max > 3600
        || cfg.account_interval > 3600
    {
        return Err(AppError::bad_request("养号动作/账号切换间隔上限为 3600 秒"));
    }
    if cfg.action_interval_max < cfg.action_interval_min {
        cfg.action_interval_max = cfg.action_interval_min;
    }
    cfg.concurrency = cfg.concurrency.clamp(1, 5);
    cfg.reaction_probability = cfg.reaction_probability.min(100);
    cfg.graduate_after_runs = cfg.graduate_after_runs.min(365);
    let raw_grad_rm = cfg.graduate_remove_tag.trim().to_string();
    let raw_grad_add = cfg.graduate_add_tag.trim().to_string();
    cfg.graduate_remove_tag = raw_grad_rm
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(24)
        .collect::<String>()
        .trim()
        .to_string();
    cfg.graduate_add_tag = raw_grad_add
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(24)
        .collect::<String>()
        .trim()
        .to_string();
    if cfg.graduate_after_runs > 0
        && ((!raw_grad_rm.is_empty() && cfg.graduate_remove_tag.is_empty())
            || (!raw_grad_add.is_empty() && cfg.graduate_add_tag.is_empty()))
    {
        return Err(AppError::bad_request(
            "养号毕业规则中的移除或晋升标签格式无效（请勿仅包含 # 或控制字符）",
        ));
    }
    if cfg.graduate_after_runs > 0
        && !cfg.graduate_remove_tag.is_empty()
        && cfg
            .graduate_remove_tag
            .eq_ignore_ascii_case(&cfg.graduate_add_tag)
    {
        return Err(AppError::bad_request(
            "养号毕业移除标签与晋升标签不能相同（移除并晋升同一标签会形成无效自循环）",
        ));
    }
    if cfg.graduate_after_runs > 0 && principal.is_account_scoped() {
        let tag_allowed = |t: &str| {
            let norm = t.trim().trim_start_matches('#').trim();
            !norm.is_empty()
                && principal.allowed_tags.iter().any(|a| {
                    let al = a.trim().trim_start_matches('#').trim();
                    !al.is_empty() && al.eq_ignore_ascii_case(norm)
                })
        };
        if !cfg.graduate_add_tag.is_empty() && !tag_allowed(&cfg.graduate_add_tag) {
            return Err(AppError::forbidden(format!(
                "当前账号无权在养号毕业规则中晋升未授权标签「#{}」",
                cfg.graduate_add_tag
            )));
        }
        if !cfg.graduate_remove_tag.is_empty() && cfg.graduate_add_tag.is_empty() {
            return Err(AppError::forbidden(
                "分组隔离角色启用养号毕业移除旧标签时，必须同时指定已授权的晋升目标标签",
            ));
        }
        if !cfg.graduate_remove_tag.is_empty() {
            super::ensure_no_cross_tenant_tag_tampering(
                &state.storage,
                &principal,
                std::slice::from_ref(&cfg.graduate_remove_tag),
                &[],
            )?;
        }
    }
    let total = cfg.account_ids.len();
    let name = format!(
        "自动养号 ({}号) {}",
        total,
        chrono::Local::now().format("%H:%M:%S")
    );
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::Warmup,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "启动自动养号",
        "成功",
        &format!("{name}（共 {total} 个账号）"),
        &principal.username,
    );
    Ok(Json(task))
}

#[derive(Debug, Deserialize)]
pub struct BatchSecurityHardenReq {
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub hide_phone: bool,
    #[serde(default)]
    pub restrict_group_invite: bool,
    #[serde(default)]
    pub hide_last_seen: bool,
    #[serde(default)]
    pub hide_forwards: bool,
    #[serde(default)]
    pub archive_stranger_dms: bool,
    #[serde(default)]
    pub hide_read_marks: bool,
    #[serde(default)]
    pub default_ttl_days: Option<i32>,
    #[serde(default)]
    pub account_ttl_days: Option<i32>,
    #[serde(default)]
    pub enable_sensitive_content: bool,
    #[serde(default)]
    pub disable_contact_signup_notify: bool,
    #[serde(default)]
    pub kick_other_devices: bool,
    #[serde(default)]
    pub set_twofa: bool,
    #[serde(default)]
    pub current_twofa_password: String,
    #[serde(default)]
    pub new_twofa_password: String,
    #[serde(default)]
    pub twofa_hint: String,
    pub interval: Option<u64>,
    pub concurrency: Option<usize>,
}

impl Drop for BatchSecurityHardenReq {
    fn drop(&mut self) {
        unsafe {
            crate::telegram::account_ops::zeroize_slice(self.current_twofa_password.as_bytes_mut());
            crate::telegram::account_ops::zeroize_slice(self.new_twofa_password.as_bytes_mut());
        }
    }
}

/// 一键启动批量账号安全加固后台任务（隐私保护 / 踢出旧设备 / 2FA 云密码；仅超级管理员可用）。
pub async fn start_batch_security_harden(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(mut req): Json<BatchSecurityHardenReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if principal.role != "admin" {
        return Err(AppError::forbidden("仅超级管理员可执行批量账号安全加固"));
    }
    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次批量安全加固最多支持 5000 个账号"));
    }
    let account_ids = dedup_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少勾选一个要执行安全加固的账号"));
    }
    principal.ensure_account_ids_access(&state.storage, &account_ids)?;
    if !req.hide_phone
        && !req.restrict_group_invite
        && !req.hide_last_seen
        && !req.hide_forwards
        && !req.archive_stranger_dms
        && !req.hide_read_marks
        && req.default_ttl_days.is_none()
        && req.account_ttl_days.is_none()
        && !req.enable_sensitive_content
        && !req.disable_contact_signup_notify
        && !req.kick_other_devices
        && !req.set_twofa
    {
        return Err(AppError::bad_request("请至少勾选一项安全加固策略"));
    }
    if let Some(days) = req.default_ttl_days {
        let _ = crate::telegram::account_ops::validate_default_history_ttl_days(days)?;
    }
    if let Some(acc_days) = req.account_ttl_days {
        let _ = crate::telegram::account_ops::validate_account_ttl_days(acc_days)?;
    }
    let clean_twofa_hint: String = req
        .twofa_hint
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if req.set_twofa && clean_twofa_hint.chars().count() > 64 {
        return Err(AppError::bad_request("两步验证密码提示语长度不能超过 64 字符"));
    }
    let twofa_secret_id = if req.set_twofa {
        let pw_chars = req.new_twofa_password.chars().count();
        if req.new_twofa_password.trim().is_empty()
            || !(4..=256).contains(&pw_chars)
            || req.new_twofa_password.len() > 256
        {
            return Err(AppError::bad_request(
                "批量设置的新 2FA 云密码需为 4–256 位有效字符（且 UTF-8 字节长度不超过 256 字节）",
            ));
        }
        if req.current_twofa_password.len() > 256 {
            return Err(AppError::bad_request(
                "原 2FA 云密码字节长度不能超过 256 字节",
            ));
        }
        Some(
            state.tasks.store_ephemeral_twofa_secret(
                std::mem::take(&mut req.current_twofa_password),
                std::mem::take(&mut req.new_twofa_password),
            ),
        )
    } else {
        None
    };

    let interval = req.interval.unwrap_or(3).min(3600);
    let concurrency = req.concurrency.unwrap_or(1).clamp(1, 3);
    let total = account_ids.len();
    let cfg = SecurityHardenTaskConfig {
        account_ids,
        hide_phone: req.hide_phone,
        restrict_group_invite: req.restrict_group_invite,
        hide_last_seen: req.hide_last_seen,
        hide_forwards: req.hide_forwards,
        archive_stranger_dms: req.archive_stranger_dms,
        hide_read_marks: req.hide_read_marks,
        default_ttl_days: req.default_ttl_days,
        account_ttl_days: req.account_ttl_days,
        enable_sensitive_content: req.enable_sensitive_content,
        disable_contact_signup_notify: req.disable_contact_signup_notify,
        kick_other_devices: req.kick_other_devices,
        set_twofa: req.set_twofa,
        twofa_secret_id: twofa_secret_id.clone(),
        twofa_hint: clean_twofa_hint.chars().take(64).collect(),
        interval,
        concurrency,
    };

    let mut actions = Vec::new();
    if cfg.hide_phone {
        actions.push("隐号");
    }
    if cfg.restrict_group_invite {
        actions.push("禁拉群");
    }
    if cfg.hide_last_seen {
        actions.push("隐上线");
    }
    if cfg.hide_forwards {
        actions.push("隐转发溯源");
    }
    if cfg.archive_stranger_dms {
        actions.push("陌生人归档");
    }
    if cfg.hide_read_marks {
        actions.push("隐已读");
    }
    if let Some(d) = cfg.default_ttl_days {
        actions.push(if d == 0 { "关自毁" } else { "设自毁TTL" });
    }
    if let Some(ad) = cfg.account_ttl_days {
        actions.push(if ad >= 365 { "延保号期" } else { "改注销期" });
    }
    if cfg.enable_sensitive_content {
        actions.push("解敏感限制");
    }
    if cfg.disable_contact_signup_notify {
        actions.push("静默建聊通知");
    }
    if cfg.kick_other_devices {
        actions.push("踢设备");
    }
    if cfg.set_twofa {
        actions.push("设2FA");
    }
    let name = format!(
        "批量安全加固 ({total}号·{}) {}",
        actions.join("/"),
        chrono::Local::now().format("%H:%M:%S")
    );
    let cfg_json = match serde_json::to_value(cfg) {
        Ok(v) => v,
        Err(e) => {
            if let Some(ref tok) = twofa_secret_id {
                state.tasks.remove_ephemeral_twofa_secret(tok);
            }
            return Err(AppError::internal(format!("序列化任务配置失败: {e}")));
        }
    };
    let task = match state
        .tasks
        .start_task(name.clone(), TaskKind::SecurityHarden, cfg_json, total)
    {
        Ok(t) => t,
        Err(e) => {
            if let Some(ref tok) = twofa_secret_id {
                state.tasks.remove_ephemeral_twofa_secret(tok);
            }
            return Err(e);
        }
    };
    state.tasks.append_audit_log(
        "-",
        "启动批量安全加固",
        "成功",
        &format!("{name}（策略：{}）", actions.join("、")),
        &principal.username,
    );
    Ok(Json(task))
}
