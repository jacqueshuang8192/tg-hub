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
    let keywords: Vec<String> = req
        .keywords
        .into_iter()
        .map(|s| s.trim().chars().take(60).collect::<String>())
        .filter(|s| !s.is_empty())
        .take(30)
        .collect();
    let now = now_str();
    let id = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let created_at = state
        .storage
        .list_kb_entries()
        .ok()
        .and_then(|list| list.into_iter().find(|x| x.id == id))
        .map(|x| x.created_at)
        .unwrap_or_else(|| now.clone());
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
    let removed = state.storage.delete_kb_entry(&id)?;
    if !removed {
        return Err(AppError::not_found("知识库条目不存在"));
    }
    state.tasks.append_audit_log(
        "-",
        "维护 AI 知识库",
        "成功",
        &format!("删除知识库条目 {id}"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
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
    let all = state.storage.list_kb_entries().unwrap_or_default();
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

pub async fn create_api_key(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateApiKeyReq>,
) -> AppResult<Json<serde_json::Value>> {
    let name: String = req.name.trim().chars().take(80).collect();
    if name.is_empty() {
        return Err(AppError::bad_request("请填写 API Key 名称（例如：n8n 线索对接）"));
    }
    let role = match req.role.trim() {
        "admin" => "admin",
        "support" => "support",
        _ => "operator",
    };
    let allowed_tags: Vec<String> = if role == "admin" {
        Vec::new()
    } else {
        let mut out = Vec::new();
        for t in req.allowed_tags {
            let clean: String = t.trim().chars().take(32).collect();
            if !clean.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&clean)) {
                out.push(clean);
            }
            if out.len() >= 20 {
                break;
            }
        }
        out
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
pub struct ToggleApiKeyReq {
    pub enabled: bool,
}

pub async fn toggle_api_key(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    Json(req): Json<ToggleApiKeyReq>,
) -> AppResult<Json<ApiKeyRecord>> {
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
    let deleted = state.storage.delete_api_key(&id)?;
    if !deleted {
        return Err(AppError::not_found("API Key 不存在"));
    }
    state.tasks.append_audit_log(
        "-",
        "吊销 API Key",
        "成功",
        &format!("已永久删除 API Key {id}"),
        &principal.username,
    );
    Ok(Json(json!({ "ok": true })))
}
