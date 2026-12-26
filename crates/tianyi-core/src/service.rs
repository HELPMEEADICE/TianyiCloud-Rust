//! 应用会话和云端路径操作。每个服务拥有独立的当前账号与空间。
//! 刷新和条件回写由登录实例负责。切换空间时替换客户端视图，旧任务继续使用原视图。

use crate::api::{self, LoginNotifier};
use crate::client::TianyiClient;
use crate::cloudpath::CloudPath;
use crate::config::AppConfig;
use crate::error::{Error, Result};
use crate::lock_or_recover;
use crate::models::{AccountConfig, FileObject, TokenInfo};
use crate::store::ConfigStore;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use crate::models::Space;

/// 当前会话快照（CLI status / GUI 登录页都可以直接用）
#[derive(Debug, Clone, Default)]
pub struct SessionInfo {
    /// 是否已建立可用会话
    pub authenticated: bool,
    /// 是否明确被服务端判为失效（需要重新登录）
    pub expired: bool,
    /// 账号名（手机号 / 邮箱 / 登录名）
    pub username: String,
    /// 当前云空间
    pub space: Space,
    /// 家庭云 id（切到家庭云后才有）
    pub family_id: String,
}

/// 一次目录列表的结果
#[derive(Debug, Clone)]
pub struct ListResult {
    /// 被列出的目录（规范化后的绝对路径）
    pub path: CloudPath,
    /// 目录 id
    pub folder_id: String,
    /// 子项（目录在前，随后按名称升序）
    pub items: Vec<FileObject>,
}

/// 容量视图（已按当前空间取值）
#[derive(Debug, Clone, Copy, Default)]
pub struct CapacityView {
    pub total: i64,
    pub used: i64,
    pub free: i64,
    pub space: Space,
}

/// 服务内部可变状态
#[derive(Default)]
struct State {
    client: Option<Arc<TianyiClient>>,
    username: String,
    space: Space,
    family_id: String,
    expired: bool,
}

/// 共享云盘服务
pub struct CloudService {
    store: ConfigStore,
    state: Mutex<State>,
}

impl CloudService {
    /// 用配置存储构造服务（此时还没有会话）
    pub fn new(store: ConfigStore) -> Self {
        Self {
            store,
            state: Mutex::new(State::default()),
        }
    }

    /// 挂载等独立使用方的入口。只读所选账号，不改变 last_account 或磁盘上的空间偏好。
    /// 仅在没有明确选择、也没有上次账号时允许回落到唯一账号。
    pub fn open_scoped(store: ConfigStore, account: Option<&str>, space: Space) -> Result<Self> {
        let svc = Self::new(store);
        let cfg = svc.store.load_config()?;
        let mut acc = svc.saved_account(&cfg, account, true)?;
        acc.space_type = space.as_str().to_owned();
        svc.activate(cfg, acc);
        Ok(svc)
    }

