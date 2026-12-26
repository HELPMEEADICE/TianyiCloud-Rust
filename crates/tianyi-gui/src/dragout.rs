//! 拖出下载：将云端文件作为真实文件拖拽到资源管理器/桌面
//!
//! 实现方式：先把云端文件下载到本地临时目录，再用 COM `DoDragDrop` 启动一次
//! 以 `CF_HDROP`（HGLOBAL）为数据格式的系统拖拽。拖放目标（资源管理器等）
//! 从临时文件执行复制，拖拽结束由系统回调通知，之后清理临时文件。

use windows::core::implement;
use windows::Win32::Foundation::{
    GlobalFree, BOOL, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, E_POINTER,
};
use windows::Win32::System::Com::{
    IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, FORMATETC,
    STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows::Win32::System::Ole::{
    DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize, OleUninitialize, DROPEFFECT,
    DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Shell::DROPFILES;

/// 拖拽源数据对象：只提供 CF_HDROP 格式
#[implement(IDataObject)]
struct DropSourceData {
    /// 格式：CF_HDROP / TYMED_HGLOBAL / DVASPECT_CONTENT
    cf: u16,
    /// DROPFILES + 各路径（宽字符，双 NUL 结尾）
    hdrop_bytes: Vec<u8>,
}

impl DropSourceData {
    fn build_dropfiles(paths: &[std::path::PathBuf]) -> Vec<u8> {
        use std::os::windows::ffi::OsStrExt;

        let mut out = Vec::new();
        // DROPFILES 由偏移、POINT 的两个坐标、fNC、fWide 五个 32 位字段组成。
        const _: () = assert!(std::mem::size_of::<DROPFILES>() == 20);
        for field in [20u32, 0, 0, 0, 1] {
            out.extend_from_slice(&field.to_le_bytes());
        }
        for p in paths {
            let wide = p.as_os_str().encode_wide().chain(std::iter::once(0));
            for u in wide {
                out.extend_from_slice(&u.to_le_bytes());
            }
        }
        out.extend_from_slice(&0u16.to_le_bytes()); // 结尾双 NUL
        out
    }
}

impl IDataObject_Impl for DropSourceData_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows_core::Result<STGMEDIUM> {
        self.QueryGetData(pformatetcin).ok()?;
        // SAFETY: 分配与源切片等长且不重叠的 HGLOBAL，锁住后才写入。失败时释放，
        // 成功时只解锁，STGMEDIUM 接收方通过 ReleaseStgMedium 释放这份副本。
        unsafe {
            let hglobal = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, self.hdrop_bytes.len())?;
            let dst = GlobalLock(hglobal);
            if dst.is_null() {
                let err = windows::core::Error::from_win32();
                let _ = GlobalFree(hglobal);
                return Err(err);
            }
            std::ptr::copy_nonoverlapping(
                self.hdrop_bytes.as_ptr(),
                dst as *mut u8,
                self.hdrop_bytes.len(),
            );
            let _ = GlobalUnlock(hglobal);
            let medium = STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hglobal },
                ..Default::default()
            };
            Ok(medium)
        }
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows_core::Result<()> {
        Err(windows::core::Error::from_win32())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> windows_core::HRESULT {
        // SAFETY: COM 调用方在回调期间提供对齐且可读的 FORMATETC，空指针单独拒绝。
        let Some(fmt) = (unsafe { pformatetc.as_ref() }) else {
            return E_POINTER;
        };
        if fmt.cfFormat == self.cf && fmt.tymed & TYMED_HGLOBAL.0 as u32 != 0 {
            windows::core::HRESULT(0)
        } else {
            windows::core::HRESULT(0x80040064u32 as i32) // DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> windows_core::HRESULT {
        if pformatetcout.is_null() {
            return E_POINTER;
        }
        // SAFETY: 非空 COM 输出指针对齐且可写，不能读取原有未初始化内容。
        unsafe { pformatetcout.write(FORMATETC::default()) };
        windows::core::HRESULT(0x00040100) // DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> windows_core::Result<()> {
        Err(windows::core::Error::from_win32())
    }

    fn EnumFormatEtc(&self, _dwdirection: u32) -> windows_core::Result<IEnumFORMATETC> {
        Err(windows::core::Error::from_win32())
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Option<&IAdviseSink>,
    ) -> windows_core::Result<u32> {
        Err(windows::core::Error::from_win32())
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows_core::Result<()> {
        Err(windows::core::Error::from_win32())
    }

    fn EnumDAdvise(&self) -> windows_core::Result<IEnumSTATDATA> {
        Err(windows::core::Error::from_win32())
    }
}

/// 拖拽源：按下左键拖动，Esc 取消
#[implement(IDropSource)]
struct DropSource;

impl IDropSource_Impl for DropSource_Impl {
    fn QueryContinueDrag(
        &self,
        fescapepressed: BOOL,
        grfkeystate: MODIFIERKEYS_FLAGS,
    ) -> windows_core::HRESULT {
        if fescapepressed.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        // 左键仍按住 → 继续
        if grfkeystate.0 & MK_LBUTTON.0 != 0 {
            windows::core::HRESULT(0) // S_OK
        } else {
            DRAGDROP_S_DROP
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> windows_core::HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// 启动一次系统拖拽。`paths` 为已下载到本地的临时文件路径。
/// 阻塞直到拖拽结束，返回是否发生了实际复制。
pub fn do_drag_drop(paths: &[std::path::PathBuf]) -> windows::core::Result<bool> {
    if paths.is_empty() {
        return Ok(false);
    }
    // 下载可能耗时，若用户已松开左键则不要弹出拖拽
    if !left_button_down() {
        return Ok(false);
    }
    let cf = 15u16; // CF_HDROP
    let data = DropSourceData {
        cf,
        hdrop_bytes: DropSourceData::build_dropfiles(paths),
    };
    let data_obj: IDataObject = data.into();
    let source: IDropSource = DropSource.into();

    let mut effect = DROPEFFECT_NONE;
    // 拖拽需要 STA + OLE 已初始化。winit 事件循环所在线程(UI 线程)已初始化 COM，
    // 这里确保即使在工作线程上也能运行 DoDragDrop。
    // SAFETY: 保留参数为 NULL，成功（含已初始化）后在同一线程配对反初始化。
    unsafe { OleInitialize(None) }?;
    // SAFETY: 两个 COM 对象和可写 effect 在同步拖放期间均存活。
    let result = unsafe {
        DoDragDrop(
            &data_obj,
            &source,
            DROPEFFECT_COPY | DROPEFFECT_MOVE,
            &mut effect,
        )
    };
    // SAFETY: 与上面的成功初始化恰好配对一次。
    unsafe { OleUninitialize() };
    result.ok()?;
    if result == DRAGDROP_S_DROP && effect != DROPEFFECT_NONE {
        Ok(true)
    } else {
        // 取消或出错
        Ok(false)
    }
}

/// 下载完成后清理临时文件（最佳努力）
pub fn cleanup_temp_paths(paths: &[std::path::PathBuf]) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

/// 查询左键当前是否仍处于按下状态
pub fn left_button_down() -> bool {
    const VK_LBUTTON: i32 = 0x01;
    // SAFETY: 输入为合法虚拟键值，不传入或保留指针。
    (unsafe { GetAsyncKeyState(VK_LBUTTON) as u16 & 0x8000u16 }) != 0
}

#[test]
fn dropfiles_has_a_wide_header_and_exactly_one_list_terminator() {
    let data = DropSourceData::build_dropfiles(&["甲".into(), "B".into()]);
    assert_eq!(&data[..4], &20u32.to_le_bytes());
    assert_eq!(&data[4..16], &[0u8; 12]);
    assert_eq!(&data[16..20], &1u32.to_le_bytes());
    let wide: Vec<_> = "甲\0B\0\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert_eq!(&data[20..], &wide);
}
