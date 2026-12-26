//! 挂载命令：mount / unmount / mounts
//!
//! 三件事必须**真的**做到，否则这个子命令就只是一层骗人的参数解析：
//!
//! 1. **真的挂载**：mount 走 tianyi_mount::mount::{prepare, mount}，然后前台阻塞；
//! 2. **跨进程卸载**：挂载进程是前台阻塞的，别的进程只能通过配置文件与它通信——
//!    注册表 <配置目录>/mounts.json 记录「谁挂在哪」，控制文件
//!    <配置目录>/mounts/<key>.stop 表示「请卸载」，挂载命令每 300ms 检查一次；
//! 3. 正常退出、Ctrl+C、父进程消失或 --timeout 丢弃 future 时，
//!    都会走到同一段收尾：卸载 + 删注册表项 + 删控制文件与状态快照。
//!
//! 关于「读写统计」的老实话：统计是**挂载进程内存里的**计数器，另一个进程读不到。
//! 因此挂载进程每约 2 秒把一份 [MountStatus] 快照写到 mounts/<key>.status.json，
//! mounts 子命令读取最近一次成功保存的快照。
//! 进程已经消失时快照会被标记为未挂载并在下一次 mounts 时清掉。
//!
//! 日志纪律：挂载层的错误消息可能带直链，进日志与进用户文案之前一律先过
//! [tianyi_mount::stats::scrub]（丢掉查询串并截断），因此不会有 token / cookie 泄露。

use crate::args::{MountArgs, UnmountArgs};
use crate::cmd::Runner;
use crate::error::{CliError, CliResult, ErrorCode};
use crate::output::Output;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};
use tianyi_core::file::{format_size, format_speed};
use tianyi_core::ConfigStore;
use tianyi_mount::mount::{
    self as mnt, backend_available, parse_mount_target, suggested_mount_point, MountOptions,
    MountStatus, DRIVE_NO_ROOT_DIR, DRIVE_REMOTE,
};
use tianyi_mount::stats::scrub;

/// 挂载命令检查控制文件与父进程号的周期
const WATCH_TICK: Duration = Duration::from_millis(300);
/// 每几个周期写一次状态快照（约 2 秒）
const SNAPSHOT_EVERY: u32 = 7;
mod registry;
use registry::{
    control_path, now_unix, pid_alive, read_snapshot, registry_path, snapshot_path, with_registry,
    write_snapshot,
};
#[cfg(test)]
use registry::{mount_key, mounts_dir};
pub use registry::{read_registry, MountRecord};

/// MountStatus 序列化后再补上 pid（以及 Windows 的驱动器类型）
fn status_value(status: &MountStatus, pid: u32, drive_type: Option<u32>) -> Value {
    let mut value = serde_json::to_value(status).unwrap_or(Value::Null);
    if !value.is_object() {
        value = json!({});
    }
    if let Some(map) = value.as_object_mut() {
        map.insert("pid".to_string(), json!(pid));
        if let Some(t) = drive_type {
            map.insert("drive_type".to_string(), json!(t));
            map.insert("drive_type_name".to_string(), json!(drive_type_name(t)));
        }
    }
    value
}

fn drive_type_name(t: u32) -> &'static str {
    match t {
        // GetDriveTypeW 的返回值（0..6），只列真实出现的几个
        DRIVE_NO_ROOT_DIR => "DRIVE_NO_ROOT_DIR",
        2 => "DRIVE_REMOVABLE",
        3 => "DRIVE_FIXED",
        DRIVE_REMOTE => "DRIVE_REMOTE",
        5 => "DRIVE_CDROM",
        6 => "DRIVE_RAMDISK",
        _ => "DRIVE_UNKNOWN",
    }
}

fn yes_no(flag: bool) -> &'static str {
    if flag {
        "是"
    } else {
        "否"
    }
}

// ======================================================================
// mount
// ======================================================================

/// 注册后、首次 await 前安装。超时会直接丢弃整个命令 future，不能把最后一个
/// 句柄交给后台 wait 线程，也不能依赖正在关闭的 Tokio 运行时执行异步清理。
struct RegisteredMount<'a, F: FnOnce() -> tianyi_mount::Result<()>> {
    root: &'a Path,
    record: &'a MountRecord,
    unmount: Option<F>,
}

