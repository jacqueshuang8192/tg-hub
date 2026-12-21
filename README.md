# tg-panel-rs — Rust + Docker 电报多账号 Web 控制台

使用 **Rust (`axum` + `tokio` + `grammers 0.12` + `rusqlite` / `mysql`)** 与 **Vue 3 + TypeScript** 完全重构的服务端版本，单 Docker 容器运行，浏览器访问控制，支持 **内置 SQLite** 与 **MySQL / MariaDB** 双存储引擎、7×24 小时后台挂机执行任务与容器重启后的断点恢复。

## 核心功能

- **账号管理、健康度评分与代理资产池**：支持网页多选批量导入 **Telethon `.session + .json`**、**StringSession / Pyrogram** 及 **Telegram Desktop `tdata` ZIP**（支持**导入即自动从代理池按最少绑号 + 低延迟均衡绑代理**）；支持手机号验证码 + 2FA 及扫码登录主号；支持**多标签分组体系与一键标签流转（如新号毕业→主力）**、**账号累计养号次数徽标与 CSV 导出**、**一键清理登录失效僵尸号**、**0–100 账号健康分预警**（综合登录态、双向受限、同代理 IP 密度、配额水位与资料完整度）、**持久化代理资产池**（全池并发测速、最少绑号 + 低延迟均衡分配、在线编辑代理名称与供应商备注、状态筛选检索、坏代理一键平滑故障迁移、闲置失效清理与健康清单导出）；支持登录检测、`@SpamBot` 双向检测与**批量自动申诉**、**号商回收会话清理**、批量隐私加固（含隐藏转发来源）/2FA/踢设备及**一键/每日定时批量刷新已加群缓存（`sync_groups`）**。
- **7×24 频道/群组自动搬运与 AI 洗稿**：支持多源监听与目标频道/群组矩阵分发、相册组（`grouped_id`）完整合并搬运、**冷启动历史回填（`backfill_count` 0–30 条）**、**内容精准过滤（跳过转发消息 / 跳过纯媒体无文案）**、跨账号媒体下载再上传复用、规则替换/屏蔽词/去外链、统一前后缀、AI 大模型自动洗稿润色、**可复用搬运方案预设（含热备标签池与过滤规则持久化）**、在线搬运效果模拟器及**源读取号 + 发布号全链路热备标签池自动接管**。
- **自动化养号、新号自动毕业、定向帖子氛围组与批量拉人进群**：支持多账号按标签一键启动养号任务（频道浏览/已读/随机 Emoji 互动/收藏夹备忘/池内互聊），支持**养号满 N 次自动毕业标签晋升**（如自动移除 `#新号` 并追加 `#主力`，进度持久化并支持备份迁移与驾驶舱孵化总览）；支持对指定频道/群组帖子批量刷浏览、随机 Emoji 点赞与 Spintax 暖场评论（`PostEngage`）；支持基于群成员或 CRM 线索池的合规限额**批量拉人进群**（`InviteGroup` + 单号日上限护栏）。
- **批量修改资料**：统一更新姓名、简介、头像（自动居中裁切正方形 JPEG），支持**上传新图前（或单独）一键清理账号全部历史旧头像**（防二手号/回收号历史头像穿帮）、多行姓名池、简介池（含 Spintax）、多头像池轮询/随机分配，支持自定义前缀与长度随机生成用户名并在线查重。
- **跨账号群组资产库与群组操作**：支持按群 ID 跨账号去重聚合管理全部已加群资产（覆盖账号数、发言权限、历史群发成功率、自定义业务标签/备注、**一键退选定群、多号重合群精简（每群保留 1 健康号）、一键镜像带入批量加群、筛选导出 CSV** 与一键防撞车带入群发/线索采集）；支持 `@用户名`、私有邀请链接 (`t.me/+...`)、共享文件夹 (`t.me/addlist/...`) 批量加群与链接预检、主号同步、跨账号批量退群（自动跳过群主）与智能死群治理。
- **批量群发与富媒体**：支持纯文字、单图/多图轮询配文、**视频/PDF/文档附件（≤25MB）**、转发频道消息（支持无来源转发 `drop_author`）、`no_webpage` / `silent` 选项、Markdown/HTML 富文本、**收藏夹试发预览**、**发后自动置顶（有管理权限群自动静默置顶，无权限自动跳过）**、**跨号同群防撞车轮换**、**发后定时自毁撤回（3–60 分钟，持久化队列跨重启、备份恢复与 SQLite→MySQL 迁移零丢失）**、**多轮群发掉号热备池自动接管（`standby_tag`）**、多账号并行（1–5 并发）、单账号故障隔离、静默时段控制、目标组方案预设与定时任务（单次/每日/抖动/星期过滤/下次执行时间推算，自动剔除失效/疑似冻结号）。
- **群线索采集、CRM 转化漏斗、话术 A/B 归因与自动追单**：支持多群合并去重采集可见成员或近期活跃发言者，按活跃度/Premium 会员/管理员/去重库过滤；内置持久化 **CRM 线索池**（未触达 → 已私信 → 已回复 → 已转化漏斗统计、来源群 ROI 与**话术 A/B 变体转化归因榜**、标签快捷筛选芯片、**线索行一键直达 1 对 1 私聊窗口**、批量改态/打标/拉黑/移除、外部 CSV/名单导入、**沉默线索每日自动追单计划（含 `standby_tag` 掉号热备接管）**）及全链路单发、多群发言/关键词监控私发（支持**7×24 热备池顶替**）与永久防重账本（支持服务端按状态/关键词检索及按条件筛选导出 CSV）。
- **统一聚合收件箱、AI 企业知识库 & 智能客服**：消息历史页支持一键切换**全号聚合收件箱**（多号未读汇总、`777000` 验证码提取、**SLA 超时等待分级告警与等待最久优先排序**、**按账号标签严格多租户隔离的一键均衡轮询派单与客服交接班批量转交/释放/结单**、**站内单条消息跨对话转发**、**定时回访提醒与后台到期主动推送/首页与侧边栏预警徽标**、`/` 快捷话术弹层与**聊天栏内直接维护私聊快捷话术（支持 `support` 角色自助维护）**、多语言实时翻译、**AI 拟稿回复**与**AI 一键对话摘要 + 客户意向评级写入 CRM**）；7×24 自动回复支持**私聊 + 附加群聊关键词 / 附件 / AI 知识库自动答疑**（群聊自动跳过兜底欢迎语防刷屏 + 单群独立持久化冷却）、**规则与 AI 知识库一键批量暂停/恢复（维护窗口开关）**、**规则命中统计排行（总命中 / AI 接管 / 群聊触发 / 一键清零）**、**命中后自动 CRM 打标/推进阶段/多租户合规坐席自动派单**与**掉号热备池自动接管（含群答疑目标继承）**，内置 **AI 企业知识库 / FAQ** 实时共享注入。
- **多角色标签隔离 RBAC、开放 API Key 与出站业务 Webhook**：内置 `admin` / `operator` / `support` 三角色权限模型、**防管理员误锁自身护栏**、**子账号删除或收窄标签范围时自动回收失联/跨组进行中收件箱会话**与**按账号标签分组隔离**（覆盖 REST、全类型任务、**租户隔离的一键停止全部与清理已结束任务**、动态标签池/热备池、操作日志与服务端检索导出、代理分配、死群退群、账号级联删除清理、**受管协议号目录沙箱导出校验**与 SSE 实时推送全链路）；支持签发长期 **Open API Key**（`tghub_...`，SHA-256 哈希落库 + 绑定角色与标签范围）和 **HMAC-SHA256 签名出站 JSON 业务事件 Webhook**（全覆盖 `inbound_dm` / `lead_created` / `lead_status_changed` / `task_finished` / `account_error` / `follow_up_due`，内置瞬态网络/429/5xx 自动退避重试、50 条投递流水与一键重放，无缝对接 n8n / ERP / 外部 CRM）。
- **双数据库引擎、深色模式、监控指标与安全加固**：默认零配置内置 SQLite，支持一键切换 **MySQL 5.7 / 8.0 / 8.4 / MariaDB**（自动 `InnoDB utf8mb4` 建表、崩溃恢复、Web 端连通测试、从本地 SQLite 一键无损迁移、整库备份 ZIP/本地滚动自动快照与跨库恢复）；前端支持**全站深浅色主题自适应**、统一自定义下拉组件、**全控制台可搜索健康过滤多号选择器与内联一键清空搜索**、驾驶舱异常/冻结号一键下钻排查；内置 **`/api/system/metrics`**（JSON + `?format=prometheus` 完整 OpenMetrics 规范指标，含冻结号独立监控与全量 `# HELP`/`# TYPE` 声明，便于 1Panel / Grafana / Uptime Kuma 监控）、**云厂商元数据 SSRF 防护**（AWS/GCP/Azure/阿里云 ECS/腾讯云 + IPv6 IMDSv2 + DNS 解析复检）、**Telegram UTF-16 安全截断防超限**、`PBKDF2-HMAC-SHA256` 10 万轮密码哈希、ZIP 炸弹防护、Range 媒体播放与 Gzip 压缩。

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
│   │   ├── system/               # 系统运维（mod / users / settings_db / templates_schedules / logs_backup / proxies / kb_apikeys）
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
│       └── *_ops.rs              # 账号 / 群组 / 群发 / 私信 / 历史消息协议原语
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
