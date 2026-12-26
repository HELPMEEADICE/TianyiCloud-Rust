//! WinFsp 自行管理网络提供程序。不要按盘符取消 WNet 连接，也不要清空用户的网络历史。
//! 每个盘符用独占文件记录本次 WinFsp 的完整设备目标，进程异常结束会自动释放文件锁。
use super::sys::to_wide;
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::ptr::{null, null_mut};
use windows_sys::Win32::UI::WindowsAndMessaging::DEV_BROADCAST_VOLUME;
use windows_sys::Win32::{Storage::FileSystem::*, System::Com::CoTaskMemFree, UI::Shell::*};
use winreg::{enums::HKEY_CURRENT_USER, RegKey};

const CACHE: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2";

pub fn dos_device_target(local: &str) -> Option<String> {
    let mut buf = [0u16; 2048];
    // SAFETY: 输入按 UTF-16 终止，输出容量以 u16 计，两个缓冲在调用期间均有效。
    let n = unsafe { QueryDosDeviceW(to_wide(local).as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 {
        return None;
    }
    String::from_utf16(buf.split(|&c| c == 0).next()?).ok()
}

/// 只接受 unc_prefix 能生成的名字，拒绝额外的路径段和任意 CLI 自定义共享。
fn cloud_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    let Some((server, share)) = lower.strip_prefix("##").and_then(|s| s.split_once('#')) else {
        return false;
    };
    matches!(share, "personal" | "family")
        && (server == "tianyicloud"
            || server.strip_prefix("tianyicloud-").is_some_and(|id| {
                (1..=40).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            }))
}

fn shell_key(target: &str) -> Option<String> {
    let (guid, unc) = target.strip_prefix(r"\Device\Volume{")?.split_once(r"}\")?;
    if guid.len() != 36
        || !guid.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    let (server, share) = unc.split_once('\\')?;
    let key = format!("##{server}#{share}");
    cloud_key(&key).then_some(key)
}

fn letters() -> impl Iterator<Item = String> {
    ('A'..='Z').map(|c| format!("{c}:"))
}

fn forget_if_unused(key: &str) -> bool {
    if !cloud_key(key) {
        return false;
    }
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let unc = key.replace('#', "\\").to_ascii_lowercase();
    for local in letters() {
        // 其他进程的活动卷、SMB 和持久化映射也可能指向同一个 UNC。
        if dos_device_target(&local).is_some_and(|t| t.to_ascii_lowercase().ends_with(&unc[1..]))
            || hkcu
                .open_subkey(format!(r"Network\{}", &local[..1]))
                .and_then(|k| k.get_value::<String, _>("RemotePath"))
                .is_ok_and(|s| s.eq_ignore_ascii_case(&unc))
        {
            return false;
        }
    }
    hkcu.delete_subkey_all(format!(r"{CACHE}\{key}")).is_ok()
}

/// 广播超时后接收窗口仍可能在处理消息。每个盘符共用一份只读、进程期有效的参数。
fn removal_notice(local: &str) -> Option<&'static DEV_BROADCAST_VOLUME> {
    use std::sync::OnceLock;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    static VOLUMES: OnceLock<[DEV_BROADCAST_VOLUME; 26]> = OnceLock::new();
    let [letter @ b'A'..=b'Z', b':'] = local.as_bytes() else {
        return None;
    };
    let volumes = VOLUMES.get_or_init(|| {
        std::array::from_fn(|index| DEV_BROADCAST_VOLUME {
            dbcv_size: std::mem::size_of::<DEV_BROADCAST_VOLUME>() as u32,
            dbcv_devicetype: DBT_DEVTYP_VOLUME,
            dbcv_reserved: 0,
            dbcv_unitmask: 1 << index,
            dbcv_flags: DBTF_NET,
        })
    });
    volumes.get(usize::from(*letter - b'A'))
}

/// 同时通知具体盘符和“此电脑”虚拟文件夹。即便设备和网络表已空，旧视图仍需重新枚举。
fn refresh(local: Option<&str>) {
    // SAFETY: 消息使用 WM_DEVICECHANGE 的卷结构体。根路径和 PIDL 分别按 PATHW
    // 与 IDLIST 传入，SHCNF_FLUSH 下同步通知，成功分配的 PIDL 最后只释放一次。
    unsafe {
        let removed = local
            .filter(|mp| dos_device_target(mp).is_none())
            .and_then(|mp| removal_notice(mp).map(|volume| (mp, volume)));
        if let Some((mp, volume)) = removed {
            // 已打开的“此电脑”可能忽略 SHCNE_UPDATEDIR。和正常摘盘一样，
            // 只为已消失且有本次挂载记录的网络卷发送移除消息。
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_DEVICECHANGE,
                DBT_DEVICEREMOVECOMPLETE as usize,
                std::ptr::from_ref(volume) as isize,
                SMTO_ABORTIFHUNG,
                250,
                null_mut(),
            );
            let root = to_wide(&format!("{mp}\\"));
            SHChangeNotify(
                SHCNE_DRIVEREMOVED as i32,
                SHCNF_PATHW | SHCNF_FLUSH,
                root.as_ptr().cast(),
                null(),
            );
        }
        let mut drives = null_mut();
        if SHGetSpecialFolderLocation(null_mut(), CSIDL_DRIVES as i32, &mut drives) >= 0
            && !drives.is_null()
        {
            SHChangeNotify(
                SHCNE_UPDATEDIR as i32,
                SHCNF_IDLIST | SHCNF_FLUSH,
                drives.cast(),
                null(),
            );
            CoTaskMemFree(drives.cast());
        }
    }
}

