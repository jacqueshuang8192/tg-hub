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
mod growth_ops_tasks;
mod phone_resolve_tasks;
mod profile_tasks;
mod relay_tasks;
pub mod role_tasks;
mod warmup_tasks;

#[cfg(test)]
pub(crate) use account_tasks::{
    apply_restriction_check_outcome, persist_restriction_check_outcome, proxy_check_final_status,
    restriction_check_final_status, run_security_harden, security_harden_item_outcome,
    seed_username_check_state, should_preserve_dead_status_on_login_check,
};
#[cfg(test)]
pub(crate) use direct_tasks::{
    apply_direct_failure_crm_feedback, extract_skipped_direct_list_usernames,
    select_followup_step_text,
};
#[cfg(test)]
pub(crate) use growth_ops_tasks::{
    apply_invite_skip_crm_feedback, is_invite_group_write_block_rpc,
    is_invite_privacy_dm_fallback_rpc, record_invite_crm_outcome,
    render_invite_fallback_dm_text,
};
#[cfg(test)]
pub(crate) use group_tasks::{
    cleanup_left_groups_local_state, extract_mute_archive_skip_gids,
    resolve_mute_archive_target_ids, run_join_groups, run_leave_groups, run_sync_groups,
    sync_groups_item_outcome,
};
#[cfg(test)]
pub(crate) use profile_tasks::{
    build_per_account_profile_plan, profile_edit_summary_state, run_profile_edit,
};

pub(crate) use relay_tasks::find_relay_write_blocked_targets;
#[cfg(test)]
pub(crate) use relay_tasks::rewrite_bot_relay_target_for_migration;
pub use auto_reply_tasks::{
    AutoReplyTaskConfig, load_auto_reply_rule_stats, match_group_auto_reply_rule,
    reset_auto_reply_rule_stats,
};
pub(crate) use auto_reply_tasks::{is_permanent_group_loss_note, is_topic_only_loss_note};
#[cfg(test)]
pub(crate) use auto_reply_tasks::{
    AUTO_REPLY_MAX_INLINE_WAIT_SECS, advance_dm_watermark, apply_rule_crm_and_assign_actions,
    apply_rule_crm_and_assign_actions_with_admin, commit_dm_poll_watermarks,
    compute_poll_flood_backoff_secs, effective_auto_reply_read_max_id,
    group_auto_reply_cooldown_rule_key,
    is_fatal_auto_reply_error, is_pre_startup_dm_message,
    message_matches_forum_topic, prune_cooldown_cache,
    read_auto_reply_media_limited, record_auto_reply_rule_hit, render_auto_reply_static_text,
    resolve_auto_reply_assignee_with_admin, run_auto_reply, should_commit_group_auto_reply_poll,
    should_send_ar_off_hours_reply, should_skip_auto_reply_user, should_stop_dm_backfill,
};
#[cfg(test)]
pub(crate) use broadcast_tasks::{
    RoundGroupClaimGuard, are_all_live_targets_excluded, classify_broadcast_stop_status,
    collect_previous_msg_ids_to_delete, count_live_capped_accounts,
    exclude_broadcast_target_after_failure, is_broadcast_round_fully_skipped,
    is_target_assigned_in_round, is_target_assigned_in_round_with_capped,
    is_target_assigned_in_round_with_exclusions, quota_pause_item_state,
    resolve_broadcast_auto_leave_guard, run_broadcast,
};
pub(crate) use direct_tasks::{parse_direct_list_target, parse_direct_list_uid_token};
#[cfg(test)]
pub(crate) use direct_tasks::{
    BoundedSeenSet, DirectSendGate, direct_task_final_status, evaluate_direct_send_gate,
    evaluate_direct_send_gate_with_options, is_own_direct_pool_uid, precheck_direct_send_gate,
    precheck_direct_send_gate_with_options, run_direct, should_release_dedup_on_direct_outcome,
    should_retry_direct_recipient_on_sender_failover,
};
pub use growth_ops_tasks::{
    CleanDialogsTaskConfig, InviteGroupTaskConfig, PostEngageTaskConfig, SpamAppealTaskConfig,
};
pub use phone_resolve_tasks::{
    InviteTargetKind, PhoneResolveTaskConfig, normalize_e164_phone_with_default_cc,
    normalize_phone_resolve_lookup_mode, parse_batch_phone_targets, parse_invite_target_entry,
    serialize_invite_target_entry,
};
#[cfg(test)]
pub(crate) use phone_resolve_tasks::{
    classify_resolve_phone_rpc_not_found,
};
pub(crate) use growth_ops_tasks::{dedup_account_ids_ordered, extract_clean_username, parse_invite_group_id};
#[cfg(test)]
pub(crate) use growth_ops_tasks::{
    classify_invite_target_skip_rpc, classify_post_engage_result,
    classify_post_engage_result_with_cancel, classify_spam_appeal_outcome,
    is_invite_sender_retire_error, is_protected_clean_dialog_user,
    is_spam_appeal_terminal_reply, lookup_dialog_peer_by_id, post_engage_item_key,
    resolve_discussion_target, resolve_engage_post_links, run_clean_dialogs, run_invite_group,
    run_post_engage, run_spam_appeal,
};
pub use relay_tasks::{
    ChannelRelayTaskConfig, TextReplacementRule, apply_relay_body_pipeline, combine_relay_affixes,
    find_bot_relay_self_loop, find_bot_relay_self_loop_with_storage, fit_relay_text_with_affixes,
    normalize_bot_relay_targets,
    render_relay_footer, should_skip_relay_content_ext, validate_relay_replacements,
};
#[cfg(test)]
pub(crate) use relay_tasks::{
    append_rendered_relay_footer, apply_relay_text_pipeline, compute_backfill_watermark,
    compute_relay_dedup_fingerprint, compute_relay_poll_sleep_secs,
    compute_topic_backfill_watermark, fit_relay_text_to_telegram_limit, format_relay_item_key,
    group_relay_units, has_deliverable_relay_target, has_live_cross_account_relay_target,
    is_bot_token_unauthorized, load_watermarks,
    parse_relay_watermark_key, rebind_and_prune_relay_reader_targets, relay_watermark_key,
    render_relay_bot_buttons,
    resolve_standby_peer, run_channel_relay, sanitize_relay_document_filename, save_watermarks,
    should_commit_relay_poll, should_preload_relay_media_for_bot, should_skip_empty_relay_unit,
    should_skip_relay_content,
};
pub use warmup_tasks::{WarmupTaskConfig, prune_warmup_runs_for_accounts};
#[cfg(test)]
pub(crate) use warmup_tasks::{
    canonical_p2p_pair_key, extract_completed_p2p_state, is_account_healthy_for_warmup_graduation,
    p2p_succeeded_participant_indices, record_warmup_success_and_maybe_graduate,
    should_graduate_in_warmup_phase1, run_warmup, sanitize_non_empty_pool,
    should_count_warmup_account_success,
};
pub(crate) use warmup_tasks::{
    clean_channel_username, is_telegram_reserved_path_segment, resolve_warmup_account_ids,
};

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

