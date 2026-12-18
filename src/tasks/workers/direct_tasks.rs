//! 私信触达类后台任务执行器（批量单发、多群发言者监控、关键词触发私信）。
//!
//! 采用生产者（读取号采集成员/监听群消息）与消费者（多发送号轮询池发信）异步解耦架构，
//! 通过共享 `Arc<Mutex<TaskRecord>>` 节流持久化任务统计，并依托全局防重账本避免重复触达。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::Local;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::models::{AccountRecord, DirectRecipient, TaskKind, TaskRecord};
use crate::tasks::TaskManager;
use crate::telegram::broadcast_ops::{
    ResolvedForward, preload_content_images, resolve_forward_source,
};
use crate::telegram::client::ManagedClient;
use crate::telegram::direct_ops::{
    DirectSendOutcome, find_group_for_direct, resolve_recipient_peer, send_one_direct,
    stream_group_members, watch_chat_authors,
};
use crate::telegram::group_ops::load_dialog_map;
use crate::telegram::limiter::{pick_interval, sleep_with_countdown};

use super::DirectTaskConfig;

// ---------- 9. Direct Messages (Batch Members / Multi-Group Chat Watch / Keyword Watch / Sender Pool) ----------

/// 发送账号轮询池中的单账号运行状态（含懒连接客户端、今日已发计数、图片复用缓存与熔断原因）。
struct SenderPoolEntry {
    account: AccountRecord,
    same_as_reader: bool,
    managed: Option<ManagedClient>,
    client: Option<grammers_client::Client>,
    uid: i64,
    forward_src: Option<ResolvedForward>,
    photo_cache: HashMap<usize, grammers_client::media::Media>,
    sent_today: usize,
    sent_day: String,
    retired_reason: Option<String>,
}

