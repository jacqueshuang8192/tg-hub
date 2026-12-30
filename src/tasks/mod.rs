//! 异步后台任务调度中心 [`TaskManager`]。
//!
//! - 负责任务创建、暂停/停止（`CancellationToken`）、断点恢复（`skip_keys` 跳过已完成项）、
//!   一键克隆与仅重跑明确失败项（自动保护 `结果未知` 项避免重复发送）；
//! - 区分「持久化状态更新」与「纯内存实时倒计时推送（SSE）」，彻底消除每秒写库的磁盘 IO 抖动；
//! - 内置跨任务共享的 [`BroadcastLimiter`] 与优雅停机等待屏障。

pub mod workers;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

use crate::error::{
    AppError, AppResult, is_account_frozen_error, is_auth_invalid_error, is_peer_flood_error,
};
use crate::models::{
    AccountRecord, AppSettings, LogEntry, SseEvent, TaskItemRecord, TaskKind, TaskRecord,
};
use crate::notify::emit_alert_async;
use crate::storage::{Storage, now_str};
use crate::telegram::account_ops::classify_auth_check_error;
use crate::telegram::history_ops::{AccountSessionLease, HistoryClientPool};
use crate::telegram::limiter::BroadcastLimiter;

/// 任务执行期间观测到的账号级风控/失效事件，用于自动回写账号健康台账。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountRuntimeIssue {
    AuthInvalid,
    PeerFlood,
    Frozen,
}

/// 从 Telegram 原始调用错误识别是否属于账号级风控/失效事件。
#[allow(dead_code)]
pub fn classify_runtime_issue_from_err(
    err: &grammers_mtsender::InvocationError,
) -> Option<AccountRuntimeIssue> {
    if is_auth_invalid_error(err) {
        Some(AccountRuntimeIssue::AuthInvalid)
    } else if is_account_frozen_error(err) {
        Some(AccountRuntimeIssue::Frozen)
    } else if is_peer_flood_error(err) {
        Some(AccountRuntimeIssue::PeerFlood)
    } else {
        None
    }
}

/// 从已翻译的中文/英文错误摘要中识别账号级风控/失效事件（供已封装错误文本的 worker 统一回写）。
pub fn classify_runtime_issue_from_note(note: &str) -> Option<AccountRuntimeIssue> {
    let lower = note.to_lowercase();
    if note.contains("对方账号已注销") || lower.contains("input_user_deactivated") {
        return None;
    }
    if note.contains("冻结限制")
        || note.contains("已冻结")
        || note.contains("疑似冻结")
        || lower.contains("frozen_")
        || lower.contains("account_frozen")
    {
        return Some(AccountRuntimeIssue::Frozen);
    }
    if note.contains("反垃圾限制") || lower.contains("peer_flood") {
        return Some(AccountRuntimeIssue::PeerFlood);
    }
    if classify_auth_check_error(note) == "登录失效"
        || note.contains("登录已被撤销")
        || note.contains("密钥被多处同时使用")
    {
        return Some(AccountRuntimeIssue::AuthInvalid);
    }
    None
}

/// 判断任务当前状态是否允许执行「继续 / 恢复」（已完成与运行中任务不允许盲目恢复，避免重跑空壳或破坏终态记录）。
pub(crate) fn can_resume_task_status(status: &str) -> bool {
    !matches!(status, "已完成" | "执行中" | "正在停止")
}

/// 判断一条任务明细状态在断点恢复（`resume_task`）时是否应自动跳过（涵盖全部终态与结果未知保护态，避免对已体检的双向账号重复请求 `@SpamBot`）。
pub(crate) fn is_resume_skipped_item_state(state: &str) -> bool {
    matches!(
        state,
        "成功"
            | "跳过"
            | "结果未知"
            | "待审核"
            | "已静音并归档"
            | "可用"
            | "正常"
            | "双向受限"
            | "永久受限"
            | "受限"
            | "限时受限"
            | "登录失效"
            | "疑似冻结"
    )
}

/// 判断一条任务是否属于 7×24 常驻监听或无限循环任务（适合容器重启后自动续跑）。
pub fn is_resident_task(task: &TaskRecord) -> bool {
    match task.kind {
        TaskKind::AutoReply
        | TaskKind::DirectWatch
        | TaskKind::DirectKeyword
        | TaskKind::ChannelRelay => true,
        TaskKind::Broadcast => task
            .config
            .get("rounds")
            .and_then(|v| v.as_u64())
            == Some(0),
        _ => false,
    }
}

const META_PENDING_AUTO_RESUME: &str = "pending_auto_resume_tasks";

/// 短期驻留内存的批量安全加固 2FA 云密码容器：析构时使用易失写清零密码字节，杜绝堆内存明文残留。
struct EphemeralTwoFaSecret {
    current_pw: Vec<u8>,
    new_pw: Vec<u8>,
    created_at: Instant,
}

impl Drop for EphemeralTwoFaSecret {
    fn drop(&mut self) {
        crate::telegram::account_ops::zeroize_slice(&mut self.current_pw);
        crate::telegram::account_ops::zeroize_slice(&mut self.new_pw);
    }
}

