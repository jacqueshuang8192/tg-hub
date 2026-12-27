//! 持久化代理资产池管理接口（批量导入、并发测速体检、按绑号密度均衡分配、坏代理一键替换迁移）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{
    AccountConnection, ConnectionMode, ProxyConfig, ProxyPoolEntry, ProxyType,
    format_proxy_endpoint_key,
};
use crate::storage::now_str;
use crate::telegram::proxy::{
    parse_proxy_lines, probe_proxy_exit_ip, test_proxy_connectivity, validate_proxy,
};

pub(crate) fn account_proxy_endpoint_key(conn: &AccountConnection) -> Option<String> {
    if conn.mode == ConnectionMode::Proxy && !conn.addr.trim().is_empty() && conn.port > 0 {
        Some(format_proxy_endpoint_key(
            conn.proxy_type,
            &conn.addr,
            conn.port,
            &conn.username,
        ))
    } else {
        None
    }
}

/// 统计每个标准化代理节点（`type://host:port`）当前绑定的账号数（含全部状态，供清理闲置代理保护判断）。
pub(crate) fn compute_proxy_bound_counts(accounts: &[crate::models::AccountRecord]) -> HashMap<String, usize> {
    let mut map = HashMap::new();
    for a in accounts {
        if let Some(ep) = account_proxy_endpoint_key(&a.connection) {
            *map.entry(ep).or_insert(0) += 1;
        }
    }
    map
}

/// 判断账号是否属于代理负载统计与自动故障迁移的活跃账号（排除「登录失效」与「疑似冻结」僵尸号）。
pub(crate) fn is_account_active_for_proxy_routing(acc: &crate::models::AccountRecord) -> bool {
    !matches!(acc.status.as_str(), "登录失效" | "疑似冻结")
}

/// 统计每个标准化代理节点上活跃账号（排除「登录失效」「疑似冻结」）的并发密度，
/// 与驾驶舱超载 IP 统计、全站体检及过载分流规划保持 100% 同口径。
pub(crate) fn compute_active_proxy_bound_counts(
    accounts: &[crate::models::AccountRecord],
) -> HashMap<String, usize> {
    let mut map = HashMap::new();
    for a in accounts {
        if !is_account_active_for_proxy_routing(a) {
            continue;
        }
        if let Some(ep) = account_proxy_endpoint_key(&a.connection) {
            *map.entry(ep).or_insert(0) += 1;
        }
    }
    map
}

/// 同步为新导入的一批账号从代理资产池均衡分配负载最轻的健康代理（优先 `status == "ok"`，回退非 `failed`）。
///
/// 若代理池为空或全部失效则直接返回 `0` 不阻断账号导入主流程。
pub fn assign_least_loaded_proxies_sync(
    storage: &crate::storage::Storage,
    tasks: &crate::tasks::TaskManager,
    accounts: &mut [crate::models::AccountRecord],
) -> usize {
    if accounts.is_empty() {
        return 0;
    }
    let Ok(pool) = storage.list_proxy_pool() else {
        return 0;
    };
    let ok_only: Vec<ProxyPoolEntry> = pool
        .iter()
        .filter(|p| p.status == "ok")
        .cloned()
        .collect();
    let healthy: Vec<ProxyPoolEntry> = if ok_only.is_empty() {
        pool.into_iter().filter(|p| p.status != "failed").collect()
    } else {
        ok_only
    };
    if healthy.is_empty() {
        return 0;
    }
    let all_accounts = storage.list_accounts().unwrap_or_default();
    let mut bound_counts = compute_active_proxy_bound_counts(&all_accounts);
    let mut assigned = 0usize;
    for acc in accounts.iter_mut() {
        let is_active = is_account_active_for_proxy_routing(acc);
        if is_active {
            if let Some(old_ep) = account_proxy_endpoint_key(&acc.connection) {
                if let Some(c) = bound_counts.get_mut(&old_ep) {
                    *c = c.saturating_sub(1);
                }
            }
        }
        let Some(chosen) = pick_least_loaded_proxy(&healthy, &bound_counts) else {
            break;
        };
        let next_conn = AccountConnection {
            mode: ConnectionMode::Proxy,
            proxy_type: chosen.proxy_type,
            addr: chosen.addr.clone(),
            port: chosen.port,
            username: chosen.username.clone(),
            password: chosen.password.clone(),
            password_required: false,
        };
        if let Ok(Some(fresh)) = storage.update_account_connection(&acc.id, &next_conn, &now_str()) {
            *acc = fresh;
            tasks.emit_account(acc);
            if is_active {
                *bound_counts.entry(chosen.endpoint_key()).or_insert(0) += 1;
            }
            assigned += 1;
        }
    }
    assigned
}

/// 列出持久化代理资产库（附带每个节点当前绑定的受权账号数，且屏蔽明文密码防前端/日志泄露；标签隔离模式下仅统计受权分组账号密度）。
pub async fn list_proxies(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    let (proxies, accounts, last_patrol) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let proxies = storage.list_proxy_pool()?;
        let accounts: Vec<crate::models::AccountRecord> = storage
            .list_accounts()?
            .into_iter()
            .filter(|a| principal.allows_account(a))
            .collect();
        let last_patrol = storage
            .get_meta_value(PROXY_PATROL_LAST_SUMMARY_META_KEY)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        Ok((proxies, accounts, last_patrol))
    })
    .await
    .map_err(|e| AppError::internal(format!("读取代理资产池线程异常: {e}")))??;
    let bound_counts = compute_proxy_bound_counts(&accounts);

    let mut ok_count = 0usize;
    let mut failed_count = 0usize;
    let mut untested_count = 0usize;
    let mut tracked_eps: HashSet<String> = HashSet::with_capacity(proxies.len());
    let rows: Vec<serde_json::Value> = proxies
        .iter()
        .map(|p| {
            match p.status.as_str() {
                "ok" => ok_count += 1,
                "failed" => failed_count += 1,
                _ => untested_count += 1,
            }
            let ep = p.endpoint_key();
            tracked_eps.insert(ep.clone());
            let bound = bound_counts.get(&ep).copied().unwrap_or(0);
            json!({
                "id": p.id,
                "name": p.name,
                "proxy_type": p.proxy_type,
                "addr": p.addr,
                "port": p.port,
                "username": p.username,
                "has_auth": !p.username.is_empty() || !p.password.is_empty(),
                "status": p.status,
                "latency_ms": p.latency_ms,
                "last_checked_at": p.last_checked_at,
                "last_error": p.last_error,
                "note": p.note,
                "bound_accounts": bound,
                "endpoint": ep,
                "created_at": p.created_at,
                "updated_at": p.updated_at,
            })
        })
        .collect();
    let untracked_account_proxies = bound_counts
        .keys()
        .filter(|ep| !tracked_eps.contains(*ep))
        .count();

    Ok(Json(json!({
        "proxies": rows,
        "last_patrol": last_patrol,
        "summary": {
            "total": proxies.len(),
            "ok": ok_count,
            "failed": failed_count,
            "untested": untested_count,
            "untracked_account_proxies": untracked_account_proxies,
        }
    })))
}

#[derive(Debug, Deserialize)]
pub struct ImportProxiesReq {
    pub proxy_lines: String,
    #[serde(default)]
    pub default_proxy_type: ProxyType,
    #[serde(default)]
    pub note: String,
}

