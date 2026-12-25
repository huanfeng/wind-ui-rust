//! windui — 轻量跨平台桌面 GUI 框架（Windows：Win32+DirectWrite；macOS：Cocoa+CoreText，开发中）。
//!
//! - 第三方使用指南（API 风格/规范/扩展）：`docs/API_GUIDE.md`
//! - 架构设计：`docs/DESIGN.md`；实施路线图：`docs/ROADMAP.md`

// 图形绘制 API 以标量坐标传参（x,y,w,h,radius,width,paint）是有意设计，放宽该 lint。
#![allow(clippy::too_many_arguments)]

// 单测会直接编译 `examples/` 里的配方源码（见 `app::smooth_wheel_tests`），那里按下游写法
// 引用 `windui::…`，故让本 crate 认得自己的名字。
#[cfg(test)]
extern crate self as windui;

pub mod accessibility;
/// 本 crate 的版本号（取自 `Cargo.toml`），供应用的「关于」页显示所用框架版本。
///
/// 下游读不到依赖的 `Cargo.toml`，`env!("CARGO_PKG_VERSION")` 在应用里展开的是应用自己的
/// 版本，故由框架转发。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod anim;
pub mod app;
pub mod core;
pub mod event;
pub mod geometry;
#[cfg(feature = "i18n")]
pub mod i18n;
#[cfg(not(feature = "i18n"))]
#[path = "i18n_off.rs"]
pub mod i18n;
pub mod icon;
pub mod platform;
pub mod render;
pub mod signal;
pub(crate) mod single_instance;
/// 单实例对外面:启动早期的闸门 [`claim_instance`]。模块其余部分是内部实现。
pub use single_instance::{claim_instance, InstanceRole};
pub mod spec;
pub mod style;
pub(crate) mod sync;
pub mod testing;
pub mod text;
pub mod theme;
pub mod ui;

pub mod prelude {
    pub use crate::accessibility::{
        AccessibilityAction, AccessibilityNode, AccessibilityNodeId, AccessibilityRole,
        AccessibilitySnapshot,
    };
    pub use crate::anim::MotionLevel;
    pub use crate::app::{App, HotkeyHandle, ThemeHandle, Window};
    pub use crate::core::ScrollEdge;
    pub use crate::event::{
        main_window_state, monitors, pointer_mods, request_window_op, window_open, window_rect,
        window_state, ContextMenuTrigger, CursorShape, Hotkey, HotkeyCtx, HotkeyOp, ImeField,
        ImeHints, Key, MenuBarLink, MenuItem, MenuRequest, Mods, Monitor, Preedit, PreeditSpan,
        ToastKind, UnderlineStyle, WindowOp, WindowRequest, WindowState, WindowTarget,
    };
    pub use crate::geometry::{Color, Corners, Insets, Point, Rect, Size};
    #[cfg(feature = "i18n")]
    pub use crate::i18n::{Initial, LocaleHandle, LocaleInfo, Locales};
    pub use crate::icon::{brand_icon, brand_icon_at, IconSource, WindowIcon};
    pub use crate::platform::{
        ActiveRenderer, ImeInterrupt, PickDialog, Renderer, Tray, TrayCtx, TrayHandle,
        TrayMenuItem, TrayOp, WindowCorner, WindowOutline,
    };
    pub use crate::render::image::{Fit, Image, ImageError, VisualState};
    pub use crate::render::{Gradient, PixelSnap, PixmapTarget, RenderTarget};
    pub use crate::signal::{signal, Signal};
    pub use crate::spec::{Align, Axis, Dimension, ScrollAxis};
    pub use crate::style::{Brush, Edges, Role, Shadow, Style};
    pub use crate::sync::Sender;
    pub use crate::theme::{Intent, Len, Palette, TableTheme, Theme};
    // 两个文案宏由 `#[macro_export]` 挂在 crate 根上。这里再导一次，让
    // `use windui::prelude::*;` 之后 `t!` / `tr!` 直接可用——否则下游还得单独写
    // 一行 `use windui::{t, tr};`，而 prelude 的全部意义就是省掉这种行。
    pub use crate::{t, tr};
    // `TabItem` / `TabStyle` 是 `Element::tabs_items` 的参数类型，`ColorPickerOpts` 是
    // `Element::color_picker_opts` 的：构造器在 prelude 里，参数类型却要写一行深路径
    // import，那条路就没人走。`Hsva` 则是取色器对外的颜色模型，业务侧做色相运算时用得上。
    pub use crate::ui::containers::{TabItem, TabOverflow, TabStyle};
    pub use crate::ui::slide_highlight::HighlightSpec;
    pub use crate::ui::split::SplitOpts;
    pub use crate::ui::{
        default_presets, CaretStyle, CheckMenuItem, ColorPickerOpts, CommitMode, DropdownItem,
        Element, Hint, Hsva, ImageContent, ImageView, Link, MenuBarEntry, Para, Presence,
        RichColor, RichDoc, RowRequest, RowSource, SelectionScope, SortKey, SortOrder, SortStyle,
        SpanStyle, TextContent, TextMark, Truncate, WindowButton, WindowButtonKind,
        ROW_CACHE_SEGMENTS, ROW_CHUNK, TABLE_ROW_H,
    };
}
