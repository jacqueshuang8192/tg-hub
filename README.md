# tg-panel-rs — Rust + Docker 电报多账号 Web 控制台

使用 **Rust (`axum` + `tokio` + `grammers 0.12` + `rusqlite` / `mysql`)** 与 **Vue 3 + TypeScript** 完全重构的服务端版本，单 Docker 容器运行，浏览器访问控制，支持 **内置 SQLite** 与 **MySQL / MariaDB** 双存储引擎、7×24 小时后台挂机执行任务与容器重启后的断点恢复。

## 核心功能

- **账号管理与多标签分组**：支持网页多选批量导入 **Telethon `.session + .json`**、**StringSession / Pyrogram** 及 **Telegram Desktop `tdata` ZIP**；支持手机号 + 验证码 + 2FA 手动登录主号；支持**多标签分组体系**（单号/批量追加、覆盖、移除及全站按标签一键选号）；支持登录检测、`@SpamBot` 双向限制检测、在线设备管理（查看/一键踢出其他设备）、两步验证 2FA 管理、单账号独立代理批量测速、群组缓存批量刷新与静音归档。
- **自动化养号 / 账号保活**：支持多账号按标签一键启动养号任务，自动浏览公开频道最新帖子并标记已读、随机发送正向 Emoji 表情互动、可选向自身收藏夹发送 Spintax 日常备忘，并支持保存为每日无人值守定时养号计划。
- **批量修改资料**：统一更新姓名、简介、头像（自动居中裁切正方形 JPEG），支持多行姓名池、简介池（含 Spintax）、多头像池轮询/随机分配，支持自定义前缀与长度随机生成用户名并在线查重。
- **群组操作**：支持 `@用户名`、私有邀请链接 (`t.me/+...`)、共享文件夹 (`t.me/addlist/...`) 批量加群；支持从主号一键同步已加群链接；支持跨账号批量退群（自动跳过群主）。
- **批量群发**：支持纯文字、单图/多图轮询配文、转发频道消息（支持无来源转发 `drop_author`）、Markdown/HTML 富文本、多账号并行（1–5 并发）、单账号故障隔离、静默时段控制、目标组方案预设与定时任务（单次/每日）。
- **群线索采集与指定名单私发**：支持采集群可见成员或近期活跃发言者，按机器人/管理员/无用户名/防重老用户过滤，导出 CSV/TXT 或一键带入「指定名单私发」；同时涵盖批量单发、多群发言监控与关键词/正则触发私发，支持图片私信、多发送号轮询池、单号每日上限与永久防重账本。
- **统一聚合收件箱 & 私聊关键词自动回复**：消息历史页支持一键切换**全号聚合收件箱**（并发汇总多账号未读私聊与 `777000` 验证码，点击卡片就地切号回复）；内置**私聊自动回复引擎**（优先级排序、关键词包含/正则/兜底欢迎语、排除词、Spintax + 配图复用、单用户冷却时间与命中告警推送）。
- **多角色子账号（RBAC）与深度运营报表**：内置 `admin`（超级管理员）/ `operator`（运营员）/ `support`（仅客服回复）三角色权限隔离与操作审计人追踪；首页支持 7/14/30 天切换趋势、操作分类统计、标签分组健康度、今日各号私信计数与**智能死群诊断**（一键从目标预设中清理连续失败死群）。
- **双数据库引擎与安全加固**：默认零配置内置 SQLite，支持一键切换 **MySQL 5.7 / 8.0 / 8.4 / MariaDB**（自动 `InnoDB utf8mb4` 建表、崩溃恢复、Web 端连通测试、从本地 SQLite 一键无损迁移、整库备份 ZIP/跨库恢复、标准 `PBKDF2-HMAC-SHA256` 10 万轮密码哈希、ZIP 炸弹防护、Range 媒体播放与 Gzip 压缩）。

## 项目目录结构

```text
tg-panel-rs/
├── Dockerfile                    # 多阶段构建（pnpm frozen-lockfile + Rust release + gosu 权限入口）
├── docker-compose.yml            # 单容器默认编排（内置 SQLite）
├── docker-compose.mysql.yml      # 可选叠加编排（MySQL 8.4 + InnoDB utf8mb4）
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
│   │   ├── system/               # 系统运维（mod / users / settings_db / templates_schedules / logs_backup）
│   │   ├── broadcast.rs          # 群发配图上传与任务创建
│   │   ├── direct.rs             # 单发/名单私发/监控/线索采集/自动回复规则与去重账本接口
│   │   ├── groups.rs             # 链接解析、主号同步、批量加群/退群接口
│   │   ├── history.rs            # 对话历史、全号聚合收件箱、Range 媒体代理、在线回复/发图/导出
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
│   │       ├── auto_reply_tasks.rs# 私聊关键词/正则/兜底自动回复后台监听执行器
│   │       └── warmup_tasks.rs   # 自动化养号（浏览频道/标记已读/随机 Emoji 互动/收藏夹备忘）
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

## 快速部署（Docker Compose）

### 方式一：默认内置 SQLite（零依赖，单容器）

```bash
cp .env.example .env
# 编辑 .env，务必修改 ADMIN_PASSWORD
vim .env

docker compose up -d --build
```

### 方式二：连接外部 MySQL / MariaDB（如云 RDS 或宿主机 MySQL）

1. 先在目标 MySQL 中创建空库（建议 `utf8mb4`）：
   ```sql
   CREATE DATABASE IF NOT EXISTS tg_panel CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;
   ```
2. 在 `.env` 中配置 `DATABASE_URL`（支持 `mysql://` 或 `mariadb://`，也可以拆分配置 `MYSQL_HOST` / `MYSQL_PORT` / `MYSQL_USER` / `MYSQL_PASSWORD` / `MYSQL_DATABASE`）：
   ```env
   DATABASE_URL=mysql://tgpanel:your_password@127.0.0.1:3306/tg_panel
   ```
3. 启动容器即可自动完成全部 10 张业务表的建表与索引初始化：
   ```bash
   docker compose up -d --build
   ```

### 方式三：使用内置 MySQL 8.4 容器一键编排

```bash
cp .env.example .env
# 编辑 .env 设置 ADMIN_PASSWORD 及可选的 MYSQL_PASSWORD / MYSQL_ROOT_PASSWORD
docker compose -f docker-compose.yml -f docker-compose.mysql.yml up -d --build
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

启动后浏览器访问：`http://服务器IP:8080`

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
