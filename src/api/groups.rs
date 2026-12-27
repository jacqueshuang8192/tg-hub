//! 群组运营 HTTP 接口（链接整理去重、从主号同步可加群链接、发起批量加群与批量退群任务）。

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{BroadcastTarget, TaskKind};
use crate::tasks::workers::{JoinGroupsTaskConfig, LeaveGroupsTaskConfig};
use crate::telegram::parser::{format_group_targets, parse_group_targets};

/// 统一校验群组/频道 ID 有效性：禁止 `0` 与会触发 `.abs()`/`PeerId` 溢出的 `i64::MIN`。
#[inline]
pub(crate) fn is_valid_group_id(group_id: i64) -> bool {
    group_id != 0 && group_id != i64::MIN
}

#[inline]
fn is_valid_negative_group_id(group_id: i64) -> bool {
    group_id < 0 && group_id != i64::MIN
}

#[derive(Debug, Deserialize)]
pub struct ParseLinksReq {
    pub text: String,
}

pub async fn parse_links(Json(req): Json<ParseLinksReq>) -> AppResult<Json<serde_json::Value>> {
    if req.text.len() > 2 * 1024 * 1024 {
        return Err(AppError::bad_request("单次解析链接文本不能超过 2 MB，请分批提交。"));
    }
    let targets = parse_group_targets(&req.text)?;
    let formatted = format_group_targets(&targets);
    let folder_count = targets
        .iter()
        .filter(|t| t.kind == crate::models::GroupTargetKind::Folder)
        .count();
    Ok(Json(json!({
        "targets": targets,
        "formatted": formatted,
        "count": targets.len(),
        "folder_count": folder_count
    })))
}

#[derive(Debug, Deserialize)]
pub struct PrecheckLinksReq {
    pub account_id: String,
    pub text: String,
}

/// 批量轻量化预检验活目标群组/频道/共享文件夹链接（不实际加群，单次上限 50 条）。
pub async fn precheck_links(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<PrecheckLinksReq>,
) -> AppResult<Json<serde_json::Value>> {
    let acc_id = req.account_id.trim();
    if acc_id.is_empty() {
        return Err(AppError::bad_request("请选择一个用于探测验活的健康账号。"));
    }
    if req.text.len() > 2 * 1024 * 1024 {
        return Err(AppError::bad_request("单次预检链接文本不能超过 2 MB，请分批提交。"));
    }
    let targets = parse_group_targets(&req.text)?;
    if targets.len() > 50 {
        return Err(AppError::bad_request(
            "单次批量验活最多支持 50 条链接，请分批检测以免触发官方限频。",
        ));
    }
    let account = state
        .storage
        .get_account(acc_id)?
        .ok_or_else(|| AppError::not_found("指定的探测账号不存在"))?;
    principal.ensure_account_access(&account)?;
    if matches!(account.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该探测账号已登录失效或疑似冻结，请换一个健康账号。",
        ));
    }
    let settings = state.storage.get_settings()?;
    let lease = match state
        .history_pool
        .acquire_task_session(&account, &settings)
        .await
    {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&account.id, &e.to_string());
            return Err(e);
        }
    };
    let items = crate::telegram::group_ops::precheck_group_targets(
        lease.client(),
        &targets,
        &state.shutdown_cancel,
    )
    .await;
    if let Some(fatal_item) = items.iter().find(|i| {
        i.status == "error"
            && matches!(
                crate::tasks::classify_runtime_issue_from_note(&i.note),
                Some(
                    crate::tasks::AccountRuntimeIssue::AuthInvalid
                        | crate::tasks::AccountRuntimeIssue::Frozen
                )
            )
    }) {
        lease.invalidate().await;
        state
            .tasks
            .record_account_runtime_issue_from_note(&account.id, &fatal_item.note);
    }
    let valid_count = items
        .iter()
        .filter(|i| matches!(i.status.as_str(), "ok" | "already_joined" | "approval_required"))
        .count();
    let invalid_count = items.len().saturating_sub(valid_count);
    let channel_count = items.iter().filter(|i| i.is_broadcast).count();
    let approval_count = items.iter().filter(|i| i.request_needed).count();
    Ok(Json(json!({
        "account_id": account.id,
        "account_label": account.display_label(),
        "total": items.len(),
        "valid_count": valid_count,
        "invalid_count": invalid_count,
        "channel_count": channel_count,
        "approval_count": approval_count,
        "items": items,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SyncQuery {
    #[serde(default)]
    pub include_channels: bool,
}

/// Extract joinable links from a master account's cached joined groups.
pub async fn sync_from_master(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<SyncQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let acc = state
        .storage
        .get_account(&account_id)?
        .ok_or_else(|| AppError::not_found("主号不存在"))?;
    principal.ensure_account_access(&acc)?;
    let cached = state
        .storage
        .get_joined_groups_cache(&account_id)?
        .ok_or_else(|| {
            AppError::bad_request("尚未读取该主号的已加入群组，请先在账号管理或本页点击读取群组。")
        })?;
    let (_fetched_at, complete, _note, groups) = cached;
    if !complete {
        return Err(AppError::bad_request("主号群组列表读取未完成，请重新读取。"));
    }

    let mut links = Vec::new();
    let mut skipped_no_link = 0usize;
    for g in &groups {
        if !q.include_channels && g.is_broadcast {
            continue;
        }
        if !g.link.trim().is_empty() {
            links.push(g.link.clone());
        } else {
            skipped_no_link += 1;
        }
    }

    let formatted = if links.is_empty() {
        String::new()
    } else {
        let joined = links.join("\n");
        parse_group_targets(&joined)
            .map(|ts| format_group_targets(&ts))
            .unwrap_or(joined)
    };

    Ok(Json(json!({
        "master_account_id": account_id,
        "syncable_count": links.len(),
        "skipped_no_link": skipped_no_link,
        "formatted": formatted
    })))
}

/// 解析批量加群的有效随机间隔上限：
/// - 若请求显式指定 `req_max`，直接使用（由调用方校验 `>= group_interval`）；
/// - 若请求显式指定了 `req_interval` 且省略 `req_max`，说明调用方期望使用固定间隔，绝不回退套用全局 `settings_max`（避免全局上限小于新间隔而误报 400）；
/// - 仅当请求同时省略 `req_interval` 与 `req_max` 时，才继承全局设置中的随机上限。
pub(crate) fn resolve_join_group_interval_max(
    req_interval: Option<u64>,
    req_max: Option<u64>,
    settings_max: Option<u64>,
    effective_interval: u64,
) -> Option<u64> {
    match (req_interval, req_max) {
        (_, Some(mx)) => Some(mx),
        (None, None) => settings_max.filter(|&mx| mx >= effective_interval),
        (Some(_), None) => None,
    }
}

#[derive(Debug, Deserialize)]
pub struct StartJoinReq {
    pub name: Option<String>,
    pub account_ids: Vec<String>,
    pub text: String,
    pub group_interval: Option<u64>,
    pub group_interval_max: Option<u64>,
    pub account_interval: Option<u64>,
    pub concurrency: Option<usize>,
    #[serde(default)]
    pub daily_limit_per_account: usize,
    #[serde(default)]
    pub shuffle_targets: bool,
    #[serde(default)]
    pub auto_mute_archive: bool,
}

pub async fn start_join_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<StartJoinReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.account_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次加群任务最多支持 5000 个账号。"));
    }
    // 保序去重加群账号 ID，避免重复勾选同一账号造成重复加群和进度翻倍
    let mut seen_ids = HashSet::new();
    let account_ids: Vec<String> = req
        .account_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_ids.insert(s.clone()))
        .collect();
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请先选择加群账号。"));
    }
    if req.text.len() > 2 * 1024 * 1024 {
        return Err(AppError::bad_request("单次加群链接文本不能超过 2 MB，请分批提交。"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;
    let targets = parse_group_targets(&req.text)?;
    if targets.len() > 5_000 {
        return Err(AppError::bad_request("单次加群任务最多支持 5000 条目标链接。"));
    }
    let settings = state.storage.get_settings()?;
    let group_interval = req.group_interval.unwrap_or(settings.group_interval);
    if group_interval > 86_400 {
        return Err(AppError::bad_request("单群加群间隔不能超过 86400 秒。"));
    }
    let group_interval_max = resolve_join_group_interval_max(
        req.group_interval,
        req.group_interval_max,
        settings.group_interval_max,
        group_interval,
    );
    if let Some(mx) = group_interval_max {
        if mx < group_interval || mx > 86_400 {
            return Err(AppError::bad_request("随机间隔上限必须不小于下限且不超过 86400 秒。"));
        }
    }
    let account_interval = req.account_interval.unwrap_or(settings.account_interval);
    if account_interval > 86_400 {
        return Err(AppError::bad_request("切换账号间隔不能超过 86400 秒。"));
    }
    let concurrency = req.concurrency.unwrap_or(1).clamp(1, 5);
    let total = account_ids.len().saturating_mul(targets.len());
    let cfg = JoinGroupsTaskConfig {
        account_ids,
        account_tags: Vec::new(),
        targets,
        group_interval,
        group_interval_max,
        account_interval,
        concurrency,
        daily_limit_per_account: req.daily_limit_per_account.min(1000),
        shuffle_targets: req.shuffle_targets,
        auto_mute_archive: req.auto_mute_archive,
    };
    let name = req
        .name
        .as_deref()
        .map(|s| {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("加群任务 {}", chrono::Local::now().format("%H:%M:%S")));

    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::JoinGroups,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "创建批量加群",
        "成功",
        &format!("{name}（预计 {total} 项）"),
        &principal.username,
    );
    Ok(Json(task))
}

#[derive(Debug, Deserialize)]
pub struct StartLeaveReq {
    pub name: Option<String>,
    pub targets: Vec<BroadcastTarget>,
    pub interval: Option<u64>,
    pub interval_max: Option<u64>,
    #[serde(default)]
    pub force_leave_bound: bool,
}

pub async fn start_leave_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<StartLeaveReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.targets.len() > 10_000 {
        return Err(AppError::bad_request("单次批量退群最多支持 10000 个目标。"));
    }
    let mut seen_targets = HashSet::new();
    let targets: Vec<BroadcastTarget> = req
        .targets
        .into_iter()
        .map(|mut t| {
            t.account_id = t.account_id.trim().to_string();
            t.topic_id = None;
            t
        })
        .filter(|t| {
            !t.account_id.is_empty()
                && t.group_id != 0
                && t.group_id != i64::MIN
                && seen_targets.insert((t.account_id.clone(), t.group_id))
        })
        .take(10_000)
        .collect();
    if targets.is_empty() {
        return Err(AppError::bad_request("请选择需要退出的群组。"));
    }
    let mut seen_acc = HashSet::new();
    let target_acc_ids: Vec<String> = targets
        .iter()
        .filter(|t| seen_acc.insert(t.account_id.as_str()))
        .map(|t| t.account_id.clone())
        .collect();
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &target_acc_ids)?;
    let interval = req.interval.unwrap_or(5);
    if !(1..=86400).contains(&interval) {
        return Err(AppError::bad_request("退群间隔必须为 1–86400 秒。"));
    }
    if let Some(mx) = req.interval_max {
        if mx < interval || mx > 86400 {
            return Err(AppError::bad_request("随机间隔上限必须不小于下限且不超过 86400 秒。"));
        }
    }
    let total = targets.len();
    let cfg = LeaveGroupsTaskConfig {
        targets,
        interval,
        interval_max: req.interval_max,
        force_leave_bound: req.force_leave_bound,
    };
    let name = req
        .name
        .as_deref()
        .map(|s| {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("批量退群 {}", chrono::Local::now().format("%H:%M:%S")));

    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::LeaveGroups,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "创建批量退群",
        "成功",
        &format!("{name}（共 {total} 个目标）"),
        &principal.username,
    );
    Ok(Json(task))
}

// ---------- 群组资产库（跨号聚合缓存 + 历史群发成功率 + 标签与备注治理） ----------

fn normalize_group_tags(raw: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in raw {
        let clean: String = t
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(24)
            .collect::<String>()
            .trim()
            .to_string();
        if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
            out.push(clean);
            if out.len() >= 10 {
                break;
            }
        }
    }
    out
}

