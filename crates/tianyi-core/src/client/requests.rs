//! 签名、加密、HTTP 传输和重试。
use super::TianyiClient;
use crate::{crypto, retry, Error, RespErr, Result};
use reqwest::header::{HeaderMap, HeaderValue};
use std::collections::HashMap;

// 一次请求只读取一次凭据，防止并发刷新使参数加密和签名使用不同的会话。
struct SigningKeys {
    key: String,
    secret: String,
}

impl SigningKeys {
    fn encrypt(&self, params: &HashMap<String, String>) -> Result<String> {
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
        let secret = self
            .secret
            .get(..16)
            .ok_or_else(|| Error::Crypto("会话密钥长度或编码无效".into()))?;
        crypto::aes_ecb_encrypt(&buf, secret)
    }

    fn headers(&self, url: &str, method: &str, params_enc: &str) -> Result<HeaderMap> {
        let date = crypto::http_date();
        let mut headers = HeaderMap::new();
        let mut insert = |name: &'static str, text: &str, sensitive| -> Result<()> {
            let mut value = HeaderValue::from_str(text)
                .map_err(|_| Error::Api(format!("请求头 {name} 格式无效")))?;
            value.set_sensitive(sensitive);
            headers.insert(name, value);
            Ok(())
        };
        insert("Date", &date, false)?;
        insert("SessionKey", &self.key, true)?;
        insert("X-Request-ID", &uuid::Uuid::new_v4().to_string(), false)?;
        let sig = crypto::signature(&self.secret, &self.key, method, url, &date, params_enc);
        insert("Signature", &sig, true)?;
        Ok(headers)
    }
}

async fn json_response(request: reqwest::RequestBuilder) -> Result<String> {
    let response = request.send().await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    let text = String::from_utf8_lossy(&bytes);
    // 只匹配错误字段。正常目录、文件名或下载地址包含相同文字时不能误判会话失效。
    let parsed = serde_json::from_str::<RespErr>(&text);
    let invalid = |s: &str| {
        s.contains("userSessionBO is null")
            || s.contains("InvalidSessionKey")
            || s.contains("invalid_session_key")
    };
    if parsed.as_ref().map_or_else(
        |_| invalid(&text),
        |err| {
            [
                &err.msg,
                &err.res_message,
                &err.message,
                &err.error_msg,
                &err.code,
                &err.error_code,
            ]
            .iter()
            .any(|value| invalid(value))
        },
    ) {
        return Err(Error::Session("session invalid".into()));
    }
    if !status.is_success() {
        return Err(Error::status(status));
    }
    if let Ok(error) = parsed {
        if error.has_error() {
            return Err(Error::from_resp(&error));
        }
    }
    Ok(text.into_owned())
}

async fn raw_response(request: reqwest::RequestBuilder) -> Result<bytes::Bytes> {
    let response = request.send().await?;
    if !response.status().is_success() {
        return Err(Error::status(response.status()));
    }
    Ok(response.bytes().await?)
}

impl TianyiClient {
    fn signing_keys(&self, family: bool) -> SigningKeys {
        let token = self.token();
        if family {
            SigningKeys {
                key: token.family_session_key,
                secret: token.family_session_secret,
            }
        } else {
            SigningKeys {
                key: token.session_key,
                secret: token.session_secret,
            }
        }
    }

    /// 发起带签名的请求，返回 JSON 文本（自动处理会话失效）
    ///
    /// 这是幂等 GET，失败时按 [`retry::RetryPolicy`] 做指数退避重试
    /// （最多 3 次，退避 200/600/1800 ms ±20% 抖动）；每次重试都会重新生成
    /// `Date` 与 `Signature`，避免签名时间戳过期。
    pub(super) async fn signed_get_json(
        &self,
        url: &str,
        params: &HashMap<String, String>,
        is_family: bool,
    ) -> Result<String> {
        retry::with_retry(&retry::RetryPolicy::default(), || {
            self.signed_get_json_once(url, params, is_family)
        })
        .await
    }

    /// GET 也可能执行写操作。创建、改名只能使用单次发送入口。
    pub(super) async fn signed_get_json_once(
        &self,
        url: &str,
        params: &HashMap<String, String>,
        is_family: bool,
    ) -> Result<String> {
        let headers = self.signing_keys(is_family).headers(url, "GET", "")?;
        json_response(
            self.http
                .get(url)
                .query(&crypto::client_suffix())
                .query(params)
                .headers(headers),
        )
        .await
    }

    pub(super) async fn signed_post_form(
        &self,
        url: &str,
        form: &[(&str, String)],
        is_family: bool,
    ) -> Result<String> {
        let headers = self.signing_keys(is_family).headers(url, "POST", "")?;
        json_response(
            self.http
                .post(url)
                .query(&crypto::client_suffix())
                .headers(headers)
                .form(form),
        )
        .await
    }

    async fn signed_get_json_encrypted(
        &self,
        url: &str,
        params: HashMap<String, String>,
        is_family: bool,
    ) -> Result<String> {
        let keys = self.signing_keys(is_family);
        let encoded = keys.encrypt(&params)?;
        let headers = keys.headers(url, "GET", &encoded)?;
        let mut request = self
            .http
            .get(url)
            .query(&crypto::client_suffix())
            .headers(headers);
        if !encoded.is_empty() {
            request = request.query(&[("params", encoded)]);
        }
        json_response(request).await
    }

    /// 带签名的 GET（返回原始 JSON 文本）
    pub async fn get_json(
        &self,
        url: &str,
        params: HashMap<String, String>,
        is_family: bool,
    ) -> Result<String> {
        self.signed_get_json(url, &params, is_family).await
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
            raw_response(self.http.get(url).query(&query))
        })
        .await
    }

    /// 无签名 POST 表单
    pub async fn post_raw(&self, url: &str, form: &[(&str, String)]) -> Result<bytes::Bytes> {
        raw_response(self.http.post(url).form(form)).await
    }
}
