# tg-panel-rs — 1Panel 面板生产部署指南

本文档面向在 **1Panel（v1 / v2）** 面板中部署与长期运维 `tg-panel-rs`（对应仓库 `https://github.com/jacqueshuang8192/tg-hub.git`），涵盖 **GitHub Actions 自动打包 GHCR 镜像零编译部署（最推荐）**、**SQLite / 1Panel 内置 MySQL 双方案编排**、**OpenResty 反向代理与 HTTPS/SSE 避坑配置**、**宿主机代理连通** 及 **定时备份与排障**。

---

## 一、部署前准备与硬件建议

### 1. 服务器资源建议

| 部署方式 | 最低配置 | 推荐配置 | 说明 |
| --- | --- | --- | --- |
| **拉取 GHCR 预构建镜像（推荐）** | 1C 512MB | 1C 1GB+ | 零编译，直接运行 Rust 二进制，常驻内存约 30–120 MB |
| 服务器本地 `docker build` 编译 | 2C 2GB + 2GB Swap | 2C 4GB+ | `Cargo.toml` 开启了 `lto = "thin"`，源码编译峰值约需 2.5–3.5 GB 内存 |

### 2. 前置条件检查（在 1Panel 后台确认）

1. **Docker 与 Docker Compose**：可在 1Panel 左侧 **「容器 → 配置」** 确认运行正常。
2. **OpenResty**（域名 + HTTPS 访问）：在 **「应用商店」** 安装 **OpenResty**。
3. **MySQL / MariaDB**（可选）：若计划使用外部数据库，在 **「应用商店」** 安装 **MySQL 8.x** 或 **MariaDB**；否则直接使用内置 SQLite。
4. **1Panel 默认网络**：在 **「容器 → 网络」** 确认存在 `1panel-network`（安装应用时 1Panel 会自动创建）。

---

## 二、获取 Docker 镜像（3 种方式任选其一）

### 方式 A：通过 GitHub Actions 自动打包并从 GHCR 直接拉取（最推荐，服务器零编译）

仓库已内置 [`.github/workflows/docker-publish.yml`](.github/workflows/docker-publish.yml)，推送代码到 GitHub 后会自动执行 **前端 TypeScript + Vite 构建校验 → Rust 单元测试 → Docker 镜像构建并推送到 GHCR**，无需额外配置密钥（使用 GitHub 内置 `GITHUB_TOKEN`）：

- **推送至 `main` / `master` 分支**：自动构建 `linux/amd64` 并发布 `ghcr.io/jacqueshuang8192/tg-hub:latest` 与 `:sha-xxxxxxx`。
- **推送版本标签（如 `git tag v0.5.0 && git push origin v0.5.0`）**：自动构建 `linux/amd64,linux/arm64` 双架构并发布 `:0.5.0` / `:0.5`。
- **手动触发**：在 GitHub 仓库 **Actions → Build and Publish Docker Image (GHCR) → Run workflow** 可手动选择单架构或双架构构建。

#### 首次推送代码到 GitHub 触发打包：

```bash
# 如本地尚未初始化 Git 仓库
git init -b main
git remote add origin https://github.com/jacqueshuang8192/tg-hub.git
git add .
git commit -m "feat: 1Panel friendly optimizations and GHCR docker workflow"
git push -u origin main
```

#### 在 1Panel 中配置 GHCR 拉取权限（仅当镜像为私有时需要）：

- **方案 1（公开仓库推荐）**：首次构建完成后，在 GitHub 仓库右侧 **Packages → `tg-hub` → Package settings → Change visibility** 改为 **Public**，此后任何服务器可直接免密拉取 `ghcr.io/jacqueshuang8192/tg-hub:latest`。
- **方案 2（保持私有镜像）**：
  1. 在 GitHub **Settings → Developer settings → Personal access tokens (Tokens classic)** 生成一个勾选 `read:packages` 权限的 PAT；
  2. 在 1Panel 左侧 **「容器 → 仓库 → 添加仓库」**：
     - **名称**：`ghcr`
     - **仓库地址**：`ghcr.io`
     - **协议**：`https`
     - **认证**：开启，用户名填 `jacqueshuang8192`，密码填刚生成的 PAT。

