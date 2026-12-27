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
                // 使用 JSON 元组序列化防分隔符碰撞（IPv6 主机或含冒号的代理账密不可相互撞签）
                let encoded = serde_json::to_string(&(
                    &account.fingerprint,
                    &settings.proxy_type,
                    &settings.proxy_host,
                    settings.proxy_port,
                    &settings.proxy_user,
                    &settings.proxy_pass,
                ))
                .unwrap_or_default();
                format!("global:proxy:{encoded}")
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

    /// 仅读取进程内连接池已缓存的真实 `PeerRef`（绝不合成 `access_hash = 0` 的兜底对象），
    /// 供 `777000` 验证码拉取等需要区分「已缓存真实凭据」与「尚未扫描对话」的场景使用。
    pub async fn get_cached_peer_ref(&self, account_id: &str, dialog_id: i64) -> Option<PeerRef> {
        let st = self.inner.lock().await;
        let entry = st.map.get(account_id)?;
        entry.last_used_ms.store(self.now_ms(), Ordering::Release);
        entry.peer_refs.get(&dialog_id).copied()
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePollOption {
    /// 原始选项字节的 Base64 编码，供 `messages.sendVote` 精确回传。
    pub option_b64: String,
    pub text: String,
    pub voters: i32,
    pub chosen: bool,
    pub correct: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePollInfo {
    pub question: String,
    pub closed: bool,
    pub quiz: bool,
    pub multiple_choice: bool,
    pub public_voters: bool,
    pub total_voters: i32,
    pub solution: String,
    pub options: Vec<MessagePollOption>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll: Option<MessagePollInfo>,
    /// 频道帖/讨论帖收到的评论/回复条数
    #[serde(default)]
    pub replies_count: i32,
    /// 该消息是否开启了关联讨论群的频道评论区
    #[serde(default)]
    pub has_comments: bool,
}

/// 频道帖子评论区中的单条评论记录。
#[derive(Debug, Clone, Serialize)]
pub struct PostCommentItem {
    pub id: i32,
    pub date_ts: i64,
    pub date: String,
    pub outgoing: bool,
    pub sender_id: Option<i64>,
    pub sender_name: String,
    pub sender_username: String,
    pub text: String,
    pub media_label: String,
    pub reply_to_id: Option<i32>,
}

/// 频道帖子评论区完整会话视图（包含绑定的讨论群元信息与按时间升序排列的评论列表）。
#[derive(Debug, Clone, Serialize)]
pub struct PostCommentsThread {
    pub discussion_dialog_id: i64,
    pub discussion_access_hash: Option<String>,
    pub discussion_title: String,
    pub root_msg_id: i32,
    pub total_count: i32,
    pub comments: Vec<PostCommentItem>,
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
    /// 可选：Telegram 原生共享媒体/消息分类服务端直筛（`photo_video` / `photos` / `video` / `document` / `url` / `voice` / `poll` / `pinned`）
    pub media_filter: Option<String>,
    pub date_from: Option<i64>,
    pub date_to: Option<i64>,
}

/// 解析对话消息的 Telegram 服务端共享媒体分类筛选参数，返回对应的 `tl::enums::MessagesFilter`。
pub fn parse_messages_media_filter(
    raw: Option<&str>,
) -> AppResult<Option<tl::enums::MessagesFilter>> {
    let norm = raw.map(str::trim).unwrap_or("").to_ascii_lowercase();
    match norm.as_str() {
        "" | "all" => Ok(None),
        "photo_video" | "media" => Ok(Some(
            tl::enums::MessagesFilter::InputMessagesFilterPhotoVideo,
        )),
        "photos" | "photo" => Ok(Some(tl::enums::MessagesFilter::InputMessagesFilterPhotos)),
        "video" | "videos" => Ok(Some(tl::enums::MessagesFilter::InputMessagesFilterVideo)),
        "document" | "file" | "files" => Ok(Some(
            tl::enums::MessagesFilter::InputMessagesFilterDocument,
        )),
        "url" | "link" | "links" => Ok(Some(tl::enums::MessagesFilter::InputMessagesFilterUrl)),
        "voice" | "audio" => Ok(Some(
            tl::enums::MessagesFilter::InputMessagesFilterRoundVoice,
        )),
        "poll" | "polls" => Ok(Some(tl::enums::MessagesFilter::InputMessagesFilterPoll)),
        "pinned" => Ok(Some(tl::enums::MessagesFilter::InputMessagesFilterPinned)),
        _ => Err(AppError::bad_request(
            "不支持的媒体分类筛选（支持 all / photo_video / photos / video / document / url / voice / poll / pinned）",
        )),
    }
}

/// 单对话 Telegram 服务端原生共享媒体库各分类消息总数（`messages.getSearchCounters`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogMediaCounts {
    pub photo_video: i32,
    pub document: i32,
    pub url: i32,
    pub voice: i32,
    pub poll: i32,
    pub pinned: i32,
}

/// 将 Telegram `messages.getSearchCounters` 返回的 `SearchCounter` 向量解析为结构化分类计数。
pub fn parse_search_counters_from_tl(
    counters: &[tl::enums::messages::SearchCounter],
) -> DialogMediaCounts {
    let mut out = DialogMediaCounts::default();
    for item in counters {
        let tl::enums::messages::SearchCounter::Counter(sc) = item;
        let cnt = sc.count.max(0);
        match sc.filter {
            tl::enums::MessagesFilter::InputMessagesFilterPhotoVideo => out.photo_video = cnt,
            tl::enums::MessagesFilter::InputMessagesFilterDocument => out.document = cnt,
            tl::enums::MessagesFilter::InputMessagesFilterUrl => out.url = cnt,
            tl::enums::MessagesFilter::InputMessagesFilterRoundVoice
            | tl::enums::MessagesFilter::InputMessagesFilterVoice => out.voice = cnt,
            tl::enums::MessagesFilter::InputMessagesFilterPoll => out.poll = cnt,
            tl::enums::MessagesFilter::InputMessagesFilterPinned => out.pinned = cnt,
            _ => {}
        }
    }
    out
}

/// 单次轻量 RPC 拉取指定对话服务端全部 6 类共享媒体精确计数（图片/视频、文件文档、链接、语音、投票、置顶）。
pub async fn get_dialog_media_counts(
    client: &Client,
    peer_ref: PeerRef,
) -> AppResult<DialogMediaCounts> {
    let input_peer: tl::enums::InputPeer = peer_ref.into();
    let req = tl::functions::messages::GetSearchCounters {
        peer: input_peer,
        saved_peer_id: None,
        top_msg_id: None,
        filters: vec![
            tl::enums::MessagesFilter::InputMessagesFilterPhotoVideo,
            tl::enums::MessagesFilter::InputMessagesFilterDocument,
            tl::enums::MessagesFilter::InputMessagesFilterUrl,
            tl::enums::MessagesFilter::InputMessagesFilterRoundVoice,
            tl::enums::MessagesFilter::InputMessagesFilterPoll,
            tl::enums::MessagesFilter::InputMessagesFilterPinned,
        ],
    };
    let res = tokio::time::timeout(Duration::from_secs(12), client.invoke(&req))
        .await
        .map_err(|_| AppError::bad_request("拉取共享媒体统计超时"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(parse_search_counters_from_tl(&res))
}

pub fn parse_access_hash_str(raw: &Option<String>) -> Option<i64> {
    raw.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<i64>().ok())
}

pub fn build_peer_ref(dialog_id: i64, access_hash: Option<i64>) -> AppResult<PeerRef> {
    if dialog_id == 0 || dialog_id == i64::MIN {
        return Err(AppError::bad_request("无效的对话 ID"));
    }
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
    let poll = extract_message_poll(&msg.raw);
    let (replies_count, has_comments) = match &msg.raw {
        tl::enums::Message::Message(m) => match &m.replies {
            Some(tl::enums::MessageReplies::Replies(r)) => (r.replies.max(0), r.comments),
            None => (0, false),
        },
        _ => (0, false),
    };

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
        poll,
        replies_count,
        has_comments,
    }
}

/// 从原始 `MessageMediaPoll` 提取结构化投票卡片（题目、选项、各选项票数/已选/正确答案及问答解析）。
pub(crate) fn extract_poll_info_from_tl(mp: &tl::types::MessageMediaPoll) -> MessagePollInfo {
    use base64::Engine;
    let tl::enums::Poll::Poll(p) = &mp.poll;
    let tl::enums::PollResults::Results(res) = &mp.results;
    let question = match &p.question {
        tl::enums::TextWithEntities::Entities(t) => t.text.clone(),
    };
    let mut voter_map: HashMap<Vec<u8>, (i32, bool, bool)> = HashMap::new();
    if let Some(ref list) = res.results {
        for v in list {
            let tl::enums::PollAnswerVoters::Voters(av) = v;
            voter_map.insert(
                av.option.clone(),
                (av.voters.unwrap_or(0).max(0), av.chosen, av.correct),
            );
        }
    }
    let options = p
        .answers
        .iter()
        .filter_map(|ans| match ans {
            tl::enums::PollAnswer::Answer(a) => {
                let text = match &a.text {
                    tl::enums::TextWithEntities::Entities(t) => t.text.clone(),
                };
                let (voters, chosen, correct) = voter_map
                    .get(&a.option)
                    .copied()
                    .unwrap_or((0, false, false));
                Some(MessagePollOption {
                    option_b64: base64::engine::general_purpose::STANDARD.encode(&a.option),
                    text,
                    voters,
                    chosen,
                    correct,
                })
            }
            _ => None,
        })
        .collect();
    MessagePollInfo {
        question,
        closed: p.closed,
        quiz: p.quiz,
        multiple_choice: p.multiple_choice,
        public_voters: p.public_voters,
        total_voters: res.total_voters.unwrap_or(0).max(0),
        solution: res.solution.clone().unwrap_or_default(),
        options,
    }
}

fn extract_message_poll(raw: &tl::enums::Message) -> Option<MessagePollInfo> {
    let tl::enums::Message::Message(mm) = raw else {
        return None;
    };
    let Some(tl::enums::MessageMedia::Poll(mp)) = &mm.media else {
        return None;
    };
    Some(extract_poll_info_from_tl(mp))
}

/// 校验并解码前端提交的投票选项 Base64 列表（允许空数组表示撤销普通投票，最多 10 项）。
pub(crate) fn decode_poll_vote_options(option_b64s: &[String]) -> AppResult<Vec<Vec<u8>>> {
    use base64::Engine;
    if option_b64s.len() > 10 {
        return Err(AppError::bad_request("单次投票最多选择 10 个选项"));
    }
    let mut out = Vec::with_capacity(option_b64s.len());
    for raw in option_b64s {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(trimmed)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed))
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed))
            .map_err(|_| AppError::bad_request("投票选项编码无效，请刷新消息后重试"))?;
        if bytes.is_empty() || bytes.len() > 64 {
            return Err(AppError::bad_request("投票选项长度异常"));
        }
        if !out.contains(&bytes) {
            out.push(bytes);
        }
    }
    Ok(out)
}

