//! 账号体检类后台任务执行器（登录检测、双向受限检测、用户名查重）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::api::system::proxies::{
    account_proxy_endpoint_key, compute_active_proxy_bound_counts,
    is_account_active_for_proxy_routing, pick_least_loaded_proxy_preferring_batch,
};
use crate::models::{AccountConnection, ConnectionMode, ProxyConfig, TaskItemRecord, TaskRecord};
use crate::storage::now_str;
use crate::tasks::TaskManager;
use crate::telegram::account_ops::{
    apply_account_privacy, check_account_login, check_account_restriction,
    check_username_for_account, kick_account_devices, update_twofa_password,
};
use crate::telegram::limiter::sleep_with_countdown;
use crate::telegram::proxy::test_proxy_connectivity;

use super::{
    AccountIdsTaskConfig, ProxyCheckTaskConfig, SecurityHardenTaskConfig, UsernameCheckTaskConfig,
    load_account_map,
};

fn lock_or_recover<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 将 `@SpamBot` 双向检测结果安全写回账号实体：
/// - 临时网络/检测故障（`"检测失败"` / `"连接失败"` / `"连接超时"`）严禁覆盖已有的 `restriction_status` 与 `restriction_until`，避免破坏到期自动复检调度；
/// - 明确检测到 `"正常"` 或 `"双向受限"` 时自愈账号主状态为 `"可用"`，恢复此前因偶发掉线标记的异常号。
pub(crate) fn apply_restriction_check_outcome(
    acc: &mut crate::models::AccountRecord,
    status: &str,
    checked_at: String,
    note: &str,
    raw: String,
    until: String,
) {
    let is_transient = matches!(status, "检测失败" | "连接失败" | "连接超时");
    if is_transient {
        // 若此前尚无确定性受限状态才写入临时故障提示；已有有效状态时仅刷新检查时间，绝不擦除 restriction_until
        if acc.restriction_status.trim().is_empty() {
            acc.restriction_status = status.to_string();
            acc.restriction_note = note.to_string();
        }
        acc.restriction_checked_at = checked_at;
        acc.updated_at = now_str();
        return;
    }
    acc.restriction_status = status.to_string();
    acc.restriction_checked_at = checked_at;
    acc.restriction_note = note.to_string();
    acc.restriction_raw = raw;
    acc.restriction_until = until;
    if status == "登录失效" {
        acc.status = "登录失效".into();
    } else if status == "疑似冻结" {
        acc.status = "疑似冻结".into();
    } else if matches!(status, "正常" | "双向受限") {
        acc.status = "可用".into();
    }
    acc.updated_at = now_str();
}

/// 原子持久化 `@SpamBot` 检测/申诉结论：仅定向更新运行状态与风控诊断列，
/// 杜绝整行 `upsert_account` 覆写并发修改的备注/标签/代理配置或复活已删除账号。
pub(crate) fn persist_restriction_check_outcome(
    storage: &crate::storage::Storage,
    account_id: &str,
    status: &str,
    checked_at: String,
    note: &str,
    raw: String,
    until: String,
) -> Option<crate::models::AccountRecord> {
    let mut fresh_acc = storage.get_account(account_id).ok().flatten()?;
    let is_transient = matches!(status, "检测失败" | "连接失败" | "连接超时");
    apply_restriction_check_outcome(&mut fresh_acc, status, checked_at, note, raw, until);
    let raw_arg = if is_transient {
        None
    } else {
        Some(fresh_acc.restriction_raw.as_str())
    };
    storage
        .update_account_runtime_status(
            &fresh_acc.id,
            &fresh_acc.status,
            &fresh_acc.restriction_status,
            &fresh_acc.restriction_checked_at,
            &fresh_acc.restriction_note,
            raw_arg,
            &fresh_acc.restriction_until,
            &fresh_acc.updated_at,
        )
        .ok()
        .flatten()
}

/// 根据双向受限检测明细判断是否包含可重试的临时检测失败项（区分明确结论「正常/双向受限/永久受限/登录失效/疑似冻结」与「检测失败/连接超时」）。
pub(crate) fn restriction_check_final_status(items: &[TaskItemRecord]) -> (&'static str, usize) {
    let retryable_failed = items
        .iter()
        .filter(|it| {
            matches!(
                it.state.as_str(),
                "失败" | "未完成" | "检测失败" | "连接失败" | "连接超时"
            )
        })
        .count();
    if retryable_failed > 0 {
        ("完成（有失败）", retryable_failed)
    } else {
        ("已完成", 0)
    }
}