/// 批量解析并入库可复用代理节点（按 `type://addr:port@user` 自动去重；标签隔离主体禁止向全局共享代理池注入节点）。
pub async fn import_proxies(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ImportProxiesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权向全局共享代理池导入代理节点",
        ));
    }
    if req.proxy_lines.len() > 2 * 1024 * 1024 {
        return Err(AppError::bad_request("单次导入代理文本不能超过 2 MB，请分批导入"));
    }
    let storage = state.storage.clone();
    let proxy_lines = req.proxy_lines;
    let default_proxy_type = req.default_proxy_type;
    let note_clean: String = req
        .note
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_string();

    let (added, updated, skipped, total, synced_accounts) =
        tokio::task::spawn_blocking(
            move || -> AppResult<(usize, usize, usize, usize, Vec<crate::models::AccountRecord>)> {
                let parsed = parse_proxy_lines(&proxy_lines, default_proxy_type)?;
                if parsed.len() > 5_000 {
                    return Err(AppError::bad_request("单次最多批量导入 5000 条代理节点"));
                }
                let existing = storage.list_proxy_pool()?;
                let mut existing_by_key: HashMap<String, ProxyPoolEntry> = existing
                    .iter()
                    .map(|p| (p.endpoint_key(), p.clone()))
                    .collect();
                let mut seen_in_batch: HashSet<String> = HashSet::new();

                let now = now_str();
                let mut to_upsert = Vec::new();
                let mut rotated_passwords: HashMap<String, String> = HashMap::new();
                let mut added = 0usize;
                let mut updated = 0usize;
                let mut skipped = 0usize;

                for p in parsed {
                    let dedup_key =
                        format_proxy_endpoint_key(p.proxy_type, &p.addr, p.port, &p.username);
                    if !seen_in_batch.insert(dedup_key.clone()) {
                        skipped += 1;
                        continue;
                    }
                    if let Some(mut old) = existing_by_key.remove(&dedup_key) {
                        // 代理续费轮换密码时支持原位刷新凭据、重置测速态，并同步级联至已绑定该节点的账号
                        if old.password != p.password {
                            old.password = p.password.clone();
                            old.status = "untested".to_string();
                            old.latency_ms = 0;
                            old.last_error.clear();
                            if !note_clean.is_empty() {
                                old.note = note_clean.clone();
                            }
                            old.updated_at = now.clone();
                            rotated_passwords.insert(dedup_key, p.password);
                            to_upsert.push(old);
                            updated += 1;
                        } else {
                            skipped += 1;
                        }
                        continue;
                    }
                    to_upsert.push(ProxyPoolEntry {
                        id: uuid::Uuid::new_v4().to_string(),
                        name: format!("{}:{}", p.addr, p.port),
                        proxy_type: p.proxy_type,
                        addr: p.addr,
                        port: p.port,
                        username: p.username,
                        password: p.password,
                        status: "untested".to_string(),
                        latency_ms: 0,
                        last_checked_at: String::new(),
                        last_error: String::new(),
                        note: note_clean.clone(),
                        created_at: now.clone(),
                        updated_at: now.clone(),
                    });
                    added += 1;
                }

                if !to_upsert.is_empty() {
                    storage.upsert_proxy_pool_entries(&to_upsert)?;
                }

                // 若存在代理密码轮换，级联更新已绑定同 endpoint 的所有账号连接密码，防止续费换密后全批 407 掉线
                let mut synced_accounts = Vec::new();
                if !rotated_passwords.is_empty() {
                    for mut acc in storage.list_accounts()? {
                        let Some(ep) = account_proxy_endpoint_key(&acc.connection) else {
                            continue;
                        };
                        if let Some(new_pwd) = rotated_passwords.get(&ep) {
                            if acc.connection.password != *new_pwd {
                                acc.connection.password = new_pwd.clone();
                                acc.connection.password_required = false;
                                if let Some(fresh) = storage.update_account_connection(
                                    &acc.id,
                                    &acc.connection,
                                    &now,
                                )? {
                                    synced_accounts.push(fresh);
                                }
                            }
                        }
                    }
                }
                Ok((added, updated, skipped, existing.len() + added, synced_accounts))
            },
        )
        .await
        .map_err(|e| AppError::internal(format!("导入代理资产池线程异常: {e}")))??;

    let synced_count = synced_accounts.len();
    for acc in &synced_accounts {
        let _ = state.history_pool.evict(&acc.id).await;
        state.tasks.emit_account(acc);
    }

    if added > 0 || updated > 0 {
        let sync_note = if synced_count > 0 {
            format!("，级联刷新已绑账号密码 {synced_count} 个")
        } else {
            String::new()
        };
        state.tasks.append_audit_log(
            "-",
            "导入代理资产池",
            "成功",
            &format!("新增 {added} 条、更新密码 {updated} 条{sync_note}（跳过重复 {skipped} 条）"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "added": added,
        "updated": updated,
        "synced_accounts": synced_count,
        "skipped": skipped,
        "total": total,
    })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateProxyReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// 在线更新代理节点的备注或自定义名称（如供应商、地区与到期日标注；标签隔离主体禁止改动全局共享代理池）。
pub async fn update_proxy(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProxyReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权修改全局共享代理池节点备注",
        ));
    }
    if req.name.is_none() && req.note.is_none() {
        return Err(AppError::bad_request("请提供要更新的名称或备注"));
    }
    let clean_name: Option<String> = match req.name {
        Some(raw_name) => {
            let trimmed: String = raw_name
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect::<String>()
                .trim()
                .to_string();
            if trimmed.is_empty() {
                return Err(AppError::bad_request("代理节点名称不能为空"));
            }
            Some(trimmed)
        }
        None => None,
    };
    let clean_note: Option<String> = req.note.map(|n| {
        n.trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(160)
            .collect::<String>()
            .trim()
            .to_string()
    });
    let storage = state.storage.clone();
    let id_for_blocking = id.clone();
    let entry = tokio::task::spawn_blocking(move || -> AppResult<ProxyPoolEntry> {
        let now = now_str();
        storage
            .update_proxy_pool_meta(
                &id_for_blocking,
                clean_name.as_deref(),
                clean_note.as_deref(),
                &now,
            )?
            .ok_or_else(|| AppError::not_found("代理节点不存在"))
    })
    .await
    .map_err(|e| AppError::internal(format!("更新代理节点备注线程异常: {e}")))??;
    state.tasks.append_audit_log(
        "-",
        "更新代理节点备注",
        "成功",
        &format!("{} · 备注={}", entry.endpoint_key(), entry.note),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "id": entry.id,
        "name": entry.name,
        "note": entry.note,
        "updated_at": entry.updated_at,
    })))
}

pub async fn delete_proxy(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权删除全局共享代理池节点",
        ));
    }
    let storage = state.storage.clone();
    let id_for_blocking = id.clone();
    let label = tokio::task::spawn_blocking(move || -> AppResult<String> {
        let existing = storage.get_proxy_pool_entry(&id_for_blocking)?;
        let removed = storage.delete_proxy_pool_entry(&id_for_blocking)?;
        if !removed {
            return Err(AppError::not_found("代理节点不存在"));
        }
        Ok(existing
            .map(|p| p.endpoint_key())
            .unwrap_or(id_for_blocking))
    })
    .await
    .map_err(|e| AppError::internal(format!("删除代理节点线程异常: {e}")))??;
    state.tasks.append_audit_log(
        "-",
        "删除代理节点",
        "成功",
        &format!("已从代理池移除 {label}"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct BatchProxyNoteReq {
    pub ids: Vec<String>,
    #[serde(default)]
    pub note: String,
}

/// 批量更新勾选代理节点的备注（供应商 / 地区 / 到期日），标签隔离主体无权修改全局代理池。
pub async fn batch_update_proxy_note(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchProxyNoteReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权批量修改全局共享代理池备注",
        ));
    }
    if req.ids.len() > 2_000 {
        return Err(AppError::bad_request("单次最多批量更新 2000 条代理节点备注"));
    }
    let id_set: HashSet<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if id_set.is_empty() {
        return Err(AppError::bad_request("请先勾选要更新备注的代理节点"));
    }
    let note_clean: String = req
        .note
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect::<String>()
        .trim()
        .to_string();
    let storage = state.storage.clone();
    let note_for_blocking = note_clean.clone();
    let ids_vec: Vec<String> = id_set.into_iter().collect();
    let updated = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let now = now_str();
        storage.batch_update_proxy_pool_note(&ids_vec, &note_for_blocking, &now)
    })
    .await
    .map_err(|e| AppError::internal(format!("批量更新代理备注线程异常: {e}")))??;

    if updated > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量更新代理备注",
            "成功",
            &format!(
                "已更新 {updated} 条代理节点备注 → {}",
                if note_clean.is_empty() { "（清空）" } else { &note_clean }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "updated": updated,
        "note": note_clean,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeleteProxiesReq {
    pub ids: Vec<String>,
    /// 默认 true：自动跳过仍绑定账号中的节点防误删；设为 false 时强制移除所有勾选节点
    #[serde(default = "default_true_px")]
    pub skip_bound: bool,
}

/// 批量删除勾选的代理资产池节点（支持默认跳过仍在绑号的受保护节点），标签隔离主体无权删除全局池节点。
pub async fn batch_delete_proxies(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchDeleteProxiesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权批量删除全局共享代理池节点",
        ));
    }
    if req.ids.len() > 2_000 {
        return Err(AppError::bad_request("单次最多批量删除 2000 条代理节点"));
    }
    let id_set: HashSet<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if id_set.is_empty() {
        return Err(AppError::bad_request("请先勾选要删除的代理节点"));
    }
    let skip_bound = req.skip_bound;
    let storage = state.storage.clone();
    let (removed, skipped_bound) =
        tokio::task::spawn_blocking(move || -> AppResult<(usize, usize)> {
            let pool = storage.list_proxy_pool()?;
            let bound_counts = if skip_bound {
                let accounts = storage.list_accounts()?;
                compute_proxy_bound_counts(&accounts)
            } else {
                HashMap::new()
            };
            let mut removed = 0usize;
            let mut skipped_bound = 0usize;
            for p in pool {
                if !id_set.contains(&p.id) {
                    continue;
                }
                if skip_bound && bound_counts.get(&p.endpoint_key()).copied().unwrap_or(0) > 0 {
                    skipped_bound += 1;
                    continue;
                }
                if storage.delete_proxy_pool_entry(&p.id)? {
                    removed += 1;
                }
            }
            Ok((removed, skipped_bound))
        })
        .await
        .map_err(|e| AppError::internal(format!("批量删除代理节点线程异常: {e}")))??;

    if removed > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量删除代理节点",
            "成功",
            &format!(
                "已删除 {removed} 条勾选代理节点{}",
                if skipped_bound > 0 {
                    format!("（安全跳过仍绑号节点 {skipped_bound} 条）")
                } else {
                    String::new()
                }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "removed": removed,
        "skipped_bound": skipped_bound,
    })))
}

