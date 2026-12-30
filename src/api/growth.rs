//! 高级增长与账号运维 HTTP 接口：
//! - `POST /api/relay/tasks`：创建并启动 7×24 频道/群组实时搬运与 AI 洗稿任务
//! - `POST /api/groups/invite`：创建并启动多号轮询批量拉人进群任务
//! - `POST /api/accounts/engage`：创建并启动定向频道帖子氛围组/互动增温任务
//! - `POST /api/accounts/appeal-restriction`：创建并启动受限号向 `@SpamBot` 一键申诉解封任务
//! - `POST /api/accounts/clean-dialogs`：创建并启动回收号批量清理私聊/机器人/已注销会话任务

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::api::direct::csv_escape_cell;
use crate::api::system::ensure_task_record_allowed;
use crate::auth::AuthPrincipal;
use crate::error::{AppError, AppResult};
use crate::models::{
    BotInlineButton, BroadcastTarget, LeadPoolEntry, PhoneResolveResultRecord, RelayPreset,
    TaskKind, TaskRecord,
};
use crate::storage::now_str;
use crate::tasks::workers::{
    ChannelRelayTaskConfig, CleanDialogsTaskConfig, InviteGroupTaskConfig, InviteTargetKind,
    PhoneResolveTaskConfig, PostEngageTaskConfig, SpamAppealTaskConfig, TextReplacementRule,
    apply_relay_body_pipeline, combine_relay_affixes, extract_clean_username,
    find_bot_relay_self_loop_with_storage, fit_relay_text_with_affixes,
    normalize_bot_relay_targets, normalize_e164_phone_with_default_cc,
    normalize_phone_resolve_lookup_mode, parse_batch_phone_targets, parse_invite_target_entry,
    render_relay_footer, serialize_invite_target_entry, should_skip_relay_content_ext,
    validate_relay_replacements,
};
use crate::telegram::bot_ops::validate_inline_buttons;
use crate::telegram::parser::parse_message_link;

#[derive(Debug, Default, Deserialize)]
pub struct SaveRelayPresetReq {
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub sources: Vec<BroadcastTarget>,
    #[serde(default)]
    pub targets: Vec<BroadcastTarget>,
    #[serde(default = "default_poll_15")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_iv_3")]
    pub send_interval: u64,
    #[serde(default)]
    pub send_interval_max: Option<u64>,
    #[serde(default)]
    pub include_keywords: Vec<String>,
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    #[serde(default)]
    pub replacements: Vec<TextReplacementRule>,
    #[serde(default)]
    pub strip_links: bool,
    #[serde(default)]
    pub prepend_header: String,
    #[serde(default)]
    pub append_footer: String,
    #[serde(default = "default_true_req")]
    pub drop_author: bool,
    #[serde(default)]
    pub ai_rewrite: bool,
    #[serde(default)]
    pub ai_prompt: String,
    #[serde(default)]
    pub no_webpage: bool,
    #[serde(default)]
    pub silent: bool,
    #[serde(default)]
    pub active_start: Option<String>,
    #[serde(default)]
    pub active_end: Option<String>,
    #[serde(default)]
    pub standby_tag: String,
    #[serde(default)]
    pub backfill_count: usize,
    #[serde(default)]
    pub skip_forwarded: bool,
    #[serde(default)]
    pub skip_media_only: bool,
    #[serde(default)]
    pub require_media: bool,
    #[serde(default)]
    pub dedup_window_mins: u64,
    #[serde(default)]
    pub min_text_len: usize,
    #[serde(default)]
    pub publish_bot_id: String,
    #[serde(default)]
    pub publish_bot_targets: Vec<String>,
    #[serde(default)]
    pub publish_bot_buttons: Vec<Vec<BotInlineButton>>,
    #[serde(default)]
    pub publish_bot_protect_content: bool,
    #[serde(default)]
    pub publish_bot_pin_after_send: bool,
    #[serde(default)]
    pub publish_bot_auto_delete_after_mins: u64,
}

fn clean_bounded_keywords(raw: Vec<String>, max_items: usize, max_chars: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in raw {
        let clean: String = s.trim().chars().take(max_chars).collect();
        if !clean.is_empty() && seen.insert(clean.to_lowercase()) {
            out.push(clean);
            if out.len() >= max_items {
                break;
            }
        }
    }
    out
}

fn clean_bounded_replacements(
    raw: Vec<TextReplacementRule>,
    max_items: usize,
) -> Vec<TextReplacementRule> {
    raw.into_iter()
        .filter(|r| !r.find.trim().is_empty())
        .take(max_items)
        .map(|r| TextReplacementRule {
            find: r.find.chars().take(200).collect(),
            replace: r.replace.chars().take(200).collect(),
            is_regex: r.is_regex,
        })
        .collect()
}

