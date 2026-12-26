use super::*;
use crate::Error;
use std::collections::HashMap;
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
        .signed_get_json(&format!("{base}/listFiles.action"), &HashMap::new(), false)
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
        .signed_get_json(&format!("{base}/listFiles.action"), &HashMap::new(), false)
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
    let (base, hits) = spawn_mock_server(200, 0, "{\"errorMsg\":\"userSessionBO is null\"}").await;
    let client = test_client();
    let err = client
        .signed_get_json(&format!("{base}/listFiles.action"), &HashMap::new(), false)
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
        let _guard = client.session.cache.lock().expect("首次取锁");
        panic!("刻意毒化会话锁");
    }));
    assert!(poisoned.is_err(), "panic 应被 catch_unwind 捕获");
    assert!(
        client.session.cache.is_poisoned(),
        "持锁 panic 后锁必须中毒"
    );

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

#[tokio::test]
async fn error_diagnostics_exclude_response_body_and_url() {
    let (base, _) = spawn_mock_server(200, 0, "offline-value").await;
    let client = test_client();
    // A connection refused error normally includes the whole signed URL.
    let unused = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = unused.local_addr().unwrap();
    drop(unused);
    let error = client
        .post_raw(&format!("http://{addr}/?signature=offline-value"), &[])
        .await
        .unwrap_err();
    assert!(!format!("{error} {error:?}").contains("offline-value"));
    assert_eq!(
        client.get_raw(&base, HashMap::new()).await.unwrap(),
        "offline-value"
    );
    let (base, _) = spawn_mock_server(400, 1, "{}").await;
    let error = client
        .get_json(&base, HashMap::new(), false)
        .await
        .unwrap_err();
    assert!(!format!("{error} {error:?}").contains("boom"));
}

const RENEWED: &str = r#"{"res_code":"0","res_message":"ok","loginName":"offline","keepAlive":10,"sessionKey":"renewed","sessionSecret":"example","familySessionKey":"scope","familySessionSecret":"example"}"#;

#[tokio::test]
async fn twenty_concurrent_expirations_share_one_exchange_across_spaces() {
    let (base, hits) = spawn_mock_server(200, 0, RENEWED).await;
    let mut client = test_client();
    client.api_base = base;
    let family = client.for_space(Space::Family);
    let ready = tokio::sync::Barrier::new(20);
    let results = futures::future::join_all((0..20).map(|i| {
        let view = if i % 2 == 0 { &client } else { &family };
        let ready = &ready;
        async move {
            let mut first = true;
            view.read_with_refresh(|| {
                let initial = std::mem::take(&mut first);
                async move {
                    if initial {
                        ready.wait().await;
                        return Err(Error::Session("expired".into()));
                    }
                    Ok(view.token().session_key)
                }
            })
            .await
        }
    }))
    .await;
    assert!(results
        .iter()
        .all(|result| result.as_deref().is_ok_and(|s| s == "renewed")));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(!client.is_family() && family.is_family());
}

#[tokio::test]
async fn failed_credential_write_is_retried_against_the_last_persisted_token() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let store = ConfigStore::open_at(dir.clone()).unwrap();
    let account = AccountConfig {
        username: "offline".into(),
        ..Default::default()
    };
    store
        .update_accounts(|accounts| accounts.upsert(account.clone()))
        .unwrap();
    let mut client = TianyiClient::with_store(AppConfig::default(), account, store.clone());
    let (base, server) = scripted_server(vec![RENEWED, RENEWED]).await;
    client.api_base = base;
    let path = dir.join("accounts.json");
    let backup = dir.join("original");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::create_dir(&path).unwrap();
    client.refresh_session().await.unwrap();
    assert_eq!(client.token().session_key, "renewed");
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&backup, &path).unwrap();
    let saved = || store.load_accounts().unwrap().accounts.remove(0).token;
    assert!(saved().session_key.is_empty());
    client.refresh_session().await.unwrap();
    assert_eq!(saved(), client.token());
    assert_eq!(server.await.unwrap().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn stale_refresh_cannot_overwrite_new_login_or_another_account() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let store = ConfigStore::open_at(dir.clone()).unwrap();
    let mut account = AccountConfig {
        username: "first".into(),
        ..Default::default()
    };
    let mut client = TianyiClient::with_store(AppConfig::default(), account.clone(), store.clone());
    let (base, _) = spawn_mock_server(200, 0, RENEWED).await;
    client.api_base = base;
    account.token.session_key = "new-login".into();
    store
        .update_accounts(|accounts| {
            accounts.upsert(account.clone());
            account.username = "second".into();
            accounts.upsert(account);
        })
        .unwrap();
    store
        .update_config(|cfg| cfg.last_account = "second".into())
        .unwrap();
    client.refresh_session().await.unwrap();
    assert_eq!(client.token().session_key, "renewed");
    assert!(store
        .load_accounts()
        .unwrap()
        .accounts
        .iter()
        .all(|a| a.token.session_key == "new-login"));
    std::fs::remove_dir_all(dir).unwrap();
}

