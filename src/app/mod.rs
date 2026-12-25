//! 应用入口与交互宿主。
//!
//! `App` 构建器组装窗口配置与控件树；`UiHost` 持有运行期交互状态
//! （树、文字引擎、hover/capture/focus）并实现 `AppHandler` 供平台驱动。
//!
//! 宿主自成一块的子职责各占一个子模块，`UiHost` 只保留把它们串起来的调度：
//!
//! | 子模块 | 职责 |
//! |---|---|
//! | [`menu`] | 上下文菜单浮层：级联面板、独立命中、滚动与键盘导航 |
//! | [`toast`] | 轻提示浮层：堆叠、淡入淡出、悬停冻结倒计时 |
//! | [`tooltip`] | 悬停提示浮层：延时、抑制、翻转定位 |
//! | [`fling`] | 触摸惯性滑动与平移残差 |
//! | [`focus`] | 焦点归属：Tab 顺序、焦点环、模态移交 |
//! | [`damage`] | 局部重绘仲裁 |

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::sync::{new_channel, Sender, WakerShared};

use crate::accessibility::{
    AccessibilityAction, AccessibilityActionResult, AccessibilityNodeId, AccessibilitySnapshot,
};
use crate::core::{DamageReq, DispatchResult, EventCtx, NodeId, Tree};
use crate::event::{
    CursorShape, Key, MouseButton, PointerEvent, PointerKind, WindowOp, WindowRequest,
};
use crate::geometry::{Color, Point, Rect, Size};
use crate::platform::{self, AppHandler, DialogRequest, NewWindow, Renderer, WindowConfig};
use crate::render::Paint;
use crate::text::{PlatformTextEngine, TextEngine};
use crate::theme::Theme;
use crate::ui::Element;

#[cfg(test)]
mod checkbox_motion_tests;
#[cfg(test)]
mod combo_tests;
mod damage;
mod fling;
#[cfg(test)]
mod fling_bind_tests;
mod focus;
mod hint;
#[cfg(test)]
mod hint_tests;
pub mod inspect;
#[cfg(test)]
mod key_damage_tests;
#[cfg(test)]
mod keyed_list_tests;
#[cfg(test)]
mod layout_anim_tests;
#[cfg(test)]
mod marks_tests;
mod menu;
#[cfg(test)]
mod modal_perf_tests;
#[cfg(test)]
mod pin_crash_tests;
#[cfg(test)]
mod presence_tests;
#[cfg(test)]
mod shared_state_tests;
#[cfg(test)]
mod smooth_wheel_tests;
#[cfg(test)]
mod switch_tests;
#[cfg(test)]
mod tab_scroll_tests;
mod toast;
mod tooltip;
#[cfg(test)]
mod work_budget_tests;

use damage::DamageState;
use fling::ScrollState;
use focus::{FocusSource, FocusState};
use menu::MenuHost;
use toast::ToastHost;
use tooltip::TooltipState;

thread_local! {
    /// 待执行的延迟闭包（[`defer_blocking`] 排入，平台在事件分发完全返回后取走执行）。
    static DEFERRED: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

/// 把一段包含阻塞式原生调用（文件对话框、`MessageBoxW` 等）的流程延迟到事件分发
/// **完全返回**之后执行——[`EventCtx::defer_blocking`](crate::core::EventCtx::defer_blocking)
/// 的无 `ctx` 版本。
///
/// 它当初存在是因为菜单项动作是无参 `Fn()`、拿不到 `ctx`；0.12.0 起
/// [`MenuItem::run`](crate::event::MenuItem::run) 的动作也收 `&mut EventCtx`，
/// 这个缺口没有了。
///
/// 闭包按排入顺序执行；同一轮排入多个会在同一次取走中依次跑完。
#[deprecated(
    since = "0.12.0",
    note = "改用 `ctx.defer_blocking(f)`：菜单项动作现在也收 `&mut EventCtx`（MenuItem::run 签名变更），自由函数版本存在的唯一理由——「有些回调拿不到 ctx」——已经消失。托盘菜单项另有 `TrayCtx`"
)]
pub fn defer_blocking(f: impl FnOnce() + 'static) {
    DEFERRED.with(|d| d.borrow_mut().push(Box::new(f)));
}

/// 取走全部延迟闭包（由已废弃的 [`defer_blocking`] 排入），打包成一个
/// [`DialogRequest::Custom`]（无待执行项时返回 None）。
///
/// 复用 `DialogRequest` 通道而不是另开一条平台回调：平台侧已经在"事件分发完全返回"
/// 这一时机轮询它，正是延迟闭包需要的时机，多开一条只会多一处要同步的时序约定。
///
/// 公开是给自定义 [`AppHandler`](crate::platform::AppHandler) 用的：覆盖了
/// `take_dialog_request` 就绕过了默认实现，得在自己的实现里回退到本函数，
/// 否则 [`defer_blocking`] 排入的闭包永远不会执行。
///
/// **常驻模式（[`App::run_resident`]）下这条队列没有落点**：唯一的消费点在
/// `apply_dialog_request(hwnd)`，那是窗口路径，零窗口时走不到，闭包会一直排着。
/// 请改用 [`EventCtx::defer_blocking`](crate::core::EventCtx::defer_blocking)——它经
/// `DispatchResult::dialog` 走应用级落地，零窗口下照常执行。
pub fn take_deferred() -> Option<DialogRequest> {
    let pending: Vec<Box<dyn FnOnce()>> = DEFERRED.with(|d| std::mem::take(&mut *d.borrow_mut()));
    if pending.is_empty() {
        return None;
    }
    Some(DialogRequest::Custom(Box::new(move || {
        for f in pending {
            f();
        }
    })))
}

/// 子窗口构建器：交给 [`EventCtx::open_window`](crate::core::EventCtx::open_window)。
///
/// 与 [`App`] 的构建器同形（`new(title, w, h)` 起手、链式配置、`content` 收尾），但只有
/// 对子窗有意义的那几项——托盘、全局热键、单实例、渲染后端都是**应用级**的，由主窗口
/// 那次 `App` 配置决定，子窗跟随（见 `AppHost`）。
///
/// ```no_run
/// # use windui::prelude::*;
/// Element::button("设置…").on_click(|ctx| {
///     ctx.open_window(
///         Window::new("设置", 560, 420)
///             .resizable(false)
///             .content(|| Element::col().padding(16).child(Element::label("设置项…"))),
///     );
/// });
/// ```
pub struct Window {
    req: WindowRequest,
}

impl Window {
    /// 新建子窗口配置。`width`/`height` 是**客户区**逻辑尺寸（同 [`App::new`]）。
    pub fn new(title: impl Into<String>, width: i32, height: i32) -> Self {
        Self {
            req: WindowRequest {
                title: title.into(),
                width,
                height,
                resizable: true,
                centered: false,
                owned: false,
                modal: false,
                frameless: false,
                system_menu: true,
                menu_trigger: Default::default(),
                min_width: 0,
                min_height: 0,
                max_width: 0,
                max_height: 0,
                aspect_ratio: None,
                bg: None,
                // 占位。取不走：`content` 是唯一产出 `WindowRequest` 的方法，
                // 没调它就拿不到能交给 `open_window` 的值——类型上已经封死。
                title_src: None,
                content: crate::event::WindowContent::new(|| NoContent),
                close_handler: None,
                activate_handler: None,
                resize_handler: None,
                intervals: Vec::new(),
                shortcut: None,
                single: None,
                icon: None,
                position: None,
                skip_taskbar: false,
                always_on_top: false,
                activate_on_show: true,
                window_outline: Default::default(),
                window_corner: Default::default(),
                escape_closes_window: true,
            },
        }
    }

    /// 窗口标题，收 [`TextContent`](crate::ui::TextContent)：能绑信号、也能是一条待翻译
    /// 消息（[`t!`](crate::t)），两种都随值变化自动重发给系统。与 [`App::title`] 同一套
    /// 拉取式机制，子窗各有自己的宿主，故各自跟随。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # let _ =
    /// Window::new("占位", 420, 320).title(t!("app.settings_title")).content(|| Element::col())
    /// # ;
    /// ```
    ///
    /// 与 [`Window::new`] 的第一个参数并存：那个是**建窗时**的标题（平台在窗口出现前就
    /// 要一个字符串），本修饰符是此后的来源。建窗那一刻也会用它算一次，故不会先闪一下
    /// 占位标题。
    ///
    /// **单例窗（[`Window::single`]）的既有窗口不受后续请求影响**——那是单例的既定语义
    /// （见该方法），与标题来源无关：已经开着的那个窗口照常按**它自己**那份来源跟随语言。
    pub fn title(mut self, title: impl Into<crate::ui::TextContent>) -> Self {
        let t = title.into();
        self.req.title = t.resolve().into_owned();
        self.req.title_src = Some(t);
        self
    }

    /// 把本窗口设为**单例**：同一个 `key` 同时只存在一个窗口。
    ///
    /// 已经开着同键窗口时，本次请求被丢弃，那个窗口被激活到前台（最小化的会还原）。
    /// Windows 上已有窗口设了 `activate_on_show(false)` 时，只显示，不抢前台焦点。
    /// 设置页、关于框这类"再点一次应该跳到已开的那个"的窗口用它。
    ///
    /// 判定在平台层做，不是应用层自己拿 `Signal` 记一个"开着没有"：
    /// - 只有平台能把已有窗口拉到前台。应用层挡住重复开窗后什么都不发生，看着像按钮坏了；
    /// - 键随窗口登记表自动清除，`ctx.request_close()`（绕过 `on_close_request`）关掉的
    ///   窗口也不会漏复位——自己记标记就会漏，然后那个窗口再也开不出来。
    ///
    /// 已有窗口的配置**不会**被后续请求更新（标题、尺寸、内容都保持第一次那份）：
    /// 单例的语义是"就是那一个窗口"，把它按新配置重建反而丢掉用户在里面的状态。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// Element::button("打开设置…").on_click(|ctx| {
    ///     ctx.open_window(
    ///         Window::new("设置", 420, 320)
    ///             .single("settings")
    ///             .content(|| Element::col().padding(16).child(Element::label("设置项…"))),
    ///     );
    /// });
    /// ```
    pub fn single(mut self, key: impl Into<String>) -> Self {
        self.req.single = Some(key.into());
        self
    }

    /// 本窗口的关闭请求拦截器：返回 `true` 放行、`false` 取消。语义与
    /// [`App::on_close_request`] 完全一致（含"先返回 false 挡下、再另起一条路把确认送
    /// 回来"那套，见 API_GUIDE §8.7），只是作用在这个子窗上。
    ///
    /// 拦截器是**每个窗口自己的**：平台同步等这个 `bool`，问的是"这个窗口能不能关"。
    /// 主窗那个不会代管子窗，跨窗共享的 `Signal` 也表达不了它。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # let dirty = signal(true);
    /// # let asking = signal(false);
    /// Window::new("设置", 420, 320)
    ///     .on_close_request(move |_ctx| {
    ///         if dirty.get() {
    ///             asking.set(true);   // 弹自绘确认框
    ///             return false;       // 挡下这一次
    ///         }
    ///         true
    ///     })
    ///     .content(|| Element::col().fill());
    /// ```
    pub fn on_close_request(mut self, f: impl FnMut(&mut EventCtx) -> bool + 'static) -> Self {
        self.req.close_handler = Some(Box::new(f));
        self
    }

    /// 本窗口的**激活态**（是否在前台）变化时调用，参数为新的激活态。语义与
    /// [`App::on_window_activated`] 完全一致（只在真正变化时触发、窗口初始按「已激活」计），
    /// 只是作用在这个子窗上。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # let mut app = App::new("t", 100, 100);
    /// # let _ = app;
    /// Window::new("设置", 420, 320)
    ///     .on_window_activated(|ctx, active| {
    ///         if active {
    ///             ctx.toast_ok("回到设置窗");
    ///         }
    ///     })
    ///     .content(|| Element::col().fill());
    /// ```
    pub fn on_window_activated(mut self, f: impl FnMut(&mut EventCtx, bool) + 'static) -> Self {
        self.req.activate_handler = Some(Box::new(f));
        self
    }

    /// 本窗口客户区逻辑尺寸变化的回调，语义同 [`App::on_resize`]，随本窗口关闭一并消失。
    pub fn on_resize(mut self, f: impl FnMut(&mut EventCtx, Size) + 'static) -> Self {
        self.req.resize_handler = Some(Box::new(f));
        self
    }

    /// 本窗口的周期回调，语义同 [`App::on_interval`]，但**随本窗口关闭一并停止**。
    ///
    /// 子窗里的实时刷新用它，而不是在主窗挂一个定时器写 `Signal`——后者在子窗关掉之后
    /// 仍会一直跑。可多次调用。
    pub fn on_interval(mut self, every: Duration, f: impl FnMut(&mut EventCtx) + 'static) -> Self {
        self.req.intervals.push((every, Box::new(f)));
        self
    }

    /// 本窗口的快捷键回调，语义同 [`App::on_shortcut`]（同样**排在框架的 Tab / Escape
    /// 兜底之前**，返回 `true` 把这一键吃掉），但作用在这个窗口上。
    ///
    /// 快捷键是**每个窗口自己的**，与 [`on_close_request`](Self::on_close_request) 同理：
    /// 它作用在一棵具体的控件树与它的焦点环上，主窗那一份套到子窗只会张冠李戴
    /// （`ctx.focus_main_input()` 找的是**本窗**声明了 `autofocus` 的那个控件）。
    ///
    /// **常驻模式（[`App::run_resident`]）下这是唯一的一份**：那时没有主窗，
    /// `App::on_shortcut` 无处可挂，界面上全部的 Ctrl+X 都得由建出界面的这个 `Window`
    /// 声明。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// Window::new("查词", 480, 320)
    ///     .on_shortcut(|ctx, ev| match ev.key {
    ///         // Ctrl+L：回到主输入框。
    ///         Key::Char('L') if ev.ctrl && ev.pressed => {
    ///             ctx.focus_main_input();
    ///             true
    ///         }
    ///         _ => false,
    ///     })
    ///     .content(|| Element::col().fill());
    /// ```
    pub fn on_shortcut(
        mut self,
        f: impl FnMut(&mut crate::event::ShortcutCtx, crate::event::KeyEvent) -> bool + 'static,
    ) -> Self {
        self.req.shortcut = Some(Box::new(f));
        self
    }

    /// 允许用户调整窗口大小（默认 true）。
    pub fn resizable(mut self, on: bool) -> Self {
        self.req.resizable = on;
        self
    }

    /// 窗口居中显示：设了 [`owned`](Self::owned) 就居中在发起窗口上，否则居中在屏幕上。
    pub fn centered(mut self, on: bool) -> Self {
        self.req.centered = on;
        self
    }

    /// 把窗口外框左上角放在屏幕坐标 `(x, y)`，优先于 [`centered`](Self::centered)。
    ///
    /// 用于「跟着用户刚点的位置弹出来」这类窗口。坐标是**平台原生屏幕坐标**，各平台口径
    /// 见 [`App::position`]。
    pub fn position(mut self, x: i32, y: i32) -> Self {
        self.req.position = Some((x, y));
        self
    }

    /// 不在任务栏占按钮（默认 false），用于浮窗、贴图、悬浮工具条这类不该和正经窗口
    /// 并列的窗口。各平台落地见 [`App::skip_taskbar`]；子窗不能接管最小化，故设了它就
    /// 不提供最小化。
    pub fn skip_taskbar(mut self, on: bool) -> Self {
        self.req.skip_taskbar = on;
        self
    }

    /// 窗口置顶（默认 false）：浮在其他应用的普通窗口之上，用于迷你条、贴图、悬浮球。
    /// 运行期切换用 [`EventCtx::set_always_on_top`](crate::core::EventCtx::set_always_on_top)。
    /// 各平台落地见 [`App::always_on_top`]。
    pub fn always_on_top(mut self, on: bool) -> Self {
        self.req.always_on_top = on;
        self
    }

    /// 是否在显示或重新唤起时激活窗口（默认 `true`）。
    /// Windows 悬停浮窗可设为 `false`：显示不会抢走前台应用的键盘焦点，
    /// 用户仍可点击窗口激活并操作。其他平台目前忽略此选项。
    pub fn activate_on_show(mut self, on: bool) -> Self {
        self.req.activate_on_show = on;
        self
    }

    /// 无边框窗口自画外框的取色策略，同 [`App::window_outline`]。
    pub fn window_outline(mut self, o: crate::platform::WindowOutline) -> Self {
        self.req.window_outline = o;
        self
    }

    /// ESC 没有浮层 / 对话框可收时是否关闭本窗口（默认 `true`），语义同
    /// [`App::escape_closes_window`]。
    pub fn escape_closes_window(mut self, on: bool) -> Self {
        self.req.escape_closes_window = on;
        self
    }

    /// 无边框窗口的圆角，同 [`App::window_corner`]。
    pub fn window_corner(mut self, c: crate::platform::WindowCorner) -> Self {
        self.req.window_corner = c;
        self
    }

    /// 归属于**发起它的那个窗口**（在哪个窗口的回调里 `open_window`，owner 就是哪个）。
    ///
    /// 归属窗口始终浮在 owner 上方、随 owner 最小化与隐藏、不单独占任务栏，owner 关掉时
    /// 一并关掉；Windows 上还去掉最小化按钮（归属窗口没有单独最小化这回事）。对话框、
    /// 工具面板都该设——不设的子窗是独立的顶层窗口，会被主窗盖住、在任务栏另占一格。
    ///
    /// 不模态：owner 照常可操作，适合"查找结果""属性"这类可以开着不管的窗口。
    pub fn owned(mut self, on: bool) -> Self {
        self.req.owned = on;
        self
    }

    /// 模态对话框（隐含 [`owned`](Self::owned)）：打开期间发起窗口不接受任何输入
    /// （点它只会让对话框闪一下），关闭后焦点回到发起窗口。
    ///
    /// **返回值走 `Signal`**：对话框与发起方共享 `Signal`，按钮回调写信号再
    /// `ctx.request_close()`；发起方在信号上 `reactive` 或下一次事件里读。没有"阻塞到
    /// 关闭再返回"的形式——那要求嵌套消息循环，与本库的帧模型不合。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # let ok = signal(false);
    /// Element::button("删除…").on_click(move |ctx| {
    ///     ctx.open_window(
    ///         Window::new("确认删除", 360, 140)
    ///             .modal(true)
    ///             .resizable(false)
    ///             .centered(true)
    ///             .content(move || {
    ///                 Element::col().fill().padding(16).child(
    ///                     Element::button("删除").on_click(move |ctx| {
    ///                         ok.set(true);
    ///                         ctx.request_close();
    ///                     }),
    ///                 )
    ///             }),
    ///     );
    /// });
    /// ```
    pub fn modal(mut self, on: bool) -> Self {
        self.req.modal = on;
        if on {
            self.req.owned = true;
        }
        self
    }

    /// 无标题栏窗口（自定义标题栏），同 [`App::frameless`]。
    pub fn frameless(mut self, on: bool) -> Self {
        self.req.frameless = on;
        self
    }

    /// 自绘标题栏的拖动区右键是否弹出窗口系统菜单，同 [`App::system_menu`]。
    pub fn system_menu(mut self, on: bool) -> Self {
        self.req.system_menu = on;
        self
    }

    /// 右键菜单何时弹出，同 [`App::context_menu_trigger`]。
    pub fn context_menu_trigger(mut self, t: crate::event::ContextMenuTrigger) -> Self {
        self.req.menu_trigger = t;
        self
    }

    /// 最小客户区尺寸（逻辑 dp）。
    pub fn min_size(mut self, w: i32, h: i32) -> Self {
        self.req.min_width = w;
        self.req.min_height = h;
        self
    }

    /// 最大客户区尺寸（逻辑 dp，某轴给 0 = 该轴不限）。语义同 [`App::max_size`]。
    pub fn max_size(mut self, w: i32, h: i32) -> Self {
        self.req.max_width = w;
        self.req.max_height = h;
        self
    }

    /// 拖拽缩放时锁定客户区宽高比，语义同 [`App::aspect_ratio`]。
    pub fn aspect_ratio(mut self, w: u32, h: u32) -> Self {
        self.req.aspect_ratio = (w > 0 && h > 0).then_some((w, h));
        self
    }

    /// 固定窗口背景色。不设则随主题 `palette.bg`（换暗色主题时子窗底色同步转暗）。
    pub fn bg(mut self, c: Color) -> Self {
        self.req.bg = Some(c);
        self
    }

    /// 设置内容构建器，得到可交给 `ctx.open_window` 的请求。
    ///
    /// 收闭包而非建好的树：闭包在**窗口真正创建时**才求值，其间创建的 `Signal` 归这个
    /// 窗口所有，窗口关闭时一并回收。传一棵建好的树就晚了——那些信号在调用方写下
    /// `Element::col()…` 的那一刻就已经进了全局 arena，窗口关掉也没人收，反复开关设置窗
    /// 会让它们一直累积。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # let ui = Element::col();
    /// Window::new("设置", 560, 420).content(move || Element::col().child(ui));
    /// ```
    pub fn content(mut self, build: impl FnOnce() -> Element + 'static) -> WindowRequest {
        self.req.content = crate::event::WindowContent::new(build);
        self.req
    }

    /// 子窗图标。语义同 [`App::icon`]（含按 DPI 现画）。
    ///
    /// 子窗**不会**自动继承主窗那次 `App::icon`：`WM_SETICON` 设在具体 HWND 上，
    /// 不在窗口类上。要一致就每个窗口都写一次。
    pub fn icon(mut self, icon: impl Into<crate::icon::IconSource>) -> Self {
        self.req.icon = Some(icon.into());
        self
    }
}

/// `Window::new` 的内容占位类型：用户没调 `content` 就 `open_window` 时，宿主据此拦下。
struct NoContent;

type RenderClosure = Box<dyn FnMut(&mut dyn crate::render::RenderTarget, Size)>;

/// App 级回调：不在任何控件的事件时机上，却同样收 [`EventCtx`]（`on_interval` 等）。
/// 宿主以根节点为 `self_id` 借出（见 `UiHost::apply_app_effects`）。
type AppCallback = Box<dyn FnMut(&mut EventCtx)>;

/// 关闭请求拦截器（[`App::on_close_request`]）：返回 true 放行、false 取消。
/// 与 [`AppCallback`] 分开是因为它多一个返回值——那个 `bool` 被平台同步等待。
type CloseHandler = Box<dyn FnMut(&mut EventCtx) -> bool>;
/// 窗口唤起回调。与 `on_click` 同形（ctx 在首位），无返回值——唤起不是一次可否决的请求。
type ShowHandler = Box<dyn FnMut(&mut EventCtx)>;
/// 窗口级快捷键回调（见 [`App::on_shortcut`]）。返回 `true` = 已处理，宿主不再走
/// Tab / Escape 兜底。
///
/// 与 [`Window::on_shortcut`] 收的是**同一种**闭包，故这里只是公开别名的一个本地名字，
/// 不是第二份定义——两处各写一遍 `Box<dyn FnMut(..)>` 的话，日后谁改了签名另一处仍然
/// 编得过（它们本就互不引用），错法要到调用点才暴露。
type ShortcutHandler = crate::event::WindowShortcutHandler;
/// 系统外观偏好变化的回调（见 [`App::on_system_theme_changed`]）。参数为「是否暗色」。
type SystemThemeHandler = Box<dyn FnMut(&mut EventCtx, bool)>;
/// 窗口激活态变化的回调（见 [`App::on_window_activated`]）。参数为「是否激活（前台）」。
type ActivateHandler = Box<dyn FnMut(&mut EventCtx, bool)>;

/// 窗口逻辑尺寸变化的回调（见 [`App::on_resize`]）。参数为新的客户区尺寸（逻辑 dp）。
type ResizeHandler = Box<dyn FnMut(&mut EventCtx, Size)>;

/// 运行期主题句柄：克隆到控件回调中，`set` 即可热切换主题（下一帧生效）。
/// 控件 paint 期读 `theme::current()` 自动跟随；用 `Brush::Role`/`bg_role` 等
/// 主题角色的背景/边框/文字也随之刷新，写死的 `bg(Color)` 定格色不变。
#[derive(Clone)]
pub struct ThemeHandle {
    inner: Rc<RefCell<Rc<Theme>>>,
}

impl ThemeHandle {
    fn new(t: Rc<Theme>) -> Self {
        Self {
            inner: Rc::new(RefCell::new(t)),
        }
    }
    /// 造一个**不连宿主**的句柄，供下游给自己的应用状态写测试。
    ///
    /// 真句柄只能从 [`App::theme_handle`] 取，而 `App` 在测试里建不起来（要开窗口）。
    /// 后果不是"换肤那部分测不了"，而是**整个持有句柄的状态结构测不了**——造不出实例，
    /// 它所有的方法都跟着一起测不了。这个构造口把可测性还原到"与换肤无关的逻辑照常能测"。
    ///
    /// 行为与真句柄**完全一致**（`set`/`update`/`current` 走同一份实现）：写入只改自己
    /// 那份 `Rc<Theme>`，另外置两个线程局部的重绘标记——无宿主时那两个标记没人消费，
    /// 是无害的空转，故无需为测试分叉出第二套行为。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let th = ThemeHandle::detached(Theme::default());
    /// th.update(|t| t.palette.accent = Color::hex(0x123456));
    /// assert_eq!(th.current().palette.accent, Color::hex(0x123456));
    /// ```
    pub fn detached(t: Theme) -> Self {
        Self::new(Rc::new(t))
    }
    /// 替换当前主题并请求重绘（所有窗口）。
    pub fn set(&self, t: Theme) {
        *self.inner.borrow_mut() = Rc::new(t);
        crate::anim::request_repaint();
        // 主题源为所有窗口共享，而 `request_repaint` 只唤起当前窗口。不标这一笔，
        // 换肤就只在应用碰巧同时写了信号时才联动（比如用 `Signal<bool>` 记明暗）。
        crate::signal::mark_cross_window_dirty();
    }
    /// 就地修改当前主题（快照 → 改 → 写回 → 请求重绘）。运行期局部调整的便捷入口：
    ///
    /// ```ignore
    /// th.update(|t| t.palette.accent = Color::hex(0x2E9E5B));   // 换强调色
    /// th.update(|t| t.metrics.font_md += 1.0);                  // 全局调大正文字号
    /// ```
    pub fn update(&self, f: impl FnOnce(&mut Theme)) {
        let mut t: Theme = (**self.inner.borrow()).clone();
        f(&mut t);
        self.set(t);
    }
    /// 当前主题快照。
    pub fn current(&self) -> Rc<Theme> {
        self.inner.borrow().clone()
    }
}

/// 运行期热键句柄（`App::hotkey_handle` 返回）。克隆进控件回调，随时改绑/启停：
///
/// ```ignore
/// let hk = app.hotkey_handle(Hotkey::new(Key::Char('D')).ctrl().alt(), |ctx| ctx.show_window());
/// // 设置页回调里：
/// hk.set(Hotkey::new(Key::Char('J')).ctrl());   // 立即向系统换注册
/// hk.set_enabled(false);                        // 注销，把组合归还系统
/// ```
///
/// 操作经意图队列在平台层落地（下一次消息循环内生效）：改绑失败（新组合被其他
/// 程序占用）时**回滚保留旧绑定**，与注册失败不阻启动的既定语义一致。
#[derive(Clone)]
pub struct HotkeyHandle {
    id: usize,
    queue: Rc<RefCell<Vec<(usize, crate::event::HotkeyOp)>>>,
}

impl HotkeyHandle {
    /// 造一个**不连宿主**的句柄，供下游给自己的应用状态写测试。理由同
    /// [`ThemeHandle::detached`]：真句柄只能从 [`App::hotkey_handle`] 取，而 `App`
    /// 在测试里建不起来，于是持有它的整个状态结构都造不出实例。
    ///
    /// `set` / `set_enabled` 照常把意图排进队列，用 [`Self::pending_ops`] 断言。
    /// 队列无人消费——这正是"不连宿主"的意思：改绑不会真的向系统注册。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// use windui::event::HotkeyOp;
    /// let hk = HotkeyHandle::detached();
    /// hk.set(Hotkey::new(Key::Char('J')).ctrl());
    /// hk.set_enabled(false);
    /// assert_eq!(
    ///     hk.pending_ops(),
    ///     vec![
    ///         HotkeyOp::Rebind(Hotkey::new(Key::Char('J')).ctrl()),
    ///         HotkeyOp::SetEnabled(false),
    ///     ],
    /// );
    /// ```
    pub fn detached() -> Self {
        Self {
            id: 0,
            queue: Rc::new(RefCell::new(Vec::new())),
        }
    }
    /// 本句柄已排队、尚未被平台层消费的意图（按调用顺序）。
    ///
    /// **只读不取走**——故对真句柄调用也是安全的，不会把宿主该执行的改绑偷掉。
    /// 队列由所有句柄共享，这里只返回 `id` 属于本句柄的那些：多热键应用中
    /// 断言"改的是这一个"才有意义。
    pub fn pending_ops(&self) -> Vec<crate::event::HotkeyOp> {
        self.queue
            .borrow()
            .iter()
            .filter(|(id, _)| *id == self.id)
            .map(|(_, op)| *op)
            .collect()
    }
    /// 换成这个热键（下一次消息循环生效；失败回滚保留旧绑定）。
    pub fn set(&self, hotkey: crate::event::Hotkey) {
        self.queue
            .borrow_mut()
            .push((self.id, crate::event::HotkeyOp::Rebind(hotkey)));
        // 唤一帧，让平台意图消费点尽快跑到。
        crate::anim::request_repaint();
    }
    /// 改名为 [`HotkeyHandle::set`]。
    #[deprecated(
        since = "0.12.0",
        note = "改名为 `set`：运行期句柄的方法面与 ThemeHandle/Signal 对齐（set/set_enabled），少记一个词"
    )]
    pub fn rebind(&self, hotkey: crate::event::Hotkey) {
        self.set(hotkey);
    }
    /// 启用/停用（停用即注销，组合归还给其他程序）。
    pub fn set_enabled(&self, on: bool) {
        self.queue
            .borrow_mut()
            .push((self.id, crate::event::HotkeyOp::SetEnabled(on)));
        crate::anim::request_repaint();
    }
}

/// 运行期热键意图队列的类型别名（`HotkeyHandle` 写、`UiHost` 中转、平台消费）。
type HotkeyOpQueue = Rc<RefCell<Vec<(usize, crate::event::HotkeyOp)>>>;

/// 把一个开窗请求变成「配置 + 宿主」。
///
/// 两个调用方共用它：窗口内控件的 `ctx.open_window`（经 [`UiHost::take_new_windows`]），
/// 与托盘 / 全局热键回调的 `open_window`（经 [`take_callback_window`]）。两条路建出的
/// 窗口必须一模一样——主题句柄共享、热键队列共享、应用级回调一律不给——差一点就会变成
/// 「从托盘开的那个窗口换主题不跟着变」这类只在一条路径上出现的怪病。
///
/// `default_bg` 是请求未显式指定背景时的回退（主题 `palette.bg`）；由调用方传入而非
/// 在这里取，是因为宿主手里那份是帧初缓存的快照，读它才与同一帧的绘制一致。
fn build_new_window(
    req: WindowRequest,
    theme_src: &ThemeHandle,
    hotkey_ops: &HotkeyOpQueue,
    default_bg: Color,
) -> NewWindow {
    let bg_explicit = req.bg.is_some();
    let bg = req.bg.unwrap_or(default_bg);
    let cfg = WindowConfig {
        title: req.title,
        width: req.width,
        height: req.height,
        bg,
        centered: req.centered,
        resizable: req.resizable,
        frameless: req.frameless,
        system_menu: req.system_menu,
        menu_trigger: req.menu_trigger,
        min_width: req.min_width,
        min_height: req.min_height,
        max_width: req.max_width,
        max_height: req.max_height,
        aspect_ratio: req.aspect_ratio,
        single: req.single,
        owned: req.owned || req.modal,
        modal: req.modal,
        icon: req.icon,
        // 这两项必须显式搬：下面的 `..WindowConfig::default()` 会把漏掉的字段静默填成
        // 默认值，症状是「设了却不生效」。
        position: req.position,
        skip_taskbar: req.skip_taskbar,
        always_on_top: req.always_on_top,
        activate_on_show: req.activate_on_show,
        window_outline: req.window_outline,
        window_corner: req.window_corner,
        // 渲染后端由平台按主窗那次的选择填（子窗不该比主窗更慢或更快）。
        // 其余字段（托盘/热键/截图/单实例）对子窗一律无意义，保持默认。
        ..WindowConfig::default()
    };
    // 内容构建期创建的信号归这个窗口所有：`scope` 随宿主析构，窗口关掉
    // 就整批回收，反复开关子窗不会在全局 arena 里越积越多。
    let mut scope = crate::signal::SignalScope::new();
    let root: Element = scope.collect(|| req.content.take());
    let mut host = UiHost::new(
        root,
        &cfg,
        theme_src.clone(),
        bg,
        !bg_explicit,
        // 热键队列共享：子窗里的控件也能改绑全局热键（句柄本就可克隆传入）。
        hotkey_ops.clone(),
        // 通道不在这里传：它登记在**应用**上（`crate::sync` 的 App 级表），
        // 全部窗口共用同一份 pump，由消费权持有者每帧排空一次。共用而非各持
        // 一份副本，故同一条消息不会被处理两次；而主窗关掉后消费权自动交还，
        // 由还活着的窗口接手——通道不再随某个窗口一起死。
        // 定时器与关闭拦截器则是**这个窗口自己的**，随它一起生灭。
        req.intervals,
        req.close_handler,
        // 唤起回调也不给子窗：子窗没有隐藏→唤起这条路（托盘与热键唤的是主窗），
        // 给了也永远不触发。
        None,
        // 快捷键取**这个窗口自己声明**的那一份（`Window::on_shortcut`）。
        //
        // 应用那一份（`App::on_shortcut`）仍然不给：它面向主窗那一套界面与焦点环，
        // 套到别的窗口上只会张冠李戴（`focus_main_input` 找的是本窗的 autofocus 控件）。
        // 常驻模式下更是没有主窗，`App::on_shortcut` 根本无处可挂——界面上全部的快捷键
        // 都经这里进来。
        req.shortcut,
        // 系统主题回调也不给：它的用途是换主题，而主题是**应用级**的
        // （`ThemeHandle` 全窗共享），由主窗换一次即可，子窗跟着走。
        None,
        // `hide_on_close` 不给子窗：隐藏后没有唤起途径（托盘唤的是主窗），
        // 只会留下一个关不掉也看不见的窗口。
        false,
    );
    // `UiHost::new` 内部的 `root.build(&mut tree)` 也在作用域外——那里创建的是
    // 节点而非信号，控件自带的信号由控件自己的 `SignalScope` 管。
    host.scope = Some(scope);
    // 标题来源交给这个子窗自己的宿主：此后它每帧现算、变了才推给系统，与主窗同一条路
    // （见 `AppHandler::take_window_title`）。子窗各有一份宿主，故各跟各的。
    host.title_src = req.title_src;
    host.activate_handler = req.activate_handler;
    host.resize_handler = req.resize_handler;
    host.escape_closes_window = req.escape_closes_window;
    NewWindow::Create(Box::new(cfg), Box::new(host) as Box<dyn AppHandler>)
}

/// 客户端装饰标题栏的高度（逻辑像素）：按钮行 32 + 底边分隔线 1。
pub(crate) const DECORATION_HEIGHT: i32 = 33;

/// 造客户端装饰标题栏（见 `AppHandler::decoration`）：一个只有「标题 + 窗口按钮」的小宿主。
///
/// 全部现成控件拼成，视觉走主题角色（底 `Surface`、字 `Text`，失活转 `TextMuted`，底边
/// `Divider`）；窗口按钮自带悬停 / 按下与关闭键的红底。与窗口共用 `theme_src`，所以运行期
/// 换主题时标题栏跟着变。整条可拖（`window_drag`），按钮可聚焦、不算拖动区。
fn build_decoration(
    theme_src: &ThemeHandle,
    hotkey_ops: &HotkeyOpQueue,
    title: &str,
    maximizable: bool,
) -> crate::platform::Decoration {
    use crate::style::Role;
    use crate::ui::WindowButtonKind as K;
    let mut scope = crate::signal::SignalScope::new();
    let (root, title_sig, fg) = scope.collect(|| {
        let title_sig = crate::signal::signal(title.to_string());
        let fg = crate::signal::signal(Role::Text);
        let button = |k| Element::window_button(k).fg_role_signal(fg);
        // 合成器不支持的操作不给按钮（Wayland `wm_capabilities`，平台层推来的窗口状态里）。
        let ws = crate::event::window_state;
        let mut buttons =
            Element::row().child(button(K::Minimize).visible_when(move || ws().minimizable));
        if maximizable {
            buttons = buttons.child(button(K::Maximize).visible_when(move || ws().maximizable));
        }
        buttons = buttons.child(button(K::Close));
        let bar = Element::stack()
            .width_match()
            .height(DECORATION_HEIGHT - 1)
            // 标题居中（GNOME 的惯例），按钮靠右。
            .child(
                Element::label_signal(title_sig)
                    .fg_role_signal(fg)
                    .align(crate::spec::Align::Center),
            )
            .child(
                Element::row()
                    .width_match()
                    .height_match()
                    .child(Element::row().weight(1.0))
                    .child(buttons),
            );
        let root = Element::col()
            .width_match()
            .height(DECORATION_HEIGHT)
            .bg_role(Role::Surface)
            .window_drag()
            .child(bar)
            .child(Element::divider());
        (root, title_sig, fg)
    });
    let cfg = WindowConfig {
        height: DECORATION_HEIGHT,
        ..WindowConfig::default()
    };
    let bg = theme_src.current().palette.surface;
    let mut host = UiHost::new(
        root,
        &cfg,
        theme_src.clone(),
        bg,
        false,
        hotkey_ops.clone(),
        Vec::new(),
        None,
        None,
        None,
        None,
        false,
    );
    host.scope = Some(scope);
    host.decoration = true;
    crate::platform::Decoration {
        handler: Box::new(host),
        height: DECORATION_HEIGHT,
        // 平台层在事件期外调这两个回调：用不触发通知的写法（普通 `set` 会让所有窗口整窗
        // 重画），重画由平台层对标题栏自己安排（整条重画，含重新布局）。
        set_title: Box::new(move |t| {
            if title_sig.with(|s| s != t) {
                title_sig.set_quiet(t.to_string());
            }
        }),
        set_active: Box::new(move |a| {
            let role = if a { Role::Text } else { Role::TextMuted };
            if fg.get() != role {
                fg.set_quiet(role);
            }
        }),
    }
}

/// **不属于任何窗口**的那几样应用级设施，装在线程局部里活到进程结束。
///
/// 为什么必须有这么一处：`ctx.open_window`、`on_system_theme_changed`、`on_interval`
/// 这些原本都由发起窗口的 `UiHost` 承载（主题句柄、热键队列、回调都长在它身上），
/// 而托盘与全局热键不属于任何窗口——常驻模式（[`App::run_resident`]）下更是一个窗口
/// 都没有，那条路根本不存在。
struct AppServices {
    theme_src: ThemeHandle,
    hotkey_ops: HotkeyOpQueue,
    /// 系统外观变化回调。**只在常驻模式下装在这里**：有主窗时它归主窗的 `UiHost`，
    /// 由那个窗口的 `WM_SETTINGCHANGE` 分发（见 win32 `wnd_proc`）。两处各装一份
    /// 会让同一次切换触发两遍。
    system_theme: Option<SystemThemeHandler>,
    /// `App::on_interval` 的周期回调。同样只在常驻模式下装在这里——有主窗时它们是
    /// 主窗的定时器（`create_window` 里 `SetTimer`），随那个窗口生灭。
    intervals: Vec<(Duration, AppCallback)>,
}

thread_local! {
    /// 见 [`AppServices`]。`App::run`/`run_resident` 装一次，活到进程结束。
    static APP_SERVICES: RefCell<Option<AppServices>> = const { RefCell::new(None) };
}

/// 借一棵临时树的 [`EventCtx`] 跑一段**应用级**回调，返回它是否请求了重绘。
///
/// 常驻模式下这些回调（主题变化、周期定时器、通道消息）抵达时可能一个窗口都没有，
/// 而 `EventCtx` 向来由宿主从自己的控件树上借出。没有树就没有 ctx，于是要么把这些
/// 回调的签名在常驻模式下改成另一套（同一个功能两个 API），要么像这里一样借一棵
/// **空树**——与 [`crate::testing::run_with_ctx`] 同一条受控借出口。
///
/// **哪些副作用成立、哪些不成立，是这条路径的核心约定**：
/// - `ctx.open_window(..)` **成立**：请求转进回调开窗队列，由平台在借用释放后建窗。
///   常驻服务全靠它把界面唤出来，这是本路径存在的主要理由。
/// - 写信号、改主题句柄 **成立**：它们本就不经 ctx，只是顺带在回调里发生。
/// - `ctx.open_url(..)` **成立**：它的落地是 `platform::open_url`（`ShellExecute` 一层皮），
///   自由函数，与窗口、宿主、树都无关。零窗口服务没有界面可显示结果，"打开浏览器 /
///   资源管理器"正是它仅有的几条反馈出路之一。
/// - `ctx.defer_blocking(..)` **成立**：`DialogRequest::run` 同样不需要宿主，而它的语义
///   本就是"等事件分发完全返回后再跑"——这里正是那一刻（守卫已释放、无任何借用）。
/// - `ctx.toast(..)` / 焦点 / 菜单 / `request_close` / 窗口操作（`hide_window` 等）
///   **不成立**：前四者是**宿主浮层与宿主状态**，没有宿主就没有落点；窗口操作则是没有
///   明确的作用对象（应用级回调不属于任何窗口，有多个窗口开着时更无从选）。这里静默
///   丢弃，并在 `App::run_resident` 的文档里写明——不假装它们生效，也不为此 panic
///   （一个后台回调里顺手写的 toast 不该让进程崩掉）。
///
/// `DispatchResult` 的其余字段（`repaint`/`damage`/`consumed`）是给宿主排帧用的读数，
/// 不是待执行的意图：`repaint` 由本函数交回调用方去刷新在世窗口，另两个无消费者。
fn run_app_callback(f: impl FnOnce(&mut EventCtx)) -> bool {
    enter_app_scope();
    let mut tree = Tree::new();
    let root = Element::leaf().build(&mut tree);
    tree.root = Some(root);
    // 守卫只罩住回调本身：它拦的是"在事件回调里直接调 `PickDialog::pick_*`"这个会让
    // 鼠标捕获彻底错乱的误用（debug 期 assert）。下面那些落地动作跑在守卫之外——
    // `DialogRequest::run` 正是那个"该在分发返回之后做"的阻塞调用。
    let res = {
        let _guard = crate::platform::EventDispatchGuard::enter();
        tree.run_detached(root, f)
    };
    app_side_effects(res)
}

/// 进入应用级回调前注入线程局部快照——与 `UiHost::enter()` + `begin_frame()` 为窗口路径
/// 做的事对位。
///
/// **这是一整族问题，逐个案补会漏**（已经漏过两次）。宿主在跑用户代码前注入的线程局部
/// 一共这几项，逐条判断如下：
///
/// | 注入项 | 窗口路径在哪注入 | 应用级路径 |
/// |---|---|---|
/// | [`theme::current()`](crate::theme::current) | `begin_frame` 每帧从 `theme_src` 刷 | **要注入**：零窗口一帧都没渲染过，它会停在构建期那一份，`theme.set(暗色)` 之后回调里读到的仍是浅色 |
/// | [`event::window_state()`](crate::event::window_state) | `enter()` 每次分发/绘制前 | **要注入 `UNKNOWN`**：没有窗口可谈状态，而不注入就会残留**已销毁窗口**的最后一份快照——那比"不知道"更糟 |
/// | [`caret::window_active()`](crate::ui::caret::window_active) | `begin_frame` | 不需要：唯一消费者在 `caret.rs` 的 `paint` 里，而 paint 只发生在窗口帧内，那里已重新注入 |
/// | `anim` 帧时钟 / 重绘请求 | `render` 开头 `reset_request` + `sync_clock` | 不需要：两者都是**帧**的概念，没有帧就无从配速。注意回调里的 `request_repaint` 在零窗口时**残留但无消费者**——没有下一帧去 `reset_request`，那一位会一直是 `true`；消息循环按窗口集合过滤（空集合照常阻塞），日后第一个窗口顶多多画一帧就被清掉 |
/// | `IN_EVENT_DISPATCH` 守卫 | 各分发站点 | 已注入（见 `run_app_callback` 里的 `EventDispatchGuard`） |
///
/// 新增任何宿主注入项时，这张表要同步判断一次。
fn enter_app_scope() {
    APP_SERVICES.with(|s| {
        if let Some(sv) = s.borrow().as_ref() {
            crate::theme::set_current(sv.theme_src.current());
        }
    });
    crate::event::set_window_state(crate::event::WindowState::UNKNOWN);
}

/// 落地一批**不需要宿主**的副作用，返回是否请求了重绘。
///
/// `run_app_callback` 与 `drain_app_channels` 共用：两条路产出的都是 `DispatchResult`，
/// 能落地哪些、丢弃哪些必须一模一样——分叉的话就会出现"定时器里 `open_url` 有效、
/// 通道回调里无效"这种只在一条路径上成立的怪病。
fn app_side_effects(res: DispatchResult) -> bool {
    if let Some(url) = res.open_url {
        platform::open_url(&url);
    }
    if let Some(dialog) = res.dialog {
        dialog.run();
    }
    // 开窗请求转进与托盘/热键同一条队列：平台随后统一 `open_callback_windows`。
    //
    // **必须排在 `dialog.run()` 之后**，虽然看起来先 push 更自然。原生模态对话框自带
    // 消息泵，会在本线程派发投递消息——于是它正好夹在 push 与调用方那次 drain 之间，
    // 成为一个能重入的缝：
    //
    // - 用户在对话框开着时点了托盘「打开窗口」，那条路的 `OpenWindow` 标记按 FIFO
    //   弹出的是**这里先 push 的那个**，两个窗口都会建出来但配对错位（都带 `single`
    //   键时连表象都看不出，第二个走 `Focus`）；
    // - 更要紧的是，那次 drain 会在**模态泵内部**调 `create_window`——在嵌套消息泵里建窗
    //   正是这一层一直在规避的重入形态。
    //
    // 挪到之后，这条缝在构造上就不存在了：对话框期间队列里根本没有本次的请求。
    // 没有反向理由——`open_url` 与 `DialogRequest::run` 都不读这条队列，`defer_blocking`
    // 的闭包是无 ctx 的 `FnOnce()`，也无从往里 push；而 drain 发生在本函数返回之后
    // （调用方的 `apply_app_effects`），push 早晚都赶得上。
    for req in res.open_windows {
        crate::event::push_callback_window(req);
    }
    res.repaint
}

/// 系统外观在亮/暗之间切换：跑**应用级**的 `on_system_theme_changed`。
///
/// 只有常驻模式会走到（有主窗时那条回调归主窗宿主，由 `wnd_proc` 分发）。返回是否
/// 需要重绘——常驻下零窗口时没人可重绘，调用方据此决定要不要去刷新已开的窗口。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn dispatch_system_theme_changed(dark: bool) -> bool {
    // 回调先摘出来再跑：它自己可能读写 `APP_SERVICES`（比如在回调里 `ctx.open_window`
    // 最终要经 `make_callback_window` 再借一次），借用留着就是 `RefCell` 重入 panic。
    let Some(mut cb) = APP_SERVICES.with(|s| s.borrow_mut().as_mut()?.system_theme.take()) else {
        return false;
    };
    let repaint = run_app_callback(|ctx| cb(ctx, dark));
    APP_SERVICES.with(|s| {
        if let Some(sv) = s.borrow_mut().as_mut() {
            sv.system_theme = Some(cb);
        }
    });
    repaint
}

/// 应用级周期回调的间隔表（平台据此 `SetTimer`，下标即定时器 id - 1）。
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn app_interval_durations() -> Vec<Duration> {
    APP_SERVICES.with(|s| {
        s.borrow()
            .as_ref()
            .map(|sv| sv.intervals.iter().map(|(d, _)| *d).collect())
            .unwrap_or_default()
    })
}

/// 第 `idx` 个应用级周期回调到点。返回是否需要重绘。
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn dispatch_app_interval(idx: usize) -> bool {
    // 同 `dispatch_system_theme_changed`：先摘出来，跑完放回。
    let Some(mut cb) = APP_SERVICES.with(|s| {
        let mut s = s.borrow_mut();
        let sv = s.as_mut()?;
        (idx < sv.intervals.len()).then(|| std::mem::replace(&mut sv.intervals[idx].1, noop_cb()))
    }) else {
        return false;
    };
    let repaint = run_app_callback(|ctx| cb(ctx));
    APP_SERVICES.with(|s| {
        if let Some(sv) = s.borrow_mut().as_mut() {
            if idx < sv.intervals.len() {
                sv.intervals[idx].1 = cb;
            }
        }
    });
    repaint
}

/// 占位回调：摘走真回调期间填在原位，使 `intervals` 的下标与定时器 id 始终对得上。
fn noop_cb() -> AppCallback {
    Box::new(|_| {})
}

/// 排空跨线程通道（`App::channel`）的**应用级**路径。
///
/// 常规路径是持消费权的窗口宿主每帧排空一次（见 `UiHost::pump_channels`）。本函数只在
/// **一个窗口都没有**时由平台调用：那时既没有宿主也没有帧，消息会在通道里无限堆积到
/// 用户开窗为止。调用方须自行保证"零窗口"这个前提，否则同一条消息可能被消费两遍。
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn drain_app_channels() -> bool {
    let mut pumps = crate::sync::take_pumps();
    if pumps.is_empty() {
        return false;
    }
    enter_app_scope();
    let mut tree = Tree::new();
    let root = Element::leaf().build(&mut tree);
    tree.root = Some(root);
    let mut results = Vec::new();
    for pump in pumps.iter_mut() {
        results.append(&mut pump(&mut tree, root));
    }
    crate::sync::put_pumps(pumps);
    // 副作用的取舍与 `run_app_callback` 共用一处实现，不另写一份（见 `app_side_effects`）。
    let mut repaint = false;
    for res in results {
        repaint |= app_side_effects(res);
    }
    repaint
}

/// 取走应用级的运行期热键意图队列（`HotkeyHandle::set` / `set_enabled` 排入）。
///
/// **与各窗口 `UiHost::take_hotkey_ops` 取的是同一条队列**：整个应用只有一个
/// `Rc<RefCell<Vec<..>>>`，由 `App::new` 建、克隆进 `HotkeyHandle`、`AppServices`、
/// 主窗宿主与每个子窗宿主。所以谁先取到谁执行，既不会重复应用也不会漏——零窗口时
/// 平台走这条，有窗口时走宿主那条，两条通向同一个 `HotkeyState::apply`。
///
/// 没有这条路时，`HotkeyHandle` 的改绑 / 启停在零窗口期间**永不落地**：它唯一的
/// 消费点 `apply_hotkey_ops(hwnd)` 要有窗口才走得到。
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn take_app_hotkey_ops() -> Vec<(usize, crate::event::HotkeyOp)> {
    APP_SERVICES.with(|s| {
        s.borrow()
            .as_ref()
            .map(|sv| std::mem::take(&mut *sv.hotkey_ops.borrow_mut()))
            .unwrap_or_default()
    })
}

/// 取走一个托盘 / 热键回调排队的开窗请求并建成「配置 + 宿主」。
///
/// `is_open` 查平台的窗口登记表：命中单例键就只回报 [`NewWindow::Focus`]，内容闭包
/// 不跑（与 [`UiHost::take_new_windows`] 一致）。队列空、或工厂未安装时返回 `None`。
///
/// 逐个取而不是一次取完：托盘的 `TrayAction::OpenWindow` 是位置标记，执行到哪一个就
/// 取哪一个，顺序才跟得上回调里的调用顺序。
// macOS 尚未消费这两条路（见 `platform/macos` 里的 TODO），在那里它们暂时无人调用。
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn take_callback_window(is_open: &dyn Fn(&str) -> bool) -> Option<NewWindow> {
    let req = crate::event::take_callback_window()?;
    make_callback_window(req, is_open)
}

/// 取走**全部**排队的开窗请求（热键路径：没有意图队列给它们定位置）。
///
/// **批内也要去重**，与 [`UiHost::take_new_windows`] 那份对齐：`is_open` 查的是平台的
/// 窗口登记表，而本批第一个窗口要等真正建出来才登记（`register_window`），此刻还不在表
/// 里。于是同一批里的两个同键请求都会被判成"没开着"、各自建出一个窗口——两个窗口同键、
/// 各持一棵树、抢同一批 `Signal`，且**不报任何错**。
///
/// 这条路是可达的：`App::channel` 的 pump 一次排空全部消息，排空后才统一落地开窗请求，
/// 故「用户双击图标没反应、再双击一次」这类两条消息就会落进同一批。
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn take_callback_windows(is_open: &dyn Fn(&str) -> bool) -> Vec<NewWindow> {
    let mut batch: std::collections::HashSet<String> = std::collections::HashSet::new();
    crate::event::take_callback_windows()
        .into_iter()
        .filter_map(|req| {
            // 本批已经决定要建的同键窗口，对后来者而言等同于"已经开着"。
            let claimed = req
                .single
                .as_ref()
                .is_some_and(|k| is_open(k) || !batch.insert(k.clone()));
            if claimed {
                return req.single.map(NewWindow::Focus);
            }
            make_callback_window(req, is_open)
        })
        .collect()
}

fn make_callback_window(req: WindowRequest, is_open: &dyn Fn(&str) -> bool) -> Option<NewWindow> {
    if let Some(key) = req.single.clone() {
        if is_open(&key) {
            return Some(NewWindow::Focus(key));
        }
    }
    APP_SERVICES.with(|s| {
        let s = s.borrow();
        let f = s.as_ref()?;
        Some(build_new_window(
            req,
            &f.theme_src,
            &f.hotkey_ops,
            f.theme_src.current().palette.bg,
        ))
    })
}

/// 把应用那份配置里**只与截图有关**的字段并到目标窗口的配置上。
///
/// 常驻应用截图时窗口配置来自 [`App::screenshot_window`] 的那个 [`Window`]，而截屏参数
/// （路径、`--scale`、合成的点击与按键、`--renderer`）解析在 `App` 上——两半必须合成一份，
/// 平台层的离屏分支只认一个 `WindowConfig`。
///
/// 逐字段列而不是 `..app_cfg`：那样会把托盘、热键、单实例、`resident` 一起带进来，而这
/// 份配置是交给**离屏渲染**的，带上它们只会让人以为那条路也在装托盘。
fn merge_screenshot_cfg(mut win: WindowConfig, app: &WindowConfig) -> WindowConfig {
    win.screenshot = app.screenshot.clone();
    win.screenshot_scale = app.screenshot_scale;
    win.screenshot_rclick = app.screenshot_rclick;
    win.screenshot_clicks = app.screenshot_clicks.clone();
    win.screenshot_dump_tree = app.screenshot_dump_tree;
    win.screenshot_hover = app.screenshot_hover;
    win.screenshot_drag = app.screenshot_drag;
    win.screenshot_keys = app.screenshot_keys.clone();
    // 无条件覆盖成立的前提是 **`Window` 没有 renderer 修饰符**（后端是应用级的，子窗
    // 沿用主窗那次选择）。日后若给 `Window` 加上了，这一行就得改成「仅当应用侧非默认才
    // 覆盖」——否则应用那份默认的 `Auto` 会静默压过窗口自己写的选择，而截图比对正是
    // 为了区分软硬渲染才带上 `--renderer` 的。
    win.renderer = app.renderer;
    win.motion = app.motion;
    win.reduced_motion = app.reduced_motion;
    // `--size` 压过窗口自己的尺寸，并一并放开下限——语义与非常驻路径上那条完全一致
    // （见 `screenshot_args`）。判据是"应用那份尺寸非零"：常驻应用的 `App::resident`
    // 给的是 0×0，只有 `--size` 会把它写成正数。
    if app.width > 0 && app.height > 0 {
        win.width = app.width;
        win.height = app.height;
        win.min_width = 0;
        win.min_height = 0;
        win.max_width = 0;
        win.max_height = 0;
    }
    win
}

/// 应用构建器。命令式 API 的根入口。
pub struct App {
    cfg: WindowConfig,
    render: Option<RenderClosure>,
    content: Option<Element>,
    theme: Option<Theme>,
    theme_src: Option<ThemeHandle>,
    intervals: Vec<(Duration, AppCallback)>,
    waker_shared: Option<Arc<WakerShared>>,
    channel_senders: Vec<std::sync::Weak<()>>,
    single: Option<crate::single_instance::SingleInstance>,
    close_handler: Option<CloseHandler>,
    /// 窗口从隐藏态被唤起时的回调（见 [`App::on_show`]）。
    show_handler: Option<ShowHandler>,
    /// 窗口激活态变化的回调（见 [`App::on_window_activated`]）。
    activate_handler: Option<ActivateHandler>,
    /// 窗口逻辑尺寸变化的回调（见 [`App::on_resize`]）。
    resize_handler: Option<ResizeHandler>,
    /// 窗口级快捷键回调（见 [`App::on_shortcut`]）。
    shortcut: Option<ShortcutHandler>,
    /// 常驻应用的截图目标窗口（见 [`App::screenshot_window`]）。
    screenshot_window: Option<crate::event::WindowRequest>,
    /// 常驻应用启动时就建出来的窗口（见 [`App::start_window`]）。
    start_window: Option<crate::event::WindowRequest>,
    /// 系统外观偏好变化的回调（见 [`App::on_system_theme_changed`]）。
    system_theme: Option<SystemThemeHandler>,
    /// 关闭请求转为隐藏窗口。与 `close_handler` 同属核心层的关闭决策链输入，
    /// 平台层对此无感知，故不放 `WindowConfig`。
    hide_on_close: bool,
    /// ESC 在没有浮层 / 对话框可收时是否关窗（默认 true）。见 [`App::escape_closes_window`]。
    escape_closes_window: bool,
    /// 最小化转为隐藏窗口（收进托盘）。与 `hide_on_close` 不同，这一项**平台层要问**
    /// （`UiHost::hide_on_minimize`）：最小化可以由系统标题栏、任务栏、Win+Down 触发，
    /// 那些路径根本不经过核心层。
    hide_on_minimize: bool,
    /// 用户是否经 `App::bg` 显式指定了窗口背景（是 → 固定色；否 → 清屏色随主题
    /// palette.bg 热切换，修"切暗色主题后清屏仍是亮色底"）。
    bg_explicit: bool,
    /// 运行期热键操作队列（`hotkey_handle` 句柄写入、UiHost 中转、平台消费）。
    hotkey_ops: Rc<RefCell<Vec<(usize, crate::event::HotkeyOp)>>>,
    /// 窗口标题的**来源**（见 [`App::title`]）。`None` = 标题定格在建窗那一份。
    title_src: Option<crate::ui::TextContent>,
}

impl App {
    pub fn new(title: impl Into<String>, width: i32, height: i32) -> Self {
        Self {
            cfg: WindowConfig {
                title: title.into(),
                width,
                height,
                bg: Color::hex(0xF8FAFC),
                centered: false,
                resizable: true,
                screenshot: None,
                screenshot_scale: 1.0,
                screenshot_rclick: None,
                screenshot_clicks: Vec::new(),
                screenshot_dump_tree: false,
                screenshot_hover: None,
                screenshot_drag: None,
                screenshot_keys: Vec::new(),
                tray: None,
                hotkeys: Vec::new(),
                app_id: None,
                install_desktop_entry: false,
                start_hidden: false,
                resident: false,
                frameless: false,
                system_menu: true,
                menu_trigger: Default::default(),
                motion: None,
                reduced_motion: crate::anim::MotionLevel::Reduced,
                screenshot_anim_at: None,
                renderer: Renderer::default(),
                min_width: 0,
                min_height: 0,
                max_width: 0,
                max_height: 0,
                aspect_ratio: None,
                // 默认不登记单例键：单窗应用没有"第二个自己"可谈。多窗应用要让子窗
                // 能把主窗拉回前台时用 [`App::single_window`]。
                single: None,
                // 主窗没有 owner 可归属。
                owned: false,
                modal: false,
                icon: None,
                position: None,
                skip_taskbar: false,
                always_on_top: false,
                activate_on_show: true,
                window_outline: Default::default(),
                window_corner: Default::default(),
                ime_interrupt: Default::default(),
                ime_inline: false,
            },
            render: None,
            content: None,
            theme: None,
            theme_src: None,
            intervals: Vec::new(),
            waker_shared: None,
            channel_senders: Vec::new(),
            single: None,
            close_handler: None,
            show_handler: None,
            activate_handler: None,
            resize_handler: None,
            shortcut: None,
            screenshot_window: None,
            start_window: None,
            system_theme: None,
            hide_on_close: false,
            hide_on_minimize: false,
            escape_closes_window: true,
            bg_explicit: false,
            hotkey_ops: Rc::new(RefCell::new(Vec::new())),
            title_src: None,
        }
    }

    /// 零窗口常驻服务的构建器，配合 [`run_resident`](Self::run_resident) 使用。
    ///
    /// 与 [`new`](Self::new) 的差别只有一处：**不收窗口尺寸**，因为它不建窗口。界面由
    /// 托盘 / 热键回调按需 `open_window`，尺寸写在那个 [`Window`] 上。`title` 仍然要，
    /// 它是进程的名字（诊断信息、任务管理器里那一行）。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// App::resident("清风词典")
    ///     .tray(Tray::new().tooltip("清风词典").menu(vec![
    ///         TrayMenuItem::item("退出", |ctx| ctx.quit()),
    ///     ]))
    ///     .run_resident();
    /// ```
    pub fn resident(title: impl Into<String>) -> Self {
        let mut app = Self::new(title, 0, 0);
        // 这里就置位而不是等 `run_resident`：平台层按 `cfg.resident` 分支（`run_windowed`
        // 里「常驻就不建主窗」），所以 `App::resident(..).run()` 其实会正常退化成常驻模式。
        // 置位是为了让 `run()` 在 debug 期还能拦下这个**写法上的**误用——行为虽然对了，
        // 但 `run()` 的语义是"跑一个有窗口的应用"，让它悄悄变成常驻会让人读不懂这段代码。
        app.cfg.resident = true;
        app
    }

    /// 给**主窗**登记单例键，与 [`Window::single`] 是同一个键空间。
    ///
    /// 登记之后，别处的 `ctx.open_window(Window::new(..).single(同一个键))` 会把主窗
    /// **激活到前台**（最小化的会还原）而不是再开一个出来。没有它，主窗就是个匿名窗口：
    /// 子窗想把它拉回前台**无路可走**——`EventCtx` 里没有"激活某个窗口"的原语，激活
    /// 只能由平台层在单例判定命中时代做。
    ///
    /// 多窗应用需要它的典型场景：子窗上有个动作，其界面在主窗里（"回到主界面"、
    /// 只挂在主窗上的对话框）。子窗此时若照常 `open_window`，主窗开着就会得到**第二个
    /// 主窗**——两棵树抢同一批 `Signal`，而这不会报任何错。
    ///
    /// 与 [`App::single_instance`] 不是一回事：那个管的是"同一个可执行文件只跑一个
    /// 进程"，这个管的是"同一个进程里只有一个这样的窗口"。
    ///
    /// 主窗按运行参数承载不同界面时，键要跟着分——同一个键指向了不同的界面，
    /// 后来者只会被激活到一个"看起来不对"的窗口上。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// App::new("设置", 900, 640).single_window("main");
    /// ```
    pub fn single_window(mut self, key: impl Into<String>) -> Self {
        self.cfg.single = Some(key.into());
        self
    }

    /// 窗口/应用图标。
    ///
    /// 各平台都只写这一行，但落点不同——这是系统模型的差异，不是实现偷懒：
    /// - **Windows**：`WM_SETICON` 设到窗口上，标题栏、Alt-Tab、任务栏各自取所需尺寸。
    ///   窗口类本身还会从 exe 资源里加载图标（打包工具注入的 `MAINICON`，或 `.rc` 烙入的
    ///   占位图），本方法覆盖它。
    /// - **macOS**：NSWindow 没有"窗口图标"这个概念，落到**应用级** Dock 图标上；
    ///   多窗口时最后设置的那个生效。
    /// - **Linux X11**：`_NET_WM_ICON` 设到窗口上。
    /// - **Linux 原生 Wayland**：合成器有 `xdg-toplevel-icon-v1`（KDE Plasma 6.1+ 等）时交给它；
    ///   没有时（GNOME、Deepin Treeland）任务栏与 Alt-Tab 只认与 [`Self::app_id`] 同名的
    ///   `.desktop` 里的 `Icon=`——由安装包装，或打开 [`Self::install_desktop_entry`] 让 windui
    ///   连图标一起写出。
    ///
    /// **尺寸由平台决定，不由调用方定死**：系统在不同场合要不同像素数（150% 缩放下
    /// 标题栏要 24、任务栏要 48；200% 下要 32 与 64），窗口在显示器之间拖动导致 DPI
    /// 变化时还会重画。传 [`brand_icon()`](crate::icon::brand_icon) 这类
    /// [`IconSource::Sized`](crate::icon::IconSource::Sized) 才吃得到这个待遇；
    /// 传一张 [`WindowIcon`](crate::icon::WindowIcon) 位图则退回"系统缩放"，高 DPI 下会糊。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// App::new("demo", 400, 300)
    ///     .icon(brand_icon())            // 内置品牌图标：天蓝底 + 白色对称 W，DPI 自适应
    ///     .content(Element::col())
    ///     .run();
    /// ```
    pub fn icon(mut self, icon: impl Into<crate::icon::IconSource>) -> Self {
        self.cfg.icon = Some(icon.into());
        self
    }

    /// 窗口背景色。命名与 `Element::bg` 统一。
    pub fn bg(mut self, c: Color) -> Self {
        self.cfg.bg = c;
        // 显式指定即固定：清屏色不再随主题热切换。
        self.bg_explicit = true;
        self
    }

    /// 禁止用户拖拽调整窗口大小（去掉 WS_THICKFRAME 和最大化按钮）。
    pub fn resizable(mut self, v: bool) -> Self {
        self.cfg.resizable = v;
        self
    }

    /// 窗口最小客户区尺寸（逻辑 dp）。限制用户不能把窗口缩到操作不到内容/按钮。
    pub fn min_size(mut self, w: i32, h: i32) -> Self {
        self.cfg.min_width = w;
        self.cfg.min_height = h;
        self
    }

    /// 窗口最大客户区尺寸（逻辑 dp，某轴给 0 = 该轴不限）。用户拖拽缩放时不能超过它，
    /// 最大化也受它约束。与 [`min_size`](Self::min_size) 对称；两者矛盾（某轴最大值小于
    /// 最小值）时以最小值为准——窗口宁可大于上限，也不能小到操作不到内容。
    /// 不可缩放（`resizable(false)`）的窗口忽略它。
    pub fn max_size(mut self, w: i32, h: i32) -> Self {
        self.cfg.max_width = w;
        self.cfg.max_height = h;
        self
    }

    /// 拖拽缩放时锁定**客户区**宽高比 `w:h`（如 `aspect_ratio(16, 9)`），分子分母任一为 0 即不锁。
    ///
    /// 只约束用户拖边 / 角的交互缩放；最大化、全屏、`App::new` 给的初始尺寸不受影响（初始尺寸
    /// 请自己按比例给）。适合有固有内容比例的应用：视频播放器、图片 / 地图查看器、画中画。
    /// 不可缩放（`resizable(false)`）的窗口忽略它。
    ///
    /// 平台：Windows 拦 `WM_SIZING`、X11 写 `WM_NORMAL_HINTS` 的比例提示（实际执行看窗口管理器，
    /// 主流 WM 都认）、macOS 用 `setContentAspectRatio:`；**Wayland 协议没有比例约束，该后端
    /// 忽略本项**。与 `min_size` / `max_size` 同时给时，比例修正之后各平台仍会按上下限钳制。
    pub fn aspect_ratio(mut self, w: u32, h: u32) -> Self {
        self.cfg.aspect_ratio = (w > 0 && h > 0).then_some((w, h));
        self
    }

    /// 输入法组合中按下鼠标时未上屏的串怎么处理，见 [`ImeInterrupt`](crate::platform::ImeInterrupt)。
    /// 默认 `Commit`：先上屏到原位置再处理点击。应用级设置，子窗沿用。
    pub fn ime_interrupt(mut self, p: crate::platform::ImeInterrupt) -> Self {
        self.cfg.ime_interrupt = p;
        self
    }

    /// 输入法组合串（拼音等未上屏的字）由框架画在文本框里，而不是系统的浮层。默认 `false`。
    ///
    /// 只影响 Windows：macOS / Linux 本来就是内联绘制。开启后组合串跟随控件的字体、颜色与
    /// 主题（深色主题下不再是白底浮层），候选窗仍由输入法自己画。个别输入法不理会「不要画
    /// 组合窗」的请求，会出现两份组合串——遇到这种输入法就保持关闭。应用级设置，子窗沿用。
    ///
    /// 开启后，经 TSF 的输入法配置的下划线线型、粗细与颜色会经 [`Preedit::spans`](crate::event::Preedit::spans)
    /// 交给控件照着画；读不到时退回默认画法。读 TSF 需要 COM：应用自己没在 UI 线程上初始化
    /// COM 的话，本库会把它初始化为单线程套间（STA，UI 线程的常规选择）。
    pub fn ime_inline(mut self, on: bool) -> Self {
        self.cfg.ime_inline = on;
        self
    }

    /// 强制动画全局开关：`true` = [`MotionLevel::Full`]、`false` = [`MotionLevel::Off`]，
    /// 无视系统设置。不调用时随系统（见 [`reduced_motion`](Self::reduced_motion)）。
    /// 关闭时所有补间瞬时收敛到终态、光标也不再闪（运行期也可改用 `anim::set_motion_level`）。
    ///
    /// [`MotionLevel::Full`]: crate::anim::MotionLevel::Full
    /// [`MotionLevel::Off`]: crate::anim::MotionLevel::Off
    pub fn animations(self, on: bool) -> Self {
        self.motion(if on {
            crate::anim::MotionLevel::Full
        } else {
            crate::anim::MotionLevel::Off
        })
    }

    /// 强制动效档位，无视系统设置。
    pub fn motion(mut self, level: crate::anim::MotionLevel) -> Self {
        self.cfg.motion = Some(level);
        self
    }

    /// 系统要求减弱动效时（Windows「显示动画」关、macOS「减弱动态效果」开、GNOME
    /// `enable-animations` 关）落到哪一档。默认 [`MotionLevel::Reduced`]：位移类过渡
    /// 瞬时到位，颜色与透明度渐变保留；想在这种情况下彻底静止就传 [`MotionLevel::Off`]，
    /// 想无视这项系统设置就传 [`MotionLevel::Full`]。
    ///
    /// 各平台"要求减弱"的来源不同，含义也略有出入：macOS 的「减弱动态效果」是纯无障碍
    /// 选项；Windows 的「显示动画」还会被「调整为最佳性能」一并关掉——这类用户要的往往是
    /// 安静而不只是不晃，面向他们的应用可以传 `Off`。
    ///
    /// 被 [`motion`](Self::motion) / [`animations`](Self::animations) 的强制档位覆盖。
    ///
    /// [`MotionLevel::Reduced`]: crate::anim::MotionLevel::Reduced
    /// [`MotionLevel::Off`]: crate::anim::MotionLevel::Off
    /// [`MotionLevel::Full`]: crate::anim::MotionLevel::Full
    pub fn reduced_motion(mut self, level: crate::anim::MotionLevel) -> Self {
        self.cfg.reduced_motion = level;
        self
    }

    /// 窗口居中显示。
    pub fn centered(mut self) -> Self {
        self.cfg.centered = true;
        self
    }

    /// 把主窗外框左上角放在屏幕坐标 `(x, y)`，优先于 [`centered`](Self::centered)。
    ///
    /// 单位与原点跟着平台走——坐标多来自全局钩子、系统光标位置这类平台来源，原样传进来
    /// 即可，不再二次换算：
    ///
    /// - **Windows**：物理像素，原点在主屏左上；副屏在主屏左侧 / 上方时可为负。
    /// - **X11**：物理像素，原点在虚拟桌面（根窗口）左上，恒非负。
    /// - **macOS**：点，原点在主屏左上、y 向下（框架换算 AppKit 的左下原点）。带标题栏的
    ///   窗口会被系统挪到菜单栏以下。
    /// - **Wayland**：协议不允许应用定位顶层窗口，忽略。
    ///
    /// 框架不做钳制——落在哪块屏、允许溢出多少只有应用知道。
    pub fn position(mut self, x: i32, y: i32) -> Self {
        self.cfg.position = Some((x, y));
        self
    }

    /// 不在任务栏占按钮（默认 false）。用于托盘常驻应用的浮窗、覆盖层、悬浮工具条——
    /// 它们不该和正经窗口并列在任务栏上。
    ///
    /// - **Windows**：`WS_EX_TOOLWINDOW`，同时退出 Alt+Tab。带系统标题栏的窗口会换成工具窗
    ///   的窄标题栏（无图标），故多与 [`frameless`](Self::frameless) 一起用。
    /// - **X11**：`_NET_WM_STATE_SKIP_TASKBAR`，连同工作区分页器（pager）里也不显示
    ///   （`SKIP_PAGER`）。
    /// - **macOS**：没有窗口级的任务栏按钮（Dock 图标是应用级的），改为退出「窗口」菜单
    ///   与 ⌘\` 窗口轮换，是同一意图在这个平台上的最近对应。
    /// - **Wayland**：没有对应协议，忽略。
    ///
    /// 不进任务栏的窗口最小化之后无处还原，故没设 [`hide_on_minimize`](Self::hide_on_minimize)
    /// 时不提供最小化：Windows 去掉最小化按钮、X11 报为不可最小化，自绘标题栏的最小化按钮
    /// 随能力位隐藏。
    pub fn skip_taskbar(mut self, on: bool) -> Self {
        self.cfg.skip_taskbar = on;
        self
    }

    /// 窗口置顶（默认 false）：浮在其他应用的普通窗口之上，用于迷你条、贴图、悬浮球。
    /// 运行期切换用 [`EventCtx::set_always_on_top`](crate::core::EventCtx::set_always_on_top)。
    ///
    /// - **Windows**：`WS_EX_TOPMOST`；运行期 `SetWindowPos(HWND_TOPMOST / HWND_NOTOPMOST)`。
    /// - **X11**：`_NET_WM_STATE_ABOVE`，隐藏再唤起后补回。
    /// - **macOS**：窗口层级 `NSFloatingWindowLevel`。
    /// - **Wayland**：没有对应协议，忽略。
    pub fn always_on_top(mut self, on: bool) -> Self {
        self.cfg.always_on_top = on;
        self
    }

    /// 无边框窗口自画 1px 外框的取色策略（默认 [`WindowOutline::Auto`]）。
    ///
    /// 只对平台需要宿主自己画外框的窗口生效：Windows 10 的无边框窗口（默认仿 Windows 11，
    /// 失活灰、激活取系统强调色）与 Linux 的无边框窗口（默认取主题边框色）。要跟着应用主题走
    /// 用 [`WindowOutline::Theme`]，要指定颜色用 [`WindowOutline::Color`]，不要这圈线用
    /// [`WindowOutline::Off`]——比如窗口贴着任务栏、外框压在接缝上看着像两根线。
    ///
    /// 常驻应用（`run_resident`）的窗口都由 [`Window`] 建，请在 [`Window::window_outline`] 上设；
    /// 这里的设置只作用于 `App::run` 的主窗。
    ///
    /// [`WindowOutline::Auto`]: crate::platform::WindowOutline::Auto
    /// [`WindowOutline::Theme`]: crate::platform::WindowOutline::Theme
    /// [`WindowOutline::Color`]: crate::platform::WindowOutline::Color
    /// [`WindowOutline::Off`]: crate::platform::WindowOutline::Off
    pub fn window_outline(mut self, o: crate::platform::WindowOutline) -> Self {
        self.cfg.window_outline = o;
        self
    }

    /// 无边框窗口的圆角（默认 [`WindowCorner::Round`]）。**只在 Windows 11 生效**——那里的
    /// 圆角由 DWM 画；其余平台忽略。窗口要贴着工作区边缘（停靠、侧栏式小工具）时选
    /// [`WindowCorner::Square`]，否则四角被切掉会露出桌面。
    ///
    /// 与 [`window_outline`](Self::window_outline) 配合：`WindowOutline::Off` 在 Windows 11
    /// 上同时去掉 DWM 画的那道 1px 边框（见其文档）。
    ///
    /// 常驻应用请在 [`Window::window_corner`] 上设；这里只作用于 `App::run` 的主窗。
    ///
    /// [`WindowCorner::Round`]: crate::platform::WindowCorner::Round
    /// [`WindowCorner::Square`]: crate::platform::WindowCorner::Square
    pub fn window_corner(mut self, c: crate::platform::WindowCorner) -> Self {
        self.cfg.window_corner = c;
        self
    }

    /// 选择渲染后端。默认 [`Renderer::Software`]。
    ///
    /// - [`Renderer::Auto`]：GPU（Direct2D）优先，设备建不起来时自动回退软光栅。
    /// - [`Renderer::Software`]：强制软光栅，内存敏感场景用。
    /// - [`Renderer::Gpu`]：强制 GPU，拿不到就报错终止（测试与排障用）。
    ///
    /// GPU 路径按平台取最合适的实现：Windows 走 Direct2D（ClearType 子像素混合由
    /// D2D 直接完成，是更正统的一条）；macOS 走 wgpu/Metal（需开 `gpu` feature，
    /// 文字仍由 Core Text 光栅、GPU 只合成，观感与软路径一致）。环境变量
    /// `WINDUI_D2D`（Windows）/`WINDUI_GPU`（macOS）可在运行时强制或禁用，
    /// 便于排障与验证回退路径。
    pub fn renderer(mut self, r: Renderer) -> Self {
        self.cfg.renderer = r;
        self
    }

    /// 像素对齐策略（默认 [`PixelSnap::Edges`](crate::render::PixelSnap)）：非整数缩放下
    /// 矩形与横竖线的边是否吸到物理像素上（裁剪区不受它管，始终取整）。进程级设置，所有窗口、所有后端共用，
    /// 当场生效（同 [`crate::render::set_pixel_snap`]）。
    pub fn pixel_snap(self, mode: crate::render::PixelSnap) -> Self {
        crate::render::set_pixel_snap(mode);
        self
    }

    /// 设置主题（默认使用内置默认主题）。窗口背景未显式设置时随主题 palette.bg。
    ///
    /// 主题会**当场**装进当前线程，而不是等到 `run()`。因为一部分组合子
    /// （`Element::field` / `card` / `badge` / `tag_field` / `dialog_panel` 等）在
    /// **构造期**就要读主题定尺寸和颜色，若等到 `run()` 才装，它们读到的是默认主题，
    /// 自定义主题里的行高、圆角、徽章色会静默失效——编译通过、也不报错，只是没生效。
    ///
    /// 因此控件树须在本方法**之后**构造。链式写法天然满足
    /// （`App::new(..).theme(t).content(build_ui())`：参数在 `.theme(t)` 之后才求值）；
    /// 若先把树建进变量再传，请把建树挪到 `.theme(t)` 之后，或自行先调
    /// [`theme::set_current`](crate::theme::set_current)。
    pub fn theme(mut self, t: Theme) -> Self {
        // 尊重 App::bg 的显式指定：`.bg(c).theme(t)` 与 `.theme(t).bg(c)` 结果一致。
        if !self.bg_explicit {
            self.cfg.bg = t.palette.bg;
        }
        let rc = Rc::new(t.clone());
        // 已有运行期句柄时同步初值，保证 theme()/theme_handle() 任意调用序结果一致。
        if let Some(h) = &self.theme_src {
            *h.inner.borrow_mut() = rc.clone();
        }
        crate::theme::set_current(rc);
        self.theme = Some(t);
        self
    }

    /// 获取运行期主题句柄（多次调用返回同一共享源的克隆）。把它克隆进控件回调，
    /// 调 `set(theme)` 即可在窗口内热切换暗/亮主题，下一帧整树跟随刷新。
    /// 托盘的运行期句柄：造好之后仍能改托盘图标的属性（当前是提示文字）。
    ///
    /// 与 [`Self::theme_handle`] / [`Self::hotkey_handle`] 并列。取句柄**不要求**先
    /// 调过 [`Self::tray`]——链式构建里两者的先后是调用方的自由，而没装托盘时意图
    /// 只是被丢弃（见 `TrayHandle::set_tooltip`）。
    pub fn tray_handle(&mut self) -> crate::platform::TrayHandle {
        crate::platform::TrayHandle::new()
    }

    /// 窗口标题，收 [`TextContent`](crate::ui::TextContent)：于是它能绑信号、也能是
    /// 一条待翻译消息，**两种都随值变化自动重发给系统**。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// let app = App::new("占位", 400, 300).title(t!("app.title"));   // 换语言即改标题
    /// let doc = signal(String::from("未命名"));
    /// let app2 = App::new("占位", 400, 300).title(doc);              // 写信号即改标题
    /// ```
    ///
    /// 与 [`App::new`] 的第一个参数并存：那个是**建窗时**的标题（平台在窗口出现前就要
    /// 一个字符串），本修饰符是**此后**的来源。只写 `App::new` 的应用行为完全不变。
    ///
    /// 子窗口用 [`Window::title`](crate::app::Window::title)，机制完全相同。
    pub fn title(mut self, title: impl Into<crate::ui::TextContent>) -> Self {
        let t = title.into();
        // 建窗那一刻也用它：否则窗口会先闪一下 `App::new` 给的占位标题。
        self.cfg.title = t.resolve().into_owned();
        self.title_src = Some(t);
        self
    }

    /// 装载多语言译文目录（见 [`Locales`](crate::i18n::Locales)）。
    ///
    /// 不调用它也能跑：框架自带文案（`windui.*`）有内置的中英两份兜底，应用自己的 key
    /// 则全部 miss。默认语言是 `zh-CN`——**不跟随系统**，要跟随得在 `Locales` 上显式写
    /// [`Initial::System`](crate::i18n::Initial::System)。理由见该枚举的文档。
    ///
    /// ```ignore
    /// // ignore：`include_str!` 的路径相对源文件解析，doctest 里取不到。
    /// // 这套 API 的编译核验在 `examples/i18n.rs`。
    /// # use windui::prelude::*;
    /// let app = App::new("Demo", 400, 300).locales(
    ///     Locales::builder()
    ///         .embed(include_str!("../i18n/zh-CN.toml"))
    ///         .load_dir("i18n")
    ///         .build(),
    /// );
    /// ```
    #[cfg(feature = "i18n")]
    pub fn locales(self, locales: crate::i18n::Locales) -> Self {
        crate::i18n::install(locales);
        self
    }

    /// 运行期语言句柄：克隆进控件回调，`set("en")` 即热切换，下一帧整树跟随。
    ///
    /// 与 [`Self::theme_handle`] 并列，但**取它不要求先调 [`Self::locales`]**——语言状态
    /// 在线程局部里，句柄自己不持有任何东西（见 [`LocaleHandle`](crate::i18n::LocaleHandle)）。
    #[cfg(feature = "i18n")]
    pub fn locale_handle(&mut self) -> crate::i18n::LocaleHandle {
        crate::i18n::LocaleHandle::new()
    }

    pub fn theme_handle(&mut self) -> ThemeHandle {
        let init = Rc::new(self.theme.clone().unwrap_or_default());
        self.theme_src
            .get_or_insert_with(|| ThemeHandle::new(init))
            .clone()
    }

    /// 截屏模式：渲染一帧存 PNG 后退出。常用于自动化验证。
    pub fn screenshot(mut self, path: impl Into<PathBuf>) -> Self {
        self.cfg.screenshot = Some(path.into());
        self
    }

    /// **常驻应用**（[`resident`](Self::resident) / [`run_resident`](Self::run_resident)）
    /// 的截图目标：截屏模式下渲染这个窗口，而不是那个并不存在的主窗。
    ///
    /// 没有它时常驻应用**截不出任何东西**：截屏走的是主窗那份配置与控件树
    /// （`platform::run` 在建窗之前就分叉去离屏渲染了），而常驻模式两样都没有——尺寸是
    /// `0×0`、内容是个空 handler，出来的是一张空图。而离屏截图恰恰是这类应用最依赖的
    /// 验证手段：它平时藏在托盘里，界面是热键唤出来的，自动化里没有"主窗"可截。
    ///
    /// 传的就是托盘 / 热键回调里 `open_window` 用的那一份 [`Window`]，请让它们出自
    /// **同一个工厂函数**——两处各写一份的话，截图验的就不再是用户看到的那个界面，
    /// 而这种偏差恰恰是截图验证最不该有的。
    ///
    /// 与截屏参数的关系：[`screenshot_from_args`](Self::screenshot_from_args) 解析出的
    /// 路径、`--scale`、合成的点击与按键照常生效；`--size` 给了就压过这个窗口自己的
    /// 尺寸（并放开 `min_size`，语义同非常驻路径），没给就用它声明的尺寸。
    ///
    /// 非常驻应用忽略本项（那时主窗才是截图对象）。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// fn main_window() -> WindowRequest {
    ///     Window::new("查词", 920, 620)
    ///         .single("main")
    ///         .content(|| Element::col().fill())
    /// }
    /// App::resident("查词")
    ///     .tray(Tray::new().menu(vec![
    ///         TrayMenuItem::item("查询", |ctx| ctx.open_window(main_window())),
    ///         TrayMenuItem::item("退出", |ctx| ctx.quit()),
    ///     ]))
    ///     .screenshot_window(main_window())
    ///     .screenshot_from_args()
    ///     .run_resident();
    /// ```
    pub fn screenshot_window(mut self, req: crate::event::WindowRequest) -> Self {
        self.screenshot_window = Some(req);
        self
    }

    /// **常驻应用**启动时就建出来的窗口：进消息循环之前建一次，此后与托盘 / 热键开的
    /// 窗口毫无分别（关掉即销毁，再开是新的一个）。
    ///
    /// 它补的是常驻模式与 `run()` 之间那个真实的缺口：常驻是「启动后桌面上什么都没有」，
    /// 而这类工具**并非任何时候都该如此**——开机自启时不弹窗口是体贴，用户刚刚**双击了
    /// 图标**却什么也不出现则是故障。判据在应用手里（通常是命令行开关），故这里给的是
    /// 一个按需调用的构建项，而不是又一个模式。
    ///
    /// 与 [`start_hidden`](Self::start_hidden) 正好相反：那个是"有主窗但先不显示"，
    /// 这个是"本没有窗口，先开一个"——常驻模式下前者无对象可藏。
    ///
    /// 请与托盘 / 热键回调用**同一个工厂函数**造这份 [`Window`]，理由同
    /// [`screenshot_window`](Self::screenshot_window)：那是同一个界面，不该有两份写法。
    /// 给它一个 [`Window::single`] 键，用户随后点托盘就会激活这一个，而不是再开一个。
    ///
    /// 非常驻应用忽略本项（那时主窗就是启动时的那个窗口）。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # fn main_window() -> WindowRequest { Window::new("查词", 480, 320).single("main").content(|| Element::col().fill()) }
    /// # let tray = Tray::new();
    /// # let launched_for_tray = false;
    /// let mut app = App::resident("查词").tray(tray);
    /// // 开机自启收进托盘，手动双击照常显示窗口。
    /// if !launched_for_tray {
    ///     app = app.start_window(main_window());
    /// }
    /// app.run_resident();
    /// ```
    pub fn start_window(mut self, req: crate::event::WindowRequest) -> Self {
        self.start_window = Some(req);
        self
    }

    /// 从命令行解析截屏相关参数。
    ///
    /// 支持：`--screenshot <path>`、`--scale <f>`（高 DPI）、`--size W H`、
    /// `--renderer <auto|software|gpu>`，以及截屏前合成的交互
    /// `--click X Y` / `--rclick X Y` / `--drag X0 Y0 X1 Y1` / `--hover X Y` /
    /// `--type <text>` / `--key <name>`，以及取过渡中间帧的 `--anim-at <ms>`。
    pub fn screenshot_from_args(self) -> Self {
        let args: Vec<String> = std::env::args().collect();
        self.screenshot_args(&args)
    }

    /// 从任意参数序列解析（[`screenshot_from_args`](Self::screenshot_from_args) 用进程
    /// 参数调用它）。
    ///
    /// 独立成方法是为了**可测**：直接读 `std::env::args()` 的话，"`--size` 有没有把
    /// `min_size` 的下限一并放开"这类断言只能靠真起一个进程传参才验得了，进不了单测。
    fn screenshot_args(mut self, args: &[String]) -> Self {
        if let Some(i) = args.iter().position(|a| a == "--screenshot") {
            if let Some(p) = args.get(i + 1) {
                self.cfg.screenshot = Some(PathBuf::from(p));
            }
        }
        if let Some(i) = args.iter().position(|a| a == "--scale") {
            if let Some(v) = args.get(i + 1).and_then(|s| s.parse::<f32>().ok()) {
                self.cfg.screenshot_scale = v;
            }
        }
        // --rclick X Y：截屏前在逻辑坐标 (X,Y) 合成右键，验证右键菜单等交互视觉。
        if let Some(i) = args.iter().position(|a| a == "--rclick") {
            if let (Some(x), Some(y)) = (
                args.get(i + 1).and_then(|s| s.parse::<i32>().ok()),
                args.get(i + 2).and_then(|s| s.parse::<i32>().ok()),
            ) {
                self.cfg.screenshot_rclick = Some((x, y));
            }
        }
        // --click X Y / --click-on <文字>：截屏前合成左键单击，验证下拉展开等交互视觉。
        // 可重复出现、两种写法可混用，按写的顺序回放（如展开复选菜单后连点两个开关，
        // 验证菜单不关）。`--click-on` 按回放到那一步时界面上画着的字找位置，不用量坐标，
        // 内容重排后也不会指错控件。
        for (i, a) in args.iter().enumerate() {
            match a.as_str() {
                "--click" => {
                    if let (Some(x), Some(y)) = (
                        args.get(i + 1).and_then(|s| s.parse::<i32>().ok()),
                        args.get(i + 2).and_then(|s| s.parse::<i32>().ok()),
                    ) {
                        self.cfg
                            .screenshot_clicks
                            .push(platform::ScreenshotClick::At(x, y));
                    }
                }
                "--click-on" => match args.get(i + 1) {
                    Some(t) if !t.trim().is_empty() => self
                        .cfg
                        .screenshot_clicks
                        .push(platform::ScreenshotClick::On(t.clone())),
                    _ => {
                        eprintln!("[windui] --click-on 需要一段文字（如 --click-on 保存），已忽略")
                    }
                },
                _ => {}
            }
        }
        // --dump-tree：截屏后把控件树打印到标准输出，查「现在界面上有什么、在哪」。
        if args.iter().any(|a| a == "--dump-tree") {
            self.cfg.screenshot_dump_tree = true;
        }
        // --drag X0 Y0 X1 Y1：截屏前合成一次左键拖拽，验证划选高亮这类拖出才成立的视觉。
        if let Some(i) = args.iter().position(|a| a == "--drag") {
            let n = |k: usize| args.get(i + k).and_then(|s| s.parse::<i32>().ok());
            if let (Some(x0), Some(y0), Some(x1), Some(y1)) = (n(1), n(2), n(3), n(4)) {
                self.cfg.screenshot_drag = Some((x0, y0, x1, y1));
            }
        }
        // --hover X Y：截屏前在 (X,Y) 合成悬停并等待超过提示延时，验证 tooltip 等悬停视觉。
        if let Some(i) = args.iter().position(|a| a == "--hover") {
            if let (Some(x), Some(y)) = (
                args.get(i + 1).and_then(|s| s.parse::<i32>().ok()),
                args.get(i + 2).and_then(|s| s.parse::<i32>().ok()),
            ) {
                self.cfg.screenshot_hover = Some((x, y));
            }
        }
        // --anim-at N：合成交互之后不等动画收尾，而是截"过渡开始后第 N 毫秒"那一帧。
        // 真实时钟下中间帧不可复现（取决于机器快慢），钉住时钟才进得了视觉回归。
        // 只作用于主窗；合成交互开出的子窗照旧截终态。
        if let Some(i) = args.iter().position(|a| a == "--anim-at") {
            match args.get(i + 1).and_then(|s| s.parse::<u64>().ok()) {
                Some(v) => self.cfg.screenshot_anim_at = Some(v),
                // 解析不出就截终态——与没加这个参数一模一样，不说一声就分不出来。
                None => eprintln!(
                    "[windui] --anim-at 需要一个毫秒整数（如 --anim-at 80），已忽略：{:?}",
                    args.get(i + 1)
                ),
            }
        }
        // --size W H：覆盖 App::new 的窗口尺寸，**并把 min_size 的下限一并放开**——
        // 要测的正是下限处的表现，若还受 min_size 钳制就永远截不到"最小尺寸下布局
        // 是否还成立"这张图。此前尺寸写死在代码里，这类验证只能改代码重编译。
        if let Some(i) = args.iter().position(|a| a == "--size") {
            let n = |k: usize| args.get(i + k).and_then(|v| v.parse::<i32>().ok());
            if let (Some(w), Some(h)) = (n(1), n(2)) {
                if w > 0 && h > 0 {
                    self.cfg.width = w;
                    self.cfg.height = h;
                    self.cfg.min_width = 0;
                    self.cfg.min_height = 0;
                    self.cfg.max_width = 0;
                    self.cfg.max_height = 0;
                }
            }
        }
        // --type <text> / --key <name>：截屏前合成键盘输入，按序回放。
        //
        // 没有它时缺什么：截图路径此前只有指针（--click/--rclick/--drag/--hover），于是
        // 任何"输入中"的界面状态都截不到图——补全浮层、候选高亮、焦点落在哪，全都只能
        // 靠人眼在真机上看。键盘通路本身（autofocus/on_submit/on_nav_key）尤其需要它，
        // 否则那条路是唯一没有视觉回归覆盖的核心交互。
        //
        // 两者与 --click 一样可重复、按出现顺序回放，且**混合排序**：
        // `--type ab --key Enter --type c` 严格按写的顺序来。
        for (i, a) in args.iter().enumerate() {
            match a.as_str() {
                "--type" => {
                    if let Some(t) = args.get(i + 1) {
                        self.cfg
                            .screenshot_keys
                            .push(platform::ScreenshotKey::Text(t.clone()));
                    }
                }
                "--key" => {
                    if let Some(spec) = args.get(i + 1) {
                        match parse_key_spec(spec) {
                            Some(ev) => {
                                self.cfg.screenshot_keys.push(platform::ScreenshotKey::Key(ev));
                                // `--key alt` 是"单击 Alt"：判定看的是松开那一下（见 `Key::Alt`）。
                                if ev.key == crate::event::Key::Alt {
                                    self.cfg.screenshot_keys.push(platform::ScreenshotKey::Key(
                                        crate::event::KeyEvent {
                                            pressed: false,
                                            ..ev
                                        },
                                    ));
                                }
                            }
                            None => eprintln!(
                                "[windui] 无法识别的 --key {spec}（可用 Enter/Escape/Tab/Up/Down/Left/Right/Home/End/PageUp/PageDown/Insert/Backspace/Delete/Space/F1–F12/Menu/Alt/Numpad+-*/，可加 ctrl+ / shift+ / alt+ / meta+ 前缀），已跳过"
                            ),
                        }
                    }
                }
                _ => {}
            }
        }
        // --renderer <auto|software|gpu>：选渲染后端，便于同一个 example 出软/硬两份
        // 截图做比对。`gpu` 拿不到 GPU 时报错终止，正是为了让比对结论可信——静默回退
        // 会让人拿两张软渲染图得出"软硬一致"。
        if let Some(v) = args
            .iter()
            .position(|a| a == "--renderer")
            .and_then(|i| args.get(i + 1))
        {
            match v.as_str() {
                "auto" => self.cfg.renderer = Renderer::Auto,
                "software" | "soft" => self.cfg.renderer = Renderer::Software,
                "gpu" => self.cfg.renderer = Renderer::Gpu,
                other => eprintln!(
                    "[windui] 无法识别的 --renderer {other}（可选 auto|software|gpu），沿用默认"
                ),
            }
        }
        // --accelerated：保留的旧写法，等价于 `--renderer auto`。
        if args.iter().any(|a| a == "--accelerated") {
            self.cfg.renderer = Renderer::Auto;
        }
        self
    }

    /// 底层渲染回调（无控件树时使用）。
    pub fn on_render(
        mut self,
        f: impl FnMut(&mut dyn crate::render::RenderTarget, Size) + 'static,
    ) -> Self {
        self.render = Some(Box::new(f));
        self
    }

    /// 设置控件树根（常规入口）。
    pub fn content(mut self, root: Element) -> Self {
        self.content = Some(root);
        self
    }

    /// 注册全局热键：应用无焦点、窗口隐藏时亦可触发。可多次调用注册多个。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// App::new("查词", 480, 360)
    ///     .start_hidden()
    ///     .hotkey(Hotkey::new(Key::Char('D')).ctrl().alt(), |ctx| ctx.show_window())
    ///     .run();
    /// ```
    ///
    /// 回调拿到的 [`HotkeyCtx`](crate::event::HotkeyCtx) **只能声明窗口操作意图**，
    /// 拿不到窗口句柄——回调在平台层持有窗口状态借用期间执行，直接调 OS 窗口 API 会
    /// 同步重入消息处理并造成 `&mut` 别名（见 `AGENTS.md` 铁律 6）。
    ///
    /// **注册可能失败且不报错**：热键是全局独占资源，组合被其他程序占用时系统会拒绝，
    /// 此时该热键静默失效、其余热键与应用本身不受影响。这是刻意的——为一个热键冲突
    /// 让整个应用起不来是不可接受的。
    ///
    /// **平台**：Windows 走 `RegisterHotKey`，macOS 走 Carbon `RegisterEventHotKey`
    /// （两者都不需要用户授权）。语义一致：全局生效、组合被占用则该热键静默失效、
    /// 运行期可经 [`HotkeyHandle`] 改绑与启停。Linux X11 后端走根窗口 `GrabKey`。
    ///
    /// **原生 Wayland**（`WINDUI_BACKEND=wayland`）协议不许应用抓全局按键，走
    /// xdg-desktop-portal 的 GlobalShortcuts，语义有三处不同：
    /// - 需要 [`App::app_id`] 且系统里装有 `<app_id>.desktop`（门户凭它认应用，没有就拒绝；
    ///   可用 [`App::install_desktop_entry`] 让 windui 补一个），否则热键不注册并打印原因。
    /// - 首次启动时桌面弹授权框列出各热键，用户批准后才生效、此后记住。这里给的组合只是
    ///   **建议**，最终用哪个组合由用户定（系统设置里可改）；描述文字用
    ///   [`App::hotkey_named`] 给。
    /// - [`HotkeyHandle::set`] 改不了组合（打印提示），`set_enabled(false)` 只是不再调用回调。
    ///
    /// 门户按注册顺序给各热键编号（`hotkey-0`、`hotkey-1`…）记住用户的选择，**调整注册顺序
    /// 会让已保存的组合对错热键**——增加热键请加在末尾。
    pub fn hotkey(
        mut self,
        hotkey: crate::event::Hotkey,
        callback: impl FnMut(&mut crate::event::HotkeyCtx) + 'static,
    ) -> Self {
        self.cfg.hotkeys.push(platform::HotkeyBinding {
            hotkey,
            callback: Box::new(callback),
            description: None,
        });
        self
    }

    /// 同 [`Self::hotkey`]，另带一段给用户看的用途说明（如「显示 / 隐藏主窗口」）。
    ///
    /// 只有原生 Wayland 用得上：GNOME / KDE 的授权框与系统设置页按它列出热键，不给时
    /// 显示组合键文字。其它平台忽略描述，行为与 `hotkey` 完全相同。
    pub fn hotkey_named(
        mut self,
        description: impl Into<String>,
        hotkey: crate::event::Hotkey,
        callback: impl FnMut(&mut crate::event::HotkeyCtx) + 'static,
    ) -> Self {
        self.cfg.hotkeys.push(platform::HotkeyBinding {
            hotkey,
            callback: Box::new(callback),
            description: Some(description.into()),
        });
        self
    }

    /// 注册全局热键并返回**运行期句柄**（改绑/启停即时生效，无需重启）。
    /// 语义同 [`Self::hotkey`]（注册失败静默、回调只声明意图）；句柄克隆进
    /// 控件回调，设置页"修改热键"场景用它：
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # let mut app = App::new("demo", 320, 200);
    /// let hk = app.hotkey_handle(Hotkey::new(Key::Char('D')).ctrl().alt(), |ctx| ctx.show_window());
    /// // 之后某个按钮回调里：hk.set(Hotkey::new(Key::Char('J')).ctrl());
    /// ```
    pub fn hotkey_handle(
        &mut self,
        hotkey: crate::event::Hotkey,
        callback: impl FnMut(&mut crate::event::HotkeyCtx) + 'static,
    ) -> HotkeyHandle {
        self.push_hotkey_handle(None, hotkey, Box::new(callback))
    }

    /// 同 [`Self::hotkey_handle`]，另带用途说明（见 [`Self::hotkey_named`]）。
    pub fn hotkey_handle_named(
        &mut self,
        description: impl Into<String>,
        hotkey: crate::event::Hotkey,
        callback: impl FnMut(&mut crate::event::HotkeyCtx) + 'static,
    ) -> HotkeyHandle {
        self.push_hotkey_handle(Some(description.into()), hotkey, Box::new(callback))
    }

    fn push_hotkey_handle(
        &mut self,
        description: Option<String>,
        hotkey: crate::event::Hotkey,
        callback: Box<dyn FnMut(&mut crate::event::HotkeyCtx)>,
    ) -> HotkeyHandle {
        let id = self.cfg.hotkeys.len();
        self.cfg.hotkeys.push(platform::HotkeyBinding {
            hotkey,
            callback,
            description,
        });
        HotkeyHandle {
            id,
            queue: self.hotkey_ops.clone(),
        }
    }

    /// 改名为 [`App::hotkey_handle`]。
    #[deprecated(
        since = "0.12.0",
        note = "改名为 `hotkey_handle`：返回运行期句柄的方法统一叫 `*_handle`（对齐 App::theme_handle），`_rc` 既非 Rc 又与「绑信号」用的 `_rc` 撞义"
    )]
    pub fn hotkey_rc(
        &mut self,
        hotkey: crate::event::Hotkey,
        callback: impl FnMut(&mut crate::event::HotkeyCtx) + 'static,
    ) -> HotkeyHandle {
        self.hotkey_handle(hotkey, callback)
    }

    /// 启动即隐藏：窗口创建后不显示，等托盘点击或全局热键唤起。
    ///
    /// 常驻托盘类应用用此项避免启动时闪一下窗口。
    ///
    /// # Panics
    ///
    /// debug 期，若既无托盘图标也无全局热键则 panic：那样用户将**永远无法唤起窗口**，
    /// 只能从任务管理器结束进程。这几乎总是误用而非有意为之。
    pub fn start_hidden(mut self) -> Self {
        self.cfg.start_hidden = true;
        self
    }

    /// 关闭请求转为隐藏窗口：按 ESC 或点标题栏关闭按钮时**隐藏而非退出进程**。
    ///
    /// 常驻托盘类应用用此项——用户的「关闭」意思通常是「收起来」，不是「杀掉它」。
    /// 真正的退出留给托盘右键菜单（`TrayMenuItem::item("退出", |ctx| ctx.quit())`）。
    ///
    /// 优先级低于既有拦截链：先关最顶层对话框，再问 [`Self::on_close_request`]；
    /// 只有拦截器放行后才轮到本项决定「关还是隐」。因此「有未保存数据时弹提示」与
    /// 「关闭即隐藏」可以并存。
    ///
    /// # Panics
    ///
    /// debug 期，若既无托盘图标也无全局热键则 panic：窗口一旦被隐藏就再也无法唤起。
    /// 最小化转为隐藏窗口：窗口从任务栏消失，只留托盘图标。
    ///
    /// 与 [`hide_on_close`](Self::hide_on_close) 并列，管的是另一颗按钮。二者都开着
    /// 才是常见的托盘应用形态：最小化收起来、关闭也收起来，真退出走托盘菜单。
    ///
    /// 实现上是**最小化发生之后再隐藏**，不是拦下最小化：最小化的来源不止自绘标题栏
    /// 那颗按钮，还有系统标题栏、任务栏点击、Win+Down、Alt+Space 菜单。拦请求只堵得住
    /// 第一种，而"收进托盘"是应用级语义，哪条路进来都该一样。代价是会闪一下最小化
    /// 动画——Windows 上的托盘应用普遍如此。
    ///
    /// # Panics
    ///
    /// debug 期，若既无托盘图标也无全局热键则 panic：窗口一旦被隐藏就再也无法唤起，
    /// 同 [`start_hidden`](Self::start_hidden)。
    pub fn hide_on_minimize(mut self) -> Self {
        self.hide_on_minimize = true;
        self
    }

    pub fn hide_on_close(mut self) -> Self {
        self.hide_on_close = true;
        self
    }

    /// ESC 在**没有浮层 / 对话框可收**时是否关闭窗口（默认 `true`）。
    ///
    /// 默认行为是：ESC 先收最顶层的锚定浮层，再关最顶层的对话框，都没有时按「关闭请求」
    /// 走——问 [`on_close_request`](Self::on_close_request)、按 [`hide_on_close`](Self::hide_on_close)
    /// 决定关还是隐。对只有一个主窗的应用，这等于**按一下 ESC 就退出**。设为 `false` 后 ESC 仍然
    /// 收浮层、关对话框，但不再触碰窗口本身；要用 ESC 做别的事照旧写 [`on_shortcut`](Self::on_shortcut)。
    ///
    /// 与 `on_close_request` 的区别：后者拦的是**所有**关闭请求（点 × 也算），语义是「能不能关」；
    /// 这里只管 ESC 这一个键的兜底，点 × 与 `ctx.request_close()` 不受影响。
    ///
    /// 常驻应用（`run_resident`）的窗口都由 [`Window`] 建，请在 [`Window::escape_closes_window`]
    /// 上设；这里只作用于 `App::run` 的主窗。
    pub fn escape_closes_window(mut self, on: bool) -> Self {
        self.escape_closes_window = on;
        self
    }

    /// 配置系统托盘图标（图标 + 提示 + 左键/双击 + 原生右键菜单）。
    /// 窗口创建后安装，窗口销毁时自动清理。截屏模式下忽略。
    pub fn tray(mut self, tray: platform::Tray) -> Self {
        self.cfg.tray = Some(tray);
        self
    }

    /// 无标题栏窗口（自定义标题栏）：去掉系统标题栏，客户区铺满整窗，
    /// 保留 Aero 吸附/阴影/缩放。用 `Element::window_drag()` 标记拖动区、
    /// `Element::window_button(...)` 放最小化/最大化/关闭按钮。
    ///
    /// Windows 上**可缩放**的窗口有系统最小尺寸（`SM_CXMIN` / `SM_CYMIN`，100% 缩放下约
    /// 36 高），比它矮的无边框条（如 30 高的工具条）须同时 `.resizable(false)`，否则会被撑高。
    pub fn frameless(mut self) -> Self {
        self.cfg.frameless = true;
        self
    }

    /// 自绘标题栏的拖动区右键是否弹出**窗口系统菜单**（还原/最小化/最大化/关闭）。
    /// 默认开启，仅 [`frameless`](Self::frameless) 窗口有意义。
    ///
    /// 三档取舍：什么都不写就有；想在系统菜单基础上加自己的项，在拖动区节点上写
    /// `on_context_menu` 并拼进 [`system_menu_items`](crate::event::system_menu_items)
    /// （用户菜单优先，宿主不再插手）；整个不要才关掉它。
    pub fn system_menu(mut self, on: bool) -> Self {
        self.cfg.system_menu = on;
        self
    }

    /// 右键菜单何时弹出：[`Auto`](crate::event::ContextMenuTrigger::Auto)（默认）随平台——
    /// Windows 松开时弹，macOS / Linux 按下时弹；也可固定为 `Press` 或 `Release`。
    /// 只管右键菜单（输入框编辑菜单、`on_context_menu`、标题栏系统菜单）。
    pub fn context_menu_trigger(mut self, t: crate::event::ContextMenuTrigger) -> Self {
        self.cfg.menu_trigger = t;
        self
    }

    /// 应用标识，反向域名形式（如 `"io.github.me.MyApp"`），应与应用安装的 `.desktop`
    /// 文件同名（不含扩展名）。不设时用可执行文件名。
    ///
    /// 目前只有 Linux 用到：原生 Wayland 下作窗口的 `app_id`（桌面据此把窗口对上
    /// `.desktop`，任务栏 / Dock 显示应用名与图标），也是全局热键门户认应用的凭据
    /// （见 [`Self::hotkey`]）。与 [`Self::single_instance`] 的 id 互不相干。
    pub fn app_id(mut self, id: impl Into<String>) -> Self {
        self.cfg.app_id = Some(id.into());
        self
    }

    /// 启动时若系统里找不到 `<app_id>.desktop`，在 `~/.local/share/applications/` 写一个
    /// 最小的（`NoDisplay=true`，不进应用菜单；`Exec` 指向当前可执行文件）。设了 [`Self::icon`]
    /// 时把它画成 256 像素的 PNG 存到 `~/.local/share/windui/icons/<app_id>.png`，并写进 `Icon=`。
    /// 仅 Linux，其它平台什么都不做。
    ///
    /// **别人的不碰**：应用自己装的、系统目录里的、或用户目录里不是 windui 写的同名文件，一律
    /// 原样保留。windui 写的条目带 `X-Windui-Generated=true`，之后启动时内容有变（可执行文件
    /// 挪了位置、换了图标）会重写。
    ///
    /// 原生 Wayland 下全局热键需要这个文件（见 [`Self::hotkey`]）；没有 `xdg-toplevel-icon-v1`
    /// 的桌面（GNOME、Deepin Treeland）上窗口图标也靠它。正式发行的应用应由安装包
    /// 装 `.desktop`（带图标与本地化名称）；这个开关给免安装运行的程序与开发期用——它会在
    /// 用户目录留下一个文件，故默认关闭、须显式打开。
    pub fn install_desktop_entry(mut self) -> Self {
        self.cfg.install_desktop_entry = true;
        self
    }

    /// 单实例 + 二次运行激活/传参。`app_id` 唯一标识（建议含变体后缀，使 dev/release 互不干扰）。
    /// 仅首实例会被调用 `on_second_instance`（收到另一进程 argv 时，在 UI 线程）；
    /// 二次实例：argv 已转发给首实例，`run()` 直接返回、不建窗口。
    ///
    /// macOS 上被系统「用本应用打开」的文件（Finder 双击关联文件、打开方式、拖到 Dock 图标）
    /// 和自定义 URL scheme 一样不进 argv，而是走 Apple Event；开了单实例后它们也按
    /// `[exe, 路径…]` / `[exe, url]` 交给 `on_second_instance`，冷启动与已在运行时都一样。
    /// 文件类型仍要在 `Info.plist` 的 `CFBundleDocumentTypes` 里声明。
    ///
    /// 把窗口带到前台**不需要**你动手：平台层在本回调返回后就会激活主窗口。
    ///
    /// # 为什么这个回调不收 `EventCtx`
    ///
    /// 与 [`App::channel`] / [`App::on_interval`] / [`App::on_close_request`] 不同，本回调
    /// 不是由主窗口驱动的：Windows 上它跑在一个独立的 message-only 窗口的 `wndproc` 里
    /// （`WM_COPYDATA`），macOS/Linux 上跑在 libdispatch 派回主线程的块里。两处都够不着
    /// 主窗口的宿主状态，而 `WM_COPYDATA` 又可能在任意嵌套消息泵里到达（托盘菜单的模态
    /// 循环、文件对话框），此刻去借宿主状态就是重入。
    ///
    /// 需要 ctx 的话自己搭一段回程即可——这正是通道存在的意义：
    ///
    /// ```no_run
    /// use windui::prelude::*;
    ///
    /// let mut app = App::new("单实例", 320, 160);
    /// let tx = app.channel::<Vec<String>>(|ctx, argv| {
    ///     ctx.toast(format!("又启动了一次：{} 个参数", argv.len()));
    /// });
    /// app.single_instance("myapp_dev", move |argv| {
    ///     let _ = tx.send(argv);
    /// })
    /// .content(Element::col().fill())
    /// .run();
    /// ```
    ///
    /// 代价是回调改为在**下一帧**执行：通道靠出帧排空，而窗口隐藏时（托盘常驻应用）不出帧，
    /// 消息会积压到窗口再次显示。库不替你做这层转发正是因为这个代价——多数
    /// `single_instance` 应用恰恰是托盘应用。
    pub fn single_instance(
        mut self,
        app_id: impl Into<String>,
        on_second_instance: impl FnMut(Vec<String>) + 'static,
    ) -> Self {
        self.single = Some(crate::single_instance::SingleInstance {
            app_id: app_id.into(),
            on_second: Box::new(on_second_instance),
        });
        self
    }

    /// 注册关闭请求拦截器。ESC 无对话框时，以及用户点击窗口关闭按钮时，
    /// 框架先调用此回调：返回 `true` 允许关闭，返回 `false` 取消关闭。
    /// 常用于"有未保存数据时弹提示"场景。
    ///
    /// 回调收 [`EventCtx`]（`self_id` 为根节点，见 [`App::on_interval`] 的同款说明），
    /// 故可以在挡下关闭的同时给出反馈——`ctx.toast(..)` 提示、`ctx.tree_mut()` 改树。
    ///
    /// # 弹确认框：必须异步，不能在这里同步弹
    ///
    /// 本回调的返回值是**同步**的（平台在 `WM_CLOSE` / `windowShouldClose:` 里等这个
    /// `bool`），而任何原生模态框自带消息泵，在这里同步弹会与宿主的泵冲突。正确形状是
    /// **先返回 `false` 挡住这一次，再另起一条路把"确认"送回来**。两条路，按需要选：
    ///
    /// **一、应用内模态（推荐，全同步、无额外管道）**：库自带的 `Element::dialog` 是画在
    /// 自己窗口里的，没有第二个消息泵的问题。拦截器把它打开并返回 `false`，对话框的
    /// "退出"按钮再 `ctx.request_close()`——那是"应用已决定关闭"的入口，不再经过本拦截器，
    /// 不会绕回来打转：
    ///
    /// ```no_run
    /// use windui::prelude::*;
    ///
    /// let dirty = signal(true);          // 有未保存的更改
    /// let asking = signal(false);        // 确认框是否显示
    ///
    /// let ui = Element::col().fill().child(Element::dialog(
    ///     asking,
    ///     Element::col()
    ///         .padding(20)
    ///         .spacing(12)
    ///         .child(Element::label("有未保存的更改，确认退出？"))
    ///         .child(Element::button("退出").on_click(move |ctx| {
    ///             dirty.set(false);      // 放行下一次关闭请求
    ///             ctx.request_close();
    ///         })),
    /// ));
    ///
    /// App::new("编辑器", 480, 320)
    ///     .on_close_request(move |_ctx| {
    ///         if dirty.get() {
    ///             asking.set(true);      // 弹自家对话框
    ///             return false;          // 挡下这一次
    ///         }
    ///         true
    ///     })
    ///     .content(ui)
    ///     .run();
    /// ```
    ///
    /// **二、原生 `MessageBoxW` 一类的阻塞流程**：用 `ctx.defer_blocking(f)` 把它排到事件
    /// 分发**完全返回**之后执行；那个闭包不收 `ctx`（它跑在宿主的分发之外），所以确认结果
    /// 要经 [`App::channel`] 的 `Sender` 回到 UI 线程，在 `on_message` 里用 ctx 收尾：
    ///
    /// ```no_run
    /// use windui::prelude::*;
    ///
    /// let mut app = App::new("编辑器", 480, 320);
    /// // 回程通道：确认结果从阻塞闭包送回 UI 线程，那里才有 ctx 能真正关窗。
    /// let tx = app.channel::<bool>(|ctx, ok| {
    ///     if ok {
    ///         ctx.request_close();
    ///     }
    /// });
    /// app.on_close_request(move |ctx| {
    ///     let tx = tx.clone();
    ///     ctx.defer_blocking(move || {
    ///         let ok = true;             // 此处换成真正的原生确认框
    ///         let _ = tx.send(ok);
    ///     });
    ///     false                          // 先挡下，等回程消息再关
    /// })
    /// .content(Element::col().fill())
    /// .run();
    /// ```
    ///
    /// 两条路都不适用时还有第三种：把"已确认"记在信号里、由拦截器下次直接放行——但那要求
    /// 用户再点一次关闭，通常不是想要的交互。
    pub fn on_close_request(mut self, f: impl FnMut(&mut EventCtx) -> bool + 'static) -> Self {
        self.close_handler = Some(Box::new(f));
        self
    }

    /// 窗口**从隐藏态**被唤起时调用（托盘点击 / 全局热键 / `WindowOp::Show`）。
    ///
    /// 常驻托盘工具的"每次唤起该做什么"落点：刷新一次数据、重置一段状态、清掉上次的
    /// 查询结果。只在隐藏→可见的**跃迁**上触发——已经可见时再按热键不算，否则每按一次
    /// 都会把界面重置一遍。
    ///
    /// 三个唤起入口里只有「控件请求」经过宿主，托盘与热键都由平台层直接执行，故这条
    /// 通知由平台发起（见 `AppHandler::on_window_shown`）。
    ///
    /// **焦点不必在这里处理**：[`Element::autofocus`](crate::ui::Element::autofocus) /
    /// [`autofocus_select_all`](crate::ui::Element::autofocus_select_all) 每次唤起都会
    /// 自动重新兑现一次——查询框重新拿到焦点、上次的词重新被全选，无需应用介入。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// App::new("查词", 480, 360)
    ///     .start_hidden()
    ///     .on_show(|ctx| ctx.toast_ok("已唤起"))
    ///     .content(Element::col())
    ///     .run();
    /// ```
    pub fn on_show(mut self, f: impl FnMut(&mut EventCtx) + 'static) -> Self {
        self.show_handler = Some(Box::new(f));
        self
    }

    /// 窗口的**激活态**（是否在前台）变化时调用，参数为新的激活态：`true` = 刚被激活，
    /// `false` = 刚失活。
    ///
    /// 典型用法是「每次回到窗口就刷新一次」：数据可能在窗口失活期间被别的进程改过
    /// （设置类程序尤其如此），用户切回来时该看到最新值。与 [`on_show`](Self::on_show) 的区别：
    /// `on_show` 只在**隐藏→可见**的跃迁上触发；本回调覆盖的是窗口**一直可见**、只是被
    /// Alt+Tab / 点击别的窗口切走再切回来的情形，两者互不包含。
    ///
    /// 只在激活态**真正变化**时触发：平台重复通知同一个状态不会再调一次（与内部的光标静止、
    /// 浮层收起共用同一份去重）。回调先取出再放回，回调内可以请求窗口操作；它请求的副作用
    /// （toast / 改信号 / 关窗…）与控件回调一样落地。
    ///
    /// ⚠ 窗口刚建出来时按「已激活」计，不会为初始状态触发；需要首次加载请另行处理。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// App::new("设置", 480, 360)
    ///     .on_window_activated(|ctx, active| {
    ///         if active {
    ///             ctx.toast_ok("欢迎回来，正在刷新");
    ///         }
    ///     })
    ///     .content(Element::col())
    ///     .run();
    /// ```
    pub fn on_window_activated(mut self, f: impl FnMut(&mut EventCtx, bool) + 'static) -> Self {
        self.activate_handler = Some(Box::new(f));
        self
    }

    /// 窗口客户区**逻辑尺寸变化**的回调，参数是新尺寸（逻辑 dp）。
    ///
    /// 用在「尺寸变了就做一次昂贵的事」：按新尺寸重配解码输出、重建离屏缓冲、换响应式布局的
    /// 档位。比在 `paint` 里每帧读 `bounds` 自己比对干净，也不必挂 `on_interval` 轮询。
    ///
    /// 契约：
    /// - **首帧报一次**（初始尺寸），之后只在尺寸真的变了才报；同尺寸重绘、仅位置移动不报。
    /// - 在**布局与绘制之前**跑，所以回调里写的信号、请求的副作用本帧就生效。
    /// - 拖拽缩放期间每个新尺寸都会报，回调要自己合并 / 去重高频变化（重配类操作建议只记下
    ///   目标尺寸、到 `on_interval` 或松手后再落地）。
    /// - DPI 变化也会改变逻辑尺寸，同样会报。
    ///
    /// 子窗用 [`Window::on_resize`]，各管各的。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// let narrow = signal(false);
    /// App::new("响应式", 640, 480)
    ///     .on_resize(move |_ctx, size| narrow.set(size.w < 480))
    ///     .content(Element::col())
    ///     .run();
    /// ```
    pub fn on_resize(mut self, f: impl FnMut(&mut EventCtx, Size) + 'static) -> Self {
        self.resize_handler = Some(Box::new(f));
        self
    }

    /// 窗口级快捷键：焦点控件**没要**这个键时才轮到，返回 `true` 表示已处理。
    ///
    /// 为什么需要它：键盘事件只发给焦点节点，而「Ctrl+L 回到搜索框」「F5 刷新」这类
    /// 快捷键在焦点落在任何地方时都该生效。没有这个入口，应用只能把同一段处理复制到
    /// 每一个可聚焦控件的 `on_nav_key` 里——漏一个，那个控件上的快捷键就哑了。
    ///
    /// **兜底而非抢先**，与 Tab 焦点导航、Escape 关窗同级：键先到焦点控件，它要了就
    /// 轮不到这里。这是网页的模型（焦点元素 `preventDefault()` 掉就没浏览器什么事），
    /// 也保证了输入框里打字不会被应用的快捷键截胡。
    ///
    /// 但它排在 Tab / Escape **之前**：应用得能覆盖那两个默认行为。典型场景是设置页里
    /// 的 Escape——它该退回上一页，而不是把整个窗口关掉。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # use windui::event::Key;
    /// App::new("t", 400, 300).on_shortcut(|ctx, ev| match ev.key {
    ///     Key::Char('l') | Key::Char('L') if ev.ctrl => {
    ///         ctx.focus_main_input();
    ///         true
    ///     }
    ///     _ => false,
    /// });
    /// ```
    pub fn on_shortcut(
        mut self,
        f: impl FnMut(&mut crate::event::ShortcutCtx, crate::event::KeyEvent) -> bool + 'static,
    ) -> Self {
        self.shortcut = Some(Box::new(f));
        self
    }

    /// 系统外观偏好在亮 / 暗之间切换时回调，参数为**切换之后**是否为暗色。
    ///
    /// 配合 [`event::system_prefers_dark`](crate::event::system_prefers_dark) 使用：
    /// 后者答「此刻是什么」（启动时读一次），这个负责之后的跟随。
    ///
    /// 常驻类应用尤其需要它——一次会话可能横跨日出日落，而进程一直不重启；只在启动时
    /// 读一次的话，用户在系统里切了暗色，得把应用重开才生效。
    ///
    /// 只在**主题这一项**变化时触发：平台已经筛掉了字体、区域等其他系统设置的变更
    /// （它们在 Windows 上共用同一条消息）。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # let (light, dark) = (Theme::default(), Theme::default());
    /// let mut app = App::new("t", 400, 300);
    /// let theme = app.theme_handle();
    /// app.on_system_theme_changed(move |_ctx, is_dark| {
    ///     theme.set(if is_dark { dark.clone() } else { light.clone() });
    /// })
    /// .content(Element::col())
    /// .run();
    /// ```
    pub fn on_system_theme_changed(mut self, f: impl FnMut(&mut EventCtx, bool) + 'static) -> Self {
        self.system_theme = Some(Box::new(f));
        self
    }

    pub fn run(self) {
        // 窗口会被隐藏（启动即隐 / 关闭转隐）却无任何唤起途径 = 用户再也看不到窗口，
        // 只能去任务管理器结束进程。在 run() 而非各 setter 里查：tray/hotkey 可能在其后才链上。
        debug_assert!(
            !(self.cfg.start_hidden || self.hide_on_close)
                || self.cfg.tray.is_some()
                || !self.cfg.hotkeys.is_empty(),
            "start_hidden / hide_on_close 需配合 tray 或 hotkey：否则窗口隐藏后无法被唤起"
        );
        // `App::resident` 建的应用没有窗口尺寸也没有控件树。走 `run` **不会**开出空窗
        // （平台层按 `cfg.resident` 分支，见 `run_windowed`），行为上等同常驻；拦的是
        // 写法：启动入口与构建器对不上，读代码的人会以为这里真开了个窗口。
        debug_assert!(
            !self.cfg.resident,
            "App::resident(..) 建的应用要用 run_resident() 启动：run() 会静默退化成常驻模式，             但读起来像是要开窗口"
        );
        self.launch();
    }

    /// 零窗口常驻：**不建任何窗口**，只装托盘图标与全局热键，然后进消息循环。
    ///
    /// 给的是「常驻托盘的服务进程」这一形态：启动后桌面上什么都没有，用户点托盘或按
    /// 热键时才按需建窗（[`TrayCtx::open_window`](crate::platform::TrayCtx::open_window) /
    /// [`HotkeyCtx::open_window`](crate::event::HotkeyCtx::open_window)），窗口关掉即
    /// **销毁**，下次再建一个新的。
    ///
    /// 与 [`start_hidden`](Self::start_hidden) + [`hide_on_close`](Self::hide_on_close)
    /// 的差别正是本模式的全部价值：那一套仍然留着一个隐藏的主窗，而软件光栅要为它按
    /// **物理**像素挂着约 2.5 份全屏 RGBA 后备缓冲——用户看不见的窗口，内存照付。常驻
    /// 模式下这笔开销只在窗口真的开着时存在，随 `WindowState` 的 drop 自然归还。
    ///
    /// 此时 [`content`](Self::content) / [`on_render`](Self::on_render) /
    /// [`bg`](Self::bg) 这些**面向主窗**的配置一律不生效（没有主窗可配），
    /// [`on_show`](Self::on_show) / [`on_close_request`](Self::on_close_request)
    /// 同理——窗口的这些行为改由每个 [`Window`] 自己声明。
    ///
    /// 应用级的那几样照常，但**回调拿到的 `EventCtx` 有一处削弱**，务必先读：
    ///
    /// | 设施 | 常驻模式下 |
    /// |---|---|
    /// | [`tray`](Self::tray) / [`hotkey`](Self::hotkey) / [`single_instance`](Self::single_instance) | 照常 |
    /// | [`channel`](Self::channel) 的 `on_message` | 照常触发（零窗口时由应用级路径排空） |
    /// | [`on_interval`](Self::on_interval) | 照常触发（定时器挂在应用的消息宿主上） |
    /// | [`on_system_theme_changed`](Self::on_system_theme_changed) | 照常触发 |
    ///
    /// 削弱之处：上面这三类回调在**一个窗口都没有**时拿到的 `ctx` 背后没有宿主。
    ///
    /// | `ctx` 上的动作 | 零窗口时 | 为什么 |
    /// |---|---|---|
    /// | `open_window` | 成立 | 常驻服务把界面唤出来就靠它 |
    /// | `open_url` | 成立 | 落地是 `ShellExecute`，自由函数，与窗口无关 |
    /// | `defer_blocking` | 成立 | 同上；语义本就是"分发返回之后再跑" |
    /// | 写信号 / 改 [`ThemeHandle`] / [`TrayHandle`](crate::platform::TrayHandle) / [`HotkeyHandle`] | 成立 | 不经 `ctx`，或经应用级队列落地 |
    /// | `toast` / 焦点 / 上下文菜单 / `request_close` | **静默无效** | 宿主浮层与宿主状态，没有窗口就没有落点 |
    /// | `hide_window` / `show_window` 等窗口操作 | **静默无效** | 没有明确的作用对象 |
    ///
    /// 所以「后台任务完成后提示用户」在常驻模式下要用托盘气泡
    /// （[`TrayCtx::notify`](crate::platform::TrayCtx::notify)）、改托盘提示、开一个窗口或
    /// `open_url`，而不是 toast。
    ///
    /// 另两条已知边界：回调里 `signal(..)` 创建的信号**不随任何窗口回收**（与窗口内
    /// `on_interval` 一致），需要长期持有的信号请在回调外建好再克隆进去；
    /// [`event::window_state()`](crate::event::window_state) 在零窗口时读到的是
    /// `UNKNOWN`（其 `visible` 为 `true`），照搬"按可见性切换显隐"的热键写法会恒走隐藏
    /// 分支而毫无反应——常驻模式下热键应当直接 `ctx.open_window(..)`。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// App::resident("清风词典")
    ///     .tray(
    ///         Tray::new().tooltip("清风词典").menu(vec![
    ///             TrayMenuItem::item("打开窗口", |ctx| {
    ///                 ctx.open_window(
    ///                     Window::new("清风词典", 480, 360)
    ///                         .single("main")
    ///                         .content(|| Element::col().fill()),
    ///                 );
    ///             }),
    ///             TrayMenuItem::item("退出", |ctx| ctx.quit()),
    ///         ]),
    ///     )
    ///     .run_resident();
    /// ```
    ///
    /// # 返回值
    ///
    /// `true` = 常驻模式正常运行，并由用户 / 程序（托盘「退出」）结束（macOS 例外：退出走
    /// `NSApp::terminate`，进程直接结束，本方法不会返回 `true`）；`false` = **没能
    /// 启动或显示连接丢失**：缺托盘、热键与活动通道入口被拒绝、macOS 尚未实现、Linux 上没有可连的
    /// X 显示（无头机器、没开 XWayland）、Windows 上消息宿主窗口建不起来，或运行中 X
    /// 连接断开。调用方据此退化（例如改走 `run()` 开窗，或报错退出），而不是把起不来当成
    /// 正常退出。启动前可用 [`platform::resident_available`](crate::platform::resident_available)
    /// 探测。本方法不加 `#[must_use]`：忽略返回值的既有写法照常编译。
    ///
    /// # 平台
    ///
    /// Windows 与 Linux（X11 与原生 Wayland 后端）可用。Linux 上托盘经
    /// StatusNotifierItem 显示，**没有托盘宿主时进程照常运行、通知照常发出**，宿主之后
    /// 出现图标随即登记（可用性变化见
    /// [`Tray::on_availability_changed`](crate::platform::Tray::on_availability_changed)）。
    /// macOS 侧尚未实现（核心层 API 已就位，缺的是平台落地），在那里调用会打印一行错误并
    /// 返回 `false`，不会建出任何窗口。
    ///
    /// # 误用的处理
    ///
    /// 既无托盘图标、全局热键，也无活动通道发送端时**打印一行并直接返回，不启动**（debug 下先 panic 指出
    /// 调用点）。这是 `run()` 那套 `start_hidden` / `hide_on_close` 防呆的加强版，因为
    /// 退化的后果不是一个量级：
    ///
    /// - `run()` 的同类误用至少还留着一个窗口——Alt+F4、任务栏右键、任务管理器都收得掉；
    /// - 这里不建主窗、不装托盘、不注册热键，消息循环随即永久阻塞在 `GetMessageW`。
    ///   桌面上什么都没有、托盘里什么都没有、**没有任何消息源能让它返回**，也没有任何
    ///   代码路径会发出 `PostQuitMessage`（退出只从托盘来）。连「结束任务」发的
    ///   `WM_CLOSE` 都够不着它——那条消息要有窗口才收得到，而这个进程一个都没有。
    ///   用户只剩任务管理器的「详细信息」页强杀一条路。
    ///
    /// 外部宿主可持有 [`App::channel`] 的发送端作为入口，无须另建托盘。启动时至少
    /// 要有一个存活的发送端；宿主负责保持它存活，并经通道回调调用
    /// [`TrayHandle::quit`](crate::platform::TrayHandle::quit) 结束消息循环。
    /// 所以这条检查不能只在 debug 生效：release 才是用户真正跑到的那一份。
    pub fn run_resident(mut self) -> bool {
        // debug 下仍然 panic：开发期要的是一个能指回调用点的堆栈，而不是一行日志。
        debug_assert!(
            self.has_resident_entry(),
            "run_resident 需配合 tray、hotkey 或活动的 channel：零窗口进程没有别的入口，也没有别的出口"
        );
        if !self.has_resident_entry() {
            // 形状照抄 win32 `run_windowed` 里那道兜底（常驻模式下宿主窗口建不起来就退出）：
            // 常驻进程一旦失去全部入口就无法自救，宁可不启动，也不留一个杀不掉的空壳。
            eprintln!(
                "[windui] run_resident 需配合 tray、hotkey 或活动的 channel：零窗口进程没有任何入口，\
                 也没有任何出口（进程将无法退出），已拒绝启动"
            );
            return false;
        }
        self.cfg.resident = true;
        self.launch()
    }

    fn has_resident_entry(&self) -> bool {
        self.cfg.tray.is_some()
            || !self.cfg.hotkeys.is_empty()
            || self.channel_senders.iter().any(|s| s.strong_count() > 0)
    }

    /// `run` 与 `run_resident` 的公共尾段：装应用级设施、组装 handler、交给平台。
    ///
    /// 主窗 handler 在常驻模式下用不上（平台层不建主窗），但仍然照常组装：平台入口的
    /// 签名是两条路共用的，为此把它改成 `Option` 只会把「有没有主窗」这件事复制到
    /// 第二个地方去表达。
    fn launch(mut self) -> bool {
        let single = self.single.take();
        let theme_src = match self.theme_src {
            Some(h) => h,
            None => ThemeHandle::new(Rc::new(self.theme.unwrap_or_default())),
        };
        let waker = self.waker_shared.clone();
        // 应用级设施（见 `AppServices`）。两条启动路都装：托盘/热键的 `open_window`
        // 与常驻与否无关，有主窗的应用照样能从托盘开窗。
        //
        // 主题回调与周期回调则**按模式二选一**地交出去：常驻模式没有主窗宿主可挂，
        // 归这里；有主窗时仍归主窗的 `UiHost`（下面的构造），避免同一次事件触发两遍。
        let resident = self.cfg.resident;
        let (host_theme, host_intervals) = if resident {
            (None, Vec::new())
        } else {
            (
                self.system_theme.take(),
                std::mem::take(&mut self.intervals),
            )
        };
        APP_SERVICES.with(|f| {
            *f.borrow_mut() = Some(AppServices {
                theme_src: theme_src.clone(),
                hotkey_ops: self.hotkey_ops.clone(),
                // 取的是上面那次「二选一」**留下**的那半：非常驻时已被主窗取走，这里是
                // None / 空表；常驻时原样在这儿。
                system_theme: self.system_theme.take(),
                intervals: std::mem::take(&mut self.intervals),
            })
        });
        // 启动即开窗（见 `App::start_window`）：排进托盘 / 热键那条旁路队列，平台层在进
        // 消息循环之前取走建出来。走同一条队列而不是给平台再加一条路——那个窗口与热键
        // 开出来的本就该是同一个东西，两条路迟早会长出两种行为。
        //
        // 非常驻应用给了本项属于配错：那条路的启动窗口就是主窗。静默忽略会让人等一个
        // 永不出现的第二个窗口，故说一声。
        if self.start_window.is_some() {
            debug_assert!(
                self.cfg.resident,
                "App::start_window 只对常驻应用有意义：run() 那条路的启动窗口就是主窗"
            );
            if !self.cfg.resident {
                eprintln!(
                    "[windui] App::start_window 只对常驻应用有意义，已忽略——非常驻时启动\
                     窗口就是 App::new 那个主窗"
                );
            }
        }
        if self.cfg.resident && self.cfg.screenshot.is_none() {
            if let Some(req) = self.start_window.take() {
                crate::event::push_callback_window(req);
            }
        }
        let cfg = self.cfg;
        // 常驻应用的截图：拿 `screenshot_window` 那个窗口顶替并不存在的主窗，其余照旧
        // 走 `platform::run` 里那条离屏分支（见 `App::screenshot_window`）。
        //
        // 没给 `screenshot_window` 就退而用 `start_window`：那本就是这个应用要给用户看的
        // 那个界面，拿它截图至少截得到东西。两个都没给才是真的无从下手——那时**必须说
        // 一声**，否则表现是「截图成功，打开一看是空白」，而那正是本特性要修的症状。
        if cfg.resident && cfg.screenshot.is_some() {
            match self
                .screenshot_window
                .take()
                .or_else(|| self.start_window.take())
            {
                Some(req) => {
                    let bg = theme_src.current().palette.bg;
                    let NewWindow::Create(win_cfg, win_handler) =
                        build_new_window(req, &theme_src, &self.hotkey_ops, bg)
                    else {
                        // `build_new_window` 只产出 `Create`：单例去重是 `make_callback_window`
                        // 的事，而截图这条路根本没有窗口登记表可查。
                        unreachable!("build_new_window 只会产出 NewWindow::Create")
                    };
                    return platform::run(
                        merge_screenshot_cfg(*win_cfg, &cfg),
                        win_handler,
                        waker,
                        single,
                    );
                }
                None => eprintln!(
                    "[windui] 常驻应用截图需要先指明对象（App::screenshot_window 或 \
                     App::start_window）：没有主窗可截，这次只会得到一张空图"
                ),
            }
        }
        let handler: Box<dyn AppHandler> = if let Some(f) = self.render {
            Box::new(ClosureHandler { f })
        } else if let Some(root) = self.content {
            let mut host = UiHost::new(
                root,
                &cfg,
                theme_src,
                cfg.bg,
                !self.bg_explicit,
                self.hotkey_ops.clone(),
                host_intervals,
                self.close_handler,
                self.show_handler,
                self.shortcut,
                host_theme,
                self.hide_on_close,
            );
            // 建好再塞而不是加到 `UiHost::new` 的参数表里：那张表已有 12 个位置参数，
            // 而**子窗口**那条构造路径（`build_new_window`）并不支持标题来源，多一个
            // 恒为 `None` 的参数只会让两处都更难读。
            host.title_src = self.title_src;
            host.activate_handler = self.activate_handler;
            host.resize_handler = self.resize_handler;
            host.hide_on_minimize = self.hide_on_minimize;
            host.escape_closes_window = self.escape_closes_window;
            Box::new(host)
        } else {
            Box::new(ClosureHandler {
                f: Box::new(|_, _| {}),
            })
        };
        platform::run(cfg, handler, waker, single)
    }

    #[cfg(test)]
    fn into_handler_for_test(self) -> UiHost {
        let theme_src = match self.theme_src {
            Some(h) => h,
            None => ThemeHandle::new(Rc::new(self.theme.unwrap_or_default())),
        };
        let mut host = UiHost::new(
            self.content.unwrap(),
            &self.cfg,
            theme_src,
            self.cfg.bg,
            !self.bg_explicit,
            self.hotkey_ops.clone(),
            self.intervals,
            self.close_handler,
            self.show_handler,
            self.shortcut,
            self.system_theme,
            self.hide_on_close,
        );
        host.title_src = self.title_src;
        host.activate_handler = self.activate_handler;
        host.resize_handler = self.resize_handler;
        host.hide_on_minimize = self.hide_on_minimize;
        host.escape_closes_window = self.escape_closes_window;
        host
    }

    fn shared_waker(&mut self) -> crate::sync::Waker {
        self.waker_shared
            .get_or_insert_with(WakerShared::new)
            .waker()
    }

    /// 注册 typed 消息通道。`on_message` 在 UI 线程调用（可写信号），并收一个
    /// [`EventCtx`]——后台任务完成后的**宿主级**反馈（`ctx.toast(..)` 轻提示、
    /// `ctx.request_close()`、`ctx.defer_blocking(..)`）只有它能表达：toast 是宿主
    /// 浮层而非控件状态，没有信号可以绑。
    ///
    /// 返回的 `Sender` 可 Clone 到任意后台线程；`send` 唤醒 UI 一帧。
    /// 每条消息各借一次 ctx，故一批消息里每条都能弹自己的 toast（不会互相覆盖）。
    ///
    /// ```no_run
    /// use windui::prelude::*;
    ///
    /// let done = signal(0u32);
    /// let mut app = App::new("后台任务", 320, 160);
    /// let tx = app.channel::<u32>(move |ctx, n| {
    ///     done.set(n);                       // 写信号：UI 自己刷新
    ///     ctx.toast_ok(format!("第 {n} 项完成"));  // 宿主浮层：只有 ctx 能给
    /// });
    /// std::thread::spawn(move || {
    ///     for i in 1..=3 {
    ///         let _ = tx.send(i);
    ///     }
    /// });
    /// app.content(Element::col().fill()).run();
    /// ```
    pub fn channel<Msg: Send + 'static>(
        &mut self,
        on_message: impl FnMut(&mut EventCtx, Msg) + 'static,
    ) -> Sender<Msg> {
        let waker = self.shared_waker();
        let (tx, pump) = new_channel(waker, on_message);
        crate::sync::register_pump(pump);
        self.channel_senders.push(tx.liveness());
        tx
    }

    /// 注册 UI 线程定时回调（平台定时器，间隔内零 CPU）。可多次调用。
    ///
    /// 回调收 [`EventCtx`]，于是"到点了给个提示 / 到点了关窗"这类定时器也能表达，
    /// 不再只能写信号。ctx 的 `self_id` 是**根节点**（定时器不属于任何控件）：
    /// `ctx.bounds()` 因此是整个客户区、`ctx.mark_dirty()` 相当于整窗失效，
    /// 而 `ctx.capture()` 无效（没有指针事件可捕获，请求会被丢弃）。
    ///
    /// **只在回调改了东西时才重绘**：写过信号（整窗重绘）、经 ctx 请求了副作用
    /// （toast、`mark_dirty`、关窗……），或调了运行期句柄（`ThemeHandle` / 语言 /
    /// `HotkeyHandle` / `TrayHandle`）。什么都没做的 tick 不出帧，看门狗式的轮询因此
    /// 不破坏空闲零 CPU。经 `ctx.tree_mut()` 直接改树不在此列，须自行
    /// `ctx.mark_layout_dirty()`。
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use windui::prelude::*;
    ///
    /// let left = signal(3u32);
    /// App::new("倒计时", 240, 120)
    ///     .on_interval(Duration::from_secs(1), move |ctx| {
    ///         left.update(|v| *v = v.saturating_sub(1));
    ///         if left.get() == 0 {
    ///             ctx.toast("时间到");
    ///         }
    ///     })
    ///     .content(Element::col().fill())
    ///     .run();
    /// ```
    pub fn on_interval(mut self, every: Duration, cb: impl FnMut(&mut EventCtx) + 'static) -> Self {
        self.intervals.push((every, Box::new(cb)));
        self
    }
}

/// 把底层渲染闭包适配为 AppHandler（不处理输入）。
///
/// 不报脏区（`last_frame_damage` = `None`，即"整窗都画了"），故闭包须每帧画满整个
/// 目标——Linux 无边框窗口每帧会对整窗边缘做收尾（圆角淡出），没被闭包重画的角上像素
/// 会一帧帧淡下去。
struct ClosureHandler {
    f: RenderClosure,
}

impl AppHandler for ClosureHandler {
    fn render(&mut self, target: &mut dyn crate::render::RenderTarget, size: Size) {
        (self.f)(target, size);
    }
}

/// 右键按下到松开允许的最大位移（逻辑像素）；超过视为拖开反悔，不弹菜单。
const RIGHT_CLICK_SLOP: i32 = 8;

/// ESC / 快捷键的关闭裁定。bool 口径（是否放行）分不出「收了层」与「拦截器拒绝」，
/// 而键盘路径 on_key 的返回值正是平台层要不要失效窗口的唯一依据——收层被当成
/// 「没动界面」跳过重绘时，浮层信号已翻、`needs_full` 已置，屏幕上却赖着不走，
/// 直到下一次鼠标移动才消失（真机暴露：verify_batch §6）。
#[derive(Debug, PartialEq, Eq)]
enum CloseDecision {
    /// 没动界面：拦截器拒绝，或 `escape_cisses_window=false` 且没有层可收。
    Nothing,
    /// 收了一层（浮层 / 对话框）：界面动了，需重绘。
    Peel,
    /// 放行关窗：平台层接下来销毁窗口，重绘无意义。
    Close,
    /// 放行但 hide_on_close 转隐藏：Hide 意图已排（`pending_window_op`），平台层接手。
    /// bool 口径（是否放行销毁）下它算 false——「关窗」被换成了「隐窗」，`self.close`
    /// 不置；重绘同样无意义（窗口即将离开屏幕）。
    Hide,
}

/// 暂存的右键菜单：请求本身 + 按下位置。
struct PendingMenu {
    req: crate::event::MenuRequest,
    down: Point,
}

/// 控件树交互宿主：渲染 + 事件分发 + 焦点管理。
///
/// 自成一块的子职责（浮层、惯性、脏区仲裁、焦点）各自收进子模块的状态结构，
/// 本结构体只保留把它们串起来所需的东西。
struct UiHost {
    tree: Tree,
    engine: PlatformTextEngine,
    /// 上一帧所用的语言目录（指针比对用，见 `begin_frame`）。
    #[cfg(feature = "i18n")]
    lang_seen: Option<Rc<crate::i18n::Catalog>>,
    /// 正显示着输入法合成串的节点。焦点可能在合成中被程序移走，清合成串要清它而不是
    /// 新焦点（否则旧框里的下划线拼音一直留着）。
    preedit_node: Option<NodeId>,
    /// 同理，处于「合成中」的节点（win32 的 `set_ime_composing`）：结束合成时清它，
    /// 否则合成中焦点被移走，原框一直以为在合成、回到它时光标不画。
    composing_node: Option<NodeId>,
    hover: Option<NodeId>,
    capture: Option<NodeId>,
    close: bool,
    /// DPI 缩放因子（逻辑→物理）。
    scale: f32,
    /// 焦点归属（Tab 顺序、焦点环、模态移交），见 [`focus`]。
    focus: FocusState,
    /// 上下文菜单浮层，见 [`menu`]。
    menu: MenuHost,
    /// 轻提示浮层，见 [`toast`]。
    toast: ToastHost,
    /// 悬停提示浮层，见 [`tooltip`]。
    tooltip: TooltipState,
    /// 交互式提示（`Element::hint`）的开合状态，见 [`hint`]。
    hint: hint::HintState,
    /// 触摸滚动手势（惯性 + 平移残差），见 [`fling`]。
    scroll: ScrollState,
    /// 最近一次指针事件的命中结果，供离屏截图路径诊断（见 `AppHandler::last_pointer_hit`）。
    /// 只在指针路径写，不参与任何绘制决策。
    last_hit: Option<crate::platform::PointerHit>,
    /// 局部重绘仲裁，见 [`damage`]。
    damage: DamageState,
    /// 最近一帧的逻辑窗口尺寸（菜单弹出位置钳制用）。
    logical_size: Size,
    /// 活动主题快照（每帧从 theme_src 刷新，注入到线程局部供控件读取）。
    theme: Rc<Theme>,
    /// 运行期主题源：热切换时下一帧 render 据此刷新 theme。
    theme_src: ThemeHandle,
    /// 单调起点，用于动画相位时钟。
    start: std::time::Instant,
    /// 待执行的窗口操作（自定义标题栏按钮触发，平台分发后轮询执行）。
    pending_window_op: Option<WindowOp>,
    /// 待执行的原生文件对话框请求（平台在事件分发完全返回、OS 捕获同步后再执行）。
    pending_dialog: Option<DialogRequest>,
    /// 窗口背景色（与平台 fill 同色）：局部重绘的子缓冲按此填底，重建脏区与全窗一致。
    bg: Color,
    /// 清屏色是否随主题 palette.bg 热切换（未经 `App::bg` 显式固定时为 true）。
    bg_follows_theme: bool,
    /// 运行期热键操作队列（HotkeyHandle 写入；平台经 `take_hotkey_ops` 消费）。
    hotkey_ops: Rc<RefCell<Vec<(usize, crate::event::HotkeyOp)>>>,
    /// 窗口标题的来源（见 [`App::title`]）。`None` = 标题定格在建窗那一份，
    /// `take_window_title` 恒返回 `None`，平台一次多余的调用都不会发生。
    title_src: Option<crate::ui::TextContent>,
    /// 上次推送给系统的标题。拉取式比对的另一半，见 `take_window_title`。
    title_last: String,
    /// 一次「按下关闭浮层」后，吞掉随之而来的 Up：避免该 Up 下发到控件树重新激活
    /// 浮层下方控件（典型：下拉按钮点一下又弹一遍——Down 关、Up 再开）。
    swallow_up: bool,
    /// 右键按下时产生、等松开才弹的菜单（见 `defer_right_click_menu`）。
    pending_menu: Option<PendingMenu>,
    /// 本宿主的序号，用于认领/释放通道消费权（见 `crate::sync` 的 App 级登记表）。
    ///
    /// 通道本身挂在应用上而非本宿主上：主窗关掉之后，别的窗口要能继续收后台数据。
    /// 这里只留一个序号，回答"这一帧该不该由我来排空"。
    host_id: u64,
    /// 客户端装饰标题栏的小宿主（`build_decoration`）：不是窗口，不认领通道消费权、不排空
    /// 通道——它的树只有 33 像素高、平台层也从不取它排的开窗请求，消息落到它身上会画进标题栏
    /// 或干脆丢掉；它只在悬停时出帧，持有消费权时消息还会卡住。
    decoration: bool,
    /// 定时器回调列表（与 interval_durs 下标对应）。
    interval_cbs: Vec<AppCallback>,
    /// 定时器间隔列表（平台据此注册 SetTimer/NSTimer）。
    interval_durs: Vec<std::time::Duration>,
    /// 帧耗时浮层开关（环境变量 WINDUI_FPS 非空时开启）。
    show_fps: bool,
    /// 平台要求宿主自己画的 1px 窗口外框色（见 `AppHandler::set_window_outline`）。
    window_outline: Option<Color>,
    /// 外框取色策略（`App::window_outline`）：在平台给的颜色与主题色之间裁决。
    outline_policy: crate::platform::WindowOutline,
    /// 关闭请求拦截器：返回 true 允许关闭，false 取消。None 时默认允许。
    close_handler: Option<CloseHandler>,
    /// 窗口从隐藏态被唤起时的回调（见 [`App::on_show`]）。
    show_handler: Option<ShowHandler>,
    /// 窗口激活态变化的回调（见 [`App::on_window_activated`]）。
    ///
    /// 不进 `new` 的参数表（已有 12 个位置参数）：与 `title_src` 一样建完再塞。
    activate_handler: Option<ActivateHandler>,
    /// 窗口逻辑尺寸变化的回调（见 [`App::on_resize`]）。与 `activate_handler` 一样建完再塞。
    resize_handler: Option<ResizeHandler>,
    /// 上一次报给 `resize_handler` 的逻辑尺寸；`None` = 还没报过（首帧要报）。
    last_reported_size: Option<Size>,
    /// 窗口级快捷键回调（见 [`App::on_shortcut`]）。
    shortcut: Option<ShortcutHandler>,
    /// 系统外观偏好变化的回调（见 [`App::on_system_theme_changed`]）。
    system_theme: Option<SystemThemeHandler>,
    /// 关闭请求转为隐藏窗口（常驻托盘类应用）。
    hide_on_close: bool,
    /// ESC 在没有浮层 / 对话框可收时是否关窗。默认 true，见 [`App::escape_closes_window`]。
    escape_closes_window: bool,
    /// 最小化转为隐藏窗口。平台层经 `UiHost::hide_on_minimize` 拉取——最小化可以从
    /// 系统标题栏、任务栏、Win+Down 进来，那些路径不经过核心层。
    hide_on_minimize: bool,
    /// 正在跑关闭决策链（防 `on_close_request` 回调内再请求关闭导致的自我递归）。
    resolving_close: bool,
    /// 待创建的子窗口（`ctx.open_window` 排入，平台在事件分发完全返回后取走）。
    pending_windows: Vec<crate::event::WindowRequest>,
    /// 本窗口内容构建期创建的信号（仅子窗有）。宿主析构时整批回收，使反复开关设置窗
    /// 不会让信号在全局 arena 里越积越多。
    ///
    /// 主窗为 `None`：它的内容在 `App` 上构建、活到进程结束，没有可回收的时机，
    /// 硬套一个作用域只会让「谁拥有这些信号」多出一条无意义的规则。
    ///
    /// 只管**构建期**的信号。控件内部的那些由控件自己的 `SignalScope` 管
    /// （`dyn_list`/`reorder`/`sortable_table` 都是如此），随 widget 析构一并回收。
    scope: Option<crate::signal::SignalScope>,
    /// 上一帧绘制中是否有控件请求了下一帧（帧末从 `anim` 全局态收割，见
    /// [`Self::finish_frame_damage`]）。平台的 `wants_animation` 读这里而**不是**直接读
    /// `anim::animation_requested()`：那是个线程全局位，同线程跑多个窗口时，后绘制的
    /// 窗口在帧首 `anim::reset_request()` 会清掉前一个窗口刚提出的续帧请求，让它的动画
    /// 掉帧甚至冻住。收进实例字段后，每个宿主只回答自己那一份。
    wants_anim: bool,
    /// 上一帧续帧请求里最早的截止（距那一帧的毫秒数），0 = 下一帧就要。与 `wants_anim`
    /// 同源同期收割，理由相同（多窗口下不能读线程全局位）。`wants_anim` 为假时无意义。
    next_delay: u32,
    /// 所属窗口是否激活（前台）。平台经 `on_window_activated` 通知，每帧注入给
    /// `ui::caret`：失活窗口的光标转静态、不再续帧。
    window_active: bool,
    /// 本帧实际更新的物理区域；`None` = 整帧。供平台收窄呈现范围（见
    /// [`crate::platform::AppHandler::last_frame_damage`]）。
    last_present: Option<Rect>,
    /// 无边框（自绘标题栏）模式。只有它为真时，拖动区右键才该弹系统菜单；
    /// 带系统标题栏的窗口，那一下本就由系统自己处理了。
    frameless: bool,
    /// 拖动区右键是否默认接管为系统菜单（`App::system_menu`）。
    system_menu: bool,
    /// 右键菜单触发时机（`App::context_menu_trigger`）。
    menu_trigger: crate::event::ContextMenuTrigger,
    /// 本窗口的状态与能力快照（平台经 `on_window_state` 推送）。
    ///
    /// 每次事件分发 / 绘制前注入线程局部供控件与菜单构建器读取。**必须每次都注**、
    /// 不做"变了才写"的优化：同线程多窗口下，注入是在回答"现在跑的是哪个窗口"，
    /// 而不是在同步一个会变的值——省掉这一次，A 窗的菜单就会读到 B 窗的状态。
    window_state: crate::event::WindowState,
}

impl Drop for UiHost {
    /// 交还通道消费权。持有者是主窗时，这一步让主窗关闭后仍活着的窗口能接手排空——
    /// 漏了它，通道就会连同那个已经不存在的窗口一起沉默（消息照常入队、永远没人消费）。
    fn drop(&mut self) {
        crate::sync::release_channel_owner(self.host_id);
    }
}

impl UiHost {
    /// 关闭请求的统一决策，ESC 与标题栏关闭按钮共用。返回 true 表示应当真正关闭窗口。
    ///
    /// 优先级：关最顶层对话框 → 问 `close_handler` → 按 `hide_on_close` 决定关还是隐。
    ///
    /// 隐藏走既有的 `WindowOp` 管道而非在此直接操作窗口：本函数在平台层持有窗口状态
    /// 借用期间被调用（win32 `WM_CLOSE` / macOS `windowShouldClose:`），此处碰 OS 会
    /// 同步重入（见 AGENTS.md 铁律 6）。
    fn resolve_close(&mut self) -> bool {
        matches!(self.resolve_close_decision(), CloseDecision::Close)
    }

    /// ESC 的处理：收浮层 / 关对话框，都没有时按 [`App::escape_closes_window`] 决定要不要
    /// 走关闭请求。
    ///
    /// `escape_closes_window=false` 时只收层、不碰窗口：此时连 `on_close_request` 也不问——
    /// 那是「窗口要关了」的询问，而这一下根本不打算关。
    fn resolve_escape(&mut self) -> CloseDecision {
        if !self.escape_closes_window {
            return match self.dismiss_top_layer() {
                true => CloseDecision::Peel,
                false => CloseDecision::Nothing,
            };
        }
        self.resolve_close_decision()
    }

    /// ESC / 快捷键的关闭裁定：区分「收了层」（界面动了，必须重绘）与「拒绝 / 放行」
    /// （界面没动，或平台层接手后重绘无意义）。[`Self::resolve_close`] 的 bool 口径
    /// 分不出这两者，而键盘路径的返回值正是平台层要不要失效窗口的唯一依据——
    /// 分不出时收层会被当成「没动界面」跳过重绘，浮层信号已翻、`needs_full` 已置，
    /// 屏幕上却赖着不走，直到下一次鼠标移动才消失（真机暴露：verify_batch §6）。
    fn resolve_close_decision(&mut self) -> CloseDecision {
        // 防自我递归：`on_close_request` 的回调里再调 `ctx.request_close()` 会经
        // `apply_app_effects` 回到这里。那种写法本就没有意义（正在回答"能不能关"），
        // 直接放行不再重入。
        if self.resolving_close {
            return CloseDecision::Close;
        }
        self.resolving_close = true;
        let out = self.resolve_close_decision_inner();
        self.resolving_close = false;
        out
    }

    fn resolve_close_decision_inner(&mut self) -> CloseDecision {
        if self.dismiss_top_layer() {
            return CloseDecision::Peel;
        }
        // 无层可收时询问 close_handler，默认允许关闭。
        let allowed = self.ask_close_handler();
        if allowed && self.hide_on_close {
            self.pending_window_op = Some(WindowOp::Hide);
            return CloseDecision::Hide;
        }
        if allowed {
            CloseDecision::Close
        } else {
            CloseDecision::Nothing
        }
    }

    /// 收起最顶层的一层：先锚定浮层，再对话框。收了一层返回 true（并升整窗重绘）。
    fn dismiss_top_layer(&mut self) -> bool {
        // 锚定浮层排在对话框之前：浮层多半是从对话框**内部**的控件展开的（设置对话框
        // 里的取色盘），先关对话框会把还开着的浮层一起吞掉，ESC 就少了一级。
        if self.tree.close_topmost_overlay() {
            self.damage.needs_full = true;
            return true;
        }
        // 其次关闭本窗口最顶层的可见对话框（不退出窗口）。
        if self.tree.close_topmost_modal() {
            // 对话框被关闭，需要重绘以隐藏遮罩。
            self.damage.needs_full = true;
            return true;
        }
        false
    }

    /// 询问关闭请求拦截器（[`App::on_close_request`]），无拦截器时默认放行。
    ///
    /// 闭包先 `take` 出来再借树：`run_detached` 要 `&mut self.tree`，而闭包挂在同一个
    /// `self` 上，不取出就是两次可变借用。跑完放回，且**只在回调没自己换过拦截器时**
    /// 放回（对齐 `call_on_event` 的取出—放回契约）。
    ///
    /// 树上没有根节点时借不出 `EventCtx`，回调整个跳过并放行关闭：那种状态下已经没有
    /// 界面可保护，挡住关闭只会让窗口关不掉。
    fn ask_close_handler(&mut self) -> bool {
        let Some(mut h) = self.close_handler.take() else {
            return true;
        };
        let Some(root) = self.tree.root else {
            self.close_handler = Some(h);
            return true;
        };
        let mut allowed = true;
        let res = self.tree.run_detached(root, |ctx| allowed = h(ctx));
        if self.close_handler.is_none() {
            self.close_handler = Some(h);
        }
        self.apply_app_effects(res);
        allowed
    }

    /// App 级回调（`on_interval` / `channel` 的 `on_message` / `on_close_request`）借
    /// [`EventCtx`] 的统一时机：以**根节点**为 `self_id`（这些回调不属于任何控件），
    /// 副作用交 `apply_dispatch_effects` 落地——与指针/键盘分发同一条消费路径。
    ///
    /// `self_id` 取根节点的后果，写进各自的 rustdoc 供调用方预期：`ctx.bounds()` 是整个
    /// 客户区、`mark_dirty()` 等于整窗失效、`request_focus()` 把焦点落在根容器上；
    /// `capture()` 无效（`run_detached` 丢弃捕获请求——没有指针事件可捕获）。
    ///
    /// 焦点来源按 `Pointer` 记：这些回调不在键盘导航中，不该点亮焦点环。
    /// 完事置 `needs_relayout`——回调可以经 `ctx.tree_mut()` 改结构，交给 render 里的
    /// 结构签名去判本帧走局部还是整窗（与键盘路径同款保守）。
    ///
    /// 其间的焦点转移不通知失焦（`in_app_callback`）：定时器把焦点要走不是用户离开。
    fn apply_app_effects(&mut self, res: DispatchResult) {
        let prev = std::mem::replace(&mut self.focus.in_app_callback, true);
        let (_, damage, _) = self.apply_dispatch_effects(res, FocusSource::Pointer, None);
        self.focus.in_app_callback = prev;
        self.apply_damage(damage);
        self.damage.needs_relayout = true;
    }

    /// 跑应用的激活态回调（`App::on_window_activated`），并落地它请求的副作用。
    /// 取出再放回的理由同 [`Self::run_show_handler`]。
    fn run_activate_handler(&mut self, active: bool) {
        let Some(mut f) = self.activate_handler.take() else {
            return;
        };
        let root = self.tree.root;
        if let Some(root) = root {
            let res = self.tree.run_detached(root, |ctx| f(ctx, active));
            self.apply_app_effects(res);
        }
        self.activate_handler = Some(f);
    }

    /// 逻辑尺寸变了就报给应用（`App::on_resize` / `Window::on_resize`），并落地它请求的副作用。
    ///
    /// 在 `render` 里、布局之前调用：回调写的信号本帧布局就读得到。副作用走与激活回调相同的
    /// `apply_app_effects`（它会置重排，而尺寸变化本就要重排，不多花一次）。
    /// 取出再放回的理由同 [`Self::run_show_handler`]。
    fn report_resize(&mut self, logical: Size) {
        if self.last_reported_size == Some(logical) {
            return;
        }
        let Some(mut f) = self.resize_handler.take() else {
            return;
        };
        self.last_reported_size = Some(logical);
        if let Some(root) = self.tree.root {
            let res = self.tree.run_detached(root, |ctx| f(ctx, logical));
            self.apply_app_effects(res);
        }
        self.resize_handler = Some(f);
    }

    /// 跑应用的唤起回调（`App::on_show`），并落地它请求的副作用。
    ///
    /// 借 ctx 走 `run_detached`，与菜单动作、`on_close_request` 同一条路——回调因此能
    /// `ctx.toast_ok` / `ctx.request_close` / 改信号，与控件回调齐平。
    /// 回调先取出再放回：它可能反过来再触发一次唤起（`ctx` 能请求窗口操作），
    /// 独占借用会当场冲突。
    fn run_show_handler(&mut self) {
        let Some(mut f) = self.show_handler.take() else {
            return;
        };
        let root = self.tree.root;
        if let Some(root) = root {
            let res = self.tree.run_detached(root, |ctx| f(ctx));
            self.apply_app_effects(res);
        }
        self.show_handler = Some(f);
    }

    /// 落地**已决定**的关闭（`EventCtx::force_close`）：`hide_on_close` 时转为隐藏，
    /// 但不问 `close_handler`、也不先关对话框。
    ///
    /// 关闭意图有两类，走两条路，别搞混：
    /// - **用户请求关闭**（系统 × / Alt+F4 / ESC / 自绘 × 按钮 / `ctx.request_close()`）
    ///   → [`Self::resolve_close`]：关顶层对话框 → 问 `on_close_request` → `hide_on_close`。
    /// - **应用已决定关闭**（`ctx.force_close()`）→ **本函数**。
    ///
    /// 自绘 × 按钮曾经走本函数（`request_close` 当时表示"应用已决定"），后果是
    /// `on_close_request` 拦得住 Alt+F4 却拦不住 ×——而无边框窗口的 × 恰恰是主入口，
    /// 守卫因此形同虚设。现在它与系统 × 同走决策链。
    fn apply_close_intent(&mut self) {
        if self.hide_on_close {
            self.pending_window_op = Some(WindowOp::Hide);
        } else {
            self.close = true;
        }
    }

    fn new(
        root: Element,
        cfg: &WindowConfig,
        theme_src: ThemeHandle,
        bg: Color,
        bg_follows_theme: bool,
        hotkey_ops: Rc<RefCell<Vec<(usize, crate::event::HotkeyOp)>>>,
        intervals: Vec<(std::time::Duration, AppCallback)>,
        close_handler: Option<CloseHandler>,
        show_handler: Option<ShowHandler>,
        shortcut: Option<ShortcutHandler>,
        system_theme: Option<SystemThemeHandler>,
        hide_on_close: bool,
    ) -> Self {
        // 尽早注入，使首个事件（首帧渲染前）也能读到正确主题。
        let theme = theme_src.current();
        crate::theme::set_current(theme.clone());
        // 同理尽早注入窗口状态：平台的首次 `on_window_state` 要等到建窗完成，而
        // `root.build` 期间就可能有人读它。这一份从建窗配置推导，能力位已经是对的。
        let window_state = crate::event::WindowState::from_config(cfg.resizable);
        crate::event::set_window_state(window_state);
        let mut tree = Tree::new();
        // 只有无边框且可缩放的窗口，客户区边上才压着一圈缩放边框（见
        // `scrollbar::WINDOW_EDGE_INSET`）；其余窗口的滚动条直接贴边。这里按建窗配置定一次，
        // 而 win32 `handle_nchittest` 读的是运行期样式位——将来若能在运行期改可缩放，两处
        // 要一起改。
        if !(cfg.frameless && cfg.resizable) {
            tree.scroll_edge_inset = 0;
        }
        tree.root = Some(root.build(&mut tree));
        tree.clipboard = Some(Box::new(crate::platform::Clipboard));
        let (interval_durs, interval_cbs): (Vec<_>, Vec<_>) = intervals.into_iter().unzip();
        Self {
            tree,
            engine: PlatformTextEngine::new(),
            #[cfg(feature = "i18n")]
            lang_seen: None,
            preedit_node: None,
            composing_node: None,
            hover: None,
            capture: None,
            close: false,
            scale: 1.0,
            focus: FocusState::default(),
            menu: MenuHost::default(),
            toast: ToastHost::default(),
            tooltip: TooltipState::default(),
            hint: hint::HintState::default(),
            scroll: ScrollState::default(),
            last_hit: None,
            damage: DamageState::default(),
            logical_size: Size::new(0, 0),
            theme,
            theme_src,
            start: std::time::Instant::now(),
            pending_window_op: None,
            pending_dialog: None,
            bg,
            bg_follows_theme,
            hotkey_ops,
            title_src: None,
            // 以建窗标题为起点：平台已经拿这一份建了窗，首次轮询不该把同样的字再推一遍。
            title_last: cfg.title.clone(),
            swallow_up: false,
            pending_menu: None,
            host_id: crate::sync::next_host_id(),
            decoration: false,
            interval_cbs,
            interval_durs,
            show_fps: std::env::var("WINDUI_FPS").is_ok_and(|v| v != "0" && !v.is_empty()),
            window_outline: None,
            outline_policy: cfg.window_outline,
            close_handler,
            show_handler,
            activate_handler: None,
            resize_handler: None,
            last_reported_size: None,
            shortcut,
            system_theme,
            hide_on_close,
            // 参数表已经有 12 个位置参数，这一项跟 `title_src` 一样建完再塞
            hide_on_minimize: false,
            escape_closes_window: true,
            resolving_close: false,
            pending_windows: Vec::new(),
            scope: None,
            wants_anim: false,
            next_delay: 0,
            window_active: true,
            last_present: None,
            frameless: cfg.frameless,
            system_menu: cfg.system_menu,
            menu_trigger: cfg.menu_trigger,
            window_state,
        }
    }

    /// 把帧时钟同步到当前时刻并返回它。
    ///
    /// `anim::clock_ms()` 是控件唯一的时间源，而这里是它唯一的写入点。若只在 render 里刷，
    /// 空闲不出帧期间它会冻结在上一帧，控件在**事件路径**读到的便是「上一帧几点」而非
    /// 「现在几点」——两次交互之间的静默期会被整段算进任何基于它的时长判定（长按、双击、
    /// 拖动速度）。故事件分发前也刷一次，使 `EventCtx::now_ms()` 始终可信。
    ///
    /// 对动画相位无影响：所有 `Transition::retarget` 都在 paint 路径，那里本就会再刷一次。
    fn sync_clock(&self) -> u64 {
        let now = self.start.elapsed().as_millis() as u64;
        crate::anim::set_clock_ms(now);
        // 返回实际生效的时钟：被钉住时（截图取中间帧、测试）是钉住的值，惯性滑动与补间
        // 才走同一条时间线。没钉住时与 `now` 相同。
        crate::anim::clock_ms()
    }

    /// 无边框窗口的标题栏右键：控件树没人认领这次右键时，补上窗口系统菜单。
    ///
    /// **补在分发之后**，覆盖机制就是白拿的：拖动区节点上写了 `on_context_menu` 的话，
    /// `res.menu` 已被用户的构建器填满，这里直接不插手——不需要另立一套优先级规则。
    ///
    /// 判据用 `drag_hit_at` 而**不是**"命中节点带 window_drag"：它与 win32 在
    /// `WM_NCHITTEST` 里答 HTCAPTION 用的是同一个函数。两边若各判各的，就会出现
    /// "这块地方拖得动却不弹菜单"（或反过来）的错位。
    fn fill_system_menu(
        &self,
        ev: crate::event::PointerEvent,
        res: &mut crate::core::DispatchResult,
    ) {
        // 默认接管限 Windows 与 Linux（两者的桌面都有标题栏右键出窗口菜单的惯例，平台层
        // 也都推送窗口状态）。macOS 没有这个惯例，更要紧的是它的平台层还不推送窗口状态
        // （`on_window_state` 未实现），真弹出来「还原」会永远是灰的、「最大化」在已放大
        // 时也还亮着——宁可不弹，也不弹一个状态说谎的菜单。
        // 想在 macOS 上自己做，`window_state()` 与 `system_menu_items()` 照常可用。
        if !cfg!(any(target_os = "windows", target_os = "linux")) {
            return;
        }
        if !self.frameless
            || !self.system_menu
            || ev.kind != PointerKind::Down
            || ev.button != crate::event::MouseButton::Right
            || res.menu.is_some()
            // 这一按已被树层消费（浮层「收起即吞」）：到此为止，不再另弹菜单。拖动区本身
            // 不消费按下（`drag_hit_at` 为真即不是控件），所以这条不会误伤正常的标题栏右键。
            || res.consumed
            || !self.tree.drag_hit_at(ev.pos)
        {
            return;
        }
        res.menu = Some(crate::event::MenuRequest {
            pos: ev.pos,
            items: crate::event::system_menu_items(),
            min_width: 0,
            anchor_top: None,
            // 无粘滞项（四项点完即走），故不需要重建器。
            rebuild: None,
            bar: None,
            click_through: true,
        });
        res.consumed = true;
        // 请求重绘。平台层只在 `on_pointer` 返回 true 时才 `InvalidateRect`——不置它，
        // 菜单已经建在宿主里了却一直不上屏，直到下一次鼠标移动凑巧触发一帧。
        // 脏区那一半不用操心：`menu.is_open()` 会把本帧升成整窗（见 `damage.rs` 的 overlay）。
        res.repaint = true;
    }

    /// 右键菜单一律在**松开**时才弹（桌面惯例；原生标题栏、资源管理器皆如此）。
    ///
    /// 控件（TextInput 的编辑菜单）、`on_context_menu`、标题栏系统菜单都是在右键 `Down`
    /// 上产出 `MenuRequest` 的——统一在这里截下来暂存，等配对的 `Up` 再放行，各处无需
    /// 各改各的。按下仍照常生效（输入框的光标/选区落点），只是菜单延后。
    ///
    /// 松开处离按下处超过 `RIGHT_CLICK_SLOP` 则作罢（按住拖开再松 = 反悔）；比的是距离
    /// 而不是命中节点——行里有图标/文字等子节点时，手抖一像素落到邻居上不该取消。
    /// 无锚点的菜单位置取松开处。暂存只活到下一次任意按下，免得没等到 `Up`（捕获丢失）的残留串到后面。
    fn defer_right_click_menu(
        &mut self,
        ev: crate::event::PointerEvent,
        res: &mut crate::core::DispatchResult,
    ) {
        use crate::event::MouseButton;
        if ev.kind == PointerKind::Down {
            self.pending_menu = None;
        }
        // 按下即弹的策略：什么都不用拦，菜单照常在 Down 上开（并由 `held_open` 支持滑选）。
        if ev.button != MouseButton::Right || self.menu_trigger.on_press() {
            return;
        }
        match ev.kind {
            PointerKind::Down => {
                if let Some(req) = res.menu.take() {
                    self.pending_menu = Some(PendingMenu { req, down: ev.pos });
                }
            }
            PointerKind::Up => {
                let Some(p) = self.pending_menu.take() else {
                    return;
                };
                let far =
                    (ev.pos.x - p.down.x).abs().max((ev.pos.y - p.down.y).abs()) > RIGHT_CLICK_SLOP;
                if far {
                    return;
                }
                let mut req = p.req;
                if req.anchor_top.is_none() {
                    req.pos = ev.pos;
                }
                res.menu = Some(req);
                res.consumed = true;
                res.repaint = true;
            }
            _ => {}
        }
    }

    /// 本宿主开始干活了：把**属于这个窗口**的状态注入线程局部。
    ///
    /// 回答的是"现在跑的是哪个窗口"，不是"这个值变了没有"——所以无条件写，
    /// 不做脏检查。同线程多窗口下省掉这一次，A 窗的标题栏菜单就会照着 B 窗的
    /// 最大化状态画。
    ///
    /// **新增任何会跑用户回调或绘制的 `AppHandler` 方法时，先调它。** 漏掉的症状是
    /// 那条路径上读到的窗口状态属于上一个活动的窗口——单窗口下永远看不出来。
    fn enter(&self) {
        crate::event::set_window_state(self.window_state);
    }

    /// 结构变化后按当前指针位置重新求值 hover：合成一个 Move 事件复用既有的 Enter/Leave
    /// 逻辑——旧 hover 节点若被新浮层遮住会收到 Leave（清掉残留高亮），指针下的新节点收到
    /// Enter。修正"模态弹出/关闭、切页等在光标静止时改变命中节点导致 hover 卡住"。
    /// 菜单浮层有独立命中逻辑，激活时跳过。
    /// 菜单收起后按此刻的指针位置（`tooltip.pos`）重判悬停。
    ///
    /// 菜单开着时指针事件全归浮层，树上的悬停还停在开菜单之前的节点上——多半就是弹出
    /// 菜单的那个按钮，不重判它就一直亮着悬停态，直到鼠标再动一下。悬停换了人就重新计时
    /// 悬停提示（否则 `since_ms` 是很久以前的值，提示在刚收起菜单的地方瞬间弹出）；收起
    /// 菜单的是一次按下（`kind == Down`）则与普通按下一样抑制提示。动作改了树的话命中
    /// 用的是旧布局，结构签名一变 `relayout_if_needed` 会再重判一次。
    fn resync_hover_after_menu(&mut self, kind: Option<PointerKind>) {
        let old = self.hover;
        self.resync_hover_after_relayout();
        if self.hover != old {
            self.tooltip.since_ms = self.start.elapsed().as_millis() as u64;
        }
        if kind == Some(PointerKind::Down) {
            self.tooltip.suppressed = true;
        }
        self.damage.needs_full = true;
    }

    fn resync_hover_after_relayout(&mut self) {
        if self.menu.is_open() {
            return;
        }
        let mut hover = self.hover;
        let mut capture = self.capture;
        let _ = self.tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Move, self.tooltip.pos, MouseButton::Left),
            &mut hover,
            &mut capture,
        );
        self.hover = hover;
        self.capture = capture;
    }

    /// 一次分发的副作用消费（指针与键盘共用）。返回 `(repaint, damage, consumed)`
    /// ——这三项与事件类型强相关（Move 走局部、Escape 要看有没有被消费），交调用方处理。
    ///
    /// **刻意用解构而非逐字段读取**：`DispatchResult` 新增字段时这里会编译失败，逼作者
    /// 当场决定它归谁管。此前两条路径各自手写消费，键盘侧漏掉 `menu` 与 `focus` 没有
    /// 任何征兆——请求型副作用漏接是静默的，表现只是"按空格没反应"。
    ///
    /// `blur_at`：指针路径专用。`Some(pos)` 表示本次是可参与失焦裁决的按下（Down 且
    /// 事件前无捕获）；无人请求焦点时据此判断该不该清空。必须留在 `focus` 的 else 位置，
    /// 挪到 `menu` 之后会让"右键点空白"的菜单 target 从旧焦点变成 root。
    fn apply_dispatch_effects(
        &mut self,
        res: DispatchResult,
        focus_from: FocusSource,
        blur_at: Option<Point>,
    ) -> (bool, DamageReq, bool) {
        let DispatchResult {
            mut repaint,
            damage,
            close,
            close_forced,
            focus,
            release,
            consumed,
            menu,
            open_url,
            window_op,
            toast,
            dialog,
            open_windows,
        } = res;
        // 本次分发造成的用户失焦，推迟到本函数末尾才通知（见那里）。
        let mut blurred = None;
        // 开窗请求排队：平台在事件分发完全返回后 `take_new_windows` 取走并建窗。
        self.pending_windows.extend(open_windows);
        if let Some(f) = focus {
            let old = self.focus.current;
            self.tree.set_focused(Some(f), old);
            self.focus.current = Some(f);
            match focus_from {
                // 鼠标聚焦不显示焦点环，保持纯鼠标操作的纯净观感。
                FocusSource::Pointer => {
                    self.focus.visible = false;
                    // 焦点在两个控件之间转移时必须整窗：**旧**焦点要重绘才能擦掉自己的
                    // 光标与焦点环，而它没有收到本次事件，压根不在脏区里——脏区只来自
                    // 被点中的那个控件。多个文本框互相点击时的光标竖条残留就是这么来的，
                    // 新框画出光标、旧框的光标仍留在后备缓冲里，直到下一次全窗刷新。
                    //
                    // 不改成"把旧节点矩形并进脏区"，与下面 blur 分支同理：焦点环画在节点
                    // 框外 1px，而此刻旧节点的 focused 已置 false，按它的脏区走会残留一圈。
                    // 焦点转移是人手点击的频率，整窗一帧换取正确性是划算的。
                    if old.is_some_and(|o| o != f) {
                        self.damage.needs_full = true;
                    }
                }
                // 键盘聚焦相反——本来就在键盘导航中。焦点环跨节点变化 → 整窗。
                FocusSource::Keyboard => {
                    self.focus.visible = true;
                    self.damage.needs_full = true;
                }
            }
            blurred = Some((old, Some(f)));
        } else if let Some(pos) = blur_at {
            // 点在当前焦点控件之外 → 清空焦点（网页 blur 语义：焦点归属由宿主每次按下
            // 重新裁决，而不是"没人认领就维持原样"）。菜单栏例外，见
            // [`Widget::preserves_focus`]：那一下若也清焦点，点开过菜单之后整个窗口
            // 的快捷键就都没了。
            if let Some(f) = self.focus.current {
                if !self.tree.hit_inside(pos, f) && !self.tree.hit_preserves_focus(pos) {
                    self.tree.set_focused(None, Some(f));
                    self.focus.current = None;
                    self.focus.visible = false;
                    // 焦点环画在节点框外 1px，而 damage_rect 的额外余量只对 focused 节点
                    // 给足；此刻 focused 已置 false，按脏区走会残留一圈，故整窗。
                    self.damage.needs_full = true;
                    repaint = true;
                    blurred = Some((Some(f), None));
                }
            }
        }
        if close_forced {
            self.apply_close_intent();
        } else if close && self.resolve_close() {
            self.close = true;
        }
        // 浮层菜单。target 是 SendKey 动作的派发对象：优先当前焦点控件（如 TextInput
        // 的右键剪贴板项），否则回退根节点（on_context_menu 容器不可聚焦，其菜单项多为
        // Run 闭包、不依赖 target）。
        if let Some(req) = menu {
            if let Some(target) = self.focus.current.or(self.tree.root) {
                self.open_menu(req, target);
                // 菜单是画在窗口里的浮层，开了就得重画——不能指望别的事件顺带。
                // 客户区右键碰巧总有紧随的抬起 / 移动带出一帧，看不出缺这一句；自绘
                // 标题栏的右键却是平台合成的**单个**按下（见 win32 `nc_right_click`），
                // 后面再没有客户区事件：菜单已经开了却不上屏，等鼠标一动才冒出来，
                // 用户看到的就是"第一次右键没反应"。
                repaint = true;
            }
        }
        // 链接点击等：交平台用默认程序打开。
        if let Some(url) = open_url {
            platform::open_url(&url);
        }
        // 窗口操作（自定义标题栏按钮）：暂存，平台分发后轮询执行（需 hwnd）。
        if window_op.is_some() {
            self.pending_window_op = window_op;
        }
        // 原生文件对话框：暂存，待事件分发完全返回、OS 捕获同步后再执行，避免在事件
        // 回调栈内重入阻塞式模态对话框（见 DialogRequest 文档）。
        if dialog.is_some() {
            self.pending_dialog = dialog;
        }
        // 轻提示：居中浮层 + 淡入淡出 + 定时消失。
        if let Some(req) = toast {
            self.show_toast(req);
        }
        // 失焦通知放在最后：本次分发自己的副作用（菜单的派发对象取 `focus.current`、
        // 关窗、toast）先按本次的焦点态落定，失焦回调里再要焦点（校验失败留在原框）
        // 也不会把刚弹出的菜单错派给别的控件。代价：同一次分发若既转焦点又请求关窗，
        // `on_close_request` 先于提交执行、看到的是提交前的状态。常见路径碰不到——按钮
        // 在 Down 转焦点、在 Up 才关窗，提交早在 Down 那次分发里跑完了。
        // 本次分发里控件交出的焦点（`EventCtx::release_focus`）。在上面的转移之后：焦点
        // 已转给别人时请求者不再持有焦点，这一步自然什么都不做；在菜单之后：菜单的派发
        // 对象按交出前的焦点取。被清掉的那个照常收到失焦通知（与点空白清焦点同一口径）。
        if let Some(f) = self.apply_release(&release) {
            repaint = true;
            blurred = match blurred {
                // 同一次分发里先转来又被交出：通知最初失焦的那个，转来的没来得及"拥有"焦点。
                Some((old, _)) => Some((old, None)),
                None => Some((Some(f), None)),
            };
        }
        if let Some((old, new)) = blurred {
            repaint |= self.notify_blur(old, new, focus_from);
        }
        (repaint, damage, consumed)
    }

    // ---- 渲染调度：`render` 拆出的各阶段 ----

    /// 帧起始：排空跨线程通道、刷新主题快照与清屏色。
    fn begin_frame(&mut self) {
        // 先于排空通道：`on_message` 回调拿到的 EventCtx 也该读到本窗口的状态。
        self.enter();
        self.drain_channels();
        // 窗口激活态注入线程局部，供光标判定要不要闪（与帧时钟、主题快照同一套路数：
        // 多窗口下每帧各注各的）。
        crate::ui::caret::set_window_active(self.window_active);
        // 从运行期句柄刷新主题快照（热切换下一帧生效），注入线程局部供控件读取。
        //
        // 主题 / 语言换了就**整窗重排**，判据是快照指针变没变，而不是 `set` 时发出的
        // `anim::request_repaint`：那一位是帧概念，本帧 `render` 开头的 `reset_request`
        // 会先把它清掉——在控件回调里换语言，请求活不到下一帧，那一帧只按按钮自己的小
        // 脏区局部重画，别处文字停在旧语言上（「第一次点语言按钮没反应」）。指针比对
        // 也顺带覆盖了别的窗口里换的、以及 `LocaleHandle::reload`。
        let theme = self.theme_src.current();
        #[cfg(feature = "i18n")]
        let lang = crate::i18n::current();
        #[cfg(feature = "i18n")]
        let lang_changed = self
            .lang_seen
            .as_ref()
            .is_some_and(|seen| !Rc::ptr_eq(seen, &lang));
        #[cfg(not(feature = "i18n"))]
        let lang_changed = false;
        if !Rc::ptr_eq(&theme, &self.theme) || lang_changed {
            self.damage.needs_full = true;
            self.damage.needs_relayout = true;
        }
        // 菜单的三档字号（正文 / 副标题 / 快捷键）来自 metrics，变了同样要重量宽度。
        let (m0, m1) = (&self.theme.metrics, &theme.metrics);
        let family_changed = theme.font_family != self.theme.font_family
            || (m0.font_md, m0.font_sm, m0.font_xs) != (m1.font_md, m1.font_sm, m1.font_xs);
        #[cfg(feature = "i18n")]
        {
            self.lang_seen = Some(lang);
        }
        self.theme = theme;
        crate::theme::set_current(self.theme.clone());
        // 菜单宽度只在打开时量一次；开着菜单换了默认字族（典型是粘滞的「字体」菜单项）
        // 或字号档位，就按新字体重量。须在 `set_current` 之后：测量读的是线程局部的新主题。
        if family_changed {
            self.remeasure_menu();
        }
        // 清屏色随主题（未经 App::bg 显式固定时）：暗色主题下窗口底色同步转暗。
        if self.bg_follows_theme {
            self.bg = self.theme.palette.bg;
        }
    }

    /// 跨线程消息：渲染前在 UI 线程一次性排空所有通道，每条消息借一个 App 级
    /// [`EventCtx`] 交给 `on_message`（见 [`Self::apply_app_effects`] 对 `self_id` 的说明），
    /// 副作用与控件回调走同一条消费路径。
    ///
    /// 契约：一帧 render 消费所有 pump 的全部积压消息（唤醒合并/批处理）——
    /// 多个 channel 共享单一 Waker，勿改成每 pump 独立 wake/独立帧。
    ///
    /// pump 先整体摘下来再跑：pump 要 `&mut self.tree`，而它产出的副作用要整个
    /// `&mut self` 才能落地，同时持有两者过不了借用检查。运行期不会有人往 `pumps` 里
    /// 追加（`App::channel` 只在建窗前可调），故直接装回去是安全的。
    fn drain_channels(&mut self) {
        if self.decoration {
            return;
        }
        let Some(root) = self.tree.root else {
            return;
        };
        // 只有消费权的持有者排空：pump 借的是**本宿主的树**，产出的 toast/focus/menu
        // 会落到本窗口上。若谁先出帧谁消费，同一条消息的提示会随渲染次序在窗口间跳。
        if !crate::sync::claim_channel_owner(self.host_id) {
            return;
        }
        let mut pumps = crate::sync::take_pumps();
        if pumps.is_empty() {
            return;
        }
        let mut results = Vec::new();
        for pump in pumps.iter_mut() {
            results.append(&mut pump(&mut self.tree, root));
        }
        crate::sync::put_pumps(pumps);
        for mut res in results {
            // 关窗与窗口操作在这条路径上一律丢弃。通道消息是发给**应用**的，而这里
            // 恰好借了哪个窗口的树是实现细节（主窗关掉后就换了一个）——让一条后台消息
            // 去决定"关掉/最小化当前这个窗口"，目标是不确定的。窗口的开关本就该由那个
            // 窗口自己的交互或 `on_interval` 触发。
            //
            // `open_windows` 反而保留：开窗是应用级动作，由宿主排队后统一建窗，不依赖
            // 是哪棵树发起的——主窗关闭后仍能从通道里开出新窗口，正是本次把 pump 提到
            // App 级要换来的能力。
            res.close = false;
            res.close_forced = false;
            res.window_op = None;
            self.apply_app_effects(res);
        }
    }

    /// 交互/结构可能改变布局：先重排，再用结构签名判定本次是否仅为局部视觉变化。
    /// 签名变（显隐/位移/尺寸，如对话框弹出、切页）→ 影响区域不可局部化 → 升级整窗；
    /// 签名不变（打字、按钮、勾选）→ 沿用控件上报的交互脏区走 1ms 局部重绘。
    ///
    /// 返回本帧是否已经布局过（全窗路径据此跳过重复的 `layout_root`）。
    /// 推进交互式提示状态机并落实开合（见 [`hint`]）。
    fn step_hint(&mut self, now_ms: u64) {
        let anchor = self
            .hover
            .and_then(|h| self.tree.hint_of(h))
            .map(|(a, _)| a);
        let tree = &self.tree;
        let tt = &self.theme.tooltip;
        let step = self.hint.step(
            anchor,
            |a| tree.hint_panel(a).is_some_and(|(_, s)| s.get()),
            now_ms,
            tt.open_delay_ms(),
            tt.close_delay_ms(),
        );
        if let Some(act) = step.act {
            self.apply_hint_act(act);
        }
        if let Some(at) = step.wake_at {
            crate::anim::request_repaint_after(at.saturating_sub(now_ms));
        }
    }

    /// 开 / 关某锚点的面板。同一时刻只开一个：开新的先关掉其余。
    fn apply_hint_act(&mut self, act: hint::Act) {
        match act {
            hint::Act::Open(a) => {
                if let Some((_, sig)) = self.tree.hint_panel(a) {
                    sig.set(true);
                }
            }
            hint::Act::Close(a) => {
                if let Some((_, sig)) = self.tree.hint_panel(a) {
                    sig.set(false);
                }
            }
        }
        // 面板显隐会改布局与浮层，升整窗。
        self.damage.needs_relayout = true;
        self.damage.needs_full = true;
    }

    fn relayout_if_needed(&mut self, logical: Size) -> bool {
        if !self.damage.needs_relayout {
            return false;
        }
        self.tree.layout_root(logical, &mut self.engine);
        self.note_layout_signature(true);
        self.damage.needs_relayout = false;
        true
    }

    /// 刚布局完：签名与上次比，变了就升整窗并做结构变化后的交互态修正，再记下新签名。
    ///
    /// 两条布局路径（重排请求 / 整窗帧补布局）都必须经过这里：只在一条上比较的话，
    /// 另一条直接覆盖 `last_layout_sig`，那次显隐变化就被它"吞掉"，再也触发不了修正——
    /// 多窗口下别的窗口写了共享信号、本窗只收到一次整窗失效时就是这样。
    ///
    /// `upgrade_full`：签名变了是否升整窗。整窗帧里调用时传 false——本帧已判为整窗、
    /// 标记已清，再置一次会留到下一帧，让本可局部的那帧白白整窗。
    fn note_layout_signature(&mut self, upgrade_full: bool) {
        let sig = self.tree.layout_signature();
        if self.damage.sig_valid && sig != self.damage.last_layout_sig {
            if upgrade_full {
                self.damage.needs_full = true;
            }
            // 结构变化（模态弹出/关闭、切页等）的两类交互态修正（对齐 Flutter MouseTracker /
            // Qt 模态弹出补发 leave 的做法）：
            // 1) 被隐藏的控件（如关闭它所在的对话框）重置其 hover/press 与补间，避免下次
            //    显示瞬间闪出旧的按下/悬停态；
            self.tree.reset_hidden_interactions();
            // 2) 在光标静止时被新浮层遮住的旧 hover 节点补发 Leave/Enter，清掉残留高亮。
            self.resync_hover_after_relayout();
        }
        self.damage.last_layout_sig = sig;
        self.damage.sig_valid = true;
    }

    /// 全窗帧的绘制前准备：补齐布局、上屏响应式 toast、刷新焦点、清除过期 toast。
    fn prepare_full_frame(&mut self, logical: Size, laid_out: bool, now_ms: u64) {
        // 重排块已布局过则跳过，避免重复 layout_root。
        if !laid_out {
            self.tree.layout_root(logical, &mut self.engine);
            self.note_layout_signature(false);
        }
        // 全窗路径的这次 layout 也可能有响应式 toast（上面 needs_relayout 未触发时）；
        // 本就走全窗重绘，取走后随本帧 paint 上屏即可。
        self.flush_pending_toasts();
        // 布局后结构稳定：刷新 Tab 顺序、模态移交、归一化失效焦点。
        // 重排块已经刷过就不重复（那一路同样在 layout 之后）。
        if !laid_out {
            self.refresh_focus();
        }
        // 过期 toast 先清除（需要 &mut self，必须在借用 self.engine 生成 canvas 之前完成）。
        self.retain_live_toasts(now_ms);
    }
}

/// 解析 `--key` 的键名，支持 `ctrl+` / `shift+` 前缀（可叠加，大小写不敏感）。
///
/// 只认**具名键**：字符输入走 `--type`，那条路不必逐个列举字符，也天然支持中文。
fn parse_key_spec(spec: &str) -> Option<crate::event::KeyEvent> {
    use crate::event::{Key, KeyEvent};
    let (mut ctrl, mut shift, mut alt, mut meta) = (false, false, false, false);
    let mut rest = spec;
    loop {
        let lower = rest.to_ascii_lowercase();
        if let Some(r) = lower.strip_prefix("ctrl+") {
            ctrl = true;
            rest = &rest[rest.len() - r.len()..];
        } else if let Some(r) = lower.strip_prefix("shift+") {
            shift = true;
            rest = &rest[rest.len() - r.len()..];
        } else if let Some(r) = lower.strip_prefix("alt+") {
            alt = true;
            rest = &rest[rest.len() - r.len()..];
        } else if let Some(r) = lower.strip_prefix("meta+") {
            meta = true;
            rest = &rest[rest.len() - r.len()..];
        } else {
            break;
        }
    }
    let key = match rest.to_ascii_lowercase().as_str() {
        "enter" | "return" => Key::Enter,
        "escape" | "esc" => Key::Escape,
        "tab" => Key::Tab,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "home" => Key::Home,
        "end" => Key::End,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "pageup" | "pgup" => Key::PageUp,
        "pagedown" | "pgdn" => Key::PageDown,
        "space" => Key::Space,
        "insert" | "ins" => Key::Insert,
        "menu" | "apps" => Key::ContextMenu,
        // 单击 Alt（激活菜单栏）：回放时展开成按下 + 松开两条，见 `screenshot_from_args`。
        "alt" => Key::Alt,
        "numpad+" => Key::NumpadAdd,
        "numpad-" => Key::NumpadSubtract,
        "numpad*" => Key::NumpadMultiply,
        "numpad/" => Key::NumpadDivide,
        // F1–F12：`--key F5`、`--key alt+f1`
        s if s.len() >= 2
            && s.starts_with('f')
            && s[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)) =>
        {
            Key::F(s[1..].parse().unwrap_or(1))
        }
        // 单个字符也放行（`--key ctrl+a` 全选）：Ctrl 组合在本库走 `Key::Other(vk)`，
        // 与 TextInput 对 Ctrl+A/C/V/X 的处理对齐。
        s if s.chars().count() == 1 => {
            let c = s.chars().next()?;
            if (ctrl || alt || meta) && c.is_ascii_alphabetic() {
                Key::Other(c.to_ascii_uppercase() as u32)
            } else {
                Key::Char(rest.chars().next()?)
            }
        }
        _ => return None,
    };
    Some(KeyEvent {
        key,
        pressed: true,
        shift,
        ctrl,
        alt,
        meta,
    })
}

/// 窗口四边 1px 外框（物理像素 1 px，见 `AppHandler::set_window_outline`）。
///
/// 四条边互不重叠（左右两条避开上下两行）：主题边框色半透明时，角上不会叠两层。
/// 坐标按物理尺寸 / 缩放算，不用取整后的逻辑尺寸——分数缩放下那样会差出半像素，
/// 右 / 下边线画到窗口外或缩进一像素。
pub(super) fn paint_window_outline(
    canvas: &mut dyn crate::render::Canvas,
    color: Option<Color>,
    size: Size,
    s: f32,
) {
    let Some(c) = color else { return };
    let (w, h, t) = (size.w as f32 / s, size.h as f32 / s, 1.0 / s);
    let p = Paint::fill(c);
    canvas.fill_rect(0.0, 0.0, w, t, &p);
    canvas.fill_rect(0.0, h - t, w, t, &p);
    canvas.fill_rect(0.0, t, t, h - 2.0 * t, &p);
    canvas.fill_rect(w - t, t, t, h - 2.0 * t, &p);
}

/// 帧耗时浮层（WINDUI_FPS=1）：左上角显示本帧渲染耗时与估算 fps，用于排查卡顿。
fn paint_fps(canvas: &mut dyn crate::render::Canvas, frame_t0: std::time::Instant) {
    let ms = frame_t0.elapsed().as_secs_f32() * 1000.0;
    let fps = if ms > 0.01 { 1000.0 / ms } else { 999.0 };
    let txt = format!("{ms:.1} ms  ~{fps:.0} fps");
    canvas.fill_round_rect(
        4.0,
        4.0,
        132.0,
        22.0,
        4.0,
        &Paint::fill(Color::rgba(0, 0, 0, 180)),
    );
    canvas.draw_text(
        &txt,
        Rect::new(10, 4, 126, 22),
        Color::rgba(0, 255, 120, 255),
        crate::spec::Align::Start,
        &crate::text::TextStyle::new(12.0),
    );
}

/// 渲染画像（`WINDUI_PROF=1` 或 `WINDUI_PROF_FILE=<路径>`）：打印本帧走的路径与耗时。
///
/// `gap` 是与**上一帧开始**的间隔：`ms` 只是本帧渲染耗时，真实帧率要看 `gap`
/// （渲染快但间隔长 = 事件稀疏；两者都大 = 渲染跟不上）。`renderer`/`size` 用来在
/// 日志里分清后端（D2D 恒整窗）与物理分辨率。
fn prof_frame(
    kind: &str,
    frame_t0: std::time::Instant,
    renderer: crate::platform::ActiveRenderer,
    size: Size,
    why: &str,
    work: crate::core::WorkStats,
) {
    use std::cell::Cell;
    thread_local! { static LAST: Cell<Option<std::time::Instant>> = const { Cell::new(None) }; }
    if crate::render::prof::enabled() {
        let gap = LAST
            .with(|l| l.replace(Some(frame_t0)))
            .map(|p| frame_t0.duration_since(p).as_secs_f64() * 1000.0);
        let gap = gap.map_or_else(|| "-".to_string(), |g| format!("{g:.1}"));
        crate::render::prof::log(&format!(
            "[prof] {kind} {:.2}ms gap={gap}ms {renderer:?} {}x{} {why}  work: layout={} measure={} arrange={} paint={} text={}  {}",
            frame_t0.elapsed().as_secs_f64() * 1000.0,
            size.w,
            size.h,
            work.layouts,
            work.measured,
            work.arranged,
            work.painted,
            work.text_measures,
            crate::render::prof::take_summary()
        ));
    }
}

impl AppHandler for UiHost {
    /// 一帧的调度流程：帧起始 → 惯性步进 → 条件重排 → 重绘决策 →（局部快路 |
    /// 全窗绘制 + 三层浮层）。各段的实质逻辑都在下面的私有方法与
    /// 子模块里，这里只负责顺序。
    fn render(&mut self, target: &mut dyn crate::render::RenderTarget, size: Size) {
        // 帧耗时计时（WINDUI_FPS=1 时在左上角显示，用于排查渲染开销）。
        let frame_t0 = std::time::Instant::now();
        // 本帧工作量的起点（`WINDUI_PROF` 画像里与耗时并列打印）。
        let work0 = self.tree.work_stats();
        self.begin_frame();
        // 动画：清上一帧请求/脏区并刷新帧时钟，绘制中控件可重新请求。
        crate::anim::reset_request();
        let now_ms = self.sync_clock();
        // 交互式提示的开合在布局前决定：开关面板会改显隐，本帧 layout 就要反映。
        self.step_hint(now_ms);
        // 惯性滑动：在布局前推进 scroll_y，本帧 arrange 据此钳制并重排。
        self.step_fling(now_ms);
        // pixmap 是物理像素；布局用逻辑坐标（物理 / scale），绘制时再 ×scale 放大。
        let s = self.scale;
        let logical = Size::new(
            (size.w as f32 / s).round().max(1.0) as i32,
            (size.h as f32 / s).round().max(1.0) as i32,
        );
        self.logical_size = logical;
        self.report_resize(logical);

        let laid_out = {
            let _g = crate::render::prof::scope(crate::render::prof::LAYOUT);
            self.relayout_if_needed(logical)
        };
        // 本帧重排过就刷新焦点——**不能只在全窗帧做**。结构变了而布局签名恰好没变
        // （就地编辑框收起又弹出、同尺寸的控件互换）会走局部重绘路径，那条路上若不刷，
        // `honor_autofocus` 就没有兑现的机会：新出现的输入框永远拿不到焦点，
        // 表现是「第一次好使，之后光标在框里闪却打不进字」。
        //
        // 放在 `decide_repaint` 之前：焦点变化自己也会置脏区（焦点环要重画），
        // 本帧就能一起决策，不必拖到下一帧。
        if laid_out {
            self.refresh_focus();
        }
        // 响应式相位（本帧 layout 内）可能发出 toast（如 toast_sink 监听 feedback 信号）。
        // 须在重绘决策前上屏：show_toast 置 needs_full 并使 overlay 成立，令新 toast 被绘制，
        // 否则会走局部重绘的 early-return 而漏画。
        self.flush_pending_toasts();

        let (do_full, damage) = self.decide_repaint(target, size);

        if !do_full {
            let damage = damage.expect("局部帧必有脏区（无脏区时 decide_repaint 判整窗）");
            // 两条局部路径的分岔点：软后端有 pixmap 可以直接落笔，GPU 后端的像素读不回来，
            // 靠目标自己的常驻色纹理 + scissor（见 `render_partial_gpu`）。
            if let Some(pixmap) = target.as_pixmap() {
                self.render_partial(pixmap, size, s, damage);
            } else {
                self.render_partial_gpu(target, size, s, damage);
            }
            self.finish_frame_damage();
            if crate::render::prof::enabled() {
                let why = format!(
                    "in={} {}",
                    std::mem::take(&mut self.damage.last_why_input),
                    self.damage.last_why
                );
                let work = self.tree.work_stats().since(work0);
                prof_frame(
                    "partial",
                    frame_t0,
                    self.tree.active_renderer,
                    size,
                    &why,
                    work,
                );
            }
            return;
        }

        // ---- 全窗重绘：完整布局 + 整树绘制 + 浮层；结果留在 pixmap 里供后续局部帧复用。----
        // 清底由这里做，不再由平台每帧无条件 fill：局部帧根本不需要清（内容随后被脏区
        // 覆盖），而那一次 fill 是整窗的，与脏区多小无关。
        //
        // 两条后端各铺各的底：软后端直接 fill pixmap；GPU 后端要等宿主宣告「本帧整窗」
        // 才清常驻纹理——开帧时清就得靠平台层预测这一帧是局部还是整窗，而预测错一次
        // 的代价是整窗内容丢失（见 `RenderTarget::begin_damage`）。
        target.begin_damage(None, self.bg);
        if let Some(pixmap) = target.as_pixmap() {
            pixmap.fill(tiny_skia::Color::from_rgba8(
                self.bg.r, self.bg.g, self.bg.b, self.bg.a,
            ));
        }
        self.last_present = None;
        {
            let _g = crate::render::prof::scope(crate::render::prof::PREP);
            self.prepare_full_frame(logical, laid_out, now_ms);
        }
        let outline = self.window_outline_color();
        // canvas 借的是 self.engine，与下面各浮层状态是不相交字段，借用安全。
        let mut canvas = target.make_canvas(&mut self.engine, s);
        self.tree.paint(&mut *canvas);
        self.tooltip.paint(
            &mut *canvas,
            &self.tree,
            self.hover,
            self.menu.is_open(),
            &self.theme,
            self.logical_size,
            now_ms,
        );
        self.toast
            .paint(&mut *canvas, &self.theme, self.logical_size, now_ms);
        // 菜单画在 toast 之后，确保菜单不被 toast 遮挡。
        self.menu.paint(&mut *canvas, &self.theme);
        paint_window_outline(&mut *canvas, outline, size, s);
        if self.show_fps {
            paint_fps(&mut *canvas, frame_t0);
        }
        drop(canvas);
        // 不再需要「种入后备缓冲」这一步：软后端的 pixmap 由平台跨帧持有且恒为 RGBA
        // （win32 另备 BGRA 上传缓冲，不再原地交换毁掉它），刚画好的这一帧本身就是下一个
        // 局部帧要复用的「上一帧画面」。此前每个整窗帧要为此整窗拷贝一次（1920×1080 的
        // 物理 2880×1676 下稳态 1.2ms，Windows 上被平台侧新增的拷贝抵消，净收益在 macOS）。
        // GPU 后端同理，它的上一帧在常驻色纹理上。
        self.finish_frame_damage();
        if crate::render::prof::enabled() {
            let why = format!(
                "in={} {}",
                std::mem::take(&mut self.damage.last_why_input),
                self.damage.last_why
            );
            let work = self.tree.work_stats().since(work0);
            prof_frame(
                "full",
                frame_t0,
                self.tree.active_renderer,
                size,
                &why,
                work,
            );
        }
    }

    fn on_pointer(&mut self, mut ev: crate::event::PointerEvent) -> bool {
        if crate::render::prof::enabled() {
            self.damage.last_why_input = format!("{:?}", ev.kind);
        }
        self.enter();
        self.sync_clock();
        // 物理坐标 → 逻辑坐标（布局与命中均在逻辑空间）。
        let s = self.scale;
        ev.pos = Point::new(
            (ev.pos.x as f32 / s).round() as i32,
            (ev.pos.y as f32 / s).round() as i32,
        );
        // 按下打断进行中的惯性滑动（点击/拖动停住动量，符合滚动视图习惯）。
        if ev.kind == PointerKind::Down {
            self.clear_fling();
        }
        // 菜单激活时独占指针：命中项/点外关闭，不下发到控件树。
        //
        // 例外是穿透菜单（右键菜单、菜单栏）点在浮层外的那一下：收起菜单，**同一下**继续
        // 往下分发——Windows 的右键菜单开着时点另一行，菜单收起且那一行被选中，不用点
        // 两次；右键点别处则直接换成那里的菜单。下拉不穿透（见 `MenuRequest::click_through`）。
        let mut closed_by_click_through = false;
        if self.menu.is_open() {
            // 菜单开着时也记下指针位置：键盘关掉菜单（Escape）时要按它重判悬停。
            // 菜单开着不画提示，这里改写 `tooltip.pos` 没有定位上的副作用。
            self.tooltip.pos = ev.pos;
            if self.menu_click_passes_through(ev) {
                self.close_menu();
                // 先重判再往下分发：树上的 Move 才重判悬停，而菜单开着期间的 Move 全被
                // 浮层吃了——不重判的话，这次 Down 落在空白处时弹菜单的按钮一直亮着。
                self.resync_hover_after_menu(Some(ev.kind));
                closed_by_click_through = true;
            } else {
                let handled = self.handle_menu_pointer(ev);
                // 点外面 / 点中项把菜单收起了：同上，按此刻位置重判悬停。
                if !self.menu.is_open() {
                    self.resync_hover_after_menu(Some(ev.kind));
                    return true;
                }
                return handled;
            }
        }
        // 菜单栏的键盘激活态被任何按下打断（点到栏标题上的那一下照常交给栏控件展开）。
        if ev.kind == PointerKind::Down {
            self.note_pointer_down();
        }
        // toast 浮层在控件树之上：命中则独占该事件。
        if self.toast.is_active() && self.handle_toast_pointer(ev) {
            return true;
        }
        // 关闭浮层的那次点击：Down 已关菜单，配对的 Up 在此吞掉（不重新激活下方控件）。
        // 新的一次按下（非关闭浮层）清掉标记，确保只吞紧随关闭的那一个 Up。
        match ev.kind {
            PointerKind::Up if self.swallow_up => {
                self.swallow_up = false;
                return false;
            }
            PointerKind::Down => self.swallow_up = false,
            _ => {}
        }
        let old_hover = self.hover;
        // 本次事件**之前**是否已有捕获：拖动过程中（按住不放）的按下不参与失焦判定。
        // 取事件前的值而非之后——Down 自身常会设置捕获，用之后的值会把"点在捕获型
        // 控件上"也算作拖动中，失焦就永远轮不到。
        let had_capture = self.capture.is_some();
        let mut hover = self.hover;
        let mut capture = self.capture;
        let mut res = self.tree.dispatch_pointer(ev, &mut hover, &mut capture);
        self.fill_system_menu(ev, &mut res);
        self.defer_right_click_menu(ev, &mut res);
        // 诊断快照：命中的是哪个节点、有没有被消费。用 `hit_test` 而不是 `hover`——
        // 后者在 Up/Leave 上会被清掉，而我们要记的是「这一下点到哪儿了」。
        let hit = self.tree.hit_test(ev.pos);
        self.last_hit = Some(crate::platform::PointerHit {
            node: hit,
            bounds: hit.map(|id| self.tree.abs_bounds(id)).unwrap_or_default(),
            consumed: res.consumed,
        });
        self.hover = hover;
        self.capture = capture;
        // 交互式提示：按下（点锚点固定 / 点面板固定）与悬停锚点变化都要出一帧。
        if ev.kind == PointerKind::Down {
            // 用命中测试而非 `hover`：`hover` 在 Down 上未必已指向被按的节点。
            let on_hint = hit.and_then(|h| self.tree.hint_of(h));
            if let Some(act) = self.hint.on_down(on_hint) {
                self.apply_hint_act(act);
            }
            if on_hint.is_some() {
                res.repaint = true;
            }
        }
        if hover != old_hover {
            let anchor = |id: Option<NodeId>| id.and_then(|h| self.tree.hint_of(h)).map(|x| x.0);
            if anchor(hover) != anchor(old_hover) {
                res.repaint = true;
            }
        }
        // 悬停提示：记录指针位置；悬停节点变化时重新计时（隐藏旧提示、对新节点计时）。
        // 按下抑制提示（点完控件不原地弹出盖住它），指针再次移动后解除抑制并重新计时。
        self.tooltip.pos = ev.pos;
        let now_ms = self.start.elapsed().as_millis() as u64;
        if hover != old_hover {
            self.tooltip.since_ms = now_ms;
            self.tooltip.suppressed = false;
            // tooltip 浮层画在控件自身范围之外（指针旁），普通 Label 又没有 hover
            // 视觉、不会主动上报 repaint——若不在此强制请求一次重绘，移出后旧提示
            // 残留不消失、移入后也要等到别的事件凑巧触发重绘才会出现（不稳定）。
            //
            // ★ 判据必须走 `node_tooltip`（与 `TooltipState::is_overlay`、与浮层自己的
            //   `paint` 同源），不能只看节点上的静态 `n.tooltip`：那样会漏掉控件的**动态**
            //   提示（`Widget::tooltip()`），于是带动态提示的控件正好落进上面这段注释描述
            //   的坑里——时而弹得出、时而要等别的事件凑巧重绘，表现为"悬停有时没反应"。
            //   一处判据只留一个出处，三处各写一份迟早再分家一次。
            let node_has_tooltip =
                |id: Option<NodeId>| id.is_some_and(|h| self.tree.node_tooltip(h).is_some());
            if node_has_tooltip(old_hover) || node_has_tooltip(hover) {
                res.repaint = true;
            }
        }
        match ev.kind {
            PointerKind::Down => {
                self.tooltip.suppressed = true;
                // 撤提示要出一帧：按下的若是不响应按下的节点（截断 Label 之类），
                // 没人请求重绘，平台就不失效窗口，提示一直留在屏上。
                if self.tooltip.shown.get() {
                    res.repaint = true;
                }
            }
            PointerKind::Move if self.tooltip.suppressed => {
                self.tooltip.suppressed = false;
                self.tooltip.since_ms = now_ms;
                // 原地移动解除抑制、悬停节点没变：上面"悬停变化"那支不会请求重绘。
                // 节点自己没有悬停视觉时就不出帧，排"到点那一帧"的 paint 没机会跑。
                if hover.is_some_and(|h| self.tree.node_tooltip(h).is_some()) {
                    res.repaint = true;
                }
            }
            _ => {}
        }
        // 可参与失焦裁决的按下：Down 且事件前无捕获（拖动中的按下不算）。
        let blur_at = (ev.kind == PointerKind::Down && !had_capture).then_some(ev.pos);
        let (repaint, damage, _) = self.apply_dispatch_effects(res, FocusSource::Pointer, blur_at);
        // 这一下按下打开了菜单：按键还按着，记下位置供「按住滑到某项上松开」判断。
        if ev.kind == PointerKind::Down && self.menu.is_open() {
            self.menu.held_open = Some(ev.pos);
        }
        // hover/拖动（Move）自包含（控件自身视觉）→ 直接用其脏区走局部。
        // 点击等可能改变布局/显隐 → 置 needs_relayout：render 重排后用结构签名判定，
        // 签名不变才用控件脏区走局部，变了（对话框/切页等）自动升级整窗。
        self.apply_damage(damage);
        if !matches!(ev.kind, PointerKind::Move) {
            self.damage.needs_relayout = true;
        }
        // 穿透收起的那一下：浮层没了必须出一帧，哪怕下面的控件对这次按下毫无反应——
        // 平台只在返回 true 时才失效窗口，否则面板像素留在屏上直到下一次事件。
        repaint || closed_by_click_through
    }

    fn request_full_frame(&mut self) {
        self.damage.needs_full = true;
    }

    fn on_shared_state_changed(&mut self) {
        // 整窗：变的是什么不知道（标签文字、显隐都可能），局部脏区覆盖不到。
        self.damage.needs_full = true;
        // 下一帧照常重排：结构签名比对、悬停重判、`refresh_focus` 都挂在帧里的那次布局上。
        self.damage.needs_relayout = true;
        // 而且**当场**跑一次响应式相位：`host_signal` 等只在这一相位里重建，不立刻拆掉
        // 旧数据的行，出帧之前任何一条走树的消息都会读到它们——指针 / 键盘、失活时收浮层
        // （菜单栏联动扫全树），以及无边框窗每次鼠标移动都先来的 `WM_NCHITTEST`
        // （`interactive_at` / `window_drag_at` 是 `&self`，补不了）。应用若已回收那些行的
        // 信号，读到就 panic，在窗口过程里直接 abort。
        //
        // 这是在**别的窗口**的分发收尾里调的，帧环境要自己备齐：本窗的窗口状态、帧时钟、
        // 主题快照（行构建器读主题；同一次回调里刚换主题的话，不注入就把旧配色烘进新行，
        // 而主题变化不会让 `DynList` 再重建）。窗口状态用完还给发起方——它之后的对话框
        // 回调还要读。主题只注入线程局部、不改 `self.theme`，下一帧 `begin_frame` 的指针
        // 比对照常能发现主题变了、整窗重排。
        let origin_state = crate::event::window_state();
        self.enter();
        self.sync_clock();
        crate::theme::set_current(self.theme_src.current());
        self.tree.run_reactive_updates();
        crate::event::set_window_state(origin_state);
    }

    fn pending_damage(&self) -> Option<crate::geometry::Rect> {
        // 逻辑 → 物理，并外扩一像素吸收取整误差。
        self.next_frame_damage()
            .map(|r| r.scaled(self.scale).inflate(1))
    }

    fn last_frame_damage(&self) -> Option<crate::geometry::Rect> {
        self.last_present
    }

    fn context_menu_on_press(&self) -> bool {
        self.menu_trigger.on_press()
    }

    fn on_dismiss_overlays(&mut self) -> bool {
        self.enter();
        self.dismiss_overlays()
    }

    fn on_window_activated(&mut self, active: bool) -> bool {
        // 失活先收浮层：Alt+Tab 切走、点到别的窗口，菜单不该还开着——与 Windows 一致。
        // 单击 Alt 的判定也一并作废：Alt+Tab 的那次按下不算"单击"，否则切回来松开 Alt
        // 会把菜单栏激活。
        let dismissed = !active && self.dismiss_overlays();
        if self.window_active == active {
            return dismissed;
        }
        self.window_active = active;
        // 应用的激活态回调：与「设置类程序回到窗口就刷新」同构。放在状态落定之后、只在真的变化时跑。
        self.enter();
        self.run_activate_handler(active);
        // 重绘一帧把光标切到（或切回）该有的状态：失活时它停在最后一帧的相位上，
        // 那可能正好是"淡到一半"，不重绘就定格成一根半透明的杠。
        //
        // 走整窗而非脏区：这一帧的目的就是让 caret 在新的激活态下重新决定自己，
        // 而失活前的最后一帧脏区未必覆盖得到它（比如刚好停在全灭相位、什么都没画）。
        self.damage.needs_full = true;
        true
    }

    fn on_system_theme_changed(&mut self, dark: bool) -> bool {
        self.enter();
        let Some(mut h) = self.system_theme.take() else {
            return false;
        };
        // 与 `run_show_handler` 逐行同款：`take` 出来再放回去，回调内才能安全地借
        // `self`（它多半要 `ThemeHandle::set`，而那会经 `EventCtx` 摸到树）。
        let root = self.tree.root;
        if let Some(root) = root {
            let res = self.tree.run_detached(root, |ctx| h(ctx, dark));
            self.apply_app_effects(res);
        }
        self.system_theme = Some(h);
        // 换主题不改结构，但所有颜色都变了——必须整窗重绘，局部脏区无从算起。
        self.damage.needs_full = true;
        self.damage.needs_relayout = true;
        true
    }

    fn on_window_shown(&mut self) -> bool {
        self.enter();
        // 让 autofocus 重新兑现一次：从托盘/热键唤起是一段新交互的开始，与页面重新载入
        // 同构——查询框该重新拿到焦点、上次的词该重新被全选。没有这一步，第二次唤起时
        // 焦点还停在上次离开的地方，`autofocus_select_all` 的"全选"也不会再发生。
        self.rearm_autofocus();
        // 结构未变，故不能只靠脏区：焦点与选区都是纯视觉变化，必须整窗，理由同
        // `refresh_focus` 之后的那次重绘。
        self.damage.needs_relayout = true;
        self.damage.needs_full = true;
        self.run_show_handler();
        true
    }

    fn last_pointer_hit(&self) -> Option<crate::platform::PointerHit> {
        self.last_hit
    }

    fn drawn_texts(&mut self) -> Vec<inspect::DrawnText> {
        self.enter();
        // 录一遍「控件树 + 宿主菜单」的绘制。提示与 toast 不录：它们的 paint 会推进自身
        // 状态（显隐标记、过期计时），检视不该改变界面；它们上面也没有要点的东西。
        let mut canvas =
            inspect::RecordingCanvas::new(&mut self.engine, self.scale, Some(&self.tree.painting));
        self.tree.paint_for_inspection(&mut canvas);
        let mut texts = canvas.texts;
        let mut canvas = inspect::RecordingCanvas::new(&mut self.engine, self.scale, None);
        self.menu.paint(&mut canvas, &self.theme);
        texts.append(&mut canvas.texts);
        // 被遮住的字点不到：对话框开着时底下页面的字照样画了（在遮罩之下），按字找到它、
        // 点下去落在遮罩上。逐个过一遍真实命中测试（菜单的字没有节点，恒算点得到）。
        for t in &mut texts {
            if !t.visible.is_empty() {
                t.reachable = inspect::reachable(&self.tree, t);
            }
        }
        texts
    }

    fn dump_tree(&mut self) -> String {
        let texts = self.drawn_texts();
        inspect::dump_tree(&self.tree, &texts)
    }

    fn on_key(&mut self, ev: crate::event::KeyEvent) -> bool {
        self.enter();
        self.sync_clock();
        // Alt 键本身在任何分发之前截下、永不下发（单击 Alt 激活菜单栏的判定见
        // `handle_alt_key`）；别的键一按就打断"单击"判定。
        if ev.key == Key::Alt {
            return self.handle_alt_key(ev);
        }
        self.note_key_press(ev);
        // 菜单激活时由浮层独占键盘：↑↓ 选项、←→ 进出子菜单 / 跨菜单、回车/空格执行、
        // Escape 关闭，其余吞掉（避免打到被遮住的控件上）。
        if self.menu.is_open() {
            let handled = self.handle_menu_key(ev);
            // Escape / 回车执行项把菜单收起了：按菜单开着期间最后的指针位置重判悬停。
            if !self.menu.is_open() {
                self.resync_hover_after_menu(None);
            }
            return handled;
        }
        // 菜单栏键盘激活态（F10 / 单击 Alt 之后）：←→ 换标题、↓ 展开、Esc 退出。
        if self.menu.is_armed() {
            return self.handle_armed_key(ev);
        }
        // 一律先交给焦点控件；宿主的 Tab 焦点导航与 Escape 关窗都是**兜底**，只在焦点
        // 控件没要这个键时才轮到。
        //
        // Tab 此前是唯一抢在分发之前的键——那让「输入框想自己用 Tab」在应用层无从表达
        // （补全接受、候选切换：Tab 在查询框里是常规语义）。兜底而非抢先也正是网页的做法：
        // 键先到焦点元素，它 `preventDefault()` 掉就轮不到浏览器导航。同文件的 Escape
        // 本就是这个形状，Tab 是那个不一致的例外。
        //
        // 对现有行为零影响：当前没有任何控件消费 Tab，故未声明 `on_nav_key` 的控件上
        // Tab 照旧走焦点导航（`tab_still_navigates_when_control_declines_it` 钉住）。
        let res = self.tree.dispatch_key(ev, self.focus.current);
        // 键盘路径不参与失焦裁决（没有"点在别处"这回事），故 blur_at 恒为 None。
        let (mut repaint, damage, consumed) =
            self.apply_dispatch_effects(res, FocusSource::Keyboard, None);
        // 键盘改动可能影响布局（文本增减）或他处（切页/对话框）→ 置 needs_relayout：
        // render 重排后用结构签名判定，签名不变（定宽输入打字）走局部，变了升级整窗。
        if repaint {
            self.apply_damage(damage);
            self.damage.needs_relayout = true;
        }
        if !consumed {
            // 应用级快捷键先于 Tab / Escape 兜底，理由见 `App::on_shortcut`。
            //
            // `take` 出来再放回去：回调借着 `self` 里的一块，而落地它请求的副作用
            // （`rearm_autofocus`、`resolve_close`）同样要 `&mut self`。
            let mut handled = false;
            if let Some(mut h) = self.shortcut.take() {
                let focused = self.tree.focused_node();
                let mut sc = crate::event::ShortcutCtx {
                    focused,
                    focus_text: focused.is_some_and(|f| self.tree.accepts_text(f)),
                    ..Default::default()
                };
                handled = h(&mut sc, ev);
                self.shortcut = Some(h);
                if sc.focus_main {
                    // 与热键唤起窗口走同一条路：交还焦点并重新兑现 autofocus（含全选）。
                    self.rearm_autofocus();
                    self.damage.needs_relayout = true;
                    self.damage.needs_full = true;
                    repaint = true;
                }
                if sc.close {
                    // 与 ESC 同源：先收层再问拦截器。收了层界面动了——必须让平台层
                    // 知道要重绘（同 on_key 的 Escape 分支），否则浮层/对话框在屏幕
                    // 上赖着不走。
                    match self.resolve_close_decision() {
                        CloseDecision::Peel => repaint = true,
                        CloseDecision::Close => self.close = true,
                        CloseDecision::Hide | CloseDecision::Nothing => {}
                    }
                }
            }
            if handled {
                // 应用要了这个键，就必然改了些什么（切页、改信号、翻状态）——**必须**
                // 请求重排与重绘。
                //
                // 不置的话，界面会停在旧样子，直到下一次鼠标移动之类的事件顺带把它刷
                // 出来：症状是「按了快捷键像没反应，晃一下鼠标才生效」。上面
                // `focus_main` 那条自己置了，所以焦点类快捷键看着正常，而应用自行改
                // 信号的那些（切页、切页签）全都中招——这个不对称正是最难查的部分。
                //
                // 走整窗而非局部脏区：宿主无从知道应用改了什么，`visible_when` 一翻转
                // 就是结构变化，局部区域根本算不出来。快捷键是低频输入，整窗重绘的代价
                // 可以忽略。
                self.damage.needs_relayout = true;
                self.damage.needs_full = true;
                return true;
            }
            // 菜单栏热键（F10 激活、Alt+助记字母直接展开）排在应用快捷键之后：
            // 加速键表优先于菜单助记符，与 Windows 一致。
            if self.menu_bar_hotkey(ev) {
                return true;
            }
            match ev.key {
                // 焦点导航。焦点环跨节点变化（低频）→ 整窗。
                Key::Tab => {
                    self.focus.visible = true;
                    if self.move_focus(!ev.shift) {
                        self.damage.needs_full = true;
                        repaint = true;
                    }
                }
                Key::Escape => {
                    match self.resolve_escape() {
                        CloseDecision::Peel => repaint = true,
                        CloseDecision::Close => self.close = true,
                        // Hide：Hide 意图已排，平台层消费 pending_window_op——重绘与
                        // close 都不适用。
                        CloseDecision::Hide | CloseDecision::Nothing => {}
                    }
                }
                _ => {}
            }
        }
        repaint
    }

    fn accessibility_snapshot(&self) -> Option<AccessibilitySnapshot> {
        Some(self.tree.accessibility_snapshot())
    }

    fn accessibility_action(
        &mut self,
        id: AccessibilityNodeId,
        action: AccessibilityAction,
    ) -> (AccessibilityActionResult, bool) {
        self.enter();
        let node_id = id.node_id();
        let (result, dispatch) = self.tree.dispatch_accessibility_action(id, action);
        if result != AccessibilityActionResult::Performed {
            return (result, false);
        }
        match action {
            AccessibilityAction::SetFocus => {
                let old = self.focus.current;
                self.tree.set_focused(Some(node_id), old);
                self.focus.current = Some(node_id);
                self.focus.visible = false;
                self.tree.scroll_into_view(node_id);
                self.damage.needs_relayout = true;
                self.damage.needs_full = true;
            }
            AccessibilityAction::Invoke => {
                let (_, damage, _) =
                    self.apply_dispatch_effects(dispatch, FocusSource::Pointer, None);
                self.apply_damage(damage);
                // 宿主不知道回调改了什么（切页、改信号、翻状态），按快捷键同理走整窗。
                self.damage.needs_relayout = true;
                self.damage.needs_full = true;
            }
        }
        // 执行成功必然改了界面（焦点环或回调效果），一律请求重绘。
        (result, true)
    }

    fn wants_close(&self) -> bool {
        self.close
    }

    fn take_hotkey_ops(&mut self) -> Vec<(usize, crate::event::HotkeyOp)> {
        std::mem::take(&mut *self.hotkey_ops.borrow_mut())
    }

    fn on_close_request(&mut self) -> bool {
        self.enter();
        self.resolve_close()
    }

    fn capture_active(&self) -> bool {
        self.capture.is_some()
    }

    fn set_active_renderer(&mut self, r: crate::platform::ActiveRenderer) {
        self.tree.active_renderer = r;
    }

    fn set_scale(&mut self, scale: f32) {
        self.damage.needs_full = true;
        self.scale = scale;
        // 文字引擎同步 scale，保证文字测量/绘制与图形缩放一致。
        self.engine.set_scale(scale);
    }

    /// 把排队的开窗请求变成「配置 + 宿主」交给平台。
    ///
    /// 子窗共享**同一个** `ThemeHandle`：运行期换主题时所有窗口一起变，而不是各拿一份
    /// 快照各自定格。其余应用级设施（托盘/热键/单实例/跨线程通道）都不复制——它们属于
    /// 应用，已经在主窗那次 `run` 里装好了。
    /// 单例（`Window::single`）在这里判定，**早于内容构建**：已有同键窗口就只回报一个
    /// `Focus`，那棵控件树根本不建（`req.content` 的闭包不跑，它的副作用也不发生）。
    ///
    /// `batch` 记本批已决定新建的键：`is_open` 查的是平台登记表，而同一次分发里连着两个
    /// 同键请求时，第一个还没建出来——只信 `is_open` 会一次开出两个"单例"窗口。
    fn take_new_windows(&mut self, is_open: &dyn Fn(&str) -> bool) -> Vec<NewWindow> {
        let mut batch: std::collections::HashSet<String> = std::collections::HashSet::new();
        std::mem::take(&mut self.pending_windows)
            .into_iter()
            .map(|req| {
                if let Some(key) = req.single.clone() {
                    if is_open(&key) || !batch.insert(key.clone()) {
                        return NewWindow::Focus(key);
                    }
                }
                build_new_window(
                    req,
                    &self.theme_src,
                    &self.hotkey_ops,
                    // 帧初缓存的那份主题（`theme_src.current()` 与它同值）。
                    self.theme.palette.bg,
                )
            })
            .collect()
    }

    /// 无边框窗口外框色，取主题的 `palette.border`。与 [`bg`](Self::bg) 同理当场从主题源取，
    /// 换主题那一帧就跟上。
    fn frame_outline(&self) -> Option<Color> {
        use crate::platform::WindowOutline;
        match self.outline_policy {
            WindowOutline::Auto | WindowOutline::Theme => {
                Some(self.theme_src.current().palette.border)
            }
            WindowOutline::Color(c) => Some(c),
            WindowOutline::Off => None,
        }
    }

    fn set_window_outline(&mut self, color: Option<Color>) {
        if std::mem::replace(&mut self.window_outline, color) != color {
            // 外框在所有节点的脏区之外：开关一变必须整窗重画。
            self.damage.needs_full = true;
        }
    }

    /// 当前清屏色。
    ///
    /// **当场从主题源取，不读 `self.bg`**：那个字段在 `begin_frame` 里刷新，而平台是在
    /// `render` **之前**清屏的——读它就永远慢一帧，换主题后的那一帧仍按旧底色清屏，
    /// 而控件已经用新主题画了。停在这一帧就是"浅色文字画在浅色底上"。
    ///
    /// 经 `App::bg` 显式固定过底色时不跟随主题（与 `bg_follows_theme` 的既定语义一致）。
    fn bg(&self) -> Option<Color> {
        if self.bg_follows_theme {
            Some(self.theme_src.current().palette.bg)
        } else {
            Some(self.bg)
        }
    }

    fn wants_animation(&self) -> bool {
        // 帧末收割的快照，不是当下的全局位——理由见 `UiHost::wants_anim`。
        //
        // 帧**之外**发生的重绘请求（后台线程写信号、热键/托盘回调、定时器）不经这里：
        // 那些路径各自有 `InvalidateRect` 兜底把帧唤起来，本方法只回答"上一帧画完后
        // 还要不要继续按帧驱动"这一件事。
        self.wants_anim
    }

    fn next_frame_delay_ms(&self) -> u32 {
        self.next_delay
    }

    fn intervals(&self) -> Vec<std::time::Duration> {
        self.interval_durs.clone()
    }

    /// 第 `idx` 个定时器到点：借一个 App 级 `EventCtx` 跑对应回调（见 `apply_app_effects`）。
    ///
    /// `interval_cbs` 与 `tree` 是不相交字段，可同时借；副作用消费要整个 `&mut self`，
    /// 故排在 `cb` 的借用结束之后。
    fn on_interval_fired(&mut self, idx: usize) -> bool {
        self.enter();
        let Some(root) = self.tree.root else {
            return false;
        };
        let Some(cb) = self.interval_cbs.get_mut(idx) else {
            return false;
        };
        // 空闲零 CPU：只在回调真的改了东西时才出帧。原先无条件返回 true 并置重排，
        // 挂一个空的 `on_interval` 就按 tick 频率整窗光栅（120ms 一跳即每秒 8 帧整窗）。
        //
        // "改了东西"三路：
        // - 写过信号（括号测得）。括号套在 `run_detached` **外面**——放进它里面会被理解成
        //   本节点局部脏区（见其文档）；定时器写的多是别处读的共享状态，整窗才保守正确。
        // - 经 ctx 请求了副作用（toast / 关窗 / mark_dirty……）。
        // - 要过一帧（`anim` 唤醒计数测得）：主题 / 语言 / 热键 / 托盘等运行期句柄不写信号、
        //   不经 ctx，只会 `request_repaint`，而平台在帧外不读那一位——意图（热键改绑、
        //   托盘提示……）都在帧路径上消费，这里不返回 true 就一直搁到下次用户输入。
        let wakes = crate::anim::wake_count();
        crate::signal::begin_event();
        let res = self.tree.run_detached(root, |ctx| cb(ctx));
        let touched = crate::signal::end_event() || crate::anim::wake_count() != wakes;
        if !touched && !res.has_effects() {
            return false;
        }
        self.apply_app_effects(res);
        if touched {
            self.damage.needs_full = true;
        }
        true
    }

    fn on_drop_files(&mut self, pos: Point, paths: Vec<std::path::PathBuf>) -> bool {
        self.enter();
        self.damage.needs_full = true;
        // 物理 → 逻辑（命中在逻辑空间），路由到落点下的控件。
        let s = self.scale;
        let p = Point::new(
            (pos.x as f32 / s).round() as i32,
            (pos.y as f32 / s).round() as i32,
        );
        let n = paths.len();
        let res = self.tree.dispatch_files(p, paths);
        if res.consumed {
            log::debug!("拖放 {n} 项落到 {p:?}，已交给控件");
        } else {
            log::warn!("拖放 {n} 项落到 {p:?}，那里没有任何 on_drop_files 控件，已丢弃");
        }
        // 副作用与指针 / 键盘路径同一套消费。此前这里手写只接了 toast / dialog / close，
        // `open_windows`（还有 focus / menu / window_op）静默丢掉——拖入文件后弹确认
        // 对话框的应用表现为"拖进来没反应"，日志里回调明明跑到了。
        let (repaint, damage, _) = self.apply_dispatch_effects(res, FocusSource::Pointer, None);
        self.apply_damage(damage);
        self.damage.needs_relayout = true;
        repaint
    }

    fn window_drag_at(&self, pos: Point) -> bool {
        // 菜单浮层激活时不拖窗。物理 → 逻辑后查拖动区。
        if self.menu.is_open() {
            return false;
        }
        let s = self.scale;
        let p = Point::new(
            (pos.x as f32 / s).round() as i32,
            (pos.y as f32 / s).round() as i32,
        );
        self.tree.drag_hit_at(p)
    }

    fn interactive_at(&self, pos: Point) -> bool {
        // 物理 → 逻辑后查是否命中可聚焦控件（窗口按钮等）。
        let s = self.scale;
        let p = Point::new(
            (pos.x as f32 / s).round() as i32,
            (pos.y as f32 / s).round() as i32,
        );
        // 菜单浮层激活时，面板范围内全部判为客户区，防止窗口缩放边框夺走滚动条事件。
        if self.menu.hit_any_panel(p) {
            return true;
        }
        // toast 浮层同理：面板范围内判为客户区。否则无边框窗口的自绘标题栏拖动区
        // 会把落在其上的 toast 点击（✕ 关闭 / 右键复制菜单）当 HTCAPTION 吞掉。
        if self.toast.hit_any_panel(p) {
            return true;
        }
        self.tree.interactive_hit_at(p)
    }

    fn take_window_op(&mut self) -> Option<WindowOp> {
        self.pending_window_op.take()
    }

    fn hide_on_minimize(&self) -> bool {
        self.hide_on_minimize
    }

    /// 现算标题并与上次推送的比对（契约见 [`AppHandler::take_window_title`]）。
    ///
    /// 比对是必须的：平台每次事件与每帧都问，而 `SetWindowTextW` 不是免费的——它会同步
    /// 重绘非客户区。不比对就是每帧一次无谓的标题栏重画。
    fn take_window_title(&mut self) -> Option<String> {
        let now = self.title_src.as_ref()?.resolve().into_owned();
        if now == self.title_last {
            return None;
        }
        self.title_last = now.clone();
        Some(now)
    }

    fn on_window_state(&mut self, st: crate::event::WindowState) {
        self.window_state = st;
        // 立即注入而不是只等下一个入口：平台可能在 `WM_SIZE` 里推完就同步走到绘制，
        // 中间不经过 `enter()`。重复注入是无害的（同一个值写两遍）。
        self.enter();
    }

    /// 控件经 `EventCtx` 请求的对话框优先；没有则取延迟闭包队列（已废弃的自由函数
    /// `defer_blocking` 的遗留入口）。
    fn take_dialog_request(&mut self) -> Option<DialogRequest> {
        self.pending_dialog.take().or_else(take_deferred)
    }

    fn cursor(&self) -> CursorShape {
        // 菜单浮层激活时用箭头（菜单项自管悬停高亮）。
        if self.menu.is_open() {
            return CursorShape::Arrow;
        }
        // 取当前悬停节点的形状；禁用节点统一回退箭头（禁用链接不显示手型）。
        match self.hover {
            Some(h) if self.tree.node_enabled(h) => self.tree.cursor_at(h),
            _ => CursorShape::Arrow,
        }
    }

    fn on_pan(&mut self, pos: Point, axis: crate::spec::Axis, d: i32) -> bool {
        self.enter();
        self.pan(pos, axis, d)
    }

    fn start_fling(&mut self, pos: Point, axis: crate::spec::Axis, v: f32) -> bool {
        self.begin_fling(pos, axis, v)
    }

    fn can_pan(&self, pos: Point, axis: crate::spec::Axis) -> bool {
        let s = self.scale;
        let p = Point::new(
            (pos.x as f32 / s).round() as i32,
            (pos.y as f32 / s).round() as i32,
        );
        self.tree.scroll_target(p, axis, true).is_some()
            || self.tree.scroll_target(p, axis, false).is_some()
    }

    fn cancel_fling(&mut self) -> bool {
        self.clear_fling()
    }

    fn ime_caret(&self) -> Option<(i32, i32, i32)> {
        let focus = self.focus.current?;
        let (p, h) = self.tree.caret_of(focus)?;
        // 逻辑坐标 → 物理像素（与渲染缩放一致）。
        let s = self.scale;
        Some((
            (p.x as f32 * s).round() as i32,
            (p.y as f32 * s).round() as i32,
            ((h as f32 * s).round() as i32).max(1),
        ))
    }

    fn ime_area(&self) -> Option<(i32, i32, i32, i32)> {
        let focus = self.focus.current?;
        // 与 `ime_caret` 同一口径：焦点控件报了光标才算文本焦点。
        self.tree.caret_of(focus)?;
        let r = self.tree.abs_bounds(focus).scaled(self.scale);
        Some((r.x, r.y, r.w, r.h))
    }

    fn ime_font_family(&self) -> Option<String> {
        let n = self.tree.get(self.focus.current?)?;
        // 读主题源而非 `self.theme` 快照：`ThemeHandle::update` 之后、下一帧 `begin_frame`
        // 之前，快照还是旧的，那段时间里的合成消息会拿到旧字族。
        n.style
            .font_family
            .clone()
            .or_else(|| self.theme_src.current().font_family.clone())
    }

    fn set_ime_composing(&mut self, composing: bool) -> bool {
        let focus = self.focus.current;
        let mut changed = false;
        // 合成态挂在别的节点上（合成中焦点被移走）：先从那里撤掉。
        if let Some(old) = self.composing_node.filter(|&n| Some(n) != focus) {
            changed |= self.tree.set_composing(old, false);
            self.composing_node = None;
        }
        if let Some(focus) = focus {
            if self.tree.set_composing(focus, composing) {
                changed = true;
                self.composing_node = composing.then_some(focus);
            }
        }
        changed
    }

    fn set_ime_preedit(&mut self, pe: &crate::event::Preedit) -> bool {
        let focus = self.focus.current;
        let mut changed = false;
        // 合成串挂在别的节点上（合成中焦点被移走）：先从那里撤掉。
        if let Some(old) = self.preedit_node.filter(|&n| Some(n) != focus) {
            changed |= self
                .tree
                .set_preedit(old, &crate::event::Preedit::default());
            self.preedit_node = None;
        }
        if let Some(focus) = focus {
            if self.tree.set_preedit(focus, pe) {
                changed = true;
                self.preedit_node = pe.is_active().then_some(focus);
            }
        }
        if !changed {
            return false;
        }
        // 合成串会改变文本宽度并可能触发换行——这是**非局部**变更：文本框内文字重排、
        // 后续行整体移位，都超出「该节点原有边界」这个前提。per-node 脏区只对自包含
        // 视觉安全，此处必须升整窗，否则合成串变长时旧字形留在脏区外擦不掉。
        self.damage.needs_full = true;
        true
    }

    fn ime_selection(&self) -> Option<(usize, usize)> {
        let focus = self.focus.current?;
        self.tree.selection_of(focus)
    }

    fn decoration(&self, title: &str, maximizable: bool) -> Option<crate::platform::Decoration> {
        Some(build_decoration(
            &self.theme_src,
            &self.hotkey_ops,
            title,
            maximizable,
        ))
    }

    fn ime_field(&self) -> Option<crate::event::ImeField> {
        let focus = self.focus.current?;
        // 焦点控件接受输入法才算文本焦点（默认即报了光标，见 `Widget::accepts_ime`）。
        if !self.tree.accepts_ime(focus) {
            return None;
        }
        Some(crate::event::ImeField {
            id: focus.as_u64(),
            hints: self.tree.ime_hints_of(focus)?,
        })
    }

    fn ime_text(&self) -> String {
        self.focus
            .current
            .and_then(|f| self.tree.ime_text_of(f))
            .unwrap_or_default()
    }

    fn on_capture_lost(&mut self) -> bool {
        self.damage.needs_full = true;
        // 菜单滚动条拖拽不走 `self.capture`，得单独收尾（见 abort_scrollbar_drag）。
        // 必须放在下面的 `capture.is_none()` 早退之前，否则菜单打开时这条永远收不掉。
        let had_scrollbar_drag = self.menu.abort_scrollbar_drag();
        // 给捕获节点派发一个远处坐标的合成 Up，复用 Up 语义让其收尾
        // （Slider 复位拖动、Button 因 inside=false 不误触发），并清逻辑捕获。
        if self.capture.is_none() {
            return had_scrollbar_drag;
        }
        let ev = PointerEvent::single(
            PointerKind::Up,
            Point::new(-1_000_000, -1_000_000),
            MouseButton::Left,
        );
        let mut hover = self.hover;
        let mut capture = self.capture;
        let res = self.tree.dispatch_pointer(ev, &mut hover, &mut capture);
        self.hover = hover;
        self.capture = capture;
        res.repaint
    }
}

/// 各子模块测试共用的搭台助手。
#[cfg(test)]
mod test_support {
    use super::*;

    /// 三项下拉（初值选中第 1 项）+ 已暖过布局的宿主。
    pub(crate) fn dropdown_handler() -> (UiHost, crate::signal::Signal<usize>) {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let sel = crate::signal::signal(1usize);
        let app = App::new("t", 300, 200).content(
            Element::col()
                .padding(10)
                .child(Element::dropdown(vec!["甲", "乙", "丙"], sel).width(200)),
        );
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(300, 200).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        (handler, sel)
    }

    pub(crate) fn key_ev() -> impl Fn(Key) -> crate::event::KeyEvent {
        |key| crate::event::KeyEvent {
            key,
            pressed: true,
            shift: false,
            ctrl: false,
            alt: false,
            meta: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accessibility_handler_routes_focus_and_invoke_through_real_host() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let invoked = crate::signal::signal(0);
        let app = App::new("accessibility", 300, 160)
            .content(Element::col().child(
                Element::button("Invoke").on_click(move |_| invoked.set(invoked.get() + 1)),
            ));
        let mut handler = app.into_handler_for_test();
        let mut pixmap = Pixmap::new(300, 160).unwrap();
        handler.render(
            &mut PixmapTarget {
                pixmap: &mut pixmap,
            },
            Size::new(300, 160),
        );

        let snapshot = handler
            .accessibility_snapshot()
            .expect("UiHost 必须提供语义快照");
        let button = snapshot
            .nodes
            .iter()
            .find(|node| node.role == crate::accessibility::AccessibilityRole::Button)
            .cloned()
            .expect("按钮必须出现在快照里");
        assert_eq!(
            handler.accessibility_action(button.id, AccessibilityAction::Invoke),
            (AccessibilityActionResult::Performed, true),
            "执行成功必须请求重绘，否则界面要等下一条消息才刷新"
        );
        assert_eq!(invoked.get(), 1, "Invoke 必须经正常回调恰好执行一次");

        assert_eq!(
            handler.accessibility_action(button.id, AccessibilityAction::SetFocus),
            (AccessibilityActionResult::Performed, true)
        );
        assert!(
            handler
                .accessibility_snapshot()
                .unwrap()
                .node(button.id)
                .unwrap()
                .focused,
            "SetFocus 必须更新真实控件树的快照"
        );
    }

    /// 标题栏宿主不是窗口：渲染它不认领通道消费权（否则消费权持有者关窗后可能落到它身上，
    /// 消息画进标题栏、开窗请求无人取走、只在悬停时才排空）。之后出帧的内容宿主照常认领。
    #[test]
    fn decoration_host_never_claims_the_channel_owner() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        crate::sync::reset_pumps();
        let theme_src = ThemeHandle::new(Rc::new(Theme::default()));
        let ops: HotkeyOpQueue = Rc::new(RefCell::new(Vec::new()));
        let mut d = build_decoration(&theme_src, &ops, "标题", true);
        d.handler.set_scale(1.0);
        let mut pm = Pixmap::new(200, DECORATION_HEIGHT as u32).unwrap();
        d.handler.render(
            &mut PixmapTarget { pixmap: &mut pm },
            Size::new(200, DECORATION_HEIGHT),
        );
        let probe = crate::sync::next_host_id();
        assert!(
            crate::sync::claim_channel_owner(probe),
            "标题栏出过帧之后消费权仍无人持有"
        );
        crate::sync::release_channel_owner(probe);

        let app = App::new("t", 100, 100).content(Element::col());
        let mut content = app.into_handler_for_test();
        content.set_scale(1.0);
        let mut pm = Pixmap::new(100, 100).unwrap();
        content.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(100, 100));
        assert!(
            !crate::sync::claim_channel_owner(probe),
            "内容宿主出帧后认领了消费权"
        );
        drop(content);
        crate::sync::reset_pumps();
    }

    /// 客户端装饰标题栏跟平台推来的窗口状态走：已最大化时最大化键画「还原」，合成器不支持
    /// 的操作（Wayland `wm_capabilities`）不给按钮、让出位置。
    #[test]
    fn decoration_follows_window_state_restore_glyph_and_capabilities() {
        use crate::event::WindowState;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        const W: i32 = 400;
        let theme_src = ThemeHandle::new(Rc::new(Theme::default()));
        let ops: HotkeyOpQueue = Rc::new(RefCell::new(Vec::new()));
        let mut d = build_decoration(&theme_src, &ops, "标题", true);
        let h = d.handler.as_mut();
        h.set_scale(1.0);
        let mut pm = Pixmap::new(W as u32, DECORATION_HEIGHT as u32).unwrap();
        let state = |maximized, maximizable, minimizable| WindowState {
            maximized,
            minimized: false,
            visible: true,
            maximizable,
            minimizable,
            fullscreen: false,
        };
        // 平台层推完状态后安排整条重画（wayland `Win::push_state`）。
        let frame = |h: &mut dyn AppHandler, pm: &mut Pixmap, st: WindowState| {
            h.on_window_state(st);
            h.request_full_frame();
            h.render(
                &mut PixmapTarget { pixmap: pm },
                Size::new(W, DECORATION_HEIGHT),
            );
        };
        // 最大化键所在的 46×32 格子的像素。
        let max_cell = |pm: &Pixmap| -> Vec<u8> {
            let mut v = Vec::new();
            for y in 0..32u32 {
                for x in (W - 92) as u32..(W - 46) as u32 {
                    v.push(pm.pixel(x, y).unwrap().red());
                }
            }
            v
        };
        let y = 16;
        let (max, min) = (W - 46 - 23, W - 92 - 23);

        frame(h, &mut pm, state(false, true, true));
        let normal = max_cell(&pm);
        frame(h, &mut pm, state(true, true, true));
        let restored = max_cell(&pm);
        assert_ne!(normal, restored, "已最大化时最大化键换成还原图标");
        frame(h, &mut pm, state(false, true, true));
        assert_eq!(max_cell(&pm), normal, "还原后图标换回来");

        // 合成器不支持最大化：最大化键让位，最小化键挪到它原来的位置。
        frame(h, &mut pm, state(false, false, true));
        assert!(h.interactive_at(Point::new(max, y)), "最小化键补到这里");
        assert!(
            h.window_drag_at(Point::new(min, y)),
            "原最小化键的位置成了拖动区"
        );
        // 两样都不支持：只剩关闭键。
        frame(h, &mut pm, state(false, false, false));
        assert!(h.window_drag_at(Point::new(max, y)));
        assert!(h.interactive_at(Point::new(W - 23, y)), "关闭键恒在");
    }

    /// 客户端装饰标题栏：按钮发对应窗口操作、空白处是拖动区，视觉跟主题与激活态走。
    /// 经真实宿主（指针分发、渲染）验证，而不是只看构造出来的元素树。
    #[test]
    fn decoration_titlebar_buttons_drag_area_theme_and_activation() {
        use crate::event::{MouseButton, PointerEvent, PointerKind, WindowOp};
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        const W: i32 = 400;
        let theme_src = ThemeHandle::new(Rc::new(Theme::default()));
        let ops: HotkeyOpQueue = Rc::new(RefCell::new(Vec::new()));
        let mut d = build_decoration(&theme_src, &ops, "标题", true);
        let h = d.handler.as_mut();
        h.set_scale(1.0);
        let mut pm = Pixmap::new(W as u32, DECORATION_HEIGHT as u32).unwrap();
        let frame = |h: &mut dyn AppHandler, pm: &mut Pixmap| {
            h.render(
                &mut PixmapTarget { pixmap: pm },
                Size::new(W, DECORATION_HEIGHT),
            );
        };
        frame(h, &mut pm);
        let y = 16;
        // 按钮从右往左：关闭、最大化、最小化，各 46 宽。
        let (close, max, min) = (W - 23, W - 46 - 23, W - 92 - 23);
        assert!(h.window_drag_at(Point::new(60, y)) && !h.interactive_at(Point::new(60, y)));
        assert!(
            h.window_drag_at(Point::new(W / 2, y)) && !h.interactive_at(Point::new(W / 2, y)),
            "标题文字上也是拖动区"
        );
        for x in [close, max, min] {
            assert!(h.interactive_at(Point::new(x, y)), "按钮 x={x} 不是拖动区");
        }
        let click = |h: &mut dyn AppHandler, x: i32| {
            for kind in [PointerKind::Down, PointerKind::Up] {
                h.on_pointer(PointerEvent::single(
                    kind,
                    Point::new(x, y),
                    MouseButton::Left,
                ));
            }
        };
        click(h, min);
        assert_eq!(h.take_window_op(), Some(WindowOp::Minimize));
        click(h, max);
        assert_eq!(h.take_window_op(), Some(WindowOp::ToggleMaximize));
        assert!(!h.wants_close());
        click(h, close);
        assert!(h.wants_close(), "关闭键 = 请求关闭（由平台层转给窗口）");

        // 底色是主题的 surface；运行期换暗色主题，标题栏跟着变。
        let px = |pm: &Pixmap| {
            let p = pm.pixel(5, 5).unwrap(); // 左上角：标题居中、按钮靠右，这里只有底色
            (p.red(), p.green(), p.blue())
        };
        let light = Theme::default().palette.surface;
        assert_eq!(px(&pm), (light.r, light.g, light.b));
        // 失活：标题字转淡（墨量变少）。
        let ink = |pm: &Pixmap| -> u32 {
            let bg = pm.pixel(5, 5).unwrap();
            (W / 2 - 40..W / 2 + 40)
                .flat_map(|x| (4..DECORATION_HEIGHT - 4).map(move |y| (x, y)))
                .map(|(x, y)| {
                    let p = pm.pixel(x as u32, y as u32).unwrap();
                    u32::from(bg.red().abs_diff(p.red()))
                })
                .sum()
        };
        let active_ink = ink(&pm);
        assert!(active_ink > 0, "标题画出来了");
        // 平台层在事件期外调这两个回调：不能置跨窗口脏、不能请求续帧（否则所有窗口整窗重画）。
        crate::signal::take_cross_window_dirty();
        crate::anim::reset_request();
        (d.set_active)(false);
        (d.set_title)("标题"); // 同值：不写
        assert!(
            !crate::signal::take_cross_window_dirty(),
            "改激活态不置跨窗口脏"
        );
        assert!(!crate::anim::animation_requested(), "改激活态不请求续帧");
        let h = d.handler.as_mut();
        h.request_full_frame(); // 同下方改标题：重画由平台安排（wayland `deco_active`）
        frame(h, &mut pm);
        let inactive_ink = ink(&pm);
        assert!(
            inactive_ink < active_ink,
            "失活后标题转淡：{inactive_ink} < {active_ink}"
        );
        theme_src.set(Theme::dark());
        frame(h, &mut pm);
        let dark = Theme::dark().palette.surface;
        assert_eq!(
            px(&pm),
            (dark.r, dark.g, dark.b),
            "换暗色主题后标题栏跟着变"
        );
        // 改标题：画面随之变化。
        let before = pm.data().to_vec();
        crate::signal::take_cross_window_dirty();
        crate::anim::reset_request();
        (d.set_title)("另一个更长的标题");
        assert!(
            !crate::signal::take_cross_window_dirty() && !crate::anim::animation_requested(),
            "改标题同样不发通知"
        );
        let h = d.handler.as_mut();
        // 照平台层的做法先要整窗（见 linux `host::render_frame` 的 fresh 分支、wayland
        // `deco_title`）：回调不发通知，重画与重排都由平台安排。少了这一步，本帧走哪条路
        // 取决于上一帧残留的动画脏区——失活时标题转淡的补间若还没走完，就按那块小脏区
        // 局部重画、不重排，新标题排不上去，像素原样；走完了则整窗重排、断言成立。
        // 机器快慢决定补间走没走完，于是这条在 macOS 上时红时绿（验证机上 12 次失败 3～8 次）。
        h.request_full_frame();
        frame(h, &mut pm);
        // 只比标题所在的中段：比整帧的话，关闭键还在走的悬停补间也会让画面"变了"，
        // 标题有没有重画就测不出来（两帧落在同一毫秒时补间不动，断言随之时好时坏）。
        let title_band = |data: &[u8]| -> Vec<u8> {
            (4..DECORATION_HEIGHT - 4)
                .flat_map(|y| {
                    let row = (y * W) as usize * 4;
                    // 居中标题两侧各留 W/4；关闭键（右端 46 宽）落在带外。
                    let (x0, x1) = (W as usize / 4, W as usize * 3 / 4);
                    data[row + x0 * 4..row + x1 * 4].to_vec()
                })
                .collect()
        };
        assert_ne!(
            title_band(&before),
            title_band(pm.data()),
            "标题变了，标题区跟着变"
        );
    }

    /// 合成中焦点被移走（程序 / Tab）：随后的「清合成串」要清到原来那个框上，
    /// 而不是新焦点——否则旧框里的合成串一直挂着。
    #[test]
    fn clearing_preedit_after_focus_moved_clears_the_old_field() {
        use crate::app::test_support::key_ev;
        use crate::event::Preedit;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let (a, b) = (
            crate::signal::signal(String::from("甲")),
            crate::signal::signal(String::new()),
        );
        let app = App::new("t", 300, 200).content(
            Element::col()
                .padding(10)
                .spacing(8)
                .child(Element::text_input(a, "a"))
                .child(Element::text_input(b, "b").width(200)),
        );
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(300, 200).unwrap();
        let k = key_ev();
        let mut frame = |h: &mut UiHost| {
            h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        };
        frame(&mut handler);
        handler.on_key(k(Key::Tab));
        frame(&mut handler);
        let x0 = handler.ime_caret().expect("a 有焦点").0;
        let pe = Preedit {
            text: "zhong".into(),
            caret: 5,
            sel: None,
            spans: Vec::new(),
        };
        assert!(handler.set_ime_preedit(&pe));
        frame(&mut handler);
        assert!(handler.ime_caret().unwrap().0 > x0, "合成串把光标推到后面");

        handler.on_key(k(Key::Tab)); // 合成中焦点移到 b
        frame(&mut handler);
        assert!(
            handler.set_ime_preedit(&Preedit::default()),
            "清掉了 a 上的合成串"
        );
        let back = crate::event::KeyEvent {
            shift: true,
            ..k(Key::Tab)
        };
        handler.on_key(back);
        frame(&mut handler);
        assert_eq!(handler.ime_caret().unwrap().0, x0, "回到 a：合成串已不在");
    }

    /// win32 的「合成中」标志同理：合成中焦点被移走，随后的 `set_ime_composing(false)` 要落在
    /// 原来那个框上，否则回到它时光标一直不画（`TextInput` 在合成中藏起自绘光标）。
    #[test]
    fn ending_composition_after_focus_moved_restores_the_old_fields_caret() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let (a, b) = (
            crate::signal::signal(String::from("甲")),
            crate::signal::signal(String::new()),
        );
        let app = App::new("t", 300, 200).content(
            Element::col()
                .padding(10)
                .spacing(8)
                .child(Element::text_input(a, "a"))
                .child(Element::text_input(b, "b").width(200)),
        );
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(300, 200).unwrap();
        let k = key_ev();
        // 光标条所在那一列有没有墨（与底色明显不同的像素）。
        let caret_drawn = |h: &mut UiHost, pm: &mut Pixmap| -> bool {
            h.render(&mut PixmapTarget { pixmap: pm }, Size::new(300, 200));
            let (x, y, ht) = h.ime_caret().expect("有文本焦点");
            let bg = pm.pixel((x + 6) as u32, (y + ht / 2) as u32).unwrap();
            (y..y + ht).any(|yy| {
                let p = pm.pixel(x as u32, yy as u32).unwrap();
                (i32::from(p.red()) - i32::from(bg.red())).abs() > 60
            })
        };
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        handler.on_key(k(Key::Tab));
        assert!(caret_drawn(&mut handler, &mut pm), "a 聚焦：光标照常画");
        assert!(handler.set_ime_composing(true));
        assert!(!caret_drawn(&mut handler, &mut pm), "合成中：自绘光标藏起");

        handler.on_key(k(Key::Tab)); // 合成中焦点移到 b
        handler.set_ime_composing(false);
        let back = crate::event::KeyEvent {
            shift: true,
            ..k(Key::Tab)
        };
        handler.on_key(back);
        assert!(
            caret_drawn(&mut handler, &mut pm),
            "回到 a：合成态已清，光标恢复"
        );
    }

    /// `ime_area` 给焦点文本控件的矩形（物理像素，供 win32 填 `rcArea`），口径与 `ime_caret`
    /// 一致：焦点在按钮上为 `None`。125% 下按物理像素换算，光标落在矩形内。
    #[test]
    fn ime_area_is_the_focused_text_inputs_physical_rect() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let text = crate::signal::signal(String::from("甲乙"));
        let app = App::new("t", 300, 200).content(
            Element::col()
                .padding(10)
                .spacing(8)
                .child(Element::button("按钮"))
                .child(Element::text_input(text, "").width(200).height(30)),
        );
        let mut h = app.into_handler_for_test();
        h.set_scale(1.25);
        let mut pm = Pixmap::new(375, 250).unwrap();
        let k = key_ev();
        let mut frame = |h: &mut UiHost| {
            h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(375, 250));
        };
        frame(&mut h);
        h.on_key(k(Key::Tab));
        frame(&mut h);
        assert_eq!(h.ime_area(), None, "焦点在按钮上：不是文本焦点");
        h.on_key(k(Key::Tab));
        frame(&mut h);
        let (x, y, w, ht) = h.ime_area().expect("文本焦点应给出矩形");
        assert_eq!(x, 13, "左边距 10 × 1.25 = 12.5，半数往上");
        // 30 × 1.25 = 37.5：按上下边界各自取整，落 37 还是 38 取决于控件的 y（随平台字体变）。
        assert!(w == 250 && (37..=38).contains(&ht), "物理尺寸 {w}×{ht}");
        let (cx, cy, _) = h.ime_caret().expect("同一口径");
        assert!(
            cx >= x && cx <= x + w && cy >= y && cy < y + ht,
            "光标应落在矩形内"
        );
    }

    /// 「是不是文本焦点」看 `Widget::accepts_ime`：只读框报光标但不接受（Windows 上据此关掉
    /// 输入法）；自绘控件没有光标可报、覆盖为接受时照样算文本焦点（逃生口）。
    #[test]
    fn ime_field_follows_accepts_ime_not_just_the_caret() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        struct Canvasy;
        impl crate::core::Widget for Canvasy {
            fn focusable(&self) -> bool {
                true
            }
            fn accepts_ime(&self) -> bool {
                true
            }
        }
        let ro = crate::signal::signal(String::from("只读"));
        let app = App::new("t", 300, 200).content(
            Element::col()
                .padding(10)
                .spacing(8)
                .child(Element::text_input(ro, "").read_only().width(200))
                .child(Element::leaf().width(100).height(40).widget(Canvasy)),
        );
        let mut h = app.into_handler_for_test();
        h.set_scale(1.0);
        let mut pm = Pixmap::new(300, 200).unwrap();
        let k = key_ev();
        let mut frame = |h: &mut UiHost| {
            h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        };
        frame(&mut h);
        h.on_key(k(Key::Tab));
        frame(&mut h);
        assert!(h.ime_caret().is_some(), "前提：只读框照常报光标");
        assert_eq!(h.ime_field(), None, "只读框不接受输入法");
        h.on_key(k(Key::Tab));
        frame(&mut h);
        assert_eq!(h.ime_caret(), None, "前提：自绘控件没报光标");
        assert!(
            h.ime_field().is_some(),
            "覆盖 accepts_ime 的自绘控件算文本焦点"
        );
    }

    /// 「只收按键、不收文本」的自绘控件（录快捷键的格子）：能聚焦、不报光标、不覆盖
    /// `accepts_ime`——焦点落上去就没有文本焦点，win32 据此摘掉输入法上下文，按键以
    /// `WM_KEYDOWN` 的真实键位（`Key::Other(vk)`）送达，而不是被输入法吞成 `VK_PROCESSKEY`。
    /// 不需要另开「摘输入法」的开关：不报光标就是声明。
    #[test]
    fn key_capture_widget_without_caret_is_not_a_text_focus() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        struct KeyCell;
        impl crate::core::Widget for KeyCell {
            fn focusable(&self) -> bool {
                true
            }
        }
        let app = App::new("t", 300, 200).content(
            Element::col()
                .padding(10)
                .child(Element::leaf().width(100).height(40).widget(KeyCell)),
        );
        let mut h = app.into_handler_for_test();
        h.set_scale(1.0);
        let mut pm = Pixmap::new(300, 200).unwrap();
        h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        h.on_key(key_ev()(Key::Tab));
        h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        assert!(h.focus.current.is_some(), "前提：Tab 落到了 KeyCell");
        assert_eq!(h.ime_caret(), None, "前提：控件没报光标");
        assert_eq!(h.ime_field(), None, "不报光标的可聚焦控件不是文本焦点");
    }

    /// win32 开始组合（`set_ime_composing(true)`）把输入框视口拉回光标：多行框光标在末行，
    /// 先把内容滚到顶（光标出了可视区），开始组合后下一帧光标回到框内。不设宽（Wrap 宽）。
    #[test]
    fn composing_start_brings_the_caret_back_into_view() {
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let long: String = (1..=40).map(|i| format!("第 {i} 行\n")).collect();
        let text = crate::signal::signal(long);
        let app = App::new("t", 300, 200).content(
            Element::col().padding(10).child(
                Element::text_input(text, "")
                    .multiline()
                    .height(80)
                    .autofocus(),
            ),
        );
        let mut h = app.into_handler_for_test();
        h.set_scale(1.0);
        let mut pm = Pixmap::new(300, 200).unwrap();
        let mut frame = |h: &mut UiHost| {
            h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        };
        frame(&mut h);
        frame(&mut h);
        let input = h.focus.current.expect("autofocus 已兑现");
        let r = h.tree.abs_bounds(input);
        let inside = |h: &UiHost| {
            h.tree
                .caret_of(input)
                .is_some_and(|(p, ht)| p.y >= r.y && p.y + ht <= r.bottom())
        };
        assert!(inside(&h), "前提：光标在末尾且已在可视区内");
        // 滚轮把内容滚到顶：光标出了可视区。
        h.on_pointer(PointerEvent::single(
            PointerKind::Wheel(120 * 50),
            Point::new(r.x + 20, r.y + 20),
            MouseButton::Left,
        ));
        frame(&mut h);
        assert!(!inside(&h), "前提：滚到顶后光标不在可视区");
        h.set_ime_composing(true);
        frame(&mut h);
        assert!(inside(&h), "开始组合后视口应回到光标处");
    }

    /// `ime_field` 经真实焦点路径（Tab 切换）给出：换控件身份必变，多行 / 密码取自控件
    /// 真实配置。第一个框不设宽（Wrap 宽），见 AGENTS.md §5「宽度不能只测一种」。
    #[test]
    fn ime_field_tracks_the_focused_text_input_and_its_content_type() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let (a, b, c, d) = (
            crate::signal::signal(String::from("甲")),
            crate::signal::signal(String::new()),
            crate::signal::signal(String::new()),
            crate::signal::signal(String::new()),
        );
        let app = App::new("t", 300, 300).content(
            Element::col()
                .padding(10)
                .spacing(8)
                .child(Element::button("按钮"))
                .child(Element::text_input(a, "普通"))
                .child(Element::text_input(b, "密码").password().width(200))
                .child(Element::text_input(c, "多行").multiline().width_match())
                // 先密码后多行（`password()` 会清多行，反过来的顺序测不到）：密码恒为单行，
                // 报 multiline 的话输入法会把回车当换行。
                .child(
                    Element::text_input(d, "两者")
                        .password()
                        .multiline()
                        .width(200),
                ),
        );
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(300, 300).unwrap();
        let k = key_ev();
        let mut frame = |h: &mut UiHost| {
            h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 300));
        };
        frame(&mut handler);
        assert_eq!(handler.ime_field(), None, "没有焦点");
        handler.on_key(k(Key::Tab));
        frame(&mut handler);
        assert_eq!(handler.ime_field(), None, "焦点在按钮上：不是文本焦点");

        let mut seen = Vec::new();
        for _ in 0..4 {
            handler.on_key(k(Key::Tab));
            frame(&mut handler);
            let f = handler.ime_field().expect("Tab 之后焦点在文本框上");
            assert!(handler.ime_caret().is_some(), "与 ime_caret 同一口径");
            seen.push(f);
        }
        let hints: Vec<_> = seen
            .iter()
            .map(|f| (f.hints.multiline, f.hints.password))
            .collect();
        assert_eq!(
            hints,
            vec![(false, false), (false, true), (true, false), (false, true)]
        );
        assert!(
            seen[0].id != seen[1].id && seen[1].id != seen[2].id && seen[0].id != seen[2].id,
            "每换一个框身份都变：{seen:?}"
        );
    }

    /// ESC 的处理次序：先收锚定浮层，再关对话框，最后才轮到关窗口。
    ///
    /// 这条排序必须端到端地测。`Tree::close_topmost_overlay` 自己的单测证明不了它——
    /// 次序是在 `UiHost::resolve_close_inner` 里定的，而那一层还串着 `close_handler`
    /// 与 `hide_on_close`。取色器在设置对话框里展开是常见写法，次序若反了，一次 ESC
    /// 会把对话框连同里面还开着的面板一起关掉，用户丢掉正在改的东西。
    #[test]
    fn escape_closes_the_overlay_before_the_dialog_that_hosts_it() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let show_dialog = crate::signal::signal(true);
        let open = crate::signal::signal(true);
        let app = App::new("t", 300, 300).content(
            Element::stack().fill().child(Element::dialog(
                show_dialog,
                Element::col()
                    .width(200)
                    .bg_role(crate::style::Role::Surface)
                    .padding(12)
                    .child(
                        Element::col()
                            .width(160)
                            .child(Element::button("展开"))
                            .popup(
                                open,
                                Element::col()
                                    .width(80)
                                    .height(90)
                                    .bg_role(crate::style::Role::Surface),
                            ),
                    ),
            )),
        );
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(300, 300).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 300));
        assert!(show_dialog.get() && open.get(), "本例前提：两者都开着");

        let k = key_ev();
        handler.on_key(k(Key::Escape));
        assert!(!open.get(), "第一次 ESC 应先收起浮层");
        assert!(show_dialog.get(), "第一次 ESC 不该连对话框一起关掉");
        assert!(!handler.wants_close(), "更不该去关窗口");

        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 300));
        handler.on_key(k(Key::Escape));
        assert!(!show_dialog.get(), "第二次 ESC 才关对话框");
        assert!(!handler.wants_close(), "对话框还在时不该关窗口");
    }

    /// `escape_closes_window(false)`：ESC 没有浮层 / 对话框可收时不关窗，而点 × 照常。
    ///
    /// 默认（对照组）一次 ESC 就退出——单主窗应用的痛点。这里要同时钉住三件事：
    /// 默认行为不变；关掉之后 ESC 仍然逐层收浮层与对话框（不能把「收层」也一起关了）；
    /// 窗口本身的关闭请求（点 ×）不受这个开关影响。
    #[test]
    fn escape_closes_window_switch() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        let host = |on: bool| {
            let show = crate::signal::signal(true);
            let app = App::new("t", 300, 300).escape_closes_window(on).content(
                Element::col().child(Element::dialog(show, Element::col().width(80).height(40))),
            );
            (app.into_handler_for_test(), show)
        };
        let k = key_ev();

        // 对照：默认下，对话框收起后再一次 ESC 关窗。
        let (mut h, show) = host(true);
        h.on_key(k(Key::Escape));
        assert!(!show.get() && !h.wants_close(), "第一次 ESC 只关对话框");
        h.on_key(k(Key::Escape));
        assert!(h.wants_close(), "默认：没有层可收时 ESC 关窗");

        // 关掉开关：照样先收对话框，之后 ESC 不再关窗。
        let (mut h, show) = host(false);
        h.on_key(k(Key::Escape));
        assert!(!show.get(), "关掉开关后 ESC 仍要收对话框");
        h.on_key(k(Key::Escape));
        h.on_key(k(Key::Escape));
        assert!(!h.wants_close(), "没有层可收时 ESC 不该关窗");
        // 点 ×（关闭请求）不受影响。
        assert!(h.on_close_request(), "窗口自己的关闭请求仍然放行");
    }

    /// 子窗口同样可配，且**必须经 `build_new_window` 搬到宿主上**：那条构造路径靠逐字段显式
    /// 搬运，漏一个字段的症状就是「设了却不生效」，平台层收到的永远是默认值。
    #[test]
    fn window_escape_switch_reaches_the_child_host() {
        use crate::app::test_support::key_ev;
        let theme = ThemeHandle::new(Rc::new(Theme::default()));
        let ops: HotkeyOpQueue = Rc::new(RefCell::new(Vec::new()));
        let mk = |on: Option<bool>| {
            let mut w = Window::new("子窗", 120, 80);
            if let Some(on) = on {
                w = w.escape_closes_window(on);
            }
            let req = w.content(|| Element::col().fill());
            let NewWindow::Create(_, mut host) =
                build_new_window(req, &theme, &ops, Color::hex(0xFFFFFF))
            else {
                panic!("build_new_window 只会产出 Create");
            };
            host.on_key(key_ev()(Key::Escape));
            host.wants_close()
        };
        assert!(mk(None), "子窗默认：ESC 关窗（对话框式窗口的惯例）");
        assert!(!mk(Some(false)), "显式关掉后 ESC 不关子窗");
    }

    /// flag=false 时层序不变：对话框里开着浮层，第一下收浮层，第二下关对话框，第三下什么也不做。
    /// 浮层优先于对话框这条序在 flag=true 时已有测试，这里钉住「关掉开关没把它也关了」。
    #[test]
    fn escape_without_closing_still_peels_layers_in_order() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let (show, open) = (crate::signal::signal(true), crate::signal::signal(true));
        let app = App::new("t", 300, 300).escape_closes_window(false).content(
            Element::stack().fill().child(Element::dialog(
                show,
                Element::col().width(200).height(160).child(
                    Element::col().width(100).height(30).popup(
                        open,
                        Element::col()
                            .width(80)
                            .height(60)
                            .bg_role(crate::style::Role::Surface),
                    ),
                ),
            )),
        );
        let mut h = app.into_handler_for_test();
        h.set_scale(1.0);
        let mut pm = Pixmap::new(300, 300).unwrap();
        let mut frame =
            |h: &mut UiHost| h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 300));
        frame(&mut h);
        let k = key_ev();

        h.on_key(k(Key::Escape));
        assert!(!open.get() && show.get(), "第一下只收浮层");
        frame(&mut h);
        h.on_key(k(Key::Escape));
        assert!(!show.get(), "第二下关对话框");
        frame(&mut h);
        h.on_key(k(Key::Escape));
        assert!(!h.wants_close(), "第三下没有层可收，也不关窗");
    }

    /// ESC 收层必须让平台层知道要重绘：`on_key` 返回 true。
    ///
    /// 突变目标：on_key 的 Escape 分支去掉 `Peel => repaint = true` → 本测试红
    ///（返回 false，平台层不失效窗口，浮层在屏幕上赖着不走）。
    /// 对照组：无层可收时（flag=false）不请求重绘——界面没动就不该刷，钉住「无谓
    /// 整窗」不引入。
    #[test]
    fn escape_peel_requests_repaint() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;

        let open = crate::signal::signal(true);
        let app = App::new("t", 300, 300).escape_closes_window(false).content(
            Element::stack().fill().child(
                Element::col().width(100).height(30).popup(
                    open,
                    Element::col()
                        .width(80)
                        .height(60)
                        .bg_role(crate::style::Role::Surface),
                ),
            ),
        );
        let mut h = app.into_handler_for_test();
        h.set_scale(1.0);
        let k = key_ev();

        let repaint = h.on_key(k(Key::Escape));
        assert!(repaint, "收浮层即界面动了，on_key 必须返回 true");
        assert!(!open.get(), "浮层已收");
        assert!(!h.wants_close());

        // 对照组：没有层可收时 ESC（flag=false）界面没动，不请求重绘。
        let mut h2 = App::new("t", 100, 100)
            .escape_closes_window(false)
            .content(Element::col())
            .into_handler_for_test();
        assert!(
            !h2.on_key(k(Key::Escape)),
            "没动界面就不请求重绘——无谓整窗是回归"
        );
        assert!(!h2.wants_close());
    }

    /// 快捷键路径的 close 语义（`on_shortcut` 置 `sc.close`）与 ESC 同源：先收层再问
    /// 拦截器，收了层同样必须置 repaint。此前 `sc.close && resolve_close()` 的 bool
    /// 口径把「收层」混进「拦截器拒绝」跳过了重绘——症状同 ESC 的缺口。
    ///
    /// 隔离要点：handler 必须返回 `false`、按键必须是非 Escape——否则 handled=true 会
    /// 在快捷键块之后无条件 `return true`，repaint 断言与生产代码的 `Peel => repaint`
    /// 臂脱钩，突变验证全绿（审查发现）。返回 false + 非 Escape 键让 on_key 的返回值
    /// 只由快捷键块置上的 repaint 决定。
    #[test]
    fn shortcut_close_peel_requests_repaint() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;

        let open = crate::signal::signal(true);
        let app = App::new("t", 300, 300).escape_closes_window(false).content(
            Element::stack().fill().child(
                Element::col().width(100).height(30).popup(
                    open,
                    Element::col()
                        .width(80)
                        .height(60)
                        .bg_role(crate::style::Role::Surface),
                ),
            ),
        );
        let mut h = app.into_handler_for_test();
        h.set_scale(1.0);
        let k = key_ev();
        h.shortcut = Some(Box::new(|sc, _ev| {
            sc.close = true;
            false // handled=false：不吞键，返回值才轮得到 repaint 说话
        }));
        let repaint = h.on_key(k(Key::Char('a')));
        assert!(repaint, "快捷键 sc.close 收层后 on_key 必须返回 true");
        assert!(!open.get(), "浮层已收");
        assert!(!h.wants_close());
    }

    /// 文档承诺 flag=false 时 ESC「不再触碰窗口」——`hide_on_close` 下也不例外：
    /// 不能把「关窗」换成「隐窗」，用户眼里一样是 ESC 把窗口弄没了。
    #[test]
    fn escape_without_closing_does_not_hide_the_window_either() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        let mk = |on: bool| {
            App::new("t", 100, 100)
                .hide_on_close()
                .escape_closes_window(on)
                .content(Element::col())
                .into_handler_for_test()
        };
        let mut h = mk(true);
        h.on_key(key_ev()(Key::Escape));
        assert!(
            h.pending_window_op.is_some(),
            "对照：默认下 hide_on_close 让 ESC 隐藏窗口"
        );
        let mut h = mk(false);
        h.on_key(key_ev()(Key::Escape));
        assert!(h.pending_window_op.is_none(), "关掉开关后 ESC 不隐藏窗口");
        assert!(!h.wants_close());
    }

    /// 关掉开关后，ESC 不该去问 `on_close_request`：那是「窗口要关了」的询问，
    /// 问了就会弹出「确认退出？」之类的对话，而这一下根本不打算关。
    #[test]
    fn escape_without_closing_does_not_consult_the_close_handler() {
        use crate::app::test_support::key_ev;
        use crate::platform::AppHandler;
        let asked = crate::signal::signal(0);
        let mut h = App::new("t", 100, 100)
            .escape_closes_window(false)
            .on_close_request(move |_| {
                asked.set(asked.get() + 1);
                true
            })
            .content(Element::col())
            .into_handler_for_test();
        h.on_key(key_ev()(Key::Escape));
        assert_eq!(asked.get(), 0, "ESC 不关窗，也就不该询问关闭拦截器");

        // 对照组：默认下同样的 ESC 确实会走到拦截器。没有它，「ESC 压根没到兜底」这种退化
        // 也会让上面的断言空过。
        let asked = crate::signal::signal(0);
        let mut h = App::new("t", 100, 100)
            .on_close_request(move |_| {
                asked.set(asked.get() + 1);
                true
            })
            .content(Element::col())
            .into_handler_for_test();
        h.on_key(key_ev()(Key::Escape));
        assert_eq!(asked.get(), 1, "对照：默认下 ESC 会询问关闭拦截器");
    }

    /// 托盘 / 热键建出来的窗口必须收得到**它自己声明**的快捷键。
    ///
    /// 常驻模式（`run_resident`）下界面全由这条路建出来，而 `App::on_shortcut` 那一份
    /// 明确不给子窗——这条断言若失守，那种应用的表现是「界面正常，所有 Ctrl+X 全部无声
    /// 失灵」，与菜单栏清焦点那次（`9aade6e`）是同一种查不出起因的故障形状。
    /// 平台告知宿主的实际后端要能从控件回调里读到（「关于」页显示用）；没告知时答软光栅。
    #[test]
    fn event_ctx_reports_active_renderer_from_host() {
        use crate::platform::{ActiveRenderer, AppHandler};
        let mut host = App::new("t", 100, 100)
            .content(Element::col())
            .into_handler_for_test();
        let root = host.tree.root.unwrap();
        let read = |t: &mut Tree| {
            let mut got = None;
            crate::testing::run_with_ctx_in(t, root, |ctx| got = Some(ctx.active_renderer()));
            got.unwrap()
        };
        assert_eq!(read(&mut host.tree), ActiveRenderer::Software);
        host.set_active_renderer(ActiveRenderer::Direct2D);
        assert_eq!(read(&mut host.tree), ActiveRenderer::Direct2D);
    }

    #[test]
    fn window_shortcut_reaches_a_window_built_from_a_callback() {
        use crate::app::test_support::key_ev;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let hit = crate::signal::signal(false);
        let req = Window::new("子窗", 200, 160)
            .on_shortcut(move |_ctx, ev| {
                if ev.key == Key::Escape && ev.pressed {
                    hit.set(true);
                    return true;
                }
                false
            })
            .content(|| Element::col().fill());
        let theme = ThemeHandle::new(Rc::new(Theme::default()));
        let ops: HotkeyOpQueue = Rc::new(RefCell::new(Vec::new()));
        let NewWindow::Create(cfg, mut handler) =
            build_new_window(req, &theme, &ops, Color::hex(0xFFFFFF))
        else {
            panic!("build_new_window 只会产出 Create");
        };
        assert_eq!(cfg.title, "子窗", "本例前提：配置确实来自那个 Window");

        handler.set_scale(1.0);
        let mut pm = Pixmap::new(200, 160).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(200, 160));

        let k = key_ev();
        assert!(
            handler.on_key(k(Key::Escape)),
            "回调返回 true 即已消费这一键"
        );
        assert!(hit.get(), "窗口自己声明的快捷键该被调用");
        assert!(
            !handler.wants_close(),
            "被吃掉的 Escape 不该再落到框架的关窗兜底上——设置页按 Esc 是返回，不是关窗"
        );
    }

    /// `Window::position` / `skip_taskbar` 必须一路搬进建窗配置。
    ///
    /// 子窗请求转配置时其余字段由 `..WindowConfig::default()` 兜底，漏写一行就被静默填成
    /// 默认值——症状是「设了却不生效」，平台层收到的就是 `None` / `false`，查不出错。
    #[test]
    fn window_position_and_skip_taskbar_reach_the_platform_config() {
        let theme = ThemeHandle::new(Rc::new(Theme::default()));
        let ops: HotkeyOpQueue = Rc::new(RefCell::new(Vec::new()));
        let req = Window::new("贴图", 120, 80)
            .position(-1920, 40)
            .skip_taskbar(true)
            .always_on_top(true)
            .activate_on_show(false)
            .window_outline(crate::platform::WindowOutline::Off)
            .window_corner(crate::platform::WindowCorner::Square)
            .content(|| Element::col().fill());
        let NewWindow::Create(cfg, _) = build_new_window(req, &theme, &ops, Color::hex(0xFFFFFF))
        else {
            panic!("build_new_window 只会产出 Create");
        };
        assert_eq!(
            cfg.position,
            Some((-1920, 40)),
            "副屏在左时坐标为负，原样传下去"
        );
        assert!(cfg.skip_taskbar);
        assert!(cfg.always_on_top, "置顶没搬就会被静默填成 false");
        assert!(!cfg.activate_on_show);
        assert_eq!(
            cfg.window_outline,
            crate::platform::WindowOutline::Off,
            "外框策略经 `..WindowConfig::default()` 时没搬就会被静默填成 Auto"
        );
        assert_eq!(
            cfg.window_corner,
            crate::platform::WindowCorner::Square,
            "圆角同理：没搬就会被静默填成 Round"
        );

        let req = Window::new("设置", 120, 80).content(|| Element::col().fill());
        let NewWindow::Create(cfg, _) = build_new_window(req, &theme, &ops, Color::hex(0xFFFFFF))
        else {
            panic!("build_new_window 只会产出 Create");
        };
        assert_eq!(cfg.position, None, "对照：不设就交给系统摆放");
        assert!(!cfg.skip_taskbar);
        assert!(!cfg.always_on_top);
        assert!(cfg.activate_on_show);
        assert_eq!(cfg.window_outline, crate::platform::WindowOutline::Auto);
        assert_eq!(cfg.window_corner, crate::platform::WindowCorner::Round);
    }

    /// 单例去重是在**开窗那一刻**按窗口登记表判的——这正是「同一个回调里对同一个键既关
    /// 又开」不成立的机制：关窗只是投递 `WM_CLOSE`，那一刻窗口还在表里，于是本次开窗
    /// 退化成 `Focus`（激活那个正在关闭的窗口），随后它被关掉，净结果一个窗口都没有。
    ///
    /// 钉住它是因为那个结论**看起来**可以靠调换关窗与开窗的次序解决，而实际上不能
    /// （两条路都改不了投递与即时的时间差）。日后若真要支持重开，改的是登记表那一侧
    /// （关窗时就把键摘掉），到时这条测试会失败并把人领到这段说明。
    #[test]
    fn a_single_key_still_in_the_registry_degrades_to_focus() {
        let req = || {
            Window::new("主界面", 200, 160)
                .single("main")
                .content(|| Element::col().fill())
        };
        let got = make_callback_window(req(), &|k| k == "main");
        assert!(
            matches!(got, Some(NewWindow::Focus(ref k)) if k == "main"),
            "登记表里还有这个键时只激活、不新建"
        );

        // 表里没有才会真的建窗。这条要求应用级设施在位（子窗的主题与热键队列取自那里）。
        APP_SERVICES.with(|s| {
            *s.borrow_mut() = Some(AppServices {
                theme_src: ThemeHandle::new(Rc::new(Theme::default())),
                hotkey_ops: Rc::new(RefCell::new(Vec::new())),
                system_theme: None,
                intervals: Vec::new(),
            })
        });
        let got = make_callback_window(req(), &|_| false);
        assert!(
            matches!(got, Some(NewWindow::Create(..))),
            "键不在表里时应当真的建一个新窗口"
        );
        APP_SERVICES.with(|s| *s.borrow_mut() = None);
    }

    /// 同一批里的两个同键请求，第二个必须退化成 `Focus` 而不是再建一个窗口。
    ///
    /// 这条以往只在窗口路径（`UiHost::take_new_windows`）上成立，回调路径漏了：`is_open`
    /// 查的是平台的窗口登记表，而本批第一个窗口要等真正建出来才登记，此刻还不在表里。
    /// 失败形态是**两个同键窗口各持一棵树、抢同一批 `Signal`，且不报任何错**——常驻应用
    /// 里「双击图标没反应、再双击一次」就会把两条消息送进同一批。
    #[test]
    fn two_requests_with_the_same_key_in_one_batch_build_only_one_window() {
        let _ = crate::event::take_callback_windows();
        APP_SERVICES.with(|s| {
            *s.borrow_mut() = Some(AppServices {
                theme_src: ThemeHandle::new(Rc::new(Theme::default())),
                hotkey_ops: Rc::new(RefCell::new(Vec::new())),
                system_theme: None,
                intervals: Vec::new(),
            })
        });
        for _ in 0..2 {
            crate::event::push_callback_window(
                Window::new("主界面", 200, 160)
                    .single("main")
                    .content(Element::col),
            );
        }

        let got = take_callback_windows(&|_| false);
        assert_eq!(got.len(), 2, "两条请求都该有结果");
        assert!(matches!(got[0], NewWindow::Create(..)), "第一条真的建窗");
        assert!(
            matches!(got[1], NewWindow::Focus(ref k) if k == "main"),
            "第二条只激活第一条那个，不再建一个同键窗口"
        );
        APP_SERVICES.with(|s| *s.borrow_mut() = None);
    }

    /// 常驻应用截图时，窗口那份配置与 `App` 上解析出的截屏参数要合成一份。
    ///
    /// `--size` 压过窗口自己的尺寸**并放开 `min_size`**：要截的正是下限处的布局，
    /// 还受钳制就永远截不到那张图（语义与非常驻路径一致，见 `screenshot_args`）。
    #[test]
    fn screenshot_cfg_merges_window_shape_with_app_screenshot_args() {
        // `WindowConfig` 不是 `Clone`（带图标、托盘这些拥有型字段），故现造两份。
        let mk_win = || WindowConfig {
            title: "主界面".into(),
            width: 920,
            height: 620,
            min_width: 720,
            min_height: 480,
            frameless: true,
            renderer: Renderer::Software,
            ..WindowConfig::default()
        };
        let app = WindowConfig {
            // `App::resident` 给的是 0×0——没给 `--size` 时就该保持窗口自己的尺寸。
            width: 0,
            height: 0,
            screenshot: Some(PathBuf::from("out.png")),
            screenshot_scale: 2.0,
            screenshot_clicks: vec![platform::ScreenshotClick::At(28, 596)],
            renderer: Renderer::Gpu,
            ..WindowConfig::default()
        };

        let got = merge_screenshot_cfg(mk_win(), &app);
        assert_eq!(got.width, 920, "没给 --size 时用窗口自己的尺寸");
        assert_eq!(got.min_width, 720, "下限也该原样留着");
        assert!(got.frameless, "窗口自身的形状不该被截屏参数冲掉");
        assert_eq!(
            got.screenshot.as_deref(),
            Some(std::path::Path::new("out.png"))
        );
        assert_eq!(got.screenshot_scale, 2.0);
        assert_eq!(
            got.screenshot_clicks,
            vec![platform::ScreenshotClick::At(28, 596)]
        );
        assert_eq!(got.renderer, Renderer::Gpu, "--renderer 该压过窗口那份");

        let sized = merge_screenshot_cfg(
            mk_win(),
            &WindowConfig {
                width: 400,
                height: 300,
                ..app
            },
        );
        assert_eq!(
            (sized.width, sized.height),
            (400, 300),
            "--size 压过窗口尺寸"
        );
        assert_eq!(
            (sized.min_width, sized.min_height),
            (0, 0),
            "--size 要一并放开下限，否则截不到最小尺寸下的布局"
        );
    }

    #[test]
    fn channel_returns_sendable_sender() {
        crate::sync::reset_pumps();
        let mut app = App::new("t", 100, 100);
        let tx = app.channel::<u32>(|_ctx, _m| {});
        let h = std::thread::spawn(move || tx.send(5));
        assert!(h.join().unwrap().is_ok());
        // pump 现在登记在 App 级（`crate::sync`）而不是 `App` 自己身上。
        let pumps = crate::sync::take_pumps();
        assert_eq!(pumps.len(), 1);
        crate::sync::put_pumps(pumps);
        crate::sync::reset_pumps();
    }

    /// 消费权：无人持有时先来先得，持有者之外一律为假；持有者析构后交还，
    /// 下一个出帧的窗口就地接管——主窗关掉后子窗要能继续排空通道，靠的就是这条。
    #[test]
    fn channel_owner_is_claimed_once_and_released() {
        crate::sync::reset_pumps();
        let (a, b) = (crate::sync::next_host_id(), crate::sync::next_host_id());

        assert!(crate::sync::claim_channel_owner(a), "无人持有时应就地接管");
        assert!(crate::sync::claim_channel_owner(a), "持有者可反复认领");
        assert!(!crate::sync::claim_channel_owner(b), "非持有者不得排空");

        crate::sync::release_channel_owner(b);
        assert!(
            !crate::sync::claim_channel_owner(b),
            "非持有者的释放应无副作用"
        );

        crate::sync::release_channel_owner(a);
        assert!(
            crate::sync::claim_channel_owner(b),
            "持有者交还后由下一个接管"
        );
        crate::sync::reset_pumps();
    }

    #[test]
    fn on_interval_registers() {
        let app =
            App::new("t", 100, 100).on_interval(std::time::Duration::from_millis(100), |_ctx| {});
        assert_eq!(app.intervals.len(), 1);
    }

    /// `defer_blocking` 排入的闭包由 `take_dialog_request` 取走，且**取走时还没跑**——
    /// 它必须等到平台在事件分发完全返回后才 `run()`，这正是它存在的意义。
    ///
    /// 自由函数已废弃（改用 `ctx.defer_blocking`），但队列还得为老代码工作，故继续测。
    #[test]
    #[allow(deprecated)]
    fn deferred_closures_run_only_when_dialog_request_is_executed() {
        use std::cell::Cell as StdCell;
        let hits: Rc<StdCell<usize>> = Rc::new(StdCell::new(0));
        let (a, b) = (hits.clone(), hits.clone());
        defer_blocking(move || a.set(a.get() + 1));
        defer_blocking(move || b.set(b.get() + 10));

        let mut host = App::new("t", 100, 100)
            .content(Element::col())
            .into_handler_for_test();
        let req = host.take_dialog_request().expect("应取到延迟闭包请求");
        assert_eq!(hits.get(), 0, "取走时不该已经执行");
        req.run();
        assert_eq!(hits.get(), 11, "两个闭包应按排入顺序都跑到");
        assert!(
            host.take_dialog_request().is_none(),
            "队列已取空，不应重复交付"
        );
    }

    /// hide_on_minimize 是**拉取式**的：平台层在 WM_SIZE/SIZE_MINIMIZED 里问一次，
    /// 而不是像 hide_on_close 那样留一条 WindowOp 意图。
    ///
    /// 两者形状不同是有理由的：关闭必经核心层的决策链（`on_close_request`），最小化
    /// 却可以从系统标题栏、任务栏、Win+Down 直接进来，核心层根本不在场。
    #[test]
    fn hide_on_minimize_is_pulled_by_platform() {
        let app = App::new("t", 100, 100).content(Element::col());
        let host = app.into_handler_for_test();
        assert!(!host.hide_on_minimize(), "默认不该改最小化的行为");

        let app = App::new("t", 100, 100)
            .hide_on_minimize()
            .content(Element::col());
        let mut host = app.into_handler_for_test();
        assert!(host.hide_on_minimize());
        assert_eq!(
            host.take_window_op(),
            None,
            "它不排意图——排了平台就会在最小化之外又隐藏一次"
        );
    }

    /// 默认（未开 hide_on_close）：关闭请求获准 → 真关，不留窗口操作。
    #[test]
    fn close_request_closes_by_default() {
        let app = App::new("t", 100, 100).content(Element::col());
        let mut app = app.into_handler_for_test();
        assert!(app.on_close_request(), "默认应允许关闭");
        assert_eq!(app.take_window_op(), None, "不该留下窗口操作");
    }

    /// hide_on_close：关闭请求被拒（不关窗），改留下 Hide 意图交平台层执行。
    #[test]
    fn hide_on_close_turns_close_into_hide() {
        let app = App::new("t", 100, 100)
            .hide_on_close()
            .content(Element::col());
        let mut app = app.into_handler_for_test();
        assert!(!app.on_close_request(), "hide_on_close 时不该关窗");
        assert_eq!(
            app.take_window_op(),
            Some(WindowOp::Hide),
            "须留下 Hide 意图——平台层靠它在借用释放后隐藏窗口"
        );
    }

    /// 拦截器优先于 hide_on_close：拦截器拒绝时，连 Hide 都不该发生。
    /// 这是文档承诺的「未保存提示与关闭即隐藏可并存」的前提。
    #[test]
    fn close_handler_takes_priority_over_hide_on_close() {
        let app = App::new("t", 100, 100)
            .hide_on_close()
            .on_close_request(|_ctx| false)
            .content(Element::col());
        let mut app = app.into_handler_for_test();
        assert!(!app.on_close_request());
        assert_eq!(
            app.take_window_op(),
            None,
            "拦截器拒绝时窗口应原样留着，既不关也不隐"
        );
    }

    /// 关闭拦截器拿得到真正的 `EventCtx`，且它请求的副作用走的是与控件回调同一条宿主
    /// 消费路径。这是"挡下这次关闭 + 弹确认框"这个流程的前提：`defer_blocking` 排出的
    /// 闭包必须**在取走前不执行**（原生模态框只能在事件分发完全返回后弹），拦截器同时
    /// 还能 toast 提示。ctx 的 `self_id` 是根节点——这些回调不属于任何控件。
    #[test]
    fn close_handler_gets_ctx_and_its_requests_reach_the_host() {
        use std::cell::Cell as StdCell;
        let ran: Rc<StdCell<bool>> = Rc::new(StdCell::new(false));
        let seen_id: Rc<RefCell<Option<NodeId>>> = Rc::new(RefCell::new(None));
        let (r, sid) = (ran.clone(), seen_id.clone());
        let app = App::new("t", 100, 100)
            .on_close_request(move |ctx| {
                *sid.borrow_mut() = Some(ctx.id());
                ctx.toast("有未保存的更改");
                let r = r.clone();
                ctx.defer_blocking(move || r.set(true));
                false
            })
            .content(Element::col());
        let mut app = app.into_handler_for_test();
        let root = app.tree.root;

        assert!(!app.on_close_request(), "拦截器返回 false 应挡下关闭");
        assert_eq!(*seen_id.borrow(), root, "App 级回调的 self_id 是根节点");
        assert_eq!(app.toast.items.len(), 1, "ctx.toast 应经宿主上屏");
        assert!(!ran.get(), "延迟闭包在取走前不得执行");
        app.take_dialog_request()
            .expect("ctx.defer_blocking 应产出对话框请求")
            .run();
        assert!(ran.get(), "平台执行请求后闭包才跑");
    }

    /// 定时器回调的副作用同样到达宿主：toast 上屏、`request_close` 变成宿主的关窗意图
    /// （平台在帧路径轮询 `wants_close`）。
    #[test]
    fn interval_callback_gets_ctx_and_its_requests_reach_the_host() {
        let seen_id: Rc<RefCell<Option<NodeId>>> = Rc::new(RefCell::new(None));
        let sid = seen_id.clone();
        let app = App::new("t", 100, 100)
            .on_interval(Duration::from_millis(10), move |ctx| {
                *sid.borrow_mut() = Some(ctx.id());
                ctx.toast("时间到");
                ctx.request_close();
            })
            .content(Element::col());
        let mut app = app.into_handler_for_test();
        let root = app.tree.root;

        assert!(app.on_interval_fired(0), "回调请求了副作用即需重绘");
        assert_eq!(*seen_id.borrow(), root, "App 级回调的 self_id 是根节点");
        assert_eq!(app.toast.items.len(), 1, "ctx.toast 应经宿主上屏");
        assert!(app.wants_close(), "ctx.request_close 应落成宿主关窗意图");
        assert!(!app.on_interval_fired(9), "越界下标不该被当成跑过");
    }

    /// 空闲零 CPU：什么都没改的定时器回调**不得**出帧。
    ///
    /// 回归场景：看门狗类轮询挂一个 120ms 的 `on_interval`，回调大多数 tick 什么都不做，
    /// 原先每个 tick 仍整窗重排 + 整窗光栅，任务管理器里常驻十几个点的 CPU。
    #[test]
    fn idle_interval_callback_requests_no_frame() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let app = App::new("t", 60, 60)
            .on_interval(Duration::from_millis(120), |_| {})
            .content(Element::col().width(60).height(60));
        let mut app = app.into_handler_for_test();
        app.set_scale(1.0);
        let mut pm = Pixmap::new(60, 60).unwrap();
        app.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(60, 60));

        assert!(!app.on_interval_fired(0), "空回调不该要求重绘");
        assert!(!app.damage.needs_full, "空回调不该置整窗");
        assert!(!app.damage.needs_relayout, "空回调不该置重排");
    }

    /// 定时器里写信号 → 必须出帧且整窗：读这个信号的可能是窗口里任何一处，
    /// 回调本身不属于任何控件，给不出更精确的脏区。
    #[test]
    fn interval_signal_write_requests_full_frame() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let n = crate::signal::signal(0u32);
        let app = App::new("t", 60, 60)
            .on_interval(Duration::from_millis(120), move |_| n.set(n.get() + 1))
            .content(Element::col().width(60).height(60));
        let mut app = app.into_handler_for_test();
        app.set_scale(1.0);
        let mut pm = Pixmap::new(60, 60).unwrap();
        app.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(60, 60));

        // 同帧另有一块小脏区（光标闪烁之类）：没有它，无脏区本就整窗，"整窗"断言测不到
        // 升级那一行。有了它，漏升就会按这块小脏区局部重绘，读信号的别处停在旧值。
        app.damage.event = Some(crate::geometry::Rect::new(4, 4, 8, 8));
        assert!(app.on_interval_fired(0), "写了信号必须出帧");
        assert_eq!(n.get(), 1);
        app.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(60, 60));
        assert!(app.damage.last_frame_full, "定时器写信号的那一帧应整窗");
    }

    /// 运行期句柄（主题 / 语言 / 热键 / 托盘）不写信号、不经 ctx，只会请求一帧。
    /// 定时器里调它们也必须出帧：平台在帧外不读续帧请求，那些意图都在帧路径上消费。
    #[test]
    fn interval_runtime_handle_requests_frame() {
        let mut app = App::new("t", 60, 60);
        let th = app.theme_handle();
        let app = app
            .on_interval(Duration::from_millis(120), move |_| {
                th.set(crate::theme::Theme::dark())
            })
            .content(Element::col());
        let mut app = app.into_handler_for_test();
        assert!(app.on_interval_fired(0), "定时器里换主题应出帧");
    }

    /// 定时器里只排了指定窗口的操作 / 按键关窗：它们不写信号、不经 ctx 的副作用字段，
    /// 但同样要出帧——队列在帧收尾处消费，不出帧就搁到下一次用户输入。
    #[test]
    fn interval_window_requests_request_frame() {
        let app = App::new("t", 60, 60)
            .on_interval(Duration::from_millis(120), |_| {
                crate::event::request_window_op(
                    crate::event::WindowTarget::Main,
                    crate::event::WindowOp::Show,
                )
            })
            .on_interval(Duration::from_millis(120), |ctx| ctx.close_window("panel"))
            .on_interval(Duration::from_millis(120), |_| {
                crate::event::close_window("panel")
            })
            .content(Element::col());
        let mut app = app.into_handler_for_test();
        assert!(app.on_interval_fired(0), "request_window_op 应出帧");
        assert!(app.on_interval_fired(1), "ctx.close_window 应出帧");
        assert!(app.on_interval_fired(2), "event::close_window 应出帧");
        let _ = crate::event::take_targeted_ops();
        let _ = crate::event::take_callback_closes();
    }

    /// 不写信号、只经 ctx 显式失效（`mark_dirty`）同样算"改了东西"。
    #[test]
    fn interval_explicit_mark_dirty_requests_frame() {
        let app = App::new("t", 60, 60)
            .on_interval(Duration::from_millis(120), |ctx| ctx.mark_dirty())
            .content(Element::col());
        let mut app = app.into_handler_for_test();
        assert!(app.on_interval_fired(0), "ctx.mark_dirty 应出帧");
    }

    /// 通道消息的处理器拿得到 ctx，且**每条消息各一份副作用**：`DispatchResult` 的
    /// toast 是 `Option`，一批消息共用一份就只剩最后一条，"三个任务完成弹三条提示"
    /// 会静默丢两条。排空发生在 render 起始，故用真实的一帧来验。
    #[test]
    fn channel_messages_get_ctx_and_each_ones_toast_reaches_the_host() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let seen_id: Rc<RefCell<Option<NodeId>>> = Rc::new(RefCell::new(None));
        let sid = seen_id.clone();
        let mut app = App::new("t", 50, 50);
        let tx = app.channel::<u32>(move |ctx, n| {
            *sid.borrow_mut() = Some(ctx.id());
            ctx.toast(format!("第 {n} 项完成"));
        });
        let app = app.content(Element::col());
        tx.send(1).unwrap();
        tx.send(2).unwrap();

        let mut handler = app.into_handler_for_test();
        let root = handler.tree.root;
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(50, 50).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(50, 50));

        assert_eq!(*seen_id.borrow(), root, "App 级回调的 self_id 是根节点");
        let texts: Vec<String> = handler
            .toast
            .items
            .iter()
            .map(|t| t.req.text.clone())
            .collect();
        assert_eq!(
            texts,
            vec!["第 1 项完成".to_string(), "第 2 项完成".to_string()],
            "两条消息各自的 toast 都该上屏，不能互相覆盖"
        );
    }

    /// 无边框窗口的自绘 × 必须与系统 ×、Alt+F4 走**同一条**决策链。
    ///
    /// 回归的是一个真实故障：自绘 × 当初走 `res.close` 直落，于是 `on_close_request`
    /// 拦得住 Alt+F4 却拦不住 ×——而无边框窗口的 × 恰恰是用户最常点的那个，守卫因此
    /// 形同虚设（下游那个"改了内容点 × 直接丢失、按 Alt+F4 才提示"的报告即由此而来）。
    #[test]
    fn frameless_close_button_goes_through_the_close_guard() {
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::geometry::Point;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use crate::ui::WindowButtonKind;
        use std::cell::Cell;
        use tiny_skia::Pixmap;

        let asked = std::rc::Rc::new(Cell::new(0u32));
        let a = asked.clone();
        let app = App::new("t", 200, 100)
            // 一律拦下：模拟"有未保存的更改，先问一句"。
            .on_close_request(move |_ctx| {
                a.set(a.get() + 1);
                false
            })
            .content(
                Element::col()
                    .fill()
                    .child(Element::window_button(WindowButtonKind::Close)),
            );
        let mut handler = app.into_handler_for_test();
        let mut pm = Pixmap::new(200, 100).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(200, 100));

        let at = Point::new(20, 20);
        handler.on_pointer(PointerEvent::single(
            PointerKind::Down,
            at,
            MouseButton::Left,
        ));
        handler.on_pointer(PointerEvent::single(PointerKind::Up, at, MouseButton::Left));

        assert_eq!(asked.get(), 1, "自绘 × 必须问过 on_close_request");
        assert!(!handler.wants_close(), "守卫拒绝时不该关窗");
    }

    /// `force_close` 是给"应用已决定"的场合（安装器要求退出、用户已在确认框里选过），
    /// 它**跳过**守卫——否则会变成"安装器等窗口关、窗口等用户回答"。
    #[test]
    fn force_close_skips_the_guard() {
        use std::cell::Cell;
        let asked = std::rc::Rc::new(Cell::new(0u32));
        let a = asked.clone();
        let app = App::new("t", 100, 100)
            .on_close_request(move |_ctx| {
                a.set(a.get() + 1);
                false
            })
            .content(Element::col());
        let mut app = app.into_handler_for_test();
        app.apply_close_intent(); // force_close 的落地路径
        assert_eq!(asked.get(), 0, "force_close 不该问守卫");
        assert!(app.wants_close());
    }

    /// 已决定的关闭（`force_close`）也须受 hide_on_close 约束。
    #[test]
    fn widget_request_close_respects_hide_on_close() {
        let app = App::new("t", 100, 100)
            .hide_on_close()
            .content(Element::col());
        let mut app = app.into_handler_for_test();
        app.apply_close_intent();
        assert!(
            !app.wants_close(),
            "hide_on_close 时控件请求关闭不该退出进程"
        );
        assert_eq!(app.take_window_op(), Some(WindowOp::Hide));
    }

    /// 未开 hide_on_close 时，已决定的关闭仍须真关——不可回归。
    #[test]
    fn widget_request_close_still_closes_by_default() {
        let app = App::new("t", 100, 100).content(Element::col());
        let mut app = app.into_handler_for_test();
        app.apply_close_intent();
        assert!(app.wants_close());
        assert_eq!(app.take_window_op(), None);
    }

    /// 回归（多窗口地基）：续帧请求必须归各宿主自己所有。
    ///
    /// `anim` 的请求位是**线程全局**的，而每帧起始都会 `reset_request()` 清一次。同线程
    /// 跑两个窗口时，后绘制的那个会把前一个刚提出的续帧请求一并抹掉；若 `wants_animation`
    /// 直接读全局位，前者的动画就在对方出帧的瞬间冻住。故各宿主在帧末把它收进自己的字段。
    /// 运行期换主题后，平台**下一次清屏**就要拿到新底色——不能等一帧。
    ///
    /// 平台是在 `render` **之前**清屏的，而 `UiHost::bg` 字段要到 `render` 里的
    /// `begin_frame` 才刷新。若 `AppHandler::bg` 读那个字段就永远慢一帧：换主题后的
    /// 那一帧按旧底色清屏、控件却已用新主题画好，停在这里就是"浅色文字画在浅色底上"。
    /// 故本测试**刻意不渲染**，直接查——那正是平台清屏时所处的时刻。
    #[test]
    fn bg_follows_theme_without_rendering_a_frame() {
        use crate::platform::AppHandler;
        let mut app = App::new("t", 100, 100);
        let theme = app.theme_handle();
        let h = app.content(Element::col().fill()).into_handler_for_test();

        let light_bg = h.bg().expect("宿主应报告清屏色");
        assert_eq!(light_bg, Theme::default().palette.bg);

        theme.set(Theme::dark());
        let dark_bg = h.bg().expect("宿主应报告清屏色");
        assert_ne!(light_bg, dark_bg, "换主题后底色必须立刻变，不能等下一帧");
        assert_eq!(dark_bg, Theme::dark().palette.bg);
    }

    /// 换主题要让**所有**窗口刷新，而不只是触发换肤的那个。
    ///
    /// 主题源为所有窗口共享，但 `anim::request_repaint` 只唤起当前窗口。此前换肤能联动
    /// 纯属巧合——示例用一个 `Signal<bool>` 记明暗，是那次**信号写入**顺带触发了跨窗
    /// 广播；只调 `theme.set()` 的写法则不会。
    #[test]
    fn theme_switch_requests_cross_window_refresh() {
        let mut app = App::new("t", 100, 100);
        let theme = app.theme_handle();
        let _h = app.content(Element::col().fill()).into_handler_for_test();
        // 清掉建树期间可能积累的标记，隔离本次断言。
        let _ = crate::signal::take_cross_window_dirty();

        theme.set(Theme::dark());
        assert!(
            crate::signal::take_cross_window_dirty(),
            "换主题必须请求跨窗刷新，否则其他窗口停在旧配色"
        );
    }

    /// 换语言与换主题走同一条失效契约：都必须请求跨窗刷新。
    ///
    /// 理由与换主题逐字相同（见上一条）：译文目录为所有窗口共享，而 `request_repaint`
    /// 只唤起当前窗口。少这一笔，设置窗里点了"English"，主窗还停在中文——除非应用碰巧
    /// 同时写了个信号。
    #[test]
    #[cfg(feature = "i18n")]
    fn locale_switch_requests_cross_window_refresh() {
        let mut app = App::new("t", 100, 100);
        let lang = app.locale_handle();
        let _h = app.content(Element::col().fill()).into_handler_for_test();
        crate::i18n::install(
            crate::i18n::Locales::builder()
                .embed("[meta]\nlocale = \"zh-CN\"\n[t]\na = \"甲\"\n")
                .embed("[meta]\nlocale = \"en\"\n[t]\na = \"A\"\n")
                .build(),
        );
        // 清掉建树期间可能积累的标记，隔离本次断言。
        let _ = crate::signal::take_cross_window_dirty();

        assert!(lang.set("en"));
        assert!(
            crate::signal::take_cross_window_dirty(),
            "换语言必须请求跨窗刷新，否则其他窗口停在旧语言"
        );
    }

    /// 窗口标题跟随语言，且**只在真的变了时**才推给系统。
    ///
    /// 三条断言各挡一类错：
    /// 1. 建窗后立刻问一次必须是 `None`——平台已经拿 `cfg.title` 建过窗，再推一遍是
    ///    白白让标题栏重绘一次（每帧都问，这一次就是每帧一次）。
    /// 2. 换语言后必须给出新标题——这正是 `App::title` 存在的理由。
    /// 3. 紧接着再问必须是 `None`——比对逻辑真的生效了，而不是每次都返回 `Some`。
    #[test]
    #[cfg(feature = "i18n")]
    fn window_title_follows_the_language() {
        use crate::platform::AppHandler;
        crate::i18n::install(
            crate::i18n::Locales::builder()
                .embed("[meta]\nlocale = \"zh-CN\"\n[app]\ntitle = \"演示\"\n")
                .embed("[meta]\nlocale = \"en\"\n[app]\ntitle = \"Demo\"\n")
                .initial(crate::i18n::Initial::Fixed("zh-CN".into()))
                .build(),
        );
        let lang = crate::i18n::LocaleHandle::new();
        let mut host = App::new("占位", 100, 100)
            .title(crate::t!("app.title"))
            .content(Element::col().fill())
            .into_handler_for_test();

        assert_eq!(
            host.take_window_title(),
            None,
            "建窗时标题已是译文，首次轮询不该再推一遍"
        );

        assert!(lang.set("en"));
        assert_eq!(host.take_window_title().as_deref(), Some("Demo"));
        assert_eq!(host.take_window_title(), None, "没再变化就不该重复推送");
    }

    /// 子窗口的标题也跟随语言（`Window::title`）。
    ///
    /// 子窗各有一份自己的宿主，所以这条不是"主窗那套顺带生效"，而是标题来源要真的
    /// 一路送到子窗宿主上：`Window::title` → `WindowRequest::title_src` →
    /// `build_new_window` → 那个 `UiHost`。中间任一环漏接的症状都是"子窗标题不跟随"，
    /// 而子窗要真窗口才看得见，自测最容易漏。
    #[test]
    #[cfg(feature = "i18n")]
    fn child_window_title_follows_the_language() {
        use crate::platform::AppHandler;
        crate::i18n::install(
            crate::i18n::Locales::builder()
                .embed("[meta]\nlocale = \"zh-CN\"\n[app]\nsettings = \"设置\"\n")
                .embed("[meta]\nlocale = \"en\"\n[app]\nsettings = \"Settings\"\n")
                .initial(crate::i18n::Initial::Fixed("zh-CN".into()))
                .build(),
        );
        let lang = crate::i18n::LocaleHandle::new();
        let mut h = App::new("main", 200, 200)
            .content(Element::col().fill())
            .into_handler_for_test();

        let root = h.tree.root.expect("根节点");
        let res = h.tree.run_detached(root, |ctx| {
            ctx.open_window(
                Window::new("占位", 420, 320)
                    .title(crate::t!("app.settings"))
                    .content(|| Element::col().fill()),
            );
        });
        h.apply_app_effects(res);
        let (cfg, mut child) = expect_create(
            h.take_new_windows(&|_| false)
                .into_iter()
                .next()
                .expect("应有一个待建子窗"),
        );

        assert_eq!(
            cfg.title, "设置",
            "建窗那一刻就该是译文，不能先闪一下 `Window::new` 给的占位标题"
        );
        assert_eq!(child.take_window_title(), None, "首次轮询不该重推同一份");

        assert!(lang.set("en"));
        assert_eq!(child.take_window_title().as_deref(), Some("Settings"));
        assert_eq!(child.take_window_title(), None, "没再变化就不该重复推送");
    }

    /// 只写 `App::new` 的应用行为不变：没有标题来源就永远不推。
    ///
    /// 这条守的是兼容性——`take_window_title` 是每帧都调的新通路，它对既有应用必须
    /// 完全无声。
    #[test]
    #[cfg(feature = "i18n")]
    fn window_title_is_never_pushed_without_a_source() {
        use crate::platform::AppHandler;
        let mut host = App::new("固定标题", 100, 100)
            .content(Element::col().fill())
            .into_handler_for_test();
        assert_eq!(host.take_window_title(), None);
        assert!(crate::i18n::LocaleHandle::new().set("en"));
        assert_eq!(
            host.take_window_title(),
            None,
            "没有标题来源，换语言也不该推"
        );
    }

    /// 在**控件回调里**换语言，紧接着的那一帧必须整窗重画。
    ///
    /// `LocaleHandle::set` 经 `anim::request_repaint` 请求整窗，而那一位是帧概念：
    /// 下一帧 `render` 开头的 `reset_request` 会先把它清掉。回调里发出的请求因此活不到
    /// 下一帧——实测症状是「启动后第一次点语言按钮界面不变，再点一次才切过去」：
    /// 那一帧只按按钮自己的小脏区局部重画，别处的文字停在旧语言上。
    #[test]
    #[cfg(feature = "i18n")]
    fn language_switch_from_a_click_repaints_the_whole_window() {
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        crate::i18n::install(
            crate::i18n::Locales::builder()
                .embed("[meta]\nlocale = \"zh-CN\"\n[t]\nlabel = \"短\"\n")
                .embed("[meta]\nlocale = \"en\"\n[t]\nlabel = \"long\"\n")
                .initial(crate::i18n::Initial::Fixed("zh-CN".into()))
                .build(),
        );
        let lang = crate::i18n::LocaleHandle::new();
        let mut host = App::new("t", 300, 200)
            .content(
                Element::col()
                    .child(
                        Element::button("EN")
                            .width(80)
                            .height(30)
                            .on_click(move |_| {
                                lang.set("en");
                            }),
                    )
                    .child(Element::label(crate::t!("t.label")).width(200)),
            )
            .into_handler_for_test();
        host.set_scale(1.0);
        let mut pm = tiny_skia::Pixmap::new(300, 200).unwrap();
        host.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        for kind in [PointerKind::Move, PointerKind::Down, PointerKind::Up] {
            host.on_pointer(PointerEvent::single(
                kind,
                Point::new(20, 10),
                MouseButton::Left,
            ));
        }
        assert_eq!(crate::i18n::language(), "en", "前提：点击确实换了语言");
        host.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        assert!(
            host.damage.last_frame_full,
            "换语言后的那一帧必须整窗：否则只重画按钮，别处的文字停在旧语言上"
        );
    }

    /// 换语言后**整窗重排**：文本宽度变了会顶动同一行里的后续控件。
    ///
    /// 这条盯的是"只重画改字的那个控件"这一类错。判据故意取**兄弟节点的位置**而不是
    /// 标签自己的宽度：后者在只重画单个控件的实现下也会变，唯有兄弟被顶走才证明重排
    /// 真的发生了。
    ///
    /// 验收靠故意破坏：把 `i18n::invalidate` 里的 `request_repaint` 去掉，或让
    /// `TextContent::Msg` 在构建期定格（改成 `Static`），这条必须红。
    #[test]
    #[cfg(feature = "i18n")]
    fn switching_language_moves_the_sibling_control() {
        crate::i18n::install(
            crate::i18n::Locales::builder()
                .embed("[meta]\nlocale = \"zh-CN\"\n[t]\nlabel = \"短\"\n")
                .embed("[meta]\nlocale = \"en\"\n[t]\nlabel = \"a considerably longer label\"\n")
                .initial(crate::i18n::Initial::Fixed("zh-CN".into()))
                .build(),
        );
        let lang = crate::i18n::LocaleHandle::new();
        let mut host = App::new("t", 400, 200)
            .content(
                Element::row()
                    .child(Element::label(crate::t!("t.label")))
                    .child(Element::button("X")),
            )
            .into_handler_for_test();
        layout_once(&mut host, 400, 200);
        let root = host.tree.root.expect("根节点");
        let button = host.tree.get(root).expect("根").children[1];
        let before = host.tree.abs_bounds(button).x;

        assert!(lang.set("en"));
        layout_once(&mut host, 400, 200);
        let after = host.tree.abs_bounds(button).x;

        assert!(
            after > before,
            "换成更长的译文后，同一行里的按钮应被顶右（{before} → {after}）"
        );
    }

    /// 经 `App::bg` 显式固定的底色不跟随主题（既定语义，勿因上一条回归而改掉）。
    ///
    /// 与既有的 `explicit_bg_stays_fixed_across_theme_switch` 是两件事：那条查的是
    /// `handler.bg` **字段**（局部重绘子缓冲的填底色）、且在渲染之后；这条查的是平台
    /// 真正用来清屏的 `AppHandler::bg()` **方法**、且不渲染。
    #[test]
    fn explicit_bg_reported_to_platform_ignores_theme() {
        use crate::platform::AppHandler;
        let fixed = Color::hex(0x123456);
        let mut app = App::new("t", 100, 100).bg(fixed);
        let theme = app.theme_handle();
        let h = app.content(Element::col().fill()).into_handler_for_test();

        assert_eq!(h.bg(), Some(fixed));
        theme.set(Theme::dark());
        assert_eq!(h.bg(), Some(fixed), "显式指定的底色不该被换肤覆盖");
    }

    /// 测试辅助：把 `NewWindow` 解成 `(配置, 宿主)`。
    ///
    /// 遇到 `Focus` 直接 panic——用它的测试都断言"这批请求都该建窗"，静默跳过会让
    /// "单例误判把窗口吃掉了"表现成 `len` 对不上，而不是指着问题说话。
    fn expect_create(w: NewWindow) -> (WindowConfig, Box<dyn AppHandler>) {
        match w {
            NewWindow::Create(cfg, host) => (*cfg, host),
            NewWindow::Focus(key) => panic!("期望建窗，实际被判为激活已有单例窗口: {key}"),
        }
    }

    /// 应用级回调里 `ctx.open_url` / `ctx.defer_blocking` 必须落地，它们不需要宿主。
    ///
    /// 与 toast / 焦点 / 菜单不同：`open_url` 的落地是 `platform::open_url`（`ShellExecute`
    /// 一层皮）、`defer_blocking` 的落地是 `DialogRequest::run`，两者都是自由函数，跟窗口
    /// 与控件树无关。零窗口服务没有界面可显示结果，"打开浏览器 / 资源管理器"正是它仅有
    /// 的几条反馈出路之一，丢掉它等于把那条路堵死且不留痕迹。
    #[test]
    fn app_callback_side_effects_keep_the_host_free_ones() {
        let ran = Rc::new(std::cell::Cell::new(false));
        let flag = ran.clone();
        let res = crate::testing::run_with_ctx(move |ctx| {
            ctx.defer_blocking(move || flag.set(true));
        });
        assert!(res.dialog.is_some(), "defer_blocking 应产出 DialogRequest");
        app_side_effects(res);
        assert!(
            ran.get(),
            "延迟闭包必须真的被执行，而不是随 DispatchResult 一起丢掉"
        );

        // `open_url` 这里只断言它被取走（真去调 ShellExecute 会拉起外部程序，
        // 那条已在常驻探针上实测过：不传 URL 不开、传 URL 打开对应程序）。
        let res = crate::testing::run_with_ctx(|ctx| ctx.open_url("https://example.invalid"));
        assert_eq!(res.open_url.as_deref(), Some("https://example.invalid"));
    }

    /// `HotkeyHandle` 排下的意图必须能经**应用级**取口取走——零窗口时那是唯一的取口
    /// （`apply_hotkey_ops(hwnd)` 要有窗口才走得到）。
    ///
    /// 这条不靠真实热键触发：合成输入能否驱动全局热键取决于会话状态（本次会话中途就
    /// 失效了，纯 Win32 自测同样收不到 `WM_HOTKEY`），拿它当断言基础的测试会时灵时不灵。
    /// 队列本身是纯逻辑，钉这一段就够——真实触发那半在真机上验。
    #[test]
    fn app_hotkey_ops_drain_through_app_services() {
        use crate::event::{HotkeyOp, Key};
        let mut app = App::new("t", 100, 100);
        let hk = app.hotkey_handle(
            crate::event::Hotkey::new(Key::Char('D')).ctrl().alt(),
            |_| {},
        );
        APP_SERVICES.with(|s| {
            *s.borrow_mut() = Some(AppServices {
                theme_src: ThemeHandle::new(Rc::new(Theme::default())),
                // 与 `HotkeyHandle` 同一个 Rc——整个应用只有这一条队列。
                hotkey_ops: app.hotkey_ops.clone(),
                system_theme: None,
                intervals: Vec::new(),
            })
        });
        let _ = take_app_hotkey_ops(); // 清掉别的用例可能留下的残渣
        hk.set_enabled(false);
        assert_eq!(
            take_app_hotkey_ops(),
            vec![(0, HotkeyOp::SetEnabled(false))],
            "句柄排下的意图必须能从应用级取口取到"
        );
        assert!(
            take_app_hotkey_ops().is_empty(),
            "取走即清空：两个取口共用一条队列，同一条意图不能被应用两遍"
        );
    }

    /// 应用级回调里 `theme::current()` 必须是**当前**主题，`window_state()` 必须是
    /// `UNKNOWN`——这两项是宿主 `enter()`/`begin_frame` 注入的线程局部，没有宿主的路径
    /// 上得由 `enter_app_scope` 补。
    ///
    /// 漏掉主题那项的具体症状：`on_system_theme_changed` 里 `theme.set(暗色)` 生效了
    /// （`ThemeHandle` 不经线程局部），可此后任何应用级回调读 `theme::current()` 拿到的
    /// 仍是构建期那份浅色——"按当前主题配色拼一条通知"于是永远配错色。零窗口下这个错
    /// 不会被任何一帧纠正，因为一帧都没有。
    #[test]
    fn app_scope_injects_current_theme_and_unknown_window_state() {
        let theme_src = ThemeHandle::new(Rc::new(Theme::default()));
        APP_SERVICES.with(|s| {
            *s.borrow_mut() = Some(AppServices {
                theme_src: theme_src.clone(),
                hotkey_ops: Rc::new(RefCell::new(Vec::new())),
                system_theme: None,
                intervals: Vec::new(),
            })
        });
        // 先污染线程局部，模拟"上一个窗口留下的残值"。
        crate::theme::set_current(Rc::new(Theme::default()));
        crate::event::set_window_state(crate::event::WindowState {
            maximized: true,
            minimized: false,
            visible: true,
            maximizable: true,
            minimizable: true,
            fullscreen: false,
        });
        // 运行期换到暗色：句柄立刻变，但线程局部快照还是旧的。
        theme_src.set(Theme::dark());

        let seen = Rc::new(std::cell::Cell::new((Color::hex(0), true)));
        let f = seen.clone();
        run_app_callback(move |_ctx| {
            f.set((
                crate::theme::current().palette.bg,
                crate::event::window_state().maximized,
            ));
        });
        assert_eq!(
            seen.get().0,
            Theme::dark().palette.bg,
            "回调里读到的必须是换过之后的主题，不是构建期那份"
        );
        assert!(
            !seen.get().1,
            "窗口状态必须被重置为 UNKNOWN，不能残留已销毁窗口的快照"
        );
    }

    /// 应用级回调里创建的 `Signal` **不随任何窗口回收**——这是这条路径的已知边界，
    /// 用实测钉住，免得日后被当成"应该会自动回收"。
    ///
    /// 具体是什么泄漏：信号存在全局 arena 的槽位里，`SignalScope` 负责在窗口关闭时把
    /// 自己收集到的那批槽位还回去。应用级回调不在任何作用域内（与既有的窗口内
    /// `on_interval` 一致——`UiHost::on_interval_fired` 只 `enter()` 推窗口状态，同样不
    /// 建作用域），所以每次创建就多占一个槽位且永不归还。不是订阅泄漏（信号没有订阅
    /// 表），是**槽位单调增长**：每秒建一个信号的定时器，一天多出 86400 个槽位。
    ///
    /// 结论不是"要修"，而是"在回调里别每次都 `signal()`"——该在回调外建好、克隆进去。
    #[test]
    fn signals_created_in_app_callbacks_are_never_reclaimed() {
        let before = crate::signal::stats().live;
        for _ in 0..3 {
            run_app_callback(|_ctx| {
                let _ = crate::signal::signal(0u32);
            });
        }
        assert_eq!(
            crate::signal::stats().live,
            before + 3,
            "三次回调各建一个信号，三个槽位都还活着——这条路径不回收，是刻意记录的边界"
        );
    }

    /// 零窗口时 `event::window_state()` 读到的是 `UNKNOWN`，而它的 `visible` 是 `true`。
    ///
    /// 为什么要钉住：常驻服务若照搬文档里那段"一个热键切换显隐"的写法
    /// （`if window_state().visible { hide } else { show }`），在零窗口下会恒走 `hide`
    /// 分支——而 `hide` 在常驻模式下是空操作，于是热键**按下去永远没反应**。正确写法是
    /// `ctx.open_window(..)`，`run_resident` 的文档已写明。
    #[test]
    fn zero_window_reads_unknown_window_state() {
        let st = crate::event::WindowState::UNKNOWN;
        assert!(st.visible, "UNKNOWN.visible 为 true（见 event.rs 的理由）");
        assert!(!st.maximizable && !st.minimizable);
    }

    /// 常驻模式的入口条件（有托盘或有热键）必须是**两种构建都成立**的判据，不能只靠
    /// `debug_assert`。
    ///
    /// 这条测的是判据本身而不是 `run_resident`（那个会真的进消息循环，测试里跑不得）：
    /// release 下放行一个既无托盘也无热键的常驻应用，后果是一个没有任何入口、也没有
    /// 任何出口的进程——连「结束任务」的 `WM_CLOSE` 都够不着它（那要有窗口才收得到），
    /// 用户只能强杀。所以这个判据被改成无条件生效，此处钉住它不被改回 debug-only。
    #[test]
    fn resident_entry_requires_tray_or_hotkey_in_both_profiles() {
        let bare = App::resident("t");
        assert!(
            bare.cfg.tray.is_none() && bare.cfg.hotkeys.is_empty(),
            "裸的常驻应用没有任何入口，`run_resident` 必须拒绝启动"
        );
        let with_hotkey = App::resident("t").hotkey(
            crate::event::Hotkey::new(crate::event::Key::Char('D'))
                .ctrl()
                .alt(),
            |ctx| ctx.show_window(),
        );
        assert!(
            !with_hotkey.cfg.hotkeys.is_empty(),
            "只有热键、没有托盘也算有入口：热键能唤出窗口，退出走窗口自己的关闭"
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "creates a real native window; run with --ignored --test-threads=1"]
    fn visible_channel_closes_a_keyed_window_without_apphost_timers() {
        crate::sync::reset_pumps();
        enum Message {
            Close,
            Quit,
        }
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let activated = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_activation = activated.clone();
        let mut app = App::resident("channel close regression");
        let quit = app.tray_handle();
        let sender = app.channel(move |ctx, message| match message {
            Message::Close => ctx.close_window("visible-channel-test"),
            Message::Quit => quit.quit(),
        });
        let background = sender.clone();
        let worker = std::thread::spawn(move || {
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            std::thread::sleep(Duration::from_millis(150));
            let nonactivating = unsafe {
                use windows::Win32::UI::WindowsAndMessaging::{
                    FindWindowW, GetForegroundWindow, IsWindowVisible,
                };
                FindWindowW(None, windows::core::w!("channel close regression")).is_ok_and(
                    |popup| IsWindowVisible(popup).as_bool() && GetForegroundWindow() != popup,
                )
            };
            background.send(Message::Close).unwrap();
            let closed = closed_rx.recv_timeout(Duration::from_secs(3)).is_ok();
            background.send(Message::Quit).unwrap();
            (closed, nonactivating)
        });
        let request = Window::new("channel close regression", 200, 100)
            .single("visible-channel-test")
            .activate_on_show(false)
            .frameless(true)
            .centered(true)
            .skip_taskbar(true)
            .on_window_activated(move |_, active| {
                if active {
                    seen_activation.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .on_close_request(move |_| {
                let _ = closed_tx.send(());
                true
            })
            .content(move || {
                let _ = ready_tx.send(());
                Element::label("channel close regression")
            });
        assert!(app.start_window(request).run_resident());
        let (closed, nonactivating) = worker.join().unwrap();
        assert!(
            closed,
            "visible window must consume keyed close without another AppHost event"
        );
        assert!(
            nonactivating,
            "visible frameless popup must not become the foreground window"
        );
        assert!(
            !activated.load(std::sync::atomic::Ordering::SeqCst),
            "showing and positioning a frameless hover window must not activate it"
        );
        drop(sender);
        crate::sync::reset_pumps();
    }

    #[test]
    fn resident_channel_can_close_a_keyed_window_without_a_host() {
        crate::sync::reset_pumps();
        let _ = crate::event::take_callback_closes();
        let mut app = App::resident("external host");
        let sender = app.channel(|ctx, key: String| ctx.close_window(key));
        sender.send("usage".into()).unwrap();
        drain_app_channels();
        assert_eq!(crate::event::take_callback_closes(), vec!["usage"]);
        assert!(crate::event::take_callback_closes().is_empty());
        crate::sync::reset_pumps();
    }

    #[test]
    fn resident_channel_requires_a_live_sender_and_accepts_clones() {
        crate::sync::reset_pumps();
        let mut app = App::resident("external host");
        assert!(!app.has_resident_entry());
        let sender = app.channel(|_: &mut EventCtx, _: ()| {});
        assert!(app.has_resident_entry());
        let clone = sender.clone();
        drop(sender);
        assert!(app.has_resident_entry());
        drop(clone);
        assert!(!app.has_resident_entry());
        crate::sync::reset_pumps();
    }

    /// 应用级回调（主题变化 / 周期定时器）在**零窗口**时也要跑得起来，且回调里的
    /// `ctx.open_window` 要能一路排到开窗队列里。
    ///
    /// 这是常驻模式下「后台事件 → 弹出界面」的唯一通路：没有窗口就没有宿主，没有宿主
    /// 就没人借 `EventCtx`，回调本来根本无从执行。
    #[test]
    fn app_level_callbacks_run_without_any_window() {
        let _ = crate::event::take_callback_windows();
        let seen = Rc::new(std::cell::Cell::new(None::<bool>));
        let flag = seen.clone();
        APP_SERVICES.with(|s| {
            *s.borrow_mut() = Some(AppServices {
                theme_src: ThemeHandle::new(Rc::new(Theme::default())),
                hotkey_ops: Rc::new(RefCell::new(Vec::new())),
                system_theme: Some(Box::new(move |ctx, dark| {
                    flag.set(Some(dark));
                    ctx.open_window(
                        Window::new("深色了", 300, 200).content(|| Element::col().fill()),
                    );
                })),
                intervals: Vec::new(),
            })
        });

        // 返回值（回调有没有请求重绘）由回调自己决定，这里不作要求；「被跑到」由下一行
        // 的 `seen` 断言。此前写作 `assert!(f(..) || true, ..)`，那是个**恒真**的断言——
        // 什么都没验，还让 `cargo clippy --all-targets` 直接编译失败
        // （`overly_complex_bool_expr` 是 deny 级）。
        let _ = dispatch_system_theme_changed(true);
        assert_eq!(seen.get(), Some(true), "应用级主题回调必须被调用");
        let (cfg, _host) =
            expect_create(take_callback_window(&|_| false).expect("回调里的开窗请求应已排队"));
        assert_eq!(cfg.title, "深色了");
    }

    /// 应用级回调**跑完要放回去**，否则只灵一次。
    ///
    /// 实现为了避开 `RefCell` 重入（回调里 `ctx.open_window` 会再借一次 `APP_SERVICES`）
    /// 是「摘出来 → 跑 → 放回」，漏掉最后一步的症状是"切了一次深色之后再也不跟随了"，
    /// 而那要用户切两次主题才发现。
    #[test]
    fn app_level_theme_callback_survives_repeated_dispatch() {
        let hits = Rc::new(std::cell::Cell::new(0u32));
        let c = hits.clone();
        APP_SERVICES.with(|s| {
            *s.borrow_mut() = Some(AppServices {
                theme_src: ThemeHandle::new(Rc::new(Theme::default())),
                hotkey_ops: Rc::new(RefCell::new(Vec::new())),
                system_theme: Some(Box::new(move |_ctx, _dark| c.set(c.get() + 1))),
                intervals: Vec::new(),
            })
        });
        dispatch_system_theme_changed(true);
        dispatch_system_theme_changed(false);
        dispatch_system_theme_changed(true);
        assert_eq!(hits.get(), 3, "回调必须每次都被跑到，不能只灵第一次");
    }

    /// 周期回调按下标分发，且同样要放回原位（定时器 id 与下标的对应关系不能被打乱）。
    #[test]
    fn app_level_intervals_dispatch_by_index_and_are_reusable() {
        let a = Rc::new(std::cell::Cell::new(0u32));
        let b = Rc::new(std::cell::Cell::new(0u32));
        let (ca, cb) = (a.clone(), b.clone());
        APP_SERVICES.with(|s| {
            *s.borrow_mut() = Some(AppServices {
                theme_src: ThemeHandle::new(Rc::new(Theme::default())),
                hotkey_ops: Rc::new(RefCell::new(Vec::new())),
                system_theme: None,
                intervals: vec![
                    (
                        Duration::from_millis(10),
                        Box::new(move |_| ca.set(ca.get() + 1)),
                    ),
                    (
                        Duration::from_millis(20),
                        Box::new(move |_| cb.set(cb.get() + 1)),
                    ),
                ],
            })
        });
        assert_eq!(
            app_interval_durations(),
            vec![Duration::from_millis(10), Duration::from_millis(20)],
            "平台按这张表 SetTimer，顺序即 id"
        );
        dispatch_app_interval(0);
        dispatch_app_interval(0);
        dispatch_app_interval(1);
        assert_eq!((a.get(), b.get()), (2, 1));
        // 越界（定时器 id 对不上任何回调）必须是静默无操作，不能 panic 也不能错位分发。
        dispatch_app_interval(9);
        assert_eq!((a.get(), b.get()), (2, 1));
    }

    /// 托盘 / 热键回调的开窗请求要能在**没有任何窗口**的情况下走到平台能消费的形状。
    ///
    /// 这是常驻模式（`App::run_resident`）的承重链路：那时不存在任何 `UiHost`，
    /// `ctx.open_window` 那条路（`take_new_windows`）根本不成立，请求只能由应用级
    /// 的工厂还原。工厂没装上的症状是"托盘菜单点了没反应"，无声无息。
    #[test]
    fn tray_callback_window_is_built_without_any_host() {
        let _ = crate::event::take_callback_windows(); // 隔离其他用例可能留下的残渣
        let mut app = App::new("main", 200, 200);
        let theme_src = app.theme_handle();
        APP_SERVICES.with(|f| {
            *f.borrow_mut() = Some(AppServices {
                theme_src,
                hotkey_ops: app.hotkey_ops.clone(),
                system_theme: None,
                intervals: Vec::new(),
            })
        });

        let actions = crate::testing::run_with_tray_ctx_fn(|ctx| {
            ctx.open_window(
                Window::new("设置", 420, 320)
                    .single("settings")
                    .content(|| Element::col().fill()),
            );
        });
        assert_eq!(actions, vec![crate::platform::TrayAction::OpenWindow]);

        let (cfg, _host) =
            expect_create(take_callback_window(&|_| false).expect("请求应能还原成窗口"));
        assert_eq!(cfg.title, "设置");
        assert_eq!((cfg.width, cfg.height), (420, 320));
        assert_eq!(cfg.single.as_deref(), Some("settings"));
        assert!(
            !cfg.resident,
            "常驻是应用的启动方式，不该传染给它开出来的窗口"
        );
    }

    /// 同一个单例键已经开着时只回报激活，内容闭包**不跑**——与窗口内 `ctx.open_window`
    /// 的语义一致。托盘菜单点两次「打开窗口」不该开出第二个。
    #[test]
    fn tray_callback_window_respects_single_key() {
        let _ = crate::event::take_callback_windows();
        let mut app = App::new("main", 200, 200);
        let theme_src = app.theme_handle();
        APP_SERVICES.with(|f| {
            *f.borrow_mut() = Some(AppServices {
                theme_src,
                hotkey_ops: app.hotkey_ops.clone(),
                system_theme: None,
                intervals: Vec::new(),
            })
        });

        let built = Rc::new(std::cell::Cell::new(false));
        let flag = built.clone();
        crate::testing::run_with_tray_ctx_fn(move |ctx| {
            let flag = flag.clone();
            ctx.open_window(
                Window::new("设置", 420, 320)
                    .single("settings")
                    .content(move || {
                        flag.set(true);
                        Element::col().fill()
                    }),
            );
        });

        match take_callback_window(&|key| key == "settings") {
            Some(NewWindow::Focus(key)) => assert_eq!(key, "settings"),
            Some(NewWindow::Create(..)) => panic!("已开着的单例键不该再建一个窗口"),
            None => panic!("请求不该被吞掉"),
        }
        assert!(!built.get(), "被判为激活时内容闭包不该被求值");
    }

    /// `ctx.open_window` 的请求要一路走到平台能消费的形状：配置照搬、内容还原成宿主。
    ///
    /// 建窗本身要真窗口才测得了（见提交说明里的外部 WM_CLOSE 冒烟），但**意图有没有
    /// 正确传出去**是纯逻辑，可以在这里钉住——这段链路跨了 core/app/platform 三层，
    /// 中间任何一环漏接，症状都是"点了没反应"。
    #[test]
    fn open_window_request_reaches_platform_as_config_and_host() {
        use crate::platform::AppHandler;
        let mut h = App::new("main", 200, 200)
            .content(
                Element::col()
                    .fill()
                    .child(Element::leaf().width(50).height(50)),
            )
            .into_handler_for_test();
        // 没人开窗时不该凭空冒出窗口。
        assert!(
            h.take_new_windows(&|_| false).is_empty(),
            "未请求时不应有待建窗口"
        );

        // 模拟控件回调里调 ctx.open_window。
        let root = h.tree.root.unwrap();
        let res = h.tree.run_detached(root, |ctx| {
            ctx.open_window(
                Window::new("设置", 420, 300)
                    .resizable(false)
                    .min_size(320, 240)
                    .max_size(640, 0)
                    .aspect_ratio(16, 9)
                    .content(|| Element::col().fill()),
            );
            ctx.open_window(Window::new("关于", 360, 200).content(|| Element::col().fill()));
        });
        h.apply_app_effects(res);

        let made: Vec<_> = h
            .take_new_windows(&|_| false)
            .into_iter()
            .map(expect_create)
            .collect();
        assert_eq!(made.len(), 2, "一次回调里连开两个窗都要送到");
        let (cfg_a, _) = &made[0];
        assert_eq!(cfg_a.title, "设置", "顺序须与调用顺序一致");
        assert_eq!((cfg_a.width, cfg_a.height), (420, 300));
        assert!(!cfg_a.resizable);
        assert_eq!((cfg_a.min_width, cfg_a.min_height), (320, 240));
        assert_eq!((cfg_a.max_width, cfg_a.max_height), (640, 0));
        assert_eq!(cfg_a.aspect_ratio, Some((16, 9)));
        // 应用级设施不得随子窗复制：托盘会变成两个图标、热键会重复注册。
        assert!(cfg_a.tray.is_none(), "子窗不得带托盘");
        assert!(cfg_a.hotkeys.is_empty(), "子窗不得带全局热键");
        assert_eq!(made[1].0.title, "关于");
        // 没设归属 / 模态的子窗是独立顶层窗口。
        assert!(!cfg_a.owned && !cfg_a.modal);

        // 取走即清空，下一轮不会重复建窗。
        assert!(
            h.take_new_windows(&|_| false).is_empty(),
            "请求应在取走时清空"
        );
    }

    /// 拖入文件的回调里 `ctx.open_window`（WindFM 拖入后弹"复制到"确认框）：开窗请求要和
    /// 指针 / 键盘路径一样送到平台。`on_drop_files` 曾手写消费分发结果，只接了 toast /
    /// dialog / close，开窗请求静默丢掉——日志里回调跑到了，窗口就是不出来。
    #[test]
    fn drop_files_callback_can_open_window() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let opened = Rc::new(std::cell::Cell::new(0));
        let o2 = opened.clone();
        let mut h = App::new("main", 200, 200)
            .content(Element::col().fill().on_drop_files(move |ctx, paths| {
                o2.set(paths.len());
                ctx.open_window(
                    Window::new("复制", 300, 120)
                        .modal(true)
                        .content(|| Element::col().fill()),
                );
            }))
            .into_handler_for_test();
        // 命中要有布局：先出一帧
        let mut pm = Pixmap::new(200, 200).unwrap();
        h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(200, 200));
        h.on_drop_files(
            Point::new(20, 20),
            vec![std::path::PathBuf::from("a.txt"), "b.txt".into()],
        );
        assert_eq!(opened.get(), 2, "回调应收到全部路径");
        let made: Vec<_> = h
            .take_new_windows(&|_| false)
            .into_iter()
            .map(expect_create)
            .collect();
        assert_eq!(made.len(), 1, "拖入回调里的开窗请求必须送到平台");
        assert_eq!(made[0].0.title, "复制");
    }

    /// `Window::modal` 隐含归属：平台据 `owned` 填 owner、据 `modal` 禁用 owner 的输入，
    /// 两位都要传到，少一位就是"对话框开出来了但主窗还能点"。
    #[test]
    fn modal_window_implies_owned_in_platform_config() {
        use crate::platform::AppHandler;
        let mut h = App::new("main", 200, 200)
            .content(Element::col().fill())
            .into_handler_for_test();
        let root = h.tree.root.unwrap();
        let res = h.tree.run_detached(root, |ctx| {
            ctx.open_window(
                Window::new("确认", 300, 120)
                    .modal(true)
                    .content(|| Element::col().fill()),
            );
            ctx.open_window(
                Window::new("查找", 300, 120)
                    .owned(true)
                    .content(|| Element::col().fill()),
            );
        });
        h.apply_app_effects(res);
        let made: Vec<_> = h
            .take_new_windows(&|_| false)
            .into_iter()
            .map(expect_create)
            .collect();
        assert!(made[0].0.owned && made[0].0.modal, "模态隐含归属");
        assert!(made[1].0.owned && !made[1].0.modal, "归属不隐含模态");
    }

    /// 单例窗口（`Window::single`）：平台报"已开着"时，请求变成 `Focus` 且**内容不构建**。
    ///
    /// 内容不构建是这条路径的关键——判定若晚于构建，每点一次都要白搭一整棵控件树，
    /// 闭包里的副作用（这里用计数器代表）也会跟着重复执行。
    #[test]
    fn single_window_already_open_becomes_focus_without_building_content() {
        use crate::platform::AppHandler;
        use std::cell::Cell;
        use std::rc::Rc;
        let mut h = App::new("main", 200, 200)
            .content(Element::col().fill())
            .into_handler_for_test();

        let builds = Rc::new(Cell::new(0u32));
        let b = builds.clone();
        let root = h.tree.root.unwrap();
        let res =
            h.tree.run_detached(root, move |ctx| {
                ctx.open_window(Window::new("设置", 200, 150).single("settings").content(
                    move || {
                        b.set(b.get() + 1);
                        Element::col().fill()
                    },
                ))
            });
        h.apply_app_effects(res);

        // 平台报"settings 已经开着"。
        let made = h.take_new_windows(&|key| key == "settings");
        assert_eq!(made.len(), 1, "请求仍要送到平台——它得知道去激活哪个窗口");
        match &made[0] {
            NewWindow::Focus(key) => assert_eq!(key, "settings"),
            NewWindow::Create(..) => panic!("已有同键窗口时不该再建一个"),
        }
        assert_eq!(builds.get(), 0, "内容闭包不该被运行——单例判定必须早于构建");
    }

    /// 同一次分发里连开两个同键窗口：第一个建、第二个只激活。
    ///
    /// 只信平台的 `is_open` 会在这里失手——第一个窗口尚未建出来，登记表里还没有它，
    /// 于是一次回调开出两个"单例"窗口。
    #[test]
    fn two_same_key_requests_in_one_batch_create_only_one() {
        use crate::platform::AppHandler;
        let mut h = App::new("main", 200, 200)
            .content(Element::col().fill())
            .into_handler_for_test();

        let root = h.tree.root.unwrap();
        let res = h.tree.run_detached(root, |ctx| {
            for _ in 0..3 {
                ctx.open_window(
                    Window::new("设置", 200, 150)
                        .single("settings")
                        .content(|| Element::col().fill()),
                );
            }
        });
        h.apply_app_effects(res);

        let made = h.take_new_windows(&|_| false);
        assert_eq!(made.len(), 3, "三个请求都要送到，只是意图不同");
        assert!(matches!(made[0], NewWindow::Create(..)), "第一个该建窗");
        assert!(
            matches!(made[1], NewWindow::Focus(_)) && matches!(made[2], NewWindow::Focus(_)),
            "同批后续同键请求只该激活，不该再建"
        );
    }

    /// 无键窗口永不去重：点几次开几个，同批也是。
    #[test]
    fn keyless_windows_are_never_deduped() {
        use crate::platform::AppHandler;
        let mut h = App::new("main", 200, 200)
            .content(Element::col().fill())
            .into_handler_for_test();

        let root = h.tree.root.unwrap();
        let res = h.tree.run_detached(root, |ctx| {
            for _ in 0..3 {
                ctx.open_window(Window::new("便签", 200, 150).content(|| Element::col().fill()));
            }
        });
        h.apply_app_effects(res);

        let made = h.take_new_windows(&|_| true); // 即便平台对任何键都说"开着"
        assert_eq!(made.len(), 3);
        assert!(
            made.iter().all(|w| matches!(w, NewWindow::Create(..))),
            "没设 single 的窗口不参与去重"
        );
    }

    /// 不同单例键互不干扰：「设置」开着不该把「关于」也挡下。
    #[test]
    fn different_single_keys_do_not_block_each_other() {
        use crate::platform::AppHandler;
        let mut h = App::new("main", 200, 200)
            .content(Element::col().fill())
            .into_handler_for_test();

        let root = h.tree.root.unwrap();
        let res = h.tree.run_detached(root, |ctx| {
            ctx.open_window(
                Window::new("关于", 200, 150)
                    .single("about")
                    .content(|| Element::col().fill()),
            )
        });
        h.apply_app_effects(res);

        let made = h.take_new_windows(&|key| key == "settings");
        assert_eq!(made.len(), 1);
        assert!(
            matches!(made[0], NewWindow::Create(..)),
            "只有 settings 开着，about 该照常建出来"
        );
    }

    /// 主窗的单例键要真的进 `WindowConfig` —— 平台层就是拿它登记进活动窗口表的
    /// （win32 `register_window` / macOS 同名函数，两边都读 `cfg.single`）。
    ///
    /// 漏传的症状不是崩溃：子窗此后 `open_window(single(同键))` 找不到主窗，于是**再建
    /// 一个主窗**，两棵树抢同一批 `Signal`，而这一路没有任何报错。
    #[test]
    fn single_window_key_reaches_the_window_config() {
        assert_eq!(
            App::new("main", 200, 200).cfg.single,
            None,
            "默认不登记：单窗应用没有「第二个自己」可谈"
        );
        assert_eq!(
            App::new("main", 200, 200).single_window("main").cfg.single,
            Some("main".to_string())
        );
    }

    /// 子窗自己的关闭拦截器与定时器要真的挂到子窗宿主上。
    ///
    /// 这两样刻意**不**从主窗继承（主窗那份绑的是主窗的回调），所以只能由 `Window` 带过来；
    /// 中间漏接的症状是"设了回调没反应"，编译期抓不到。
    #[test]
    fn child_window_carries_its_own_close_handler_and_intervals() {
        use crate::platform::AppHandler;
        use std::time::Duration;
        let mut h = App::new("main", 200, 200)
            .content(Element::col().fill())
            .into_handler_for_test();

        let allow = crate::signal::signal(false);
        let ticks = crate::signal::signal(0i32);
        let root = h.tree.root.unwrap();
        let res = h.tree.run_detached(root, |ctx| {
            ctx.open_window(
                Window::new("子窗", 200, 150)
                    .on_close_request(move |_| allow.get())
                    .on_interval(Duration::from_millis(250), move |_| {
                        ticks.set(ticks.get() + 1)
                    })
                    .content(|| Element::col().fill()),
            )
        });
        h.apply_app_effects(res);

        let mut made: Vec<_> = h
            .take_new_windows(&|_| false)
            .into_iter()
            .map(expect_create)
            .collect();
        assert_eq!(made.len(), 1);
        let (_, child) = &mut made[0];

        // 定时器：平台按这个列表 SetTimer，故必须原样送到。
        assert_eq!(
            child.intervals(),
            vec![Duration::from_millis(250)],
            "子窗的 on_interval 应挂到子窗宿主上"
        );
        // 触发第 0 个定时器，回调应真的跑。
        assert!(child.on_interval_fired(0), "定时器回调应执行并请求重绘");
        assert_eq!(ticks.get(), 1);

        // 关闭拦截器：拦下时不放行。
        assert!(!child.on_close_request(), "拦截器返回 false 时不该放行关闭");
        allow.set(true);
        assert!(child.on_close_request(), "拦截器返回 true 时应放行");

        // 主窗不受子窗那份影响（各是各的）。
        assert!(h.on_close_request(), "主窗未设拦截器，应默认放行");
        assert!(h.intervals().is_empty(), "主窗没注册定时器");
    }

    /// 子窗自己的激活态回调要真的挂到子窗宿主上，且不与主窗那份串。
    ///
    /// 漏接的症状是「设了回调没反应」，编译期抓不到；设置窗被关掉重建成子窗后，
    /// 「回到窗口就刷新」全靠这一条。
    #[test]
    fn child_window_carries_its_own_activate_handler() {
        use crate::platform::AppHandler;
        let main_hits = crate::signal::signal(0u32);
        let child_hits = crate::signal::signal(None::<bool>);
        let mut h = App::new("main", 200, 200)
            .on_window_activated(move |_c, _a| main_hits.update(|n| *n += 1))
            .content(Element::col().fill())
            .into_handler_for_test();
        let root = h.tree.root.unwrap();
        let res = h.tree.run_detached(root, |ctx| {
            ctx.open_window(
                Window::new("子窗", 200, 150)
                    .on_window_activated(move |_c, active| child_hits.set(Some(active)))
                    .content(|| Element::col().fill()),
            )
        });
        h.apply_app_effects(res);
        let mut made: Vec<_> = h
            .take_new_windows(&|_| false)
            .into_iter()
            .map(expect_create)
            .collect();
        let (_, child) = &mut made[0];

        child.on_window_activated(false);
        assert_eq!(
            child_hits.get(),
            Some(false),
            "子窗的激活态回调应在子窗宿主上触发"
        );
        assert_eq!(main_hits.get(), 0, "不能触发主窗那份");
        child.on_window_activated(true);
        assert_eq!(child_hits.get(), Some(true));
        h.on_window_activated(false);
        assert_eq!(main_hits.get(), 1, "主窗的回调仍归主窗");
        assert_eq!(child_hits.get(), Some(true), "也不影响子窗");
    }

    /// 子窗内容构建期创建的信号，随窗口关闭整批回收。
    ///
    /// 没有这条，反复开关设置窗会让那些信号在全局 arena 里一直累积——单窗口时代无所谓
    /// （内容活到进程结束），多窗口下才成为真的泄漏。
    #[test]
    fn child_window_signals_are_reclaimed_on_close() {
        use crate::platform::AppHandler;
        let mut h = App::new("main", 200, 200)
            .content(Element::col().fill())
            .into_handler_for_test();
        let before = crate::signal::stats().live;

        let root = h.tree.root.unwrap();
        let res = h.tree.run_detached(root, |ctx| {
            ctx.open_window(Window::new("子窗", 200, 150).content(|| {
                // 典型写法：子窗自己的局部状态，在内容构建期创建。
                let a = crate::signal::signal(0i32);
                let b = crate::signal::signal(String::new());
                Element::col()
                    .fill()
                    .child(Element::label_signal(b))
                    .child(Element::label(format!("{}", a.get())))
            }))
        });
        h.apply_app_effects(res);

        let made = h.take_new_windows(&|_| false);
        assert_eq!(made.len(), 1);
        let during = crate::signal::stats().live;
        assert!(
            during >= before + 2,
            "子窗内容里创建的信号应当存在（before={before} during={during}）"
        );

        // 关掉子窗 = 丢掉它的宿主。
        drop(made);
        let after = crate::signal::stats().live;
        assert_eq!(
            after, before,
            "子窗关闭后其构建期信号应整批回收（before={before} after={after}）"
        );
    }

    /// 子窗与主窗共享同一个 `ThemeHandle`：换肤时所有窗口一起变，而不是各自定格。
    #[test]
    fn child_window_shares_theme_handle() {
        use crate::platform::AppHandler;
        let mut app = App::new("main", 200, 200);
        let theme = app.theme_handle();
        let mut h = app.content(Element::col().fill()).into_handler_for_test();
        let root = h.tree.root.unwrap();
        let res = h.tree.run_detached(root, |ctx| {
            ctx.open_window(Window::new("子窗", 200, 150).content(|| Element::col().fill()))
        });
        h.apply_app_effects(res);
        let made = h.take_new_windows(&|_| false);
        assert_eq!(made.len(), 1);

        // 换肤后，子窗宿主下一帧读到的必须是新主题。用底色区分两套主题
        // （强调色在明暗两套里是同一个值，区分不出来）。
        let before = theme.current().palette.bg;
        theme.set(Theme::dark());
        let after = theme.current().palette.bg;
        assert_ne!(before, after, "前置条件：两套主题的底色不同");
        // 子窗宿主持的是句柄而非快照，故 current() 与主窗一致。
        assert_eq!(
            h.theme_src.current().palette.bg,
            after,
            "子窗与主窗必须看到同一个主题源"
        );
    }

    #[test]
    fn animation_request_does_not_leak_between_hosts() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        // A：不确定进度条，每帧都请求下一帧。
        let mut a = App::new("a", 100, 40)
            .content(
                Element::col()
                    .fill()
                    .child(Element::progress_indeterminate().width_match()),
            )
            .into_handler_for_test();
        // B：纯静态内容，永不请求动画。
        let mut b = App::new("b", 100, 40)
            .content(
                Element::col()
                    .fill()
                    .child(Element::leaf().width(40).height(20)),
            )
            .into_handler_for_test();
        a.set_scale(1.0);
        b.set_scale(1.0);
        let mut pm = Pixmap::new(100, 40).unwrap();
        a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(100, 40));
        assert!(a.wants_animation(), "不确定进度条应请求续帧");
        // B 出一帧：其帧首的 reset_request 会清掉 A 留在全局位上的请求。
        b.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(100, 40));
        assert!(!b.wants_animation(), "静态内容不应请求续帧");
        assert!(a.wants_animation(), "A 的续帧请求不得被 B 的帧清掉");
    }

    /// 局部帧只更新脏区那几行，**绝不碰框外像素**——平台正是靠这一点把 R/B 交换与
    /// 上传收窄到那几行（`AppHandler::last_frame_damage`）。若这里整窗拷贝回来，
    /// 平台的窄上传就会把没交换过的行当成交换过的送上屏，颜色红蓝颠倒。
    #[test]
    fn partial_frame_leaves_pixels_outside_damage_untouched() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let (w, h) = (120, 200);
        let mut a = App::new("a", w, h)
            .content(
                Element::col()
                    .fill()
                    .child(Element::progress_indeterminate().width_match().height(8)),
            )
            .into_handler_for_test();
        a.set_scale(1.0);
        let mut pm = Pixmap::new(w as u32, h as u32).unwrap();
        a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(w, h));

        // 在远离进度条的底部埋一个标记色。
        let mark = [0xFFu8, 0x00, 0xFF, 0xFF];
        let off = ((h - 4) * w + 8) as usize * 4;
        pm.data_mut()[off..off + 4].copy_from_slice(&mark);

        a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(w, h));
        assert!(!a.damage.last_frame_full, "第二帧应走局部路径");
        assert_eq!(
            &pm.data()[off..off + 4],
            &mark,
            "脏区之外的像素不该被局部帧覆盖"
        );
        let dmg = a.last_frame_damage().expect("局部帧应报告更新范围");
        assert!(
            dmg.bottom() < h - 4,
            "进度条的脏区不应延伸到底部标记处：{dmg:?}"
        );
    }

    /// 按住拖取色器面板（只有 `Move`）走的是局部帧，且画出来与整窗重画逐像素一致。
    ///
    /// 拖动通道只并上面板与触发器两层祖先做失效（`color_picker::drag_dirty`）：面板浮在
    /// 浮层上、HEX 框与触发器色块都在拖动控件之外，漏盖一处就是"拖着不放它不动"，
    /// 局部帧画坏浮层就是残影——两者都只有和整窗重画逐像素比才看得出来。窗口取得够大：
    /// 脏区超过半窗时宿主本就退整窗（`decide_repaint`），小窗口测不到局部路径。
    #[test]
    fn color_picker_drag_frame_is_partial_and_matches_full_redraw() {
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let (w, h) = (800, 600);
        let value = crate::signal::signal(Color::hex(0x336699));
        let mut a = App::new("a", w, h)
            .content(
                Element::col()
                    .fill()
                    .padding(8)
                    .child(Element::color_picker_opts(
                        value,
                        crate::ui::ColorPickerOpts::default().open(crate::signal::signal(true)),
                    )),
            )
            .into_handler_for_test();
        a.set_scale(1.0);
        let mut pm = Pixmap::new(w as u32, h as u32).unwrap();
        a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(w, h));

        let root = a.tree.root.unwrap();
        let trigger = a.tree.get(root).unwrap().children[0];
        let panel = a.tree.get(trigger).unwrap().children[0];
        let sv = a.tree.get(panel).unwrap().children[0];
        let b = a.tree.abs_bounds(sv);
        let at = |x, y| Point::new(x, y);
        a.on_pointer(PointerEvent::single(
            PointerKind::Down,
            at(b.x + 2, b.y + 2),
            MouseButton::Left,
        ));
        a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(w, h));
        let before = value.get();
        a.on_pointer(PointerEvent::single(
            PointerKind::Move,
            at(b.right() - 3, b.bottom() - 3),
            MouseButton::Left,
        ));
        a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(w, h));
        assert_ne!(value.get(), before, "前置：Move 改了颜色");
        assert!(!a.damage.last_frame_full, "拖动帧应走局部路径，而不是整窗");

        let mut full = Pixmap::new(w as u32, h as u32).unwrap();
        a.damage.needs_full = true;
        a.render(&mut PixmapTarget { pixmap: &mut full }, Size::new(w, h));
        assert!(
            pm.data() == full.data(),
            "局部拖动帧与整窗重画不一致（漏盖或残影）"
        );

        // 方向键走同一条提交路径（焦点在 SV 方块上，按下时拿到的），失效也得同样盖住。
        a.on_pointer(PointerEvent::single(
            PointerKind::Up,
            at(b.x + 2, b.y + 2),
            MouseButton::Left,
        ));
        a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(w, h));
        let before = value.get();
        a.on_key(crate::app::test_support::key_ev()(crate::event::Key::Up));
        a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(w, h));
        assert_ne!(value.get(), before, "前置：方向键改了颜色");
        assert!(!a.damage.last_frame_full, "方向键帧应走局部路径");
        a.damage.needs_full = true;
        a.render(&mut PixmapTarget { pixmap: &mut full }, Size::new(w, h));
        assert!(pm.data() == full.data(), "局部方向键帧与整窗重画不一致");
    }

    /// 窗口激活态：失活后聚焦的输入框不再请求续帧（后台窗口不该按刷新率出帧），
    /// 重新激活后恢复。多窗口下各宿主各记各的，不能靠线程全局位。
    #[test]
    fn inactive_window_stops_asking_for_frames() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let text = crate::signal::signal(String::from("abc"));
        let mut a = App::new("a", 120, 60)
            .content(
                Element::col()
                    .fill()
                    .child(Element::text_input(text, "").width_match().autofocus()),
            )
            .into_handler_for_test();
        a.set_scale(1.0);
        let mut pm = Pixmap::new(120, 60).unwrap();
        macro_rules! frame {
            () => {
                a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(120, 60))
            };
        }
        frame!();
        assert!(a.wants_animation(), "激活窗口里的光标应请求续帧");

        assert!(a.on_window_activated(false), "激活态变化应要求重绘");
        assert!(!a.on_window_activated(false), "同值重复通知不应再要求重绘");
        frame!();
        assert!(!a.wants_animation(), "失活后不应再请求续帧");

        assert!(a.on_window_activated(true));
        frame!();
        assert!(a.wants_animation(), "重新激活应恢复续帧");
    }

    /// 帧截止：闪烁光标只需要"半周期之后"的那一帧，不该被按刷新率唤醒。
    ///
    /// 这是把方波光标的续帧开销压到接近静态的关键。判据故意宽松（只验数量级），
    /// 精确的曲线对拍在 `ui::caret` 那边；这里验的是"控件报的截止确实传到了宿主"。
    #[test]
    fn blinking_caret_reports_a_far_frame_deadline() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use crate::ui::caret::{BLINK_HALF_MS, TYPING_PAUSE_MS};
        use tiny_skia::Pixmap;
        crate::ui::caret::set_animated(true);
        crate::ui::caret::set_window_active(true);
        crate::ui::caret::set_blink_period_ms(Some(BLINK_HALF_MS as u32));

        let text = crate::signal::signal(String::from("abc"));
        let mut a = App::new("a", 120, 60)
            .content(
                Element::col()
                    .fill()
                    .child(Element::text_input(text, "").width_match().autofocus()),
            )
            .into_handler_for_test();
        a.set_scale(1.0);
        let mut pm = Pixmap::new(120, 60).unwrap();
        a.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(120, 60));
        assert!(a.wants_animation(), "闪烁光标应请求续帧");
        let d = a.next_frame_delay_ms();
        // 刚出现的光标处在"打字暂停"里：先睡到暂停结束，再睡满一个亮半周期。
        let ceiling = (TYPING_PAUSE_MS + BLINK_HALF_MS + 1) as u32;
        assert!(
            (100..=ceiling).contains(&d),
            "闪烁光标不该要求按刷新率出帧（应在 100..={ceiling}ms），实报 {d}ms"
        );

        // 连续动画（不确定进度条）必须报 0：它每帧都在变，推迟唤醒就是掉帧。
        let mut b = App::new("b", 120, 60)
            .content(
                Element::col()
                    .fill()
                    .child(Element::progress_indeterminate().width_match().height(8)),
            )
            .into_handler_for_test();
        b.set_scale(1.0);
        b.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(120, 60));
        assert!(b.wants_animation());
        assert_eq!(b.next_frame_delay_ms(), 0, "连续动画应要求下一帧就出");

        // 同窗口里两者并存 → 取较早的那个（0）。一个控件不能把整窗睡过去。
        let text2 = crate::signal::signal(String::from("abc"));
        let mut c = App::new("c", 120, 90)
            .content(
                Element::col()
                    .fill()
                    .child(Element::text_input(text2, "").width_match().autofocus())
                    .child(Element::progress_indeterminate().width_match().height(8)),
            )
            .into_handler_for_test();
        c.set_scale(1.0);
        let mut pm2 = Pixmap::new(120, 90).unwrap();
        c.render(&mut PixmapTarget { pixmap: &mut pm2 }, Size::new(120, 90));
        assert_eq!(
            c.next_frame_delay_ms(),
            0,
            "有连续动画在场时整窗必须回到满帧配速"
        );

        // 各宿主各记各的：`anim` 的截止是线程全局量，帧首会被清掉——与 `wants_anim`
        // 同一个坑（见 `UiHost::wants_anim`），漏收就是"别的窗口把我的截止改了"。
        assert!(
            a.next_frame_delay_ms() >= 100,
            "A 的截止不得被 B/C 的帧清成 0"
        );
    }

    /// 回归（多窗口地基）：对话框栈必须归各自的树所有。
    ///
    /// 曾是线程全局栈，按 `Element::dialog` 的构造顺序累积。两个窗口下后构建的那个占住
    /// 栈顶，于是在 B 窗口按 ESC / 点关闭，关掉的是 A 窗口的对话框。
    #[test]
    fn close_request_only_touches_this_windows_dialog() {
        use crate::platform::AppHandler;
        let show_b = crate::signal::signal(true);
        let show_a = crate::signal::signal(true);
        // 刻意先建 B、后建 A：全局栈下栈顶将是 A 的对话框。
        let mut b = App::new("b", 100, 100)
            .content(Element::stack().fill().child(Element::dialog(
                show_b,
                Element::leaf().width(20).height(20),
            )))
            .into_handler_for_test();
        let a = App::new("a", 100, 100)
            .content(Element::stack().fill().child(Element::dialog(
                show_a,
                Element::leaf().width(20).height(20),
            )))
            .into_handler_for_test();
        assert!(!b.on_close_request(), "有对话框时关闭请求应被拦下，不关窗");
        assert!(!show_b.get(), "应关掉 B 自己的对话框");
        assert!(show_a.get(), "A 窗口的对话框不得被 B 的关闭请求波及");
        drop(a); // 持到断言之后：树活着，其上的信号才活着
    }

    /// 嵌套对话框：ESC 先关最内层的那个。
    ///
    /// 依赖 `build` 的先序遍历（父先 insert、再递归子），故栈顶恒为最内层。此前按
    /// `Element::dialog` 的构造顺序登记，而内层作为外层的参数**先**求值，栈序正好是反的。
    #[test]
    fn close_request_closes_innermost_dialog_first() {
        use crate::platform::AppHandler;
        let outer = crate::signal::signal(true);
        let inner = crate::signal::signal(true);
        let mut h = App::new("t", 100, 100)
            .content(
                Element::stack().fill().child(Element::dialog(
                    outer,
                    Element::col()
                        .width(60)
                        .height(60)
                        .child(Element::dialog(inner, Element::leaf().width(20).height(20))),
                )),
            )
            .into_handler_for_test();
        assert!(!h.on_close_request());
        assert!(!inner.get(), "第一次关闭请求应关掉最内层对话框");
        assert!(outer.get(), "外层对话框应还开着");
        assert!(!h.on_close_request());
        assert!(!outer.get(), "第二次才轮到外层");
    }

    #[test]
    fn modal_open_clears_stale_hover() {
        // 回归：点可点击行弹出模态后，光标静止，旧 hover 节点被新遮罩遮住须收到 Leave，
        // 否则其 hover 高亮残留（结构变化触发 resync_hover_after_relayout 修正）。
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::geometry::Point;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let show = crate::signal::signal(false);
        let s2 = show;
        let ui = Element::stack()
            .fill()
            .child(
                Element::row()
                    .clickable()
                    .on_click(move |_| s2.set(true))
                    .width_match()
                    .height(60),
            )
            .child(Element::dialog(show, Element::leaf().width(40).height(40)));
        let app = App::new("t", 100, 100).content(ui);
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(100, 100).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(100, 100));
        // 悬停到可点击行。
        handler.on_pointer(PointerEvent::single(
            PointerKind::Move,
            Point::new(30, 30),
            MouseButton::Left,
        ));
        let row_hover = handler.hover;
        assert!(row_hover.is_some(), "应 hover 到可点击行");
        // 点击打开模态（光标不再移动）。
        handler.on_pointer(PointerEvent::single(
            PointerKind::Down,
            Point::new(30, 30),
            MouseButton::Left,
        ));
        handler.on_pointer(PointerEvent::single(
            PointerKind::Up,
            Point::new(30, 30),
            MouseButton::Left,
        ));
        assert!(show.get(), "点击应打开模态");
        // 渲染：结构变化 → resync_hover 在原位置重新命中，旧 hover（被遮罩盖住）应被替换。
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(100, 100));
        assert_ne!(
            handler.hover, row_hover,
            "模态弹出后旧 hover 应被清掉，避免高亮残留"
        );
    }

    #[test]
    fn nested_modal_over_cell_clears_hover() {
        // 镜像 settings：单元格在 scroll 在对话框A（已开）内，点单元格开对话框B（在其上）。
        // 验证 B 弹出后该单元格（被 B 遮住）的 hover 被清。
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::geometry::Point;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let show_a = crate::signal::signal(true);
        let show_b = crate::signal::signal(false);
        let sb = show_b;
        let cell = Element::stack()
            .clickable()
            .on_click(move |_| sb.set(true))
            .width(100)
            .height(40);
        let dialog_a =
            Element::dialog(show_a, Element::scroll().width(200).height(200).child(cell));
        let dialog_b = Element::dialog(show_b, Element::leaf().width(80).height(60));
        let ui = Element::stack()
            .fill()
            .child(Element::col().fill())
            .child(dialog_a)
            .child(dialog_b);
        let app = App::new("t", 300, 300).content(ui);
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(300, 300).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 300));
        // 对话框A居中(scroll 200x200@(50,50))，cell 在 scroll 顶部(50,50,100,40)→中心(100,70)。
        handler.on_pointer(PointerEvent::single(
            PointerKind::Move,
            Point::new(100, 70),
            MouseButton::Left,
        ));
        let cell_hover = handler.hover;
        assert!(
            cell_hover.is_some(),
            "应 hover 到单元格，实得 {cell_hover:?}"
        );
        handler.on_pointer(PointerEvent::single(
            PointerKind::Down,
            Point::new(100, 70),
            MouseButton::Left,
        ));
        handler.on_pointer(PointerEvent::single(
            PointerKind::Up,
            Point::new(100, 70),
            MouseButton::Left,
        ));
        assert!(show_b.get(), "点单元格应打开对话框B");
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 300));
        assert_ne!(
            handler.hover, cell_hover,
            "对话框B弹出后，被遮住的单元格 hover 应被清掉"
        );
    }

    #[test]
    fn window_opened_from_on_update_reaches_the_host() {
        // 回归：`on_update`（响应式相位）不经 DispatchResult，此前只把 toast 与 focus
        // 上交，其余副作用整个丢弃。于是在 on_update 里 `ctx.open_window` **什么都不
        // 发生、也没有任何报错**——而"把命令排进队列、下一帧由某个控件的 on_update
        // 兑现"是很自然的写法，那条命令十有八九要开个对话框。
        use crate::core::Widget;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use std::cell::Cell as StdCell;
        use std::rc::Rc;
        use tiny_skia::Pixmap;

        struct OpenOnce(Rc<StdCell<bool>>);
        impl Widget for OpenOnce {
            fn on_update(&mut self, ctx: &mut crate::core::EventCtx) {
                if self.0.get() {
                    return;
                }
                self.0.set(true);
                ctx.open_window(
                    Window::new("from-update", 100, 80)
                        .content(|| Element::leaf().width(10).height(10)),
                );
            }
        }

        let fired = Rc::new(StdCell::new(false));
        let ui = Element::stack().fill().child(
            Element::leaf()
                .width(20)
                .height(20)
                .widget(OpenOnce(fired.clone()))
                .reactive(),
        );
        let app = App::new("t", 40, 40).content(ui);
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(40, 40).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(40, 40));

        assert!(fired.get(), "on_update 应当被调到");
        assert_eq!(
            handler.take_new_windows(&|_| false).len(),
            1,
            "on_update 里请求的窗口必须交到宿主手上"
        );
    }

    #[test]
    fn dialog_deferred_from_on_update_reaches_the_host() {
        // 同上一条，`ctx.defer_blocking`：应用把「弹系统右键菜单」排到下一帧由 on_update
        // 兑现，菜单曾永远不出来。平台在绘制后调 `take_dialog_request`，这里走同一个出口。
        use crate::core::Widget;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use std::cell::Cell as StdCell;
        use std::rc::Rc;
        use tiny_skia::Pixmap;

        struct DeferOnce(Rc<StdCell<bool>>, Rc<StdCell<bool>>);
        impl Widget for DeferOnce {
            fn on_update(&mut self, ctx: &mut crate::core::EventCtx) {
                if self.0.get() {
                    return;
                }
                self.0.set(true);
                let ran = self.1.clone();
                ctx.defer_blocking(move || ran.set(true));
            }
        }

        let fired = Rc::new(StdCell::new(false));
        let ran = Rc::new(StdCell::new(false));
        let ui = Element::stack().fill().child(
            Element::leaf()
                .width(20)
                .height(20)
                .widget(DeferOnce(fired.clone(), ran.clone()))
                .reactive(),
        );
        let app = App::new("t", 40, 40).content(ui);
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(40, 40).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(40, 40));

        assert!(fired.get(), "on_update 应当被调到");
        let req = handler
            .take_dialog_request()
            .expect("on_update 里的 defer_blocking 必须交到宿主手上");
        req.run();
        assert!(ran.get(), "取到的正是那个闭包");
    }

    #[test]
    fn hiding_node_resets_its_interaction_state() {
        // 回归：控件在按下/悬停态被隐藏（如关闭其所在对话框）时，框架应调 reset_interaction
        // 重置其交互态，避免下次显示瞬间闪出旧的按下/悬停态。
        use crate::core::Widget;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use std::cell::Cell as StdCell;
        use std::rc::Rc;
        use tiny_skia::Pixmap;
        struct ResetProbe(Rc<StdCell<u32>>);
        impl Widget for ResetProbe {
            fn reset_interaction(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let hits = Rc::new(StdCell::new(0u32));
        let show = crate::signal::signal(true);
        let probe = hits.clone();
        // 关键：探针**嵌在对话框内部**（自身无 vis_cond），对话框隐藏时探针的局部
        // effective_visible 不变——只有祖先链累积可见性才能检测到它被隐藏。
        let ui = Element::stack().fill().child(Element::dialog(
            show,
            Element::leaf()
                .width(20)
                .height(20)
                .widget(ResetProbe(probe)),
        ));
        let app = App::new("t", 40, 40).content(ui);
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(40, 40).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(40, 40));
        // 隐藏：模拟交互后置 needs_relayout（正常由事件置位），渲染触发结构变化处理。
        show.set(false);
        handler.damage.needs_relayout = true;
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(40, 40));
        assert!(
            hits.get() >= 1,
            "节点隐藏时应调用 reset_interaction 重置交互态"
        );
    }

    #[test]
    fn theme_handle_hot_swaps_into_host() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let mut app = App::new("t", 60, 60).theme(crate::theme::Theme::default());
        let handle = app.theme_handle();
        app = app.content(Element::col());
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(60, 60).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(60, 60));
        let lum = |c: Color| c.r as u32 + c.g as u32 + c.b as u32;
        assert!(lum(handler.theme.palette.bg) > 500, "初始亮色背景");
        // 句柄热切换为暗色 → 下一帧 render 后 host 主题快照应转暗。
        handle.set(crate::theme::Theme::dark());
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(60, 60));
        assert!(
            lum(handler.theme.palette.bg) < 300,
            "热切换后 host 应共享句柄的暗色主题"
        );
        // 清屏色（局部重绘子缓冲的填底色）也应随主题转暗——
        // 否则暗色主题下局部重绘区域会闪出亮色底。
        assert!(
            lum(handler.bg) < 300,
            "未经 App::bg 显式固定时，清屏色应随主题热切换"
        );
    }

    /// 主题默认字族运行期更换：没设字族的文字下一帧换字体重排，显式设过的不动。
    /// 走真实宿主 + 真实 DirectWrite，字体是 Windows 自带的两款。
    #[cfg(windows)]
    #[test]
    fn theme_font_family_reflows_unstyled_text() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let theme = crate::theme::Theme {
            font_family: Some("Segoe UI".into()),
            ..Default::default()
        };
        let mut app = App::new("t", 400, 80).theme(theme);
        let handle = app.theme_handle();
        app = app.content(
            Element::row()
                .child(Element::label("iiiiiiiiii"))
                .child(Element::label("iiiiiiiiii").font_family("Segoe UI")),
        );
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(400, 80).unwrap();
        let mut frame = |h: &mut UiHost| {
            h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(400, 80));
        };
        let widths = |h: &UiHost| {
            // 根 → row → 两个 label。
            let mut id = h.tree.root.expect("已构建");
            while h.tree.get(id).unwrap().children.len() == 1 {
                id = h.tree.get(id).unwrap().children[0];
            }
            let kids = h.tree.get(id).unwrap().children.clone();
            (h.tree.abs_bounds(kids[0]).w, h.tree.abs_bounds(kids[1]).w)
        };
        frame(&mut handler);
        let (plain0, fixed0) = widths(&handler);
        assert_eq!(plain0, fixed0, "前提：默认字族与显式字族同款时同宽");
        handle.update(|t| t.font_family = Some("Consolas".into()));
        frame(&mut handler);
        let (plain1, fixed1) = widths(&handler);
        assert!(
            plain1 > plain0,
            "没设字族的文字应换成等宽字体、变宽：{plain0} → {plain1}"
        );
        assert_eq!(fixed1, fixed0, "显式设过字族的不受默认字族影响");
    }

    #[test]
    fn explicit_bg_stays_fixed_across_theme_switch() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let fixed = Color::hex(0x102030);
        let mut app = App::new("t", 60, 60).bg(fixed);
        let handle = app.theme_handle();
        app = app.content(Element::col());
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(60, 60).unwrap();
        handle.set(crate::theme::Theme::dark());
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(60, 60));
        assert_eq!(handler.bg, fixed, "App::bg 显式指定的清屏色不随主题变化");
    }

    #[test]
    fn explicit_bg_survives_later_theme_call() {
        // `.bg(c).theme(t)` 与 `.theme(t).bg(c)` 必须同义：显式底色不被 theme() 覆盖。
        let fixed = Color::hex(0x102030);
        let a = App::new("t", 60, 60)
            .bg(fixed)
            .theme(crate::theme::Theme::dark());
        assert_eq!(a.cfg.bg, fixed, "后调 theme() 不应覆盖显式 bg");
        let b = App::new("t", 60, 60)
            .theme(crate::theme::Theme::dark())
            .bg(fixed);
        assert_eq!(b.cfg.bg, fixed);
    }

    #[test]
    fn theme_update_mutates_in_place() {
        let mut app = App::new("t", 60, 60);
        let handle = app.theme_handle();
        handle.update(|t| t.palette.accent = Color::hex(0x123456));
        assert_eq!(
            handle.current().palette.accent,
            Color::hex(0x123456),
            "update 应就地修改当前主题"
        );
    }

    #[test]
    fn hotkey_handle_queues_and_host_drains_ops() {
        use crate::event::{Hotkey, HotkeyOp};
        use crate::platform::AppHandler;
        let mut app = App::new("t", 60, 60);
        let hk = app.hotkey_handle(Hotkey::new(Key::Char('D')).ctrl().alt(), |_| {});
        let hk2 = hk.clone();
        hk.set(Hotkey::new(Key::Char('J')).ctrl());
        hk2.set_enabled(false);
        let mut handler = app.content(Element::col()).into_handler_for_test();
        let ops = handler.take_hotkey_ops();
        assert_eq!(
            ops,
            vec![
                (0, HotkeyOp::Rebind(Hotkey::new(Key::Char('J')).ctrl())),
                (0, HotkeyOp::SetEnabled(false)),
            ],
            "句柄操作应按序入列且携带正确的槽位 id"
        );
        assert!(handler.take_hotkey_ops().is_empty(), "取走后队列应清空");
    }

    #[test]
    fn render_drains_pending_messages() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let got = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let g2 = got.clone();
        let mut app = App::new("t", 50, 50);
        let tx = app.channel::<u32>(move |_ctx, m| g2.set(m));
        app = app.content(Element::col());
        tx.send(7).unwrap();
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(50, 50).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(50, 50));
        assert_eq!(got.get(), 7, "render 前排空 pump，消息写入状态");
    }

    /// 复现离屏截图路径（`--click`）：先 render 暖布局，再经 `handler.on_pointer` 合成
    /// Down+Up，断言点击真的切了标签页。走的是宿主完整链路（坐标换算、dispatch、
    /// 状态维护），比直接调 `tree.dispatch_pointer` 更贴近 `run_offscreen` 实况。
    #[test]
    fn offscreen_pointer_click_switches_tab_through_handler() {
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::geometry::Point;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let sel = crate::signal::signal(1usize);
        let tabs = Element::tabs(
            sel,
            vec![("甲", Element::label("A")), ("乙", Element::label("B"))],
        );
        let app = App::new("t", 300, 200).content(tabs);
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(300, 200).unwrap();
        // 首帧 render：暖布局（与 run_offscreen 首个 render 对应）。
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 200));
        // 合成点击首项（scale=1，物理=逻辑）。首项左缘内侧，padding≥8 必落在第 0 项。
        let at = Point::new(6, 20);
        handler.on_pointer(PointerEvent::single(
            PointerKind::Down,
            at,
            MouseButton::Left,
        ));
        handler.on_pointer(PointerEvent::single(PointerKind::Up, at, MouseButton::Left));
        assert_eq!(sel.get(), 0, "离屏合成点击首个标签应把选中索引切到 0");
    }

    /// P2-2 回归：持有运行期句柄的应用状态结构应当能在测试里造出来。
    ///
    /// 没有 `detached()` 时错在哪：这个 `Settings` 只能从 `App::theme_handle()` /
    /// `App::hotkey_handle()` 取句柄，而 `App` 建不起来（要开窗口），于是
    /// **整个结构造不出实例**——不是"换肤那部分测不了"，是 `label()` 这种跟句柄
    /// 毫无关系的方法也一并测不了。下游只能把逻辑一个个抽成不依赖状态结构的自由
    /// 函数，测的是抽出来的那一半。
    #[test]
    fn detached_handles_make_handle_holding_state_constructible() {
        use crate::event::{Hotkey, HotkeyOp};

        struct Settings {
            theme: ThemeHandle,
            hotkey: HotkeyHandle,
            dark: bool,
        }
        impl Settings {
            /// 与句柄无关的方法——正是它此前被连带牵累而测不了。
            fn label(&self) -> &'static str {
                if self.dark {
                    "深色"
                } else {
                    "浅色"
                }
            }
            fn apply_dark(&mut self) {
                self.dark = true;
                self.theme.set(Theme::dark());
            }
            fn rebind(&self, hk: Hotkey) {
                self.hotkey.set(hk);
            }
        }

        let mut s = Settings {
            theme: ThemeHandle::detached(Theme::default()),
            hotkey: HotkeyHandle::detached(),
            dark: false,
        };
        assert_eq!(s.label(), "浅色", "不依赖句柄的方法应照常可测");

        s.apply_dark();
        assert_eq!(s.label(), "深色");
        assert_eq!(
            s.theme.current().palette.bg,
            Theme::dark().palette.bg,
            "detached 句柄的 set 应真的换掉自己那份主题"
        );

        let want = Hotkey::new(Key::Char('J')).ctrl();
        s.rebind(want);
        assert_eq!(
            s.hotkey.pending_ops(),
            vec![HotkeyOp::Rebind(want)],
            "改绑意图应记在队列里供断言"
        );
    }

    /// `pending_ops` 只读不取走，且只报本句柄的那些。
    ///
    /// 没有这两条性质时错在哪：若它像 `take_hotkey_ops` 一样清空队列，下游在真句柄上
    /// 调一次断言，就把宿主本该执行的改绑偷走了——测试通过，真机上热键静默不改。
    /// 若不按 id 过滤，多热键应用里断言"改的是这一个"永远成立，等于没断言。
    #[test]
    fn pending_ops_is_non_draining_and_scoped_to_own_id() {
        use crate::event::{Hotkey, HotkeyOp};
        use crate::platform::AppHandler;
        let mut app = App::new("t", 60, 60);
        let a = app.hotkey_handle(Hotkey::new(Key::Char('D')).ctrl(), |_| {});
        let b = app.hotkey_handle(Hotkey::new(Key::Char('E')).ctrl(), |_| {});
        let a_want = Hotkey::new(Key::Char('J')).ctrl();
        a.set(a_want);
        b.set_enabled(false);

        assert_eq!(
            a.pending_ops(),
            vec![HotkeyOp::Rebind(a_want)],
            "只应报本句柄（槽位 0）的意图"
        );
        assert_eq!(b.pending_ops(), vec![HotkeyOp::SetEnabled(false)]);
        // 读两次结果相同 —— 没取走。
        assert_eq!(
            a.pending_ops(),
            vec![HotkeyOp::Rebind(a_want)],
            "读取不应清空"
        );

        // 宿主仍能拿到全部两条：断言没有偷走该执行的意图。
        let mut handler = app.content(Element::col()).into_handler_for_test();
        assert_eq!(
            handler.take_hotkey_ops(),
            vec![
                (0, HotkeyOp::Rebind(a_want)),
                (1, HotkeyOp::SetEnabled(false)),
            ],
            "pending_ops 读过之后宿主仍应消费到全部意图"
        );
    }

    /// `--size W H` 覆盖窗口尺寸，并把 `min_size` 的下限**一并放开**。
    ///
    /// 没有放开下限时错在哪：要测的正是「最小尺寸下布局还成不成立」，而 `min_size`
    /// 会把窗口钳回下限——于是 `--size` 看起来生效了，截出来的却还是下限那张图，
    /// 比对不出任何问题。没有 `--size` 时尺寸写死在 `App::new` 里，这类验证只能改
    /// 代码重编译，进不了 CI。
    #[test]
    fn size_arg_overrides_window_and_releases_min_size() {
        let args: Vec<String> = ["app", "--size", "720", "480"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let app = App::new("t", 920, 620)
            .min_size(800, 600)
            .max_size(1000, 700)
            .screenshot_args(&args);
        assert_eq!((app.cfg.width, app.cfg.height), (720, 480));
        assert_eq!(
            (app.cfg.max_width, app.cfg.max_height),
            (0, 0),
            "上限同样放开，免得 --size 要的尺寸被钳回上限"
        );
        assert_eq!(
            (app.cfg.min_width, app.cfg.min_height),
            (0, 0),
            "下限须放开，否则窗口被钳回 800x600，截出来的不是要验的那张图"
        );
    }

    /// 非法 `--size` 不该把窗口改成 0 或负数（那会让后续 `Pixmap::new` 直接失败）。
    #[test]
    fn size_arg_rejects_nonpositive_and_keeps_min_size() {
        let mk = |a: &[&str]| -> Vec<String> { a.iter().map(|s| s.to_string()).collect() };
        for bad in [
            mk(&["app", "--size", "0", "480"]),
            mk(&["app", "--size", "-5", "480"]),
            mk(&["app", "--size", "abc", "480"]),
            mk(&["app", "--size"]),
        ] {
            let app = App::new("t", 920, 620)
                .min_size(800, 600)
                .screenshot_args(&bad);
            assert_eq!(
                (app.cfg.width, app.cfg.height, app.cfg.min_width),
                (920, 620, 800),
                "非法 --size 应整条忽略，含不动 min_size：{bad:?}"
            );
        }
    }

    /// `--type` / `--key` 按**出现顺序**混合入列。
    ///
    /// 没有它时错在哪：若两者各扫一遍参数分别入列，`--type ab --key Enter --type c`
    /// 会变成「ab、c、Enter」——回车跑在最后一段文本之后，截到的是另一个状态。
    #[test]
    fn type_and_key_args_interleave_in_source_order() {
        use crate::platform::ScreenshotKey;
        let args: Vec<String> = ["app", "--type", "ab", "--key", "Enter", "--type", "c"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let app = App::new("t", 60, 60).screenshot_args(&args);
        let got: Vec<String> = app
            .cfg
            .screenshot_keys
            .iter()
            .map(|k| match k {
                ScreenshotKey::Text(t) => format!("T:{t}"),
                ScreenshotKey::Key(e) => format!("K:{:?}", e.key),
            })
            .collect();
        assert_eq!(got, vec!["T:ab", "K:Enter", "T:c"]);
    }

    /// `--click` 与 `--click-on` 混写时按写的顺序回放；`--dump-tree` 开关被认出。
    ///
    /// 没有它时错在哪：两者若各扫一遍参数分别入列，「先点标签切页、再按坐标点页内控件」
    /// 会被重排成先点坐标——点在切页之前的旧页面上。
    #[test]
    fn click_and_click_on_args_keep_source_order() {
        use crate::platform::ScreenshotClick;
        let args: Vec<String> = [
            "app",
            "--click-on",
            "Data",
            "--click",
            "10",
            "20",
            "--click-on",
            "OK",
            "--dump-tree",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let app = App::new("t", 60, 60).screenshot_args(&args);
        assert_eq!(
            app.cfg.screenshot_clicks,
            vec![
                ScreenshotClick::On("Data".into()),
                ScreenshotClick::At(10, 20),
                ScreenshotClick::On("OK".into()),
            ]
        );
        assert!(app.cfg.screenshot_dump_tree);
    }

    /// 键名解析：具名键、修饰前缀、Ctrl+字母，以及无法识别时不入列。
    ///
    /// 没有它时错在哪：认错键名的症状是「截图跟没按一样」——不会报错、不会 panic，
    /// 只是那一步静默没发生，比对时只看到一张"怎么没反应"的图。
    #[test]
    fn key_spec_parses_names_modifiers_and_rejects_unknown() {
        use crate::event::Key;
        let p = |s: &str| super::parse_key_spec(s);

        assert_eq!(p("Enter").map(|e| e.key), Some(Key::Enter));
        assert_eq!(p("esc").map(|e| e.key), Some(Key::Escape), "别名 esc");
        assert_eq!(p("DOWN").map(|e| e.key), Some(Key::Down), "大小写不敏感");

        let st = p("shift+Tab").expect("shift+Tab 应可解析");
        assert_eq!(st.key, Key::Tab);
        assert!(st.shift && !st.ctrl);

        // Ctrl+字母走 Key::Other(vk)，与 TextInput 对 Ctrl+A/C/V/X 的处理对齐；
        // 若这里发成 Key::Char('a')，全选就会变成"输入一个字母 a"。
        let ca = p("ctrl+a").expect("ctrl+a 应可解析");
        assert_eq!(ca.key, Key::Other(u32::from(b'A')));
        assert!(ca.ctrl);

        assert_eq!(p("PageUp").map(|e| e.key), Some(Key::PageUp));
        assert_eq!(p("pgdn").map(|e| e.key), Some(Key::PageDown), "别名 pgdn");

        // 功能键与 Alt/Meta 前缀：文件管理器一类应用的主力快捷键。
        assert_eq!(p("F5").map(|e| e.key), Some(Key::F(5)));
        let af1 = p("alt+F1").expect("alt+F1 应可解析");
        assert_eq!(af1.key, Key::F(1));
        assert!(af1.alt && !af1.ctrl && !af1.meta);
        let ae = p("Alt+Enter").expect("Alt+Enter 应可解析");
        assert_eq!(ae.key, Key::Enter);
        assert!(ae.alt);
        assert_eq!(p("insert").map(|e| e.key), Some(Key::Insert));
        assert_eq!(p("numpad+").map(|e| e.key), Some(Key::NumpadAdd));
        // Alt+字母与 Ctrl+字母一样走 Other(大写 ASCII)：平台层就是这么发的。
        let ax = p("alt+x").expect("alt+x 应可解析");
        assert_eq!(ax.key, Key::Other(u32::from(b'X')));
        assert!(ax.alt && !ax.ctrl);

        assert!(p("F13").is_none(), "未支持的键应回 None 而不是猜一个");
        assert!(p("F0").is_none());
        assert!(p("").is_none());
    }

    /// 合成按键走的是 `handler.on_key` —— 与真实按键**同一条通路**，
    /// 焦点裁决与控件回调都照常。
    ///
    /// 没有它时错在哪：这条是整个键盘通路唯一能进视觉回归的途径。若回放绕过宿主
    /// （比如直接调 `tree.dispatch_key`），截到的就不是真实交互的结果——Tab 兜底、
    /// 失焦裁决、needs_relayout 全都不会发生。
    #[test]
    fn synthesized_typing_reaches_the_autofocused_control() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let text = crate::signal::signal(String::from("旧"));
        let app = App::new("t", 200, 120).content(
            Element::col().padding(8).child(
                Element::text_input(text, "")
                    .height(30)
                    .autofocus_select_all(),
            ),
        );
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(200, 120).unwrap();
        // 首帧兑现 autofocus（与 run_offscreen 的首个 render 对应）。
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(200, 120));
        for ch in "新词".chars() {
            handler.on_key(crate::event::KeyEvent {
                key: crate::event::Key::Char(ch),
                pressed: true,
                shift: false,
                ctrl: false,
                alt: false,
                meta: false,
            });
        }
        assert_eq!(
            text.get(),
            "新词",
            "合成打字应落进 autofocus 的输入框，并覆盖被全选的旧内容"
        );
    }

    /// 合成点击的命中结果应当可读——落空与"命中但无人消费"必须分得开。
    ///
    /// 没有它时错在哪：合成点击不命中任何节点是**完全无声**的，不报错不 panic，截出来
    /// 的图和没点一样。于是"坐标写错了"与"框架丢了这次点击"在现象上无法区分，只能靠
    /// 反复猜坐标——wind-dict 就是这么把一次坐标失误误判成上游丢帧的。
    #[test]
    fn pointer_hit_distinguishes_miss_from_unconsumed() {
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::geometry::Point;
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;
        let app = App::new("t", 200, 200).content(
            Element::col()
                .padding(10)
                .child(Element::button("可点").height(30))
                .child(Element::label("纯文本").width(120).height(30))
                .child(Element::flex_spacer()),
        );
        let mut handler = app.into_handler_for_test();
        handler.set_scale(1.0);
        let mut pm = Pixmap::new(200, 200).unwrap();
        handler.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(200, 200));
        // 必须 Down+Up 成对：只发 Down 的话按钮的指针捕获不释放，后续 Down 全被它接走，
        // 测出来的"命中"其实是捕获转发的结果，不是命中测试的结果。
        let click = |h: &mut UiHost, p: Point| {
            h.on_pointer(PointerEvent::single(
                PointerKind::Down,
                p,
                MouseButton::Left,
            ));
            h.on_pointer(PointerEvent::single(PointerKind::Up, p, MouseButton::Left));
        };

        assert!(
            handler.last_pointer_hit().is_none(),
            "尚无指针事件时不该编造命中结果"
        );

        // 按钮：命中且被消费。
        let btn = handler.focus.order[0];
        let b = handler.tree.abs_bounds(btn);
        click(&mut handler, Point::new(b.x + b.w / 2, b.y + b.h / 2));
        let hit = handler.last_pointer_hit().expect("应有命中记录");
        assert_eq!(hit.node, Some(btn));
        assert!(hit.consumed, "点按钮应被消费");

        // 纯文本：命中了节点，但没人消费——点在非交互区域上。
        // 定宽是为了让坐标确定：不设宽时标签按内容自适应，点在文字右侧的空处就落到
        // 容器上了，而无 widget 的容器本身不是命中目标。
        click(&mut handler, Point::new(60, 55));
        let hit = handler.last_pointer_hit().expect("应有命中记录");
        assert!(hit.node.is_some(), "标签本身是个节点，应当命中");
        assert!(
            !hit.consumed,
            "标签不消费点击——这一档必须与「完全没命中」分得开，两者的排查方向不同"
        );

        // 窗口内的空白：什么都没命中。
        click(&mut handler, Point::new(195, 195));
        let hit = handler.last_pointer_hit().expect("应有命中记录");
        assert_eq!(hit.node, None, "空白处应报未命中");
        assert!(!hit.consumed);
    }

    /// `NodeId` 的 Debug 是紧凑格式——诊断输出里最常出现的就是它。
    ///
    /// 没有它时错在哪：派生格式 `NodeId { index: 12, generation: 0 }` 一行里塞三五个就没法
    /// 读了。代际非 0 必须显示，否则"旧 id 指向新节点"这类问题在输出里看不出来。
    #[test]
    fn node_id_debug_is_compact_and_keeps_generation() {
        use crate::core::Tree;
        let mut tree = Tree::new();
        let a = Element::leaf().build(&mut tree);
        assert_eq!(format!("{a:?}"), "#0", "首个节点应是 #0，不带代际");
        tree.remove(a);
        let b = Element::leaf().build(&mut tree);
        assert_eq!(
            format!("{b:?}"),
            "#0g1",
            "复用槽位必须带出代际，否则与被回收的旧 id 在输出里长得一样"
        );
    }

    // ---- 窗口状态快照（P1：系统菜单的判据来源） ----

    /// 跑一帧把布局算出来。命中测试靠的是 `abs_bounds`，而它要等第一次 arrange——
    /// 不跑这一帧就直接合成点击，树里每个节点都是 0×0，点击静静地落空。
    fn layout_once(host: &mut UiHost, w: u32, h: u32) {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        let mut pm = tiny_skia::Pixmap::new(w, h).unwrap();
        host.render(
            &mut PixmapTarget { pixmap: &mut pm },
            Size::new(w as i32, h as i32),
        );
    }

    /// `aspect_ratio` 只认正数对：任一为 0 视为不锁，而不是锁成 0 比例（那会让平台除零）。
    #[test]
    fn aspect_ratio_rejects_zero_components() {
        assert_eq!(App::new("t", 100, 100).cfg.aspect_ratio, None, "默认不锁");
        assert_eq!(
            App::new("t", 100, 100).aspect_ratio(4, 3).cfg.aspect_ratio,
            Some((4, 3))
        );
        for (w, h) in [(0, 9), (16, 0), (0, 0)] {
            let app = App::new("t", 100, 100)
                .aspect_ratio(4, 3)
                .aspect_ratio(w, h);
            assert_eq!(app.cfg.aspect_ratio, None, "({w},{h}) 应取消锁定");
        }
    }

    /// `on_resize`：首帧报一次，之后只在逻辑尺寸真的变了才报；同尺寸重绘不重复。
    /// 回调在**布局之前**跑，所以它写的信号本帧就生效。
    #[test]
    fn on_resize_reports_first_frame_and_only_real_changes() {
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(i32, i32)>::new()));
        let sink = seen.clone();
        let mut host = App::new("t", 200, 100)
            .on_resize(move |_ctx, size| sink.borrow_mut().push((size.w, size.h)))
            .content(Element::col().fill())
            .into_handler_for_test();
        layout_once(&mut host, 200, 100);
        layout_once(&mut host, 200, 100); // 同尺寸：不重复报
        layout_once(&mut host, 320, 240);
        layout_once(&mut host, 320, 240);
        layout_once(&mut host, 200, 100); // 变回去也算变化
        assert_eq!(*seen.borrow(), vec![(200, 100), (320, 240), (200, 100)]);
    }

    /// 回调里能写信号（与其它 App 级回调同一条副作用路径）。
    #[test]
    fn on_resize_callback_can_write_signals() {
        let narrow = crate::signal::signal(false);
        let mut host = App::new("t", 400, 100)
            .on_resize(move |_ctx, size| narrow.set(size.w < 300))
            .content(Element::col().fill())
            .into_handler_for_test();
        layout_once(&mut host, 400, 100);
        assert!(!narrow.get());
        layout_once(&mut host, 200, 100);
        assert!(narrow.get(), "缩到 200 后回调写的信号要落地");
    }

    /// 子窗各带自己的 `on_resize`：随窗口关闭一并消失，不串到别的窗口。
    #[test]
    fn child_window_carries_its_own_resize_handler() {
        let seen = std::rc::Rc::new(std::cell::Cell::new(0));
        let s = seen.clone();
        let req = Window::new("子", 300, 200)
            .on_resize(move |_ctx, _size| s.set(s.get() + 1))
            .content(|| Element::col().fill());
        assert!(
            req.resize_handler.is_some(),
            "Window::on_resize 要落进 WindowRequest"
        );
    }

    /// **这条是防"看起来合理的错误答案"的**：不可缩放窗口在平台推来第一次状态**之前**
    /// 就必须报告 `maximizable == false`。
    ///
    /// 若初始值取 `true`（"多数窗口都能最大化"这个看着合理的猜测），对话框式窗口会画出
    /// 一个可点的"最大化"菜单项——点了什么也不会发生，且不报错。默认值本身就是答案的
    /// 字段，必须在构造时就问对，不能等推送。同类事故见 CoreTextEngine 漏实现 scale()。
    #[test]
    fn window_state_capability_is_right_before_any_platform_push() {
        let host = App::new("t", 100, 100)
            .resizable(false)
            .content(Element::col())
            .into_handler_for_test();
        assert!(
            !host.window_state.maximizable,
            "resizable(false) 的窗口在首次推送前就该报告不可最大化"
        );
        assert!(
            host.window_state.minimizable,
            "不可缩放不等于不可最小化：对话框照样能最小化"
        );
        assert!(!host.window_state.maximized && !host.window_state.minimized);

        let host = App::new("t", 100, 100)
            .content(Element::col())
            .into_handler_for_test();
        assert!(host.window_state.maximizable, "默认可缩放窗口应可最大化");
    }

    /// 构造期就注入线程局部：`root.build` 与首个事件都早于平台的首次推送，
    /// 它们读到的必须已经是本窗口的能力位，而不是 `WindowState::UNKNOWN`。
    #[test]
    fn window_state_is_injected_at_construction() {
        let _host = App::new("t", 100, 100)
            .content(Element::col())
            .into_handler_for_test();
        assert!(
            crate::event::window_state().maximizable,
            "构造完成时线程局部里就该是本窗口的状态"
        );
    }

    /// 平台推送后，控件经 `EventCtx::window_state()` 读到的是新值——走真实的
    /// 指针分发路径，不直接读字段。
    #[test]
    fn pushed_window_state_reaches_widget_callbacks() {
        use crate::event::{MouseButton, PointerEvent, PointerKind, WindowState};
        use crate::geometry::Point;
        use crate::platform::AppHandler;
        use std::cell::Cell;

        let seen = std::rc::Rc::new(Cell::new(None::<WindowState>));
        let s = seen.clone();
        let app = App::new("t", 200, 100).content(
            Element::col()
                .fill()
                .clickable()
                .on_click(move |ctx| s.set(Some(ctx.window_state()))),
        );
        let mut host = app.into_handler_for_test();
        layout_once(&mut host, 200, 100);
        host.on_window_state(WindowState {
            maximized: true,
            minimized: false,
            visible: true,
            maximizable: true,
            minimizable: true,
            fullscreen: false,
        });

        let at = Point::new(20, 20);
        host.on_pointer(PointerEvent::single(
            PointerKind::Down,
            at,
            MouseButton::Left,
        ));
        host.on_pointer(PointerEvent::single(PointerKind::Up, at, MouseButton::Left));

        let seen = seen.get().expect("点击回调应跑到");
        assert!(seen.maximized, "回调里读到的应是平台推送后的状态");
    }

    /// 同线程多窗口：每个宿主在自己的入口重注状态，A 窗的回调不能读到 B 窗的状态。
    ///
    /// 单窗口下这条永远是绿的——它钉的正是那个只在多窗口下才现形的缺陷。
    #[test]
    fn each_host_reinjects_its_own_window_state() {
        use crate::event::{MouseButton, PointerEvent, PointerKind, WindowState};
        use crate::geometry::Point;
        use crate::platform::AppHandler;
        use std::cell::Cell;

        let seen = std::rc::Rc::new(Cell::new(None::<WindowState>));
        let s = seen.clone();
        // A 窗：可缩放，且已最大化。
        let mut a = App::new("a", 200, 100)
            .content(
                Element::col()
                    .fill()
                    .clickable()
                    .on_click(move |ctx| s.set(Some(ctx.window_state()))),
            )
            .into_handler_for_test();
        layout_once(&mut a, 200, 100);
        a.on_window_state(WindowState {
            maximized: true,
            minimized: false,
            visible: true,
            maximizable: true,
            minimizable: true,
            fullscreen: false,
        });
        // B 窗后构造 —— 构造期会把**自己的**状态注入线程局部，覆盖掉 A 的。
        let _b = App::new("b", 200, 100)
            .resizable(false)
            .content(Element::col())
            .into_handler_for_test();

        let at = Point::new(20, 20);
        a.on_pointer(PointerEvent::single(
            PointerKind::Down,
            at,
            MouseButton::Left,
        ));
        a.on_pointer(PointerEvent::single(PointerKind::Up, at, MouseButton::Left));

        let seen = seen.get().expect("点击回调应跑到");
        assert!(
            seen.maximized && seen.maximizable,
            "A 窗的回调必须读到 A 的状态，读成 B 的说明入口处漏了重注：{seen:?}"
        );
    }

    /// 「最大化」「还原」「全屏切换」是三个独立的意图——菜单里各项各自只做一件事。
    #[test]
    fn maximize_restore_and_fullscreen_are_separate_intents() {
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::geometry::Point;
        use crate::platform::AppHandler;

        for op in [
            WindowOp::Maximize,
            WindowOp::Restore,
            WindowOp::ToggleFullscreen,
        ] {
            let app = App::new("t", 200, 100).content(Element::col().fill().clickable().on_click(
                move |ctx| match op {
                    WindowOp::Maximize => ctx.maximize(),
                    WindowOp::ToggleFullscreen => ctx.toggle_fullscreen(),
                    _ => ctx.restore(),
                },
            ));
            let mut host = app.into_handler_for_test();
            layout_once(&mut host, 200, 100);
            let at = Point::new(20, 20);
            host.on_pointer(PointerEvent::single(
                PointerKind::Down,
                at,
                MouseButton::Left,
            ));
            host.on_pointer(PointerEvent::single(PointerKind::Up, at, MouseButton::Left));
            assert_eq!(host.take_window_op(), Some(op));
        }
    }

    // ---- 标题栏系统菜单（P2） ----

    /// 弹出的菜单顶级面板的（标签, 可用）列表；未弹菜单则为空。分隔线记作 `---`。
    fn menu_rows(host: &UiHost) -> Vec<(String, bool)> {
        match host.menu.active.as_ref() {
            Some(m) => m.levels[0]
                .items
                .iter()
                .map(|i| {
                    let label = if i.separator {
                        "---".to_string()
                    } else {
                        i.label.clone()
                    };
                    (label, i.enabled)
                })
                .collect(),
            None => Vec::new(),
        }
    }

    /// 在客户区逻辑坐标处按下指定键。
    fn press(host: &mut UiHost, x: i32, y: i32, button: crate::event::MouseButton) {
        use crate::event::{PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        host.on_pointer(PointerEvent::single(
            PointerKind::Down,
            Point::new(x, y),
            button,
        ));
    }

    /// 在客户区逻辑坐标处松开指定键。
    fn release(host: &mut UiHost, x: i32, y: i32, button: crate::event::MouseButton) {
        use crate::event::{PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        host.on_pointer(PointerEvent::single(
            PointerKind::Up,
            Point::new(x, y),
            button,
        ));
    }

    /// 完整的一次右键点击（按下 + 松开）。
    fn right_click(host: &mut UiHost, x: i32, y: i32) {
        press(host, x, y, crate::event::MouseButton::Right);
        release(host, x, y, crate::event::MouseButton::Right);
    }

    /// 按下即弹的策略：右键 Down 就开菜单（macOS / Linux 的 Auto），原地松开菜单留着，
    /// 按住滑到某项上松开则直接执行。
    #[test]
    fn press_policy_opens_on_down_and_supports_slide_select() {
        use crate::event::{ContextMenuTrigger, MenuItem, MouseButton, PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        let hits = std::rc::Rc::new(std::cell::Cell::new(0));
        let h = hits.clone();
        let ui =
            Element::col()
                .fill()
                .child(
                    Element::row()
                        .width_match()
                        .height(32)
                        .on_context_menu(move || {
                            let h = h.clone();
                            vec![MenuItem::run("项", move |_| h.set(h.get() + 1), false)]
                        }),
                );
        let mut host = App::new("t", 200, 120)
            .context_menu_trigger(ContextMenuTrigger::Press)
            .content(ui)
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        let at = |kind, x, y| PointerEvent::single(kind, Point::new(x, y), MouseButton::Right);
        host.on_pointer(at(PointerKind::Down, 40, 16));
        assert!(host.menu.is_open(), "按下即弹");
        host.on_pointer(at(PointerKind::Up, 40, 16));
        assert!(host.menu.is_open(), "原地松开菜单留着");
        host.close_menu();

        host.on_pointer(at(PointerKind::Down, 40, 16));
        let r = host.menu.active.as_ref().unwrap().levels[0].rect;
        let item = Point::new(r.x + 20, r.y + 14);
        host.on_pointer(PointerEvent::single(
            PointerKind::Move,
            item,
            MouseButton::Right,
        ));
        host.on_pointer(PointerEvent::single(
            PointerKind::Up,
            item,
            MouseButton::Right,
        ));
        assert_eq!(hits.get(), 1, "按住滑到项上松开应执行");
        assert!(!host.menu.is_open());
    }

    /// 右键菜单动作删掉按下的行后，后续点击不能被失效捕获吞掉。
    #[test]
    fn context_menu_action_removing_the_row_keeps_input_alive() {
        use crate::event::{MenuItem, MouseButton, PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        let rows = crate::signal::signal(vec![1u32]);
        let clicks = crate::signal::signal(0u32);
        let rows_menu = rows;
        let clicks_btn = clicks;
        let ui = Element::col()
            .fill()
            .child(
                Element::button("点")
                    .height(32)
                    .on_click(move |_| clicks_btn.set(clicks_btn.get() + 1)),
            )
            .child(Element::list_signal(
                rows,
                |id| *id,
                move |_id| {
                    Element::row()
                        .width_match()
                        .height(32)
                        .clickable()
                        .on_context_menu(move || {
                            vec![MenuItem::run(
                                "移除",
                                move |_| rows_menu.set(Vec::new()),
                                false,
                            )]
                        })
                },
            ));
        let mut host = App::new("t", 200, 160)
            .context_menu_trigger(crate::event::ContextMenuTrigger::Press)
            .content(ui)
            .into_handler_for_test();
        layout_once(&mut host, 200, 160);
        let at = |kind, x, y, b| PointerEvent::single(kind, Point::new(x, y), b);
        host.on_pointer(at(PointerKind::Down, 60, 56, MouseButton::Right));
        assert!(host.menu.is_open(), "右键应弹出菜单");
        let r = host.menu.active.as_ref().unwrap().levels[0].rect;
        let item = Point::new(r.x + 20, r.y + 14);
        host.on_pointer(at(PointerKind::Down, item.x, item.y, MouseButton::Left));
        host.on_pointer(at(PointerKind::Up, item.x, item.y, MouseButton::Left));
        assert!(!host.menu.is_open());
        assert!(rows.get().is_empty(), "菜单动作应移除行");
        layout_once(&mut host, 200, 160);
        host.on_pointer(at(PointerKind::Down, 23, 16, MouseButton::Left));
        host.on_pointer(at(PointerKind::Up, 23, 16, MouseButton::Left));
        assert_eq!(
            clicks.get(),
            1,
            "行移除后点击必须照常命中，不能被失效捕获吞掉"
        );
    }

    /// 捕获的节点被移除后，后续点击不能被吞掉。
    #[test]
    fn capture_on_a_removed_node_does_not_swallow_later_input() {
        use crate::event::{MouseButton, PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        let rows = crate::signal::signal(vec![1u32]);
        let clicks = crate::signal::signal(0u32);
        let clicks_btn = clicks;
        let ui = Element::col()
            .fill()
            .child(
                Element::list_signal(
                    rows,
                    |id| *id,
                    |_id| Element::row().width_match().height(32).clickable(),
                )
                .fill(),
            )
            .child(
                Element::button("点")
                    .height(32)
                    .on_click(move |_| clicks_btn.set(clicks_btn.get() + 1)),
            );
        let mut host = App::new("t", 200, 160).content(ui).into_handler_for_test();
        layout_once(&mut host, 200, 160);
        let at = |kind, x, y| PointerEvent::single(kind, Point::new(x, y), MouseButton::Left);
        host.on_pointer(at(PointerKind::Down, 60, 16));
        assert!(host.capture.is_some(), "左键按下应捕获指针（前置条件）");
        rows.set(Vec::new());
        layout_once(&mut host, 200, 160);
        let btn = host
            .tree
            .hit_test(Point::new(60, 140))
            .or_else(|| host.tree.hit_test(Point::new(60, 120)));
        let p = btn.map(|id| host.tree.abs_bounds(id)).unwrap_or_default();
        let c = Point::new(p.x + p.w / 2, p.y + p.h / 2);
        host.on_pointer(at(PointerKind::Down, c.x, c.y));
        host.on_pointer(at(PointerKind::Up, c.x, c.y));
        assert_eq!(
            clicks.get(),
            1,
            "捕获节点消失后必须自动失效，否则后续输入全部被吞"
        );
    }

    /// 右键按下/松开不能触发可点击容器的左键回调（Windows 上松开才弹菜单，Up 会先到树）。
    #[test]
    fn right_button_does_not_trigger_clickable_on_click() {
        use crate::event::{MenuItem, MouseButton, PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        let clicks = crate::signal::signal(0u32);
        let clicks_row = clicks;
        let ui = Element::col().fill().child(
            Element::row()
                .width_match()
                .height(32)
                .clickable()
                // 挂了菜单，核心才会把右键派给该控件（右键默认不激活控件）。
                .on_context_menu(|| vec![MenuItem::run("项", |_| {}, false)])
                .on_click(move |_| clicks_row.set(clicks_row.get() + 1)),
        );
        // 松开才弹：与 Windows 一致，右键 Up 会先到树，再由宿主弹菜单。
        let mut host = App::new("t", 200, 160)
            .context_menu_trigger(crate::event::ContextMenuTrigger::Release)
            .content(ui)
            .into_handler_for_test();
        layout_once(&mut host, 200, 160);
        let at = |kind, b| PointerEvent::single(kind, Point::new(60, 16), b);
        host.on_pointer(at(PointerKind::Down, MouseButton::Right));
        assert!(host.capture.is_none(), "右键按下不应捕获指针");
        host.on_pointer(at(PointerKind::Up, MouseButton::Right));
        host.close_menu();
        assert_eq!(clicks.get(), 0, "右键不应触发左键回调");
        host.on_pointer(at(PointerKind::Down, MouseButton::Left));
        host.on_pointer(at(PointerKind::Up, MouseButton::Left));
        assert_eq!(clicks.get(), 1, "左键点击照常触发（对照组）");
    }

    /// 右键菜单在松开时才弹：输入框与 `on_context_menu` 同理；按下后拖到别的节点再松则作罢。
    #[test]
    fn context_menu_opens_on_right_release_not_press() {
        use crate::event::{MenuItem, MouseButton, PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        let text = crate::signal::signal(String::from("hello"));
        let ui = Element::col()
            .fill()
            .child(
                Element::row()
                    .width_match()
                    .height(32)
                    .on_context_menu(|| vec![MenuItem::run("项", |_| {}, false)]),
            )
            .child(Element::text_input(text, "t").width(150));
        let mut host = App::new("t", 200, 120)
            .context_menu_trigger(crate::event::ContextMenuTrigger::Release)
            .content(ui)
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        let at = |kind, x, y| PointerEvent::single(kind, Point::new(x, y), MouseButton::Right);
        // 顶部 32px 是带菜单的行，其下是输入框。
        let (row_y, input_y) = (16, 48);
        for (x, y) in [(40, input_y), (40, row_y)] {
            host.on_pointer(at(PointerKind::Down, x, y));
            assert!(!host.menu.is_open(), "按下时不该弹 ({x},{y})");
            host.on_pointer(at(PointerKind::Up, x, y));
            assert!(host.menu.is_open(), "松开才弹 ({x},{y})");
            host.close_menu();
        }
        host.on_pointer(at(PointerKind::Down, 40, input_y));
        host.on_pointer(at(PointerKind::Up, 40, row_y));
        assert!(!host.menu.is_open(), "拖得远了再松，不弹");
        // 手抖几像素仍算点击。
        host.on_pointer(at(PointerKind::Down, 40, row_y));
        host.on_pointer(at(PointerKind::Up, 43, row_y + 2));
        assert!(host.menu.is_open(), "小位移内松开仍弹");
    }

    /// 标题栏右键按下时不弹，松开才弹；按下后移出拖动区再松开则作罢。
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn system_menu_opens_on_release_not_press() {
        use crate::event::MouseButton;
        let mut host = App::new("t", 200, 120)
            .frameless()
            .context_menu_trigger(crate::event::ContextMenuTrigger::Release)
            .content(frameless_ui())
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        press(&mut host, 60, 16, MouseButton::Right);
        assert!(menu_rows(&host).is_empty(), "按下时不该弹");
        release(&mut host, 60, 16, MouseButton::Right);
        assert!(!menu_rows(&host).is_empty(), "松开才弹");

        let mut host = App::new("t", 200, 120)
            .frameless()
            .context_menu_trigger(crate::event::ContextMenuTrigger::Release)
            .content(frameless_ui())
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        press(&mut host, 60, 16, MouseButton::Right);
        release(&mut host, 60, 90, MouseButton::Right);
        assert!(menu_rows(&host).is_empty(), "松开时已移出拖动区，不弹");
    }

    /// 标题栏（整条可拖）+ 正文的最小无边框界面。
    fn frameless_ui() -> Element {
        Element::col()
            .fill()
            .child(Element::row().width_match().height(32).window_drag())
            .child(Element::col().fill().weight(1.0))
    }

    /// 禁用矩阵：四种（已最大化 × 可最大化）组合下各项的可用性。
    ///
    /// 一并钉住**项数恒为五**（含分隔线）：同 Windows 系统菜单，只改可用性、不按条件增删。
    /// 增删会让同一个位置每次点到不同的东西，"第三行是最大化"这种肌肉记忆就不成立了。
    #[test]
    fn system_menu_disable_matrix() {
        use crate::event::WindowState;
        for (maximized, maximizable, want_restore, want_max) in [
            (false, true, false, true),   // 普通窗口，未最大化
            (true, true, true, false),    // 普通窗口，已最大化
            (false, false, false, false), // resizable(false)：对话框式窗口
            (true, false, true, false),   // 不可最大化却已最大化（运行期改过样式）
        ] {
            crate::event::set_window_state(WindowState {
                maximized,
                minimized: false,
                visible: true,
                maximizable,
                minimizable: true,
                fullscreen: false,
            });
            let rows = crate::event::system_menu_items();
            assert_eq!(rows.len(), 5, "项数必须恒定");
            assert_eq!(rows[0].label, "还原");
            assert_eq!(rows[1].label, "最小化");
            assert_eq!(rows[2].label, "最大化");
            assert!(rows[3].separator, "第四行必须是分隔线");
            assert_eq!(rows[4].label, "关闭");
            assert_eq!(rows[0].enabled, want_restore, "还原：maximized={maximized}");
            assert!(rows[1].enabled, "最小化不受可缩放影响");
            assert_eq!(
                rows[2].enabled, want_max,
                "最大化：maximized={maximized} maximizable={maximizable}"
            );
            assert!(rows[4].enabled, "关闭恒可用");
        }
    }

    /// 默认接管：无边框窗口的拖动区右键，零代码弹出系统菜单。
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn frameless_drag_region_right_click_opens_system_menu() {
        let mut host = App::new("t", 200, 120)
            .frameless()
            .content(frameless_ui())
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        right_click(&mut host, 60, 16);

        let rows = menu_rows(&host);
        assert_eq!(
            rows.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(),
            vec!["还原", "最小化", "最大化", "---", "关闭"],
        );
    }

    /// 贴窗口右缘的滚动条只在「无边框且可缩放」的窗口里内缩。
    ///
    /// 内缩是给客户区里那圈缩放边框让路的：带框窗口的缩放边在客户区外，不可缩放的
    /// 无边框窗根本没有这一圈（win32 `handle_nchittest` 按 `WS_THICKFRAME` 判）。这两类
    /// 窗口若也内缩，滚动条离窗口右缘平白空出 8px，看起来像没贴边。
    #[test]
    fn scrollbar_edge_inset_follows_window_capabilities() {
        use crate::core::scrollbar::WINDOW_EDGE_INSET;
        let hit_zone_right = |app: App| {
            let mut host = app
                .content({
                    let mut sc = Element::scroll().width_match().height_match();
                    for _ in 0..20 {
                        sc = sc.child(Element::leaf().width_match().height(30));
                    }
                    sc
                })
                .into_handler_for_test();
            layout_once(&mut host, 200, 120);
            let root = host.tree.root.unwrap();
            let abs = host.tree.abs_bounds(root);
            assert_eq!(abs.right(), 200, "前置：滚动容器贴着窗口右缘");
            host.tree.scrollbar_hit_zone(abs).1
        };
        assert_eq!(
            hit_zone_right(App::new("t", 200, 120).frameless()),
            200 - WINDOW_EDGE_INSET,
            "无边框且可缩放：让出缩放边框那一圈"
        );
        assert_eq!(
            hit_zone_right(App::new("t", 200, 120).frameless().resizable(false)),
            200,
            "无边框但不可缩放：没有缩放边框，滚动条贴边"
        );
        assert_eq!(
            hit_zone_right(App::new("t", 200, 120)),
            200,
            "带框窗口：缩放边在客户区外，滚动条贴边"
        );
    }

    /// 点在浮层外、被「收起即吞」吃掉的右键，不能再顺手弹系统菜单：浮层关了菜单也开了，
    /// 就和「这一击到此为止」自相矛盾。
    #[test]
    fn swallowed_right_click_does_not_open_the_system_menu() {
        let open = crate::signal::signal(true);
        let panel = Element::col()
            .width(60)
            .height(40)
            .bg(Color::WHITE)
            .dismiss_swallows_click(true);
        let ui = Element::col()
            .fill()
            .child(Element::row().width_match().height(32).window_drag())
            .child(Element::col().width(100).height(30).popup(open, panel));
        let mut host = App::new("t", 200, 120)
            .frameless()
            .content(ui)
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        // (150, 16)：标题栏拖动区内，在锚点（x<100）与浮层之外。
        right_click(&mut host, 150, 16);
        assert!(!open.get(), "前提：浮层被点外面收起");
        assert!(menu_rows(&host).is_empty(), "被吞的一击不该再弹系统菜单");
    }

    /// 正文区右键不弹：系统菜单是"标题栏"的语义，不是"整个窗口"的。
    #[test]
    fn system_menu_only_on_the_drag_region() {
        let mut host = App::new("t", 200, 120)
            .frameless()
            .content(frameless_ui())
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        right_click(&mut host, 60, 90);
        assert!(menu_rows(&host).is_empty(), "正文区不该弹系统菜单");
    }

    /// 带系统标题栏的窗口不接管：那一下本就由系统自己处理。
    #[test]
    fn non_frameless_window_does_not_take_over() {
        let mut host = App::new("t", 200, 120)
            .content(frameless_ui())
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        right_click(&mut host, 60, 16);
        assert!(menu_rows(&host).is_empty(), "非 frameless 窗口不该接管右键");
    }

    /// 关掉开关后彻底不弹。
    #[test]
    fn system_menu_switch_turns_it_off() {
        let mut host = App::new("t", 200, 120)
            .frameless()
            .system_menu(false)
            .content(frameless_ui())
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        right_click(&mut host, 60, 16);
        assert!(menu_rows(&host).is_empty(), "system_menu(false) 后不该再弹");
    }

    /// 用户菜单优先：拖动区节点上写了 `on_context_menu` 时，宿主不再插手。
    ///
    /// 覆盖机制靠的是"补在分发之后"这个位置，不是另立的优先级规则——本测试钉住它。
    #[test]
    fn user_context_menu_wins_over_the_default() {
        use crate::event::MenuItem;
        let ui = Element::col()
            .fill()
            .child(
                Element::row()
                    .width_match()
                    .height(32)
                    .window_drag()
                    .on_context_menu(|| vec![MenuItem::run("自定义", |_| {}, true)]),
            )
            .child(Element::col().fill().weight(1.0));
        let mut host = App::new("t", 200, 120)
            .frameless()
            .content(ui)
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        right_click(&mut host, 60, 16);

        assert_eq!(
            menu_rows(&host)
                .iter()
                .map(|(l, _)| l.as_str())
                .collect::<Vec<_>>(),
            vec!["自定义"],
            "用户菜单应完整胜出，而不是与系统菜单拼在一起"
        );
    }

    /// 右键弹菜单的那一下必须报告"要重绘"：菜单是窗口里的浮层，开了不重画就不上屏。
    ///
    /// 自绘标题栏的右键是平台合成的**单个**按下，后面没有任何客户区事件带出下一帧——
    /// 漏掉这一位，用户看到的就是"标题栏第一次右键没反应"（菜单其实开着，鼠标一动才冒出）。
    /// 这里在指针没动、悬停也没变的前提下（同一点按两次）钉住它。
    #[test]
    fn opening_context_menu_requests_repaint() {
        use crate::event::{MenuItem, MouseButton, PointerEvent, PointerKind};
        use crate::platform::AppHandler;
        let ui = Element::col().fill().child(
            Element::row()
                .width_match()
                .height(32)
                .window_drag()
                .on_context_menu(|| vec![MenuItem::run("项", |_| {}, false)]),
        );
        let mut host = App::new("t", 200, 120)
            .frameless()
            .content(ui)
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        let down = PointerEvent::single(PointerKind::Down, Point::new(60, 16), MouseButton::Right);
        let up = PointerEvent::single(PointerKind::Up, Point::new(60, 16), MouseButton::Right);
        host.on_pointer(down);
        assert!(host.on_pointer(up), "首次弹菜单应请求重绘");
        host.close_menu();
        layout_once(&mut host, 200, 120);
        host.on_pointer(down);
        assert!(host.on_pointer(up), "同一点再弹一次也应请求重绘");
        assert!(host.menu.is_open());
    }

    /// 菜单里的「关闭」走完整的关闭决策链，与自绘 × 按钮一致——否则右键菜单就成了
    /// 绕过"有未保存的更改"守卫的后门。
    ///
    /// 用 End+Enter 而不是算像素点最后一项：项高/内边距是菜单的实现细节，
    /// 按它们算坐标的测试会在改版式时误报。
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn system_menu_close_goes_through_the_close_guard() {
        use crate::event::{Key, KeyEvent};
        use crate::platform::AppHandler;
        use std::cell::Cell;
        let asked = std::rc::Rc::new(Cell::new(0u32));
        let a = asked.clone();
        let mut host = App::new("t", 200, 120)
            .frameless()
            .on_close_request(move |_ctx| {
                a.set(a.get() + 1);
                false
            })
            .content(frameless_ui())
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        right_click(&mut host, 60, 16);
        assert_eq!(menu_rows(&host).len(), 5, "菜单应已弹出");

        let key = |k: Key| KeyEvent {
            key: k,
            pressed: true,
            shift: false,
            ctrl: false,
            alt: false,
            meta: false,
        };
        host.on_key(key(Key::End)); // 跳到最后一项（关闭）
        host.on_key(key(Key::Enter));

        assert_eq!(asked.get(), 1, "菜单的关闭必须问过 on_close_request");
        assert!(!host.wants_close(), "守卫拒绝时不该关窗");
    }

    /// macOS 上默认**不**接管：系统无此惯例，且平台层还不推送窗口状态——
    /// 弹出来的菜单会拿 `from_config` 那份猜测值画禁用态，「还原」永远是灰的、
    /// 「最大化」在已放大时也还亮。宁可不弹，也不弹一个状态说谎的菜单。
    #[cfg(target_os = "macos")]
    #[test]
    fn system_menu_is_not_taken_over_on_macos() {
        let mut host = App::new("t", 200, 120)
            .frameless()
            .content(frameless_ui())
            .into_handler_for_test();
        layout_once(&mut host, 200, 120);
        right_click(&mut host, 60, 16);
        assert!(menu_rows(&host).is_empty(), "macOS 不该默认接管标题栏右键");
    }

    /// 外框取色策略：平台（win32）给浅灰，主题边框是深蓝——`Theme` 画深蓝且换主题当帧
    /// 跟上；`Color` 画指定色；`Off` 不画；平台说不画（最大化）时任何策略都不画。
    /// `frame_outline`（Linux 那条路）同一套策略。
    #[test]
    fn window_outline_policy_picks_color_or_turns_off() {
        use crate::platform::{AppHandler, WindowOutline};
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let gray = Color::hex(0xAAAAAA);
        let navy = Color::hex(0x102060);
        let wine = Color::hex(0x802030);
        let theme = |border: Color| {
            let mut t = Theme::default();
            t.palette.border = border;
            t
        };
        let rim = |policy: WindowOutline, platform: Option<Color>| {
            let mut app = App::new("t", 120, 60)
                .theme(theme(navy))
                .window_outline(policy)
                .content(Element::col().width(120).height(60));
            let src = app.theme_handle();
            let mut h = app.into_handler_for_test();
            h.set_scale(1.0);
            h.set_window_outline(platform);
            let mut pm = Pixmap::new(120, 60).unwrap();
            h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(120, 60));
            let p = pm.pixel(60, 0).unwrap();
            (Color::rgb(p.red(), p.green(), p.blue()), h, src, pm)
        };
        let bg = Theme::default().palette.bg;

        let (c, ..) = rim(WindowOutline::Auto, Some(gray));
        assert_eq!(c, gray, "Auto：用平台给的颜色（Win10 仿 Win11）");

        let (c, mut h, src, mut pm) = rim(WindowOutline::Theme, Some(gray));
        assert_eq!(c, navy, "Theme：用主题的 palette.border，而不是平台的灰");
        src.set(theme(wine));
        h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(120, 60));
        let p = pm.pixel(60, 0).unwrap();
        assert_eq!(
            Color::rgb(p.red(), p.green(), p.blue()),
            wine,
            "换主题当帧跟上"
        );
        assert_eq!(h.frame_outline(), Some(wine), "Linux 那条路同一策略");

        let (c, h, ..) = rim(WindowOutline::Color(wine), Some(gray));
        assert_eq!(c, wine, "Color：画指定色");
        assert_eq!(h.frame_outline(), Some(wine));

        let (c, h, ..) = rim(WindowOutline::Off, Some(gray));
        assert_eq!(c, Color::rgb(bg.r, bg.g, bg.b), "Off：不画");
        assert_eq!(h.frame_outline(), None);

        let (c, ..) = rim(WindowOutline::Theme, None);
        assert_eq!(
            c,
            Color::rgb(bg.r, bg.g, bg.b),
            "平台说不画（最大化）时策略不得自作主张"
        );
    }

    /// 平台要求宿主画外框（Win10 无边框窗）：整窗帧画出四边，局部帧之后边线原样（子缓冲
    /// 新铺底，不叠加），半透明边框色在角上也只叠一层，关掉后整窗重画、边线消失。
    #[test]
    fn window_outline_survives_partial_frames_without_stacking() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let theme = Theme::default();
        let line = Color::rgba(0, 0, 0, 128);
        let bg = theme.palette.bg;
        let app = App::new("t", 200, 100).theme(theme).content(
            Element::col()
                .width(200)
                .height(100)
                .child(Element::button("按钮").width(80).height(30)),
        );
        let mut h = app.into_handler_for_test();
        h.set_scale(1.0);
        let mut pm = Pixmap::new(200, 100).unwrap();
        let size = Size::new(200, 100);
        let red = |pm: &Pixmap, x: u32, y: u32| pm.pixel(x, y).unwrap().red() as i32;
        // 50% 黑叠在不透明底色上 ≈ 底色一半；角上若叠两层会是四分之一。
        let half = bg.r as i32 / 2;
        let rim = [(100, 0), (100, 99), (0, 50), (199, 50), (0, 0), (199, 99)];

        h.render(&mut PixmapTarget { pixmap: &mut pm }, size);
        assert_eq!(red(&pm, 0, 0), bg.r as i32, "默认不画外框");

        h.set_window_outline(Some(line));
        h.render(&mut PixmapTarget { pixmap: &mut pm }, size);
        for (x, y) in rim {
            assert!(
                (red(&pm, x, y) - half).abs() <= 2,
                "({x},{y}) 应叠一层外框色"
            );
        }
        assert_eq!(red(&pm, 100, 50), bg.r as i32, "内部不动");

        // 悬停按钮出局部帧（前提：确实是局部帧，否则本段测不到叠加问题）。
        let mv = |x, y| {
            crate::event::PointerEvent::single(
                PointerKind::Move,
                Point::new(x, y),
                MouseButton::Left,
            )
        };
        for _ in 0..3 {
            h.on_pointer(mv(10, 10));
            h.render(&mut PixmapTarget { pixmap: &mut pm }, size);
            h.on_pointer(mv(150, 80));
            h.render(&mut PixmapTarget { pixmap: &mut pm }, size);
        }
        let d = h.last_frame_damage();
        assert!(
            d.is_some_and(|d| d.w < 200),
            "前提：最后一帧应是局部帧，实为 {d:?}"
        );
        for (x, y) in rim {
            assert!(
                (red(&pm, x, y) - half).abs() <= 2,
                "局部帧后 ({x},{y}) 外框不对（丢失或叠深）"
            );
        }

        h.set_window_outline(None);
        h.render(&mut PixmapTarget { pixmap: &mut pm }, size);
        for (x, y) in rim {
            assert_eq!(red(&pm, x, y), bg.r as i32, "关掉后 ({x},{y}) 应回到底色");
        }
    }

    /// 分数缩放下外框恰好占最外一圈物理像素：边宽按物理尺寸 / 缩放算，取整后的逻辑尺寸
    /// 会差出零点几个像素，右 / 下边线落到窗外或缩进一像素。
    #[test]
    fn window_outline_hugs_the_physical_edge_at_fractional_scale() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use tiny_skia::Pixmap;

        let theme = Theme::default();
        let bg = theme.palette.bg;
        // 物理尺寸挑了逻辑尺寸向上、向下取整都有的几组（251/1.25 = 200.8，248/1.25 = 198.4，
        // 247/1.5 ≈ 164.7，245/1.5 ≈ 163.3）。
        for (s, pw, ph) in [
            (1.25, 251, 101),
            (1.25, 248, 99),
            (1.5, 247, 97),
            (1.5, 245, 95),
        ] {
            let app = App::new("t", 200, 80)
                .theme(theme.clone())
                .content(Element::col().width(150).height(60));
            let mut h = app.into_handler_for_test();
            h.set_scale(s);
            h.set_window_outline(Some(Color::rgb(0, 0, 0)));
            let mut pm = Pixmap::new(pw, ph).unwrap();
            h.render(
                &mut PixmapTarget { pixmap: &mut pm },
                Size::new(pw as i32, ph as i32),
            );
            let red = |x: u32, y: u32| pm.pixel(x, y).unwrap().red();
            let (mx, my) = (pw / 2, ph / 2);
            for (x, y) in [(pw - 1, my), (mx, ph - 1), (0, my), (mx, 0)] {
                assert_eq!(red(x, y), 0, "{s}x {pw}×{ph}：({x},{y}) 应是外框");
            }
            for (x, y) in [(pw - 2, my), (mx, ph - 2), (1, my), (mx, 1)] {
                assert_eq!(
                    red(x, y),
                    bg.r,
                    "{s}x {pw}×{ph}：({x},{y}) 外框只有 1 物理像素"
                );
            }
        }
    }

    /// 横向滚动条在纵向页面里的触摸路由：横向平移滚横条、竖向平移落到页面；
    /// 横向松手惯性沿横轴滑到头，回弹结束后越界偏移归零。scale 1.5 下验证物理→逻辑换算。
    #[test]
    fn touch_pan_and_fling_follow_the_locked_axis() {
        use crate::platform::AppHandler;
        use crate::render::PixmapTarget;
        use crate::spec::{Axis, ScrollAxis};
        use tiny_skia::Pixmap;

        let mut row = Element::row();
        for _ in 0..8 {
            row = row.child(Element::leaf().width(50).height(30));
        }
        let app = App::new("t", 200, 150).content(
            Element::scroll()
                .width_match()
                .height_match()
                .child(
                    Element::scroll()
                        .scroll_axis(ScrollAxis::Horizontal)
                        .width_match()
                        .height(50)
                        .child(row),
                )
                .child(Element::leaf().width_match().height(400)),
        );
        let mut h = app.into_handler_for_test();
        h.set_scale(1.5);
        let mut pm = Pixmap::new(300, 225).unwrap();
        let mut t = 1_000;
        let mut frame = |h: &mut UiHost, t: &mut u64| {
            *t += 16;
            crate::anim::pin_clock(Some(*t));
            h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(300, 225));
        };
        frame(&mut h, &mut t);
        // 从横条上的一点往上找：先遇到横条，再遇到页面。
        let scrolls: Vec<_> = {
            let mut v = Vec::new();
            let mut cur = h.tree.hit_test(Point::new(40, 20));
            while let Some(id) = cur {
                let n = h.tree.get(id).unwrap();
                if matches!(n.layout, crate::core::Layout::Scroll) {
                    v.push(id);
                }
                cur = n.parent;
            }
            v
        };
        let (strip, page) = (scrolls[0], scrolls[1]);
        let on_strip = Point::new(60, 30); // 物理像素，落在横条上
                                           // 锁轴回落的依据：横条上两个方向都有容器可滚（横条 / 页面），页面空白处只能竖滚。
        let on_page = Point::new(60, 150);
        assert!(h.can_pan(on_strip, Axis::Horizontal) && h.can_pan(on_strip, Axis::Vertical));
        assert!(!h.can_pan(on_page, Axis::Horizontal) && h.can_pan(on_page, Axis::Vertical));
        // 手指左移 30 物理像素 = 20 逻辑像素 → 横条右滚 20。
        assert!(h.on_pan(on_strip, Axis::Horizontal, -30));
        frame(&mut h, &mut t);
        assert_eq!(h.tree.get(strip).unwrap().scroll_x, 20);
        // 竖向平移在横条上：横条不竖滚，交给页面。
        assert!(h.on_pan(on_strip, Axis::Vertical, -30));
        frame(&mut h, &mut t);
        assert_eq!(h.tree.get(page).unwrap().scroll_y, 20);
        assert_eq!(h.tree.get(strip).unwrap().scroll_x, 20, "竖向平移不动横条");
        // 横向快速松手：惯性沿横轴滑到头，回弹后越界偏移归零，页面不动。
        assert!(h.start_fling(on_strip, Axis::Horizontal, -3.0));
        let mut max_over = 0;
        for _ in 0..60 {
            frame(&mut h, &mut t);
            let (sn, pn) = (h.tree.get(strip).unwrap(), h.tree.get(page).unwrap());
            max_over = max_over.max(sn.over_scroll_x.abs());
            assert_eq!((sn.over_scroll, pn.over_scroll), (0, 0), "回弹只写横向偏移");
        }
        assert!(max_over > 0, "撞到右端应有横向回弹");
        crate::anim::pin_clock(None);
        let n = h.tree.get(strip).unwrap();
        assert_eq!(n.scroll_x, n.content_w - n.scroll_view().w, "滑到最右");
        assert_eq!(n.over_scroll_x, 0, "回弹结束归零");
        assert_eq!(h.tree.get(page).unwrap().scroll_y, 20);
    }
}
