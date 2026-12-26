//! 每次挂载单独打开一份 CloudService，只向文件系统暴露只读能力。
//! 账号选择、失效刷新和条件回写均由 core 实现。挂载期间的账号和空间固定，
//! GUI 登录或切换云空间不会改变此实例，也不写回用户的空间偏好。

use crate::error::{Error as MountError, Result as MountResult};
use crate::fs::{BoxFut, CloudBackend};
use std::future::Future;
use std::sync::Arc;
use tianyi_core::{CloudService, ConfigStore, Error, FileObject, Space, TianyiClient};
use tokio::sync::OnceCell;

pub struct CloudSession {
    service: CloudService,
    username: String,
    space: Space,
    family_id: OnceCell<String>,
}

impl std::fmt::Debug for CloudSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudSession")
            .field("space", &self.space)
            .finish()
    }
}

impl CloudSession {
    /// 从已保存的登录态建立一个独立会话
    ///
    /// `account` 为空时用配置里的 last_account（与 CLI/GUI 的选择保持一致）。
    /// `space` 只影响本次会话，不写回账号文件。
    pub fn open(store: ConfigStore, account: Option<&str>, space: Space) -> Result<Self, Error> {
        let service = CloudService::open_scoped(store, account, space)?;
        let identity = service.session();
        Ok(Self {
            service,
            username: identity.username,
            space: identity.space,
            family_id: if identity.family_id.is_empty() {
                OnceCell::new()
            } else {
                OnceCell::new_with(Some(identity.family_id))
            },
        })
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn space(&self) -> Space {
        self.space
    }

    pub fn family_id(&self) -> &str {
        self.family_id.get().map(String::as_str).unwrap_or_default()
    }

    /// 挂载独立打开账号时，GUI 解析出的家庭 ID 不一定已保存。首次读取时再解析，
    /// 并发回调等待同一次成功结果。失败或中断后下次仍可重试，不修改账号偏好。
    async fn ensure_space(&self) -> Result<(), Error> {
        if self.space == Space::Family {
            self.family_id
                .get_or_try_init(|| {
                    self.call(|client| async move { client.ensure_family_id().await })
                })
                .await?;
        }
        Ok(())
    }

    /// 带「会话失效 → 刷新 → 回写 → 重试一次」的调用
    ///
    /// 与 [tianyi_core::CloudService::call] 同一语义，只覆盖本模块用到的幂等只读操作。
    pub async fn call<T, F, Fut>(&self, f: F) -> Result<T, Error>
    where
        F: Fn(Arc<TianyiClient>) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        self.service.call(f).await
    }

    /// 文件系统会在构建大小写索引时统一排序，这里保留云端顺序。
    pub async fn list_raw(&self, folder_id: &str) -> Result<Vec<FileObject>, Error> {
        self.ensure_space().await?;
        self.call(|client| async move { client.list_files(folder_id).await })
            .await
    }

    pub async fn download_url(&self, file_id: &str) -> Result<String, Error> {
        self.ensure_space().await?;
        self.call(|client| async move { client.get_download_url(file_id).await })
            .await
    }

    /// 容量不可用时仍允许挂载与文件读取。
    pub async fn capacity(&self) -> Option<(u64, u64)> {
        match self.service.capacity().await {
            Ok(cap) => Some((cap.total.max(0) as u64, cap.free.max(0) as u64)),
            Err(e) => {
                log::debug!("取容量失败（不影响挂载）：{e}");
                None
            }
        }
    }
}

impl CloudBackend for CloudSession {
    fn list<'a>(&'a self, folder_id: &'a str) -> BoxFut<'a, MountResult<Vec<FileObject>>> {
        Box::pin(async move { self.list_raw(folder_id).await.map_err(MountError::from) })
    }

    fn download_url<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, MountResult<String>> {
        Box::pin(async move { self.download_url(file_id).await.map_err(MountError::from) })
    }

    fn capacity<'a>(&'a self) -> BoxFut<'a, MountResult<(u64, u64)>> {
        Box::pin(async move {
            self.capacity()
                .await
                .ok_or_else(|| MountError::Other("容量不可用".into()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tianyi_core::{AccountConfig, TokenInfo};

    #[tokio::test]
    async fn family_mount_reuses_resolved_id_without_writing_preference() {
        let root = std::env::temp_dir().join(format!("tianyi-family-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let store = ConfigStore::open_at(root.clone()).unwrap();
        store
            .update_accounts(|accounts| {
                accounts.upsert(AccountConfig {
                    username: "offline".into(),
                    token: TokenInfo {
                        session_key: "fixture".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                })
            })
            .unwrap();
        let mount = CloudSession::open(store.clone(), None, Space::Family).unwrap();
        assert!(mount.family_id().is_empty());
        // 注入已解析的实例内 ID，避免真实网络。
        let client = mount.service.require_client().unwrap();
        client.set_account(|a| a.family_id = "42".into());
        let (a, b) = tokio::join!(mount.ensure_space(), mount.ensure_space());
        a.unwrap();
        b.unwrap();
        assert_eq!(mount.family_id(), "42");
        assert!(store
            .load_accounts()
            .unwrap()
            .find("offline")
            .unwrap()
            .family_id
            .is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}