fn dedup_growth_account_ids(ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub(crate) fn validate_optional_hhmm_window(
    start: &Option<String>,
    end: &Option<String>,
) -> AppResult<(Option<String>, Option<String>)> {
    let st = start
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let ed = end
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if st.is_some() != ed.is_some() {
        return Err(AppError::bad_request("活跃时段需同时填写开始和结束时间"));
    }
    let parse_strict_hhmm = |raw: &str| -> AppResult<String> {
        let bytes = raw.as_bytes();
        if bytes.len() != 5
            || !bytes[0].is_ascii_digit()
            || !bytes[1].is_ascii_digit()
            || bytes[2] != b':'
            || !bytes[3].is_ascii_digit()
            || !bytes[4].is_ascii_digit()
        {
            return Err(AppError::bad_request(
                "活跃时段格式无效，需为 HH:MM（如 09:00 ~ 22:30）",
            ));
        }
        let parsed = chrono::NaiveTime::parse_from_str(raw, "%H:%M").map_err(|_| {
            AppError::bad_request("活跃时段格式无效，需为 HH:MM（如 09:00 ~ 22:30）")
        })?;
        Ok(parsed.format("%H:%M").to_string())
    };
    if let (Some(a), Some(b)) = (&st, &ed) {
        return Ok((Some(parse_strict_hhmm(a)?), Some(parse_strict_hhmm(b)?)));
    }
    Ok((None, None))
}

pub(crate) fn relay_preset_allowed_for_principal(
    preset: &RelayPreset,
    principal: &AuthPrincipal,
    allowed_ids: &HashSet<String>,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    let standby = preset.standby_tag.trim().trim_start_matches('#').trim();
    if !standby.is_empty() && !principal.allows_tag(standby) {
        return false;
    }
    let refs: Vec<&str> = preset
        .sources
        .iter()
        .chain(preset.targets.iter())
        .map(|x| x.account_id.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if refs.is_empty() {
        // 严格 fail-closed：未绑定任何账号且未绑定合法授权热备标签的全局模板不对标签隔离角色开放
        return !standby.is_empty();
    }
    refs.into_iter().all(|id| allowed_ids.contains(id))
}

pub(crate) fn relay_preset_allowed_with_storage(
    preset: &RelayPreset,
    principal: &AuthPrincipal,
    allowed_ids: &HashSet<String>,
    storage: &crate::storage::Storage,
) -> bool {
    if !principal.is_account_scoped() {
        return true;
    }
    let bot_id = preset.publish_bot_id.trim();
    if !bot_id.is_empty() {
        match storage.get_managed_bot(bot_id) {
            Ok(Some(bot)) => {
                if !crate::api::bots::principal_allows_bot(principal, &bot) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    if preset.sources.is_empty()
        && preset.targets.is_empty()
        && preset.standby_tag.trim().is_empty()
        && !bot_id.is_empty()
    {
        return true;
    }
    relay_preset_allowed_for_principal(preset, principal, allowed_ids)
}

/// 列出可复用频道搬运方案预设（遵守账号标签分组隔离）。
pub async fn list_relay_presets(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<Vec<RelayPreset>>> {
    let list = state.storage.list_relay_presets()?;
    if !principal.is_account_scoped() {
        return Ok(Json(list));
    }
    let allowed_ids: HashSet<String> = state
        .storage
        .list_accounts()?
        .into_iter()
        .filter(|a| principal.allows_account(a))
        .map(|a| a.id)
        .collect();
    Ok(Json(
        list.into_iter()
            .filter(|p| {
                relay_preset_allowed_with_storage(p, &principal, &allowed_ids, &state.storage)
            })
            .collect(),
    ))
}

/// 保存或更新一条频道搬运方案预设。
pub async fn save_relay_preset(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveRelayPresetReq>,
) -> AppResult<Json<RelayPreset>> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写搬运预设方案名称"));
    }
    if req.sources.len() > 500 || req.targets.len() > 500 {
        return Err(AppError::bad_request("搬运预设的源或目标列表单次最多提交 500 项"));
    }
    if req.include_keywords.len() > 500 || req.exclude_keywords.len() > 500 {
        return Err(AppError::bad_request("关键词白名单或排除词单次最多提交 500 条"));
    }
    if req.replacements.len() > 200 {
        return Err(AppError::bad_request("文本替换规则单次最多提交 200 条"));
    }
    if req.publish_bot_targets.len() > 500 {
        return Err(AppError::bad_request("Bot 协同发布目标列表单次最多提交 500 项"));
    }
    let mut seen_acc = HashSet::new();
    let all_acc_ids: Vec<String> = req
        .sources
        .iter()
        .chain(req.targets.iter())
        .map(|x| x.account_id.trim().to_string())
        .filter(|s| !s.is_empty() && seen_acc.insert(s.clone()))
        .collect();
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &all_acc_ids)?;

    let now = crate::storage::now_str();
    let explicit_id: Option<String> = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(128).collect());
    const MAX_RELAY_PRESETS: usize = 500;
    let all_existing = state.storage.list_relay_presets()?;
    let existing = explicit_id
        .as_ref()
        .and_then(|eid| all_existing.iter().find(|p| p.id == *eid).cloned());
    if existing.is_none() && all_existing.len() >= MAX_RELAY_PRESETS {
        return Err(AppError::bad_request(format!(
            "频道搬运预设数量已达上限（最多 {MAX_RELAY_PRESETS} 条），请先清理闲置预设后再新增"
        )));
    }
    let preset_id = explicit_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let Some(ref prev) = existing {
        if principal.is_account_scoped() {
            let allowed_ids: HashSet<String> = state
                .storage
                .list_accounts()?
                .into_iter()
                .filter(|a| principal.allows_account(a))
                .map(|a| a.id)
                .collect();
            if !relay_preset_allowed_with_storage(prev, &principal, &allowed_ids, &state.storage) {
                return Err(AppError::forbidden("无权覆盖其他分组的频道搬运预设方案"));
            }
        }
    }
    let standby_tag: String = req
        .standby_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.standby_tag.trim().is_empty() && standby_tag.is_empty() {
        return Err(AppError::bad_request(
            "搬运预设中的热备标签池格式无效（请勿仅包含 # 或控制字符；不启用热备请留空）",
        ));
    }
    if !standby_tag.is_empty() && !principal.allows_tag(&standby_tag) {
        return Err(AppError::forbidden(format!(
            "当前账号无权在搬运预设中绑定未授权热备标签池「#{standby_tag}」"
        )));
    }
    let (active_start, active_end) =
        validate_optional_hhmm_window(&req.active_start, &req.active_end)?;
    let created_at = existing
        .map(|p| p.created_at)
        .unwrap_or_else(|| now.clone());
    let mut seen_src = HashSet::new();
    let clean_sources: Vec<BroadcastTarget> = req
        .sources
        .into_iter()
        .map(|mut s| {
            s.account_id = s.account_id.trim().to_string();
            if s.topic_id.is_some_and(|v| v <= 0) {
                s.topic_id = None;
            }
            s
        })
        .filter(|s| {
            !s.account_id.is_empty()
                && s.group_id != 0
                && s.group_id != i64::MIN
                && seen_src.insert((s.account_id.clone(), s.group_id, s.topic_id))
        })
        .take(20)
        .collect();
    let distinct_src_accs: HashSet<&str> = clean_sources
        .iter()
        .map(|s| s.account_id.as_str())
        .collect();
    if distinct_src_accs.len() > 1 {
        return Err(AppError::bad_request(
            "单条频道搬运预设的监听源频道需归属同一读取账号（请勿混选多个读取账号的源频道）",
        ));
    }
    let mut seen_tgt = HashSet::new();
    let clean_targets: Vec<BroadcastTarget> = req
        .targets
        .into_iter()
        .map(|mut t| {
            t.account_id = t.account_id.trim().to_string();
            if t.topic_id.is_some_and(|v| v <= 0) {
                t.topic_id = None;
            }
            t
        })
        .filter(|t| {
            !t.account_id.is_empty()
                && t.group_id != 0
                && t.group_id != i64::MIN
                && seen_tgt.insert((t.account_id.clone(), t.group_id, t.topic_id))
        })
        .take(50)
        .collect();
    let publish_bot_id = req.publish_bot_id.trim().to_string();
    let publish_bot_targets = normalize_bot_relay_targets(&req.publish_bot_targets);
    let publish_bot_buttons = validate_inline_buttons(&req.publish_bot_buttons)?;
    if !publish_bot_id.is_empty() {
        let bot = state
            .storage
            .get_managed_bot(&publish_bot_id)?
            .ok_or_else(|| AppError::bad_request("选择的协同发布 Bot 不存在"))?;
        if !crate::api::bots::principal_allows_bot(&principal, &bot) {
            return Err(AppError::forbidden(
                "当前角色受账号分组隔离约束，无权绑定未授权分组下的托管 Bot",
            ));
        }
    }
    if principal.is_account_scoped()
        && clean_sources.is_empty()
        && clean_targets.is_empty()
        && standby_tag.is_empty()
        && publish_bot_id.is_empty()
    {
        return Err(AppError::bad_request(
            "当前角色受账号分组隔离约束，保存搬运预设至少需绑定 1 个源/目标频道、授权 Bot 或授权热备标签",
        ));
    }
    if !publish_bot_id.is_empty() && !clean_sources.is_empty() && !publish_bot_targets.is_empty() {
        let bot_loops = find_bot_relay_self_loop_with_storage(
            &state.storage,
            &clean_sources,
            &publish_bot_targets,
        );
        if !bot_loops.is_empty() {
            return Err(AppError::bad_request(format!(
                "Bot 协同发布目标（{}）与监听源频道重叠，为防止 7×24 死循环自转发已拦截",
                bot_loops.join("、")
            )));
        }
    }
    if !clean_sources.is_empty() && !clean_targets.is_empty() {
        let self_overlaps = find_self_relay_overlap(&clean_sources, &clean_targets);
        if !self_overlaps.is_empty() {
            let names: Vec<String> = self_overlaps
                .iter()
                .take(3)
                .map(|(_, title)| format!("「{title}」"))
                .collect();
            let extra = if self_overlaps.len() > 3 {
                format!(" 等 {} 个", self_overlaps.len())
            } else {
                String::new()
            };
            return Err(AppError::bad_request(format!(
                "监听源与发布目标存在相同频道/群组（{}{}），为防止 7×24 死循环自转发已拦截，请先移除冲突项再保存预设",
                names.join("、"),
                extra
            )));
        }
    }
    let send_interval = req.send_interval.min(3600);
    let clean_replacements = clean_bounded_replacements(req.replacements, 40);
    validate_relay_replacements(&clean_replacements)?;
    let clean_name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect::<String>()
        .trim()
        .to_string();
    if clean_name.is_empty() {
        return Err(AppError::bad_request("请填写搬运预设方案名称"));
    }
    let preset = RelayPreset {
        id: preset_id,
        name: clean_name,
        sources: clean_sources,
        targets: clean_targets,
        poll_interval_secs: req.poll_interval_secs.clamp(5, 3600),
        send_interval,
        send_interval_max: req
            .send_interval_max
            .filter(|&m| m > 0)
            .map(|m| m.clamp(send_interval, 3600)),
        include_keywords: clean_bounded_keywords(req.include_keywords, 50, 120),
        exclude_keywords: clean_bounded_keywords(req.exclude_keywords, 50, 120),
        replacements: clean_replacements,
        strip_links: req.strip_links,
        prepend_header: req.prepend_header.trim().chars().take(500).collect(),
        append_footer: req.append_footer.trim().chars().take(1000).collect(),
        drop_author: req.drop_author,
        ai_rewrite: req.ai_rewrite,
        ai_prompt: req.ai_prompt.trim().chars().take(1200).collect(),
        no_webpage: req.no_webpage,
        silent: req.silent,
        active_start,
        active_end,
        standby_tag,
        backfill_count: req.backfill_count.min(30),
        skip_forwarded: req.skip_forwarded,
        skip_media_only: req.skip_media_only,
        require_media: req.require_media,
        dedup_window_mins: req.dedup_window_mins.min(10080),
        min_text_len: req.min_text_len.min(2000),
        publish_bot_id,
        publish_bot_targets,
        publish_bot_buttons,
        publish_bot_protect_content: req.publish_bot_protect_content,
        publish_bot_pin_after_send: req.publish_bot_pin_after_send,
        publish_bot_auto_delete_after_mins: req.publish_bot_auto_delete_after_mins.min(1440),
        created_at,
        updated_at: now,
    };
    state.storage.upsert_relay_preset(&preset)?;
    state.tasks.append_audit_log(
        "-",
        "保存搬运预设",
        "成功",
        &preset.name,
        &principal.username,
    );
    Ok(Json(preset))
}

/// 删除指定的频道搬运方案预设。
pub async fn delete_relay_preset(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let existing = state
        .storage
        .list_relay_presets()?
        .into_iter()
        .find(|p| p.id == id);
    if principal.is_account_scoped() {
        let allowed_ids: HashSet<String> = state
            .storage
            .list_accounts()?
            .into_iter()
            .filter(|a| principal.allows_account(a))
            .map(|a| a.id)
            .collect();
        if let Some(ref prev) = existing {
            if !relay_preset_allowed_with_storage(prev, &principal, &allowed_ids, &state.storage) {
                return Err(AppError::forbidden("无权删除其他分组的频道搬运预设方案"));
            }
        }
    }
    let ok = state.storage.delete_relay_preset(&id)?;
    if !ok {
        return Err(AppError::not_found("搬运预设方案不存在"));
    }
    let name = existing.map(|p| p.name).unwrap_or(id);
    state.tasks.append_audit_log(
        "-",
        "删除搬运预设",
        "成功",
        &format!("已删除搬运预设「{name}」"),
        &principal.username,
    );
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ---------- 1. 7x24 Channel / Group Auto-Relay ----------

#[derive(Debug, Default, Deserialize)]
pub struct CreateRelayReq {
    pub name: Option<String>,
    pub sources: Vec<BroadcastTarget>,
    #[serde(default)]
    pub targets: Vec<BroadcastTarget>,
    #[serde(default = "default_poll_15")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_iv_3")]
    pub send_interval: u64,
    #[serde(default)]
    pub send_interval_max: Option<u64>,
    #[serde(default)]
    pub include_keywords: Vec<String>,
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    #[serde(default)]
    pub replacements: Vec<TextReplacementRule>,
    #[serde(default)]
    pub strip_links: bool,
    #[serde(default)]
    pub prepend_header: String,
    #[serde(default)]
    pub append_footer: String,
    #[serde(default = "default_true_req")]
    pub drop_author: bool,
    #[serde(default)]
    pub ai_rewrite: bool,
    #[serde(default)]
    pub ai_prompt: String,
    #[serde(default)]
    pub no_webpage: bool,
    #[serde(default)]
    pub silent: bool,
    #[serde(default)]
    pub active_start: Option<String>,
    #[serde(default)]
    pub active_end: Option<String>,
    #[serde(default)]
    pub standby_tag: String,
    #[serde(default)]
    pub backfill_count: usize,
    #[serde(default)]
    pub skip_forwarded: bool,
    #[serde(default)]
    pub skip_media_only: bool,
    #[serde(default)]
    pub require_media: bool,
    #[serde(default)]
    pub dedup_window_mins: u64,
    #[serde(default)]
    pub min_text_len: usize,
    #[serde(default)]
    pub publish_bot_id: String,
    #[serde(default)]
    pub publish_bot_targets: Vec<String>,
    #[serde(default)]
    pub publish_bot_buttons: Vec<Vec<BotInlineButton>>,
    #[serde(default)]
    pub publish_bot_protect_content: bool,
    #[serde(default)]
    pub publish_bot_pin_after_send: bool,
    #[serde(default)]
    pub publish_bot_auto_delete_after_mins: u64,
}

fn default_poll_15() -> u64 {
    15
}
fn default_iv_3() -> u64 {
    3
}
fn default_true_req() -> bool {
    true
}

/// 纯函数：检测频道搬运监听源与发布目标之间是否存在相同 `group_id` 的重叠（无论是否跨账号或跨子话题，
/// 因为源轮询会拉取整个频道/群组的新消息，若目标也发回同一 `group_id` 会触发 7×24 死循环自转发）。
/// 返回按目标顺序去重后的 `(group_id, title)` 列表。
pub(crate) fn find_self_relay_overlap(
    sources: &[BroadcastTarget],
    targets: &[BroadcastTarget],
) -> Vec<(i64, String)> {
    let source_gids: HashSet<i64> = sources.iter().map(|s| s.group_id).collect();
    let mut seen = HashSet::new();
    let mut overlaps = Vec::new();
    for t in targets {
        if source_gids.contains(&t.group_id) && seen.insert(t.group_id) {
            let label = if t.group_title.trim().is_empty() {
                sources
                    .iter()
                    .find(|s| s.group_id == t.group_id && !s.group_title.trim().is_empty())
                    .map(|s| s.group_title.trim().to_string())
                    .unwrap_or_else(|| t.group_id.to_string())
            } else {
                t.group_title.trim().to_string()
            };
            overlaps.push((t.group_id, label));
        }
    }
    overlaps
}

pub async fn create_relay_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateRelayReq>,
) -> AppResult<Json<TaskRecord>> {
    if req.publish_bot_targets.len() > 500 {
        return Err(AppError::bad_request("Bot 协同发布目标列表单次最多提交 500 项"));
    }
    let publish_bot_id = req.publish_bot_id.trim().to_string();
    let (publish_bot_targets, publish_bot_buttons) = if publish_bot_id.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        (
            normalize_bot_relay_targets(&req.publish_bot_targets),
            validate_inline_buttons(&req.publish_bot_buttons)?,
        )
    };
    let has_bot_publish = !publish_bot_id.is_empty() && !publish_bot_targets.is_empty();
    if !publish_bot_id.is_empty() {
        let bot = state
            .storage
            .get_managed_bot(&publish_bot_id)?
            .ok_or_else(|| AppError::bad_request("选择的协同发布 Bot 不存在"))?;
        if !crate::api::bots::principal_allows_bot(&principal, &bot) {
            return Err(AppError::forbidden(
                "当前账号受分组标签隔离约束，无权使用该托管 Bot 发布",
            ));
        }
        if bot.token.trim().is_empty() || bot.status == "Token异常" {
            return Err(AppError::bad_request(format!(
                "所选协同发布 Bot「{}」Token 已失效或未配置，请先在「Bot 矩阵」更换有效 Token 并核验后再启动搬运",
                bot.display_label()
            )));
        }
        if publish_bot_targets.is_empty() {
            return Err(AppError::bad_request(
                "已启用托管 Bot 协同发布，请至少填写 1 个有效的目标频道/群组（@channel 或 -100...）",
            ));
        }
    }
    if req.sources.is_empty() {
        return Err(AppError::bad_request("请至少选择一个监听源频道 / 群组"));
    }
    if req.targets.is_empty() && !has_bot_publish {
        return Err(AppError::bad_request(
            "请至少选择一个个人号发布目标，或启用「托管 Bot 协同发布」并填写目标频道",
        ));
    }
    if req.sources.len() > 500 || req.targets.len() > 500 {
        return Err(AppError::bad_request("频道搬运的源或目标列表单次最多提交 500 项"));
    }
    if req.include_keywords.len() > 500 || req.exclude_keywords.len() > 500 {
        return Err(AppError::bad_request("关键词白名单或排除词单次最多提交 500 条"));
    }
    if req.replacements.len() > 200 {
        return Err(AppError::bad_request("文本替换规则单次最多提交 200 条"));
    }
    let submitted_acc_ids: Vec<String> = dedup_growth_account_ids(
        &req.sources
            .iter()
            .chain(req.targets.iter())
            .map(|x| x.account_id.clone())
            .collect::<Vec<_>>(),
    );
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &submitted_acc_ids)?;
    let normalized_sources: Vec<BroadcastTarget> = req
        .sources
        .into_iter()
        .map(|mut s| {
            s.account_id = s.account_id.trim().to_string();
            if s.topic_id.is_some_and(|v| v <= 0) {
                s.topic_id = None;
            }
            s
        })
        .filter(|s| !s.account_id.is_empty() && s.group_id != 0 && s.group_id != i64::MIN)
        .collect();
    let Some(primary_reader) = normalized_sources.first().map(|s| s.account_id.clone()) else {
        return Err(AppError::bad_request("请至少选择一个监听源频道 / 群组"));
    };
    if normalized_sources
        .iter()
        .any(|s| s.account_id != primary_reader)
    {
        return Err(AppError::bad_request(
            "单条频道搬运任务的监听源频道需归属同一读取账号，请勿混选多个读取账号的源频道",
        ));
    }
    let mut seen_src = HashSet::new();
    let sources: Vec<BroadcastTarget> = normalized_sources
        .into_iter()
        .filter(|s| seen_src.insert((s.account_id.clone(), s.group_id, s.topic_id)))
        .take(20)
        .collect();
    let mut seen_tgt = HashSet::new();
    let targets: Vec<BroadcastTarget> = req
        .targets
        .into_iter()
        .map(|mut t| {
            t.account_id = t.account_id.trim().to_string();
            if t.topic_id.is_some_and(|v| v <= 0) {
                t.topic_id = None;
            }
            t
        })
        .filter(|t| {
            !t.account_id.is_empty()
                && t.group_id != 0
                && t.group_id != i64::MIN
                && seen_tgt.insert((t.account_id.clone(), t.group_id, t.topic_id))
        })
        .take(50)
        .collect();
    if sources.is_empty() {
        return Err(AppError::bad_request("请至少选择一个监听源频道 / 群组"));
    }
    if targets.is_empty() && !has_bot_publish {
        return Err(AppError::bad_request(
            "请至少选择一个搬运发布的目标频道 / 群组（或启用托管 Bot 协同发布）",
        ));
    }
    if !publish_bot_targets.is_empty() {
        let bot_loops = find_bot_relay_self_loop_with_storage(
            &state.storage,
            &sources,
            &publish_bot_targets,
        );
        if !bot_loops.is_empty() {
            return Err(AppError::bad_request(format!(
                "Bot 协同发布目标（{}）与监听源频道重叠，为防止 7×24 死循环自转发已拦截",
                bot_loops.join("、")
            )));
        }
    }
    let self_overlaps = find_self_relay_overlap(&sources, &targets);
    if !self_overlaps.is_empty() {
        let names: Vec<String> = self_overlaps
            .iter()
            .take(3)
            .map(|(_, title)| format!("「{title}」"))
            .collect();
        let extra = if self_overlaps.len() > 3 {
            format!(" 等 {} 个", self_overlaps.len())
        } else {
            String::new()
        };
        return Err(AppError::bad_request(format!(
            "监听源与发布目标存在相同频道/群组（{}{}），为防止 7×24 死循环自转发已拦截，请先从发布目标中移除冲突项",
            names.join("、"),
            extra
        )));
    }
    // 预检近 7 日禁言/拒发账本：若全部账号发布目标均被禁言且未启用 Bot 协同发布，启动前即拦截防止空转
    if !targets.is_empty() && !has_bot_publish {
        let wb_map = state.storage.get_engage_write_blocks();
        let blocked = crate::tasks::workers::find_relay_write_blocked_targets(
            &targets,
            &wb_map,
        );
        if blocked.len() == targets.len() {
            let sample: Vec<String> = blocked
                .iter()
                .take(3)
                .map(|(_, _, title, reason)| format!("「{title}」({reason})"))
                .collect();
            return Err(AppError::bad_request(format!(
                "所选全部 {} 个发布目标均命中近 7 日禁言/拒发账本（{}），请先前往「群组资产库」解除标记或更换可发言账号",
                blocked.len(),
                sample.join("、")
            )));
        }
    }

    let poll_interval_secs = req.poll_interval_secs.clamp(5, 3600);
    let send_interval = req.send_interval.min(3600);
    let send_interval_max = req
        .send_interval_max
        .filter(|&m| m > 0)
        .map(|m| m.clamp(send_interval, 3600));
    let (active_start, active_end) =
        validate_optional_hhmm_window(&req.active_start, &req.active_end)?;

    let standby_tag: String = req
        .standby_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.standby_tag.trim().is_empty() && standby_tag.is_empty() {
        return Err(AppError::bad_request(
            "热备替补标签池格式无效（请勿仅包含 # 或控制字符；不启用热备请留空）",
        ));
    }
    if !standby_tag.is_empty() && !principal.allows_tag(&standby_tag) {
        return Err(AppError::forbidden(format!(
            "当前账号无权绑定未授权的热备标签池「#{standby_tag}」"
        )));
    }
    let src_cnt = sources.len();
    let tgt_cnt = targets.len() + publish_bot_targets.len();
    let clean_replacements = clean_bounded_replacements(req.replacements, 40);
    validate_relay_replacements(&clean_replacements)?;
    let cfg = ChannelRelayTaskConfig {
        sources,
        targets,
        poll_interval_secs,
        send_interval,
        send_interval_max,
        include_keywords: clean_bounded_keywords(req.include_keywords, 50, 120),
        exclude_keywords: clean_bounded_keywords(req.exclude_keywords, 50, 120),
        replacements: clean_replacements,
        strip_links: req.strip_links,
        prepend_header: req.prepend_header.trim().chars().take(500).collect(),
        append_footer: req.append_footer.trim().chars().take(1000).collect(),
        drop_author: req.drop_author,
        ai_rewrite: req.ai_rewrite,
        ai_prompt: req.ai_prompt.trim().chars().take(1200).collect(),
        no_webpage: req.no_webpage,
        silent: req.silent,
        active_start,
        active_end,
        standby_tag,
        backfill_count: req.backfill_count.min(30),
        skip_forwarded: req.skip_forwarded,
        skip_media_only: req.skip_media_only,
        require_media: req.require_media,
        dedup_window_mins: req.dedup_window_mins.min(10080),
        min_text_len: req.min_text_len.min(2000),
        publish_bot_id,
        publish_bot_targets,
        publish_bot_buttons,
        publish_bot_protect_content: req.publish_bot_protect_content,
        publish_bot_pin_after_send: req.publish_bot_pin_after_send,
        publish_bot_auto_delete_after_mins: req.publish_bot_auto_delete_after_mins.min(1440),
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
        .unwrap_or_else(|| format!("频道搬运 ({src_cnt}源→{tgt_cnt}目标)"));
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::ChannelRelay,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        0,
    )?;
    state.tasks.append_audit_log(
        "-",
        "创建频道实时搬运",
        "成功",
        &format!("{name}（轮询 {poll_interval_secs}s）"),
        &principal.username,
    );
    Ok(Json(task))
}

