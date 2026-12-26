use super::*;

#[tokio::test]
async fn negative_cloud_size_never_creates_or_replaces_a_target() {
    let mut client = test_client();
    client.api_base = "http://127.0.0.1:1".into();
    let dir = tmp_dir("negative-size");
    let existing = dir.join("existing");
    std::fs::write(&existing, b"keep").unwrap();
    let absent = dir.join("absent").join("result");
    for (size, dest) in [(-1, &existing), (i64::MIN, &absent)] {
        let file = crate::FileObject {
            id: "fixed".into(),
            size,
            ..Default::default()
        };
        let result = download(
            &client,
            &file,
            dest,
            &DownloadOptions::default(),
            Arc::new(|_| panic!("unexpected progress")),
            &TransferControl::new(),
        )
        .await;
        assert!(matches!(result, Err(crate::Error::InvalidRequest(_))));
    }
    assert_eq!(std::fs::read(existing).unwrap(), b"keep");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

    let empty = crate::FileObject {
        id: "empty".into(),
        md5: crypto::md5_hex(b""),
        ..Default::default()
    };
    let outcome = download(
        &client,
        &empty,
        &absent,
        &DownloadOptions::default(),
        Arc::new(|n| assert_eq!(n, 0)),
        &TransferControl::new(),
    )
    .await
    .unwrap();
    assert_eq!(outcome, DownloadOutcome::Completed);
    assert_eq!(std::fs::metadata(absent).unwrap().len(), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

async fn denied_range(status: u16) -> (String, tokio::task::JoinHandle<Option<(u64, u64)>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(sock.read_u8().await.unwrap());
            assert!(request.len() < 65536);
        }
        let response = format!("HTTP/1.1 {status} Denied\r\nContent-Length: 0\r\n\r\n");
        sock.write_all(response.as_bytes()).await.unwrap();
        parse_range_header(&String::from_utf8_lossy(&request))
    });
    (url, server)
}