impl<'a, F: FnOnce() -> tianyi_mount::Result<()>> RegisteredMount<'a, F> {
    fn register(root: &'a Path, record: &'a MountRecord, unmount: F) -> CliResult<Self> {
        // 发布注册记录之前清理旧控制文件，避免误删刚到达的卸载请求。
        with_registry(root, |list| {
            let _ = std::fs::remove_file(control_path(root, &record.mount_point));
            list.retain(|x| x.mount_point != record.mount_point);
            list.push(record.clone());
        })?;
        Ok(Self {
            root,
            record,
            unmount: Some(unmount),
        })
    }

    fn finish(&mut self) -> tianyi_mount::Result<()> {
        let Some(unmount) = self.unmount.take() else {
            return Ok(());
        };
        let outcome = unmount();
        cleanup_mounted(self.root, self.record);
        outcome
    }
}

impl<F: FnOnce() -> tianyi_mount::Result<()>> Drop for RegisteredMount<'_, F> {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            log::warn!("取消挂载时卸载失败：{}", error.brief());
        }
    }
}

// 注册表与控制文件归同一次挂载所有。延迟清理的旧命令不能删除新挂载的文件。
fn cleanup_mounted(root: &Path, record: &MountRecord) {
    if let Err(e) = with_registry(root, |list| {
        if list.contains(record) {
            list.retain(|x| x != record);
            let _ = std::fs::remove_file(control_path(root, &record.mount_point));
            let _ = std::fs::remove_file(snapshot_path(root, &record.mount_point));
        }
    }) {
        log::warn!("清理挂载注册表失败（下次 mounts 会自动回收）：{e}");
    }
}

/// 把挂载层的错误翻成稳定错误码
///
/// 只做分类，不改文案语义；消息一律先 scrub（挂载层的错误可能带上直链）。
fn map_mount_error(e: tianyi_mount::Error) -> CliError {
    use tianyi_mount::Error as E;
    match e {
        // 云端错误沿用 core 的分类：没登录仍然是 AUTH_REQUIRED(3)，网络仍然是 NETWORK(4)
        E::Cloud(core) => CliError::from(core),
        E::InvalidMountPoint(m) => {
            CliError::new(ErrorCode::Usage, format!("挂载点无效：{}", scrub(&m)))
        }
        E::WinFspMissing(m) => CliError::new(
            ErrorCode::MountUnavailable,
            format!(
                "未找到 WinFsp 运行时（{}）。装好 WinFsp 之后重新挂载。",
                scrub(&m)
            ),
        ),
        E::MountPointBusy(m) => CliError::new(
            ErrorCode::MountFailed,
            format!(
                "挂载点已被占用：{}；换一个盘符（tianyi-app -c mount Y:）或用 mounts 看谁在占",
                scrub(&m)
            ),
        ),
        other => {
            let message = scrub(&other.to_string());
            // 0x80070050 = ERROR_FILE_EXISTS：这个盘符或 UNC 前缀已经被一个卷占着。
            // 机器上遗留一个崩溃前的卷时就会撞上它，光说 NTSTATUS 用户没法自救。
            if message.contains("0x80070050") {
                CliError::new(
                    ErrorCode::MountFailed,
                    format!(
                        "{message}；该盘符或 UNC 前缀已被占用（多半是上次崩溃遗留的卷）。\
                         换一个盘符，或用 --unc-prefix 指定一个唯一的 UNC 前缀后重试"
                    ),
                )
            } else {
                CliError::new(ErrorCode::MountFailed, message)
            }
        }
    }
}

#[cfg(windows)]
async fn probe_drive_type(mount_point: &str) -> u32 {
    let root = if mount_point.ends_with(':') {
        format!("{mount_point}\\")
    } else {
        mount_point.to_string()
    };
    let mut kind = tianyi_mount::mount::drive_type_of(&root);
    // WinFsp 建完卷到「网络提供程序接管盘符」之间有一小段窗口，
    // 立刻查可能读到 DRIVE_NO_ROOT_DIR；最多等 2 秒再下结论。
    for _ in 0..10 {
        if kind == DRIVE_REMOTE {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        kind = tianyi_mount::mount::drive_type_of(&root);
    }
    kind
}

fn render_mounted(
    status: &MountStatus,
    mount_point: &str,
    drive_type: Option<u32>,
    pid: u32,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("已挂载：{mount_point}\n"));
    out.push_str(&format!("  UNC 路径   ：{}\n", status.unc_path));
    out.push_str(&format!("  只读       ：{}\n", yes_no(status.read_only)));
    out.push_str(&format!(
        "  零磁盘缓存 ：{}\n",
        yes_no(status.zero_disk_cache)
    ));
    out.push_str(&format!("  空间       ：{}\n", status.space));
    out.push_str(&format!("  账号       ：{}\n", status.username));
    out.push_str(&format!("  后端       ：{}\n", status.backend));
    if let Some(t) = drive_type {
        out.push_str(&format!("  驱动器类型 ：{t}（{}）\n", drive_type_name(t)));
    }
    out.push_str(&format!("  进程       ：{pid}（前台运行）\n"));
    out.push_str(&format!(
        "卸载：tianyi-app -c unmount {mount_point}（或 Ctrl+C）"
    ));
    out
}