/// 纯函数执行单个群组资产标签集合变更（支持 `add` / `set` / `remove`，先规范化历史 `#` 前缀与空白再忽略大小写去重）。
pub(crate) fn apply_group_tag_mutation(
    existing: Vec<String>,
    mode: &str,
    tags: &[String],
) -> Vec<String> {
    let incoming = normalize_group_tags(tags);
    let mut next_tags = normalize_group_tags(&existing);
    match mode {
        "set" => incoming,
        "remove" => {
            let rm: HashSet<String> = incoming.iter().map(|t| t.to_ascii_lowercase()).collect();
            next_tags.retain(|t| !rm.contains(&t.to_ascii_lowercase()));
            next_tags
        }
        _ => {
            for t in incoming {
                if !next_tags.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
                    next_tags.push(t);
                    if next_tags.len() >= 10 {
                        break;
                    }
                }
            }
            next_tags
        }
    }
}

/// 跨账号聚合群组资产库：自动遵守当前主体的账号标签隔离范围，统计覆盖号数、发言权限与历史群发成功率。
pub async fn list_group_directory(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    let payload = tokio::task::spawn_blocking(move || -> AppResult<serde_json::Value> {
        let accounts: Vec<crate::models::AccountRecord> = storage
            .list_accounts()?
            .into_iter()
            .filter(|a| principal.allows_account(a))
            .collect();

        // 统计历史群发日志中各群标题的成功/失败次数（最近 5000 条；标签隔离模式下仅聚合受权账号日志，防止跨租户投递遥测泄露）
        let is_scoped = principal.is_account_scoped();
        let allowed_phones: HashSet<String> = accounts
            .iter()
            .map(|a| a.phone.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect();
        let mut delivery_by_title: std::collections::HashMap<String, (usize, usize)> =
            std::collections::HashMap::new();
        if let Ok(logs) = storage.read_logs(5000) {
            for log in logs {
                if is_scoped && !allowed_phones.contains(&log.phone.trim().to_ascii_lowercase()) {
                    continue;
                }
                if let Some(title) = log.op.strip_prefix("群发 · ") {
                    let key = title.trim().to_ascii_lowercase();
                    if key.is_empty() {
                        continue;
                    }
                    let stat = delivery_by_title.entry(key).or_insert((0, 0));
                    if log.state == "成功" {
                        stat.0 += 1;
                    } else if log.state == "失败" {
                        stat.1 += 1;
                    }
                }
            }
        }

        let ann_map: std::collections::HashMap<i64, crate::models::GroupAnnotation> = storage
            .list_group_annotations()?
            .into_iter()
            .map(|a| (a.group_id, a))
            .collect();
        let write_blocks = storage.get_engage_write_blocks();

        let mut by_gid: std::collections::HashMap<i64, crate::models::GroupDirectoryEntry> =
            std::collections::HashMap::new();
        for acc in &accounts {
            let Some((_fetched_at, _complete, _note, groups)) =
                storage.get_joined_groups_cache(&acc.id)?
            else {
                continue;
            };
            for g in groups {
                let wb_reason = write_blocks
                    .get(&(acc.id.clone(), g.id))
                    .map(|(_, r)| r.clone())
                    .unwrap_or_default();
                let effective_can_post = g.can_post && wb_reason.is_empty();
                let cov = crate::models::GroupCoverageAccount {
                    account_id: acc.id.clone(),
                    account_label: acc.display_label(),
                    phone: acc.phone.clone(),
                    status: acc.status.clone(),
                    can_post: effective_can_post,
                    is_creator: g.is_creator,
                    access_hash: g.access_hash,
                    write_blocked_reason: wb_reason,
                };
                by_gid
                    .entry(g.id)
                    .and_modify(|e| {
                        if !e.covered_accounts.iter().any(|c| c.account_id == cov.account_id) {
                            e.covered_accounts.push(cov.clone());
                        }
                        if effective_can_post {
                            e.can_post_any = true;
                        }
                        if g.is_forum {
                            e.is_forum = true;
                        }
                        if e.participants_count.unwrap_or(0) < g.participants_count.unwrap_or(0) {
                            e.participants_count = g.participants_count;
                        }
                        if e.username.is_empty() && !g.username.is_empty() {
                            e.username = g.username.clone();
                        }
                        if e.link.is_empty() && !g.link.is_empty() {
                            e.link = g.link.clone();
                        }
                    })
                    .or_insert_with(|| {
                        let (ok_n, fail_n) = delivery_by_title
                            .get(&g.title.trim().to_ascii_lowercase())
                            .copied()
                            .unwrap_or((0, 0));
                        let total_n = ok_n + fail_n;
                        let rate = if total_n > 0 {
                            Some(((ok_n as f64) * 1000.0 / (total_n as f64)).round() / 10.0)
                        } else {
                            None
                        };
                        let ann = ann_map.get(&g.id);
                        crate::models::GroupDirectoryEntry {
                            group_id: g.id,
                            peer_kind: g.peer_kind.clone(),
                            title: g.title.clone(),
                            username: g.username.clone(),
                            link: g.link.clone(),
                            group_type: g.group_type.clone(),
                            participants_count: g.participants_count,
                            is_broadcast: g.is_broadcast,
                            is_forum: g.is_forum,
                            can_post_any: effective_can_post,
                            covered_accounts: vec![cov],
                            sent_ok: ok_n,
                            sent_fail: fail_n,
                            success_rate_pct: rate,
                            tags: ann.map(|a| a.tags.clone()).unwrap_or_default(),
                            note: ann.map(|a| a.note.clone()).unwrap_or_default(),
                        }
                    });
            }
        }

        let mut entries: Vec<crate::models::GroupDirectoryEntry> = by_gid.into_values().collect();
        entries.sort_by(|a, b| {
            b.covered_accounts
                .len()
                .cmp(&a.covered_accounts.len())
                .then_with(|| {
                    b.participants_count
                        .unwrap_or(0)
                        .cmp(&a.participants_count.unwrap_or(0))
                })
                .then_with(|| a.title.cmp(&b.title))
        });

        let total_groups = entries.len();
        let postable_groups = entries.iter().filter(|e| e.can_post_any).count();
        let overlapping_groups = entries
            .iter()
            .filter(|e| e.covered_accounts.len() >= 2)
            .count();
        let low_health_groups = entries
            .iter()
            .filter(|e| e.sent_ok + e.sent_fail >= 2 && e.success_rate_pct.unwrap_or(100.0) < 60.0)
            .count();
        let tagged_groups = entries.iter().filter(|e| !e.tags.is_empty()).count();
        let write_blocked_groups = entries
            .iter()
            .filter(|e| {
                e.covered_accounts
                    .iter()
                    .any(|c| !c.write_blocked_reason.is_empty())
            })
            .count();

        Ok(json!({
            "entries": entries,
            "summary": {
                "total_groups": total_groups,
                "postable_groups": postable_groups,
                "overlapping_groups": overlapping_groups,
                "low_health_groups": low_health_groups,
                "tagged_groups": tagged_groups,
                "write_blocked_groups": write_blocked_groups,
            }
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("聚合群组资产库线程异常: {e}")))??;

    Ok(Json(payload))
}

#[derive(Debug, Deserialize)]
pub struct ClearGroupWriteBlocksReq {
    pub group_id: i64,
    /// 可选：仅解除指定账号在该群的禁言/拒发跳过标记；留空则解除当前操作员权限范围内该群的全部账号标记。
    #[serde(default)]
    pub account_id: String,
}

/// 解除群组资产库中指定群组（单号或全部受权账号）的近 7 日禁言/拒发跳过记录。
pub async fn clear_group_write_blocks_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ClearGroupWriteBlocksReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.group_id == 0 || req.group_id == i64::MIN {
        return Err(AppError::bad_request("无效的群组 ID"));
    }
    let single_aid = req.account_id.trim().to_string();
    let allowed_aids: Option<HashSet<String>> = if principal.is_account_scoped() {
        Some(
            state
                .storage
                .list_accounts()?
                .into_iter()
                .filter(|a| principal.allows_account(a))
                .map(|a| a.id)
                .collect(),
        )
    } else {
        None
    };

    let pairs: Vec<(String, i64)> = if !single_aid.is_empty() {
        if let Some(ref allowed) = allowed_aids {
            if !allowed.contains(&single_aid) {
                return Err(AppError::forbidden(format!(
                    "账号标签隔离模式下无权解除未授权账号 ({single_aid}) 的禁言跳过标记"
                )));
            }
        }
        vec![(single_aid.clone(), req.group_id)]
    } else {
        let all_for_group: Vec<(String, i64)> = state
            .storage
            .get_engage_write_blocks()
            .into_keys()
            .filter(|(_, gid)| *gid == req.group_id)
            .collect();
        if let Some(ref allowed) = allowed_aids {
            let scoped: Vec<(String, i64)> = all_for_group
                .iter()
                .filter(|(aid, _)| allowed.contains(aid))
                .cloned()
                .collect();
            if scoped.is_empty() && !all_for_group.is_empty() {
                return Err(AppError::forbidden(format!(
                    "账号标签隔离模式下无权解除群组 ({}) 下未授权账号的禁言跳过标记",
                    req.group_id
                )));
            }
            scoped
        } else {
            all_for_group
        }
    };

    let cleared = state.storage.clear_engage_write_blocks(&pairs)?;
    state.tasks.append_audit_log(
        if single_aid.is_empty() { "-" } else { &single_aid },
        "解除群组禁言跳过标记",
        "成功",
        &format!(
            "群组 {} · 目标={} · 已清除 {} 条记录",
            req.group_id,
            if single_aid.is_empty() { "全部受权账号" } else { &single_aid },
            cleared
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "group_id": req.group_id,
        "account_id": single_aid,
        "cleared": cleared,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SaveGroupMetaReq {
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub note: String,
}

/// 校验标签隔离主体是否拥有修改指定群组资产标注的权限（仅允许修改受权账号已加入的群组）。
pub fn ensure_scoped_group_ids_access(
    storage: &crate::storage::Storage,
    principal: &AuthPrincipal,
    group_ids: &[i64],
) -> AppResult<()> {
    if !principal.is_account_scoped() {
        return Ok(());
    }
    let mut allowed_gids: HashSet<i64> = HashSet::new();
    for acc in storage.list_accounts()? {
        if !principal.allows_account(&acc) {
            continue;
        }
        if let Some((_, _, _, groups)) = storage.get_joined_groups_cache(&acc.id)? {
            for g in groups {
                allowed_gids.insert(g.id);
            }
        }
    }
    for &gid in group_ids {
        if !allowed_gids.contains(&gid) {
            return Err(AppError::forbidden(format!(
                "账号标签隔离模式下无权修改未授权群组 ({gid}) 的资产标注"
            )));
        }
    }
    Ok(())
}

/// 更新群组资产库中指定群组的标签与备注。
pub async fn save_group_meta(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(group_id): Path<i64>,
    Json(req): Json<SaveGroupMetaReq>,
) -> AppResult<Json<crate::models::GroupAnnotation>> {
    if group_id == 0 || group_id == i64::MIN {
        return Err(AppError::bad_request("无效的群组 ID"));
    }
    if req.tags.len() > 100 {
        return Err(AppError::bad_request("单次提交群组标签数量不能超过 100 个"));
    }
    let clean_tags = normalize_group_tags(&req.tags);
    if !req.tags.is_empty() && clean_tags.is_empty() {
        return Err(AppError::bad_request(
            "群组标签无效（请勿仅包含空白、控制字符或 # 符号；如需清空全部标签请传空数组 []）",
        ));
    }
    ensure_scoped_group_ids_access(&state.storage, &principal, &[group_id])?;
    let ann = crate::models::GroupAnnotation {
        group_id,
        tags: clean_tags,
        note: req
            .note
            .trim()
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(200)
            .collect::<String>()
            .trim()
            .to_string(),
        updated_at: crate::storage::now_str(),
    };
    state.storage.upsert_group_annotation(&ann)?;
    state.tasks.append_audit_log(
        "-",
        "更新群组标注",
        "成功",
        &format!(
            "群组 {group_id} · 标签={}",
            if ann.tags.is_empty() {
                "无".to_string()
            } else {
                ann.tags.join(",")
            }
        ),
        &principal.username,
    );
    Ok(Json(ann))
}

#[derive(Debug, Deserialize)]
pub struct BatchGroupTagsReq {
    pub group_ids: Vec<i64>,
    /// `"add"` | `"set"` | `"remove"`
    #[serde(default = "default_batch_add")]
    pub mode: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

fn default_batch_add() -> String {
    "add".to_string()
}

/// 批量为多个群组追加、覆盖或移除资产标签（单次上限 5000 个群组，异步卸载至阻塞线程池避免锁表阻塞 Tokio）。
pub async fn batch_update_group_tags(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchGroupTagsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.group_ids.len() > 5_000 {
        return Err(AppError::bad_request("单次批量打标最多支持 5000 个群组"));
    }
    if req.tags.len() > 100 {
        return Err(AppError::bad_request("单次提交群组标签数量不能超过 100 个"));
    }
    let mut seen_gids = HashSet::new();
    let group_ids: Vec<i64> = req
        .group_ids
        .into_iter()
        .filter(|&gid| gid != 0 && gid != i64::MIN && seen_gids.insert(gid))
        .collect();
    if group_ids.is_empty() {
        return Err(AppError::bad_request("请先勾选需要打标的有效群组"));
    }
    let mode = match req.mode.trim().to_ascii_lowercase().as_str() {
        "" | "add" => "add".to_string(),
        "set" => "set".to_string(),
        "remove" => "remove".to_string(),
        _ => {
            return Err(AppError::bad_request(
                "不支持的批量打标模式，请使用 add / set / remove",
            ));
        }
    };
    let clean_tags = normalize_group_tags(&req.tags);
    if (mode == "add" || mode == "remove") && clean_tags.is_empty() {
        return Err(AppError::bad_request(
            "请至少输入一个需要追加或移除的群组标签（若要清空全部标签，请使用覆写模式 set）",
        ));
    }
    if mode == "set" && !req.tags.is_empty() && clean_tags.is_empty() {
        return Err(AppError::bad_request(
            "群组标签无效（请勿仅包含空白、控制字符或 # 符号；若要清空全部标签请使用覆写模式 set 并传空数组 []）",
        ));
    }
    let storage = state.storage.clone();
    let principal_for_blocking = principal.clone();
    let mode_for_blocking = mode.clone();
    let clean_tags_for_blocking = clean_tags.clone();

    let updated = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        ensure_scoped_group_ids_access(&storage, &principal_for_blocking, &group_ids)?;
        let now = crate::storage::now_str();
        storage.update_group_annotations_batch(|list| {
            let mut idx_by_gid: std::collections::HashMap<i64, usize> = list
                .iter()
                .enumerate()
                .map(|(i, a)| (a.group_id, i))
                .collect();
            let mut updated = 0usize;
            for gid in group_ids {
                if let Some(&pos) = idx_by_gid.get(&gid) {
                    let prev_tags = list[pos].tags.clone();
                    let next_tags = apply_group_tag_mutation(
                        prev_tags.clone(),
                        &mode_for_blocking,
                        &clean_tags_for_blocking,
                    );
                    if next_tags != prev_tags {
                        list[pos].tags = next_tags;
                        list[pos].updated_at = now.clone();
                        updated += 1;
                    }
                } else {
                    let next_tags = apply_group_tag_mutation(
                        Vec::new(),
                        &mode_for_blocking,
                        &clean_tags_for_blocking,
                    );
                    if !next_tags.is_empty() {
                        idx_by_gid.insert(gid, list.len());
                        list.push(crate::models::GroupAnnotation {
                            group_id: gid,
                            tags: next_tags,
                            note: String::new(),
                            updated_at: now.clone(),
                        });
                        updated += 1;
                    }
                }
            }
            updated
        })
    })
    .await
    .map_err(|e| AppError::internal(format!("批量更新群组标签线程异常: {e}")))??;

    if updated > 0 {
        let mode_label = match mode.as_str() {
            "set" => "覆写",
            "remove" => "移除",
            _ => "追加",
        };
        state.tasks.append_audit_log(
            "-",
            "批量更新群组标签",
            "成功",
            &format!(
                "{mode_label} {updated} 个群组 · 标签={}",
                if clean_tags.is_empty() {
                    "清空".to_string()
                } else {
                    clean_tags.join(",")
                }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({ "updated": updated })))
}

fn normalize_single_group_tag(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(24)
        .collect::<String>()
        .trim()
        .to_string()
}

/// 纯函数：对单个群组的标签数组执行全库改名/合并（`to_tag = Some(new)`）或移除（`to_tag = None`），
/// 保持原有顺序、清洗 `#` 前缀并忽略大小写去重（上限 10 个）；仅当实际产生变化时返回 `Some(next)`。
pub(crate) fn rewrite_group_tag_list(
    tags: &[String],
    from_norm: &str,
    to_tag: Option<&str>,
) -> Option<Vec<String>> {
    if from_norm.is_empty() {
        return None;
    }
    let mut matched = false;
    let mut rebuilt: Vec<String> = Vec::with_capacity(tags.len());
    for raw in tags {
        let cleaned = normalize_single_group_tag(raw);
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.eq_ignore_ascii_case(from_norm) {
            matched = true;
            if let Some(target) = to_tag {
                if !rebuilt.iter().any(|x| x.eq_ignore_ascii_case(target)) && rebuilt.len() < 10 {
                    rebuilt.push(target.to_string());
                }
            }
        } else if !rebuilt.iter().any(|x| x.eq_ignore_ascii_case(&cleaned)) && rebuilt.len() < 10 {
            rebuilt.push(cleaned);
        }
    }
    if !matched || rebuilt == tags {
        return None;
    }
    Some(rebuilt)
}

#[derive(Debug, Deserialize)]
pub struct ManageGroupTagReq {
    /// `"rename"`（改名或合并到已有标签）| `"delete"`（全库移除）
    pub action: String,
    pub from_tag: String,
    #[serde(default)]
    pub to_tag: String,
}

/// 群组资产库全局标签治理：一键跨页重命名、合并重复群标签或移除过期群标签（自动遵守账号标签隔离范围）。
pub async fn manage_group_tag(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ManageGroupTagReq>,
) -> AppResult<Json<serde_json::Value>> {
    let action = match req.action.trim().to_ascii_lowercase().as_str() {
        "rename" | "merge" => "rename".to_string(),
        "delete" | "remove" => "delete".to_string(),
        _ => {
            return Err(AppError::bad_request(
                "不支持的群组标签治理操作，请使用 rename 或 delete",
            ));
        }
    };
    let from_clean = normalize_single_group_tag(&req.from_tag);
    if from_clean.is_empty() {
        return Err(AppError::bad_request("请指定要操作的原群组标签"));
    }
    let to_clean = if action == "rename" {
        let t = normalize_single_group_tag(&req.to_tag);
        if t.is_empty() {
            return Err(AppError::bad_request("请输入改名或合并后的目标群组标签"));
        }
        if t == from_clean {
            return Err(AppError::bad_request("目标标签与原标签完全相同，无需修改"));
        }
        t
    } else {
        String::new()
    };

    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let action_b = action.clone();
    let from_b = from_clean.clone();
    let to_b = to_clean.clone();

    let updated_groups = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let allowed_gids: Option<HashSet<i64>> = if principal_b.is_account_scoped() {
            let mut set = HashSet::new();
            for acc in storage.list_accounts()? {
                if !principal_b.allows_account(&acc) {
                    continue;
                }
                if let Some((_, _, _, groups)) = storage.get_joined_groups_cache(&acc.id)? {
                    for g in groups {
                        set.insert(g.id);
                    }
                }
            }
            Some(set)
        } else {
            None
        };

        let to_opt = if action_b == "rename" {
            Some(to_b.as_str())
        } else {
            None
        };
        let now = crate::storage::now_str();
        storage.update_group_annotations_batch(|list| {
            let mut updated = 0usize;
            for ann in list.iter_mut() {
                if let Some(ref allow) = allowed_gids {
                    if !allow.contains(&ann.group_id) {
                        continue;
                    }
                }
                if let Some(next_tags) = rewrite_group_tag_list(&ann.tags, &from_b, to_opt) {
                    ann.tags = next_tags;
                    ann.updated_at = now.clone();
                    updated += 1;
                }
            }
            updated
        })
    })
    .await
    .map_err(|e| AppError::internal(format!("群组标签治理线程异常: {e}")))??;

    if updated_groups > 0 {
        let (op_label, detail) = if action == "rename" {
            (
                "全局群组标签改名/合并",
                format!("#{from_clean} → #{to_clean}，影响 {updated_groups} 个群组"),
            )
        } else {
            (
                "全局移除群组标签",
                format!("已从 {updated_groups} 个群组移除标签 #{from_clean}"),
            )
        };
        state.tasks.append_audit_log(
            "-",
            op_label,
            "成功",
            &detail,
            &principal.username,
        );
    }

    Ok(Json(json!({
        "action": action,
        "from_tag": from_clean,
        "to_tag": to_clean,
        "updated_groups": updated_groups,
    })))
}

/// 统一解析目标群组的 `PeerRef`：优先使用请求或缓存中的 `(group_id, access_hash)`，缺失时回退拉取对话表；
/// 若对话表拉取命中登录失效或账号冻结，自动逐出连接池坏会话并回写账号运行状态，避免僵尸会话残留。
async fn resolve_group_peer_with_lease(
    state: &AppState,
    account_id: &str,
    group_id: i64,
    resolved_ah: Option<i64>,
    lease: &crate::telegram::history_ops::AccountSessionLease,
    missing_msg: &str,
) -> AppResult<grammers_session::types::PeerRef> {
    if let Some(p) = crate::telegram::group_ops::peer_ref_from_parts(group_id, resolved_ah) {
        return Ok(p);
    }
    match crate::telegram::group_ops::load_dialog_map(lease.client(), &state.shutdown_cancel).await
    {
        Ok(dmap) => dmap
            .get(&group_id)
            .map(|(_, p)| *p)
            .ok_or_else(|| AppError::not_found(missing_msg)),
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(account_id, &msg);
            Err(e)
        }
    }
}

/// 将新建群组/频道增量合并入账号本地已加群缓存：
/// 仅当原有缓存已是完整列表（`complete == true`）时才继续保持 `complete = true`；
/// 若该账号此前从未同步或仅有不完整缓存，严格保留 `complete = false`，绝不将仅含 1 个新建群的缓存伪标为完整缓存导致漏群。
pub(crate) fn merge_created_group_into_cache(
    storage: &crate::storage::Storage,
    account_id: &str,
    group: &crate::models::JoinedGroupInfo,
) -> AppResult<bool> {
    let existing_opt = storage.get_joined_groups_cache(account_id)?;
    let (was_complete, mut merged) = match existing_opt {
        Some((_, complete, _, list)) => (complete, list),
        None => (false, Vec::new()),
    };
    merged.retain(|g| g.id != group.id);
    merged.insert(0, group.clone());
    let note = if was_complete {
        "已含新建群组"
    } else {
        "已含新建群组（待完整同步）"
    };
    storage.save_joined_groups(account_id, was_complete, note, &merged)?;
    Ok(was_complete)
}

/// 在线切换超级群话题模式（`forum`）成功后，跨全部账号同步刷新本地 `joined_groups_cache` 中的 `is_forum` 标志，
/// 使群发/自动回复/频道搬运立即感知话题选择器状态，无需重新全量拉取对话列表。
pub(crate) fn sync_group_forum_flag_across_account_caches(
    storage: &crate::storage::Storage,
    group_id: i64,
    is_forum: bool,
) -> usize {
    if !is_valid_group_id(group_id) {
        return 0;
    }
    let mut updated_caches = 0usize;
    if let Ok(accounts) = storage.list_accounts() {
        for acc in accounts {
            if let Ok(Some((_, complete, note, mut groups))) =
                storage.get_joined_groups_cache(&acc.id)
            {
                let mut changed = false;
                for g in &mut groups {
                    if g.id == group_id && g.is_forum != is_forum {
                        g.is_forum = is_forum;
                        changed = true;
                    }
                }
                if changed
                    && storage
                        .save_joined_groups(&acc.id, complete, &note, &groups)
                        .is_ok()
                {
                    updated_caches += 1;
                }
            }
        }
    }
    updated_caches
}

#[derive(Debug, Deserialize)]
pub struct ForumTopicsQuery {
    pub access_hash: Option<String>,
    pub q: Option<String>,
    pub limit: Option<i32>,
}

/// 实时拉取指定账号已加入的话题超级群（Forum Supergroup）子话题列表，供群发/频道搬运可视化选择 `topic_id`。
pub async fn list_forum_topics(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Query(q): Query<ForumTopicsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法读取群组子话题",
        ));
    }

    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&q.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }

    let lease = match state
        .history_pool
        .acquire_task_session(&acc, &settings)
        .await
    {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };

    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;

    let limit = q.limit.unwrap_or(100).clamp(1, 100);
    let (is_forum, topics) = match crate::telegram::group_ops::fetch_forum_topics(
        lease.client(),
        peer_ref,
        q.q.as_deref(),
        limit,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(res) => res,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };

    Ok(Json(json!({
        "account_id": acc.id,
        "group_id": group_id,
        "is_forum": is_forum,
        "topics": topics,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ExportGroupInviteReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub title: String,
    /// 过期小时数（0 或 None 表示永不过期，上限 8760 小时 = 1 年）
    #[serde(default)]
    pub expire_hours: Option<u32>,
    /// 最大使用人数（0 或 None 表示不限人数，上限 99999）
    #[serde(default)]
    pub usage_limit: Option<i32>,
    /// 是否需要管理员审批入群（Telegram 限制开启审批时不可同时设置人数上限）
    #[serde(default)]
    pub request_needed: bool,
    /// Telegram Stars 包月订阅收费金额（0 或 None 为免费；1~10000 仅频道支持，周期固定 30 天 = 2592000 秒，不可与审批/人数上限同开）
    #[serde(default)]
    pub subscription_stars: Option<i64>,
}

/// 校验并构造频道 Telegram Stars 包月订阅邀请定价（30 天 = 2592000 秒，1 ~ 10000 Stars）。
pub(crate) fn validate_group_invite_subscription_stars(
    stars: Option<i64>,
    request_needed: bool,
    usage_limit: Option<i32>,
) -> AppResult<Option<grammers_tl_types::enums::StarsSubscriptionPricing>> {
    let Some(amount) = stars.filter(|&v| v != 0) else {
        return Ok(None);
    };
    if !(1..=10_000).contains(&amount) {
        return Err(AppError::bad_request(
            "Telegram Stars 包月订阅定价需在 1 ~ 10000 Stars 之间",
        ));
    }
    if request_needed {
        return Err(AppError::bad_request(
            "Telegram 规则限制：频道 Stars 付费订阅邀请链接不可同时开启「需管理员审批」",
        ));
    }
    if usage_limit.filter(|&n| n > 0).is_some() {
        return Err(AppError::bad_request(
            "Telegram 规则限制：频道 Stars 付费订阅邀请链接不可同时指定人数上限",
        ));
    }
    Ok(Some(
        grammers_tl_types::enums::StarsSubscriptionPricing::Pricing(
            grammers_tl_types::types::StarsSubscriptionPricing {
                period: 2_592_000,
                amount,
            },
        ),
    ))
}

/// 校验并转换邀请链接过期时间与使用上限参数。
pub(crate) fn validate_group_invite_params(
    title: &str,
    expire_hours: Option<u32>,
    usage_limit: Option<i32>,
    request_needed: bool,
    now_ts: i64,
) -> AppResult<(Option<i32>, Option<i32>)> {
    let trimmed_title = title.trim();
    if trimmed_title.chars().any(char::is_control) {
        return Err(AppError::bad_request("邀请链接备注名称不能包含换行或控制字符"));
    }
    if trimmed_title.chars().count() > 32 {
        return Err(AppError::bad_request("邀请链接备注名称不能超过 32 字符"));
    }
    let expire_date = match expire_hours.filter(|&h| h > 0) {
        Some(h) if h > 8_760 => {
            return Err(AppError::bad_request("邀请链接有效期不能超过 8760 小时（365 天）"));
        }
        Some(h) => {
            let ts = now_ts.saturating_add(i64::from(h) * 3600);
            Some(i32::try_from(ts).unwrap_or(i32::MAX))
        }
        None => None,
    };
    let clean_limit = match usage_limit.filter(|&n| n != 0) {
        Some(n) if !(1..=99_999).contains(&n) => {
            return Err(AppError::bad_request("邀请链接人数上限需在 1 ~ 99999 之间"));
        }
        Some(n) => Some(n),
        None => None,
    };
    if request_needed && clean_limit.is_some() {
        return Err(AppError::bad_request(
            "Telegram 规则限制：开启「需管理员审批」时不能同时指定人数上限",
        ));
    }
    Ok((expire_date, clean_limit))
}

/// 为指定群组/频道生成新的 Telegram 私有邀请链接（`messages.exportChatInvite`），并写入审计日志。
pub async fn export_group_invite_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<ExportGroupInviteReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let now_ts = chrono::Utc::now().timestamp();
    let (expire_date, usage_limit) = validate_group_invite_params(
        &req.title,
        req.expire_hours,
        req.usage_limit,
        req.request_needed,
        now_ts,
    )?;
    let subscription_pricing = validate_group_invite_subscription_stars(
        req.subscription_stars,
        req.request_needed,
        usage_limit,
    )?;
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法生成群组邀请链接",
        ));
    }

    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }

    let lease = match state
        .history_pool
        .acquire_task_session(&acc, &settings)
        .await
    {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };

    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;

    let invite = match crate::telegram::group_ops::export_group_invite_link(
        lease.client(),
        peer_ref,
        Some(&req.title),
        expire_date,
        usage_limit,
        req.request_needed,
        subscription_pricing,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(inv) => inv,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };

    let price_note = invite
        .subscription_stars
        .map(|s| format!(" · ⭐ {s} Stars/月"))
        .unwrap_or_default();
    state.tasks.append_audit_log(
        &acc.phone,
        "生成群组邀请链接",
        "成功",
        &format!("群组 {group_id} · {}{price_note}", invite.link),
        &principal.username,
    );
    Ok(Json(json!({
        "account_id": acc.id,
        "group_id": group_id,
        "invite": invite,
    })))
}