#[derive(Debug, Deserialize)]
pub struct TestProxiesReq {
    #[serde(default)]
    pub ids: Vec<String>,
}

/// 并发测试代理资产库连通性与延迟，并将结果持久化写回 `proxy_pool` 且记录操作人审计日志（标签隔离主体禁止改写全局代理池状态）。
pub async fn test_proxies(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<TestProxiesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权批量测速并改写全局共享代理池健康状态",
        ));
    }
    if req.ids.len() > 2_000 {
        return Err(AppError::bad_request("单次最多批量测速 2000 条代理节点"));
    }
    let id_filter: HashSet<String> = req
        .ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !req.ids.is_empty() && id_filter.is_empty() {
        return Err(AppError::bad_request("请提供有效的代理节点 ID"));
    }
    let storage = state.storage.clone();
    let filter_empty = id_filter.is_empty();
    let targets = tokio::task::spawn_blocking(move || -> AppResult<Vec<ProxyPoolEntry>> {
        let all = storage.list_proxy_pool()?;
        Ok(if id_filter.is_empty() {
            all
        } else {
            all.into_iter().filter(|p| id_filter.contains(&p.id)).collect()
        })
    })
    .await
    .map_err(|e| AppError::internal(format!("读取待测速代理池线程异常: {e}")))??;
    if targets.is_empty() {
        return Err(AppError::bad_request(if filter_empty {
            "代理池为空，请先导入代理节点"
        } else {
            "未找到匹配的代理节点，请刷新后重试"
        }));
    }
    if targets.len() > 2_000 {
        return Err(AppError::bad_request(
            "代理池节点超过 2000 条上限，请分批勾选执行批量测速",
        ));
    }

    struct AbortHandlesOnDrop(Vec<tokio::task::JoinHandle<Option<serde_json::Value>>>);
    impl Drop for AbortHandlesOnDrop {
        fn drop(&mut self) {
            for h in &self.0 {
                h.abort();
            }
        }
    }

    let sem = Arc::new(Semaphore::new(8));
    let mut guard = AbortHandlesOnDrop(Vec::with_capacity(targets.len()));
    for p in targets {
        let sem = Arc::clone(&sem);
        let storage = Arc::clone(&state.storage);
        let shutdown = state.shutdown_cancel.clone();
        guard.0.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return None,
                p = sem.acquire_owned() => match p {
                    Ok(v) => v,
                    Err(_) => return None,
                }
            };
            if shutdown.is_cancelled() {
                return None;
            }
            let cfg = ProxyConfig {
                proxy_type: p.proxy_type,
                addr: p.addr.clone(),
                port: p.port,
                username: p.username.clone(),
                password: p.password.clone(),
            };
            let res = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return None,
                r = test_proxy_connectivity(&cfg) => r,
            };
            let status = if res.ok { "ok" } else { "failed" };
            let err = if res.ok { String::new() } else { res.message.clone() };
            let pid = p.id.clone();
            let err_b = err.clone();
            let latency_ms = res.latency_ms;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = storage.update_proxy_pool_health(&pid, status, latency_ms, &err_b);
            })
            .await;
            Some(json!({
                "id": p.id,
                "endpoint": p.endpoint_key(),
                "ok": res.ok,
                "status": status,
                "latency_ms": res.latency_ms,
                "message": res.message,
            }))
        }));
    }

    let mut results = Vec::new();
    let handles = std::mem::take(&mut guard.0);
    let mut remaining_guard = AbortHandlesOnDrop(handles);
    while let Some(h) = remaining_guard.0.pop() {
        let joined = tokio::select! {
            biased;
            _ = state.shutdown_cancel.cancelled() => break,
            r = h => r,
        };
        if let Ok(Some(row)) = joined {
            results.push(row);
        }
    }
    drop(remaining_guard);
    let ok_count = results
        .iter()
        .filter(|r| r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    let total = results.len();
    let fail_count = total.saturating_sub(ok_count);
    state.tasks.append_audit_log(
        "-",
        "代理池并发测速",
        "成功",
        &format!("已测速 {total} 条代理节点（健康 {ok_count} / 失效 {fail_count}）"),
        &principal.username,
    );
    Ok(Json(json!({
        "total": total,
        "ok_count": ok_count,
        "fail_count": fail_count,
        "results": results,
    })))
}

/// 纯函数：从候选健康代理列表中选出当前绑号数最少且延迟最低的代理，实现天然负载均衡。
pub(crate) fn pick_least_loaded_proxy<'a>(
    candidates: &'a [ProxyPoolEntry],
    bound_counts: &HashMap<String, usize>,
) -> Option<&'a ProxyPoolEntry> {
    candidates.iter().min_by_key(|p| {
        let load = bound_counts.get(&p.endpoint_key()).copied().unwrap_or(0);
        let lat = if p.latency_ms == 0 { u64::MAX / 2 } else { p.latency_ms };
        (load, lat)
    })
}

/// 优先从与原代理相同地区/供应商批次（`note` 忽略大小写匹配）的健康候选中选择负载最轻节点，
/// 保持账号出口地区一致性以降低 Telegram 跨国跳 IP 风控；若同批次无可用余量则平滑回退至全局健康池。
/// 返回 `(选中节点, 是否命中同批次)`。
pub(crate) fn pick_least_loaded_proxy_preferring_batch<'a>(
    candidates: &'a [ProxyPoolEntry],
    bound_counts: &HashMap<String, usize>,
    preferred_note: &str,
) -> Option<(&'a ProxyPoolEntry, bool)> {
    let pref = preferred_note.trim();
    if !pref.is_empty() {
        let same_batch_pick = candidates
            .iter()
            .filter(|p| p.note.trim().eq_ignore_ascii_case(pref))
            .min_by_key(|p| {
                let load = bound_counts.get(&p.endpoint_key()).copied().unwrap_or(0);
                let lat = if p.latency_ms == 0 { u64::MAX / 2 } else { p.latency_ms };
                (load, lat)
            });
        if let Some(chosen) = same_batch_pick {
            return Some((chosen, true));
        }
    }
    pick_least_loaded_proxy(candidates, bound_counts).map(|p| (p, false))
}

/// 纯函数：从代理池中筛选可分配的候选节点（支持按可选 `proxy_ids` 仅从选定地区/供应商子集分配，自动剔除失效节点）。
pub(crate) fn select_assignable_proxies(
    pool: &[ProxyPoolEntry],
    proxy_ids: &[String],
    prefer_healthy: bool,
) -> Vec<ProxyPoolEntry> {
    let scoped: Vec<ProxyPoolEntry> = if proxy_ids.is_empty() {
        pool.to_vec()
    } else {
        let id_set: HashSet<&str> = proxy_ids
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        pool.iter()
            .filter(|p| id_set.contains(p.id.as_str()))
            .cloned()
            .collect()
    };
    if prefer_healthy {
        let ok_only: Vec<ProxyPoolEntry> = scoped
            .iter()
            .filter(|p| p.status == "ok")
            .cloned()
            .collect();
        if !ok_only.is_empty() {
            return ok_only;
        }
    }
    scoped
        .into_iter()
        .filter(|p| p.status != "failed")
        .collect()
}

#[derive(Debug, Deserialize)]
pub struct AssignFromPoolReq {
    pub account_ids: Vec<String>,
    #[serde(default = "default_true_px")]
    pub prefer_healthy: bool,
    /// 可选限定仅从指定代理节点 ID 子集（如特定地区/供应商）中均衡分配；留空表示从全池分配
    #[serde(default)]
    pub proxy_ids: Vec<String>,
}

fn default_true_px() -> bool {
    true
}

