//! Wayland 窗口与事件循环（wayland-client，纯 Rust 协议实现，不链 libwayland）。
//!
//! 与 X11 后端共用 `host.rs` 的宿主簿记（定时器、帧配速、出帧、事件后意图、按键翻译、
//! 边缘命中），这里只管协议。文件划分：
//! - `mod.rs`：连接、窗口生命周期、事件循环、出帧与呈现、事件后收尾。
//! - `events.rs`：各协议对象的事件分发（xdg 外壳、输出、表面、指针、键盘、缓冲、回调）。
//! - `shm.rs`：`wl_shm` 缓冲的簿记与写入。`scale.rs`：HiDPI 换算。`input.rs`：按键重复、
//!   滚轮聚合等纯逻辑。`xkb.rs`：libxkbcommon 封装。`cursor.rs`：光标。`data.rs`：剪贴板与
//!   文件拖入（`wl_data_device`），`drag_out.rs`：文件拖出（`start_drag`，嵌套循环）。`ime.rs`：输入法（text-input-v3），状态机在 `text_input.rs`。
//!   `decor.rs`：窗口装饰协商与客户端标题栏，几何在 `csd.rs`。
//!
//! # 当前范围
//!
//! 已有：建窗、按脏区呈现、`frame` 回调配速、多窗口、窗口操作；指针（含高精度滚轮、双击、
//! 捕获）、键盘（xkbcommon、客户端按键重复）、光标（cursor-shape-v1 / XCursor 主题回退）、
//! HiDPI（fractional-scale-v1 + viewporter / 整数 buffer_scale，运行期跟随）、无边框窗口的
//! 拖动 / 边缘缩放 / 双击最大化；剪贴板（文本）与文件拖入；输入法（合成串内联绘制）；窗口
//! 装饰（服务端装饰协商，合成器不画时自绘标题栏）与模态对话框登记（`xdg-dialog-v1`）。
//!
//! 尚无（入口空操作，必要处记日志，不 panic）：primary selection、窗口图标、横向滚轮
//! （框架没有横向滚动事件，与 X11 / win32 后端一致丢弃）。协议本身不允许的：应用自定窗口
//! 坐标（`centered` / `position` 无效）、查询是否最小化、不进任务栏（`skip_taskbar` 无效）。
//!
//! # 没有同步重入
//!
//! 与 X11 同理：请求只写进发送缓冲，事件只在我们调 `dispatch_pending` 时回调，铁律 6
//! 天然成立。
//!
//! # 帧配速
//!
//! 有动画的窗口在本轮真出了帧时附一个 `wl_surface.frame` 回调，回调到了、且到了控件自报的
//! 下次变化时刻才出下一帧。窗口被遮住 / 最小化时合成器不发回调，动画自然停下（有 1 秒兜底，
//! 见 `FRAME_CALLBACK_TIMEOUT`）。无动画时不请求回调，阻塞在 `poll`，空闲零 CPU。

mod activation;
mod csd;
mod cursor;
mod data;
mod decor;
mod drag_out;
mod events;
mod ime;
mod input;
mod scale;
mod shm;
mod text_input;
mod toplevel_icon;
mod xkb;

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use wayland_client::backend::WaylandError;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{
    wl_callback, wl_compositor, wl_data_device_manager, wl_keyboard, wl_output, wl_pointer,
    wl_seat, wl_shm, wl_surface,
};
use wayland_client::{Connection, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::WpFractionalScaleV1,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1::ZxdgOutputV1,
};

use super::host::{self, ClickTracker, Intervals, LinuxWake, Requests};
use super::portal_hotkeys::PortalHotkeys;
use super::tray_sni::{Bus, TrayHost};
use crate::event::{CursorShape, WindowOp};
use crate::geometry::{Color, Rect};
use crate::platform::{AppHandler, NewWindow, TrayAction, WindowConfig};
use cursor::{Cursor, Look};
use input::{KeyRepeat, WheelFrame};
use scale::Scale;
use shm::{create_buffer, write_pixels, Damage, ShmBuffer, ShmSlots};
use xkb::Xkb;

pub(super) use data::{
    get_image as clipboard_get_image, get_text as clipboard_get, set_image as clipboard_set_image,
    set_text as clipboard_set,
};
pub(super) use drag_out::{active as drag_active, drag_files_with};

/// 动画帧之间至少隔多久（ms）。刷新率由 `frame` 回调配速——回调本就按显示器的节拍来，
/// 再叠一道 `host::FRAME_MS` 会让「回调到了但还差一点点到 16ms」错过一个垂直同步、
/// 实测 60Hz 输出上只剩 40fps。这里只留一个防失控的下限（合成器立即回调时不至于空转），
/// 取 4ms 以容下 240Hz 显示器。
const MIN_FRAME_GAP_MS: u64 = 4;

/// `frame` 回调迟迟不回（合成器对没有新缓冲的提交不回、或把被遮挡窗口的回调扣住）时，
/// 多久后当它丢了、按普通定时继续出帧。代价是被遮挡的动画窗口每秒醒一次；不设的话，
/// 丢一次回调动画就永远停住。
const FRAME_CALLBACK_TIMEOUT: Duration = Duration::from_secs(1);

/// 无边框窗口的缩放边宽（逻辑像素），与 X11 后端同值。
const RESIZE_BORDER: f64 = 6.0;

/// 动画窗口两帧的最小间隔：控件自报的下次变化时刻，夹在 `[MIN_FRAME_GAP_MS, MAX_FRAME_DELAY_MS]`。
fn anim_gap(ask_ms: u64) -> Duration {
    Duration::from_millis(ask_ms.clamp(MIN_FRAME_GAP_MS, host::MAX_FRAME_DELAY_MS))
}

/// 已连上合成器、绑好全局对象的会话。
pub(super) struct Session {
    conn: Connection,
    queue: EventQueue<Wl>,
    globals: Globals,
}

/// 绑定到的全局对象。前三个必需，其余缺了就走回退路径。
struct Globals {
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    wm_base: xdg_wm_base::XdgWmBase,
    seat: Option<wl_seat::WlSeat>,
    viewporter: Option<WpViewporter>,
    fractional: Option<WpFractionalScaleManagerV1>,
    cursor_shape: Option<WpCursorShapeManagerV1>,
    /// 输入法（text-input-v3）；启动时交给 `ime::Ime`。
    text_input: Option<wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
    /// 窗口装饰协商（`decor.rs`）；没有时有边框窗口自己画标题栏。
    decoration: Option<wayland_protocols::xdg::decoration::zv1::client::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    /// 把已显示的窗口提到前台（`activation.rs`）。
    activation: Option<wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1>,
    /// 模态对话框（`xdg-dialog-v1`，KDE 6.1+ 等）；没有时模态只由我们自己挡输入。
    dialog: Option<wayland_protocols::xdg::dialog::v1::client::xdg_wm_dialog_v1::XdgWmDialogV1>,
    /// 剪贴板与拖入（`data.rs`）；启动时交给 `data::init`。
    data_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    /// 输出的逻辑位置与大小（`xdg-output`）；没有时 `monitors()` 退回 `wl_output` 的信息。
    xdg_output: Option<ZxdgOutputManagerV1>,
    /// 窗口图标（`xdg-toplevel-icon-v1`，KDE 6.1+ 等）；没有时图标只能靠 `.desktop`。
    toplevel_icon: Option<wayland_protocols::xdg::toplevel_icon::v1::client::xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1>,
    outputs: Vec<Output>,
}

/// 一块显示器。`name` 是 registry 里的全局编号（热拔时凭它删）。
struct Output {
    name: u32,
    obj: wl_output::WlOutput,
    scale: i32,
    /// 与 `obj` 配对的 `xdg_output`（要保活到输出消失）。
    xdg: Option<ZxdgOutputV1>,
    /// `monitors()` 要的几何信息，随事件逐项填。
    geo: super::screen::OutputGeometry,
}

impl Output {
    /// 绑定 `wl_output`（及配对的 `xdg_output`）。事件到 `Dispatch` 里按 `name` 找回本项。
    fn bind(
        registry: &wayland_client::protocol::wl_registry::WlRegistry,
        name: u32,
        version: u32,
        xdg: Option<&ZxdgOutputManagerV1>,
        qh: &QueueHandle<Wl>,
    ) -> Self {
        let obj: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
        let xdg = xdg.map(|m| m.get_xdg_output(&obj, qh, name));
        Output {
            name,
            obj,
            scale: 1,
            xdg,
            geo: Default::default(),
        }
    }
}

