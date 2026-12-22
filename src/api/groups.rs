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
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(80).collect::<String>())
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
    };
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(80).collect::<String>())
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
            .take(24)
            .collect();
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
            .list_group_annotations()
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.group_id, a))
            .collect();

        let mut by_gid: std::collections::HashMap<i64, crate::models::GroupDirectoryEntry> =
            std::collections::HashMap::new();
        for acc in &accounts {
            let Ok(Some((_fetched_at, _complete, _note, groups))) =
                storage.get_joined_groups_cache(&acc.id)
            else {
                continue;
            };
            for g in groups {
                let cov = crate::models::GroupCoverageAccount {
                    account_id: acc.id.clone(),
                    account_label: acc.display_label(),
                    phone: acc.phone.clone(),
                    status: acc.status.clone(),
                    can_post: g.can_post,
                    is_creator: g.is_creator,
                    access_hash: g.access_hash,
                };
                by_gid
                    .entry(g.id)
                    .and_modify(|e| {
                        if !e.covered_accounts.iter().any(|c| c.account_id == cov.account_id) {
                            e.covered_accounts.push(cov.clone());
                        }
                        if g.can_post {
                            e.can_post_any = true;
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
                            can_post_any: g.can_post,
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

        Ok(json!({
            "entries": entries,
            "summary": {
                "total_groups": total_groups,
                "postable_groups": postable_groups,
                "overlapping_groups": overlapping_groups,
                "low_health_groups": low_health_groups,
                "tagged_groups": tagged_groups,
            }
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("聚合群组资产库线程异常: {e}")))??;

    Ok(Json(payload))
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
        if let Ok(Some((_, _, _, groups))) = storage.get_joined_groups_cache(&acc.id) {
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
    if group_id == 0 {
        return Err(AppError::bad_request("无效的群组 ID"));
    }
    if req.tags.len() > 100 {
        return Err(AppError::bad_request("单次提交群组标签数量不能超过 100 个"));
    }
    ensure_scoped_group_ids_access(&state.storage, &principal, &[group_id])?;
    let ann = crate::models::GroupAnnotation {
        group_id,
        tags: normalize_group_tags(&req.tags),
        note: req.note.trim().chars().take(200).collect(),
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
        .filter(|&gid| gid != 0 && seen_gids.insert(gid))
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
        .take(24)
        .collect()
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
                if let Ok(Some((_, _, _, groups))) = storage.get_joined_groups_cache(&acc.id) {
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
