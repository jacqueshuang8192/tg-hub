//! Telegram MTProto 协议交互层（基于 `grammers 0.12.0`）。
//!
//! 按功能域划分为：
//! - [`client`]：带代理隧道的托管客户端生命周期封装（[`ManagedClient`]）
//! - [`proxy`]：SOCKS5 直连与本地 HTTP CONNECT 桥接代理、连通性测速
//! - [`session`]：Telethon `.session` / `StringSession` / `tdata.zip` 编解码与指纹提取
//! - [`parser`]：群链接/邀请码/共享文件夹/频道消息链接解析与 Spintax 话术随机化
//! - [`limiter`]：跨任务单账号共享群发限流器与可中断倒计时等待
//! - [`account_ops`]：手机号登录流程、体检、SpamBot 双向识别、资料/头像、设备与 2FA 管理
//! - [`group_ops`]：已加群同步、批量加群/退群与静音归档
//! - [`broadcast_ops`]：纯文本/富文本、转发（含隐藏来源）与图片 `copy_media` 复用群发
//! - [`direct_ops`]：群成员流式读取、多群发言者/关键词监听与私信触达
//! - [`history_ops`]：聊天连接复用池、历史消息拉取/搜索/导出、原子缓存流式媒体代理与在线回复

pub mod account_ops;
pub mod bot_ops;
pub mod broadcast_ops;
pub mod client;
pub mod direct_ops;
pub mod group_ops;
pub mod history_ops;
pub mod limiter;
pub mod parser;
pub mod proxy;
pub mod session;
