//! 账号历史消息查看、在线回复/发图与流式媒体缓存代理模块。
//!
//! - [`HistoryClientPool`] 按账号缓存长连接客户端，支持空闲主动回收与任务启动前主动让出连接；
//! - 媒体下载采用「按 `cache_key` 并发去重锁 + `.tmp` 原子重命名落盘」，彻底避免视频 `<video>` 并发 `Range` 请求写坏缓存；
//! - 支持按对话类型、关键字与时间区间筛选历史消息，以及一键导出 TXT / JSON。

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncSeekExt};

use chrono::{DateTime, Local};
use grammers_client::Client;
use grammers_client::media::Media;
use grammers_client::message::{InputMessage, Message};
use grammers_client::peer::{Dialog, Peer};
use grammers_session::types::{PeerAuth, PeerId, PeerKind, PeerRef};
use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::error::{
    AppError, AppResult, is_account_frozen_error, is_auth_invalid_error, safe_invocation_error,
};
use crate::models::{AccountRecord, AppSettings};
use crate::telegram::client::ManagedClient;
use crate::telegram::group_ops::{channel_can_post, chat_can_post};

/// 历史消息连接池允许同时驻留的最大账号长连接数（超出时按 LRU 淘汰最久未用连接）。
const MAX_CACHED_HISTORY_CLIENTS: usize = 24;
/// 单账号内存 `PeerRef` 缓存上限，超出时增量淘汰最旧冗余键而非整表清空。
const MAX_CACHED_PEER_REFS: usize = 2000;

/// 增量合并 `PeerRef` 缓存并严格控制上限在 `max_entries` 以内，避免整表清空导致当前打开会话失配。
pub(crate) fn merge_bounded_peer_refs(
    cache: &mut HashMap<i64, PeerRef>,
    incoming: HashMap<i64, PeerRef>,
    max_entries: usize,
) {
    let cap = max_entries.max(1);
    if incoming.len() >= cap {
        cache.clear();
        for (k, v) in incoming.into_iter().take(cap) {
            cache.insert(k, v);
        }
        return;
    }
    let new_keys = incoming
        .keys()
        .filter(|k| !cache.contains_key(*k))
        .count();
    let total = cache.len().saturating_add(new_keys);
    if total > cap {
        let mut to_evict = total - cap;
        let evict_keys: Vec<i64> = cache
            .keys()
            .filter(|k| !incoming.contains_key(*k))
            .take(to_evict)
            .copied()
            .collect();
        for k in evict_keys {
            cache.remove(&k);
            to_evict = to_evict.saturating_sub(1);
            if to_evict == 0 {
                break;
            }
        }
    }
    cache.extend(incoming);
}

/// 进程级单号长连接托管条目：统一由聊天收件箱与所有后台任务共享复用同一条 MTProto TCP 连接，
/// 彻底杜绝跨任务 / 聚合收件箱并发打开第二条同 `auth_key` 连接引发的 `AUTH_KEY_DUPLICATED` 杀号风险。
struct CachedHistoryClient {
    managed: Arc<ManagedClient>,
    signature: String,
    peer_refs: HashMap<i64, PeerRef>,
    /// 当前持有此连接的后台任务活跃租约计数（> 0 时绝不被 LRU 或空闲回收驱逐）
    active_leases: Arc<AtomicUsize>,
    /// 距离连接池 `epoch` 的最近使用毫秒数（无锁原子更新，支持 Drop 时同步刷新）
    last_used_ms: Arc<AtomicU64>,
}

/// 后台任务持有的账号长连接 RAII 租约：离开作用域时无锁归还引用计数并刷新活跃时间戳。
pub struct AccountSessionLease {
    account_id: String,
    managed: Arc<ManagedClient>,
    active_leases: Arc<AtomicUsize>,
    last_used_ms: Arc<AtomicU64>,
    epoch: Instant,
    pool: Arc<HistoryClientPool>,
}

impl AccountSessionLease {
    pub fn client(&self) -> &Client {
        &self.managed.client
    }

    #[allow(dead_code)]
    pub fn managed(&self) -> &Arc<ManagedClient> {
        &self.managed
    }

    /// 当检测到认证失效/封禁/底层连接损坏时，仅当连接池中仍是本租约指向的同一条连接实例时才驱逐，
    /// 避免滞后的旧租约误踢已重新建立的健康新会话。
    pub async fn invalidate(&self) {
        self.pool
            .force_evict_if_same(&self.account_id, &self.managed)
            .await;
    }
}

