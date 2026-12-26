//! 本地目录遍历、云端目录创建和整批进度。

use super::upload::upload_in_session;
use super::{ProgressCallback, UploadOptions, UploadOutcome};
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
    let client = &client.clone_for_transfer();
    control.checkpoint().await?;
    let dir_name = local_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("folder")
        .to_string();
    let folder = client.create_folder(parent_folder_id, &dir_name).await?;
    upload_tree(client, &folder.id, local_dir, opts, progress, control).await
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
    upload_tree(
        &client.clone_for_transfer(),
        folder_id,
        local_dir,
        opts,
        progress,
        control,
    )
    .await
}

async fn upload_tree(
    client: &TianyiClient,
    folder_id: &str,
    local_dir: &Path,
    opts: &UploadOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> Result<usize> {
    control.checkpoint().await?;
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
            match upload_in_session(client, folder_id, path.as_path(), opts, report, control)
                .await?
            {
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
    crate::cloudpath::visit_local_files(root, || true, |path, _| out.push(path));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::UploadSource;

    #[tokio::test]
    async fn regular_file_source_rejects_directories_and_scans_nested_files() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let file = root.join("sub").join("a");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"sample").unwrap();
        let mut paths = Vec::new();
        collect_local_files(&root, &mut paths);
        assert_eq!(paths, std::slice::from_ref(&file));
        assert_eq!(crate::cloudpath::dir_size(&root), 6);
        assert_eq!(file.as_path().size().await.unwrap(), 6);
        assert!(matches!(
            root.as_path().size().await,
            Err(Error::Unsupported(_))
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nested_links_do_not_recurse_but_explicit_file_links_are_readable() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let sub = root.join("dir");
        std::fs::create_dir_all(&sub).unwrap();
        let file = root.join("file");
        std::fs::write(&file, b"data").unwrap();
        let link = root.join("file-link");
        symlink(&file, &link).unwrap();
        symlink(&root, sub.join("loop")).unwrap();
        assert_eq!(crate::cloudpath::dir_size(&root), 8);
        let mut paths = Vec::new();
        collect_local_files(&root, &mut paths);
        paths.sort();
        assert_eq!(paths, [file, link.clone()]);
        assert_eq!(link.as_path().size().await.unwrap(), 4);
        let mut client = TianyiClient::new(Default::default(), Default::default());
        client.api_base = "http://127.0.0.1:1".into();
        client.set_upload_base("http://127.0.0.1:1");
        let result = upload_folder_contents_recursive(
            &client,
            "0",
            &sub,
            &UploadOptions::default(),
            Arc::new(|_| panic!("unexpected progress")),
            &TransferControl::new(),
        )
        .await;
        assert!(matches!(result, Err(Error::Unsupported(_))));
        std::fs::remove_dir_all(root).unwrap();
    }
}
