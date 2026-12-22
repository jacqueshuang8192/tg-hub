//! 跨任务单账号共享限流协调器 [`BroadcastLimiter`] 与可取消倒计时器。
//!
//! - 按 `account_id` 维度协调多任务并发发信时的冷却时间（含 `FloodWait` 退避），防止同号并发撞限流；
//! - 自动裁剪已过期的冷却记录，避免长期运行后内存缓增。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use grammers_mtsender::InvocationError;
use tokio_util::sync::CancellationToken;

use crate::error::{WaitKind, extract_wait_error};

/// Coordinates per-account exclusive request execution and server-mandated FloodWait / SlowModeWait
/// deferrals across concurrent tasks (mirrors original `broadcast_wait.BroadcastLimiter`).
#[derive(Default)]
pub struct BroadcastLimiter {
    inner: Mutex<LimiterState>,
}

#[derive(Default)]
struct LimiterState {
    busy_accounts: HashSet<String>,
    account_until: HashMap<String, Instant>,
    target_until: HashMap<(String, String), Instant>,
}

impl BroadcastLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a server-mandated deferral (FloodWait applies to account; SlowModeWait applies to account+target).
    pub fn defer(&self, account_id: &str, target_key: &str, kind: WaitKind) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        // Prune expired wait entries to keep memory bounded in 7x24 operation
        if st.account_until.len() > 64 {
            st.account_until.retain(|_, until| *until > now);
        }
        if st.target_until.len() > 256 {
            st.target_until.retain(|_, until| *until > now);
        }
        // 上限 7 天防止异常超大秒数触发 Instant::add 溢出 panic
        const MAX_WAIT_SECS: u64 = 7 * 86_400;
        match kind {
            WaitKind::FloodWait(secs) => {
                let Some(until) = now.checked_add(Duration::from_secs(secs.min(MAX_WAIT_SECS)))
                else {
                    return;
                };
                let cur = st
                    .account_until
                    .entry(account_id.to_string())
                    .or_insert(until);
                if until > *cur {
                    *cur = until;
                }
            }
            WaitKind::SlowModeWait(secs) => {
                let Some(until) = now.checked_add(Duration::from_secs(secs.min(MAX_WAIT_SECS)))
                else {
                    return;
                };
                let cur = st
                    .target_until
                    .entry((account_id.to_string(), target_key.to_string()))
                    .or_insert(until);
                if until > *cur {
                    *cur = until;
                }
            }
        }
    }

    /// Try to acquire exclusive slot for `account_id` + `target_key`.
    /// Returns `Ok(())` if acquired, or `Err((reason, wait_secs))` if caller must wait.
    pub fn try_acquire(&self, account_id: &str, target_key: &str) -> Result<(), (&'static str, u64)> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(&until) = st.account_until.get(account_id) {
            if until > now {
                let rem = (until - now).as_secs_f64().ceil() as u64;
                return Err(("限流等待", rem.max(1)));
            }
            st.account_until.remove(account_id);
        }
        let target_k = (account_id.to_string(), target_key.to_string());
        if let Some(&until) = st.target_until.get(&target_k) {
            if until > now {
                let rem = (until - now).as_secs_f64().ceil() as u64;
                return Err(("慢速等待", rem.max(1)));
            }
            st.target_until.remove(&target_k);
        }
        if st.busy_accounts.contains(account_id) {
            return Err(("等待账号", 1));
        }
        st.busy_accounts.insert(account_id.to_string());
        Ok(())
    }

    pub fn release(&self, account_id: &str) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.busy_accounts.remove(account_id);
    }

    /// 查询指定账号全局 `FloodWait` 剩余冷却秒数（`0` 表示无账号级限流冷却）。
    pub fn flood_remaining_secs(&self, account_id: &str) -> u64 {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(&until) = st.account_until.get(account_id) {
            if until > now {
                return (until - now).as_secs_f64().ceil() as u64;
            }
            st.account_until.remove(account_id);
        }
        0
    }

    /// 查询指定 `(account_id, target_key)` 剩余慢速模式冷却秒数（`0` 表示冷却已结束）。
    pub fn slowmode_remaining_secs(&self, account_id: &str, target_key: &str) -> u64 {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let key = (account_id.to_string(), target_key.to_string());
        if let Some(&until) = st.target_until.get(&key) {
            if until > now {
                return (until - now).as_secs_f64().ceil() as u64;
            }
            st.target_until.remove(&key);
        }
        0
    }
}

/// 计算距离本地次日 `00:00:00` 剩余的秒数（至少 1 秒），用于 7×24 监控任务日配额满后自动跨日休眠恢复。
pub fn seconds_until_next_midnight(now_time: chrono::NaiveTime) -> u64 {
    use chrono::Timelike;
    let passed = now_time.num_seconds_from_midnight() as u64;
    86_400u64.saturating_sub(passed).max(1)
}

pub struct AccountSlotGuard<'a> {
    limiter: &'a BroadcastLimiter,
    account_id: String,
}

impl<'a> Drop for AccountSlotGuard<'a> {
    fn drop(&mut self) {
        self.limiter.release(&self.account_id);
    }
}

/// Pick an actual sleep duration with optional random jitter `[min, max]`.
pub fn pick_interval(min: u64, max: Option<u64>) -> u64 {
    use rand::Rng;
    match max {
        Some(hi) if hi > min => rand::rng().random_range(min..=hi),
        _ => min,
    }
}