/// 代理资产池定时巡检与坏代理自动故障切换任务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyCheckTaskConfig {
    /// 检测到失效代理后是否自动将受影响账号切换至池内负载最轻的健康节点（默认 true）
    #[serde(default = "default_true_worker_cfg")]
    pub auto_replace: bool,
    /// 发现失效节点或发生故障切换时是否触发外部告警通知（默认 true）
    #[serde(default = "default_true_worker_cfg")]
    pub notify: bool,
}

/// 批量账号安全加固任务配置（隐私保护 / 踢出旧设备 / 2FA 云密码；密码仅存短期内存令牌不落库）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityHardenTaskConfig {
    pub account_ids: Vec<String>,
    /// 隐藏手机号（设为无人可见）
    #[serde(default)]
    pub hide_phone: bool,
    /// 禁止陌生人拉进群组/频道（设为仅联系人）
    #[serde(default)]
    pub restrict_group_invite: bool,
    /// 隐藏最后上线时间（设为无人可见）
    #[serde(default)]
    pub hide_last_seen: bool,
    /// 隐藏转发消息的原账号链接（设为无人可见，防恶意点击溯源举报）
    #[serde(default)]
    pub hide_forwards: bool,
    /// 自动归档并静音陌生人新私聊（`GlobalPrivacySettings.archive_and_mute_new_noncontact_peers`）
    #[serde(default)]
    pub archive_stranger_dms: bool,
    /// 隐藏私聊已读时间戳（`GlobalPrivacySettings.hide_read_marks`）
    #[serde(default)]
    pub hide_read_marks: bool,
    /// 新对话默认消息定时自毁天数（`None` 不修改；`Some(0)` 关闭；`Some(1..=365)` 启用）
    #[serde(default)]
    pub default_ttl_days: Option<i32>,
    /// 账号长期不登录防自动注销周期天数（`None` 不修改；`Some(30..=730)` 如 365/548/730 天）
    #[serde(default)]
    pub account_ttl_days: Option<i32>,
    /// 批量解除敏感频道/媒体内容过滤限制（`account.setContentSettings(sensitive_enabled=true)`）
    #[serde(default)]
    pub enable_sensitive_content: bool,
    /// 批量屏蔽「通讯录好友加入 Telegram」新建对话通知（`account.setContactSignUpNotification(silent=true)`）
    #[serde(default)]
    pub disable_contact_signup_notify: bool,
    /// 一键踢出除当前会话外的全部其他在线设备
    #[serde(default)]
    pub kick_other_devices: bool,
    /// 是否批量设置/更新两步验证（2FA）云密码
    #[serde(default)]
    pub set_twofa: bool,
    /// 仅存内存的 2FA 密码凭据令牌（绝不将明文密码写入数据库或日志）
    #[serde(default)]
    pub twofa_secret_id: Option<String>,
    /// 2FA 密码提示语
    #[serde(default)]
    pub twofa_hint: String,
    /// 账号间防风控间隔（秒，默认 3）
    #[serde(default = "default_interval_3")]
    pub interval: u64,
    /// 并发数（1..=3，默认 1）
    #[serde(default = "default_concurrency_1")]
    pub concurrency: usize,
}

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
    #[serde(default)]
    pub account_ids: Vec<String>,
    /// 定时加群动态分组标签（非空时调度器按标签动态拉取当前健康账号）
    #[serde(default)]
    pub account_tags: Vec<String>,
    #[serde(default)]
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
    #[serde(default)]
    pub force_leave_bound: bool,
}

