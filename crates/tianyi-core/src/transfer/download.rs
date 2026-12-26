//! 定长 Range 读取和按序写盘，保留暂停恢复时的文件前缀。

mod destination;
use super::{chunk_ranges, chunk_size_or_default, ProgressCallback, BODY_BUDGET};
use crate::client::TianyiClient;
use crate::error::{Error, Result};
use crate::models::FileObject;
use crate::ratelimit::RateLimiter;
use crate::task::{ControlState, TransferControl};
pub(super) use destination::part_path_of;
use destination::DestinationLock;
use futures::stream::StreamExt;
use log::{info, warn};
use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

/// 默认下载分片大小：4 MiB
pub const DEFAULT_CHUNK_SIZE: u64 = 4 * 1024 * 1024;

/// 暂停挂起超过该时长后重新获取下载直链（直链带签名，可能已过期）
const URL_REFRESH_AFTER: Duration = Duration::from_secs(30);

/// 单个下载分片的最大尝试次数
const CHUNK_MAX_ATTEMPTS: u32 = 3;

/// 下载选项
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub thread_count: u32,
    pub resume: bool,
    /// 分片大小（字节）。每个分片整体读入内存后再按序写入 `.part`，
    /// 决定暂停的响应粒度（默认 [`DEFAULT_CHUNK_SIZE`]，即 4 MiB，上限 256 MiB）。
    pub chunk_size: u64,
    /// 下载限速桶（`None` = 不限速，零额外开销）
    ///
    /// 与上传同理放在选项里：`DownloadRound` 的 N 路并发分片必须共享同一个桶，
    /// 速率才是「整条下载」的上限，而不是「每一路」的上限。
    pub rate: Option<Arc<RateLimiter>>,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        DownloadOptions {
            thread_count: 4,
            resume: true,
            chunk_size: DEFAULT_CHUNK_SIZE,
            rate: None,
        }
    }
}

/// 下载结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadOutcome {
    /// 全部字节已写入并已重命名为最终文件
    Completed,
    /// 用户暂停：`.part` 保留为合法前缀，重新调用即可从该点续传
    Paused,
    /// 用户取消：`.part` 已删除
    Canceled,
}

/// 规划下载分片：返回覆盖 `[start, file_size)` 的 `(offset, len)` 列表
///
/// 保证：严格升序、不重叠、无空洞、恰好覆盖一次。
/// 边界：`start >= file_size` 返回空；`chunk_size == 0` 按 4 MiB 处理；
/// `file_size == 0` 返回空。
pub fn plan_chunks(file_size: u64, start: u64, chunk_size: u64) -> Vec<(u64, u64)> {
    chunk_ranges(file_size, start, chunk_size).collect()
}

/// 旧版用 with_extension 丢掉扩展名，a.jpg 和 a.txt 共用 a.download.part。
/// 仅在首次迁移时使用有界 Range 对照旧文件，匹配后原地改名，不复制旧前缀。
/// 返回协商好的直链，后续真正下载时无需再请求一次。
async fn migrate_legacy(
    client: &TianyiClient,
    source: &DownloadSource<'_>,
    dest: &Path,
    new_path: &Path,
    file_size: u64,
    opts: &DownloadOptions,
    control: &TransferControl,
) -> Result<Option<String>> {
    use tokio::io::AsyncReadExt;

    let legacy = dest.with_extension("download.part");
    let Ok(meta) = tokio::fs::symlink_metadata(&legacy).await else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > file_size {
        return Ok(None);
    }
    let Ok(file) = tokio::fs::File::open(&legacy).await else {
        return Ok(None);
    };
    let file = file.into_std().await;
    if file.try_lock().is_err() {
        return Ok(None);
    }
    let mut reader = tokio::fs::File::from_std(file);
    control.checkpoint().await?;
    let mut url = source.resolve(client).await?;
    let mut buffer = vec![0u8; 64 * 1024];
    for (offset, len) in chunk_ranges(meta.len(), 0, DEFAULT_CHUNK_SIZE) {
        let parked = Instant::now();
        control.checkpoint().await?;
        if parked.elapsed() >= URL_REFRESH_AFTER {
            url = source.resolve(client).await?;
        }
        let bytes = fetch_chunk(client, &url, offset, len, file_size, opts.rate.as_deref()).await?;
        for segment in bytes.chunks(buffer.len()) {
            control.checkpoint().await?;
            let local = &mut buffer[..segment.len()];
            if reader.read_exact(local).await.is_err() || local != segment {
                return Ok(Some(url));
            }
        }
    }
    control.checkpoint().await?;
    let current = tokio::fs::symlink_metadata(&legacy).await?;
    if current.is_file()
        && current.len() == meta.len()
        && current.modified().ok() == meta.modified().ok()
        && !tokio::fs::try_exists(new_path).await?
    {
        tokio::fs::rename(&legacy, new_path).await?;
    }
    Ok(Some(url))
}

