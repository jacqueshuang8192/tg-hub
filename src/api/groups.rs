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

#[derive(Debug, Deserialize)]
pub struct ParseLinksReq {
    pub text: String,
}

pub async fn parse_links(Json(req): Json<ParseLinksReq>) -> AppResult<Json<serde_json::Value>> {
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
    if account.status == "登录失效" {
        return Err(AppError::bad_request("该探测账号已登录失效，请换一个健康账号。"));
    }
    let settings = state.storage.get_settings()?;
    let lease = state
        .history_pool
        .acquire_task_session(&account, &settings)
        .await?;
    let items = crate::telegram::group_ops::precheck_group_targets(lease.client(), &targets).await;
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
    if let Some(acc) = state.storage.get_account(&account_id)? {
        principal.ensure_account_access(&acc)?;
    }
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
    principal.ensure_account_ids_access(&state.storage, &account_ids)?;
    let targets = parse_group_targets(&req.text)?;
    let settings = state.storage.get_settings()?;
    let group_interval = req.group_interval.unwrap_or(settings.group_interval);
    if group_interval > 86_400 {
        return Err(AppError::bad_request("单群加群间隔不能超过 86400 秒。"));
    }
    let group_interval_max = req.group_interval_max.or(settings.group_interval_max);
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
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("加群任务 {}", chrono::Local::now().format("%H:%M:%S")));

    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::JoinGroups,
        serde_json::to_value(cfg).unwrap(),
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
}

pub async fn start_leave_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<StartLeaveReq>,
) -> AppResult<Json<crate::models::TaskRecord>> {
    if req.targets.is_empty() {
        return Err(AppError::bad_request("请选择需要退出的群组。"));
    }
    let target_acc_ids: Vec<String> = req.targets.iter().map(|t| t.account_id.clone()).collect();
    principal.ensure_account_ids_access(&state.storage, &target_acc_ids)?;
    let interval = req.interval.unwrap_or(5);
    if !(1..=86400).contains(&interval) {
        return Err(AppError::bad_request("退群间隔必须为 1–86400 秒。"));
    }
    if let Some(mx) = req.interval_max {
        if mx < interval || mx > 86400 {
            return Err(AppError::bad_request("随机间隔上限必须不小于下限且不超过 86400 秒。"));
        }
    }
    let total = req.targets.len();
    let cfg = LeaveGroupsTaskConfig {
        targets: req.targets,
        interval,
        interval_max: req.interval_max,
    };
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("批量退群 {}", chrono::Local::now().format("%H:%M:%S")));

    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::LeaveGroups,
        serde_json::to_value(cfg).unwrap(),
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