#[derive(Debug, Deserialize)]
pub struct PreviewRelayReq {
    pub sample_text: String,
    #[serde(default)]
    pub source_title: String,
    #[serde(default)]
    pub include_keywords: Vec<String>,
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    #[serde(default)]
    pub replacements: Vec<TextReplacementRule>,
    #[serde(default)]
    pub strip_links: bool,
    #[serde(default)]
    pub prepend_header: String,
    #[serde(default)]
    pub append_footer: String,
    #[serde(default)]
    pub ai_rewrite: bool,
    #[serde(default)]
    pub ai_prompt: String,
    #[serde(default)]
    pub skip_forwarded: bool,
    #[serde(default)]
    pub skip_media_only: bool,
    #[serde(default)]
    pub require_media: bool,
    #[serde(default)]
    pub min_text_len: usize,
    #[serde(default)]
    pub sample_is_forwarded: bool,
    #[serde(default)]
    pub sample_has_media: bool,
}

/// 在线测试频道搬运的过滤规则、文本替换、外链剥离、品牌尾巴与可选 AI 洗稿效果（不触发真实发送）。
pub async fn preview_relay_pipeline(
    State(state): State<AppState>,
    Json(req): Json<PreviewRelayReq>,
) -> AppResult<Json<serde_json::Value>> {
    let sample = req.sample_text.trim();
    if sample.is_empty() && !req.sample_has_media {
        return Err(AppError::bad_request("请先粘贴一条源频道示例文案（或勾选「含媒体附件」）再测试"));
    }
    if sample.chars().count() > 32_768 {
        return Err(AppError::bad_request("测试示例文案不能超过 32768 字符"));
    }
    if req.include_keywords.len() > 500 || req.exclude_keywords.len() > 500 {
        return Err(AppError::bad_request("关键词白名单或排除词单次最多提交 500 条"));
    }
    if req.replacements.len() > 200 {
        return Err(AppError::bad_request("文本替换规则单次最多提交 200 条"));
    }
    let clean_include = clean_bounded_keywords(req.include_keywords, 50, 120);
    let clean_exclude = clean_bounded_keywords(req.exclude_keywords, 50, 120);
    let clean_replacements = clean_bounded_replacements(req.replacements, 40);
    validate_relay_replacements(&clean_replacements)?;
    let clean_header: String = req.prepend_header.trim().chars().take(500).collect();
    let clean_footer: String = req.append_footer.trim().chars().take(1000).collect();
    let clean_ai_prompt: String = req.ai_prompt.trim().chars().take(1200).collect();
    let min_text_len = req.min_text_len.min(2000);
    let max_utf16_len = if req.sample_has_media { 1024 } else { 4096 };
    if let Some(skip_reason) = should_skip_relay_content_ext(
        sample,
        req.sample_has_media,
        req.sample_is_forwarded,
        req.skip_forwarded,
        req.skip_media_only,
        req.require_media,
    ) {
        return Ok(Json(serde_json::json!({
            "passed": false,
            "modified": false,
            "output_text": "",
            "utf16_len": 0,
            "max_utf16_len": max_utf16_len,
            "truncated": false,
            "ai_used": false,
            "ai_error": serde_json::Value::Null,
            "reason": skip_reason,
        })));
    }
    let src_title: String = if req.source_title.trim().is_empty() {
        "示例源频道".to_string()
    } else {
        req.source_title.trim().chars().take(120).collect()
    };
    let Some((mut body_text, mut modified)) = apply_relay_body_pipeline(
        sample,
        &clean_include,
        &clean_exclude,
        &clean_replacements,
        req.strip_links,
    ) else {
        return Ok(Json(serde_json::json!({
            "passed": false,
            "modified": false,
            "output_text": "",
            "utf16_len": 0,
            "max_utf16_len": max_utf16_len,
            "truncated": false,
            "ai_used": false,
            "ai_error": serde_json::Value::Null,
            "reason": "未通过关键词白名单或命中了广告/排除词，该帖将被自动跳过",
        })));
    };

    if min_text_len > 0 && body_text.trim().chars().count() < min_text_len {
        return Ok(Json(serde_json::json!({
            "passed": false,
            "modified": modified,
            "output_text": "",
            "utf16_len": 0,
            "max_utf16_len": max_utf16_len,
            "truncated": false,
            "ai_used": false,
            "ai_error": serde_json::Value::Null,
            "reason": format!(
                "清洗后正文仅 {} 字，低于最短字数门槛（{min_text_len} 字），该帖将被自动跳过",
                body_text.trim().chars().count()
            ),
        })));
    }

    let mut ai_used = false;
    let mut ai_error: Option<String> = None;
    if req.ai_rewrite && !body_text.trim().is_empty() {
        let settings = state.storage.get_settings()?;
        match crate::notify::rewrite_relay_text_with_ai(&settings, &body_text, &clean_ai_prompt).await
        {
            Ok(rewritten) if !rewritten.trim().is_empty() => {
                body_text = rewritten;
                modified = true;
                ai_used = true;
            }
            Err(e) => {
                ai_error = Some(e.to_string());
            }
            _ => {}
        }
    }

    let rendered_header = render_relay_footer(&clean_header, &src_title);
    let rendered_footer = render_relay_footer(&clean_footer, &src_title);
    let (raw_combined, affix_modified) =
        combine_relay_affixes(&rendered_header, &body_text, &rendered_footer);
    if affix_modified {
        modified = true;
    }
    let truncated = raw_combined.trim().encode_utf16().count() > max_utf16_len;
    let output_text = if truncated {
        modified = true;
        fit_relay_text_with_affixes(&rendered_header, &body_text, &rendered_footer, max_utf16_len)
    } else {
        raw_combined
    };
    let utf16_len = output_text.encode_utf16().count();

    Ok(Json(serde_json::json!({
        "passed": true,
        "modified": modified,
        "output_text": output_text,
        "utf16_len": utf16_len,
        "max_utf16_len": max_utf16_len,
        "truncated": truncated,
        "ai_used": ai_used,
        "ai_error": ai_error,
        "reason": if truncated {
            format!(
                "通过过滤；因超出 Telegram {} 上限（{max_utf16_len} UTF-16），已自动裁剪正文并保留品牌尾巴",
                if req.sample_has_media { "媒体配文" } else { "纯文本" }
            )
        } else if ai_used {
            "通过过滤并已完成 AI 洗稿改写".to_string()
        } else if modified {
            "通过过滤并已应用文本替换 / 外链剥离 / 品牌尾巴".to_string()
        } else {
            "通过过滤（文案无改动，同号搬运将走原生无痕转发）".to_string()
        },
    })))
}