impl Drop for AccountSessionLease {
    fn drop(&mut self) {
        self.last_used_ms.store(
            self.epoch.elapsed().as_millis() as u64,
            Ordering::Release,
        );
        self.active_leases.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 进程级统一 MTProto 会话协调池（兼顾历史消息/聚合收件箱与全量后台任务）。
///
/// 核心防护：
/// 1. 按 `account_id` 细粒度异步建连互斥锁（`connect_locks`），确保同一账号同一时刻仅建立一条 MTProto 连接；
/// 2. 跨模块复用同一 `Arc<ManagedClient>`（`grammers::Client` 支持单连接多路复用 RPC），从根源消除 `AUTH_KEY_DUPLICATED`；
/// 3. 活跃租约（`active_leases > 0`）受保护不被 LRU/空闲淘汰；无租约空闲超过 180s 后自动回收释放套接字与代理桥接。
struct PoolState {
    map: HashMap<String, CachedHistoryClient>,
    clear_gen: u64,
    evict_gen: HashMap<String, u64>,
}

pub struct HistoryClientPool {
    epoch: Instant,
    inner: Mutex<PoolState>,
    connect_locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl Default for HistoryClientPool {
    fn default() -> Self {
        Self::new()
    }
}

/// 生成账号连接池复用签名：按账号实际连接模式精确隔离签名维度：
/// - `Direct`：仅绑定账号指纹，修改全局代理不会误踢直连号或阻塞其运行中任务；
/// - `Proxy`：绑定账号指纹与该账号专属代理配置，修改全局代理不会影响独立代理号；
/// - `Global`：绑定账号指纹与全局代理全部关键参数（含协议类型与认证账密），全局代理变更时平滑重建。
pub(crate) fn history_connection_signature(
    account: &AccountRecord,
    settings: &AppSettings,
) -> String {
    match account.connection.mode {
        crate::models::ConnectionMode::Direct => format!("{}:direct", account.fingerprint),
        crate::models::ConnectionMode::Proxy => format!(
            "{}:proxy:{}",
            account.fingerprint,
            serde_json::to_string(&account.connection).unwrap_or_default()
        ),
        crate::models::ConnectionMode::Global => {
            if settings.proxy_mode != "proxy" {
                format!("{}:global:direct", account.fingerprint)
            } else {
                format!(
                    "{}:global:proxy:{:?}:{}:{}:{}:{}",
                    account.fingerprint,
                    settings.proxy_type,
                    settings.proxy_host,
                    settings.proxy_port,
                    settings.proxy_user,
                    settings.proxy_pass,
                )
            }
        }
    }
}

impl HistoryClientPool {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            inner: Mutex::new(PoolState {
                map: HashMap::new(),
                clear_gen: 0,
                evict_gen: HashMap::new(),
            }),
            connect_locks: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn entry_idle_ms(&self, entry: &CachedHistoryClient) -> u64 {
        self.now_ms()
            .saturating_sub(entry.last_used_ms.load(Ordering::Acquire))
    }

    /// 检查缓存连接是否仍在使用中：除后台任务 RAII 租约外，还检查 `Arc::strong_count > 1`，
    /// 彻底杜绝 HTTP 接口（拉历史/下媒体/收件箱）通过 `get_or_connect` 持有活跃连接时被 LRU/超时/重连逐出引发 `AUTH_KEY_DUPLICATED`。
    fn is_entry_busy(entry: &CachedHistoryClient) -> bool {
        entry.active_leases.load(Ordering::Acquire) > 0 || Arc::strong_count(&entry.managed) > 1
    }

    /// 检查指定账号当前是否正被后台任务或活跃请求持有连接。
    #[allow(dead_code)]
    pub async fn is_account_active(&self, account_id: &str) -> bool {
        let st = self.inner.lock().await;
        st.map.get(account_id).map(Self::is_entry_busy).unwrap_or(false)
    }

    /// 返回当前连接池实时水位：`(已缓存长连接数, 活跃任务租约总数)`，供监控指标接口采集。
    pub async fn pool_stats(&self) -> (usize, usize) {
        let st = self.inner.lock().await;
        let cached = st.map.len();
        let leases: usize = st
            .map
            .values()
            .map(|e| e.active_leases.load(Ordering::Acquire))
            .sum();
        (cached, leases)
    }

    /// 脱离互斥锁后立即主动断开被逐出的旧连接套接字，确保新连接拨号前旧会话已关闭，防止 `AUTH_KEY_DUPLICATED`。
    fn disconnect_evicted(evicted: Vec<CachedHistoryClient>) {
        for e in evicted {
            e.managed.client.disconnect();
        }
    }

    /// 获取或创建指定账号的建连互斥锁，确保同一账号同一时刻仅允许一次并发建连握手。
    fn account_connect_lock(&self, account_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.connect_locks.lock().unwrap_or_else(|e| e.into_inner());
        // 清理已无人持有的陈旧锁键，避免账号长期删增后哈希表膨胀
        if locks.len() > 128 {
            locks.retain(|_, v| Arc::strong_count(v) > 1);
        }
        Arc::clone(
            locks
                .entry(account_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// 内部共享建连/复用核心：返回 `(managed, leases_counter, last_used_ms_counter)`。
    /// 当 `take_lease == true` 时在持锁状态下原子递增 `active_leases`，避免与回收/驱逐产生竞态。
    async fn acquire_internal(
        &self,
        account: &AccountRecord,
        settings: &AppSettings,
        take_lease: bool,
    ) -> AppResult<(Arc<ManagedClient>, Arc<AtomicUsize>, Arc<AtomicU64>)> {
        let sig = history_connection_signature(account, settings);
        const IDLE_TTL_MS: u64 = 180_000;

        // 快速路径：命中存活且未过期缓存直接复用同一条 MTProto 连接（若底层 runner 已退出则自动驱逐重连）
        {
            let mut evicted = Vec::new();
            let hit = {
                let mut st = self.inner.lock().await;
                let now_ms = self.now_ms();
                let stale_keys: Vec<String> = st
                    .map
                    .iter()
                    .filter(|(_, v)| {
                        !(v.managed.is_alive()
                            && (Self::is_entry_busy(v)
                                || now_ms.saturating_sub(v.last_used_ms.load(Ordering::Acquire))
                                    < IDLE_TTL_MS))
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in stale_keys {
                    if let Some(old) = st.map.remove(&k) {
                        evicted.push(old);
                    }
                }
                if let Some(entry) = st.map.get(&account.id) {
                    if entry.signature == sig {
                        entry.last_used_ms.store(now_ms, Ordering::Release);
                        if take_lease {
                            entry.active_leases.fetch_add(1, Ordering::AcqRel);
                        }
                        Some(Ok((
                            Arc::clone(&entry.managed),
                            Arc::clone(&entry.active_leases),
                            Arc::clone(&entry.last_used_ms),
                        )))
                    } else if Self::is_entry_busy(entry) {
                        Some(Err(AppError::bad_request(
                            "该账号正由运行中的任务或聊天请求持有连接（代理/配置已变更），请稍后再试",
                        )))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            Self::disconnect_evicted(evicted);
            if let Some(res) = hit {
                return res;
            }
        }

        // 慢速路径：按账号加异步锁并做二次检查，彻底杜绝并发重复握手引发 AUTH_KEY_DUPLICATED
        let acc_lock = self.account_connect_lock(&account.id);
        let _connect_guard = acc_lock.lock().await;

        // 在同一次 inner 互斥锁内原子完成二次命中复检、旧连接摘除，并记录世代快照（防止握手期间 force_evict / clear_all 产生僵尸连接）
        let (snap_clear_gen, snap_evict_gen) = {
            let mut removed_old: Vec<CachedHistoryClient> = Vec::new();
            let check_res = {
                let mut st = self.inner.lock().await;
                let now_ms = self.now_ms();
                let mut should_remove_old = false;
                if let Some(entry) = st.map.get(&account.id) {
                    let fresh = entry.managed.is_alive()
                        && (Self::is_entry_busy(entry)
                            || now_ms.saturating_sub(entry.last_used_ms.load(Ordering::Acquire))
                                < IDLE_TTL_MS);
                    if fresh && entry.signature == sig {
                        entry.last_used_ms.store(now_ms, Ordering::Release);
                        if take_lease {
                            entry.active_leases.fetch_add(1, Ordering::AcqRel);
                        }
                        return Ok((
                            Arc::clone(&entry.managed),
                            Arc::clone(&entry.active_leases),
                            Arc::clone(&entry.last_used_ms),
                        ));
                    } else if entry.managed.is_alive() && Self::is_entry_busy(entry) {
                        return Err(AppError::bad_request(
                            "该账号正由运行中的任务或聊天请求持有连接（代理/配置已变更），请稍后再试",
                        ));
                    } else {
                        should_remove_old = true;
                    }
                }
                if should_remove_old {
                    if let Some(old) = st.map.remove(&account.id) {
                        removed_old.push(old);
                    }
                }
                (
                    st.clear_gen,
                    st.evict_gen.get(&account.id).copied().unwrap_or(0),
                )
            };
            Self::disconnect_evicted(removed_old);
            check_res
        };

        let managed = ManagedClient::connect_account(account, settings).await?;
        managed.ensure_authorized().await?;
        let arc = Arc::new(managed);
        let leases = Arc::new(AtomicUsize::new(if take_lease { 1 } else { 0 }));
        let last_used = Arc::new(AtomicU64::new(self.now_ms()));

        let mut evicted = Vec::new();
        let invalidated_during_handshake = {
            let mut st = self.inner.lock().await;
            let cur_evict_gen = st.evict_gen.get(&account.id).copied().unwrap_or(0);
            if st.clear_gen != snap_clear_gen || cur_evict_gen != snap_evict_gen {
                true
            } else {
                let now_ms = self.now_ms();
                let stale_keys: Vec<String> = st
                    .map
                    .iter()
                    .filter(|(_, v)| {
                        !(v.managed.is_alive()
                            && (Self::is_entry_busy(v)
                                || now_ms.saturating_sub(v.last_used_ms.load(Ordering::Acquire))
                                    < IDLE_TTL_MS))
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in stale_keys {
                    if let Some(old) = st.map.remove(&k) {
                        evicted.push(old);
                    }
                }
                // 仅淘汰空闲（无活跃租约且无外部 Arc 强引用）的最久未使用连接
                if !st.map.contains_key(&account.id) {
                    let idle_count = st.map.values().filter(|v| !Self::is_entry_busy(v)).count();
                    if idle_count >= MAX_CACHED_HISTORY_CLIENTS {
                        if let Some(oldest_key) = st
                            .map
                            .iter()
                            .filter(|(_, v)| !Self::is_entry_busy(v))
                            .min_by_key(|(_, v)| v.last_used_ms.load(Ordering::Acquire))
                            .map(|(k, _)| k.clone())
                        {
                            if let Some(old) = st.map.remove(&oldest_key) {
                                evicted.push(old);
                            }
                        }
                    }
                }
                if let Some(old) = st.map.insert(
                    account.id.clone(),
                    CachedHistoryClient {
                        managed: Arc::clone(&arc),
                        signature: sig,
                        peer_refs: HashMap::new(),
                        active_leases: Arc::clone(&leases),
                        last_used_ms: Arc::clone(&last_used),
                    },
                ) {
                    evicted.push(old);
                }
                false
            }
        };
        Self::disconnect_evicted(evicted);

        if invalidated_during_handshake {
            arc.client.disconnect();
            return Err(AppError::bad_request(
                "账号连接在握手期间已被重置、删除或服务正在关闭，请重试",
            ));
        }

        Ok((arc, leases, last_used))
    }

    /// 为后台任务或单次协议操作获取带 RAII 租约保护的共享账号连接（与历史页/收件箱共享单连接）。
    pub async fn acquire_task_session(
        self: &Arc<Self>,
        account: &AccountRecord,
        settings: &AppSettings,
    ) -> AppResult<AccountSessionLease> {
        let (managed, active_leases, last_used_ms) =
            self.acquire_internal(account, settings, true).await?;
        Ok(AccountSessionLease {
            account_id: account.id.clone(),
            managed,
            active_leases,
            last_used_ms,
            epoch: self.epoch,
            pool: Arc::clone(self),
        })
    }

    /// 获取可复用的账号长连接（供历史消息/聚合收件箱/在线回复调用；持有 `Arc` 期间同样受 `is_entry_busy` 保护免被逐出）。
    pub async fn get_or_connect(
        &self,
        account: &AccountRecord,
        settings: &AppSettings,
    ) -> AppResult<Arc<ManagedClient>> {
        let (managed, _, _) = self.acquire_internal(account, settings, false).await?;
        Ok(managed)
    }

    pub async fn save_peer_refs(&self, account_id: &str, refs: HashMap<i64, PeerRef>) {
        let mut st = self.inner.lock().await;
        if let Some(entry) = st.map.get_mut(account_id) {
            merge_bounded_peer_refs(&mut entry.peer_refs, refs, MAX_CACHED_PEER_REFS);
            entry.last_used_ms.store(self.now_ms(), Ordering::Release);
        }
    }

    /// Resolve an exact `PeerRef`: prefers the untouched server-cached `PeerRef` from dialogs
    /// (immune to any JS precision issues), falling back to lossless string-parsed `access_hash`.
    pub async fn resolve_peer_ref(
        &self,
        account_id: &str,
        dialog_id: i64,
        access_hash: Option<i64>,
    ) -> AppResult<PeerRef> {
        {
            let st = self.inner.lock().await;
            if let Some(entry) = st.map.get(account_id) {
                entry.last_used_ms.store(self.now_ms(), Ordering::Release);
                if let Some(&pref) = entry.peer_refs.get(&dialog_id) {
                    return Ok(pref);
                }
            }
        }
        build_peer_ref(dialog_id, access_hash)
    }

    /// 安全逐出空闲或已断线的连接（若该账号当前有活跃且存活的后台任务租约或请求强引用则保留，防止误拆正在运行的共享连接并触发 `AUTH_KEY_DUPLICATED`）。
    /// 返回 `true` 表示连接已逐出或本就不在池中；返回 `false` 表示该账号正由存活连接持有而被保护保留。
    pub async fn evict(&self, account_id: &str) -> bool {
        let mut evicted_flag = true;
        let mut removed = Vec::new();
        {
            let mut st = self.inner.lock().await;
            if let Some(entry) = st.map.get(account_id) {
                if !Self::is_entry_busy(entry) || !entry.managed.is_alive() {
                    if let Some(old) = st.map.remove(account_id) {
                        removed.push(old);
                    }
                } else {
                    evicted_flag = false;
                }
            }
        }
        Self::disconnect_evicted(removed);
        if evicted_flag {
            let mut locks = self.connect_locks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(l) = locks.get(account_id) {
                if Arc::strong_count(l) == 1 {
                    locks.remove(account_id);
                }
            }
        }
        evicted_flag
    }

    /// 强制驱逐指定账号连接并递增账号世代（用于手动重连、删除账号、代理变更或检测到登录失效/连接损坏），
    /// 主动断开旧连接并阻止同期间进行中的握手把僵尸连接插回池中。
    pub async fn force_evict(&self, account_id: &str) {
        let removed = {
            let mut st = self.inner.lock().await;
            let epoch_gen = st.evict_gen.entry(account_id.to_string()).or_insert(0);
            *epoch_gen = epoch_gen.wrapping_add(1);
            if st.evict_gen.len() > 2048 {
                let live_keys: std::collections::HashSet<String> =
                    st.map.keys().cloned().collect();
                st.evict_gen
                    .retain(|k, _| k == account_id || live_keys.contains(k));
            }
            st.map.remove(account_id)
        };
        if let Some(old) = removed {
            old.managed.client.disconnect();
        }
        let mut locks = self.connect_locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = locks.get(account_id) {
            if Arc::strong_count(l) == 1 {
                locks.remove(account_id);
            }
        }
    }

    /// 仅当连接池当前槽位仍指向 `managed` 同一连接实例时才执行驱逐，防止滞后旧租约误伤刚重建的健康连接。
    pub async fn force_evict_if_same(&self, account_id: &str, managed: &Arc<ManagedClient>) {
        let removed = {
            let mut st = self.inner.lock().await;
            if st
                .map
                .get(account_id)
                .is_some_and(|entry| Arc::ptr_eq(&entry.managed, managed))
            {
                st.map.remove(account_id)
            } else {
                None
            }
        };
        if let Some(old) = removed {
            old.managed.client.disconnect();
            let mut locks = self.connect_locks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(l) = locks.get(account_id) {
                if Arc::strong_count(l) == 1 {
                    locks.remove(account_id);
                }
            }
        }
    }

    /// 主动回收超时未使用的空闲连接、底层已退出僵尸连接及无人持有的锁键，防止 MTProto 套接字与 HTTP 代理桥接滞留（存活且受租约或活跃请求保护的连接不会被淘汰）。
    pub async fn evict_idle(&self, max_idle: Duration) -> usize {
        let max_ms = max_idle.as_millis() as u64;
        let evicted: Vec<CachedHistoryClient> = {
            let mut st = self.inner.lock().await;
            let stale_keys: Vec<String> = st
                .map
                .iter()
                .filter(|(_, v)| {
                    !(v.managed.is_alive()
                        && (Self::is_entry_busy(v) || self.entry_idle_ms(v) < max_ms))
                })
                .map(|(k, _)| k.clone())
                .collect();
            stale_keys
                .into_iter()
                .filter_map(|k| st.map.remove(&k))
                .collect()
        };
        let removed = evicted.len();
        Self::disconnect_evicted(evicted);
        let mut locks = self.connect_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, v| Arc::strong_count(v) > 1);
        removed
    }

    pub async fn clear_all(&self) {
        let drained: Vec<CachedHistoryClient> = {
            let mut st = self.inner.lock().await;
            st.clear_gen = st.clear_gen.wrapping_add(1);
            st.evict_gen.clear();
            st.map.drain().map(|(_, v)| v).collect()
        };
        Self::disconnect_evicted(drained);
        let mut locks = self.connect_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, v| Arc::strong_count(v) > 1);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialogSummary {
    pub dialog_id: i64,
    /// Decimal string to preserve full 64-bit i64 precision across JavaScript JSON.
    pub access_hash: Option<String>,
    /// "private" | "group" | "channel" | "bot"
    pub dialog_type: String,
    pub peer_kind: String,
    pub title: String,
    pub username: String,
    pub phone: String,
    pub is_bot: bool,
    pub is_official: bool,
    pub is_self: bool,
    pub unread_count: i32,
    pub pinned: bool,
    pub archived: bool,
    pub can_send: bool,
    pub last_message_id: i32,
    pub last_message_text: String,
    pub last_message_time: String,
    pub last_message_ts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessageReaction {
    pub emoji: String,
    pub count: i32,
    pub chosen: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessageItem {
    pub id: i32,
    pub date_ts: i64,
    pub date: String,
    pub outgoing: bool,
    pub sender_id: Option<i64>,
    pub sender_name: String,
    pub sender_username: String,
    pub text: String,
    pub media_type: String,
    pub media_label: String,
    pub media_filename: String,
    pub has_image_preview: bool,
    pub has_video_preview: bool,
    pub has_audio_preview: bool,
    pub has_downloadable_media: bool,
    pub reply_to_id: Option<i32>,
    pub forwarded_from: String,
    pub edited: bool,
    pub views: Option<i32>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub reactions: Vec<ChatMessageReaction>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessagesPage {
    pub messages: Vec<ChatMessageItem>,
    pub oldest_id: Option<i32>,
    pub newest_id: Option<i32>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Default)]
pub struct HistoryQuery {
    pub limit: usize,
    pub offset_id: i32,
    /// Only return messages strictly newer than `min_id` (used for lightweight live polling)
    pub min_id: i32,
    pub query: Option<String>,
    pub date_from: Option<i64>,
    pub date_to: Option<i64>,
}

pub fn parse_access_hash_str(raw: &Option<String>) -> Option<i64> {
    raw.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<i64>().ok())
}

pub fn build_peer_ref(dialog_id: i64, access_hash: Option<i64>) -> AppResult<PeerRef> {
    let id = PeerId::from_bot_api_dialog_id(dialog_id)
        .ok_or_else(|| AppError::bad_request("无效的对话 ID"))?;
    if id.kind() == PeerKind::Channel && access_hash.is_none() {
        return Err(AppError::bad_request(
            "超级群/频道缺少访问凭据（access_hash），请先刷新对话列表后重试",
        ));
    }
    let auth = access_hash
        .map(PeerAuth::from_hash)
        .unwrap_or_else(PeerAuth::default);
    Ok(PeerRef { id, auth })
}

fn format_unix_ts(ts: i64) -> String {
    DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

fn format_bytes_human(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

struct MediaMetaInfo {
    media_type: String,
    media_label: String,
    media_filename: String,
    has_image_preview: bool,
    has_video_preview: bool,
    has_audio_preview: bool,
    has_downloadable_media: bool,
}

fn describe_media(media: Option<Media>) -> MediaMetaInfo {
    match media {
        None => MediaMetaInfo {
            media_type: String::new(),
            media_label: String::new(),
            media_filename: String::new(),
            has_image_preview: false,
            has_video_preview: false,
            has_audio_preview: false,
            has_downloadable_media: false,
        },
        Some(Media::Photo(_)) => MediaMetaInfo {
            media_type: "photo".into(),
            media_label: "[图片]".into(),
            media_filename: "photo.jpg".into(),
            has_image_preview: true,
            has_video_preview: false,
            has_audio_preview: false,
            has_downloadable_media: true,
        },
        Some(Media::Sticker(s)) => {
            let em = s.emoji().trim();
            let mime = s.document.mime_type().unwrap_or("image/webp");
            let is_static_img = !s.is_animated() && mime.starts_with("image/");
            let is_video = mime.starts_with("video/");
            let label = if em.is_empty() {
                "[贴纸]".into()
            } else {
                format!("[贴纸 {em}]")
            };
            MediaMetaInfo {
                media_type: "sticker".into(),
                media_label: label,
                media_filename: sanitize_upload_filename(
                    s.document.name().unwrap_or(""),
                    "sticker.webp",
                ),
                has_image_preview: is_static_img,
                has_video_preview: is_video,
                has_audio_preview: false,
                has_downloadable_media: true,
            }
        }
        Some(Media::Document(doc)) => {
            let mime = doc.mime_type().unwrap_or("");
            let is_img = mime.starts_with("image/");
            let is_vid = mime.starts_with("video/");
            let is_aud = mime.starts_with("audio/");
            let kind = if is_vid {
                ("video", "视频")
            } else if is_aud {
                ("audio", "语音/音频")
            } else if is_img {
                ("photo", "图片")
            } else {
                ("document", "文件")
            };
            let raw_name = doc.name().unwrap_or("").trim();
            let fallback_name = format!("{}.bin", kind.0);
            let safe_name = if raw_name.is_empty() {
                String::new()
            } else {
                sanitize_upload_filename(raw_name, &fallback_name)
            };
            let size_part = doc
                .size()
                .map(|sz| format!(" · {}", format_bytes_human(sz)))
                .unwrap_or_default();
            let label = if safe_name.is_empty() {
                format!("[{}{size_part}]", kind.1)
            } else {
                format!("[{}: {safe_name}{size_part}]", kind.1)
            };
            let within_stream_cap = doc.size().map(|sz| sz <= MAX_MEDIA_DOWNLOAD_BYTES).unwrap_or(true);
            MediaMetaInfo {
                media_type: kind.0.into(),
                media_label: label,
                media_filename: if safe_name.is_empty() {
                    fallback_name
                } else {
                    safe_name
                },
                has_image_preview: is_img && within_stream_cap,
                has_video_preview: is_vid && within_stream_cap,
                has_audio_preview: is_aud && within_stream_cap,
                has_downloadable_media: true,
            }
        }
        Some(Media::Contact(_)) => MediaMetaInfo {
            media_type: "contact".into(),
            media_label: "[名片]".into(),
            media_filename: String::new(),
            has_image_preview: false,
            has_video_preview: false,
            has_audio_preview: false,
            has_downloadable_media: false,
        },
        Some(Media::Poll(_)) => MediaMetaInfo {
            media_type: "poll".into(),
            media_label: "[投票]".into(),
            media_filename: String::new(),
            has_image_preview: false,
            has_video_preview: false,
            has_audio_preview: false,
            has_downloadable_media: false,
        },
        Some(Media::Geo(_)) | Some(Media::GeoLive(_)) => MediaMetaInfo {
            media_type: "geo".into(),
            media_label: "[位置]".into(),
            media_filename: String::new(),
            has_image_preview: false,
            has_video_preview: false,
            has_audio_preview: false,
            has_downloadable_media: false,
        },
        Some(Media::Venue(_)) => MediaMetaInfo {
            media_type: "geo".into(),
            media_label: "[地点]".into(),
            media_filename: String::new(),
            has_image_preview: false,
            has_video_preview: false,
            has_audio_preview: false,
            has_downloadable_media: false,
        },
        Some(Media::Dice(_)) => MediaMetaInfo {
            media_type: "dice".into(),
            media_label: "[动态表情]".into(),
            media_filename: String::new(),
            has_image_preview: false,
            has_video_preview: false,
            has_audio_preview: false,
            has_downloadable_media: false,
        },
        Some(Media::WebPage(_)) => MediaMetaInfo {
            media_type: "webpage".into(),
            media_label: "[网页预览]".into(),
            media_filename: String::new(),
            has_image_preview: false,
            has_video_preview: false,
            has_audio_preview: false,
            has_downloadable_media: false,
        },
        Some(_) => MediaMetaInfo {
            media_type: "media".into(),
            media_label: "[媒体消息]".into(),
            media_filename: String::new(),
            has_image_preview: false,
            has_video_preview: false,
            has_audio_preview: false,
            has_downloadable_media: false,
        },
    }
}

fn describe_service_action(action: &tl::enums::MessageAction) -> String {
    match action {
        tl::enums::MessageAction::ChatCreate(c) => format!("[创建了群组：{}]", c.title),
        tl::enums::MessageAction::ChatEditTitle(c) => format!("[修改群名称为：{}]", c.title),
        tl::enums::MessageAction::ChatEditPhoto(_) => "[更新了群头像]".into(),
        tl::enums::MessageAction::ChatDeletePhoto => "[移除了群头像]".into(),
        tl::enums::MessageAction::ChatAddUser(_) => "[邀请成员加入群组]".into(),
        tl::enums::MessageAction::ChatDeleteUser(_) => "[成员退出或被移出群组]".into(),
        tl::enums::MessageAction::ChatJoinedByLink(_) => "[通过邀请链接加入了群组]".into(),
        tl::enums::MessageAction::ChannelCreate(c) => format!("[创建了频道：{}]", c.title),
        tl::enums::MessageAction::PinMessage => "[置顶了一条消息]".into(),
        tl::enums::MessageAction::PhoneCall(_) => "[语音/视频通话]".into(),
        tl::enums::MessageAction::ContactSignUp => "[联系人加入了 Telegram]".into(),
        _ => "[系统通知消息]".into(),
    }
}

/// 从原始 TL `Message` 提取置顶标记与标准 Emoji 表态列表（供聚合收件箱气泡实时展示与切换）。
pub(crate) fn extract_message_pinned_and_reactions(
    raw: &tl::enums::Message,
) -> (bool, Vec<ChatMessageReaction>) {
    match raw {
        tl::enums::Message::Message(m) => {
            let mut out = Vec::new();
            if let Some(tl::enums::MessageReactions::Reactions(mr)) = &m.reactions {
                for rc in &mr.results {
                    let tl::enums::ReactionCount::Count(c) = rc;
                    if c.count <= 0 {
                        continue;
                    }
                    if let tl::enums::Reaction::Emoji(em) = &c.reaction {
                        if !em.emoticon.trim().is_empty() {
                            out.push(ChatMessageReaction {
                                emoji: em.emoticon.clone(),
                                count: c.count,
                                chosen: c.chosen_order.is_some(),
                            });
                        }
                    }
                }
            }
            (m.pinned, out)
        }
        _ => (false, Vec::new()),
    }
}

fn message_to_item(msg: &Message) -> ChatMessageItem {
    let ts = msg.date().as_second();
    let media_info = describe_media(msg.media());
    let mut text = msg.text().to_string();
    if text.is_empty() {
        if let Some(act) = msg.action() {
            text = describe_service_action(act);
        }
    }

    let sender_id = msg.sender_id().and_then(|p| p.bare_id());
    let (sender_name, sender_username) = match msg.sender() {
        Some(Peer::User(u)) => {
            let bare = u.id().bare_id().unwrap_or(0);
            let name = if bare == 777000 {
                "Telegram 官方通知".to_string()
            } else {
                let f = u.full_name();
                if f.trim().is_empty() {
                    format!("用户 {bare}")
                } else {
                    f
                }
            };
            (name, u.username().unwrap_or_default().to_string())
        }
        Some(Peer::Channel(c)) => (
            c.title().to_string(),
            c.username().unwrap_or_default().to_string(),
        ),
        Some(Peer::Group(g)) => (
            g.title().unwrap_or("群组").to_string(),
            g.username().unwrap_or_default().to_string(),
        ),
        Some(_) => ("频道/社区".to_string(), String::new()),
        None => {
            if msg.outgoing() {
                ("我".to_string(), String::new())
            } else if let Some(author) = msg.post_author() {
                (author.to_string(), String::new())
            } else if let Some(sid) = sender_id {
                if sid == 777000 {
                    ("Telegram 官方通知".to_string(), String::new())
                } else {
                    (format!("ID {sid}"), String::new())
                }
            } else {
                ("频道/系统".to_string(), String::new())
            }
        }
    };

    let forwarded_from = match msg.forward_header() {
        Some(tl::enums::MessageFwdHeader::Header(h)) => {
            if let Some(name) = h.from_name {
                name
            } else if let Some(post_auth) = h.post_author {
                post_auth
            } else if h.from_id.is_some() {
                "转发消息".to_string()
            } else {
                String::new()
            }
        }
        None => String::new(),
    };

    let (pinned, reactions) = extract_message_pinned_and_reactions(&msg.raw);

    ChatMessageItem {
        id: msg.id(),
        date_ts: ts,
        date: format_unix_ts(ts),
        outgoing: msg.outgoing(),
        sender_id,
        sender_name,
        sender_username,
        text,
        media_type: media_info.media_type,
        media_label: media_info.media_label,
        media_filename: media_info.media_filename,
        has_image_preview: media_info.has_image_preview,
        has_video_preview: media_info.has_video_preview,
        has_audio_preview: media_info.has_audio_preview,
        has_downloadable_media: media_info.has_downloadable_media,
        reply_to_id: msg.reply_to_message_id(),
        forwarded_from,
        edited: msg.edit_date().is_some(),
        views: msg.view_count(),
        pinned,
        reactions,
    }
}

fn dialog_to_summary(dialog: &Dialog) -> Option<DialogSummary> {
    let peer_ref = dialog.peer_ref();
    let dialog_id = peer_ref.id.bot_api_dialog_id()?;
    let now_ts = chrono::Utc::now().timestamp();

    let (unread_count, pinned, archived) = match &dialog.raw {
        tl::enums::Dialog::Dialog(d) => (d.unread_count, d.pinned, d.folder_id == Some(1)),
        _ => (0, false, false),
    };

    let (
        dialog_type,
        peer_kind,
        access_hash,
        title,
        username,
        phone,
        is_bot,
        is_official,
        is_self,
        can_send,
    ) = match dialog.peer() {
        Peer::User(u) => {
            let bare = u.id().bare_id().unwrap_or(0);
            let is_official = bare == 777000;
            let is_bot = u.is_bot();
            let is_self = u.is_self();
            let (access_hash, phone_raw) = match &u.raw {
                tl::enums::User::User(raw) => (raw.access_hash, raw.phone.clone().unwrap_or_default()),
                tl::enums::User::Empty(_) => (None, String::new()),
            };
            let title = if is_official {
                "Telegram 官方通知 (777000)".to_string()
            } else if is_self {
                "收藏夹 (Saved Messages)".to_string()
            } else {
                let f = u.full_name();
                if f.trim().is_empty() {
                    if u.deleted() {
                        format!("已注销账号 ({bare})")
                    } else {
                        format!("用户 {bare}")
                    }
                } else {
                    f
                }
            };
            let dtype = if is_bot || is_official {
                "bot"
            } else {
                "private"
            };
            let phone = if phone_raw.is_empty() || phone_raw.starts_with('+') {
                phone_raw
            } else {
                format!("+{phone_raw}")
            };
            (
                dtype.to_string(),
                "user".to_string(),
                access_hash,
                title,
                u.username().unwrap_or_default().to_string(),
                phone,
                is_bot,
                is_official,
                is_self,
                !u.deleted() && !is_official,
            )
        }
        Peer::Channel(ch) => {
            let raw = &ch.raw;
            if raw.left {
                return None;
            }
            let is_broadcast = raw.broadcast;
            let can_post = channel_can_post(raw, now_ts);
            let title = if raw.title.is_empty() {
                if is_broadcast { "未命名频道" } else { "未命名群组" }.to_string()
            } else {
                raw.title.clone()
            };
            (
                if is_broadcast { "channel" } else { "group" }.to_string(),
                "channel".to_string(),
                raw.access_hash,
                title,
                ch.username().unwrap_or_default().to_string(),
                String::new(),
                false,
                false,
                false,
                can_post,
            )
        }
        Peer::Group(g) => match &g.raw {
            tl::enums::Chat::Channel(raw) => {
                if raw.left {
                    return None;
                }
                (
                    if raw.broadcast { "channel" } else { "group" }.to_string(),
                    "channel".to_string(),
                    raw.access_hash,
                    if raw.title.is_empty() {
                        "未命名群组".to_string()
                    } else {
                        raw.title.clone()
                    },
                    g.username().unwrap_or_default().to_string(),
                    String::new(),
                    false,
                    false,
                    false,
                    channel_can_post(raw, now_ts),
                )
            }
            tl::enums::Chat::Chat(raw) => {
                if raw.left || raw.deactivated || raw.migrated_to.is_some() {
                    return None;
                }
                (
                    "group".to_string(),
                    "chat".to_string(),
                    None,
                    if raw.title.is_empty() {
                        "未命名群组".to_string()
                    } else {
                        raw.title.clone()
                    },
                    String::new(),
                    String::new(),
                    false,
                    false,
                    false,
                    chat_can_post(raw, now_ts),
                )
            }
            _ => return None,
        },
        _ => return None,
    };

    let (last_message_id, last_message_text, last_message_ts, last_message_time) =
        if let Some(ref lm) = dialog.last_message {
            let item = message_to_item(lm);
            let preview = if !item.text.trim().is_empty() {
                item.text.replace('\n', " ")
            } else if !item.media_label.is_empty() {
                item.media_label
            } else {
                String::new()
            };
            let short: String = preview.chars().take(120).collect();
            (item.id, short, item.date_ts, item.date)
        } else {
            (0, String::new(), 0, String::new())
        };

    Some(DialogSummary {
        dialog_id,
        access_hash: access_hash.map(|h| h.to_string()),
        dialog_type,
        peer_kind,
        title,
        username,
        phone,
        is_bot,
        is_official,
        is_self,
        unread_count,
        pinned,
        archived,
        can_send,
        last_message_id,
        last_message_text,
        last_message_time,
        last_message_ts,
    })
}

/// Fetch all dialogs (private DMs, bots & 777000 official, groups, channels) for an account,
/// returning JSON-safe summaries, exact verbatim `PeerRef`s, and `complete` flag indicating
/// whether pagination finished cleanly without mid-stream timeout or RPC errors.
pub async fn fetch_all_dialogs(
    client: &Client,
    limit: usize,
    cancel: &CancellationToken,
) -> AppResult<(Vec<DialogSummary>, HashMap<i64, PeerRef>, bool)> {
    let mut dialogs = client.iter_dialogs();
    let cap = limit.clamp(1, 1000);
    let mut out = Vec::new();
    let mut refs = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut complete = true;

    while out.len() < cap {
        if cancel.is_cancelled() {
            return Err(AppError::bad_request("服务正在关闭，已中断读取对话列表"));
        }
        let step = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(AppError::bad_request("服务正在关闭，已中断读取对话列表"));
            }
            res = tokio::time::timeout(Duration::from_secs(20), dialogs.next()) => res,
        };
        match step {
            Ok(Ok(Some(d))) => {
                let pref = d.peer_ref();
                if let Some(summary) = dialog_to_summary(&d) {
                    if seen.insert(summary.dialog_id) {
                        refs.insert(summary.dialog_id, pref);
                        out.push(summary);
                    }
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                if out.is_empty() || is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                    return Err(AppError::bad_request(safe_invocation_error(&e)));
                }
                complete = false;
                break;
            }
            Err(_) => {
                if out.is_empty() {
                    return Err(AppError::bad_request("读取对话列表超时，请检查网络或代理"));
                }
                complete = false;
                break;
            }
        }
    }

    // Sort: pinned first, then most recent message timestamp descending
    out.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.last_message_ts.cmp(&a.last_message_ts))
    });
    Ok((out, refs, complete))
}

/// Fetch messages from a dialog with optional keyword search, time range filter, and offset_id pagination.
pub async fn fetch_dialog_messages(
    client: &Client,
    peer_ref: PeerRef,
    q: &HistoryQuery,
    cancel: &CancellationToken,
) -> AppResult<MessagesPage> {
    if let (Some(from), Some(to)) = (q.date_from, q.date_to) {
        if from > to {
            return Err(AppError::bad_request("开始时间不能晚于结束时间"));
        }
    }
    let limit = q.limit.clamp(1, 2000);
    let want_more_check = limit + 1;

    let search_kw = q
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let mut collected: Vec<ChatMessageItem> = Vec::with_capacity(limit.min(200));
    let mut hit_lower_bound = false;
    let mut exhausted = false;

    if let Some(kw) = search_kw {
        let mut iter = client.search_messages(peer_ref).query(&kw);
        if q.offset_id > 0 {
            iter = iter.offset_id(q.offset_id);
        }
        // Scan up to a generous ceiling to handle date filtering cleanly
        let mut scanned = 0usize;
        let max_scan = (limit * 4).clamp(200, 4000);

        while collected.len() < want_more_check && scanned < max_scan {
            let step = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(AppError::bad_request("服务正在关闭，已中断搜索聊天历史"));
                }
                res = tokio::time::timeout(Duration::from_secs(20), iter.next()) => res,
            };
            match step {
                Ok(Ok(Some(msg))) => {
                    if q.min_id > 0 && msg.id() <= q.min_id {
                        exhausted = true;
                        break;
                    }
                    scanned += 1;
                    let ts = msg.date().as_second();
                    if let Some(to) = q.date_to {
                        if ts > to {
                            continue;
                        }
                    }
                    if let Some(from) = q.date_from {
                        if ts < from {
                            hit_lower_bound = true;
                            break;
                        }
                    }
                    collected.push(message_to_item(&msg));
                }
                Ok(Ok(None)) => {
                    exhausted = true;
                    break;
                }
                Ok(Err(e)) => return Err(AppError::bad_request(safe_invocation_error(&e))),
                Err(_) => return Err(AppError::bad_request("搜索聊天历史超时")),
            }
        }
    } else {
        let mut iter = client.iter_messages(peer_ref);
        if q.offset_id > 0 {
            iter = iter.offset_id(q.offset_id);
        } else if let Some(to) = q.date_to {
            if let Ok(od) = i32::try_from(to.saturating_add(1)) {
                iter = iter.offset_date(od);
            }
        }

        let mut scanned = 0usize;
        let max_scan = (limit * 3).clamp(200, 4000);
        while collected.len() < want_more_check && scanned < max_scan {
            let step = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(AppError::bad_request("服务正在关闭，已中断读取历史消息"));
                }
                res = tokio::time::timeout(Duration::from_secs(20), iter.next()) => res,
            };
            match step {
                Ok(Ok(Some(msg))) => {
                    if q.min_id > 0 && msg.id() <= q.min_id {
                        exhausted = true;
                        break;
                    }
                    scanned += 1;
                    let ts = msg.date().as_second();
                    if let Some(to) = q.date_to {
                        if ts > to {
                            continue;
                        }
                    }
                    if let Some(from) = q.date_from {
                        if ts < from {
                            hit_lower_bound = true;
                            break;
                        }
                    }
                    collected.push(message_to_item(&msg));
                }
                Ok(Ok(None)) => {
                    exhausted = true;
                    break;
                }
                Ok(Err(e)) => return Err(AppError::bad_request(safe_invocation_error(&e))),
                Err(_) => return Err(AppError::bad_request("读取历史消息超时")),
            }
        }
    }

    let has_more = if hit_lower_bound || exhausted {
        false
    } else {
        collected.len() > limit
    };
    if collected.len() > limit {
        collected.truncate(limit);
    }

    // `collected` is newest -> oldest; compute cursors then reverse to chronological oldest -> newest
    let newest_id = collected.first().map(|m| m.id);
    let oldest_id = collected.last().map(|m| m.id);
    collected.reverse();

    Ok(MessagesPage {
        messages: collected,
        oldest_id,
        newest_id,
        has_more,
    })
}

/// Send a message or reply inside a dialog and return the created `ChatMessageItem`.
pub async fn send_dialog_reply(
    client: &Client,
    peer_ref: PeerRef,
    text: &str,
    reply_to_id: Option<i32>,
) -> AppResult<ChatMessageItem> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("请输入要发送的消息内容"));
    }
    if trimmed.encode_utf16().count() > 4096 {
        return Err(AppError::bad_request("消息内容不能超过 4096 字符单位"));
    }

    let input = InputMessage::new()
        .text(trimmed.to_string())
        .reply_to(reply_to_id);

    let sent = tokio::time::timeout(Duration::from_secs(20), client.send_message(peer_ref, input))
        .await
        .map_err(|_| AppError::bad_request("发送消息超时，请刷新聊天记录确认是否送达"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;

    let mut item = message_to_item(&sent);
    if item.sender_name.is_empty() || item.sender_name == "频道/系统" {
        item.sender_name = "我".into();
    }
    item.outgoing = true;
    Ok(item)
}

/// 仅通过读取图像文件头判断字节流是否为可作为 Telegram 压缩图片发送的合法静态图（O(1) 内存，零像素解压，防图片炸弹 OOM 与异步线程卡顿）。
/// 同时按 Telegram 服务端图片尺寸限制校验宽高和不超过 10000 像素，超宽/超长图自动回退为原始文件发送，避免 `PHOTO_INVALID_DIMENSIONS`。
pub(crate) fn is_telegram_sendable_photo(bytes: &[u8]) -> bool {
    let Ok(reader) = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format() else {
        return false;
    };
    let Some(fmt) = reader.format() else {
        return false;
    };
    if !matches!(
        fmt,
        image::ImageFormat::Jpeg
            | image::ImageFormat::Png
            | image::ImageFormat::WebP
            | image::ImageFormat::Bmp
    ) {
        return false;
    }
    let Ok((w, h)) = reader.into_dimensions() else {
        return false;
    };
    if w == 0 || h == 0 || w.saturating_add(h) > 10_000 {
        return false;
    }
    // 宽高比超过 20:1 时 Telegram 会拒绝作为 Photo 发送，自动回退 Document 原文件发送
    let (big, small) = if w >= h { (w, h) } else { (h, w) };
    big <= small.saturating_mul(20)
}

/// 清洗客户端上传附件的原始文件名：剥离目录路径与控制字符并截断长度，防止路径伪造或审计日志换行注入。
pub(crate) fn sanitize_upload_filename(raw: &str, fallback: &str) -> String {
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let cleaned: String = leaf
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '\0'))
        .take(120)
        .collect();
    let cleaned = cleaned.trim().trim_matches('.');
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned.to_string()
    }
}

/// Send a photo OR generic document/file (with optional caption and quote-reply) inside a dialog.
pub async fn send_dialog_media(
    client: &Client,
    peer_ref: PeerRef,
    caption: &str,
    reply_to_id: Option<i32>,
    filename: &str,
    bytes: &[u8],
    force_document: bool,
) -> AppResult<ChatMessageItem> {
    if bytes.is_empty() {
        return Err(AppError::bad_request("请选择要发送的图片或文件"));
    }
    if bytes.len() > MAX_MEDIA_DOWNLOAD_BYTES {
        return Err(AppError::bad_request("单个附件不能超过 25 MB"));
    }
    let is_image = !force_document && is_telegram_sendable_photo(bytes);

    let trimmed = caption.trim();
    if trimmed.encode_utf16().count() > 1024 {
        return Err(AppError::bad_request("附件配文不能超过 1024 字符单位"));
    }

    let upload_name = sanitize_upload_filename(
        filename,
        if is_image {
            "image.jpg"
        } else {
            "attachment.bin"
        },
    );
    let mut cursor = Cursor::new(bytes);
    let uploaded = tokio::time::timeout(
        Duration::from_secs(45),
        client.upload_stream(&mut cursor, bytes.len(), upload_name),
    )
    .await
    .map_err(|_| AppError::bad_request("上传附件超时，请稍后再试"))?
    .map_err(|e| {
        let inv = crate::telegram::broadcast_ops::unwrap_upload_stream_error(e);
        AppError::bad_request(format!("上传附件失败: {}", safe_invocation_error(&inv)))
    })?;

    let base = InputMessage::new()
        .text(trimmed.to_string())
        .reply_to(reply_to_id);
    let input = if is_image {
        base.photo(uploaded)
    } else {
        base.document(uploaded)
    };

    let sent = tokio::time::timeout(Duration::from_secs(30), client.send_message(peer_ref, input))
        .await
        .map_err(|_| AppError::bad_request("发送附件超时，请刷新聊天确认是否送达"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;

    let mut item = message_to_item(&sent);
    if item.sender_name.is_empty() || item.sender_name == "频道/系统" {
        item.sender_name = "我".into();
    }
    item.outgoing = true;
    Ok(item)
}

/// Mark a dialog's messages as read on Telegram.
pub async fn mark_dialog_read(client: &Client, peer_ref: PeerRef) -> AppResult<()> {
    tokio::time::timeout(Duration::from_secs(15), client.mark_as_read(peer_ref))
        .await
        .map_err(|_| AppError::bad_request("标记已读超时"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(())
}

/// Delete a message inside a dialog (revokes for both sides when supported by Telegram).
pub async fn delete_dialog_message(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
) -> AppResult<usize> {
    let n = tokio::time::timeout(
        Duration::from_secs(15),
        client.delete_messages(peer_ref, &[msg_id]),
    )
    .await
    .map_err(|_| AppError::bad_request("撤回消息超时"))?
    .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(n)
}

/// 编辑自己已发送的单条文本消息（在线客服发现错字或需要补充说明时就地修正）。
pub async fn edit_dialog_message(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
    new_text: &str,
) -> AppResult<()> {
    let trimmed = new_text.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("修改后的消息内容不能为空"));
    }
    if trimmed.encode_utf16().count() > 4096 {
        return Err(AppError::bad_request("消息内容不能超过 4096 字符单位"));
    }
    tokio::time::timeout(
        Duration::from_secs(15),
        client.edit_message(peer_ref, msg_id, InputMessage::new().text(trimmed.to_string())),
    )
    .await
    .map_err(|_| AppError::bad_request("编辑消息超时，请稍后刷新确认"))?
    .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(())
}

/// 对会话内单条消息发送或取消（`emoji` 为空）Emoji 表态，支持客服/群运营真实拟人化快速互动。
pub async fn react_dialog_message(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
    emoji: &str,
) -> AppResult<()> {
    let clean = emoji.trim();
    if clean.chars().count() > 16 {
        return Err(AppError::bad_request("表态表情格式无效"));
    }
    let reaction = if clean.is_empty() {
        Some(Vec::new())
    } else {
        Some(vec![tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
            emoticon: clean.to_string(),
        })])
    };
    let req = tl::functions::messages::SendReaction {
        big: false,
        add_to_recent: true,
        peer: peer_ref.into(),
        msg_id,
        reaction,
    };
    tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
        .await
        .map_err(|_| AppError::bad_request("发送表态超时，请稍后重试"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(())
}

/// 置顶或取消置顶会话内单条消息（支持静默置顶与单向/双向置顶）。
pub async fn pin_dialog_message(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
    unpin: bool,
    silent: bool,
    pm_oneside: bool,
) -> AppResult<()> {
    let req = tl::functions::messages::UpdatePinnedMessage {
        silent,
        unpin,
        pm_oneside,
        peer: peer_ref.into(),
        id: msg_id,
    };
    tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
        .await
        .map_err(|_| AppError::bad_request("置顶操作超时，请稍后重试"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(())
}

/// 清洗用户输入的 `@username`、各形态 `t.me` / `t.me/s/` / `telegram.me` / `telegram.dog` 链接及 `tg://resolve?domain=` 深链（含 BOM/零宽字符与大小写兼容）。
pub(crate) fn normalize_telegram_username_input(raw_input: &str) -> String {
    fn strip_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
        let head = input.get(..prefix.len())?;
        if head.eq_ignore_ascii_case(prefix) {
            Some(&input[prefix.len()..])
        } else {
            None
        }
    }
    let mut s = raw_input
        .trim()
        .trim_matches(|c: char| matches!(c, '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'))
        .trim();
    if let Some(rest) = strip_ci(s, "tg://resolve?") {
        for part in rest.split('&') {
            if let Some((k, v)) = part.split_once('=') {
                if k.trim().eq_ignore_ascii_case("domain") {
                    return v
                        .trim()
                        .trim_start_matches('@')
                        .split(['/', '?', '#'])
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                }
            }
        }
        return String::new();
    }
    if let Some(rest) = strip_ci(s, "https://").or_else(|| strip_ci(s, "http://")) {
        s = rest;
    }
    if let Some(rest) = strip_ci(s, "www.") {
        s = rest;
    }
    for domain in ["t.me/", "telegram.me/", "telegram.dog/"] {
        if let Some(rest) = strip_ci(s, domain) {
            s = rest;
            if let Some(after_s) = strip_ci(s, "s/") {
                s = after_s;
            }
            break;
        }
    }
    s.trim_start_matches('@')
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Resolve a `@username` or `t.me/username` to open or start a direct chat/group/channel dialog.
pub async fn resolve_peer_to_dialog(
    client: &Client,
    raw_input: &str,
) -> AppResult<(DialogSummary, PeerRef)> {
    let cleaned_owned = normalize_telegram_username_input(raw_input);
    let cleaned = cleaned_owned.as_str();
    if cleaned.len() < 3
        || cleaned.len() > 64
        || !cleaned
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(AppError::bad_request(
            "请输入有效的 @用户名（3–64 位字母、数字或下划线，暂不支持私有邀请链接）",
        ));
    }
    let now_ts = chrono::Utc::now().timestamp();

    let peer = tokio::time::timeout(Duration::from_secs(20), client.resolve_username(cleaned))
        .await
        .map_err(|_| AppError::bad_request("查找用户名超时"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?
        .ok_or_else(|| AppError::not_found(format!("未找到用户或群组 @{cleaned}")))?;

    let pref = tokio::time::timeout(Duration::from_secs(10), peer.to_ref())
        .await
        .map_err(|_| AppError::bad_request("获取目标访问凭据超时"))?
        .map_err(|e| AppError::bad_request(format!("获取目标访问凭据失败: {e}")))?
        .ok_or_else(|| AppError::bad_request("无法获取该目标的访问凭据"))?;
    let dialog_id = pref
        .id
        .bot_api_dialog_id()
        .ok_or_else(|| AppError::bad_request("无效的目标对话 ID"))?;

    let (dialog_type, peer_kind, access_hash, title, username, phone, is_bot, is_official, is_self, can_send) =
        match &peer {
            Peer::User(u) => {
                let bare = u.id().bare_id().unwrap_or(0);
                let is_official = bare == 777000;
                let (ah, phone_raw) = match &u.raw {
                    tl::enums::User::User(raw) => (raw.access_hash, raw.phone.clone().unwrap_or_default()),
                    tl::enums::User::Empty(_) => (None, String::new()),
                };
                let title = {
                    let f = u.full_name();
                    if f.trim().is_empty() {
                        format!("@{cleaned}")
                    } else {
                        f
                    }
                };
                let dtype = if u.is_bot() || is_official { "bot" } else { "private" };
                let phone = if phone_raw.is_empty() || phone_raw.starts_with('+') {
                    phone_raw
                } else {
                    format!("+{phone_raw}")
                };
                (
                    dtype.to_string(),
                    "user".to_string(),
                    ah,
                    title,
                    u.username().unwrap_or(cleaned).to_string(),
                    phone,
                    u.is_bot(),
                    is_official,
                    u.is_self(),
                    !u.deleted() && !is_official,
                )
            }
            Peer::Channel(ch) => {
                let raw = &ch.raw;
                let can_post = channel_can_post(raw, now_ts);
                (
                    if raw.broadcast { "channel" } else { "group" }.to_string(),
                    "channel".to_string(),
                    raw.access_hash,
                    raw.title.clone(),
                    ch.username().unwrap_or(cleaned).to_string(),
                    String::new(),
                    false,
                    false,
                    false,
                    can_post,
                )
            }
            Peer::Group(g) => {
                let (peer_kind, access_hash, can_post) = match &g.raw {
                    tl::enums::Chat::Channel(ch) => {
                        ("channel", ch.access_hash, channel_can_post(ch, now_ts))
                    }
                    tl::enums::Chat::Chat(ch) => ("chat", None, chat_can_post(ch, now_ts)),
                    _ => ("chat", None, true),
                };
                (
                    "group".to_string(),
                    peer_kind.to_string(),
                    access_hash,
                    g.title().unwrap_or(cleaned).to_string(),
                    g.username().unwrap_or(cleaned).to_string(),
                    String::new(),
                    false,
                    false,
                    false,
                    can_post,
                )
            }
            _ => return Err(AppError::bad_request("不支持的对话目标类型")),
        };

    Ok((
        DialogSummary {
            dialog_id,
            access_hash: access_hash.map(|h| h.to_string()),
            dialog_type,
            peer_kind,
            title,
            username,
            phone,
            is_bot,
            is_official,
            is_self,
            unread_count: 0,
            pinned: false,
            archived: false,
            can_send,
            last_message_id: 0,
            last_message_text: String::new(),
            last_message_time: String::new(),
            last_message_ts: chrono::Local::now().timestamp(),
        },
        pref,
    ))
}

#[derive(Debug, Clone)]
pub struct DownloadedMedia {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub filename: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedMediaMeta {
    content_type: String,
    filename: String,
}

#[derive(Debug, Clone)]
pub struct CachedMediaFile {
    pub bin_path: PathBuf,
    pub total_bytes: usize,
    pub content_type: String,
    pub filename: String,
}

const MAX_MEDIA_DOWNLOAD_BYTES: usize = 25 * 1024 * 1024;
const MAX_MEDIA_META_JSON_BYTES: u64 = 64 * 1024;

/// 清洗远端 Telegram 媒体声明的 MIME 类型：剥离参数与控制字符，防止头注入或非法 Content-Type 写入缓存元数据。
pub(crate) fn sanitize_media_mime_type(raw: &str, fallback: &str) -> String {
    let base = raw.split(';').next().unwrap_or("").trim();
    let valid = !base.is_empty()
        && base.len() <= 100
        && base.contains('/')
        && base.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'+' | b'_')
        });
    if valid {
        base.to_ascii_lowercase()
    } else {
        fallback.to_string()
    }
}

pub fn media_cache_paths(
    cache_dir: &Path,
    account_id: &str,
    dialog_id: i64,
    msg_id: i32,
) -> (String, PathBuf, PathBuf) {
    let safe_acc: String = account_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(36)
        .collect();
    let cache_key = format!("{safe_acc}_{dialog_id}_{msg_id}");
    let bin_path = cache_dir.join(format!("{cache_key}.bin"));
    let meta_path = cache_dir.join(format!("{cache_key}.json"));
    (cache_key, bin_path, meta_path)
}

/// 仅检查磁盘媒体缓存元信息与文件长度（零文件内容读入内存、全异步元数据检查），用于 Range 拖动按需定位读取并避免触发 Telegram 建连。
pub async fn lookup_cached_media_file(
    cache_dir: &Path,
    account_id: &str,
    dialog_id: i64,
    msg_id: i32,
) -> Option<CachedMediaFile> {
    let (_key, bin_path, meta_path) = media_cache_paths(cache_dir, account_id, dialog_id, msg_id);
    let bin_meta = tokio::fs::symlink_metadata(&bin_path).await.ok()?;
    if bin_meta.file_type().is_symlink() || !bin_meta.file_type().is_file() {
        return None;
    }
    let meta_len = bin_meta.len();
    if meta_len == 0 || meta_len > (MAX_MEDIA_DOWNLOAD_BYTES as u64) {
        return None;
    }
    let json_meta = tokio::fs::symlink_metadata(&meta_path).await.ok()?;
    if json_meta.file_type().is_symlink()
        || !json_meta.file_type().is_file()
        || json_meta.len() == 0
        || json_meta.len() > MAX_MEDIA_META_JSON_BYTES
    {
        return None;
    }
    let meta_str = tokio::fs::read_to_string(&meta_path).await.ok()?;
    let meta = serde_json::from_str::<CachedMediaMeta>(&meta_str).ok()?;
    Some(CachedMediaFile {
        bin_path,
        total_bytes: meta_len as usize,
        content_type: sanitize_media_mime_type(&meta.content_type, "application/octet-stream"),
        filename: sanitize_upload_filename(&meta.filename, "attachment.bin"),
    })
}

/// 按闭区间 `[start, end]` 从磁盘缓存文件精准读取分段字节，避免大视频每次 Range 请求全量加载至内存。
pub async fn read_file_byte_range(path: &Path, start: usize, end: usize) -> AppResult<Vec<u8>> {
    if end < start {
        return Err(AppError::bad_request("无效的字节范围"));
    }
    let len = end.saturating_sub(start).saturating_add(1);
    if len > MAX_MEDIA_DOWNLOAD_BYTES {
        return Err(AppError::bad_request("单次读取媒体字节范围超过安全上限"));
    }
    let mut file = tokio::fs::File::open(path).await?;
    file.seek(std::io::SeekFrom::Start(start as u64)).await?;
    let mut buf = Vec::with_capacity(len.min(4 * 1024 * 1024));
    file.take(len as u64).read_to_end(&mut buf).await?;
    Ok(buf)
}

async fn acquire_media_download_lock(cache_key: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let table = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = table.lock().await;
    if map.len() > 256 {
        map.retain(|_, v| Arc::strong_count(v) > 1);
    }
    Arc::clone(
        map.entry(cache_key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// 以仅属主可读写权限（Unix `0600`）原子创建并写入聊天媒体缓存临时文件，防止私聊附件被同机其他用户读取。
pub(crate) async fn write_private_cache_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut file = opts.open(path).await?;
    file.write_all(data).await?;
    file.flush().await?;
    Ok(())
}

async fn try_read_media_cache(bin_path: &Path, meta_path: &Path) -> Option<DownloadedMedia> {
    let bin_meta = tokio::fs::symlink_metadata(bin_path).await.ok()?;
    if bin_meta.file_type().is_symlink() || !bin_meta.file_type().is_file() {
        return None;
    }
    let bin_len = bin_meta.len();
    if bin_len == 0 || bin_len > (MAX_MEDIA_DOWNLOAD_BYTES as u64) {
        return None;
    }
    let json_meta = tokio::fs::symlink_metadata(meta_path).await.ok()?;
    if json_meta.file_type().is_symlink()
        || !json_meta.file_type().is_file()
        || json_meta.len() == 0
        || json_meta.len() > MAX_MEDIA_META_JSON_BYTES
    {
        return None;
    }
    let (Ok(bytes), Ok(meta_str)) = (
        tokio::fs::read(bin_path).await,
        tokio::fs::read_to_string(meta_path).await,
    ) else {
        return None;
    };
    let Ok(meta) = serde_json::from_str::<CachedMediaMeta>(&meta_str) else {
        return None;
    };
    if bytes.is_empty() {
        return None;
    }
    Some(DownloadedMedia {
        bytes,
        content_type: sanitize_media_mime_type(&meta.content_type, "application/octet-stream"),
        filename: sanitize_upload_filename(&meta.filename, "attachment.bin"),
    })
}

/// Download media bytes for a specific message (with atomic local disk cache & per-key concurrency dedup).
pub async fn fetch_message_media(
    client: &Client,
    account_id: &str,
    dialog_id: i64,
    peer_ref: PeerRef,
    msg_id: i32,
    cache_dir: &Path,
    cancel: &CancellationToken,
) -> AppResult<DownloadedMedia> {
    let (cache_key, bin_path, meta_path) =
        media_cache_paths(cache_dir, account_id, dialog_id, msg_id);

    // Fast path: serve directly from completed atomic cache without waiting on download lock
    if let Some(hit) = try_read_media_cache(&bin_path, &meta_path).await {
        return Ok(hit);
    }

    if cancel.is_cancelled() {
        return Err(AppError::bad_request("服务正在关闭，已中断下载聊天媒体"));
    }

    // Deduplicate concurrent Range/<img> fetches for the exact same media
    let key_lock = acquire_media_download_lock(&cache_key).await;
    let _dl_guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(AppError::bad_request("服务正在关闭，已中断下载聊天媒体"));
        }
        g = key_lock.lock() => g,
    };
    if let Some(hit) = try_read_media_cache(&bin_path, &meta_path).await {
        return Ok(hit);
    }

    let msg_ids = [msg_id];
    let msgs = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(AppError::bad_request("服务正在关闭，已中断下载聊天媒体"));
        }
        res = tokio::time::timeout(
            Duration::from_secs(20),
            client.get_messages_by_id(peer_ref, &msg_ids),
        ) => res
            .map_err(|_| AppError::bad_request("拉取消息媒体信息超时"))?
            .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?,
    };

    let msg = msgs
        .into_iter()
        .next()
        .flatten()
        .ok_or_else(|| AppError::not_found("消息不存在或不可访问"))?;

    let media = msg
        .media()
        .ok_or_else(|| AppError::not_found("该消息不包含媒体附件"))?;

    let (content_type, filename) = match &media {
        Media::Photo(_) => ("image/jpeg".to_string(), format!("photo_{msg_id}.jpg")),
        Media::Sticker(s) => {
            let mime = sanitize_media_mime_type(
                s.document.mime_type().unwrap_or("image/webp"),
                "image/webp",
            );
            let ext = if mime.contains("png") {
                "png"
            } else if mime.contains("webm") {
                "webm"
            } else {
                "webp"
            };
            (mime, format!("sticker_{msg_id}.{ext}"))
        }
        Media::Document(doc) => {
            let mime = sanitize_media_mime_type(
                doc.mime_type().unwrap_or("application/octet-stream"),
                "application/octet-stream",
            );
            let fallback_name = format!("file_{msg_id}.bin");
            let name = sanitize_upload_filename(doc.name().unwrap_or(""), &fallback_name);
            if let Some(sz) = doc.size() {
                if sz > MAX_MEDIA_DOWNLOAD_BYTES {
                    return Err(AppError::bad_request(
                        "附件超过 25 MB 在线预览限制，请在 Telegram 客户端中下载",
                    ));
                }
            }
            (mime, name)
        }
        _ => {
            return Err(AppError::bad_request("该类型媒体暂不支持直接下载预览"));
        }
    };

    let mut download = client.iter_download(&media);
    let mut bytes = Vec::new();
    let download_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(AppError::bad_request("服务正在关闭，已中断下载聊天媒体"));
        }
        res = tokio::time::timeout(Duration::from_secs(35), async {
            while let Some(chunk) = download
                .next()
                .await
                .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?
            {
                if bytes.len().saturating_add(chunk.len()) > MAX_MEDIA_DOWNLOAD_BYTES {
                    return Err(AppError::bad_request("附件超过 25 MB 限制"));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok::<(), AppError>(())
        }) => res,
    };

    match download_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(AppError::bad_request("下载聊天媒体超时")),
    }

    if bytes.is_empty() {
        return Err(AppError::not_found("未能获取到有效媒体内容"));
    }

    // Refine content type if generic octet-stream is actually an image
    let final_ct = if content_type == "application/octet-stream" {
        if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            "image/jpeg".to_string()
        } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
            "image/png".to_string()
        } else if bytes.starts_with(b"RIFF") && bytes.len() > 12 && &bytes[8..12] == b"WEBP" {
            "image/webp".to_string()
        } else if bytes.starts_with(b"GIF8") {
            "image/gif".to_string()
        } else {
            content_type
        }
    } else {
        content_type
    };

    // Atomic best-effort persist to local disk cache (`0600` `.tmp` + `rename` prevents partial or world-readable reads)
    let _ = tokio::fs::create_dir_all(cache_dir).await;
    let nonce = uuid::Uuid::new_v4();
    let bin_tmp = cache_dir.join(format!("{cache_key}.{nonce}.bin.tmp"));
    let meta_tmp = cache_dir.join(format!("{cache_key}.{nonce}.json.tmp"));
    if write_private_cache_file(&bin_tmp, &bytes).await.is_ok()
        && tokio::fs::rename(&bin_tmp, &bin_path).await.is_ok()
    {
        let meta = CachedMediaMeta {
            content_type: final_ct.clone(),
            filename: filename.clone(),
        };
        if let Ok(meta_json) = serde_json::to_string(&meta) {
            if write_private_cache_file(&meta_tmp, meta_json.as_bytes())
                .await
                .is_ok()
            {
                if tokio::fs::rename(&meta_tmp, &meta_path).await.is_err() {
                    let _ = tokio::fs::remove_file(&meta_tmp).await;
                    let _ = tokio::fs::remove_file(&bin_path).await;
                }
            } else {
                let _ = tokio::fs::remove_file(&meta_tmp).await;
                let _ = tokio::fs::remove_file(&bin_path).await;
            }
        } else {
            let _ = tokio::fs::remove_file(&bin_path).await;
        }
    } else {
        let _ = tokio::fs::remove_file(&bin_tmp).await;
    }

    Ok(DownloadedMedia {
        bytes,
        content_type: final_ct,
        filename,
    })
}

/// Format chat messages cleanly for plain-text `.txt` export.
pub fn format_messages_as_txt(title: &str, account_phone: &str, messages: &[ChatMessageItem]) -> String {
    let mut out = String::new();
    out.push_str(&format!("对话名称: {title}\n"));
    out.push_str(&format!("所属账号: {account_phone}\n"));
    out.push_str(&format!("导出条数: {}\n", messages.len()));
    out.push_str(&format!(
        "导出时间: {}\n",
        Local::now().format("%Y-%m-%d %H:%M:%S")
    ));
    out.push_str("========================================\n\n");

    for m in messages {
        let dir = if m.outgoing { "我" } else { m.sender_name.as_str() };
        let uname = if m.sender_username.is_empty() {
            String::new()
        } else {
            format!(" (@{})", m.sender_username)
        };
        let reply_part = m
            .reply_to_id
            .map(|rid| format!(" [回复 #{rid}]"))
            .unwrap_or_default();
        let fwd_part = if m.forwarded_from.is_empty() {
            String::new()
        } else {
            format!(" [转发自: {}]", m.forwarded_from)
        };
        out.push_str(&format!(
            "[{}] #{} {dir}{uname}{reply_part}{fwd_part}:\n",
            m.date, m.id
        ));
        if !m.media_label.is_empty() {
            out.push_str(&format!("  {}\n", m.media_label));
        }
        if !m.text.is_empty() {
            for line in m.text.lines() {
                out.push_str(&format!("  {line}\n"));
            }
        }
        out.push('\n');
    }
    out
}