/// 单轮分片下载的结束原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundEnd {
    /// 本轮所有分片都写完了
    Drained,
    /// 暂停挂起时间较长，直链可能已过期：需要重取直链后从已写位置继续
    UrlStale,
    /// 用户暂停
    Paused,
    /// 用户取消
    Canceled,
}

/// 下载文件（支持暂停 / 恢复 / 取消 / 断点续传）
///
/// 暂停语义：入口处若已经是暂停态，立即返回 [`DownloadOutcome::Paused`]
/// （不创建任何文件、不联网）。活跃实例在分片边界挂起，保留文件句柄，
/// 前台暂停或退出应用则返回暂停结果并保留已落盘前缀。
///
/// `.part` 文件名由 `part_path_of` 决定，任何时刻它的内容都是目标文件的
/// 合法前缀（见 `DownloadRound` 的前缀不变量），因此它的长度可以直接
/// 作为续传点使用。
pub async fn download(
    client: &TianyiClient,
    file: &FileObject,
    dest_path: &Path,
    opts: &DownloadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<DownloadOutcome> {
    download_impl(
        client,
        DownloadSource::Cloud(file),
        file.size.max(0) as u64,
        dest_path,
        opts,
        progress,
        control,
    )
    .await
}

pub(super) enum DownloadSource<'a> {
    Cloud(&'a FileObject),
    #[cfg(test)]
    Direct(&'a str),
}

impl DownloadSource<'_> {
    async fn resolve(&self, client: &TianyiClient) -> Result<String> {
        match self {
            Self::Cloud(file) => client.get_download_url(&file.id).await,
            #[cfg(test)]
            Self::Direct(url) => Ok((*url).to_owned()),
        }
    }
}

pub(super) async fn download_impl(
    client: &TianyiClient,
    source: DownloadSource<'_>,
    file_size: u64,
    dest_path: &Path,
    opts: &DownloadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<DownloadOutcome> {
    // 入口非阻塞观察：暂停态直接让出，不产生任何副作用
    match control.entry_state() {
        ControlState::Canceled => return Ok(DownloadOutcome::Canceled),
        ControlState::Paused => return Ok(DownloadOutcome::Paused),
        ControlState::Running => {}
    }

    let client = &client.clone_for_transfer();
    let part_path = part_path_of(dest_path, client, &source, file_size);
    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await?;
        }
    }

    let _lease = DestinationLock::acquire(dest_path).await?;
    let mut cached_url = None;
    match tokio::fs::symlink_metadata(&part_path).await {
        Ok(meta) if !meta.is_file() => {
            return Err(Error::Transfer("下载临时路径不是普通文件".into()))
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if opts.resume {
                cached_url = match migrate_legacy(
                    client, &source, dest_path, &part_path, file_size, opts, control,
                )
                .await
                {
                    Ok(url) => url,
                    Err(Error::Paused) => return Ok(DownloadOutcome::Paused),
                    Err(Error::Canceled) => return Ok(DownloadOutcome::Canceled),
                    Err(e) => return Err(e),
                };
            }
        }
        Err(e) => return Err(e.into()),
    }

    let mut part_file = tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&part_path)
        .await?;
    let part_len = part_file.metadata().await?.len();
    let start = if opts.resume && part_len <= file_size {
        part_len
    } else {
        part_file.set_len(0).await?;
        0
    };

    if start == file_size {
        // 已经完整（同样覆盖 0 字节文件）
        part_file.flush().await?;
        drop(part_file);
        tokio::fs::rename(&part_path, dest_path).await?;
        progress(file_size);
        return Ok(DownloadOutcome::Completed);
    }

    let mut written = start;

    let (outcome, written) = loop {
        // 每轮都取一次直链：长时间暂停后旧直链可能已过期
        let dl_url = match cached_url.take() {
            Some(url) => url,
            None => source.resolve(client).await?,
        };
        let (end, done) = DownloadRound {
            client,
            url: &dl_url,
            file_size,
            opts,
            control,
            progress: &progress,
        }
        .run(&mut part_file, written)
        .await?;
        match end {
            RoundEnd::Drained => break (DownloadOutcome::Completed, done),
            RoundEnd::Paused => break (DownloadOutcome::Paused, done),
            RoundEnd::Canceled => break (DownloadOutcome::Canceled, done),
            RoundEnd::UrlStale => written = done,
        }
    };

    part_file.flush().await?;
    drop(part_file);
    match outcome {
        DownloadOutcome::Completed => {
            tokio::fs::rename(&part_path, dest_path).await?;
            progress(file_size);
            info!("download completed: {} bytes", file_size);
        }
        DownloadOutcome::Paused => {
            // 暂停：保留 `.part`（它就是合法前缀），下次调用从这里续传
            info!("download paused: {written} / {file_size} bytes kept in .part");
        }
        DownloadOutcome::Canceled => {
            // 取消：临时文件没有保留价值，删掉避免留下垃圾
            if let Err(e) = tokio::fs::remove_file(&part_path).await {
                warn!("remove .part after cancel failed: {e}");
            }
            info!("download canceled: {written} / {file_size} bytes discarded");
        }
    }
    Ok(outcome)
}

