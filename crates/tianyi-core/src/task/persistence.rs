//! 任务表持久化。进程内先锁 writer 再锁磁盘；内存锁只覆盖取快照和合并，不跨磁盘 I/O。

mod lease;

pub use lease::TaskLease;

use super::{Task, TaskEdit, TaskStatus};
use crate::error::{Error, Result};
use crate::flock::FileLock;
use crate::fsutil::{corrupt_path, sibling_path, write_atomic};
use crate::lock_or_recover;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const LOCK_BUSY_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Touched,
    Removed,
}

#[derive(Clone, Copy)]
struct RowEdit {
    id: u64,
    from: TaskStatus,
    action: TaskEdit,
}

impl RowEdit {
    fn apply(self, table: &mut Table) -> bool {
        let Some(row) = table.rows.iter_mut().find(|row| row.id == self.id) else {
            return false;
        };
        if row.status != self.from {
            return false;
        }
        if matches!(self.action, TaskEdit::Remove) {
            table.rows.retain(|row| row.id != self.id);
            table.revisions.remove(&self.id);
            table.changes.remove(&self.id);
            true
        } else {
            self.action.prepare(row)
        }
    }
}

/// 只在磁盘数组中携带修订号。旧行没有此字段；不存在的行与没有修订号的行不同。
/// 每次修改都分配新值，即使删除后同 ID、同名、同内容的任务也来自另一代。
#[derive(Deserialize, Serialize)]
struct DiskRow<T> {
    #[serde(flatten)]
    task: T,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revision: Option<u64>,
}

/// 行和改动记录共用同一把锁，不能取得「旧行 + 新标记」这样的混合快照。
#[derive(Default)]
pub(super) struct Table {
    pub(super) rows: Vec<Task>,
    // 只属于本次调度，排队、认领、运行与暂停期间保留。外部修订不继承旧控制句柄。
    pub(super) local_pending: HashSet<u64>,
    changes: HashMap<u64, Change>,
    revisions: HashMap<u64, Option<u64>>,
}