#[derive(Debug, Deserialize)]
pub struct CreateGroupReq {
    /// `"supergroup"` | `"forum"` | `"channel"`
    #[serde(default = "default_create_group_kind")]
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub about: String,
    #[serde(default)]
    pub username: String,
}

fn default_create_group_kind() -> String {
    "supergroup".to_string()
}

/// 校验原生建群/建频道参数（类型、标题 1–128 字、简介 ≤255 字、可选公开 `@username` 规范）。
pub(crate) fn validate_create_group_params(
    kind: &str,
    title: &str,
    about: &str,
    username: &str,
) -> AppResult<(String, String, String, Option<String>)> {
    let norm_kind = kind.trim().to_ascii_lowercase();
    if !matches!(norm_kind.as_str(), "supergroup" | "forum" | "channel") {
        return Err(AppError::bad_request(
            "不支持的创建类型，仅支持 supergroup（超级群）/ forum（话题群）/ channel（广播频道）",
        ));
    }
    if title.chars().any(char::is_control) {
        return Err(AppError::bad_request("群组或频道名称不能包含换行或控制字符"));
    }
    let clean_title = title.trim();
    if clean_title.is_empty() {
        return Err(AppError::bad_request("请填写群组或频道名称"));
    }
    if clean_title.chars().count() > 128 {
        return Err(AppError::bad_request("群组或频道名称不能超过 128 字符"));
    }
    if about
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\r')
    {
        return Err(AppError::bad_request("群组或频道简介不能包含非法控制字符"));
    }
    let clean_about = about.trim();
    if clean_about.chars().count() > 255 {
        return Err(AppError::bad_request("群组或频道简介不能超过 255 字符"));
    }
    let raw_uname = username.trim().trim_start_matches('@').trim();
    let clean_uname = if raw_uname.is_empty() {
        None
    } else {
        if !crate::api::profile::is_valid_telegram_username(raw_uname)
            || crate::tasks::workers::is_telegram_reserved_path_segment(raw_uname)
        {
            return Err(AppError::bad_request(
                "公开用户名格式无效或属于 Telegram 官方保留路径：需为 5–32 位字母/数字/下划线，以字母开头、不能以下划线结尾且不含连续 __",
            ));
        }
        Some(raw_uname.to_string())
    };
    Ok((
        norm_kind,
        clean_title.to_string(),
        clean_about.to_string(),
        clean_uname,
    ))
}

