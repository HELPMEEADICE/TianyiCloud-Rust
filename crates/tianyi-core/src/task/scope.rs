//! 持久化时只记录账号和空间的稳定摘要，不保存凭据。旧任务未携带作用域时仍可手动恢复。

use super::{Task, TaskDirection};
use crate::{Error, FileObject, Result, TianyiClient};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::path::PathBuf;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct TaskScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<Version>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Version {
    Md5(String),
    Modified(String),
}

impl TaskScope {
    /// 是否需要在恢复或重新排队前提供已登录的客户端。
    pub fn is_bound(&self) -> bool {
        self.owner.is_some()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.owner.is_none() && self.version.is_none()
    }

    /// 用作任务归属标记，不参与认证。凭据轮换不会改变归属。
    pub(crate) fn owner_key(client: &TianyiClient) -> Option<String> {
        let account = client.account();
        let owner = if account.username.is_empty() {
            &account.token.login_name
        } else {
            &account.username
        };
        if owner.is_empty() {
            return None;
        }
        let mut digest = Sha1::new();
        digest.update((owner.len() as u64).to_le_bytes());
        digest.update(owner.as_bytes());
        digest.update([u8::from(account.is_family())]);
        if account.is_family() {
            digest.update(account.family_id.as_bytes());
        }
        Some(hex::encode(digest.finalize()))
    }

    pub(crate) fn check(&self, client: &TianyiClient) -> Result<()> {
        if self.owner.is_some() && self.owner != Self::owner_key(client) {
            return Err(Error::InvalidRequest(
                "请切换至任务创建时使用的账号和云空间".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn download_file(&self, id: &str, size: i64) -> FileObject {
        let mut file = FileObject {
            id: id.to_owned(),
            size,
            ..Default::default()
        };
        match &self.version {
            Some(Version::Md5(hash)) => file.md5.clone_from(hash),
            Some(Version::Modified(time)) => file.last_op_time.clone_from(time),
            None => {}
        }
        file
    }
}

impl Task {
    /// 从列表或路径解析结果创建下载，保留可用于隔离续传前缀的版本。
    pub fn pending_download(file: &FileObject, dest: PathBuf) -> Self {
        let mut task = Self::pending(
            TaskDirection::Download,
            file.name.clone(),
            file.size.max(0) as u64,
            dest,
            file.id.clone(),
        );
        task.scope.version = if !file.md5.is_empty() {
            Some(Version::Md5(file.md5.clone()))
        } else if !file.last_op_time.is_empty() {
            Some(Version::Modified(file.last_op_time.clone()))
        } else {
            None
        };
        task
    }

    /// 已绑定任务不得被另一账号或空间重新绑定。匿名离线登记仍按旧格式保存。
    pub fn bind(&mut self, client: &TianyiClient) -> Result<()> {
        if self.scope.owner.is_none() {
            self.scope.owner = TaskScope::owner_key(client);
            Ok(())
        } else {
            self.check_scope(client)
        }
    }

    pub fn check_scope(&self, client: &TianyiClient) -> Result<()> {
        self.scope.check(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_survives_json_without_plaintext_account_or_credentials() {
        let client = TianyiClient::new(Default::default(), Default::default());
        let file = FileObject {
            id: "remote".into(),
            name: "sample".into(),
            size: 7,
            md5: "version".into(),
            ..Default::default()
        };
        let mut task = Task::pending_download(&file, "out".into());
        client.set_account(|a| {
            a.username = "fixture-owner".into();
            a.space_type = "family".into();
            a.family_id = "fixture-family".into();
            a.token.access_token = "fixture-token".into();
        });
        task.bind(&client).unwrap();
        let json = serde_json::to_string(&task).unwrap();
        assert!(!json.contains("fixture-"));
        let mut loaded: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.scope.download_file("remote", 7).md5, "version");
        client.set_account(|a| a.token.access_token.clear());
        loaded.check_scope(&client).unwrap();
        client.set_account(|a| a.family_id = "second".into());
        assert!(loaded.bind(&client).is_err());
        client.set_account(|a| {
            a.family_id = "fixture-family".into();
            a.space_type = "personal".into();
        });
        assert!(loaded.check_scope(&client).is_err());
        client.set_account(|a| {
            a.space_type = "family".into();
            a.username = "different".into();
        });
        assert!(loaded.check_scope(&client).is_err());
    }

    #[test]
    fn legacy_and_offline_tasks_omit_scope_and_remain_resumable() {
        let client = TianyiClient::new(Default::default(), Default::default());
        let mut task = Task::pending(
            TaskDirection::Upload,
            "file".into(),
            7,
            "out".into(),
            "0".into(),
        );
        task.bind(&client).unwrap();
        let json = serde_json::to_value(&task).unwrap();
        assert!(json.get("scope").is_none());
        let task: Task = serde_json::from_value(json).unwrap();
        client.set_account(|a| a.username = "known".into());
        task.check_scope(&client).unwrap();
    }
}