/// 连接合成器（`WAYLAND_DISPLAY` / `WAYLAND_SOCKET`）并绑定全局对象。
///
/// 必需的（`wl_compositor` v4+、`wl_shm`、`xdg_wm_base`）任一缺失返回原因，由调用方回退 X11。
pub(super) fn connect() -> Result<Session, String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("连接合成器失败：{e}"))?;
    let (globals, queue) =
        registry_queue_init::<Wl>(&conn).map_err(|e| format!("读取全局对象失败：{e}"))?;
    let qh = queue.handle();
    // v4 起才有 `wl_surface.damage_buffer`（按缓冲像素报脏区）；v6 有 preferred_buffer_scale。
    let compositor = globals
        .bind(&qh, 4..=6, ())
        .map_err(|e| format!("wl_compositor（需要 v4+）：{e}"))?;
    let shm = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| format!("wl_shm：{e}"))?;
    // v5 起有 wm_capabilities。
    let wm_base = globals
        .bind(&qh, 1..=5, ())
        .map_err(|e| format!("xdg_wm_base：{e}"))?;
    // v8 起有 axis_value120（高精度滚轮）；v5 起有 pointer frame。
    let seat = globals.bind(&qh, 1..=8, ()).ok();
    // 诊断开关：`WINDUI_WAYLAND_DISABLE=viewporter,fractional-scale,cursor-shape,text-input,
    // xdg-decoration,xdg-dialog,xdg-activation,xdg-output,xdg-toplevel-icon`（逗号分隔）
    // 假装合成器没有这些协议，在新合成器上也能走一遍回退路径（GNOME 42 就没有前三个）。
    let disabled = std::env::var("WINDUI_WAYLAND_DISABLE").unwrap_or_default();
    let off = |name: &str| disabled.split(',').any(|d| d.trim() == name);
    let viewporter = globals
        .bind(&qh, 1..=1, ())
        .ok()
        .filter(|_| !off("viewporter"));
    let fractional = globals
        .bind(&qh, 1..=1, ())
        .ok()
        .filter(|_| !off("fractional-scale"));
    let cursor_shape = globals
        .bind(&qh, 1..=1, ())
        .ok()
        .filter(|_| !off("cursor-shape"));
    let decoration = globals
        .bind(&qh, 1..=1, ())
        .ok()
        .filter(|_| !off("xdg-decoration"));
    let dialog = globals
        .bind(&qh, 1..=1, ())
        .ok()
        .filter(|_| !off("xdg-dialog"));
    let activation = globals
        .bind(&qh, 1..=1, ())
        .ok()
        .filter(|_| !off("xdg-activation"));
    // v1：光标矩形随 commit 生效（v2 改成随下一次表面提交生效，GNOME 42 只有 v1）。
    let text_input = globals
        .bind(&qh, 1..=1, ())
        .ok()
        .filter(|_| !off("text-input"));
    // v3 起有拖放动作协商（set_actions / finish）。
    let data_manager = globals.bind(&qh, 1..=3, ()).ok();
    let toplevel_icon = globals
        .bind(&qh, 1..=1, toplevel_icon::IconSizes::default())
        .ok()
        .filter(|_| !off("xdg-toplevel-icon"));
    let registry = globals.registry().clone();
    let xdg_output = globals
        .bind(&qh, 1..=3, ())
        .ok()
        .filter(|_| !off("xdg-output"));
    let outputs = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == wl_output::WlOutput::interface().name)
            .map(|g| Output::bind(&registry, g.name, g.version, xdg_output.as_ref(), &qh))
            .collect()
    });
    Ok(Session {
        conn,
        queue,
        globals: Globals {
            compositor,
            shm,
            wm_base,
            seat,
            viewporter,
            fractional,
            cursor_shape,
            text_input,
            data_manager,
            decoration,
            dialog,
            activation,
            xdg_output,
            toplevel_icon,
            outputs,
        },
    })
}

/// 在已连上的会话上建主窗口并运行，阻塞至最后一个窗口关闭。
pub(super) fn run_windowed(
    session: Session,
    mut cfg: WindowConfig,
    handler: Box<dyn AppHandler>,
    waker: Option<std::sync::Arc<crate::sync::WakerShared>>,
    single: Option<crate::single_instance::SingleInstance>,
) {
    let Session {
        conn,
        mut queue,
        globals,
    } = session;
    if cfg.renderer.requires_gpu() {
        eprintln!("[windui] Renderer::Gpu 在 Linux 后端尚不可用，改用软件渲染");
    }
    // 全局热键走桌面门户（`portal_hotkeys`）：Wayland 不许应用自己抓全局按键。
    let hotkey_bindings = std::mem::take(&mut cfg.hotkeys);
    let forced_scale = std::env::var("WINDUI_SCALE")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);
    let mut wl = Wl {
        qh: queue.handle(),
        conn,
        g: globals,
        forced_scale,
        windows: Vec::new(),
        next_key: 1,
        main: 0,
        upload_buf: Vec::new(),
        hotkeys: None,
        pointer: None,
        keyboard: None,
        alt_down: false,
        drag: None,
        drops: Vec::new(),
        ime: None,
        activation: None,
        activation_warned: false,
        last_input: None,
        resident: cfg.resident,
        tray: None,
        app_intervals: Intervals::new(Vec::new(), Instant::now()),
        quit: false,
        ext_token: None,
    };
    if let Some(t) = cfg.tray.take() {
        wl.tray = Some(TrayHost::install(t, &Bus::Session));
    }
    if !hotkey_bindings.is_empty() {
        wl.hotkeys = Some(PortalHotkeys::install(host::app_id(), hotkey_bindings));
    }
    if cfg.resident {
        wl.app_intervals = Intervals::new(crate::app::app_interval_durations(), Instant::now());
    }
    wl.activation = wl.g.activation.take().map(activation::Activation::new);
    // 桌面启动器给本进程的启动 id（激活令牌，没有就 `DESKTOP_STARTUP_ID`，见 `startup`）：用它
    // 激活主窗口——既把窗口提到前台（合成器的防抢焦点据此放行），也是启动器停止转圈的信号。
    // 用完从环境里删掉（`startup::take`，前提同 GTK）。`start_hidden` 时用不上：令牌很快过期，
    // 等到首次显示多半已失效，照样删掉（启动器会转到超时，见 LINUX_PORTING §8.3）。
    // 常驻模式没有首窗，令牌无处可用，留在环境里也无害（不会传给日后开的窗）。
    let startup_token = if cfg.resident {
        None
    } else {
        super::startup::take(true)
    };
    wl.ime = match (wl.g.text_input.as_ref(), wl.g.seat.as_ref()) {
        (Some(m), Some(seat)) => Some(ime::Ime::new(m, seat, &wl.qh)),
        _ => {
            // 一次性诊断走 stderr（同「找不到 libxkbcommon」）。
            eprintln!("[windui] 合成器不支持 text-input-v3（或没有 seat），Wayland 下没有输入法");
            None
        }
    };
    let data_manager = wl.g.data_manager.take();
    drag_out::init(
        &wl.conn,
        data_manager.clone(),
        wl.g.seat.as_ref(),
        &wl.g.compositor,
        &wl.g.shm,
        data::process_token(),
    );
    data::init(&wl.conn, &wl.qh, data_manager, wl.g.seat.as_ref());
    // 先把输出的 scale 事件收进来，首帧就能按正确缩放画（少一次重排）。
    let _ = queue.roundtrip(&mut wl);
    // 常驻模式不建主窗（`main` 恒为 0，即「没有」；窗口号从 1 起），窗口日后由托盘 /
    // 热键回调按需建出。`handler` 是 `App` 给的空壳，随之丢弃，与 X11 后端一致。
    let main = if cfg.resident {
        drop(handler);
        0
    } else {
        let main = wl.create_window(&cfg, handler, None);
        wl.main = main;
        main
    };
    if main != 0 && cfg.start_hidden {
        if let Some(i) = wl.idx(main) {
            wl.windows[i].hidden = true;
        }
    } else if main != 0 {
        wl.show(main);
        if let Some(t) = startup_token {
            wl.activate(main, Some(t));
        }
    }
    if let Some(w) = &waker {
        w.bind(Box::new(LinuxWake));
    }
    if let Some(si) = single {
        crate::single_instance::install_listener(&si.app_id, main as isize, si.on_second);
    }
    // 常驻模式的「启动即开窗」（`App::start_window`）：请求已排在旁路队列上，进循环前取走建出来。
    if cfg.resident {
        wl.run_callback_window_requests(0);
    }
    wl.run_loop(&mut queue);
    // 没读完的拖入：销毁 offer，源端收到 `cancelled` 即知结束（进程若还不退出，不至于让文件
    // 管理器一直等着）。
    for d in wl.drops.drain(..) {
        d.cancel();
    }
    let _ = queue.flush();
    data::shutdown();
    drag_out::shutdown();
}

// ── 窗口 ─────────────────────────────────────────────────────────────────

/// 窗口的 xdg 角色对象。隐藏时整个销毁、显示时重建：「挂空缓冲取消映射、再做一次无缓冲
/// 提交」按协议也能重新映射，但 weston 13 对第二次首提交不回 configure，窗口就再也出不来；
/// 换一套角色对象在各家合成器上都成立。
struct Role {
    xdg: xdg_surface::XdgSurface,
    top: xdg_toplevel::XdgToplevel,
    /// 装饰协商对象（有 `xdg-decoration` 时）：必须先于 `top` 销毁。
    deco: Option<wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
    /// 模态子窗的 `xdg_dialog_v1`（有协议时）：同样先于 `top` 销毁。
    dialog: Option<wayland_protocols::xdg::dialog::v1::client::xdg_dialog_v1::XdgDialogV1>,
    /// 已交给合成器的窗口图标：首个 configure 后销毁（`toplevel_icon.rs`）。
    icon: Option<toplevel_icon::Pending>,
}

