//! 运行中的作业独占自己的 ID。整表事务只负责认领和落盘，不跨网络请求持锁。

use super::TableStore;
use crate::flock::{lock_exclusive_checked, try_lock_exclusive, FileLock};
use crate::fsutil::sibling_path;
use crate::{lock_or_recover, Error, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn lease_path(table: &Path, id: u64) -> PathBuf {
    sibling_path(table, &format!("run-{id}.lock"))
}

/// 一次执行的所有权。与工作 future 一起保存，直到记录结果或放弃本次执行。
/// 进程异常退出时系统会释放文件锁，遗留的空锁文件本身不表示仍在执行。
#[must_use = "传输结束前必须持有执行租约"]
pub struct TaskLease {
    store: Arc<TableStore>,
    id: u64,
    file: Option<FileLock>,
}

impl TaskLease {
    /// 所有认领者先持有任务表写锁，再非阻塞地尝试取得单个任务锁。
    pub(super) fn acquire(store: &Arc<TableStore>, id: u64) -> Result<Self> {
        let busy = || Error::InvalidRequest(format!("任务 {id} 已被占用"));
        let file = store
            .path
            .as_deref()
            .map(|path| {
                lock_exclusive_checked(&lease_path(path, id), Duration::ZERO)?.ok_or_else(busy)
            })
            .transpose()?;
        match lock_or_recover(&store.active).entry(id) {
            std::collections::hash_map::Entry::Occupied(_) => return Err(busy()),
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(false);
            }
        }
        Ok(Self {
            store: Arc::clone(store),
            id,
            file,
        })
    }

    pub(super) fn held_elsewhere(store: &TableStore, id: u64) -> Result<bool> {
        let Some(path) = &store.path else {
            return Ok(false);
        };
        if lock_or_recover(&store.active).contains_key(&id) {
            return Ok(false);
        }
        let path = lease_path(path, id);
        Ok(path.try_exists()? && lock_exclusive_checked(&path, Duration::ZERO)?.is_none())
    }
}

impl Drop for TaskLease {
    fn drop(&mut self) {
        // 和认领共用整表锁，避免释放与删除之间别的实例已锁住同一路径。
        // 若锁正忙，保留可复用的空文件，析构不排队等待。
        let table = self.store.path.as_deref();
        let guard = table.and_then(|path| try_lock_exclusive(&sibling_path(path, "lock")));
        {
            let mut active = lock_or_recover(&self.store.active);
            drop(self.file.take());
            active.remove(&self.id);
        }
        if let (Some(path), Some(_guard)) = (table, guard) {
            let path = lease_path(path, self.id);
            if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == 0) {
                if let Err(e) = std::fs::remove_file(path) {
                    log::debug!("未清理任务 {} 的空租约文件：{e}", self.id);
                }
            }
        }
    }
}
