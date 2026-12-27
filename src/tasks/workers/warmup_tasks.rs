//! 自动化养号 / 账号保活后台任务执行器（Warmup）。
//!
//! 模拟真实人类日常活跃行为，逐步提升新号/协议号信任度：
//! 1. 随机抽样浏览配置的公开频道/群组最新帖子并标记已读，模拟自然阅读停留；
//! 2. 按可配置概率（默认 65%）随机对近期帖子发送正向 Emoji 表情互动（`messages.sendReaction`）；
//! 3. 可选浏览账号自身已加入的群组并标记已读；
//! 4. 可选向账号自身收藏夹（Saved Messages）发送简短 Spintax 日常备忘；
//! 5. 可选开启「账号池内互聊养号（P2P Warmup）」：将同批健康账号随机两两配对，
//!    携带 `SetTyping` 输入状态互发自然短句并互相标记已读回复。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use grammers_tl_types as tl;
use rand::Rng;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::error::{
    extract_wait_error, is_account_frozen_error, is_auth_invalid_error, safe_invocation_error,
};
use crate::models::{AccountRecord, TaskRecord};
use crate::tasks::TaskManager;
use crate::telegram::broadcast_ops::build_formatted_message;
use crate::telegram::group_ops::load_dialog_map;
use crate::telegram::history_ops::{mark_dialog_read, mark_dialog_read_with_max_id};
use crate::telegram::limiter::{pick_interval, sleep_with_countdown};
use crate::telegram::parser::render_spintax;

use super::load_account_map;

fn lock_or_recover<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 自动化养号任务配置（全部新增字段均提供 `serde(default)` 以 100% 向后兼容已有定时任务配置）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarmupTaskConfig {
    #[serde(default)]
    pub account_ids: Vec<String>,
    /// 可选按账号分组标签动态筛选健康账号（定时养号新导入打标即自动纳管）
    #[serde(default)]
    pub account_tags: Vec<String>,
    /// 供浏览互动的公开频道/群组列表（支持 `@username` 或 `https://t.me/username`）
    #[serde(default)]
    pub channel_links: Vec<String>,
    /// 每次每号从频道列表中随机抽样浏览的数量（`0` 表示浏览全部）
    #[serde(default)]
    pub channels_per_run: usize,
    /// 是否阅读最新帖子并标记已读
    #[serde(default = "default_true_wu")]
    pub read_messages: bool,
    /// 是否对近期帖子随机发送正向 Emoji 互动
    #[serde(default = "default_true_wu")]
    pub send_reactions: bool,
    /// 单频道点赞触发概率（0–100，默认 65%，避免 100% 机械全赞特征）
    #[serde(default = "default_reaction_prob")]
    pub reaction_probability: u8,
    /// 自定义 Emoji 候选池
    #[serde(default = "default_warmup_emojis")]
    pub reaction_emojis: Vec<String>,
    /// 是否顺带浏览 1–3 个自身已加入的群组并标记已读
    #[serde(default)]
    pub browse_joined_groups: bool,
    /// 是否向自身收藏夹发送一条日常笔记保活
    #[serde(default)]
    pub save_note_to_self: bool,
    /// 收藏夹保活文案池（支持 Spintax）
    #[serde(default)]
    pub self_messages: Vec<String>,
    /// 是否开启账号池内互聊养号（P2P Warmup：需要至少 2 个具备 `@username` 的健康账号）
    #[serde(default)]
    pub enable_p2p_chat: bool,
    /// 互聊养号自然日常短句池（支持 Spintax）
    #[serde(default = "default_p2p_messages")]
    pub p2p_messages: Vec<String>,
    /// 多账号并发养号数（1..=5，默认 1 串行）
    #[serde(default = "default_wu_conc")]
    pub concurrency: usize,
    /// 单频道动作随机间隔下限（秒）
    #[serde(default = "default_wu_min")]
    pub action_interval_min: u64,
    /// 单频道动作随机间隔上限（秒）
    #[serde(default = "default_wu_max")]
    pub action_interval_max: u64,
    /// 切换下一个账号前等待秒数
    #[serde(default = "default_wu_acc")]
    pub account_interval: u64,
    /// 可选新号自动毕业阈值：累计养号成功达到该次数时自动触发标签流转（0 表示关闭，最大 365）
    #[serde(default)]
    pub graduate_after_runs: u32,
    /// 自动毕业时移除的旧标签（如 `新号` / `孵化`）
    #[serde(default)]
    pub graduate_remove_tag: String,
    /// 自动毕业时追加的新标签（如 `主力` / `群发主力`）
    #[serde(default)]
    pub graduate_add_tag: String,
}

/// 判断账号当前健康状态是否允许触发养号自动毕业晋升：
/// 严禁将已触发登录失效、疑似冻结、连接故障或 SpamBot 双向/永久受限的异常账号误晋升进主力业务标签池。
pub fn is_account_healthy_for_warmup_graduation(acc: &AccountRecord) -> bool {
    let st = acc.status.trim();
    let status_ok = st.is_empty() || matches!(st, "可用" | "未检测" | "在线");
    status_ok && !crate::models::is_restricted_account_status(&acc.restriction_status)
}

/// 持久化累计账号养号成功次数；若达到 `graduate_after_runs` 阈值且账号健康未受限，则自动执行原子标签流转（移除旧标签 + 追加新标签）。
///
/// 返回 `(累计养号成功次数, Some(已毕业更新后的账号记录) 或 None)`。
pub fn record_warmup_success_and_maybe_graduate(
    storage: &crate::storage::Storage,
    account_id: &str,
    graduate_after_runs: u32,
    remove_tag: &str,
    add_tag: &str,
) -> (u32, Option<AccountRecord>) {
    let _guard = crate::storage::Storage::warmup_runs_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(raw_opt) = storage.get_meta_value("account_warmup_runs_json") else {
        return (0, None);
    };
    let mut counts: HashMap<String, u32> = raw_opt
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let next_count = counts.get(account_id).copied().unwrap_or(0).saturating_add(1);
    counts.insert(account_id.to_string(), next_count);
    if let Ok(serialized) = serde_json::to_string(&counts) {
        let _ = storage.set_meta_value("account_warmup_runs_json", &serialized);
    }

    let rm_clean: String = remove_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    let ad_clean: String = add_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    let rm = rm_clean.as_str();
    let ad = ad_clean.as_str();
    if graduate_after_runs == 0
        || next_count < graduate_after_runs
        || (rm.is_empty() && ad.is_empty())
        || (!rm.is_empty() && rm.eq_ignore_ascii_case(ad))
    {
        return (next_count, None);
    }
    let Ok(Some(mut acc)) = storage.get_account(account_id) else {
        return (next_count, None);
    };
    if !is_account_healthy_for_warmup_graduation(&acc) {
        return (next_count, None);
    }
    let orig_tags = acc.tags.clone();
    if !rm.is_empty() {
        acc.tags
            .retain(|t| !t.trim().trim_start_matches('#').trim().eq_ignore_ascii_case(rm));
    }
    if !ad.is_empty()
        && !acc
            .tags
            .iter()
            .any(|t| t.trim().trim_start_matches('#').trim().eq_ignore_ascii_case(ad))
        && acc.tags.len() < 12
    {
        acc.tags.push(ad.chars().take(32).collect());
    }
    if acc.tags == orig_tags {
        return (next_count, None);
    }
    let updated_at = crate::storage::now_str();
    match storage.update_account_tags(&acc.id, &acc.tags, &updated_at) {
        Ok(Some(fresh)) => (next_count, Some(fresh)),
        _ => (next_count, None),
    }
}

