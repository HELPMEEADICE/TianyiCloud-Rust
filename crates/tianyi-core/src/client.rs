//! 天翼云盘 API 客户端
//!
//! 移植自 OpenList `drivers/189pc`，实现了签名请求、登录、会话刷新、
//! 文件列表/操作、批量任务、上传、下载等。

use crate::config::AppConfig;
use crate::crypto;
use crate::error::{Error, Result};
use crate::lock_or_recover;
use crate::models::*;
use crate::retry;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::Client;
use std::collections::HashMap;
use std::sync::OnceLock;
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
/// [`TianyiClient::signature_header`] 逐请求注入，因此丢掉默认头不影响签名与加密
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
    /// 会话缓存（刷新后更新），内部可变以便并发刷新
    session: std::sync::Mutex<SessionCache>,
    /// 上传基地址覆盖（测试用；默认 None 使用 consts::UPLOAD_URL）
    upload_base: std::sync::Mutex<Option<String>>,
    #[cfg(test)]
    pub(crate) api_base: String,
}

/// 会话缓存（刷新后更新）
#[derive(Debug, Clone, Default)]
struct SessionCache {
    token: TokenInfo,
}

impl TianyiClient {
    /// 使用配置和账号创建客户端
    pub fn new(config: AppConfig, account: AccountConfig) -> Self {
        let http = build_http_client();
        let session = SessionCache {
            token: account.token.clone(),
        };
        TianyiClient {
            http,
            config,
            account: std::sync::Mutex::new(account),
            session: std::sync::Mutex::new(session),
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

    /// 获取会话 token
    pub fn token(&self) -> TokenInfo {
        lock_or_recover(&self.session).token.clone()
    }

    /// 获取会话 token 引用（调用方需在锁内）
    fn session_token(&self) -> TokenInfo {
        lock_or_recover(&self.session).token.clone()
    }

    /// 判断是否家庭云
    pub fn is_family(&self) -> bool {
        self.account().is_family()
    }

    /// 获取家庭云 ID
    pub fn family_id(&self) -> String {
        self.account().family_id.clone()
    }

    /// 对参数进行 AES 加密
    fn encrypt_params(&self, params: &HashMap<String, String>, is_family: bool) -> Result<String> {
        let tok = self.session_token();
        let secret = if is_family {
            tok.family_session_secret.clone()
        } else {
            tok.session_secret.clone()
        };
        if params.is_empty() {
            return Ok(String::new());
        }
        let mut keys: Vec<&String> = params.keys().collect();
        keys.sort();
        let mut buf = String::new();
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                buf.push('&');
            }
            buf.push_str(k);
            buf.push('=');
            buf.push_str(&params[*k]);
        }
        crypto::aes_ecb_encrypt(&buf, &secret[..16.min(secret.len())])
    }

    /// 生成签名头
    fn signature_header(
        &self,
        url: &str,
        method: &str,
        params_enc: &str,
        is_family: bool,
    ) -> HeaderMap {
        let (session_key, session_secret) = if is_family {
            self.session_keys_family()
        } else {
            self.session_keys_personal()
        };
        let date = crypto::http_date();
        let mut headers = HeaderMap::new();
        if let Ok(v) = HeaderValue::from_str(&date) {
            headers.insert("Date", v);
        }
        if let Ok(v) = HeaderValue::from_str(&session_key) {
            headers.insert("SessionKey", v);
        }
        let xid = uuid::Uuid::new_v4().to_string();
        if let Ok(v) = HeaderValue::from_str(&xid) {
            headers.insert("X-Request-ID", v);
        }
        let sig = crypto::signature(
            &session_secret,
            &session_key,
            method,
            url,
            &date,
            params_enc,
        );
        if let Ok(v) = HeaderValue::from_str(&sig) {
            headers.insert("Signature", v);
        }
        headers
    }

    fn session_keys_personal(&self) -> (String, String) {
        let tok = self.session_token();
        (tok.session_key.clone(), tok.session_secret.clone())
    }

    fn session_keys_family(&self) -> (String, String) {
        let tok = self.session_token();
        (
            tok.family_session_key.clone(),
            tok.family_session_secret.clone(),
        )
    }

