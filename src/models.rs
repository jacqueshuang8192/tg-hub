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

/// 统一判定账号受限状态（兼容现行「双向受限 / 永久受限」与历史「受限 / 限时受限」枚举），
/// 供仪表盘、体检诊断、Prometheus 指标、每日战报、热备替补池与日志统计共享单一权威口径。
pub fn is_restricted_account_status(status: &str) -> bool {
    matches!(
        status.trim(),
        "双向受限" | "永久受限" | "受限" | "限时受限"
    )
}

/// 判断账号是否处于可到期自动复检的临时受限状态（排除永久受限）。
pub fn is_temporary_restricted_account_status(status: &str) -> bool {
    matches!(status.trim(), "双向受限" | "受限" | "限时受限")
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
    #[serde(default)]
    pub is_forum: bool,
    pub can_post: bool,
}

/// Telegram 话题超级群（Forum Supergroup）的子话题信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForumTopicInfo {
    pub id: i32,
    pub title: String,
    pub closed: bool,
    pub pinned: bool,
    pub hidden: bool,
    pub icon_color: i32,
    pub unread_count: i32,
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
    /// 若该 `(account_id, group_id)` 命中近 7 日禁言/拒发账本，记录原始拒发原因（此时 `can_post` 已被降级为 `false`）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub write_blocked_reason: String,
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
    #[serde(default)]
    pub is_forum: bool,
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

/// Telegram 原生投票/知识问答（`InputMediaPoll`）内容配置（用于群组/频道群发及群聊收件箱直发）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BroadcastPollConfig {
    /// 投票问题（1–255 UTF-16 单位，群发支持 Spintax 与动态变量）
    #[serde(default)]
    pub question: String,
    /// 投票选项列表（2–10 项，每项 1–100 UTF-16 单位）
    #[serde(default)]
    pub options: Vec<String>,
    /// `true` 公开投票人（非匿名），`false` 匿名投票（广播频道仅支持匿名）
    #[serde(default)]
    pub public_voters: bool,
    /// 是否允许多选（与知识问答模式 `quiz` 互斥）
    #[serde(default)]
    pub multiple_choice: bool,
    /// 是否开启知识问答（Quiz）模式（单选并揭示正确答案与解析）
    #[serde(default)]
    pub quiz: bool,
    /// 知识问答正确答案的 0-based 选项索引
    #[serde(default)]
    pub correct_option: Option<usize>,
    /// 知识问答答题后显示的解析说明（选填，最多 200 UTF-16 单位）
    #[serde(default)]
    pub solution: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BroadcastContent {
    /// "text" | "photo" | "document" | "forward" | "poll"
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
    /// 多张配图（2–10 张）合并为单条 Telegram 原生相册组发送（`false` 则按群/按人单图轮换）
    #[serde(default)]
    pub send_as_album: bool,
    /// 为图片/相册/视频附件开启 Telegram 原生剧透模糊遮罩（Spoiler）
    #[serde(default)]
    pub spoiler: bool,
    /// Telegram 原生投票/知识问答配置（`kind == "poll"` 时生效）
    #[serde(default)]
    pub poll: Option<BroadcastPollConfig>,
}

fn default_parse_mode() -> String {
    "plain".to_string()
}

impl Default for BroadcastContent {
    fn default() -> Self {
        Self {
            kind: "text".to_string(),
            text: String::new(),
            image_path: None,
            image_paths: Vec::new(),
            file_path: None,
            file_name: String::new(),
            link: String::new(),
            parse_mode: default_parse_mode(),
            drop_author: false,
            no_webpage: false,
            silent: false,
            send_as_album: false,
            spoiler: false,
            poll: None,
        }
    }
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
    /// 账号角色：气氛活跃员（群聊 AI 拟人接话 / 话术发言 / 随机点赞表态）
    RoleEngage,
    /// 账号角色：每日信息收集员（RSS / 网页 / Telegram 源频道采集 + AI 日报整理发布）
    RoleDigest,
    /// 批量国际手机号转 Telegram UID / 用户名筛号任务
    PhoneResolve,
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
            Self::RoleEngage => "role_engage",
            Self::RoleDigest => "role_digest",
            Self::PhoneResolve => "phone_resolve",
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
            "role_engage" => Some(Self::RoleEngage),
            "role_digest" => Some(Self::RoleDigest),
            "phone_resolve" => Some(Self::PhoneResolve),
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
            Self::RoleEngage => "角色活跃气氛",
            Self::RoleDigest => "每日信息收集",
            Self::PhoneResolve => "手机号转 TG UID",
        }
    }
}

/// 单条批量「手机号转 TG UID」查询结果明细（用于前端表格筛选、CSV/UID 导出、一键写入 CRM 与无用户名 UID 精准路由拉群）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhoneResolveResultRecord {
    pub phone: String,
    /// `"matched"` | `"not_found"` | `"invalid"` | `"failed"`
    pub status: String,
    #[serde(default)]
    pub user_id: Option<i64>,
    #[serde(default)]
    pub access_hash: Option<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_premium: bool,
    #[serde(default)]
    pub last_seen_label: String,
    /// 未注册/隐藏号码在 Telegram 通讯录网络中被多少用户保存（来自 `contacts.ImportedContacts.popular_invites`）
    #[serde(default)]
    pub popular_importers: i32,
    #[serde(default)]
    pub resolved_by_account_id: String,
    #[serde(default)]
    pub resolved_by_account_label: String,
    #[serde(default)]
    pub note: String,
    pub resolved_at: String,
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
    // Progressive new-account auto-nurture & auto-graduation pipeline
    /// 开启新号渐进式自动孵化与满天自动转正毕业流水线
    #[serde(default)]
    pub auto_nurture_enabled: bool,
    /// 新导入账号自动挂载及每日孵化监听的标签（默认 `"孵化中"`）
    #[serde(default = "default_auto_nurture_tag")]
    pub auto_nurture_tag: String,
    /// 连续健康无异常满 N 天后自动转正毕业（1–90，默认 7 天）
    #[serde(default = "default_auto_nurture_graduate_days")]
    pub auto_nurture_graduate_days: u32,
    /// 毕业转正后自动赋予的新标签（默认 `"已转正"`；留空则仅摘除孵化标签）
    #[serde(default = "default_auto_nurture_graduate_tag")]
    pub auto_nurture_graduate_tag: String,
    /// 每日渐进式自动养号的目标公开频道列表（默认 `@telegram`, `@durov`）
    #[serde(default = "default_auto_nurture_channels")]
    pub auto_nurture_channels: Vec<String>,
    /// 每日执行渐进式养号与毕业验收的本地时间（`HH:MM`，默认 `"11:00"`）
    #[serde(default = "default_auto_nurture_daily_time")]
    pub auto_nurture_daily_time: String,
    // Scheduled proxy pool health patrol & consecutive-failure auto-failover self-healing
    /// 开启代理池后台定时健康巡检（周期探测全池代理连通性并记录连续失联计数）
    #[serde(default)]
    pub proxy_auto_patrol_enabled: bool,
    /// 代理池定时健康巡检周期（分钟，15–1440，默认 60）
    #[serde(default = "default_proxy_patrol_interval_mins")]
    pub proxy_patrol_interval_mins: u32,
    /// 开启坏代理自动热切换自愈（巡检连续失联达到阈值后自动将受影响活跃账号迁移至健康低载代理）
    #[serde(default)]
    pub proxy_auto_failover_enabled: bool,
    /// 触发坏代理自动热切换所需的连续巡检失败次数阈值（1–5，默认 2，过滤偶发单次网络抖动）
    #[serde(default = "default_proxy_failover_threshold")]
    pub proxy_failover_threshold: u8,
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
        "omni_inbound_message".to_string(),
        "omni_high_intent".to_string(),
        "omni_csat_submitted".to_string(),
        "omni_sla_overdue".to_string(),
    ]
}

