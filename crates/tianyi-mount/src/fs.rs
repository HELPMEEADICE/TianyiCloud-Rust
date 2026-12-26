//! 平台无关的"云盘文件系统"语义
//!
//! 这一层把"路径 → 云端对象 → 字节区间"的流程做完，平台层只负责翻译系统调用：
//!
//! 1. **路径解析**：逐段命中目录缓存，命中即返回，绝不遍历整棵云盘树；
//! 2. **目录缓存**：TTL + 容量上限，只缓存元数据（见 [crate::meta]）；
//! 3. **随机读取**：按 [offset, offset+len) 走严格 Range（见 [crate::reader]）；
//! 4. **直链缓存**：短期复用 + 失效刷新，避免每读一次都要一次鉴权请求；
//! 5. **只读**：任何写语义在这里就没有入口，平台层直接把写操作映射成只读错误。
//!
//! 刻意不缓存文件内容：既没有磁盘缓存，也没有跨请求的内容内存缓存
//! （只有句柄级的单次返回，交给操作系统后即释放）。

use crate::cache::Snapshots;
use crate::error::{Error, Result};
use crate::meta::{build_listing, DirCache, DirListing, Entry};
use crate::reader::{DirectLink, RangeReader, ReadLimits};
use crate::stats::{ReadStats, StatsSnapshot};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tianyi_core::{FileObject, Space};

/// 后台（云端）能力的最小接口
///
/// 抽成 trait 的唯一理由是**可测**：单元测试可以塞一个纯内存的假后端，
/// 把路径解析、缓存、Range 校验、只读语义全部跑一遍，而不需要真天翼云账号。
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait CloudBackend: Send + Sync {
    fn list<'a>(&'a self, folder_id: &'a str) -> BoxFut<'a, Result<Vec<FileObject>>>;
    fn download_url<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, Result<String>>;
    fn capacity<'a>(&'a self) -> BoxFut<'a, Result<(u64, u64)>>;
}

/// 挂载参数（平台无关部分）
#[derive(Debug, Clone)]
pub struct FsOptions {
    pub limits: ReadLimits,
    /// 目录缓存 TTL
    pub dir_ttl: Duration,
    /// 目录缓存容量（目录数）
    pub dir_capacity: usize,
    /// 下载直链缓存时长（天翼云直链通常十几分钟有效，这里保守取 5 分钟）
    pub url_ttl: Duration,
    /// 卷标（资源管理器里显示成「天翼云盘 (X:)」）
    pub volume_label: String,
}

impl Default for FsOptions {
    fn default() -> Self {
        Self {
            limits: ReadLimits::default(),
            dir_ttl: crate::meta::DEFAULT_TTL,
            dir_capacity: crate::meta::DEFAULT_CAPACITY,
            url_ttl: Duration::from_secs(300),
            volume_label: "天翼云盘".to_string(),
        }
    }
}

pub struct CloudFs {
    backend: Arc<dyn CloudBackend>,
    dirs: DirCache,
    reader: RangeReader,
    urls: Snapshots<DirectLink>,
    stats: Arc<ReadStats>,
    capacity: Snapshots<(u64, u64, Instant)>,
    label: String,
    root_id: String,
    space: Space,
    username: String,
    mounted_at: SystemTime,
    url_ttl: Duration,
}

impl std::fmt::Debug for CloudFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudFs")
            .field("label", &self.label)
            .field("space", &self.space)
            .field("cached_dirs", &self.dirs.len())
            .finish()
    }
}