/// 一键静音并归档对话任务配置（支持单账号与多账号批量静音归档）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MuteArchiveTaskConfig {
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub exclusions: Vec<String>,
    #[serde(default = "default_concurrency_1")]
    pub concurrency: usize,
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
    /// 跨号同群防撞车：同一 `(group_id, topic_id)` 在每轮仅由 1 个覆盖健康号发送，多轮时自动轮换下一覆盖号，杜绝多号刷屏同群招举报
    #[serde(default)]
    pub dedup_group_across_accounts: bool,
    /// 发后定时自毁秒数（`0` = 不撤回；>0 时消息发出 N 秒后自动异步撤回，兼顾曝光与防举报）
    #[serde(default)]
    pub auto_delete_after_secs: u64,
    /// 单号每日群发上限（0 表示不限制，依托持久化 `account_daily_quotas` 跨任务统计）
    #[serde(default)]
    pub daily_limit_per_account: usize,
    /// 可选 7×24 异常掉号热备替补标签池：多轮群发某账号熔断隔离时，下轮自动从该标签拉起健康号接管其目标
    #[serde(default)]
    pub standby_tag: String,
    /// 发送成功后自动置顶该条消息（适用于自有群/频道公告；无置顶权限的群组自动降级跳过不报错）
    #[serde(default)]
    pub pin_after_send: bool,
    /// 自动置顶时是否静默置顶（默认 true，避免给全群成员二次弹窗打扰）
    #[serde(default = "default_pin_silent_true")]
    pub pin_silent: bool,
}

