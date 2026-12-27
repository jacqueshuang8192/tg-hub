//! AI 企业知识库 / FAQ 管理与开放 API Key（Personal Access Token）管理接口。

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::{AuthPrincipal, generate_api_key};
use crate::error::{AppError, AppResult};
use crate::models::{ApiKeyRecord, KnowledgeBaseEntry};
use crate::notify::{
    format_kb_context, generate_ai_auto_reply, select_relevant_kb_entries_for_categories,
};
use crate::storage::now_str;

// ---------- AI Knowledge Base (FAQ) ----------

pub async fn list_kb(State(state): State<AppState>) -> AppResult<Json<Vec<KnowledgeBaseEntry>>> {
    let storage = state.storage.clone();
    let list = tokio::task::spawn_blocking(move || storage.list_kb_entries())
        .await
        .map_err(|e| AppError::internal(format!("读取知识库线程异常: {e}")))??;
    Ok(Json(list))
}

#[derive(Debug, Deserialize)]
pub struct SaveKbReq {
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub content: String,
    #[serde(default)]
    pub always_include: bool,
    #[serde(default = "default_kb_enabled")]
    pub enabled: bool,
    #[serde(default = "default_kb_priority")]
    pub priority: i32,
}

fn default_kb_enabled() -> bool {
    true
}
fn default_kb_priority() -> i32 {
    10
}

const MAX_KB_TOTAL_ENTRIES: usize = 2_000;

fn ensure_unscoped_kb_mutation(principal: &AuthPrincipal) -> AppResult<()> {
    if principal.is_account_scoped() {
        return Err(AppError::forbidden(
            "企业 AI 知识库为全局共享资产，账号标签隔离角色无权新增、修改、导入或删除知识库条目",
        ));
    }
    Ok(())
}

fn normalize_kb_category(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('#')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string()
}

pub async fn save_kb(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveKbReq>,
) -> AppResult<Json<KnowledgeBaseEntry>> {
    ensure_unscoped_kb_mutation(&principal)?;
    let title: String = req
        .title
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_string();
    if title.is_empty() {
        return Err(AppError::bad_request("请填写知识库条目标题"));
    }
    let content: String = req
        .content
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(4000)
        .collect::<String>()
        .trim()
        .to_string();
    if content.is_empty() {
        return Err(AppError::bad_request("请填写知识库标准解答或业务口径内容"));
    }
    if req.keywords.len() > 200 {
        return Err(AppError::bad_request("单条知识库最多提交 200 个关键词"));
    }
    let mut seen_kw = std::collections::HashSet::new();
    let keywords: Vec<String> = req
        .keywords
        .into_iter()
        .map(|s| {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(60)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty() && seen_kw.insert(s.to_lowercase()))
        .take(30)
        .collect();
    let now = now_str();
    let explicit_id: Option<String> = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(128).collect());
    let category = normalize_kb_category(&req.category);
    let always_include = req.always_include;
    let enabled = req.enabled;
    let priority = req.priority.clamp(1, 999);
    let storage = state.storage.clone();
    let title_for_blocking = title.clone();
    let entry = tokio::task::spawn_blocking(move || -> AppResult<KnowledgeBaseEntry> {
        let all = storage.list_kb_entries()?;
        let existing = explicit_id
            .as_ref()
            .and_then(|eid| all.iter().find(|x| x.id == *eid));
        if existing.is_none() && all.len() >= MAX_KB_TOTAL_ENTRIES {
            return Err(AppError::bad_request(format!(
                "企业知识库条目总数已达上限（{MAX_KB_TOTAL_ENTRIES} 条），请先清理过期条目"
            )));
        }
        let created_at = existing
            .map(|x| x.created_at.clone())
            .unwrap_or_else(|| now.clone());
        let id = explicit_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let entry = KnowledgeBaseEntry {
            id,
            title: title_for_blocking,
            category,
            keywords,
            content,
            always_include,
            enabled,
            priority,
            created_at,
            updated_at: now,
        };
        storage.upsert_kb_entry(&entry)?;
        Ok(entry)
    })
    .await
    .map_err(|e| AppError::internal(format!("保存知识库线程异常: {e}")))??;
    state.tasks.append_audit_log(
        "-",
        "维护 AI 知识库",
        "成功",
        &format!("保存知识库条目「{title}」"),
        &principal.username,
    );
    Ok(Json(entry))
}