/// 使用指定账号原生创建 Telegram 超级群组、话题群或广播频道，创建后即时写入该号已加群缓存以便立即在资产库/群发中使用。
pub async fn create_group_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<CreateGroupReq>,
) -> AppResult<Json<serde_json::Value>> {
    let (norm_kind, clean_title, clean_about, clean_uname) =
        validate_create_group_params(&req.kind, &req.title, &req.about, &req.username)?;
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法创建群组或频道",
        ));
    }

    let settings = state.storage.get_settings()?;
    let lease = match state
        .history_pool
        .acquire_task_session(&acc, &settings)
        .await
    {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };

    let (group, username_warning) = match crate::telegram::group_ops::create_telegram_group_or_channel(
        lease.client(),
        &norm_kind,
        &clean_title,
        &clean_about,
        clean_uname.as_deref(),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(r) => r,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };

    // 立即增量写入该账号的已加群缓存（严格保持原有 complete 标志，避免未同步账号被误标为完整缓存）
    let _ = merge_created_group_into_cache(&state.storage, &acc.id, &group);

    state.tasks.append_audit_log(
        &acc.phone,
        "新建群组/频道",
        "成功",
        &format!(
            "[{}] {} (ID {}){}",
            norm_kind,
            group.title,
            group.id,
            if group.username.is_empty() {
                String::new()
            } else {
                format!(" @{}", group.username)
            }
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "account_id": acc.id,
        "group": group,
        "username_warning": username_warning,
    })))
}

#[derive(Debug, Deserialize)]
pub struct CreateForumTopicReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    pub title: String,
    #[serde(default)]
    pub icon_color: Option<i32>,
}

/// 在已开启话题功能的话题超级群中原生新建一个子话题（`messages.createForumTopic`）。
pub async fn create_forum_topic_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<CreateForumTopicReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let clean_title = req.title.trim();
    if clean_title.is_empty() {
        return Err(AppError::bad_request("请填写新建子话题名称"));
    }
    if clean_title.chars().any(char::is_control) {
        return Err(AppError::bad_request("子话题名称不能包含换行或控制字符"));
    }
    if clean_title.chars().count() > 128 {
        return Err(AppError::bad_request("子话题名称不能超过 128 字符"));
    }
    if let Some(color) = req.icon_color {
        if !(0..=0xFF_FFFF).contains(&color) {
            return Err(AppError::bad_request("子话题图标颜色值无效（需为 0 ~ 0xFFFFFF 的 RGB 数值）"));
        }
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法创建子话题",
        ));
    }

    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }

    let lease = match state
        .history_pool
        .acquire_task_session(&acc, &settings)
        .await
    {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };

    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;

    let topic = match crate::telegram::group_ops::create_forum_topic(
        lease.client(),
        peer_ref,
        clean_title,
        req.icon_color,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(t) => t,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };

    state.tasks.append_audit_log(
        &acc.phone,
        "新建话题群子话题",
        "成功",
        &format!("群组 {group_id} · #{} {}", topic.id, topic.title),
        &principal.username,
    );
    Ok(Json(json!({
        "account_id": acc.id,
        "group_id": group_id,
        "topic": topic,
    })))
}

#[derive(Debug, Deserialize)]
pub struct EditForumTopicReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub closed: Option<bool>,
}

