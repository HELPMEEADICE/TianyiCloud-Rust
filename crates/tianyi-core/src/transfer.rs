//! 上传/下载传输实现
//!
//! 上传：initMultiUpload → getMultiUploadUrls → 分片 PUT → commitMultiUploadFile
//! 下载：getDownloadUrl → 并发 Range 分片下载 → 断点续传
//!
//! 两条链路都接受一个 [`crate::task::TransferControl`]，在关键边界做协作式检查点：
//! 暂停会在检查点挂起（future 保活，恢复后从原处继续，不重新初始化会话），
//! 取消则在检查点退出。暂停永远不能变成“失败”，取消也永远不能留下半个文件。

mod download;
mod folder;
mod protocol;
mod source;
mod upload;

pub use download::{
    download, parse_content_range, plan_chunks, DownloadOptions, DownloadOutcome,
    DEFAULT_CHUNK_SIZE,
};
pub use folder::{collect_local_files, upload_folder_contents_recursive, upload_folder_recursive};
pub use protocol::{
    commit_multipart_upload, get_multi_upload_urls, init_multipart_upload, parse_http_headers,
    put_part,
};
pub use source::{MemoryUpload, UploadSource};
pub use upload::{upload, upload_source, UploadOptions, UploadOutcome};

use std::sync::Arc;

/// 进度回调类型：接收已传输字节数
pub type ProgressCallback = Arc<dyn Fn(u64) + Send + Sync>;

fn chunk_ranges(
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

/// 仅用于幂等的 Range GET 与同一授权下的同一片 PUT，绝不用于初始化或提交。
fn retry_chunk(error: &crate::Error) -> bool {
    crate::retry::is_retryable(error) || matches!(error, crate::Error::Http(e) if e.is_body())
}

#[cfg(test)]
mod tests;