impl CloudFs {
    pub fn new(
        backend: Arc<dyn CloudBackend>,
        space: Space,
        username: impl Into<String>,
        opts: FsOptions,
    ) -> Result<Self> {
        let stats = Arc::new(ReadStats::new());
        let reader = RangeReader::new(opts.limits, stats.clone())?;
        Ok(Self {
            backend,
            dirs: DirCache::new(opts.dir_ttl, opts.dir_capacity),
            reader,
            urls: Snapshots::new(4096),
            stats,
            capacity: Snapshots::new(1),
            label: opts.volume_label,
            root_id: tianyi_core::cloudpath::ROOT_FOLDER_ID.to_string(),
            space,
            username: username.into(),
            mounted_at: SystemTime::now(),
            url_ttl: opts.url_ttl,
        })
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn space(&self) -> Space {
        self.space
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn mounted_at(&self) -> SystemTime {
        self.mounted_at
    }

    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    pub fn memory_budget(&self) -> u64 {
        self.reader.limits().memory_budget()
    }

    pub fn cached_dir_count(&self) -> usize {
        self.dirs.len()
    }

    /// 根目录条目（供 GetFileInfo/根 open 使用）
    pub fn root_entry(&self) -> Entry {
        Entry {
            id: self.root_id.clone(),
            name: String::new(),
            raw_name: String::new(),
            is_dir: true,
            size: 0,
            created: self.mounted_at,
            modified: self.mounted_at,
        }
    }

    /// 清空全部缓存（云端数据可能被其他客户端改过时调用）
    pub fn invalidate_all(&self) {
        self.dirs.clear();
        self.urls.clear();
        self.capacity.clear();
    }

    /// 路径 → 条目
    pub async fn resolve(&self, segments: &[String]) -> Result<Entry> {
        if segments.is_empty() {
            return Ok(self.root_entry());
        }
        let mut folder_id = self.root_id.clone();
        for (idx, seg) in segments.iter().enumerate() {
            let listing = self.listing(&folder_id).await?;
            let Some(entry) = listing.lookup(seg) else {
                return Err(Error::NotFound(format!(
                    "{} 不存在",
                    crate::paths::display_path(segments)
                )));
            };
            if idx + 1 == segments.len() {
                return Ok(entry.clone());
            }
            if !entry.is_dir {
                return Err(Error::NotFound(format!(
                    "{} 不是目录",
                    crate::paths::display_path(&segments[..=idx])
                )));
            }
            folder_id = entry.id.clone();
        }
        unreachable!("循环里必然返回")
    }

    /// 路径 → 目录列表
    pub async fn list_dir(&self, segments: &[String]) -> Result<Arc<DirListing>> {
        let entry = self.resolve(segments).await?;
        if !entry.is_dir {
            return Err(Error::NotFound(format!(
                "{} 不是目录",
                crate::paths::display_path(segments)
            )));
        }
        self.listing(&entry.id).await
    }

    /// 目录 id → 目录列表（缓存优先）
    pub async fn listing(&self, folder_id: &str) -> Result<Arc<DirListing>> {
        self.listing_inner(folder_id, false).await
    }

    /// 强制刷新一个目录，网络错误时保留旧快照。
    pub async fn listing_refresh(&self, folder_id: &str) -> Result<Arc<DirListing>> {
        self.listing_inner(folder_id, true).await
    }

    async fn listing_inner(&self, folder_id: &str, force: bool) -> Result<Arc<DirListing>> {
        let listing = self
            .dirs
            .load(folder_id, force, async {
                let items = self.backend.list(folder_id).await?;
                Ok(build_listing(folder_id, items))
            })
            .await;
        listing.or_else(|error| {
            self.stats.record_error(error.brief());
            let stale = self.dirs.get_stale(folder_id).ok_or(error)?;
            log::warn!("刷新目录失败，回退到缓存快照");
            Ok(stale)
        })
    }

    /// 读一个文件区间（唯一的内容入口）
    pub async fn read(&self, entry: &Entry, offset: u64, len: u32) -> Result<Vec<u8>> {
        if entry.is_dir {
            return Err(Error::ReadOnly("目录不能按文件读取".into()));
        }
        if len == 0 || offset >= entry.size {
            return Ok(Vec::new());
        }
        let outcome = self.read_range(entry, offset, len).await;
        // 无论是申请直链、刷新直链还是校验正文失败，已删除或元数据不一致都需要重新解析。
        if let Err(
            Error::RangeMismatch(_)
            | Error::NotFound(_)
            | Error::Cloud(tianyi_core::Error::NotFound(_)),
        ) = &outcome
        {
            self.invalidate_all();
        }
        outcome
    }

    async fn read_range(&self, entry: &Entry, offset: u64, len: u32) -> Result<Vec<u8>> {
        let fetch = || async {
            let url = self.backend.download_url(&entry.id).await?;
            Ok(DirectLink::new(url, self.url_ttl))
        };
        let mut current = self
            .urls
            .load(&entry.id, |v| v.is_fresh(), fetch())
            .await
            .inspect_err(|e| self.stats.record_error(e.brief()))?;
        let initial = current.clone();
        let result = self
            .reader
            .read_link(&mut current, entry.size, offset, len, || async {
                // 别的读者可能已换过直链。只摘除被拒的那一代，加载失败也不再复用。
                self.urls.invalidate_if_current(&entry.id, &initial);
                self.urls.load(&entry.id, |v| v.is_fresh(), fetch()).await
            })
            .await;
        if result.as_ref().is_err_and(Error::is_url_expired) {
            // 包含刷新得到的新直链也被拒绝的情况。
            self.urls.invalidate_if_current(&entry.id, &current);
        }
        result
    }

    /// 每个挂载独占一个容量快照，失败时不影响目录读取。
    pub async fn capacity(&self) -> (u64, u64) {
        match self
            .capacity
            .load(
                &self.root_id,
                |v| v.2.elapsed() < Duration::from_secs(60),
                async {
                    let (total, free) = self.backend.capacity().await?;
                    Ok((total, free, Instant::now()))
                },
            )
            .await
        {
            Ok(value) => (value.0, value.1),
            Err(e) => {
                log::debug!("容量查询失败：{}", e.brief());
                (0, 0)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn obj(id: &str, name: &str, is_dir: bool, size: i64) -> FileObject {
        FileObject {
            id: id.into(),
            name: name.into(),
            size,
            md5: String::new(),
            parent_id: String::new(),
            is_dir,
            last_op_time: "2026-11-08 23:55:23".into(),
            create_date: "2026-11-08 23:55:23".into(),
            thumb: String::new(),
        }
    }

    struct MockBackend {
        dirs: Mutex<HashMap<String, Vec<FileObject>>>,
        url: String,
        list_calls: AtomicUsize,
        url_calls: AtomicUsize,
        cap_fail: AtomicBool,
    }

    impl MockBackend {
        fn new(url: &str) -> Arc<Self> {
            let mut dirs = HashMap::new();
            dirs.insert(
                "-11".to_string(),
                vec![
                    obj("d1", "文档", true, 0),
                    obj("f1", "a.txt", false, 16),
                    obj("f2", "A-copy.TXT", false, 8),
                ],
            );
            dirs.insert("d1".to_string(), vec![obj("f3", "inner.bin", false, 32)]);
            Arc::new(Self {
                dirs: Mutex::new(dirs),
                url: url.to_string(),
                list_calls: AtomicUsize::new(0),
                url_calls: AtomicUsize::new(0),
                cap_fail: AtomicBool::new(false),
            })
        }
        fn list_calls(&self) -> usize {
            self.list_calls.load(Ordering::SeqCst)
        }
        fn url_calls(&self) -> usize {
            self.url_calls.load(Ordering::SeqCst)
        }
    }

    impl CloudBackend for MockBackend {
        fn list<'a>(&'a self, folder_id: &'a str) -> BoxFut<'a, Result<Vec<FileObject>>> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            let items = self.dirs.lock().unwrap().get(folder_id).cloned();
            Box::pin(async move {
                tokio::task::yield_now().await;
                items.ok_or_else(|| Error::Cloud(tianyi_core::Error::NotFound("no dir".into())))
            })
        }
        fn download_url<'a>(&'a self, _file_id: &'a str) -> BoxFut<'a, Result<String>> {
            self.url_calls.fetch_add(1, Ordering::SeqCst);
            let url = self.url.clone();
            Box::pin(async move {
                tokio::task::yield_now().await;
                if url.is_empty() {
                    return Err(Error::Cloud(tianyi_core::Error::NotFound("no file".into())));
                }
                Ok(url)
            })
        }
        fn capacity<'a>(&'a self) -> BoxFut<'a, Result<(u64, u64)>> {
            let fail = self.cap_fail.load(Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err(Error::Other("容量接口挂了".into()))
                } else {
                    Ok((100, 40))
                }
            })
        }
    }

