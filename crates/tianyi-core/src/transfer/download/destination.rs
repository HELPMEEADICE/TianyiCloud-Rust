//! 下载目标的独占租约。两个不同账号即使使用不同的临时文件，也不能同时发布到同一路径。
//! Windows 对 .part 本体加锁会阻止读取暂停时的合法前缀，所以使用单独的短名锁。

use super::DownloadSource;
use crate::client::TianyiClient;
use crate::error::{Error, Result};
use sha1::{Digest, Sha1};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// 只用于生成稳定短文件名。目标目录由父路径隔离，各字段带长度前缀。
fn digest(dest: &Path, fields: &[&[u8]]) -> String {
    let name = dest.file_name().unwrap_or_default();
    #[cfg(windows)]
    let name = name.to_string_lossy().to_lowercase();
    #[cfg(windows)]
    let bytes = name.as_bytes();
    #[cfg(not(windows))]
    let bytes = name.as_encoded_bytes();
    let mut hasher = Sha1::new();
    for field in std::iter::once(bytes).chain(fields.iter().copied()) {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field);
    }
    hex::encode(hasher.finalize())
}

pub(in crate::transfer) fn part_path_of(
    dest: &Path,
    client: &TianyiClient,
    source: &DownloadSource<'_>,
    size: u64,
) -> PathBuf {
    let account = client.account();
    let owner = if account.username.is_empty() {
        &account.token.login_name
    } else {
        &account.username
    };
    let (file_id, version) = match source {
        DownloadSource::Cloud(file) => {
            let version = if file.md5.is_empty() {
                &file.last_op_time
            } else {
                &file.md5
            };
            (file.id.as_str(), version.as_str())
        }
        #[cfg(test)]
        DownloadSource::Direct(_) => ("file-id", ""),
    };
    let family = if account.is_family() {
        account.family_id.as_str()
    } else {
        ""
    };
    let tag = digest(
        dest,
        &[
            owner.as_bytes(),
            &[u8::from(account.is_family())],
            family.as_bytes(),
            file_id.as_bytes(),
            version.as_bytes(),
            &size.to_le_bytes(),
        ],
    );
    dest.with_file_name(format!(".tianyi-{tag}.part"))
}

fn lock_path(dest: &Path) -> PathBuf {
    dest.with_file_name(format!(".tianyi-{}.lock", digest(dest, &[])))
}

/// 始终持有到最后一次 flush、rename 或取消清理完成。错误和 future 被丢弃也会释放。
pub(super) struct DestinationLock {
    _file: File,
    #[cfg(unix)]
    created_path: Option<PathBuf>,
}

impl DestinationLock {
    pub(super) async fn acquire(dest: &Path) -> Result<Self> {
        let path = lock_path(dest);
        tokio::task::spawn_blocking(move || Self::open(path))
            .await
            .map_err(|_| Error::Transfer("下载目标锁线程异常".into()))?
            .map_err(Error::Io)
    }

    #[cfg(windows)]
    fn open(path: PathBuf) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        // 仅新建，拒绝已有文件或链接。关闭最后一个句柄或进程崩溃时交给系统删除。
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x04000000;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(path)?;
        Ok(Self { _file: file })
    }

    #[cfg(unix)]
    fn open(path: PathBuf) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let (file, created) = match OpenOptions::new()
            .read(true)
            .write(true)
            .mode(0o600)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => (file, true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // 崩溃可能留下空锁。预先存在的路径只读、绝不改写或删除。
                let meta = path.symlink_metadata()?;
                if !meta.is_file() || meta.len() != 0 {
                    return Err(e);
                }
                (File::open(&path)?, false)
            }
            Err(e) => return Err(e),
        };
        file.try_lock().map_err(io::Error::from)?;
        // 上一个持有者可能在本次 open 与加锁之间 unlink，旧 inode 上的锁不能保护新路径。
        if !Self::owns_path(&file, &path) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "下载目标锁已更换",
            ));
        }
        Ok(Self {
            _file: file,
            created_path: created.then_some(path),
        })
    }

    #[cfg(unix)]
    fn owns_path(file: &File, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let (Ok(open), Ok(current)) = (file.metadata(), path.symlink_metadata()) else {
            return false;
        };
        current.is_file()
            && current.nlink() == 1
            && current.len() == 0
            && open.dev() == current.dev()
            && open.ino() == current.ino()
    }
}

#[cfg(unix)]
impl Drop for DestinationLock {
    fn drop(&mut self) {
        if let Some(path) = &self.created_path {
            if Self::owns_path(&self._file, path) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lease_excludes_other_writers_releases_and_preserves_existing_files() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("out.txt");
        let path = lock_path(&dest);
        let held = DestinationLock::acquire(&dest).await.unwrap();
        assert!(DestinationLock::acquire(&dest).await.is_err());
        drop(held);
        drop(DestinationLock::acquire(&dest).await.unwrap());
        assert!(!path.exists());
        std::fs::write(&path, b"existing").unwrap();
        assert!(DestinationLock::acquire(&dest).await.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"existing");
        #[cfg(unix)]
        {
            let other = dir.join("link.txt");
            std::os::unix::fs::symlink(&path, lock_path(&other)).unwrap();
            assert!(DestinationLock::acquire(&other).await.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"existing");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