/// 恢复/重跑用户名查重前，从历史 `task.stats.results` 还原已查重结果与已占用用户名集合，避免续跑清空前序结果或分配重名。
pub(crate) fn seed_username_check_state(
    existing_stats: &serde_json::Value,
    candidates: &HashMap<String, String>,
) -> (HashMap<String, serde_json::Value>, HashSet<String>) {
    let mut reserved: HashSet<String> = candidates
        .values()
        .map(|s| s.trim().trim_start_matches('@').to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let mut resolved_map: HashMap<String, serde_json::Value> = HashMap::new();
    if let Some(obj) = existing_stats.get("results").and_then(|v| v.as_object()) {
        for (aid, val) in obj {
            resolved_map.insert(aid.clone(), val.clone());
            if let Some(u) = val.get("username").and_then(|v| v.as_str()) {
                let clean = u.trim().trim_start_matches('@').to_lowercase();
                if !clean.is_empty() {
                    reserved.insert(clean);
                }
            }
        }
    }
    (resolved_map, reserved)
}

// ---------- 1. Login Check ----------

/// 判断登录体检结果写回主状态时是否必须保护既有的「登录失效 / 疑似冻结」状态：
/// - 体检通过（`valid == true`）或得到明确的平台鉴权/冻结结论（`登录失效` / `疑似冻结`）时允许正常覆写（支持重导恢复与冻结转封禁）；
/// - 仅发生代理抖动/网络超时（`连接超时` / `连接失败`）时绝不可把已知死号/冻结号覆盖回临时连接失败，避免被调度或热备池误判为可恢复健康号。
pub(crate) fn should_preserve_dead_status_on_login_check(valid: bool, new_status: &str) -> bool {
    !valid && !matches!(new_status, "登录失效" | "疑似冻结")
}

/// 执行批量登录状态体检任务：支持可控多号并发（1..=5），逐号连接 Telegram 并回写姓名、用户名与可用状态。
pub(super) async fn run_login_check(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: AccountIdsTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    let settings = Arc::new(mgr.storage.get_settings().unwrap_or_default());
    let acc_map = Arc::new(load_account_map(mgr));
    task.total = cfg.account_ids.len();
    mgr.save_task_snapshot(task);

    let concurrency = cfg.concurrency.clamp(1, 5).min(cfg.account_ids.len().max(1));
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut handles = Vec::with_capacity(cfg.account_ids.len());

    let mut spawned_idx = 0usize;
    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        let key = format!("acc:{aid}");
        if skip_keys.contains(&key) {
            continue;
        }
        let my_spawn_idx = spawned_idx;
        spawned_idx += 1;
        let aid = aid.clone();
        let mgr = Arc::clone(mgr);
        let settings = Arc::clone(&settings);
        let acc_map = Arc::clone(&acc_map);
        let task_lock = Arc::clone(&task_lock);
        let sem = Arc::clone(&sem);
        let cancel = cancel.clone();
        let interval = cfg.interval;

        handles.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                p = sem.acquire_owned() => match p {
                    Ok(v) => v,
                    Err(_) => return,
                }
            };
            if cancel.is_cancelled() {
                return;
            }
            if my_spawn_idx > 0 && interval > 0 {
                let wait = if concurrency == 1 { interval } else { interval.min(3) };
                if wait > 0
                    && !sleep_with_countdown(wait, &cancel, |rem| {
                        let mut t = lock_or_recover(&task_lock);
                        t.countdown = if rem > 0 { format!("{rem} 秒") } else { String::new() };
                        mgr.emit_task_countdown(&t);
                    })
                    .await
                {
                    return;
                }
            }
            let task_id = lock_or_recover(&task_lock).id.clone();
            let Some(acc) = acc_map.get(&aid).cloned() else {
                mgr.record_item(&task_id, &key, idx as i64, &aid, "登录检测", "失败", "账号已移除");
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
                mgr.save_task_snapshot(&mut t);
                return;
            };

            let label = acc.display_label();
            mgr.record_item(&task_id, &key, idx as i64, &label, "登录检测", "执行中", "正在连接并验证登录");
            let check_opt = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                r = check_account_login(&acc, &settings, &mgr.history_pool) => Some(r),
            };
            let Some(res) = check_opt else {
                mgr.record_item(
                    &task_id,
                    &key,
                    idx as i64,
                    &label,
                    "登录检测",
                    "未完成",
                    "登录检测已手动停止，可后续断点续跑",
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
                mgr.save_task_snapshot(&mut t);
                return;
            };
            if cancel.is_cancelled() {
                mgr.record_item(
                    &task_id,
                    &key,
                    idx as i64,
                    &label,
                    "登录检测",
                    "未完成",
                    "登录检测已手动停止，可后续断点续跑",
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
                mgr.save_task_snapshot(&mut t);
                return;
            }

            // 定向原子更新登录状态与资料列：若体检期间账号已被用户删除则绝不复活，且不覆盖并发修改的标签/备注/代理/风控列；
            // 临时代理/网络超时绝不把已知的「登录失效/疑似冻结」账号覆盖回「连接超时/连接失败」
            let now = now_str();
            let preserve_dead = should_preserve_dead_status_on_login_check(res.valid, &res.status);
            let updated_acc = if res.valid {
                mgr.storage
                    .update_account_profile_fields(
                        &aid,
                        Some(&res.name),
                        Some(&res.username),
                        Some(&res.phone),
                        Some(res.about.as_deref()),
                        Some(&res.status),
                        false,
                        &now,
                    )
                    .ok()
                    .flatten()
            } else {
                mgr.storage
                    .update_account_profile_fields(
                        &aid,
                        None,
                        None,
                        None,
                        None,
                        Some(&res.status),
                        preserve_dead,
                        &now,
                    )
                    .ok()
                    .flatten()
            };
            let log_phone = if let Some(fresh_acc) = updated_acc {
                mgr.emit_account(&fresh_acc);
                fresh_acc.phone
            } else {
                acc.phone
            };

            let item_state = if res.valid { "成功" } else { "失败" };
            mgr.record_item(&task_id, &key, idx as i64, &label, "登录检测", item_state, &res.note);
            mgr.append_log(&log_phone, "检测登录", item_state, &res.note);
            let mut t = lock_or_recover(&task_lock);
            mgr.recount_task_from_items(&mut t);
            t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
            mgr.save_task_snapshot(&mut t);
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    let mut final_t = lock_or_recover(&task_lock).clone();
    mgr.recount_task_from_items(&mut final_t);
    if cancel.is_cancelled() {
        mgr.finish_worker(&mut final_t, "已停止", "登录检测已停止");
    } else {
        let status = if final_t.failed > 0 { "完成（有失败）" } else { "已完成" };
        let summary = format!("检测完成：成功 {}，失败 {}", final_t.succeeded, final_t.failed);
        mgr.finish_worker(&mut final_t, status, &summary);
    }
    *task = final_t;
}

// ---------- 2. SpamBot Restriction Check ----------

/// 执行批量双向限制检测任务：支持可控多号并发（1..=5），向 `@SpamBot` 发送 `/start` 并分类解析受限状态。
pub(super) async fn run_restriction_check(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: AccountIdsTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    let settings = Arc::new(mgr.storage.get_settings().unwrap_or_default());
    let acc_map = Arc::new(load_account_map(mgr));
    task.total = cfg.account_ids.len();
    mgr.save_task_snapshot(task);

    let concurrency = cfg.concurrency.clamp(1, 5).min(cfg.account_ids.len().max(1));
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut handles = Vec::with_capacity(cfg.account_ids.len());

    let mut spawned_idx = 0usize;
    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        let key = format!("acc:{aid}");
        if skip_keys.contains(&key) {
            continue;
        }
        let my_spawn_idx = spawned_idx;
        spawned_idx += 1;
        let aid = aid.clone();
        let mgr = Arc::clone(mgr);
        let settings = Arc::clone(&settings);
        let acc_map = Arc::clone(&acc_map);
        let task_lock = Arc::clone(&task_lock);
        let sem = Arc::clone(&sem);
        let cancel = cancel.clone();
        let interval = cfg.interval;

        handles.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                p = sem.acquire_owned() => match p {
                    Ok(v) => v,
                    Err(_) => return,
                }
            };
            if cancel.is_cancelled() {
                return;
            }
            if my_spawn_idx > 0 && interval > 0 {
                let wait = if concurrency == 1 { interval } else { interval.min(4) };
                if wait > 0
                    && !sleep_with_countdown(wait, &cancel, |rem| {
                        let mut t = lock_or_recover(&task_lock);
                        t.countdown = if rem > 0 { format!("{rem} 秒") } else { String::new() };
                        mgr.emit_task_countdown(&t);
                    })
                    .await
                {
                    return;
                }
            }
            let task_id = lock_or_recover(&task_lock).id.clone();
            let Some(acc) = acc_map.get(&aid).cloned() else {
                mgr.record_item(&task_id, &key, idx as i64, &aid, "@SpamBot", "失败", "账号已移除");
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
                mgr.save_task_snapshot(&mut t);
                return;
            };

            let label = acc.display_label();
            mgr.record_item(&task_id, &key, idx as i64, &label, "@SpamBot", "执行中", "正在向 @SpamBot 查询状态");
            let res = check_account_restriction(&acc, &settings, &mgr.history_pool, &cancel).await;

            let log_phone = if res.status != "已停止" {
                if let Some(fresh_acc) = persist_restriction_check_outcome(
                    &mgr.storage,
                    &aid,
                    &res.status,
                    res.checked_at,
                    &res.note,
                    res.raw,
                    res.until,
                ) {
                    mgr.emit_account(&fresh_acc);
                    fresh_acc.phone
                } else {
                    acc.phone
                }
            } else {
                acc.phone
            };

            let item_state = if res.status == "已停止" {
                "未完成"
            } else {
                res.status.as_str()
            };
            let item_note = if res.status == "已停止" && res.note.trim().is_empty() {
                "检测已手动停止，未完成"
            } else {
                res.note.as_str()
            };
            mgr.record_item(&task_id, &key, idx as i64, &label, "@SpamBot", item_state, item_note);
            mgr.append_log(&log_phone, "双向检测", item_state, item_note);
            let mut t = lock_or_recover(&task_lock);
            mgr.recount_task_from_items(&mut t);
            t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
            mgr.save_task_snapshot(&mut t);
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    let mut final_t = lock_or_recover(&task_lock).clone();
    mgr.recount_task_from_items(&mut final_t);
    if cancel.is_cancelled() {
        mgr.finish_worker(&mut final_t, "已停止", "双向检测已停止，已完成结果保留");
    } else {
        let items = mgr.storage.list_task_items(&final_t.id).unwrap_or_default();
        let (status, retryable_failed) = restriction_check_final_status(&items);
        let summary = if retryable_failed > 0 {
            format!(
                "双向检测完成（共 {} 个账号，其中 {} 个检测失败可重试）",
                final_t.processed, retryable_failed
            )
        } else {
            format!("双向检测完成（共 {} 个账号）", final_t.processed)
        };
        mgr.finish_worker(&mut final_t, status, &summary);
    }
    *task = final_t;
}