/// 从持久化代理池按「最少绑号 + 最低延迟」均衡策略为所选账号批量分配代理。
pub async fn assign_proxies_from_pool(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<AssignFromPoolReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次最多为 5000 个账号批量分配代理"));
    }
    if req.proxy_ids.len() > 2_000 {
        return Err(AppError::bad_request("单次最多指定 2000 条候选代理节点"));
    }
    let mut seen_ids = HashSet::new();
    let account_ids: Vec<String> = req
        .account_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_ids.insert(s.clone()))
        .collect();
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选需要分配代理的账号"));
    }
    let mut seen_pids = HashSet::new();
    let proxy_ids: Vec<String> = req
        .proxy_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_pids.insert(s.clone()))
        .collect();
    if !req.proxy_ids.is_empty() && proxy_ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的候选代理节点 ID"));
    }
    let scoped_proxy_count = proxy_ids.len();
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let prefer_healthy = req.prefer_healthy;

    let updated_accounts =
        tokio::task::spawn_blocking(move || -> AppResult<Vec<crate::models::AccountRecord>> {
            principal_for_blocking.ensure_account_ids_access(&storage, &account_ids)?;
            let pool = storage.list_proxy_pool()?;
            let healthy = select_assignable_proxies(&pool, &proxy_ids, prefer_healthy);
            if healthy.is_empty() {
                return Err(AppError::bad_request(if !proxy_ids.is_empty() {
                    "勾选的代理节点中无可用代理（已自动排除已失效节点或已删除节点）"
                } else {
                    "代理资产池中没有可用代理（请先导入并执行测速）"
                }));
            }

            let all_accounts = storage.list_accounts()?;
            let mut bound_counts = compute_active_proxy_bound_counts(&all_accounts);
            let now = now_str();
            let mut updated_accounts = Vec::with_capacity(account_ids.len());

            for aid in &account_ids {
                let Some(acc) = storage.get_account(aid)? else {
                    continue;
                };
                let is_active = is_account_active_for_proxy_routing(&acc);
                if is_active {
                    if let Some(old_ep) = account_proxy_endpoint_key(&acc.connection) {
                        if let Some(c) = bound_counts.get_mut(&old_ep) {
                            *c = c.saturating_sub(1);
                        }
                    }
                }
                let Some(chosen) = pick_least_loaded_proxy(&healthy, &bound_counts) else {
                    break;
                };
                let next_conn = AccountConnection {
                    mode: ConnectionMode::Proxy,
                    proxy_type: chosen.proxy_type,
                    addr: chosen.addr.clone(),
                    port: chosen.port,
                    username: chosen.username.clone(),
                    password: chosen.password.clone(),
                    password_required: false,
                };
                if let Some(fresh) = storage.update_account_connection(&acc.id, &next_conn, &now)? {
                    if is_active {
                        *bound_counts.entry(chosen.endpoint_key()).or_insert(0) += 1;
                    }
                    updated_accounts.push(fresh);
                }
            }
            Ok(updated_accounts)
        })
        .await
        .map_err(|e| AppError::internal(format!("代理池均衡分配线程异常: {e}")))??;

    let updated = updated_accounts.len();
    for acc in &updated_accounts {
        let _ = state.history_pool.evict(&acc.id).await;
        state.tasks.emit_account(acc);
    }

    if updated > 0 {
        state.tasks.append_audit_log(
            "-",
            "代理池均衡分配",
            "成功",
            &if scoped_proxy_count > 0 {
                format!("已从指定 {scoped_proxy_count} 条代理节点中为 {updated} 个账号均衡分配健康节点")
            } else {
                format!("已为 {updated} 个账号从代理池均衡分配健康节点")
            },
            &principal.username,
        );
    }
    Ok(Json(json!({ "updated": updated })))
}

#[derive(Debug, Deserialize)]
pub struct ReplaceFailedProxiesReq {
    /// 指定替换某条失效代理 ID；留空则自动迁移所有绑定在 `status == "failed"` 节点上的账号
    #[serde(default)]
    pub dead_proxy_id: Option<String>,
}

/// 坏代理一键故障迁移：将绑定在失效代理上的全部账号自动平滑切换至池中负载最轻的健康代理并断开旧连接。
pub async fn replace_failed_proxies(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ReplaceFailedProxiesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if let Some(ref raw_did) = req.dead_proxy_id {
        if !raw_did.is_empty() && raw_did.trim().is_empty() {
            return Err(AppError::bad_request("请提供有效的失效代理节点 ID"));
        }
    }
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let dead_proxy_id = req.dead_proxy_id;

    let (migrated_accounts, details) = tokio::task::spawn_blocking(
        move || -> AppResult<(Vec<crate::models::AccountRecord>, Vec<serde_json::Value>)> {
            let pool = storage.list_proxy_pool()?;
            let dead_ep_notes: HashMap<String, String> = if let Some(did) = dead_proxy_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let dead = storage
                    .get_proxy_pool_entry(did)?
                    .ok_or_else(|| AppError::not_found("指定的失效代理节点不存在"))?;
                HashMap::from([(dead.endpoint_key(), dead.note.trim().to_string())])
            } else {
                pool.iter()
                    .filter(|p| p.status == "failed")
                    .map(|p| (p.endpoint_key(), p.note.trim().to_string()))
                    .collect()
            };

            if dead_ep_notes.is_empty() {
                return Err(AppError::bad_request(
                    "当前代理池中没有标记为失效（failed）的代理节点，请先点击「全池测速」",
                ));
            }

            let mut healthy: Vec<ProxyPoolEntry> = pool
                .iter()
                .filter(|p| p.status == "ok" && !dead_ep_notes.contains_key(&p.endpoint_key()))
                .cloned()
                .collect();
            if healthy.is_empty() {
                healthy = pool
                    .iter()
                    .filter(|p| {
                        p.status != "failed" && !dead_ep_notes.contains_key(&p.endpoint_key())
                    })
                    .cloned()
                    .collect();
            }
            if healthy.is_empty() {
                return Err(AppError::bad_request(
                    "代理池中没有可接替的健康备用代理，请先导入并测速新的代理节点",
                ));
            }

            let accounts = storage.list_accounts()?;
            let mut bound_counts = compute_active_proxy_bound_counts(&accounts);
            let now = now_str();
            let mut migrated_accounts = Vec::new();
            let mut details: Vec<serde_json::Value> = Vec::new();

            for acc in accounts {
                if !principal_for_blocking.allows_account(&acc) {
                    continue;
                }
                if !is_account_active_for_proxy_routing(&acc) {
                    continue;
                }
                let Some(old_ep) = account_proxy_endpoint_key(&acc.connection) else {
                    continue;
                };
                let Some(old_note) = dead_ep_notes.get(&old_ep) else {
                    continue;
                };
                if let Some(c) = bound_counts.get_mut(&old_ep) {
                    *c = c.saturating_sub(1);
                }
                let Some((chosen, same_batch)) =
                    pick_least_loaded_proxy_preferring_batch(&healthy, &bound_counts, old_note)
                else {
                    break;
                };
                let new_ep = chosen.endpoint_key();
                let next_conn = AccountConnection {
                    mode: ConnectionMode::Proxy,
                    proxy_type: chosen.proxy_type,
                    addr: chosen.addr.clone(),
                    port: chosen.port,
                    username: chosen.username.clone(),
                    password: chosen.password.clone(),
                    password_required: false,
                };
                if let Some(fresh) = storage.update_account_connection(&acc.id, &next_conn, &now)? {
                    *bound_counts.entry(new_ep.clone()).or_insert(0) += 1;
                    details.push(json!({
                        "account_id": fresh.id,
                        "phone": fresh.phone,
                        "from": old_ep,
                        "to": new_ep,
                        "same_batch": same_batch,
                    }));
                    migrated_accounts.push(fresh);
                }
            }
            Ok((migrated_accounts, details))
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("坏代理故障迁移线程异常: {e}")))??;

    let replaced = migrated_accounts.len();
    for acc in &migrated_accounts {
        let _ = state.history_pool.evict(&acc.id).await;
        state.tasks.emit_account(acc);
    }

    if replaced > 0 {
        state.tasks.append_audit_log(
            "-",
            "坏代理自动切换",
            "成功",
            &format!("已将 {replaced} 个受影响账号平滑迁移至健康备用代理"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "replaced": replaced,
        "details": details,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchMigrateProxiesReq {
    /// 需要迁出绑定账号的源代理节点 ID 列表（如多选高风险节点或共用同一出口 IP 的冗余节点）
    pub proxy_ids: Vec<String>,
    /// 禁止作为迁入目标的代理节点 ID 列表（如撞 IP 组中保留的主节点，防止账号又迁回同一公网出口 IP）
    #[serde(default)]
    pub exclude_proxy_ids: Vec<String>,
}

/// 批量迁移指定代理节点集合上的全部受权活跃账号至其他健康代理，并严格避开 `exclude_proxy_ids`（用于撞 IP 冗余隔离与多选节点分流）。
pub async fn migrate_proxies_batch(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchMigrateProxiesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.proxy_ids.len() > 500 || req.exclude_proxy_ids.len() > 500 {
        return Err(AppError::bad_request("单次批量迁移代理节点数量最多支持 500 条"));
    }
    let source_ids: HashSet<String> = req
        .proxy_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if source_ids.is_empty() {
        return Err(AppError::bad_request("请至少指定一条需要迁移绑定账号的代理节点"));
    }
    let extra_exclude_ids: HashSet<String> = req
        .exclude_proxy_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();

    let (migrated_accounts, details) = tokio::task::spawn_blocking(
        move || -> AppResult<(Vec<crate::models::AccountRecord>, Vec<serde_json::Value>)> {
            let pool = storage.list_proxy_pool()?;
            let source_ep_notes: HashMap<String, String> = pool
                .iter()
                .filter(|p| source_ids.contains(&p.id))
                .map(|p| (p.endpoint_key(), p.note.trim().to_string()))
                .collect();
            if source_ep_notes.is_empty() {
                return Err(AppError::not_found("未找到指定的源代理节点"));
            }
            let mut forbidden_endpoints: HashSet<String> =
                source_ep_notes.keys().cloned().collect();
            for p in &pool {
                if extra_exclude_ids.contains(&p.id) {
                    forbidden_endpoints.insert(p.endpoint_key());
                }
            }

            let mut healthy: Vec<ProxyPoolEntry> = pool
                .iter()
                .filter(|p| p.status == "ok" && !forbidden_endpoints.contains(&p.endpoint_key()))
                .cloned()
                .collect();
            if healthy.is_empty() {
                healthy = pool
                    .iter()
                    .filter(|p| {
                        p.status != "failed" && !forbidden_endpoints.contains(&p.endpoint_key())
                    })
                    .cloned()
                    .collect();
            }
            if healthy.is_empty() {
                return Err(AppError::bad_request(
                    "除待隔离/同出口节点外，代理池中没有可接替的其他健康备用代理，请先补充新出口代理节点",
                ));
            }

            let accounts = storage.list_accounts()?;
            let mut bound_counts = compute_active_proxy_bound_counts(&accounts);
            let now = now_str();
            let mut migrated_accounts = Vec::new();
            let mut details: Vec<serde_json::Value> = Vec::new();

            for acc in accounts {
                if !principal_for_blocking.allows_account(&acc) {
                    continue;
                }
                if !is_account_active_for_proxy_routing(&acc) {
                    continue;
                }
                let Some(old_ep) = account_proxy_endpoint_key(&acc.connection) else {
                    continue;
                };
                let Some(old_note) = source_ep_notes.get(&old_ep) else {
                    continue;
                };
                if let Some(c) = bound_counts.get_mut(&old_ep) {
                    *c = c.saturating_sub(1);
                }
                let Some((chosen, same_batch)) =
                    pick_least_loaded_proxy_preferring_batch(&healthy, &bound_counts, old_note)
                else {
                    break;
                };
                let new_ep = chosen.endpoint_key();
                let next_conn = AccountConnection {
                    mode: ConnectionMode::Proxy,
                    proxy_type: chosen.proxy_type,
                    addr: chosen.addr.clone(),
                    port: chosen.port,
                    username: chosen.username.clone(),
                    password: chosen.password.clone(),
                    password_required: false,
                };
                if let Some(fresh) = storage.update_account_connection(&acc.id, &next_conn, &now)? {
                    *bound_counts.entry(new_ep.clone()).or_insert(0) += 1;
                    details.push(json!({
                        "account_id": fresh.id,
                        "phone": fresh.phone,
                        "from": old_ep,
                        "to": new_ep,
                        "same_batch": same_batch,
                    }));
                    migrated_accounts.push(fresh);
                }
            }
            Ok((migrated_accounts, details))
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("批量迁移代理绑定账号线程异常: {e}")))??;

    let replaced = migrated_accounts.len();
    for acc in &migrated_accounts {
        let _ = state.history_pool.evict(&acc.id).await;
        state.tasks.emit_account(acc);
    }

    if replaced > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量迁移代理绑号",
            "成功",
            &format!("已将 {replaced} 个账号从指定/撞IP代理节点平滑分流至独立健康代理"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "replaced": replaced,
        "details": details,
    })))
}

