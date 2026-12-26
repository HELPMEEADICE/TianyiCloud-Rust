//! 传输任务管理器：上传/下载任务的队列、进度、暂停/恢复、持久化

pub(crate) mod control;
mod persistence;
mod scope;

pub use control::{ControlState, TransferControl, TransferSession};
pub use persistence::TaskLease;
pub use scope::TaskScope;

use crate::error::{Error, Result};
use persistence::TableStore;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 任务状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Pending,
    Running,
    Paused,
    Canceled,
    Completed,
    Failed,
}

impl TaskStatus {
    /// 是否终态（Completed / Canceled / Failed，终态不可再转换）
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Completed | TaskStatus::Canceled | TaskStatus::Failed
        )
    }

    /// 当前状态是否允许暂停
    pub fn can_pause(self) -> bool {
        matches!(self, TaskStatus::Pending | TaskStatus::Running)
    }

    /// 当前状态是否允许恢复
    pub fn can_resume(self) -> bool {
        matches!(self, TaskStatus::Paused)
    }

    /// 当前状态是否允许取消
    pub fn can_cancel(self) -> bool {
        matches!(
            self,
            TaskStatus::Pending | TaskStatus::Running | TaskStatus::Paused
        )
    }

    /// UI 面向的 ASCII 键（用于 qproperty 绑定/持久化键名，避免中文枚举名）
    pub fn as_key(self) -> &'static str {
        match self {
            TaskStatus::Pending => "pending",
            TaskStatus::Running => "running",
            TaskStatus::Paused => "paused",
            TaskStatus::Canceled => "canceled",
            TaskStatus::Completed => "completed",
            TaskStatus::Failed => "failed",
        }
    }

    /// 中文显示名
    pub fn label_zh(self) -> &'static str {
        match self {
            TaskStatus::Pending => "等待中",
            TaskStatus::Running => "传输中",
            TaskStatus::Paused => "已暂停",
            TaskStatus::Canceled => "已取消",
            TaskStatus::Completed => "已完成",
            TaskStatus::Failed => "失败",
        }
    }
}

/// 状态机：判断 `from -> to` 是否是合法转换
///
/// 合法边：
/// - Pending  -> Running | Paused | Canceled
/// - Running  -> Paused | Canceled | Completed | Failed
/// - Paused   -> Running | Canceled
/// - Completed / Failed / Canceled 为终态，没有出边
///
/// 同状态之间的“转换”（如 Running -> Running）不属于合法边，会返回 false。
fn transition_allowed(from: TaskStatus, to: TaskStatus) -> bool {
    use TaskStatus::*;
    matches!(
        (from, to),
        (Pending, Running)
            | (Pending, Paused)
            | (Pending, Canceled)
            | (Running, Paused)
            | (Running, Canceled)
            | (Running, Completed)
            | (Running, Failed)
            | (Paused, Running)
            | (Paused, Canceled)
    )
}

/// 需要确认提交的单行操作。仅修改提交候选，不提前改变内存中的状态。
#[derive(Clone, Copy)]
enum TaskEdit {
    Start,
    Requeue { local: bool },
    Transition(TaskStatus),
    Remove,
}

impl TaskEdit {
    fn target(self) -> Option<TaskStatus> {
        match self {
            Self::Start => Some(TaskStatus::Running),
            Self::Requeue { .. } => Some(TaskStatus::Pending),
            Self::Transition(to) => Some(to),
            Self::Remove => None,
        }
    }

    fn prepare(self, task: &mut Task) -> bool {
        match self {
            Self::Start if task.status == TaskStatus::Pending => task.status = TaskStatus::Running,
            Self::Requeue { local } => {
                if task.status.is_terminal() {
                    if local {
                        return false;
                    }
                    task.progress = 0.0;
                    task.bytes_done = 0;
                    task.last_done = 0;
                    task.last_speed_time = 0;
                } else if !task.status.can_resume() {
                    return false;
                }
                task.speed = 0;
                task.error = None;
                task.status = TaskStatus::Pending;
            }
            Self::Transition(to) => return task.advance(to),
            _ => return false,
        }
        true
    }
}

/// 任务方向
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskDirection {
    Upload,
    Download,
}

/// 传输任务
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: u64,
    pub direction: TaskDirection,
    pub file_name: String,
    pub file_size: u64,
    pub local_path: PathBuf,
    pub remote_folder_id: String,
    pub status: TaskStatus,
    pub progress: f32,
    pub bytes_done: u64,
    /// 上传/下载速度（bytes/s，自适应显示）
    #[serde(default)]
    pub speed: u64,
    /// 上次进度上报的字节数与时间戳（用于计算瞬时速度）
    #[serde(default)]
    pub last_done: u64,
    #[serde(default)]
    pub last_speed_time: u64,
    pub error: Option<String>,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "TaskScope::is_empty")]
    pub scope: TaskScope,
}

impl Task {
    fn advance(&mut self, to: TaskStatus) -> bool {
        if !transition_allowed(self.status, to) {
            return false;
        }
        self.status = to;
        if to == TaskStatus::Paused || to.is_terminal() {
            self.speed = 0;
        }
        true
    }

    /// 供两端登记新任务。ID 由 [TaskManager::enqueue] 在锁内分配。
    pub fn pending(
        direction: TaskDirection,
        file_name: String,
        file_size: u64,
        local_path: PathBuf,
        remote_folder_id: String,
    ) -> Self {
        Self {
            id: 0,
            direction,
            file_name,
            file_size,
            local_path,
            remote_folder_id,
            status: TaskStatus::Pending,
            progress: 0.0,
            bytes_done: 0,
            speed: 0,
            last_done: 0,
            last_speed_time: 0,
            error: None,
            scope: TaskScope::default(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_secs() as i64)
                .unwrap_or(0),
        }
    }
}

/// 速度采样窗口（毫秒）：窗口太小会让瞬时速度抖动
const SPEED_SAMPLE_WINDOW_MS: u64 = 200;

/// 进度落盘的默认最小间隔
///
/// 下载每 4 MiB 回调一次进度，10 MiB/s 的网络下就是每秒两三次「整表序列化 + fsync」，
/// 而这些字节数只是「重启后还能显示多少」的近似值——丢最后一秒完全可接受。
/// 锁竞争、I/O 失败或后台线程池繁忙时实际写入可能更晚。
const PROGRESS_PERSIST_INTERVAL: Duration = Duration::from_millis(1000);

