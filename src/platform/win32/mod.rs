//! Win32 窗口、消息循环与 GDI 呈现。
//!
//! 渲染全在 CPU：单份 tiny-skia `Pixmap`（RGBA 预乘、跨帧持久）作绘制目标；呈现时
//! 「拷贝 + R/B 交换」进一块 BGRA 上传缓冲，再 `SetDIBitsToDevice` 拷屏。不在 pixmap 上
//! 原地交换，是因为宿主的局部重绘要靠它保存上一帧画面。空闲时阻塞在 `GetMessageW`，零 CPU。

mod accessibility;
pub mod clipboard;
#[cfg(feature = "d2d")]
pub(super) mod d2d;
pub mod dragdrop;
pub(crate) mod file_icon;
mod fullscreen;
pub mod hotkey;
pub(crate) mod screen;
pub mod tray;
mod tsf;

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::size_of;
use std::path::PathBuf;

use tiny_skia::Pixmap;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_BORDER_COLOR,
    DWMWA_COLOR_NONE, DWMWA_VISIBLE_FRAME_BORDER_THICKNESS, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWCP_ROUNDSMALL,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetDC, GetDeviceCaps, GetMonitorInfoW, InvalidateRect, MonitorFromPoint,
    MonitorFromWindow, ReleaseDC, ScreenToClient, SetDIBitsToDevice, UpdateWindow, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DEFAULT_CHARSET, DIB_RGB_COLORS, LOGFONTW, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT, VREFRESH,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::UiaReturnRawElementProvider;
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi,
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::Ime::{
    ImmAssociateContextEx, ImmGetCompositionStringW, ImmGetContext, ImmNotifyIME,
    ImmReleaseContext, ImmSetCandidateWindow, ImmSetCompositionFontW, ImmSetCompositionWindow,
    ATTR_TARGET_CONVERTED, ATTR_TARGET_NOTCONVERTED, CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_EXCLUDE,
    CFS_POINT, COMPOSITIONFORM, CPS_CANCEL, CPS_COMPLETE, GCS_COMPATTR, GCS_COMPCLAUSE,
    GCS_COMPSTR, GCS_CURSORPOS, GCS_RESULTCLAUSE, GCS_RESULTREADCLAUSE, GCS_RESULTREADSTR,
    GCS_RESULTSTR, HIMC, IACE_DEFAULT, IME_COMPOSITION_STRING, ISC_SHOWUICOMPOSITIONWINDOW,
    NI_COMPOSITIONSTR, NOTIFY_IME_INDEX,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetDoubleClickTime, GetKeyState, ReleaseCapture, SetActiveWindow, SetCapture,
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VIRTUAL_KEY, VK_ADD, VK_APPS, VK_BACK, VK_CONTROL,
    VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F12, VK_HOME, VK_INSERT, VK_LEFT,
    VK_LWIN, VK_MENU, VK_MULTIPLY, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT,
    VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
};
use windows::Win32::UI::Input::Touch::{
    CloseTouchInputHandle, GetTouchInputInfo, RegisterTouchWindow, HTOUCHINPUT,
    REGISTER_TOUCH_WINDOW_FLAGS, TOUCHEVENTF_DOWN, TOUCHEVENTF_MOVE, TOUCHEVENTF_UP, TOUCHINPUT,
};
use windows::Win32::UI::Shell::{
    DragAcceptFiles, DragFinish, DragQueryFileW, DragQueryPoint, ShellExecuteW, HDROP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetCaretBlinkTime, GetClientRect, GetCursorPos, GetMessageExtraInfo, GetMessageTime,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, KillTimer, LoadCursorW, LoadIconW, MsgWaitForMultipleObjectsEx,
    PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassExW, ReplyMessage, SetCursor,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, CREATESTRUCTW, CW_USEDEFAULT, GWLP_USERDATA,
    GWL_EXSTYLE, GWL_STYLE, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT,
    HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HWND_MESSAGE, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW,
    IDC_HAND, IDC_IBEAM, IDC_SIZEALL, IDC_SIZENS, IDC_SIZEWE, MINMAXINFO, MSG, MSGFLT_ALLOW,
    MWMO_INPUTAVAILABLE, NCCALCSIZE_PARAMS, PM_REMOVE, QS_ALLINPUT, SIZE_MINIMIZED, SM_CXDOUBLECLK,
    SM_CXFRAME, SM_CXPADDEDBORDER, SM_CXSCREEN, SM_CYDOUBLECLK, SM_CYFRAME, SM_CYSCREEN,
    SPI_GETCLIENTAREAANIMATION, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE,
    SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WA_INACTIVE, WINDOWPOS, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_COPYDATA,
    WM_DESTROY, WM_DPICHANGED, WM_DROPFILES, WM_DWMCOLORIZATIONCOLORCHANGED, WM_ENTERSIZEMOVE,
    WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_HOTKEY, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
    WM_IME_SETCONTEXT, WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE,
    WM_NCCREATE, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_NCMBUTTONDOWN, WM_NCMOUSEMOVE,
    WM_NCRBUTTONDOWN, WM_NCRBUTTONUP, WM_PAINT, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SETCURSOR, WM_SETICON, WM_SETTINGCHANGE, WM_SHOWWINDOW, WM_SIZE, WM_SIZING, WM_SYSCHAR,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_TOUCH, WM_WINDOWPOSCHANGED, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_POPUP,
    WS_THICKFRAME,
};
// 窗口图标（`App::icon`）：HICON 由 tray 那份 RGBA 转换复用，销毁归 WindowState::drop。
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, SendMessageW, WindowFromPoint, HICON, ICON_BIG, ICON_SMALL, SM_CXICON, SM_CXSMICON,
};
// 只用于 d2d 后端选择（RDP 远程会话下强制软渲染），随该 feature 一起门控。
#[cfg(feature = "d2d")]
use windows::Win32::UI::WindowsAndMessaging::SM_REMOTESESSION;

use super::{to_skia_color, ActiveRenderer, AppHandler, NewWindow, Renderer, WindowConfig};
use crate::event::{CursorShape, Key, KeyEvent, MouseButton, PointerEvent, PointerKind, WindowOp};
use crate::geometry::{Color, Point, Rect, Size};
use crate::spec::Axis;

thread_local! {
    /// wnd_proc 入口处写入当前 HWND；PickDialog::pick_* 读取以注入父窗口。
    static ACTIVE_HWND: Cell<isize> = const { Cell::new(0) };
    /// 本线程上仍存活的 windui 窗口，见 [`LiveWindows`]。
    static LIVE_WINDOWS: RefCell<LiveWindows> = const { RefCell::new(LiveWindows::new()) };
}

/// 供 platform::inject_parent 读取当前活跃窗口句柄（单线程，消息循环内保证有效）。
pub(super) fn active_hwnd() -> isize {
    ACTIVE_HWND.with(|h| h.get())
}

/// 本线程上仍存活的 windui 窗口登记表：消息循环据此决定驱动谁的帧、以及何时该退出。
///
/// 存 `isize` 而非 `HWND` 有两个理由：`HWND` 不是 `Send` 也进不了 `const` 初始化，
/// 更要紧的是登记表的增删与退出判定因此**不依赖真实窗口**，可以直接单测——这套逻辑
/// 的错法（少注销一个就永不退出、多注销一个就提前杀掉整个应用）都不是编译期能拦下的。
struct LiveWindows {
    wins: Vec<LiveWindow>,
}

/// 登记表里的一条。
struct LiveWindow {
    id: isize,
    /// 单例键（`Window::single`）。`None` = 普通窗口，永不参与去重。
    single: Option<String>,
}

impl LiveWindows {
    const fn new() -> Self {
        Self { wins: Vec::new() }
    }

    /// 登记一个新窗口。重复登记同一句柄是调用方的错，debug 下拦下。
    fn add(&mut self, id: isize, single: Option<String>) {
        debug_assert!(
            !self.wins.iter().any(|w| w.id == id),
            "窗口重复登记: {id:#x}"
        );
        self.wins.push(LiveWindow { id, single });
    }

    /// 注销一个窗口，返回**注销后登记表是否已空**（即这是不是最后一个窗口）。
    ///
    /// 注销一个从未登记过的句柄返回 `false`：那说明有条销毁路径没走过登记，此时若按
    /// "空了"处理就会在还有窗口活着时退出整个应用。debug 下拦下以便定位。
    fn remove(&mut self, id: isize) -> bool {
        let before = self.wins.len();
        self.wins.retain(|w| w.id != id);
        debug_assert!(before != self.wins.len(), "注销未登记的窗口: {id:#x}");
        before != self.wins.len() && self.wins.is_empty()
    }

    fn ids(&self) -> Vec<isize> {
        self.wins.iter().map(|w| w.id).collect()
    }

    #[cfg(feature = "d2d")]
    fn is_empty(&self) -> bool {
        self.wins.is_empty()
    }

    /// 找出带指定单例键的窗口（`Window::single`）。
    ///
    /// 键随窗口注销一并消失，故找到的那个必然还活着——单例判定不需要额外的存活校验，
    /// 也不会因为某条关闭路径绕过了应用层而留下一个"占着键的鬼窗口"。
    fn find_single(&self, key: &str) -> Option<isize> {
        self.wins
            .iter()
            .find(|w| w.single.as_deref() == Some(key))
            .map(|w| w.id)
    }
}

/// 登记一个已创建的窗口。
unsafe fn register_window(hwnd: HWND, single: Option<String>) {
    LIVE_WINDOWS.with(|w| w.borrow_mut().add(hwnd.0 as isize, single));
}

/// 查找带指定单例键的既有窗口。
unsafe fn find_single_window(key: &str) -> Option<HWND> {
    LIVE_WINDOWS
        .with(|w| w.borrow().find_single(key))
        .map(|v| HWND(v as *mut _))
}

/// 带这个单例键的窗口当前是否开着（[`crate::event::window_open`] 的落地）。
///
/// 读的是窗口登记表而非 `state_from` 那份裸指针状态，故**任何时机都可调**，包括热键
/// 回调正被派发、平台层持有某个 `WindowState` 借用的时候——两者不是同一份数据
/// （同 `open_pending_windows` 里那条注释）。
pub(crate) fn single_window_open(key: &str) -> bool {
    LIVE_WINDOWS.with(|w| w.borrow().find_single(key).is_some())
}

/// 见 [`crate::platform::release_shared_device_if_idle`]。
#[cfg(feature = "d2d")]
pub(crate) fn release_shared_device_if_idle() -> bool {
    if !LIVE_WINDOWS.with(|w| w.borrow().is_empty()) {
        return false;
    }
    d2d::release_shared_device()
}

/// 落地 `event::request_window_op` 排的操作。**调用方须已释放所有借用**（`ShowWindow` /
/// `SetWindowPos` 会重入，铁律 6）。目标不存在（主窗已关、单例键无窗口）时跳过。
unsafe fn run_targeted_ops() {
    for (target, op) in crate::event::take_targeted_ops() {
        let hwnd = match &target {
            crate::event::WindowTarget::Main => {
                let h = MAIN_HWND.with(|c| c.get());
                (h != 0).then_some(HWND(h as *mut _))
            }
            crate::event::WindowTarget::Single(key) => find_single_window(key),
        };
        if let Some(hwnd) = hwnd.filter(|h| IsWindow(Some(*h)).as_bool()) {
            run_window_op(hwnd, Some(op));
        }
    }
}