fn default_new_account_quota_pct() -> u8 {
    40
}
fn default_auto_nurture_tag() -> String {
    "孵化中".to_string()
}
fn default_auto_nurture_graduate_days() -> u32 {
    7
}
fn default_auto_nurture_graduate_tag() -> String {
    "已转正".to_string()
}
fn default_auto_nurture_channels() -> Vec<String> {
    vec!["@telegram".to_string(), "@durov".to_string()]
}
fn default_auto_nurture_daily_time() -> String {
    "11:00".to_string()
}
fn default_proxy_patrol_interval_mins() -> u32 {
    60
}
fn default_proxy_failover_threshold() -> u8 {
    2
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
            auto_nurture_enabled: false,
            auto_nurture_tag: default_auto_nurture_tag(),
            auto_nurture_graduate_days: default_auto_nurture_graduate_days(),
            auto_nurture_graduate_tag: default_auto_nurture_graduate_tag(),
            auto_nurture_channels: default_auto_nurture_channels(),
            auto_nurture_daily_time: default_auto_nurture_daily_time(),
            proxy_auto_patrol_enabled: false,
            proxy_patrol_interval_mins: default_proxy_patrol_interval_mins(),
            proxy_auto_failover_enabled: false,
            proxy_failover_threshold: default_proxy_failover_threshold(),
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
    let nurture_tag = settings.auto_nurture_tag.trim().trim_start_matches('#');
    let has_new_tag = acc.tags.iter().any(|t| {
        let low = t.trim().trim_start_matches('#').to_ascii_lowercase();
        matches!(low.as_str(), "新号" | "new" | "warmup" | "孵化" | "孵化中" | "养号")
            || (!nurture_tag.is_empty() && low.eq_ignore_ascii_case(nurture_tag))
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

/// 频道搬运单条文本替换规则（按顺序执行，空 `find` 自动忽略；`is_regex == true` 时按正则表达式替换）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextReplacementRule {
    pub find: String,
    #[serde(default)]
    pub replace: String,
    /// 是否作为正则表达式执行替换（默认 `false` 表示纯字面子串替换）
    #[serde(default)]
    pub is_regex: bool,
}

/// 可复用 7×24 频道/群组搬运方案预设（持久化于双引擎 `app_meta`，支持备份恢复与跨库迁移）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    /// 搬运后统一拼接在正文顶部的标题/来源前缀（支持 Spintax 与 `{{group_title}}`）
    #[serde(default)]
    pub prepend_header: String,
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
    /// 仅搬运含图片/视频/文档等媒体附件的帖子（跳过纯文字水贴）
    #[serde(default)]
    pub require_media: bool,
    /// 跨源内容指纹去重窗口（分钟，0 表示关闭，上限 10080=7天；避免多源转发同一热点重复刷屏）
    #[serde(default)]
    pub dedup_window_mins: u64,
    /// 最短正文字数门槛（字符数，0 表示不限，上限 2000；清洗后正文不足该字数时跳过噪音帖）
    #[serde(default)]
    pub min_text_len: usize,
    /// 可选：托管 Bot 协同发布 ID（非空时通过官方 Bot API 发布至目标频道/群组，支持贴底 CTA 按钮与防转发保护）
    #[serde(default)]
    pub publish_bot_id: String,
    /// Bot 协同发布的目标频道/群组列表（支持 `@channel` 或 `-100...` 数字 Chat ID，最多 50 个）
    #[serde(default)]
    pub publish_bot_targets: Vec<String>,
    /// Bot 协同发布每条帖子贴底附带的多行官方 CTA 内联按钮
    #[serde(default)]
    pub publish_bot_buttons: Vec<Vec<BotInlineButton>>,
    /// Bot 协同发布是否启用防转发/防保存保护（`protect_content`）
    #[serde(default)]
    pub publish_bot_protect_content: bool,
    /// Bot 协同发布成功后是否静默自动置顶该帖（`pinChatMessage`）
    #[serde(default)]
    pub publish_bot_pin_after_send: bool,
    /// Bot 协同发布后持久化定时自动撤回分钟数（0=不撤回，1–1440 分钟，跨容器重启生效）
    #[serde(default)]
    pub publish_bot_auto_delete_after_mins: u64,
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TwoFaStatus {
    pub has_password: bool,
    pub has_recovery: bool,
    pub hint: String,
    pub email_unconfirmed_pattern: String,
    /// 若对方/号商已发起「7 天强制重置 2FA」，Telegram 返回待生效的 Unix 秒级时间戳（高危防回收告警）
    #[serde(default)]
    pub pending_reset_date: Option<i32>,
    /// 格式化后的 2FA 重置生效本地时间（无重置倒计时时为空）
    #[serde(default)]
    pub pending_reset_at: String,
    /// 账号当前绑定的登录验证码邮箱脱敏样式（防号商邮箱验证码偷登劫持）
    #[serde(default)]
    pub login_email_pattern: String,
    /// 是否存有 Telegram Passport 敏感加密认证数据
    #[serde(default)]
    pub has_secure_values: bool,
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
    /// 规则生效场景：`"all"`（私聊 + 群答疑）| `"dm"`（仅私聊）| `"group"`（仅群答疑）
    #[serde(default = "default_rule_scene")]
    pub scene: String,
    /// 规则绑定的账号分组标签白名单（留空表示对全量账号生效；非空时仅命中携带任一标签的监听账号）
    #[serde(default)]
    pub account_tags: Vec<String>,
    /// 规则启用 AI 回复时的企业知识库分类过滤（留空表示检索全部分类；非空时仅注入对应分类与未分类常驻背景）
    #[serde(default)]
    pub kb_categories: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn default_rule_scene() -> String {
    "all".to_string()
}

impl AutoReplyRule {
    /// 判断该规则是否允许在当前场景（私聊 `is_group = false` / 群聊 `is_group = true`）下触发。
    pub fn matches_scene(&self, is_group: bool) -> bool {
        let sc = self.scene.trim().to_ascii_lowercase();
        if is_group {
            sc != "dm" && !self.match_mode.trim().eq_ignore_ascii_case("any")
        } else {
            sc != "group"
        }
    }

    /// 判断该规则是否允许在携带指定标签集合 `acc_tags` 的监听账号上触发（规则未限定 `account_tags` 时默认全账号放行）。
    pub fn matches_account_tags(&self, acc_tags: &[String]) -> bool {
        if self.account_tags.is_empty() {
            return true;
        }
        self.account_tags.iter().any(|want| {
            let wn = want.trim().trim_start_matches('#').trim();
            !wn.is_empty()
                && acc_tags.iter().any(|have| {
                    let hn = have.trim().trim_start_matches('#').trim();
                    !hn.is_empty() && hn.eq_ignore_ascii_case(wn)
                })
        })
    }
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

/// CRM 线索全周期跟进时间线事件（自动记录入池、私信触达、自动回复、Bot 互动/付费、拉群入群与人工跟进留痕）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeadTimelineEvent {
    pub id: String,
    pub user_id: i64,
    /// `"created"` | `"direct_sent"` | `"followup_sent"` | `"auto_reply"` | `"bot_interact"` | `"stars_paid"` | `"role_invited"` | `"status_changed"` | `"note_updated"` | `"tag_updated"`
    pub event_type: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub actor: String,
    pub created_at: String,
}

/// 纯函数：计算 CRM 线索综合意向度评分（0–100），用于按高意向优先排序与精准派单。
pub fn compute_lead_intent_score(
    lead: &LeadPoolEntry,
    timeline_count: usize,
    is_blacklisted: bool,
) -> u8 {
    if is_blacklisted || lead.status == "ignored" {
        return 0;
    }
    let mut score: i32 = match lead.status.as_str() {
        "converted" => 88,
        "replied" => 68,
        "contacted" => 40,
        _ => 26,
    };
    if lead.is_premium {
        score += 10;
    }
    match lead.last_seen_label.trim() {
        "在线" => score += 12,
        "近期活跃" => score += 8,
        "一周内" => score += 4,
        _ => {}
    }
    if !lead.username.trim().is_empty() {
        score += 4;
    }
    if !lead.phone.trim().is_empty() {
        score += 4;
    }
    if !lead.tag.trim().is_empty() {
        score += 3;
    }
    if !lead.note.trim().is_empty() {
        score += 3;
    }
    // 互动轨迹丰富度加分（上限 +12）
    score += (timeline_count.min(6) as i32) * 2;
    // 多次追单仍停留在 contacted 说明响应意愿偏低，轻微衰减
    if lead.status == "contacted" && lead.follow_up_count >= 2 {
        score -= ((lead.follow_up_count - 1).min(4) as i32) * 4;
    }
    score.clamp(5, 100) as u8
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
    #[serde(default)]
    pub archived: bool,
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

fn default_bot_parse_mode() -> String {
    "html".to_string()
}

/// Telegram Bot 命令菜单项（对应 Bot API `BotCommand` / `setMyCommands`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotCommandItem {
    pub command: String,
    pub description: String,
}

/// Telegram Bot 消息内联按钮（支持外链 `url`、回调 `callback_data`、Mini App `web_app_url` 或 Bot API 7.11 一键复制 `copy_text`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotInlineButton {
    pub text: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub callback_data: String,
    /// 可选：Telegram Mini App 内嵌网页链接（必须为公网 https:// URL）
    #[serde(default)]
    pub web_app_url: String,
    /// 可选：Telegram Bot API 7.11 一键复制文本（1–256 字符，如优惠码 / 钱包地址 / 邀请码）
    #[serde(default)]
    pub copy_text: String,
}

/// Telegram Bot 自动回复与菜单交互规则（支持 `/start` 命令、内联按钮回调、关键词、正则与兜底回复）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BotAutoReplyRule {
    pub id: String,
    /// `"command"` | `"callback"` | `"contains"` | `"exact"` | `"regex"` | `"fallback"`
    pub match_type: String,
    #[serde(default)]
    pub pattern: String,
    pub reply_text: String,
    /// 可选：自动回复附带公网 HTTPS 配图（发送图文欢迎卡 / 产品报价图，留空发纯文本）
    #[serde(default)]
    pub photo_url: String,
    /// 可选：当用户触发本规则时自动给该订阅者打上的业务标签（如 `VIP询盘`，用于后续分群精准广播）
    #[serde(default)]
    pub auto_tag: String,
    /// 可选：当用户发消息命中本规则时自动调用 `setMessageReaction` 给用户原消息贴上的标准 Emoji（如 `👍` / `🔥` / `❤️`）
    #[serde(default)]
    pub react_emoji: String,
    /// `"html"` | `"markdown"` | `"plain"`
    #[serde(default = "default_bot_parse_mode")]
    pub parse_mode: String,
    /// 多行内联按钮矩阵
    #[serde(default)]
    pub inline_buttons: Vec<Vec<BotInlineButton>>,
    /// 可选：私聊命中本规则时切换/挂载的底部常驻快捷键盘子菜单（`ReplyKeyboardMarkup`，最多 6 行 × 4 列）
    #[serde(default)]
    pub reply_keyboard: Vec<Vec<String>>,
    /// 生效会话场景：`""` / `"all"`（全部会话，兜底 fallback 自动仅限私聊防群刷屏）| `"private"`（仅私聊）| `"group"`（仅群聊）
    #[serde(default)]
    pub chat_scope: String,
    /// 单会话同规则触发冷却时间（秒，0=不限，1–86400；群聊关键词防连续刷屏）
    #[serde(default)]
    pub cooldown_secs: u64,
    /// 命中普通消息时是否通过 `reply_parameters` 引用回复触发者的原消息（群聊答疑精准对号入座）
    #[serde(default)]
    pub reply_to_trigger: bool,
    /// 规则回复发出后持久化定时自动撤回分钟数（0=永久保留，1–60 分钟防群刷屏，跨容器重启仍生效）
    #[serde(default)]
    pub auto_delete_after_mins: u32,
    /// 仅对 `callback` 规则生效：命中按钮回调时优先原位编辑原菜单消息（`editMessageText` / `editMessageCaption`），构建丝滑多级菜单；失败自动降级补发新消息
    #[serde(default)]
    pub edit_in_place: bool,
    /// 仅对 `callback` 规则生效：点击按钮后在 Telegram 顶部展示的轻量 Toast 反馈文案（≤200 字符，支持模板变量与 Spintax）
    #[serde(default)]
    pub callback_toast: String,
    /// 可选：Telegram Bot API 7.4+ 私聊全屏动效 ID（如 🔥/🎉/❤️/👍，仅对私聊生效，群组/频道自动忽略防止 400）
    #[serde(default)]
    pub message_effect_id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub hit_count: u64,
}

/// Telegram Bot Inline Mode（`@bot 关键词`）随打随发内联卡片条目。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BotInlineArticle {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// 触发关键词（逗号/竖线分隔；留空时仅空输入或标题命中展示）
    #[serde(default)]
    pub keywords: String,
    /// 点击卡片后发送至当前聊天的消息正文（支持 `{first_name}` / `{username}` / `{chat_id}` / `{bot_name}`）
    #[serde(default)]
    pub message_text: String,
    /// `"html"` | `"markdown"` | `"plain"`
    #[serde(default = "default_bot_parse_mode")]
    pub parse_mode: String,
    /// 可选 HTTPS 缩略图地址
    #[serde(default)]
    pub thumb_url: String,
    /// 发送后随消息附带的多行内联按钮（用于推广链接或回调交互）
    #[serde(default)]
    pub inline_buttons: Vec<Vec<BotInlineButton>>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// 多 Bot 矩阵托管记录（支持 7×24 长轮询自动回复、Webhook 管理、命令菜单、资料修改、多群/订阅者广播、入群申请自动审批漏斗与 AI 知识库接入）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManagedBotRecord {
    pub id: String,
    /// 原始 Telegram Bot Token（仅保存在数据库，任何列表/查询 API 均严格脱敏返回，绝不回传前端明文）。
    pub token: String,
    #[serde(default)]
    pub bot_user_id: i64,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub short_description: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub can_join_groups: bool,
    #[serde(default)]
    pub can_read_all_group_messages: bool,
    #[serde(default)]
    pub supports_inline_queries: bool,
    #[serde(default)]
    pub webhook_url: String,
    /// 内置自托管 Webhook 接收器密钥（用于校验 `X-Telegram-Bot-Api-Secret-Token`，永不向前端明文暴露）
    #[serde(default)]
    pub webhook_secret: String,
    #[serde(default)]
    pub webhook_pending_count: i64,
    #[serde(default)]
    pub webhook_last_error: String,
    /// 是否启用内置 7×24 长轮询托管引擎（自动记录交互用户/群组并执行规则/AI 回复）
    #[serde(default)]
    pub polling_enabled: bool,
    #[serde(default)]
    pub last_update_id: i64,
    #[serde(default)]
    pub commands: Vec<BotCommandItem>,
    #[serde(default)]
    pub auto_replies: Vec<BotAutoReplyRule>,
    /// 未命中静态规则的私聊是否交由全局 AI 大模型 + 企业知识库回答
    #[serde(default)]
    pub ai_fallback_enabled: bool,
    #[serde(default)]
    pub ai_prompt: String,
    #[serde(default)]
    pub kb_categories: Vec<String>,
    /// 收到 `chat_join_request` 入群/频道申请时自动调用 `approveChatJoinRequest` 放行
    #[serde(default)]
    pub auto_approve_join_requests: bool,
    /// 收到 `chat_join_request` 时立即向申请人发送私聊欢迎词（支持 `{first_name}` / `{username}` / `{chat_title}` / `{bot_name}`）
    #[serde(default)]
    pub join_request_welcome_text: String,
    /// 可选：入群申请私聊欢迎图文卡片公网 HTTPS 配图 URL
    #[serde(default)]
    pub join_request_welcome_photo_url: String,
    /// 入群申请私聊欢迎词附带的内联 CTA 按钮行
    #[serde(default)]
    pub join_request_welcome_buttons: Vec<Vec<BotInlineButton>>,
    /// 收到 `chat_join_request` 时自动将申请人写入统一 CRM 线索池
    #[serde(default)]
    pub join_request_auto_crm: bool,
    /// 群组有真人新成员加入（`new_chat_members`）时是否在群内自动发送欢迎卡片
    #[serde(default)]
    pub group_welcome_enabled: bool,
    /// 群新成员欢迎词（支持 `{first_name}` / `{username}` / `{chat_title}` / `{bot_name}`）
    #[serde(default)]
    pub group_welcome_text: String,
    /// 可选：群新成员入群图文欢迎卡片公网 HTTPS 配图 URL
    #[serde(default)]
    pub group_welcome_photo_url: String,
    /// 群新成员欢迎卡片附带的内联 CTA 按钮行
    #[serde(default)]
    pub group_welcome_buttons: Vec<Vec<BotInlineButton>>,
    /// 群新成员欢迎卡片发后自动撤回防刷屏分钟数（0=不自毁，1–60 分钟持久化自毁撤回）
    #[serde(default)]
    pub group_welcome_auto_delete_mins: u64,
    /// 自动秒删群内系统服务消息（如“XXX 加入了群组 / XXX 退出了群组 / 置顶了消息”防大群刷屏）
    #[serde(default)]
    pub group_delete_service_messages: bool,
    /// Inline Mode（`@bot 关键词`）全网随打随发内联卡片库
    #[serde(default)]
    pub inline_articles: Vec<BotInlineArticle>,
    /// 启用 7×24 群聊防广告/违禁词自动清理守护（自动豁免群主与群管理员）
    #[serde(default)]
    pub group_antispam_enabled: bool,
    /// 群防广告：自动拦截包含外部网址（http/https/t.me/www）或 `@username` 引流的群消息
    #[serde(default)]
    pub group_antispam_block_links: bool,
    /// 群防广告：官方放行域名/频道白名单（开启拦截外链时自动放行，如 `mybrand.com` / `t.me/myofficial` / `@myofficial`，最多 50 条）
    #[serde(default)]
    pub group_antispam_whitelist_domains: Vec<String>,
    /// 群防广告：自动拦截群内转发帖（`forward_origin` / `forward_from_chat`）
    #[serde(default)]
    pub group_antispam_block_forwards: bool,
    /// 群防广告：违禁词/广告词/竞品词黑名单（最多 100 条，不区分大小写子串匹配）
    #[serde(default)]
    pub group_antispam_keywords: Vec<String>,
    /// 群防广告命中处置动作：`"delete"` | `"delete_mute_1h"` | `"delete_mute_24h"` | `"delete_ban"`
    #[serde(default)]
    pub group_antispam_action: String,
    /// 可选：删帖/处罚后在群内发出的简短警示语（留空静默清理，支持 `{first_name}` / `{reason}` / `{chat_title}`）
    #[serde(default)]
    pub group_antispam_warn_text: String,
    /// 防广告群内警示语发后自动撤回防刷屏分钟数（0=不自毁，1–60 分钟持久化自毁撤回）
    #[serde(default)]
    pub group_antispam_warn_auto_delete_mins: u64,
    /// 群防炸群滑窗频控阈值：同一普通成员 10 秒内发送超过 N 条消息立即触发拦截处罚（0=关闭，2–30）
    #[serde(default)]
    pub group_antiflood_max_msgs: u32,
    /// 开启群新成员进群真人点击验证门禁（进群即临时禁言，仅本人点击按钮验证后解禁并清理验证卡）
    #[serde(default)]
    pub group_captcha_enabled: bool,
    /// 进群真人验证提示卡自动清理防刷屏时间（分钟，1–15，默认 5 分钟）
    #[serde(default)]
    pub group_captcha_timeout_mins: u64,
    /// 可选：进群真人验证自定义文案（支持 `{first_name}` / `{chat_title}` / `{timeout_mins}`，留空用默认提示）
    #[serde(default)]
    pub group_captcha_prompt: String,
    /// 开启私聊强制关注频道/群组门禁（Force-Subscribe：未关注前拦截自动回复并引导关注+点击验证）
    #[serde(default)]
    pub force_sub_enabled: bool,
    /// 强制关注门禁目标频道或群组（`@channel_username` 或 `-100...` 数字 Chat ID，需将 Bot 设为该频道/群管理员）
    #[serde(default)]
    pub force_sub_chat_id: String,
    /// 强制关注引导按钮跳转链接（留空且目标为 `@xxx` 时自动推导 `https://t.me/xxx`；私有频道填邀请链接）
    #[serde(default)]
    pub force_sub_invite_url: String,
    /// 未关注用户收到的自定义引导文案（支持 `{first_name}` / `{bot_name}`，留空使用默认引导语）
    #[serde(default)]
    pub force_sub_prompt: String,
    /// Telegram Stars (`XTR`) 支付成功后的自动发货私聊文案（留空则不自动发消息；支持 `{first_name}` / `{amount}` / `{currency}` / `{payload}` / `{charge_id}` / `{bot_name}`）
    #[serde(default)]
    pub stars_fulfillment_text: String,
    /// Telegram Stars 支付成功自动发货消息附带的内联按钮（如 VIP 专属群链接 / 下载链接）
    #[serde(default)]
    pub stars_fulfillment_buttons: Vec<Vec<BotInlineButton>>,
    /// Telegram Stars 支付成功后自动将付款客户写入/推进统一 CRM 线索池为「已转化 (converted)」
    #[serde(default)]
    pub stars_auto_crm: bool,
    /// 可选：将客户私聊实时抄送/人工转接到的管理员或内部客服通知群 Chat ID（如 `-100...` 或数字用户 ID）
    #[serde(default)]
    pub admin_forward_chat_id: String,
    /// 客户私聊转接模式：`"off"`（关闭）| `"unmatched"`（仅未命中静态规则的真实咨询）| `"all"`（全部私聊来信）
    #[serde(default)]
    pub admin_forward_mode: String,
    /// 私聊常驻底部快捷键盘（`ReplyKeyboardMarkup`，最多 6 行 × 4 列；用户 `/start` 时自动挂载，也可一键群发推送/更新）
    #[serde(default)]
    pub persistent_keyboard: Vec<Vec<String>>,
    /// 底部常驻快捷键盘输入框占位提示语（Telegram `input_field_placeholder`，最长 64 字符）
    #[serde(default)]
    pub persistent_keyboard_placeholder: String,
    /// 开启频道新帖（`channel_post`）自动挂载内联 CTA 按钮（原帖已带自定义按钮时自动跳过，防覆盖广播按钮）
    #[serde(default)]
    pub channel_auto_buttons_enabled: bool,
    /// 频道新帖自动挂载的多行内联按钮（需将 Bot 设为频道管理员并授予编辑消息权限）
    #[serde(default)]
    pub channel_auto_buttons: Vec<Vec<BotInlineButton>>,
    /// 频道新帖自动贴上的标准 Emoji 表情反应（如 `🔥` / `👍` / `❤`，留空关闭）
    #[serde(default)]
    pub channel_auto_react_emoji: String,
    /// Bot 人工/AI 正常工作时段起始（本地时间 `HH:MM`，如 `09:00`；留空表示 7×24 全天值班）
    #[serde(default)]
    pub duty_active_start: String,
    /// Bot 人工/AI 正常工作时段结束（本地时间 `HH:MM`，如 `22:00`，支持跨午夜窗口）
    #[serde(default)]
    pub duty_active_end: String,
    /// 非工作时段未命中静态规则时自动发送的离岗值守提示（HTML，支持 Spintax 与 `{first_name}` / `{bot_name}`，留空不启用）
    #[serde(default)]
    pub off_hours_reply_text: String,
    /// 非工作时段离岗提示单用户冷却分钟数（0=不限，默认 30 分钟，上限 1440 分钟防连发刷屏）
    #[serde(default)]
    pub off_hours_cooldown_mins: u32,
    /// `"正常"` | `"Token异常"` | `"待检测"`
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub remark: String,
    #[serde(default)]
    pub total_sent: u64,
    #[serde(default)]
    pub total_received: u64,
    pub created_at: String,
    pub updated_at: String,
}