/// Interruptible countdown sleep reporting remaining seconds each second.
pub async fn sleep_with_countdown<F>(
    seconds: u64,
    cancel: &CancellationToken,
    mut on_tick: F,
) -> bool
where
    F: FnMut(u64),
{
    if seconds == 0 {
        return true;
    }
    const MAX_SLEEP_SECS: u64 = 7 * 86_400;
    let clamped = seconds.min(MAX_SLEEP_SECS);
    let Some(deadline) = Instant::now().checked_add(Duration::from_secs(clamped)) else {
        return true;
    };
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            on_tick(0);
            return true;
        }
        let rem = (deadline - now).as_secs_f64().ceil() as u64;
        on_tick(rem);
        let step = (deadline - now).min(Duration::from_secs(1));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return false,
            _ = tokio::time::sleep(step) => {}
        }
    }
}

/// 带长等待自动延后策略的 Telegram RPC 执行器：
/// - 跨任务共享单账号槽位与 `FloodWait` / `SlowModeWait` 冷却记录；
/// - 若遇到超过 `max_inline_flood_secs` 的 `FloodWait`，记录冷却并立即返回 [`PolicyWaitOutcome::FloodDeferred`] 供上层切号接力；
/// - 若遇到超过 `max_inline_slowmode_secs` 的 `SlowModeWait`，记录冷却并立即返回 [`PolicyWaitOutcome::SlowModeDeferred`]，避免单个慢速群阻塞整号队列；
/// - 对未超阈值的短暂等待自动原地倒计时并重试，绝不盲目重试结果未知的网络异常。
#[allow(clippy::too_many_arguments)]
pub async fn request_with_wait_policy<T, F, Fut, R>(
    limiter: &BroadcastLimiter,
    account_id: &str,
    target_key: &str,
    max_inline_flood_secs: Option<u64>,
    max_inline_slowmode_secs: Option<u64>,
    cancel: &CancellationToken,
    mut report_wait: R,
    mut op: F,
) -> Result<T, PolicyWaitOutcome>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, InvocationError>>,
    R: FnMut(&str, u64),
{
    loop {
        if cancel.is_cancelled() {
            return Err(PolicyWaitOutcome::Stopped);
        }
        match limiter.try_acquire(account_id, target_key) {
            Ok(()) => {
                let _guard = AccountSlotGuard {
                    limiter,
                    account_id: account_id.to_string(),
                };
                report_wait("执行中", 0);
                // 为单次发送/操作 RPC 设置 60 秒超时并实时响应 cancel 取消令牌：
                // 防止死代理半开连接永久占用账号槽位或拖垮停机 10 秒优雅退出窗口。
                let rpc_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(PolicyWaitOutcome::Stopped),
                    r = tokio::time::timeout(Duration::from_secs(60), op()) => match r {
                        Ok(res) => res,
                        Err(_) => Err(InvocationError::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "Telegram 请求超过 60 秒未返回",
                        ))),
                    },
                };
                match rpc_res {
                    Ok(v) => return Ok(v),
                    Err(e) => {
                        if let Some(wait_kind) = extract_wait_error(&e) {
                            limiter.defer(account_id, target_key, wait_kind);
                            drop(_guard);
                            match wait_kind {
                                WaitKind::FloodWait(s) => {
                                    if max_inline_flood_secs.is_some_and(|cap| s > cap) {
                                        return Err(PolicyWaitOutcome::FloodDeferred(s));
                                    }
                                    if !sleep_with_countdown(s, cancel, |rem| {
                                        report_wait("限流等待", rem);
                                    })
                                    .await
                                    {
                                        return Err(PolicyWaitOutcome::Stopped);
                                    }
                                    continue;
                                }
                                WaitKind::SlowModeWait(s) => {
                                    if max_inline_slowmode_secs.is_some_and(|cap| s > cap) {
                                        return Err(PolicyWaitOutcome::SlowModeDeferred(s));
                                    }
                                    if !sleep_with_countdown(s, cancel, |rem| {
                                        report_wait("慢速等待", rem);
                                    })
                                    .await
                                    {
                                        return Err(PolicyWaitOutcome::Stopped);
                                    }
                                    continue;
                                }
                            }
                        }
                        return Err(PolicyWaitOutcome::Error(e));
                    }
                }
            }
            Err((reason, secs)) => {
                if reason == "限流等待" && max_inline_flood_secs.is_some_and(|cap| secs > cap) {
                    return Err(PolicyWaitOutcome::FloodDeferred(secs));
                }
                if reason == "慢速等待" && max_inline_slowmode_secs.is_some_and(|cap| secs > cap) {
                    return Err(PolicyWaitOutcome::SlowModeDeferred(secs));
                }
                report_wait(reason, secs);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(PolicyWaitOutcome::Stopped),
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    }
}

/// Execute a Telegram API call honoring FloodWait / SlowModeWait across tasks,
/// retrying ONLY explicit server-rejected waits (never retrying uncertain network errors).
pub async fn request_with_wait<T, F, Fut, R>(
    limiter: &BroadcastLimiter,
    account_id: &str,
    target_key: &str,
    cancel: &CancellationToken,
    report_wait: R,
    op: F,
) -> Result<T, WaitOutcome>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, InvocationError>>,
    R: FnMut(&str, u64),
{
    match request_with_wait_policy(
        limiter,
        account_id,
        target_key,
        None,
        None,
        cancel,
        report_wait,
        op,
    )
    .await
    {
        Ok(v) => Ok(v),
        Err(PolicyWaitOutcome::Error(e)) => Err(WaitOutcome::Error(e)),
        Err(_) => Err(WaitOutcome::Stopped),
    }
}

pub enum WaitOutcome {
    Stopped,
    Error(InvocationError),
}

pub enum PolicyWaitOutcome {
    Stopped,
    FloodDeferred(u64),
    SlowModeDeferred(u64),
    Error(InvocationError),
}