/// 对会话内指定投票消息提交选择或撤销投票（`messages.sendVote`），并拉回最新投票结果。
pub async fn vote_in_poll(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
    option_b64s: &[String],
    cancel: &CancellationToken,
) -> AppResult<Option<MessagePollInfo>> {
    if msg_id <= 0 {
        return Err(AppError::bad_request("无效的投票消息 ID"));
    }
    let options = decode_poll_vote_options(option_b64s)?;
    let req = tl::functions::messages::SendVote {
        peer: peer_ref.into(),
        msg_id,
        options,
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，投票操作已取消")),
        res = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => {
            res.map_err(|_| AppError::bad_request("投票提交超时，请稍后重试"))?
                .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
        }
    }
    // 立即回查最新投票统计与问答解析
    if let Ok(Ok(msgs)) = tokio::time::timeout(
        Duration::from_secs(10),
        client.get_messages_by_id(peer_ref, &[msg_id]),
    )
    .await
    {
        if let Some(Some(m)) = msgs.into_iter().next() {
            return Ok(extract_message_poll(&m.raw));
        }
    }
    Ok(None)
}

/// 合并 Telegram `unread_count` 与手动标未读标志 `unread_mark` 为前端一致的有效未读数。
pub(crate) fn compute_effective_dialog_unread(unread_count: i32, unread_mark: bool) -> i32 {
    if unread_count > 0 {
        unread_count
    } else if unread_mark {
        1
    } else {
        0
    }
}

fn dialog_to_summary(dialog: &Dialog) -> Option<DialogSummary> {
    let peer_ref = dialog.peer_ref();
    let dialog_id = peer_ref.id.bot_api_dialog_id()?;
    let now_ts = chrono::Utc::now().timestamp();

    let (unread_count, pinned, archived, top_message) = match &dialog.raw {
        tl::enums::Dialog::Dialog(d) => (
            compute_effective_dialog_unread(d.unread_count, d.unread_mark),
            d.pinned,
            d.folder_id == Some(1),
            d.top_message,
        ),
        _ => (0, false, false, 0),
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
                item.text.replace(['\r', '\n'], " ")
            } else if !item.media_label.is_empty() {
                item.media_label
            } else {
                String::new()
            };
            let short: String = preview.chars().take(120).collect();
            (item.id.max(top_message), short, item.date_ts, item.date)
        } else {
            (top_message.max(0), String::new(), 0, String::new())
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
    let parsed_filter = parse_messages_media_filter(q.media_filter.as_deref())?;

    let mut collected: Vec<ChatMessageItem> = Vec::with_capacity(limit.min(200));
    let mut hit_lower_bound = false;
    let mut exhausted = false;

    if search_kw.is_some() || parsed_filter.is_some() {
        let mut iter = client.search_messages(peer_ref);
        if let Some(ref kw) = search_kw {
            iter = iter.query(kw);
        }
        if let Some(flt) = parsed_filter {
            iter = iter.filter(flt);
        }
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

/// 校验 Telegram 原生定时发送时间戳（Unix 秒，须在当前时刻之后 60 秒至 365 天之内）。
pub fn parse_valid_schedule_date(ts: Option<i64>) -> AppResult<Option<std::time::SystemTime>> {
    let Some(secs) = ts.filter(|&v| v != 0) else {
        return Ok(None);
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    if secs < now + 60 {
        return Err(AppError::bad_request(
            "定时发送时间需至少晚于当前时刻 1 分钟",
        ));
    }
    if secs > now + 365 * 86_400 {
        return Err(AppError::bad_request(
            "Telegram 原生定时发送最远支持未来 365 天之内",
        ));
    }
    Ok(Some(std::time::UNIX_EPOCH + Duration::from_secs(secs as u64)))
}

/// Send a message or reply inside a dialog and return the created `ChatMessageItem`.
#[allow(clippy::too_many_arguments)]
pub async fn send_dialog_reply(
    client: &Client,
    peer_ref: PeerRef,
    text: &str,
    parse_mode: &str,
    reply_to_id: Option<i32>,
    schedule_date: Option<i64>,
    silent: bool,
    no_webpage: bool,
) -> AppResult<ChatMessageItem> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("请输入要发送的消息内容"));
    }
    if trimmed.encode_utf16().count() > 4096 {
        return Err(AppError::bad_request("消息内容不能超过 4096 字符单位"));
    }
    let sched_sys = parse_valid_schedule_date(schedule_date)?;

    let mut input = crate::telegram::broadcast_ops::build_formatted_message(trimmed, parse_mode)
        .reply_to(reply_to_id.filter(|&id| id > 0))
        .silent(silent);
    if no_webpage {
        input = input.link_preview(false);
    }
    if sched_sys.is_some() {
        input = input.schedule_date(sched_sys);
    }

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

/// Send a photo OR generic document/file (with optional caption, quote-reply, native schedule_date, silent mode, and image spoiler blur) inside a dialog.
#[allow(clippy::too_many_arguments)]
pub async fn send_dialog_media(
    client: &Client,
    peer_ref: PeerRef,
    caption: &str,
    parse_mode: &str,
    reply_to_id: Option<i32>,
    filename: &str,
    bytes: &[u8],
    force_document: bool,
    schedule_date: Option<i64>,
    silent: bool,
    spoiler: bool,
) -> AppResult<ChatMessageItem> {
    if bytes.is_empty() {
        return Err(AppError::bad_request("请选择要发送的图片或文件"));
    }
    if bytes.len() > MAX_MEDIA_DOWNLOAD_BYTES {
        return Err(AppError::bad_request("单个附件不能超过 25 MB"));
    }
    let sched_sys = parse_valid_schedule_date(schedule_date)?;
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
        client.upload_stream(&mut cursor, bytes.len(), upload_name.clone()),
    )
    .await
    .map_err(|_| AppError::bad_request("上传附件超时，请稍后再试"))?
    .map_err(|e| {
        let inv = crate::telegram::broadcast_ops::unwrap_upload_stream_error(e);
        AppError::bad_request(format!("上传附件失败: {}", safe_invocation_error(&inv)))
    })?;

    let mut base = if trimmed.is_empty() {
        InputMessage::new()
    } else {
        crate::telegram::broadcast_ops::build_formatted_caption(trimmed, parse_mode)
    }
    .reply_to(reply_to_id.filter(|&id| id > 0))
    .silent(silent);
    if sched_sys.is_some() {
        base = base.schedule_date(sched_sys);
    }
    let input = if is_image && spoiler {
        base.media(tl::enums::InputMedia::UploadedPhoto(
            tl::types::InputMediaUploadedPhoto {
                spoiler: true,
                file: uploaded.raw,
                stickers: None,
                ttl_seconds: None,
                live_photo: false,
                video: None,
            },
        ))
    } else if is_image {
        base.photo(uploaded)
    } else if spoiler {
        let mime_type = mime_guess::from_path(&upload_name)
            .first_or_octet_stream()
            .essence_str()
            .to_string();
        base.media(tl::enums::InputMedia::UploadedDocument(
            tl::types::InputMediaUploadedDocument {
                nosound_video: false,
                force_file: false,
                spoiler: true,
                file: uploaded.raw,
                thumb: None,
                mime_type,
                attributes: vec![tl::enums::DocumentAttribute::Filename(
                    tl::types::DocumentAttributeFilename {
                        file_name: upload_name,
                    },
                )],
                stickers: None,
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
            },
        ))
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

/// 规范化 Telegram `readHistory` 的 `max_id` 水位参数（正整数原样透传，非正或缺失回退为 `0`）。
pub(crate) fn normalize_read_history_max_id(max_id: Option<i32>) -> i32 {
    max_id.filter(|&id| id > 0).unwrap_or(0)
}

/// 将目标对话在 Telegram 服务端彻底标记为已读：
/// 1. 优先使用调用方传入的正整数 `max_id`（缺失时自动通过 `messages.getPeerDialogs` 探测真实 `top_message`），
///    避免 `channels.readHistory(max_id=0)` 在频道/超级群下不推进 `read_inbox_max_id` 导致未读数无法清零；
/// 2. 同时清除手动「标记为未读」产生的 `unread_mark` 蓝点标志。
pub async fn mark_dialog_read_with_max_id(
    client: &Client,
    peer_ref: PeerRef,
    max_id: Option<i32>,
) -> AppResult<()> {
    let mut resolved_max_id = normalize_read_history_max_id(max_id);
    if resolved_max_id <= 0 {
        let probe = tl::functions::messages::GetPeerDialogs {
            peers: vec![tl::enums::InputDialogPeer::Peer(tl::types::InputDialogPeer {
                peer: peer_ref.into(),
            })],
        };
        if let Ok(Ok(tl::enums::messages::PeerDialogs::Dialogs(pd))) =
            tokio::time::timeout(Duration::from_secs(5), client.invoke(&probe)).await
        {
            for dlg in pd.dialogs {
                if let tl::enums::Dialog::Dialog(d) = dlg {
                    if d.top_message > 0 {
                        resolved_max_id = d.top_message;
                        break;
                    }
                }
            }
        }
    }

    if peer_ref.id.kind() == PeerKind::Channel {
        let req = tl::functions::channels::ReadHistory {
            channel: peer_ref.into(),
            max_id: resolved_max_id,
        };
        tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
            .await
            .map_err(|_| AppError::bad_request("标记已读超时"))?
            .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    } else {
        let req = tl::functions::messages::ReadHistory {
            peer: peer_ref.into(),
            max_id: resolved_max_id,
        };
        tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
            .await
            .map_err(|_| AppError::bad_request("标记已读超时"))?
            .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    }

    // 兼容曾通过 Telegram 手动「标记为未读」(unread_mark=true) 的对话，顺带清除未读标记
    let clear_mark = tl::functions::messages::MarkDialogUnread {
        unread: false,
        parent_peer: None,
        peer: tl::enums::InputDialogPeer::Peer(tl::types::InputDialogPeer {
            peer: peer_ref.into(),
        }),
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), client.invoke(&clear_mark)).await;
    Ok(())
}

/// Mark a dialog's messages as read on Telegram (auto-probing `top_message` when `max_id` is omitted).
pub async fn mark_dialog_read(client: &Client, peer_ref: PeerRef) -> AppResult<()> {
    mark_dialog_read_with_max_id(client, peer_ref, None).await
}

/// 校验并规范化一键清理未读范围参数（`all` | `private` | `group` | `channel` | `bot`）。
pub fn normalize_mark_all_read_scope(raw: Option<&str>) -> AppResult<&'static str> {
    match raw.map(str::trim).unwrap_or("").to_ascii_lowercase().as_str() {
        "" | "all" => Ok("all"),
        "private" => Ok("private"),
        "group" => Ok("group"),
        "channel" => Ok("channel"),
        "bot" => Ok("bot"),
        other => Err(AppError::bad_request(format!(
            "不支持的未读清理范围 '{other}'（仅支持 all / private / group / channel / bot）"
        ))),
    }
}