impl Role {
    fn destroy(self) {
        if let Some(d) = self.deco {
            d.destroy();
        }
        if let Some(d) = self.dialog {
            d.destroy();
        }
        if let Some(i) = self.icon {
            i.destroy();
        }
        self.top.destroy();
        self.xdg.destroy();
    }
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct TopState {
    maximized: bool,
    /// 合成器已把窗口置为全屏：没有外框、不画圆角、没有缩放边，且不能当作"浮动尺寸"记下。
    fullscreen: bool,
    activated: bool,
    /// 贴边平铺（任一边，xdg_wm_base v2 起）：同最大化，没有缩放边。
    tiled: bool,
}

/// `xdg_toplevel.wm_capabilities`（v5）：合成器支持哪些窗口操作。没收到时按全支持。
#[derive(Clone, Copy, PartialEq, Debug)]
struct WmCaps {
    maximize: bool,
    minimize: bool,
}

impl Default for WmCaps {
    fn default() -> Self {
        Self {
            maximize: true,
            minimize: true,
        }
    }
}

/// 无边框窗口上按下、尚未移出阈值的待定拖动（见 [`Win::title_drag`]）。
#[derive(Clone, Copy, Debug)]
struct PendingDrag {
    /// `None` = 移动；`Some(边)` = 缩放。
    edge: Option<xdg_toplevel::ResizeEdge>,
    /// 按下点（物理像素，表面内坐标）。
    at: (i32, i32),
    /// 按下事件的 serial：`move` / `resize` 必须带它，合成器凭此认定这是用户发起的。
    serial: u32,
}

/// 每个窗口的状态。`key` 是本后端自编的窗口号，挂在协议对象的 user data 上认窗。
struct Win {
    key: u32,
    surface: wl_surface::WlSurface,
    /// `None` = 未显示或已隐藏（没有角色，合成器眼里它不是窗口）。
    role: Option<Role>,
    /// 当前标题：重建角色时要重设。
    title: String,
    /// 窗口图标：每次建角色时交给合成器（有 `xdg-toplevel-icon-v1` 时）。
    icon: Option<crate::icon::IconSource>,
    /// 尺寸约束（逻辑像素），重建角色时重设。
    min_size: Option<(i32, i32)>,
    max_size: Option<(i32, i32)>,
    /// 逻辑尺寸（表面坐标）：configure 给的就是它。
    logical: (i32, i32),
    /// 非最大化时的逻辑尺寸：合成器还原时给 0×0（「你自己定」），就回到它。
    floating: (i32, i32),
    handler: Box<dyn AppHandler>,
    bg: Color,
    resizable: bool,
    frameless: bool,
    single: Option<String>,
    /// `window_open` 的登记凭据，随本结构体 drop 注销（见 `SingleRegistration`）。
    _single_reg: Option<super::SingleRegistration>,
    owner: Option<u32>,
    modal: bool,
    // ── 缩放 ──
    scale: Scale,
    /// 分数缩放对象报来的首选缩放（×120）。
    fractional120: Option<u32>,
    /// `wl_surface.preferred_buffer_scale`（v6）。
    preferred_int: Option<i32>,
    /// 表面当前所在的输出（`wl_surface.enter` / `leave`）。
    outputs: Vec<wl_output::WlOutput>,
    fractional: Option<WpFractionalScaleV1>,
    viewport: Option<WpViewport>,
    /// 已经随提交生效的 buffer_scale / viewport 目标：只在挂新尺寸缓冲的那次提交里改，
    /// 免得旧缓冲配上新缩放（尺寸不是整数倍是协议错误）。
    applied_buffer_scale: i32,
    applied_dest: Option<(i32, i32)>,
    /// 物理像素尺寸（= 逻辑尺寸按 `scale` 取整）。
    w: i32,
    h: i32,
    pixmap: Option<Pixmap>,
    /// 缓冲刚重建：宿主本帧必须画整窗。
    fresh: bool,
    needs_paint: bool,
    /// 已画进 pixmap、尚未送上屏的区域（拿不到空闲缓冲时留到 `release` 之后）。
    unpresented: Damage,
    /// 回了 `ack_configure`、还欠一次 `commit`。
    must_commit: bool,
    /// 当前角色收到过 configure，可以挂缓冲了。
    configured: bool,
    /// `xdg_toplevel.configure` 带来、待 `xdg_surface.configure` 一并生效的（逻辑尺寸，状态）。
    pending: Option<((i32, i32), TopState)>,
    state: TopState,
    caps: WmCaps,
    /// 被我们隐藏（`WindowOp::Hide`、启动即隐藏）。只有从这个状态唤起才发 `on_window_shown`。
    hidden: bool,
    /// 等着的 `frame` 回调及其发出时刻；按对象身份认，旧角色 / 旧提交的回调不作数。
    frame_cb: Option<(wl_callback::WlCallback, Instant)>,
    last_anim: Instant,
    intervals: Intervals,
    cursor: CursorShape,
    /// 指针停在缩放边上时的方向码：光标显示该方向的缩放形状、压过控件与标题栏要的光标。
    /// 判据见 `resize_edge_at`（与按下接管同源）。
    edge_hover: Option<u32>,
    /// 上一帧的边缘收尾（见 `host::render_frame` 的 `last`）。
    rim: host::Rim,
    /// 已设的不透明区域（逻辑宽、高、圆角）：无边框窗口缓冲带 alpha，不告诉合成器哪里不透明
    /// 的话，它每帧都得对整个表面做混合，最大化的大窗也用不上直接扫描输出。
    opaque: Option<(i32, i32, i32)>,
    slots: ShmSlots,
    bufs: Vec<Option<ShmBuffer>>,
    // ── 指针 ──
    click: ClickTracker,
    capturing: bool,
    /// 有输入法合成串正在内联显示。
    composing: bool,
    /// 无边框窗口：在拖动区 / 缩放边上按下、尚未移动够阈值的待定拖动。
    ///
    /// 与 X11 后端同样「移出阈值才交给合成器」，理由在 Wayland 上换了个形式但依然成立：
    /// `xdg_toplevel.move` 一发，合成器立即接管指针，这次按下配对的松开不再送给我们；只是
    /// 点一下标题栏（没想拖）也会被当成一次移动，而双击标题栏的第二下要靠我们自己的点击
    /// 计数认出来——两下都被合成器吞掉的话就凑不齐。等移出阈值再发，单击 / 双击的按下与
    /// 松开都完整留在客户端。按下的 serial 在按住期间一直有效，晚一点发不影响合成器认可。
    ///
    /// 「这次按下被接管、配对松开也不下发」一并由 `host::DragGate` 管（与 X11 同一份逻辑）。
    title_drag: host::DragGate<PendingDrag>,
    /// 客户端标题栏（`decor.rs`）；合成器给服务端装饰或无边框窗口时不画。
    deco: Option<decor::Deco>,
    /// 装饰协商的结果（true = 我们画），随下一个 `xdg_surface.configure` 生效。
    pending_deco: Option<bool>,
}

impl Win {
    fn visible(&self) -> bool {
        self.configured && !self.hidden
    }

    fn window_state(&self) -> crate::event::WindowState {
        crate::event::WindowState {
            maximized: self.state.maximized,
            // Wayland 不告诉客户端自己是否被最小化。
            minimized: false,
            visible: !self.hidden,
            maximizable: self.resizable && self.caps.maximize,
            minimizable: self.caps.minimize,
            fullscreen: self.state.fullscreen,
        }
    }

    /// 把窗口状态推给宿主，有客户端标题栏的也推给它：最大化按钮画「还原」、合成器不支持的
    /// 按钮（`wm_capabilities`）不显示，都读这份状态。
    fn push_state(&mut self) {
        let st = self.window_state();
        self.handler.on_window_state(st);
        if let Some(d) = self.deco.as_mut() {
            d.host.handler.on_window_state(st);
            d.needs_paint = true;
            d.fresh = true;
        }
    }
}

/// 指针设备及其跨事件状态。
struct Ptr {
    obj: wl_pointer::WlPointer,
    cursor: Cursor,
    /// 指针所在窗口。
    focus: Option<u32>,
    /// 最近一次 `enter` 的 serial（设光标要用）。
    enter_serial: u32,
    /// 表面坐标（逻辑，带小数）。
    pos: (f64, f64),
    wheel: WheelFrame,
    /// 横向滚动量（同一结构：Wayland 横轴正值 = 向右，换算后正 = 向左，正合 `HWheel`）。
    wheel_x: WheelFrame,
    /// 按着的按钮数（隐式抓取期间指针事件仍送给按下时的表面）。
    pressed: u32,
}

/// 键盘设备及其跨事件状态。
struct Kbd {
    obj: wl_keyboard::WlKeyboard,
    xkb: Option<Xkb>,
    focus: Option<u32>,
    repeat: KeyRepeat,
    /// 没有 libxkbcommon 时只提示一次。
    warned: bool,
}

struct Wl {
    qh: QueueHandle<Wl>,
    conn: Connection,
    g: Globals,
    /// `WINDUI_SCALE`：强制缩放，盖过合成器的建议。
    forced_scale: Option<f64>,
    windows: Vec<Win>,
    next_key: u32,
    /// 主窗口：单实例转发的「唤出窗口」指的是它。
    main: u32,
    /// 上屏转换缓冲（复用，容量有上限，见 `shm.rs`）。
    upload_buf: Vec<u8>,
    /// 全局热键（桌面门户）；没注册热键时为 `None`。
    hotkeys: Option<PortalHotkeys>,
    pointer: Option<Ptr>,
    keyboard: Option<Kbd>,
    /// Alt 是否已按着（`host::translate_key` 用）。
    alt_down: bool,
    /// 进行中的文件拖入（`data.rs`）。
    drag: Option<data::DropTarget>,
    /// 已放下、还在读 uri-list 的拖入（`data.rs`）。
    drops: Vec<data::PendingDrop>,
    /// 输入法（`ime.rs`）；合成器不支持 text-input-v3 时为 `None`。
    ime: Option<ime::Ime>,
    /// 把已显示的窗口提到前台（`activation.rs`）；合成器没有 xdg-activation 时为 `None`。
    activation: Option<activation::Activation>,
    activation_warned: bool,
    /// 最近一次输入事件的（serial，所在窗口）：申请激活令牌时带上，合成器据此认定是用户操作。
    last_input: Option<(u32, u32)>,
    /// 零窗口常驻模式：没有主窗，窗口全关也不退出（见 `WindowConfig::resident`）。
    resident: bool,
    /// 系统托盘（未配置为 `None`；总线 / Watcher 不可用时内部降级，见 `tray_sni`）。
    /// SNI 走 D-Bus，与显示协议无关，故与 X11 后端共用同一份实现。
    tray: Option<TrayHost>,
    /// 应用级周期回调（常驻模式才有；窗口模式下由主窗宿主自己跑）。
    app_intervals: Intervals,
    /// 托盘「退出」/ `TrayHandle::quit` 已请求退出。
    quit: bool,
    /// 处理一批托盘事件 / 一次热键期间可用的激活令牌（托盘宿主随点击交来，见 `tray_sni`；
    /// 热键门户随 `Activated` 给出，见 `portal_hotkeys`）：回调里唤起已显示的窗口时用它，
    /// 合成器才肯给焦点。处理完即清。
    ext_token: Option<String>,
}

impl Wl {
    /// 把当前各输出的几何信息折成 `Monitor` 列表交给 `screen`（`event::monitors()` 读它）。
    /// 信息还不全的输出先不报；没有主屏概念，第一块当主屏。
    fn publish_monitors(&self) {
        let mut list: Vec<_> = self
            .g
            .outputs
            .iter()
            .filter_map(|o| super::screen::monitor_from_output(&o.geo, false))
            .collect();
        if let Some(first) = list.first_mut() {
            first.primary = true;
        }
        super::screen::set_wayland_monitors(list);
    }

