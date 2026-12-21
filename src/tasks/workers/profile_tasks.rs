//! 批量修改账号资料（姓名、简介、头像、用户名）后台任务执行器。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use rand::Rng;
use tokio_util::sync::CancellationToken;

use crate::models::TaskRecord;
use crate::storage::now_str;
use crate::tasks::TaskManager;
use crate::telegram::account_ops::{apply_profile_plan, process_avatar_square_jpeg};
use crate::telegram::limiter::sleep_with_countdown;
use crate::telegram::parser::render_spintax;

use super::{ProfileEditTaskConfig, load_account_map};

// ---------- 4. Bulk Profile Edit (with Random / Pool Variety) ----------

/// 根据取消信号与字段失败标记判定单账号资料修改汇总状态（中途手动停止严禁记为「成功」，确保断点恢复可续跑）。
pub(crate) fn profile_edit_summary_state(cancelled: bool, any_failed: bool) -> &'static str {
    if cancelled {
        "未完成"
    } else if any_failed {
        "失败"
    } else {
        "成功"
    }
}

/// 从多素材候选池中按轮询或随机策略抽取一条素材。
fn pick_pool_item<'a>(pool: &'a [String], idx: usize, randomize: bool) -> Option<&'a str> {
    if pool.is_empty() {
        return None;
    }
    let pos = if randomize {
        rand::rng().random_range(0..pool.len())
    } else {
        idx % pool.len()
    };
    Some(pool[pos].as_str())
}

