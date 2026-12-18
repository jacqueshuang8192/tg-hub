//! 群组运营类后台任务执行器（批量加群、批量退群、一键静音归档）。

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use tokio_util::sync::CancellationToken;

use crate::models::{BroadcastTarget, GroupTarget, TaskRecord};
use crate::tasks::TaskManager;
use crate::telegram::client::ManagedClient;
use crate::telegram::group_ops::{
    join_one_target, leave_one_group, load_dialog_map, mute_and_archive_account,
};
use crate::telegram::limiter::{pick_interval, sleep_with_countdown};

use super::{JoinGroupsTaskConfig, LeaveGroupsTaskConfig, MuteArchiveTaskConfig, load_account_map};

// ---------- 5. Bulk Join Groups ----------

/// 执行批量加群任务：支持公开用户名、私有邀请链接与共享文件夹，内置随机间隔与 FloodWait 退避。
pub(super) async fn run_join_groups(
    mgr: &TaskManager,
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
    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = load_account_map(mgr);
    task.total = cfg.account_ids.len() * cfg.targets.len();

    let mut seq = 0i64;
    for (a_idx, aid) in cfg.account_ids.iter().enumerate() {
        if cancel.is_cancelled() {
            mgr.finish_worker(task, "已停止", "加群已停止，已加入的群和已提交的申请保留");
            return;
        }
        let Some(acc) = acc_map.get(aid) else {
            for target in &cfg.targets {
                let key = format!("join:{aid}:{}", target.link);
                seq += 1;
                if !skip_keys.contains(&key) {
                    mgr.record_item(&task.id, &key, seq, aid, &target.label, "失败", "账号已移除");
                }
            }
            continue;
        };

        let label = acc.display_label();
        // Check if this account has any remaining targets
        let pending_targets: Vec<&GroupTarget> = cfg
            .targets
            .iter()
            .filter(|t| !skip_keys.contains(&format!("join:{aid}:{}", t.link)))
            .collect();
        if pending_targets.is_empty() {
            continue;
        }

        mgr.evict_history_account(&acc.id).await;
        let managed = match ManagedClient::connect_account(acc, &settings).await {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
                for t in &pending_targets {
                    seq += 1;
                    let key = format!("join:{aid}:{}", t.link);
                    mgr.record_item(&task.id, &key, seq, &label, &t.label, "失败", &msg);
                    mgr.append_log(&acc.phone, &format!("加群 · {}", t.label), "失败", &msg);
                }
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                continue;
            }
        };

        if let Err(e) = managed.ensure_authorized().await {
            let msg = e.to_string();
            for t in &pending_targets {
                seq += 1;
                let key = format!("join:{aid}:{}", t.link);
                mgr.record_item(&task.id, &key, seq, &label, &t.label, "失败", &msg);
                mgr.append_log(&acc.phone, &format!("加群 · {}", t.label), "失败", &msg);
            }
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        }

        for (t_idx, target) in pending_targets.iter().enumerate() {
            if cancel.is_cancelled() {
                mgr.finish_worker(task, "已停止", "加群已停止，已加入的群和已提交的申请保留");
                return;
            }
            seq += 1;
            let key = format!("join:{aid}:{}", target.link);
            mgr.record_item(&task.id, &key, seq, &label, &target.label, "加入中", "正在核对并加入目标");

            let mut persisted_wait = false;
            let (state, note) = join_one_target(
                &managed.client,
                &acc.id,
                target,
                &mgr.limiter,
                cancel,
                |wait_state, rem| {
                    if rem > 0 {
                        task.countdown = format!("{wait_state} {rem} 秒");
                        task.hold_until = Utc::now().timestamp() as f64 + rem as f64;
                        let msg = format!("{wait_state}，剩余 {rem} 秒，到时自动继续");
                        if !persisted_wait {
                            persisted_wait = true;
                            mgr.record_item(&task.id, &key, seq, &label, &target.label, wait_state, msg);
                            mgr.save_task_snapshot(task);
                        } else {
                            mgr.emit_item_countdown(&task.id, &key, seq, &label, &target.label, wait_state, msg);
                            mgr.emit_task_countdown(task);
                        }
                    }
                },
            )
            .await;

            if state == "已停止" {
                mgr.finish_worker(task, "已停止", "加群已停止，已加入的群和已提交的申请保留");
                return;
            }

            task.hold_until = 0.0;
            mgr.record_item(&task.id, &key, seq, &label, &target.label, &state, &note);
            mgr.append_log(&acc.phone, &format!("加群 · {}", target.label), &state, &note);
            mgr.recount_task_from_items(task);
            task.summary = format!("已处理 {} / {}", task.processed, task.total);
            mgr.save_task_snapshot(task);

            if t_idx + 1 < pending_targets.len() {
                let wait_secs = pick_interval(cfg.group_interval, cfg.group_interval_max);
                if wait_secs > 0 {
                    if !sleep_with_countdown(wait_secs, cancel, |rem| {
                        task.countdown = if rem > 0 {
                            format!("下次加群 {rem} 秒")
                        } else {
                            String::new()
                        };
                        mgr.emit_task_countdown(task);
                    })
                    .await
                    {
                        mgr.finish_worker(task, "已停止", "加群已停止，已加入的群和已提交的申请保留");
                        return;
                    }
                }
            }
        }

        if a_idx + 1 < cfg.account_ids.len() && cfg.account_interval > 0 {
            if !sleep_with_countdown(cfg.account_interval, cancel, |rem| {
                task.countdown = if rem > 0 {
                    format!("切换账号 {rem} 秒")
                } else {
                    String::new()
                };
                mgr.emit_task_countdown(task);
            })
            .await
            {
                mgr.finish_worker(task, "已停止", "加群已停止，已加入的群和已提交的申请保留");
                return;
            }
        }
    }

    mgr.recount_task_from_items(task);
    let status = if task.failed > 0 { "完成（有失败）" } else { "已完成" };
    mgr.finish_worker(
        task,
        status,
        &format!(
            "加群完成：成功 {}，跳过/待审核 {}，失败 {}",
            task.succeeded, task.skipped, task.failed
        ),
    );
}

