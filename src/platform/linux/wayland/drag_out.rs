//! 拖出到外部程序：`wl_data_source` + `wl_data_device.start_drag`。X11 版见 `dnd_source`。
//!
//! # 嵌套循环
//!
//! 调用方经 `ctx.defer_blocking` 调用 `drag_files`，闭包在 `Wl::after_event` 里执行，那时
//! 整个 `Wl` 正被可变借用、主事件队列正在分发——与 X11 版同样的处境。办法也相同：拖动期间
//! 跑一个只管拖放的嵌套循环。这里借 wayland-client 的**多队列**：拖动用到的协议对象（source、
//! 拖动图像表面、临时的第二个数据设备）都建在一个专用队列上，嵌套循环只分发这个队列；读
//! 连接时顺带读进来的其它事件按对象归属落进主队列，原样留着，等拖动结束、主循环回到
//! `dispatch_pending` 时照常处理（主循环在 `prepare_read` 失败时不睡，见 `run_loop`）。
//! 代价同 X11：拖动期间本程序的窗口不重绘。
//!
//! 拖动一开始合成器就把指针焦点收走（`wl_pointer.leave`），这个 leave 在主队列里排着：拖动
//! 结束后照常处理，按住的按钮随之按「捕获被抢」收尾，上层不会一直停在按下态。
//!
//! # 拖回本程序自己的窗口
//!
//! 落点是本程序的窗口时，接收方的 `wl_data_device` 事件在主队列里，拖动期间没人处理——
//! 不另想办法的话我们自己永远不 `accept`，放下即取消。所以拖动期间在专用队列上**再开一个**
//! 数据设备：合成器把拖放事件发给本客户端的数据设备，我们在嵌套循环里就能看到「进了哪个
//! 表面、落在哪」，自己 `accept`、放下时排一个 [`LocalDrop`] 交给主循环（不经管道读数据），
//! 与 X11 版「本窗口也算接收方」一致。合成器若把同一次拖放也发给主数据设备，那份 offer 带着
//! 本进程的标记 MIME（[`is_own_drag`]），拖入那一侧认出来就不理。
//!
//! # 动作
//!
//! `allow_move` 时 source 声明「复制 / 移动」两种，由合成器按修饰键（GNOME / KDE：Shift 移动）
//! 与接收方协商，最终动作经 `action` 事件告诉我们；否则只声明复制。
//!
//! # 结果
//!
//! `dnd_finished` = 接收方收完了，按最后一次 `action` 给结果；`cancelled` = 没落到接受的地方、
//! 按了 Esc、或接收方没收成。松手后（`dnd_drop_performed`）最多等 [`FINISH_TIMEOUT`]。

use std::cell::RefCell;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use wayland_client::backend::WaylandError;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle, WEnum};

use crate::platform::DragEffect;

/// 松手后等 `dnd_finished` / `cancelled` 的上限，从最后一次收到事件起算（接收方来要数据、
/// 我们同步跑 `before_drop` 都会重新计时），只防对方一去不回。与 X11 版相同。
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);

/// `start_drag` 之后多久内要见到合成器的回应（source 的任何事件，或专用数据设备的
/// `enter`）。合成器不认这次拖动（按下的 serial 已过期——闭包跑起来前左键可能已经松开，
/// 那个松开还在主队列里没分发）时可能什么都不发，没有这道上限，嵌套循环会永远等下去。
/// 真开始的拖动立刻就有回应（指针正在本窗口上，`enter` 马上到），之后按住多久都不受它限制。
const START_TIMEOUT: Duration = Duration::from_secs(2);

/// 应答 `send` 时对方多久不读就放弃。uri-list 很短，正常一次写完。
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

const URI_LIST: &str = "text/uri-list";

/// 标记 MIME 前缀，完整形如 `application/x-windui-drag;token=1f3a…`。token 与剪贴板标记同源
/// （进程启动时的随机值）。
const MARKER: &str = "application/x-windui-drag;token=";

/// 拖动图像相对指针的偏移（逻辑像素）：放在右下方、不挡光标，与 X11 版一致。
const ICON_OFFSET: i32 = 12;

