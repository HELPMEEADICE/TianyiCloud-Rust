use super::download::{download_impl, fetch_chunk_once, part_path_of, DownloadSource};
use super::source::{compute_md5s, read_part_throttled, Digests};
use super::*;
use crate::client::TianyiClient;
use crate::crypto;
use crate::task::{ControlState, TransferControl};
use md5::Md5;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

mod integrity;

/// 验证分片 MD5 计算与 Go 端 FastUpload 一致：
/// 分片 MD5 = MD5(分片内容) 的大写 hex，而非分片原始字节 hex
#[tokio::test]
async fn test_compute_md5s_slice_md5() {
    let dir = std::env::temp_dir();
    let path = dir.join(uuid::Uuid::new_v4().to_string());
    let mut f = std::fs::File::create(&path).unwrap();
    let data: Vec<u8> = (0..10 * 1024 * 1024 + 123)
        .map(|i| (i % 251) as u8)
        .collect();
    f.write_all(&data).unwrap();
    drop(f);

    let Digests {
        whole: whole_hex,
        parts,
        ..
    } = compute_md5s(
        path.as_path(),
        data.len() as u64,
        10 * 1024 * 1024,
        true,
        &TransferControl::new(),
    )
    .await
    .unwrap();

    // 两个分片：满 10MiB + 123 字节
    assert_eq!(parts.len(), 2);

    // 与 Go 端 md5.Sum 一致
    let expected1 = {
        use md5::Digest;
        let mut h = Md5::new();
        Digest::update(&mut h, &data[..10 * 1024 * 1024]);
        hex::encode_upper(h.finalize())
    };
    let expected2 = {
        use md5::Digest;
        let mut h = Md5::new();
        Digest::update(&mut h, &data[10 * 1024 * 1024..]);
        hex::encode_upper(h.finalize())
    };
    assert_eq!(parts[0], expected1);
    assert_eq!(parts[1], expected2);

    // 分片 MD5 是 32 位 hex（16 字节），而非原始字节 hex
    assert_eq!(parts[0].len(), 32);

    // 整文件 MD5 正确
    use md5::Digest;
    let mut whole = Md5::new();
    Digest::update(&mut whole, &data);
    assert_eq!(whole_hex, hex::encode_upper(whole.finalize()));

    let _ = std::fs::remove_file(&path);
}

/// 回归：>4GB 乃至 >10GB 文件必须使用动态分片大小，
/// 确保分片数不超过天翼云服务端限制（10MiB 分片 ≤999 片，更大 ≤1999 片），
/// 否则会报 InvalidPartSize / 405。
#[test]
fn test_upload_part_size_large_file() {
    const MB: i64 = 1024 * 1024;
    // 4GB 边界
    let size_4g: i64 = 4 * 1024 * MB;
    let ps_4g = crypto::part_size(size_4g) as u64;
    let cnt_4g = (size_4g as u64).div_ceil(ps_4g) as i64;
    assert_eq!(ps_4g, 10 * MB as u64, "4GB should still use 10MiB slices");
    assert!(cnt_4g <= 999, "4GB part count {cnt_4g} exceeds 999");

    // 10GB 边界（此前固定 10MiB 分片会达到 1024 片，超出服务端限制）
    let size_10g: i64 = 10 * 1024 * MB;
    let ps_10g = crypto::part_size(size_10g) as u64;
    let cnt_10g = (size_10g as u64).div_ceil(ps_10g) as i64;
    assert_eq!(ps_10g, 20 * MB as u64, ">9.5GB should use 20MiB slices");
    assert!(cnt_10g <= 999, "10GB part count {cnt_10g} exceeds 999");

    // 100GB：按 1999 片封顶分配更大分片
    let size_100g: i64 = 100 * 1024 * MB;
    let ps_100g = crypto::part_size(size_100g) as u64;
    let cnt_100g = (size_100g as u64).div_ceil(ps_100g) as i64;
    assert!(cnt_100g <= 1999, "100GB part count {cnt_100g} exceeds 1999");
    assert!(
        ps_100g >= 50 * MB as u64,
        "100GB slice should be >= 50MiB, got {ps_100g}"
    );
}

#[test]
fn test_parse_http_headers() {
    let h = parse_http_headers("a=1&b=hello%20world&c=");
    assert_eq!(
        h,
        vec![
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "hello%20world".to_string()),
            ("c".to_string(), String::new()),
        ]
    );
}

