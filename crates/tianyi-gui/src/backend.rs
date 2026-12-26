//! 后端逻辑：桥接 UI 事件与 tianyi-core 异步操作

use crate::app::MainWindow;
use slint::Weak;
use tokio::runtime::{Builder, Runtime};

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