impl ManagedBotRecord {
    pub fn display_label(&self) -> String {
        if !self.username.is_empty() {
            format!("@{} ({})", self.username, self.name)
        } else if !self.name.is_empty() {
            self.name.clone()
        } else {
            self.id.clone()
        }
    }
}

/// 前端安全视图：严格隐藏明文 Bot Token，附带运行时长轮询状态与订阅者统计。
#[derive(Debug, Clone, Serialize)]
pub struct ManagedBotPublicView {
    pub id: String,
    pub token_masked: String,
    pub has_token: bool,
    pub bot_user_id: i64,
    pub username: String,
    pub name: String,
    pub short_description: String,
    pub description: String,
    pub can_join_groups: bool,
    pub can_read_all_group_messages: bool,
    pub supports_inline_queries: bool,
    pub webhook_url: String,
    pub has_webhook_secret: bool,
    pub webhook_pending_count: i64,
    pub webhook_last_error: String,
    pub polling_enabled: bool,
    pub polling_running: bool,
    pub last_update_id: i64,
    pub commands: Vec<BotCommandItem>,
    pub auto_replies: Vec<BotAutoReplyRule>,
    pub ai_fallback_enabled: bool,
    pub ai_prompt: String,
    pub kb_categories: Vec<String>,
    pub auto_approve_join_requests: bool,
    pub join_request_welcome_text: String,
    pub join_request_welcome_photo_url: String,
    pub join_request_welcome_buttons: Vec<Vec<BotInlineButton>>,
    pub join_request_auto_crm: bool,
    pub group_welcome_enabled: bool,
    pub group_welcome_text: String,
    pub group_welcome_photo_url: String,
    pub group_welcome_buttons: Vec<Vec<BotInlineButton>>,
    pub group_welcome_auto_delete_mins: u64,
    pub group_delete_service_messages: bool,
    pub inline_articles: Vec<BotInlineArticle>,
    pub group_antispam_enabled: bool,
    pub group_antispam_block_links: bool,
    pub group_antispam_whitelist_domains: Vec<String>,
    pub group_antispam_block_forwards: bool,
    pub group_antispam_keywords: Vec<String>,
    pub group_antispam_action: String,
    pub group_antispam_warn_text: String,
    pub group_antispam_warn_auto_delete_mins: u64,
    pub group_antiflood_max_msgs: u32,
    pub group_captcha_enabled: bool,
    pub group_captcha_timeout_mins: u64,
    pub group_captcha_prompt: String,
    pub force_sub_enabled: bool,
    pub force_sub_chat_id: String,
    pub force_sub_invite_url: String,
    pub force_sub_prompt: String,
    pub stars_fulfillment_text: String,
    pub stars_fulfillment_buttons: Vec<Vec<BotInlineButton>>,
    pub stars_auto_crm: bool,
    pub admin_forward_chat_id: String,
    pub admin_forward_mode: String,
    pub persistent_keyboard: Vec<Vec<String>>,
    pub persistent_keyboard_placeholder: String,
    pub channel_auto_buttons_enabled: bool,
    pub channel_auto_buttons: Vec<Vec<BotInlineButton>>,
    pub channel_auto_react_emoji: String,
    pub duty_active_start: String,
    pub duty_active_end: String,
    pub off_hours_reply_text: String,
    pub off_hours_cooldown_mins: u32,
    pub status: String,
    pub last_error: String,
    pub tags: Vec<String>,
    pub remark: String,
    pub total_sent: u64,
    pub total_received: u64,
    pub subscriber_count: usize,
    pub active_subscriber_count: usize,
    pub created_at: String,
    pub updated_at: String,
}