/// 关掉带这个单例键的窗口（托盘 / 热键回调的 `close_window` 意图）。
///
/// **投递 `WM_CLOSE` 而不是直接 `DestroyWindow`**：前者走的是窗口自己的关闭决策链
/// （`Window::on_close_request` 会被问到），与用户点关闭按钮同义；后者绕过一切拦截，
/// 那是「退出应用」才该有的强度（见 `quit_app`）。
///
/// 用 `PostMessageW` 而非 `SendMessageW`：本函数的调用点在意图落地段，同步送进去会当场
/// 重入窗口过程（铁律 6），而投递让关闭发生在消息循环的下一轮、所有借用都已释放之后。
///
/// 投递也正是「同一个键既关又开」不成立的根源，故那个错法在这里当场报出来：本次关窗
/// 要等下一轮才生效，而紧随其后的开窗是**即时**的，那一刻旧窗口仍在 `LIVE_WINDOWS` 里，
/// 于是 `Window::single` 的去重命中、开窗退化成「激活那个正在关闭的窗口」，随后它被关掉
/// ——用户看到的是「按了一下，窗口没了」，现场没有任何东西指向起因。
///
/// 检查放在这里而不是某一条路径上，是为了**两条路都覆盖**：热键的关窗请求走旁路队列由
/// `apply_app_effects` 落地，托盘的则按声明顺序在 `run_tray_actions` 里落地，只有它们的
/// 共同落点才拦得住两边。
unsafe fn close_single_window(key: &str) {
    if crate::event::key_collides(key, &crate::event::pending_window_singles()) {
        eprintln!(
            "[windui] 同一个回调里对单例键 {key} 既 close_window 又 open_window：关窗是投递、\
             开窗是即时，本次开窗会命中那个尚未关掉的窗口而退化成激活它，随后它被关掉——\
             净结果是一个窗口都没有。请分两次回调，或改用不同的键。"
        );
    }
    if let Some(hwnd) = find_single_window(key) {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// 注销一个已销毁的窗口，返回它是否是最后一个（调用方据此 `PostQuitMessage`）。
unsafe fn unregister_window(hwnd: HWND) -> bool {
    LIVE_WINDOWS.with(|w| w.borrow_mut().remove(hwnd.0 as isize))
}

/// 当前仍存活的窗口句柄快照。
///
/// 返回**拷贝**而非借用：调用方拿着它去 `InvalidateRect`/`UpdateWindow`，那会同步派发
/// `WM_PAINT` 回到 `wnd_proc`，窗口可能就此被销毁并回头注销自己。持着 `RefCell` 的借用
/// 走进这一步就是运行期 panic。
unsafe fn live_windows() -> Vec<HWND> {
    LIVE_WINDOWS.with(|w| {
        w.borrow()
            .ids()
            .into_iter()
            .map(|v| HWND(v as *mut _))
            .collect()
    })
}

// ── App 级消息宿主 ──────────────────────────────────────────────────────────

/// 托盘、全局热键、跨线程唤醒的宿主状态。指针挂在 message-only 窗口的
/// `GWLP_USERDATA` 上（同 [`WindowState`] 的形状）。
///
/// 这三样都是**应用**的资源而非某个窗口的：托盘图标代表整个程序、全局热键在所有窗口
/// 之外生效、后台线程唤醒的是"这个应用"。此前它们挂在唯一那个窗口上，于是"窗口"与
/// "应用"两个生命周期被迫重合——多窗口下就变成了「关掉哪个窗口托盘图标才消失」这种
/// 没有正确答案的问题。移到独立的 message-only 窗口后，它们活到消息循环结束为止。
struct AppHost {
    /// 系统托盘状态（None=无托盘）。drop 时自动清理图标。
    tray: Option<tray::TrayState>,
    /// 全局热键状态（None=无热键）。drop 时自动注销。
    hotkeys: Option<hotkey::HotkeyState>,
    /// 托盘点击、热键触发所指向的窗口——主窗口，即 `App::run` 建的那个。
    ///
    /// 「唤出窗口」「最小化到托盘」说的都是它；子窗（设置页之类）不是这些操作的对象。
    ///
    /// 常驻模式（`App::run_resident`）下为 `None`：那时压根没有主窗，显隐意图无处可施
    /// （用 `TrayCtx::open_window` 按需建窗才是那个模式下的唤起方式）。做成 `Option`
    /// 而不是拿空句柄糊弄，是要让每个使用点都被编译器逼着回答"没有主窗时该怎样"。
    main: Option<HWND>,
    /// 主窗当初选定的渲染后端。子窗沿用它——应用层构造子窗配置时不知道这件事，
    /// 而"主窗跑 GPU、子窗悄悄退回软件"是没人想要的结果。
    renderer: Renderer,
}

const APP_HOST_CLASS: PCWSTR = w!("WindUiAppHostClass");

thread_local! {
    /// App 级消息宿主窗口句柄（0=未创建）。
    static APP_HOST_HWND: Cell<isize> = const { Cell::new(0) };
    /// 主窗句柄（0=无）。独立于 `AppHost::main` 登记：`main_window_state()` 在热键 /
    /// interval / 托盘回调里被调用时，`app_host()` 的 `&mut AppHost` 借用可能正活着
    /// （WM_HOTKEY 臂在借用内跑用户回调），再走 `app_host()` 就是两个活 `&mut`——
    /// 实践无害、按 Stacked Borrows 属技术性 UB。thread_local 的 `Cell<isize>` 只做
    /// Copy 读写，无借用可言。跨线程自然为 0（每线程独立）→ 查询返回 `None`，与文档
    /// 口径一致。主窗销毁后清 0（见主窗 `WM_DESTROY`），悬空句柄上再兜一层 `IsWindow`。
    static MAIN_HWND: Cell<isize> = const { Cell::new(0) };
    /// 常驻（零窗口）模式：窗口全部销毁后**不**结束消息循环。见 `WindowConfig::resident`。
    ///
    /// 与 `AppHost::main.is_none()` 是两件事，故单独一位：主窗有没有是"启动时建没建"，
    /// 而这一位问的是"窗口空了要不要退出"。放 thread_local 而不是 `AppHost` 里，是因为
    /// 读它的地方（`WM_DESTROY`）正处在最不该多借一次宿主状态的时刻。
    static RESIDENT: Cell<bool> = const { Cell::new(false) };
    /// 组合中按下鼠标的处理策略（`WindowConfig::ime_interrupt`）。应用级，`run` 时从主窗配置取一次，
    /// 子窗沿用——子窗配置里的这一项是应用层填的默认值，不读。
    static IME_INTERRUPT: Cell<crate::platform::ImeInterrupt> =
        const { Cell::new(crate::platform::ImeInterrupt::Commit) };
    /// 组合串由框架内联绘制（`WindowConfig::ime_inline`）。应用级，取法同 `IME_INTERRUPT`。
    static IME_INLINE: Cell<bool> = const { Cell::new(false) };
}

/// 最后一个窗口销毁后是否该结束消息循环。
///
/// 单独成函数是为了能直接单测：两种错法都不会在编译期暴露，而在真机上一个表现为
/// "关掉窗口进程还赖着"、另一个表现为"常驻服务开了个窗口，关掉它整个托盘就没了"。
fn should_quit_on_last_window(resident: bool, was_last: bool) -> bool {
    was_last && !resident
}

/// App 级消息宿主的窗口句柄。托盘/热键注册与跨线程唤醒都投向它。
fn app_host_hwnd() -> HWND {
    HWND(APP_HOST_HWND.with(|h| h.get()) as *mut _)
}

/// 取 App 级宿主状态的可变引用。
///
/// 与 [`state_from`] 同样的重入约束：返回的借用必须在任何可能重入 `wnd_proc` 的 OS
/// 调用之前结束（铁律 6）。
unsafe fn app_host() -> Option<&'static mut AppHost> {
    let hwnd = app_host_hwnd();
    if hwnd.0.is_null() {
        return None;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppHost;
    if ptr.is_null() {
        None
    } else {
        Some(&mut *ptr)
    }
}

/// 建 App 级消息宿主：一个不可见窗口，承载托盘/热键/唤醒。
///
/// 它**不进** [`LiveWindows`]：那张表回答的是"还有没有可见窗口"，而本窗口从不显示，
/// 把它算进去应用就永远退不掉了。
///
/// **有主窗时是 message-only，常驻模式下是隐藏的顶层工具窗**。差别只为一件事：
/// `TrackPopupMenu` 前必须 `SetForegroundWindow`（否则菜单点别处不消失），而
/// `HWND_MESSAGE` 下的窗口不参与前台激活，那一步注定失败。有主窗时菜单挂在主窗名下，
/// 没有主窗就只剩本窗口可挂——于是它必须是个能被前置的顶层窗口。
/// `WS_EX_TOOLWINDOW` + 从不 `ShowWindow` 保证它不进任务栏、不进 Alt-Tab，
/// 也不分配任何后备缓冲（不走 `WindowState`，没有 pixmap）。
unsafe fn create_app_host(hinst: HINSTANCE, main: Option<HWND>, renderer: Renderer) {
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(app_host_proc),
        hInstance: hinst,
        lpszClassName: APP_HOST_CLASS,
        ..Default::default()
    };
    RegisterClassExW(&wc);
    let host = Box::new(AppHost {
        tray: None,
        hotkeys: None,
        main,
        renderer,
    });
    let host_ptr = Box::into_raw(host);
    let (ex_style, style, parent) = match main {
        Some(_) => (
            WINDOW_EX_STYLE::default(),
            WINDOW_STYLE::default(),
            Some(HWND_MESSAGE),
        ),
        None => (WS_EX_TOOLWINDOW, WS_POPUP, None),
    };
    match CreateWindowExW(
        ex_style,
        APP_HOST_CLASS,
        PCWSTR::null(),
        style,
        0,
        0,
        0,
        0,
        parent,
        None,
        Some(hinst),
        Some(host_ptr as *const c_void),
    ) {
        Ok(h) => {
            // 本窗口若是顶层窗，它就是 shell 重启广播的落点；提权运行时要显式放行，
            // 否则 UIPI 拦掉（理由同主窗那处）。message-only 形态下这句无害——那种
            // 窗口本就收不到广播，靠的是主窗转发。
            let taskbar_created = tray::taskbar_created_msg();
            if taskbar_created != 0 {
                allow_taskbar_created(h, taskbar_created);
            }
            APP_HOST_HWND.with(|c| c.set(h.0 as isize));
            // 主窗句柄独立登记（见 MAIN_HWND 文档）。
            MAIN_HWND.with(|c| c.set(main.map(|h| h.0 as isize).unwrap_or(0)));
        }
        Err(e) => {
            // 建不起来就回收状态：没有宿主窗口，托盘与热键随后都不会安装（见
            // `run_windowed`），应用退化成"只有窗口"仍可正常跑。
            drop(Box::from_raw(host_ptr));
            eprintln!("[windui] App 级消息宿主创建失败，托盘/全局热键将不可用: {e:?}");
        }
    }
}

/// 销毁 App 级消息宿主（消息循环退出后调用），触发托盘图标清理与热键注销。
unsafe fn destroy_app_host() {
    let hwnd = app_host_hwnd();
    if !hwnd.0.is_null() {
        let _ = DestroyWindow(hwnd);
        APP_HOST_HWND.with(|c| c.set(0));
    }
}

/// App 级消息宿主的窗口过程：托盘回调、全局热键、跨线程唤醒。
///
/// 都不碰 `handler`——托盘与热键的回调只需各自的 `TrayState`/`HotkeyState`，产出的是
/// [`WindowOp`] 意图，由 `main` 窗口执行；唤醒则只是让各窗口出一帧。
unsafe extern "system" fn app_host_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if !cs.is_null() {
                // `as _` 而非 `as isize`：32 位目标上 windows crate 把它映射成
                // `SetWindowLongW`（收 i32），让目标自己的签名定整数宽度（#17）。
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as _);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 跨线程唤醒：让**所有**窗口出一帧。
        //
        // 广播而非只叫主窗口：`App::channel` 的 pump 挂在各自宿主上，消息落到哪个窗口
        // 的状态里，只有那个宿主自己知道。多叫醒几个窗口的代价是几次被脏区挡掉的重绘，
        // 漏叫一个的代价是那条通道的数据永远不上屏。
        WM_APP_WAKE => {
            let windows = live_windows();
            // 判据是「有没有窗口**出得了帧**」，不是「有没有窗口」：通道由持消费权的宿主
            // 在帧里排空，而下面那个 `InvalidateRect` 投给隐藏或最小化的窗口根本不产生
            // `WM_PAINT`（与 `run_message_loop` 的 `pending` 过滤同一条理由）。实测：常驻
            // 服务开出窗口后最小化，`TICK` 照跑而 `CHANNEL` 8 秒一条不来。
            //
            // 只对常驻模式放开这条后备，是为了不动普通应用的既有语义：普通应用最小化唯一
            // 窗口时通道同样停摆，但那是**暂停**——还原后由宿主完整排空，`on_message` 里的
            // toast / 焦点都还在。改成走应用级路径反而会把那些副作用悄悄吃掉。常驻服务则
            // 相反：它的窗口本就是临时的，"等用户还原"可能永远等不到。
            let frameable = windows
                .iter()
                .any(|&h| IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool());
            if !frameable && RESIDENT.with(|r| r.get()) {
                let repaint = crate::app::drain_app_channels();
                // 回调里可能 `ctx.open_window`、改托盘提示、启停热键——常驻服务
                // "后台任务完成后弹出结果窗口 / 更新托盘提示"正是这条路。
                apply_app_effects(repaint);
            }
            // 正在连续动画的窗口不推：帧循环会在一个刷新间隔内给它出帧（通道随那一帧
            // 排空），而且只失效宿主算出的脏区。这里再推一次整窗失效，`WM_PAINT` 不受帧
            // 配速约束——后台线程高频 `send`（每条一次唤醒）时，它会把窗口推到远超刷新率的
            // 整窗重画，帧越便宜画得越多。
            //
            // 只认**连续**动画（`next_frame_delay_ms() == 0`）：定时动画（闪烁光标）的下一帧
            // 可能在几百毫秒后，不推的话通道里的消息要跟着等到那一刻才显示。
            //
            // 先收集再失效：`state_from` 的借用不跨进 OS 调用（铁律 6）。
            let to_wake: Vec<HWND> = windows
                .into_iter()
                .filter(|&h| {
                    let frame_loop_serves = IsWindowVisible(h).as_bool()
                        && !IsIconic(h).as_bool()
                        && state_from(h)
                            .map(|s| {
                                s.handler.wants_animation() && s.handler.next_frame_delay_ms() == 0
                            })
                            .unwrap_or(false);
                    !frame_loop_serves
                })
                .collect();
            for h in to_wake {
                let _ = InvalidateRect(Some(h), None, false);
            }
            LRESULT(0)
        }
        // 系统设置变更。**只认主题那一项**，理由同 `wnd_proc` 里的同名臂。
        //
        // 这条臂只在**常驻模式**下成立：那时本窗口是顶层工具窗，是这条广播唯一到得了
        // 的窗口，而应用级的 `on_system_theme_changed` 也正存在 `AppServices` 里
        // （见 `App::launch`）。有主窗时本窗口是 message-only 收不到广播，回调也不在
        // 这里——两边都不会重复触发。
        //
        // **不能像 `wnd_proc` 那样 `state_from(hwnd)`**：本窗口的 `GWLP_USERDATA` 挂的是
        // `*mut AppHost`，按 `*mut WindowState` 解引用是类型混淆。此前那条臂就写在这里、
        // 正是这么写的，只因 message-only 窗口收不到广播才一直没被执行到。
        WM_SETTINGCHANGE => {
            let is_theme = lparam.0 != 0 && {
                let name = windows::core::PCWSTR(lparam.0 as *const u16);
                name.to_string().is_ok_and(|s| s == "ImmersiveColorSet")
            };
            if is_theme {
                let dark = system_prefers_dark();
                // 回调多半在里面 `theme.set(..)`，而主题句柄是全窗共享的：已开的窗口
                // 只需各刷一帧就会用新主题重画，不必逐个通知。
                // 已开着的窗口靠 `apply_app_effects` 里那次统一失效跟上新主题——
                // 主题句柄是全窗共享的，各刷一帧即可，不必逐个通知。
                let repaint = crate::app::dispatch_system_theme_changed(dark);
                apply_app_effects(repaint);
            }
            LRESULT(0)
        }
        // 全局热键：系统投递到本窗口队列（事件驱动，不轮询，故不破坏空闲零 CPU）。
        //
        // 严格两段式（铁律 6）：第一段借 host 跑回调、取出意图；借用在语句结束时释放。
        // 第二段才碰 OS——`ShowWindow`/`SetForegroundWindow` 会同步派发 WM_SHOWWINDOW /
        // WM_ACTIVATE 到主窗口的 wnd_proc，那里会再借一次它自己的 state。
        WM_HOTKEY => {
            // 先把窗口状态刷新一次，再跑热键回调。
            //
            // 热键是**唯一**能在窗口隐藏、毫无消息往来的状态下抵达的输入：其余路径
            // （指针、按键、绘制）都以窗口可见为前提，顺带保证了 thread_local 里那份
            // 快照是新鲜的。不刷新的话，回调读到的 `visible` 可能是窗口被藏起来之前
            // 留下的陈值——而「切换显隐」这个最常见的热键语义恰恰只看这一位。
            //
            // 常驻模式下没有主窗，这一步连同显隐意图一起跳过：那时热键要唤出界面得靠
            // `HotkeyCtx::open_window`，窗口是现建的，没有"上一次的可见性"可谈。
            let main = app_host().and_then(|h| h.main);
            if let Some(main) = main {
                push_window_state(main);
            }
            let (op, main) = match app_host() {
                Some(h) => (
                    h.hotkeys.as_mut().and_then(|hs| hs.dispatch(wparam.0)),
                    h.main,
                ),
                None => (None, None),
            };
            if let Some(main) = main {
                run_window_op(main, op);
            }
            // 回调排下的意图在此统一落地：借用早已释放（`dispatch` 的借用随上面那条语句
            // 结束），这里才能建窗——建窗会同步派发 WM_NCCREATE/WM_PAINT 重入窗口过程
            // （铁律 6）。
            //
            // 走完整的应用级收尾而不是只建窗：热键回调里同样可以 `set_tooltip` /
            // `set_enabled`，只接开窗那一条会变成**半灵半不灵**——窗口开出来了、热键
            // 却没停用，用户会认定"热键坏了"而完全查错方向。
            apply_app_effects(false);
            LRESULT(0)
        }
        tray::WM_TRAYICON => {
            on_tray_message(lparam);
            LRESULT(0)
        }
        // 外部关闭请求。常驻模式下本窗口是顶层窗，于是成了任务管理器「结束任务」、
        // `EndTask`、注销 / 关机流程投递 `WM_CLOSE` 的目标——而它们投的就是这条消息。
        //
        // 交给 `DefWindowProcW` 的后果是**默认销毁本窗口**：托盘图标与全局热键随
        // `AppHost` 一起没掉（`WM_DESTROY` 里 drop 会发 `NIM_DELETE`、注销热键），而零
        // 窗口的消息循环没有任何退出理由，仍阻塞在 `GetMessageW`。用户看到的是
        // 「结束任务点了没反应，图标没了程序还在」，只能去"详细信息"页强杀。
        //
        // 本窗口不是用户界面，关它的意思就是关整个应用，故与托盘「退出」同一条路径
        // （`quit_app`）：销毁全部窗口 + 确保消息循环收到退出消息。本窗口自身留给循环
        // 退出后的 `destroy_app_host()` 销毁——那个顺序才保证托盘图标最后被清干净。
        WM_CLOSE => {
            quit_app();
            LRESULT(0)
        }
        WM_DESTROY => {
            // 句柄先清空。受益的是**不经 `app_host()` 的那条读法**：`on_tray_message`
            // 在常驻模式下没有主窗可当菜单锚点，会回退到 `app_host_hwnd()` 的裸句柄，
            // 直接送进 `SetForegroundWindow` / `TrackPopupMenu`——本窗口若已销毁，那就是
            // 拿悬垂句柄调 OS。
            //
            // 经 `app_host()` 的读法（如 `readd_tray`）本就安全，不靠这一行：窗口销毁后
            // `GetWindowLongPtrW` 对失效句柄返回 0，`app_host()` 于是给出 `None`，调用方
            // 当场早退。别把这一行的功劳记到那条路上——记错了，后来人就会以为它可以删。
            //
            // 正常退出路径由 `destroy_app_host` 清，但外部直接销毁本窗口的路径（见上面
            // 的 `WM_CLOSE`）够不着那里，故这里也清一次（幂等）。
            APP_HOST_HWND.with(|c| c.set(0));
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppHost;
            if !ptr.is_null() {
                // 先清零再 drop，同 WindowState：托盘菜单的模态循环里本窗口若被销毁，
                // 循环结束后仍会回到这里 `app_host()`，清零在前那次才拿到 None。
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        // Shell 重启（explorer.exe 崩溃或被手动结束）：托盘区连同我们登记的图标一起
        // 没了，进程却还活着——不重新登记，用户就再也看不到、点不到它。
        //
        // 本窗口是 `HWND_MESSAGE` 下的 message-only 窗口时收不到广播（广播只送顶层
        // 窗），那种情形下接住它的是主窗的 `wnd_proc`；本窗口若被建成顶层工具窗，则
        // 由这条臂接。两条路转到同一个 `readd_tray`。
        m if tray::is_taskbar_created(m, tray::taskbar_created_msg()) => {
            readd_tray();
            LRESULT(0)
        }
        // 重新登记的退避重试（见 `readd_tray`）。
        WM_TIMER if wparam.0 == TRAY_READD_TIMER => {
            let _ = KillTimer(Some(hwnd), TRAY_READD_TIMER);
            readd_tray();
            LRESULT(0)
        }
        // 应用级周期回调（常驻模式的 `App::on_interval`）。定时器 id 从 1 起，与
        // `AppServices::intervals` 的下标差一——同 `create_window` 给主窗注册那套编号，
        // 只是挂在本窗口上（常驻模式没有主窗可挂）。
        //
        // 排在托盘重试那条臂之后：那条带 id 守卫，先匹配先赢，两者的 id 空间不重叠。
        WM_TIMER => {
            let repaint = crate::app::dispatch_app_interval(wparam.0.wrapping_sub(1));
            // 回调排下的意图在此落地（"定时检查到新版本就弹个窗"、"把进度写进托盘
            // 提示"），借用已随上一句结束。
            apply_app_effects(repaint);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 应用级回调跑完之后的收尾：把**不需要窗口**的那些意图落地。
///
/// 与窗口路径的三步收尾（`apply_window_op` → `apply_dialog_request` → `wants_close`）对位，
/// 但只保留不依赖 `WindowState` 的那几样——窗口操作、对话框、关窗都要有窗口才谈得上，
/// 而这里可能一个窗口都没有。`open_url` 与 `defer_blocking` 不在这里：它们随
/// `DispatchResult` 直接由 `app::run_app_callback` 就地落地。
///
/// **调用方须已释放所有借用**：建窗与 `Shell_NotifyIconW` 都会重入消息处理（铁律 6）。
///
/// 没有这一步时，`TrayHandle::set_tooltip` 与 `HotkeyHandle::set_enabled` 在零窗口期间
/// 只排队不执行——常驻服务"每分钟把同步进度写进托盘提示"会一直停在启动那一份，
/// 直到用户开出一个窗口才补执行。
///
/// `repaint` 是回调自报的重绘请求；跨窗脏标记则在这里**取走**（见下）。
unsafe fn apply_app_effects(repaint: bool) {
    apply_tray_ops();
    apply_app_hotkey_ops();
    // 关窗排在开窗之前：两者作用于**不同的键**时这个次序才有意义（关掉设置窗、开出主窗）。
    // 同一个键既关又开是不支持的，理由与诊断都在 `close_single_window` 上。
    for key in crate::event::take_callback_closes() {
        close_single_window(&key);
    }
    open_callback_windows();
    run_targeted_ops();
    // 跨窗脏标记必须取走，不能只看 `repaint`：`ThemeHandle::set`（主题回调里最常见的
    // 那一句）与任何一次写信号都会立起它，而窗口路径是由 `broadcast_signal_dirty` 消费的
    // ——应用级路径够不着那里。不取走的后果今天只是"残留到下一次任意窗口的
    // `apply_window_op`，多刷一次整窗"，但它是个**泄漏的全局状态位**：谁日后给它加了
    // 别的语义，这里就是第一个踩点。
    //
    // 不复用 `broadcast_signal_dirty`：那个的语义是"除发起方外"，而这里没有发起窗口；
    // 它还会在标记为假时提前返回，从而吞掉 `repaint` 这一路。
    let dirty = crate::signal::take_cross_window_dirty();
    if repaint || dirty {
        for h in live_windows() {
            if dirty {
                mark_shared_state_changed(h);
            }
            let _ = InvalidateRect(Some(h), None, false);
        }
    }
}

/// 落地**应用级**的运行期热键意图（改绑 / 启停）。
///
/// 与 `apply_hotkey_ops(hwnd)` 是同一条队列的两个取口（见 `app::take_app_hotkey_ops`），
/// 区别只在从哪儿取：那个从窗口宿主取，这个直接从应用级设施取，于是零窗口时也成立。
unsafe fn apply_app_hotkey_ops() {
    let ops = crate::app::take_app_hotkey_ops();
    if ops.is_empty() {
        return;
    }
    if let Some(hk) = app_host().and_then(|h| h.hotkeys.as_mut()) {
        for (id, op) in ops {
            hk.apply(id, op);
        }
    }
}

/// 关掉整个应用：销毁全部窗口，并保证消息循环一定收到退出消息。
///
/// 托盘「退出」与 App 级宿主的 `WM_CLOSE`（任务管理器结束任务 / 注销 / 关机）共用这一条
/// ——两个入口说的是同一件事，语义分叉只会让其中一条某天悄悄失效。
///
/// **调用方须已释放所有借用**：`DestroyWindow` 会同步派发 `WM_DESTROY`（铁律 6）。
unsafe fn quit_app() {
    // 连同**旁路队列**一起截断。`TrayAction::Quit` 会 `break` 掉其后的意图，但开窗请求
    // 的配置存在核心层的队列里、不在意图队列上（见 `TrayAction::OpenWindow` 的位置标记
    // 设计）——回调若写成 `ctx.quit(); ctx.open_window(..)`，那个 `OpenWindow` 标记确实
    // 不会被执行，可配置还留在队列里，随后的应用级收尾就会把它建出来：退出途中闪一个
    // 窗口出来。截断点必须两条队列对齐，否则"Quit 之后的意图一律丢弃"就只兑现了一半。
    let _ = crate::event::take_callback_windows();
    // 关窗请求同样截断。留着不会开出窗口，但会在退出途中对**正在销毁**的窗口投一条
    // `WM_CLOSE`，那是拿随时可能失效的句柄调 OS——与上面那条是同一个理由。
    let _ = crate::event::take_callback_closes();
    let _ = crate::event::take_targeted_ops();
    let windows = live_windows();
    for h in &windows {
        let _ = DestroyWindow(*h);
    }
    // 谁来发退出消息，两种情形正好互补：有窗口且非常驻时，最后一个窗口的 `WM_DESTROY`
    // 已经发过（见 `should_quit_on_last_window`）；常驻模式下那里刻意不发，而零窗口时
    // 上面的循环根本是空转、一条 `WM_DESTROY` 都不产生。这两种都得自己补。
    if windows.is_empty() || RESIDENT.with(|r| r.get()) {
        PostQuitMessage(0);
    }
}

/// 放行 shell 重启广播，让 UIPI 不再拦它（提权进程才有的问题，非提权是空操作）。
///
/// 失败要说话：静默失败的后果是**原 bug 原样复现**——图标没了、进程还在、没有线索。
/// 这一行是那种情形下唯一能把人指向 UIPI 的东西。
unsafe fn allow_taskbar_created(hwnd: HWND, msg: u32) {
    if let Err(e) = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None) {
        eprintln!("[windui] 放行 TaskbarCreated 失败，提权运行时托盘图标可能无法自动恢复: {e:?}");
    }
}

/// 重新登记托盘图标的重试定时器 id（挂在 App 级宿主上）。
///
/// 与窗口的 `on_interval` 定时器（id 从 1 起）不冲突：那些挂在各自的**窗口**上，
/// 本 id 只用于宿主窗。取一个显眼的大值，免得日后有人给宿主加定时器时撞上。
const TRAY_READD_TIMER: usize = 0x7A11;

// 已排队的重试次数（`readd` 成功即清零）。
//
// 放线程局部而不放 `AppHost`：托盘是 UI 线程的单例，且这样重试计数不必跟着宿主状态的
// 借用规则走——`readd_tray` 正需要在**释放借用之后**读写它。
thread_local! {
    static TRAY_READD_RETRIES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// 重新登记托盘图标（shell 重启后）。没装托盘时是空操作。
///
/// **先取素材释放借用，再碰 OS**（铁律 6）：`Shell_NotifyIconW` 跨线程与 shell 通信，
/// 期间本线程泵入站消息，可能重入窗口过程再借一次 `AppHost`。
///
/// **失败要重试，这不是防御性编程**：`TaskbarCreated` 是新 shell **刚起来时**广播的，
/// 那一刻 explorer 的托盘窗口往往还不能响应 `Shell_NotifyIconW` 的跨线程调用，返回
/// FALSE 是常态。一次不成就放弃的话，恢复会在最可能发生的时机静默失效，用户看到的
/// 与原 bug 一模一样。故失败后挂定时器退避重试（1s / 2s / 5s）。
///
/// **不在这里 `Sleep`**：这是窗口过程，睡下去整个 UI 线程就停了。
unsafe fn readd_tray() {
    let target = app_host()
        .and_then(|h| h.tray.as_ref())
        .map(|ts| ts.readd_target());
    let Some((h, uid, hicon, tip, visible)) = target else {
        return;
    };
    if tray::readd(h, uid, hicon, &tip, visible) {
        TRAY_READD_RETRIES.with(|c| c.set(0));
        return;
    }
    let n = TRAY_READD_RETRIES.with(|c| {
        let n = c.get();
        c.set(n + 1);
        n
    });
    // 退避间隔；用完仍失败就认输并留一行——除此之外用户拿不到任何线索。
    match [1000u32, 2000, 5000].get(n as usize) {
        Some(ms) => {
            let host = app_host_hwnd();
            if !host.0.is_null() {
                SetTimer(Some(host), TRAY_READD_TIMER, *ms, None);
            }
        }
        None => {
            TRAY_READD_RETRIES.with(|c| c.set(0));
            eprintln!("[windui] shell 重启后托盘图标重新登记失败，已放弃重试");
        }
    }
}

/// 查询系统"显示动画"设置（无障碍/省电）。查询失败默认开。
unsafe fn os_animations_enabled() -> bool {
    let mut on = windows::core::BOOL(1);
    let ok = SystemParametersInfoW(
        SPI_GETCLIENTAREAANIMATION,
        0,
        Some(&mut on as *mut _ as *mut core::ffi::c_void),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    )
    .is_ok();
    if ok {
        on.as_bool()
    } else {
        true
    }
}

/// 查询系统**插入符**闪烁半周期（ms）。`None` = 用户关掉了闪烁。
///
/// 与 [`os_animations_enabled`] 是两码事：那个是客户区动画（窗口/控件过渡效果），
/// 关掉它系统自带输入框的插入符照样闪。把光标闪烁挂到那个开关上，用户一开
/// 「最佳性能」我们的光标就成了死杠。
unsafe fn os_caret_blink_half_ms() -> Option<u32> {
    match GetCaretBlinkTime() {
        // INFINITE：用户在辅助功能里关掉了插入符闪烁。
        u32::MAX => None,
        // 0 表示查询失败（MSDN），回退默认值而不是当成"不闪"。
        0 => Some(crate::ui::caret::BLINK_HALF_MS as u32),
        ms => Some(ms),
    }
}

/// 运行应用：截屏模式离屏渲染存盘；否则创建窗口进入消息循环（阻塞至退出）。
pub(crate) fn run(
    cfg: WindowConfig,
    mut handler: Box<dyn AppHandler>,
    waker: Option<std::sync::Arc<crate::sync::WakerShared>>,
    single: Option<crate::single_instance::SingleInstance>,
) -> bool {
    // 系统「显示动画」关掉即视为要求减弱动效（UWP 的 `UISettings.AnimationsEnabled` 读的也是它）。
    super::apply_motion_level(&cfg, || unsafe { !os_animations_enabled() });
    // 光标闪烁走**插入符**设置，不跟客户区动画走（见 `os_caret_blink_half_ms`）。
    // 应用把动效强制关死时连它一起关：那是"我要一个完全静止的界面"。
    crate::ui::caret::set_blink_period_ms(if super::motion_forced_off(&cfg) {
        None
    } else {
        unsafe { os_caret_blink_half_ms() }
    });
    if let Some(path) = cfg.screenshot.clone() {
        // 离屏渲染走平台无关的共享实现（与 macOS 后端共用）。
        super::run_offscreen(&cfg, &mut handler, &path);
        return true;
    }
    // 单实例仲裁（应用若已在 main 里 claim_instance 过，这里直接放行）：二次实例把 argv
    // 转发给首实例后直接返回、不建窗口。
    if let Some(si) = &single {
        if !crate::single_instance::arbitrate(&si.app_id) {
            return true;
        }
    }
    unsafe { run_windowed(cfg, handler, waker, single) }
}

// ── 渲染后端接缝 ────────────────────────────────────────────────────────────
// `WinRenderBackend` 把"如何把一帧呈现到 HWND"的策略封装到独立对象后面，
// 让 `WindowState` 与具体后端（Skia/CPU、未来的 Direct2D）解耦。
// 两个方法均为 `unsafe`：内部直接调用 Win32 GDI API。

trait WinRenderBackend {
    /// 客户区尺寸变化时预先调整缓冲（可选；paint 内部的 ensure 同样处理）。
    /// 当前路径仅用 `paint` 内的 `ensure` 懒建缓冲；此方法为后续 D2D 后端预留。
    #[allow(dead_code)]
    fn resize(&mut self, w: i32, h: i32);
    /// 渲染并呈现一帧：内部清屏 → 构造 target → handler.render → present。
    /// 0×0 客户区仍配对 BeginPaint/EndPaint 但不绘制。
    ///
    /// 返回 `true` 表示后端已不可用、需由 `WindowState` 降级替换为软后端
    /// （D2D 设备丢失且连续重建失败时）。软后端恒返回 `false`。
    unsafe fn paint(&mut self, hwnd: HWND, bg: Color, handler: &mut dyn AppHandler) -> bool;
    /// 窗口 Z 序或激活态变了：若后端正卡在呈现遮挡态，重新允许一次恢复，返回 `true` 表示
    /// 需要补一帧去做。只有 D2D 后端有遮挡态（见 `D2DBackend::occluded`），软后端恒 `false`。
    fn rearm_occlusion(&mut self) -> bool {
        false
    }
}

/// CPU 软件渲染后端：tiny-skia `Pixmap` 作后备缓冲，`SetDIBitsToDevice` 呈现。
struct SkiaBackend {
    /// 宿主的绘制目标：**RGBA、跨帧持久**。局部帧只更新脏区，其余行保留上一帧内容
    /// ——宿主正是据此做局部重绘，无需自己再存一份后备缓冲。
    pixmap: Option<Pixmap>,
    /// 上传缓冲：**BGRA**（GDI 32bpp 字节序），呈现时从 `pixmap`「拷贝 + 交换 R/B」得到。
    ///
    /// 不在 `pixmap` 上原地交换，是因为那会把它毁成 BGRA，宿主就拿不到「上一帧的 RGBA
    /// 画面」来重建局部帧未变的区域，只能自己再整窗拷一份（旧实现的 `DamageState::back`）。
    ///
    /// **这么改不是为了快**：1920×1080（物理 2880×1676）实测，删掉的 seed_back（稳态
    /// 1.2ms）恰好被这里新增的拷贝开销抵消（原地交换 2.7ms → 拷贝+交换 3.9ms，差值来自
    /// write-allocate 的额外写流量）。Windows 上持平，macOS 因为本就不交换只有「删掉」
    /// 没有「新增」，净省约 0.5ms。保留的理由是少一层中转，不是速度。
    upload: Vec<u8>,
    buf_w: i32,
    buf_h: i32,
    /// 缓冲刚（重）建，内容尚未画满：这一帧必须整窗上传，不能只送脏区。
    fresh: bool,
}

impl SkiaBackend {
    fn new() -> Self {
        Self {
            pixmap: None,
            upload: Vec::new(),
            fresh: true,
            buf_w: 0,
            buf_h: 0,
        }
    }

    /// 确保后备缓冲匹配目标尺寸；尺寸变化时重建。
    fn ensure(&mut self, w: i32, h: i32) {
        let w = w.max(1);
        let h = h.max(1);
        if self.buf_w == w && self.buf_h == h && self.pixmap.is_some() {
            return;
        }
        self.pixmap = Some(Pixmap::new(w as u32, h as u32).expect("分配 pixmap 失败"));
        self.upload = vec![0u8; (w as usize) * (h as usize) * 4];
        self.buf_w = w;
        self.buf_h = h;
        // 新缓冲全 0：在宿主重新画满之前，任何"只上传脏区"都会把没画过的黑底送上屏。
        self.fresh = true;
    }
}

impl WinRenderBackend for SkiaBackend {
    fn resize(&mut self, w: i32, h: i32) {
        self.ensure(w, h);
    }

    unsafe fn paint(&mut self, hwnd: HWND, bg: Color, handler: &mut dyn AppHandler) -> bool {
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        // 最小化时客户区为 0×0：仍需配对 BeginPaint/EndPaint 校验区域，但不绘制。
        if w <= 0 || h <= 0 {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            return false;
        }
        self.ensure(w, h);

        // 缓冲刚重建：内容不完整，必须让宿主本帧画**整窗**。宿主的后备缓冲已经取消
        // （pixmap 自己就是"上一帧画面"），少了这一步它可能只画脏区，而下面整窗上传
        // 会把从未画过的部分送上屏。
        if self.fresh {
            handler.request_full_frame();
        }

        let size = Size::new(self.buf_w, self.buf_h);
        let pixmap = self.pixmap.as_mut().unwrap();
        // 清底交给宿主的全窗路径：局部帧不需要清，而那次 fill 是整窗的。只有**新建**的
        // 缓冲要在这里清一次——它的内容是透明黑，而宿主未必立刻走全窗帧（对照 macOS）。
        if self.fresh {
            pixmap.fill(to_skia_color(bg));
        }
        // target 借用 self.pixmap，限定在块内：块结束借用即释放，再重取引用做后续处理。
        {
            let mut tgt = crate::render::PixmapTarget { pixmap };
            handler.render(&mut tgt, size);
        }
        // 本帧宿主实际重画的**矩形**（None = 整窗）。缓冲刚重建时内容还不完整，按整窗处理。
        //
        // 必须留住矩形而不只是行范围：R/B 交换要按矩形做，按整行会把脏区左右两侧
        // 已是 BGRA 的像素翻第二次（见 `swap_rb_rect`）。
        let drawn = match (self.fresh, handler.last_frame_damage()) {
            (false, Some(d)) => Some(d.intersect(&Rect::new(0, 0, self.buf_w, self.buf_h))),
            _ => None,
        };
        self.fresh = false;
        // 先把本帧实际画过的范围标失效：`BeginPaint` 返回的 DC 带着 rcPaint 的裁剪，
        // 超出失效区的部分上传了也上不了屏。整窗帧时若失效区只是上一帧那一小块，整窗
        // 内容会被裁掉、只更新一条；局部帧同理——失效区是帧前按 `pending_damage` 定的，
        // 而帧内排空通道（`on_message` 改了别处）会让实际脏区长出去。
        match drawn {
            None => {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            Some(d) => {
                let rc = RECT {
                    left: d.x,
                    top: d.y,
                    right: d.right(),
                    bottom: d.bottom(),
                };
                let _ = InvalidateRect(Some(hwnd), Some(&rc), false);
            }
        }
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        // 上传范围 = 本帧重画的行 ∪ **系统的失效区**。后者不能少：窗口被别的窗口盖住
        // 再暴露时，系统只发一条 WM_PAINT 就认为我们会重传那块；只上传自己的脏区，
        // 暴露出来的部分就永远停在垃圾内容上。pixmap 是持久缓冲，那些行的内容是对的，
        // 直接传即可。
        let (py0, py1) = (
            ps.rcPaint.top.clamp(0, self.buf_h),
            ps.rcPaint.bottom.clamp(0, self.buf_h),
        );
        let (dy0, dy1) = drawn.map_or((0, self.buf_h), |d| (d.y, d.bottom()));
        let (y0, y1) = if py1 > py0 {
            (dy0.min(py0), dy1.max(py1))
        } else {
            (dy0, dy1)
        };
        if y0 >= y1 {
            let _ = EndPaint(hwnd, &ps);
            return false;
        }
        // RGBA 预乘 → BGRA（GDI 32bpp 字节序）：从 pixmap **拷贝**进上传缓冲并交换 R/B。
        // pixmap 本身不动，它保持 RGBA 供宿主下一帧做局部重绘（见 `SkiaBackend::upload`）。
        //
        // **只处理本帧重画过的那块**：upload 其余部分留着上一帧交换好的 BGRA，而下面
        // 按行上传的 union 范围（并进了系统失效区）正靠它们才是对的。按整行拷也不行
        // ——脏区左右两侧本帧并没有重画，拷过去的会是 pixmap 里同样没变的旧像素，
        // 结果虽然正确却白搬一遍，脏区越小浪费越大。
        let stride = (self.buf_w * 4) as usize;
        {
            let buf_w = self.buf_w;
            let r = drawn.unwrap_or_else(|| Rect::new(0, dy0, buf_w, dy1 - dy0));
            let pixmap = self.pixmap.as_ref().unwrap();
            copy_swap_rect(pixmap.data(), &mut self.upload, buf_w, r);
        }
        let bits = self.upload[y0 as usize * stride..].as_ptr() as *const c_void;

        // top-down DIB 描述：直接从缓冲拷到设备，无需独立 DIB section。
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.buf_w,
                // 负数 = top-down，与 pixmap 行序一致。高度按**本次上传的行数**：
                // bits 已指向首行，DIB 只描述这一段。
                biHeight: -(y1 - y0),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // 只上传这些行：`bits` 已指向首行，DIB 只描述这一段（行连续）。
        let scanlines = SetDIBitsToDevice(
            hdc,
            0,
            y0,
            self.buf_w as u32,
            (y1 - y0) as u32,
            0,
            0,
            0,
            (y1 - y0) as u32,
            bits,
            &bmi,
            DIB_RGB_COLORS,
        );
        debug_assert!(scanlines != 0, "SetDIBitsToDevice 呈现失败");
        let _ = EndPaint(hwnd, &ps);
        false // 软后端永不失效
    }
}

// ────────────────────────────────────────────────────────────────────────────

/// 窗口端运行时状态，指针挂在 HWND 的 GWLP_USERDATA 上。
struct WindowState {
    handler: Box<dyn AppHandler>,
    bg: Color,
    /// 当前是否已对窗口调用 OS SetCapture（与 handler 逻辑捕获态同步）。
    capturing: bool,
    /// 渲染后端：封装"如何把一帧呈现到 HWND"的全部逻辑。
    /// 当前为 CPU Skia 路径；后续可替换为 Direct2D 后端而无需改动 WindowState。
    backend: Box<dyn WinRenderBackend>,
    /// 连续点击跟踪（用于双击/三击判定）。
    last_click: ClickTracker,
    /// 触摸拖动滚动状态机（触摸提升为鼠标消息后据此区分点击/滑动）。
    touch: Touch,
    /// 无标题栏窗口：wnd_proc 据此处理 WM_NCCALCSIZE / WM_NCHITTEST。
    frameless: bool,
    activate_on_show: bool,
    /// 标题栏右键的 Down 已在 `WM_NCRBUTTONDOWN` 提前交出（「按下即弹」策略），
    /// `WM_NCRBUTTONUP` 只需补 Up。
    nc_down_sent: bool,
    /// 无边框且 DWM 不在客户区上画边框（Win10）：未最大化时由宿主自己画 1px 外框，
    /// 见 `AppHandler::set_window_outline`。建窗时按圆角属性设没设成判定。
    self_outline: bool,
    /// 窗口此刻是否激活（`WM_ACTIVATE`）：激活时外框可能取强调色。
    active: bool,
    /// 已交给宿主的外框色（去重，变了才整窗重画）。
    outline: Option<Color>,
    /// 是否已向系统申请鼠标离开通知（TrackMouseEvent）。离开后系统清此标志需重新申请。
    mouse_tracked: bool,
    /// WM_CHAR 暂存的高代理项：补充平面字符（emoji 等）分两条 WM_CHAR 发来 UTF-16 代理对。
    pending_surrogate: Option<u16>,
    /// 窗口最小客户区尺寸（逻辑 dp，0=不限制）。WM_GETMINMAXINFO 据此换算物理像素下限。
    min_w: i32,
    min_h: i32,
    /// 窗口最大客户区尺寸（逻辑 dp，某轴 0=该轴不限制）。与最小值矛盾时已在建窗时按
    /// [`WindowConfig::size_limits`] 抬到最小值。同样在 WM_GETMINMAXINFO 里换算物理像素。
    max_w: i32,
    max_h: i32,
    /// 拖拽缩放时锁定的客户区宽高比（`WM_SIZING` 里修正窗口矩形）。`None` = 不锁。
    aspect: Option<(u32, u32)>,
    /// 是否处于交互式拖拽移动/缩放的模态循环内（WM_ENTERSIZEMOVE..WM_EXITSIZEMOVE）。
    /// 据此在 WM_SIZE 里分流：拖拽中走异步重绘（免 vsync 节流拖累手感），
    /// 非拖拽的最大化/还原走同步重绘（避免 DWM 动画采样到旧尺寸缓冲被拉伸变形）。
    in_size_move: bool,
    /// 本窗口自有的图标句柄（`App::icon`），依次为 ICON_SMALL / ICON_BIG。
    ///
    /// 两档**分别**光栅化而不是共用一张：任务栏取的是 ICON_BIG，150% 缩放下它要 48px、
    /// 200% 下要 64px，而标题栏的 ICON_SMALL 同时只要 24/32——喂同一张位图，必有一头
    /// 在放大，那正是"任务栏图标发虚"的来源。
    ///
    /// `WM_SETICON` **不转移所有权**：窗口只是记住句柄，销毁时不会替我们释放，
    /// 故随 `WindowState` 一起 Drop。
    icons: [Option<HICON>; 2],
    /// 图标源。留着是为了 DPI 变化时按新尺寸重画（见 `handle_dpi_changed`）——
    /// 固定位图源没这个必要，故那种情况下不重建。
    icon_src: Option<crate::icon::IconSource>,
    /// 模态对话框：被本窗口禁用了输入的 owner。关窗时（销毁**之前**）恢复它并把激活态
    /// 还回去——若等到 `WM_DESTROY` 再恢复，系统在销毁过程中早已把激活给了别的
    /// 顶层窗口（owner 那时还是禁用的，轮不到它），可能是别的应用。
    modal_owner: Option<HWND>,
    /// 输入法正在组合（`WM_IME_STARTCOMPOSITION` 到 `WM_IME_ENDCOMPOSITION` 之间）。
    /// 绘制后据此重报一次位置（见 `sync_ime`）。
    ime_composing: bool,
    /// 上次同步时（分发后 / 绘制后）看到的焦点文本控件（`AppHandler::ime_field`），用来侦测焦点换人。
    ime_field: Option<crate::event::ImeField>,
    /// 当前是否给窗口挂着输入法上下文（`None` = 还没设过）。避免每帧重复关开。
    ime_enabled: Option<bool>,
    /// 上次报给输入法的光标位置（`AppHandler::ime_caret`）。光标一动就重报，不等组合开始。
    ime_pos: Option<(i32, i32, i32)>,
}

impl Drop for WindowState {
    fn drop(&mut self) {
        // 窗口类的图标（LoadIconW 取自 exe 资源）是共享资源，不能销毁；这里销毁的
        // 只有我们自己 CreateIconIndirect 出来的那两个。
        for slot in &mut self.icons {
            if let Some(icon) = slot.take() {
                unsafe {
                    let _ = DestroyIcon(icon);
                }
            }
        }
    }
}

/// 触摸拖动判定状态。区分"点击"（按下抬起未越阈值）与"滑动滚动"（越阈值后拖动）。
#[derive(Default, Clone, Copy)]
struct Touch {
    down: bool,
    /// 按下起点 + 上一帧位置（客户区物理像素）。
    start: (i32, i32),
    last: (i32, i32),
    /// 越过移动阈值进入滑动滚动后锁定的轴（按越阈值时位移较大的一边），`None` = 尚未越阈值。
    /// 整个手势只沿这个轴平移，斜着拖不会两个方向一起滚。
    axis: Option<Axis>,
    /// 上一次移动的消息时间（ms，`GetMessageTime`）。
    last_t: u32,
    /// 平滑后的 x / y 速度（**物理像素/ms**），松手时取锁定轴那一个启动惯性滑动。
    vx: f32,
    vy: f32,
}

/// 触摸拖动判定阈值（物理像素）。
const TOUCH_THRESHOLD: i32 = 12;
/// 触摸速度平滑系数（新样本权重）：低通滤噪，又不过度滞后。
const TOUCH_VEL_SMOOTH: f32 = 0.4;

/// 系统的双击时限（毫秒）与漂移阈值（每侧逻辑像素）。
///
/// `SM_CXDOUBLECLK` 是双击矩形的**全宽**、以首击为中心，故每侧容差取其半——
/// 与 [`ClickTracker::bump`] 的调用点同一算法。
pub(crate) fn double_click_thresholds() -> (u32, i32) {
    unsafe { (GetDoubleClickTime(), GetSystemMetrics(SM_CXDOUBLECLK) / 2) }
}

/// 连续点击跟踪状态。在平台层把多次快速同位点击折算为 click_count。
#[derive(Default, Clone, Copy)]
struct ClickTracker {
    time_ms: u32,
    x: i32,
    y: i32,
    button: i32,
    count: u8,
}

impl ClickTracker {
    /// 按 Down 事件更新连续点击计数：与上次同按键、在系统双击时限与漂移阈值内则递增，
    /// 否则重置为 1。返回本次点击的计数。
    ///
    /// **到 2 即重新起算**（1,2,1,2,…），与 Win32 原生的 `WM_LBUTTONDBLCLK` 一致。
    /// 曾经数到 3：钉在 3 上会让同位连点永远报 >=2（单击也进目录）；改成循环到 3 之后
    /// 又让"双击进目录、紧接着再双击往下钻"的第三、四下读成 3 和 1，一次都匹配不上。
    /// 第三下到底是三击的尾巴还是新一轮双击的头，消息层面分不出来——平台按 Win32 的
    /// 成例判成后者，要三击的文本控件用 `event::TripleClick` 自己认。
    fn bump(
        &mut self,
        button: i32,
        x: i32,
        y: i32,
        now_ms: u32,
        dbl_ms: u32,
        dx: i32,
        dy: i32,
    ) -> u8 {
        let continued = self.count > 0
            && self.button == button
            && now_ms.wrapping_sub(self.time_ms) <= dbl_ms
            && (x - self.x).abs() <= dx
            && (y - self.y).abs() <= dy;
        let count = if continued && self.count < 2 {
            self.count + 1
        } else {
            1
        };
        *self = ClickTracker {
            time_ms: now_ms,
            x,
            y,
            button,
            count,
        };
        count
    }
}

impl WindowState {
    fn new(handler: Box<dyn AppHandler>, bg: Color) -> Self {
        Self {
            handler,
            bg,
            capturing: false,
            backend: Box::new(SkiaBackend::new()),
            last_click: ClickTracker::default(),
            touch: Touch::default(),
            frameless: false,
            activate_on_show: true,
            nc_down_sent: false,
            mouse_tracked: false,
            pending_surrogate: None,
            ime_composing: false,
            ime_field: None,
            ime_enabled: None,
            ime_pos: None,
            min_w: 0,
            min_h: 0,
            max_w: 0,
            max_h: 0,
            aspect: None,
            in_size_move: false,
            icons: [None, None],
            icon_src: None,
            modal_owner: None,
            self_outline: false,
            active: false,
            outline: None,
        }
    }

    /// 渲染并呈现到窗口。后端报告失效（D2D 设备丢失且连续重建失败）时降级为软后端。
    unsafe fn paint(&mut self, hwnd: HWND) {
        // 每帧问宿主要底色：运行期换主题时 `self.bg`（创建时抄的那份）不会跟着变。
        let bg = self.handler.bg().unwrap_or(self.bg);
        let downgrade = self.backend.paint(hwnd, bg, self.handler.as_mut());
        if downgrade {
            // 替换为软后端并请求重绘：下一帧用 Skia 呈现，进程不崩、内容继续渲染。
            self.backend = Box::new(SkiaBackend::new());
            self.handler.set_active_renderer(ActiveRenderer::Software);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

/// 把 `src`（RGBA）的矩形 `r` 拷进 `dst`（BGRA）的同一位置，逐行只搬 `[x, x+w)` 那一段。
///
/// 两片缓冲同尺寸同 stride。**按矩形而非整行**搬：矩形之外本帧并没有重画，`dst` 那些
/// 位置留着上一帧交换好的 BGRA，正是"上传范围并进了系统失效区"时要用的内容。按整行
/// 搬虽然结果也对（拷过去的是 `src` 里同样没变的旧像素），却白搬一遍，脏区越小越亏。
///
/// `r` 由调用方钳进缓冲边界；这里再取一次交集兜底，避免越界 panic。
fn copy_swap_rect(src: &[u8], dst: &mut [u8], buf_w: i32, r: Rect) {
    // 行数只由 `src` 推算，`dst` 更短的话下面会越界 panic。当前由 `ensure` 两块一起
    // 重建保证同长——这是不变量，不是兜底，所以在这里钉住。
    debug_assert_eq!(
        src.len(),
        dst.len(),
        "上传缓冲与 pixmap 必须同尺寸同 stride"
    );
    let stride = buf_w as usize * 4;
    let rows = (src.len() / stride.max(1)) as i32;
    let r = r.intersect(&Rect::new(0, 0, buf_w, rows));
    if r.is_empty() {
        return;
    }
    for y in r.y..r.bottom() {
        let row = y as usize * stride;
        let (a, b) = (row + r.x as usize * 4, row + r.right() as usize * 4);
        copy_swap_range(&src[a..b], &mut dst[a..b]);
    }
}

/// 把一段 RGBA 拷进 BGRA（交换 R/B），供 GDI 直接呈现。两片长度须相等。
///
/// **按 u32 整字做位运算，不要逐字节 shuffle**：`d[0]=s[2]; d[1]=s[1]; …` 那种写法
/// LLVM 向量化不了。1920×1080（物理 2880×1676）实测三种写法：逐字节 shuffle 7.0ms、
/// `u32::from_ne_bytes` 从 slice 逐字节组装 12.0ms（最差）、裸指针 u32 读写 3.9ms——
/// 同一件事差了三倍，而这条是每帧必经的路径，写法不能随手挑。
fn copy_swap_range(src: &[u8], dst: &mut [u8]) {
    debug_assert_eq!(src.len(), dst.len());
    let n = src.len() / 4;
    let sp = src.as_ptr() as *const u32;
    let dp = dst.as_mut_ptr() as *mut u32;
    for i in 0..n {
        unsafe {
            // 字节 [R,G,B,A] → [B,G,R,A]。alpha 原样带着：GDI 的 BI_RGB 32bpp 忽略它。
            let v = sp.add(i).read_unaligned();
            let s = (v & 0xFF00_FF00) | ((v & 0x0000_00FF) << 16) | ((v & 0x00FF_0000) >> 16);
            dp.add(i).write_unaligned(s);
        }
    }
}

const CLASS_NAME: PCWSTR = w!("WindUiWindowClass");

/// 跨线程唤醒消息（WM_APP+2；WM_APP+1 已用于托盘）。
const WM_APP_WAKE: u32 = WM_APP + 2;

/// 跨线程唤醒句柄：仅持 HWND 数值，PostMessage 线程安全。
struct Win32Wake {
    hwnd: isize,
}
unsafe impl Send for Win32Wake {}
impl crate::sync::RawWakeSignal for Win32Wake {
    fn signal(&self) {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_APP_WAKE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// 注册窗口类。重复调用无害（同名类第二次返回 0），主窗与子窗共用同一个类。
unsafe fn register_window_class(hinst: HINSTANCE) {
    let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();

    // 打包工具（wind-packer/editpe）注入正式图标时按惯例名 "MAINICON" 写组图标，不会覆盖
    // 数字序号 1（那是 .rc 里 `1 ICON "..."` 编译期烙入的占位图）。优先按名字取，命中的才是
    // 打包后的真实图标；开发态直接 `cargo run`（未过打包工具）时按名字取不到，
    // 回退到数字序号 1 取编译期占位图，行为不变。
    // MAKEINTRESOURCE(1)：整数 1 当资源序号传入（低 64K 表示序号而非字符串指针）。
    // 这不是“悬垂指针”，故抑制 clippy；其自动建议 ptr::dangling() 会把序号改成 u16 对齐值(2)，是语义错误。
    #[allow(clippy::manual_dangling_ptr)]
    let hicon = LoadIconW(Some(hinst), w!("MAINICON"))
        .or_else(|_| LoadIconW(Some(hinst), PCWSTR(1usize as *const u16)))
        .unwrap_or_default();
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst,
        lpszClassName: CLASS_NAME,
        hCursor: cursor,
        hIcon: hicon,
        hIconSm: hicon,
        ..Default::default()
    };
    RegisterClassExW(&wc);
}

/// 建一个窗口并挂上宿主：主窗（`run_windowed`）与子窗（`ctx.open_window`）共用。
///
/// **不含任何应用级设施**（托盘/热键/唤醒/单实例）——那些在 `run_windowed` 里一次性
/// 装到 `AppHost` 上，见该结构的文档。也**不调 `ShowWindow`**：主窗要照顾
/// `start_hidden`、子窗建好即显，由调用方决定。
///
/// `renderer` 单独传而不读 `cfg.renderer`：子窗的配置由应用层构造，那里不知道主窗当初
/// 选了哪个后端，而"主窗跑 GPU、子窗悄悄退回软件"是没人想要的结果。
///
/// 失败返回 `None`（已回收 `WindowState`）。主窗失败是致命的，子窗失败只是少一个窗口。
unsafe fn create_window(
    hinst: HINSTANCE,
    cfg: &WindowConfig,
    handler: Box<dyn AppHandler>,
    // 只在 `d2d` feature 下用于选后端。签名对两档保持一致（调用方不必分 feature 分支），
    // 故仅在关掉那一档时抑制未使用告警——CI 的「Clippy（关闭默认 feature）」正查这个。
    #[cfg_attr(not(feature = "d2d"), allow(unused_variables))] renderer: Renderer,
    // 归属窗口（`cfg.owned` / `cfg.modal`）：`None` 就是独立顶层窗口。主窗恒为 `None`。
    owner: Option<HWND>,
    // 发起开窗的窗口：不归属时也据它决定居中在哪块屏上。主窗 / 托盘开的窗口为 `None`。
    origin: Option<HWND>,
) -> Option<HWND> {
    // 装箱前先问：样式要据此定（见下面 `WS_MINIMIZEBOX` 那段）。
    let hide_on_minimize = handler.hide_on_minimize();
    // 把 WindowState 装箱，指针随 CreateWindow 传入，在 WM_NCCREATE 挂到 HWND。
    let mut state = Box::new(WindowState::new(handler, cfg.bg));
    state.activate_on_show = cfg.activate_on_show;
    state.min_w = cfg.min_width;
    state.min_h = cfg.min_height;
    (state.max_w, state.max_h) = cfg.size_limits().max.unwrap_or((0, 0));
    // 不可缩放的窗口没有拖拽缩放，比例无从谈起。
    state.aspect = cfg.aspect_ratio.filter(|_| cfg.resizable);
    let state_ptr = Box::into_raw(state);

    let title: Vec<u16> = cfg.title.encode_utf16().chain(std::iter::once(0)).collect();

    // cfg 宽高为逻辑 dp（期望客户区）。按系统 DPI 反算窗口外框物理尺寸，
    // 使客户区 = cfg × scale，避免标题栏/边框吃掉内容空间导致超出。
    let sys_dpi = {
        let d = GetDpiForSystem();
        if d == 0 {
            96
        } else {
            d
        }
    };
    let init_scale = sys_dpi as f32 / 96.0;
    // 不进任务栏：工具窗样式，同时退出 Alt+Tab。归属窗口本就不占任务栏，设不设都一样。
    // 外框反算要用它：工具窗的标题栏更窄，按普通窗口算客户区会高出几个像素。
    let ex_style = if cfg.skip_taskbar {
        WS_EX_TOOLWINDOW
    } else {
        WINDOW_EX_STYLE::default()
    };
    // 置顶：建窗即带 WS_EX_TOPMOST，不必建好再 SetWindowPos 一次。
    let ex_style = if cfg.always_on_top {
        ex_style | WS_EX_TOPMOST
    } else {
        ex_style
    };
    let (phys_w, phys_h) = frame_size_for_client(
        cfg.width,
        cfg.height,
        init_scale,
        sys_dpi,
        cfg.frameless,
        ex_style,
    );

    let mut win_style = if cfg.resizable {
        WS_OVERLAPPEDWINDOW
    } else {
        // 固定大小：保留标题栏、系统菜单、最小化按钮，去掉拉伸边框和最大化按钮
        WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 & !(WS_THICKFRAME.0 | WS_MAXIMIZEBOX.0))
    };
    if owner.is_some() {
        // 归属窗口随 owner 一起最小化，自己没有"单独最小化"这回事，按钮也就不该有。
        win_style = WINDOW_STYLE(win_style.0 & !WS_MINIMIZEBOX.0);
    }
    // 不进任务栏的窗口最小化之后无处还原：工具窗没有任务栏按钮，系统按老式图标化把它
    // 缩成桌面左下角一小截标题栏。除非应用接管成「最小化即隐藏」（托盘唤起），否则
    // 不给最小化——能力位跟着样式走（`push_window_state`），自绘标题栏的按钮随之隐藏。
    if cfg.skip_taskbar && !hide_on_minimize {
        win_style = WINDOW_STYLE(win_style.0 & !WS_MINIMIZEBOX.0);
    }
    // 指定位置直接交给建窗：之后的 DPI 校正按 `GetDpiForWindow` 取的就是**那块**屏的 DPI，
    // 比建在默认位置再挪过去少一次跨屏缩放。
    let (x, y) = cfg.position.unwrap_or((CW_USEDEFAULT, CW_USEDEFAULT));

    // 顶层窗口的 hWndParent 参数就是 owner：始终浮在它上方、随它最小化、不占任务栏。
    let hwnd = match CreateWindowExW(
        ex_style,
        CLASS_NAME,
        PCWSTR(title.as_ptr()),
        win_style,
        x,
        y,
        phys_w,
        phys_h,
        owner,
        None,
        Some(hinst),
        Some(state_ptr as *const c_void),
    ) {
        Ok(h) => h,
        Err(e) => {
            // 创建失败不会触发 WM_DESTROY，需手动回收已装箱的 WindowState，
            // 避免泄漏（含其 GDI 资源）。成功路径下所有权已转移给 HWND。
            drop(Box::from_raw(state_ptr));
            eprintln!("[windui] CreateWindowExW 失败: {e:?}");
            return None;
        }
    };

    // 登记进活动窗口表：消息循环据此驱动帧，`WM_DESTROY` 据此判断是不是最后一个窗口。
    // 放在 CreateWindowExW **返回之后**而非 WM_NCCREATE 里：创建期间的消息还够不到消息
    // 循环，而创建失败的那条路径上根本没有窗口需要注销。
    register_window(hwnd, cfg.single.clone());

    // 无边框标记要赶在下面的 DPI 校正**之前**：那次 `SetWindowPos` 会经 `WM_GETMINMAXINFO`
    // 按最小尺寸钳制，标记还没置时最小尺寸按带框口径算（多出标题栏与边框），`min_size`
    // 与初始尺寸相同的无边框窗就被撑大一圈——正是 `frame_size_for_client` 要修的症状。
    if cfg.frameless {
        if let Some(s) = state_from(hwnd) {
            s.frameless = true;
        }
    }

    // 自定义窗口图标，覆盖窗口类那份（`register_window_class` 从 exe 资源取的）。
    // 放在 register_window 之后：这时 WindowState 已经挂在 HWND 上，HICON 才存得进去。
    if let Some(src) = &cfg.icon {
        if let Some(state) = state_from(hwnd) {
            state.icon_src = Some(src.clone());
        }
        apply_window_icon(hwnd, src);
    }

    // 用实际窗口 DPI 设置内容缩放（可能与系统 DPI 不同，如多显示器）。
    let dpi = GetDpiForWindow(hwnd);
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    // 不可缩放的无边框窗补上 `WS_POPUP` 位：overlapped 窗口与带 `WS_THICKFRAME` 的窗口都受
    // 系统最小尺寸 `SM_CXMIN` / `SM_CYMIN` 钳制（100% 下约 36 高，随 DPI 放大），且
    // `WM_GETMINMAXINFO` 压不下去——30 高的无边框条会被撑高。弹出式且无粗边框时没有这道
    // 下限。`WS_CAPTION` 刻意留着：去掉它 DWM 只给弹出菜单那种窄浅阴影（Win11 实测），
    // 留着则阴影与普通无边框窗逐像素一致；标题栏本就被 `WM_NCCALCSIZE` 消掉，不显示。
    // 可缩放的无边框窗必须保留 `WS_THICKFRAME`（拖边缩放、Aero 吸附），这道下限绕不开。
    //
    // 建窗**之后**才补：`CW_USEDEFAULT` 只对 overlapped 窗口生效，弹出式建窗会落到 (0,0)，
    // 丢掉系统默认摆放。建窗时的尺寸已被钳过，所以下面要按目标尺寸再设一次。
    let popup = cfg.frameless && !cfg.resizable;
    if popup {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        SetWindowLongPtrW(hwnd, GWL_STYLE, (style | WS_POPUP.0) as _);
    }
    // 实际 DPI 与系统估算不一致时，按真实 scale 校正窗口物理尺寸（在显示前，无 state 借用）。
    if (scale - init_scale).abs() > 0.01 || popup {
        let (w, h) =
            frame_size_for_client(cfg.width, cfg.height, scale, dpi, cfg.frameless, ex_style);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
        );
    }
    if let Some(s) = state_from(hwnd) {
        s.handler.set_scale(scale);
    }
    // 初始状态推一次。不能只等 `WM_SIZE`：那条消息在窗口显示前不一定来过，而首次事件
    // 分发（乃至首帧绘制）可能早于它——那时宿主读到的还是建窗配置推导出的猜测值。
    push_window_state(hwnd);

    // GPU 后端选择：`cfg.renderer` 想要 GPU（或调试环境变量 WINDUI_D2D=1 强制）时，
    // 尝试用 Direct2D 后端替换软后端。try_create 需要已就绪的 HWND 与客户区尺寸，
    // 故在窗口创建并完成尺寸校正后切换。离屏截图走 run_offscreen，根本不到此处。
    //
    // 两处失败对 `Renderer::Auto` 都退软后端（绝不 panic）、对 `Renderer::Gpu` 都终止：
    //   RDP 远程会话  —— flip-model swapchain 在远程桌面不可用，物理上给不了 GPU；
    //   设备创建失败  —— 无可用适配器。
    // Gpu 之所以终止而非回退，是因为它的用途就是"拿不到 GPU 要告诉我"；静默换一条路
    // 会让基于它做的验证失去意义。
    #[cfg(feature = "d2d")]
    {
        let env_force = std::env::var("WINDUI_D2D").is_ok_and(|v| v != "0" && !v.is_empty());
        let is_remote = GetSystemMetrics(SM_REMOTESESSION) != 0;
        let want = renderer.wants_gpu() || env_force;
        assert!(
            !(renderer.requires_gpu() && is_remote),
            "Renderer::Gpu 要求 GPU 渲染，但当前是 RDP 远程会话——flip-model swapchain \
             在远程桌面不可用。需要自动回退请改用 Renderer::Auto"
        );
        if crate::render::prof::enabled() {
            crate::render::prof::log(&format!(
                "[windui] 后端选择: cfg={renderer:?} env_force={env_force} remote={is_remote} want_d2d={}",
                want && !is_remote
            ));
        }
        if want && !is_remote {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let (cw, ch) = (rc.right - rc.left, rc.bottom - rc.top);
            match d2d::try_create(hwnd, cw, ch) {
                Some(b) => {
                    if let Some(s) = state_from(hwnd) {
                        s.backend = Box::new(b);
                        s.handler.set_active_renderer(ActiveRenderer::Direct2D);
                    }
                }
                None => {
                    assert!(
                        !renderer.requires_gpu(),
                        "Renderer::Gpu 要求 GPU 渲染，但 D2D 设备创建失败。\
                         需要自动回退请改用 Renderer::Auto"
                    );
                    crate::render::prof::log("[windui] D2D 设备创建失败，回退软渲染（Skia）");
                }
            }
        }
    }

    // 居中窗口：有 owner（或发起开窗的窗口）就居中在它上面（对话框该出现在它所属的窗口
    // 中央，而不是主屏中央——主窗在副屏时尤其明显），再钳进那块显示器的工作区；
    // 都没有（主窗、托盘开的窗口）就居中在鼠标所在的显示器上。指定了位置就以位置为准。
    if cfg.centered && cfg.position.is_none() {
        let mut rc = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rc);
        let win_w = rc.right - rc.left;
        let win_h = rc.bottom - rc.top;
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (x, y) = match owner.or(origin) {
            Some(o) => {
                let mut orc = RECT::default();
                let _ = GetWindowRect(o, &mut orc);
                let mut x = orc.left + (orc.right - orc.left - win_w) / 2;
                let mut y = orc.top + (orc.bottom - orc.top - win_h) / 2;
                let mon = MonitorFromWindow(o, MONITOR_DEFAULTTONEAREST);
                if GetMonitorInfoW(mon, &mut mi).as_bool() {
                    let w = mi.rcWork;
                    x = x.min(w.right - win_w).max(w.left);
                    y = y.min(w.bottom - win_h).max(w.top);
                }
                (x, y)
            }
            None => {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
                if GetMonitorInfoW(mon, &mut mi).as_bool() {
                    let w = mi.rcWork;
                    (
                        w.left + (w.right - w.left - win_w) / 2,
                        w.top + (w.bottom - w.top - win_h) / 2,
                    )
                } else {
                    (
                        (GetSystemMetrics(SM_CXSCREEN) - win_w) / 2,
                        (GetSystemMetrics(SM_CYSCREEN) - win_h) / 2,
                    )
                }
            }
        };
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            0,
            0,
            SWP_NOZORDER | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }

    // 模态：禁用 owner 的输入直到本窗口关闭（见 `release_modal_owner`）。系统对被禁用
    // 的 owner 自带行为：点它会激活并闪一下最前面那个归属窗口，不用我们写。
    if cfg.modal {
        if let Some(o) = owner {
            let _ = EnableWindow(o, false);
            if let Some(s) = state_from(hwnd) {
                s.modal_owner = Some(o);
            }
        }
    }

    // 注册触摸窗口：触摸以 WM_TOUCH 原始点递送（禁用系统手势；消费后无重复鼠标提升）。
    let _ = RegisterTouchWindow(hwnd, REGISTER_TOUCH_WINDOW_FLAGS(0));

    // 接收文件拖放：拖入文件后以 WM_DROPFILES 递送路径 + 落点。
    DragAcceptFiles(hwnd, true);
    // 以管理员身份运行时，UIPI 会拦下来自普通权限进程（资源管理器、桌面）的这三条消息，
    // 拖进来的文件就石沉大海——放行它们。非提权进程调这个是空操作。
    // WM_COPYGLOBALDATA（0x0049）是 Shell 递送 HDROP 数据用的内部消息，windows crate 没有常量。
    const WM_COPYGLOBALDATA: u32 = 0x0049;
    for msg in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
        let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None);
    }
    // 同理放行 shell 重启广播：它由中完整性的 explorer.exe 发出，我们若以管理员身份
    // 运行，UIPI 会默默拦下——表现为「平时好好的，只有提权跑的时候图标恢复不了」，
    // 是那种只在部分用户机器上复现、极难查的形态。非提权进程调这个是空操作。
    let taskbar_created = tray::taskbar_created_msg();
    if taskbar_created != 0 {
        allow_taskbar_created(hwnd, taskbar_created);
    }

    // 注册周期定时器（on_interval）：timer id 从 1 起，靠 WM_TIMER 派发。
    if let Some(s) = state_from(hwnd) {
        for (i, d) in s.handler.intervals().iter().enumerate() {
            let ms = (d.as_millis() as u32).max(1);
            let _ = SetTimer(Some(hwnd), i + 1, ms, None);
        }
    }

    // 无边框窗口（标记已在建窗后立即置上）：扩展 DWM 边框保留窗口投影，并触发非客户区
    // 重算（SWP_FRAMECHANGED → WM_NCCALCSIZE 让客户区铺满整窗）。
    if cfg.frameless {
        let margins = MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 1,
            cyBottomHeight: 0,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        // 圆角：显式声明，与 Win11 系统其余窗口一致。
        //
        // 不依赖 DWM 默认策略：本窗口保留着标题栏样式位（非客户区是靠 WM_NCCALCSIZE
        // 消掉的；不可缩放的还加了 WS_POPUP，见建窗处），这类窗口在 Win11 上**通常**默认
        // 就是圆角——但自定义 NCCALCSIZE 之后该默认是否仍成立并无明确保证，显式声明
        // 比赌默认行为可靠。
        //
        // 无版本判断也是刻意的：该属性是 Win11（build 22000+）才有的，旧系统上 DWM
        // 不认识这个属性号，返回 E_INVALIDARG——我们在此丢弃它，正好得到想要的降级
        // （Win10 本就没有圆角窗口一说）。属性号 33 在 Win10 上无任何合法属性占用，
        // 不存在误设成别的属性的风险，故无需 GetVersionEx 分支。
        let pref = match cfg.window_corner {
            crate::platform::WindowCorner::Round => DWMWCP_ROUND,
            crate::platform::WindowCorner::Small => DWMWCP_ROUNDSMALL,
            crate::platform::WindowCorner::Square => DWMWCP_DONOTROUND,
        };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const c_void,
            // 用 size_of_val 而非写死类型名：尺寸与指针由同一个绑定推导，
            // 日后有人改 `pref` 的类型时不会留下静默失配的尺寸参数。
            size_of_val(&pref) as u32,
        );
        // `WindowOutline::Off`：Win11 上 DWM 会在客户区之上画一道 1px 边框，自绘的外框关掉了
        // 它还在——「不要这圈线」得连它一起去掉。DWMWA_COLOR_NONE 即不画边框。
        //
        // 只在 Off 时设，别的策略不碰：该属性只能 Set 不能 Get，读不回原值；虽有
        // `DWMWA_COLOR_DEFAULT` 可恢复系统默认，没必要在用户没要求时改写它。外框策略建窗后
        // 不再变，所以这里一次设定即可。Win10 不认这个属性，返回 E_INVALIDARG，照样丢弃——
        // 那里的外框本来就是宿主自画、Off 已经关掉了。
        if cfg.window_outline == crate::platform::WindowOutline::Off {
            let none = DWMWA_COLOR_NONE;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &none as *const _ as *const c_void,
                size_of_val(&none) as u32,
            );
        }
        // 外框由谁画：问 DWM 认不认"可见边框厚度"这个属性。认（Win11，22000 起）就说明
        // 它会在客户区之上给所有窗口画 1px 边框；不认（Win10，含 Server 2022、LTSC）查询
        // 失败——那里没有任何边框：普通窗口那条边画在非客户区里，而我们把非客户区整个
        // 消掉了，阴影又可能被「在窗口下显示阴影」关掉，窗口与桌面连成一片，故改由宿主
        // 自己画。
        //
        // 只看查询成败、不看厚度值：建窗时窗口还没显示，Win11 此刻答的厚度是否可靠没有
        // 保证，答 0 就会在 DWM 的边框上再叠一层自画的线。也不拿上面圆角属性设没设成来判、
        // 不查版本号：问的就是"DWM 这一代画不画边框"，圆角那条哪天改了条件不受牵连。
        let mut thickness = 0u32;
        let dwm_border = DwmGetWindowAttribute(
            hwnd,
            DWMWA_VISIBLE_FRAME_BORDER_THICKNESS,
            &mut thickness as *mut _ as *mut c_void,
            size_of_val(&thickness) as u32,
        )
        .is_ok();
        if let Some(s) = state_from(hwnd) {
            s.self_outline = !dwm_border;
        }
        push_window_state(hwnd);
        // 建窗中的外框重算也会激活窗口；必须留到 show_window 按配置决定是否激活。
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
        );
    }

    Some(hwnd)
}

/// 显示窗口。与创建分开：主窗要照顾 `start_hidden`，子窗建好即显。
unsafe fn show_window(hwnd: HWND) {
    let activate = state_from(hwnd).is_none_or(|s| s.activate_on_show);
    let _ = ShowWindow(hwnd, if activate { SW_SHOW } else { SW_SHOWNOACTIVATE });
    let _ = UpdateWindow(hwnd);
}

/// 模态对话框关闭：把 owner 的输入还回去并激活它。幂等（取走即清）。
///
/// 必须在 `DestroyWindow` **之前**：销毁过程中系统会先把激活态交给下一个可用的顶层
/// 窗口，owner 若还禁用着就轮不到它，焦点会跳到别的应用去。
unsafe fn release_modal_owner(hwnd: HWND) {
    let owner = state_from(hwnd).and_then(|s| s.modal_owner.take());
    if let Some(o) = owner {
        if IsWindow(Some(o)).as_bool() {
            let _ = EnableWindow(o, true);
            let _ = SetActiveWindow(o);
        }
    }
}

/// 应用发起的关窗（`WM_CLOSE` 放行、`ctx.request_close()`）统一走这里：先还 owner，
/// 再销毁。直接 `DestroyWindow` 的路径见 `WM_DESTROY` 里的兜底。
unsafe fn destroy_window(hwnd: HWND) {
    release_modal_owner(hwnd);
    let _ = DestroyWindow(hwnd);
}

unsafe fn run_windowed(
    mut cfg: WindowConfig,
    handler: Box<dyn AppHandler>,
    waker: Option<std::sync::Arc<crate::sync::WakerShared>>,
    single: Option<crate::single_instance::SingleInstance>,
) -> bool {
    let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

    let hmodule = GetModuleHandleW(None).expect("GetModuleHandleW 失败");
    let hinst = HINSTANCE(hmodule.0);
    register_window_class(hinst);

    // 常驻模式：不建主窗，直接进消息循环。窗口日后由托盘/热键回调按需建出，
    // 关掉即销毁——渲染资源随 `WindowState` 的 drop 归还，这正是本模式的全部意义。
    RESIDENT.with(|r| r.set(cfg.resident));
    IME_INTERRUPT.with(|p| p.set(cfg.ime_interrupt));
    IME_INLINE.with(|p| p.set(cfg.ime_inline));
    let hwnd = if cfg.resident {
        None
    } else {
        Some(create_window(hinst, &cfg, handler, cfg.renderer, None, None).expect("主窗口创建失败"))
    };

    // App 级消息宿主：托盘、全局热键、跨线程唤醒的落点。它们的生命周期属于应用而非
    // 某个窗口，故都挂到这个不可见窗口上（见 `AppHost`）。
    //
    // 渲染后端常驻模式下取自 `cfg`：正常路径是"子窗沿用主窗那次的选择"，而这里没有
    // 主窗可沿用，配置本身就是唯一的来源。
    create_app_host(hinst, hwnd, cfg.renderer);
    let host_hwnd = app_host_hwnd();
    if cfg.resident && host_hwnd.0.is_null() {
        // 常驻模式下宿主窗口是唯一的落点：建不起来就既没有托盘也没有热键，进程会成为
        // 一个谁也看不见、谁也关不掉的僵尸。正常模式还有主窗兜底，故只在这里退出。
        eprintln!("[windui] 常驻模式启动失败：App 级消息宿主未能创建，进程退出");
        return false;
    }

    // 全局热键（若配置）：注册到 App 级宿主，状态存入 AppHost（drop 时自动注销）。
    // 注册失败不阻止启动——热键是全局独占资源，被占用是常态而非异常。
    if !cfg.hotkeys.is_empty() {
        let hs = hotkey::HotkeyState::register(host_hwnd, std::mem::take(&mut cfg.hotkeys));
        if let Some(h) = app_host() {
            h.hotkeys = Some(hs);
        }
    }

    // 系统托盘图标（若配置）：回调消息发往 App 级宿主，状态存入 AppHost（drop 时清理）。
    if let Some(t) = cfg.tray.take() {
        if let Some(ts) = tray::install(host_hwnd, t) {
            if let Some(h) = app_host() {
                h.tray = Some(ts);
            }
        }
    }

    // 应用级周期回调（`App::on_interval`）：常驻模式下没有主窗可挂定时器，改挂本宿主。
    // 非常驻时这张表是空的——那些回调已经交给主窗的 `UiHost`，由 `create_window` 注册。
    // id 从 1 起，与 `create_window` 给主窗编号的方式一致。
    for (i, d) in crate::app::app_interval_durations().iter().enumerate() {
        let ms = (d.as_millis() as u32).max(1);
        SetTimer(Some(host_hwnd), i + 1, ms, None);
    }

    // 跨线程唤醒：投向 App 级宿主而非某个窗口——绑在窗口上的话，那个窗口一关，后台
    // 线程的唤醒就静默丢失，通道数据再也不上屏。此前积压的 wake 会在绑定时立即补发。
    if let Some(w) = &waker {
        w.bind(Box::new(Win32Wake {
            hwnd: host_hwnd.0 as isize,
        }));
    }

    // 单实例首实例：建 message-only 窗口接收二次实例 argv（UI 线程切页 + 激活主窗口）。
    // 常驻模式传 0：没有主窗可激活，那一步在 `single_instance::win::activate` 里自行跳过，
    // argv 转发与回调照常——二次实例该做什么由应用自己在回调里决定。
    if let Some(si) = single {
        let main = hwnd.map(|h| h.0 as isize).unwrap_or(0);
        crate::single_instance::install_listener(&si.app_id, main, si.on_second);
    }

    // 启动即隐藏：常驻托盘类应用不该在启动时闪一下窗口。此处**不调用 ShowWindow**，
    // 窗口保持初始的不可见态，等托盘点击或全局热键送来 WindowOp::Show。
    if let Some(hwnd) = hwnd {
        if !cfg.start_hidden {
            show_window(hwnd);
        }
    }

    // 常驻模式的「启动即开窗」（`App::start_window`）：请求已由 `launch` 排在旁路队列上，
    // 这里取走建出来。必须在进循环**之前**——队列的其余消费点都挂在托盘 / 热键消息上，
    // 而那两样要等用户动手才来，请求会一直躺着，表现为"双击图标没反应"。
    //
    // 非常驻时这条是空转：那条路的窗口是上面那个主窗，队列里什么都没有。
    if cfg.resident {
        open_callback_windows();
    }

    run_message_loop();

    // 销毁 App 级宿主：触发托盘图标 NIM_DELETE 与全局热键注销。放在消息循环之后——
    // 托盘与热键要活过所有窗口（常驻托盘类应用正是"窗口都关了仍在跑"）。
    destroy_app_host();

    // 消息循环结束后立即显式释放 GPU 共享设备链（D3D11/DXGI/D2D/DWrite COM 对象）。
    // 推迟到线程析构才 Release 会触发 GPU 命令队列排空 + DWrite 字体缓存全局清理，
    // 实测延迟可达 3–4 秒；此处提前释放可规避该问题。
    #[cfg(feature = "d2d")]
    let _ = d2d::release_shared_device();
    true
}

/// 帧截止的上限（ms）：控件自报的"下次才需要"再长也不超过这个。
///
/// 兜底，不是配速。控件报得过长（或算错）时，界面顶多迟钝 5 秒而不是永远冻住；
/// 代价是最坏情况下每 5 秒一次空唤醒，可以忽略。光标那点周期（≤1.1s）够不着它。
const MAX_FRAME_DELAY_MS: u128 = 5_000;
/// 帧截止小于等于这个值才提升系统定时器分辨率（见 `TimerResolution`）。
/// 约两个默认 tick（15.6ms）：超过这个尺度，等待被 tick 向上取整的误差已不影响观感。
const HIRES_MAX_MS: u128 = 32;

/// 提升系统定时器分辨率到 1ms 的 RAII 守卫。Drop 时 `timeEndPeriod` 归还，
/// 覆盖 panic 展开与所有 return 路径，避免进程级 1ms 分辨率泄漏（影响系统电源）。
struct TimerResolution;
impl TimerResolution {
    fn raise() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        TimerResolution
    }
}
impl Drop for TimerResolution {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

/// 消息循环：无动画时阻塞至下一条消息（零 CPU）；有动画时按**帧截止时间**配速——
/// 唤醒后只要距上帧到了截止就重绘一帧，故连续输入下不会超刷新率空转，拖动时也不会
/// 饿死动画。最小化/隐藏时不参与配速，避免空转。
///
/// 截止 = `max(刷新率间隔, 各窗口自报的下次变化时刻)`。前者是上界，后者是下界：控件说
/// "我 530ms 后才变"（方波光标）就真的睡到那时，而不是按刷新率把同一幅画面重画 31 遍。
/// 见 [`AppHandler::next_frame_delay_ms`](crate::platform::AppHandler::next_frame_delay_ms)。
///
/// 已知限制：OS 驱动的模态循环（窗口拖拽/缩放、系统菜单跟踪）期间本循环不执行，
/// 动画会暂停至用户释放——单窗口小工具可接受；如需模态期间也动画，需补 WM_TIMER 兜底。
unsafe fn run_message_loop() {
    let mut msg = MSG::default();
    let mut last_frame = std::time::Instant::now();
    // 仅动画期间持有（提升定时器分辨率），空闲时 None 由 Drop 归还，省电。
    let mut hires: Option<TimerResolution> = None;
    // 动画帧间隔（ms），按当前窗口集合里最快的那块屏采样。缓存到窗口集合变化为止：
    // 每轮都采样要对每个窗口 GetDC + GetDeviceCaps，那是白付的开销。
    let mut frame_ms = frame_interval_ms(&live_windows());
    let mut live_count = LIVE_WINDOWS.with(|w| w.borrow().ids().len());
    loop {
        // 每轮取一次快照：上一轮的 UpdateWindow 可能已经销毁了某个窗口。
        let windows = live_windows();
        if windows.len() != live_count {
            live_count = windows.len();
            frame_ms = frame_interval_ms(&windows);
        }
        // 需要按帧驱动的窗口：最小化**或隐藏**的跳过（画了也看不见，只是空转）。
        //
        // 隐藏这一条尤其要紧：托盘常驻应用「关窗即隐藏」后进程还活着，窗口里若留着一个
        // 聚焦的输入框，光标闪烁会一直请求续帧——于是不可见的窗口按刷新率白烧 CPU，
        // 用户只看得到风扇转。可见性必须在这里问，宿主自己不知道自己是不是被 order 走了。
        let pending: Vec<HWND> = windows
            .into_iter()
            .filter(|&h| {
                IsWindowVisible(h).as_bool()
                    && !IsIconic(h).as_bool()
                    && state_from(h)
                        .map(|s| s.handler.wants_animation())
                        .unwrap_or(false)
            })
            .collect();
        let animating = !pending.is_empty();
        if animating {
            // 本轮的帧截止：不早于刷新率间隔（上界，不超 60/120fps），也不早于所有窗口
            // 自报的"下次画面变化"时刻（下界，见 `AppHandler::next_frame_delay_ms`）。
            //
            // 取各窗口的**最小值**：只要还有一个窗口在连续动画，整条循环就回到满帧配速。
            // 这条循环是共享的，按最慢的那个配速会让别的窗口掉帧。
            let ask = pending
                .iter()
                .filter_map(|&h| state_from(h).map(|s| s.handler.next_frame_delay_ms() as u128))
                .min()
                .unwrap_or(0);
            let due = frame_ms.max(ask.min(MAX_FRAME_DELAY_MS));
            // 提升定时器分辨率到 1ms：否则 MsgWait 超时被默认 ~15.6ms tick 向上取整，
            // 16ms 等待常变成 ~31ms → 实测掉到 ~30fps。
            //
            // 只在真按帧配速时才提：1ms 分辨率是**进程级**的开销（拖低整机空闲功耗），
            // 而截止在几百毫秒开外时（方波光标半周期才翻一次面）多等半个 tick 没人看得出。
            if due <= HIRES_MAX_MS {
                if hires.is_none() {
                    hires = Some(TimerResolution::raise());
                }
            } else {
                hires = None;
            }
            // 等待输入，至多到下一帧截止；零句柄，仅作可被输入中断的定时等待。
            let elapsed = last_frame.elapsed().as_millis();
            let wait = due.saturating_sub(elapsed).min(u32::MAX as u128) as u32;
            MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            // 非阻塞排空所有待处理消息。
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return; // hires 的 Drop 归还定时器分辨率
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // 到达帧截止才推进一帧（与唤醒原因解耦，保证 ≤刷新率且不冻结）。
            //
            // 门槛用 `due` 而非 `frame_ms`：被别的消息（鼠标移动、定时器）提前唤醒时，
            // 若还没到画面该变的那一刻就不该白画一帧——那正是"拖着鼠标经过窗口时
            // 光标窗口跟着满帧空转"的来源。
            if last_frame.elapsed().as_millis() >= due {
                for h in pending {
                    // 上一轮 PeekMessage 排空期间该窗口可能已被销毁（点了自己的关闭
                    // 按钮），`pending` 是那之前的快照，故逐个复核仍然有效。
                    if !IsWindow(Some(h)).as_bool() {
                        continue;
                    }
                    // 只失效宿主预计要重画的那块：`BeginPaint` 的 rcPaint 随之收窄，
                    // 上传也就只需那几行（见 `SkiaBackend::paint`）。宿主临时升级整窗时
                    // 由它自己在 paint 里补一次整窗失效，不会漏画。
                    let dmg = state_from(h).and_then(|s| s.handler.pending_damage());
                    match dmg {
                        Some(r) => {
                            let rc = RECT {
                                left: r.x,
                                top: r.y,
                                right: r.right(),
                                bottom: r.bottom(),
                            };
                            let _ = InvalidateRect(Some(h), Some(&rc), false);
                        }
                        None => {
                            let _ = InvalidateRect(Some(h), None, false);
                        }
                    }
                    let _ = UpdateWindow(h);
                }
                last_frame = std::time::Instant::now();
            }
        } else {
            // 无动画：归还定时器分辨率，阻塞至下一条消息（零 CPU 空闲）。
            hires = None;
            let r = GetMessageW(&mut msg, None, 0, 0);
            if !r.as_bool() {
                return; // WM_QUIT(0) 或错误(-1)
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            last_frame = std::time::Instant::now(); // 进入动画时从此刻起算首帧
        }
    }
}

/// 动画帧间隔（ms）：取各窗口所在显示器中**最短**的那个间隔（最高刷新率）。
///
/// 取最短而非平均或最长：这是一条共享的循环，间隔就是所有窗口的公共上限。按慢屏配速会
/// 让快屏上的窗口掉帧，而按快屏配速只是让慢屏窗口多收几次 `InvalidateRect`——那些多余的
/// 帧被脏区系统挡掉，代价远小于掉帧。窗口集合为空时返回默认 60fps 的间隔。
unsafe fn frame_interval_ms(windows: &[HWND]) -> u128 {
    windows
        .iter()
        .map(|&h| window_frame_interval_ms(h))
        .min()
        .unwrap_or(1000 / 60)
}

/// 单个窗口的动画帧间隔（ms）= 1000 / 目标帧率。目标帧率取窗口所在显示器刷新率，
/// 上限 60（默认）；刷新率 <60（如 50Hz 面板）则回退到实际值；查询失败按 60 处理。
unsafe fn window_frame_interval_ms(hwnd: HWND) -> u128 {
    let hdc = GetDC(Some(hwnd));
    let hz = if hdc.is_invalid() {
        0
    } else {
        let v = GetDeviceCaps(Some(hdc), VREFRESH);
        let _ = ReleaseDC(Some(hwnd), hdc);
        v
    };
    // VREFRESH 返回 0 或 1 表示"硬件默认"（未知）→ 视为 60；否则跟随显示器刷新率
    // （高刷屏吃到 120/144Hz，局部重绘已让每帧足够廉价）。上限 240 兜底异常驱动值。
    let fps = if hz <= 1 { 60 } else { hz.min(240) };
    (1000 / fps.max(1)) as u128
}

/// 只有系统的 UIA 根对象请求（`UiaRootObjectId`）才返回 `true`。
///
/// 其余 `WM_GETOBJECT` 对象 id（尤其是 MSAA 的 `OBJID_CLIENT`）必须原样落到 `DefWindowProcW`，
/// 所以这里刻意做精确比较而不是区间判断。按文档 lParam 是 32 位对象 id，先截成 `i32` 再比，
/// 64 位下高位不干净时也不会误判。
fn is_uia_root_object(lparam: LPARAM) -> bool {
    lparam.0 as i32 == windows::Win32::UI::Accessibility::UiaRootObjectId
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // 记录当前 HWND，供 PickDialog 在事件回调中读取并注入为父窗口句柄。
    ACTIVE_HWND.with(|h| h.set(hwnd.0 as isize));
    match msg {
        WM_NCCREATE => {
            // 取出 CreateWindow 传入的 WindowState 指针并挂到 HWND
            let cs = lparam.0 as *const CREATESTRUCTW;
            if !cs.is_null() {
                // `as _`：32 位目标上此 API 收 i32，理由同 `app_host_proc`（#17）。
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as _);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        accessibility::WM_APP_ACCESSIBILITY => handle_accessibility_request(hwnd, lparam),
        windows::Win32::UI::WindowsAndMessaging::WM_GETOBJECT if is_uia_root_object(lparam) => {
            // 构造根 provider 之前先确认窗口状态还在；随后释放 WindowState 借用，
            // 再调用系统的 UIA 交接函数。
            if state_from(hwnd).is_none() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let provider = accessibility::root_provider(hwnd);
            // SAFETY: `hwnd` 存活且归本线程所有，`wparam`/`lparam` 是原样的 WM_GETOBJECT
            // 参数，`provider` 活过这次调用；借用让 COM 引用撑过整个交接。
            UiaReturnRawElementProvider(hwnd, wparam, lparam, &provider)
        }
        WM_PAINT => {
            if let Some(state) = state_from(hwnd) {
                state.paint(hwnd);
            }
            // 焦点文本控件的光标是**绘制时**才算出来的：输入法相关的同步放在绘制之后，
            // 读到的才是本帧的值。
            sync_ime(hwnd, true);
            // 帧路径也消费意图，理由与顺序见 `apply_frame_effects`。
            apply_frame_effects(hwnd);
            LRESULT(0)
        }
        // 交互缩放中系统把「将要变成的窗口矩形」交给我们改：按固定宽高比修正后写回。
        // 约束的是**客户区**比例，故以此刻的窗口 / 客户区之差为非客户区增量（无边框窗口为 0）。
        // 返回 TRUE 表示已处理。最大化 / 还原不走这条消息，比例不管它们。
        WM_SIZING => {
            let aspect = state_from(hwnd).and_then(|s| s.aspect);
            let rc = lparam.0 as *mut RECT;
            if let (Some(aspect), false) = (aspect, rc.is_null()) {
                let (mut wr, mut cr) = (RECT::default(), RECT::default());
                if GetWindowRect(hwnd, &mut wr).is_ok() && GetClientRect(hwnd, &mut cr).is_ok() {
                    let nc = (
                        (wr.right - wr.left) - (cr.right - cr.left),
                        (wr.bottom - wr.top) - (cr.bottom - cr.top),
                    );
                    let r = &mut *rc;
                    let (l, t, rr, b) = super::constrain_aspect_rect(
                        (r.left, r.top, r.right, r.bottom),
                        wparam.0 as u32,
                        aspect,
                        nc,
                    );
                    (r.left, r.top, r.right, r.bottom) = (l, t, rr, b);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_GETMINMAXINFO => {
            // 限制窗口尺寸：把逻辑 dp 的下限 / 上限按当前 DPI 换算为物理像素，下限写
            // ptMinTrackSize，上限写 ptMaxTrackSize（拖拽缩放）与 ptMaxSize（最大化）。
            // 无边框窗口外框≈客户区，直接用 client×scale；带框窗口经 AdjustWindowRect 计入边框。
            if let Some(state) = state_from(hwnd) {
                let limited =
                    state.min_w > 0 || state.min_h > 0 || state.max_w > 0 || state.max_h > 0;
                if limited {
                    let dpi = GetDpiForWindow(hwnd).max(96);
                    let scale = dpi as f32 / 96.0;
                    let ex_style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
                    let frame = |w: i32, h: i32| {
                        frame_size_for_client(w, h, scale, dpi, state.frameless, ex_style)
                    };
                    let (min_w, min_h) = (state.min_w, state.min_h);
                    let (max_w, max_h) = (state.max_w, state.max_h);
                    let mmi = lparam.0 as *mut MINMAXINFO;
                    if !mmi.is_null() {
                        let (pw, ph) = frame(min_w, min_h);
                        if min_w > 0 && pw > 0 {
                            (*mmi).ptMinTrackSize.x = pw;
                        }
                        if min_h > 0 && ph > 0 {
                            (*mmi).ptMinTrackSize.y = ph;
                        }
                        // 上限按轴生效：0 的那个轴保持系统给的默认（不限）。
                        let (xw, xh) = frame(max_w, max_h);
                        if max_w > 0 {
                            (*mmi).ptMaxTrackSize.x = xw;
                            (*mmi).ptMaxSize.x = xw.min((*mmi).ptMaxSize.x);
                        }
                        if max_h > 0 {
                            (*mmi).ptMaxTrackSize.y = xh;
                            (*mmi).ptMaxSize.y = xh.min((*mmi).ptMaxSize.y);
                        }
                    }
                    return LRESULT(0);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SHOWWINDOW => {
            // 显隐转换的真值推送，一条消息收口一切显隐来源（框架 op、hide_on_minimize 的
            // SW_HIDE、用户经任务栏 / 快捷键的显隐）——它们最终都经过 ShowWindow。
            //
            // ⚠️ 这是**前置**消息（"about to be hidden or shown"）：WS_VISIBLE 位要等
            // DefWindowProcW 处理完才翻转，臂内 IsWindowVisible 读到的还是旧值——
            // 直接推 live 值等于没修（hide 方向推的还是 true，热键「露着就收起」依旧
            // 无反应）。visible 从 wparam 合成：lparam==0 来自 ShowWindow；lparam 为
            // SW_PARENTCLOSING/OPENING（1/3）时 owner 最小化/还原连带藏/显本窗（owned/
            // modal 子窗会遇到），这两档 wparam 同样给出转换后的新可见性；唯独
            // SW_OTHERZOOM/UNZOOM（2/4，MDI 被别窗盖住，窗口并未真藏）可见性不变，
            // 保持 live 读。maximized/minimized/能力位不受显隐影响，此刻仍是真值
            //（min/max 转换随后必有 WM_SIZE 推送收敛）。
            //
            // 缺口的由来：此前常规推送点只有建窗与 WM_SIZE（热键臂还有一处，等价于
            // WM_SIZE 语义）。hide_on_minimize 在 WM_SIZE 里
            // 推送完 minimized=true 之后立即 SW_HIDE，从此 visible 恒真——热键「露着就
            // 收起、藏着就唤起」恒走隐藏分支毫无反应（设计调研发现，见
            // docs/roadmap-three-designs.md §3）。
            let mut st = read_window_state(hwnd);
            if matches!(lparam.0, 0 | 1 | 3) {
                st.visible = wparam.0 != 0;
            }
            push_window_state_with(hwnd, st);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SIZE => {
            // 状态推送在最小化早退**之前**：最小化本身就是一次状态变化，跳过它，
            // 宿主眼里窗口就永远没最小化过。
            push_window_state(hwnd);
            // 最小化（客户区 0×0）：无可见内容，跳过 resize/重绘，避免 1×1 无效缓冲。
            if wparam.0 as u32 == SIZE_MINIMIZED {
                // 收进托盘：最小化**已经发生**，这里再把窗口藏掉，任务栏按钮随之消失。
                //
                // 放在这条消息上而不是拦下最小化请求，是因为最小化的来源不止自绘标题栏
                // 那颗按钮：系统标题栏、任务栏点击、Win+Down、Alt+Space 菜单都能触发，
                // 而它们根本不经过核心层的 WindowOp。代价是会闪一下最小化动画。
                let hide = state_from(hwnd).is_some_and(|s| s.handler.hide_on_minimize());
                if hide {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                return LRESULT(0);
            }
            // 客户区变化：通知后端调整缓冲（D2D 需 ResizeBuffers；Skia 为懒建无副作用），
            // 再重绘。lParam 低/高字为新客户区宽/高（物理像素）。
            let w = (lparam.0 & 0xffff) as i32;
            let h = ((lparam.0 >> 16) & 0xffff) as i32;
            if let Some(state) = state_from(hwnd) {
                state.backend.resize(w, h);
                if state.in_size_move {
                    // 拖拽缩放中：异步重绘，避免每次 WM_SIZE 都同步等 vsync 拖累拖拽手感。
                    let _ = InvalidateRect(Some(hwnd), None, false);
                } else {
                    // 最大化/还原等一次性尺寸变化：ResizeBuffers 后同步出一帧，保证 DWM 动画
                    // 无论何时采样后备缓冲都是新尺寸的正确内容，不会拉伸旧内容成变形左上角。
                    // paint 内部会 ValidateRect 整个客户区，不会再触发多余 WM_PAINT。
                    state.paint(hwnd);
                }
            }
            // 同步出的这一帧同样要跟上输入法（光标随最大化 / 还原换了位置）。借用已释放。
            sync_ime(hwnd, true);
            LRESULT(0)
        }
        // 进入/退出交互式拖拽移动/缩放模态循环：标记状态，供 WM_SIZE 分流同步/异步重绘。
        WM_ENTERSIZEMOVE => {
            if let Some(state) = state_from(hwnd) {
                state.in_size_move = true;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_EXITSIZEMOVE => {
            if let Some(state) = state_from(hwnd) {
                state.in_size_move = false;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 无边框：非客户区计算 → 客户区铺满整窗（去系统标题栏/边框）。
        // 最大化时用默认（含任务栏避让、正确插入边框），非最大化返回 0 即整窗。
        WM_NCCALCSIZE if wparam.0 != 0 && is_frameless(hwnd) => handle_nccalcsize(hwnd, lparam),
        // 无边框：自定义命中——边缘做缩放，拖动区做 HTCAPTION，其余 HTCLIENT。
        WM_NCHITTEST if is_frameless(hwnd) => handle_nchittest(hwnd, lparam),
        // 客户区光标：按当前悬停控件期望形状设置（链接=手型、文本=I 形）。
        // 仅客户区由我们决定，非客户区（边框/标题栏）交默认处理。
        WM_SETCURSOR => {
            if (lparam.0 & 0xffff) as u32 == HTCLIENT {
                if let Some(state) = state_from(hwnd) {
                    apply_cursor(state.handler.cursor());
                    return LRESULT(1); // TRUE：已处理，阻止默认覆盖为类光标
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            // 申请离开通知：鼠标移出客户区（含移入标题栏等非客户区）时收到 WM_MOUSELEAVE，
            // 以便补发 Leave、清除滞留的悬停态（如标题栏按钮）。
            track_mouse_leave(hwnd);
            handle_pointer(hwnd, PointerKind::Move, MouseButton::Left, lparam);
            LRESULT(0)
        }
        // 鼠标移入非客户区（无边框窗口的标题栏拖动区/缩放边框）：系统改发 NCMOUSEMOVE
        // 而非 MOUSEMOVE。按真实位置补发一个 Move（NCMOUSEMOVE 的 lParam 是屏幕坐标）：
        // 落在拖动区→命中非按钮→清除残留悬停（修最小化按钮卡 hover）；落在按钮顶部
        // 的 HTTOP 缩放条上→仍命中该按钮→保留高亮（不误清）。
        WM_NCMOUSEMOVE => {
            handle_nc_mouse_move(hwnd, lparam);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 鼠标离开客户区（移到非客户区或移出窗口）：清除悬停态。
        WM_MOUSELEAVE => {
            if let Some(s) = state_from(hwnd) {
                s.mouse_tracked = false;
            }
            clear_hover(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            handle_pointer(hwnd, PointerKind::Down, MouseButton::Left, lparam);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            handle_pointer(hwnd, PointerKind::Up, MouseButton::Left, lparam);
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            handle_pointer(hwnd, PointerKind::Down, MouseButton::Right, lparam);
            LRESULT(0)
        }
        // 中键：浏览器与文件管理器用它「关掉这一项」，是标准手势而非小众功能。
        // 此前这两条消息根本没接，`MouseButton::Middle` 因此永远到不了控件。
        WM_MBUTTONDOWN => {
            handle_pointer(hwnd, PointerKind::Down, MouseButton::Middle, lparam);
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            handle_pointer(hwnd, PointerKind::Up, MouseButton::Middle, lparam);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            handle_pointer(hwnd, PointerKind::Up, MouseButton::Right, lparam);
            LRESULT(0)
        }
        // 无边框窗口的标题栏右键。拖动区在 `WM_NCHITTEST` 里答的是 HTCAPTION，于是那块
        // 区域的鼠标消息全部走非客户区，客户区**永远收不到** WM_RBUTTONDOWN——
        // `on_context_menu` 在自绘标题栏上因此天然失效。这两条分支把它接回客户区。
        //
        // 两条都**吞掉**（返回 0，不转 DefWindowProcW），这是"不出现两个菜单"的唯一保证：
        // DefWindowProc 对 WM_NCRBUTTONUP 的默认处理就是弹系统的灰色原生菜单，与自绘
        // 标题栏视觉割裂。非 HTCAPTION 的部位（缩放边框）同样吞掉、不弹任何东西——
        // 无边框窗口没有系统外框，那里本就不该有系统菜单。
        WM_NCRBUTTONDOWN if is_frameless(hwnd) => {
            // 策略是「按下即弹」时在这里就把 Down 交出去（菜单立刻出，且可按住滑选）；
            // 否则等 `WM_NCRBUTTONUP` 一次补发完整的点击。
            if wparam.0 as u32 == HTCAPTION && nc_menu_on_press(hwnd) {
                nc_right_pointer(hwnd, lparam, PointerKind::Down);
                if let Some(s) = state_from(hwnd) {
                    s.nc_down_sent = true;
                }
            }
            LRESULT(0)
        }
        WM_NCRBUTTONUP if is_frameless(hwnd) => {
            let sent = state_from(hwnd).is_some_and(|s| std::mem::take(&mut s.nc_down_sent));
            if sent {
                nc_right_pointer(hwnd, lparam, PointerKind::Up);
            } else if wparam.0 as u32 == HTCAPTION {
                nc_right_click(hwnd, lparam);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            handle_wheel(hwnd, wparam, lparam, false);
            LRESULT(0)
        }
        // 横向滚轮回 TRUE：部分鼠标驱动的倾斜滚轮要看到 TRUE 才继续连发（Chromium /
        // Firefox 同样如此），回 0 只滚一格就停。
        WM_MOUSEHWHEEL => {
            handle_wheel(hwnd, wparam, lparam, true);
            LRESULT(1)
        }
        WM_KEYDOWN => {
            handle_key(hwnd, wparam);
            LRESULT(0)
        }
        // Alt 组合键（以及 Alt 按下期间的 F10）不走 WM_KEYDOWN 而走这条系统键消息。
        // 不接它，应用永远收不到 `Alt+Enter`/`Alt+F1`。分发后仍交默认处理：Alt+F4 关窗、
        // Alt+Space 系统菜单这些窗口级语义由系统兑现，与应用是否消费无关——
        // `on_key` 只报「要不要重绘」，本就不区分消费与否。
        WM_SYSKEYDOWN => {
            handle_key(hwnd, wparam);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // Alt 的抬起（单击 Alt 激活菜单栏靠它判定）。Alt 与别的键组合过时，抬起来的是
        // WM_KEYUP 而不是 WM_SYSKEYUP，两条都得接。认下它就**不交默认处理**：默认处理会
        // 进入系统的"键盘菜单模式"（没有原生菜单栏时是看不见的系统菜单），把下一次按键
        // 吞掉当助记符——此前单击 Alt 之后第一个键"没反应"就是这么来的。其它键的抬起
        // 照旧交默认处理。
        WM_KEYUP | WM_SYSKEYUP => {
            if handle_key_up(hwnd, wparam) {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        // Alt+字母随后还会来一条 WM_SYSCHAR。它不是文本（没人想把 Alt+A 打进输入框），
        // 默认处理又会把它当菜单助记符去匹配——本库窗口没有菜单栏，匹配不上只剩一声蜂鸣。
        // 唯一要放行的是 Alt+Space：那是系统菜单的入口，属于窗口而非应用。
        WM_SYSCHAR => {
            if wparam.0 as u32 == u32::from(b' ') {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            } else {
                LRESULT(0)
            }
        }
        WM_CHAR => {
            handle_char(hwnd, wparam);
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            handle_capture_changed(hwnd);
            LRESULT(0)
        }
        // 窗口激活/失活：宿主据此把光标转静态（失活窗口的插入符本就不该闪，也没理由
        // 按刷新率出帧）。仍交默认处理——激活的焦点归属由系统负责，我们只是搭个便车。
        WM_ACTIVATE => {
            handle_activate(hwnd, wparam);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // Z 序变了（置顶开关、退出全屏、被别的窗口压下或抬起）：D2D 后端若卡在呈现遮挡态，
        // 重新允许一次恢复。必须仍交默认处理——`WM_SIZE` / `WM_MOVE` 是它派生出来的。
        WM_WINDOWPOSCHANGED => {
            let wp = &*(lparam.0 as *const WINDOWPOS);
            if !wp.flags.contains(SWP_NOZORDER) {
                // 两段式（铁律 6）：先在借用内读出意图，放掉借用再投重绘。
                let repaint = state_from(hwnd).is_some_and(|s| s.backend.rearm_occlusion());
                if repaint {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 强调色变了：Win10 自画外框跟着换色。
        WM_DWMCOLORIZATIONCOLORCHANGED => {
            sync_outline(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 系统设置变更。**只认主题那一项**——字体、区域、鼠标速度、电源计划都走同一条
        // 消息，不筛就会在用户改任何系统设置时白重建一次界面。
        //
        // 收在**每个窗口**而不是 App 级宿主上：这条消息是广播给顶层窗口的，而宿主在
        // 有主窗时是 message-only 窗口——广播根本到不了它（此前挂在那里，于是
        // `App::on_system_theme_changed` 一次都没触发过）。每个窗口通知自己的宿主，
        // 应用级那份回调随主窗的宿主一起被叫到。
        WM_SETTINGCHANGE => {
            // 「在标题栏和窗口边框上显示强调色」的开关不一定伴随颜色变化消息，顺带重读
            // 一次（只有自画外框的窗口才真的读注册表）。
            sync_outline(hwnd);
            let is_theme = lparam.0 != 0 && {
                let name = windows::core::PCWSTR(lparam.0 as *const u16);
                name.to_string().is_ok_and(|s| s == "ImmersiveColorSet")
            };
            if is_theme {
                // 先读完再借宿主：`system_prefers_dark` 会调 OS，而「OS 调用不留在
                // 借用里」是这一层的统一纪律（铁律 6）。
                let dark = system_prefers_dark();
                let repaint = {
                    // 与其余跑用户回调的站点一致：守卫拦"在回调里直接调
                    // `PickDialog::pick_*`"（debug 期 assert），那个误用会让 OS 鼠标捕获
                    // 错乱到指针彻底失灵。正确写法是 `ctx.defer_blocking`，由下面的
                    // `apply_dialog_request` 在分发返回之后执行。
                    let _guard = super::EventDispatchGuard::enter();
                    state_from(hwnd).is_some_and(|s| s.handler.on_system_theme_changed(dark))
                };
                if repaint {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                // 与指针 / 拖放 / 定时器路径同一套收尾：窗口操作（含开窗请求）→ 对话框
                // → 关窗。凡是跑了用户回调的站点都要跟这三步，漏了第一步的症状是回调里
                // `ctx.open_window` 的请求一直排着队，要等用户下一次动鼠标才建窗。
                //
                // 这条臂此前从没真正跑通过（旧位置在 App 级宿主上，那里收不到广播，且
                // 指针类型是错的），所以收尾的缺失一直被掩盖着，搬过来才第一次成为活路径。
                apply_frame_effects(hwnd);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 非客户区按下（标题栏、边框、系统按钮）：这类消息不进 `on_pointer`，系统拿去
        // 拖窗 / 缩放，客户区里开着的菜单没人收——先让宿主收浮层，再交默认处理。
        // 无边框窗口的右键已在上面单独接走。
        WM_NCLBUTTONDOWN | WM_NCMBUTTONDOWN | WM_NCRBUTTONDOWN => {
            handle_dismiss_overlays(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DPICHANGED => {
            handle_dpi_changed(hwnd, wparam, lparam);
            LRESULT(0)
        }
        // 原始触摸输入（已 RegisterTouchWindow）：自实现点击/拖动滚动，消费后不交默认（无鼠标提升）。
        WM_TOUCH => {
            handle_touch_input(hwnd, wparam, lparam);
            LRESULT(0)
        }
        // 文件拖放（已 DragAcceptFiles）：取路径 + 落点，路由到落点下的控件。
        WM_DROPFILES => {
            handle_drop_files(hwnd, wparam);
            LRESULT(0)
        }
        // 周期定时器回调：timer id = interval 索引 + 1。
        WM_TIMER => {
            let id = wparam.0;
            let need = state_from(hwnd)
                .map(|s| s.handler.on_interval_fired(id.saturating_sub(1)))
                .unwrap_or(false);
            if need {
                let _ = InvalidateRect(Some(hwnd), None, false);
                // 隐藏 / 最小化的窗口收不到 WM_PAINT，回调排下的意图（托盘提示与图标、
                // `ctx.show_window()`、关窗……）就会一直搁到窗口再次露面——而托盘常驻
                // 应用恰恰是在这时最需要它们。此处直接走收尾；之后窗口露面时那一帧
                // 再跑一次也无妨，意图都是取走即清空的。
                if !window_presents(hwnd) {
                    apply_hidden_frame_effects(hwnd);
                }
                // 定时器里改了光标形状，指针不动就不会有 WM_SETCURSOR（见 `sync_cursor`）。
                sync_cursor(hwnd);
            }
            LRESULT(0)
        }
        // 内联模式：请输入法别画组合窗（摘掉 `ISC_SHOWUICOMPOSITIONWINDOW`），候选窗等其余部分
        // 照旧由它画。这条消息在窗口激活 / 焦点进出时到达，早于任何组合。
        WM_IME_SETCONTEXT => {
            let lparam = if IME_INLINE.with(Cell::get) && wparam.0 != 0 {
                LPARAM((lparam.0 as u32 & !ISC_SHOWUICOMPOSITIONWINDOW) as isize)
            } else {
                lparam
            };
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 输入法开始合成：通知焦点控件进入组合态（自绘光标隐藏，让系统组合浮层
        // 自带的、随组合进度前进的光标成为唯一可见光标），再定位候选窗。
        //
        // 内联模式不走组合态（控件画合成串时自己画合成内光标），也不交默认处理：默认处理会
        // 打开系统组合窗，并用它自己的位置覆盖我们刚报的候选窗位置。
        WM_IME_STARTCOMPOSITION => {
            let inline = IME_INLINE.with(Cell::get);
            let repaint = state_from(hwnd)
                .map(|s| {
                    s.ime_composing = true;
                    !inline && s.handler.set_ime_composing(true)
                })
                .unwrap_or(false);
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            handle_ime_position(hwnd);
            if inline {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        // 合成中：把候选窗重新定位到焦点控件的光标处，再交默认处理。重复定位到
        // 同一点是幂等的；兼顾"候选窗在合成中才出现"的输入法。
        //
        // 上屏的字由这里当场读出、作为 `Key::Char` 送给焦点，并从交给默认处理的标志里摘掉，
        // 免得系统再经 `WM_IME_CHAR` → `WM_CHAR` 排队送一遍：排队的字要等当前消息处理完才到，
        // 「组合中点击」时点击已经把光标挪走，字就插到了新位置（见 `interrupt_composition`）。
        WM_IME_COMPOSITION if IME_INLINE.with(Cell::get) => {
            handle_inline_composition(hwnd, lparam.0 as u32);
            LRESULT(0)
        }
        WM_IME_COMPOSITION => {
            let plan = composition_plan(lparam.0 as u32);
            if plan.commit {
                commit_ime_result(hwnd);
            }
            handle_ime_position(hwnd);
            match plan.forward {
                Some(flags) => DefWindowProcW(hwnd, msg, wparam, LPARAM(flags as isize)),
                None => LRESULT(0),
            }
        }
        // 输入法结束合成（提交上屏或取消）：通知焦点控件退出组合态，恢复自绘光标。
        WM_IME_ENDCOMPOSITION => {
            let repaint = state_from(hwnd)
                .map(|s| {
                    s.ime_composing = false;
                    end_composition_ui(s)
                })
                .unwrap_or(false);
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            // 先询问应用层：对话框关闭 / 未保存拦截等。
            let (allow, repaint) = {
                let Some(state) = state_from(hwnd) else {
                    return LRESULT(0);
                };
                let allow = state.handler.on_close_request();
                // 若取消关闭但对话框已关，需重绘。
                let repaint = !allow;
                (allow, repaint)
            };
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            if allow {
                destroy_window(hwnd);
            } else {
                // 取消关闭时排一次待处理窗口操作：hide_on_close 正是在 on_close_request
                // 里返回 false 并留下 WindowOp::Hide。不排的话点关闭按钮会既不关也不隐，
                // 看起来像卡死。
                //
                // 两段式：上面的 state 借用已在取出 (allow, repaint) 的块结束时释放。
                apply_window_op(hwnd);
                // 拦截器（`App::on_close_request`）现在收 `EventCtx`，"挡下这次关闭 +
                // `ctx.defer_blocking` 弹原生确认框"是它的正规用法——确认框必须等到
                // 事件分发完全返回后才能弹，而这里正是 WM_CLOSE 的返回前一刻。
                // 不在此消费的话，那个闭包要拖到下一次用户事件才跑，看起来像点了没反应。
                apply_dialog_request(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // 通知 UIA 本窗口的 provider 全部作废，客户端不再拿旧对象回调过来。
            // 参数固定为 (hwnd, 0, 0, None)，见 `UiaReturnRawElementProvider` 文档。
            let _ = UiaReturnRawElementProvider(hwnd, WPARAM(0), LPARAM(0), None);
            // 兜底：不经 `destroy_window` 的销毁（owner 关闭时系统级联销毁归属窗口）
            // 也要把 owner 的输入还回去；正常关窗路径这里已是空操作。
            release_modal_owner(hwnd);
            // 全屏登记按 HWND 存，销毁时清掉，免得句柄被复用后读到旧状态。
            fullscreen::forget(hwnd);
            // 关的是主窗本体：清 MAIN_HWND。AppHost::main 的悬空句柄清不了（它是启动时
            // 的 Option<HWND>，只写一次），MAIN_HWND 清掉后热键路径随之对已关窗口
            // no-op，查询返回 None——与 macOS windowWillClose 清 MAIN_WINDOW 同口径：
            // 主窗没了 = 无主窗，不报全 false 的假状态。
            if MAIN_HWND.with(|c| c.get()) == hwnd.0 as isize {
                MAIN_HWND.with(|c| c.set(0));
            }
            // 最后一个窗口关闭才结束消息循环：多窗口下关掉设置子窗不该把整个应用带走。
            //
            // 常驻模式下连"最后一个"也不退出：零窗口正是那个模式的常态，退出只能由
            // 托盘的「退出」发起（见 `run_tray_actions` 的 `Quit`）。
            //
            // 先发退出消息让消息循环立即响应，再释放资源（避免阻塞退出感知）。
            // TrayState::drop 会调 Shell_NotifyIconW(NIM_DELETE)，需在进程退出前执行，
            // 因此不能 leak，仍须显式 drop——但顺序调整后用户感知到的关闭延迟消失。
            if should_quit_on_last_window(RESIDENT.with(|r| r.get()), unregister_window(hwnd)) {
                PostQuitMessage(0);
            }
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
            if !ptr.is_null() {
                // **先清零指针再 drop**，顺序是承重的：模态循环（`TrackPopupMenu`）
                // 期间窗口可能被销毁，循环结束后 `on_tray_message` 还要再
                // `state_from` 一次。清零在前，那次调用才会拿到 None 而不是解引用
                // 已释放的 WindowState。
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        // Shell 重启后重新登记托盘图标（详见 `app_host_proc` 的同名臂）。
        //
        // **托盘挂在 App 级宿主上，为什么这条臂要写在主窗这里**：`TaskbarCreated` 是
        // `HWND_BROADCAST` 广播，只送达**顶层**窗口；而有主窗时那个宿主是
        // `HWND_MESSAGE` 下的 message-only 窗口，收不到任何广播。真正接得住这条消息的
        // 只有主窗——哪怕它当时是隐藏的（广播不看可见性，只看是不是顶层）。
        // 漏掉这里，托盘类应用里最常见的那一种（有主窗 + 启动即隐藏，wind-dict 正是）
        // 就永远恢复不了图标。
        //
        // 本窗口过程为**所有**窗口共用，故多窗口时这条臂会被走到多次（每个顶层窗口
        // 各一次）。不去重是刻意的：`tray::readd` 以 `NIM_MODIFY` 探路，第二次起就是
        // 一次就地更新，既不闪也无副作用；为它加一层时间窗去重，反而要引入新的状态。
        m if tray::is_taskbar_created(m, tray::taskbar_created_msg()) => {
            readd_tray();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 按窗口当前 DPI 设置图标：ICON_SMALL 与 ICON_BIG **各自**光栅化到系统要的像素数。
///
/// 尺寸取自 `GetSystemMetricsForDpi` 而不是写死或让调用方猜：100% 下是 16/32，
/// 150% 是 24/48，200% 是 32/64。**任务栏取的是 ICON_BIG**——喂它一张 32px 的图，
/// 150% 屏上就要放大 1.5 倍，这正是"任务栏图标发虚"的成因。
///
/// 源是固定位图时两档拿到同一张，退回系统缩放；这是 `IconSource` 的语义，不在这里补救。
///
/// `WM_SETICON` 不接管 HICON 的所有权，销毁窗口也不会替我们释放——句柄因此存回
/// `WindowState`，由它的 `Drop` 调 `DestroyIcon`。存不进去（拿不到 state）就地销毁，
/// 宁可这一次没图标，也不留没人认领的 GDI 句柄。
unsafe fn apply_window_icon(hwnd: HWND, src: &crate::icon::IconSource) {
    let dpi = match GetDpiForWindow(hwnd) {
        0 => 96,
        d => d,
    };
    // 槽位与 `WindowState::icons` 一一对应：0 = ICON_SMALL，1 = ICON_BIG。
    let wanted = [
        (ICON_SMALL, GetSystemMetricsForDpi(SM_CXSMICON, dpi)),
        (ICON_BIG, GetSystemMetricsForDpi(SM_CXICON, dpi)),
    ];
    for (slot, (which, px)) in wanted.into_iter().enumerate() {
        let px = if px > 0 { px as u32 } else { 32 };
        let icon = src.at(px);
        let Some(hicon) =
            tray::hicon_from_rgba(icon.width() as i32, icon.height() as i32, icon.rgba())
        else {
            continue;
        };
        let Some(state) = state_from(hwnd) else {
            let _ = DestroyIcon(hicon);
            return;
        };
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(which as usize)),
            Some(LPARAM(hicon.0 as isize)),
        );
        // 先设新的再销毁旧的：反过来的话，窗口会有一瞬持有已释放的句柄。
        if let Some(old) = state.icons[slot].replace(hicon) {
            let _ = DestroyIcon(old);
        }
    }
}

/// 让光标形状跟上应用刚改的状态，不等下一次 `WM_SETCURSOR`。
///
/// 系统只在指针**移动或点击**时发 `WM_SETCURSOR`；定时器、按键触发的形状变化（全屏播放器
/// 「静止几秒后隐藏指针」、按键进入某种模式）在指针不动时看不到任何效果，等用户一动才
/// 生效——对 `CursorShape::Hidden` 而言还会把时序弄反（动一下才藏起来，紧接着的移动又被
/// 换回箭头）。做法是指针恰好在本窗口客户区内时，自己补发一条等价的 `WM_SETCURSOR`。
///
/// 调用方须已释放对 `state` 的借用：`SendMessageW` 同步重入 `wnd_proc`（铁律 6）。
unsafe fn sync_cursor(hwnd: HWND) {
    let mut pt = POINT::default();
    if GetCursorPos(&mut pt).is_err() || WindowFromPoint(pt) != hwnd {
        return;
    }
    let pos = LPARAM(((pt.y as u16 as isize) << 16) | (pt.x as u16 as isize));
    let hit = SendMessageW(hwnd, WM_NCHITTEST, None, Some(pos));
    if hit.0 as u32 == HTCLIENT {
        let _ = SendMessageW(
            hwnd,
            WM_SETCURSOR,
            Some(WPARAM(hwnd.0 as usize)),
            Some(LPARAM(
                (HTCLIENT as isize) | ((WM_MOUSEMOVE as isize) << 16),
            )),
        );
    }
}

/// 按形状加载并设置系统光标（应答 WM_SETCURSOR）。加载失败时静默退回类光标。
unsafe fn apply_cursor(shape: CursorShape) {
    let id = match shape {
        // `SetCursor(None)` 即不画光标；WM_SETCURSOR 已应答，系统不会再覆盖回类光标。
        CursorShape::Hidden => {
            let _ = SetCursor(None);
            return;
        }
        CursorShape::Hand => IDC_HAND,
        CursorShape::Text => IDC_IBEAM,
        CursorShape::SizeWE => IDC_SIZEWE,
        CursorShape::SizeNS => IDC_SIZENS,
        CursorShape::SizeAll => IDC_SIZEALL,
        CursorShape::Arrow => IDC_ARROW,
    };
    if let Ok(cur) = LoadCursorW(None, id) {
        let _ = SetCursor(Some(cur));
    }
}

/// 处理 WM_DROPFILES：解出拖入的文件路径与落点（客户区物理像素），交宿主路由。
unsafe fn handle_drop_files(hwnd: HWND, wparam: WPARAM) {
    let hdrop = HDROP(wparam.0 as *mut c_void);
    // 落点（客户区物理像素）。
    let mut pt = POINT::default();
    let _ = DragQueryPoint(hdrop, &mut pt);
    // ifile=0xFFFFFFFF + 空缓冲 → 返回文件总数。
    let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
    let mut paths = Vec::with_capacity(count as usize);
    for i in 0..count {
        // 空缓冲先查所需长度（字符数，不含 NUL），再按长度取内容。
        let len = DragQueryFileW(hdrop, i, None);
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let got = DragQueryFileW(hdrop, i, Some(&mut buf));
        if got > 0 {
            paths.push(PathBuf::from(String::from_utf16_lossy(
                &buf[..got as usize],
            )));
        }
    }
    DragFinish(hdrop);
    log::debug!(
        "WM_DROPFILES：{} 项，落点 ({}, {})",
        paths.len(),
        pt.x,
        pt.y
    );
    if paths.is_empty() {
        return;
    }
    let repaint = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        let _guard = super::EventDispatchGuard::enter();
        state.handler.on_drop_files(Point::new(pt.x, pt.y), paths)
    };
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    // 与指针路径同一套收尾：窗口操作（含开窗请求）→ 对话框 → 关窗。此前漏了第一步，
    // 拖入回调里 `ctx.open_window` 的请求一直排着队，要等用户下一次点键盘鼠标才建窗。
    apply_window_op(hwnd);
    apply_dialog_request(hwnd);
    if state_from(hwnd)
        .map(|s| s.handler.wants_close())
        .unwrap_or(false)
    {
        destroy_window(hwnd);
    }
}

/// 该窗口是否为无边框（自定义标题栏）模式。
unsafe fn is_frameless(hwnd: HWND) -> bool {
    state_from(hwnd).map(|s| s.frameless).unwrap_or(false)
}

/// 无边框窗口标题栏（HTCAPTION）上的右键：合成一次完整的客户区右键点击（`Down` + `Up`）。
///
/// `WM_NCRBUTTONDOWN` 被吞掉了（见 `wnd_proc`），到 `WM_NCRBUTTONUP` 才一次性补发两下：
/// - `Down` 给 `on_context_menu`（框架的上下文菜单统一在 `Down` 上开）；
/// - `Up` 让宿主放行暂存的菜单（`defer_right_click_menu`），与 Windows 原生标题栏
///   "抬起才出菜单"一致。
///
/// 坐标：NC 消息的 lParam 是**屏幕**坐标，客户区消息的是客户区坐标，两者不能混用。
/// 转换后仍是物理像素，÷scale 由宿主 `on_pointer` 统一做——漏掉任一步的症状都是
/// "高 DPI 下菜单弹在离光标几十像素的地方"。
unsafe fn nc_right_click(hwnd: HWND, lparam: LPARAM) {
    nc_right_pointer(hwnd, lparam, PointerKind::Down);
    nc_right_pointer(hwnd, lparam, PointerKind::Up);
}

/// 把一条 NC 右键消息（lParam 为屏幕坐标）转成客户区的一次右键指针事件。
unsafe fn nc_right_pointer(hwnd: HWND, lparam: LPARAM, kind: PointerKind) {
    let mut pt = POINT {
        x: (lparam.0 & 0xffff) as i16 as i32,
        y: ((lparam.0 >> 16) & 0xffff) as i16 as i32,
    };
    let _ = ScreenToClient(hwnd, &mut pt);
    handle_pointer_at(hwnd, kind, MouseButton::Right, pt.x, pt.y);
}

/// 右键菜单策略是否为「按下即弹」。读完即放开 state 借用（调用方随后才会进 `handle_pointer_at`）。
unsafe fn nc_menu_on_press(hwnd: HWND) -> bool {
    state_from(hwnd).is_some_and(|s| s.handler.context_menu_on_press())
}

/// 系统是否偏好暗色外观（见 [`crate::event::system_prefers_dark`]）。
///
/// 读 `HKCU\...\Themes\Personalize\AppsUseLightTheme`：0 = 暗，非 0 或读不到 = 亮。
/// 这是 Windows 记录「应用模式」的地方（与「系统模式」`SystemUsesLightTheme` 分开，
/// 后者管的是任务栏与开始菜单，应用不该跟着它走）。
///
/// 读不到按**亮色**处理：那是出厂默认，且亮色界面在暗色系统上只是不协调，反过来更
/// 容易被当成程序坏了。
pub(crate) fn system_prefers_dark() -> bool {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut light: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let st = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut light as *mut u32 as *mut std::ffi::c_void),
            Some(&mut size),
        )
    };
    st.is_ok() && light == 0
}

/// 把窗口当前的状态与能力推给宿主（见 `AppHandler::on_window_state`）。
///
/// 能力位从**样式位**读而不是缓存 `cfg.resizable`：两者建窗时一致，但样式位是运行期的
/// 真值。将来若加运行期改可缩放的能力，缓存那份会悄悄过期，而这里不会。
///
/// 两段式（铁律 6）：OS 查询先做完，再借 `state_from` 写入。
unsafe fn push_window_state(hwnd: HWND) {
    let st = read_window_state(hwnd);
    push_window_state_with(hwnd, st);
}

/// 推送一份**现成的**状态（`WM_SHOWWINDOW` 臂用：它要在读到的真值上替换单个字段）。
unsafe fn push_window_state_with(hwnd: HWND, st: crate::event::WindowState) {
    if let Some(state) = state_from(hwnd) {
        state.handler.on_window_state(st);
    }
    sync_outline(hwnd);
}

/// 读一组窗口状态的 OS 真值（推送与同步查询共用同一集合，保证两个读法口径一致）。
///
/// 四个 OS 查询（IsZoomed/IsIconic/IsWindowVisible/GetWindowLongPtrW）不派发消息、
/// 不重入 wnd_proc——与 `single_window_open` 读登记表同一性质，任何时机成立。
unsafe fn read_window_state(hwnd: HWND) -> crate::event::WindowState {
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    crate::event::WindowState {
        maximized: IsZoomed(hwnd).as_bool(),
        minimized: IsIconic(hwnd).as_bool(),
        visible: IsWindowVisible(hwnd).as_bool(),
        maximizable: style & WS_MAXIMIZEBOX.0 != 0,
        minimizable: style & WS_MINIMIZEBOX.0 != 0,
        fullscreen: fullscreen::is_fullscreen(hwnd),
    }
}

/// [`crate::event::main_window_state`] 的 win32 落地：对主窗做一组不派发消息的同步查询，
/// 任何时机成立——热键 / interval / 托盘回调里读到的都是此刻真值，不依赖快照纪律。
///
/// 无主窗（常驻模式）返回 `None`——「无窗可谈状态」是事实陈述，不是失败。
pub(crate) fn query_main_window_state() -> Option<crate::event::WindowState> {
    // 不走 `app_host()`（MAIN_HWND 文档说明的借用问题），主窗句柄从独立登记读；
    // 跨线程每线程独立 → 0 → None，与文档口径一致。
    let hwnd = MAIN_HWND.with(|c| c.get());
    if hwnd == 0 {
        return None;
    }
    // 主窗已销毁：句柄悬空。IsWindow 对失效句柄返回 false——主窗没了 = 无主窗
    //（None），不报全 false 的假状态（与 macOS 同口径）。
    if !unsafe { IsWindow(Some(HWND(hwnd as *mut _))) }.as_bool() {
        return None;
    }
    Some(unsafe { read_window_state(HWND(hwnd as *mut _)) })
}

/// Win10 无边框窗口的外框色，仿 Win11 DWM 给所有窗口画的那圈边：灰色；激活且开了
/// 「在标题栏和窗口边框上显示强调色」时用强调色。灰色取资源管理器失活时的边（实测
/// `#AAAAAA`）。读不到注册表按没开强调色处理。
fn win10_outline_color(active: bool) -> Color {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let read = |name: windows::core::PCWSTR| {
        let mut v: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let st = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\DWM"),
                name,
                RRF_RT_REG_DWORD,
                None,
                Some(&mut v as *mut u32 as *mut c_void),
                Some(&mut size),
            )
        };
        st.is_ok().then_some(v)
    };
    let gray = Color::hex(0xAAAAAA);
    if !active || read(w!("ColorPrevalence")) != Some(1) {
        return gray;
    }
    // AccentColor 是 0xAABBGGRR。
    match read(w!("AccentColor")) {
        Some(v) => Color::rgb(v as u8, (v >> 8) as u8, (v >> 16) as u8),
        None => gray,
    }
}

/// 按窗口当前状态重设宿主自画外框（见 `AppHandler::set_window_outline`），变了就重画。
///
/// 最大化时窗口贴屏幕边，外框只会画在屏幕边缘上，去掉；最小化时不渲染，维持原状，免得
/// "最大化 → 最小化 → 恢复"白白开关两次、多出两次整窗帧。两段式（铁律 6）：OS 查询与
/// 注册表读取先做完，再借 state；只有自画外框的窗口才读注册表。
unsafe fn sync_outline(hwnd: HWND) {
    let Some((wanted, active)) = state_from(hwnd).map(|s| (s.self_outline, s.active)) else {
        return;
    };
    if !wanted || IsIconic(hwnd).as_bool() {
        return;
    }
    let color = (!IsZoomed(hwnd).as_bool() && !fullscreen::is_fullscreen(hwnd))
        .then(|| win10_outline_color(active));
    let changed = state_from(hwnd).is_some_and(|s| {
        let changed = std::mem::replace(&mut s.outline, color) != color;
        if changed {
            s.handler.set_window_outline(color);
        }
        changed
    });
    if changed {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// 无边框窗口非客户区计算：客户区铺满整窗（去系统标题栏/边框）。
/// 最大化时窗口会超出工作区一个边框厚度——按 DPI 内缩客户区，避免内容溢出屏幕/盖任务栏，
/// 但**不重新插入标题栏**（这正是此前最大化露出系统标题栏的根因：当时误调了 DefWindowProc）。
unsafe fn handle_nccalcsize(hwnd: HWND, lparam: LPARAM) -> LRESULT {
    // 全屏时客户区就是整个显示器，不能再按最大化的外溢边框内缩。
    if IsZoomed(hwnd).as_bool() && !fullscreen::is_fullscreen(hwnd) {
        let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
        let dpi = GetDpiForWindow(hwnd).max(96);
        let cx = GetSystemMetricsForDpi(SM_CXFRAME, dpi)
            + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
        let cy = GetSystemMetricsForDpi(SM_CYFRAME, dpi)
            + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
        params.rgrc[0].left += cx;
        params.rgrc[0].right -= cx;
        params.rgrc[0].top += cy;
        params.rgrc[0].bottom -= cy;
    }
    // 非最大化：rgrc[0] 不动 → 客户区 = 整窗。
    LRESULT(0)
}

/// 无边框窗口缩放边框宽度（逻辑像素）。
///
/// 这一圈会在 `WM_NCHITTEST` 阶段就把指针事件截走，**永远进不到客户区**——任何贴着窗口
/// 边缘绘制的可点元素都会被它吞掉。滚动条正是踩过这个坑的受害者，现由
/// `core::scrollbar::WINDOW_EDGE_INSET`（略大于此值）整体内缩避让；两者须一同调整。
/// 只有可缩放（`WS_THICKFRAME`）的无边框窗才有这一圈，见 `handle_nchittest`。
const RESIZE_BORDER_LOGICAL: i32 = 8;

/// 无边框窗口自定义命中：窗口边缘 N px 内返回缩放命中；否则查拖动区
/// （HTCAPTION）或普通客户区（HTCLIENT）。
unsafe fn handle_nchittest(hwnd: HWND, lparam: LPARAM) -> LRESULT {
    // 屏幕坐标 → 客户区物理像素。
    let sx = (lparam.0 & 0xffff) as i16 as i32;
    let sy = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
    let mut pt = POINT { x: sx, y: sy };
    let _ = ScreenToClient(hwnd, &mut pt);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right, rc.bottom);
    // 交互控件（窗口按钮等）优先判为客户区：使整个按钮都收普通鼠标移动、hover 稳定，
    // 不被顶部缩放条夺走——优先级高于缩放边框与拖动区。
    let interactive = state_from(hwnd)
        .map(|s| s.handler.interactive_at(Point::new(pt.x, pt.y)))
        .unwrap_or(false);
    if interactive {
        return LRESULT(HTCLIENT as isize);
    }
    // 不可缩放的窗口没有缩放边框：边缘那一圈照常归客户区（或拖动区）。
    //
    // 判据读样式位 `WS_THICKFRAME` 而不是缓存 `cfg.resizable`，理由同 `push_window_state`。
    // 不判的话，`resizable(false)` 的无边框窗最外 8px 永远收不到指针——贴边起手的框选、
    // 小尺寸浮窗的整窗拖动与双击，都会在边上莫名失灵，而系统也不会真的让它缩放。
    // Linux 后端只在可缩放时做边缘命中（`x11.rs` 的 `w.resizable`），两边口径一致。
    let resizable = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_THICKFRAME.0 != 0;
    // 缩放边框宽度（物理像素，按 DPI 放大；逻辑上恒为 RESIZE_BORDER_LOGICAL）。不可缩放时为 0。
    let dpi = GetDpiForWindow(hwnd).max(96);
    let m = if resizable {
        ((RESIZE_BORDER_LOGICAL as f32 * dpi as f32 / 96.0) as i32).max(4)
    } else {
        0
    };
    let (left, right) = (pt.x < m, pt.x >= w - m);
    let (top, bottom) = (pt.y < m, pt.y >= h - m);
    let ht: i32 = if top && left {
        HTTOPLEFT as i32
    } else if top && right {
        HTTOPRIGHT as i32
    } else if bottom && left {
        HTBOTTOMLEFT as i32
    } else if bottom && right {
        HTBOTTOMRIGHT as i32
    } else if left {
        HTLEFT as i32
    } else if right {
        HTRIGHT as i32
    } else if top {
        HTTOP as i32
    } else if bottom {
        HTBOTTOM as i32
    } else {
        // 非边缘：问宿主该点是否拖动区。
        let drag = state_from(hwnd)
            .map(|s| s.handler.window_drag_at(Point::new(pt.x, pt.y)))
            .unwrap_or(false);
        if drag {
            HTCAPTION as i32
        } else {
            HTCLIENT as i32
        }
    };
    LRESULT(ht as isize)
}

/// 窗口此刻能否出帧：`InvalidateRect` 投给隐藏或最小化的窗口不会产生 `WM_PAINT`。
fn can_present(visible: bool, iconic: bool) -> bool {
    visible && !iconic
}

/// 帧路径的意图收尾：`App::channel` 的 `on_message` 与 `on_interval` 的回调都拿得到
/// `EventCtx`，它们请求的窗口操作 / 对话框 / 关窗与热键改绑都产生在**帧内**（pump 在
/// render 起始排空，定时器回调靠 `InvalidateRect` 汇到这一帧），事件路径的消费点等不到
/// 它们——不在此落地就要拖到用户下一次点键盘鼠标，表现为"后台任务完成了却半天不关窗"。
///
/// 顺序与指针路径一致：窗口操作（含热键与托盘队列）→ 对话框 → 关窗。三者都在 `state`
/// 借用之外执行（铁律 6）：`run_window_op` 与阻塞式对话框都会同步重入 `wnd_proc`。
///
/// 调用点：`WM_PAINT` 之后、`WM_SETTINGCHANGE`；窗口出不了帧时的 `WM_TIMER` 走
/// [`apply_hidden_frame_effects`]。
unsafe fn apply_frame_effects(hwnd: HWND) {
    apply_window_op(hwnd);
    apply_dialog_request(hwnd);
    close_if_requested(hwnd);
}

/// 窗口隐藏 / 最小化时的收尾：同 [`apply_frame_effects`]，但对话框通常留到窗口露面再弹。
///
/// 隐藏窗口名下的模态框很可能弹在别的窗口后面（定时器不是用户输入，拿不到前台激活权），
/// 又没有任务栏按钮；而模态期间宿主被禁用，用户从托盘唤出的是一个点不动的窗口。所以
/// 对话框留给窗口露面后的那一帧，两种情况除外：
/// - 同一批意图里的 `show_window` 已经把窗口显示出来了；
/// - 这一批还要关窗：关窗即销毁宿主，排着的请求再也等不到那一帧。`defer_blocking` 也走
///   这条队列，「退出前保存」这类闭包若被跳过就是丢数据，故维持与帧路径相同的
///   「对话框 → 关窗」次序。
unsafe fn apply_hidden_frame_effects(hwnd: HWND) {
    apply_window_op(hwnd);
    if window_presents(hwnd) || wants_close(hwnd) {
        apply_dialog_request(hwnd);
    }
    close_if_requested(hwnd);
}

unsafe fn wants_close(hwnd: HWND) -> bool {
    state_from(hwnd)
        .map(|s| s.handler.wants_close())
        .unwrap_or(false)
}

unsafe fn close_if_requested(hwnd: HWND) {
    if wants_close(hwnd) {
        destroy_window(hwnd);
    }
}

unsafe fn window_presents(hwnd: HWND) -> bool {
    can_present(IsWindowVisible(hwnd).as_bool(), IsIconic(hwnd).as_bool())
}

/// 事件分发后执行待处理的窗口操作（自定义标题栏按钮、`EventCtx::hide_window` 等）。
///
/// 两段式：`state_from` 的借用在取出 op 的那条语句结束时即释放，随后 `run_window_op`
/// 里的 OS 调用才可能重入 `wnd_proc`（铁律 6）。
unsafe fn apply_window_op(hwnd: HWND) {
    let op = state_from(hwnd).and_then(|s| s.handler.take_window_op());
    run_window_op(hwnd, op);
    // 标题同点消费：本函数在事件路径与帧收尾（`apply_frame_effects` 等）都被调用，正是
    // `take_window_title` 契约要求的两个时机（换语言可能发生在点击回调里，也可能
    // 发生在 on_interval 里）。
    apply_window_title(hwnd);
    // 运行期热键操作与窗口操作同点消费（HotkeyHandle 排队 → 此处落地）。
    // Register/UnregisterHotKey 不向本窗口同步派发消息，可在借用内直接执行。
    apply_hotkey_ops(hwnd);
    // 运行期托盘操作同点消费（TrayHandle 排队 → 此处落地）。
    apply_tray_ops();
    // 应用通道也可能由可见窗口的一帧消费，指定键的关闭不能只在 AppHost 收尾时落地。
    // 此处没有 WindowState 借用；先排关闭，再建新窗，与应用级回调的顺序一致。
    for key in crate::event::take_callback_closes() {
        close_single_window(&key);
    }
    // 开窗请求同点消费（`ctx.open_window` 排队 → 此处落地）。
    open_pending_windows(hwnd);
    // 按目标的窗口操作（`event::request_window_op`），排在开窗之后。
    run_targeted_ops();
    // 跨窗口状态：本次分发若写过信号，让其余窗口也重绘一次。
    broadcast_signal_dirty(hwnd);
}

/// 本次事件分发写过信号时，让**除发起方外**的窗口各失效一次。
///
/// `Signal` 是跨窗口共享状态的唯一原语（`Copy` 句柄，传进子窗即可共享），但事件分发
/// 只会让发起方产生脏区——"在设置窗里改了名字，主窗显示的还是旧的"就是这么来的。
/// 发起方跳过：它自己已经有精确脏区，整窗失效反而把局部重绘的收益抹掉。
///
/// 单窗口下恒为空操作（除自己外没有别的窗口），故这条广播不会影响既有性能画像。
unsafe fn broadcast_signal_dirty(origin: HWND) {
    if !crate::signal::take_cross_window_dirty() {
        return;
    }
    for h in live_windows() {
        if h != origin {
            mark_shared_state_changed(h);
            let _ = InvalidateRect(Some(h), None, false);
        }
    }
}

/// 通知窗口：共享信号被别处改了，下一帧要重排整窗，下一个输入前要先追上
/// （见 `AppHandler::on_shared_state_changed`）。光 `InvalidateRect` 不够——
/// 手里攥着小脏区的窗口会走局部重绘、不重排。
///
/// 调用方不得持有任何 `WindowState` 借用（这里要借 `h` 的）。
unsafe fn mark_shared_state_changed(h: HWND) {
    if let Some(state) = state_from(h) {
        state.handler.on_shared_state_changed();
    }
}

/// 建出 `ctx.open_window` 排队的子窗口。
///
/// **两段式**（铁律 6）：先取完请求、释放发起方的 `WindowState` 借用，再 `CreateWindowExW`
/// ——建窗会同步派发 WM_NCCREATE/WM_SIZE/WM_PAINT，其中 WM_PAINT 会走到新窗口自己的
/// `state_from`；若此刻发起方的借用还活着，两个 `&mut WindowState` 就并存了。
unsafe fn open_pending_windows(hwnd: HWND) {
    // `is_open` 查的是 `LIVE_WINDOWS`——与 `state_from` 拿的裸指针不是同一份状态，
    // 两者可同时活着。单例判定必须由宿主在**构建内容之前**做，故只能这样传进去。
    let requests = match state_from(hwnd) {
        Some(s) => s
            .handler
            .take_new_windows(&|key| find_single_window(key).is_some()),
        None => return,
    };
    if requests.is_empty() {
        return;
    }
    // 借用已释放（`requests` 是拥有的值）。以下可以安全地重入窗口过程。
    let hmodule = match GetModuleHandleW(None) {
        Ok(m) => m,
        Err(_) => return,
    };
    let hinst = HINSTANCE(hmodule.0);
    let renderer = app_host().map(|h| h.renderer).unwrap_or_default();
    for item in requests {
        match item {
            // 单例（`Window::single`）：把已有的那个激活到前台。找不到说明它在判定与
            // 执行之间被关掉了——正常竞态，什么都不做即可。
            NewWindow::Focus(key) => {
                if let Some(existing) = find_single_window(&key) {
                    show_and_activate(existing);
                }
            }
            // 子窗建不起来只是少一个窗口，不该带走整个应用——`create_window` 已打印原因。
            NewWindow::Create(cfg, handler) => {
                // 归属 / 模态窗口的 owner 就是发起开窗的这个窗口。
                let owner = (cfg.owned || cfg.modal).then_some(hwnd);
                if let Some(child) =
                    create_window(hinst, &cfg, handler, renderer, owner, Some(hwnd))
                {
                    show_window(child);
                }
            }
        }
    }
}

/// 建出一个**托盘 / 全局热键回调**排队的窗口（`TrayCtx::open_window` / `HotkeyCtx::open_window`）。
///
/// 与 [`open_pending_windows`] 是两条并行的路：那条的请求挂在发起窗口的宿主上，这条的
/// 发起者不属于任何窗口——常驻模式下更是连一个窗口都没有，故请求走应用级的工厂
/// （`app::take_callback_window`）还原成「配置 + 宿主」。
///
/// **调用方须已释放所有 `AppHost` / `WindowState` 借用**：建窗会同步派发
/// WM_NCCREATE/WM_SIZE/WM_PAINT 重入窗口过程（铁律 6）。
///
/// 新窗口一律是独立顶层窗口（owner 为 `None`）：托盘与热键在所有窗口之外，没有一个
/// 能当 owner 的"发起窗口"；真要归属关系，那是窗口内 `ctx.open_window` 的事。
unsafe fn open_callback_window() {
    let Some(item) = crate::app::take_callback_window(&|key| find_single_window(key).is_some())
    else {
        return;
    };
    materialize_window(item);
}

/// 建出**全部**排队的回调开窗请求（热键路径一次取完，见 `HotkeyCtx::open_window`）。
unsafe fn open_callback_windows() {
    for item in crate::app::take_callback_windows(&|key| find_single_window(key).is_some()) {
        materialize_window(item);
    }
}

/// 把一条已还原的开窗结果落到 OS 上（新建或激活既有单例窗口）。
unsafe fn materialize_window(item: NewWindow) {
    match item {
        // 单例已开着：激活它，本次不建。找不到说明它在判定与执行之间被关掉了——
        // 正常竞态，什么都不做即可（同 `open_pending_windows`）。
        NewWindow::Focus(key) => {
            if let Some(existing) = find_single_window(&key) {
                show_and_activate(existing);
            }
        }
        NewWindow::Create(cfg, handler) => {
            let Ok(hmodule) = GetModuleHandleW(None) else {
                return;
            };
            let hinst = HINSTANCE(hmodule.0);
            // 后端沿用应用那次的选择；宿主没了（理论上不会，托盘消息正由它派发）就用默认。
            let renderer = app_host().map(|h| h.renderer).unwrap_or_default();
            if let Some(child) = create_window(hinst, &cfg, handler, renderer, None, None) {
                // 托盘/热键开的窗口是用户此刻要用的东西，建完直接前置——否则它会开在
                // 当前前台窗口的背后，用户按了热键却什么也没看见。
                show_and_activate(child);
            }
        }
    }
}

/// 落实运行期托盘意图（`TrayHandle::set_tooltip` / `notify` / `set_icon_rgba`）。
///
/// 队列是线程局部的（托盘是应用级单例，不属于任何窗口），故这里不需要 hwnd——
/// 投递目标从 app 宿主上的 `TrayState` 取。**先取出目标释放借用，再调
/// `Shell_NotifyIconW`**：它会跨线程发消息，与 `TrayAction::Notify` 同一个理由。
///
/// 没装托盘时意图被丢弃而不是攒着：一个没有托盘的应用改托盘提示是调用方的错，
/// 攒起来只会让它在某天真装了托盘时突然生效，那更难查。
unsafe fn apply_tray_ops() {
    // 先在 `Quit` 处切开：退出不依赖托盘（没装托盘也要生效），其后的意图丢弃。
    let (ops, quit) = crate::platform::tray::split_at_quit(crate::platform::tray::take_tray_ops());
    if ops.is_empty() && !quit {
        return;
    }
    let target = app_host()
        .and_then(|h| h.tray.as_ref())
        .map(|ts| ts.notify_target());
    if let Some((h, uid)) = target {
        apply_tray_ops_to(h, uid, ops);
    }
    // 在前面所有 OS 调用与借用之后才退出：`quit_app` 同步销毁窗口、重入 `wnd_proc`。
    // 与 `TrayAction::Quit` 共用 `quit_app`，两条退出路径同义。
    if quit {
        quit_app();
    }
}

/// `apply_tray_ops` 的主体：把（已在 `Quit` 处截断的）意图投给托盘 `(h, uid)`。
unsafe fn apply_tray_ops_to(h: HWND, uid: u32, ops: Vec<crate::platform::tray::TrayOp>) {
    for op in ops {
        match op {
            crate::platform::tray::TrayOp::SetTooltip(s) => {
                tray::set_tooltip(h, uid, &s);
                // 同步进 `TrayState`，供 shell 重启时按现值重放（见 `TrayState::tooltip`）。
                // **在 OS 调用之后才借宿主**：`set_tooltip` 期间本线程泵消息，借用不能跨过去。
                if let Some(ts) = app_host().and_then(|host| host.tray.as_mut()) {
                    ts.remember_tooltip(s);
                }
            }
            // 气泡是一次性的，shell 重启后无需重放；只有标签进 `TrayState`（点击时用）。
            crate::platform::tray::TrayOp::Notify { title, body, tag } => {
                tray::notify(h, uid, &title, &body);
                // 记下标签供点击时回调；同样在 OS 调用之后才借宿主。
                if let Some(ts) = app_host().and_then(|host| host.tray.as_mut()) {
                    ts.remember_notify_tag(tag);
                }
            }
            crate::platform::tray::TrayOp::SetIcon { w, h: ih, rgba } => {
                // 像素长度已在 `TrayHandle::set_icon_rgba` 校验过，走到这里失败是 GDI 的事。
                let Some(hicon) = tray::hicon_from_rgba(w as i32, ih as i32, &rgba) else {
                    eprintln!("[windui] TrayHandle::set_icon_rgba：创建 {w}×{ih} 图标失败，已忽略");
                    continue;
                };
                // 与 `SetTooltip` 同序：先 OS 调用，再借宿主记账（旧图标在记账时销毁）。
                // 返回值不看，同样与 `SetTooltip` 一致：shell 此刻不接受（explorer 刚崩、
                // 正等 TaskbarCreated）也要记下，重建时按**新**图标重放，状态才不丢。
                let _ = tray::set_icon(h, uid, hicon);
                match app_host().and_then(|host| host.tray.as_mut()) {
                    Some(ts) => ts.swap_icon(hicon),
                    // 宿主已无托盘：新句柄无人认领，就地销毁。
                    None => {
                        let _ = DestroyIcon(hicon);
                    }
                }
            }
            crate::platform::tray::TrayOp::SetVisible(visible) => {
                // 先 OS 调用，再借宿主记账，理由同 `SetTooltip`。返回值不看：shell
                // 此刻不接受也要记下，TaskbarCreated 后按现值重放（见 `readd_tray`）。
                let _ = tray::set_visible(h, uid, visible);
                if let Some(ts) = app_host().and_then(|host| host.tray.as_mut()) {
                    ts.remember_visible(visible);
                }
            }
            // 已由 `apply_tray_ops` 切走，不会到这里。
            crate::platform::tray::TrayOp::Quit => {}
        }
    }
}

/// 消费运行期热键操作队列（改绑/启停），落地到 `HotkeyState`。
///
/// 队列在窗口的 handler 上（`HotkeyHandle` 排进去的），而 `HotkeyState` 在 App 级宿主上，
/// 故要跨两个 state。**先取完队列、释放窗口那份借用，再借宿主**：两份借用不重叠，
/// 与铁律 6 同一个理由——中间隔着的 `Register/UnregisterHotKey` 虽不向本线程同步派发
/// 消息，但让两个 `&mut` 同时活着本身就是别名。
unsafe fn apply_hotkey_ops(hwnd: HWND) {
    let ops = match state_from(hwnd) {
        Some(state) => state.handler.take_hotkey_ops(),
        None => return,
    };
    if ops.is_empty() {
        return;
    }
    if let Some(hk) = app_host().and_then(|h| h.hotkeys.as_mut()) {
        for (id, op) in ops {
            hk.apply(id, op);
        }
    }
}

/// 执行一个窗口操作。**调用方须已释放 `WindowState` 借用**——此处的 OS 调用会同步
/// 重入 `wnd_proc`（`ShowWindow` 派发 WM_SHOWWINDOW、`SetForegroundWindow` 派发
/// WM_ACTIVATE），届时会再次 `state_from`。
///
/// 事件路径（`apply_window_op`）与全局热键路径（`WM_HOTKEY`）共用本函数：op 的来源
/// 不同，执行语义必须一致。
unsafe fn run_window_op(hwnd: HWND, op: Option<WindowOp>) {
    match op {
        Some(WindowOp::Minimize) => {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        Some(WindowOp::ToggleMaximize) => {
            let cmd = if IsZoomed(hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            };
            let _ = ShowWindow(hwnd, cmd);
        }
        Some(WindowOp::Maximize) => {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
        Some(WindowOp::ToggleFullscreen) => {
            fullscreen::toggle(hwnd);
            // 全屏的进退靠改样式 + 摆放，系统是否派发 WM_SIZE 取决于前后尺寸是否变化，
            // 不能指望它来推状态；操作完成后主动推一次，快照即刻收敛。
            push_window_state(hwnd);
        }
        // SW_RESTORE 同时覆盖"从最大化还原"与"从最小化还原"；全屏中则先退出全屏
        // （回到进入前的样式与摆放，其中已含「此前是否最大化」），不再叠一次 SW_RESTORE。
        Some(WindowOp::Restore) => {
            if fullscreen::exit_if_fullscreen(hwnd) {
                push_window_state(hwnd);
            } else {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }
        Some(WindowOp::Show) => show_and_activate(hwnd),
        Some(WindowOp::Hide) => {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        // 只改 Z 序层：不动位置尺寸、不激活。
        Some(WindowOp::SetAlwaysOnTop(on)) => {
            let after = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
            let _ = SetWindowPos(
                hwnd,
                Some(after),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        None => {}
    }
}

/// 托盘消息处理。**严格分段，每段之间必须释放 `AppHost` 借用**（铁律 6）。
///
/// 托盘是重入风险最高的路径：右键菜单的 `TrackPopupMenu` 自带模态消息循环，菜单
/// 从弹出到用户点选之间的每一次鼠标移动都会重入窗口过程。
///
/// 分段按「这个 OS 调用会不会重入」切，两条路径互斥（非先后关系）：
/// - 点击路径：「取意图」（持借用）→「执行意图」（无借用）。
/// - 菜单路径：「建菜单」（持借用，不重入）→「弹菜单」（**必须无借用**，模态重入）
///   →「跑选中项」（持借用，只写意图）→「执行意图」（无借用）。
///
/// 动作分类由自由函数 `tray::classify` 完成，不碰 state——右键路径因此全程只在
/// 「建菜单」「跑选中项」两处取借用。
unsafe fn on_tray_message(lparam: LPARAM) {
    // 菜单要弹在一个能被前置的窗口名下：`TrackPopupMenu` 先 `SetForegroundWindow` 才能
    // 让菜单在点击别处时正常消失。有主窗就用主窗；常驻模式下没有主窗，改用 App 级宿主
    // ——它在那个模式下正是为此建成隐藏的顶层窗口而非 message-only（见 `create_app_host`）。
    let main = app_host().and_then(|h| h.main);
    let anchor = match main.or_else(|| {
        let h = app_host_hwnd();
        (!h.0.is_null()).then_some(h)
    }) {
        Some(h) => h,
        None => return,
    };
    match tray::classify(lparam) {
        tray::TrayEvent::Click(kind) => {
            // 取意图：借 host 跑回调；借用随本语句结束而释放。
            let actions = app_host()
                .and_then(|h| h.tray.as_mut())
                .map(|ts| tray::run_click(ts, kind))
                .unwrap_or_default();
            // 执行意图：已无借用。
            run_tray_actions(main, actions);
        }
        tray::TrayEvent::RightClick => {
            // 建菜单：借用内完成（CreatePopupMenu/AppendMenuW 均不重入）。
            let Some(menu) = app_host()
                .and_then(|h| h.tray.as_ref())
                .and_then(|ts| ts.build_menu())
            else {
                return;
            };
            // 弹菜单：**无借用**。菜单存续期间窗口过程会被反复重入。
            let id = tray::track_menu(anchor, menu);
            if id == 0 {
                return; // 用户取消
            }
            // 跑选中项：重借取意图，借用随语句释放。
            //
            // 若宿主窗口在弹菜单的模态循环里被销毁，其 `WM_DESTROY` 已先清零
            // GWLP_USERDATA 才 drop `AppHost`（见 `app_host_proc`），故此处
            // `app_host()` 返回 None 而非解引用已释放内存——这个顺序是本分段设计的前提。
            let actions = app_host()
                .and_then(|h| h.tray.as_mut())
                .map(|ts| ts.run_item(id))
                .unwrap_or_default();
            // 执行意图：已无借用。
            run_tray_actions(main, actions);
        }
        tray::TrayEvent::NotificationClick => {
            let actions = app_host()
                .and_then(|h| h.tray.as_mut())
                .map(tray::run_notification_click)
                .unwrap_or_default();
            run_tray_actions(main, actions);
        }
        tray::TrayEvent::NotificationGone => {
            if let Some(ts) = app_host().and_then(|h| h.tray.as_mut()) {
                tray::clear_notify_tag(ts);
            }
        }
        tray::TrayEvent::Other => {}
    }
    // 托盘回调与热键回调同属"不属于任何窗口"的入口，收尾也必须同一套：菜单项里
    // `set_tooltip` / `set_enabled` 的意图在零窗口时只有这里能落地
    // （`apply_tray_ops` 的另一个调用点在 `apply_window_op` 内，那是窗口路径）。
    //
    // 放在 match 之外、两条分支的公共出口：点击路径与菜单路径都要走到。此刻所有借用
    // 都已释放（每条分支内部自己保证），`Quit` 之后再跑一次也是安全的——宿主要到消息
    // 循环退出后才由 `destroy_app_host` 销毁，`TrayState` 此刻仍在世。
    apply_app_effects(false);
}

/// 按声明顺序执行托盘回调的意图队列。**调用方须已释放 `WindowState` 借用**——
/// Show/Hide/Quit 都会同步重入 `wnd_proc`。
///
/// 逐条执行且每条之间不持有借用，故「先 notify 再 show_window」这类组合成立。
///
/// `main` 为 `None` 即常驻模式（没有主窗）：显隐意图无处可施，静默跳过——那个模式下
/// 唤起界面的方式是 `TrayCtx::open_window`，回调写 `show_window()` 本就是配错了。
unsafe fn run_tray_actions(main: Option<HWND>, actions: Vec<tray::TrayAction>) {
    for action in actions {
        match action {
            // 显隐复用窗口操作通道：托盘与热键、事件路径的显隐语义必须一致
            // （例如 Show 需处理「窗口当前是最小化」的情形）。
            tray::TrayAction::Show => {
                if let Some(hwnd) = main {
                    run_window_op(hwnd, Some(WindowOp::Show));
                }
            }
            tray::TrayAction::Hide => {
                if let Some(hwnd) = main {
                    run_window_op(hwnd, Some(WindowOp::Hide));
                }
            }
            // 真实可见性说了算。最小化了也算"不可见"：那时用户按托盘图标要的显然是
            // 把窗口拿回来，而不是把一个已经看不见的窗口再藏一次。
            tray::TrayAction::Toggle => {
                if let Some(hwnd) = main {
                    let visible = IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool();
                    let op = if visible {
                        WindowOp::Hide
                    } else {
                        WindowOp::Show
                    };
                    run_window_op(hwnd, Some(op));
                }
            }
            // 位置标记：取队首那个配置建窗（见 `TrayAction::OpenWindow`）。
            tray::TrayAction::OpenWindow => open_callback_window(),
            // 键就在意图里，不必查旁路队列（见 `TrayAction::CloseWindow`）。
            tray::TrayAction::CloseWindow(key) => close_single_window(&key),
            // 不走 WindowOp：托盘「退出」是应用的唯一真实出口，**刻意绕过
            // `hide_on_close`**（否则开了关闭转隐藏的应用将永远退不掉）。
            //
            // 销毁**全部**窗口而不只是主窗口：退出说的是整个应用，留下一个设置子窗
            // 会让消息循环继续跑（最后一个窗口关闭才退出，见 `LiveWindows`），
            // 表现为「点了退出，托盘图标没了，程序还在」。
            //
            // `break` 丢弃 quit 之后的意图，是刻意的三重收口：窗口已销毁，后续意图
            // 本就无从生效（HWND 失效、`state_from` 取不到 state）；显式截断让这个
            // 事实可读，而非依赖两个不相干的兜底；也堵住「HWND 被系统回收后
            // `state_from` 取到另一个窗口的 state」这一理论缺口。macOS 侧
            // `NSApp::terminate` 本就不返回，两平台由此在构造上一致。
            tray::TrayAction::Quit => {
                // 常驻模式下 `WM_DESTROY` 不再发退出消息（零窗口是那个模式的常态），
                // 零窗口时上面更是一条 `WM_DESTROY` 都不产生——`quit_app` 负责补上。
                // 与宿主的 `WM_CLOSE` 共用它：托盘「退出」和「结束任务」必须同义。
                quit_app();
                break;
            }
            // 先取出投递目标释放借用，再调 Shell_NotifyIconW（它会跨线程发消息）。
            tray::TrayAction::Notify { title, body, tag } => {
                let target = app_host()
                    .and_then(|h| h.tray.as_ref())
                    .map(|ts| ts.notify_target());
                if let Some((h, uid)) = target {
                    tray::notify(h, uid, &title, &body);
                    if let Some(ts) = app_host().and_then(|host| host.tray.as_mut()) {
                        ts.remember_notify_tag(tag);
                    }
                }
            }
        }
    }
}

/// 显示并前置窗口：取消最小化 + 置前。
///
/// `SetForegroundWindow` 受系统前台激活权限限制——后台进程默认无权抢前台，调用会
/// 静默失败（窗口只在任务栏闪烁）。但**全局热键是系统认可的激活来源**：处理
/// `WM_HOTKEY` 期间本线程持有前台激活权，故经热键唤起时此处成立。
/// 托盘点击同理（用户交互授予）。
pub(crate) fn show_and_activate(hwnd: HWND) {
    unsafe {
        let activate = state_from(hwnd).is_none_or(|s| s.activate_on_show);
        if !activate {
            let was_hidden = !IsWindowVisible(hwnd).as_bool();
            show_window(hwnd);
            if was_hidden {
                notify_shown(hwnd);
            }
            return;
        }
        // 先问再显示：`ShowWindow` 之后 `IsWindowVisible` 恒为真，跃迁就无从判断了。
        let was_hidden = !IsWindowVisible(hwnd).as_bool();
        // 隐藏与最小化是**两个独立的位**，可以同时为真——`hide_on_minimize` 就是这么
        // 造出来的（先最小化、再 SW_HIDE）。那种复合态下单发 SW_RESTORE 只清得掉最小化，
        // 窗口仍然是隐藏的：点托盘图标看着毫无反应。所以先显示、再还原。
        //
        // 不能图省事换成一句 SW_SHOWNORMAL：它会把最大化过的窗口还原成普通大小，
        // 用户最大化着收进托盘，再拿回来就缩了。
        if was_hidden {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else if !was_hidden {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = SetForegroundWindow(hwnd);
        if was_hidden {
            notify_shown(hwnd);
        }
    }
}

/// 通知宿主"窗口刚被唤起"。
///
/// 放在 `ShowWindow`/`SetForegroundWindow` **之后**：那两个 API 会同步重入 `wnd_proc`
/// （WM_SHOWWINDOW/WM_ACTIVATE），期间若持着 `&mut WindowState` 就是别名 UB（铁律 6）。
/// 借用只活在取 repaint 那一条语句里。
unsafe fn notify_shown(hwnd: HWND) {
    let repaint = state_from(hwnd).is_some_and(|s| s.handler.on_window_shown());
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// 事件分发后执行待处理的原生文件对话框请求。此时 OS 鼠标捕获已在
/// `dispatch_pointer_event`/`dispatch_key_event` 里同步完毕，才轮到这个可能长时间
/// 阻塞、自带消息泵的调用——避免对话框存续期间本窗口仍持有 `SetCapture` 与其抢
/// 鼠标输入（见 `DialogRequest` 文档）。
///
/// 两段式：`state_from` 的借用在取出请求的那条语句结束后即释放，`req.run()` 触发的
/// 重入（对话框消息泵期间本窗口 WM_PAINT/WM_TIMER 等会重新进入 wnd_proc）不会与之
/// 产生 `&mut` 别名。
unsafe fn apply_dialog_request(hwnd: HWND) {
    let req = state_from(hwnd).and_then(|s| s.handler.take_dialog_request());
    let Some(req) = req else { return };
    req.run();
    // 延续回调多半间接改了 Signal 状态而不经过脏区系统，保守整窗重绘。
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// 用系统默认程序打开 URL/路径（`ShellExecuteW` 的 "open" 动词）。fire-and-forget，忽略结果。
pub fn open_url(url: &str) {
    let verb = w!("open");
    let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        ShellExecuteW(
            None,
            verb,
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// 把宿主现算出来的窗口标题推给系统。没变化时 `take_window_title` 返回 `None`，
/// 这里一次 OS 调用都不发——`SetWindowTextW` 会同步重绘非客户区，不是免费的。
///
/// 两段式同 `apply_window_op`：借用在取出标题那条语句结束时释放，`SetWindowTextW`
/// 会同步派发 `WM_SETTEXT` 重入 `wnd_proc`（铁律 6）。
unsafe fn apply_window_title(hwnd: HWND) {
    let title = state_from(hwnd).and_then(|s| s.handler.take_window_title());
    if let Some(title) = title {
        let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let _ =
            windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
    }
}

/// 用户偏好的界面语言（BCP-47，按优先级排序）。
///
/// 用 `GetUserPreferredUILanguages` 而不是 `GetUserDefaultLocaleName`：后者给的是**区域
/// 格式**（数字/日期的写法），与「界面用哪种语言」是两个设置项——把系统语言设成英文、
/// 区域留在中国的机器相当常见，读错那个会把英文界面的用户判成中文。
///
/// 返回的是双 NUL 结尾的多串：每种语言一串，整体再以一个空串收尾。
pub fn system_locales() -> Vec<String> {
    use windows::core::PWSTR;
    use windows::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    unsafe {
        let mut count: u32 = 0;
        let mut chars: u32 = 0;
        // 第一次调用只问长度（缓冲区传 None）。
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, None, &mut chars).is_err()
            || chars == 0
        {
            return Vec::new();
        }
        let mut buf = vec![0u16; chars as usize];
        if GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            Some(PWSTR(buf.as_mut_ptr())),
            &mut chars,
        )
        .is_err()
        {
            return Vec::new();
        }
        buf.truncate(chars as usize);
        buf.split(|c| *c == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }
}

/// 由期望逻辑客户区尺寸 + scale + dpi 反算窗口外框物理尺寸（含标题栏/边框）。
///
/// 无边框窗口外框即客户区：它的非客户区由 `handle_nccalcsize` 整个消掉，再按带框窗口
/// 反算加进去的标题栏与边框会**原样变成客户区**——窗口比请求的大出一圈（100% 下约
/// 宽 +16、高 +39），布局按大的那份排，按请求尺寸画的内容右下就露出一条底色。
unsafe fn frame_size_for_client(
    logical_w: i32,
    logical_h: i32,
    scale: f32,
    dpi: u32,
    frameless: bool,
    ex_style: WINDOW_EX_STYLE,
) -> (i32, i32) {
    let cw = (logical_w as f32 * scale).round() as i32;
    let ch = (logical_h as f32 * scale).round() as i32;
    if frameless {
        return (cw, ch);
    }
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: cw,
        bottom: ch,
    };
    let _ = AdjustWindowRectExForDpi(&mut rc, WS_OVERLAPPEDWINDOW, false, ex_style, dpi);
    (rc.right - rc.left, rc.bottom - rc.top)
}

/// 从 lParam 解出客户区坐标，构造并分发指针事件。
///
/// 两段式：先借 state 分发事件并读取意图，**释放借用后**再调用会同步重入
/// WndProc 的 OS API（SetCapture/ReleaseCapture/DestroyWindow），避免 &mut 别名 UB。
unsafe fn handle_pointer(hwnd: HWND, kind: PointerKind, button: MouseButton, lparam: LPARAM) {
    let x = (lparam.0 & 0xffff) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
    handle_pointer_at(hwnd, kind, button, x, y);
}

/// 同 [`handle_pointer`]，但直接收**已经是客户区物理像素**的坐标。
///
/// 单独一份是因为坐标来源有两种约定：客户区消息（`WM_*BUTTON*`）的 lParam 本就是客户区
/// 坐标，而非客户区消息（`WM_NC*`）的 lParam 是**屏幕**坐标、须先 `ScreenToClient`。
/// 让两种约定各自在调用方转换完再进来，比在这里塞一个"要不要转"的开关更难写错。
unsafe fn handle_pointer_at(hwnd: HWND, kind: PointerKind, button: MouseButton, x: i32, y: i32) {
    // 触摸提升的鼠标消息：忽略（触摸已由 WM_TOUCH 完整处理，避免点击双重触发）。
    if is_touch_event() {
        return;
    }
    // 仅按下时计算连续点击数；其余动作恒为单击。
    let click_count = if matches!(kind, PointerKind::Down) {
        let btn = match button {
            MouseButton::Left => 1,
            MouseButton::Right => 2,
            MouseButton::Middle => 3,
        };
        let now = GetMessageTime() as u32;
        let dbl = GetDoubleClickTime();
        // SM_CXDOUBLECLK/SM_CYDOUBLECLK 是双击矩形的**全宽/全高**，以首击为中心，
        // 故每侧容差为其一半（与 |x-x0|<=dx 比较）。
        let dx = GetSystemMetrics(SM_CXDOUBLECLK) / 2;
        let dy = GetSystemMetrics(SM_CYDOUBLECLK) / 2;
        state_from(hwnd)
            .map(|s| s.last_click.bump(btn, x, y, now, dbl, dx, dy))
            .unwrap_or(1)
    } else {
        1
    };
    let mods = pointer_mods();
    dispatch_pointer_event(
        hwnd,
        PointerEvent {
            kind,
            pos: Point::new(x, y),
            button,
            click_count,
            mods,
        },
    );
}

/// 当前消息时刻的修饰键状态（`GetKeyState` 跟随消息队列，与该鼠标消息同步）。
unsafe fn pointer_mods() -> crate::event::Mods {
    let down = |vk: VIRTUAL_KEY| (GetKeyState(vk.0 as i32) as u16 & 0x8000) != 0;
    crate::event::Mods {
        ctrl: down(VK_CONTROL),
        alt: down(VK_MENU),
        shift: down(VK_SHIFT),
        meta: down(VK_LWIN) || down(VK_RWIN),
    }
}

/// 向系统申请鼠标离开通知（含非客户区），离开时收到 WM_MOUSELEAVE / WM_NCMOUSELEAVE。
/// 申请是一次性的，系统在投递离开消息后即注销，故离开后需重新申请（由下次 Move 触发）。
unsafe fn track_mouse_leave(hwnd: HWND) {
    let Some(state) = state_from(hwnd) else {
        return;
    };
    if state.mouse_tracked {
        return;
    }
    state.mouse_tracked = true;
    // 只追踪"离开客户区"（→ WM_MOUSELEAVE）。切勿加 TME_NONCLIENT：光标本在客户区时
    // 它会让系统立刻投递 WM_NCMOUSELEAVE，把刚设置的 hover 瞬间清掉（表现为完全没高亮）。
    let mut tme = TRACKMOUSEEVENT {
        cbSize: core::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    let _ = TrackMouseEvent(&mut tme);
}

/// 清除悬停态：派发一个落在所有节点之外的 Move（命中 None → 原 hover 控件收到 Leave）。
/// 用于鼠标离开窗口（WM_MOUSELEAVE / WM_NCMOUSELEAVE）——此时无有意义的位置可用。
unsafe fn clear_hover(hwnd: HWND) {
    dispatch_pointer_event(
        hwnd,
        PointerEvent::single(PointerKind::Move, Point::new(-1, -1), MouseButton::Left),
    );
}

/// 非客户区鼠标移动（WM_NCMOUSEMOVE，lParam 为**屏幕坐标**）：转客户坐标后按真实位置补发 Move。
/// 让 hover 随实际命中走——拖动区会清掉按钮残留高亮，而按钮顶部 HTTOP 缩放条仍命中按钮保留高亮。
unsafe fn handle_nc_mouse_move(hwnd: HWND, lparam: LPARAM) {
    let mut pt = POINT {
        x: (lparam.0 & 0xffff) as i16 as i32,
        y: ((lparam.0 >> 16) & 0xffff) as i16 as i32,
    };
    let _ = ScreenToClient(hwnd, &mut pt);
    dispatch_pointer_event(
        hwnd,
        PointerEvent::single(PointerKind::Move, Point::new(pt.x, pt.y), MouseButton::Left),
    );
}

/// WM_MOUSEWHEEL / WM_MOUSEHWHEEL：高位字为滚动量（±120/刻度），lParam 为屏幕坐标需转客户区。
///
/// 横向消息的正值是**向右**，`PointerKind::HWheel` 约定正=向左，故取反。带上修饰键：
/// Shift+竖向滚轮由滚动容器转成横向。
unsafe fn handle_wheel(hwnd: HWND, wparam: WPARAM, lparam: LPARAM, horizontal: bool) {
    let delta = ((wparam.0 >> 16) & 0xffff) as i16 as i32;
    let kind = if horizontal {
        PointerKind::HWheel(-delta)
    } else {
        PointerKind::Wheel(delta)
    };
    let mut pt = POINT {
        x: (lparam.0 & 0xffff) as i16 as i32,
        y: ((lparam.0 >> 16) & 0xffff) as i16 as i32,
    };
    let _ = ScreenToClient(hwnd, &mut pt);
    dispatch_pointer_event(
        hwnd,
        PointerEvent::single_with(
            kind,
            Point::new(pt.x, pt.y),
            MouseButton::Left,
            pointer_mods(),
        ),
    );
}

/// 指针事件分发的公共两段式实现（事件分发 + OS 捕获同步 + 关闭）。
unsafe fn dispatch_pointer_event(hwnd: HWND, ev: PointerEvent) {
    if matches!(ev.kind, PointerKind::Down) {
        interrupt_composition(hwnd);
    }
    let (repaint, active, was_capturing, close) = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        // 风险窗口：on_pointer 回调栈内 OS 捕获尚未同步，见 EventDispatchGuard 文档。
        let _guard = super::EventDispatchGuard::enter();
        let repaint = state.handler.on_pointer(ev);
        (
            repaint,
            state.handler.capture_active(),
            state.capturing,
            state.handler.wants_close(),
        )
    };
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    // 同步 OS 指针捕获（此处无 state 借用，重入安全）。
    if active && !was_capturing {
        SetCapture(hwnd);
        if let Some(s) = state_from(hwnd) {
            s.capturing = true;
        }
    } else if !active && was_capturing {
        let _ = ReleaseCapture();
        if let Some(s) = state_from(hwnd) {
            s.capturing = false;
        }
    }
    // 点击可能换了焦点：输入法开关当场跟上，不等下一帧（见 `sync_ime`）。
    sync_ime(hwnd, false);
    // 点击可能改了光标形状；Down / Up 之后系统不会补发 WM_SETCURSOR。
    sync_cursor(hwnd);
    // 自定义标题栏按钮请求的窗口操作（最小化/最大化）；在可能的关窗之前执行。
    apply_window_op(hwnd);
    // 原生文件对话框请求：此时 OS 捕获已在上面同步完毕，才轮到这个阻塞调用。
    apply_dialog_request(hwnd);
    if close {
        destroy_window(hwnd);
    }
}

/// WM_DPICHANGED：DPI 变化（拖到不同缩放显示器）。按建议矩形调窗口尺寸并更新内容缩放。
unsafe fn handle_dpi_changed(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    let dpi = (wparam.0 & 0xffff) as u32;
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    // lParam 指向系统建议的新窗口矩形，先据此重定位/缩放窗口（无 state 借用，重入安全）。
    let prc = lparam.0 as *const RECT;
    if !prc.is_null() {
        let r = &*prc;
        let _ = SetWindowPos(
            hwnd,
            None,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    if let Some(s) = state_from(hwnd) {
        s.handler.set_scale(scale);
    }
    // 图标按新 DPI 重画：窗口拖到另一块缩放比不同的屏上，任务栏要的像素数跟着变，
    // 不重画就等着被系统拉伸。固定位图源重画也还是那一张，跳过。
    let resized = state_from(hwnd)
        .and_then(|s| s.icon_src.clone())
        .filter(|src| src.is_sized());
    if let Some(src) = resized {
        apply_window_icon(hwnd, &src);
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// 当前消息是否来自触摸/笔（被提升为鼠标消息时附加信息带 0xFF515700 签名）。
/// 用于在鼠标路径忽略触摸提升的重复消息——触摸统一由 WM_TOUCH 处理。
unsafe fn is_touch_event() -> bool {
    const SIGNATURE: usize = 0xFF51_5700;
    const MASK: usize = 0xFFFF_FF00;
    (GetMessageExtraInfo().0 as usize & MASK) == SIGNATURE
}

/// 解码 WM_TOUCH 原始触摸点，对主接触点跑触摸状态机。坐标为屏幕 1/100 像素。
/// 调用方消费后返回 0（不交 DefWindowProc，故不会再有重复的鼠标提升消息）。
unsafe fn handle_touch_input(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    let count = wparam.0 & 0xffff;
    if count == 0 {
        return;
    }
    let hti = HTOUCHINPUT(lparam.0 as *mut c_void);
    // 最多取 8 指；单指滚动只用主接触点。
    let mut inputs = [TOUCHINPUT::default(); 8];
    let n = count.min(inputs.len());
    let ok = GetTouchInputInfo(hti, &mut inputs[..n], size_of::<TOUCHINPUT>() as i32).is_ok();
    let _ = CloseTouchInputHandle(hti);
    if !ok {
        return;
    }
    // 主接触点（首个）。屏幕 1/100 像素 → 客户区物理像素。
    let ti = inputs[0];
    let mut pt = POINT {
        x: ti.x / 100,
        y: ti.y / 100,
    };
    let _ = ScreenToClient(hwnd, &mut pt);
    let kind = if ti.dwFlags.0 & TOUCHEVENTF_DOWN.0 != 0 {
        PointerKind::Down
    } else if ti.dwFlags.0 & TOUCHEVENTF_UP.0 != 0 {
        PointerKind::Up
    } else if ti.dwFlags.0 & TOUCHEVENTF_MOVE.0 != 0 {
        PointerKind::Move
    } else {
        return;
    };
    // 当前触摸消息时间（与移动采样同源），用于估算释放速度。
    let t = GetMessageTime() as u32;
    handle_touch(hwnd, kind, pt.x, pt.y, t);
}

/// 触摸状态机：按下抬起未越阈值=点击（合成正常派发）；越阈值后拖动=滚动手指下的容器；
/// 松手带速度=惯性滑动。两段式：每次先借 state 读/写触摸态，释放后再调可能重入的分发。
unsafe fn handle_touch(hwnd: HWND, kind: PointerKind, x: i32, y: i32, t: u32) {
    match kind {
        PointerKind::Down => {
            // 新触摸按下：打断进行中的惯性滑动（停住动量）。
            cancel_fling(hwnd);
            if let Some(s) = state_from(hwnd) {
                s.touch = Touch {
                    down: true,
                    start: (x, y),
                    last: (x, y),
                    last_t: t,
                    ..Touch::default()
                };
            }
        }
        PointerKind::Move => {
            let Some(prev) = state_from(hwnd).map(|s| s.touch) else {
                return;
            };
            if !prev.down {
                return;
            }
            let (dx, dy) = (x - prev.last.0, y - prev.last.1);
            // 估算瞬时速度并低通平滑（dt=0 的重复样本跳过，避免除零）。
            let dt = t.wrapping_sub(prev.last_t) as i32;
            let smooth = |v: f32, d: i32| {
                if dt > 0 {
                    v * (1.0 - TOUCH_VEL_SMOOTH) + (d as f32 / dt as f32) * TOUCH_VEL_SMOOTH
                } else {
                    v
                }
            };
            let (vx, vy) = (smooth(prev.vx, dx), smooth(prev.vy, dy));
            let axis = prev.axis.or_else(|| {
                let state = state_from(hwnd)?;
                let pos = Point::new(x, y);
                crate::platform::touch_lock_axis(
                    x - prev.start.0,
                    y - prev.start.1,
                    TOUCH_THRESHOLD,
                    |a| state.handler.can_pan(pos, a),
                )
            });
            if let Some(s) = state_from(hwnd) {
                s.touch.last = (x, y);
                s.touch.last_t = t;
                s.touch.vx = vx;
                s.touch.vy = vy;
                s.touch.axis = axis;
            }
            if let Some(axis) = axis {
                let d = if axis == Axis::Horizontal { dx } else { dy };
                dispatch_pan(hwnd, Point::new(x, y), axis, d);
            }
        }
        PointerKind::Up => {
            let Some(prev) = state_from(hwnd).map(|s| s.touch) else {
                return;
            };
            if let Some(s) = state_from(hwnd) {
                s.touch.down = false;
                s.touch.axis = None;
            }
            match (prev.down, prev.axis) {
                // 拖动滚动后松手：按锁定轴的释放速度启动惯性滑动（速度过低时宿主会忽略）。
                (true, Some(axis)) => {
                    let v = if axis == Axis::Horizontal {
                        prev.vx
                    } else {
                        prev.vy
                    };
                    dispatch_fling(hwnd, Point::new(x, y), axis, v);
                }
                // 未进入滚动 → 视为点击：在起点合成按下，抬起处合成抬起，走正常派发。
                (true, None) => {
                    let start = prev.start;
                    dispatch_pointer_event(
                        hwnd,
                        PointerEvent::single(
                            PointerKind::Down,
                            Point::new(start.0, start.1),
                            MouseButton::Left,
                        ),
                    );
                    dispatch_pointer_event(
                        hwnd,
                        PointerEvent::single(PointerKind::Up, Point::new(x, y), MouseButton::Left),
                    );
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// 触摸滚动：把沿 `axis` 的位移 `d` 注入手指下的滚动容器（两段式：借用读取后释放再 InvalidateRect）。
unsafe fn dispatch_pan(hwnd: HWND, pos: Point, axis: Axis, d: i32) {
    let repaint = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        state.handler.on_pan(pos, axis, d)
    };
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// 触摸松手：按释放速度启动惯性滑动。启动后触发首帧，其余由动画循环按帧推进。
unsafe fn dispatch_fling(hwnd: HWND, pos: Point, axis: Axis, v: f32) {
    let started = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        state.handler.start_fling(pos, axis, v)
    };
    if started {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// 打断进行中的惯性滑动（新触摸按下时调用）。
unsafe fn cancel_fling(hwnd: HWND) {
    let repaint = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        state.handler.cancel_fling()
    };
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// 同步输入法（分发之后 `reposition = false`；绘制之后 `true`）：
///
/// - 焦点文本控件换人且正在组合 → 取消这次组合。此时焦点已经换了，若改为提交，上屏的字会
///   送进**新**焦点，比丢掉还糟；未上屏的拼音丢掉是各应用的常见行为。（点击换焦点的情形在
///   分发之前已按 `ImeInterrupt` 处理过，见 `interrupt_composition`，走到这里的是程序移焦点。）
/// - 焦点不是可输入文本（按钮、列表、无焦点）或是密码框 → 摘掉输入法上下文，回到普通文本
///   框再挂回。否则中文输入法在按钮上照样能打出组合串、无处可去；密码框会被联想与记忆。
/// - `reposition` 且正在组合、或光标位置变了 → 按**本帧刚算出**的光标重报位置（不在组合中也报，
///   见函数末尾）。组合消息到达时报的是上一帧的
///   光标：光标刚滚回可视区、还没排过版时取不到位置，候选窗就落到客户区左上角。绘制后统一
///   重报覆盖所有「布局变了」的情形，也不必在组合消息里补帧（提交那一刻补帧会把「拼音没了、
///   汉字还没到」的中间态画上屏）。
///
/// 开关只看焦点控件接不接受输入法，不依赖本帧光标，故按键 / 点击分发之后当场再同步一次：
/// WM_PAINT 是队列空了才合成的低优先级消息，只在绘制后同步的话，Tab 之后连打的几个字母会
/// 先按旧的开关状态交给输入法。
///
/// 两段式（铁律 6）：读完状态放掉借用再调 Imm*，后者可能同步回进 `wnd_proc`（取消组合会
/// 立刻收到 `WM_IME_ENDCOMPOSITION`）。
unsafe fn sync_ime(hwnd: HWND, reposition: bool) {
    let Some((field, prev, composing, enabled)) = state_from(hwnd).map(|s| {
        let field = s.handler.ime_field();
        let prev = std::mem::replace(&mut s.ime_field, field);
        (field, prev, s.ime_composing, s.ime_enabled)
    }) else {
        return;
    };
    let plan = ime_sync_plan(prev, field, composing, enabled);
    if plan.cancel_composition {
        let himc = ImmGetContext(hwnd);
        if !himc.0.is_null() {
            let _ = ImmNotifyIME(himc, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
            let _ = ImmReleaseContext(hwnd, himc);
        }
    }
    if let Some(want) = plan.set_enabled {
        // 先记下新状态再调 OS：摘上下文时输入法可能同步上屏，`commit_ime_result` → 分发按键 →
        // 嵌套的 `sync_ime` 若读到旧值，会在这次调用里面再关开一遍。
        if let Some(s) = state_from(hwnd) {
            s.ime_enabled = Some(want);
            // 摘掉期间输入法拿不到位置；挂回后当作没报过，下一帧重报。
            s.ime_pos = None;
        }
        // NULL 上下文 + 0 = 摘掉；IACE_DEFAULT = 挂回窗口的默认上下文。
        let _ = ImmAssociateContextEx(hwnd, HIMC::default(), if want { IACE_DEFAULT } else { 0 });
        // 摘掉时若组合态还挂着（TSF 输入法可能延后、甚至不再发 WM_IME_ENDCOMPOSITION），
        // 主动收尾——否则控件一直藏着自绘光标。
        let repaint = state_from(hwnd).is_some_and(|s| {
            let stale = !want && std::mem::replace(&mut s.ime_composing, false);
            stale && end_composition_ui(s)
        });
        if repaint {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
    // 不在组合时也跟着光标报：经 TSF 的输入法（清风、Rime 等）在组合开始那一刻就按手里的位置
    // 弹候选窗，等 `WM_IME_STARTCOMPOSITION` 再报，第一眼看到的是上一次组合的位置。
    let report = reposition
        && state_from(hwnd).is_some_and(|s| {
            should_report_position(
                s.ime_enabled,
                s.ime_composing,
                s.handler.ime_caret(),
                s.ime_pos,
            )
        });
    if report {
        handle_ime_position(hwnd);
    }
}

/// 绘制后要不要向输入法重报光标位置：上下文挂着、焦点有光标，且在组合中（候选窗随组合进度
/// 移动，次次都报）或光标位置变了。光标闪烁这类不动位置的帧不碰输入法。
fn should_report_position(
    enabled: Option<bool>,
    composing: bool,
    caret: Option<(i32, i32, i32)>,
    last: Option<(i32, i32, i32)>,
) -> bool {
    enabled == Some(true) && caret.is_some() && (composing || caret != last)
}

/// 组合中按下鼠标：按 [`ImeInterrupt`](crate::platform::ImeInterrupt) 先把组合收掉，再分发这次点击。
///
/// 必须在分发**之前**：点击会移动光标、甚至换焦点，之后才上屏的字就落到了新位置。上屏结果由
/// `WM_IME_COMPOSITION` 当场送进控件（见那条臂），只要输入法在 `ImmNotifyIME` 内同步发出它，字就
/// 落在原位置。输入法若改为异步上屏，字会晚到并落在新光标处——那是它自己的行为，记一行日志备查。
unsafe fn interrupt_composition(hwnd: HWND) {
    let composing = state_from(hwnd).is_some_and(|s| s.ime_composing);
    log::trace!("ime: 按下鼠标，组合中={composing}");
    let Some(action) = interrupt_action(IME_INTERRUPT.with(Cell::get), composing) else {
        return;
    };
    let himc = ImmGetContext(hwnd);
    if himc.0.is_null() {
        return;
    }
    let _ = ImmNotifyIME(himc, NI_COMPOSITIONSTR, action, 0);
    let _ = ImmReleaseContext(hwnd, himc);
    if state_from(hwnd).is_some_and(|s| s.ime_composing) {
        log::debug!("ime: 点击打断组合后输入法未同步结束组合（{action:?}）");
    }
}

/// 组合中按下鼠标时要发给输入法的 `CPS_*`；`None` = 不干预。
fn interrupt_action(
    policy: crate::platform::ImeInterrupt,
    composing: bool,
) -> Option<NOTIFY_IME_INDEX> {
    use crate::platform::ImeInterrupt;
    if !composing {
        return None;
    }
    match policy {
        ImeInterrupt::Commit => Some(CPS_COMPLETE),
        ImeInterrupt::Cancel => Some(CPS_CANCEL),
        ImeInterrupt::Ime => None,
    }
}

/// 读出这次上屏的串，逐字作为 `Key::Char` 送给焦点（与 `WM_CHAR` 同一条通路，控制字符跳过）。
unsafe fn commit_ime_result(hwnd: HWND) {
    let himc = ImmGetContext(hwnd);
    if himc.0.is_null() {
        return;
    }
    let buf = read_comp_utf16(himc, GCS_RESULTSTR);
    let _ = ImmReleaseContext(hwnd, himc);
    log::debug!("ime: 上屏 {} 个 UTF-16 码元", buf.len());
    for c in char::decode_utf16(buf).filter_map(Result::ok) {
        if c.is_control() {
            continue;
        }
        dispatch_key_event(
            hwnd,
            KeyEvent {
                key: Key::Char(c),
                pressed: true,
                shift: false,
                ctrl: false,
                alt: false,
                meta: false,
            },
        );
    }
}

/// 组合结束时撤掉控件上的组合态：内联模式清掉合成串，系统绘制模式恢复自绘光标。返回是否要重绘。
fn end_composition_ui(s: &mut WindowState) -> bool {
    if IME_INLINE.with(Cell::get) {
        s.handler.set_ime_preedit(&crate::event::Preedit::default())
    } else {
        s.handler.set_ime_composing(false)
    }
}

/// 读一段组合信息（`GCS_COMPSTR` / `GCS_RESULTSTR` / `GCS_COMPATTR` 等），按字节取回。
/// 返回值单位是字节，负数是错误码，一律当空处理。
unsafe fn read_comp_bytes(himc: HIMC, kind: IME_COMPOSITION_STRING) -> Vec<u8> {
    let bytes = ImmGetCompositionStringW(himc, kind, None, 0);
    if bytes <= 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; bytes as usize];
    let got = ImmGetCompositionStringW(himc, kind, Some(buf.as_mut_ptr().cast()), buf.len() as u32);
    buf.truncate(got.max(0) as usize);
    buf
}

/// 同 [`read_comp_bytes`]，按 UTF-16 码元取回（串类信息）。
unsafe fn read_comp_utf16(himc: HIMC, kind: IME_COMPOSITION_STRING) -> Vec<u16> {
    read_comp_bytes(himc, kind)
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes(*b))
        .collect()
}

/// 内联模式的 `WM_IME_COMPOSITION`：上屏的字送进焦点，组合串交控件自己画，都不交默认处理。
///
/// 次序与 macOS `insertText:` 相同：先撤掉合成串再送上屏的字（字要插在合成串原来的位置，
/// 而不是合成串之后），最后挂上同一条消息里可能带着的下一段组合串。
unsafe fn handle_inline_composition(hwnd: HWND, flags: u32) {
    let empty = crate::event::Preedit::default();
    let plan = inline_plan(flags);
    let mut repaint = false;
    if plan.commit {
        repaint |= state_from(hwnd).is_some_and(|s| s.handler.set_ime_preedit(&empty));
        commit_ime_result(hwnd);
    }
    if plan.reread {
        let himc = ImmGetContext(hwnd);
        if !himc.0.is_null() {
            let text = read_comp_utf16(himc, GCS_COMPSTR);
            let attrs = read_comp_bytes(himc, GCS_COMPATTR);
            let cursor = ImmGetCompositionStringW(himc, GCS_CURSORPOS, None, 0);
            let _ = ImmReleaseContext(hwnd, himc);
            let mut pe = preedit_from_imm(&text, cursor, &attrs);
            // 输入法配置的线型与颜色只在 TSF 里有；读不到（纯 IMM 输入法等）就留空走默认画法。
            if pe.is_active() {
                pe.spans = tsf::display_spans(&text);
            }
            repaint |= state_from(hwnd).is_some_and(|s| s.handler.set_ime_preedit(&pe));
        }
    } else if plan.clear {
        repaint |= state_from(hwnd).is_some_and(|s| s.handler.set_ime_preedit(&empty));
    }
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    handle_ime_position(hwnd);
}

/// 内联模式下一条 `WM_IME_COMPOSITION` 要做的事（见 [`inline_plan`]）。
#[derive(Debug, PartialEq, Eq)]
struct InlinePlan {
    /// 有上屏的字：先撤合成串，再把字送进焦点。
    commit: bool,
    /// 组合串、光标或分句变了：重读一遍交给控件。
    reread: bool,
    /// 什么标志都没有：组合串被清空了（输入法里退格删光等）。
    clear: bool,
}

fn inline_plan(flags: u32) -> InlinePlan {
    // 不只看 GCS_COMPSTR：日文输入法在组合串里移光标、换分句时可能只报光标或属性。
    let comp = GCS_COMPSTR.0 | GCS_COMPATTR.0 | GCS_COMPCLAUSE.0 | GCS_CURSORPOS.0;
    InlinePlan {
        commit: flags & GCS_RESULTSTR.0 != 0,
        reread: flags & comp != 0,
        clear: flags == 0,
    }
}

/// 把 IMM 给的组合串、光标（UTF-16 下标）与逐码元属性换成 [`Preedit`](crate::event::Preedit)
/// （字符下标）。选中分句取属性为「目标」（`ATTR_TARGET_*`）的那一段；整串都是目标或没有目标
/// 时不标分句（中文拼音通常如此）。光标越界退到末尾，与 macOS 同。
fn preedit_from_imm(text: &[u16], cursor: i32, attrs: &[u8]) -> crate::event::Preedit {
    let s: String = char::decode_utf16(text.iter().copied())
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    // UTF-16 下标 → 字符下标：数下标之前有几个非低代理码元。
    let to_char = |u: usize| {
        text[..u.min(text.len())]
            .iter()
            .filter(|&&c| !(0xDC00..=0xDFFF).contains(&c))
            .count()
    };
    let n = s.chars().count();
    let caret = match usize::try_from(cursor) {
        Ok(c) if c <= text.len() => to_char(c),
        _ => n,
    };
    let is_target = |a: &u8| {
        let a = u32::from(*a);
        a == ATTR_TARGET_CONVERTED || a == ATTR_TARGET_NOTCONVERTED
    };
    let attrs = &attrs[..attrs.len().min(text.len())];
    let sel = attrs.iter().position(is_target).and_then(|start| {
        let end = attrs[start..]
            .iter()
            .position(|a| !is_target(a))
            .map_or(attrs.len(), |k| start + k);
        let (a, b) = (to_char(start), to_char(end));
        (b > a && !(a == 0 && b == n)).then_some((a, b))
    });
    crate::event::Preedit {
        text: s,
        caret,
        sel,
        spans: Vec::new(),
    }
}

/// `WM_IME_COMPOSITION` 怎么处理（纯函数，便于单测）。
#[derive(Debug, PartialEq)]
struct CompositionPlan {
    /// 带上屏结果：由我们读出并送进焦点。
    commit: bool,
    /// 交给 `DefWindowProc` 的标志；`None` = 不交（只有上屏、没有组合串，默认处理已无事可做）。
    forward: Option<u32>,
}

fn composition_plan(flags: u32) -> CompositionPlan {
    if flags & GCS_RESULTSTR.0 == 0 {
        // 没有上屏（含 lparam 为 0 的「组合被清空」）：原样交默认处理。
        return CompositionPlan {
            commit: false,
            forward: Some(flags),
        };
    }
    let rest = strip_result_flags(flags);
    CompositionPlan {
        commit: true,
        forward: (rest != 0).then_some(rest),
    }
}

/// 从 `WM_IME_COMPOSITION` 的标志里摘掉上屏相关的几位（上屏已由我们处理），保留组合串的部分。
fn strip_result_flags(flags: u32) -> u32 {
    flags & !(GCS_RESULTSTR.0 | GCS_RESULTREADSTR.0 | GCS_RESULTCLAUSE.0 | GCS_RESULTREADCLAUSE.0)
}

/// `sync_ime` 要做的事（纯函数，便于单测）。
#[derive(Debug, PartialEq)]
struct ImeSyncPlan {
    /// 焦点换人时正在组合：取消这次组合。
    cancel_composition: bool,
    /// 要把输入法上下文挂上（`true`）还是摘掉（`false`）；`None` = 不变。
    set_enabled: Option<bool>,
}

/// 由「上次 / 这次的焦点文本控件、是否在组合、上下文当前是否挂着」算出要做的事。
/// 能输入的判据是焦点控件接受输入法（`ime_field` 为 `Some`，见 `Widget::accepts_ime`）且不是
/// 密码框。
fn ime_sync_plan(
    prev: Option<crate::event::ImeField>,
    now: Option<crate::event::ImeField>,
    composing: bool,
    enabled: Option<bool>,
) -> ImeSyncPlan {
    let focus_changed = prev.map(|f| f.id) != now.map(|f| f.id);
    let want = now.is_some_and(|f| !f.hints.password);
    ImeSyncPlan {
        // 焦点没换、但控件变得不接受输入（运行期切成密码框 / 只读）也先取消：直接摘掉上下文
        // 的话，未上屏的串留在默认上下文里，下次挂回时又冒出来。
        cancel_composition: composing && (focus_changed || !want),
        set_enabled: (enabled != Some(want)).then_some(want),
    }
}

/// 把输入法合成窗 + 候选窗定位到焦点文本控件的光标处。
/// 光标位置由 handler 提供（物理像素、相对客户区），无文本焦点时不动作。
unsafe fn handle_ime_position(hwnd: HWND) {
    // 两段式：先把要的都读出来、放掉 state 借用，再调 Imm*（可能同步回进 wnd_proc）。
    let (caret, family, area) = match state_from(hwnd) {
        Some(s) => (
            s.handler.ime_caret(),
            s.handler.ime_font_family(),
            s.handler.ime_area(),
        ),
        None => return,
    };
    let Some((x, y, h)) = caret else { return };
    // 拿不到上下文也记下：否则此后每帧都判定「位置变了」，光标闪烁也去调 ImmGetContext。
    if let Some(s) = state_from(hwnd) {
        s.ime_pos = caret;
    }
    let himc = ImmGetContext(hwnd);
    if himc.0.is_null() {
        return; // 无输入法上下文
    }
    // 合成串字体：按 caret 物理高度设字高（h 已含 DPI scale），使 IME 内联绘制的
    // 合成串与我们自绘、已缩放的上屏文字大小一致。不设则 IME 用默认未缩放字体，
    // 高 DPI 下合成串明显偏小（上屏后正常）。lfFaceName 取焦点控件实际用的字族（含主题
    // 默认字族），没有则用与正文渲染同款的平台默认；留空时系统常回退到陈旧的 SimSun/宋体，
    // 与我们自绘文字观感不一致。lfFaceName 定长 32 且须留 NUL。
    let mut lf = LOGFONTW {
        lfHeight: h,
        lfCharSet: DEFAULT_CHARSET,
        ..Default::default()
    };
    // 超长名字不截断：截出来的半个名字匹配不到任何字体（还可能劈开代理对），GDI 会静默落回
    // 宋体——正是这里要避免的。放不下就用平台默认。
    let face_len = lf.lfFaceName.len() - 1;
    let face = family
        .as_deref()
        .filter(|f| f.encode_utf16().count() <= face_len)
        .unwrap_or(crate::text::dwrite::DEFAULT_FAMILY);
    for (dst, src) in lf.lfFaceName.iter_mut().zip(face.encode_utf16()) {
        *dst = src;
    }
    let _ = ImmSetCompositionFontW(himc, &lf);
    // 合成串定位在光标处（系统自画合成串时，光标停在插入点，即合成串的起点）。
    // `rcArea` 按文档只在 `CFS_RECT` 下才读；这里仍用 `CFS_POINT`（改成按矩形折行需要真机
    // 逐个输入法验证），填上焦点控件矩形只是无害的预留。
    let area = area
        .map(|(ax, ay, aw, ah)| RECT {
            left: ax,
            top: ay,
            right: ax + aw,
            bottom: ay + ah,
        })
        .unwrap_or_default();
    let cf = COMPOSITIONFORM {
        dwStyle: CFS_POINT,
        ptCurrentPos: POINT { x, y },
        rcArea: area,
    };
    let _ = ImmSetCompositionWindow(himc, &cf);
    // 候选窗设两次，与 Chromium 同：
    // - `CFS_CANDIDATEPOS`：光标行下方的一个点。经 TSF/CUAS 的中文输入法只认这一种。
    // - `CFS_EXCLUDE`：声明「避开光标这一段」，日韩输入法据此在下方放不下时翻到上方而不盖住
    //   正在输入的那一行。点取光标顶端、矩形取光标那一段（主流写法）。
    let pos = CANDIDATEFORM {
        dwIndex: 0,
        dwStyle: CFS_CANDIDATEPOS,
        ptCurrentPos: POINT { x, y: y + h },
        rcArea: RECT::default(),
    };
    let _ = ImmSetCandidateWindow(himc, &pos);
    let exclude = CANDIDATEFORM {
        dwIndex: 0,
        dwStyle: CFS_EXCLUDE,
        ptCurrentPos: POINT { x, y },
        rcArea: RECT {
            left: x,
            top: y,
            right: x + 1,
            bottom: y + h,
        },
    };
    let _ = ImmSetCandidateWindow(himc, &exclude);
    let _ = ImmReleaseContext(hwnd, himc);
}

/// OS 抢走指针捕获（如 Alt+Tab、WM_CAPTURECHANGED）：通知 handler 收尾。
/// WM_ACTIVATE：把激活态转给宿主，需要时重绘一帧。
///
/// 严格两段式（铁律 6）：`InvalidateRect` 会同步派发 WM_PAINT，持着 `state` 借用调它
/// 就是重入。
/// 非客户区按下：让宿主收起菜单类浮层（见 `AppHandler::on_dismiss_overlays`）。
unsafe fn handle_dismiss_overlays(hwnd: HWND) {
    let repaint = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        let _guard = super::EventDispatchGuard::enter();
        state.handler.on_dismiss_overlays()
    };
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

unsafe fn handle_activate(hwnd: HWND, wparam: WPARAM) {
    // 低 16 位：WA_INACTIVE(0) / WA_ACTIVE(1) / WA_CLICKACTIVE(2)。
    let active = (wparam.0 & 0xFFFF) != WA_INACTIVE as usize;
    let repaint = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        state.active = active;
        // 两者都要跑：`||` 短路会让前者为真时漏掉重新允许遮挡恢复。
        let rearmed = state.backend.rearm_occlusion();
        state.handler.on_window_activated(active) | rearmed
    };
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    // Win10 自画外框：激活时可能换强调色。
    sync_outline(hwnd);
}

unsafe fn handle_capture_changed(hwnd: HWND) {
    let repaint = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        if !state.capturing {
            return;
        }
        state.capturing = false;
        state.handler.on_capture_lost()
    };
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// VK 码 → 框架键。具名键逐个翻译，其余原样落进 `Key::Other`（Ctrl+A/C/V/X 等靠它）。
///
/// 独立成函数是为了可测：`hotkey.rs` 的 `vk_of` 是同一套键码的**反向**映射，两张表若走偏，
/// 症状是"注册的是 Home、按下去却当 End 处理"——两处各自看都对，只有对着看才发现。
/// 见 `hotkey.rs` 里钉住互逆关系的那条测试（macOS 侧本就有，Windows 侧此前缺）。
pub(crate) fn map_vk(vk: u16) -> Key {
    if vk == VK_TAB.0 {
        Key::Tab
    } else if vk == VK_RETURN.0 {
        Key::Enter
    } else if vk == VK_ESCAPE.0 {
        Key::Escape
    } else if vk == VK_SPACE.0 {
        Key::Space
    } else if vk == VK_BACK.0 {
        Key::Backspace
    } else if vk == VK_DELETE.0 {
        Key::Delete
    } else if vk == VK_LEFT.0 {
        Key::Left
    } else if vk == VK_RIGHT.0 {
        Key::Right
    } else if vk == VK_UP.0 {
        Key::Up
    } else if vk == VK_DOWN.0 {
        Key::Down
    } else if vk == VK_HOME.0 {
        Key::Home
    } else if vk == VK_END.0 {
        Key::End
    } else if vk == VK_PRIOR.0 {
        Key::PageUp
    } else if vk == VK_NEXT.0 {
        Key::PageDown
    } else if vk == VK_INSERT.0 {
        Key::Insert
    } else if (VK_F1.0..=VK_F12.0).contains(&vk) {
        Key::F((vk - VK_F1.0 + 1) as u8)
    } else if vk == VK_ADD.0 {
        Key::NumpadAdd
    } else if vk == VK_SUBTRACT.0 {
        Key::NumpadSubtract
    } else if vk == VK_MULTIPLY.0 {
        Key::NumpadMultiply
    } else if vk == VK_DIVIDE.0 {
        Key::NumpadDivide
    } else if vk == VK_APPS.0 {
        Key::ContextMenu
    } else if vk == VK_MENU.0 {
        Key::Alt
    } else {
        Key::Other(vk as u32)
    }
}

/// Alt 松开：这是唯一上报 `pressed: false` 的键（理由见 [`Key::Alt`]）。
///
/// 只认 `VK_MENU`，其它键的抬起一概不报——控件都按"键事件即按下"写的，突然收到
/// 抬起事件，没检查 `pressed` 的那些会把一次按键当两次。
unsafe fn handle_key_up(hwnd: HWND, wparam: WPARAM) -> bool {
    if wparam.0 as u16 != VK_MENU.0 {
        return false;
    }
    let ev = KeyEvent {
        key: Key::Alt,
        pressed: false,
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
    };
    dispatch_key_event(hwnd, ev);
    true
}

/// 把 VK 码翻译为框架键并分发。
unsafe fn handle_key(hwnd: HWND, wparam: WPARAM) {
    let vk = wparam.0 as u16;
    let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
    let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
    let alt = (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
    let meta = (GetKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0
        || (GetKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0;
    let ev = KeyEvent {
        key: map_vk(vk),
        pressed: true,
        shift,
        ctrl,
        alt,
        meta,
    };
    log::trace!("key {:?} ctrl={ctrl} alt={alt} shift={shift}", ev.key);
    dispatch_key_event(hwnd, ev);
}

/// 把 WM_CHAR 的 UTF-16 码元累积成完整 `char`。
///
/// 补充平面字符（emoji 等，码点 > U+FFFF）由系统分两条 WM_CHAR 发来 UTF-16
/// 代理对：高代理项（`0xD800..=0xDBFF`）先到，暂存于 `pending`；低代理项
/// （`0xDC00..=0xDFFF`）到达后与之合成。BMP 码元直接成 `char`。孤立或非法的
/// 代理序列被丢弃并清空 `pending`，返回 `None`。
fn accumulate_char(pending: &mut Option<u16>, unit: u16) -> Option<char> {
    if (0xD800..=0xDBFF).contains(&unit) {
        *pending = Some(unit); // 高代理项暂存（覆盖任何旧的悬挂高代理项）
        return None;
    }
    if (0xDC00..=0xDFFF).contains(&unit) {
        // 低代理项：须有配对高代理项，否则为孤立项丢弃。
        let hi = pending.take()?;
        let cp = 0x10000 + (((hi as u32 - 0xD800) << 10) | (unit as u32 - 0xDC00));
        return char::from_u32(cp);
    }
    *pending = None; // BMP 码元：清掉任何悬挂高代理项（异常序列）
    char::from_u32(unit as u32)
}

/// WM_CHAR：已翻译的字符（含 IME/CJK 输入与 emoji 代理对）。控制字符跳过。
unsafe fn handle_char(hwnd: HWND, wparam: WPARAM) {
    let unit = wparam.0 as u16;
    // 先在独立借用作用域内累积代理对并释放 state 借用，再分发——避免与
    // dispatch_key_event 内部的 state_from 形成 &mut 别名（见其两段式说明）。
    let c = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        accumulate_char(&mut state.pending_surrogate, unit)
    };
    let Some(c) = c else { return };
    if c.is_control() {
        return;
    }
    let ev = KeyEvent {
        key: Key::Char(c),
        pressed: true,
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
    };
    dispatch_key_event(hwnd, ev);
}

/// UIA 桥接请求（`WM_APP_ACCESSIBILITY`）。provider 在 UIA 线程上 `SendMessageW` 过来，
/// 请求结构体在发送方的栈上，本函数同步填好结果。
///
/// 操作类请求与 `dispatch_key_event` 同为两段式：先借 state 执行并取出意图，填好结果后
/// `ReplyMessage` 先放发送方走，再在无借用的状态下补上同一套收尾（重绘、输入法同步、
/// 窗口操作、对话框、关窗）。先回复是因为对话框是阻塞的模态循环，不能让屏幕阅读器的
/// 线程一直卡在 `SendMessageW` 里。
unsafe fn handle_accessibility_request(hwnd: HWND, lparam: LPARAM) -> LRESULT {
    let request = lparam.0 as *mut accessibility::BridgeRequest;
    if request.is_null() {
        return LRESULT(0);
    }
    // 重入：事件回调正在运行（state 已被借出）时又泵到了这条消息。不能再借第二个
    // `&mut WindowState`，按「元素暂不可用」回绝，provider 会把它报成 UIA_E_ELEMENTNOTAVAILABLE。
    if super::in_event_dispatch() {
        return LRESULT(0);
    }
    // SAFETY: 请求由 provider 在自己的栈上分配，`SendMessageW` 同步等待，在本函数回复之前
    // 它一直有效；指针不会被保存到别处。
    let operation = unsafe { (*request).operation };
    let (repaint, close) = {
        let Some(state) = state_from(hwnd) else {
            return LRESULT(0);
        };
        match operation {
            accessibility::BridgeOperation::Snapshot => {
                // SAFETY: 同上。
                unsafe {
                    (*request).snapshot = state.handler.accessibility_snapshot();
                    (*request).delivered = true;
                }
                return LRESULT(1);
            }
            accessibility::BridgeOperation::Action { id, action } => {
                let _guard = super::EventDispatchGuard::enter();
                let (result, repaint) = state.handler.accessibility_action(id, action);
                // SAFETY: 同上。
                unsafe {
                    (*request).action_result = Some(result);
                    (*request).delivered = true;
                }
                (repaint, state.handler.wants_close())
            }
        }
    };
    // 之后不再碰 `request`：回复后发送方的栈帧随时可能消失。同线程发来的消息（没有
    // 跨线程等待方）`ReplyMessage` 什么也不做，返回值照常由下面的 LRESULT 送回。
    let _ = ReplyMessage(LRESULT(1));
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    // 聚焦或点击可能换了焦点：输入法开关当场跟上（见 `sync_ime`）。
    sync_ime(hwnd, false);
    apply_window_op(hwnd);
    apply_dialog_request(hwnd);
    if close {
        destroy_window(hwnd);
    }
    LRESULT(1)
}

/// 分发键盘事件（两段式：先借 state 取意图，释放后再调可能重入的 DestroyWindow）。
unsafe fn dispatch_key_event(hwnd: HWND, ev: KeyEvent) {
    let (repaint, close) = {
        let Some(state) = state_from(hwnd) else {
            return;
        };
        let _guard = super::EventDispatchGuard::enter();
        (state.handler.on_key(ev), state.handler.wants_close())
    };
    if repaint {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    // Tab 等可能换了焦点：输入法开关当场跟上（见 `sync_ime`）。
    sync_ime(hwnd, false);
    apply_window_op(hwnd);
    apply_dialog_request(hwnd);
    if close {
        destroy_window(hwnd);
    }
}

/// 从 HWND 取回 WindowState 可变引用（生命周期受窗口存续保证）。
///
/// 约束：依赖 WndProc 单线程串行回调，且 handler 内不重入分发本窗口消息。
/// 一旦某 handler 同步 SendMessage 回到本窗口造成重入，返回的 `&mut` 将形成
/// 别名 UB —— 届时须改用 RefCell / 重入计数加固。
unsafe fn state_from<'a>(hwnd: HWND) -> Option<&'a mut WindowState> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
    if ptr.is_null() {
        None
    } else {
        Some(&mut *ptr)
    }
}

#[cfg(test)]
mod live_windows_tests {
    use super::{can_present, copy_swap_rect, should_quit_on_last_window, LiveWindows, Rect};

    /// 只有可见且未最小化的窗口能出帧。判反的后果是：托盘常驻应用收进托盘后，
    /// `on_interval` 回调里改托盘提示、`ctx.show_window()` 这类意图全部搁置到窗口露面。
    #[test]
    fn only_visible_restored_window_presents() {
        assert!(can_present(true, false));
        assert!(!can_present(false, false), "隐藏（收进托盘）");
        assert!(!can_present(true, true), "最小化");
        assert!(!can_present(false, true));
    }

    /// 常规模式：最后一个窗口关掉才退出，之前不退。
    #[test]
    fn windowed_app_quits_with_its_last_window() {
        assert!(!should_quit_on_last_window(false, false), "还有窗口活着");
        assert!(
            should_quit_on_last_window(false, true),
            "最后一个关掉该退出"
        );
    }

    /// 常驻模式：零窗口是常态，关光了也不退——退出只能由托盘的「退出」发起。
    ///
    /// 错成 true 的症状是「常驻服务开了个窗口，关掉它整个托盘就没了」，而那正是
    /// 本模式要根除的那个 `hide_on_close` 变通做法的翻版。
    #[test]
    fn resident_app_survives_its_last_window() {
        assert!(
            !should_quit_on_last_window(true, true),
            "常驻模式零窗口不退出"
        );
        assert!(!should_quit_on_last_window(true, false));
    }

    /// 单窗口：关掉它就是关掉最后一个，消息循环该退出。
    #[test]
    fn single_window_close_is_last() {
        let mut w = LiveWindows::new();
        w.add(1, None);
        assert!(w.remove(1), "唯一的窗口关掉后应报告「已空」");
    }

    /// 多窗口：只有最后一个才报告「已空」。
    ///
    /// 这是本次改动的全部意义——此前任何窗口的 `WM_DESTROY` 都直接 `PostQuitMessage`，
    /// 关掉设置子窗会把整个应用一起带走。
    #[test]
    fn only_the_last_window_reports_empty() {
        let mut w = LiveWindows::new();
        w.add(1, None);
        w.add(2, None);
        w.add(3, None);
        assert!(!w.remove(2), "还有两个窗口活着，不该退出");
        assert!(!w.remove(1), "还有一个窗口活着，不该退出");
        assert!(w.remove(3), "最后一个关掉才该退出");
    }

    /// 关闭顺序与登记顺序无关：先关最早建的那个同样不该退出。
    #[test]
    fn close_order_does_not_matter() {
        let mut w = LiveWindows::new();
        w.add(10, None);
        w.add(20, None);
        assert!(!w.remove(10));
        assert!(w.remove(20));
    }

    /// 回归：局部帧只把脏**矩形**搬进上传缓冲，且搬完整张缓冲仍等于 pixmap 的 R/B 交换。
    ///
    /// 这条守两件事。**正确性**：pixmap 恒为 RGBA 且跨帧持久，upload 恒为 BGRA，两者
    /// 必须逐像素对应——局部帧只搬脏区，脏区之外靠的是上一帧搬过去的内容，一旦那部分
    /// 与 pixmap 失配，窗口被遮挡后重新暴露（系统失效区大于本帧脏区）就会送上错像素。
    /// **不多搬**：矩形之外 pixmap 本帧根本没变，搬过去纯属白费带宽，脏区越小越亏。
    ///
    /// 旧实现是在 pixmap 上原地交换，那时还有第三件事要守：按整行翻会把脏区左右两侧
    /// 「已是 BGRA」的像素翻第二次 → 红蓝颠倒，且灰/白/黑处 R≈G≈B 看不出来、只有饱和色
    /// 显形。改成拷进独立缓冲后这个错误不复存在（拷贝幂等），故这里用红/蓝两色建模的
    /// 重点从"翻了几次"转成了"搬没搬对、搬没搬多"。
    // 用 chunks_exact 而非 as_chunks：后者要 Rust 1.88，而本 crate 已发布到 crates.io
    // 且未声明 rust-version（同 `render/skia.rs` 的 `fast_fill_rect`）。
    #[allow(clippy::chunks_exact_to_as_chunks)]
    #[test]
    fn partial_frame_uploads_only_the_damage_rect() {
        const W: i32 = 8;
        const H: i32 = 4;
        const STRIDE: usize = (W * 4) as usize;
        let red_rgba = [0xFFu8, 0x00, 0x00, 0xFF];
        let blue_rgba = [0x00u8, 0x00, 0xFF, 0xFF];
        let swapped = |p: &[u8]| [p[2], p[1], p[0], p[3]];

        let mut pixmap: Vec<u8> = red_rgba
            .iter()
            .copied()
            .cycle()
            .take((W * H * 4) as usize)
            .collect();
        let mut upload = vec![0u8; (W * H * 4) as usize];

        // 第一帧整窗：整张搬过去。
        copy_swap_rect(&pixmap, &mut upload, W, Rect::new(0, 0, W, H));
        for (u, p) in upload.chunks_exact(4).zip(pixmap.chunks_exact(4)) {
            assert_eq!(
                u,
                swapped(p),
                "整窗帧后 upload 应逐像素等于 pixmap 的 R/B 交换"
            );
        }

        // 第二帧局部：宿主只把脏矩形改成另一种颜色（R 与 B 差别最大，搬错立刻显形）。
        let dmg = Rect::new(2, 1, 3, 2);
        for y in dmg.y..dmg.bottom() {
            for x in dmg.x..dmg.right() {
                let o = y as usize * STRIDE + x as usize * 4;
                pixmap[o..o + 4].copy_from_slice(&blue_rgba);
            }
        }
        // 脏区之外全部填哨兵：若实现多搬了，哨兵会被覆盖。
        const SENTINEL: u8 = 0x5A;
        for y in 0..H {
            for x in 0..W {
                let inside = x >= dmg.x && x < dmg.right() && y >= dmg.y && y < dmg.bottom();
                if !inside {
                    let o = y as usize * STRIDE + x as usize * 4;
                    upload[o..o + 4].fill(SENTINEL);
                }
            }
        }
        copy_swap_rect(&pixmap, &mut upload, W, dmg);

        for y in 0..H {
            for x in 0..W {
                let o = y as usize * STRIDE + x as usize * 4;
                let inside = x >= dmg.x && x < dmg.right() && y >= dmg.y && y < dmg.bottom();
                if inside {
                    assert_eq!(
                        &upload[o..o + 4],
                        &swapped(&pixmap[o..o + 4]),
                        "({x},{y}) 在脏区内，应搬成 pixmap 的 R/B 交换"
                    );
                } else {
                    assert!(
                        upload[o..o + 4].iter().all(|&b| b == SENTINEL),
                        "({x},{y}) 在脏区 {dmg:?} 之外却被搬过，白费带宽"
                    );
                }
            }
        }
    }

    /// 越界的脏矩形只做交集：不得 panic，且**钳后写的仍是正确的那几个像素**。
    ///
    /// 上游把脏区钳进缓冲边界是常态，但 `copy_swap_rect` 直接对切片下标，钳漏一次
    /// 就是越界 panic——真窗口上表现为缩放窗口时偶发崩溃。故自己再兜一层。
    ///
    /// 光断言「不 panic」不够：把交集算错（比如钳成空、或钳掉了本该搬的行）同样不
    /// panic，画面却少一块。所以逐像素对账「该搬的搬了、不该碰的没碰」。
    ///
    /// `dst` 比 `src` 短那条不在这里测：`copy_swap_rect` 开头的 `debug_assert_eq!` 声明
    /// 那是**调用方的不变量**（`ensure` 两块一起重建），不是要兜的输入。
    #[test]
    fn copy_swap_rect_clamps_out_of_bounds() {
        const W: i32 = 4;
        const H: i32 = 3;
        const STRIDE: usize = (W * 4) as usize;
        const UNTOUCHED: u8 = 0xCD;
        // src 每个像素带各自的坐标指纹，搬错位置立刻显形。
        let mut src = vec![0u8; (W * H * 4) as usize];
        for y in 0..H {
            for x in 0..W {
                let o = y as usize * STRIDE + x as usize * 4;
                src[o..o + 4].copy_from_slice(&[x as u8, y as u8, 0x80, 0xFF]);
            }
        }
        let swapped = |x: i32, y: i32| [0x80u8, y as u8, x as u8, 0xFF];

        // 期望交集由测试独立算出，不从被测实现反推。
        let cases: [(Rect, Rect); 6] = [
            (Rect::new(-5, -5, 100, 100), Rect::new(0, 0, W, H)), // 四面都超 → 整幅
            (Rect::new(3, 2, 10, 10), Rect::new(3, 2, 1, 1)),     // 右下超 → 只剩一格
            (Rect::new(-2, -1, 4, 3), Rect::new(0, 0, 2, 2)),     // 左上超 → x0/y0 生效
            (Rect::new(10, 10, 4, 4), Rect::new(0, 0, 0, 0)),     // 整个在外 → 空
            (Rect::new(0, 0, 0, 0), Rect::new(0, 0, 0, 0)),       // 空
            (Rect::new(1, 1, -3, -3), Rect::new(0, 0, 0, 0)),     // 负尺寸 → 空
        ];
        for (r, want) in cases {
            let mut dst = vec![UNTOUCHED; (W * H * 4) as usize];
            copy_swap_rect(&src, &mut dst, W, r);
            for y in 0..H {
                for x in 0..W {
                    let o = y as usize * STRIDE + x as usize * 4;
                    let inside = !want.is_empty()
                        && x >= want.x
                        && x < want.right()
                        && y >= want.y
                        && y < want.bottom();
                    if inside {
                        assert_eq!(
                            &dst[o..o + 4],
                            &swapped(x, y),
                            "{r:?} 钳成 {want:?}：({x},{y}) 该搬却没搬对"
                        );
                    } else {
                        assert!(
                            dst[o..o + 4].iter().all(|&b| b == UNTOUCHED),
                            "{r:?} 钳成 {want:?}：({x},{y}) 在交集外却被写了"
                        );
                    }
                }
            }
        }

        // buf_w = 0：stride 为 0，行数推算会除零。单独走一遍确认不炸。
        let mut dst = vec![UNTOUCHED; (W * H * 4) as usize];
        copy_swap_rect(&src, &mut dst, 0, Rect::new(0, 0, 4, 4));
        assert!(
            dst.iter().all(|&b| b == UNTOUCHED),
            "buf_w=0 时没有任何有效像素，不该写出任何东西"
        );
    }

    /// 注销一个没登记过的句柄不得报告「已空」。
    ///
    /// release 构建里 `debug_assert` 不生效，这条路径必须自己站得住：若返回 true，
    /// 一次意料之外的重复 `WM_DESTROY` 就会在其他窗口还开着时杀掉整个应用。
    #[test]
    fn removing_unknown_window_never_reports_empty() {
        let mut w = LiveWindows::new();
        w.add(1, None);
        // debug 下 remove 会 debug_assert，故只在 release 语义下验证返回值。
        if !cfg!(debug_assertions) {
            assert!(!w.remove(999), "注销未知句柄不该被当成「最后一个」");
            assert_eq!(w.ids(), vec![1], "登记表不应被未知句柄的注销改动");
        }
    }

    /// 重复注销同一个窗口不得二次报告「已空」。
    #[test]
    fn double_remove_does_not_report_empty_twice() {
        let mut w = LiveWindows::new();
        w.add(1, None);
        w.add(2, None);
        assert!(!w.remove(1));
        assert!(w.remove(2), "第二个关掉时应报告已空");
        if !cfg!(debug_assertions) {
            assert!(!w.remove(2), "已经空了，重复注销不该再报一次");
        }
    }

    /// 单例键（`Window::single`）：同键的第二次请求找得到第一个窗口。
    #[test]
    fn single_key_finds_existing_window() {
        let mut w = LiveWindows::new();
        w.add(1, Some("settings".into()));
        assert_eq!(w.find_single("settings"), Some(1));
    }

    /// 不同键之间互不干扰——「设置」开着不该让「关于」也被挡下。
    #[test]
    fn different_single_keys_do_not_collide() {
        let mut w = LiveWindows::new();
        w.add(1, Some("settings".into()));
        w.add(2, Some("about".into()));
        assert_eq!(w.find_single("settings"), Some(1));
        assert_eq!(w.find_single("about"), Some(2));
        assert_eq!(
            w.find_single("help"),
            None,
            "没登记过的键不该匹配到任何窗口"
        );
    }

    /// 无键的普通窗口**永不**参与去重：它们本就该点几次开几个。
    #[test]
    fn keyless_windows_never_match() {
        let mut w = LiveWindows::new();
        w.add(1, None);
        w.add(2, None);
        assert_eq!(w.find_single("settings"), None);
    }

    /// 键随窗口注销一并释放：关掉设置窗之后必须能再开出来。
    ///
    /// 这正是把单例判定放在登记表、而不是让应用层自己拿 `Signal` 记标记的理由——
    /// 标记会因为绕过 `on_close_request` 的关闭路径（如 `ctx.request_close()`）而漏
    /// 复位，那之后那个窗口就再也开不出来了。
    #[test]
    fn single_key_is_released_when_window_closes() {
        let mut w = LiveWindows::new();
        w.add(1, Some("settings".into()));
        w.add(2, None);
        assert!(!w.remove(1), "还有一个窗口活着");
        assert_eq!(
            w.find_single("settings"),
            None,
            "窗口关掉后键必须释放，否则设置窗再也开不出来"
        );
    }

    /// 同一个键先后用于两个窗口（关掉再开）：找到的是新的那个。
    #[test]
    fn single_key_rebinds_after_reopen() {
        let mut w = LiveWindows::new();
        w.add(1, Some("settings".into()));
        assert!(w.remove(1));
        w.add(7, Some("settings".into()));
        assert_eq!(w.find_single("settings"), Some(7));
    }
}

#[cfg(test)]
mod tests {
    use super::{accumulate_char, frame_size_for_client, ClickTracker};

    /// 无边框窗外框即客户区（按缩放取整）；带框窗口外框严格更大——差值就是无边框窗曾经
    /// 多出来的那一圈。
    #[test]
    fn frameless_outer_size_equals_client_size() {
        for (w, h, scale, dpi) in [
            (400, 300, 1.0, 96),
            (480, 320, 1.5, 144),
            (61, 33, 2.0, 192),
        ] {
            let want = (
                (w as f32 * scale).round() as i32,
                (h as f32 * scale).round() as i32,
            );
            assert_eq!(
                unsafe { frame_size_for_client(w, h, scale, dpi, true, Default::default()) },
                want
            );
            let (fw, fh) =
                unsafe { frame_size_for_client(w, h, scale, dpi, false, Default::default()) };
            assert!(fw > want.0 && fh > want.1, "带框窗口应计入标题栏与边框");
        }
    }

    #[test]
    fn only_the_uia_root_object_id_takes_the_accessibility_path() {
        use super::{is_uia_root_object, LPARAM};
        // 只有 UIA 根请求能创建 raw provider。
        let root = LPARAM(windows::Win32::UI::Accessibility::UiaRootObjectId as isize);
        assert!(is_uia_root_object(root));
        // 64 位下 lParam 高 32 位不干净时，按 32 位对象 id 比较仍应命中。
        let dirty = LPARAM(
            ((windows::Win32::UI::Accessibility::UiaRootObjectId as u32 as u64) | (1u64 << 40))
                as isize,
        );
        if std::mem::size_of::<isize>() == 8 {
            assert!(is_uia_root_object(dirty));
        }
        // MSAA 客户区（`OBJID_CLIENT` = -4）与窗口对象（`OBJID_WINDOW` = 0）不是 UIA 根，
        // 必须继续走 `DefWindowProcW`。
        assert!(!is_uia_root_object(LPARAM(-4)));
        assert!(!is_uia_root_object(LPARAM(0)));
    }

    #[test]
    fn bmp_char_passes_through() {
        let mut pend = None;
        assert_eq!(accumulate_char(&mut pend, b'A' as u16), Some('A'));
        assert_eq!(
            accumulate_char(&mut pend, 0x4E16),
            Some('世'),
            "BMP 中文字符"
        );
        assert_eq!(pend, None, "BMP 字符不留挂起状态");
    }

    #[test]
    fn surrogate_pair_combines_to_emoji() {
        // 😀 U+1F600 = UTF-16 代理对 D83D DE00
        let mut pend = None;
        assert_eq!(accumulate_char(&mut pend, 0xD83D), None, "高代理项先暂存");
        assert_eq!(pend, Some(0xD83D));
        assert_eq!(
            accumulate_char(&mut pend, 0xDE00),
            Some('😀'),
            "低代理项合成 emoji"
        );
        assert_eq!(pend, None, "合成后清空挂起");
    }

    #[test]
    fn lone_low_surrogate_is_dropped() {
        let mut pend = None;
        assert_eq!(accumulate_char(&mut pend, 0xDE00), None, "孤立低代理项丢弃");
        assert_eq!(pend, None);
    }

    #[test]
    fn dangling_high_surrogate_recovers_on_bmp() {
        let mut pend = None;
        assert_eq!(accumulate_char(&mut pend, 0xD83D), None);
        // 异常序列：高代理后直接来 BMP —— 丢弃悬挂高代理项，BMP 正常返回。
        assert_eq!(accumulate_char(&mut pend, b'X' as u16), Some('X'));
        assert_eq!(pend, None, "悬挂高代理项被清除");
    }

    #[test]
    fn second_high_surrogate_replaces_first() {
        // 🌈 U+1F308 = D83C DF08
        let mut pend = None;
        assert_eq!(accumulate_char(&mut pend, 0xD83D), None);
        assert_eq!(
            accumulate_char(&mut pend, 0xD83C),
            None,
            "第二个高代理项替换第一个"
        );
        assert_eq!(pend, Some(0xD83C));
        assert_eq!(accumulate_char(&mut pend, 0xDF08), Some('🌈'));
    }

    // 双击时限 500ms，漂移阈值 ±4px，同左键。
    const DBL: u32 = 500;
    const DX: i32 = 4;
    const DY: i32 = 4;

    #[test]
    fn 双击之后重新起算_连续双击每一对都成立() {
        let mut t = ClickTracker::default();
        assert_eq!(t.bump(1, 10, 10, 1000, DBL, DX, DY), 1, "首击=单击");
        assert_eq!(t.bump(1, 11, 11, 1100, DBL, DX, DY), 2, "时限内同位=双击");
        // 连着往下钻目录：第三、四下必须重新构成一对双击，否则第二次双击落空。
        assert_eq!(t.bump(1, 12, 12, 1200, DBL, DX, DY), 1, "双击后重新起算");
        assert_eq!(
            t.bump(1, 12, 12, 1300, DBL, DX, DY),
            2,
            "第二次双击照样成立"
        );
        assert_eq!(t.bump(1, 12, 12, 1400, DBL, DX, DY), 1);
        assert_eq!(
            t.bump(1, 12, 12, 1500, DBL, DX, DY),
            2,
            "第三次双击照样成立"
        );
        // 超出时限：重置。
        assert_eq!(t.bump(1, 12, 12, 2200, DBL, DX, DY), 1, "超时重置为单击");
    }

    #[test]
    fn continuation_across_u32_wraparound() {
        // GetMessageTime 是 49.7 天回绕的 ms 计数；wrapping_sub 必须正确处理跨界连击。
        let mut t = ClickTracker::default();
        let near_max = u32::MAX - 100;
        assert_eq!(t.bump(1, 10, 10, near_max, DBL, DX, DY), 1, "首击");
        // 跨过 u32 边界 50ms：near_max + 150 回绕为 49。
        let wrapped = near_max.wrapping_add(150);
        assert_eq!(
            t.bump(1, 10, 10, wrapped, DBL, DX, DY),
            2,
            "跨回绕仍判为双击"
        );
    }

    #[test]
    fn reset_on_far_move_or_other_button() {
        let mut t = ClickTracker::default();
        assert_eq!(t.bump(1, 10, 10, 1000, DBL, DX, DY), 1);
        // 位移超阈值 → 重新计数。
        assert_eq!(t.bump(1, 30, 10, 1100, DBL, DX, DY), 1, "漂移过大不算连击");
        // 换按键 → 重新计数。
        assert_eq!(t.bump(2, 30, 10, 1150, DBL, DX, DY), 1, "换按键不算连击");
    }
}

#[cfg(test)]
mod ime_sync_tests {
    use super::{
        composition_plan, ime_sync_plan, inline_plan, interrupt_action, preedit_from_imm,
        should_report_position, strip_result_flags, CompositionPlan, ImeSyncPlan, InlinePlan,
    };
    use crate::platform::ImeInterrupt;
    use windows::Win32::UI::Input::Ime::{
        ATTR_TARGET_CONVERTED, ATTR_TARGET_NOTCONVERTED, CPS_CANCEL, CPS_COMPLETE, GCS_COMPATTR,
        GCS_COMPSTR, GCS_CURSORPOS, GCS_RESULTCLAUSE, GCS_RESULTREADCLAUSE, GCS_RESULTREADSTR,
        GCS_RESULTSTR,
    };

    fn u16s(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// 上屏与新一段组合串同在一条消息里时两件都做；只移光标也要重读；空标志是清空。
    #[test]
    fn inline_plan_covers_every_composition_shape() {
        let plan = |commit, reread, clear| InlinePlan {
            commit,
            reread,
            clear,
        };
        assert_eq!(
            inline_plan(GCS_RESULTSTR.0 | GCS_COMPSTR.0 | GCS_CURSORPOS.0),
            plan(true, true, false)
        );
        assert_eq!(inline_plan(GCS_RESULTSTR.0), plan(true, false, false));
        assert_eq!(inline_plan(GCS_CURSORPOS.0), plan(false, true, false));
        assert_eq!(inline_plan(0), plan(false, false, true));
    }

    #[test]
    fn preedit_from_imm_maps_utf16_cursor_to_chars() {
        let pe = preedit_from_imm(&u16s("ni'hao"), 3, &[0; 6]);
        assert_eq!((pe.text.as_str(), pe.caret, pe.sel), ("ni'hao", 3, None));
        // 代理对（表情）占两个 UTF-16 码元、一个字符：光标在它之后是字符下标 2。
        let pe = preedit_from_imm(&u16s("a😀b"), 3, &[0; 4]);
        assert_eq!(pe.caret, 2);
        // 越界 / 负数（输入法没给光标）退到末尾。
        assert_eq!(preedit_from_imm(&u16s("abc"), -1, &[]).caret, 3);
        assert_eq!(preedit_from_imm(&u16s("abc"), 9, &[]).caret, 3);
    }

    #[test]
    fn preedit_from_imm_marks_only_a_partial_target_clause() {
        let t = ATTR_TARGET_CONVERTED as u8;
        let n = ATTR_TARGET_NOTCONVERTED as u8;
        // 日文分节：第二段是目标。
        let pe = preedit_from_imm(&u16s("ABCDEF"), 0, &[2, 2, t, t, 2, 2]);
        assert_eq!(pe.sel, Some((2, 4)));
        let pe = preedit_from_imm(&u16s("ABCD"), 0, &[0, 0, n, n]);
        assert_eq!(pe.sel, Some((2, 4)), "未转换的目标同样算");
        // 整串都是目标：不标（否则整串加粗，与没有分句无从区分）。
        assert_eq!(preedit_from_imm(&u16s("AB"), 0, &[t, t]).sel, None);
        // 目标段后面跟着代理对：下标按字符算。
        let pe = preedit_from_imm(&u16s("😀AB"), 0, &[2, 2, t, 2]);
        assert_eq!(pe.sel, Some((1, 2)));
    }

    #[test]
    fn position_is_reported_when_the_caret_moves_even_without_composition() {
        let a = Some((10, 20, 18));
        let b = Some((40, 20, 18));
        assert!(
            should_report_position(Some(true), false, b, a),
            "光标挪了：不等组合就报"
        );
        assert!(
            should_report_position(Some(true), false, a, None),
            "挂回后头一帧要报"
        );
        assert!(
            !should_report_position(Some(true), false, a, a),
            "位置没变（光标闪烁）不报"
        );
        assert!(
            should_report_position(Some(true), true, a, a),
            "组合中次次都报"
        );
        assert!(
            !should_report_position(Some(false), true, b, a),
            "上下文摘掉了不报"
        );
        assert!(
            !should_report_position(None, false, b, a),
            "还没挂过上下文不报"
        );
        assert!(
            !should_report_position(Some(true), true, None, a),
            "没光标不报"
        );
    }

    #[test]
    fn interrupt_maps_policy_to_notify_only_while_composing() {
        assert_eq!(
            interrupt_action(ImeInterrupt::Commit, true),
            Some(CPS_COMPLETE)
        );
        assert_eq!(
            interrupt_action(ImeInterrupt::Cancel, true),
            Some(CPS_CANCEL)
        );
        assert_eq!(interrupt_action(ImeInterrupt::Ime, true), None);
        for p in [
            ImeInterrupt::Commit,
            ImeInterrupt::Cancel,
            ImeInterrupt::Ime,
        ] {
            assert_eq!(
                interrupt_action(p, false),
                None,
                "{p:?}：没在组合就不打扰输入法"
            );
        }
    }

    #[test]
    fn strip_result_flags_keeps_the_composition_part() {
        let comp = GCS_COMPSTR.0 | GCS_COMPATTR.0 | GCS_CURSORPOS.0;
        // 上屏紧接着开始下一段组合：上屏位摘掉，组合串照常交默认处理。
        for bit in [
            GCS_RESULTSTR,
            GCS_RESULTREADSTR,
            GCS_RESULTCLAUSE,
            GCS_RESULTREADCLAUSE,
        ] {
            assert_eq!(
                strip_result_flags(comp | bit.0),
                comp,
                "{:#x} 没摘掉",
                bit.0
            );
        }
        assert_eq!(strip_result_flags(comp), comp);
    }

    #[test]
    fn composition_plan_never_lets_the_result_reach_def_window_proc() {
        let comp = GCS_COMPSTR.0 | GCS_CURSORPOS.0;
        let result = GCS_RESULTSTR.0 | GCS_RESULTCLAUSE.0;
        // lparam 为 0（组合被清空）：照常交默认处理，好让系统浮层擦掉。
        assert_eq!(
            composition_plan(0),
            CompositionPlan {
                commit: false,
                forward: Some(0)
            }
        );
        // 只有上屏：我们送字，默认处理不收（收了会再经 WM_IME_CHAR 送一遍）。
        assert_eq!(
            composition_plan(result),
            CompositionPlan {
                commit: true,
                forward: None
            }
        );
        // 上屏紧跟新组合：组合部分照交。
        assert_eq!(
            composition_plan(result | comp),
            CompositionPlan {
                commit: true,
                forward: Some(comp)
            }
        );
        assert_eq!(
            composition_plan(comp),
            CompositionPlan {
                commit: false,
                forward: Some(comp)
            }
        );
    }
    use crate::event::{ImeField, ImeHints};

    fn field(id: u64, password: bool) -> Option<ImeField> {
        Some(ImeField {
            id,
            hints: ImeHints {
                multiline: false,
                password,
            },
        })
    }

    /// 输入法同步的判定：焦点换人时正在组合就取消；可输入文本框挂上下文、按钮 / 无焦点 /
    /// 密码框摘掉；状态没变不重复调 Imm*。
    #[test]
    fn ime_sync_plan_cancels_and_toggles_context() {
        let (a, b, pw) = (field(1, false), field(2, false), field(3, true));
        // 首帧：焦点在文本框 → 挂上；无焦点 → 摘掉。
        assert_eq!(ime_sync_plan(None, a, false, None).set_enabled, Some(true));
        assert_eq!(
            ime_sync_plan(None, None, false, None).set_enabled,
            Some(false)
        );
        // 状态不变不再调。
        assert_eq!(ime_sync_plan(a, a, false, Some(true)).set_enabled, None);
        // 焦点换到另一个文本框：组合中取消、不在组合不取消；上下文保持挂着。
        assert!(ime_sync_plan(a, b, true, Some(true)).cancel_composition);
        assert!(!ime_sync_plan(a, b, false, Some(true)).cancel_composition);
        assert_eq!(ime_sync_plan(a, b, true, Some(true)).set_enabled, None);
        // 同一个框里继续组合：不取消。
        assert!(!ime_sync_plan(a, a, true, Some(true)).cancel_composition);
        // 焦点到按钮（无文本焦点）：摘掉，组合中顺带取消。
        assert_eq!(
            ime_sync_plan(a, None, true, Some(true)),
            ImeSyncPlan {
                cancel_composition: true,
                set_enabled: Some(false),
            }
        );
        // 密码框摘掉；回到普通文本框挂回。
        assert_eq!(
            ime_sync_plan(a, pw, false, Some(true)).set_enabled,
            Some(false)
        );
        assert_eq!(
            ime_sync_plan(pw, a, false, Some(false)).set_enabled,
            Some(true)
        );
        // 同一个节点运行期变得不接受输入（切成密码框）：组合中也先取消，再摘掉。
        let a_pw = field(1, true);
        assert_eq!(
            ime_sync_plan(a, a_pw, true, Some(true)),
            ImeSyncPlan {
                cancel_composition: true,
                set_enabled: Some(false),
            }
        );
    }
}