---

### 方式 B：服务器本地源码构建（4GB+ 内存服务器）

上传源码到 `/opt/tg-panel-rs` 后，在 1Panel **「主机 → 终端」** 执行：

```bash
cd /opt/tg-panel-rs

# 海外服务器直接构建
docker build -t ghcr.io/jacqueshuang8192/tg-hub:latest .
```

如服务器在国内且拉取 npm / apt / crates.io 较慢，可传入内置加速参数（`Dockerfile` 已原生支持 `APT_MIRROR`、`CARGO_MIRROR`、`NPM_REGISTRY`）：

```bash
cd /opt/tg-panel-rs

docker build \
  --build-arg NPM_REGISTRY=https://registry.npmmirror.com \
  --build-arg APT_MIRROR=mirrors.aliyun.com \
  --build-arg CARGO_MIRROR=sparse+https://rsproxy.cn/index/ \
  --build-arg NODE_IMAGE=docker.1ms.run/library/node:22-bookworm-slim \
  --build-arg RUST_IMAGE=docker.1ms.run/library/rust:1-slim-bookworm \
  --build-arg RUNTIME_IMAGE=docker.1ms.run/library/debian:bookworm-slim \
  -t ghcr.io/jacqueshuang8192/tg-hub:latest .
```

---

### 方式 C：本地电脑打包后离线导入 1Panel（无外网拉取时备用）

在本地开发机（Apple Silicon Mac 面向 x86_64 服务器时务必加 `--platform linux/amd64`）：

```bash
docker buildx build --platform linux/amd64 -t ghcr.io/jacqueshuang8192/tg-hub:latest --load .
docker save ghcr.io/jacqueshuang8192/tg-hub:latest | gzip > tg-hub-amd64.tar.gz
```

将 `tg-hub-amd64.tar.gz` 上传至 `/opt/tg-panel-rs/`，然后在 1Panel **「容器 → 镜像 → 导入镜像」** 导入即可。

---

## 三、在 1Panel 中创建编排并启动容器

仓库根目录的 [`docker-compose.yml`](docker-compose.yml) 与 [`.env.example`](.env.example) 已原生适配 1Panel：
- 直接拉取 GitHub Container Registry 预构建镜像 `ghcr.io/jacqueshuang8192/tg-hub:latest`（无 `build:` 源码依赖，可直接粘贴到 1Panel 使用）；
- 默认接入 1Panel 共享网络 `1panel-network`，可直接连接你在 1Panel 应用商店自建的 MySQL / MariaDB（也支持宿主机 MySQL 或外部云 RDS；若留空 `MYSQL_HOST` 则自动回退内置 SQLite）。

### 第 1 步：在自建 MySQL 中创建数据库（以 1Panel 应用商店 MySQL 为例）

1. 在 1Panel **「应用商店」** 安装 **MySQL 8.x**（或 **MariaDB**）。
2. 进入 **「数据库 → MySQL → 创建数据库」**：
   - **名称**：`tg_panel`
   - **字符集**：`utf8mb4`
   - **用户名**：`tgpanel`（或自定义）
   - **密码**：随机生成强密码
   - **访问权限**：选 **「所有人（`%`）」** 或指定 Docker 内网段（跨容器连接不要选仅 `localhost`）
3. 进入 **「容器 → 容器」**，记下 MySQL 容器的实际容器名（如 `1Panel-mysql-xxxx` 或 `mysql`）。
   - *说明*：若你的 MySQL 直接装在宿主机系统而非 1Panel 容器中，`MYSQL_HOST` 填 `host.docker.internal`（需 MySQL 监听非仅 `127.0.0.1` 并对 Docker 网段放行 `3306`）；若是云厂商 RDS，直接填 RDS 内网/公网地址即可。

