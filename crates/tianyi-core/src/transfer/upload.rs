//! 单文件分片、哈希、秒传与上传调度。

use super::protocol::{
    commit_multipart_upload, get_multi_upload_urls, init_multipart_upload, parse_http_headers,
    put_part_bytes,
};
use super::source::{compute_md5s, read_part_throttled, Digests, UploadSource};
use super::ProgressCallback;
use crate::client::TianyiClient;
use crate::crypto;
use crate::error::{Error, Result};
use crate::models::CommitFile;
use crate::ratelimit::RateLimiter;
use crate::task::{ControlState, TransferControl};
use futures::stream::StreamExt;
use log::{info, warn};
use std::path::Path;
use std::sync::Arc;

/// 上传选项
#[derive(Debug, Clone)]
pub struct UploadOptions {
    pub overwrite: bool,
    pub rapid_upload: bool,
    pub thread_count: u32,
    /// 非正值按协议自动选片。显式大小也须满足分片数和单片内存约束。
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
    /// 入口暂停、前台暂停或退出应用，未提交远端文件。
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
/// （不打开文件、不联网、不算 MD5）。活跃实例暂停时在检查点挂起，
/// 保留上传会话与哈希。前台暂停或退出应用时结束实例，再次上传需重新初始化。
pub async fn upload(
    client: &TianyiClient,
    parent_folder_id: &str,
    local_path: &Path,
    opts: &UploadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<UploadOutcome> {
    upload_source(
        client,
        parent_folder_id,
        local_path,
        opts,
        progress,
        control,
    )
    .await
}

/// 从可重复读的来源上传。先读取完整文件的摘要，未命中秒传时再按并发窗口读取上传分片。
/// 未提供本地路径的来源不生成 torrent 文件。
pub async fn upload_source<S: UploadSource + ?Sized>(
    client: &TianyiClient,
    parent_folder_id: &str,
    source: &S,
    opts: &UploadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<UploadOutcome> {
    upload_in_session(
        &client.clone_for_transfer(),
        parent_folder_id,
        source,
        opts,
        progress,
        control,
    )
    .await
}

/// 目录上传共用调用方在遍历开始前冻结的空间，逐个文件复用该视图。
pub(super) async fn upload_in_session<S: UploadSource + ?Sized>(
    client: &TianyiClient,
    parent_folder_id: &str,
    source: &S,
    opts: &UploadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<UploadOutcome> {
    match control.entry_state() {
        ControlState::Canceled => return Ok(UploadOutcome::Canceled),
        ControlState::Paused => return Ok(UploadOutcome::Paused),
        ControlState::Running => {}
    }
    let result = async {
        let plan = UploadPlan::prepare(source, opts, control).await?;
        control.checkpoint().await?;
        // 两种上传模式的初始化参数相同。未命中也复用返回的上传会话。
        let init = init_multipart_upload(
            client,
            parent_folder_id,
            source.name(),
            plan.size,
            &plan.hashes.whole,
            &plan.hashes.parts,
            plan.part_size as i64,
        )
        .await?;
        let existing = init.file_data_exists == 1;
        if !existing {
            plan.upload_parts(client, &init.upload_file_id, opts, &progress, control)
                .await?;
        } else if opts.rapid_upload {
            info!("rapid upload: remote data exists");
        }
        control.checkpoint().await?;
        // 秒传不会重读正文，普通上传的末片也可能最先结束。
        if source.size().await? != plan.size {
            return Err(Error::Transfer("上传期间来源长度发生变化".into()));
        }
        control.checkpoint().await?;
        // 提交只执行一次。服务端已确认时必须报告完成，不能被稍后到达的取消覆盖。
        let commit = commit_multipart_upload(client, &init.upload_file_id, opts.overwrite).await?;
        if !existing && !plan.hashes.piece_sha1s.is_empty() {
            plan.write_torrent().await;
        }
        progress(plan.size);
        Ok(UploadOutcome::Completed(commit))
    }
    .await;
    result.or_else(into_upload_result)
}

struct UploadPlan<'a, S: ?Sized> {
    source: &'a S,
    size: u64,
    part_size: u64,
    hashes: Digests,
}

impl<'a, S: UploadSource + ?Sized> UploadPlan<'a, S> {
    async fn prepare(
        source: &'a S,
        opts: &UploadOptions,
        control: &TransferControl,
    ) -> Result<Self> {
        let size = source.size().await?;
        let signed_size =
            i64::try_from(size).map_err(|_| Error::Transfer("上传文件过大".into()))?;
        let automatic = crypto::part_size(signed_size) as u64;
        let part_size = if opts.part_size > 0 {
            opts.part_size as u64
        } else {
            automatic
        };
        // 与 crypto::part_size 采用的最大分片数一致。先验证，避免异常选项撑爆摘要表。
        let count = size.div_ceil(part_size).max(1);
        if count > 1999 || part_size.min(size) > automatic.max(super::BODY_BUDGET) {
            return Err(Error::Transfer("上传分片数量或大小超出限制".into()));
        }
        let torrent = opts.generate_torrent && source.local_path().is_some();
        let hashes = compute_md5s(source, size, part_size, torrent, control).await?;
        if count != hashes.parts.len() as u64 {
            return Err(Error::Transfer("上传数据长度与分片数量不符".into()));
        }
        Ok(Self {
            source,
            size,
            part_size,
            hashes,
        })
    }

    async fn upload_parts(
        &self,
        client: &TianyiClient,
        upload_file_id: &str,
        opts: &UploadOptions,
        progress: &ProgressCallback,
        control: &TransferControl,
    ) -> Result<()> {
        // 只为窗口内的分片构造请求，退出时 drop 全部在途 future。
        let mut parts = futures::stream::iter(0..self.hashes.parts.len())
            .map(|index| {
                self.upload_part(client, upload_file_id, index, opts.rate.as_deref(), control)
            })
            .buffer_unordered(super::parallel_chunks(opts.thread_count, self.part_size));
        let mut uploaded = 0;
        while let Some(result) = parts.next().await {
            uploaded += result?;
            progress(uploaded);
        }
        Ok(())
    }

    async fn upload_part(
        &self,
        client: &TianyiClient,
        upload_file_id: &str,
        index: usize,
        rate: Option<&RateLimiter>,
        control: &TransferControl,
    ) -> Result<u64> {
        let part_no = index + 1;
        let mut hash = [0u8; 16];
        hex::decode_to_slice(&self.hashes.parts[index], &mut hash)
            .map_err(|_| Error::Transfer("无效的分片摘要".into()))?;
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash);
        let part_info = format!("{part_no}-{b64}");
        control.checkpoint().await?;
        let urls = get_multi_upload_urls(client, upload_file_id, &[part_info]).await?;
        let (_, url) = urls
            .into_iter()
            .find(|(n, _)| *n as usize == part_no)
            .ok_or_else(|| Error::Transfer(format!("没有分片 {part_no} 的上传授权")))?;
        let headers = parse_http_headers(&url.request_header);
        control.checkpoint().await?;
        let offset = index as u64 * self.part_size;
        let len = self.part_size.min(self.size - offset);
        let data = read_part_throttled(
            self.source,
            offset..offset + len,
            self.size,
            hash,
            rate,
            control,
        )
        .await?;
        let buf = bytes::Bytes::from(data);
        let mut attempt = 0;
        loop {
            control.checkpoint().await?;
            attempt += 1;
            match put_part_bytes(client, &url.request_url, &headers, buf.clone()).await {
                Ok(()) => return Ok(len),
                Err(e) if attempt < 3 && super::retry_chunk(&e) => {
                    warn!("part {part_no} put failed (try {attempt}), retrying");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn write_torrent(&self) {
        let Some(path) = self.source.local_path() else {
            return;
        };
        match crate::torrent::generate_torrent(
            self.source.name(),
            self.size as i64,
            &self.hashes.whole,
            &self.hashes.parts,
            self.part_size as i64,
            &self.hashes.piece_sha1s,
        ) {
            Ok(data) => {
                if let Err(e) =
                    tokio::fs::write(path.with_added_extension("cas.torrent"), data).await
                {
                    warn!("写入 CAS torrent 失败: {e}");
                }
            }
            Err(e) => warn!("生成 CAS torrent 失败: {e}"),
        }
    }
}
