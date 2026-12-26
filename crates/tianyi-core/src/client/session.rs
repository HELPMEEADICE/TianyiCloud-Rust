//! 会话与令牌交换。
use super::{consts, TianyiClient};
use crate::{crypto, lock_or_recover, AppSessionResp, Error, RespErr, Result, UserSessionResp};
use std::collections::HashMap;

impl TianyiClient {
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
                log::warn!("刷新令牌失败");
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
}
