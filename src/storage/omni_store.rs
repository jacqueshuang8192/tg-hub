//! 全渠道社媒与统一收件箱（Chatwoot 架构）双引擎持久化存储层。
//!
//! 基于 `app_meta` 键值表实现 SQLite 与 MySQL 100% 透明一致持久化、互斥锁原子更新、
//! 有界保留裁剪、跨渠道联系人归并、幂等消息去重以及备份/恢复/跨库迁移全链路兼容。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use chrono::Local;

use crate::error::AppResult;
use crate::models::{
    OmniChannelType, OmniContact, OmniContactInbox, OmniConversation, OmniInbox, OmniMacro,
    OmniMessage,
};

use super::{Storage, now_str};

pub(crate) const OMNI_INBOXES_META_KEY: &str = "omni_inboxes_json";
pub(crate) const OMNI_CONTACTS_META_KEY: &str = "omni_contacts_json";
pub(crate) const OMNI_CONTACT_INBOXES_META_KEY: &str = "omni_contact_inboxes_json";
pub(crate) const OMNI_CONVERSATIONS_META_KEY: &str = "omni_conversations_json";
pub(crate) const OMNI_MESSAGES_META_KEY: &str = "omni_messages_json";
pub(crate) const OMNI_MACROS_META_KEY: &str = "omni_macros_json";
pub(crate) const PHONE_RESOLVE_RESULTS_META_KEY: &str = "phone_resolve_results_json";

const MAX_OMNI_INBOXES: usize = 200;
const MAX_OMNI_CONTACTS: usize = 5_000;
const MAX_OMNI_CONVERSATIONS: usize = 3_000;
const MAX_OMNI_MESSAGES: usize = 12_000;
const MAX_OMNI_MACROS: usize = 200;
const MAX_PHONE_RESOLVE_TASKS: usize = 30;
const MAX_PHONE_RESOLVE_ROWS_PER_TASK: usize = 10_000;

impl Storage {
    pub(crate) fn omni_inboxes_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    pub(crate) fn omni_crm_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    pub(crate) fn omni_messages_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    pub(crate) fn omni_macros_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    // ---------- OmniInboxes ----------

    pub fn list_omni_inboxes(&self) -> AppResult<Vec<OmniInbox>> {
        let Some(raw) = self.get_meta_value(OMNI_INBOXES_META_KEY)? else {
            return Ok(Vec::new());
        };
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub fn get_omni_inbox(&self, id: &str) -> AppResult<Option<OmniInbox>> {
        let want = id.trim();
        if want.is_empty() {
            return Ok(None);
        }
        Ok(self.list_omni_inboxes()?.into_iter().find(|i| i.id == want))
    }

    pub fn find_omni_inbox_by_widget_token(&self, token: &str) -> AppResult<Option<OmniInbox>> {
        let want = token.trim();
        if want.is_empty() {
            return Ok(None);
        }
        Ok(self.list_omni_inboxes()?.into_iter().find(|i| {
            i.channel_type == OmniChannelType::WebWidget
                && i.enabled
                && !i.config.widget_token.trim().is_empty()
                && i.config.widget_token.trim() == want
        }))
    }

    pub fn upsert_omni_inbox(&self, inbox: &OmniInbox) -> AppResult<()> {
        let _guard = Self::omni_inboxes_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_omni_inboxes()?;
        if let Some(pos) = list.iter().position(|x| x.id == inbox.id) {
            list[pos] = inbox.clone();
        } else {
            list.push(inbox.clone());
            if list.len() > MAX_OMNI_INBOXES {
                list.truncate(MAX_OMNI_INBOXES);
            }
        }
        let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
        self.set_meta_value(OMNI_INBOXES_META_KEY, &raw)
    }

    pub fn bump_omni_inbox_stats(
        &self,
        inbox_id: &str,
        received_delta: u64,
        sent_delta: u64,
        status: Option<&str>,
        last_error: Option<&str>,
    ) {
        let _guard = Self::omni_inboxes_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Ok(mut list) = self.list_omni_inboxes() else {
            return;
        };
        let Some(inbox) = list.iter_mut().find(|i| i.id == inbox_id) else {
            return;
        };
        let now = now_str();
        inbox.total_received = inbox.total_received.saturating_add(received_delta);
        inbox.total_sent = inbox.total_sent.saturating_add(sent_delta);
        if received_delta > 0 || sent_delta > 0 {
            inbox.last_event_at = now.clone();
        }
        if let Some(st) = status {
            inbox.status = st.to_string();
        }
        if let Some(err) = last_error {
            inbox.last_error = err.chars().take(400).collect();
        }
        inbox.updated_at = now;
        if let Ok(raw) = serde_json::to_string(&list) {
            let _ = self.set_meta_value(OMNI_INBOXES_META_KEY, &raw);
        }
    }

    /// 删除指定全渠道收件箱并级联清理归属该收件箱的渠道身份映射、会话与聊天记录。
    pub fn delete_omni_inbox(&self, id: &str) -> AppResult<bool> {
        let want = id.trim();
        if want.is_empty() {
            return Ok(false);
        }
        let removed = {
            let _guard = Self::omni_inboxes_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut list = self.list_omni_inboxes()?;
            let before = list.len();
            list.retain(|x| x.id != want);
            if list.len() != before {
                let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
                self.set_meta_value(OMNI_INBOXES_META_KEY, &raw)?;
                true
            } else {
                false
            }
        };
        if removed {
            let removed_conv_ids: HashSet<String> = {
                let _guard = Self::omni_crm_lock()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut cibs = self.list_omni_contact_inboxes_unlocked();
                cibs.retain(|ci| ci.inbox_id != want);
                if let Ok(raw) = serde_json::to_string(&cibs) {
                    let _ = self.set_meta_value(OMNI_CONTACT_INBOXES_META_KEY, &raw);
                }
                let mut convs = self.list_omni_conversations_unlocked();
                let mut dropped = HashSet::new();
                convs.retain(|c| {
                    if c.inbox_id == want {
                        dropped.insert(c.id.clone());
                        false
                    } else {
                        true
                    }
                });
                if let Ok(raw) = serde_json::to_string(&convs) {
                    let _ = self.set_meta_value(OMNI_CONVERSATIONS_META_KEY, &raw);
                }
                dropped
            };
            let _mguard = Self::omni_messages_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut msgs = self.list_omni_messages_unlocked();
            let before = msgs.len();
            msgs.retain(|m| m.inbox_id != want && !removed_conv_ids.contains(&m.conversation_id));
            if msgs.len() != before {
                if let Ok(raw) = serde_json::to_string(&msgs) {
                    let _ = self.set_meta_value(OMNI_MESSAGES_META_KEY, &raw);
                }
            }
        }
        Ok(removed)
    }

    pub fn merge_omni_inboxes(&self, incoming: Vec<OmniInbox>) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::omni_inboxes_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_omni_inboxes()?;
        let mut added = 0usize;
        for item in incoming {
            if item.id.trim().is_empty() || item.name.trim().is_empty() {
                continue;
            }
            if let Some(pos) = list.iter().position(|x| x.id == item.id) {
                list[pos] = item;
            } else if list.len() < MAX_OMNI_INBOXES {
                list.push(item);
            } else {
                continue;
            }
            added += 1;
        }
        if added > 0 {
            let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            self.set_meta_value(OMNI_INBOXES_META_KEY, &raw)?;
        }
        Ok(added)
    }

