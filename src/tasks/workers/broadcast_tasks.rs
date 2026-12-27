//! 批量群发后台任务执行器（多轮循环、多号并发隔离、活跃窗口与图片复用）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::{Local, Utc};
use grammers_tl_types as tl;
use rand::Rng;
use rand::seq::SliceRandom;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::models::{BroadcastTarget, DailyQuotaKind, TaskRecord};
use crate::scheduler::{is_within_active_window, seconds_until_window_start};
use crate::tasks::TaskManager;
use crate::telegram::broadcast_ops::{
    ResolvedForward, SendOutcome, broadcast_slowmode_target_key, preload_content_images,
    resolve_forward_source, send_broadcast_item,
};
use crate::telegram::group_ops::load_dialog_map;
use crate::telegram::history_ops::AccountSessionLease;
use crate::telegram::limiter::{pick_interval, seconds_until_next_midnight, sleep_with_countdown};

use super::{BroadcastTaskConfig, load_account_map};

fn lock_or_recover<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// RAII 跨号同群防撞车原子占位守卫：
/// 在并发多号发送前抢占 `(group_id, topic_id)`，防止同轮内其他账号因候选集合动态收缩（某号掉线）而重复进入同一群发送；
/// 发送确认成功（`Sent`）或结果不确定（`UncertainStop`）时调用 [`Self::commit`] 锁定本轮占位，
/// 若在发送前取消或收到 Telegram 明确拒发/慢速延后，Drop 时自动释放占位供后续健康号或末尾补发接管。
pub(crate) struct RoundGroupClaimGuard {
    claimed: Arc<StdMutex<HashSet<(i64, Option<i32>)>>>,
    key: (i64, Option<i32>),
    committed: bool,
}

impl RoundGroupClaimGuard {
    pub(crate) fn try_claim(
        claimed: &Arc<StdMutex<HashSet<(i64, Option<i32>)>>>,
        key: (i64, Option<i32>),
    ) -> Option<Self> {
        if lock_or_recover(claimed).insert(key) {
            Some(Self {
                claimed: Arc::clone(claimed),
                key,
                committed: false,
            })
        } else {
            None
        }
    }

    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for RoundGroupClaimGuard {
    fn drop(&mut self) {
        if !self.committed {
            lock_or_recover(&self.claimed).remove(&self.key);
        }
    }
}

/// 根据全部账号熔断原因归类最终任务终止状态（统一覆盖限流、登录失效、冻结/封禁与连接异常）。
pub(crate) fn classify_broadcast_stop_status(reason: &str) -> &'static str {
    if let Some(issue) = crate::tasks::classify_runtime_issue_from_note(reason) {
        return match issue {
            crate::tasks::AccountRuntimeIssue::PeerFlood => "限流停止",
            crate::tasks::AccountRuntimeIssue::AuthInvalid
            | crate::tasks::AccountRuntimeIssue::Frozen => "账号异常停止",
        };
    }
    if reason.contains("反垃圾") || reason.contains("限流") {
        "限流停止"
    } else if reason.contains("登录")
        || reason.contains("封禁")
        || reason.contains("停用")
        || reason.contains("冻结")
    {
        "账号异常停止"
    } else {
        "连接异常停止"
    }
}

// ---------- 8. Bulk Broadcast (Multi-round / Quiet Hours / Per-Account Isolation & Concurrency) ----------

/// 单个账号在群发任务期间持有的共享长连接租约、对话缓存、转发源及图片媒体复用缓存。
struct AccountBroadcastSession {
    lease: AccountSessionLease,
    dialogs: HashMap<i64, (crate::models::JoinedGroupInfo, grammers_session::types::PeerRef)>,
    forward: Option<ResolvedForward>,
    photo_cache: HashMap<usize, grammers_client::media::Media>,
}

/// 群发成功后尝试自动置顶消息（无管理员/置顶权限或收到取消信号时自动降级跳过，不导致已发消息失败或卡住停机）。
async fn try_pin_sent_message(
    client: &grammers_client::Client,
    peer_ref: grammers_session::types::PeerRef,
    msg_id: i32,
    silent: bool,
    cancel: &CancellationToken,
) -> &'static str {
    if cancel.is_cancelled() {
        return "（已停止跳过置顶）";
    }
    let req = tl::functions::messages::UpdatePinnedMessage {
        silent,
        unpin: false,
        pm_oneside: false,
        peer: peer_ref.into(),
        id: msg_id,
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => "（已停止跳过置顶）",
        r = tokio::time::timeout(Duration::from_secs(12), client.invoke(&req)) => match r {
            Ok(Ok(_)) => "（已自动置顶）",
            Ok(Err(_)) => "（无置顶权限已跳过）",
            Err(_) => "（置顶超时已跳过）",
        }
    }
}

/// 判断某轮群发的全部目标是否均已在 `skip_keys` 中（用于断点恢复/容器重启续跑零等待快进）。
pub(crate) fn is_broadcast_round_fully_skipped(
    round: u32,
    per_round: usize,
    skip_keys: &HashSet<String>,
) -> bool {
    per_round > 0
        && (0..per_round).all(|t_idx| skip_keys.contains(&format!("r{round}:t{t_idx}")))
}

/// 覆盖式群发（发新删旧）待撤回旧消息 ID 集合构造：
/// - 完整保留上一轮相册的所有图片消息 ID（避免仅删首图而残留其余相册图）；
/// - 过滤非正数无效 ID、与本轮新发 ID 重叠的项，并按原始顺序去重。
pub(crate) fn collect_previous_msg_ids_to_delete(
    prev_ids: &[i32],
    current_ids: &[i32],
) -> Vec<i32> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(prev_ids.len());
    for &id in prev_ids {
        if id > 0 && !current_ids.contains(&id) && seen.insert(id) {
            out.push(id);
        }
    }
    out
}

/// 跨号同群防撞车轮值决策（同时剔除已熔断隔离账号、当日配额已满账号及单群永久失败排除集合）：
/// 收集所有覆盖同一 `(group_id, topic_id)` 且仍具备本轮发送资格的账号（同账号去重），
/// 按 `(round - 1) % candidates.len()` 确定本轮唯一负责发送的目标索引，确保某号达日上限后其他覆盖账号立即顺位接管。
pub(crate) fn is_target_assigned_in_round_with_capped(
    targets: &[BroadcastTarget],
    t_idx: usize,
    round: u32,
    dead_accounts: &HashMap<String, String>,
    capped_accounts: &HashSet<String>,
    excluded_targets: &HashSet<(String, i64, Option<i32>)>,
) -> bool {
    let Some(cur) = targets.get(t_idx) else {
        return false;
    };
    let mut seen_accounts: HashSet<&str> = HashSet::new();
    let candidates: Vec<usize> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            t.group_id == cur.group_id
                && t.topic_id == cur.topic_id
                && !dead_accounts.contains_key(&t.account_id)
                && !capped_accounts.contains(&t.account_id)
                && !excluded_targets.contains(&(t.account_id.clone(), t.group_id, t.topic_id))
                && seen_accounts.insert(t.account_id.as_str())
        })
        .map(|(i, _)| i)
        .collect();
    if candidates.is_empty() {
        return false;
    }
    let pick = ((round.saturating_sub(1)) as usize) % candidates.len();
    candidates[pick] == t_idx
}

/// 跨号同群防撞车轮值决策（无日上限剔除集合时的兼容入口）。
#[cfg(test)]
pub(crate) fn is_target_assigned_in_round_with_exclusions(
    targets: &[BroadcastTarget],
    t_idx: usize,
    round: u32,
    dead_accounts: &HashMap<String, String>,
    excluded_targets: &HashSet<(String, i64, Option<i32>)>,
) -> bool {
    let empty_capped = HashSet::new();
    is_target_assigned_in_round_with_capped(
        targets,
        t_idx,
        round,
        dead_accounts,
        &empty_capped,
        excluded_targets,
    )
}

/// 兼容旧签名的防撞车轮值决策包装（无单群永久排除集合时直接委托）。
#[cfg(test)]
pub(crate) fn is_target_assigned_in_round(
    targets: &[BroadcastTarget],
    t_idx: usize,
    round: u32,
    dead_accounts: &HashMap<String, String>,
) -> bool {
    let empty_excluded = HashSet::new();
    is_target_assigned_in_round_with_exclusions(targets, t_idx, round, dead_accounts, &empty_excluded)
}

/// 判断是否已不存在任何可发送的存活账号目标（即所有目标要么所属账号已熔断隔离，要么已在永久失败排除集合中）。
pub(crate) fn are_all_live_targets_excluded(
    targets: &[BroadcastTarget],
    dead_accounts: &HashMap<String, String>,
    excluded_targets: &HashSet<(String, i64, Option<i32>)>,
) -> bool {
    targets.iter().all(|t| {
        dead_accounts.contains_key(&t.account_id)
            || excluded_targets.contains(&(t.account_id.clone(), t.group_id, t.topic_id))
    })
}

