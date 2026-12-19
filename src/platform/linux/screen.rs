//! 显示器枚举与窗口外框查询（`event::monitors` / `event::window_rect` 的 Linux 落地）。
//!
//! X11 后端运行时把连接登记到本线程（[`install`]），查询在同一条连接上同步往返——不另开
//! 连接，也不必在事件路径上维护一份位置快照。单线程、回复按序列号配对，往返期间到达的事件
//! 由 x11rb 排队，事件循环随后照常取到。坐标即 X 根窗口坐标：物理像素，原点在虚拟桌面左上。
//!
//! Wayland 后端不同：协议没有「同步问一句」的通道，输出信息（`wl_output` + `xdg-output`）
//! 是事件推送的，所以由后端在输出变化时算好整张列表交来（[`set_wayland_monitors`]），
//! `monitors()` 读这份快照。坐标是合成器的**逻辑坐标**（不是物理像素）。协议既不暴露窗口
//! 位置也不暴露面板占用的区域，故 `window_rect` 恒为 `None`、工作区等于整屏。

use std::cell::RefCell;
use std::rc::Rc;

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

use crate::event::{Monitor, WindowTarget};
use crate::geometry::Rect;

struct Handle {
    conn: Rc<RustConnection>,
    root: Window,
    main: Window,
    scale: f32,
}

thread_local! {
    static HANDLE: RefCell<Option<Handle>> = const { RefCell::new(None) };
    /// 原生 Wayland 后端运行中：此时不临时连 X（会连到 XWayland，给出的坐标对 Wayland
    /// 窗口毫无意义），`monitors()` 按文档返回空列表。
    static WAYLAND_RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Wayland 后端按输出事件维护的显示器列表。
    static WL_MONITORS: RefCell<Vec<Monitor>> = const { RefCell::new(Vec::new()) };
}

/// 一块 Wayland 输出收到的几何信息（事件逐项到达，缺的项为 `None`）。
#[cfg(feature = "wayland")]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct OutputGeometry {
    /// `xdg_output.logical_position`；没有 xdg-output 时退回 `wl_output.geometry` 的 x、y。
    pub pos: Option<(i32, i32)>,
    /// `xdg_output.logical_size`（逻辑像素，已按缩放与旋转折算）。
    pub logical_size: Option<(i32, i32)>,
    /// 当前模式的物理像素（`wl_output.mode` 带 current 标志的那条，旋转前）。
    pub mode: Option<(i32, i32)>,
    /// `wl_output.scale`（整数）。
    pub int_scale: i32,
}

/// 由一块输出的几何信息得出 [`Monitor`]。信息不足以确定位置与大小时返回 `None`
/// （刚绑上、事件还没到）。
///
/// 大小优先取 xdg-output 的逻辑尺寸；缩放 = 模式像素 / 逻辑像素，能反映分数缩放
/// （`wl_output.scale` 只有整数）。取两边较长的一条相除，旋转 90° 的输出才不会算反。
#[cfg(feature = "wayland")]
pub(super) fn monitor_from_output(g: &OutputGeometry, primary: bool) -> Option<Monitor> {
    let (x, y) = g.pos?;
    let int = g.int_scale.max(1);
    let (w, h) = match (g.logical_size, g.mode) {
        (Some(l), _) => l,
        // 没有 xdg-output：模式是物理像素，按整数缩放折回逻辑像素；旋转看不出来，不处理。
        (None, Some((mw, mh))) => (mw / int, mh / int),
        (None, None) => return None,
    };
    if w <= 0 || h <= 0 {
        return None;
    }
    let scale = match (g.logical_size, g.mode) {
        (Some((lw, lh)), Some((mw, mh))) => {
            let l = lw.max(lh) as f32;
            if l > 0.0 {
                (mw.max(mh) as f32 / l).max(0.01)
            } else {
                int as f32
            }
        }
        _ => int as f32,
    };
    let bounds = Rect::new(x, y, w, h);
    Some(Monitor {
        bounds,
        work_area: bounds,
        scale,
        primary,
    })
}

/// Wayland 后端在输出增删或信息更新后交来整张列表。
#[cfg(feature = "wayland")]
pub(super) fn set_wayland_monitors(list: Vec<Monitor>) {
    WL_MONITORS.with(|m| *m.borrow_mut() = list);
}