#[tokio::test]
async fn upload_interrupt_at_entry_does_not_open_source() {
    let client = test_client();
    let control = TransferControl::new();
    let (progress, seen) = collect_progress();
    let missing = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let opts = UploadOptions::default();
    assert!(control.pause());
    let paused = upload(&client, "0", &missing, &opts, progress.clone(), &control).await;
    assert!(matches!(paused, Ok(UploadOutcome::Paused)));
    assert!(control.cancel());
    let canceled = upload(&client, "0", &missing, &opts, progress, &control).await;
    assert!(matches!(canceled, Ok(UploadOutcome::Canceled)));
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rapid_upload_uses_existing_data_without_put() {
    let (client, calls, server) = mock_upload_client(true).await;
    let dir = tmp_dir("rapid");
    let file = dir.join("sample");
    std::fs::write(&file, b"12345").unwrap();
    let (progress, seen) = collect_progress();
    let result = upload(
        &client,
        "0",
        &file,
        &UploadOptions::default(),
        progress,
        &TransferControl::new(),
    )
    .await;
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(matches!(result, Ok(UploadOutcome::Completed(_))));
    assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
    assert_eq!(calls.commits.load(Ordering::SeqCst), 1);
    assert!(calls.puts.lock().unwrap().is_empty());
    assert_eq!(&*seen.lock().unwrap(), &[5]);
}

#[tokio::test]
async fn changing_space_during_progress_cannot_redirect_upload_commit() {
    let (client, calls, server) = mock_upload_client(false).await;
    let client = Arc::new(client);
    let ui = client.clone();
    let result = upload_source(
        &client,
        "0",
        &MemoryUpload {
            name: "sample",
            data: b"12345",
        },
        &UploadOptions::default(),
        Arc::new(move |_| ui.set_account(|a| a.space_type = "family".into())),
        &TransferControl::new(),
    )
    .await;
    server.abort();
    assert!(client.is_family());
    assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
    assert_eq!(calls.commits.load(Ordering::SeqCst), 1);
    assert!(matches!(result, Ok(UploadOutcome::Completed(_))));
}

#[derive(Default)]
struct UploadCalls {
    fail_commit: std::sync::atomic::AtomicBool,
    wrong_part: std::sync::atomic::AtomicBool,
    duplicate_part: std::sync::atomic::AtomicBool,
    denied: std::sync::atomic::AtomicBool,
    inits: AtomicU64,
    commits: AtomicU64,
    commit_lazy: std::sync::atomic::AtomicBool,
    puts: std::sync::Mutex<Vec<(String, usize)>>,
    body_md5: std::sync::Mutex<Vec<(String, String)>>,
}

async fn mock_upload_client(
    existing: bool,
) -> (TianyiClient, Arc<UploadCalls>, tokio::task::JoinHandle<()>) {
    mock_upload_flag(serde_json::json!(u8::from(existing))).await
}

async fn mock_upload_flag(
    flag: serde_json::Value,
) -> (TianyiClient, Arc<UploadCalls>, tokio::task::JoinHandle<()>) {
    use crate::config::AppConfig;
    use crate::models::{AccountConfig, TokenInfo};
    let calls = Arc::new(UploadCalls::default());
    let tracked = calls.clone();

    // 简单 HTTP 服务：根据路径返回对应 JSON，PUT 上传分片返回 200
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{}", addr);
    let server_base = base.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            let calls = tracked.clone();
            let server_base = server_base.clone();
            let flag = flag.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                // 只读请求头（到 \r\n\r\n），避免等待 keep-alive 关闭连接
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                for _ in 0..65536 {
                    match sock.read(&mut byte).await {
                        Ok(0) => break,
                        Ok(_) => {
                            head.extend_from_slice(&byte);
                            if head.ends_with(b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let req = String::from_utf8_lossy(&head);
                let req_line = req.lines().next().unwrap_or("").to_string();
                let path = req_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                // 读取请求体（PUT 上传分片带有 Content-Length body），避免连接被中止
                if path.starts_with("/part") {
                    use md5::Digest;

                    let cl = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                        .and_then(|l| l.split(':').nth(1))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let mut remaining = cl;
                    let mut buf = [0u8; 8192];
                    let mut digest = Md5::new();
                    while remaining > 0 {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        digest.update(&buf[..n]);
                        remaining = remaining.saturating_sub(n);
                    }
                    assert_eq!(remaining, 0, "PUT body shorter than Content-Length");
                    let part = path.split('?').next().unwrap().to_owned();
                    calls.puts.lock().unwrap().push((part.clone(), cl));
                    calls
                        .body_md5
                        .lock()
                        .unwrap()
                        .push((part, hex::encode_upper(digest.finalize())));
                }

                let mut headers =
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                        .to_string();
                let body = if path.starts_with("/createFolder.action") {
                    let url = url::Url::parse(&format!("{server_base}{path}")).unwrap();
                    let query = url
                        .query_pairs()
                        .collect::<std::collections::HashMap<_, _>>();
                    match (&*query["parentFolderId"], &*query["folderName"]) {
                        ("ROOT", "资料") => r#"{"id":9007199254740993}"#.to_owned(),
                        ("9007199254740993", "A + B") => r#"{"id":"child"}"#.to_owned(),
                        ("child", "空目录") => r#"{"id":45}"#.to_owned(),
                        ("9007199254740993", "同级") => r#"{"id":46}"#.to_owned(),
                        _ => {
                            headers = headers.replace("200 OK", "400 Bad Request");
                            "invalid parentFolderId".to_owned()
                        }
                    }
                } else if path.starts_with("/person/initMultiUpload") {
                    calls.inits.fetch_add(1, Ordering::SeqCst);
                    serde_json::json!({
                        "code": "SUCCESS",
                        "data": {
                            "uploadFileId": "U1",
                            "fileDataExists": flag,
                            "uploadType": 0,
                            "uploadHost": ""
                        }
                    })
                    .to_string()
                } else if path.starts_with("/person/getMultiUploadUrls")
                    && calls.wrong_part.load(Ordering::SeqCst)
                {
                    format!(
                        r#"{{"uploadUrls":{{"partNumber_0":{{"requestURL":"{server_base}/part0"}},"partNumber_2":{{"requestURL":"{server_base}/part2"}}}}}}"#
                    )
                } else if path.starts_with("/person/getMultiUploadUrls")
                    && calls.duplicate_part.load(Ordering::SeqCst)
                {
                    serde_json::json!({
                        "uploadUrls": {
                            "partNumber_1": {"requestURL": format!("{server_base}/part1")},
                            "partNumber_01": {"requestURL": format!("{server_base}/part2")}
                        }
                    })
                    .to_string()
                } else if path.starts_with("/person/getMultiUploadUrls") {
                    format!(
                        r#"{{"code":"SUCCESS","uploadUrls":{{"partNumber_1":{{"requestURL":"{server_base}/part1","requestHeader":"a=b&c=d"}},"partNumber_2":{{"requestURL":"{server_base}/part2","requestHeader":"e=f"}}}}}}"#
                    )
                } else if path.starts_with("/part") && calls.denied.load(Ordering::SeqCst) {
                    headers = headers.replace("200 OK", "403 Forbidden");
                    "private response marker".to_owned()
                } else if path.starts_with("/part") {
                    r#""#.to_string()
                } else if path.starts_with("/person/commitMultiUploadFile") {
                    calls.commits.fetch_add(1, Ordering::SeqCst);
                    if req.contains("lazyCheck") {
                        calls.commit_lazy.store(true, Ordering::SeqCst);
                    }
                    if calls.fail_commit.load(Ordering::SeqCst) {
                        r#"{"code":"SUCCESS","unexpected":"private response marker"}"#.to_owned()
                    } else {
                        r#"{"code":"SUCCESS","file":{"userFileId":"F1","fileName":"mock.bin","fileSize":0,"fileMd5":"","createDate":""}}"#.to_string()
                    }
                } else {
                    r#"{"code":"FAIL","msg":"not found"}"#.to_string()
                };
                headers.push_str(&body.len().to_string());
                headers.push_str("\r\n\r\n");
                let _ = sock.write_all(headers.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });

    // 构造带会话 token 的客户端
    let config = AppConfig::default();
    let account = AccountConfig {
        token: TokenInfo {
            session_key: "SK".to_string(),
            session_secret: "0123456789abcdef".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut client = TianyiClient::new(config, account);
    client.api_base = base.clone();
    client.set_upload_base(&base);
    (client, calls, server)
}

#[tokio::test]
async fn nested_upload_preserves_parent_ids_and_total_progress() {
    let (client, _, server) = mock_upload_client(false).await;
    let temp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let root = temp.join("资料");
    std::fs::create_dir_all(root.join("A + B/空目录")).unwrap();
    std::fs::create_dir(root.join("同级")).unwrap();
    std::fs::write(root.join("A + B/a.txt"), b"abc").unwrap();
    std::fs::write(root.join("同级/b.txt"), b"12345").unwrap();
    let client = Arc::new(client);
    let ui = client.clone();
    let (report, seen) = collect_progress();
    let progress: ProgressCallback = Arc::new(move |bytes| {
        ui.set_account(|a| a.space_type = "family".into());
        report(bytes);
    });
    let result = upload_folder_recursive(
        &client,
        "ROOT",
        &root,
        &UploadOptions {
            rapid_upload: false,
            ..Default::default()
        },
        progress,
        &TransferControl::new(),
    )
    .await;
    server.abort();
    std::fs::remove_dir_all(temp).unwrap();
    assert!(client.is_family());
    assert_eq!(result.unwrap(), 2);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.last(), Some(&8));
    assert!(seen.windows(2).all(|w| w[0] <= w[1]));
}

/// 用本地 mock 服务跑通完整 upload() 流程，验证不会挂起/恐慌
#[tokio::test]
async fn test_upload_end_to_end_mock() {
    use std::io::Write;
    let (client, calls, server) = mock_upload_client(false).await;

    // 构造一个 2 分片的小文件（>1 分片才走分片路径）
    let dir = std::env::temp_dir();
    let file_path = dir.join(uuid::Uuid::new_v4().to_string());
    let mut f = std::fs::File::create(&file_path).unwrap();
    let data: Vec<u8> = (0..(10 * 1024 * 1024 + 7))
        .map(|i| (i % 253) as u8)
        .collect();
    f.write_all(&data).unwrap();
    drop(f);

    let opts = UploadOptions {
        rapid_upload: false,
        thread_count: 2,
        part_size: 10 * 1024 * 1024,
        ..Default::default()
    };
    let done = Arc::new(AtomicU64::new(0));
    let done_cb = done.clone();
    let progress: ProgressCallback = Arc::new(move |n| {
        done_cb.store(n, Ordering::SeqCst);
    });

    let commit = match upload(
        &client,
        "FOLDER",
        &file_path,
        &opts,
        progress,
        &TransferControl::new(),
    )
    .await
    .expect("upload should complete without hang")
    {
        UploadOutcome::Completed(commit) => commit,
        other => panic!("expected completed upload, got {other:?}"),
    };

    assert_eq!(commit.user_file_id, "F1");
    assert_eq!(done.load(Ordering::SeqCst), data.len() as u64);
    assert_eq!(
        calls.puts.lock().unwrap().len(),
        2,
        "both parts should be PUT"
    );
    assert!(
        !calls.commit_lazy.load(Ordering::SeqCst),
        "commit must NOT carry lazyCheck without fileMd5/sliceMd5"
    );

    assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
    assert_eq!(calls.commits.load(Ordering::SeqCst), 1);
    let mut actual = calls.puts.lock().unwrap().clone();
    actual.sort();
    assert_eq!(
        actual,
        [("/part1".into(), 10 * 1024 * 1024), ("/part2".into(), 7)]
    );
    let _ = std::fs::remove_file(&file_path);
    server.abort();
}

// -----------------------------------------------------------------
// 分片规划 / 下载前缀安全 / 暂停恢复取消
// -----------------------------------------------------------------

const MIB: u64 = 1024 * 1024;
const KIB_U: u64 = 1024;

#[test]
fn concurrency_respects_count_and_payload_limits_even_for_extreme_options() {
    assert_eq!(parallel_chunks(0, DEFAULT_CHUNK_SIZE), 1);
    assert_eq!(parallel_chunks(4, DEFAULT_CHUNK_SIZE), 4);
    assert_eq!(parallel_chunks(8, 20 * MIB), 8);
    assert_eq!(parallel_chunks(u32::MAX, 1), 8);
    assert_eq!(parallel_chunks(u32::MAX, 50 * MIB), 5);
    assert_eq!(parallel_chunks(u32::MAX, u64::MAX), 1);
    assert_eq!(chunk_size_or_default(0), DEFAULT_CHUNK_SIZE);
}

#[tokio::test]
async fn excessive_upload_parts_are_rejected_before_reading_or_initialization() {
    struct Unreadable;

    impl UploadSource for Unreadable {
        type Reader = &'static [u8];

        fn name(&self) -> &str {
            "oversized"
        }

        async fn size(&self) -> crate::Result<u64> {
            Ok(BODY_BUDGET + 1)
        }

        async fn open_at(&self, _: u64) -> crate::Result<Self::Reader> {
            panic!("invalid plan must not open the source")
        }
    }

    let (client, calls, server) = mock_upload_client(false).await;
    for part_size in [1, i64::MAX] {
        let opts = UploadOptions {
            part_size,
            ..Default::default()
        };
        let result = upload_source(
            &client,
            "0",
            &Unreadable,
            &opts,
            Arc::new(|_| panic!("unexpected progress")),
            &TransferControl::new(),
        )
        .await;
        assert!(matches!(result, Err(crate::Error::Transfer(_))));
    }
    server.abort();
    assert_eq!(calls.inits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ignored_range_returns_without_waiting_for_tail() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0; 1024];
        let _ = sock.read(&mut request).await.unwrap();
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\nabcdef")
            .await
            .unwrap();
        // 保持连接，但不发送窗口之后的数据。
        std::future::pending::<()>().await;
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        fetch_chunk_once(&test_client(), &url, 2, 3, 1000000, None),
    )
    .await;
    server.abort();
    assert_eq!(result.expect("不应等待整包").unwrap(), b"cde");
}

#[test]
fn chunk_ranges_can_start_without_materializing_the_file() {
    assert_eq!(
        chunk_ranges(u64::MAX, 0, 1).take(2).collect::<Vec<_>>(),
        [(0, 1), (1, 1)]
    );
}

#[test]
fn test_plan_chunks_coverage() {
    // 检查：升序、无重叠、无空洞、恰好覆盖 [start, file_size)
    fn check(file_size: u64, start: u64, chunk: u64) {
        let chunks = plan_chunks(file_size, start, chunk);
        let limit = if chunk == 0 {
            DEFAULT_CHUNK_SIZE
        } else {
            chunk
        };
        let mut next_offset = start;
        for (offset, len) in chunks.iter().copied() {
            assert_eq!(offset, next_offset, "分片必须严格升序且连续");
            assert!(len > 0, "分片长度必须 > 0");
            assert!(len <= limit, "分片长度不能超过 chunk_size");
            next_offset += len;
        }
        assert_eq!(
            next_offset,
            file_size.max(start),
            "必须恰好覆盖到文件末尾，不能有空洞或越界"
        );
    }

    check(10 * MIB + 1, 0, 4 * MIB);
    check(10 * MIB + 1, 4 * MIB, 4 * MIB);
    check(10 * MIB + 1, 10 * MIB, 4 * MIB);
    check(10 * MIB + 1, 10 * MIB + 1, 4 * MIB);
    check(1, 0, 4 * MIB);
    check(4 * MIB, 0, 4 * MIB);
    check(4 * MIB, 0, 0);

    // 具体分割结果
    assert_eq!(
        plan_chunks(10 * MIB + 1, 0, 4 * MIB),
        vec![(0, 4 * MIB), (4 * MIB, 4 * MIB), (8 * MIB, 2 * MIB + 1)]
    );
    assert_eq!(
        plan_chunks(10 * MIB + 1, 4 * MIB, 4 * MIB),
        vec![(4 * MIB, 4 * MIB), (8 * MIB, 2 * MIB + 1)]
    );

    // 边界：空文件 / 起点越界 / chunk_size == 0（按 4 MiB）
    assert!(plan_chunks(0, 0, 4 * MIB).is_empty());
    assert!(plan_chunks(0, 0, 0).is_empty());
    assert!(plan_chunks(100, 100, 4 * MIB).is_empty());
    assert!(plan_chunks(100, 200, 4 * MIB).is_empty());
    assert_eq!(
        plan_chunks(4 * MIB + 1, 0, 0),
        vec![(0, 4 * MIB), (4 * MIB, 1)]
    );
    assert_eq!(plan_chunks(10, 0, 4 * MIB), vec![(0, 10)]);
}

/// 测试用客户端（只用到 HTTP 层，不访问真实 API）
fn test_client() -> TianyiClient {
    use crate::config::AppConfig;
    use crate::models::{AccountConfig, TokenInfo};
    let account = AccountConfig {
        token: TokenInfo {
            session_key: "SK".to_string(),
            session_secret: "0123456789abcdef".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };
    TianyiClient::new(AppConfig::default(), account)
}

fn tmp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tianyi-dl-test-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn parse_range_header(req: &str) -> Option<(u64, u64)> {
    for line in req.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("range:") {
            let spec = rest.trim().strip_prefix("bytes=")?;
            let (a, b) = spec.split_once('-')?;
            return Some((a.trim().parse().ok()?, b.trim().parse().ok()?));
        }
    }
    None
}

/// 极简 HTTP 服务：支持 Range；`ignore_range` 为真时永远返回 200 整包
async fn spawn_range_server(
    data: Vec<u8>,
    ignore_range: bool,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let data = Arc::new(data);
    let handle = tokio::spawn(async move {
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            let data = data.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
                let req = String::from_utf8_lossy(&head).to_string();
                let (status, body) = match parse_range_header(&req) {
                    Some((s, e)) if !ignore_range => {
                        let s = (s as usize).min(data.len());
                        let e = ((e as usize) + 1).min(data.len());
                        ("206 Partial Content", data[s..e].to_vec())
                    }
                    _ => ("200 OK", data.as_ref().clone()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}

fn collect_progress() -> (ProgressCallback, Arc<std::sync::Mutex<Vec<u64>>>) {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let seen_cb = seen.clone();
    let cb: ProgressCallback = Arc::new(move |n| {
        seen_cb.lock().unwrap_or_else(|e| e.into_inner()).push(n);
    });
    (cb, seen)
}

/// 完整下载：分片按序落盘，进度单调递增，结束后 `.part` 被重命名为目标文件
#[tokio::test]
async fn test_download_completes_and_reports_monotonic_progress() {
    let size = 10 * MIB + 123;
    let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let (base, server) = spawn_range_server(data.clone(), false).await;
    let dir = tmp_dir("complete");
    let dest = dir.join("out.bin");
    let client = test_client();
    let opts = DownloadOptions {
        thread_count: 4,
        resume: true,
        chunk_size: MIB,
        // 这些既有用例验证的是暂停/续传/前缀不变量，不限速时行为必须与
        // 引入限速前逐字节一致
        rate: None,
    };
    let control = TransferControl::new();
    let (progress, seen) = collect_progress();

    let outcome = download_impl(
        &client,
        DownloadSource::Direct(&format!("{base}/dl")),
        size,
        &dest,
        &opts,
        progress,
        &control,
    )
    .await
    .expect("download ok");

    assert_eq!(outcome, DownloadOutcome::Completed);
    assert_eq!(std::fs::read(&dest).expect("read dest"), data);
    assert!(!mock_part(&dest, size).exists(), ".part 应已重命名");

    let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(
        seen.windows(2).all(|w| w[0] <= w[1]),
        "进度必须单调不减: {seen:?}"
    );
    assert_eq!(*seen.last().expect("至少上报一次进度"), size);

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn foreground_pause_keeps_prefix_and_returns_without_resume() {
    let data = b"abcdef";
    let (url, server) = spawn_range_server(data.to_vec(), false).await;
    let dir = tmp_dir("foreground-pause");
    let dest = dir.join("sample");
    let opts = DownloadOptions {
        chunk_size: 3,
        ..Default::default()
    };
    let control = TransferControl::for_foreground();
    let pauser = control.clone();
    let progress: ProgressCallback = Arc::new(move |n| {
        if n == 3 {
            assert!(pauser.pause());
        }
    });
    let client = test_client();
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        download_impl(
            &client,
            DownloadSource::Direct(&url),
            6,
            &dest,
            &opts,
            progress,
            &control,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(outcome, DownloadOutcome::Paused);
    assert_eq!(std::fs::read(mock_part(&dest, 6)).unwrap(), b"abc");
    assert!(!dest.exists());
    let resumed = download_impl(
        &client,
        DownloadSource::Direct(&url),
        6,
        &dest,
        &opts,
        Arc::new(|_| {}),
        &TransferControl::for_foreground(),
    )
    .await
    .unwrap();
    assert_eq!(resumed, DownloadOutcome::Completed);
    assert_eq!(std::fs::read(dest).unwrap(), data);
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

/// 暂停：同一个 future 挂起（不失败），`.part` 仍是合法前缀；恢复后继续跑完
#[tokio::test]
async fn test_download_pause_parks_then_resumes() {
    let size = 6 * MIB;
    let data: Vec<u8> = (0..size).map(|i| (i % 253) as u8).collect();
    let (base, server) = spawn_range_server(data.clone(), false).await;
    let dir = tmp_dir("pause");
    let dest = dir.join("out.bin");
    let client = test_client();
    let opts = DownloadOptions {
        thread_count: 2,
        resume: true,
        chunk_size: MIB,
        // 这些既有用例验证的是暂停/续传/前缀不变量，不限速时行为必须与
        // 引入限速前逐字节一致
        rate: None,
    };
    let control = TransferControl::new();
    let pauser = control.clone();
    // 只暂停一次：否则恢复后的下一次进度回调会把它再次按下
    let paused_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress: ProgressCallback = Arc::new(move |n| {
        if n >= MIB && !paused_once.swap(true, std::sync::atomic::Ordering::SeqCst) {
            pauser.pause();
        }
    });

    let url = format!("{base}/dl");
    let task_client = client.clone_for_transfer();
    let task_dest = dest.clone();
    let task_control = control.clone();
    let mut task = tokio::spawn(async move {
        download_impl(
            &task_client,
            DownloadSource::Direct(&url),
            size,
            &task_dest,
            &opts,
            progress,
            &task_control,
        )
        .await
    });

    // 等进度回调请求暂停，并确认 future 停在检查点上
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(control.state(), ControlState::Paused, "应已请求暂停");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut task)
            .await
            .is_err(),
        "暂停期间下载 future 必须保持 pending，而不是失败或返回"
    );

    // 暂停期间：没有最终文件，`.part` 必须是目标文件的合法前缀
    assert!(!dest.exists(), "暂停不应生成最终文件");
    let part = mock_part(&dest, size);
    let prefix = std::fs::read(&part).expect("暂停时应保留 .part");
    assert!(!prefix.is_empty());
    assert_eq!(
        prefix,
        data[..prefix.len()].to_vec(),
        ".part 在任何时刻都必须是目标文件的合法前缀"
    );

    // 恢复：同一个 future 接着跑完
    assert!(control.resume());
    let outcome = tokio::time::timeout(Duration::from_secs(60), task)
        .await
        .expect("恢复后应能完成")
        .expect("join ok")
        .expect("download ok");
    assert_eq!(outcome, DownloadOutcome::Completed);
    assert_eq!(std::fs::read(&dest).expect("read dest"), data);

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 取消：返回 Canceled、删除 `.part`、绝不留下最终文件
#[tokio::test]
async fn test_download_cancel_discards_part_file() {
    let size = 4 * MIB;
    let data: Vec<u8> = (0..size).map(|i| (i % 249) as u8).collect();
    let (base, server) = spawn_range_server(data, false).await;
    let dir = tmp_dir("cancel");
    let dest = dir.join("out.bin");
    let client = test_client();
    let opts = DownloadOptions {
        thread_count: 2,
        resume: true,
        chunk_size: MIB,
        // 这些既有用例验证的是暂停/续传/前缀不变量，不限速时行为必须与
        // 引入限速前逐字节一致
        rate: None,
    };
    let control = TransferControl::new();
    let canceler = control.clone();
    let progress: ProgressCallback = Arc::new(move |n| {
        if n >= MIB {
            canceler.cancel();
        }
    });

    let outcome = download_impl(
        &client,
        DownloadSource::Direct(&format!("{base}/dl")),
        size,
        &dest,
        &opts,
        progress,
        &control,
    )
    .await
    .expect("取消不是错误");
    assert_eq!(outcome, DownloadOutcome::Canceled);
    assert!(!dest.exists(), "取消不应产生最终文件");
    assert!(!mock_part(&dest, size).exists(), "取消必须删除 .part");

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 断点续传：从 `.part` 现有长度继续（长度不必与分片边界对齐）
#[tokio::test]
async fn test_download_resumes_from_existing_part_prefix() {
    let size = 4 * MIB + 7;
    let data: Vec<u8> = (0..size).map(|i| (i % 247) as u8).collect();
    let (base, server) = spawn_range_server(data.clone(), false).await;
    let dir = tmp_dir("resume");
    let dest = dir.join("out.bin");
    // 预置 3_000_000 字节的合法前缀（不是 chunk_size 的整数倍）
    let resume_from = 3_000_000u64;
    std::fs::write(mock_part(&dest, size), &data[..resume_from as usize]).expect("写 .part");

    let client = test_client();
    let opts = DownloadOptions {
        thread_count: 3,
        resume: true,
        chunk_size: MIB,
        // 这些既有用例验证的是暂停/续传/前缀不变量，不限速时行为必须与
        // 引入限速前逐字节一致
        rate: None,
    };
    let control = TransferControl::new();
    let (progress, seen) = collect_progress();

    let outcome = download_impl(
        &client,
        DownloadSource::Direct(&format!("{base}/dl")),
        size,
        &dest,
        &opts,
        progress,
        &control,
    )
    .await
    .expect("download ok");

    assert_eq!(outcome, DownloadOutcome::Completed);
    assert_eq!(std::fs::read(&dest).expect("read dest"), data);
    let first = seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .first()
        .copied()
        .expect("至少一次进度");
    assert!(
        first > resume_from,
        "必须从续传点继续（首次进度 {first} 应大于 {resume_from}）"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// `resume: false`：丢弃脏 `.part`，从头下载
#[tokio::test]
async fn test_download_without_resume_truncates_part() {
    let size = 2 * MIB + 5;
    let data: Vec<u8> = (0..size).map(|i| (i % 241) as u8).collect();
    let (base, server) = spawn_range_server(data.clone(), false).await;
    let dir = tmp_dir("noresume");
    let dest = dir.join("out.bin");
    // 脏临时文件：长度合法但内容是垃圾
    std::fs::write(mock_part(&dest, size), vec![0xFFu8; MIB as usize]).expect("写脏 .part");

    let client = test_client();
    let opts = DownloadOptions {
        thread_count: 2,
        resume: false,
        chunk_size: MIB,
        // 这些既有用例验证的是暂停/续传/前缀不变量，不限速时行为必须与
        // 引入限速前逐字节一致
        rate: None,
    };
    let progression = TransferControl::new();
    let outcome = download_impl(
        &client,
        DownloadSource::Direct(&format!("{base}/dl")),
        size,
        &dest,
        &opts,
        Arc::new(|_| {}),
        &progression,
    )
    .await
    .expect("download ok");

    assert_eq!(outcome, DownloadOutcome::Completed);
    assert_eq!(std::fs::read(&dest).expect("read dest"), data);

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 服务端忽略 Range 直接返回整包（200）时，按窗口截取，不能破坏前缀不变量
#[tokio::test]
async fn test_download_tolerates_server_ignoring_range() {
    let size = 3 * MIB + 11;
    let data: Vec<u8> = (0..size).map(|i| (i % 239) as u8).collect();
    let (base, server) = spawn_range_server(data.clone(), true).await;
    let dir = tmp_dir("norange");
    let dest = dir.join("out.bin");
    let client = test_client();
    let opts = DownloadOptions {
        thread_count: 2,
        resume: true,
        chunk_size: MIB,
        // 这些既有用例验证的是暂停/续传/前缀不变量，不限速时行为必须与
        // 引入限速前逐字节一致
        rate: None,
    };

    let outcome = download_impl(
        &client,
        DownloadSource::Direct(&format!("{base}/dl")),
        size,
        &dest,
        &opts,
        Arc::new(|_| {}),
        &TransferControl::new(),
    )
    .await
    .expect("download ok");
    assert_eq!(outcome, DownloadOutcome::Completed);
    assert_eq!(std::fs::read(&dest).expect("read dest"), data);

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 入口就是暂停态：立即让出，不联网、不创建任何文件
#[tokio::test]
async fn test_download_yields_immediately_when_paused_at_entry() {
    let dir = tmp_dir("paused-entry");
    let dest = dir.join("out.bin");
    let client = test_client();
    let control = TransferControl::new();
    assert!(control.pause());

    let outcome = download_impl(
        &client,
        DownloadSource::Direct("http://127.0.0.1:1/never"),
        1024,
        &dest,
        &DownloadOptions::default(),
        Arc::new(|_| {}),
        &control,
    )
    .await
    .expect("暂停不是错误");
    assert_eq!(outcome, DownloadOutcome::Paused);
    assert!(!dest.exists());
    assert!(!mock_part(&dest, 1024).exists());

    // 入口就是取消态：同样立即返回，且不留下任何文件
    let canceled = TransferControl::new();
    assert!(canceled.cancel());
    let outcome = tokio::time::timeout(
        Duration::from_millis(500),
        download_impl(
            &client,
            DownloadSource::Direct("http://127.0.0.1:1/never"),
            1024,
            &dest,
            &DownloadOptions::default(),
            Arc::new(|_| {}),
            &canceled,
        ),
    )
    .await
    .expect("取消态不应阻塞")
    .expect("取消不是错误");
    assert_eq!(outcome, DownloadOutcome::Canceled);
    assert!(!dest.exists());
    assert!(!mock_part(&dest, 1024).exists());

    let _ = std::fs::remove_dir_all(&dir);
}

// -----------------------------------------------------------------
// 限速
// -----------------------------------------------------------------

/// 端到端：mock 服务下对同一份数据做「不限速 vs 限速」两次下载，
/// 限速那次耗时必须 ≥ 字节数 / 速率。
///
/// 这是**强断言**（下界）：tokio 定时器不会提前到期，所以下界方向永不为假；
/// 反过来「限速一定比不限速慢」也用实际耗时比较了，避免出现「两边一样快
/// 但下界恰好蒙混过关」的情况。本用例吃真实时间约 0.5 s。
#[tokio::test]
async fn test_download_throttled_slower_than_unthrottled() {
    let size = 2 * MIB;
    let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let (base, server) = spawn_range_server(data.clone(), false).await;
    let url = format!("{base}/dl");
    let client = test_client();
    let dir = tmp_dir("throttle");

    // 对照组：不限速（rate: None 时必须零额外开销）
    let free_dest = dir.join("free.bin");
    let free_opts = DownloadOptions {
        thread_count: 2,
        resume: true,
        chunk_size: MIB,
        rate: None,
    };
    let free_start = std::time::Instant::now();
    let outcome = download_impl(
        &client,
        DownloadSource::Direct(&url),
        size,
        &free_dest,
        &free_opts,
        Arc::new(|_| {}),
        &TransferControl::new(),
    )
    .await
    .expect("不限速下载应完成");
    let free_elapsed = free_start.elapsed();
    assert_eq!(outcome, DownloadOutcome::Completed);
    assert_eq!(std::fs::read(&free_dest).expect("read free"), data);

    // 实验组：2 MiB @ 4 MiB/s → 至少 500 ms
    let rate = 4 * MIB;
    let slow_dest = dir.join("slow.bin");
    let slow_opts = DownloadOptions {
        thread_count: 2,
        resume: true,
        chunk_size: MIB,
        rate: crate::ratelimit::bucket_for(rate),
    };
    let slow_start = std::time::Instant::now();
    let outcome = download_impl(
        &client,
        DownloadSource::Direct(&url),
        size,
        &slow_dest,
        &slow_opts,
        Arc::new(|_| {}),
        &TransferControl::new(),
    )
    .await
    .expect("限速下载应完成");
    let slow_elapsed = slow_start.elapsed();
    assert_eq!(outcome, DownloadOutcome::Completed);
    assert_eq!(
        std::fs::read(&slow_dest).expect("read slow"),
        data,
        "限速不能改变落盘的字节"
    );

    let lower_bound = Duration::from_secs_f64(size as f64 / rate as f64);
    assert!(
        slow_elapsed >= lower_bound,
        "限速下载耗时 {slow_elapsed:?} 必须 ≥ 字节数/速率 {lower_bound:?}"
    );
    assert!(
        slow_elapsed > free_elapsed,
        "限速必须真的比不限速慢：限速 {slow_elapsed:?} vs 不限速 {free_elapsed:?}"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 上传侧节流点：分片按 64 KiB 一步读、每步向共享桶租借，
/// 因此读一个分片的耗时 ≥ 分片字节数 / 速率，且读到的内容不变。
#[tokio::test]
async fn test_upload_read_is_throttled() {
    use md5::Digest;

    let dir = tmp_dir("upload-throttle");
    let path = dir.join("part.bin");
    let len = 512 * KIB_U;
    let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &data).expect("写测试文件");

    // 不限速：直通路径
    let digest = Md5::digest(&data).into();
    let free = read_part_throttled(
        path.as_path(),
        0..len,
        len,
        digest,
        None,
        &TransferControl::new(),
    )
    .await
    .expect("不限速读取");
    assert_eq!(free, data);

    // 限速 2 MiB/s：512 KiB 至少 250 ms
    let rate = crate::ratelimit::bucket_for(2 * MIB);
    let start = std::time::Instant::now();
    let slow = read_part_throttled(
        path.as_path(),
        0..len,
        len,
        digest,
        rate.as_deref(),
        &TransferControl::new(),
    )
    .await
    .expect("限速读取");
    let elapsed = start.elapsed();
    assert_eq!(slow, data, "限速不能改变读到的数据");

    let lower_bound = Duration::from_millis(250);
    assert!(
        elapsed >= lower_bound,
        "读 512 KiB @ 2 MiB/s 至少 {lower_bound:?}，实测 {elapsed:?}"
    );

    // 非零偏移也要正确：从 64 KiB 处读 64 KiB
    let expected = &data[KIB_U as usize..2 * KIB_U as usize];
    let tail = read_part_throttled(
        path.as_path(),
        KIB_U..2 * KIB_U,
        len,
        Md5::digest(expected).into(),
        None,
        &TransferControl::new(),
    )
    .await
    .expect("带偏移读取");
    assert_eq!(tail, data[KIB_U as usize..2 * KIB_U as usize].to_vec());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn validates_reported_ranges_before_writing_any_bytes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (header, valid) in [
        ("bytes 2-4/6", true),
        ("bytes 2-4/*", true),
        ("bytes 0-2/6", false),
        ("bytes 2-5/6", false),
        ("bytes 2-4/7", false),
        ("bytes 2-4/4", false),
        ("bytes x-y/6", false),
        ("bytes 2-4/6\r\nContent-Range: bytes 0-2/6", false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0; 1024];
            let _ = sock.read(&mut req).await.unwrap();
            let response = format!("HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: {header}\r\n\r\ncde");
            sock.write_all(response.as_bytes()).await.unwrap();
        });
        let result = fetch_chunk_once(&test_client(), &url, 2, 3, 6, None).await;
        server.await.unwrap();
        if valid {
            assert_eq!(result.unwrap(), b"cde");
        } else {
            assert!(matches!(result, Err(crate::Error::Transfer(_))), "{header}");
        }
    }
}

#[tokio::test]
async fn rapid_miss_reuses_init_and_empty_source_sends_no_extra_bytes() {
    let (client, calls, server) = mock_upload_client(false).await;
    let dir = tmp_dir("empty-upload");
    let file = dir.join("empty");
    std::fs::write(&file, b"").unwrap();
    let result = upload(
        &client,
        "0",
        &file,
        &UploadOptions::default(),
        Arc::new(|n| assert_eq!(n, 0)),
        &TransferControl::new(),
    )
    .await;
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        matches!(result, Ok(UploadOutcome::Completed(_))),
        "{result:?}"
    );
    assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
    assert_eq!(calls.commits.load(Ordering::SeqCst), 1);
    assert_eq!(&*calls.puts.lock().unwrap(), &[("/part1".into(), 0)]);
}

#[tokio::test]
async fn legacy_init_without_a_rapid_flag_still_requires_upload() {
    let body = r#"{"data":{"uploadFileId":"plain"}}"#;
    let (base, server) = crate::client::scripted_server(vec![body]).await;
    let client = test_client();
    client.set_upload_base(&base);
    let hash = crypto::md5_hex(b"abc");
    let parts = std::slice::from_ref(&hash);
    let init = init_multipart_upload(&client, "0", "sample", 3, &hash, parts, 3)
        .await
        .unwrap();
    assert_eq!(init.file_data_exists, 0);
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn invalid_rapid_upload_flags_cannot_skip_put_and_trigger_commit() {
    for flag in [
        serde_json::json!(4_294_967_297_i64),
        serde_json::json!(-4_294_967_295_i64),
        serde_json::json!(u64::MAX),
        serde_json::json!(1.5),
    ] {
        let (client, calls, server) = mock_upload_flag(flag).await;
        let result = upload_source(
            &client,
            "0",
            &MemoryUpload {
                name: "sample",
                data: b"abc",
            },
            &UploadOptions::default(),
            Arc::new(|_| panic!("unexpected progress")),
            &TransferControl::new(),
        )
        .await;
        server.abort();
        assert!(matches!(result, Err(crate::Error::Api(_))));
        assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
        assert!(calls.puts.lock().unwrap().is_empty());
        assert_eq!(calls.commits.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn duplicate_numeric_authorizations_never_select_an_arbitrary_url() {
    let (client, calls, server) = mock_upload_client(false).await;
    calls.duplicate_part.store(true, Ordering::SeqCst);
    let result = upload_source(
        &client,
        "0",
        &MemoryUpload {
            name: "sample",
            data: b"abc",
        },
        &UploadOptions::default(),
        Arc::new(|_| panic!("unexpected progress")),
        &TransferControl::new(),
    )
    .await;
    server.abort();
    assert!(matches!(result, Err(crate::Error::Api(_))));
    assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
    assert!(calls.puts.lock().unwrap().is_empty());
    assert_eq!(calls.commits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn failed_commit_wrong_authorization_and_denied_put_are_not_replayed() {
    let dir = tmp_dir("no-replay");
    let file = dir.join("sample");
    std::fs::write(&file, b"123").unwrap();
    for (bad_commit, wrong_part, denied) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let (client, calls, server) = mock_upload_client(bad_commit).await;
        calls.fail_commit.store(bad_commit, Ordering::SeqCst);
        calls.wrong_part.store(wrong_part, Ordering::SeqCst);
        calls.denied.store(denied, Ordering::SeqCst);
        let error = upload(
            &client,
            "0",
            &file,
            &UploadOptions::default(),
            Arc::new(|_| panic!("unexpected progress")),
            &TransferControl::new(),
        )
        .await
        .unwrap_err();
        server.abort();
        assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
        assert_eq!(calls.commits.load(Ordering::SeqCst), u64::from(bad_commit));
        assert_eq!(calls.puts.lock().unwrap().len(), usize::from(denied));
        assert!(!error.to_string().contains("private response marker"));
        if denied {
            assert!(matches!(
                error,
                crate::Error::HttpStatus { status: 403, .. }
            ));
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn memory_source_uses_the_same_multipart_protocol_and_exact_tail() {
    let source = MemoryUpload {
        name: "sample",
        data: b"123456789",
    };
    let (client, calls, server) = mock_upload_client(false).await;
    let opts = UploadOptions {
        part_size: 5,
        thread_count: 2,
        ..Default::default()
    };
    let (progress, seen) = collect_progress();
    let result = upload_source(
        &client,
        "0",
        &source,
        &opts,
        progress,
        &TransferControl::new(),
    )
    .await;
    server.abort();
    assert!(
        matches!(result, Ok(UploadOutcome::Completed(_))),
        "{result:?}"
    );
    let mut puts = calls.puts.lock().unwrap().clone();
    puts.sort();
    assert_eq!(puts, [("/part1".into(), 5), ("/part2".into(), 4)]);
    let mut payloads = calls.body_md5.lock().unwrap().clone();
    payloads.sort();
    let expected = [
        (String::from("/part1"), crypto::md5_hex(b"12345")),
        (String::from("/part2"), crypto::md5_hex(b"6789")),
    ];
    assert_eq!(payloads, expected);
    assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
    assert_eq!(calls.commits.load(Ordering::SeqCst), 1);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.last(), Some(&9));
    assert!(seen.windows(2).all(|p| p[0] <= p[1]));
}

#[tokio::test]
async fn source_digests_follow_exact_part_boundaries_and_reject_size_drift() {
    use sha1::{Digest, Sha1};
    let bytes = vec![42u8; MIB as usize + 13];
    let source = MemoryUpload {
        name: "data",
        data: &bytes,
    };
    let control = TransferControl::new();
    for size in [13, MIB as usize + 5, bytes.len()] {
        let piece_size = MIB as usize + 5;
        let data = &bytes[..size];
        let source = MemoryUpload { name: "data", data };
        let digests = compute_md5s(&source, size as u64, piece_size as u64, true, &control)
            .await
            .unwrap();
        assert_eq!(digests.whole, crypto::md5_hex(data));
        assert_eq!(
            digests.parts,
            data.chunks(piece_size)
                .map(crypto::md5_hex)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            digests.piece_sha1s,
            data.chunks(piece_size)
                .flat_map(Sha1::digest)
                .collect::<Vec<_>>()
        );
    }
    for size in [bytes.len() - 1, bytes.len() + 1] {
        assert!(compute_md5s(&source, size as u64, MIB, false, &control)
            .await
            .is_err());
    }
    let digests = compute_md5s(&source, bytes.len() as u64, MIB, false, &control)
        .await
        .unwrap();
    assert!(digests.piece_sha1s.is_empty());
    assert!(source.open_at(u64::MAX).await.is_err());
}

#[tokio::test]
async fn legacy_prefixes_are_migrated_only_after_comparison() {
    let data = b"123456789";
    let (base, server) = spawn_range_server(data.to_vec(), false).await;
    let client = test_client();
    let dir = tmp_dir("legacy-prefix");
    let dest = dir.join("a.bin");
    let legacy = dest.with_extension("download.part");
    let other = dir.join("a.jpg");
    assert_ne!(mock_part(&dest, 9), mock_part(&other, 9));
    assert_ne!(mock_part(&dest, 9), legacy);
    let opts = DownloadOptions {
        chunk_size: 3,
        ..Default::default()
    };
    for (prefix, migrate) in [
        (b"wrong".as_slice(), false),
        (b"12345", true),
        (b"123456789", true),
        (b"oversized-data", false),
    ] {
        std::fs::write(&legacy, prefix).unwrap();
        let (progress, seen) = collect_progress();
        let outcome = download_impl(
            &client,
            DownloadSource::Direct(&base),
            data.len() as u64,
            &dest,
            &opts,
            progress,
            &TransferControl::new(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, DownloadOutcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        if migrate {
            assert!(!legacy.exists());
            assert!(seen.lock().unwrap()[0] > prefix.len() as u64 || prefix.len() == data.len());
        } else {
            assert_eq!(std::fs::read(&legacy).unwrap(), prefix);
            assert_eq!(seen.lock().unwrap()[0], 3);
        }
        assert!(!mock_part(&dest, 9).exists());
    }
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn canceled_migration_keeps_the_legacy_file_intact() {
    let dir = tmp_dir("legacy-cancel");
    let dest = dir.join("same.txt");
    let legacy = dest.with_extension("download.part");
    std::fs::write(&legacy, b"abc").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let control = TransferControl::new();
    let cancel = control.clone();
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = [0; 1024];
        let _ = sock.read(&mut req).await.unwrap();
        cancel.cancel();
        sock.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 0-2/6\r\n\r\nabc").await.unwrap();
    });
    let result = download_impl(
        &test_client(),
        DownloadSource::Direct(&url),
        6,
        &dest,
        &DownloadOptions::default(),
        Arc::new(|_| panic!("unverified prefix")),
        &control,
    )
    .await;
    server.await.unwrap();
    assert_eq!(result.unwrap(), DownloadOutcome::Canceled);
    assert_eq!(std::fs::read(&legacy).unwrap(), b"abc");
    assert!(!mock_part(&dest, 6).exists());
    assert!(!dest.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

fn mock_part(dest: &std::path::Path, size: u64) -> PathBuf {
    part_path_of(dest, &test_client(), &DownloadSource::Direct("test"), size)
}

#[test]
fn resume_paths_are_bound_to_cloud_identity_and_version() {
    let client = test_client();
    let dest = PathBuf::from("a".repeat(240));
    let mut file = crate::FileObject {
        id: "1".into(),
        md5: "version-a".into(),
        ..Default::default()
    };
    let part = |file: &crate::FileObject, size| {
        part_path_of(&dest, &client, &DownloadSource::Cloud(file), size)
    };
    client.set_account(|a| a.username = "first".into());
    let original = part(&file, 3);
    assert!(original.file_name().unwrap().len() < 100);
    assert_eq!(original, part(&file, 3));
    assert_ne!(original, part(&file, 4));
    file.id = "2".into();
    assert_ne!(original, part(&file, 3));
    file.id = "1".into();
    file.md5 = "version-b".into();
    assert_ne!(original, part(&file, 3));
    file.md5 = "version-a".into();
    client.set_account(|a| a.username = "second".into());
    assert_ne!(original, part(&file, 3));
    client.set_account(|a| {
        a.username = "first".into();
        a.space_type = "family".into();
        a.family_id = "one".into();
    });
    let family = part(&file, 3);
    assert_ne!(original, family);
    client.set_account(|a| a.family_id = "two".into());
    assert_ne!(family, part(&file, 3));
}