/// 批量清理状态为 `failed` 且当前未绑定任何账号的闲置失效代理节点（安全保护仍在使用的节点；标签隔离主体无权操作全局池）。
pub async fn prune_failed_proxies(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权批量清理全局共享代理池",
        ));
    }
    let storage = state.storage.clone();
    let (removed, skipped_bound) =
        tokio::task::spawn_blocking(move || -> AppResult<(usize, usize)> {
            let pool = storage.list_proxy_pool()?;
            let accounts = storage.list_accounts()?;
            let bound_counts = compute_proxy_bound_counts(&accounts);
            let mut removed = 0usize;
            let mut skipped_bound = 0usize;
            for p in pool {
                if p.status != "failed" {
                    continue;
                }
                let bound = bound_counts.get(&p.endpoint_key()).copied().unwrap_or(0);
                if bound > 0 {
                    skipped_bound += 1;
                    continue;
                }
                if storage.delete_proxy_pool_entry(&p.id)? {
                    removed += 1;
                }
            }
            Ok((removed, skipped_bound))
        })
        .await
        .map_err(|e| AppError::internal(format!("批量清理失效代理线程异常: {e}")))??;
    if removed > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量清理失效代理",
            "成功",
            &format!("已移除 {removed} 条未绑号失效代理（跳过仍在绑号中的 {skipped_bound} 条）"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "removed": removed,
        "skipped_bound": skipped_bound,
    })))
}

#[derive(Debug, Deserialize)]
pub struct RebalanceProxiesReq {
    /// 每个代理节点期望保留的最大绑号密度（默认 4，对应前端 `≥5` 高密度连坐预警阈值；允许范围 1–50）
    #[serde(default)]
    pub max_per_proxy: Option<usize>,
}

/// 纯函数规划器：将绑定密度超过 `max_per_proxy` 的过载节点超额账号，按最少负载 + 最低延迟策略
/// 平滑分流至池内仍有余量（`< max_per_proxy`）的健康代理节点（严禁引发新的过载，严格遵守标签隔离权限）。
///
/// 返回 `(待迁移更新列表 (更新后账号, 原出口, 新出口), 分流后仍超过阈值的节点数)`。
pub(crate) fn plan_proxy_rebalance(
    accounts: &[crate::models::AccountRecord],
    pool: &[ProxyPoolEntry],
    max_per_proxy: usize,
    principal: &AuthPrincipal,
) -> (Vec<(crate::models::AccountRecord, String, String)>, usize) {
    let cap = max_per_proxy.clamp(1, 50);
    // 仅统计与迁移活跃账号（排除「登录失效」「疑似冻结」僵尸号），避免把珍贵健康代理配额浪费给已失效账号
    let mut bound_counts = compute_active_proxy_bound_counts(accounts);
    let ok_only: Vec<ProxyPoolEntry> = pool.iter().filter(|p| p.status == "ok").cloned().collect();
    let healthy: Vec<ProxyPoolEntry> = if ok_only.is_empty() {
        pool.iter().filter(|p| p.status != "failed").cloned().collect()
    } else {
        ok_only
    };
    let count_remaining = |counts: &HashMap<String, usize>,
                           planned: &[(crate::models::AccountRecord, String, String)]|
     -> usize {
        if !principal.is_account_scoped() {
            return counts.values().filter(|&&c| c > cap).count();
        }
        // 标签隔离模式下仅统计仍包含受权活跃账号的过载节点，避免泄露其他团队专属节点的负载元数据
        let moved_ep_by_id: HashMap<&str, &str> = planned
            .iter()
            .map(|(a, _, to_ep)| (a.id.as_str(), to_ep.as_str()))
            .collect();
        let mut scoped_eps: HashSet<String> = HashSet::new();
        for acc in accounts {
            if matches!(acc.status.as_str(), "登录失效" | "疑似冻结")
                || !principal.allows_account(acc)
            {
                continue;
            }
            if let Some(&to_ep) = moved_ep_by_id.get(acc.id.as_str()) {
                scoped_eps.insert(to_ep.to_string());
            } else if let Some(ep) = account_proxy_endpoint_key(&acc.connection) {
                scoped_eps.insert(ep);
            }
        }
        scoped_eps
            .into_iter()
            .filter(|ep| counts.get(ep).copied().unwrap_or(0) > cap)
            .count()
    };

    if healthy.is_empty() {
        let remaining = count_remaining(&bound_counts, &[]);
        return (Vec::new(), remaining);
    }

    // 按当前超载严重程度降序排列待分流节点，优先缓解最拥挤出口
    let mut overloaded_eps: Vec<(String, usize)> = bound_counts
        .iter()
        .filter(|(_, cnt)| **cnt > cap)
        .map(|(ep, &cnt)| (ep.clone(), cnt))
        .collect();
    overloaded_eps.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let pool_note_by_ep: HashMap<String, String> = pool
        .iter()
        .map(|p| (p.endpoint_key(), p.note.trim().to_string()))
        .collect();

    let now = now_str();
    let mut moves: Vec<(crate::models::AccountRecord, String, String)> = Vec::new();
    for (ep, _) in overloaded_eps {
        let cur_load = bound_counts.get(&ep).copied().unwrap_or(0);
        if cur_load <= cap {
            continue;
        }
        let mut excess = cur_load - cap;
        let old_note = pool_note_by_ep.get(&ep).map(String::as_str).unwrap_or("");
        for acc in accounts {
            if excess == 0 {
                break;
            }
            if matches!(acc.status.as_str(), "登录失效" | "疑似冻结")
                || !principal.allows_account(acc)
            {
                continue;
            }
            let Some(acc_ep) = account_proxy_endpoint_key(&acc.connection) else {
                continue;
            };
            if acc_ep != ep {
                continue;
            }
            let eligible_targets: Vec<ProxyPoolEntry> = healthy
                .iter()
                .filter(|p| {
                    let pep = p.endpoint_key();
                    pep != ep && bound_counts.get(&pep).copied().unwrap_or(0) < cap
                })
                .cloned()
                .collect();
            let Some((chosen, _)) =
                pick_least_loaded_proxy_preferring_batch(&eligible_targets, &bound_counts, old_note)
            else {
                // 池内所有健康节点均已达到 cap 上限，立即停止防止制造新过载
                let remaining = count_remaining(&bound_counts, &moves);
                return (moves, remaining);
            };
            let new_ep = chosen.endpoint_key();
            let mut next_acc = acc.clone();
            next_acc.connection = AccountConnection {
                mode: ConnectionMode::Proxy,
                proxy_type: chosen.proxy_type,
                addr: chosen.addr.clone(),
                port: chosen.port,
                username: chosen.username.clone(),
                password: chosen.password.clone(),
                password_required: false,
            };
            next_acc.updated_at = now.clone();
            if let Some(c) = bound_counts.get_mut(&ep) {
                *c = c.saturating_sub(1);
            }
            *bound_counts.entry(new_ep.clone()).or_insert(0) += 1;
            excess -= 1;
            moves.push((next_acc, ep.clone(), new_ep));
        }
    }

    let remaining = count_remaining(&bound_counts, &moves);
    (moves, remaining)
}

