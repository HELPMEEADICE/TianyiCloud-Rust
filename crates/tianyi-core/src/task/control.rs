//! 单次传输的控制信号和进度通知。这里不持有任务表、磁盘存储或协议客户端。

use crate::error::{Error, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// 进度回调类型：接收已传输字节数
pub type ProgressCallback = Arc<dyn Fn(u64) + Send + Sync>;

/// 传输控制状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    /// 正常传输
    Running,
    /// 用户暂停。控制器决定在下一个检查点挂起还是退出并保留进度。
    Paused,
    /// 用户取消：传输在下一个检查点退出（终态）
    Canceled,
}

/// 用户暂停可在同一实例内恢复。退出应用时还需唤醒已挂起的检查点，
/// 结束实例并保留进度。这两种情况在任务列表中均显示为暂停。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Signal {
    Running,
    Parked,
    // 前台第一次中断，检查点确认之前允许第二次中断升级为取消。
    PauseRequested,
    Suspended,
    Canceled,
}

/// 协作式传输控制。所有克隆共享同一条 watch 通道，独立控制器互不影响。
#[derive(Clone)]
pub struct TransferControl {
    tx: tokio::sync::watch::Sender<Signal>,
    rx: tokio::sync::watch::Receiver<Signal>,
    on_pause: Signal,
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
    /// GUI 活跃任务在暂停时挂起，恢复后继续执行同一个 future。
    pub fn new() -> Self {
        let (tx, rx) = tokio::sync::watch::channel(Signal::Running);
        Self {
            tx,
            rx,
            on_pause: Signal::Parked,
        }
    }

    /// 前台命令没有恢复活跃 future 的入口。暂停时从检查点返回，
    /// 由下次启动的任务创建新控制器继续传输。
    pub fn for_foreground() -> Self {
        Self {
            on_pause: Signal::PauseRequested,
            ..Self::new()
        }
    }

    /// 同一任务 ID 的重试也会创建新实例，旧实例的迟到回调不能修改新实例。
    pub fn same_transfer(&self, other: &Self) -> bool {
        self.tx.same_channel(&other.tx)
    }

    pub fn state(&self) -> ControlState {
        match *self.rx.borrow() {
            Signal::Running => ControlState::Running,
            Signal::Parked | Signal::PauseRequested | Signal::Suspended => ControlState::Paused,
            Signal::Canceled => ControlState::Canceled,
        }
    }

    /// 任务和单文件入口不能等待 GUI 恢复。前台暂停一旦在此返回，
    /// 就和在异步检查点退出一样，迟到的取消不能改变收尾语义。
    pub(crate) fn entry_state(&self) -> ControlState {
        let state = self.state();
        if state == ControlState::Paused && self.on_pause == Signal::PauseRequested {
            self.transition(Signal::PauseRequested, Signal::Suspended);
            // 若另一个检查点或取消抢先，使用已经确定的终态。
            return self.state();
        }
        state
    }

    /// 只有运行中可以暂停。
    pub fn pause(&self) -> bool {
        self.transition(Signal::Running, self.on_pause)
    }

    /// 只恢复挂起的活跃实例。已取消或退出的实例不能复活。
    pub fn resume(&self) -> bool {
        self.transition(Signal::Parked, Signal::Running)
    }

    fn transition(&self, from: Signal, to: Signal) -> bool {
        self.tx.send_if_modified(|s| {
            if *s != from {
                return false;
            }
            *s = to;
            true
        })
    }

    /// 登出或关闭应用时结束当前实例，包括已经挂起的检查点。保留下载前缀。
    pub fn suspend(&self) -> bool {
        self.stop(Signal::Suspended)
    }

    /// 用户取消当前实例，要求清理本次下载的临时文件。
    pub fn cancel(&self) -> bool {
        self.stop(Signal::Canceled)
    }

    fn stop(&self, to: Signal) -> bool {
        self.tx.send_if_modified(|s| {
            if matches!(s, Signal::Suspended | Signal::Canceled) {
                return false;
            }
            *s = to;
            true
        })
    }

    pub fn is_canceled(&self) -> bool {
        self.state() == ControlState::Canceled
    }

    /// 运行中继续。活跃暂停时挂起等待恢复或结束，前台暂停或退出返回
    /// `Error::Paused`，取消返回 `Error::Canceled`。
    pub async fn checkpoint(&self) -> Result<()> {
        // 每个检查点独立等待，不消费其他检查点的唤醒。
        let mut rx = self.rx.clone();
        loop {
            // 先释放 watch 读锁，再尝试确认暂停。多个并发分片只接受同一个终态。
            let signal = *rx.borrow_and_update();
            match signal {
                Signal::PauseRequested => {
                    self.transition(Signal::PauseRequested, Signal::Suspended);
                    continue;
                }
                Signal::Running => return Ok(()),
                Signal::Canceled => return Err(Error::Canceled),
                Signal::Suspended => return Err(Error::Paused),
                Signal::Parked => {}
            }
            if rx.changed().await.is_err() {
                return Err(Error::Canceled);
            }
        }
    }
}

/// 兼容已有的进度订阅者。回调只记录累计字节数，不截断或换算为百分比。
///
/// ```
/// use std::sync::atomic::Ordering;
/// use tianyi_core::{task::TransferSession, transfer::ProgressCallback};
///
/// let session = TransferSession::new(1);
/// let update: ProgressCallback = session.progress_callback(0);
/// update(12);
/// update(42);
/// assert_eq!(session.bytes_done.load(Ordering::SeqCst), 42);
/// ```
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

    pub fn progress_callback(&self, _total_size: u64) -> ProgressCallback {
        let bytes_done = self.bytes_done.clone();
        Arc::new(move |n| {
            bytes_done.store(n, Ordering::SeqCst);
        })
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
    }
}
