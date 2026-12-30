//! 批量国际手机号转 Telegram UID 筛号执行器与全格式拉群目标解析器。
//!
//! 特性：
//! - 支持多账号轮询分摊 `contacts.importContacts` 查号配额，内置 `FloodWait` 实时倒计时退避、热备池自动接管与断点续跑；
//! - 严格区分 `matched`（已注册，含 UID / `access_hash` / `@username` / 昵称 / 大会员 / 最近活跃度）、`not_found`（未注册或隐私隐藏手机号）与 `retry_contacts`（限流可重跑）；
//! - 支持查完自动 `contacts.deleteContacts` 清理临时通讯录（保护通讯录上限），也支持保留联系人以便同一号直接拉纯 UID 入群；
//! - 支持自动或一键写入 CRM 线索池，以及结构化结果持久化供表格筛选、CSV/UID 导出与一键带入批量拉群/名单私发。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, Utc};
use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{
    is_account_frozen_error, is_auth_invalid_error, is_peer_flood_error, safe_invocation_error,
};
use crate::models::{LeadPoolEntry, PhoneResolveResultRecord, TaskRecord};
use crate::storage::now_str;
use crate::tasks::TaskManager;
use crate::telegram::limiter::{WaitOutcome, pick_interval, request_with_wait, sleep_with_countdown};

use super::growth_ops_tasks::{dedup_account_ids_ordered, extract_clean_username};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhoneResolveTaskConfig {
    /// 执行筛号的账号轮询池
    pub account_ids: Vec<String>,
    /// 已清洗去重的 E.164 国际手机号列表（如 `+8613800138000`）
    pub phones: Vec<String>,
    /// 默认国家区号（仅用于展示/编辑复现，如 `+86`）
    #[serde(default)]
    pub default_country_code: String,
    /// 单次 `contacts.importContacts` 批大小（默认 15，范围 1..=50）
    #[serde(default = "default_pr_batch_size")]
    pub batch_size: usize,
    /// 批间最小等待秒数（默认 12 秒）
    #[serde(default = "default_pr_interval")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
    /// 单账号单次任务/当日最大查号数（默认 100，0 表示不限）
    #[serde(default = "default_pr_daily_limit")]
    pub daily_limit_per_account: usize,
    /// 查询模式：`"import_contacts"`（默认，多号批量 `contacts.importContacts`）或 `"resolve_phone"`（逐条 `contacts.resolvePhone`，零通讯录写入）
    #[serde(default = "default_pr_lookup_mode")]
    pub lookup_mode: String,
    /// 查完每批后是否立即调用 `contacts.deleteContacts` + `contacts.deleteByPhones` 清理临时导入的通讯录联系人（默认 true）
    #[serde(default = "default_true_pr")]
    pub cleanup_contacts: bool,
    /// 任务结束时是否顺带调用 `contacts.resetSaved` 彻底清空云端已同步通讯录队列（默认 true，仅在 `cleanup_contacts=true` 且 `import_contacts` 模式下生效）
    #[serde(default = "default_true_pr")]
    pub reset_saved_contacts: bool,
    /// 查到已注册用户后自动写入 CRM 线索池（默认 false）
    #[serde(default)]
    pub auto_save_leads: bool,
    /// 自动写入 CRM 线索池时附带的标签（默认 `手机号筛号`）
    #[serde(default)]
    pub lead_tag: String,
    /// 可选热备标签池：某筛号账号触发 PEER_FLOOD / 冻结 / 掉线时自动替补接管
    #[serde(default)]
    pub standby_tag: String,
}

fn default_pr_batch_size() -> usize {
    15
}
fn default_pr_interval() -> u64 {
    12
}
fn default_pr_daily_limit() -> usize {
    100
}
fn default_true_pr() -> bool {
    true
}
fn default_pr_lookup_mode() -> String {
    "import_contacts".to_string()
}

/// 标准化手机号筛号模式，仅允许 `"import_contacts"`（批量通讯录同步）或 `"resolve_phone"`（单号直查零写入）。
pub fn normalize_phone_resolve_lookup_mode(raw: &str) -> &'static str {
    if raw.trim().eq_ignore_ascii_case("resolve_phone") {
        "resolve_phone"
    } else {
        "import_contacts"
    }
}

/// 将 `contacts.resolvePhone` 返回的非致命“未找到/无效号码” RPC 名称映射为中文说明（其余错误交由风控/失败链路处理）。
pub fn classify_resolve_phone_rpc_not_found(rpc_name: &str) -> Option<&'static str> {
    match rpc_name.trim().to_ascii_uppercase().as_str() {
        "PHONE_NOT_OCCUPIED" | "USERNAME_NOT_OCCUPIED" => {
            Some("未注册 Telegram 或用户已设置禁止通过手机号查找")
        }
        "PHONE_NUMBER_INVALID" => Some("号码格式不被 Telegram 认可或为空号"),
        _ => None,
    }
}

