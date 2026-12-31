//! HTTP API 路由装配、静态前端嵌入、SSE 实时推送与安全响应头中间件。
//!
//! - `/api/health` 与 `/api/auth/{login,logout,me}` 为公开接口
//! - 其余 `/api/**` 统一经过 [`require_auth_middleware`] JWT Cookie 鉴权
//! - 非 `/api` 路径由 [`rust_embed`] 托管内置的 Vue 3 单页应用（SPA 回退到 `index.html`）

pub mod accounts;
pub mod bots;
pub mod broadcast;
pub mod direct;
pub mod groups;
pub mod growth;
pub mod history;
pub mod omnichannel;
pub mod profile;
pub mod roles;
pub mod system;

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use async_stream::stream;
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use chrono::Utc;
use rust_embed::Embed;
use serde_json::json;
use tokio::sync::broadcast as tokio_broadcast;
use tokio_util::sync::CancellationToken;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use crate::auth::{
    AuthPrincipal, LoginRateLimiter, change_password_handler, login_handler, logout_handler,
    me_handler, require_auth_middleware,
};
use crate::config::AppConfig;
use crate::error::{AppError, AppResult};
use crate::models::{SseEvent, TaskKind};
use crate::storage::Storage;
use crate::tasks::TaskManager;
use crate::telegram::account_ops::PhoneLoginManager;
use crate::telegram::history_ops::HistoryClientPool;

/// 通过 `rust-embed` 将前端构建产物 `web/dist` 直接打包进单一二进制文件。
#[derive(Embed)]
#[folder = "web/dist"]
struct FrontendAssets;

/// 跨请求共享的全局应用状态（在 Axum 路由间通过 `Arc` 零成本克隆传递）。
#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub storage: Arc<Storage>,
    pub tasks: Arc<TaskManager>,
    pub phone_logins: Arc<PhoneLoginManager>,
    pub login_limiter: Arc<LoginRateLimiter>,
    pub token_version: Arc<AtomicI64>,
    pub history_pool: Arc<HistoryClientPool>,
    pub sse_tx: tokio_broadcast::Sender<SseEvent>,
    /// 全局停机取消令牌：用于立即结束所有在线 SSE 长连接，防止容器重启卡满优雅停机超时
    pub shutdown_cancel: CancellationToken,
    /// 进程启动单调时间戳，用于 `/api/health` 汇报运行时长
    pub started_at: Instant,
}

