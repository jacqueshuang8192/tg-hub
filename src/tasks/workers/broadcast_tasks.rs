//! 批量群发后台任务执行器（多轮循环、多号并发隔离、活跃窗口与图片复用）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::{Local, Utc};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::models::{BroadcastTarget, TaskRecord};
use crate::scheduler::{is_within_active_window, seconds_until_window_start};
use crate::tasks::TaskManager;
use crate::telegram::broadcast_ops::{
    ResolvedForward, SendOutcome, preload_content_images, resolve_forward_source,
    send_broadcast_item,
};
use crate::telegram::client::ManagedClient;
use crate::telegram::group_ops::load_dialog_map;
use crate::telegram::limiter::{pick_interval, sleep_with_countdown};

use super::{BroadcastTaskConfig, load_account_map};

// ---------- 8. Bulk Broadcast (Multi-round / Quiet Hours / Per-Account Isolation & Concurrency) ----------

/// 单个账号在群发任务期间持有的长连接、对话缓存、转发源及图片媒体复用缓存。
struct AccountBroadcastSession {
    managed: ManagedClient,
    dialogs: HashMap<i64, (crate::models::JoinedGroupInfo, grammers_session::types::PeerRef)>,
    forward: Option<ResolvedForward>,
    photo_cache: HashMap<usize, grammers_client::media::Media>,
}

/// 若配置了活跃发送时段，则在静默时段内挂起等待，并每秒推送剩余休眠提示。
async fn wait_for_active_window(
    active_start: Option<&str>,
    active_end: Option<&str>,
    cancel: &CancellationToken,
    mgr: &TaskManager,
    task_lock: &StdMutex<TaskRecord>,
) -> bool {
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let now_time = Local::now().time();
        if is_within_active_window(active_start, active_end, now_time) {
            return true;
        }
        let start_label = active_start.unwrap_or("09:00").trim();
        let rem_secs = seconds_until_window_start(start_label, now_time);
        let mins = (rem_secs + 59) / 60;
        {
            let mut t = task_lock.lock().unwrap();
            t.countdown = format!("静默休眠 · 等待 {start_label} 恢复（约 {mins} 分钟）");
            mgr.emit_task_countdown(&t);
        }
        let step = Duration::from_secs(rem_secs.min(15));
        tokio::select! {
            _ = cancel.cancelled() => return false,
            _ = tokio::time::sleep(step) => {}
        }
    }
}

