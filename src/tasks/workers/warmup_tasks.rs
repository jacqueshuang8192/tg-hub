//! 自动化养号 / 账号保活后台任务执行器（Warmup）。
//!
//! 模拟真实人类日常浏览行为，逐步提升新号/协议号信任度：
//! 1. 浏览配置的公开频道/群组最新帖子并标记已读；
//! 2. 随机对近期帖子发送正向 Emoji 表情互动（`messages.sendReaction`）；
//! 3. 可选向账号自身收藏夹（Saved Messages）发送简短 Spintax 日常备忘。

use std::collections::HashSet;
use std::time::Duration;

use grammers_client::message::InputMessage;
use grammers_tl_types as tl;
use rand::Rng;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{extract_wait_error, safe_invocation_error};
use crate::models::TaskRecord;
use crate::tasks::TaskManager;
use crate::telegram::client::ManagedClient;
use crate::telegram::history_ops::mark_dialog_read;
use crate::telegram::limiter::{pick_interval, sleep_with_countdown};
use crate::telegram::parser::render_spintax;

use super::load_account_map;

/// 自动化养号任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarmupTaskConfig {
    pub account_ids: Vec<String>,
    /// 供浏览互动的公开频道/群组列表（支持 `@username` 或 `https://t.me/username`）
    #[serde(default)]
    pub channel_links: Vec<String>,
    /// 是否阅读最新帖子并标记已读
    #[serde(default = "default_true_wu")]
    pub read_messages: bool,
    /// 是否对近期帖子随机发送正向 Emoji 互动
    #[serde(default = "default_true_wu")]
    pub send_reactions: bool,
    /// 自定义 Emoji 候选池
    #[serde(default = "default_warmup_emojis")]
    pub reaction_emojis: Vec<String>,
    /// 是否向自身收藏夹发送一条日常笔记保活
    #[serde(default)]
    pub save_note_to_self: bool,
    /// 收藏夹保活文案池（支持 Spintax）
    #[serde(default)]
    pub self_messages: Vec<String>,
    /// 单频道动作随机间隔下限（秒）
    #[serde(default = "default_wu_min")]
    pub action_interval_min: u64,
    /// 单频道动作随机间隔上限（秒）
    #[serde(default = "default_wu_max")]
    pub action_interval_max: u64,
    /// 切换下一个账号前等待秒数
    #[serde(default = "default_wu_acc")]
    pub account_interval: u64,
}

fn default_true_wu() -> bool {
    true
}
fn default_wu_min() -> u64 {
    4
}
fn default_wu_max() -> u64 {
    12
}
fn default_wu_acc() -> u64 {
    5
}
fn default_warmup_emojis() -> Vec<String> {
    vec![
        "👍".into(),
        "❤️".into(),
        "🔥".into(),
        "🎉".into(),
        "👏".into(),
    ]
}

fn clean_channel_username(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    for prefix in ["https://t.me/", "http://t.me/", "t.me/", "@"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
        }
    }
    let uname = s.split(['/', '?', '#']).next().unwrap_or("").trim();
    if uname.is_empty() || uname.starts_with('+') || uname.eq_ignore_ascii_case("joinchat") {
        return None;
    }
    Some(uname.to_string())
}

