//! 定长 Range 读取和按序写盘，保留暂停恢复时的文件前缀。

mod destination;
mod prefix;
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
use prefix::Prefix;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    /// 用户取消：活动下载尝试删除 `.part`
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
/// 与后续分片共用同一条直链和刷新预算。
async fn migrate_legacy(
    link: &mut DownloadLink<'_>,
    dest: &Path,
    new_path: &Path,
    file_size: u64,
    opts: &DownloadOptions,
    control: &TransferControl,
) -> Result<()> {
    use tokio::io::AsyncReadExt;

    let legacy = dest.with_extension("download.part");
    let Ok(meta) = tokio::fs::symlink_metadata(&legacy).await else {
        return Ok(());
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > file_size {
        return Ok(());
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return Ok(());
    }
    let Ok(file) = tokio::fs::File::open(&legacy).await else {
        return Ok(());
    };
    let file = file.into_std().await;
    if file.try_lock().is_err() {
        return Ok(());
    }
    let mut reader = tokio::fs::File::from_std(file);
    let client = link.client;
    let mut buffer = vec![0u8; 64 * 1024];
    for (offset, len) in chunk_ranges(meta.len(), 0, DEFAULT_CHUNK_SIZE) {
        let parked = Instant::now();
        control.checkpoint().await?;
        if parked.elapsed() >= URL_REFRESH_AFTER {
            link.current.clear();
        }
        let bytes = loop {
            let url = link.get().await?;
            match fetch_chunk(client, url, offset, len, file_size, opts.rate.as_deref()).await {
                Ok(bytes) => break bytes,
                Err(error) => link.renew(error, control).await?,
            }
        };
        for segment in bytes.chunks(buffer.len()) {
            control.checkpoint().await?;
            let local = &mut buffer[..segment.len()];
            if reader.read_exact(local).await.is_err() || local != segment {
                return Ok(());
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
    Ok(())
}

/// 下载文件（支持暂停 / 恢复 / 取消 / 断点续传）
///
/// 暂停语义：入口处若已经是暂停态，立即返回 [`DownloadOutcome::Paused`]
/// （不创建任何文件、不联网）。活跃实例在分片边界挂起，保留文件句柄，
/// 前台暂停或退出应用则返回暂停结果并保留已落盘前缀。
///
/// `.part` 按偏移顺序写入，长度用于续传。存在可验证 MD5 时，发布前
/// 校验已有前缀和本次新写入的全部内容。
pub async fn download(
    client: &TianyiClient,
    file: &FileObject,
    dest_path: &Path,
    opts: &DownloadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<DownloadOutcome> {
    // 负值不能视作空文件，否则会直接走离线发布路径并覆盖已有目标。
    let size = u64::try_from(file.size)
        .map_err(|_| Error::InvalidRequest("下载文件大小不能为负数".into()))?;
    download_impl(
        client,
        DownloadSource::Cloud(file),
        size,
        dest_path,
        opts,
        progress,
        control,
    )
    .await
}

#[cfg(test)]
type TestLinks = std::sync::Mutex<std::collections::VecDeque<String>>;

pub(super) enum DownloadSource<'a> {
    Cloud(&'a FileObject),
    #[cfg(test)]
    Direct(&'a str),
    #[cfg(test)]
    Rotating(&'a TestLinks, &'a str),
}

impl DownloadSource<'_> {
    async fn resolve(&self, client: &TianyiClient) -> Result<String> {
        match self {
            // 仅直链查询是可重放的签名 GET。分片地址本身的拒绝由 DownloadLink 处理。
            Self::Cloud(file) => {
                let query = || client.get_download_url(&file.id);
                client.read_with_refresh(query).await
            }
            #[cfg(test)]
            Self::Direct(url) => Ok((*url).to_owned()),
            #[cfg(test)]
            Self::Rotating(links, _) => links
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| Error::Transfer("unexpected link request".into())),
        }
    }
}

/// 旧前缀验证和所有下载轮次共用一个刷新预算，只有 Range GET 能消耗它。
struct DownloadLink<'a> {
    client: &'a TianyiClient,
    source: &'a DownloadSource<'a>,
    current: String,
    renewed: bool,
}

impl DownloadLink<'_> {
    async fn get(&mut self) -> Result<&str> {
        if self.current.is_empty() {
            self.current = self.source.resolve(self.client).await?;
        }
        Ok(&self.current)
    }

    async fn renew(&mut self, error: Error, control: &TransferControl) -> Result<()> {
        if self.renewed || !matches!(error.http_status(), Some(401 | 403)) {
            return Err(error);
        }
        control.checkpoint().await?;
        let next = self.source.resolve(self.client).await?;
        if next.is_empty() || next == self.current {
            return Err(error);
        }
        self.renewed = true;
        self.current = next;
        control.checkpoint().await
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
    let mut link = DownloadLink {
        client,
        source: &source,
        current: String::new(),
        renewed: false,
    };
    let missing = match tokio::fs::symlink_metadata(&part_path).await {
        Ok(meta) if !meta.is_file() => {
            return Err(Error::Transfer("下载临时路径不是普通文件".into()))
        }
        Ok(_) => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(e.into()),
    };
    if missing && opts.resume {
        match migrate_legacy(&mut link, dest_path, &part_path, file_size, opts, control).await {
            Ok(()) => {}
            Err(Error::Paused) => return Ok(DownloadOutcome::Paused),
            Err(Error::Canceled) => return Ok(DownloadOutcome::Canceled),
            Err(e) => return Err(e),
        }
    }

    let version = match &source {
        DownloadSource::Cloud(file) if !file.md5.is_empty() => file.md5.as_str(),
        #[cfg(test)]
        DownloadSource::Rotating(_, digest) => *digest,
        _ => "",
    };
    let mut prefix = Prefix::open(&part_path, opts.resume, file_size, version).await?;
    let result = async {
        prefix.restore(control).await?;
        // 空文件和完整断点直接进入同一条校验与发布路径。
        while prefix.written() < file_size {
            control.checkpoint().await?;
            let round = DownloadRound {
                client,
                url: link.get().await?,
                file_size,
                opts,
                control,
                progress: &progress,
            };
            // 正常轮次至少写入一个分片。被拒绝时整轮在途请求已释放，最多额外重开一次。
            match round.run(&mut prefix).await {
                Ok(()) => link.current.clear(),
                Err(error) => link.renew(error, control).await?,
            }
        }
        control.checkpoint().await
    }
    .await;
    match result {
        Ok(()) => {
            prefix.publish(dest_path, file_size).await?;
            progress(file_size);
            info!("download completed: {} bytes", file_size);
            Ok(DownloadOutcome::Completed)
        }
        Err(Error::Paused) => {
            info!("download paused: {} / {file_size} bytes", prefix.written());
            Ok(DownloadOutcome::Paused)
        }
        Err(Error::Canceled) => {
            if let Err(e) = prefix.discard().await {
                warn!("remove .part after cancel failed: {e}");
            }
            Ok(DownloadOutcome::Canceled)
        }
        Err(error) => Err(error),
    }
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
    async fn run(&self, prefix: &mut Prefix<'_>) -> Result<()> {
        let chunk_size = chunk_size_or_default(self.opts.chunk_size).min(BODY_BUDGET);
        let chunks = chunk_ranges(self.file_size, prefix.written(), chunk_size);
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
            prefix.append(&chunk?).await?;
            (self.progress)(prefix.written());

            let parked_at = Instant::now();
            self.control.checkpoint().await?;
            if parked_at.elapsed() >= URL_REFRESH_AFTER {
                // 丢弃旧直链下的并发窗口。下一轮只从已确认的偏移继续。
                break;
            }
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::scripted_server;

    #[tokio::test]
    async fn link_query_refreshes_an_expired_login_at_most_once() {
        let expired = r#"{"errorCode":"InvalidSessionKey"}"#;
        let session = r#"{
            "res_code":0,"res_message":"ok","loginName":"fixture","keepAlive":10,
            "sessionKey":"renewed","sessionSecret":"fixture",
            "familySessionKey":"family","familySessionSecret":"fixture"
        }"#;
        let success = r#"{"fileDownloadUrl":"https://download.invalid/object"}"#;
        let file = FileObject {
            id: "object".into(),
            ..Default::default()
        };
        for reply in [success, expired] {
            let (base, server) = scripted_server(vec![expired, session, reply]).await;
            let mut client = TianyiClient::new(Default::default(), Default::default());
            client.api_base = base;
            let transfer = client.clone_for_transfer();
            let result = DownloadSource::Cloud(&file).resolve(&transfer).await;
            assert_eq!(client.token().session_key, "renewed");
            if reply == expired {
                assert!(result.unwrap_err().is_session_invalid());
            } else {
                assert_eq!(result.unwrap(), "https://download.invalid/object");
            }
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 3);
            assert!(requests[1].starts_with("GET /getSessionForPC.action?"));
            for i in [0, 2] {
                assert!(requests[i].starts_with("GET /getFileDownloadUrl.action?"));
                assert!(requests[i].contains("fileId=object"));
            }
            let renewed = requests[2].to_ascii_lowercase();
            assert!(renewed.contains("sessionkey: renewed"));
        }
    }

    #[tokio::test]
    async fn ordinary_link_denial_does_not_refresh_the_login() {
        let (base, server) = scripted_server(vec![r#"{"errorCode":"Denied"}"#]).await;
        let mut client = TianyiClient::new(Default::default(), Default::default());
        client.api_base = base;
        let file = FileObject {
            id: "object".into(),
            ..Default::default()
        };
        let source = DownloadSource::Cloud(&file);
        let error = source.resolve(&client).await.unwrap_err();
        assert_eq!(error.code_name(), Some("Denied"));
        assert_eq!(server.await.unwrap().len(), 1);
    }
}