/// Bot 交互过的私聊用户、群组或频道记录（支持自动采集、深链 `/start <payload>` 渠道归因、手动登记、拉黑标记与一键群发广播）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BotSubscriberRecord {
    pub bot_id: String,
    pub chat_id: i64,
    /// `"private"` | `"group"` | `"supergroup"` | `"channel"`
    pub chat_type: String,
    pub title: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub last_text: String,
    /// 用户首次通过深链 `https://t.me/<bot>?start=<payload>` 激活时的推广渠道参数（保留首次归因）
    #[serde(default)]
    pub start_param: String,
    /// 订阅者业务分群标签（支持规则命中自动打标、Stars 付费自动打标及后台手动/批量打标）
    #[serde(default)]
    pub tags: Vec<String>,
    /// 运营自定义备注
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub blocked: bool,
    pub first_seen_at: String,
    pub last_seen_at: String,
}

fn default_true_role() -> bool {
    true
}

fn default_role_invite_daily_limit() -> usize {
    15
}

fn default_role_invite_interval() -> u64 {
    25
}

fn default_role_engage_reaction_emojis() -> Vec<String> {
    vec![
        "👍".to_string(),
        "🔥".to_string(),
        "❤️".to_string(),
        "👏".to_string(),
        "🎉".to_string(),
    ]
}

fn default_role_engage_reaction_prob() -> u8 {
    60
}

fn default_role_engage_msgs_per_run() -> usize {
    2
}

fn default_role_engage_interval_min() -> u64 {
    15
}

fn default_role_engage_interval_max() -> u64 {
    45
}

fn default_role_engage_ctx_msgs() -> usize {
    10
}

fn default_role_collector_lookback_hours() -> u32 {
    24
}

fn default_role_collector_max_items() -> usize {
    10
}

fn default_role_collector_parse_mode() -> String {
    "plain".to_string()
}

fn default_role_invite_multi_group_mode() -> String {
    "round_robin".to_string()
}
fn default_role_collector_review_timeout_action() -> String {
    "publish".to_string()
}
fn default_role_engage_skip_self_n() -> usize {
    2
}