fn record(local: &str, create: bool) -> Option<File> {
    let dir = dirs::data_local_dir()?
        .join("tianyi-cloud-rust")
        .join("mounts");
    if create {
        std::fs::create_dir_all(&dir).ok()?;
    }
    File::options()
        .read(true)
        .write(true)
        .create(create)
        .share_mode(0)
        .open(dir.join(format!("{}.target", &local[..1])))
        .ok()
}

pub(super) fn remember(local: &str, unc: &str) -> Option<File> {
    let target = dos_device_target(local)?;
    if !shell_key(&target)?.eq_ignore_ascii_case(&format!("#{}", unc.replace('\\', "#"))) {
        return None;
    }
    let mut file = record(local, true)?;
    file.set_len(0).ok()?;
    file.write_all(target.as_bytes()).ok()?;
    Some(file)
}

pub(super) fn cleanup(local: &str, file: Option<File>) {
    if !file.is_some_and(|f| recover(local, f)) {
        refresh(Some(local));
    }
}

fn recover(local: &str, mut file: File) -> bool {
    use std::io::Seek;
    let mut target = String::new();
    if file.rewind().is_err()
        || Read::by_ref(&mut file)
            .take(2048)
            .read_to_string(&mut target)
            .is_err()
    {
        return false;
    }
    let Some(key) = shell_key(&target) else {
        return false;
    };
    if dos_device_target(local).as_deref() == Some(&target) {
        // 即便检查后盘符被复用，内核仍只删除匹配此 GUID 和 UNC 的定义。
        // SAFETY: 两个以 NUL 结尾的 UTF-16 参数均存活至 DefineDosDeviceW 返回。
        let ok = unsafe {
            DefineDosDeviceW(
                DDD_RAW_TARGET_PATH | DDD_EXACT_MATCH_ON_REMOVE | DDD_REMOVE_DEFINITION,
                to_wide(local).as_ptr(),
                to_wide(&target).as_ptr(),
            )
        };
        if ok == 0 {
            return false;
        }
    }
    forget_if_unused(&key);
    // 通知完成前保留记录，避免清理中途进程终止后丢失需要刷新的盘符。
    refresh(Some(local));
    let _ = file.set_len(0);
    true
}

/// 启动时也处理旧版本仅残留在 Explorer 中的本应用默认共享。
pub fn cleanup_stale() -> usize {
    let mut count = 0;
    for local in letters() {
        if record(&local, false).is_some_and(|f| recover(&local, f)) {
            count += 1;
        }
    }
    if let Ok(cache) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(CACHE) {
        let keys: Vec<_> = cache
            .enum_keys()
            .flatten()
            .filter(|k| cloud_key(k))
            .collect();
        count += keys.iter().filter(|k| forget_if_unused(k)).count();
    }
    refresh(None);
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_messages_have_stable_storage_and_distinct_drive_bits() {
        let x = removal_notice("X:").unwrap();
        let z = removal_notice("Z:").unwrap();
        assert!(std::ptr::eq(x, removal_notice("X:").unwrap()));
        assert!(!std::ptr::eq(x, z));
        let masks = (x.dbcv_unitmask, z.dbcv_unitmask);
        assert_eq!(masks, (1 << 23, 1 << 25));
        assert!(removal_notice("?:").is_none());
        assert!(removal_notice("X:extra").is_none());
    }

    #[test]
    fn accepts_only_full_volume_and_unc_pairs() {
        let volume = r"\Device\Volume{01234567-89ab-cdef-0123-456789abcdef}";
        let target = format!(r"{volume}\TianyiCloud-alice\Personal");
        assert_eq!(
            shell_key(&target).as_deref(),
            Some("##TianyiCloud-alice#Personal")
        );
        assert!(shell_key(&format!(r"{target}\child")).is_none());
        assert!(shell_key(&format!(r"{volume}\TianyiBackup\Personal")).is_none());
    }

    #[test]
    fn only_default_cloud_shares_are_candidates() {
        assert!(cloud_key("##TianyiCloud#Personal"));
        assert!(cloud_key("##TianyiCloud-a_b-1#Family"));
        for key in [
            "##TianyiTest#Family",
            "##TianyiCloud-#Personal",
            "##TianyiCloud-a#other",
            "##TianyiCloud-a#Family#extra",
            r"##TianyiCloud-a\sub#Personal",
            "##server#Personal",
        ] {
            assert!(!cloud_key(key));
        }
        assert!(shell_key(r"\Device\HarddiskVolume1").is_none());
        assert!(shell_key(r"\Device\LanmanRedirector\TianyiCloud-a\Personal").is_none());
        assert!(shell_key(r"\Device\Volume{bad}\TianyiCloud-a\Personal").is_none());
    }
}