    fn idx(&self, key: u32) -> Option<usize> {
        self.windows.iter().position(|w| w.key == key)
    }

    fn idx_of_surface(&self, s: &wl_surface::WlSurface) -> Option<usize> {
        self.windows.iter().position(|w| &w.surface == s)
    }

    // ── 建窗 / 显隐 / 关窗 ────────────────────────────────────────────────

    fn create_window(
        &mut self,
        cfg: &WindowConfig,
        mut handler: Box<dyn AppHandler>,
        owner: Option<u32>,
    ) -> u32 {
        let key = self.next_key;
        self.next_key += 1;
        let surface = self.g.compositor.create_surface(&self.qh, key);
        // 分数缩放对象一建好合成器就会报首选缩放；没有 viewporter 就算报了也用不上，不建。
        let fractional = self
            .g
            .fractional
            .as_ref()
            .filter(|_| self.g.viewporter.is_some())
            .map(|m| m.get_fractional_scale(&surface, &self.qh, key));
        // 尺寸约束按表面坐标（逻辑像素）给；不可缩放即最小 = 最大 = 当前。
        // xdg_toplevel.set_max_size 里某轴为 0 即「该轴不限」，与 `size_limits` 同口径。
        let limits = cfg.size_limits();
        let (min_size, max_size) = (limits.min, limits.max);
        // 首帧的缩放只能猜：强制值，否则只有一块屏时用它的 scale，都没有按 1。
        // 进了输出 / 收到首选缩放后按实际值重排（`update_scale`）。
        let guess = scale::pick(scale::Sources {
            forced: self.forced_scale,
            outputs_max: (self.g.outputs.len() == 1).then(|| self.g.outputs[0].scale),
            viewporter: self.g.viewporter.is_some(),
            ..Default::default()
        });
        handler.set_scale(guess.factor as f32);
        let intervals = Intervals::new(handler.intervals(), Instant::now());
        let logical = (cfg.width.max(1), cfg.height.max(1));
        self.windows.push(Win {
            key,
            surface,
            role: None,
            title: cfg.title.clone(),
            icon: cfg.icon.clone(),
            min_size,
            max_size,
            logical,
            floating: logical,
            handler,
            bg: cfg.bg,
            resizable: cfg.resizable,
            frameless: cfg.frameless,
            single: cfg.single.clone(),
            _single_reg: super::SingleRegistration::new(cfg.single.as_deref(), key),
            owner,
            modal: cfg.modal && owner.is_some(),
            scale: guess,
            fractional120: None,
            preferred_int: None,
            outputs: Vec::new(),
            fractional,
            viewport: None,
            applied_buffer_scale: 1,
            applied_dest: None,
            w: guess.to_physical(logical.0),
            h: guess.to_physical(logical.1),
            pixmap: None,
            fresh: true,
            needs_paint: true,
            unpresented: Damage::default(),
            must_commit: false,
            configured: false,
            pending: None,
            state: TopState::default(),
            caps: WmCaps::default(),
            hidden: false,
            frame_cb: None,
            last_anim: Instant::now(),
            intervals,
            cursor: CursorShape::Arrow,
            edge_hover: None,
            rim: host::Rim::default(),
            opaque: None,
            slots: ShmSlots::default(),
            bufs: Vec::new(),
            click: ClickTracker::default(),
            capturing: false,
            composing: false,
            title_drag: host::DragGate::default(),
            deco: None,
            pending_deco: None,
        });
        if let Some(i) = self.idx(key) {
            self.ensure_viewport(i);
        }
        key
    }

    /// viewport 模式需要一个 `wp_viewport`；懒建，建了就留着（切回整数缩放时清目标即可）。
    fn ensure_viewport(&mut self, i: usize) {
        let w = &mut self.windows[i];
        if w.scale.viewport && w.viewport.is_none() {
            if let Some(vp) = &self.g.viewporter {
                w.viewport = Some(vp.get_viewport(&w.surface, &self.qh, ()));
            }
        }
    }

    /// 按窗口当前的缩放来源重算缩放；变了就通知宿主、重算物理尺寸、整窗重画。
    fn update_scale(&mut self, i: usize) {
        let w = &self.windows[i];
        let outputs_max = w
            .outputs
            .iter()
            .filter_map(|o| self.g.outputs.iter().find(|x| &x.obj == o))
            .map(|o| o.scale)
            .max();
        let s = scale::pick(scale::Sources {
            forced: self.forced_scale,
            fractional120: w.fractional120,
            preferred_int: w.preferred_int,
            outputs_max,
            viewporter: self.g.viewporter.is_some(),
        });
        if s == w.scale {
            return;
        }
        let w = &mut self.windows[i];
        log::debug!("窗口 {} 缩放 {:?} → {:?}", w.key, w.scale, s);
        w.scale = s;
        w.handler.set_scale(s.factor as f32);
        if let Some(d) = w.deco.as_mut() {
            d.host.handler.set_scale(s.factor as f32);
            d.needs_paint = true;
        }
        w.w = s.to_physical(w.logical.0);
        w.h = s.to_physical(w.logical.1);
        w.needs_paint = true;
        w.fresh = true;
        self.ensure_viewport(i);
        // 光标也要按新缩放取图。
        let key = self.windows[i].key;
        if self.pointer.as_ref().is_some_and(|p| p.focus == Some(key)) {
            if let Some(p) = self.pointer.as_mut() {
                p.cursor.invalidate();
            }
            self.apply_cursor();
        }
    }

    fn show(&mut self, key: u32) {
        let Some(i) = self.idx(key) else { return };
        let parent = self.windows[i]
            .owner
            .and_then(|o| self.idx(o))
            .and_then(|o| self.windows[o].role.as_ref())
            .map(|r| r.top.clone());
        let w = &mut self.windows[i];
        if std::mem::take(&mut w.hidden) && w.handler.on_window_shown() {
            w.needs_paint = true;
        }
        if w.role.is_some() {
            // 已显示：提到前台（`activation.rs`，异步）。托盘点击 / 热键带来的令牌优先。
            let token = self.ext_token.take();
            self.activate(key, token);
            return;
        }
        let xdg = self.g.wm_base.get_xdg_surface(&w.surface, &self.qh, key);
        let top = xdg.get_toplevel(&self.qh, key);
        top.set_title(w.title.clone());
        top.set_app_id(host::app_id());
        if let Some(p) = &parent {
            top.set_parent(Some(p));
        }
        // 装饰：有协议就协商，没有就有边框窗口自己画（尺寸约束随之计入标题栏）。
        let deco = self.negotiate_decoration(i, &top);
        // 模态子窗：有 `xdg-dialog-v1` 就告诉合成器（它会把父窗置灰、子窗随父窗移动等）；
        // 没有时（GNOME 42、sway）只有 `set_parent` 的层级关系，输入由我们自己挡。
        let dialog = match (&self.g.dialog, self.windows[i].modal && parent.is_some()) {
            (Some(m), true) => {
                let d = m.get_xdg_dialog(&top, &self.qh, ());
                d.set_modal();
                Some(d)
            }
            _ => None,
        };
        let icon = match (&self.g.toplevel_icon, &self.windows[i].icon) {
            (Some(m), Some(src)) => toplevel_icon::apply(
                m,
                &self.g.shm,
                &self.qh,
                &top,
                src,
                self.windows[i].scale.factor,
            ),
            _ => None,
        };
        let bar = self.bar_logical(i);
        let w = &mut self.windows[i];
        if let Some((mw, mh)) = csd::min_with_bar(w.min_size, bar) {
            top.set_min_size(mw, mh);
        }
        if let Some(s) = w.max_size {
            let (mw, mh) = csd::with_bar(s, bar);
            top.set_max_size(mw, mh);
        }
        // 无缓冲的首次提交：合成器据此回第一个 configure，之后才能挂缓冲。
        w.surface.commit();
        // 从属窗口的 parent 指着旧角色（本窗隐藏时已销毁）：换成新的。父窗隐藏期间显示出来的
        // 模态子窗当时没有父窗、没登记成对话框，这里补上。
        for c in &mut self.windows {
            if c.owner == Some(key) {
                if let Some(r) = &mut c.role {
                    r.top.set_parent(Some(&top));
                    if let (Some(m), true, None) = (&self.g.dialog, c.modal, &r.dialog) {
                        let d = m.get_xdg_dialog(&r.top, &self.qh, ());
                        d.set_modal();
                        r.dialog = Some(d);
                    }
                }
            }
        }
        self.windows[i].role = Some(Role {
            xdg,
            top,
            deco,
            dialog,
            icon,
        });
    }

    /// 唤出窗口并提到前台：隐藏着就照常显示（映射时合成器一般会给焦点），再用别处给的令牌
    /// （单实例二次启动转来的）激活；已显示的直接激活。
    fn raise(&mut self, key: u32, token: Option<String>) {
        let shown = self
            .idx(key)
            .is_some_and(|i| self.windows[i].role.is_some());
        let (show, activate) = activation::raise_steps(shown, token.is_some());
        if show {
            self.show(key);
        }
        if activate {
            self.activate(key, token);
        }
    }