/// 拖出要用到的全局对象，Wayland 后端启动时登记。
struct Ctx {
    conn: Connection,
    manager: wl_data_device_manager::WlDataDeviceManager,
    seat: wl_seat::WlSeat,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    token: u64,
}

/// 最近一次左键按下：`start_drag` 要带这次按下的 serial 与所在表面（隐式抓取的凭证）。
#[derive(Clone)]
struct Press {
    serial: u32,
    surface: wl_surface::WlSurface,
    scale: f64,
}

/// 本程序的一个窗口作为拖放落点的情况，事件循环在运行 `defer_blocking` 闭包前登记
/// （拖动期间主循环不转，模态 / 标题栏都不会变）。
pub(super) struct LocalTarget {
    pub surface: wl_surface::WlSurface,
    pub key: u32,
    /// 客户端标题栏高度（逻辑像素），落在它上面不收。
    pub bar: i32,
    /// 被模态子窗挡着。
    pub blocked: bool,
}

/// 放在了本程序自己的窗口上，交给主循环。
pub(super) struct LocalDrop {
    pub key: u32,
    /// 表面坐标（逻辑，带小数）。
    pub pos: (f64, f64),
    pub paths: Vec<PathBuf>,
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    static PRESS: RefCell<Option<Press>> = const { RefCell::new(None) };
    static TARGETS: RefCell<Vec<LocalTarget>> = const { RefCell::new(Vec::new()) };
    static LOCAL_DROPS: RefCell<Vec<LocalDrop>> = const { RefCell::new(Vec::new()) };
}

/// 事件循环启动时调用。缺数据设备管理器或 seat（`None`）就不登记，拖出返回 `None`。
pub(super) fn init(
    conn: &Connection,
    manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    seat: Option<&wl_seat::WlSeat>,
    compositor: &wl_compositor::WlCompositor,
    shm: &wl_shm::WlShm,
    token: u64,
) {
    let (Some(manager), Some(seat)) = (manager, seat) else {
        return;
    };
    CTX.with(|c| {
        *c.borrow_mut() = Some(Ctx {
            conn: conn.clone(),
            manager,
            seat: seat.clone(),
            compositor: compositor.clone(),
            shm: shm.clone(),
            token,
        })
    });
}

pub(super) fn shutdown() {
    CTX.with(|c| *c.borrow_mut() = None);
    PRESS.with(|p| *p.borrow_mut() = None);
    TARGETS.with(|t| t.borrow_mut().clear());
    LOCAL_DROPS.with(|d| d.borrow_mut().clear());
}

/// 本线程上跑着原生 Wayland 后端（拖出归这里管，不回落 X11）。
pub(in super::super) fn active() -> bool {
    CTX.with(|c| c.borrow().is_some())
}

/// 左键在 `surface` 上按下。
pub(super) fn note_press(serial: u32, surface: &wl_surface::WlSurface, scale: f64) {
    PRESS.with(|p| {
        *p.borrow_mut() = Some(Press {
            serial,
            surface: surface.clone(),
            scale,
        })
    });
}

/// 左键松开或指针离开：之后不能再发起拖动（serial 已不对应一次进行中的按下）。
pub(super) fn note_release() {
    PRESS.with(|p| *p.borrow_mut() = None);
}

pub(super) fn set_targets(targets: Vec<LocalTarget>) {
    TARGETS.with(|t| *t.borrow_mut() = targets);
}

pub(super) fn take_local_drops() -> Vec<LocalDrop> {
    LOCAL_DROPS.with(|d| std::mem::take(&mut *d.borrow_mut()))
}

pub(super) fn has_local_drops() -> bool {
    LOCAL_DROPS.with(|d| !d.borrow().is_empty())
}

/// 这个 offer 是本进程正在进行的拖出（拖入那一侧据此不理，见模块文档）。
pub(super) fn is_own_drag(mimes: &[String]) -> bool {
    let Some(token) = CTX.with(|c| c.borrow().as_ref().map(|c| c.token)) else {
        return false;
    };
    let mine = marker(token);
    mimes.contains(&mine)
}