pub async fn delete_kb(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_unscoped_kb_mutation(&principal)?;
    let storage = state.storage.clone();
    let id_for_blocking = id.clone();
    let (existing_title, removed) =
        tokio::task::spawn_blocking(move || -> AppResult<(Option<String>, bool)> {
            let existing_title = storage
                .list_kb_entries()?
                .into_iter()
                .find(|x| x.id == id_for_blocking)
                .map(|x| x.title);
            let removed = storage.delete_kb_entry(&id_for_blocking)?;
            Ok((existing_title, removed))
        })
        .await
        .map_err(|e| AppError::internal(format!("删除知识库线程异常: {e}")))??;
    if !removed {
        return Err(AppError::not_found("知识库条目不存在"));
    }
    let label = existing_title
        .map(|t| format!("「{t}」"))
        .unwrap_or_else(|| id.clone());
    state.tasks.append_audit_log(
        "-",
        "维护 AI 知识库",
        "成功",
        &format!("删除知识库条目 {label}"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct BatchToggleKbReq {
    pub enabled: bool,
    #[serde(default)]
    pub ids: Vec<String>,
}

/// 批量启用或停用 AI 企业知识库条目（支持按分类/检索筛选结果精确启停，幂等更新并记录审计日志）。
pub async fn batch_toggle_kb(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchToggleKbReq>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_unscoped_kb_mutation(&principal)?;
    let raw_non_empty = !req.ids.is_empty();
    if req.ids.len() > 500 {
        return Err(AppError::bad_request(
            "单次批量切换最多支持 500 条知识库条目",
        ));
    }
    let filter_ids: std::collections::HashSet<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_non_empty && filter_ids.is_empty() {
        return Err(AppError::bad_request("请提供有效的知识库条目 ID"));
    }
    let storage = state.storage.clone();
    let enabled = req.enabled;
    let (updated, skipped) = tokio::task::spawn_blocking(move || -> AppResult<(usize, usize)> {
        let entries = storage.list_kb_entries()?;
        let now = now_str();
        let mut updated = 0usize;
        let mut skipped = 0usize;
        for mut e in entries {
            if !filter_ids.is_empty() && !filter_ids.contains(&e.id) {
                continue;
            }
            if e.enabled == enabled {
                skipped += 1;
                continue;
            }
            e.enabled = enabled;
            e.updated_at = now.clone();
            storage.upsert_kb_entry(&e)?;
            updated += 1;
        }
        Ok((updated, skipped))
    })
    .await
    .map_err(|e| AppError::internal(format!("批量切换知识库线程异常: {e}")))??;

    if updated > 0 {
        let action = if enabled {
            "批量启用 AI 知识库"
        } else {
            "批量停用 AI 知识库"
        };
        state.tasks.append_audit_log(
            "-",
            action,
            "成功",
            &format!(
                "已{} {updated} 条知识库条目（无需变更 {skipped} 条）",
                if enabled { "启用" } else { "停用" }
            ),
            &principal.username,
        );
    }
    Ok(Json(json!({
        "ok": true,
        "enabled": enabled,
        "updated": updated,
        "skipped": skipped,
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeleteKbReq {
    pub ids: Vec<String>,
}

/// 批量删除勾选的 AI 企业知识库条目（单次上限 500 条，写入操作人审计日志）。
pub async fn batch_delete_kb(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<BatchDeleteKbReq>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_unscoped_kb_mutation(&principal)?;
    if req.ids.len() > 500 {
        return Err(AppError::bad_request("单次批量删除最多支持 500 条知识库条目"));
    }
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<String> = req
        .ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect();
    if ids.is_empty() {
        return Err(AppError::bad_request("请先勾选要删除的知识库条目"));
    }
    let storage = state.storage.clone();
    let deleted = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let mut count = 0usize;
        for id in ids {
            if storage.delete_kb_entry(&id)? {
                count += 1;
            }
        }
        Ok(count)
    })
    .await
    .map_err(|e| AppError::internal(format!("批量删除知识库线程异常: {e}")))??;

    if deleted > 0 {
        state.tasks.append_audit_log(
            "-",
            "批量删除 AI 知识库",
            "成功",
            &format!("已批量删除 {deleted} 条企业知识库条目"),
            &principal.username,
        );
    }
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

#[derive(Debug, Deserialize)]
pub struct ManageKbCategoryReq {
    /// `"rename"`（改名或合并到已有分类）| `"delete"`（清空该分类标签，保留知识条目本身）
    pub action: String,
    pub from_category: String,
    #[serde(default)]
    pub to_category: String,
}

/// AI 企业知识库分类全局治理：一键重命名、合并重复分类或清空过期分类（不删除条目内容与关键词）。
pub async fn manage_kb_category(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ManageKbCategoryReq>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_unscoped_kb_mutation(&principal)?;
    let action = match req.action.trim().to_ascii_lowercase().as_str() {
        "rename" | "merge" => "rename".to_string(),
        "delete" | "remove" => "delete".to_string(),
        _ => {
            return Err(AppError::bad_request(
                "不支持的知识库分类治理操作，请使用 rename 或 delete",
            ));
        }
    };
    let from_clean = normalize_kb_category(&req.from_category);
    if from_clean.is_empty() {
        return Err(AppError::bad_request("请指定要操作的原知识库分类"));
    }
    let to_clean: String = if action == "rename" {
        let t = normalize_kb_category(&req.to_category);
        if t.is_empty() {
            return Err(AppError::bad_request("请输入改名或合并后的目标分类名称"));
        }
        if t == from_clean {
            return Err(AppError::bad_request("目标分类与原分类完全相同，无需修改"));
        }
        t
    } else {
        String::new()
    };

    let storage = state.storage.clone();
    let from_b = from_clean.clone();
    let to_b = to_clean.clone();
    let (updated, updated_rules, updated_bots) = tokio::task::spawn_blocking(move || -> AppResult<(usize, usize, usize)> {
        let entries = storage.list_kb_entries()?;
        let now = now_str();
        let mut count = 0usize;
        for mut entry in entries {
            let cur_norm = normalize_kb_category(&entry.category);
            if cur_norm.eq_ignore_ascii_case(&from_b) && entry.category.trim() != to_b {
                entry.category = to_b.clone();
                entry.updated_at = now.clone();
                storage.upsert_kb_entry(&entry)?;
                count += 1;
            }
        }
        let rewrite_cats = |cats: &[String]| -> Option<Vec<String>> {
            if cats.is_empty() {
                return None;
            }
            let mut matched = false;
            let mut next_cats: Vec<String> = Vec::with_capacity(cats.len());
            for c in cats {
                let ct = normalize_kb_category(c);
                if ct.is_empty() {
                    continue;
                }
                if ct.eq_ignore_ascii_case(&from_b) {
                    matched = true;
                    if !to_b.is_empty()
                        && !next_cats.iter().any(|x| x.eq_ignore_ascii_case(&to_b))
                    {
                        next_cats.push(to_b.clone());
                    }
                } else if !next_cats.iter().any(|x| x.eq_ignore_ascii_case(&ct)) {
                    next_cats.push(ct);
                }
            }
            if matched && next_cats != cats {
                Some(next_cats)
            } else {
                None
            }
        };
        // 同步联动自动回复规则中绑定的知识库分类白名单，防止改名或清空分类后规则检索断链
        let mut rule_count = 0usize;
        for mut rule in storage.list_auto_reply_rules()? {
            if let Some(next_cats) = rewrite_cats(&rule.kb_categories) {
                rule.kb_categories = next_cats;
                rule.updated_at = now.clone();
                storage.upsert_auto_reply_rule(&rule)?;
                rule_count += 1;
            }
        }
        // 同步联动多 Bot 矩阵中绑定的知识库分类白名单（使用原子原位更新，避免覆盖运行中 Bot 的游标与收发计数）
        let mut bot_count = 0usize;
        for bot in storage.list_managed_bots()? {
            if rewrite_cats(&bot.kb_categories).is_some() {
                let mut mutated = false;
                let now_c = now.clone();
                storage.update_managed_bot_in_place(&bot.id, |fresh| {
                    if let Some(next_cats) = rewrite_cats(&fresh.kb_categories) {
                        fresh.kb_categories = next_cats;
                        fresh.updated_at = now_c.clone();
                        mutated = true;
                    }
                })?;
                if mutated {
                    bot_count += 1;
                }
            }
        }
        Ok((count, rule_count, bot_count))
    })
    .await
    .map_err(|e| AppError::internal(format!("知识库分类治理线程异常: {e}")))??;

    if updated > 0 || updated_rules > 0 || updated_bots > 0 {
        let mut extras = Vec::new();
        if updated_rules > 0 {
            extras.push(format!("{updated_rules} 条自动回复规则"));
        }
        if updated_bots > 0 {
            extras.push(format!("{updated_bots} 个 Bot"));
        }
        let extra_suffix = if extras.is_empty() {
            String::new()
        } else {
            format!("，同步联动 {} 分类白名单", extras.join("、"))
        };
        let (op_label, detail) = if action == "rename" {
            (
                "全局知识库分类改名/合并",
                format!("「{from_clean}」→「{to_clean}」，更新 {updated} 条知识条目{extra_suffix}"),
            )
        } else {
            (
                "全局清空知识库分类",
                format!("已从 {updated} 条知识条目清除分类「{from_clean}」{extra_suffix}"),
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
        "from_category": from_clean,
        "to_category": to_clean,
        "updated": updated,
        "updated_rules": updated_rules,
        "updated_bots": updated_bots,
    })))
}

#[derive(Debug, Deserialize)]
struct BulkKbJsonItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    keywords: Vec<String>,
    #[serde(default)]
    content: String,
    #[serde(default)]
    always_include: bool,
    #[serde(default = "default_kb_enabled")]
    enabled: bool,
    #[serde(default = "default_kb_priority")]
    priority: i32,
}

/// 解析批量导入的 AI 企业知识库文本（自动识别 JSON 数组格式与 Markdown `## 标题` 分段 FAQ 格式，单次最多 200 条）。
pub fn parse_kb_bulk_import(
    raw: &str,
    default_category: &str,
) -> AppResult<Vec<KnowledgeBaseEntry>> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("请粘贴 JSON 数组或 Markdown 分段 FAQ 内容"));
    }
    let now = now_str();
    let fallback_cat = normalize_kb_category(default_category);
    let mut entries = Vec::new();

    // 兼容粘贴自大模型的 ```json ... ``` 代码块包裹，以及 { "entries": [...] } / { "items": [...] } / { "kb": [...] } 包装对象
    let unwrapped_json: Option<String> = {
        let candidate = if trimmed.starts_with("```") {
            let mut lines_iter = trimmed.lines();
            let first_line = lines_iter.next().unwrap_or("").trim().to_ascii_lowercase();
            let rest: Vec<&str> = lines_iter.collect();
            if (first_line == "```" || first_line == "```json")
                && rest.last().is_some_and(|l| l.trim() == "```")
            {
                rest[..rest.len() - 1].join("\n").trim().to_string()
            } else {
                trimmed.to_string()
            }
        } else {
            trimmed.to_string()
        };
        if candidate.starts_with('[') || candidate.starts_with('{') {
            Some(candidate)
        } else {
            None
        }
    };

    if let Some(json_str) = unwrapped_json {
        let items: Vec<BulkKbJsonItem> = if json_str.starts_with('[') {
            serde_json::from_str(&json_str)
                .map_err(|e| AppError::bad_request(format!("知识库 JSON 格式无效: {e}")))?
        } else {
            let obj: serde_json::Value = serde_json::from_str(&json_str)
                .map_err(|e| AppError::bad_request(format!("知识库 JSON 对象格式无效: {e}")))?;
            let arr_val = obj
                .get("entries")
                .or_else(|| obj.get("items"))
                .or_else(|| obj.get("kb"))
                .or_else(|| obj.get("data"))
                .filter(|v| v.is_array())
                .cloned()
                .ok_or_else(|| {
                    AppError::bad_request(
                        "知识库 JSON 对象需包含 entries / items / kb 数组字段，或直接传入 JSON 数组 [...]",
                    )
                })?;
            serde_json::from_value(arr_val)
                .map_err(|e| AppError::bad_request(format!("知识库 JSON 数组元素格式无效: {e}")))?
        };
        for it in items.into_iter().take(200) {
            let title: String = it
                .title
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect::<String>()
                .trim()
                .to_string();
            let content: String = it
                .content
                .trim()
                .chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .take(4000)
                .collect::<String>()
                .trim()
                .to_string();
            if title.is_empty() || content.is_empty() {
                continue;
            }
            let cat_norm = normalize_kb_category(&it.category);
            let category = if cat_norm.is_empty() {
                fallback_cat.clone()
            } else {
                cat_norm
            };
            let mut seen_kw = std::collections::HashSet::new();
            let keywords: Vec<String> = it
                .keywords
                .into_iter()
                .map(|s| {
                    s.trim()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(60)
                        .collect::<String>()
                        .trim()
                        .to_string()
                })
                .filter(|s| !s.is_empty() && seen_kw.insert(s.to_lowercase()))
                .take(30)
                .collect();
            entries.push(KnowledgeBaseEntry {
                id: uuid::Uuid::new_v4().to_string(),
                title,
                category,
                keywords,
                content,
                always_include: it.always_include,
                enabled: it.enabled,
                priority: it.priority.clamp(1, 999),
                created_at: now.clone(),
                updated_at: now.clone(),
            });
        }
    } else {
        // Markdown 分段解析：以 `# ` / `## ` / `### ` 开头的行作为条目标题，支持可选 `关键词：...` / `Keywords: ...` 与 `分类：...` / `Category: ...` 行
        let mut cur_title = String::new();
        let mut cur_category = String::new();
        let mut cur_keywords: Vec<String> = Vec::new();
        let mut cur_kw_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut cur_lines: Vec<String> = Vec::new();
        let flush = |entries: &mut Vec<KnowledgeBaseEntry>,
                     title: &mut String,
                     cat: &mut String,
                     kws: &mut Vec<String>,
                     kw_seen: &mut std::collections::HashSet<String>,
                     lines: &mut Vec<String>| {
            let t: String = title
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect::<String>()
                .trim()
                .to_string();
            let body: String = lines
                .join("\n")
                .trim()
                .chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .take(4000)
                .collect::<String>()
                .trim()
                .to_string();
            if !t.is_empty() && !body.is_empty() && entries.len() < 200 {
                let norm_cat = normalize_kb_category(cat);
                let entry_cat: String = if norm_cat.is_empty() {
                    fallback_cat.clone()
                } else {
                    norm_cat
                };
                entries.push(KnowledgeBaseEntry {
                    id: uuid::Uuid::new_v4().to_string(),
                    title: t,
                    category: entry_cat,
                    keywords: kws.iter().take(30).cloned().collect(),
                    content: body,
                    always_include: false,
                    enabled: true,
                    priority: 10,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                });
            }
            title.clear();
            cat.clear();
            kws.clear();
            kw_seen.clear();
            lines.clear();
        };

        let mut in_code_fence = false;
        for line in trimmed.lines() {
            let l = line.trim();
            if l.starts_with("```") {
                in_code_fence = !in_code_fence;
                if !cur_title.is_empty() {
                    cur_lines.push(line.to_string());
                }
                continue;
            }
            if !in_code_fence {
                if let Some(rest) = l
                    .strip_prefix("### ")
                    .or_else(|| l.strip_prefix("## "))
                    .or_else(|| l.strip_prefix("# "))
                {
                    flush(
                        &mut entries,
                        &mut cur_title,
                        &mut cur_category,
                        &mut cur_keywords,
                        &mut cur_kw_seen,
                        &mut cur_lines,
                    );
                    cur_title = rest.trim().to_string();
                    continue;
                }
            }
            if cur_title.is_empty() {
                continue;
            }
            if in_code_fence {
                cur_lines.push(line.to_string());
                continue;
            }
            let lower = l.to_ascii_lowercase();
            let cat_rest = l
                .strip_prefix("分类：")
                .or_else(|| l.strip_prefix("分类:"))
                .or_else(|| {
                    if lower.starts_with("category:") {
                        Some(&l["category:".len()..])
                    } else if lower.starts_with("category：") {
                        Some(&l["category：".len()..])
                    } else {
                        None
                    }
                });
            if let Some(rest) = cat_rest {
                let c = normalize_kb_category(rest);
                if !c.is_empty() {
                    cur_category = c;
                }
                continue;
            }
            let kw_rest = l
                .strip_prefix("关键词：")
                .or_else(|| l.strip_prefix("关键词:"))
                .or_else(|| {
                    if lower.starts_with("keywords:") {
                        Some(&l["keywords:".len()..])
                    } else if lower.starts_with("keywords：") {
                        Some(&l["keywords：".len()..])
                    } else {
                        None
                    }
                });
            if let Some(rest) = kw_rest {
                for part in rest.split([',', '，', ';', '；', '、']) {
                    if cur_keywords.len() >= 30 {
                        break;
                    }
                    let clean: String = part
                        .trim()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(60)
                        .collect::<String>()
                        .trim()
                        .to_string();
                    if !clean.is_empty() && cur_kw_seen.insert(clean.to_lowercase()) {
                        cur_keywords.push(clean);
                    }
                }
            } else {
                cur_lines.push(line.to_string());
            }
        }
        flush(
            &mut entries,
            &mut cur_title,
            &mut cur_category,
            &mut cur_keywords,
            &mut cur_kw_seen,
            &mut cur_lines,
        );
    }

    if entries.is_empty() {
        return Err(AppError::bad_request(
            "未解析出有效知识条目（JSON 需包含 title/content，Markdown 请使用 `## 标题` 分段）",
        ));
    }
    Ok(entries)
}

#[derive(Debug, Deserialize)]
pub struct ImportKbReq {
    pub raw_text: String,
    #[serde(default)]
    pub default_category: String,
}

/// 批量导入 AI 企业知识库条目（支持 JSON 数组与 Markdown `## 标题` FAQ 文档）。
pub async fn import_kb(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<ImportKbReq>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_unscoped_kb_mutation(&principal)?;
    if req.raw_text.len() > 2 * 1024 * 1024 {
        return Err(AppError::bad_request(
            "单次导入知识库文本不能超过 2 MB，请拆分后导入",
        ));
    }
    let storage = state.storage.clone();
    let raw_text = req.raw_text;
    let default_category = req.default_category;
    let entries = tokio::task::spawn_blocking(move || -> AppResult<Vec<KnowledgeBaseEntry>> {
        let entries = parse_kb_bulk_import(&raw_text, &default_category)?;
        let existing_count = storage.list_kb_entries()?.len();
        if existing_count.saturating_add(entries.len()) > MAX_KB_TOTAL_ENTRIES {
            return Err(AppError::bad_request(format!(
                "导入后知识库条目总数将超过上限（{MAX_KB_TOTAL_ENTRIES} 条，当前已有 {existing_count} 条），请先清理过期条目"
            )));
        }
        for entry in &entries {
            storage.upsert_kb_entry(entry)?;
        }
        Ok(entries)
    })
    .await
    .map_err(|e| AppError::internal(format!("批量导入知识库线程异常: {e}")))??;
    let count = entries.len();
    state.tasks.append_audit_log(
        "-",
        "批量导入 AI 知识库",
        "成功",
        &format!("批量导入 {count} 条 FAQ 知识条目"),
        &principal.username,
    );
    Ok(Json(json!({ "imported": count, "entries": entries })))
}

#[derive(Debug, Deserialize)]
pub struct AiExtractKbReq {
    pub raw_text: String,
    #[serde(default)]
    pub default_category: String,
    #[serde(default)]
    pub max_count: Option<usize>,
}

/// 使用大模型从原始产品介绍/报价表/SOP 文档中自动拆解结构化 FAQ 草案（可预览确认后再批量导入知识库）。
pub async fn ai_extract_kb(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<AiExtractKbReq>,
) -> AppResult<Json<serde_json::Value>> {
    ensure_unscoped_kb_mutation(&principal)?;
    let clean = req.raw_text.trim();
    if clean.chars().count() < 15 {
        return Err(AppError::bad_request("请粘贴至少 15 个字符的产品文档、报价说明或业务资料"));
    }
    if clean.chars().count() > 16_000 {
        return Err(AppError::bad_request("单次 AI 拆解原文不能超过 16000 字符，请分段拆解"));
    }
    let max_count = req.max_count.unwrap_or(8);
    if !(1..=20).contains(&max_count) {
        return Err(AppError::bad_request("单次拆解条目上限需在 1 ~ 20 之间"));
    }
    let settings = state.storage.get_settings()?;
    let items = crate::notify::extract_kb_entries_with_ai(
        &settings,
        clean,
        &req.default_category,
        max_count,
    )
    .await?;
    state.tasks.append_audit_log(
        "-",
        "AI 拆解知识库文档",
        "成功",
        &format!("从原文提炼出 {} 条候选 FAQ 知识条目", items.len()),
        &principal.username,
    );
    Ok(Json(json!({
        "count": items.len(),
        "items": items,
    })))
}

#[derive(Debug, Deserialize)]
pub struct TestKbReq {
    pub query: String,
    #[serde(default)]
    pub with_ai: bool,
    #[serde(default)]
    pub rule_prompt: String,
    /// 可选：模拟限定检索的知识库分类白名单（留空表示全库检索，与自动回复规则 / 多 Bot 矩阵分类隔离完全一致）
    #[serde(default)]
    pub categories: Vec<String>,
}

/// 在线模拟客户提问：即时预览命中的企业知识库 FAQ 条目（支持分类白名单隔离模拟），并可选调用大模型试生成真实回复效果。
pub async fn test_kb(
    State(state): State<AppState>,
    Json(req): Json<TestKbReq>,
) -> AppResult<Json<serde_json::Value>> {
    let q = req.query.trim();
    if q.is_empty() {
        return Err(AppError::bad_request("请输入模拟客户提问内容"));
    }
    if q.chars().count() > 2000 {
        return Err(AppError::bad_request("模拟提问内容不能超过 2000 字符"));
    }
    if req.rule_prompt.chars().count() > 8000 {
        return Err(AppError::bad_request("规则提示词长度不能超过 8000 字符"));
    }
    if req.categories.len() > 200 {
        return Err(AppError::bad_request("知识库分类筛选输入项过多（上限 200 项）"));
    }
    let clean_cats: Vec<String> = req
        .categories
        .iter()
        .map(|c| normalize_kb_category(c))
        .filter(|c| !c.is_empty())
        .take(30)
        .collect();
    if !req.categories.is_empty() && clean_cats.is_empty() {
        return Err(AppError::bad_request(
            "知识库分类筛选参数无效（请勿全为空白、# 或控制字符；如需全库检索请传空数组 []）",
        ));
    }
    let storage = state.storage.clone();
    let q_owned = q.to_string();
    let with_ai = req.with_ai;
    let (matched, context, settings_opt) = tokio::task::spawn_blocking(
        move || -> AppResult<(Vec<KnowledgeBaseEntry>, String, Option<crate::models::AppSettings>)> {
            let all = storage.list_kb_entries()?;
            let matched = select_relevant_kb_entries_for_categories(&all, &q_owned, &clean_cats, 6);
            let context = format_kb_context(&matched);
            let settings = if with_ai {
                Some(storage.get_settings()?)
            } else {
                None
            };
            Ok((matched, context, settings))
        },
    )
    .await
    .map_err(|e| AppError::internal(format!("匹配知识库线程异常: {e}")))??;

    let ai_reply = if let Some(settings) = settings_opt {
        Some(
            generate_ai_auto_reply(
                &settings,
                &req.rule_prompt,
                &context,
                &[],
                "测试客户",
                q,
            )
            .await?,
        )
    } else {
        None
    };

    Ok(Json(json!({
        "matched": matched,
        "context": context,
        "ai_reply": ai_reply,
    })))
}

// ---------- Open API Keys (Personal Access Tokens) ----------

pub async fn list_api_keys(State(state): State<AppState>) -> AppResult<Json<Vec<ApiKeyRecord>>> {
    let storage = state.storage.clone();
    let list = tokio::task::spawn_blocking(move || storage.list_api_keys())
        .await
        .map_err(|e| AppError::internal(format!("读取 API Key 列表线程异常: {e}")))??;
    Ok(Json(list))
}

#[derive(Debug, Deserialize)]
pub struct CreateApiKeyReq {
    pub name: String,
    #[serde(default = "default_apikey_role")]
    pub role: String,
    #[serde(default)]
    pub allowed_tags: Vec<String>,
}

fn default_apikey_role() -> String {
    "operator".to_string()
}

fn normalize_api_key_role(raw: &str, allow_empty_default: bool) -> AppResult<&'static str> {
    match raw.trim() {
        "" if allow_empty_default => Ok("operator"),
        "operator" => Ok("operator"),
        "admin" => Ok("admin"),
        "support" => Ok("support"),
        other => Err(AppError::bad_request(format!(
            "不支持的 API Key 角色「{other}」，仅允许 admin / operator / support"
        ))),
    }
}

/// 严格清洗 API Key 授权标签：传入非空数组但全为空白/`#` 时拒绝静默扩大为全部分组权限，超 20 个时显式报错。
fn normalize_api_key_tags(raw: &[String]) -> AppResult<Vec<String>> {
    if raw.len() > 200 {
        return Err(AppError::bad_request("API Key 授权标签输入项过多（上限 200 项）"));
    }
    let mut out = Vec::new();
    for item in raw {
        for part in item.split([',', '，', ';', '；']) {
            let clean: String = part
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(32)
                .collect::<String>()
                .trim()
                .to_string();
            if !clean.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&clean)) {
                if out.len() >= 20 {
                    return Err(AppError::bad_request("API Key 授权标签最多配置 20 个"));
                }
                out.push(clean);
            }
        }
    }
    if !raw.is_empty() && out.is_empty() {
        return Err(AppError::bad_request(
            "API Key 授权标签无效（请勿仅包含空白、分隔符或 # 符号；如需开放全部分组请传空数组 []）",
        ));
    }
    Ok(out)
}