// ---------- 2. Group Member Inviter (Multi-Format & Multi-Group Rotation) ----------

#[derive(Debug, Deserialize)]
pub struct StartInviteReq {
    pub name: Option<String>,
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub group_link: String,
    #[serde(default)]
    pub group_links: Vec<String>,
    pub targets: Vec<String>,
    #[serde(default = "default_inv_20")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
    #[serde(default = "default_inv_limit_20")]
    pub daily_limit_per_account: usize,
    #[serde(default)]
    pub standby_tag: String,
    #[serde(default = "default_true_req")]
    pub cleanup_imported_contacts: bool,
    #[serde(default)]
    pub fallback_dm_text: String,
}

fn default_inv_20() -> u64 {
    20
}
fn default_inv_limit_20() -> usize {
    20
}

#[derive(Debug, Deserialize)]
pub struct PrecheckInviteTargetsReq {
    #[serde(default)]
    pub targets: Vec<String>,
}

/// 离线预检批量拉群目标名单：自动识别 `@username` / `t.me/...` / `+国际手机号` / `TG UID`（含 `uid:...:ah:...:acc:...` 令牌），
/// 并交叉核对本地 CRM 线索池与全局防重黑名单，给出可一键剔除风险目标的清洗结果。
pub async fn precheck_invite_targets_handler(
    State(state): State<AppState>,
    Json(req): Json<PrecheckInviteTargetsReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.targets.len() > 20_000 {
        return Err(AppError::bad_request("单次预检拉群目标最多支持 20000 行"));
    }
    let blacklist_uids: HashSet<i64> = state
        .storage
        .dedup_list_filtered(None, Some("blacklist"), 20_000)
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.user_id)
        .collect();
    let crm_leads = state
        .storage
        .list_leads(None, None, None, 20_000)
        .unwrap_or_default();
    let mut crm_by_uid: HashMap<i64, String> = HashMap::with_capacity(crm_leads.len());
    let mut crm_by_username: HashMap<String, (i64, String)> = HashMap::new();
    let mut crm_by_phone: HashMap<String, (i64, String)> = HashMap::new();
    for lead in crm_leads {
        let st = lead.status.trim().to_ascii_lowercase();
        if lead.user_id > 0 {
            crm_by_uid.insert(lead.user_id, st.clone());
        }
        if let Some(u) = extract_clean_username(&lead.username) {
            crm_by_username.insert(u.to_ascii_lowercase(), (lead.user_id, st.clone()));
        }
        if !lead.phone.trim().is_empty() {
            if let Ok(p) = normalize_e164_phone_with_default_cc(&lead.phone, "") {
                crm_by_phone.insert(p, (lead.user_id, st));
            }
        }
    }

    let mut seen = HashSet::new();
    let mut clean_targets = Vec::new();
    let mut clean_targets_safe = Vec::new();
    let mut usernames = 0usize;
    let mut phones = 0usize;
    let mut uids = 0usize;
    let mut uids_with_hash = 0usize;
    let mut duplicates = 0usize;
    let mut invalid_count = 0usize;
    let mut already_in_crm_count = 0usize;
    let mut blacklisted_count = 0usize;
    let mut ignored_crm_count = 0usize;
    let mut invalid_samples = Vec::new();
    let mut non_empty_lines = 0usize;

    for raw in &req.targets {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        non_empty_lines += 1;
        match parse_invite_target_entry(trimmed) {
            Some(parsed) => {
                let key = parsed.canonical_key();
                if !seen.insert(key) {
                    duplicates += 1;
                    continue;
                }
                if clean_targets.len() >= 5_000 {
                    continue;
                }
                let mut matched_uid: Option<i64> = None;
                let mut crm_status: Option<&str> = None;
                match &parsed {
                    InviteTargetKind::Username(u) => {
                        usernames += 1;
                        if let Some((uid, st)) = crm_by_username.get(&u.to_ascii_lowercase()) {
                            matched_uid = Some(*uid);
                            crm_status = Some(st.as_str());
                        }
                    }
                    InviteTargetKind::Phone(p) => {
                        phones += 1;
                        if let Some((uid, st)) = crm_by_phone.get(p) {
                            matched_uid = Some(*uid);
                            crm_status = Some(st.as_str());
                        }
                    }
                    InviteTargetKind::UserId { uid, access_hash, .. } => {
                        uids += 1;
                        if access_hash.is_some() {
                            uids_with_hash += 1;
                        }
                        matched_uid = Some(*uid);
                        if let Some(st) = crm_by_uid.get(uid) {
                            crm_status = Some(st.as_str());
                        }
                    }
                }
                let is_in_crm = crm_status.is_some();
                let is_ignored = crm_status == Some("ignored");
                let is_blacklisted = matched_uid.is_some_and(|id| blacklist_uids.contains(&id));
                if is_in_crm {
                    already_in_crm_count += 1;
                }
                if is_ignored {
                    ignored_crm_count += 1;
                }
                if is_blacklisted {
                    blacklisted_count += 1;
                }
                let serialized = serialize_invite_target_entry(&parsed);
                if !is_blacklisted && !is_ignored {
                    clean_targets_safe.push(serialized.clone());
                }
                clean_targets.push(serialized);
            }
            None => {
                invalid_count += 1;
                if invalid_samples.len() < 15 {
                    invalid_samples.push(json!({
                        "raw": trimmed.chars().take(80).collect::<String>(),
                        "reason": "无法识别为 @用户名、t.me/链接、+国际手机号或合法 TG UID"
                    }));
                }
            }
        }
    }

    Ok(Json(json!({
        "ok": true,
        "total_lines": non_empty_lines,
        "valid_unique": clean_targets.len(),
        "usernames": usernames,
        "phones": phones,
        "uids": uids,
        "uids_with_hash": uids_with_hash,
        "duplicates": duplicates,
        "invalid_count": invalid_count,
        "already_in_crm_count": already_in_crm_count,
        "blacklisted_count": blacklisted_count,
        "ignored_crm_count": ignored_crm_count,
        "invalid_samples": invalid_samples,
        "clean_targets": clean_targets,
        "clean_targets_safe": clean_targets_safe,
    })))
}

