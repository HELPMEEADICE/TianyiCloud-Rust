//! 可重复读取的上传来源，以及与 HTTP 无关的分片和哈希计算。

use crate::error::{Error, Result};
use crate::ratelimit::RateLimiter;
use crate::task::TransferControl;
use md5::{Digest, Md5};
use sha1::Sha1;
use std::future::Future;
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt};

/// 文件、内存或虚拟文件。上传期间内容必须稳定。
///
/// 协议需要先对完整内容计算摘要，再为并发分片分别打开独立的读取位置。
/// `open_at` 不得在并行调用间共享读游标，返回的 reader 从 offset 开始读取。
pub trait UploadSource: Sync {
    type Reader: AsyncRead + Unpin + Send;

    fn name(&self) -> &str;
    fn size(&self) -> impl Future<Output = Result<u64>> + Send;
    fn open_at(&self, offset: u64) -> impl Future<Output = Result<Self::Reader>> + Send;

    /// 仅本地来源可在相邻路径生成 CAS torrent。
    fn local_path(&self) -> Option<&Path> {
        None
    }
}

impl UploadSource for Path {
    type Reader = tokio::fs::File;

    fn name(&self) -> &str {
        self.file_name().and_then(|s| s.to_str()).unwrap_or("file")
    }

    async fn size(&self) -> Result<u64> {
        let meta = tokio::fs::metadata(self).await?;
        if !meta.is_file() {
            // 不对管道、设备或作为文件遇到的目录链接执行 open：可能永久阻塞或越界遍历。
            return Err(Error::Unsupported(
                "只可上传普通文件，目录链接请作为独立目录选择".into(),
            ));
        }
        Ok(meta.len())
    }

    async fn open_at(&self, offset: u64) -> Result<Self::Reader> {
        let mut file = tokio::fs::File::open(self).await?;
        if offset != 0 {
            file.seek(SeekFrom::Start(offset)).await?;
        }
        Ok(file)
    }

    fn local_path(&self) -> Option<&Path> {
        Some(self)
    }
}

/// 借用内存中的字节。创建不同分片的 reader 时仅切片，不复制整个来源。
pub struct MemoryUpload<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

impl<'a> UploadSource for MemoryUpload<'a> {
    type Reader = &'a [u8];

    fn name(&self) -> &str {
        self.name
    }

    async fn size(&self) -> Result<u64> {
        Ok(self.data.len() as u64)
    }

    async fn open_at(&self, offset: u64) -> Result<Self::Reader> {
        usize::try_from(offset)
            .ok()
            .and_then(|offset| self.data.get(offset..))
            .ok_or_else(|| Error::Transfer("分片超出数据范围".into()))
    }
}

/// 整文件与分片各用一个增量上下文。固定 1 MiB 工作缓冲，短读不会改变分片边界。
pub(super) struct Digests {
    pub whole: String,
    pub parts: Vec<String>,
    pub piece_sha1s: Vec<u8>,
}

pub(super) async fn compute_md5s<S: UploadSource + ?Sized>(
    source: &S,
    size: u64,
    part_size: u64,
    torrent: bool,
    control: &TransferControl,
) -> Result<Digests> {
    let mut reader = source.open_at(0).await?;
    let mut whole = Md5::new();
    let mut parts = Vec::new();
    let mut piece_sha1s = Vec::new();
    let mut buf = vec![0; size.min(1024 * 1024) as usize];
    for (_, len) in super::chunk_ranges(size, 0, part_size) {
        let mut part = Md5::new();
        let mut sha = torrent.then(Sha1::new);
        let mut remaining = len;
        while remaining > 0 {
            control.checkpoint().await?;
            let n = remaining.min(buf.len() as u64) as usize;
            reader.read_exact(&mut buf[..n]).await?;
            let data = &buf[..n];
            whole.update(data);
            part.update(data);
            if let Some(sha) = &mut sha {
                sha.update(data);
            }
            remaining -= n as u64;
        }
        parts.push(hex::encode_upper(part.finalize()));
        if let Some(sha) = sha {
            piece_sha1s.extend_from_slice(&sha.finalize());
        }
    }
    if reader.read(&mut [0u8; 1]).await? != 0 {
        return Err(Error::Transfer("哈希计算过程中数据长度发生变化".into()));
    }
    let whole = hex::encode_upper(whole.finalize());
    if size == 0 {
        parts.push(whole.clone());
    }
    Ok(Digests {
        whole,
        parts,
        piece_sha1s,
    })
}

/// PUT 使用实际校验过的同一个缓冲。分段读取时核对摘要，限速时每 64 KiB 记账。
pub(super) async fn read_part_throttled<S: UploadSource + ?Sized>(
    source: &S,
    range: std::ops::Range<u64>,
    file_size: u64,
    expected: [u8; 16],
    rate: Option<&RateLimiter>,
    control: &TransferControl,
) -> Result<Vec<u8>> {
    if range.start > range.end || range.end > file_size {
        return Err(Error::Transfer("分片超出数据范围".into()));
    }
    let len = range.end - range.start;
    let mut reader = source.open_at(range.start).await?;
    let size = usize::try_from(len).map_err(|_| Error::Transfer("上传分片过大".into()))?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(size)
        .map_err(|e| Error::Transfer(e.to_string()))?;
    buf.resize(size, 0);
    let step = if rate.is_some() {
        64 * 1024
    } else {
        1024 * 1024
    };
    let mut digest = Md5::new();
    for segment in buf.chunks_mut(step) {
        control.checkpoint().await?;
        reader.read_exact(segment).await?;
        let bytes = segment.len() as u64;
        digest.update(segment);
        if let Some(rate) = rate {
            rate.acquire(bytes).await;
        }
    }
    // 最后一片还要拒绝追加的数据，包括摘要阶段为空的来源。
    let actual: [u8; 16] = digest.finalize().into();
    if actual != expected || (range.end == file_size && reader.read(&mut [0u8; 1]).await? != 0) {
        return Err(Error::Transfer("上传期间来源内容发生变化".into()));
    }
    Ok(buf)
}