// ---------- 3. Username Availability Check ----------

/// 执行批量用户名查重任务：预检候选用户名是否已被占用（不修改账号资料）。
pub(super) async fn run_username_check(
    mgr: &TaskManager,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: UsernameCheckTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = load_account_map(mgr);
    let (mut resolved_map, mut reserved) = seed_username_check_state(&task.stats, &cfg.candidates);
    task.total = cfg.account_ids.len();

    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        if cancel.is_cancelled() {
            task.stats = serde_json::json!({ "results": resolved_map });
            mgr.finish_worker(task, "已停止", "用户名检测已停止，未修改资料");
            return;
        }
        let key = format!("uname:{aid}");
        if skip_keys.contains(&key) {
            continue;
        }
        let Some(acc) = acc_map.get(aid) else {
            mgr.record_item(&task.id, &key, idx as i64, aid, "用户名检测", "失败", "账号已移除");
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        };
        let initial = cfg.candidates.get(aid).cloned().unwrap_or_default();
        let label = acc.display_label();
        mgr.record_item(&task.id, &key, idx as i64, &label, format!("@{initial}"), "执行中", "正在检测可用性");

        let (ok, final_uname, note) = check_username_for_account(
            acc,
            &initial,
            cfg.rule.as_ref(),
            &mut reserved,
            &settings,
            &mgr.history_pool,
            &mgr.limiter,
            cancel,
        )
        .await;
        if cancel.is_cancelled() || (!ok && note == "已停止") {
            mgr.record_item(
                &task.id,
                &key,
                idx as i64,
                &label,
                format!("@{final_uname}"),
                "未完成",
                "已停止，未修改资料",
            );
            mgr.recount_task_from_items(task);
            task.stats = serde_json::json!({ "results": resolved_map });
            task.summary = format!("已检测 {} / {} 个账号", task.processed, task.total);
            mgr.finish_worker(task, "已停止", "用户名检测已停止，未修改资料");
            return;
        }
        if !ok {
            mgr.record_account_runtime_issue_from_note(&acc.id, &note);
        } else if !final_uname.is_empty() {
            reserved.insert(final_uname.to_lowercase());
        }

        let state = if ok { "可用" } else { "未通过" };
        resolved_map.insert(
            aid.clone(),
            serde_json::json!({
                "username": final_uname,
                "ok": ok,
                "note": note,
            }),
        );
        mgr.record_item(&task.id, &key, idx as i64, &label, format!("@{final_uname}"), state, &note);
        mgr.append_log(&acc.phone, "用户名检测", state, &format!("@{final_uname} · {note}"));
        mgr.recount_task_from_items(task);
        task.stats = serde_json::json!({ "results": resolved_map });
        task.summary = format!("已检测 {} / {} 个账号", task.processed, task.total);
        mgr.save_task_snapshot(task);

        if idx + 1 < cfg.account_ids.len() && cfg.interval > 0 {
            if !sleep_with_countdown(cfg.interval, cancel, |rem| {
                task.countdown = if rem > 0 { format!("{rem} 秒") } else { String::new() };
                mgr.emit_task_countdown(task);
            })
            .await
            {
                task.stats = serde_json::json!({ "results": resolved_map });
                mgr.finish_worker(task, "已停止", "用户名检测已停止，未修改资料");
                return;
            }
        }
    }

    mgr.recount_task_from_items(task);
    task.stats = serde_json::json!({ "results": resolved_map });
    let status = if task.failed > 0 { "完成（有失败）" } else { "已完成" };
    mgr.finish_worker(
        task,
        status,
        &format!("检测完成：可用 {}，未通过 {}（尚未修改资料）", task.succeeded, task.failed),
    );
}