/// 账号业务角色矩阵配置（支持「拉群专员」「气氛活跃员」「每日信息收集员」三类可调度角色）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountRoleProfile {
    pub id: String,
    pub name: String,
    /// `"inviter"`（拉群专员）| `"engager"`（气氛活跃员）| `"collector"`（每日信息收集员）
    pub role_type: String,
    #[serde(default = "default_true_role")]
    pub enabled: bool,
    /// 承担该角色的账号 ID 列表（支持多号错峰协同）
    #[serde(default)]
    pub account_ids: Vec<String>,
    /// 角色人设 / 说话风格 / 编辑视角提示词
    #[serde(default)]
    pub persona_prompt: String,
    /// 负责的目标群组或频道（支持话题群 `topic_id`）
    #[serde(default)]
    pub target_groups: Vec<BroadcastTarget>,
    #[serde(default)]
    pub remark: String,
    /// 全角色通用异常热备替补账号标签（当绑定账号全部掉线/受限时自动从该标签池拉起健康号接管）
    #[serde(default)]
    pub standby_tag: String,

    // ---- 每日定时自动调度 ----
    #[serde(default)]
    pub schedule_enabled: bool,
    /// 每日自动执行时间（`HH:MM`，支持逗号分隔多个时段如 `"09:00,15:00,21:00"`）
    #[serde(default)]
    pub schedule_time: String,
    /// 每日定时随机抖动偏移（±分钟，0–60，防每日分秒不差整点触发暴露自动化特征）
    #[serde(default)]
    pub schedule_jitter_mins: u32,
    /// 可选星期几排班过滤（1=周一…7=周日；留空表示每日执行，如 `[1,2,3,4,5]` 仅工作日）
    #[serde(default)]
    pub schedule_weekdays: Vec<u8>,
    /// 可选活跃时间窗口起（`HH:MM`）
    #[serde(default)]
    pub active_start: String,
    /// 可选活跃时间窗口止（`HH:MM`）
    #[serde(default)]
    pub active_end: String,

    // ---- 1. 拉群专员（inviter）专属配置 ----
    #[serde(default)]
    pub invite_group_link: String,
    #[serde(default)]
    pub invite_targets: Vec<String>,
    #[serde(default)]
    pub invite_lead_tag: String,
    /// 可选：仅拉取处于指定 CRM 状态的线索（如 `["new","contacted","replied"]`；留空则自动排除 `ignored`）
    #[serde(default)]
    pub invite_lead_statuses: Vec<String>,
    /// 跨天自动跳过本角色在该目标群已邀请过或触发隐私拒绝的用户（防白耗拉人配额与 PEER_FLOOD）
    #[serde(default = "default_true_role")]
    pub invite_skip_already_invited: bool,
    /// 拉群成功后自动回写给 CRM 线索的新标签（如 `"已进群"`，留空则仅推进状态为 `contacted`）
    #[serde(default)]
    pub invite_mark_lead_tag: String,
    /// 绑定多个目标群时的切换策略：`"round_robin"`（每次运行轮换下一个群）| `"first"`（仅首个群）
    #[serde(default = "default_role_invite_multi_group_mode")]
    pub invite_multi_group_mode: String,
    /// 多群轮换持久化游标
    #[serde(default)]
    pub invite_group_cursor: usize,
    #[serde(default = "default_role_invite_daily_limit")]
    pub invite_daily_limit: usize,
    #[serde(default = "default_role_invite_interval")]
    pub invite_interval_secs: u64,
    #[serde(default)]
    pub invite_standby_tag: String,
    /// 可选：当被拉目标触发隐私拦截（USER_PRIVACY_RESTRICTED 等）时自动降级发送的私信邀请文案（支持 Spintax）
    #[serde(default)]
    pub invite_fallback_dm_text: String,

    // ---- 2. 气氛活跃员（engager）专属配置 ----
    #[serde(default = "default_true_role")]
    pub engage_use_ai: bool,
    #[serde(default = "default_true_role")]
    pub engage_reply_to_recent: bool,
    /// 多号差异化子人设池（每账号按索引轮换独立子人设，杜绝同组多号口吻雷同）
    #[serde(default)]
    pub engage_persona_pool: Vec<String>,
    /// 双簧协同暖群模式（同群有 ≥2 个健康账号时，后一号自动承接前一号刚发的消息自然接梗）
    #[serde(default)]
    pub engage_duo_mode: bool,
    /// 防自嗨护栏：若群内最近 N 条消息均由本角色矩阵账号发出则跳过本轮发言（0=关闭，默认 2）
    #[serde(default = "default_role_engage_skip_self_n")]
    pub engage_skip_if_self_last_n: usize,
    /// 群热度自适应：若近 X 分钟内群友已有 ≥5 条真实讨论则静默让位，避免强行插话（0=关闭）
    #[serde(default)]
    pub engage_skip_if_recent_busy_mins: u32,
    /// 沉默群精准破冰：仅当群内最近一条消息距今已超过 X 分钟真正冷场时才出手活跃（0=不限制）
    #[serde(default)]
    pub engage_min_silent_mins: u32,
    #[serde(default)]
    pub engage_scripts: Vec<String>,
    #[serde(default = "default_role_engage_reaction_emojis")]
    pub engage_reaction_emojis: Vec<String>,
    #[serde(default = "default_role_engage_reaction_prob")]
    pub engage_reaction_probability: u8,
    #[serde(default = "default_role_engage_msgs_per_run")]
    pub engage_messages_per_run: usize,
    #[serde(default = "default_role_engage_interval_min")]
    pub engage_interval_min: u64,
    #[serde(default = "default_role_engage_interval_max")]
    pub engage_interval_max: u64,
    #[serde(default = "default_role_engage_ctx_msgs")]
    pub engage_context_messages: usize,

    // ---- 3. 每日信息收集员（collector）专属配置 ----
    #[serde(default)]
    pub collector_rss_urls: Vec<String>,
    #[serde(default)]
    pub collector_web_urls: Vec<String>,
    #[serde(default)]
    pub collector_tg_channels: Vec<String>,
    /// 全网热榜平台 ID 列表（TrendRadar / NewsNow 兼容协议，如 weibo / zhihu / baidu / hackernews）
    #[serde(default)]
    pub collector_hotlist_platforms: Vec<String>,
    /// 可选：自定义 NewsNow 兼容热榜 API 根地址（留空使用内置默认公共地址，支持自建防限流）
    #[serde(default)]
    pub collector_hotlist_api_url: String,
    /// 主动定时联网搜索主题词列表（TrendRadar v6.12 web_search 理念：主动全网检索垂直主题）
    #[serde(default)]
    pub collector_search_queries: Vec<String>,
    /// 联网搜索引擎：`"google_news"`（免Key默认）| `"bing_news"`（免Key）| `"tavily"` | `"serper"`
    #[serde(default = "default_role_collector_search_engine")]
    pub collector_search_engine: String,
    /// 可选：Tavily / Serper 联网搜索 API Key（返回给前端和导出时自动脱敏）
    #[serde(default)]
    pub collector_search_api_key: String,
    /// 报告推送模式：`"incremental"`（增量监控快讯，零新增静默）| `"current"`（当前在榜热点）| `"daily"`（当日全量汇总日报）
    #[serde(default = "default_role_collector_report_mode")]
    pub collector_report_mode: String,
    /// 信息筛选方式：`"keyword"`（静态词法）| `"ai"`（自然语言 AI 语义打分筛选）| `"hybrid"`（词法初筛 + AI 语义精评）
    #[serde(default = "default_role_collector_filter_method")]
    pub collector_filter_method: String,
    /// AI 语义兴趣画像（自然语言描述关注方向与排除偏好，配合 `collector_ai_min_score` 过滤）
    #[serde(default)]
    pub collector_ai_interests: String,
    /// AI 语义筛选最低相关度阈值（0.0–1.0，默认 0.65）
    #[serde(default = "default_role_collector_ai_min_score")]
    pub collector_ai_min_score: f64,
    /// TrendRadar 风格高级关键词规则（支持 `[GLOBAL_FILTER]`、`[WORD_GROUPS]`、`[主题分组]`、`+必选词`、`!排除词`、`/正则/ => 别名`、`@单组上限`）
    #[serde(default)]
    pub collector_keyword_rules: String,
    /// 简报展示维度：`"keyword"`（按主题关键词分组）| `"platform"`（按来源平台分组）
    #[serde(default = "default_role_collector_display_mode")]
    pub collector_display_mode: String,
    /// 在 `daily` / `current` 模式下是否置顶独立展示「🆕 本轮新增热点」专区（默认 true）
    #[serde(default = "default_true_role")]
    pub collector_show_new_section: bool,
    /// 独立大盘风向标热榜平台（不受关键词/AI 过滤，固定附在简报底部防信息茧房，最多 3 站）
    #[serde(default)]
    pub collector_standalone_platforms: Vec<String>,
    /// 独立大盘风向标每个平台展示的前 N 条（默认 3，范围 1–10）
    #[serde(default = "default_role_collector_standalone_top_n")]
    pub collector_standalone_top_n: usize,
    #[serde(default)]
    pub collector_keywords: Vec<String>,
    /// 排除关键词黑名单（命中标题或摘要即剔除，如 广告 / 招聘 / 抽奖）
    #[serde(default)]
    pub collector_exclude_keywords: Vec<String>,
    /// 热点高位排名高亮阈值（名次 ≤ 此值自动标注 🔥，默认 5）
    #[serde(default = "default_role_collector_rank_threshold")]
    pub collector_rank_threshold: usize,
    /// 多维排序权重：排名分权重（默认 0.6）
    #[serde(default = "default_role_collector_weight_rank")]
    pub collector_weight_rank: f64,
    /// 多维排序权重：跨源/多轮频次分权重（默认 0.3）
    #[serde(default = "default_role_collector_weight_frequency")]
    pub collector_weight_frequency: f64,
    /// 多维排序权重：高位热度/时效分权重（默认 0.1）
    #[serde(default = "default_role_collector_weight_hotness")]
    pub collector_weight_hotness: f64,
    #[serde(default = "default_role_collector_lookback_hours")]
    pub collector_lookback_hours: u32,
    #[serde(default = "default_role_collector_max_items")]
    pub collector_max_items: usize,
    #[serde(default = "default_true_role")]
    pub collector_use_ai: bool,
    /// AI 研判分析风格：`"digest"`（标准早报精选）| `"sentiment"`（舆情利好/利空情绪研判）| `"trend"`（趋势脉络与跨源共振）| `"translate_zh"`（外文热点精译中文）
    #[serde(default = "default_role_collector_ai_analysis_mode")]
    pub collector_ai_analysis_mode: String,
    #[serde(default)]
    pub collector_digest_prompt: String,
    #[serde(default)]
    pub collector_header_title: String,
    #[serde(default = "default_role_collector_parse_mode")]
    pub collector_parse_mode: String,
    #[serde(default)]
    pub collector_silent: bool,
    #[serde(default = "default_true_role")]
    pub collector_no_webpage: bool,
    #[serde(default)]
    pub collector_pin_after_send: bool,
    /// 先审后发草稿模式：抓取整理后先进入待审草稿箱，由运营审核/微调后再一键发布至全部目标群
    #[serde(default)]
    pub collector_review_mode: bool,
    /// 发布后同步推送一份结构化事件到系统出站 Webhook
    #[serde(default)]
    pub collector_notify_webhook: bool,
    /// 可选：发布后同步转发给指定托管 Telegram Bot 的活跃订阅者（留空不启用）
    #[serde(default)]
    pub collector_notify_bot_id: String,
    /// 可选：发布后同步推送至指定的全渠道社媒收件箱 ID 列表（企微群机器人 / QQ / WhatsApp / LINE 等）
    #[serde(default)]
    pub collector_notify_omni_inbox_ids: Vec<String>,
    /// 可选：每日简报附带的公网 HTTPS 封面头图 URL（留空发纯文）
    #[serde(default)]
    pub collector_cover_image_url: String,
    /// 可选：收集员发完日报后自动接力唤醒的气氛活跃员角色 ID（留空不联动）
    #[serde(default)]
    pub collector_followup_role_id: String,
    /// 收集员发完日报后延迟多少秒再唤醒气氛活跃员暖场（默认 180 秒，范围 30–1800）
    #[serde(default = "default_role_collector_followup_delay")]
    pub collector_followup_delay_secs: u64,
    /// 先审后发草稿超时兜底：草稿生成后超过 N 分钟仍未人工处理即自动执行兜底动作（0=一直等待人工，上限 2880）
    #[serde(default)]
    pub collector_review_timeout_mins: u32,
    /// 超时兜底动作：`"publish"`（按原稿自动发布）| `"discard"`（作废）
    #[serde(default = "default_role_collector_review_timeout_action")]
    pub collector_review_timeout_action: String,

    // ---- 运行态统计 ----
    #[serde(default)]
    pub last_run_at: String,
    #[serde(default)]
    pub last_run_slot: String,
    #[serde(default)]
    pub last_status: String,
    #[serde(default)]
    pub total_runs: u64,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl Default for AccountRoleProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            role_type: "engager".to_string(),
            enabled: true,
            account_ids: Vec::new(),
            persona_prompt: String::new(),
            target_groups: Vec::new(),
            remark: String::new(),
            standby_tag: String::new(),
            schedule_enabled: false,
            schedule_time: String::new(),
            schedule_jitter_mins: 0,
            schedule_weekdays: Vec::new(),
            active_start: String::new(),
            active_end: String::new(),
            invite_group_link: String::new(),
            invite_targets: Vec::new(),
            invite_lead_tag: String::new(),
            invite_lead_statuses: Vec::new(),
            invite_skip_already_invited: true,
            invite_mark_lead_tag: String::new(),
            invite_multi_group_mode: default_role_invite_multi_group_mode(),
            invite_group_cursor: 0,
            invite_daily_limit: default_role_invite_daily_limit(),
            invite_interval_secs: default_role_invite_interval(),
            invite_standby_tag: String::new(),
            invite_fallback_dm_text: String::new(),
            engage_use_ai: true,
            engage_reply_to_recent: true,
            engage_persona_pool: Vec::new(),
            engage_duo_mode: false,
            engage_skip_if_self_last_n: default_role_engage_skip_self_n(),
            engage_skip_if_recent_busy_mins: 0,
            engage_min_silent_mins: 0,
            engage_scripts: Vec::new(),
            engage_reaction_emojis: default_role_engage_reaction_emojis(),
            engage_reaction_probability: default_role_engage_reaction_prob(),
            engage_messages_per_run: default_role_engage_msgs_per_run(),
            engage_interval_min: default_role_engage_interval_min(),
            engage_interval_max: default_role_engage_interval_max(),
            engage_context_messages: default_role_engage_ctx_msgs(),
            collector_rss_urls: Vec::new(),
            collector_web_urls: Vec::new(),
            collector_tg_channels: Vec::new(),
            collector_hotlist_platforms: Vec::new(),
            collector_hotlist_api_url: String::new(),
            collector_search_queries: Vec::new(),
            collector_search_engine: default_role_collector_search_engine(),
            collector_search_api_key: String::new(),
            collector_report_mode: default_role_collector_report_mode(),
            collector_filter_method: default_role_collector_filter_method(),
            collector_ai_interests: String::new(),
            collector_ai_min_score: default_role_collector_ai_min_score(),
            collector_keyword_rules: String::new(),
            collector_display_mode: default_role_collector_display_mode(),
            collector_show_new_section: true,
            collector_standalone_platforms: Vec::new(),
            collector_standalone_top_n: default_role_collector_standalone_top_n(),
            collector_keywords: Vec::new(),
            collector_exclude_keywords: Vec::new(),
            collector_rank_threshold: default_role_collector_rank_threshold(),
            collector_weight_rank: default_role_collector_weight_rank(),
            collector_weight_frequency: default_role_collector_weight_frequency(),
            collector_weight_hotness: default_role_collector_weight_hotness(),
            collector_lookback_hours: default_role_collector_lookback_hours(),
            collector_max_items: default_role_collector_max_items(),
            collector_use_ai: true,
            collector_ai_analysis_mode: default_role_collector_ai_analysis_mode(),
            collector_digest_prompt: String::new(),
            collector_header_title: String::new(),
            collector_parse_mode: default_role_collector_parse_mode(),
            collector_silent: false,
            collector_no_webpage: true,
            collector_pin_after_send: false,
            collector_review_mode: false,
            collector_notify_webhook: false,
            collector_notify_bot_id: String::new(),
            collector_notify_omni_inbox_ids: Vec::new(),
            collector_cover_image_url: String::new(),
            collector_followup_role_id: String::new(),
            collector_followup_delay_secs: default_role_collector_followup_delay(),
            collector_review_timeout_mins: 0,
            collector_review_timeout_action: default_role_collector_review_timeout_action(),
            last_run_at: String::new(),
            last_run_slot: String::new(),
            last_status: String::new(),
            total_runs: 0,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }
}

