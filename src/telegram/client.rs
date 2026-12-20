//! Telegram 托管客户端 [`ManagedClient`] 封装。
//!
//! 统一封装 Telethon 会话文件加载、`SenderPool` 后台网络驱动任务启动、
//! HTTP/SOCKS5 代理隧道绑定及退出时的资源自动回收（Drop / `disconnect`）。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use grammers_client::Client;
use grammers_mtsender::{ConnectionParams, NoRetries, SenderPool};
use grammers_session::storages::MemorySession;
use tokio::task::JoinHandle;

use crate::error::{AppError, AppResult, safe_invocation_error};
use crate::models::{AccountRecord, AppSettings, ProxyConfig};
use crate::telegram::proxy::{ProxyGuard, prepare_proxy_url, resolve_account_proxy};
use crate::telegram::session::{
    AccountMetadata, DeviceProfile, build_grammers_session, pick_random_device_profile,
    read_account_metadata, read_telethon_session, session_fingerprint,
};

#[allow(dead_code)]
pub struct ManagedClient {
    pub client: Client,
    pub session: Arc<MemorySession>,
    pub api_id: i32,
    pub api_hash: String,
    runner_handle: JoinHandle<()>,
    _proxy_guard: Option<ProxyGuard>,
}

impl ManagedClient {
    /// 连接已导入的 Telethon `.session` + `.json` 账号（磁盘 SQLite 会话读取与指纹校验自动卸载至 `spawn_blocking`）。
    pub async fn connect_account(
        account: &AccountRecord,
        settings: &AppSettings,
    ) -> AppResult<Self> {
        let session_path = PathBuf::from(&account.session_path);
        let json_path = PathBuf::from(&account.json_path);
        let expected_fp = account.fingerprint.clone();
        let proxy = resolve_account_proxy(&account.connection, settings)?;

        // 将同步 SQLite `.session` 读取、指纹核对与 `.json` 元数据解析移出 Tokio 异步工作线程
        let (mem_session, meta) = tokio::task::spawn_blocking(move || -> AppResult<_> {
            let telethon = read_telethon_session(&session_path)?;
            let fp = session_fingerprint(&telethon.auth_key);
            if !expected_fp.is_empty() && fp != expected_fp {
                return Err(AppError::bad_request(
                    "账号文件已变更或失效，请重新导入",
                ));
            }
            let meta = read_account_metadata(&json_path)?;
            let mem_session = build_grammers_session(&telethon);
            Ok((mem_session, meta))
        })
        .await
        .map_err(|e| AppError::internal(format!("读取账号会话文件线程异常: {e}")))??;

        Self::connect_with_session(mem_session, &meta, proxy).await
    }

    /// Connect with a fresh empty MemorySession (for manual phone + code + 2FA login),
    /// using an explicit or randomly chosen realistic Telegram Desktop device profile.
    pub async fn connect_fresh(
        api_id: i32,
        api_hash: &str,
        proxy: Option<ProxyConfig>,
        profile: Option<&DeviceProfile>,
    ) -> AppResult<Self> {
        let chosen = profile.copied().unwrap_or_else(pick_random_device_profile);
        let meta = AccountMetadata {
            api_id,
            api_hash: api_hash.to_string(),
            phone: String::new(),
            name: String::new(),
            username: String::new(),
            device_model: chosen.device_model.to_string(),
            system_version: chosen.system_version.to_string(),
            app_version: chosen.app_version.to_string(),
            lang_code: chosen.lang_code.to_string(),
            system_lang_code: chosen.system_lang_code.to_string(),
        };
        let session = Arc::new(MemorySession::default());
        Self::connect_with_session(session, &meta, proxy).await
    }

    async fn connect_with_session(
        session: Arc<MemorySession>,
        meta: &AccountMetadata,
        proxy: Option<ProxyConfig>,
    ) -> AppResult<Self> {
        let proxy_guard = match proxy {
            Some(ref cfg) => Some(prepare_proxy_url(cfg).await?),
            None => None,
        };

        let mut params = ConnectionParams::default();
        params.device_model = meta.device_model.clone();
        params.system_version = meta.system_version.clone();
        params.app_version = meta.app_version.clone();
        params.lang_code = meta.lang_code.clone();
        params.system_lang_code = meta.system_lang_code.clone();
        // Let our BroadcastLimiter handle FloodWait/SlowModeWait explicitly rather than hiding waits inside sender
        params.retry_policy = Box::new(NoRetries);
        params.proxy_url = proxy_guard.as_ref().map(|g| g.socks5_url.clone());

        let pool = SenderPool::with_configuration(Arc::clone(&session), meta.api_id, params);
        let client = Client::new(pool.handle);
        let runner = pool.runner;
        let runner_handle = tokio::spawn(async move {
            runner.run().await;
        });

        Ok(Self {
            client,
            session,
            api_id: meta.api_id,
            api_hash: meta.api_hash.clone(),
            runner_handle,
            _proxy_guard: proxy_guard,
        })
    }

    /// Check authorization with a clean timeout.
    pub async fn ensure_authorized(&self) -> AppResult<()> {
        let ok = tokio::time::timeout(Duration::from_secs(25), self.client.is_authorized())
            .await
            .map_err(|_| AppError::bad_request("连接超时，请检查网络或代理"))?
            .map_err(|e| AppError::bad_request(safe_invocation_error(&e)))?;
        if !ok {
            return Err(AppError::bad_request("登录已失效，请重新导入有效协议号"));
        }
        Ok(())
    }

    /// 判断底层 `SenderPool` 后台网络驱动任务是否仍在运行（若已退出说明连接已彻底死亡，不可继续复用）。
    pub fn is_alive(&self) -> bool {
        !self.runner_handle.is_finished()
    }

    #[allow(dead_code)]
    pub fn disconnect(self) {
        self.client.disconnect();
        self.runner_handle.abort();
    }
}

impl Drop for ManagedClient {
    fn drop(&mut self) {
        self.client.disconnect();
        self.runner_handle.abort();
    }
}