/// 快照失败不应中断挂载。连续失败只提示一次，仅报告类别，避免输出路径或原始错误。
fn snapshot_warning(failing: &mut bool, result: std::io::Result<()>) -> Option<std::io::ErrorKind> {
    let was_failing = std::mem::replace(failing, result.is_err());
    result.err().filter(|_| !was_failing).map(|e| e.kind())
}

/// mount：真的挂载，然后前台阻塞到卸载
pub async fn mount(r: &mut Runner, args: MountArgs) -> CliResult<Output> {
    let root = r.ctx.config_root().clone();
    let requested = args
        .mount_point
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(suggested_mount_point);
    // 挂载点先校验：盘符非法 / 相对路径在这里就报 USAGE(2)，不必等到建卷
    let target = parse_mount_target(&requested).map_err(map_mount_error)?;
    // 环境不可用（缺 WinFsp / 无 /dev/fuse）单独一个退出码：它不是「挂载失败」
    backend_available().map_err(|msg| CliError::new(ErrorCode::MountUnavailable, scrub(&msg)))?;

    let session = r.ctx.service.session();
    let options = MountOptions {
        space: r.ctx.service.space(),
        account: if session.username.is_empty() {
            None
        } else {
            Some(session.username.clone())
        },
        mount_point: target.display(),
        unc_prefix: args.unc_prefix.clone(),
        // 只读与零磁盘缓存是当前实现的固有属性：
        // 命令行开关（--read-only / --no-disk-cache）只是让脚本能自证意图
        read_only: true,
        zero_disk_cache: true,
        fs: Default::default(),
    };

    // 挂载会话自己开一份 ConfigStore：挂载进程可能要活很久，
    // 不能和 CLI 的交互状态互相污染（见 tianyi_mount::session 的设计说明）
    let store = ConfigStore::open_at(root.clone())?;
    let (_cloud_session, fs) = mnt::prepare(store, &options).map_err(map_mount_error)?;
    let handle = mnt::mount(fs, options).map_err(map_mount_error)?;

    let mount_point = handle.mount_point();
    let pid = std::process::id();
    let printer = &r.ctx.printer;
    let status = handle.status();
    let record = MountRecord {
        mount_point: mount_point.clone(),
        unc: status.unc_path.clone(),
        space: status.space.clone(),
        account: status.username.clone(),
        pid,
        started_at_unix: status.started_at_unix,
    };
    // 注册失败时局部 handle 直接析构，按 MountHandle 的默认策略卸载。
    let mut guard = RegisteredMount::register(&root, &record, || handle.unmount())?;
    let control = control_path(&root, &mount_point);
    let snapshot = snapshot_path(&root, &mount_point);
    let mut failing = false;
    let mut publish_snapshot = || {
        let result = write_snapshot(&snapshot, &handle, pid);
        if let Some(kind) = snapshot_warning(&mut failing, result) {
            printer.diag(&format!(
                "警告：挂载状态快照写入失败（{kind}），mounts 统计可能过期，将自动重试"
            ));
        }
    };
    publish_snapshot();

    #[cfg(windows)]
    let drive_type = Some(probe_drive_type(&mount_point).await);
    #[cfg(not(windows))]
    let drive_type: Option<u32> = None;

    printer.diag(&render_mounted(&status, &mount_point, drive_type, pid));
    if let Some(t) = drive_type {
        if t != DRIVE_REMOTE {
            printer.diag(&format!(
                "警告：GetDriveTypeW({mount_point}\\) 实测 {t}（{}），期望 DRIVE_REMOTE({DRIVE_REMOTE})；\
                 资源管理器里可能不会显示成网络驱动器",
                drive_type_name(t)
            ));
        }
    }

    // 所有停止原因都在同一个 future 中汇合，不留后台轮询或额外句柄。
    let mut ticks = 0u32;
    let interrupt = r.hub.interrupted_signal();
    tokio::pin!(interrupt);
    loop {
        tokio::select! {
            _ = &mut interrupt => {
                printer.diag("收到中断：正在卸载挂载…");
                break;
            }
            _ = tokio::time::sleep(WATCH_TICK) => {}
        }
        if !handle.status().mounted {
            break;
        }
        if control.exists() {
            printer.diag(&format!("收到卸载请求（{mount_point}），正在卸载…"));
            break;
        }
        if let Some(parent) = args.parent_pid {
            if !pid_alive(parent) {
                printer.diag(&format!("父进程 {parent} 已退出：自动卸载 {mount_point}"));
                break;
            }
        }
        ticks = ticks.wrapping_add(1);
        if ticks.is_multiple_of(SNAPSHOT_EVERY) {
            publish_snapshot();
        }
    }
    guard.finish().map_err(map_mount_error)?;

    let final_status = handle.status();
    let mut data = status_value(&final_status, pid, drive_type);
    if let Some(map) = data.as_object_mut() {
        map.insert("unmounted".to_string(), json!(true));
    }
    let human = format!(
        "挂载已结束：{mount_point}\n  本次读取 {} / {} 次请求 / {} 次失败\n",
        format_size(final_status.bytes_total),
        final_status.requests,
        final_status.errors
    );
    Ok(Output::new(data, human))
}