/// 构建完整 HTTP 服务路由（公开接口 + 鉴权业务接口 + 前端静态资源 + 安全响应头与请求体限流）。
pub fn build_router(state: AppState) -> Router {
    let body_limit = state.config.upload_limit_mb * 1024 * 1024;

    let public_api = Router::new()
        .route("/health", get(health_handler))
        .route(
            "/auth/login",
            post(login_handler).layer(RequestBodyLimitLayer::new(16 * 1024)),
        )
        .route(
            "/auth/logout",
            post(logout_handler).layer(RequestBodyLimitLayer::new(16 * 1024)),
        )
        .route("/auth/me", get(me_handler))
        .route(
            "/webhooks/telegram-bot/{bot_id}",
            post(bots::receive_telegram_bot_webhook_handler)
                .layer(RequestBodyLimitLayer::new(1024 * 1024)),
        )
        .with_state(state.clone());

    let protected_api = Router::new()
        // Auth management
        .route("/auth/password", post(change_password_handler))
        // SSE real-time events
        .route("/events", get(sse_handler))
        // Dashboard & system
        .route("/dashboard", get(system::dashboard_handler))
        .route("/settings", get(system::get_settings).put(system::save_settings))
        .route("/proxy/test", post(system::test_proxy_handler))
        // Persistent reusable proxy asset pool & dead-proxy failover
        .route("/proxies", get(system::list_proxies))
        .route("/proxies/import", post(system::import_proxies))
        .route("/proxies/test", post(system::test_proxies))
        .route("/proxies/assign", post(system::assign_proxies_from_pool))
        .route("/proxies/replace-failed", post(system::replace_failed_proxies))
        .route("/proxies/migrate-batch", post(system::migrate_proxies_batch))
        .route("/proxies/rebalance", post(system::rebalance_overloaded_proxies))
        .route(
            "/proxies/sync-from-accounts",
            post(system::sync_proxies_from_accounts),
        )
        .route("/proxies/prune-failed", post(system::prune_failed_proxies))
        .route("/proxies/batch-note", post(system::batch_update_proxy_note))
        .route("/proxies/batch-delete", post(system::batch_delete_proxies))
        .route("/proxies/probe-exit-ips", post(system::probe_proxy_exit_ips))
        .route("/proxies/patrol-now", post(system::patrol_proxies_now))
        .route(
            "/proxies/{id}",
            patch(system::update_proxy).delete(system::delete_proxy),
        )
        .route("/notifications/test", post(system::test_notification))
        .route("/notifications/daily-digest", post(system::send_daily_digest_handler))
        .route(
            "/notifications/event-webhook-test",
            post(system::test_event_webhook_handler),
        )
        .route(
            "/notifications/event-webhook-logs",
            get(system::list_event_webhook_logs).delete(system::clear_event_webhook_logs),
        )
        .route(
            "/notifications/event-webhook-logs/replay-failed",
            post(system::replay_failed_event_webhook_logs),
        )
        .route(
            "/notifications/event-webhook-logs/{id}/replay",
            post(system::replay_event_webhook_log),
        )
        .route("/settings/translate-test", post(system::test_translate_handler))
        // AI Knowledge Base / FAQ
        .route("/kb", get(system::list_kb).post(system::save_kb))
        .route("/kb/import", post(system::import_kb))
        .route("/kb/ai-extract", post(system::ai_extract_kb))
        .route("/kb/batch-toggle", post(system::batch_toggle_kb))
        .route("/kb/batch-delete", post(system::batch_delete_kb))
        .route("/kb/categories/manage", post(system::manage_kb_category))
        .route("/kb/test", post(system::test_kb))
        .route("/kb/{id}", delete(system::delete_kb))
        // Open API Keys (Personal Access Tokens, admin only)
        .route("/api-keys", get(system::list_api_keys).post(system::create_api_key))
        .route("/api-keys/{id}/toggle", patch(system::toggle_api_key))
        .route("/api-keys/{id}/rotate", post(system::rotate_api_key))
        .route(
            "/api-keys/{id}",
            patch(system::update_api_key)
                .put(system::update_api_key)
                .delete(system::delete_api_key),
        )
        .route("/system/metrics", get(system::system_metrics))
        .route("/system/diagnostics", get(system::system_diagnostics_handler))
        .route("/system/risk-report", get(system::system_risk_report_handler))
        .route("/system/report/export", get(system::export_executive_report_handler))
        .route("/openapi.json", get(system::get_openapi_spec))
        .route(
            "/system/auto-deletes",
            get(system::list_pending_auto_deletes_handler),
        )
        .route(
            "/system/auto-deletes/cancel",
            post(system::cancel_pending_auto_deletes_handler),
        )
        .route("/system/storage", get(system::get_storage_stats))
        .route("/system/storage/clean", post(system::clean_storage))
        .route("/system/storage/compact", post(system::compact_storage_db))
        .route("/system/backup", get(system::download_backup_zip))
        .route("/system/backup/inspect", post(system::inspect_uploaded_backup_zip))
        .route("/system/backup/restore", post(system::restore_backup_zip))
        .route("/system/backups", get(system::list_local_backups))
        .route("/system/backups/run", post(system::run_local_backup))
        .route(
            "/system/backups/batch-delete",
            post(system::batch_delete_local_backups),
        )
        .route(
            "/system/backups/{name}",
            get(system::download_local_backup).delete(system::delete_local_backup),
        )
        .route("/system/backups/{name}/inspect", get(system::inspect_local_backup))
        .route("/system/backups/{name}/restore", post(system::restore_local_backup))
        .route("/system/mysql/test", post(system::test_mysql_handler))
        .route(
            "/system/mysql/migrate-from-sqlite",
            post(system::migrate_from_sqlite_handler),
        )
        .route("/templates", get(system::list_templates).post(system::save_template))
        .route("/templates/preview", post(system::preview_spintax))
        .route("/templates/ai-variants", post(system::generate_ai_variants))
        .route("/templates/batch-delete", post(system::batch_delete_templates))
        .route("/templates/{id}", delete(system::delete_template))
        .route("/presets", get(system::list_presets).post(system::save_preset))
        .route("/presets/batch-delete", post(system::batch_delete_presets))
        .route("/presets/clean-dead-groups", post(system::clean_dead_groups_from_presets))
        .route("/presets/leave-dead-groups", post(system::leave_dead_groups))
        .route("/presets/{id}", delete(system::delete_preset))
        // Multi-role team sub-users (RBAC, admin only)
        .route("/users", get(system::list_users).post(system::create_user))
        .route("/users/{id}", patch(system::update_user).delete(system::delete_user))
        .route("/schedules", get(system::list_schedules).post(system::save_schedule))
        .route("/schedules/batch-toggle", post(system::batch_toggle_schedules))
        .route("/schedules/batch-delete", post(system::batch_delete_schedules))
        .route("/schedules/{id}", delete(system::delete_schedule))
        .route("/schedules/{id}/toggle", patch(system::toggle_schedule))
        .route("/schedules/{id}/run-now", post(system::run_schedule_now))
        .route("/logs", get(system::list_logs).delete(system::clear_logs))
        .route("/logs/export", get(system::export_logs))
        .route("/logs/export-csv", get(system::export_logs_csv))
        // Unified tasks & recovery
        .route("/tasks", get(system::list_tasks))
        .route("/tasks/batch", post(system::batch_tasks))
        .route("/tasks/stop-all", post(system::stop_all_tasks))
        .route("/tasks/purge-finished", post(system::purge_finished_tasks))
        .route("/tasks/{id}", get(system::get_task).patch(system::rename_task).delete(system::delete_task))
        .route("/tasks/{id}/items", get(system::get_task_items))
        .route("/tasks/{id}/stop", post(system::stop_task))
        .route("/tasks/{id}/resume", post(system::resume_task))
        .route("/tasks/{id}/clone", post(system::clone_task))
        .route("/tasks/{id}/retry-failed", post(system::retry_failed_task))
        // Accounts
        .route("/accounts", get(accounts::list_accounts))
        .route("/accounts/import", post(accounts::import_accounts))
        .route("/accounts/import-string", post(accounts::import_string_sessions))
        .route("/accounts/export", post(accounts::export_accounts))
        .route("/accounts/export-string", post(accounts::export_string_sessions))
        .route("/accounts/batch-security", post(accounts::start_batch_security_harden))
        .route("/accounts/batch-mute-archive", post(accounts::start_batch_mute_archive))
        .route("/accounts/batch-connection", post(accounts::batch_update_connection))
        .route("/accounts/batch-remark", post(accounts::batch_update_remark))
        .route("/accounts/batch-tags", post(accounts::batch_update_tags))
        .route("/accounts/tags/manage", post(accounts::manage_account_tag))
        .route("/accounts/batch-test-proxy", post(accounts::batch_test_proxy))
        .route("/accounts/batch-refresh-groups", post(accounts::batch_refresh_groups))
        .route("/accounts/warmup", post(accounts::start_warmup_task))
        .route(
            "/accounts/nurture/run-check",
            post(accounts::run_account_nurture_check_handler),
        )
        // Account Roles & Automated Playbooks (Inviter / Engager / Daily Collector)
        .route(
            "/roles",
            get(roles::list_account_roles_handler).post(roles::save_account_role_handler),
        )
        .route(
            "/roles/batch-toggle",
            post(roles::batch_toggle_account_roles_handler),
        )
        .route("/roles/export", get(roles::export_account_roles_handler))
        .route("/roles/ai-scripts", post(roles::generate_role_engage_scripts_handler))
        .route(
            "/roles/schedule-timeline",
            get(roles::role_schedule_timeline_handler),
        )
        .route("/roles/intel/search", get(roles::search_role_intel_handler))
        .route(
            "/roles/intel/summarize",
            post(roles::summarize_role_intel_handler),
        )
        .route("/roles/import", post(roles::import_account_roles_handler))
        .route("/roles/drafts", get(roles::list_role_digest_drafts_handler))
        .route(
            "/roles/drafts/clear-processed",
            post(roles::clear_processed_role_digest_drafts_handler),
        )
        .route(
            "/roles/drafts/{draft_id}/publish",
            post(roles::publish_role_digest_draft_handler),
        )
        .route(
            "/roles/drafts/{draft_id}",
            delete(roles::delete_role_digest_draft_handler),
        )
        .route("/roles/{id}", delete(roles::delete_account_role_handler))
        .route("/roles/{id}/toggle", patch(roles::toggle_account_role_handler))
        .route("/roles/{id}/run", post(roles::run_account_role_handler))
        .route(
            "/roles/{id}/preview-digest",
            post(roles::preview_role_digest_handler),
        )
        .route(
            "/roles/{id}/preview-engage",
            post(roles::preview_role_engage_handler),
        )
        .route(
            "/roles/{id}/seen-digest",
            delete(roles::clear_role_digest_seen_handler),
        )
        .route(
            "/roles/{id}/invite-ledger",
            delete(roles::clear_role_invite_ledger_handler),
        )
        .route(
            "/roles/{id}/engage-memory",
            delete(roles::clear_role_engage_memory_handler),
        )
        .route(
            "/roles/{id}/write-blocks",
            delete(roles::clear_role_write_blocks_handler),
        )
        .route("/accounts/engage", post(growth::start_engage_task))
        .route("/accounts/appeal-restriction", post(growth::start_spam_appeal_task))
        .route("/accounts/clean-dialogs", post(growth::start_clean_dialogs_task))
        .route("/accounts/delete", post(accounts::delete_accounts))
        .route("/accounts/check-login", post(accounts::start_login_check))
        .route("/accounts/check-restrictions", post(accounts::start_restriction_check))
        .route("/accounts/api-defaults", get(accounts::get_api_defaults))
        .route("/accounts/phone-login/start", post(accounts::phone_login_start))
        .route("/accounts/phone-login/submit", post(accounts::phone_login_submit))
        .route("/accounts/phone-login/{login_id}", delete(accounts::phone_login_cancel))
        .route("/accounts/qr-login/start", post(accounts::qr_login_start))
        .route("/accounts/qr-login/poll", post(accounts::qr_login_poll))
        .route("/accounts/qr-login/password", post(accounts::qr_login_password))
        .route("/accounts/qr-login/{login_id}", delete(accounts::qr_login_cancel))
        .route("/accounts/{id}/remark", patch(accounts::update_remark))
        .route("/accounts/{id}/tags", patch(accounts::update_tags))
        .route("/accounts/{id}/connection", patch(accounts::update_connection))
        .route("/accounts/{id}/joined-groups", get(accounts::get_joined_groups).post(accounts::refresh_joined_groups))
        .route("/accounts/{id}/groups/search", get(groups::search_public_groups_handler))
        .route(
            "/accounts/{id}/groups/recommendations",
            get(groups::get_channel_recommendations_handler),
        )
        .route("/accounts/{id}/groups/create", post(groups::create_group_handler))
        .route(
            "/accounts/{id}/groups/share-folder",
            post(groups::export_share_folder_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/full-info",
            get(groups::get_group_full_info_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/stats",
            get(groups::get_group_stats_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/members",
            get(groups::list_group_members_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/admin-log",
            get(groups::list_group_admin_log_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/permissions",
            post(groups::set_group_permissions_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/toggles",
            post(groups::toggle_group_security_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/admins",
            post(groups::edit_group_admin_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/moderate",
            post(groups::moderate_group_member_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/topics",
            get(groups::list_forum_topics).post(groups::create_forum_topic_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/topics/{topic_id}",
            patch(groups::edit_forum_topic_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/info",
            patch(groups::edit_group_info_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/photo",
            post(groups::update_group_photo_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/discussion",
            post(groups::set_channel_discussion_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/invite-link",
            post(groups::export_group_invite_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/invite-links",
            get(groups::list_group_invites_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/invite-link/revoke",
            post(groups::revoke_group_invite_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/join-requests",
            get(groups::list_join_requests_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/join-requests/one",
            post(groups::resolve_one_join_request_handler),
        )
        .route(
            "/accounts/{id}/groups/{group_id}/join-requests/resolve",
            post(groups::resolve_join_requests_handler),
        )
        .route("/accounts/{id}/mute-archive", post(accounts::start_mute_archive))
        .route("/accounts/{id}/devices", get(accounts::list_devices))
        .route("/accounts/{id}/devices/kick", post(accounts::kick_devices))
        .route("/accounts/{id}/devices/ttl", post(accounts::set_device_ttl))
        .route("/accounts/{id}/web-sessions", get(accounts::list_web_sessions))
        .route(
            "/accounts/{id}/web-sessions/kick",
            post(accounts::kick_web_sessions),
        )
        .route("/accounts/{id}/2fa", get(accounts::get_twofa).post(accounts::update_twofa))
        .route(
            "/accounts/{id}/2fa/decline-reset",
            post(accounts::decline_twofa_reset),
        )
        .route(
            "/accounts/{id}/drafts/clear",
            post(accounts::clear_account_drafts),
        )
        .route(
            "/accounts/{id}/profile/live",
            get(accounts::get_account_live_profile_handler)
                .patch(accounts::patch_account_live_profile_handler),
        )
        .route(
            "/accounts/{id}/profile/avatar",
            post(accounts::update_account_avatar_handler),
        )
        .route(
            "/accounts/{id}/profile/personal-channel",
            post(accounts::set_account_personal_channel_handler),
        )
        .route(
            "/accounts/{id}/privacy",
            get(accounts::get_account_privacy).patch(accounts::patch_account_privacy),
        )
        .route("/accounts/{id}/contacts", get(accounts::list_account_contacts_handler))
        .route(
            "/accounts/{id}/contacts/add",
            post(accounts::add_account_contact_handler),
        )
        .route(
            "/accounts/{id}/contacts/delete",
            post(accounts::delete_account_contact_handler),
        )
        .route("/accounts/{id}/blocked", get(accounts::list_blocked_peers))
        .route(
            "/accounts/{id}/blocked/unblock",
            post(accounts::unblock_blocked_peer),
        )
        .route("/accounts/{id}/otp", get(history::get_account_otp_handler))
        // Unified cross-account inbox + account dialog & message history
        .route("/inbox", get(history::unified_inbox))
        .route(
            "/inbox/notes",
            get(history::list_inbox_notes)
                .put(history::save_inbox_note)
                .delete(history::delete_inbox_note),
        )
        .route("/inbox/quick-lead", post(history::quick_save_inbox_lead))
        .route("/inbox/lead/{user_id}", get(history::get_inbox_lead))
        .route("/inbox/agents", get(history::list_inbox_agents))
        .route("/inbox/auto-assign", post(history::auto_assign_inbox_dialogs))
        .route("/inbox/handover", post(history::handover_inbox_dialogs))
        .route("/inbox/batch-action", post(history::batch_inbox_action))
        .route("/inbox/quick-blacklist", post(history::quick_blacklist_inbox_user))
        .route(
            "/inbox/quick-blacklist/{user_id}",
            delete(history::quick_unblacklist_inbox_user),
        )
        .route("/inbox/translate", post(history::translate_inbox_text))
        .route("/inbox/ai-draft", post(history::ai_draft_inbox_reply))
        .route("/inbox/ai-polish", post(history::ai_polish_inbox_draft_handler))
        .route("/inbox/summarize", post(history::summarize_inbox_dialog))
        .route("/accounts/{id}/dialogs", get(history::list_dialogs))
        .route(
            "/accounts/{id}/dialogs/folders",
            get(history::list_dialog_folders_handler).post(history::upsert_dialog_folder_handler),
        )
        .route(
            "/accounts/{id}/dialogs/folders/{filter_id}",
            delete(history::delete_dialog_folder_handler),
        )
        .route("/accounts/{id}/dialogs/read", post(history::mark_read))
        .route(
            "/accounts/{id}/dialogs/read-all",
            post(history::mark_all_dialogs_read),
        )
        .route("/accounts/{id}/dialogs/resolve", post(history::resolve_dialog))
        .route("/accounts/{id}/dialogs/action", post(history::dialog_action_handler))
        .route("/accounts/{id}/messages", get(history::list_messages))
        .route(
            "/accounts/{id}/messages/media-counts",
            get(history::get_dialog_media_counts_handler),
        )
        .route(
            "/accounts/{id}/messages/search-global",
            get(history::search_global_messages_handler),
        )
        .route("/accounts/{id}/messages/send", post(history::send_message))
        .route("/accounts/{id}/messages/send-media", post(history::send_media_message))
        .route("/accounts/{id}/messages/send-poll", post(history::send_poll_message_handler))
        .route("/accounts/{id}/messages/vote", post(history::vote_poll_message_handler))
        .route(
            "/accounts/{id}/messages/comments",
            get(history::list_post_comments_handler).post(history::send_post_comment_handler),
        )
        .route("/accounts/{id}/messages/forward", post(history::forward_message))
        .route("/accounts/{id}/messages/react", post(history::react_message))
        .route("/accounts/{id}/messages/pin", post(history::pin_message))
        .route(
            "/accounts/{id}/messages/unpin-all",
            post(history::unpin_all_messages_handler),
        )
        .route(
            "/accounts/{id}/messages/batch-delete",
            post(history::batch_delete_messages_handler),
        )
        .route("/accounts/{id}/messages/export", get(history::export_messages))
        .route("/accounts/{id}/messages/scheduled", get(history::list_scheduled_messages))
        .route(
            "/accounts/{id}/messages/scheduled/{msg_id}",
            delete(history::delete_scheduled_message_handler),
        )
        .route(
            "/accounts/{id}/messages/scheduled/{msg_id}/send",
            post(history::send_scheduled_message_now_handler),
        )
        .route(
            "/accounts/{id}/messages/{msg_id}",
            patch(history::edit_message).delete(history::delete_message),
        )
        .route("/accounts/{id}/messages/{msg_id}/media", get(history::get_message_media))
        // Profile
        .route("/profile/avatar", post(profile::upload_avatar))
        .route("/profile/usernames/generate", post(profile::generate_usernames))
        .route("/profile/usernames/check", post(profile::check_usernames))
        .route("/profile/ai-personas", post(profile::generate_ai_personas_handler))
        .route("/profile/apply", post(profile::apply_profile))
        // Groups (join / sync / leave / directory)
        .route("/groups/directory", get(groups::list_group_directory))
        .route("/groups/directory/batch-tags", post(groups::batch_update_group_tags))
        .route(
            "/groups/directory/batch-security",
            post(groups::batch_group_security_handler),
        )
        .route("/groups/directory/tags/manage", post(groups::manage_group_tag))
        .route("/groups/directory/write-blocks", delete(groups::clear_group_write_blocks_handler))
        .route("/groups/directory/{group_id}/meta", axum::routing::put(groups::save_group_meta))
        .route("/groups/parse", post(groups::parse_links))
        .route("/groups/precheck", post(groups::precheck_links))
        .route("/groups/sync/{account_id}", get(groups::sync_from_master))
        .route("/groups/join", post(groups::start_join_task))
        .route("/groups/invite", post(growth::start_invite_task))
        .route(
            "/growth/invite/precheck",
            post(growth::precheck_invite_targets_handler),
        )
        .route(
            "/growth/phone-resolve/precheck",
            post(growth::precheck_phone_resolve_handler),
        )
        .route(
            "/growth/phone-resolve",
            post(growth::start_phone_resolve_task),
        )
        .route(
            "/growth/phone-resolve/search",
            get(growth::search_phone_resolve_directory_handler),
        )
        .route(
            "/growth/phone-resolve/{task_id}/results",
            get(growth::get_phone_resolve_results_handler),
        )
        .route(
            "/growth/phone-resolve/{task_id}/export",
            get(growth::export_phone_resolve_results_handler),
        )
        .route(
            "/growth/phone-resolve/{task_id}/save-leads",
            post(growth::save_phone_resolve_to_leads_handler),
        )
        .route("/groups/leave", post(groups::start_leave_task))
        // Broadcast & 7x24 Channel Relay
        .route("/broadcast/image", post(broadcast::upload_image))
        .route("/broadcast/media", post(broadcast::upload_media))
        .route("/broadcast/test-send", post(broadcast::test_send_to_saved_messages))
        .route("/broadcast/precheck", post(broadcast::precheck_broadcast_targets_handler))
        .route("/broadcast/tasks", post(broadcast::create_task))
        .route("/relay/preview", post(growth::preview_relay_pipeline))
        .route(
            "/relay/source-health",
            get(growth::list_relay_source_health_handler)
                .delete(growth::clear_relay_source_health_handler),
        )
        .route("/relay/presets", get(growth::list_relay_presets).post(growth::save_relay_preset))
        .route("/relay/presets/{id}", delete(growth::delete_relay_preset))
        // Multi-Bot Management Matrix
        .route("/bots", get(bots::list_bots_handler).post(bots::create_bot_handler))
        .route("/bots/import", post(bots::batch_import_bots_handler))
        .route("/bots/sync-all", post(bots::sync_all_bots_handler))
        .route("/bots/batch-polling", post(bots::batch_toggle_polling_handler))
        .route("/bots/batch-tags", post(bots::batch_update_bot_tags_handler))
        .route("/bots/batch-webhook", post(bots::batch_bot_webhook_handler))
        .route("/bots/batch-delete", post(bots::batch_delete_bots_handler))
        .route("/bots/events/all", get(bots::list_all_bots_events_handler))
        .route("/bots/inbox/threads", get(bots::list_bot_inbox_threads_handler))
        .route(
            "/bots/inbox/read-all",
            post(bots::mark_all_bot_inbox_read_handler),
        )
        .route(
            "/bots/{id}/inbox/{chat_id}",
            delete(bots::delete_bot_inbox_thread_handler),
        )
        .route(
            "/bots/{id}/inbox/{chat_id}/messages",
            get(bots::list_bot_inbox_messages_handler),
        )
        .route(
            "/bots/{id}/inbox/{chat_id}/read",
            post(bots::mark_bot_inbox_read_handler),
        )
        .route(
            "/bots/{id}/inbox/{chat_id}/reply",
            post(bots::reply_bot_inbox_handler),
        )
        .route(
            "/bots/{id}/inbox/{chat_id}/ai-draft",
            post(bots::ai_draft_bot_inbox_handler),
        )
        .route(
            "/bots/analytics/matrix",
            get(bots::get_bot_matrix_analytics_handler),
        )
        .route(
            "/bots/subscribers/search",
            get(bots::search_matrix_bot_subscribers_handler),
        )
        .route(
            "/bots/matrix-broadcast",
            post(bots::matrix_broadcast_bots_handler),
        )
        .route(
            "/bots/{id}",
            patch(bots::update_bot_handler).delete(bots::delete_bot_handler),
        )
        .route("/bots/{id}/sync", post(bots::sync_bot_handler))
        .route(
            "/bots/{id}/profile",
            get(bots::get_bot_profile_handler).patch(bots::update_bot_profile_handler),
        )
        .route(
            "/bots/{id}/commands",
            get(bots::get_bot_commands_handler).put(bots::set_bot_commands_handler),
        )
        .route(
            "/bots/{id}/menu-button",
            get(bots::get_bot_menu_button_handler).post(bots::set_bot_menu_button_handler),
        )
        .route(
            "/bots/{id}/default-admin-rights",
            get(bots::get_bot_default_admin_rights_handler)
                .post(bots::set_bot_default_admin_rights_handler),
        )
        .route(
            "/bots/{id}/webhook",
            post(bots::set_bot_webhook_handler).delete(bots::delete_bot_webhook_handler),
        )
        .route("/bots/{id}/webhook/test", post(bots::test_bot_webhook_handler))
        .route("/bots/{id}/polling", post(bots::toggle_bot_polling_handler))
        .route("/bots/{id}/clone-config", post(bots::clone_bot_config_handler))
        .route("/bots/{id}/test-rule", post(bots::test_bot_rule_handler))
        .route(
            "/bots/{id}/events",
            get(bots::list_bot_events_handler).delete(bots::clear_bot_events_handler),
        )
        .route(
            "/bots/{id}/auto-deletes",
            get(bots::list_bot_auto_deletes_handler).delete(bots::cancel_bot_auto_deletes_handler),
        )
        .route("/bots/{id}/send", post(bots::send_bot_message_handler))
        .route("/bots/{id}/send-photo", post(bots::send_bot_local_photo_handler))
        .route(
            "/bots/{id}/send-document",
            post(bots::send_bot_document_handler),
        )
        .route(
            "/bots/{id}/send-media-group",
            post(bots::send_bot_media_group_handler),
        )
        .route(
            "/bots/{id}/send-media-group-upload",
            post(bots::send_bot_media_group_upload_handler),
        )
        .route(
            "/bots/{id}/relay-message",
            post(bots::relay_bot_message_handler),
        )
        .route("/bots/{id}/send-poll", post(bots::send_bot_poll_handler))
        .route("/bots/{id}/analytics", get(bots::get_bot_analytics_handler))
        .route(
            "/bots/{id}/stars/invoice",
            post(bots::create_or_send_bot_stars_invoice_handler),
        )
        .route(
            "/bots/{id}/stars/transactions",
            get(bots::list_bot_star_transactions_handler),
        )
        .route(
            "/bots/{id}/stars/refund",
            post(bots::refund_bot_star_payment_handler),
        )
        .route("/bots/{id}/broadcast", post(bots::broadcast_bot_handler))
        .route("/bots/{id}/chat-action", post(bots::bot_chat_action_handler))
        .route("/bots/{id}/chat-photo", post(bots::set_bot_chat_photo_handler))
        .route("/bots/{id}/message-action", post(bots::bot_message_action_handler))
        .route(
            "/bots/{id}/subscribers",
            get(bots::list_bot_subscribers_handler).post(bots::add_bot_subscriber_handler),
        )
        .route(
            "/bots/{id}/subscribers/sync-crm",
            post(bots::sync_bot_subscribers_to_crm_handler),
        )
        .route(
            "/bots/{id}/subscribers/import",
            post(bots::import_bot_subscribers_handler),
        )
        .route(
            "/bots/{id}/subscribers/batch-tags",
            post(bots::batch_update_bot_subscriber_tags_handler),
        )
        .route(
            "/bots/{id}/subscribers/prune-blocked",
            post(bots::prune_blocked_bot_subscribers_handler),
        )
        .route(
            "/bots/{id}/groups/audit",
            post(bots::audit_bot_groups_handler),
        )
        .route(
            "/bots/{id}/subscribers/{chat_id}",
            patch(bots::update_bot_subscriber_meta_handler)
                .delete(bots::delete_bot_subscriber_handler),
        )
        .route("/bots/{id}/set-alert-bot", post(bots::set_alert_bot_handler))
        .route("/relay/tasks", post(growth::create_relay_task))
        // Direct messages, lead scraping, persistent lead pool, auto-reply & dedup ledger
        .route("/direct/tasks", post(direct::create_task))
        .route("/direct/list-precheck", post(direct::precheck_direct_list_targets_handler))
        .route("/direct/keyword-test", post(direct::test_direct_keywords))
        .route("/direct/scrape", post(direct::scrape_leads))
        .route(
            "/direct/leads",
            get(direct::list_lead_pool)
                .post(direct::save_lead_pool)
                .delete(direct::clear_lead_pool),
        )
        .route("/direct/leads/batch", post(direct::batch_update_lead_pool))
        .route("/direct/leads/tags/manage", post(direct::manage_lead_pool_tag))
        .route("/direct/leads/import", post(direct::import_lead_pool))
        .route("/direct/leads/delete", post(direct::delete_lead_pool))
        .route("/direct/leads/hygiene", post(direct::lead_pool_hygiene_handler))
        .route("/direct/leads/export", get(direct::export_lead_pool_csv))
        .route("/direct/leads/{user_id}", patch(direct::update_lead_pool_item))
        .route(
            "/direct/leads/{user_id}/timeline",
            get(direct::list_lead_timeline_handler).post(direct::add_lead_timeline_note_handler),
        )
        .route("/direct/dedup", get(direct::dedup_stats).delete(direct::dedup_clear))
        .route("/direct/dedup/list", get(direct::dedup_list))
        .route("/direct/dedup/export", get(direct::dedup_export_csv))
        .route("/direct/dedup/blacklist", post(direct::dedup_add_blacklist))
        .route("/direct/dedup/batch-remove", post(direct::dedup_batch_remove))
        .route("/direct/dedup/{user_id}", delete(direct::dedup_remove))
        .route("/auto-reply/rules", get(direct::list_auto_reply_rules).post(direct::save_auto_reply_rule))
        .route("/auto-reply/rules/test", post(direct::test_auto_reply_rules))
        .route("/auto-reply/rules/batch-toggle", post(direct::batch_toggle_auto_reply_rules))
        .route("/auto-reply/rules/batch-delete", post(direct::batch_delete_auto_reply_rules))
        .route("/auto-reply/rules/reset-stats", post(direct::reset_auto_reply_rule_stats_handler))
        .route("/auto-reply/rules/{id}/toggle", patch(direct::toggle_auto_reply_rule))
        .route("/auto-reply/rules/{id}", delete(direct::delete_auto_reply_rule))
        .route(
            "/auto-reply/unmatched",
            get(direct::list_auto_reply_unmatched_handler)
                .delete(direct::clear_auto_reply_unmatched_handler),
        )
        .route("/auto-reply/tasks", post(direct::start_auto_reply_task))
        // Omnichannel Social Media Hub & Unified Inbox (Chatwoot-inspired)
        .route(
            "/omni/inboxes",
            get(omnichannel::list_omni_inboxes_handler)
                .post(omnichannel::create_omni_inbox_handler),
        )
        .route(
            "/omni/inboxes/{id}",
            put(omnichannel::update_omni_inbox_handler)
                .delete(omnichannel::delete_omni_inbox_handler),
        )
        .route(
            "/omni/inboxes/{id}/test",
            post(omnichannel::test_omni_inbox_handler),
        )
        .route(
            "/omni/inboxes/{id}/simulate",
            post(omnichannel::simulate_omni_inbound_handler),
        )
        .route(
            "/omni/inboxes/{id}/broadcast",
            post(omnichannel::broadcast_omni_inbox_handler),
        )
        .route(
            "/omni/conversations",
            get(omnichannel::list_omni_conversations_handler),
        )
        .route(
            "/omni/conversations/batch",
            post(omnichannel::batch_update_omni_conversations_handler),
        )
        .route(
            "/omni/conversations/{id}",
            patch(omnichannel::update_omni_conversation_handler)
                .delete(omnichannel::delete_omni_conversation_handler),
        )
        .route(
            "/omni/conversations/{id}/messages",
            get(omnichannel::get_omni_conversation_messages_handler)
                .post(omnichannel::send_omni_message_handler),
        )
        .route(
            "/omni/conversations/{id}/messages/{msg_id}/retry",
            post(omnichannel::retry_omni_message_handler),
        )
        .route(
            "/omni/conversations/{id}/ai-draft",
            post(omnichannel::omni_ai_draft_handler),
        )
        .route(
            "/omni/conversations/{id}/summarize",
            post(omnichannel::omni_ai_summarize_handler),
        )
        .route(
            "/omni/conversations/{id}/translate",
            post(omnichannel::omni_translate_handler),
        )
        .route(
            "/omni/conversations/{id}/run-macro",
            post(omnichannel::run_omni_macro_handler),
        )
        .route(
            "/omni/contacts",
            get(omnichannel::list_omni_contacts_handler),
        )
        .route(
            "/omni/contacts/export",
            get(omnichannel::export_omni_contacts_handler),
        )
        .route(
            "/omni/contacts/merge",
            post(omnichannel::merge_omni_contacts_handler),
        )
        .route(
            "/omni/contacts/{id}",
            patch(omnichannel::update_omni_contact_handler)
                .delete(omnichannel::delete_omni_contact_handler),
        )
        .route(
            "/omni/macros",
            get(omnichannel::list_omni_macros_handler)
                .post(omnichannel::save_omni_macro_handler),
        )
        .route(
            "/omni/macros/{id}",
            delete(omnichannel::delete_omni_macro_handler),
        )
        .route(
            "/omni/analytics",
            get(omnichannel::omni_analytics_handler),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_auth_middleware,
        ))
        .with_state(state.clone());

    // 跨站公开入口（外部社媒 Webhook 与官网嵌入 Live-Chat 小组件不依赖 HttpOnly Cookie，独立走签名/Widget Token 校验）
    let cross_origin_public_api = Router::new()
        .route(
            "/webhooks/channels/{inbox_id}",
            get(omnichannel::verify_channel_webhook_handler)
                .post(omnichannel::receive_channel_webhook_handler)
                .layer(RequestBodyLimitLayer::new(2 * 1024 * 1024)),
        )
        .route(
            "/widget/{token}/embed.js",
            get(omnichannel::serve_web_widget_embed_js_handler),
        )
        .route(
            "/widget/{token}/messages",
            get(omnichannel::widget_list_messages_handler)
                .post(omnichannel::widget_send_message_handler)
                .options(omnichannel::widget_messages_options_handler)
                .layer(RequestBodyLimitLayer::new(64 * 1024)),
        )
        .route(
            "/widget/{token}/csat",
            post(omnichannel::widget_submit_csat_handler)
                .options(omnichannel::widget_messages_options_handler)
                .layer(RequestBodyLimitLayer::new(16 * 1024)),
        )
        .with_state(state.clone());

    // 为所有 /api/** 状态变更接口统一挂载同源 CSRF 校验（防止跨站表单或恶意页面借用 HttpOnly Cookie 发起写入）
    let api_router = public_api
        .merge(protected_api)
        .layer(middleware::from_fn_with_state(
            state,
            csrf_origin_guard_middleware,
        ))
        .merge(cross_origin_public_api);

    // 为静态资源与大体积 JSON 启用 Gzip 响应压缩，同时显式排除 SSE 流防止缓冲阻塞
    let compression = CompressionLayer::new()
        .gzip(true)
        .compress_when(DefaultPredicate::new().and(NotForContentType::new("text/event-stream")));

    Router::new()
        .nest("/api", api_router)
        .fallback(serve_frontend)
        .layer(compression)
        .layer(middleware::from_fn(security_headers_middleware))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(RequestBodyLimitLayer::new(body_limit))
        .layer(TraceLayer::new_for_http())
}

/// 标准化 `host[:port]` 字符串用于同源比对（忽略大小写，并规范默认端口 80 / 443）。
fn normalize_authority(raw: &str, default_port: Option<u16>) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if let Some(dp) = default_port {
        let suffix = format!(":{dp}");
        if let Some(stripped) = trimmed.strip_suffix(&suffix) {
            return stripped.to_string();
        }
    }
    trimmed
}

/// 判断给定 `Origin` URL 的主机与端口是否与目标 `Host`（或受信任反代 `X-Forwarded-Host`）一致。
fn origin_matches_host(origin: &str, candidate_host: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin.trim()) else {
        return false;
    };
    let Some(host_str) = parsed.host_str() else {
        return false;
    };
    let default_port = match parsed.scheme() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    let origin_auth = match parsed.port() {
        Some(p) if Some(p) != default_port => format!("{host_str}:{p}"),
        _ => host_str.to_string(),
    };
    let norm_origin = normalize_authority(&origin_auth, default_port);
    let norm_host = normalize_authority(candidate_host, default_port);
    !norm_origin.is_empty() && norm_origin == norm_host
}

/// 校验单个 HTTP 请求是否通过同源 CSRF 防护规则。
///
/// 规则说明：
/// 1. 仅校验状态变更方法（`POST / PUT / PATCH / DELETE`），放行 `GET / HEAD / OPTIONS`；
/// 2. 携带显式 `Authorization: Bearer ...` 请求头的脚本/程序调用不依赖 Cookie，直接放行；
/// 3. 若浏览器发送了 `Sec-Fetch-Site: cross-site`，直接拒绝；
/// 4. 若携带 `Origin` 请求头，必须与当前 `Host`（或开启 `TRUST_PROXY` 时的 `X-Forwarded-Host`）严格同源。
pub fn is_csrf_request_allowed(method: &Method, headers: &HeaderMap, trust_proxy: bool) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    // 显式 Bearer 令牌（按 RFC 6750 忽略方案大小写且要求令牌非空）或 X-API-Key 调用不依赖浏览器自动附带的 Cookie
    if let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        let trimmed = auth.trim_start();
        if let Some((scheme, token)) = trimmed.split_once(' ') {
            if scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty() {
                return true;
            }
        }
    }
    if let Some(api_key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if !api_key.trim().is_empty() {
            return true;
        }
    }
    // 拒绝现代浏览器明确标记的跨站请求；任意非 UTF-8 畸形 Sec-Fetch-Site 头按 fail-closed 拦截
    for hv in headers.get_all("sec-fetch-site") {
        let Ok(sfs) = hv.to_str() else {
            return false;
        };
        if sfs.trim().eq_ignore_ascii_case("cross-site") {
            return false;
        }
    }
    let matches_expected_host = |src: &str| -> bool {
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !host.is_empty() && origin_matches_host(src, host) {
            return true;
        }
        if trust_proxy {
            // 与 X-Forwarded-For 保持一致：逆序遍历多帧 X-Forwarded-Host，仅取最右侧反代追加的非空 Host，
            // 防止客户端伪造首个 X-Forwarded-Host 绕过同源 CSRF 校验
            if let Some(xfh) = headers
                .get_all("x-forwarded-host")
                .iter()
                .rev()
                .filter_map(|v| v.to_str().ok())
                .find_map(|s| s.rsplit(',').find(|part| !part.trim().is_empty()))
            {
                if origin_matches_host(src, xfh) {
                    return true;
                }
            }
        }
        false
    };
    // 若存在任意 Origin 头（含多帧或畸形非 UTF-8），全部帧均须严格同源，绝不因首帧非 UTF-8 回退到 Referer 或放行
    let mut saw_origin = false;
    for hv in headers.get_all(header::ORIGIN) {
        saw_origin = true;
        let Ok(src) = hv.to_str() else {
            return false;
        };
        if !matches_expected_host(src) {
            return false;
        }
    }
    if saw_origin {
        return true;
    }
    // 缺少 Origin 但浏览器附带了 Referer（例如部分表单或降级客户端）时，同样对全部 Referer 帧执行 fail-closed 同源校验
    for hv in headers.get_all(header::REFERER) {
        let Ok(src) = hv.to_str() else {
            return false;
        };
        if !matches_expected_host(src) {
            return false;
        }
    }
    true
}

/// 同源 CSRF 防护中间件：拦截跨站写入请求，返回 403 中文错误提示。
async fn csrf_origin_guard_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !is_csrf_request_allowed(req.method(), req.headers(), state.config.trust_proxy) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "拒绝跨站写入请求（同源 CSRF 校验未通过）" })),
        )
            .into_response();
    }
    next.run(req).await
}

/// 为响应注入默认基础安全头；使用 `entry().or_insert()` 确保不覆盖具体路由已设置的更严格 CSP（例如媒体代理的 `sandbox` 策略）。
pub(crate) fn apply_default_security_headers(headers: &mut HeaderMap) {
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("DENY"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("no-referrer"));
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert_with(|| {
            HeaderValue::from_static("frame-ancestors 'none'; base-uri 'self'; object-src 'none'")
        });
    headers
        .entry(header::HeaderName::from_static("permissions-policy"))
        .or_insert_with(|| HeaderValue::from_static("camera=(), microphone=(), geolocation=()"));
    headers
        .entry(header::HeaderName::from_static(
            "x-permitted-cross-domain-policies",
        ))
        .or_insert_with(|| HeaderValue::from_static("none"));
}

async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    apply_default_security_headers(resp.headers_mut());
    resp
}

/// 公开健康检查接口：实时探测数据库连通性（带 3 秒超时护栏），停机收尾阶段返回 `503 draining`，
/// 并返回脱敏运行摘要（版本、引擎类型、运行时长与在跑任务数）。
async fn health_handler(State(state): State<AppState>) -> impl IntoResponse {
    let storage = state.storage.clone();
    let db_backend = if storage.is_mysql() { "mysql" } else { "sqlite" };
    if state.shutdown_cancel.is_cancelled() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "draining",
                "db": "ok",
                "db_backend": db_backend,
                "uptime_secs": state.started_at.elapsed().as_secs(),
                "running_tasks": state.tasks.running_ids().len(),
                "version": env!("CARGO_PKG_VERSION"),
                "ts": Utc::now().timestamp()
            })),
        );
    }
    let db_ok = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || storage.ping().is_ok()),
    )
    .await
    .ok()
    .and_then(|res| res.ok())
    .unwrap_or(false);
    let status = if db_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(json!({
            "status": if db_ok { "ok" } else { "degraded" },
            "db": if db_ok { "ok" } else { "error" },
            "db_backend": db_backend,
            "uptime_secs": state.started_at.elapsed().as_secs(),
            "running_tasks": state.tasks.running_ids().len(),
            "version": env!("CARGO_PKG_VERSION"),
            "ts": Utc::now().timestamp()
        })),
    )
}