/// 按分类范围从已拉取对话列表中筛出所有含未读消息的对话 ID（单批上限 1–100，避免高频触发 FloodWait）。
pub fn select_unread_dialogs_for_scope(
    dialogs: &[DialogSummary],
    scope: &str,
    max_count: usize,
) -> Vec<i64> {
    let cap = max_count.clamp(1, 100);
    dialogs
        .iter()
        .filter(|d| d.unread_count > 0 && (scope == "all" || d.dialog_type == scope))
        .take(cap)
        .map(|d| d.dialog_id)
        .collect()
}

/// Delete a message inside a dialog (revokes for both sides when supported by Telegram).
pub async fn delete_dialog_message(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
) -> AppResult<usize> {
    if msg_id <= 0 {
        return Err(AppError::bad_request("无效的消息 ID"));
    }
    let n = tokio::time::timeout(
        Duration::from_secs(15),
        client.delete_messages(peer_ref, &[msg_id]),
    )
    .await
    .map_err(|_| AppError::bad_request("撤回消息超时"))?
    .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(n)
}

/// Telegram 原生定时发送队列中的单条待发消息摘要。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScheduledMessageItem {
    pub id: i32,
    pub date_ts: i64,
    pub date: String,
    pub text: String,
    pub media_label: String,
}

fn describe_raw_tl_media(media: Option<&tl::enums::MessageMedia>) -> String {
    match media {
        None | Some(tl::enums::MessageMedia::Empty) => String::new(),
        Some(tl::enums::MessageMedia::Photo(_)) => "[图片]".to_string(),
        Some(tl::enums::MessageMedia::Document(_)) => "[文件/视频]".to_string(),
        Some(tl::enums::MessageMedia::WebPage(_)) => String::new(),
        Some(tl::enums::MessageMedia::Poll(_)) => "[投票]".to_string(),
        Some(tl::enums::MessageMedia::Geo(_)) | Some(tl::enums::MessageMedia::GeoLive(_)) => {
            "[位置]".to_string()
        }
        Some(tl::enums::MessageMedia::Contact(_)) => "[名片]".to_string(),
        Some(_) => "[媒体]".to_string(),
    }
}