// ---------- 4. Proxy Pool Health Check & Auto-Failover ----------

/// 执行持久化代理资产池定时巡检任务：并发测速更新健康态，并可选自动将绑定失效代理的账号切换至负载最轻的健康节点。
pub(super) async fn run_proxy_check(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    cancel: &CancellationToken,
) {
    let cfg: ProxyCheckTaskConfig = serde_json::from_value(task.config.clone()).unwrap_or(
        ProxyCheckTaskConfig {
            auto_replace: true,
            notify: true,
        },
    );
    let proxies = match mgr.storage.list_proxy_pool() {
        Ok(list) => list,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("读取代理资产池失败: {e}"));
            return;
        }
    };
    if proxies.is_empty() {
        mgr.finish_worker(task, "已完成", "代理资产池为空，跳过本次巡检");
        return;
    }

    task.total = proxies.len();
    task.summary = format!("正在并发测速 {} 条代理节点…", proxies.len());
    mgr.save_task_snapshot(task);

    let sem = Arc::new(Semaphore::new(8));
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let mut handles = Vec::with_capacity(proxies.len());

    for (idx, p) in proxies.into_iter().enumerate() {
        let sem = Arc::clone(&sem);
        let mgr = Arc::clone(mgr);
        let task_lock = Arc::clone(&task_lock);
        let cancel = cancel.clone();
        handles.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                p = sem.acquire_owned() => match p {
                    Ok(v) => v,
                    Err(_) => return None,
                }
            };
            if cancel.is_cancelled() {
                return None;
            }
            let pcfg = ProxyConfig {
                proxy_type: p.proxy_type,
                addr: p.addr.clone(),
                port: p.port,
                username: p.username.clone(),
                password: p.password.clone(),
            };
            let res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                r = test_proxy_connectivity(&pcfg) => r,
            };
            if cancel.is_cancelled() {
                return None;
            }
            let status_str = if res.ok { "ok" } else { "failed" };
            let _ = mgr.storage.update_proxy_pool_health(
                &p.id,
                status_str,
                res.latency_ms,
                if res.ok { "" } else { &res.message },
            );

            let task_id = lock_or_recover(&task_lock).id.clone();
            let key = format!("px:{}", p.id);
            let target_label = p.endpoint_key();
            let state = if res.ok { "成功" } else { "失败" };
            let note = if res.ok {
                format!("连通正常 · {} ms", res.latency_ms)
            } else {
                res.message.clone()
            };
            mgr.record_item(&task_id, &key, idx as i64, "代理池", &target_label, state, &note);
            {
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!(
                    "已测速 {} / {}（可用 {}，失效 {}）",
                    t.processed, t.total, t.succeeded, t.failed
                );
                mgr.save_task_snapshot(&mut t);
            }
            Some((p, res.ok, res.latency_ms, res.message))
        }));
    }

    let mut tested_ok = 0usize;
    let mut tested_failed = 0usize;
    let mut failed_endpoints: HashSet<String> = HashSet::new();
    for h in handles {
        if let Ok(Some((p, ok, _, _))) = h.await {
            if ok {
                tested_ok += 1;
            } else {
                tested_failed += 1;
                failed_endpoints.insert(p.endpoint_key());
            }
        }
    }

    *task = lock_or_recover(&task_lock).clone();
    if cancel.is_cancelled() {
        task.stats = serde_json::json!({
            "tested_ok": tested_ok,
            "tested_failed": tested_failed,
            "switched_accounts": 0,
            "unswitched_accounts": 0,
        });
        mgr.finish_worker(
            task,
            "已停止",
            &format!("代理池巡检已手动停止（已测速：可用 {tested_ok}，失效 {tested_failed}）"),
        );
        return;
    }

    // 若开启坏代理自动切换，则将绑定到失效节点的账号平滑迁移到池内负载最轻的健康代理
    let mut switched_accounts = 0usize;
    let mut unswitched_accounts = 0usize;
    let mut switch_details: Vec<String> = Vec::new();
    let mut failover_cancelled = false;
    if cfg.auto_replace && !failed_endpoints.is_empty() {
        let refreshed_proxies = mgr.storage.list_proxy_pool().unwrap_or_default();
        let failed_ep_notes: HashMap<String, String> = refreshed_proxies
            .iter()
            .filter(|p| failed_endpoints.contains(&p.endpoint_key()))
            .map(|p| (p.endpoint_key(), p.note.trim().to_string()))
            .collect();
        let healthy: Vec<_> = refreshed_proxies
            .into_iter()
            .filter(|p| p.status == "ok")
            .collect();
        let accounts = mgr.storage.list_accounts().unwrap_or_default();
        let mut load_map = compute_active_proxy_bound_counts(&accounts);
        let now = now_str();

        for acc in accounts {
            if cancel.is_cancelled() {
                failover_cancelled = true;
                break;
            }
            if !is_account_active_for_proxy_routing(&acc) {
                continue;
            }
            let Some(cur_ep) = account_proxy_endpoint_key(&acc.connection) else {
                continue;
            };
            if !failed_endpoints.contains(&cur_ep) {
                continue;
            }
            let old_note = failed_ep_notes.get(&cur_ep).map(String::as_str).unwrap_or("");
            if let Some((best, same_batch)) =
                pick_least_loaded_proxy_preferring_batch(&healthy, &load_map, old_note)
            {
                let next_ep = best.endpoint_key();
                let Ok(Some(fresh_acc)) = mgr.storage.get_account(&acc.id) else {
                    continue;
                };
                // 二次核验当前绑定代理未在并发期间被人工修改，避免覆盖运营员刚切好的新代理
                if account_proxy_endpoint_key(&fresh_acc.connection).as_deref()
                    != Some(cur_ep.as_str())
                {
                    continue;
                }
                let next_conn = AccountConnection {
                    mode: ConnectionMode::Proxy,
                    proxy_type: best.proxy_type,
                    addr: best.addr.clone(),
                    port: best.port,
                    username: best.username.clone(),
                    password: best.password.clone(),
                    password_required: false,
                };
                if let Ok(Some(updated_acc)) =
                    mgr.storage
                        .update_account_connection(&fresh_acc.id, &next_conn, &now)
                {
                    // 仅在原子持久化切换成功后再更新负载均衡计数，防止写库失败或并发删号扭曲后续账号分配
                    if let Some(cnt) = load_map.get_mut(&cur_ep) {
                        *cnt = cnt.saturating_sub(1);
                    }
                    *load_map.entry(next_ep.clone()).or_insert(0) += 1;
                    mgr.invalidate_account_session(&updated_acc.id).await;
                    mgr.emit_account(&updated_acc);
                    switched_accounts += 1;
                    let batch_hint = if same_batch { "（保留同地区/批次）" } else { "" };
                    switch_details.push(format!(
                        "{} → {}{batch_hint}",
                        updated_acc.display_label(),
                        next_ep
                    ));
                    mgr.append_log(
                        &updated_acc.phone,
                        "代理自动故障切换",
                        "成功",
                        &format!("失效代理 {cur_ep} 已自动切换至健康节点 {next_ep}{batch_hint}"),
                    );
                }
            } else {
                unswitched_accounts += 1;
            }
        }
    }

    let cancelled_after_failover = failover_cancelled || cancel.is_cancelled();
    mgr.recount_task_from_items(task);
    task.stats = serde_json::json!({
        "tested_ok": tested_ok,
        "tested_failed": tested_failed,
        "switched_accounts": switched_accounts,
        "unswitched_accounts": unswitched_accounts,
    });
    let summary = if cancelled_after_failover {
        format!(
            "代理池巡检在故障切换阶段已手动停止：可用 {tested_ok}，失效 {tested_failed}，已切换 {switched_accounts} 个账号"
        )
    } else if switched_accounts > 0 || unswitched_accounts > 0 {
        format!(
            "代理池巡检完成：可用 {tested_ok}，失效 {tested_failed}；已自动切换 {switched_accounts} 个账号至健康节点{}",
            if unswitched_accounts > 0 {
                format!("（另有 {unswitched_accounts} 个账号因无可用备用节点未切换）")
            } else {
                String::new()
            }
        )
    } else {
        format!("代理池巡检完成：可用 {tested_ok}，失效 {tested_failed}")
    };

    if cfg.notify && !cancelled_after_failover && (tested_failed > 0 || switched_accounts > 0) {
        let mut body = summary.clone();
        if !switch_details.is_empty() {
            let preview: Vec<_> = switch_details.iter().take(10).cloned().collect();
            body.push_str(&format!("\n切换明细：\n{}", preview.join("\n")));
        }
        mgr.notify_alert("account_error", "代理资产池巡检告警".into(), body);
    }

    let final_status =
        proxy_check_final_status(cancelled_after_failover, tested_failed, unswitched_accounts);
    mgr.finish_worker(task, final_status, &summary);
}