/// 全局任务生命周期管理器，协调后台异步任务执行、取消信号、限流与 SSE 状态广播。
pub struct TaskManager {
    pub storage: Arc<Storage>,
    pub uploads_dir: PathBuf,
    pub history_pool: Arc<HistoryClientPool>,
    pub limiter: Arc<BroadcastLimiter>,
    pub sse_tx: broadcast::Sender<SseEvent>,
    /// 运行中任务映射表：`task_id -> (run_id, CancellationToken)`，用单调 `run_id` 避免旧守卫析构误删新实例句柄
    running: Mutex<HashMap<String, (u64, CancellationToken)>>,
    /// 单调递增任务执行实例编号，严格配对 `RunningTaskGuard` 释放范围
    next_run_id: AtomicU64,
    /// 优雅停机门闩：进入停机阶段后禁止接受新任务/恢复/重试，杜绝停机间隙漏网启动未取消任务
    shutting_down: AtomicBool,
    /// 全局优雅停机取消令牌：供定时任务等异步后台循环实时响应停机并中止等待睡眠
    shutdown_token: CancellationToken,
    /// 当全部运行中任务退出时唤醒优雅停机等待者
    idle_notify: Notify,
    /// 批量安全加固 2FA 密码短期内存暂存池（绝不落盘，任务结束或超时自动易失擦除）
    twofa_secrets: Mutex<HashMap<String, EphemeralTwoFaSecret>>,
    /// 启动期错峰自动续跑中尚未拉起的常驻任务 ID（防止容器启动数秒内连续重启丢失续跑名单）
    pending_boot_resume: Mutex<Vec<String>>,
    /// 当前面板主管理员用户名（供后台常驻执行器识别主管理员并拒绝不存在的幽灵坐席派单）
    admin_username: std::sync::RwLock<String>,
}

/// RAII 守卫：确保后台任务无论正常结束、取消还是异常退出，在完全退栈释放所有连接租约后精确释放自身 `run_id` 对应的运行槽。
struct RunningTaskGuard {
    mgr: Arc<TaskManager>,
    task_id: String,
    run_id: u64,
}

impl Drop for RunningTaskGuard {
    fn drop(&mut self) {
        self.mgr.remove_running(&self.task_id, self.run_id);
    }
}