/// 从 `messages.getReplies` 原始 TL 响应中提取评论列表（解析发帖用户/频道身份并按时间升序排列）。
pub(crate) fn extract_post_comments_from_tl(
    discussion_dialog_id: i64,
    discussion_access_hash: Option<String>,
    discussion_title: String,
    root_msg_id: i32,
    resp: tl::enums::messages::Messages,
) -> PostCommentsThread {
    let (raw_msgs, raw_users, raw_chats, total_count) = match resp {
        tl::enums::messages::Messages::Messages(m) => {
            let cnt = m.messages.len() as i32;
            (m.messages, m.users, m.chats, cnt)
        }
        tl::enums::messages::Messages::Slice(m) => (m.messages, m.users, m.chats, m.count),
        tl::enums::messages::Messages::ChannelMessages(m) => {
            (m.messages, m.users, m.chats, m.count)
        }
        tl::enums::messages::Messages::NotModified(_) => (Vec::new(), Vec::new(), Vec::new(), 0),
    };
    let mut user_map: HashMap<i64, (String, String)> = HashMap::new();
    for u in raw_users {
        if let tl::enums::User::User(raw) = u {
            let name = [
                raw.first_name.as_deref().unwrap_or(""),
                raw.last_name.as_deref().unwrap_or(""),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            let label = if name.is_empty() {
                format!("用户 {}", raw.id)
            } else {
                name
            };
            user_map.insert(raw.id, (label, raw.username.unwrap_or_default()));
        }
    }
    let mut chat_map: HashMap<(bool, i64), (String, String)> = HashMap::new();
    for c in raw_chats {
        match c {
            tl::enums::Chat::Channel(ch) => {
                chat_map.insert((true, ch.id), (ch.title, ch.username.unwrap_or_default()));
            }
            tl::enums::Chat::Chat(ch) => {
                chat_map.insert((false, ch.id), (ch.title, String::new()));
            }
            _ => {}
        }
    }
    let mut comments = Vec::with_capacity(raw_msgs.len());
    for raw in raw_msgs {
        if let tl::enums::Message::Message(m) = raw {
            let (sender_id, sender_name, sender_username) = match m.from_id {
                Some(tl::enums::Peer::User(pu)) => {
                    let (n, un) = user_map
                        .get(&pu.user_id)
                        .cloned()
                        .unwrap_or_else(|| (format!("用户 {}", pu.user_id), String::new()));
                    (Some(pu.user_id), n, un)
                }
                Some(tl::enums::Peer::Channel(pc)) => {
                    let (n, un) = chat_map
                        .get(&(true, pc.channel_id))
                        .cloned()
                        .unwrap_or_else(|| (format!("频道 {}", pc.channel_id), String::new()));
                    (Some(pc.channel_id), n, un)
                }
                Some(tl::enums::Peer::Chat(pc)) => {
                    let (n, un) = chat_map
                        .get(&(false, pc.chat_id))
                        .cloned()
                        .unwrap_or_else(|| (format!("群组 {}", pc.chat_id), String::new()));
                    (Some(pc.chat_id), n, un)
                }
                None => (
                    None,
                    m.post_author
                        .unwrap_or_else(|| if m.out { "我".into() } else { "频道评论".into() }),
                    String::new(),
                ),
            };
            let reply_to_id = match m.reply_to {
                Some(tl::enums::MessageReplyHeader::Header(h)) => h.reply_to_msg_id,
                _ => None,
            };
            let ts = m.date as i64;
            comments.push(PostCommentItem {
                id: m.id,
                date_ts: ts,
                date: format_unix_ts(ts),
                outgoing: m.out,
                sender_id,
                sender_name,
                sender_username,
                text: m.message,
                media_label: describe_raw_tl_media(m.media.as_ref()),
                reply_to_id,
            });
        }
    }
    comments.sort_by(|a, b| a.date_ts.cmp(&b.date_ts).then_with(|| a.id.cmp(&b.id)));
    PostCommentsThread {
        discussion_dialog_id,
        discussion_access_hash,
        discussion_title,
        root_msg_id,
        total_count: total_count.max(comments.len() as i32),
        comments,
    }
}

async fn resolve_post_discussion_context(
    client: &Client,
    channel_peer: PeerRef,
    post_msg_id: i32,
) -> AppResult<(Option<PeerRef>, i64, Option<String>, String, i32)> {
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client.invoke(&tl::functions::messages::GetDiscussionMessage {
            peer: channel_peer.into(),
            msg_id: post_msg_id,
        }),
    )
    .await
    .map_err(|_| AppError::bad_request("获取频道帖子讨论区超时"))?
    .map_err(|e| {
        let msg = safe_invocation_error(&e);
        if msg.contains("MSG_ID_INVALID") || msg.contains("CHANNEL_INVALID") {
            AppError::bad_request("该频道未绑定评论讨论群，或此消息不支持评论区")
        } else {
            AppError::bad_request(msg)
        }
    })?;
    let tl::enums::messages::DiscussionMessage::Message(dm) = resp;
    let root_msg = dm
        .messages
        .into_iter()
        .find_map(|m| match m {
            tl::enums::Message::Message(raw) => Some(raw),
            _ => None,
        })
        .ok_or_else(|| AppError::bad_request("该帖子尚未生成评论讨论线程"))?;
    let root_msg_id = root_msg.id;
    match root_msg.peer_id {
        tl::enums::Peer::Channel(pc) => {
            let (title, ah) = dm
                .chats
                .into_iter()
                .find_map(|c| match c {
                    tl::enums::Chat::Channel(ch) if ch.id == pc.channel_id => {
                        Some((ch.title, ch.access_hash))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| ("关联讨论群".to_string(), None));
            let disc_pid = PeerId::channel(pc.channel_id)
                .ok_or_else(|| AppError::bad_request("关联讨论群 ID 无效"))?;
            let disc_peer = ah.map(|hash| PeerRef {
                id: disc_pid,
                auth: PeerAuth::from_hash(hash),
            });
            let dialog_id = disc_pid.bot_api_dialog_id().unwrap_or(pc.channel_id);
            Ok((
                disc_peer,
                dialog_id,
                ah.map(|h| h.to_string()),
                title,
                root_msg_id,
            ))
        }
        tl::enums::Peer::Chat(pc) => {
            let title = dm
                .chats
                .into_iter()
                .find_map(|c| match c {
                    tl::enums::Chat::Chat(ch) if ch.id == pc.chat_id => Some(ch.title),
                    _ => None,
                })
                .unwrap_or_else(|| "关联讨论群".to_string());
            let disc_pid = PeerId::chat(pc.chat_id)
                .ok_or_else(|| AppError::bad_request("关联讨论群 ID 无效"))?;
            let disc_peer = Some(PeerRef {
                id: disc_pid,
                auth: PeerAuth::default(),
            });
            let dialog_id = disc_pid.bot_api_dialog_id().unwrap_or(-pc.chat_id);
            Ok((disc_peer, dialog_id, None, title, root_msg_id))
        }
        _ => Err(AppError::bad_request("未识别的讨论群对话类型")),
    }
}

/// 读取频道某条帖子（或讨论根帖）下的评论列表（`messages.getDiscussionMessage` + `messages.getReplies`）。
pub async fn fetch_post_comments(
    client: &Client,
    channel_peer: PeerRef,
    post_msg_id: i32,
    limit: usize,
) -> AppResult<PostCommentsThread> {
    if post_msg_id <= 0 {
        return Err(AppError::bad_request("无效的帖子消息 ID"));
    }
    let (_, disc_dialog_id, disc_ah, disc_title, root_msg_id) =
        resolve_post_discussion_context(client, channel_peer, post_msg_id).await?;
    let cap = limit.clamp(1, 100) as i32;
    let replies = tokio::time::timeout(
        Duration::from_secs(15),
        client.invoke(&tl::functions::messages::GetReplies {
            peer: channel_peer.into(),
            msg_id: post_msg_id,
            offset_id: 0,
            offset_date: 0,
            add_offset: 0,
            limit: cap,
            max_id: 0,
            min_id: 0,
            hash: 0,
        }),
    )
    .await
    .map_err(|_| AppError::bad_request("拉取帖子评论列表超时"))?
    .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(extract_post_comments_from_tl(
        disc_dialog_id,
        disc_ah,
        disc_title,
        root_msg_id,
        replies,
    ))
}

/// 在频道某条帖子的绑定讨论群中直接发表评论或回复指定评论（自动解析 `GetDiscussionMessage` + `reply_to`）。
pub async fn send_post_comment(
    client: &Client,
    channel_peer: PeerRef,
    post_msg_id: i32,
    text: &str,
    reply_to_comment_id: Option<i32>,
) -> AppResult<PostCommentItem> {
    if post_msg_id <= 0 {
        return Err(AppError::bad_request("无效的帖子消息 ID"));
    }
    let clean = text.trim();
    if clean.is_empty() {
        return Err(AppError::bad_request("评论内容不能为空"));
    }
    if clean.encode_utf16().count() > 4096 {
        return Err(AppError::bad_request("评论内容不能超过 4096 字符"));
    }
    let (disc_peer_opt, _, _, _, root_msg_id) =
        resolve_post_discussion_context(client, channel_peer, post_msg_id).await?;
    let disc_peer = disc_peer_opt.ok_or_else(|| {
        AppError::bad_request("无法获取关联讨论群的访问凭据（access_hash），请刷新对话列表后重试")
    })?;
    let reply_target = reply_to_comment_id.filter(|&id| id > 0).unwrap_or(root_msg_id);
    let input = InputMessage::new().text(clean).reply_to(Some(reply_target));
    let sent = tokio::time::timeout(
        Duration::from_secs(20),
        client.send_message(disc_peer, input),
    )
    .await
    .map_err(|_| AppError::bad_request("发送帖子评论超时"))?
    .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    let ts = sent.date().as_second();
    Ok(PostCommentItem {
        id: sent.id(),
        date_ts: ts,
        date: format_unix_ts(ts),
        outgoing: true,
        sender_id: sent.sender_id().and_then(|p| p.bare_id()),
        sender_name: "我".to_string(),
        sender_username: String::new(),
        text: sent.text().to_string(),
        media_label: String::new(),
        reply_to_id: Some(reply_target),
    })
}

/// 从 `messages.getScheduledHistory` 原始 TL 响应中提取待发定时消息并按预计发送时间升序排列。
pub(crate) fn extract_scheduled_messages_from_tl(
    resp: tl::enums::messages::Messages,
) -> Vec<ScheduledMessageItem> {
    let raw_msgs = match resp {
        tl::enums::messages::Messages::Messages(m) => m.messages,
        tl::enums::messages::Messages::Slice(m) => m.messages,
        tl::enums::messages::Messages::ChannelMessages(m) => m.messages,
        tl::enums::messages::Messages::NotModified(_) => Vec::new(),
    };
    let mut items = Vec::with_capacity(raw_msgs.len());
    for raw in raw_msgs {
        if let tl::enums::Message::Message(m) = raw {
            let ts = m.date as i64;
            items.push(ScheduledMessageItem {
                id: m.id,
                date_ts: ts,
                date: format_unix_ts(ts),
                text: m.message,
                media_label: describe_raw_tl_media(m.media.as_ref()),
            });
        }
    }
    items.sort_by(|a, b| a.date_ts.cmp(&b.date_ts).then_with(|| a.id.cmp(&b.id)));
    items
}

/// 读取指定对话中尚未到点发出的 Telegram 原生定时发送消息列表（`messages.getScheduledHistory`）。
pub async fn fetch_scheduled_messages(
    client: &Client,
    peer_ref: PeerRef,
) -> AppResult<Vec<ScheduledMessageItem>> {
    let req = tl::functions::messages::GetScheduledHistory {
        peer: peer_ref.into(),
        hash: 0,
    };
    let resp = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
        .await
        .map_err(|_| AppError::bad_request("读取定时发送队列超时"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(extract_scheduled_messages_from_tl(resp))
}

/// 取消/删除指定对话中单条尚未发出的 Telegram 原生定时发送消息（`messages.deleteScheduledMessages`）。
pub async fn delete_scheduled_message(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
) -> AppResult<()> {
    if msg_id <= 0 {
        return Err(AppError::bad_request("无效的定时消息 ID"));
    }
    let req = tl::functions::messages::DeleteScheduledMessages {
        peer: peer_ref.into(),
        id: vec![msg_id],
    };
    tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
        .await
        .map_err(|_| AppError::bad_request("撤回定时消息超时"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(())
}

/// 立即发出指定对话中单条待发 Telegram 原生定时消息（`messages.sendScheduledMessages`）。
pub async fn send_scheduled_message_now(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
) -> AppResult<()> {
    if msg_id <= 0 {
        return Err(AppError::bad_request("无效的定时消息 ID"));
    }
    let req = tl::functions::messages::SendScheduledMessages {
        peer: peer_ref.into(),
        id: vec![msg_id],
    };
    tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
        .await
        .map_err(|_| AppError::bad_request("立即发送定时消息超时"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
    Ok(())
}

/// Telegram `777000` 官方通知验证码消息条目。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountOtpMessage {
    pub id: i32,
    pub date: String,
    pub date_ts: i64,
    pub code: Option<String>,
    pub text: String,
}

/// 快速读取账号 `777000` 官方服务号最近若干条通知并提取 5–6 位登录验证码。
pub async fn fetch_account_otp_messages(
    client: &Client,
    cached_peer: Option<PeerRef>,
    limit: usize,
    cancel: &CancellationToken,
) -> AppResult<(Option<PeerRef>, Vec<AccountOtpMessage>)> {
    let cap = limit.clamp(1, 10);
    let mut target_peer = cached_peer;
    if target_peer.is_none() {
        let mut dialogs = client.iter_dialogs();
        let mut scanned = 0usize;
        while scanned < 150 {
            if cancel.is_cancelled() {
                return Err(AppError::bad_request("服务正在关闭，已中断读取验证码"));
            }
            let step = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取验证码")),
                r = tokio::time::timeout(Duration::from_secs(15), dialogs.next()) => r,
            };
            match step {
                Ok(Ok(Some(d))) => {
                    scanned += 1;
                    let pref = d.peer_ref();
                    if pref.id.bot_api_dialog_id() == Some(777000) {
                        target_peer = Some(pref);
                        break;
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => return Err(AppError::bad_request(safe_invocation_error(&e))),
                Err(_) => return Err(AppError::bad_request("读取 777000 官方对话超时")),
            }
        }
    }
    let Some(pref) = target_peer else {
        return Ok((None, Vec::new()));
    };
    let mut iter = client.iter_messages(pref);
    let mut items = Vec::with_capacity(cap);
    while items.len() < cap {
        if cancel.is_cancelled() {
            return Err(AppError::bad_request("服务正在关闭，已中断读取验证码"));
        }
        let step = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取验证码")),
            r = tokio::time::timeout(Duration::from_secs(15), iter.next()) => r,
        };
        match step {
            Ok(Ok(Some(msg))) => {
                let text = msg.text().trim().to_string();
                let ts = msg.date().as_second();
                let code = crate::api::history::extract_otp_from_text(&text);
                items.push(AccountOtpMessage {
                    id: msg.id(),
                    date: format_unix_ts(ts),
                    date_ts: ts,
                    code,
                    text: text.chars().take(1200).collect(),
                });
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                if items.is_empty() {
                    return Err(AppError::bad_request(safe_invocation_error(&e)));
                }
                break;
            }
            Err(_) => {
                if items.is_empty() {
                    return Err(AppError::bad_request("读取 777000 官方通知消息超时"));
                }
                break;
            }
        }
    }
    Ok((Some(pref), items))
}

/// 编辑自己已发送的单条文本消息（支持 plain / markdown / html 富文本，在线客服发现错字或补充说明时就地修正）。
pub async fn edit_dialog_message(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
    new_text: &str,
    parse_mode: &str,
) -> AppResult<()> {
    if msg_id <= 0 {
        return Err(AppError::bad_request("无效的消息 ID"));
    }
    let trimmed = new_text.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("修改后的消息内容不能为空"));
    }
    if trimmed.encode_utf16().count() > 4096 {
        return Err(AppError::bad_request("消息内容不能超过 4096 字符单位"));
    }
    let formatted = crate::telegram::broadcast_ops::build_formatted_message(trimmed, parse_mode);
    match tokio::time::timeout(
        Duration::from_secs(15),
        client.edit_message(peer_ref, msg_id, formatted),
    )
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) if crate::telegram::group_ops::is_telegram_not_modified_error(&e) => Ok(()),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("编辑消息超时，请稍后刷新确认")),
    }
}

/// 对会话内单条消息发送或取消（`emoji` 为空）Emoji 表态，支持客服/群运营真实拟人化快速互动。
pub async fn react_dialog_message(
    client: &Client,
    peer_ref: PeerRef,
    msg_id: i32,
    emoji: &str,
) -> AppResult<()> {
    if msg_id <= 0 {
        return Err(AppError::bad_request("无效的消息 ID"));
    }
    let clean = emoji.trim();
    if clean.chars().count() > 16 || clean.chars().any(char::is_control) {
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
    if msg_id <= 0 {
        return Err(AppError::bad_request("无效的消息 ID"));
    }
    let req = tl::functions::messages::UpdatePinnedMessage {
        silent,
        unpin,
        pm_oneside,
        peer: peer_ref.into(),
        id: msg_id,
    };
    match tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) if crate::telegram::group_ops::is_telegram_not_modified_error(&e) => Ok(()),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("置顶操作超时，请稍后重试")),
    }
}

/// 对单个对话执行 Telegram 原生管理动作：归档/取消归档、静音/取消静音、原生拉黑/解除拉黑用户。
/// 校验收件箱原生对话动作名称是否受支持（单一真源，供 API 与单测复用）。
pub fn is_valid_dialog_action(action: &str) -> bool {
    matches!(
        action.trim().to_ascii_lowercase().as_str(),
        "archive"
            | "unarchive"
            | "mute"
            | "unmute"
            | "pin"
            | "unpin"
            | "mark_unread"
            | "mark_read"
            | "clear_mentions_reactions"
            | "block"
            | "unblock"
            | "ttl_off"
            | "ttl_1d"
            | "ttl_7d"
            | "ttl_30d"
    )
}