pub async fn start_invite_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<StartInviteReq>,
) -> AppResult<Json<TaskRecord>> {
    if req.account_ids.len() > 500 {
        return Err(AppError::bad_request("单次批量拉人进群最多支持 500 个操作账号"));
    }
    if req.targets.len() > 20_000 {
        return Err(AppError::bad_request("单次提交待拉入目标最多支持 20000 条"));
    }
    if req.group_links.len() > 50 {
        return Err(AppError::bad_request("单次提交目标群组数量过多（上限 20 个不同群组）"));
    }
    let account_ids = dedup_growth_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个用于拉人的健康操作账号"));
    }

    // 合并并校验单群 `group_link` 与多群轮询 `group_links`
    let mut raw_groups: Vec<String> = req
        .group_links
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let primary_raw = req.group_link.trim();
    if !primary_raw.is_empty() {
        raw_groups.insert(0, primary_raw.to_string());
    }
    let mut seen_groups = HashSet::new();
    let mut group_links = Vec::new();
    for g in raw_groups {
        if g.chars().count() > 256 {
            return Err(AppError::bad_request("目标群组链接或标识长度不能超过 256 字符"));
        }
        let dedup_key = if let Some(gid) = crate::tasks::workers::parse_invite_group_id(&g) {
            format!("id:{gid}")
        } else if let Some(uname) = extract_clean_username(&g) {
            format!("u:{}", uname.to_ascii_lowercase())
        } else {
            return Err(AppError::bad_request(format!(
                "目标群组标识「{g}」无效：请填写有效的公开群 @用户名、t.me/username、t.me/c/<数字ID> 或数字群 ID"
            )));
        };
        if seen_groups.insert(dedup_key) {
            group_links.push(g);
            if group_links.len() >= 20 {
                break;
            }
        }
    }
    if group_links.is_empty() {
        return Err(AppError::bad_request("请至少填写一个目标群组的 @用户名、链接或数字群 ID"));
    }
    let group_link = group_links[0].clone();

    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;

    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for raw in req.targets {
        let Some(parsed) = parse_invite_target_entry(&raw) else {
            continue;
        };
        if seen.insert(parsed.canonical_key()) {
            targets.push(serialize_invite_target_entry(&parsed));
            if targets.len() >= 5_000 {
                break;
            }
        }
    }
    if targets.is_empty() {
        return Err(AppError::bad_request(
            "请至少填写一个有效的待拉入目标（支持 @用户名、t.me/链接、+国际手机号 或 TG UID）",
        ));
    }

    let interval = req.interval.clamp(2, 3600);
    let interval_max = req
        .interval_max
        .filter(|&m| m > 0)
        .map(|m| m.clamp(interval, 3600));
    let standby_tag: String = req
        .standby_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.standby_tag.trim().is_empty() && standby_tag.is_empty() {
        return Err(AppError::bad_request(
            "热备替补标签池格式无效（请勿仅包含 # 或控制字符；不启用热备请留空）",
        ));
    }
    if !standby_tag.is_empty() && !principal.allows_tag(&standby_tag) {
        return Err(AppError::forbidden(format!(
            "当前账号无权绑定未授权的热备标签池「#{standby_tag}」"
        )));
    }
    let fallback_dm_text: String = req
        .fallback_dm_text
        .trim()
        .chars()
        .take(2000)
        .collect::<String>()
        .trim()
        .to_string();

    let total = targets.len();
    let acc_cnt = account_ids.len();
    let grp_cnt = group_links.len();
    let cfg = InviteGroupTaskConfig {
        account_ids,
        group_link: group_link.clone(),
        group_links,
        targets,
        interval,
        interval_max,
        daily_limit_per_account: req.daily_limit_per_account.min(1000),
        standby_tag,
        cleanup_imported_contacts: req.cleanup_imported_contacts,
        fallback_dm_text,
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
        .unwrap_or_else(|| {
            if grp_cnt > 1 {
                format!("批量拉人进群 ({total}人 · {grp_cnt}群轮询)")
            } else {
                format!("批量拉人进群 ({total}人)")
            }
        });
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::InviteGroup,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "创建批量拉人进群",
        "成功",
        &format!(
            "{name} · 目标群 {}{} · {acc_cnt} 号轮询",
            group_link,
            if grp_cnt > 1 {
                format!(" 等 {grp_cnt} 个群")
            } else {
                String::new()
            }
        ),
        &principal.username,
    );
    Ok(Json(task))
}

// ---------- 2b. Batch Phone -> Telegram UID Resolver ----------

#[derive(Debug, Deserialize)]
pub struct PrecheckPhoneResolveReq {
    #[serde(default)]
    pub phones: Vec<String>,
    #[serde(default)]
    pub default_country_code: String,
}

/// 离线预检国际手机号名单：执行 E.164 清洗、自动补齐默认区号、CSV 首列提取与去重，
/// 并交叉核对本地 CRM 线索池、历史筛号结果库与全局黑名单，支持一键剔除已筛/黑名单号码省配额。
pub async fn precheck_phone_resolve_handler(
    State(state): State<AppState>,
    Json(req): Json<PrecheckPhoneResolveReq>,
) -> AppResult<Json<serde_json::Value>> {
    if req.phones.len() > 20_000 {
        return Err(AppError::bad_request("单次预检手机号最多支持 20000 行"));
    }
    let total_lines = req.phones.iter().filter(|s| !s.trim().is_empty()).count();
    let (clean_phones, duplicate_count, invalid_list) =
        parse_batch_phone_targets(&req.phones, &req.default_country_code);
    let invalid_samples: Vec<serde_json::Value> = invalid_list
        .iter()
        .take(15)
        .map(|(raw, reason)| json!({ "raw": raw, "reason": reason }))
        .collect();

    let blacklist_uids: HashSet<i64> = state
        .storage
        .dedup_list_filtered(None, Some("blacklist"), 20_000)
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.user_id)
        .collect();
    let crm_leads = state
        .storage
        .list_leads(None, None, None, 20_000)
        .unwrap_or_default();
    let mut crm_phones: HashSet<String> = HashSet::new();
    let mut blacklisted_phones: HashSet<String> = HashSet::new();
    for lead in crm_leads {
        if lead.phone.trim().is_empty() {
            continue;
        }
        if let Ok(p) = normalize_e164_phone_with_default_cc(&lead.phone, "") {
            crm_phones.insert(p.clone());
            if lead.user_id > 0 && blacklist_uids.contains(&lead.user_id) {
                blacklisted_phones.insert(p);
            }
        }
    }
    let mut resolved_phones: HashSet<String> = HashSet::new();
    if let Ok(all_resolved) = state.storage.list_all_phone_resolve_results() {
        for rows in all_resolved.values() {
            for r in rows {
                if r.status == "matched" || r.status == "not_found" {
                    resolved_phones.insert(r.phone.clone());
                    if r.user_id.is_some_and(|uid| blacklist_uids.contains(&uid)) {
                        blacklisted_phones.insert(r.phone.clone());
                    }
                }
            }
        }
    }

    let mut already_in_crm_count = 0usize;
    let mut already_resolved_count = 0usize;
    let mut blacklisted_count = 0usize;
    let mut fresh_phones: Vec<String> = Vec::with_capacity(clean_phones.len());
    let mut non_blacklisted_phones: Vec<String> = Vec::with_capacity(clean_phones.len());
    for phone in &clean_phones {
        let in_crm = crm_phones.contains(phone);
        let in_hist = resolved_phones.contains(phone);
        let is_bl = blacklisted_phones.contains(phone);
        if in_crm {
            already_in_crm_count += 1;
        }
        if in_hist {
            already_resolved_count += 1;
        }
        if is_bl {
            blacklisted_count += 1;
        } else {
            non_blacklisted_phones.push(phone.clone());
        }
        if !in_crm && !in_hist && !is_bl {
            fresh_phones.push(phone.clone());
        }
    }

    Ok(Json(json!({
        "ok": true,
        "total_lines": total_lines,
        "valid_unique": clean_phones.len(),
        "duplicate_count": duplicate_count,
        "invalid_count": invalid_list.len(),
        "already_in_crm_count": already_in_crm_count,
        "already_resolved_count": already_resolved_count,
        "blacklisted_count": blacklisted_count,
        "invalid_samples": invalid_samples,
        "clean_phones": clean_phones,
        "fresh_phones": fresh_phones,
        "non_blacklisted_phones": non_blacklisted_phones,
    })))
}