/// 编辑话题超级群子话题（重命名或关闭/重新开放）。
pub async fn edit_forum_topic_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id, topic_id)): Path<(String, i64, i32)>,
    Json(req): Json<EditForumTopicReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) || topic_id <= 0 {
        return Err(AppError::bad_request("缺少有效的群组 ID 或子话题 ID"));
    }
    let clean_title = match req.title.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(AppError::bad_request("子话题名称不能为空"));
            }
            if trimmed.chars().any(char::is_control) {
                return Err(AppError::bad_request("子话题名称不能包含换行或控制字符"));
            }
            if trimmed.chars().count() > 128 {
                return Err(AppError::bad_request("子话题名称不能超过 128 字符"));
            }
            Some(trimmed)
        }
        None => None,
    };
    if clean_title.is_none() && req.closed.is_none() {
        return Err(AppError::bad_request("请至少指定新的子话题名称或关闭/重开状态"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法编辑子话题"));
    }

    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }

    let lease = match state
        .history_pool
        .acquire_task_session(&acc, &settings)
        .await
    {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;

    if let Err(e) = crate::telegram::group_ops::edit_forum_topic(
        lease.client(),
        peer_ref,
        topic_id,
        clean_title,
        req.closed,
        &state.shutdown_cancel,
    )
    .await
    {
        let msg = e.to_string();
        if matches!(
            crate::tasks::classify_runtime_issue_from_note(&msg),
            Some(
                crate::tasks::AccountRuntimeIssue::AuthInvalid
                    | crate::tasks::AccountRuntimeIssue::Frozen
            )
        ) {
            lease.invalidate().await;
        }
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &msg);
        return Err(e);
    }

    state.tasks.append_audit_log(
        &acc.phone,
        "更新话题群子话题",
        "成功",
        &format!(
            "群组 {group_id} · 话题 #{topic_id}{}{}",
            clean_title.map(|t| format!(" 改名={t}")).unwrap_or_default(),
            req.closed
                .map(|c| if c { " 状态=已关闭" } else { " 状态=已重开" })
                .unwrap_or_default()
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "topic_id": topic_id,
        "title": clean_title,
        "closed": req.closed,
    })))
}

#[derive(Debug, Deserialize)]
pub struct EditGroupInfoReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub about: Option<String>,
    /// 超级群慢速模式（Telegram 官方仅支持 0 / 10 / 30 / 60 / 300 / 900 / 3600 秒）
    #[serde(default)]
    pub slowmode_seconds: Option<i32>,
    /// 可选公开 `@username`（空字符串表示取消公开链接转为私有群/频道）
    #[serde(default)]
    pub username: Option<String>,
}

/// 校验群组/频道公开 `@username` 变更参数（`None` 不修改，`Some("")` 转为私有，否则需 5–32 位字母数字下划线且字母开头）。
pub(crate) fn validate_optional_group_username(raw: Option<&str>) -> AppResult<Option<String>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let clean = val.trim().trim_start_matches('@').trim();
    if clean.is_empty() {
        return Ok(Some(String::new()));
    }
    let valid = clean.len() >= 5
        && clean.len() <= 32
        && clean.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !clean.ends_with('_')
        && !clean.contains("__")
        && !crate::tasks::workers::is_telegram_reserved_path_segment(clean);
    if !valid {
        return Err(AppError::bad_request(
            "公开用户名需为 5–32 位字母/数字/下划线，以字母开头、不能含连续或结尾下划线且不可使用系统保留词（留空可转为私有）",
        ));
    }
    Ok(Some(clean.to_string()))
}

/// 校验修改群组/频道资料及慢速模式参数。
pub(crate) fn validate_edit_group_info_params(
    title: Option<&str>,
    about: Option<&str>,
    slowmode_seconds: Option<i32>,
) -> AppResult<(Option<String>, Option<String>, Option<i32>)> {
    let clean_title = match title {
        Some(t) => {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                return Err(AppError::bad_request("群组/频道名称不能为空"));
            }
            if trimmed.chars().any(char::is_control) {
                return Err(AppError::bad_request("群组/频道名称不能包含换行或控制字符"));
            }
            if trimmed.chars().count() > 128 {
                return Err(AppError::bad_request("群组/频道名称不能超过 128 字符"));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let clean_about = match about {
        Some(a) => {
            let trimmed = a.trim();
            if trimmed
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\r')
            {
                return Err(AppError::bad_request("群组/频道简介不能包含非法控制字符"));
            }
            if trimmed.chars().count() > 255 {
                return Err(AppError::bad_request("群组/频道简介不能超过 255 字符"));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    if let Some(secs) = slowmode_seconds {
        if !matches!(secs, 0 | 10 | 30 | 60 | 300 | 900 | 3600) {
            return Err(AppError::bad_request(
                "Telegram 慢速模式仅支持 0（关闭）/ 10 / 30 / 60 / 300 / 900 / 3600 秒",
            ));
        }
    }
    if clean_title.is_none() && clean_about.is_none() && slowmode_seconds.is_none() {
        return Err(AppError::bad_request("请至少修改名称、简介或慢速模式中的一项"));
    }
    Ok((clean_title, clean_about, slowmode_seconds))
}

/// 群组/频道成功改名或变更公开 `@username` 后，跨全部账号同步刷新本地 `joined_groups_cache`、
/// 群发目标组预设（`TargetPreset`）及频道搬运预设（`RelayPreset`）中的群标题/链接，避免多号资产库回显旧名称。
pub(crate) fn sync_group_metadata_across_account_caches(
    storage: &crate::storage::Storage,
    group_id: i64,
    clean_title: Option<&str>,
    clean_username: Option<&str>,
) -> (usize, usize) {
    if !is_valid_group_id(group_id) || (clean_title.is_none() && clean_username.is_none()) {
        return (0, 0);
    }
    let mut updated_caches = 0usize;
    if let Ok(accounts) = storage.list_accounts() {
        for acc in accounts {
            if let Ok(Some((_, complete, note, mut groups))) =
                storage.get_joined_groups_cache(&acc.id)
            {
                let mut changed = false;
                for g in &mut groups {
                    if g.id == group_id {
                        if let Some(nt) = clean_title {
                            if g.title != nt {
                                g.title = nt.to_string();
                                changed = true;
                            }
                        }
                        if let Some(nu) = clean_username {
                            let next_link = if nu.is_empty() {
                                String::new()
                            } else {
                                format!("https://t.me/{nu}")
                            };
                            if g.username != nu || g.link != next_link {
                                g.username = nu.to_string();
                                g.link = next_link;
                                changed = true;
                            }
                        }
                    }
                }
                if changed
                    && storage
                        .save_joined_groups(&acc.id, complete, &note, &groups)
                        .is_ok()
                {
                    updated_caches += 1;
                }
            }
        }
    }

    let mut updated_presets = 0usize;
    if let Some(nt) = clean_title {
        let now = crate::storage::now_str();
        if let Ok(presets) = storage.list_target_presets() {
            for mut preset in presets {
                let mut changed = false;
                for t in &mut preset.targets {
                    if t.group_id == group_id && t.group_title != nt {
                        t.group_title = nt.to_string();
                        changed = true;
                    }
                }
                if changed {
                    preset.updated_at = now.clone();
                    if storage.upsert_target_preset(&preset).is_ok() {
                        updated_presets += 1;
                    }
                }
            }
        }
        if let Ok(relays) = storage.list_relay_presets() {
            for mut rp in relays {
                let mut changed = false;
                for t in rp.sources.iter_mut().chain(rp.targets.iter_mut()) {
                    if t.group_id == group_id && t.group_title != nt {
                        t.group_title = nt.to_string();
                        changed = true;
                    }
                }
                if changed {
                    rp.updated_at = now.clone();
                    if storage.upsert_relay_preset(&rp).is_ok() {
                        updated_presets += 1;
                    }
                }
            }
        }
        if let Ok(roles) = storage.list_account_roles() {
            for mut role in roles {
                let mut changed = false;
                for t in &mut role.target_groups {
                    if t.group_id == group_id && t.group_title != nt {
                        t.group_title = nt.to_string();
                        changed = true;
                    }
                }
                if changed {
                    role.updated_at = now.clone();
                    if storage.upsert_account_role(&role).is_ok() {
                        updated_presets += 1;
                    }
                }
            }
        }
    }
    (updated_caches, updated_presets)
}

/// 原生修改指定群组/频道的名称、简介或慢速模式，并同步刷新本地全号群组缓存与关联预设名称。
pub async fn edit_group_info_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<EditGroupInfoReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let clean_username = validate_optional_group_username(req.username.as_deref())?;
    let (clean_title, clean_about, slowmode_seconds) =
        if req.title.is_none() && req.about.is_none() && req.slowmode_seconds.is_none() {
            if clean_username.is_none() {
                return Err(AppError::bad_request("请至少修改名称、简介、公开用户名或慢速模式中的一项"));
            }
            (None, None, None)
        } else {
            validate_edit_group_info_params(
                req.title.as_deref(),
                req.about.as_deref(),
                req.slowmode_seconds,
            )?
        };
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法修改群组资料"));
    }

    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }

    let lease = match state
        .history_pool
        .acquire_task_session(&acc, &settings)
        .await
    {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;

    let outcome = crate::telegram::group_ops::edit_telegram_group_info_detailed(
        lease.client(),
        peer_ref,
        clean_title.as_deref(),
        clean_about.as_deref(),
        slowmode_seconds,
        clean_username.as_deref(),
        &state.shutdown_cancel,
    )
    .await;

    // 无论后续步骤是否失败，只要名称或公开用户名已在 Telegram 生效，均同步刷新全号本地群缓存与关联预设，防资产库回显旧值
    let sync_title = if outcome.title_applied {
        clean_title.clone()
    } else {
        None
    };
    let sync_username = if outcome.username_applied {
        clean_username.clone()
    } else {
        None
    };
    let (synced_caches, synced_presets) = if sync_title.is_some() || sync_username.is_some() {
        let st_sync = state.storage.clone();
        tokio::task::spawn_blocking(move || {
            sync_group_metadata_across_account_caches(
                &st_sync,
                group_id,
                sync_title.as_deref(),
                sync_username.as_deref(),
            )
        })
        .await
        .unwrap_or((0, 0))
    } else {
        (0, 0)
    };

    if let Some(e) = outcome.error {
        let msg = e.to_string();
        if matches!(
            crate::tasks::classify_runtime_issue_from_note(&msg),
            Some(
                crate::tasks::AccountRuntimeIssue::AuthInvalid
                    | crate::tasks::AccountRuntimeIssue::Frozen
            )
        ) {
            lease.invalidate().await;
        }
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &msg);
        if !outcome.updated_parts.is_empty() {
            let applied = outcome.updated_parts.join("、");
            state.tasks.append_audit_log(
                &acc.phone,
                "修改群组/频道资料",
                "部分失败",
                &format!("群组 {group_id} · 已生效：{applied}；后续失败：{msg}"),
                &principal.username,
            );
            return Err(AppError::bad_request(format!(
                "{msg}（注意：{applied} 已在 Telegram 生效并同步本地缓存）"
            )));
        }
        return Err(e);
    }
    let updated_parts = outcome.updated_parts;

    state.tasks.append_audit_log(
        &acc.phone,
        "修改群组/频道资料",
        "成功",
        &format!("群组 {group_id} · 已更新：{}", updated_parts.join("、")),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "group_id": group_id,
        "updated": updated_parts,
        "synced_account_caches": synced_caches,
        "synced_presets": synced_presets,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ListGroupInvitesQuery {
    pub access_hash: Option<String>,
    #[serde(default)]
    pub revoked: bool,
    pub limit: Option<i32>,
}

/// 列出当前账号在指定群组/频道下创建的私有邀请链接及其进群人数、待审批申请数（渠道归因）。
pub async fn list_group_invites_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Query(q): Query<ListGroupInvitesQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取邀请链接列表"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&q.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;
    let invites = match crate::telegram::group_ops::list_exported_group_invites(
        lease.client(),
        peer_ref,
        q.revoked,
        q.limit.unwrap_or(30),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(list) => list,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "group_id": group_id,
        "invites": invites,
    })))
}

#[derive(Debug, Deserialize)]
pub struct RevokeGroupInviteReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    pub link: String,
}

/// 校验待撤销或待审批筛选的 Telegram 邀请链接格式（大小写兼容 `t.me/`、`telegram.me/`、`telegram.dog/` 并拦截空白/控制字符与空路径）。
pub(crate) fn validate_invite_link_arg(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 200
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(AppError::bad_request("请提供有效的 Telegram 邀请链接"));
    }
    let lower = trimmed.to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(lower.as_str());
    let without_www = without_scheme
        .strip_prefix("www.")
        .unwrap_or(without_scheme);
    let path_after_host = without_www
        .strip_prefix("t.me/")
        .or_else(|| without_www.strip_prefix("telegram.me/"))
        .or_else(|| without_www.strip_prefix("telegram.dog/"))
        .ok_or_else(|| AppError::bad_request("邀请链接必须以 t.me/ 开头"))?;
    if path_after_host.trim_matches('/').is_empty() {
        return Err(AppError::bad_request("邀请链接缺少有效的路径或邀请码"));
    }
    Ok(trimmed.to_string())
}