/// 清洗并标准化单条国际手机号（E.164，如 `+8613800138000`）。
///
/// - 兼容空格、横杠、括号、零宽字符、`tel:` 前缀与 CSV 单元格首列提取；
/// - `0086...` 自动转换为 `+86...`；
/// - 若无 `+` 且提供了 `default_country_code`（如 `+86` 或 `86`），自动补齐国家码（并智能去除中国/英国等本地前导 `0`）。
pub fn normalize_e164_phone_with_default_cc(
    raw: &str,
    default_country_code: &str,
) -> Result<String, String> {
    let mut s = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '"' | '\''
            )
        })
        .trim();
    if s.is_empty() {
        return Err("空白行".to_string());
    }
    // 兼容 CSV / TSV 多列粘贴：取第一列或首个含足够数字的字段
    if s.contains(',') || s.contains('\t') {
        let sep = if s.contains('\t') { '\t' } else { ',' };
        if let Some(first_phone_col) = s.split(sep).find(|col| {
            let digits = col.chars().filter(|c| c.is_ascii_digit()).count();
            digits >= 7
        }) {
            s = first_phone_col.trim().trim_matches('"').trim_matches('\'').trim();
        }
    }
    for prefix in ["tel:", "TEL:", "phone:", "PHONE:"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
            break;
        }
    }
    // 过滤纯字母表头行（如 phone / mobile / 手机号）
    if s.chars().any(|c| c.is_ascii_alphabetic()) {
        return Err("包含字母或非号码文本".to_string());
    }

    let has_plus = s.starts_with('+');
    let mut digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return Err("未检测到有效数字".to_string());
    }
    if !has_plus && digits.starts_with("00") && digits.len() >= 9 {
        digits = digits[2..].to_string();
        if (7..=15).contains(&digits.len()) && !digits.starts_with('0') {
            return Ok(format!("+{digits}"));
        }
    }
    if has_plus {
        if !(7..=15).contains(&digits.len()) || digits.starts_with('0') {
            return Err("国际手机号位数须为 7–15 位且国家码不能以 0 开头".to_string());
        }
        return Ok(format!("+{digits}"));
    }

    let cc_digits: String = default_country_code
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    if !cc_digits.is_empty() {
        let local = if digits.starts_with(&cc_digits) && digits.len() >= cc_digits.len() + 7 {
            digits
        } else {
            let trimmed_local = digits.trim_start_matches('0');
            if trimmed_local.len() < 6 {
                return Err("本地手机号位数过短（至少需 6 位有效数字）".to_string());
            }
            format!("{cc_digits}{trimmed_local}")
        };
        if !(7..=15).contains(&local.len()) || local.starts_with('0') {
            return Err("补齐默认国家码后手机号位数无效（须为 7–15 位）".to_string());
        }
        return Ok(format!("+{local}"));
    }

    if !(7..=15).contains(&digits.len()) || digits.starts_with('0') {
        return Err("缺少国家区号（请以 + 开头或在上方填写默认区号如 +86）".to_string());
    }
    Ok(format!("+{digits}"))
}

/// 批量清洗、去重并分类国际手机号列表：返回 `(valid_unique, duplicate_count, invalid_entries)`。
pub fn parse_batch_phone_targets(
    raw_lines: &[String],
    default_country_code: &str,
) -> (Vec<String>, usize, Vec<(String, String)>) {
    let mut valid = Vec::new();
    let mut seen = HashSet::new();
    let mut dup_count = 0usize;
    let mut invalid = Vec::new();

    for line in raw_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        match normalize_e164_phone_with_default_cc(trimmed, default_country_code) {
            Ok(norm) => {
                if seen.insert(norm.clone()) {
                    valid.push(norm);
                } else {
                    dup_count += 1;
                }
            }
            Err(reason) => {
                invalid.push((trimmed.chars().take(64).collect(), reason));
            }
        }
    }
    (valid, dup_count, invalid)
}

/// 批量拉人进群支持的全格式目标分类（`@username` / `+国际手机号` / `TG UID` / 筛号结果带 `access_hash` 交接令牌）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InviteTargetKind {
    Username(String),
    Phone(String),
    UserId {
        uid: i64,
        access_hash: Option<i64>,
        preferred_account_id: Option<String>,
    },
}

impl InviteTargetKind {
    pub fn canonical_key(&self) -> String {
        match self {
            Self::Username(u) => format!("u:{}", u.to_ascii_lowercase()),
            Self::Phone(p) => format!("p:{p}"),
            Self::UserId { uid, .. } => format!("id:{uid}"),
        }
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Username(u) => format!("@{u}"),
            Self::Phone(p) => p.clone(),
            Self::UserId { uid, .. } => format!("UID:{uid}"),
        }
    }

    pub fn role_ledger_token(&self) -> String {
        match self {
            Self::Username(u) => u.to_ascii_lowercase(),
            Self::Phone(p) => p.to_ascii_lowercase(),
            Self::UserId { uid, .. } => uid.to_string(),
        }
    }
}

/// 将解析后的全格式拉群目标序列化为标准存储字符串（保留带 `access_hash`/`acc` 的直拉交接令牌）。
pub fn serialize_invite_target_entry(kind: &InviteTargetKind) -> String {
    match kind {
        InviteTargetKind::Username(u) => format!("@{u}"),
        InviteTargetKind::Phone(p) => p.clone(),
        InviteTargetKind::UserId {
            uid,
            access_hash,
            preferred_account_id,
        } => {
            if access_hash.is_none() && preferred_account_id.is_none() {
                uid.to_string()
            } else {
                let mut out = format!("uid:{uid}");
                if let Some(ah) = access_hash {
                    out.push_str(&format!(":ah:{ah}"));
                }
                if let Some(acc) = preferred_account_id {
                    out.push_str(&format!(":acc:{acc}"));
                }
                out
            }
        }
    }
}

