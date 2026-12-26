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
mod upload;

pub use download::{download, plan_chunks, DownloadOptions, DownloadOutcome, DEFAULT_CHUNK_SIZE};
pub use folder::{collect_local_files, upload_folder_contents_recursive, upload_folder_recursive};
pub use protocol::{
    commit_multipart_upload, get_multi_upload_urls, init_multipart_upload, parse_http_headers,
    put_part,
};
pub use upload::{upload, UploadOptions, UploadOutcome};

use std::sync::Arc;

/// 进度回调类型：接收已传输字节数
pub type ProgressCallback = Arc<dyn Fn(u64) + Send + Sync>;

#[cfg(test)]
mod tests;