impl TaskManager {
    pub fn new(
        storage: Arc<Storage>,
        uploads_dir: PathBuf,
        history_pool: Arc<HistoryClientPool>,
        sse_tx: broadcast::Sender<SseEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            storage,
            uploads_dir,
            history_pool,
            limiter: Arc::new(BroadcastLimiter::new()),
            sse_tx,
            running: Mutex::new(HashMap::new()),
            next_run_id: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            shutdown_token: CancellationToken::new(),
            idle_notify: Notify::new(),
            twofa_secrets: Mutex::new(HashMap::new()),
            pending_boot_resume: Mutex::new(Vec::new()),
            admin_username: std::sync::RwLock::new("admin".to_string()),
        })
    }

    /// 同步配置中的主管理员用户名，供自动回复派单等后台任务识别主管理员并拦截幽灵坐席。
    pub fn set_admin_username(&self, name: &str) {
        let clean = name.trim();
        if !clean.is_empty() {
            if let Ok(mut guard) = self.admin_username.write() {
                *guard = clean.to_string();
            }
        }
    }

    /// 返回当前生效的主管理员用户名。
    pub fn admin_username(&self) -> String {
        self.admin_username
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// 标记任务调度中心进入优雅停机状态，拒绝后续任何新启动、恢复或重试请求。
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.shutdown_token.cancel();
    }

    /// 返回当前任务调度中心是否已进入优雅停机阶段。
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// 返回与 `begin_shutdown` 联动的全局取消令牌（供后台定时任务可取消退避睡眠使用）。
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    /// 将批量安全加固使用的 2FA 密码暂存于进程内存并返回短期随机令牌（绝不写入数据库，上限 64 条，到期或移除时自动清零）。
    pub fn store_ephemeral_twofa_secret(&self, current_pw: String, new_pw: String) -> String {
        let mut map = self.twofa_secrets.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, s| now.duration_since(s.created_at) < Duration::from_secs(3600));
        if map.len() >= 64 {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, s)| s.created_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let token = uuid::Uuid::new_v4().to_string();
        map.insert(
            token.clone(),
            EphemeralTwoFaSecret {
                current_pw: current_pw.into_bytes(),
                new_pw: new_pw.into_bytes(),
                created_at: now,
            },
        );
        token
    }

    /// 读取批量 2FA 短期内存密码（不删除，供同批多号复用；超过 1 小时立即移除并易失清零后返回 `None`）。
    pub fn get_ephemeral_twofa_secret(&self, token: &str) -> Option<(String, String)> {
        let mut map = self.twofa_secrets.lock().unwrap_or_else(|e| e.into_inner());
        let expired = map
            .get(token)
            .is_some_and(|sec| sec.created_at.elapsed() >= Duration::from_secs(3600));
        if expired {
            map.remove(token);
            return None;
        }
        let sec = map.get(token)?;
        Some((
            String::from_utf8_lossy(&sec.current_pw).into_owned(),
            String::from_utf8_lossy(&sec.new_pw).into_owned(),
        ))
    }

    /// 任务结束后立即移除并易失清零批量 2FA 内存密码。
    pub fn remove_ephemeral_twofa_secret(&self, token: &str) {
        let mut map = self.twofa_secrets.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(token);
    }

    /// 在后台任务连接某账号前，优先复用全局统一会话池中的活跃连接（获取 RAII 租约），
    /// 彻底消除跨任务 / 聚合收件箱并发双连导致的 `AUTH_KEY_DUPLICATED` 杀号风险。
    pub async fn acquire_account_session(
        &self,
        account: &AccountRecord,
        settings: &AppSettings,
    ) -> AppResult<AccountSessionLease> {
        self.history_pool.acquire_task_session(account, settings).await
    }

    /// 当后台任务检测到认证失效或底层连接损坏时，强制驱逐全局连接池中的同号僵尸连接。
    pub async fn invalidate_account_session(&self, account_id: &str) {
        self.history_pool.force_evict(account_id).await;
    }

    /// 兼容旧调用点：仅在无活跃租约时回收空闲历史连接。
    #[allow(dead_code)]
    pub async fn evict_history_account(&self, account_id: &str) {
        self.history_pool.evict(account_id).await;
    }

    fn remove_running(&self, task_id: &str, run_id: u64) {
        let mut map = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(task_id).is_some_and(|(rid, _)| *rid == run_id) {
            map.remove(task_id);
        }
        if map.is_empty() {
            self.idle_notify.notify_waiters();
        }
    }

    /// 在优雅停机前捕获所有仍在运行的 7×24 常驻任务 ID（并合入尚未完成启动错峰续跑的待恢复 ID）写入持久化元数据，供下次容器重启自动续跑。
    pub fn capture_resident_tasks_for_auto_resume(&self) -> Vec<String> {
        let mut candidates = self.running_ids();
        let pending = self
            .pending_boot_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for tid in pending {
            if !candidates.contains(&tid) {
                candidates.push(tid);
            }
        }
        let mut resident_ids = Vec::new();
        for tid in candidates {
            if let Ok(Some(t)) = self.storage.get_task(&tid) {
                if is_resident_task(&t) {
                    resident_ids.push(tid);
                }
            }
        }
        if !resident_ids.is_empty() {
            if let Ok(json_str) = serde_json::to_string(&resident_ids) {
                let _ = self
                    .storage
                    .set_meta_value(META_PENDING_AUTO_RESUME, &json_str);
            }
        } else {
            let _ = self.storage.set_meta_value(META_PENDING_AUTO_RESUME, "");
        }
        resident_ids
    }

    /// 进程启动时读取并清空上次停机记录的常驻任务列表；若全局开关允许，则错峰自动续跑并推送通知。
    pub fn spawn_boot_auto_resume(self: &Arc<Self>, cancel: CancellationToken) {
        let raw = match self.storage.get_meta_value(META_PENDING_AUTO_RESUME) {
            Ok(Some(v)) if !v.trim().is_empty() => v,
            _ => return,
        };
        // 立刻清空待续跑队列，避免容器异常崩溃循环触发重复拉起
        let _ = self.storage.set_meta_value(META_PENDING_AUTO_RESUME, "");
        let ids: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
        if ids.is_empty() {
            return;
        }
        let enabled = self
            .storage
            .get_settings()
            .map(|s| s.auto_resume_resident_tasks)
            .unwrap_or(true);
        if !enabled {
            return;
        }
        {
            let mut q = self
                .pending_boot_resume
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *q = ids.clone();
        }
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            // 等待 HTTP 与调度器完成初始化后再错峰恢复
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(4)) => {}
            }
            let mut resumed_names = Vec::new();
            let mut failed_notes = Vec::new();
            for (idx, tid) in ids.iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                if idx > 0 {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
                if cancel.is_cancelled() {
                    break;
                }
                let mgr_step = Arc::clone(&mgr);
                let tid_owned = tid.clone();
                let step_outcome = tokio::task::spawn_blocking(move || {
                    let Ok(Some(t)) = mgr_step.storage.get_task(&tid_owned) else {
                        return Ok(None);
                    };
                    if !is_resident_task(&t) || mgr_step.is_running(&tid_owned) {
                        return Ok(None);
                    }
                    match mgr_step.resume_task(&tid_owned) {
                        Ok(rt) => {
                            mgr_step.append_log(
                                "-",
                                "容器重启自动续跑",
                                "成功",
                                &format!("已自动恢复常驻任务「{}」", rt.name),
                            );
                            Ok(Some(rt.name))
                        }
                        Err(e) => Err(format!("{} ({e})", t.name)),
                    }
                })
                .await;
                // 若在 resume_task 期间触发优雅停机且该任务尚未成功进入 running，保留其在 pending_boot_resume 中供下次重启续跑且不误报失败告警
                if (cancel.is_cancelled() || mgr.is_shutting_down())
                    && !matches!(step_outcome, Ok(Ok(Some(_))))
                {
                    break;
                }
                match step_outcome {
                    Ok(Ok(Some(name))) => resumed_names.push(name),
                    Ok(Ok(None)) => {}
                    Ok(Err(note)) => failed_notes.push(note),
                    Err(e) => failed_notes.push(format!("{tid} (恢复线程异常: {e})")),
                }
                // 成功移交 running（或确定失败）后再从 pending_boot_resume 移除，杜绝启动瞬间二次停机丢单窗口
                {
                    let mut q = mgr
                        .pending_boot_resume
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    q.retain(|id| id != tid);
                }
            }
            if !resumed_names.is_empty() || !failed_notes.is_empty() {
                let mut body = String::new();
                if !resumed_names.is_empty() {
                    body.push_str(&format!(
                        "已自动恢复 {} 个常驻任务：{}",
                        resumed_names.len(),
                        resumed_names.join("、")
                    ));
                }
                if !failed_notes.is_empty() {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    body.push_str(&format!("恢复失败：{}", failed_notes.join("；")));
                }
                mgr.notify_alert("task_done", "容器重启自动续跑常驻任务".into(), body);
            }
        });
    }

    /// 向全部运行中任务发送取消信号并在超时窗口内等待其完成断点落盘，返回超时后仍未退出的任务数。
    pub async fn wait_all_stopped(&self, timeout: Duration) -> usize {
        self.stop_all();
        let deadline = Instant::now() + timeout;
        loop {
            let count = self.running.lock().unwrap_or_else(|e| e.into_inner()).len();
            if count == 0 {
                return 0;
            }
            let now = Instant::now();
            if now >= deadline {
                return count;
            }
            let rem = deadline - now;
            let _ = tokio::time::timeout(rem.min(Duration::from_millis(250)), self.idle_notify.notified()).await;
        }
    }

    pub fn running_ids(&self) -> Vec<String> {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    pub fn is_running(&self, task_id: &str) -> bool {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(task_id)
    }

    /// 仅供单元测试注入模拟运行中任务句柄（验证防重入等运行态守卫）。
    #[cfg(test)]
    pub(crate) fn insert_running_for_test(&self, task_id: &str) {
        let rid = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task_id.to_string(), (rid, CancellationToken::new()));
    }

    pub fn emit(&self, ev: SseEvent) {
        let _ = self.sse_tx.send(ev);
    }

    pub fn emit_account(&self, acc: &AccountRecord) {
        self.emit(SseEvent::AccountUpdated(Box::new(acc.clone())));
    }

    /// 将后台任务运行时捕获的账号掉线/反垃圾/冻结事件持久化回写至账号库，并通过 SSE 实时同步前端。
    pub fn record_account_runtime_issue(
        &self,
        account_id: &str,
        issue: AccountRuntimeIssue,
        detail: &str,
    ) {
        let Ok(Some(mut acc)) = self.storage.get_account(account_id) else {
            return;
        };
        let now = now_str();
        let brief: String = detail.trim().chars().take(180).collect();
        let mut changed = false;
        match issue {
            AccountRuntimeIssue::AuthInvalid => {
                if acc.status != "登录失效" {
                    acc.status = "登录失效".into();
                    changed = true;
                }
            }
            AccountRuntimeIssue::PeerFlood => {
                if acc.restriction_status != "双向受限" && acc.restriction_status != "永久受限" {
                    acc.restriction_status = "双向受限".into();
                }
                acc.restriction_until.clear();
                acc.restriction_checked_at = now.clone();
                acc.restriction_note = format!("运行时触发反垃圾限制：{brief}");
                changed = true;
            }
            AccountRuntimeIssue::Frozen => {
                // 与登录检测/双向检测/每日战报/账号健康分保持完全一致：运行时触发冻号标记为「疑似冻结」
                acc.status = "疑似冻结".into();
                acc.restriction_status = "永久受限".into();
                acc.restriction_checked_at = now.clone();
                acc.restriction_note = format!("运行时触发账号冻结限制：{brief}");
                acc.restriction_until.clear();
                changed = true;
            }
        }
        if changed {
            if let Ok(Some(fresh)) = self.storage.update_account_runtime_status(
                &acc.id,
                &acc.status,
                &acc.restriction_status,
                &acc.restriction_checked_at,
                &acc.restriction_note,
                None,
                &acc.restriction_until,
                &now,
            ) {
                self.emit_account(&fresh);
                crate::notify::emit_business_event_async(
                    Arc::clone(&self.storage),
                    "account_error",
                    serde_json::json!({
                        "account_id": fresh.id,
                        "phone": fresh.phone,
                        "account_label": fresh.display_label(),
                        "issue": format!("{issue:?}"),
                        "status": fresh.status,
                        "restriction_status": fresh.restriction_status,
                        "detail": brief,
                    }),
                );
            }
        }
    }

    /// 根据错误文案自动判断并回写账号运行时健康状态（未命中认证失效/反垃圾/冻结时不做任何改动）。
    pub fn record_account_runtime_issue_from_note(&self, account_id: &str, note: &str) {
        if let Some(issue) = classify_runtime_issue_from_note(note) {
            self.record_account_runtime_issue(account_id, issue, note);
        }
    }

    pub fn append_log(&self, phone: &str, op: &str, state: &str, note: &str) -> Option<LogEntry> {
        match self.storage.append_log(phone, op, state, note) {
            Ok(entry) => {
                self.emit(SseEvent::LogAdded(entry.clone()));
                Some(entry)
            }
            Err(_) => None,
        }
    }

    /// 写入带 RBAC 操作人标识的审计日志，并实时通过 SSE 广播至前端日志视图。
    pub fn append_audit_log(
        &self,
        phone: &str,
        op: &str,
        state: &str,
        note: &str,
        operator: &str,
    ) -> Option<LogEntry> {
        match self
            .storage
            .append_log_with_operator(phone, op, state, note, operator)
        {
            Ok(entry) => {
                self.emit(SseEvent::LogAdded(entry.clone()));
                Some(entry)
            }
            Err(_) => None,
        }
    }

    pub fn start_task(
        self: &Arc<Self>,
        name: String,
        kind: TaskKind,
        config: serde_json::Value,
        total: usize,
    ) -> AppResult<TaskRecord> {
        let now = now_str();
        let task = TaskRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            kind,
            status: "执行中".into(),
            created_at: now.clone(),
            updated_at: now,
            hold_until: 0.0,
            summary: "正在初始化任务…".into(),
            countdown: String::new(),
            total,
            processed: 0,
            succeeded: 0,
            failed: 0,
            skipped: 0,
            config,
            stats: serde_json::json!({}),
        };
        let (cancel, guard) = self.try_reserve_running(&task.id)?;
        self.storage.create_task(&task)?;
        // 先完成运行槽占位与落库再广播 SSE，确保客户端在收到事件瞬间立即调用 stop_task 也能命中取消令牌
        self.emit(SseEvent::TaskUpdated(Box::new(task.clone())));

        let mgr = Arc::clone(self);
        let task_clone = task.clone();
        tokio::spawn(async move {
            let _guard = guard;
            workers::run_task(mgr, task_clone, HashSet::new(), cancel).await;
        });

        Ok(task)
    }

    /// 在单次互斥锁内原子占位运行中任务槽位并返回 RAII 守卫与取消令牌；
    /// 若系统正在停机或该 `task_id` 已在运行中则立即拒绝，彻底杜绝并发双实例或停机漏网启动竞态。
    fn try_reserve_running(
        self: &Arc<Self>,
        task_id: &str,
    ) -> AppResult<(CancellationToken, RunningTaskGuard)> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(AppError::conflict("服务正在关闭，暂不允许启动或恢复后台任务"));
        }
        let mut map = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(AppError::conflict("服务正在关闭，暂不允许启动或恢复后台任务"));
        }
        if map.contains_key(task_id) {
            return Err(AppError::conflict("该任务正在运行中"));
        }
        let run_id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        map.insert(task_id.to_string(), (run_id, cancel.clone()));
        Ok((
            cancel,
            RunningTaskGuard {
                mgr: Arc::clone(self),
                task_id: task_id.to_string(),
                run_id,
            },
        ))
    }

    /// 校验任务依赖的一次性内存凭据是否仍有效（例如批量安全加固 2FA 密码仅驻留内存，结束或重启后即销毁）。
    fn ensure_ephemeral_secrets_available(&self, task: &TaskRecord) -> AppResult<()> {
        if task.kind == TaskKind::SecurityHarden
            && task
                .config
                .get("set_twofa")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            let has_secret = task
                .config
                .get("twofa_secret_id")
                .and_then(|v| v.as_str())
                .and_then(|tok| self.get_ephemeral_twofa_secret(tok))
                .is_some();
            if !has_secret {
                return Err(AppError::bad_request(
                    "该安全加固任务包含一次性 2FA 密码（任务结束后已在内存中销毁，不落盘保存），请前往「账号管理 → 批量安全加固」重新输入密码发起",
                ));
            }
        }
        Ok(())
    }

    pub fn resume_task(self: &Arc<Self>, task_id: &str) -> AppResult<TaskRecord> {
        // 先原子占位，后续任意校验失败由 RunningTaskGuard 自动回滚释放槽位
        let (cancel, guard) = self.try_reserve_running(task_id)?;
        let mut task = self
            .storage
            .get_task(task_id)?
            .ok_or_else(|| AppError::not_found("任务不存在"))?;
        self.ensure_ephemeral_secrets_available(&task)?;
        if !can_resume_task_status(&task.status) {
            return Err(AppError::bad_request(
                "该任务已全部完成，无需恢复；如需复用参数再次执行请点击「克隆」",
            ));
        }

        let now_ts = Utc::now().timestamp() as f64;
        if task.hold_until > now_ts {
            let rem = (task.hold_until - now_ts).ceil() as u64;
            return Err(AppError::bad_request(format!(
                "原任务仍需等待 {rem} 秒，之后再点击继续。"
            )));
        }

        // Collect item keys that must NOT be re-executed on resume (completed, skipped, pending approval, finalized check results, or uncertain)
        let items = self.storage.list_task_items(task_id)?;
        let mut skip_keys = HashSet::new();
        for it in &items {
            if is_resume_skipped_item_state(&it.state) {
                skip_keys.insert(it.item_key.clone());
            }
        }

        task.status = "执行中".into();
        task.countdown.clear();
        task.summary = format!("正在恢复任务（跳过 {} 条已处理/结果未知项）…", skip_keys.len());
        task.updated_at = now_str();
        self.storage.update_task(&task)?;
        self.emit(SseEvent::TaskUpdated(Box::new(task.clone())));

        let mgr = Arc::clone(self);
        let task_clone = task.clone();
        tokio::spawn(async move {
            let _guard = guard;
            workers::run_task(mgr, task_clone, skip_keys, cancel).await;
        });

        Ok(task)
    }

    /// 计算克隆任务启动时的初始 `total`：
    /// - 常驻流式监听 / 动态扫描类任务（AutoReply / DirectWatch / DirectKeyword / DirectBatch / ChannelRelay）
    ///   在运行中会不断累积或按实时成员数覆盖 `total`，克隆时必须重置为 `0`，避免新任务从 `0 / 历史累计值` 起步；
    /// - 无限循环群发（`rounds == 0`）在运行中 `total` 会随轮次递增，克隆时重置为单轮目标数 `targets.len()`；
    /// - 固定批次任务保留原 `orig_total`。
    pub(crate) fn cloned_task_initial_total(
        kind: TaskKind,
        orig_total: usize,
        config: &serde_json::Value,
    ) -> usize {
        match kind {
            TaskKind::AutoReply
            | TaskKind::DirectWatch
            | TaskKind::DirectKeyword
            | TaskKind::DirectBatch
            | TaskKind::ChannelRelay => 0,
            TaskKind::Broadcast => {
                let rounds = config.get("rounds").and_then(|v| v.as_u64()).unwrap_or(1);
                if rounds == 0 {
                    config
                        .get("targets")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(orig_total)
                } else {
                    orig_total
                }
            }
            _ => orig_total,
        }
    }

    /// 克隆已有任务配置为新任务并立即启动（自动剥离 `_scheduled_job_id`，避免手动克隆阻塞原定时计划触发）。
    pub fn clone_task(self: &Arc<Self>, task_id: &str) -> AppResult<TaskRecord> {
        let mut orig = self
            .storage
            .get_task(task_id)?
            .ok_or_else(|| AppError::not_found("原任务不存在"))?;
        self.ensure_ephemeral_secrets_available(&orig)?;
        if let Some(obj) = orig.config.as_object_mut() {
            obj.remove("_scheduled_job_id");
        }
        let base_name: String = orig
            .name
            .split(" (复刻")
            .next()
            .unwrap_or(&orig.name)
            .trim()
            .chars()
            .take(108)
            .collect();
        let new_name = format!(
            "{base_name} (复刻 {})",
            chrono::Local::now().format("%H:%M")
        );
        let init_total = Self::cloned_task_initial_total(orig.kind, orig.total, &orig.config);
        self.start_task(new_name, orig.kind, orig.config, init_total)
    }

    /// Re-run ONLY definitively failed items of a stopped/finished task (never re-runs succeeded, skipped, or uncertain items).
    pub fn retry_failed_task(self: &Arc<Self>, task_id: &str) -> AppResult<TaskRecord> {
        // 先原子占位，避免双击「重跑失败」并发拉起两个任务实例覆盖取消令牌
        let (cancel, guard) = self.try_reserve_running(task_id)?;
        let mut task = self
            .storage
            .get_task(task_id)?
            .ok_or_else(|| AppError::not_found("任务不存在"))?;
        self.ensure_ephemeral_secrets_available(&task)?;

        if matches!(task.status.as_str(), "执行中" | "正在停止") {
            return Err(AppError::conflict("该任务正在运行中"));
        }

        // 常驻流式监听类任务与无限循环群发（rounds == 0）并非固定分项队列，不支持「仅重跑失败项」
        if is_resident_task(&task) {
            return Err(AppError::bad_request(
                "常驻监听或无限循环群发任务请直接使用「恢复」继续运行，无需「仅重跑失败项」",
            ));
        }
        if matches!(task.kind, TaskKind::MuteArchive | TaskKind::ProxyCheck) {
            return Err(AppError::bad_request(
                "该类型任务为全量扫描执行，不支持按单条失败项局部重试，请点击「克隆」重新执行",
            ));
        }
        // 仅允许已完整跑完一轮的任务执行「仅重跑失败项」；中途停止/中断的任务仍有未执行项，必须走「恢复」断点续跑
        if !matches!(task.status.as_str(), "完成（有失败）" | "已完成") {
            return Err(AppError::bad_request(
                "仅已运行完结的「完成（有失败）」任务支持「仅重跑失败项」；中途停止或异常中断的任务请点击「恢复」从断点续跑",
            ));
        }

        let now_ts = Utc::now().timestamp() as f64;
        if task.hold_until > now_ts {
            let rem = (task.hold_until - now_ts).ceil() as u64;
            return Err(AppError::bad_request(format!(
                "原任务仍需等待 {rem} 秒，之后再点击重试。"
            )));
        }

        let items = self.storage.list_task_items(task_id)?;
        let mut skip_keys = HashSet::new();
        let mut failed_count = 0usize;
        for it in &items {
            // 资料修改任务同时记录字段明细（field:*）与账号汇总（acc:*），仅按账号汇总项判定失败与跳过；
            // 故障切换审计条目（:failover: / :reader-failover:）仅作记录，不计入可重跑业务失败项。
            if (task.kind == TaskKind::ProfileEdit && !it.item_key.starts_with("acc:"))
                || it.item_key.contains(":failover:")
                || it.item_key.contains(":reader-failover:")
            {
                continue;
            }
            let is_retryable_fail = matches!(
                it.state.as_str(),
                "失败" | "未完成" | "未通过" | "检测失败" | "连接失败" | "连接超时"
            );
            if is_retryable_fail {
                failed_count += 1;
            } else {
                skip_keys.insert(it.item_key.clone());
            }
        }
        if failed_count == 0 {
            return Err(AppError::bad_request("该任务没有可重试的明确失败项"));
        }

        task.status = "执行中".into();
        task.countdown.clear();
        task.summary = format!("正在仅重试 {failed_count} 条失败项（其余已自动跳过）…");
        task.updated_at = now_str();
        self.storage.update_task(&task)?;
        self.emit(SseEvent::TaskUpdated(Box::new(task.clone())));

        let mgr = Arc::clone(self);
        let task_clone = task.clone();
        tokio::spawn(async move {
            let _guard = guard;
            workers::run_task(mgr, task_clone, skip_keys, cancel).await;
        });

        Ok(task)
    }

    pub fn notify_alert(&self, event: &'static str, title: String, body: String) {
        emit_alert_async(Arc::clone(&self.storage), event, title, body);
    }

    pub fn stop_task(&self, task_id: &str) -> AppResult<bool> {
        let token = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task_id)
            .map(|(_, tok)| tok.clone());
        if let Some(tok) = token {
            // 先执行条件更新（WHERE status = '执行中'），再发出取消信号：
            // 彻底杜绝 worker 抢先写完「已停止/已完成」后被 stop_task 倒覆写回「正在停止」导致永久卡死。
            if let Ok(Some(t)) = self.storage.mark_task_stopping(task_id) {
                self.emit(SseEvent::TaskUpdated(Box::new(t)));
            }
            tok.cancel();
            return Ok(true);
        }
        Ok(false)
    }

    pub fn stop_all(&self) -> usize {
        let tokens: Vec<(String, CancellationToken)> = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, (_, tok))| (k.clone(), tok.clone()))
            .collect();
        let count = tokens.len();
        for (id, tok) in tokens {
            if let Ok(Some(t)) = self.storage.mark_task_stopping(&id) {
                self.emit(SseEvent::TaskUpdated(Box::new(t)));
            }
            tok.cancel();
        }
        count
    }

    pub fn delete_task(self: &Arc<Self>, task_id: &str) -> AppResult<()> {
        // 先原子占位运行槽，消除与并发 resume_task / retry_failed_task 之间的 TOCTOU 删运行中任务竞态
        let (_cancel, _guard) = self
            .try_reserve_running(task_id)
            .map_err(|_| AppError::conflict("请先停止运行中的任务后再删除"))?;
        if !self.storage.delete_task(task_id)? {
            return Err(AppError::not_found("任务不存在"));
        }
        let _ = self.storage.delete_phone_resolve_results(task_id);
        self.emit(SseEvent::TaskDeleted {
            id: task_id.to_string(),
        });
        Ok(())
    }

    pub fn rename_task(&self, task_id: &str, name: &str) -> AppResult<TaskRecord> {
        let cleaned: String = name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_string();
        let trimmed = cleaned.as_str();
        if trimmed.is_empty() {
            return Err(AppError::bad_request("请输入任务名称"));
        }
        if trimmed.chars().count() > 120 {
            return Err(AppError::bad_request("任务名称不能超过 120 个字符"));
        }
        let ok = self.storage.rename_task(task_id, trimmed)?;
        if !ok {
            return Err(AppError::not_found("任务不存在"));
        }
        let task = self
            .storage
            .get_task(task_id)?
            .ok_or_else(|| AppError::not_found("任务不存在"))?;
        self.emit(SseEvent::TaskUpdated(Box::new(task.clone())));
        Ok(task)
    }

    // ---------- Internal Helpers for Workers ----------

    pub fn record_item(
        &self,
        task_id: &str,
        item_key: impl Into<String>,
        seq: i64,
        account_label: impl Into<String>,
        target_label: impl Into<String>,
        state: impl Into<String>,
        note: impl Into<String>,
    ) {
        let item = TaskItemRecord {
            task_id: task_id.to_string(),
            item_key: item_key.into(),
            seq,
            account_label: account_label.into(),
            target_label: target_label.into(),
            state: state.into(),
            note: note.into(),
            updated_at: now_str(),
        };
        if self.storage.upsert_task_item(&item).is_ok() {
            self.emit(SseEvent::TaskItemUpdated(item));
        }
    }

    pub fn save_task_snapshot(&self, task: &mut TaskRecord) {
        task.updated_at = now_str();
        if self.storage.update_task(task).is_ok() {
            self.emit(SseEvent::TaskUpdated(Box::new(task.clone())));
        }
    }

    /// Lightweight in-memory SSE push for transient countdown ticks (avoids per-second DB writes and dashboard reloads).
    pub fn emit_task_countdown(&self, task: &TaskRecord) {
        self.emit(SseEvent::TaskCountdown {
            id: task.id.clone(),
            countdown: task.countdown.clone(),
        });
    }

    /// Lightweight in-memory SSE push for transient per-item countdown ticks (avoids per-second DB writes).
    #[allow(clippy::too_many_arguments)]
    pub fn emit_item_countdown(
        &self,
        task_id: &str,
        item_key: &str,
        seq: i64,
        account_label: &str,
        target_label: &str,
        state: &str,
        note: impl Into<String>,
    ) {
        let item = TaskItemRecord {
            task_id: task_id.to_string(),
            item_key: item_key.to_string(),
            seq,
            account_label: account_label.to_string(),
            target_label: target_label.to_string(),
            state: state.to_string(),
            note: note.into(),
            updated_at: now_str(),
        };
        self.emit(SseEvent::TaskItemUpdated(item));
    }

    /// 按持久化任务明细重新核算 `processed / succeeded / failed / skipped`。
    ///
    /// 注意：`ProfileEdit` 任务每个账号会同时写入分项明细（`field:{aid}:*`）与单号汇总项（`acc:{aid}`），
    /// 核算进度时仅计入 `acc:` 汇总项，避免进度条出现 `processed > total` 的超 100% 异常。
    pub fn recount_task_from_items(&self, task: &mut TaskRecord) {
        if let Ok(items) = self.storage.list_task_items(&task.id) {
            let mut processed = 0usize;
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            let mut skipped = 0usize;
            for it in &items {
                if task.kind == TaskKind::ProfileEdit && !it.item_key.starts_with("acc:") {
                    continue;
                }
                if it.item_key.contains(":failover:") || it.item_key.contains(":reader-failover:") {
                    continue;
                }
                match it.state.as_str() {
                    "成功" | "可用" | "正常" | "已静音并归档" => {
                        processed += 1;
                        succeeded += 1;
                    }
                    "跳过" | "待审核" => {
                        processed += 1;
                        skipped += 1;
                    }
                    "失败" | "结果未知" | "未完成" | "未通过" | "登录失效" | "疑似冻结"
                    | "双向受限" | "永久受限" | "受限" | "限时受限" | "检测失败" | "连接失败" | "连接超时" => {
                        processed += 1;
                        failed += 1;
                    }
                    _ => {}
                }
            }
            task.processed = processed;
            task.succeeded = succeeded;
            task.failed = failed;
            if matches!(task.kind, TaskKind::AutoReply | TaskKind::ChannelRelay) {
                task.skipped = task.skipped.max(skipped);
            } else {
                task.skipped = skipped;
            }
        }
    }

    pub fn finish_worker(&self, task: &mut TaskRecord, status: &str, summary: &str) {
        self.recount_task_from_items(task);
        task.status = status.to_string();
        task.summary = summary.to_string();
        task.countdown.clear();
        task.updated_at = now_str();
        let _ = self.storage.update_task(task);
        self.emit(SseEvent::TaskUpdated(Box::new(task.clone())));
        // 不在此提前摘除 `running` 槽：交由外层 `RunningTaskGuard::drop` 在任务彻底退栈并释放全部 `AccountSessionLease` 后精确按 `run_id` 释放，
        // 彻底杜绝客户端收到终态 SSE 瞬间立刻重跑时被旧守卫误删新任务取消令牌。

        // Emit webhook / Telegram Bot alert for notable outcomes
        let event = if status.contains("限流") {
            Some("rate_limit")
        } else if status.contains("账号异常") || status.contains("连接异常") {
            Some("account_error")
        } else if status != "已停止" {
            Some("task_done")
        } else {
            None
        };
        if let Some(ev) = event {
            let title = format!("{} · {}", task.kind.display_name(), status);
            let body = format!(
                "任务：{}\n结果：{}\n统计：成功 {} / 失败 {} / 跳过 {}",
                task.name, summary, task.succeeded, task.failed, task.skipped
            );
            self.notify_alert(ev, title, body);
        }
        // 同步向外部 JSON 业务事件 Webhook 推送结构化任务终态（供 n8n / ERP / CRM 联动）
        crate::notify::emit_business_event_async(
            self.storage.clone(),
            if status.contains("账号异常") || status.contains("连接异常") {
                "account_error"
            } else {
                "task_finished"
            },
            serde_json::json!({
                "task_id": task.id,
                "name": task.name,
                "kind": task.kind.as_str(),
                "status": status,
                "summary": summary,
                "succeeded": task.succeeded,
                "failed": task.failed,
                "skipped": task.skipped,
            }),
        );
    }

    /// Delete all terminal finished tasks (`已完成` / `已停止`), preserving running and recoverable tasks.
    pub fn purge_finished_tasks(&self) -> AppResult<usize> {
        let protected = self.running_ids();
        let deleted = self.storage.delete_finished_tasks(&protected)?;
        let _ = self.storage.delete_phone_resolve_results_batch(&deleted);
        let count = deleted.len();
        for id in deleted {
            self.emit(SseEvent::TaskDeleted { id });
        }
        Ok(count)
    }
}