/// 执行多轮并发批量群发任务：单号故障自动熔断隔离，支持多图轮换与 `copy_media` 复用。
pub(super) async fn run_broadcast(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: BroadcastTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    let preloaded_images = match preload_content_images(&mgr.uploads_dir, &cfg.content).await {
        Ok(imgs) => Arc::new(imgs),
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &e.to_string());
            return;
        }
    };

    let settings = Arc::new(mgr.storage.get_settings().unwrap_or_default());
    let acc_map = Arc::new(load_account_map(mgr));
    let per_round = cfg.targets.len();
    task.total = if cfg.rounds == 0 {
        per_round
    } else {
        per_round * cfg.rounds as usize
    };
    mgr.save_task_snapshot(task);

    // Group targets by account_id while preserving original target indices
    let mut account_groups: Vec<(String, Vec<(usize, BroadcastTarget)>)> = Vec::new();
    let mut acc_order: HashMap<String, usize> = HashMap::new();
    for (t_idx, target) in cfg.targets.iter().enumerate() {
        if let Some(&pos) = acc_order.get(&target.account_id) {
            account_groups[pos].1.push((t_idx, target.clone()));
        } else {
            acc_order.insert(target.account_id.clone(), account_groups.len());
            account_groups.push((target.account_id.clone(), vec![(t_idx, target.clone())]));
        }
    }
    let total_accounts = account_groups.len();
    let concurrency = cfg.concurrency.clamp(1, 5).min(total_accounts.max(1));

    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let excluded_targets: Arc<StdMutex<HashSet<(String, i64)>>> =
        Arc::new(StdMutex::new(HashSet::new()));
    let dead_accounts: Arc<StdMutex<HashMap<String, String>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    let sessions: Arc<AsyncMutex<HashMap<String, Arc<AsyncMutex<AccountBroadcastSession>>>>> =
        Arc::new(AsyncMutex::new(HashMap::new()));
    let cfg_arc = Arc::new(cfg.clone());
    let skip_arc = Arc::new(skip_keys.clone());

    let mut round: u32 = 1;
    loop {
        if cancel.is_cancelled() {
            let mut t = task_lock.lock().unwrap().clone();
            mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
            *task = t;
            return;
        }
        if cfg.rounds > 0 && round > cfg.rounds {
            break;
        }
        if cfg.rounds == 0 {
            let mut t = task_lock.lock().unwrap();
            t.total = per_round * round as usize;
            mgr.save_task_snapshot(&mut t);
        }

        // Wait for quiet-hours active window before starting this round
        if !wait_for_active_window(
            cfg.active_start.as_deref(),
            cfg.active_end.as_deref(),
            cancel,
            mgr,
            &task_lock,
        )
        .await
        {
            let mut t = task_lock.lock().unwrap().clone();
            mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
            *task = t;
            return;
        }

        let sem = Arc::new(Semaphore::new(concurrency));
        let mut handles = Vec::with_capacity(account_groups.len());

        for (aid, acc_targets) in &account_groups {
            let aid = aid.clone();
            let acc_targets = acc_targets.clone();
            let sem = Arc::clone(&sem);
            let mgr = Arc::clone(mgr);
            let task_lock = Arc::clone(&task_lock);
            let excluded_targets = Arc::clone(&excluded_targets);
            let dead_accounts = Arc::clone(&dead_accounts);
            let sessions = Arc::clone(&sessions);
            let cfg_arc = Arc::clone(&cfg_arc);
            let skip_arc = Arc::clone(&skip_arc);
            let settings = Arc::clone(&settings);
            let acc_map = Arc::clone(&acc_map);
            let preloaded_images = Arc::clone(&preloaded_images);
            let cancel = cancel.clone();

            handles.push(tokio::spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                if cancel.is_cancelled() {
                    return;
                }
                let task_id = task_lock.lock().unwrap().id.clone();

                // Check if this account was already isolated/disabled in a previous round
                if let Some(reason) = dead_accounts.lock().unwrap().get(&aid).cloned() {
                    for (t_idx, target) in &acc_targets {
                        let seq = ((round - 1) as usize * per_round + *t_idx) as i64;
                        let key = format!("r{round}:t{t_idx}");
                        if skip_arc.contains(&key) {
                            continue;
                        }
                        let target_display = format!("第{round}轮 · {}", target.group_title);
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "跳过",
                            &format!("账号已熔断跳过：{reason}"),
                        );
                    }
                    let mut t = task_lock.lock().unwrap();
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    return;
                }

                // Filter actionable items for this account in this round
                let pending_items: Vec<(usize, BroadcastTarget)> = acc_targets
                    .iter()
                    .filter(|(t_idx, _)| !skip_arc.contains(&format!("r{round}:t{t_idx}")))
                    .cloned()
                    .collect();
                if pending_items.is_empty() {
                    return;
                }

                let fail_account = |reason: &str, alert_event: &'static str, from_pos: usize| {
                    dead_accounts
                        .lock()
                        .unwrap()
                        .insert(aid.clone(), reason.to_string());
                    let phone_str = acc_map
                        .get(&aid)
                        .map(|a| a.display_label())
                        .unwrap_or_else(|| aid.clone());
                    for (t_idx, target) in pending_items.iter().skip(from_pos) {
                        let seq = ((round - 1) as usize * per_round + *t_idx) as i64;
                        let key = format!("r{round}:t{t_idx}");
                        let target_display = format!("第{round}轮 · {}", target.group_title);
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "失败",
                            &format!("账号隔离停止：{reason}"),
                        );
                    }
                    mgr.append_log(
                        acc_map.get(&aid).map(|a| a.phone.as_str()).unwrap_or(&aid),
                        "群发账号隔离",
                        "失败",
                        reason,
                    );
                    if total_accounts > 1 {
                        mgr.notify_alert(
                            alert_event,
                            format!("单账号异常已隔离 ({phone_str})"),
                            format!("原因：{reason}\n其他健康账号将继续执行本群发任务。"),
                        );
                    }
                    let mut t = task_lock.lock().unwrap();
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                };

                // Ensure connected session for this account (cached across rounds)
                let session_arc = {
                    let guard = sessions.lock().await;
                    guard.get(&aid).cloned()
                };

                let session_arc = match session_arc {
                    Some(s) => s,
                    None => {
                        let Some(acc) = acc_map.get(&aid) else {
                            fail_account("账号已移除", "account_error", 0);
                            return;
                        };
                        let (first_idx, first_target) = &pending_items[0];
                        let first_seq = ((round - 1) as usize * per_round + *first_idx) as i64;
                        mgr.record_item(
                            &task_id,
                            format!("r{round}:t{first_idx}"),
                            first_seq,
                            &first_target.account_label,
                            format!("第{round}轮 · {}", first_target.group_title),
                            "准备中",
                            "连接 Telegram 并核对已加入群组",
                        );
                        mgr.evict_history_account(&acc.id).await;
        let managed = match ManagedClient::connect_account(acc, &settings).await {
                            Ok(c) => c,
                            Err(e) => {
                                fail_account(&e.to_string(), "account_error", 0);
                                return;
                            }
                        };
                        if let Err(e) = managed.ensure_authorized().await {
                            fail_account(&e.to_string(), "account_error", 0);
                            return;
                        }
                        let dmap = match load_dialog_map(&managed.client, &cancel).await {
                            Ok(d) => d,
                            Err(e) => {
                                fail_account(&e.to_string(), "account_error", 0);
                                return;
                            }
                        };
                        let fwd = if cfg_arc.content.kind == "forward" {
                            match resolve_forward_source(
                                &managed.client,
                                &cfg_arc.content.link,
                                &dmap,
                            )
                            .await
                            {
                                Ok(f) => Some(f),
                                Err(e) => {
                                    fail_account(&e.to_string(), "account_error", 0);
                                    return;
                                }
                            }
                        } else {
                            None
                        };
                        let new_sess = Arc::new(AsyncMutex::new(AccountBroadcastSession {
                            managed,
                            dialogs: dmap,
                            forward: fwd,
                            photo_cache: HashMap::new(),
                        }));
                        sessions
                            .lock()
                            .await
                            .insert(aid.clone(), Arc::clone(&new_sess));
                        new_sess
                    }
                };

                let mut sent_in_round = false;
                let mut seen_this_round: HashSet<i64> = HashSet::new();
                let phone_str = acc_map
                    .get(&aid)
                    .map(|a| a.phone.clone())
                    .unwrap_or_else(|| aid.clone());

                for (pos, (t_idx, target)) in pending_items.iter().enumerate() {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let seq = ((round - 1) as usize * per_round + *t_idx) as i64;
                    let key = format!("r{round}:t{t_idx}");
                    let target_display = format!("第{round}轮 · {}", target.group_title);

                    if excluded_targets
                        .lock()
                        .unwrap()
                        .contains(&(aid.clone(), target.group_id))
                    {
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "跳过",
                            "此前发送失败，已从本任务后续轮次移除",
                        );
                        continue;
                    }
                    if !seen_this_round.insert(target.group_id) {
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "跳过",
                            "重复的账号与群组",
                        );
                        continue;
                    }

                    // Quiet-hours active window check before each send
                    if !wait_for_active_window(
                        cfg_arc.active_start.as_deref(),
                        cfg_arc.active_end.as_deref(),
                        &cancel,
                        &mgr,
                        &task_lock,
                    )
                    .await
                    {
                        return;
                    }

                    let target_info = {
                        let sess = session_arc.lock().await;
                        sess.dialogs.get(&target.group_id).cloned()
                    };
                    let Some((info, peer_ref)) = target_info else {
                        excluded_targets
                            .lock()
                            .unwrap()
                            .insert((aid.clone(), target.group_id));
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "失败",
                            "当前账号已加入的群组中未找到该目标",
                        );
                        continue;
                    };

                    if sent_in_round {
                        let wait_secs = pick_interval(cfg_arc.interval, cfg_arc.interval_max);
                        if wait_secs > 0 {
                            if !sleep_with_countdown(wait_secs, &cancel, |rem| {
                                let mut t = task_lock.lock().unwrap();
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
                    }

                    mgr.record_item(
                        &task_id,
                        &key,
                        seq,
                        &target.account_label,
                        &target_display,
                        "发送中",
                        "等待 Telegram 返回结果",
                    );

                    let mut persisted_wait = false;
                    let outcome = {
                        let mut sess = session_arc.lock().await;
                        let client_clone = sess.managed.client.clone();
                        let fwd_clone = sess.forward.clone();
                        send_broadcast_item(
                            &client_clone,
                            &aid,
                            &info,
                            peer_ref,
                            &cfg_arc.content,
                            &preloaded_images,
                            seq as usize,
                            &mut sess.photo_cache,
                            fwd_clone.as_ref(),
                            cfg_arc.auto_leave,
                            &mgr.limiter,
                            &cancel,
                            |wstate, rem| {
                                if rem > 0 {
                                    let mut t = task_lock.lock().unwrap();
                                    t.countdown = format!("{wstate} {rem} 秒");
                                    t.hold_until = Utc::now().timestamp() as f64 + rem as f64;
                                    let msg = format!("{wstate}，还需等待 {rem} 秒，到时自动继续");
                                    if !persisted_wait {
                                        persisted_wait = true;
                                        mgr.record_item(
                                            &task_id,
                                            &key,
                                            seq,
                                            &target.account_label,
                                            &target_display,
                                            wstate,
                                            msg,
                                        );
                                        mgr.save_task_snapshot(&mut t);
                                    } else {
                                        mgr.emit_item_countdown(
                                            &task_id,
                                            &key,
                                            seq,
                                            &target.account_label,
                                            &target_display,
                                            wstate,
                                            msg,
                                        );
                                        mgr.emit_task_countdown(&t);
                                    }
                                }
                            },
                        )
                        .await
                    };

                    {
                        let mut t = task_lock.lock().unwrap();
                        t.hold_until = 0.0;
                    }
                    sent_in_round = true;

                    match outcome {
                        SendOutcome::Sent(note) => {
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "成功",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "成功",
                                &note,
                            );
                        }
                        SendOutcome::Stopped => return,
                        SendOutcome::DefinitiveFailure { note, auto_left } => {
                            excluded_targets
                                .lock()
                                .unwrap()
                                .insert((aid.clone(), target.group_id));
                            if auto_left {
                                let mut sess = session_arc.lock().await;
                                sess.dialogs.remove(&target.group_id);
                                drop(sess);
                                // 自动退群成功后同步从持久化群组缓存移除该群，避免目标选择器继续展示已退出群聊
                                if let Ok(Some((_fetched_at, complete, cache_note, mut groups))) =
                                    mgr.storage.get_joined_groups_cache(&aid)
                                {
                                    let before = groups.len();
                                    groups.retain(|g| g.id != target.group_id);
                                    if groups.len() != before {
                                        let _ = mgr.storage.save_joined_groups(
                                            &aid,
                                            complete,
                                            &cache_note,
                                            &groups,
                                        );
                                    }
                                }
                            }
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "失败",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "失败",
                                &note,
                            );
                        }
                        SendOutcome::UncertainStop(note) => {
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "结果未知",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "结果未知",
                                &note,
                            );
                            // 隔离异常账号时立即释放其长连接与代理桥接，避免多轮/无限群发泄漏套接字
                            sessions.lock().await.remove(&aid);
                            fail_account(&note, "account_error", pos + 1);
                            return;
                        }
                        SendOutcome::FatalStop(note) => {
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "失败",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "失败",
                                &note,
                            );
                            let ev = if note.contains("反垃圾") || note.contains("限流") {
                                "rate_limit"
                            } else {
                                "account_error"
                            };
                            // 隔离限流/掉线账号时立即断开并回收连接资源
                            sessions.lock().await.remove(&aid);
                            fail_account(&note, ev, pos + 1);
                            return;
                        }
                    }

                    let mut t = task_lock.lock().unwrap();
                    mgr.recount_task_from_items(&mut t);
                    let round_label = if cfg_arc.rounds == 0 {
                        format!("第 {round} 轮（无限）")
                    } else {
                        format!("第 {round} / {} 轮", cfg_arc.rounds)
                    };
                    let dead_n = dead_accounts.lock().unwrap().len();
                    let iso_part = if dead_n > 0 {
                        format!(" · 已隔离 {dead_n} 号")
                    } else {
                        String::new()
                    };
                    t.summary = format!(
                        "{round_label} · 已处理 {} / {}{iso_part}",
                        t.processed, t.total
                    );
                    mgr.save_task_snapshot(&mut t);
                }
            }));
        }

        for h in handles {
            let _ = h.await;
        }

        if cancel.is_cancelled() {
            let mut t = task_lock.lock().unwrap().clone();
            mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
            *task = t;
            return;
        }

        // Check if ALL accounts failed/isolated or ALL targets permanently excluded
        let dead_cnt = dead_accounts.lock().unwrap().len();
        if dead_cnt >= total_accounts {
            let reason = dead_accounts
                .lock()
                .unwrap()
                .values()
                .next()
                .cloned()
                .unwrap_or_else(|| "全部账号异常已停止".into());
            let final_st = if reason.contains("反垃圾") || reason.contains("限流") {
                "限流停止"
            } else if reason.contains("登录") || reason.contains("封禁") || reason.contains("停用") {
                "账号异常停止"
            } else {
                "连接异常停止"
            };
            let mut t = task_lock.lock().unwrap().clone();
            mgr.finish_worker(&mut t, final_st, &reason);
            *task = t;
            return;
        }

        let all_targets_excluded = {
            let excluded = excluded_targets.lock().unwrap();
            cfg.targets
                .iter()
                .all(|t| excluded.contains(&(t.account_id.clone(), t.group_id)))
        };
        if all_targets_excluded {
            let mut t = task_lock.lock().unwrap().clone();
            mgr.finish_worker(&mut t, "完成（有失败）", "所有目标均已发送失败并移除，任务结束");
            *task = t;
            return;
        }

        let has_next_round = cfg.rounds == 0 || round < cfg.rounds;
        if !has_next_round {
            break;
        }

        if cfg.round_interval > 0 {
            if !sleep_with_countdown(cfg.round_interval, cancel, |rem| {
                let mut t = task_lock.lock().unwrap();
                t.countdown = if rem > 0 {
                    format!("下一轮 {rem} 秒")
                } else {
                    String::new()
                };
                mgr.emit_task_countdown(&t);
            })
            .await
            {
                let mut t = task_lock.lock().unwrap().clone();
                mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
                *task = t;
                return;
            }
        }
        round += 1;
    }

    let mut t = task_lock.lock().unwrap().clone();
    mgr.recount_task_from_items(&mut t);
    let dead_cnt = dead_accounts.lock().unwrap().len();
    let status = if t.failed > 0 || dead_cnt > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    let summary = if dead_cnt > 0 {
        format!(
            "发送完成（隔离异常账号 {dead_cnt} 个）：成功 {}，失败 {}",
            t.succeeded, t.failed
        )
    } else if t.failed > 0 {
        format!(
            "发送完成（部分失败）：成功 {}，失败 {}",
            t.succeeded, t.failed
        )
    } else {
        format!("全部发送完成：成功 {} 条", t.succeeded)
    };
    mgr.finish_worker(&mut t, status, &summary);
    *task = t;
}
