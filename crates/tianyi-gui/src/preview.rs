//! GUI 临时预览下载与文件生命周期。无 Slint 依赖，不与只读挂载共享磁盘内容。
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tianyi_core::models::FileObject;
use tokio::io::{AsyncWriteExt, BufWriter};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PreviewKey {
    id: String,
    name: String,
    size: i64,
    md5: String,
    modified: String,
}

impl PreviewKey {
    pub(crate) fn from_file(file: FileObject) -> Option<Self> {
        // 只有文件名或文件 id 无法区分同名文件、同一文件的新版本。
        if file.id.is_empty() || (file.md5.is_empty() && file.last_op_time.is_empty()) {
            return None;
        }
        Some(Self {
            id: file.id,
            name: file.name,
            size: file.size,
            md5: file.md5,
            modified: file.last_op_time,
        })
    }
}

pub(crate) struct PreviewFile {
    key: Option<PreviewKey>,
    pub(crate) path: PathBuf,
    original: Option<PreviewStamp>,
}

#[derive(PartialEq, Eq)]
struct PreviewStamp {
    size: u64,
    modified: std::time::SystemTime,
    created: Option<std::time::SystemTime>,
}

fn preview_stamp(path: &Path) -> Option<PreviewStamp> {
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(PreviewStamp {
        size: metadata.len(),
        modified: metadata.modified().ok()?,
        created: metadata.created().ok(),
    })
}

impl PreviewFile {
    pub(crate) fn new(key: Option<PreviewKey>, path: PathBuf) -> Self {
        let original = preview_stamp(&path);
        Self {
            key,
            path,
            original,
        }
    }

    fn size(&self) -> u64 {
        self.original.as_ref().map_or(0, |m| m.size)
    }

    fn unchanged(&self) -> bool {
        self.original.is_some() && preview_stamp(&self.path) == self.original
    }

    pub(crate) fn verify_size(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.original.is_some(), "File metadata unavailable");
        if let Some(key) = &self.key {
            anyhow::ensure!(
                key.size <= 0 || key.size as u64 == self.size(),
                "Unexpected size: {}/{}",
                self.size(),
                key.size
            );
        }
        Ok(())
    }
}

impl Drop for PreviewFile {
    fn drop(&mut self) {
        // 若外部程序已保存编辑、替换文件或元数据不可读，保留用户副本。
        if self.unchanged() {
            remove_preview(&self.path);
        }
    }
}

fn remove_preview(path: &Path) {
    // 仅移除本次创建的文件和空目录，保留外部程序创建的其它文件。
    let _ = std::fs::remove_file(path);
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

#[derive(Default)]
pub(crate) struct PreviewCache(VecDeque<Arc<PreviewFile>>);

impl PreviewCache {
    pub(crate) fn find(&mut self, key: Option<&PreviewKey>) -> Option<Arc<PreviewFile>> {
        let key = key?;
        let index = self
            .0
            .iter()
            .position(|item| item.key.as_ref() == Some(key))?;
        let item = self.0.remove(index)?;
        if !item.unchanged() {
            return None;
        }
        self.0.push_back(Arc::clone(&item));
        Some(item)
    }

    pub(crate) fn remember(&mut self, file: Arc<PreviewFile>) {
        // 至少保留刚交给系统程序的文件，即使它本身已超过缓存预算。
        const LIMIT: u64 = 512 * 1024 * 1024;
        let mut bytes = self
            .0
            .iter()
            .fold(file.size(), |sum, f| sum.saturating_add(f.size()));
        while self.0.len() >= 8 || bytes > LIMIT {
            let Some(old) = self.0.pop_front() else { break };
            bytes = bytes.saturating_sub(old.size());
        }
        self.0.push_back(file);
    }
}

struct PartialPreview(PathBuf);

impl Drop for PartialPreview {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            remove_preview(&self.0);
        }
    }
}