/// 一键撤销作废指定的群组/频道私有邀请链接。
pub async fn revoke_group_invite_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<RevokeGroupInviteReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let clean_link = validate_invite_link_arg(&req.link)?;
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法撤销邀请链接"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;
    if let Err(e) = crate::telegram::group_ops::revoke_exported_group_invite(
        lease.client(),
        peer_ref,
        &clean_link,
        &state.shutdown_cancel,
    )
    .await
    {
        let msg = e.to_string();
        if matches!(
            crate::tasks::classify_runtime_issue_from_note(&msg),
            Some(
                crate::tasks::AccountRuntimeIssue::AuthInvalid
                    | crate::tasks::AccountRuntimeIssue::Frozen
            )
        ) {
            lease.invalidate().await;
        }
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &msg);
        return Err(e);
    }
    state.tasks.append_audit_log(
        &acc.phone,
        "撤销群组邀请链接",
        "成功",
        &format!("群组 {group_id} · {clean_link}"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true, "revoked_link": clean_link })))
}

#[derive(Debug, Deserialize)]
pub struct ResolveJoinRequestsReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    pub approved: bool,
    #[serde(default)]
    pub link: Option<String>,
}

/// 一键批量通过或拒绝指定群组/频道的全部待审批入群申请（可按邀请链接精准限定范围）。
pub async fn resolve_join_requests_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<ResolveJoinRequestsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let clean_link = match req.link.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(l) => Some(validate_invite_link_arg(l)?),
        None => None,
    };
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法审批入群申请"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;
    if let Err(e) = crate::telegram::group_ops::resolve_all_group_join_requests(
        lease.client(),
        peer_ref,
        req.approved,
        clean_link.as_deref(),
        &state.shutdown_cancel,
    )
    .await
    {
        let msg = e.to_string();
        if matches!(
            crate::tasks::classify_runtime_issue_from_note(&msg),
            Some(
                crate::tasks::AccountRuntimeIssue::AuthInvalid
                    | crate::tasks::AccountRuntimeIssue::Frozen
            )
        ) {
            lease.invalidate().await;
        }
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &msg);
        return Err(e);
    }
    let act_label = if req.approved {
        "批量通过入群申请"
    } else {
        "批量拒绝入群申请"
    };
    state.tasks.append_audit_log(
        &acc.phone,
        act_label,
        "成功",
        &format!(
            "群组 {group_id}{}",
            clean_link
                .as_deref()
                .map(|l| format!(" · 限定链接 {l}"))
                .unwrap_or_else(|| " · 全部待审申请".to_string())
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "approved": req.approved,
        "group_id": group_id,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SearchPublicGroupsQuery {
    pub q: String,
    pub limit: Option<i32>,
}

/// 使用指定探测账号在 Telegram 全网按关键词发现公开群组与广播频道（`contacts.search`）。
pub async fn search_public_groups_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<SearchPublicGroupsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let clean_q = q.q.trim();
    if clean_q.chars().count() < 2 {
        return Err(AppError::bad_request("搜索关键词至少需要 2 个字符"));
    }
    if clean_q.chars().any(char::is_control) {
        return Err(AppError::bad_request("搜索关键词不能包含换行或控制字符"));
    }
    if clean_q.chars().count() > 64 {
        return Err(AppError::bad_request("搜索关键词不能超过 64 字符"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法执行公开群搜索"));
    }
    let settings = state.storage.get_settings()?;
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let items = match crate::telegram::group_ops::search_public_groups(
        lease.client(),
        clean_q,
        q.limit.unwrap_or(30),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(list) => list,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "account_label": acc.display_label(),
        "query": clean_q,
        "count": items.len(),
        "items": items,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ChannelRecommendationsQuery {
    #[serde(default)]
    pub group_id: Option<i64>,
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

/// 基于官方 `channels.getChannelRecommendations` 发现相似频道（支持按指定频道裂变或留空拉取账号个性化推荐）。
pub async fn get_channel_recommendations_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Query(q): Query<ChannelRecommendationsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if q.group_id == Some(i64::MIN) {
        return Err(AppError::bad_request("无效的种子频道 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request(
            "该账号已登录失效或疑似冻结，无法执行相似频道发现",
        ));
    }
    let settings = state.storage.get_settings()?;
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let mut seed_peer = None;
    if let Some(gid) = q.group_id.filter(|&v| is_valid_group_id(v)) {
        let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&q.access_hash);
        if resolved_ah.is_none() {
            if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
                resolved_ah = groups
                    .into_iter()
                    .find(|g| g.id == gid)
                    .and_then(|g| g.access_hash);
            }
        }
        seed_peer = Some(
            resolve_group_peer_with_lease(
                &state,
                &acc.id,
                gid,
                resolved_ah,
                &lease,
                "该账号未加入指定的种子频道或缺少访问哈希，请先刷新群组缓存",
            )
            .await?,
        );
    }
    let items = match crate::telegram::group_ops::fetch_channel_recommendations(
        lease.client(),
        seed_peer,
        q.username.as_deref(),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(list) => list,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "account_label": acc.display_label(),
        "count": items.len(),
        "items": items,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ModerateMemberReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    pub user_id: i64,
    #[serde(default)]
    pub user_access_hash: Option<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub msg_id: Option<i32>,
    /// `"ban"` | `"mute_24h"` | `"mute_forever"` | `"unban"`
    pub action: String,
}

/// 超级群内对广告/垃圾发言者一键禁言、踢出封禁或解封（`channels.editBanned`），支持管理员与客服协同维护自有群聊。
pub async fn moderate_group_member_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<ModerateMemberReq>,
) -> AppResult<Json<serde_json::Value>> {
    if group_id >= 0 || group_id == i64::MIN || req.user_id <= 0 {
        return Err(AppError::bad_request("缺少有效的超级群 ID 或成员用户 ID"));
    }
    if req.user_id == 777000 {
        return Err(AppError::bad_request("禁止对 Telegram 777000 官方账号执行群管封禁"));
    }
    let action = req.action.trim().to_ascii_lowercase();
    if !matches!(action.as_str(), "ban" | "mute_24h" | "mute_forever" | "unban") {
        return Err(AppError::bad_request(
            "不支持的群管处罚动作，仅支持 ban / mute_24h / mute_forever / unban",
        ));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法执行群管操作"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标超级群或缺少访问哈希",
    )
    .await?;
    let user_ah = crate::telegram::history_ops::parse_access_hash_str(&req.user_access_hash);
    let label = match crate::telegram::group_ops::moderate_supergroup_member(
        lease.client(),
        peer_ref,
        req.user_id,
        user_ah,
        Some(&req.username),
        req.msg_id,
        &action,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(lbl) => lbl,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    state.tasks.append_audit_log(
        &acc.phone,
        label,
        "成功",
        &format!("群组 {group_id} · 用户 {}", req.user_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "action": action,
        "label": label,
    })))
}

#[derive(Debug, Deserialize)]
pub struct GetGroupFullInfoQuery {
    #[serde(default)]
    pub access_hash: Option<String>,
}

/// 读取指定群组/频道的 Telegram 实时深度遥测详情（简介、在线人数、管理员数、慢速模式、待审入群数、是否隐藏成员列表等）。
pub async fn get_group_full_info_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Query(q): Query<GetGroupFullInfoQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取群组实时详情"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&q.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;
    let telemetry = match crate::telegram::group_ops::fetch_group_full_info(
        lease.client(),
        peer_ref,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(t) => t,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "account_label": acc.display_label(),
        "group_id": group_id,
        "telemetry": telemetry,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct GetGroupStatsQuery {
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub is_broadcast: Option<bool>,
}

/// 读取频道或超级群的 Telegram 官方周期数据分析（`GET /api/accounts/{id}/groups/{group_id}/stats`）。
pub async fn get_group_stats_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Query(q): Query<GetGroupStatsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取官方数据分析"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&q.access_hash);
    let mut is_broadcast = q.is_broadcast.unwrap_or(false);
    if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
        if let Some(g) = groups.into_iter().find(|g| g.id == group_id) {
            if resolved_ah.is_none() {
                resolved_ah = g.access_hash;
            }
            if q.is_broadcast.is_none() {
                is_broadcast = g.is_broadcast || g.group_type == "频道";
            }
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;
    let stats = match crate::telegram::group_ops::fetch_group_native_stats(
        lease.client(),
        peer_ref,
        is_broadcast,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(s) => s,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "account_label": acc.display_label(),
        "group_id": group_id,
        "stats": stats,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ListGroupMembersQuery {
    #[serde(default)]
    pub access_hash: Option<String>,
    /// `"admins"` | `"kicked"` | `"banned"`
    #[serde(default = "default_member_list_kind")]
    pub kind: String,
    pub limit: Option<i32>,
}

fn default_member_list_kind() -> String {
    "kicked".to_string()
}

/// 读取超级群/频道的管理员、永久封禁或禁言受限成员名单（配合 `moderate` 实现 1 键解封/解禁）。
pub async fn list_group_members_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Query(q): Query<ListGroupMembersQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_negative_group_id(group_id) {
        return Err(AppError::bad_request("仅超级群组或频道支持查看管理/封禁/禁言名单"));
    }
    let kind = q.kind.trim().to_ascii_lowercase();
    if !matches!(kind.as_str(), "admins" | "kicked" | "banned") {
        return Err(AppError::bad_request(
            "不支持的成员名单类型，仅支持 admins / kicked / banned",
        ));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取群成员名单"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&q.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标超级群或缺少访问哈希",
    )
    .await?;
    let (total, members) = match crate::telegram::group_ops::list_supergroup_members(
        lease.client(),
        peer_ref,
        &kind,
        q.limit.unwrap_or(50),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(v) => v,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "group_id": group_id,
        "kind": kind,
        "total": total,
        "members": members,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SetGroupPermissionsReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    /// `"lockdown"` | `"text_only"` | `"open"`
    pub preset: String,
}

/// 一键调整群组全员默认发言权限（全群禁言 / 仅限纯文字 / 恢复自由发言，`messages.editChatDefaultBannedRights`）。
pub async fn set_group_permissions_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<SetGroupPermissionsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_negative_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let preset = req.preset.trim().to_ascii_lowercase();
    if !matches!(preset.as_str(), "lockdown" | "text_only" | "open") {
        return Err(AppError::bad_request(
            "不支持的群权限预设，仅支持 lockdown / text_only / open",
        ));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法修改群权限"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希",
    )
    .await?;
    let label = match crate::telegram::group_ops::set_group_default_permissions(
        lease.client(),
        peer_ref,
        &preset,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(lbl) => lbl,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    state.tasks.append_audit_log(
        &acc.phone,
        "修改群全员权限",
        "成功",
        &format!("群组 {group_id} · {label}"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "preset": preset,
        "label": label,
    })))
}

#[derive(Debug, Deserialize)]
pub struct EditGroupAdminReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub user_id: Option<i64>,
    #[serde(default)]
    pub user_access_hash: Option<String>,
    #[serde(default)]
    pub username: String,
    /// `"poster"` | `"moderator"` | `"full"` | `"demote"`
    pub role: String,
    #[serde(default)]
    pub rank: String,
}

/// 校验群管理员任免接口中传入的可选目标 `@username`（去除空白与前导 `@`，禁止控制字符/空白与超长字符串，避免日志注入或无效 RPC）。
pub(crate) fn validate_admin_target_username(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim().trim_start_matches('@').trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 64
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || !(c.is_ascii_alphanumeric() || c == '_'))
    {
        return Err(AppError::bad_request(
            "目标成员 @用户名 格式无效（仅允许字母、数字和下划线，且不超过 64 字符）",
        ));
    }
    Ok(trimmed.to_string())
}

/// 在超级群/频道内提拔矩阵账号或成员为管理员，或一键撤销其管理员权限（`channels.editAdmin`）。
pub async fn edit_group_admin_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<EditGroupAdminReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_negative_group_id(group_id) {
        return Err(AppError::bad_request("仅超级群组或频道支持管理管理员权限"));
    }
    let role = req.role.trim().to_ascii_lowercase();
    if !matches!(role.as_str(), "poster" | "moderator" | "full" | "demote") {
        return Err(AppError::bad_request(
            "不支持的管理员权限预设，仅支持 poster / moderator / full / demote",
        ));
    }
    if req.user_id.is_some_and(|uid| uid < 0) {
        return Err(AppError::bad_request("目标成员用户 ID 必须为正整数"));
    }
    let clean_user_id = req.user_id.filter(|&uid| uid > 0);
    let clean_username = validate_admin_target_username(&req.username)?;
    if clean_user_id.is_none() && clean_username.is_empty() {
        return Err(AppError::bad_request("请填写目标成员的 @用户名 或提供有效的用户 ID"));
    }
    if req.rank.chars().any(char::is_control) {
        return Err(AppError::bad_request("管理员自定义头衔不能包含换行或控制字符"));
    }
    if clean_user_id == Some(777000) {
        return Err(AppError::bad_request("禁止对 Telegram 777000 官方账号执行群管理员任免"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法修改管理员权限"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标超级群或缺少访问哈希",
    )
    .await?;
    let user_ah = crate::telegram::history_ops::parse_access_hash_str(&req.user_access_hash);
    let label = match crate::telegram::group_ops::edit_supergroup_admin(
        lease.client(),
        peer_ref,
        clean_user_id,
        user_ah,
        Some(&clean_username),
        &role,
        Some(&req.rank),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(lbl) => lbl,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    let target_desc = if !clean_username.is_empty() {
        format!("@{clean_username}")
    } else {
        format!("ID {}", clean_user_id.unwrap_or(0))
    };
    state.tasks.append_audit_log(
        &acc.phone,
        "群管理员任免",
        "成功",
        &format!("群组 {group_id} · {target_desc} → {label}"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "role": role,
        "label": label,
    })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateGroupPhotoQuery {
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub remove: bool,
}

/// 上传并更新（或清除 `?remove=true`）群组/超级群/频道的 Telegram 头像照片（自动居中裁切为正方形 JPEG）。
pub async fn update_group_photo_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Query(q): Query<UpdateGroupPhotoQuery>,
    multipart: Option<axum::extract::Multipart>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法修改群头像"));
    }

    let mut jpeg_opt: Option<Vec<u8>> = None;
    let mut form_ah = q.access_hash.clone();
    if !q.remove {
        let mut mp = multipart.ok_or_else(|| AppError::bad_request("请上传 PNG / JPG / WebP 群头像图片"))?;
        let mut raw_img: Option<Vec<u8>> = None;
        let mut field_count: usize = 0;
        while let Some(field) = mp
            .next_field()
            .await
            .map_err(|e| AppError::bad_request(format!("上传解析失败: {e}")))?
        {
            field_count += 1;
            if field_count > 32 {
                return Err(AppError::bad_request("上传表单字段数量过多"));
            }
            if field.name() == Some("access_hash") && field.file_name().is_none() {
                let txt = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("读取 access_hash 字段失败: {e}")))?;
                if !txt.trim().is_empty() {
                    form_ah = Some(txt);
                }
                continue;
            }
            if field.file_name().is_none() || raw_img.is_some() {
                continue;
            }
            let bytes = field
                .bytes()
                .await
                .map_err(|e| AppError::bad_request(format!("读取群头像文件失败: {e}")))?;
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > 20 * 1024 * 1024 {
                return Err(AppError::bad_request("群头像图片大小不能超过 20 MB"));
            }
            raw_img = Some(bytes.to_vec());
        }
        let raw = raw_img.ok_or_else(|| AppError::bad_request("请上传 PNG / JPG / WebP 群头像图片"))?;
        let jpeg = tokio::task::spawn_blocking(move || {
            crate::telegram::account_ops::process_avatar_square_jpeg(&raw)
        })
        .await
        .map_err(|e| AppError::internal(format!("群头像裁切线程异常: {e}")))??;
        jpeg_opt = Some(jpeg);
    }

    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&form_ah);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希，请先刷新群组缓存",
    )
    .await?;
    let label = match crate::telegram::group_ops::update_group_photo(
        lease.client(),
        peer_ref,
        jpeg_opt.as_deref(),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(lbl) => lbl,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    state.tasks.append_audit_log(
        &acc.phone,
        label,
        "成功",
        &format!("群组 {group_id}"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "label": label,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ListJoinRequestsQuery {
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub link: Option<String>,
    pub limit: Option<i32>,
}

/// 读取群组/频道逐条待审批入群申请名单（`GET /api/accounts/{id}/groups/{group_id}/join-requests`）。
pub async fn list_join_requests_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Query(q): Query<ListJoinRequestsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let clean_link = match q.link.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(l) => Some(validate_invite_link_arg(l)?),
        None => None,
    };
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取待审入群名单"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&q.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希",
    )
    .await?;
    let (total, requests) = match crate::telegram::group_ops::list_group_join_requests(
        lease.client(),
        peer_ref,
        clean_link.as_deref(),
        q.limit.unwrap_or(50),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(v) => v,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "group_id": group_id,
        "total": total,
        "requests": requests,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ResolveOneJoinRequestReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    pub user_id: i64,
    #[serde(default)]
    pub user_access_hash: Option<String>,
    pub approved: bool,
}

/// 针对单条入群申请精准通过或拒绝（`POST /api/accounts/{id}/groups/{group_id}/join-requests/one`）。
pub async fn resolve_one_join_request_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<ResolveOneJoinRequestReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) || req.user_id <= 0 {
        return Err(AppError::bad_request("缺少有效的群组 ID 或申请用户 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法审批入群申请"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希",
    )
    .await?;
    let user_ah = crate::telegram::history_ops::parse_access_hash_str(&req.user_access_hash);
    if let Err(e) = crate::telegram::group_ops::resolve_one_group_join_request(
        lease.client(),
        peer_ref,
        req.user_id,
        user_ah,
        req.approved,
        &state.shutdown_cancel,
    )
    .await
    {
        let msg = e.to_string();
        if matches!(
            crate::tasks::classify_runtime_issue_from_note(&msg),
            Some(
                crate::tasks::AccountRuntimeIssue::AuthInvalid
                    | crate::tasks::AccountRuntimeIssue::Frozen
            )
        ) {
            lease.invalidate().await;
        }
        state
            .tasks
            .record_account_runtime_issue_from_note(&acc.id, &msg);
        return Err(e);
    }
    let act_lbl = if req.approved {
        "单条通过入群申请"
    } else {
        "单条拒绝入群申请"
    };
    state.tasks.append_audit_log(
        &acc.phone,
        act_lbl,
        "成功",
        &format!("群组 {group_id} · 用户 {}", req.user_id),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "approved": req.approved,
        "user_id": req.user_id,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ListAdminLogQuery {
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub q: String,
    pub limit: Option<i32>,
}

/// 读取超级群/频道最近 48 小时的 Telegram 原生管理员操作日志（`GET /api/accounts/{id}/groups/{group_id}/admin-log`）。
pub async fn list_group_admin_log_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Query(q): Query<ListAdminLogQuery>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_negative_group_id(group_id) {
        return Err(AppError::bad_request("仅超级群组或频道支持查看 48 小时管理审计日志"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法读取管理日志"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&q.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标超级群或缺少访问哈希",
    )
    .await?;
    let events = match crate::telegram::group_ops::fetch_group_admin_log(
        lease.client(),
        peer_ref,
        Some(&q.q),
        q.limit.unwrap_or(40),
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(list) => list,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    Ok(Json(json!({
        "account_id": acc.id,
        "group_id": group_id,
        "count": events.len(),
        "events": events,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ToggleGroupSecurityReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    /// `"noforwards"` | `"participants_hidden"` | `"antispam"` | `"hidden_prehistory"`
    pub setting: String,
    pub enabled: bool,
}

/// 在线切换群组/频道原生安全与防采集保护开关（防转发保存、隐藏成员列表、官方激进反垃圾、新成员历史可见性）。
pub async fn toggle_group_security_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<ToggleGroupSecurityReq>,
) -> AppResult<Json<serde_json::Value>> {
    if !is_valid_group_id(group_id) {
        return Err(AppError::bad_request("缺少有效的群组 ID"));
    }
    let setting = req.setting.trim().to_ascii_lowercase();
    let _ = crate::telegram::group_ops::group_security_toggle_label(&setting, req.enabled)?;
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法修改群保护设置"));
    }
    let settings = state.storage.get_settings()?;
    let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&req.access_hash);
    if resolved_ah.is_none() {
        if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
            resolved_ah = groups
                .into_iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash);
        }
    }
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };
    let peer_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        resolved_ah,
        &lease,
        "该账号未加入目标群组或缺少访问哈希",
    )
    .await?;
    let label = match crate::telegram::group_ops::toggle_group_security_setting(
        lease.client(),
        peer_ref,
        &setting,
        req.enabled,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(lbl) => lbl,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };
    if setting == "forum" {
        let st_sync = state.storage.clone();
        let enabled_flag = req.enabled;
        let _ = tokio::task::spawn_blocking(move || {
            sync_group_forum_flag_across_account_caches(&st_sync, group_id, enabled_flag)
        })
        .await;
    }
    state.tasks.append_audit_log(
        &acc.phone,
        "修改群保护开关",
        "成功",
        &format!("群组 {group_id} · {label}"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "setting": setting,
        "enabled": req.enabled,
        "label": label,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ShareFolderPeerItem {
    pub group_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExportShareFolderReq {
    pub title: String,
    pub groups: Vec<ShareFolderPeerItem>,
}

/// 将指定账号已加入的若干公开/可分享群组与频道一键打包为 Telegram 官方共享文件夹链接（`t.me/addlist/...`）。
pub async fn export_share_folder_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(account_id): Path<String>,
    Json(req): Json<ExportShareFolderReq>,
) -> AppResult<Json<serde_json::Value>> {
    let clean_title = crate::telegram::group_ops::validate_share_folder_title(&req.title)?;
    if req.groups.is_empty() || req.groups.len() > 100 {
        return Err(AppError::bad_request("请勾选 1–100 个群组/频道用于打包共享文件夹"));
    }
    if !req.groups.iter().any(|g| is_valid_group_id(g.group_id)) {
        return Err(AppError::bad_request("请至少勾选一个有效的群组或频道 ID"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法生成共享文件夹"));
    }

    let cached_map: std::collections::HashMap<i64, Option<i64>> = state
        .storage
        .get_joined_groups_cache(&acc.id)?
        .map(|(_, _, _, gs)| gs.into_iter().map(|g| (g.id, g.access_hash)).collect())
        .unwrap_or_default();

    let settings = state.storage.get_settings()?;
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };

    let mut seen_gids = HashSet::new();
    let mut peers = Vec::new();
    let mut missing_gids = Vec::new();
    for item in &req.groups {
        if !is_valid_group_id(item.group_id) || !seen_gids.insert(item.group_id) {
            continue;
        }
        let ah = crate::telegram::history_ops::parse_access_hash_str(&item.access_hash)
            .or_else(|| cached_map.get(&item.group_id).copied().flatten());
        if let Some(pref) = crate::telegram::group_ops::peer_ref_from_parts(item.group_id, ah) {
            peers.push(pref);
        } else {
            missing_gids.push(item.group_id);
        }
    }
    let mut dialog_fallback_err: Option<AppError> = None;
    if !missing_gids.is_empty() {
        match crate::telegram::group_ops::load_dialog_map(lease.client(), &state.shutdown_cancel)
            .await
        {
            Ok(dmap) => {
                for gid in missing_gids {
                    if let Some((_, pref)) = dmap.get(&gid) {
                        peers.push(*pref);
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
                    state
                        .tasks
                        .record_account_runtime_issue_from_note(&acc.id, &msg);
                    return Err(e);
                }
                state
                    .tasks
                    .record_account_runtime_issue_from_note(&acc.id, &msg);
                dialog_fallback_err = Some(e);
            }
        }
    }
    if peers.is_empty() {
        if let Some(err) = dialog_fallback_err {
            return Err(err);
        }
        return Err(AppError::bad_request(
            "所选群组/频道均未找到该账号的有效访问哈希，请先同步已加群缓存",
        ));
    }

    let folder = match crate::telegram::group_ops::create_and_export_shareable_folder(
        lease.client(),
        &clean_title,
        peers,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(f) => f,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };

    state.tasks.append_audit_log(
        &acc.phone,
        "导出共享文件夹",
        "成功",
        &format!(
            "文件夹「{}」（{} 个群/频道）· {}",
            folder.title, folder.peer_count, folder.url
        ),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "account_id": acc.id,
        "folder": folder,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SetChannelDiscussionReq {
    #[serde(default)]
    pub access_hash: Option<String>,
    /// 关联的评论讨论超级群 Bot API ID（`-100...`）；传 `null` 或 `0` 表示解绑。
    #[serde(default)]
    pub discussion_group_id: Option<i64>,
    #[serde(default)]
    pub discussion_access_hash: Option<String>,
}

/// 为广播频道绑定或解绑评论讨论超级群（`POST /api/accounts/{id}/groups/{group_id}/discussion`）。
pub async fn set_channel_discussion_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((account_id, group_id)): Path<(String, i64)>,
    Json(req): Json<SetChannelDiscussionReq>,
) -> AppResult<Json<serde_json::Value>> {
    if group_id >= 0 || group_id == i64::MIN {
        return Err(AppError::bad_request("缺少有效的广播频道 ID（需为负数频道 ID）"));
    }
    if req
        .discussion_group_id
        .is_some_and(|v| v > 0 || v == i64::MIN)
    {
        return Err(AppError::bad_request("目标评论讨论群 ID 无效（需为负数超级群 ID 或留空解绑）"));
    }
    let acc = state
        .storage
        .get_account(account_id.trim())?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    principal.ensure_account_access(&acc)?;
    if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
        return Err(AppError::bad_request("该账号已登录失效或疑似冻结，无法设置讨论群"));
    }
    let cached = state
        .storage
        .get_joined_groups_cache(&acc.id)?
        .map(|(_, _, _, list)| list)
        .unwrap_or_default();

    let ch_ah =
        crate::telegram::history_ops::parse_access_hash_str(&req.access_hash).or_else(|| {
            cached
                .iter()
                .find(|g| g.id == group_id)
                .and_then(|g| g.access_hash)
        });
    let disc_gid = req.discussion_group_id.filter(|&v| v != 0);
    if disc_gid == Some(group_id) {
        return Err(AppError::bad_request("不能将频道自身绑定为评论讨论群"));
    }
    let disc_ah = disc_gid.and_then(|dgid| {
        crate::telegram::history_ops::parse_access_hash_str(&req.discussion_access_hash).or_else(
            || {
                cached
                    .iter()
                    .find(|g| g.id == dgid)
                    .and_then(|g| g.access_hash)
            },
        )
    });

    let settings = state.storage.get_settings()?;
    let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
        Ok(l) => l,
        Err(e) => {
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &e.to_string());
            return Err(e);
        }
    };

    let broadcast_ref = resolve_group_peer_with_lease(
        &state,
        &acc.id,
        group_id,
        ch_ah,
        &lease,
        "未找到该频道的访问哈希，请先刷新群组缓存",
    )
    .await?;

    let discussion_ref = if let Some(dgid) = disc_gid {
        Some(
            resolve_group_peer_with_lease(
                &state,
                &acc.id,
                dgid,
                disc_ah,
                &lease,
                "未找到目标讨论群的访问哈希，请确认该账号已加入目标超级群",
            )
            .await?,
        )
    } else {
        None
    };

    let linked = match crate::telegram::group_ops::set_channel_discussion_group(
        lease.client(),
        broadcast_ref,
        discussion_ref,
        &state.shutdown_cancel,
    )
    .await
    {
        Ok(b) => b,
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
            }
            state
                .tasks
                .record_account_runtime_issue_from_note(&acc.id, &msg);
            return Err(e);
        }
    };

    let msg = if linked {
        format!(
            "已将讨论群 {} 绑定至频道 {}",
            disc_gid.unwrap_or(0),
            group_id
        )
    } else {
        format!("已解绑频道 {} 的评论讨论群", group_id)
    };
    state.tasks.append_audit_log(
        &acc.phone,
        if linked { "绑定频道讨论群" } else { "解绑频道讨论群" },
        "成功",
        &msg,
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "linked": linked,
        "discussion_group_id": disc_gid,
        "message": msg,
    })))
}