/// 解析单条拉群目标，兼容：
/// 1. 筛号结果一键带入令牌：`uid:<uid>:ah:<access_hash>:acc:<account_id>`（保留原筛号账号与 `access_hash`）
/// 2. 国际手机号：`+8613800138000` / `008613800138000` / `tel:+86...`
/// 3. 纯数字 TG UID：`123456789` / `uid:123456789` / `id:123456789`
/// 4. 用户名或链接：`@alice` / `https://t.me/alice` / `alice.t.me` / `tg://resolve?domain=alice`
pub fn parse_invite_target_entry(raw: &str) -> Option<InviteTargetKind> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}'
            )
        })
        .trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. 筛号交接增强令牌：uid:<uid>[:ah:<hash>][:acc:<account_id>]
    let low = trimmed.to_ascii_lowercase();
    if let Some(rest) = low
        .strip_prefix("uid:")
        .or_else(|| low.strip_prefix("id:"))
    {
        let orig_rest = &trimmed[trimmed.len() - rest.len()..];
        let mut parts = orig_rest.split(':');
        let uid_str = parts.next()?.trim();
        let uid: i64 = uid_str.parse().ok()?;
        if uid <= 0 {
            return None;
        }
        let mut access_hash: Option<i64> = None;
        let mut preferred_account_id: Option<String> = None;
        while let Some(k) = parts.next() {
            let Some(v) = parts.next() else { break };
            if k.eq_ignore_ascii_case("ah") {
                access_hash = v.trim().parse::<i64>().ok();
            } else if k.eq_ignore_ascii_case("acc") && !v.trim().is_empty() {
                preferred_account_id = Some(v.trim().to_string());
            }
        }
        return Some(InviteTargetKind::UserId {
            uid,
            access_hash,
            preferred_account_id,
        });
    }

    // 2. 明确 `+` 或 `00` 或 `tel:` 前缀的国际手机号
    let phone_like = trimmed.starts_with('+')
        || trimmed.starts_with("00")
        || low.starts_with("tel:");
    if phone_like {
        if let Ok(e164) = normalize_e164_phone_with_default_cc(trimmed, "") {
            return Some(InviteTargetKind::Phone(e164));
        }
        return None;
    }

    // 3. 纯正整数 TG UID（5..=14 位，排除负数群 ID）
    if trimmed.bytes().all(|b| b.is_ascii_digit()) && (5..=14).contains(&trimmed.len()) {
        if let Ok(uid) = trimmed.parse::<i64>() {
            if uid > 0 {
                return Some(InviteTargetKind::UserId {
                    uid,
                    access_hash: None,
                    preferred_account_id: None,
                });
            }
        }
    }

    // 4. 公开 @用户名 / t.me 链接
    extract_clean_username(trimmed).map(InviteTargetKind::Username)
}

/// 将 Telegram `tl::enums::UserStatus` 映射为统一中文活跃度标签。
pub fn format_tl_user_status(status: Option<&tl::enums::UserStatus>) -> &'static str {
    match status {
        Some(tl::enums::UserStatus::Online(_)) => "在线",
        Some(tl::enums::UserStatus::Recently(_)) => "近期活跃",
        Some(tl::enums::UserStatus::LastWeek(_)) => "一周内",
        Some(tl::enums::UserStatus::LastMonth(_)) => "一月内",
        Some(tl::enums::UserStatus::Offline(o)) => {
            let diff = Utc::now().timestamp().saturating_sub(i64::from(o.was_online));
            if diff <= 3600 {
                "在线"
            } else if diff <= 3 * 86_400 {
                "近期活跃"
            } else if diff <= 7 * 86_400 {
                "一周内"
            } else if diff <= 30 * 86_400 {
                "一月内"
            } else {
                "很久未上线"
            }
        }
        _ => "未知",
    }
}