/// Wayland 后端运行期间的标记，drop 即清（连同显示器快照）。
#[cfg(feature = "wayland")]
pub(super) struct WaylandRunning;

#[cfg(feature = "wayland")]
impl WaylandRunning {
    pub(super) fn enter() -> Self {
        WAYLAND_RUNNING.with(|w| w.set(true));
        Self
    }
}

#[cfg(feature = "wayland")]
impl Drop for WaylandRunning {
    fn drop(&mut self) {
        WAYLAND_RUNNING.with(|w| w.set(false));
        WL_MONITORS.with(|m| m.borrow_mut().clear());
    }
}

/// X11 后端运行期间的登记凭据：drop 即注销（后端退出、出错返回都会清掉，不留悬空连接）。
pub(super) struct Installed;

impl Drop for Installed {
    fn drop(&mut self) {
        HANDLE.with(|h| h.borrow_mut().take());
    }
}

/// X11 后端启动时登记连接。`main` 为 0 表示还没有主窗（常驻模式或稍后由 [`set_main`] 补）。
pub(super) fn install(conn: Rc<RustConnection>, root: Window, scale: f32) -> Installed {
    HANDLE.with(|h| {
        *h.borrow_mut() = Some(Handle {
            conn,
            root,
            main: 0,
            scale,
        })
    });
    Installed
}

/// 登记主窗 id（`WindowTarget::Main` 的落点）。
pub(super) fn set_main(main: Window) {
    HANDLE.with(|h| {
        if let Some(h) = h.borrow_mut().as_mut() {
            h.main = main;
        }
    });
}

/// 窗口外框 = 客户区按 `_NET_FRAME_EXTENTS`（左、右、上、下）向外扩。
fn outer_frame(client: Rect, extents: [u32; 4]) -> Rect {
    let [l, r, t, b] = extents.map(|v| v as i32);
    Rect::new(
        client.x - l,
        client.y - t,
        client.w + l + r,
        client.h + t + b,
    )
}

/// 单块屏的工作区：`_NET_WORKAREA` 是整个桌面的一份矩形（各屏的面板 / 停靠栏已扣掉），
/// 与这块屏求交即得。没有工作区或交集为空时退回整屏。
fn monitor_work_area(bounds: Rect, workarea: Option<Rect>) -> Rect {
    workarea
        .map(|wa| bounds.intersect(&wa))
        .filter(|r| !r.is_empty())
        .unwrap_or(bounds)
}

fn atom(conn: &RustConnection, name: &str) -> Option<u32> {
    let a = conn
        .intern_atom(true, name.as_bytes())
        .ok()?
        .reply()
        .ok()?
        .atom;
    (a != 0).then_some(a)
}

fn cardinals(conn: &RustConnection, win: Window, prop: u32, len: u32) -> Option<Vec<u32>> {
    let reply = conn
        .get_property(false, win, prop, AtomEnum::CARDINAL, 0, len)
        .ok()?
        .reply()
        .ok()?;
    let v: Vec<u32> = reply.value32()?.collect();
    Some(v)
}

/// 当前虚拟桌面的 `_NET_WORKAREA`。有的 WM 只写一份（不分桌面），当前桌面号超出条目数时
/// 退回第 0 项。
fn workarea(conn: &RustConnection, root: Window) -> Option<Rect> {
    let desktop = atom(conn, "_NET_CURRENT_DESKTOP")
        .and_then(|a| cardinals(conn, root, a, 1))
        .and_then(|v| v.first().copied())
        .unwrap_or(0) as usize;
    let wa = cardinals(
        conn,
        root,
        atom(conn, "_NET_WORKAREA")?,
        4 * (desktop as u32 + 1),
    )?;
    pick_workarea(&wa, desktop)
}

fn pick_workarea(wa: &[u32], desktop: usize) -> Option<Rect> {
    let v = wa
        .get(desktop * 4..desktop * 4 + 4)
        .or_else(|| wa.get(0..4))?;
    Some(Rect::new(
        v[0] as i32,
        v[1] as i32,
        v[2] as i32,
        v[3] as i32,
    ))
}

