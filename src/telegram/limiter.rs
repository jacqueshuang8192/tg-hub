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
        let mut st = self.inner.lock().unwrap();
        let now = Instant::now();
        // Prune expired wait entries to keep memory bounded in 7x24 operation
        if st.account_until.len() > 64 {
            st.account_until.retain(|_, until| *until > now);
        }
        if st.target_until.len() > 256 {
            st.target_until.retain(|_, until| *until > now);
        }
        match kind {
            WaitKind::FloodWait(secs) => {
                let until = now + Duration::from_secs(secs);
                let cur = st
                    .account_until
                    .entry(account_id.to_string())
                    .or_insert(until);
                if until > *cur {
                    *cur = until;
                }
            }
            WaitKind::SlowModeWait(secs) => {
                let until = now + Duration::from_secs(secs);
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
        let mut st = self.inner.lock().unwrap();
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
        let mut st = self.inner.lock().unwrap();
        st.busy_accounts.remove(account_id);
    }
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
    let deadline = Instant::now() + Duration::from_secs(seconds);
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
            _ = cancel.cancelled() => return false,
            _ = tokio::time::sleep(step) => {}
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
    mut report_wait: R,
    mut op: F,
) -> Result<T, WaitOutcome>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, InvocationError>>,
    R: FnMut(&str, u64),
{
    loop {
        if cancel.is_cancelled() {
            return Err(WaitOutcome::Stopped);
        }
        match limiter.try_acquire(account_id, target_key) {
            Ok(()) => {
                let _guard = AccountSlotGuard {
                    limiter,
                    account_id: account_id.to_string(),
                };
                report_wait("执行中", 0);
                // 为单次发送/操作 RPC 设置 60 秒超时，防止死代理半开连接永久占用账号槽位引发跨任务死锁；
                // 超时映射为 Io(TimedOut)，上层会归类为「结果未知」停止而不盲目重发。
                let rpc_res = match tokio::time::timeout(Duration::from_secs(60), op()).await {
                    Ok(res) => res,
                    Err(_) => Err(InvocationError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Telegram 请求超过 60 秒未返回",
                    ))),
                };
                match rpc_res {
                    Ok(v) => return Ok(v),
                    Err(e) => {
                        if let Some(wait_kind) = extract_wait_error(&e) {
                            limiter.defer(account_id, target_key, wait_kind);
                            drop(_guard);
                            let (label, secs) = match wait_kind {
                                WaitKind::FloodWait(s) => ("限流等待", s),
                                WaitKind::SlowModeWait(s) => ("慢速等待", s),
                            };
                            if !sleep_with_countdown(secs, cancel, |rem| {
                                report_wait(label, rem);
                            })
                            .await
                            {
                                return Err(WaitOutcome::Stopped);
                            }
                            continue;
                        }
                        return Err(WaitOutcome::Error(e));
                    }
                }
            }
            Err((reason, secs)) => {
                report_wait(reason, secs);
                tokio::select! {
                    _ = cancel.cancelled() => return Err(WaitOutcome::Stopped),
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    }
}

pub enum WaitOutcome {
    Stopped,
    Error(InvocationError),
}