    fn hide(&mut self, key: u32) {
        let Some(i) = self.idx(key) else { return };
        self.activation_window_closed(key);
        let w = &mut self.windows[i];
        w.hidden = true;
        if let Some(role) = w.role.take() {
            // 销毁角色即取消映射。再建角色前表面上不能挂着缓冲（协议错误），这里一并卸下。
            role.destroy();
            w.pending_deco = None;
            w.surface.attach(None, 0, 0);
            w.surface.commit();
            w.configured = false;
            w.frame_cb = None;
            w.pending = None;
            w.title_drag.reset();
            // 隐藏期间不留共享内存缓冲（memfd 不计入本进程 RSS，但照样占系统内存）。
            // 合成器可能还持有其中一块：协议允许先销毁，存储由它自己的映射撑到用完。
            for b in w.bufs.drain(..).flatten() {
                b.destroy();
            }
            w.slots = ShmSlots::default();
            // 角色没了，合成器不会再报失活；这里自己补上。
            if std::mem::take(&mut w.state).activated {
                self.deactivated(key);
            }
        }
    }

    fn close_window(&mut self, key: u32) {
        // 从属窗口随主人一起关。
        let owned: Vec<u32> = self
            .windows
            .iter()
            .filter(|w| w.owner == Some(key))
            .map(|w| w.key)
            .collect();
        for o in owned {
            self.close_window(o);
        }
        let Some(i) = self.idx(key) else { return };
        self.ime_window_closed(key);
        self.activation_window_closed(key);
        if self.last_input.is_some_and(|(_, k)| k == key) {
            self.last_input = None;
        }
        if let Some(p) = self.pointer.as_mut().filter(|p| p.focus == Some(key)) {
            p.focus = None;
        }
        if let Some(k) = self.keyboard.as_mut().filter(|k| k.focus == Some(key)) {
            k.focus = None;
            k.repeat.stop();
        }
        // handler 随 Win 一起 drop：宿主状态、渲染资源在此归还。
        let w = self.windows.remove(i);
        // 角色 → 表面 → 缓冲：缓冲销毁时已不挂在任何表面上。
        if let Some(role) = w.role {
            role.destroy();
        }
        if let Some(f) = w.fractional {
            f.destroy();
        }
        if let Some(v) = w.viewport {
            v.destroy();
        }
        w.surface.destroy();
        for b in w.bufs.into_iter().flatten() {
            b.destroy();
        }
    }

    /// 按单例键关窗的请求（`EventCtx::close_window` 排队），走完整关闭决策链。
    /// 返回是否处理了至少一条（调用方据此补输入法焦点对账）。
    fn run_callback_closes(&mut self) -> bool {
        let keys = crate::event::take_callback_closes();
        for k in &keys {
            if let Some(w) = self.windows.iter().find(|w| w.single.as_deref() == Some(k)) {
                let wk = w.key;
                self.request_close(wk);
            }
        }
        !keys.is_empty()
    }

    /// 落地 `event::request_window_op` 排的操作（排在关窗、开窗之后）。目标不存在时跳过。
    fn run_targeted_ops(&mut self) {
        for (target, op) in crate::event::take_targeted_ops() {
            let key = match &target {
                crate::event::WindowTarget::Main => Some(self.main),
                crate::event::WindowTarget::Single(k) => self
                    .windows
                    .iter()
                    .find(|w| w.single.as_deref() == Some(k.as_str()))
                    .map(|w| w.key),
            };
            if let Some(key) = key.filter(|k| self.idx(*k).is_some()) {
                self.apply_window_op(key, op);
            }
        }
    }

    /// 把一个开窗请求落成真窗口（单例命中则前置已有的）。窗口事件回调与托盘 / 热键回调共用。
    fn realize_callback_window(&mut self, item: NewWindow, owner: u32) {
        match item {
            NewWindow::Focus(k) => {
                if let Some(w) = self
                    .windows
                    .iter()
                    .find(|w| w.single.as_deref() == Some(&k))
                {
                    let wk = w.key;
                    self.show(wk);
                }
            }
            NewWindow::Create(cfg, handler) => {
                // 主人可能刚被关闭请求关掉（或常驻模式根本没有主窗）：此时新窗不挂主人。
                let o = (cfg.owned || cfg.modal)
                    .then_some(owner)
                    .filter(|o| self.idx(*o).is_some());
                let modal = cfg.modal;
                let nk = self.create_window(&cfg, handler, o);
                self.show(nk);
                // 模态子窗挡住了主人：指针还停在主人缩放边上的话当场收掉缩放光标。
                if let (true, Some(o)) = (modal, o) {
                    if self.pointer.as_ref().is_some_and(|p| p.focus == Some(o)) {
                        self.update_edge_hover();
                    }
                }
            }
        }
    }

    /// 托盘 / 热键 / 应用级回调排队的关窗、开窗请求（`TrayCtx::open_window` 等）。
    fn run_callback_window_requests(&mut self, owner: u32) {
        let closed = self.run_callback_closes();
        let open: Vec<String> = self
            .windows
            .iter()
            .filter_map(|w| w.single.clone())
            .collect();
        let items = crate::app::take_callback_windows(&|k| open.iter().any(|o| o == k));
        let opened = !items.is_empty();
        for item in items {
            self.realize_callback_window(item, owner);
        }
        self.run_targeted_ops();
        if closed || opened {
            self.ime_resync_focus();
        }
    }

    /// 落地**应用级**回调（通道、周期、托盘）产生的副作用：运行期托盘意图、关窗与开窗请求、
    /// 跨窗口脏标记。对应 X11 后端的同名函数。
    fn apply_app_effects(&mut self, repaint: bool) {
        self.apply_tray_ops();
        let ops = crate::app::take_app_hotkey_ops();
        if let Some(hk) = &mut self.hotkeys {
            for (id, op) in ops {
                hk.apply(id, op);
            }
        }
        let main = self.main;
        self.run_callback_window_requests(main);
        let dirty = crate::signal::take_cross_window_dirty();
        if repaint || dirty {
            for w in &mut self.windows {
                if dirty {
                    // 光标脏区会让下一帧走局部重绘、不重排，见 `on_shared_state_changed`。
                    w.handler.on_shared_state_changed();
                }
                w.needs_paint = true;
            }
        }
    }

    /// 把运行期托盘意图（`TrayHandle`）交给托盘；没装托盘就丢弃（与 Windows / X11 一致）。
    fn apply_tray_ops(&mut self) {
        // 在 `Quit` 处切开：退出不依赖托盘，其后的意图丢弃。
        let (ops, quit) =
            crate::platform::tray::split_at_quit(crate::platform::tray::take_tray_ops());
        if let Some(t) = &mut self.tray {
            for op in ops {
                t.apply_op(op);
            }
        }
        if quit {
            self.quit_all();
        }
    }

    /// 退出应用：截断旁路队列、销毁全部窗口、置退出标志。托盘「退出」与 `TrayHandle::quit`
    /// 共用。托盘图标随 `self.tray` 的 Drop 移除。
    fn quit_all(&mut self) {
        let _ = crate::event::take_callback_windows();
        let _ = crate::event::take_callback_closes();
        let _ = crate::event::take_targeted_ops();
        let keys: Vec<u32> = self.windows.iter().map(|w| w.key).collect();
        for k in keys {
            self.close_window(k);
        }
        self.quit = true;
    }

    /// 跑命中的全局热键回调：窗口意图落到主窗，开 / 关窗请求照常消费（同 X11 的
    /// `on_hotkey`）。门户给的激活令牌在这一次回调期间可用，热键唤起已显示的窗口时拿它换焦点。
    fn process_hotkeys(&mut self) {
        let Some(hk) = &mut self.hotkeys else { return };
        let fired = hk.take_fired();
        if fired.is_empty() {
            return;
        }
        let main = self.main;
        for a in fired {
            self.ext_token = a.token;
            if let Some(op) = a.op {
                self.apply_window_op(main, op);
            }
            self.run_callback_window_requests(main);
            self.ext_token = None;
        }
        self.apply_app_effects(false);
    }

    /// 跑托盘 / 菜单事件的回调并执行它们排的意图。
    fn process_tray(&mut self) {
        let Some(t) = &mut self.tray else { return };
        let token = t.take_activation_token();
        let actions = t.poll_actions();
        if actions.is_empty() {
            return;
        }
        self.ext_token = token;
        for a in actions {
            if !self.run_tray_action(a) {
                break;
            }
        }
        if !self.quit {
            self.apply_app_effects(false);
        }
        // 没用上的令牌不留到下一次：它属于这一次点击。
        self.ext_token = None;
    }

    /// 执行一条托盘意图；返回 false 表示应丢弃其后的意图（退出）。
    fn run_tray_action(&mut self, action: TrayAction) -> bool {
        let main = self.main;
        if main == 0
            && matches!(
                action,
                TrayAction::Show | TrayAction::Hide | TrayAction::Toggle
            )
        {
            log::debug!("托盘意图 {action:?} 被忽略：常驻模式没有主窗（唤起界面请用 open_window）");
        }
        match action {
            TrayAction::Show => self.apply_window_op(main, WindowOp::Show),
            TrayAction::Hide => self.apply_window_op(main, WindowOp::Hide),
            TrayAction::Toggle => {
                let visible = self.idx(main).is_some_and(|i| self.windows[i].visible());
                let op = if visible {
                    WindowOp::Hide
                } else {
                    WindowOp::Show
                };
                self.apply_window_op(main, op);
            }
            TrayAction::OpenWindow => {
                let open: Vec<String> = self
                    .windows
                    .iter()
                    .filter_map(|w| w.single.clone())
                    .collect();
                if let Some(item) =
                    crate::app::take_callback_window(&|k| open.iter().any(|o| o == k))
                {
                    self.realize_callback_window(item, main);
                }
            }
            TrayAction::CloseWindow(key) => {
                if let Some(k) = self
                    .windows
                    .iter()
                    .find(|w| w.single.as_deref() == Some(key.as_str()))
                    .map(|w| w.key)
                {
                    self.request_close(k);
                }
            }
            TrayAction::Notify { title, body, tag } => {
                if let Some(t) = &mut self.tray {
                    t.notify(&title, &body, tag.as_deref());
                }
            }
            // 刻意绕过 `hide_on_close` 与各窗口的关闭确认：托盘「退出」是常驻应用唯一的出口。
            TrayAction::Quit => {
                self.quit_all();
                return false;
            }
        }
        true
    }

