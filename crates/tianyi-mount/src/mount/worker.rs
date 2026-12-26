//! Windows 与 Linux 共用的后台线程生命周期。发出停止请求和确认线程退出是两个事件。
//! 并发等待者共享同一个 join 结果，超时不会使下一次等待误判为成功。

use crate::error::{Error, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

enum State {
    Running(JoinHandle<()>),
    Joining,
    Exited,
    Failed,
}

struct Worker {
    state: Mutex<State>,
    finished: Condvar,
}

pub struct PlatformMount {
    unmount: Box<dyn Fn() + Send + Sync>,
    stop_requested: AtomicBool,
    worker: Arc<Worker>,
    actual_mount_point: String,
}

impl PlatformMount {
    pub fn new(
        unmount: Box<dyn Fn() + Send + Sync>,
        thread: JoinHandle<()>,
        actual_mount_point: String,
    ) -> Self {
        Self {
            unmount,
            stop_requested: AtomicBool::new(false),
            worker: Arc::new(Worker {
                state: Mutex::new(State::Running(thread)),
                finished: Condvar::new(),
            }),
            actual_mount_point,
        }
    }

    pub(super) fn is_active(&self) -> bool {
        if self.stop_requested.load(Ordering::Acquire) {
            return false;
        }
        match &*self.worker.state.lock().unwrap_or_else(|e| e.into_inner()) {
            State::Running(handle) => !handle.is_finished(),
            State::Joining => true,
            State::Exited | State::Failed => false,
        }
    }

    pub(super) fn request_stop(&self) -> bool {
        if self.stop_requested.swap(true, Ordering::AcqRel) {
            return false;
        }
        (self.unmount)();
        true
    }

    /// 幂等地请求卸载。
    pub fn stop(&self) -> Result<()> {
        self.request_stop();
        Ok(())
    }

    /// 阻塞的 join 只在监护线程执行。即使底层驱动卡住，调用者也能按时返回。
    pub(super) fn join(&self, timeout: Duration) -> Result<()> {
        let worker = &self.worker;
        let mut state = worker.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*state, State::Running(_)) {
            let State::Running(handle) = std::mem::replace(&mut *state, State::Joining) else {
                unreachable!("持锁期间状态不变");
            };
            let watcher = worker.clone();
            let started = std::thread::Builder::new()
                .name("tianyi-mount-join".into())
                .spawn(move || {
                    let outcome = if handle.join().is_ok() {
                        State::Exited
                    } else {
                        State::Failed
                    };
                    *watcher.state.lock().unwrap_or_else(|e| e.into_inner()) = outcome;
                    watcher.finished.notify_all();
                });
            if let Err(error) = started {
                *state = State::Failed;
                worker.finished.notify_all();
                return Err(error.into());
            }
        }
        let (state, _) = worker
            .finished
            .wait_timeout_while(state, timeout, |s| matches!(s, State::Joining))
            .unwrap_or_else(|e| e.into_inner());
        match *state {
            State::Exited => Ok(()),
            State::Failed => Err(Error::Other("挂载后台线程异常退出或无法等待其结束".into())),
            _ => Err(Error::Timeout(timeout)),
        }
    }

    pub fn join_timeout(&self, timeout: Duration) -> bool {
        self.join(timeout)
            .inspect_err(|error| log::warn!("等待挂载后台线程失败：{}", error.brief()))
            .is_ok()
    }

    pub fn actual_mount_point(&self) -> String {
        self.actual_mount_point.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_exit_without_explicit_stop_is_visible() {
        let worker = std::thread::spawn(|| {});
        let platform = PlatformMount::new(Box::new(|| {}), worker, String::new());
        assert!(platform.join_timeout(Duration::from_secs(3)));
        assert!(!platform.is_active());
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn worker_panic_is_never_reported_as_a_successful_join() {
        let worker = std::thread::spawn(|| panic!("test panic"));
        let platform = PlatformMount::new(Box::new(|| {}), worker, String::new());
        assert!(matches!(
            platform.join(Duration::from_secs(3)),
            Err(Error::Other(_))
        ));
        assert!(matches!(
            platform.join(Duration::ZERO),
            Err(Error::Other(_))
        ));
    }

    #[test]
    fn repeated_wait_cannot_claim_a_still_running_worker_has_exited() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let _ = rx.recv();
        });
        let platform = PlatformMount::new(Box::new(|| {}), worker, String::new());
        platform.stop().unwrap();
        assert!(!platform.join_timeout(Duration::ZERO));
        assert!(!platform.join_timeout(Duration::ZERO));
        tx.send(()).unwrap();
        assert!(platform.join_timeout(Duration::from_secs(3)));
        assert!(platform.join_timeout(Duration::ZERO));
    }

    #[test]
    fn concurrent_stop_requests_only_signal_the_worker_once() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let _ = rx.recv();
        });
        let platform = PlatformMount::new(
            Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                tx.send(()).unwrap();
            }),
            worker,
            String::new(),
        );
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    platform.stop().unwrap();
                    assert!(platform.join_timeout(Duration::from_secs(3)));
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
