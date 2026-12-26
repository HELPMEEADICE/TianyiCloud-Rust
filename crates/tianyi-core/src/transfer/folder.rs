//! 本地目录遍历、云端目录创建和整批进度。

use super::{upload, ProgressCallback, UploadOptions, UploadOutcome};
use crate::client::TianyiClient;
use crate::error::{Error, Result};
use crate::task::TransferControl;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// 递归上传一个本地文件夹到云端目录。
///
/// 在 `parent_folder_id` 下创建与 `local_dir` 同名的子文件夹，然后递归上传其中的
/// 所有文件（子目录逐层建文件夹）。进度回调累计整个文件夹的字节数。
/// 返回上传的文件总数。
///
/// 暂停/取消会以 `Err(Error::Paused)` / `Err(Error::Canceled)` 向上传播
/// （`Error::is_interrupted()` 可判别）。因为每个文件都由服务端在 commit 时
/// 原子创建，中断不会留下半个已提交的文件。
pub async fn upload_folder_recursive(
    client: &TianyiClient,
    parent_folder_id: &str,
    local_dir: &Path,
    opts: &UploadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<usize> {
    control.checkpoint().await?;
    let dir_name = local_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("folder")
        .to_string();
    let folder = client.create_folder(parent_folder_id, &dir_name).await?;
    upload_folder_contents_recursive(client, &folder.id, local_dir, opts, progress, control).await
}

/// 上传文件夹下的全部内容（不新建顶层文件夹），返回文件总数。
///
/// 中断语义同 [`upload_folder_recursive`]。
pub async fn upload_folder_contents_recursive(
    client: &TianyiClient,
    folder_id: &str,
    local_dir: &Path,
    opts: &UploadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<usize> {
    let mut count = 0usize;
    // 显式保存每层的父目录和迭代位置，深层目录无需递归轮询 future。
    let mut stack = vec![(folder_id.to_owned(), tokio::fs::read_dir(local_dir).await?)];
    let total = Arc::new(AtomicU64::new(0));
    while let Some((folder_id, entries)) = stack.last_mut() {
        control.checkpoint().await?;
        let Some(entry) = entries.next_entry().await? else {
            stack.pop();
            continue;
        };
        let path = entry.path();
        let ft = entry.file_type().await?;
        if ft.is_dir() {
            let name = entry.file_name().to_str().unwrap_or("folder").to_string();
            let child = client.create_folder(folder_id, &name).await?;
            stack.push((child.id, tokio::fs::read_dir(&path).await?));
        } else {
            // upload 回报单文件累计值（完成时可能重复），每个文件只取一次起始偏移。
            let offset = total.load(Ordering::Relaxed);
            let total = total.clone();
            let progress = progress.clone();
            let report = Arc::new(move |bytes: u64| {
                let done = offset.saturating_add(bytes);
                total.store(done, Ordering::Relaxed);
                progress(done);
            });
            match upload(client, folder_id, &path, opts, report, control).await? {
                UploadOutcome::Completed(_) => count += 1,
                UploadOutcome::Paused => return Err(Error::Paused),
                UploadOutcome::Canceled => return Err(Error::Canceled),
            }
        }
    }
    Ok(count)
}

/// 递归列出本地文件夹下的所有文件路径（用于拖入上传批量注册任务）
pub fn collect_local_files(root: &Path, out: &mut Vec<std::path::PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_local_files(&path, out);
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
}
