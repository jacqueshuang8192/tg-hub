//! 私聊关键词自动回复后台常驻任务执行器。
//!
//! 特性：
//! - 启动时自动为每个私聊对话记录高水位 `last_seen_msg_id`，绝不误回复启动前的历史消息；
//! - 每次轮询动态读取数据库启用的 [`AutoReplyRule`]（支持在线增删改规则即时生效，无需重启任务）；
//! - 按优先级依次匹配规则（支持 `contains` / `regex` / `any` 兜底欢迎语及负面排除词）；
//! - 内置 `(account_id, dialog_id)` 冷却窗口防刷屏死循环，支持 Spintax、可选配图 `copy_media` 复用与高意向告警。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use grammers_client::media::Media;
use grammers_client::peer::Peer;
use grammers_session::types::PeerRef;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{WaitKind, extract_wait_error, safe_invocation_error};
use crate::models::{AutoReplyRule, TaskRecord};
use crate::notify::emit_alert_async;
use crate::storage::now_str;
use crate::tasks::TaskManager;
use crate::telegram::broadcast_ops::{build_formatted_message, send_photo_with_cache};
use crate::telegram::client::ManagedClient;
use crate::telegram::direct_ops::match_auto_reply_rule;
use crate::telegram::history_ops::mark_dialog_read;
use crate::telegram::limiter::{WaitOutcome, pick_interval, request_with_wait, sleep_with_countdown};
use crate::telegram::parser::render_spintax;

/// 单账号 `last_seen` 缓存上限，避免 7×24 长期挂机导致内存缓增。
const MAX_LAST_SEEN_USERS: usize = 20_000;

/// 若 `last_seen` 超过上限，仅保留最新活跃的一半记录（按消息 ID 降序裁剪）。
fn prune_last_seen_if_needed(map: &mut HashMap<i64, i32>) {
    if map.len() <= MAX_LAST_SEEN_USERS {
        return;
    }
    let mut pairs: Vec<(i64, i32)> = map.drain().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1));
    pairs.truncate(MAX_LAST_SEEN_USERS / 2);
    for (uid, mid) in pairs {
        map.insert(uid, mid);
    }
}

/// 判断 Telegram 错误是否属于致命账号受限/掉线，需要立刻隔离当前监听账号。
fn is_fatal_auto_reply_error(err: &grammers_mtsender::InvocationError) -> bool {
    match err {
        grammers_mtsender::InvocationError::Rpc(rpc) => {
            matches!(
                rpc.name.as_str(),
                "PEER_FLOOD"
                    | "USER_DEACTIVATED"
                    | "USER_DEACTIVATED_BAN"
                    | "AUTH_KEY_UNREGISTERED"
                    | "AUTH_KEY_DUPLICATED"
                    | "SESSION_REVOKED"
            )
        }
        _ => false,
    }
}

/// 私聊自动回复后台任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoReplyTaskConfig {
    pub account_ids: Vec<String>,
    /// 指定生效规则 ID（留空表示使用全部已启用规则）
    #[serde(default)]
    pub rule_ids: Vec<String>,
    /// 轮询新私聊消息间隔秒数（默认 10 秒，最低 5 秒）
    #[serde(default = "default_poll_10")]
    pub poll_interval_secs: u64,
    /// 命中后模拟真人延迟回复最小秒数（默认 2 秒）
    #[serde(default = "default_delay_2")]
    pub reply_delay_secs: u64,
    /// 模拟真人延迟回复最大秒数（可选）
    #[serde(default)]
    pub reply_delay_max: Option<u64>,
    /// 跳过机器人账号（默认 true）
    #[serde(default = "default_true_ar")]
    pub skip_bots: bool,
}

fn default_poll_10() -> u64 {
    10
}
fn default_delay_2() -> u64 {
    2
}
fn default_true_ar() -> bool {
    true
}