/// 任务管理器。所有修改与对应的脏标记在同一内存锁内完成。
pub struct TaskManager {
    store: Arc<TableStore>,
    last_attempt: Mutex<Option<Instant>>,
    progress_writer: Arc<tokio::sync::Semaphore>,
}

impl TaskManager {
    pub fn new(persist_path: Option<PathBuf>) -> Self {
        let tm = TaskManager {
            store: Arc::new(TableStore::new(persist_path)),
            last_attempt: Mutex::new(None),
            progress_writer: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        tm.mark_interrupted_as_paused();
        tm
    }

    /// 合并磁盘上的其他任务后，分配 ID 并登记。同步写盘，界面在后台线程调用。
    pub fn enqueue(&self, task: Task) -> Result<u64> {
        self.enqueue_batch(vec![task])?
            .pop()
            .ok_or_else(|| Error::Config("未分配任务 ID".into()))
    }

    /// 批量登记只加一次文件锁、写一次任务表。返回值与输入顺序一致。
    pub fn enqueue_batch(&self, tasks: Vec<Task>) -> Result<Vec<u64>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        if tasks
            .iter()
            .any(|task| task.id != 0 || task.status != TaskStatus::Pending)
        {
            return Err(Error::InvalidRequest("仅可登记未编号的等待中任务".into()));
        }
        self.begin_write();
        self.store.commit(tasks)
    }

    /// 兼容已有编号的调用方。多进程登记新任务请用 [Self::enqueue]。
    pub fn add(&self, task: Task) -> u64 {
        let id = task.id;
        {
            let mut table = self.store.lock();
            table.rows.push(task);
            table.touch(id);
        }
        self.persist_blocking();
        id
    }

    /// 仅保证当前进程内递增。跨进程新任务请用 [Self::enqueue]。
    pub fn next_id(&self) -> u64 {
        self.store.next_id()
    }

    /// 获取任务列表副本
    pub fn list(&self) -> Vec<Task> {
        self.store.lock().rows.clone()
    }

    /// 在持锁期间提取轻量快照。回调应快速返回，不能重入任务管理器。
    pub fn inspect<R>(&self, read: impl FnOnce(&[Task]) -> R) -> R {
        read(&self.store.lock().rows)
    }

    /// 按 ID 获取任务副本
    pub fn get(&self, id: u64) -> Option<Task> {
        self.store.lock().rows.iter().find(|t| t.id == id).cloned()
    }

    /// 独占认领 Pending 任务。只有成功提交 Running 后才能发起实际传输。
    pub fn try_start(&self, id: u64) -> Result<TaskLease> {
        self.begin_write();
        self.store.try_start(id, false)
    }

    /// 仅认领本管理器登记或重新排队的任务。同步到同编号的外部任务后旧调度失效。
    pub fn try_start_local(&self, id: u64) -> Result<TaskLease> {
        self.begin_write();
        self.store.try_start(id, true)
    }

    /// 已经是 Pending 时，只确认磁盘修订和状态，不改写任务表。
    pub fn confirm_pending(&self, id: u64) -> Result<()> {
        self.store.confirm_pending(id)
    }

    /// 本管理器是否仍持有该任务的执行租约，包括已挂起、尚未退出的作业。
    pub fn is_running_here(&self, id: u64) -> bool {
        self.store.is_running_here(id)
    }

    /// 将已暂停或终态的任务重新排队。活动实例未退出或磁盘提交失败时返回 false。
    pub fn requeue(&self, id: u64) -> bool {
        self.requeue_with(id, false)
    }

    /// 保留原控制句柄的暂停队列只能唤醒本地任务。
    pub fn requeue_local(&self, id: u64) -> bool {
        self.requeue_with(id, true)
    }