pub async fn perform_dialog_action(
    client: &Client,
    peer_ref: PeerRef,
    action: &str,
    max_id: Option<i32>,
) -> AppResult<&'static str> {
    let action_norm = action.trim().to_ascii_lowercase();
    match action_norm.as_str() {
        "archive" | "unarchive" => {
            let folder_id = if action_norm == "archive" { 1 } else { 0 };
            let req = tl::functions::folders::EditPeerFolders {
                folder_peers: vec![tl::enums::InputFolderPeer::Peer(
                    tl::types::InputFolderPeer {
                        peer: peer_ref.into(),
                        folder_id,
                    },
                )],
            };
            tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
                .await
                .map_err(|_| AppError::bad_request("归档操作超时，请稍后重试"))?
                .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
            Ok(if action_norm == "archive" {
                "归档对话"
            } else {
                "取消归档对话"
            })
        }
        "mute" | "unmute" => {
            let is_mute = action_norm == "mute";
            let req = tl::functions::account::UpdateNotifySettings {
                peer: tl::enums::InputNotifyPeer::Peer(tl::types::InputNotifyPeer {
                    peer: peer_ref.into(),
                }),
                settings: tl::enums::InputPeerNotifySettings::Settings(
                    tl::types::InputPeerNotifySettings {
                        show_previews: None,
                        silent: Some(is_mute),
                        mute_until: Some(if is_mute { i32::MAX } else { 0 }),
                        sound: None,
                        stories_muted: None,
                        stories_hide_sender: None,
                        stories_sound: None,
                    },
                ),
            };
            tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
                .await
                .map_err(|_| AppError::bad_request("静音设置超时，请稍后重试"))?
                .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
            Ok(if is_mute {
                "静音对话通知"
            } else {
                "取消静音通知"
            })
        }
        "block" => {
            if peer_ref.id.kind() != PeerKind::User {
                return Err(AppError::bad_request("仅私聊个人/机器人支持 Telegram 原生拉黑"));
            }
            if peer_ref.id.bot_api_dialog_id() == Some(777000) {
                return Err(AppError::bad_request("禁止拉黑 Telegram 777000 官方通知号"));
            }
            let req = tl::functions::contacts::Block {
                my_stories_from: false,
                id: peer_ref.into(),
            };
            tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
                .await
                .map_err(|_| AppError::bad_request("原生拉黑超时，请稍后重试"))?
                .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
            Ok("Telegram 原生拉黑用户")
        }
        "pin" | "unpin" => {
            let pinned = action_norm == "pin";
            let req = tl::functions::messages::ToggleDialogPin {
                pinned,
                peer: tl::enums::InputDialogPeer::Peer(tl::types::InputDialogPeer {
                    peer: peer_ref.into(),
                }),
            };
            tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
                .await
                .map_err(|_| AppError::bad_request("置顶对话超时，请稍后重试"))?
                .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
            Ok(if pinned {
                "置顶此对话"
            } else {
                "取消置顶此对话"
            })
        }
        "mark_read" => {
            mark_dialog_read_with_max_id(client, peer_ref, max_id).await?;
            Ok("标记对话为已读")
        }
        "mark_unread" => {
            let req = tl::functions::messages::MarkDialogUnread {
                unread: true,
                parent_peer: None,
                peer: tl::enums::InputDialogPeer::Peer(tl::types::InputDialogPeer {
                    peer: peer_ref.into(),
                }),
            };
            tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
                .await
                .map_err(|_| AppError::bad_request("标记对话未读超时，请稍后重试"))?
                .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
            Ok("标记对话为未读")
        }
        "clear_mentions_reactions" => {
            let input_peer: tl::enums::InputPeer = peer_ref.into();
            let mentions_res = tokio::time::timeout(
                Duration::from_secs(15),
                client.invoke(&tl::functions::messages::ReadMentions {
                    peer: input_peer.clone(),
                    top_msg_id: None,
                }),
            )
            .await
            .map_err(|_| AppError::bad_request("清除 @提及 红点超时，请稍后重试"))?;
            let reactions_res = tokio::time::timeout(
                Duration::from_secs(15),
                client.invoke(&tl::functions::messages::ReadReactions {
                    peer: input_peer,
                    top_msg_id: None,
                    saved_peer_id: None,
                }),
            )
            .await
            .map_err(|_| AppError::bad_request("清除 ❤反应 红点超时，请稍后重试"))?;
            match (mentions_res, reactions_res) {
                (Ok(_), Ok(_)) => Ok("清空 @提及 与 ❤反应 红点"),
                (Ok(_), Err(_)) => Ok("已清空 @提及 红点"),
                (Err(_), Ok(_)) => Ok("已清空 ❤反应 红点"),
                (Err(e), Err(_)) => Err(AppError::bad_request(safe_invocation_error(&e))),
            }
        }
        "unblock" => {
            if peer_ref.id.kind() != PeerKind::User {
                return Err(AppError::bad_request("仅私聊个人/机器人支持解除 Telegram 原生拉黑"));
            }
            let req = tl::functions::contacts::Unblock {
                my_stories_from: false,
                id: peer_ref.into(),
            };
            tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
                .await
                .map_err(|_| AppError::bad_request("解除原生拉黑超时，请稍后重试"))?
                .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
            Ok("Telegram 解除拉黑用户")
        }
        other => {
            if let Some((period, label)) = parse_dialog_ttl_action(other) {
                if peer_ref.id.bot_api_dialog_id() == Some(777000) {
                    return Err(AppError::bad_request(
                        "不支持对 Telegram 777000 官方通知号设置消息自毁",
                    ));
                }
                let req = tl::functions::messages::SetHistoryTtl {
                    peer: peer_ref.into(),
                    period,
                };
                tokio::time::timeout(Duration::from_secs(15), client.invoke(&req))
                    .await
                    .map_err(|_| AppError::bad_request("设置消息定时自毁超时，请稍后重试"))?
                    .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
                Ok(label)
            } else {
                Err(AppError::bad_request(
                    "不支持的对话动作，仅支持 archive / unarchive / mute / unmute / pin / unpin / mark_unread / mark_read / clear_mentions_reactions / block / unblock / ttl_off / ttl_1d / ttl_7d / ttl_30d",
                ))
            }
        }
    }
}

/// 将单对话消息定时自毁动作名映射为 Telegram `messages.setHistoryTTL` 的秒数与中文说明。
pub(crate) fn parse_dialog_ttl_action(action: &str) -> Option<(i32, &'static str)> {
    match action.trim().to_ascii_lowercase().as_str() {
        "ttl_off" => Some((0, "关闭消息定时自毁")),
        "ttl_1d" => Some((86_400, "开启消息 24 小时自动销毁")),
        "ttl_7d" => Some((604_800, "开启消息 7 天自动销毁")),
        "ttl_30d" => Some((2_592_000, "开启消息 30 天自动销毁")),
        _ => None,
    }
}

/// 清洗用户输入的 `@username`、各形态 `t.me` / `t.me/s/` / `telegram.me` / `telegram.dog` 链接及 `tg://resolve?domain=` 深链
/// （含 BOM/零宽字符与大小写兼容，并严格拒绝非 Telegram 协议/域名链接与 Telegram 系统保留路径）。
pub(crate) fn normalize_telegram_username_input(raw_input: &str) -> String {
    fn strip_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
        let head = input.get(..prefix.len())?;
        if head.eq_ignore_ascii_case(prefix) {
            Some(&input[prefix.len()..])
        } else {
            None
        }
    }
    let finalize = |cand: &str| -> String {
        let clean = cand
            .trim_start_matches('@')
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .trim();
        if clean.is_empty() || crate::tasks::workers::is_telegram_reserved_path_segment(clean) {
            String::new()
        } else {
            clean.to_string()
        }
    };
    let mut s = raw_input
        .trim()
        .trim_matches(|c: char| matches!(c, '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'))
        .trim();
    if let Some(rest) = strip_ci(s, "tg://resolve?") {
        for part in rest.split('&') {
            if let Some((k, v)) = part.split_once('=') {
                if k.trim().eq_ignore_ascii_case("domain") {
                    return finalize(v.trim());
                }
            }
        }
        return String::new();
    }
    let had_scheme = s.contains("://");
    if had_scheme {
        if let Some(rest) = strip_ci(s, "https://").or_else(|| strip_ci(s, "http://")) {
            s = rest;
        } else {
            return String::new();
        }
    }
    if let Some(rest) = strip_ci(s, "www.") {
        s = rest;
    }
    let mut matched_tg_domain = false;
    for domain in ["t.me/", "telegram.me/", "telegram.dog/"] {
        if let Some(rest) = strip_ci(s, domain) {
            s = rest;
            matched_tg_domain = true;
            if let Some(after_s) = strip_ci(s, "s/") {
                s = after_s;
            }
            break;
        }
    }
    if !matched_tg_domain {
        let host_part = s.split(['/', '?', '#']).next().unwrap_or("");
        let host_lower = host_part.to_ascii_lowercase();
        let sub_len = host_lower
            .strip_suffix(".t.me")
            .or_else(|| host_lower.strip_suffix(".telegram.me"))
            .or_else(|| host_lower.strip_suffix(".telegram.dog"))
            .filter(|sub| !sub.is_empty() && !sub.contains('.') && !sub.eq_ignore_ascii_case("www"))
            .map(str::len);
        if let Some(n) = sub_len {
            return finalize(&host_part[..n]);
        }
    }
    if had_scheme && !matched_tg_domain {
        return String::new();
    }
    finalize(s)
}

/// 识别并清洗用于 `contacts.resolvePhone` 的国际手机号输入（仅识别以 `+` 开头的纯号码格式如 `+86 138-0000-0000`，
/// 绝不误判 `t.me/+hash` 群邀请链接，返回不含 `+` 的 7–15 位纯数字）。
pub fn normalize_telegram_phone_input(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'
            )
        })
        .map(|c| if c == '\u{ff0b}' { '+' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    let rest = trimmed.strip_prefix('+')?;
    if rest.is_empty()
        || !rest
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '(' | ')' | '.'))
    {
        return None;
    }
    let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
    if (7..=15).contains(&digits.len())
        && digits
            .as_bytes()
            .first()
            .is_some_and(|&b| (b'1'..=b'9').contains(&b))
    {
        Some(digits)
    } else {
        None
    }
}

/// 识别「收藏夹 (Saved Messages)」快捷别名（`me` / `self` / `saved` / `saved_messages` / `收藏夹`，不区分大小写）。
pub fn is_saved_messages_alias(raw: &str) -> bool {
    let cleaned = raw.trim().trim_start_matches('@').to_ascii_lowercase();
    matches!(
        cleaned.as_str(),
        "me" | "self" | "saved" | "saved_messages" | "savedmessages" | "收藏夹"
    )
}