/// 一键均衡分流过载代理：将高密度（默认 `> 4` 号/IP）节点上的超额账号自动迁移至健康空闲节点并断开旧连接。
pub async fn rebalance_overloaded_proxies(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<RebalanceProxiesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if let Some(v) = req.max_per_proxy {
        if !(1..=50).contains(&v) {
            return Err(AppError::bad_request("单节点目标绑号上限需在 1–50 之间"));
        }
    }
    let max_per_proxy = req.max_per_proxy.unwrap_or(4);
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();

    let (migrated_accounts, details, remaining_overloaded) = tokio::task::spawn_blocking(
        move || -> AppResult<(Vec<crate::models::AccountRecord>, Vec<serde_json::Value>, usize)> {
            let pool = storage.list_proxy_pool()?;
            if pool.is_empty() {
                return Err(AppError::bad_request("代理资产池为空，请先导入并测速健康备用代理"));
            }
            let accounts = storage.list_accounts()?;
            let (planned, remaining) =
                plan_proxy_rebalance(&accounts, &pool, max_per_proxy, &principal_for_blocking);
            let mut updated_accounts = Vec::with_capacity(planned.len());
            let mut details = Vec::with_capacity(planned.len());
            for (acc, from_ep, to_ep) in planned {
                if let Some(fresh) =
                    storage.update_account_connection(&acc.id, &acc.connection, &acc.updated_at)?
                {
                    details.push(json!({
                        "account_id": fresh.id,
                        "phone": fresh.phone,
                        "from": from_ep,
                        "to": to_ep,
                    }));
                    updated_accounts.push(fresh);
                }
            }
            Ok((updated_accounts, details, remaining))
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("代理过载均衡分流线程异常: {e}")))??;

    let rebalanced = migrated_accounts.len();
    for acc in &migrated_accounts {
        let _ = state.history_pool.evict(&acc.id).await;
        state.tasks.emit_account(acc);
    }

    if rebalanced > 0 {
        state.tasks.append_audit_log(
            "-",
            "代理过载均衡分流",
            "成功",
            &format!(
                "已将 {rebalanced} 个超载账号分流至空闲健康代理（目标上限 ≤{max_per_proxy} 号/节点，剩余超载节点 {remaining_overloaded} 个）"
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "rebalanced": rebalanced,
        "remaining_overloaded": remaining_overloaded,
        "max_per_proxy": max_per_proxy,
        "details": details,
    })))
}

/// 纯函数规划器：从已绑定独立代理的账号配置反向提取未入池的代理节点（按 `endpoint_key` 去重；
/// 若账号端已更新密码且非空则同步原位刷新池内密码并重置测速态，自动跳过直连/全局/非法代理）。
///
/// 返回 `(待入库或更新条目, 新增条数, 刷新密码条数, 已存在跳过条数)`。
pub(crate) fn plan_proxy_sync_from_accounts(
    accounts: &[crate::models::AccountRecord],
    existing_pool: &[ProxyPoolEntry],
) -> (Vec<ProxyPoolEntry>, usize, usize, usize) {
    let mut existing_by_key: HashMap<String, ProxyPoolEntry> = existing_pool
        .iter()
        .map(|p| (p.endpoint_key(), p.clone()))
        .collect();

    // 按 endpoint_key 归并所有账号上的合法独立代理（同 endpoint 多号时优先保留非空密码）
    let mut candidate_order: Vec<String> = Vec::new();
    let mut candidates: HashMap<String, ProxyConfig> = HashMap::new();
    for acc in accounts {
        if acc.connection.mode != ConnectionMode::Proxy {
            continue;
        }
        let cfg = ProxyConfig {
            proxy_type: acc.connection.proxy_type,
            addr: acc.connection.addr.trim().to_string(),
            port: acc.connection.port,
            username: acc.connection.username.trim().to_string(),
            password: acc.connection.password.clone(),
        };
        if validate_proxy(&cfg).is_err() {
            continue;
        }
        let ep = format_proxy_endpoint_key(cfg.proxy_type, &cfg.addr, cfg.port, &cfg.username);
        match candidates.get_mut(&ep) {
            Some(prev) => {
                if prev.password.is_empty() && !cfg.password.is_empty() {
                    prev.password = cfg.password;
                }
            }
            None => {
                candidate_order.push(ep.clone());
                candidates.insert(ep, cfg);
            }
        }
    }

    let now = now_str();
    let mut to_upsert: Vec<ProxyPoolEntry> = Vec::new();
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut skipped = 0usize;

    for ep in candidate_order {
        let Some(cfg) = candidates.remove(&ep) else {
            continue;
        };
        if let Some(mut old) = existing_by_key.remove(&ep) {
            if !cfg.password.is_empty() && old.password != cfg.password {
                old.password = cfg.password;
                old.status = "untested".to_string();
                old.latency_ms = 0;
                old.last_error.clear();
                old.updated_at = now.clone();
                to_upsert.push(old);
                updated += 1;
            } else {
                skipped += 1;
            }
        } else {
            to_upsert.push(ProxyPoolEntry {
                id: uuid::Uuid::new_v4().to_string(),
                name: format!("{}:{}", cfg.addr, cfg.port),
                proxy_type: cfg.proxy_type,
                addr: cfg.addr,
                port: cfg.port,
                username: cfg.username,
                password: cfg.password,
                status: "untested".to_string(),
                latency_ms: 0,
                last_checked_at: String::new(),
                last_error: String::new(),
                note: "从账号反向纳管".to_string(),
                created_at: now.clone(),
                updated_at: now.clone(),
            });
            added += 1;
        }
    }

    (to_upsert, added, updated, skipped)
}

/// 从已绑定独立代理的账号配置一键反向纳管入持久化代理资产池（便于后续全池测速、定时巡检、坏代理自动迁移与过载均衡分流）。
pub async fn sync_proxies_from_accounts(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权向全局共享代理池同步代理节点",
        ));
    }
    let storage = state.storage.clone();
    let (added, updated, skipped, total) =
        tokio::task::spawn_blocking(move || -> AppResult<(usize, usize, usize, usize)> {
            let accounts = storage.list_accounts()?;
            let existing = storage.list_proxy_pool()?;
            let (to_upsert, added, updated, skipped) =
                plan_proxy_sync_from_accounts(&accounts, &existing);
            if !to_upsert.is_empty() {
                storage.upsert_proxy_pool_entries(&to_upsert)?;
            }
            Ok((added, updated, skipped, existing.len() + added))
        })
        .await
        .map_err(|e| AppError::internal(format!("反向纳管账号代理线程异常: {e}")))??;

    if added > 0 || updated > 0 {
        state.tasks.append_audit_log(
            "-",
            "从账号反向纳管代理",
            "成功",
            &format!(
                "新增入池 {added} 条{}，已存在跳过 {skipped} 条（当前总计 {total} 条）",
                if updated > 0 {
                    format!("，更新密码 {updated} 条")
                } else {
                    String::new()
                }
            ),
            &principal.username,
        );
    }

    Ok(Json(json!({
        "added": added,
        "updated": updated,
        "skipped": skipped,
        "total": total,
    })))
}

/// 聚合统计不同代理节点中探测到相同真实公网出口 IP 的碰撞组（按碰撞节点数降序排列）。
pub(crate) fn compute_duplicate_exit_ip_groups(
    results: &[(String, String, Option<String>)],
) -> Vec<serde_json::Value> {
    let mut by_ip: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (pid, ep, ip_opt) in results {
        if let Some(ip) = ip_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            by_ip
                .entry(ip.to_string())
                .or_default()
                .push((pid.clone(), ep.clone()));
        }
    }
    let mut groups: Vec<(String, Vec<(String, String)>)> = by_ip
        .into_iter()
        .filter(|(_, list)| list.len() >= 2)
        .collect();
    groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    groups
        .into_iter()
        .map(|(ip, list)| {
            let proxy_ids: Vec<String> = list.iter().map(|(id, _)| id.clone()).collect();
            let endpoints: Vec<String> = list.iter().map(|(_, ep)| ep.clone()).collect();
            json!({
                "exit_ip": ip,
                "count": list.len(),
                "proxy_ids": proxy_ids,
                "endpoints": endpoints,
            })
        })
        .collect()
}