/// 同一轮共用一个直链与限速桶。并发只用于获取分片，buffered 必须按顺序
/// 交付。每片 flush 后才能报告进度，这样 .part 始终是连续的文件前缀。
struct DownloadRound<'a> {
    client: &'a TianyiClient,
    url: &'a str,
    file_size: u64,
    opts: &'a DownloadOptions,
    progress: &'a ProgressCallback,
    control: &'a TransferControl,
}

impl DownloadRound<'_> {
    async fn run(&self, part_file: &mut tokio::fs::File, start: u64) -> Result<(RoundEnd, u64)> {
        part_file.seek(SeekFrom::Start(start)).await?;
        let mut written = start;
        let chunk_size = chunk_size_or_default(self.opts.chunk_size).min(BODY_BUDGET);
        let chunks = chunk_ranges(self.file_size, start, chunk_size);
        let mut stream = futures::stream::iter(chunks)
            .map(|(offset, len)| {
                fetch_chunk(
                    self.client,
                    self.url,
                    offset,
                    len,
                    self.file_size,
                    self.opts.rate.as_deref(),
                )
            })
            .buffered(super::parallel_chunks(self.opts.thread_count, chunk_size));

        while let Some(chunk) = stream.next().await {
            let buf = chunk?;
            part_file.write_all(&buf).await?;
            written += buf.len() as u64;
            // 每片都 flush：把已确认的字节真正交给内核，`.part` 才随时都是合法前缀
            part_file.flush().await?;
            // 进度上报“已写入的绝对字节数”，调用方可以直接对时间差求速度
            (self.progress)(written);

            let parked_at = Instant::now();
            match self.control.checkpoint().await {
                Ok(()) => {
                    if parked_at.elapsed() >= URL_REFRESH_AFTER && written < self.file_size {
                        return Ok((RoundEnd::UrlStale, written));
                    }
                }
                Err(Error::Canceled) => return Ok((RoundEnd::Canceled, written)),
                Err(Error::Paused) => return Ok((RoundEnd::Paused, written)),
                Err(e) => return Err(e),
            }
        }
        Ok((RoundEnd::Drained, written))
    }
}

