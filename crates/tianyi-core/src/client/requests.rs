//! 签名、加密、HTTP 传输和重试。
use super::TianyiClient;
use crate::{crypto, retry, Error, RespErr, Result};
use reqwest::header::{HeaderMap, HeaderValue};
use std::collections::HashMap;

impl TianyiClient {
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
            let mut v = v;
            v.set_sensitive(true);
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
            let mut v = v;
            v.set_sensitive(true);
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

    /// 发起带签名的请求，返回 JSON 文本（自动处理会话失效）
    ///
    /// 这是幂等 GET，失败时按 [`retry::RetryPolicy`] 做指数退避重试
    /// （最多 3 次，退避 200/600/1800 ms ±20% 抖动）；每次重试都会重新生成
    /// `Date` 与 `Signature`，避免签名时间戳过期。
    pub(super) async fn signed_get_json(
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
            return Err(Error::status(status));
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
    pub(super) async fn signed_post_form(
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
            return Err(Error::status(status));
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
            return Err(Error::status(status));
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
            return Err(Error::status(status));
        }
        Ok(body)
    }

    /// 无签名 POST 表单
    pub async fn post_raw(&self, url: &str, form: &[(&str, String)]) -> Result<bytes::Bytes> {
        let resp = self.http.post(url).form(form).send().await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(Error::status(status));
        }
        Ok(body)
    }
}