#[derive(Debug, Deserialize)]
pub struct ProbeExitIpsReq {
    #[serde(default)]
    pub ids: Vec<String>,
}

/// 并发探测代理节点真实公网出口 IP 并自动检出“不同端口/地址实际共用同一上游出口 IP”的连坐风控碰撞组（单次上限 50 条）。
pub async fn probe_proxy_exit_ips(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ProbeExitIpsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权探测全局共享代理池出口 IP",
        ));
    }
    if req.ids.len() > 50 {
        return Err(AppError::bad_request(
            "单次出口 IP 探测最多勾选 50 条代理节点，请分批勾选排查",
        ));
    }
    let id_filter: HashSet<String> = req
        .ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !req.ids.is_empty() && id_filter.is_empty() {
        return Err(AppError::bad_request("请提供有效的代理节点 ID"));
    }

    let storage = state.storage.clone();
    let targets = tokio::task::spawn_blocking(move || -> AppResult<Vec<ProxyPoolEntry>> {
        let all = storage.list_proxy_pool()?;
        let filtered: Vec<ProxyPoolEntry> = if id_filter.is_empty() {
            all.into_iter()
                .filter(|p| p.status != "failed")
                .take(50)
                .collect()
        } else {
            all.into_iter()
                .filter(|p| id_filter.contains(&p.id))
                .take(50)
                .collect()
        };
        Ok(filtered)
    })
    .await
    .map_err(|e| AppError::internal(format!("读取代理资产池线程异常: {e}")))??;

    if targets.is_empty() {
        return Err(AppError::bad_request("暂无可探测的非失效代理节点"));
    }

    struct AbortProbeOnDrop(
        Vec<tokio::task::JoinHandle<Option<(String, String, Result<(String, u64), String>)>>>,
    );
    impl Drop for AbortProbeOnDrop {
        fn drop(&mut self) {
            for h in &self.0 {
                h.abort();
            }
        }
    }

    let sem = Arc::new(Semaphore::new(8));
    let mut guard = AbortProbeOnDrop(Vec::with_capacity(targets.len()));
    for p in targets {
        let sem_c = Arc::clone(&sem);
        let shutdown = state.shutdown_cancel.clone();
        guard.0.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return None,
                v = sem_c.acquire_owned() => match v {
                    Ok(p) => p,
                    Err(_) => return None,
                }
            };
            if shutdown.is_cancelled() {
                return None;
            }
            let ep = p.endpoint_key();
            let cfg = ProxyConfig {
                proxy_type: p.proxy_type,
                addr: p.addr,
                port: p.port,
                username: p.username,
                password: p.password,
            };
            let res = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return None,
                r = probe_proxy_exit_ip(&cfg) => r,
            };
            Some((p.id, ep, res))
        }));
    }

    let mut rows = Vec::new();
    let mut for_dup: Vec<(String, String, Option<String>)> = Vec::new();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let handles = std::mem::take(&mut guard.0);
    let mut remaining_guard = AbortProbeOnDrop(handles);
    while let Some(h) = remaining_guard.0.pop() {
        let joined = tokio::select! {
            biased;
            _ = state.shutdown_cancel.cancelled() => break,
            r = h => r,
        };
        if let Ok(Some((id, ep, outcome))) = joined {
            match outcome {
                Ok((ip, ms)) => {
                    succeeded += 1;
                    for_dup.push((id.clone(), ep.clone(), Some(ip.clone())));
                    rows.push(json!({
                        "id": id,
                        "endpoint": ep,
                        "ok": true,
                        "exit_ip": ip,
                        "latency_ms": ms,
                        "error": "",
                    }));
                }
                Err(err) => {
                    failed += 1;
                    for_dup.push((id.clone(), ep.clone(), None));
                    rows.push(json!({
                        "id": id,
                        "endpoint": ep,
                        "ok": false,
                        "exit_ip": null,
                        "latency_ms": 0,
                        "error": err,
                    }));
                }
            }
        }
    }
    drop(remaining_guard);

    let duplicate_groups = compute_duplicate_exit_ip_groups(&for_dup);
    state.tasks.append_audit_log(
        "-",
        "代理出口 IP 与撞 IP 排查",
        "成功",
        &format!(
            "探测 {} 条（成功 {} · 失败 {}），检出撞 IP 碰撞组 {} 组",
            rows.len(),
            succeeded,
            failed,
            duplicate_groups.len()
        ),
        &principal.username,
    );

    Ok(Json(json!({
        "probed": rows.len(),
        "succeeded": succeeded,
        "failed": failed,
        "results": rows,
        "duplicate_groups": duplicate_groups,
        "duplicate_ip_count": duplicate_groups.len(),
    })))
}

pub const PROXY_PATROL_FAIL_STREAKS_META_KEY: &str = "proxy_patrol_fail_streaks_json";
pub const PROXY_PATROL_LAST_SUMMARY_META_KEY: &str = "proxy_patrol_last_summary_json";

/// 纯函数：根据本轮巡检结果 `(proxy_id, ok)` 更新连续失联计数，返回 `(更新后的失联计数表, 本轮达到阈值触发自愈的 proxy_id 集合)`。
/// - 连通恢复立即清零计数；已不在本轮池中的历史已删代理自动剔除，防止脏键长期堆积。
pub(crate) fn compute_proxy_patrol_fail_streaks(
    prev: &HashMap<String, u8>,
    results: &[(String, bool)],
    threshold: u8,
) -> (HashMap<String, u8>, HashSet<String>) {
    let eff_threshold = threshold.clamp(1, 5);
    let mut next: HashMap<String, u8> = HashMap::new();
    let mut tripped: HashSet<String> = HashSet::new();
    for (pid, ok) in results {
        let id = pid.trim();
        if id.is_empty() {
            continue;
        }
        if *ok {
            continue;
        }
        let streak = prev.get(id).copied().unwrap_or(0).saturating_add(1);
        next.insert(id.to_string(), streak);
        if streak >= eff_threshold {
            tripped.insert(id.to_string());
        }
    }
    (next, tripped)
}

/// 同步规划并落盘执行坏代理自动热切换自愈：
/// 仅将绑定在已达连续失联阈值且状态为 `failed` 的代理上的活跃账号迁移至健康低载代理，
/// 优先选择同批次/同供应商备注（`note`）的健康代理以维持地域一致性，无同批次健康节点时回落至全池最轻负载健康代理。
pub(crate) fn plan_and_apply_proxy_auto_failover(
    storage: &crate::storage::Storage,
    tripped_proxy_ids: &HashSet<String>,
) -> AppResult<(Vec<crate::models::AccountRecord>, Vec<serde_json::Value>)> {
    if tripped_proxy_ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let pool = storage.list_proxy_pool()?;
    let mut dead_ep_notes: HashMap<String, String> = HashMap::new();
    for p in &pool {
        if tripped_proxy_ids.contains(&p.id) && p.status == "failed" {
            dead_ep_notes.insert(p.endpoint_key(), p.note.trim().to_string());
        }
    }
    if dead_ep_notes.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let healthy: Vec<ProxyPoolEntry> = pool
        .iter()
        .filter(|p| p.status == "ok" && !dead_ep_notes.contains_key(&p.endpoint_key()))
        .cloned()
        .collect();
    if healthy.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let accounts = storage.list_accounts()?;
    let mut bound_counts = compute_active_proxy_bound_counts(&accounts);
    let now = now_str();
    let mut migrated_accounts = Vec::new();
    let mut details: Vec<serde_json::Value> = Vec::new();

    for acc in accounts {
        if !is_account_active_for_proxy_routing(&acc) {
            continue;
        }
        let Some(old_ep) = account_proxy_endpoint_key(&acc.connection) else {
            continue;
        };
        let Some(old_note) = dead_ep_notes.get(&old_ep) else {
            continue;
        };
        if let Some(c) = bound_counts.get_mut(&old_ep) {
            *c = c.saturating_sub(1);
        }
        // 优先匹配同备注/供应商批次的健康低载节点，保持区域/IP段一致性
        let Some((chosen, same_batch)) =
            pick_least_loaded_proxy_preferring_batch(&healthy, &bound_counts, old_note)
        else {
            break;
        };
        let new_ep = chosen.endpoint_key();
        let next_conn = AccountConnection {
            mode: ConnectionMode::Proxy,
            proxy_type: chosen.proxy_type,
            addr: chosen.addr.clone(),
            port: chosen.port,
            username: chosen.username.clone(),
            password: chosen.password.clone(),
            password_required: false,
        };
        if let Some(fresh) = storage.update_account_connection(&acc.id, &next_conn, &now)? {
            *bound_counts.entry(new_ep.clone()).or_insert(0) += 1;
            details.push(json!({
                "account_id": fresh.id,
                "phone": fresh.phone,
                "from": old_ep,
                "to": new_ep,
                "same_batch": same_batch,
            }));
            migrated_accounts.push(fresh);
        }
    }

    Ok((migrated_accounts, details))
}

