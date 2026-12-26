//! 后端逻辑：桥接 UI 事件与 tianyi-core 异步操作

use crate::app::MainWindow;
use slint::Weak;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tianyi_core::lock_or_recover;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::AbortHandle;

/// 由 UI 入口独占运行时，控制器只持有可克隆的调度句柄。
/// 即使最后一个控制器引用被后台任务释放，也不会在异步上下文析构 Runtime。
pub fn runtime() -> std::io::Result<Runtime> {
    Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
}

/// 封装跨线程调用 UI 的辅助函数
pub fn invoke_ui<F>(ui: &Weak<MainWindow>, f: F)
where
    F: FnOnce(&MainWindow) + Send + 'static,
{
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            f(&ui);
        }
    });
}

/// 一种可替换的读请求。代际校验还要在 UI 线程执行，abort 无法撤回已投递的闭包。
/// 只管理登录、目录和搜索等可丢弃的工作，不接收文件写入和传输任务。
#[derive(Default)]
pub(crate) struct LatestRequest {
    generation: AtomicU64,
    in_flight: Mutex<Option<AbortHandle>>,
}

impl LatestRequest {
    pub fn current(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn invalidate(&self) -> u64 {
        let mut active = lock_or_recover(&self.in_flight);
        let id = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(task) = active.take() {
            task.abort();
        }
        id
    }

    /// 关窗只停止仍在轮询的登录，已接受的凭据仍应完成保存。
    pub fn abort(&self) {
        if let Some(task) = lock_or_recover(&self.in_flight).take() {
            task.abort();
        }
    }

    // 仅登录完成时需要一次性提交，防止队列里后到的通知再次更新表单。
    pub fn accept(&self, id: u64) -> bool {
        self.generation
            .compare_exchange(id, id + 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn spawn(
        &self,
        id: u64,
        runtime: &Handle,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let mut active = lock_or_recover(&self.in_flight);
        if self.current() == id {
            *active = Some(runtime.spawn(future).abort_handle());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalidation_drops_the_pending_request_and_rejects_late_work() {
        let request = LatestRequest::default();
        let old = request.invalidate();
        let (guard, dropped) = tokio::sync::oneshot::channel::<()>();
        request.spawn(old, &Handle::current(), async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        let latest = request.invalidate();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), dropped)
                .await
                .unwrap()
                .is_err()
        );
        let (late, mut rx) = tokio::sync::oneshot::channel::<()>();
        request.spawn(
            old,
            &Handle::current(),
            async move { late.send(()).unwrap() },
        );
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
        assert!(!request.accept(old));
        assert!(request.accept(latest));
    }
}
