//! 每次登录拥有独立凭据与刷新锁。普通请求只短暂读取快照，不等待其他网络操作。
use super::{consts, TianyiClient};
use crate::{
    crypto, lock_or_recover, AccountConfig, ConfigStore, Error, RespErr, Result, TokenInfo,
    UserSessionResp,
};
use serde::Deserialize;
use std::future::Future;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy)]
enum RefreshFailure {
    Expired,
    Transient,
}

#[derive(Default)]
pub(super) struct Cache {
    token: TokenInfo,
    generation: u64,
    // 同一轮的等待者共享失败，之后的新请求可以再试。
    failure: Option<RefreshFailure>,
}

pub(super) struct Session {
    pub(super) cache: Mutex<Cache>,
    refresh: tokio::sync::Mutex<()>,
    owner: Option<CredentialWriter>,
}

/// 仅阻塞池中的任务持有此锁。内存令牌可先于磁盘推进，失败时保留上次确认的比较值。
struct CredentialWriter {
    store: ConfigStore,
    username: String,
    expected: Mutex<Option<TokenInfo>>,
}

impl CredentialWriter {
    fn save_latest(&self, session: &Session) -> Result<()> {
        let mut expected = lock_or_recover(&self.expected);
        let Some(previous) = expected.as_ref() else {
            return Ok(());
        };
        // 取消等待不会取消 spawn_blocking。串行后再取最新值，迟到的线程不能写回旧轮次。
        let next = session.token();
        if previous == &next {
            return Ok(());
        }
        if self
            .store
            .replace_token(&self.username, Some(previous), &next)?
        {
            *expected = Some(next);
        } else {
            // 账号已删除或由另一次登录接管。本实例不能再向该账号回写。
            *expected = None;
            log::debug!("已保存的凭据已经变更，停止旧会话回写");
        }
        Ok(())
    }
}

impl Session {
    pub(super) fn new(account: &AccountConfig, store: Option<ConfigStore>) -> Self {
        Self {
            cache: Mutex::new(Cache {
                token: account.token.clone(),
                ..Cache::default()
            }),
            refresh: tokio::sync::Mutex::new(()),
            owner: store.map(|store| CredentialWriter {
                store,
                username: account.username.clone(),
                expected: Mutex::new(Some(account.token.clone())),
            }),
        }
    }

    pub(super) fn token(&self) -> TokenInfo {
        lock_or_recover(&self.cache).token.clone()
    }

    fn generation(&self) -> u64 {
        lock_or_recover(&self.cache).generation
    }

