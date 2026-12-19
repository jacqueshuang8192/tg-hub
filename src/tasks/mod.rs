//! 异步后台任务调度中心 [`TaskManager`]。
//!
//! - 负责任务创建、暂停/停止（`CancellationToken`）、断点恢复（`skip_keys` 跳过已完成项）、
//!   一键克隆与仅重跑明确失败项（自动保护 `结果未知` 项避免重复发送）；
//! - 区分「持久化状态更新」与「纯内存实时倒计时推送（SSE）」，彻底消除每秒写库的磁盘 IO 抖动；
//! - 内置跨任务共享的 [`BroadcastLimiter`] 与优雅停机等待屏障。

pub mod workers;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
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
    if note.contains("冻结限制") || lower.contains("frozen_method_invalid") {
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

/// 全局任务生命周期管理器，协调后台异步任务执行、取消信号、限流与 SSE 状态广播。
pub struct TaskManager {
    pub storage: Arc<Storage>,
    pub uploads_dir: PathBuf,
    pub history_pool: Arc<HistoryClientPool>,
    pub limiter: Arc<BroadcastLimiter>,
    pub sse_tx: broadcast::Sender<SseEvent>,
    /// 运行中任务映射表：`task_id -> CancellationToken`
    running: Mutex<HashMap<String, CancellationToken>>,
    /// 当全部运行中任务退出时唤醒优雅停机等待者
    idle_notify: Notify,
}

/// RAII 守卫：确保后台任务无论正常结束、取消还是异常退出，都会自动从 `running` 表中移除。
struct RunningTaskGuard {
    mgr: Arc<TaskManager>,
    task_id: String,
}

impl Drop for RunningTaskGuard {
    fn drop(&mut self) {
        self.mgr.remove_running(&self.task_id);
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
            idle_notify: Notify::new(),
        })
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

    fn remove_running(&self, task_id: &str) {
        let mut map = self.running.lock().unwrap();
        map.remove(task_id);
        if map.is_empty() {
            self.idle_notify.notify_waiters();
        }
    }

    /// 向全部运行中任务发送取消信号并在超时窗口内等待其完成断点落盘，返回超时后仍未退出的任务数。
    pub async fn wait_all_stopped(&self, timeout: Duration) -> usize {
        self.stop_all();
        let deadline = Instant::now() + timeout;
        loop {
            let count = self.running.lock().unwrap().len();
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
        self.running.lock().unwrap().keys().cloned().collect()
    }

    pub fn is_running(&self, task_id: &str) -> bool {
        self.running.lock().unwrap().contains_key(task_id)
    }

    /// 仅供单元测试注入模拟运行中任务句柄（验证防重入等运行态守卫）。
    #[cfg(test)]
    pub(crate) fn insert_running_for_test(&self, task_id: &str) {
        self.running
            .lock()
            .unwrap()
            .insert(task_id.to_string(), CancellationToken::new());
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
                acc.restriction_checked_at = now.clone();
                acc.restriction_note = format!("运行时触发反垃圾限制：{brief}");
                changed = true;
            }
            AccountRuntimeIssue::Frozen => {
                acc.status = "登录失效".into();
                acc.restriction_status = "永久受限".into();
                acc.restriction_checked_at = now.clone();
                acc.restriction_note = format!("运行时触发账号冻结限制：{brief}");
                acc.restriction_until.clear();
                changed = true;
            }
        }
        if changed {
            acc.updated_at = now;
            if self.storage.upsert_account(&acc).is_ok() {
                self.emit_account(&acc);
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
        self.storage.create_task(&task)?;
        self.emit(SseEvent::TaskUpdated(Box::new(task.clone())));

        let cancel = CancellationToken::new();
        self.running
            .lock()
            .unwrap()
            .insert(task.id.clone(), cancel.clone());

        let mgr = Arc::clone(self);
        let task_clone = task.clone();
        tokio::spawn(async move {
            let _guard = RunningTaskGuard {
                mgr: Arc::clone(&mgr),
                task_id: task_clone.id.clone(),
            };
            workers::run_task(mgr, task_clone, HashSet::new(), cancel).await;
        });

        Ok(task)
    }

    /// 在单次互斥锁内原子占位运行中任务槽位并返回 RAII 守卫与取消令牌；
    /// 若该 `task_id` 已在运行中则立即返回冲突错误，彻底杜绝并发连点恢复/重试引发双实例竞态。
    fn try_reserve_running(
        self: &Arc<Self>,
        task_id: &str,
    ) -> AppResult<(CancellationToken, RunningTaskGuard)> {
        let mut map = self.running.lock().unwrap();
        if map.contains_key(task_id) {
            return Err(AppError::conflict("该任务正在运行中"));
        }
        let cancel = CancellationToken::new();
        map.insert(task_id.to_string(), cancel.clone());
        Ok((
            cancel,
            RunningTaskGuard {
                mgr: Arc::clone(self),
                task_id: task_id.to_string(),
            },
        ))
    }

    pub fn resume_task(self: &Arc<Self>, task_id: &str) -> AppResult<TaskRecord> {
        // 先原子占位，后续任意校验失败由 RunningTaskGuard 自动回滚释放槽位
        let (cancel, guard) = self.try_reserve_running(task_id)?;
        let mut task = self
            .storage
            .get_task(task_id)?
            .ok_or_else(|| AppError::not_found("任务不存在"))?;

        let now_ts = Utc::now().timestamp() as f64;
        if task.hold_until > now_ts {
            let rem = (task.hold_until - now_ts).ceil() as u64;
            return Err(AppError::bad_request(format!(
                "原任务仍需等待 {rem} 秒，之后再点击继续。"
            )));
        }

        // Collect item keys that must NOT be re-executed on resume (completed, skipped, pending approval, or uncertain)
        let items = self.storage.list_task_items(task_id)?;
        let mut skip_keys = HashSet::new();
        for it in &items {
            if matches!(
                it.state.as_str(),
                "成功" | "跳过" | "结果未知" | "待审核" | "已静音并归档" | "可用"
            ) {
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

    /// 克隆已有任务配置为新任务并立即启动（自动剥离 `_scheduled_job_id`，避免手动克隆阻塞原定时计划触发）。
    pub fn clone_task(self: &Arc<Self>, task_id: &str) -> AppResult<TaskRecord> {
        let mut orig = self
            .storage
            .get_task(task_id)?
            .ok_or_else(|| AppError::not_found("原任务不存在"))?;
        if let Some(obj) = orig.config.as_object_mut() {
            obj.remove("_scheduled_job_id");
        }
        let base_name = orig
            .name
            .split(" (复刻")
            .next()
            .unwrap_or(&orig.name)
            .trim();
        let new_name = format!(
            "{base_name} (复刻 {})",
            chrono::Local::now().format("%H:%M")
        );
        self.start_task(new_name, orig.kind, orig.config, orig.total)
    }

    /// Re-run ONLY definitively failed items of a stopped/finished task (never re-runs succeeded, skipped, or uncertain items).
    pub fn retry_failed_task(self: &Arc<Self>, task_id: &str) -> AppResult<TaskRecord> {
        // 先原子占位，避免双击「重跑失败」并发拉起两个任务实例覆盖取消令牌
        let (cancel, guard) = self.try_reserve_running(task_id)?;
        let mut task = self
            .storage
            .get_task(task_id)?
            .ok_or_else(|| AppError::not_found("任务不存在"))?;

        // 常驻流式监听类任务并非固定有限队列，不支持「仅重跑失败项」，引导用户使用「恢复」
        if matches!(
            task.kind,
            TaskKind::AutoReply | TaskKind::DirectWatch | TaskKind::DirectKeyword
        ) {
            return Err(AppError::bad_request(
                "实时监听类任务请直接使用「恢复」继续监听，无需「仅重跑失败项」",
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
        let token = self.running.lock().unwrap().get(task_id).cloned();
        if let Some(tok) = token {
            tok.cancel();
            if let Ok(Some(mut t)) = self.storage.get_task(task_id) {
                t.status = "正在停止".into();
                t.countdown = "等待当前请求结束".into();
                t.updated_at = now_str();
                let _ = self.storage.update_task(&t);
                self.emit(SseEvent::TaskUpdated(Box::new(t)));
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub fn stop_all(&self) -> usize {
        let tokens: Vec<(String, CancellationToken)> = self
            .running
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let count = tokens.len();
        for (id, tok) in tokens {
            tok.cancel();
            if let Ok(Some(mut t)) = self.storage.get_task(&id) {
                t.status = "正在停止".into();
                t.countdown = "等待当前请求结束".into();
                t.updated_at = now_str();
                let _ = self.storage.update_task(&t);
                self.emit(SseEvent::TaskUpdated(Box::new(t)));
            }
        }
        count
    }

    pub fn delete_task(&self, task_id: &str) -> AppResult<()> {
        if self.is_running(task_id) {
            return Err(AppError::conflict("请先停止运行中的任务后再删除"));
        }
        self.storage.delete_task(task_id)?;
        self.emit(SseEvent::TaskDeleted {
            id: task_id.to_string(),
        });
        Ok(())
    }

    pub fn rename_task(&self, task_id: &str, name: &str) -> AppResult<TaskRecord> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(AppError::bad_request("请输入任务名称"));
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
                match it.state.as_str() {
                    "成功" | "可用" | "正常" => {
                        processed += 1;
                        succeeded += 1;
                    }
                    "跳过" | "待审核" => {
                        processed += 1;
                        skipped += 1;
                    }
                    "失败" | "结果未知" | "未完成" | "未通过" | "登录失效" | "双向受限"
                    | "永久受限" | "检测失败" | "连接失败" | "连接超时" => {
                        processed += 1;
                        failed += 1;
                    }
                    _ => {}
                }
            }
            task.processed = processed;
            task.succeeded = succeeded;
            task.failed = failed;
            task.skipped = skipped;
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
        self.remove_running(&task.id);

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
    }

    /// Delete all terminal finished tasks (`已完成` / `已停止`), preserving running and recoverable tasks.
    pub fn purge_finished_tasks(&self) -> AppResult<usize> {
        let protected = self.running_ids();
        let deleted = self.storage.delete_finished_tasks(&protected)?;
        let count = deleted.len();
        for id in deleted {
            self.emit(SseEvent::TaskDeleted { id });
        }
        Ok(count)
    }
}
