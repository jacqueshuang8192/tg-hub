//! 前后端共享领域数据模型（账号、代理、群组、任务、日志、模板、定时计划与防重记录）。
//!
//! 所有结构体均实现 `Serialize` / `Deserialize`，与前端 `web/src/api/types.ts` 保持字段契约一致，
//! 同时支撑 SQLite 与 MySQL 双引擎的 JSON 列序列化存取。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProxyType {
    #[default]
    Socks5,
    Http,
}

#[allow(dead_code)]
impl ProxyType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Socks5 => "socks5",
            Self::Http => "http",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyConfig {
    pub proxy_type: ProxyType,
    pub addr: String,
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionMode {
    #[default]
    Global,
    Direct,
    Proxy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountConnection {
    #[serde(default)]
    pub mode: ConnectionMode,
    #[serde(default)]
    pub proxy_type: ProxyType,
    #[serde(default)]
    pub addr: String,
    #[serde(default = "default_proxy_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub password_required: bool,
}

fn default_proxy_port() -> u16 {
    1080
}

impl Default for AccountConnection {
    fn default() -> Self {
        Self {
            mode: ConnectionMode::Global,
            proxy_type: ProxyType::Socks5,
            addr: String::new(),
            port: 1080,
            username: String::new(),
            password: String::new(),
            password_required: false,
        }
    }
}

#[allow(dead_code)]
impl AccountConnection {
    pub fn label(&self) -> String {
        match self.mode {
            ConnectionMode::Global => "跟随全局".to_string(),
            ConnectionMode::Direct => "直连".to_string(),
            ConnectionMode::Proxy => {
                if self.addr.trim().is_empty() || self.port == 0 {
                    return "连接配置无效".to_string();
                }
                let scheme = match self.proxy_type {
                    ProxyType::Socks5 => "SOCKS5",
                    ProxyType::Http => "HTTP",
                };
                let mut s = format!("{scheme} · {}:{}", self.addr.trim(), self.port);
                if self.password_required && self.password.is_empty() {
                    s.push_str("（待填写密码）");
                }
                s
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountRecord {
    pub id: String,
    pub session_path: String,
    pub json_path: String,
    pub phone: String,
    pub fingerprint: String,
    pub name: String,
    pub username: String,
    pub status: String,
    pub about: Option<String>,
    pub restriction_status: String,
    pub restriction_checked_at: String,
    pub restriction_note: String,
    pub restriction_raw: String,
    /// 从 `@SpamBot` 回复原文解析出的临时解限本地时间（`YYYY-MM-DD HH:MM`，无或永久受限时为空）
    #[serde(default)]
    pub restriction_until: String,
    pub connection: AccountConnection,
    pub remark: String,
    /// 账号多分组标签（用于跨模块按分组快速筛选、全选与健康度统计）
    #[serde(default)]
    pub tags: Vec<String>,
    pub is_master: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl AccountRecord {
    pub fn display_label(&self) -> String {
        if self.remark.trim().is_empty() {
            self.phone.clone()
        } else {
            format!("{} 【{}】", self.phone, self.remark.trim())
        }
    }
}

/// 将 64 位 Telegram `access_hash`（`Option<i64>`）在 JSON 边界统一序列化为十进制字符串，
/// 彻底规避 JavaScript IEEE-754 超过 `Number.MAX_SAFE_INTEGER`（2^53-1）时的低位精度丢失与 422 溢出；
/// 反序列化同时兼容字符串、整数与 `null`，无缝兼容历史数据库快照、旧备份及外部 API 调用方。
pub(crate) mod opt_i64_as_string {
    use serde::{Deserializer, Serializer, de};
    use std::fmt;

    pub fn serialize<S>(val: &Option<i64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match val {
            Some(v) => serializer.serialize_some(&v.to_string()),
            None => serializer.serialize_none(),
        }
    }

    struct OptI64Visitor;

    impl<'de> de::Visitor<'de> for OptI64Visitor {
        type Value = Option<i64>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a 64-bit signed integer, decimal string, or null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_any(OptI64Visitor)
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v))
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            i64::try_from(v)
                .map(Some)
                .map_err(|_| E::custom(format!("i64 out of range: {v}")))
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            trimmed
                .parse::<i64>()
                .map(Some)
                .map_err(|_| E::custom(format!("invalid i64 string: {trimmed}")))
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_option(OptI64Visitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinedGroupInfo {
    pub id: i64,
    #[serde(default, with = "opt_i64_as_string")]
    pub access_hash: Option<i64>,
    /// "channel" | "chat"
    pub peer_kind: String,
    pub title: String,
    pub username: String,
    pub link: String,
    /// "频道" | "群组（超级群）" | "群组（普通群）"
    pub group_type: String,
    pub participants_count: Option<i32>,
    /// "群主" | "管理员" | "成员"
    pub role: String,
    pub archived: bool,
    pub is_creator: bool,
    pub is_broadcast: bool,
    pub can_post: bool,
}

/// 群组资产库持久化人工标注（跨号共享的业务标签与运营备注，存于双引擎 `settings` 元数据）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupAnnotation {
    pub group_id: i64,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub note: String,
    pub updated_at: String,
}

/// 群组资产库中覆盖某群组的单个账号条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupCoverageAccount {
    pub account_id: String,
    pub account_label: String,
    pub phone: String,
    pub status: String,
    pub can_post: bool,
    pub is_creator: bool,
    #[serde(default, with = "opt_i64_as_string")]
    pub access_hash: Option<i64>,
}

/// 跨账号聚合的群组资产库条目（覆盖号数、发言权限、历史发送成功率、标签与备注）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupDirectoryEntry {
    pub group_id: i64,
    pub peer_kind: String,
    pub title: String,
    pub username: String,
    pub link: String,
    pub group_type: String,
    pub participants_count: Option<i32>,
    pub is_broadcast: bool,
    pub can_post_any: bool,
    pub covered_accounts: Vec<GroupCoverageAccount>,
    pub sent_ok: usize,
    pub sent_fail: usize,
    pub success_rate_pct: Option<f64>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupTargetKind {
    Public,
    Invite,
    Folder,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupTarget {
    pub kind: GroupTargetKind,
    pub value: String,
    pub link: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsernameRule {
    pub prefix: String,
    pub length: usize,
    /// "digits" | "alnum"
    pub suffix_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfilePlan {
    pub first_name: Option<String>,
    #[serde(default)]
    pub last_name: String,
    pub about: Option<String>,
    /// Optional uploaded avatar file path under DATA_DIR/uploads
    pub avatar_path: Option<String>,
    /// Map of account_id -> target username
    #[serde(default)]
    pub usernames: std::collections::HashMap<String, String>,
    /// Optional multi-line name pool ("First" or "First | Last") for per-account variety
    #[serde(default)]
    pub first_names: Vec<String>,
    /// Optional multi-line bio pool (also supports Spintax) for per-account variety
    #[serde(default)]
    pub abouts: Vec<String>,
    /// Optional multi-avatar pool for per-account variety
    #[serde(default)]
    pub avatar_paths: Vec<String>,
    /// Pick randomly from pools instead of round-robin
    #[serde(default)]
    pub randomize_order: bool,
    /// 上传新头像前（或单独执行）清理账号历史旧头像，防止二手号/回收号历史头像穿帮
    #[serde(default)]
    pub clear_old_avatars: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BroadcastTarget {
    pub account_id: String,
    pub account_label: String,
    pub group_id: i64,
    pub group_title: String,
    pub group_type: String,
    #[serde(default, with = "opt_i64_as_string")]
    pub access_hash: Option<i64>,
    pub peer_kind: String,
    /// 可选论坛超级群子话题 ID（`top_msg_id` / `reply_to`）
    #[serde(default)]
    pub topic_id: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BroadcastContent {
    /// "text" | "photo" | "document" | "forward"
    pub kind: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub image_path: Option<String>,
    /// Optional pool of multiple image paths for rotation/randomization
    #[serde(default)]
    pub image_paths: Vec<String>,
    /// Optional uploaded video / PDF / document file path under DATA_DIR/uploads
    #[serde(default)]
    pub file_path: Option<String>,
    /// Optional original filename for uploaded document/video
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub link: String,
    /// "plain" | "markdown" | "html"
    #[serde(default = "default_parse_mode")]
    pub parse_mode: String,
    /// Forward without attribution header (copy-forward)
    #[serde(default)]
    pub drop_author: bool,
    /// Disable URL webpage card preview when sending text messages
    #[serde(default)]
    pub no_webpage: bool,
    /// Send silently without notification sound
    #[serde(default)]
    pub silent: bool,
}

fn default_parse_mode() -> String {
    "plain".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectRecipient {
    pub user_id: i64,
    #[serde(default, with = "opt_i64_as_string")]
    pub access_hash: Option<i64>,
    pub name: String,
    pub username: String,
    #[serde(default)]
    pub min: bool,
    /// 来源群组标题（用于 `{{group_title}}` 个性化话术变量）
    #[serde(default)]
    pub source_group_title: String,
    /// 命中的触发关键词（用于 `{{keyword}}` 个性化话术变量）
    #[serde(default)]
    pub matched_keyword: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchOptions {
    /// None = all readable history + live poll, Some(1000) = recent 1000 + live poll, Some(0) = new messages only
    pub history_limit: Option<i32>,
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Negative keywords: skip message if any exclude keyword matches
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    /// "contains" | "regex"
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
}

fn default_match_mode() -> String {
    "contains".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    LoginCheck,
    RestrictionCheck,
    UsernameCheck,
    ProfileEdit,
    JoinGroups,
    LeaveGroups,
    MuteArchive,
    Broadcast,
    DirectBatch,
    DirectWatch,
    DirectKeyword,
    /// 导入指定 `@username` / `user_id` 名单定向私发
    DirectList,
    /// 私聊关键词自动回复后台监听任务
    AutoReply,
    /// 自动化养号保活任务（阅览频道、随机点赞与收藏夹互动）
    Warmup,
    /// 代理资产池巡检与坏代理自动故障切换
    ProxyCheck,
    /// 批量账号安全加固（隐私保护 / 踢出旧设备 / 2FA 云密码）
    SecurityHarden,
    /// 频道 / 群组 7×24 实时监听搬运与 AI 洗稿转发
    ChannelRelay,
    /// 批量拉人进群（多号轮询 + 日配额护栏）
    InviteGroup,
    /// 定向频道帖子氛围组与互动增温（浏览 / 表情 / 投票 / 讨论区评论）
    PostEngage,
    /// 受限账号向 `@SpamBot` 一键自动申诉解封
    SpamAppeal,
    /// 回收账号批量清理私聊/机器人/已注销对话
    CleanDialogs,
    /// 批量同步账号已加群/频道缓存（供定时刷新群组资产库）
    SyncGroups,
}

impl TaskKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LoginCheck => "login_check",
            Self::RestrictionCheck => "restriction_check",
            Self::UsernameCheck => "username_check",
            Self::ProfileEdit => "profile_edit",
            Self::JoinGroups => "join_groups",
            Self::LeaveGroups => "leave_groups",
            Self::MuteArchive => "mute_archive",
            Self::Broadcast => "broadcast",
            Self::DirectBatch => "direct_batch",
            Self::DirectWatch => "direct_watch",
            Self::DirectKeyword => "direct_keyword",
            Self::DirectList => "direct_list",
            Self::AutoReply => "auto_reply",
            Self::Warmup => "warmup",
            Self::ProxyCheck => "proxy_check",
            Self::SecurityHarden => "security_harden",
            Self::ChannelRelay => "channel_relay",
            Self::InviteGroup => "invite_group",
            Self::PostEngage => "post_engage",
            Self::SpamAppeal => "spam_appeal",
            Self::CleanDialogs => "clean_dialogs",
            Self::SyncGroups => "sync_groups",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "login_check" => Some(Self::LoginCheck),
            "restriction_check" => Some(Self::RestrictionCheck),
            "username_check" => Some(Self::UsernameCheck),
            "profile_edit" => Some(Self::ProfileEdit),
            "join_groups" => Some(Self::JoinGroups),
            "leave_groups" => Some(Self::LeaveGroups),
            "mute_archive" => Some(Self::MuteArchive),
            "broadcast" => Some(Self::Broadcast),
            "direct_batch" => Some(Self::DirectBatch),
            "direct_watch" => Some(Self::DirectWatch),
            "direct_keyword" => Some(Self::DirectKeyword),
            "direct_list" => Some(Self::DirectList),
            "auto_reply" => Some(Self::AutoReply),
            "warmup" => Some(Self::Warmup),
            "proxy_check" => Some(Self::ProxyCheck),
            "security_harden" => Some(Self::SecurityHarden),
            "channel_relay" => Some(Self::ChannelRelay),
            "invite_group" => Some(Self::InviteGroup),
            "post_engage" => Some(Self::PostEngage),
            "spam_appeal" => Some(Self::SpamAppeal),
            "clean_dialogs" => Some(Self::CleanDialogs),
            "sync_groups" => Some(Self::SyncGroups),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::LoginCheck => "登录检测",
            Self::RestrictionCheck => "双向检测",
            Self::UsernameCheck => "用户名检测",
            Self::ProfileEdit => "批量修改资料",
            Self::JoinGroups => "批量加群",
            Self::LeaveGroups => "批量退群",
            Self::MuteArchive => "静音归档",
            Self::Broadcast => "批量群发",
            Self::DirectBatch => "批量单发",
            Self::DirectWatch => "检测私发",
            Self::DirectKeyword => "关键词检测",
            Self::DirectList => "名单私发",
            Self::AutoReply => "私聊自动回复",
            Self::Warmup => "自动养号",
            Self::ProxyCheck => "代理池巡检",
            Self::SecurityHarden => "批量安全加固",
            Self::ChannelRelay => "频道实时搬运",
            Self::InviteGroup => "批量拉人进群",
            Self::PostEngage => "定向帖子互动",
            Self::SpamAppeal => "SpamBot申诉",
            Self::CleanDialogs => "清理历史会话",
            Self::SyncGroups => "同步群缓存",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub name: String,
    pub kind: TaskKind,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub hold_until: f64,
    pub summary: String,
    pub countdown: String,
    pub total: usize,
    pub processed: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
    pub config: serde_json::Value,
    #[serde(default)]
    pub stats: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskItemRecord {
    pub task_id: String,
    pub item_key: String,
    pub seq: i64,
    pub account_label: String,
    pub target_label: String,
    pub state: String,
    pub note: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: String,
    pub time: String,
    pub phone: String,
    pub op: String,
    pub state: String,
    pub note: String,
    /// 可选操作人用户名（用于多角色团队操作审计）
    #[serde(default)]
    pub operator: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    /// "direct" | "proxy"
    #[serde(default = "default_global_proxy_mode")]
    pub proxy_mode: String,
    #[serde(default)]
    pub proxy_type: ProxyType,
    #[serde(default = "default_proxy_host")]
    pub proxy_host: String,
    #[serde(default = "default_proxy_port")]
    pub proxy_port: u16,
    #[serde(default)]
    pub proxy_user: String,
    #[serde(default)]
    pub proxy_pass: String,
    #[serde(default = "default_true")]
    pub save_proxy_password: bool,
    #[serde(default = "default_account_interval")]
    pub account_interval: u64,
    #[serde(default = "default_group_interval")]
    pub group_interval: u64,
    #[serde(default)]
    pub group_interval_max: Option<u64>,
    #[serde(default = "default_send_interval")]
    pub send_interval: u64,
    #[serde(default)]
    pub send_interval_max: Option<u64>,
    #[serde(default = "default_send_rounds")]
    pub send_rounds: u32,
    #[serde(default = "default_round_interval")]
    pub round_interval: u64,
    #[serde(default)]
    pub broadcast_auto_leave: bool,
    #[serde(default)]
    pub username_prefix: String,
    #[serde(default = "default_username_len")]
    pub username_length: usize,
    #[serde(default = "default_suffix_mode")]
    pub username_suffix: String,
    #[serde(default)]
    pub archive_exclusions: Vec<String>,
    // Alert notifications (Webhook / Feishu / DingTalk / WeCom / Telegram Bot)
    #[serde(default)]
    pub notify_enabled: bool,
    #[serde(default)]
    pub notify_webhook_url: String,
    #[serde(default)]
    pub notify_tg_bot_token: String,
    #[serde(default)]
    pub notify_tg_chat_id: String,
    #[serde(default = "default_notify_events")]
    pub notify_events: Vec<String>,
    // Media cache retention policy
    #[serde(default = "default_cache_max_mb")]
    pub media_cache_max_mb: u64,
    #[serde(default = "default_cache_max_days")]
    pub media_cache_max_days: u64,
    // 7x24 resident task auto-resume & scheduled local rolling backup
    #[serde(default = "default_true")]
    pub auto_resume_resident_tasks: bool,
    #[serde(default)]
    pub auto_backup_enabled: bool,
    #[serde(default = "default_backup_time")]
    pub auto_backup_time: String,
    #[serde(default = "default_backup_keep")]
    pub auto_backup_keep: usize,
    // Optional translation engine for multilingual support inbox (OpenAI-compatible / DeepL)
    #[serde(default)]
    pub translate_enabled: bool,
    #[serde(default = "default_translate_provider")]
    pub translate_provider: String,
    #[serde(default = "default_translate_api_url")]
    pub translate_api_url: String,
    #[serde(default)]
    pub translate_api_key: String,
    #[serde(default = "default_translate_model")]
    pub translate_model: String,
    #[serde(default = "default_translate_target")]
    pub translate_default_target: String,
    // Global per-account daily safety quota guardrails & new-account protection ramp
    /// 全局单号每日私信上限（0 表示不限；任务级上限与全局上限同时设置时取较严格值）
    #[serde(default)]
    pub global_daily_direct_limit: usize,
    /// 全局单号每日群发上限（0 表示不限）
    #[serde(default)]
    pub global_daily_broadcast_limit: usize,
    /// 全局单号每日加群上限（0 表示不限）
    #[serde(default)]
    pub global_daily_join_limit: usize,
    /// 全局单号每日拉人进群上限（0 表示不限）
    #[serde(default)]
    pub global_daily_invite_limit: usize,
    /// 新号孵化保护天数（0 表示关闭；导入未满 N 天或带有「新号/new/warmup/孵化」标签的账号自动按折算比例限额）
    #[serde(default)]
    pub new_account_protect_days: u32,
    /// 新号保护配额折算百分比（10–100，默认 40%，至少保留 1 次）
    #[serde(default = "default_new_account_quota_pct")]
    pub new_account_quota_percent: u8,
    // Scheduled daily operations digest notification (Telegram Bot / Webhook)
    #[serde(default)]
    pub daily_digest_enabled: bool,
    #[serde(default = "default_daily_digest_time")]
    pub daily_digest_time: String,
    // Outbound structured JSON business event webhook (HMAC-SHA256 signed for n8n/ERP/CRM)
    #[serde(default)]
    pub event_webhook_url: String,
    #[serde(default)]
    pub event_webhook_secret: String,
    #[serde(default = "default_event_webhook_events")]
    pub event_webhook_events: Vec<String>,
}

fn default_event_webhook_events() -> Vec<String> {
    vec![
        "inbound_dm".to_string(),
        "lead_created".to_string(),
        "lead_status_changed".to_string(),
        "task_finished".to_string(),
        "account_error".to_string(),
        "follow_up_due".to_string(),
    ]
}

fn default_new_account_quota_pct() -> u8 {
    40
}
fn default_daily_digest_time() -> String {
    "21:30".to_string()
}

fn default_backup_time() -> String {
    "03:30".to_string()
}
fn default_backup_keep() -> usize {
    7
}
fn default_translate_provider() -> String {
    "openai".to_string()
}
fn default_translate_api_url() -> String {
    "https://api.openai.com/v1/chat/completions".to_string()
}
fn default_translate_model() -> String {
    "gpt-4o-mini".to_string()
}
fn default_translate_target() -> String {
    "zh-CN".to_string()
}

fn default_notify_events() -> Vec<String> {
    vec![
        "account_error".to_string(),
        "rate_limit".to_string(),
        "task_done".to_string(),
        "keyword_hit".to_string(),
    ]
}
fn default_cache_max_mb() -> u64 {
    500
}
fn default_cache_max_days() -> u64 {
    7
}

fn default_global_proxy_mode() -> String {
    "direct".to_string()
}
fn default_proxy_host() -> String {
    "127.0.0.1".to_string()
}
fn default_true() -> bool {
    true
}
fn default_account_interval() -> u64 {
    3
}
fn default_group_interval() -> u64 {
    10
}
fn default_send_interval() -> u64 {
    10
}
fn default_send_rounds() -> u32 {
    1
}
fn default_round_interval() -> u64 {
    60
}
fn default_username_len() -> usize {
    10
}
fn default_suffix_mode() -> String {
    "digits".to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            proxy_mode: default_global_proxy_mode(),
            proxy_type: ProxyType::Socks5,
            proxy_host: default_proxy_host(),
            proxy_port: default_proxy_port(),
            proxy_user: String::new(),
            proxy_pass: String::new(),
            save_proxy_password: true,
            account_interval: default_account_interval(),
            group_interval: default_group_interval(),
            group_interval_max: None,
            send_interval: default_send_interval(),
            send_interval_max: None,
            send_rounds: default_send_rounds(),
            round_interval: default_round_interval(),
            broadcast_auto_leave: false,
            username_prefix: String::new(),
            username_length: default_username_len(),
            username_suffix: default_suffix_mode(),
            archive_exclusions: Vec::new(),
            notify_enabled: false,
            notify_webhook_url: String::new(),
            notify_tg_bot_token: String::new(),
            notify_tg_chat_id: String::new(),
            notify_events: default_notify_events(),
            media_cache_max_mb: default_cache_max_mb(),
            media_cache_max_days: default_cache_max_days(),
            auto_resume_resident_tasks: true,
            auto_backup_enabled: false,
            auto_backup_time: default_backup_time(),
            auto_backup_keep: default_backup_keep(),
            translate_enabled: false,
            translate_provider: default_translate_provider(),
            translate_api_url: default_translate_api_url(),
            translate_api_key: String::new(),
            translate_model: default_translate_model(),
            translate_default_target: default_translate_target(),
            global_daily_direct_limit: 0,
            global_daily_broadcast_limit: 0,
            global_daily_join_limit: 0,
            global_daily_invite_limit: 0,
            new_account_protect_days: 0,
            new_account_quota_percent: default_new_account_quota_pct(),
            daily_digest_enabled: false,
            daily_digest_time: default_daily_digest_time(),
            event_webhook_url: String::new(),
            event_webhook_secret: String::new(),
            event_webhook_events: default_event_webhook_events(),
        }
    }
}

/// 判断账号是否命中「新号孵化保护」条件：
/// 1. `new_account_protect_days > 0`；
/// 2. 账号导入时间距 `now_dt` 不满 `new_account_protect_days` 天，或账号标签包含 `新号 / new / warmup / 孵化`（忽略大小写）。
pub fn is_account_new_protected(
    acc: &AccountRecord,
    settings: &AppSettings,
    now_dt: chrono::NaiveDateTime,
) -> bool {
    if settings.new_account_protect_days == 0 {
        return false;
    }
    let has_new_tag = acc.tags.iter().any(|t| {
        let low = t.trim().to_ascii_lowercase();
        matches!(low.as_str(), "新号" | "new" | "warmup" | "孵化" | "养号")
    });
    if has_new_tag {
        return true;
    }
    if let Ok(created) =
        chrono::NaiveDateTime::parse_from_str(acc.created_at.trim(), "%Y-%m-%d %H:%M:%S")
    {
        let age_days = (now_dt - created).num_days();
        if age_days >= 0 && (age_days as u32) < settings.new_account_protect_days {
            return true;
        }
    }
    false
}

/// 计算单账号在指定维度下的实际生效每日配额上限（`0` 表示不限制）：
/// - 任务级上限与全局护栏同时大于 0 时取较小（更严格）值；
/// - 若账号命中新号孵化保护，则再按 `new_account_quota_percent`（10%–100%）折算，至少保留 1 次。
pub fn effective_account_daily_limit(
    task_limit: usize,
    global_limit: usize,
    acc: &AccountRecord,
    settings: &AppSettings,
    now_dt: chrono::NaiveDateTime,
) -> usize {
    let base = match (task_limit, global_limit) {
        (0, 0) => return 0,
        (t, 0) => t,
        (0, g) => g,
        (t, g) => t.min(g),
    };
    if is_account_new_protected(acc, settings, now_dt) {
        let pct = settings.new_account_quota_percent.clamp(10, 100) as usize;
        ((base * pct) / 100).max(1)
    } else {
        base
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetPreset {
    pub id: String,
    pub name: String,
    pub targets: Vec<BroadcastTarget>,
    pub created_at: String,
    pub updated_at: String,
}

/// 频道搬运单条文本替换规则（按顺序执行，空 `find` 自动忽略）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextReplacementRule {
    pub find: String,
    #[serde(default)]
    pub replace: String,
}

/// 可复用 7×24 频道/群组搬运方案预设（持久化于双引擎 `app_meta`，支持备份恢复与跨库迁移）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayPreset {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub sources: Vec<BroadcastTarget>,
    #[serde(default)]
    pub targets: Vec<BroadcastTarget>,
    #[serde(default = "default_relay_poll_15")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_relay_iv_3")]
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
    pub append_footer: String,
    #[serde(default = "default_true")]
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
    /// 可选 7×24 异常掉线热备替补标签池（读取号或跨号发布号掉线时自动拉起健康号接管）
    #[serde(default)]
    pub standby_tag: String,
    /// 首次启动无历史水位时自动回溯搬运的源频道最近历史帖条数（0 表示仅搬新帖，最大 30）
    #[serde(default)]
    pub backfill_count: usize,
    /// 跳过源频道中的二手转发帖（存在 `forward_header`）
    #[serde(default)]
    pub skip_forwarded: bool,
    /// 跳过无文字说明的纯媒体/贴纸/语音帖
    #[serde(default)]
    pub skip_media_only: bool,
    pub created_at: String,
    pub updated_at: String,
}

fn default_relay_poll_15() -> u64 {
    15
}
fn default_relay_iv_3() -> u64 {
    3
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledJob {
    pub id: String,
    pub name: String,
    /// "broadcast" | "login_check" | "restriction_check"
    pub job_type: String,
    /// "once" | "daily"
    pub schedule_kind: String,
    /// Local datetime "YYYY-MM-DD HH:MM" for "once"
    #[serde(default)]
    pub run_at: String,
    /// Local time "HH:MM" for "daily"
    #[serde(default)]
    pub daily_time: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub payload: serde_json::Value,
    #[serde(default)]
    pub last_run_at: String,
    #[serde(default)]
    pub last_status: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DailyQuotaKind {
    Direct,
    Broadcast,
    GroupJoin,
    GroupInvite,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyQuotaRow {
    pub account_id: String,
    pub day: String,
    pub direct_sent: usize,
    pub broadcast_sent: usize,
    pub group_joins: usize,
    #[serde(default)]
    pub group_invites: usize,
    pub updated_at: String,
}

/// 首页看板展示用的单账号今日四维配额汇总（私信 / 群发 / 加群 / 拉人 + 全局护栏上限与新号保护标识）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountDailyQuotaSummary {
    pub account_id: String,
    pub phone: String,
    pub label: String,
    pub direct_sent: usize,
    pub broadcast_sent: usize,
    pub group_joins: usize,
    #[serde(default)]
    pub group_invites: usize,
    #[serde(default)]
    pub direct_limit: usize,
    #[serde(default)]
    pub broadcast_limit: usize,
    #[serde(default)]
    pub join_limit: usize,
    #[serde(default)]
    pub invite_limit: usize,
    #[serde(default)]
    pub is_new_protected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DedupEntry {
    pub user_id: i64,
    pub status: String,
    pub sender_id: i64,
    pub updated: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyStatPoint {
    pub date: String,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountStatRow {
    pub phone: String,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveDeviceInfo {
    /// Decimal string to preserve full 64-bit i64 hash across JS JSON
    pub hash: String,
    pub current: bool,
    pub official_app: bool,
    pub device_model: String,
    pub platform: String,
    pub system_version: String,
    pub app_name: String,
    pub app_version: String,
    pub ip: String,
    pub country: String,
    pub region: String,
    pub date_created: String,
    pub date_active: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TwoFaStatus {
    pub has_password: bool,
    pub has_recovery: bool,
    pub hint: String,
    pub email_unconfirmed_pattern: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageUsageStats {
    pub media_cache_files: usize,
    pub media_cache_bytes: u64,
    pub uploads_files: usize,
    pub uploads_bytes: u64,
    pub db_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageTemplate {
    pub id: String,
    pub name: String,
    /// "all" | "broadcast" | "direct"
    #[serde(default = "default_template_category")]
    pub category: String,
    pub content: String,
    pub created_at: String,
    pub updated_at: String,
}

fn default_template_category() -> String {
    "all".to_string()
}

/// 控制台多角色团队子账号模型（`admin` 超级管理员 / `operator` 运营员 / `support` 仅客服回复）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PanelUser {
    pub id: String,
    pub username: String,
    #[serde(skip_serializing, default)]
    pub password_hash: String,
    /// `"admin"` | `"operator"` | `"support"`
    pub role: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub remark: String,
    /// 子账号专属会话令牌版本号：改密、改角色、改权限标签或禁用时仅递增该用户版本，避免误踢管理员与其他成员下线
    #[serde(default = "default_panel_user_token_version")]
    pub token_version: i64,
    /// 可访问账号分组标签白名单（留空表示不限，可访问全量账号；非空时仅可见并操作带有任一匹配标签的账号）
    #[serde(default)]
    pub allowed_tags: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn default_panel_user_token_version() -> i64 {
    1
}

/// 私聊关键词自动回复规则模型。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoReplyRule {
    pub id: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 优先级（数值越小越优先匹配）
    #[serde(default = "default_rule_priority")]
    pub priority: i32,
    /// `"contains"` | `"regex"` | `"any"`（兜底/首次私聊欢迎语）
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    /// 回复正文（支持 `{词A|词B}` Spintax 随机化与 `{{name}}`/`{{username}}`/`{{keyword}}` 上下文变量）
    pub reply_text: String,
    /// 回复格式：`"plain"` | `"markdown"` | `"html"`
    #[serde(default = "default_parse_mode")]
    pub parse_mode: String,
    /// 可选配图路径（必须位于 `DATA_DIR/uploads/` 内）
    #[serde(default)]
    pub image_path: Option<String>,
    /// 可选视频 / PDF / 文件附件路径（必须位于 `DATA_DIR/uploads/` 内）
    #[serde(default)]
    pub file_path: Option<String>,
    /// 回复文本包含链接时禁用网页预览卡片
    #[serde(default)]
    pub no_webpage: bool,
    /// 命中该规则时是否推送 Webhook / Telegram Bot 告警提醒人工介入
    #[serde(default)]
    pub notify_on_hit: bool,
    /// 同一用户触发冷却分钟数（默认 60 分钟，防循环刷屏）
    #[serde(default = "default_cooldown_minutes")]
    pub cooldown_minutes: u64,
    /// 是否启用大模型 AI 拟人智能回复（复用系统设置中的 OpenAI 兼容接口；调用失败时自动降级回 `reply_text` 静态话术）
    #[serde(default)]
    pub ai_enabled: bool,
    /// AI 客服角色设定与业务知识库提示词（System Prompt）
    #[serde(default)]
    pub ai_prompt: String,
    /// 命中规则后自动写入/更新 CRM 线索的业务标签（留空则不改动标签）
    #[serde(default)]
    pub auto_lead_tag: String,
    /// 命中规则后自动推进 CRM 线索阶段（`""` 不改动 | `"contacted"` | `"replied"` | `"converted"`）
    #[serde(default)]
    pub auto_lead_status: String,
    /// 命中规则后自动将对话转派给指定坐席（`""` 不指派 | `"__round_robin__"` 均衡轮询派单 | 坐席用户名）
    #[serde(default)]
    pub auto_assign_to: String,
    pub created_at: String,
    pub updated_at: String,
}

fn default_rule_priority() -> i32 {
    10
}

fn default_cooldown_minutes() -> u64 {
    60
}

/// 群成员 / 活跃发言者线索采集结果项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScrapedLead {
    pub user_id: i64,
    #[serde(default, with = "opt_i64_as_string")]
    pub access_hash: Option<i64>,
    pub username: String,
    pub name: String,
    pub phone: String,
    pub is_admin: bool,
    /// `"member"` | `"active_sender"`
    pub source: String,
    /// 最近活跃状态标签：`"在线"` | `"近期活跃"` | `"一周内"` | `"一月内"` | `"更早"` | `"未知"`
    #[serde(default)]
    pub last_seen_label: String,
    /// 是否为 Telegram Premium 付费会员
    #[serde(default)]
    pub is_premium: bool,
    /// 来源群组名称
    #[serde(default)]
    pub source_group: String,
}

fn default_lead_status() -> String {
    "new".to_string()
}

/// 本地持久化线索池条目（支持多群去重沉淀、标签分组、CRM 跟进漏斗与一键导入名单私发）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeadPoolEntry {
    pub user_id: i64,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub source_group: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub last_seen_label: String,
    #[serde(default)]
    pub is_premium: bool,
    #[serde(default)]
    pub tag: String,
    /// CRM 跟进状态：`"new"` | `"contacted"` | `"replied"` | `"converted"` | `"ignored"`
    #[serde(default = "default_lead_status")]
    pub status: String,
    /// 运营/客服手动备注
    #[serde(default)]
    pub note: String,
    /// 二次追单（Follow-up）已执行次数
    #[serde(default)]
    pub follow_up_count: u32,
    /// 最近一次私信触达/追单时间（`YYYY-MM-DD HH:MM:SS`，用于沉默线索筛选）
    #[serde(default)]
    pub last_contacted_at: String,
    /// 最近一次私信触达所命中的话术 A/B 变体标识（如 `"新品推广 · 变体 #2"`，用于转化归因排行）
    #[serde(default)]
    pub last_variant: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 线索池转化漏斗统计（用于量化引流触达与回复转化率）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LeadFunnelStats {
    pub total: usize,
    pub new_count: usize,
    pub contacted: usize,
    pub replied: usize,
    pub converted: usize,
    pub ignored: usize,
    pub reply_rate_pct: f64,
    pub conversion_rate_pct: f64,
}

/// 客服聚合收件箱对话认领与跟进备注记录（防多客服同时抢答同一客户，支持回访提醒时间）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialogNoteRecord {
    pub account_id: String,
    pub dialog_id: i64,
    #[serde(default)]
    pub assignee: String,
    #[serde(default)]
    pub note: String,
    /// `"open"` | `"following"` | `"resolved"`
    #[serde(default)]
    pub status: String,
    /// 可选回访提醒时间（本地格式 `"YYYY-MM-DD HH:MM"`，留空表示无回访提醒）
    #[serde(default)]
    pub follow_up_at: String,
    pub updated_at: String,
}

fn default_proxy_status() -> String {
    "untested".to_string()
}

/// 持久化可复用代理资产池条目（支持批量测速、绑号密度统计与坏代理一键替换迁移）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyPoolEntry {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub proxy_type: ProxyType,
    pub addr: String,
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// `"untested"` | `"ok"` | `"failed"`
    #[serde(default = "default_proxy_status")]
    pub status: String,
    #[serde(default)]
    pub latency_ms: u64,
    #[serde(default)]
    pub last_checked_at: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub note: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 构造标准化代理节点唯一键（绝不含密码）：
/// - 无认证代理：`socks5://host:port`
/// - 带认证用户名的住宅/粘性会话代理：`socks5://username@host:port`（区分同网关不同会话出口 IP）
pub fn format_proxy_endpoint_key(
    proxy_type: ProxyType,
    addr: &str,
    port: u16,
    username: &str,
) -> String {
    let raw = addr.trim();
    let unwrapped = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    let host = if let Ok(v6) = unwrapped.parse::<std::net::Ipv6Addr>() {
        format!("[{v6}]")
    } else if let Ok(v4) = unwrapped.parse::<std::net::Ipv4Addr>() {
        v4.to_string()
    } else {
        unwrapped.to_ascii_lowercase()
    };
    let user = username.trim();
    if user.is_empty() {
        format!("{}://{}:{}", proxy_type.as_str(), host, port)
    } else {
        format!("{}://{}@{}:{}", proxy_type.as_str(), user, host, port)
    }
}

impl ProxyPoolEntry {
    /// 返回标准化节点键（无认证为 `socks5://host:port`，带用户名为 `socks5://user@host:port`），
    /// 用于跨账号精准统计绑号密度、住宅粘性代理 1:1 均衡分配与单会话故障迁移。
    pub fn endpoint_key(&self) -> String {
        format_proxy_endpoint_key(self.proxy_type, &self.addr, self.port, &self.username)
    }
}

/// 跨账号聚合收件箱条目（用于客服工作台集中查看全号未读私聊与 777000 验证码）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedInboxItem {
    pub account_id: String,
    pub account_phone: String,
    pub account_label: String,
    pub dialog_id: i64,
    pub access_hash: Option<String>,
    pub dialog_type: String,
    pub peer_kind: String,
    pub title: String,
    pub username: String,
    pub is_official: bool,
    pub unread_count: i32,
    pub can_send: bool,
    pub last_message_id: i32,
    pub last_message_text: String,
    pub last_message_time: String,
    pub last_message_ts: i64,
    pub otp_code: Option<String>,
}

/// 按操作类型聚合的统计行（群发 / 私信 / 加群 / 自动回复 / 养号 / 其他）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpBreakdownRow {
    pub category: String,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
}

/// 按账号标签聚合的健康度统计行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagHealthRow {
    pub tag: String,
    pub total: usize,
    pub valid: usize,
    pub restricted: usize,
}

/// 智能死群诊断记录（识别连续多次群发失败的禁言/被踢/失效群组）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeadGroupDiagnostic {
    pub group_id: Option<i64>,
    pub group_title: String,
    pub fail_count: usize,
    pub last_error: String,
    pub last_failed_at: String,
    pub in_presets: usize,
}

/// 来源群组 / 渠道转化 ROI 排行统计行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceRoiRow {
    pub source_group: String,
    pub total: usize,
    pub contacted: usize,
    pub replied: usize,
    pub converted: usize,
    pub reply_rate_pct: f64,
    pub conversion_rate_pct: f64,
}

/// 话术 A/B 变体转化归因排行统计行（量化哪一版私信话术回复率与成单率最高）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariantRoiRow {
    pub variant: String,
    pub contacted: usize,
    pub replied: usize,
    pub converted: usize,
    pub reply_rate_pct: f64,
    pub conversion_rate_pct: f64,
}

/// 团队成员（客服 / 运营）工作量汇总统计行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperatorWorkloadRow {
    pub operator: String,
    pub replies: usize,
    pub claimed_dialogs: usize,
    pub total_ops: usize,
}

/// 失败原因分类归因统计行（限流 / 双向受限 / 隐私拒绝 / 禁言无权限 / 掉线失效 / 代理网络 / 其他）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureReasonRow {
    pub reason: String,
    pub count: usize,
    pub pct: f64,
}

/// 同代理出口高密度绑号预警行（单节点绑定过多账号易触发连坐风控）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyOverloadRow {
    pub endpoint: String,
    pub bound_accounts: usize,
    pub account_labels: Vec<String>,
    pub pool_status: String,
}

/// AI 企业知识库 / FAQ 条目（供 7×24 自动回复与客服收件箱 AI 拟稿共同检索注入，避免自由发挥乱报价）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeBaseEntry {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub content: String,
    /// 常驻注入（如品牌介绍、红线规则，无需命中关键词也始终携带给大模型）
    #[serde(default)]
    pub always_include: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_rule_priority")]
    pub priority: i32,
    pub created_at: String,
    pub updated_at: String,
}

/// 长期开放 API Key（Personal Access Token）：数据库仅存 SHA-256 哈希，绑定 RBAC 角色与标签范围。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyRecord {
    pub id: String,
    pub name: String,
    /// 前缀展示用（如 `tghub_a1b2c3d4`）
    pub key_prefix: String,
    #[serde(skip_serializing, default)]
    pub key_hash: String,
    /// `"admin"` | `"operator"` | `"support"`
    pub role: String,
    #[serde(default)]
    pub allowed_tags: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub last_used_at: String,
    pub created_at: String,
}

/// 自动回复规则累计命中统计（持久化在 `app_meta` 中，独立于规则定义避免高频竞态覆盖）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutoReplyRuleHitStats {
    #[serde(default)]
    pub hit_count: u64,
    #[serde(default)]
    pub ai_hit_count: u64,
    #[serde(default)]
    pub group_hit_count: u64,
    #[serde(default)]
    pub last_hit_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum SseEvent {
    /// 装箱大结构体以显著压缩 512 槽位广播环形队列内存占用（JSON 序列化结构完全一致）
    TaskUpdated(Box<TaskRecord>),
    /// 轻量任务倒计时事件（仅更新前端倒计时文本，避免每秒触发全量首页报表刷新）
    TaskCountdown { id: String, countdown: String },
    TaskItemUpdated(TaskItemRecord),
    TaskDeleted { id: String },
    AccountUpdated(Box<AccountRecord>),
    AccountDeleted { id: String },
    LogAdded(LogEntry),
    Heartbeat { ts: i64 },
}