#[derive(Debug, Deserialize)]
pub struct StartPhoneResolveReq {
    pub name: Option<String>,
    pub account_ids: Vec<String>,
    pub phones: Vec<String>,
    #[serde(default)]
    pub default_country_code: String,
    #[serde(default = "default_pr_req_batch")]
    pub batch_size: usize,
    #[serde(default = "default_pr_req_iv")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
    #[serde(default = "default_pr_req_limit")]
    pub daily_limit_per_account: usize,
    #[serde(default = "default_pr_req_mode")]
    pub lookup_mode: String,
    #[serde(default = "default_true_req")]
    pub cleanup_contacts: bool,
    #[serde(default = "default_true_req")]
    pub reset_saved_contacts: bool,
    #[serde(default)]
    pub auto_save_leads: bool,
    #[serde(default)]
    pub lead_tag: String,
    #[serde(default)]
    pub standby_tag: String,
}

fn default_pr_req_mode() -> String {
    "import_contacts".to_string()
}

fn default_pr_req_batch() -> usize {
    15
}
fn default_pr_req_iv() -> u64 {
    12
}
fn default_pr_req_limit() -> usize {
    100
}

pub async fn start_phone_resolve_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<StartPhoneResolveReq>,
) -> AppResult<Json<TaskRecord>> {
    if req.account_ids.len() > 500 {
        return Err(AppError::bad_request("单次手机号筛号最多支持 500 个操作账号"));
    }
    if req.phones.len() > 20_000 {
        return Err(AppError::bad_request("单次提交手机号最多支持 20000 行"));
    }
    let account_ids = dedup_growth_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个用于筛号的健康操作账号"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;

    let (clean_phones, _, _) = parse_batch_phone_targets(&req.phones, &req.default_country_code);
    if clean_phones.is_empty() {
        return Err(AppError::bad_request(
            "未解析到任何有效的国际手机号（如 +8613800138000，或填写默认国家区号后输入本地手机号）",
        ));
    }

    let standby_tag: String = req
        .standby_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if !req.standby_tag.trim().is_empty() && standby_tag.is_empty() {
        return Err(AppError::bad_request(
            "热备替补标签池格式无效（请勿仅包含 # 或控制字符；不启用热备请留空）",
        ));
    }
    if !standby_tag.is_empty() && !principal.allows_tag(&standby_tag) {
        return Err(AppError::forbidden(format!(
            "当前账号无权绑定未授权的热备标签池「#{standby_tag}」"
        )));
    }

    let lead_tag: String = req
        .lead_tag
        .trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    let default_cc: String = req
        .default_country_code
        .trim()
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '+')
        .take(8)
        .collect();
    let lookup_mode = normalize_phone_resolve_lookup_mode(&req.lookup_mode).to_string();
    let batch_size = if lookup_mode == "resolve_phone" {
        1
    } else {
        req.batch_size.clamp(1, 50)
    };
    let interval = req.interval.clamp(2, 3600);
    let interval_max = req
        .interval_max
        .filter(|&m| m > 0)
        .map(|m| m.clamp(interval, 3600));
    let daily_limit_per_account = req.daily_limit_per_account.min(5000);

    let total = clean_phones.len();
    let acc_cnt = account_ids.len();
    let cfg = PhoneResolveTaskConfig {
        account_ids,
        phones: clean_phones,
        default_country_code: default_cc,
        batch_size,
        interval,
        interval_max,
        daily_limit_per_account,
        lookup_mode: lookup_mode.clone(),
        cleanup_contacts: req.cleanup_contacts,
        reset_saved_contacts: req.reset_saved_contacts,
        auto_save_leads: req.auto_save_leads,
        lead_tag,
        standby_tag,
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
        .unwrap_or_else(|| {
            if lookup_mode == "resolve_phone" {
                format!("手机号直查 TG UID ({total}个)")
            } else {
                format!("手机号转 TG UID ({total}个)")
            }
        });

    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::PhoneResolve,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "创建手机号转UID任务",
        "成功",
        &format!(
            "{name} · {acc_cnt} 号轮询 · 模式 {} · 每批 {batch_size} 条",
            if lookup_mode == "resolve_phone" {
                "resolvePhone直查"
            } else {
                "importContacts批量"
            }
        ),
        &principal.username,
    );
    Ok(Json(task))
}

fn filter_phone_resolve_rows(
    rows: Vec<PhoneResolveResultRecord>,
    filter: &str,
) -> Vec<PhoneResolveResultRecord> {
    match filter.trim().to_ascii_lowercase().as_str() {
        "matched" => rows.into_iter().filter(|r| r.status == "matched").collect(),
        "with_username" => rows
            .into_iter()
            .filter(|r| r.status == "matched" && !r.username.trim().is_empty())
            .collect(),
        "uid_only" => rows
            .into_iter()
            .filter(|r| r.status == "matched" && r.username.trim().is_empty())
            .collect(),
        "popular" => rows
            .into_iter()
            .filter(|r| r.status == "not_found" && r.popular_importers > 0)
            .collect(),
        "not_found" => rows.into_iter().filter(|r| r.status == "not_found").collect(),
        "failed" => rows.into_iter().filter(|r| r.status == "failed").collect(),
        _ => rows,
    }
}

/// 查询某个手机号转 UID 任务的结构化筛号结果与汇总统计（`GET /api/growth/phone-resolve/{task_id}/results`）。
pub async fn get_phone_resolve_results_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(task_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let task = state
        .storage
        .get_task(&task_id)?
        .ok_or_else(|| AppError::not_found("任务不存在"))?;
    ensure_task_record_allowed(&state, &principal, &task)?;
    if task.kind != TaskKind::PhoneResolve {
        return Err(AppError::bad_request("该任务不是「手机号转 TG UID」任务"));
    }
    let storage = state.storage.clone();
    let tid = task_id.clone();
    let rows = tokio::task::spawn_blocking(move || storage.list_phone_resolve_results(&tid))
        .await
        .map_err(|e| AppError::internal(format!("加载筛号结果线程异常: {e}")))??;

    let mut matched = 0usize;
    let mut with_username = 0usize;
    let mut uid_only = 0usize;
    let mut not_found = 0usize;
    let mut popular_not_found = 0usize;
    let mut failed = 0usize;
    for r in &rows {
        match r.status.as_str() {
            "matched" => {
                matched += 1;
                if r.username.trim().is_empty() {
                    uid_only += 1;
                } else {
                    with_username += 1;
                }
            }
            "not_found" => {
                not_found += 1;
                if r.popular_importers > 0 {
                    popular_not_found += 1;
                }
            }
            _ => failed += 1,
        }
    }
    Ok(Json(json!({
        "ok": true,
        "task_id": task.id,
        "task_name": task.name,
        "task_status": task.status,
        "summary": {
            "total": rows.len(),
            "matched": matched,
            "with_username": with_username,
            "uid_only": uid_only,
            "not_found": not_found,
            "popular_not_found": popular_not_found,
            "failed": failed,
        },
        "results": rows,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct SearchPhoneResolveDirQuery {
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub filter: String,
}

/// 跨全部历史「手机号转 TG UID」任务收集 RBAC 权限范围内的去重档案（按手机号保留最高价值/最新记录：`matched` > `not_found` > `failed`）。
fn collect_scoped_phone_resolve_directory(
    state: &AppState,
    principal: &AuthPrincipal,
) -> AppResult<Vec<PhoneResolveResultRecord>> {
    let allowed_task_ids: Option<HashSet<String>> = if principal.is_account_scoped() {
        let tasks = state.storage.list_tasks(Some(&[TaskKind::PhoneResolve]))?;
        Some(
            tasks
                .into_iter()
                .filter(|t| ensure_task_record_allowed(state, principal, t).is_ok())
                .map(|t| t.id)
                .collect(),
        )
    } else {
        None
    };

    let all_map = state.storage.list_all_phone_resolve_results()?;
    let status_rank = |s: &str| match s {
        "matched" => 3u8,
        "not_found" => 2u8,
        _ => 1u8,
    };
    let mut dedup_by_phone: HashMap<String, PhoneResolveResultRecord> = HashMap::new();
    for (tid, rows) in all_map {
        if let Some(ref allowed) = allowed_task_ids {
            if !allowed.contains(&tid) {
                continue;
            }
        }
        for row in rows {
            let p = row.phone.trim().to_string();
            if p.is_empty() {
                continue;
            }
            let replace = match dedup_by_phone.get(&p) {
                None => true,
                Some(prev) => {
                    let r_new = status_rank(&row.status);
                    let r_old = status_rank(&prev.status);
                    r_new > r_old
                        || (r_new == r_old && row.resolved_at >= prev.resolved_at)
                }
            };
            if replace {
                dedup_by_phone.insert(p, row);
            }
        }
    }

    let mut all_unique: Vec<PhoneResolveResultRecord> = dedup_by_phone.into_values().collect();
    all_unique.sort_by(|a, b| {
        status_rank(&b.status)
            .cmp(&status_rank(&a.status))
            .then_with(|| b.resolved_at.cmp(&a.resolved_at))
    });
    Ok(all_unique)
}

/// 跨全部历史「手机号转 TG UID」任务聚合检索去重档案库（`GET /api/growth/phone-resolve/search`，严守多租户任务权限隔离；按手机号保留最高价值/最新记录）。
pub async fn search_phone_resolve_directory_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<SearchPhoneResolveDirQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let state_clone = state.clone();
    let principal_b = principal.clone();
    let kw = q.q.trim().to_ascii_lowercase();
    let filter = q.filter.trim().to_string();

    let res = tokio::task::spawn_blocking(move || -> AppResult<serde_json::Value> {
        let all_unique = collect_scoped_phone_resolve_directory(&state_clone, &principal_b)?;

        let mut matched = 0usize;
        let mut with_username = 0usize;
        let mut uid_only = 0usize;
        let mut not_found = 0usize;
        let mut popular_not_found = 0usize;
        let mut failed = 0usize;
        for r in &all_unique {
            match r.status.as_str() {
                "matched" => {
                    matched += 1;
                    if r.username.trim().is_empty() {
                        uid_only += 1;
                    } else {
                        with_username += 1;
                    }
                }
                "not_found" => {
                    not_found += 1;
                    if r.popular_importers > 0 {
                        popular_not_found += 1;
                    }
                }
                _ => failed += 1,
            }
        }

        let total_unique = all_unique.len();
        let mut filtered = filter_phone_resolve_rows(all_unique, &filter);
        if !kw.is_empty() {
            filtered.retain(|r| {
                r.phone.to_ascii_lowercase().contains(&kw)
                    || r.user_id.map(|u| u.to_string().contains(&kw)).unwrap_or(false)
                    || r.username.to_ascii_lowercase().contains(&kw)
                    || r.name.to_ascii_lowercase().contains(&kw)
                    || r.resolved_by_account_label.to_ascii_lowercase().contains(&kw)
            });
        }
        filtered.truncate(1000);

        Ok(json!({
            "ok": true,
            "task_id": "__ALL__",
            "task_name": "全部历史筛号库（跨任务去重）",
            "task_status": "汇总档案",
            "summary": {
                "total": total_unique,
                "matched": matched,
                "with_username": with_username,
                "uid_only": uid_only,
                "not_found": not_found,
                "popular_not_found": popular_not_found,
                "failed": failed,
            },
            "results": filtered,
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("检索全局筛号档案库失败: {e}")))??;

    Ok(Json(res))
}

#[derive(Debug, Default, Deserialize)]
pub struct ExportPhoneResolveQuery {
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
}

/// 导出手机号转 UID 任务结果（`GET /api/growth/phone-resolve/{task_id}/export?format=csv|uids&filter=...&q=...`，支持 `task_id=__ALL__` 导出全量跨任务去重档案库）。
pub async fn export_phone_resolve_results_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(task_id): Path<String>,
    Query(q): Query<ExportPhoneResolveQuery>,
) -> AppResult<impl IntoResponse> {
    let is_global_dir = task_id == "__ALL__";
    let task_label = if is_global_dir {
        "全部历史筛号库（跨任务去重）".to_string()
    } else {
        let task = state
            .storage
            .get_task(&task_id)?
            .ok_or_else(|| AppError::not_found("任务不存在"))?;
        ensure_task_record_allowed(&state, &principal, &task)?;
        if task.kind != TaskKind::PhoneResolve {
            return Err(AppError::bad_request("该任务不是「手机号转 TG UID」任务"));
        }
        task.name
    };
    let fmt = q
        .format
        .as_deref()
        .unwrap_or("csv")
        .trim()
        .to_ascii_lowercase();
    let filter = q.filter.unwrap_or_else(|| "all".to_string());
    let kw = q
        .q
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let state_clone = state.clone();
    let principal_b = principal.clone();
    let tid = task_id.clone();
    let rows = tokio::task::spawn_blocking(move || -> AppResult<Vec<PhoneResolveResultRecord>> {
        if is_global_dir {
            collect_scoped_phone_resolve_directory(&state_clone, &principal_b)
        } else {
            state_clone.storage.list_phone_resolve_results(&tid)
        }
    })
    .await
    .map_err(|e| AppError::internal(format!("导出筛号结果线程异常: {e}")))??;
    let mut filtered = filter_phone_resolve_rows(rows, &filter);
    if !kw.is_empty() {
        filtered.retain(|r| {
            r.phone.to_ascii_lowercase().contains(&kw)
                || r.user_id.map(|u| u.to_string().contains(&kw)).unwrap_or(false)
                || r.username.to_ascii_lowercase().contains(&kw)
                || r.name.to_ascii_lowercase().contains(&kw)
                || r.resolved_by_account_label.to_ascii_lowercase().contains(&kw)
        });
    }

    if fmt == "uids" {
        let mut out = String::new();
        let mut count = 0usize;
        for r in &filtered {
            if let Some(uid) = r.user_id {
                out.push_str(&uid.to_string());
                out.push('\n');
                count += 1;
            }
        }
        state.tasks.append_audit_log(
            "-",
            "导出筛号纯UID",
            "成功",
            &format!("任务「{task_label}」导出 {count} 条 TG UID"),
            &principal.username,
        );
        return Ok((
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"tg-uids.txt\"".to_string(),
                ),
            ],
            out,
        ));
    }

    let mut csv = String::from(
        "\u{feff}phone,user_id,access_hash,username,name,premium,activity,popular_importers,status,resolved_by,note,resolved_at\n",
    );
    let count = filtered.len();
    for r in &filtered {
        let uid_s = r.user_id.map(|v| v.to_string()).unwrap_or_default();
        let ah_s = r.access_hash.as_deref().unwrap_or("");
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{},{}\n",
            csv_escape_cell(&r.phone),
            uid_s,
            csv_escape_cell(ah_s),
            csv_escape_cell(&r.username),
            csv_escape_cell(&r.name),
            if r.is_premium { "yes" } else { "no" },
            csv_escape_cell(&r.last_seen_label),
            r.popular_importers,
            csv_escape_cell(&r.status),
            csv_escape_cell(&r.resolved_by_account_label),
            csv_escape_cell(&r.note),
            csv_escape_cell(&r.resolved_at),
        ));
    }
    state.tasks.append_audit_log(
        "-",
        "导出筛号结果CSV",
        "成功",
        &format!("任务「{task_label}」导出 {count} 条筛号记录"),
        &principal.username,
    );
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"phone-resolve-results.csv\"".to_string(),
            ),
        ],
        csv,
    ))
}