// ======================================================================
// unmount
// ======================================================================

/// 两个挂载点是否指同一处
///
/// Windows 盘符大小写不敏感（Z: / z:\ / Z:\ 都是同一个），Linux 绝对路径大小写敏感，
/// 因此只对「单字母盘符」做大小写归一。
fn normalize_mount(raw: &str) -> String {
    let text = raw.trim();
    let trimmed = text.strip_suffix(['\\', '/']).unwrap_or(text);
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return trimmed.to_ascii_uppercase();
    }
    trimmed.to_string()
}

fn same_mount(a: &str, b: &str) -> bool {
    normalize_mount(a) == normalize_mount(b)
}

fn not_mounted(requested: &str, root: &Path, dead_pid: Option<u32>) -> CliError {
    let registry = registry_path(root);
    let message = match dead_pid {
        Some(pid) => {
            format!("没有在挂载：{requested} 的挂载进程 {pid} 已经退出（陈旧记录已清理，无事可做）")
        }
        None => format!(
            "没有在挂载：{requested} 不在 {} 里（用 tianyi-app -c mounts 看当前挂载）",
            registry.display()
        ),
    };
    CliError::new(ErrorCode::NotMounted, message).with_details(json!({
        "mount_point": requested,
        "stale_removed": dead_pid.is_some(),
        "registry_file": registry.display().to_string(),
    }))
}

