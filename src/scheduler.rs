//! 后台常驻调度器与活跃发送时段窗口计算模块。
//!
//! 每 20 秒执行一次轻量化巡检，统一承担以下 4 类职责：
//! 1. 到期触发一次性或每日循环定时任务（群发、登录检测、双向检测）；
//! 2. 每小时自动清理超额历史日志（默认保留最新 50,000 条）与过期/超容媒体缓存；
//! 3. 主动回收闲置超过 180 秒的聊天连接池会话，降低 `AUTH_KEY_DUPLICATED` 风险；
//! 4. 清理过期的交互式手机号登录临时会话，防止内存与连接泄漏。

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDateTime, NaiveTime, Timelike};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::config::AppConfig;
use crate::models::{ScheduledJob, TaskKind};
use crate::storage::{Storage, clean_cache_dirs_with_protected, now_str};
use crate::tasks::TaskManager;
use crate::tasks::workers::{AccountIdsTaskConfig, BroadcastTaskConfig, WarmupTaskConfig};
use crate::telegram::account_ops::PhoneLoginManager;
use crate::telegram::history_ops::HistoryClientPool;

/// 判断当前本地时间是否落在 `[active_start, active_end]` 活跃窗口内。
/// 支持跨午夜区间（例如 `22:00` → `06:00`）；任一边界为空时默认全天允许。
pub fn is_within_active_window(
    active_start: Option<&str>,
    active_end: Option<&str>,
    now_time: NaiveTime,
) -> bool {
    let Some(s_str) = active_start.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some(e_str) = active_end.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let (Ok(start), Ok(end)) = (
        NaiveTime::parse_from_str(s_str, "%H:%M"),
        NaiveTime::parse_from_str(e_str, "%H:%M"),
    ) else {
        return true;
    };

    if start == end {
        return true;
    }
    if start < end {
        now_time >= start && now_time <= end
    } else {
        // Overnight window: e.g. 22:00 .. 06:00
        now_time >= start || now_time <= end
    }
}

/// 计算当前时间距离下一次活跃窗口起始点 `active_start` 还剩多少秒（至少返回 5 秒）。
pub fn seconds_until_window_start(active_start: &str, now_time: NaiveTime) -> u64 {
    let Ok(start) = NaiveTime::parse_from_str(active_start.trim(), "%H:%M") else {
        return 60;
    };
    let now_s = now_time.num_seconds_from_midnight() as i64;
    let start_s = start.num_seconds_from_midnight() as i64;
    let diff = if start_s > now_s {
        start_s - now_s
    } else {
        86400 - now_s + start_s
    };
    (diff as u64).max(5)
}

/// 启动后台常驻调度器协程，每 20 秒巡检一次：
/// 1. 触发到期的一次性或每日循环计划任务（群发 / 登录检测 / 双向检测）；
/// 2. 主动回收闲置超过 180 秒的聊天连接池会话与过期手机号登录态；
/// 3. 每小时自动清理超限媒体缓存与历史日志。
pub fn spawn_scheduler(
    cfg: AppConfig,
    storage: Arc<Storage>,
    tasks: Arc<TaskManager>,
    history_pool: Arc<HistoryClientPool>,
    phone_logins: Arc<PhoneLoginManager>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        // 用 Option<Instant> 替代 `Instant::now() - 3600s`，防止刚开机不满 1 小时的主机/容器发生单调时钟下溢 Panic
        let mut last_cache_clean: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!("background scheduler stopped");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(20)) => {}
            }
            if cancel.is_cancelled() {
                break;
            }

            // 1. Actively reap idle history clients & abandoned phone login sessions
            let evicted = history_pool.evict_idle(Duration::from_secs(180)).await;
            if evicted > 0 {
                info!("reaped {evicted} idle history Telegram connection(s)");
            }
            phone_logins.cleanup_expired().await;

            // 2. Check due scheduled jobs
            if let Ok(jobs) = storage.list_scheduled_jobs() {
                let now_dt = Local::now().naive_local();
                let today_str = now_dt.format("%Y-%m-%d").to_string();
                let now_hm = now_dt.format("%H:%M").to_string();
                for job in jobs {
                    if !job.enabled {
                        continue;
                    }
                    if is_job_due(&job, now_dt, &today_str, &now_hm) {
                        let _ = execute_scheduled_job(&job, &storage, &tasks, false);
                    }
                }
            }

            // 3. 每小时在阻塞线程池中执行在用素材保护清理与历史日志裁剪，避免阻塞 Tokio 异步调度
            if last_cache_clean
                .map(|t| t.elapsed() >= Duration::from_secs(3600))
                .unwrap_or(true)
            {
                last_cache_clean = Some(Instant::now());
                let st_bg = Arc::clone(&storage);
                let media_dir = cfg.media_cache_dir();
                let uploads_dir = cfg.uploads_dir();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(settings) = st_bg.get_settings() {
                        let protected = st_bg.collect_referenced_upload_paths();
                        let (removed, freed) = clean_cache_dirs_with_protected(
                            &media_dir,
                            &uploads_dir,
                            settings.media_cache_max_mb,
                            settings.media_cache_max_days,
                            false,
                            Some(30),
                            Some(&protected),
                        );
                        if removed > 0 {
                            info!(
                                "定时缓存维护清理了 {} 个过期文件（释放 {} 字节，已保护 {} 个在用素材）",
                                removed,
                                freed,
                                protected.len()
                            );
                        }
                    }
                    if let Ok(pruned) = st_bg.prune_old_logs(50_000) {
                        if pruned > 0 {
                            info!("定时日志保留策略裁剪了 {} 条最早的历史日志", pruned);
                        }
                    }
                })
                .await;
            }
        }
    });
}