#[derive(Debug, Default, Deserialize)]
pub struct SavePhoneResolveLeadsReq {
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub phones: Vec<String>,
}

/// 将手机号转 UID 任务（或 `task_id=__ALL__` 全部历史去重档案库）中已匹配的用户一键写入持久化 CRM 线索池（`POST /api/growth/phone-resolve/{task_id}/save-leads`）。
pub async fn save_phone_resolve_to_leads_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(task_id): Path<String>,
    Json(req): Json<SavePhoneResolveLeadsReq>,
) -> AppResult<Json<serde_json::Value>> {
    let is_global_dir = task_id == "__ALL__";
    let task_label = if is_global_dir {
        "全部历史筛号库（跨任务去重）".to_string()
    } else {
        let task = state
            .storage
            .get_task(&task_id)?
            .ok_or_else(|| AppError::not_found("任务不存在"))?;
        ensure_task_record_allowed(&state, &principal, &task)?;
        if task.kind != TaskKind::PhoneResolve {
            return Err(AppError::bad_request("该任务不是「手机号转 TG UID」任务"));
        }
        task.name
    };
    let clean_tag: String = {
        let t: String = req
            .tag
            .trim()
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect::<String>()
            .trim()
            .to_string();
        if t.is_empty() {
            "手机号筛号".to_string()
        } else {
            t
        }
    };
    let phone_filter: HashSet<String> = req
        .phones
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let state_clone = state.clone();
    let principal_b = principal.clone();
    let tid = task_id.clone();
    let tag_for_blk = clean_tag.clone();
    let saved = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let rows = if is_global_dir {
            collect_scoped_phone_resolve_directory(&state_clone, &principal_b)?
        } else {
            state_clone.storage.list_phone_resolve_results(&tid)?
        };
        let now_s = now_str();
        let mut entries = Vec::new();
        for r in rows {
            if r.status != "matched" {
                continue;
            }
            let Some(uid) = r.user_id else {
                continue;
            };
            if !phone_filter.is_empty() && !phone_filter.contains(&r.phone) {
                continue;
            }
            entries.push(LeadPoolEntry {
                user_id: uid,
                username: r.username,
                name: r.name,
                phone: r.phone,
                source_group: if r.resolved_by_account_label.is_empty() {
                    "手机号筛号".to_string()
                } else {
                    format!("手机号筛号 · {}", r.resolved_by_account_label)
                },
                source: "phone_resolve".to_string(),
                last_seen_label: r.last_seen_label,
                is_premium: r.is_premium,
                tag: tag_for_blk.clone(),
                status: "new".to_string(),
                note: String::new(),
                follow_up_count: 0,
                last_contacted_at: String::new(),
                last_variant: String::new(),
                created_at: now_s.clone(),
                updated_at: now_s.clone(),
            });
        }
        if entries.is_empty() {
            return Ok(0);
        }
        state_clone.storage.upsert_leads(&entries)
    })
    .await
    .map_err(|e| AppError::internal(format!("写入 CRM 线索池线程异常: {e}")))??;

    state.tasks.append_audit_log(
        "-",
        "筛号结果入CRM",
        "成功",
        &format!("任务「{task_label}」导入 {saved} 条已注册用户至 CRM（标签 #{clean_tag}）"),
        &principal.username,
    );
    Ok(Json(json!({
        "ok": true,
        "saved": saved,
        "tag": clean_tag,
    })))
}

// ---------- 3. Post Engage / Reactions / Vote / Comments ----------

#[derive(Debug, Deserialize)]
pub struct StartEngageReq {
    pub name: Option<String>,
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub post_link: String,
    #[serde(default)]
    pub post_links: Vec<String>,
    #[serde(default = "default_true_req")]
    pub increment_view: bool,
    #[serde(default = "default_true_req")]
    pub send_reaction: bool,
    #[serde(default)]
    pub reaction_emojis: Vec<String>,
    #[serde(default = "default_prob_90")]
    pub reaction_probability: u8,
    #[serde(default)]
    pub vote_option_index: Option<usize>,
    #[serde(default)]
    pub enable_comment: bool,
    #[serde(default)]
    pub comment_texts: Vec<String>,
    #[serde(default = "default_engage_iv_5")]
    pub interval: u64,
    #[serde(default)]
    pub interval_max: Option<u64>,
}

fn default_prob_90() -> u8 {
    90
}
fn default_engage_iv_5() -> u64 {
    5
}

/// 将已解析的频道帖子来源归一化为规范去重键（忽略协议/大小写/`/s/`/`?single` 差异，避免同一帖子被不同链接形式重复互动）。
pub(crate) fn canonical_post_link_key(parsed: &crate::telegram::parser::MessageSource) -> String {
    match parsed {
        crate::telegram::parser::MessageSource::Username { username, msg_id } => {
            format!("u:{}:{msg_id}", username.to_ascii_lowercase())
        }
        crate::telegram::parser::MessageSource::ChannelId {
            bare_channel_id,
            msg_id,
        } => {
            format!("c:{bare_channel_id}:{msg_id}")
        }
    }
}

