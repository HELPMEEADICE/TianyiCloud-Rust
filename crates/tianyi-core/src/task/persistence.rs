//! 任务表持久化。进程内先锁 writer 再锁磁盘；内存锁只覆盖取快照和合并，不跨磁盘 I/O。

use super::Task;
use crate::error::{Error, Result};
use crate::fsutil::{corrupt_path, sibling_path, write_atomic};
use crate::lock_or_recover;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

const LOCK_BUSY_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Touched,
    Removed,
}

/// 行和改动记录共用同一把锁，不能取得「旧行 + 新标记」这样的混合快照。
#[derive(Default)]
pub(super) struct Table {
    pub(super) rows: Vec<Task>,
    changes: HashMap<u64, Change>,
}

impl Table {
    pub(super) fn touch(&mut self, id: u64) {
        self.changes.insert(id, Change::Touched);
    }

    pub(super) fn remove_where(&mut self, predicate: impl Fn(&Task) -> bool) -> usize {
        let before = self.rows.len();
        self.rows.retain(|task| {
            if !predicate(task) {
                return true;
            }
            self.changes.insert(task.id, Change::Removed);
            false
        });
        before - self.rows.len()
    }

    fn snapshot(&mut self) -> Self {
        Self {
            rows: self.rows.clone(),
            changes: std::mem::take(&mut self.changes),
        }
    }

    /// 只覆盖被标记的行。其他行以磁盘为准，包括其他进程已经删除的行。
    fn merge(&self, mut disk: Vec<Task>, local: Vec<Task>) -> Vec<Task> {
        if !self.changes.is_empty() {
            disk.retain(|task| !self.changes.contains_key(&task.id));
            disk.extend(
                local
                    .into_iter()
                    .filter(|task| self.changes.get(&task.id) == Some(&Change::Touched)),
            );
        }
        disk.sort_by_key(|task| task.id);
        disk
    }

    /// 写盘过程中产生的进度或增删必须保留，交给下一轮写盘。
    fn accept(&mut self, merged: Vec<Task>) {
        self.rows = if self.changes.is_empty() {
            merged
        } else {
            let local = std::mem::take(&mut self.rows);
            self.merge(merged, local)
        };
    }

    /// 失败时归还快照中的标记；同一 id 的更新以更晚发生的操作为准。
    fn restore(&mut self, changes: HashMap<u64, Change>) {
        for (id, change) in changes {
            self.changes.entry(id).or_insert(change);
        }
    }
}

pub(super) struct TableStore {
    table: Mutex<Table>,
    next_id: Mutex<u64>,
    path: Option<PathBuf>,
    writer: Mutex<()>,
    pub(super) writes: AtomicU64,
}

