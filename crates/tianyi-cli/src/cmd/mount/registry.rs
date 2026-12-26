//! 挂载进程间约定，包含注册表、控制文件、状态快照和 PID 存活检测。
use super::status_value;
use crate::error::{CliError, CliResult, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use tianyi_core::{flock, store::write_atomic};
use tianyi_mount::mount::{MountHandle, MountStatus};

/// 注册表文件名
const REGISTRY_FILE: &str = "mounts.json";
/// 控制文件与快照所在的子目录
const MOUNTS_DIR: &str = "mounts";
/// 抢注册表锁的最长等待
const LOCK_TIMEOUT: Duration = Duration::from_secs(3);
/// 锁文件超过这个时长就认为是崩溃残留
const LOCK_STALE: Duration = Duration::from_secs(10);

// ======================================================================
// 注册表
// ======================================================================

/// 注册表里的一条记录
///
/// 字段名是对外契约（脚本与 mounts/unmount 都按它工作），只能增不能改。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountRecord {
    /// 挂载点（由挂载实现回读的真实值，例如 Z: 或 /home/u/TianyiCloud）
    pub mount_point: String,
    /// UNC 路径
    pub unc: String,
    /// 云空间
    pub space: String,
    /// 账号
    pub account: String,
    /// 挂载进程的 PID
    pub pid: u32,
    /// 挂载开始时间（Unix 秒）
    pub started_at_unix: u64,
}

pub(super) fn registry_path(root: &Path) -> PathBuf {
    root.join(REGISTRY_FILE)
}

pub(super) fn mounts_dir(root: &Path) -> PathBuf {
    root.join(MOUNTS_DIR)
}

pub(super) fn control_path(root: &Path, mount_point: &str) -> PathBuf {
    mounts_dir(root).join(format!("{}.stop", mount_key(mount_point)))
}

pub(super) fn snapshot_path(root: &Path, mount_point: &str) -> PathBuf {
    mounts_dir(root).join(format!("{}.status.json", mount_key(mount_point)))
}

/// 把挂载点变成安全的文件名：`Z:` → `Z-<hash>`，`/home/u/TianyiCloud` → `home_u_TianyiCloud-<hash>`
///
/// 末尾带上原串的 FNV-1a 短哈希：不同挂载点消毒后撞名（例如 /a-b 与 /a_b）时
/// 不会互相踩控制文件——控制文件踩了就会挂错卸载目标。
pub(super) fn mount_key(mount_point: &str) -> String {
    let mut name = String::with_capacity(mount_point.len());
    for c in mount_point.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c);
        } else if c == ':' {
            name.push('-');
        } else {
            name.push('_');
        }
    }
    let name: String = name.trim_matches('_').chars().take(48).collect();
    let mut hash: u32 = 0x811c_9dc5;
    for b in mount_point.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let stem = if name.is_empty() { "_" } else { name.as_str() };
    format!("{stem}-{hash:08x}")
}

/// 注册表的跨进程写锁：create_new 的锁文件，Drop 时删除
struct RegistryLock {
    path: PathBuf,
}