/// 按 RBAC 角色过滤并脱敏 SSE 实时事件：
/// - `support`（仅客服）屏蔽系统审计/任务日志流、非自动回复任务及其明细，并脱敏账号代理账密；
/// - 非 `admin` 角色（含 `operator`）屏蔽管理员专属「批量安全加固」任务事件，与 REST 权限严格一致。
pub(crate) fn filter_sse_event_for_role(
    ev: SseEvent,
    role: &str,
    allowed_task_ids: &mut HashSet<String>,
) -> Option<SseEvent> {
    if role == "admin" {
        return Some(ev);
    }
    if role != "support" {
        return match ev {
            SseEvent::TaskUpdated(ref task) if task.kind == TaskKind::SecurityHarden => None,
            SseEvent::AccountUpdated(acc) => Some(SseEvent::AccountUpdated(Box::new(
                accounts::redact_account_for_role(*acc, role),
            ))),
            other => Some(other),
        };
    }
    match ev {
        SseEvent::AccountUpdated(acc) => Some(SseEvent::AccountUpdated(Box::new(
            accounts::redact_account_for_role(*acc, role),
        ))),
        SseEvent::LogAdded(_) => None,
        SseEvent::TaskUpdated(task) => {
            if task.kind == TaskKind::AutoReply {
                allowed_task_ids.insert(task.id.clone());
                Some(SseEvent::TaskUpdated(task))
            } else {
                None
            }
        }
        SseEvent::TaskCountdown { id, countdown } => {
            if allowed_task_ids.contains(&id) {
                Some(SseEvent::TaskCountdown { id, countdown })
            } else {
                None
            }
        }
        SseEvent::TaskItemUpdated(item) => {
            if allowed_task_ids.contains(&item.task_id) {
                Some(SseEvent::TaskItemUpdated(item))
            } else {
                None
            }
        }
        SseEvent::TaskDeleted { id } => {
            if allowed_task_ids.remove(&id) {
                Some(SseEvent::TaskDeleted { id })
            } else {
                None
            }
        }
        other => Some(other),
    }
}