    fn requeue_with(&self, id: u64, local: bool) -> bool {
        self.begin_write();
        match self.store.edit(id, TaskEdit::Requeue { local }) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("任务 {id} 重新排队失败：{e}");
                false
            }
        }
    }

    /// 与 [Self::requeue] 相同，区分状态冲突与存储错误。
    pub fn try_requeue(&self, id: u64) -> Result<()> {
        self.begin_write();
        self.store.edit(id, TaskEdit::Requeue { local: false })
    }

    /// 需要向调用者确认写入结果时使用。失败不会把本次命令留到下一轮写入。
    /// 启动传输必须用 [Self::try_start]，由调用方持有返回的执行租约。
    pub fn try_transition(&self, id: u64, to: TaskStatus) -> Result<()> {
        if to == TaskStatus::Running {
            return Err(Error::InvalidRequest("启动任务必须先取得执行租约".into()));
        }
        self.begin_write();
        self.store.edit(id, TaskEdit::Transition(to))
    }

    /// 仅删除当前修订的任务。拒绝不存在、已被其他实例更新或仍在执行的任务。
    pub fn try_remove(&self, id: u64) -> Result<()> {
        self.begin_write();
        self.store.edit(id, TaskEdit::Remove)
    }

    /// 状态机校验后推进状态；非法转换返回 false 且不修改任务
    ///
    /// 每次成功转换都会立即尝试落盘，I/O 失败时保留改动供后续写入。
    /// 若另一实例已修改同一行，则同步其结果，目标状态未达成时返回 false。
    pub fn transition(&self, id: u64, to: TaskStatus) -> bool {
        self.transition_with(id, to, |_| {})
    }

    /// 与状态一起修改关联字段，只确认一次脏标记，防止状态与进度之间插入并发操作。
    pub(crate) fn transition_with(
        &self,
        id: u64,
        to: TaskStatus,
        update: impl FnOnce(&mut Task),
    ) -> bool {
        {
            let mut guard = self.store.lock();
            let Some(task) = guard.rows.iter_mut().find(|t| t.id == id) else {
                return false;
            };
            if !task.advance(to) {
                return false;
            }
            update(task);
            if to.is_terminal() {
                guard.local_pending.remove(&id);
            }
            guard.touch(id);
        }
        self.persist_blocking();
        self.inspect(|rows| rows.iter().any(|row| row.id == id && row.status == to))
    }

    /// 关窗或注销时只暂停自己调度的任务，包含尚未确认 Running 的本地认领。
    pub fn pause_local(&self, id: u64) -> bool {
        self.update_local(id, |task| task.advance(TaskStatus::Paused))
    }

    /// 目录扫描结束时，任务可能已完成、被移除或被另一进程替换。
    pub fn set_local_upload_size(&self, id: u64, path: &Path, size: u64) -> bool {
        self.update_local(id, |task| {
            if task.direction != TaskDirection::Upload || task.local_path != path {
                return false;
            }
            task.file_size = size;
            true
        })
    }

    fn update_local(&self, id: u64, update: impl FnOnce(&mut Task) -> bool) -> bool {
        {
            let mut table = self.store.lock();
            if !table.local_pending.contains(&id) {
                return false;
            }
            let Some(row) = table.rows.iter_mut().find(|row| row.id == id) else {
                return false;
            };
            if row.status.is_terminal() || !update(row) {
                return false;
            }
            table.touch(id);
        }
        self.persist_blocking();
        self.store.lock().local_pending.contains(&id)
    }

    /// 写入进度/速度（仅对 Pending / Running 任务有效）
    ///
    /// - `bytes_done`：已传输字节数（超过 `total_size` 时按 `total_size` 截断）；
    /// - `total_size`：文件总字节数，0 表示未知；
    /// - `now_ms`：当前毫秒时间戳，用于 200ms 采样窗口计算瞬时速度
    ///   （与 UI 原有算法保持一致）；
    /// - `progress` 写入 `0.0..=100.0` 的百分比。
    ///
    /// 进度在内存中实时更新，默认每秒最多触发一次写入尝试。
    /// 在 Tokio 内使用阻塞线程池，其他环境同步写。排队、锁竞争或写入失败
    /// 都可能推迟持久化。退出时用 [`TaskManager::flush_progress`] 检查收尾结果。
    pub fn set_progress(&self, id: u64, bytes_done: u64, total_size: u64, now_ms: u64) {
        self.set_progress_at(id, bytes_done, total_size, now_ms, Instant::now());
    }

    // 速度采样时间由调用者给出。写盘调度只看单调时间，不受系统时钟校正影响。
    fn set_progress_at(&self, id: u64, bytes_done: u64, total_size: u64, now_ms: u64, at: Instant) {
        {
            let mut guard = self.store.lock();
            let Some(t) = guard.rows.iter_mut().find(|t| t.id == id) else {
                return;
            };
            if !matches!(t.status, TaskStatus::Pending | TaskStatus::Running) {
                return;
            }
            let done = if total_size > 0 {
                bytes_done.min(total_size)
            } else {
                bytes_done
            };
            let delta_ms = now_ms.saturating_sub(t.last_speed_time);
            let delta_bytes = done.saturating_sub(t.last_done);
            if delta_ms >= SPEED_SAMPLE_WINDOW_MS && delta_bytes > 0 {
                t.speed = delta_bytes.saturating_mul(1000) / delta_ms;
                t.last_speed_time = now_ms;
                t.last_done = done;
            } else if t.last_speed_time == 0 {
                t.last_speed_time = now_ms;
                t.last_done = done;
            }
            t.bytes_done = done;
            t.progress = crate::file::percent(done, total_size);
            guard.touch(id);
        }
        self.note_progress(at);
    }

    /// 启动恢复：把没有其他实例持有执行租约的 `Running` 任务降级为 `Paused`
    ///
    /// `TaskManager::new` 会在读取 `tasks.json` 之后自动调用一次。
    pub fn mark_interrupted_as_paused(&self) {
        let mut running = self.inspect(|rows| {
            rows.iter()
                .filter(|t| t.status == TaskStatus::Running)
                .map(|t| t.id)
                .collect::<std::collections::HashSet<_>>()
        });
        running.retain(|id| !self.store.running_elsewhere(*id));
        let mut table = self.store.lock();
        let mut changed = false;
        for i in 0..table.rows.len() {
            let task = &mut table.rows[i];
            if task.status == TaskStatus::Running && running.contains(&task.id) {
                task.status = TaskStatus::Paused;
                task.speed = 0;
                let id = task.id;
                table.touch(id);
                changed = true;
            }
        }
        drop(table);
        if changed {
            self.persist_blocking();
        }
    }

    /// 未完成任务数（Pending / Running / Paused）
    pub fn active_count(&self) -> usize {
        self.store
            .lock()
            .rows
            .iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TaskStatus::Pending | TaskStatus::Running | TaskStatus::Paused
                )
            })
            .count()
    }

    /// 已完成任务数（Completed / Canceled / Failed）
    pub fn finished_count(&self) -> usize {
        self.store
            .lock()
            .rows
            .iter()
            .filter(|t| t.status.is_terminal())
            .count()
    }

    /// 清除所有终态任务（Completed / Canceled / Failed）
    pub fn clear_finished(&self) -> usize {
        let count = self
            .store
            .lock()
            .remove_where(|task| task.status.is_terminal());
        self.persist_blocking();
        count
    }

    /// 更新任务
    pub fn update(&self, id: u64, f: impl FnOnce(&mut Task)) {
        {
            let mut table = self.store.lock();
            if let Some(task) = table.rows.iter_mut().find(|task| task.id == id) {
                f(task);
                table.touch(id);
            }
        }
        self.persist_blocking();
    }

    /// 删除任务
    pub fn remove(&self, id: u64) {
        self.store.lock().remove_where(|task| task.id == id);
        self.persist_blocking();
    }

    pub fn clear_completed(&self) {
        self.store
            .lock()
            .remove_where(|task| matches!(task.status, TaskStatus::Completed | TaskStatus::Failed));
        self.persist_blocking();
    }

    /// 真正写成功过多少次文件（观测探针）
    ///
    /// 只为了让「进度去抖到底少写了多少次」可被测试**观测**到，不是业务状态：
    /// 调用方不应依赖它的具体数值。
    pub fn persist_writes(&self) -> u64 {
        self.store.writes.load(Ordering::SeqCst)
    }

    fn persist_blocking(&self) -> bool {
        self.begin_write();
        self.store.persist()
    }

    /// 关窗时强制写入，即使已有异步写排队，仍在 writer 锁下重新取最新快照。
    pub fn flush_progress(&self) -> bool {
        self.persist_blocking()
    }

    fn begin_write(&self) {
        *crate::lock_or_recover(&self.last_attempt) = Some(Instant::now());
    }

    /// 仅进度写盘去抖。时间戳记录尝试而非成功，避免持续故障导致每片都重试。
    fn note_progress(&self, at: Instant) {
        if !self.store.persistent() {
            return;
        }
        // 阻塞池排队与实际写入共用唯一许可。若上一轮仍未完成，保留脏标记，
        // 由下一次回调、状态转换或关窗时的同步 flush 一起提交。
        let permit = {
            let mut last = crate::lock_or_recover(&self.last_attempt);
            let interval = PROGRESS_PERSIST_INTERVAL;
            if last.is_some_and(|time| at.saturating_duration_since(time) < interval) {
                return;
            }
            let Ok(permit) = Arc::clone(&self.progress_writer).try_acquire_owned() else {
                return;
            };
            *last = Some(at);
            permit
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            let store = Arc::clone(&self.store);
            drop(tokio::task::spawn_blocking(move || {
                let _permit = permit;
                store.persist();
            }));
        } else {
            self.store.persist();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    /// 全部状态，供状态机穷举测试使用
    const ALL_STATUS: [TaskStatus; 6] = [
        TaskStatus::Pending,
        TaskStatus::Running,
        TaskStatus::Paused,
        TaskStatus::Canceled,
        TaskStatus::Completed,
        TaskStatus::Failed,
    ];

    /// 规格中列出的合法边（与实现无关，直接照抄需求）
    fn spec_allows(from: TaskStatus, to: TaskStatus) -> bool {
        use TaskStatus::*;
        matches!(
            (from, to),
            (Pending, Running)
                | (Pending, Paused)
                | (Pending, Canceled)
                | (Running, Paused)
                | (Running, Canceled)
                | (Running, Completed)
                | (Running, Failed)
                | (Paused, Running)
                | (Paused, Canceled)
        )
    }

    fn sample_task(id: u64, status: TaskStatus) -> Task {
        Task {
            id,
            direction: TaskDirection::Download,
            file_name: "t.bin".to_string(),
            file_size: 100,
            local_path: PathBuf::from("t.bin"),
            remote_folder_id: "0".to_string(),
            status,
            progress: 0.0,
            bytes_done: 0,
            speed: 0,
            last_done: 0,
            last_speed_time: 0,
            error: None,
            created_at: 0,
            scope: Default::default(),
        }
    }

    /// 单任务管理器（id 恒为 1）
    fn manager_with(status: TaskStatus) -> TaskManager {
        let tm = TaskManager::new(None);
        let id = tm.next_id();
        tm.add(sample_task(id, status));
        tm
    }

    /// 进程内唯一的临时目录序号
    ///
    /// 只靠字面标签区分目录太脆：将来谁复制一条测试忘了改 `name`，两条测试就会互相
    /// `remove_dir_all`、互相写同一个 `tasks.json`，症状是随机红。序号把这条路堵死。
    static TMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    /// 两个进程（这里是同一进程里的两个 TaskManager）交叉写同一份任务表：
    /// 谁的改动都不能丢，谁也不能把对方刚写的进度顶掉
    #[test]
    fn two_managers_merge_instead_of_clobbering() {
        let path = tmp_json("merge-shared");
        let a = TaskManager::new(Some(path.clone()));
        a.add(sample_task(1, TaskStatus::Pending));
        // b 在 a 写下任务 1 之后才打开，于是两边都持有任务 1
        let b = TaskManager::new(Some(path.clone()));
        a.transition(1, TaskStatus::Running);
        b.add(sample_task(2, TaskStatus::Pending));

        // 直接读文件断言：新开一个 TaskManager 会把遗留的 Running 降级成 Paused
        // （启动恢复语义），那样就看不到 a 真正写下的状态了
        let raw = std::fs::read_to_string(&path).expect("读任务表");
        let on_disk: Vec<Task> = serde_json::from_str(&raw).expect("解析任务表");
        let ids: Vec<u64> = on_disk.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 2], "两边的任务都必须留在磁盘上");
        assert_eq!(
            on_disk.iter().find(|t| t.id == 1).unwrap().status,
            TaskStatus::Running,
            "a 写的状态不能被 b 的旧快照顶掉"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 删除也要跨进程生效：被删的任务不能被另一个进程的旧快照复活
    #[test]
    fn removed_task_is_not_resurrected_by_the_other_writer() {
        let path = tmp_json("merge-remove");
        let a = TaskManager::new(Some(path.clone()));
        a.add(sample_task(1, TaskStatus::Pending));
        a.add(sample_task(2, TaskStatus::Pending));
        let b = TaskManager::new(Some(path.clone()));
        b.remove(1);
        // a 继续干活（它内存里仍然有已被 b 删掉的任务 1）：
        // 这次写入必须按磁盘为准，不能把任务 1 带回来
        a.update(2, |t| t.speed = 7);
        let reload = TaskManager::new(Some(path.clone()));
        assert!(reload.get(1).is_none(), "删掉的任务不能复活");
        assert!(reload.get(2).is_some());
        let _ = std::fs::remove_file(&path);
    }

    /// 另一进程持有写锁时跳过本次落盘，而不是硬写
    #[test]
    fn persist_skips_when_lock_is_held() {
        let path = tmp_json("lock-skip");
        let tm = TaskManager::new(Some(path.clone()));
        let lock_path = crate::fsutil::sibling_path(&path, "lock");
        let held = crate::flock::lock_exclusive(&lock_path, Duration::from_millis(10))
            .expect("测试必须先拿到锁");
        let before = tm.persist_writes();
        tm.add(sample_task(1, TaskStatus::Pending));
        assert_eq!(tm.persist_writes(), before, "抢不到锁时不应写盘");
        drop(held);
        tm.add(sample_task(2, TaskStatus::Pending));
        assert!(
            tm.persist_writes() > before,
            "锁释放后必须把累积的改动写下去"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pending_progress_and_removal_survive_lock_failure() {
        let path = tmp_json("deferred-mixed");
        let tm = TaskManager::new(Some(path.clone()));
        tm.add(sample_task(1, TaskStatus::Pending));
        tm.add(sample_task(2, TaskStatus::Pending));
        let lock = crate::fsutil::sibling_path(&path, "lock");
        let held = crate::flock::try_lock_exclusive(&lock).unwrap();
        tm.set_progress(2, 19, 100, 1234);
        tm.remove(1);
        drop(held);
        assert!(tm.flush_progress());
        let reloaded = TaskManager::new(Some(path));
        assert_eq!(reloaded.list().len(), 1);
        assert!(reloaded.get(1).is_none());
        assert_eq!(reloaded.get(2).unwrap().bytes_done, 19);
        assert_eq!(reloaded.next_id(), 3);
    }

    fn queued(name: &str) -> Task {
        Task::pending(
            TaskDirection::Upload,
            name.into(),
            42,
            name.into(),
            "root".into(),
        )
    }

    #[test]
    fn concurrent_registration_allocates_disjoint_ids_in_disk_order() {
        let path = tmp_json("batch-id");
        let a = TaskManager::new(Some(path.clone()));
        let b = TaskManager::new(Some(path.clone()));
        let gate = std::sync::Barrier::new(2);
        let (ids, other) = std::thread::scope(|scope| {
            let batch = scope.spawn(|| {
                gate.wait();
                a.enqueue_batch(vec![queued("first"), queued("second")])
                    .unwrap()
            });
            gate.wait();
            let other = b.enqueue(queued("other")).unwrap();
            (batch.join().unwrap(), other)
        });
        assert_eq!(a.persist_writes(), 1);
        assert_eq!(b.persist_writes(), 1);
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0] + 1, ids[1]);
        assert!(!ids.contains(&other));
        let tm = TaskManager::new(Some(path));
        assert_eq!(tm.list().len(), 3);
        for (id, name) in [(ids[0], "first"), (ids[1], "second"), (other, "other")] {
            let task = tm.get(id).unwrap();
            assert_eq!(task.file_name, name);
            assert_eq!(task.status, TaskStatus::Pending);
            assert_eq!(task.file_size, 42);
            assert_eq!(task.progress, 0.0);
            assert_eq!(task.bytes_done, 0);
            assert!(task.error.is_none());
        }
        assert_eq!(tm.next_id(), 4);
    }

    #[test]
    fn registration_is_fallible_and_memory_mode_needs_no_disk() {
        let tm = TaskManager::new(None);
        assert!(tm.enqueue_batch(Vec::new()).unwrap().is_empty());
        assert_eq!(tm.enqueue(queued("0")).unwrap(), 1);
        assert_eq!(
            tm.enqueue_batch(vec![queued("a"), queued("b")]).unwrap(),
            [2, 3]
        );
        assert_eq!(tm.persist_writes(), 0);
        assert!(tm.enqueue(sample_task(7, TaskStatus::Running)).is_err());
        let path = tmp_json("register-err");
        let tm = TaskManager::new(Some(path.clone()));
        tm.enqueue(queued("first")).unwrap();
        let backup = path.with_extension("previous");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(tm.enqueue(queued("not-saved")).is_err());
        assert_eq!(tm.list().len(), 1);
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        tm.enqueue(queued("next")).unwrap();
        assert_eq!(TaskManager::new(Some(path)).list().len(), 2);
    }

    fn tmp_json(name: &str) -> PathBuf {
        let seq = TMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tianyi-task-test-{}-{seq}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir.join("tasks.json")
    }

    #[test]
    fn test_status_predicates() {
        for s in ALL_STATUS {
            assert_eq!(
                s.is_terminal(),
                matches!(
                    s,
                    TaskStatus::Completed | TaskStatus::Canceled | TaskStatus::Failed
                )
            );
            assert_eq!(
                s.can_pause(),
                matches!(s, TaskStatus::Pending | TaskStatus::Running)
            );
            assert_eq!(s.can_resume(), s == TaskStatus::Paused);
            assert_eq!(
                s.can_cancel(),
                matches!(
                    s,
                    TaskStatus::Pending | TaskStatus::Running | TaskStatus::Paused
                )
            );
        }
        assert_eq!(TaskStatus::Completed.as_key(), "completed");
        assert_eq!(TaskStatus::Running.as_key(), "running");
        assert_eq!(TaskStatus::Pending.label_zh(), "等待中");
        assert_eq!(TaskStatus::Failed.label_zh(), "失败");
        // key 必须是 ASCII（UI 绑定/持久化键名不能用中文）
        for s in ALL_STATUS {
            assert!(s.as_key().is_ascii());
            assert!(!s.label_zh().is_empty());
        }
    }

    /// 状态机矩阵：合法边全部接受，非法边全部拒绝且不修改任务
    #[test]
    fn test_transition_matrix() {
        for from in ALL_STATUS {
            for to in ALL_STATUS {
                let tm = manager_with(from);
                let ok = tm.transition(1, to);
                let after = tm.get(1).expect("task exists").status;
                if spec_allows(from, to) {
                    assert!(ok, "{from:?} -> {to:?} 应当被接受");
                    assert_eq!(after, to, "{from:?} -> {to:?} 后状态应为 {to:?}");
                } else {
                    assert!(!ok, "{from:?} -> {to:?} 应当被拒绝");
                    assert_eq!(after, from, "{from:?} -> {to:?} 被拒绝后状态不应改变");
                }
            }
        }
    }

    /// 需求点名的四条非法边
    #[test]
    fn test_transition_named_illegal_edges() {
        for (from, to) in [
            (TaskStatus::Paused, TaskStatus::Completed),
            (TaskStatus::Completed, TaskStatus::Paused),
            (TaskStatus::Canceled, TaskStatus::Running),
            (TaskStatus::Failed, TaskStatus::Running),
        ] {
            let tm = manager_with(from);
            assert!(!tm.transition(1, to), "{from:?} -> {to:?} 必须被拒绝");
            assert_eq!(tm.get(1).expect("task").status, from);
        }
        // 不存在的任务
        let tm = TaskManager::new(None);
        assert!(!tm.transition(42, TaskStatus::Running));
    }

    #[test]
    fn test_set_progress_and_counts() {
        let tm = manager_with(TaskStatus::Running);
        tm.set_progress(1, 1000, 10_000, 1_000);
        let t = tm.get(1).expect("task");
        assert_eq!(t.bytes_done, 1000);
        assert!((t.progress - 10.0).abs() < 0.01);
        // 200ms 采样窗口内不更新速度
        tm.set_progress(1, 1500, 10_000, 1_100);
        assert_eq!(tm.get(1).expect("task").speed, 1000, "窗口内沿用上次速度");
        // 满 200ms 窗口后按增量计算瞬时速度：1000 字节 / 200ms
        tm.set_progress(1, 2000, 10_000, 1_200);
        let t = tm.get(1).expect("task");
        assert_eq!(t.speed, 5000);
        assert_eq!(t.last_done, 2000);
        assert_eq!(t.last_speed_time, 1200);
        // 超过总大小按总量截断，进度不会 > 100
        tm.set_progress(1, 20_000, 10_000, 1_400);
        let t = tm.get(1).expect("task");
        assert_eq!(t.bytes_done, 10_000);
        assert!((t.progress - 100.0).abs() < 0.01);

        // 终态任务不再接受进度
        tm.transition(1, TaskStatus::Completed);
        tm.set_progress(1, 1, 10_000, 2_000);
        assert_eq!(tm.get(1).expect("task").bytes_done, 10_000);

        // 计数
        let tm2 = TaskManager::new(None);
        for status in [
            TaskStatus::Pending,
            TaskStatus::Running,
            TaskStatus::Paused,
            TaskStatus::Completed,
            TaskStatus::Canceled,
            TaskStatus::Failed,
        ] {
            let id = tm2.next_id();
            tm2.add(sample_task(id, status));
        }
        assert_eq!(tm2.active_count(), 3);
        assert_eq!(tm2.finished_count(), 3);
        tm2.clear_finished();
        assert_eq!(tm2.list().len(), 3);
        assert_eq!(tm2.finished_count(), 0);
    }

    /// `tasks.json` 里处于 Running 的任务，加载后必须变成 Paused
    #[test]
    fn test_mark_interrupted_as_paused_on_load() {
        let path = tmp_json("interrupted");
        std::fs::write(
            &path,
            r#"[
                {"id":1,"direction":"Upload","file_name":"a.bin","file_size":10,"local_path":"a.bin",
                 "remote_folder_id":"1","status":"Running","progress":30.0,"bytes_done":3,
                 "speed":999,"last_done":3,"last_speed_time":100,"error":null,"created_at":5},
                {"id":2,"direction":"Download","file_name":"b.bin","file_size":10,"local_path":"b.bin",
                 "remote_folder_id":"1","status":"Completed","progress":100.0,"bytes_done":10,
                 "speed":0,"last_done":10,"last_speed_time":100,"error":null,"created_at":5}
            ]"#,
        )
        .expect("write tasks.json");

        let tm = TaskManager::new(Some(path.clone()));
        let running = tm.get(1).expect("task 1");
        assert_eq!(
            running.status,
            TaskStatus::Paused,
            "Running 必须降级为 Paused"
        );
        assert_eq!(running.speed, 0, "恢复后的任务速度必须归零");
        assert_eq!(tm.get(2).expect("task 2").status, TaskStatus::Completed);
        assert_eq!(tm.active_count(), 1);
        assert_eq!(tm.finished_count(), 1);
        // id 计数器跟随已有最大 id
        assert_eq!(tm.next_id(), 3);
        let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
    }

    /// 持久化兼容：旧版本（当前仓库版本）写出的 JSON 数组必须能加载
    #[test]
    fn test_load_old_format_tasks_json() {
        let path = tmp_json("oldfmt");
        // 字段与当前仓库版本写出的完全一致（含 speed/last_done/last_speed_time）
        let old = r#"[
            {"id":7,"direction":"Download","file_name":"old.bin","file_size":1048576,
             "local_path":"C:\\Users\\Public\\old.bin","remote_folder_id":"-11",
             "status":"Paused","progress":42.5,"bytes_done":445644,"speed":123456,
             "last_done":445644,"last_speed_time":1717000000000,"error":null,
             "created_at":1717000000}
        ]"#;
        std::fs::write(&path, old).expect("write old tasks.json");
        let tm = TaskManager::new(Some(path.clone()));
        let t = tm.get(7).expect("旧格式任务应能加载");
        assert_eq!(t.id, 7);
        assert_eq!(t.direction, TaskDirection::Download);
        assert_eq!(t.local_path, PathBuf::from("C:\\Users\\Public\\old.bin"));
        assert_eq!(t.status, TaskStatus::Paused);
        assert!((t.progress - 42.5).abs() < 0.01);
        assert_eq!(t.speed, 123456);
        assert_eq!(t.last_speed_time, 1717000000000);
        assert_eq!(t.created_at, 1717000000);

        // 更老的格式（缺少后来才加的速度字段）也必须能加载
        let older = r#"[
            {"id":9,"direction":"Upload","file_name":"x.bin","file_size":1,"local_path":"x.bin",
             "remote_folder_id":"0","status":"Pending","progress":0.0,"bytes_done":0,
             "error":null,"created_at":0}
        ]"#;
        std::fs::write(&path, older).expect("write older tasks.json");
        let tm = TaskManager::new(Some(path.clone()));
        let t = tm.get(9).expect("更老的格式应能加载");
        assert_eq!(t.speed, 0);
        assert_eq!(t.last_done, 0);
        let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
    }

    /// 当前版本写出的 JSON 能原样再读回来（往返兼容）
    #[test]
    fn test_persist_roundtrip() {
        let path = tmp_json("roundtrip");
        let tm = TaskManager::new(Some(path.clone()));
        let id = tm.next_id();
        let mut task = sample_task(id, TaskStatus::Pending);
        task.file_name = "往返.bin".to_string();
        tm.add(task);
        assert!(tm.transition(id, TaskStatus::Running));

        let reloaded = TaskManager::new(Some(path.clone()));
        let t = reloaded.get(id).expect("重新加载后任务存在");
        assert_eq!(t.file_name, "往返.bin");
        assert_eq!(t.status, TaskStatus::Paused);
        let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
    }

    #[tokio::test]
    async fn test_control_pause_resume_semantics() {
        let c = TransferControl::new();
        assert_eq!(c.state(), ControlState::Running);
        assert!(c.pause(), "Running -> Paused 应返回 true");
        assert!(!c.pause(), "重复暂停是无副作用的空操作");
        assert_eq!(c.state(), ControlState::Paused);
        assert!(c.resume(), "Paused -> Running 应返回 true");
        assert!(!c.resume(), "未暂停时 resume 返回 false");
        assert_eq!(c.state(), ControlState::Running);
        // Default == new()
        assert_eq!(TransferControl::default().state(), ControlState::Running);
        // Running 下检查点立即通过
        assert!(c.checkpoint().await.is_ok());
    }

    #[tokio::test]
    async fn test_control_cancel_is_terminal() {
        let c = TransferControl::new();
        assert!(c.cancel());
        assert!(!c.cancel(), "取消是幂等的：第二次调用不再改变状态");
        assert!(c.is_canceled());
        assert!(!c.pause(), "取消后不能再暂停");
        assert!(!c.resume(), "取消后 resume 不能复活任务");
        assert_eq!(c.state(), ControlState::Canceled);
        let err = c.checkpoint().await.expect_err("取消后检查点必须失败");
        assert!(matches!(err, Error::Canceled));
        assert!(err.is_interrupted());
        assert_eq!(err.to_string(), "传输已取消");
    }

    #[tokio::test]
    async fn foreground_pause_ends_the_instance_without_canceling() {
        let control = TransferControl::for_foreground();
        let copy = control.clone();
        assert!(copy.same_transfer(&control));
        assert!(!copy.same_transfer(&TransferControl::for_foreground()));
        assert!(copy.pause());
        assert_eq!(control.state(), ControlState::Paused);
        let result = tokio::time::timeout(Duration::from_secs(1), control.checkpoint()).await;
        assert!(matches!(result, Ok(Err(Error::Paused))));
        assert!(!control.resume());
        assert!(!control.cancel());
        assert!(!control.is_canceled());
    }

    #[tokio::test]
    async fn foreground_entry_and_concurrent_checkpoints_agree_on_the_outcome() {
        for cancel in [false, true] {
            let control = TransferControl::for_foreground();
            assert!(control.pause());
            if cancel {
                assert!(control.cancel());
            }
            let expected = if cancel {
                ControlState::Canceled
            } else {
                ControlState::Paused
            };
            assert_eq!(control.entry_state(), expected);
            assert!(!control.cancel());
            assert!(!control.resume());
            let other = control.clone();
            let (first, second) = tokio::join!(control.checkpoint(), other.checkpoint());
            for result in [first, second] {
                if cancel {
                    assert!(matches!(result, Err(Error::Canceled)));
                } else {
                    assert!(matches!(result, Err(Error::Paused)));
                }
            }
        }
    }

    #[tokio::test]
    async fn shutdown_releases_parked_checkpoints_and_respects_prior_cancellation() {
        let control = TransferControl::new();
        assert!(control.pause());
        let future = control.checkpoint();
        tokio::pin!(future);
        assert!(futures::poll!(&mut future).is_pending());
        assert!(control.suspend());
        assert_eq!(control.state(), ControlState::Paused);
        let result = tokio::time::timeout(Duration::from_secs(1), future).await;
        assert!(matches!(result, Ok(Err(Error::Paused))));
        assert!(!control.resume());
        let canceled = TransferControl::new();
        assert!(canceled.cancel());
        assert!(!canceled.suspend());
        assert!(matches!(canceled.checkpoint().await, Err(Error::Canceled)));
    }

    /// 暂停后同一个 checkpoint future 挂起，resume 后完成 Ok
    #[tokio::test]
    async fn test_control_pause_parks_same_future() {
        let c = TransferControl::new();
        assert!(c.pause());
        let waiter = {
            let c = c.clone();
            tokio::spawn(async move { c.checkpoint().await })
        };
        let mut waiter = waiter;
        // 给它时间真正进入挂起状态
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut waiter)
                .await
                .is_err(),
            "暂停期间 checkpoint 必须保持 pending（不忙等、不返回）"
        );
        assert!(c.resume());
        let joined = tokio::time::timeout(Duration::from_millis(1000), waiter)
            .await
            .expect("resume 后同一个 future 应被唤醒");
        assert!(joined.expect("join ok").is_ok(), "恢复后检查点返回 Ok");
    }

    /// 挂起中的 checkpoint 在取消时立刻返回 Err(Canceled)
    #[tokio::test]
    async fn test_control_park_wakes_on_cancel() {
        let c = TransferControl::new();
        assert!(c.pause());
        let waiter = {
            let c = c.clone();
            tokio::spawn(async move { c.checkpoint().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(c.cancel());
        let joined = tokio::time::timeout(Duration::from_millis(1000), waiter)
            .await
            .expect("取消应唤醒挂起的检查点");
        let err = joined.expect("join ok").expect_err("取消后应返回错误");
        assert!(matches!(err, Error::Canceled));
    }

    /// 多个并发检查点共享同一个控制器
    #[tokio::test]
    async fn test_control_multiple_waiters() {
        let c = TransferControl::new();
        assert!(c.pause());
        let mut handles = Vec::new();
        for _ in 0..4 {
            let c = c.clone();
            handles.push(tokio::spawn(async move { c.checkpoint().await.is_ok() }));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(c.resume());
        for h in handles {
            assert!(h.await.expect("join ok"), "所有等待者都应在恢复后继续");
        }
    }

    // ---------------- 持久化：原子写 + 损坏留档 ----------------

    /// 落盘后重新加载：内容一致，且不留下临时文件
    #[test]
    fn persist_is_atomic_and_survives_reload() {
        let path = tmp_json("atomic-roundtrip");
        {
            let tm = TaskManager::new(Some(path.clone()));
            tm.add(sample_task(1, TaskStatus::Pending));
            tm.add(sample_task(2, TaskStatus::Paused));
        }
        let reloaded = TaskManager::new(Some(path.clone()));
        let names: Vec<String> = reloaded
            .list()
            .iter()
            .map(|t| t.file_name.clone())
            .collect();
        assert_eq!(names, vec!["t.bin", "t.bin"], "两条任务都应读回来");
        assert_eq!(reloaded.list().len(), 2);
        // 临时名是 `<name>.tmp-<pid>-<序号>`：按前缀扫，任何残留都算失败
        let leftover: Vec<String> = std::fs::read_dir(path.parent().expect("父目录"))
            .expect("读取临时目录")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("tasks.json.tmp-"))
            .collect();
        assert!(
            leftover.is_empty(),
            "rename 之后临时文件不应残留：{leftover:?}"
        );
    }

    /// 进度去抖：高频 `set_progress` 不能每次都写盘
    ///
    /// 观测手段是 `persist_writes()` 探针——它在 `TableStore` 真正把文件写成功之后自增，
    /// 读的是「实际写了几次文件」而不是某个内部标志位；磁盘内容另用重新加载校验，两条腿
    /// 都要站住。
    ///
    /// 以最近一次写入尝试为起点，显式传入生产窗口内、截止前 1ns、恰好截止的单调时间。
    #[test]
    fn progress_persist_is_debounced() {
        // ---- 间隔内：生产默认 1000ms ----
        let window_path = tmp_json("debounce-window");
        let window = TaskManager::new(Some(window_path.clone()));
        let id = window.next_id();
        window.add(sample_task(id, TaskStatus::Running));
        let before = window.persist_writes();
        // 刚落过一次盘，紧接着的进度只进内存
        let at = crate::lock_or_recover(&window.last_attempt).unwrap();
        window.set_progress_at(id, 150 * 1024, 200 * 1024, 9_100, at);
        assert_eq!(window.persist_writes(), before, "间隔内的进度不应写盘");
        assert_eq!(
            window.get(id).expect("task").bytes_done,
            150 * 1024,
            "内存里的进度必须已经更新"
        );

        // `flush_progress` 负责把尾巴补写下去，而且**不看 `pending`**：关窗时在途的
        // spawn_blocking 没法等待，只有同步再写一次才能保证最后那段进度真的在盘上。
        assert!(window.flush_progress(), "有持久化路径时 flush 必须落盘");
        let flushed = window.persist_writes();
        assert_eq!(flushed - before, 1, "flush 必须真写一次文件");
        // 第二次 flush 仍然写（内容不变，只多付一次 fsync）——这正是「不门控」的语义
        assert!(window.flush_progress(), "flush 不受 pending 门控");
        assert_eq!(
            window.persist_writes(),
            flushed + 1,
            "第二次 flush 仍要真写一次文件"
        );

        let reloaded = TaskManager::new(Some(window_path.clone()));
        assert_eq!(
            reloaded.get(id).expect("task").bytes_done,
            150 * 1024,
            "flush 之后磁盘上必须是新进度"
        );

        // ---- 跨过生产窗口阈值 ----
        let fast_path = tmp_json("debounce-threshold");
        let fast = TaskManager::new(Some(fast_path.clone()));
        let fast_id = fast.next_id();
        fast.add(sample_task(fast_id, TaskStatus::Running));
        let base = fast.persist_writes();

        // 100 次回调均在同一窗口内，速度采样独立推进。
        let start = crate::lock_or_recover(&fast.last_attempt).unwrap();
        let deadline = start + PROGRESS_PERSIST_INTERVAL;
        let inside = deadline - Duration::from_nanos(1);
        for i in 0..100u64 {
            fast.set_progress_at(fast_id, i * 1024, 100 * 1024, 1_000 + i * 50, inside);
        }
        assert_eq!(fast.persist_writes(), base, "截止前不能写盘");
        // 内存里的进度一次都没丢
        assert_eq!(fast.get(fast_id).expect("task").bytes_done, 99 * 1024);

        // 到达截止时刻，下一次进度必须立刻落盘。
        let before = fast.persist_writes();
        fast.set_progress_at(fast_id, 100 * 1024, 100 * 1024, 9_000, deadline);
        assert_eq!(fast.persist_writes() - before, 1, "跨过间隔后必须写盘");
        let loaded = TaskManager::new(Some(fast_path.clone()));
        assert_eq!(loaded.get(fast_id).unwrap().bytes_done, 100 * 1024);

        // 没有持久化路径时无事可写
        assert!(
            !TaskManager::new(None).flush_progress(),
            "无持久化路径时 flush 返回 false"
        );

        let _ = std::fs::remove_dir_all(window_path.parent().expect("dir"));
        let _ = std::fs::remove_dir_all(fast_path.parent().expect("dir"));
    }

    #[tokio::test]
    async fn progress_writes_coalesce_while_the_worker_is_busy() {
        let path = tmp_json("progress-worker");
        let tasks = TaskManager::new(Some(path.clone()));
        let id = tasks.enqueue(queued("busy")).unwrap();
        let before = tasks.persist_writes();
        let start = crate::lock_or_recover(&tasks.last_attempt).unwrap();
        let busy = tasks.progress_writer.try_acquire().unwrap();
        for i in 1..=32 {
            let at = start + PROGRESS_PERSIST_INTERVAL * i;
            tasks.set_progress_at(id, u64::from(i), 42, 1000, at);
        }
        assert_eq!(tasks.persist_writes(), before);
        assert_eq!(tasks.get(id).unwrap().bytes_done, 32);
        assert_eq!(*crate::lock_or_recover(&tasks.last_attempt), Some(start));
        drop(busy);

        tasks.set_progress_at(id, 33, 42, 1100, start + PROGRESS_PERSIST_INTERVAL * 32);
        // 许可在真正完成写盘后才归还，不靠 sleep 猜测阻塞线程何时运行。
        let _done = tasks.progress_writer.acquire().await.unwrap();
        assert_eq!(tasks.persist_writes(), before + 1);
        let loaded = TaskManager::new(Some(path.clone()));
        assert_eq!(loaded.get(id).unwrap().bytes_done, 33);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// 损坏的 tasks.json 不 panic、不留死档：改名留档后按空表启动
    #[test]
    fn corrupt_tasks_json_is_archived_instead_of_dropped() {
        let path = tmp_json("corrupt-archive");
        std::fs::write(&path, b"{ not json at all").expect("写入损坏文件");
        let tm = TaskManager::new(Some(path.clone()));
        assert!(tm.list().is_empty(), "损坏后按空任务表启动");
        assert!(!path.exists(), "坏文件必须被改名，不能留在原位反复触发");
        let archived: Vec<String> = std::fs::read_dir(path.parent().expect("父目录"))
            .expect("读取临时目录")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("tasks.json.corrupt-"))
            .collect();
        assert_eq!(archived.len(), 1, "应留下恰好一份留档，实际：{archived:?}");
    }
}
