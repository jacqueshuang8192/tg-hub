//! 后台异步任务执行器模块（按业务域拆分）。
//!
//! 本目录将原本单文件 2300+ 行的执行器按职责拆分为 5 个独立子模块：
//! - [`account_tasks`]：登录有效性检测、SpamBot 双向受限检测、用户名占用查重
//! - [`profile_tasks`]：批量修改姓名、简介、头像及用户名（支持多素材池随机/轮询分配）
//! - [`group_tasks`]：批量加群（含私有邀请与共享文件夹）、批量退群、全对话静音归档
//! - [`broadcast_tasks`]：多轮群发、多号并发隔离、静默活跃窗口、图片 `copy_media` 复用与失败自动退群
//! - [`direct_tasks`]：批量单发、多群发言者持续监控、关键词/正则触发私信与多发送号轮询池

mod account_tasks;
mod auto_reply_tasks;
mod broadcast_tasks;
mod direct_tasks;
mod group_tasks;
mod profile_tasks;
mod warmup_tasks;

pub use auto_reply_tasks::AutoReplyTaskConfig;
pub use warmup_tasks::WarmupTaskConfig;
pub(crate) use warmup_tasks::resolve_warmup_account_ids;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::models::{
    AccountRecord, BroadcastContent, BroadcastTarget, GroupTarget, ProfilePlan, TaskKind,
    TaskRecord, UsernameRule, WatchOptions,
};
use crate::tasks::TaskManager;

// ---------- 任务配置结构体（序列化保存于 TaskRecord.config） ----------

/// 仅包含账号 ID 列表、单号间隔与并发数的通用任务配置（登录检测 / 双向检测）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountIdsTaskConfig {
    pub account_ids: Vec<String>,
    #[serde(default = "default_interval_3")]
    pub interval: u64,
    /// 多账号体检并发数（1..=5，默认 1 串行；独立代理场景建议 2–3）
    #[serde(default = "default_concurrency_1")]
    pub concurrency: usize,
}

/// 批量用户名查重任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsernameCheckTaskConfig {
    pub account_ids: Vec<String>,
    pub candidates: HashMap<String, String>,
    pub rule: Option<UsernameRule>,
    #[serde(default = "default_interval_2")]
    pub interval: u64,
}

/// 批量资料修改任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileEditTaskConfig {
    pub account_ids: Vec<String>,
    pub plan: ProfilePlan,
    #[serde(default = "default_interval_3")]
    pub interval: u64,
}

/// 批量加群任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinGroupsTaskConfig {
    pub account_ids: Vec<String>,
    pub targets: Vec<GroupTarget>,
    #[serde(default = "default_interval_10")]
    pub group_interval: u64,
    #[serde(default)]
    pub group_interval_max: Option<u64>,
    #[serde(default = "default_interval_3")]
    pub account_interval: u64,
    /// 多账号加群并发数（1..=5，默认 1 串行执行）
    #[serde(default = "default_concurrency_1")]
    pub concurrency: usize,
    /// 单号每日加群上限（0 表示不限制，写入持久化 `account_daily_quotas`）
    #[serde(default)]
    pub daily_limit_per_account: usize,
    /// 每号独立随机打乱加群目标顺序，降低多号排队同序入群的风控特征
    #[serde(default)]
    pub shuffle_targets: bool,
    /// 加群成功后自动对该群组/频道执行静音与归档，防止新群消息刷屏干扰收件箱
    #[serde(default)]
    pub auto_mute_archive: bool,
}

/// 批量退群任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaveGroupsTaskConfig {
    pub targets: Vec<BroadcastTarget>,
    #[serde(default = "default_interval_5")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
}

/// 一键静音并归档对话任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MuteArchiveTaskConfig {
    pub account_id: String,
    #[serde(default)]
    pub exclusions: Vec<String>,
}

/// 批量群发任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BroadcastTaskConfig {
    pub targets: Vec<BroadcastTarget>,
    pub content: BroadcastContent,
    #[serde(default = "default_interval_10")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
    /// 发送轮数：`0` 表示无限循环直到手动停止
    #[serde(default = "default_rounds_1")]
    pub rounds: u32,
    #[serde(default = "default_round_interval")]
    pub round_interval: u64,
    #[serde(default)]
    pub auto_leave: bool,
    /// 多账号并发数（1..=5），各账号独立连接且共享全局单号限流协调器
    #[serde(default = "default_concurrency_1")]
    pub concurrency: usize,
    /// 可选活跃发送窗口开始时间（本地 `HH:MM`，例如 `"09:00"`）
    #[serde(default)]
    pub active_start: Option<String>,
    /// 可选活跃发送窗口结束时间（本地 `HH:MM`，例如 `"22:30"`）
    #[serde(default)]
    pub active_end: Option<String>,
    /// 单群 `SLOWMODE_WAIT` 超过该秒数时自动延后/跳过，避免单个慢速群阻塞该账号其余目标（默认 60 秒；`0` 表示始终原地等待）
    #[serde(default = "default_slowmode_skip_secs")]
    pub slowmode_skip_secs: u64,
    /// 每轮随机打乱目标群顺序，降低机械固定轨迹风控
    #[serde(default)]
    pub shuffle_targets: bool,
    /// 多文案轮播候选池（与 `content.text` 合并轮询/随机发送，均支持 Spintax 与 `{{group_title}}`）
    #[serde(default)]
    pub alt_texts: Vec<String>,
    /// 覆盖式群发（发新删旧）：多轮发送成功后自动撤回本任务上一轮发出的消息，保持群内清爽减少举报
    #[serde(default)]
    pub delete_previous: bool,
    /// 单号每日群发上限（0 表示不限制，依托持久化 `account_daily_quotas` 跨任务统计）
    #[serde(default)]
    pub daily_limit_per_account: usize,
}