pub async fn start_engage_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<StartEngageReq>,
) -> AppResult<Json<TaskRecord>> {
    if req.account_ids.len() > 2_000 {
        return Err(AppError::bad_request("单次帖子氛围互动最多支持 2000 个操作账号"));
    }
    let account_ids = dedup_growth_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个参与互动的账号"));
    }
    if req.post_links.len() > 200 {
        return Err(AppError::bad_request("单次批量帖子氛围互动提交的链接过多（上限 200 条）"));
    }
    let mut raw_links: Vec<String> = req
        .post_links
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_links.is_empty() {
        let single = req.post_link.trim();
        if !single.is_empty() {
            raw_links.push(single.to_string());
        }
    }
    if raw_links.is_empty() {
        return Err(AppError::bad_request("请至少填写一条有效的频道帖子链接"));
    }
    let mut seen_canonical = HashSet::new();
    let mut post_links: Vec<String> = Vec::new();
    for link in raw_links {
        let parsed_post = parse_message_link(&link)?;
        if let crate::telegram::parser::MessageSource::ChannelId {
            bare_channel_id, ..
        } = parsed_post
        {
            if bare_channel_id
                .checked_add(1_000_000_000_000i64)
                .and_then(|v| v.checked_neg())
                .is_none()
            {
                return Err(AppError::bad_request("帖子链接中的私有频道 ID 超出有效范围"));
            }
        }
        if seen_canonical.insert(canonical_post_link_key(&parsed_post)) {
            post_links.push(link);
            if post_links.len() > 20 {
                return Err(AppError::bad_request("单次批量帖子氛围互动最多支持 20 条不同帖子链接"));
            }
        }
    }
    let post_link = post_links[0].clone();
    if req.reaction_emojis.len() > 200 {
        return Err(AppError::bad_request("表情反应列表单次最多提交 200 项"));
    }
    if req.comment_texts.len() > 500 {
        return Err(AppError::bad_request("讨论区评论话术池单次最多提交 500 条"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;

    if let Some(opt_idx) = req.vote_option_index {
        if opt_idx >= 10 {
            return Err(AppError::bad_request(
                "投票选项序号无效（Telegram 投票最多包含 10 个选项，序号为 0–9）",
            ));
        }
    }
    let effective_reaction = req.send_reaction && req.reaction_probability > 0;
    if !req.increment_view
        && !effective_reaction
        && req.vote_option_index.is_none()
        && !req.enable_comment
    {
        if req.send_reaction && req.reaction_probability == 0 {
            return Err(AppError::bad_request(
                "仅启用表情反应时，反应概率需大于 0%（否则全部账号均会跳过）",
            ));
        }
        return Err(AppError::bad_request("请至少启用一项互动动作（浏览 / 表情 / 投票 / 评论）"));
    }

    let cleaned_emojis: Vec<String> = req
        .reaction_emojis
        .into_iter()
        .map(|s| {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(16)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .take(20)
        .collect();
    let emojis: Vec<String> = if cleaned_emojis.is_empty() {
        vec!["👍".into(), "❤️".into(), "🔥".into(), "👏".into()]
    } else {
        cleaned_emojis
    };
    let comments: Vec<String> = req
        .comment_texts
        .into_iter()
        .map(|s| s.trim().chars().take(1000).collect::<String>())
        .filter(|s| !s.is_empty())
        .take(100)
        .collect();
    if req.enable_comment && comments.is_empty() {
        return Err(AppError::bad_request("启用讨论区评论时请至少填写一条评论话术"));
    }

    let interval = req.interval.min(3600);
    let interval_max = req
        .interval_max
        .filter(|&m| m > 0)
        .map(|m| m.clamp(interval, 3600));
    let acc_count = account_ids.len();
    let post_count = post_links.len();
    let total = acc_count.saturating_mul(post_count);
    let cfg = PostEngageTaskConfig {
        account_ids,
        post_link: post_link.clone(),
        post_links,
        increment_view: req.increment_view,
        send_reaction: req.send_reaction,
        reaction_emojis: emojis,
        reaction_probability: req.reaction_probability.min(100),
        vote_option_index: req.vote_option_index,
        enable_comment: req.enable_comment,
        comment_texts: comments,
        interval,
        interval_max,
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
        .unwrap_or_else(|| {
            if post_count > 1 {
                format!("批量帖子氛围互动 ({acc_count}号×{post_count}帖)")
            } else {
                format!("帖子氛围互动 ({acc_count}号)")
            }
        });
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::PostEngage,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "创建定向帖子互动",
        "成功",
        &if post_count > 1 {
            format!("{name} · 共 {post_count} 帖（首帖 {post_link}）")
        } else {
            format!("{name} · {post_link}")
        },
        &principal.username,
    );
    Ok(Json(task))
}

// ---------- 4. SpamBot Auto-Appeal ----------

#[derive(Debug, Deserialize)]
pub struct StartSpamAppealReq {
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub appeal_text: String,
    #[serde(default = "default_engage_iv_5")]
    pub interval: u64,
}

pub async fn start_spam_appeal_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<StartSpamAppealReq>,
) -> AppResult<Json<TaskRecord>> {
    if req.account_ids.len() > 2_000 {
        return Err(AppError::bad_request("单次自动申诉任务最多支持 2000 个账号"));
    }
    let account_ids = dedup_growth_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个受限账号执行 @SpamBot 自动申诉"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;
    let total = account_ids.len();
    let cfg = SpamAppealTaskConfig {
        account_ids,
        appeal_text: req.appeal_text.trim().chars().take(600).collect(),
        interval: req.interval.min(300),
    };
    let name = format!("SpamBot 一键申诉 ({total}号)");
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::SpamAppeal,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "启动 SpamBot 自动申诉",
        "成功",
        &name,
        &principal.username,
    );
    Ok(Json(task))
}

// ---------- 5. Clean Dialogs (Account Recycling) ----------

#[derive(Debug, Deserialize)]
pub struct StartCleanDialogsReq {
    pub account_ids: Vec<String>,
    #[serde(default = "default_clean_scope_req")]
    pub scope: String,
    #[serde(default)]
    pub revoke: bool,
    #[serde(default = "default_clean_max_req")]
    pub max_per_account: usize,
}

fn default_clean_scope_req() -> String {
    "deleted_users".to_string()
}
fn default_clean_max_req() -> usize {
    200
}

pub async fn start_clean_dialogs_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<StartCleanDialogsReq>,
) -> AppResult<Json<TaskRecord>> {
    if req.account_ids.len() > 2_000 {
        return Err(AppError::bad_request("单次批量清理会话最多支持 2000 个账号"));
    }
    let account_ids = dedup_growth_account_ids(&req.account_ids);
    if account_ids.is_empty() {
        return Err(AppError::bad_request("请至少选择一个要清理历史会话的账号"));
    }
    principal.ensure_scoped_existing_account_ids_access(&state.storage, &account_ids)?;
    let scope = match req.scope.trim() {
        "" | "deleted_users" => "deleted_users",
        "bots_only" => "bots_only",
        "private_all" => "private_all",
        other => {
            return Err(AppError::bad_request(format!(
                "不支持的清理范围「{other}」，仅允许 deleted_users / bots_only / private_all"
            )));
        }
    };
    let total = account_ids.len();
    let cfg = CleanDialogsTaskConfig {
        account_ids,
        scope: scope.to_string(),
        revoke: req.revoke,
        max_per_account: req.max_per_account.clamp(1, 1000),
    };
    let name = format!("批量清理会话 ({total}号 · {scope})");
    let task = state.tasks.start_task(
        name.clone(),
        TaskKind::CleanDialogs,
        serde_json::to_value(cfg)
            .map_err(|e| AppError::internal(format!("序列化任务配置失败: {e}")))?,
        total,
    )?;
    state.tasks.append_audit_log(
        "-",
        "启动批量清理会话",
        "成功",
        &name,
        &principal.username,
    );
    Ok(Json(task))
}

#[derive(Debug, Default, Deserialize)]
pub struct RelaySourceHealthQuery {
    #[serde(default)]
    pub source_key: Option<String>,
}

/// 查询 7×24 频道搬运各监听源的运行健康度、累计产出、过滤数与断更静默时长（`GET /api/relay/source-health`）。
pub async fn list_relay_source_health_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let res = tokio::task::spawn_blocking(move || -> AppResult<serde_json::Value> {
        let raw = storage.list_relay_source_health()?;
        let filtered: Vec<crate::models::RelaySourceHealthRecord> =
            if principal_b.is_account_scoped() {
                let allowed_ids: std::collections::HashSet<String> = storage
                    .list_accounts()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| principal_b.allows_account(a))
                    .map(|a| a.id)
                    .collect();
                raw.into_iter()
                    .filter(|x| !x.account_id.is_empty() && allowed_ids.contains(&x.account_id))
                    .collect()
            } else {
                raw
            };
        let now_dt = chrono::Local::now().naive_local();
        let mut error_sources = 0usize;
        let mut silent_24h_sources = 0usize;
        let mut items = Vec::with_capacity(filtered.len());
        for rec in filtered {
            if rec.consecutive_errors >= 2 {
                error_sources += 1;
            }
            let ref_ts = if !rec.last_post_at.trim().is_empty() {
                rec.last_post_at.trim()
            } else {
                rec.last_checked_at.trim()
            };
            let silent_hours =
                chrono::NaiveDateTime::parse_from_str(ref_ts, "%Y-%m-%d %H:%M:%S")
                    .ok()
                    .map(|dt| (now_dt - dt).num_hours().max(0));
            if rec.consecutive_errors == 0 && silent_hours.is_some_and(|h| h >= 24) {
                silent_24h_sources += 1;
            }
            items.push(json!({
                "source_key": rec.source_key,
                "group_id": rec.group_id,
                "topic_id": rec.topic_id,
                "group_title": rec.group_title,
                "account_id": rec.account_id,
                "account_label": rec.account_label,
                "relayed_count": rec.relayed_count,
                "skipped_count": rec.skipped_count,
                "consecutive_errors": rec.consecutive_errors,
                "last_post_at": rec.last_post_at,
                "last_checked_at": rec.last_checked_at,
                "last_error": rec.last_error,
                "silent_hours": silent_hours,
            }));
        }
        Ok(json!({
            "ok": true,
            "total_sources": items.len(),
            "error_sources": error_sources,
            "silent_24h_sources": silent_24h_sources,
            "items": items,
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("加载频道搬运源健康度失败: {e}")))??;
    Ok(Json(res))
}

/// 清理单条或全部已归档的频道搬运源健康记录（`DELETE /api/relay/source-health?source_key=...`）。
pub async fn clear_relay_source_health_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    axum::extract::Query(q): axum::extract::Query<RelaySourceHealthQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let storage = state.storage.clone();
    let principal_b = principal.clone();
    let removed = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let scope_set: Option<std::collections::HashSet<String>> =
            if principal_b.is_account_scoped() {
                Some(
                    storage
                        .list_accounts()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|a| principal_b.allows_account(a))
                        .map(|a| a.id)
                        .collect(),
                )
            } else {
                None
            };
        let sk = q.source_key.as_deref().map(str::trim).filter(|s| !s.is_empty());
        storage.remove_relay_source_health(sk, scope_set.as_ref())
    })
    .await
    .map_err(|e| AppError::internal(format!("清理频道搬运源健康度失败: {e}")))??;
    Ok(Json(json!({
        "ok": true,
        "removed": removed,
    })))
}