pub fn is_job_due(
    job: &ScheduledJob,
    now_dt: NaiveDateTime,
    today_str: &str,
    now_hm: &str,
) -> bool {
    match job.schedule_kind.as_str() {
        "once" => {
            if !job.last_run_at.is_empty() {
                return false;
            }
            let raw = job.run_at.trim().replace('T', " ");
            let parsed = NaiveDateTime::parse_from_str(&raw, "%Y-%m-%d %H:%M")
                .or_else(|_| NaiveDateTime::parse_from_str(&raw, "%Y-%m-%d %H:%M:%S"));
            match parsed {
                Ok(target) => now_dt >= target,
                Err(_) => false,
            }
        }
        "daily" => {
            let target_hm = job.daily_time.trim();
            if target_hm.len() != 5 {
                return false;
            }
            if job.last_run_at.starts_with(today_str) {
                return false;
            }
            now_hm >= target_hm
        }
        _ => false,
    }
}

/// 在任务配置 JSON 中注入来源计划标记 `_scheduled_job_id`，便于防重入并发检查。
fn tag_scheduled_payload(mut val: serde_json::Value, job_id: &str) -> serde_json::Value {
    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "_scheduled_job_id".to_string(),
            serde_json::Value::String(job_id.to_string()),
        );
    }
    val
}

/// 检查指定计划任务是否已有正在运行中的实例，防止手动连点或长耗时任务跨周期重叠撞号。
pub(crate) fn is_scheduled_job_running(
    job_id: &str,
    storage: &Arc<Storage>,
    tasks: &Arc<TaskManager>,
) -> bool {
    for rid in tasks.running_ids() {
        if let Ok(Some(t)) = storage.get_task(&rid) {
            if t.config
                .get("_scheduled_job_id")
                .and_then(|v| v.as_str())
                == Some(job_id)
            {
                return true;
            }
        }
    }
    false
}