/// 批量单发 / 发言者监控私发 / 关键词触发私发任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectTaskConfig {
    pub reader_account_id: String,
    pub sender_account_id: String,
    /// 可选多发送号轮询池（支持单号受限/达上限时自动故障切换）
    #[serde(default)]
    pub sender_account_ids: Vec<String>,
    /// 单发送号每日私信上限（`0` 表示不限制）
    #[serde(default)]
    pub daily_limit_per_account: usize,
    pub group_id: i64,
    pub group_title: String,
    /// 监控/关键词模式下的附加监控群组列表 `(group_id, group_title)`
    #[serde(default)]
    pub extra_groups: Vec<(i64, String)>,
    /// 指定名单私发模式（`TaskKind::DirectList`）的目标列表（支持 `@username`、`t.me/username` 或数字 `user_id`）
    #[serde(default)]
    pub custom_targets: Vec<String>,
    pub content: BroadcastContent,
    #[serde(default = "default_interval_15")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
    pub watch_options: Option<WatchOptions>,
    /// 是否接入全局防重账本与黑名单（默认 `true`，覆盖批量单发/监控/关键词/名单全模式）
    #[serde(default = "default_true_worker_cfg")]
    pub use_dedup_ledger: bool,
    /// 可选私信活跃发送时段开始时间（本地 `HH:MM`，例如 `"09:00"`）
    #[serde(default)]
    pub active_start: Option<String>,
    /// 可选私信活跃发送时段结束时间（本地 `HH:MM`，例如 `"22:30"`）
    #[serde(default)]
    pub active_end: Option<String>,
}

fn default_slowmode_skip_secs() -> u64 {
    60
}
fn default_true_worker_cfg() -> bool {
    true
}

fn default_concurrency_1() -> usize {
    1
}
fn default_interval_2() -> u64 {
    2
}
fn default_interval_3() -> u64 {
    3
}
fn default_interval_5() -> u64 {
    5
}
fn default_interval_10() -> u64 {
    10
}
fn default_interval_15() -> u64 {
    15
}
fn default_rounds_1() -> u32 {
    1
}
fn default_round_interval() -> u64 {
    60
}

// ---------- 任务统一分发入口 ----------

/// 根据 [`TaskRecord::kind`] 将任务路由至对应的领域执行器。
pub async fn run_task(
    mgr: Arc<TaskManager>,
    mut task: TaskRecord,
    skip_keys: HashSet<String>,
    cancel: CancellationToken,
) {
    match task.kind {
        TaskKind::LoginCheck => {
            account_tasks::run_login_check(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::RestrictionCheck => {
            account_tasks::run_restriction_check(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::UsernameCheck => {
            account_tasks::run_username_check(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::ProfileEdit => {
            profile_tasks::run_profile_edit(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::JoinGroups => {
            group_tasks::run_join_groups(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::LeaveGroups => {
            group_tasks::run_leave_groups(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::MuteArchive => group_tasks::run_mute_archive(&mgr, &mut task, &cancel).await,
        TaskKind::Broadcast => {
            broadcast_tasks::run_broadcast(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::DirectBatch
        | TaskKind::DirectWatch
        | TaskKind::DirectKeyword
        | TaskKind::DirectList => {
            direct_tasks::run_direct(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::AutoReply => auto_reply_tasks::run_auto_reply(&mgr, &mut task, &cancel).await,
        TaskKind::Warmup => warmup_tasks::run_warmup(&mgr, &mut task, &skip_keys, &cancel).await,
    }
}

/// 加载全部账号并按 `account_id` 构建哈希索引，供各任务执行器快速查找。
pub(super) fn load_account_map(mgr: &TaskManager) -> HashMap<String, AccountRecord> {
    mgr.storage
        .list_accounts()
        .unwrap_or_default()
        .into_iter()
        .map(|a| (a.id.clone(), a))
        .collect()
}