fn default_pin_silent_true() -> bool {
    true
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
    /// 多文案轮播候选池（与 `content.text` 合并轮换，支持 Spintax 与模板变量）
    #[serde(default)]
    pub alt_texts: Vec<String>,
    /// 命中/采集到的目标用户自动写入本地线索池（保留既有 CRM 进度不降级）
    #[serde(default)]
    pub save_to_lead_pool: bool,
    /// 自动写入线索池时附加的分组标签（留空时关键词模式默认使用命中词）
    #[serde(default)]
    pub lead_tag: String,
    /// 仅采集入线索池 + 触发告警，不自动发送冷私信（适用于高风控场景）
    #[serde(default)]
    pub capture_only: bool,
    /// 发送私信前先发送「正在输入」状态并停顿 1–2 秒，提升拟真度
    #[serde(default)]
    pub simulate_typing: bool,
    /// 受控二次追单模式（Follow-up）：跳过一次性已发防重锁，但仍严格拦截黑名单以及 CRM 中已回复/已转化/已忽略的客户，成功发送后自动递增 `follow_up_count`
    #[serde(default)]
    pub followup_mode: bool,
    /// 在二次追单模式下同时允许唤醒 CRM 状态为 `replied`（已回复但沉默超阈值、尚未转化）的升温客户（仍严格拦截黑名单与 `converted`/`ignored`）
    #[serde(default)]
    pub followup_include_replied: bool,
    /// 多步递进追单话术（Drip 序列，按线索当前 `follow_up_count` 匹配对应阶段文案：0→第1次追单，1→第2次追单……留空阶段自动回退主文案）
    #[serde(default)]
    pub followup_step_texts: Vec<String>,
    /// 可选 7×24 热备替补标签池：当发送账号发生永久受限/掉线隔离时，自动从该标签下挑选健康未用账号顶替入池
    #[serde(default)]
    pub standby_tag: String,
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
        TaskKind::MuteArchive => {
            group_tasks::run_mute_archive(&mgr, &mut task, &skip_keys, &cancel).await
        }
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
        TaskKind::ProxyCheck => account_tasks::run_proxy_check(&mgr, &mut task, &cancel).await,
        TaskKind::SecurityHarden => {
            account_tasks::run_security_harden(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::ChannelRelay => relay_tasks::run_channel_relay(&mgr, &mut task, &cancel).await,
        TaskKind::InviteGroup => {
            growth_ops_tasks::run_invite_group(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::PostEngage => {
            growth_ops_tasks::run_post_engage(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::SpamAppeal => {
            growth_ops_tasks::run_spam_appeal(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::CleanDialogs => {
            growth_ops_tasks::run_clean_dialogs(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::SyncGroups => {
            group_tasks::run_sync_groups(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::RoleEngage => {
            role_tasks::run_role_engage(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::RoleDigest => {
            role_tasks::run_role_digest(&mgr, &mut task, &skip_keys, &cancel).await
        }
        TaskKind::PhoneResolve => {
            phone_resolve_tasks::run_phone_resolve(&mgr, &mut task, &skip_keys, &cancel).await
        }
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

/// 从指定热备标签池中挑选一个尚未在本任务使用过、登录正常且未受限的健康替补账号（用于 7×24 监听/发信/搬运故障自动接管）。
pub(crate) fn pick_standby_account(
    storage: &crate::storage::Storage,
    standby_tag: &str,
    exclude_ids: &HashSet<String>,
) -> Option<AccountRecord> {
    let want = standby_tag.trim().trim_start_matches('#').trim();
    if want.is_empty() {
        return None;
    }
    let mut candidates: Vec<AccountRecord> = storage
        .list_accounts()
        .unwrap_or_default()
        .into_iter()
        .filter(|acc| {
            !exclude_ids.contains(&acc.id)
                && acc.status == "可用"
                && !crate::models::is_restricted_account_status(&acc.restriction_status)
                && acc.tags.iter().any(|t| {
                    t.trim()
                        .trim_start_matches('#')
                        .trim()
                        .eq_ignore_ascii_case(want)
                })
        })
        .collect();
    candidates.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
    candidates.into_iter().next()
}

/// 格式化群发/私信每日配额触顶提示文案，准确反映实际生效的更严格上限（任务上限 vs 全局护栏），避免出现「每号 0 条」。
pub(crate) fn format_daily_cap_hint(task_limit: usize, global_limit: usize) -> String {
    match (task_limit, global_limit) {
        (0, 0) => "已达上限".to_string(),
        (t, 0) => format!("{t} 条/号"),
        (0, g) => format!("全局护栏 {g} 条/号"),
        (t, g) if g < t => format!("全局护栏 {g} 条/号"),
        (t, _) => format!("{t} 条/号"),
    }
}

/// 读取指定任务已有明细中的最大 `seq`（用于断点续跑时安全接续递增，避免序号碰撞或进度回退）。
pub(super) fn next_task_item_seq_base(mgr: &TaskManager, task_id: &str, fallback: usize) -> i64 {
    mgr.storage
        .list_task_items(task_id)
        .ok()
        .and_then(|v| v.iter().map(|i| i.seq).max())
        .unwrap_or(fallback as i64)
}