impl Drop for RegistryLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn lock_registry(root: &Path) -> CliResult<RegistryLock> {
    std::fs::create_dir_all(root)?;
    let path = root.join(format!("{REGISTRY_FILE}.lock"));
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(RegistryLock { path }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // 上一次持锁的进程被 kill 掉会留下锁文件：超过 10 秒就抢过来
                let stale = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .map(|at| {
                        SystemTime::now()
                            .duration_since(at)
                            .map(|d| d > LOCK_STALE)
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if stale {
                    log::warn!("挂载注册表的锁文件已陈旧（{}），回收", path.display());
                    std::fs::remove_file(&path)?;
                    continue;
                }
                if Instant::now() >= deadline {
                    return Err(CliError::new(
                        ErrorCode::LocalIo,
                        format!(
                            "挂载注册表被另一个进程锁住了（{}），请稍后重试",
                            path.display()
                        ),
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// 读注册表：文件不存在 = 空表；文件损坏也不把功能整体打死（记日志，按空表继续）
pub fn read_registry(root: &Path) -> CliResult<Vec<MountRecord>> {
    let path = registry_path(root);
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(CliError::new(
                ErrorCode::LocalIo,
                format!("读取挂载注册表 {} 失败：{e}", path.display()),
            ))
        }
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    match serde_json::from_str::<Vec<MountRecord>>(&raw) {
        Ok(list) => Ok(list),
        Err(e) => {
            log::warn!("挂载注册表第 {} 行解析失败，按空表处理", e.line());
            Ok(Vec::new())
        }
    }
}

fn write_registry(root: &Path, list: &[MountRecord]) -> CliResult<()> {
    let path = registry_path(root);
    let body = serde_json::to_vec_pretty(list)
        .map_err(|e| CliError::new(ErrorCode::Internal, format!("序列化挂载注册表失败：{e}")))?;
    write_atomic(&path, &body)?;
    Ok(())
}

/// 读-改-写注册表（带跨进程锁与原子替换）
pub(super) fn with_registry<R>(
    root: &Path,
    f: impl FnOnce(&mut Vec<MountRecord>) -> R,
) -> CliResult<R> {
    // 内核锁在崩溃时自动释放。保留旧的 create_new 锁名以与旧 CLI 互斥。
    std::fs::create_dir_all(root)?;
    let _writer = flock::lock_exclusive(&root.join("mounts.writer.lock"), LOCK_TIMEOUT)
        .ok_or_else(|| CliError::new(ErrorCode::LocalIo, "无法取得挂载注册表写锁"))?;
    let _lock = lock_registry(root)?;
    let mut list = read_registry(root)?;
    let out = f(&mut list);
    write_registry(root, &list)?;
    Ok(out)
}

// ======================================================================
// 进程存活探测
// ======================================================================

/// 目标进程是否还在
///
/// Windows 用 OpenProcess + GetExitCodeProcess，Linux 用 /proc/<pid>。
/// 故意不用 tasklist：一次卸载要探测几十次，起子进程既慢又依赖输出格式。
#[cfg(windows)]
pub(super) fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    // SAFETY: 非空进程句柄仅在本作用域内使用，退出码缓冲有效，查询后关闭一次。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            // 打不开不一定是死了：拒绝访问说明进程还在（只是权限不够）
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

#[cfg(unix)]
pub(super) fn pid_alive(pid: u32) -> bool {
    pid != 0 && Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(not(any(windows, unix)))]
pub(super) fn pid_alive(_pid: u32) -> bool {
    true
}

// ======================================================================
// 状态快照
// ======================================================================

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(super) fn write_snapshot(path: &Path, handle: &MountHandle, pid: u32) -> std::io::Result<()> {
    let mut value = status_value(&handle.status(), pid, None);
    if let Some(map) = value.as_object_mut() {
        map.insert("noted_at_unix".to_string(), json!(now_unix()));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_vec(&value).map_err(std::io::Error::other)?;
    write_atomic(path, &body)
}

/// 挂载点可复用，进程崩溃或新挂载首次写入失败时，文件仍可能属于上一条注册记录。
pub(super) fn read_snapshot(root: &Path, record: &MountRecord) -> Option<MountStatus> {
    #[derive(Deserialize)]
    struct Snapshot {
        pid: u32,
        #[serde(flatten)]
        status: MountStatus,
    }

    let raw = std::fs::read(snapshot_path(root, &record.mount_point)).ok()?;
    let Snapshot { pid, status } = serde_json::from_slice(&raw).ok()?;
    (pid == record.pid
        && status.started_at_unix == record.started_at_unix
        && status.mount_point == record.mount_point
        && status.username == record.account
        && status.space == record.space
        && status.unc_path == record.unc)
        .then_some(status)
}
