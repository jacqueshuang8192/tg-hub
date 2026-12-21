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
use crate::telegram::proxy::{parse_proxy_lines, test_proxy_connectivity};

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

/// 统计每个标准化代理节点（`type://host:port`）当前绑定的账号数。
pub(crate) fn compute_proxy_bound_counts(accounts: &[crate::models::AccountRecord]) -> HashMap<String, usize> {
    let mut map = HashMap::new();
    for a in accounts {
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
    let mut bound_counts = compute_proxy_bound_counts(&all_accounts);
    let mut assigned = 0usize;
    for acc in accounts.iter_mut() {
        if let Some(old_ep) = account_proxy_endpoint_key(&acc.connection) {
            if let Some(c) = bound_counts.get_mut(&old_ep) {
                *c = c.saturating_sub(1);
            }
        }
        let Some(chosen) = pick_least_loaded_proxy(&healthy, &bound_counts) else {
            break;
        };
        acc.connection = AccountConnection {
            mode: ConnectionMode::Proxy,
            proxy_type: chosen.proxy_type,
            addr: chosen.addr.clone(),
            port: chosen.port,
            username: chosen.username.clone(),
            password: chosen.password.clone(),
            password_required: false,
        };
        acc.updated_at = now_str();
        if storage.upsert_account(acc).is_ok() {
            tasks.emit_account(acc);
            *bound_counts.entry(chosen.endpoint_key()).or_insert(0) += 1;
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
    let proxies = state.storage.list_proxy_pool()?;
    let accounts: Vec<crate::models::AccountRecord> = state
        .storage
        .list_accounts()?
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .collect();
    let bound_counts = compute_proxy_bound_counts(&accounts);

    let mut ok_count = 0usize;
    let mut failed_count = 0usize;
    let mut untested_count = 0usize;
    let rows: Vec<serde_json::Value> = proxies
        .iter()
        .map(|p| {
            match p.status.as_str() {
                "ok" => ok_count += 1,
                "failed" => failed_count += 1,
                _ => untested_count += 1,
            }
            let ep = p.endpoint_key();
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

    Ok(Json(json!({
        "proxies": rows,
        "summary": {
            "total": proxies.len(),
            "ok": ok_count,
            "failed": failed_count,
            "untested": untested_count,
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
    let note_clean: String = req.note.trim().chars().take(120).collect();

    let (added, skipped, total) =
        tokio::task::spawn_blocking(move || -> AppResult<(usize, usize, usize)> {
            let parsed = parse_proxy_lines(&proxy_lines, default_proxy_type)?;
            if parsed.len() > 5_000 {
                return Err(AppError::bad_request("单次最多批量导入 5000 条代理节点"));
            }
            let existing = storage.list_proxy_pool()?;
            let mut existing_keys: HashSet<String> = existing
                .iter()
                .map(ProxyPoolEntry::endpoint_key)
                .collect();

            let now = now_str();
            let mut to_insert = Vec::new();
            let mut skipped = 0usize;

            for p in parsed {
                let dedup_key = format_proxy_endpoint_key(p.proxy_type, &p.addr, p.port, &p.username);
                if !existing_keys.insert(dedup_key) {
                    skipped += 1;
                    continue;
                }
                to_insert.push(ProxyPoolEntry {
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
            }

            let added = storage.upsert_proxy_pool_entries(&to_insert)?;
            Ok((added, skipped, existing.len() + added))
        })
        .await
        .map_err(|e| AppError::internal(format!("导入代理资产池线程异常: {e}")))??;

    if added > 0 {
        state.tasks.append_audit_log(
            "-",
            "导入代理资产池",
            "成功",
            &format!("新增 {added} 条代理节点（跳过重复 {skipped} 条）"),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "added": added,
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
    let mut entry = state
        .storage
        .list_proxy_pool()?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| AppError::not_found("代理节点不存在"))?;
    if let Some(name) = req.name {
        let clean: String = name.trim().chars().take(80).collect();
        if !clean.is_empty() {
            entry.name = clean;
        }
    }
    if let Some(note) = req.note {
        entry.note = note.trim().chars().take(160).collect();
    }
    entry.updated_at = now_str();
    state.storage.upsert_proxy_pool_entries(std::slice::from_ref(&entry))?;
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
    let existing = state.storage.get_proxy_pool_entry(&id)?;
    let removed = state.storage.delete_proxy_pool_entry(&id)?;
    if !removed {
        return Err(AppError::not_found("代理节点不存在"));
    }
    let label = existing
        .map(|p| p.endpoint_key())
        .unwrap_or_else(|| id.clone());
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
pub struct TestProxiesReq {
    #[serde(default)]
    pub ids: Vec<String>,
}

/// 并发测试代理资产库连通性与延迟，并将结果持久化写回 `proxy_pool` 且记录操作人审计日志。
pub async fn test_proxies(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<TestProxiesReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.ids.len() > 2_000 {
        return Err(AppError::bad_request("单次最多批量测速 2000 条代理节点"));
    }
    let all = state.storage.list_proxy_pool()?;
    let id_filter: HashSet<String> = req.ids.into_iter().collect();
    let targets: Vec<ProxyPoolEntry> = if id_filter.is_empty() {
        all
    } else {
        all.into_iter().filter(|p| id_filter.contains(&p.id)).collect()
    };
    if targets.is_empty() {
        return Err(AppError::bad_request("代理池为空，请先导入代理节点"));
    }

    let sem = Arc::new(Semaphore::new(8));
    let mut handles = Vec::with_capacity(targets.len());
    for p in targets {
        let sem = Arc::clone(&sem);
        let storage = Arc::clone(&state.storage);
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await;
            let cfg = ProxyConfig {
                proxy_type: p.proxy_type,
                addr: p.addr.clone(),
                port: p.port,
                username: p.username.clone(),
                password: p.password.clone(),
            };
            let res = test_proxy_connectivity(&cfg).await;
            let status = if res.ok { "ok" } else { "failed" };
            let err = if res.ok { String::new() } else { res.message.clone() };
            let _ = storage.update_proxy_pool_health(&p.id, status, res.latency_ms, &err);
            json!({
                "id": p.id,
                "endpoint": p.endpoint_key(),
                "ok": res.ok,
                "status": status,
                "latency_ms": res.latency_ms,
                "message": res.message,
            })
        }));
    }

    let mut results = Vec::new();
    for h in handles {
        if let Ok(row) = h.await {
            results.push(row);
        }
    }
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

#[derive(Debug, Deserialize)]
pub struct AssignFromPoolReq {
    pub account_ids: Vec<String>,
    #[serde(default = "default_true_px")]
    pub prefer_healthy: bool,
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
    if account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次最多为 5000 个账号批量分配代理"));
    }
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let prefer_healthy = req.prefer_healthy;

    let updated_accounts =
        tokio::task::spawn_blocking(move || -> AppResult<Vec<crate::models::AccountRecord>> {
            principal_for_blocking.ensure_account_ids_access(&storage, &account_ids)?;
            let pool = storage.list_proxy_pool()?;
            let healthy: Vec<ProxyPoolEntry> = if prefer_healthy {
                let ok_only: Vec<ProxyPoolEntry> = pool
                    .iter()
                    .filter(|p| p.status == "ok")
                    .cloned()
                    .collect();
                if ok_only.is_empty() {
                    pool.iter()
                        .filter(|p| p.status != "failed")
                        .cloned()
                        .collect()
                } else {
                    ok_only
                }
            } else {
                pool.into_iter().filter(|p| p.status != "failed").collect()
            };
            if healthy.is_empty() {
                return Err(AppError::bad_request(
                    "代理资产池中没有可用代理（请先导入并执行测速）",
                ));
            }

            let all_accounts = storage.list_accounts()?;
            let mut bound_counts = compute_proxy_bound_counts(&all_accounts);
            let now = now_str();
            let mut updated_accounts = Vec::with_capacity(account_ids.len());

            for aid in &account_ids {
                let Some(mut acc) = storage.get_account(aid)? else {
                    continue;
                };
                if let Some(old_ep) = account_proxy_endpoint_key(&acc.connection) {
                    if let Some(c) = bound_counts.get_mut(&old_ep) {
                        *c = c.saturating_sub(1);
                    }
                }
                let Some(chosen) = pick_least_loaded_proxy(&healthy, &bound_counts) else {
                    break;
                };
                acc.connection = AccountConnection {
                    mode: ConnectionMode::Proxy,
                    proxy_type: chosen.proxy_type,
                    addr: chosen.addr.clone(),
                    port: chosen.port,
                    username: chosen.username.clone(),
                    password: chosen.password.clone(),
                    password_required: false,
                };
                acc.updated_at = now.clone();
                storage.upsert_account(&acc)?;
                *bound_counts.entry(chosen.endpoint_key()).or_insert(0) += 1;
                updated_accounts.push(acc);
            }
            Ok(updated_accounts)
        })
        .await
        .map_err(|e| AppError::internal(format!("代理池均衡分配线程异常: {e}")))??;

    let updated = updated_accounts.len();
    for acc in &updated_accounts {
        state.history_pool.force_evict(&acc.id).await;
        state.tasks.emit_account(acc);
    }

    state.tasks.append_audit_log(
        "-",
        "代理池均衡分配",
        "成功",
        &format!("已为 {updated} 个账号从代理池均衡分配健康节点"),
        &principal.username,
    );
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
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let dead_proxy_id = req.dead_proxy_id;

    let (migrated_accounts, details) = tokio::task::spawn_blocking(
        move || -> AppResult<(Vec<crate::models::AccountRecord>, Vec<serde_json::Value>)> {
            let pool = storage.list_proxy_pool()?;
            let dead_endpoints: HashSet<String> = if let Some(did) = dead_proxy_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let dead = storage
                    .get_proxy_pool_entry(did)?
                    .ok_or_else(|| AppError::not_found("指定的失效代理节点不存在"))?;
                HashSet::from([dead.endpoint_key()])
            } else {
                pool.iter()
                    .filter(|p| p.status == "failed")
                    .map(ProxyPoolEntry::endpoint_key)
                    .collect()
            };

            if dead_endpoints.is_empty() {
                return Err(AppError::bad_request(
                    "当前代理池中没有标记为失效（failed）的代理节点，请先点击「全池测速」",
                ));
            }

            let mut healthy: Vec<ProxyPoolEntry> = pool
                .iter()
                .filter(|p| p.status == "ok" && !dead_endpoints.contains(&p.endpoint_key()))
                .cloned()
                .collect();
            if healthy.is_empty() {
                healthy = pool
                    .iter()
                    .filter(|p| p.status != "failed" && !dead_endpoints.contains(&p.endpoint_key()))
                    .cloned()
                    .collect();
            }
            if healthy.is_empty() {
                return Err(AppError::bad_request(
                    "代理池中没有可接替的健康备用代理，请先导入并测速新的代理节点",
                ));
            }

            let accounts = storage.list_accounts()?;
            let mut bound_counts = compute_proxy_bound_counts(&accounts);
            let now = now_str();
            let mut migrated_accounts = Vec::new();
            let mut details: Vec<serde_json::Value> = Vec::new();

            for mut acc in accounts {
                if !principal_for_blocking.allows_account(&acc) {
                    continue;
                }
                let Some(old_ep) = account_proxy_endpoint_key(&acc.connection) else {
                    continue;
                };
                if !dead_endpoints.contains(&old_ep) {
                    continue;
                }
                if let Some(c) = bound_counts.get_mut(&old_ep) {
                    *c = c.saturating_sub(1);
                }
                let Some(chosen) = pick_least_loaded_proxy(&healthy, &bound_counts) else {
                    break;
                };
                let new_ep = chosen.endpoint_key();
                acc.connection = AccountConnection {
                    mode: ConnectionMode::Proxy,
                    proxy_type: chosen.proxy_type,
                    addr: chosen.addr.clone(),
                    port: chosen.port,
                    username: chosen.username.clone(),
                    password: chosen.password.clone(),
                    password_required: false,
                };
                acc.updated_at = now.clone();
                storage.upsert_account(&acc)?;
                *bound_counts.entry(new_ep.clone()).or_insert(0) += 1;
                details.push(json!({
                    "account_id": acc.id,
                    "phone": acc.phone,
                    "from": old_ep,
                    "to": new_ep,
                }));
                migrated_accounts.push(acc);
            }
            Ok((migrated_accounts, details))
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("坏代理故障迁移线程异常: {e}")))??;

    let replaced = migrated_accounts.len();
    for acc in &migrated_accounts {
        state.history_pool.force_evict(&acc.id).await;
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