#[derive(Debug, Clone, Deserialize)]
pub struct BatchGroupSecurityTarget {
    pub account_id: String,
    pub group_id: i64,
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Deserialize)]
pub struct BatchGroupSecurityReq {
    pub targets: Vec<BatchGroupSecurityTarget>,
    /// `"noforwards"` | `"participants_hidden"` | `"antispam"` | `"hidden_prehistory"` | `"forum"` | `"signatures"` | `"join_to_send"` | `"join_request"` | `"slowmode"`
    pub setting: String,
    #[serde(default)]
    pub enabled: bool,
    /// `setting == "slowmode"` 时的慢速间隔秒数（合法挡位：0 / 10 / 30 / 60 / 300 / 900 / 3600）
    #[serde(default)]
    pub slowmode_seconds: Option<i32>,
}

/// 校验多群一键批量安全加固参数并返回规范化的 `setting` 名称与操作标签。
pub fn validate_batch_group_security_req(req: &BatchGroupSecurityReq) -> AppResult<(String, String)> {
    if req.targets.is_empty() {
        return Err(AppError::bad_request("请至少勾选一个要应用安全策略的群组或频道"));
    }
    if req.targets.len() > 30 {
        return Err(AppError::bad_request("单次批量群安全加固最多选择 30 个群组"));
    }
    for t in &req.targets {
        if t.account_id.trim().is_empty() || !is_valid_negative_group_id(t.group_id) {
            return Err(AppError::bad_request("存在缺少操作账号或无效群组 ID 的目标条目（群组/频道 ID 须为负数）"));
        }
    }
    let setting = req.setting.trim().to_ascii_lowercase();
    if setting == "slowmode" {
        let secs = req.slowmode_seconds.unwrap_or(0);
        if !matches!(secs, 0 | 10 | 30 | 60 | 300 | 900 | 3600) {
            return Err(AppError::bad_request(
                "慢速模式间隔仅支持 0 / 10 / 30 / 60 / 300 / 900 / 3600 秒",
            ));
        }
        let lbl = if secs == 0 {
            "关闭慢速模式".to_string()
        } else {
            format!("开启慢速模式 ({secs}s)")
        };
        Ok((setting, lbl))
    } else {
        let lbl = crate::telegram::group_ops::group_security_toggle_label(&setting, req.enabled)?;
        Ok((setting, lbl.to_string()))
    }
}