    /// 极简 Range 服务：`partial` 为 false 时永远返回 200 整包
    async fn spawn_range_server(data: Vec<u8>, partial: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let data = data.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 512];
                    loop {
                        let n = match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        raw.extend_from_slice(&buf[..n]);
                        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&raw).to_string();
                    let range = text
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once('='))
                        .map(|(_, v)| v.trim().to_string());
                    let total = data.len();
                    if !partial || range.is_none() {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&data).await;
                        return;
                    }
                    let spec = range.unwrap();
                    let (s, e) = spec.split_once('-').unwrap();
                    let start = s.parse::<usize>().unwrap();
                    let stop = (e.parse::<usize>().unwrap() + 1).min(total);
                    let slice = data[start..stop].to_vec();
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        start + slice.len() - 1,
                        slice.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&slice).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn fs_with(backend: Arc<MockBackend>, opts: FsOptions) -> CloudFs {
        CloudFs::new(backend, Space::Personal, "tester", opts).unwrap()
    }

    #[test]
    fn mount_rejects_options_for_another_account_or_space_before_starting_a_driver() {
        let fs = fs_with(MockBackend::new(""), FsOptions::default());
        let mut options = crate::mount::MountOptions {
            account: Some(" tester ".into()),
            ..Default::default()
        };
        assert!(options.validate_for(&fs).is_ok());
        options.account = Some("another".into());
        assert!(matches!(
            options.validate_for(&fs),
            Err(Error::InvalidMountPoint(_))
        ));
        options.account = None;
        assert!(options.validate_for(&fs).is_ok());
        options.space = Space::Family;
        assert!(matches!(
            options.validate_for(&fs),
            Err(Error::InvalidMountPoint(_))
        ));
    }

    /// 自定义 UNC 不写恢复记录，直接启动适配器也不会扫描用户此前的挂载。
    #[cfg(windows)]
    #[test]
    #[ignore = "需要 WinFsp 和空闲盘符，仅访问本次模拟卷"]
    fn isolated_winfsp_reads_and_cross_process_enumeration() {
        use crate::mount::{drive_type_of, MountHandle, MountOptions, DRIVE_REMOTE};
        use std::io::Read;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let data = b"0123456789abcdef";
        let url = runtime.block_on(spawn_range_server(data.to_vec(), true));
        let cloud = Arc::new(fs_with(MockBackend::new(&url), FsOptions::default()));
        let options = MountOptions {
            unc_prefix: Some(format!(r"\MountFixture-{}\Test", std::process::id())),
            ..Default::default()
        };
        let target = options.target().unwrap();
        let local = target.display();
        assert!(!crate::mount::drive_in_use(target.drive_letter().unwrap()));
        assert!(crate::win::netuse::dos_device_target(&local).is_none());
        let (platform, backend) = crate::win::start(cloud.clone(), &options, &target).unwrap();
        let handle = MountHandle::new(cloud, platform, options, backend);
        let root = format!("{local}\\");
        assert_eq!(drive_type_of(&root), DRIVE_REMOTE);
        let path = std::path::Path::new(&root).join("a.txt");
        for _ in 0..3 {
            let first = std::fs::File::open(&path).unwrap();
            let mut second = std::fs::File::open(&path).unwrap();
            drop(first);
            let mut buf = [0; 16];
            second.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, data);
            let listing = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "dir", "/b"])
                .arg(format!("{root}文档"))
                .output()
                .unwrap();
            assert!(listing.status.success(), "{listing:?}");
            assert_eq!(String::from_utf8_lossy(&listing.stdout).trim(), "inner.bin");
        }
        assert!(std::fs::File::options().write(true).open(path).is_err());
        handle.unmount().unwrap();
        assert!(crate::win::netuse::dos_device_target(&local).is_none());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "需要 WinFsp 和空闲盘符，使用本地模拟云端"]
    fn winfsp_overlapping_opens_survive_close() {
        use crate::mount::{drive_type_of, mount, MountOptions, DRIVE_REMOTE};
        use std::fs::File;
        use std::io::Read;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let data = b"0123456789abcdef";
        let url = runtime.block_on(spawn_range_server(data.to_vec(), true));
        let cloud = fs_with(MockBackend::new(&url), FsOptions::default());
        let options = MountOptions {
            unc_prefix: Some(format!(
                r"\TianyiCloud-test-{}\Personal",
                std::process::id()
            )),
            ..Default::default()
        };
        let handle = mount(Arc::new(cloud), options).unwrap();
        let root = format!("{}\\", handle.mount_point());
        assert_eq!(drive_type_of(&root), DRIVE_REMOTE);
        let local = handle.mount_point();
        let target = crate::win::netuse::dos_device_target(&local).unwrap();
        eprintln!("mounted {local} {target}");
        crate::win::netuse::cleanup_stale();
        assert_eq!(crate::win::netuse::dos_device_target(&local), Some(target));
        // 真机验收时可通过 stdin 控制卸载时机，或强制结束子进程来验证崩溃恢复。
        if std::env::var_os("TIANYI_TEST_HOLD_MOUNT").is_some() {
            eprintln!("ready {local}");
            std::io::stdin().read_line(&mut String::new()).unwrap();
        }
        let path = std::path::Path::new(&root).join("a.txt");
        for _ in 0..32 {
            let first = File::open(&path).unwrap();
            let mut second = File::open(&path).unwrap();
            drop(first);
            let mut buf = [0; 16];
            second.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, data);
        }
        assert!(File::options().write(true).open(&path).is_err());
        handle.unmount().unwrap();
        assert!(crate::win::netuse::dos_device_target(&local).is_none());
    }

    #[tokio::test]
    async fn resolve_walks_directories_case_insensitively() {
        let backend = MockBackend::new("http://127.0.0.1:1/none");
        let fs = fs_with(backend.clone(), FsOptions::default());
        let root = fs.resolve(&[]).await.unwrap();
        assert!(root.is_dir);
        let doc = fs.resolve(&["文档".into()]).await.unwrap();
        assert_eq!(doc.id, "d1");
        let inner = fs
            .resolve(&["文档".into(), "INNER.BIN".into()])
            .await
            .unwrap();
        assert_eq!(inner.id, "f3");
        let miss = fs.resolve(&["不存在".into()]).await.unwrap_err();
        assert!(matches!(miss, Error::NotFound(_)));
    }

    #[tokio::test]
    async fn metadata_is_cached_and_ttl_is_respected() {
        let backend = MockBackend::new("http://127.0.0.1:1/none");
        let fs = fs_with(backend.clone(), FsOptions::default());
        fs.resolve(&["文档".into()]).await.unwrap();
        fs.resolve(&["文档".into()]).await.unwrap();
        assert_eq!(backend.list_calls(), 1, "第二次解析必须命中缓存");
    }

    #[tokio::test]
    async fn zero_ttl_returns_current_listing_without_reusing_it() {
        let backend = MockBackend::new("");
        let fs = fs_with(
            backend.clone(),
            FsOptions {
                dir_ttl: Duration::ZERO,
                ..Default::default()
            },
        );
        for _ in 0..2 {
            assert_eq!(fs.listing("-11").await.unwrap().len(), 3);
        }
        assert_eq!(backend.list_calls(), 2);
    }

    #[tokio::test]
    async fn parallel_reads_share_directory_and_url_but_not_file_contents() {
        let url = spawn_range_server((0..16).collect(), true).await;
        let backend = MockBackend::new(&url);
        let fs = fs_with(backend.clone(), FsOptions::default());
        let (a, b) = tokio::join!(fs.listing("-11"), fs.listing("-11"));
        let a = a.unwrap();
        assert!(Arc::ptr_eq(&a, &b.unwrap()));
        assert_eq!(backend.list_calls(), 1);
        let entry = a.lookup("a.txt").unwrap();
        let (head, tail) = tokio::join!(fs.read(entry, 0, 2), fs.read(entry, 14, 2));
        assert_eq!(head.unwrap(), [0, 1]);
        assert_eq!(tail.unwrap(), [14, 15]);
        assert_eq!(backend.url_calls(), 1);
        assert_eq!(fs.stats().requests, 2);
    }

    #[tokio::test]
    async fn missing_file_at_link_acquisition_invalidates_metadata() {
        let fs = fs_with(MockBackend::new(""), FsOptions::default());
        let entry = fs.resolve(&["a.txt".into()]).await.unwrap();
        assert!(matches!(
            fs.read(&entry, 0, 1).await,
            Err(Error::Cloud(tianyi_core::Error::NotFound(_)))
        ));
        assert_eq!(fs.cached_dir_count(), 0);
        assert_eq!(fs.stats().errors, 1);
    }

    #[tokio::test]
    async fn read_only_touches_the_requested_slice() {
        // a.txt 在 mock 后端里声明为 16 字节，服务端数据必须一致，
        // 否则会命中"文件大小已变化"的严格校验（这正是我们想要的保护）
        let data: Vec<u8> = (0..16u8).collect();
        let base = spawn_range_server(data.clone(), true).await;
        let backend = MockBackend::new(&format!("{base}/file"));
        let fs = fs_with(backend.clone(), FsOptions::default());
        let entry = fs.resolve(&["a.txt".into()]).await.unwrap();
        let out = fs.read(&entry, 8, 4).await.unwrap();
        assert_eq!(out, data[8..12].to_vec());

        #[cfg(all(target_os = "linux", feature = "fuse"))]
        if std::env::var("TIANYI_FUSE_KERNEL_TEST").as_deref() == Ok("1") {
            tokio::task::spawn_blocking(move || verify_kernel_mount(fs, &data))
                .await
                .unwrap();
        }
    }

    #[cfg(all(target_os = "linux", feature = "fuse"))]
    fn verify_kernel_mount(fs: CloudFs, data: &[u8]) {
        use crate::mount::{mount, MountOptions};
        use std::os::unix::fs::FileExt;

        let root = std::env::temp_dir().join(format!("tianyi-fuse-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let options = MountOptions {
            mount_point: root.to_str().unwrap().to_owned(),
            ..Default::default()
        };
        let handle = mount(Arc::new(fs), options).unwrap();
        assert_eq!(handle.status().backend, "fuse");
        let mut children = std::fs::read_dir(root.join("文档")).unwrap();
        assert_eq!(children.next().unwrap().unwrap().file_name(), "inner.bin");
        assert!(children.next().is_none());
        drop(children);
        let path = root.join("a.txt");
        let first = std::fs::File::open(&path).unwrap();
        let second = std::fs::File::open(&path).unwrap();
        drop(first);
        let mut buf = [0; 4];
        second.read_exact_at(&mut buf, 8).unwrap();
        assert_eq!(buf, data[8..12]);
        assert_eq!(second.read_at(&mut buf, 16).unwrap(), 0);
        drop(second);
        assert!(std::fs::File::options().write(true).open(path).is_err());
        handle.unmount().unwrap();
        assert!(!handle.status().mounted);
        std::fs::remove_dir(root).unwrap();
        println!("TIANYI_FUSE_KERNEL_OK");
    }

    #[tokio::test]
    async fn direct_link_is_reused_between_reads() {
        let data = vec![1u8; 16];
        let base = spawn_range_server(data, true).await;
        let backend = MockBackend::new(&format!("{base}/file"));
        let fs = fs_with(backend.clone(), FsOptions::default());
        let entry = fs.resolve(&["a.txt".into()]).await.unwrap();
        fs.read(&entry, 0, 4).await.unwrap();
        fs.read(&entry, 4, 4).await.unwrap();
        assert_eq!(backend.url_calls(), 1, "直链必须复用");
    }

    async fn denied_link(requests: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for _ in 0..requests {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                let denied = b"HTTP/1.0 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
                socket.write_all(denied).await.unwrap();
            }
        });
        url
    }

    #[tokio::test]
    async fn a_refreshed_link_survives_late_invalidation_of_the_old_generation() {
        let base = spawn_range_server((0..16).collect(), true).await;
        let backend = MockBackend::new(&base);
        let fs = fs_with(backend.clone(), FsOptions::default());
        let entry = fs.resolve(&["a.txt".into()]).await.unwrap();
        let old = Arc::new(DirectLink::new(denied_link(1).await, fs.url_ttl));
        fs.urls.put(&entry.id, old.clone());
        assert_eq!(fs.read(&entry, 0, 2).await.unwrap(), [0, 1]);
        fs.urls.invalidate_if_current(&entry.id, &old);
        assert_eq!(fs.read(&entry, 14, 2).await.unwrap(), [14, 15]);
        assert_eq!(backend.url_calls(), 1);
        assert_eq!(fs.stats().errors, 0);
    }

    #[tokio::test]
    async fn rejected_replacement_is_not_reused_by_the_next_read() {
        let backend = MockBackend::new(&denied_link(2).await);
        let fs = fs_with(backend.clone(), FsOptions::default());
        let entry = fs.resolve(&["a.txt".into()]).await.unwrap();
        let error = fs.read(&entry, 0, 2).await.unwrap_err();
        assert!(error.is_url_expired());
        assert_eq!(backend.url_calls(), 2);
        assert!(fs.urls.get(&entry.id).is_none());
        assert_eq!(fs.stats().errors, 1);
        assert_eq!(fs.cached_dir_count(), 1);
    }

    #[tokio::test]
    async fn server_ignoring_range_is_an_error_not_a_full_download() {
        let data = vec![9u8; 4096];
        let base = spawn_range_server(data, false).await;
        let backend = MockBackend::new(&format!("{base}/file"));
        let fs = fs_with(backend, FsOptions::default());
        let entry = fs.resolve(&["a.txt".into()]).await.unwrap();
        let err = fs.read(&entry, 0, 16).await.unwrap_err();
        assert!(matches!(err, Error::RangeUnsupported { .. }), "{err}");
    }

    #[tokio::test]
    async fn reads_beyond_eof_are_empty_and_zero_length_is_free() {
        let data = vec![2u8; 16];
        let base = spawn_range_server(data, true).await;
        let backend = MockBackend::new(&format!("{base}/file"));
        let fs = fs_with(backend.clone(), FsOptions::default());
        let entry = fs.resolve(&["a.txt".into()]).await.unwrap();
        assert!(fs.read(&entry, 16, 8).await.unwrap().is_empty());
        assert!(fs.read(&entry, 0, 0).await.unwrap().is_empty());
        assert_eq!(backend.url_calls(), 0, "越界与零长度读取不该申请直链");
    }

    #[tokio::test]
    async fn directory_reads_of_a_file_path_fail() {
        let backend = MockBackend::new("http://127.0.0.1:1/none");
        let fs = fs_with(backend, FsOptions::default());
        let err = fs.list_dir(&["a.txt".into()]).await.unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
    }

    #[tokio::test]
    async fn capacity_failure_does_not_break_the_mount() {
        let backend = MockBackend::new("http://127.0.0.1:1/none");
        backend.cap_fail.store(true, Ordering::SeqCst);
        let fs = fs_with(backend, FsOptions::default());
        assert_eq!(fs.capacity().await, (0, 0));
    }

    #[tokio::test]
    async fn stale_snapshot_is_used_when_refresh_fails() {
        let backend = MockBackend::new("http://127.0.0.1:1/none");
        let fs = fs_with(backend.clone(), FsOptions::default());
        fs.resolve(&["文档".into()]).await.unwrap();
        // 让后端"挂掉"
        backend.dirs.lock().unwrap().clear();
        let listing = fs.listing_refresh("-11").await.unwrap();
        assert_eq!(listing.len(), 3, "刷新失败必须回退到旧快照");
    }

    #[tokio::test]
    async fn invalidate_all_drops_every_cache() {
        let backend = MockBackend::new("http://127.0.0.1:1/none");
        let fs = fs_with(backend.clone(), FsOptions::default());
        fs.resolve(&["文档".into()]).await.unwrap();
        assert_eq!(fs.cached_dir_count(), 1);
        fs.invalidate_all();
        assert_eq!(fs.cached_dir_count(), 0);
        fs.resolve(&["文档".into()]).await.unwrap();
        assert_eq!(backend.list_calls(), 2);
    }
}