/// 判定代理池巡检任务的终态标签：测速或故障切换阶段被取消一律记「已停止」，存在失效节点且无备用可切记「完成（有失败）」。
pub(crate) fn proxy_check_final_status(
    cancelled: bool,
    tested_failed: usize,
    unswitched_accounts: usize,
) -> &'static str {
    if cancelled {
        "已停止"
    } else if tested_failed > 0 && unswitched_accounts > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    }
}

// ---------- 5. Batch Security Hardening (Privacy / Kick Devices / 2FA) ----------

/// 汇总单账号安全加固的执行状态与说明（中途取消必记「未完成」便于断点续跑，避免被误判为「失败」）。
pub(crate) fn security_harden_item_outcome(
    cancelled_mid_account: bool,
    ok_parts: &[String],
    err_parts: &[String],
) -> (&'static str, String) {
    if cancelled_mid_account {
        (
            "未完成",
            if ok_parts.is_empty() {
                "已手动停止，未执行后续加固步骤".to_string()
            } else {
                format!("已手动停止（已完成：{}，后续步骤未执行）", ok_parts.join("、"))
            },
        )
    } else if err_parts.is_empty() {
        if ok_parts.is_empty() {
            ("跳过", "未配置任何安全加固项，已跳过".to_string())
        } else {
            ("成功", format!("已完成：{}", ok_parts.join("、")))
        }
    } else if ok_parts.is_empty() {
        ("失败", err_parts.join("；"))
    } else {
        (
            "失败",
            format!("部分成功（{}）；失败：{}", ok_parts.join("、"), err_parts.join("；")),
        )
    }
}