/// Resolve a `@username`, `t.me/username`, `+international_phone`, or Saved Messages alias (`me`/`self`/`saved`) to open or start a dialog.
pub async fn resolve_peer_to_dialog(
    client: &Client,
    raw_input: &str,
) -> AppResult<(DialogSummary, PeerRef)> {
    let now_ts = chrono::Utc::now().timestamp();

    // 优先支持「收藏夹 (Saved Messages)」别名直达（无需遍历全部对话，直接取 client.get_me()）
    if is_saved_messages_alias(raw_input) {
        let me = tokio::time::timeout(Duration::from_secs(15), client.get_me())
            .await
            .map_err(|_| AppError::bad_request("获取当前账号收藏夹信息超时"))?
            .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
        let bare = me
            .id()
            .bare_id()
            .ok_or_else(|| AppError::bad_request("无法获取当前账号用户 ID"))?;
        let pid = PeerId::user(bare)
            .ok_or_else(|| AppError::bad_request("无效的当前账号用户 ID"))?;
        let (ah, phone_raw) = match &me.raw {
            tl::enums::User::User(raw) => (raw.access_hash, raw.phone.clone().unwrap_or_default()),
            tl::enums::User::Empty(_) => (None, String::new()),
        };
        let pref = PeerRef {
            id: pid,
            auth: PeerAuth::from_hash(ah.unwrap_or(0)),
        };
        let phone = if phone_raw.is_empty() || phone_raw.starts_with('+') {
            phone_raw
        } else {
            format!("+{phone_raw}")
        };
        let summary = DialogSummary {
            dialog_id: bare,
            access_hash: ah.map(|h| h.to_string()),
            dialog_type: "private".to_string(),
            peer_kind: "user".to_string(),
            title: "收藏夹 (Saved Messages)".to_string(),
            username: me.username().unwrap_or_default().to_string(),
            phone,
            is_bot: false,
            is_official: false,
            is_self: true,
            unread_count: 0,
            pinned: false,
            archived: false,
            can_send: true,
            last_message_id: 0,
            last_message_text: String::new(),
            last_message_time: String::new(),
            last_message_ts: 0,
        };
        return Ok((summary, pref));
    }

    // 优先支持以 `+` 开头的国际手机号解析（contacts.resolvePhone）
    if let Some(phone_digits) = normalize_telegram_phone_input(raw_input) {
        let rp = tokio::time::timeout(
            Duration::from_secs(20),
            client.invoke(&tl::functions::contacts::ResolvePhone {
                phone: phone_digits.clone(),
            }),
        )
        .await
        .map_err(|_| AppError::bad_request("按手机号查找用户超时"))?
        .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
        let tl::enums::contacts::ResolvedPeer::Peer(resolved) = rp;
        let target_uid = match resolved.peer {
            tl::enums::Peer::User(pu) => pu.user_id,
            _ => return Err(AppError::not_found(format!("未找到绑定手机号 +{phone_digits} 的用户"))),
        };
        let user = resolved
            .users
            .into_iter()
            .find_map(|u| match u {
                tl::enums::User::User(raw) if raw.id == target_uid => Some(raw),
                _ => None,
            })
            .ok_or_else(|| {
                AppError::not_found(format!("未找到绑定手机号 +{phone_digits} 的公开 Telegram 用户"))
            })?;
        let pid = PeerId::user(user.id)
            .ok_or_else(|| AppError::bad_request("解析到的目标用户 ID 无效"))?;
        let effective_ah = if user.is_self {
            user.access_hash.unwrap_or(0)
        } else if user.min {
            return Err(AppError::bad_request(
                "对方隐私设置仅返回受限访问凭据，无法直接发起私聊",
            ));
        } else {
            user.access_hash.ok_or_else(|| {
                AppError::bad_request("未能获取该手机号用户的有效访问凭据（access_hash）")
            })?
        };
        let pref = PeerRef {
            id: pid,
            auth: PeerAuth::from_hash(effective_ah),
        };
        let full_name = [
            user.first_name.as_deref().unwrap_or(""),
            user.last_name.as_deref().unwrap_or(""),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
        let is_official = user.id == 777000;
        let phone_fmt = match user.phone.as_deref().filter(|s| !s.is_empty()) {
            Some(p) if p.starts_with('+') => p.to_string(),
            Some(p) => format!("+{p}"),
            None => format!("+{phone_digits}"),
        };
        let summary = DialogSummary {
            dialog_id: user.id,
            access_hash: user.access_hash.map(|h| h.to_string()),
            dialog_type: if user.bot || is_official { "bot" } else { "private" }.to_string(),
            peer_kind: "user".to_string(),
            title: if full_name.is_empty() {
                phone_fmt.clone()
            } else {
                full_name
            },
            username: user.username.unwrap_or_default(),
            phone: phone_fmt,
            is_bot: user.bot,
            is_official,
            is_self: user.is_self,
            unread_count: 0,
            pinned: false,
            archived: false,
            can_send: !user.deleted && !is_official,
            last_message_id: 0,
            last_message_text: String::new(),
            last_message_time: String::new(),
            last_message_ts: 0,
        };
        return Ok((summary, pref));
    }

    let cleaned_owned = normalize_telegram_username_input(raw_input);
    let cleaned = cleaned_owned.as_str();
    if cleaned.len() < 3
        || cleaned.len() > 64
        || !cleaned
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(AppError::bad_request(
            "请输入有效的 @用户名（3–64 位字母/数字/下划线）或国际手机号（如 +8613800000000）",
        ));
    }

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

/// 将对话历史消息格式化为易读的结构化 Markdown 文档（`.md`，保留时间线、发送人、回复/转发引用与媒体标注）。
pub fn format_messages_as_markdown(
    title: &str,
    account_phone: &str,
    messages: &[ChatMessageItem],
) -> String {
    let mut out = String::new();
    let safe_title = title.replace(['\r', '\n'], " ");
    out.push_str(&format!("# {safe_title}\n\n"));
    out.push_str(&format!(
        "> **所属账号**：`{account_phone}` · **导出条数**：{} · **导出时间**：{}\n\n---\n\n",
        messages.len(),
        Local::now().format("%Y-%m-%d %H:%M:%S")
    ));

    for m in messages {
        let dir = if m.outgoing { "我" } else { m.sender_name.as_str() };
        let uname = if m.sender_username.is_empty() {
            String::new()
        } else {
            format!(" (`@{}`)", m.sender_username)
        };
        let mut meta_parts: Vec<String> = Vec::new();
        if let Some(rid) = m.reply_to_id {
            meta_parts.push(format!("↩ 回复 `#{rid}`"));
        }
        if !m.forwarded_from.is_empty() {
            meta_parts.push(format!("↪ 转发自 {}", m.forwarded_from.replace(['\r', '\n'], " ")));
        }
        let meta_suffix = if meta_parts.is_empty() {
            String::new()
        } else {
            format!(" · {}", meta_parts.join(" · "))
        };
        out.push_str(&format!(
            "### `{}` · **{}**{} · `#{}`{}\n\n",
            m.date,
            dir.replace(['\r', '\n'], " "),
            uname,
            m.id,
            meta_suffix
        ));
        if !m.media_label.is_empty() {
            out.push_str(&format!("_附件：{}_\n\n", m.media_label.replace(['\r', '\n'], " ")));
        }
        if !m.text.is_empty() {
            for line in m.text.lines() {
                out.push_str("> ");
                out.push_str(line);
                out.push('\n');
            }
            out.push('\n');
        }
    }
    out
}

/// 单个 CSV 单元格转义（RFC 4180 + 防 Excel/LibreOffice 公式注入：`=`/`+`/`-`/`@`/`\t`/`\r`/`\n` 前置单引号）。
fn escape_chat_csv_cell(raw: &str) -> String {
    let trimmed_start = raw.trim_start_matches([' ', '\t', '\r', '\n']);
    let neutralized = if trimmed_start.starts_with(['=', '+', '-', '@'])
        || raw.starts_with(['\t', '\r', '\n'])
    {
        format!("'{raw}")
    } else {
        raw.to_string()
    };
    if neutralized.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", neutralized.replace('"', "\"\""))
    } else {
        neutralized
    }
}

/// 将对话历史消息格式化为带 UTF-8 BOM 与防公式注入保护的 CSV 表格（Excel 直接双击无乱码）。
pub fn format_messages_as_csv(messages: &[ChatMessageItem]) -> String {
    let mut out = String::from("\u{FEFF}id,date,direction,sender_name,sender_username,reply_to_id,forwarded_from,media_label,text\r\n");
    for m in messages {
        let dir = if m.outgoing { "out" } else { "in" };
        let rid = m.reply_to_id.map(|v| v.to_string()).unwrap_or_default();
        let row = [
            m.id.to_string(),
            escape_chat_csv_cell(&m.date),
            dir.to_string(),
            escape_chat_csv_cell(&m.sender_name),
            escape_chat_csv_cell(&m.sender_username),
            rid,
            escape_chat_csv_cell(&m.forwarded_from),
            escape_chat_csv_cell(&m.media_label),
            escape_chat_csv_cell(&m.text),
        ];
        out.push_str(&row.join(","));
        out.push_str("\r\n");
    }
    out
}

/// Telegram 原生对话分组文件夹（Dialog Filter / Chatlist）结构。
#[derive(Debug, Clone, serde::Serialize)]
pub struct DialogFolderInfo {
    pub id: i32,
    pub title: String,
    pub emoticon: String,
    pub is_chatlist: bool,
    pub contacts: bool,
    pub non_contacts: bool,
    pub groups: bool,
    pub broadcasts: bool,
    pub bots: bool,
    pub exclude_muted: bool,
    pub exclude_read: bool,
    pub exclude_archived: bool,
    pub include_peer_ids: Vec<i64>,
    pub exclude_peer_ids: Vec<i64>,
    pub pinned_peer_ids: Vec<i64>,
}

fn input_peer_to_bot_dialog_id(peer: &tl::enums::InputPeer) -> Option<i64> {
    match peer {
        tl::enums::InputPeer::User(u) => Some(u.user_id),
        tl::enums::InputPeer::UserFromMessage(u) => Some(u.user_id),
        tl::enums::InputPeer::Channel(c) => (-1_000_000_000_000i64).checked_sub(c.channel_id),
        tl::enums::InputPeer::ChannelFromMessage(c) => {
            (-1_000_000_000_000i64).checked_sub(c.channel_id)
        }
        tl::enums::InputPeer::Chat(c) => c.chat_id.checked_neg(),
        _ => None,
    }
}

