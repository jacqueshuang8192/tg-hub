//! 统一错误类型 [`AppError`] 及 Telegram RPC / MTProto 错误中文化翻译层。
//!
//! - 将数据库、IO、认证与 Telegram 协议异常统一映射为结构化 HTTP JSON 错误响应；
//! - 提取 `FLOOD_WAIT`、`SLOWMODE_WAIT` 等限流秒数，并提供可操作的用户友好中文提示；
//! - 区分「可重试临时故障」、「单账号登录失效」与「群组永久禁止发言」以便任务执行器精准熔断。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use grammers_mtsender::{InvocationError, RpcError};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    TooManyRequests(String),
    #[error("{0}")]
    Internal(String),
}

impl AppError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::BadRequest(msg.into())
    }

    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self::Unauthorized(msg.into())
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::Forbidden(msg.into())
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::Conflict(msg.into())
    }

    pub fn too_many_requests(msg: impl Into<String>) -> Self {
        Self::TooManyRequests(msg.into())
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
}

impl From<anyhow::Error> for AppError {
    fn from(err: anyhow::Error) -> Self {
        Self::Internal(err.to_string())
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Internal(format!("本地数据库错误: {err}"))
    }
}

impl From<mysql::Error> for AppError {
    fn from(err: mysql::Error) -> Self {
        Self::Internal(format!("MySQL 数据库错误: {err}"))
    }
}

impl From<std::io::Error> for AppError {
    fn from(err: std::io::Error) -> Self {
        Self::Internal(format!("文件或网络 IO 错误: {err}"))
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, msg) = match self {
            AppError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            AppError::Unauthorized(m) => (StatusCode::UNAUTHORIZED, m),
            AppError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            AppError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            AppError::Conflict(m) => (StatusCode::CONFLICT, m),
            AppError::TooManyRequests(m) => (StatusCode::TOO_MANY_REQUESTS, m),
            AppError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
        };
        (status, Json(json!({ "error": msg }))).into_response()
    }
}

pub type AppResult<T> = Result<T, AppError>;

/// Classify FloodWait / SlowModeWait seconds from a Telegram InvocationError.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitKind {
    FloodWait(u64),
    SlowModeWait(u64),
}