fn marker(token: u64) -> String {
    format!("{MARKER}{token:x}")
}

/// 见 win32 `drag_files_with`。`before_drop` 在接收方第一次来要 `text/uri-list` 时调用
/// （同 X11 版）；放回本程序窗口时在放下那一刻调用。
pub(in super::super) fn drag_files_with(
    paths: &[impl AsRef<Path>],
    allow_move: bool,
    before_drop: Option<Box<dyn FnOnce() -> bool>>,
) -> DragEffect {
    let Some(press) = PRESS.with(|p| p.borrow().clone()) else {
        log::warn!("drag_files 须在左键按着时（按下或拖动的事件里）经 ctx.defer_blocking 调用");
        return DragEffect::None;
    };
    let uris = super::super::dnd::uri_list(paths);
    if uris.is_empty() {
        return DragEffect::None;
    }
    let paths: Vec<PathBuf> = paths.iter().map(|p| p.as_ref().to_path_buf()).collect();
    CTX.with(|c| {
        let c = c.borrow();
        let Some(ctx) = c.as_ref() else {
            return DragEffect::None;
        };
        if ctx.manager.version() < 3 {
            log::warn!("drag_files: 合成器的 wl_data_device_manager 低于 v3，不支持拖出");
            return DragEffect::None;
        }
        let effect = run(ctx, &press, uris, paths, allow_move, before_drop);
        // 这次按下已经用掉了：拖动吞掉了松开，留着的话下一次（键盘触发等）会拿过期的
        // serial 再发起一次。
        note_release();
        effect
    })
}

/// 专用队列的分发状态。
struct Drag {
    uris: Vec<u8>,
    paths: Vec<PathBuf>,
    before_drop: Option<Box<dyn FnOnce() -> bool>>,
    /// `before_drop` 的结果，`None` = 还没问过。
    verdict: Option<bool>,
    marker: String,
    /// 合成器最后告诉 source 的动作。
    action: DndAction,
    /// 接收方已松手（`dnd_drop_performed`）。
    dropped: bool,
    /// 结束了：`dnd_finished`（true）或 `cancelled`（false）。
    ended: Option<bool>,
    /// 指针此刻所在的本程序窗口（专用数据设备看到的）。
    hover: Option<Hover>,
    /// 放回了本程序窗口，`finish` 过了：结果按复制算（同 X11 版）。
    local_done: bool,
    /// 最近一次收到事件的时刻（松手后的超时从它算起）。
    last_event: Instant,
    /// 合成器回应过这次拖动（见 [`START_TIMEOUT`]）。
    started: bool,
}

struct Hover {
    offer: wl_data_offer::WlDataOffer,
    serial: u32,
    pos: (f64, f64),
    /// 落点窗口（`None` = 不认识的表面，不收）。
    target: Option<(u32, i32, bool)>,
    accepted: bool,
}

/// 拖动图像：表面 + 缓冲，拖动结束后销毁。
struct Icon {
    surface: wl_surface::WlSurface,
    buffer: wl_buffer::WlBuffer,
    /// 缓冲的 memfd 要活到合成器读完（拖动结束）。
    _file: File,
    scale: i32,
}