    /// 会话刷新
    pub async fn refresh_session(&self) -> Result<()> {
        let access_token = self.session_token().access_token;
        let mut query: Vec<(String, String)> = crypto::client_suffix();
        query.push(("appId".to_string(), consts::APP_ID.to_string()));
        query.push(("accessToken".to_string(), access_token));

        let resp = self
            .http
            .get(format!("{}/getSessionForPC.action", consts::API_URL))
            .query(&query)
            .header(reqwest::header::ACCEPT, "application/json;charset=UTF-8")
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        let text = String::from_utf8_lossy(&body);

        if !status.is_success() {
            return Err(Error::Api(format!("refresh session http {status}")));
        }

        // 检查错误
        if let Ok(er) = serde_json::from_str::<RespErr>(&text) {
            if er.has_error() {
                if er.error_code == consts::USER_INVALID_OPEN_TOKEN
                    || er.code == consts::USER_INVALID_OPEN_TOKEN
                {
                    return self.refresh_token().await;
                }
                return Err(Error::from_resp(&er));
            }
        }

        let us: UserSessionResp =
            serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse session: {e}")))?;
        log::info!(
            "refresh_session ok: session_key_len={} session_secret_len={} family_key_len={} family_secret_len={} login_name={}",
            us.session_key.len(), us.session_secret.len(),
            us.family_session_key.len(), us.family_session_secret.len(),
            us.login_name
        );
        let mut session = lock_or_recover(&self.session);
        session.token.session_key = us.session_key;
        session.token.session_secret = us.session_secret;
        session.token.family_session_key = us.family_session_key;
        session.token.family_session_secret = us.family_session_secret;
        session.token.login_name = us.login_name;
        Ok(())
    }