/// 执行批量国际手机号转 TG UID 后台任务（多号分批轮询 `contacts.importContacts` + 可选自动清理通讯录 + 可选写入 CRM）。
pub(crate) async fn run_phone_resolve(
    mgr: &Arc<TaskManager>,
    task: &mut TaskRecord,
    skip_keys: &HashSet<String>,
    cancel: &CancellationToken,
) {
    let cfg: PhoneResolveTaskConfig = match serde_json::from_value(task.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            mgr.finish_worker(task, "异常结束", &format!("手机号转 UID 配置损坏: {e}"));
            return;
        }
    };
    let unique_account_ids = dedup_account_ids_ordered(&cfg.account_ids);
    if unique_account_ids.is_empty() || cfg.phones.is_empty() {
        mgr.finish_worker(task, "异常结束", "缺少查询账号或待转换手机号列表");
        return;
    }
    task.total = cfg.phones.len();
    mgr.save_task_snapshot(task);

    if cancel.is_cancelled() {
        mgr.finish_worker(task, "已停止", "手机号转 UID 任务已手动停止");
        return;
    }

    let settings = mgr.storage.get_settings().unwrap_or_default();
    let mut acc_map = super::load_account_map(mgr);
    let use_resolve_phone = normalize_phone_resolve_lookup_mode(&cfg.lookup_mode) == "resolve_phone";
    let batch_size = if use_resolve_phone {
        1
    } else {
        cfg.batch_size.clamp(1, 50)
    };
    let daily_limit = cfg.daily_limit_per_account;
    let standby_tag_clean = cfg.standby_tag.trim().trim_start_matches('#').trim().to_string();
    let lead_tag_clean = if cfg.lead_tag.trim().is_empty() {
        "手机号筛号".to_string()
    } else {
        cfg.lead_tag.trim().trim_start_matches('#').trim().to_string()
    };
    let mut dirty_saved_slots: HashSet<usize> = HashSet::new();

    struct ResolverSlot {
        account_id: String,
        phone: String,
        label: String,
        lease: Option<crate::telegram::history_ops::AccountSessionLease>,
        used_in_run: usize,
        retired: Option<String>,
    }

    let mut used_account_ids: HashSet<String> = unique_account_ids.iter().cloned().collect();
    let mut pool: Vec<ResolverSlot> = Vec::new();

    for aid in &unique_account_ids {
        if cancel.is_cancelled() {
            break;
        }
        let Some(acc) = acc_map.get(aid) else {
            continue;
        };
        match tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            res = mgr.acquire_account_session(acc, &settings) => res,
        } {
            Ok(lease) => {
                pool.push(ResolverSlot {
                    account_id: acc.id.clone(),
                    phone: acc.phone.clone(),
                    label: acc.display_label(),
                    lease: Some(lease),
                    used_in_run: 0,
                    retired: None,
                });
            }
            Err(e) => {
                if cancel.is_cancelled() {
                    break;
                }
                let err_str = e.to_string();
                mgr.record_account_runtime_issue_from_note(&acc.id, &err_str);
                mgr.append_log(&acc.phone, "手机号转UID", "失败", &err_str);
            }
        }
    }

    // 若初始所选号均建连失败且配置了热备标签池，自动拉起最多 3 个健康热备号接管
    if pool.is_empty() && !standby_tag_clean.is_empty() && !cancel.is_cancelled() {
        for _ in 0..3 {
            let Some(sb) =
                super::pick_standby_account(&mgr.storage, &standby_tag_clean, &used_account_ids)
            else {
                break;
            };
            used_account_ids.insert(sb.id.clone());
            if let Ok(lease) = mgr.acquire_account_session(&sb, &settings).await {
                acc_map.insert(sb.id.clone(), sb.clone());
                pool.push(ResolverSlot {
                    account_id: sb.id.clone(),
                    phone: sb.phone.clone(),
                    label: sb.display_label(),
                    lease: Some(lease),
                    used_in_run: 0,
                    retired: None,
                });
            }
        }
    }

    if cancel.is_cancelled() {
        mgr.finish_worker(task, "已停止", "手机号转 UID 在初始化阶段已停止");
        return;
    }
    if pool.is_empty() {
        mgr.finish_worker(task, "异常结束", "所选查询账号均无法连接，请先检测账号登录状态");
        return;
    }

    // 过滤已处理过（skip_keys）的手机号
    let pending_phones: Vec<(usize, String)> = cfg
        .phones
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let key = format!("pr:{p}");
            if skip_keys.contains(&key) {
                None
            } else {
                Some((i, p.clone()))
            }
        })
        .collect();

    let mut rr_cursor = 0usize;
    let mut seq = super::next_task_item_seq_base(mgr, &task.id, skip_keys.len());
    let mut matched_total = 0usize;
    let mut not_found_total = 0usize;
    let mut offset = 0usize;

    while offset < pending_phones.len() {
        if cancel.is_cancelled() {
            break;
        }
        // 挑选一个未退役且未达单号上限的查询槽位
        let mut chosen_idx: Option<usize> = None;
        for step in 0..pool.len() {
            let cand = (rr_cursor + step) % pool.len();
            let slot = &pool[cand];
            if slot.retired.is_some() {
                continue;
            }
            if daily_limit > 0 && slot.used_in_run >= daily_limit {
                continue;
            }
            chosen_idx = Some(cand);
            rr_cursor = (cand + 1) % pool.len();
            break;
        }

        // 热备池动态补位
        if chosen_idx.is_none() && !standby_tag_clean.is_empty() {
            for _ in 0..3 {
                if cancel.is_cancelled() {
                    break;
                }
                let Some(sb) = super::pick_standby_account(
                    &mgr.storage,
                    &standby_tag_clean,
                    &used_account_ids,
                ) else {
                    break;
                };
                used_account_ids.insert(sb.id.clone());
                if let Ok(lease) = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    res = mgr.acquire_account_session(&sb, &settings) => res,
                } {
                    let new_idx = pool.len();
                    acc_map.insert(sb.id.clone(), sb.clone());
                    pool.push(ResolverSlot {
                        account_id: sb.id.clone(),
                        phone: sb.phone.clone(),
                        label: sb.display_label(),
                        lease: Some(lease),
                        used_in_run: 0,
                        retired: None,
                    });
                    chosen_idx = Some(new_idx);
                    rr_cursor = (new_idx + 1) % pool.len();
                    break;
                }
            }
        }

        let Some(pidx) = chosen_idx else {
            mgr.recount_task_from_items(task);
            let any_capped = pool.iter().any(|s| s.retired.is_none());
            if any_capped {
                mgr.finish_worker(
                    task,
                    "已达每日上限",
                    &format!(
                        "所有存活查询号均已达单号上限：已匹配 {} / 未注册或隐藏 {} / 失败 {}",
                        task.succeeded, task.skipped, task.failed
                    ),
                );
            } else {
                let first_err = pool
                    .iter()
                    .find_map(|s| s.retired.as_deref())
                    .unwrap_or("所有查询号均已受限或掉线");
                mgr.finish_worker(
                    task,
                    "账号受限暂停",
                    &format!(
                        "所有查询号均已受限隔离（{first_err}）：已匹配 {} / 未注册或隐藏 {} / 失败 {}",
                        task.succeeded, task.skipped, task.failed
                    ),
                );
            }
            return;
        };

        let remaining_cap = if daily_limit > 0 {
            daily_limit.saturating_sub(pool[pidx].used_in_run).max(1)
        } else {
            batch_size
        };
        let take_n = batch_size
            .min(remaining_cap)
            .min(pending_phones.len() - offset);
        let chunk = &pending_phones[offset..offset + take_n];

        let slot = &mut pool[pidx];
        let Some(client) = slot.lease.as_ref().map(|l| l.client().clone()) else {
            slot.retired = Some("账号会话已释放".into());
            continue;
        };

        let tkey = format!("phone_resolve:{}", slot.account_id);

        if use_resolve_phone {
            // 模式 B：contacts.resolvePhone 逐条直查（零通讯录写入，适合小批量精准验证）
            let phone = &chunk[0].1;
            let item_key = format!("pr:{phone}");
            let resolve_res = request_with_wait(
                &mgr.limiter,
                &slot.account_id,
                &tkey,
                cancel,
                |wlabel, rem| {
                    if rem > 0 {
                        task.countdown = format!("{wlabel} {rem}s");
                        mgr.emit_task_countdown(task);
                    }
                },
                || {
                    let c = client.clone();
                    let req = tl::functions::contacts::ResolvePhone {
                        phone: phone.trim_start_matches('+').to_string(),
                    };
                    async move { c.invoke(&req).await }
                },
            )
            .await;
            task.countdown.clear();

            match resolve_res {
                Ok(tl::enums::contacts::ResolvedPeer::Peer(rp)) => {
                    slot.used_in_run = slot.used_in_run.saturating_add(1);
                    let now_s = now_str();
                    seq += 1;
                    let target_uid = match rp.peer {
                        tl::enums::Peer::User(pu) => Some(pu.user_id),
                        _ => None,
                    };
                    let matched_usr = target_uid.and_then(|uid| {
                        rp.users.into_iter().find_map(|u| match u {
                            tl::enums::User::User(usr) if usr.id == uid && !usr.deleted => Some(usr),
                            _ => None,
                        })
                    });

                    if let Some(usr) = matched_usr {
                        let uid = usr.id;
                        let uname = usr.username.clone().unwrap_or_default();
                        let full_name = [
                            usr.first_name.as_deref().unwrap_or(""),
                            usr.last_name.as_deref().unwrap_or(""),
                        ]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                        let display_name = if full_name.is_empty() {
                            format!("用户 {uid}")
                        } else {
                            full_name
                        };
                        let status_lbl = format_tl_user_status(usr.status.as_ref()).to_string();
                        let ah_str = usr.access_hash.map(|h| h.to_string());
                        matched_total += 1;
                        let note = if uname.is_empty() {
                            format!("直查匹配 UID {uid}（无公开用户名 · {status_lbl}）")
                        } else {
                            format!("直查匹配 UID {uid} · @{uname}（{status_lbl}）")
                        };
                        mgr.record_item(&task.id, &item_key, seq, &slot.label, phone, "成功", &note);
                        let rec = PhoneResolveResultRecord {
                            phone: phone.clone(),
                            status: "matched".to_string(),
                            user_id: Some(uid),
                            access_hash: ah_str,
                            username: uname.clone(),
                            name: display_name.clone(),
                            is_premium: usr.premium,
                            last_seen_label: status_lbl.clone(),
                            popular_importers: 0,
                            resolved_by_account_id: slot.account_id.clone(),
                            resolved_by_account_label: slot.label.clone(),
                            note,
                            resolved_at: now_s.clone(),
                        };
                        let _ = mgr.storage.append_phone_resolve_results(&task.id, &[rec]);
                        if cfg.auto_save_leads {
                            let _ = mgr.storage.upsert_leads(&[LeadPoolEntry {
                                user_id: uid,
                                username: uname,
                                name: display_name,
                                phone: phone.clone(),
                                source_group: format!("手机号直查 · {}", slot.label),
                                source: "phone_resolve".to_string(),
                                last_seen_label: status_lbl,
                                is_premium: usr.premium,
                                tag: lead_tag_clean.clone(),
                                status: "new".to_string(),
                                note: String::new(),
                                follow_up_count: 0,
                                last_contacted_at: String::new(),
                                last_variant: String::new(),
                                created_at: now_s.clone(),
                                updated_at: now_s,
                            }]);
                        }
                    } else {
                        not_found_total += 1;
                        let note = "未注册 Telegram 或用户已设置禁止通过手机号查找";
                        mgr.record_item(&task.id, &item_key, seq, &slot.label, phone, "跳过", note);
                        let rec = PhoneResolveResultRecord {
                            phone: phone.clone(),
                            status: "not_found".to_string(),
                            user_id: None,
                            access_hash: None,
                            username: String::new(),
                            name: String::new(),
                            is_premium: false,
                            last_seen_label: String::new(),
                            popular_importers: 0,
                            resolved_by_account_id: slot.account_id.clone(),
                            resolved_by_account_label: slot.label.clone(),
                            note: note.to_string(),
                            resolved_at: now_s,
                        };
                        let _ = mgr.storage.append_phone_resolve_results(&task.id, &[rec]);
                    }
                    offset += take_n;
                }
                Err(WaitOutcome::Stopped) => {
                    break;
                }
                Err(WaitOutcome::Error(e)) => {
                    let rpc_name = match &e {
                        grammers_mtsender::InvocationError::Rpc(rpc) => rpc.name.as_str(),
                        _ => "",
                    };
                    if let Some(nf_note) = classify_resolve_phone_rpc_not_found(rpc_name) {
                        slot.used_in_run = slot.used_in_run.saturating_add(1);
                        not_found_total += 1;
                        seq += 1;
                        let now_s = now_str();
                        mgr.record_item(
                            &task.id,
                            &item_key,
                            seq,
                            &slot.label,
                            phone,
                            "跳过",
                            nf_note,
                        );
                        let rec = PhoneResolveResultRecord {
                            phone: phone.clone(),
                            status: "not_found".to_string(),
                            user_id: None,
                            access_hash: None,
                            username: String::new(),
                            name: String::new(),
                            is_premium: false,
                            last_seen_label: String::new(),
                            popular_importers: 0,
                            resolved_by_account_id: slot.account_id.clone(),
                            resolved_by_account_label: slot.label.clone(),
                            note: nf_note.to_string(),
                            resolved_at: now_s,
                        };
                        let _ = mgr.storage.append_phone_resolve_results(&task.id, &[rec]);
                        offset += take_n;
                    } else {
                        let note = safe_invocation_error(&e);
                        mgr.record_account_runtime_issue_from_note(&slot.account_id, &note);
                        mgr.append_log(&slot.phone, "手机号直查", "失败", &note);
                        if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                            if let Some(l) = slot.lease.take() {
                                l.invalidate().await;
                            }
                            slot.retired = Some(note);
                            continue;
                        }
                        if is_peer_flood_error(&e) {
                            slot.retired = Some(note);
                            slot.lease = None;
                            continue;
                        }
                        seq += 1;
                        let now_s = now_str();
                        mgr.record_item(&task.id, &item_key, seq, &slot.label, phone, "失败", &note);
                        let rec = PhoneResolveResultRecord {
                            phone: phone.clone(),
                            status: "failed".to_string(),
                            user_id: None,
                            access_hash: None,
                            username: String::new(),
                            name: String::new(),
                            is_premium: false,
                            last_seen_label: String::new(),
                            popular_importers: 0,
                            resolved_by_account_id: slot.account_id.clone(),
                            resolved_by_account_label: slot.label.clone(),
                            note,
                            resolved_at: now_s,
                        };
                        let _ = mgr.storage.append_phone_resolve_results(&task.id, &[rec]);
                        offset += take_n;
                    }
                }
            }
        } else {
            let base_client_id = Utc::now().timestamp_millis();
            let contacts_input: Vec<tl::enums::InputContact> = chunk
                .iter()
                .enumerate()
                .map(|(local_i, (_, phone))| {
                    tl::enums::InputContact::InputPhoneContact(tl::types::InputPhoneContact {
                        client_id: base_client_id + (local_i as i64),
                        phone: phone.clone(),
                        first_name: format!("U{}", offset + local_i + 1),
                        last_name: String::new(),
                        note: None,
                    })
                })
                .collect();

            let import_res = request_with_wait(
                &mgr.limiter,
                &slot.account_id,
                &tkey,
                cancel,
                |wlabel, rem| {
                    if rem > 0 {
                        task.countdown = format!("{wlabel} {rem}s");
                        mgr.emit_task_countdown(task);
                    }
                },
                || {
                    let c = client.clone();
                    let req = tl::functions::contacts::ImportContacts {
                        contacts: contacts_input.clone(),
                    };
                    async move { c.invoke(&req).await }
                },
            )
            .await;
            task.countdown.clear();

            match import_res {
                Ok(tl::enums::contacts::ImportedContacts::Contacts(imported)) => {
                    slot.used_in_run = slot.used_in_run.saturating_add(chunk.len());
                    dirty_saved_slots.insert(pidx);
                    let now_s = now_str();
                    let users_by_id: HashMap<i64, tl::types::User> = imported
                        .users
                        .into_iter()
                        .filter_map(|u| match u {
                            tl::enums::User::User(usr) if !usr.deleted => Some((usr.id, usr)),
                            _ => None,
                        })
                        .collect();
                    let client_to_uid: HashMap<i64, i64> = imported
                        .imported
                        .into_iter()
                        .map(|ic| {
                            let tl::enums::ImportedContact::Contact(c) = ic;
                            (c.client_id, c.user_id)
                        })
                        .collect();
                    let popular_map: HashMap<i64, i32> = imported
                        .popular_invites
                        .into_iter()
                        .map(|pc| {
                            let tl::enums::PopularContact::Contact(p) = pc;
                            (p.client_id, p.importers)
                        })
                        .collect();
                    let retry_set: HashSet<i64> = imported.retry_contacts.into_iter().collect();

                    let mut batch_records: Vec<PhoneResolveResultRecord> =
                        Vec::with_capacity(chunk.len());
                    let mut to_delete_inputs: Vec<tl::enums::InputUser> = Vec::new();
                    let mut leads_to_upsert: Vec<LeadPoolEntry> = Vec::new();

                    for (local_i, (_, phone)) in chunk.iter().enumerate() {
                        let cid = base_client_id + (local_i as i64);
                        let item_key = format!("pr:{phone}");
                        let pop_cnt = popular_map.get(&cid).copied().unwrap_or(0);
                        seq += 1;

                        if let Some(&uid) = client_to_uid.get(&cid) {
                            if let Some(usr) = users_by_id.get(&uid) {
                                let uname = usr.username.clone().unwrap_or_default();
                                let full_name = [
                                    usr.first_name.as_deref().unwrap_or(""),
                                    usr.last_name.as_deref().unwrap_or(""),
                                ]
                                .into_iter()
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                                .join(" ");
                                let display_name = if full_name.is_empty() {
                                    format!("用户 {uid}")
                                } else {
                                    full_name
                                };
                                let status_lbl =
                                    format_tl_user_status(usr.status.as_ref()).to_string();
                                let ah_str = usr.access_hash.map(|h| h.to_string());
                                if let Some(ah) = usr.access_hash {
                                    to_delete_inputs.push(tl::enums::InputUser::User(
                                        tl::types::InputUser {
                                            user_id: uid,
                                            access_hash: ah,
                                        },
                                    ));
                                }
                                matched_total += 1;
                                let note = if uname.is_empty() {
                                    format!("已匹配 UID {uid}（无公开用户名 · {status_lbl}）")
                                } else {
                                    format!("已匹配 UID {uid} · @{uname}（{status_lbl}）")
                                };
                                mgr.record_item(
                                    &task.id,
                                    &item_key,
                                    seq,
                                    &slot.label,
                                    phone,
                                    "成功",
                                    &note,
                                );
                                batch_records.push(PhoneResolveResultRecord {
                                    phone: phone.clone(),
                                    status: "matched".to_string(),
                                    user_id: Some(uid),
                                    access_hash: ah_str,
                                    username: uname.clone(),
                                    name: display_name.clone(),
                                    is_premium: usr.premium,
                                    last_seen_label: status_lbl.clone(),
                                    popular_importers: pop_cnt,
                                    resolved_by_account_id: slot.account_id.clone(),
                                    resolved_by_account_label: slot.label.clone(),
                                    note,
                                    resolved_at: now_s.clone(),
                                });
                                if cfg.auto_save_leads {
                                    leads_to_upsert.push(LeadPoolEntry {
                                        user_id: uid,
                                        username: uname,
                                        name: display_name,
                                        phone: phone.clone(),
                                        source_group: format!("手机号筛号 · {}", slot.label),
                                        source: "phone_resolve".to_string(),
                                        last_seen_label: status_lbl,
                                        is_premium: usr.premium,
                                        tag: lead_tag_clean.clone(),
                                        status: "new".to_string(),
                                        note: String::new(),
                                        follow_up_count: 0,
                                        last_contacted_at: String::new(),
                                        last_variant: String::new(),
                                        created_at: now_s.clone(),
                                        updated_at: now_s.clone(),
                                    });
                                }
                                continue;
                            }
                        }

                        if retry_set.contains(&cid) {
                            let note =
                                "Telegram 触发通讯录查号频控（retry_contacts），建议重跑失败项";
                            mgr.record_item(
                                &task.id,
                                &item_key,
                                seq,
                                &slot.label,
                                phone,
                                "失败",
                                note,
                            );
                            batch_records.push(PhoneResolveResultRecord {
                                phone: phone.clone(),
                                status: "failed".to_string(),
                                user_id: None,
                                access_hash: None,
                                username: String::new(),
                                name: String::new(),
                                is_premium: false,
                                last_seen_label: String::new(),
                                popular_importers: pop_cnt,
                                resolved_by_account_id: slot.account_id.clone(),
                                resolved_by_account_label: slot.label.clone(),
                                note: note.to_string(),
                                resolved_at: now_s.clone(),
                            });
                        } else {
                            not_found_total += 1;
                            let note = if pop_cnt > 0 {
                                format!(
                                    "未注册或隐私隐藏 · 被 {pop_cnt} 位 TG 用户存过通讯录"
                                )
                            } else {
                                "未注册 Telegram 或用户已设置禁止通过手机号查找".to_string()
                            };
                            mgr.record_item(
                                &task.id,
                                &item_key,
                                seq,
                                &slot.label,
                                phone,
                                "跳过",
                                &note,
                            );
                            batch_records.push(PhoneResolveResultRecord {
                                phone: phone.clone(),
                                status: "not_found".to_string(),
                                user_id: None,
                                access_hash: None,
                                username: String::new(),
                                name: String::new(),
                                is_premium: false,
                                last_seen_label: String::new(),
                                popular_importers: pop_cnt,
                                resolved_by_account_id: slot.account_id.clone(),
                                resolved_by_account_label: slot.label.clone(),
                                note,
                                resolved_at: now_s.clone(),
                            });
                        }
                    }

                    let _ = mgr
                        .storage
                        .append_phone_resolve_results(&task.id, &batch_records);
                    if !leads_to_upsert.is_empty() {
                        let _ = mgr.storage.upsert_leads(&leads_to_upsert);
                    }

                    // 自动清理本批临时导入的通讯录（已匹配联系人 deleteContacts + 本批原始号码 deleteByPhones）
                    if cfg.cleanup_contacts && !cancel.is_cancelled() {
                        if !to_delete_inputs.is_empty() {
                            let del_req = tl::functions::contacts::DeleteContacts {
                                id: to_delete_inputs,
                            };
                            let _ = tokio::time::timeout(
                                Duration::from_secs(12),
                                client.invoke(&del_req),
                            )
                            .await;
                        }
                        let batch_phones: Vec<String> =
                            chunk.iter().map(|(_, p)| p.clone()).collect();
                        if !batch_phones.is_empty() {
                            let del_phones_req = tl::functions::contacts::DeleteByPhones {
                                phones: batch_phones,
                            };
                            let _ = tokio::time::timeout(
                                Duration::from_secs(12),
                                client.invoke(&del_phones_req),
                            )
                            .await;
                        }
                    }

                    mgr.append_log(
                        &slot.phone,
                        "手机号转UID",
                        "成功",
                        &format!(
                            "本批查询 {} 个号码（累计匹配 {matched_total} / 未注册隐藏 {not_found_total}）",
                            chunk.len()
                        ),
                    );
                    offset += take_n;
                }
                Err(WaitOutcome::Stopped) => {
                    break;
                }
                Err(WaitOutcome::Error(e)) => {
                    let note = safe_invocation_error(&e);
                    mgr.record_account_runtime_issue_from_note(&slot.account_id, &note);
                    mgr.append_log(&slot.phone, "手机号转UID", "失败", &note);
                    if is_auth_invalid_error(&e) || is_account_frozen_error(&e) {
                        if let Some(l) = slot.lease.take() {
                            l.invalidate().await;
                        }
                        slot.retired = Some(note);
                        continue;
                    }
                    if is_peer_flood_error(&e) {
                        slot.retired = Some(note);
                        slot.lease = None;
                        continue;
                    }
                    // 单批非致命错误：记录该批失败并推进，避免死循环
                    let now_s = now_str();
                    let mut fail_rows = Vec::with_capacity(chunk.len());
                    for (_, phone) in chunk {
                        seq += 1;
                        let item_key = format!("pr:{phone}");
                        mgr.record_item(&task.id, &item_key, seq, &slot.label, phone, "失败", &note);
                        fail_rows.push(PhoneResolveResultRecord {
                            phone: phone.clone(),
                            status: "failed".to_string(),
                            user_id: None,
                            access_hash: None,
                            username: String::new(),
                            name: String::new(),
                            is_premium: false,
                            last_seen_label: String::new(),
                            popular_importers: 0,
                            resolved_by_account_id: slot.account_id.clone(),
                            resolved_by_account_label: slot.label.clone(),
                            note: note.clone(),
                            resolved_at: now_s.clone(),
                        });
                    }
                    let _ = mgr
                        .storage
                        .append_phone_resolve_results(&task.id, &fail_rows);
                    offset += take_n;
                }
            }
        }

        mgr.recount_task_from_items(task);
        task.summary = format!(
            "筛号进度 {}/{}：已匹配 {} / 未注册隐藏 {} / 失败 {}",
            task.processed, task.total, task.succeeded, task.skipped, task.failed
        );
        mgr.save_task_snapshot(task);

        if offset < pending_phones.len() && !cancel.is_cancelled() {
            let wait_s = pick_interval(cfg.interval, cfg.interval_max);
            if wait_s > 0
                && !sleep_with_countdown(wait_s, cancel, |rem| {
                    task.countdown = format!("下批查号等待 {rem}s");
                    mgr.emit_task_countdown(task);
                })
                .await
            {
                break;
            }
            task.countdown.clear();
        }
    }

    // 任务结束时，若启用了云端通讯录彻底清痕，对本轮参与 importContacts 的存活号各执行一次 contacts.resetSaved
    if !use_resolve_phone && cfg.cleanup_contacts && cfg.reset_saved_contacts {
        for pidx in dirty_saved_slots {
            if let Some(slot) = pool.get(pidx) {
                if slot.retired.is_none() {
                    if let Some(client) = slot.lease.as_ref().map(|l| l.client().clone()) {
                        let reset_req = tl::functions::contacts::ResetSaved {};
                        let _ = tokio::time::timeout(
                            Duration::from_secs(10),
                            client.invoke(&reset_req),
                        )
                        .await;
                    }
                }
            }
        }
    }

    mgr.recount_task_from_items(task);
    let final_status = if cancel.is_cancelled() {
        "已停止"
    } else if task.failed > 0 {
        "完成（有失败）"
    } else {
        "已完成"
    };
    let _ = Local::now(); // keep chrono Local import symmetry
    mgr.finish_worker(
        task,
        final_status,
        &format!(
            "手机号转 TG UID {final_status}：已匹配 {} / 未注册或隐藏 {} / 失败 {}",
            task.succeeded, task.skipped, task.failed
        ),
    );
}