### 第 2 步：在 1Panel 创建编排

1. （可选）若想把持久化目录放在自定义路径（如 `/opt/tg-hub/data`），先在 1Panel **「文件」** 中新建该目录；否则保持 `HOST_DATA_DIR=./data`，数据会自动持久化到 1Panel 编排目录内。
2. 进入 1Panel 左侧 **「容器 → 编排 → 创建编排」**：
   - **名称**：`tg-hub`
   - **编排内容（`docker-compose.yml`）**：直接粘贴仓库根目录的 [`docker-compose.yml`](docker-compose.yml) 全文（无需改动 YAML）；
   - **环境变量（`.env` 栏）**：粘贴 [`.env.example`](.env.example) 内容并替换为你的真实密码与 MySQL 信息：

```env
# GitHub GHCR 镜像（默认 latest，也可指定如 :v0.5.0）
TG_PANEL_IMAGE=ghcr.io/jacqueshuang8192/tg-hub:latest
CONTAINER_NAME=tg-panel-rs
PANEL_NETWORK=1panel-network
HOST_DATA_DIR=/opt/tg-hub/data

# 仅监听 127.0.0.1 配合 OpenResty 反向代理；无反代直连公网 IP 时改 0.0.0.0 且 TRUST_PROXY=false
BIND_HOST=127.0.0.1
HOST_PORT=8080

# 【必填】修改为 12 位以上强密码
ADMIN_USERNAME=admin
ADMIN_PASSWORD=Replace_With_Strong_Password_2026!
SESSION_TTL_HOURS=168
# 配置好 OpenResty HTTPS 后改为 true；仅 HTTP 临时访问保持 false
COOKIE_SECURE=true
TRUST_PROXY=true
UPLOAD_LIMIT_MB=50

# 【必填】对接你自建的 MySQL（留空 MYSQL_HOST 则自动回退 /data 内置 SQLite）
# 使用拆分变量时服务端自动对密码做 URL 编码，完全兼容 @ : / ? # % 等特殊字符
MYSQL_HOST=1Panel-mysql-xxxx
MYSQL_PORT=3306
MYSQL_USER=tgpanel
MYSQL_PASSWORD=Your_MySQL_Password
MYSQL_DATABASE=tg_panel

TZ=Asia/Shanghai
RUST_LOG=tg_panel_rs=info,tower_http=info
```

3. 点击 **「确认」** 拉取 GHCR 镜像并启动容器。启动后应用会自动在 `tg_panel` 库中初始化全部 19 张 `InnoDB utf8mb4` 业务表与索引。

> **重要提示**：即使启用了外部 MySQL，仍必须持久化挂载 `/data` 目录，用于保存 `sessions/`、`manual_masters/`、`uploads/`、`backups/` 与 `.jwt_secret`。

> **从旧 SQLite 无损迁移至 MySQL**：保持宿主机数据目录挂载不变，配置好上方 `MYSQL_*` 并重启容器，登录 Web 控制台 → **系统设置 → MySQL 数据库配置与连通测试** → 点击 **「从本地 SQLite 一键导入到当前 MySQL」** 即可（任务明细与防重账本均已按 1,000 条事务批处理加速）。

#### 验证容器健康状态

在 1Panel **「容器 → 容器」** 确认 `tg-panel-rs` 状态为 **运行中（healthy）**，或在终端执行：

```bash
curl -fsS http://127.0.0.1:8080/api/health
```

正常返回示例（`200 OK`；容器收到退出信号进入优雅停机收尾阶段时自动返回 `503 Service Unavailable` 与 `"status":"draining"`）：
```json
{"db":"ok","db_backend":"mysql","running_tasks":0,"status":"ok","ts":1766000000,"uptime_secs":15,"version":"0.5.0"}
```

---