pub(crate) async fn scripted_server(
    bodies: Vec<impl AsRef<str> + Send + 'static>,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let mut requests = Vec::new();
        for body in bodies {
            let body = body.as_ref();
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = vec![];
            while !bytes.ends_with(b"\r\n\r\n") && bytes.len() < 65536 {
                bytes.push(stream.read_u8().await.unwrap());
            }
            let headers = String::from_utf8(bytes).unwrap();
            let len = headers
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            let mut form = vec![0; len];
            stream.read_exact(&mut form).await.unwrap();
            requests.push(headers + &String::from_utf8(form).unwrap());
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
        requests
    });
    (base, handle)
}

fn search_page(ids: std::ops::Range<u64>) -> String {
    let files: Vec<_> = ids
        .map(|id| {
            serde_json::json!({
                "id": id, "name": "same", "size": 1, "md5": "",
                "lastOpTime": "", "createDate": ""
            })
        })
        .collect();
    serde_json::json!({
        "fileListAO": {"count": files.len(), "fileList": files, "folderList": []}
    })
    .to_string()
}

#[tokio::test]
async fn full_search_page_keeps_distinct_ids_with_the_same_display_name() {
    let (base, server) = scripted_server(vec![search_page(1..61), search_page(61..63)]).await;
    let mut client = test_client();
    client.api_base = base;
    let rows = client.search_files("same").await.unwrap();
    assert_eq!(rows.len(), 62);
    assert_eq!(rows[59].id, "60");
    assert_eq!(rows[60].id, "61");
    let requests = server.await.unwrap();
    assert!(requests[0].contains("pageNum=1"));
    assert!(requests[1].contains("pageNum=2"));
}

