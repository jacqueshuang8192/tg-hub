//! `tg-panel-rs` 服务端主入口。
//!
//! 负责初始化日志订阅器、加载环境配置与数据库（SQLite 或 MySQL）、
//! 组装全局应用状态（任务管理器、聊天连接池、手机号登录管理器、SSE 广播通道），
//! 启动后台定时调度器与 Axum HTTP 服务，并在收到退出信号时执行优雅停机。

mod api;
mod auth;
mod config;
mod error;
mod models;
mod notify;
mod scheduler;
mod storage;
mod tasks;
mod telegram;

#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::api::{AppState, build_router};
use crate::auth::LoginRateLimiter;
use crate::config::AppConfig;
use crate::scheduler::spawn_scheduler;
use crate::storage::Storage;
use crate::tasks::TaskManager;
use crate::telegram::account_ops::PhoneLoginManager;
use crate::telegram::history_ops::HistoryClientPool;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 1. 初始化结构化日志输出（支持通过 RUST_LOG 环境变量动态调整日志级别）
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "tg_panel_rs=info,tower_http=info".into()),
        )
        .init();

    // 2. 加载环境变量配置并确保数据目录及子目录就绪
    let cfg = AppConfig::load()?;

    // 3. 初始化双引擎持久化层（按 DATABASE_URL 自动选择 MySQL 或内置 SQLite）
    let storage = Arc::new(Storage::open_from_config(&cfg)?);
    // 结合数据库已保存密码哈希判断是否仍在使用默认密码，避免在线改密后重启误报
    if crate::auth::is_using_default_password(&cfg, &storage) {
        warn!(
            "当前正在使用默认管理员密码（'admin123'），生产公网部署请设置 ADMIN_PASSWORD 或在线修改密码！"
        );
    }
    // 读取全局令牌版本号，用于修改密码后立即令所有旧 JWT 会话失效
    let token_version = Arc::new(AtomicI64::new(storage.get_token_version().unwrap_or(1)));

    // 4. 构建跨请求共享的运行时组件
    let (sse_tx, _) = broadcast::channel(512);
    let phone_logins = Arc::new(PhoneLoginManager::new());
    let login_limiter = Arc::new(LoginRateLimiter::new());
    let history_pool = Arc::new(HistoryClientPool::new());
    let tasks = TaskManager::new(
        Arc::clone(&storage),
        cfg.uploads_dir(),
        Arc::clone(&history_pool),
        sse_tx.clone(),
    );

    // 5. 先绑定监听端口再启动后台调度与自动续跑，避免端口冲突启动失败时误清空常驻任务待续跑队列
    let shutdown_cancel = CancellationToken::new();
    let state = AppState {
        config: cfg.clone(),
        storage: Arc::clone(&storage),
        tasks: Arc::clone(&tasks),
        phone_logins: Arc::clone(&phone_logins),
        login_limiter,
        token_version,
        history_pool: Arc::clone(&history_pool),
        sse_tx,
        shutdown_cancel: shutdown_cancel.clone(),
        started_at: std::time::Instant::now(),
    };

    let app = build_router(state);
    let addr: SocketAddr = if cfg.host.contains(':') && !cfg.host.starts_with('[') {
        format!("[{}]:{}", cfg.host, cfg.port).parse()?
    } else {
        format!("{}:{}", cfg.host, cfg.port).parse()?
    };
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(
        "tg-panel-rs v{} 正在监听 http://{} (数据目录={}, 存储引擎={})",
        env!("CARGO_PKG_VERSION"),
        addr,
        cfg.data_dir.display(),
        cfg.db_backend_label()
    );

    // 6. 端口绑定成功后启动后台常驻调度器（定时任务、待自毁队列、缓存与连接清理）与常驻任务错峰自动续跑
    let scheduler_handle = spawn_scheduler(
        cfg.clone(),
        Arc::clone(&storage),
        Arc::clone(&tasks),
        Arc::clone(&history_pool),
        Arc::clone(&phone_logins),
        shutdown_cancel.clone(),
    );
    tasks.spawn_boot_auto_resume(shutdown_cancel.clone());

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(
        Arc::clone(&tasks),
        shutdown_cancel.clone(),
    ))
    .await?;

    // HTTP 服务已停止接收新请求且在线 SSE 已断开，此时捕获全部常驻任务并有序等待任务与调度器完成断点/待自毁回队落盘
    let running_count = tasks.running_ids().len();
    let captured_resident = tasks.capture_resident_tasks_for_auto_resume();
    if !captured_resident.is_empty() {
        info!(
            "已登记 {} 个常驻任务，下次容器启动将按设置自动续跑。",
            captured_resident.len()
        );
    }
    info!("收到退出信号，正在停止 {running_count} 个运行中任务并等待断点落盘...");
    tasks.stop_all();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        phone_logins.clear_all(),
    )
    .await;
    let remaining = tasks
        .wait_all_stopped(std::time::Duration::from_secs(10))
        .await;
    // 等待调度器及其进行中的待自毁回队任务收尾，避免进程直接退出丢失未撤回队列条目
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), scheduler_handle).await;
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        history_pool.clear_all(),
    )
    .await;
    if remaining == 0 {
        info!("全部运行中任务已安全停止并保存断点。");
    } else {
        warn!("优雅停机超时，仍有 {remaining} 个任务处于收尾阶段。");
    }

    // 在 HTTP 服务、后台任务与调度器彻底收尾后再执行最终 SQLite WAL 截断落盘，保证数据零丢失
    let storage_for_wal = Arc::clone(&storage);
    let _ = tokio::task::spawn_blocking(move || storage_for_wal.checkpoint_wal()).await;

    Ok(())
}

/// 监听系统退出信号（Ctrl+C / SIGTERM）：立即闭锁任务启动门闩并取消 `shutdown_cancel`，
/// 让 Axum 立刻停止接收新 HTTP 请求并断开 SSE，再由主流程统一收尾后台任务与连接池。
async fn shutdown_signal(tasks: Arc<TaskManager>, shutdown_cancel: CancellationToken) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => {
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tasks.begin_shutdown();
    shutdown_cancel.cancel();
}