/// 从 `messages.getDialogFilters` 响应中提取用户自定义 Telegram 文件夹（含共享文件夹 Chatlist）。
pub(crate) fn extract_dialog_folders_from_tl(
    resp: tl::enums::messages::DialogFilters,
) -> Vec<DialogFolderInfo> {
    let tl::enums::messages::DialogFilters::Filters(wrapper) = resp;
    let mut out = Vec::new();
    for f in wrapper.filters {
        match f {
            tl::enums::DialogFilter::Filter(df) => {
                let tl::enums::TextWithEntities::Entities(t) = df.title;
                let title = t.text.trim().to_string();
                if title.is_empty() {
                    continue;
                }
                out.push(DialogFolderInfo {
                    id: df.id,
                    title,
                    emoticon: df.emoticon.unwrap_or_default(),
                    is_chatlist: false,
                    contacts: df.contacts,
                    non_contacts: df.non_contacts,
                    groups: df.groups,
                    broadcasts: df.broadcasts,
                    bots: df.bots,
                    exclude_muted: df.exclude_muted,
                    exclude_read: df.exclude_read,
                    exclude_archived: df.exclude_archived,
                    include_peer_ids: df
                        .include_peers
                        .iter()
                        .filter_map(input_peer_to_bot_dialog_id)
                        .collect(),
                    exclude_peer_ids: df
                        .exclude_peers
                        .iter()
                        .filter_map(input_peer_to_bot_dialog_id)
                        .collect(),
                    pinned_peer_ids: df
                        .pinned_peers
                        .iter()
                        .filter_map(input_peer_to_bot_dialog_id)
                        .collect(),
                });
            }
            tl::enums::DialogFilter::Chatlist(cl) => {
                let tl::enums::TextWithEntities::Entities(t) = cl.title;
                let title = t.text.trim().to_string();
                if title.is_empty() {
                    continue;
                }
                out.push(DialogFolderInfo {
                    id: cl.id,
                    title,
                    emoticon: cl.emoticon.unwrap_or_default(),
                    is_chatlist: true,
                    contacts: false,
                    non_contacts: false,
                    groups: false,
                    broadcasts: false,
                    bots: false,
                    exclude_muted: false,
                    exclude_read: false,
                    exclude_archived: false,
                    include_peer_ids: cl
                        .include_peers
                        .iter()
                        .filter_map(input_peer_to_bot_dialog_id)
                        .collect(),
                    exclude_peer_ids: Vec::new(),
                    pinned_peer_ids: cl
                        .pinned_peers
                        .iter()
                        .filter_map(input_peer_to_bot_dialog_id)
                        .collect(),
                });
            }
            tl::enums::DialogFilter::Default => {}
        }
    }
    out
}

/// 读取当前 Telegram 账号在服务端配置的原生聊天分组文件夹（`messages.getDialogFilters`）。
pub async fn fetch_account_dialog_folders(
    client: &Client,
    cancel: &CancellationToken,
) -> AppResult<Vec<DialogFolderInfo>> {
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取对话文件夹")),
        r = tokio::time::timeout(
            Duration::from_secs(15),
            client.invoke(&tl::functions::messages::GetDialogFilters {}),
        ) => r,
    };
    match res {
        Ok(Ok(resp)) => Ok(extract_dialog_folders_from_tl(resp)),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("读取 Telegram 对话文件夹超时")),
    }
}

/// 创建或更新 Telegram 原生聊天文件夹的配置（对应 `messages.updateDialogFilter`）。
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct SaveDialogFolderConfig {
    /// 可选：指定既有文件夹 ID（2..=255）执行更新；留空则自动分配下一个空闲 ID 新建
    #[serde(default)]
    pub id: Option<i32>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub emoticon: String,
    #[serde(default)]
    pub contacts: bool,
    #[serde(default)]
    pub non_contacts: bool,
    #[serde(default)]
    pub groups: bool,
    #[serde(default)]
    pub broadcasts: bool,
    #[serde(default)]
    pub bots: bool,
    #[serde(default)]
    pub exclude_muted: bool,
    #[serde(default)]
    pub exclude_read: bool,
    #[serde(default)]
    pub exclude_archived: bool,
}

/// 校验 Telegram 原生聊天文件夹参数（官方限制：标题 1–12 UTF-16 字符单位、ID 范围 2–255；新建文件夹至少勾选一种会话类别）。
pub(crate) fn validate_dialog_folder_config(cfg: &SaveDialogFolderConfig) -> AppResult<String> {
    let title = cfg.title.trim();
    if title.is_empty() || title.encode_utf16().count() > 12 {
        return Err(AppError::bad_request(
            "Telegram 文件夹名称不能为空且最多 12 个字符单位",
        ));
    }
    if title.chars().any(char::is_control) {
        return Err(AppError::bad_request("Telegram 文件夹名称不能包含换行或控制字符"));
    }
    if let Some(id) = cfg.id {
        if !(2..=255).contains(&id) {
            return Err(AppError::bad_request("文件夹 ID 必须在 2 到 255 之间"));
        }
    } else if !(cfg.contacts || cfg.non_contacts || cfg.groups || cfg.broadcasts || cfg.bots) {
        return Err(AppError::bad_request(
            "请至少勾选一种要包含的会话类型（联系人 / 非联系人私聊 / 群组 / 频道 / Bot）",
        ));
    }
    Ok(title.to_string())
}

/// 从现有文件夹列表中选取最小空闲的 Telegram Folder ID（2..=255）。
pub(crate) fn pick_next_free_dialog_folder_id(existing: &[DialogFolderInfo]) -> AppResult<i32> {
    let used: std::collections::HashSet<i32> = existing.iter().map(|f| f.id).collect();
    (2..=255)
        .find(|id| !used.contains(id))
        .ok_or_else(|| AppError::bad_request("当前账号的聊天文件夹数量已达到上限"))
}

/// 根据现有 Telegram 服务端原始文件夹列表构造更新后的 `DialogFilter`：
/// - 保护共享文件夹（`DialogFilter::Chatlist`）不被普通规则编辑覆盖导致分享链接失效；
/// - 编辑既有普通文件夹时完整保留其原有的 `pinned_peers`、`include_peers`、`exclude_peers`、`color` 与 `title_noanimate`，
///   避免仅修改名称或勾选开关时意外清空用户手动固定/包含/排除的会话。
pub(crate) fn build_updated_dialog_filter(
    existing_raw: &[tl::enums::DialogFilter],
    filter_id: i32,
    clean_title: String,
    cfg: &SaveDialogFolderConfig,
) -> AppResult<tl::enums::DialogFilter> {
    let mut prev_pinned = Vec::new();
    let mut prev_include = Vec::new();
    let mut prev_exclude = Vec::new();
    let mut prev_color = None;
    let mut prev_title_noanimate = false;

    for item in existing_raw {
        match item {
            tl::enums::DialogFilter::Chatlist(cl) if cl.id == filter_id => {
                return Err(AppError::bad_request(
                    "该文件夹为 Telegram 共享文件夹（Chatlist），不支持按普通规则文件夹覆盖编辑，以免破坏分享链接",
                ));
            }
            tl::enums::DialogFilter::Filter(prev) if prev.id == filter_id => {
                prev_pinned = prev.pinned_peers.clone();
                prev_include = prev.include_peers.clone();
                prev_exclude = prev.exclude_peers.clone();
                prev_color = prev.color;
                prev_title_noanimate = prev.title_noanimate;
                break;
            }
            _ => {}
        }
    }

    if !(cfg.contacts || cfg.non_contacts || cfg.groups || cfg.broadcasts || cfg.bots)
        && prev_include.is_empty()
        && prev_pinned.is_empty()
    {
        return Err(AppError::bad_request(
            "请至少勾选一种要包含的会话类型（联系人 / 非联系人私聊 / 群组 / 频道 / Bot）",
        ));
    }

    let clean_emoticon: String = cfg
        .emoticon
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(8)
        .collect();
    Ok(tl::enums::DialogFilter::Filter(tl::types::DialogFilter {
        contacts: cfg.contacts,
        non_contacts: cfg.non_contacts,
        groups: cfg.groups,
        broadcasts: cfg.broadcasts,
        bots: cfg.bots,
        exclude_muted: cfg.exclude_muted,
        exclude_read: cfg.exclude_read,
        exclude_archived: cfg.exclude_archived,
        title_noanimate: prev_title_noanimate,
        id: filter_id,
        title: tl::enums::TextWithEntities::Entities(tl::types::TextWithEntities {
            text: clean_title,
            entities: Vec::new(),
        }),
        emoticon: if clean_emoticon.is_empty() {
            None
        } else {
            Some(clean_emoticon)
        },
        color: prev_color,
        pinned_peers: prev_pinned,
        include_peers: prev_include,
        exclude_peers: prev_exclude,
    }))
}

/// 在 Telegram 服务端创建或更新原生聊天分组文件夹（`messages.updateDialogFilter`），返回生效的 `filter_id`。
/// 更新既有文件夹时会先拉取服务端原始配置并保留其 `pinned_peers` / `include_peers` / `exclude_peers` / `color`。
pub async fn upsert_account_dialog_folder(
    client: &Client,
    cfg: &SaveDialogFolderConfig,
    cancel: &CancellationToken,
) -> AppResult<i32> {
    let clean_title = validate_dialog_folder_config(cfg)?;
    let raw_resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断读取对话文件夹")),
        r = tokio::time::timeout(
            Duration::from_secs(15),
            client.invoke(&tl::functions::messages::GetDialogFilters {}),
        ) => r,
    };
    let tl::enums::messages::DialogFilters::Filters(wrapper) = match raw_resp {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => return Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => return Err(AppError::bad_request("读取 Telegram 对话文件夹超时")),
    };
    let filter_id = match cfg.id {
        Some(id) => id,
        None => {
            let existing = extract_dialog_folders_from_tl(
                tl::enums::messages::DialogFilters::Filters(wrapper.clone()),
            );
            pick_next_free_dialog_folder_id(&existing)?
        }
    };
    let filter = build_updated_dialog_filter(&wrapper.filters, filter_id, clean_title, cfg)?;
    let req = tl::functions::messages::UpdateDialogFilter {
        id: filter_id,
        filter: Some(filter),
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断保存对话文件夹")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(filter_id),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("保存 Telegram 对话文件夹超时")),
    }
}