#[tokio::test]
async fn repeated_full_pages_stop_before_a_third_request() {
    let page = search_page(1..61);
    let (base, server) = scripted_server(vec![page.clone(), page]).await;
    let mut client = test_client();
    client.api_base = base;
    let error = client.search_files("same").await.unwrap_err();
    assert!(matches!(error, Error::Api(ref msg) if msg.contains("重复")));
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn failed_refresh_is_shared_without_replaying_reads_or_poisoning_the_next_round() {
    let (base, hits) = spawn_mock_server(503, 1, RENEWED).await;
    let mut client = test_client();
    client.api_base = base;
    let ready = tokio::sync::Barrier::new(8);
    let calls = AtomicUsize::new(0);
    let results = futures::future::join_all((0..8).map(|_| {
        client.read_with_refresh(|| async {
            assert!(
                calls.fetch_add(1, Ordering::SeqCst) < 8,
                "unexpected replay"
            );
            ready.wait().await;
            Err::<(), _>(Error::Session("expired".into()))
        })
    }))
    .await;
    assert!(results.iter().all(Result::is_err));
    assert_eq!(calls.load(Ordering::SeqCst), 8);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    client.refresh_session().await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(client.token().session_key, "renewed");
}

#[tokio::test]
async fn oauth_rotation_is_followed_by_a_new_signed_session_and_persisted() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let store = ConfigStore::open_at(dir.clone()).unwrap();
    let account = AccountConfig {
        username: "offline".into(),
        token: TokenInfo {
            access_token: "old".into(),
            refresh_token: "fixture".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    store
        .update_accounts(|a| a.upsert(account.clone()))
        .unwrap();
    let mut client = TianyiClient::with_store(AppConfig::default(), account, store.clone());
    let (base, server) = scripted_server(vec![
        r#"{"errorCode":"UserInvalidOpenToken"}"#,
        r#"{"accessToken":"next","refreshToken":"rotated"}"#,
        RENEWED,
    ])
    .await;
    client.api_base = base;
    client.refresh_session().await.unwrap();
    let requests = server.await.unwrap();
    assert!(requests[0].contains("accessToken=old"));
    assert!(requests[1].starts_with("POST /api/oauth2/refreshToken.do"));
    assert!(requests[1].contains("refreshToken=fixture"));
    assert!(requests[2].contains("accessToken=next"));
    let saved = store.load_accounts().unwrap();
    let token = &saved.find("offline").unwrap().token;
    assert_eq!(token.session_key, "renewed");
    assert_eq!(token.refresh_token, "rotated");
    assert_eq!(token, &client.token());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn invalid_refresh_body_does_not_replace_the_existing_session_or_replay() {
    let (base, hits) = spawn_mock_server(200, 0, "{}").await;
    let mut client = test_client();
    client.api_base = base;
    let before = client.token();
    let mut calls = 0;
    let result: crate::Result<()> = client
        .read_with_refresh(|| {
            calls += 1;
            async { Err(Error::Session("invalid".into())) }
        })
        .await;
    assert!(result.is_err());
    assert_eq!(calls, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(before, client.token());
}

#[tokio::test]
async fn mutating_gets_do_not_repeat_on_gateway_failure() {
    for folder in [false, true] {
        let (base, hits) = spawn_mock_server(503, 1, r#"{"id":"unexpected"}"#).await;
        let mut client = test_client();
        client.api_base = base;
        let result = if folder {
            client.create_folder("7", "folder").await.map(|_| ())
        } else {
            client
                .rename(
                    &crate::FileObject {
                        id: "8".into(),
                        ..Default::default()
                    },
                    "next",
                )
                .await
        };
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(result.unwrap_err().http_status(), Some(503));
    }
}

#[tokio::test]
async fn file_endpoints_preserve_family_parameters_and_batch_forms() {
    const CREATED: &str = r#"{"taskId":"t"}"#;
    const FINISHED: &str = r#"{"failedCount":0,"process":100,"skipCount":0,"subTaskCount":1,"successedCount":1,"taskId":"t","taskStatus":4}"#;
    let (base, server) = scripted_server(vec![
        r#"{"id":42}"#,
        "{}",
        CREATED,
        FINISHED,
        CREATED,
        FINISHED,
        CREATED,
        FINISHED,
    ])
    .await;
    let mut client = test_client().for_space(Space::Family);
    client.set_account(|a| a.family_id = "10".into());
    client.api_base = base;
    let obj = crate::FileObject {
        id: "42".into(),
        name: "example".into(),
        is_dir: true,
        ..Default::default()
    };
    client.create_folder("100", "folder").await.unwrap();
    client.rename(&obj, "new").await.unwrap();
    client.move_to(&obj, "101").await.unwrap();
    client.copy_to(&obj, "102").await.unwrap();
    client.delete(&obj).await.unwrap();
    let requests = server.await.unwrap();
    assert!(requests[0].starts_with("GET /family/file/createFolder.action?"));
    assert!(requests[0].contains("parentId=100"));
    assert!(requests[1].starts_with("GET /family/file/renameFolder.action?"));
    assert!(requests[1].contains("destFolderName=new"));
    for (i, op) in [(2, "MOVE"), (4, "COPY"), (6, "DELETE")] {
        let req = &requests[i];
        assert!(req.starts_with("POST /batch/createBatchTask.action?"));
        assert!(req.contains("familyId=10"));
        assert!(req.contains(&format!("type={op}")));
        assert!(req.contains("taskInfos="));
        assert!(requests[i + 1].starts_with("POST /batch/checkBatchTask.action?"));
        assert!(requests[i + 1].contains("taskId=t"));
    }
    assert!(requests[2].contains("targetFolderId=101"));
    assert!(requests[4].contains("targetFolderId=102"));
    assert!(!requests[6].contains("targetFolderId="));
}

#[tokio::test]
async fn invalid_session_in_a_filename_is_not_an_auth_error() {
    let body = r#"{"fileListAO":{"count":1,"fileList":[{"id":12,"name":"InvalidSessionKey","size":5,"md5":"","lastOpTime":"","createDate":""}],"folderList":[]}}"#;
    let (base, hits) = spawn_mock_server(200, 0, body).await;
    let mut client = test_client();
    client.api_base = base;
    let entries = client.list_files("9").await.unwrap();
    assert_eq!(entries[0].name, "InvalidSessionKey");
    assert_eq!(entries[0].id, "12");
    assert_eq!(entries[0].parent_id, "9");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn malformed_sizes_are_rejected_before_task_or_mount_projection() {
    let body = r#"{"fileListAO":{"count":1,"fileList":[{"id":12,"name":"f","size":-1,"md5":"","lastOpTime":"","createDate":""}],"folderList":[]}}"#;
    let (base, server) = scripted_server(vec![body, body]).await;
    let mut client = test_client();
    client.api_base = base;
    assert!(matches!(client.list_files("9").await, Err(Error::Api(_))));
    assert!(matches!(client.search_files("x").await, Err(Error::Api(_))));
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn listing_and_search_preserve_query_and_id_contracts() {
    const PAGE: &str = r#"{"fileListAO":{"count":2,"fileList":[{"id":"001","name":"f","size":42,"md5":"abc","lastOpTime":"a","createDate":"b"}],"folderList":[{"id":3,"parentId":9,"name":"d","lastOpTime":"c","createDate":"d"}]}}"#;
    let (base, server) = scripted_server(vec![PAGE, PAGE]).await;
    let mut client = test_client();
    client.api_base = base;
    client.set_account(|acc| {
        acc.order_by = "filename".into();
        acc.order_direction = "asc".into();
        acc.family_id = "42".into();
    });
    let files = client.list_files("9").await.unwrap();
    let found = client
        .for_space(Space::Family)
        .search_files("x y")
        .await
        .unwrap();
    for entries in [&files, &found] {
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "001");
        assert_eq!(entries[0].size, 42);
        assert_eq!(entries[0].md5, "abc");
        assert!(!entries[0].is_dir);
        assert!(entries[1].is_dir);
        assert_eq!(entries[1].id, "3");
        assert_eq!(entries[1].last_op_time, "c");
    }
    assert!(files.iter().all(|item| item.parent_id == "9"));
    assert!(found.iter().all(|item| item.parent_id == item.id));
    let requests = server.await.unwrap();
    assert!(requests[0].starts_with("GET /listFiles.action?"));
    for q in [
        "folderId=9",
        "mediaAttr=0",
        "pageSize=1000",
        "orderBy=filename",
        "descending=false",
    ] {
        assert!(requests[0].contains(q));
    }
    assert!(!requests[0].contains("familyId="));
    assert!(requests[1].starts_with("GET /family/file/searchFiles.action?"));
    for q in [
        "searchValue=x+y",
        "pageSize=60",
        "familyId=42",
        "orderBy=lastOpTime",
        "descending=true",
    ] {
        assert!(requests[1].contains(q));
    }
    for request in requests {
        for q in ["pageNum=1", "recursive=0", "fileType=0", "iconOption=5"] {
            assert!(request.contains(q));
        }
    }
}

#[tokio::test]
async fn malformed_listing_does_not_echo_private_field_values() {
    let (base, _) = spawn_mock_server(200, 0, r#"{"fileListAO":{"count":"private-value"}}"#).await;
    let mut client = test_client();
    client.api_base = base;
    let err = client.list_files("9").await.unwrap_err();
    assert!(matches!(err, Error::Api(_)));
    assert!(!err.to_string().contains("private-value"));
}

#[tokio::test]
async fn missing_family_id_is_resolved_once_and_used_by_file_reads() {
    let (base,server)=scripted_server(vec![
        r#"{"familyInfoResp":[{"familyId":1,"remarkName":"other","count":1,"userRole":2},{"familyId":42,"remarkName":"offline","count":1,"userRole":1}]}"#,
        r#"{"fileListAO":{"count":0,"fileList":[],"folderList":[]}}"#
    ]).await;
    let mut client = TianyiClient::new(
        AppConfig::default(),
        AccountConfig {
            space_type: "family".into(),
            token: TokenInfo {
                login_name: "offline".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    client.api_base = base;
    assert_eq!(client.ensure_family_id().await.unwrap(), "42");
    assert_eq!(client.ensure_family_id().await.unwrap(), "42");
    assert!(client.list_files("root").await.unwrap().is_empty());
    let requests = server.await.unwrap();
    assert!(requests[0].contains("getFamilyList.action"));
    assert!(requests[1].contains("familyId=42"));
}