/// 信息收集员「先审后发」待审核简报草稿记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleDigestDraft {
    pub id: String,
    pub role_id: String,
    pub role_name: String,
    pub digest_text: String,
    pub parse_mode: String,
    pub item_count: usize,
    pub used_ai: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub target_groups: Vec<BroadcastTarget>,
    #[serde(default)]
    pub sent_fingerprints: Vec<String>,
    /// `"pending"` | `"published"` | `"discarded"`
    pub status: String,
    pub created_at: String,
    #[serde(default)]
    pub published_at: String,
    /// 审核超时兜底策略已自动处理（自动发布或作废）的时间戳；非空表示不再重复自动处理
    #[serde(default)]
    pub auto_action_at: String,
}

/// 信息收集员单个来源的健康度追踪记录（用于标红长期 404/超时失效的 RSS/网页/TG 源）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoleSourceHealthRecord {
    pub source_key: String,
    /// `"rss"` | `"web"` | `"telegram"`
    pub source_kind: String,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub last_ok_at: String,
    #[serde(default)]
    pub last_error_at: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub last_item_count: usize,
}

/// 信息收集员单条抓取摘要（供预览、多维热度排序、演化追踪与 AI 日报合成共用）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CollectedInfoItem {
    /// `"rss"` | `"web"` | `"telegram"` | `"hotlist"` | `"search"`
    pub source_kind: String,
    pub source_label: String,
    pub title: String,
    pub summary: String,
    pub url: String,
    pub published_at: String,
    pub published_ts: i64,
    /// 命中的主题分组名称（来自 TrendRadar `[主题]` / `=> 别名` 或 AI 语义分类，留空表示未分组）
    #[serde(default)]
    pub topic_group: String,
    /// 热榜平台上的当前名次（1-based，非榜单源为 `None`）
    #[serde(default)]
    pub rank: Option<usize>,
    /// 上一轮抓取时的名次（用于计算名次飙升/回落趋势）
    #[serde(default)]
    pub prev_rank: Option<usize>,
    /// 排名变化值（`prev_rank - rank`，正数表示上升/飙升，负数表示回落）
    #[serde(default)]
    pub rank_delta: Option<i32>,
    /// 当日首次发现时间（`HH:MM`）
    #[serde(default)]
    pub first_seen_at: String,
    /// 当日累计上榜/出现轮次
    #[serde(default)]
    pub appearances: usize,
    /// 原始热度展示文本（如 `328万热度` / `1420 stars`）
    #[serde(default)]
    pub hot_value: String,
    /// 多维加权综合热度分（0.0–100.0+，按排名/跨源频次/热度时效综合计算）
    #[serde(default)]
    pub hot_score: f64,
    /// 跨平台/跨轮次出现共振次数（≥2 表示多个信源同时在榜）
    #[serde(default)]
    pub cross_source_count: usize,
    /// 本轮是否为首次出现的新增热点（`🆕`）
    #[serde(default)]
    pub is_new: bool,
    /// 是否命中高位排名高亮阈值（`rank <= rank_threshold`，`🔥`）
    #[serde(default)]
    pub is_top_rank: bool,
    /// AI 语义筛选打分（0.0–1.0，仅 `ai`/`hybrid` 筛选模式填充）
    #[serde(default)]
    pub ai_relevance_score: Option<f64>,
    /// AI 语义筛选简评理由
    #[serde(default)]
    pub ai_reason: String,
    /// 是否属于底部无过滤「🌍 全网大盘风向标」专区条目
    #[serde(default)]
    pub is_standalone: bool,
}

/// 信息收集员当日累计快照条目（支撑 TrendRadar `daily` 汇总模式、频次权重与排名演化轨迹）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleDailyPoolEntry {
    pub fingerprint: String,
    #[serde(default = "default_one_usize")]
    pub appearances: usize,
    #[serde(default)]
    pub best_rank: Option<usize>,
    #[serde(default)]
    pub prev_rank: Option<usize>,
    #[serde(default)]
    pub last_rank: Option<usize>,
    #[serde(default)]
    pub first_seen_at: String,
    /// 当日最近最多 12 个 `(HH:MM, rank)` 排名轨迹点
    #[serde(default)]
    pub rank_history: Vec<(String, usize)>,
    pub item: CollectedInfoItem,
}

/// 单个信息收集员当日快照桶。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoleDailyPoolBucket {
    pub date: String,
    #[serde(default)]
    pub entries: Vec<RoleDailyPoolEntry>,
}

/// 历史情报归档记录（保留近 14–30 天，支撑站内全文检索、话题生命周期走势图与 AI 专题周报）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoleIntelArchiveEntry {
    pub id: String,
    pub role_id: String,
    pub role_name: String,
    /// 采集归档日期（`YYYY-MM-DD`）
    pub date: String,
    pub fingerprint: String,
    pub source_kind: String,
    pub source_label: String,
    #[serde(default)]
    pub topic_group: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub best_rank: Option<usize>,
    #[serde(default)]
    pub last_rank: Option<usize>,
    #[serde(default)]
    pub rank_delta: Option<i32>,
    #[serde(default)]
    pub hot_value: String,
    #[serde(default)]
    pub hot_score: f64,
    #[serde(default)]
    pub cross_source_count: usize,
    #[serde(default = "default_one_usize")]
    pub appearances: usize,
    #[serde(default)]
    pub ai_relevance_score: Option<f64>,
    #[serde(default)]
    pub first_seen_at: String,
    #[serde(default)]
    pub last_seen_at: String,
}

fn default_one_usize() -> usize {
    1
}

fn default_role_collector_search_engine() -> String {
    "google_news".to_string()
}

fn default_role_collector_filter_method() -> String {
    "keyword".to_string()
}

fn default_role_collector_ai_min_score() -> f64 {
    0.65
}

fn default_role_collector_display_mode() -> String {
    "keyword".to_string()
}

fn default_role_collector_standalone_top_n() -> usize {
    3
}

fn default_role_collector_report_mode() -> String {
    "incremental".to_string()
}

fn default_role_collector_rank_threshold() -> usize {
    5
}

fn default_role_collector_weight_rank() -> f64 {
    0.6
}

fn default_role_collector_weight_frequency() -> f64 {
    0.3
}

fn default_role_collector_weight_hotness() -> f64 {
    0.1
}

fn default_role_collector_ai_analysis_mode() -> String {
    "digest".to_string()
}

fn default_role_collector_followup_delay() -> u64 {
    180
}

/// 持久化托管 Bot 双向客服对话消息记录（跨重启留存，支持未读角标与按会话气泡展示）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotChatMessageRecord {
    pub id: String,
    pub bot_id: String,
    pub chat_id: i64,
    #[serde(default)]
    pub chat_title: String,
    #[serde(default)]
    pub username: String,
    /// `"in"`（客户来信）| `"out"`（Bot 自动/AI/客服发出）
    pub direction: String,
    #[serde(default)]
    pub sender_name: String,
    /// `"message"` | `"callback"` | `"command"` | `"auto_reply"` | `"ai_reply"` | `"agent_reply"` | `"payment"` | `"join_request"`
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub media_label: String,
    #[serde(default)]
    pub tg_message_id: Option<i64>,
    #[serde(default)]
    pub read: bool,
    pub created_at: String,
}

