//! 上传/下载传输实现
//!
//! 上传：initMultiUpload → getMultiUploadUrls → 分片 PUT → commitMultiUploadFile
//! 下载：getDownloadUrl → 并发 Range 分片下载 → 断点续传
//!
//! 两条链路都接受一个 [`crate::task::TransferControl`]，在关键边界做协作式检查点：
//! 默认暂停会挂起同一个 future。前台暂停及应用退出时结束实例并保留下载进度。
//! 用户取消则退出并尝试删除本次下载的临时文件。

mod download;
mod folder;
mod protocol;
mod source;
mod upload;

pub use crate::task::control::ProgressCallback;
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

/// 每次传输的分片正文预算，不含 HTTP、文件系统和摘要表的额外空间。
/// 超大文件的协议上传分片可能单独超过预算，此时只允许一片在途。
const BODY_BUDGET: u64 = 256 * 1024 * 1024;

fn parallel_chunks(requested: u32, chunk_bytes: u64) -> usize {
    // GUI 最多允许 8 路。配置文件和公开入口也必须有上界，避免一次填满所有 future。
    let by_size = (BODY_BUDGET / chunk_bytes.max(1)).max(1);
    by_size.min(u64::from(requested.clamp(1, 8))) as usize
}

fn chunk_size_or_default(size: u64) -> u64 {
    if size == 0 {
        DEFAULT_CHUNK_SIZE
    } else {
        size
    }
}

fn chunk_ranges(
    file_size: u64,
    mut offset: u64,
    chunk_size: u64,
) -> impl Iterator<Item = (u64, u64)> {
    let chunk_size = chunk_size_or_default(chunk_size);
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