    /// token 刷新
    pub async fn refresh_token(&self) -> Result<()> {
        let refresh_token = self.session_token().refresh_token;
        let form = [
            ("clientId", consts::APP_ID),
            ("refreshToken", &refresh_token),
            ("grantType", "refresh_token"),
            ("format", "json"),
        ];

        let resp = self
            .http
            .post(format!("{}/api/oauth2/refreshToken.do", consts::AUTH_URL))
            .header(reqwest::header::ACCEPT, "application/json;charset=UTF-8")
            .form(&form)
            .send()
            .await?;
        let body = resp.bytes().await?;
        let text = String::from_utf8_lossy(&body);

        if let Ok(er) = serde_json::from_str::<RespErr>(&text) {
            if er.has_error() {
                // 保留结构化 errorCode：refreshToken 失效时上层据此判定需要重新登录
                log::warn!("token refresh failed: {}", er.message());
                return Err(Error::from_resp(&er));
            }
        }

        let tr: AppSessionResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(format!("parse token resp: {e}")))?;
        let mut session = lock_or_recover(&self.session);
        session.token.access_token = tr.access_token;
        session.token.refresh_token = tr.refresh_token;
        Ok(())
    }

    /// keepalive（每 5 分钟调用）
    pub async fn keep_alive(&self) -> Result<()> {
        self.get_raw(
            &format!("{}/keepUserSession.action", consts::API_URL),
            HashMap::new(),
        )
        .await
        .map(|_| ())
    }

    /// 发起带签名的请求，返回 JSON 文本（自动处理会话失效）
    ///
    /// 这是幂等 GET，失败时按 [`retry::RetryPolicy`] 做指数退避重试
    /// （最多 3 次，退避 200/600/1800 ms ±20% 抖动）；每次重试都会重新生成
    /// `Date` 与 `Signature`，避免签名时间戳过期。
    async fn signed_get_json(
        &self,
        url: &str,
        params: HashMap<String, String>,
        is_family: bool,
    ) -> Result<String> {
        retry::with_retry(&retry::RetryPolicy::default(), || {
            self.signed_get_json_once(url, params.clone(), is_family)
        })
        .await
    }

    /// 单次带签名 GET（无重试，供 [`TianyiClient::signed_get_json`] 调用）
    ///
    /// 参数以明文 query 形式发送，签名不含 params（与 OpenList 的文件操作一致）
    async fn signed_get_json_once(
        &self,
        url: &str,
        params: HashMap<String, String>,
        is_family: bool,
    ) -> Result<String> {
        let mut query: Vec<(String, String)> = crypto::client_suffix();
        query.extend(params.iter().map(|(k, v)| (k.clone(), v.clone())));
        let headers = self.signature_header(url, "GET", "", is_family);
        log::debug!(
            "signed GET {} is_family={} key={} secret_len={}",
            url,
            is_family,
            headers
                .get("SessionKey")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            headers
                .get("Signature")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.len())
                .unwrap_or(0),
        );

        let resp = self
            .http
            .get(url)
            .query(&query)
            .headers(headers)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        let text = String::from_utf8_lossy(&body).to_string();

        if text.contains("userSessionBO is null") || text.contains("InvalidSessionKey") {
            return Err(Error::Session("session invalid".into()));
        }

        if !status.is_success() {
            return Err(Error::HttpStatus {
                status: status.as_u16(),
                body: text.chars().take(500).collect::<String>(),
            });
        }

        // 业务错误
        if let Ok(er) = serde_json::from_str::<RespErr>(&text) {
            if er.has_error() {
                return Err(Error::from_resp(&er));
            }
        }
        Ok(text)
    }

    /// 发起带签名的 POST 表单请求（明文表单，签名不含 params）
    async fn signed_post_form(
        &self,
        url: &str,
        form: &[(&str, String)],
        is_family: bool,
    ) -> Result<String> {
        let headers = self.signature_header(url, "POST", "", is_family);
        let query: Vec<(String, String)> = crypto::client_suffix();

        let resp = self
            .http
            .post(url)
            .query(&query)
            .headers(headers)
            .form(&form)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        let text = String::from_utf8_lossy(&body).to_string();

        if text.contains("userSessionBO is null") || text.contains("InvalidSessionKey") {
            return Err(Error::Session("session invalid".into()));
        }

        if !status.is_success() {
            return Err(Error::HttpStatus {
                status: status.as_u16(),
                body: text.chars().take(500).collect::<String>(),
            });
        }

        if let Ok(er) = serde_json::from_str::<RespErr>(&text) {
            if er.has_error() {
                return Err(Error::from_resp(&er));
            }
        }
        Ok(text)
    }

    /// 发起带签名的 GET，params 加密进 `params` 查询参数（供上传接口使用）
    async fn signed_get_json_encrypted(
        &self,
        url: &str,
        params: HashMap<String, String>,
        is_family: bool,
    ) -> Result<String> {
        let enc_params = self.encrypt_params(&params, is_family)?;
        let mut query: Vec<(String, String)> = crypto::client_suffix();
        if !enc_params.is_empty() {
            query.push(("params".to_string(), enc_params.clone()));
        }
        let headers = self.signature_header(url, "GET", &enc_params, is_family);

        let resp = self
            .http
            .get(url)
            .query(&query)
            .headers(headers)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        let text = String::from_utf8_lossy(&body).to_string();

        if text.contains("userSessionBO is null") || text.contains("InvalidSessionKey") {
            return Err(Error::Session("session invalid".into()));
        }

        if !status.is_success() {
            return Err(Error::HttpStatus {
                status: status.as_u16(),
                body: text.chars().take(500).collect::<String>(),
            });
        }

        if let Ok(er) = serde_json::from_str::<RespErr>(&text) {
            if er.has_error() {
                return Err(Error::from_resp(&er));
            }
        }
        Ok(text)
    }

    /// 带签名的 GET（返回原始 JSON 文本）
    pub async fn get_json(
        &self,
        url: &str,
        params: HashMap<String, String>,
        is_family: bool,
    ) -> Result<String> {
        self.signed_get_json(url, params, is_family).await
    }

    /// 带签名的 POST 表单（返回原始 JSON 文本）
    pub async fn post_form(
        &self,
        url: &str,
        form: &[(&str, String)],
        is_family: bool,
    ) -> Result<String> {
        self.signed_post_form(url, form, is_family).await
    }

    /// 带签名的 GET（params 加密进 `params` 查询参数，供上传等接口使用）
    pub async fn get_json_encrypted(
        &self,
        url: &str,
        params: HashMap<String, String>,
        is_family: bool,
    ) -> Result<String> {
        self.signed_get_json_encrypted(url, params, is_family).await
    }

    /// 无签名 GET（返回原始响应 body，用于验证码图片等）
    ///
    /// 幂等 GET：失败时按 [`retry::RetryPolicy`] 做指数退避重试（最多 3 次）。
    pub async fn get_raw(&self, url: &str, query: HashMap<String, String>) -> Result<bytes::Bytes> {
        retry::with_retry(&retry::RetryPolicy::default(), || {
            self.get_raw_once(url, query.clone())
        })
        .await
    }

    /// 单次无签名 GET（无重试）
    async fn get_raw_once(
        &self,
        url: &str,
        query: HashMap<String, String>,
    ) -> Result<bytes::Bytes> {
        let mut req = self.http.get(url);
        if !query.is_empty() {
            req = req.query(&query);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(Error::HttpStatus {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body)
                    .chars()
                    .take(500)
                    .collect::<String>(),
            });
        }
        Ok(body)
    }

    /// 无签名 POST 表单
    pub async fn post_raw(&self, url: &str, form: &[(&str, String)]) -> Result<bytes::Bytes> {
        let resp = self.http.post(url).form(form).send().await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(Error::HttpStatus {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body)
                    .chars()
                    .take(500)
                    .collect::<String>(),
            });
        }
        Ok(body)
    }

    /// 获取文件列表
    pub async fn list_files(&self, folder_id: &str) -> Result<Vec<FileObject>> {
        let mut all = Vec::new();
        let is_family = self.is_family();
        let page_size = 1000i64;
        let mut page_num = 1i64;

        loop {
            let mut params = HashMap::new();
            params.insert("folderId".to_string(), folder_id.to_string());
            params.insert("fileType".to_string(), "0".to_string());
            params.insert("mediaAttr".to_string(), "0".to_string());
            params.insert("iconOption".to_string(), "5".to_string());
            params.insert("pageNum".to_string(), page_num.to_string());
            params.insert("pageSize".to_string(), page_size.to_string());
            params.insert("orderBy".to_string(), self.account().order_by.clone());
            params.insert(
                "descending".to_string(),
                if self.account().order_direction == "desc" {
                    "true".to_string()
                } else {
                    "false".to_string()
                },
            );
            if is_family {
                params.insert("familyId".to_string(), self.account().family_id.clone());
                params.insert("recursive".to_string(), "0".to_string());
            } else {
                params.insert("recursive".to_string(), "0".to_string());
            }

            let url = if is_family {
                format!("{}/family/file/listFiles.action", consts::API_URL)
            } else {
                format!("{}/listFiles.action", consts::API_URL)
            };

            let text = match self.signed_get_json(&url, params, is_family).await {
                Ok(t) => {
                    log::info!(
                        "listFiles resp: {}",
                        t.chars().take(400).collect::<String>()
                    );
                    t
                }
                Err(Error::Session(_)) => {
                    // 标记会话失效，由上层统一刷新；这里直接返回错误，
                    // 调用方（ApiClient）会处理刷新重试
                    return Err(Error::Session("session invalid".into()));
                }
                Err(e) => return Err(e),
            };

            let resp: Cloud189FilesResp =
                serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse list: {e}")))?;

            let count = resp.file_list_ao.count;
            for f in &resp.file_list_ao.file_list {
                all.push(FileObject {
                    id: f.id.as_string(),
                    name: f.name.clone(),
                    size: f.size,
                    md5: f.md5.clone(),
                    parent_id: folder_id.to_string(),
                    is_dir: false,
                    last_op_time: f.last_op_time.clone(),
                    create_date: f.create_date.clone(),
                    thumb: f.icon.small_url.clone(),
                });
            }
            for d in &resp.file_list_ao.folder_list {
                all.push(FileObject {
                    id: d.id.as_string(),
                    name: d.name.clone(),
                    size: 0,
                    md5: String::new(),
                    parent_id: folder_id.to_string(),
                    is_dir: true,
                    last_op_time: d.last_op_time.clone(),
                    create_date: d.create_date.clone(),
                    thumb: String::new(),
                });
            }

            let page_count =
                resp.file_list_ao.folder_list.len() + resp.file_list_ao.file_list.len();
            if count == 0 || page_count < page_size as usize {
                break;
            }
            page_num += 1;
        }
        Ok(all)
    }

    /// 获取下载直链
    pub async fn get_download_url(&self, file_id: &str) -> Result<String> {
        let is_family = self.is_family();
        let mut params = HashMap::new();
        params.insert("fileId".to_string(), file_id.to_string());
        if is_family {
            params.insert("familyId".to_string(), self.account().family_id.clone());
        } else {
            params.insert("dt".to_string(), "3".to_string());
            params.insert("flag".to_string(), "1".to_string());
        }

        let url = if is_family {
            format!("{}/family/file/getFileDownloadUrl.action", consts::API_URL)
        } else {
            format!("{}/getFileDownloadUrl.action", consts::API_URL)
        };

        let text = self.signed_get_json(&url, params, is_family).await?;
        let resp: DownloadUrlResp =
            serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse dl url: {e}")))?;
        let mut dl = resp.file_download_url;
        dl = dl.replace("&amp;", "&");
        if dl.starts_with("http://") {
            dl = format!("https://{}", &dl[7..]);
        }
        Ok(dl)
    }

    /// 创建文件夹
    pub async fn create_folder(&self, parent_id: &str, name: &str) -> Result<FolderObject> {
        let is_family = self.is_family();
        let mut params = HashMap::new();
        params.insert("folderName".to_string(), name.to_string());
        params.insert("relativePath".to_string(), String::new());
        if is_family {
            params.insert("familyId".to_string(), self.account().family_id.clone());
            params.insert("parentId".to_string(), parent_id.to_string());
        } else {
            params.insert("parentFolderId".to_string(), parent_id.to_string());
        }
        #[cfg(test)]
        let base = &self.api_base;
        #[cfg(not(test))]
        let base = consts::API_URL;
        let url = if is_family {
            format!("{base}/family/file/createFolder.action")
        } else {
            format!("{base}/createFolder.action")
        };
        let text = self.signed_get_json(&url, params, is_family).await?;
        let resp: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse folder: {e}")))?;
        // 与目录列表共用 ID 解析规则，避免数字 ID 被当成空的下级 parentFolderId。
        let id: Cloud189Id = serde_json::from_value(resp["id"].clone())
            .map_err(|e| Error::Api(format!("创建文件夹「{name}」返回的 ID 无效: {e}")))?;
        let id = id.as_string();
        if id.trim().is_empty() {
            return Err(Error::Api(format!("创建文件夹「{name}」返回了空 ID")));
        }
        Ok(FolderObject {
            id,
            name: name.to_string(),
            parent_id: resp["parentId"].as_i64().unwrap_or(0),
            is_dir: true,
            last_op_time: resp["lastOpTime"].as_str().unwrap_or("").to_string(),
            create_date: resp["createDate"].as_str().unwrap_or("").to_string(),
        })
    }

    /// 批量任务（MOVE/COPY/DELETE）
    async fn create_batch_task(
        &self,
        task_type: &str,
        target_folder_id: &str,
        tasks: &[BatchTaskInfo],
    ) -> Result<String> {
        let is_family = self.is_family();
        let task_infos = serde_json::to_string(tasks)?;
        let mut form: Vec<(&str, String)> =
            vec![("type", task_type.to_string()), ("taskInfos", task_infos)];
        if !target_folder_id.is_empty() {
            form.push(("targetFolderId", target_folder_id.to_string()));
        }
        if is_family {
            form.push(("familyId", self.account().family_id.clone()));
        }

        let url = format!("{}/batch/createBatchTask.action", consts::API_URL);
        let text = self.signed_post_form(&url, &form, is_family).await?;
        let resp: CreateBatchTaskResp =
            serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse task: {e}")))?;
        Ok(resp.task_id)
    }

    /// 检查批量任务状态
    async fn check_batch_task(&self, task_type: &str, task_id: &str) -> Result<BatchTaskStateResp> {
        let is_family = self.is_family();
        let form: Vec<(&str, String)> = vec![
            ("type", task_type.to_string()),
            ("taskId", task_id.to_string()),
        ];
        let url = format!("{}/batch/checkBatchTask.action", consts::API_URL);
        let text = self.signed_post_form(&url, &form, is_family).await?;
        let resp: BatchTaskStateResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(format!("parse task state: {e}")))?;
        Ok(resp)
    }

    /// 等待批量任务完成
    pub async fn wait_batch_task(
        &self,
        task_type: &str,
        task_id: &str,
        interval: Duration,
    ) -> Result<()> {
        loop {
            let state = self.check_batch_task(task_type, task_id).await?;
            match state.task_status {
                2 => return Err(Error::Api("conflict with target object".into())),
                4 => return Ok(()),
                _ => {}
            }
            tokio::time::sleep(interval).await;
        }
    }

    /// 删除文件（到回收站）
    pub async fn delete(&self, obj: &FileObject) -> Result<()> {
        let tasks = vec![BatchTaskInfo::new(&obj.id, &obj.name, obj.is_dir)];
        let task_id = self.create_batch_task("DELETE", "", &tasks).await?;
        self.wait_batch_task("DELETE", &task_id, Duration::from_millis(200))
            .await
    }

    /// 永久删除（清空回收站中指定文件）
    pub async fn delete_permanent(&self, obj: &FileObject) -> Result<()> {
        let tasks = vec![BatchTaskInfo::new(&obj.id, &obj.name, obj.is_dir)];
        let task_id = self.create_batch_task("CLEAR_RECYCLE", "", &tasks).await?;
        self.wait_batch_task("CLEAR_RECYCLE", &task_id, Duration::from_millis(200))
            .await
    }

    /// 重命名
    pub async fn rename(&self, obj: &FileObject, new_name: &str) -> Result<()> {
        let is_family = self.is_family();
        let mut params = HashMap::new();
        if is_family {
            params.insert("familyId".to_string(), self.account().family_id.clone());
        }
        let (endpoint, id_key, name_key) = if obj.is_dir {
            ("renameFolder.action", "folderId", "destFolderName")
        } else {
            ("renameFile.action", "fileId", "destFileName")
        };
        params.insert(id_key.to_string(), obj.id.clone());
        params.insert(name_key.to_string(), new_name.to_string());

        let url = if is_family {
            format!("{}/family/file/{}", consts::API_URL, endpoint)
        } else {
            format!("{}/{}", consts::API_URL, endpoint)
        };
        self.signed_get_json(&url, params, is_family).await?;
        Ok(())
    }

    /// 移动
    pub async fn move_to(&self, src: &FileObject, dst_folder_id: &str) -> Result<()> {
        let tasks = vec![BatchTaskInfo::new(&src.id, &src.name, src.is_dir)];
        let task_id = self
            .create_batch_task("MOVE", dst_folder_id, &tasks)
            .await?;
        self.wait_batch_task("MOVE", &task_id, Duration::from_millis(400))
            .await
    }

    /// 复制
    pub async fn copy_to(&self, src: &FileObject, dst_folder_id: &str) -> Result<()> {
        let tasks = vec![BatchTaskInfo::new(&src.id, &src.name, src.is_dir)];
        let task_id = self
            .create_batch_task("COPY", dst_folder_id, &tasks)
            .await?;
        self.wait_batch_task("COPY", &task_id, Duration::from_secs(1))
            .await
    }

    /// 获取容量信息
    pub async fn get_capacity(&self) -> Result<CapacityResp> {
        let url = format!("{}/portal/getUserSizeInfo.action", consts::API_URL);
        let text = self.signed_get_json(&url, HashMap::new(), false).await?;
        let resp: CapacityResp =
            serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse capacity: {e}")))?;
        Ok(resp)
    }

    /// 获取家庭云列表
    pub async fn get_family_list(&self) -> Result<Vec<FamilyInfo>> {
        let url = format!("{}/family/manage/getFamilyList.action", consts::API_URL);
        let text = self.signed_get_json(&url, HashMap::new(), true).await?;
        let resp: FamilyListResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(format!("parse family list: {e}")))?;
        Ok(resp.family_info_resp)
    }

    /// 自动获取家庭云 ID（优先匹配登录名，否则取第一个）
    pub async fn ensure_family_id(&self) -> Result<String> {
        let existing = self.family_id();
        if !existing.is_empty() {
            return Ok(existing);
        }
        let infos = self.get_family_list().await?;
        if infos.is_empty() {
            return Err(Error::Api("无法获取家庭云，请手动配置 family_id".into()));
        }
        let login_name = self.token().login_name;
        // 优先匹配 remarkName 包含 loginName 前缀（如手机号）
        let mut chosen = None;
        for info in &infos {
            if !login_name.is_empty() && info.remark_name.contains(login_name.trim()) {
                chosen = Some(info.family_id);
                break;
            }
        }
        let id = chosen.unwrap_or(infos[0].family_id).to_string();
        self.set_account(|acc| acc.family_id = id.clone());
        Ok(id)
    }

    /// 搜索文件
    pub async fn search_files(&self, keyword: &str) -> Result<Vec<FileObject>> {
        let is_family = self.is_family();
        let mut all = Vec::new();
        let page_size = 60i64;
        let mut page_num = 1i64;
        loop {
            let mut params = HashMap::new();
            params.insert("pageSize".to_string(), page_size.to_string());
            params.insert("pageNum".to_string(), page_num.to_string());
            params.insert("iconOption".to_string(), "5".to_string());
            params.insert("fileType".to_string(), "0".to_string());
            params.insert("recursive".to_string(), "0".to_string());
            params.insert("orderBy".to_string(), "lastOpTime".to_string());
            params.insert("descending".to_string(), "true".to_string());
            params.insert("searchValue".to_string(), keyword.to_string());
            if is_family {
                params.insert("familyId".to_string(), self.account().family_id.clone());
            }
            let url = if is_family {
                format!("{}/family/file/searchFiles.action", consts::API_URL)
            } else {
                format!("{}/searchFiles.action", consts::API_URL)
            };
            let text = self.signed_get_json(&url, params, is_family).await?;
            let resp: SearchResp = serde_json::from_str(&text)
                .map_err(|e| Error::Api(format!("parse search: {e}")))?;
            let count = resp.file_list_ao.count;
            for f in &resp.file_list_ao.file_list {
                all.push(FileObject {
                    id: f.id.as_string(),
                    name: f.name.clone(),
                    size: f.size,
                    md5: f.md5.clone(),
                    parent_id: f.id.as_string(),
                    is_dir: false,
                    last_op_time: f.last_op_time.clone(),
                    create_date: f.create_date.clone(),
                    thumb: f.icon.small_url.clone(),
                });
            }
            for d in &resp.file_list_ao.folder_list {
                all.push(FileObject {
                    id: d.id.as_string(),
                    name: d.name.clone(),
                    size: 0,
                    md5: String::new(),
                    parent_id: d.id.as_string(),
                    is_dir: true,
                    last_op_time: d.last_op_time.clone(),
                    create_date: d.create_date.clone(),
                    thumb: String::new(),
                });
            }
            let page_count =
                resp.file_list_ao.folder_list.len() + resp.file_list_ao.file_list.len();
            if count == 0 || page_count < page_size as usize {
                break;
            }
            page_num += 1;
        }
        Ok(all)
    }

    /// 获取当前用户信息（用于登录态检查）
    pub async fn get_user_info(&self) -> Result<String> {
        let url = format!("{}/getUserInfo.action", consts::API_URL);
        let text = self.signed_get_json(&url, HashMap::new(), false).await?;
        Ok(text)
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

    /// 克隆一个独立客户端实例（供并发任务使用，共享 cookie store）
    pub fn clone_for_transfer(&self) -> Self {
        TianyiClient {
            http: self.http.clone(),
            config: self.config.clone(),
            account: std::sync::Mutex::new(self.account().clone()),
            session: std::sync::Mutex::new(SessionCache {
                token: self.session_token(),
            }),
            upload_base: std::sync::Mutex::new(lock_or_recover(&self.upload_base).clone()),
            #[cfg(test)]
            api_base: self.api_base.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn test_client() -> TianyiClient {
        TianyiClient::new(AppConfig::default(), AccountConfig::default())
    }

    #[tokio::test]
    async fn create_folder_rejects_invalid_ids() {
        let mut client = test_client();
        for body in [r#"{}"#, r#"{"id":null}"#, r#"{"id":" "}"#, r#"{"id":1.5}"#] {
            let (base, _) = spawn_mock_server(500, 0, body).await;
            client.api_base = base;
            assert!(matches!(
                client.create_folder("1", "test").await,
                Err(Error::Api(_))
            ));
        }
    }

    /// 极简进程内 HTTP mock：前 `fail_count` 个请求返回 `fail_status`，
    /// 之后返回 200 + `ok_body`。返回 (base_url, 已收到的请求计数)。
    async fn spawn_mock_server(
        fail_status: u16,
        fail_count: usize,
        ok_body: &'static str,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let n = hits_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    // GET 无 body，读到头部结束即可
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    for _ in 0..65536 {
                        match sock.read(&mut byte).await {
                            Ok(0) => break,
                            Ok(_) => {
                                head.push(byte[0]);
                                if head.ends_with(b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let (status, reason, body) = if n < fail_count {
                        (fail_status, "Error", "boom".to_string())
                    } else {
                        (200u16, "OK", ok_body.to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    /// 两次 500 后成功：返回 Ok，且总尝试次数正好 3 次
    #[tokio::test]
    async fn test_signed_get_json_retries_5xx_then_succeeds() {
        let (base, hits) = spawn_mock_server(500, 2, "{}").await;
        let client = test_client();
        let text = client
            .signed_get_json(&format!("{base}/listFiles.action"), HashMap::new(), false)
            .await
            .expect("两次 500 后应成功");
        assert_eq!(text, "{}");
        assert_eq!(hits.load(Ordering::SeqCst), 3, "总尝试次数必须是 3");
    }

    /// 400 业务错误：只尝试 1 次，错误保留结构化状态码
    #[tokio::test]
    async fn test_signed_get_json_does_not_retry_4xx() {
        let (base, hits) = spawn_mock_server(400, usize::MAX, "{}").await;
        let client = test_client();
        let err = client
            .signed_get_json(&format!("{base}/listFiles.action"), HashMap::new(), false)
            .await
            .expect_err("400 应失败");
        assert!(
            matches!(err, Error::HttpStatus { status: 400, .. }),
            "实际错误: {err:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "4xx 只应尝试一次");
    }

    /// 会话失效走既有刷新链路，不重试
    #[tokio::test]
    async fn test_signed_get_json_does_not_retry_session_invalid() {
        let (base, hits) =
            spawn_mock_server(200, 0, "{\"errorMsg\":\"userSessionBO is null\"}").await;
        let client = test_client();
        let err = client
            .signed_get_json(&format!("{base}/listFiles.action"), HashMap::new(), false)
            .await
            .expect_err("会话失效应报错");
        assert!(err.is_session_invalid(), "实际错误: {err:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "会话失效不应重试");
    }

    /// get_raw 同样具备重试能力（429 两次后成功）
    #[tokio::test]
    async fn test_get_raw_retries_429_then_succeeds() {
        let (base, hits) = spawn_mock_server(429, 2, "hello").await;
        let client = test_client();
        let body = client
            .get_raw(&format!("{base}/picCaptcha.do"), HashMap::new())
            .await
            .expect("两次 429 后应成功");
        assert_eq!(body.to_vec(), b"hello".to_vec());
        assert_eq!(hits.load(Ordering::SeqCst), 3, "总尝试次数必须是 3");
    }

    /// 会话锁被毒化后 `token()` 仍然可用：一次持锁 panic 不该放大成整个客户端不可用
    #[test]
    fn token_survives_poisoned_session_lock() {
        let mut account = AccountConfig::default();
        account.token.session_key = "keep-me".to_string();
        let client = TianyiClient::new(AppConfig::default(), account);

        // 刻意在持锁期间 panic（stderr 里会出现一行 panic 信息），把会话锁真的毒化掉
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = client.session.lock().expect("首次取锁");
            panic!("刻意毒化会话锁");
        }));
        assert!(poisoned.is_err(), "panic 应被 catch_unwind 捕获");
        assert!(client.session.is_poisoned(), "持锁 panic 后锁必须中毒");

        assert_eq!(
            client.token().session_key,
            "keep-me",
            "中毒后仍应读到既定内容"
        );
        // 再读一次也不 panic：证明不是「这一次恰好没中毒」
        assert_eq!(client.token().session_key, "keep-me");
    }

    #[tokio::test]
    async fn form_writes_preserve_status_and_are_never_replayed() {
        let (base, hits) = spawn_mock_server(503, 1, "{}").await;
        let error = test_client()
            .post_form(
                &format!("{base}/batch/createBatchTask.action"),
                &[("type", "MOVE".into())],
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(error.http_status(), Some(503));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn folder_creation_handles_numeric_ids_in_each_space() {
        let (base, hits) = spawn_mock_server(200, 0, r#"{"id":123,"parentId":9}"#).await;
        let mut client = test_client();
        client.api_base = base;
        for space in ["personal", "family"] {
            client.set_account(|a| {
                a.space_type = space.into();
                a.family_id = "42".into();
            });
            let folder = client.create_folder("9", "目录 A").await.unwrap();
            assert_eq!(folder.id, "123");
            assert_eq!(folder.name, "目录 A");
            assert_eq!(folder.parent_id, 9);
            assert!(folder.is_dir);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn transfer_clone_keeps_its_original_account_and_space() {
        let client = test_client();
        client.set_account(|a| {
            a.username = "offline-a".into();
            a.space_type = "family".into();
            a.family_id = "42".into();
        });
        let transfer = client.clone_for_transfer();
        client.set_account(|a| a.space_type = "personal".into());
        assert!(transfer.is_family());
        assert_eq!(transfer.family_id(), "42");
        assert_eq!(transfer.account().username, "offline-a");
        assert!(!client.is_family());
    }
}