    // ---------- OmniContacts & OmniContactInboxes ----------

    fn list_omni_contacts_unlocked(&self) -> Vec<OmniContact> {
        self.get_meta_value(OMNI_CONTACTS_META_KEY)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn list_omni_contact_inboxes_unlocked(&self) -> Vec<OmniContactInbox> {
        self.get_meta_value(OMNI_CONTACT_INBOXES_META_KEY)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn list_omni_conversations_unlocked(&self) -> Vec<OmniConversation> {
        self.get_meta_value(OMNI_CONVERSATIONS_META_KEY)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn list_omni_messages_unlocked(&self) -> Vec<OmniMessage> {
        self.get_meta_value(OMNI_MESSAGES_META_KEY)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn list_omni_contacts(&self) -> AppResult<Vec<OmniContact>> {
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(self.list_omni_contacts_unlocked())
    }

    pub fn get_omni_contact(&self, id: &str) -> AppResult<Option<OmniContact>> {
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(self
            .list_omni_contacts_unlocked()
            .into_iter()
            .find(|c| c.id == id.trim()))
    }

    pub fn upsert_omni_contact(&self, contact: &OmniContact) -> AppResult<()> {
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_omni_contacts_unlocked();
        if let Some(pos) = list.iter().position(|c| c.id == contact.id) {
            list[pos] = contact.clone();
        } else {
            list.push(contact.clone());
            if list.len() > MAX_OMNI_CONTACTS {
                list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
                list.truncate(MAX_OMNI_CONTACTS);
            }
        }
        let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
        self.set_meta_value(OMNI_CONTACTS_META_KEY, &raw)
    }

    pub fn list_omni_contact_inboxes(&self) -> AppResult<Vec<OmniContactInbox>> {
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(self.list_omni_contact_inboxes_unlocked())
    }

    pub fn list_omni_conversations(&self) -> AppResult<Vec<OmniConversation>> {
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(self.list_omni_conversations_unlocked())
    }

    pub fn get_omni_conversation(&self, id: &str) -> AppResult<Option<OmniConversation>> {
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(self
            .list_omni_conversations_unlocked()
            .into_iter()
            .find(|c| c.id == id.trim()))
    }

    pub fn upsert_omni_conversation(&self, conv: &OmniConversation) -> AppResult<()> {
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_omni_conversations_unlocked();
        if let Some(pos) = list.iter().position(|c| c.id == conv.id) {
            list[pos] = conv.clone();
        } else {
            list.push(conv.clone());
            if list.len() > MAX_OMNI_CONVERSATIONS {
                list.sort_by(|a, b| b.last_message_at.cmp(&a.last_message_at));
                list.truncate(MAX_OMNI_CONVERSATIONS);
            }
        }
        let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
        self.set_meta_value(OMNI_CONVERSATIONS_META_KEY, &raw)
    }

    /// 原子按 Chatwoot 模型解析或新建 `(Contact, ContactInbox, Conversation)`：
    /// 1. 优先按 `(inbox_id, source_id)` 精确命中既有 `ContactInbox`；
    /// 2. 未命中时若外部传入了非空手机号或邮箱，尝试自动归并到既有 `Contact`（跨平台身份统一）；
    /// 3. 查找该 `ContactInbox` 下最新活跃会话（若已 `resolved` 则按 Chatwoot 行为重新打开为 `open`），否则新建会话并返回 `is_new_conversation = true`。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_or_create_omni_session(
        &self,
        inbox: &OmniInbox,
        source_id: &str,
        display_name: &str,
        handle: &str,
        phone: &str,
        email: &str,
        avatar_url: &str,
    ) -> AppResult<(OmniContact, OmniContactInbox, OmniConversation, bool)> {
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = now_str();
        let clean_source = source_id.trim();
        let clean_name = display_name.trim();
        let clean_handle = handle.trim();
        let clean_phone = phone.trim();
        let clean_email = email.trim();
        let clean_avatar = avatar_url.trim();

        let mut contacts = self.list_omni_contacts_unlocked();
        let mut cibs = self.list_omni_contact_inboxes_unlocked();
        let mut convs = self.list_omni_conversations_unlocked();

        let (contact, cib) = if let Some(existing_cib) = cibs
            .iter_mut()
            .find(|ci| ci.inbox_id == inbox.id && ci.source_id == clean_source)
        {
            if !clean_handle.is_empty() && existing_cib.handle.is_empty() {
                existing_cib.handle = clean_handle.to_string();
                existing_cib.updated_at = now.clone();
            }
            let cib_cloned = existing_cib.clone();
            let contact_cloned = if let Some(c) =
                contacts.iter_mut().find(|c| c.id == cib_cloned.contact_id)
            {
                let mut changed = false;
                if !clean_name.is_empty()
                    && (c.name.trim().is_empty() || c.name == clean_source)
                {
                    c.name = clean_name.to_string();
                    changed = true;
                }
                if !clean_phone.is_empty() && c.phone.trim().is_empty() {
                    c.phone = clean_phone.to_string();
                    changed = true;
                }
                if !clean_email.is_empty() && c.email.trim().is_empty() {
                    c.email = clean_email.to_string();
                    changed = true;
                }
                if !clean_avatar.is_empty() && c.avatar_url.trim().is_empty() {
                    c.avatar_url = clean_avatar.to_string();
                    changed = true;
                }
                if changed {
                    c.updated_at = now.clone();
                }
                c.clone()
            } else {
                let fallback_name = if !clean_name.is_empty() {
                    clean_name.to_string()
                } else if !clean_handle.is_empty() {
                    clean_handle.to_string()
                } else {
                    clean_source.to_string()
                };
                let c = OmniContact {
                    id: cib_cloned.contact_id.clone(),
                    name: fallback_name,
                    email: clean_email.to_string(),
                    phone: clean_phone.to_string(),
                    avatar_url: clean_avatar.to_string(),
                    company: String::new(),
                    tags: Vec::new(),
                    note: String::new(),
                    custom_attributes: HashMap::new(),
                    crm_status: "new".to_string(),
                    created_at: now.clone(),
                    updated_at: now.clone(),
                };
                contacts.push(c.clone());
                c
            };
            (contact_cloned, cib_cloned)
        } else {
            // 跨平台客户自动匹配（按手机号或邮箱自动绑定到既有自然人档案）
            let matched_contact_id = contacts
                .iter()
                .find(|c| {
                    (!clean_phone.is_empty()
                        && !c.phone.trim().is_empty()
                        && c.phone.trim() == clean_phone)
                        || (!clean_email.is_empty()
                            && !c.email.trim().is_empty()
                            && c.email.trim().eq_ignore_ascii_case(clean_email))
                })
                .map(|c| c.id.clone());

            let contact = if let Some(cid) = matched_contact_id {
                if let Some(c) = contacts.iter_mut().find(|c| c.id == cid) {
                    if !clean_name.is_empty() && c.name.trim().is_empty() {
                        c.name = clean_name.to_string();
                    }
                    if !clean_avatar.is_empty() && c.avatar_url.trim().is_empty() {
                        c.avatar_url = clean_avatar.to_string();
                    }
                    c.updated_at = now.clone();
                    c.clone()
                } else {
                    let c = OmniContact {
                        id: cid,
                        name: if !clean_name.is_empty() {
                            clean_name.to_string()
                        } else {
                            clean_source.to_string()
                        },
                        email: clean_email.to_string(),
                        phone: clean_phone.to_string(),
                        avatar_url: clean_avatar.to_string(),
                        company: String::new(),
                        tags: Vec::new(),
                        note: String::new(),
                        custom_attributes: HashMap::new(),
                        crm_status: "new".to_string(),
                        created_at: now.clone(),
                        updated_at: now.clone(),
                    };
                    contacts.push(c.clone());
                    c
                }
            } else {
                let fallback_name = if !clean_name.is_empty() {
                    clean_name.to_string()
                } else if !clean_handle.is_empty() {
                    clean_handle.to_string()
                } else {
                    clean_source.to_string()
                };
                let c = OmniContact {
                    id: format!("oc_{}", uuid::Uuid::new_v4().simple()),
                    name: fallback_name,
                    email: clean_email.to_string(),
                    phone: clean_phone.to_string(),
                    avatar_url: clean_avatar.to_string(),
                    company: String::new(),
                    tags: Vec::new(),
                    note: String::new(),
                    custom_attributes: HashMap::new(),
                    crm_status: "new".to_string(),
                    created_at: now.clone(),
                    updated_at: now.clone(),
                };
                contacts.push(c.clone());
                if contacts.len() > MAX_OMNI_CONTACTS {
                    contacts.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
                    contacts.truncate(MAX_OMNI_CONTACTS);
                }
                c
            };

            let cib = OmniContactInbox {
                id: format!("oci_{}", uuid::Uuid::new_v4().simple()),
                contact_id: contact.id.clone(),
                inbox_id: inbox.id.clone(),
                channel_type: inbox.channel_type,
                source_id: clean_source.to_string(),
                handle: clean_handle.to_string(),
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            cibs.push(cib.clone());
            (contact, cib)
        };

        let mut is_new_conv = false;
        let conv = if let Some(existing_conv) = convs
            .iter_mut()
            .find(|cv| cv.inbox_id == inbox.id && cv.contact_inbox_id == cib.id)
        {
            if existing_conv.status == "resolved" || existing_conv.status == "snoozed" {
                existing_conv.status = "open".to_string();
                existing_conv.snooze_until.clear();
            }
            existing_conv.updated_at = now.clone();
            existing_conv.clone()
        } else {
            is_new_conv = true;
            let cv = OmniConversation {
                id: format!("oconv_{}", uuid::Uuid::new_v4().simple()),
                inbox_id: inbox.id.clone(),
                channel_type: inbox.channel_type,
                contact_id: contact.id.clone(),
                contact_inbox_id: cib.id.clone(),
                source_id: clean_source.to_string(),
                status: "open".to_string(),
                priority: "none".to_string(),
                assignee: String::new(),
                labels: Vec::new(),
                unread_count: 0,
                snooze_until: String::new(),
                first_reply_at: String::new(),
                last_incoming_at: String::new(),
                last_message_at: now.clone(),
                last_message_preview: String::new(),
                last_ai_replied_at: 0,
                csat_rating: None,
                csat_feedback: String::new(),
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            convs.push(cv.clone());
            if convs.len() > MAX_OMNI_CONVERSATIONS {
                convs.sort_by(|a, b| b.last_message_at.cmp(&a.last_message_at));
                convs.truncate(MAX_OMNI_CONVERSATIONS);
            }
            cv
        };

        if let Ok(raw) = serde_json::to_string(&contacts) {
            self.set_meta_value(OMNI_CONTACTS_META_KEY, &raw)?;
        }
        if let Ok(raw) = serde_json::to_string(&cibs) {
            self.set_meta_value(OMNI_CONTACT_INBOXES_META_KEY, &raw)?;
        }
        if let Ok(raw) = serde_json::to_string(&convs) {
            self.set_meta_value(OMNI_CONVERSATIONS_META_KEY, &raw)?;
        }
        Ok((contact, cib, conv, is_new_conv))
    }

    /// 跨渠道联系人合并（Chatwoot Contact Merge）：将 `mergee_id` 的所有渠道身份（`ContactInbox`）、
    /// 历史会话、标签、自定义属性与备注合并入主联系人 `base_id`，随后删除重复联系人档案。
    pub fn merge_omni_contacts(&self, base_id: &str, mergee_id: &str) -> AppResult<OmniContact> {
        let base_id = base_id.trim();
        let mergee_id = mergee_id.trim();
        if base_id.is_empty() || mergee_id.is_empty() || base_id == mergee_id {
            return Err(crate::error::AppError::bad_request(
                "请选择两个不同的联系人执行合并",
            ));
        }
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut contacts = self.list_omni_contacts_unlocked();
        let Some(mergee) = contacts.iter().find(|c| c.id == mergee_id).cloned() else {
            return Err(crate::error::AppError::not_found("待合并的来源联系人不存在"));
        };
        let Some(base_pos) = contacts.iter().position(|c| c.id == base_id) else {
            return Err(crate::error::AppError::not_found("目标主联系人不存在"));
        };
        let now = now_str();
        {
            let base = &mut contacts[base_pos];
            if base.email.trim().is_empty() && !mergee.email.trim().is_empty() {
                base.email = mergee.email.clone();
            }
            if base.phone.trim().is_empty() && !mergee.phone.trim().is_empty() {
                base.phone = mergee.phone.clone();
            }
            if base.company.trim().is_empty() && !mergee.company.trim().is_empty() {
                base.company = mergee.company.clone();
            }
            if base.avatar_url.trim().is_empty() && !mergee.avatar_url.trim().is_empty() {
                base.avatar_url = mergee.avatar_url.clone();
            }
            for tag in mergee.tags {
                let t = tag.trim().to_string();
                if !t.is_empty() && !base.tags.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
                    base.tags.push(t);
                }
            }
            for (k, v) in mergee.custom_attributes {
                base.custom_attributes.entry(k).or_insert(v);
            }
            if !mergee.note.trim().is_empty() {
                if base.note.trim().is_empty() {
                    base.note = mergee.note.clone();
                } else if !base.note.contains(mergee.note.trim()) {
                    base.note = format!("{}\n[合并备注] {}", base.note.trim(), mergee.note.trim());
                }
            }
            // 正向保留更高 CRM 转化阶段
            let rank = |s: &str| match s {
                "converted" => 4,
                "replied" => 3,
                "contacted" => 2,
                "new" => 1,
                _ => 0,
            };
            if rank(&mergee.crm_status) > rank(&base.crm_status) {
                base.crm_status = mergee.crm_status.clone();
            }
            base.updated_at = now.clone();
        }
        let updated_base = contacts[base_pos].clone();
        contacts.retain(|c| c.id != mergee_id);

        let mut cibs = self.list_omni_contact_inboxes_unlocked();
        for ci in &mut cibs {
            if ci.contact_id == mergee_id {
                ci.contact_id = base_id.to_string();
                ci.updated_at = now.clone();
            }
        }
        let mut convs = self.list_omni_conversations_unlocked();
        for cv in &mut convs {
            if cv.contact_id == mergee_id {
                cv.contact_id = base_id.to_string();
                cv.updated_at = now.clone();
            }
        }

        if let Ok(raw) = serde_json::to_string(&contacts) {
            self.set_meta_value(OMNI_CONTACTS_META_KEY, &raw)?;
        }
        if let Ok(raw) = serde_json::to_string(&cibs) {
            self.set_meta_value(OMNI_CONTACT_INBOXES_META_KEY, &raw)?;
        }
        if let Ok(raw) = serde_json::to_string(&convs) {
            self.set_meta_value(OMNI_CONVERSATIONS_META_KEY, &raw)?;
        }
        Ok(updated_base)
    }

    // ---------- OmniMessages ----------

    pub fn list_omni_messages_for_conversation(
        &self,
        conversation_id: &str,
        limit: usize,
    ) -> AppResult<Vec<OmniMessage>> {
        let _guard = Self::omni_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let want = conversation_id.trim();
        let mut out: Vec<OmniMessage> = self
            .list_omni_messages_unlocked()
            .into_iter()
            .filter(|m| m.conversation_id == want)
            .collect();
        let cap = limit.clamp(1, 500);
        if out.len() > cap {
            let start = out.len() - cap;
            out = out.split_off(start);
        }
        Ok(out)
    }

    #[cfg(test)]
    pub fn list_all_omni_messages(&self) -> AppResult<Vec<OmniMessage>> {
        let _guard = Self::omni_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(self.list_omni_messages_unlocked())
    }

    /// 原子追加一条全渠道消息（内置基于 `(inbox_id, external_msg_id)` 的幂等去重，防止平台 Webhook 重试产生重复消息）。
    /// 返回 `Ok(true)` 表示新消息已写入，`Ok(false)` 表示命中幂等去重已跳过。
    pub fn append_omni_message(&self, msg: &OmniMessage) -> AppResult<bool> {
        let _guard = Self::omni_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_omni_messages_unlocked();
        let ext_id = msg.external_msg_id.trim();
        if !ext_id.is_empty()
            && list
                .iter()
                .any(|m| m.inbox_id == msg.inbox_id && m.external_msg_id == ext_id)
        {
            return Ok(false);
        }
        list.push(msg.clone());
        if list.len() > MAX_OMNI_MESSAGES {
            let drop_n = list.len() - MAX_OMNI_MESSAGES;
            list.drain(0..drop_n);
        }
        let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
        self.set_meta_value(OMNI_MESSAGES_META_KEY, &raw)?;
        Ok(true)
    }

    /// 查找指定全渠道会话内的单条消息（用于失败出站消息一键原位重试）。
    pub fn get_omni_message_in_conversation(
        &self,
        conversation_id: &str,
        message_id: &str,
    ) -> AppResult<Option<OmniMessage>> {
        let _guard = Self::omni_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cid = conversation_id.trim();
        let mid = message_id.trim();
        Ok(self
            .list_omni_messages_unlocked()
            .into_iter()
            .find(|m| m.conversation_id == cid && m.id == mid))
    }

    /// 原位更新指定全渠道消息的投递状态、外部平台消息 ID 与错误信息（不产生重复气泡）。
    pub fn update_omni_message_delivery(
        &self,
        conversation_id: &str,
        message_id: &str,
        delivery_status: &str,
        external_msg_id: &str,
        error_message: &str,
    ) -> AppResult<Option<OmniMessage>> {
        let _guard = Self::omni_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cid = conversation_id.trim();
        let mid = message_id.trim();
        let mut list = self.list_omni_messages_unlocked();
        let Some(pos) = list
            .iter()
            .position(|m| m.conversation_id == cid && m.id == mid)
        else {
            return Ok(None);
        };
        list[pos].delivery_status = delivery_status.to_string();
        if !external_msg_id.trim().is_empty() {
            list[pos].external_msg_id = external_msg_id.trim().to_string();
        }
        list[pos].error_message = error_message.chars().take(400).collect();
        let updated = list[pos].clone();
        let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
        self.set_meta_value(OMNI_MESSAGES_META_KEY, &raw)?;
        Ok(Some(updated))
    }

    /// 到期自动唤醒延后（`snoozed`）会话，返回被自动重开的会话 `(inbox_id, conversation_id)` 列表。
    pub fn reopen_due_snoozed_omni_conversations(&self) -> Vec<(String, String)> {
        let now_minute = Local::now().format("%Y-%m-%d %H:%M").to_string();
        let now_full = now_str();
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut convs = self.list_omni_conversations_unlocked();
        let mut reopened = Vec::new();
        for c in &mut convs {
            if c.status == "snoozed"
                && !c.snooze_until.trim().is_empty()
                && c.snooze_until.trim() <= now_minute.as_str()
            {
                c.status = "open".to_string();
                c.snooze_until.clear();
                c.updated_at = now_full.clone();
                reopened.push((c.inbox_id.clone(), c.id.clone()));
            }
        }
        if !reopened.is_empty() {
            if let Ok(raw) = serde_json::to_string(&convs) {
                let _ = self.set_meta_value(OMNI_CONVERSATIONS_META_KEY, &raw);
            }
        }
        reopened
    }

    /// 删除单条全渠道会话并级联清理其名下全部消息记录。
    pub fn delete_omni_conversation(&self, id: &str) -> AppResult<bool> {
        let want = id.trim();
        if want.is_empty() {
            return Ok(false);
        }
        let removed = {
            let _guard = Self::omni_crm_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut convs = self.list_omni_conversations_unlocked();
            let before = convs.len();
            convs.retain(|c| c.id != want);
            if convs.len() != before {
                let raw = serde_json::to_string(&convs).unwrap_or_else(|_| "[]".to_string());
                self.set_meta_value(OMNI_CONVERSATIONS_META_KEY, &raw)?;
                true
            } else {
                false
            }
        };
        if removed {
            let _mguard = Self::omni_messages_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut msgs = self.list_omni_messages_unlocked();
            let before = msgs.len();
            msgs.retain(|m| m.conversation_id != want);
            if msgs.len() != before {
                if let Ok(raw) = serde_json::to_string(&msgs) {
                    let _ = self.set_meta_value(OMNI_MESSAGES_META_KEY, &raw);
                }
            }
        }
        Ok(removed)
    }

    /// 删除指定全渠道统一联系人，并级联清理其关联的跨渠道身份映射、历史会话与消息记录。
    pub fn delete_omni_contact(&self, id: &str) -> AppResult<bool> {
        let want = id.trim();
        if want.is_empty() {
            return Ok(false);
        }
        let (removed, dropped_conv_ids): (bool, HashSet<String>) = {
            let _guard = Self::omni_crm_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut contacts = self.list_omni_contacts_unlocked();
            let before = contacts.len();
            contacts.retain(|c| c.id != want);
            if contacts.len() == before {
                (false, HashSet::new())
            } else {
                let raw = serde_json::to_string(&contacts).unwrap_or_else(|_| "[]".to_string());
                self.set_meta_value(OMNI_CONTACTS_META_KEY, &raw)?;

                let mut cibs = self.list_omni_contact_inboxes_unlocked();
                cibs.retain(|ci| ci.contact_id != want);
                if let Ok(raw_ci) = serde_json::to_string(&cibs) {
                    let _ = self.set_meta_value(OMNI_CONTACT_INBOXES_META_KEY, &raw_ci);
                }

                let mut convs = self.list_omni_conversations_unlocked();
                let mut dropped = HashSet::new();
                convs.retain(|c| {
                    if c.contact_id == want {
                        dropped.insert(c.id.clone());
                        false
                    } else {
                        true
                    }
                });
                if let Ok(raw_cv) = serde_json::to_string(&convs) {
                    let _ = self.set_meta_value(OMNI_CONVERSATIONS_META_KEY, &raw_cv);
                }
                (true, dropped)
            }
        };
        if removed && !dropped_conv_ids.is_empty() {
            let _mguard = Self::omni_messages_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut msgs = self.list_omni_messages_unlocked();
            let before = msgs.len();
            msgs.retain(|m| !dropped_conv_ids.contains(&m.conversation_id));
            if msgs.len() != before {
                if let Ok(raw) = serde_json::to_string(&msgs) {
                    let _ = self.set_meta_value(OMNI_MESSAGES_META_KEY, &raw);
                }
            }
        }
        Ok(removed)
    }

    // ---------- OmniMacros (Chatwoot Macros) ----------

    pub fn list_omni_macros(&self) -> AppResult<Vec<OmniMacro>> {
        let _guard = Self::omni_macros_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(raw) = self.get_meta_value(OMNI_MACROS_META_KEY)? else {
            return Ok(Vec::new());
        };
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub fn upsert_omni_macro(&self, item: &OmniMacro) -> AppResult<()> {
        let _guard = Self::omni_macros_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<OmniMacro> = self
            .get_meta_value(OMNI_MACROS_META_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if let Some(pos) = list.iter().position(|x| x.id == item.id) {
            list[pos] = item.clone();
        } else {
            list.push(item.clone());
            if list.len() > MAX_OMNI_MACROS {
                list.truncate(MAX_OMNI_MACROS);
            }
        }
        let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
        self.set_meta_value(OMNI_MACROS_META_KEY, &raw)
    }

    pub fn delete_omni_macro(&self, id: &str) -> AppResult<bool> {
        let _guard = Self::omni_macros_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<OmniMacro> = self
            .get_meta_value(OMNI_MACROS_META_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let before = list.len();
        list.retain(|x| x.id != id.trim());
        if list.len() != before {
            let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            self.set_meta_value(OMNI_MACROS_META_KEY, &raw)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    // ---------- Backup / Restore / Migration Merge Helpers ----------

    pub fn merge_omni_contacts_batch(&self, incoming: Vec<OmniContact>) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_omni_contacts_unlocked();
        let mut seen: HashSet<String> = list.iter().map(|c| c.id.clone()).collect();
        let mut added = 0usize;
        for c in incoming {
            if c.id.trim().is_empty() || !seen.insert(c.id.clone()) {
                continue;
            }
            list.push(c);
            added += 1;
        }
        if added > 0 {
            if list.len() > MAX_OMNI_CONTACTS {
                list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
                list.truncate(MAX_OMNI_CONTACTS);
            }
            let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            self.set_meta_value(OMNI_CONTACTS_META_KEY, &raw)?;
        }
        Ok(added)
    }

    pub fn merge_omni_contact_inboxes_batch(
        &self,
        incoming: Vec<OmniContactInbox>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_omni_contact_inboxes_unlocked();
        let mut seen_pair: HashSet<(String, String)> = list
            .iter()
            .map(|ci| (ci.inbox_id.clone(), ci.source_id.clone()))
            .collect();
        let mut added = 0usize;
        for ci in incoming {
            if ci.id.trim().is_empty()
                || ci.inbox_id.trim().is_empty()
                || ci.source_id.trim().is_empty()
            {
                continue;
            }
            if !seen_pair.insert((ci.inbox_id.clone(), ci.source_id.clone())) {
                continue;
            }
            list.push(ci);
            added += 1;
        }
        if added > 0 {
            let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            self.set_meta_value(OMNI_CONTACT_INBOXES_META_KEY, &raw)?;
        }
        Ok(added)
    }

    pub fn merge_omni_conversations_batch(
        &self,
        incoming: Vec<OmniConversation>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::omni_crm_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_omni_conversations_unlocked();
        let mut seen: HashSet<String> = list.iter().map(|c| c.id.clone()).collect();
        let mut added = 0usize;
        for c in incoming {
            if c.id.trim().is_empty() || c.inbox_id.trim().is_empty() || !seen.insert(c.id.clone())
            {
                continue;
            }
            list.push(c);
            added += 1;
        }
        if added > 0 {
            if list.len() > MAX_OMNI_CONVERSATIONS {
                list.sort_by(|a, b| b.last_message_at.cmp(&a.last_message_at));
                list.truncate(MAX_OMNI_CONVERSATIONS);
            }
            let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            self.set_meta_value(OMNI_CONVERSATIONS_META_KEY, &raw)?;
        }
        Ok(added)
    }

    pub fn merge_omni_messages_batch(&self, incoming: Vec<OmniMessage>) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::omni_messages_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list = self.list_omni_messages_unlocked();
        let mut seen_ids: HashSet<String> = list.iter().map(|m| m.id.clone()).collect();
        let mut added = 0usize;
        for m in incoming {
            if m.id.trim().is_empty()
                || m.conversation_id.trim().is_empty()
                || !seen_ids.insert(m.id.clone())
            {
                continue;
            }
            list.push(m);
            added += 1;
        }
        if added > 0 {
            list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            if list.len() > MAX_OMNI_MESSAGES {
                let drop_n = list.len() - MAX_OMNI_MESSAGES;
                list.drain(0..drop_n);
            }
            let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            self.set_meta_value(OMNI_MESSAGES_META_KEY, &raw)?;
        }
        Ok(added)
    }

    pub fn merge_omni_macros_batch(&self, incoming: Vec<OmniMacro>) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::omni_macros_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<OmniMacro> = self
            .get_meta_value(OMNI_MACROS_META_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut seen: HashSet<String> = list.iter().map(|m| m.id.clone()).collect();
        let mut added = 0usize;
        for m in incoming {
            if m.id.trim().is_empty() || m.name.trim().is_empty() || !seen.insert(m.id.clone()) {
                continue;
            }
            if list.len() < MAX_OMNI_MACROS {
                list.push(m);
                added += 1;
            }
        }
        if added > 0 {
            let raw = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            self.set_meta_value(OMNI_MACROS_META_KEY, &raw)?;
        }
        Ok(added)
    }

    // ---------- PhoneResolve Structured Results ----------

    pub(crate) fn phone_resolve_results_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    /// 读取指定「手机号转 TG UID」任务的结构化查询结果列表。
    pub fn list_phone_resolve_results(
        &self,
        task_id: &str,
    ) -> AppResult<Vec<crate::models::PhoneResolveResultRecord>> {
        let want = task_id.trim();
        if want.is_empty() {
            return Ok(Vec::new());
        }
        let _guard = Self::phone_resolve_results_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let map: HashMap<String, Vec<crate::models::PhoneResolveResultRecord>> = self
            .get_meta_value(PHONE_RESOLVE_RESULTS_META_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Ok(map.get(want).cloned().unwrap_or_default())
    }

    /// 原子追加（按手机号幂等更新）某「手机号转 TG UID」任务的查询结果并限制最多保留最近 30 个任务。
    pub fn append_phone_resolve_results(
        &self,
        task_id: &str,
        rows: &[crate::models::PhoneResolveResultRecord],
    ) -> AppResult<()> {
        let tid = task_id.trim();
        if tid.is_empty() || rows.is_empty() {
            return Ok(());
        }
        let _guard = Self::phone_resolve_results_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map: HashMap<String, Vec<crate::models::PhoneResolveResultRecord>> = self
            .get_meta_value(PHONE_RESOLVE_RESULTS_META_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let entry = map.entry(tid.to_string()).or_default();
        for row in rows {
            if let Some(pos) = entry.iter().position(|x| x.phone == row.phone) {
                entry[pos] = row.clone();
            } else if entry.len() < MAX_PHONE_RESOLVE_ROWS_PER_TASK {
                entry.push(row.clone());
            }
        }
        if map.len() > MAX_PHONE_RESOLVE_TASKS {
            let mut keys: Vec<(String, String)> = map
                .iter()
                .map(|(k, v)| {
                    let latest = v
                        .iter()
                        .map(|r| r.resolved_at.as_str())
                        .max()
                        .unwrap_or("")
                        .to_string();
                    (k.clone(), latest)
                })
                .collect();
            keys.sort_by(|a, b| b.1.cmp(&a.1));
            let keep: HashSet<String> = keys
                .into_iter()
                .take(MAX_PHONE_RESOLVE_TASKS)
                .map(|(k, _)| k)
                .collect();
            map.retain(|k, _| k == tid || keep.contains(k));
        }
        let raw = serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string());
        self.set_meta_value(PHONE_RESOLVE_RESULTS_META_KEY, &raw)
    }

    /// 读取全部「手机号转 TG UID」任务的结构化查询结果映射（供离线预检跨任务去重与全量备份导出使用）。
    pub fn list_all_phone_resolve_results(
        &self,
    ) -> AppResult<HashMap<String, Vec<crate::models::PhoneResolveResultRecord>>> {
        let _guard = Self::phone_resolve_results_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let map: HashMap<String, Vec<crate::models::PhoneResolveResultRecord>> = self
            .get_meta_value(PHONE_RESOLVE_RESULTS_META_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Ok(map)
    }

    /// 合并导入外部「手机号转 TG UID」结果映射（供备份恢复与 SQLite→MySQL 迁移调用，按 task_id + phone 幂等去重）。
    pub fn merge_phone_resolve_results_map(
        &self,
        incoming: HashMap<String, Vec<crate::models::PhoneResolveResultRecord>>,
    ) -> AppResult<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        let _guard = Self::phone_resolve_results_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map: HashMap<String, Vec<crate::models::PhoneResolveResultRecord>> = self
            .get_meta_value(PHONE_RESOLVE_RESULTS_META_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut added = 0usize;
        for (tid, rows) in incoming {
            let clean_tid = tid.trim();
            if clean_tid.is_empty() || rows.is_empty() {
                continue;
            }
            let entry = map.entry(clean_tid.to_string()).or_default();
            for row in rows {
                if row.phone.trim().is_empty() {
                    continue;
                }
                if entry.iter().any(|x| x.phone == row.phone) {
                    continue;
                }
                if entry.len() < MAX_PHONE_RESOLVE_ROWS_PER_TASK {
                    entry.push(row);
                    added += 1;
                }
            }
        }
        if map.len() > MAX_PHONE_RESOLVE_TASKS {
            let mut keys: Vec<(String, String)> = map
                .iter()
                .map(|(k, v)| {
                    let latest = v
                        .iter()
                        .map(|r| r.resolved_at.as_str())
                        .max()
                        .unwrap_or("")
                        .to_string();
                    (k.clone(), latest)
                })
                .collect();
            keys.sort_by(|a, b| b.1.cmp(&a.1));
            let keep: HashSet<String> = keys
                .into_iter()
                .take(MAX_PHONE_RESOLVE_TASKS)
                .map(|(k, _)| k)
                .collect();
            map.retain(|k, _| keep.contains(k));
        }
        if added > 0 {
            let raw = serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string());
            self.set_meta_value(PHONE_RESOLVE_RESULTS_META_KEY, &raw)?;
        }
        Ok(added)
    }

    /// 删除指定任务关联的「手机号转 TG UID」结构化结果（防止删除任务后孤儿记录污染离线预检和占用配额）。
    pub fn delete_phone_resolve_results(&self, task_id: &str) -> AppResult<()> {
        let tid = task_id.trim();
        if tid.is_empty() {
            return Ok(());
        }
        let _guard = Self::phone_resolve_results_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map: HashMap<String, Vec<crate::models::PhoneResolveResultRecord>> = self
            .get_meta_value(PHONE_RESOLVE_RESULTS_META_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if map.remove(tid).is_some() {
            let raw = serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string());
            self.set_meta_value(PHONE_RESOLVE_RESULTS_META_KEY, &raw)?;
        }
        Ok(())
    }

    /// 批量清理多个已删除任务关联的「手机号转 TG UID」结构化结果（供一键清理已完成任务级联调用）。
    pub fn delete_phone_resolve_results_batch(&self, task_ids: &[String]) -> AppResult<usize> {
        if task_ids.is_empty() {
            return Ok(0);
        }
        let _guard = Self::phone_resolve_results_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map: HashMap<String, Vec<crate::models::PhoneResolveResultRecord>> = self
            .get_meta_value(PHONE_RESOLVE_RESULTS_META_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut removed = 0usize;
        for tid in task_ids {
            let clean = tid.trim();
            if !clean.is_empty() && map.remove(clean).is_some() {
                removed += 1;
            }
        }
        if removed > 0 {
            let raw = serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string());
            self.set_meta_value(PHONE_RESOLVE_RESULTS_META_KEY, &raw)?;
        }
        Ok(removed)
    }
}