/// 分块写入独占的临时目录。失败、取消或响应截断都只留下可回收的临时文件，
/// 只有在完整写入后才发布最终路径。成功路径由 PreviewFile 接管。
pub(crate) async fn download_preview(
    client: &reqwest::Client,
    url: &str,
    name: &str,
    temp_root: &Path,
) -> anyhow::Result<PathBuf> {
    let mut resp = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)?;
    anyhow::ensure!(
        resp.status() == reqwest::StatusCode::OK,
        "HTTP {}",
        resp.status()
    );
    let expected = resp.content_length();
    let dir = temp_root.join(format!("tianyi-preview-{}", uuid::Uuid::new_v4()));
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    builder.create(&dir)?;
    let mut partial = PartialPreview(dir.join(".download.part"));
    // 只带入扩展名供系统匹配查看器，不让云端文件名进入系统启动命令。
    let mut path = dir.join("preview");
    if let Some(ext) = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .filter(|ext| ext.len() <= 24 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        path.set_extension(ext);
    }
    let file = tokio::fs::File::from_std(std::fs::File::create_new(&partial.0)?);
    let mut out = BufWriter::with_capacity(64 * 1024, file);
    let mut written = 0u64;
    while let Some(block) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
        for bytes in block.chunks(64 * 1024) {
            out.write_all(bytes).await?;
        }
        written += block.len() as u64;
    }
    out.flush().await?;
    drop(out);
    if let Some(len) = expected {
        anyhow::ensure!(written == len, "Unexpected size: {written}/{len}");
    }
    std::fs::rename(&partial.0, &path)?;
    partial.0.clear();
    Ok(path)
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    fn scratch() -> PathBuf {
        let root = std::env::temp_dir().join(format!("preview-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        root
    }

    async fn response(status: &str, declared: usize, actual: usize) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/file?ticket=private",
            listener.local_addr().unwrap()
        );
        let header =
            format!("HTTP/1.1 {status}\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            socket.write_all(header.as_bytes()).await.unwrap();
            let block = [0xab; 8192];
            for offset in (0..actual).step_by(block.len()) {
                socket
                    .write_all(&block[..(actual - offset).min(block.len())])
                    .await
                    .unwrap();
            }
        });
        url
    }

    fn key(id: &str, time: &str) -> Option<PreviewKey> {
        PreviewKey::from_file(FileObject {
            id: id.into(),
            name: "same.pdf".into(),
            last_op_time: time.into(),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn previews_stream_completely_and_isolate_names_and_versions() {
        let root = scratch();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let size = 3 * 65536 + 17;
        let url = response("200 OK", size, size).await;
        let first = download_preview(&client, &url, "same.pdf", &root)
            .await
            .unwrap();
        let url = response("200 OK", 1, 1).await;
        let second = download_preview(&client, &url, "same.pdf", &root)
            .await
            .unwrap();
        assert_ne!(first.parent(), second.parent());
        assert!(first.starts_with(&root));
        assert_eq!(first.extension().unwrap(), "pdf");
        assert_eq!(std::fs::read(&first).unwrap(), vec![0xab; size]);
        assert_eq!(std::fs::read(&second).unwrap(), [0xab]);
        let mut cache = PreviewCache::default();
        cache.remember(Arc::new(PreviewFile::new(key("a", "v1"), first)));
        cache.remember(Arc::new(PreviewFile::new(key("b", "v1"), second)));
        assert_eq!(
            cache.find(key("a", "v1").as_ref()).unwrap().size(),
            size as u64
        );
        assert!(cache.find(key("a", "v2").as_ref()).is_none());
        assert!(cache.find(key("c", "v1").as_ref()).is_none());
        assert!(cache.find(key("a", "").as_ref()).is_none());
        drop(cache);
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn cache_never_reuses_or_deletes_an_edited_copy_even_at_the_same_length() {
        let root = scratch();
        let path = root.join("preview.txt");
        std::fs::write(&path, "original").unwrap();
        let mut metadata = key("a", "v1").unwrap();
        metadata.size = 42;
        let file = PreviewFile::new(Some(metadata.clone()), path.clone());
        assert!(file.verify_size().is_err());
        let mut cache = PreviewCache::default();
        cache.remember(Arc::new(file));
        std::fs::write(&path, "modified").unwrap();
        // 文件系统的时间精度不同，显式写入有别于下载时间的修改时间。
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        assert!(cache.find(Some(&metadata)).is_none());
        drop(cache);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "modified");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn errors_and_incomplete_previews_leave_no_files_or_signed_url() {
        let root = scratch();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (status, declared, actual) in [
            ("403 Forbidden", 0, 0),
            ("206 Partial Content", 0, 0),
            ("200 OK", 128 * 1024, 65537),
        ] {
            let url = response(status, declared, actual).await;
            let error = download_preview(&client, &url, "../same.pdf", &root)
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("ticket"));
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        }
        std::fs::remove_dir(&root).unwrap();
    }
}