/// 执行批量单发 / 多群发言监控 / 关键词触发私信任务（生产者-消费者管线 + 全局防重账本）。
pub(super) async fn run_direct(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: DirectTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    let preloaded_images = match preload_content_images(&mgr.uploads_dir, &cfg.content).await {
        Ok(imgs) => imgs,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &e.to_string());
            return;
        }
    };

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let Some(reader_acc) = mgr.storage.get_account(&cfg.reader_account_id).ok().flatten() else {
        mgr.finish_worker(task, "异常结束", "读取账号不存在或已移除");
        return;
    };

    // Build sender account pool (multi-account pool OR fallback single sender_account_id)
    let mut raw_sender_ids: Vec<String> = cfg
        .sender_account_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_sender_ids.is_empty() {
        if cfg.sender_account_id.trim().is_empty() {
            raw_sender_ids.push(cfg.reader_account_id.clone());
        } else {
            raw_sender_ids.push(cfg.sender_account_id.clone());
        }
    }
    let mut unique_sender_ids = Vec::new();
    let mut seen_sids = HashSet::new();
    for sid in raw_sender_ids {
        if seen_sids.insert(sid.clone()) {
            unique_sender_ids.push(sid);
        }
    }

    // Connect reader
    mgr.evict_history_account(&reader_acc.id).await;
    let reader_managed = match ManagedClient::connect_account(&reader_acc, &settings).await {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("读取账号连接失败: {e}"));
            return;
        }
    };
    if let Err(e) = reader_managed.ensure_authorized().await {
        mgr.finish_worker(task, "账号异常停止", &format!("读取账号登录失效: {e}"));
        return;
    }
    let reader_me = match tokio::time::timeout(
        Duration::from_secs(20),
        reader_managed.client.get_me(),
    )
    .await
    {
        Ok(Ok(u)) => u,
        Ok(Err(e)) => {
            mgr.finish_worker(
                task,
                "异常结束",
                &format!("读取账号信息失败: {}", crate::error::safe_invocation_error(&e)),
            );
            return;
        }
        Err(_) => {
            mgr.finish_worker(task, "连接异常停止", "读取账号信息超时（20s）");
            return;
        }
    };
    let reader_uid = reader_me.id().bare_id().unwrap_or(0);

    // 从当日成功操作日志预热每个发送账号的今日已发私信计数，确保容器重启或断点续跑后仍严格遵守单号日限额
    let today_ymd = Local::now().format("%Y-%m-%d").to_string();
    let mut today_sent_by_phone: HashMap<String, usize> = HashMap::new();
    if cfg.daily_limit_per_account > 0 {
        let log_filter = crate::storage::LogFilter {
            state: Some("成功".into()),
            date_from: Some(today_ymd.clone()),
            ..Default::default()
        };
        if let Ok(logs) = mgr.storage.query_logs(&log_filter, 50_000) {
            for l in logs {
                if l.op.contains("单发") || l.op.contains("私发") || l.op.contains("关键词") {
                    *today_sent_by_phone.entry(l.phone).or_insert(0) += 1;
                }
            }
        }
    }

    // Initialize sender pool entries
    let mut sender_pool: Vec<SenderPoolEntry> = Vec::new();
    for sid in unique_sender_ids {
        let same = sid == cfg.reader_account_id;
        let Some(acc) = (if same {
            Some(reader_acc.clone())
        } else {
            mgr.storage.get_account(&sid).ok().flatten()
        }) else {
            continue;
        };
        let initial_sent = today_sent_by_phone.get(&acc.phone).copied().unwrap_or(0);
        sender_pool.push(SenderPoolEntry {
            account: acc,
            same_as_reader: same,
            managed: None,
            client: if same {
                Some(reader_managed.client.clone())
            } else {
                None
            },
            uid: if same { reader_uid } else { 0 },
            forward_src: None,
            photo_cache: HashMap::new(),
            sent_today: initial_sent,
            sent_day: today_ymd.clone(),
            retired_reason: None,
        });
    }
    if sender_pool.is_empty() {
        mgr.finish_worker(task, "异常结束", "发送账号均不存在或已移除");
        return;
    }

    let is_custom_list = task.kind == TaskKind::DirectList;
    let is_watch = cfg.watch_options.is_some();

    let mut resolved_groups = Vec::new();
    if !is_custom_list {
        // Locate all target groups on reader client (primary + extra_groups)
        let mut group_specs: Vec<(i64, String)> = vec![(cfg.group_id, cfg.group_title.clone())];
        let mut seen_gids: HashSet<i64> = HashSet::from([cfg.group_id]);
        for (gid, gtitle) in &cfg.extra_groups {
            if seen_gids.insert(*gid) {
                group_specs.push((*gid, gtitle.clone()));
            }
        }

        for (gid, _gtitle) in &group_specs {
            match find_group_for_direct(&reader_managed.client, *gid, !is_watch, cancel).await {
                Ok((_info, peer)) => resolved_groups.push((*gid, peer)),
                Err(e) => {
                    if resolved_groups.is_empty() && group_specs.len() == 1 {
                        mgr.finish_worker(task, "失败停止", &e.to_string());
                        return;
                    }
                }
            }
        }
        if resolved_groups.is_empty() {
            mgr.finish_worker(task, "失败停止", "所选群组均不可读取");
            return;
        }
    }

    let (tx, mut rx) = mpsc::channel::<DirectRecipient>(256);
    let prod_cancel = cancel.child_token();

    // Collect own UIDs (reader + already-known senders)
    let mut own_ids = HashSet::new();
    if reader_uid > 0 {
        own_ids.insert(reader_uid);
    }

    // Shared task state between producer(s) and consumer to prevent read-modify-write overwrite races
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    // 使用 Option<Instant> 替代 `Instant::now() - 10s`，避免刚开机不满 10 秒的容器/主机出现下溢 Panic
    let last_stats_persist = Arc::new(StdMutex::new(None::<std::time::Instant>));

    // Spawn producer task(s) (custom target list OR multi-group watch OR single-group member streaming)
    let mut producer_handles = Vec::new();
    let agg_stats = Arc::new(StdMutex::new(HashMap::<i64, crate::telegram::direct_ops::ReadProgress>::new()));

    if is_custom_list {
        let mgr_prod = Arc::clone(mgr);
        let task_lock_prod = Arc::clone(&task_lock);
        let task_id_prod = task.id.clone();
        let reader_acc_id_prod = reader_acc.id.clone();
        let reader_label_prod = reader_acc.display_label();
        let reader_client_clone = reader_managed.client.clone();
        let targets_list = cfg.custom_targets.clone();
        let tx_clone = tx.clone();
        let p_cancel = prod_cancel.clone();
        producer_handles.push(tokio::spawn(async move {
            let mut prog = crate::telegram::direct_ops::ReadProgress {
                phase: "解析指定名单".into(),
                ..Default::default()
            };
            let mut seen_uid = HashSet::new();
            let mut resolve_calls = 0usize;
            for (list_idx, raw) in targets_list.into_iter().enumerate() {
                if p_cancel.is_cancelled() {
                    break;
                }
                let mut item = raw.trim().to_string();
                if item.is_empty() {
                    continue;
                }
                prog.scanned += 1;
                for prefix in ["https://t.me/", "http://t.me/", "t.me/", "@"] {
                    if let Some(rest) = item.strip_prefix(prefix) {
                        item = rest.to_string();
                    }
                }
                let token = item.split(['/', '?', '#', ',', ' ']).next().unwrap_or("").trim();
                if token.is_empty() {
                    prog.filtered += 1;
                    continue;
                }
                if let Ok(uid) = token.parse::<i64>() {
                    if uid <= 0 || uid == reader_uid || !seen_uid.insert(uid) {
                        prog.duplicate += 1;
                        continue;
                    }
                    let rec = DirectRecipient {
                        user_id: uid,
                        access_hash: None,
                        name: format!("用户 {uid}"),
                        username: String::new(),
                        min: false,
                    };
                    if tx_clone.send(rec).await.is_err() {
                        break;
                    }
                } else {
                    // 连续批量解析 @username 时增加 350ms 轻量节流，防止短时间密集调用 ResolveUsername 触发限流
                    if resolve_calls > 0 {
                        tokio::select! {
                            _ = p_cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_millis(350)) => {}
                        }
                    }
                    resolve_calls += 1;
                    let item_key = format!("list_resolve:{list_idx}:{token}");
                    // 若解析 @用户名 命中 FloodWait，同步写入限流器并按服务端要求退避后自动重试一次，避免整份名单批量报错
                    let mut attempt = 0u8;
                    let resolved_res = loop {
                        let r = tokio::time::timeout(
                            Duration::from_secs(15),
                            reader_client_clone.resolve_username(token),
                        )
                        .await;
                        if let Ok(Err(ref inv_err)) = r {
                            if attempt == 0 {
                                if let Some(wk) = crate::error::extract_wait_error(inv_err) {
                                    mgr_prod.limiter.defer(&reader_acc_id_prod, token, wk);
                                    let wait_secs = match wk {
                                        crate::error::WaitKind::FloodWait(s)
                                        | crate::error::WaitKind::SlowModeWait(s) => s.min(120),
                                    };
                                    let cont = sleep_with_countdown(wait_secs, &p_cancel, |rem| {
                                        let mut t = task_lock_prod.lock().unwrap();
                                        t.countdown = if rem > 0 {
                                            format!("解析用户名限流等待 {rem}s")
                                        } else {
                                            String::new()
                                        };
                                        mgr_prod.emit_task_countdown(&t);
                                    })
                                    .await;
                                    if cont {
                                        attempt += 1;
                                        continue;
                                    }
                                }
                            }
                        }
                        break r;
                    };
                    match resolved_res
                    {
                        Ok(Ok(Some(grammers_client::peer::Peer::User(u)))) => {
                            if u.is_bot() {
                                prog.bots += 1;
                                prog.filtered += 1;
                                mgr_prod.record_item(
                                    &task_id_prod,
                                    &item_key,
                                    (list_idx + 1) as i64,
                                    &reader_label_prod,
                                    format!("@{token}"),
                                    "跳过",
                                    "目标是机器人账号，已自动跳过",
                                );
                                continue;
                            }
                            let Some(uid) = u.id().bare_id() else {
                                prog.unavailable += 1;
                                continue;
                            };
                            if uid == reader_uid || !seen_uid.insert(uid) {
                                prog.duplicate += 1;
                                continue;
                            }
                            let access_hash = match &u.raw {
                                grammers_tl_types::enums::User::User(raw) => raw.access_hash,
                                grammers_tl_types::enums::User::Empty(_) => None,
                            };
                            let rec = DirectRecipient {
                                user_id: uid,
                                access_hash,
                                name: u.full_name(),
                                username: u.username().unwrap_or(token).to_string(),
                                min: false,
                            };
                            if tx_clone.send(rec).await.is_err() {
                                break;
                            }
                        }
                        Ok(Ok(Some(_))) => {
                            prog.unavailable += 1;
                            prog.filtered += 1;
                            mgr_prod.record_item(
                                &task_id_prod,
                                &item_key,
                                (list_idx + 1) as i64,
                                &reader_label_prod,
                                format!("@{token}"),
                                "跳过",
                                "目标为群组或频道，非个人用户",
                            );
                        }
                        Ok(Ok(None)) => {
                            prog.unavailable += 1;
                            prog.filtered += 1;
                            mgr_prod.record_item(
                                &task_id_prod,
                                &item_key,
                                (list_idx + 1) as i64,
                                &reader_label_prod,
                                format!("@{token}"),
                                "失败",
                                "未找到该 @用户名（可能不存在或已更名）",
                            );
                        }
                        Ok(Err(e)) => {
                            prog.unavailable += 1;
                            prog.filtered += 1;
                            let reason = crate::error::safe_invocation_error(&e);
                            mgr_prod.record_item(
                                &task_id_prod,
                                &item_key,
                                (list_idx + 1) as i64,
                                &reader_label_prod,
                                format!("@{token}"),
                                "失败",
                                format!("解析用户名失败：{reason}"),
                            );
                        }
                        Err(_) => {
                            prog.unavailable += 1;
                            prog.filtered += 1;
                            mgr_prod.record_item(
                                &task_id_prod,
                                &item_key,
                                (list_idx + 1) as i64,
                                &reader_label_prod,
                                format!("@{token}"),
                                "失败",
                                "解析用户名超时（15s）",
                            );
                        }
                    }
                }
                let mut t = task_lock_prod.lock().unwrap();
                t.stats = serde_json::to_value(&prog).unwrap_or_default();
                mgr_prod.emit_task_countdown(&t);
            }
            prog.read_complete = true;
            prog.phase = "名单解析完成".into();
            let mut t = task_lock_prod.lock().unwrap();
            t.stats = serde_json::to_value(&prog).unwrap_or_default();
            mgr_prod.save_task_snapshot(&mut t);
            Ok::<(), crate::error::AppError>(())
        }));
    } else {
    for (gid, group_peer) in resolved_groups {
        let mgr_prod = Arc::clone(mgr);
        let task_lock_prod = Arc::clone(&task_lock);
        let last_persist_prod = Arc::clone(&last_stats_persist);
        let reader_client_clone = reader_managed.client.clone();
        let watch_opts = cfg.watch_options.clone();
        let own_ids_clone = own_ids.clone();
        let tx_clone = tx.clone();
        let p_cancel = prod_cancel.clone();
        let agg_clone = Arc::clone(&agg_stats);

        producer_handles.push(tokio::spawn(async move {
            let update_prog = |prog: &crate::telegram::direct_ops::ReadProgress| {
                let merged = {
                    let mut map = agg_clone.lock().unwrap();
                    map.insert(gid, prog.clone());
                    let mut total = crate::telegram::direct_ops::ReadProgress {
                        phase: prog.phase.clone(),
                        read_complete: map.values().all(|p| p.read_complete),
                        ..Default::default()
                    };
                    for p in map.values() {
                        total.scanned += p.scanned;
                        total.filtered += p.filtered;
                        total.duplicate += p.duplicate;
                        total.bots += p.bots;
                        total.unavailable += p.unavailable;
                        total.matched += p.matched;
                        total.unmatched += p.unmatched;
                    }
                    total
                };
                let should_persist = {
                    let mut lp = last_persist_prod.lock().unwrap();
                    if merged.read_complete
                        || lp
                            .map(|t| t.elapsed() >= Duration::from_secs(2))
                            .unwrap_or(true)
                    {
                        *lp = Some(std::time::Instant::now());
                        true
                    } else {
                        false
                    }
                };
                let mut t = task_lock_prod.lock().unwrap();
                t.stats = serde_json::to_value(&merged).unwrap_or_default();
                if should_persist {
                    mgr_prod.save_task_snapshot(&mut t);
                } else {
                    mgr_prod.emit_task_countdown(&t);
                }
            };

            if let Some(watch) = watch_opts {
                watch_chat_authors(
                    reader_client_clone,
                    group_peer,
                    own_ids_clone,
                    watch,
                    Arc::clone(&mgr_prod.storage),
                    tx_clone,
                    p_cancel,
                    update_prog,
                )
                .await
            } else {
                stream_group_members(
                    reader_client_clone,
                    group_peer,
                    reader_uid,
                    tx_clone,
                    p_cancel,
                    update_prog,
                )
                .await
            }
        }));
    }
    }
    drop(tx);

    let mut seq = 0i64;
    let mut sent_any = false;
    let mut seen_this_task: HashSet<i64> = HashSet::new();
    // 发言者监控、关键词检测与「指定名单私发」均接入全局防重账本与黑名单保护
    let use_ledger = is_watch || is_custom_list;
    let mut rr_cursor: usize = 0;

    // Consumer loop with multi-sender pool rotation, daily cap & failover
    loop {
        let maybe_rec = tokio::select! {
            _ = cancel.cancelled() => None,
            r = rx.recv() => r,
        };
        let Some(rec) = maybe_rec else {
            break;
        };

        let key = format!("user:{}", rec.user_id);
        if skip_keys.contains(&key) || !seen_this_task.insert(rec.user_id) {
            continue;
        }
        seq += 1;
        {
            let mut t = task_lock.lock().unwrap();
            t.total = seq as usize;
        }
        let rec_label = if rec.username.is_empty() {
            format!("{} ({})", rec.name, rec.user_id)
        } else {
            format!("{} (@{})", rec.name, rec.username)
        };

        // Pick next healthy sender from pool (rotating round-robin)
        let cur_day = Local::now().format("%Y-%m-%d").to_string();
        let mut chosen_idx: Option<usize> = None;
        for attempt in 0..sender_pool.len() {
            let idx = (rr_cursor + attempt) % sender_pool.len();
            let entry = &mut sender_pool[idx];
            if entry.sent_day != cur_day {
                entry.sent_day = cur_day.clone();
                entry.sent_today = 0;
                if entry
                    .retired_reason
                    .as_deref()
                    .map(|r| r.contains("每日上限"))
                    .unwrap_or(false)
                {
                    entry.retired_reason = None;
                }
            }
            if entry.retired_reason.is_some() {
                continue;
            }
            if cfg.daily_limit_per_account > 0 && entry.sent_today >= cfg.daily_limit_per_account {
                entry.retired_reason = Some(format!("已达今日私信上限 ({} 条)", cfg.daily_limit_per_account));
                if !entry.same_as_reader {
                    entry.managed = None;
                    entry.client = None;
                }
                continue;
            }
            // Lazily connect non-reader senders & resolve forward source
            if entry.client.is_none() {
                mgr.evict_history_account(&entry.account.id).await;
                match ManagedClient::connect_account(&entry.account, &settings).await {
                    Ok(sm) => {
                        if let Err(e) = sm.ensure_authorized().await {
                            entry.retired_reason = Some(format!("登录失效: {e}"));
                            mgr.notify_alert(
                                "account_error",
                                format!("单发账号掉线 ({})", entry.account.display_label()),
                                e.to_string(),
                            );
                            continue;
                        }
                        if let Ok(Ok(me)) =
                            tokio::time::timeout(Duration::from_secs(20), sm.client.get_me()).await
                        {
                            entry.uid = me.id().bare_id().unwrap_or(0);
                        }
                        entry.client = Some(sm.client.clone());
                        entry.managed = Some(sm);
                    }
                    Err(e) => {
                        entry.retired_reason = Some(format!("连接失败: {e}"));
                        continue;
                    }
                }
            }
            if cfg.content.kind == "forward" && entry.forward_src.is_none() {
                let c = entry.client.as_ref().unwrap();
                match load_dialog_map(c, cancel).await {
                    Ok(dmap) => match resolve_forward_source(c, &cfg.content.link, &dmap).await {
                        Ok(f) => entry.forward_src = Some(f),
                        Err(e) => {
                            entry.retired_reason = Some(format!("无法读取转发来源: {e}"));
                            if !entry.same_as_reader {
                                entry.managed = None;
                                entry.client = None;
                            }
                            continue;
                        }
                    },
                    Err(e) => {
                        entry.retired_reason = Some(e.to_string());
                        if !entry.same_as_reader {
                            entry.managed = None;
                            entry.client = None;
                        }
                        continue;
                    }
                }
            }
            chosen_idx = Some(idx);
            rr_cursor = (idx + 1) % sender_pool.len();
            break;
        }

        let Some(s_idx) = chosen_idx else {
            let summary_reason = sender_pool
                .iter()
                .filter_map(|e| e.retired_reason.as_deref())
                .next()
                .unwrap_or("所有发送账号均已受限或达到今日上限");
            cancel.cancel();
            for h in producer_handles {
                let _ = h.await;
            }
            let st = if summary_reason.contains("限流") || summary_reason.contains("反垃圾") {
                "限流停止"
            } else if summary_reason.contains("每日上限") {
                "已完成"
            } else {
                "异常结束"
            };
            let mut t = task_lock.lock().unwrap().clone();
            mgr.finish_worker(&mut t, st, &format!("全部发送账号已停用：{summary_reason}"));
            *task = t;
            return;
        };

        let sender_label = sender_pool[s_idx].account.display_label();
        let sender_phone = sender_pool[s_idx].account.phone.clone();
        let sender_uid = sender_pool[s_idx].uid;
        let same_account = sender_pool[s_idx].same_as_reader;

        if rec.user_id == sender_uid {
            mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, "跳过", "成员是发送账号自身");
            continue;
        }

        if sent_any {
            let wait_secs = pick_interval(cfg.interval, cfg.interval_max);
            if wait_secs > 0 {
                if !sleep_with_countdown(wait_secs, cancel, |rem| {
                    let mut t = task_lock.lock().unwrap();
                    t.countdown = if rem > 0 { format!("{rem} 秒") } else { String::new() };
                    mgr.emit_task_countdown(&t);
                })
                .await
                {
                    break;
                }
            }
        }

        let recipient_peer = {
            let sc = sender_pool[s_idx].client.as_ref().unwrap();
            match resolve_recipient_peer(sc, &rec, same_account).await {
                Ok(p) => p,
                Err(reason) => {
                    mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, "跳过", &reason);
                    let mut t = task_lock.lock().unwrap();
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    continue;
                }
            }
        };

        if use_ledger {
            match mgr.storage.dedup_reserve(rec.user_id, sender_uid) {
                Ok(true) => {}
                Ok(false) => {
                    mgr.record_item(
                        &task.id,
                        &key,
                        seq,
                        &sender_label,
                        &rec_label,
                        "跳过",
                        "本地记录显示已发送或上次结果未确认",
                    );
                    continue;
                }
                Err(e) => {
                    let mut t = task_lock.lock().unwrap().clone();
                    mgr.finish_worker(&mut t, "异常结束", &format!("去重库写入失败: {e}"));
                    *task = t;
                    cancel.cancel();
                    for h in producer_handles {
                        let _ = h.await;
                    }
                    return;
                }
            }
        }

        mgr.record_item(
            &task.id,
            &key,
            seq,
            &sender_label,
            &rec_label,
            "发送中",
            "等待 Telegram 返回结果",
        );

        let outcome = {
            let entry = &mut sender_pool[s_idx];
            let sc = entry.client.as_ref().unwrap().clone();
            let fwd = entry.forward_src.clone();
            send_one_direct(
                &sc,
                recipient_peer,
                &cfg.content,
                &preloaded_images,
                seq as usize,
                &mut entry.photo_cache,
                fwd.as_ref(),
            )
            .await
        };
        sent_any = true;

        match outcome {
            DirectSendOutcome::Sent(note) => {
                sender_pool[s_idx].sent_today += 1;
                if use_ledger {
                    let _ = mgr.storage.dedup_mark_sent(rec.user_id);
                }
                mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, "成功", &note);
                mgr.append_log(&sender_phone, &format!("单发 · {rec_label}"), "成功", &note);
                if task.kind == TaskKind::DirectKeyword {
                    mgr.notify_alert(
                        "keyword_hit",
                        format!("关键词命中并已私发 ({})", task.name),
                        format!("目标用户：{rec_label}\n发送账号：{sender_label}"),
                    );
                }
            }
            DirectSendOutcome::Skipped(note) => {
                if use_ledger {
                    let _ = mgr.storage.dedup_release(rec.user_id);
                }
                mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, "跳过", &note);
            }
            DirectSendOutcome::FailedContinue(note) => {
                mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, "失败", &note);
                mgr.append_log(&sender_phone, &format!("单发 · {rec_label}"), "失败", &note);
            }
            DirectSendOutcome::StopWithReason(st, note) => {
                if use_ledger && st != "结果未知" {
                    let _ = mgr.storage.dedup_release(rec.user_id);
                }
                mgr.record_item(&task.id, &key, seq, &sender_label, &rec_label, &st, &note);
                mgr.append_log(&sender_phone, &format!("单发 · {rec_label}"), &st, &note);

                // 仅隔离当前异常发送号并立即释放其长连接与代理桥；若号池中仍有健康号则自动无缝接力
                sender_pool[s_idx].retired_reason = Some(note.clone());
                if !sender_pool[s_idx].same_as_reader {
                    sender_pool[s_idx].managed = None;
                    sender_pool[s_idx].client = None;
                }
                let remaining_healthy = sender_pool
                    .iter()
                    .filter(|e| e.retired_reason.is_none())
                    .count();
                if remaining_healthy == 0 {
                    cancel.cancel();
                    for h in producer_handles {
                        let _ = h.await;
                    }
                    let final_st = if note.contains("限流") || note.contains("反垃圾") {
                        "限流停止"
                    } else {
                        "异常结束"
                    };
                    let mut t = task_lock.lock().unwrap().clone();
                    mgr.finish_worker(&mut t, final_st, &note);
                    *task = t;
                    return;
                } else {
                    let ev = if note.contains("限流") || note.contains("反垃圾") {
                        "rate_limit"
                    } else {
                        "account_error"
                    };
                    mgr.notify_alert(
                        ev,
                        format!("单发号池自动切换 ({sender_label})"),
                        format!("原因：{note}\n剩余可用发送账号：{remaining_healthy} 个，任务继续运行。"),
                    );
                }
            }
        }

        {
            let mut t = task_lock.lock().unwrap();
            mgr.recount_task_from_items(&mut t);
            t.summary = format!(
                "已处理 {} · 成功 {} · 失败/跳过 {}",
                t.processed,
                t.succeeded,
                t.failed + t.skipped
            );
            mgr.save_task_snapshot(&mut t);
        }
    }

    cancel.cancel();
    let mut first_prod_err = None;
    for h in producer_handles {
        if let Ok(Err(e)) = h.await {
            if first_prod_err.is_none() {
                first_prod_err = Some(e);
            }
        }
    }

    *task = task_lock.lock().unwrap().clone();

    if let Some(prod_err) = first_prod_err {
        mgr.finish_worker(task, "异常结束", &prod_err.to_string());
        return;
    }

    mgr.recount_task_from_items(task);
    if is_watch {
        mgr.finish_worker(
            task,
            "已停止",
            &format!(
                "监控任务已停止：成功 {}，失败 {}，跳过 {}",
                task.succeeded, task.failed, task.skipped
            ),
        );
    } else if cancel.is_cancelled() && task.processed < task.total {
        mgr.finish_worker(task, "已停止", "批量单发已停止");
    } else {
        let st = if task.failed > 0 { "完成（有失败）" } else { "已完成" };
        mgr.finish_worker(
            task,
            st,
            &format!(
                "批量单发结束：成功 {}，失败 {}，跳过 {}",
                task.succeeded, task.failed, task.skipped
            ),
        );
    }
}