/// unmount：写控制文件，然后等目标进程真的退出
///
/// 绝不「写完文件就说成功」：目标进程没退出就是卸载失败（MOUNT_FAILED, 11），
/// 目标本来就不存在才是 NOT_MOUNTED(12)——这两件事必须能分开。
pub async fn unmount(r: &mut Runner, args: UnmountArgs) -> CliResult<Output> {
    let root = r.ctx.config_root().clone();
    let requested = args.mount_point.trim().to_string();
    if requested.is_empty() {
        return Err(CliError::usage(
            "unmount 需要一个挂载点，例如 tianyi-app -c unmount Z:",
        ));
    }
    let found = read_registry(&root)?
        .into_iter()
        .find(|x| same_mount(&x.mount_point, &requested));
    let Some(record) = found else {
        return Err(not_mounted(&requested, &root, None));
    };
    if !pid_alive(record.pid) {
        // 陈旧记录：清理掉，然后明确报告「本来就没在挂载」
        cleanup_mounted(&root, &record);
        return Err(not_mounted(&requested, &root, Some(record.pid)));
    }

    let control = control_path(&root, &record.mount_point);
    if let Some(dir) = control.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        &control,
        format!(
            "mount_point={}\nmounted_pid={}\nrequested_by_pid={}\nrequested_at_unix={}\n",
            record.mount_point,
            record.pid,
            std::process::id(),
            now_unix()
        ),
    )?;

    let wait = Duration::from_secs(args.wait.max(1));
    let began = Instant::now();
    while pid_alive(record.pid) {
        if began.elapsed() >= wait {
            return Err(CliError::new(
                ErrorCode::MountFailed,
                format!(
                    "卸载超时（{} 秒）：{} 的挂载进程 {} 仍在运行。控制文件已留下，\
                     该进程一旦响应就会卸载；也可以直接结束它（进程退出会释放挂载）",
                    wait.as_secs(),
                    record.mount_point,
                    record.pid
                ),
            )
            .with_details(json!({
                "mount_point": record.mount_point,
                "pid": record.pid,
                "control_file": control.display().to_string(),
            })));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // 目标进程已经退出：把它没来得及清的那部分也补上（幂等）
    cleanup_mounted(&root, &record);
    let waited_ms = began.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    r.ctx.printer.diag(&format!(
        "{} 已卸载（挂载进程 {} 退出，等待 {waited_ms} 毫秒）",
        record.mount_point, record.pid
    ));
    let data = json!({
        "unmounted": true,
        "mount_point": record.mount_point,
        "unc_path": record.unc,
        "space": record.space,
        "account": record.account,
        "pid": record.pid,
        "stale": false,
        "waited_ms": waited_ms,
    });
    let human = format!(
        "已卸载 {}（挂载进程 {}，等待 {waited_ms} 毫秒）\n",
        record.mount_point, record.pid
    );
    Ok(Output::new(data, human))
}

// ======================================================================
// mounts
// ======================================================================

fn synthetic_status(record: &MountRecord, alive: bool) -> MountStatus {
    MountStatus {
        mounted: alive,
        mount_point: record.mount_point.clone(),
        unc_path: record.unc.clone(),
        label: String::new(),
        space: record.space.clone(),
        username: record.account.clone(),
        read_only: true,
        zero_disk_cache: true,
        backend: String::new(),
        started_at_unix: record.started_at_unix,
        bytes_total: 0,
        requests: 0,
        errors: 0,
        bytes_per_sec: 0.0,
        cached_dirs: 0,
        memory_budget: 0,
        last_error: None,
    }
}

fn render_mounts(items: &[Value]) -> String {
    if items.is_empty() {
        return "当前没有挂载\n".to_string();
    }
    let mut out = String::new();
    for item in items {
        let text = |key: &str| {
            item.get(key)
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string()
        };
        let number = |key: &str| item.get(key).and_then(Value::as_u64).unwrap_or(0);
        let flag = |key: &str| yes_no(item.get(key).and_then(Value::as_bool).unwrap_or(false));
        let alive = item.get("alive").and_then(Value::as_bool).unwrap_or(false);
        out.push_str(&format!(
            "{}  pid {}  {}\n",
            text("mount_point"),
            number("pid"),
            if alive {
                "运行中"
            } else {
                "进程已退出"
            }
        ));
        out.push_str(&format!(
            "    空间 {} / 账号 {}  只读 {}  零磁盘缓存 {}  后端 {}\n",
            text("space"),
            text("username"),
            flag("read_only"),
            flag("zero_disk_cache"),
            text("backend")
        ));
        out.push_str(&format!(
            "    读 {} / {} 次请求 / {} 次失败  最近速度 {}/s  目录缓存 {}\n",
            format_size(number("bytes_total")),
            number("requests"),
            number("errors"),
            format_speed(
                item.get("bytes_per_sec")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as u64
            ),
            number("cached_dirs")
        ));
    }
    out
}

/// mounts：列出注册表 + 每个挂载的最新状态快照
///
/// 陈旧记录（进程已经不在了）在这里顺手清掉，并且明确写进输出，
/// 而不是让用户对着一张「显示在挂但其实是死的」的表发呆。
pub fn mounts(r: &Runner) -> CliResult<Output> {
    let root = r.ctx.config_root().clone();
    let records = read_registry(&root)?;
    let mut items: Vec<Value> = Vec::with_capacity(records.len());
    let mut stale: Vec<String> = Vec::new();
    for record in &records {
        let alive = pid_alive(record.pid);
        let snapshot = read_snapshot(&root, record);
        let mut status = snapshot.unwrap_or_else(|| synthetic_status(record, alive));
        if !alive {
            // 进程都没了还声称「已挂载」就是骗人
            status.mounted = false;
        }
        let mut value = status_value(&status, record.pid, None);
        if let Some(map) = value.as_object_mut() {
            map.insert("alive".to_string(), json!(alive));
        }
        items.push(value);
        if !alive {
            stale.push(record.mount_point.clone());
            cleanup_mounted(&root, record);
        }
    }
    let count = items.len();
    let (backend_ok, backend_error) = match backend_available() {
        Ok(()) => (true, Value::Null),
        Err(message) => (false, json!(scrub(&message))),
    };
    let human = render_mounts(&items);
    let data = json!({
        "mounts": items,
        "count": count,
        "stale_removed": stale,
        "registry_file": registry_path(&root).display().to_string(),
        "backend_available": backend_ok,
        "backend_error": backend_error,
    });
    Ok(Output::new(data, human))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Context;
    use crate::interrupt::InterruptHub;

    fn runner() -> Runner {
        Runner::new(Context::for_test(false, true), InterruptHub::new())
    }

    #[test]
    fn snapshot_warns_once_per_failure_streak() {
        use std::io::ErrorKind::{NotFound, PermissionDenied};

        let mut failing = false;
        let mut observe = |result| snapshot_warning(&mut failing, result);
        assert_eq!(
            observe(Err(PermissionDenied.into())),
            Some(PermissionDenied)
        );
        assert_eq!(observe(Err(NotFound.into())), None);
        assert_eq!(observe(Ok(())), None);
        assert_eq!(observe(Ok(())), None);
        assert_eq!(observe(Err(NotFound.into())), Some(NotFound));
    }

    fn record(mount_point: &str, pid: u32) -> MountRecord {
        MountRecord {
            mount_point: mount_point.to_string(),
            unc: "\\\\TianyiCloud-tester\\Personal".to_string(),
            space: "personal".to_string(),
            account: "tester".to_string(),
            pid,
            started_at_unix: 1_700_000_000,
        }
    }

    #[tokio::test]
    async fn timeout_unmounts_before_removing_registry_and_control_files() {
        let r = runner();
        let root = r.ctx.config_root();
        let item = record("Z:", std::process::id());
        let control = control_path(root, "Z:");
        let snapshot = snapshot_path(root, "Z:");
        std::fs::create_dir_all(mounts_dir(root)).unwrap();
        std::fs::write(&control, b"old").unwrap();
        let mut calls = 0;
        let command = async {
            let _guard = RegisteredMount::register(root, &item, || {
                calls += 1;
                assert!(control.exists() && snapshot.exists());
                assert!(read_registry(root).unwrap().contains(&item));
                Ok(())
            })?;
            assert!(!control.exists());
            std::fs::write(&control, b"current")?;
            std::fs::write(&snapshot, b"current")?;
            std::future::pending::<CliResult<()>>().await
        };
        let err = crate::context::with_timeout(Some(Duration::ZERO), command)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout);
        assert_eq!(calls, 1);
        assert!(!control.exists() && !snapshot.exists());
        assert!(read_registry(root).unwrap().is_empty());
    }

    #[test]
    fn explicit_unmount_reports_failure_once_and_preserves_new_registration() {
        let r = runner();
        let root = r.ctx.config_root();
        let first = record("Z:", 111);
        let second = record("Z:", 222);
        let mut calls = 0;
        {
            let mut guard = RegisteredMount::register(root, &first, || {
                calls += 1;
                Err(tianyi_mount::Error::Timeout(Duration::ZERO))
            })
            .unwrap();
            assert!(matches!(
                guard.finish(),
                Err(tianyi_mount::Error::Timeout(_))
            ));
            assert!(read_registry(root).unwrap().is_empty());
        }
        assert_eq!(calls, 1);

        let _second = RegisteredMount::register(root, &second, || Ok(())).unwrap();
        std::fs::create_dir_all(mounts_dir(root)).unwrap();
        let control = control_path(root, "Z:");
        let snapshot = snapshot_path(root, "Z:");
        std::fs::write(&control, b"new").unwrap();
        std::fs::write(&snapshot, b"new").unwrap();
        cleanup_mounted(root, &first);
        assert_eq!(read_registry(root).unwrap(), vec![second.clone()]);
        assert_eq!(std::fs::read(control).unwrap(), b"new");
        assert_eq!(std::fs::read(snapshot).unwrap(), b"new");
    }

    #[test]
    fn mount_key_is_file_name_safe_and_collision_resistant() {
        let drive = mount_key("Z:");
        assert!(
            drive
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "控制文件名必须安全：{drive}"
        );
        assert_ne!(mount_key("Z:"), mount_key("Y:"));
        // 消毒后撞名的两个路径必须仍然不同（否则会卸载错目标）
        assert_ne!(mount_key("/a-b"), mount_key("/a_b"));
        assert_ne!(mount_key("/a/b"), mount_key("/a_b"));
        // 长度有界：Windows 路径长度限制
        assert!(mount_key(&"/x".repeat(200)).len() < 80);
    }

    #[test]
    fn same_mount_normalizes_drive_case_but_keeps_unix_case() {
        assert!(same_mount("Z:", "z:\\"));
        assert!(same_mount("Z:/", "z:"));
        assert!(same_mount("/home/u/TianyiCloud/", "/home/u/TianyiCloud"));
        assert!(
            !same_mount("/home/u/TC", "/home/u/tc"),
            "Linux 路径大小写敏感"
        );
    }

    #[test]
    fn registry_round_trips_and_survives_a_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("tianyi-reg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_registry(&dir).unwrap().is_empty(), "缺少文件 = 空表");
        with_registry(&dir, |list| list.push(record("Z:", 4242))).unwrap();
        let list = read_registry(&dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].mount_point, "Z:");
        // 损坏的注册表不能被当成致命错误（否则一次崩溃就永久卡死挂载功能）
        std::fs::write(registry_path(&dir), b"{not json").unwrap();
        assert!(read_registry(&dir).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_registry_updates_leave_each_record_once() {
        let dir = std::env::temp_dir().join(format!("tianyi-reg-writers-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::thread::scope(|scope| {
            for pid in 1..=8 {
                let root = &dir;
                scope.spawn(move || {
                    with_registry(root, |list| list.push(record(&pid.to_string(), pid))).unwrap()
                });
            }
        });
        let mut ids: Vec<_> = read_registry(&dir)
            .unwrap()
            .into_iter()
            .map(|r| r.pid)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=8).collect::<Vec<_>>());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mount_errors_map_to_the_documented_exit_codes() {
        use tianyi_mount::Error as M;
        // 缺 WinFsp：环境不可用(10)，不是「挂载失败」
        let e = map_mount_error(M::WinFspMissing("dll not found".to_string()));
        assert_eq!(e.code, ErrorCode::MountUnavailable);
        assert_eq!(e.exit_code(), 10);
        // 挂载点非法：参数问题(2)
        let e = map_mount_error(M::InvalidMountPoint("C:".to_string()));
        assert_eq!(e.code, ErrorCode::Usage);
        assert_eq!(e.exit_code(), 2);
        // 盘符被占 / 建卷失败：挂载失败(11)
        let e = map_mount_error(M::MountPointBusy("Z:".to_string()));
        assert_eq!(e.exit_code(), 11);
        // 没登录仍然是认证(3)：不能被挂载层吞成 MOUNT_FAILED
        let e = map_mount_error(M::Cloud(tianyi_core::Error::NotAuthenticated(
            "login first".to_string(),
        )));
        assert_eq!(e.code, ErrorCode::AuthRequired);
        assert_eq!(e.exit_code(), 3);
        // 遗留卷占用盘符/UNC 前缀：给出可自救的提示，而不是只丢一个 NTSTATUS
        let e = map_mount_error(M::WinFsp(
            "WinFsp 创建文件系统失败：NTSTATUS 0x80070050（盘符 T:）".to_string(),
        ));
        assert_eq!(e.exit_code(), 11);
        assert!(e.message.contains("--unc-prefix"), "{}", e.message);
        // 直链不许进错误文案：scrub 必须把查询串丢掉
        let e = map_mount_error(M::WinFsp(
            "http 403 https://cdn.example.com/a.bin?sign=SECRET".to_string(),
        ));
        assert!(!e.message.contains("SECRET"), "{}", e.message);
    }

    #[tokio::test]
    async fn unmount_without_any_mount_reports_not_mounted() {
        let mut r = runner();
        let err = unmount(
            &mut r,
            UnmountArgs {
                mount_point: "Z:".to_string(),
                wait: 1,
            },
        )
        .await
        .expect_err("没挂载必须报错，不能假装成功");
        assert_eq!(err.code, ErrorCode::NotMounted);
        assert_eq!(err.exit_code(), 12, "「本来就没挂」是独立的退出码");
        assert!(err.message.contains("没有在挂载"), "{}", err.message);
        let details = err.details.expect("要带 details");
        assert_eq!(details["stale_removed"], json!(false));
    }

    #[tokio::test]
    async fn unmount_cleans_stale_record_instead_of_claiming_success() {
        let mut r = runner();
        let root = r.ctx.config_root().clone();
        // 一个几乎不可能存在的 PID：记录在案但进程早就没了
        let dead = if cfg!(windows) { 999_999 } else { 4_000_000 };
        with_registry(&root, |list| list.push(record("Z:", dead))).unwrap();
        let err = unmount(
            &mut r,
            UnmountArgs {
                mount_point: "z:".to_string(),
                wait: 1,
            },
        )
        .await
        .expect_err("陈旧记录也要报「没有在挂载」");
        assert_eq!(err.code, ErrorCode::NotMounted);
        assert_eq!(err.exit_code(), 12);
        let details = err.details.expect("要带 details");
        assert_eq!(details["stale_removed"], json!(true));
        assert!(
            read_registry(&root).unwrap().is_empty(),
            "陈旧记录必须被清理"
        );
    }

    #[test]
    fn mounts_json_has_the_documented_shape() {
        let r = runner();
        let out = mounts(&r).expect("空注册表也要能列");
        for key in [
            "mounts",
            "count",
            "stale_removed",
            "registry_file",
            "backend_available",
            "backend_error",
        ] {
            assert!(out.data.get(key).is_some(), "缺少字段 {key}");
        }
        assert_eq!(out.data["count"], json!(0));
        assert_eq!(out.data["mounts"], json!([]));
        assert!(out.human.contains("没有挂载"));
    }

    #[test]
    fn mounts_rejects_a_previous_occupants_snapshot_even_if_the_pid_was_reused() {
        let r = runner();
        let root = r.ctx.config_root().clone();
        let current = record("Z:", std::process::id());
        with_registry(&root, |list| list.push(current.clone())).unwrap();
        std::fs::create_dir_all(mounts_dir(&root)).unwrap();
        let path = snapshot_path(&root, "Z:");
        let mut status = synthetic_status(&current, true);
        status.bytes_total = 4096;
        status.last_error = Some("old failure".into());
        for (key, old) in [
            ("pid", json!(current.pid.wrapping_add(1))),
            ("started_at_unix", json!(current.started_at_unix - 1)),
            ("mount_point", json!("Y:")),
            ("space", json!("family")),
            ("unc_path", json!("other")),
            ("username", json!("previous")),
        ] {
            let mut snapshot = status_value(&status, current.pid, None);
            snapshot[key] = old;
            std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
            assert!(read_snapshot(&root, &current).is_none(), "{key}");
        }
        let out = mounts(&r).unwrap();
        let item = &out.data["mounts"][0];
        assert_eq!(item["username"], current.account);
        assert_eq!(item["bytes_total"], 0);
        assert!(item["last_error"].is_null());
    }

    #[test]
    fn mounts_item_is_a_mount_status_plus_pid_and_alive() {
        let r = runner();
        let root = r.ctx.config_root().clone();
        // 用当前进程的 PID 伪造一条「活着」的记录 + 一份真实形状的快照
        let me = std::process::id();
        with_registry(&root, |list| list.push(record("Z:", me))).unwrap();
        let mut status = synthetic_status(&record("Z:", me), true);
        status.backend = "winfsp".to_string();
        status.bytes_total = 4096;
        status.requests = 2;
        status.cached_dirs = 3;
        let mut snapshot = status_value(&status, me, None);
        snapshot
            .as_object_mut()
            .unwrap()
            .insert("noted_at_unix".to_string(), json!(1));
        std::fs::create_dir_all(mounts_dir(&root)).unwrap();
        std::fs::write(
            snapshot_path(&root, "Z:"),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();

        let out = mounts(&r).expect("必须能列");
        let item = &out.data["mounts"][0];
        for key in [
            "mounted",
            "mount_point",
            "unc_path",
            "label",
            "space",
            "username",
            "read_only",
            "zero_disk_cache",
            "backend",
            "started_at_unix",
            "bytes_total",
            "requests",
            "errors",
            "bytes_per_sec",
            "cached_dirs",
            "memory_budget",
            "last_error",
            "pid",
            "alive",
        ] {
            assert!(item.get(key).is_some(), "MountStatus 缺字段 {key}");
        }
        assert_eq!(item["pid"], json!(me));
        assert_eq!(item["alive"], json!(true));
        assert_eq!(item["bytes_total"], json!(4096), "读写统计要来自快照");
        assert_eq!(item["requests"], json!(2));
        assert_eq!(item["cached_dirs"], json!(3));
        assert_eq!(item["backend"], json!("winfsp"));
        assert_eq!(out.data["count"], json!(1));
    }

    #[test]
    fn mounts_reports_dead_processes_as_stale_and_cleans_them() {
        let r = runner();
        let root = r.ctx.config_root().clone();
        let dead = if cfg!(windows) { 999_999 } else { 4_000_000 };
        with_registry(&root, |list| list.push(record("Z:", dead))).unwrap();
        let out = mounts(&r).expect("必须能列");
        assert_eq!(out.data["stale_removed"], json!(["Z:"]));
        assert_eq!(out.data["mounts"][0]["alive"], json!(false));
        assert_eq!(
            out.data["mounts"][0]["mounted"],
            json!(false),
            "进程没了就不能再声称已挂载"
        );
        assert!(read_registry(&root).unwrap().is_empty(), "陈旧记录要被清掉");
    }
}