/// 根据业务受保护群组绑定表判断单条群发目标在失败时是否允许执行 `auto_leave` 自动退群：
/// 返回 `(是否放行自动退群, 若被业务安全护栏拦截则附带的保护原因列表)`。
pub(crate) fn resolve_broadcast_auto_leave_guard<'a>(
    cfg_auto_leave: bool,
    protected_bindings: &'a HashMap<(String, i64), Vec<String>>,
    account_id: &str,
    group_id: i64,
) -> (bool, Option<&'a [String]>) {
    if !cfg_auto_leave {
        return (false, None);
    }
    if let Some(reasons) = protected_bindings.get(&(account_id.trim().to_string(), group_id)) {
        if !reasons.is_empty() {
            return (false, Some(reasons.as_slice()));
        }
    }
    (true, None)
}

/// 在群发目标触发确定性失败后更新排除集合：
/// - 始终排除当前 `(aid, group_id, topic_id)`；
/// - 若已触发自动退群（`auto_left == true`），说明该账号已退出整个超级群，必须一并排除同号名下该群的全部论坛子话题，
///   避免其余子话题继续报错并允许跨号防撞车场景下其他健康账号立即顺位接管。
pub(crate) fn exclude_broadcast_target_after_failure(
    excluded_targets: &mut HashSet<(String, i64, Option<i32>)>,
    targets: &[BroadcastTarget],
    aid: &str,
    group_id: i64,
    topic_id: Option<i32>,
    auto_left: bool,
) {
    excluded_targets.insert((aid.to_string(), group_id, topic_id));
    if auto_left {
        for t in targets {
            if t.account_id == aid && t.group_id == group_id {
                excluded_targets.insert((aid.to_string(), group_id, t.topic_id));
            }
        }
    }
}

/// 统计仍存活（未熔断隔离）且已达今日群发上限的账号数量，防止「既死又封顶」的账号被 `dead_accounts` 与
/// `round_capped_accounts` 双重计入，导致 `capped_cnt >= live_cnt` 误将尚有配额的健康账号提前停机或跨日休眠。
pub(crate) fn count_live_capped_accounts(
    round_capped: &HashSet<String>,
    dead_accounts: &HashMap<String, String>,
) -> usize {
    round_capped
        .iter()
        .filter(|aid| !dead_accounts.contains_key(*aid))
        .count()
}

/// 根据群发模式决定触发单号每日上限时的子项状态：
/// - 有限轮次（`rounds > 0`）：写入「配额暂停」（不会被 `resume_task` 放入 `skip_keys`，次日点击「继续」自动续发）；
/// - 无限循环（`rounds == 0`）：写入「跳过」（当轮休眠至次日 00:00 后自动进入下一轮发送）。
pub(crate) fn quota_pause_item_state(rounds: u32) -> &'static str {
    if rounds > 0 { "配额暂停" } else { "跳过" }
}

/// 群发定时自毁（发后 N 秒自动撤回广告消息）：持久化写入调度器待撤回队列，容器重启后仍按期执行不丢失。
fn schedule_durable_auto_delete(
    mgr: &TaskManager,
    account_id: &str,
    group_id: i64,
    access_hash: Option<i64>,
    msg_id: i32,
    group_title: &str,
    delay_secs: u64,
) {
    let secs = delay_secs.min(86_400);
    let delete_at_ts = Utc::now().timestamp().saturating_add(secs as i64);
    crate::scheduler::enqueue_pending_auto_delete(
        &mgr.storage,
        crate::scheduler::PendingAutoDelete {
            account_id: account_id.to_string(),
            group_id,
            access_hash,
            group_title: group_title.to_string(),
            msg_id,
            delay_secs: secs,
            delete_at_ts,
            retries: 0,
        },
    );
}

/// 生成群发目标的展示标题（包含轮次与可选论坛子话题编号）。
fn format_broadcast_target_display(round: u32, target: &BroadcastTarget) -> String {
    match target.topic_id {
        Some(tid) if tid > 0 => format!("第{round}轮 · {} [话题 #{tid}]", target.group_title),
        _ => format!("第{round}轮 · {}", target.group_title),
    }
}

/// 组装多文案轮播候选池（合并主正文与附加文案，去空保序）。
fn build_broadcast_text_pool(cfg: &BroadcastTaskConfig) -> Vec<String> {
    let mut pool = Vec::new();
    if !cfg.content.text.trim().is_empty() {
        pool.push(cfg.content.text.clone());
    }
    for alt in &cfg.alt_texts {
        if !alt.trim().is_empty() {
            pool.push(alt.clone());
        }
    }
    pool
}

/// 根据当前轮次与序号选择发送文案（单文案直接返回 `None` 沿用主正文）。
fn pick_broadcast_text_override<'a>(
    pool: &'a [String],
    round: u32,
    pos: usize,
    shuffle: bool,
) -> Option<&'a str> {
    if pool.len() <= 1 {
        return None;
    }
    let idx = if shuffle {
        rand::rng().random_range(0..pool.len())
    } else {
        (round.saturating_sub(1) as usize + pos) % pool.len()
    };
    pool.get(idx).map(String::as_str)
}

/// 若配置了活跃发送时段，则在静默时段内挂起等待，并每秒推送剩余休眠提示。
async fn wait_for_active_window(
    active_start: Option<&str>,
    active_end: Option<&str>,
    cancel: &CancellationToken,
    mgr: &TaskManager,
    task_lock: &StdMutex<TaskRecord>,
) -> bool {
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let now_time = Local::now().time();
        if is_within_active_window(active_start, active_end, now_time) {
            return true;
        }
        let start_label = active_start.unwrap_or("09:00").trim();
        let rem_secs = seconds_until_window_start(start_label, now_time);
        let mins = (rem_secs + 59) / 60;
        {
            let mut t = lock_or_recover(task_lock);
            t.countdown = format!("静默休眠 · 等待 {start_label} 恢复（约 {mins} 分钟）");
            mgr.emit_task_countdown(&t);
        }
        let step = Duration::from_secs(rem_secs.min(15));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return false,
            _ = tokio::time::sleep(step) => {}
        }
    }
}

