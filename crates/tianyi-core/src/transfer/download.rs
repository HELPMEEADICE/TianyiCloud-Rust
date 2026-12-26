//! 定长 Range 读取和按序写盘，保留暂停恢复时的文件前缀。

use super::ProgressCallback;
use crate::client::TianyiClient;
use crate::error::{Error, Result};
use crate::models::FileObject;
use crate::ratelimit::RateLimiter;
use crate::task::{ControlState, TransferControl};
use futures::stream::StreamExt;
use log::{info, warn};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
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
    /// 决定暂停的响应粒度（默认 [`DEFAULT_CHUNK_SIZE`]，即 4 MiB）
    pub chunk_size: u64,
    /// 下载限速桶（`None` = 不限速，零额外开销）
    ///
    /// 与上传同理放在选项里：`download_round` 的 N 路并发分片必须共享同一个桶，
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

pub(super) fn chunk_ranges(
    file_size: u64,
    mut offset: u64,
    chunk_size: u64,
) -> impl Iterator<Item = (u64, u64)> {
    let chunk_size = if chunk_size == 0 {
        DEFAULT_CHUNK_SIZE
    } else {
        chunk_size
    };
    std::iter::from_fn(move || {
        if offset >= file_size {
            return None;
        }
        let len = chunk_size.min(file_size - offset);
        let range = (offset, len);
        offset += len;
        Some(range)
    })
}

/// `.part` 临时文件路径：`<目标文件名>.download.part`
///
/// 与旧版本保持一致，保证升级后仍能接着续传已有临时文件。
pub(super) fn part_path_of(dest_path: &Path) -> PathBuf {
    dest_path.with_extension("download.part")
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
/// （不创建任何文件、不联网）；传输过程中暂停则在分片边界挂起，
/// future 与文件句柄都保活，恢复后从同一个偏移继续写。
///
/// `.part` 文件名由 [`part_path_of`] 决定，任何时刻它的内容都是目标文件的
/// 合法前缀（见 [`download_round`] 的前缀不变量），因此它的长度可以直接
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
        &file.id,
        file.size.max(0) as u64,
        dest_path,
        opts,
        progress,
        control,
        None,
    )
    .await
}