/// 取一个分片（失败自动重试，最多 [`CHUNK_MAX_ATTEMPTS`] 次）
///
/// 暂停期间在途请求可能因为连接超时而失败，重试可以把它重新拉起来；
/// 日志只记录偏移/长度，绝不打印带签名的直链。
/// 重试期间已经租借掉的令牌不会退回（见 [`RateLimiter::acquire`]），
/// 所以限速下失败重试会让实际速率略微低于设定值——方向保守，可以接受。
async fn fetch_chunk(
    client: &TianyiClient,
    dl_url: &str,
    offset: u64,
    len: u64,
    file_size: u64,
    rate: Option<&RateLimiter>,
) -> Result<Vec<u8>> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match fetch_chunk_once(client, dl_url, offset, len, file_size, rate).await {
            Ok(buf) => return Ok(buf),
            Err(e) if attempt >= CHUNK_MAX_ATTEMPTS || !super::retry_chunk(&e) => {
                warn!("download chunk offset={offset} len={len} failed after {attempt} tries");
                return Err(e);
            }
            Err(_) => {
                warn!("download chunk offset={offset} len={len} failed (try {attempt})");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// 发起一次 Range 请求并取出该分片的字节
///
/// 服务端忽略 `Range` 直接返回整个文件时（200），按窗口截取，绝不把
/// 多余字节写进 `.part`。
///
/// 按实际收到的字节限速，包括 200 响应中跳过的前缀。
pub(super) async fn fetch_chunk_once(
    client: &TianyiClient,
    dl_url: &str,
    offset: u64,
    len: u64,
    file_size: u64,
    rate: Option<&RateLimiter>,
) -> Result<Vec<u8>> {
    let end = offset
        .checked_add(len)
        .filter(|&n| len > 0 && n <= file_size)
        .ok_or_else(|| Error::Transfer("下载分片超出文件范围".into()))?;
    let range = format!("bytes={offset}-{}", end - 1);
    let mut resp = client
        .http_client()
        .get(dl_url)
        .header(reqwest::header::RANGE, &range)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await?;
    validate_response(&resp, offset..end, file_size)?;

    // 200 可能是整个文件。逐块跳过前缀，窗口收满即停止，避免缓存整包。
    let full = resp.status() == reqwest::StatusCode::OK;
    let mut skip = if full { offset } else { 0 };
    let size = usize::try_from(len).map_err(|_| Error::Transfer(format!("分片过大: {len}")))?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(size)
        .map_err(|e| Error::Transfer(e.to_string()))?;
    while let Some(piece) = resp.chunk().await? {
        if let Some(rate) = rate {
            rate.acquire(piece.len() as u64).await;
        }
        let discard = skip.min(piece.len() as u64);
        skip -= discard;
        let data = &piece[discard as usize..];
        let remaining = size - buf.len();
        if (!full && data.len() > remaining)
            || data.len() as u64 > file_size - offset - buf.len() as u64
        {
            return Err(Error::Transfer(format!("分片长度超过预期 {len}")));
        }
        buf.extend_from_slice(&data[..remaining.min(data.len())]);
        if full && buf.len() == size {
            break;
        }
    }
    if buf.len() != size {
        return Err(Error::Transfer(format!(
            "分片长度不符：期望 {len}，实收 {}",
            buf.len()
        )));
    }
    Ok(buf)
}

/// 服务端可以忽略 Range，但响应头必须与其声明的整包或分片语义一致。
fn validate_response(
    response: &reqwest::Response,
    requested: std::ops::Range<u64>,
    file_size: u64,
) -> Result<()> {
    use reqwest::header::{CONTENT_ENCODING, CONTENT_RANGE};
    use reqwest::StatusCode;

    let expected = match response.status() {
        StatusCode::PARTIAL_CONTENT => requested,
        StatusCode::OK => 0..file_size,
        status => {
            return Err(Error::HttpStatus {
                status: status.as_u16(),
                body: "download chunk".into(),
            })
        }
    };
    let headers = response.headers();
    if headers
        .get_all(CONTENT_ENCODING)
        .iter()
        .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(Error::Transfer("下载正文不是原始字节".into()));
    }
    if response
        .content_length()
        .is_some_and(|size| size != expected.end - expected.start)
    {
        return Err(Error::Transfer("下载响应长度与文件范围不符".into()));
    }
    // 保留旧端点缺失此头的兼容路径。若存在，字段必须唯一且范围必须完整吻合。
    if let Some(value) = headers.get(CONTENT_RANGE) {
        let (from, to, total) = value
            .to_str()
            .ok()
            .and_then(parse_content_range)
            .ok_or_else(|| Error::Transfer("无效的 Content-Range".into()))?;
        if headers.get_all(CONTENT_RANGE).iter().count() != 1
            || from != expected.start
            || to != expected.end - 1
            || total.is_some_and(|n| n != file_size)
        {
            return Err(Error::Transfer("Content-Range 与请求分片不符".into()));
        }
    }
    Ok(())
}

/// 解析 206 Content-Range 的闭区间。总长为 * 时保留未知，调用方按自身策略决定是否接受。
pub fn parse_content_range(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let (unit, value) = raw.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = value.trim().split_once('/')?;
    let (start, stop) = range.split_once('-')?;
    let parse = |s: &str| {
        if !s.as_bytes().iter().all(u8::is_ascii_digit) {
            return None;
        }
        s.parse::<u64>().ok()
    };
    let start = parse(start)?;
    let stop = parse(stop)?;
    let total = match total {
        "*" => None,
        n => Some(parse(n)?),
    };
    if stop < start || total.is_some_and(|n| stop >= n) {
        return None;
    }
    Some((start, stop, total))
}