/// 托管 Bot 双向客服对话台会话列表摘要项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotChatThreadSummary {
    pub bot_id: String,
    pub bot_name: String,
    pub bot_username: String,
    pub chat_id: i64,
    pub chat_title: String,
    pub username: String,
    pub chat_type: String,
    pub tags: Vec<String>,
    pub blocked: bool,
    pub unread_count: usize,
    pub last_message: String,
    pub last_direction: String,
    pub last_at: String,
    pub message_count: usize,
}

/// 自动回复「未命中高频盲区问题」聚合记录（用于驱动 FAQ 知识库补全与新关键词规则沉淀）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoReplyUnmatchedEntry {
    pub norm_key: String,
    pub sample_text: String,
    pub hit_count: u64,
    #[serde(default)]
    pub scene: String,
    #[serde(default)]
    pub last_sender: String,
    #[serde(default)]
    pub last_account_id: String,
    #[serde(default)]
    pub last_account_label: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
}

/// 7×24 频道搬运监听源运行健康度与产出/断更追踪记录（持久化于 `meta.relay_source_health_json`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RelaySourceHealthRecord {
    pub source_key: String,
    pub group_id: i64,
    #[serde(default)]
    pub topic_id: Option<i32>,
    #[serde(default)]
    pub group_title: String,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub account_label: String,
    #[serde(default)]
    pub relayed_count: u64,
    #[serde(default)]
    pub skipped_count: u64,
    #[serde(default)]
    pub consecutive_errors: u32,
    #[serde(default)]
    pub last_post_at: String,
    #[serde(default)]
    pub last_checked_at: String,
    #[serde(default)]
    pub last_error: String,
}

/// 纯函数：生成频道搬运监听源唯一健康度键（普通群/频道为 `"{group_id}"`，论坛子话题为 `"{group_id}:{topic_id}"`）。
pub fn relay_source_health_key(group_id: i64, topic_id: Option<i32>) -> String {
    match topic_id.filter(|&t| t > 0) {
        Some(tid) => format!("{group_id}:{tid}"),
        None => group_id.to_string(),
    }
}

/// 纯函数：将客户未命中的提问文本清洗为去噪聚合键（过滤纯符号/单字口头禅/纯链接，折叠空白并转小写）。
pub fn normalize_unmatched_query_key(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower_trim = trimmed.to_ascii_lowercase();
    if (lower_trim.starts_with("http://") || lower_trim.starts_with("https://"))
        && !trimmed.contains(char::is_whitespace)
    {
        return None;
    }
    let meaningful_chars = trimmed
        .chars()
        .filter(|c| c.is_alphanumeric())
        .count();
    if meaningful_chars < 2 || trimmed.chars().all(|c| c.is_ascii_digit() || c.is_whitespace()) {
        return None;
    }
    let collapsed: String = trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .chars()
        .take(64)
        .collect();
    let bare = collapsed
        .trim_matches(|c: char| !c.is_alphanumeric())
        .trim();
    if matches!(
        bare,
        "ok" | "okay"
            | "hi"
            | "hey"
            | "hello"
            | "yes"
            | "no"
            | "thx"
            | "thanks"
            | "thank you"
            | "好的"
            | "好滴"
            | "收到"
            | "谢谢"
            | "多谢"
            | "感谢"
            | "嗯嗯"
            | "哦哦"
            | "哈哈"
    ) {
        return None;
    }
    if collapsed.chars().count() < 2 {
        None
    } else {
        Some(collapsed)
    }
}

// ======================== 全渠道社媒与统一收件箱（Chatwoot 架构参考） ========================

/// 全渠道社媒与通讯接入类型（参考 Chatwoot `Channel::*` 多态模型 + 企微/QQ 生态扩展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OmniChannelType {
    /// WhatsApp Business Cloud API (Meta Graph API)
    Whatsapp,
    /// Facebook Messenger (Meta Page Messaging API)
    Facebook,
    /// Instagram Direct Messages (Meta IG Messaging API)
    Instagram,
    /// LINE Messaging API
    Line,
    /// TikTok Business Messaging API
    Tiktok,
    /// X (Twitter) Direct Messages v2
    Twitter,
    /// 企业微信（自建应用 / 微信客服 / 群机器人 Webhook）
    Wecom,
    /// QQ 官方开放平台机器人 v2（单聊 / 群聊 / 频道）
    QqOfficial,
    /// QQ OneBot v11 协议网关（NapCat / Lagrange / LLOneBot 等）
    QqOnebot,
    /// 官网实时在线客服小组件（Chatwoot WebWidget 同款，一行 JS 嵌入）
    WebWidget,
    /// 自定义双向 API 万能通道（Chatwoot Channel::Api 同款，可桥接个人微信/公众号/飞书/钉钉/App）
    #[default]
    CustomApi,
}

impl OmniChannelType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Whatsapp => "whatsapp",
            Self::Facebook => "facebook",
            Self::Instagram => "instagram",
            Self::Line => "line",
            Self::Tiktok => "tiktok",
            Self::Twitter => "twitter",
            Self::Wecom => "wecom",
            Self::QqOfficial => "qq_official",
            Self::QqOnebot => "qq_onebot",
            Self::WebWidget => "web_widget",
            Self::CustomApi => "custom_api",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Whatsapp => "WhatsApp Business",
            Self::Facebook => "Facebook Messenger",
            Self::Instagram => "Instagram Direct",
            Self::Line => "LINE",
            Self::Tiktok => "TikTok Business",
            Self::Twitter => "X (Twitter) DM",
            Self::Wecom => "企业微信 / 微信客服",
            Self::QqOfficial => "QQ 官方机器人",
            Self::QqOnebot => "QQ OneBot v11",
            Self::WebWidget => "官网在线客服组件",
            Self::CustomApi => "自定义 API 通道",
        }
    }

    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "whatsapp" | "wa" => Some(Self::Whatsapp),
            "facebook" | "messenger" | "fb" => Some(Self::Facebook),
            "instagram" | "ig" => Some(Self::Instagram),
            "line" => Some(Self::Line),
            "tiktok" | "tt" => Some(Self::Tiktok),
            "twitter" | "x" => Some(Self::Twitter),
            "wecom" | "wechat_work" | "wxwork" | "wechat" => Some(Self::Wecom),
            "qq_official" | "qq_bot" | "qq" => Some(Self::QqOfficial),
            "qq_onebot" | "onebot" | "onebot11" => Some(Self::QqOnebot),
            "web_widget" | "widget" | "website" | "web" => Some(Self::WebWidget),
            "custom_api" | "api" | "custom" => Some(Self::CustomApi),
            _ => None,
        }
    }
}

/// 单个全渠道收件箱（Inbox）的平台专属连接凭据与展示配置（所有敏感密钥对外响应一律脱敏）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OmniInboxConfig {
    /// WhatsApp Phone Number ID
    #[serde(default)]
    pub phone_number_id: String,
    /// Facebook Page ID
    #[serde(default)]
    pub page_id: String,
    /// Instagram Business Account ID
    #[serde(default)]
    pub ig_account_id: String,
    /// TikTok Business ID
    #[serde(default)]
    pub business_id: String,
    /// X (Twitter) 自身用户 ID 或 LINE Channel ID
    #[serde(default)]
    pub account_id: String,
    /// 平台访问令牌（Meta Access Token / LINE Channel Access Token / TikTok Access Token / X Bearer / OneBot Token / Custom API Outbound Token）
    #[serde(default)]
    pub access_token: String,
    /// 平台签名密钥（Meta App Secret / LINE Channel Secret / TikTok Client Secret / X Consumer Secret / QQ Client Secret / OneBot Secret / Custom API HMAC Secret）
    #[serde(default)]
    pub app_secret: String,
    /// Webhook 验证令牌（Meta `hub.verify_token` / 企业微信回调 Token / Custom API 入站校验 Token）
    #[serde(default)]
    pub verify_token: String,
    /// 企业微信 CorpID
    #[serde(default)]
    pub corp_id: String,
    /// 企业微信 AgentID 或 QQ 官方 Bot AppID
    #[serde(default)]
    pub agent_id: String,
    /// 企业微信 43 位 Base64 `EncodingAESKey`
    #[serde(default)]
    pub encoding_aes_key: String,
    /// 企业微信「微信客服」账号 `open_kfid`（可选，填写后自动走 `kf/send_msg` 直连外部个人微信客户）
    #[serde(default)]
    pub open_kfid: String,
    /// 企业微信群机器人 Webhook URL 或 Custom API 出站回调 URL
    #[serde(default)]
    pub webhook_url: String,
    /// OneBot HTTP API 地址（如 `http://127.0.0.1:3000`）或自定义上游 API 基址
    #[serde(default)]
    pub api_base: String,
    /// 官网在线客服组件公开嵌入令牌（创建 WebWidget 通道时自动生成 32 位随机 Hex）
    #[serde(default)]
    pub widget_token: String,
    /// 官网在线客服组件主题色（默认 `#0d8a72`）
    #[serde(default)]
    pub widget_accent_color: String,
    /// 官网在线客服组件顶部标题
    #[serde(default)]
    pub widget_title: String,
    /// 官网在线客服组件欢迎副标题
    #[serde(default)]
    pub widget_welcome_text: String,
    /// 官网在线客服组件允许嵌入的来源域名白名单（留空表示允许任意网站嵌入）
    #[serde(default)]
    pub widget_allowed_origins: Vec<String>,
    /// QQ 官方机器人沙箱环境开关
    #[serde(default)]
    pub sandbox: bool,
}