    fn saved_account(
        &self,
        cfg: &AppConfig,
        preferred: Option<&str>,
        allow_single: bool,
    ) -> Result<AccountConfig> {
        let accounts = self.store.load_accounts()?;
        let name = preferred
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| Some(cfg.last_account.trim()).filter(|s| !s.is_empty()))
            .or_else(|| match accounts.accounts.as_slice() {
                [only] if allow_single => Some(&only.username),
                _ => None,
            })
            .ok_or_else(|| {
                Error::NotAuthenticated(
                    "还没有登录过任何账号，请先在图形界面或 CLI 登录（多账号时用 --account 指定）"
                        .into(),
                )
            })?;
        let acc = accounts
            .find(name)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("账号不存在：{name}")))?;
        if acc.token.access_token.is_empty() && acc.token.session_key.is_empty() {
            return Err(Error::NotAuthenticated(format!(
                "账号 {name} 没有可用的登录态，请重新登录"
            )));
        }
        Ok(acc)
    }

    fn activate(&self, cfg: AppConfig, acc: AccountConfig) -> Arc<TianyiClient> {
        let space = if acc.is_family() {
            Space::Family
        } else {
            Space::Personal
        };
        let username = acc.username.clone();
        let family_id = acc.family_id.clone();
        let client = Arc::new(TianyiClient::with_store(cfg, acc, self.store.clone()));
        *lock_or_recover(&self.state) = State {
            client: Some(client.clone()),
            username,
            space,
            family_id,
            expired: false,
        };
        client
    }

    fn is_current(state: &State, client: &Arc<TianyiClient>) -> bool {
        state
            .client
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, client))
    }

    fn set_expired(&self, client: &Arc<TianyiClient>, expired: bool) {
        let mut state = lock_or_recover(&self.state);
        if Self::is_current(&state, client) {
            state.expired = expired;
        }
    }

    /// 配置存储引用
    pub fn store(&self) -> &ConfigStore {
        &self.store
    }

    /// 当前客户端（未登录时 None）
    pub fn client(&self) -> Option<Arc<TianyiClient>> {
        lock_or_recover(&self.state).client.clone()
    }

    /// 取客户端，未登录时给出可直接展示的错误
    pub fn require_client(&self) -> Result<Arc<TianyiClient>> {
        self.client()
            .ok_or_else(|| Error::NotAuthenticated("尚未登录，请先执行 login".to_string()))
    }

    /// 当前会话快照
    pub fn session(&self) -> SessionInfo {
        Self::snapshot(&lock_or_recover(&self.state))
    }

    fn snapshot_for(&self, client: &Arc<TianyiClient>) -> Result<SessionInfo> {
        let state = lock_or_recover(&self.state);
        if !Self::is_current(&state, client) {
            return Err(Error::Session("当前账号或空间已经切换".into()));
        }
        Ok(Self::snapshot(&state))
    }

    fn snapshot(st: &State) -> SessionInfo {
        SessionInfo {
            authenticated: st.client.is_some() && !st.expired,
            expired: st.expired,
            username: st.username.clone(),
            space: st.space,
            family_id: st.family_id.clone(),
        }
    }

    /// 当前空间
    pub fn space(&self) -> Space {
        lock_or_recover(&self.state).space
    }

    // ==================================================================
    // 会话建立
    // ==================================================================
    /// 从已保存账号恢复会话
    ///
    /// preferred 为空时用配置里的 last_account。返回的快照里 authenticated=false 表示
    /// 「没有可用的已保存会话」，这不是错误——CLI 的 status / 需要登录的命令各自处理。
    pub async fn restore(&self, preferred: Option<&str>) -> Result<SessionInfo> {
        let cfg = self.store.load_config()?;
        let acc = match self.saved_account(&cfg, preferred, false) {
            Ok(account) => account,
            Err(Error::NotFound(_) | Error::NotAuthenticated(_)) => {
                let username = preferred
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&cfg.last_account)
                    .to_owned();
                let mut state = lock_or_recover(&self.state);
                *state = State {
                    username,
                    ..Default::default()
                };
                return Ok(Self::snapshot(&state));
            }
            Err(e) => return Err(e),
        };
        let client = self.activate(cfg, acc);
        self.refresh_saved(&client).await;
        self.snapshot_for(&client)
    }

    /// 网络暂时不可达时保留已有签名凭据。明确失效时禁止记住该账号选择。
    async fn refresh_saved(&self, client: &Arc<TianyiClient>) {
        if !client.token().access_token.is_empty() {
            match client.refresh_session().await {
                Ok(()) => {}
                Err(e) if e.is_session_invalid() => self.set_expired(client, true),
                Err(e) => log::warn!("刷新已保存会话失败，保留本地凭据：{e}"),
            }
        }
    }

    /// 显式选择账号，成功后才记住选择。
    pub async fn use_account(&self, username: &str) -> Result<SessionInfo> {
        if username.trim().is_empty() {
            return Err(Error::NotFound("账号不存在".into()));
        }
        let cfg = self.store.load_config()?;
        let acc = self.saved_account(&cfg, Some(username), false)?;
        let client = self.activate(cfg, acc);
        self.refresh_saved(&client).await;
        if self.snapshot_for(&client)?.expired {
            return Err(Error::Session(format!("账号 {username} 的登录态已失效")));
        }
        self.store.update_config(|cfg| {
            let state = lock_or_recover(&self.state);
            if Self::is_current(&state, &client) && !state.expired {
                cfg.last_account.clone_from(&state.username);
            }
        })?;
        self.snapshot_for(&client)
    }

    /// 密码登录（成功后立即持久化）
    pub async fn login_password(
        &self,
        username: &str,
        password: &str,
        captcha: Option<&str>,
        notifier: &dyn LoginNotifier,
    ) -> Result<SessionInfo> {
        let (uname, token) =
            api::authenticate_password(username, password, captcha, notifier).await?;
        self.finish_login(&uname, token)
    }

    /// 二维码登录（二维码内容与状态通过 notifier 回调交给前端渲染）
    ///
    /// timeout 为 None 时一直轮询到成功/失败（由用户 Ctrl+C 结束）。
    pub async fn login_qr(
        &self,
        notifier: &dyn LoginNotifier,
        timeout: Option<Duration>,
    ) -> Result<SessionInfo> {
        let (uname, token) = api::authenticate_qr(notifier, timeout).await?;
        self.finish_login(&uname, token)
    }

    /// 登录成功后的统一收尾：写账号表 + 记 last_account + 安装客户端
    fn finish_login(&self, username: &str, token: TokenInfo) -> Result<SessionInfo> {
        let username = username.to_string();
        let cfg = self.store.load_config()?;
        let acc = self.store.update_accounts(|accounts| {
            let mut acc = accounts.find(&username).cloned().unwrap_or(AccountConfig {
                username: username.clone(),
                ..Default::default()
            });
            acc.username = username.clone();
            acc.token = token;
            acc.login_type = "password".to_string();
            accounts.upsert(acc.clone());
            acc
        })?;
        self.store
            .update_config(|cfg| cfg.last_account = username.clone())?;
        let client = self.activate(cfg, acc);
        self.snapshot_for(&client)
    }

    /// 退出登录：只清「当前会话」与 last_account，不删已保存账号
    ///
    /// 与 GUI 的行为保持一致：用户点退出后再进来，仍能在账号列表里一键切回。
    pub fn logout(&self) -> Result<SessionInfo> {
        let previous = std::mem::take(&mut *lock_or_recover(&self.state));
        self.store.update_config(|cfg| {
            if lock_or_recover(&self.state).client.is_none() {
                cfg.clear_last_account_if(&previous.username);
            }
        })?;
        Ok(SessionInfo::default())
    }

    /// 切换到指定云空间（家庭云会先取到 familyId）
    pub async fn switch_space(&self, space: Space) -> Result<()> {
        let client = self.require_client()?;
        let next = client.for_space(space);
        let resolved = if space == Space::Family {
            next.read_with_refresh(|| next.ensure_family_id())
                .await
                .map(|_| ())
        } else {
            Ok(())
        };
        let mut state = lock_or_recover(&self.state);
        if !Self::is_current(&state, &client) {
            return Err(Error::Session("当前账号或空间已经切换".into()));
        }
        let (view, space) = if resolved.is_ok() {
            (next, space)
        } else {
            (client.for_space(Space::Personal), Space::Personal)
        };
        state.space = space;
        state.family_id = view.family_id();
        state.client = Some(Arc::new(view));
        resolved
    }

    /// 家庭云可用性检查：给不支持的操作给出明确错误
    fn ensure_personal(&self, op: &str) -> Result<()> {
        if self.space() == Space::Family {
            return Err(Error::Unsupported(format!(
                "家庭云暂不支持 {op}，请先执行 space personal 切回个人云"
            )));
        }
        Ok(())
    }

    /// 带「会话失效 → 刷新 → 存盘 → 重试一次」的统一调用
    ///
    /// 只对**幂等**操作使用：列目录、查容量、搜文件、取直链都是只读的，重试安全。
    /// 写操作（删除、移动、重命名）刻意不走这里，避免「超时但已生效」时重复执行。
    pub async fn call<T, F, Fut>(&self, f: F) -> Result<T>
    where
        F: Fn(Arc<TianyiClient>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let client = self.require_client()?;
        self.read_on(&client, || f(client.clone())).await
    }

    async fn read_on<T, F, Fut>(&self, client: &Arc<TianyiClient>, read: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let result = client.read_with_refresh(read).await;
        match &result {
            Err(e) if e.is_session_invalid() => self.set_expired(client, true),
            Ok(_) => self.set_expired(client, false),
            _ => {}
        }
        if result.is_ok() && !Self::is_current(&lock_or_recover(&self.state), client) {
            return Err(Error::Session("当前账号或空间已经切换".into()));
        }
        result
    }
}