/// 核验 SSE 长连接对应主体的令牌版本、角色、标签范围或开放 API Key 是否仍有效（改密/禁用/收窄标签、轮换或吊销 API Key 时即时断开推送流）。
pub(crate) fn is_sse_principal_active(state: &AppState, principal: &AuthPrincipal) -> bool {
    if let Some(ref kid) = principal.api_key_id {
        return match state.storage.get_api_key(kid) {
            Ok(Some(k)) => {
                k.enabled
                    && k.role == principal.role
                    && (k.role == "admin" || k.allowed_tags == principal.allowed_tags)
                    && crate::auth::api_key_hash_version(&k.key_hash) == principal.token_version
            }
            _ => false,
        };
    }
    if principal.is_primary_admin {
        return state.token_version.load(Ordering::Acquire) == principal.token_version;
    }
    match state.storage.get_panel_user_by_username(&principal.username) {
        Ok(Some(u)) => {
            u.enabled
                && u.token_version == principal.token_version
                && u.role == principal.role
                && (u.role == "admin" || u.allowed_tags == principal.allowed_tags)
        }
        _ => false,
    }
}

/// 账号标签隔离模式下的单条 SSE 事件同步过滤与权限回收（无存储上下文版本，供纯内存单测兼容调用）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn apply_scoped_sse_filter(
    ev: SseEvent,
    principal: &AuthPrincipal,
    principal_user_lower: &str,
    allowed_accounts: &mut HashMap<String, String>,
    allowed_task_ids: &mut HashSet<String>,
) -> Option<SseEvent> {
    apply_scoped_sse_filter_with_storage(
        None,
        ev,
        principal,
        principal_user_lower,
        allowed_accounts,
        allowed_task_ids,
    )
}