/// 执行批量资料修改任务：支持姓名/简介/头像多池随机分配、Spintax 渲染与用户名更新。
pub(crate) async fn run_profile_edit(
    mgr: &TaskManager,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: ProfileEditTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    if cfg.account_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "批量资料修改账号列表为空");
        return;
    }
    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = load_account_map(mgr);

    // Pre-process single avatar OR multi-avatar pool into square JPEGs
    let mut raw_avatar_paths: Vec<String> = cfg
        .plan
        .avatar_paths
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_avatar_paths.is_empty() {
        if let Some(ref p) = cfg.plan.avatar_path {
            if !p.trim().is_empty() {
                raw_avatar_paths.push(p.trim().to_string());
            }
        }
    }

    const MAX_AVATAR_POOL_DECODED_BYTES: usize = 64 * 1024 * 1024;
    let mut avatar_jpegs: Vec<Arc<[u8]>> = Vec::with_capacity(raw_avatar_paths.len());
    let mut decoded_cache: HashMap<PathBuf, Arc<[u8]>> = HashMap::new();
    let mut total_decoded_bytes: usize = 0;
    for p in &raw_avatar_paths {
        if cancel.is_cancelled() {
            mgr.finish_worker(task, "已停止", "批量修改已在头像预处理阶段停止，未修改资料");
            return;
        }
        let safe_path = match crate::config::resolve_safe_upload_path(&mgr.uploads_dir, p) {
            Ok(sp) => sp,
            Err(e) => {
                mgr.finish_worker(task, "异常结束", &e.to_string());
                return;
            }
        };
        if let Some(cached) = decoded_cache.get(&safe_path) {
            avatar_jpegs.push(Arc::clone(cached));
            continue;
        }
        let meta_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                mgr.finish_worker(task, "已停止", "批量修改已在头像预处理阶段停止，未修改资料");
                return;
            }
            r = tokio::fs::metadata(&safe_path) => r,
        };
        match meta_res {
            Ok(meta) if meta.len() == 0 || meta.len() > 25 * 1024 * 1024 => {
                mgr.finish_worker(task, "异常结束", "头像文件为空或超过 25 MB 上限");
                return;
            }
            Err(e) => {
                mgr.finish_worker(task, "异常结束", &format!("无法读取头像文件信息: {e}"));
                return;
            }
            Ok(_) => {}
        }
        let read_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                mgr.finish_worker(task, "已停止", "批量修改已在头像预处理阶段停止，未修改资料");
                return;
            }
            r = tokio::fs::read(&safe_path) => r,
        };
        match read_res {
            Ok(raw) => {
                // 将头像居中裁剪与 JPEG 编码卸载至阻塞线程池，并响应手动取消信号
                let jpeg_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        mgr.finish_worker(task, "已停止", "批量修改已在头像预处理阶段停止，未修改资料");
                        return;
                    }
                    r = tokio::task::spawn_blocking(move || process_avatar_square_jpeg(&raw)) => r,
                };
                match jpeg_res {
                    Ok(Ok(jpeg)) => {
                        total_decoded_bytes = total_decoded_bytes.saturating_add(jpeg.len());
                        if total_decoded_bytes > MAX_AVATAR_POOL_DECODED_BYTES {
                            mgr.finish_worker(
                                task,
                                "异常结束",
                                "头像素材池预处理后总内存超过 64 MB 安全上限，请减少头像数量后分批修改",
                            );
                            return;
                        }
                        let arc_jpeg: Arc<[u8]> = Arc::from(jpeg);
                        decoded_cache.insert(safe_path, Arc::clone(&arc_jpeg));
                        avatar_jpegs.push(arc_jpeg);
                    }
                    Ok(Err(e)) => {
                        mgr.finish_worker(task, "异常结束", &format!("头像处理失败: {e}"));
                        return;
                    }
                    Err(e) => {
                        mgr.finish_worker(task, "异常结束", &format!("头像处理线程异常: {e}"));
                        return;
                    }
                }
            }
            Err(e) => {
                mgr.finish_worker(task, "异常结束", &format!("无法读取上传的头像文件: {e}"));
                return;
            }
        }
    }

    let name_pool: Vec<String> = cfg
        .plan
        .first_names
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let about_pool: Vec<String> = cfg
        .plan
        .abouts
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    task.total = cfg.account_ids.len();
    let mut seq_counter = mgr
        .storage
        .list_task_items(&task.id)
        .ok()
        .and_then(|v| v.iter().map(|i| i.seq).max())
        .unwrap_or(skip_keys.len() as i64);

    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        if cancel.is_cancelled() {
            mgr.finish_worker(task, "已停止", "批量修改已停止，已完成的修改仍然生效");
            return;
        }
        let key = format!("acc:{aid}");
        if skip_keys.contains(&key) {
            continue;
        }
        let Some(acc) = acc_map.get(aid).cloned() else {
            mgr.record_item(&task.id, &key, idx as i64, aid, "资料修改", "失败", "账号已移除");
            mgr.recount_task_from_items(task);
            task.summary = format!("已处理 {} / {} 个账号", task.processed, task.total);
            mgr.save_task_snapshot(task);
            continue;
        };
        let label = acc.display_label();
        let phone = acc.phone.clone();
        let mut field_notes = Vec::new();

        // Build per-account customized plan (supporting pool distribution + Spintax)
        let mut per_plan = cfg.plan.clone();
        if let Some(chosen) = pick_pool_item(&name_pool, idx, cfg.plan.randomize_order) {
            let rendered = render_spintax(chosen);
            if let Some((f, l)) = rendered.split_once('|') {
                let fn_clean = f.trim();
                if !fn_clean.is_empty() {
                    per_plan.first_name = Some(fn_clean.to_string());
                    per_plan.last_name = l.trim().to_string();
                }
            } else {
                let fn_clean = rendered.trim();
                if !fn_clean.is_empty() {
                    per_plan.first_name = Some(fn_clean.to_string());
                    per_plan.last_name = cfg.plan.last_name.clone();
                }
            }
        } else if let Some(ref f) = cfg.plan.first_name {
            let fn_clean = render_spintax(f);
            if !fn_clean.trim().is_empty() {
                per_plan.first_name = Some(fn_clean);
                per_plan.last_name = render_spintax(&cfg.plan.last_name);
            }
        }

        if let Some(chosen) = pick_pool_item(&about_pool, idx, cfg.plan.randomize_order) {
            per_plan.about = Some(render_spintax(chosen));
        } else if let Some(ref ab) = cfg.plan.about {
            per_plan.about = Some(render_spintax(ab));
        }

        let avatar_slice: Option<&[u8]> = if avatar_jpegs.is_empty() {
            None
        } else {
            let pos = if cfg.plan.randomize_order {
                rand::rng().random_range(0..avatar_jpegs.len())
            } else {
                idx % avatar_jpegs.len()
            };
            Some(avatar_jpegs[pos].as_ref())
        };

        let (updated, any_failed) = apply_profile_plan(
            &acc,
            &per_plan,
            avatar_slice,
            &settings,
            &mgr.history_pool,
            &mgr.limiter,
            cancel,
            |field, state, note| {
                seq_counter += 1;
                let fkey = format!("field:{aid}:{field}");
                mgr.record_item(&task.id, &fkey, seq_counter, &label, field, state, note);
                if state == "失败" {
                    mgr.record_account_runtime_issue_from_note(&acc.id, note);
                }
                if state != "执行中" {
                    mgr.append_log(&phone, &format!("修改{field}"), state, note);
                    field_notes.push(format!("{field}:{state}"));
                }
            },
        )
        .await;

        if let Some(u) = updated {
            // 回写前重新拉取最新账号记录；若期间账号已被删除则绝不复活写回
            if let Ok(Some(mut fresh)) = mgr.storage.get_account(&acc.id) {
                fresh.name = u.name;
                fresh.username = u.username;
                fresh.about = u.about;
                if !matches!(fresh.status.as_str(), "登录失效" | "疑似冻结") {
                    fresh.status = u.status;
                }
                fresh.updated_at = now_str();
                let _ = mgr.storage.upsert_account(&fresh);
                mgr.emit_account(&fresh);
            }
        }

        let cancelled = cancel.is_cancelled();
        let summary_state = profile_edit_summary_state(cancelled, any_failed);
        let summary_note = if cancelled {
            if field_notes.is_empty() {
                "已手动停止，未修改资料".to_string()
            } else {
                format!("已手动停止（{}）", field_notes.join("，"))
            }
        } else {
            field_notes.join("，")
        };
        mgr.record_item(
            &task.id,
            &key,
            idx as i64,
            &label,
            "资料汇总",
            summary_state,
            &summary_note,
        );
        mgr.recount_task_from_items(task);
        task.summary = format!("已处理 {} / {} 个账号", task.processed, task.total);
        if cancelled {
            mgr.finish_worker(task, "已停止", "批量修改已停止，已完成的修改仍然生效");
            return;
        }
        mgr.save_task_snapshot(task);

        if idx + 1 < cfg.account_ids.len() && cfg.interval > 0 {
            if !sleep_with_countdown(cfg.interval, cancel, |rem| {
                task.countdown = if rem > 0 { format!("{rem} 秒") } else { String::new() };
                mgr.emit_task_countdown(task);
            })
            .await
            {
                mgr.finish_worker(task, "已停止", "批量修改已停止，已完成的修改仍然生效");
                return;
            }
        }
    }

    mgr.recount_task_from_items(task);
    let status = if task.failed > 0 { "完成（有失败）" } else { "已完成" };
    mgr.finish_worker(task, status, "批量资料修改结束，请在明细中查看每项结果");
}