    async fn publish(self: &Arc<Self>, next: TokenInfo) {
        lock_or_recover(&self.cache).token = next;
        if self.owner.is_none() {
            return;
        }
        let session = Arc::clone(self);
        let write = tokio::task::spawn_blocking(move || match &session.owner {
            Some(owner) => owner.save_latest(&session),
            None => Ok(()),
        });
        if !matches!(write.await, Ok(Ok(()))) {
            log::warn!("会话凭据回写失败，本次登录仍可使用");
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OAuthResponse {
    access_token: String,
    refresh_token: String,
}

impl TianyiClient {
    /// 只对无副作用的操作使用。捕获发起请求时的版本，避免迟到的失效响应触发下一轮刷新。
    pub async fn read_with_refresh<T, F, Fut>(&self, mut read: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let generation = self.session.generation();
        match read().await {
            Err(e) if e.is_session_invalid() => {
                self.refresh_since(generation).await.map_err(|e| {
                    if e.is_session_invalid() {
                        Error::Session("会话已失效，请重新登录".into())
                    } else {
                        e
                    }
                })?;
                read().await
            }
            other => other,
        }
    }

    pub async fn refresh_session(&self) -> Result<()> {
        self.refresh_since(self.session.generation()).await
    }

    async fn refresh_since(&self, generation: u64) -> Result<()> {
        // 唯一跨 await 的锁只串行化同一次登录的令牌交换，普通读不取该锁。
        let _guard = self.session.refresh.lock().await;
        {
            let cache = lock_or_recover(&self.session.cache);
            if cache.generation != generation {
                return match cache.failure {
                    Some(RefreshFailure::Expired) => {
                        Err(Error::Session("已保存的凭据已失效".into()))
                    }
                    Some(RefreshFailure::Transient) => {
                        Err(Error::Api("本轮刷新失败，稍后重试".into()))
                    }
                    None => Ok(()),
                };
            }
        }
        let result = self.renew_session().await;
        let mut cache = lock_or_recover(&self.session.cache);
        cache.generation = cache.generation.wrapping_add(1);
        cache.failure = result.as_ref().err().map(|e| {
            if e.is_session_invalid() {
                RefreshFailure::Expired
            } else {
                RefreshFailure::Transient
            }
        });
        result
    }

    async fn renew_session(&self) -> Result<()> {
        let mut token = self.token();
        let session = match self.exchange_session(&token.access_token).await {
            Err(e)
                if e.code_name().is_some_and(|name| {
                    name.eq_ignore_ascii_case(consts::USER_INVALID_OPEN_TOKEN)
                }) =>
            {
                // OAuth 换到的是 access token，不能拿旧的 sessionKey 重放请求。
                self.renew_oauth(&mut token).await?;
                // 若下一跳网络失败，新的 refresh token 仍需保留。
                self.session.publish(token.clone()).await;
                self.exchange_session(&token.access_token).await?
            }
            other => other?,
        };
        if session.session_key.is_empty() || session.session_secret.is_empty() {
            return Err(Error::Api("刷新响应缺少签名凭据".into()));
        }
        token.session_key = session.session_key;
        token.session_secret = session.session_secret;
        token.family_session_key = session.family_session_key;
        token.family_session_secret = session.family_session_secret;
        token.login_name = session.login_name;
        self.session.publish(token).await;
        Ok(())
    }

    async fn exchange_session(&self, access_token: &str) -> Result<UserSessionResp> {
        let request = self
            .http
            .get(format!("{}/getSessionForPC.action", self.api_url()))
            .query(&crypto::client_suffix())
            .query(&[("appId", consts::APP_ID), ("accessToken", access_token)]);
        exchange(request).await
    }

    /// 兼容只请求 OAuth 令牌的旧入口。与完整会话刷新共用互斥。
    pub async fn refresh_token(&self) -> Result<()> {
        let mut token = self.token();
        let _guard = self.session.refresh.lock().await;
        if self.token().refresh_token != token.refresh_token {
            return Ok(());
        }
        token = self.token();
        self.renew_oauth(&mut token).await?;
        self.session.publish(token).await;
        Ok(())
    }

    async fn renew_oauth(&self, token: &mut TokenInfo) -> Result<()> {
        if token.refresh_token.is_empty() {
            return Err(Error::Session("缺少可刷新的登录凭据".into()));
        }
        #[cfg(test)]
        let base = self.api_url();
        #[cfg(not(test))]
        let base = consts::AUTH_URL;
        let request = self
            .http
            .post(format!("{base}/api/oauth2/refreshToken.do"))
            .form(&[
                ("clientId", consts::APP_ID),
                ("refreshToken", &token.refresh_token),
                ("grantType", "refresh_token"),
                ("format", "json"),
            ]);
        let next: OAuthResponse = exchange(request).await?;
        if next.access_token.is_empty() || next.refresh_token.is_empty() {
            return Err(Error::Api("令牌响应不完整".into()));
        }
        token.access_token = next.access_token;
        token.refresh_token = next.refresh_token;
        Ok(())
    }

    pub async fn keep_alive(&self) -> Result<()> {
        self.get_raw(
            &format!("{}/keepUserSession.action", self.api_url()),
            Default::default(),
        )
        .await
        .map(|_| ())
    }
}

async fn exchange<T: serde::de::DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T> {
    let response = request
        .header(reqwest::header::ACCEPT, "application/json;charset=UTF-8")
        .send()
        .await?;
    let status = response.status();
    let body = response.bytes().await?;
    if let Ok(error) = serde_json::from_slice::<RespErr>(&body) {
        if error.has_error() {
            return Err(Error::from_resp(&error));
        }
    }
    if !status.is_success() {
        return Err(Error::status(status));
    }
    serde_json::from_slice(&body).map_err(|_| Error::Api("无法解析会话响应".into()))
}
