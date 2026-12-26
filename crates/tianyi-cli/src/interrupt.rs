//! Ctrl+C 语义：先温和暂停，再取消
//!
//! 传输命令与普通命令要区别对待：
//! * 传输**不能**被硬中断——传输 future 被 drop 就等于放弃收尾机会，任务表里会留下
//!   一个永远 Running 的幽灵任务，下载的 .part 也不保证是合法前缀。因此传输走
//!   TransferControl 的协作式检查点：第一次 Ctrl+C 请求暂停（保住断点），第二次才取消；
//! * 其它命令（列目录、搜索、登录轮询）可以立即放弃：它们没有需要收尾的本地状态。
//!
//! 实现用 tokio 的信号监听 + watch 广播，而不是自己装信号处理器：跨平台（Unix SIGINT /
//! Windows Ctrl+C）由 tokio 统一处理，也避免了在非 Unix 平台上手写 unsafe 代码。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tianyi_core::task::TransferControl;
use tokio::sync::watch;

/// 中断枢纽
pub struct InterruptHub {
    listening: AtomicBool,
    /// 当前正在跑的传输控制句柄
    control: Mutex<Option<TransferControl>>,
    /// 锁内更新中断次数并广播，避免订阅时丢失信号。1 暂停，2 及以上取消。
    tx: watch::Sender<u8>,
}

impl InterruptHub {
    /// 新建（不启动监听）
    pub fn new() -> Arc<Self> {
        let (tx, _rx) = watch::channel(0);
        Arc::new(InterruptHub {
            listening: AtomicBool::new(false),
            control: Mutex::new(None),
            tx,
        })
    }

    /// 在当前 runtime 上启动信号监听
    ///
    /// 必须在 tokio runtime 里调用；重复调用是幂等的。
    pub fn install(self: &Arc<Self>) {
        if self.listening.swap(true, Ordering::AcqRel) {
            return;
        }
        let hub = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    // 平台不支持信号（极少数嵌入式环境）：直接退出监听，命令照常执行
                    return;
                }
                let Some(hub) = hub.upgrade() else {
                    return;
                };
                hub.on_interrupt();
            }
        });
    }

    /// 处理一次中断
    pub fn on_interrupt(&self) {
        let (n, control) = {
            let slot = self.control.lock().unwrap_or_else(|e| e.into_inner());
            let n = self.hits().saturating_add(1);
            self.tx.send_replace(n);
            (n, slot.clone())
        };
        match (n, control) {
            (1, Some(ctl)) if ctl.pause() => {
                eprintln!("已请求暂停，正在收尾…（再按一次 Ctrl+C 取消）");
            }
            (2, Some(ctl)) if ctl.cancel() => {
                eprintln!("已请求取消…");
            }
            (_, Some(_)) => {}
            (1, None) => eprintln!("已中断（再按一次 Ctrl+C 强制退出）"),
            (_, None) => {}
        }
    }

    /// 挂上当前传输的控制句柄
    pub fn attach(&self, ctl: &TransferControl) {
        {
            let mut slot = self.control.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(ctl.clone());
            // 用户可能在解析目录或登记任务时已经发出中断。
            match self.hits() {
                0 => {}
                1 => {
                    ctl.pause();
                }
                _ => {
                    ctl.cancel();
                }
            }
        }
    }

    /// 摘掉控制句柄并清零计数（下一条命令重新从「第一次」算起）
    pub fn detach(&self) {
        let mut slot = self.control.lock().unwrap_or_else(|e| e.into_inner());
        *slot = None;
        self.tx.send_replace(0);
    }

    /// 已经收到的中断次数
    pub fn hits(&self) -> u8 {
        *self.tx.borrow()
    }

    /// 等一次中断（已经中断过则立即返回）
    pub async fn interrupted_signal(&self) {
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|hits| *hits > 0).await;
    }
}

/// 被中断时的统一错误
pub fn interrupted_error() -> crate::error::CliError {
    crate::error::CliError::new(crate::error::ErrorCode::Canceled, "操作已被中断（Ctrl+C）")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn first_hit_pauses_and_second_cancels() {
        let hub = InterruptHub::new();
        let ctl = TransferControl::new();
        hub.attach(&ctl);
        hub.on_interrupt();
        assert_eq!(ctl.state(), tianyi_core::task::ControlState::Paused);
        assert_eq!(hub.hits(), 1);
        hub.on_interrupt();
        assert_eq!(ctl.state(), tianyi_core::task::ControlState::Canceled);
        assert_eq!(hub.hits(), 2);
    }

    #[tokio::test]
    async fn foreground_second_hit_before_checkpoint_cancels() {
        let hub = InterruptHub::new();
        let control = TransferControl::for_foreground();
        hub.attach(&control);
        hub.on_interrupt();
        assert_eq!(control.state(), tianyi_core::task::ControlState::Paused);
        assert!(!control.resume());
        hub.on_interrupt();
        assert_eq!(hub.hits(), 2);
        assert!(matches!(
            control.checkpoint().await,
            Err(tianyi_core::Error::Canceled)
        ));
    }

    #[tokio::test]
    async fn foreground_late_interrupt_cannot_change_acknowledged_pause() {
        let hub = InterruptHub::new();
        let control = TransferControl::for_foreground();
        hub.on_interrupt();
        hub.attach(&control);
        assert!(matches!(
            control.checkpoint().await,
            Err(tianyi_core::Error::Paused)
        ));
        hub.on_interrupt();
        assert!(!control.is_canceled());
    }

    #[tokio::test]
    async fn detach_resets_and_drops_control() {
        let hub = InterruptHub::new();
        let ctl = TransferControl::new();
        hub.attach(&ctl);
        hub.on_interrupt();
        hub.detach();
        assert_eq!(hub.hits(), 0);
        // 再中断不应影响已经摘掉的句柄
        hub.on_interrupt();
        assert_eq!(ctl.state(), tianyi_core::task::ControlState::Paused);
    }

    #[tokio::test]
    async fn signal_wakes_waiters_and_is_not_lost() {
        let hub = InterruptHub::new();
        let waiter = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move { hub.interrupted_signal().await })
        };
        tokio::task::yield_now().await;
        hub.on_interrupt();
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("必须被唤醒")
            .expect("任务不应 panic");
        // 已经中断过时再次等待应立即返回
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            hub.interrupted_signal(),
        )
        .await
        .expect("已中断应立即返回");
    }

    #[tokio::test]
    async fn signal_before_subscribe_is_observed_until_detach() {
        let hub = InterruptHub::new();
        hub.on_interrupt();
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            hub.interrupted_signal(),
        )
        .await
        .expect("未开始监听时的中断也必须保留");
        let control = TransferControl::new();
        hub.attach(&control);
        assert_eq!(control.state(), tianyi_core::task::ControlState::Paused);
        for _ in 0..300 {
            hub.on_interrupt();
        }
        assert_eq!(hub.hits(), u8::MAX);
        assert!(control.is_canceled());
        hub.detach();
        assert_eq!(hub.hits(), 0);
    }
}