fn run(
    ctx: &Ctx,
    press: &Press,
    uris: Vec<u8>,
    paths: Vec<PathBuf>,
    allow_move: bool,
    before_drop: Option<Box<dyn FnOnce() -> bool>>,
) -> DragEffect {
    let mut queue = ctx.conn.new_event_queue::<Drag>();
    let qh = queue.handle();
    let mut st = Drag {
        uris,
        paths,
        before_drop,
        verdict: None,
        marker: marker(ctx.token),
        action: DndAction::empty(),
        dropped: false,
        ended: None,
        hover: None,
        local_done: false,
        last_event: Instant::now(),
        started: false,
    };
    let source = ctx.manager.create_data_source(&qh, ());
    source.offer(URI_LIST.to_string());
    source.offer(st.marker.clone());
    source.set_actions(offered_actions(allow_move));
    let device = ctx.manager.get_data_device(&ctx.seat, &qh, ());
    let icon = create_icon(ctx, &qh, &st.paths, press.scale);
    device.start_drag(
        Some(&source),
        &press.surface,
        icon.as_ref().map(|i| &i.surface),
        press.serial,
    );
    if let Some(i) = &icon {
        i.surface.set_buffer_scale(i.scale);
        if i.surface.version() >= 5 {
            i.surface.offset(ICON_OFFSET, ICON_OFFSET);
            i.surface.attach(Some(&i.buffer), 0, 0);
        } else {
            i.surface.attach(Some(&i.buffer), ICON_OFFSET, ICON_OFFSET);
        }
        i.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        i.surface.commit();
    }
    // 回应的计时从请求发出算起（出拖动图像的耗时不算）。
    st.last_event = Instant::now();

    let effect = loop {
        if let Err(e) = queue.dispatch_pending(&mut st) {
            log::error!("drag_files: 事件分发失败：{e}");
            break DragEffect::None;
        }
        if let Some(finished) = st.ended {
            break outcome(finished, st.verdict, st.local_done, st.action);
        }
        let wait = if !st.started {
            let left = START_TIMEOUT.saturating_sub(st.last_event.elapsed());
            if left.is_zero() {
                log::warn!("drag_files: 合成器没有回应 start_drag（左键可能已经松开），不发起拖动");
                break DragEffect::None;
            }
            Some(left)
        } else if st.dropped {
            let left = FINISH_TIMEOUT.saturating_sub(st.last_event.elapsed());
            if left.is_zero() {
                log::warn!("drag_files: 接收方松手后一直没有收尾，按取消处理");
                break DragEffect::None;
            }
            Some(left)
        } else {
            None
        };
        if let Err(e) = queue.flush() {
            if !matches!(&e, WaylandError::Io(io) if io.kind() == ErrorKind::WouldBlock) {
                log::error!("drag_files: Wayland 连接断开：{e}");
                break DragEffect::None;
            }
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        super::super::sys::wait_readable(&[guard.connection_fd().as_raw_fd()], wait);
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => {
                log::error!("drag_files: Wayland 连接断开：{e}");
                break DragEffect::None;
            }
        }
    };

    if let Some(h) = st.hover.take() {
        h.offer.destroy();
    }
    source.destroy();
    if device.version() >= 2 {
        device.release();
    }
    if let Some(i) = icon {
        i.surface.destroy();
        i.buffer.destroy();
    }
    let _ = queue.flush();
    effect
}

/// source 声明的动作。
fn offered_actions(allow_move: bool) -> DndAction {
    if allow_move {
        DndAction::Copy | DndAction::Move
    } else {
        DndAction::Copy
    }
}

/// 拖动的结果。`finished`：收到了 `dnd_finished`（否则是 `cancelled`）。
fn outcome(finished: bool, verdict: Option<bool>, local: bool, action: DndAction) -> DragEffect {
    if !finished || verdict == Some(false) {
        return DragEffect::None;
    }
    if local {
        return DragEffect::Copy;
    }
    // 复制、`ask` 选完之后的值、收完了却没报动作的：都按复制算，同 X11 版对未知动作的处理。
    if action.contains(DndAction::Move) {
        DragEffect::Move
    } else {
        DragEffect::Copy
    }
}

/// 本程序窗口作为落点时收不收：认识的表面、没被模态挡着、不在客户端标题栏上。
fn local_accepts(target: Option<(u32, i32, bool)>, y: f64) -> bool {
    target.is_some_and(|(_, bar, blocked)| !blocked && y >= f64::from(bar))
}

impl Drag {
    /// 首次来要路径时调 `before_drop`，之后沿用结果。
    fn files_ready(&mut self) -> bool {
        if let Some(v) = self.verdict {
            return v;
        }
        self.verdict = Some(false);
        let ok = self.before_drop.take().is_none_or(|f| f());
        self.verdict = Some(ok);
        // `before_drop` 可能弹框很久，不算在对方的超时里。
        self.last_event = Instant::now();
        ok
    }

