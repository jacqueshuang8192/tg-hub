//! 自托管 OpenAPI 3.0.3 规范生成接口（`GET /api/openapi.json`）。
//!
//! 便于 Swagger UI、Postman、Apifox、n8n、FastAPI/SDK 生成器一键导入 Asp 开放 REST API 定义。

use std::sync::OnceLock;

use axum::Json;
use serde_json::{Value, json};

const OPENAPI_TEMPLATE: &str = r##"{
  "openapi": "3.0.3",
  "info": {
    "title": "Asp REST API",
    "version": "0.5.0",
    "description": "Self-hosted Telegram multi-account operations, Multi-Bot matrix (polling/webhooks/antispam/force-sub/Stars), broadcast, 7x24 channel relay, CRM lead funnel, auto-reply AI KB, and unified customer support inbox API. Supports RBAC roles (admin/operator/support) and account-tag multi-tenant isolation."
  },
  "servers": [
    {
      "url": "/api",
      "description": "Current Asp Panel API Base Path"
    }
  ],
  "security": [
    { "ApiKeyAuth": [] },
    { "BearerAuth": [] }
  ],
  "tags": [
    { "name": "Auth", "description": "登录态、当前身份与多角色权限自检" },
    { "name": "Dashboard & Metrics", "description": "驾驶舱总览、SSE 实时事件流与 Prometheus/OpenMetrics 指标" },
    { "name": "Accounts", "description": "协议号/StringSession/tdata 管理、体检、安全加固与批量静音归档" },
    { "name": "Account Roles", "description": "账号角色矩阵（拉群专员、气氛活跃员、每日信息收集员）的编排、试抓预览与自动排班" },
    { "name": "Profile", "description": "批量资料修改、头像裁剪上传、AI 拟真人设池与用户名生成查重" },
    { "name": "Proxies", "description": "持久化代理资产池、并发测速、真实出口 IP / 撞 IP 排查与故障迁移" },
    { "name": "Groups & Topics", "description": "跨账号群组资产库、加退群、论坛超级群子话题发现" },
    { "name": "Broadcast & Relay", "description": "批量群发（含相册组/剧透遮罩/自毁）与 7x24 频道搬运洗稿" },
    { "name": "Bots", "description": "Telegram 多 Bot 矩阵管理、长轮询/自托管 Webhook、防广告/真人验证/强关/Stars 变现与协同广播" },
    { "name": "Omnichannel", "description": "Chatwoot 风格全渠道社媒接入（WhatsApp/Messenger/Instagram/LINE/TikTok/X/企微/QQ/官网小组件/Custom API）、三栏统一收件箱、内部私密备注、联系人合并与客服宏" },
    { "name": "Direct & CRM Leads", "description": "私信触达、线索采集、CRM 漏斗、多步递进追单与永久防重账本" },
    { "name": "Auto-Reply & AI KB", "description": "私聊/群聊自动回复规则（支持场景/账号标签/知识库分类隔离）与 AI 知识库" },
    { "name": "Unified Inbox", "description": "全号聚合收件箱、原生定时发送、多客服派单/交接/批量处理与 AI 辅助" },
    { "name": "Tasks & Schedules", "description": "异步任务断点续跑/批量控制与定时调度计划" },
    { "name": "System & Backup", "description": "审计日志、出站 Webhook、API Key 管理、存储清理与整库备份" }
  ],
  "components": {
    "securitySchemes": {
      "ApiKeyAuth": {
        "type": "apiKey",
        "in": "header",
        "name": "X-API-Key",
        "description": "Long-lived Personal Access Token (tghub_...) issued by admin with role & account-tag scoping."
      },
      "BearerAuth": {
        "type": "http",
        "scheme": "bearer",
        "bearerFormat": "JWT or tghub_ API Key",
        "description": "Panel JWT token or tghub_ API Key passed via Authorization: Bearer <token>."
      }
    },
    "responses": {
      "OkJson": {
        "description": "Operation succeeded",
        "content": { "application/json": { "schema": { "type": "object" } } }
      },
      "BadRequest": {
        "description": "Invalid input parameter",
        "content": {
          "application/json": {
            "schema": {
              "type": "object",
              "properties": { "error": { "type": "string" } }
            }
          }
        }
      },
      "Unauthorized": { "description": "Missing or invalid authentication credential" },
      "Forbidden": { "description": "Insufficient RBAC role or outside allowed account_tags scope" }
    }
  },
  "paths": {
    "/auth/me": {
      "get": {
        "tags": ["Auth"],
        "summary": "Inspect current authenticated principal, role, and allowed account tags",
        "responses": {
          "200": { "$ref": "#/components/responses/OkJson" },
          "401": { "$ref": "#/components/responses/Unauthorized" }
        }
      }
    },
    "/dashboard": {
      "get": {
        "tags": ["Dashboard & Metrics"],
        "summary": "Get overview stats, account health summary, daily quotas, and trend charts",
        "parameters": [
          { "name": "days", "in": "query", "schema": { "type": "integer", "default": 7 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/events": {
      "get": {
        "tags": ["Dashboard & Metrics"],
        "summary": "Subscribe to real-time Server-Sent Events stream (tasks, accounts, alerts)",
        "responses": { "200": { "description": "text/event-stream" } }
      }
    },
    "/system/metrics": {
      "get": {
        "tags": ["Dashboard & Metrics"],
        "summary": "Fetch system telemetry in JSON or Prometheus/OpenMetrics text format (admin only)",
        "parameters": [
          { "name": "format", "in": "query", "schema": { "type": "string", "enum": ["json", "prometheus"] } }
        ],
        "responses": {
          "200": { "$ref": "#/components/responses/OkJson" },
          "403": { "$ref": "#/components/responses/Forbidden" }
        }
      }
    },
    "/system/diagnostics": {
      "get": {
        "tags": ["Dashboard & Metrics"],
        "summary": "Run 8-dimension operational health self-check (0-100 score, accounts, proxies, bots, tasks/schedules, AI, webhooks, backups; tenant-scoped)",
        "responses": {
          "200": { "$ref": "#/components/responses/OkJson" },
          "403": { "$ref": "#/components/responses/Forbidden" }
        }
      }
    },
    "/openapi.json": {
      "get": {
        "tags": ["System & Backup"],
        "summary": "Download this self-hosted OpenAPI 3.0.3 JSON specification",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts": {
      "get": {
        "tags": ["Accounts"],
        "summary": "List accessible Telegram accounts (scoped by allowed_tags)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/check-login": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Start concurrent login health check task for selected accounts",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/check-restrictions": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Start @SpamBot mutual-contact restriction check task",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/batch-mute-archive": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Batch mute and archive non-whitelisted dialogs across multiple accounts",
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["account_ids"],
                "properties": {
                  "account_ids": { "type": "array", "items": { "type": "string" } },
                  "exclusions": { "type": "array", "items": { "type": "string" } },
                  "save_exclusions": { "type": "boolean", "default": false },
                  "concurrency": { "type": "integer", "minimum": 1, "maximum": 3, "default": 2 }
                }
              }
            }
          }
        },
        "responses": {
          "200": { "$ref": "#/components/responses/OkJson" },
          "400": { "$ref": "#/components/responses/BadRequest" },
          "403": { "$ref": "#/components/responses/Forbidden" }
        }
      }
    },
    "/accounts/{id}/profile/live": {
      "get": {
        "tags": ["Accounts"],
        "summary": "Fetch live Telegram full self-profile (name, username, bio, birthday, personal channel, premium, scam/fake flags, default auto-delete TTL) via users.getFullUser",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "patch": {
        "tags": ["Accounts"],
        "summary": "Instantly update a single account's live Telegram first_name, last_name, bio (about), @username, and birthday (account.updateBirthday)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "first_name": { "type": "string", "maxLength": 64 },
                  "last_name": { "type": "string", "maxLength": 64 },
                  "about": { "type": "string", "maxLength": 140 },
                  "username": { "type": "string" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/profile/avatar": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Upload a square-cropped profile avatar (with optional clear_old=true) or remove all avatars (remove=true)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "remove", "in": "query", "schema": { "type": "boolean" } },
          { "name": "clear_old", "in": "query", "schema": { "type": "boolean" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/profile/personal-channel": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Bind or unbind a public broadcast channel to the account's Telegram profile card (account.updatePersonalChannel)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "channel_id": { "type": "integer", "nullable": true },
                  "access_hash": { "type": "string", "nullable": true }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/devices/ttl": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Set inactive session auto-termination TTL in days (7–365) via account.setAuthorizationTTL (admin only)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/web-sessions": {
      "get": {
        "tags": ["Accounts"],
        "summary": "List third-party website Telegram Login Widget OAuth sessions via account.getWebAuthorizations (admin only)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/web-sessions/kick": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Disconnect one or all third-party website Telegram Login OAuth sessions via account.resetWebAuthorization(s) (admin only)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/2fa/decline-reset": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Decline an active 7-day Telegram 2FA password reset countdown via account.declinePasswordReset (admin only)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/drafts/clear": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Clear all unsent cloud chat drafts across every dialog on this Telegram account (messages.clearAllDrafts)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/privacy": {
      "get": {
        "tags": ["Accounts"],
        "summary": "Inspect live Telegram privacy rules, global non-contact/read-mark toggles, and default auto-delete TTL (admin only)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "patch": {
        "tags": ["Accounts"],
        "summary": "Update Telegram privacy rules, global privacy toggles, and default auto-delete TTL (admin only)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "phone_number": { "type": "string", "enum": ["all", "contacts", "nobody"] },
                  "chat_invite": { "type": "string", "enum": ["all", "contacts", "nobody"] },
                  "last_seen": { "type": "string", "enum": ["all", "contacts", "nobody"] },
                  "forwards": { "type": "string", "enum": ["all", "contacts", "nobody"] },
                  "profile_photo": { "type": "string", "enum": ["all", "contacts", "nobody"] },
                  "archive_and_mute_new_noncontact_peers": { "type": "boolean" },
                  "hide_read_marks": { "type": "boolean" },
                  "new_noncontact_peers_require_premium": { "type": "boolean" },
                  "default_history_ttl_days": { "type": "integer", "minimum": 0, "maximum": 365 },
                  "account_ttl_days": { "type": "integer", "minimum": 30, "maximum": 730 },
                  "sensitive_enabled": { "type": "boolean" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/contacts": {
      "get": {
        "tags": ["Accounts"],
        "summary": "List an account's native Telegram contacts (contacts.getContacts) for export or CRM lead pool sync",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/contacts/add": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Import a contact by international phone number into an account's Telegram contacts (contacts.importContacts)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["phone", "first_name"],
                "properties": {
                  "phone": { "type": "string" },
                  "first_name": { "type": "string", "maxLength": 64 },
                  "last_name": { "type": "string", "maxLength": 64 }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/contacts/delete": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Delete a contact from an account's Telegram contacts (contacts.deleteContacts)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["user_id"],
                "properties": {
                  "user_id": { "type": "integer", "format": "int64" },
                  "access_hash": { "type": "string" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/blocked": {
      "get": {
        "tags": ["Accounts"],
        "summary": "List Telegram users/channels natively blocked by an account (contacts.getBlocked)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 100, "default": 50 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/blocked/unblock": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Unblock a Telegram user or channel from an account's native blocklist (contacts.unblock)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["peer_id"],
                "properties": {
                  "peer_id": { "type": "integer", "format": "int64" },
                  "peer_kind": { "type": "string", "enum": ["user", "channel", "chat"] },
                  "access_hash": { "type": "string" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/search": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "Discover public Telegram groups and channels globally by keyword (contacts.search)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "q", "in": "query", "required": true, "schema": { "type": "string", "minLength": 2, "maxLength": 64 } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 50, "default": 30 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/recommendations": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "Discover official Telegram similar/lookalike channels via channels.getChannelRecommendations (by seed channel or personalized account graph)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "query", "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } },
          { "name": "username", "in": "query", "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/full-info": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "Fetch live Telegram full telemetry for a group or channel (online count, about, slowmode, pending join requests, hidden participants, join_to_send, join_request, paid stars)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/stats": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "Fetch official Telegram Channel (stats.getBroadcastStats) or Supergroup (stats.getMegagroupStats) growth & engagement analytics",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } },
          { "name": "is_broadcast", "in": "query", "schema": { "type": "boolean" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/admin-log": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "Read Telegram's native 48h supergroup/channel admin audit log (channels.getAdminLog, including deleted message text)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } },
          { "name": "q", "in": "query", "schema": { "type": "string", "maxLength": 64 } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 50, "default": 40 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/members": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "List supergroup/channel admins, kicked (permanently banned), or banned (muted) members (channels.getParticipants)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "kind", "in": "query", "schema": { "type": "string", "enum": ["admins", "kicked", "banned"], "default": "kicked" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 100, "default": 50 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/toggles": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Toggle native Telegram group/channel switches: noforwards, participants_hidden, antispam, hidden_prehistory, forum, signatures, signature_profiles, join_to_send, or join_request",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["setting", "enabled"],
                "properties": {
                  "access_hash": { "type": "string" },
                  "setting": { "type": "string", "enum": ["noforwards", "participants_hidden", "antispam", "hidden_prehistory", "forum", "signatures", "signature_profiles"] },
                  "enabled": { "type": "boolean" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/permissions": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Switch group-wide default member permissions (lockdown / text_only / open) via messages.editChatDefaultBannedRights",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["preset"],
                "properties": {
                  "access_hash": { "type": "string" },
                  "preset": { "type": "string", "enum": ["lockdown", "text_only", "open"] }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/admins": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Promote a user or matrix account to supergroup/channel admin (poster/moderator/full) or demote via channels.editAdmin",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["role"],
                "properties": {
                  "access_hash": { "type": "string" },
                  "user_id": { "type": "integer", "format": "int64" },
                  "user_access_hash": { "type": "string" },
                  "username": { "type": "string" },
                  "role": { "type": "string", "enum": ["poster", "moderator", "full", "demote"] },
                  "rank": { "type": "string", "maxLength": 16 }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/moderate": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Moderate a supergroup member (ban, mute_24h, mute_forever, unban) via channels.editBanned",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["user_id", "action"],
                "properties": {
                  "access_hash": { "type": "string" },
                  "user_id": { "type": "integer", "format": "int64" },
                  "username": { "type": "string" },
                  "msg_id": { "type": "integer" },
                  "action": { "type": "string", "enum": ["ban", "mute_24h", "mute_forever", "unban"] }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/share-folder": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Bundle 1–100 groups/channels into an official shareable Telegram folder link (t.me/addlist/...)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["title", "groups"],
                "properties": {
                  "title": { "type": "string", "minLength": 1, "maxLength": 12 },
                  "groups": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 100,
                    "items": {
                      "type": "object",
                      "required": ["group_id"],
                      "properties": {
                        "group_id": { "type": "integer", "format": "int64" },
                        "access_hash": { "type": "string" }
                      }
                    }
                  }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/create": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Create a new Telegram supergroup, forum supergroup, or broadcast channel (channels.createChannel + optional public @username)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["title"],
                "properties": {
                  "kind": { "type": "string", "enum": ["supergroup", "forum", "channel"], "default": "supergroup" },
                  "title": { "type": "string", "maxLength": 128 },
                  "about": { "type": "string", "maxLength": 255 },
                  "username": { "type": "string" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/topics": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "Discover forum supergroup topics (top_msg_id) via messages.getForumTopics",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } },
          { "name": "q", "in": "query", "schema": { "type": "string" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "default": 100 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Create a new topic inside a forum supergroup (messages.createForumTopic)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["title"],
                "properties": {
                  "access_hash": { "type": "string" },
                  "title": { "type": "string", "maxLength": 128 },
                  "icon_color": { "type": "integer" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/topics/{topic_id}": {
      "patch": {
        "tags": ["Groups & Topics"],
        "summary": "Rename or close/reopen a forum supergroup topic (messages.editForumTopic)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "topic_id", "in": "path", "required": true, "schema": { "type": "integer" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "access_hash": { "type": "string" },
                  "title": { "type": "string", "maxLength": 128 },
                  "closed": { "type": "boolean" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/info": {
      "patch": {
        "tags": ["Groups & Topics"],
        "summary": "Edit live Telegram group/channel title, description (about), and supergroup slowmode seconds",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "access_hash": { "type": "string" },
                  "title": { "type": "string", "maxLength": 128 },
                  "about": { "type": "string", "maxLength": 255 },
                  "slowmode_seconds": { "type": "integer", "enum": [0, 10, 30, 60, 300, 900, 3600] }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/photo": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Upload and crop a new avatar photo for a group/channel (or clear with ?remove=true) via channels.editPhoto / messages.editChatPhoto",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } },
          { "name": "remove", "in": "query", "schema": { "type": "boolean", "default": false } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/discussion": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Bind or unlink a comment discussion supergroup to an owned broadcast channel (channels.setDiscussionGroup)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "access_hash": { "type": "string" },
                  "discussion_group_id": { "type": "integer", "format": "int64", "nullable": true },
                  "discussion_access_hash": { "type": "string", "nullable": true }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/invite-link": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Generate a Telegram private group/channel invite link (messages.exportChatInvite) with optional expiry, usage cap, join approval, or Telegram Stars monthly subscription pricing (1-10000 Stars)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "access_hash": { "type": "string" },
                  "title": { "type": "string", "maxLength": 32 },
                  "expire_hours": { "type": "integer", "minimum": 0, "maximum": 8760 },
                  "usage_limit": { "type": "integer", "minimum": 0, "maximum": 99999 },
                  "request_needed": { "type": "boolean" },
                  "subscription_stars": { "type": "integer", "minimum": 0, "maximum": 10000 }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/invite-links": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "List exported group/channel invite links with attribution metrics (usage join count & pending requested count)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } },
          { "name": "revoked", "in": "query", "schema": { "type": "boolean" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "default": 30 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/invite-link/revoke": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Revoke an exported Telegram group/channel invite link (messages.editExportedChatInvite)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/join-requests": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "List individual pending join requests for a group/channel with applicant bio and premium/scam flags (messages.getChatInviteImporters)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } },
          { "name": "link", "in": "query", "schema": { "type": "string" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 50, "default": 50 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/join-requests/one": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Approve or decline a single pending join request (messages.hideChatJoinRequest)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["user_id", "approved"],
                "properties": {
                  "access_hash": { "type": "string" },
                  "user_id": { "type": "integer", "format": "int64" },
                  "user_access_hash": { "type": "string" },
                  "approved": { "type": "boolean" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/groups/{group_id}/join-requests/resolve": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Bulk approve or decline all pending join requests in a group/channel (optionally filtered by invite link)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "group_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["approved"],
                "properties": {
                  "access_hash": { "type": "string" },
                  "approved": { "type": "boolean" },
                  "link": { "type": "string" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/otp": {
      "get": {
        "tags": ["Accounts"],
        "summary": "Read latest Telegram 777000 official notification messages and extract 5-6 digit login OTP codes",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 10, "default": 5 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/dialogs/folders": {
      "get": {
        "tags": ["Unified Inbox"],
        "summary": "List an account's native Telegram chat folders / dialog filters (messages.getDialogFilters)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Create or update a native Telegram chat folder (messages.updateDialogFilter)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/dialogs/folders/{filter_id}": {
      "delete": {
        "tags": ["Unified Inbox"],
        "summary": "Delete a native Telegram chat folder (messages.updateDialogFilter with null filter)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "filter_id", "in": "path", "required": true, "schema": { "type": "integer" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/dialogs/read-all": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Batch mark all unread dialogs as read for an account (scoped by all / private / group / channel / bot, up to 100 per call)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "scope": { "type": "string", "enum": ["all", "private", "group", "channel", "bot"], "default": "all" },
                  "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 100 }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/dialogs/action": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Perform native Telegram dialog actions: archive, unarchive, mute, unmute, pin, unpin, mark_unread, mark_read, clear_mentions_reactions (messages.readMentions + readReactions), block, unblock, or auto-delete TTL (ttl_off/ttl_1d/ttl_7d/ttl_30d)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["dialog_id", "action"],
                "properties": {
                  "dialog_id": { "type": "integer", "format": "int64" },
                  "access_hash": { "type": "string" },
                  "action": {
                    "type": "string",
                    "enum": ["archive", "unarchive", "mute", "unmute", "pin", "unpin", "mark_unread", "mark_read", "clear_mentions_reactions", "block", "unblock", "ttl_off", "ttl_1d", "ttl_7d", "ttl_30d"]
                  },
                  "dialog_title": { "type": "string" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/proxies": {
      "get": {
        "tags": ["Proxies"],
        "summary": "List persistent proxy pool entries with bound account counts",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/proxies/test": {
      "post": {
        "tags": ["Proxies"],
        "summary": "Concurrently test proxy pool connectivity and latency",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/proxies/probe-exit-ips": {
      "post": {
        "tags": ["Proxies"],
        "summary": "Probe real public exit IP through up to 50 proxies and detect shared exit-IP collisions",
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "ids": { "type": "array", "items": { "type": "string" }, "maxItems": 50 }
                }
              }
            }
          }
        },
        "responses": {
          "200": { "$ref": "#/components/responses/OkJson" },
          "403": { "$ref": "#/components/responses/Forbidden" }
        }
      }
    },
    "/groups/directory": {
      "get": {
        "tags": ["Groups & Topics"],
        "summary": "List deduplicated cross-account group directory with tags and send success rates",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/groups/directory/batch-security": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Batch apply native Telegram group security toggles (noforwards, participants_hidden, antispam, join_to_send, join_request, slowmode) across up to 30 selected groups",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/broadcast/tasks": {
      "post": {
        "tags": ["Broadcast & Relay"],
        "summary": "Create multi-round broadcast task (supports text, photo albums, media spoilers, native Telegram polls/quizzes, forum topics, auto-delete, standby pool)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/relay/preview": {
      "post": {
        "tags": ["Broadcast & Relay"],
        "summary": "Simulate 7x24 channel relay pipeline (min_text_len, keywords, literal/regex replacements, header/footer, AI rewrite)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/relay/tasks": {
      "post": {
        "tags": ["Broadcast & Relay"],
        "summary": "Start 7x24 channel relay task (supports cross-source dedup, regex replacement, forum topics, and Managed Bot dual-engine publish with inline CTA buttons & protect_content)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/direct/tasks": {
      "post": {
        "tags": ["Direct & CRM Leads"],
        "summary": "Start direct messaging / monitor / keyword / list follow-up task (supports multi-step followup_step_texts, albums, spoilers)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/direct/leads": {
      "get": {
        "tags": ["Direct & CRM Leads"],
        "summary": "Query CRM lead pool with funnel stats, ROI rankings, and filters",
        "parameters": [
          { "name": "tag", "in": "query", "schema": { "type": "string" } },
          { "name": "status", "in": "query", "schema": { "type": "string", "enum": ["new", "contacted", "replied", "converted", "ignored"] } },
          { "name": "premium_only", "in": "query", "schema": { "type": "boolean" } },
          { "name": "require_username", "in": "query", "schema": { "type": "boolean" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/direct/leads/batch": {
      "post": {
        "tags": ["Direct & CRM Leads"],
        "summary": "Batch update CRM lead status, tag, and follow-up note (append or replace mode)",
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["user_ids"],
                "properties": {
                  "user_ids": { "type": "array", "items": { "type": "integer", "format": "int64" } },
                  "status": { "type": "string", "enum": ["new", "contacted", "replied", "converted", "ignored"] },
                  "tag": { "type": "string" },
                  "note": { "type": "string" },
                  "note_mode": { "type": "string", "enum": ["append", "replace"], "default": "append" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/direct/leads/import": {
      "post": {
        "tags": ["Direct & CRM Leads"],
        "summary": "Import external leads (@username / user_id) from forms, n8n, or CRM into the lead pool",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/auto-reply/rules": {
      "get": {
        "tags": ["Auto-Reply & AI KB"],
        "summary": "List auto-reply rules (with scene, account_tags, kb_categories scoping and hit stats)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Auto-Reply & AI KB"],
        "summary": "Create or update an auto-reply rule",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/auto-reply/rules/test": {
      "post": {
        "tags": ["Auto-Reply & AI KB"],
        "summary": "Simulate auto-reply rule matching by scene (dm/group) and account_tags",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/kb": {
      "get": {
        "tags": ["Auto-Reply & AI KB"],
        "summary": "List AI Knowledge Base / FAQ entries",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Auto-Reply & AI KB"],
        "summary": "Create or update an AI Knowledge Base entry",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/kb/test": {
      "post": {
        "tags": ["Auto-Reply & AI KB"],
        "summary": "Test AI KB retrieval (optionally scoped by category whitelist) and optional LLM draft generation",
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                  "query": { "type": "string" },
                  "with_ai": { "type": "boolean" },
                  "rule_prompt": { "type": "string" },
                  "categories": { "type": "array", "items": { "type": "string" } }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/kb/ai-extract": {
      "post": {
        "tags": ["Auto-Reply & AI KB"],
        "summary": "Extract structured FAQ knowledge base entries from raw product docs/SOP using LLM",
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["raw_text"],
                "properties": {
                  "raw_text": { "type": "string" },
                  "default_category": { "type": "string" },
                  "max_count": { "type": "integer", "minimum": 1, "maximum": 20, "default": 8 }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/inbox": {
      "get": {
        "tags": ["Unified Inbox"],
        "summary": "Aggregate unread private messages and 777000 OTP codes across accessible accounts",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/inbox/batch-action": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Batch mark_read, mark_unread, claim, resolve, archive/unarchive, mute/unmute, pin/unpin (up to 50) or personalized Spintax quick-reply (up to 30) across unified inbox dialogs",
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["action", "items"],
                "properties": {
                  "action": { "type": "string", "enum": ["mark_read", "mark_unread", "claim", "resolve", "archive", "unarchive", "mute", "unmute", "pin", "unpin", "reply"] },
                  "text": { "type": "string", "description": "Required when action=reply; supports Spintax and {{name}}/{{username}}/{{date}}/{{time}}" },
                  "parse_mode": { "type": "string", "enum": ["plain", "markdown", "html"] },
                  "silent": { "type": "boolean" },
                  "no_webpage": { "type": "boolean" },
                  "auto_mark_read": { "type": "boolean", "default": true },
                  "items": {
                    "type": "array",
                    "maxItems": 50,
                    "items": {
                      "type": "object",
                      "required": ["account_id", "dialog_id"],
                      "properties": {
                        "account_id": { "type": "string" },
                        "dialog_id": { "type": "integer", "format": "int64" },
                        "access_hash": { "type": "string" },
                        "max_id": { "type": "integer" },
                        "title": { "type": "string" },
                        "username": { "type": "string" }
                      }
                    }
                  }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/inbox/auto-assign": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Round-robin least-loaded auto assignment for unclaimed inbox dialogs",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/inbox/handover": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Shift handover: transfer or resolve an agent's active inbox dialogs",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages": {
      "get": {
        "tags": ["Unified Inbox"],
        "summary": "Fetch paginated dialog messages with optional server-side search query, time bounds, and Telegram shared-media filter (photo_video, photos, video, document, url, voice, poll, pinned)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "dialog_id", "in": "query", "required": true, "schema": { "type": "integer" } },
          { "name": "q", "in": "query", "schema": { "type": "string" } },
          { "name": "media_filter", "in": "query", "schema": { "type": "string", "enum": ["all", "photo_video", "photos", "video", "document", "url", "voice", "poll", "pinned"] } },
          { "name": "date_from", "in": "query", "schema": { "type": "integer" } },
          { "name": "date_to", "in": "query", "schema": { "type": "integer" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "default": 50 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/export": {
      "get": {
        "tags": ["Unified Inbox"],
        "summary": "Export dialog chat history as TXT or JSON (supports search query, date bounds, and media_filter)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "dialog_id", "in": "query", "required": true, "schema": { "type": "integer" } },
          { "name": "format", "in": "query", "schema": { "type": "string", "enum": ["txt", "json"] } },
          { "name": "q", "in": "query", "schema": { "type": "string" } },
          { "name": "media_filter", "in": "query", "schema": { "type": "string", "enum": ["all", "photo_video", "photos", "video", "document", "url", "voice", "poll", "pinned"] } }
        ],
        "responses": { "200": { "description": "Downloaded TXT or JSON file" } }
      }
    },
    "/accounts/{id}/messages/send": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Send live or native Telegram scheduled text reply (supports schedule_date, silent, and no_webpage) inside a dialog",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["dialog_id", "text"],
                "properties": {
                  "dialog_id": { "type": "integer", "format": "int64" },
                  "access_hash": { "type": "string" },
                  "text": { "type": "string" },
                  "reply_to_id": { "type": "integer" },
                  "dialog_title": { "type": "string" },
                  "parse_mode": { "type": "string", "enum": ["plain", "markdown", "html"], "default": "plain" },
                  "silent": { "type": "boolean" },
                  "no_webpage": { "type": "boolean" },
                  "schedule_date": { "type": "integer", "format": "int64", "description": "Optional Unix timestamp (60s..365d in the future) for Telegram native scheduled send" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/search-global": {
      "get": {
        "tags": ["Unified Inbox"],
        "summary": "Search historical messages globally across all dialogs of an account (messages.searchGlobal)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "q", "in": "query", "required": true, "schema": { "type": "string", "maxLength": 128 } },
          { "name": "scope", "in": "query", "schema": { "type": "string", "enum": ["all", "private", "group", "channel"] } },
          { "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 50, "default": 40 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/batch-delete": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Delete 1–100 selected messages in a single Telegram RPC (delete_messages)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["dialog_id", "msg_ids"],
                "properties": {
                  "dialog_id": { "type": "integer", "format": "int64" },
                  "access_hash": { "type": "string" },
                  "msg_ids": { "type": "array", "items": { "type": "integer" }, "minItems": 1, "maxItems": 100 }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/unpin-all": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Unpin all pinned messages in a dialog (messages.unpinAllMessages)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["dialog_id"],
                "properties": {
                  "dialog_id": { "type": "integer", "format": "int64" },
                  "access_hash": { "type": "string" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/send-poll": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Send a native Telegram Poll or Quiz (InputMediaPoll) into a group, supergroup, or channel (with optional schedule_date)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["dialog_id", "poll"],
                "properties": {
                  "dialog_id": { "type": "integer", "format": "int64" },
                  "access_hash": { "type": "string" },
                  "is_broadcast": { "type": "boolean" },
                  "silent": { "type": "boolean" },
                  "schedule_date": { "type": "integer", "format": "int64" },
                  "poll": {
                    "type": "object",
                    "required": ["question", "options"],
                    "properties": {
                      "question": { "type": "string", "maxLength": 255 },
                      "options": { "type": "array", "minItems": 2, "maxItems": 10, "items": { "type": "string" } },
                      "public_voters": { "type": "boolean" },
                      "multiple_choice": { "type": "boolean" },
                      "quiz": { "type": "boolean" },
                      "correct_option": { "type": "integer" },
                      "solution": { "type": "string", "maxLength": 200 }
                    }
                  }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/comments": {
      "get": {
        "tags": ["Unified Inbox"],
        "summary": "Fetch channel post comment thread via messages.getDiscussionMessage & messages.getReplies",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "dialog_id", "in": "query", "required": true, "schema": { "type": "integer" } },
          { "name": "msg_id", "in": "query", "required": true, "schema": { "type": "integer" } },
          { "name": "access_hash", "in": "query", "required": false, "schema": { "type": "string" } },
          { "name": "limit", "in": "query", "required": false, "schema": { "type": "integer", "default": 50 } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Post a new comment or reply to an existing comment in a channel post's linked discussion group",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/vote": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Vote or retract vote on a native Telegram Poll / Quiz message (messages.sendVote)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "required": ["dialog_id", "msg_id"],
                "properties": {
                  "dialog_id": { "type": "integer", "format": "int64" },
                  "access_hash": { "type": "string" },
                  "msg_id": { "type": "integer" },
                  "options": { "type": "array", "maxItems": 10, "items": { "type": "string" } }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/scheduled": {
      "get": {
        "tags": ["Unified Inbox"],
        "summary": "List pending native Telegram scheduled messages in a dialog (messages.getScheduledHistory)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "dialog_id", "in": "query", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/scheduled/{msg_id}": {
      "delete": {
        "tags": ["Unified Inbox"],
        "summary": "Cancel and delete a pending Telegram scheduled message (messages.deleteScheduledMessages)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "msg_id", "in": "path", "required": true, "schema": { "type": "integer" } },
          { "name": "dialog_id", "in": "query", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/{id}/messages/scheduled/{msg_id}/send": {
      "post": {
        "tags": ["Unified Inbox"],
        "summary": "Immediately deliver a pending Telegram scheduled message now (messages.sendScheduledMessages)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "msg_id", "in": "path", "required": true, "schema": { "type": "integer" } },
          { "name": "dialog_id", "in": "query", "required": true, "schema": { "type": "integer", "format": "int64" } },
          { "name": "access_hash", "in": "query", "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/profile/ai-personas": {
      "post": {
        "tags": ["Accounts"],
        "summary": "Generate localized realistic account personas (first_name, last_name, <=70 char bio) with AI",
        "requestBody": {
          "required": true,
          "content": {
            "application/json": {
              "schema": {
                "type": "object",
                "properties": {
                  "style": { "type": "string" },
                  "language": { "type": "string" },
                  "count": { "type": "integer", "minimum": 1, "maximum": 30, "default": 10 },
                  "instruction": { "type": "string" }
                }
              }
            }
          }
        },
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/accounts/engage": {
      "post": {
        "tags": ["Broadcast & Relay"],
        "summary": "Start multi-post channel engagement task (up to 20 post_links: views, reactions, polls, comments)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/groups/invite": {
      "post": {
        "tags": ["Groups & Topics"],
        "summary": "Start multi-account group member invite task (with daily cap guard & optional standby_tag failover)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/tasks": {
      "get": {
        "tags": ["Tasks & Schedules"],
        "summary": "List accessible background tasks with progress and stats",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/tasks/batch": {
      "post": {
        "tags": ["Tasks & Schedules"],
        "summary": "Batch stop, resume, or delete selected background tasks",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/schedules": {
      "get": {
        "tags": ["Tasks & Schedules"],
        "summary": "List scheduled jobs (broadcast, warmup, join_groups, lead_followup, health checks)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Tasks & Schedules"],
        "summary": "Create or update a scheduled job",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/logs": {
      "get": {
        "tags": ["System & Backup"],
        "summary": "Query audit and operation logs (filterable by phone, status, operator, query)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/notifications/event-webhook-logs/replay-failed": {
      "post": {
        "tags": ["System & Backup"],
        "summary": "Replay failed outbound HMAC-SHA256 JSON webhook deliveries (admin only)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/system/backup": {
      "get": {
        "tags": ["System & Backup"],
        "summary": "Download full ZIP backup archive of database, sessions, and assets (admin only)",
        "responses": { "200": { "description": "application/zip" } }
      }
    },
    "/bots": {
      "get": {
        "tags": ["Bots"],
        "summary": "List all authorized managed Telegram Bots (tokens masked, with live polling status and subscriber counts)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Bots"],
        "summary": "Add and live-verify a Telegram Bot via getMe, getWebhookInfo, and getMyCommands",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/import": {
      "post": {
        "tags": ["Bots"],
        "summary": "Batch import multiple Telegram Bots (one per line: token | remark | #tags)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/sync-all": {
      "post": {
        "tags": ["Bots"],
        "summary": "Batch health-check and refresh live metadata for all authorized Bots",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/batch-polling": {
      "post": {
        "tags": ["Bots"],
        "summary": "Batch start or stop 24/7 built-in long-polling across all or selected authorized Bots",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/batch-tags": {
      "post": {
        "tags": ["Bots"],
        "summary": "Batch add, remove, or set group tags across multiple selected Bots (multi-tenant safe)",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/batch-webhook": {
      "post": {
        "tags": ["Bots"],
        "summary": "Batch provision self-hosted HTTPS webhooks (with unique random Secret Token per Bot) or batch delete webhooks across selected Bots",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/batch-delete": {
      "post": {
        "tags": ["Bots"],
        "summary": "Batch stop polling and cascade-delete multiple selected Bots and their subscribers",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/matrix-broadcast": {
      "post": {
        "tags": ["Bots"],
        "summary": "Coordinate a unified rich-text/photo + inline CTA or persistent ReplyKeyboardMarkup (keyboard_mode) broadcast across multiple selected Bots (up to 5,000 targets/Bot) with optional cross-Bot global audience deduplication & 403 reach failover (dedup_across_bots) and per-Bot reporting",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/subscribers/search": {
      "get": {
        "tags": ["Bots"],
        "summary": "Search subscribers, groups, and channels across all tenant-authorized Bots with tag/campaign/type/status filtering and cross-Bot unique chat deduplication count",
        "parameters": [
          { "name": "q", "in": "query", "schema": { "type": "string" } },
          { "name": "chat_type", "in": "query", "schema": { "type": "string" } },
          { "name": "tag", "in": "query", "schema": { "type": "string" } },
          { "name": "campaign", "in": "query", "schema": { "type": "string" } },
          { "name": "status", "in": "query", "schema": { "type": "string" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/events/all": {
      "get": {
        "tags": ["Bots"],
        "summary": "Aggregate live inbound/outbound/antispam/join_request/force_sub events across all authorized Bots in the matrix",
        "parameters": [
          { "name": "kind", "in": "query", "schema": { "type": "string" } },
          { "name": "direction", "in": "query", "schema": { "type": "string" } },
          { "name": "q", "in": "query", "schema": { "type": "string" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}": {
      "patch": {
        "tags": ["Bots"],
        "summary": "Update Bot metadata, token rotation, auto-reply/inline-keyboard/persistent ReplyKeyboardMarkup rules, group antispam (with domain/channel whitelist) & join captcha gate, admin handoff, and AI + KB fallback",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "delete": {
        "tags": ["Bots"],
        "summary": "Stop polling and delete a managed Telegram Bot and its subscriber list",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/sync": {
      "post": {
        "tags": ["Bots"],
        "summary": "Sync live getMe, webhook info, commands, and descriptions for a single Bot",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/profile": {
      "get": {
        "tags": ["Bots"],
        "summary": "Fetch Bot localized name, short description (About), and startup description by optional ISO 639-1 language_code",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "language_code", "in": "query", "required": false, "schema": { "type": "string", "description": "2-letter ISO 639-1 code (e.g. zh, en, ru, es); empty = default" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "patch": {
        "tags": ["Bots"],
        "summary": "Live-update Bot name, short description (About), and startup description via Bot API (supports ISO 639-1 language_code localization)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/commands": {
      "get": {
        "tags": ["Bots"],
        "summary": "Fetch Bot slash commands for a specific BotCommandScope and optional ISO 639-1 language_code",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "scope", "in": "query", "required": false, "schema": { "type": "string", "enum": ["default", "all_private_chats", "all_group_chats", "all_chat_administrators"] } },
          { "name": "language_code", "in": "query", "required": false, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "put": {
        "tags": ["Bots"],
        "summary": "Sync or clear Bot slash command menu (setMyCommands / deleteMyCommands) with optional BotCommandScope and ISO 639-1 language_code",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/menu-button": {
      "get": {
        "tags": ["Bots"],
        "summary": "Inspect Bot chat menu button configuration (getChatMenuButton: default, commands, or web_app Mini App)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Bots"],
        "summary": "Configure Bot chat menu button or bind HTTPS Telegram Mini App (setChatMenuButton)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/clone-config": {
      "post": {
        "tags": ["Bots"],
        "summary": "Clone auto-reply rules, join-request & group welcome funnels, AI/KB fallback settings, and slash commands to multiple other managed Bots",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/test-rule": {
      "post": {
        "tags": ["Bots"],
        "summary": "Dry-run simulate an inbound message, callback_data, Inline Mode (@bot query), or 7x24 Group Anti-Spam Guard check against Bot rules & drafts",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/events": {
      "get": {
        "tags": ["Bots"],
        "summary": "Fetch recent live inbound messages, callback clicks, and outbound reply events (in-memory ring buffer)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "delete": {
        "tags": ["Bots"],
        "summary": "Clear in-memory live activity events for a Bot",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/auto-deletes": {
      "get": {
        "tags": ["Bots"],
        "summary": "List persisted scheduled auto-delete (deleteMessage) jobs queued for a Bot",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "delete": {
        "tags": ["Bots"],
        "summary": "Cancel one or all queued persistent auto-delete jobs for a Bot before expiration",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "chat_target", "in": "query", "schema": { "type": "string" } },
          { "name": "message_id", "in": "query", "schema": { "type": "integer" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/send-photo": {
      "post": {
        "tags": ["Bots"],
        "summary": "Upload a local PNG/JPG/WebP photo via multipart/form-data to send or broadcast (reusing Telegram file_id, supporting protect_content, pin_after_send, has_spoiler blur, and persistent auto_delete_after_mins)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/send-document": {
      "post": {
        "tags": ["Bots"],
        "summary": "Upload a local PDF/MP4/ZIP document attachment (<=25MB) via multipart/form-data to send or broadcast (reusing Telegram file_id, supporting protect_content, pin_after_send, and persistent auto_delete_after_mins)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/send-poll": {
      "post": {
        "tags": ["Bots"],
        "summary": "Send or broadcast a native Telegram Poll or Quiz (sendPoll) to a target chat or active Bot subscribers",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/stars/invoice": {
      "post": {
        "tags": ["Bots"],
        "summary": "Create a shareable Telegram Stars (XTR) payment link (createInvoiceLink) or send a native Stars payment invoice card (sendInvoice)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/stars/transactions": {
      "get": {
        "tags": ["Bots"],
        "summary": "Fetch live Telegram Stars revenue balance and itemized transaction ledger via getStarTransactions",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "offset", "in": "query", "schema": { "type": "integer" } },
          { "name": "limit", "in": "query", "schema": { "type": "integer" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/stars/refund": {
      "post": {
        "tags": ["Bots"],
        "summary": "Refund a Telegram Stars (XTR) payment back to the buyer via refundStarPayment",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/default-admin-rights": {
      "get": {
        "tags": ["Bots"],
        "summary": "Fetch Bot's default recommended administrator rights for groups or channels (getMyDefaultAdministratorRights)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "for_channels", "in": "query", "schema": { "type": "boolean", "default": false } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Bots"],
        "summary": "Set Bot's default recommended administrator rights when added to groups or channels (setMyDefaultAdministratorRights)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/chat-photo": {
      "post": {
        "tags": ["Bots"],
        "summary": "Upload and auto square-crop a new group or channel avatar via Bot API setChatPhoto (multipart chat_id + file)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/chat-action": {
      "post": {
        "tags": ["Bots"],
        "summary": "Execute Bot group/channel governance, admin roster audit (list_admins via getChatAdministrators), emergency group permissions preset (set_permissions: mute_all/text_only/allow_all), Forum supergroup topic lifecycle (create_forum_topic, close_forum_topic, reopen_forum_topic, delete_forum_topic), Telegram Stars monthly subscription invite link (create_subscription_invite), leaked invite link revocation (revoke_invite), avatar clear (delete_photo), manual join-request review (approve_join_request, decline_join_request), and member moderation actions (member_count, check_rights, create_invite, set_title, set_description, unpin_all, leave, refresh, mute_1h, mute_24h, unmute_member, ban_member, unban_member)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/message-action": {
      "post": {
        "tags": ["Bots"],
        "summary": "Edit in-place (editMessageText with automatic editMessageCaption fallback for photo/document/album captions), delete (deleteMessage), pin, or unpin a previously sent Bot message",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/webhook": {
      "post": {
        "tags": ["Bots"],
        "summary": "Configure HTTPS Webhook URL (with SSRF guard & optional secret_token) and pause built-in polling",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "delete": {
        "tags": ["Bots"],
        "summary": "Delete Bot Webhook via deleteWebhook",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/webhook/test": {
      "post": {
        "tags": ["Bots"],
        "summary": "Live-probe HTTPS Webhook connectivity, latency, redirect rejection, and X-Telegram-Bot-Api-Secret-Token verification",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/webhooks/telegram-bot/{bot_id}": {
      "post": {
        "tags": ["Bots"],
        "summary": "Self-hosted Telegram Bot HTTPS Webhook push receiver (verified by constant-time X-Telegram-Bot-Api-Secret-Token header)",
        "parameters": [
          { "name": "bot_id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/polling": {
      "post": {
        "tags": ["Bots"],
        "summary": "Start or stop built-in 24/7 getUpdates long-polling auto-reply & subscriber collector engine",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/send": {
      "post": {
        "tags": ["Bots"],
        "summary": "Send a text or photo message with optional HTML/Markdown, inline keyboard buttons, persistent ReplyKeyboardMarkup push/remove (keyboard_mode), forum topic #thread_id routing, or quoted reply (reply_to_message_id via reply_parameters)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/broadcast": {
      "post": {
        "tags": ["Bots"],
        "summary": "Broadcast rich text/photo + inline keyboard buttons or persistent ReplyKeyboardMarkup push/remove (keyboard_mode) to filtered active Bot subscribers",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/subscribers": {
      "get": {
        "tags": ["Bots"],
        "summary": "List auto-discovered and manually registered Bot subscribers, groups, and channels",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "post": {
        "tags": ["Bots"],
        "summary": "Verify via getChat and add a known chat_id or @channelusername to the Bot target list",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/subscribers/sync-crm": {
      "post": {
        "tags": ["Bots"],
        "summary": "Sync active private Bot subscribers into the unified CRM Lead Pool with custom tag and initial status",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/send-media-group": {
      "post": {
        "tags": ["Bots"],
        "summary": "Send or broadcast a native Telegram photo album (2-10 HTTPS photos via sendMediaGroup with file_id reuse, optional has_spoiler blur & auto-delete)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/send-media-group-upload": {
      "post": {
        "tags": ["Bots"],
        "summary": "Upload 2-10 local image files directly via multipart/form-data to send or broadcast a native Telegram photo album (sendMediaGroup attach:// with automatic file_id reuse, optional has_spoiler blur & auto-delete)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/relay-message": {
      "post": {
        "tags": ["Bots"],
        "summary": "Copy (copyMessage, drop author + attach new CTA buttons) or forward (forwardMessage) any Telegram channel/group post link to a target or broadcast cohort",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/analytics/matrix": {
      "get": {
        "tags": ["Bots"],
        "summary": "Get tenant-scoped cross-Bot matrix comparison leaderboard, 7-day growth, retention rates, and high-churn alerts",
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/analytics": {
      "get": {
        "tags": ["Bots"],
        "summary": "Get Bot 14-day subscriber growth trend, retention funnel, top auto-reply rule hits, tag distribution, and Deep-Link campaign stats",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/subscribers/import": {
      "post": {
        "tags": ["Bots"],
        "summary": "Bulk import/migrate legacy Bot subscribers from Chat ID lists or exported CSV with default tags and campaign attribution",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/groups/audit": {
      "post": {
        "tags": ["Bots"],
        "summary": "Batch audit up to 50 active groups/channels of a Bot (refresh titles via getChat, live member counts via getChatMemberCount, 6 admin permission bits via getChatMember, and auto-flag kicked/removed groups)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/subscribers/prune-blocked": {
      "post": {
        "tags": ["Bots"],
        "summary": "Batch prune all 403-blocked or removed-group dead subscribers for a Bot (scoped by all / private / groups)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/subscribers/batch-tags": {
      "post": {
        "tags": ["Bots"],
        "summary": "Batch add, remove, or replace segmentation tags across selected Bot subscribers",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/subscribers/{chat_id}": {
      "patch": {
        "tags": ["Bots"],
        "summary": "Update segmentation tags and operator note on a Bot subscriber",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "chat_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      },
      "delete": {
        "tags": ["Bots"],
        "summary": "Remove a subscriber or chat target from the Bot directory",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
          { "name": "chat_id", "in": "path", "required": true, "schema": { "type": "integer", "format": "int64" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    },
    "/bots/{id}/set-alert-bot": {
      "post": {
        "tags": ["Bots"],
        "summary": "Promote a managed Bot as the global Asp System Alert Bot (admin only)",
        "parameters": [
          { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
        ],
        "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
      }
    }
  }
}"##;

/// 补充注册所有未在 `OPENAPI_TEMPLATE` 静态展开的核心平台端点，确保 `/api/openapi.json` 覆盖路由表 100% 操作。
/// 元组格式：`(path, http_method, tag, summary)`；路径参数 `{param}` 与公开端点 `security: []` 自动推导生成。
const EXTRA_OPENAPI_OPERATIONS: &[(&str, &str, &str, &str)] = &[
    // Auth & Health
    ("/health", "get", "Dashboard & Metrics", "Health and draining status probe for Docker/Kubernetes/1Panel"),
    ("/auth/login", "post", "Auth", "Authenticate with username and password and issue HttpOnly JWT session cookie"),
    ("/auth/logout", "post", "Auth", "Clear current JWT session cookie"),
    ("/auth/password", "post", "Auth", "Change current authenticated user password and bump token_version"),
    // Accounts & Login & Security
    ("/accounts/api-defaults", "get", "Accounts", "Get default Telegram api_id / api_hash configuration hints for login flows"),
    ("/accounts/import", "post", "Accounts", "Batch import Telethon .session+.json or Telegram Desktop tdata ZIP archives"),
    ("/accounts/import-string", "post", "Accounts", "Batch import Telethon StringSession / Pyrogram session strings"),
    ("/accounts/export", "post", "Accounts", "Export selected accounts as a Telethon .session+.json ZIP bundle (admin only)"),
    ("/accounts/export-string", "post", "Accounts", "Export selected accounts as Telethon StringSession strings (admin only)"),
    ("/accounts/delete", "post", "Accounts", "Cascade delete selected accounts, sessions, and related caches"),
    ("/accounts/batch-connection", "post", "Accounts", "Batch update proxy or API credentials across multiple accounts"),
    ("/accounts/batch-remark", "post", "Accounts", "Batch update remarks across multiple accounts"),
    ("/accounts/batch-tags", "post", "Accounts", "Batch add, remove, or set grouping tags across multiple accounts"),
    ("/accounts/tags/manage", "post", "Accounts", "Globally rename or remove an account grouping tag"),
    ("/accounts/batch-test-proxy", "post", "Accounts", "Batch test proxy connectivity for selected accounts"),
    ("/accounts/batch-refresh-groups", "post", "Accounts", "Start background task to refresh joined-group caches for selected accounts"),
    ("/accounts/batch-security", "post", "Accounts", "Start batch privacy/security hardening task across selected accounts (hide phone/last-seen/forwards, archive stranger DMs, hide read marks, default/account TTL, unlock sensitive content, disable contact signup notify, kick devices, 2FA; admin only)"),
    // Account Roles & Automated Playbooks
    ("/roles", "get", "Account Roles", "List account role profiles (inviter, engager, collector), 7-day analytics, role conflict warnings, source health, pending drafts, and account-to-roles badge map"),
    ("/roles", "post", "Account Roles", "Create or update an account role profile with persona, sub-persona pool, target groups, sources, jitter, and daily schedule"),
    ("/roles/batch-toggle", "post", "Account Roles", "Batch enable/disable account roles or toggle their daily schedules"),
    ("/roles/export", "get", "Account Roles", "Export visible account role profiles as portable JSON"),
    ("/roles/import", "post", "Account Roles", "Import account role profiles from JSON with automatic SSRF/RBAC validation and safe schedule pause"),
    ("/roles/drafts", "get", "Account Roles", "List pending and recent digest review drafts for collector roles"),
    ("/roles/drafts/clear-processed", "post", "Account Roles", "Batch clear published or discarded historical collector digest drafts while preserving pending drafts"),
    ("/roles/drafts/{draft_id}/publish", "post", "Account Roles", "Approve (optionally with edited text) and publish a pending collector digest draft to target groups"),
    ("/roles/drafts/{draft_id}", "delete", "Account Roles", "Discard and delete a collector digest draft"),
    ("/roles/{id}", "delete", "Account Roles", "Delete an account role profile"),
    ("/roles/{id}/toggle", "patch", "Account Roles", "Enable or disable an account role profile or its daily schedule"),
    ("/roles/{id}/run", "post", "Account Roles", "Immediately execute an account role task (InviteGroup, RoleEngage, or RoleDigest)"),
    ("/roles/{id}/preview-digest", "post", "Account Roles", "Dry-run a daily collector role's RSS/Web/Telegram sources and preview the compiled digest without sending"),
    ("/roles/{id}/preview-engage", "post", "Account Roles", "Dry-run an engager role's AI persona reply, Spintax fallback sample, and reaction emoji without sending"),
    ("/roles/{id}/seen-digest", "delete", "Account Roles", "Clear the 7-day cross-run sent-news deduplication ledger for a daily collector role"),
    ("/roles/{id}/invite-ledger", "delete", "Account Roles", "Clear the 30-day already-invited / privacy-skipped deduplication ledger for an inviter role"),
    ("/roles/{id}/engage-memory", "delete", "Account Roles", "Clear the 5-day per-group anti-repetition line memory for an engager role"),
    ("/roles/{id}/write-blocks", "delete", "Account Roles", "Clear the 7-day account x group muted/banned write-block skip records for an engager role"),
    ("/roles/schedule-timeline", "get", "Account Roles", "Get the rolling 24h account role schedule timeline with jittered trigger times, blocked off-window slots and shared-account collisions"),
    ("/roles/intel/search", "get", "Account Roles", "Search the 30-day collector intelligence archive with RBAC scoping and topic lifecycle trend analytics"),
    ("/roles/intel/summarize", "post", "Account Roles", "Generate an AI thematic intelligence report from archived multi-day collector entries with optional save to pending drafts"),
    ("/roles/ai-scripts", "post", "Account Roles", "Generate deduplicated natural group-chat engagement scripts for an engager role using the configured AI LLM"),
    ("/accounts/warmup", "post", "Accounts", "Start automated account warmup & graduation task"),
    ("/accounts/nurture/run-check", "post", "Accounts", "Run progressive new-account nurture graduation check and optional staged warmup"),
    ("/system/risk-report", "get", "Dashboard & Metrics", "Get proxy-batch and account-tag risk attribution and multi-channel ops summary"),
    ("/system/report/export", "get", "Dashboard & Metrics", "Export executive multi-channel operations report as Markdown or CSV"),
    ("/bots/inbox/threads", "get", "Bots", "List persistent cross-Bot or single-Bot live chat inbox threads with unread counts"),
    ("/bots/{id}/inbox/{chat_id}/messages", "get", "Bots", "Get persistent Bot conversation message bubbles, subscriber profile, and linked CRM lead"),
    ("/bots/{id}/inbox/{chat_id}/read", "post", "Bots", "Mark all unread inbound Bot chat messages in a thread as read"),
    ("/bots/{id}/inbox/{chat_id}/reply", "post", "Bots", "Send a direct agent reply inside the persistent Bot live chat inbox"),
    ("/bots/{id}/inbox/{chat_id}/ai-draft", "post", "Bots", "Generate an AI-assisted reply draft using persistent Bot chat context and knowledge base"),
    ("/accounts/appeal-restriction", "post", "Accounts", "Start automated @SpamBot restriction appeal task"),
    ("/accounts/clean-dialogs", "post", "Accounts", "Start account dialog trace cleanup task (recycled account hygiene)"),
    ("/accounts/phone-login/start", "post", "Accounts", "Start interactive phone-number OTP login session"),
    ("/accounts/phone-login/submit", "post", "Accounts", "Submit OTP code or 2FA password for an active phone-login session"),
    ("/accounts/phone-login/{login_id}", "delete", "Accounts", "Cancel an active phone-login session"),
    ("/accounts/qr-login/start", "post", "Accounts", "Start QR-code Telegram login session"),
    ("/accounts/qr-login/poll", "post", "Accounts", "Poll QR-code login session status"),
    ("/accounts/qr-login/password", "post", "Accounts", "Submit 2FA password for a QR-code login session"),
    ("/accounts/qr-login/{login_id}", "delete", "Accounts", "Cancel an active QR-code login session"),
    ("/accounts/{id}/remark", "patch", "Accounts", "Update operator remark for an account"),
    ("/accounts/{id}/tags", "patch", "Accounts", "Update grouping tags for an account"),
    ("/accounts/{id}/connection", "patch", "Accounts", "Update proxy and API connection config for an account"),
    ("/accounts/{id}/joined-groups", "get", "Accounts", "List cached joined groups and channels for an account"),
    ("/accounts/{id}/joined-groups", "post", "Accounts", "Live-refresh joined groups and channels from Telegram for an account"),
    ("/accounts/{id}/mute-archive", "post", "Accounts", "Mute and archive dialogs for a single account"),
    ("/accounts/{id}/devices", "get", "Accounts", "List active Telegram MTProto authorizations and inactive session TTL (admin only)"),
    ("/accounts/{id}/devices/kick", "post", "Accounts", "Terminate one or all other active MTProto device sessions (admin only)"),
    ("/accounts/{id}/2fa", "get", "Accounts", "Inspect account Two-Step Verification (2FA) status and pending reset countdown (admin only)"),
    ("/accounts/{id}/2fa", "post", "Accounts", "Set, change, or disable account 2FA password (admin only)"),
    // Unified Inbox & Dialog Messages
    ("/accounts/{id}/dialogs", "get", "Unified Inbox", "List dialogs (chats, groups, channels, bots) for an account"),
    ("/accounts/{id}/dialogs/read", "post", "Unified Inbox", "Mark a single dialog as read up to max_id"),
    ("/accounts/{id}/dialogs/resolve", "post", "Unified Inbox", "Resolve @username, t.me link, +phone, or me/self (Saved Messages) to open a dialog"),
    ("/accounts/{id}/messages/media-counts", "get", "Unified Inbox", "Fetch live Telegram server shared-media counts across photo_video, document, url, voice, poll, and pinned filters (messages.getSearchCounters)"),
    ("/accounts/{id}/messages/send-media", "post", "Unified Inbox", "Upload and send photo/video/document attachment in a dialog (supports schedule_date, silent, and photo spoiler blur)"),
    ("/accounts/{id}/messages/forward", "post", "Unified Inbox", "Forward one or multiple (<=100) messages to another dialog with optional drop_author"),
    ("/accounts/{id}/messages/react", "post", "Unified Inbox", "Send or toggle an Emoji reaction on a message"),
    ("/accounts/{id}/messages/pin", "post", "Unified Inbox", "Pin or unpin a message in a dialog"),
    ("/accounts/{id}/messages/{msg_id}", "patch", "Unified Inbox", "Edit an outgoing message text in a dialog"),
    ("/accounts/{id}/messages/{msg_id}", "delete", "Unified Inbox", "Delete/revoke a message in a dialog"),
    ("/accounts/{id}/messages/{msg_id}/media", "get", "Unified Inbox", "Stream message media attachment with HTTP Range support"),
    ("/inbox/notes", "get", "Unified Inbox", "List collaborative inbox notes, assignees, and follow-up reminders"),
    ("/inbox/notes", "put", "Unified Inbox", "Create or update inbox dialog note, assignee, status, or follow-up reminder"),
    ("/inbox/notes", "delete", "Unified Inbox", "Delete an inbox dialog note"),
    ("/inbox/agents", "get", "Unified Inbox", "List available tenant-scoped support agents for inbox assignment"),
    ("/inbox/lead/{user_id}", "get", "Unified Inbox", "Lookup CRM lead record for an inbox contact"),
    ("/inbox/quick-lead", "post", "Unified Inbox", "Quick-save or update an inbox contact into the CRM lead pool"),
    ("/inbox/quick-blacklist", "post", "Unified Inbox", "Quick-blacklist a contact in the global dedup ledger and mark CRM lead ignored"),
    ("/inbox/quick-blacklist/{user_id}", "delete", "Unified Inbox", "Remove a user from the global dedup blacklist and restore CRM lead status"),
    ("/inbox/translate", "post", "Unified Inbox", "Translate inbox message text into target language"),
    ("/inbox/ai-draft", "post", "Unified Inbox", "Generate an AI-assisted reply draft using conversation context and AI KB"),
    ("/inbox/summarize", "post", "Unified Inbox", "Generate AI conversation summary and buyer intent rating"),
    // Profile
    ("/profile/avatar", "post", "Profile", "Upload and auto square-crop an avatar image for batch profile tasks"),
    ("/profile/usernames/generate", "post", "Profile", "Generate random candidate Telegram usernames"),
    ("/profile/usernames/check", "post", "Profile", "Check availability of candidate usernames on Telegram"),
    ("/profile/apply", "post", "Profile", "Start batch profile update task (names, bios, avatars, usernames)"),
    // Groups & Presets
    ("/groups/directory/batch-tags", "post", "Groups & Topics", "Batch add, remove, or replace tags across selected directory groups"),
    ("/groups/directory/tags/manage", "post", "Groups & Topics", "Globally rename or delete a group directory tag"),
    ("/groups/directory/write-blocks", "delete", "Groups & Topics", "Clear 7-day write-block skip records for a group directory entry"),
    ("/groups/directory/{group_id}/meta", "put", "Groups & Topics", "Update custom tags and notes on a group directory entry"),
    ("/groups/parse", "post", "Groups & Topics", "Parse raw multi-line group links, @usernames, and invite hashes"),
    ("/groups/precheck", "post", "Groups & Topics", "Precheck group/channel links and detect forum supergroups before joining"),
    ("/groups/sync/{account_id}", "get", "Groups & Topics", "Extract joinable group links from a master account"),
    ("/groups/join", "post", "Groups & Topics", "Start batch join-groups task across selected accounts"),
    ("/groups/leave", "post", "Groups & Topics", "Start batch leave-groups task (auto-skips owned chats)"),
    ("/presets", "get", "Groups & Topics", "List saved broadcast target group presets"),
    ("/presets", "post", "Groups & Topics", "Create or update a broadcast target group preset"),
    ("/presets/batch-delete", "post", "Groups & Topics", "Batch delete saved target group presets"),
    ("/presets/clean-dead-groups", "post", "Groups & Topics", "Prune failed/unwritable dead groups from target presets"),
    ("/presets/leave-dead-groups", "post", "Groups & Topics", "Start batch leave task for detected dead groups across presets"),
    ("/presets/{id}", "delete", "Groups & Topics", "Delete a target group preset"),
    // Broadcast, Templates & Relay
    ("/broadcast/image", "post", "Broadcast & Relay", "Upload an image file for broadcast or direct messaging"),
    ("/broadcast/media", "post", "Broadcast & Relay", "Upload a video/PDF/document media attachment (<=25MB) for broadcast"),
    ("/broadcast/test-send", "post", "Broadcast & Relay", "Send a preview message to an account's Saved Messages before broadcasting"),
    ("/relay/presets", "get", "Broadcast & Relay", "List saved 7x24 channel relay presets"),
    ("/relay/presets", "post", "Broadcast & Relay", "Create or update a channel relay preset"),
    ("/relay/presets/{id}", "delete", "Broadcast & Relay", "Delete a channel relay preset"),
    ("/templates", "get", "Broadcast & Relay", "List shared message/Spintax copy templates"),
    ("/templates", "post", "Broadcast & Relay", "Create or update a shared message template"),
    ("/templates/preview", "post", "Broadcast & Relay", "Render and lint Spintax template syntax with sample output"),
    ("/templates/ai-variants", "post", "Broadcast & Relay", "Generate AI copy variants or 11-language translations"),
    ("/templates/batch-delete", "post", "Broadcast & Relay", "Batch delete message templates"),
    ("/templates/{id}", "delete", "Broadcast & Relay", "Delete a message template"),
    // Direct, CRM Leads & Dedup
    ("/direct/keyword-test", "post", "Direct & CRM Leads", "Test keyword/regex matching rules offline for group watch triggers"),
    ("/direct/list-precheck", "post", "Direct & CRM Leads", "Run zero-network pre-flight syntax, dedup ledger, blacklist, CRM stage, and sender-pool quota precheck on a custom DM target list"),
    ("/inbox/ai-polish", "post", "Unified Inbox", "Polish a support agent draft reply into professional, persuasive, concise, or polite-decline tone while preserving language and key facts"),
    ("/relay/source-health", "get", "Broadcast & Relay", "List 24/7 channel relay upstream source health, relayed yield, consecutive errors, and silence hours"),
    ("/relay/source-health", "delete", "Broadcast & Relay", "Clear one or all archived channel relay upstream source health records"),
    ("/bots/inbox/read-all", "post", "Bots", "Batch mark all unread inbound Bot Live Chat messages as read across one or all authorized Bots"),
    ("/bots/{id}/inbox/{chat_id}", "delete", "Bots", "Delete persistent Bot Live Chat history for a specific customer chat thread"),
    ("/direct/scrape", "post", "Direct & CRM Leads", "Start group member / active speaker lead scraping task"),
    ("/direct/leads", "post", "Direct & CRM Leads", "Import or upsert leads into the persistent CRM lead pool"),
    ("/direct/leads", "delete", "Direct & CRM Leads", "Clear all accessible leads from the CRM lead pool"),
    ("/direct/leads/delete", "post", "Direct & CRM Leads", "Batch delete selected leads from the CRM lead pool"),
    ("/direct/leads/hygiene", "post", "Direct & CRM Leads", "Dry-run audit or apply CRM lead pool hygiene (merge duplicate @usernames with timeline migration, sync blacklisted leads, archive exhausted cold leads)"),
    ("/direct/leads/export", "get", "Direct & CRM Leads", "Export filtered CRM leads as CSV"),
    ("/direct/leads/tags/manage", "post", "Direct & CRM Leads", "Globally rename or remove a CRM lead tag"),
    ("/direct/leads/{user_id}", "patch", "Direct & CRM Leads", "Update CRM lead stage, tags, or follow-up note"),
    ("/direct/leads/{user_id}/timeline", "get", "Direct & CRM Leads", "List full CRM activity timeline events and computed intent score for a lead"),
    ("/direct/leads/{user_id}/timeline", "post", "Direct & CRM Leads", "Append a manual follow-up log entry to a CRM lead's timeline"),
    ("/auto-reply/unmatched", "get", "Auto-Reply & AI KB", "List top recurring unmatched customer DM queries for FAQ & rule gap discovery"),
    ("/auto-reply/unmatched", "delete", "Auto-Reply & AI KB", "Dismiss one or clear all visible unmatched customer queries"),
    ("/broadcast/precheck", "post", "Broadcast & Relay", "Run zero-network pre-flight health, post-permission, quota, and cross-account collision precheck on broadcast targets"),
    ("/direct/dedup", "get", "Direct & CRM Leads", "Get global DM dedup ledger summary counts"),
    ("/direct/dedup", "delete", "Direct & CRM Leads", "Clear dedup ledger records (optionally scoped by status)"),
    ("/direct/dedup/list", "get", "Direct & CRM Leads", "Search and paginate global DM dedup ledger entries"),
    ("/direct/dedup/blacklist", "post", "Direct & CRM Leads", "Add user IDs to the permanent do-not-contact blacklist"),
    ("/direct/dedup/batch-remove", "post", "Direct & CRM Leads", "Batch remove user IDs from the dedup ledger"),
    ("/direct/dedup/export", "get", "Direct & CRM Leads", "Export filtered dedup ledger entries as CSV"),
    ("/direct/dedup/{user_id}", "delete", "Direct & CRM Leads", "Remove a single user ID from the dedup ledger"),
    // Auto-Reply & AI KB
    ("/auto-reply/rules/batch-toggle", "post", "Auto-Reply & AI KB", "Batch enable or pause selected auto-reply rules"),
    ("/auto-reply/rules/batch-delete", "post", "Auto-Reply & AI KB", "Batch delete selected auto-reply rules"),
    ("/auto-reply/rules/reset-stats", "post", "Auto-Reply & AI KB", "Reset hit counters across auto-reply rules"),
    ("/auto-reply/rules/{id}/toggle", "patch", "Auto-Reply & AI KB", "Enable or disable a single auto-reply rule"),
    ("/auto-reply/rules/{id}", "delete", "Auto-Reply & AI KB", "Delete a single auto-reply rule"),
    ("/auto-reply/tasks", "post", "Auto-Reply & AI KB", "Start 7x24 MTProto DM/group auto-reply background listener task"),
    ("/kb/import", "post", "Auto-Reply & AI KB", "Batch import AI Knowledge Base FAQ items from JSON or Markdown"),
    ("/kb/batch-toggle", "post", "Auto-Reply & AI KB", "Batch enable or disable AI KB entries"),
    ("/kb/batch-delete", "post", "Auto-Reply & AI KB", "Batch delete AI KB entries"),
    ("/kb/categories/manage", "post", "Auto-Reply & AI KB", "Globally rename or delete an AI KB category"),
    ("/kb/{id}", "delete", "Auto-Reply & AI KB", "Delete a single AI KB entry"),
    // Proxies
    ("/proxy/test", "post", "Proxies", "Test connectivity and latency of a single proxy URL"),
    ("/proxies/import", "post", "Proxies", "Batch import SOCKS5/HTTP proxies into the persistent proxy pool"),
    ("/proxies/assign", "post", "Proxies", "Balanced least-bound/low-latency proxy assignment to selected accounts"),
    ("/proxies/replace-failed", "post", "Proxies", "Smoothly failover accounts off unhealthy proxies to healthy pool entries"),
    ("/proxies/migrate-batch", "post", "Proxies", "Batch migrate bound accounts off specified or colliding exit-IP proxies while excluding sibling exit-IP nodes"),
    ("/proxies/patrol-now", "post", "Proxies", "Run an immediate proxy pool health patrol and optional consecutive-failure auto-failover migration"),
    ("/proxies/rebalance", "post", "Proxies", "Rebalance overloaded proxies exceeding per-proxy account density thresholds"),
    ("/proxies/sync-from-accounts", "post", "Proxies", "Harvest existing account proxy URLs back into the persistent proxy pool"),
    ("/proxies/prune-failed", "post", "Proxies", "Prune unbound failed proxies from the pool"),
    ("/proxies/batch-note", "post", "Proxies", "Batch update supplier remark across selected proxies"),
    ("/proxies/batch-delete", "post", "Proxies", "Batch delete proxies from the pool"),
    ("/proxies/{id}", "patch", "Proxies", "Update name, remark, or credentials of a proxy pool entry"),
    ("/proxies/{id}", "delete", "Proxies", "Delete a single proxy pool entry"),
    // Tasks & Schedules
    ("/tasks/stop-all", "post", "Tasks & Schedules", "Stop all running tasks within the caller's tenant scope"),
    ("/tasks/purge-finished", "post", "Tasks & Schedules", "Purge finished/stopped task records within the caller's tenant scope"),
    ("/tasks/{id}", "get", "Tasks & Schedules", "Get details and status counters of a background task"),
    ("/tasks/{id}", "patch", "Tasks & Schedules", "Rename a background task"),
    ("/tasks/{id}", "delete", "Tasks & Schedules", "Delete a finished or stopped task record"),
    ("/tasks/{id}/items", "get", "Tasks & Schedules", "List per-target execution items and errors for a task"),
    ("/tasks/{id}/stop", "post", "Tasks & Schedules", "Gracefully stop a running task"),
    ("/tasks/{id}/resume", "post", "Tasks & Schedules", "Resume an interrupted or stopped task from its persisted checkpoint"),
    ("/tasks/{id}/clone", "post", "Tasks & Schedules", "Clone a task configuration into a fresh task run"),
    ("/tasks/{id}/retry-failed", "post", "Tasks & Schedules", "Retry only the failed items of a completed or stopped task"),
    ("/schedules/batch-toggle", "post", "Tasks & Schedules", "Batch enable or disable scheduled jobs"),
    ("/schedules/batch-delete", "post", "Tasks & Schedules", "Batch delete scheduled jobs"),
    ("/schedules/{id}", "delete", "Tasks & Schedules", "Delete a scheduled job"),
    ("/schedules/{id}/toggle", "patch", "Tasks & Schedules", "Toggle enabled state of a scheduled job"),
    ("/schedules/{id}/run-now", "post", "Tasks & Schedules", "Trigger an immediate out-of-band test run of a scheduled job"),
    // System, Settings, Users, API Keys, Logs, Notifications, Backup & MySQL
    ("/settings", "get", "System & Backup", "Get system settings with secrets masked"),
    ("/settings", "put", "System & Backup", "Update system settings (admin only; masked secrets preserved unless overwritten)"),
    ("/settings/translate-test", "post", "System & Backup", "Test configured AI/translation endpoint connectivity"),
    ("/users", "get", "System & Backup", "List team sub-users and RBAC tag scopes (admin only)"),
    ("/users", "post", "System & Backup", "Create a team sub-user with role and account-tag scope (admin only)"),
    ("/users/{id}", "patch", "System & Backup", "Update sub-user role, password, status, or allowed account tags (admin only)"),
    ("/users/{id}", "delete", "System & Backup", "Delete a team sub-user and reclaim orphaned inbox claims (admin only)"),
    ("/api-keys", "get", "System & Backup", "List issued Open API Keys (prefix and scope only, never raw secrets)"),
    ("/api-keys", "post", "System & Backup", "Issue a new long-lived tghub_ Open API Key (admin only)"),
    ("/api-keys/{id}/toggle", "patch", "System & Backup", "Enable or disable an Open API Key (admin only)"),
    ("/api-keys/{id}/rotate", "post", "System & Backup", "Rotate an Open API Key secret immediately (admin only)"),
    ("/api-keys/{id}", "patch", "System & Backup", "Update Open API Key name, role, or allowed tags (admin only)"),
    ("/api-keys/{id}", "put", "System & Backup", "Replace Open API Key metadata and scope (admin only)"),
    ("/api-keys/{id}", "delete", "System & Backup", "Revoke and delete an Open API Key (admin only)"),
    ("/logs", "delete", "System & Backup", "Clear operation audit logs (admin only)"),
    ("/logs/export", "get", "System & Backup", "Export filtered audit logs as JSON"),
    ("/logs/export-csv", "get", "System & Backup", "Export filtered audit logs as CSV"),
    ("/notifications/test", "post", "System & Backup", "Send a test notification to configured Telegram Alert Bot / Webhook"),
    ("/notifications/daily-digest", "post", "System & Backup", "Trigger an immediate daily operations KPI digest report"),
    ("/notifications/event-webhook-test", "post", "System & Backup", "Send a signed test payload to the outbound business event webhook"),
    ("/notifications/event-webhook-logs", "get", "System & Backup", "List recent 50 outbound business event webhook delivery logs"),
    ("/notifications/event-webhook-logs", "delete", "System & Backup", "Clear outbound business event webhook delivery logs"),
    ("/notifications/event-webhook-logs/{id}/replay", "post", "System & Backup", "Replay a single outbound business event webhook delivery"),
    ("/system/auto-deletes", "get", "System & Backup", "List pending persistent MTProto post-send auto-delete timers"),
    ("/system/auto-deletes/cancel", "post", "System & Backup", "Cancel selected pending auto-delete timers"),
    ("/system/storage", "get", "System & Backup", "Get storage engine, disk usage, and row-count diagnostics"),
    ("/system/storage/clean", "post", "System & Backup", "Clean expired caches, temp uploads, and old logs"),
    ("/system/storage/compact", "post", "System & Backup", "Compact/VACUUM SQLite database or optimize storage"),
    ("/system/backup/inspect", "post", "System & Backup", "Inspect an uploaded Asp backup ZIP archive without applying it (admin only)"),
    ("/system/backup/restore", "post", "System & Backup", "Restore system state from an uploaded Asp backup ZIP archive (admin only)"),
    ("/system/backups", "get", "System & Backup", "List local rolling auto-backup ZIP snapshots (admin only)"),
    ("/system/backups/run", "post", "System & Backup", "Trigger an immediate local backup ZIP snapshot (admin only)"),
    ("/system/backups/batch-delete", "post", "System & Backup", "Batch delete local backup snapshots (admin only)"),
    ("/system/backups/{name}", "get", "System & Backup", "Download a local backup ZIP snapshot (admin only)"),
    ("/system/backups/{name}", "delete", "System & Backup", "Delete a local backup ZIP snapshot (admin only)"),
    ("/system/backups/{name}/inspect", "get", "System & Backup", "Inspect metadata and record counts of a local backup snapshot (admin only)"),
    ("/system/backups/{name}/restore", "post", "System & Backup", "Restore system state from a local backup snapshot (admin only)"),
    ("/system/mysql/test", "post", "System & Backup", "Test MySQL/MariaDB DSN connectivity (admin only)"),
    ("/system/mysql/migrate-from-sqlite", "post", "System & Backup", "Migrate full local SQLite dataset losslessly into MySQL/MariaDB (admin only)"),
    // Omnichannel Social Media Hub & Unified Inbox (Chatwoot-inspired)
    ("/webhooks/channels/{inbox_id}", "get", "Omnichannel", "Verify social channel webhook handshake (Meta hub.challenge / X crc_token / WeCom echostr)"),
    ("/webhooks/channels/{inbox_id}", "post", "Omnichannel", "Receive verified inbound webhook events for WhatsApp, Facebook, Instagram, LINE, TikTok, X, WeCom, QQ, or Custom API"),
    ("/widget/{token}/embed.js", "get", "Omnichannel", "Serve embeddable Website Live-Chat Widget JavaScript snippet"),
    ("/widget/{token}/messages", "get", "Omnichannel", "Poll visitor-visible messages for an embedded Website Live-Chat session"),
    ("/widget/{token}/messages", "post", "Omnichannel", "Send an inbound visitor message from an embedded Website Live-Chat widget"),
    ("/widget/{token}/csat", "post", "Omnichannel", "Submit a 1-5 star visitor CSAT rating and optional feedback from an embedded Website Live-Chat widget"),
    ("/omni/inboxes", "get", "Omnichannel", "List visible omnichannel social media inboxes with redacted credentials and unread stats"),
    ("/omni/inboxes", "post", "Omnichannel", "Create a new social media, IM, web widget, or custom API inbox"),
    ("/omni/inboxes/{id}", "put", "Omnichannel", "Update omnichannel inbox settings and credentials"),
    ("/omni/inboxes/{id}", "delete", "Omnichannel", "Delete an omnichannel inbox and cascade its sessions/messages"),
    ("/omni/inboxes/{id}/test", "post", "Omnichannel", "Test live connectivity and credentials for an omnichannel inbox"),
    ("/omni/inboxes/{id}/simulate", "post", "Omnichannel", "Simulate an inbound customer message on any omnichannel inbox for sandbox testing"),
    ("/omni/inboxes/{id}/broadcast", "post", "Omnichannel", "Broadcast or push a message to selected contacts or WeCom group robot on an omnichannel inbox"),
    ("/omni/conversations", "get", "Omnichannel", "List and filter omnichannel conversations across all social channels"),
    ("/omni/conversations/batch", "post", "Omnichannel", "Batch resolve, reopen, mark read, assign, label, or reprioritize omnichannel conversations"),
    ("/omni/conversations/{id}", "patch", "Omnichannel", "Update conversation status, priority, assignee, labels, snooze time, read state, or CSAT"),
    ("/omni/conversations/{id}", "delete", "Omnichannel", "Delete an omnichannel conversation and cascade its messages (operator/admin only)"),
    ("/omni/conversations/{id}/messages", "get", "Omnichannel", "Get full message timeline, unified contact, and cross-channel bindings for a conversation"),
    ("/omni/conversations/{id}/messages", "post", "Omnichannel", "Send an external reply or internal private note in an omnichannel conversation"),
    ("/omni/conversations/{id}/messages/{msg_id}/retry", "post", "Omnichannel", "Retry delivery of a failed outgoing omnichannel message in place"),
    ("/omni/conversations/{id}/ai-draft", "post", "Omnichannel", "Generate an AI + Knowledge Base draft reply for an omnichannel conversation"),
    ("/omni/conversations/{id}/summarize", "post", "Omnichannel", "Generate an AI conversation summary, buyer intent rating, tags, and next action for an omnichannel conversation"),
    ("/omni/conversations/{id}/translate", "post", "Omnichannel", "Translate customer message text inside an omnichannel conversation"),
    ("/omni/conversations/{id}/run-macro", "post", "Omnichannel", "Execute a Chatwoot-style multi-action customer support macro on a conversation"),
    ("/omni/contacts", "get", "Omnichannel", "List and search unified cross-channel customer contacts"),
    ("/omni/contacts/export", "get", "Omnichannel", "Export visible unified omnichannel customer contacts as formula-safe UTF-8 CSV"),
    ("/omni/contacts/merge", "post", "Omnichannel", "Merge two omnichannel contacts and combine their channel identities and conversations"),
    ("/omni/contacts/{id}", "patch", "Omnichannel", "Update unified contact profile, CRM status, tags, note, and custom attributes"),
    ("/omni/contacts/{id}", "delete", "Omnichannel", "Delete a unified omnichannel contact and cascade its linked identities, conversations, and messages (operator/admin only)"),
    ("/omni/macros", "get", "Omnichannel", "List visible global and personal multi-action support macros"),
    ("/omni/macros", "post", "Omnichannel", "Create or update a multi-action support macro"),
    ("/omni/macros/{id}", "delete", "Omnichannel", "Delete a multi-action support macro"),
    ("/omni/analytics", "get", "Omnichannel", "Aggregate omnichannel support analytics including average first response time, resolution rate, per-channel CSAT, and agent workload"),
    // Phone -> TG UID Resolver & Multi-Format Batch Group Inviter
    ("/growth/invite/precheck", "post", "Groups & Topics", "Offline precheck and format classification (@username, +phone, TG UID) for batch group invite targets"),
    ("/growth/phone-resolve/precheck", "post", "Direct & CRM Leads", "Offline E.164 normalization, default country code completion, and deduplication precheck for international phone numbers"),
    ("/growth/phone-resolve", "post", "Direct & CRM Leads", "Start a multi-account round-robin international phone-to-Telegram-UID resolution task via contacts.importContacts"),
    ("/growth/phone-resolve/search", "get", "Direct & CRM Leads", "Search deduplicated historical phone-to-Telegram-UID resolution directory across all retained PhoneResolve tasks"),
    ("/growth/phone-resolve/{task_id}/results", "get", "Direct & CRM Leads", "Fetch structured phone-to-Telegram-UID resolution records and summary stats for a PhoneResolve task"),
    ("/growth/phone-resolve/{task_id}/export", "get", "Direct & CRM Leads", "Export phone-to-Telegram-UID resolution results as formula-safe CSV or plain UID list"),
    ("/growth/phone-resolve/{task_id}/save-leads", "post", "Direct & CRM Leads", "Upsert matched phone-to-Telegram-UID users into the persistent CRM lead pool"),
];

fn extract_openapi_path_params(path: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = path;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            break;
        };
        let name = &after[..close];
        let schema = if matches!(
            name,
            "group_id" | "user_id" | "msg_id" | "chat_id" | "topic_id" | "filter_id"
        ) {
            json!({ "type": "integer", "format": "int64" })
        } else {
            json!({ "type": "string" })
        };
        out.push(json!({
            "name": name,
            "in": "path",
            "required": true,
            "schema": schema
        }));
        rest = &after[close + 1..];
    }
    out
}

/// 构造并缓存完整的 Asp OpenAPI 3.0.3 JSON 规范文档（自动注入当前 Crate 版本号并补全 100% 路由操作）。
pub fn build_openapi_spec() -> Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| {
        let mut doc: Value = serde_json::from_str(OPENAPI_TEMPLATE).unwrap_or_else(|_| {
            json!({
                "openapi": "3.0.3",
                "info": { "title": "Asp REST API", "version": env!("CARGO_PKG_VERSION") },
                "paths": {}
            })
        });
        if let Some(info) = doc.get_mut("info").and_then(Value::as_object_mut) {
            info.insert("version".to_string(), Value::String(env!("CARGO_PKG_VERSION").to_string()));
        }
        if let Some(paths) = doc.get_mut("paths").and_then(Value::as_object_mut) {
            for &(path, method, tag, summary) in EXTRA_OPENAPI_OPERATIONS {
                let entry = paths
                    .entry(path.to_string())
                    .or_insert_with(|| json!({}));
                if let Some(path_obj) = entry.as_object_mut() {
                    if !path_obj.contains_key(method) {
                        let params = extract_openapi_path_params(path);
                        let mut op = json!({
                            "tags": [tag],
                            "summary": summary,
                            "responses": { "200": { "$ref": "#/components/responses/OkJson" } }
                        });
                        if !params.is_empty() {
                            op["parameters"] = Value::Array(params);
                        }
                        if matches!(path, "/health" | "/auth/login" | "/auth/logout") {
                            op["security"] = json!([]);
                        }
                        path_obj.insert(method.to_string(), op);
                    }
                }
            }
        }
        doc
    })
    .clone()
}

/// 返回自托管 OpenAPI 3.0.3 JSON 规范文档（`GET /api/openapi.json`）。
pub async fn get_openapi_spec() -> Json<Value> {
    Json(build_openapi_spec())
}