/// 派发执行一条定时计划任务（含跨请求防并发重入互斥锁、任务启动及执行状态回写）。
///
/// 当 `manual == true`（手动试跑）时，保留原有的 `last_run_at` 不变，仅更新 `last_status`，
/// 避免试跑覆盖当日触发记录而意外取消原定的一次性或每日定时执行。
pub(crate) fn execute_scheduled_job(
    job: &ScheduledJob,
    storage: &Arc<Storage>,
    tasks: &Arc<TaskManager>,
    manual: bool,
) -> Result<String, String> {
    // 串行化定时计划派发临界区，彻底消除手动点击与 20 秒后台巡检同时触发同一计划的 TOCTOU 窗口
    static DISPATCH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _dispatch_guard = DISPATCH_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    if is_scheduled_job_running(&job.id, storage, tasks) {
        return Err("该定时计划的上一次任务仍在运行中，已跳过重叠触发".to_string());
    }
    let now = now_str();
    let disable_after = !manual && job.schedule_kind == "once";
    let res = match job.job_type.as_str() {
        "broadcast" => {
            match serde_json::from_value::<BroadcastTaskConfig>(job.payload.clone()) {
                Ok(cfg) => {
                    let total = if cfg.rounds == 0 {
                        cfg.targets.len()
                    } else {
                        cfg.targets.len().saturating_mul(cfg.rounds as usize)
                    };
                    let name = format!("[定时] {}", job.name);
                    let tagged = tag_scheduled_payload(job.payload.clone(), &job.id);
                    tasks
                        .start_task(name, TaskKind::Broadcast, tagged, total)
                        .map(|t| format!("已启动群发任务 ({})", &t.id[..8]))
                }
                Err(e) => Err(crate::error::AppError::bad_request(format!(
                    "群发计划配置无效: {e}"
                ))),
            }
        }
        "login_check" | "restriction_check" => {
            let mut ids: Vec<String> = job
                .payload
                .get("account_ids")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            if ids.is_empty() {
                // Empty account_ids means "all current accounts"
                ids = storage
                    .list_accounts()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|a| a.id)
                    .collect();
            }
            if ids.is_empty() {
                Err(crate::error::AppError::bad_request("当前无可检测账号"))
            } else {
                let interval = job
                    .payload
                    .get("interval")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(3);
                let total = ids.len();
                let cfg = AccountIdsTaskConfig {
                    account_ids: ids,
                    interval,
                };
                let kind = if job.job_type == "login_check" {
                    TaskKind::LoginCheck
                } else {
                    TaskKind::RestrictionCheck
                };
                let name = format!("[定时] {}", job.name);
                let tagged =
                    tag_scheduled_payload(serde_json::to_value(cfg).unwrap_or_default(), &job.id);
                tasks
                    .start_task(name, kind, tagged, total)
                    .map(|t| format!("已启动体检任务 ({})", &t.id[..8]))
            }
        }
        "warmup" => match serde_json::from_value::<WarmupTaskConfig>(job.payload.clone()) {
            Ok(mut cfg) => {
                if cfg.account_ids.is_empty() {
                    cfg.account_ids = storage
                        .list_accounts()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|a| a.id)
                        .collect();
                }
                if cfg.account_ids.is_empty() {
                    Err(crate::error::AppError::bad_request("当前无可养号账号"))
                } else {
                    let total = cfg.account_ids.len();
                    let name = format!("[定时] {}", job.name);
                    let tagged = tag_scheduled_payload(
                        serde_json::to_value(cfg).unwrap_or_default(),
                        &job.id,
                    );
                    tasks
                        .start_task(name, TaskKind::Warmup, tagged, total)
                        .map(|t| format!("已启动养号任务 ({})", &t.id[..8]))
                }
            }
            Err(e) => Err(crate::error::AppError::bad_request(format!(
                "养号计划配置无效: {e}"
            ))),
        },
        other => Err(crate::error::AppError::bad_request(format!(
            "不支持的定时任务类型: {other}"
        ))),
    };

    match res {
        Ok(msg) => {
            info!("scheduled job '{}' triggered: {}", job.name, msg);
            if manual {
                // 手动试跑保留原 last_run_at，不干扰原定一次性/每日周期触发
                let status_note = format!("手动试跑 ({now}): {msg}");
                let _ = storage.mark_scheduled_job_ran(&job.id, &job.last_run_at, &status_note, false);
            } else {
                let _ = storage.mark_scheduled_job_ran(&job.id, &now, &msg, disable_after);
            }
            Ok(msg)
        }
        Err(e) => {
            let err_msg = format!("触发失败: {e}");
            warn!("scheduled job '{}' failed: {}", job.name, err_msg);
            if manual {
                let status_note = format!("手动试跑 ({now}): {err_msg}");
                let _ = storage.mark_scheduled_job_ran(&job.id, &job.last_run_at, &status_note, false);
            } else {
                let _ = storage.mark_scheduled_job_ran(&job.id, &now, &err_msg, disable_after);
            }
            Err(err_msg)
        }
    }
}