    fn request_close(&mut self, key: u32) {
        let Some(i) = self.idx(key) else { return };
        // 模态子窗开着：owner 的关闭不生效（理由同 X11 后端）。
        if self.blocked_by_modal(key).is_some() {
            return;
        }
        let allow = {
            let _g = crate::platform::EventDispatchGuard::enter();
            self.windows[i].handler.on_close_request()
        };
        if allow {
            self.close_window(key);
            // 关的可能是模态子窗：owner 的文本框随之可以输入了，而 owner 自己不一定再有事件
            // 触发对账，这里补一次（同 `after_event`；这一调用没有单测覆盖）。
            self.ime_resync_focus();
        } else {
            self.windows[i].needs_paint = true;
            self.after_event(key);
        }
    }

    fn blocked_by_modal(&self, key: u32) -> Option<u32> {
        self.windows
            .iter()
            .find(|w| w.modal && w.owner == Some(key))
            .map(|w| w.key)
    }

    fn apply_window_op(&mut self, key: u32, op: WindowOp) {
        let Some(i) = self.idx(key) else { return };
        let w = &self.windows[i];
        match op {
            WindowOp::Show => return self.show(key),
            WindowOp::Hide => return self.hide(key),
            WindowOp::Restore if w.role.is_none() => return self.show(key),
            WindowOp::SetAlwaysOnTop(_) => {
                log::debug!("Wayland 没有窗口置顶协议，忽略");
                return;
            }
            _ => {}
        }
        // 以下都要作用在已显示的窗口上；隐藏着的窗口没有角色，请求无从发出，照常忽略。
        let Some(top) = w.role.as_ref().map(|r| &r.top) else {
            return;
        };
        match op {
            WindowOp::Minimize if w.caps.minimize => top.set_minimized(),
            WindowOp::Minimize => log::debug!("合成器不支持最小化（wm_capabilities）"),
            WindowOp::Maximize | WindowOp::ToggleMaximize if !w.caps.maximize => {
                log::debug!("合成器不支持最大化（wm_capabilities）")
            }
            WindowOp::Maximize => top.set_maximized(),
            WindowOp::ToggleMaximize if w.state.maximized => top.unset_maximized(),
            WindowOp::ToggleMaximize => top.set_maximized(),
            WindowOp::ToggleFullscreen if w.state.fullscreen => top.unset_fullscreen(),
            WindowOp::ToggleFullscreen => top.set_fullscreen(None),
            // 全屏中只退出全屏（回到进入前的状态，含此前的最大化），与 win32 / macOS 一致。
            WindowOp::Restore if w.state.fullscreen => top.unset_fullscreen(),
            WindowOp::Restore => top.unset_maximized(),
            WindowOp::Show | WindowOp::Hide | WindowOp::SetAlwaysOnTop(_) => {}
        }
    }

    /// 窗口失活（`xdg_toplevel` 的 activated 状态消失、或被我们隐藏）：通知宿主，收掉
    /// 这扇窗口上进行中的指针捕获（拖到一半 Alt+Tab 走，松开再也不会来），复位 Alt。
    fn deactivated(&mut self, key: u32) {
        let Some(i) = self.idx(key) else { return };
        self.alt_down = false;
        self.deco_active(i, false);
        let w = &mut self.windows[i];
        let _g = crate::platform::EventDispatchGuard::enter();
        let mut r = w.handler.on_window_activated(false);
        if std::mem::take(&mut w.capturing) {
            r |= w.handler.on_capture_lost();
        }
        if r {
            w.needs_paint = true;
        }
    }

    // ── configure ─────────────────────────────────────────────────────────

    /// `xdg_surface.configure`：回 ack，把随之而来的 toplevel 尺寸 / 状态一并生效。
    fn on_configure(&mut self, key: u32, xdg: &xdg_surface::XdgSurface, serial: u32) {
        let Some(i) = self.idx(key) else { return };
        if !self.windows[i].role.as_ref().is_some_and(|r| &r.xdg == xdg) {
            return;
        }
        // 装饰协商的结果与尺寸一起生效：先定标题栏有没有，下面才知道内容区多高。
        let old_bar = self.bar_logical(i);
        let switched = match self.windows[i].pending_deco.take() {
            Some(on) => self.set_csd(i, on),
            None => false,
        };
        let bar = self.bar_logical(i);
        let w = &mut self.windows[i];
        // 只换了装饰模式、合成器没给新尺寸：整窗尺寸照旧（最大化 / 平铺时它就是合成器配置的
        // 尺寸，不能超出），内容区随标题栏的有无伸缩。
        if switched && w.pending.is_none() {
            let content = csd::rebar(w.logical.1, old_bar, bar);
            w.logical.1 = content;
            w.h = w.scale.to_physical(content);
            if !w.state.maximized && !w.state.fullscreen {
                w.floating.1 = csd::rebar(w.floating.1, old_bar, bar);
            }
            w.push_state();
        }
        // 只认当前角色：隐藏再显示换过一套角色对象，旧的那套在队列里残留的事件要丢掉，
        // 拿新角色去 ack 旧 serial 是协议错误。
        let Some(role) = w.role.as_ref().filter(|r| &r.xdg == xdg) else {
            return;
        };
        role.xdg.ack_configure(serial);
        let first = !std::mem::replace(&mut w.configured, true);
        // 合成器回 configure 时已处理过带 `set_icon` 的那次提交：图标对象与缓冲可以放了。
        if let Some(i) = w.role.as_mut().and_then(|r| r.icon.take()) {
            i.destroy();
        }
        w.must_commit = true;
        w.needs_paint = true;
        let Some(((lw, lh), st)) = w.pending.take() else {
            return;
        };
        // 给了尺寸就服从（它含标题栏，内容区扣掉）；0 = 合成器不指定，由我们定——回到非最大化
        // 时的尺寸。
        let logical = if lw > 0 && lh > 0 {
            (lw, csd::content_height(lh, bar))
        } else {
            w.floating
        };
        w.logical = logical;
        w.w = w.scale.to_physical(logical.0);
        w.h = w.scale.to_physical(logical.1);
        if !st.maximized && !st.fullscreen {
            w.floating = logical;
        }
        let old = std::mem::replace(&mut w.state, st);
        if old.maximized != st.maximized || old.fullscreen != st.fullscreen || first {
            w.push_state();
        }
        if old.activated != st.activated {
            if st.activated {
                {
                    let _g = crate::platform::EventDispatchGuard::enter();
                    // 本函数开头已置 `needs_paint`，宿主回调的「要不要重画」不必再看。
                    w.handler.on_window_activated(true);
                }
                self.deco_active(i, true);
            } else {
                self.deactivated(key);
            }
        }
        // 尺寸 / 最大化变了，缩放边跟着变：指针就在这扇窗上时按新几何重判悬停，
        // 免得最大化后还挂着缩放光标。
        if self.pointer.as_ref().is_some_and(|p| p.focus == Some(key)) {
            self.update_edge_hover();
        }
        self.after_event(key);
    }

    // ── 事件循环 ──────────────────────────────────────────────────────────