mod files;
pub use files::{sort_items, FileChange, FileSession};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::FileObject;

    fn item(name: &str, is_dir: bool) -> FileObject {
        FileObject {
            name: name.to_string(),
            is_dir,
            ..Default::default()
        }
    }

    #[test]
    fn space_parses_all_documented_aliases() {
        assert_eq!(Space::parse("personal"), Some(Space::Personal));
        assert_eq!(Space::parse("个人云"), Some(Space::Personal));
        assert_eq!(Space::parse("FAMILY"), Some(Space::Family));
        assert_eq!(Space::parse("家庭云"), Some(Space::Family));
        assert_eq!(Space::parse("weird"), None);
        assert_eq!(Space::Personal.as_str(), "personal");
        assert_eq!(Space::Family.as_str(), "family");
        // 往返
        for s in [Space::Personal, Space::Family] {
            assert_eq!(Space::parse(s.as_str()), Some(s));
        }
    }

    #[test]
    fn sort_puts_folders_first_then_case_insensitive_name() {
        let mut items = vec![
            item("b.txt", false),
            item("A", true),
            item("a.txt", false),
            item("C", true),
        ];
        sort_items(&mut items);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["A", "C", "a.txt", "b.txt"]);
    }

    #[test]
    fn anonymous_session_is_not_authenticated() {
        let dir = std::env::temp_dir().join(format!("tianyi-svc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ConfigStore::open_at(dir.clone()).expect("store");
        let svc = CloudService::new(store);
        let s = svc.session();
        assert!(!s.authenticated);
        assert!(!s.expired);
        assert_eq!(s.space, Space::Personal);
        // 未登录时必须给出明确的 NotAuthenticated，而不是别的错误
        assert!(matches!(
            svc.require_client(),
            Err(Error::NotAuthenticated(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn family_space_rejects_personal_only_operations() {
        let dir = std::env::temp_dir().join(format!("tianyi-svc-fam-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ConfigStore::open_at(dir.clone()).expect("store");
        let svc = CloudService::new(store);
        lock_or_recover(&svc.state).space = Space::Family;
        let err = svc.ensure_personal("新建文件夹").expect_err("家庭云应拒绝");
        assert!(err.to_string().contains("家庭云"), "实际：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restoring_saved_account_respects_explicit_choice_and_leaves_preferences_alone() {
        let dir = std::env::temp_dir().join(format!("tianyi-restore-{}", uuid::Uuid::new_v4()));
        let store = ConfigStore::open_at(dir.clone()).unwrap();
        store
            .update_config(|cfg| cfg.last_account = "offline-a".into())
            .unwrap();
        store
            .update_accounts(|accounts| {
                for (username, space) in [("offline-a", "personal"), ("offline-b", "family")] {
                    accounts.upsert(AccountConfig {
                        username: username.into(),
                        space_type: space.into(),
                        family_id: "42".into(),
                        token: TokenInfo {
                            session_key: username.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
            })
            .unwrap();
        let first = CloudService::new(store);
        let second = CloudService::new(ConfigStore::open_at(dir.clone()).unwrap());
        let personal = first.restore(None).await.unwrap();
        let family = second.restore(Some(" offline-b ")).await.unwrap();
        assert!(personal.authenticated && family.authenticated);
        assert_eq!(personal.space, Space::Personal);
        assert_eq!(family.space, Space::Family);
        assert_eq!(family.family_id, "42");
        assert_eq!(
            first.require_client().unwrap().token().session_key,
            "offline-a"
        );
        assert_eq!(
            second.require_client().unwrap().token().session_key,
            "offline-b"
        );
        let previous = second.require_client().unwrap();
        second.switch_space(Space::Personal).await.unwrap();
        assert!(previous.is_family());
        assert!(!second.require_client().unwrap().is_family());
        assert!(matches!(
            second.snapshot_for(&previous),
            Err(Error::Session(_))
        ));
        second.set_expired(&previous, true);
        assert!(!second.session().expired);
        assert!(!second.logout().unwrap().authenticated);
        assert_eq!(
            first.store().load_config().unwrap().last_account,
            "offline-a"
        );
        let missing = second.restore(Some("absent")).await.unwrap();
        assert_eq!(missing.username, "absent");
        assert!(!missing.authenticated);
        assert!(second.require_client().is_err());
        assert_eq!(first.session().username, "offline-a");
        assert_eq!(
            first.store().load_config().unwrap().last_account,
            "offline-a"
        );
        assert!(first
            .store()
            .load_accounts()
            .unwrap()
            .find("offline-b")
            .unwrap()
            .is_family());
        assert!(!first.logout().unwrap().authenticated);
        assert!(first.store().load_config().unwrap().last_account.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn switching_account_during_resolution_cannot_rename_with_the_new_login() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let svc = CloudService::new(ConfigStore::open_at(dir.clone()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let activate = |name: &str| {
            let mut client = TianyiClient::new(
                AppConfig::default(),
                AccountConfig {
                    username: name.into(),
                    ..Default::default()
                },
            );
            client.api_base = base.clone();
            lock_or_recover(&svc.state).client = Some(Arc::new(client));
        };
        activate("first");
        let handle = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 4096];
            let n = socket.read(&mut header).await.unwrap();
            assert!(header[..n].starts_with(b"GET /listFiles.action"));
            activate("second");
            let page = r#"{"fileListAO":{"count":1,"fileList":[{"id":"5","name":"before","size":42,"md5":"","lastOpTime":"","createDate":""}],"folderList":[]}}"#;
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                        page.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            drop(socket);
            // 若第二个账号收到改名请求，立即答复，让回归能确定性地失败。
            let (mut second, _) = listener.accept().await.unwrap();
            let _ = second.read(&mut header).await.unwrap();
            second
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
        };
        let path = CloudPath::parse("/before").unwrap();
        let result = tokio::select! {
            value=svc.rename(&path,"after")=>value,
            _=handle=>panic!("不应向另一个账号发送改名请求"),
            _=tokio::time::sleep(Duration::from_secs(3))=>panic!("本地请求超时")
        };
        assert!(matches!(result, Err(Error::Session(_))));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn traversal_reuses_directory_ids_and_detects_cycles() {
        const DIR: &str = r#"{"fileListAO":{"count":1,"fileList":[],"folderList":[{"id":3,"parentId":9,"name":"a","lastOpTime":"","createDate":""}]}}"#;
        const FILE: &str = r#"{"fileListAO":{"count":1,"fileList":[{"id":"5","name":"b","size":1,"md5":"","lastOpTime":"","createDate":""}],"folderList":[]}}"#;
        let (base, server) = crate::client::scripted_server(vec![DIR, FILE, DIR, DIR]).await;
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let svc = CloudService::new(ConfigStore::open_at(dir.clone()).unwrap());
        let mut client = TianyiClient::new(AppConfig::default(), AccountConfig::default());
        client.api_base = base;
        lock_or_recover(&svc.state).client = Some(Arc::new(client));
        let files = svc.walk_files("9").await.unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "a/b");
        assert_eq!(files[0].1.id, "5");
        assert!(matches!(svc.walk_files("9").await, Err(Error::Api(_))));
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 4);
        for pair in requests.as_chunks::<2>().0 {
            assert!(pair[0].contains("folderId=9"));
            assert!(pair[1].contains("folderId=3"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
