//! 群组运营类后台任务执行器（批量加群、批量退群、一键静音归档）。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use chrono::{Local, Utc};
use rand::seq::SliceRandom;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::models::{BroadcastTarget, DailyQuotaKind, GroupTarget, TaskRecord};
use crate::tasks::{AccountRuntimeIssue, TaskManager, classify_runtime_issue_from_note};
use crate::telegram::group_ops::{
    fetch_joined_groups_with_client, join_one_target_with_peers, leave_one_group_with_limiter,
    load_dialog_map, mute_and_archive_account, mute_and_archive_account_with_skip,
    mute_and_archive_peers,
};
use crate::telegram::limiter::{pick_interval, sleep_with_countdown};

use super::{
    AccountIdsTaskConfig, JoinGroupsTaskConfig, LeaveGroupsTaskConfig, MuteArchiveTaskConfig,
    load_account_map,
};

fn lock_or_recover<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------- 5. Bulk Join Groups ----------

/// 执行批量加群任务：支持公开用户名、私有邀请链接与共享文件夹，支持可控多号并发（1..=5）、
/// 单号每日加群上限、每号目标随机打乱、FloodWait 退避以及入群成功后自动刷新本地已加群缓存。
pub(crate) async fn run_join_groups(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: JoinGroupsTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    let settings = Arc::new(mgr.storage.get_settings().unwrap_or_default());
    let acc_map = Arc::new(load_account_map(mgr));
    if cfg.account_ids.is_empty() || cfg.targets.is_empty() {
        mgr.finish_worker(task, "异常结束", "加群账号或目标列表为空");
        return;
    }
    task.total = cfg.account_ids.len().saturating_mul(cfg.targets.len());
    mgr.save_task_snapshot(task);

    let concurrency = cfg
        .concurrency
        .clamp(1, 5)
        .min(cfg.account_ids.len().max(1));
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let initial_seq = mgr
        .storage
        .list_task_items(&task.id)
        .ok()
        .and_then(|v| v.iter().map(|i| i.seq).max())
        .unwrap_or(skip_keys.len() as i64);
    let seq_counter = Arc::new(AtomicI64::new(initial_seq));
    let cfg_arc = Arc::new(cfg.clone());
    let skip_arc = Arc::new(skip_keys.clone());
    let sem = Arc::new(Semaphore::new(concurrency));
    let quota_paused_accounts: Arc<StdMutex<HashSet<String>>> =
        Arc::new(StdMutex::new(HashSet::new()));
    let mut handles = Vec::with_capacity(cfg.account_ids.len());

    let mut spawned_idx = 0usize;
    for aid in &cfg.account_ids {
        let has_pending = cfg
            .targets
            .iter()
            .any(|t| !skip_keys.contains(&format!("join:{aid}:{}", t.link)));
        if !has_pending {
            continue;
        }
        let a_idx = spawned_idx;
        spawned_idx += 1;
        let aid = aid.clone();
        let mgr = Arc::clone(mgr);
        let task_lock = Arc::clone(&task_lock);
        let seq_counter = Arc::clone(&seq_counter);
        let cfg_arc = Arc::clone(&cfg_arc);
        let skip_arc = Arc::clone(&skip_arc);
        let settings = Arc::clone(&settings);
        let acc_map = Arc::clone(&acc_map);
        let sem = Arc::clone(&sem);
        let quota_paused_accounts = Arc::clone(&quota_paused_accounts);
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
            // 串行或首批之后的并发账号按配置错峰启动，降低同秒集中握手
            if a_idx > 0 && cfg_arc.account_interval > 0 {
                let stagger = if concurrency == 1 {
                    cfg_arc.account_interval
                } else {
                    cfg_arc.account_interval.min(5)
                };
                if stagger > 0
                    && !sleep_with_countdown(stagger, &cancel, |rem| {
                        let mut t = lock_or_recover(&task_lock);
                        t.countdown = if rem > 0 {
                            format!("切换账号 {rem} 秒")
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
                for target in &cfg_arc.targets {
                    let key = format!("join:{aid}:{}", target.link);
                    let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    if !skip_arc.contains(&key) {
                        mgr.record_item(&task_id, &key, seq, &aid, &target.label, "失败", "账号已移除");
                    }
                }
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!("已处理 {} / {}", t.processed, t.total);
                mgr.save_task_snapshot(&mut t);
                return;
            };

            let label = acc.display_label();
            let mut pending_targets: Vec<GroupTarget> = cfg_arc
                .targets
                .iter()
                .filter(|t| !skip_arc.contains(&format!("join:{aid}:{}", t.link)))
                .cloned()
                .collect();
            if pending_targets.is_empty() {
                return;
            }
            if cfg_arc.shuffle_targets && pending_targets.len() > 1 {
                pending_targets.shuffle(&mut rand::rng());
            }

            // 综合任务级上限 + 全局安全日配额护栏 + 新号保护档位计算本号实际日加群上限
            let now_dt = Local::now().naive_local();
            let mut eff_join_limit = crate::models::effective_account_daily_limit(
                cfg_arc.daily_limit_per_account,
                settings.global_daily_join_limit,
                acc,
                &settings,
                now_dt,
            );
            let mut quota_day = now_dt.format("%Y-%m-%d").to_string();
            let mut joins_today = if eff_join_limit > 0 {
                mgr.storage
                    .get_daily_quotas_for_day(&quota_day)
                    .ok()
                    .and_then(|m| m.get(&aid).map(|q| q.group_joins))
                    .unwrap_or(0)
            } else {
                0
            };
            if eff_join_limit > 0 && joins_today >= eff_join_limit {
                lock_or_recover(&quota_paused_accounts).insert(aid.clone());
                let cap_note = format!(
                    "已达单号今日加群上限（{eff_join_limit} 个），已暂停等待次日点击「继续」续跑"
                );
                for tgt in &pending_targets {
                    let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    let key = format!("join:{aid}:{}", tgt.link);
                    mgr.record_item(&task_id, &key, seq, &label, &tgt.label, "配额暂停", &cap_note);
                }
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!("已处理 {} / {}", t.processed, t.total);
                mgr.save_task_snapshot(&mut t);
                return;
            }

            let lease_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                r = mgr.acquire_account_session(acc, &settings) => r,
            };
            let lease = match lease_res {
                Ok(l) => l,
                Err(e) => {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let msg = e.to_string();
                    mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                    for tgt in &pending_targets {
                        let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
                        let key = format!("join:{aid}:{}", tgt.link);
                        mgr.record_item(&task_id, &key, seq, &label, &tgt.label, "失败", &msg);
                        mgr.append_log(&acc.phone, &format!("加群 · {}", tgt.label), "失败", &msg);
                    }
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    t.summary = format!("已处理 {} / {}", t.processed, t.total);
                    mgr.save_task_snapshot(&mut t);
                    return;
                }
            };
            if cancel.is_cancelled() {
                return;
            }
            let client = lease.client().clone();
            let mut joined_any_count = 0usize;
            let mut session_invalidated = false;

            for (t_idx, target) in pending_targets.iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                // 实时检查单号每日加群上限（跨午夜自动重新核对并重算新号保护档位）
                if eff_join_limit > 0 {
                    let cur_now = Local::now().naive_local();
                    let cur_day = cur_now.format("%Y-%m-%d").to_string();
                    if cur_day != quota_day {
                        quota_day = cur_day;
                        joins_today = mgr
                            .storage
                            .get_daily_quotas_for_day(&quota_day)
                            .ok()
                            .and_then(|m| m.get(&aid).map(|q| q.group_joins))
                            .unwrap_or(0);
                        eff_join_limit = crate::models::effective_account_daily_limit(
                            cfg_arc.daily_limit_per_account,
                            settings.global_daily_join_limit,
                            acc,
                            &settings,
                            cur_now,
                        );
                    }
                    if joins_today >= eff_join_limit {
                        lock_or_recover(&quota_paused_accounts).insert(aid.clone());
                        let cap_note = format!(
                            "已达单号今日加群上限（{eff_join_limit} 个），剩余目标已暂停等待次日点击「继续」续跑"
                        );
                        for rem_t in pending_targets.iter().skip(t_idx) {
                            let rseq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
                            let rkey = format!("join:{aid}:{}", rem_t.link);
                            mgr.record_item(&task_id, &rkey, rseq, &label, &rem_t.label, "配额暂停", &cap_note);
                        }
                        let mut t = lock_or_recover(&task_lock);
                        mgr.recount_task_from_items(&mut t);
                        t.summary = format!("已处理 {} / {}", t.processed, t.total);
                        mgr.save_task_snapshot(&mut t);
                        break;
                    }
                }

                let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
                let key = format!("join:{aid}:{}", target.link);
                mgr.record_item(&task_id, &key, seq, &label, &target.label, "加入中", "正在核对并加入目标");

                let mut persisted_wait = false;
                let (state, mut note, joined_peers) = join_one_target_with_peers(
                    &client,
                    &acc.id,
                    target,
                    &mgr.limiter,
                    &cancel,
                    |wait_state, rem| {
                        if rem > 0 {
                            let mut t = lock_or_recover(&task_lock);
                            t.countdown = format!("{wait_state} {rem} 秒");
                            t.hold_until = Utc::now().timestamp() as f64 + rem as f64;
                            let msg = format!("{wait_state}，剩余 {rem} 秒，到时自动继续");
                            if !persisted_wait {
                                persisted_wait = true;
                                mgr.record_item(&task_id, &key, seq, &label, &target.label, wait_state, msg);
                                mgr.save_task_snapshot(&mut t);
                            } else {
                                mgr.emit_item_countdown(&task_id, &key, seq, &label, &target.label, wait_state, msg);
                                mgr.emit_task_countdown(&t);
                            }
                        }
                    },
                )
                .await;

                if state == "已停止" {
                    mgr.record_item(
                        &task_id,
                        &key,
                        seq,
                        &label,
                        &target.label,
                        "未完成",
                        "加群任务已手动停止，点击「继续」可续跑",
                    );
                    let mut t = lock_or_recover(&task_lock);
                    t.hold_until = 0.0;
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    break;
                }

                {
                    let mut t = lock_or_recover(&task_lock);
                    t.hold_until = 0.0;
                }
                if state == "成功" {
                    joined_any_count += 1;
                    let now_after = Local::now().naive_local();
                    let today_ymd = now_after.format("%Y-%m-%d").to_string();
                    let db_joins = mgr
                        .storage
                        .increment_daily_quota(&acc.id, &today_ymd, DailyQuotaKind::GroupJoin, 1)
                        .unwrap_or_else(|_| {
                            if quota_day == today_ymd {
                                joins_today + 1
                            } else {
                                1
                            }
                        });
                    if today_ymd != quota_day {
                        quota_day = today_ymd;
                        eff_join_limit = crate::models::effective_account_daily_limit(
                            cfg_arc.daily_limit_per_account,
                            settings.global_daily_join_limit,
                            acc,
                            &settings,
                            now_after,
                        );
                    }
                    joins_today = db_joins;
                    if cfg_arc.auto_mute_archive && !joined_peers.is_empty() && !cancel.is_cancelled() {
                        let muted = mute_and_archive_peers(
                            &client,
                            &acc.id,
                            &joined_peers,
                            &mgr.limiter,
                            &cancel,
                        )
                        .await;
                        if muted > 0 {
                            note.push_str(" · 已自动静音归档");
                        }
                    }
                } else if state == "失败" {
                    mgr.record_account_runtime_issue_from_note(&acc.id, &note);
                    if matches!(
                        classify_runtime_issue_from_note(&note),
                        Some(AccountRuntimeIssue::AuthInvalid | AccountRuntimeIssue::Frozen)
                    ) {
                        lease.invalidate().await;
                        session_invalidated = true;
                    }
                }
                mgr.record_item(&task_id, &key, seq, &label, &target.label, &state, &note);
                mgr.append_log(&acc.phone, &format!("加群 · {}", target.label), &state, &note);
                {
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    t.summary = format!("已处理 {} / {}", t.processed, t.total);
                    mgr.save_task_snapshot(&mut t);
                }

                // 若遇到账号掉线/冻结或达到 500 群上限，则早停该号剩余目标，避免继续无谓失败
                let account_fatal_join = state == "失败"
                    && (classify_runtime_issue_from_note(&note).is_some()
                        || note.contains("数量已达上限"));
                if account_fatal_join {
                    for rem_t in pending_targets.iter().skip(t_idx + 1) {
                        let rseq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
                        let rkey = format!("join:{aid}:{}", rem_t.link);
                        mgr.record_item(
                            &task_id,
                            &rkey,
                            rseq,
                            &label,
                            &rem_t.label,
                            "跳过",
                            &format!("该账号已提前停止后续加群：{note}"),
                        );
                    }
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    t.summary = format!("已处理 {} / {}", t.processed, t.total);
                    mgr.save_task_snapshot(&mut t);
                    break;
                }

                if t_idx + 1 < pending_targets.len() {
                    let wait_secs = pick_interval(cfg_arc.group_interval, cfg_arc.group_interval_max);
                    if wait_secs > 0
                        && !sleep_with_countdown(wait_secs, &cancel, |rem| {
                            let mut t = lock_or_recover(&task_lock);
                            t.countdown = if rem > 0 {
                                format!("下次加群 {rem} 秒")
                            } else {
                                String::new()
                            };
                            mgr.emit_task_countdown(&t);
                        })
                        .await
                    {
                        break;
                    }
                }
            }

            // 入群成功后自动复用当前连接同步本地已加群缓存，群发/退群选择器即刻可见新群；
            // 若会话已因认证失效/冻结被驱逐则直接跳过刷新，避免在死连接上空耗超时；
            // 若刷新中途被取消或超时导致结果不完整（complete == false），则保护既有完整缓存不被残缺列表覆盖
            if joined_any_count > 0 && !session_invalidated && !cancel.is_cancelled() {
                if let Ok((complete, note, groups)) =
                    fetch_joined_groups_with_client(&client, &cancel).await
                {
                    let had_complete_cache = mgr
                        .storage
                        .get_joined_groups_cache(&acc.id)
                        .ok()
                        .flatten()
                        .map(|(_, prev_complete, _, prev_groups)| {
                            prev_complete && !prev_groups.is_empty()
                        })
                        .unwrap_or(false);
                    let (_st, _detail, should_save) = sync_groups_item_outcome(
                        complete,
                        cancel.is_cancelled(),
                        groups.len(),
                        &note,
                        had_complete_cache,
                    );
                    if should_save {
                        let _ = mgr
                            .storage
                            .save_joined_groups(&acc.id, complete, &note, &groups);
                    }
                }
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    let mut final_t = lock_or_recover(&task_lock).clone();
    mgr.recount_task_from_items(&mut final_t);
    if cancel.is_cancelled() {
        mgr.finish_worker(
            &mut final_t,
            "已停止",
            "加群已停止，已加入的群和已提交的申请保留",
        );
    } else {
        let quota_paused_cnt = lock_or_recover(&quota_paused_accounts).len();
        let status = if quota_paused_cnt > 0 {
            "已达每日上限"
        } else if final_t.failed > 0 {
            "完成（有失败）"
        } else {
            "已完成"
        };
        let summary = if quota_paused_cnt > 0 {
            format!(
                "{quota_paused_cnt} 个账号已达今日加群上限：成功 {}，跳过/待审核 {}，失败 {}；剩余目标已暂停，次日点击「继续」自动续跑",
                final_t.succeeded, final_t.skipped, final_t.failed
            )
        } else {
            format!(
                "加群完成：成功 {}，跳过/待审核 {}，失败 {}（已自动刷新新入群缓存）",
                final_t.succeeded, final_t.skipped, final_t.failed
            )
        };
        mgr.finish_worker(&mut final_t, status, &summary);
    }
    *task = final_t;
}

// ---------- 6. Bulk Leave Groups ----------

/// 执行批量退群任务：自动跳过群主身份的群组，退出后刷新本地已加群缓存。
pub(crate) async fn run_leave_groups(
    mgr: &TaskManager,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: LeaveGroupsTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    if cancel.is_cancelled() {
        mgr.finish_worker(task, "已停止", "退群任务已停止");
        return;
    }
    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = load_account_map(mgr);
    task.total = cfg.targets.len();
    let protected_bindings = if cfg.force_leave_bound {
        HashMap::new()
    } else {
        mgr.storage.collect_protected_group_bindings()
    };

    // Group targets by account_id to reuse each client connection; pre-skip business-bound memberships before opening MTProto sessions
    let mut by_account: Vec<(String, Vec<(usize, &BroadcastTarget)>)> = Vec::new();
    let mut order_idx: HashMap<String, usize> = HashMap::new();
    let mut pre_skipped_protected = false;
    for (idx, t) in cfg.targets.iter().enumerate() {
        let key = format!("leave:{idx}");
        if skip_keys.contains(&key) {
            continue;
        }
        if let Some(reasons) = protected_bindings.get(&(t.account_id.trim().to_string(), t.group_id))
        {
            let note = format!(
                "业务安全护栏保护：已绑定{}，自动跳过退群",
                reasons.join("、")
            );
            mgr.record_item(
                &task.id,
                &key,
                idx as i64,
                &t.account_label,
                &t.group_title,
                "跳过",
                &note,
            );
            let phone = acc_map
                .get(&t.account_id)
                .map(|a| a.phone.as_str())
                .unwrap_or(&t.account_label);
            mgr.append_log(phone, &format!("退群 · {}", t.group_title), "跳过", &note);
            pre_skipped_protected = true;
            continue;
        }
        if let Some(&pos) = order_idx.get(&t.account_id) {
            by_account[pos].1.push((idx, t));
        } else {
            order_idx.insert(t.account_id.clone(), by_account.len());
            by_account.push((t.account_id.clone(), vec![(idx, t)]));
        }
    }
    if pre_skipped_protected {
        mgr.recount_task_from_items(task);
        task.summary = format!("已处理 {} / {}", task.processed, task.total);
        mgr.save_task_snapshot(task);
    }

    let mut seen_pair = HashSet::new();
    let mut done_any = false;

    for (aid, items) in by_account {
        if cancel.is_cancelled() {
            mgr.finish_worker(task, "已停止", "退群任务已停止");
            return;
        }
        let Some(acc) = acc_map.get(&aid) else {
            for (idx, t) in items {
                mgr.record_item(
                    &task.id,
                    format!("leave:{idx}"),
                    idx as i64,
                    &t.account_label,
                    &t.group_title,
                    "失败",
                    "账号已移除",
                );
            }
            mgr.recount_task_from_items(task);
            task.summary = format!("已处理 {} / {}", task.processed, task.total);
            mgr.save_task_snapshot(task);
            continue;
        };

        let lease_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                mgr.finish_worker(task, "已停止", "退群任务已停止");
                return;
            }
            r = mgr.acquire_account_session(acc, &settings) => r,
        };
        let lease = match lease_res {
            Ok(l) => l,
            Err(e) => {
                if cancel.is_cancelled() {
                    mgr.finish_worker(task, "已停止", "退群任务已停止");
                    return;
                }
                let msg = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                for (idx, t) in items {
                    mgr.record_item(
                        &task.id,
                        format!("leave:{idx}"),
                        idx as i64,
                        &t.account_label,
                        &t.group_title,
                        "失败",
                        &msg,
                    );
                }
                mgr.recount_task_from_items(task);
                task.summary = format!("已处理 {} / {}", task.processed, task.total);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        if cancel.is_cancelled() {
            mgr.finish_worker(task, "已停止", "退群任务已停止");
            return;
        }
        let client = lease.client().clone();

        let dialogs = match load_dialog_map(&client, cancel).await {
            Ok(d) => d,
            Err(e) => {
                if cancel.is_cancelled() {
                    mgr.finish_worker(task, "已停止", "退群任务已停止");
                    return;
                }
                let msg = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                if matches!(
                    classify_runtime_issue_from_note(&msg),
                    Some(AccountRuntimeIssue::AuthInvalid | AccountRuntimeIssue::Frozen)
                ) {
                    lease.invalidate().await;
                }
                for (idx, t) in items {
                    mgr.record_item(
                        &task.id,
                        format!("leave:{idx}"),
                        idx as i64,
                        &t.account_label,
                        &t.group_title,
                        "失败",
                        &msg,
                    );
                }
                mgr.recount_task_from_items(task);
                task.summary = format!("已处理 {} / {}", task.processed, task.total);
                mgr.save_task_snapshot(task);
                continue;
            }
        };

        // 记录本账号本次成功退出的群 ID，退出完毕后同步裁剪本地已加群缓存，避免群发/退群选择器残留已退群
        let mut left_group_ids: HashSet<i64> = HashSet::new();

        for (pos, &(idx, t)) in items.iter().enumerate() {
            if cancel.is_cancelled() {
                if !left_group_ids.is_empty() {
                    prune_left_groups_cache(mgr, &aid, &left_group_ids);
                }
                mgr.finish_worker(task, "已停止", "退群任务已停止");
                return;
            }
            if done_any {
                let wait_secs = pick_interval(cfg.interval, cfg.interval_max);
                if wait_secs > 0 {
                    if !sleep_with_countdown(wait_secs, cancel, |rem| {
                        task.countdown = if rem > 0 {
                            format!("下次退群 {rem} 秒")
                        } else {
                            String::new()
                        };
                        mgr.emit_task_countdown(task);
                    })
                    .await
                    {
                        if !left_group_ids.is_empty() {
                            prune_left_groups_cache(mgr, &aid, &left_group_ids);
                        }
                        mgr.finish_worker(task, "已停止", "退群任务已停止");
                        return;
                    }
                }
            }
            let key = format!("leave:{idx}");
            if !seen_pair.insert((aid.clone(), t.group_id)) {
                mgr.record_item(
                    &task.id,
                    &key,
                    idx as i64,
                    &t.account_label,
                    &t.group_title,
                    "跳过",
                    "重复目标",
                );
                mgr.recount_task_from_items(task);
                task.summary = format!("已处理 {} / {}", task.processed, task.total);
                mgr.save_task_snapshot(task);
                continue;
            }

            let Some((info, pref)) = dialogs.get(&t.group_id) else {
                mgr.record_item(
                    &task.id,
                    &key,
                    idx as i64,
                    &t.account_label,
                    &t.group_title,
                    "跳过",
                    "已加入群组中未找到该群，可能已经退出",
                );
                left_group_ids.insert(t.group_id);
                mgr.recount_task_from_items(task);
                task.summary = format!("已处理 {} / {}", task.processed, task.total);
                mgr.save_task_snapshot(task);
                continue;
            };

            mgr.record_item(
                &task.id,
                &key,
                idx as i64,
                &t.account_label,
                &t.group_title,
                "执行中",
                "正在退出",
            );
            let (state, note) = leave_one_group_with_limiter(
                &client,
                &acc.id,
                info,
                *pref,
                &mgr.limiter,
                cancel,
                |wstate, rem| {
                    if rem > 0 {
                        task.countdown = format!("{wstate} {rem} 秒");
                        mgr.emit_task_countdown(task);
                    }
                },
            )
            .await;
            task.countdown.clear();
            if state == "已停止" {
                mgr.record_item(
                    &task.id,
                    &key,
                    idx as i64,
                    &t.account_label,
                    &t.group_title,
                    "未完成",
                    "退群任务已手动停止，点击「继续」可续跑",
                );
                mgr.recount_task_from_items(task);
                if !left_group_ids.is_empty() {
                    prune_left_groups_cache(mgr, &aid, &left_group_ids);
                }
                mgr.finish_worker(task, "已停止", "退群任务已停止");
                return;
            }
            done_any = true;
            let mut account_fatal_leave = false;
            if state == "成功" {
                left_group_ids.insert(t.group_id);
            } else if state == "失败" {
                mgr.record_account_runtime_issue_from_note(&acc.id, &note);
                let issue = classify_runtime_issue_from_note(&note);
                if matches!(
                    issue,
                    Some(AccountRuntimeIssue::AuthInvalid | AccountRuntimeIssue::Frozen)
                ) {
                    lease.invalidate().await;
                    account_fatal_leave = true;
                }
            }

            mgr.record_item(
                &task.id,
                &key,
                idx as i64,
                &t.account_label,
                &t.group_title,
                &state,
                &note,
            );
            mgr.append_log(&acc.phone, &format!("退群 · {}", t.group_title), &state, &note);
            mgr.recount_task_from_items(task);
            task.summary = format!("已处理 {} / {}", task.processed, task.total);
            mgr.save_task_snapshot(task);

            if state == "结果未知" {
                if !left_group_ids.is_empty() {
                    prune_left_groups_cache(mgr, &aid, &left_group_ids);
                }
                mgr.finish_worker(task, "异常结束", &note);
                return;
            }
            if account_fatal_leave {
                for &(r_idx, rem_t) in items.iter().skip(pos + 1) {
                    mgr.record_item(
                        &task.id,
                        format!("leave:{r_idx}"),
                        r_idx as i64,
                        &rem_t.account_label,
                        &rem_t.group_title,
                        "跳过",
                        &format!("该账号已提前停止后续退群：{note}"),
                    );
                }
                mgr.recount_task_from_items(task);
                task.summary = format!("已处理 {} / {}", task.processed, task.total);
                mgr.save_task_snapshot(task);
                break;
            }
        }

        if !left_group_ids.is_empty() {
            prune_left_groups_cache(mgr, &aid, &left_group_ids);
        }
    }

    mgr.recount_task_from_items(task);
    let status = if cancel.is_cancelled() {
        "已停止"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    mgr.finish_worker(
        task,
        status,
        &format!("退群任务{status}：成功 {} / {}", task.succeeded, task.total),
    );
}

/// 退群成功后的本地状态清理：同步从 `joined_groups_cache` 移除已退出的群，并自动清除对应的 7 日禁言/拒发账本记录，
/// 避免运营点击「一键退群清理禁言群」后，驾驶舱/群组资产库/Prometheus 仍残留已退群的幽灵禁言告警。
pub(crate) fn cleanup_left_groups_local_state(
    storage: &crate::storage::Storage,
    account_id: &str,
    left_ids: &HashSet<i64>,
) -> usize {
    if left_ids.is_empty() {
        return 0;
    }
    let pairs: Vec<(String, i64)> = left_ids
        .iter()
        .map(|&gid| (account_id.to_string(), gid))
        .collect();
    let cleared = storage.clear_engage_write_blocks(&pairs).unwrap_or(0);
    if let Ok(Some((_fetched_at, complete, note, mut groups))) =
        storage.get_joined_groups_cache(account_id)
    {
        let before = groups.len();
        groups.retain(|g| !left_ids.contains(&g.id));
        if groups.len() != before {
            let _ = storage.save_joined_groups(account_id, complete, &note, &groups);
        }
    }
    cleared
}

/// 从本地 `joined_groups_cache` 中移除已成功退出的群组 ID，并清理对应禁言跳过账本。
fn prune_left_groups_cache(mgr: &TaskManager, account_id: &str, left_ids: &HashSet<i64>) {
    let _ = cleanup_left_groups_local_state(&mgr.storage, account_id, left_ids);
}

// ---------- 7. Mute & Archive ----------

/// 从单账号静音归档任务的断点 `skip_keys`（格式 `ma:{gid}`）提取已完成群组 ID 集合，供续跑精确跳过已静音对话。
pub(crate) fn extract_mute_archive_skip_gids(skip_keys: &HashSet<String>) -> HashSet<i64> {
    skip_keys
        .iter()
        .filter_map(|k| k.strip_prefix("ma:").and_then(|s| s.parse::<i64>().ok()))
        .collect()
}

/// 解析静音归档任务的有效账号列表（优先使用 `account_ids`，兼容单账号旧字段 `account_id`，保序去重）。
pub(crate) fn resolve_mute_archive_target_ids(cfg: &MuteArchiveTaskConfig) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if !cfg.account_ids.is_empty() {
        for id in &cfg.account_ids {
            let trimmed = id.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
    }
    if out.is_empty() {
        let trimmed = cfg.account_id.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 执行一键静音并归档任务：
/// - 单账号模式：按群组/频道逐条记录 `ma:{gid}` 明细；
/// - 多账号批量模式：按受控并发（1..=3）逐号静音归档非白名单对话，支持断点续跑（跳过已完成的 `acc:{aid}`）。
pub(super) async fn run_mute_archive(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: MuteArchiveTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    let target_ids = resolve_mute_archive_target_ids(&cfg);
    if target_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "未指定待静音归档账号");
        return;
    }
    let settings = mgr.storage.get_settings().unwrap_or_default();

    // 单账号路径保持与既有 per-dialog 行为完全一致
    if target_ids.len() == 1 && cfg.account_ids.len() <= 1 {
        let Some(acc) = mgr.storage.get_account(&target_ids[0]).ok().flatten() else {
            mgr.finish_worker(task, "异常结束", "账号不存在");
            return;
        };
        let label = acc.display_label();
        let mut seq = mgr
            .storage
            .list_task_items(&task.id)
            .ok()
            .and_then(|v| v.iter().map(|i| i.seq).max())
            .unwrap_or(0);

        let skip_gids = extract_mute_archive_skip_gids(skip_keys);
        let res = mute_and_archive_account_with_skip(
            &acc,
            &cfg.exclusions,
            &skip_gids,
            &settings,
            &mgr.history_pool,
            &mgr.limiter,
            cancel,
            |gid, title, state, note| {
                seq += 1;
                if state == "失败" {
                    mgr.record_account_runtime_issue_from_note(&acc.id, note);
                }
                mgr.record_item(&task.id, format!("ma:{gid}"), seq, &label, title, state, note);
                mgr.append_log(&acc.phone, "静音归档", state, &format!("{title}：{note}"));
                mgr.recount_task_from_items(task);
                task.total = task.total.max(task.processed);
                task.summary = format!("已处理 {} 个群组/频道", task.processed);
                mgr.save_task_snapshot(task);
            },
        )
        .await;

        match res {
            Ok(note) => {
                let st = if cancel.is_cancelled() {
                    "已停止"
                } else if task.failed > 0 {
                    "完成（有失败）"
                } else {
                    "已完成"
                };
                mgr.finish_worker(task, st, &note);
            }
            Err(e) => {
                if cancel.is_cancelled() {
                    mgr.finish_worker(task, "已停止", "静音归档已手动停止");
                    return;
                }
                let msg = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                if matches!(
                    classify_runtime_issue_from_note(&msg),
                    Some(AccountRuntimeIssue::AuthInvalid | AccountRuntimeIssue::Frozen)
                ) {
                    mgr.invalidate_account_session(&acc.id).await;
                }
                let st = super::broadcast_tasks::classify_broadcast_stop_status(&msg);
                mgr.finish_worker(task, st, &msg);
            }
        }
        return;
    }

    // 多账号批量静音归档（按账号粒度断点续跑 + 有界并发）
    task.total = target_ids.len();
    mgr.save_task_snapshot(task);

    let concurrency = cfg.concurrency.clamp(1, 3).min(target_ids.len().max(1));
    let sem = Arc::new(tokio::sync::Semaphore::new(concurrency));
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let settings_arc = Arc::new(settings);
    let exclusions_arc = Arc::new(cfg.exclusions.clone());
    let mut handles = Vec::with_capacity(target_ids.len());

    for (idx, aid) in target_ids.iter().enumerate() {
        let key = format!("acc:{aid}");
        if skip_keys.contains(&key) {
            continue;
        }
        let seq = (idx + 1) as i64;
        let aid = aid.clone();
        let mgr_c = Arc::clone(mgr);
        let cancel_c = cancel.clone();
        let sem_c = Arc::clone(&sem);
        let task_lock_c = Arc::clone(&task_lock);
        let settings_c = Arc::clone(&settings_arc);
        let exclusions_c = Arc::clone(&exclusions_arc);
        let task_id = task.id.clone();

        handles.push(tokio::spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = cancel_c.cancelled() => return,
                p = sem_c.acquire_owned() => match p {
                    Ok(v) => v,
                    Err(_) => return,
                }
            };
            if cancel_c.is_cancelled() {
                return;
            }
            let Some(acc) = mgr_c.storage.get_account(&aid).ok().flatten() else {
                mgr_c.record_item(&task_id, &key, seq, &aid, "-", "跳过", "账号不存在");
                let mut t = lock_or_recover(&task_lock_c);
                mgr_c.recount_task_from_items(&mut t);
                mgr_c.save_task_snapshot(&mut t);
                return;
            };
            let label = acc.display_label();
            mgr_c.record_item(&task_id, &key, seq, &label, "全部非白名单会话", "执行中", "正在扫描并静音归档…");
            let mut processed_dialogs = 0usize;
            let mut failed_dialogs = 0usize;
            let res = mute_and_archive_account(
                &acc,
                &exclusions_c,
                &settings_c,
                &mgr_c.history_pool,
                &mgr_c.limiter,
                &cancel_c,
                |_gid, _title, st, note| {
                    processed_dialogs += 1;
                    if st == "失败" {
                        failed_dialogs += 1;
                        mgr_c.record_account_runtime_issue_from_note(&acc.id, note);
                    }
                },
            )
            .await;

            match res {
                Ok(note) => {
                    if cancel_c.is_cancelled() {
                        mgr_c.record_item(
                            &task_id,
                            &key,
                            seq,
                            &label,
                            "全部非白名单会话",
                            "未完成",
                            "任务已停止（可续跑补齐）",
                        );
                    } else if failed_dialogs > 0 {
                        let full = format!("{note}（处理 {processed_dialogs} 个，失败 {failed_dialogs} 个）");
                        mgr_c.record_item(&task_id, &key, seq, &label, "全部非白名单会话", "失败", &full);
                        mgr_c.append_log(&acc.phone, "批量静音归档", "失败", &full);
                    } else {
                        mgr_c.record_item(&task_id, &key, seq, &label, "全部非白名单会话", "已静音并归档", &note);
                        mgr_c.append_log(&acc.phone, "批量静音归档", "成功", &note);
                    }
                }
                Err(e) => {
                    if cancel_c.is_cancelled() {
                        mgr_c.record_item(
                            &task_id,
                            &key,
                            seq,
                            &label,
                            "全部非白名单会话",
                            "未完成",
                            "任务已停止（可续跑补齐）",
                        );
                    } else {
                        let msg = e.to_string();
                        mgr_c.record_account_runtime_issue_from_note(&acc.id, &msg);
                        if matches!(
                            classify_runtime_issue_from_note(&msg),
                            Some(AccountRuntimeIssue::AuthInvalid | AccountRuntimeIssue::Frozen)
                        ) {
                            mgr_c.invalidate_account_session(&acc.id).await;
                        }
                        mgr_c.record_item(&task_id, &key, seq, &label, "全部非白名单会话", "失败", &msg);
                        mgr_c.append_log(&acc.phone, "批量静音归档", "失败", &msg);
                    }
                }
            }
            let mut t = lock_or_recover(&task_lock_c);
            mgr_c.recount_task_from_items(&mut t);
            t.summary = format!(
                "已处理 {}/{} 个账号（成功 {} · 失败 {}）",
                t.succeeded + t.failed + t.skipped,
                t.total,
                t.succeeded,
                t.failed
            );
            mgr_c.save_task_snapshot(&mut t);
        }));
    }

    for h in handles {
        let _ = h.await;
    }
    let mut final_task = lock_or_recover(&task_lock).clone();
    mgr.recount_task_from_items(&mut final_task);
    let st = if cancel.is_cancelled() {
        "已停止"
    } else if final_task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    let summary = format!(
        "批量静音归档结束：成功 {} · 失败 {} · 跳过 {}",
        final_task.succeeded, final_task.failed, final_task.skipped
    );
    mgr.finish_worker(&mut final_task, st, &summary);
    *task = final_task;
}

// ---------- 8. Batch Sync Joined Groups Cache ----------

/// 计算批量同步已加群缓存单账号落库与明细判定策略：
/// - 任务被手动停止时不覆盖旧缓存并标记「未完成」，以便断点续跑补齐该号；
/// - 完整读取（`complete == true`）直接覆盖本地缓存并标记「成功」；
/// - 读取中途因超时/网络中断不完整（`complete == false`）时标记「失败」（支持一键重跑失败），
///   且若该号原本已有一份完整缓存，则保留旧完整缓存避免被少量残缺列表覆盖。
pub(crate) fn sync_groups_item_outcome(
    complete: bool,
    cancelled: bool,
    count: usize,
    note: &str,
    had_complete_cache: bool,
) -> (&'static str, String, bool) {
    if cancelled || (!complete && note == "读取已停止") {
        return (
            "未完成",
            "同步已手动停止，保留原有已加群缓存（点击「继续」可续跑）".to_string(),
            false,
        );
    }
    if complete {
        return ("成功", format!("已缓存 {count} 个群组/频道（{note}）"), true);
    }
    if had_complete_cache {
        (
            "失败",
            format!("同步未完成（{note}，本次仅读到 {count} 个），已保留原有完整缓存防数据残缺"),
            false,
        )
    } else {
        (
            "失败",
            format!("同步未完成（{note}，已暂存部分缓存 {count} 个，建议重跑失败补齐）"),
            count > 0,
        )
    }
}

/// 批量并发同步指定账号的已加群/频道列表至本地缓存（常用于夜间定时刷新跨账号群组资产库）。
pub(crate) async fn run_sync_groups(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: AccountIdsTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("同步群缓存任务配置损坏: {e}"));
            return;
        }
    };
    let settings = Arc::new(mgr.storage.get_settings().unwrap_or_default());
    let acc_map = Arc::new(load_account_map(mgr));
    task.total = cfg.account_ids.len();
    mgr.save_task_snapshot(task);

    if cfg.account_ids.is_empty() {
        mgr.finish_worker(task, "已完成", "无待同步账号");
        return;
    }

    let concurrency = cfg
        .concurrency
        .clamp(1, 5)
        .min(cfg.account_ids.len().max(1));
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let initial_seq = mgr
        .storage
        .list_task_items(&task.id)
        .ok()
        .and_then(|v| v.iter().map(|i| i.seq).max())
        .unwrap_or(skip_keys.len() as i64);
    let seq_counter = Arc::new(AtomicI64::new(initial_seq));
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut handles = Vec::with_capacity(cfg.account_ids.len());
    let mut spawned_idx = 0usize;

    for aid in &cfg.account_ids {
        let item_key = format!("sync:{aid}");
        if skip_keys.contains(&item_key) {
            continue;
        }
        let my_spawn_idx = spawned_idx;
        spawned_idx += 1;
        let aid = aid.clone();
        let mgr = Arc::clone(mgr);
        let task_lock = Arc::clone(&task_lock);
        let seq_counter = Arc::clone(&seq_counter);
        let settings = Arc::clone(&settings);
        let acc_map = Arc::clone(&acc_map);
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
                let stagger = if concurrency == 1 { interval } else { interval.min(5) };
                if stagger > 0
                    && !sleep_with_countdown(stagger, &cancel, |rem| {
                        let mut t = lock_or_recover(&task_lock);
                        t.countdown = if rem > 0 {
                            format!("切换账号 {rem} 秒")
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
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
            let Some(acc) = acc_map.get(&aid) else {
                mgr.record_item(&task_id, &item_key, seq, &aid, "已加群缓存", "失败", "账号已移除");
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                t.summary = format!("已同步 {} / {}", t.processed, t.total);
                mgr.save_task_snapshot(&mut t);
                return;
            };
            let label = acc.display_label();
            let acquire_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                r = mgr.acquire_account_session(acc, &settings) => Some(r),
            };
            let res = match acquire_res {
                None => Err("已停止".to_string()),
                Some(Ok(lease)) => match fetch_joined_groups_with_client(lease.client(), &cancel).await {
                    Ok(v) => Ok(v),
                    Err(e) => {
                        let msg = e.to_string();
                        if matches!(
                            classify_runtime_issue_from_note(&msg),
                            Some(AccountRuntimeIssue::AuthInvalid | AccountRuntimeIssue::Frozen)
                        ) {
                            lease.invalidate().await;
                        }
                        Err(msg)
                    }
                },
                Some(Err(e)) => Err(e.to_string()),
            };
            match res {
                Ok((complete, note, groups)) => {
                    let count = groups.len();
                    let had_complete_cache = mgr
                        .storage
                        .get_joined_groups_cache(&acc.id)
                        .ok()
                        .flatten()
                        .map(|(_, prev_complete, _, prev_groups)| {
                            prev_complete && !prev_groups.is_empty()
                        })
                        .unwrap_or(false);
                    let (item_state, detail, should_save) = sync_groups_item_outcome(
                        complete,
                        cancel.is_cancelled(),
                        count,
                        &note,
                        had_complete_cache,
                    );
                    if should_save {
                        let _ = mgr
                            .storage
                            .save_joined_groups(&acc.id, complete, &note, &groups);
                    }
                    mgr.record_item(
                        &task_id,
                        &item_key,
                        seq,
                        &label,
                        "已加群缓存",
                        item_state,
                        &detail,
                    );
                    mgr.append_log(&acc.phone, "同步已加群缓存", item_state, &detail);
                }
                Err(err_msg) => {
                    if cancel.is_cancelled() {
                        mgr.record_item(
                            &task_id,
                            &item_key,
                            seq,
                            &label,
                            "已加群缓存",
                            "未完成",
                            "同步已手动停止，保留原有已加群缓存（点击「继续」可续跑）",
                        );
                    } else {
                        mgr.record_account_runtime_issue_from_note(&acc.id, &err_msg);
                        mgr.record_item(&task_id, &item_key, seq, &label, "已加群缓存", "失败", &err_msg);
                        mgr.append_log(&acc.phone, "同步已加群缓存", "失败", &err_msg);
                    }
                }
            }
            let mut t = lock_or_recover(&task_lock);
            mgr.recount_task_from_items(&mut t);
            t.summary = format!(
                "已同步 {} / {}（成功 {} · 失败 {}）",
                t.processed, t.total, t.succeeded, t.failed
            );
            mgr.save_task_snapshot(&mut t);
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    *task = lock_or_recover(&task_lock).clone();
    task.countdown.clear();
    mgr.recount_task_from_items(task);
    let status = if cancel.is_cancelled() {
        "已停止"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    mgr.finish_worker(
        task,
        status,
        &format!(
            "群缓存同步结束：成功 {} / {}（失败 {}）",
            task.succeeded, task.total, task.failed
        ),
    );
}