/// 删除 Telegram 服务端指定的原生聊天分组文件夹（`messages.updateDialogFilter { filter: None }`）。
pub async fn delete_account_dialog_folder(
    client: &Client,
    filter_id: i32,
    cancel: &CancellationToken,
) -> AppResult<()> {
    if !(2..=255).contains(&filter_id) {
        return Err(AppError::bad_request("文件夹 ID 无效（需在 2..=255 之间）"));
    }
    let req = tl::functions::messages::UpdateDialogFilter {
        id: filter_id,
        filter: None,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断删除对话文件夹")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("删除 Telegram 对话文件夹超时")),
    }
}

/// 跨全号所有会话的 Telegram 全局历史消息搜索命中项（由 `messages.searchGlobal` 返回）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct GlobalSearchHit {
    pub msg_id: i32,
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    /// `"private"` | `"group"` | `"channel"` | `"bot"`
    pub dialog_type: String,
    /// `"user"` | `"chat"` | `"channel"`
    pub peer_kind: String,
    pub dialog_title: String,
    pub dialog_username: String,
    pub sender_name: String,
    pub outgoing: bool,
    pub text: String,
    pub date: String,
    pub date_ts: i64,
}

/// 解析 `messages.searchGlobal` 响应，自动关联所在会话标题、用户名、访问哈希与发送者昵称。
pub(crate) fn extract_global_search_hits(
    resp: tl::enums::messages::Messages,
) -> Vec<GlobalSearchHit> {
    let (messages, chats, users) = match resp {
        tl::enums::messages::Messages::Messages(m) => (m.messages, m.chats, m.users),
        tl::enums::messages::Messages::Slice(s) => (s.messages, s.chats, s.users),
        tl::enums::messages::Messages::ChannelMessages(c) => (c.messages, c.chats, c.users),
        tl::enums::messages::Messages::NotModified(_) => return Vec::new(),
    };
    let mut user_map: HashMap<i64, &tl::types::User> = HashMap::new();
    for u in &users {
        if let tl::enums::User::User(raw) = u {
            user_map.insert(raw.id, raw);
        }
    }
    let mut chat_map: HashMap<(bool, i64), &tl::enums::Chat> = HashMap::new();
    for c in &chats {
        match c {
            tl::enums::Chat::Channel(ch) => {
                chat_map.insert((true, ch.id), c);
            }
            tl::enums::Chat::ChannelForbidden(ch) => {
                chat_map.insert((true, ch.id), c);
            }
            tl::enums::Chat::Chat(ch) => {
                chat_map.insert((false, ch.id), c);
            }
            tl::enums::Chat::Forbidden(ch) => {
                chat_map.insert((false, ch.id), c);
            }
            _ => {}
        }
    }
    let user_display = |uid: i64| -> String {
        if let Some(u) = user_map.get(&uid) {
            let full = [
                u.first_name.as_deref().unwrap_or(""),
                u.last_name.as_deref().unwrap_or(""),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            if !full.is_empty() {
                return full;
            }
            if let Some(un) = u.username.as_deref().filter(|s| !s.is_empty()) {
                return format!("@{un}");
            }
        }
        format!("用户 {uid}")
    };

    let mut out = Vec::with_capacity(messages.len());
    for item in messages {
        let tl::enums::Message::Message(m) = item else {
            continue;
        };
        let (dialog_id, access_hash, dialog_type, peer_kind, dialog_title, dialog_username) =
            match &m.peer_id {
                tl::enums::Peer::User(pu) => {
                    let is_official = pu.user_id == 777000;
                    let (ah, dtype, uname) = if let Some(u) = user_map.get(&pu.user_id) {
                        (
                            u.access_hash.map(|h| h.to_string()),
                            if u.bot || is_official { "bot" } else { "private" },
                            u.username.clone().unwrap_or_default(),
                        )
                    } else {
                        (None, if is_official { "bot" } else { "private" }, String::new())
                    };
                    let title = if is_official {
                        "Telegram 官方通知 (777000)".to_string()
                    } else {
                        user_display(pu.user_id)
                    };
                    (
                        pu.user_id,
                        ah,
                        dtype.to_string(),
                        "user".to_string(),
                        title,
                        uname,
                    )
                }
                tl::enums::Peer::Channel(pc) => {
                    let (ah, dtype, title, uname) = match chat_map.get(&(true, pc.channel_id)) {
                        Some(tl::enums::Chat::Channel(ch)) => (
                            ch.access_hash.map(|h| h.to_string()),
                            if ch.broadcast { "channel" } else { "group" },
                            ch.title.clone(),
                            ch.username.clone().unwrap_or_default(),
                        ),
                        Some(tl::enums::Chat::ChannelForbidden(ch)) => (
                            Some(ch.access_hash.to_string()),
                            if ch.broadcast { "channel" } else { "group" },
                            ch.title.clone(),
                            String::new(),
                        ),
                        _ => (None, "group", format!("群组 {}", pc.channel_id), String::new()),
                    };
                    (
                        (-1_000_000_000_000i64).saturating_sub(pc.channel_id),
                        ah,
                        dtype.to_string(),
                        "channel".to_string(),
                        title,
                        uname,
                    )
                }
                tl::enums::Peer::Chat(pc) => {
                    let title = match chat_map.get(&(false, pc.chat_id)) {
                        Some(tl::enums::Chat::Chat(ch)) => ch.title.clone(),
                        Some(tl::enums::Chat::Forbidden(ch)) => ch.title.clone(),
                        _ => format!("群组 {}", pc.chat_id),
                    };
                    (
                        pc.chat_id.saturating_neg(),
                        None,
                        "group".to_string(),
                        "chat".to_string(),
                        title,
                        String::new(),
                    )
                }
            };
        let sender_name = if m.out {
            "我".to_string()
        } else {
            match m.from_id.as_ref() {
                Some(tl::enums::Peer::User(pu)) => user_display(pu.user_id),
                Some(tl::enums::Peer::Channel(pc)) => match chat_map.get(&(true, pc.channel_id)) {
                    Some(tl::enums::Chat::Channel(ch)) => ch.title.clone(),
                    _ => dialog_title.clone(),
                },
                _ => dialog_title.clone(),
            }
        };
        let date_ts = m.date as i64;
        let date = chrono::DateTime::from_timestamp(date_ts, 0)
            .map(|dt| {
                dt.with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_default();
        let hit_text: String = if m.message.trim().is_empty() {
            describe_raw_tl_media(m.media.as_ref())
        } else {
            m.message.chars().take(400).collect()
        };
        out.push(GlobalSearchHit {
            msg_id: m.id,
            dialog_id,
            access_hash,
            dialog_type,
            peer_kind,
            dialog_title,
            dialog_username,
            sender_name,
            outgoing: m.out,
            text: hit_text,
            date,
            date_ts,
        });
    }
    out
}

/// 校验并规范化跨会话全局搜索范围（支持 `all` / `private` / `group` / `channel` / `bot`）。
pub fn normalize_global_search_scope(raw: &str) -> AppResult<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "all" => Ok("all"),
        "private" => Ok("private"),
        "group" => Ok("group"),
        "channel" => Ok("channel"),
        "bot" => Ok("bot"),
        other => Err(AppError::bad_request(format!(
            "不支持的全局检索范围 '{other}'（支持 all / private / group / channel / bot）"
        ))),
    }
}

/// 在当前账号的全部私聊/群聊/频道中执行服务端全文检索（`messages.searchGlobal`）。
pub async fn search_account_messages_global(
    client: &Client,
    query: &str,
    scope: &str,
    limit: i32,
    cancel: &CancellationToken,
) -> AppResult<Vec<GlobalSearchHit>> {
    let clean_q: String = query.trim().chars().take(128).collect();
    if clean_q.is_empty() {
        return Err(AppError::bad_request("请输入全局检索关键词"));
    }
    let scope_norm = normalize_global_search_scope(scope)?;
    let req = tl::functions::messages::SearchGlobal {
        broadcasts_only: scope_norm == "channel",
        groups_only: scope_norm == "group",
        users_only: matches!(scope_norm, "private" | "bot"),
        folder_id: None,
        community: None,
        q: clean_q,
        filter: tl::enums::MessagesFilter::InputMessagesFilterEmpty,
        min_date: 0,
        max_date: 0,
        offset_rate: 0,
        offset_peer: tl::enums::InputPeer::Empty,
        offset_id: 0,
        limit: limit.clamp(1, 50),
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断全局消息检索")),
        r = tokio::time::timeout(Duration::from_secs(20), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(resp)) => {
            let mut hits = extract_global_search_hits(resp);
            if scope_norm == "bot" {
                hits.retain(|h| h.dialog_type == "bot");
            } else if scope_norm == "private" {
                hits.retain(|h| h.dialog_type == "private");
            }
            Ok(hits)
        }
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("跨会话全局检索超时")),
    }
}

/// 校验并保序去重待批量删除的消息 ID 列表（1–100 条正整数）。
pub(crate) fn sanitize_batch_delete_msg_ids(raw: &[i32]) -> AppResult<Vec<i32>> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for &id in raw {
        if id > 0 && seen.insert(id) {
            out.push(id);
            if out.len() > 100 {
                return Err(AppError::bad_request("单次批量删除最多支持 100 条消息"));
            }
        }
    }
    if out.is_empty() {
        return Err(AppError::bad_request("请至少选择一条需要删除的有效消息"));
    }
    Ok(out)
}

/// 单次 Telegram RPC 批量删除当前会话内的多条消息（1–100 条）。
pub async fn delete_dialog_messages_batch(
    client: &Client,
    peer_ref: PeerRef,
    msg_ids: &[i32],
    cancel: &CancellationToken,
) -> AppResult<usize> {
    let clean = sanitize_batch_delete_msg_ids(msg_ids)?;
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断批量删除消息")),
        r = tokio::time::timeout(Duration::from_secs(20), client.delete_messages(peer_ref, &clean)) => r,
    };
    match res {
        Ok(Ok(affected)) => Ok(affected),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("批量删除消息超时")),
    }
}

/// 一键取消当前对话中的全部置顶消息（`messages.unpinAllMessages`）。
pub async fn unpin_all_dialog_messages(
    client: &Client,
    peer_ref: PeerRef,
    cancel: &CancellationToken,
) -> AppResult<()> {
    let req = tl::functions::messages::UnpinAllMessages {
        peer: peer_ref.into(),
        top_msg_id: None,
        saved_peer_id: None,
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::bad_request("服务正在关闭，已中断取消全部置顶")),
        r = tokio::time::timeout(Duration::from_secs(15), client.invoke(&req)) => r,
    };
    match res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(AppError::bad_request(safe_invocation_error(&e))),
        Err(_) => Err(AppError::bad_request("取消全部置顶消息超时")),
    }
}