/// 见 [`crate::event::monitors`]。X11 后端运行中走它的连接；还没 `run`（构造 `App` 时按屏幕
/// 算初始位置是最自然的用法）就临时连一次 X 服务器现查，用完即断。
pub(crate) fn monitors() -> Vec<Monitor> {
    let from_backend = HANDLE.with(|h| {
        h.borrow()
            .as_ref()
            .map(|h| query_monitors(&h.conn, h.root, h.scale))
    });
    if let Some(list) = from_backend {
        return list;
    }
    if WAYLAND_RUNNING.with(|w| w.get()) {
        return WL_MONITORS.with(|m| m.borrow().clone());
    }
    let Ok((conn, screen)) = x11rb::connect(None) else {
        return Vec::new();
    };
    let Some(root) = conn.setup().roots.get(screen).map(|s| s.root) else {
        return Vec::new();
    };
    let scale = super::x11::probe_scale(&conn, root);
    query_monitors(&conn, root, scale)
}

/// RandR 1.5 的 `GetMonitors`；服务器不支持时退回根窗口整块当一块屏。
///
/// 工作区是近似：`_NET_WORKAREA` 是整个桌面的一份矩形，与各屏求交。面板只在**较矮**那块屏
/// 上时（包围盒高度由较高那块决定）扣不掉它——EWMH 没有逐屏工作区的标准属性。
fn query_monitors(conn: &RustConnection, root: Window, scale: f32) -> Vec<Monitor> {
    let wa = workarea(conn, root);
    let mut list: Vec<(Rect, bool)> = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| {
            r.monitors
                .iter()
                .map(|m| {
                    let b = Rect::new(m.x as i32, m.y as i32, m.width as i32, m.height as i32);
                    (b, m.primary)
                })
                .collect()
        })
        .unwrap_or_default();
    if list.is_empty() {
        if let Some(g) = conn.get_geometry(root).ok().and_then(|c| c.reply().ok()) {
            list.push((Rect::new(0, 0, g.width as i32, g.height as i32), true));
        }
    }
    // 没有任何一块标成主屏（RandR 未设 primary 很常见）：第一块当主屏。
    if !list.iter().any(|(_, p)| *p) {
        if let Some(first) = list.first_mut() {
            first.1 = true;
        }
    }
    list.into_iter()
        .map(|(bounds, primary)| Monitor {
            bounds,
            work_area: monitor_work_area(bounds, wa),
            scale,
            primary,
        })
        .collect()
}

