//! 只在测试目录使用虚构账号。call 内的闭包只检查本地快照，不请求云端。
use std::path::PathBuf;
use tianyi_core::{AccountConfig, ConfigStore, Error, Space, TokenInfo};
use tianyi_mount::CloudSession;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("tianyi-mount-test-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn store(&self) -> ConfigStore {
        ConfigStore::open_at(self.0.clone()).unwrap()
    }

    fn add(&self, username: &str) {
        self.store()
            .update_accounts(|accounts| {
                accounts.upsert(AccountConfig {
                    username: username.into(),
                    space_type: "personal".into(),
                    family_id: format!("family-{username}"),
                    token: TokenInfo {
                        session_key: format!("dummy-{username}"),
                        ..Default::default()
                    },
                    ..Default::default()
                })
            })
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[tokio::test]
async fn mount_pins_account_and_space_without_changing_saved_preferences() {
    let fixture = Fixture::new();
    let open = |name, space| CloudSession::open(fixture.store(), name, space);
    fixture.add("one");
    let first = open(None, Space::Family).unwrap();
    assert_eq!(first.username(), "one");
    assert_eq!(first.family_id(), "family-one");
    assert_eq!(first.space(), Space::Family);
    assert!(matches!(
        open(Some("unknown"), Space::Personal),
        Err(Error::NotFound(_))
    ));

    fixture.add("two");
    assert!(matches!(
        open(None, Space::Family),
        Err(Error::NotAuthenticated(_))
    ));
    let store = fixture.store();
    store
        .update_config(|c| c.last_account = "two".into())
        .unwrap();
    let second = open(None, Space::Personal).unwrap();
    assert_eq!(second.username(), "two");
    let explicit = open(Some(" one "), Space::Personal).unwrap();
    assert_eq!(explicit.username(), "one");

    for (session, name, family) in [
        (&first, "one", true),
        (&second, "two", false),
        (&explicit, "one", false),
    ] {
        session
            .call(|client| async move {
                assert_eq!(client.account().username, name);
                assert_eq!(client.is_family(), family);
                assert_eq!(client.token().session_key, format!("dummy-{name}"));
                Ok(())
            })
            .await
            .unwrap();
    }
    assert_eq!(store.load_config().unwrap().last_account, "two");
    assert_eq!(
        store
            .load_accounts()
            .unwrap()
            .find("one")
            .unwrap()
            .space_type,
        "personal"
    );
}
