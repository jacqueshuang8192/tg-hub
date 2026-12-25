# tg-panel-rs — Rust + Docker 电报多账号 Web 控制台

使用 **Rust (`axum` + `tokio` + `grammers 0.12` + `rusqlite` / `mysql`)** 与 **Vue 3 + TypeScript** 完全重构的服务端版本，单 Docker 容器运行，浏览器访问控制，支持 **内置 SQLite** 与 **MySQL / MariaDB** 双存储引擎、7×24 小时后台挂机执行任务与容器重启后的断点恢复。

## 核心功能

- **账号管理、健康度评分与代理资产池**：支持网页多选批量导入 **Telethon `.session + .json`**、**StringSession / Pyrogram** 及 **Telegram Desktop `tdata` ZIP**（支持**导入即自动从代理池按最少绑号 + 低延迟均衡绑代理**）；支持手机号验证码 + 2FA 及扫码登录主号；支持**单号一键直连读取 `777000` 官方登录验证码弹窗复制（`GET /api/accounts/{id}/otp`）**、**多标签分组体系与一键标签流转（如新号毕业→主力）**、**选中账号一键「带入业务」直达自动养号/批量改资料/批量加群/自动回复**、**账号累计养号次数徽标与 CSV 导出**、**一键清理登录失效僵尸号**、**0–100 账号健康分预警**（综合登录态、双向受限、同代理 IP 密度、配额水位与资料完整度）、**持久化代理资产池**（全池并发测速、**经代理实测真实公网出口 IP 与撞 IP 碰撞排查**、最少绑号 + 低延迟均衡分配、在线编辑代理名称与供应商备注、状态筛选检索、坏代理一键平滑故障迁移、闲置失效清理与健康清单导出）；支持登录检测、`@SpamBot` 双向检测与**批量自动申诉**、**号商回收会话清理**、**多账号一键并发静音归档（支持断点续跑）**、批量隐私加固（含隐藏转发来源、自动归档静音陌生人新私聊、隐藏私聊已读时间、新对话默认自毁 TTL、**离线自动注销防销毁周期延长 `account.setAccountTTL`（30–730 天防休眠号自毁）、批量屏蔽通讯录好友加入建聊通知 `account.setContactSignUpNotification` 与批量解锁敏感频道过滤 `account.setContentSettings`**）/2FA（**含 7 天强制重置 2FA 高危倒计时检测与一键中止 `account.declinePasswordReset`、登录/找回邮箱防回收风险揭示与一键清空全对话云端草稿 `messages.clearAllDrafts`**）/踢设备（**含不活跃设备会话自动下线周期 `account.setAuthorizationTTL`（7–365 天防潜伏会话）与第三方网站 Telegram Login OAuth 授权会话审计及一键断开 `account.getWebAuthorizations` / `resetWebAuthorization(s)`**）/**单号实时完整资料快照与在线快速改名/改 Bio/改用户名/设置或清除公开生日（`account.updateBirthday`）/实时 Telegram Stars 余额与活跃付费订阅核验（`payments.getStarsStatus`）/换或清头像/绑定主页展示频道（`GET/PATCH /api/accounts/{id}/profile/live` + `/profile/avatar` + `/profile/personal-channel`）与 5 项隐私规则、全局防骚扰开关、陌生人私聊 Telegram Stars 收费门槛（`noncontact_peers_paid_stars` 0–10000）、屏蔽通讯录好友注册建聊通知（`account.setContactSignUpNotification`）、新对话默认消息自毁、离线自动注销周期及敏感内容过滤查看修改（`GET/PATCH /api/accounts/{id}/privacy`）**/**Telegram 原生黑名单查看与一键解封（`contacts.getBlocked` / `unblock`）**/**账号通讯录查看、按手机号添加/删除、CSV 导出与一键同步至 CRM 线索池（`contacts.getContacts` / `importContacts` / `deleteContacts`）**及**一键/每日定时批量刷新已加群缓存（`sync_groups`）**。
- **Telegram 多 Bot 矩阵管理与 7×24 自动托管**：支持单个添加或批量多行粘贴导入多个 Telegram Bot（自动校验 `getMe` / `getWebhookInfo` / `getMyCommands` / 简介与启动说明，**所有列表与接口严格脱敏隐藏明文 Token** 并支持按分组标签多租户隔离）；支持在线直接修改 Bot 名称、简介（About）、启动欢迎说明（Description，**支持按 10+ 语种 ISO 639-1 `language_code` 多语言本地化在线读取与覆写**）、**可视化斜杠命令菜单（`setMyCommands` / `deleteMyCommands`，支持按「默认全局 / 仅私聊 / 仅群聊 / 仅群管理员」4 种 `BotCommandScope` × 多语种 `language_code` 独立配置）**、Telegram Mini App / WebApp 左下角入口按钮（`setChatMenuButton`）与入群/频道默认推荐管理员权限预设（`getMyDefaultAdministratorRights` / `setMyDefaultAdministratorRights`）**；支持 **HTTPS Webhook 绑定/释放与连通验签在线探针自测（内置 SSRF 与 3xx 重定向防护、常量时间 `X-Telegram-Bot-Api-Secret-Token` 验签，支持一键切换「本系统自托管 HTTPS Webhook 毫秒级推送接收器 `POST /api/webhooks/telegram-bot/{bot_id}`」与外部第三方 Webhook、**侧栏多选一键批量切换自托管 Webhook（每 Bot 自动生成 48 位独立随机 Secret）或批量清除 Webhook（`POST /api/bots/batch-webhook`）**并随时通过 `POST /api/bots/{id}/webhook/test` 验证公网反代透传）**、**全矩阵一键批量启停、跨 Bot 一键克隆规则/内联卡片/AI/欢迎漏斗/命令配置与自动化蓝图 JSON 导入导出**，以及 **内置 7×24 多 Bot 并发长轮询托管引擎（`getUpdates`）**——自动收录交互用户与关联群组/频道、提供**单 Bot 及跨全矩阵多 Bot 聚合实时监控大屏（`GET /api/bots/events/all`，按分组标签多租户隔离汇总全部 Bot 的私信/回调/入群申请/内联查询/强关验证与防广告拦截）、内联 1 键直回（**自动引用原消息 `reply_to_message_id` / `reply_parameters`、自动识别并回发至论坛超级群原 `#话题ID`、单 Bot 与全矩阵监控大屏均支持共享快捷话术一键插入与客户外语来信 1 键译文预览**）、群聊发送者一键在线禁言 24h / 封禁踢出（`restrictChatMember` / `banChatMember`）、待定时自毁队列实时倒计时查看与取消（`GET/DELETE /api/bots/{id}/auto-deletes`）与对 Bot 已发消息的原地修改文案（`editMessageText`，针对已发图片/附件/相册自动回退 `editMessageCaption`）/置顶/远程撤回（`deleteMessage`）**、支持**出站签名 Webhook 实时推送 `bot_message` / `bot_callback` / `bot_join_request` / `bot_inline_query` / `bot_antispam` / `bot_force_sub_verified` / `bot_payment` 事件对接 n8n/ERP**、支持 `/start` 命令、**内联按钮回调（`callback_data`）**、关键词/精确/正则/兜底规则（支持按「全部会话/仅私聊/仅群聊」`chat_scope` 隔离与群聊兜底自动防刷屏护栏、单会话同规则防刷屏冷却 `cooldown_secs`（0–86400 秒）、**群聊自动引用触发者原消息（`reply_to_trigger`）与规则回复发后 1–60 分钟持久化定时自毁清理（`auto_delete_after_mins`）**、附带公网 HTTPS 配图发送**图文欢迎卡与产品价目图**、**规则命中自动给订阅者打业务分群标签 `auto_tag`**及**自动调用 `setMessageReaction` 给用户原消息贴标准 Emoji 反应 `react_emoji`**）、**私聊强制关注频道/群组门禁（Force-Subscribe：实时 `getChatMember` 核验未关注拦截 + 一键跳转关注 + 「我已关注，立即验证」解锁放行）**、**Telegram Stars (`XTR`) 原生数字商品变现、频道包月订阅链接与自动发货闭环（免第三方支付网关一键生成 `t.me/$...` 收款直链 `createInvoiceLink`、直发付款卡片 `sendInvoice` 或**频道 30 天自动续费 Stars 付费订阅邀请链接 `createChatSubscriptionInviteLink`**、实时查看净收入与订单账本 `getStarTransactions` 并支持一键原路退款 `refundStarPayment`、长轮询自动秒回 `pre_checkout_query` 并在成交后自动私发卡密/进群按钮且同步写入 CRM「已转化」）**、**Inline Mode 全网内联卡片库（`@bot 关键词` 在任意群/私聊随打随发带 CTA 按钮的推广卡片，`answerInlineQuery`）**、**7×24 群防广告、进群真人点击验证门禁（`group_captcha_enabled`：新成员入群即临时禁言，仅本人点击按钮解禁并自动删卡，超时自动清理防刷屏，同步推送 `bot_captcha_verified` Webhook）、防炸群滑窗频控与违禁词自动清理守护（拦截外链/`@引流`/群内转发/黑名单词及 10 秒滑窗刷屏轰炸 `group_antiflood_max_msgs`，支持官方放行域名/频道白名单 `group_antispam_whitelist_domains` 与隐藏 `text_link` 超链接反伪造校验，支持仅删帖/禁言1h/禁言24h/封禁踢出，自动豁免群主与管理员，群内警示语支持 1–60 分钟持久化自毁防刷屏）**、**离线规则/内联/防广告沙盒模拟器**与**可视化多行内联键盘构造器与私聊常驻底部快捷键盘（`ReplyKeyboardMarkup`：支持 `/start` 自动挂载、单条规则命中切换多级子菜单键盘及单发/广播一键推送或移除旧键盘 `ReplyKeyboardRemove`）**，**内置入群申请自动审批与实时事件流人工一键批准/拒绝（`approveChatJoinRequest` / `declineChatJoinRequest`） + 免 `/start` 即时图文私聊欢迎漏斗 + 自动写 CRM（`chat_join_request`）**与群新成员自动图文欢迎卡片（`new_chat_members`，支持公网 HTTPS 欢迎海报、多行 CTA 按钮、1–60 分钟持久化自动撤回防刷屏，以及一键自动秒删群内进退群/置顶等蓝色系统服务消息 `group_delete_service_messages`）**，并可一键开启 **AI 大模型 + 企业知识库私聊兜底答疑（内置 `sendChatAction("typing")` 拟真输入状态提示）**与**Telegram 双向 Bot 客服工单闭环（`admin_forward_mode`: 客户私聊实时抄送客服通知群，客服在群内直接引用回复 Bot 卡片即可全介质 `copyMessage` 匿名代回原客户并自动贴 👍 确认送达）**；支持向单个用户/`@频道`/话题超级群子话题（`-100...#话题ID`，全链路自动透传 `message_thread_id` 至消息/配图/附件/相册/投票/转推与 Bot 频道搬运双引擎，且长轮询群回复/防广告警示/进群验证自动留在原话题不串台）精准推送、**单 Bot 或多 Bot 矩阵一键协同广播（单 Bot 订阅者持久存储与广播上限升级至 5,000 且超限时优先淘汰失效拉黑条目、支持跨 Bot 全局受众防重复去重 `dedup_across_bots`（同一用户/群聊仅触达一次，且前置 Bot 403 拉黑失败时自动由后续健康 Bot 补发触达）、支持按 Deep-Link 首触渠道参数 `campaign_filter` 分群推送及订阅者列表勾选定向 `chat_ids` 精准群发、分 Bot 投递战报 + 一键存为每日/单次无人值守定时广播计划且完整保留跨 Bot 去重/底部键盘模式/防转发/置顶/自毁/渠道分群参数 + 禁止转发保存 `protect_content` + 群/频道发后自动置顶 `pinChatMessage` + 发后持久化定时自毁撤回（1 分钟–24 小时跨容器重启自动执行） + 复用共享话术模板与 11 语种 AI 翻译/扩写 + 自动标红 403 拉黑用户）**、**本地图片与 PDF/视频/压缩包文档（≤25MB）直传免图床并在广播中自动复用 Telegram `file_id` 极速群发（全链路完整支持 `protect_content` 防转发保存、群/频道自动置顶、图片剧透模糊遮罩 `has_spoiler` 与持久化定时自毁撤回）**、**2–10 张公网 HTTPS 或本地免图床直传图片合并原生相册推送与广播（`sendMediaGroup` + `attach://` 直传，支持全组图片剧透模糊遮罩 `has_spoiler`、自动复用相册 `file_id` 与整组定时自毁）**、**频道/群组贴文一键全介质无痕复制或保留来源转发广播（`copyMessage` / `forwardMessage`，粘贴 `t.me` 贴文链接零重传批量推送视频/动图/音频，无痕模式支持挂载全新内联 CTA 按钮与发后置顶/自毁）**、**单 Bot 运营增长漏斗与全矩阵横向对比排行大屏（`GET /api/bots/{id}/analytics` + `GET /api/bots/analytics/matrix`，含近 14 天每日新增趋势图、活跃留存率与高流失预警、自动回复规则命中 TOP 榜、单 Bot/全矩阵运营报表一键 CSV 导出及分群标签/渠道一键联动群发）**与**发起原生投票/有奖测验（`sendPoll`，支持单发与批量广播）**；支持手动登记 `getChat` 目标、**Deep-Link 渠道推广深链与一键拉群/频道管理直链生成器 + `/start <campaign>` 首触渠道归因留存排行**、**一键将活跃私聊订阅者（支持按渠道筛选并保留归因来源）沉淀至统一 CRM 线索池（Bot 公域获客 → 个人号追单闭环）**、**多 Bot 勾选批量打标/移除标签/批量清理治理**、**群组/频道在线治理动作（一键全群批量权限与人数体检 `POST /api/bots/{id}/groups/audit`（刷新群名/覆盖总人数/6 项管理权限位并自动标红被移出群） / 实时查人数 `getChatMemberCount` / 管理员 6 项权限位实时体检 `check_rights` (`getChatMember`) 与全群管理员花名册安全审计 `list_admins` (`getChatAdministrators`，区分群主/真人/Bot/匿名与高危提拔权限) / 在线改群名 `setChatTitle`、改简介 `setChatDescription`、自动居中裁切更换或清除群/频道头像 `setChatPhoto` & `deleteChatPhoto` / 一键应急切换全群禁言・仅限纯文字・恢复自由发言 `setChatPermissions` 及事件流单成员一键禁言・解禁・封禁 / 论坛超级群子话题新建、关闭、重开与删除 `createForumTopic` / `closeForumTopic` / `reopenForumTopic` / `deleteForumTopic` 并一键直达 `#话题ID` 推送 / 一键清空全部置顶 `unpinAllChatMessages` / 一键生成官方邀请链接 `createChatInviteLink` 与泄露链接即时作废 `revokeChatInviteLink` / 安全退群 `leaveChat`）**、**订阅者分群标签与备注管理（自动回复/Stars 付款自动打标 + 勾选批量打标/移标 + 按 `tag_filter` 定向广播）、跨全矩阵多 Bot 受众与群组全局反查（`GET /api/bots/subscribers/search`，按 `@用户名`/ID/标签/渠道筛选并统计跨 Bot 去重独立目标与一键导出 CSV）、存量订阅者纯 ID / CSV 批量导入迁移（`POST /api/bots/{id}/subscribers/import`，智能合并保留历史备注与标签）、一键批量清理 403 拉黑/已移出失效订阅者（`POST /api/bots/{id}/subscribers/prune-blocked`）**、订阅者 CSV 导出、**一键设为全局系统告警 Bot**、**无人值守定时多 Bot 矩阵在线体检巡检计划（`bot_sync`：定期校验 `getMe`/Webhook 堆积报错并触发 `bot_health_alert` 告警，支持顺带自动清理 403 失效订阅者）**、驾驶舱实时概览 + **每日运营战报多 Bot 矩阵 KPI 汇总** + Prometheus 指标观测，以及 SQLite / MySQL / ZIP 备份恢复与迁移全链路无损同步。
- **7×24 频道/群组自动搬运与 AI 洗稿**：支持多源监听与目标频道/群组矩阵分发、**支持「MTProto 无痕抓取洗稿 + 托管 Bot 官方通道协同发布」双引擎模式（支持原生多图相册合并 `sendMediaGroup` 直传、单帖自动挂载多行官方 CTA 内联按钮、`protect_content` 防转发保存保护、发后静默自动置顶 `pinChatMessage`、持久化定时自毁撤回（支持多图相册整组清理）、跨目标 `file_id` 媒体复用以及真实 `message_id` 回传至 Bot 实时事件流支持原地改文案/置顶/撤回，且无需个人号加入目标频道）**、相册组（`grouped_id`）完整合并搬运、**论坛超级群子话题一键可视化读取选择（`messages.getForumTopics`）**、**跨源内容指纹去重（`dedup_window_mins`，在 AI 洗稿前即拦截多源重复快讯）**、**冷启动历史回填（`backfill_count` 0–30 条）**、**最短正文长度噪音过滤（`min_text_len`）**、**内容精准过滤（跳过转发消息 / 跳过纯媒体无文案 / 仅搬运含媒体帖 `require_media`）**、跨账号媒体下载再上传复用、**字面量 + 正则表达式（`regex:`）清洗替换**、屏蔽词/去外链、**统一头部前缀（`prepend_header`）与尾部签名（自动 UTF-16 安全截断）**、AI 大模型自动洗稿润色、**可复用搬运方案预设（含热备标签池与过滤规则持久化）**、在线搬运效果模拟器及**源读取号 + 发布号全链路热备标签池自动接管**。
- **自动化养号、新号自动毕业、多帖氛围组与批量拉人进群**：支持多账号按标签一键启动养号任务（频道浏览/已读/随机 Emoji 互动/收藏夹备忘/池内互聊），支持**养号满 N 次自动毕业标签晋升**（如自动移除 `#新号` 并追加 `#主力`，进度持久化并支持备份迁移与驾驶舱孵化总览）；支持对**单条或多条频道/群组帖子队列（最多 20 帖连续增温）**批量刷浏览、随机 Emoji 点赞、投票支持与 Spintax 暖场评论（`PostEngage`）；支持基于群成员或 CRM 线索池的合规限额**批量拉人进群**（`InviteGroup` + 单号日上限护栏 + **`standby_tag` 掉号热备标签池自动顶替**）。
- **批量修改资料与 AI 拟真人设池**：统一更新姓名、简介、头像（自动居中裁切正方形 JPEG），支持**上传新图前（或单独）一键清理账号全部历史旧头像**（防二手号/回收号历史头像穿帮）、**AI 一键批量生成拟真人设池（支持海外商务/Web3/客服/欧美/东南亚/中文等风格预设，自动按 Telegram ≤70 字符限长裁剪并一键追加/覆盖姓名库与简介库，**支持人设池 JSON 导出与导入复用**）**、多行姓名池、简介池（含 Spintax）、多头像池轮询/随机分配，支持自定义前缀与长度随机生成用户名并在线查重。
- **跨账号群组资产库与群组操作**：支持按群 ID 跨账号去重聚合管理全部已加群资产（覆盖账号数、发言权限、**原生一键新建超级群/话题群（Forum）/广播频道并可选绑定公开 `@username` 即时入库**、**在线原生修改群名/简介/公开 `@username`（含一键转私有）、上传居中裁切或清除群头像（`channels.editPhoto`）、**频道评论讨论群一键绑定/解绑（`channels.setDiscussionGroup`）**、慢速模式（SlowMode）、内容保护开关（防转发保存 / 防挖粉隐藏成员 / 官方反垃圾 / 新成员历史可见性 / **超级群在线切换话题论坛 `channels.toggleForum` / 须加群才可发言 `channels.toggleJoinToSend` / 全群入群需审批 `channels.toggleJoinRequest` / 广播频道帖尾管理员署名 `channels.toggleSignatures`**）与全群发言权限应急开关（全群禁言 / 仅限纯文字 / 恢复自由发言，`editChatDefaultBannedRights`）**、**详情弹窗实时拉取 Telegram 服务端深度遥测（实时在线人数/简介/慢速限制/待审入群数/成员隐藏预警/付费发言 Stars 检测/Boost 助力等级与升级进度/Premium 会员观众占比与一键复制 `t.me/boost/...` 官方助力直链 `premium.getBoostsStatus`）、官方频道与超级群周期增长数据分析（`stats.getBroadcastStats` / `stats.getMegagroupStats`，含粉丝/单帖浏览/转发/互动/通知占比/近期热帖表现与超级群活跃发言榜）与管理员（支持一键提拔本系统矩阵账号/成员为发帖/群管/全权管理员及撤销管理，`channels.editAdmin`）/永久封禁/禁言受限名单查看及一键解除限制（`channels.getParticipants` + `editBanned`）**、**近 48 小时原生管理操作审计日志（`channels.getAdminLog`，含被删消息原文与权责追溯）**、**话题超级群（Forum）自动识别与筛选、详情弹窗一键拉取/新建/关闭或重开子话题并直达群发、以及一键生成/查看进群人数渠道归因/作废 Telegram 私有邀请链接（**频道支持设置 Telegram Stars 包月订阅收费邀请链接（1–10000 Stars/月，与入群审批/人数上限自动互斥）并在已有链接列表直观标注定价**）、**查看逐条待审入群申请者详情（简介/会员/风控标记）并逐条或一键批量通过/拒绝（`getChatInviteImporters` + `hideChatJoinRequest`）**、历史群发成功率、自定义业务标签/备注、**一键退选定群、多群一键批量安全策略加固（`POST /api/groups/directory/batch-security`，一次对最多 30 个群组批量开启/关闭防转发/防挖粉隐成员/官方反垃圾/入群审批或慢速模式）、多号重合群精简（每群保留 1 健康号）、一键打包官方共享文件夹链接（`t.me/addlist/...`，`chatlists.exportChatlistInvite`）、一键镜像带入批量加群、一键带入频道搬运源/发布目标、筛选导出 CSV** 与一键防撞车带入群发/线索采集）；支持 `@用户名`、私有邀请链接 (`t.me/+...`)、共享文件夹 (`t.me/addlist/...`) 批量加群与链接预检（含话题群自动标识）、**Telegram 全网公开群组/频道关键词发现（`contacts.search`）与官方相似频道裂变拓源（`channels.getChannelRecommendations`，支持按种子频道或账号图谱一键带入批量加群）**、主号同步、跨账号批量退群（自动跳过群主，**支持一键智能载入只读/禁言群、小群与低成功率废群**）与智能死群治理。
- **批量群发与富媒体**：支持纯文字、单图/多图轮询配文、**原生多图合并相册组（`SendMultiMedia`，最多 10 张且复用句柄缓存）**、**图片/视频剧透模糊遮罩（`spoiler`）**、**视频/PDF/文档附件（≤25MB）**、**Telegram 原生投票与知识问答群发（`InputMediaPoll`，支持 2–10 选项、单选/多选、公开/匿名、Quiz 正确答案与解析、Spintax 动态变量与收藏夹试发预览）**、转发频道消息（支持无来源转发 `drop_author`）、`no_webpage` / `silent` 选项、**Markdown/HTML 富文本一键格式化工具条与 11 语种一键跨境文案翻译**、**实时 Spintax 花括号配对语法体检与场景变量一键插入芯片**、**论坛超级群子话题可视化发现与一键选择**、**收藏夹试发预览**、**发后自动置顶（有管理权限群自动静默置顶，无权限自动跳过）**、**跨号同群防撞车轮换**、**发后定时自毁撤回（3–60 分钟，持久化队列跨重启、备份恢复与 SQLite→MySQL 迁移零丢失）**、**多轮群发掉号热备池自动接管（`standby_tag`）**、多账号并行（1–5 并发）、单账号故障隔离、静默时段控制、目标组方案预设、**任务详情一键「编辑重发」将历史任务参数载入表单微调**与定时任务（单次/每日/抖动/星期过滤/下次执行时间推算、**定时计划历史执行记录抽屉下钻与在线编辑 CRM 追单多步话术**，自动剔除失效/疑似冻结号）。
- **群线索采集、CRM 转化漏斗、话术 A/B 归因与自动追单**：支持多群合并去重采集可见成员或近期活跃发言者，按活跃度/Premium 会员/管理员/去重库过滤；内置持久化 **CRM 线索池**（未触达 → 已私信 → 已回复 → 已转化漏斗统计、来源群 ROI 与**话术 A/B 变体转化归因榜**、标签快捷筛选芯片、**线索行一键直达 1 对 1 私聊窗口**、**批量改态/打标/追加或覆盖跟进备注/拉黑/移除及已选子集 CSV 导出**、外部 CSV/名单导入、**沉默线索每日自动追单计划（支持按已追次数自动切换第 1/2/3/… 阶不同话术的 Drip 递进序列与 `standby_tag` 掉号热备接管）**）及全链路单发（同样支持多图相册组与剧透遮罩）、多群发言/关键词监控私发（支持**7×24 热备池顶替**）与永久防重账本（支持服务端按状态/关键词检索及按条件筛选导出 CSV）。
- **统一聚合收件箱、AI 企业知识库 & 智能客服**：消息历史页支持一键切换**全号聚合收件箱**（多号未读汇总、**支持输入 `@用户名` / 链接、`+国际手机号`（`contacts.resolvePhone`）或 `me` 一键新建私聊及单号一键直达「⭐ 收藏夹 (Saved Messages)」云端备忘录**、**单号视图原生 Telegram 聊天文件夹分组快捷筛选与在线新建/删除管理（`messages.getDialogFilters` / `messages.updateDialogFilter`，内置「未读私聊 / 工作群组 / 订阅频道 / 机器人」一键模板）、按分类一键清空全部未读红点（`POST /api/accounts/{id}/dialogs/read-all`，支持仅清频道/群聊或全量标已读）、单对话服务端共享媒体库分类直筛与实时各类计数徽标（`InputMessagesFilter*` + `messages.getSearchCounters`：图片/视频、文件文档、外链 URL、语音、投票、置顶消息一键直查与分类导出）与跨全号所有私聊/群聊/频道服务端历史消息全文检索（`messages.searchGlobal`）**、`777000` 验证码提取、**SLA 超时等待分级告警与等待最久优先排序**、**收件箱多选批量标已读 / 批量认领给我 / 批量标已解决**、**会话内消息多选一次批量删除或批量转发（≤100 条，支持无痕去来源）、群/频道单帖一键复制链接及直达「批量转发群发 / 帖子氛围组」、频道帖子评论讨论区直查与直回（`messages.getDiscussionMessage` / `messages.getReplies`，支持评论数实时展示与一键私聊高意向评论者）与一键清空全部置顶（`unpinAllMessages`）**、**会话内原生 Telegram 置顶/取消置顶对话、标记未读、一键清空 `@提及` 与 `❤反应` 红点（`messages.readMentions` / `messages.readReactions`）、归档/移出归档、静音/取消静音、单对话消息定时自毁（关闭/1天/7天/30天，`messages.setHistoryTTL`）、私聊原生拉黑/解封与超级群成员完整群管菜单（禁言 24h / 永久禁言 / 封禁踢出 / 封禁并删除广告消息，`channels.editBanned`）**、**群组/频道会话内直发 Telegram 原生投票/知识问答（`POST /api/accounts/{id}/messages/send-poll`）及消息流内交互式投票卡片实时查看比例与一键投票/撤销投票（`POST /api/accounts/{id}/messages/vote`）**、**Telegram 原生定时发送文字与附件（`schedule_date`、静默无声发送 `silent`、关闭链接预览 `no_webpage` 与图片剧透模糊遮罩 `spoiler`）及待发定时队列查看、一键立即发送（`SendScheduledMessages`）与撤回**、**会话内来信自动实时翻译开关（带本地缓存防重复消耗额度）**、**按账号标签严格多租户隔离的一键均衡轮询派单与客服交接班批量转交/释放/结单**、**站内单条消息跨对话转发**、**定时回访提醒与后台到期主动推送/首页与侧边栏预警徽标**、`/` 快捷话术弹层与**聊天栏内直接维护私聊快捷话术（支持 `support` 角色自助维护）**、多语言实时翻译、**AI 拟稿回复**与**AI 一键对话摘要 + 客户意向评级写入 CRM**）；7×24 自动回复支持**私聊 + 附加群聊关键词 / 附件 / AI 知识库自动答疑**（**按生效场景 `all`/`dm`/`group`、绑定账号标签 `account_tags` 与规则专属 AI 知识库分类 `kb_categories` 精细隔离多品牌/多语种矩阵**，群聊自动跳过兜底欢迎语防刷屏 + 单群独立持久化冷却）、**规则与 AI 知识库一键批量暂停/恢复（维护窗口开关）**、**规则命中统计排行（总命中 / AI 接管 / 群聊触发 / 一键清零）**、**命中后自动 CRM 打标/推进阶段/多租户合规坐席自动派单**与**掉号热备池自动接管（含群答疑目标继承）**，内置 **AI 企业知识库 / FAQ**（支持 JSON / Markdown 批量导入及 **AI 智能拆解原始产品文档/报价表一键生成 FAQ 草案**）实时共享注入。
- **多角色标签隔离 RBAC、开放 API Key、OpenAPI 3.0 与出站业务 Webhook**：内置 `admin` / `operator` / `support` 三角色权限模型、**防管理员误锁自身护栏**、**子账号删除或收窄标签范围时自动回收失联/跨组进行中收件箱会话**与**按账号标签分组隔离**（覆盖 REST、全类型任务、**租户隔离的一键停止全部与清理已结束任务**、动态标签池/热备池、操作日志与服务端检索导出（含**一键「Bot 矩阵流水」快捷视图预设 `preset=bot`**，前后端 SQLite/MySQL/CSV/JSON 导出全一致）、代理分配、死群退群、账号级联删除清理、**受管协议号目录沙箱导出校验**与 SSE 实时推送全链路）；支持签发长期 **Open API Key**（`tghub_...`，SHA-256 哈希落库 + 绑定角色与标签范围）、**自托管 OpenAPI 3.0.3 规范接口（`GET /api/openapi.json`，100% 全量覆盖全部 294 个 REST 路由与 336 项 HTTP 操作并内置单测零漂移回归门禁，支持设置页一键下载导入 Postman / Apifox / n8n）**和 **HMAC-SHA256 签名出站 JSON 业务事件 Webhook**（全覆盖 `inbound_dm` / `lead_created` / `lead_status_changed` / `task_finished` / `account_error` / `follow_up_due`，内置瞬态网络/429/5xx 自动退避重试、50 条投递流水与一键重放，无缝对接 n8n / ERP / 外部 CRM）。
- **双数据库引擎、深色模式、监控指标与安全加固**：默认零配置内置 SQLite，支持一键切换 **MySQL 5.7 / 8.0 / 8.4 / MariaDB**（自动 `InnoDB utf8mb4` 建表、崩溃恢复、Web 端连通测试、从本地 SQLite 一键无损迁移、整库备份 ZIP/本地滚动自动快照与跨库恢复）；前端支持**全站深浅色主题自适应**、统一自定义下拉组件、**全控制台可搜索健康过滤多号选择器与内联一键清空搜索**、驾驶舱异常/冻结号一键下钻排查与**全站 8 维一键运维健康体检中心（`GET /api/system/diagnostics`，0–100 综合健康分实时巡检口令安全/账号存活/代理密度/Bot 矩阵/定时任务/AI/出站 Webhook/自动备份并支持一键跳转修复）**；内置 **`/api/system/metrics`**（JSON + `?format=prometheus` 完整 OpenMetrics 规范指标，含冻结号独立监控与全量 `# HELP`/`# TYPE` 声明，便于 1Panel / Grafana / Uptime Kuma 监控）、**云厂商元数据 SSRF 防护**（AWS/GCP/Azure/阿里云 ECS/腾讯云 + IPv6 IMDSv2 + DNS 解析复检）、**Telegram UTF-16 安全截断防超限**、`PBKDF2-HMAC-SHA256` 10 万轮密码哈希、ZIP 炸弹防护、Range 媒体播放与 Gzip 压缩。

## 项目目录结构

```text
tg-panel-rs/
├── Dockerfile                    # 多阶段构建（pnpm frozen-lockfile + Rust release + gosu 权限入口）
├── docker-compose.yml            # 1Panel 生产编排（直拉 GHCR 镜像 + 1panel-network + 对接自建 MySQL / 可选 SQLite）
├── .env.example                  # 1Panel / Docker Compose 环境变量模板
├── DEPLOY_1PANEL.md              # 1Panel 面板生产部署、OpenResty 反代与排障指南
├── src/                          # Rust 服务端源码（Axum + Tokio + grammers 0.12）
│   ├── main.rs                   # 服务启动、组件装配与优雅停机入口
│   ├── config.rs                 # 环境变量配置、数据目录规划与上传路径沙箱校验
│   ├── auth.rs                   # v3 PBKDF2-HMAC-SHA256 哈希、JWT token_version 吊销、RBAC 角色鉴权与防爆破限流
│   ├── error.rs                  # 统一错误类型与 Telegram RPC 中文化映射
│   ├── models.rs                 # 前后端共享领域数据模型
│   ├── notify.rs                 # Webhook / Telegram Bot 异步告警（含代理与 30s 防风暴冷却）
│   ├── scheduler.rs              # 定时任务调度、缓存/日志定期清理、空闲连接与过期登录态回收
│   ├── tests.rs                  # 全量单元测试与真实 MySQL 集成测试套件
│   ├── api/                      # HTTP API 路由层与前端静态资源嵌入
│   │   ├── mod.rs                # 路由装配、SSE 推送、安全响应头与 SPA 托管
│   │   ├── accounts/             # 账号管理（mod / import_export / phone_login / security_groups）
│   │   ├── bots.rs               # 多 Telegram Bot 矩阵管理、命令/Webhook/自动回复与广播接口
│   │   ├── system/               # 系统运维（mod / users / settings_db / templates_schedules / logs_backup / proxies / kb_apikeys / openapi）
│   │   ├── broadcast.rs          # 群发配图/富媒体上传、收藏夹试发预览与任务创建
│   │   ├── direct.rs             # 单发/名单私发/监控/线索采集/CRM线索池/自动回复规则与去重账本接口
│   │   ├── groups.rs             # 链接解析、预检、主号同步、批量加群/退群接口
│   │   ├── growth.rs             # 频道搬运模拟与任务、批量拉人进群、帖子氛围互动、申诉与清理会话
│   │   ├── history.rs            # 对话历史、全号聚合收件箱、翻译、AI拟稿/摘要、Range 媒体代理与在线回复
│   │   └── profile.rs            # 头像裁剪上传、用户名生成/查重与资料应用
│   ├── storage/                  # 双引擎持久化抽象层
│   │   ├── mod.rs                # Storage 统一外观、SQLite→MySQL 迁移、ZIP 备份/跨库恢复
│   │   ├── sqlite_store.rs       # 内置 SQLite WAL + JSONL 实现
│   │   └── mysql_store.rs        # MySQL / MariaDB InnoDB utf8mb4 实现
│   ├── tasks/                    # 后台异步任务调度与执行器
│   │   ├── mod.rs                # TaskManager（生命周期、断点恢复、克隆、重跑失败与 SSE）
│   │   └── workers/              # 按业务域拆分的任务执行器
│   │       ├── mod.rs            # 任务配置结构体与统一分发入口
│   │       ├── account_tasks.rs  # 登录检测、双向受限检测、用户名查重
│   │       ├── profile_tasks.rs  # 批量资料/头像/用户名修改
│   │       ├── group_tasks.rs    # 批量加群、批量退群、一键静音归档
│   │       ├── broadcast_tasks.rs# 多轮并发群发、单号熔断、静默时段与 copy_media 图片复用
│   │       ├── direct_tasks.rs   # 批量单发、指定名单私发、多群发言/关键词监控与发送号轮询池
│   │       ├── auto_reply_tasks.rs# 私聊关键词/正则/兜底与 AI 知识库自动回复后台监听执行器
│   │       ├── relay_tasks.rs    # 7×24 频道/群组搬运（相册合并、跨号媒体复用、规则与 AI 洗稿）
│   │       ├── growth_ops_tasks.rs# 批量拉人进群、定向帖子互动氛围组、@SpamBot 自动申诉与会话清痕
│   │       └── warmup_tasks.rs   # 自动化养号（浏览频道/标记已读/随机 Emoji 互动/收藏夹备忘/池内互聊）
│   └── telegram/                 # Telegram MTProto 协议交互层
│       ├── client.rs / proxy.rs  # 托管客户端封装、SOCKS5 与 HTTP CONNECT 隧道桥接
│       ├── session.rs / parser.rs# Telethon/StringSession/tdata 编解码、链接与 Spintax 解析
│       ├── limiter.rs            # 跨任务单账号共享限流器与可中断倒计时
│       └── *_ops.rs              # 账号 / Bot / 群组 / 群发 / 私信 / 历史消息协议原语
└── web/                          # Vue 3 + TypeScript + Tailwind v4 前端控制台
    └── src/
        ├── main.ts / App.vue     # 前端入口与主工作区壳层
        ├── api/                  # 类型定义（types）、HTTP/401 拦截（http）、格式化器与 API 客户端
        ├── stores/app.ts         # 全局响应式状态仓库与 SSE 实时通道
        ├── composables/          # 可复用组合式工具（如 useSessionDraft 表单草稿暂存）
        ├── utils/                # 纯展示辅助工具（如 chatFormat 聊天格式化与验证码提取）
        ├── components/           # 公共与按域分组组件（layout / accounts / history: DialogListSidebar, ChatComposer, MediaLightbox）
        └── views/                # 控制台核心业务页面（含 AutoReplyView / LeadScrapeView / WarmupView 等）
```

## 快速部署（1Panel / Docker Compose + GHCR 镜像）

仓库默认提供面向 **1Panel** 适配的 [`docker-compose.yml`](docker-compose.yml) 与 [`.env.example`](.env.example)，直接拉取 GitHub Actions 自动构建的 GHCR 镜像 `ghcr.io/jacqueshuang8192/tg-hub:latest`，零源码、零本地编译，并默认接入 `1panel-network` 对接你自建的 MySQL / MariaDB（完整 1Panel 面板与 OpenResty 反代配置详见 [`DEPLOY_1PANEL.md`](DEPLOY_1PANEL.md)）。

### 方式一：1Panel 面板一键编排（推荐，对接 1Panel 自建 MySQL）

1. 在 1Panel **「应用商店」** 安装 MySQL / MariaDB，创建 `utf8mb4` 数据库（如 `tg_panel`）并允许 `%` 或 Docker 网段访问。
2. 进入 1Panel **「容器 → 编排 → 创建编排」**：
   - **编排内容** 直接粘贴 [`docker-compose.yml`](docker-compose.yml)；
   - **环境变量** 粘贴 [`.env.example`](.env.example)，修改 `ADMIN_PASSWORD` 与 `MYSQL_HOST`（填 1Panel MySQL 容器名，如 `1Panel-mysql-xxxx`）、`MYSQL_USER`、`MYSQL_PASSWORD`、`MYSQL_DATABASE`。
3. 点击确认即可自动拉取 `ghcr.io/jacqueshuang8192/tg-hub:latest` 并初始化全部 19 张 `InnoDB utf8mb4` 业务表（若想使用内置 SQLite，将 `MYSQL_HOST` 留空即可）。

### 方式二：命令行 Docker Compose 启动

```bash
# 若当前服务器未安装 1Panel，先创建共享网络（1Panel 环境已自带，跳过此步）
docker network create 1panel-network 2>/dev/null || true

cp .env.example .env
# 编辑 .env，务必修改 ADMIN_PASSWORD 以及自建 MySQL 连接信息（留空 MYSQL_HOST 则用内置 SQLite）
vim .env

docker compose pull && docker compose up -d
```

### 从本地 SQLite 一键迁移至 MySQL

若此前已在 SQLite 模式下运行并导入了账号、模板、任务或防重记录：
1. 保持原有 `./data` 目录挂载不变（Telegram `.session` 文件仍保存在 `./data/sessions`）；
2. 配置 `DATABASE_URL` 启动进入 MySQL 模式；
3. 打开 Web 控制台 → **系统设置** → **MySQL 数据库配置与连通测试**，点击「**从本地 SQLite 一键导入到当前 MySQL**」，即可幂等迁移全部配置、账号元信息、群缓存、模板、目标组、定时任务、任务进度、防重账本与历史日志。

> 如国内服务器拉取 Docker Hub 或 npm 较慢，可通过构建参数指定镜像加速源：
> ```bash
> docker build \
>   --build-arg NPM_REGISTRY=https://registry.npmmirror.com \
>   --build-arg NODE_IMAGE=<mirror>/library/node:22-bookworm-slim \
>   --build-arg RUST_IMAGE=<mirror>/library/rust:1-slim-bookworm \
>   --build-arg RUNTIME_IMAGE=<mirror>/library/debian:bookworm-slim \
>   -t tg-panel-rs:latest .
> ```

启动后默认监听 `http://127.0.0.1:8080`（推荐配合 1Panel OpenResty / Nginx 反代与 HTTPS 访问；如需直接公网 IP 访问请在 `.env` 设置 `BIND_HOST=0.0.0.0`）。

> `./data` 目录（挂载为容器内 `/data`）说明：
> - `sessions/` & `manual_masters/`：导入及手动登录的 `.session` + `.json`（SQLite 与 MySQL 模式均存于此）
> - `uploads/` & `media_cache/`：上传素材与媒体缓存（支持系统设置中自动/手动清理）
> - `tg_panel.sqlite3` / `detection_sent.sqlite3` / `tasks.jsonl`：SQLite 模式下的本地数据文件（切换 MySQL 后改存于 MySQL）

## 本地开发运行

```bash
# 1. 构建前端产物（内嵌进 Rust 二进制）
cd web && pnpm install && pnpm run build && cd ..

# 2. SQLite 模式运行
ADMIN_PASSWORD=yourpass cargo run --release

# 或 MySQL 模式运行
DATABASE_URL="mysql://root:pass@127.0.0.1:3306/tg_panel" ADMIN_PASSWORD=yourpass cargo run --release
```