/// 见 [`crate::event::window_rect`]。客户区左上换算到根窗口坐标，再按 WM 报的边框扩成外框。
pub(crate) fn window_rect(target: &WindowTarget) -> Option<Rect> {
    let id = match target {
        WindowTarget::Main => HANDLE.with(|h| h.borrow().as_ref().map(|h| h.main))?,
        WindowTarget::Single(key) => super::single_native_id(key)?,
    };
    if id == 0 {
        return None;
    }
    HANDLE.with(|h| {
        let h = h.borrow();
        let h = h.as_ref()?;
        let conn = &*h.conn;
        let geo = conn.get_geometry(id).ok()?.reply().ok()?;
        let pos = conn
            .translate_coordinates(id, h.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let client = Rect::new(
            pos.dst_x as i32,
            pos.dst_y as i32,
            geo.width as i32,
            geo.height as i32,
        );
        let extents = atom(conn, "_NET_FRAME_EXTENTS")
            .and_then(|a| cardinals(conn, id, a, 4))
            .and_then(|v| <[u32; 4]>::try_from(v).ok())
            .unwrap_or([0; 4]);
        let _ = conn.flush();
        Some(outer_frame(client, extents))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outer_frame_expands_by_wm_extents() {
        // 左右各 2、标题栏 28、底 2。
        let r = outer_frame(Rect::new(100, 130, 300, 200), [2, 2, 28, 2]);
        assert_eq!(r, Rect::new(98, 102, 304, 230));
    }

    #[test]
    fn outer_frame_without_decorations_is_client() {
        let c = Rect::new(5, 6, 7, 8);
        assert_eq!(outer_frame(c, [0; 4]), c);
    }

    #[test]
    fn work_area_is_intersection_with_desktop_workarea() {
        // 两块屏并排，面板在左屏底部 40 像素：工作区包围盒扣掉的是左屏那一条。
        let left = Rect::new(0, 0, 1920, 1080);
        let right = Rect::new(1920, 0, 1280, 1024);
        let wa = Some(Rect::new(0, 0, 3200, 1040));
        assert_eq!(monitor_work_area(left, wa), Rect::new(0, 0, 1920, 1040));
        assert_eq!(
            monitor_work_area(right, wa),
            Rect::new(1920, 0, 1280, 1024).intersect(&Rect::new(0, 0, 3200, 1040))
        );
    }

    #[test]
    fn workarea_picks_current_desktop_or_falls_back_to_first() {
        let wa = [0, 0, 100, 90, 0, 0, 100, 80];
        assert_eq!(pick_workarea(&wa, 1), Some(Rect::new(0, 0, 100, 80)));
        // WM 只写了一份：当前是第 3 个桌面也用第 0 项。
        assert_eq!(pick_workarea(&wa[..4], 3), Some(Rect::new(0, 0, 100, 90)));
        assert_eq!(pick_workarea(&[], 0), None);
    }

    #[test]
    fn work_area_falls_back_to_bounds() {
        let b = Rect::new(1920, 0, 1280, 1024);
        assert_eq!(monitor_work_area(b, None), b);
        // 工作区与这块屏不相交（WM 只报了主屏）：退回整屏而不是给出空矩形。
        assert_eq!(monitor_work_area(b, Some(Rect::new(0, 0, 1920, 1040))), b);
    }

    #[cfg(feature = "wayland")]
    #[test]
    fn wayland_fractional_scale_comes_from_mode_over_logical() {
        // 3840×2160 物理、合成器按 1.5 缩放 → 逻辑 2560×1440。wl_output.scale 只会说 2。
        let g = OutputGeometry {
            pos: Some((1920, 0)),
            logical_size: Some((2560, 1440)),
            mode: Some((3840, 2160)),
            int_scale: 2,
        };
        let m = monitor_from_output(&g, false).unwrap();
        assert_eq!(m.bounds, Rect::new(1920, 0, 2560, 1440));
        assert_eq!(m.work_area, m.bounds);
        assert!((m.scale - 1.5).abs() < 1e-4);
        assert!(!m.primary);
    }

    #[cfg(feature = "wayland")]
    #[test]
    fn wayland_rotated_output_scale_is_not_inverted() {
        // 竖屏：模式 1920×1080 旋转 90°，逻辑 1080×1920，缩放仍是 1。
        let g = OutputGeometry {
            pos: Some((0, 0)),
            logical_size: Some((1080, 1920)),
            mode: Some((1920, 1080)),
            int_scale: 1,
        };
        let m = monitor_from_output(&g, true).unwrap();
        assert_eq!(m.bounds, Rect::new(0, 0, 1080, 1920));
        assert!((m.scale - 1.0).abs() < 1e-4);
    }

    #[cfg(feature = "wayland")]
    #[test]
    fn wayland_without_xdg_output_falls_back_to_mode_and_int_scale() {
        let g = OutputGeometry {
            pos: Some((0, 0)),
            logical_size: None,
            mode: Some((3840, 2160)),
            int_scale: 2,
        };
        let m = monitor_from_output(&g, true).unwrap();
        assert_eq!(m.bounds, Rect::new(0, 0, 1920, 1080));
        assert_eq!(m.scale, 2.0);
    }

    #[cfg(feature = "wayland")]
    #[test]
    fn wayland_output_without_position_or_size_is_skipped() {
        assert!(monitor_from_output(&OutputGeometry::default(), true).is_none());
        let only_pos = OutputGeometry {
            pos: Some((0, 0)),
            ..Default::default()
        };
        assert!(monitor_from_output(&only_pos, true).is_none());
    }

    #[cfg(feature = "wayland")]
    #[test]
    fn wayland_snapshot_is_what_monitors_returns() {
        let _running = WaylandRunning::enter();
        let b = Rect::new(0, 0, 100, 50);
        set_wayland_monitors(vec![Monitor {
            bounds: b,
            work_area: b,
            scale: 1.0,
            primary: true,
        }]);
        assert_eq!(monitors().len(), 1);
        drop(_running);
        // 后端退出即清，不把上一轮的屏幕留给下一次查询。
        assert!(WL_MONITORS.with(|m| m.borrow().is_empty()));
    }

    #[test]
    fn window_rect_without_x11_backend_is_none() {
        assert_eq!(window_rect(&WindowTarget::Main), None);
    }
}
