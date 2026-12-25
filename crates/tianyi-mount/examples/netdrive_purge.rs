//! 只回收本应用遗留的 WinFsp 网络盘及其 Shell 缓存。
#[cfg(windows)]
fn main() {
    let cleaned = tianyi_mount::win::netuse::cleanup_stale();
    println!("完成：清理 {cleaned} 项");
}

/// 非 Windows 平台：本示例没有可执行的内容
#[cfg(not(windows))]
fn main() {
    eprintln!("netdrive_purge 只在 Windows 上可用：它清理的是 Windows 的网络驱动器痕迹");
}