// ---------- 6. Bulk Leave Groups ----------

/// 执行批量退群任务：自动跳过群主身份的群组，退出后刷新本地已加群缓存。
pub(super) async fn run_leave_groups(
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
    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = load_account_map(mgr);
    task.total = cfg.targets.len();

    // Group targets by account_id to reuse each client connection
    let mut by_account: Vec<(String, Vec<(usize, &BroadcastTarget)>)> = Vec::new();
    let mut order_idx: HashMap<String, usize> = HashMap::new();
    for (idx, t) in cfg.targets.iter().enumerate() {
        let key = format!("leave:{idx}");
        if skip_keys.contains(&key) {
            continue;
        }
        if let Some(&pos) = order_idx.get(&t.account_id) {
            by_account[pos].1.push((idx, t));
        } else {
            order_idx.insert(t.account_id.clone(), by_account.len());
            by_account.push((t.account_id.clone(), vec![(idx, t)]));
        }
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

        mgr.evict_history_account(&acc.id).await;
        let managed = match ManagedClient::connect_account(acc, &settings).await {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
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
        if let Err(e) = managed.ensure_authorized().await {
            let msg = e.to_string();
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

        let dialogs = match load_dialog_map(&managed.client, cancel).await {
            Ok(d) => d,
            Err(e) => {
                let msg = e.to_string();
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

        for (idx, t) in items {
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
            let (state, note) = leave_one_group(&managed.client, info, *pref).await;
            done_any = true;
            if state == "成功" {
                left_group_ids.insert(t.group_id);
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
        }

        if !left_group_ids.is_empty() {
            prune_left_groups_cache(mgr, &aid, &left_group_ids);
        }
    }

    mgr.recount_task_from_items(task);
    let status = if task.failed > 0 { "完成（有失败）" } else { "已完成" };
    mgr.finish_worker(
        task,
        status,
        &format!("退群任务结束：成功 {} / {}", task.succeeded, task.total),
    );
}

/// 从本地 `joined_groups_cache` 中移除已成功退出的群组 ID，避免群发/退群选择器继续显示已退出的群。
fn prune_left_groups_cache(mgr: &TaskManager, account_id: &str, left_ids: &HashSet<i64>) {
    if let Ok(Some((_fetched_at, complete, note, mut groups))) =
        mgr.storage.get_joined_groups_cache(account_id)
    {
        let before = groups.len();
        groups.retain(|g| !left_ids.contains(&g.id));
        if groups.len() != before {
            let _ = mgr
                .storage
                .save_joined_groups(account_id, complete, &note, &groups);
        }
    }
}

// ---------- 7. Mute & Archive ----------

/// 执行一键静音并归档任务：对账号下非白名单对话批量开启免打扰并移入归档文件夹。
pub(super) async fn run_mute_archive(mgr: &TaskManager, task: &mut TaskRecord, cancel: &CancellationToken) {
    let cfg: MuteArchiveTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    let settings = mgr.storage.get_settings().unwrap_or_default();
    let Some(acc) = mgr.storage.get_account(&cfg.account_id).ok().flatten() else {
        mgr.finish_worker(task, "异常结束", "账号不存在");
        return;
    };
    let label = acc.display_label();
    let mut seq = 0i64;

    mgr.evict_history_account(&acc.id).await;
    let res = mute_and_archive_account(
        &acc,
        &cfg.exclusions,
        &settings,
        &mgr.limiter,
        cancel,
        |gid, title, state, note| {
            seq += 1;
            mgr.record_item(&task.id, format!("ma:{gid}"), seq, &label, title, state, note);
            mgr.append_log(&acc.phone, "静音归档", state, &format!("{title}：{note}"));
            task.total = seq as usize;
            mgr.recount_task_from_items(task);
            task.summary = format!("已处理 {} 个群组/频道", seq);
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
            mgr.finish_worker(task, "异常结束", &e.to_string());
        }
    }
}