/// 下载实现主体
///
/// `forced_url` 用于测试注入直链（生产路径恒为 `None`，此时走
/// `getDownloadUrl` 协商）。
#[allow(clippy::too_many_arguments)]
pub(super) async fn download_impl(
    client: &TianyiClient,
    file_id: &str,
    file_size: u64,
    dest_path: &Path,
    opts: &DownloadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
    forced_url: Option<&str>,
) -> Result<DownloadOutcome> {
    // 入口非阻塞观察：暂停态直接让出，不产生任何副作用
    match control.state() {
        ControlState::Canceled => return Ok(DownloadOutcome::Canceled),
        ControlState::Paused => return Ok(DownloadOutcome::Paused),
        ControlState::Running => {}
    }

    let part_path = part_path_of(dest_path);
    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await?;
        }
    }

    // 续传点 = `.part` 当前长度。前缀不变量保证这个长度就是已落盘的前缀长度。
    // `.part` 比目标文件还大说明它是脏数据（换过文件/曾被外部改写），只能从头开始。
    let part_len = match tokio::fs::metadata(&part_path).await {
        Ok(meta) => meta.len(),
        Err(_) => 0,
    };
    let start = if opts.resume && part_len <= file_size {
        part_len
    } else {
        0
    };

    let mut part_file = if start > 0 {
        tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part_path)
            .await?
    } else {
        tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&part_path)
            .await?
    };

    if start == file_size {
        // 已经完整（同样覆盖 0 字节文件）
        part_file.flush().await?;
        drop(part_file);
        tokio::fs::rename(&part_path, dest_path).await?;
        progress(file_size);
        return Ok(DownloadOutcome::Completed);
    }

    let chunk_size = if opts.chunk_size == 0 {
        DEFAULT_CHUNK_SIZE
    } else {
        opts.chunk_size
    };
    let concurrency = opts.thread_count.max(1) as usize;
    let mut written = start;

    let (outcome, written) = loop {
        // 每轮都取一次直链：长时间暂停后旧直链可能已过期
        let dl_url = match forced_url {
            Some(url) => url.to_string(),
            None => client.get_download_url(file_id).await?,
        };
        let (end, done) = download_round(
            client,
            &dl_url,
            &mut part_file,
            file_size,
            written,
            chunk_size,
            concurrency,
            // 整个 `download()` 只有这一个桶：一轮里的 N 路并发分片共享它
            opts.rate.as_deref(),
            &progress,
            control,
        )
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

/// 一轮分片下载：从 `start` 起把 `[start, file_size)` 追加进 `.part`
///
/// **前缀不变量（下载不损坏文件的根本保证）**：分片先整体读进内存，然后由本
/// 函数按 [`plan_chunks`] 给出的**升序**逐块 `write_all` + `flush`，绝不并行写
/// 同一个文件、绝不乱序、绝不跳块。因此 `.part` 在任何时刻、任何一次崩溃之后
/// 都是目标文件的一个合法前缀，`.part` 的长度即安全的续传点。
///
/// 并发只用来“取数据”，不改变“落盘顺序”：`futures::stream::buffered(n)`
/// 保证输出顺序与输入顺序一致（注意不能用 `buffer_unordered`）。
///
/// 暂停/取消都在分片边界生效：已发出的分片最多再完成一个 `chunk_size`
/// 的数据量，但只有被按序取走并写盘的分片才会出现在 `.part` 里。
///
/// 限速：`rate` 只传给取数据的那些 future，N 路并发共享同一个桶
/// （记账点见 [`fetch_chunk_once`]）。它不改变落盘顺序、不移动检查点位置，
/// 因此暂停/取消/续传语义与不限速时完全一致，只是每片回来得慢一些。
#[allow(clippy::too_many_arguments)]
async fn download_round(
    client: &TianyiClient,
    dl_url: &str,
    part_file: &mut tokio::fs::File,
    file_size: u64,
    start: u64,
    chunk_size: u64,
    concurrency: usize,
    rate: Option<&RateLimiter>,
    progress: &ProgressCallback,
    control: &TransferControl,
) -> Result<(RoundEnd, u64)> {
    part_file.seek(SeekFrom::Start(start)).await?;
    let mut written = start;
    let chunks = chunk_ranges(file_size, start, chunk_size);
    let mut stream = Box::pin(
        futures::stream::iter(chunks)
            .map(|(offset, len)| {
                let client = client.clone_for_transfer();
                let url = dl_url.to_string();
                async move { fetch_chunk(&client, &url, offset, len, rate).await }
            })
            .buffered(concurrency),
    );

    while let Some(chunk) = stream.next().await {
        let buf = chunk?;
        part_file.write_all(&buf).await?;
        written += buf.len() as u64;
        // 每片都 flush：把已确认的字节真正交给内核，`.part` 才随时都是合法前缀
        part_file.flush().await?;
        // 进度上报“已写入的绝对字节数”，调用方可以直接对时间差求速度
        progress(written);

        let parked_at = Instant::now();
        match control.checkpoint().await {
            Ok(()) => {
                if parked_at.elapsed() >= URL_REFRESH_AFTER && written < file_size {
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
    rate: Option<&RateLimiter>,
) -> Result<Vec<u8>> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match fetch_chunk_once(client, dl_url, offset, len, rate).await {
            Ok(buf) => return Ok(buf),
            Err(e) if attempt >= CHUNK_MAX_ATTEMPTS => {
                warn!("download chunk offset={offset} len={len} failed after {attempt} tries: {e}");
                return Err(e);
            }
            Err(e) => {
                warn!("download chunk offset={offset} len={len} failed (try {attempt}): {e}");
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
    rate: Option<&RateLimiter>,
) -> Result<Vec<u8>> {
    let end = offset.saturating_add(len); // 不含
    let range = format!("bytes={}-{}", offset, end.saturating_sub(1));
    let mut resp = client
        .http_client()
        .get(dl_url)
        .header(reqwest::header::RANGE, &range)
        .send()
        .await?;
    let status = resp.status();
    if status != reqwest::StatusCode::PARTIAL_CONTENT && status != reqwest::StatusCode::OK {
        let mut body = Vec::new();
        while body.len() < 800 {
            let Ok(Some(piece)) = resp.chunk().await else {
                break;
            };
            body.extend_from_slice(&piece[..piece.len().min(800 - body.len())]);
        }
        return Err(Error::Api(format!(
            "download chunk http {status}: {}",
            String::from_utf8_lossy(&body)
                .chars()
                .take(200)
                .collect::<String>()
        )));
    }

    // 200 可能是整个文件。逐块跳过前缀，窗口收满即停止，避免缓存整包。
    let full = status == reqwest::StatusCode::OK;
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
        if !full && data.len() > remaining {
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