impl Table {
    fn status(&self, id: u64) -> Option<TaskStatus> {
        self.rows.iter().find(|row| row.id == id).map(|r| r.status)
    }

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
            self.local_pending.remove(&task.id);
            false
        });
        before - self.rows.len()
    }

    fn snapshot(&mut self) -> Self {
        Self {
            rows: self.rows.clone(),
            local_pending: HashSet::new(),
            changes: std::mem::take(&mut self.changes),
            revisions: self.revisions.clone(),
        }
    }

    /// 标出全部外部变化，覆盖取快照后、本次写盘完成前才被本地线程修改的行。
    fn conflicts(&self, disk: &Table) -> HashSet<u64> {
        self.revisions
            .keys()
            .chain(disk.revisions.keys())
            .copied()
            .filter(|id| self.revisions.get(id) != disk.revisions.get(id))
            .collect()
    }

    fn apply_to(&mut self, disk: &mut Table, conflicts: &HashSet<u64>) -> bool {
        let before = self.changes.len();
        self.changes.retain(|id, _| !conflicts.contains(id));
        for (&id, change) in &self.changes {
            match change {
                Change::Touched => {
                    disk.revisions.insert(id, Some(rand::random()));
                }
                Change::Removed => {
                    disk.revisions.remove(&id);
                }
            }
        }
        let local = std::mem::take(&mut self.rows);
        disk.rows = self.merge(std::mem::take(&mut disk.rows), local);
        before != self.changes.len()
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
    fn accept(&mut self, merged: Table, conflicts: &HashSet<u64>) -> bool {
        let before = self.changes.len();
        self.changes.retain(|id, _| !conflicts.contains(id));
        for id in conflicts {
            self.local_pending.remove(id);
        }
        self.local_pending.extend(merged.local_pending);
        self.revisions = merged.revisions;
        self.rows = if self.changes.is_empty() {
            merged.rows
        } else {
            let local = std::mem::take(&mut self.rows);
            self.merge(merged.rows, local)
        };
        before != self.changes.len()
    }

    fn confirm(
        &mut self,
        merged: Table,
        conflicts: &HashSet<u64>,
        edit: Option<RowEdit>,
    ) -> Result<bool> {
        let late_conflict = self.accept(merged, conflicts);
        if let Some(command) = edit {
            if conflicts.contains(&command.id) {
                return Err(Error::InvalidRequest("任务已改变，请重新确认".into()));
            }
            // 目录大小或进度在 fsync 期间更新时，保留新值并补上同一行的状态转换。
            // 若状态本身已改变，apply 不会覆盖，交给 edit_locked 处理。
            if self.changes.contains_key(&command.id) {
                command.apply(self);
            }
            match self.status(command.id) {
                Some(TaskStatus::Pending | TaskStatus::Running) => {
                    self.local_pending.insert(command.id);
                }
                Some(TaskStatus::Paused) => {}
                _ => {
                    self.local_pending.remove(&command.id);
                }
            }
        }
        Ok(late_conflict)
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let rows: Vec<_> = self
            .rows
            .iter()
            .map(|task| DiskRow {
                task,
                revision: self.revisions.get(&task.id).copied().flatten(),
            })
            .collect();
        Ok(serde_json::to_vec(&rows)?)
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
    // false 为已取得单任务锁、尚未确认 Running；true 才能唤醒原执行实例。
    active: Mutex<HashMap<u64, bool>>,
    pub(super) writes: AtomicU64,
}

impl TableStore {
    pub(super) fn new(path: Option<PathBuf>) -> Self {
        let table = path
            .as_deref()
            .and_then(|path| {
                // 生产写者原子替换整表，普通读取无需排队争写锁。损坏时加锁重读再留档。
                let result = match read_table(path, false) {
                    Err(Error::Serde(_)) => {
                        let guard = Self::lock_table(path)
                            .inspect_err(|e| log::warn!("任务表留档前加锁失败：{e}"));
                        read_table(path, guard.is_ok())
                    }
                    result => result,
                };
                result
                    .inspect_err(|e| log::warn!("无法读取任务表：{e}"))
                    .ok()
            })
            .unwrap_or_default();
        let next = table
            .rows
            .iter()
            .map(|task| task.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        Self {
            table: Mutex::new(table),
            next_id: Mutex::new(next),
            path,
            writer: Mutex::new(()),
            active: Mutex::new(HashMap::new()),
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

    pub(super) fn is_running_here(&self, id: u64) -> bool {
        lock_or_recover(&self.active).get(&id) == Some(&true)
    }

    pub(super) fn running_elsewhere(&self, id: u64) -> bool {
        // 启动恢复时无法证明租约已释放，暂不把 Running 降级为 Paused。
        TaskLease::held_elsewhere(self, id).unwrap_or_else(|e| {
            log::warn!("检查任务 {id} 执行锁失败：{e}");
            true
        })
    }

    fn require_local(&self, id: u64) -> Result<()> {
        if self.lock().local_pending.contains(&id) {
            Ok(())
        } else {
            Err(Error::InvalidRequest("本地排队任务已失效".into()))
        }
    }

    pub(super) fn try_start(self: &Arc<Self>, id: u64, local: bool) -> Result<TaskLease> {
        let transaction = self.transaction()?;
        if local {
            self.require_local(id)?;
        }
        let lease = TaskLease::acquire(self, id)?;
        let result = self.edit_locked(id, TaskEdit::Start);
        if result.is_ok() {
            lock_or_recover(&self.active).insert(id, true);
        }
        drop(transaction);
        result?;
        Ok(lease)
    }

    fn require_idle(&self, id: u64) -> Result<()> {
        if self.is_running_here(id) || TaskLease::held_elsewhere(self, id)? {
            return Err(Error::InvalidRequest("当前任务仍有执行实例".into()));
        }
        Ok(())
    }

    pub(super) fn confirm_pending(&self, id: u64) -> Result<()> {
        let _transaction = self.transaction()?;
        self.require_idle(id)?;
        let disk = self
            .path
            .as_deref()
            .map(|path| read_table(path, false))
            .transpose()?;
        let table = self.lock();
        let pending = Some(TaskStatus::Pending);
        if table.status(id) != pending
            || disk.is_some_and(|other| {
                other.status(id) != pending || table.revisions.get(&id) != other.revisions.get(&id)
            })
        {
            return Err(Error::InvalidRequest("任务已改变，请重新确认".into()));
        }
        Ok(())
    }

    pub(super) fn edit(&self, id: u64, action: TaskEdit) -> Result<()> {
        let _transaction = self.transaction()?;
        self.require_idle(id)?;
        if matches!(action, TaskEdit::Requeue { local: true }) {
            self.require_local(id)?;
        }
        self.edit_locked(id, action)
    }

    fn edit_locked(&self, id: u64, action: TaskEdit) -> Result<()> {
        let from = self
            .lock()
            .status(id)
            .ok_or_else(|| Error::InvalidRequest("任务不存在".into()))?;
        let edit = RowEdit { id, from, action };
        self.commit_locked(Vec::new(), Some(edit))?;
        if self.lock().status(id) == action.target() {
            return Ok(());
        }
        // 本地暂停、取消或删除在写盘期间抢先。释放执行租约前先提交这些更改，
        // 防止另一进程读到未真正执行的 Running。失败仍保留其脏标记。
        self.commit_locked(Vec::new(), None)?;
        Err(Error::InvalidRequest("任务已改变，请重新确认".into()))
    }

    fn lock_table(path: &Path) -> Result<FileLock> {
        let lock = sibling_path(path, "lock");
        let guard = crate::flock::lock_exclusive_checked(&lock, LOCK_BUSY_TIMEOUT)?;
        guard.ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "等待任务表写锁超时",
            ))
        })
    }

    fn transaction(&self) -> Result<(MutexGuard<'_, ()>, Option<FileLock>)> {
        let serial = lock_or_recover(&self.writer);
        let guard = self.path.as_deref().map(Self::lock_table).transpose()?;
        Ok((serial, guard))
    }

    fn write_conflicts(&self, snapshot: &Table, disk: &Table) -> Result<HashSet<u64>> {
        let mut conflicts = snapshot.conflicts(disk);
        for &id in snapshot.changes.keys() {
            if TaskLease::held_elsewhere(self, id)? {
                conflicts.insert(id);
            }
        }
        Ok(conflicts)
    }

    /// 在同一临界区读取最新 ID、分配新任务、原子替换整表。失败的入队不会出现在内存里。
    pub(super) fn commit(&self, additions: Vec<Task>) -> Result<Vec<u64>> {
        let _transaction = self.transaction()?;
        self.commit_locked(additions, None)
    }

    fn commit_locked(&self, additions: Vec<Task>, edit: Option<RowEdit>) -> Result<Vec<u64>> {
        let disk = self
            .path
            .as_deref()
            .map(|path| read_table(path, true))
            .transpose()?;
        let mut snapshot = self.lock().snapshot();
        let (mut merged, conflicts, rejected) = if let Some(mut disk) = disk {
            let conflicts = match self.write_conflicts(&snapshot, &disk) {
                Ok(conflicts) => conflicts,
                Err(e) => {
                    self.lock().restore(snapshot.changes);
                    return Err(e);
                }
            };
            let rejected = snapshot.apply_to(&mut disk, &conflicts);
            (disk, conflicts, rejected)
        } else {
            let table = Table {
                rows: std::mem::take(&mut snapshot.rows),
                ..Default::default()
            };
            (table, HashSet::new(), false)
        };
        if let Some(command) = edit.filter(|command| !conflicts.contains(&command.id)) {
            if !command.apply(&mut merged) {
                self.lock().restore(snapshot.changes);
                return Err(Error::InvalidRequest("任务不存在或状态不允许操作".into()));
            }
            if command.action.target().is_some() {
                merged.revisions.insert(command.id, Some(rand::random()));
            }
        }
        match self.append_and_write(&mut merged, additions) {
            Ok(ids) => {
                let late_conflict = self.lock().confirm(merged, &conflicts, edit)?;
                if rejected || late_conflict {
                    let message = "任务已在其他实例修改，已放弃过期写入并同步最新状态";
                    if ids.is_empty() && edit.is_none() {
                        return Err(Error::Config(message.into()));
                    }
                    // 新任务已登记，不能返回失败引导调用者重复入队。
                    log::warn!("{message}");
                }
                Ok(ids)
            }
            Err(e) => {
                self.lock().restore(snapshot.changes);
                Err(e)
            }
        }
    }

    fn append_and_write(&self, merged: &mut Table, additions: Vec<Task>) -> Result<Vec<u64>> {
        let mut ids = Vec::with_capacity(additions.len());
        let first = merged
            .rows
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
            merged.local_pending.insert(task.id);
            merged.revisions.insert(task.id, Some(rand::random()));
            merged.rows.push(task);
        }
        if let Some(path) = &self.path {
            write_atomic(path, &merged.encode()?)?;
            self.writes.fetch_add(1, Ordering::SeqCst);
        }
        Ok(ids)
    }
}

