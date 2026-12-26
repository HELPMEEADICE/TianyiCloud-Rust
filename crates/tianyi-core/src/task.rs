//! 传输任务管理器：上传/下载任务的队列、进度、暂停/恢复、持久化

use crate::error::{Error, Result};
use crate::fsutil::{corrupt_path, write_atomic};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// 传输控制状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    /// 正常传输
    Running,
    /// 用户暂停：传输在下一个检查点挂起，恢复后从原处继续
    Paused,
    /// 用户取消：传输在下一个检查点退出（终态）
    Canceled,
}

/// 协作式传输控制：UI 线程与 tokio 传输任务之间的暂停/恢复/取消开关
///
/// 内部用 `tokio::sync::watch` 传递状态。`checkpoint()` 先读当前值，
/// 发现 `Paused` 才 `changed().await`，因此不会丢失唤醒，也不会忙等；
/// 该 future 是取消安全的（被 drop 不会消费掉状态）。
///
/// `TransferControl` 可自由 `clone()`（全部字段都是轻量的 watch 句柄），
/// 且同时实现 `Send + Sync`，可以跨线程共享、也可以塞进 `Arc<dyn Fn>` 回调。
#[derive(Clone)]
pub struct TransferControl {
    tx: tokio::sync::watch::Sender<ControlState>,
    rx: tokio::sync::watch::Receiver<ControlState>,
}

impl std::fmt::Debug for TransferControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferControl")
            .field("state", &self.state())
            .finish()
    }
}

impl Default for TransferControl {
    fn default() -> Self {
        Self::new()
    }
}

impl TransferControl {
    /// 新建控制器，初始状态为 `Running`
    pub fn new() -> Self {
        let (tx, rx) = tokio::sync::watch::channel(ControlState::Running);
        TransferControl { tx, rx }
    }

    /// 当前状态
    pub fn state(&self) -> ControlState {
        *self.rx.borrow()
    }

    /// 请求暂停；仅当状态由 `Running` 变成 `Paused` 时返回 true
    ///
    /// 已经暂停或已取消时是无副作用的空操作（返回 false）——取消是终态，
    /// 暂停请求不能把它复活。
    pub fn pause(&self) -> bool {
        self.tx.send_if_modified(|s| {
            if *s == ControlState::Running {
                *s = ControlState::Paused;
                true
            } else {
                false
            }
        })
    }

    /// 请求恢复；仅当状态由 `Paused` 变成 `Running` 时返回 true
    ///
    /// 取消是终态：`cancel()` 之后调用本方法不会复活任务。
    pub fn resume(&self) -> bool {
        self.tx.send_if_modified(|s| {
            if *s == ControlState::Paused {
                *s = ControlState::Running;
                true
            } else {
                false
            }
        })
    }

    /// 取消传输；仅当状态真正变成 `Canceled` 时返回 true（幂等、终态）
    pub fn cancel(&self) -> bool {
        self.tx.send_if_modified(|s| {
            if *s == ControlState::Canceled {
                false
            } else {
                *s = ControlState::Canceled;
                true
            }
        })
    }

    /// 是否已取消
    pub fn is_canceled(&self) -> bool {
        self.state() == ControlState::Canceled
    }

