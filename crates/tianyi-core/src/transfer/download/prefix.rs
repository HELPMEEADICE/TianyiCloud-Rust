//! 有序下载的本地前缀。已确认的偏移和可选的全文件摘要跨直链轮次延续。

use crate::task::TransferControl;
use crate::{Error, Result};
use md5::{Digest, Md5};
use std::fs::Metadata;
use std::io::SeekFrom;
use std::path::Path;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const HASH_BLOCK: usize = 1024 * 1024;

#[cfg(windows)]
fn link_count(file: &std::fs::File) -> std::io::Result<u32> {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    // fileapi.h 的 BY_HANDLE_FILE_INFORMATION。每个 FILETIME 由两个 DWORD 构成。
    #[repr(C)]
    #[derive(Default)]
    struct FileInfo {
        _attributes: u32,
        _creation_time: [u32; 2],
        _access_time: [u32; 2],
        _write_time: [u32; 2],
        _volume_serial: u32,
        _size_high: u32,
        _size_low: u32,
        links: u32,
        _index_high: u32,
        _index_low: u32,
    }
    const _: () = {
        assert!(std::mem::size_of::<FileInfo>() == 52);
        assert!(std::mem::align_of::<FileInfo>() == 4);
        assert!(std::mem::offset_of!(FileInfo, links) == 40);
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(file: RawHandle, info: *mut FileInfo) -> i32;
    }

    let mut info = FileInfo::default();
    // SAFETY: file 拥有已打开的普通文件句柄，整个同步调用期间保持有效。
    // 输出独占且满足上述 ABI。系统不接管句柄、不保留指针，失败时不使用输出。
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.links)
}

pub(super) enum Access {
    InspectLegacy,
    Write,
}

/// 在同一个打开的句柄上核对链接数，检查前绝不截断。旧格式只读并持锁至迁移结束。
pub(super) async fn open_checked(path: &Path, access: Access) -> Result<(File, Metadata)> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let write = matches!(access, Access::Write);
        let file = std::fs::OpenOptions::new()
            .create(write)
            .truncate(false)
            .read(true)
            .write(write)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(Error::Transfer("下载临时路径不是普通文件".into()));
        }
        #[cfg(unix)]
        let links = std::os::unix::fs::MetadataExt::nlink(&meta);
        #[cfg(windows)]
        let links = link_count(&file)?;
        #[cfg(any(unix, windows))]
        if links != 1 {
            return Err(Error::Transfer("下载临时文件链接数异常".into()));
        }
        if !write {
            file.try_lock().map_err(std::io::Error::from)?;
        }
        Ok((File::from_std(file), meta))
    })
    .await
    .map_err(|_| Error::Transfer("下载临时文件检查线程异常".into()))?
}

pub(super) struct Prefix<'a> {
    path: &'a Path,
    file: File,
    written: u64,
    digest: Option<(Md5, [u8; 16])>,
}

impl<'a> Prefix<'a> {
    pub(super) async fn open(
        path: &'a Path,
        resume: bool,
        size: u64,
        version: &str,
    ) -> Result<Self> {
        let (file, meta) = open_checked(path, Access::Write).await?;
        let written = if resume && meta.len() <= size {
            meta.len()
        } else {
            file.set_len(0).await?;
            0
        };
        // 旧任务可能只有不透明的版本标签。仅显式的 32 位十六进制 MD5 参与校验。
        let mut expected = [0; 16];
        let digest = hex::decode_to_slice(version, &mut expected)
            .ok()
            .map(|()| (Md5::new(), expected));
        Ok(Self {
            path,
            file,
            written,
            digest,
        })
    }

    pub(super) fn written(&self) -> u64 {
        self.written
    }

    /// 只读已有前缀一次。无可验证摘要时保持原来的按长度续传，不额外读取正文。
    pub(super) async fn restore(&mut self, control: &TransferControl) -> Result<()> {
        if self.written == 0 {
            return Ok(());
        }
        let Some((digest, _)) = &mut self.digest else {
            self.file.seek(SeekFrom::Start(self.written)).await?;
            return Ok(());
        };
        let mut remaining = self.written;
        let mut block = vec![0; remaining.min(HASH_BLOCK as u64) as usize];
        while remaining > 0 {
            control.checkpoint().await?;
            let n = remaining.min(block.len() as u64) as usize;
            self.file.read_exact(&mut block[..n]).await?;
            digest.update(&block[..n]);
            remaining -= n as u64;
        }
        Ok(())
    }

    /// 网络缓冲即摘要输入，不再为校验复制或回读新写入的数据。
    pub(super) async fn append(&mut self, bytes: &[u8]) -> Result<()> {
        if let Some((digest, _)) = &mut self.digest {
            for block in bytes.chunks(HASH_BLOCK) {
                self.file.write_all(block).await?;
                digest.update(block);
            }
        } else {
            self.file.write_all(bytes).await?;
        }
        self.file.flush().await?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// 必须关闭文件后才改名。摘要失败的完整断点不能让以后的恢复反复命中。
    pub(super) async fn publish(mut self, dest: &Path, size: u64) -> Result<()> {
        self.file.flush().await?;
        if self.written != size || self.file.metadata().await?.len() != size {
            return Err(Error::Transfer("下载临时文件长度发生变化".into()));
        }
        drop(self.file);
        if let Some((digest, expected)) = self.digest {
            let actual: [u8; 16] = digest.finalize().into();
            if actual != expected {
                tokio::fs::remove_file(self.path).await?;
                return Err(Error::Transfer("下载内容与远端文件摘要不符".into()));
            }
        }
        tokio::fs::rename(self.path, dest).await?;
        Ok(())
    }

    pub(super) async fn discard(self) -> Result<()> {
        drop(self.file);
        tokio::fs::remove_file(self.path).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resume_checks_both_saved_prefix_and_later_rounds_before_replacing_target() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("file.part");
        let dest = dir.join("file");
        let mut bytes = vec![1; HASH_BLOCK + 3];
        bytes.extend_from_slice(b"last");
        let size = bytes.len() as u64;
        let version = crate::crypto::md5_hex(&bytes);
        for bad in [Some(HASH_BLOCK), Some(bytes.len() - 1), None] {
            let mut data = bytes.clone();
            if let Some(i) = bad {
                data[i] ^= 1;
            }
            std::fs::write(&dest, b"original").unwrap();
            let split = HASH_BLOCK + 1;
            std::fs::write(&path, &data[..split]).unwrap();
            let mut prefix = Prefix::open(&path, true, size, &version).await.unwrap();
            prefix.restore(&TransferControl::new()).await.unwrap();
            assert_eq!(prefix.written(), split as u64);
            prefix.append(&data[split..split + 2]).await.unwrap();
            prefix.append(&data[split + 2..]).await.unwrap();
            assert_eq!(prefix.written(), size);
            let published = prefix.publish(&dest, size).await;
            if bad.is_some() {
                assert!(matches!(published, Err(Error::Transfer(_))));
                assert_eq!(std::fs::read(&dest).unwrap(), b"original");
            } else {
                published.unwrap();
                assert_eq!(std::fs::read(&dest).unwrap(), bytes);
            }
            assert!(!path.exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