    /// 告诉合成器收不收（`force`：`enter` 时无论如何都表一次态）。
    fn set_hover_accept(&mut self, force: bool) {
        let Some(h) = self.hover.as_mut() else { return };
        let accept = local_accepts(h.target, h.pos.1);
        if !force && accept == h.accepted {
            return;
        }
        h.accepted = accept;
        if accept {
            h.offer.accept(h.serial, Some(URI_LIST.to_string()));
            h.offer.set_actions(DndAction::Copy, DndAction::Copy);
        } else {
            h.offer.accept(h.serial, None);
            h.offer.set_actions(DndAction::empty(), DndAction::empty());
        }
    }

    fn local_drop(&mut self) {
        let Some(h) = self.hover.take() else { return };
        let action = h
            .offer
            .data::<OfferData>()
            .map_or(0, |d| d.action.load(Ordering::Relaxed));
        let ready = h.accepted && action != 0 && self.files_ready();
        if let (true, Some((key, _, _))) = (ready, h.target) {
            LOCAL_DROPS.with(|d| {
                d.borrow_mut().push(LocalDrop {
                    key,
                    pos: h.pos,
                    paths: self.paths.clone(),
                })
            });
            // 合成器随之给 source 发 `dnd_finished`，嵌套循环据此结束。
            h.offer.finish();
            self.local_done = true;
        }
        // 不 finish 直接销毁：source 收到 `cancelled`。
        h.offer.destroy();
    }
}