    fn run_loop(&mut self, queue: &mut EventQueue<Wl>) {
        let pipe = super::sys::pipe();
        loop {
            if let Err(e) = queue.dispatch_pending(self) {
                log::error!("Wayland 事件分发失败：{e}");
                eprintln!("[windui] Wayland 事件分发失败，退出：{e}");
                return;
            }
            // 跨线程唤醒：后台消息、单实例转发的 argv。
            if pipe.is_some_and(|p| p.drain()) {
                if let Some(mut ids) = crate::single_instance::run_pending_on_main() {
                    // 更早的几次启动也各 activate 一次，GNOME 才结束它们各自的启动序列；最新的
                    // 放最后，焦点由它定。主窗口已关就借一扇还开着的窗口，免得启动器转到超时。
                    let latest = ids.pop();
                    let target = if self.idx(self.main).is_some() {
                        Some(self.main)
                    } else {
                        self.windows
                            .iter()
                            .find(|w| w.role.is_some())
                            .map(|w| w.key)
                    };
                    if let Some(key) = target {
                        for id in ids {
                            self.activate(key, Some(id));
                        }
                        self.raise(key, latest);
                    }
                }
                for w in &mut self.windows {
                    w.needs_paint = true;
                }
                // 常驻模式没有窗口出帧就没人排空 `App::channel`：一个都没有能出帧的窗口时走
                // 应用级路径（有窗口时通道随帧由持消费权的宿主排空，这里再排会消费两遍）。
                if self.resident && !self.windows.iter().any(|w| w.visible()) {
                    let repaint = crate::app::drain_app_channels();
                    self.apply_app_effects(repaint);
                }
                // 托盘 / 菜单事件与全局热键：D-Bus 线程写完事件才写唤醒管道，到这里必能取到。
                self.process_tray();
                self.process_hotkeys();
            }
            if self.quit {
                let _ = queue.flush();
                return;
            }
            // 剪贴板应答：接着写上一轮没写完的（对方读得慢时分多轮写完，不卡界面）。
            data::pump_sends();
            // 拖入：接着读已放下的 uri-list，读完的交给窗口；拖出放回了本程序窗口的也在此交付。
            self.pump_drops();
            self.deliver_local_drops();
            let timeout = self.tick_timers();
            self.paint_dirty();
            // 本轮里任何回调排的托盘意图（改提示 / 换图标 / 通知 / 退出）与菜单状态变化在此落地。
            self.apply_tray_ops();
            if let Some(t) = &mut self.tray {
                t.refresh_menu();
            }
            if self.quit || (self.windows.is_empty() && !self.resident) {
                let _ = queue.flush();
                return;
            }
            // 发送缓冲满时请求留在库里：这一轮连带等连接可写，否则合成器若正等着这些请求
            // （等 commit 才回 configure / done），双方会互相干等。
            let mut unsent = false;
            match queue.flush() {
                Ok(()) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    unsent = true;
                }
                Err(e) => {
                    eprintln!("[windui] Wayland 连接断开，退出：{e}");
                    return;
                }
            }
            // 队列里已有未分发的事件（出帧期间读进来的）：不睡，回到开头分发。
            let Some(guard) = queue.prepare_read() else {
                continue;
            };
            let any_dirty = self.windows.iter().any(|w| {
                csd::frame_due(
                    w.visible(),
                    w.needs_paint,
                    w.deco.as_ref().is_some_and(|d| d.on && d.needs_paint),
                )
            });
            let (mut writable, send_deadline) = data::pending_sends();
            let (drop_fds, drop_deadline) = self.pending_drops();
            let timeout = if any_dirty || drag_out::has_local_drops() {
                Some(Duration::ZERO)
            } else {
                [send_deadline, drop_deadline]
                    .into_iter()
                    .flatten()
                    .map(|d| d.saturating_duration_since(Instant::now()))
                    .chain(timeout)
                    .min()
            };
            let wl_fd = guard.connection_fd().as_raw_fd();
            let mut fds = vec![wl_fd];
            if let Some(p) = pipe {
                fds.push(p.read.as_raw_fd());
            }
            fds.extend(drop_fds);
            if unsent {
                writable.push(wl_fd);
            }
            super::sys::wait_io(&fds, &writable, timeout);
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    eprintln!("[windui] Wayland 连接断开，退出：{e}");
                    return;
                }
            }
        }
    }

    /// 触发到期的 interval、按键重复与动画帧，返回距下一个截止的时长（`None` = 无定时需求）。
    fn tick_timers(&mut self) -> Option<Duration> {
        let now = Instant::now();
        let mut next: Option<Instant> = None;
        let mut at = |t: Instant| next = Some(next.map_or(t, |n: Instant| n.min(t)));
        // 记窗口号而不是下标：回调可能关窗，`Vec::remove` 之后下标整体前移。
        let mut fired: Vec<(u32, usize)> = Vec::new();
        let mut iv_next = None;
        for w in self.windows.iter_mut() {
            let key = w.key;
            fired.extend(
                w.intervals
                    .fire_due(now, &mut iv_next)
                    .into_iter()
                    .map(|idx| (key, idx)),
            );
        }
        // 应用级周期回调（常驻模式）：与窗口定时器同一条截止线，睡眠时长一并收拢。
        let app_fired = self.app_intervals.fire_due(now, &mut iv_next);
        if let Some(t) = iv_next {
            at(t);
        }
        if !app_fired.is_empty() {
            let mut repaint = false;
            for idx in app_fired {
                repaint |= crate::app::dispatch_app_interval(idx);
            }
            self.apply_app_effects(repaint);
        }
        for (key, idx) in fired {
            let Some(wi) = self.idx(key) else { continue };
            let r = {
                let _g = crate::platform::EventDispatchGuard::enter();
                self.windows[wi].handler.on_interval_fired(idx)
            };
            if r {
                self.windows[wi].needs_paint = true;
            }
            self.after_event(key);
        }

        // 按键重复：客户端自己计时（Wayland 服务端不发重复事件）。
        let repeat = self.keyboard.as_mut().and_then(|k| k.repeat.due(now));
        if let Some(kc) = repeat {
            self.on_key_code(kc, true, true);
        }
        if let Some(t) = self.keyboard.as_ref().and_then(|k| k.repeat.deadline()) {
            at(t);
        }

        // 动画：可见、在请求续帧、上一帧的 frame 回调已回来（或超时当丢了），且上一帧已经
        // 送上屏（缓冲都被合成器占着时再画也无处呈现，等 release）。
        for w in &mut self.windows {
            let deco_anim = w
                .deco
                .as_ref()
                .is_some_and(|d| d.on && d.host.handler.wants_animation());
            let content_anim = w.handler.wants_animation();
            if !w.visible() || !(content_anim || deco_anim) {
                continue;
            }
            if let Some((_, since)) = &w.frame_cb {
                if since.elapsed() < FRAME_CALLBACK_TIMEOUT {
                    at(*since + FRAME_CALLBACK_TIMEOUT);
                    continue;
                }
                w.frame_cb = None;
            }
            if !w.unpresented.is_empty() {
                continue;
            }
            // 内容与标题栏各按各的截止时间：标题栏按钮的淡入淡出按满帧走，内容照它自报的
            // （光标闪烁 500ms）——不能让标题栏动画逼内容每帧重画。
            let content = content_anim.then(|| {
                (
                    w.last_anim.elapsed(),
                    anim_gap(w.handler.next_frame_delay_ms() as u64),
                )
            });
            let bar = w
                .deco
                .as_ref()
                .filter(|_| deco_anim)
                .map(|d| (d.last_anim.elapsed(), anim_gap(0)));
            let tick = csd::anim_tick(content, bar);
            if tick.content {
                w.last_anim = now;
                w.needs_paint = true;
            }
            if tick.bar {
                if let Some(d) = w.deco.as_mut() {
                    d.last_anim = now;
                    d.needs_paint = true;
                }
            }
            if let Some(left) = tick.wait {
                at(now + left);
            }
        }
        next.map(|n| n.saturating_duration_since(Instant::now()))
    }

    fn paint_dirty(&mut self) {
        // 按窗口号迭代：`after_event` 可能关窗、开窗，下标会漂。
        let keys: Vec<u32> = self.windows.iter().map(|w| w.key).collect();
        for key in keys {
            let Some(i) = self.idx(key) else { continue };
            let w = &mut self.windows[i];
            if !w.visible() {
                continue;
            }
            // 内容与客户端标题栏各画各的：标题栏按钮的悬停 / 动画不逼内容整窗重画，反之亦然。
            let content = w.needs_paint || w.pixmap.is_none();
            let deco = w.deco.as_ref().is_some_and(|d| d.on && d.needs_paint);
            if content || deco {
                let bar = self.bar_phys(i);
                let w = &mut self.windows[i];
                let mut damage = Damage::default();
                let mut full = false;
                if content {
                    w.needs_paint = false;
                    let (cw, ch) = (w.w, w.h);
                    let drawn = host::render_frame(
                        w.handler.as_mut(),
                        &mut w.pixmap,
                        &mut w.fresh,
                        (cw, ch),
                        w.bg,
                        host::RimWant {
                            outline: w.frameless && !w.state.maximized && !w.state.fullscreen,
                            // Wayland 的表面总是被合成，ARGB 缓冲的透明角直接生效；平铺时
                            // 与最大化一样贴着屏幕边或别的窗口，圆角留缝难看。
                            radius: if w.frameless
                                && !w.state.maximized
                                && !w.state.fullscreen
                                && !w.state.tiled
                            {
                                host::WINDOW_CORNER * w.scale.factor as f32
                            } else {
                                0.0
                            },
                        },
                        &mut w.rim,
                    );
                    if w.frameless {
                        let corner = if w.rim.radius > 0.0 {
                            host::WINDOW_CORNER.ceil() as i32
                        } else {
                            0
                        };
                        let want = (w.logical.0, w.logical.1, corner);
                        if w.opaque != Some(want) {
                            w.opaque = Some(want);
                            set_opaque_region(&self.g.compositor, &self.qh, &w.surface, want);
                        }
                    }
                    full = drawn.is_some_and(|d| d == Rect::new(0, 0, cw, ch));
                    // 内容画在标题栏下面：缓冲坐标 = 内容坐标下移标题栏高度。
                    if let Some(d) = drawn {
                        damage = Damage::content(csd::content_to_buffer(d, bar));
                    }
                }
                if let Some(d) = self.paint_deco(i, full) {
                    damage = damage.union(Damage::bar(d));
                }
                let w = &mut self.windows[i];
                w.unpresented = w.unpresented.union(damage);
                if content {
                    self.after_event(key);
                }
            }
            if let Some(i) = self.idx(key) {
                self.present(i, content || deco);
            }
        }
    }

    /// 把 pixmap 里未上屏的部分写进一块空闲缓冲并提交。
    ///
    /// `painted`：本轮刚出过帧。只有这时才为动画请求 frame 回调——每轮循环都会来这里，
    /// 不看它的话，报了较长截止时间（光标闪烁 500ms）的窗口会在每个回调之后立刻再要一个，
    /// 退化成按刷新率空提交。
    fn present(&mut self, i: usize, painted: bool) {
        let bar = self.bar_phys(i);
        let w = &mut self.windows[i];
        if !w.visible() {
            return;
        }
        let deco_anim = w
            .deco
            .as_ref()
            .is_some_and(|d| d.on && d.host.handler.wants_animation());
        let want_frame =
            painted && w.frame_cb.is_none() && (w.handler.wants_animation() || deco_anim);
        let damage = w.unpresented;
        if damage.is_empty() {
            {
                // 没有新像素，但 ack 过的 configure 要一次提交才生效；动画中的窗口也照样
                // 要 frame 回调——否则这一帧没回调可等，退化成按 `MIN_FRAME_GAP_MS` 空转。
                w.unpresented = Damage::default();
                if want_frame {
                    w.frame_cb = Some((w.surface.frame(&self.qh, w.key), Instant::now()));
                }
                if std::mem::take(&mut w.must_commit) || want_frame {
                    w.surface.commit();
                }
                return;
            }
        }
        let Some(pixmap) = w.pixmap.as_ref() else {
            return;
        };
        let bar_pm = w
            .deco
            .as_ref()
            .filter(|d| d.on)
            .and_then(|d| d.pixmap.as_ref());
        let bar_ok =
            bar == 0 || bar_pm.is_some_and(|p| p.width() as i32 == w.w && p.height() as i32 == bar);
        if pixmap.width() as i32 != w.w || pixmap.height() as i32 != w.h || !bar_ok {
            // 尺寸刚变、还没按新尺寸画：等下一次出帧。
            w.needs_paint = true;
            return;
        }
        let total_h = w.h + bar;
        let Some(plan) = w.slots.plan(w.w, total_h, bar, damage) else {
            return; // 缓冲都在合成器手里，等 release。
        };
        if plan.recreate || w.bufs.get(plan.index).is_none_or(|b| b.is_none()) {
            if w.bufs.len() <= plan.index {
                w.bufs.resize_with(plan.index + 1, || None);
            }
            if let Some(old) = w.bufs[plan.index].take() {
                old.destroy();
            }
            // 无边框窗口要透明圆角，缓冲带 alpha；其余窗口不透明，XRGB 让合成器省掉混合。
            let alpha = w.frameless;
            match create_buffer(
                &self.g.shm,
                &self.qh,
                w.key,
                plan.index,
                w.w,
                total_h,
                alpha,
            ) {
                Ok(b) => w.bufs[plan.index] = Some(b),
                Err(e) => {
                    log::error!("创建 wl_shm 缓冲失败（{}×{}）：{e}", w.w, total_h);
                    w.slots.fail(plan.index);
                    return;
                }
            }
        }
        let Some(buf) = w.bufs[plan.index].as_ref() else {
            return;
        };
        // 标题栏占缓冲的上 `bar` 行，内容在它下面；两段各写各的。
        let wr = plan.write;
        let mut res = Ok(());
        if let Some(c) = wr.content {
            let src = csd::buffer_to_content(c, bar);
            res = write_pixels(&buf.file, pixmap, src, bar, &mut self.upload_buf);
        }
        if let (Ok(()), Some(bpm), Some(b)) = (&res, bar_pm, wr.bar) {
            res = write_pixels(&buf.file, bpm, b, 0, &mut self.upload_buf);
        }
        if let Err(e) = res {
            log::error!("写 wl_shm 缓冲失败：{e}");
            w.slots.fail(plan.index);
            return;
        }
        // 缩放随「挂新尺寸缓冲」的这次提交一起生效（见 `applied_buffer_scale`）。
        let bs = w.scale.buffer_scale();
        if bs != w.applied_buffer_scale {
            w.surface.set_buffer_scale(bs);
            w.applied_buffer_scale = bs;
        }
        if let Some(vp) = &w.viewport {
            let bar_l = w.deco.as_ref().map_or(0, decor::Deco::height);
            let dest = w
                .scale
                .viewport
                .then_some((w.logical.0, w.logical.1 + bar_l));
            if dest != w.applied_dest {
                let (dw, dh) = dest.unwrap_or((-1, -1));
                vp.set_destination(dw, dh);
                w.applied_dest = dest;
            }
        }
        w.surface.attach(Some(&buf.buffer), 0, 0);
        for r in plan.write.rects() {
            w.surface.damage_buffer(r.x, r.y, r.w, r.h);
        }
        if want_frame {
            w.frame_cb = Some((w.surface.frame(&self.qh, w.key), Instant::now()));
        }
        w.surface.commit();
        w.unpresented = Damage::default();
        w.must_commit = false;
    }

    /// 事件分发后的收尾：窗口操作、标题、光标、对话框、开窗、关窗、跨窗口脏。
    fn after_event(&mut self, key: u32) {
        let Some(i) = self.idx(key) else { return };
        let open: Vec<String> = self
            .windows
            .iter()
            .filter_map(|w| w.single.clone())
            .collect();
        let w = &mut self.windows[i];
        let Requests {
            op,
            dialog,
            close,
            title,
            hotkey_ops,
            new_windows,
            cursor,
            ime_caret,
        } = Requests::take(w.handler.as_mut(), &|k| open.iter().any(|o| o == k));
        let cursor_changed = std::mem::replace(&mut w.cursor, cursor) != cursor;
        let title_changed = title.is_some();
        if let Some(t) = title {
            if let Some(r) = &w.role {
                r.top.set_title(t.clone());
            }
            w.title = t;
        }
        if title_changed {
            self.deco_title(i);
        }
        if cursor_changed && self.pointer.as_ref().is_some_and(|p| p.focus == Some(key)) {
            self.apply_cursor();
        }
        self.ime_update(key, ime_caret);
        if let Some(hk) = &mut self.hotkeys {
            for (id, op) in hotkey_ops {
                hk.apply(id, op);
            }
        }
        if let Some(op) = op {
            self.apply_window_op(key, op);
        }
        if let Some(req) = dialog {
            // 对话框是阻塞的（门户 / zenity 在自己的进程里跑）。先把已排的请求送出去。
            // 已知缺口：阻塞期间不分发事件，也就不回 `xdg_wm_base.ping`，对话框开久了合成器
            // 可能把本应用标成「无响应」（X11 后端同样不处理 _NET_WM_PING）。
            let _ = self.conn.flush();
            // 闭包里可能发起文件拖出：拖动期间主循环不转，先把「哪些窗口能接」登记好。
            drag_out::set_targets(self.local_drop_targets());
            req.run();
            if let Some(i) = self.idx(key) {
                self.windows[i].needs_paint = true;
            }
        }
        // 本窗事件回调里 `ctx.close_window(key)` 排的关闭。先关后开，与 win32 / X11 同序。
        let closed_by_key = self.run_callback_closes();
        let opened = !new_windows.is_empty();
        for item in new_windows {
            self.realize_callback_window(item, key);
        }
        self.run_targeted_ops();
        // 开了或关了窗：模态子窗的开关会改变文本焦点窗口能否输入，事后补一次对账。
        let windows_changed = close || opened || closed_by_key;
        if close {
            self.close_window(key);
        }
        if windows_changed {
            // 模态子窗开 / 关会改变文本焦点窗口能否输入。
            self.ime_resync_focus();
        }
        if crate::signal::take_cross_window_dirty() {
            for w in &mut self.windows {
                if w.key != key {
                    // 光标脏区会让下一帧走局部重绘、不重排，见 `on_shared_state_changed`。
                    w.handler.on_shared_state_changed();
                    w.needs_paint = true;
                }
            }
        }
    }

    /// 把指针所在窗口的光标形状设上去。
    fn apply_cursor(&mut self) {
        let Some(p) = self.pointer.as_mut() else {
            return;
        };
        let Some(i) = p
            .focus
            .and_then(|k| self.windows.iter().position(|w| w.key == k))
        else {
            return;
        };
        let w = &self.windows[i];
        // 指针在客户端标题栏上：光标归标题栏宿主（窗口按钮、空白处都是箭头）。
        let shape = match (w.edge_hover, w.deco.as_ref().filter(|d| d.on && d.hover)) {
            (Some(dir), _) => Look::Resize(dir),
            (None, Some(d)) => Look::Shape(d.host.handler.cursor()),
            (None, None) => Look::Shape(w.cursor),
        };
        let (compositor, qh) = (&self.g.compositor, &self.qh);
        p.cursor.apply(
            &p.obj,
            p.enter_serial,
            shape,
            w.scale.factor,
            &self.conn,
            &self.g.shm,
            || compositor.create_surface(qh, 0),
        );
    }
}