/// 执行批量账号安全加固任务（隐藏手机号、禁止陌生人拉群、隐藏上线时间、踢出其他设备、统一设 2FA 云密码）。
pub(crate) async fn run_security_harden(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: SecurityHardenTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("批量安全加固配置损坏: {e}"));
            return;
        }
    };

    // RAII 守卫提前至所有早退校验之前：无论配置空缺、凭据缺失、手动停止或正常结束，均立即擦除内存中的一次性 2FA 密码凭据
    struct TwofaSecretGuard {
        mgr: Arc<TaskManager>,
        token: Option<String>,
    }
    impl Drop for TwofaSecretGuard {
        fn drop(&mut self) {
            if let Some(ref tok) = self.token {
                self.mgr.remove_ephemeral_twofa_secret(tok);
            }
        }
    }
    let _secret_guard = TwofaSecretGuard {
        mgr: Arc::clone(mgr),
        token: cfg.twofa_secret_id.clone(),
    };

    if cfg.account_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "未选择要安全加固的账号");
        return;
    }
    if !cfg.hide_phone
        && !cfg.restrict_group_invite
        && !cfg.hide_last_seen
        && !cfg.hide_forwards
        && !cfg.archive_stranger_dms
        && !cfg.hide_read_marks
        && cfg.default_ttl_days.is_none()
        && cfg.account_ttl_days.is_none()
        && !cfg.enable_sensitive_content
        && !cfg.disable_contact_signup_notify
        && !cfg.kick_other_devices
        && !cfg.set_twofa
    {
        mgr.finish_worker(task, "异常结束", "未启用任何安全加固操作项");
        return;
    }

    /// 进程内 2FA 明文密码 RAII 零化包装：所有 worker 释放 `Arc` 后立刻使用 volatile 写零擦除堆内存。
    struct ZeroizingTwofaCreds {
        current_pw: String,
        new_pw: String,
    }
    impl Drop for ZeroizingTwofaCreds {
        fn drop(&mut self) {
            // SAFETY: 紧接着 clear() 并析构，不再作为 UTF-8 读取，擦除明文字节。
            unsafe {
                crate::telegram::account_ops::zeroize_slice(self.current_pw.as_bytes_mut());
                crate::telegram::account_ops::zeroize_slice(self.new_pw.as_bytes_mut());
            }
            self.current_pw.clear();
            self.new_pw.clear();
        }
    }

    let twofa_creds = if cfg.set_twofa {
        match cfg
            .twofa_secret_id
            .as_deref()
            .and_then(|tok| mgr.get_ephemeral_twofa_secret(tok))
        {
            Some((current_pw, new_pw)) => Some(ZeroizingTwofaCreds { current_pw, new_pw }),
            None => {
                mgr.finish_worker(
                    task,
                    "异常结束",
                    "2FA 内存密码凭据已失效（安全策略不落盘保存密码），请重新发起批量加固任务",
                );
                return;
            }
        }
    } else {
        None
    };

    let settings = Arc::new(mgr.storage.get_settings().unwrap_or_default());
    let acc_map = Arc::new(load_account_map(mgr));
    task.total = cfg.account_ids.len();
    task.summary = format!("正在批量安全加固 {} 个账号…", cfg.account_ids.len());
    mgr.save_task_snapshot(task);

    let concurrency = cfg.concurrency.clamp(1, 3).min(cfg.account_ids.len().max(1));
    let sem = Arc::new(Semaphore::new(concurrency));
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let cfg_arc = Arc::new(cfg.clone());
    let creds_arc = Arc::new(twofa_creds);
    let mut handles = Vec::with_capacity(cfg.account_ids.len());
    let mut spawned_idx = 0usize;

    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        let key = format!("sec:{aid}");
        if skip_keys.contains(&key) {
            continue;
        }
        let my_spawn_idx = spawned_idx;
        spawned_idx += 1;
        let aid = aid.clone();
        let mgr = Arc::clone(mgr);
        let sem = Arc::clone(&sem);
        let task_lock = Arc::clone(&task_lock);
        let cfg_arc = Arc::clone(&cfg_arc);
        let settings = Arc::clone(&settings);
        let acc_map = Arc::clone(&acc_map);
        let creds_arc = Arc::clone(&creds_arc);
        let cancel = cancel.clone();

        handles.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                p = sem.acquire_owned() => match p {
                    Ok(v) => v,
                    Err(_) => return,
                }
            };
            if cancel.is_cancelled() {
                return;
            }
            if my_spawn_idx > 0 && cfg_arc.interval > 0 {
                let wait = if concurrency == 1 {
                    cfg_arc.interval
                } else {
                    cfg_arc.interval.min(5)
                };
                if wait > 0
                    && !sleep_with_countdown(wait, &cancel, |rem| {
                        let mut t = lock_or_recover(&task_lock);
                        t.countdown = if rem > 0 {
                            format!("{rem} 秒")
                        } else {
                            String::new()
                        };
                        mgr.emit_task_countdown(&t);
                    })
                    .await
                {
                    return;
                }
            }
            let task_id = lock_or_recover(&task_lock).id.clone();
            let Some(acc) = acc_map.get(&aid) else {
                mgr.record_item(&task_id, &key, idx as i64, &aid, "安全加固", "失败", "账号已移除");
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                mgr.save_task_snapshot(&mut t);
                return;
            };
            let label = acc.display_label();
            mgr.record_item(&task_id, &key, idx as i64, &label, "安全加固", "执行中", "正在应用隐私与安全策略…");

            let mut ok_parts: Vec<String> = Vec::new();
            let mut err_parts: Vec<String> = Vec::new();
            let mut account_fatal = false;
            let mut cancelled_mid_account = false;

            if cfg_arc.hide_phone
                || cfg_arc.restrict_group_invite
                || cfg_arc.hide_last_seen
                || cfg_arc.hide_forwards
                || cfg_arc.archive_stranger_dms
                || cfg_arc.hide_read_marks
                || cfg_arc.default_ttl_days.is_some()
                || cfg_arc.account_ttl_days.is_some()
                || cfg_arc.enable_sensitive_content
                || cfg_arc.disable_contact_signup_notify
            {
                let priv_opt = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        cancelled_mid_account = true;
                        None
                    }
                    r = apply_account_privacy(
                        acc,
                        &settings,
                        &mgr.history_pool,
                        cfg_arc.hide_phone,
                        cfg_arc.restrict_group_invite,
                        cfg_arc.hide_last_seen,
                        cfg_arc.hide_forwards,
                        cfg_arc.archive_stranger_dms,
                        cfg_arc.hide_read_marks,
                        cfg_arc.default_ttl_days,
                        cfg_arc.account_ttl_days,
                        cfg_arc.enable_sensitive_content,
                        cfg_arc.disable_contact_signup_notify,
                    ) => Some(r),
                };
                if let Some(priv_res) = priv_opt {
                    match priv_res {
                        Ok(applied) => ok_parts.extend(applied),
                        Err(e) => {
                            let msg = e.to_string();
                            mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                            let issue = crate::tasks::classify_runtime_issue_from_note(&msg);
                            if matches!(
                                issue,
                                Some(
                                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                                        | crate::tasks::AccountRuntimeIssue::Frozen
                                )
                            ) {
                                mgr.invalidate_account_session(&acc.id).await;
                                account_fatal = true;
                            }
                            err_parts.push(msg);
                        }
                    }
                }
            }

            if !account_fatal && !cancelled_mid_account && cfg_arc.kick_other_devices {
                if cancel.is_cancelled() {
                    cancelled_mid_account = true;
                } else {
                    let kick_opt = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            cancelled_mid_account = true;
                            None
                        }
                        r = kick_account_devices(acc, &settings, &mgr.history_pool, None) => Some(r),
                    };
                    if let Some(kick_res) = kick_opt {
                        match kick_res {
                            Ok(()) => ok_parts.push("踢出其他设备".to_string()),
                            Err(e) => {
                                let msg = e.to_string();
                                mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                                let issue = crate::tasks::classify_runtime_issue_from_note(&msg);
                                if matches!(
                                    issue,
                                    Some(
                                        crate::tasks::AccountRuntimeIssue::AuthInvalid
                                            | crate::tasks::AccountRuntimeIssue::Frozen
                                    )
                                ) {
                                    mgr.invalidate_account_session(&acc.id).await;
                                    account_fatal = true;
                                }
                                err_parts.push(format!("踢设备失败: {msg}"));
                            }
                        }
                    }
                }
            }

            if !account_fatal && !cancelled_mid_account && cfg_arc.set_twofa {
                if cancel.is_cancelled() {
                    cancelled_mid_account = true;
                } else if let Some(ref creds) = *creds_arc {
                    let cur_pw = creds.current_pw.as_str();
                    let new_pw = creds.new_pw.as_str();
                    let twofa_opt = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            cancelled_mid_account = true;
                            None
                        }
                        r = update_twofa_password(
                            acc,
                            &settings,
                            &mgr.history_pool,
                            cur_pw,
                            new_pw,
                            &cfg_arc.twofa_hint,
                        ) => Some(r),
                    };
                    if let Some(twofa_res) = twofa_opt {
                        match twofa_res {
                            Ok(()) => ok_parts.push("更新 2FA 密码".to_string()),
                            Err(e) => {
                                let msg = e.to_string();
                                mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                                if matches!(
                                    crate::tasks::classify_runtime_issue_from_note(&msg),
                                    Some(
                                        crate::tasks::AccountRuntimeIssue::AuthInvalid
                                            | crate::tasks::AccountRuntimeIssue::Frozen
                                    )
                                ) {
                                    mgr.invalidate_account_session(&acc.id).await;
                                }
                                err_parts.push(format!("2FA 失败: {msg}"));
                            }
                        }
                    }
                }
            }

            let (state, note) =
                security_harden_item_outcome(cancelled_mid_account, &ok_parts, &err_parts);

            mgr.record_item(&task_id, &key, idx as i64, &label, "安全加固", state, &note);
            mgr.append_log(&acc.phone, "批量安全加固", state, &note);
            {
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!(
                    "已加固 {} / {}（成功 {}，失败 {}）",
                    t.processed, t.total, t.succeeded, t.failed
                );
                mgr.save_task_snapshot(&mut t);
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    // 显式触发守卫提前擦除 2FA 内存密码
    drop(_secret_guard);

    *task = lock_or_recover(&task_lock).clone();
    mgr.recount_task_from_items(task);
    if cancel.is_cancelled() {
        mgr.finish_worker(task, "已停止", "批量安全加固已停止，已完成的账号策略仍生效");
    } else {
        let st = if task.failed > 0 { "完成（有失败）" } else { "已完成" };
        mgr.finish_worker(
            task,
            st,
            &format!(
                "批量安全加固完成：成功 {}，失败 {}",
                task.succeeded, task.failed
            ),
        );
    }
}