/// 带可选存储上下文的账号标签隔离 SSE 事件过滤与权限回收：
/// - 使用 `allowed_accounts: HashMap<account_id, lowercase_phone>` 保持账号 ID 与手机号严格一致；
/// - 当账号被移出当前子账号授权标签时，立刻从 `allowed_accounts` 移除（同步阻断后续同手机号日志泄露）
///   并将事件转为 `AccountDeleted`，通知前端实时下线该账号卡片；
/// - 对 `ChannelRelay` 实时任务事件同步复核 `publish_bot_id` 所属 Bot 的分组标签权限，杜绝实时 SSE 跨租户泄露外组 Bot 搬运任务。
pub(crate) fn apply_scoped_sse_filter_with_storage(
    storage: Option<&Storage>,
    ev: SseEvent,
    principal: &AuthPrincipal,
    principal_user_lower: &str,
    allowed_accounts: &mut HashMap<String, String>,
    allowed_task_ids: &mut HashSet<String>,
) -> Option<SseEvent> {
    match ev {
        SseEvent::AccountUpdated(acc) => {
            if principal.allows_account(&acc) {
                allowed_accounts
                    .insert(acc.id.clone(), acc.phone.trim().to_ascii_lowercase());
                Some(SseEvent::AccountUpdated(acc))
            } else if allowed_accounts.remove(&acc.id).is_some() {
                Some(SseEvent::AccountDeleted { id: acc.id })
            } else {
                None
            }
        }
        SseEvent::AccountDeleted { id } => {
            if allowed_accounts.remove(&id).is_some() {
                Some(SseEvent::AccountDeleted { id })
            } else {
                None
            }
        }
        SseEvent::TaskUpdated(task) => {
            let acc_id_set: HashSet<String> = allowed_accounts.keys().cloned().collect();
            let allowed = match storage {
                Some(st) => system::task_allowed_for_principal_with_storage(
                    st,
                    &task,
                    principal,
                    &acc_id_set,
                ),
                None => system::task_allowed_for_principal(&task, principal, &acc_id_set),
            };
            if allowed {
                allowed_task_ids.insert(task.id.clone());
                Some(SseEvent::TaskUpdated(task))
            } else {
                allowed_task_ids.remove(&task.id);
                None
            }
        }
        SseEvent::TaskCountdown { id, countdown } => {
            if allowed_task_ids.contains(&id) {
                Some(SseEvent::TaskCountdown { id, countdown })
            } else {
                None
            }
        }
        SseEvent::TaskItemUpdated(item) => {
            if allowed_task_ids.contains(&item.task_id) {
                Some(SseEvent::TaskItemUpdated(item))
            } else {
                None
            }
        }
        SseEvent::TaskDeleted { id } => {
            if !allowed_task_ids.contains(&id) {
                return None;
            }
            if principal.role != "support" {
                allowed_task_ids.remove(&id);
            }
            Some(SseEvent::TaskDeleted { id })
        }
        SseEvent::LogAdded(entry) => {
            let p = entry.phone.trim().to_ascii_lowercase();
            let op_match = !principal_user_lower.is_empty()
                && entry.operator.trim().to_ascii_lowercase() == principal_user_lower;
            let visible = if p.is_empty() || p == "-" {
                op_match
            } else {
                allowed_accounts.values().any(|ap| !ap.is_empty() && ap == &p)
            };
            if visible {
                Some(SseEvent::LogAdded(entry))
            } else {
                None
            }
        }
        SseEvent::OmniUpdated {
            inbox_id,
            conversation_id,
            inbox_tags,
        } => {
            let visible = !inbox_tags.is_empty()
                && inbox_tags.iter().any(|t| {
                    let norm = t.trim().trim_start_matches('#').trim();
                    !norm.is_empty()
                        && principal.allowed_tags.iter().any(|at| {
                            let na = at.trim().trim_start_matches('#').trim();
                            !na.is_empty() && na.eq_ignore_ascii_case(norm)
                        })
                });
            if visible {
                Some(SseEvent::OmniUpdated {
                    inbox_id,
                    conversation_id,
                    inbox_tags,
                })
            } else {
                None
            }
        }
        SseEvent::Heartbeat { ts } => Some(SseEvent::Heartbeat { ts }),
    }
}