/// 多群一键批量安全加固（`POST /api/groups/directory/batch-security`）：
/// 串行安全节流（600ms 间隔防 FloodWait）批量为选定群组开启/关闭防转发、隐藏成员、官方反垃圾、入群审批或慢速模式。
pub async fn batch_group_security_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchGroupSecurityReq>,
) -> AppResult<Json<serde_json::Value>> {
    let (setting, op_label) = validate_batch_group_security_req(&req)?;
    let settings = state.storage.get_settings()?;
    // 保序去重 (account_id, group_id)，避免重复目标触发多余 Telegram RPC
    let mut seen_pair = HashSet::new();
    let deduped_targets: Vec<BatchGroupSecurityTarget> = req
        .targets
        .into_iter()
        .filter(|t| seen_pair.insert((t.account_id.trim().to_string(), t.group_id)))
        .collect();
    let total_targets = deduped_targets.len();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut results: Vec<serde_json::Value> = Vec::with_capacity(total_targets);

    // 先校验全部涉及账号的租户权限（fail-closed）
    let mut seen_acc = HashSet::new();
    for t in &deduped_targets {
        let aid = t.account_id.trim().to_string();
        if seen_acc.insert(aid.clone()) {
            let acc = state
                .storage
                .get_account(&aid)?
                .ok_or_else(|| AppError::not_found("存在无效或已删除的操作账号"))?;
            principal.ensure_account_access(&acc)?;
        }
    }

    for (idx, t) in deduped_targets.iter().enumerate() {
        if state.shutdown_cancel.is_cancelled() {
            break;
        }
        let title_display = if t.title.trim().is_empty() {
            format!("Group {}", t.group_id)
        } else {
            t.title.trim().to_string()
        };
        let acc = match state.storage.get_account(t.account_id.trim())? {
            Some(a) => a,
            None => {
                failed += 1;
                results.push(json!({
                    "group_id": t.group_id,
                    "title": title_display,
                    "ok": false,
                    "message": "操作账号不存在",
                }));
                continue;
            }
        };
        if matches!(acc.status.as_str(), "登录失效" | "疑似冻结") {
            failed += 1;
            results.push(json!({
                "group_id": t.group_id,
                "title": title_display,
                "ok": false,
                "message": format!("账号 {} 状态异常 ({})", acc.phone, acc.status),
            }));
            continue;
        }
        let mut resolved_ah = crate::telegram::history_ops::parse_access_hash_str(&t.access_hash);
        if resolved_ah.is_none() {
            if let Ok(Some((_, _, _, groups))) = state.storage.get_joined_groups_cache(&acc.id) {
                resolved_ah = groups
                    .into_iter()
                    .find(|g| g.id == t.group_id)
                    .and_then(|g| g.access_hash);
            }
        }
        let lease = match state.history_pool.acquire_task_session(&acc, &settings).await {
            Ok(l) => l,
            Err(e) => {
                failed += 1;
                let msg = e.to_string();
                state
                    .tasks
                    .record_account_runtime_issue_from_note(&acc.id, &msg);
                results.push(json!({
                    "group_id": t.group_id,
                    "title": title_display,
                    "ok": false,
                    "message": msg,
                }));
                continue;
            }
        };
        let peer_ref = match resolve_group_peer_with_lease(
            &state,
            &acc.id,
            t.group_id,
            resolved_ah,
            &lease,
            "该账号未加入目标群组或缺少访问哈希",
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                failed += 1;
                results.push(json!({
                    "group_id": t.group_id,
                    "title": title_display,
                    "ok": false,
                    "message": e.to_string(),
                }));
                continue;
            }
        };

        let op_res: AppResult<String> = if setting == "slowmode" {
            crate::telegram::group_ops::edit_telegram_group_info(
                lease.client(),
                peer_ref,
                None,
                None,
                Some(req.slowmode_seconds.unwrap_or(0)),
                None,
                &state.shutdown_cancel,
            )
            .await
            .map(|_| op_label.clone())
        } else {
            crate::telegram::group_ops::toggle_group_security_setting(
                lease.client(),
                peer_ref,
                &setting,
                req.enabled,
                &state.shutdown_cancel,
            )
            .await
            .map(|s| s.to_string())
        };

        match op_res {
            Ok(lbl) => {
                succeeded += 1;
                if setting == "forum" {
                    let st_sync = state.storage.clone();
                    let gid = t.group_id;
                    let enabled_flag = req.enabled;
                    let _ = tokio::task::spawn_blocking(move || {
                        sync_group_forum_flag_across_account_caches(&st_sync, gid, enabled_flag)
                    })
                    .await;
                }
                results.push(json!({
                    "group_id": t.group_id,
                    "title": title_display,
                    "ok": true,
                    "message": lbl,
                }));
            }
            Err(e) => {
                failed += 1;
                let msg = e.to_string();
                if matches!(
                    crate::tasks::classify_runtime_issue_from_note(&msg),
                    Some(
                        crate::tasks::AccountRuntimeIssue::AuthInvalid
                            | crate::tasks::AccountRuntimeIssue::Frozen
                    )
                ) {
                    lease.invalidate().await;
                }
                state
                    .tasks
                    .record_account_runtime_issue_from_note(&acc.id, &msg);
                results.push(json!({
                    "group_id": t.group_id,
                    "title": title_display,
                    "ok": false,
                    "message": msg,
                }));
            }
        }
        if idx + 1 < total_targets {
            tokio::select! {
                biased;
                _ = state.shutdown_cancel.cancelled() => break,
                _ = tokio::time::sleep(std::time::Duration::from_millis(600)) => {}
            }
        }
    }

    state.tasks.append_audit_log(
        "-",
        "多群批量安全加固",
        if succeeded > 0 { "成功" } else { "失败" },
        &format!("{op_label} · 总计 {total_targets} / 成功 {succeeded} / 失败 {failed}"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": succeeded > 0,
        "setting": setting,
        "label": op_label,
        "total": total_targets,
        "succeeded": succeeded,
        "failed": failed,
        "results": results,
    })))
}