## 四、配置 1Panel 网站反向代理与 HTTPS（关键避坑）

### 1. 创建反向代理网站
1. 进入 1Panel 左侧 **「网站 → 网站 → 创建网站」**，选择 **「反向代理」**。
2. **主域名**：填写你的控制台域名（如 `tg.example.com`，需已解析到本机 IP）。
3. **代理地址**：填写 `http://127.0.0.1:8080`
   - *说明*：1Panel 默认安装的 OpenResty 使用 `host` 网络模式，`127.0.0.1:8080` 可直达宿主机映射端口；若你的 OpenResty 改为了桥接网络且加入了 `1panel-network`，代理地址填 `http://tg-panel-rs:8080`。

### 2. 申请 SSL 证书并开启 HTTPS
1. 在 **「网站 → 证书」** 为 `tg.example.com` 申请 Let's Encrypt 免费证书（开启自动续签）。
2. 进入该站点 **「配置 → HTTPS」**，启用 HTTPS、绑定证书并开启 **「HTTP 自动跳转 HTTPS」**。
3. 确认容器环境变量中 `COOKIE_SECURE="true"` 且 `TRUST_PROXY="true"`。

### 3. 调整 OpenResty 代理配置（必须项：防 SSE 缓冲 / 上传 413 / 长接口 504）

进入该站点 **「配置 → 反向代理 → 编辑 → 源文件」**，确保包含以下配置：

```nginx
# 1. 上传大小限制：需略大于容器的 UPLOAD_LIMIT_MB（默认 50M），否则上传 tdata.zip / 备份包会报 413
client_max_body_size 64m;

# 2. SSE 实时推送专用路由：关闭代理缓冲与 Gzip，延长长连接超时
location = /api/events {
    proxy_pass http://127.0.0.1:8080;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header X-Forwarded-Host $http_host;

    proxy_buffering off;
    proxy_cache off;
    gzip off;
    chunked_transfer_encoding on;
    proxy_read_timeout 3600s;
    proxy_send_timeout 3600s;
}

# 3. 常规 API 与静态资源代理：放宽超时以兼容聚合收件箱、批量测速、SQLite 迁移与大备份下载
location ^~ / {
    proxy_pass http://127.0.0.1:8080;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header X-Forwarded-Host $http_host;

    proxy_connect_timeout 30s;
    proxy_read_timeout 300s;
    proxy_send_timeout 300s;
}
```

> **安全说明**：服务端已优化 `TRUST_PROXY=true` 下的客户端 IP 解析逻辑，优先采信 OpenResty 覆写注入的 `X-Real-IP $remote_addr`（其次取 `X-Forwarded-For` 最右侧 IP），防止公网攻击者伪造左侧 `X-Forwarded-For` 绕过登录防爆破限流。

---

## 五、Telegram 网络代理连通配置（如服务器无法直连 Telegram）

1. **海外服务器（美/欧/日/新等）**：在 Web **「系统设置 → 全局代理」** 保持「直连模式」，点击 **「测试连通性」** 验证到 Telegram DC2 延迟即可。
2. **国内或受限网络服务器**：
   - **外部 SOCKS5 / HTTP 代理**：直接在 Web **「系统设置 → 全局代理」** 或单账号代理填写即可。
   - **复用宿主机代理（Mihomo / Clash / Sing-box / Xray）**：
     1. 宿主机代理开启 `allow-lan: true`（监听 `0.0.0.0:<端口>`）；
     2. 在 1Panel **「主机 → 防火墙」** 仅对 Docker 内网段（如 `172.16.0.0/12`）放行该端口，**切勿对 `0.0.0.0/0` 公网裸露无鉴权代理端口**；
     3. 在 Web 控制台代理主机处填 **`host.docker.internal`**（不要填 `127.0.0.1`），测试连通即可。

---

## 六、1Panel 定时备份与一键升级

### 1. 定时备份策略

