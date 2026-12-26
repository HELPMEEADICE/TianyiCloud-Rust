//! 单文件分片、哈希、秒传与上传调度。

use super::protocol::{
    commit_multipart_upload, get_multi_upload_urls, init_multipart_upload, parse_http_headers,
    put_part_bytes,
};
use super::ProgressCallback;
use crate::client::TianyiClient;
use crate::crypto;
use crate::error::{Error, Result};
use crate::models::CommitFile;
use crate::ratelimit::RateLimiter;
use crate::task::{ControlState, TransferControl};
use futures::stream::StreamExt;
use log::{info, warn};
use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// 上传读取节流的步长：64 KiB
///
/// 取 64 KiB 的理由：它既是 tokio 定时器精度（约 1 ms）下「1 MiB/s 时每步约
/// 64 ms」这种不会空转的粒度，又足够小，让桶的租借误差不超过一步。
/// 再小（4 KiB）会让低速率下的租借次数变成原来的 16 倍，唤醒开销盖过带宽本身。
const UPLOAD_THROTTLE_STEP: usize = 64 * 1024;

/// 上传选项
#[derive(Debug, Clone)]
pub struct UploadOptions {
    pub overwrite: bool,
    pub rapid_upload: bool,
    pub thread_count: u32,
    pub part_size: i64,
    pub generate_torrent: bool,
    /// 上传限速桶（`None` = 不限速，零额外开销）
    ///
    /// 放在选项里而不是做成全局单例：限速是「这一批传输」的属性，
    /// 由调用方按当前配置造一个桶交给整批任务，N 个并发分片才会共享同一份额度
    /// （挂在分片任务上就变成每片一份，聚合速率会翻 N 倍）。
    pub rate: Option<Arc<RateLimiter>>,
}

impl Default for UploadOptions {
    fn default() -> Self {
        UploadOptions {
            overwrite: true,
            rapid_upload: true,
            thread_count: 3,
            // 0 = 按文件大小自动计算分片大小（crypto::part_size），
            // 与 OpenList 189pc 一致，避免大文件分片数超过服务端限制
            part_size: 0,
            generate_torrent: false,
            rate: None,
        }
    }
}

/// 上传结果
#[derive(Debug)]
pub enum UploadOutcome {
    /// 已完成（服务端已提交）
    Completed(CommitFile),
    /// 用户暂停（未提交任何内容，`upload_file_id` 会话保留在活着的 future 里）
    Paused,
    /// 用户取消（未提交，已上传的分片由服务端自行回收）
    Canceled,
}

/// 把中断错误翻译成上传结果；非中断错误原样返回
fn into_upload_result(e: Error) -> Result<UploadOutcome> {
    match e {
        Error::Paused => Ok(UploadOutcome::Paused),
        Error::Canceled => Ok(UploadOutcome::Canceled),
        other => Err(other),
    }
}