/// 执行一轮代理池健康巡检（可选连续失联自动热切换自愈），供后台定时调度与手动触发接口共用。
pub(crate) async fn run_proxy_pool_patrol(
    storage: Arc<crate::storage::Storage>,
    tasks: Arc<crate::tasks::TaskManager>,
    history_pool: Arc<crate::telegram::history_ops::HistoryClientPool>,
    cancel: tokio_util::sync::CancellationToken,
    auto_failover: bool,
    failover_threshold: u8,
    operator: &str,
) -> AppResult<serde_json::Value> {
    let st_list = Arc::clone(&storage);
    let targets = tokio::task::spawn_blocking(move || st_list.list_proxy_pool())
        .await
        .map_err(|e| AppError::internal(format!("读取代理池线程异常: {e}")))??;
    if targets.is_empty() {
        return Ok(json!({
            "ok": true,
            "checked_at": now_str(),
            "total": 0,
            "ok_count": 0,
            "fail_count": 0,
            "tripped_count": 0,
            "migrated_accounts": 0,
            "auto_failover": auto_failover,
            "details": [],
        }));
    }

    if cancel.is_cancelled() {
        return Ok(json!({
            "ok": false,
            "cancelled": true,
            "checked_at": now_str(),
            "total": 0,
            "ok_count": 0,
            "fail_count": 0,
            "tripped_count": 0,
            "migrated_accounts": 0,
            "auto_failover": auto_failover,
            "details": [],
        }));
    }

    struct AbortPatrolOnDrop(Vec<tokio::task::JoinHandle<Option<(String, bool)>>>);
    impl Drop for AbortPatrolOnDrop {
        fn drop(&mut self) {
            for h in &self.0 {
                h.abort();
            }
        }
    }

    let capped: Vec<ProxyPoolEntry> = targets.into_iter().take(2_000).collect();
    let sem = Arc::new(Semaphore::new(6));
    let mut handle_guard = AbortPatrolOnDrop(Vec::with_capacity(capped.len()));
    for p in capped {
        let sem = Arc::clone(&sem);
        let st = Arc::clone(&storage);
        let cancel_c = cancel.clone();
        handle_guard.0.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = cancel_c.cancelled() => return None,
                p = sem.acquire_owned() => p.ok()?,
            };
            if cancel_c.is_cancelled() {
                return None;
            }
            let cfg = ProxyConfig {
                proxy_type: p.proxy_type,
                addr: p.addr.clone(),
                port: p.port,
                username: p.username.clone(),
                password: p.password.clone(),
            };
            let res = tokio::select! {
                biased;
                _ = cancel_c.cancelled() => return None,
                r = test_proxy_connectivity(&cfg) => r,
            };
            let status = if res.ok { "ok" } else { "failed" };
            let err = if res.ok { String::new() } else { res.message.clone() };
            let pid = p.id.clone();
            let latency_ms = res.latency_ms;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = st.update_proxy_pool_health(&pid, status, latency_ms, &err);
            })
            .await;
            Some((p.id, res.ok))
        }));
    }

    let mut results: Vec<(String, bool)> = Vec::with_capacity(handle_guard.0.len());
    let mut cancelled_midway = false;
    while let Some(h) = handle_guard.0.pop() {
        let abort_h = h.abort_handle();
        let joined = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled_midway = true;
                abort_h.abort();
                break;
            }
            r = h => r,
        };
        if let Ok(Some(item)) = joined {
            results.push(item);
        }
    }
    drop(handle_guard);
    if cancelled_midway || cancel.is_cancelled() {
        // 中途因停机取消时严禁用残缺探测结果覆写连续失联台账与上次完整巡检摘要，防止未测节点的故障计数被误清零
        return Ok(json!({
            "ok": false,
            "cancelled": true,
            "checked_at": now_str(),
            "total": results.len(),
            "ok_count": results.iter().filter(|(_, ok)| *ok).count(),
            "fail_count": results.iter().filter(|(_, ok)| !*ok).count(),
            "tripped_count": 0,
            "migrated_accounts": 0,
            "auto_failover": auto_failover,
            "details": [],
        }));
    }

    let total = results.len();
    let ok_count = results.iter().filter(|(_, ok)| *ok).count();
    let fail_count = total.saturating_sub(ok_count);
    let threshold = failover_threshold.clamp(1, 5);

    let st_post = Arc::clone(&storage);
    let results_for_post = results.clone();
    let (tripped_count, migrated_accounts, details, summary_val) = tokio::task::spawn_blocking(
        move || -> AppResult<(
            usize,
            Vec<crate::models::AccountRecord>,
            Vec<serde_json::Value>,
            serde_json::Value,
        )> {
            let prev: HashMap<String, u8> = st_post
                .get_meta_value(PROXY_PATROL_FAIL_STREAKS_META_KEY)
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
            let (next_streaks, tripped) =
                compute_proxy_patrol_fail_streaks(&prev, &results_for_post, threshold);
            if let Ok(raw) = serde_json::to_string(&next_streaks) {
                let _ = st_post.set_meta_value(PROXY_PATROL_FAIL_STREAKS_META_KEY, &raw);
            }
            let (migrated, dets) = if auto_failover && !tripped.is_empty() {
                plan_and_apply_proxy_auto_failover(&st_post, &tripped)?
            } else {
                (Vec::new(), Vec::new())
            };
            let checked_at = now_str();
            let summary = json!({
                "checked_at": checked_at,
                "total": total,
                "ok_count": ok_count,
                "fail_count": fail_count,
                "tripped_count": tripped.len(),
                "migrated_accounts": migrated.len(),
                "auto_failover": auto_failover,
                "failover_threshold": threshold,
            });
            if let Ok(raw) = serde_json::to_string(&summary) {
                let _ = st_post.set_meta_value(PROXY_PATROL_LAST_SUMMARY_META_KEY, &raw);
            }
            Ok((tripped.len(), migrated, dets, summary))
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("代理池巡检结果结算线程异常: {e}")))??;

    for acc in &migrated_accounts {
        let _ = history_pool.evict(&acc.id).await;
        tasks.emit_account(acc);
    }

    let migrated_count = migrated_accounts.len();
    if migrated_count > 0 {
        tasks.append_audit_log(
            "-",
            "代理池巡检自动故障迁移",
            "成功",
            &format!(
                "巡检 {total} 条代理（健康 {ok_count} / 失效 {fail_count}，连续失联达标 {tripped_count} 条），已自动迁移 {migrated_count} 个受影响账号至健康备用代理"
            ),
            operator,
        );
        crate::notify::emit_business_event_async(
            Arc::clone(&storage),
            "proxy_auto_failover",
            json!({
                "total": total,
                "ok_count": ok_count,
                "fail_count": fail_count,
                "tripped_count": tripped_count,
                "migrated_accounts": migrated_count,
                "details": details,
            }),
        );
        let title = format!("代理池自愈：自动迁移 {migrated_count} 个受影响账号");
        let body = format!(
            "代理池定时健康巡检完成：共检测 {total} 条节点（健康 {ok_count} / 失效 {fail_count}），{tripped_count} 条连续失联达阈值（{threshold} 次），已自动将 {migrated_count} 个账号平滑切换至健康低载备用代理。"
        );
        crate::notify::emit_alert_async(Arc::clone(&storage), "account_error", title, body);
    } else if operator != "system" || fail_count > 0 {
        tasks.append_audit_log(
            "-",
            "代理池健康巡检",
            if fail_count == 0 { "成功" } else { "部分失败" },
            &format!(
                "共巡检 {total} 条代理（健康 {ok_count} / 失效 {fail_count}，达自愈阈值 {tripped_count} 条）"
            ),
            operator,
        );
    }

    let mut out = summary_val;
    out["ok"] = json!(true);
    out["details"] = json!(details);
    Ok(out)
}

#[derive(Debug, Default, Deserialize)]
pub struct PatrolProxiesNowReq {
    #[serde(default)]
    pub auto_failover: Option<bool>,
    #[serde(default)]
    pub failover_threshold: Option<u8>,
}

/// 手动立即触发一次代理池健康巡检与可选坏代理自动热切换自愈（`POST /api/proxies/patrol-now`）。
pub async fn patrol_proxies_now(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    body: Option<Json<PatrolProxiesNowReq>>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "账号标签隔离模式下无权执行全局共享代理池巡检与自动切换",
        ));
    }
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let settings = state.storage.get_settings().unwrap_or_default();
    let auto_failover = req
        .auto_failover
        .unwrap_or(settings.proxy_auto_failover_enabled);
    let threshold = req
        .failover_threshold
        .unwrap_or(settings.proxy_failover_threshold)
        .clamp(1, 5);
    let report = run_proxy_pool_patrol(
        Arc::clone(&state.storage),
        Arc::clone(&state.tasks),
        Arc::clone(&state.history_pool),
        state.shutdown_cancel.clone(),
        auto_failover,
        threshold,
        &principal.username,
    )
    .await?;
    Ok(Json(report))
}
