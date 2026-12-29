ARG NODE_IMAGE=node:22-bookworm-slim
ARG RUST_IMAGE=rust:1-slim-bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim
ARG NPM_REGISTRY=https://registry.npmjs.org
# 可选国内加速参数（默认留空直连官方源；国内服务器本地构建可传如 APT_MIRROR=mirrors.aliyun.com 与 CARGO_MIRROR=sparse+https://rsproxy.cn/index/）
ARG APT_MIRROR=
ARG CARGO_MIRROR=

# ============================================================
# Stage 1: Build Vue 3 Web Console
# ============================================================
FROM ${NODE_IMAGE} AS web-builder
ARG NPM_REGISTRY
WORKDIR /app/web
COPY web/package.json web/pnpm-lock.yaml ./
RUN corepack enable \
    && COREPACK_NPM_REGISTRY="${NPM_REGISTRY}" corepack prepare pnpm@10 --activate \
    && pnpm config set registry "${NPM_REGISTRY}" \
    && pnpm install --frozen-lockfile
COPY web/ ./
RUN pnpm run build

# ============================================================
# Stage 2: Build Rust Server (embeds web/dist via rust-embed)
# ============================================================
FROM ${RUST_IMAGE} AS rust-builder
ARG APT_MIRROR
ARG CARGO_MIRROR
RUN if [ -n "${APT_MIRROR}" ] && [ -f /etc/apt/sources.list.d/debian.sources ]; then \
      sed -i "s|deb.debian.org|${APT_MIRROR}|g; s|security.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list.d/debian.sources; \
    fi \
    && apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
RUN if [ -n "${CARGO_MIRROR}" ]; then \
      mkdir -p "${CARGO_HOME:-/usr/local/cargo}" && \
      printf '[source.crates-io]\nreplace-with = "mirror"\n[source.mirror]\nregistry = "%s"\n' "${CARGO_MIRROR}" > "${CARGO_HOME:-/usr/local/cargo}/config.toml"; \
    fi
WORKDIR /app

# Cache dependencies first
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src web/dist \
    && echo 'fn main() {}' > src/main.rs \
    && echo '<html></html>' > web/dist/index.html \
    && cargo build --release --locked \
    && rm -rf src web/dist

# Copy full source & built frontend assets
# 注意：当依赖缓存层(#23)未命中时，占位 fn main() {} 的构建时间会晚于 git checkout 后 COPY 进来的真实源码 mtime；
# 必须先清理 tg-panel-rs 自身产物与 .fingerprint 并 touch src/main.rs，再做字节数与特征串校验，严防打包进空壳二进制！
COPY src ./src
COPY --from=web-builder /app/web/dist ./web/dist
RUN cargo clean --release -p tg-panel-rs \
    && rm -rf target/release/tg-panel-rs target/release/deps/tg_panel_rs* target/release/deps/tg-panel-rs* target/release/.fingerprint/tg-panel-rs* \
    && find src web/dist -type f -exec touch {} + \
    && cargo build --release --locked \
    && BIN_SIZE="$(wc -c < target/release/tg-panel-rs | tr -d '[:space:]')" \
    && echo "Built tg-panel-rs release binary: ${BIN_SIZE} bytes" \
    && test "${BIN_SIZE}" -gt 5000000 \
    && grep -aFq "Asp (tg-panel-rs)" target/release/tg-panel-rs

# ============================================================
# Stage 3: Minimal Runtime Image
# ============================================================
FROM ${RUNTIME_IMAGE} AS runtime
ARG APT_MIRROR
LABEL org.opencontainers.image.source="https://github.com/jacqueshuang8192/tg-hub" \
      org.opencontainers.image.description="Self-hosted Telegram multi-account operations & messaging web control panel (Rust + Vue 3)" \
      org.opencontainers.image.title="tg-hub"

RUN if [ -n "${APT_MIRROR}" ] && [ -f /etc/apt/sources.list.d/debian.sources ]; then \
      sed -i "s|deb.debian.org|${APT_MIRROR}|g; s|security.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list.d/debian.sources; \
    fi \
    && apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata curl gosu \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 10001 tgpanel \
    && mkdir -p /data \
    && chown -R tgpanel:tgpanel /data

COPY --from=rust-builder /app/target/release/tg-panel-rs /usr/local/bin/tg-panel-rs
# 仅修正属主不为 tgpanel 的文件/目录（使用 chown -h 不解引用符号链接），避免大体积 media_cache 每次重启全量 chown -R 拖慢启动与健康检查
RUN printf '#!/bin/sh\nset -eu\nDATA_PATH="${DATA_DIR:-/data}"\nmkdir -p "$DATA_PATH"\nif [ "$(id -u)" = "0" ]; then\n  find "$DATA_PATH" \\( ! -user tgpanel -o ! -group tgpanel \\) -exec chown -h tgpanel:tgpanel {} +\n  exec gosu tgpanel /usr/local/bin/tg-panel-rs "$@"\nfi\nexec /usr/local/bin/tg-panel-rs "$@"\n' > /usr/local/bin/docker-entrypoint.sh \
    && chmod +x /usr/local/bin/docker-entrypoint.sh

ENV HOST=0.0.0.0 \
    PORT=8080 \
    DATA_DIR=/data \
    TZ=Asia/Shanghai \
    RUST_LOG=tg_panel_rs=info,tower_http=info

VOLUME ["/data"]
EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl --max-time 4 -fsS http://127.0.0.1:${PORT}/api/health || exit 1

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
