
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
    let (base, hits) = spawn_mock_server(200, 0, "{\"errorMsg\":\"userSessionBO is null\"}").await;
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