impl OmniInboxConfig {
    /// 生成不含明文密钥的前端只读脱敏视图。
    pub fn redacted_summary(&self) -> OmniInboxConfigView {
        OmniInboxConfigView {
            phone_number_id: self.phone_number_id.clone(),
            page_id: self.page_id.clone(),
            ig_account_id: self.ig_account_id.clone(),
            business_id: self.business_id.clone(),
            account_id: self.account_id.clone(),
            has_access_token: !self.access_token.trim().is_empty(),
            has_app_secret: !self.app_secret.trim().is_empty(),
            has_verify_token: !self.verify_token.trim().is_empty(),
            verify_token_hint: mask_short_hint(&self.verify_token),
            corp_id: self.corp_id.clone(),
            agent_id: self.agent_id.clone(),
            has_encoding_aes_key: !self.encoding_aes_key.trim().is_empty(),
            open_kfid: self.open_kfid.clone(),
            webhook_url: self.webhook_url.clone(),
            api_base: self.api_base.clone(),
            widget_token: self.widget_token.clone(),
            widget_accent_color: if self.widget_accent_color.trim().is_empty() {
                "#0d8a72".to_string()
            } else {
                self.widget_accent_color.clone()
            },
            widget_title: self.widget_title.clone(),
            widget_welcome_text: self.widget_welcome_text.clone(),
            widget_allowed_origins: self.widget_allowed_origins.clone(),
            sandbox: self.sandbox,
        }
    }
}

fn mask_short_hint(secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 6 {
        "******".to_string()
    } else {
        let head: String = chars.iter().take(3).collect();
        let tail: String = chars.iter().skip(chars.len() - 3).collect();
        format!("{head}…{tail}")
    }
}

/// 面向前端展示的全渠道收件箱脱敏配置视图。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OmniInboxConfigView {
    pub phone_number_id: String,
    pub page_id: String,
    pub ig_account_id: String,
    pub business_id: String,
    pub account_id: String,
    pub has_access_token: bool,
    pub has_app_secret: bool,
    pub has_verify_token: bool,
    pub verify_token_hint: String,
    pub corp_id: String,
    pub agent_id: String,
    pub has_encoding_aes_key: bool,
    pub open_kfid: String,
    pub webhook_url: String,
    pub api_base: String,
    pub widget_token: String,
    pub widget_accent_color: String,
    pub widget_title: String,
    pub widget_welcome_text: String,
    pub widget_allowed_origins: Vec<String>,
    pub sandbox: bool,
}

fn default_true_omni() -> bool {
    true
}

fn default_ai_cooldown_15() -> u64 {
    15
}

fn default_assign_mode_none() -> String {
    "none".to_string()
}

/// 全渠道社媒收件箱（对应 Chatwoot `Inbox` + `Channel` 实例）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniInbox {
    pub id: String,
    pub name: String,
    pub channel_type: OmniChannelType,
    #[serde(default = "default_true_omni")]
    pub enabled: bool,
    #[serde(default)]
    pub config: OmniInboxConfig,
    /// RBAC 多租户分组标签（子账号仅可访问命中 `allowed_tags` 的收件箱与会话）
    #[serde(default)]
    pub tags: Vec<String>,
    /// 新会话首条入站自动欢迎语开关
    #[serde(default)]
    pub greeting_enabled: bool,
    #[serde(default)]
    pub greeting_message: String,
    /// 工作时段开关与非工作时段自动离岗回复（Chatwoot Working Hours）
    #[serde(default)]
    pub working_hours_enabled: bool,
    #[serde(default)]
    pub working_hours_start: String,
    #[serde(default)]
    pub working_hours_end: String,
    #[serde(default)]
    pub out_of_office_message: String,
    /// 新会话自动分派策略：`"none"` | `"round_robin"` | `"specific"`
    #[serde(default = "default_assign_mode_none")]
    pub auto_assign_mode: String,
    #[serde(default)]
    pub auto_assign_agent: String,
    /// 是否启用 Asp 企业知识库 + AI 大模型自动客服兜底回复
    #[serde(default)]
    pub ai_auto_reply_enabled: bool,
    #[serde(default)]
    pub ai_prompt: String,
    #[serde(default)]
    pub kb_categories: Vec<String>,
    #[serde(default = "default_ai_cooldown_15")]
    pub ai_cooldown_secs: u64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub last_event_at: String,
    #[serde(default)]
    pub total_received: u64,
    #[serde(default)]
    pub total_sent: u64,
    pub created_at: String,
    pub updated_at: String,
}

impl OmniInbox {
    /// 统一判定全渠道收件箱是否处于凭证/连通异常状态（兼容中文「异常/失败」、英文 `error` 以及非空 `last_error`）。
    pub fn is_error_status(&self) -> bool {
        let st = self.status.trim();
        st.eq_ignore_ascii_case("error")
            || st.contains("异常")
            || st.contains("失败")
            || !self.last_error.trim().is_empty()
    }
}

/// 面向前端展示的脱敏收件箱视图（附带计算好的回调 Webhook 路径与未读会话数）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniInboxView {
    pub id: String,
    pub name: String,
    pub channel_type: OmniChannelType,
    pub channel_label: String,
    pub enabled: bool,
    pub config: OmniInboxConfigView,
    pub tags: Vec<String>,
    pub greeting_enabled: bool,
    pub greeting_message: String,
    pub working_hours_enabled: bool,
    pub working_hours_start: String,
    pub working_hours_end: String,
    pub out_of_office_message: String,
    pub auto_assign_mode: String,
    pub auto_assign_agent: String,
    pub ai_auto_reply_enabled: bool,
    pub ai_prompt: String,
    pub kb_categories: Vec<String>,
    pub ai_cooldown_secs: u64,
    pub status: String,
    pub last_error: String,
    pub last_event_at: String,
    pub total_received: u64,
    pub total_sent: u64,
    pub webhook_path: String,
    pub open_conversations: usize,
    pub unread_messages: u64,
    pub created_at: String,
    pub updated_at: String,
}

/// 全渠道统一客户档案（对应 Chatwoot `Contact`，支持跨多个社媒渠道身份归并与自定义属性）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniContact {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub avatar_url: String,
    #[serde(default)]
    pub company: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub note: String,
    /// Chatwoot Custom Attributes（如订单号、VIP等级、来源广告等结构化键值对）
    #[serde(default)]
    pub custom_attributes: std::collections::HashMap<String, String>,
    /// 统一 CRM 漏斗阶段：`"new"` | `"contacted"` | `"replied"` | `"converted"` | `"ignored"`
    #[serde(default = "default_lead_status")]
    pub crm_status: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 客户与具体社媒收件箱的外部身份桥接记录（对应 Chatwoot `ContactInbox`，以字符串 `source_id` 兼容任意平台 ID）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniContactInbox {
    pub id: String,
    pub contact_id: String,
    pub inbox_id: String,
    pub channel_type: OmniChannelType,
    /// 外部平台唯一标识（WhatsApp 手机号、Meta PSID/IGSID、LINE userId、企微 userid/external_userid、QQ openid/群号、Web 访客 ID 等）
    pub source_id: String,
    #[serde(default)]
    pub handle: String,
    pub created_at: String,
    pub updated_at: String,
}

fn default_conv_status_open() -> String {
    "open".to_string()
}

fn default_conv_priority_none() -> String {
    "none".to_string()
}

/// 全渠道统一会话状态机（对应 Chatwoot `Conversation`：open/pending/snoozed/resolved + 优先级 + 标签 + SLA + CSAT）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniConversation {
    pub id: String,
    pub inbox_id: String,
    pub channel_type: OmniChannelType,
    pub contact_id: String,
    pub contact_inbox_id: String,
    pub source_id: String,
    /// `"open"` | `"pending"` | `"snoozed"` | `"resolved"`
    #[serde(default = "default_conv_status_open")]
    pub status: String,
    /// `"none"` | `"low"` | `"medium"` | `"high"` | `"urgent"`
    #[serde(default = "default_conv_priority_none")]
    pub priority: String,
    #[serde(default)]
    pub assignee: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub unread_count: u32,
    /// 延后唤醒时间（`YYYY-MM-DD HH:MM`，到期由后台调度器自动重开为 `open`）
    #[serde(default)]
    pub snooze_until: String,
    /// 首次响应时间（计算 First Response Time SLA）
    #[serde(default)]
    pub first_reply_at: String,
    #[serde(default)]
    pub last_incoming_at: String,
    #[serde(default)]
    pub last_message_at: String,
    #[serde(default)]
    pub last_message_preview: String,
    #[serde(default)]
    pub last_ai_replied_at: i64,
    /// 客户满意度评分（Chatwoot CSAT 1–5 分）
    #[serde(default)]
    pub csat_rating: Option<u8>,
    #[serde(default)]
    pub csat_feedback: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 全渠道消息附件元数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniAttachment {
    /// `"image"` | `"video"` | `"audio"` | `"file"` | `"location"`
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mime_type: String,
}

/// 全渠道统一消息记录（对应 Chatwoot `Message`，支持客户来信、坐席/AI 回复、内部私密备注与系统动态）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniMessage {
    pub id: String,
    pub conversation_id: String,
    pub inbox_id: String,
    /// `"incoming"` | `"outgoing"` | `"private_note"` | `"activity"`
    pub message_type: String,
    /// `"contact"` | `"agent"` | `"bot"` | `"system"`
    pub sender_type: String,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<OmniAttachment>,
    /// 外部平台消息 ID（用于 Webhook 重试幂等去重）
    #[serde(default)]
    pub external_msg_id: String,
    /// `"sent"` | `"delivered"` | `"failed"` | `"local"`
    #[serde(default)]
    pub delivery_status: String,
    #[serde(default)]
    pub error_message: String,
    pub created_at: String,
}

/// Chatwoot 风格一键多动作客服宏单步动作。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniMacroAction {
    /// `"send_message"` | `"add_private_note"` | `"add_label"` | `"remove_label"` | `"set_status"` | `"set_priority"` | `"assign_agent"` | `"snooze_mins"` | `"set_crm_status"`
    pub kind: String,
    #[serde(default)]
    pub value: String,
}

/// Chatwoot 风格一键多动作客服宏（Macro），供客服在会话工具栏一键编排并批量执行高频动作组合。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniMacro {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `"global"` | `"personal"`
    #[serde(default)]
    pub visibility: String,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub actions: Vec<OmniMacroAction>,
    pub created_at: String,
    pub updated_at: String,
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
    /// 全渠道社媒会话与消息实时变更通知（携带收件箱标签用于 SSE 多租户隔离）
    OmniUpdated {
        inbox_id: String,
        conversation_id: String,
        #[serde(default)]
        inbox_tags: Vec<String>,
    },
    Heartbeat { ts: i64 },
}
