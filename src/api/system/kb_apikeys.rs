//! AI 企业知识库 / FAQ 管理与开放 API Key（Personal Access Token）管理接口。

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::auth::{AuthPrincipal, generate_api_key};
use crate::error::{AppError, AppResult};
use crate::models::{ApiKeyRecord, KnowledgeBaseEntry};
use crate::notify::{format_kb_context, generate_ai_auto_reply, select_relevant_kb_entries};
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

pub async fn save_kb(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SaveKbReq>,
) -> AppResult<Json<KnowledgeBaseEntry>> {
    let title: String = req.title.trim().chars().take(120).collect();
    if title.is_empty() {
        return Err(AppError::bad_request("请填写知识库条目标题"));
    }
    let content: String = req.content.trim().chars().take(4000).collect();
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
        .map(|s| s.trim().chars().take(60).collect::<String>())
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
    let created_at = if let Some(ref eid) = explicit_id {
        state
            .storage
            .list_kb_entries()?
            .into_iter()
            .find(|x| x.id == *eid)
            .map(|x| x.created_at)
            .unwrap_or_else(|| now.clone())
    } else {
        now.clone()
    };
    let id = explicit_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let entry = KnowledgeBaseEntry {
        id,
        title: title.clone(),
        category: req.category.trim().chars().take(40).collect(),
        keywords,
        content,
        always_include: req.always_include,
        enabled: req.enabled,
        priority: req.priority.clamp(1, 999),
        created_at,
        updated_at: now,
    };
    state.storage.upsert_kb_entry(&entry)?;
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
    let existing_title = state
        .storage
        .list_kb_entries()
        .ok()
        .and_then(|list| list.into_iter().find(|x| x.id == id))
        .map(|x| x.title);
    let removed = state.storage.delete_kb_entry(&id)?;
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
    let action = match req.action.trim().to_ascii_lowercase().as_str() {
        "rename" | "merge" => "rename".to_string(),
        "delete" | "remove" => "delete".to_string(),
        _ => {
            return Err(AppError::bad_request(
                "不支持的知识库分类治理操作，请使用 rename 或 delete",
            ));
        }
    };
    let from_clean: String = req.from_category.trim().chars().take(40).collect();
    if from_clean.is_empty() {
        return Err(AppError::bad_request("请指定要操作的原知识库分类"));
    }
    let to_clean: String = if action == "rename" {
        let t: String = req.to_category.trim().chars().take(40).collect();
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
    let updated = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let entries = storage.list_kb_entries()?;
        let now = now_str();
        let mut count = 0usize;
        for mut entry in entries {
            let cur = entry.category.trim();
            if cur.eq_ignore_ascii_case(&from_b) && cur != to_b {
                entry.category = to_b.clone();
                entry.updated_at = now.clone();
                storage.upsert_kb_entry(&entry)?;
                count += 1;
            }
        }
        Ok(count)
    })
    .await
    .map_err(|e| AppError::internal(format!("知识库分类治理线程异常: {e}")))??;

    if updated > 0 {
        let (op_label, detail) = if action == "rename" {
            (
                "全局知识库分类改名/合并",
                format!("「{from_clean}」→「{to_clean}」，更新 {updated} 条知识条目"),
            )
        } else {
            (
                "全局清空知识库分类",
                format!("已从 {updated} 条知识条目清除分类「{from_clean}」"),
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
    let fallback_cat: String = default_category.trim().chars().take(40).collect();
    let mut entries = Vec::new();

    if trimmed.starts_with('[') {
        let items: Vec<BulkKbJsonItem> = serde_json::from_str(trimmed)
            .map_err(|e| AppError::bad_request(format!("知识库 JSON 格式无效: {e}")))?;
        for it in items.into_iter().take(200) {
            let title: String = it.title.trim().chars().take(120).collect();
            let content: String = it.content.trim().chars().take(4000).collect();
            if title.is_empty() || content.is_empty() {
                continue;
            }
            let cat_raw = it.category.trim();
            let category = if cat_raw.is_empty() {
                fallback_cat.clone()
            } else {
                cat_raw.chars().take(40).collect()
            };
            let mut seen_kw = std::collections::HashSet::new();
            let keywords: Vec<String> = it
                .keywords
                .into_iter()
                .map(|s| s.trim().chars().take(60).collect::<String>())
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
        let mut cur_lines: Vec<String> = Vec::new();
        let flush = |entries: &mut Vec<KnowledgeBaseEntry>,
                     title: &mut String,
                     cat: &mut String,
                     kws: &mut Vec<String>,
                     lines: &mut Vec<String>| {
            let t: String = title.trim().chars().take(120).collect();
            let body: String = lines.join("\n").trim().chars().take(4000).collect();
            if !t.is_empty() && !body.is_empty() && entries.len() < 200 {
                let entry_cat: String = if cat.trim().is_empty() {
                    fallback_cat.clone()
                } else {
                    cat.trim().chars().take(40).collect()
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
            lines.clear();
        };

        for line in trimmed.lines() {
            let l = line.trim();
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
                    &mut cur_lines,
                );
                cur_title = rest.trim().to_string();
                continue;
            }
            if cur_title.is_empty() {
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
                let c = rest.trim();
                if !c.is_empty() {
                    cur_category = c.chars().take(40).collect();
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
                    let clean: String = part.trim().chars().take(60).collect();
                    if !clean.is_empty()
                        && !cur_keywords
                            .iter()
                            .any(|existing| existing.to_lowercase() == clean.to_lowercase())
                    {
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
pub struct TestKbReq {
    pub query: String,
    #[serde(default)]
    pub with_ai: bool,
    #[serde(default)]
    pub rule_prompt: String,
}

/// 在线模拟客户提问：即时预览命中的企业知识库 FAQ 条目，并可选调用大模型试生成真实回复效果。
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
    let storage = state.storage.clone();
    let all = tokio::task::spawn_blocking(move || storage.list_kb_entries())
        .await
        .map_err(|e| AppError::internal(format!("读取知识库线程异常: {e}")))??;
    let matched = select_relevant_kb_entries(&all, q, 6);
    let context = format_kb_context(&matched);

    let ai_reply = if req.with_ai {
        let settings = state.storage.get_settings()?;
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

fn normalize_api_key_tags(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        for part in item.split([',', '，', ';', '；']) {
            let clean: String = part
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .take(32)
                .collect();
            if !clean.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&clean)) {
                out.push(clean);
            }
            if out.len() >= 20 {
                break;
            }
        }
        if out.len() >= 20 {
            break;
        }
    }
    out
}

pub async fn create_api_key(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateApiKeyReq>,
) -> AppResult<Json<serde_json::Value>> {
    let name: String = req.name.trim().chars().take(80).collect();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写 API Key 名称（例如：n8n 线索对接）"));
    }
    let role = normalize_api_key_role(&req.role, true)?;
    let allowed_tags = if role == "admin" {
        Vec::new()
    } else {
        normalize_api_key_tags(&req.allowed_tags)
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
    state.storage.upsert_api_key(&rec)?;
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
    let mut rec = state
        .storage
        .get_api_key(&id)?
        .ok_or_else(|| AppError::not_found("API Key 不存在"))?;

    let is_self_key = principal.api_key_id.as_deref() == Some(id.as_str());
    if is_self_key {
        if req.enabled == Some(false) {
            return Err(AppError::bad_request("不能停用当前正在鉴权的 API Key"));
        }
        if let Some(ref r) = req.role {
            if normalize_api_key_role(r, false)? != "admin" {
                return Err(AppError::bad_request("不能降级当前正在鉴权的管理员 API Key 角色"));
            }
        }
    }

    if let Some(ref raw_name) = req.name {
        let cleaned: String = raw_name.trim().chars().take(80).collect();
        if cleaned.is_empty() {
            return Err(AppError::bad_request("API Key 名称不能为空"));
        }
        rec.name = cleaned;
    }
    if let Some(ref raw_role) = req.role {
        rec.role = normalize_api_key_role(raw_role, false)?.to_string();
    }
    if let Some(ref raw_tags) = req.allowed_tags {
        rec.allowed_tags = if rec.role == "admin" {
            Vec::new()
        } else {
            normalize_api_key_tags(raw_tags)
        };
    } else if rec.role == "admin" && !rec.allowed_tags.is_empty() {
        rec.allowed_tags.clear();
    }
    if let Some(en) = req.enabled {
        rec.enabled = en;
    }

    state.storage.upsert_api_key(&rec)?;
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
    let existing = state
        .storage
        .get_api_key(&id)?
        .ok_or_else(|| AppError::not_found("API Key 不存在"))?;
    let old_prefix = existing.key_prefix.clone();
    let (raw_key, new_prefix, new_hash) = generate_api_key();
    let updated = state
        .storage
        .rotate_api_key(&id, &new_prefix, &new_hash)?
        .ok_or_else(|| AppError::not_found("API Key 不存在"))?;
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
    let updated = state
        .storage
        .toggle_api_key(&id, req.enabled)?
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
    let existing = state.storage.get_api_key(&id).ok().flatten();
    let deleted = state.storage.delete_api_key(&id)?;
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