/// 执行批量自动化养号任务（支持断点续跑与每日定时调度）。
pub(super) async fn run_warmup(
    mgr: &TaskManager,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: WarmupTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("养号任务配置损坏: {e}"));
            return;
        }
    };

    let channels: Vec<String> = cfg
        .channel_links
        .iter()
        .filter_map(|s| clean_channel_username(s))
        .collect();
    if channels.is_empty() && !cfg.save_note_to_self {
        mgr.finish_worker(
            task,
            "异常结束",
            "请至少填写一个公开频道用户名或开启收藏夹保活",
        );
        return;
    }

    let emojis = if cfg.reaction_emojis.is_empty() {
        default_warmup_emojis()
    } else {
        cfg.reaction_emojis.clone()
    };
    let settings = mgr.storage.get_settings().unwrap_or_default();
    let acc_map = load_account_map(mgr);
    task.total = cfg.account_ids.len();
    mgr.save_task_snapshot(task);

    for (idx, aid) in cfg.account_ids.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let key = format!("warmup:{aid}");
        if skip_keys.contains(&key) {
            continue;
        }
        let Some(acc) = acc_map.get(aid) else {
            mgr.record_item(&task.id, &key, idx as i64, aid, "养号保活", "失败", "账号不存在");
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        };

        let label = acc.display_label();
        mgr.record_item(&task.id, &key, idx as i64, &label, "养号保活", "执行中", "正在连接账号");

        mgr.evict_history_account(&acc.id).await;
        let managed = match ManagedClient::connect_account(acc, &settings).await {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("连接失败: {e}");
                mgr.record_item(&task.id, &key, idx as i64, &label, "养号保活", "失败", &msg);
                mgr.append_log(&acc.phone, "自动养号", "失败", &msg);
                mgr.recount_task_from_items(task);
                mgr.save_task_snapshot(task);
                continue;
            }
        };
        if let Err(e) = managed.ensure_authorized().await {
            let msg = format!("登录校验失败: {e}");
            mgr.record_item(&task.id, &key, idx as i64, &label, "养号保活", "失败", &msg);
            mgr.append_log(&acc.phone, "自动养号", "失败", &msg);
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            continue;
        }

        let mut read_ok = 0usize;
        let mut react_ok = 0usize;
        let mut note_ok = false;
        let mut notes: Vec<String> = Vec::new();
        let mut hit_flood_wait = false;

        // 每个账号独立随机打乱公开频道浏览顺序，降低多号同轨迹风控特征
        let mut acc_channels = channels.clone();
        acc_channels.shuffle(&mut rand::rng());

        for (c_idx, uname) in acc_channels.iter().enumerate() {
            if cancel.is_cancelled() || hit_flood_wait {
                break;
            }
            let peer_opt = match tokio::time::timeout(
                Duration::from_secs(15),
                managed.client.resolve_username(uname),
            )
            .await
            {
                Ok(Ok(Some(p))) => p.to_ref().await.ok().flatten(),
                Ok(Err(e)) => {
                    if let Some(wk) = extract_wait_error(&e) {
                        // 触发限流时同步写入跨任务限流器，避免同号并发任务继续撞限流
                        mgr.limiter.defer(&acc.id, uname, wk);
                        hit_flood_wait = true;
                    }
                    notes.push(format!("@{uname}: {}", safe_invocation_error(&e)));
                    None
                }
                _ => None,
            };

            let Some(peer_ref) = peer_opt else {
                continue;
            };

            // 读取最新 5 条消息模拟浏览
            let mut recent_ids: Vec<i32> = Vec::new();
            let mut iter = managed.client.iter_messages(peer_ref).limit(5);
            while let Ok(Ok(Some(m))) =
                tokio::time::timeout(Duration::from_secs(12), iter.next()).await
            {
                recent_ids.push(m.id());
            }

            if cfg.read_messages && !recent_ids.is_empty() {
                if mark_dialog_read(&managed.client, peer_ref).await.is_ok() {
                    read_ok += 1;
                }
            }

            if cfg.send_reactions && !recent_ids.is_empty() {
                let target_msg_id = recent_ids[rand::rng().random_range(0..recent_ids.len())];
                let emoji = emojis[rand::rng().random_range(0..emojis.len())].clone();
                let req = tl::functions::messages::SendReaction {
                    big: false,
                    add_to_recent: true,
                    peer: peer_ref.into(),
                    msg_id: target_msg_id,
                    reaction: Some(vec![tl::enums::Reaction::Emoji(
                        tl::types::ReactionEmoji { emoticon: emoji },
                    )]),
                };
                match tokio::time::timeout(Duration::from_secs(12), managed.client.invoke(&req)).await {
                    Ok(Ok(_)) => {
                        react_ok += 1;
                    }
                    Ok(Err(e)) => {
                        if let Some(wk) = extract_wait_error(&e) {
                            mgr.limiter.defer(&acc.id, uname, wk);
                            hit_flood_wait = true;
                        }
                    }
                    Err(_) => {}
                }
            }

            if c_idx + 1 < acc_channels.len() && !cancel.is_cancelled() && !hit_flood_wait {
                let wait = pick_interval(cfg.action_interval_min, Some(cfg.action_interval_max));
                if wait > 0 {
                    let cont = sleep_with_countdown(wait, cancel, |rem| {
                        task.countdown = format!("{} · 养号浏览间隔 {rem}s", acc.phone);
                        mgr.emit_task_countdown(task);
                    })
                    .await;
                    task.countdown.clear();
                    if !cont {
                        break;
                    }
                }
            }
        }

        // 若用户在单号养号中途手动停止，立即跳出且不误记为「失败」（保留断点便于续跑）
        if cancel.is_cancelled() {
            mgr.record_item(&task.id, &key, idx as i64, &label, "养号保活", "未完成", "养号已手动停止，可后续断点续跑");
            mgr.recount_task_from_items(task);
            mgr.save_task_snapshot(task);
            break;
        }

        // 可选向自身收藏夹发送一条 Spintax 日常备忘
        if cfg.save_note_to_self && !cancel.is_cancelled() && !hit_flood_wait {
            if let Ok(Ok(me)) =
                tokio::time::timeout(Duration::from_secs(12), managed.client.get_me()).await
            {
                if let Ok(Some(self_ref)) = me.to_ref().await {
                    let pool = if cfg.self_messages.is_empty() {
                        vec!["{今日签到|每日保活|日常记录} · {OK|正常|备忘}".to_string()]
                    } else {
                        cfg.self_messages.clone()
                    };
                    let raw_text = &pool[rand::rng().random_range(0..pool.len())];
                    let text = render_spintax(raw_text);
                    match tokio::time::timeout(
                        Duration::from_secs(15),
                        managed.client.send_message(self_ref, InputMessage::new().text(text)),
                    )
                    .await
                    {
                        Ok(Ok(_)) => note_ok = true,
                        Ok(Err(e)) => {
                            if let Some(wk) = extract_wait_error(&e) {
                                mgr.limiter.defer(&acc.id, "saved_messages", wk);
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            break;
        }

        let summary_item = format!(
            "已读 {} 频道 · 点赞 {} 次{}",
            read_ok,
            react_ok,
            if note_ok { " · 收藏夹已保活" } else { "" }
        );
        if read_ok > 0 || react_ok > 0 || note_ok {
            mgr.record_item(&task.id, &key, idx as i64, &label, "养号保活", "成功", &summary_item);
            mgr.append_log(&acc.phone, "自动养号", "成功", &summary_item);
        } else {
            let err_note = if notes.is_empty() {
                "未能完成任何频道浏览或互动".to_string()
            } else {
                notes.join("；")
            };
            mgr.record_item(&task.id, &key, idx as i64, &label, "养号保活", "失败", &err_note);
            mgr.append_log(&acc.phone, "自动养号", "失败", &err_note);
        }
        // 通过数据库真实明细重新统计计数，确保断点续跑与失败重试场景下进度精确无偏差
        mgr.recount_task_from_items(task);
        task.summary = format!(
            "养号进度 {}/{} · 成功 {} · 失败 {}",
            task.processed, task.total, task.succeeded, task.failed
        );
        mgr.save_task_snapshot(task);

        if idx + 1 < cfg.account_ids.len() && cfg.account_interval > 0 && !cancel.is_cancelled() {
            let cont = sleep_with_countdown(cfg.account_interval, cancel, |rem| {
                task.countdown = format!("切换下一个养号账号 · {rem}s");
                mgr.emit_task_countdown(task);
            })
            .await;
            task.countdown.clear();
            if !cont {
                break;
            }
        }
    }

    let status = if cancel.is_cancelled() {
        "已停止"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    mgr.finish_worker(
        task,
        status,
        &format!(
            "自动养号结束：成功 {}，失败 {}",
            task.succeeded, task.failed
        ),
    );
}