`/opt/tg-hub/data`（或你配置的 `HOST_DATA_DIR`）包含全部核心资产：
- `sessions/` 与 `manual_masters/`：Telegram 协议号 `.session` + `.json`（**最重要资产，含 `auth_key`，SQLite 与 MySQL 模式均存于此**）
- `uploads/`：群发/自动回复/头像等上传素材
- `.jwt_secret`：自动生成的 JWT 签名密钥
- `tg_panel.sqlite3`、`detection_sent.sqlite3`、`tasks.jsonl`：SQLite 模式数据与日志
- `backups/`：系统内置定时滚动自动快照目录（可在 Web「系统设置 → 磁盘缓存维护与整库备份」配置自动备份周期与保留份数，支持在线一键下载或回滚恢复）
- `media_cache/`：聊天媒体缓存（可随时重建，无需重点备份）

推荐在 1Panel **「计划任务」** 中配置：
1. **目录备份**：每日备份 `/opt/tg-hub/data`（排除 `media_cache`），同步至本地或 OSS / COS / S3；
2. **数据库备份**（MySQL 模式）：每日自动备份 `tg_panel` 数据库；
3. 也可开启内置 **本地滚动自动快照**，或随时在 Web **「系统设置 → 磁盘缓存维护与整库备份」** 手动下载一致性热备份 ZIP。

### 2. 日常提交代码后的一键升级流程

1. 本地改完代码推送到 GitHub `main`（或打 `v*` Tag），等待 GitHub Actions 自动推送新镜像到 `ghcr.io/jacqueshuang8192/tg-hub:latest`。
2. （可选，大版本维护推荐）先在 Web **「定时与恢复 → 定时计划任务」** 点击 **「全部暂停」**（或调用 `POST /api/schedules/batch-toggle` 传 `{"enabled":false}`）进入维护窗口，避免升级重启前后瞬间触发大规模定时任务。
3. 在 1Panel **「容器 → 编排」** 找到 `tg-hub`：
   - 点击 **「拉取镜像」**（或在编排编辑页勾选重新拉取镜像并点击 **「确认 / 更新」**）；
   - 容器会自动优雅停机（服务端会立即断开在线 SSE、保存任务断点并完成 SQLite WAL 刷盘）后以新镜像启动。
4. 查看容器日志与 `/api/health` 确认升级完成，若此前暂停了定时计划再一键 **「全部启用」** 恢复即可。

### 3. 监控采集与 Open API / Webhook 对接

- **存活探针（公开接口）**：`GET /api/health` 返回服务状态、数据库引擎与运行时长，可直接接入 1Panel 监控或 Uptime Kuma。
- **运行指标（管理员 / API Key）**：在 **「系统设置 → 开放 API Key」** 创建 `admin` 角色的长期密钥（`tghub_...`）后，可通过请求头 `X-API-Key: tghub_...` 采集：
  - JSON 指标：`GET /api/system/metrics`（涵盖账号健康统计、运行任务数、MTProto 连接池水位、代理池健康度、CRM 线索漏斗、防重账本与近期 Webhook 投递统计）
  - Prometheus 指标：`GET /api/system/metrics?format=prometheus`（原生 `text/plain; version=0.0.4`，可直接供 Prometheus / Grafana 抓取）
- **出站业务事件 Webhook**：在 **「系统设置 → 出站业务事件 Webhook」** 配置接收端地址与密钥，服务端会自动附带 `X-TGHub-Signature-256: sha256=<HMAC>` 请求头推送 `inbound_dm`、`lead_created`、`lead_status_changed`、`task_finished`、`account_error` 等结构化 JSON 事件，并可在「投递流水」中查看最近 50 条投递记录并一键重放。

---

## 七、常见问题排查（1Panel 专属）

