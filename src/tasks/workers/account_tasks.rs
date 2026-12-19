//! 账号体检类后台任务执行器（登录检测、双向受限检测、用户名查重）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::models::TaskRecord;
use crate::storage::now_str;
use crate::tasks::TaskManager;
use crate::telegram::account_ops::{
    check_account_login, check_account_restriction, check_username_for_account,
};
use crate::telegram::limiter::sleep_with_countdown;

use super::{AccountIdsTaskConfig, UsernameCheckTaskConfig, load_account_map};

// ---------- 1. Login Check ----------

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

    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        let key = format!("acc:{aid}");
        if skip_keys.contains(&key) {
            continue;
        }
        let aid = aid.clone();
        let mgr = Arc::clone(mgr);
        let settings = Arc::clone(&settings);
        let acc_map = Arc::clone(&acc_map);
        let task_lock = Arc::clone(&task_lock);
        let sem = Arc::clone(&sem);
        let cancel = cancel.clone();
        let interval = cfg.interval;

        handles.push(tokio::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            if cancel.is_cancelled() {
                return;
            }
            if idx > 0 && interval > 0 {
                let wait = if concurrency == 1 { interval } else { interval.min(3) };
                if wait > 0
                    && !sleep_with_countdown(wait, &cancel, |rem| {
                        let mut t = task_lock.lock().unwrap();
                        t.countdown = if rem > 0 { format!("{rem} 秒") } else { String::new() };
                        mgr.emit_task_countdown(&t);
                    })
                    .await
                {
                    return;
                }
            }
            let task_id = task_lock.lock().unwrap().id.clone();
            let Some(mut acc) = acc_map.get(&aid).cloned() else {
                mgr.record_item(&task_id, &key, idx as i64, &aid, "登录检测", "失败", "账号已移除");
                let mut t = task_lock.lock().unwrap();
                mgr.recount_task_from_items(&mut t);
                t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
                mgr.save_task_snapshot(&mut t);
                return;
            };

            let label = acc.display_label();
            mgr.record_item(&task_id, &key, idx as i64, &label, "登录检测", "执行中", "正在连接并验证登录");
            let res = check_account_login(&acc, &settings, &mgr.history_pool).await;

            acc.status = res.status.clone();
            if res.valid {
                acc.name = res.name;
                acc.username = res.username;
                acc.phone = res.phone;
                acc.about = res.about;
            }
            acc.updated_at = now_str();
            let _ = mgr.storage.upsert_account(&acc);
            mgr.emit_account(&acc);

            let item_state = if res.valid { "成功" } else { "失败" };
            mgr.record_item(&task_id, &key, idx as i64, &label, "登录检测", item_state, &res.note);
            mgr.append_log(&acc.phone, "检测登录", item_state, &res.note);
            let mut t = task_lock.lock().unwrap();
            mgr.recount_task_from_items(&mut t);
            t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
            mgr.save_task_snapshot(&mut t);
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    let mut final_t = task_lock.lock().unwrap().clone();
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

    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        let key = format!("acc:{aid}");
        if skip_keys.contains(&key) {
            continue;
        }
        let aid = aid.clone();
        let mgr = Arc::clone(mgr);
        let settings = Arc::clone(&settings);
        let acc_map = Arc::clone(&acc_map);
        let task_lock = Arc::clone(&task_lock);
        let sem = Arc::clone(&sem);
        let cancel = cancel.clone();
        let interval = cfg.interval;

        handles.push(tokio::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            if cancel.is_cancelled() {
                return;
            }
            if idx > 0 && interval > 0 {
                let wait = if concurrency == 1 { interval } else { interval.min(4) };
                if wait > 0
                    && !sleep_with_countdown(wait, &cancel, |rem| {
                        let mut t = task_lock.lock().unwrap();
                        t.countdown = if rem > 0 { format!("{rem} 秒") } else { String::new() };
                        mgr.emit_task_countdown(&t);
                    })
                    .await
                {
                    return;
                }
            }
            let task_id = task_lock.lock().unwrap().id.clone();
            let Some(mut acc) = acc_map.get(&aid).cloned() else {
                mgr.record_item(&task_id, &key, idx as i64, &aid, "@SpamBot", "失败", "账号已移除");
                let mut t = task_lock.lock().unwrap();
                mgr.recount_task_from_items(&mut t);
                t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
                mgr.save_task_snapshot(&mut t);
                return;
            };

            let label = acc.display_label();
            mgr.record_item(&task_id, &key, idx as i64, &label, "@SpamBot", "执行中", "正在向 @SpamBot 查询状态");
            let res = check_account_restriction(&acc, &settings, &mgr.history_pool, &cancel).await;

            acc.restriction_status = res.status.clone();
            acc.restriction_checked_at = res.checked_at;
            acc.restriction_note = res.note.clone();
            acc.restriction_raw = res.raw;
            acc.restriction_until = res.until;
            if res.status == "登录失效" {
                acc.status = "登录失效".into();
            }
            acc.updated_at = now_str();
            let _ = mgr.storage.upsert_account(&acc);
            mgr.emit_account(&acc);

            mgr.record_item(&task_id, &key, idx as i64, &label, "@SpamBot", &res.status, &res.note);
            mgr.append_log(&acc.phone, "双向检测", &res.status, &res.note);
            let mut t = task_lock.lock().unwrap();
            mgr.recount_task_from_items(&mut t);
            t.summary = format!("已检测 {} / {} 个账号", t.processed, t.total);
            mgr.save_task_snapshot(&mut t);
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    let mut final_t = task_lock.lock().unwrap().clone();
    mgr.recount_task_from_items(&mut final_t);
    if cancel.is_cancelled() {
        mgr.finish_worker(&mut final_t, "已停止", "双向检测已停止，已完成结果保留");
    } else {
        let summary = format!("双向检测完成（共 {} 个账号）", final_t.processed);
        mgr.finish_worker(&mut final_t, "已完成", &summary);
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
    let mut reserved: HashSet<String> = cfg
        .candidates
        .values()
        .map(|s| s.to_lowercase())
        .collect();
    let mut resolved_map: HashMap<String, serde_json::Value> = HashMap::new();
    task.total = cfg.account_ids.len();

    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        if cancel.is_cancelled() {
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
        if !ok {
            mgr.record_account_runtime_issue_from_note(&acc.id, &note);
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
            if !sleep_with_countdown(cfg.interval, cancel, |_| {}).await {
                mgr.finish_worker(task, "已停止", "用户名检测已停止，未修改资料");
                return;
            }
        }
    }

    mgr.recount_task_from_items(task);
    let status = if task.failed > 0 { "完成（有失败）" } else { "已完成" };
    mgr.finish_worker(
        task,
        status,
        &format!("检测完成：可用 {}，未通过 {}（尚未修改资料）", task.succeeded, task.failed),
    );
}