/// 执行多轮并发批量群发任务：单号故障自动熔断隔离，支持多图轮换与 `copy_media` 复用。
pub(crate) async fn run_broadcast(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let mut cfg: BroadcastTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("任务配置损坏: {e}"));
            return;
        }
    };
    if cfg.targets.is_empty() {
        mgr.finish_worker(task, "异常结束", "群发目标列表为空");
        return;
    }
    let preloaded_opt = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        r = preload_content_images(&mgr.uploads_dir, &cfg.content) => Some(r),
    };
    let preloaded_images = match preloaded_opt {
        None => {
            mgr.finish_worker(task, "已停止", "群发任务已手动停止");
            return;
        }
        Some(Ok(imgs)) => Arc::new(imgs),
        Some(Err(e)) => {
            mgr.finish_worker(task, "异常结束", &e.to_string());
            return;
        }
    };

    let mut acc_map_mut = load_account_map(mgr);
    let mut acc_map = Arc::new(acc_map_mut.clone());
    let per_round = cfg.targets.len();
    task.total = if cfg.rounds == 0 {
        per_round
    } else {
        per_round.saturating_mul(cfg.rounds as usize)
    };
    mgr.save_task_snapshot(task);

    // Group targets by account_id while preserving original target indices
    let mut account_groups: Vec<(String, Vec<(usize, BroadcastTarget)>)> = Vec::new();
    let mut acc_order: HashMap<String, usize> = HashMap::new();
    for (t_idx, target) in cfg.targets.iter().enumerate() {
        if let Some(&pos) = acc_order.get(&target.account_id) {
            account_groups[pos].1.push((t_idx, target.clone()));
        } else {
            acc_order.insert(target.account_id.clone(), account_groups.len());
            account_groups.push((target.account_id.clone(), vec![(t_idx, target.clone())]));
        }
    }
    let mut used_account_ids: HashSet<String> =
        account_groups.iter().map(|(aid, _)| aid.clone()).collect();
    let total_accounts = account_groups.len();
    let concurrency = cfg.concurrency.clamp(1, 5).min(total_accounts.max(1));

    let task_lock = Arc::new(StdMutex::new(task.clone()));
    let excluded_targets: Arc<StdMutex<HashSet<(String, i64, Option<i32>)>>> =
        Arc::new(StdMutex::new(HashSet::new()));
    let dead_accounts: Arc<StdMutex<HashMap<String, String>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    // 覆盖式群发（发新删旧）：记录 `(account_id, group_id, topic_id) -> 上一轮已发全部消息 ID（相册组含多条）`
    let last_sent_msg_ids: Arc<StdMutex<HashMap<(String, i64, Option<i32>), Vec<i32>>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    let sessions: Arc<AsyncMutex<HashMap<String, Arc<AsyncMutex<AccountBroadcastSession>>>>> =
        Arc::new(AsyncMutex::new(HashMap::new()));
    let text_pool = Arc::new(build_broadcast_text_pool(&cfg));
    let mut cfg_arc = Arc::new(cfg.clone());
    let skip_arc = Arc::new(skip_keys.clone());

    let mut round: u32 = 1;
    let mut any_quota_paused = false;
    loop {
        if cancel.is_cancelled() {
            let mut t = lock_or_recover(&task_lock).clone();
            mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
            *task = t;
            return;
        }
        if cfg.rounds > 0 && round > cfg.rounds {
            break;
        }
        // 每轮动态刷新系统设置，确保无限循环群发实时生效最新全局日配额与新号护栏
        let settings = Arc::new(mgr.storage.get_settings().unwrap_or_default());
        // 若开启失败自动退群，每轮动态刷新除当前任务外的业务受保护群组绑定，防止误退角色/搬运/自动回复/监听源频道
        let protected_bindings: Arc<HashMap<(String, i64), Vec<String>>> = if cfg_arc.auto_leave {
            let cur_tid = lock_or_recover(&task_lock).id.clone();
            Arc::new(
                mgr.storage
                    .collect_protected_group_bindings_excluding_task(Some(&cur_tid)),
            )
        } else {
            Arc::new(HashMap::new())
        };
        // 断点恢复/容器重启自动续跑快进：若整轮所有目标已处理，零等待跳过本轮并保持 total 单调不回退
        if is_broadcast_round_fully_skipped(round, per_round, skip_keys) {
            if cfg.rounds == 0 {
                let mut t = lock_or_recover(&task_lock);
                t.total = t.total.max(per_round.saturating_mul(round as usize));
            }
            if cfg.rounds > 0 && round >= cfg.rounds {
                break;
            }
            round += 1;
            continue;
        }
        if cfg.rounds == 0 {
            let mut t = lock_or_recover(&task_lock);
            t.total = t.total.max(per_round.saturating_mul(round as usize));
            mgr.save_task_snapshot(&mut t);
        }

        // Wait for quiet-hours active window before starting this round
        if !wait_for_active_window(
            cfg.active_start.as_deref(),
            cfg.active_end.as_deref(),
            cancel,
            mgr,
            &task_lock,
        )
        .await
        {
            let mut t = lock_or_recover(&task_lock).clone();
            mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
            *task = t;
            return;
        }

        let sem = Arc::new(Semaphore::new(concurrency));
        let mut handles = Vec::with_capacity(account_groups.len());
        let round_capped_accounts: Arc<StdMutex<HashSet<String>>> =
            Arc::new(StdMutex::new(HashSet::new()));
        // 派发本轮并发账号任务前预扫描今日已达群发上限的存活账号（跳过已熔断死号，避免死号被同时计入 dead 与 capped）
        {
            let pre_now = Local::now().naive_local();
            let pre_day = pre_now.format("%Y-%m-%d").to_string();
            let day_quotas = mgr.storage.get_daily_quotas_for_day(&pre_day).unwrap_or_default();
            let dead_guard = lock_or_recover(&dead_accounts);
            let mut pre_capped = lock_or_recover(&round_capped_accounts);
            for (aid, _) in &account_groups {
                if dead_guard.contains_key(aid) {
                    continue;
                }
                let eff_lim = acc_map
                    .get(aid)
                    .map(|a| {
                        crate::models::effective_account_daily_limit(
                            cfg.daily_limit_per_account,
                            settings.global_daily_broadcast_limit,
                            a,
                            &settings,
                            pre_now,
                        )
                    })
                    .unwrap_or(cfg.daily_limit_per_account);
                if eff_lim > 0 {
                    let used = day_quotas.get(aid).map(|q| q.broadcast_sent).unwrap_or(0);
                    if used >= eff_lim {
                        pre_capped.insert(aid.clone());
                    }
                }
            }
        }
        let round_sent_groups: Arc<StdMutex<HashSet<(i64, Option<i32>)>>> =
            Arc::new(StdMutex::new(HashSet::new()));

        for (aid, acc_targets) in &account_groups {
            let aid = aid.clone();
            let acc_targets = acc_targets.clone();
            let sem = Arc::clone(&sem);
            let mgr = Arc::clone(mgr);
            let task_lock = Arc::clone(&task_lock);
            let excluded_targets = Arc::clone(&excluded_targets);
            let dead_accounts = Arc::clone(&dead_accounts);
            let last_sent_msg_ids = Arc::clone(&last_sent_msg_ids);
            let round_capped_accounts = Arc::clone(&round_capped_accounts);
            let round_sent_groups = Arc::clone(&round_sent_groups);
            let sessions = Arc::clone(&sessions);
            let text_pool = Arc::clone(&text_pool);
            let cfg_arc = Arc::clone(&cfg_arc);
            let skip_arc = Arc::clone(&skip_arc);
            let settings = Arc::clone(&settings);
            let protected_bindings = Arc::clone(&protected_bindings);
            let acc_map = Arc::clone(&acc_map);
            let preloaded_images = Arc::clone(&preloaded_images);
            let cancel = cancel.clone();

            handles.push(tokio::spawn(async move {
                let _permit = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    p = sem.acquire_owned() => match p {
                        Ok(v) => v,
                        Err(_) => return,
                    }
                };
                if cancel.is_cancelled() {
                    return;
                }
                let task_id = lock_or_recover(&task_lock).id.clone();

                // Check if this account was already isolated/disabled in a previous round
                if let Some(reason) = lock_or_recover(&dead_accounts).get(&aid).cloned() {
                    for (t_idx, target) in &acc_targets {
                        let seq = ((round - 1) as usize * per_round + *t_idx) as i64;
                        let key = format!("r{round}:t{t_idx}");
                        if skip_arc.contains(&key) {
                            continue;
                        }
                        let target_display = format_broadcast_target_display(round, target);
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "跳过",
                            &format!("账号已熔断跳过：{reason}"),
                        );
                    }
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    return;
                }

                // Filter actionable items for this account in this round (optionally shuffled per round)
                let mut pending_items: Vec<(usize, BroadcastTarget)> = acc_targets
                    .iter()
                    .filter(|(t_idx, _)| !skip_arc.contains(&format!("r{round}:t{t_idx}")))
                    .cloned()
                    .collect();
                if pending_items.is_empty() {
                    return;
                }
                if cfg_arc.shuffle_targets && pending_items.len() > 1 {
                    pending_items.shuffle(&mut rand::rng());
                }

                let fail_account = |reason: &str, alert_event: &'static str, from_pos: usize| {
                    lock_or_recover(&dead_accounts).insert(aid.clone(), reason.to_string());
                    let phone_str = acc_map
                        .get(&aid)
                        .map(|a| a.display_label())
                        .unwrap_or_else(|| aid.clone());
                    for (t_idx, target) in pending_items.iter().skip(from_pos) {
                        let seq = ((round - 1) as usize * per_round + *t_idx) as i64;
                        let key = format!("r{round}:t{t_idx}");
                        let target_display = format_broadcast_target_display(round, target);
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "失败",
                            &format!("账号隔离停止：{reason}"),
                        );
                    }
                    mgr.append_log(
                        acc_map.get(&aid).map(|a| a.phone.as_str()).unwrap_or(&aid),
                        "群发账号隔离",
                        "失败",
                        reason,
                    );
                    if total_accounts > 1 {
                        mgr.notify_alert(
                            alert_event,
                            format!("单账号异常已隔离 ({phone_str})"),
                            format!("原因：{reason}\n其他健康账号将继续执行本群发任务。"),
                        );
                    }
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                };

                // 综合任务级上限 + 全局安全日配额护栏 + 新号保护档位计算本号实际日上限
                let now_dt = Local::now().naive_local();
                let mut eff_broadcast_limit = acc_map
                    .get(&aid)
                    .map(|a| {
                        crate::models::effective_account_daily_limit(
                            cfg_arc.daily_limit_per_account,
                            settings.global_daily_broadcast_limit,
                            a,
                            &settings,
                            now_dt,
                        )
                    })
                    .unwrap_or(cfg_arc.daily_limit_per_account);
                let mut quota_day = now_dt.format("%Y-%m-%d").to_string();
                let mut sent_today_for_acc = if eff_broadcast_limit > 0 {
                    mgr.storage
                        .get_daily_quotas_for_day(&quota_day)
                        .ok()
                        .and_then(|m| m.get(&aid).map(|q| q.broadcast_sent))
                        .unwrap_or(0)
                } else {
                    0
                };
                if eff_broadcast_limit > 0 && sent_today_for_acc >= eff_broadcast_limit {
                    lock_or_recover(&round_capped_accounts).insert(aid.clone());
                    let q_state = quota_pause_item_state(cfg_arc.rounds);
                    let cap_note = if cfg_arc.rounds > 0 {
                        format!(
                            "已达单号今日群发上限（{eff_broadcast_limit} 条），已暂停等待次日点击「继续」续跑"
                        )
                    } else {
                        format!(
                            "已达单号今日群发上限（{eff_broadcast_limit} 条），本轮自动跳过"
                        )
                    };
                    for (t_idx, target) in &pending_items {
                        let seq = ((round - 1) as usize * per_round + *t_idx) as i64;
                        let key = format!("r{round}:t{t_idx}");
                        let target_display = format_broadcast_target_display(round, target);
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            q_state,
                            &cap_note,
                        );
                    }
                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                    return;
                }

                // Ensure connected session for this account via shared pool (prevents AUTH_KEY_DUPLICATED)
                let session_arc = {
                    let guard = sessions.lock().await;
                    guard.get(&aid).cloned()
                };

                let session_arc = match session_arc {
                    Some(s) => s,
                    None => {
                        let Some(acc) = acc_map.get(&aid) else {
                            fail_account("账号已移除", "account_error", 0);
                            return;
                        };
                        let (first_idx, first_target) = &pending_items[0];
                        let first_seq = ((round - 1) as usize * per_round + *first_idx) as i64;
                        mgr.record_item(
                            &task_id,
                            format!("r{round}:t{first_idx}"),
                            first_seq,
                            &first_target.account_label,
                            format_broadcast_target_display(round, first_target),
                            "准备中",
                            "连接 Telegram 并核对已加入群组",
                        );
                        let lease_opt = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => None,
                            r = mgr.acquire_account_session(acc, &settings) => Some(r),
                        };
                        let lease = match lease_opt {
                            None => {
                                mgr.record_item(
                                    &task_id,
                                    format!("r{round}:t{first_idx}"),
                                    first_seq,
                                    &first_target.account_label,
                                    format_broadcast_target_display(round, first_target),
                                    "未完成",
                                    "群发已手动停止，未发送",
                                );
                                return;
                            }
                            Some(Ok(l)) => l,
                            Some(Err(e)) => {
                                if cancel.is_cancelled() {
                                    mgr.record_item(
                                        &task_id,
                                        format!("r{round}:t{first_idx}"),
                                        first_seq,
                                        &first_target.account_label,
                                        format_broadcast_target_display(round, first_target),
                                        "未完成",
                                        "群发已手动停止，未发送",
                                    );
                                    return;
                                }
                                let err_str = e.to_string();
                                mgr.record_account_runtime_issue_from_note(&aid, &err_str);
                                fail_account(&err_str, "account_error", 0);
                                return;
                            }
                        };
                        let dmap = match load_dialog_map(lease.client(), &cancel).await {
                            Ok(d) => d,
                            Err(e) => {
                                if cancel.is_cancelled() {
                                    mgr.record_item(
                                        &task_id,
                                        format!("r{round}:t{first_idx}"),
                                        first_seq,
                                        &first_target.account_label,
                                        format_broadcast_target_display(round, first_target),
                                        "未完成",
                                        "群发已手动停止，未发送",
                                    );
                                    return;
                                }
                                let err_str = e.to_string();
                                mgr.record_account_runtime_issue_from_note(&aid, &err_str);
                                if matches!(
                                    crate::tasks::classify_runtime_issue_from_note(&err_str),
                                    Some(
                                        crate::tasks::AccountRuntimeIssue::AuthInvalid
                                            | crate::tasks::AccountRuntimeIssue::Frozen
                                    )
                                ) {
                                    lease.invalidate().await;
                                }
                                fail_account(&err_str, "account_error", 0);
                                return;
                            }
                        };
                        let fwd = if cfg_arc.content.kind == "forward" {
                            let fwd_opt = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => None,
                                r = resolve_forward_source(
                                    lease.client(),
                                    &cfg_arc.content.link,
                                    &dmap,
                                ) => Some(r),
                            };
                            match fwd_opt {
                                None => {
                                    mgr.record_item(
                                        &task_id,
                                        format!("r{round}:t{first_idx}"),
                                        first_seq,
                                        &first_target.account_label,
                                        format_broadcast_target_display(round, first_target),
                                        "未完成",
                                        "群发已手动停止，未发送",
                                    );
                                    return;
                                }
                                Some(Ok(f)) => Some(f),
                                Some(Err(e)) => {
                                    if cancel.is_cancelled() {
                                        mgr.record_item(
                                            &task_id,
                                            format!("r{round}:t{first_idx}"),
                                            first_seq,
                                            &first_target.account_label,
                                            format_broadcast_target_display(round, first_target),
                                            "未完成",
                                            "群发已手动停止，未发送",
                                        );
                                        return;
                                    }
                                    let err_str = e.to_string();
                                    mgr.record_account_runtime_issue_from_note(&aid, &err_str);
                                    if matches!(
                                        crate::tasks::classify_runtime_issue_from_note(&err_str),
                                        Some(
                                            crate::tasks::AccountRuntimeIssue::AuthInvalid
                                                | crate::tasks::AccountRuntimeIssue::Frozen
                                        )
                                    ) {
                                        lease.invalidate().await;
                                    }
                                    fail_account(&err_str, "account_error", 0);
                                    return;
                                }
                            }
                        } else {
                            None
                        };
                        let new_sess = Arc::new(AsyncMutex::new(AccountBroadcastSession {
                            lease,
                            dialogs: dmap,
                            forward: fwd,
                            photo_cache: HashMap::new(),
                        }));
                        sessions
                            .lock()
                            .await
                            .insert(aid.clone(), Arc::clone(&new_sess));
                        new_sess
                    }
                };

                let mut sent_in_round = false;
                let mut seen_this_round: HashSet<(i64, Option<i32>)> = HashSet::new();
                let mut deferred_slowmode: Vec<(usize, usize, BroadcastTarget, i64, String, String)> =
                    Vec::new();
                let max_inline_slowmode = if cfg_arc.slowmode_skip_secs > 0 {
                    Some(cfg_arc.slowmode_skip_secs)
                } else {
                    None
                };
                let phone_str = acc_map
                    .get(&aid)
                    .map(|a| a.phone.clone())
                    .unwrap_or_else(|| aid.clone());

                let finalize_deferred_as_stopped =
                    |items: &[(usize, usize, BroadcastTarget, i64, String, String)], start_idx: usize| {
                        for (_, _, dtgt, dseq, dkey, ddisp) in items.iter().skip(start_idx) {
                            mgr.record_item(
                                &task_id,
                                dkey,
                                *dseq,
                                &dtgt.account_label,
                                ddisp,
                                "未完成",
                                "群发已手动停止，未完成慢速补发",
                            );
                        }
                    };

                for (pos, (t_idx, target)) in pending_items.iter().enumerate() {
                    if cancel.is_cancelled() {
                        finalize_deferred_as_stopped(&deferred_slowmode, 0);
                        return;
                    }
                    let seq = ((round - 1) as usize * per_round + *t_idx) as i64;
                    let key = format!("r{round}:t{t_idx}");
                    let target_display = format_broadcast_target_display(round, target);

                    // 单号每日群发上限实时检查（跨午夜自动清零重新读取）
                    if eff_broadcast_limit > 0 {
                        let cur_now = Local::now().naive_local();
                        let cur_day = cur_now.format("%Y-%m-%d").to_string();
                        if cur_day != quota_day {
                            quota_day = cur_day;
                            sent_today_for_acc = mgr
                                .storage
                                .get_daily_quotas_for_day(&quota_day)
                                .ok()
                                .and_then(|m| m.get(&aid).map(|q| q.broadcast_sent))
                                .unwrap_or(0);
                            if let Some(a) = acc_map.get(&aid) {
                                eff_broadcast_limit = crate::models::effective_account_daily_limit(
                                    cfg_arc.daily_limit_per_account,
                                    settings.global_daily_broadcast_limit,
                                    a,
                                    &settings,
                                    cur_now,
                                );
                            }
                        }
                        if sent_today_for_acc >= eff_broadcast_limit {
                            lock_or_recover(&round_capped_accounts).insert(aid.clone());
                            let q_state = quota_pause_item_state(cfg_arc.rounds);
                            let cap_note = if cfg_arc.rounds > 0 {
                                format!(
                                    "已达单号今日群发上限（{eff_broadcast_limit} 条），剩余目标已暂停等待次日点击「继续」续跑"
                                )
                            } else {
                                format!(
                                    "已达单号今日群发上限（{eff_broadcast_limit} 条），本轮剩余目标跳过"
                                )
                            };
                            for (rt_idx, rtarget) in pending_items.iter().skip(pos) {
                                let rseq = ((round - 1) as usize * per_round + *rt_idx) as i64;
                                let rkey = format!("r{round}:t{rt_idx}");
                                let rdisp = format_broadcast_target_display(round, rtarget);
                                mgr.record_item(
                                    &task_id,
                                    &rkey,
                                    rseq,
                                    &rtarget.account_label,
                                    &rdisp,
                                    q_state,
                                    &cap_note,
                                );
                            }
                            let mut t = lock_or_recover(&task_lock);
                            mgr.recount_task_from_items(&mut t);
                            mgr.save_task_snapshot(&mut t);
                            break;
                        }
                    }

                    if lock_or_recover(&excluded_targets).contains(&(
                        aid.clone(),
                        target.group_id,
                        target.topic_id,
                    )) {
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "跳过",
                            "此前发送失败，已从本任务后续轮次移除",
                        );
                        let mut t = lock_or_recover(&task_lock);
                        mgr.recount_task_from_items(&mut t);
                        mgr.save_task_snapshot(&mut t);
                        continue;
                    }
                    if !seen_this_round.insert((target.group_id, target.topic_id)) {
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "跳过",
                            "重复的账号与群组/话题",
                        );
                        let mut t = lock_or_recover(&task_lock);
                        mgr.recount_task_from_items(&mut t);
                        mgr.save_task_snapshot(&mut t);
                        continue;
                    }
                    let mut group_claim_guard: Option<RoundGroupClaimGuard> = None;
                    if cfg_arc.dedup_group_across_accounts {
                        let gt_key = (target.group_id, target.topic_id);
                        let already_sent_in_round =
                            lock_or_recover(&round_sent_groups).contains(&gt_key);
                        let assigned = if already_sent_in_round {
                            false
                        } else {
                            let dead_guard = lock_or_recover(&dead_accounts);
                            let capped_guard = lock_or_recover(&round_capped_accounts);
                            let excl_guard = lock_or_recover(&excluded_targets);
                            is_target_assigned_in_round_with_capped(
                                &cfg_arc.targets,
                                *t_idx,
                                round,
                                &dead_guard,
                                &capped_guard,
                                &excl_guard,
                            )
                        };
                        let claim_failed = if assigned {
                            match RoundGroupClaimGuard::try_claim(&round_sent_groups, gt_key) {
                                Some(guard) => {
                                    group_claim_guard = Some(guard);
                                    false
                                }
                                None => true,
                            }
                        } else {
                            false
                        };
                        if !assigned || claim_failed {
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "跳过",
                                if already_sent_in_round || claim_failed {
                                    "跨号同群防撞车：本轮已由其他覆盖账号接管或完成发送"
                                } else {
                                    "跨号同群防撞车：本轮已由其他覆盖账号轮值发送"
                                },
                            );
                            let mut t = lock_or_recover(&task_lock);
                            mgr.recount_task_from_items(&mut t);
                            mgr.save_task_snapshot(&mut t);
                            continue;
                        }
                    }

                    // Quiet-hours active window check before each send
                    if !wait_for_active_window(
                        cfg_arc.active_start.as_deref(),
                        cfg_arc.active_end.as_deref(),
                        &cancel,
                        &mgr,
                        &task_lock,
                    )
                    .await
                    {
                        finalize_deferred_as_stopped(&deferred_slowmode, 0);
                        return;
                    }

                    let target_info = {
                        let sess = session_arc.lock().await;
                        sess.dialogs.get(&target.group_id).cloned()
                    };
                    let Some((info, peer_ref)) = target_info else {
                        lock_or_recover(&excluded_targets).insert((
                            aid.clone(),
                            target.group_id,
                            target.topic_id,
                        ));
                        mgr.record_item(
                            &task_id,
                            &key,
                            seq,
                            &target.account_label,
                            &target_display,
                            "失败",
                            "当前账号已加入的群组中未找到该目标",
                        );
                        let mut t = lock_or_recover(&task_lock);
                        mgr.recount_task_from_items(&mut t);
                        mgr.save_task_snapshot(&mut t);
                        continue;
                    };

                    if sent_in_round {
                        let wait_secs = pick_interval(cfg_arc.interval, cfg_arc.interval_max);
                        if wait_secs > 0 {
                            if !sleep_with_countdown(wait_secs, &cancel, |rem| {
                                let mut t = lock_or_recover(&task_lock);
                                t.countdown = if rem > 0 {
                                    format!("{rem} 秒")
                                } else {
                                    String::new()
                                };
                                mgr.emit_task_countdown(&t);
                            })
                            .await
                            {
                                finalize_deferred_as_stopped(&deferred_slowmode, 0);
                                return;
                            }
                        }
                    }

                    mgr.record_item(
                        &task_id,
                        &key,
                        seq,
                        &target.account_label,
                        &target_display,
                        "发送中",
                        "等待 Telegram 返回结果",
                    );

                    let text_override = pick_broadcast_text_override(
                        &text_pool,
                        round,
                        pos,
                        cfg_arc.shuffle_targets,
                    );
                    let (allow_auto_leave, protected_reasons) = resolve_broadcast_auto_leave_guard(
                        cfg_arc.auto_leave,
                        &protected_bindings,
                        &aid,
                        target.group_id,
                    );
                    let mut persisted_wait = false;
                    let (outcome, client_for_delete) = {
                        let mut sess = session_arc.lock().await;
                        let client_clone = sess.lease.client().clone();
                        let fwd_clone = sess.forward.clone();
                        let res = send_broadcast_item(
                            &client_clone,
                            &aid,
                            &info,
                            peer_ref,
                            target.topic_id,
                            &cfg_arc.content,
                            text_override,
                            &preloaded_images,
                            seq as usize,
                            &mut sess.photo_cache,
                            fwd_clone.as_ref(),
                            allow_auto_leave,
                            max_inline_slowmode,
                            &mgr.limiter,
                            &cancel,
                            |wstate, rem| {
                                if rem > 0 {
                                    let mut t = lock_or_recover(&task_lock);
                                    t.countdown = format!("{wstate} {rem} 秒");
                                    t.hold_until = Utc::now().timestamp() as f64 + rem as f64;
                                    let msg = format!("{wstate}，还需等待 {rem} 秒，到时自动继续");
                                    if !persisted_wait {
                                        persisted_wait = true;
                                        mgr.record_item(
                                            &task_id,
                                            &key,
                                            seq,
                                            &target.account_label,
                                            &target_display,
                                            wstate,
                                            msg,
                                        );
                                        mgr.save_task_snapshot(&mut t);
                                    } else {
                                        mgr.emit_item_countdown(
                                            &task_id,
                                            &key,
                                            seq,
                                            &target.account_label,
                                            &target_display,
                                            wstate,
                                            msg,
                                        );
                                        mgr.emit_task_countdown(&t);
                                    }
                                }
                            },
                        )
                        .await;
                        (res, client_clone)
                    };

                    {
                        let mut t = lock_or_recover(&task_lock);
                        t.hold_until = 0.0;
                    }

                    match outcome {
                        SendOutcome::Sent { mut note, msg_ids } => {
                            let primary_msg_id = msg_ids.first().copied();
                            sent_in_round = true;
                            if let Some(g) = group_claim_guard.take() {
                                g.commit();
                            } else {
                                lock_or_recover(&round_sent_groups)
                                    .insert((target.group_id, target.topic_id));
                            }
                            let today_ymd = Local::now().format("%Y-%m-%d").to_string();
                            let db_sent = mgr
                                .storage
                                .increment_daily_quota(
                                    &aid,
                                    &today_ymd,
                                    DailyQuotaKind::Broadcast,
                                    1,
                                )
                                .unwrap_or_else(|_| {
                                    if quota_day == today_ymd {
                                        sent_today_for_acc + 1
                                    } else {
                                        1
                                    }
                                });
                            quota_day = today_ymd;
                            sent_today_for_acc = db_sent;
                            // 覆盖式群发（发新删旧）：新消息/相册发出成功后一次性撤回本任务上一轮在该群/话题的全部旧消息
                            if cfg_arc.delete_previous && !msg_ids.is_empty() {
                                let prev_mids = lock_or_recover(&last_sent_msg_ids).insert(
                                    (aid.clone(), target.group_id, target.topic_id),
                                    msg_ids.clone(),
                                );
                                if let Some(old_mids) = prev_mids {
                                    let del_ids = collect_previous_msg_ids_to_delete(
                                        &old_mids,
                                        &msg_ids,
                                    );
                                    if !del_ids.is_empty() && !cancel.is_cancelled() {
                                        let del_ok = tokio::select! {
                                            biased;
                                            _ = cancel.cancelled() => false,
                                            r = tokio::time::timeout(
                                                Duration::from_secs(10),
                                                client_for_delete.delete_messages(peer_ref, &del_ids),
                                            ) => matches!(r, Ok(Ok(_))),
                                        };
                                        if del_ok {
                                            if del_ids.len() == 1 {
                                                note.push_str(&format!(
                                                    "（已覆盖撤回旧消息 #{}）",
                                                    del_ids[0]
                                                ));
                                            } else {
                                                note.push_str(&format!(
                                                    "（已覆盖撤回旧相册 {} 条消息）",
                                                    del_ids.len()
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            if cfg_arc.pin_after_send {
                                if let Some(new_mid) = primary_msg_id {
                                    let pin_note = try_pin_sent_message(
                                        &client_for_delete,
                                        peer_ref,
                                        new_mid,
                                        cfg_arc.pin_silent,
                                        &cancel,
                                    )
                                    .await;
                                    note.push_str(pin_note);
                                }
                            }
                            if cfg_arc.auto_delete_after_secs > 0 && !msg_ids.is_empty() {
                                let secs = cfg_arc.auto_delete_after_secs.min(86_400);
                                note.push_str(&format!("（将于 {} 秒后自动撤回）", secs));
                                for &new_mid in &msg_ids {
                                    schedule_durable_auto_delete(
                                        &mgr,
                                        &aid,
                                        target.group_id,
                                        info.access_hash.or(target.access_hash),
                                        new_mid,
                                        &target.group_title,
                                        secs,
                                    );
                                }
                            }
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "成功",
                                &note,
                            );
                            let _ = mgr
                                .storage
                                .clear_engage_write_blocks(&[(aid.clone(), target.group_id)]);
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "成功",
                                &note,
                            );
                        }
                        SendOutcome::Stopped => {
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "未完成",
                                "群发已手动停止，未发送",
                            );
                            finalize_deferred_as_stopped(&deferred_slowmode, 0);
                            return;
                        }
                        SendOutcome::SlowModeDeferred { wait_secs } => {
                            // 单群长慢速模式不阻塞整号：记入本轮末尾复查队列，立刻继续发送其余群组
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "慢速延后",
                                &format!(
                                    "群组慢速冷却中（需等 {wait_secs}s），已先发其余群组，本轮末尾自动复查"
                                ),
                            );
                            deferred_slowmode.push((
                                pos,
                                *t_idx,
                                target.clone(),
                                seq,
                                key.clone(),
                                target_display.clone(),
                            ));
                        }
                        SendOutcome::DefinitiveFailure {
                            mut note,
                            auto_left,
                            write_blocked,
                        } => {
                            if !auto_left {
                                if let Some(reasons) = protected_reasons {
                                    note.push_str(&format!(
                                        "（业务护栏保护：已绑定{}，已跳过自动退群）",
                                        reasons.join("、")
                                    ));
                                }
                            }
                            sent_in_round = true;
                            exclude_broadcast_target_after_failure(
                                &mut lock_or_recover(&excluded_targets),
                                &cfg_arc.targets,
                                &aid,
                                target.group_id,
                                target.topic_id,
                                auto_left,
                            );
                            if auto_left {
                                let _ = mgr
                                    .storage
                                    .clear_engage_write_blocks(&[(aid.clone(), target.group_id)]);
                                let mut sess = session_arc.lock().await;
                                sess.dialogs.remove(&target.group_id);
                                drop(sess);
                                // 自动退群成功后同步从持久化群组缓存移除该群，避免目标选择器继续展示已退出群聊
                                if let Ok(Some((_fetched_at, complete, cache_note, mut groups))) =
                                    mgr.storage.get_joined_groups_cache(&aid)
                                {
                                    let before = groups.len();
                                    groups.retain(|g| g.id != target.group_id);
                                    if groups.len() != before {
                                        let _ = mgr.storage.save_joined_groups(
                                            &aid,
                                            complete,
                                            &cache_note,
                                            &groups,
                                        );
                                    }
                                }
                            } else if write_blocked {
                                let _ = mgr.storage.record_engage_write_block(
                                    &aid,
                                    target.group_id,
                                    &note,
                                );
                            }
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "失败",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "失败",
                                &note,
                            );
                        }
                        SendOutcome::UncertainStop(note) => {
                            // 结果未知时保留本轮防撞车占位，防止同轮其他覆盖账号补发导致重复广告
                            if let Some(g) = group_claim_guard.take() {
                                g.commit();
                            }
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "结果未知",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "结果未知",
                                &note,
                            );
                            for (_, _, rtgt, rseq, rkey, rdisp) in &deferred_slowmode {
                                mgr.record_item(
                                    &task_id,
                                    rkey,
                                    *rseq,
                                    &rtgt.account_label,
                                    rdisp,
                                    "失败",
                                    &format!("账号隔离停止：{note}"),
                                );
                            }
                            // 隔离异常账号时立即释放其长连接租约，避免多轮/无限群发占用连接
                            sessions.lock().await.remove(&aid);
                            fail_account(&note, "account_error", pos + 1);
                            return;
                        }
                        SendOutcome::FatalStop(note) => {
                            mgr.record_account_runtime_issue_from_note(&aid, &note);
                            if matches!(
                                crate::tasks::classify_runtime_issue_from_note(&note),
                                Some(
                                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                                        | crate::tasks::AccountRuntimeIssue::Frozen
                                )
                            ) {
                                mgr.invalidate_account_session(&aid).await;
                            }
                            mgr.record_item(
                                &task_id,
                                &key,
                                seq,
                                &target.account_label,
                                &target_display,
                                "失败",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "失败",
                                &note,
                            );
                            for (_, _, rtgt, rseq, rkey, rdisp) in &deferred_slowmode {
                                mgr.record_item(
                                    &task_id,
                                    rkey,
                                    *rseq,
                                    &rtgt.account_label,
                                    rdisp,
                                    "失败",
                                    &format!("账号隔离停止：{note}"),
                                );
                            }
                            let ev = if note.contains("反垃圾") || note.contains("限流") {
                                "rate_limit"
                            } else {
                                "account_error"
                            };
                            // 隔离限流/掉线账号时立即断开并回收连接租约
                            sessions.lock().await.remove(&aid);
                            fail_account(&note, ev, pos + 1);
                            return;
                        }
                    }

                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    let round_label = if cfg_arc.rounds == 0 {
                        format!("第 {round} 轮（无限）")
                    } else {
                        format!("第 {round} / {} 轮", cfg_arc.rounds)
                    };
                    let dead_n = lock_or_recover(&dead_accounts).len();
                    let iso_part = if dead_n > 0 {
                        format!(" · 已隔离 {dead_n} 号")
                    } else {
                        String::new()
                    };
                    t.summary = format!(
                        "{round_label} · 已处理 {} / {}{iso_part}",
                        t.processed, t.total
                    );
                    mgr.save_task_snapshot(&mut t);
                }

                // 本轮末尾复查因慢速模式延后的群：若冷却已结束则补发，仍处于长冷却则标记跳过不阻塞下轮
                for (d_idx, (pos, _t_idx, target, seq, key, target_display)) in
                    deferred_slowmode.iter().enumerate()
                {
                    let pos = *pos;
                    let seq = *seq;
                    if cancel.is_cancelled() {
                        finalize_deferred_as_stopped(&deferred_slowmode, d_idx);
                        return;
                    }
                    if eff_broadcast_limit > 0 {
                        let cur_now = Local::now().naive_local();
                        let cur_day = cur_now.format("%Y-%m-%d").to_string();
                        if cur_day != quota_day {
                            quota_day = cur_day;
                            sent_today_for_acc = mgr
                                .storage
                                .get_daily_quotas_for_day(&quota_day)
                                .ok()
                                .and_then(|m| m.get(&aid).map(|q| q.broadcast_sent))
                                .unwrap_or(0);
                            if let Some(a) = acc_map.get(&aid) {
                                eff_broadcast_limit = crate::models::effective_account_daily_limit(
                                    cfg_arc.daily_limit_per_account,
                                    settings.global_daily_broadcast_limit,
                                    a,
                                    &settings,
                                    cur_now,
                                );
                            }
                        }
                        if sent_today_for_acc >= eff_broadcast_limit {
                            lock_or_recover(&round_capped_accounts).insert(aid.clone());
                            let q_state = quota_pause_item_state(cfg_arc.rounds);
                            mgr.record_item(
                                &task_id,
                                key,
                                seq,
                                &target.account_label,
                                target_display,
                                q_state,
                                &if cfg_arc.rounds > 0 {
                                    format!(
                                        "已达单号今日群发上限（{eff_broadcast_limit} 条），慢速延后目标已暂停等待次日继续"
                                    )
                                } else {
                                    format!(
                                        "已达单号今日群发上限（{eff_broadcast_limit} 条），慢速延后目标跳过"
                                    )
                                },
                            );
                            let mut t = lock_or_recover(&task_lock);
                            mgr.recount_task_from_items(&mut t);
                            mgr.save_task_snapshot(&mut t);
                            continue;
                        }
                    }
                    let mut retry_claim_guard: Option<RoundGroupClaimGuard> = None;
                    if cfg_arc.dedup_group_across_accounts {
                        let gt_key = (target.group_id, target.topic_id);
                        match RoundGroupClaimGuard::try_claim(&round_sent_groups, gt_key) {
                            Some(guard) => retry_claim_guard = Some(guard),
                            None => {
                                mgr.record_item(
                                    &task_id,
                                    key,
                                    seq,
                                    &target.account_label,
                                    target_display,
                                    "跳过",
                                    "跨号同群防撞车：本轮已由其他覆盖账号接管或完成发送",
                                );
                                let mut t = lock_or_recover(&task_lock);
                                mgr.recount_task_from_items(&mut t);
                                mgr.save_task_snapshot(&mut t);
                                continue;
                            }
                        }
                    }
                    let slow_tkey = broadcast_slowmode_target_key(target.group_id);
                    let rem = mgr.limiter.slowmode_remaining_secs(&aid, &slow_tkey);
                    let still_too_long = max_inline_slowmode.is_some_and(|cap| rem > cap);
                    if still_too_long {
                        let skip_note = format!(
                            "群组慢速冷却中（仍需等待 {rem} 秒），本轮已跳过不阻塞其他群，冷却结束后下轮自动发送"
                        );
                        mgr.record_item(
                            &task_id,
                            key,
                            seq,
                            &target.account_label,
                            target_display,
                            "跳过",
                            &skip_note,
                        );
                        mgr.append_log(
                            &phone_str,
                            &format!("群发 · {}", target.group_title),
                            "跳过",
                            &skip_note,
                        );
                        let mut t = lock_or_recover(&task_lock);
                        mgr.recount_task_from_items(&mut t);
                        mgr.save_task_snapshot(&mut t);
                        continue;
                    }

                    if !wait_for_active_window(
                        cfg_arc.active_start.as_deref(),
                        cfg_arc.active_end.as_deref(),
                        &cancel,
                        &mgr,
                        &task_lock,
                    )
                    .await
                    {
                        finalize_deferred_as_stopped(&deferred_slowmode, d_idx);
                        return;
                    }
                    let target_info = {
                        let sess = session_arc.lock().await;
                        sess.dialogs.get(&target.group_id).cloned()
                    };
                    let Some((info, peer_ref)) = target_info else {
                        mgr.record_item(
                            &task_id,
                            key,
                            seq,
                            &target.account_label,
                            target_display,
                            "跳过",
                            "本轮已自动退群或失去该群访问权限，跳过慢速补发",
                        );
                        let mut t = lock_or_recover(&task_lock);
                        mgr.recount_task_from_items(&mut t);
                        mgr.save_task_snapshot(&mut t);
                        continue;
                    };
                    if sent_in_round {
                        let wait_secs = pick_interval(cfg_arc.interval, cfg_arc.interval_max);
                        if wait_secs > 0
                            && !sleep_with_countdown(wait_secs, &cancel, |rem_s| {
                                let mut t = lock_or_recover(&task_lock);
                                t.countdown = if rem_s > 0 {
                                    format!("{rem_s} 秒")
                                } else {
                                    String::new()
                                };
                                mgr.emit_task_countdown(&t);
                            })
                            .await
                        {
                            finalize_deferred_as_stopped(&deferred_slowmode, d_idx);
                            return;
                        }
                    }

                    let text_override = pick_broadcast_text_override(
                        &text_pool,
                        round,
                        pos,
                        cfg_arc.shuffle_targets,
                    );
                    let (allow_auto_leave, protected_reasons) = resolve_broadcast_auto_leave_guard(
                        cfg_arc.auto_leave,
                        &protected_bindings,
                        &aid,
                        target.group_id,
                    );
                    let (retry_outcome, client_for_delete) = {
                        let mut sess = session_arc.lock().await;
                        let client_clone = sess.lease.client().clone();
                        let fwd_clone = sess.forward.clone();
                        let res = send_broadcast_item(
                            &client_clone,
                            &aid,
                            &info,
                            peer_ref,
                            target.topic_id,
                            &cfg_arc.content,
                            text_override,
                            &preloaded_images,
                            seq as usize,
                            &mut sess.photo_cache,
                            fwd_clone.as_ref(),
                            allow_auto_leave,
                            max_inline_slowmode,
                            &mgr.limiter,
                            &cancel,
                            |wstate, rem_s| {
                                if rem_s > 0 {
                                    let mut t = lock_or_recover(&task_lock);
                                    t.countdown = format!("{wstate} {rem_s} 秒");
                                    mgr.emit_task_countdown(&t);
                                }
                            },
                        )
                        .await;
                        (res, client_clone)
                    };

                    match retry_outcome {
                        SendOutcome::Sent { mut note, msg_ids } => {
                            let primary_msg_id = msg_ids.first().copied();
                            sent_in_round = true;
                            if let Some(g) = retry_claim_guard.take() {
                                g.commit();
                            } else {
                                lock_or_recover(&round_sent_groups)
                                    .insert((target.group_id, target.topic_id));
                            }
                            let today_ymd = Local::now().format("%Y-%m-%d").to_string();
                            let db_sent = mgr
                                .storage
                                .increment_daily_quota(
                                    &aid,
                                    &today_ymd,
                                    DailyQuotaKind::Broadcast,
                                    1,
                                )
                                .unwrap_or_else(|_| {
                                    if quota_day == today_ymd {
                                        sent_today_for_acc + 1
                                    } else {
                                        1
                                    }
                                });
                            quota_day = today_ymd;
                            sent_today_for_acc = db_sent;
                            if cfg_arc.delete_previous && !msg_ids.is_empty() {
                                let prev_mids = lock_or_recover(&last_sent_msg_ids).insert(
                                    (aid.clone(), target.group_id, target.topic_id),
                                    msg_ids.clone(),
                                );
                                if let Some(old_mids) = prev_mids {
                                    let del_ids = collect_previous_msg_ids_to_delete(
                                        &old_mids,
                                        &msg_ids,
                                    );
                                    if !del_ids.is_empty() && !cancel.is_cancelled() {
                                        let del_ok = tokio::select! {
                                            biased;
                                            _ = cancel.cancelled() => false,
                                            r = tokio::time::timeout(
                                                Duration::from_secs(10),
                                                client_for_delete.delete_messages(peer_ref, &del_ids),
                                            ) => matches!(r, Ok(Ok(_))),
                                        };
                                        if del_ok {
                                            if del_ids.len() == 1 {
                                                note.push_str(&format!(
                                                    "（已覆盖撤回旧消息 #{}）",
                                                    del_ids[0]
                                                ));
                                            } else {
                                                note.push_str(&format!(
                                                    "（已覆盖撤回旧相册 {} 条消息）",
                                                    del_ids.len()
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            if cfg_arc.pin_after_send {
                                if let Some(new_mid) = primary_msg_id {
                                    let pin_note = try_pin_sent_message(
                                        &client_for_delete,
                                        peer_ref,
                                        new_mid,
                                        cfg_arc.pin_silent,
                                        &cancel,
                                    )
                                    .await;
                                    note.push_str(pin_note);
                                }
                            }
                            if cfg_arc.auto_delete_after_secs > 0 && !msg_ids.is_empty() {
                                let secs = cfg_arc.auto_delete_after_secs.min(86_400);
                                note.push_str(&format!("（将于 {} 秒后自动撤回）", secs));
                                for &new_mid in &msg_ids {
                                    schedule_durable_auto_delete(
                                        &mgr,
                                        &aid,
                                        target.group_id,
                                        info.access_hash.or(target.access_hash),
                                        new_mid,
                                        &target.group_title,
                                        secs,
                                    );
                                }
                            }
                            mgr.record_item(
                                &task_id,
                                key,
                                seq,
                                &target.account_label,
                                target_display,
                                "成功",
                                &format!("慢速冷却后补发成功 · {note}"),
                            );
                            let _ = mgr
                                .storage
                                .clear_engage_write_blocks(&[(aid.clone(), target.group_id)]);
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "成功",
                                &note,
                            );
                        }
                        SendOutcome::SlowModeDeferred { wait_secs } => {
                            let skip_note = format!(
                                "群组慢速冷却中（仍需等待 {wait_secs} 秒），本轮已跳过不阻塞其他群"
                            );
                            mgr.record_item(
                                &task_id,
                                key,
                                seq,
                                &target.account_label,
                                target_display,
                                "跳过",
                                &skip_note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "跳过",
                                &skip_note,
                            );
                        }
                        SendOutcome::Stopped => {
                            finalize_deferred_as_stopped(&deferred_slowmode, d_idx);
                            return;
                        }
                        SendOutcome::DefinitiveFailure {
                            mut note,
                            auto_left,
                            write_blocked,
                        } => {
                            if !auto_left {
                                if let Some(reasons) = protected_reasons {
                                    note.push_str(&format!(
                                        "（业务护栏保护：已绑定{}，已跳过自动退群）",
                                        reasons.join("、")
                                    ));
                                }
                            }
                            exclude_broadcast_target_after_failure(
                                &mut lock_or_recover(&excluded_targets),
                                &cfg_arc.targets,
                                &aid,
                                target.group_id,
                                target.topic_id,
                                auto_left,
                            );
                            if auto_left {
                                let _ = mgr
                                    .storage
                                    .clear_engage_write_blocks(&[(aid.clone(), target.group_id)]);
                                let mut sess = session_arc.lock().await;
                                sess.dialogs.remove(&target.group_id);
                                drop(sess);
                                if let Ok(Some((_fetched_at, complete, cache_note, mut groups))) =
                                    mgr.storage.get_joined_groups_cache(&aid)
                                {
                                    let before = groups.len();
                                    groups.retain(|g| g.id != target.group_id);
                                    if groups.len() != before {
                                        let _ = mgr.storage.save_joined_groups(
                                            &aid,
                                            complete,
                                            &cache_note,
                                            &groups,
                                        );
                                    }
                                }
                            } else if write_blocked {
                                let _ = mgr.storage.record_engage_write_block(
                                    &aid,
                                    target.group_id,
                                    &note,
                                );
                            }
                            mgr.record_item(
                                &task_id,
                                key,
                                seq,
                                &target.account_label,
                                target_display,
                                "失败",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "失败",
                                &note,
                            );
                        }
                        SendOutcome::UncertainStop(note) => {
                            if let Some(g) = retry_claim_guard.take() {
                                g.commit();
                            }
                            mgr.record_item(
                                &task_id,
                                key,
                                seq,
                                &target.account_label,
                                target_display,
                                "结果未知",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "结果未知",
                                &note,
                            );
                            for (_, _, rtgt, rseq, rkey, rdisp) in
                                deferred_slowmode.iter().skip(d_idx + 1)
                            {
                                mgr.record_item(
                                    &task_id,
                                    rkey,
                                    *rseq,
                                    &rtgt.account_label,
                                    rdisp,
                                    "失败",
                                    &format!("账号隔离停止：{note}"),
                                );
                            }
                            sessions.lock().await.remove(&aid);
                            fail_account(&note, "account_error", pending_items.len());
                            return;
                        }
                        SendOutcome::FatalStop(note) => {
                            mgr.record_account_runtime_issue_from_note(&aid, &note);
                            if matches!(
                                crate::tasks::classify_runtime_issue_from_note(&note),
                                Some(
                                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                                        | crate::tasks::AccountRuntimeIssue::Frozen
                                )
                            ) {
                                mgr.invalidate_account_session(&aid).await;
                            }
                            mgr.record_item(
                                &task_id,
                                key,
                                seq,
                                &target.account_label,
                                target_display,
                                "失败",
                                &note,
                            );
                            mgr.append_log(
                                &phone_str,
                                &format!("群发 · {}", target.group_title),
                                "失败",
                                &note,
                            );
                            for (_, _, rtgt, rseq, rkey, rdisp) in
                                deferred_slowmode.iter().skip(d_idx + 1)
                            {
                                mgr.record_item(
                                    &task_id,
                                    rkey,
                                    *rseq,
                                    &rtgt.account_label,
                                    rdisp,
                                    "失败",
                                    &format!("账号隔离停止：{note}"),
                                );
                            }
                            let ev = if note.contains("反垃圾") || note.contains("限流") {
                                "rate_limit"
                            } else {
                                "account_error"
                            };
                            sessions.lock().await.remove(&aid);
                            fail_account(&note, ev, pending_items.len());
                            return;
                        }
                    }

                    let mut t = lock_or_recover(&task_lock);
                    mgr.recount_task_from_items(&mut t);
                    mgr.save_task_snapshot(&mut t);
                }
            }));
        }

        for h in handles {
            let _ = h.await;
        }

        if cancel.is_cancelled() {
            let mut t = lock_or_recover(&task_lock).clone();
            mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
            *task = t;
            return;
        }

        // 7×24 热备池自动接管：多轮/循环群发中若本轮有账号熔断隔离，自动拉起健康热备号接管其后续轮次目标
        let has_future_rounds = cfg.rounds == 0 || round < cfg.rounds;
        if has_future_rounds && !cfg.standby_tag.trim().is_empty() {
            let dead_snapshot: Vec<(String, String)> = lock_or_recover(&dead_accounts)
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let mut rebound_any = false;
            for (dead_aid, dead_reason) in dead_snapshot {
                let Some(slot_pos) = account_groups.iter().position(|(aid, _)| aid == &dead_aid)
                else {
                    continue;
                };
                let Some(standby_acc) =
                    super::pick_standby_account(&mgr.storage, &cfg.standby_tag, &used_account_ids)
                else {
                    break;
                };
                let dead_label = acc_map_mut
                    .get(&dead_aid)
                    .map(|a| a.display_label())
                    .unwrap_or_else(|| dead_aid.clone());
                let standby_id = standby_acc.id.clone();
                let standby_label = standby_acc.display_label();
                let standby_phone = standby_acc.phone.clone();
                used_account_ids.insert(standby_id.clone());
                acc_map_mut.insert(standby_id.clone(), standby_acc);

                let (slot_aid, slot_targets) = &mut account_groups[slot_pos];
                *slot_aid = standby_id.clone();
                let target_cnt = slot_targets.len();
                for (t_idx, tgt) in slot_targets.iter_mut() {
                    tgt.account_id = standby_id.clone();
                    tgt.account_label = standby_label.clone();
                    tgt.access_hash = None;
                    if let Some(cfg_tgt) = cfg.targets.get_mut(*t_idx) {
                        cfg_tgt.account_id = standby_id.clone();
                        cfg_tgt.account_label = standby_label.clone();
                        cfg_tgt.access_hash = None;
                    }
                }
                lock_or_recover(&dead_accounts).remove(&dead_aid);
                sessions.lock().await.remove(&dead_aid);
                rebound_any = true;

                let note = format!(
                    "原号 {dead_label} 熔断（{dead_reason}），热备池「#{}」已自动拉起 {standby_label} 接管其 {target_cnt} 个群组的后续轮次",
                    cfg.standby_tag.trim()
                );
                let tid = lock_or_recover(&task_lock).id.clone();
                let failover_seq = (round as usize)
                    .saturating_mul(per_round)
                    .saturating_add(slot_pos + 1) as i64;
                mgr.record_item(
                    &tid,
                    &format!("bc:failover:r{round}:{standby_id}"),
                    failover_seq,
                    &standby_label,
                    "热备自动接管",
                    "成功",
                    &note,
                );
                mgr.append_log(&standby_phone, "群发热备切换", "成功", &note);
                mgr.notify_alert(
                    "account_error",
                    format!("群发热备账号已接管 ({standby_label})"),
                    note,
                );
            }
            if rebound_any {
                acc_map = Arc::new(acc_map_mut.clone());
                cfg_arc = Arc::new(cfg.clone());
            }
        }

        // Check if ALL accounts failed/isolated or ALL targets permanently excluded
        let dead_cnt = lock_or_recover(&dead_accounts).len();
        if dead_cnt >= total_accounts {
            let reason = lock_or_recover(&dead_accounts)
                .values()
                .next()
                .cloned()
                .unwrap_or_else(|| "全部账号异常已停止".into());
            let final_st = classify_broadcast_stop_status(&reason);
            let mut t = lock_or_recover(&task_lock).clone();
            mgr.finish_worker(&mut t, final_st, &reason);
            *task = t;
            return;
        }

        let all_targets_excluded = {
            let dead = lock_or_recover(&dead_accounts);
            let excluded = lock_or_recover(&excluded_targets);
            are_all_live_targets_excluded(&cfg.targets, &dead, &excluded)
        };
        if all_targets_excluded {
            let mut t = lock_or_recover(&task_lock).clone();
            mgr.finish_worker(&mut t, "完成（有失败）", "所有存活账号目标均已发送失败并移除，任务结束");
            *task = t;
            return;
        }

        // 若全部存活账号均已达今日群发上限（仅计未熔断存活号，防止死号双重计数）：
        // - 无限循环群发（rounds == 0）：跨日休眠至次日 00:00 自动重置配额继续；
        // - 有限轮次群发：优雅停止并保留「配额暂停」断点（次日点击「继续」自动续跑）
        let capped_cnt = {
            let capped_guard = lock_or_recover(&round_capped_accounts);
            let dead_guard = lock_or_recover(&dead_accounts);
            count_live_capped_accounts(&capped_guard, &dead_guard)
        };
        if cfg.rounds > 0 && capped_cnt > 0 {
            any_quota_paused = true;
        }
        let live_cnt = total_accounts.saturating_sub(dead_cnt);
        if capped_cnt >= live_cnt && live_cnt > 0 {
            let cap_hint = super::format_daily_cap_hint(
                cfg.daily_limit_per_account,
                settings.global_daily_broadcast_limit,
            );
            if cfg.rounds == 0 {
                let cap_day = Local::now().format("%Y-%m-%d").to_string();
                {
                    let mut t = lock_or_recover(&task_lock);
                    t.summary = format!(
                        "今日群发配额已满（{cap_hint}）· 休眠等待次日 00:00 自动恢复 · 已成功 {}",
                        t.succeeded
                    );
                    mgr.save_task_snapshot(&mut t);
                }
                loop {
                    if cancel.is_cancelled() {
                        let mut t = lock_or_recover(&task_lock).clone();
                        mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
                        *task = t;
                        return;
                    }
                    let now_local = Local::now();
                    if now_local.format("%Y-%m-%d").to_string() != cap_day {
                        break;
                    }
                    let rem_secs = seconds_until_next_midnight(now_local.time()) + 2;
                    let hrs = rem_secs / 3600;
                    let mins = (rem_secs % 3600 + 59) / 60;
                    {
                        let mut t = lock_or_recover(&task_lock);
                        t.countdown = format!(
                            "今日群发上限已满 · 距次日 00:00 恢复约 {hrs} 小时 {mins} 分"
                        );
                        mgr.emit_task_countdown(&t);
                    }
                    let step = Duration::from_secs(rem_secs.min(15));
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let mut t = lock_or_recover(&task_lock).clone();
                            mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
                            *task = t;
                            return;
                        }
                        _ = tokio::time::sleep(step) => {}
                    }
                }
                round += 1;
                continue;
            } else {
                let mut t = lock_or_recover(&task_lock).clone();
                mgr.recount_task_from_items(&mut t);
                mgr.finish_worker(
                    &mut t,
                    "已达每日上限",
                    &format!(
                        "所有活跃账号已达今日群发上限（{cap_hint}），任务已暂停；次日点击「继续」自动续跑剩余目标"
                    ),
                );
                *task = t;
                return;
            }
        }

        let has_next_round = cfg.rounds == 0 || round < cfg.rounds;
        if !has_next_round {
            break;
        }

        if cfg.round_interval > 0 {
            if !sleep_with_countdown(cfg.round_interval, cancel, |rem| {
                let mut t = lock_or_recover(&task_lock);
                t.countdown = if rem > 0 {
                    format!("下一轮 {rem} 秒")
                } else {
                    String::new()
                };
                mgr.emit_task_countdown(&t);
            })
            .await
            {
                let mut t = lock_or_recover(&task_lock).clone();
                mgr.finish_worker(&mut t, "已停止", "群发任务已手动停止");
                *task = t;
                return;
            }
        }
        round += 1;
    }

    let mut t = lock_or_recover(&task_lock).clone();
    mgr.recount_task_from_items(&mut t);
    let dead_cnt = lock_or_recover(&dead_accounts).len();
    let status = if any_quota_paused {
        "已达每日上限"
    } else if t.failed > 0 || dead_cnt > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    let summary = if any_quota_paused {
        format!(
            "部分账号已达今日群发上限，剩余目标已暂停等待次日点击「继续」续跑：成功 {}，失败 {}",
            t.succeeded, t.failed
        )
    } else if dead_cnt > 0 {
        format!(
            "发送完成（隔离异常账号 {dead_cnt} 个）：成功 {}，失败 {}",
            t.succeeded, t.failed
        )
    } else if t.failed > 0 {
        format!(
            "发送完成（部分失败）：成功 {}，失败 {}",
            t.succeeded, t.failed
        )
    } else {
        format!("全部发送完成：成功 {} 条", t.succeeded)
    };
    mgr.finish_worker(&mut t, status, &summary);
    *task = t;
}
