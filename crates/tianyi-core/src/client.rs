//! 天翼云盘 API 客户端
//!
//! 移植自 OpenList `drivers/189pc`，实现了签名请求、登录、会话刷新、
//! 文件列表/操作、批量任务、上传、下载等。

use crate::config::AppConfig;
use crate::lock_or_recover;
use crate::models::{AccountConfig, TokenInfo};
mod files;
mod requests;
mod session;
use crate::{ConfigStore, Space};
use reqwest::Client;
use session::Session;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// 浏览器 UA（天翼云接口对 UA 敏感，降级路径也必须保留）
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36";

/// 天翼云盘常量
pub mod consts {
    pub const ACCOUNT_TYPE: &str = "02";
    pub const APP_ID: &str = "8025431004";
    pub const CLIENT_TYPE: &str = "10020";
    pub const VERSION: &str = "6.2";

    pub const WEB_URL: &str = "https://cloud.189.cn";
    pub const AUTH_URL: &str = "https://open.e.189.cn";
    pub const API_URL: &str = "https://api.cloud.189.cn";
    pub const UPLOAD_URL: &str = "https://upload.cloud.189.cn";

    pub const RETURN_URL: &str = "https://m.cloud.189.cn/zhuanti/2020/loginErrorPc/index.html";

    pub const PC: &str = "TELEPC";
    pub const MAC: &str = "TELEMAC";
    pub const CHANNEL_ID: &str = "web_cloud.189.cn";

    pub const USER_INVALID_OPEN_TOKEN: &str = "UserInvalidOpenToken";
}

/// 构建 API 请求客户端
///
/// 构建失败不再 panic。`default_headers` 里只有浏览器模拟用的 Accept / Referer，
/// 真正决定请求能否通过校验的 `Date` / `SessionKey` / `Signature` 由
/// `signature_header` 逐请求注入，因此丢掉默认头不影响签名与加密
/// 路径的正确性；仅 cookie 复用（登录态、验证码会话）能力下降，故降级时记 warn。
/// 极端情况下再退到 reqwest 的默认客户端（该客户端内部的 TLS 初始化失败由 reqwest
/// 自己决定，已无更低一层的降级空间）。
fn build_http_client() -> Client {
    let primary = Client::builder()
        .user_agent(USER_AGENT)
        .cookie_store(true)
        .default_headers({
            let mut h = reqwest::header::HeaderMap::new();
            if let Ok(v) = reqwest::header::HeaderValue::from_str("application/json;charset=UTF-8")
            {
                h.insert(reqwest::header::ACCEPT, v);
            }
            if let Ok(v) = reqwest::header::HeaderValue::from_str(consts::WEB_URL) {
                h.insert(reqwest::header::REFERER, v);
            }
            h
        })
        .timeout(Duration::from_secs(120))
        .build();

    match primary {
        Ok(c) => c,
        Err(e) => {
            log::warn!("build http client failed, fallback to minimal client: {e}");
            match Client::builder()
                .user_agent(USER_AGENT)
                .timeout(Duration::from_secs(120))
                .build()
            {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("build minimal http client failed, fallback to default: {e}");
                    Client::new()
                }
            }
        }
    }
}

/// 天翼云盘 API 客户端
pub struct TianyiClient {
    http: Client,
    config: AppConfig,
    account: std::sync::Mutex<AccountConfig>,
    session: Arc<Session>,
    upload_base: std::sync::Mutex<Option<String>>,
    #[cfg(test)]
    pub(crate) api_base: String,
}

impl TianyiClient {
    /// 使用配置和账号创建客户端
    pub fn new(config: AppConfig, account: AccountConfig) -> Self {
        Self::connect(config, account, None)
    }

    /// 仅已保存账号使用此构造函数。刷新只更新建立会话时的那条凭据。
    pub fn with_store(config: AppConfig, account: AccountConfig, store: ConfigStore) -> Self {
        Self::connect(config, account, Some(store))
    }

    fn connect(config: AppConfig, account: AccountConfig, store: Option<ConfigStore>) -> Self {
        TianyiClient {
            http: build_http_client(),
            config,
            session: Arc::new(Session::new(&account, store)),
            account: std::sync::Mutex::new(account),
            upload_base: std::sync::Mutex::new(None),
            #[cfg(test)]
            api_base: consts::API_URL.to_owned(),
        }
    }

    /// 设置上传基地址覆盖（供测试注入本地 mock 服务）
    #[cfg(test)]
    pub fn set_upload_base(&self, url: &str) {
        *lock_or_recover(&self.upload_base) = Some(url.to_string());
    }

    /// 获取上传基地址（测试覆盖优先）
    pub fn upload_base_url(&self) -> String {
        lock_or_recover(&self.upload_base)
            .clone()
            .unwrap_or_else(|| consts::UPLOAD_URL.to_string())
    }

    /// 获取账号配置
    pub fn account(&self) -> AccountConfig {
        lock_or_recover(&self.account).clone()
    }

    /// 修改账号配置（如切换空间类型）
    pub fn set_account<F: FnOnce(&mut AccountConfig)>(&self, f: F) {
        let mut acc = lock_or_recover(&self.account);
        f(&mut acc);
    }

    /// 获取账号配置的可变引用
    pub fn account_mut(&self) -> std::sync::MutexGuard<'_, AccountConfig> {
        lock_or_recover(&self.account)
    }

    /// 当前凭据的快照。账号配置中的 token 只代表初始值。
    pub fn token(&self) -> TokenInfo {
        self.session.token()
    }

    /// 构造新的空间视图。同一登录共享刷新结果，空间和家庭 ID 各自独立。
    pub fn for_space(&self, space: Space) -> Self {
        let client = self.clone_for_transfer();
        client.set_account(|a| a.space_type = space.as_str().into());
        client
    }

    fn api_url(&self) -> &str {
        #[cfg(test)]
        {
            &self.api_base
        }
        #[cfg(not(test))]
        {
            consts::API_URL
        }
    }

    /// 判断是否家庭云
    pub fn is_family(&self) -> bool {
        lock_or_recover(&self.account).is_family()
    }

    /// 获取家庭云 ID
    pub fn family_id(&self) -> String {
        lock_or_recover(&self.account).family_id.clone()
    }

    /// 获取 http 客户端引用（供上传下载复用 cookie）
    pub fn http_client(&self) -> &Client {
        &self.http
    }

    /// 分片上传专用客户端：与 OpenList `base.HttpClient` 一致，
    /// 不携带 API 默认头（Referer/Accept），避免上传 CDN 拒绝。
    /// 上传 URL 由服务端签名，仅需 part headers + clientSuffix。
    pub fn upload_client(&self) -> &Client {
        static UPLOAD: OnceLock<Client> = OnceLock::new();
        UPLOAD.get_or_init(|| {
            Client::builder()
                .user_agent(USER_AGENT)
                .timeout(Duration::from_secs(48 * 60 * 60))
                .build()
                .unwrap_or_else(|e| {
                    log::warn!("build upload client failed, fallback to default: {e}");
                    Client::new()
                })
        })
    }

    /// 冻结当前账号设置和空间，共用该登录的连接池与会话
    pub fn clone_for_transfer(&self) -> Self {
        TianyiClient {
            http: self.http.clone(),
            config: self.config.clone(),
            account: std::sync::Mutex::new(self.account()),
            session: Arc::clone(&self.session),
            upload_base: std::sync::Mutex::new(lock_or_recover(&self.upload_base).clone()),
            #[cfg(test)]
            api_base: self.api_base.clone(),
        }
    }
}

#[cfg(test)]
mod tests;