/// 把 uri-list 写给接收方。fd 是管道写端；对方不读时不无限等。
fn write_all(fd: OwnedFd, data: &[u8]) {
    let mut file = File::from(fd);
    if super::super::sys::set_nonblocking(&file).is_err() {
        let _ = file.write_all(data);
        return;
    }
    let deadline = Instant::now() + SEND_TIMEOUT;
    let mut written = 0;
    while written < data.len() {
        match file.write(&data[written..]) {
            Ok(0) => return,
            Ok(n) => written += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    log::warn!("drag_files: 接收方没读完 uri-list，放弃");
                    return;
                }
                super::super::sys::wait_io(&[], &[file.as_raw_fd()], Some(left));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// 出拖动图像。缩放取按下所在窗口的、向上取整：拖动图像表面只走整数 `buffer_scale`
/// （它不归任何窗口，分数缩放协议要单独为它建对象，不值当），分数缩放下合成器缩小一点，
/// 不发糊。出图或建缓冲失败就不要图像，拖动照常。
fn create_icon(ctx: &Ctx, qh: &QueueHandle<Drag>, paths: &[PathBuf], scale: f64) -> Option<Icon> {
    let n = (scale.ceil() as i32).max(1);
    let img: Pixmap = super::super::drag_image::render(paths, n as f32, true)?;
    let (w, h) = (img.width() as i32, img.height() as i32);
    let stride = w * 4;
    let size = stride.checked_mul(h)?;
    let file = super::super::sys::memfd(c"windui-drag", size as u64).ok()?;
    let mut buf = Vec::with_capacity(size as usize);
    super::super::host::rgba_to_bgra(img.data(), &mut buf);
    file.write_all_at(&buf, 0).ok()?;
    let pool = ctx.shm.create_pool(file.as_fd(), size, qh, ());
    let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    let surface = ctx.compositor.create_surface(qh, ());
    Some(Icon {
        surface,
        buffer,
        _file: file,
        scale: n,
    })
}

// ── 专用队列上的协议事件 ──────────────────────────────────────────────────

/// 专用数据设备上的 offer 的 user data。
#[derive(Default)]
struct OfferData {
    action: AtomicU32,
    mimes: Mutex<Vec<String>>,
}

impl Dispatch<wl_data_source::WlDataSource, ()> for Drag {
    fn event(
        st: &mut Self,
        _: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        st.last_event = Instant::now();
        st.started = true;
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                if mime_type == URI_LIST && st.files_ready() {
                    let data = std::mem::take(&mut st.uris);
                    write_all(fd, &data);
                    st.uris = data;
                }
                // 其它 MIME（我们的标记）与 `before_drop` 否决的：什么都不写，关掉 fd。
            }
            wl_data_source::Event::Action {
                dnd_action: WEnum::Value(a),
            } => st.action = a,
            wl_data_source::Event::DndDropPerformed => st.dropped = true,
            // 先到的结局为准：mutter 在 `dnd_finished` 之后还会再补一个 `cancelled`，两者常在
            // 同一批里分发，后者不能把成功盖掉。
            wl_data_source::Event::DndFinished => {
                st.ended.get_or_insert(true);
            }
            wl_data_source::Event::Cancelled => {
                st.ended.get_or_insert(false);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for Drag {
    fn event(
        st: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        st.last_event = Instant::now();
        match event {
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                st.started = true;
                if let Some(old) = st.hover.take() {
                    old.offer.destroy();
                }
                let Some(offer) = id else { return };
                // 只收自己这次拖动（同一时刻一个 seat 上只有一次拖放，这里只是稳妥）。
                let ours = offer
                    .data::<OfferData>()
                    .and_then(|d| d.mimes.lock().ok().map(|m| m.contains(&st.marker)))
                    .unwrap_or(false);
                let target = if ours {
                    TARGETS.with(|t| {
                        t.borrow()
                            .iter()
                            .find(|t| t.surface == surface)
                            .map(|t| (t.key, t.bar, t.blocked))
                    })
                } else {
                    None
                };
                st.hover = Some(Hover {
                    offer,
                    serial,
                    pos: (x, y),
                    target,
                    accepted: false,
                });
                st.set_hover_accept(true);
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if let Some(h) = st.hover.as_mut() {
                    h.pos = (x, y);
                }
                st.set_hover_accept(false);
            }
            wl_data_device::Event::Leave => {
                if let Some(h) = st.hover.take() {
                    h.offer.destroy();
                }
            }
            wl_data_device::Event::Drop => st.local_drop(),
            // 这个设备一建好，合成器可能把当前剪贴板发过来：用不着。
            wl_data_device::Event::Selection { id: Some(o) } => o.destroy(),
            _ => {}
        }
    }

    event_created_child!(Drag, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, OfferData::default()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferData> for Drag {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        data: &OfferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => {
                if let Ok(mut m) = data.mimes.lock() {
                    m.push(mime_type);
                }
            }
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(a),
            } => data.action.store(a.bits(), Ordering::Relaxed),
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Drag {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for Drag {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for Drag {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_follows_the_final_action() {
        let ok = Some(true);
        assert_eq!(outcome(true, ok, false, DndAction::Move), DragEffect::Move);
        assert_eq!(outcome(true, ok, false, DndAction::Copy), DragEffect::Copy);
        assert_eq!(outcome(true, None, false, DndAction::Ask), DragEffect::Copy);
        assert_eq!(outcome(false, ok, false, DndAction::Copy), DragEffect::None);
    }

    #[test]
    fn vetoed_drag_is_none_even_if_finished() {
        let a = DndAction::Copy;
        assert_eq!(outcome(true, Some(false), false, a), DragEffect::None);
        assert_eq!(outcome(true, Some(false), true, a), DragEffect::None);
    }

    #[test]
    fn local_drop_counts_as_copy() {
        let a = DndAction::empty();
        assert_eq!(outcome(true, Some(true), true, a), DragEffect::Copy);
    }

    #[test]
    fn move_is_offered_only_when_allowed() {
        assert_eq!(offered_actions(false), DndAction::Copy);
        assert!(offered_actions(true).contains(DndAction::Move));
    }

    #[test]
    fn local_target_refuses_titlebar_modal_and_unknown_surfaces() {
        assert!(local_accepts(Some((1, 30, false)), 30.0));
        assert!(!local_accepts(Some((1, 30, false)), 29.5));
        assert!(!local_accepts(Some((1, 0, true)), 100.0));
        assert!(!local_accepts(None, 100.0));
    }
}
