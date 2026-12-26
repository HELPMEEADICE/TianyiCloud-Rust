//! 落盘小工具：整份覆盖写的原子路径
//!
//! `std::fs::write` 先截断目标再写：中途失败（进程被杀、掉电、磁盘写满）留下的就是
//! 半截文件，而读回方的解析失败几乎等价于「数据不存在」——一次写坏就等于丢光历史。
//! 这里统一成「同目录临时文件 → fsync → rename」，目标路径上于是永远只有
//! 「上一份完整内容」或「这一份完整内容」两种状态。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 进程内临时文件序号
///
/// 临时名只有带上 pid 和这个序号才唯一：固定 `\<name>.tmp\` 时，两个实例（或同一实例
/// 的两个线程）会写同一个临时文件，先 rename 的那个拿到的是别人还没写完的内容。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 原子覆盖写入
///
/// 临时文件必须与目标**同目录**：`%TEMP%` 与配置目录经常不在同一个卷上，跨卷 rename
/// 会直接失败（EXDEV）。先 `sync_all` 再 rename，rename 成功时内容已经在盘上，
/// 不会出现「文件名换了、内容却还在页缓存里丢了」。
///
/// 代价：崩在 write 与 rename 之间会留下一个孤儿 `<name>.tmp-<pid>-<序号>`。这类残留
/// 只能靠唯一名避开互相覆盖，**不能**靠写之前删掉同前缀文件来收——那删掉的正是别人
/// 此刻正在写的那个。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // PID 重用时可能碰到旧进程留下的临时文件。只清理由本次调用创建的文件。
    let (tmp, mut file) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = sibling_path(path, &format!("tmp-{}-{seq}", std::process::id()));
        match options.open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

/// 损坏文件的留档名：`config.json` + `corrupt-1` → `config.json.corrupt-1`
///
/// 调用方持有文档写锁。同秒重复损坏时使用独立后缀，绝不复用最后一份旧留档。
pub(crate) fn corrupt_path(path: &Path) -> PathBuf {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    archive_name(path, secs)
}

fn archive_name(path: &Path, secs: u64) -> PathBuf {
    let base = sibling_path(path, &format!("corrupt-{secs}"));
    match base.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => base,
        _ => sibling_path(path, &format!("corrupt-{secs}-{}", uuid::Uuid::new_v4())),
    }
}

/// 与目标同目录、同名前缀的兄弟路径：`config.json` + `corrupt-1` → `config.json.corrupt-1`
///
/// 只改文件名不动父目录，保证临时/留档文件与目标同卷。
pub(crate) fn sibling_path(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{name}.{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tianyi-fsutil-{tag}-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("读取临时目录")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect()
    }

    #[test]
    fn archive_never_reuses_the_last_numbered_backup() {
        let dir = tmp_dir("archives");
        let path = dir.join("config.json");
        for n in 0..12 {
            let name = archive_name(&path, 123);
            assert!(!name.exists());
            std::fs::write(name, n.to_string()).unwrap();
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 12);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 两个线程同时写同一路径：临时名唯一，谁都不覆盖谁；结束后目标里必须是
    /// **某一份完整内容**（不是两份交错的半截），且不留 `.tmp-*` 残留。
    #[test]
    fn concurrent_write_atomic_keeps_target_intact() {
        let dir = tmp_dir("concurrent");
        let path = dir.join("shared.json");
        let payload_a = "a".repeat(64 * 1024);
        let payload_b = "b".repeat(64 * 1024);

        let handles: Vec<_> = [payload_a.clone(), payload_b.clone()]
            .into_iter()
            .map(|payload| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..16 {
                        write_atomic(&path, payload.as_bytes()).expect("并发写必须成功");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("写线程不应 panic");
        }

        let got = std::fs::read_to_string(&path).expect("目标文件必须存在");
        assert!(
            got == payload_a || got == payload_b,
            "目标内容必须是其中一份完整内容，实际长度 {}",
            got.len()
        );
        let left = leftovers(&dir);
        assert!(left.is_empty(), "rename 之后不应残留临时文件：{left:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_replace_cleans_up_only_its_own_temp() {
        let dir = tmp_dir("failure");
        let dest = dir.join("directory");
        std::fs::create_dir(&dest).unwrap();
        let other = sibling_path(&dest, "tmp-other");
        std::fs::write(&other, b"keep").unwrap();
        assert!(write_atomic(&dest, b"new").is_err());
        assert_eq!(std::fs::read(&other).unwrap(), b"keep");
        assert_eq!(leftovers(&dir).len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
