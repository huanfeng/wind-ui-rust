//! Win32 全屏：换成 `WS_POPUP` 铺满所在显示器，再切一次还原样式与摆放。
//!
//! 保存的是进入前的 `GWL_STYLE` 与 `WINDOWPLACEMENT`（后者一并记住「此前是否最大化」
//! 与还原矩形），故退出后回到进入前的状态，而不是一律变成普通窗口。
//!
//! 登记表按 HWND 存，放线程局部而非 `WindowState`：`read_window_state` 要在任何时机
//! 同步读「是否全屏」（见 `query_main_window_state`），而 `WindowState` 的借用在分发期间
//! 可能被占着。**表只在函数内短借用，从不跨 OS 调用持有**——`SetWindowPos` 等会同步重入
//! `wnd_proc`，重入里又要读本表（`WM_SIZE` 推状态、`WM_NCCALCSIZE` 判全屏）。
//!
//! 进退时还经 `ITaskbarList2::MarkFullscreenWindow` **明确告诉任务栏**。只靠 shell 自己探测
//! 「有窗口铺满显示器」不可靠：进入时它会把任务栏降下去，退出时却要等某个触发（激活变化、
//! Z 序变化、系统级尺寸重估）才重新判断。Alt+Enter 退出时按着的 Alt 恰好带来一次
//! `WM_SIZE` 重估，Esc 退出没有，任务栏那一条就一直黑着，直到下一次 Z 序变化。

use std::cell::RefCell;
use std::collections::HashMap;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{ITaskbarList2, TaskbarList};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, GetWindowPlacement, IsZoomed, SetWindowLongPtrW, SetWindowPlacement,
    SetWindowPos, ShowWindow, GWL_STYLE, HWND_TOP, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SW_RESTORE, SW_SHOWMINIMIZED, SW_SHOWNORMAL, WINDOWPLACEMENT, WS_MAXIMIZE,
    WS_MINIMIZE, WS_OVERLAPPEDWINDOW, WS_POPUP,
};

#[derive(Clone, Copy)]
struct Saved {
    style: isize,
    placement: WINDOWPLACEMENT,
}

thread_local! {
    static SAVED: RefCell<HashMap<isize, Saved>> = RefCell::new(HashMap::new());
}

fn key(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

/// 窗口当前是否处于由本模块进入的全屏。
pub(super) fn is_fullscreen(hwnd: HWND) -> bool {
    SAVED.with(|m| m.borrow().contains_key(&key(hwnd)))
}

/// 窗口销毁时清掉登记，避免 HWND 被复用后读到旧状态。
pub(super) fn forget(hwnd: HWND) {
    SAVED.with(|m| {
        m.borrow_mut().remove(&key(hwnd));
    });
}

/// 全屏 / 退出全屏切换。**调用方须已释放 `WindowState` 借用**（OS 调用会重入 `wnd_proc`）。
pub(super) unsafe fn toggle(hwnd: HWND) {
    if is_fullscreen(hwnd) {
        exit(hwnd);
    } else {
        enter(hwnd);
    }
}

/// 退出全屏（未全屏则无操作）：`WindowOp::Restore` 用它。
pub(super) unsafe fn exit_if_fullscreen(hwnd: HWND) -> bool {
    if !is_fullscreen(hwnd) {
        return false;
    }
    exit(hwnd);
    true
}

/// 告诉任务栏本窗口进入 / 退出全屏。失败（COM 不可用、shell 未运行）只是退回 shell 的自行
/// 探测，不影响全屏本身，故静默忽略。
///
/// 每次现建实例而不缓存：全屏切换是低频操作，缓存一个 COM 对象要跟着线程生命周期管理，不值。
/// `MarkFullscreenWindow` 经消息通知 explorer，可能泵本线程消息——调用方与 `toggle` 同样须已
/// 释放 `WindowState` 借用。
unsafe fn mark_taskbar_fullscreen(hwnd: HWND, on: bool) {
    // UI 线程通常已由 TSF / OLE 初始化为 STA；重复初始化返回 S_FALSE，无害。
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let Ok(taskbar) =
        CoCreateInstance::<_, ITaskbarList2>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
    else {
        return;
    };
    if taskbar.HrInit().is_ok() {
        let _ = taskbar.MarkFullscreenWindow(hwnd, on);
    }
}

unsafe fn enter(hwnd: HWND) {
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(monitor, &mut info).as_bool() {
        return;
    }
    // 最大化 / 最小化位属于「当前状态」而非样式，由 placement 的 showCmd 负责还原。
    // `as isize`：32 位目标上 `GetWindowLongPtrW` 返回 i32，统一成 isize 存取。
    let style =
        GetWindowLongPtrW(hwnd, GWL_STYLE) as isize & !((WS_MAXIMIZE.0 | WS_MINIMIZE.0) as isize);
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    if GetWindowPlacement(hwnd, &mut placement).is_err() {
        return;
    }
    // 最小化中进入全屏没有意义：退出时回到普通态，而不是又缩回任务栏。
    if placement.showCmd == SW_SHOWMINIMIZED.0 as u32 {
        placement.showCmd = SW_SHOWNORMAL.0 as u32;
    }
    // 先登记再动窗口：下面的 OS 调用会同步重入 `WM_SIZE` / `WM_NCCALCSIZE`，它们要读到
    // 「已全屏」。
    SAVED.with(|m| {
        m.borrow_mut().insert(key(hwnd), Saved { style, placement });
    });
    // 最大化着直接换样式，窗口仍带最大化位，系统按最大化矩形（含边框外溢）摆放。
    // 先还原，再铺满显示器。
    if IsZoomed(hwnd).as_bool() {
        let _ = ShowWindow(hwnd, SW_RESTORE);
    }
    // 无边框窗口也保留着 `WS_OVERLAPPEDWINDOW` 里的位（非客户区靠 `WM_NCCALCSIZE` 消掉；
    // 不可缩放的另有 `WS_POPUP`，下面照样置上），同样走这条剥除。
    let fullscreen_style = (GetWindowLongPtrW(hwnd, GWL_STYLE) as isize
        & !(WS_OVERLAPPEDWINDOW.0 as isize))
        | WS_POPUP.0 as isize;
    SetWindowLongPtrW(hwnd, GWL_STYLE, fullscreen_style as _);
    let r = info.rcMonitor;
    let _ = SetWindowPos(
        hwnd,
        Some(HWND_TOP),
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top,
        SWP_FRAMECHANGED,
    );
    mark_taskbar_fullscreen(hwnd, true);
}

unsafe fn exit(hwnd: HWND) {
    let Some(saved) = SAVED.with(|m| m.borrow_mut().remove(&key(hwnd))) else {
        return;
    };
    SetWindowLongPtrW(hwnd, GWL_STYLE, saved.style as _);
    // 样式变了须通知系统重算非客户区；`SetWindowPlacement` 随后按保存的 showCmd
    // 还原（最大化过的重新最大化，否则回到还原矩形）。
    let _ = SetWindowPos(
        hwnd,
        None,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
    );
    let _ = SetWindowPlacement(hwnd, &saved.placement);
    mark_taskbar_fullscreen(hwnd, false);
}