/// 删除账号时同步清理养号累计次数台账中的孤儿条目（与 `WARMUP_RUNS_LOCK` 互斥，避免幽灵账号虚增指标）。
pub fn prune_warmup_runs_for_accounts(
    storage: &crate::storage::Storage,
    account_ids: &[String],
) -> usize {
    if account_ids.is_empty() {
        return 0;
    }
    let _guard = crate::storage::Storage::warmup_runs_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(raw_opt) = storage.get_meta_value("account_warmup_runs_json") else {
        return 0;
    };
    let mut counts: HashMap<String, u32> = raw_opt
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut removed = 0usize;
    for id in account_ids {
        if counts.remove(id).is_some() {
            removed += 1;
        }
    }
    if removed > 0 {
        if let Ok(serialized) = serde_json::to_string(&counts) {
            let _ = storage.set_meta_value("account_warmup_runs_json", &serialized);
        }
    }
    removed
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
fn default_wu_conc() -> usize {
    1
}
fn default_reaction_prob() -> u8 {
    65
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
fn default_p2p_messages() -> Vec<String> {
    vec![
        "{你好呀|哈喽|嗨}，{最近怎么样|今天忙不忙}？".into(),
        "{挺好的|还可以|刚忙完}，{你那边呢|最近还好吗}？".into(),
        "{一切顺利|都挺稳的}，{有空常联系|回聊}！".into(),
        "{早安|下午好|晚上好}，{今天状态不错|天气挺好}".into(),
    ]
}

/// 识别 Telegram 官方保留的非公开频道/用户名 URL 路径前缀，防止将分享、代理、贴纸包、助力等系统链接误当成频道用户名。
pub(crate) fn is_telegram_reserved_path_segment(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "joinchat"
            | "addlist"
            | "share"
            | "proxy"
            | "socks"
            | "iv"
            | "addstickers"
            | "addemoji"
            | "setlanguage"
            | "boost"
            | "login"
            | "contact"
            | "confirmphone"
            | "giftcode"
            | "addtheme"
            | "invoice"
            | "nft"
            | "bg"
    )
}

pub(crate) fn clean_channel_username(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("/+")
        || lower.contains("joinchat/")
        || lower.contains("addlist/")
        || lower.contains("/share/")
        || lower.contains("/proxy?")
        || lower.contains("/socks?")
        || lower.contains("/addstickers/")
        || lower.contains("/addemoji/")
        || lower.contains("/boost/")
    {
        return None;
    }
    let uname = crate::telegram::history_ops::normalize_telegram_username_input(trimmed);
    if uname.len() < 4
        || uname.len() > 32
        || uname.starts_with('+')
        || !uname.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        || uname.ends_with('_')
        || uname.contains("__")
        || is_telegram_reserved_path_segment(&uname)
        || !uname.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    Some(uname)
}

/// 清洗非空字符串候选池（去除首尾空白并剔除空串），若过滤后为空则安全回退到默认池，避免发送空消息或空表情触发 RPC 报错。
pub(crate) fn sanitize_non_empty_pool(raw: &[String], fallback: Vec<String>) -> Vec<String> {
    let cleaned: Vec<String> = raw
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() { fallback } else { cleaned }
}

/// 生成规范化无序 P2P 互聊配对键（按字典序排列双账号 ID），确保断点续跑随机重新配对时不重复互聊同一对账号。
pub(crate) fn canonical_p2p_pair_key(aid_a: &str, aid_b: &str) -> String {
    if aid_a <= aid_b {
        format!("warmup_p2p:{aid_a}:{aid_b}")
    } else {
        format!("warmup_p2p:{aid_b}:{aid_a}")
    }
}

/// 从 `skip_keys` 中提取已完成 P2P 互聊的账号 ID 集合与已完成对数（解析 `warmup_p2p:<aid_a>:<aid_b>`），
/// 防止断点续跑随机重新洗牌时将已互聊过的账号再次拆分配对，导致重复互聊与 `processed > total`。
pub(crate) fn extract_completed_p2p_state(skip_keys: &HashSet<String>) -> (HashSet<String>, usize) {
    let mut done_accounts = HashSet::new();
    let mut done_pairs = 0usize;
    for k in skip_keys {
        if let Some(rest) = k.strip_prefix("warmup_p2p:") {
            if let Some((a, b)) = rest.split_once(':') {
                if !a.is_empty() && !b.is_empty() {
                    done_accounts.insert(a.to_string());
                    done_accounts.insert(b.to_string());
                    done_pairs += 1;
                }
            }
        }
    }
    (done_accounts, done_pairs)
}

/// 纯函数：将具备公开 `@username` 的账号列表随机两两配对，用于 P2P 互聊养号。
pub(crate) fn build_p2p_pairs(mut ids_with_username: Vec<(String, String)>) -> Vec<((String, String), (String, String))> {
    if ids_with_username.len() < 2 {
        return Vec::new();
    }
    ids_with_username.shuffle(&mut rand::rng());
    let mut pairs = Vec::with_capacity(ids_with_username.len() / 2);
    let mut iter = ids_with_username.into_iter();
    while let (Some(a), Some(b)) = (iter.next(), iter.next()) {
        pairs.push((a, b));
    }
    pairs
}

/// 根据 `account_ids` 与 `account_tags` 联合解析最终待养号的健康账号 ID 列表（保序去重，自动剔除已删除、登录失效与疑似冻结账号）。
pub(crate) fn resolve_warmup_account_ids(
    cfg: &WarmupTaskConfig,
    all_accounts: &[AccountRecord],
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let healthy: HashSet<&str> = all_accounts
        .iter()
        .filter(|a| a.status != "登录失效" && a.status != "疑似冻结")
        .map(|a| a.id.as_str())
        .collect();

    if !cfg.account_tags.is_empty() {
        let wanted: HashSet<String> = cfg
            .account_tags
            .iter()
            .map(|t| t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        for a in all_accounts {
            if a.status == "登录失效" || a.status == "疑似冻结" {
                continue;
            }
            if a.tags.iter().any(|t| {
                wanted.contains(&t.trim().trim_start_matches('#').trim().to_ascii_lowercase())
            }) {
                if seen.insert(a.id.clone()) {
                    out.push(a.id.clone());
                }
            }
        }
    }
    for id in &cfg.account_ids {
        let trimmed = id.trim();
        if !trimmed.is_empty() && healthy.contains(trimmed) && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 判断单账号养号是否可记为「成功」并计入毕业次数：
/// - 若过程中触发登录失效/封禁（`hit_auth_invalid`），严禁误判成功或触发自动毕业；
/// - 只要实际完成至少一项频道/已加群/收藏夹保活动作，即可记为成功；
/// - 仅开启纯池内互聊（`enable_p2p_chat`）且前置无报错时，允许记为就绪成功进入互聊阶段。
pub fn should_count_warmup_account_success(
    actions_done: usize,
    enable_p2p_chat: bool,
    hit_auth_invalid: bool,
    has_errors: bool,
) -> bool {
    if hit_auth_invalid {
        return false;
    }
    actions_done > 0 || (enable_p2p_chat && !has_errors)
}

/// 判断单账号养号是否应在 Phase 1 立刻累加毕业次数：
/// 仅当账号在 Phase 1 实际完成了至少一项保活动作（频道/已加群/收藏夹）且未失效时立刻累加；
/// 纯池内 P2P 互聊账号（`actions_done == 0`）必须延迟到 Phase 4 实际完成消息往返后再累加，杜绝未配对或互聊失败时白嫖毕业次数。
pub fn should_graduate_in_warmup_phase1(actions_done: usize, hit_auth_invalid: bool) -> bool {
    !hit_auth_invalid && actions_done > 0
}

/// 累计单账号养号成功次数并在达到阈值时自动执行标签毕业、SSE 推送与审计告警，返回附加展示后缀。
fn apply_warmup_graduation_with_audit(
    mgr: &TaskManager,
    account_id: &str,
    cfg: &WarmupTaskConfig,
) -> String {
    let (run_cnt, graduated_acc) = record_warmup_success_and_maybe_graduate(
        &mgr.storage,
        account_id,
        cfg.graduate_after_runs.min(365),
        &cfg.graduate_remove_tag,
        &cfg.graduate_add_tag,
    );
    if let Some(updated_acc) = graduated_acc {
        mgr.emit_account(&updated_acc);
        let rm_hint = cfg.graduate_remove_tag.trim().trim_start_matches('#').trim();
        let ad_hint = cfg.graduate_add_tag.trim().trim_start_matches('#').trim();
        let trans_desc = match (!rm_hint.is_empty(), !ad_hint.is_empty()) {
            (true, true) => format!("#{rm_hint} → #{ad_hint}"),
            (true, false) => format!("移除 #{rm_hint}"),
            (false, true) => format!("晋升 #{ad_hint}"),
            (false, false) => String::new(),
        };
        let grad_note = format!(
            "账号 {} 累计成功养号 {run_cnt} 次，已自动毕业流转标签（{trans_desc}）",
            updated_acc.display_label()
        );
        mgr.append_log(&updated_acc.phone, "养号自动毕业", "成功", &grad_note);
        crate::notify::emit_alert_async(
            Arc::clone(&mgr.storage),
            "task_done",
            "新号养号自动毕业晋升".to_string(),
            grad_note,
        );
        crate::notify::emit_business_event_async(
            Arc::clone(&mgr.storage),
            "account_graduated",
            serde_json::json!({
                "source": "warmup_runs",
                "graduated_count": 1,
                "graduated_ids": [updated_acc.id],
                "graduated_labels": [updated_acc.display_label()],
                "run_count": run_cnt,
                "remove_tag": rm_hint,
                "add_tag": ad_hint,
            }),
        );
        return format!(" · 自动毕业({trans_desc})");
    }
    String::new()
}

/// 执行批量自动化养号任务（支持多号并发、随机频道抽样、概率点赞、浏览已加群、P2P 互聊、断点续跑与每日定时调度）。
pub(crate) async fn run_warmup(
    mgr: &Arc<TaskManager>,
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
    if channels.is_empty()
        && !cfg.save_note_to_self
        && !cfg.browse_joined_groups
        && !cfg.enable_p2p_chat
    {
        mgr.finish_worker(
            task,
            "异常结束",
            "请至少启用一项养号动作（公开频道 / 已加群浏览 / 收藏夹备忘 / 池内互聊）",
        );
        return;
    }

    let emojis = Arc::new(sanitize_non_empty_pool(
        &cfg.reaction_emojis,
        default_warmup_emojis(),
    ));
    let settings = Arc::new(mgr.storage.get_settings().unwrap_or_default());
    let all_accounts = mgr.storage.list_accounts().unwrap_or_default();
    let acc_map = Arc::new(load_account_map(mgr));
    let account_ids = if !cfg.account_tags.is_empty() {
        resolve_warmup_account_ids(&cfg, &all_accounts)
    } else {
        let mut seen = HashSet::new();
        cfg.account_ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && seen.insert(s.clone()))
            .collect()
    };
    if account_ids.is_empty() {
        mgr.finish_worker(task, "异常结束", "当前无可养号的健康账号");
        return;
    }

    let p2p_extra = if cfg.enable_p2p_chat && account_ids.len() >= 2 {
        account_ids.len() / 2
    } else {
        0
    };
    task.total = account_ids.len() + p2p_extra;
    mgr.save_task_snapshot(task);

    let concurrency = cfg.concurrency.clamp(1, 5).min(account_ids.len().max(1));
    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let sem = Arc::new(Semaphore::new(concurrency));
    let channels_arc = Arc::new(channels);
    let cfg_arc = Arc::new(cfg.clone());
    let skip_arc = Arc::new(skip_keys.clone());
    let discovered_usernames: Arc<StdMutex<HashMap<String, String>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    // 纯 P2P 互聊模式（Phase 1 零保活动作）下延迟到 Phase 4 实际完成互聊后再结转成功与毕业次数的账号登记表
    let deferred_p2p_accounts: Arc<StdMutex<HashMap<String, (i64, String, String)>>> =
        Arc::new(StdMutex::new(HashMap::new()));

    let mut handles = Vec::with_capacity(account_ids.len());
    let mut spawned_idx = 0usize;
    for (idx, aid) in account_ids.iter().enumerate() {
        let key = format!("warmup:{aid}");
        if skip_arc.contains(&key) {
            if let Some(a) = acc_map.get(aid) {
                if !a.username.trim().is_empty() {
                    lock_or_recover(&discovered_usernames)
                        .insert(a.id.clone(), a.username.trim().trim_start_matches('@').to_string());
                }
            }
            continue;
        }
        let my_spawn_idx = spawned_idx;
        spawned_idx += 1;
        let aid = aid.clone();
        let mgr = Arc::clone(mgr);
        let settings = Arc::clone(&settings);
        let acc_map = Arc::clone(&acc_map);
        let task_lock = Arc::clone(&task_lock);
        let sem = Arc::clone(&sem);
        let channels_arc = Arc::clone(&channels_arc);
        let emojis = Arc::clone(&emojis);
        let cfg_arc = Arc::clone(&cfg_arc);
        let discovered_usernames = Arc::clone(&discovered_usernames);
        let deferred_p2p_accounts = Arc::clone(&deferred_p2p_accounts);
        let cancel = cancel.clone();

        handles.push(tokio::spawn(async move {
            let permit_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                res = sem.acquire_owned() => res,
            };
            let Ok(_permit) = permit_res else {
                return;
            };
            if cancel.is_cancelled() {
                return;
            }
            if my_spawn_idx > 0 && cfg_arc.account_interval > 0 {
                let stagger = if concurrency == 1 {
                    cfg_arc.account_interval
                } else {
                    cfg_arc.account_interval.min(5)
                };
                if stagger > 0
                    && !sleep_with_countdown(stagger, &cancel, |rem| {
                        let mut t = lock_or_recover(&task_lock);
                        t.countdown = format!("切换养号账号 · {rem}s");
                        mgr.emit_task_countdown(&t);
                    })
                    .await
                {
                    return;
                }
            }

            let task_id = lock_or_recover(&task_lock).id.clone();
            let Some(acc) = acc_map.get(&aid) else {
                mgr.record_item(&task_id, &key, idx as i64, &aid, "养号保活", "失败", "账号不存在");
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                mgr.save_task_snapshot(&mut t);
                return;
            };

            let label = acc.display_label();
            mgr.record_item(&task_id, &key, idx as i64, &label, "养号保活", "执行中", "正在连接账号");

            let lease_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    mgr.record_item(
                        &task_id,
                        &key,
                        idx as i64,
                        &label,
                        "养号保活",
                        "未完成",
                        "养号已手动停止，可后续断点续跑",
                    );
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    return;
                }
                res = mgr.acquire_account_session(acc, &settings) => res,
            };
            if cancel.is_cancelled() {
                mgr.record_item(
                    &task_id,
                    &key,
                    idx as i64,
                    &label,
                    "养号保活",
                    "未完成",
                    "养号已手动停止，可后续断点续跑",
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                mgr.save_task_snapshot(&mut t);
                return;
            }
            let lease = match lease_res {
                Ok(l) => l,
                Err(e) => {
                    let err_str = e.to_string();
                    mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                    let msg = format!("连接/鉴权失败: {err_str}");
                    mgr.record_item(&task_id, &key, idx as i64, &label, "养号保活", "失败", &msg);
                    mgr.append_log(&acc.phone, "自动养号", "失败", &msg);
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    return;
                }
            };
            let client = lease.client().clone();

            let mut read_ok = 0usize;
            let mut react_ok = 0usize;
            let mut group_read_ok = 0usize;
            let mut note_ok = false;
            let mut notes: Vec<String> = Vec::new();
            let mut hit_flood_wait = false;
            let mut hit_auth_invalid = false;

            if !acc.username.trim().is_empty() {
                lock_or_recover(&discovered_usernames)
                    .insert(acc.id.clone(), acc.username.trim().trim_start_matches('@').to_string());
            } else if cfg_arc.enable_p2p_chat {
                let me_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    r = tokio::time::timeout(Duration::from_secs(10), client.get_me()) => Some(r),
                };
                match me_res {
                    Some(Ok(Ok(me))) => {
                        if let Some(u) = me.username() {
                            if !u.trim().is_empty() {
                                lock_or_recover(&discovered_usernames)
                                    .insert(acc.id.clone(), u.trim().to_string());
                            }
                        }
                    }
                    Some(Ok(Err(e))) => {
                        let msg = safe_invocation_error(&e);
                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                            lease.invalidate().await;
                            mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                            hit_auth_invalid = true;
                            hit_flood_wait = true;
                            notes.push(format!("校验身份: {msg}"));
                        } else if let Some(wk) = extract_wait_error(&e) {
                            mgr.limiter.defer(&acc.id, "warmup_me", wk);
                            hit_flood_wait = true;
                            notes.push(format!("校验身份: {msg}"));
                        }
                    }
                    _ => {}
                }
            }

            // 1. 公开频道随机打乱 + 可选随机抽样浏览与概率点赞
            let mut acc_channels = (*channels_arc).clone();
            acc_channels.shuffle(&mut rand::rng());
            if cfg_arc.channels_per_run > 0 && acc_channels.len() > cfg_arc.channels_per_run {
                acc_channels.truncate(cfg_arc.channels_per_run);
            }
            let react_prob = cfg_arc.reaction_probability.min(100);

            for (c_idx, uname) in acc_channels.iter().enumerate() {
                if cancel.is_cancelled() || hit_flood_wait {
                    break;
                }
                let resolve_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    r = tokio::time::timeout(
                        Duration::from_secs(15),
                        client.resolve_username(uname),
                    ) => r,
                };
                let peer_opt = match resolve_res {
                    Ok(Ok(Some(p))) => tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        r = tokio::time::timeout(Duration::from_secs(10), p.to_ref()) => {
                            r.ok().and_then(|inner| inner.ok()).flatten()
                        }
                    },
                    Ok(Err(e)) => {
                        let msg = safe_invocation_error(&e);
                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                            lease.invalidate().await;
                            mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                            lock_or_recover(&discovered_usernames).remove(&acc.id);
                            hit_auth_invalid = true;
                            hit_flood_wait = true;
                        } else if let Some(wk) = extract_wait_error(&e) {
                            mgr.limiter.defer(&acc.id, uname, wk);
                            hit_flood_wait = true;
                        }
                        notes.push(format!("@{uname}: {msg}"));
                        None
                    }
                    Err(_) => {
                        notes.push(format!("@{uname}: 解析超时"));
                        None
                    }
                    _ => None,
                };

                let Some(peer_ref) = peer_opt else {
                    continue;
                };

                let mut recent_ids: Vec<i32> = Vec::new();
                let mut iter = client.iter_messages(peer_ref).limit(5);
                loop {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let next_m = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        res = tokio::time::timeout(Duration::from_secs(12), iter.next()) => res,
                    };
                    match next_m {
                        Ok(Ok(Some(m))) => recent_ids.push(m.id()),
                        Ok(Ok(None)) => break,
                        Ok(Err(e)) => {
                            let msg = safe_invocation_error(&e);
                            if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                lease.invalidate().await;
                                mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                                lock_or_recover(&discovered_usernames).remove(&acc.id);
                                hit_auth_invalid = true;
                                hit_flood_wait = true;
                                notes.push(format!("@{uname}: {msg}"));
                            } else if let Some(wk) = extract_wait_error(&e) {
                                mgr.limiter.defer(&acc.id, uname, wk);
                                hit_flood_wait = true;
                            }
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if cancel.is_cancelled() {
                    break;
                }

                // 模拟真实阅读停留 1~3 秒后再标已读/互动
                let dwell_ms = rand::rng().random_range(900..=2600);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(dwell_ms)) => {}
                }

                if cfg_arc.read_messages && !recent_ids.is_empty() {
                    let top_mid = recent_ids.iter().copied().max();
                    let read_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        r = mark_dialog_read_with_max_id(&client, peer_ref, top_mid) => r,
                    };
                    if read_res.is_ok() {
                        read_ok += 1;
                    }
                }

                let should_react = cfg_arc.send_reactions
                    && !recent_ids.is_empty()
                    && react_prob > 0
                    && rand::rng().random_range(0..100u8) < react_prob;
                if should_react {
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
                    let react_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        r = tokio::time::timeout(Duration::from_secs(12), client.invoke(&req)) => r,
                    };
                    match react_res {
                        Ok(Ok(_)) => react_ok += 1,
                        Ok(Err(e)) => {
                            if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                let msg = safe_invocation_error(&e);
                                lease.invalidate().await;
                                mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                                lock_or_recover(&discovered_usernames).remove(&acc.id);
                                hit_auth_invalid = true;
                                hit_flood_wait = true;
                                notes.push(format!("@{uname}: {msg}"));
                            } else if let Some(wk) = extract_wait_error(&e) {
                                mgr.limiter.defer(&acc.id, uname, wk);
                                hit_flood_wait = true;
                            }
                        }
                        Err(_) => {}
                    }
                }

                if c_idx + 1 < acc_channels.len() && !cancel.is_cancelled() && !hit_flood_wait {
                    let wait = pick_interval(cfg_arc.action_interval_min, Some(cfg_arc.action_interval_max));
                    if wait > 0
                        && !sleep_with_countdown(wait, &cancel, |rem| {
                            let mut t = lock_or_recover(&task_lock);
                            t.countdown = format!("{} · 养号浏览间隔 {rem}s", acc.phone);
                            mgr.emit_task_countdown(&t);
                        })
                        .await
                    {
                        break;
                    }
                }
            }

            // 2. 可选浏览自身已加入群组（随机抽 1–3 个读消息并标记已读）
            if cfg_arc.browse_joined_groups && !cancel.is_cancelled() && !hit_flood_wait {
                match load_dialog_map(&client, &cancel).await {
                    Ok(dialog_map) => {
                        let mut group_refs: Vec<_> = dialog_map
                            .into_values()
                            .filter(|(info, _)| !info.is_broadcast)
                            .map(|(_, pref)| pref)
                            .collect();
                        group_refs.shuffle(&mut rand::rng());
                        let take_n = rand::rng().random_range(1..=3).min(group_refs.len());
                        for pref in group_refs.into_iter().take(take_n) {
                            if cancel.is_cancelled() || hit_flood_wait {
                                break;
                            }
                            let mut iter = client.iter_messages(pref).limit(3);
                            let mut saw = false;
                            let mut max_seen_id: i32 = 0;
                            loop {
                                if cancel.is_cancelled() {
                                    break;
                                }
                                let next_m = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => break,
                                    res = tokio::time::timeout(Duration::from_secs(10), iter.next()) => res,
                                };
                                match next_m {
                                    Ok(Ok(Some(m))) => {
                                        saw = true;
                                        max_seen_id = max_seen_id.max(m.id());
                                    }
                                    Ok(Ok(None)) => break,
                                    Ok(Err(e)) => {
                                        let msg = safe_invocation_error(&e);
                                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e)
                                        {
                                            lease.invalidate().await;
                                            mgr.record_account_runtime_issue_from_note(
                                                &acc.id, &msg,
                                            );
                                            lock_or_recover(&discovered_usernames).remove(&acc.id);
                                            hit_auth_invalid = true;
                                            hit_flood_wait = true;
                                            notes.push(format!("浏览已加群: {msg}"));
                                        } else if let Some(wk) = extract_wait_error(&e) {
                                            mgr.limiter.defer(&acc.id, "warmup_group", wk);
                                            hit_flood_wait = true;
                                        }
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if cancel.is_cancelled() || hit_flood_wait {
                                break;
                            }
                            if saw {
                                let g_read = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => break,
                                    r = mark_dialog_read_with_max_id(
                                        &client,
                                        pref,
                                        (max_seen_id > 0).then_some(max_seen_id),
                                    ) => r,
                                };
                                if g_read.is_ok() {
                                    group_read_ok += 1;
                                }
                            }
                            let pause_ms = rand::rng().random_range(1200..=3000);
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(pause_ms)) => {}
                            }
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if matches!(
                            crate::tasks::classify_runtime_issue_from_note(&msg),
                            Some(
                                crate::tasks::AccountRuntimeIssue::AuthInvalid
                                    | crate::tasks::AccountRuntimeIssue::Frozen
                            )
                        ) {
                            lease.invalidate().await;
                            mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                            lock_or_recover(&discovered_usernames).remove(&acc.id);
                            hit_auth_invalid = true;
                            hit_flood_wait = true;
                            notes.push(format!("浏览已加群: {msg}"));
                        }
                    }
                }
            }

            if cancel.is_cancelled() {
                mgr.record_item(
                    &task_id,
                    &key,
                    idx as i64,
                    &label,
                    "养号保活",
                    "未完成",
                    "养号已手动停止，可后续断点续跑",
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                mgr.save_task_snapshot(&mut t);
                return;
            }

            // 3. 可选向自身收藏夹发送一条 Spintax 日常备忘
            if cfg_arc.save_note_to_self && !cancel.is_cancelled() && !hit_flood_wait {
                let me_opt = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    r = tokio::time::timeout(Duration::from_secs(12), client.get_me()) => Some(r),
                };
                match me_opt {
                    Some(Ok(Ok(me))) => {
                        let ref_opt = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => None,
                            r = tokio::time::timeout(Duration::from_secs(10), me.to_ref()) => {
                                r.ok().and_then(|inner| inner.ok()).flatten()
                            }
                        };
                        if let Some(self_ref) = ref_opt {
                            let pool = sanitize_non_empty_pool(
                                &cfg_arc.self_messages,
                                vec!["{今日签到|每日保活|日常记录} · {OK|正常|备忘}".to_string()],
                            );
                            let raw_text = &pool[rand::rng().random_range(0..pool.len())];
                            let text = render_spintax(raw_text);
                            let send_opt = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => None,
                                r = tokio::time::timeout(
                                    Duration::from_secs(15),
                                    client.send_message(
                                        self_ref,
                                        build_formatted_message(&text, "plain"),
                                    ),
                                ) => Some(r),
                            };
                            match send_opt {
                                Some(Ok(Ok(_))) => note_ok = true,
                                Some(Ok(Err(e))) => {
                                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                        let msg = safe_invocation_error(&e);
                                        lease.invalidate().await;
                                        mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                                        lock_or_recover(&discovered_usernames).remove(&acc.id);
                                        hit_auth_invalid = true;
                                        notes.push(format!("收藏夹: {msg}"));
                                    } else if let Some(wk) = extract_wait_error(&e) {
                                        mgr.limiter.defer(&acc.id, "saved_messages", wk);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Err(e))) => {
                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                            let msg = safe_invocation_error(&e);
                            lease.invalidate().await;
                            mgr.record_account_runtime_issue_from_note(&acc.id, &msg);
                            lock_or_recover(&discovered_usernames).remove(&acc.id);
                            hit_auth_invalid = true;
                            notes.push(format!("收藏夹: {msg}"));
                        }
                    }
                    _ => {}
                }
            }

            if cancel.is_cancelled() {
                mgr.record_item(
                    &task_id,
                    &key,
                    idx as i64,
                    &label,
                    "养号保活",
                    "未完成",
                    "养号已手动停止，可后续断点续跑",
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                mgr.save_task_snapshot(&mut t);
                return;
            }

            let mut parts = Vec::new();
            if read_ok > 0 {
                parts.push(format!("已读 {read_ok} 频道"));
            }
            if react_ok > 0 {
                parts.push(format!("点赞 {react_ok} 次"));
            }
            if group_read_ok > 0 {
                parts.push(format!("浏览已加群 {group_read_ok} 个"));
            }
            if note_ok {
                parts.push("收藏夹已保活".to_string());
            }
            let actions_done = read_ok + react_ok + group_read_ok + usize::from(note_ok);
            // 仅当该账号具备公开 @username 能够真正进入池内 P2P 互聊阶段时，才允许 0 前置动作计为就绪成功，防止无用户名号白嫖毕业次数
            let p2p_eligible =
                cfg_arc.enable_p2p_chat && lock_or_recover(&discovered_usernames).contains_key(&acc.id);
            if should_count_warmup_account_success(
                actions_done,
                p2p_eligible,
                hit_auth_invalid,
                !notes.is_empty(),
            ) {
                if should_graduate_in_warmup_phase1(actions_done, hit_auth_invalid) {
                    let mut summary_item = parts.join(" · ");
                    let grad_suffix = apply_warmup_graduation_with_audit(&mgr, &acc.id, &cfg_arc);
                    summary_item.push_str(&grad_suffix);
                    mgr.record_item(&task_id, &key, idx as i64, &label, "养号保活", "成功", &summary_item);
                    mgr.append_log(&acc.phone, "自动养号", "成功", &summary_item);
                } else {
                    // 纯 P2P 互聊账号暂不提前记成功或累加毕业次数，待 Phase 4 实际完成互聊往返后再结算
                    lock_or_recover(&deferred_p2p_accounts).insert(
                        acc.id.clone(),
                        (idx as i64, label.clone(), acc.phone.clone()),
                    );
                    mgr.record_item(
                        &task_id,
                        &key,
                        idx as i64,
                        &label,
                        "养号保活",
                        "执行中",
                        "基础连接就绪，等待进入池内互聊结算",
                    );
                }
            } else {
                let err_note = if notes.is_empty() {
                    "未能完成任何频道浏览或互动".to_string()
                } else {
                    notes.join("；")
                };
                mgr.record_item(&task_id, &key, idx as i64, &label, "养号保活", "失败", &err_note);
                mgr.append_log(&acc.phone, "自动养号", "失败", &err_note);
            }

            let mut t = lock_or_recover(&task_lock);
            mgr.recount_task_from_items(&mut t);
            t.summary = format!(
                "养号进度 {}/{} · 成功 {} · 失败 {}",
                t.processed, t.total, t.succeeded, t.failed
            );
            mgr.save_task_snapshot(&mut t);
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    // 4. 账号池内互聊养号阶段（P2P Warmup）：剔除断点续跑中已完成互聊的账号后再两两配对，杜绝重新洗牌引发重复互聊
    if cfg.enable_p2p_chat && !cancel.is_cancelled() {
        let (done_p2p_accounts, done_p2p_pairs) = extract_completed_p2p_state(skip_keys);
        let eligible: Vec<(String, String)> = lock_or_recover(&discovered_usernames)
            .iter()
            .filter(|(k, _)| !done_p2p_accounts.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let pairs = build_p2p_pairs(eligible);
        let mut paired_account_ids: HashSet<String> = HashSet::with_capacity(pairs.len() * 2);
        for ((a_id, _), (b_id, _)) in &pairs {
            paired_account_ids.insert(a_id.clone());
            paired_account_ids.insert(b_id.clone());
        }
        // 校准任务总数为实际账号数 + 已跳过互聊组数 + 本次待执行互聊组数，防止进度条溢出或卡在 < 100%
        {
            let mut t = lock_or_recover(&task_lock);
            t.total = account_ids.len() + done_p2p_pairs + pairs.len();
            mgr.save_task_snapshot(&mut t);
        }
        let p2p_pool = sanitize_non_empty_pool(&cfg.p2p_messages, default_p2p_messages());
        let base_seq = account_ids.len() as i64;
        let task_id = lock_or_recover(&task_lock).id.clone();
        let mut deferred_p2p_failure_reasons: HashMap<String, String> = HashMap::new();

        for (p_idx, ((aid_a, uname_a), (aid_b, uname_b))) in pairs.into_iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            let pkey = canonical_p2p_pair_key(&aid_a, &aid_b);
            let legacy_key_ab = format!("warmup_p2p:{aid_a}:{aid_b}");
            let legacy_key_ba = format!("warmup_p2p:{aid_b}:{aid_a}");
            if skip_keys.contains(&pkey)
                || skip_keys.contains(&legacy_key_ab)
                || skip_keys.contains(&legacy_key_ba)
            {
                continue;
            }
            let (Some(acc_a), Some(acc_b)) = (acc_map.get(&aid_a), acc_map.get(&aid_b)) else {
                continue;
            };
            let pair_label = format!("{} ↔ {}", acc_a.display_label(), acc_b.display_label());
            mgr.record_item(
                &task_id,
                &pkey,
                base_seq + p_idx as i64,
                &pair_label,
                "池内互聊养号",
                "执行中",
                "正在配对互发日常消息",
            );

            let res_a = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    mgr.record_item(
                        &task_id,
                        &pkey,
                        base_seq + p_idx as i64,
                        &pair_label,
                        "池内互聊养号",
                        "未完成",
                        "互聊阶段已手动停止，可后续断点续跑",
                    );
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    break;
                }
                r = mgr.acquire_account_session(acc_a, &settings) => r,
            };
            if cancel.is_cancelled() {
                mgr.record_item(
                    &task_id,
                    &pkey,
                    base_seq + p_idx as i64,
                    &pair_label,
                    "池内互聊养号",
                    "未完成",
                    "互聊阶段已手动停止，可后续断点续跑",
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                mgr.save_task_snapshot(&mut t);
                break;
            }
            let res_b = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    mgr.record_item(
                        &task_id,
                        &pkey,
                        base_seq + p_idx as i64,
                        &pair_label,
                        "池内互聊养号",
                        "未完成",
                        "互聊阶段已手动停止，可后续断点续跑",
                    );
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    break;
                }
                r = mgr.acquire_account_session(acc_b, &settings) => r,
            };
            if cancel.is_cancelled() {
                mgr.record_item(
                    &task_id,
                    &pkey,
                    base_seq + p_idx as i64,
                    &pair_label,
                    "池内互聊养号",
                    "未完成",
                    "互聊阶段已手动停止，可后续断点续跑",
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                mgr.save_task_snapshot(&mut t);
                break;
            }
            let (lease_a, lease_b) = match (res_a, res_b) {
                (Ok(la), Ok(lb)) => (la, lb),
                (ra, rb) => {
                    let mut errs = Vec::new();
                    if let Err(e) = ra {
                        let s = e.to_string();
                        mgr.record_account_runtime_issue_from_note(&acc_a.id, &s);
                        errs.push(format!("{}: {s}", acc_a.display_label()));
                    }
                    if let Err(e) = rb {
                        let s = e.to_string();
                        mgr.record_account_runtime_issue_from_note(&acc_b.id, &s);
                        errs.push(format!("{}: {s}", acc_b.display_label()));
                    }
                    let note = if errs.is_empty() {
                        "配对账号连接失败，跳过本组互聊".to_string()
                    } else {
                        format!("配对账号连接失败（{}），跳过本组互聊", errs.join("；"))
                    };
                    deferred_p2p_failure_reasons.insert(aid_a.clone(), note.clone());
                    deferred_p2p_failure_reasons.insert(aid_b.clone(), note.clone());
                    mgr.record_item(
                        &task_id,
                        &pkey,
                        base_seq + p_idx as i64,
                        &pair_label,
                        "池内互聊养号",
                        "失败",
                        &note,
                    );
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    continue;
                }
            };

            let client_a = lease_a.client().clone();
            let client_b = lease_b.client().clone();
            let mut exchanged = 0usize;
            let mut err_detail = String::new();
            let mut reply_err_detail = String::new();
            let mut cached_ref_b: Option<grammers_session::types::PeerRef> = None;

            let mut p2p_cancelled = false;
            // A -> B（带模拟打字状态、超时护栏与即时取消响应）
            let resolve_b_opt = tokio::select! {
                biased;
                _ = cancel.cancelled() => { p2p_cancelled = true; None }
                r = tokio::time::timeout(
                    Duration::from_secs(15),
                    client_a.resolve_username(&uname_b),
                ) => Some(r),
            };
            match resolve_b_opt {
                Some(Ok(Ok(Some(grammers_client::peer::Peer::User(peer_b)))))
                    if !peer_b.is_self() && !peer_b.is_bot() && !peer_b.deleted() =>
                {
                    let ref_b_opt = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => { p2p_cancelled = true; None }
                        r = tokio::time::timeout(Duration::from_secs(10), peer_b.to_ref()) => {
                            r.ok().and_then(|inner| inner.ok()).flatten()
                        }
                    };
                    if let Some(ref_b) = ref_b_opt {
                        cached_ref_b = Some(ref_b);
                        let typing_req_a = tl::functions::messages::SetTyping {
                            peer: ref_b.into(),
                            top_msg_id: None,
                            action: tl::enums::SendMessageAction::SendMessageTypingAction,
                        };
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => { p2p_cancelled = true; }
                            _ = tokio::time::timeout(
                                Duration::from_secs(5),
                                client_a.invoke(&typing_req_a),
                            ) => {}
                        }
                        if !p2p_cancelled {
                            let typing_ms = rand::rng().random_range(1500..=3200);
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => { p2p_cancelled = true; }
                                _ = tokio::time::sleep(Duration::from_millis(typing_ms)) => {}
                            }
                        }
                        if !p2p_cancelled {
                            let msg_a = render_spintax(&p2p_pool[rand::rng().random_range(0..p2p_pool.len())]);
                            let send_a_opt = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => { p2p_cancelled = true; None }
                                r = tokio::time::timeout(
                                    Duration::from_secs(15),
                                    client_a.send_message(
                                        ref_b,
                                        build_formatted_message(&msg_a, "plain"),
                                    ),
                                ) => Some(r),
                            };
                            match send_a_opt {
                                Some(Ok(Ok(_))) => exchanged += 1,
                                Some(Ok(Err(e))) => {
                                    let err_msg = safe_invocation_error(&e);
                                    mgr.record_account_runtime_issue_from_note(&acc_a.id, &err_msg);
                                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                        lease_a.invalidate().await;
                                    } else if let Some(wk) = extract_wait_error(&e) {
                                        mgr.limiter.defer(&acc_a.id, &uname_b, wk);
                                    }
                                    err_detail = err_msg;
                                }
                                Some(Err(_)) => err_detail = "发送超时".into(),
                                None => {}
                            }
                        }
                    }
                }
                Some(Ok(Err(e))) => {
                    let err_msg = safe_invocation_error(&e);
                    mgr.record_account_runtime_issue_from_note(&acc_a.id, &err_msg);
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        lease_a.invalidate().await;
                    } else if let Some(wk) = extract_wait_error(&e) {
                        mgr.limiter.defer(&acc_a.id, &uname_b, wk);
                    }
                    err_detail = err_msg;
                }
                _ => {}
            }

            // B 收到后停留 2–4 秒，标记已读并带打字态回复 A
            if exchanged > 0 && !p2p_cancelled && !cancel.is_cancelled() {
                let think_ms = rand::rng().random_range(2000..=4200);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => { p2p_cancelled = true; }
                    _ = tokio::time::sleep(Duration::from_millis(think_ms)) => {}
                }
                if !p2p_cancelled {
                    let resolve_a_opt = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => { p2p_cancelled = true; None }
                        r = tokio::time::timeout(
                            Duration::from_secs(15),
                            client_b.resolve_username(&uname_a),
                        ) => Some(r),
                    };
                    match resolve_a_opt {
                        Some(Ok(Ok(Some(grammers_client::peer::Peer::User(peer_a)))))
                            if !peer_a.is_self() && !peer_a.is_bot() && !peer_a.deleted() =>
                        {
                            let ref_a_opt = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => { p2p_cancelled = true; None }
                                r = tokio::time::timeout(Duration::from_secs(10), peer_a.to_ref()) => {
                                    r.ok().and_then(|inner| inner.ok()).flatten()
                                }
                            };
                            if let Some(ref_a) = ref_a_opt {
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => { p2p_cancelled = true; }
                                    _ = mark_dialog_read(&client_b, ref_a) => {}
                                }
                                if !p2p_cancelled {
                                    let typing_req_b = tl::functions::messages::SetTyping {
                                        peer: ref_a.into(),
                                        top_msg_id: None,
                                        action: tl::enums::SendMessageAction::SendMessageTypingAction,
                                    };
                                    tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => { p2p_cancelled = true; }
                                        _ = tokio::time::timeout(
                                            Duration::from_secs(5),
                                            client_b.invoke(&typing_req_b),
                                        ) => {}
                                    }
                                }
                                if !p2p_cancelled {
                                    let typing_ms = rand::rng().random_range(1500..=3000);
                                    tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => { p2p_cancelled = true; }
                                        _ = tokio::time::sleep(Duration::from_millis(typing_ms)) => {}
                                    }
                                }
                                if !p2p_cancelled {
                                    let msg_b = render_spintax(
                                        &p2p_pool[rand::rng().random_range(0..p2p_pool.len())],
                                    );
                                    let send_b_opt = tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => { p2p_cancelled = true; None }
                                        r = tokio::time::timeout(
                                            Duration::from_secs(15),
                                            client_b.send_message(
                                                ref_a,
                                                build_formatted_message(&msg_b, "plain"),
                                            ),
                                        ) => Some(r),
                                    };
                                    match send_b_opt {
                                        Some(Ok(Ok(_))) => {
                                            exchanged += 1;
                                            if let Some(rb) = cached_ref_b {
                                                tokio::select! {
                                                    biased;
                                                    _ = cancel.cancelled() => { p2p_cancelled = true; }
                                                    _ = mark_dialog_read(&client_a, rb) => {}
                                                }
                                            }
                                        }
                                        Some(Ok(Err(e))) => {
                                            let err_msg = safe_invocation_error(&e);
                                            mgr.record_account_runtime_issue_from_note(&acc_b.id, &err_msg);
                                            if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                                lease_b.invalidate().await;
                                            } else if let Some(wk) = extract_wait_error(&e) {
                                                mgr.limiter.defer(&acc_b.id, &uname_a, wk);
                                            }
                                            reply_err_detail = err_msg;
                                        }
                                        Some(Err(_)) => {
                                            reply_err_detail = "回复发送超时".to_string();
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        Some(Ok(Err(e))) => {
                            let err_msg = safe_invocation_error(&e);
                            mgr.record_account_runtime_issue_from_note(&acc_b.id, &err_msg);
                            if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                                lease_b.invalidate().await;
                            } else if let Some(wk) = extract_wait_error(&e) {
                                mgr.limiter.defer(&acc_b.id, &uname_a, wk);
                            }
                            reply_err_detail = err_msg;
                        }
                        Some(Err(_)) => {
                            reply_err_detail = "解析对方用户名超时".to_string();
                        }
                        _ => {}
                    }
                }
            }

            if p2p_cancelled || cancel.is_cancelled() {
                mgr.record_item(
                    &task_id,
                    &pkey,
                    base_seq + p_idx as i64,
                    &pair_label,
                    "池内互聊养号",
                    "未完成",
                    "互聊阶段已手动停止，可后续断点续跑",
                );
                let mut t = lock_or_recover(&task_lock);
                mgr.recount_task_from_items(&mut t);
                mgr.save_task_snapshot(&mut t);
                break;
            }

            if exchanged >= 1 {
                let note = if exchanged >= 2 {
                    format!("双向自然互聊完成（往返 {exchanged} 条 · 已标已读）")
                } else if !reply_err_detail.is_empty() {
                    format!("单向问候已发出（对方回复失败：{reply_err_detail}）")
                } else {
                    "单向问候已发出（对方回复未送达）".to_string()
                };
                mgr.record_item(
                    &task_id,
                    &pkey,
                    base_seq + p_idx as i64,
                    &pair_label,
                    "池内互聊养号",
                    "成功",
                    &note,
                );
                mgr.append_log(&acc_a.phone, "互聊养号", "成功", &format!("与 {} {note}", acc_b.phone));
                if exchanged == 1 && !reply_err_detail.is_empty() {
                    mgr.append_log(
                        &acc_b.phone,
                        "互聊养号",
                        "失败",
                        &format!("回复 {} 失败：{reply_err_detail}", acc_a.phone),
                    );
                    deferred_p2p_failure_reasons.insert(
                        aid_b.clone(),
                        format!("池内互聊回复失败（{reply_err_detail}），未计入养号毕业次数"),
                    );
                }
                // 延迟结算纯 P2P 互聊账号的养号成功与自动毕业：仅真实完成发消息的参与方才计入成功/毕业
                // （exchanged == 1 时仅结算发起方 A，回复失败的 B 交由下方 leftover 记为失败，杜绝故障号白嫖毕业）
                let pair_ids = [&aid_a, &aid_b];
                for &idx in p2p_succeeded_participant_indices(exchanged) {
                    let participant_id = pair_ids[idx];
                    let deferred_entry = lock_or_recover(&deferred_p2p_accounts).remove(participant_id);
                    if let Some((acc_seq, acc_lbl, acc_phone)) = deferred_entry {
                        let grad_suffix = apply_warmup_graduation_with_audit(mgr, participant_id, &cfg);
                        let acc_note = format!("池内互聊养号完成（{note}）{grad_suffix}");
                        mgr.record_item(
                            &task_id,
                            &format!("warmup:{participant_id}"),
                            acc_seq,
                            &acc_lbl,
                            "养号保活",
                            "成功",
                            &acc_note,
                        );
                        mgr.append_log(&acc_phone, "自动养号", "成功", &acc_note);
                    }
                }
            } else {
                let note = if err_detail.is_empty() {
                    "未完成互聊（请确认配对账号均已设置公开 @username）".to_string()
                } else {
                    err_detail
                };
                deferred_p2p_failure_reasons
                    .insert(aid_a.clone(), format!("池内互聊发起失败：{note}"));
                deferred_p2p_failure_reasons
                    .insert(aid_b.clone(), format!("池内互聊未能完成：{note}"));
                mgr.record_item(
                    &task_id,
                    &pkey,
                    base_seq + p_idx as i64,
                    &pair_label,
                    "池内互聊养号",
                    "失败",
                    &note,
                );
            }
            let mut t = lock_or_recover(&task_lock);
            mgr.recount_task_from_items(&mut t);
            t.summary = format!(
                "养号进度 {}/{} · 成功 {} · 失败 {}",
                t.processed, t.total, t.succeeded, t.failed
            );
            mgr.save_task_snapshot(&mut t);
        }

        // 结算未在 P2P 阶段完成互聊的延迟账号（轮空记跳过、互聊失败记失败、取消记未完成，绝不白嫖成功/毕业次数）
        let leftover: Vec<(String, (i64, String, String))> = lock_or_recover(&deferred_p2p_accounts)
            .drain()
            .collect();
        if !leftover.is_empty() {
            for (aid, (acc_seq, acc_lbl, acc_phone)) in leftover {
                let (st, msg) = if cancel.is_cancelled() {
                    (
                        "未完成",
                        "互聊阶段已手动停止，可后续断点续跑".to_string(),
                    )
                } else if paired_account_ids.contains(&aid) {
                    (
                        "失败",
                        deferred_p2p_failure_reasons
                            .remove(&aid)
                            .unwrap_or_else(|| "池内互聊未能完成，未计入养号毕业次数".to_string()),
                    )
                } else {
                    (
                        "跳过",
                        "具备 @username 的健康账号不足或轮空，未能配对池内互聊".to_string(),
                    )
                };
                mgr.record_item(
                    &task_id,
                    &format!("warmup:{aid}"),
                    acc_seq,
                    &acc_lbl,
                    "养号保活",
                    st,
                    &msg,
                );
                if st != "未完成" {
                    mgr.append_log(&acc_phone, "自动养号", st, &msg);
                }
            }
            let mut t = lock_or_recover(&task_lock);
            mgr.recount_task_from_items(&mut t);
            t.summary = format!(
                "养号进度 {}/{} · 成功 {} · 失败 {}",
                t.processed, t.total, t.succeeded, t.failed
            );
            mgr.save_task_snapshot(&mut t);
        }
    } else {
        // 若在进入 Phase 4 前即被手动停止，确保 Phase 1 中等待 P2P 结算的账号转为可续跑「未完成」而非悬挂在「执行中」
        let leftover: Vec<(String, (i64, String, String))> = lock_or_recover(&deferred_p2p_accounts)
            .drain()
            .collect();
        if !leftover.is_empty() {
            let task_id = lock_or_recover(&task_lock).id.clone();
            for (aid, (acc_seq, acc_lbl, _)) in leftover {
                mgr.record_item(
                    &task_id,
                    &format!("warmup:{aid}"),
                    acc_seq,
                    &acc_lbl,
                    "养号保活",
                    "未完成",
                    "养号在进入互聊阶段前已手动停止，可后续断点续跑",
                );
            }
        }
    }

    let mut final_t = lock_or_recover(&task_lock).clone();
    mgr.recount_task_from_items(&mut final_t);
    let status = if cancel.is_cancelled() {
        "已停止"
    } else if final_t.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    let summary = format!(
        "自动养号结束：成功 {}，失败 {}",
        final_t.succeeded, final_t.failed
    );
    mgr.finish_worker(&mut final_t, status, &summary);
    *task = final_t;
}

/// 判定 P2P 互聊组内哪些参与方真实完成了消息发送（0=发起方 A，1=回复方 B）。
/// 仅当双方均完成发消息（`exchanged >= 2`）时双方均计入养号成功与毕业；
/// 单向问候（`exchanged == 1`）仅结算发起方 A，未成功回复的 B 落入失败避免故障号白嫖毕业。
pub(crate) fn p2p_succeeded_participant_indices(exchanged: usize) -> &'static [usize] {
    match exchanged {
        0 => &[],
        1 => &[0],
        _ => &[0, 1],
    }
}
