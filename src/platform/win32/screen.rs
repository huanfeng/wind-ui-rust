//! 显示器枚举与窗口外框查询（`event::monitors` / `event::window_rect` 的 Windows 落地）。
//!
//! 坐标即 Win32 屏幕坐标：物理像素，原点在主屏左上，副屏在左 / 上时为负。

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsWindow, MONITORINFOF_PRIMARY};

use crate::event::{Monitor, WindowTarget};
use crate::geometry::Rect;

fn to_rect(r: RECT) -> Rect {
    Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top)
}

/// 见 [`crate::event::monitors`]。
pub(crate) fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn collect(
        m: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> windows_core::BOOL {
        // SAFETY: `data` 是下面 `EnumDisplayMonitors` 调用期间存活的 `&mut Vec<Monitor>`。
        let out = unsafe { &mut *(data.0 as *mut Vec<Monitor>) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
            let (mut dx, mut dy) = (96u32, 96u32);
            // 拿不到（极旧系统）就按 96 DPI 报。
            let _ = unsafe { GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
            out.push(Monitor {
                bounds: to_rect(info.rcMonitor),
                work_area: to_rect(info.rcWork),
                scale: dx as f32 / 96.0,
                primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        true.into()
    }
    let mut out: Vec<Monitor> = Vec::new();
    // SAFETY: 回调只在本调用内同步执行，`out` 全程存活。
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut out as *mut Vec<Monitor> as isize),
        );
    }
    out
}

/// 见 [`crate::event::window_rect`]。
pub(crate) fn window_rect(target: &WindowTarget) -> Option<Rect> {
    // SAFETY: 只读查询；句柄先经 `IsWindow` 校验（主窗关掉后 `MAIN_HWND` 已清零，此处再兜一层）。
    unsafe {
        let hwnd: HWND = match target {
            WindowTarget::Main => {
                let h = super::MAIN_HWND.with(|c| c.get());
                (h != 0).then_some(HWND(h as *mut _))?
            }
            WindowTarget::Single(key) => super::find_single_window(key)?,
        };
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        Some(to_rect(r))
    }
}