async fn sse_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> AppResult<impl IntoResponse> {
    let mut rx = state.sse_tx.subscribe();
    let shutdown_cancel = state.shutdown_cancel.clone();
    let is_scoped = principal.is_account_scoped();
    // 建连时 fail-closed 预先缓存有权限的 (account_id -> phone) 映射、受权任务 ID 及非 admin 屏蔽任务集合；
    // 任一初始查库失败直接返回 500 拒绝建连，严禁以空黑名单降级放行敏感任务事件。
    let (mut allowed_accounts, mut allowed_task_ids): (
        HashMap<String, String>,
        HashSet<String>,
    ) = if principal.role == "support" || is_scoped {
        let storage = state.storage.clone();
        let p_clone = principal.clone();
        tokio::task::spawn_blocking(move || -> AppResult<(HashMap<String, String>, HashSet<String>)> {
            let accs: Vec<crate::models::AccountRecord> = storage
                .list_accounts()?
                .into_iter()
                .filter(|a| p_clone.allows_account(a))
                .collect();
            let acc_map: HashMap<String, String> = accs
                .iter()
                .map(|a| (a.id.clone(), a.phone.trim().to_ascii_lowercase()))
                .collect();
            let acc_ids: HashSet<String> = acc_map.keys().cloned().collect();
            let kind_filter = if p_clone.role == "support" {
                Some(&[TaskKind::AutoReply][..])
            } else {
                None
            };
            let task_ids: HashSet<String> = storage
                .list_tasks(kind_filter)?
                .into_iter()
                .filter(|t| {
                    system::task_allowed_for_principal_with_storage(&storage, t, &p_clone, &acc_ids)
                })
                .map(|t| t.id)
                .collect();
            Ok((acc_map, task_ids))
        })
        .await
        .map_err(|e| AppError::internal(format!("初始化 SSE 权限视图失败: {e}")))??
    } else {
        (HashMap::new(), HashSet::new())
    };
    let mut blocked_admin_task_ids: HashSet<String> = if principal.role != "admin" {
        let storage = state.storage.clone();
        tokio::task::spawn_blocking(move || -> AppResult<HashSet<String>> {
            Ok(storage
                .list_tasks(Some(&[TaskKind::SecurityHarden]))?
                .into_iter()
                .map(|t| t.id)
                .collect())
        })
        .await
        .map_err(|e| AppError::internal(format!("初始化 SSE 安全任务屏蔽表失败: {e}")))??
    } else {
        HashSet::new()
    };
    let principal_user_lower = principal.username.trim().to_ascii_lowercase();
    let s = stream! {
        let init = SseEvent::Heartbeat { ts: Utc::now().timestamp() };
        if let Ok(payload) = serde_json::to_string(&init) {
            yield Ok::<Event, Infallible>(Event::default().data(payload));
        }
        let mut interval = tokio::time::interval(Duration::from_secs(20));
        // 消费 t=0 的首个即时 tick，避免建连瞬间重复查库与下发双份初始 Heartbeat
        interval.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = shutdown_cancel.cancelled() => {
                    break;
                }
                _ = interval.tick() => {
                    // 每次心跳复核登录会话是否已被吊销，避免改密或禁用子账号后 SSE 仍长期持续推送
                    let active = if principal.is_primary_admin && principal.api_key_id.is_none() {
                        is_sse_principal_active(&state, &principal)
                    } else {
                        let st = state.clone();
                        let p = principal.clone();
                        tokio::task::spawn_blocking(move || is_sse_principal_active(&st, &p))
                            .await
                            .unwrap_or(false)
                    };
                    if !active {
                        break;
                    }
                    let hb = SseEvent::Heartbeat { ts: Utc::now().timestamp() };
                    if let Ok(payload) = serde_json::to_string(&hb) {
                        yield Ok::<Event, Infallible>(Event::default().data(payload));
                    }
                }
                msg = rx.recv() => {
                    match msg {
                        Ok(ev) => {
                            // 管理员专属「批量安全加固」任务及其明细/倒计时/删除事件一律不对非 admin 推送
                            if principal.role != "admin" {
                                match &ev {
                                    SseEvent::TaskUpdated(t) if t.kind == TaskKind::SecurityHarden => {
                                        blocked_admin_task_ids.insert(t.id.clone());
                                        continue;
                                    }
                                    SseEvent::TaskCountdown { id, .. }
                                        if blocked_admin_task_ids.contains(id) =>
                                    {
                                        continue;
                                    }
                                    SseEvent::TaskItemUpdated(item)
                                        if blocked_admin_task_ids.contains(&item.task_id) =>
                                    {
                                        continue;
                                    }
                                    SseEvent::TaskDeleted { id }
                                        if blocked_admin_task_ids.remove(id) =>
                                    {
                                        continue;
                                    }
                                    _ => {}
                                }
                            }
                            // 账号标签分组隔离：过滤不属于当前子账号授权标签范围的事件并实时回收改标账号及其关联任务权限
                            let ev = if is_scoped {
                                // 对需要持久化存储上下文校验的实时任务事件（ChannelRelay 协同 Bot 归属、Warmup 毕业删标跨租户防篡改），
                                // 在阻塞线程池复用统一权威校验 `task_storage_constraints_allowed`，防止实时 SSE 跨租户泄露
                                let task_storage_ok = match &ev {
                                    SseEvent::TaskUpdated(t)
                                        if t.kind == TaskKind::ChannelRelay
                                            || (t.kind == TaskKind::Warmup
                                                && t.config
                                                    .get("graduate_after_runs")
                                                    .and_then(|v| v.as_u64())
                                                    .unwrap_or(0)
                                                    > 0) =>
                                    {
                                        let st_chk = state.storage.clone();
                                        let p_chk = principal.clone();
                                        let t_chk = t.clone();
                                        tokio::task::spawn_blocking(move || {
                                            system::task_storage_constraints_allowed(
                                                &st_chk, &t_chk, &p_chk,
                                            )
                                        })
                                        .await
                                        .unwrap_or(false)
                                    }
                                    _ => true,
                                };
                                if !task_storage_ok {
                                    if let SseEvent::TaskUpdated(ref t) = ev {
                                        allowed_task_ids.remove(&t.id);
                                    }
                                    continue;
                                }
                                let prev_acc_len = allowed_accounts.len();
                                match apply_scoped_sse_filter(
                                    ev,
                                    &principal,
                                    &principal_user_lower,
                                    &mut allowed_accounts,
                                    &mut allowed_task_ids,
                                ) {
                                    Some(passed) => {
                                        if allowed_accounts.len() < prev_acc_len {
                                            // 账号被改标回收或删除后，立即从库重建受权任务集合，防止残留任务继续推送明细/倒计时
                                            let st_sync = state.storage.clone();
                                            let p_sync = principal.clone();
                                            let acc_ids_sync: HashSet<String> =
                                                allowed_accounts.keys().cloned().collect();
                                            match tokio::task::spawn_blocking(move || -> AppResult<HashSet<String>> {
                                                let kf = if p_sync.role == "support" {
                                                    Some(&[TaskKind::AutoReply][..])
                                                } else {
                                                    None
                                                };
                                                Ok(st_sync
                                                    .list_tasks(kf)?
                                                    .into_iter()
                                                    .filter(|t| {
                                                        system::task_allowed_for_principal_with_storage(
                                                            &st_sync,
                                                            t,
                                                            &p_sync,
                                                            &acc_ids_sync,
                                                        )
                                                    })
                                                    .map(|t| t.id)
                                                    .collect())
                                            })
                                            .await
                                            {
                                                Ok(Ok(next_ids)) => {
                                                    allowed_task_ids = next_ids;
                                                }
                                                _ => {
                                                    break;
                                                }
                                            }
                                        }
                                        passed
                                    }
                                    None => continue,
                                }
                            } else {
                                ev
                            };
                            if let Some(filtered) = filter_sse_event_for_role(ev, &principal.role, &mut allowed_task_ids) {
                                if let Ok(payload) = serde_json::to_string(&filtered) {
                                    yield Ok::<Event, Infallible>(Event::default().data(payload));
                                }
                            }
                        }
                        // 广播环形缓冲溢出滞后时：对非 admin / 隔离会话主动断开 SSE 触发前端重连并全量重建权限与屏蔽集，杜绝漏收改标或 SecurityHarden 事件导致越权推送
                        Err(tokio_broadcast::error::RecvError::Lagged(_)) => {
                            if principal.role != "admin" || is_scoped {
                                break;
                            }
                            continue;
                        }
                        Err(tokio_broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    };

    // 显式下发 X-Accel-Buffering: no 与 Cache-Control: no-cache, no-transform，确保 1Panel OpenResty/Nginx 反代下 SSE 零缓冲即时推送
    Ok((
        [
            (header::CACHE_CONTROL, "no-cache, no-transform"),
            (
                header::HeaderName::from_static("x-accel-buffering"),
                "no",
            ),
        ],
        Sse::new(s).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))),
    ))
}

async fn serve_frontend(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path == "api" || path.starts_with("api/") {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "API 接口不存在" }))).into_response();
    }

    let candidate = if path.is_empty() { "index.html" } else { path };
    if let Some(asset) = FrontendAssets::get(candidate) {
        let mime = mime_guess::from_path(candidate).first_or_octet_stream();
        // Vite 带内容哈希的构建产物启用一年强缓存，入口页禁止强缓存确保升级即时生效
        let cache_ctrl = if candidate.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        return (
            [
                (header::CONTENT_TYPE, mime.as_ref()),
                (header::CACHE_CONTROL, cache_ctrl),
            ],
            asset.data.into_owned(),
        )
            .into_response();
    }

    // SPA 回退到 index.html（同样禁止强缓存）
    if let Some(index) = FrontendAssets::get("index.html") {
        return (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            index.data.into_owned(),
        )
            .into_response();
    }

    (StatusCode::NOT_FOUND, "Frontend assets not built").into_response()
}