/// 上传入口
///
/// 暂停语义：入口处若已经是暂停态，立即返回 [`UploadOutcome::Paused`]
/// （不打开文件、不联网、不算 MD5）；传输过程中暂停则在检查点挂起，
/// 整个 future 保活——`upload_file_id` 会话与已算好的 MD5 都还在，
/// 恢复后直接从下一个分片继续，不会重新初始化也不会重新计算哈希。
pub async fn upload(
    client: &TianyiClient,
    parent_folder_id: &str,
    local_path: &Path,
    opts: &UploadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<UploadOutcome> {
    // 入口非阻塞观察：暂停态直接让出，不产生任何副作用
    match control.state() {
        ControlState::Canceled => return Ok(UploadOutcome::Canceled),
        ControlState::Paused => return Ok(UploadOutcome::Paused),
        ControlState::Running => {}
    }

    let file = tokio::fs::File::open(local_path).await?;
    let meta = file.metadata().await?;
    let file_size = meta.len();
    let file_name = local_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();

    // 计算分片大小
    let part_size = if opts.part_size > 0 {
        opts.part_size
    } else {
        crypto::part_size(file_size as i64)
    };

    // 计算整文件 MD5 + 分片 MD5 + SHA-1 piece hashes（一次性读取计算）
    // 计算期间在每个分片边界响应暂停：哈希上下文保留，恢复后接着算
    let (file_md5, slice_md5s, piece_sha1s) =
        match compute_md5s(local_path, part_size, control).await {
            Ok(v) => v,
            Err(e) => return into_upload_result(e),
        };
    // 秒传与普通上传使用相同初始化请求。命中时按服务器指示直接提交；
    // 未命中时复用同一 uploadFileId，提交结果不明时绝不能重放整笔写操作。
    // 初始化多分片上传
    if let Err(e) = control.checkpoint().await {
        return into_upload_result(e);
    }
    let init = init_multipart_upload(
        client,
        parent_folder_id,
        &file_name,
        file_size,
        &file_md5,
        &slice_md5s,
        part_size,
    )
    .await?;
    if init.file_data_exists == 1 {
        if opts.rapid_upload {
            info!("rapid upload: remote data exists");
        }
        // 服务端已有，直接提交（提交前仍要响应取消，避免“取消后仍创建文件”）
        if let Err(e) = control.checkpoint().await {
            return into_upload_result(e);
        }
        let commit = commit_multipart_upload(client, &init.upload_file_id, opts.overwrite).await?;
        progress(file_size);
        return Ok(UploadOutcome::Completed(commit));
    }

    // 计算分片数
    let part_size_u = part_size as u64;
    let count = file_size.div_ceil(part_size_u).max(1);
    if count != slice_md5s.len() as u64 {
        return Err(Error::Transfer("上传数据长度与分片数量不符".into()));
    }

    // 只为并发窗口内的分片构造请求。失败或取消时，丢弃流会一起释放在途请求。
    let thread_count = opts.thread_count.max(1) as usize;
    let upload_file_id = &init.upload_file_id;
    let rate = opts.rate.as_deref();
    let hashes = &slice_md5s;
    let mut parts = futures::stream::iter(0..hashes.len())
        .map(|i| async move {
            let part_no = i + 1;
            let hex_bytes =
                hex::decode(&hashes[i]).map_err(|_| Error::Transfer("无效的分片摘要".into()))?;
            let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hex_bytes);
            let part_info = format!("{part_no}-{b64}");
            control.checkpoint().await?;
            let urls = get_multi_upload_urls(client, upload_file_id, &[part_info]).await?;
            // 一个响应可同时携带多个分片授权，不能以列表顺序决定本地读取偏移。
            let (_, url) = urls
                .into_iter()
                .find(|(n, _)| *n as usize == part_no)
                .ok_or_else(|| Error::Transfer(format!("没有分片 {part_no} 的上传授权")))?;
            let headers = parse_http_headers(&url.request_header);
            control.checkpoint().await?;
            let offset = i as u64 * part_size_u;
            let len = part_size_u.min(file_size - offset);

            // 读分片数据（限速在这里记账：见 read_part_throttled）
            let buf = bytes::Bytes::from(read_part_throttled(local_path, offset, len, rate).await?);

            let mut attempt = 0;
            loop {
                control.checkpoint().await?;
                attempt += 1;
                match put_part_bytes(client, &url.request_url, &headers, buf.clone()).await {
                    Ok(()) => break,
                    Err(e) if attempt < 3 && super::retry_chunk(&e) => {
                        warn!("part {part_no} put failed (try {attempt}), retrying");
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok::<_, Error>(len)
        })
        .buffer_unordered(thread_count);
    let mut uploaded = 0;
    while let Some(result) = parts.next().await {
        match result {
            Ok(len) => {
                uploaded += len;
                progress(uploaded);
            }
            Err(e) => return into_upload_result(e),
        }
    }

    // 只有全部分片都成功后才提交：暂停/取消永远不会走到这里，
    // 因此不可能产生“提交了一半”的文件，也不可能重复提交。
    if let Err(e) = control.checkpoint().await {
        return into_upload_result(e);
    }
    info!("all {} parts uploaded, committing", count);
    let commit = commit_multipart_upload(client, &init.upload_file_id, opts.overwrite).await?;
    // 生成 CAS torrent（可选，异步不影响结果）
    if opts.generate_torrent && !piece_sha1s.is_empty() && file_size > 0 {
        let torrent_name = format!("{}.cas.torrent", file_name);
        match crate::torrent::generate_torrent(
            &file_name,
            file_size as i64,
            &file_md5,
            &slice_md5s,
            part_size_u as i64,
            &piece_sha1s,
        ) {
            Ok(torrent_data) => {
                let torrent_path = local_path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join(&torrent_name);
                if let Err(e) = tokio::fs::write(&torrent_path, &torrent_data).await {
                    warn!("写入 CAS torrent 失败: {e}");
                } else {
                    info!("已生成 CAS torrent: {}", torrent_path.display());
                }
            }
            Err(e) => warn!("生成 CAS torrent 失败: {e}"),
        }
    }

    progress(file_size);
    Ok(UploadOutcome::Completed(commit))
}

/// 读取一个上传分片的数据，按 [`UPLOAD_THROTTLE_STEP`] 步长逐块租借令牌
///
/// 为什么在**读取侧**记账：分片必须先整片读进内存，才能算出与服务端分片一致的
/// `Content-Length` 再一次性 PUT（流式 body 会变成 chunked 传输，天翼云的分片上传
/// 接口不接受）。所以限速只能落在「把这一片读进来」这一段：每读一块就按**实际读到的
/// 字节数**向共享桶租借，N 个并发分片因此共用同一份额度，聚合速率被压在设定值附近。
///
/// 代价：租借发生在发送之前，线上速率会略低于设定值（读取与 PUT 串行叠加），
/// 偏差方向保守——只会更慢，不会超额。粒度是「每 64 KiB 一次租借」，
/// 而不是「每 64 KiB 一次网络写」。
///
/// `rate == None` 走上面那条一次读完的直通分支：不加锁、不 sleep、
/// 连分块循环都不进，与引入限速前的代码逐行等价。
pub(super) async fn read_part_throttled(
    path: &Path,
    offset: u64,
    len: u64,
    rate: Option<&RateLimiter>,
) -> Result<Vec<u8>> {
    let mut f = tokio::fs::File::open(path).await?;
    f.seek(SeekFrom::Start(offset)).await?;
    let mut buf = vec![0u8; len as usize];
    let Some(rate) = rate else {
        // 不限速：与引入限速前完全一致（含 EOF 的错误种类）
        f.read_exact(&mut buf).await?;
        return Ok(buf);
    };

    let mut filled = 0usize;
    while filled < buf.len() {
        let step = UPLOAD_THROTTLE_STEP.min(buf.len() - filled);
        let n = f.read(&mut buf[filled..filled + step]).await?;
        if n == 0 {
            // 文件在传输过程中被截断：按分片数据不足报错（原来是 read_exact 的
            // UnexpectedEof，语义等价，都不属于「可中断」错误）
            return Err(Error::Transfer(format!(
                "分片数据不足：期望 {len} 字节，实读 {filled}"
            )));
        }
        // 按**实际读到的字节数**记账：短读不会多租借
        rate.acquire(n as u64).await;
        filled += n;
    }
    Ok(buf)
}

/// 计算整文件 MD5、各分片 MD5、各分片 SHA-1 piece hash
///
/// 每读完一个完整分片做一次检查点：暂停在这里挂起，哈希上下文（`Md5`/`Sha1`
/// 的中间状态）不会被丢弃，恢复后从下一个分片接着算。
pub(super) async fn compute_md5s(
    path: &Path,
    part_size: i64,
    control: &TransferControl,
) -> Result<(String, Vec<String>, Vec<u8>)> {
    use md5::Digest;
    use md5::Md5;
    use sha1::Sha1;

    let mut file = tokio::fs::File::open(path).await?;
    let mut whole = Md5::new();
    let mut parts = Vec::new();
    let mut part_sha1s = Vec::new();
    let mut part_buf = Vec::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let part_size = part_size as u64;

    // 与 OpenList 189pc FastUpload 保持一致：分片 MD5 是分片内容哈希的 hex，
    // 而非分片原始字节的 hex
    // 与 OpenList 189pc FastUpload 保持一致：
    // 分片 MD5 = MD5(分片内容) 的大写 hex；partInfo 的 base64 由这些 hex 解码而来
    let flush_part =
        |part_buf: &[u8], whole: &mut Md5, parts: &mut Vec<String>, part_sha1s: &mut Vec<u8>| {
            whole.update(part_buf);
            let h = Md5::digest(part_buf);
            parts.push(hex::encode_upper(h.as_slice()));
            let h = Sha1::digest(part_buf);
            part_sha1s.extend_from_slice(&h);
        };

    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        part_buf.extend_from_slice(&buf[..n]);
        if part_buf.len() as u64 >= part_size {
            flush_part(&part_buf, &mut whole, &mut parts, &mut part_sha1s);
            part_buf.clear();
            // 分片边界：响应暂停/取消
            control.checkpoint().await?;
        }
    }
    if !part_buf.is_empty() {
        flush_part(&part_buf, &mut whole, &mut parts, &mut part_sha1s);
    }
    if parts.is_empty() {
        // 空文件：一个分片，MD5 为空内容 MD5；无需 SHA-1 piece hash
        let h = Md5::digest([]);
        parts.push(hex::encode_upper(h.as_slice()));
    }

    let whole_hex = hex::encode_upper(whole.finalize().as_slice());
    Ok((whole_hex, parts, part_sha1s))
}