pub async fn create_api_key(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateApiKeyReq>,
) -> AppResult<Json<serde_json::Value>> {
    let name: String = req
        .name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect::<String>()
        .trim()
        .to_string();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写 API Key 名称（例如：n8n 线索对接）"));
    }
    let role = normalize_api_key_role(&req.role, true)?;
    let allowed_tags = if role == "admin" {
        Vec::new()
    } else {
        normalize_api_key_tags(&req.allowed_tags)?
    };
    let (raw_key, key_prefix, key_hash) = generate_api_key();
    let rec = ApiKeyRecord {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.clone(),
        key_prefix,
        key_hash,
        role: role.to_string(),
        allowed_tags,
        enabled: true,
        last_used_at: String::new(),
        created_at: now_str(),
    };
    const MAX_API_KEYS: usize = 200;
    let st = state.storage.clone();
    let rec_save = rec.clone();
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let all = st.list_api_keys()?;
        if all.len() >= MAX_API_KEYS {
            return Err(AppError::bad_request(format!(
                "单个面板最多签发 {MAX_API_KEYS} 个开放 API Key，请先吊销不再使用的旧密钥"
            )));
        }
        st.upsert_api_key(&rec_save)
    })
    .await
    .map_err(|e| AppError::internal(format!("创建 API Key 线程异常: {e}")))??;
    state.tasks.append_audit_log(
        "-",
        "签发开放 API Key",
        "成功",
        &format!("名称「{name}」· 角色 {role} · 前缀 {}", rec.key_prefix),
        &principal.username,
    );
    Ok(Json(json!({
        "record": rec,
        "plaintext_key": raw_key,
    })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateApiKeyReq {
    pub name: Option<String>,
    pub role: Option<String>,
    pub allowed_tags: Option<Vec<String>>,
    pub enabled: Option<bool>,
}

/// 在线调整开放 API Key 的名称、角色、账号标签隔离范围或启停状态（不轮换明文密钥，外部自动化流程零中断）。
pub async fn update_api_key(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<UpdateApiKeyReq>,
) -> AppResult<Json<ApiKeyRecord>> {
    if req.name.is_none()
        && req.role.is_none()
        && req.allowed_tags.is_none()
        && req.enabled.is_none()
    {
        return Err(AppError::bad_request("请至少指定一项要修改的 API Key 属性"));
    }
    let is_self_key = principal.api_key_id.as_deref() == Some(id.as_str());
    let next_name: Option<String> = if let Some(ref raw_name) = req.name {
        let cleaned: String = raw_name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect::<String>()
            .trim()
            .to_string();
        if cleaned.is_empty() {
            return Err(AppError::bad_request("API Key 名称不能为空"));
        }
        Some(cleaned)
    } else {
        None
    };
    let next_role: Option<String> = if let Some(ref raw_role) = req.role {
        let r = normalize_api_key_role(raw_role, false)?;
        if is_self_key && r != "admin" {
            return Err(AppError::bad_request("不能降级当前正在鉴权的管理员 API Key 角色"));
        }
        Some(r.to_string())
    } else {
        None
    };
    if is_self_key && req.enabled == Some(false) {
        return Err(AppError::bad_request("不能停用当前正在鉴权的 API Key"));
    }
    let st = state.storage.clone();
    let id_b = id.clone();
    let req_tags = req.allowed_tags;
    let req_enabled = req.enabled;
    let rec = tokio::task::spawn_blocking(move || -> AppResult<ApiKeyRecord> {
        let prev = st
            .get_api_key(&id_b)?
            .ok_or_else(|| AppError::not_found("API Key 不存在"))?;
        let eff_role = next_role.as_deref().unwrap_or(&prev.role);
        let next_tags: Option<Vec<String>> = if let Some(ref raw_tags) = req_tags {
            if eff_role == "admin" {
                Some(Vec::new())
            } else {
                Some(normalize_api_key_tags(raw_tags)?)
            }
        } else if eff_role == "admin" && !prev.allowed_tags.is_empty() {
            Some(Vec::new())
        } else {
            None
        };
        st.update_api_key_atomic(
            &id_b,
            next_name.as_deref(),
            next_role.as_deref(),
            next_tags.as_deref(),
            req_enabled,
        )?
        .ok_or_else(|| AppError::not_found("API Key 不存在或已被吊销"))
    })
    .await
    .map_err(|e| AppError::internal(format!("更新 API Key 线程异常: {e}")))??;
    let scope_desc = if rec.role == "admin" || rec.allowed_tags.is_empty() {
        "全部分组".to_string()
    } else {
        format!("限标签 [{}]", rec.allowed_tags.join(","))
    };
    state.tasks.append_audit_log(
        "-",
        "更新开放 API Key",
        "成功",
        &format!(
            "「{}」({}) · 角色 {} · {} · {}",
            rec.name,
            rec.key_prefix,
            rec.role,
            scope_desc,
            if rec.enabled { "启用" } else { "停用" }
        ),
        &principal.username,
    );
    Ok(Json(rec))
}

/// 原子轮换开放 API Key 明文密钥（保留原名称、角色与标签范围；旧密钥立即失效，新明文仅返回一次）。
pub async fn rotate_api_key(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let (raw_key, new_prefix, new_hash) = generate_api_key();
    let st = state.storage.clone();
    let id_b = id.clone();
    let (old_prefix, updated) =
        tokio::task::spawn_blocking(move || -> AppResult<(String, ApiKeyRecord)> {
            let existing = st
                .get_api_key(&id_b)?
                .ok_or_else(|| AppError::not_found("API Key 不存在"))?;
            let old_prefix = existing.key_prefix.clone();
            let updated = st
                .rotate_api_key(&id_b, &new_prefix, &new_hash)?
                .ok_or_else(|| AppError::not_found("API Key 不存在"))?;
            Ok((old_prefix, updated))
        })
        .await
        .map_err(|e| AppError::internal(format!("轮换 API Key 线程异常: {e}")))??;
    state.tasks.append_audit_log(
        "-",
        "轮换开放 API Key",
        "成功",
        &format!("「{}」前缀 {} → {}", updated.name, old_prefix, updated.key_prefix),
        &principal.username,
    );
    Ok(Json(json!({
        "record": updated,
        "plaintext_key": raw_key,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ToggleApiKeyReq {
    pub enabled: bool,
}

pub async fn toggle_api_key(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<ToggleApiKeyReq>,
) -> AppResult<Json<ApiKeyRecord>> {
    if !req.enabled && principal.api_key_id.as_deref() == Some(id.as_str()) {
        return Err(AppError::bad_request("不能停用当前正在鉴权的 API Key"));
    }
    let st = state.storage.clone();
    let id_b = id.clone();
    let enabled = req.enabled;
    let updated = tokio::task::spawn_blocking(move || st.toggle_api_key(&id_b, enabled))
        .await
        .map_err(|e| AppError::internal(format!("更新 API Key 状态线程异常: {e}")))??
        .ok_or_else(|| AppError::not_found("API Key 不存在"))?;
    state.tasks.append_audit_log(
        "-",
        "更新 API Key 状态",
        "成功",
        &format!(
            "「{}」({}) -> {}",
            updated.name,
            updated.key_prefix,
            if updated.enabled { "启用" } else { "禁用" }
        ),
        &principal.username,
    );
    Ok(Json(updated))
}

pub async fn delete_api_key(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    if principal.api_key_id.as_deref() == Some(id.as_str()) {
        return Err(AppError::bad_request("不能吊销当前正在鉴权的 API Key"));
    }
    let st = state.storage.clone();
    let id_b = id.clone();
    let (existing, deleted) =
        tokio::task::spawn_blocking(move || -> AppResult<(Option<ApiKeyRecord>, bool)> {
            let existing = st.get_api_key(&id_b)?;
            let deleted = st.delete_api_key(&id_b)?;
            Ok((existing, deleted))
        })
        .await
        .map_err(|e| AppError::internal(format!("吊销 API Key 线程异常: {e}")))??;
    if !deleted {
        return Err(AppError::not_found("API Key 不存在"));
    }
    let desc = existing
        .map(|k| format!("「{}」({})", k.name, k.key_prefix))
        .unwrap_or_else(|| id.clone());
    state.tasks.append_audit_log(
        "-",
        "吊销 API Key",
        "成功",
        &format!("已永久删除 API Key {desc}"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}