/// 只有真实缺失或已成功留档才视为没有历史。权限错误、改名失败等必须阻止覆盖。
fn read_table(path: &Path, archive: bool) -> Result<Table> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Table::default()),
        Err(e) => return Err(e.into()),
    };
    match serde_json::from_slice::<Vec<DiskRow<Task>>>(&data) {
        Ok(rows) => {
            let mut table = Table::default();
            for row in rows {
                table.revisions.insert(row.task.id, row.revision);
                table.rows.push(row.task);
            }
            Ok(table)
        }
        Err(e) if archive => {
            let archived = corrupt_path(path);
            std::fs::rename(path, &archived)?;
            log::warn!(
                "任务表解析失败（第 {} 行），已留档为 {}",
                e.line(),
                archived.display()
            );
            Ok(Table::default())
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
    fn local_pause_covers_the_interval_before_running_is_confirmed() {
        let tasks = crate::task::TaskManager::new(None);
        let id = tasks.enqueue(row(0)).unwrap();
        let transaction = tasks.store.transaction().unwrap();
        let lease = TaskLease::acquire(&tasks.store, id).unwrap();
        assert!(!tasks.is_running_here(id));
        assert!(tasks.pause_local(id));
        assert!(tasks.store.edit_locked(id, TaskEdit::Start).is_err());
        drop(transaction);
        drop(lease);
        assert_eq!(tasks.get(id).unwrap().status, TaskStatus::Paused);
        assert!(tasks.requeue_local(id));
        let _next = tasks.try_start_local(id).unwrap();
    }

    #[test]
    fn lock_io_errors_block_edits_and_preserve_pending_changes() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("tasks.json");
        let table_lock = sibling_path(&path, "lock");
        let lease = sibling_path(&path, "run-1.lock");
        let tasks = crate::task::TaskManager::new(Some(path.clone()));

        std::fs::create_dir(&table_lock).unwrap();
        assert!(matches!(
            tasks.enqueue(row(0)),
            Err(Error::Io(e)) if e.kind() != std::io::ErrorKind::WouldBlock
        ));
        assert!(!path.exists());
        std::fs::remove_dir(table_lock).unwrap();
        let id = tasks.enqueue(row(0)).unwrap();
        assert_eq!(id, 1);
        let original = std::fs::read(&path).unwrap();

        // 无法打开租约文件时，不能误判为别的实例占用并丢弃本地待写数据。
        std::fs::create_dir(&lease).unwrap();
        assert!(matches!(tasks.try_start(id), Err(Error::Io(_))));
        assert!(matches!(tasks.try_remove(id), Err(Error::Io(_))));
        tasks.update(id, |task| task.file_size = 19);
        assert!(!tasks.flush_progress());
        assert_eq!(tasks.get(id).unwrap().file_size, 19);
        assert_eq!(std::fs::read(&path).unwrap(), original);

        std::fs::remove_dir(lease).unwrap();
        assert!(tasks.flush_progress());
        assert_eq!(read_table(&path, false).unwrap().rows[0].file_size, 19);
        std::fs::remove_dir_all(dir).unwrap();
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
        let merged = Table {
            rows: disk.clone(),
            ..Default::default()
        };
        assert!(!table.accept(merged, &HashSet::new()));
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

    #[test]
    fn changes_arriving_during_commit_cannot_inherit_a_foreign_revision() {
        let mut table = Table {
            rows: vec![row(1), row(2)],
            revisions: HashMap::from([(1, Some(10)), (2, Some(20))]),
            ..Default::default()
        };
        let mut snapshot = table.snapshot();
        let mut disk = Table {
            rows: vec![row(1), row(2)],
            revisions: HashMap::from([(1, Some(11)), (2, Some(20))]),
            ..Default::default()
        };
        disk.rows[0].bytes_done = 7;
        let conflicts = snapshot.conflicts(&disk);
        assert!(!snapshot.apply_to(&mut disk, &conflicts));

        for id in [1, 2] {
            table.rows[id - 1].bytes_done = 3;
            table.touch(id as u64);
        }
        assert!(table.accept(disk, &conflicts));
        assert_eq!(table.rows[0].bytes_done, 7);
        assert_eq!(table.rows[1].bytes_done, 3);
        assert!(!table.changes.contains_key(&1));
        assert!(table.changes.contains_key(&2));
    }

    #[test]
    fn confirming_a_claim_preserves_late_size_updates_but_never_overrides_pause() {
        for interrupted in [false, true] {
            let mut table = Table {
                rows: vec![row(1)],
                ..Default::default()
            };
            let claim = RowEdit {
                id: 1,
                from: TaskStatus::Pending,
                action: TaskEdit::Start,
            };
            let mut disk = table.snapshot();
            assert!(claim.apply(&mut disk));
            table.rows[0].file_size = 123;
            if interrupted {
                table.rows[0].status = TaskStatus::Paused;
            }
            table.touch(1);
            table.confirm(disk, &HashSet::new(), Some(claim)).unwrap();
            let expected = if interrupted {
                TaskStatus::Paused
            } else {
                TaskStatus::Running
            };
            assert_eq!(table.status(1), Some(expected));
            assert_eq!(table.rows[0].file_size, 123);
            assert!(table.changes.contains_key(&1));
        }
    }
}