struct AutoReplySession {
    account_id: String,
    phone: String,
    label: String,
    /// 采用 `Option` 托管连接，在账号因连续异常或 PEER_FLOOD 被隔离时立刻置 `None` 释放套接字与代理桥接
    managed: Option<ManagedClient>,
    last_seen: HashMap<i64, i32>,
    photo_cache: HashMap<String, Media>,
    consecutive_errors: u32,
    /// 若触发 PEER_FLOOD / 封号 / 掉线则记录熔断原因并自动隔离该号
    retired_reason: Option<String>,
}

/// 运行多账号私聊关键词自动回复后台监听循环。
pub(super) async fn run_auto_reply(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    cancel: &CancellationToken,
) {
    let cfg: AutoReplyTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("自动回复任务配置损坏: {e}"));
            return;
        }
    };
    if cfg.account_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "未选择要开启自动回复的监听账号");
        return;
    }

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let mut sessions: Vec<AutoReplySession> = Vec::new();
    let mut connect_errors: Vec<String> = Vec::new();

    for aid in &cfg.account_ids {
        if cancel.is_cancelled() {
            break;
        }
        let Some(acc) = mgr.storage.get_account(aid).ok().flatten() else {
            continue;
        };
        mgr.evict_history_account(&acc.id).await;
        match ManagedClient::connect_account(&acc, &settings).await {
            Ok(managed) => {
                if let Err(e) = managed.ensure_authorized().await {
                    connect_errors.push(format!("{}: 登录失效 ({e})", acc.phone));
                    continue;
                }
                // 初始化各私聊高水位消息 ID，确保不会误回复启动前的旧私信
                let mut last_seen = HashMap::new();
                let mut iter = managed.client.iter_dialogs();
                let mut scanned = 0usize;
                while scanned < 120 {
                    match tokio::time::timeout(Duration::from_secs(15), iter.next()).await {
                        Ok(Ok(Some(d))) => {
                            scanned += 1;
                            if let Peer::User(u) = d.peer() {
                                if let Some(uid) = u.id().bare_id() {
                                    if let Some(m) = d.last_message {
                                        last_seen.insert(uid, m.id());
                                    }
                                }
                            }
                        }
                        _ => break,
                    }
                }
                sessions.push(AutoReplySession {
                    account_id: acc.id.clone(),
                    phone: acc.phone.clone(),
                    label: acc.display_label(),
                    managed: Some(managed),
                    last_seen,
                    photo_cache: HashMap::new(),
                    consecutive_errors: 0,
                    retired_reason: None,
                });
            }
            Err(e) => {
                connect_errors.push(format!("{}: 连接失败 ({e})", acc.phone));
            }
        }
    }

    if sessions.is_empty() {
        let note = if connect_errors.is_empty() {
            "所选账号均不存在或不可用".to_string()
        } else {
            format!("所有监听账号均连接失败：{}", connect_errors.join("；"))
        };
        mgr.finish_worker(task, "连接异常停止", &note);
        return;
    }

    let poll_secs = cfg.poll_interval_secs.clamp(5, 300);
    let rule_filter: HashSet<String> = cfg.rule_ids.iter().cloned().collect();
    let mut cooldowns: HashMap<(String, i64, String), Instant> = HashMap::new();
    let mut item_seq: i64 = 0;

    task.summary = format!(
        "正在监听 {} 个账号的新私聊消息（每 {} 秒轮询）",
        sessions.len(),
        poll_secs
    );
    mgr.save_task_snapshot(task);

    while !cancel.is_cancelled() {
        // 每次循环动态加载最新已启用规则，支持网页端热更新
        let rules: Vec<AutoReplyRule> = mgr
            .storage
            .list_auto_reply_rules()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                r.enabled && (rule_filter.is_empty() || rule_filter.contains(&r.id))
            })
            .collect();

        if cooldowns.len() > 20_000 {
            cooldowns.retain(|_, ts| ts.elapsed() < Duration::from_secs(24 * 3600));
        }

        let mut active_sessions = 0usize;
        for sess in sessions.iter_mut() {
            if cancel.is_cancelled()
                || sess.consecutive_errors >= 8
                || sess.retired_reason.is_some()
                || sess.managed.is_none()
            {
                continue;
            }
            let sess_client = sess.managed.as_ref().unwrap().client.clone();
            active_sessions += 1;
            prune_last_seen_if_needed(&mut sess.last_seen);

            let mut incoming: Vec<(i64, String, String, PeerRef, i32, String)> = Vec::new();
            let mut iter = sess_client.iter_dialogs();
            let mut checked = 0usize;
            let mut poll_ok = true;

            while checked < 50 {
                if cancel.is_cancelled() {
                    break;
                }
                match tokio::time::timeout(Duration::from_secs(15), iter.next()).await {
                    Ok(Ok(Some(dialog))) => {
                        checked += 1;
                        let Peer::User(u) = dialog.peer() else {
                            continue;
                        };
                        if u.is_self() || u.deleted() {
                            continue;
                        }
                        if cfg.skip_bots && u.is_bot() {
                            continue;
                        }
                        let Some(uid) = u.id().bare_id() else {
                            continue;
                        };
                        if uid == 777000 {
                            continue;
                        }
                        let Some(msg) = dialog.last_message.as_ref() else {
                            continue;
                        };
                        let msg_id = msg.id();
                        let prev = sess.last_seen.get(&uid).copied().unwrap_or(0);
                        if msg_id <= prev {
                            continue;
                        }
                        sess.last_seen.insert(uid, msg_id);
                        if msg.outgoing() {
                            continue;
                        }
                        let text = msg.text().trim().to_string();
                        if text.is_empty() {
                            continue;
                        }
                        let Ok(Some(pref)) = u.to_ref().await else {
                            continue;
                        };
                        let uname = u.username().unwrap_or_default().to_string();
                        let display = {
                            let f = u.full_name();
                            if f.trim().is_empty() {
                                format!("用户 {uid}")
                            } else {
                                f
                            }
                        };
                        incoming.push((uid, display, uname, pref, msg_id, text));
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(_)) | Err(_) => {
                        poll_ok = false;
                        break;
                    }
                }
            }

            if poll_ok {
                sess.consecutive_errors = 0;
            } else {
                sess.consecutive_errors += 1;
                if sess.consecutive_errors >= 8 {
                    // 立即释放异常账号的长连接与代理桥接，并扣减活跃监听计数
                    sess.managed = None;
                    sess.retired_reason = Some("连续 8 次拉取私聊失败".into());
                    active_sessions = active_sessions.saturating_sub(1);
                    mgr.append_log(
                        &sess.phone,
                        "私聊自动回复",
                        "失败",
                        "连续 8 次拉取私聊失败，已自动隔离并断开该监听账号",
                    );
                }
                continue;
            }

            if rules.is_empty() || incoming.is_empty() {
                continue;
            }

            for (uid, sender_name, sender_uname, peer_ref, msg_id, incoming_text) in incoming {
                if cancel.is_cancelled() {
                    break;
                }
                let matched_rule = rules
                    .iter()
                    .find(|rule| match_auto_reply_rule(rule, &incoming_text));
                let Some(rule) = matched_rule else {
                    continue;
                };

                // 冷却期去重：避免同一用户反复触发或与机器人死循环互发
                let cd_key = (sess.account_id.clone(), uid, rule.id.clone());
                let cd_dur = Duration::from_secs(rule.cooldown_minutes.saturating_mul(60));
                if cd_dur > Duration::ZERO {
                    if let Some(prev_ts) = cooldowns.get(&cd_key) {
                        if prev_ts.elapsed() < cd_dur {
                            task.skipped += 1;
                            mgr.save_task_snapshot(task);
                            continue;
                        }
                    }
                }

                // 模拟真人阅读与打字延迟
                let delay = pick_interval(cfg.reply_delay_secs, cfg.reply_delay_max);
                if delay > 0 {
                    let completed = sleep_with_countdown(delay, cancel, |rem| {
                        task.countdown = format!("准备回复 {sender_name} · {rem}s");
                        mgr.emit_task_countdown(task);
                    })
                    .await;
                    task.countdown.clear();
                    if !completed {
                        break;
                    }
                }

                let rendered = render_spintax(&rule.reply_text);
                let target_key = format!("dm:{uid}");
                let mut hit_fatal_reason: Option<String> = None;

                // 统一通过跨任务共享限流器发送（自动处理 FloodWait / SlowModeWait 退避，防止与群发/单发撞限流）
                let send_res: Result<(), String> = if let Some(ref img_raw) = rule
                    .image_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    match crate::config::resolve_safe_upload_path(&mgr.uploads_dir, img_raw) {
                        Ok(safe_p) => match tokio::fs::read(&safe_p).await {
                            Ok(bytes) => {
                                let fname = safe_p
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("reply.jpg")
                                    .to_string();
                                let cached_media = sess.photo_cache.get(*img_raw).cloned();
                                let wres = request_with_wait(
                                    &mgr.limiter,
                                    &sess.account_id,
                                    &target_key,
                                    cancel,
                                    |label, rem| {
                                        if rem > 0 {
                                            task.countdown = format!("{label} {rem}s");
                                            mgr.emit_task_countdown(task);
                                        }
                                    },
                                    || {
                                        let client = sess_client.clone();
                                        let rendered_c = rendered.clone();
                                        let fname_c = fname.clone();
                                        let bytes_ref = &bytes;
                                        let cached_ref = cached_media.as_ref();
                                        async move {
                                            send_photo_with_cache(
                                                &client,
                                                peer_ref,
                                                &rendered_c,
                                                "plain",
                                                &fname_c,
                                                bytes_ref,
                                                cached_ref,
                                            )
                                            .await
                                        }
                                    },
                                )
                                .await;
                                task.countdown.clear();
                                match wres {
                                    Ok(new_media) => {
                                        if let Some(m) = new_media {
                                            sess.photo_cache.insert(img_raw.to_string(), m);
                                        }
                                        Ok(())
                                    }
                                    Err(WaitOutcome::Stopped) => break,
                                    Err(WaitOutcome::Error(e)) => {
                                        let msg = safe_invocation_error(&e);
                                        if is_fatal_auto_reply_error(&e) {
                                            hit_fatal_reason = Some(msg.clone());
                                        } else if let Some(wk) = extract_wait_error(&e) {
                                            mgr.limiter.defer(&sess.account_id, &target_key, wk);
                                        }
                                        Err(msg)
                                    }
                                }
                            }
                            Err(e) => Err(format!("读取规则配图失败: {e}")),
                        },
                        Err(e) => Err(e.to_string()),
                    }
                } else {
                    let wres = request_with_wait(
                        &mgr.limiter,
                        &sess.account_id,
                        &target_key,
                        cancel,
                        |label, rem| {
                            if rem > 0 {
                                task.countdown = format!("{label} {rem}s");
                                mgr.emit_task_countdown(task);
                            }
                        },
                        || {
                            let client = sess_client.clone();
                            let input =
                                build_formatted_message(&rendered, "plain").reply_to(Some(msg_id));
                            async move { client.send_message(peer_ref, input).await }
                        },
                    )
                    .await;
                    task.countdown.clear();
                    match wres {
                        Ok(_) => Ok(()),
                        Err(WaitOutcome::Stopped) => break,
                        Err(WaitOutcome::Error(e)) => {
                            let msg = safe_invocation_error(&e);
                            if is_fatal_auto_reply_error(&e) {
                                hit_fatal_reason = Some(msg.clone());
                            } else if let Some(WaitKind::FloodWait(s)) = extract_wait_error(&e) {
                                mgr.limiter.defer(
                                    &sess.account_id,
                                    &target_key,
                                    WaitKind::FloodWait(s),
                                );
                            }
                            Err(msg)
                        }
                    }
                };

                item_seq += 1;
                let target_label = if sender_uname.is_empty() {
                    format!("{sender_name} ({uid})")
                } else {
                    format!("{sender_name} (@{sender_uname})")
                };
                task.processed += 1;
                task.total = task.processed;

                match send_res {
                    Ok(()) => {
                        cooldowns.insert(cd_key, Instant::now());
                        let _ = mark_dialog_read(&sess_client, peer_ref).await;
                        task.succeeded += 1;
                        let preview_in: String = incoming_text.chars().take(40).collect();
                        let note = format!("命中规则「{}」· 来信：{}", rule.name, preview_in);
                        mgr.record_item(
                            &task.id,
                            &format!("ar:{}:{}:{}", sess.account_id, uid, msg_id),
                            item_seq,
                            &sess.label,
                            &target_label,
                            "成功",
                            &note,
                        );
                        mgr.append_log(&sess.phone, "私聊自动回复", "成功", &note);
                        if rule.notify_on_hit {
                            emit_alert_async(
                                Arc::clone(&mgr.storage),
                                "keyword_hit",
                                format!("私聊命中自动回复「{}」", rule.name),
                                format!(
                                    "接待号：{}\n客户：{}\n来信：{}\n已自动回复：{}",
                                    sess.phone, target_label, preview_in, rendered
                                ),
                            );
                        }
                    }
                    Err(err_msg) => {
                        task.failed += 1;
                        mgr.record_item(
                            &task.id,
                            &format!("ar:{}:{}:{}", sess.account_id, uid, msg_id),
                            item_seq,
                            &sess.label,
                            &target_label,
                            "失败",
                            &err_msg,
                        );
                        mgr.append_log(&sess.phone, "私聊自动回复", "失败", &err_msg);
                        if let Some(fatal) = hit_fatal_reason {
                            // 立即断开被隔离账号的长连接并扣减活跃监听数，避免死号占用套接字或空等一轮轮询
                            sess.managed = None;
                            sess.retired_reason = Some(fatal.clone());
                            active_sessions = active_sessions.saturating_sub(1);
                            emit_alert_async(
                                Arc::clone(&mgr.storage),
                                "account_error",
                                format!("自动回复账号异常隔离 ({})", sess.label),
                                format!("检测到账号受限或掉线：{fatal}\n已自动停止该号监听，其余账号继续工作。"),
                            );
                            task.summary = format!(
                                "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                                active_sessions,
                                task.succeeded,
                                task.skipped,
                                task.failed,
                                rules.len()
                            );
                            mgr.save_task_snapshot(task);
                            break;
                        }
                    }
                }
                task.summary = format!(
                    "监听 {} 号 · 已回复 {} · 冷却跳过 {} · 失败 {}（当前 {} 条启用规则）",
                    active_sessions,
                    task.succeeded,
                    task.skipped,
                    task.failed,
                    rules.len()
                );
                mgr.save_task_snapshot(task);
            }
        }

        if active_sessions == 0 {
            mgr.finish_worker(task, "连接异常停止", "全部自动回复监听账号均已断线");
            return;
        }

        let cont = sleep_with_countdown(poll_secs, cancel, |rem| {
            task.countdown = format!("监控私聊中 · {rem}s 后轮询");
            mgr.emit_task_countdown(task);
        })
        .await;
        task.countdown.clear();
        if !cont {
            break;
        }
    }

    let status = if cancel.is_cancelled() {
        "已停止"
    } else {
        "已完成"
    };
    let summary = format!(
        "自动回复已结束（{}）：共回复 {}，冷却跳过 {}，失败 {} · {}",
        status,
        task.succeeded,
        task.skipped,
        task.failed,
        now_str()
    );
    mgr.finish_worker(task, status, &summary);
}