#[tokio::test]
async fn expired_link_resumes_only_missing_bytes_with_the_same_checksum() {
    let (old, denied) = denied_range(403).await;
    let (fresh, server) = spawn_range_server(b"abcdef".to_vec(), false).await;
    let links = std::sync::Mutex::new([old, fresh].into());
    let digest = crypto::md5_hex(b"abcdef");
    let source = DownloadSource::Rotating(&links, &digest);
    let dir = tmp_dir("renew-link");
    let dest = dir.join("out");
    let client = test_client();
    let part = part_path_of(&dest, &client, &source, 6);
    std::fs::write(&part, b"abc").unwrap();
    let outcome = download_impl(
        &client,
        source,
        6,
        &dest,
        &DownloadOptions::default(),
        Arc::new(|n| assert_eq!(n, 6)),
        &TransferControl::new(),
    )
    .await
    .unwrap();
    server.abort();
    assert_eq!(denied.await.unwrap(), Some((3, 5)));
    assert!(links.lock().unwrap().is_empty());
    assert_eq!(outcome, DownloadOutcome::Completed);
    assert_eq!(std::fs::read(dest).unwrap(), b"abcdef");
    assert!(!part.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn unchanged_link_or_not_found_is_never_replayed() {
    let dir = tmp_dir("no-link-replay");
    let dest = dir.join("out");
    for status in [403, 404] {
        let (url, server) = denied_range(status).await;
        let links = std::sync::Mutex::new([url.clone(), url].into());
        let error = download_impl(
            &test_client(),
            DownloadSource::Rotating(&links, ""),
            3,
            &dest,
            &DownloadOptions::default(),
            Arc::new(|_| panic!("unexpected progress")),
            &TransferControl::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.http_status(), Some(status));
        assert_eq!(server.await.unwrap(), Some((0, 2)));
        assert_eq!(links.lock().unwrap().len(), usize::from(status == 404));
        assert!(!dest.exists());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn repeated_denial_never_requests_a_third_link() {
    let (old, first) = denied_range(401).await;
    let (fresh, second) = denied_range(403).await;
    let links = std::sync::Mutex::new([old, fresh, "unused".into()].into());
    let source = DownloadSource::Rotating(&links, "");
    let dir = tmp_dir("renew-denied");
    let dest = dir.join("out");
    let client = test_client();
    let part = part_path_of(&dest, &client, &source, 6);
    std::fs::write(&part, b"abc").unwrap();
    let error = download_impl(
        &client,
        source,
        6,
        &dest,
        &DownloadOptions::default(),
        Arc::new(|_| panic!("unexpected progress")),
        &TransferControl::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.http_status(), Some(403));
    assert_eq!(first.await.unwrap(), Some((3, 5)));
    assert_eq!(second.await.unwrap(), Some((3, 5)));
    assert_eq!(links.lock().unwrap().len(), 1);
    assert_eq!(std::fs::read(part).unwrap(), b"abc");
    assert!(!dest.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn ignored_range_must_report_a_consistent_whole_file_length() {
    let (url, server) = spawn_range_server(b"abcdef".to_vec(), true).await;
    for expected_size in [5, 7] {
        let result = fetch_chunk_once(&test_client(), &url, 2, 3, expected_size, None).await;
        assert!(matches!(result, Err(crate::Error::Transfer(_))));
    }
    server.abort();
}

#[tokio::test]
async fn invalid_windows_are_rejected_before_network_io() {
    for (offset, len) in [(2, 0), (4, 3), (u64::MAX, 1)] {
        let result = fetch_chunk_once(&test_client(), "invalid", offset, len, 6, None).await;
        assert!(matches!(result, Err(crate::Error::Transfer(_))));
    }
}

#[tokio::test]
async fn compressed_or_misplaced_whole_responses_cannot_be_sliced_as_plain_bytes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for header in ["Content-Encoding: gzip", "Content-Range: bytes 1-5/6"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0; 1024];
            let _ = sock.read(&mut req).await.unwrap();
            let body = format!("HTTP/1.1 200 OK\r\nContent-Length: 6\r\n{header}\r\n\r\nabcdef");
            sock.write_all(body.as_bytes()).await.unwrap();
        });
        let result = fetch_chunk_once(&test_client(), &url, 2, 3, 6, None).await;
        server.await.unwrap();
        assert!(matches!(result, Err(crate::Error::Transfer(_))));
    }
}

/// 单路上传的进度回调位于两个分片之间，确定性地改变第二片的来源。
async fn assert_rewritten_tail_is_rejected(replacement: &'static [u8]) {
    let (client, calls, server) = mock_upload_client(false).await;
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("source");
    std::fs::write(&path, b"abcdef").unwrap();
    let edit = path.clone();
    let options = UploadOptions {
        part_size: 3,
        thread_count: 1,
        ..Default::default()
    };
    let result = upload(
        &client,
        "0",
        &path,
        &options,
        Arc::new(move |n| {
            assert_eq!(n, 3);
            std::fs::write(&edit, replacement).unwrap();
        }),
        &TransferControl::new(),
    )
    .await;
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(result.is_err());
    assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
    assert_eq!(&*calls.puts.lock().unwrap(), &[("/part1".into(), 3)]);
    assert_eq!(calls.commits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn truncated_source_cannot_reach_commit() {
    assert_rewritten_tail_is_rejected(b"abcde").await;
}

#[tokio::test]
async fn replaced_or_extended_source_cannot_reach_put_or_commit() {
    assert_rewritten_tail_is_rejected(b"abcXYZ").await;
    assert_rewritten_tail_is_rejected(b"abcdefg").await;
}

#[tokio::test]
async fn rapid_hit_rechecks_size_without_rereading_data() {
    struct Extended {
        size: AtomicU64,
        reads: AtomicU64,
    }

    impl UploadSource for Extended {
        type Reader = &'static [u8];

        fn name(&self) -> &str {
            "extended"
        }

        async fn size(&self) -> crate::Result<u64> {
            Ok(self.size.fetch_add(1, Ordering::SeqCst))
        }

        async fn open_at(&self, offset: u64) -> crate::Result<Self::Reader> {
            assert_eq!(offset, 0);
            assert_eq!(self.reads.fetch_add(1, Ordering::SeqCst), 0);
            Ok(b"abc")
        }
    }

    let (client, calls, server) = mock_upload_client(true).await;
    let result = upload_source(
        &client,
        "0",
        &Extended {
            size: AtomicU64::new(3),
            reads: AtomicU64::new(0),
        },
        &UploadOptions::default(),
        Arc::new(|_| panic!("unexpected progress")),
        &TransferControl::new(),
    )
    .await;
    server.abort();
    assert!(matches!(result, Err(crate::Error::Transfer(_))));
    assert_eq!(calls.inits.load(Ordering::SeqCst), 1);
    assert!(calls.puts.lock().unwrap().is_empty());
    assert_eq!(calls.commits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn corrupt_complete_prefix_cannot_replace_an_existing_destination() {
    let mut client = test_client();
    client.api_base = "http://127.0.0.1:1".into();
    let dir = tmp_dir("corrupt-prefix");
    let dest = dir.join("result");
    let file = crate::FileObject {
        id: "fixed".into(),
        size: 5,
        md5: crypto::md5_hex(b"ready"),
        ..Default::default()
    };
    let part = part_path_of(&dest, &client, &DownloadSource::Cloud(&file), 5);
    std::fs::write(&dest, b"keep").unwrap();
    std::fs::write(&part, b"wrong").unwrap();
    let result = download(
        &client,
        &file,
        &dest,
        &DownloadOptions::default(),
        Arc::new(|_| panic!("unexpected progress")),
        &TransferControl::new(),
    )
    .await;
    assert!(matches!(result, Err(crate::Error::Transfer(_))));
    assert_eq!(std::fs::read(&dest).unwrap(), b"keep");
    assert!(!part.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn hard_linked_prefix_is_never_truncated_or_published() {
    let dir = tmp_dir("hard-linked-prefix");
    let dest = dir.join("result");
    let other = dir.join("other");
    let part = mock_part(&dest, 0);
    std::fs::write(&other, b"keep").unwrap();
    std::fs::hard_link(&other, &part).unwrap();
    let result = download_impl(
        &test_client(),
        DownloadSource::Direct("invalid"),
        0,
        &dest,
        &DownloadOptions::default(),
        Arc::new(|_| panic!("unexpected progress")),
        &TransferControl::new(),
    )
    .await;
    assert!(matches!(result, Err(crate::Error::Transfer(_))));
    assert_eq!(std::fs::read(other).unwrap(), b"keep");
    assert_eq!(std::fs::read(part).unwrap(), b"keep");
    assert!(!dest.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn hard_linked_legacy_prefix_is_skipped_even_if_its_bytes_match() {
    let dir = tmp_dir("hard-linked-legacy");
    let dest = dir.join("result.txt");
    let legacy = dest.with_extension("download.part");
    let other = dir.join("other");
    std::fs::write(&other, b"abc").unwrap();
    std::fs::hard_link(&other, &legacy).unwrap();
    let (url, server) = spawn_range_server(b"abcdef".to_vec(), false).await;
    let result = download_impl(
        &test_client(),
        DownloadSource::Direct(&url),
        6,
        &dest,
        &DownloadOptions::default(),
        Arc::new(|_| {}),
        &TransferControl::new(),
    )
    .await;
    server.abort();
    assert_eq!(result.unwrap(), DownloadOutcome::Completed);
    assert_eq!(std::fs::read(dest).unwrap(), b"abcdef");
    assert_eq!(std::fs::read(other).unwrap(), b"abc");
    assert_eq!(std::fs::read(legacy).unwrap(), b"abc");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn complete_prefix_is_published_offline_with_or_without_a_digest() {
    let mut client = test_client();
    client.api_base = "http://127.0.0.1:1".into();
    let dir = tmp_dir("offline-publish");
    let dest = dir.join("result");
    let data = b"ready";
    for md5 in [
        String::new(),
        "opaque-version".to_owned(),
        crypto::md5_hex(data).to_ascii_lowercase(),
    ] {
        let file = crate::FileObject {
            id: "fixed".into(),
            size: data.len() as i64,
            md5,
            ..Default::default()
        };
        let size = data.len() as u64;
        let part = part_path_of(&dest, &client, &DownloadSource::Cloud(&file), size);
        std::fs::write(&part, data).unwrap();
        let (progress, seen) = collect_progress();
        let outcome = download(
            &client,
            &file,
            &dest,
            &DownloadOptions::default(),
            progress,
            &TransferControl::new(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, DownloadOutcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(&*seen.lock().unwrap(), &[size]);
        assert!(!part.exists());
    }
    std::fs::remove_dir_all(dir).unwrap();
}