fn extract_rpc_wait_secs(rpc: &RpcError) -> u64 {
    rpc.value
        .filter(|&v| v > 0)
        .map(|v| v as u64)
        .or_else(|| {
            rpc.name
                .rsplit('_')
                .next()
                .and_then(|s| s.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

pub fn extract_wait_error(err: &InvocationError) -> Option<WaitKind> {
    if let InvocationError::Rpc(rpc) = err {
        let secs = extract_rpc_wait_secs(rpc);
        if rpc.name.starts_with("FLOOD_WAIT") || rpc.name.starts_with("FLOOD_PREMIUM_WAIT") {
            return Some(WaitKind::FloodWait(secs.max(1)));
        }
        if rpc.name.starts_with("SLOWMODE_WAIT") {
            return Some(WaitKind::SlowModeWait(secs.max(1)));
        }
    }
    None
}

/// Whether the RPC error is a definitive target-level send error (e.g. muted/banned/forbidden in that chat),
/// used to decide whether to skip remaining rounds for that target.
pub fn is_definitive_send_error(err: &InvocationError) -> bool {
    if let InvocationError::Rpc(rpc) = err {
        matches!(
            rpc.name.as_str(),
            "CHAT_WRITE_FORBIDDEN"
                | "CHAT_RESTRICTED"
                | "CHAT_SEND_PLAIN_FORBIDDEN"
                | "CHAT_SEND_MEDIA_FORBIDDEN"
                | "CHAT_SEND_PHOTOS_FORBIDDEN"
                | "CHAT_SEND_VIDEOS_FORBIDDEN"
                | "CHAT_SEND_DOCS_FORBIDDEN"
                | "CHAT_SEND_AUDIOS_FORBIDDEN"
                | "CHAT_SEND_STICKERS_FORBIDDEN"
                | "CHAT_SEND_GIFS_FORBIDDEN"
                | "CHAT_SEND_WEBPAGE_FORBIDDEN"
                | "CHAT_SEND_POLL_FORBIDDEN"
                | "CHAT_SEND_INLINE_FORBIDDEN"
                | "CHAT_SEND_VOICES_FORBIDDEN"
                | "CHAT_SEND_ROUNDVIDEOS_FORBIDDEN"
                | "CHAT_FORWARDS_RESTRICTED"
                | "CHAT_ADMIN_REQUIRED"
                | "USER_BANNED_IN_CHANNEL"
                | "CHANNEL_BANNED"
                | "CHANNEL_PRIVATE"
                | "CHANNEL_INVALID"
                | "CHAT_ID_INVALID"
                | "CHAT_INVALID"
                | "CHAT_GUEST_SEND_FORBIDDEN"
                | "ALLOW_PAYMENT_REQUIRED"
                | "TOPIC_CLOSED"
                | "TOPIC_DELETED"
                | "BROADCAST_FORBIDDEN"
                | "PEER_ID_INVALID"
        )
    } else {
        false
    }
}

/// 判断确定性拒发错误是否属于「整群级不可发言」而允许触发自动退群：
/// - 论坛子话题级别的 `TOPIC_CLOSED` / `TOPIC_DELETED` 仅代表单个话题不可用，群内其他开放话题仍可正常群发；
/// - `CHAT_FORWARDS_RESTRICTED` 往往源于**来源频道/贴文开启禁止转发保护**而非目标群禁言，
///   上述场景绝不能因此误退整个健康的已加群组。
pub fn should_auto_leave_on_send_error(err: &InvocationError) -> bool {
    if !is_definitive_send_error(err) {
        return false;
    }
    !matches!(
        err,
        InvocationError::Rpc(rpc)
            if matches!(
                rpc.name.as_str(),
                "TOPIC_CLOSED" | "TOPIC_DELETED" | "CHAT_FORWARDS_RESTRICTED"
            )
    )
}

pub fn is_auth_invalid_error(err: &InvocationError) -> bool {
    if let InvocationError::Rpc(rpc) = err {
        rpc.code == 401
            || matches!(
                rpc.name.as_str(),
                "AUTH_KEY_UNREGISTERED"
                    | "AUTH_KEY_INVALID"
                    | "AUTH_KEY_NOT_FOUND"
                    | "AUTH_KEY_PERM_EMPTY"
                    | "SESSION_REVOKED"
                    | "AUTH_KEY_DUPLICATED"
                    | "USER_DEACTIVATED"
                    | "USER_DEACTIVATED_BAN"
                    | "SESSION_EXPIRED"
            )
    } else {
        false
    }
}

pub fn is_peer_flood_error(err: &InvocationError) -> bool {
    matches!(err, InvocationError::Rpc(rpc) if rpc.name == "PEER_FLOOD")
}

pub fn is_account_frozen_error(err: &InvocationError) -> bool {
    matches!(
        err,
        InvocationError::Rpc(rpc)
            if rpc.name.starts_with("FROZEN_") || rpc.name == "ACCOUNT_FROZEN"
    )
}

pub fn is_uncertain_network_error(err: &InvocationError) -> bool {
    matches!(
        err,
        InvocationError::Io(_) | InvocationError::Dropped(_) | InvocationError::Transport(_)
    )
}

pub fn safe_rpc_error(rpc: &RpcError) -> String {
    let name = rpc.name.as_str();
    if name.starts_with("FLOOD_WAIT") || name.starts_with("FLOOD_PREMIUM_WAIT") {
        let s = extract_rpc_wait_secs(rpc).max(1);
        return format!("平台限流，请 {s} 秒后再试");
    }
    if name.starts_with("SLOWMODE_WAIT") {
        let s = extract_rpc_wait_secs(rpc).max(1);
        return format!("群组慢速模式，请 {s} 秒后再试");
    }

    match name {
        "PEER_FLOOD" => "账号触发平台反垃圾限制，请停止发送并检查账号状态".into(),
        "CHAT_WRITE_FORBIDDEN" => "该群组或频道不允许当前账号发送消息".into(),
        "CHAT_RESTRICTED" => "该群组限制当前账号发言".into(),
        "CHAT_SEND_PLAIN_FORBIDDEN" => "该群组禁止发送纯文字".into(),
        "CHAT_ADMIN_REQUIRED" => "当前账号缺少所需管理员权限".into(),
        "USER_BANNED_IN_CHANNEL" => "当前账号被该群组或频道限制".into(),
        "CHANNEL_BANNED" => "当前账号被该群组或频道限制访问".into(),
        "CHAT_SEND_MEDIA_FORBIDDEN" => "该目标禁止发送媒体".into(),
        "CHAT_SEND_PHOTOS_FORBIDDEN" => "该目标禁止发送图片".into(),
        "CHAT_SEND_VIDEOS_FORBIDDEN" => "该目标禁止发送视频".into(),
        "CHAT_SEND_DOCS_FORBIDDEN" => "该目标禁止发送文件/文档".into(),
        "CHAT_SEND_AUDIOS_FORBIDDEN" => "该目标禁止发送音频".into(),
        "CHAT_SEND_STICKERS_FORBIDDEN" => "该目标禁止发送贴纸".into(),
        "CHAT_SEND_GIFS_FORBIDDEN" => "该目标禁止发送动图/GIF".into(),
        "CHAT_SEND_WEBPAGE_FORBIDDEN" => "该目标禁止发送网页链接预览".into(),
        "CHAT_SEND_POLL_FORBIDDEN" => "该目标禁止发送投票".into(),
        "CHAT_SEND_INLINE_FORBIDDEN" => "该目标禁止通过内联机器人发言".into(),
        "CHAT_SEND_VOICES_FORBIDDEN" => "该目标禁止发送语音消息".into(),
        "CHAT_SEND_ROUNDVIDEOS_FORBIDDEN" => "该目标禁止发送圆形视频".into(),
        "CHAT_GUEST_SEND_FORBIDDEN" => "需先加入该群组才能发言".into(),
        "ALLOW_PAYMENT_REQUIRED" => "目标开启了付费消息限制（需消耗 Telegram Stars）".into(),
        "TOPIC_CLOSED" => "该论坛话题已关闭，无法发言".into(),
        "TOPIC_DELETED" => "该论坛话题已被删除".into(),
        "BROADCAST_FORBIDDEN" => "当前频道禁止普通成员发帖".into(),
        "CHAT_FORWARDS_RESTRICTED" => "消息或目标禁止转发".into(),
        "CHANNEL_PRIVATE" => "目标不可访问或账号已失去访问权限".into(),
        "CHANNEL_INVALID" | "CHAT_ID_INVALID" | "CHAT_INVALID" => {
            "目标群组或频道无效或已解散".into()
        }
        "MESSAGE_ID_INVALID" | "MSG_ID_INVALID" => "转发或引用的消息不存在或已被删除".into(),
        "MEDIA_CAPTION_TOO_LONG" => "媒体配文超过 Telegram 1024 字符上限，请精简后再试".into(),
        "SESSION_PASSWORD_NEEDED" => "账号开启了两步验证，需要输入密码".into(),
        "AUTH_KEY_UNREGISTERED" | "AUTH_KEY_INVALID" | "AUTH_KEY_NOT_FOUND" | "AUTH_KEY_PERM_EMPTY" => {
            "登录已失效，请重新导入有效协议号".into()
        }
        "MESSAGE_NOT_MODIFIED" => "消息内容未发生变化".into(),
        "CHAT_NOT_MODIFIED" => "群组或频道设置未发生变化".into(),
        "SESSION_EXPIRED" => "登录会话已过期失效，请重新导入有效协议号".into(),
        "SESSION_REVOKED" => "登录已被撤销".into(),
        "AUTH_KEY_DUPLICATED" => "登录密钥被多处同时使用，请重新登录".into(),
        "USER_DEACTIVATED_BAN" => "账号已被封禁".into(),
        "USER_DEACTIVATED" => "账号已停用".into(),
        "USERNAME_OCCUPIED" => "用户名已占用，请重新生成".into(),
        "USERNAME_NOT_MODIFIED" => "用户名未变化".into(),
        "USERNAME_PURCHASE_AVAILABLE" => "该用户名需购买，请重新生成".into(),
        "USERNAME_INVALID" => "用户名不符合平台规则".into(),
        "ABOUT_TOO_LONG" => "简介超过此账号允许的长度".into(),
        "FIRSTNAME_INVALID" => "姓名无效".into(),
        "PHOTO_CROP_SIZE_SMALL" | "PHOTO_EXT_INVALID" | "IMAGE_PROCESS_FAILED" => {
            "头像尺寸或格式不符合平台要求".into()
        }
        "INVITE_HASH_EXPIRED" => "邀请已过期或失效".into(),
        "INVITE_HASH_INVALID" | "INVITE_HASH_EMPTY" => "邀请链接无效".into(),
        "INVITE_REQUEST_SENT" => "已提交入群申请，等待管理员审核".into(),
        "USER_ALREADY_PARTICIPANT" => "已在群内或频道内，无需重复加入".into(),
        "USERNAME_NOT_OCCUPIED" => "群组或频道用户名不存在".into(),
        "CHANNELS_TOO_MUCH" => "账号加入群组或频道数量已达上限".into(),
        "USERS_TOO_MUCH" => "群组人数已满".into(),
        "CHATLISTS_TOO_MUCH" => "已加入的共享文件夹数量达到上限".into(),
        "FILTERS_TOO_MUCH" => "聊天文件夹数量达到上限".into(),
        "INVITE_SLUG_EXPIRED" => "共享文件夹链接已过期或失效".into(),
        "INVITE_SLUG_INVALID" | "INVITE_SLUG_EMPTY" => "共享文件夹链接无效".into(),
        "YOU_BLOCKED_USER" => "请先在 Telegram 中解除对目标的屏蔽".into(),
        "USER_PRIVACY_RESTRICTED" => "对方隐私设置限制了此操作".into(),
        "PRIVACY_PREMIUM_REQUIRED" => "对方仅允许 Telegram Premium 会员或联系人发起私聊".into(),
        "USER_IS_BLOCKED" => "对方已屏蔽当前账号，无法发送消息".into(),
        "INPUT_USER_DEACTIVATED" => "对方账号已注销，无法发送消息".into(),
        "USER_KICKED" => "该用户曾被移出此群组，无法直接再次拉入".into(),
        "USER_NOT_MUTUAL_CONTACT" => "对方未互加联系人，无法拉入群组".into(),
        "USER_CHANNELS_TOO_MUCH" => "对方加入的群组/频道数量已达上限".into(),
        "CHAT_FORBIDDEN" => "当前账号无权访问该群组".into(),
        "PEER_ID_INVALID" => "目标会话无效或当前账号无权访问".into(),
        "MESSAGE_EMPTY" => "发送内容为空，请检查文本或动态模板变量".into(),
        "MESSAGE_TOO_LONG" => "消息字数超过 Telegram 限制，请精简后再试".into(),
        "PHOTO_INVALID_DIMENSIONS" => "图片尺寸比例超出 Telegram 限制，建议改用文件方式发送".into(),
        "MEDIA_EMPTY" => "媒体附件无效或已失效，请重新上传".into(),
        "FRESH_RESET_AUTHORISATION_FORBIDDEN" => {
            "新登录设备需满 24 小时后才能踢出其他在线设备（Telegram 安全限制）".into()
        }
        "FRESH_CHANGE_ADMINS_FORBIDDEN" => {
            "新登录设备暂不允许修改管理员权限，请满 24 小时后再试".into()
        }
        "PASSWORD_TOO_FRESH" | "SESSION_TOO_FRESH" => {
            "当前会话或两步验证密码刚变更，需等待安全冷却期后再执行此操作".into()
        }
        n if n.starts_with("FROZEN_") || n == "ACCOUNT_FROZEN" => {
            "账号处于冻结限制状态，无法执行此操作".into()
        }
        "PHONE_NUMBER_INVALID" => "手机号无效，请检查国家区号".into(),
        "PHONE_NUMBER_BANNED" => "该手机号被 Telegram 限制登录".into(),
        "PHONE_NUMBER_UNOCCUPIED" => "该手机号未注册，只支持登录已有账号".into(),
        "PHONE_NUMBER_FLOOD" => "该手机号短时间内请求验证码过于频繁，请停止重试并等待冷却后再试".into(),
        "PHONE_PASSWORD_FLOOD" => "该手机号登录或两步验证尝试次数过多（406），已触发 Telegram 防暴力破解保护；请暂停重试，等待数小时至 24 小时后自动解除，或直接导入协议号".into(),
        "PHONE_PASSWORD_PROTECTED" => "账号开启了两步验证，请输入云密码".into(),
        "PHONE_CODE_EMPTY" => "请输入收到的登录验证码".into(),
        "PHONE_CODE_INVALID" => "验证码不正确，请重新输入".into(),
        "PHONE_CODE_EXPIRED" | "CODE_HASH_EXPIRED" | "PHONE_CODE_HASH_EMPTY" => {
            "验证码已过期或登录会话失效，请重新请求验证码".into()
        }
        "SEND_CODE_UNAVAILABLE" => "当前方式暂时无法发送验证码，请稍后再试或更换干净代理".into(),
        "PASSWORD_EMPTY" => "请输入两步验证密码".into(),
        "PASSWORD_HASH_INVALID" => "两步验证密码不正确，请核对大小写后重新输入（连续输错可能触发 406 冷却）".into(),
        "AUTH_RESTART" => "Telegram 要求重新发起登录流程，请重新请求验证码".into(),
        "API_ID_INVALID" => "API 配置无效，请检查 API ID 和 API Hash".into(),
        "API_ID_PUBLISHED_FLOOD" => "该公共 API ID 已被 Telegram 限流，请在 my.telegram.org 申请独立 API 凭据".into(),
        "CHAT_ADMIN_INVITE_REQUIRED" => "需要管理员权限或有效邀请".into(),
        _ => format!("Telegram 返回错误（{} {}）", rpc.code, rpc.name),
    }
}

pub fn safe_invocation_error(err: &InvocationError) -> String {
    match err {
        InvocationError::Rpc(rpc) => safe_rpc_error(rpc),
        InvocationError::Io(io) => match io.kind() {
            std::io::ErrorKind::TimedOut => "连接超时，请检查网络或代理".into(),
            std::io::ErrorKind::ConnectionRefused => "连接被拒绝，请检查代理服务及端口".into(),
            std::io::ErrorKind::ConnectionReset => "连接中断：远端重置了连接".into(),
            std::io::ErrorKind::ConnectionAborted => format!("代理或网络连接失败: {io}"),
            _ => format!("网络连接失败: {io}"),
        },
        InvocationError::Deserialize(e) => format!("协议响应解析失败: {e}"),
        InvocationError::Dropped(msg) => format!("连接已断开: {msg}"),
        InvocationError::Transport(e) => format!("传输层错误: {e}"),
        InvocationError::InvalidDc => "数据中心配置无效".into(),
        InvocationError::Authentication(e) => format!("密钥协商失败: {e}"),
        InvocationError::Session(e) => format!("会话存储错误: {e}"),
    }
}