impl TableStore {
    pub(super) fn new(path: Option<PathBuf>) -> Self {
        let rows = path
            .as_deref()
            .and_then(|path| {
                if !path.exists() {
                    return None;
                }
                // 启动和写入共用损坏留档流程。锁忙时只读，避免改名其他进程刚写好的文件。
                let guard =
                    crate::flock::lock_exclusive(&sibling_path(path, "lock"), LOCK_BUSY_TIMEOUT);
                read_table(path, guard.is_some()).unwrap_or_else(|e| {
                    log::warn!("无法读取任务表：{e}");
                    None
                })
            })
            .unwrap_or_default();
        let next = rows
            .iter()
            .map(|task| task.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        Self {
            table: Mutex::new(Table {
                rows,
                ..Default::default()
            }),
            next_id: Mutex::new(next),
            path,
            writer: Mutex::new(()),
            writes: AtomicU64::new(0),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Table> {
        lock_or_recover(&self.table)
    }

    pub(super) fn persistent(&self) -> bool {
        self.path.is_some()
    }

    pub(super) fn next_id(&self) -> u64 {
        let mut next = lock_or_recover(&self.next_id);
        let id = *next;
        *next = id.wrapping_add(1);
        id
    }

    pub(super) fn persist(&self) -> bool {
        if !self.persistent() {
            return false;
        }
        match self.commit(Vec::new()) {
            Ok(_) => true,
            Err(e) => {
                log::warn!("写入任务表失败：{e}");
                false
            }
        }
    }

    /// 在同一临界区读取最新 ID、分配新任务、原子替换整表。失败的入队不会出现在内存里。
    pub(super) fn commit(&self, additions: Vec<Task>) -> Result<Vec<u64>> {
        let _serial = lock_or_recover(&self.writer);
        let _guard = self
            .path
            .as_deref()
            .map(|path| {
                crate::flock::lock_exclusive(&sibling_path(path, "lock"), LOCK_BUSY_TIMEOUT)
                    .ok_or_else(|| {
                        Error::Io(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "无法锁定任务表",
                        ))
                    })
            })
            .transpose()?;
        let disk = self
            .path
            .as_deref()
            .map(|path| read_table(path, true))
            .transpose()?
            .flatten();
        let mut snapshot = self.lock().snapshot();
        let local = std::mem::take(&mut snapshot.rows);
        let mut merged = match disk {
            Some(disk) => snapshot.merge(disk, local),
            None => local,
        };
        match self.append_and_write(&mut merged, additions) {
            Ok(ids) => {
                self.lock().accept(merged);
                Ok(ids)
            }
            Err(e) => {
                self.lock().restore(snapshot.changes);
                Err(e)
            }
        }
    }

    fn append_and_write(&self, merged: &mut Vec<Task>, additions: Vec<Task>) -> Result<Vec<u64>> {
        let mut ids = Vec::with_capacity(additions.len());
        let first = merged
            .iter()
            .map(|task| task.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let base = {
            let mut next = lock_or_recover(&self.next_id);
            let base = (*next).max(first);
            *next = base
                .checked_add(additions.len() as u64)
                .ok_or_else(|| Error::Config("任务 ID 已用尽".into()))?;
            base
        };
        for (i, mut task) in additions.into_iter().enumerate() {
            task.id = base + i as u64;
            ids.push(task.id);
            merged.push(task);
        }
        if let Some(path) = &self.path {
            write_atomic(path, &serde_json::to_vec(merged)?)?;
            self.writes.fetch_add(1, Ordering::SeqCst);
        }
        Ok(ids)
    }
}

/// 只有真实缺失或已成功留档才视为没有历史。权限错误、改名失败等必须阻止覆盖。
fn read_table(path: &Path, archive: bool) -> Result<Option<Vec<Task>>> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match serde_json::from_slice(&data) {
        Ok(rows) => Ok(Some(rows)),
        Err(e) if archive => {
            let archived = corrupt_path(path);
            std::fs::rename(path, &archived)?;
            log::warn!(
                "任务表解析失败（第 {} 行），已留档为 {}",
                e.line(),
                archived.display()
            );
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskDirection;

    fn row(id: u64) -> Task {
        let mut row = Task::pending(
            TaskDirection::Download,
            id.to_string(),
            8,
            "out".into(),
            "0".into(),
        );
        row.id = id;
        row
    }

    #[test]
    fn successful_write_keeps_in_flight_changes_and_external_rows() {
        let mut table = Table {
            rows: vec![row(1), row(2)],
            ..Default::default()
        };
        table.touch(1);
        let mut snapshot = table.snapshot();
        let before = std::mem::take(&mut snapshot.rows);
        let disk = snapshot.merge(vec![row(2), row(3)], before);

        // 一个写者已拿到快照，fsync 期间来自其他线程的修改不应被确认掉。
        table.rows[0].bytes_done = 5;
        table.touch(1);
        table.remove_where(|row| row.id == 2);
        table.rows.push(row(4));
        table.touch(4);
        table.accept(disk.clone());
        assert_eq!(
            table.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [1, 3, 4]
        );
        assert_eq!(table.rows[0].bytes_done, 5);
        let next = table.merge(disk, table.rows.clone());
        assert_eq!(next.iter().map(|row| row.id).collect::<Vec<_>>(), [1, 3, 4]);
        assert_eq!(next[0].bytes_done, 5);
    }

    #[test]
    fn failed_write_does_not_override_newer_removals() {
        let mut table = Table {
            rows: vec![row(1), row(2)],
            ..Default::default()
        };
        table.touch(1);
        table.touch(2);
        let snapshot = table.snapshot();
        table.remove_where(|row| row.id == 1);
        table.restore(snapshot.changes);
        let merged = table.merge(vec![row(1)], table.rows.clone());
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, 2);
    }
}