| 现象 | 常见原因 | 解决方法 |
| --- | --- | --- |
| 1Panel 拉取 `ghcr.io/...` 提示 `unauthorized` / `denied` | GHCR 包默认私有且 1Panel 未配仓库凭据 | 在 GitHub Package 设置中改为 Public，或在 1Panel「容器 → 仓库」添加 `ghcr.io` 与 `read:packages` PAT |
| 登录后刷新立即跳回登录页 | 用 `http://` 访问，却设置了 `COOKIE_SECURE=true` | 启用 HTTPS 域名访问，或临时将 `COOKIE_SECURE` 改为 `false` 后重启容器 |
| 左下角一直显示「重连中…」/ 进度不刷新 | OpenResty 缓冲了 `/api/events` SSE 响应 | 检查反向代理源文件是否已配置 `location = /api/events` 且 `proxy_buffering off;` |
| 提交写入接口报 `403 拒绝跨站写入请求` | OpenResty 未透传 `Host` / `X-Forwarded-Host`，或 `TRUST_PROXY=false` | 确认代理头包含 `Host $host` 与 `X-Forwarded-Host $http_host`，并设置 `TRUST_PROXY=true` |
| 上传 `tdata.zip` 或备份包报 `413` | OpenResty `client_max_body_size` 小于文件大小 | 在代理配置中调大 `client_max_body_size 64m;`（≥ `UPLOAD_LIMIT_MB`） |
| 聚合收件箱 / SQLite 迁 MySQL / 批量测速报 `504` | OpenResty 默认 `proxy_read_timeout 60s` 偏短 | 在代理配置中调大 `proxy_read_timeout 300s;` |
| 访问域名报 `502 Bad Gateway` | 容器未就绪、端口未监听或 OpenResty 非 host 网络 | 检查 `curl http://127.0.0.1:8080/api/health`；若 OpenResty 为桥接网络，代理地址改为 `http://tg-panel-rs:8080` |
| MySQL 连接报错 `Access denied` | MySQL 用户仅允许 `localhost` | 在 1Panel 将 `tgpanel` 用户访问权限改为 `%` |
| 宿主机代理连不上 | 代理主机误填 `127.0.0.1` 或宿主机防火墙拦截 Docker 网段 | 代理主机填 `host.docker.internal`，宿主机开启 Allow LAN 并放行 `172.16.0.0/12` |

---

## 八、可观测性（Prometheus / Uptime Kuma）与 Open API 接入

1. **签发只读/管理员 API Key**：登录后台前往 **系统设置 → 开放 API Key**，签发 `tghub_...` 长期令牌（服务端仅存储 SHA-256 哈希）。
2. **Prometheus / Grafana 指标抓取**：
   ```yaml
   # prometheus.yml 示例
   scrape_configs:
     - job_name: 'tg-hub'
       metrics_path: '/api/system/metrics'
       params:
         format: ['prometheus']
       authorization:
         type: 'Bearer'
         credentials: 'tghub_YOUR_ADMIN_API_KEY'
       static_configs:
         - targets: ['127.0.0.1:8080']
   ```
   内置导出 `tghub_accounts_total`、`tghub_tasks_running`、`tghub_mtproto_pool_active_leases`、`tghub_proxies_total`、`tghub_crm_leads_total`、`tghub_due_follow_ups`（到期未处理客服回访数）、`tghub_pending_auto_deletes`（持久化待自毁队列）、`tghub_auto_reply_hits_total{kind="all"|"ai"}`（自动回复与 AI 累计命中数）、`tghub_warmup_accounts_warmed` / `tghub_warmup_runs_total`（号池养号孵化进度）及 `tghub_webhook_recent_deliveries` 等核心指标。
3. **n8n / 外部 CRM 出站事件集成**：在 **系统设置 → 出站业务事件 Webhook** 填写接收地址与 HMAC-SHA256 密钥，可实时推送 `inbound_dm` / `lead_created` / `lead_status_changed` / `task_finished` / `account_error` / `follow_up_due` 6 类结构化事件，并支持在后台直接查看最近 50 条投递流水与一键失败重放。