/// 设表面的不透明区域（表面坐标 = 逻辑像素）：方角为整面，圆角时扣掉四个角的方块
/// （横竖两条矩形的并）。下次 commit 生效。
fn set_opaque_region(
    compositor: &wl_compositor::WlCompositor,
    qh: &QueueHandle<Wl>,
    surface: &wl_surface::WlSurface,
    (w, h, r): (i32, i32, i32),
) {
    let region = compositor.create_region(qh, ());
    if r > 0 && w > 2 * r && h > 2 * r {
        region.add(0, r, w, h - 2 * r);
        region.add(r, 0, w - 2 * r, h);
    } else if r == 0 {
        region.add(0, 0, w, h);
    }
    surface.set_opaque_region(Some(&region));
    region.destroy();
}

/// `xdg_toplevel.configure` 的状态数组（原生字节序的 u32 列表）。
fn parse_states(raw: &[u8]) -> TopState {
    let mut st = TopState::default();
    for v in u32_list(raw) {
        match xdg_toplevel::State::try_from(v) {
            Ok(xdg_toplevel::State::Maximized) => st.maximized = true,
            Ok(xdg_toplevel::State::Fullscreen) => st.fullscreen = true,
            Ok(xdg_toplevel::State::Activated) => st.activated = true,
            Ok(
                xdg_toplevel::State::TiledLeft
                | xdg_toplevel::State::TiledRight
                | xdg_toplevel::State::TiledTop
                | xdg_toplevel::State::TiledBottom,
            ) => st.tiled = true,
            _ => {}
        }
    }
    st
}

/// `xdg_toplevel.wm_capabilities` 的能力数组。
fn parse_caps(raw: &[u8]) -> WmCaps {
    let mut c = WmCaps {
        maximize: false,
        minimize: false,
    };
    for v in u32_list(raw) {
        match xdg_toplevel::WmCapabilities::try_from(v) {
            Ok(xdg_toplevel::WmCapabilities::Maximize) => c.maximize = true,
            Ok(xdg_toplevel::WmCapabilities::Minimize) => c.minimize = true,
            _ => {}
        }
    }
    c
}

fn u32_list(raw: &[u8]) -> impl Iterator<Item = u32> + '_ {
    raw.as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_ne_bytes(*b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|v| v.to_ne_bytes()).collect()
    }

    #[test]
    fn toplevel_states_are_decoded() {
        assert_eq!(
            parse_states(&raw(&[4, 1, 3])),
            TopState {
                maximized: true,
                fullscreen: false,
                activated: true,
                tiled: false
            }
        );
        // 全屏是 xdg_toplevel.state 的 2。
        assert!(parse_states(&raw(&[2])).fullscreen);
        assert_eq!(parse_states(&[]), TopState::default());
    }

    #[test]
    fn wm_capabilities_are_decoded_and_absence_means_unsupported() {
        let c = parse_caps(&raw(&[1, 2, 4]));
        assert!(c.maximize && c.minimize);
        let none = parse_caps(&[]);
        assert!(!none.maximize && !none.minimize, "收到空列表 = 都不支持");
        assert!(WmCaps::default().maximize, "没收到事件（v5 以下）按全支持");
    }
}