    /// 协作式检查点
    ///
    /// - `Running`：立即返回 `Ok(())`，传输继续；
    /// - `Canceled`：返回 `Err(Error::Canceled)`；
    /// - `Paused`：挂起当前 future，直到用户 `resume()`（继续）或 `cancel()`（返回
    ///   `Err(Error::Canceled)`）。挂起期间不消耗 CPU，也不会丢失唤醒。
    pub async fn checkpoint(&self) -> Result<()> {
        // 每次检查点各自持有一个 receiver 副本：被 drop 的 future 不会消费掉状态，
        // 因此该 future 是取消安全的。
        let mut rx = self.rx.clone();
        loop {
            match *rx.borrow() {
                ControlState::Running => return Ok(()),
                ControlState::Canceled => return Err(Error::Canceled),
                // 暂停：等待状态变化后重新判断（不忙等、不丢唤醒）
                ControlState::Paused => {}
            }
            if rx.changed().await.is_err() {
                // 所有发送端都被丢弃：不可能再收到恢复/取消信号，
                // 按取消处理，避免传输永久挂起。
                return Err(Error::Canceled);
            }
        }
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
}

/// 速度采样窗口（毫秒）：窗口太小会让瞬时速度抖动
const SPEED_SAMPLE_WINDOW_MS: u64 = 200;

/// 进度落盘的默认最小间隔
///
/// 下载每 4 MiB 回调一次进度，10 MiB/s 的网络下就是每秒两三次「整表序列化 + fsync」，
/// 而这些字节数只是「重启后还能显示多少」的近似值——丢最后一秒完全可接受。
/// 代价：进程被强杀时最多回退一秒的进度。
///
/// 实际生效的是 [`TaskManager`] 上的实例字段，生产路径永远取本常量；只有测试会把它
/// 换成几十毫秒，好让去抖断言不必真的等一秒（墙钟长等待在多测试并行时是偶发红的源头）。
const PROGRESS_PERSIST_INTERVAL: Duration = Duration::from_millis(1000);

/// 任务表跨进程写锁的等待上限
///
/// 比配置文件短得多：进度落盘很频繁，抢不到就跳过，下一次回调会再试；在这里长时间
/// 等待只会拖慢传输 worker，换不来更正确的数据。
const LOCK_BUSY_TIMEOUT: Duration = Duration::from_millis(500);

/// 进度落盘的去抖状态
#[derive(Debug, Default)]
struct ProgressLatch {
    /// 上次尝试落盘的时刻。记的是**尝试**而不是成功：磁盘满这类持续故障如果按失败
    /// 重试，就会退回「每次进度回调都同步写一次」的老问题。
    last: Option<Instant>,
    /// 内存里有比磁盘更新的进度，还没写下去
    ///
    /// 只由节流逻辑记账，**不参与关窗 flush 的门控**（理由见 `flush_progress`）。
    /// 将来若有"仅当有待写时才写"的调用方，读的就是它。
    pending: bool,
}

/// 本进程自上次成功落盘以来动过的任务 id
///
/// 为什么需要它：CLI 与 GUI 可能同时开着，各自在内存里持有一份任务表。整表覆盖写会
/// 把对方刚写下的进度顶掉（对方那份更新，但我的快照更旧）。有了这份账，
/// [write_table] 就能做「我动过的以我为准，我没动过的以磁盘为准」的合并，从而让两个
/// 进程都能把各自的进展写进去。
#[derive(Debug, Default)]
struct DirtyTasks {
    /// 本进程修改过的任务
    touched: HashSet<u64>,
    /// 本进程删除过的任务（否则会被磁盘上的旧版复活）
    removed: HashSet<u64>,
}

impl DirtyTasks {
    fn touch(&mut self, id: u64) {
        self.touched.insert(id);
    }

    fn remove(&mut self, id: u64) {
        self.touched.remove(&id);
        self.removed.insert(id);
    }

    fn clear(&mut self) {
        self.touched.clear();
        self.removed.clear();
    }
}

/// 任务管理器（线程安全，供后台 tokio 任务使用）
pub struct TaskManager {
    tasks: Arc<Mutex<Vec<Task>>>,
    next_id: AtomicU64,
    /// 持久化路径
    persist_path: Option<PathBuf>,
    /// 进度落盘的去抖间隔（生产恒为 [`PROGRESS_PERSIST_INTERVAL`]，只有测试会改小）
    progress_interval: Duration,
    /// 进度去抖状态（见 [`TaskManager::set_progress`]）
    progress: Arc<Mutex<ProgressLatch>>,
    /// 串行化整表落盘：两次并发 rename 的落地顺序与快照顺序不一致时，磁盘上留下的
    /// 可能是更旧的一份
    writer: Arc<Mutex<()>>,
    /// 真正写成功过多少次文件（供测试观测去抖效果，不是业务状态）
    writes: Arc<AtomicU64>,
    /// 本进程改动过的任务 id（跨进程合并的依据，见 [DirtyTasks]）
    dirty: Arc<Mutex<DirtyTasks>>,
    /// 跨进程写锁路径（与任务表同目录的 tasks.json.lock）
    lock_path: Option<PathBuf>,
}

impl TaskManager {
    pub fn new(persist_path: Option<PathBuf>) -> Self {
        // 锁文件与任务表同目录：tasks.json → tasks.json.lock。
        // 只在这一层派生，调用方（GUI / CLI）不需要知道锁的存在。
        let lock_path = persist_path
            .as_ref()
            .map(|p| crate::fsutil::sibling_path(p, "lock"));
        let mut tm = TaskManager {
            tasks: Arc::new(Mutex::new(Vec::new())),
            next_id: AtomicU64::new(1),
            persist_path,
            progress_interval: PROGRESS_PERSIST_INTERVAL,
            progress: Arc::new(Mutex::new(ProgressLatch::default())),
            writer: Arc::new(Mutex::new(())),
            writes: Arc::new(AtomicU64::new(0)),
            dirty: Arc::new(Mutex::new(DirtyTasks::default())),
            lock_path,
        };
        tm.load();
        // 启动恢复：进程被杀/重启后所有 Running 任务的进度已经丢失，
        // 必须降级为 Paused，不能假装它们还在跑。
        tm.mark_interrupted_as_paused();
        tm
    }

    /// 指定去抖间隔的构造入口（仅测试可见）
    ///
    /// 只为让去抖测试把「跨过阈值」的等待从 1 秒压到几十毫秒：真 `sleep(1050ms)` 在多
    /// 测试并行、机器负载高时会偶发超时/抖动，那是观测方式的问题，不是被测逻辑的问题。
    /// 生产代码没有调用它的路径，所以用 `cfg(test)` 关掉，避免变成事实上的第二个构造器。
    #[cfg(test)]
    fn new_with_persist_interval(persist_path: Option<PathBuf>, interval: Duration) -> Self {
        let mut tm = Self::new(persist_path);
        tm.progress_interval = interval;
        tm
    }

    /// 加锁（忽略互斥锁中毒：任务表是缓存数据，中毒不应让整个进程不可用）
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Task>> {
        self.tasks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 添加任务，返回任务 ID
    pub fn add(&self, task: Task) -> u64 {
        let id = task.id;
        {
            let mut guard = self.lock();
            guard.push(task);
        }
        self.mark_touched(id);
        self.persist_blocking();
        id
    }

    /// 记「这个任务被我改过」，供跨进程合并时以我为准
    fn mark_touched(&self, id: u64) {
        crate::lock_or_recover(&self.dirty).touch(id);
    }

    /// 记「这个任务被我删了」，避免被磁盘上的旧版复活
    fn mark_removed(&self, id: u64) {
        crate::lock_or_recover(&self.dirty).remove(id);
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    /// 获取任务列表副本
    pub fn list(&self) -> Vec<Task> {
        self.lock().clone()
    }

    /// 在持锁期间提取轻量快照。回调应快速返回，不能重入任务管理器。
    pub fn inspect<R>(&self, read: impl FnOnce(&[Task]) -> R) -> R {
        read(&self.lock())
    }

    /// 按 ID 获取任务副本
    pub fn get(&self, id: u64) -> Option<Task> {
        self.lock().iter().find(|t| t.id == id).cloned()
    }

    /// 状态机校验后推进状态；非法转换返回 false 且不修改任务
    ///
    /// 每次成功转换都会立即落盘，避免进程崩溃后状态回退。
    pub fn transition(&self, id: u64, to: TaskStatus) -> bool {
        {
            let mut guard = self.lock();
            let Some(task) = guard.iter_mut().find(|t| t.id == id) else {
                return false;
            };
            if !transition_allowed(task.status, to) {
                return false;
            }
            task.status = to;
        }
        self.mark_touched(id);
        self.persist_blocking();
        true
    }

    /// 写入进度/速度（仅对 Pending / Running 任务有效）
    ///
    /// - `bytes_done`：已传输字节数（超过 `total_size` 时按 `total_size` 截断）；
    /// - `total_size`：文件总字节数，0 表示未知；
    /// - `now_ms`：当前毫秒时间戳，用于 200ms 采样窗口计算瞬时速度
    ///   （与 UI 原有算法保持一致）；
    /// - `progress` 写入 `0.0..=100.0` 的百分比。
    ///
    /// 落盘是**去抖**的：内存每次都更新，磁盘最多每秒写一次，且写动作被丢到阻塞线程池
    /// （调用方通常在 tokio worker 上）。所以「刚写完进度就断电」最多回退一秒；
    /// 关窗前请调 [`TaskManager::flush_progress`] 收尾。
    pub fn set_progress(&self, id: u64, bytes_done: u64, total_size: u64, now_ms: u64) {
        {
            let mut guard = self.lock();
            let Some(t) = guard.iter_mut().find(|t| t.id == id) else {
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
        }
        self.mark_touched(id);
        self.note_progress();
    }

    /// 启动恢复：把所有 `Running` 任务降级为 `Paused`
    ///
    /// `TaskManager::new` 会在读取 `tasks.json` 之后自动调用一次。
    pub fn mark_interrupted_as_paused(&self) {
        let changed: Vec<u64> = {
            let mut guard = self.lock();
            let mut changed = Vec::new();
            for t in guard.iter_mut() {
                if t.status == TaskStatus::Running {
                    t.status = TaskStatus::Paused;
                    // 进程都重启了，旧速度一定是假的
                    t.speed = 0;
                    changed.push(t.id);
                }
            }
            changed
        };
        if !changed.is_empty() {
            for id in changed {
                self.mark_touched(id);
            }
            self.persist_blocking();
        }
    }

    /// 未完成任务数（Pending / Running / Paused）
    pub fn active_count(&self) -> usize {
        self.lock()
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
        self.lock()
            .iter()
            .filter(|t| t.status.is_terminal())
            .count()
    }

    /// 清除所有终态任务（Completed / Canceled / Failed）
    pub fn clear_finished(&self) -> usize {
        let dropped: Vec<u64> = {
            let mut guard = self.lock();
            let dropped = guard
                .iter()
                .filter(|t| t.status.is_terminal())
                .map(|t| t.id)
                .collect();
            guard.retain(|t| !t.status.is_terminal());
            dropped
        };
        let count = dropped.len();
        for id in dropped {
            self.mark_removed(id);
        }
        self.persist_blocking();
        count
    }

    /// 更新任务
    pub fn update(&self, id: u64, f: impl FnOnce(&mut Task)) {
        {
            let mut guard = self.lock();
            if let Some(t) = guard.iter_mut().find(|t| t.id == id) {
                f(t);
            }
        }
        self.mark_touched(id);
        self.persist_blocking();
    }

    /// 删除任务
    pub fn remove(&self, id: u64) {
        {
            let mut guard = self.lock();
            guard.retain(|t| t.id != id);
        }
        self.mark_removed(id);
        self.persist_blocking();
    }

    pub fn clear_completed(&self) {
        let dropped: Vec<u64> = {
            let mut guard = self.lock();
            let dropped = guard
                .iter()
                .filter(|t| t.status == TaskStatus::Completed || t.status == TaskStatus::Failed)
                .map(|t| t.id)
                .collect();
            guard.retain(|t| t.status != TaskStatus::Completed && t.status != TaskStatus::Failed);
            dropped
        };
        for id in dropped {
            self.mark_removed(id);
        }
        self.persist_blocking();
    }

    /// 真正写成功过多少次文件（观测探针）
    ///
    /// 只为了让「进度去抖到底少写了多少次」可被测试**观测**到，不是业务状态：
    /// 调用方不应依赖它的具体数值。
    pub fn persist_writes(&self) -> u64 {
        self.writes.load(Ordering::SeqCst)
    }

    /// 立刻整表落盘（同步）
    ///
    /// 状态转换、增删、清理走这条：这些变化必须马上可见，否则崩溃后任务会「复活」成
    /// 用户已经取消/删掉的样子。
    fn persist_blocking(&self) -> bool {
        self.begin_write();
        match &self.persist_path {
            Some(path) => write_table(&self.table_store(path.clone())),
            None => false,
        }
    }

    /// 把整表落盘需要的共享句柄打成一包
    ///
    /// 落盘要跨线程（异步路径把写动作丢进阻塞线程池），因此这里全是 Arc 句柄；
    /// 打包成结构体只是为了让 write_table 的签名不至于六个参数。
    fn table_store(&self, path: PathBuf) -> TableStore {
        TableStore {
            path,
            lock_path: self.lock_path.clone(),
            tasks: Arc::clone(&self.tasks),
            writer: Arc::clone(&self.writer),
            writes: Arc::clone(&self.writes),
            dirty: Arc::clone(&self.dirty),
        }
    }

    /// 把进度立刻写下去（关窗收尾调用）
    ///
    /// **故意不按 `pending` 门控**：`note_progress` 在派发异步写之前就把 `pending` 清成
    /// false 了，而那条 `spawn_blocking` 在关窗时根本没法等待（runtime 关停会直接把它
    /// 丢掉）。此时若看 `pending` 就返回，最后一秒的进度会静默丢失，函数却声称自己已经
    /// 写下去了。关窗多付一次 fsync 的代价，远小于丢进度。
    ///
    /// 返回是否真的写了：没有持久化路径时返回 false。
    pub fn flush_progress(&self) -> bool {
        if self.persist_path.is_none() {
            return false;
        }
        self.persist_blocking()
    }

    /// 整表落盘（异步）
    ///
    /// `set_progress` 的调用点在 tokio worker 线程上（每次 4 MiB 一次回调），在那里做
    /// `to_string` + fsync 会把一个 worker 占死；丢给阻塞线程池去写。没有 runtime 时
    /// （单元测试、同步调用方）就地写，行为与同步版一致。
    fn persist_async(&self) {
        let Some(path) = self.persist_path.clone() else {
            return;
        };
        let tasks = Arc::clone(&self.tasks);
        let writer = Arc::clone(&self.writer);
        let writes = Arc::clone(&self.writes);
        let dirty = Arc::clone(&self.dirty);
        let lock_path = self.lock_path.clone();
        let store = TableStore {
            path,
            lock_path,
            tasks,
            writer,
            writes,
            dirty,
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            // 句柄拿到就丢：这是「发射后不管」——写盘失败要么磁盘满要么权限，重试
            // 没有任何区别，而 await 会把调用方（传输 worker）重新拖回等待里
            drop(tokio::task::spawn_blocking(move || {
                write_table(&store);
            }));
        } else {
            write_table(&store);
        }
    }

    /// 记一次「刚尝试过落盘」：更新节流时刻并清掉待写标记
    ///
    /// 必须在真正写之前调用——这样写失败也不会立刻重试，避免持续故障退化成
    /// 「每次进度回调都同步写一遍」。
    fn begin_write(&self) {
        let mut latch = crate::lock_or_recover(&self.progress);
        latch.last = Some(Instant::now());
        latch.pending = false;
    }

    /// 进度去抖：内存已经更新，这里决定这一轮要不要写盘
    ///
    /// 距上次落盘不足 `progress_interval`（生产为 [`PROGRESS_PERSIST_INTERVAL`]）时只置
    /// `pending`，下一次跨过阈值（或关窗时 `flush_progress`）才写——所以中断最坏丢一个
    /// 间隔的进度，换来的是每秒最多一次 fsync 而不是每 4 MiB 一次。
    fn note_progress(&self) {
        let due = {
            let mut latch = crate::lock_or_recover(&self.progress);
            latch.pending = true;
            match latch.last {
                Some(last) if last.elapsed() < self.progress_interval => false,
                _ => {
                    latch.last = Some(Instant::now());
                    latch.pending = false;
                    true
                }
            }
        };
        if due {
            self.persist_async();
        }
    }

    fn load(&mut self) {
        let Some(path) = &self.persist_path else {
            return;
        };
        let Ok(data) = std::fs::read_to_string(path) else {
            return; // 首次运行 / 文件读不出来：按空表启动，不 panic
        };
        match serde_json::from_str::<Vec<Task>>(&data) {
            Ok(tasks) => {
                let max_id = tasks.iter().map(|t| t.id).max().unwrap_or(0);
                self.next_id.store(max_id + 1, Ordering::SeqCst);
                *self.lock() = tasks;
            }
            Err(e) => {
                // 解析失败不再静默丢历史：改名留档，用户和我们事后都还能把内容捞回来。
                // 之后照旧按空表启动——一个坏文件不该让客户端起不来。
                let archived = corrupt_path(path);
                log::warn!(
                    "任务文件解析失败（{e}），已留档为 {}，本次按空任务表启动",
                    archived.display()
                );
                let _ = std::fs::rename(path, &archived);
            }
        }
    }
}

// 原子写与留档名的实现都在 `fsutil`：配置文件和任务表必须共用同一份代码，
// 否则迟早有一边悄悄退回直写。

/// 整表序列化并原子写盘
///
/// 锁顺序固定为「先 writer，再任务表快照」：反过来会让两次写盘的落地顺序与快照顺序
/// 相反，磁盘上最后留下的可能是更旧的一份。这里不与 `progress` 互锁，也就不存在
/// 环——`begin_write` 都在取 writer 之前就放锁了。
fn write_table(store: &TableStore) -> bool {
    let _serial = crate::lock_or_recover(&store.writer);
    // 跨进程写锁：抢不到就跳过本次写入（脏标记留着，下一次进度回调/状态转换会重试）。
    // 绝不绕过锁硬写——那正是「两个进程互相顶掉对方进展」的成因。
    let _guard = match &store.lock_path {
        Some(path) => match crate::flock::lock_exclusive(path, LOCK_BUSY_TIMEOUT) {
            Some(g) => Some(g),
            None => {
                log::debug!("任务表正被另一个进程写入，本次跳过落盘");
                return false;
            }
        },
        None => None,
    };
    // 取快照与脏账时都不嵌套持锁（tasks → dirty 是全程一致的唯一顺序）
    let ours = crate::lock_or_recover(&store.tasks).clone();
    let (touched, removed) = {
        let dirty = crate::lock_or_recover(&store.dirty);
        (dirty.touched.clone(), dirty.removed.clone())
    };
    let merged = merge_tables(read_table(&store.path), ours, &touched, &removed);
    let Ok(data) = serde_json::to_string(&merged) else {
        return false;
    };
    // 直写会在进程被杀/掉电时留下半截 JSON，下次启动整份历史都会被当成
    // 损坏丢弃；先写临时文件再 rename，"要么全旧要么全新"，没有中间态。
    if write_atomic(&store.path, data.as_bytes()).is_err() {
        return false;
    }
    store.writes.fetch_add(1, Ordering::SeqCst);
    // 落盘成功：内存视图归一成「磁盘上的那份」，脏账清零
    *crate::lock_or_recover(&store.tasks) = merged;
    crate::lock_or_recover(&store.dirty).clear();
    true
}

/// 整表落盘所需的共享句柄
struct TableStore {
    path: PathBuf,
    lock_path: Option<PathBuf>,
    tasks: Arc<Mutex<Vec<Task>>>,
    writer: Arc<Mutex<()>>,
    writes: Arc<AtomicU64>,
    dirty: Arc<Mutex<DirtyTasks>>,
}

/// 读磁盘上的任务表
///
/// 解析失败时**先留档再返回 None**：随后的写入会把目标文件整份替换掉，不留档就等于
/// 把用户的历史静默丢了。留档逻辑与启动时的 load 走同一条 fsutil::corrupt_path。
fn read_table(path: &Path) -> Option<Vec<Task>> {
    let data = std::fs::read_to_string(path).ok()?;
    if data.trim().is_empty() {
        return None;
    }
    match serde_json::from_str::<Vec<Task>>(&data) {
        Ok(tasks) => Some(tasks),
        Err(e) => {
            let archived = crate::fsutil::corrupt_path(path);
            log::warn!(
                "磁盘任务表解析失败（{e}），已留档为 {}，本次落盘以内存为准",
                archived.display()
            );
            let _ = std::fs::rename(path, &archived);
            None
        }
    }
}

/// 合并「我内存里的任务表」与「磁盘上的任务表」
///
/// 规则（对应 [DirtyTasks] 的语义）：
/// 1. 我动过的 id（touched）以**内存**为准——那是我刚写进去的进度/状态；
/// 2. 我没动过的 id 以**磁盘**为准——那是别的进程刚写下的最新状态，我这份是旧的；
/// 3. 磁盘上有、我内存里没有、我也没删过（removed）→ 保留，那是别的进程的任务；
/// 4. 我删过的 id 一律不保留，避免被旧版复活。
///
/// 合并结果按 id 升序，保证同一份状态写出来的文件字节一致（便于比对与测试）。
fn merge_tables(
    disk: Option<Vec<Task>>,
    ours: Vec<Task>,
    touched: &HashSet<u64>,
    removed: &HashSet<u64>,
) -> Vec<Task> {
    let Some(disk) = disk else {
        // 磁盘上没有可读的表（首次运行 / 刚被留档）：以内存为准
        let mut merged: Vec<Task> = ours
            .into_iter()
            .filter(|t| !removed.contains(&t.id))
            .collect();
        merged.sort_by_key(|t| t.id);
        return merged;
    };
    let mut disk_map: std::collections::HashMap<u64, Task> =
        disk.into_iter().map(|t| (t.id, t)).collect();
    let mut merged: Vec<Task> = Vec::with_capacity(ours.len() + disk_map.len());
    for task in ours {
        if removed.contains(&task.id) {
            continue;
        }
        if touched.contains(&task.id) {
            disk_map.remove(&task.id);
            merged.push(task);
            continue;
        }
        // 我没动过：
        // * 磁盘上有 → 用磁盘的那份（别的进程可能刚更新过它）；
        // * 磁盘上没有 → 说明别的进程把它删了，我也不能把它带回来。
        if let Some(from_disk) = disk_map.remove(&task.id) {
            merged.push(from_disk);
        }
    }
    for (id, task) in disk_map {
        if removed.contains(&id) {
            continue;
        }
        merged.push(task);
    }
    merged.sort_by_key(|t| t.id);
    merged
}

/// 传输会话（供 UI 绑定进度）
#[derive(Debug)]
pub struct TransferSession {
    pub task_id: u64,
    pub bytes_done: Arc<AtomicU64>,
    pub canceled: Arc<AtomicBool>,
    pub started: Instant,
}

impl TransferSession {
    pub fn new(task_id: u64) -> Self {
        TransferSession {
            task_id,
            bytes_done: Arc::new(AtomicU64::new(0)),
            canceled: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
        }
    }

    pub fn progress_callback(&self, total_size: u64) -> crate::transfer::ProgressCallback {
        let bytes_done = self.bytes_done.clone();
        Arc::new(move |n| {
            bytes_done.store(n, Ordering::SeqCst);
            let _ = total_size;
        })
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    /// 观测手段是 `persist_writes()` 探针——它在 `write_table` 真正把文件写成功之后自增，
    /// 读的是「实际写了几次文件」而不是某个内部标志位；磁盘内容另用重新加载校验，两条腿
    /// 都要站住。
    ///
    /// 时间语义拆成两半，各自选合适的间隔，谁都不再靠「机器别太忙」：
    /// - **间隔内不写**（高频 100 次回调、flush）用生产默认 1000ms：它只要求「两次相邻
    ///   调用落在同一个间隔里」，1 秒余量足够，不会因为被调度器抢占一下就红；
    /// - **跨过阈值必须写**用注入的 20ms 间隔 + `sleep(60ms)`：`sleep` 只会睡过头、不会
    ///   提前醒，所以这条与负载和时钟跳变都无关，长等待也从 1050ms 降到 60ms。
    #[test]
    fn progress_persist_is_debounced() {
        // ---- 间隔内：生产默认 1000ms ----
        let window_path = tmp_json("debounce-window");
        let window = TaskManager::new(Some(window_path.clone()));
        let id = window.next_id();
        window.add(sample_task(id, TaskStatus::Running));
        let before = window.persist_writes();
        // 刚落过一次盘，紧接着的进度只进内存
        window.set_progress(id, 150 * 1024, 200 * 1024, 9_100);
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

        // ---- 跨过阈值：注入 20ms 间隔 ----
        const INTERVAL: Duration = Duration::from_millis(20);
        let fast_path = tmp_json("debounce-threshold");
        let fast = TaskManager::new_with_persist_interval(Some(fast_path.clone()), INTERVAL);
        let fast_id = fast.next_id();
        fast.add(sample_task(fast_id, TaskStatus::Running));
        let base = fast.persist_writes();

        // 100 次高频回调（下载里就是 400 MiB 的传输量）：最多写两次
        for i in 0..100u64 {
            fast.set_progress(fast_id, i * 1024, 100 * 1024, 1_000 + i * 50);
        }
        let rapid = fast.persist_writes() - base;
        assert!(rapid <= 2, "一个间隔窗口内最多写两次，实际 {rapid} 次");
        // 内存里的进度一次都没丢
        assert_eq!(fast.get(fast_id).expect("task").bytes_done, 99 * 1024);

        // 等过 3 个注入间隔后，下一次进度必须立刻落盘
        std::thread::sleep(INTERVAL * 3);
        let before = fast.persist_writes();
        fast.set_progress(fast_id, 100 * 1024, 100 * 1024, 9_000);
        assert_eq!(fast.persist_writes() - before, 1, "跨过间隔后必须写盘");

        // 没有持久化路径时无事可写
        assert!(
            !TaskManager::new(None).flush_progress(),
            "无持久化路径时 flush 返回 false"
        );

        let _ = std::fs::remove_dir_all(window_path.parent().expect("dir"));
        let _ = std::fs::remove_dir_all(fast_path.parent().expect("dir"));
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
