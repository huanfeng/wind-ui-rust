//! 命令式 Builder：单一 `Element` 类型贯穿所有控件，链式构建后一次性落入 `Tree`。
//!
//! 容器（`col`/`row`/`stack`）与叶子（`leaf`、Phase 2 起的 `label` 等）都返回
//! `Element`，`.child(...)` 接受任意 `Element`，构建时递归插入 arena。

pub mod caret;
pub mod color_picker;
pub mod combo;
pub mod containers;
pub mod dyn_list;
pub mod image;
pub mod inputs;
pub mod link;
pub mod list;
pub mod menubar;
pub mod nav;
pub mod pager;
pub mod presence;
pub mod progress;
pub mod reorder;
pub mod rich;
pub mod row_source;
pub mod segmented;
pub mod select;
pub mod slide_highlight;
pub mod sortable_table;
pub mod split;
pub mod stepper;
mod table_cols;
pub mod text_content;
pub(crate) mod text_fit;
pub mod virtual_list;
pub mod window_buttons;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use crate::anim::{Easing, Transition};
use crate::core::{ClickFn, DropFn, EmptyWidget, EventCtx, Layout, Node, NodeId, Tree, Widget};
use crate::event::{Event, Key, PointerKind};
use crate::geometry::{Color, Corners, Insets, Point, Rect, Size};
use crate::render::image::{Fit, Image, VisualState};
use crate::render::{Canvas, Paint};
use crate::signal::Signal;
use crate::spec::{Align, Axis, Dimension};
use crate::style::{Role, Style};
use crate::text::TextEngine;
use crate::theme::{Intent, IntentColors};

pub use caret::{CaretOpts, CaretState, CaretStyle};
// 只导出外部真正用得上的：`ColorPickerOpts` 是构造器参数、`Hsva` 是对外颜色模型、
// `default_presets` 供在默认色之上增删、`ColorTrigger` 有公开的 `hex_text()` 供 downcast。
// 面板内那四个 widget 的构造器要 crate 私有的 `PickerState`，外部拿到类型名也无事可做。
pub use color_picker::{default_presets, ColorPickerOpts, ColorTrigger, Hsva};
pub use combo::ComboField;
pub use image::{ImageContent, ImageView};
pub use inputs::{
    CheckBox, CheckBoxSize, RadioButton, Slider, Switch, SwitchSize, TextInput, TextMark,
};
pub use link::Link;
pub use list::ListRow;
pub use menubar::{MenuBar, MenuBarEntry};
pub use nav::{AccordionHeader, CollapsibleHeader, ExpandState, NavRow};
pub use pager::page_count;
pub use presence::Presence;
pub use progress::ProgressBar;
pub use reorder::{CommitMode, DragHandle, ReorderList};
pub use rich::{Para, RichColor, RichDoc, RichText, SelectionScope, SpanStyle};
pub use row_source::{RowRequest, RowSource, ROW_CACHE_SEGMENTS, ROW_CHUNK};
pub use segmented::SegmentedControl;
pub use select::{CheckMenu, CheckMenuItem, Dropdown, DropdownItem};
pub use sortable_table::{SortKey, SortStyle};
pub use text_content::TextContent;
pub use virtual_list::TABLE_ROW_H;
pub use window_buttons::{WindowButton, WindowButtonKind};

/// 图标与文字之间的间距（Button 等）。
const ICON_GAP: i32 = 6;
/// 标签页切换时内容横向滑动的距离（逻辑 px）。
const TAB_SLIDE: i32 = 24;

/// 表格单元格内边距（横/纵，px）与可点击单元格高亮圆角。内边距在单元格内部，
/// 使可点击单元格填满整格、hover 高亮覆盖整格（而非仅贴着文字）。
const TABLE_CELL_PAD_X: i32 = 14;
const TABLE_CELL_PAD_Y: i32 = 9;
const TABLE_HEADER_PAD_Y: i32 = 10;

/// 文本溢出时的省略方式。对 [`Label`] 生效（静态文案与绑信号的一并适用）；
/// 配合 `.max_lines(1)` 使用最为常见。
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Truncate {
    #[default]
    None, // 裁剪（默认行为）
    End,    // text…（最常用）
    Start,  // …text
    Middle, // te…xt
}

/// 表格排序方向。与列下标一起构成 [`SortKey`]，配合 [`Element::table_sortable`]
/// 的受控排序状态 `Signal<Option<SortKey>>` 使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    /// 升序（数值从小到大 / 字符串字典序）。
    Asc,
    /// 降序。
    Desc,
}

/// 取出控件里的 `TextInput`：本身就是，或是包着它的 [`combo::ComboField`]。
///
/// text_input 的修饰符（`on_commit` / `on_submit` / `numeric` …）与宿主的
/// `select_when` 都经它找文本框，组合框因此不必把这些修饰符再抄一遍。
pub(crate) fn text_input_of(any: &mut dyn std::any::Any) -> Option<&mut TextInput> {
    if any.is::<TextInput>() {
        return any.downcast_mut::<TextInput>();
    }
    if any.is::<stepper::NumberField>() {
        return any
            .downcast_mut::<stepper::NumberField>()
            .map(|n| n.inner_mut());
    }
    any.downcast_mut::<combo::ComboField>()
        .map(|c| c.inner_mut())
}

/// 文本控件（[`Label`]）前景色：启用取样式解析色；禁用统一降为 `text_disabled`，
/// 使整行（标签 + 说明）随容器禁用一并置灰（控件自身早已响应禁用，此处补齐文字部分）。
///
/// 契约提示：这是框架级语义——禁用子树内的**任何**文本一律置灰，暂无单节点豁免。
/// 若将来出现"禁用整块、但某段说明/警示文字需保持原色"的诉求，可在 `Style` 增设
/// `keep_fg_when_disabled` 之类标志，而非在此处特判。
fn text_fg(enabled: bool, style: &Style, theme: &crate::theme::Theme) -> Color {
    if enabled {
        style.resolved_fg(theme)
    } else {
        theme.palette.text_disabled
    }
}

/// 截断缓存键值：`(键, 截断串, 是否发生了截断)`。键是 [`text_fit::layout_key`]——文案、
/// 宽度、实际字族、字号、字重、斜体、行高、缩放全在里面；少一项，换了那一项（比如主题
/// 默认字族）的固定宽单行 Label 就会沿用旧字体算出的截断串。
type TruncCacheEntry = (u64, String, bool);

/// 文本叶子控件。
///
/// 文案是 [`TextContent`]：传 `&str`/`String` 得到固定文案，传 `Signal<String>` 则文案
/// 随信号变化（旧名 `DynLabel` 即此情形，已并入本类型）。
pub struct Label {
    text: TextContent,
    /// 最大显示行数；超出部分按 `truncate` 处理（`None` = 不限）。
    pub max_lines: Option<usize>,
    /// 溢出省略方式（仅 `max_lines = Some(1)` 单行时精确截断；多行仅高度裁剪）。
    pub truncate: Truncate,
    /// 截断结果缓存，见 [`TruncCacheEntry`]。
    /// 文案进缓存键是为绑了信号的 Label：它的文案会变，不入 key 就会一直画上一次的截断串。
    trunc_cache: RefCell<Option<TruncCacheEntry>>,
    /// 多行限行下文本是否溢出（排版高度超过 `max_lines` 封顶值），measure 期记下。
    ///
    /// 单行截断在 paint 期精确算（还要拼省略号），多行则只做高度裁剪、不重排文本，
    /// 故它的"截没截"只能在 measure 那一刻比出来——那里恰好已经有完整排版高度与封顶值。
    multiline_overflow: Cell<bool>,
    /// 不限行时折行溢出 bounds 的裁剪判定（自带排版缓存）。
    overflow: text_fit::WrapClip,
}

impl Label {
    pub fn new(text: impl Into<TextContent>) -> Self {
        Self {
            text: text.into(),
            max_lines: None,
            truncate: Truncate::None,
            trunc_cache: RefCell::new(None),
            multiline_overflow: Cell::new(false),
            overflow: text_fit::WrapClip::default(),
        }
    }
}

impl Widget for Label {
    fn accessibility_role(&self) -> Option<crate::accessibility::AccessibilityRole> {
        Some(crate::accessibility::AccessibilityRole::Text)
    }
    fn accessibility_name(&self) -> Option<String> {
        Some(self.text.resolve().into_owned())
    }
    fn measure(&self, avail: Size, style: &Style, text: &mut dyn TextEngine) -> Size {
        // 绑了信号时这里现取当前值——文案变化因此**自然改变测量宽度**，无需控件自己
        // 比对版本号：写信号已经把本帧顶成整窗帧（见 `Signal` 的失效通道），而整窗帧
        // 必先 `layout_root` 重新 measure。
        let s = self.text.resolve();
        // 在可用宽度内换行：宽度受限时折行，宽松时单行。
        // 已知限制：换行准确仅保证于显式宽度的 Label（width/width_match/weight）；
        // 纯 Wrap 宽度的多行 Label，draw 会在收敛后的窄宽重新换行，可能与 measure 行数不符。
        let max_w = if avail.w > 0 {
            Some(avail.w as f32)
        } else {
            None
        };
        let full = text.measure(&s, &crate::text::TextStyle::of(style), max_w);
        if let Some(max_n) = self.max_lines {
            let line_h = text
                .measure("Ay", &crate::text::TextStyle::of(style), None)
                .h
                .max(1);
            let cap = max_n as i32 * line_h;
            // 排版高度超过封顶值 = 有内容被裁掉。记在这里而不是 paint 期：多行路径只做
            // 高度裁剪、不重排文本，paint 拿不到"完整排版有多高"这个数。
            self.multiline_overflow.set(full.h > cap);
            Size::new(full.w, full.h.min(cap))
        } else {
            self.multiline_overflow.set(false);
            full
        }
    }
    fn paint(
        &self,
        bounds: Rect,
        content: Rect,
        _focused: bool,
        enabled: bool,
        canvas: &mut dyn Canvas,
        style: &Style,
    ) {
        let s = self.text.resolve();
        // 文字属性打包传递：字重与行高随 `Style` 自动带上，不必在每个调用点重列。
        let ts = &crate::text::TextStyle::of(style);
        // 禁用态：文字降为 text_disabled，使整行（含标签/说明）随容器禁用统一置灰。
        let fg = text_fg(enabled, style, &crate::theme::current());

        // max_lines：计算限高矩形；DirectWrite 高度始终为 f32::MAX，必须用 clip_rect 裁剪。
        let (paint_rect, need_clip) = if let Some(max_n) = self.max_lines {
            let line_h = canvas.measure_text("Ay", ts).h.max(1);
            let clipped = Rect::new(
                content.x,
                content.y,
                content.w,
                content.h.min(max_n as i32 * line_h),
            );
            (clipped, true)
        } else {
            (content, false)
        };
        // 不限行而折行后画出 bounds：裁回自身。不裁则多出的行落在下方兄弟节点上——
        // 整窗帧里被后画的兄弟盖住，局部重绘时却只重画脏节点而露出来，同一屏时有时无。
        // 局部重绘的前提就是节点视觉不出 bounds（见 `DamageReq`）。
        // 以 bounds 而非 content 为界：padding 本属自身，留给字形外沿与末行下伸部。
        let overflow_clip = if need_clip {
            None
        } else {
            self.overflow.clip_rect(&s, canvas, ts, content, bounds)
        };

        if need_clip {
            canvas.save();
            canvas.clip_rect(paint_rect);
        } else if let Some(r) = overflow_clip {
            canvas.save();
            canvas.clip_rect(r);
        }

        // 单行省略（max_lines = 1 且配置了截断模式）。
        if self.truncate != Truncate::None && self.max_lines == Some(1) && !s.is_empty() {
            let key = text_fit::layout_key(&s, content.w, ts, canvas.dpi_scale());
            let cached: Option<(String, bool)> = {
                let c = self.trunc_cache.borrow();
                c.as_ref()
                    .filter(|(k, _, _)| *k == key)
                    .map(|(_, out, t)| (out.clone(), *t))
            };
            let (text_str, _truncated) = if let Some(hit) = cached {
                hit
            } else {
                let (out, t) =
                    text_fit::truncate_to_width(&s, canvas, ts, content.w, self.truncate);
                *self.trunc_cache.borrow_mut() = Some((key, out.clone(), t));
                (out, t)
            };
            canvas.draw_text(&text_str, paint_rect, fg, style.text_align, ts);
        } else {
            canvas.draw_text(&s, paint_rect, fg, style.text_align, ts);
        }

        if need_clip || overflow_clip.is_some() {
            canvas.restore();
        }
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
    fn display_text(&self) -> Option<String> {
        Some(self.text.resolve().into_owned())
    }
    fn text_truncated(&self) -> Option<bool> {
        // 不限行时交回 None 表示"这个问题对我不适用"。固定高度配多行文本时 paint 也会
        // 裁，但那只是不让字画出 bounds 的视觉兜底，不算截断语义——报 Some 会让宿主拿
        // 它门控 tooltip，普通 Label 配的提示就弹不出来了。
        let max_n = self.max_lines?;
        // 单行 + 省略模式：paint 期按实际宽度精确算过（还拼了省略号），读那份缓存。
        if max_n == 1 && self.truncate != Truncate::None {
            return Some(
                self.trunc_cache
                    .borrow()
                    .as_ref()
                    .map(|(_, _, t)| *t)
                    .unwrap_or(false),
            );
        }
        // 其余限行情形（多行，或单行但只裁不加省略号）：看 measure 期比出的高度溢出。
        Some(self.multiline_overflow.get())
    }
}

/// 旧名：绑定 `Signal<String>` 的只读文本控件。已并入 [`Label`]——文案的动态性现在
/// 由字段类型 [`TextContent`] 承担，不再需要一个孪生 widget 类型。
#[deprecated(
    since = "0.12.0",
    note = "并入 `Label`：`Label::new(signal)` 与旧 `DynLabel::new(signal)` 等价，且 max_lines()/truncate() 等修饰符不再需要按两种类型分别 downcast"
)]
pub type DynLabel = Label;

/// 按钮三态。
#[derive(PartialEq, Eq, Clone, Copy)]
enum BtnState {
    Normal,
    Hover,
    Press,
}

/// 按钮尺寸变体：内边距大小。默认 `Medium`；`Small` 用于密集工具栏（添加/导入/导出等）。
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum ButtonSize {
    Small,
    Medium,
}

impl ButtonSize {
    /// `(横向总内边距, 纵向最小总内边距, 高度下限)`（px）。
    ///
    /// 高度取 `max(高度下限, 文字高 + 纵向最小内边距)`：默认字号下落在主题的
    /// `control_h` / `control_h_sm`，与输入框、下拉框同高；字号调大时随文字自然增高。
    fn metrics(self, m: &crate::theme::Metrics, font: f32) -> (i32, i32, i32) {
        match self {
            ButtonSize::Small => (2 * m.space_md, 6, m.control_h_sm),
            // 下限与输入框、下拉框同一个公式：任何字号下都与它们等高。纵向留白取 4 只防
            // 极端字号溢出——按"实测行高 + 10"算的话，真实字体（行高 ≈ 1.4× 字号）下
            // 大字号的按钮会比输入框高出几像素。
            ButtonSize::Medium => (2 * m.space_lg, 4, m.control_height(font)),
        }
    }
}

/// 交互按钮：hover/press 三态 + 点击/回车回调。颜色取自当前主题。
/// 可选前置图标（`ImageContent`），证明"其它控件低成本嵌入图片"的 pattern。
/// 禁用态由核心层统一管理（`Element::enabled/disabled`）：禁用时核心拦事件、跳 Tab，
/// 并把启用态传入 paint，按钮据此置灰。
pub struct Button {
    label: TextContent,
    icon: Option<ImageContent>,
    state: BtnState,
    on_click: Option<ClickFn>,
    /// 背景色补间（hover/press 淡入淡出）。retarget-in-paint；首帧靠 `primed` 直接落定。
    bg_anim: Cell<Transition<Color>>,
    primed: Cell<bool>,
    /// 语义意图色（默认 Primary=accent，现有代码零改动）。
    intent: Intent,
    /// 尺寸变体（默认 Medium）。
    size: ButtonSize,
    /// 填充变体（默认 Solid 实心；Outline 描边）。
    variant: ButtonVariant,
    /// 折行溢出 bounds 时的裁剪判定（自带排版缓存）。
    overflow: text_fit::WrapClip,
}

/// 按钮填充变体：实心或描边（透明底 + 意图色边框/文字）。
/// `OutlineSoft`：柔和描边——静默态中性灰边（`palette.border`，与 dropdown/输入框
/// 的 field 边框同源）+ 意图色文字；hover/press 边框转意图主色（同 field 控件的
/// hover 反馈）。适合成排次级按钮（全蓝描边过于喧闹时）。
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum ButtonVariant {
    Solid,
    Outline,
    OutlineSoft,
}

impl Button {
    pub fn new(label: impl Into<TextContent>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            state: BtnState::Normal,
            on_click: None,
            bg_anim: Cell::new(Transition::new(Color::rgba(0, 0, 0, 0))),
            primed: Cell::new(false),
            intent: Intent::Primary,
            size: ButtonSize::Medium,
            variant: ButtonVariant::Solid,
            overflow: Default::default(),
        }
    }

    /// 设置前置图标（供 Builder 的 `.icon_*()` 调用）。
    pub fn set_icon(&mut self, icon: ImageContent) {
        self.icon = Some(icon);
    }

    /// 设置语义意图色（供 Builder 的 `.intent()/.danger()/.neutral()/.accent()` 调用）。
    pub fn set_intent(&mut self, intent: Intent) {
        self.intent = intent;
    }

    /// 设置填充变体（供 Builder 的 `.outline()` 调用）。
    pub fn set_variant(&mut self, variant: ButtonVariant) {
        self.variant = variant;
    }

    /// 把内部三态 + 核心传入的启用态映射为通用视觉状态（供图标调制）。
    fn visual_state(&self, enabled: bool) -> VisualState {
        if !enabled {
            return VisualState::Disabled;
        }
        match self.state {
            BtnState::Normal => VisualState::Normal,
            BtnState::Hover => VisualState::Hover,
            BtnState::Press => VisualState::Pressed,
        }
    }
}

impl Widget for Button {
    fn frame_corner(&self, _bounds: Rect) -> Option<f32> {
        let th = crate::theme::current();
        Some(th.button.corner(&th.metrics))
    }
    fn accessibility_role(&self) -> Option<crate::accessibility::AccessibilityRole> {
        Some(crate::accessibility::AccessibilityRole::Button)
    }
    fn accessibility_name(&self) -> Option<String> {
        Some(self.label.resolve().into_owned())
    }
    fn measure(&self, _avail: Size, style: &Style, text: &mut dyn TextEngine) -> Size {
        // 绑了信号的按钮在这里现取当前文案，故换字必然改变按钮宽度——点击已把本帧
        // 顶成整窗帧（`DamageReq::Layout`），整窗帧必先 layout_root 重新 measure。
        let s = text.measure(
            self.label.resolve().as_ref(),
            &crate::text::TextStyle::of(style),
            None,
        );
        // 图标为正方形，边长取文字高度；加图标宽 + 间距。
        let icon_extra = if self.icon.is_some() {
            s.h + ICON_GAP
        } else {
            0
        };
        let (pad_w, pad_h, min_h) = self
            .size
            .metrics(&crate::theme::current().metrics, style.font_size());
        // 高度以下限为准（理由见 `ButtonSize::metrics`）；`s.h + pad_h` 只在下限装不下文字时起作用。
        Size::new(s.w + pad_w + icon_extra, min_h.max(s.h + pad_h))
    }
    fn paint(
        &self,
        bounds: Rect,
        _content: Rect,
        _focused: bool,
        enabled: bool,
        canvas: &mut dyn Canvas,
        style: &Style,
    ) {
        let label = self.label.resolve();
        let t = crate::theme::current();
        let (pal, bt) = (&t.palette, &t.button);
        let vstate = self.visual_state(enabled);
        // intent 解析：Primary 走 ButtonTheme（保持全局换肤 + style.bg 单点覆盖），其余由 palette 派生。
        let is_primary = matches!(self.intent, Intent::Primary);
        let is_outline = matches!(
            self.variant,
            ButtonVariant::Outline | ButtonVariant::OutlineSoft
        );
        let ic = if is_primary {
            IntentColors {
                bg: bt.bg(pal),
                hover: bt.hover(pal),
                active: bt.active(pal),
                fg: bt.fg(pal),
            }
        } else {
            self.intent.colors(pal)
        };
        // Outline 的文字/描边色（hover 淡叠层也取它）：
        // - Primary 用 `accent_text`——它是"强调色当前景"的那一档，暗色主题下比 accent 亮；
        // - Neutral 的填充色是文字色的半透明叠层，当线条/文字太淡，改用 text_muted；
        // - 其余意图用意图主色（红/绿/琥珀/自定义）。
        let outline_col = match self.intent {
            Intent::Primary => pal.accent_text(),
            Intent::Neutral => pal.text_muted,
            _ => ic.bg,
        };
        // 背景：
        // - Outline：透明底，hover/press 用意图色的淡色叠层（禁用恒透明）。
        // - Solid：禁用用置灰底；Primary 下 style.bg 单点覆盖优先；否则按三态取 intent 色。
        let target = if is_outline {
            match vstate {
                VisualState::Disabled => Color::TRANSPARENT,
                _ => match self.state {
                    BtnState::Normal => Color::TRANSPARENT,
                    BtnState::Hover => outline_col.scale_alpha(0.10),
                    BtnState::Press => outline_col.scale_alpha(0.18),
                },
            }
        } else {
            match vstate {
                VisualState::Disabled => bt.disabled(pal),
                _ => match &style.bg {
                    Some(bc) if is_primary => bc.solid_color(&t),
                    _ => match self.state {
                        BtnState::Normal => ic.bg,
                        BtnState::Hover => ic.hover,
                        BtnState::Press => ic.active,
                    },
                },
            }
        };
        // 背景色补间：首帧直接落定（构造期无主题色），其后状态变化淡入淡出。
        let mut anim = self.bg_anim.get();
        if !self.primed.get() {
            anim = Transition::new(target);
            self.primed.set(true);
        } else if anim.target() != target {
            anim.retarget(target, t.anim.fast(), Easing::EaseOut);
        }
        let color = anim.animate();
        self.bg_anim.set(anim);
        // 文字色：禁用用 text_disabled；Outline 用意图主色（蓝/红/灰）作文字；
        // 显式 .fg(color) 覆盖优先；显式 .fg_role(非默认角色) 次之；否则填充按钮用意图对比
        // 前景 ic.fg（on_accent，跟随主题，保证蓝底白字）。
        // 注：Style::default() 的 fg_role 为 Some(Role::Text)（为让 Label/CheckBox 等跟随主题），
        // 填充按钮须把这个「默认角色」视作未覆盖、回落到 ic.fg，否则蓝底会被刷成深色文字。
        let fg = if vstate == VisualState::Disabled {
            pal.text_disabled
        } else if is_outline {
            outline_col
        } else if style.fg_role.is_none() {
            style.fg
        } else if style.fg_role != Some(Role::Text) {
            style.resolved_fg(&t)
        } else {
            ic.fg
        };
        // 每节点 corner 覆盖优先（>0），否则用主题。
        let r = if style.corner_radius > 0.0 {
            style.corner_radius
        } else {
            bt.corner(&t.metrics)
        };
        canvas.fill_round_rect(
            bounds.x as f32,
            bounds.y as f32,
            bounds.w as f32,
            bounds.h as f32,
            r,
            &Paint::fill(color),
        );
        // Outline：描边（意图主色；禁用用置灰边）。绘于填充之上、内容之下。
        // OutlineSoft：静默态中性灰边（track，比卡片 border 深一档、清晰可辨），
        // hover/press 转意图主色反馈；禁用边降为 border（最浅）——保证「正常态边框
        // 深于禁用态」的层级不反转（text_disabled 比 border/track 深，不能作禁用边）。
        if is_outline {
            let is_soft = self.variant == ButtonVariant::OutlineSoft;
            let border = if vstate == VisualState::Disabled {
                if is_soft {
                    pal.border
                } else {
                    pal.text_disabled
                }
            } else if is_soft && self.state == BtnState::Normal {
                pal.track
            } else {
                outline_col
            };
            let bw = t.metrics.border_width.to_logical(canvas.dpi_scale());
            canvas.stroke_round_rect(
                bounds.x as f32,
                bounds.y as f32,
                bounds.w as f32,
                bounds.h as f32,
                r,
                bw,
                &Paint::fill(border),
            );
        }
        // 无图标：文字整体居中（原行为）。钉了尺寸的按钮配长文案会折行，折出 bounds
        // 的部分裁回（与 Label 同一套判据）。
        let Some(icon) = self.icon.as_ref() else {
            self.overflow.draw_text(
                canvas,
                label.as_ref(),
                bounds,
                bounds,
                fg,
                Align::Center,
                &crate::text::TextStyle::of(style),
            );
            return;
        };
        // 有图标：图标 + 文字作为整体水平居中，图标在左、垂直居中。
        let ts = canvas.measure_text(label.as_ref(), &crate::text::TextStyle::of(style));
        let ih = ts.h; // 图标正方形边长 = 文字高
        let total_w = ih + ICON_GAP + ts.w;
        let start_x = bounds.x + ((bounds.w - total_w) / 2).max(0);
        let icon_y = bounds.y + ((bounds.h - ih) / 2).max(0);
        // 按钮窄于"图标 + 文字"：单字或断不开的词测出来仍是单行，WrapClip 不会裁，图标
        // 本身也可能越界——整块内容先裁到 bounds。放得下时不裁（clip 有成本）。
        let squeezed = total_w + 2 > bounds.w;
        if squeezed {
            canvas.save();
            canvas.clip_rect(bounds);
        }
        // 图标圆角不跟随按钮圆角（按钮圆角作用于整框）；图标默认直角，由其自身 fit 决定。
        let icon_style = Style {
            corner_radius: 0.0,
            ..style.clone()
        };
        icon.paint_into(
            Rect::new(start_x, icon_y, ih, ih),
            canvas,
            &icon_style,
            vstate,
        );
        // 文字紧随图标右侧，垂直方向交给 draw_text 居中。宽度钳到按钮右沿：按钮被钉窄
        // 时单行实测宽放不下，不钳就横向画出 bounds；钳窄后折行再由 WrapClip 兜住纵向。
        let text_x = start_x + ih + ICON_GAP;
        let text_w = (ts.w + 2).min(bounds.right() - text_x).max(0);
        let text_rect = Rect::new(text_x, bounds.y, text_w, bounds.h);
        self.overflow.draw_text(
            canvas,
            label.as_ref(),
            text_rect,
            bounds,
            fg,
            Align::Start,
            &crate::text::TextStyle::of(style),
        );
        if squeezed {
            canvas.restore();
        }
    }
    fn on_event(&mut self, ctx: &mut EventCtx, ev: &Event) -> bool {
        // 禁用由核心层统一拦截（call_on_event 不会派发到禁用节点），此处无需判断。
        match ev {
            Event::Pointer(p) => match p.kind {
                PointerKind::Enter => {
                    if self.state == BtnState::Normal {
                        self.state = BtnState::Hover;
                        ctx.mark_dirty();
                    }
                    true
                }
                PointerKind::Leave => {
                    if self.state != BtnState::Press {
                        self.state = BtnState::Normal;
                        ctx.mark_dirty();
                    }
                    true
                }
                PointerKind::Down => {
                    self.state = BtnState::Press;
                    ctx.capture();
                    ctx.request_focus();
                    ctx.mark_dirty();
                    true
                }
                PointerKind::Up => {
                    let was_press = self.state == BtnState::Press;
                    let inside = ctx.bounds().contains(p.pos);
                    self.state = if inside {
                        BtnState::Hover
                    } else {
                        BtnState::Normal
                    };
                    ctx.release_capture();
                    ctx.mark_dirty();
                    if was_press && inside {
                        if let Some(cb) = self.on_click.as_mut() {
                            cb(ctx);
                        }
                    }
                    true
                }
                _ => false,
            },
            Event::Key(k) => {
                // `!k.ctrl`：Ctrl+Enter 是应用级的「提交」通道（见 `TextInput` 里多行
                // Enter 那条臂），焦点恰好停在某个按钮上时不该被它吃掉——否则「填完表
                // 按 Ctrl+Enter 提交」会变成「触发焦点所在的取消/粘贴按钮」。按钮的
                // 激活键是裸 Enter 与空格，加了修饰键本就不是激活语义。
                if k.pressed && !k.ctrl && (k.key == Key::Enter || k.key == Key::Space) {
                    if let Some(cb) = self.on_click.as_mut() {
                        cb(ctx);
                    }
                    ctx.mark_dirty();
                    true
                } else {
                    false
                }
            }
        }
    }
    fn focusable(&self) -> bool {
        // 禁用按钮的 Tab 跳过由核心层 collect_focusable 统一处理。
        true
    }
    fn take_click(&mut self, f: ClickFn) {
        self.on_click = Some(f);
    }
    fn reset_interaction(&mut self) {
        self.state = BtnState::Normal;
        self.primed.set(false); // 下次显示瞬时落定背景色，不回放旧的 hover/press
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

/// 控件构建器。可表达容器或叶子。
pub struct Element {
    width: Dimension,
    height: Dimension,
    /// 最小宽度下界（None=无）：配合 Wrap 宽实现自适应但不小于该值，见 [`Element::min_width`]。
    min_width: Option<i32>,
    max_width: Option<i32>,
    /// 最大高度上界（None=无）：配合 Wrap 高实现"短则收缩、长则封顶"，见 [`Element::max_height`]。
    max_height: Option<i32>,
    padding: Insets,
    margin: Insets,
    align: Option<Align>,
    /// 纵轴对齐覆盖（仅 stack），见 [`Element::align_xy`]。
    align_v: Option<Align>,
    weight: Option<f32>,
    layout: Layout,
    style: Style,
    widget: Box<dyn Widget>,
    /// 是否已挂过真正的 widget（`base` 里那个 `EmptyWidget` 占位不算）。
    /// 用独立标志而非"探测 widget 是不是空"，是因为后者只能靠 `as_any_mut()`
    /// 这类可选实现来猜——自定义 widget 不实现它就漏判。
    has_widget: bool,
    children: Vec<Element>,
    visible: bool,
    vis_signal: Option<Signal<bool>>,
    vis_cond: Option<Box<dyn Fn() -> bool>>,
    /// 运行期权重，见 [`Element::weight_when`]。
    weight_fn: Option<Box<dyn Fn() -> f32>>,
    place: Option<crate::core::Placement>,
    clip_children: bool,
    /// 按自身圆角外形裁子树，见 [`Element::clip`]。
    clip_outline: bool,
    /// 先于普通兄弟受测、后于它们绘制（见 `Node::raised`）。crate 内部用（列宽手柄）。
    raised: bool,
    scroll_axis: crate::spec::ScrollAxis,
    click: Option<ClickFn>,
    blur: Option<ClickFn>,
    on_drop: Option<DropFn>,
    /// 滚动容器的跟随底部 / 头部锚定 / 边缘回调（见 [`Element::stick_to_bottom`] 等）。
    scroll_ext: Option<Box<crate::core::ScrollExt>>,
    context_menu: Option<crate::core::MenuFn>,
    window_drag: bool,
    /// 声明式初始焦点（见 [`Element::autofocus`]）。
    autofocus: Option<crate::core::Autofocus>,
    /// 定向送焦点（见 [`Element::focus_when`] / [`Element::select_when`]）：触发信号与
    /// 兑现时对选区做什么。
    focus_when: Option<(Signal<u64>, crate::core::FocusSelect)>,
    /// 滚进可视区的触发信号（见 [`Element::reveal_when`]）。
    reveal_when: Option<Signal<u64>>,
    focusable: Option<bool>,
    enabled_static: bool,
    enabled: Option<Signal<bool>>,
    en_cond: Option<Box<dyn Fn() -> bool>>,
    tooltip: Option<TextContent>,
    cursor: Option<crate::event::CursorShape>,
    /// 注册为响应式节点：build 后自动调用 `Tree::register_reactive`，
    /// 框架在每次 layout 前向其 widget 调用 `on_update`。
    reactive: bool,
    /// 锚定浮层的展开信号（见 [`Node::overlay`]）。由 [`Element::popup`] 设置。
    overlay: Option<Signal<bool>>,
    /// 见 [`Node::overlay_swallow`]。由 [`Element::dismiss_swallows_click`] 设置。
    dismiss_swallow: bool,
    /// 交互式提示锚点标记（见 [`Element::hint`]）。
    hint: bool,
    /// 浮层摆在锚点右侧（见 [`Node::overlay_right`]），`hint` 面板用。
    overlay_right: bool,
    presence: Option<presence::Presence>,
    /// 进出场滑动方向（标签页切换用）：显隐翻转时问一次，返回滑动量的符号。
    presence_dir: Option<Rc<dyn Fn(bool) -> i32>>,
    animate_height: bool,
    bg_cond: Option<Box<dyn Fn() -> Color>>,
    opacity_cond: Option<Box<dyn Fn() -> f32>>,
    animate_style: bool,
    animate_layout: bool,
    slide_highlight: bool,
    slide_target: Option<Box<dyn Fn() -> Option<slide_highlight::HighlightSpec>>>,
}

impl Element {
    fn base(layout: Layout) -> Self {
        Self {
            width: Dimension::Wrap,
            height: Dimension::Wrap,
            min_width: None,
            max_width: None,
            max_height: None,
            padding: Insets::default(),
            margin: Insets::default(),
            align: None,
            align_v: None,
            weight: None,
            layout,
            style: Style::default(),
            widget: Box::new(EmptyWidget),
            has_widget: false,
            children: Vec::new(),
            visible: true,
            vis_signal: None,
            vis_cond: None,
            weight_fn: None,
            place: None,
            clip_children: false,
            clip_outline: false,
            raised: false,
            scroll_axis: crate::spec::ScrollAxis::Vertical,
            click: None,
            blur: None,
            on_drop: None,
            scroll_ext: None,
            context_menu: None,
            window_drag: false,
            autofocus: None,
            focus_when: None,
            reveal_when: None,
            focusable: None,
            enabled_static: true,
            enabled: None,
            en_cond: None,
            tooltip: None,
            cursor: None,
            reactive: false,
            overlay: None,
            dismiss_swallow: false,
            hint: false,
            overlay_right: false,
            presence: None,
            presence_dir: None,
            animate_height: false,
            bg_cond: None,
            opacity_cond: None,
            animate_style: false,
            animate_layout: false,
            slide_highlight: false,
            slide_target: None,
        }
    }

    /// 垂直线性容器。
    pub fn col() -> Self {
        Self::base(Layout::Linear {
            axis: Axis::Vertical,
            spacing: 0,
            cross: Align::Start,
        })
    }
    /// 水平线性容器。
    pub fn row() -> Self {
        Self::base(Layout::Linear {
            axis: Axis::Horizontal,
            spacing: 0,
            cross: Align::Start,
        })
    }
    /// **带默认间距的横排**：子项间距取主题 `metrics.space_sm`（默认 8），纵向居中。
    ///
    /// 拼按钮组、图标 + 文字、标签 + 徽章这类"一排小东西"的日常写法——不设任何参数就是
    /// 主流的间距。需要精确控制（贴紧、自定间距、顶对齐）时用 [`row`](Self::row)，
    /// 它默认间距 0、顶对齐，是不带任何主张的原语。两者可以随意混用，后链的
    /// `.spacing(..)` / `.cross(..)` 照常覆盖。
    ///
    /// ```
    /// use windui::prelude::*;
    /// let actions = Element::hstack()
    ///     .child(Element::button("保存"))
    ///     .child(Element::button("取消").neutral());
    /// ```
    pub fn hstack() -> Self {
        let m = &crate::theme::current().metrics;
        Self::row().spacing(m.space_sm).cross(Align::Center)
    }
    /// **带默认间距的竖排**：子项间距取主题 `metrics.space_md`（默认 12），左对齐。
    ///
    /// 页面里一块接一块地往下排（标题、说明、表单、按钮行）时的日常写法；与
    /// [`hstack`](Self::hstack) 成对。不带主张的原语是 [`col`](Self::col)（间距 0）。
    pub fn vstack() -> Self {
        let m = &crate::theme::current().metrics;
        Self::col().spacing(m.space_md)
    }
    /// 横向流式容器：子节点从左往右排，放不下就折到下一行；行内默认纵向居中。
    /// 用 [`Element::spacing`] 设同行间距、[`Element::run_spacing`] 设行间距。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// Element::flow()
    ///     .width_match()
    ///     .spacing(6)
    ///     .run_spacing(4)
    ///     .child(Element::badge("APK"))
    ///     .child(Element::badge("v2 · v3"));
    /// ```
    pub fn flow() -> Self {
        Self::base(Layout::Flow {
            spacing: 0,
            run_spacing: 0,
            cross: Align::Center,
        })
    }
    /// 叠层容器（FrameLayout）。
    pub fn stack() -> Self {
        Self::base(Layout::Frame)
    }
    /// 叶子（无子布局）。配合 `.bg()` + 固定尺寸即为色块。
    pub fn leaf() -> Self {
        Self::base(Layout::None)
    }

    /// 文本标签。
    ///
    /// 文案收 [`TextContent`]：传 `&str`/`String` 是固定文案，传 `Signal<String>` 则
    /// 文案随信号变化（写信号即换字，连宽度一并重新测量）。
    ///
    /// ```
    /// use windui::prelude::*;
    /// let status = signal(String::from("就绪"));
    /// let ui = Element::label(status);
    /// status.set(String::from("同步中…")); // 下一帧显示新文案
    /// ```
    pub fn label(text: impl Into<TextContent>) -> Self {
        Self::base(Layout::None).widget(Label::new(text))
    }

    /// 动态标签（绑定 `Signal<String>`，只读显示）。
    ///
    /// 等价于 `Element::label(signal)`——自 [`TextContent`] 起，所有收文案的构造器都
    /// 直接接受 `Signal<String>`，本构造器只是它出现之前就存在的显式写法，保留不动。
    pub fn label_signal(text: Signal<String>) -> Self {
        Self::label(text)
    }

    /// 改名为 [`Element::label_signal`]。
    #[deprecated(
        since = "0.12.0",
        note = "改名为 `label_signal`：参数早已是 Signal，`_rc` 是 Rc 时代的化石，会让人以为要传 Rc 而绕开它"
    )]
    pub fn label_rc(text: Signal<String>) -> Self {
        Self::label_signal(text)
    }

    /// 胶囊徽章/标签（如版本号 `v0.0.0-alpha`、状态 `新`）：小字号 + pill 圆角 +
    /// 意图色淡底 + 意图色文字。默认 Primary（强调色）。颜色在构造期据当前主题解析。
    pub fn badge(text: impl Into<TextContent>) -> Self {
        Self::badge_intent(text, Intent::Primary)
    }

    /// 指定语义意图的徽章（Primary=强调蓝 / Neutral=灰 / Danger=红 / Custom=自定义基色）。
    /// 内置三意图的颜色走主题角色延迟解析（运行期换主题自动跟随）；
    /// `Custom` 为调用方给定的固定基色，本就不随主题——要随主题请传
    /// [`Intent::CustomRole`]。
    pub fn badge_intent(text: impl Into<TextContent>, intent: Intent) -> Self {
        use crate::style::Role;
        let shell = Element::row()
            .cross(Align::Center)
            .padding_xy(9, 3)
            .corner(999.0);
        let label = Element::label(text)
            .font_size(crate::theme::current().metrics.font_xs)
            .font_weight(600);
        match intent {
            Intent::Primary => shell
                .bg_role_alpha(Role::Accent, 0.15)
                .child(label.fg_role(Role::AccentText)),
            // Neutral 前景用 text_muted（够深可读）——不能用浅灰 border 当字色，
            // 灰字灰底几乎看不清（badge_colors 已修过的同一个坑，此处对齐）。
            Intent::Neutral => shell
                .bg_role_alpha(Role::TextMuted, 0.15)
                .child(label.fg_role(Role::TextMuted)),
            Intent::Danger => shell
                .bg_role_alpha(Role::Danger, 0.15)
                .child(label.fg_role(Role::Danger)),
            Intent::Success => shell
                .bg_role_alpha(Role::Success, 0.15)
                .child(label.fg_role(Role::Success)),
            Intent::Warning => shell
                .bg_role_alpha(Role::Warning, 0.15)
                .child(label.fg_role(Role::Warning)),
            Intent::Custom(c) => shell.bg(c.scale_alpha(0.15)).child(label.fg(c)),
            // CustomRole 跟内置意图同路：淡底与前景都走角色延迟解析，故也跟随换主题。
            Intent::CustomRole(r) => shell.bg_role_alpha(r, 0.15).child(label.fg_role(r)),
        }
    }

    /// Label 专属配置入口。静态文案与信号绑定的 label 现已是同一个 widget 类型，
    /// 故只需一次 downcast（合并前要先试 `Label` 再试 `DynLabel`）。
    #[track_caller]
    fn config_label(mut self, f: impl FnOnce(&mut Label)) -> Self {
        if let Some(a) = self.widget.as_any_mut() {
            if let Some(l) = a.downcast_mut::<Label>() {
                f(l);
                return self;
            }
        }
        debug_assert!(
            false,
            "max_lines()/truncate() 只能用于 Element::label(..) / label_signal(..)"
        );
        self
    }

    /// 限制显示行数（超出高度裁剪；配合 `.truncate()` 可在末行加省略号）。
    /// 静态文案与绑信号的 label 一并适用。
    #[track_caller]
    pub fn max_lines(self, n: usize) -> Self {
        self.config_label(|l| l.max_lines = Some(n))
    }

    /// 文本溢出省略方式（`max_lines(1)` 时精确截断，多行仅高度裁剪）。
    /// 静态文案与绑信号的 label 一并适用。
    #[track_caller]
    pub fn truncate(self, mode: Truncate) -> Self {
        self.config_label(|l| l.truncate = mode)
    }

    /// 交互按钮。配合 `.on_click(...)` 设置回调。
    ///
    /// 文案收 [`TextContent`]：传 `Signal<String>` 即得"切换类按钮"（播放/暂停、
    /// 展开/收起、隐藏已完成/显示全部），点击时改信号，按钮上的字与按钮宽度一起更新。
    ///
    /// ```
    /// use windui::prelude::*;
    /// let playing = signal(false);
    /// let caption = signal(String::from("播放"));
    /// let btn = Element::button(caption).on_click(move |_| {
    ///     let next = !playing.get();
    ///     playing.set(next);
    ///     caption.set(String::from(if next { "暂停" } else { "播放" }));
    /// });
    /// ```
    pub fn button(label: impl Into<TextContent>) -> Self {
        Self::base(Layout::None).widget(Button::new(label))
    }

    /// 纯图标按钮（字形）：无文字、方形、hover/press 圆底 + 点击/键盘激活 + 手型光标。
    /// 用于 ⓘ 信息、▲▼ 调序、× 关闭等工具图标。字形随 `.fg()` 取色，`.size()` 调尺寸，
    /// `.tooltip()` 加说明。配合 `.on_click(...)` 设回调。
    pub fn icon_button(glyph: impl Into<TextContent>) -> Self {
        Self::base(Layout::None).widget(containers::IconButton::glyph(glyph))
    }

    /// 纯图标按钮（图片/SVG）：同 [`Element::icon_button`]，但图标用 `ImageContent`
    /// （随状态调制）。配合 `ImageContent::from_svg_bytes`/`from_bytes` 等构造。
    pub fn icon_button_content(content: ImageContent) -> Self {
        Self::base(Layout::None).widget(containers::IconButton::image(content))
    }

    /// 点击/激活回调（按钮等交互控件）。
    ///
    /// 支持的控件：`button` / `icon_button` / `checkbox` / `radio` / `switch` / `link` /
    /// `text_input` / `number_input` / `combo_box` / `nav_row` 与 `clickable()` 容器。**其余一律不支持**——
    /// 包括没加 `.clickable()` 的 `col` / `row` / `stack`、`label`、`dropdown`、`slider`、
    /// `stepper` 等：debug 下 `debug_assert` 失败，不会静默丢弃（release 仍丢弃）。
    /// 想让容器可点，写 `.clickable().on_click(..)`。
    ///
    /// 用在 [`Element::radio`] / [`Element::switch`] 上时同样是**旁路通知**：选中 / 翻转
    /// 已经发生，回调里读绑定信号拿到的是新值。
    ///
    /// 用在 [`Element::text_input`] 上时语义是**旁路通知**而非激活：输入框照常聚焦、
    /// 定位光标、起拖选，回调只是让宿主知道「这个框被点了」——例如重新展开一个被
    /// Escape 收起的补全/结果浮层。**仅左键**：右键（弹上下文菜单）、中键、
    /// 拖多行滚动条都不触发。
    pub fn on_click(mut self, f: impl FnMut(&mut EventCtx) + 'static) -> Self {
        self.click = Some(Box::new(f));
        self
    }

    /// 失焦回调：**用户**把焦点从本节点移走时调用一次（点了别处 / 点空白 / Tab 离开，
    /// 或别的控件回调经 ctx 把焦点要走）。**适用于任意能拿焦点的控件**（`clickable()`
    /// 面板、按钮、输入框…）；挂在拿不到焦点的节点上（没 `clickable()` 的纯布局容器）
    /// 永远不会触发。
    ///
    /// 典型用途是「进入某种待命状态、点别处就退出」的控件——例如点一下进入捕获态、
    /// 等用户按组合键的快捷键框：用户改主意点了别处，它该回到空闲，而不是一直挂着
    /// 「请按键…」。
    ///
    /// 框架自己的焦点调度不算失焦（节点被隐藏 / 禁用、对话框弹出接管焦点、`autofocus`、
    /// `on_message` 等应用级回调要焦点），与 [`on_commit`](Self::on_commit) 同一口径，详见
    /// [`Widget::on_blur`]。焦点在**按下**时转走，所以本回调先于
    /// 对方在**松开**时触发的 `on_click`（`clickable()`、按钮都是）——两个同类框之间点来点去，
    /// 不必防「旧框的失焦把新框刚进入的状态清掉」。按下就动作的控件则相反。
    pub fn on_blur(mut self, f: impl FnMut(&mut EventCtx) + 'static) -> Self {
        self.blur = Some(Box::new(f));
        self
    }

    /// 让**任意容器**（`col`/`row`/`stack`）成为可点击面板：补上 hover/press 视觉反馈
    /// （主题自适应半透明叠层）、键盘可聚焦 + 回车/空格激活、悬停手型光标。
    /// 配合 `.on_click(...)` 设回调，`.bg()`/`.corner()`/`.border()` 设外观即得卡片。
    /// 注意：会替换该节点的占位 widget，故不可与叶子控件（label/button 等）叠加使用，
    /// 也不能用在 `scroll()` 上（会顶掉处理滚轮的 `ScrollWidget`，debug 下断言报错）。
    #[track_caller]
    pub fn clickable(mut self) -> Self {
        debug_assert!(
            self.widget.as_any_mut().is_none(),
            "clickable() 仅用于容器（col/row/stack），不能叠加在叶子控件上"
        );
        self.set_widget(Box::new(containers::Clickable::new()));
        self
    }

    /// 复选框受控点击回调：设置后 CheckBox 点击/键盘激活**不再自动翻转**绑定的 state，
    /// 而是调用本回调，由 app 决定是否翻转（如先弹确认对话框、确认后再 `state.set(true)`）。
    /// 渲染始终跟随 state 当前值——确认前框不会勾上、零闪烁。底层复用 on_click 管线。
    pub fn on_toggle(mut self, f: impl FnMut(&mut EventCtx) + 'static) -> Self {
        self.click = Some(Box::new(f));
        self
    }

    /// 文件拖放回调：用户把文件拖放到本元素（或其子元素）时触发，收到文件路径列表。
    /// **适用于任意控件/容器**——挂到 `.fill()` 的根容器即"全窗接收拖放"；
    /// 落点命中后沿父链冒泡到首个设了回调的节点。回调签名 `FnMut(&mut EventCtx, &[PathBuf])`。
    pub fn on_drop_files(
        mut self,
        f: impl FnMut(&mut EventCtx, &[std::path::PathBuf]) + 'static,
    ) -> Self {
        self.on_drop = Some(Box::new(f));
        self
    }

    /// 右键上下文菜单：在本元素（或其子元素）上右击时，调用 `build` 取菜单项并以
    /// 级联浮层弹出。**适用于任意控件/容器**——挂到面板容器即"在该区域右击弹菜单"；
    /// 命中沿父链冒泡到首个设了回调的节点。项用 `MenuItem`（支持图标/分隔/快捷键/子菜单）。
    /// 项**每次右击现取现建**，且粘滞项（[`MenuItem::stay_open`](crate::event::MenuItem::stay_open)，
    /// 即菜单内的复选开关）点击后会原地重跑本构建器刷新勾选态，故 `build` 须为 `Fn`
    /// （可重入），捕获的可变状态放 `Cell`/`RefCell`/`Signal`。
    ///
    /// `build` 是**生成器**而非事件回调（"每次要用时重建"，不是"发生了什么之后调"），
    /// 因此不收 `&mut EventCtx`——它的产出是一份数据。要在菜单里做事的是各项的**动作**，
    /// 那里有 ctx（见 [`MenuItem::run`](crate::event::MenuItem::run)）。
    ///
    /// ⚠ 挂了菜单的节点会**吞命中**（同 `on_drop`/`tooltip`）：透明的纯布局容器一旦挂上
    /// 就开始拦截指针事件、遮住其下内容。挂在本就吞命中的节点上（有背景 / `clickable()` /
    /// 真实控件）。表格数据行用 [`on_row_context_menu`](Self::on_row_context_menu)。
    pub fn on_context_menu(
        mut self,
        build: impl Fn() -> Vec<crate::event::MenuItem> + 'static,
    ) -> Self {
        self.context_menu = Some(Rc::new(build));
        self
    }

    /// Tab 焦点环参与度覆盖（节点级，适用于任意控件）：`false` 强制退出焦点环、
    /// `true` 强制加入。典型场景：词典正文含可折叠区默认可聚焦，但应用希望焦点
    /// 常驻搜索框——`.focusable(false)` 退出。**仅影响 Tab 遍历**，不改变命中
    /// 测试、鼠标交互与 `request_focus`。
    pub fn focusable(mut self, on: bool) -> Self {
        self.focusable = Some(on);
        self
    }

    /// **声明式初始焦点**：布局稳定后宿主把键盘焦点交给本节点（一次性，语义同 HTML
    /// 的 `autofocus`）。
    ///
    /// 没有它时错在哪：[`EventCtx::request_focus`](crate::core::EventCtx::request_focus)
    /// 只能把焦点给**自己**，且只在该控件自己的事件回调里可用——「进程起来时焦点该在
    /// 谁身上」在应用层无从表达。于是 `focus == None`，而
    /// [`Tree::dispatch_key`](crate::core::Tree::dispatch_key) 的目标是 `Option<NodeId>`，
    /// 为 `None` 时**整个按键事件被丢弃**。对 `start_hidden()` 起步的常驻托盘工具就是
    /// 「热键唤起后第一次按键无处可去」。
    ///
    /// 兑现时机是节点**首次进入焦点环**那一帧（不可见/被禁用/被模态遮住时不算），
    /// 且仅当此刻还没有焦点——不会抢走用户已经选中的控件。**只兑现一次**：此后
    /// 焦点归用户，不会每帧把它粘回来。
    ///
    /// 不点亮焦点环：程序性移交沿用 `:focus-visible` 的判据——环显不显示取决于用户
    /// 最近一次交互用的什么设备，而不是这次聚焦是不是框架挪的。输入框照常显示光标条。
    ///
    /// 需要「聚焦并全选」（查询框语义）用 [`autofocus_select_all`](Self::autofocus_select_all)。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let q = signal(String::new());
    /// let ui = Element::col().child(Element::text_input(q, "查词…").autofocus());
    /// ```
    pub fn autofocus(mut self) -> Self {
        self.autofocus = Some(crate::core::Autofocus::Focus);
        self
    }

    /// 聚焦并**全选已有内容**：查询框/地址栏语义——上次查的词还在框里，唤起后直接
    /// 覆盖打字，不用先删。时机与限制同 [`autofocus`](Self::autofocus)。
    ///
    /// 走合成 Ctrl+A 回送控件（与右键菜单的复制/粘贴同一条通路），故对不处理 Ctrl+A
    /// 的控件退化为纯聚焦，不会出错。
    pub fn autofocus_select_all(mut self) -> Self {
        self.autofocus = Some(crate::core::Autofocus::FocusSelectAll);
        self
    }

    /// 聚焦，**即使别处已有焦点也夺过来**（见 [`Autofocus::Take`](crate::core::Autofocus::Take)）。
    ///
    /// 给**就地编辑**用：列表里原地改名、地址栏原地改路径——输入框是被用户按键唤出来的，
    /// 出现的唯一理由就是接收接下来的输入。用 [`autofocus`](Self::autofocus) 的话它会对
    /// 已有焦点让位，键入继续落到唤出它的那个控件上，表现为「光标在框里闪，字却打进了
    /// 别处」。配合 [`select_range`](Self::select_range) 可只选主名。
    pub fn autofocus_take(mut self) -> Self {
        self.autofocus = Some(crate::core::Autofocus::Take);
        self
    }

    /// **定向送焦点**：`trigger` 的值每变一次，就把焦点交给本元素（夺取已有焦点）。
    /// 给常驻的输入框用——它们的 [`autofocus`](Self::autofocus) 在开机时就用掉了，而
    /// `ctx.request_focus()` 只能聚焦自己、应用又拿不到框架控件的 `NodeId`。
    ///
    /// ```
    /// use windui::prelude::*;
    ///
    /// let title = signal(String::new());
    /// let focus_title = signal(0u64);
    /// let ui = Element::col()
    ///     .child(Element::text_input(title, "标题").focus_select_all_when(focus_title))
    ///     .child(Element::button("新建").on_click(move |_| focus_title.update(|n| *n += 1)));
    /// ```
    ///
    /// 用**计数器**而非布尔：布尔为真期间用户自己点了别处，本框不该再把焦点抢回来；
    /// 而下一次触发要能再生效。建节点时的初值不触发。元素此刻不在焦点环里（隐藏、禁用、
    /// 被对话框遮住）时，等它进环那一帧再兑现。
    #[track_caller]
    pub fn focus_when(self, trigger: Signal<u64>) -> Self {
        self.set_focus_when(trigger, crate::core::FocusSelect::Keep, "focus_when()")
    }

    /// [`focus_when`](Self::focus_when) + 全选已有内容：改名被拒后回到框里，接着打字
    /// 就覆盖。
    #[track_caller]
    pub fn focus_select_all_when(self, trigger: Signal<u64>) -> Self {
        self.set_focus_when(
            trigger,
            crate::core::FocusSelect::All,
            "focus_select_all_when()",
        )
    }

    /// 计数信号的值一变，就把本元素滚进祖先滚动容器的视口（不动焦点）。
    ///
    /// 典型用途：列表里新加的、或被程序选中的那一行要让用户看得到。规则同
    /// [`focus_when`](Self::focus_when)：建节点时的初值不触发；同一次事件里加了计数又重建了
    /// 这一行，新建的行照样认这次触发；此刻不可见的等它出现那一帧再滚。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// let reveal = signal(0u64);
    /// let row = Element::label("刚打开的文件").reveal_when(reveal);
    /// // 打开文件后：reveal.update(|n| *n += 1);
    /// ```
    pub fn reveal_when(mut self, trigger: Signal<u64>) -> Self {
        self.reveal_when = Some(trigger);
        self
    }

    /// 三种定向送焦点共用一个槽：后挂的会顶掉先挂的，debug 构建下断言提示。
    #[track_caller]
    fn set_focus_when(
        mut self,
        trigger: Signal<u64>,
        select: crate::core::FocusSelect,
        what: &str,
    ) -> Self {
        debug_assert!(
            self.focus_when.is_none(),
            "{what} 与 focus_when() / focus_select_all_when() / select_when() / \
             select_without_focus_when() 互斥：\
             同一元素只能挂一个定向送焦点触发器，后挂的会顶掉先挂的"
        );
        self.focus_when = Some((trigger, select));
        self
    }

    /// [`autofocus_take`](Self::autofocus_take) + 全选已有内容（地址栏语义）。
    pub fn autofocus_take_select_all(mut self) -> Self {
        self.autofocus = Some(crate::core::Autofocus::TakeSelectAll);
        self
    }

    /// 标记为窗口拖动区（自定义标题栏）：无边框窗口中在此区域按下可拖动窗口。
    /// 命中沿父链生效——标记标题栏容器即其内非交互空白处都可拖；落在子按钮/输入等
    /// 可聚焦控件上不拖（交控件处理）。仅在 `App::frameless()` 窗口有意义。
    pub fn window_drag(mut self) -> Self {
        self.window_drag = true;
        self
    }

    /// 窗口控制按钮（自定义标题栏用）：最小化 / 最大化-还原 / 关闭。
    /// 自绘标准图标 + hover/press（关闭键 hover 转红），点击调对应窗口操作。
    pub fn window_button(kind: window_buttons::WindowButtonKind) -> Self {
        Self::base(Layout::None).widget(window_buttons::WindowButton::new(kind))
    }

    // ---- 链接 ----

    /// 可点击链接文本：链接色 + 下划线，hover/press 三态，点击/回车激活。
    /// 链 `.url(...)` 设置点击打开的地址，或 `.on_click(...)` 自定义动作（两者皆设时回调优先）。
    /// 悬停显示手型光标；禁用态由核心层统一管理（不可点 + 置灰 + 跳 Tab）。
    pub fn link(text: impl Into<TextContent>) -> Self {
        Self::base(Layout::None).widget(link::Link::new(text))
    }

    /// 配置内含的 Link。`url()/underline()` 是 link 专属修饰符，链到其他控件属误用——
    /// debug 构建下 panic 提示，release 下静默忽略（与 text_input/image 的误用检测一致）。
    #[track_caller]
    fn config_link(mut self, f: impl FnOnce(&mut link::Link)) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<link::Link>())
        {
            Some(l) => f(l),
            None => debug_assert!(false, "url()/underline() 只能用于 Element::link(..)"),
        }
        self
    }
    /// 链接点击时用系统默认程序打开的 URL/路径（未设 `on_click` 时生效）。
    #[track_caller]
    pub fn url(self, url: impl Into<String>) -> Self {
        let url = url.into();
        self.config_link(move |l| l.set_url(url))
    }
    /// 是否绘制链接下划线（默认开）。
    #[track_caller]
    pub fn underline(self, on: bool) -> Self {
        self.config_link(move |l| l.set_underline(on))
    }

    // ---- 富文本 ----

    /// 富文本控件：span 数据模型 + 行内流式布局（同行混字号基线对齐、CJK/Latin
    /// 断行、胶囊标签、可折叠 Section）。文档经 [`RichDoc`] builder 构造：
    ///
    /// ```ignore
    /// Element::rich(
    ///     RichDoc::new()
    ///         .style("headword", SpanStyle::new().size(26.0).bold())
    ///         .style("pos", SpanStyle::new().size(11.0).chip())
    ///         .para(Para::new().styled("headword", "apple").text("  ")
    ///             .styled("pos", "n."))
    ///         .section("例句", collapsed_signal, |s| s.para("An apple a day…")),
    /// )
    /// ```
    pub fn rich(doc: RichDoc) -> Self {
        Self::base(Layout::None).widget(rich::RichText::new(doc))
    }

    /// 动态富文本：绑定 `Signal<RichDoc>`，信号变化时整篇换文档（词典切词条）。
    /// 布局缓存与选区随之失效；折叠/clamp 的 Signal 在应用侧持有，跨词条是否
    /// 复位由应用决定。范式同 [`Element::label_signal`]。
    pub fn rich_signal(doc: Signal<RichDoc>) -> Self {
        Self::base(Layout::None)
            .widget(rich::RichText::new_dynamic(doc))
            .reactive()
    }

    /// 改名为 [`Element::rich_signal`]。
    #[deprecated(
        since = "0.12.0",
        note = "改名为 `rich_signal`：参数早已是 Signal，`_rc` 是 Rc 时代的化石，会让人以为要传 Rc 而绕开它"
    )]
    pub fn rich_rc(doc: Signal<RichDoc>) -> Self {
        Self::rich_signal(doc)
    }

    /// RichText 专属配置入口（误用检测同 text_input/link）。
    #[track_caller]
    fn config_rich(mut self, f: impl FnOnce(&mut rich::RichText)) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<rich::RichText>())
        {
            Some(r) => f(r),
            None => debug_assert!(
                false,
                "on_span_click()/copy_menu() 只能用于 Element::rich(..)"
            ),
        }
        self
    }

    /// 富文本 span 点击回调：文档中经 [`rich::Para::span_id`]/`styled_id` 标注 id 的
    /// 文字被点击时触发，携带该 id（词典交叉引用跳转）。未标 id 的文字不响应、
    /// 不显示手型。回调挂控件层，`RichDoc` 保持纯数据可 Clone。
    ///
    /// 签名 `FnMut(&mut EventCtx, &str)`——`ctx` 恒在首位（全库一致），其后才是这个
    /// 回调真正关心的数据。
    #[track_caller]
    pub fn on_span_click(self, f: impl FnMut(&mut EventCtx, &str) + 'static) -> Self {
        self.config_rich(move |r| r.set_on_span_click(Box::new(f)))
    }

    /// 把这个富文本挂进一个[选择域](rich::SelectionScope)：域里所有控件共用一份选区，
    /// 拖拽可以从一个控件一路延伸到另一个，Ctrl+C、Ctrl+A 与右键复制取的也是整个域的
    /// 选区。
    ///
    /// 用在「一屏内容被拆成多个富文本」的地方——词典条目就是如此：词头一个控件、音标
    /// 一个、每段释义一个（词头要与星标按钮并排，而富文本里放不进按钮）。不挂域的富文本
    /// 各管各的选区，行为一字不变。
    ///
    /// ```no_run
    /// use windui::prelude::*;
    ///
    /// let scope = SelectionScope::new();
    /// let page = Element::col()
    ///     .child(Element::rich(RichDoc::new().para("词头")).selection_scope(scope.clone()))
    ///     .child(Element::rich(RichDoc::new().para("释义")).selection_scope(scope.clone()));
    /// ```
    #[track_caller]
    pub fn selection_scope(self, scope: rich::SelectionScope) -> Self {
        self.config_rich(move |r| r.set_selection_scope(scope))
    }

    /// 富文本内建右键「复制全部」菜单开关（默认开）。应用要挂自定义
    /// `on_context_menu` 时先关掉它，避免内建菜单抢占右键。
    #[track_caller]
    pub fn copy_menu(self, on: bool) -> Self {
        self.config_rich(move |r| r.set_copy_menu(on))
    }

    // ---- 图片 ----

    /// 图片控件：从文件路径加载（按字节嗅探格式，自适配已注册解码器）。
    /// 加载失败时显示占位框（不 panic）。默认 `Fit::Contain`，可链 `.fit()`/`.corner()`。
    pub fn image(path: impl AsRef<Path>) -> Self {
        Self::base(Layout::None).widget(ImageView::new(Image::from_file(path).ok()))
    }
    /// 图片控件：从嵌入字节加载（`include_bytes!`，按字节嗅探格式）。
    pub fn image_bytes(bytes: &[u8]) -> Self {
        Self::base(Layout::None).widget(ImageView::new(Image::from_bytes(bytes).ok()))
    }
    /// 图片控件：从 SVG 字节光栅化（`svg` feature）。加载失败显示占位框。
    ///
    /// `target_width=None`（**推荐**）为 **DPI 感知**：SVG 固有尺寸即逻辑尺寸，
    /// paint 期按实际物理尺寸光栅化，任何 DPI 下都 1:1 落像素。`Some(w)` 写死光栅
    /// 宽（逻辑尺寸随之为 `w` dp），在物理宽 ≠ `w` 的 DPI 下要经一次重采样。
    #[cfg(feature = "svg")]
    pub fn image_svg(bytes: &[u8], target_width: Option<u32>) -> Self {
        Self::base(Layout::None).widget(ImageView::from_content(ImageContent::from_svg_bytes(
            bytes,
            target_width,
        )))
    }
    /// 图片控件：从原始非预乘 RGBA8 像素构造（`rgba.len()==w*h*4`）。
    pub fn image_rgba(w: u32, h: u32, rgba: &[u8]) -> Self {
        Self::base(Layout::None).widget(ImageView::new(Image::from_rgba(w, h, rgba).ok()))
    }
    /// 图片控件：由预先组装的 `ImageContent` 构造（用于状态换图等高级用法）。
    pub fn image_content(content: ImageContent) -> Self {
        Self::base(Layout::None).widget(ImageView::from_content(content))
    }

    /// 配置内含的 ImageView。`fit()`/`tint()` 是图片专属修饰符，链到其他控件属误用——
    /// debug 构建下 panic 提示，release 下静默忽略（与 text_input 的误用检测一致）。
    #[track_caller]
    fn config_image(mut self, f: impl FnOnce(&mut ImageView)) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<ImageView>())
        {
            Some(iv) => f(iv),
            None => debug_assert!(false, "fit()/tint() 只能用于 Element::image*(..)"),
        }
        self
    }
    /// 图片适配缩放模式（默认 Contain）。
    #[track_caller]
    pub fn fit(self, fit: Fit) -> Self {
        self.config_image(|iv| iv.set_fit(fit))
    }
    /// 图片模板着色（单色图标随颜色变色）。
    #[track_caller]
    pub fn tint(self, color: Color) -> Self {
        self.config_image(|iv| iv.set_tint(color))
    }
    /// 图片按主题角色着色：paint 期解析，运行期换主题（含换强调色）自动跟随。
    ///
    /// [`tint`](Self::tint) 的颜色构建期就定死了，换主题后图标不变色，只能按明暗建多份
    /// 节点 `visible_when` 切换。
    #[track_caller]
    pub fn tint_role(self, role: crate::style::Role) -> Self {
        self.config_image(|iv| iv.set_tint_role(role))
    }

    /// 给按钮设置前置图标（嵌入字节）。链到非按钮属误用——debug panic，release 忽略。
    #[track_caller]
    pub fn icon_bytes(self, bytes: &[u8]) -> Self {
        self.config_button_icon(ImageContent::from_bytes(bytes))
    }
    /// 给按钮设置前置图标（**运行期读文件**）。
    ///
    /// 名字带 `_file` 而不叫 `icon`：这一族里 `icon_bytes` / `icon_rgba` / `icon_svg` /
    /// `icon_content` 都是纯内存操作，只有它会碰文件系统、也只有它会在路径写错或文件
    /// 缺失时失败（失败即无图标，不 panic）。最短的名字给了唯一可能失败的形态，
    /// 会被当成"通用图标入口"误用。
    #[track_caller]
    pub fn icon_file(self, path: impl AsRef<Path>) -> Self {
        self.config_button_icon(ImageContent::from_file(path))
    }
    /// 改名为 [`Element::icon_file`]。
    #[deprecated(
        since = "0.12.0",
        note = "改名为 `icon_file`：`icon` 是这一族里唯一读文件、唯一可能失败的形态，最短的名字给它容易被误当成通用入口"
    )]
    #[track_caller]
    pub fn icon(self, path: impl AsRef<Path>) -> Self {
        self.icon_file(path)
    }
    /// 给按钮设置前置图标（原始非预乘 RGBA8）。
    #[track_caller]
    pub fn icon_rgba(self, w: u32, h: u32, rgba: &[u8]) -> Self {
        self.config_button_icon(ImageContent::from_rgba(w, h, rgba))
    }
    /// 给按钮设置前置图标（SVG 字节，`svg` feature）。`target_width` 同 [`Element::image_svg`]。
    #[cfg(feature = "svg")]
    #[track_caller]
    pub fn icon_svg(self, bytes: &[u8], target_width: Option<u32>) -> Self {
        self.config_button_icon(ImageContent::from_svg_bytes(bytes, target_width))
    }
    /// 给按钮设置前置图标（预组装内容原语，支持状态换图/着色）。
    #[track_caller]
    pub fn icon_content(self, icon: ImageContent) -> Self {
        self.config_button_icon(icon)
    }
    #[track_caller]
    fn config_button_icon(self, icon: ImageContent) -> Self {
        self.config_button(|b| b.set_icon(icon), "icon*()")
    }

    /// 小号变体（Button：紧凑内边距；CheckBox：14px 方框；Switch：36×20 轨道）。
    #[track_caller]
    pub fn small(mut self) -> Self {
        if let Some(a) = self.widget.as_any_mut() {
            if let Some(c) = a.downcast_mut::<CheckBox>() {
                c.set_size(CheckBoxSize::Small);
                return self;
            }
            if let Some(s) = a.downcast_mut::<Switch>() {
                s.set_size(SwitchSize::Small);
                return self;
            }
        }
        self.config_button(|b| b.size = ButtonSize::Small, "small()")
    }

    /// 描边按钮（透明底 + 意图色边框/文字，hover 淡色叠层）。与 `.neutral()/.danger()/.accent()`
    /// 组合可得不同语义的描边按钮（如蓝色"检查更新"、红色"删除"次按钮）。仅 `Element::button(..)` 可用。
    #[track_caller]
    pub fn outline(self) -> Self {
        self.config_button(|b| b.set_variant(ButtonVariant::Outline), "outline()")
    }

    /// 柔和描边按钮（中性灰边 + 意图色文字；hover 边框转意图主色）。
    /// 参考「灰边框、主色文字」的次级按钮惯例，成排放置比全意图色描边安静。
    /// 与 `.neutral()/.danger()/.accent()` 组合同 [`outline`](Self::outline)。
    #[track_caller]
    pub fn outline_soft(self) -> Self {
        self.config_button(
            |b| b.set_variant(ButtonVariant::OutlineSoft),
            "outline_soft()",
        )
    }

    /// 静态启用标志。**适用于任意控件/容器**：核心据此拦事件、跳 Tab、令控件置灰；
    /// 禁用沿父链继承（禁用容器即禁用其全部子节点）。
    ///
    /// 启用轴与可见轴形态一致，按状态来源三选一：
    ///
    /// | | 静态 | 信号 | 闭包 |
    /// |---|---|---|---|
    /// | 启用 | `enabled(bool)` | [`enabled_signal`](Self::enabled_signal) | [`enabled_when`](Self::enabled_when) |
    /// | 可见 | [`visible`](Self::visible) | [`visible_signal`](Self::visible_signal) | [`visible_when`](Self::visible_when) |
    ///
    /// 三者可叠加，取与。`enabled(false)` 与 [`disabled(true)`](Self::disabled) 等价。
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled_static = on;
        self
    }
    /// 启用信号（绑定 `Signal<bool>`，运行期可切换）。语义同 [`enabled`](Self::enabled)。
    pub fn enabled_signal(mut self, flag: Signal<bool>) -> Self {
        self.enabled = Some(flag);
        self
    }
    /// 启用条件（闭包，运行期求值）。镜像 [`visible_when`](Self::visible_when)，但不影响布局：
    /// 条件为 false 时该元素（及子树）置灰、不可交互，仍占位参与测量/绘制。
    /// 适合设置项联动（如「细节项随开关置灰」），避免隐藏导致的分隔线残留与高度抖动。
    ///
    /// 是 `Fn` 不是 `FnMut`：同 [`visible_when`](Self::visible_when)，它是每帧被反复
    /// 求值的纯谓词，不是"发生了什么之后调一次"的动作回调。
    pub fn enabled_when(mut self, f: impl Fn() -> bool + 'static) -> Self {
        self.en_cond = Some(Box::new(f));
        self
    }
    /// 悬停提示：指针在本元素上停留片刻后，于指针附近弹出说明浮层。
    /// **适用于任意控件/容器**（像 `enabled`，挂在节点上）；命中取最深节点的提示。
    ///
    /// 超过 `TOOLTIP_MAX_W`（`app.rs`）按宽度自动换行；文本里的 `\n` 是**硬换行**，
    /// 与自动换行叠加生效。两个平台引擎各自处理它（DirectWrite 交给
    /// `CreateTextLayout`，CoreText 见 `text::coretext::is_single_line`），测量与绘制
    /// 同源，故浮层高度跟得上行数。
    ///
    /// ⚠️ 行数**不设上限**：浮层高到放不下时只能贴边（见 `app::tooltip`），一屏铺满
    /// 的提示没人看得完。要列很多条时由调用方截断（列前几条 + "等 N 项"），
    /// 别把整份清单塞进来。
    ///
    /// 收 `impl Into<TextContent>`：传 [`t!`](crate::t) 时每次弹出都按当前语言取译文，
    /// 换语言即跟随；`String`/`&str` 照旧是定格文本。
    pub fn tooltip(mut self, text: impl Into<TextContent>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    /// 悬停在本元素（及其内部未自行声明光标的子控件）上时的鼠标光标形状。
    /// **适用于任意控件/容器**，不改变命中测试。
    ///
    /// 框架自带的按钮悬停是箭头——Win32 / WinUI / macOS 原生按钮都是如此，手型是网页的
    /// 惯例。想要网页手感时自己挂上：`Element::button("保存").cursor(CursorShape::Hand)`。
    /// 设成 `Arrow` 可压掉祖先（如 `clickable()` 卡片）给的手型；子控件自己声明的形状
    /// （输入框的 I 形）仍然优先。禁用时恒为箭头。
    pub fn cursor(mut self, shape: crate::event::CursorShape) -> Self {
        self.cursor = Some(shape);
        self
    }

    /// 静态禁用（`true`=禁用）：[`enabled`](Self::enabled) 的取反便捷式，适用于任意控件/容器。
    /// 调用点常读作「这个按钮是禁用的」而非「启用为假」，故两者并存。
    pub fn disabled(self, on: bool) -> Self {
        self.enabled(!on)
    }
    #[track_caller]
    fn config_button(mut self, f: impl FnOnce(&mut Button), who: &str) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<Button>())
        {
            Some(b) => f(b),
            None => debug_assert!(false, "{who} 只能用于 Element::button(..)"),
        }
        self
    }

    /// 复选框（绑定 `Signal<bool>`）。点击/空格/回车翻转绑定的信号。
    ///
    /// ⚠️ 链上 [`on_click`](Self::on_click) 是**接管**而不是追加：回调一挂，翻转信号那一步
    /// 就不再自动做了，得在回调里自己写 `state.set(!state.get())`。这样设计是为了让
    /// "先弹确认框、确认了才勾上"这类流程能否决翻转；代价是忘了自己翻的话，复选框点了
    /// 不打勾、绑定的信号一直是初值，而且没有任何报错。
    ///
    /// 只想在勾选变化时做点事、不想管翻转，用 [`enabled_when`](Self::enabled_when) /
    /// [`visible_when`](Self::visible_when) 这类每帧求值的联动，或直接读那个信号。
    pub fn checkbox(label: impl Into<TextContent>, state: Signal<bool>) -> Self {
        Self::base(Layout::None).widget(CheckBox::new(label, state))
    }
    /// 显式设置语义意图色。Button / CheckBox 通用。
    /// 注意：非 Primary intent 接管整组视觉，此时 `.bg()` 单点覆盖不生效。
    #[track_caller]
    pub fn intent(self, i: Intent) -> Self {
        self.config_intent("intent()", i)
    }
    /// 危险意图（主题 danger 红，如"删除数据"）。Button / CheckBox 通用。
    #[track_caller]
    pub fn danger(self) -> Self {
        self.config_intent("danger()", Intent::Danger)
    }
    /// 次要意图（中性灰）。主要用于 Button 的次要按钮。
    #[track_caller]
    pub fn neutral(self) -> Self {
        self.config_intent("neutral()", Intent::Neutral)
    }
    /// 自定义意图基色（扩展点）：框架派生整组视觉。Button / CheckBox 通用。
    ///
    /// 传的是**定色**，运行期换主题不跟随。要跟随主题请用
    /// [`accent_role`](Self::accent_role)（与 `fg` / `fg_role` 同一套成对约定）。
    #[track_caller]
    pub fn accent(self, color: Color) -> Self {
        self.config_intent("accent()", Intent::Custom(color))
    }
    /// 自定义意图基色的主题角色版（扩展点）：基色延迟到绘制时按当前主题解析，
    /// 运行期换主题自动跟随。Button / CheckBox 通用，其余同 [`accent`](Self::accent)。
    ///
    /// 内置意图（`primary`/`neutral`/`danger` 等）已覆盖的语义**不要**改用本方法绕道——
    /// 它是给"想用 palette 里别的色槽当基色"准备的。
    #[track_caller]
    pub fn accent_role(self, role: crate::style::Role) -> Self {
        self.config_intent("accent_role()", Intent::CustomRole(role))
    }
    /// intent 修饰符落点：依次尝试 Button / CheckBox，命中即设；用于其他控件属误用。
    #[track_caller]
    fn config_intent(mut self, who: &str, i: Intent) -> Self {
        if let Some(a) = self.widget.as_any_mut() {
            if let Some(b) = a.downcast_mut::<Button>() {
                b.set_intent(i);
                return self;
            }
            if let Some(c) = a.downcast_mut::<CheckBox>() {
                c.set_intent(i);
                return self;
            }
        }
        debug_assert!(false, "{who} 只能用于 Button / CheckBox");
        self
    }
    /// 开关（绑定 `Signal<bool>`）。
    pub fn switch(state: Signal<bool>) -> Self {
        Self::base(Layout::None).widget(Switch::new(state))
    }
    /// 单选按钮（共享 `Signal<usize>` 组状态 + 本项索引）。
    pub fn radio(label: impl Into<TextContent>, group: Signal<usize>, index: usize) -> Self {
        Self::base(Layout::None).widget(RadioButton::new(label, group, index))
    }
    /// 滑块（绑定 `Signal<f32>`，值域 0.0..=1.0）。
    pub fn slider(value: Signal<f32>) -> Self {
        Self::base(Layout::None).widget(Slider::new(value))
    }

    #[track_caller]
    fn config_slider(mut self, f: impl FnOnce(&mut Slider)) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<Slider>())
        {
            Some(s) => f(s),
            None => debug_assert!(
                false,
                "show_value() / dragging_signal() 只能用于 Element::slider(..)"
            ),
        }
        self
    }

    /// 分段控件选中变化后的副作用钩子。仅 `Element::segmented(..)` 可用。
    ///
    /// 回调收到**已生效的新下标**，不必自己再 `set`；点同一段（选中没变）不触发。
    /// 典型用途是选项即时生效——换主题配置、切换视图模式。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let mode = signal(0usize);
    /// let ui = Element::segmented(vec!["列表", "网格"], mode)
    ///     .on_segment_change(|ctx, i| ctx.toast_ok(format!("切到第 {} 种视图", i + 1)));
    /// ```
    #[track_caller]
    pub fn on_segment_change(mut self, f: impl Fn(&mut EventCtx, usize) + 'static) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<segmented::SegmentedControl>())
        {
            Some(s) => s.set_on_change(Box::new(f)),
            None => debug_assert!(false, "on_segment_change() 只能用于 Element::segmented(..)"),
        }
        self
    }

    /// 开关翻转后的副作用钩子。仅 `Element::switch(..)` 可用。
    ///
    /// 回调收到**已生效的新值**，不必自己再 `set`。典型用途是互斥开关：开了这个就把
    /// 那个关掉（两个开关各挂一个反向的钩子，两边都可点，不会互相锁死）。
    #[track_caller]
    pub fn on_switch_change(mut self, f: impl Fn(&mut EventCtx, bool) + 'static) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<Switch>())
        {
            Some(s) => s.set_on_change(Box::new(f)),
            None => debug_assert!(false, "on_switch_change() 只能用于 Element::switch(..)"),
        }
        self
    }

    /// 在旋钮右侧显示当前值百分比（如 "65%"）。仅 `Element::slider(..)` 可用。
    #[track_caller]
    pub fn show_value(self, on: bool) -> Self {
        self.config_slider(|s| s.set_show_value(on))
    }

    /// 把滑块「正在被鼠标拖动」镜像到一个信号：按下置 `true`，抬起置 `false`。仅
    /// `Element::slider(..)` 可用。
    ///
    /// 用来做「抓住才显示」之类的交互——比如拖动时才在旁边亮出百分比：把信号交给标签的
    /// [`visible_signal`](Self::visible_signal) 即可。**但标签的位置要常驻**：隐藏的节点不占
    /// 布局，标签直接显隐会让滑块在按下那一刻被缩窄、旋钮跳离指针；给标签套一个定宽容器、
    /// 只显隐里面的文字（见 `fullshowcase` 的音量行）。
    ///
    /// 只反映**指针拖动**；键盘调值是瞬发动作，没有「正在」可言。信号的初值由调用方给
    /// （通常是 `signal(false)`），控件构造时不会去写它。滑块被隐藏、禁用或节点被回收时拖动
    /// 随之作废，信号回到 `false`。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let volume = signal(0.5);
    /// let grabbed = signal(false);
    /// let ui = Element::row()
    ///     .child(Element::slider(volume).dragging_signal(grabbed))
    ///     .child(Element::label("音量").visible_signal(grabbed));
    /// ```
    #[track_caller]
    pub fn dragging_signal(self, dragging: Signal<bool>) -> Self {
        self.config_slider(|s| s.set_drag_signal(dragging))
    }

    /// 单行文本输入（绑定 `Signal<String>`）。
    /// 可链式 `.password()` / `.multiline()` / `.wrap(bool)` / `.read_only()` 配置行为。
    ///
    /// 占位提示收 [`TextContent`]，与 `label`/`button` 的文案同一套：传 `&str`/`String` 是
    /// 固定提示；传 `Signal<String>` 则提示随信号变（"第 3 页：输入关键词"这类随状态变的
    /// 提示，`set` 即生效）；传 `t!(..)` 则随语言切换。
    pub fn text_input(text: Signal<String>, placeholder: impl Into<TextContent>) -> Self {
        Self::base(Layout::None).widget(TextInput::new(text, placeholder))
    }

    /// 配置内含的 TextInput。`password()/multiline()/wrap()` 是 text_input 专属修饰符；
    /// 链到其他控件属误用——debug 构建下 panic 提示，release 下静默忽略（无类型分裂代价）。
    #[track_caller]
    fn config_text_input(mut self, f: impl FnOnce(&mut inputs::TextConfig)) -> Self {
        match self.widget.as_any_mut().and_then(text_input_of) {
            Some(ti) => f(ti.config_mut()),
            None => debug_assert!(
                false,
                "password()/multiline()/wrap()/read_only()/pad_x()/pad_y() 等 text_input 专属修饰符只能用于 Element::text_input(..)"
            ),
        }
        self
    }
    /// 密码输入：显示掩码圆点、禁止复制/剪切明文。强制单行（密码不应多行）。
    #[track_caller]
    pub fn password(mut self) -> Self {
        self.reject_on_number_field("password()");
        self.config_text_input(|c| {
            c.password = true;
            c.multiline = false;
        })
    }
    /// 密码框尾部加一个眼睛按钮：点击在掩码与明文显示间切换，只改显示——正文、光标、
    /// 选区与焦点都不动，复制 / 剪切照旧被禁止。隐藏或复用该输入框时自动遮回。
    /// 必须先 `.password()`（否则 debug 下 panic、release 忽略）。
    ///
    /// 眼睛按钮只响应鼠标 / 触摸；键盘上没有对应的按键焦点（输入框内部无独立焦点位）。
    #[track_caller]
    pub fn reveal_toggle(mut self) -> Self {
        self.reject_on_number_field("reveal_toggle()");
        let has_password = self
            .widget
            .as_any_mut()
            .and_then(text_input_of)
            .is_some_and(|ti| ti.config_mut().password);
        debug_assert!(
            has_password || self.widget.as_any_mut().and_then(text_input_of).is_none(),
            "reveal_toggle() 必须先 .password()"
        );
        self.config_text_input(|c| c.reveal_toggle = c.password)
    }
    /// 多行输入（编辑/换行行为见 P4）。
    #[track_caller]
    pub fn multiline(mut self) -> Self {
        self.reject_on_number_field("multiline()");
        self.config_text_input(|c| c.multiline = true)
    }
    /// 多行输入的 Enter 提交：开启后 Enter 触发 [`on_submit`](Self::on_submit)（不插入
    /// 换行），Shift+Enter 插入换行；输入法组字（preedit）期间的 Enter 只交给输入法确认
    /// 候选，不提交。聊天输入框的标准键位。仅 `text_input(..).multiline()` 有意义；
    /// 链到别处 debug 下 panic、release 下忽略。
    #[track_caller]
    pub fn submit_on_enter(mut self, on: bool) -> Self {
        self.reject_on_number_field("submit_on_enter()");
        self.config_text_input(|c| c.submit_on_enter = on)
    }
    /// 输入框文字区的**左右内距**（逻辑 px，默认 12，负值按 0）。仅 `Element::text_input(..)`
    /// 可用。
    ///
    /// 想让框更紧凑别用负外边距去顶——外边距会连命中区域一起改，点边缘会落到框外。这里改的
    /// 只是文字区离框边的距离，命中、光标、选区、水平滚动都跟着同一个值走。
    #[track_caller]
    pub fn pad_x(self, px: i32) -> Self {
        let mut el = self.config_text_input(|c| c.pad_x = px.max(0));
        // 组合框的文字区右沿要让开下拉箭头，`trail` 依赖 `pad_x`，须随之重算。
        if let Some(cf) = el
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<combo::ComboField>())
        {
            cf.keep_text_clear_of_chevron();
        }
        el
    }
    /// 多行输入框文字区的**上下内距**（逻辑 px，默认 12，负值按 0）。**单行忽略**——
    /// 单行文字在框内垂直居中。仅 `Element::text_input(..)` 可用。
    #[track_caller]
    pub fn pad_y(self, px: i32) -> Self {
        self.config_text_input(|c| c.pad_y = px.max(0))
    }
    /// 多行软换行开关（仅 multiline 生效）。
    #[track_caller]
    pub fn wrap(mut self, on: bool) -> Self {
        self.reject_on_number_field("wrap()");
        self.config_text_input(|c| c.wrap = on)
    }
    /// 只读：内容可看、可选、可复制，不可改。可与 `.multiline()` / `.wrap(..)` 组合，
    /// 用来展示日志、诊断信息这类「要能局部复制」的长文本。
    ///
    /// 仍可聚焦：点击定位光标、拖选、双击选词、三击选段、Ctrl+A、Ctrl+C、右键菜单的
    /// 「复制」「全选」、方向键（含 Shift 扩选）与滚动照常。拒绝的是一切改动正文的途径：
    /// 键入、输入法（提交被拒、合成串不内联进正文——系统的合成窗 / 候选窗仍会出现在光标处）、
    /// 退格 / Delete、剪切、粘贴、多行 Enter 换行（Enter 改为照常交给 `on_submit` /
    /// 宿主快捷键）。光标照常显示——键盘扩选需要看得见起点，与 Win32 原生只读编辑框一致。
    ///
    /// 绑定的信号被程序改写时照常刷新显示，已有选区按新正文长度钳紧。
    ///
    /// 与 [`disabled`](Self::disabled) 的区别：禁用节点**不可聚焦、不可选择**，正文置灰；
    /// 只读**可选可复制、不可改**，正文用常规色，底色取
    /// [`InputTheme::bg_readonly`](crate::theme::InputTheme::bg_readonly)。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let log = signal(String::from("第一行\n第二行"));
    /// let ui = Element::text_input(log, "").multiline().wrap(true).read_only();
    /// ```
    #[track_caller]
    pub fn read_only(self) -> Self {
        self.config_text_input(|c| c.read_only = true)
    }

    /// **无框**：不画底与边框，只留文字 / 光标 / 选区，底色由外层容器给。
    /// 配合 [`read_only`](Self::read_only) 就是「可选中、可复制的纯文本」——字段值、
    /// 文件路径这类既要像 label 一样排在版面里、又要能局部复制的展示文本；单行时过长
    /// 的内容随光标横向滚动，不会把布局撑破。仅 `Element::text_input(..)` 可用。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let path = signal(String::from("C:/very/long/path/to/app.apk"));
    /// let ui = Element::text_input(path, "").read_only().frameless();
    /// ```
    #[track_caller]
    pub fn frameless(self) -> Self {
        self.config_text_input(|c| c.frameless = true)
    }

    /// 前置图标字形（如放大镜 `'\u{1F50D}'`）：在输入框左侧留出图标区并绘制，
    /// 文字/光标/点击命中相应右移。搜索框等用。仅 `Element::text_input(..)` 可用。
    #[track_caller]
    pub fn leading_icon(self, glyph: char) -> Self {
        self.config_text_input(|c| c.leading = Some(glyph))
    }

    /// **只允许输入数字**：ASCII 数字、打头的一个 `-`、一个小数点，与
    /// [`Element::stepper`] 的数值框同一把尺子。键入与粘贴都按它放行，不合格的改动整次
    /// 丢弃。只管「能打进去什么」，不做范围钳制与格式规整——那些放 `on_commit` 里做。
    /// 仅 `Element::text_input(..)` / `Element::combo_box(..)` 可用。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let port = signal(String::from("8080"));
    /// let ui = Element::text_input(port, "端口").numeric();
    /// ```
    #[track_caller]
    pub fn numeric(mut self) -> Self {
        self.reject_on_number_field("numeric()");
        self.config_text_input_widget(
            |ti| ti.set_filter(|s| stepper::accepts_number(s, true, true)),
            "numeric()",
        )
    }

    /// **单行输入的 Enter 出口**：Enter 按下时触发（提交查询、执行命令面板选中项）。
    ///
    /// 没有它时错在哪：单行 `TextInput` 此前对 Enter 不做处理，而
    /// [`Tree::dispatch_key`](crate::core::Tree::dispatch_key) **不冒泡**——它只对焦点
    /// 节点做一次 `call_on_event`，没有 `ancestor_chain` 循环（对比 `dispatch_files`，
    /// 那个是真冒泡）。于是「不消费」的后果不是「传给外层」而是**事件消失**：想在外层
    /// 容器挂 Widget 接 Enter 的写法编译通过、逻辑正确、永远不触发。
    ///
    /// **多行输入默认不触发**：那里 Enter 是插入换行，编辑器的固有语义不该被应用截走；
    /// 开启 [`submit_on_enter(true)`](Self::submit_on_enter) 后才触发（Shift+Enter 换行）。
    ///
    /// 仅 `Element::text_input(..)` 可用（链到别处 debug 下 panic、release 下静默忽略）。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let q = signal(String::new());
    /// let ui = Element::text_input(q, "查词…")
    ///     .autofocus_select_all()
    ///     .on_submit(move |ctx| ctx.toast_ok(format!("查 {}", q.get())));
    /// ```
    #[track_caller]
    pub fn on_submit(mut self, f: impl FnMut(&mut crate::core::EventCtx) + 'static) -> Self {
        self.reject_on_number_field("on_submit()");
        self.config_text_input_widget(|ti| ti.set_on_submit(f), "on_submit()")
    }

    /// 粘贴图片回调：用户粘贴（Ctrl+V / Cmd+V / 右键菜单"粘贴"）时，若剪贴板里有图片且
    /// **没有**文本，调用 `f` 并跳过文本粘贴；有文本时照常粘贴文本、不触发本回调。
    /// 只读输入框不响应粘贴，也不触发。
    ///
    /// 图片为非预乘 RGBA8（[`DecodedImage`](crate::render::DecodedImage)）。支持范围：
    /// Windows（`"PNG"` / `CF_DIBV5` / `CF_DIB`）与 Linux X11（`image/png`）；原生 Wayland
    /// 与 macOS 暂不支持（剪贴板读不出图片，回调永不触发）。
    ///
    /// 仅 `Element::text_input(..)` 可用（链到别处 debug 下 panic、release 下静默忽略）。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let q = signal(String::new());
    /// let ui = Element::text_input(q, "").on_paste_image(|ctx, img| {
    ///     ctx.toast_ok(format!("粘贴了 {}×{} 的图片", img.width, img.height));
    /// });
    /// ```
    #[track_caller]
    pub fn on_paste_image(
        mut self,
        f: impl FnMut(&mut crate::core::EventCtx, crate::render::DecodedImage) + 'static,
    ) -> Self {
        self.reject_on_number_field("on_paste_image()");
        self.config_text_input_widget(|ti| ti.set_on_paste_image(f), "on_paste_image()")
    }

    /// **"改完即提交"的出口**：用户改过内容后按 Enter、或焦点离开时触发一次——网页
    /// `<input>` 的 `change` 事件。文档改名、设置面板里一行行的输入框用它。
    /// （`Element::stepper` 的数值框与 `Element::number_input` 不支持：它们自带"失焦即规整"的提交语义。）
    ///
    /// 三条保证，都是"自己拿失焦拼"时最容易踩的坑：
    ///
    /// - **只在改过之后触发**：用户编辑过、且正文与这轮编辑前不同才算；没动一个字地
    ///   点进点出、改了又改回原样都不触发，外部写信号也不算改动。于是 Enter 提交后紧跟
    ///   的那次失焦**不会再提交一遍**，不必自己记一次性标志。
    /// - **只认用户的失焦**：点了别处 / 点空白 / Tab 离开，或控件回调经 ctx 把焦点给了
    ///   别人。节点被隐藏、禁用、删除，对话框弹出接管焦点，`autofocus` 夺取，控件在
    ///   `on_update` 里要走焦点，App 级回调（定时器、通道消息）要焦点——这些都不是用户
    ///   离开了这个框，不触发。隐藏 / 禁用时未提交的改动随之作废；对话框接管则保留，
    ///   关掉后焦点还回来，用户再离开时照常提交。窗口失活也不触发。
    /// - **读到的就是最终值**，且与失焦的那次点击 / 按键在**同一次分发**里调用——正文
    ///   每次按键都已写回信号，不会差一拍。
    ///
    /// 与 [`on_submit`](Self::on_submit) 可并用：Enter 时先 `on_commit`（若改过）再
    /// `on_submit`。提交是旁路通知，**不改变 Enter 的消费**——消费与否仍只看 `on_submit`，
    /// 没挂它时 Enter / Ctrl+Enter 照常上达 `App::on_shortcut`（对话框默认按钮、"发布"
    /// 快捷键）。多行输入里 Enter 是换行，提交走 Ctrl+Enter 或失焦。
    ///
    /// 仅 `Element::text_input(..)` 可用（链到别处 debug 下 panic、release 下静默忽略）。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let title = signal("无标题文档".to_string());
    /// let ui = Element::text_input(title, "文档名")
    ///     .on_commit(move |ctx| ctx.toast_ok(format!("已改名为 {}", title.get())));
    /// ```
    #[track_caller]
    pub fn on_commit(mut self, f: impl FnMut(&mut crate::core::EventCtx) + 'static) -> Self {
        self.reject_on_number_field("on_commit()");
        self.config_text_input_widget(|ti| ti.set_on_commit(f), "on_commit()")
    }

    /// **预置选区** `[start, end)`（字符索引）：重命名框只选主名、不选扩展名——
    /// 资源管理器 / TC 的 F2 语义，改名时直接覆盖打字而扩展名原样保留。
    ///
    /// 与 [`autofocus`](Self::autofocus) 搭配；与 `autofocus_select_all` 互斥（后者会在
    /// 聚焦那一帧合成 Ctrl+A 覆盖掉它，debug 构建下断言）。越界钳到正文长度；
    /// `start == end` 只放光标。节点隐藏后再显示时按同一区间重新兑现（区间随文本
    /// 变化的场景——重命名框每次主名长度不同——每次打开重建输入框即可）。
    /// 仅 `Element::text_input(..)` 可用。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let name = signal("report.final.txt".to_string());
    /// // 主名 = 最后一个点之前；点在开头（`.gitignore`）或没有点时整名全选
    /// let stem = name.with(|s| match s.rfind('.') {
    ///     Some(i) if i > 0 => s[..i].chars().count(),
    ///     _ => s.chars().count(),
    /// });
    /// let ui = Element::text_input(name, "").autofocus().select_range(0, stem);
    /// ```
    #[track_caller]
    pub fn select_range(self, start: usize, end: usize) -> Self {
        debug_assert!(
            !self.autofocus.is_some_and(|a| a.selects_all()),
            "select_range() 与 autofocus_select_all() / autofocus_take_select_all() 互斥：\
             后者会合成 Ctrl+A 覆盖预置选区"
        );
        self.config_text_input_widget(|ti| ti.set_selection(start, end), "select_range()")
    }

    /// **按区间挂底色**：查找替换把整框里所有命中涂黄。区间是字符索引（与
    /// [`select_range`](Self::select_range) / [`select_when`](Self::select_when) 同一单位，
    /// 见 [`TextMark::range`]），越界钳到正文长度——命中表比正文旧一拍也不会 panic。
    ///
    /// 画在文字与选区**下面**：被 `select_when` 选中的那一处叠着选区色，一眼看出是
    /// 「当前这一处」。不接事件、不影响命中与选区；空表不画任何东西。改表即重绘，
    /// 不重排。密码框不画（掩码上标出命中位置等于泄露正文结构）。
    /// 正在输入合成串时，跨过插入点的标记会把合成串一并盖住。
    ///
    /// 仅 `Element::text_input(..)` 可用。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let body = signal("甲乙甲丙甲".to_string());
    /// let hits = signal(vec![TextMark::new(0..1), TextMark::new(2..3), TextMark::new(4..5)]);
    /// let ui = Element::text_input(body, "").multiline().marks(hits);
    /// ```
    #[track_caller]
    pub fn marks(self, marks: Signal<Vec<TextMark>>) -> Self {
        self.config_text_input_widget(|ti| ti.set_marks(marks), "marks()")
    }

    /// **运行期设选区**：`trigger` 计数一变值，就把焦点送进本框并选中 `range` 当时的
    /// `[start, end)`（字符索引，与 [`select_range`](Self::select_range) 同一单位）。
    /// 查找替换的「跳到第 k 处」：先写 `range`、再给 `trigger` 加一。
    ///
    /// 触发语义与 [`focus_when`](Self::focus_when) 完全相同——计数器而非布尔、初值不触发、
    /// 用户点走后不抢回、元素不在焦点环里时等它进环再兑现、同一次事件里重建了节点也
    /// 不丢不重。区间在**兑现那一刻**才读，越界钳到正文长度，`start == end` 只放光标；
    /// 多行框会滚到选区末端。
    ///
    /// 与 `focus_when` / `focus_select_all_when` 互斥（同一个触发器槽，debug 构建下断言）。
    /// 仅 `Element::text_input(..)` 可用。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let body = signal("甲乙甲丙甲".to_string());
    /// let (jump, hit) = (signal(0u64), signal((0usize, 0usize)));
    /// let ui = Element::col()
    ///     .child(Element::text_input(body, "").multiline().select_when(jump, hit))
    ///     .child(Element::button("下一处").on_click(move |_| {
    ///         hit.set((2, 3));
    ///         jump.update(|n| *n += 1);
    ///     }));
    /// ```
    #[track_caller]
    pub fn select_when(self, trigger: Signal<u64>, range: Signal<(usize, usize)>) -> Self {
        self.config_text_input_widget(|_| {}, "select_when()")
            .set_focus_when(
                trigger,
                crate::core::FocusSelect::Range(range),
                "select_when()",
            )
    }

    /// [`select_when`](Self::select_when) 的**不夺焦点**版：计数一变，就在本框里选中 `range`
    /// 当时的区间并滚过去，焦点留在原处。查找栏的惯例——焦点一直在查询框里，Enter 一次
    /// 跳一处，正文框只负责亮出「当前这一处」（选区不看焦点照常画）。若焦点也在正文框，
    /// 用 `select_when`：用户以为还在查询框里再按 Enter，选中的命中字会被换成换行。
    ///
    /// 触发语义、单位、钳制与 `select_when` 相同；同一轮里多个本修饰符可同时兑现（不抢
    /// 焦点，互不冲突）。目标框同样要**在焦点环里**才兑现：`.focusable(false)`、禁用、被
    /// 对话框遮住期间不兑现，等它回到环里那一帧再兑现（模态查找框高亮背后的正文，要等
    /// 对话框关掉）。与 `focus_when` 一族共用一个触发器槽。仅 `Element::text_input(..)` 可用。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let (body, query) = (signal("甲乙甲".to_string()), signal("甲".to_string()));
    /// let (jump, hit) = (signal(0u64), signal((0usize, 0usize)));
    /// let ui = Element::col()
    ///     .child(Element::text_input(query, "查找").on_submit(move |_| {
    ///         hit.set((2, 3));
    ///         jump.update(|n| *n += 1);
    ///     }))
    ///     .child(Element::text_input(body, "").multiline().select_without_focus_when(jump, hit));
    /// ```
    #[track_caller]
    pub fn select_without_focus_when(
        self,
        trigger: Signal<u64>,
        range: Signal<(usize, usize)>,
    ) -> Self {
        self.config_text_input_widget(|_| {}, "select_without_focus_when()")
            .set_focus_when(
                trigger,
                crate::core::FocusSelect::RangeNoFocus(range),
                "select_without_focus_when()",
            )
    }

    /// **本控件未处理的导航键的出口**：候选列表游标用（↑↓ 在候选间移动，配合
    /// [`on_submit`](Self::on_submit) 的 Enter 确认当前项）。
    ///
    /// 没有它时错在哪：单行输入对 ↑↓ 不做处理，而按键分发不冒泡（详见
    /// [`on_submit`](Self::on_submit)），于是 ↑↓ 就地消失——「输入框聚焦时用 ↑↓ 选
    /// 候选」这条通路在应用层无从实现。选中态本身下游能自己画（`Signal<usize>` 存
    /// 游标即可），缺的只是按键能到达某处。
    ///
    /// **送到的键**：[`Key::Up`](crate::event::Key::Up) /
    /// [`Key::Down`](crate::event::Key::Down)（仅单行；多行那里是移动到相邻视觉行），
    /// 以及 [`Key::Tab`](crate::event::Key::Tab) /
    /// [`Key::PageUp`](crate::event::Key::PageUp) /
    /// [`Key::PageDown`](crate::event::Key::PageDown)（两种模式都送——本控件不做翻页，
    /// 多行的上下移行只按视觉行走）。
    ///
    /// # 返回值是「我消费了吗」，Tab 上尤其重要
    ///
    /// 宿主的 Tab 焦点导航是**兜底**——只在本回调返回 `false` 时才轮到。所以：
    ///
    /// - 想让 Tab 接受补全 / 切换候选：处理它并返回 `true`。
    /// - **务必给用户留一条键盘退路**：无脑 `true` 会连 Shift+Tab 一起吃掉，那时除了鼠标
    ///   没有任何办法把焦点移出这个输入框。惯例是只吞 Tab、放过 Shift+Tab（见下例）。
    /// - 上下键返回 `false` 是无害的（单行输入本来就不用它们）。
    ///
    /// 回调收整个 [`KeyEvent`](crate::event::KeyEvent) 而不只是 `Key`，正是为了能读到
    /// `shift` / `ctrl` 做上面这个判断。
    ///
    /// 仅 `Element::text_input(..)` 可用。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// # use windui::event::Key;
    /// let q = signal(String::new());
    /// let cursor = signal(0usize);
    /// let ui = Element::text_input(q, "查词…").on_nav_key(move |_ctx, ev| match ev.key {
    ///     Key::Down => {
    ///         cursor.set(cursor.get() + 1);
    ///         true
    ///     }
    ///     Key::Up => {
    ///         cursor.set(cursor.get().saturating_sub(1));
    ///         true
    ///     }
    ///     // Tab 接受当前候选；Shift+Tab 放过，留给焦点导航当退路。
    ///     Key::Tab if !ev.shift => {
    ///         q.set(String::from("已补全"));
    ///         true
    ///     }
    ///     _ => false,
    /// });
    /// ```
    #[track_caller]
    pub fn on_nav_key(
        mut self,
        f: impl FnMut(&mut crate::core::EventCtx, crate::event::KeyEvent) -> bool + 'static,
    ) -> Self {
        self.reject_on_number_field("on_nav_key()");
        self.config_text_input_widget(|ti| ti.set_on_nav_key(f), "on_nav_key()")
    }

    /// 本元素是不是 [`number_input`](Self::number_input) 的数值框。
    fn is_number_field(&mut self) -> bool {
        self.widget
            .as_any_mut()
            .is_some_and(|a| a.is::<stepper::NumberField>())
    }

    /// 数值框不适用的 `text_input` 修饰符：debug 下报错，而不是静默装上又从不生效。
    ///
    /// `text_input_of` 认得 `NumberField`，所以这些修饰符**能**落到内部输入框上、不会触发
    /// 「只能用于 text_input」的断言——但数值框的 Enter / 失焦 / 方向键由它自己接管，
    /// 回调永远不会触发（`on_submit` / `on_commit`），或与数值语义冲突（`numeric` 会覆盖
    /// 它的准入过滤、`password` / `multiline` / `wrap` 与单行数值框无关）。
    #[track_caller]
    fn reject_on_number_field(&mut self, what: &str) {
        debug_assert!(
            !self.is_number_field(),
            "{what} 不适用于 Element::number_input(..)：数值框自带 Enter / 失焦规整与准入过滤"
        );
    }

    /// 直接配置内含的 `TextInput`（回调类修饰符用；`TextConfig` 是 `Copy` 的纯数据，
    /// 装不了闭包）。误用的处理同 [`config_text_input`](Self::config_text_input)。
    #[track_caller]
    fn config_text_input_widget(mut self, f: impl FnOnce(&mut TextInput), what: &str) -> Self {
        match self.widget.as_any_mut().and_then(text_input_of) {
            Some(ti) => f(ti),
            None => debug_assert!(
                false,
                "{what} 只能用于 Element::text_input(..) / Element::combo_box(..)"
            ),
        }
        self
    }

    /// 静态可见标志。不可见的节点本帧不显示、不命中，且**不占布局**
    /// （区别于禁用——见 [`enabled`](Self::enabled) 处的三形态对照表）。
    pub fn visible(mut self, v: bool) -> Self {
        self.visible = v;
        self
    }

    /// 可见信号（绑定 `Signal<bool>`，运行期可切换）。等价于
    /// `visible_when(move || flag.get())`，但省掉闭包、与 [`enabled_signal`](Self::enabled_signal) 对称。
    pub fn visible_signal(mut self, flag: Signal<bool>) -> Self {
        self.vis_signal = Some(flag);
        self
    }

    /// 进出场过渡：本节点（经 `visible_*` 或 `popup`）显示时淡入/滑入，隐藏时先淡出/滑出
    /// 再消失。离场期间继续占位、但已点不到也拿不到焦点；播完才把空间让给同级。
    ///
    /// 祖先离场时，子孙里声明了过渡的节点会一起离场——对话框可以"遮罩淡出、面板同时下沉"。
    /// 首次出现不回放进场（构建时已可见的节点直接落定）。
    ///
    /// ```
    /// use windui::prelude::*;
    /// let saved = signal(false);
    /// let toast = Element::label("已保存")
    ///     .visible_signal(saved)
    ///     .transition(Presence::fade().slide(0, -6));
    /// ```
    pub fn transition(mut self, presence: presence::Presence) -> Self {
        self.presence = Some(presence);
        self
    }

    /// 运行期背景色：闭包返回本帧的背景色，压过 `bg` / `bg_role` 与事件里的 `ctx.set_bg`。
    /// 读信号即可随状态变色（选中、告警、拖放悬停）；配合 [`animate_style`](Self::animate_style)
    /// 平滑过渡。要跟随主题就在闭包里读 `windui::theme::current().palette`。
    ///
    /// 闭包须为纯函数（每帧绘制与结构签名都会求值）。值的变化会使整窗重绘——与
    /// `fg_role_signal` 同一做法，读者节点不在事件的脏区里也会刷新。
    pub fn bg_when(mut self, f: impl Fn() -> Color + 'static) -> Self {
        self.bg_cond = Some(Box::new(f));
        self
    }

    /// 运行期子树不透明度（0..=1，NaN 当 1）：闭包返回本帧的值，压过 `opacity`。约束同
    /// [`bg_when`](Self::bg_when)。为 0 时节点仍可点、可聚焦（同 CSS），要隐藏用 `visible_when`。
    pub fn opacity_when(mut self, f: impl Fn() -> f32 + 'static) -> Self {
        self.opacity_cond = Some(Box::new(f));
        self
    }

    /// 样式过渡（CSS `transition` 的对应物）：背景色与不透明度变化时平滑过渡，不论变化来自
    /// [`bg_when`](Self::bg_when) / [`opacity_when`](Self::opacity_when) 还是事件里的
    /// `ctx.set_bg`。时长与曲线取主题 `anim.normal()` / `anim.easing()`；渐变背景直接切换。
    /// 颜色与透明度不是位移，减弱动效档位下照常过渡。
    ///
    /// ```
    /// use windui::prelude::*;
    /// let alert = signal(false);
    /// let card = Element::col()
    ///     .bg_when(move || if alert.get() { Color::hex(0xFDECEA) } else { Color::WHITE })
    ///     .animate_style();
    /// ```
    pub fn animate_style(mut self) -> Self {
        self.animate_style = true;
        self
    }

    /// 高度过渡：内容的自然高度变化（换了一段文字、子项增删、内部展开）时，占位高度
    /// 平滑跟过去，同级随之让位，而不是一帧跳变（Compose `animateContentSize` 的高度版）。
    /// 过渡期子树按新的自然尺寸排布、裁到当前高度。
    ///
    /// 只管高度：宽度一动，子树里的文字就重新折行、反过来改变自然高度。过渡期每帧重排一次，
    /// 用在面板、卡片这类子树上，别挂在长列表的每一行。减弱动效档位下瞬时到位。
    ///
    /// 高度由父级决定（`height_match` / 权重）的节点别用：拖动窗口改尺寸时它也会被当成
    /// "自然高度变了"而滞后跟随，像橡皮筋。
    pub fn animate_height(mut self) -> Self {
        self.animate_height = true;
        self
    }

    /// 布局过渡（FLIP）：布局位置变了——前面的兄弟增删、显隐，列表重排，换行布局重新
    /// 折行——就从旧位置平滑滑到新位置，而不是一帧跳过去（Framer Motion `layout`、
    /// Compose `animateItem` 的位移部分）。
    ///
    /// 只管位置，尺寸变化照常一帧到位（高度用 [`animate_height`](Self::animate_height)）。
    /// 过渡中命中与焦点按**最终**布局：点下去落到的是终点位置上的节点，不会点错行。
    /// 以下位移不过渡：滚动、窗口改尺寸、展开 / 高度过渡推着走的位移（前面的兄弟展开、
    /// 居中容器里别的项展开——那本身已是平滑的）、`offset`（拖拽让位）；这些发生在过渡途中时，正在播的那段照常收尾。
    /// 父子都声明时，子只过渡相对父的那部分。减弱动效档位下瞬时到位。
    ///
    /// 别挂在逐帧改布局位置的节点上（`place_fn` 跟指针拖动的画布元素）：每帧都会起一段
    /// 新过渡，拖在指针后面。过渡途中挂在它上面的下拉浮层、提示按最终位置定位。
    ///
    /// 节点要**活过**这次布局变化才有旧位置可比：`list_signal` 按键复用行节点，挂在行上
    /// 有效（见 [`animate_item`](Self::animate_item)）；`host_signal` 每次整批重建，无效。
    pub fn animate_layout(mut self) -> Self {
        self.animate_layout = true;
        self
    }

    /// 滑动选中高亮：容器在子节点**之前**画一块选中底，选中行换了时它从旧行**滑**到新行
    /// （时长与曲线取主题 `anim.normal()` / `anim.easing()`），而不是旧行淡出、新行淡入。
    ///
    /// 选中行由后代控件自报（[`Widget::slide_highlight`](crate::core::Widget::slide_highlight)），
    /// 容器深度优先找第一个；目前 [`list_pill`](Self::list_pill) 的行会报；自己用元素拼的行用
    /// [`slide_target`](Self::slide_target) 自报（同一节点两者都有时控件的回答优先）。选中的行自己不再
    /// 画选中底，所以只给**报了的**行用——否则选中行没有底色。
    ///
    /// 同一行因布局变化（手风琴展开、窗口缩放）挪位置时瞬时跟随，不补间；减弱动效档位下
    /// 瞬时到位。嵌套时最近的声明容器负责；容器与选中行之间别夹裁剪 / 透明度 / 进出场层。
    /// 已知限制：容器被隐藏期间选中变了，重新显示时会补播一段滑动。
    pub fn slide_highlight(mut self) -> Self {
        self.slide_highlight = true;
        self
    }

    /// 让**任意元素**充当 [`slide_highlight`](Self::slide_highlight) 容器里的"行"：闭包在选中
    /// 时返回高亮样式、否则 `None`。内置 `list` 行自带这层回答，自己拼的导航行（图标 + 文字）
    /// 用它。闭包每帧求值，须是纯函数；颜色请在闭包里读 `theme::current()`，这样运行期换主题
    /// 照常跟随。契约同 [`Widget::slide_highlight`](crate::core::Widget::slide_highlight)：
    /// 选中时本行**不要自己再画底**，行的身份是节点，重建即视为换行。
    pub fn slide_target(
        mut self,
        f: impl Fn() -> Option<slide_highlight::HighlightSpec> + 'static,
    ) -> Self {
        self.slide_target = Some(Box::new(f));
        self
    }

    /// 列表项动效（Compose `animateItem`）：挂在 [`list_signal`](Self::list_signal) 的行上，
    /// 新增的行淡入展开、删除的行淡出收起（播完才真正移除）、重排时滑到新位置。
    ///
    /// 等价于 `.transition(Presence::reveal()).animate_layout()`；已经声明了
    /// [`transition`](Self::transition) 的保留原样，只补布局过渡。首批行不播进场。
    /// 要挂在 `row_fn` 返回的根元素上；增删动画期间每帧重排整个列表，几千行以内没问题。
    pub fn animate_item(mut self) -> Self {
        if self.presence.is_none() {
            self.presence = Some(presence::Presence::reveal());
        }
        self.animate_layout = true;
        self
    }

    /// 运行期可见条件：闭包返回 false 时该节点本帧不显示/不命中。
    ///
    /// 契约：闭包**必须是纯函数**（仅读状态、无副作用）。它在每帧的
    /// measure/arrange/paint/hit-test/焦点收集中被多次调用，且帧内值不应变化。
    /// 反复求值正是它必须是 `Fn` 而非 `FnMut` 的原因。
    pub fn visible_when(mut self, f: impl Fn() -> bool + 'static) -> Self {
        self.vis_cond = Some(Box::new(f));
        self
    }

    /// 分段控制器（绑定 `Signal<usize>` 选中索引 + 段标签）：连体多段单选，
    /// 选中段高亮。语义同 `radio` 组，外观更紧凑——适合"二/三选一"切换。
    /// 点击选段、悬停逐段高亮、聚焦后左右方向键移动选中。
    ///
    /// 段标签收 `impl Into<TextContent>`：传 [`t!`](crate::t) 时换语言自动跟随。
    #[track_caller]
    pub fn segmented(options: Vec<impl Into<TextContent>>, selected: Signal<usize>) -> Self {
        let opts: Vec<TextContent> = options.into_iter().map(|o| o.into()).collect();
        debug_assert!(!opts.is_empty(), "Element::segmented 至少需要一段");
        Self::base(Layout::None).widget(segmented::SegmentedControl::new(opts, selected))
    }

    /// 下拉选择（绑定 `Signal<usize>` 选中索引 + 选项标签）。
    ///
    /// 选项收 `impl Into<TextContent>`：传 [`t!`](crate::t) 时收起态文字、测量宽度与
    /// 展开的列表都按当前语言现取，换语言自动跟随。
    pub fn dropdown(options: Vec<impl Into<TextContent>>, selected: Signal<usize>) -> Self {
        let opts: Vec<TextContent> = options.into_iter().map(|o| o.into()).collect();
        Self::base(Layout::None).widget(select::Dropdown::new(opts, selected))
    }

    /// 响应式下拉：选项绑定 `Signal<Vec<String>>`，列表变更（如异步加载的主题/字体到达）
    /// 自动重新测量/渲染。选中索引仍由 `selected` 绑定。
    pub fn dropdown_signal(options: Signal<Vec<String>>, selected: Signal<usize>) -> Self {
        Self::base(Layout::None).widget(select::Dropdown::new_reactive(options, selected))
    }

    /// 改名为 [`Element::dropdown_signal`]。
    #[deprecated(
        since = "0.12.0",
        note = "改名为 `dropdown_signal`：绑信号的构造统一用 `_signal` 后缀（对齐 list_signal/host_signal），`_reactive` 与标记节点响应式的 `Element::reactive()` 撞概念"
    )]
    pub fn dropdown_reactive(options: Signal<Vec<String>>, selected: Signal<usize>) -> Self {
        Self::dropdown_signal(options, selected)
    }

    /// 富内容下拉：选项支持副标题（两行）、尾随徽章（收起态当前项与展开态列表项均显示）、
    /// 尾随可独立点击图标（如删除该项）。见 [`select::DropdownItem`]。
    pub fn dropdown_items(items: Vec<select::DropdownItem>, selected: Signal<usize>) -> Self {
        Self::base(Layout::None).widget(select::Dropdown::with_items(items, selected))
    }

    /// 响应式富内容下拉：选项列表绑定外部 `Signal<Vec<DropdownItem>>`。
    pub fn dropdown_items_signal(
        items: Signal<Vec<select::DropdownItem>>,
        selected: Signal<usize>,
    ) -> Self {
        Self::base(Layout::None).widget(select::Dropdown::with_items_reactive(items, selected))
    }

    /// 改名为 [`Element::dropdown_items_signal`]。
    #[deprecated(
        since = "0.12.0",
        note = "改名为 `dropdown_items_signal`：绑信号的构造统一用 `_signal` 后缀（对齐 list_signal/host_signal），`_reactive` 与标记节点响应式的 `Element::reactive()` 撞概念"
    )]
    pub fn dropdown_items_reactive(
        items: Signal<Vec<select::DropdownItem>>,
        selected: Signal<usize>,
    ) -> Self {
        Self::dropdown_items_signal(items, selected)
    }

    /// **可输入的下拉框**（combobox）：文本框右端带下拉箭头，既能直接输入，也能从
    /// 列表里选——选中后把那一项的文字写进 `text`。
    ///
    /// - 点箭头或按 ↓ 展开全部选项，当前值在列表里就高亮并打勾；↑↓ 移动高亮，
    ///   Enter 选中高亮项，Esc 收起。
    /// - 打字时按**前缀**（不区分大小写）过滤并自动展开，没有匹配就收起。打字不预选任何
    ///   一项，所以 Enter 提交的是框里打的字；只有用 ↑↓ / 指针挑中了一项，Enter 才取它。
    /// - 列表开着时 Enter / Esc 先用来收起列表；列表收起后它们与 `text_input` 完全一致
    ///   （Enter 提交并交给 `on_submit` / 对话框默认按钮，Esc 上达宿主）。
    /// - 选中一项算一次用户修改：挂了 [`on_commit`](Self::on_commit) 会立刻触发。
    ///
    /// text_input 的修饰符照常可用：[`on_commit`](Self::on_commit)、
    /// [`on_submit`](Self::on_submit)、[`numeric`](Self::numeric)、`read_only` 等。
    /// 选项会变化时链 [`options_signal`](Self::options_signal)。
    ///
    /// 选项收 `impl Into<TextContent>`：传 [`t!`](crate::t) 时换语言自动跟随。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let size = signal(String::from("12"));
    /// let ui = Element::combo_box(size, vec!["9", "10", "12", "14", "18", "24"])
    ///     .numeric()
    ///     .width(120)
    ///     .on_commit(move |ctx| ctx.toast_ok(format!("字号 {}", size.get())));
    /// ```
    pub fn combo_box(text: Signal<String>, options: Vec<impl Into<TextContent>>) -> Self {
        combo::build(text, options.into_iter().map(Into::into).collect())
    }

    /// 组合框的选项改为绑定信号：写入新 `Vec` 即生效（展开着也会跟着刷新）。
    /// 覆盖构造时给的静态选项。仅 `Element::combo_box(..)` 可用。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let fonts = signal(vec![String::from("宋体")]);
    /// let font = signal(String::new());
    /// let ui = Element::combo_box(font, Vec::<String>::new()).options_signal(fonts);
    /// // 异步加载完再写：fonts.set(list);
    /// ```
    #[track_caller]
    pub fn options_signal(mut self, options: Signal<Vec<String>>) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<combo::ComboField>())
        {
            Some(c) => c.set_options_signal(options),
            None => debug_assert!(false, "options_signal() 只能用于 Element::combo_box(..)"),
        }
        self
    }

    /// 组合框选中列表项后**全选**正文（默认是光标落到末尾、不留选区）。
    ///
    /// 默认与网页 / WAI-ARIA 组合框一致：选完接着打字是续写。全选是经典 Win32 组合框的
    /// 做法，适合「选一个值、多半整体换掉」的字段——字号、缩放比例这类：选了 12 想改 14，
    /// 直接打字即可，不必先删。仅 `Element::combo_box(..)` 可用。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let zoom = signal(String::from("100%"));
    /// let ui = Element::combo_box(zoom, vec!["50%", "100%", "200%"]).select_all_on_pick();
    /// ```
    #[track_caller]
    pub fn select_all_on_pick(mut self) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<combo::ComboField>())
        {
            Some(c) => c.set_select_all_on_pick(true),
            None => debug_assert!(
                false,
                "select_all_on_pick() 只能用于 Element::combo_box(..)"
            ),
        }
        self
    }

    /// 下拉式复选菜单：外观同 `dropdown`，面板是菜单，项可单独开关。
    /// 项支持开关 / 动作 / 分隔线混排，见 [`select::CheckMenuItem`]。
    ///
    /// 默认点击即关闭（同普通菜单）；要连改多个开关用 [`stay_open`](Self::stay_open)。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # let (hide, special) = (signal(false), signal(false));
    /// Element::check_menu("列表显示", vec![
    ///     CheckMenuItem::check("隐藏未启用", hide).on_change(|_ctx, v| println!("{v}")),
    ///     CheckMenuItem::check("显示特殊方案", special),
    ///     CheckMenuItem::separator(),
    ///     CheckMenuItem::action("全部展开", |_ctx| {}),
    /// ]).width(132);
    /// ```
    pub fn check_menu(title: impl Into<TextContent>, items: Vec<select::CheckMenuItem>) -> Self {
        Self::base(Layout::None).widget(select::CheckMenu::new(title, items))
    }

    /// 菜单栏：一排标题，点开即浮层菜单，手感同原生菜单栏——展开期间滑到相邻标题
    /// 自动切换、←→ 跨菜单、点标题收起、F10 / 单击 Alt 键盘激活、Alt+助记字母直接
    /// 展开、菜单内按助记字母激活项。项每次展开现建（见 [`MenuBarEntry`]）。
    ///
    /// 默认横向撑满（`width_match`），背景由调用方定（通常 `bg_role(Role::Surface)`）。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// Element::menu_bar(vec![
    ///     MenuBarEntry::new("文件(F)", || vec![
    ///         MenuItem::run("打开(O)…", |_ctx| {}, false).shortcut("Ctrl+O").mnemonic('O'),
    ///         MenuItem::separator(),
    ///         MenuItem::run("退出(X)", |ctx| ctx.request_close(), false).mnemonic('X'),
    ///     ]).mnemonic('F'),
    ///     MenuBarEntry::new("帮助(H)", || vec![MenuItem::run("关于(A)", |_ctx| {}, false).mnemonic('A')])
    ///         .mnemonic('H'),
    /// ]).bg_role(Role::Surface);
    /// ```
    pub fn menu_bar(entries: Vec<MenuBarEntry>) -> Self {
        Self::base(Layout::None)
            .widget(MenuBar::new(entries))
            .width_match()
    }

    /// 同 [`menu_bar`](Self::menu_bar)，并把"菜单栏此刻是否被激活"（单击 Alt / F10 待命、
    /// Alt+助记键或点击展开了菜单）同步进 `active`。
    ///
    /// 给"平时把菜单栏让给别的内容、需要时才露出来"的布局用（IDE 式紧凑标题栏）：
    /// 菜单栏本身留在树里、保持可见（宿主只认可见的菜单栏，藏起来 Alt 就失效了），
    /// 应用拿这个信号决定盖在它上面的那层什么时候撤开。
    pub fn menu_bar_tracked(
        entries: Vec<MenuBarEntry>,
        active: crate::signal::Signal<bool>,
    ) -> Self {
        Self::base(Layout::None)
            .widget(MenuBar::new(entries).with_active(active))
            .width_match()
    }

    /// 复选菜单粘滞：开关项点击后菜单保持展开、可连点多个，点面板外才收起。
    /// 默认关闭——菜单的通行惯例是「点一下、做一件事、退场」，多数开关一次也只改一个。
    /// 一次要连改多个（如一组显示过滤）才值得打开。动作项不受影响，恒为点击即关。
    /// 仅 `Element::check_menu(..)` 可用。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # let (a, b) = (signal(false), signal(false));
    /// Element::check_menu("列表显示", vec![
    ///     CheckMenuItem::check("隐藏未启用", a),
    ///     CheckMenuItem::check("显示特殊项", b),
    /// ]).stay_open();
    /// ```
    #[track_caller]
    pub fn stay_open(mut self) -> Self {
        if let Some(m) = self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<select::CheckMenu>())
        {
            m.set_stay_open(true);
        } else {
            debug_assert!(false, "stay_open() 仅适用于 Element::check_menu(..)");
        }
        self
    }

    /// 复选菜单的收起态文案生成器：入参是**已开启**的开关项标签（按声明顺序），
    /// 默认恒显示标题。摘要会改变控件宽度，建议同时 `.width(..)` 固定，
    /// 否则工具栏会随开关增减而抖动。仅 `Element::check_menu(..)` 可用。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// Element::check_menu("列表显示", vec![])
    ///     .summary(|on| match on.len() {
    ///         0 => "列表显示".to_string(),
    ///         n => format!("列表显示 ({n})"),
    ///     })
    ///     .width(132);
    /// ```
    ///
    /// 是**生成器**不是事件回调（每次渲染现算文案），故无 `on_` 前缀、无 `ctx`，
    /// 且必须是 `Fn`（要反复调用）。
    #[track_caller]
    pub fn summary(mut self, f: impl Fn(&[&str]) -> String + 'static) -> Self {
        if let Some(m) = self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<select::CheckMenu>())
        {
            m.set_summary(f);
        } else {
            debug_assert!(false, "summary() 仅适用于 Element::check_menu(..)");
        }
        self
    }

    /// 数字步进（绑定 `Signal<f64>`，带范围与步长；小数位由步长推断）。
    ///
    /// 中部是一个完整的文本输入框：可拖选、双击选词、Ctrl+A/C/X/V、右键菜单、输入法，
    /// 与 [`Element::text_input`] 同源。方向键上/下步进，Enter 提交并全选，
    /// Escape 撤销本轮编辑，失焦自动提交（越界值钳回范围）。
    ///
    /// 点 ± 只调值，**不会**把焦点拽给数值框（那会平白闪起光标，像是进了编辑态）；
    /// 想编辑就直接点中间那格。相应地，方向键步进只在数值框已聚焦时可用。
    ///
    /// 返回的是一个**行容器**（`[−] 输入框 [+]`）。`.width(..)` / `.disabled(..)`
    /// 一如既往作用在整体上；默认宽 120。
    ///
    /// ⚠ 宽度别低于 **90**：两侧按钮各占 30 是定值，剩下的才归中部输入框。给到 60 以下
    /// 中部会算成 0 宽——数字看不见也点不中。这条只能靠调用方守：`min_width` 在
    /// `Tree::measure` 里是"子节点测完之后再抬高容器自身"，抬出来的空间不会回流给子节点
    /// 重新分配，拿它当护栏只会得到一个更宽但中间照样是空的框。
    pub fn stepper(value: Signal<f64>, min: f64, max: f64, step: f64) -> Self {
        stepper::build(value, min, max, step)
    }

    /// **数值输入框**：单个输入框，绑定 `Signal<f64>`，没有 ± 按钮。
    ///
    /// 数值语义与 [`stepper`](Self::stepper) 的中部输入框是同一份实现：只放行数字（`min < 0`
    /// 时允许负号，步长带小数时允许小数点）；失焦或 Enter 时规整并钳进 `[min, max]`；
    /// 编辑途中的半成品（空串、`-`、`1.`）不改 `value`；↑ / ↓ 按 `step` 步进；Esc 撤销本轮
    /// 键入。小数位默认由步长推断，要显式指定用 [`decimals`](Self::decimals)。
    ///
    /// 与 `text_input(..).numeric()` 的分工：后者只管「能打进去什么」，绑定的是
    /// `Signal<String>`，范围与规整要自己写；这里直接给出已钳制的 `f64`。
    ///
    /// 外观同 `text_input`，文字左对齐；右对齐用 [`text_align`](Self::text_align)，
    /// 内距用 [`pad_x`](Self::pad_x)，单位后缀用 [`unit`](Self::unit)。默认宽 120。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let width = signal(1280.0);
    /// let ui = Element::number_input(width, 100.0, 7680.0, 1.0)
    ///     .unit("px")
    ///     .text_align(Align::End);
    /// ```
    pub fn number_input(value: Signal<f64>, min: f64, max: f64, step: f64) -> Self {
        stepper::build_input(value, min, max, step)
    }

    #[track_caller]
    fn config_number_field(
        mut self,
        what: &str,
        f: impl FnOnce(&mut stepper::NumberField),
    ) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<stepper::NumberField>())
        {
            Some(n) => f(n),
            None => debug_assert!(false, "{what} 只能用于 Element::number_input(..)"),
        }
        self
    }

    /// 数值框的显示小数位（覆盖由步长推断的值，上限 10）。步长 1、显示两位小数这类组合
    /// 只能靠它。`0` 表示只收整数。仅 `Element::number_input(..)` 可用。
    #[track_caller]
    pub fn decimals(self, n: usize) -> Self {
        self.config_number_field("decimals()", |f| f.set_decimals(n))
    }

    /// 数值框的单位后缀（`"px"`、`"%"`）：画在框内右侧，弱化色，不参与编辑与取值。
    /// 文字区随之让出相应宽度。仅 `Element::number_input(..)` 可用。
    #[track_caller]
    pub fn unit(self, unit: impl Into<String>) -> Self {
        self.config_number_field("unit()", |f| f.set_unit(unit.into()))
    }

    /// 单选列表（绑定 `Signal<usize>` 选中索引 + 行标签）。可滚动；
    /// 外观（背景/圆角/边框）由调用方在返回的滚动容器上设置。
    ///
    /// 已知限制：每行均可聚焦，长列表会拉长 Tab 焦点链（用户需多次 Tab 跨过）。
    /// 后续可改为整列表单一 tab-stop + 方向键内部移动。
    ///
    /// 行标签收 `impl Into<TextContent>`：传 [`t!`](crate::t) 时换语言自动跟随。
    pub fn list(items: Vec<impl Into<TextContent>>, selected: Signal<usize>) -> Self {
        let mut scroll = Self::scroll().fill();
        for (i, it) in items.into_iter().enumerate() {
            let row = list::ListRow::new(it, selected, i);
            scroll = scroll.child(Self::base(Layout::None).widget(row).width_match());
        }
        scroll
    }

    /// 同 `list`，但选中/悬停为内缩圆角 pill 底（无左缘强调条）。侧栏导航等现代样式用。
    /// 选中底在行间**滑动**（见 [`slide_highlight`](Self::slide_highlight)）。
    pub fn list_pill(items: Vec<impl Into<TextContent>>, selected: Signal<usize>) -> Self {
        let mut scroll = Self::scroll().fill();
        for (i, it) in items.into_iter().enumerate() {
            let row = list::ListRow::new(it, selected, i).pill().sliding();
            scroll = scroll.child(Self::base(Layout::None).widget(row).width_match());
        }
        // 选中底由容器统一画并在行间滑动；行只管悬停底与文字色。
        scroll.slide_highlight()
    }

    /// 标记为响应式节点：build 后注册到框架，每次 layout 前收到 `Widget::on_update`。
    /// 通常由 `list_signal` 内部调用，手动使用时需搭配实现了 `on_update` 的自定义 widget。
    pub fn reactive(mut self) -> Self {
        self.reactive = true;
        self
    }

    /// 响应式动态列表：数据源绑定 `Signal<Vec<T>>`，信号变化时按键更新行。
    ///
    /// - `data`：数据源信号；写入新 Vec 即触发列表刷新（排序/过滤均可）。
    /// - `key_fn`：每条数据的唯一键（id 之类）。键在、数据没变的行**原样保留节点**（焦点、
    ///   控件内部状态都留着），只按新顺序重排；键在但数据变了的行重建；新键建新行，消失的
    ///   键删行。新数据里键有重复时退回整批重建。数据相等的行不重建，`row_fn` 在构建时读的
    ///   外部状态也就不会因为重新 `set` 而刷新——这类依赖放进 `T` 或在行内绑信号。
    ///   子节点只能由数据生成，别再 `.child(..)` 追加。
    /// - `row_fn`：每行的构建函数，接收数据条目返回 `Element`。
    ///
    /// 行上挂 [`animate_item`](Self::animate_item) 即得增删淡入淡出、重排滑动；删除时行先
    /// 留在原处播离场（不在数据里，点不到），播完才移除。
    ///
    /// # 示例
    /// ```ignore
    /// let items = signal(vec![Task { id: 1, .. }, Task { id: 2, .. }]);
    /// Element::list_signal(items, |t| t.id, |t| Element::label(t.title).animate_item())
    /// ```
    pub fn list_signal<T, K>(
        data: Signal<Vec<T>>,
        key_fn: impl Fn(&T) -> K + 'static,
        row_fn: impl Fn(T) -> Self + 'static,
    ) -> Self
    where
        T: Clone + PartialEq + 'static,
        K: Eq + std::hash::Hash + Clone + 'static,
    {
        Self::keyed(Self::scroll().fill(), data, key_fn, row_fn)
    }

    /// 内容切换（Flutter `AnimatedSwitcher` / Compose `AnimatedContent`）：`key` 变了就用
    /// `build` 建出新内容，旧内容淡出、新内容淡入，两者在同一处交叠播放，旧的播完才回收。
    ///
    /// 典型用法是分页、向导步骤这类"同一块区域按状态换一份内容"的场景——内容按需构建，
    /// 不像 [`tabs`](Self::tabs) 那样所有页常驻。`build` 返回的元素自己声明了
    /// [`transition`](Self::transition) 的照用（比如 `Presence::fade().slide(0, 8)`），没有就淡入淡出。
    /// 切换期间新旧两份内容同时存在，大块内容会短暂占双份内存。按内容取尺寸、不强加撑满：
    /// 要占满一块区域就给 switcher 与内容各自设 `fill` / `weight`。新旧内容大小不一时，旧内容
    /// 回收那一帧 switcher 会缩到新内容的尺寸，下方兄弟跟着一跳——这种场合给它定个尺寸。
    ///
    /// `key` 写入相同的值不会重建；内容的构建期信号随那份内容一起回收。
    ///
    /// ```ignore
    /// let page = signal(0usize);
    /// Element::switcher(page, |p| page_view(p))   // 配合 Element::pager 翻页
    /// ```
    pub fn switcher<K>(key: Signal<K>, build: impl Fn(K) -> Self + 'static) -> Self
    where
        K: Clone + Eq + std::hash::Hash + 'static,
    {
        let data = key.map(|k| vec![k.clone()]);
        // 层叠容器按内容取尺寸（新旧内容交叠时取两者之大），不强加撑满：放进自适应高度的
        // 父容器里不会塌成 0，内容自己设的尺寸也不被覆盖。要撑满就给 switcher 与内容各设。
        Self::keyed(
            Self::stack(),
            data,
            |k: &K| k.clone(),
            move |k: K| {
                let mut el = build(k);
                if el.presence.is_none() {
                    el.presence = Some(presence::Presence::fade());
                }
                el
            },
        )
    }

    /// 按键复用子节点的响应式容器（[`list_signal`](Self::list_signal) /
    /// [`switcher`](Self::switcher) 共用）：`container` 决定子节点怎么排。
    fn keyed<T, K>(
        mut container: Self,
        data: Signal<Vec<T>>,
        key_fn: impl Fn(&T) -> K + 'static,
        row_fn: impl Fn(T) -> Self + 'static,
    ) -> Self
    where
        T: Clone + PartialEq + 'static,
        K: Eq + std::hash::Hash + Clone + 'static,
    {
        // 首批行各自在自己的作用域里构建：行被删除或重建时，它构建期创建的信号（`row_fn`
        // 里现造的、或行内控件内部造的）随之回收，否则永久漏一代。
        let mut elements = Vec::new();
        let initial: Vec<_> = data
            .get()
            .into_iter()
            .map(|item| {
                let mut scope = crate::signal::SignalScope::new();
                elements.push(scope.collect(|| row_fn(item.clone())));
                (key_fn(&item), item, scope)
            })
            .collect();
        let mut widget = dyn_list::KeyedList::new(data, key_fn, row_fn, initial);
        // 容器自带的 widget（滚动容器的 `ScrollWidget`）交给列表转发事件，不能直接顶掉。
        if container.has_widget {
            let own = std::mem::replace(&mut container.widget, Box::new(crate::core::EmptyWidget));
            container.has_widget = false;
            widget = widget.with_inner(own);
        }
        container.set_widget(Box::new(widget));
        container.reactive = true;
        container.children = elements;
        container
    }

    /// 响应式动态宿主：同 [`list_signal`](Self::list_signal)，但容器是**普通列容器**（非滚动）——
    /// 子元素按正常 col 布局，`weight`/`fill` 能拿到确定高度。适合"信号变化时整体重建一段
    /// 结构随状态变化的子树"（如列集随类别切换的表格），且内容自带滚动或无需滚动的场景。
    /// （滚动容器按无限高度测量子元素，内含 `weight` 正文的表格会高度崩塌——此时用本方法。）
    pub fn host_signal<T>(data: Signal<Vec<T>>, build_fn: impl Fn(T) -> Self + 'static) -> Self
    where
        T: Clone + 'static,
    {
        let build_fn = std::rc::Rc::new(build_fn);
        // 首批子树的构建期信号交给 widget 的作用域，理由同 `list_signal`。
        let mut rows = crate::signal::SignalScope::new();
        let initial: Vec<Self> =
            rows.collect(|| data.get().into_iter().map(|item| build_fn(item)).collect());
        let build_fn_clone = build_fn.clone();
        let widget = dyn_list::DynList::with_scope(data, move |item: T| build_fn_clone(item), rows);
        let mut container = Self::col().fill();
        container.set_widget(Box::new(widget));
        container.reactive = true;
        for el in initial {
            container.children.push(el);
        }
        container
    }

    /// **可手动排序的列表**：每行前置一个拖动手柄，按住手柄上下拖动即可调整顺序。
    ///
    /// 面向设置类应用——行内可以放任意控件（开关、下拉、按钮），拖拽走独立手柄
    /// 因而不与它们抢事件。行高允许不等（带副标题/徽章的表单行），让位算法按实际
    /// 高度重新堆叠。
    ///
    /// 默认 [`CommitMode::Children`]：内部直接重排子节点，**不重建行**，故行内控件
    /// 状态天然保留。若列表由数据信号驱动，用 [`commit_mode`](Self::commit_mode)
    /// 切到 `Callback`，由应用在回调里更新数据。
    ///
    /// 拖动中按 `Esc` 取消，行动画回到原位且不触发回调。
    ///
    /// # 示例
    /// ```ignore
    /// use windui::prelude::*;
    /// let order = signal(vec![0usize, 1, 2]);
    /// Element::reorder_list(vec![
    ///     form_row("拼音方案", enabled_a),
    ///     form_row("五笔方案", enabled_b),
    /// ])
    /// .on_reorder(move |_ctx, from, to| {
    ///     order.update(|v| { let x = v.remove(from); v.insert(to, x); });
    /// })
    /// ```
    pub fn reorder_list(rows: Vec<Element>) -> Self {
        let ctl = reorder::new_ctl();
        let mut container = Self::col().width_match();
        for row in rows {
            let handle = reorder::handle_element(&ctl);
            container = container.child(
                Self::row()
                    .width_match()
                    .cross(Align::Center)
                    // 手柄在前：与 macOS 设置、VS Code 等一致，也让整列手柄对齐成一条竖线。
                    .child(handle)
                    .child(row.weight(1.0)),
            );
        }
        container.set_widget(Box::new(reorder::ReorderList::new(
            ctl,
            reorder::CommitMode::Children,
        )));
        container.reactive = true;
        container
    }

    /// **数据驱动的可手动排序列表**：行由 `Signal<Vec<T>>` 生成，信号变化即整体重建。
    ///
    /// 与 [`reorder_list`](Self::reorder_list) 的分工：
    ///
    /// - `reorder_list` 面向**固定若干行**，内部直接重排子节点，顺序只活在节点树里；
    ///   应用无法把顺序**推回**控件（「恢复默认」「重新载入配置」这类反向同步做不到）。
    /// - 本方法把顺序的真相源交给数据信号：拖拽只经 [`on_reorder`](Self::on_reorder)
    ///   上报意图，由应用改信号，控件据此重建行。因此反向同步天然成立。
    ///
    /// 手柄的位置由 `row_fn` 的第二个参数交还给调用方，**必须**把它放进返回的元素树里，
    /// 否则该行拖不动。之所以不像 `reorder_list` 那样自动前置：行若有整体选中背景/
    /// 左缘指示条，手柄并排在外会被排除在选中视觉之外；更要紧的是——
    ///
    /// > **手柄不能是 `clickable()` 容器的后代**。`Clickable` 消费 `Down`/`Up`，
    /// > 冒泡在它那里就断了，事件根本到不了列表（见 `Tree::dispatch_pointer` 的
    /// > `consumed → break`）。整行可点的列表请把手柄放进 `stack` 里当同级覆盖层，
    /// > 与可点行并列而非嵌套。
    ///
    /// 提交模式固定为 [`CommitMode::Callback`]——children 归数据管，控件不越权重排。
    ///
    /// # 示例
    /// ```ignore
    /// use windui::prelude::*;
    /// let order = signal(vec!["拼音".to_string(), "五笔".to_string()]);
    /// let o = order;
    /// Element::reorder_list_signal(order, |name, handle| {
    ///     Element::row().width_match().cross(Align::Center)
    ///         .child(handle)
    ///         .child(Element::label(name).weight(1.0))
    /// })
    /// .on_reorder(move |_ctx, from, to| {
    ///     o.update(|v| { let x = v.remove(from); v.insert(to.min(v.len()), x); });
    /// })
    /// ```
    pub fn reorder_list_signal<T: Clone + 'static>(
        data: Signal<Vec<T>>,
        row_fn: impl Fn(T, Element) -> Element + 'static,
    ) -> Self {
        let ctl = reorder::new_ctl();
        let row_fn: std::rc::Rc<dyn Fn(T, Element) -> Element> = std::rc::Rc::new(row_fn);
        let mut container = Self::col().width_match();
        for item in data.get() {
            container = container.child(row_fn(item, reorder::handle_element(&ctl)));
        }
        let source = reorder::signal_rows(data, row_fn, ctl.clone());
        let mut list = reorder::ReorderList::new(ctl, reorder::CommitMode::Callback);
        list.set_source(source);
        container.set_widget(Box::new(list));
        container.reactive = true;
        container
    }

    /// 重排完成回调：`(ctx, 原下标, 新下标)`。顺序未变化时不触发。
    /// 仅 [`Element::reorder_list`] 与 [`Element::reorder_list_signal`] 可用。
    #[track_caller]
    pub fn on_reorder(mut self, f: impl FnMut(&mut EventCtx, usize, usize) + 'static) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<reorder::ReorderList>())
        {
            Some(rl) => rl.set_on_reorder(Box::new(f)),
            None => debug_assert!(false, "on_reorder() 只能用于 Element::reorder_list(..)"),
        }
        self
    }

    /// 提交模式（见 [`CommitMode`]）。[`Element::reorder_list`] 与
    /// [`Element::reorder_list_signal`] 都接受——两者挂的是同一个控件，故设置器不区分。
    ///
    /// 真正该调它的只有 `reorder_list`（默认 [`CommitMode::Children`]，需要改数据驱动时
    /// 换成 [`CommitMode::Callback`]）。`reorder_list_signal` 建出来就是 `Callback`，
    /// **不要**再改回 `Children`：那会让顺序被落实两遍——控件先自行重排 `children`，
    /// 回调改的数据信号紧接着又重建整批行。
    #[track_caller]
    pub fn commit_mode(mut self, mode: reorder::CommitMode) -> Self {
        match self
            .widget
            .as_any_mut()
            .and_then(|a| a.downcast_mut::<reorder::ReorderList>())
        {
            Some(rl) => rl.set_mode(mode),
            None => debug_assert!(
                false,
                "commit_mode() 只能用于 Element::reorder_list(..) / Element::reorder_list_signal(..)"
            ),
        }
        self
    }

    /// 带前置图标的单选列表：`items` 为 (标签, 图标内容) 列表。其余同 `list`。
    /// 图标用 `ImageContent`，可链 `.fit()`/状态换图等；行图标随选中/悬停状态调制。
    pub fn list_icons(
        items: Vec<(impl Into<TextContent>, ImageContent)>,
        selected: Signal<usize>,
    ) -> Self {
        let mut scroll = Self::scroll().fill();
        for (i, (label, icon)) in items.into_iter().enumerate() {
            let row = list::ListRow::new(label, selected, i).icon_content(icon);
            scroll = scroll.child(Self::base(Layout::None).widget(row).width_match());
        }
        scroll
    }

    /// 带 chevron 的导航行：左标签 + 右侧 `>`，悬停高亮，点击/回车触发 `.on_click(...)`。
    /// 适合"钻入子页 / 打开子设置"的设置行。无持久选中态——需要选中高亮的导航用 `list`。
    pub fn nav_row(label: impl Into<TextContent>) -> Self {
        Self::base(Layout::None)
            .widget(nav::NavRow::new(label))
            .width_match()
    }

    /// 可折叠分组：点击标题行展开 / 收起 `body`。`expanded` 绑定展开状态，
    /// body 经 `visible_when(expanded)` 显隐——收起时不占布局、不参与命中。
    /// 标题行右侧三角随状态翻转（展开向下 / 收起向右）。
    pub fn collapsible(
        title: impl Into<TextContent>,
        expanded: Signal<bool>,
        body: Element,
    ) -> Self {
        let header = Self::base(Layout::None)
            .widget(nav::CollapsibleHeader::new(title, expanded))
            .width_match();
        let show = expanded;
        Element::col()
            .width_match()
            .child(header)
            .child(Self::reveal_body(body).visible_when(move || show.get()))
    }

    /// 折叠内容的默认进出场：未自带过渡时淡入 + 高度展开（`Presence::reveal()`）。
    fn reveal_body(body: Element) -> Element {
        let p = body.presence.unwrap_or(presence::Presence::reveal());
        body.transition(p)
    }

    /// 手风琴（多面板折叠卡片）：带边框/圆角的卡片，逐面板「标题头 + 可折叠内容」，
    /// 面板间分隔线。**单开互斥**版——`selected` 共享选中面板下标，`None` = 全收起，
    /// 初值即默认展开项。点击某面板头展开它会自动收起其它面板。
    ///
    /// 与 [`Element::tabs`] 的 `Signal<usize>` 差一个 `Option`：标签页恒有一页选中，
    /// 手风琴可以全收起。
    pub fn accordion(
        selected: Signal<Option<usize>>,
        panels: Vec<(impl Into<TextContent>, Element)>,
    ) -> Self {
        Self::accordion_impl(panels, |i| nav::ExpandState::Single {
            sel: selected,
            index: i,
        })
    }

    /// 手风琴**多开**版：各面板独立展开/收起、互不影响（初始全部收起）。
    pub fn accordion_multi(panels: Vec<(impl Into<TextContent>, Element)>) -> Self {
        Self::accordion_impl(panels, |_| {
            nav::ExpandState::Multi(crate::signal::signal(false))
        })
    }

    /// 手风琴共用组装：外层卡片 + 逐面板（首面板前不加分隔线）头与显隐 body。
    /// `make_state(i)` 决定第 i 个面板的展开模型（单开共享索引 / 多开独立布尔）。
    fn accordion_impl(
        panels: Vec<(impl Into<TextContent>, Element)>,
        make_state: impl Fn(usize) -> nav::ExpandState,
    ) -> Self {
        // 四色改用主题角色延迟解析（运行期换主题自动跟随）；corner 为度量，构建期取值即可
        // （换主题不改圆角，符合预期）。
        use crate::style::Role;
        let corner = {
            let th = crate::theme::current();
            th.accordion.corner(&th.metrics)
        };
        let mut card = Element::col()
            .width_match()
            .bg_role(Role::Surface)
            .border_role(Role::AccordionBorder, 1)
            .corner(corner);
        for (i, (title, body)) in panels.into_iter().enumerate() {
            if i > 0 {
                card = card.child(
                    Element::base(Layout::None)
                        .width_match()
                        .height(1)
                        .bg_role(Role::Divider),
                );
            }
            let state = make_state(i);
            let header = Self::base(Layout::None)
                .widget(nav::AccordionHeader::new(title, state.clone()))
                .width_match()
                .bg_role(Role::AccordionHeaderBg);
            let show = state.clone();
            card = card
                .child(header)
                .child(Self::reveal_body(body).visible_when(move || show.is_expanded()));
        }
        card
    }

    /// 确定进度条（绑定 `Signal<f32>`，值域 0.0..=1.0）。
    pub fn progress(value: Signal<f32>) -> Self {
        Self::base(Layout::None).widget(progress::ProgressBar::determinate(value))
    }
    /// 不确定进度条（忙碌动画）。需要宿主按帧驱动（仅可见时消耗 CPU）。
    pub fn progress_indeterminate() -> Self {
        Self::base(Layout::None).widget(progress::ProgressBar::indeterminate())
    }

    /// 垂直滚动容器：内容超出视口时可滚轮滚动并裁剪。
    pub fn scroll() -> Self {
        let mut e = Self::base(Layout::Scroll).widget(containers::ScrollWidget::default());
        e.clip_children = true;
        e
    }

    /// 滚动容器可滚动的方向，默认 [`ScrollAxis::Vertical`](crate::spec::ScrollAxis)。
    ///
    /// 子节点仍纵向堆叠；可滚的方向上子节点按内容长度测量（`Match` 视同 `Wrap`），
    /// 超出视口的部分可滚动。只横向滚动时，`height_match()` 的子节点取视口高。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// let strip = Element::scroll()
    ///     .scroll_axis(ScrollAxis::Horizontal)
    ///     .width_match()
    ///     .child(Element::row().spacing(8).children((0..20).map(|i| Element::button(format!("卡片 {i}")))));
    /// ```
    ///
    /// 只能用于 [`Element::scroll`]，链到别的元素上 debug 期 panic。
    #[track_caller]
    pub fn scroll_axis(mut self, axis: crate::spec::ScrollAxis) -> Self {
        debug_assert!(
            matches!(self.layout, Layout::Scroll),
            "scroll_axis() 只能用于 Element::scroll()"
        );
        self.scroll_axis = axis;
        self
    }

    /// 跟随底部（聊天 / 日志视图）：首次布局滚到底；之后每次布局，若上一帧视口底边距内容
    /// 底边 ≤ 4 逻辑像素（"在底部"），内容变高后仍保持在底部；用户向上翻看后保持 `scroll_y`
    /// 不变，翻回底部即恢复跟随。
    ///
    /// 只能用于滚动容器（[`Element::scroll`] 与 [`Element::list_signal`]），链到别的元素上
    /// debug 期 panic。
    #[track_caller]
    pub fn stick_to_bottom(mut self, on: bool) -> Self {
        debug_assert!(
            matches!(self.layout, Layout::Scroll),
            "stick_to_bottom() 只能用于滚动容器（Element::scroll / list_signal）"
        );
        self.scroll_ext
            .get_or_insert_with(Default::default)
            .stick_to_bottom = on;
        self
    }

    /// 把滚动位置双向绑定到信号（`scroll_y`，`i32` 直绑，与 `Node.scroll_y` 同形）：
    /// - 容器侧变化（滚轮 / 触摸平移 / 惯性 / 钳制 / `stick_to_bottom` 的改写）→ 下一帧
    ///   布局前写回信号；
    /// - 外部写信号 → 下一次布局的同步相位消费（arrange 钳制后生效）。
    ///
    /// 消费与写回都做值/版本比较防抖：无事即不标脏。多个容器绑同一个信号 = 等偏移联动
    /// （同帧收敛）。初始位置请**先 `set` 再 build**——首帧按「外部写入」消费，预设值生效。
    ///
    /// 只能用于**纵向**滚动容器（[`Element::scroll`] 与 [`Element::list_signal`]），
    /// 链到别的元素上 debug 期 panic。钳制不在绑定层做：越界值由 arrange 钳回、下一帧
    /// 写回真值（晚 1-2 帧对齐，无正确性问题）。与 `stick_to_bottom` / `preserve_on_prepend`
    /// 正交可同开——那些是容器自洽行为，绑定是容器↔应用的双向通道。
    ///
    /// **绑定期间信号须保持存活**：容器节点活着而信号被 `dispose`（手动或
    /// `SignalScope` 早收），每次布局读到死句柄会 panic——症状离因很远，别提前回收。
    #[track_caller]
    pub fn scroll_position(mut self, s: Signal<i32>) -> Self {
        debug_assert!(
            matches!(self.layout, Layout::Scroll),
            "scroll_position() 只能用于滚动容器（Element::scroll / list_signal）"
        );
        debug_assert!(
            !s.is_derived(),
            "scroll_position() 需要可写信号；Signal::map 的派生信号只读"
        );
        debug_assert!(
            self.scroll_axis.vertical(),
            "scroll_position() 一期仅支持纵向滚动容器"
        );
        self.scroll_ext
            .get_or_insert_with(Default::default)
            .scroll_bound = Some(crate::core::ScrollBind::new(s));
        self
    }

    /// 头部插入锚定（聊天"加载更早消息"）：数据更新后若在原第一个可见行**之前**插入了新行，
    /// `scroll_y` 随之增加，使原第一个可见行在视口中的位置不变。与 `stick_to_bottom` 同开时，
    /// 在底部以跟随为准。锚点行靠键复用的节点认：该行本身被重建或删除则不调整。
    ///
    /// 只能用于 [`Element::list_signal`] 生成的滚动列表，链到别的元素上 debug 期 panic。
    #[track_caller]
    pub fn preserve_on_prepend(mut self, on: bool) -> Self {
        debug_assert!(
            matches!(self.layout, Layout::Scroll) && self.reactive,
            "preserve_on_prepend() 只能用于 Element::list_signal(..)"
        );
        self.scroll_ext
            .get_or_insert_with(Default::default)
            .preserve_on_prepend = on;
        self
    }

    /// 滚动边缘回调：到达顶部（`scroll_y == 0`）或底部（距底 ≤ 4 逻辑像素）时触发一次；
    /// 离开该边缘超过 16 逻辑像素后重新武装。内容不足一屏不触发；初始就停在边缘不算"到达"
    /// （首次看到可滚动内容只记基线）。回调在布局之后调用，其 `EventCtx` 副作用（toast 等）
    /// 不上交，请在回调里改信号。
    ///
    /// 只能用于滚动容器（[`Element::scroll`] 与 [`Element::list_signal`]），链到别的元素上
    /// debug 期 panic。
    #[track_caller]
    pub fn on_scroll_edge(
        mut self,
        f: impl FnMut(&mut EventCtx, crate::core::ScrollEdge) + 'static,
    ) -> Self {
        debug_assert!(
            matches!(self.layout, Layout::Scroll),
            "on_scroll_edge() 只能用于滚动容器（Element::scroll / list_signal）"
        );
        self.scroll_ext.get_or_insert_with(Default::default).on_edge = Some(Box::new(f));
        self
    }

    /// 水平分隔线。背景用主题角色，运行期换主题自动跟随。
    pub fn divider() -> Self {
        Self::base(Layout::None)
            .width_match()
            .height(1)
            .bg_role(crate::style::Role::Divider)
    }

    /// 可拖动分栏：`first` 与 `second` 沿 `axis` 排布，中间一条分隔条，拖动它改写
    /// `ratio`（第一栏占比，0..1）。两栏经 [`weight_when`](Self::weight_when) 读同一个
    /// 信号，故拖动只触发重排、不重建子树。比例存在信号里，应用可持久化（记住上次的
    /// 分栏位置）或从外部改（快捷键「均分」写 0.5）。默认分隔条 6px、比例钳在 0.1..=0.9，
    /// 要改用 [`split_opts`](Self::split_opts)。
    ///
    /// 返回的是那个线性容器本身，尺寸请自行 `fill()` / `weight(..)`。
    pub fn split(axis: Axis, first: Element, second: Element, ratio: Signal<f32>) -> Self {
        Self::split_opts(axis, first, second, ratio, split::SplitOpts::default())
    }

    /// 带参数的 [`split`](Self::split)。
    pub fn split_opts(
        axis: Axis,
        first: Element,
        second: Element,
        ratio: Signal<f32>,
        opts: split::SplitOpts,
    ) -> Self {
        let container = match axis {
            Axis::Horizontal => Element::row(),
            Axis::Vertical => Element::col(),
        };
        let handle = Element::leaf().widget(split::SplitHandle::new(axis, ratio, opts));
        let handle = match axis {
            Axis::Horizontal => handle.width(opts.thickness).height_match(),
            Axis::Vertical => handle.height(opts.thickness).width_match(),
        };
        container
            .cross(Align::Stretch)
            .child(first.weight_when(move || ratio.get()))
            .child(handle)
            .child(second.weight_when(move || 1.0 - ratio.get()))
    }

    /// 标签页：顶部标签条切换、下方内容区按选中项显隐。
    /// `selected` 绑定当前选中索引，`pages` 为 (标题, 页面) 列表。
    /// 标题接受 `impl Into<TextContent>`，与 `dropdown`/`list` 的选项类型一致：传
    /// [`t!`](crate::t) 时换语言自动跟随。
    pub fn tabs(selected: Signal<usize>, pages: Vec<(impl Into<TextContent>, Element)>) -> Self {
        let mut items = Vec::new();
        let mut content = Self::tab_content();
        let motion = Self::tab_motion(selected);
        for (i, (title, page)) in pages.into_iter().enumerate() {
            items.push(containers::TabItem::new(title));
            content = content.child(Self::tab_page(page, selected, i, &motion));
        }
        Self::tabs_frame(items, selected, content, containers::TabStyle::Underline)
    }

    /// 带前置图标的标签页：`pages` 为 (标题, 图标内容, 页面) 列表。其余同 `tabs`。
    /// 标签图标随选中/悬停状态调制。
    pub fn tabs_icons(
        selected: Signal<usize>,
        pages: Vec<(impl Into<TextContent>, ImageContent, Element)>,
    ) -> Self {
        let mut items = Vec::new();
        let mut content = Self::tab_content();
        let motion = Self::tab_motion(selected);
        for (i, (title, icon, page)) in pages.into_iter().enumerate() {
            items.push(containers::TabItem::new(title).icon_content(icon));
            content = content.child(Self::tab_page(page, selected, i, &motion));
        }
        Self::tabs_frame(items, selected, content, containers::TabStyle::Underline)
    }

    /// 胶囊式标签页：选中项为 accent 实底圆角胶囊、白字，胶囊在标签间滑动；无基线。
    /// 签名与 [`tabs`](Self::tabs) 一致，仅视觉风格不同。
    pub fn tabs_pill(
        selected: Signal<usize>,
        pages: Vec<(impl Into<TextContent>, Element)>,
    ) -> Self {
        let mut items = Vec::new();
        let mut content = Self::tab_content();
        let motion = Self::tab_motion(selected);
        for (i, (title, page)) in pages.into_iter().enumerate() {
            items.push(containers::TabItem::new(title));
            content = content.child(Self::tab_page(page, selected, i, &motion));
        }
        Self::tabs_frame(items, selected, content, containers::TabStyle::Pill)
    }

    /// 逐项定制的标签页：`pages` 为 (标签项, 页面) 列表，`style` 选下划线或胶囊。
    ///
    /// 与 [`tabs`](Self::tabs) 系列的区别只在于**标签项由调用方构造**，因而能用上
    /// [`TabItem`](containers::TabItem) 上那些三个便捷构造器不暴露的能力——目前是
    /// [`enabled`](containers::TabItem::enabled)（逐项禁用）与
    /// [`icon_content`](containers::TabItem::icon_content)（前置图标），两者可叠加。
    /// 不需要这些就用 `tabs` / `tabs_icons` / `tabs_pill`，它们更短。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # use windui::ui::containers::{TabItem, TabStyle};
    /// # let (sel, has_examples) = (signal(0usize), signal(false));
    /// # let (a, b) = (Element::col(), Element::col());
    /// Element::tabs_items(
    ///     sel,
    ///     vec![
    ///         (TabItem::new("释义"), a),
    ///         // 本次查询没有例句：留在原位置灰，而不是把这一项摘掉
    ///         (TabItem::new("例句").enabled(has_examples), b),
    ///     ],
    ///     TabStyle::Underline,
    /// );
    /// ```
    ///
    /// 禁用项灰显、悬停不亮、点击与键盘都跳过它；方向键**跳过**而不是停在上面。
    /// 选中项本身被禁用时不会自动改选——那是数据的问题，替调用方猜该跳到哪一项，
    /// 猜错比不动更难查。
    pub fn tabs_items(
        selected: Signal<usize>,
        pages: Vec<(containers::TabItem, Element)>,
        style: containers::TabStyle,
    ) -> Self {
        let mut items = Vec::new();
        let mut content = Self::tab_content();
        let motion = Self::tab_motion(selected);
        for (i, (item, page)) in pages.into_iter().enumerate() {
            items.push(item);
            content = content.child(Self::tab_page(page, selected, i, &motion));
        }
        Self::tabs_frame(items, selected, content, style)
    }

    /// 标签页内容区：各页叠放在同一处，切换时旧页离场、新页进场交叠播放。不裁剪：
    /// 滑动只有 24px 且同时在淡，短暂越出一点比把贴边控件的焦点环、投影常年裁掉好。
    fn tab_content() -> Self {
        Element::stack().fill().weight(1.0)
    }

    /// 标签页切换方向：选中下标变大，新页从右侧滑入、旧页向左滑出；变小反之。
    ///
    /// 各页在显隐翻转那一帧各自来问一次。第一个来问的发现选中值变了，记下方向；后来的
    /// 读到同一个方向——同一次切换里进场页与离场页方向必然一致。自己声明了过渡的页面不来问，
    /// 只在这类页面之间切换时记录会落后，下一次方向可能取旧值（只差 24px 的滑向，不另处理）。
    fn tab_motion(selected: Signal<usize>) -> Rc<dyn Fn(bool) -> i32> {
        let prev = Cell::new(selected.get());
        let dir = Cell::new(1);
        Rc::new(move |entering| {
            let cur = selected.get();
            if cur != prev.get() {
                dir.set(if cur > prev.get() { 1 } else { -1 });
                prev.set(cur);
            }
            if entering {
                dir.get()
            } else {
                -dir.get()
            }
        })
    }

    /// 一页内容：只在选中时显示，切换时淡入淡出并按方向横向滑动（减弱动效档只淡入淡出）。
    /// 页面自己声明了过渡的保留原样。
    fn tab_page(
        page: Element,
        selected: Signal<usize>,
        i: usize,
        motion: &Rc<dyn Fn(bool) -> i32>,
    ) -> Self {
        let mut page = page.fill().visible_when(move || selected.get() == i);
        if page.presence.is_none() {
            page.presence = Some(presence::Presence::fade().slide(TAB_SLIDE, 0));
            page.presence_dir = Some(motion.clone());
        }
        page
    }

    /// 标签条放不下时的处理方式（默认 [`TabOverflow::Scroll`](containers::TabOverflow::Scroll)：
    /// 右端出现「上一个 / 下一个」按钮、滚轮可滚；[`Collapse`](containers::TabOverflow::Collapse)
    /// 则把未选中项收成只剩图标）。只能链在 `tabs` / `tabs_icons` / `tabs_pill` / `tabs_items`
    /// 之后——debug 构建下误用会 panic 提示，release 下静默忽略。
    #[track_caller]
    pub fn tab_overflow(mut self, mode: containers::TabOverflow) -> Self {
        let bar = self.children.first_mut().and_then(|bar| {
            bar.widget
                .as_any_mut()
                .and_then(|a| a.downcast_mut::<containers::TabBar>())
        });
        match bar {
            Some(b) => b.set_overflow(mode),
            None => debug_assert!(false, "tab_overflow() 只能用于 Element::tabs*(..)"),
        }
        self
    }

    /// `tabs` / `tabs_icons` / `tabs_pill` 的共同骨架：整条标签条是**一个**
    /// [`containers::TabBar`] 自绘节点（滑动选中滑块要跨标签的布局信息，拆成多节点就
    /// 拿不到），下方是内容区。条高与（下划线风格的）贯穿基线均由 TabBar 自己按主题决定，
    /// 故这里不设固定高、也不额外加 divider。
    fn tabs_frame(
        items: Vec<containers::TabItem>,
        selected: Signal<usize>,
        content: Element,
        style: containers::TabStyle,
    ) -> Self {
        let bar = Element::base(Layout::None)
            .widget(containers::TabBar::new(items, selected).style(style))
            .width_match();
        let gap = crate::theme::current().metrics.space_md;
        Element::col().fill().spacing(gap).child(bar).child(content)
    }

    /// 模态对话框：全窗半透明遮罩 + 居中内容，遮罩吞掉指针事件实现模态。
    /// `show` 绑定显示标志。
    ///
    /// **面板可拖动**：按住面板顶部约 52px 的区域（通常正是标题行）即可把对话框拖开，
    /// 去看它盖住的内容。落在这条带里的按钮/输入框照常响应点击。拖动写的是
    /// `Node::offset`（视觉位移、布局不变），故只对**当次**生效——关掉再弹出回到居中。
    /// 拖动**不要求**面板整体留在窗口内，只保证拖动带还留得住、抓得回来，
    /// 细节见 `containers::DIALOG_DRAG_BAND_H`。
    ///
    /// 无边框窗口下遮罩对**窗口拖动区判定**透明（`ModalScrim::scrim_passthrough`）：
    /// 对话框弹出后自绘标题栏仍可拖窗，窗口按钮则照旧被模态屏蔽。因此 `content`
    /// 面板须自带背景（`bg_role(Role::Surface)` 等），否则面板空白区会穿透遮罩、
    /// 让其下的标题栏被误判成拖动区。
    ///
    /// 要在面板右上角加一个不抢视觉的小 ×，用 [`dialog_closable`](Self::dialog_closable)。
    pub fn dialog(show: Signal<bool>, content: Element) -> Self {
        Self::dialog_frame(show, content, None)
    }

    /// 同 [`dialog`](Self::dialog)，额外在面板**右上角**叠一个小关闭按钮。
    ///
    /// 按钮只有一个淡色的 ×、无背景无边框，压在面板已有内容之上而不占布局位——这是
    /// 刻意的：它是"随手关掉"的兜底入口，不该跟底栏的「取消」抢注意力，更不该把已经
    /// 排好的标题行挤变形。也正因为它压在上面，**面板顶部右侧已有控件的对话框不要用它**，
    /// 会盖住；那种情况用 [`dialog`](Self::dialog) 即可，ESC 与底栏按钮都还在。
    ///
    /// `on_close` 通常是 `move |_| show.set(false)`，与底栏「取消」做同一件事。
    pub fn dialog_closable(
        show: Signal<bool>,
        content: Element,
        on_close: impl FnMut(&mut EventCtx) + 'static,
    ) -> Self {
        Self::dialog_frame(show, content, Some(Box::new(on_close)))
    }

    /// `dialog` / `dialog_closable` 的共同骨架。
    fn dialog_frame(show: Signal<bool>, content: Element, on_close: Option<ClickFn>) -> Self {
        // 有关闭按钮时把面板与 × 并进一层 stack：遮罩必须**恒只有一个子**，拖动就是
        // 挪它（见 `ModalScrim::panel`）。两者分作遮罩的两个子会拖散架。
        let panel = match on_close {
            None => content,
            Some(click) => {
                let th = crate::theme::current();
                let close = Element::icon_button("\u{2715}")
                    .size(24, 24)
                    .font_size(11.0)
                    .fg_role(crate::style::Role::TextMuted)
                    // 右上角：stack 里一个 align 管两轴、End 只能是右下，故分轴给值。
                    .align_xy(Align::End, Align::Start)
                    .margin(th.metrics.space_sm)
                    .on_click(click);
                Element::stack().child(content).child(close)
            }
        };
        // 遮罩自己带着显示信号，`build` 时登记进所属 `Tree`，使 ESC / WM_CLOSE 能优先
        // 关闭此对话框。登记推迟到 build 而非在此直接做，是为了让归属跟着树走——
        // 否则同线程多窗口下，先构建的那棵树会把后构建的对话框一并收走。
        //
        // `reactive()` 是拖动位移的复位钩子：每次 layout 前调 `ModalScrim::on_update`，
        // 在那里识别"重新弹出"并把位移清零。
        //
        // 进出场：遮罩连同面板整体淡入淡出，面板另外从 0.96 倍放大（只缩放不再淡，否则透明度相乘）。
        // 面板的过渡初值按"遮罩未弹出"落定（见 `build_in`），故第一次弹出也会进场。
        Element::stack()
            .fill()
            .widget(containers::ModalScrim::new(show))
            // 走角色而非构建期取色：运行期换主题（亮→暗换一档遮罩浓度）要跟得上。
            .bg_role(crate::style::Role::Scrim)
            .visible_when(move || show.get())
            .transition(presence::Presence::fade())
            .reactive()
            .child({
                // 面板自己声明了过渡就尊重它（与 `popup` 同口径）。
                let p = panel
                    .presence
                    .unwrap_or(presence::Presence::default().scale(0.96));
                panel.align(Align::Center).transition(p)
            })
    }

    /// 带标题栏 + 关闭按钮 + 底栏的对话框面板（在 `dialog` 遮罩之上居中）。
    /// `width` 为面板逻辑宽（标题区靠它分配 title/×）；`on_close` 点右上 × 触发
    /// （通常 `show.set(false)`）；`body` 为内容；`footer` 为底部按钮行（调用方组织，
    /// 用 `Element::flex_spacer()` 把按钮推到右侧）。
    pub fn dialog_panel(
        show: Signal<bool>,
        title: impl Into<TextContent>,
        width: i32,
        on_close: impl FnMut(&mut EventCtx) + 'static,
        body: Element,
        footer: Element,
    ) -> Self {
        let th = crate::theme::current();
        let header = Element::row()
            .width_match()
            .cross(Align::Center)
            .child(
                // 单行：标题行高度要落在拖动带（`DIALOG_DRAG_BAND_H`）内，折行会把下半截
                // 挤出带外、按住拖不动。
                Element::label(title)
                    .font_size(th.metrics.font_lg)
                    .font_weight(crate::text::WEIGHT_SEMIBOLD)
                    .max_lines(1)
                    .fg_role(crate::style::Role::Text)
                    .weight(1.0),
            )
            .child(
                Element::icon_button("\u{2715}")
                    .size(28, 28)
                    .fg_role(crate::style::Role::TextMuted)
                    .on_click(on_close),
            );
        let panel = Element::col()
            .width(width)
            .bg_role(crate::style::Role::Surface)
            .corner(th.metrics.corner_lg)
            .padding(th.metrics.space_xl)
            .spacing(th.metrics.space_lg)
            .child(header)
            .child(body)
            .child(Self::button_row_spacing(footer, th.metrics.space_sm));
        Element::dialog(show, panel)
    }

    /// 底部按钮行没设间距（仍是 `row()` 的默认 0）时补上 `gap`：footer 在语义上就是一排
    /// 按钮，贴在一起没有任何场景是想要的。显式设过非 0 间距的保持原样。
    ///
    /// 只认**横排**（`row` / `flow`）：竖排的 footer 是别的结构，不替它做主。`spacing(0)` 与
    /// "没设"分不出来，故显式要贴紧的横排 footer 请用 `spacing(1)` 或再包一层。
    fn button_row_spacing(footer: Element, gap: i32) -> Element {
        match footer.layout {
            Layout::Linear {
                axis: Axis::Horizontal,
                spacing: 0,
                ..
            }
            | Layout::Flow { spacing: 0, .. } => footer.spacing(gap),
            _ => footer,
        }
    }

    /// **锚定浮层**：把 `content` 挂成本元素的浮层子节点，展开时贴在本元素正下方
    /// 浮在整个窗口内容之上。`open` 为展开信号。
    ///
    /// 与 [`dialog`](Self::dialog) 的分工：对话框是**模态**的，铺满全窗、压暗背景、
    /// 要求先处理完再继续；浮层是**非模态**的，只借用一小块地方，点别处即收起。
    /// 下拉面板、取色盘、日期选择这类「选完就走」的临时界面属于后者。
    ///
    /// 核心为它做三件普通子节点做不到的事（见 [`Node::overlay`]）：脱离父容器布局流、
    /// 在整棵树之后绘制且不受祖先裁剪、命中先于整棵树。此外还负责**轻量关闭**——
    /// 在浮层与本元素之外按下、或按 ESC，都会把 `open` 置 false。
    ///
    /// 展开/收起由调用方自己驱动（通常是本元素的 `on_click` 里 `open.set(!open.get())`）；
    /// 点在**本元素自身**上时核心不插手，正是为了不跟这个 toggle 打架。
    ///
    /// # 两条容易踩的约定
    ///
    /// - **`content` 的可见性由 `open` 独占**：本方法会覆盖 `content` 上已有的
    ///   `visible_signal` / `visible`。浮层的「展开」与「可见」是同一件事，留两个开关
    ///   只会制造出「登记为浮层却看不见」和「看得见却关不掉」两种半开状态。
    /// - **`content` 的宽度**：`.width(px)` 给定宽；`.width_match()` 与**锚点**（`self`）
    ///   同宽——下拉列表那种「跟触发器一样宽」的面板就写它。不设宽（Wrap）时按内容测量，
    ///   可用宽是整个窗口。
    ///
    /// # 示例
    /// ```
    /// use windui::prelude::*;
    /// let open = signal(false);
    /// let panel = Element::col()
    ///     .padding(12)
    ///     .bg_role(Role::Surface)
    ///     .child(Element::label("浮层内容"));
    /// let el = Element::button("展开")
    ///     .on_click(move |_| open.set(!open.get()))
    ///     .popup(open, panel);
    /// ```
    ///
    /// # 点在浮层外收起时，这一击要不要继续点到底下的控件
    ///
    /// 默认**继续**：同一击里既收起面板、又按到下面的按钮，一次操作办两件事。要「只收起、
    /// 不误触」（面板盖在一排按钮上、点空白处只想关面板）就在 `content` 上写
    /// [`dismiss_swallows_click(true)`](Self::dismiss_swallows_click)。
    pub fn popup(self, open: Signal<bool>, content: Element) -> Self {
        // 可见性直接绑 `open`：浮层的「展开」与「可见」是同一件事，分成两个开关只会
        // 制造出「登记为浮层却看不见」和「看得见却关不掉」两种半开状态。
        // 未声明过渡的浮层默认淡入 + 轻落（与菜单、下拉同一观感）；要瞬显瞬隐就自己声明
        // `.transition(Presence::default())`。
        let presence = content.presence.or(Some(presence::Presence::popover()));
        let content = Element {
            overlay: Some(open),
            presence,
            ..content
        }
        .visible_signal(open);
        self.child(content)
    }

    /// **交互式提示**：给本元素挂一个锚定在它**右侧**（放不下翻到左侧）的说明面板。
    ///
    /// 与 [`tooltip`](Self::tooltip) 的区别：tooltip 是跟着指针的纯绘制浮层，鼠标移不进去、
    /// 文字也选不了；hint 锚定在节点上，指针可以移进面板，面板里的文字可选中、Ctrl+C 复制。
    /// 悬停约 120ms 后弹出，离开后有 180ms 宽限；**点击锚点固定**，固定后移开不收，点别处、
    /// 按 ESC 或再点锚点才关。面板是带边框与柔和阴影的卡片，外观见
    /// [`TooltipTheme`](crate::theme::TooltipTheme)。要标题、或要拿到开合状态给锚点做
    /// 视觉反馈，用 [`hint_with`](Self::hint_with)。
    ///
    /// 同一节点上 hint 优先，tooltip 不再弹。**说明性、可能较长、需要复制用 hint；
    /// 控件名称一句话用 tooltip。** 面板里只有文本，要放控件请直接用 [`popup`](Self::popup)。
    ///
    /// 面板外观在**构建期**按当前主题定下；换主题后需重建树才会跟随。
    ///
    /// # 示例
    /// ```
    /// use windui::prelude::*;
    /// let tip = Element::label("ⓘ").hint("较长的说明文字，可以选中复制。");
    /// ```
    pub fn hint(self, text: impl Into<TextContent>) -> Self {
        self.hint_with(Hint::text(text))
    }

    /// 说明随信号变化的 [`hint`](Self::hint)：面板里始终显示信号的当前值。
    pub fn hint_signal(self, text: Signal<String>) -> Self {
        self.hint_with(Hint::signal(text))
    }

    /// 带选项的 [`hint`](Self::hint)：标题、绑定开合信号。
    pub fn hint_with(self, hint: Hint) -> Self {
        let th = crate::theme::current();
        let (tt, pal, m) = (&th.tooltip, &th.palette, &th.metrics);
        let open = hint.open.unwrap_or_else(|| crate::signal::signal(false));
        let title = hint.title.map(|t| t.resolve().into_owned());
        let doc = match hint.body {
            HintBody::Text(t) => {
                let t = t.resolve().into_owned();
                Element::rich(hint_doc(title.as_deref(), &t))
            }
            HintBody::Signal(sig) => {
                Element::rich_signal(sig.map(move |s| hint_doc(title.as_deref(), s)))
            }
        };
        let body = doc.line_height(tt.hint_line_height()).copy_menu(true);
        // 卡片式：默认走 surface / border / text（与应用其余浮层同调），而不是 tooltip 的反色；
        // 主题显式设了 bg/text/border 则以主题为准。
        let mut panel = Element::col()
            .padding_xy(tt.hint_pad_x(), tt.hint_pad_y())
            .max_width(tt.hint_max_width() as i32)
            .bg(tt.bg.unwrap_or(pal.surface))
            .corner(tt.corner.unwrap_or(m.corner_lg))
            .border(tt.border.unwrap_or(pal.border), 1)
            .shadow(tt.hint_shadow())
            .child(body);
        // 与锚点的间距是核心浮层摆放的固定 4px；指针跨过这道缝时悬停链会断，靠宿主的
        // 离开宽限接住（见 `app::hint`）。
        panel.overlay_right = true;
        let mut me = self.popup(open, panel);
        me.hint = true;
        me
    }

    /// 浮层的收起策略：在浮层与锚点之外按下而收起它时，这一击**到此为止**，不再命中底下的
    /// 控件（配对的抬起同样被吃掉）。默认 `false`——同一击里既关面板又按到下层控件。
    ///
    /// 写在传给 [`popup`](Self::popup) 的 `content` 上；用在没经 `popup` 登记的元素上无效。
    /// 只管「点外面收起」这一条路：点锚点本身仍交给触发器控件自己 toggle，ESC 收起本就不涉及
    /// 点击。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let open = signal(false);
    /// let panel = Element::col()
    ///     .child(Element::label("面板"))
    ///     .dismiss_swallows_click(true);
    /// let _ = Element::button("展开")
    ///     .on_click(move |_| open.set(!open.get()))
    ///     .popup(open, panel);
    /// ```
    pub fn dismiss_swallows_click(mut self, on: bool) -> Self {
        self.dismiss_swallow = on;
        self
    }

    /// **颜色选择器**：一枚当前色的色块，点开是浮在内容之上的取色面板。
    ///
    /// 面板含 SV 方块（饱和度 × 明度）、色相条、透明度条、HEX 输入框与一排预设色，
    /// 全部双向绑定到 `value`。点面板外或按 ESC 收起（走 [`Element::popup`] 的锚定
    /// 浮层，见 [`Node::overlay`](crate::core::Node::overlay)）。
    ///
    /// 要裁剪面板组成（去掉透明度、换预设色、只留一枚方块当触发器）用
    /// [`color_picker_opts`](Self::color_picker_opts)。
    ///
    /// # 示例
    /// ```
    /// use windui::prelude::*;
    /// let brand = signal(Color::hex(0x4C8BF5));
    /// let form = Element::col().child(Element::field("主题色", Element::color_picker(brand)));
    /// ```
    pub fn color_picker(value: Signal<Color>) -> Self {
        Self::color_picker_opts(value, color_picker::ColorPickerOpts::default())
    }

    /// 同 [`color_picker`](Self::color_picker)，可配置面板组成。
    ///
    /// # 示例
    /// ```
    /// use windui::prelude::*;
    /// let pen = signal(Color::hex(0xE03131));
    /// // 工具栏里的画笔颜色：只要一枚方色块，不要透明度也不要 HEX 框。
    /// let btn = Element::color_picker_opts(
    ///     pen,
    ///     ColorPickerOpts::default()
    ///         .alpha(false)
    ///         .hex(false)
    ///         .trigger_text(false),
    /// );
    /// ```
    pub fn color_picker_opts(value: Signal<Color>, opts: color_picker::ColorPickerOpts) -> Self {
        use color_picker::{
            AlphaBar, ColorPickerOpts, ColorTrigger, Hsva, HueBar, PickerState, PresetSwatch,
            SvArea, BAR_HEIGHT, SV_HEIGHT, SWATCH_SIZE,
        };
        let ColorPickerOpts {
            alpha,
            hex,
            presets,
            panel_width,
            trigger_text,
            open,
        } = opts;

        let th = crate::theme::current();
        let open = open.unwrap_or_else(|| crate::signal::signal(false));
        let init = value.get();
        let st = PickerState {
            value,
            hsva: crate::signal::signal(Hsva::from_color(init)),
            echo: crate::signal::signal(init),
            with_alpha: alpha,
            hex: hex.then(|| {
                let s = init.to_hex_string();
                color_picker::HexBox {
                    text: crate::signal::signal(s.clone()),
                    echo: crate::signal::signal(s),
                }
            }),
        };

        // 收 Element 而不是 Box<dyn Widget>：后者要给 Element 开一个绕过
        // `widget()` 那条 debug_assert 的公开入口，为省两行重复代码不值当。
        let bar = |el: Element| el.width_match().height(BAR_HEIGHT);
        let mut panel = Element::col()
            .width(panel_width)
            .padding(12)
            .spacing(10)
            .bg_role(crate::style::Role::Surface)
            .border_role(crate::style::Role::Border, 1)
            .corner(th.metrics.corner_lg)
            // 面板必须自带背景与投影：它浮在任意内容之上，透明的话下面的文字会透出来。
            .shadow(crate::style::Shadow::new(
                0.0,
                6.0,
                18.0,
                Color::rgba(0, 0, 0, 0x2E),
            ))
            .child(
                Element::leaf()
                    .widget(SvArea::new(st))
                    .width_match()
                    .height(SV_HEIGHT),
            )
            .child(bar(Element::leaf().widget(HueBar::new(st))));
        if alpha {
            panel = panel.child(bar(Element::leaf().widget(AlphaBar::new(st))));
        }
        if let Some(t) = st.hex.map(|hb| hb.text) {
            let value = st.value;
            panel = panel.child(
                Element::row()
                    .width_match()
                    .cross(Align::Center)
                    .spacing(8)
                    .child(
                        Element::label("HEX")
                            .font_size(crate::theme::current().metrics.font_xs)
                            .fg_role(crate::style::Role::TextMuted),
                    )
                    // 提示串跟着 alpha 走：开着透明度时 `Color::to_hex_string`
                    // 产出的是 9 字符的 #RRGGBBAA，提示写短一截会误导。
                    .child(
                        Element::text_input(t, if alpha { "#RRGGBBAA" } else { "#RRGGBB" })
                            .weight(1.0)
                            // 改完（回车 / 失焦）把框里的字收成标准色码：简写 `#FFF` 补全成
                            // `#FFFFFF`（打字途中不提交简写，见 `ColorTrigger::on_update`），
                            // 解析不了的半截退回当前颜色——否则它会一直挂在框里，与颜色对不上。
                            // 写回的是打完的色码，下一帧经打字那支照常提交。
                            .on_commit(move |_| {
                                let text = t.get();
                                let fixed = Color::from_hex_str(&text)
                                    .unwrap_or_else(|| value.get())
                                    .to_hex_string();
                                if fixed != text {
                                    t.set(fixed);
                                }
                            }),
                    ),
            );
        }
        if !presets.is_empty() {
            // 每行放得下几个由面板宽算，不写死：改 panel_width 时这排跟着走，
            // 不会突然溢出面板或在右边留一条空白。
            let inner = panel_width - 24;
            let per_row = ((inner + 6) / (SWATCH_SIZE + 6)).max(1) as usize;
            let mut grid = Element::col().width_match().spacing(6);
            for chunk in presets.chunks(per_row) {
                let mut row = Element::row().spacing(6);
                for &c in chunk {
                    row = row.child(
                        Element::leaf()
                            .widget(PresetSwatch::new(st, c))
                            .size(SWATCH_SIZE, SWATCH_SIZE),
                    );
                }
                grid = grid.child(row);
            }
            panel = panel.child(grid);
        }

        Element::leaf()
            .widget(ColorTrigger::new(st, open, trigger_text))
            // 三份状态（颜色 / HSVA / HEX 文本）的对齐挂在触发器的 on_update 上：
            // 触发器常驻，而面板只在展开时才存在——同步逻辑不能跟着面板一起消失。
            .reactive()
            .popup(open, panel)
    }

    /// 弹性空白：主轴方向占据剩余空间，把其后的兄弟元素推到另一端（如底栏「左按钮 … 右按钮」）。
    pub fn flex_spacer() -> Self {
        Element::stack().weight(1.0)
    }

    /// **表单行**：固定宽的标签列 + 紧随其后的控件。
    ///
    /// 经典表单排布——所有标签占同一宽度的一列，控件左缘因此对齐成一条竖线。
    /// 控件想占满剩余宽度就自己 `.width_match()`（如文本框、滑块），想保持原生尺寸
    /// 就什么都不做（如开关、复选框）。
    ///
    /// 控件要贴到行右缘（设置页那种「标签……开关」的排布）用
    /// [`setting_row`](Self::setting_row)；标签下还要一行说明用
    /// [`setting_row_desc`](Self::setting_row_desc)。
    ///
    /// 行高、标签列宽、间距全部取自 [`FormTheme`]，**不进签名**：同一应用里的表单行
    /// 必须整齐划一，逐行传尺寸只会让每处各写一个近似值。要整体调紧就改主题。
    ///
    /// # 可用的修饰符
    ///
    /// 返回的是拼好的 `row` 容器，**不是挂了 widget 的控件**。因此：
    ///
    /// - **可以**链容器/样式类修饰符：`.padding()` / `.margin_xy()` / `.bg_role()` /
    ///   `.corner()` / `.width()` / `.visible_when()` / `.enabled(false)`（禁用沿父链
    ///   继承，会一并禁掉行内控件）等。
    /// - **不能**链控件专属修饰符：`.intent()` / `.small()` / `.outline()` /
    ///   `.on_click()` 之类要 downcast 到具体 widget，挂到这里在 debug 下会
    ///   `debug_assert` 失败、release 下静默无效。要改控件外观请**加在传进来的
    ///   `control` 上**，那才是真控件。
    ///
    /// # 示例
    /// ```
    /// use windui::prelude::*;
    /// let volume = signal(0.6f32);
    /// let dark = signal(false);
    /// let form = Element::col()
    ///     .child(Element::field("音量", Element::slider(volume).width_match()))
    ///     // 意图色/尺寸加在控件上，不是加在 field 上。
    ///     .child(Element::field("主题", Element::switch(dark).small()));
    /// ```
    ///
    /// [`FormTheme`]: crate::theme::FormTheme
    pub fn field(label: impl Into<TextContent>, control: Element) -> Self {
        let th = crate::theme::current();
        let f = &th.form;
        Element::row()
            .width_match()
            .height(f.row_height())
            .cross(Align::Center)
            .spacing(f.gap(&th.metrics))
            .child(Self::form_label(label, f, &th.metrics).width(f.label_width()))
            .child(control)
    }

    /// **设置行**：标签占住左侧，控件贴到行右缘。
    ///
    /// 设置页的主流排布（macOS 系统设置 / Windows 设置皆然）：标签左对齐、控件右对齐，
    /// 中间留白随窗宽伸缩。与 [`field`](Self::field) 的差别只有这一点——那边是
    /// 固定标签列、控件紧跟标签；这里标签块吃掉剩余宽度，把控件推到右边。
    ///
    /// 行高同样取 [`FormTheme::row_height`]——放开关的行与放下拉的行必须一样高，
    /// 否则整列参差不齐。需要两行文字请用 [`setting_row_desc`](Self::setting_row_desc)，
    /// 那一种才按内容撑高。
    ///
    /// 可用/不可用的修饰符与 [`field`](Self::field) 完全相同，见那里的说明。
    ///
    /// # 示例
    /// ```
    /// use windui::prelude::*;
    /// let hide_bar = signal(false);
    /// let row = Element::setting_row("隐藏状态栏", Element::switch(hide_bar));
    /// ```
    ///
    /// [`FormTheme::row_height`]: crate::theme::FormTheme::row_height
    pub fn setting_row(label: impl Into<TextContent>, control: Element) -> Self {
        Self::setting_row_inner(label.into(), None, control)
    }

    /// 带副标题的[设置行](Self::setting_row)：标签下方再排一行小号弱化说明。
    ///
    /// 这一种**不定高**：高度由内容加 [`FormTheme::row_pad_y`](crate::theme::FormTheme::row_pad_y)
    /// 撑出来。副标题长短不一，定高只会把它挤出去。
    ///
    /// 做成独立构造器而非给 `setting_row` 加一个 `Option` 参数：`Option<impl Into<TextContent>>`
    /// 的 `None` 推断不出类型（调用方得写 `None::<&str>`），而退成 `Option<&str>` 又会让
    /// 这一个参数破例不收 `String`。两个各自说得清的签名比一个别扭的签名好，
    /// 也免得没有副标题的行——占多数——为此多写一个 `None`。
    ///
    /// # 示例
    /// ```
    /// use windui::prelude::*;
    /// let fuzzy = signal(true);
    /// let row = Element::setting_row_desc(
    ///     "模糊音纠错",
    ///     "z/zh、c/ch、s/sh 不区分",
    ///     Element::switch(fuzzy),
    /// );
    /// ```
    pub fn setting_row_desc(
        label: impl Into<TextContent>,
        desc: impl Into<TextContent>,
        control: Element,
    ) -> Self {
        Self::setting_row_inner(label.into(), Some(desc.into()), control)
    }

    /// `setting_row` / `setting_row_desc` 的共同骨架。
    fn setting_row_inner(label: TextContent, desc: Option<TextContent>, control: Element) -> Self {
        let th = crate::theme::current();
        let f = &th.form;
        // 左块吃掉剩余宽度，控件因此被推到右缘——比「标签定宽 + flex_spacer」少一个
        // 节点，且长标签能在整个左区换行而不是撞上定宽边界。
        let mut left = Element::col()
            .weight(1.0)
            .spacing(2)
            .child(Self::form_label(label, f, &th.metrics).width_match());
        let mut row = Element::row()
            .width_match()
            .cross(Align::Center)
            .spacing(f.gap(&th.metrics));
        match desc {
            // 带副标题：高度按内容撑开（副标题长短不一，定高会把它挤出去）。
            Some(d) => {
                // 取 `TextSubtle` 而非 `TextMuted`：行标题已是正文档，说明再压一档才
                // 拉得开层次；`TextMuted` 是**次级正文**的档位，用在这里会让说明与标题
                // 显得同重。四档文字色的强弱顺序由 style.rs 的单测锁着。
                let desc = Element::label(d.clone())
                    .font_size(f.desc_size(&th.metrics))
                    .fg_role(crate::style::Role::TextSubtle)
                    .width_match();
                left = left.child(Self::clamp_lines(desc, f.desc_max_lines(), d));
                row = row.padding_xy(0, f.row_pad_y(&th.metrics));
            }
            // 单行：定高，与 `field` 同一档，整列才对得齐。
            None => row = row.height(f.row_height()),
        }
        row.child(left).child(control)
    }

    /// 表单族共用的标签：字号/字重/文字色统一走 [`FormTheme`](crate::theme::FormTheme)。
    fn form_label(
        text: impl Into<TextContent>,
        f: &crate::theme::FormTheme,
        m: &crate::theme::Metrics,
    ) -> Self {
        let text = text.into();
        let el = Element::label(text.clone())
            .font_size(f.label_size(m))
            .font_weight(f.label_weight())
            .fg_role(crate::style::Role::Text);
        Self::clamp_lines(el, f.label_max_lines(), text)
    }

    /// 表单族的行数限制：`None` 原样返回；`Some(n)` 加末尾省略并挂上看全文的 tooltip。
    ///
    /// 截断与 tooltip 绑成一件事——截断意味着信息不完整，而 tooltip 是它唯一的兜底。
    /// 未真正截断时 `Tree::node_tooltip` 会按 `Label::text_truncated()` 自动不弹，
    /// 故短文本不会平白多出一个与可见文字相同的提示。
    ///
    /// 含换行的文本一样挂 tooltip：`Element::tooltip` 收多行之后，这里不再需要绕开它。
    /// 此前那条特例是为躲 `debug_assert` 而设的，代价是**多行说明被限行截断后连兜底
    /// 都没有**——恰恰是最需要看全文的那一类。
    ///
    /// 全文以 [`TextContent`] 原样挂上 tooltip（不在构建时 resolve）：传 `t!` 进来时，
    /// 换语言后悬停看到的全文与 label 显示的译文同步。
    fn clamp_lines(el: Element, max_lines: Option<usize>, full_text: TextContent) -> Self {
        let Some(n) = max_lines else { return el };
        el.max_lines(n)
            .truncate(crate::ui::Truncate::End)
            .tooltip(full_text)
    }

    /// **卡片**：标题 + 分隔线 + 内容，铺在 `Surface` 底色上的圆角容器。
    ///
    /// 分组内容的默认外壳。标题**不设固定高**，长标题在卡片宽度内换行、分隔线随之下移。
    ///
    /// 底色/圆角/内边距/标题字号取自 [`CardTheme`]。默认画 `Divider` 色 1px 描边：
    /// 整套主题关掉用 `theme.card.bordered = Some(false)`，单张卡片换色或去掉就在返回值上
    /// 链 `.border_role(..)` / `.border(c, 0)`——样式修饰符对这种组合容器有效
    /// （可用/不可用的修饰符同 [`field`](Self::field)）。
    ///
    /// # 示例
    /// ```
    /// use windui::prelude::*;
    /// let notify = signal(true);
    /// let ui = Element::card(
    ///     "通知",
    ///     Element::col()
    ///         .width_match()
    ///         .child(Element::field("推送", Element::switch(notify))),
    /// )
    /// .border_role(Role::Border, 1); // 样式修饰符可以链：描边换深一档
    /// ```
    ///
    /// [`CardTheme`]: crate::theme::CardTheme
    pub fn card(title: impl Into<TextContent>, body: Element) -> Self {
        let th = crate::theme::current();
        let c = &th.card;
        let card = Element::col()
            .width_match()
            .bg_role(crate::style::Role::Surface)
            .corner(c.corner(&th.metrics))
            .padding(c.pad(&th.metrics))
            .spacing(c.gap(&th.metrics));
        let card = if c.bordered() {
            card.border_role(crate::style::Role::Divider, 1)
        } else {
            card
        };
        card.child(
            Element::label(title)
                .font_size(c.title_size(&th.metrics))
                .font_weight(c.title_weight())
                .fg_role(crate::style::Role::Text)
                .width_match(),
        )
        .child(Element::divider())
        .child(body)
    }

    /// 等宽网格：把 `items` 按每行 `cols` 个排布，行/列间距 `gap`，列按权重均分等宽；
    /// 末行不足时用空白补齐以保持列对齐。常用于复选框组、卡片墙。
    #[track_caller]
    pub fn grid(cols: usize, gap: i32, items: Vec<Element>) -> Self {
        debug_assert!(cols >= 1, "grid 至少需要 1 列");
        let cols = cols.max(1);
        let mut container = Element::col().width_match().spacing(gap);
        let mut iter = items.into_iter();
        loop {
            let mut cells: Vec<Element> = Vec::with_capacity(cols);
            for _ in 0..cols {
                match iter.next() {
                    Some(e) => cells.push(e),
                    None => break,
                }
            }
            if cells.is_empty() {
                break;
            }
            let n = cells.len();
            let mut r = Element::row()
                .width_match()
                .spacing(gap)
                .cross(Align::Stretch);
            for e in cells {
                r = r.child(e.weight(1.0));
            }
            for _ in n..cols {
                r = r.child(Element::stack().weight(1.0)); // 末行补空占位
            }
            container = container.child(r);
        }
        container
    }

    /// 可删除标签（chip）：意图色淡底 pill + 文字 + 右侧 × 删除按钮。点 × 触发 `on_remove`。
    /// 纯展示标签（不可删）用 [`Element::badge`]。多值字段见 [`Element::tag_field`]。
    pub fn chip(
        text: impl Into<TextContent>,
        on_remove: impl FnMut(&mut EventCtx) + 'static,
    ) -> Self {
        // 颜色走主题角色延迟解析：运行期换主题自动跟随。
        use crate::style::Role;
        Element::row()
            .cross(Align::Center)
            .spacing(4)
            .padding_xy(9, 3)
            .corner(999.0)
            .bg_role_alpha(Role::Accent, 0.14)
            .child(
                Element::label(text)
                    .font_size(crate::theme::current().metrics.font_xs)
                    .fg_role(Role::AccentText)
                    .height(18),
            )
            .child(
                Element::icon_button("\u{2715}")
                    .size(16, 16)
                    .font_size(11.0)
                    .fg_role(Role::AccentText)
                    .on_click(on_remove),
            )
    }

    /// 标签字段：仿输入框的带边框容器，内含一组 chip（多值展示）。`chips` 用
    /// [`Element::chip`] 生成；为空时显示 `placeholder`。新增值由 app 驱动
    /// （维护值列表 Signal，变化后重建 chips 列表）。
    pub fn tag_field(placeholder: impl Into<TextContent>, chips: Vec<Element>) -> Self {
        // 颜色走 InputBg/InputBorder/Placeholder 角色延迟解析（换主题自动跟随）；
        // corner 为度量，构建期取值即可（换主题不改圆角，同 accordion 先例）。
        use crate::style::Role;
        let corner = {
            let th = crate::theme::current();
            th.input.corner(&th.metrics)
        };
        let mut row = Element::row()
            .width_match()
            .cross(Align::Center)
            .spacing(6)
            .padding_xy(8, 6)
            .corner(corner)
            .bg_role(Role::InputBg)
            .border_role(Role::InputBorder, 1);
        if chips.is_empty() {
            row = row.child(
                Element::label(placeholder.into())
                    .font_size(crate::theme::current().metrics.font_sm)
                    .fg_role(Role::Placeholder)
                    .weight(1.0)
                    .height(20),
            );
        } else {
            for c in chips {
                row = row.child(c);
            }
        }
        row
    }

    /// 数据表格（只读）：固定表头 + 可滚动正文 + 斑马纹。`columns` 为 (列标题, 权重)，
    /// 列宽按权重均分；`rows` 为每行的单元格文本。需在限高容器内使用（正文滚动）。
    /// 需要可编辑/可点击单元格时用 [`Element::table_custom`]，自带 cell 元素。
    pub fn table(
        columns: Vec<(impl Into<String>, f32)>,
        rows: Vec<Vec<impl Into<String>>>,
    ) -> Self {
        let cols: Vec<(String, f32)> = columns.into_iter().map(|(t, w)| (t.into(), w)).collect();
        let body: Vec<Vec<Element>> = rows
            .into_iter()
            .map(|r| {
                r.into_iter()
                    .map(|c| {
                        Self::table_cell_pad(
                            Element::label(c.into())
                                .font_size(crate::theme::current().metrics.font_sm),
                        )
                    })
                    .collect()
            })
            .collect();
        Self::table_custom(cols, body)
    }

    /// 表格单元格统一内边距包裹（文字内缩、单元格本身占满整格——便于整格背景/高亮）。
    /// 内边距在单元格**内部**而非行上，故可点击单元格的 hover 高亮能覆盖整格。单行盒（20px）。
    fn table_cell_pad(content: Element) -> Self {
        Self::table_cell_pad_lines(content, 1)
    }

    /// 同 [`table_cell_pad`](Self::table_cell_pad)，但允许多行：`lines <= 1` 时锁定 20px 单行盒
    /// （现状不变）；`lines > 1` 时 label 用 Wrap 高度，随文本折行长高——配合 `max_lines(lines)`
    /// 由绘制层精确裁到 `lines` 行（内容不足则更矮，超出裁切不溢出邻行）。
    fn table_cell_pad_lines(content: Element, lines: usize) -> Self {
        if lines <= 1 {
            // 单行：锁定 20px 单行盒。行被同行的按钮 / 徽章等高控件撑高时
            // 文本盒竖直居中——贴顶会与同行居中的控件错开。
            let mut content = content.width_match().height(20);
            // 纵轴未设时跟随 `align`（见 `Node::align_v`），两者都没设才补居中。
            if content.align.is_none() && content.align_v.is_none() {
                content.align_v = Some(Align::Center);
            }
            Element::stack()
                .padding_xy(TABLE_CELL_PAD_X, TABLE_CELL_PAD_Y)
                .child(content)
        } else {
            // 多行：行随同行最高单元格拉伸；文本竖直居中，内容不足一行时不再顶部对齐。
            // 用 row + cross(Center) 与自定义单元格（action_cell）保持一致的竖直居中。
            Element::row()
                .cross(Align::Center)
                .padding_xy(TABLE_CELL_PAD_X, TABLE_CELL_PAD_Y)
                .child(content.width_match())
        }
    }

    /// 表格表头行：加粗、弱化色、次级表面底。内边距在每列格内部（与正文同分布，列对齐）。
    ///
    /// 由 [`table_custom`](Self::table_custom) 与 [`table_virtual`](Self::table_virtual)
    /// 共用——两者正文的构建方式完全不同（全量 vs 虚拟），表头却必须逐像素一致，
    /// 否则列宽会与正文错开。
    fn table_header(titles: &[String], cols: &table_cols::TableCols) -> Self {
        let mut header = Element::row()
            .width_match()
            .cross(Align::Stretch)
            .bg_role(Role::SurfaceAlt);
        let n = titles.len();
        for (ci, title) in titles.iter().enumerate() {
            let cell = Element::stack()
                .padding_xy(TABLE_CELL_PAD_X, TABLE_HEADER_PAD_Y)
                .child(
                    Element::label(title.clone())
                        .font_size(crate::theme::current().metrics.font_sm)
                        .font_weight(600)
                        .fg_role(Role::TextMuted)
                        .max_lines(1)
                        .truncate(Truncate::End)
                        .width_match()
                        .height(18),
                );
            header = header.child(cols.header_cell(cell, ci));
            // 两列之间插零宽拖动手柄（不占布局，见 `TableCols::handle`）。
            if ci + 1 < n {
                header = header.child(cols.handle(ci));
            }
        }
        header
    }

    /// 表格骨架 `col[ 表头, 分隔线, 正文 ]`，根节点挂 [`table_cols::TableRoot`]——构建后链上的
    /// 列宽修饰符（[`column_weights`](Self::column_weights) 等）靠它找到列句柄。
    /// 八种表格共用，`actions` / `sort_indicator` 等修饰符据此结构按下标定位表头与正文。
    fn table_frame(header: Element, body: Element, cols: table_cols::TableCols) -> Self {
        let mut root = Element::col()
            .width_match()
            .child(header)
            .child(Element::divider())
            .child(body.weight(1.0));
        root.set_widget(Box::new(table_cols::TableRoot { cols }));
        root
    }

    /// 拆出列标题与列宽句柄。
    fn table_cols(columns: Vec<(String, f32)>) -> (Vec<String>, table_cols::TableCols) {
        let (titles, weights): (Vec<String>, Vec<f32>) = columns.into_iter().unzip();
        (titles, table_cols::TableCols::new(weights))
    }

    /// 数据表格（自定义单元格）：同 [`Element::table`]，但每个单元格是任意 `Element`
    /// （可放 `clickable`/`text_input` 等实现选中/编辑）。`columns` 为 (列标题, 权重)。
    pub fn table_custom(columns: Vec<(String, f32)>, rows: Vec<Vec<Element>>) -> Self {
        let (titles, cols) = Self::table_cols(columns);
        let header = Self::table_header(&titles, &cols);
        // 正文：逐行，斑马纹 + 行下分隔线。`cross(Stretch)` 让单元格撑满行高（便于整格高亮）；
        // 行本身不设内边距——内边距在各单元格内部（见 table_cell_pad / table_editable）。
        let mut scroll = Element::scroll().fill();
        for (ri, cells) in rows.into_iter().enumerate() {
            let mut tr = Element::row().width_match().cross(Align::Stretch);
            if ri % 2 == 1 {
                tr = tr.bg_role(Role::SurfaceAlt);
            }
            for (ci, cell) in cells.into_iter().enumerate() {
                tr = tr.child(cols.weigh(cell, ci));
            }
            // 整行悬停轻微高亮（叠层在斑马纹之上、单元格之下；可编辑单元格的 clickable 叠层叠加其上）。
            tr.set_widget(Box::new(sortable_table::HoverRow::new()));
            scroll = scroll.child(
                Element::col()
                    .width_match()
                    .child(tr)
                    .child(Element::divider()),
            );
        }
        Self::table_frame(header, scroll, cols)
    }

    /// 可编辑数据表格：单元格数据用 `Signal<String>` 承载（显示自动跟随），点单元格触发
    /// `on_edit(ctx, row, col)`——由 app 据 (row,col) 弹出编辑框（如 `dialog_panel` + `text_input`），
    /// 确认后写回对应 `cells[row][col]`，表格下一帧自动刷新。**非即时编辑**，编辑入口与提交解耦。
    ///
    /// `columns` 为 (列标题, 权重)；`cells` 为每行的单元格信号（与列一一对应）。
    pub fn table_editable(
        columns: Vec<(impl Into<String>, f32)>,
        cells: Vec<Vec<Signal<String>>>,
        on_edit: impl FnMut(&mut EventCtx, usize, usize) + 'static,
    ) -> Self {
        let cols: Vec<(String, f32)> = columns.into_iter().map(|(t, w)| (t.into(), w)).collect();
        let cb = Rc::new(RefCell::new(on_edit));
        let rows: Vec<Vec<Element>> = cells
            .into_iter()
            .enumerate()
            .map(|(r, row)| {
                row.into_iter()
                    .enumerate()
                    .map(|(c, sig)| {
                        let cb = cb.clone();
                        // 每格为可点击容器（hover 反馈 + 手型），填满整格、内边距在内部，
                        // 故 hover 高亮覆盖整个单元格（带圆角），而非仅贴着文字。
                        Element::stack()
                            .clickable()
                            .on_click(move |ctx| (cb.borrow_mut())(ctx, r, c))
                            .corner(crate::theme::current().metrics.corner_sm)
                            .padding_xy(TABLE_CELL_PAD_X, TABLE_CELL_PAD_Y)
                            .child(
                                Element::label_signal(sig)
                                    .font_size(crate::theme::current().metrics.font_sm)
                                    .fg_role(crate::style::Role::Text)
                                    .width_match()
                                    .height(20),
                            )
                    })
                    .collect()
            })
            .collect();
        Self::table_custom(cols, rows)
    }

    /// 可排序数据表格（受控排序）：点表头在 无 → 升序 → 降序 → 无 间循环，活动列显示
    /// 排序箭头（▲/▼）；正文按当前排序列重排。数值型列（两侧都能解析为 f64）按数值比较，
    /// 否则按字符串。排序状态由 `sort` 信号承载（受控——app 可读取/预置/联动服务端排序）。
    ///
    /// `columns` 为 (列标题, 权重)；`rows` 为每行的单元格文本。需在限高容器内使用（正文滚动）。
    ///
    /// # 示例
    /// ```ignore
    /// let sort = signal(Some(SortKey::asc(0)));
    /// Element::table_sortable(
    ///     vec![("名称", 2.0), ("大小", 1.0)],
    ///     vec![vec!["a.txt", "12"], vec!["b.txt", "3"]],
    ///     sort,
    /// ).height(200)
    /// ```
    pub fn table_sortable(
        columns: Vec<(impl Into<String>, f32)>,
        rows: Vec<Vec<impl Into<String>>>,
        sort: Signal<Option<SortKey>>,
    ) -> Self {
        let (titles, cols) =
            Self::table_cols(columns.into_iter().map(|(t, w)| (t.into(), w)).collect());
        let data: Vec<Vec<String>> = rows
            .into_iter()
            .map(|r| r.into_iter().map(Into::into).collect())
            .collect();

        // 表头：响应式。单元格由 SortableHeader 首次布局时构建（见其 on_update），
        // 故 .sort_indicator(..) 覆盖能在 build 前设入并被采纳。客户端模式无回调。
        let mut header = Element::row()
            .width_match()
            .cross(Align::Stretch)
            .bg_role(Role::SurfaceAlt);
        header.set_widget(Box::new(sortable_table::SortableHeader::new(
            titles,
            cols.clone(),
            sort,
            None,
        )));
        header.reactive = true;

        // 正文：滚动容器保留内置 ScrollWidget（滚轮 + 滚动条拖拽），行由 SortableBody 挂在
        // 其内部 col 上重建（不替换 scroll 的 widget，否则会丢滚轮/拖动能力）。初始行按当前排序排列。
        let order = sortable_table::sorted_order(&data, sort.get());
        let mut body = Element::col().width_match();
        for (disp, &ri) in order.iter().enumerate() {
            body = body.child(sortable_table::body_row(
                disp, ri, &data[ri], &cols, None, None, 1, None, None,
            ));
        }
        body.set_widget(Box::new(sortable_table::SortableBody::new(
            data,
            cols.clone(),
            sort,
        )));
        body.reactive = true;
        let scroll = Element::scroll().fill().child(body);
        Self::table_frame(header, scroll, cols)
    }

    /// 服务端排序表格（受控数据 + 排序意图回调）：适合大数据集分页——**前端不排序**，
    /// 排序与分页由后端完成，前端只负责排序状态 UI（箭头）、捕获点击、触发重新拉取。
    ///
    /// - `rows` 为「当前页数据」信号：应用在 `on_sort` 里按新排序拉取数据后 `set` 写回，
    ///   正文自动重建（不做任何内部排序，后端给什么顺序就显示什么顺序）。
    /// - `sort` 承载当前排序列/方向，供表头渲染 ▲/▼；点表头先更新它、再触发 `on_sort`。
    /// - `on_sort(ctx, 新排序)` 在点表头时回调：应用据此请求「该排序 + 第一页」并 `set(rows)`。
    ///
    /// # 示例
    /// ```ignore
    /// let rows = signal(fetch_page(None, 0)); // 当前页数据
    /// let sort = signal(None);
    /// Element::table_sortable_server(
    ///     vec![("名称", 2.0), ("大小", 1.0)],
    ///     rows,
    ///     sort,
    ///     move |_ctx, new_sort| rows.set(fetch_page(new_sort, 0)),
    /// ).height(400)
    /// ```
    pub fn table_sortable_server(
        columns: Vec<(impl Into<String>, f32)>,
        rows: Signal<Vec<Vec<String>>>,
        sort: Signal<Option<SortKey>>,
        on_sort: impl FnMut(&mut EventCtx, Option<SortKey>) + 'static,
    ) -> Self {
        let (titles, cols) =
            Self::table_cols(columns.into_iter().map(|(t, w)| (t.into(), w)).collect());
        let on_sort: sortable_table::OnSort = Rc::new(RefCell::new(on_sort));

        // 表头：响应式，单元格由 SortableHeader 首次布局构建（透传排序意图回调）。
        let mut header = Element::row()
            .width_match()
            .cross(Align::Stretch)
            .bg_role(Role::SurfaceAlt);
        header.set_widget(Box::new(sortable_table::SortableHeader::new(
            titles,
            cols.clone(),
            sort,
            Some(on_sort),
        )));
        header.reactive = true;

        // 正文：滚动容器保留内置 ScrollWidget；PagedBody 挂在其内部 col 上，绑定当前页数据信号，
        // 按后端给定顺序渲染（无内部排序），数据变即重建。
        let initial = rows.get();
        let mut body = Element::col().width_match();
        for (disp, row) in initial.iter().enumerate() {
            body = body.child(sortable_table::body_row(
                disp, disp, row, &cols, None, None, 1, None, None,
            ));
        }
        body.set_widget(Box::new(sortable_table::PagedBody::new(rows, cols.clone())));
        body.reactive = true;
        let scroll = Element::scroll().fill().child(body);
        Self::table_frame(header, scroll, cols)
    }

    /// 虚拟滚动列表：只构建**视口内**的行，容量与行数无关——十万行与一百行的每帧成本
    /// 相同。适合"一个列表里显示超长内容"这类常规列表撑不住的场景。
    ///
    /// 与 [`list_signal`](Self::list_signal) 的取舍：那个把每一行都建成真实节点，行数一多
    /// 建树 / 每帧重排 / 每帧绘制三条 O(N) 成本一条都躲不掉，且滚动一格就全付一遍。本方法
    /// 用固定行高换掉这三条，代价见 [`virtual_list`] 模块文档的
    /// 「已知限制」（变高行、Tab 焦点环、行内部状态、拖拽重排）。**几百行以内用
    /// `list_signal` 就好**，虚拟化的复杂度只在行数真的多起来时才划算。
    ///
    /// - `data`：数据源信号；写入新 `Vec` 即刷新（排序/过滤/增删均可）。
    /// - `row_height`：**固定**行高（逻辑 px）。行元素会被强制设成该高度，故占位高度与
    ///   实际布局永远一致，不会出现滚动条与内容错位。
    /// - `row_fn(索引, 条目)`：行构建函数。索引是**数据里的真实下标**（不是显示位置），
    ///   可直接用于回调绑定。
    ///
    /// 应放在限高容器内（本方法返回滚动容器本身，`.height(..)` / `.weight(..)` 均可）。
    /// 忘了限高**不会**卡死——渲染量按窗口高封顶，不看容器解析出多高——但列表会一路撑到
    /// 整份数据的高度，视觉上多半不是你要的。
    ///
    /// # 示例
    /// ```ignore
    /// let items = signal((0..100_000).map(|i| format!("第 {i} 项")).collect::<Vec<_>>());
    /// Element::virtual_list(items, 36, |i, s| {
    ///     Element::row()
    ///         .padding_xy(12, 0)
    ///         .cross(Align::Center)
    ///         .child(Element::label(format!("{i}: {s}")))
    /// })
    /// .height(400)
    /// ```
    pub fn virtual_list<T>(
        data: Signal<Vec<T>>,
        row_height: i32,
        row_fn: impl Fn(usize, T) -> Self + 'static,
    ) -> Self
    where
        T: Clone + 'static,
    {
        // 正文挂在滚动容器**内部**的列上，滚动容器保留自带的 ScrollWidget——换掉它
        // 就丢了滚轮与滚动条拖拽（同 `table_sortable` 的接法）。
        let mut body = Self::col().width_match();
        body.set_widget(Box::new(virtual_list::VirtualList::new(
            data, row_height, row_fn,
        )));
        body.reactive = true;
        Self::scroll().fill().child(body)
    }

    /// 虚拟滚动表格：列模型与视觉同 [`table`](Self::table)（固定表头 + 斑马纹 + 悬停高亮），
    /// 正文改用虚拟滚动——行数再多也只构建视口内那几十行。
    ///
    /// - `columns` 为 (列标题, 权重)；`rows` 为整表数据信号，写入即刷新。
    /// - `row_height` 为固定行高，默认用 [`TABLE_ROW_H`]（与非虚拟表格的单行高一致）。
    ///
    /// 排序请在写入 `rows` 前自行完成（或沿用
    /// [`table_sortable_server`](Self::table_sortable_server) 的分页思路）：本方法不做
    /// 内部排序——对超长表格，每次点表头全量重排本身就是须由调用方掌控的成本。
    ///
    /// # 示例
    /// ```ignore
    /// let rows = signal((0..50_000)
    ///     .map(|i| vec![format!("文件_{i}.txt"), format!("{}", i * 37 % 9999)])
    ///     .collect::<Vec<_>>());
    /// Element::table_virtual(vec![("名称", 3.0), ("大小", 1.0)], rows, TABLE_ROW_H).height(320)
    /// ```
    ///
    /// # 行内交互
    ///
    /// [`actions`](Self::actions) / [`cell_render`](Self::cell_render) /
    /// [`cell_lines`](Self::cell_lines) / [`on_row_activate`](Self::on_row_activate) /
    /// [`on_row_context_menu`](Self::on_row_context_menu) 与非虚拟表格通用——行由同一个
    /// 构建器产出，接线也是同一条。回调拿到的是数据里的**真实行下标**，不是它在渲染窗口
    /// 里的位置。
    ///
    /// 只有一处要自己把关：**行高**。虚拟滚动要求行高固定，行会被强制设成 `row_height`，
    /// 而 `TABLE_ROW_H` 是按纯文本行给的（单行文本盒 20px），装不下按钮。行里放控件时按
    /// `控件高 + TABLE_CELL_PAD_Y×2 + 1` 自己算大（`.small()` 按钮 28px，即 47），
    /// 短了内容会溢出到邻行。
    ///
    /// 不支持的只有 [`sort_indicator`](Self::sort_indicator)：表头是静态行、不重建，
    /// 也就无从画排序箭头。排序请在写进数据信号之前自己排好。
    pub fn table_virtual(
        columns: Vec<(impl Into<String>, f32)>,
        rows: Signal<Vec<Vec<String>>>,
        row_height: i32,
    ) -> Self {
        let (titles, cols) =
            Self::table_cols(columns.into_iter().map(|(t, w)| (t.into(), w)).collect());
        let header = Self::table_header(&titles, &cols);

        let mut body = Self::col().width_match();
        body.set_widget(Box::new(sortable_table::VirtualTableBody::new(
            rows,
            cols.clone(),
            row_height,
        )));
        body.reactive = true;
        Self::table_frame(header, Self::scroll().fill().child(body), cols)
    }

    /// 虚拟滚动 + **服务端分页**表格：整份数据在后端，前端只按滚动位置按段取。
    ///
    /// 与 [`table_virtual`](Self::table_virtual) 的分界不在"数据从哪来"，而在**整份数据
    /// 在不在本地内存里**。在本地就用 `table_virtual`（一次性 `set` 进信号即可，哪怕是
    /// 接口拉回来的）；十万行文本在本地是十几 MB，而本库的立身指标之一是约 3.6MB 常驻——
    /// 数据真在后端时用这个。
    ///
    /// - `source`：[`RowSource`]，握着总行数、已到货的分段与当前排序。滚动条按**总行数**
    ///   撑高，所以第一帧的滚动条就是对的，不会随数据到货跳来跳去。
    /// - `on_need(ctx, req)`：视口进到还没到货的段时调用一次。同步取数就地
    ///   [`fill`](RowSource::fill)，异步取数把 `req` 一起搬进回调、到货时再 `fill`。
    ///   **同一段不会重复请求**（行源记着在途台账）；取数失败调
    ///   [`retry`](RowSource::retry) 才会再问一次。
    ///
    /// 还没到货的行画**骨架灰条**（无动画——流光效果要每帧重绘，会把空闲 CPU 钉在满转）。
    ///
    /// # 排序
    ///
    /// 表头可点，排序状态就是 `source.sort()`。**排序变化会自动作废整份缓存**并按新排序
    /// 重新请求——这一步不交给应用，因为忘了它的表现是"行还在原位、内容按新序错位"，
    /// 看着像数据错乱，查不到排序头上。应用只需在 `on_need` 里照 `req.sort` 取数。
    ///
    /// # 行内交互
    ///
    /// [`actions`](Self::actions) / [`cell_render`](Self::cell_render) /
    /// [`cell_lines`](Self::cell_lines) / [`on_row_activate`](Self::on_row_activate) /
    /// [`on_row_context_menu`](Self::on_row_context_menu) /
    /// [`sort_indicator`](Self::sort_indicator) 全部可用——比
    /// [`table_virtual`](Self::table_virtual) 还多一个排序箭头样式（这里的表头是响应式的）。
    /// 回调拿到的是**真实行下标**（在整份数据里的位置，不是页内位置、也不是渲染窗口里的
    /// 位置）。行高的注意事项同 `table_virtual`。
    ///
    /// # 示例
    /// ```ignore
    /// let src = RowSource::new(db.count());
    /// Element::table_virtual_server(
    ///     vec![("名称", 3.0), ("大小", 1.0)],
    ///     src,
    ///     TABLE_ROW_H,
    ///     move |_ctx, req| {
    ///         let rows = db.page(req.sort, req.rows.clone()); // 后端排好序再取这一段
    ///         src.fill(&req, rows);
    ///     },
    /// )
    /// .height(400)
    /// ```
    pub fn table_virtual_server(
        columns: Vec<(impl Into<String>, f32)>,
        source: row_source::RowSource,
        row_height: i32,
        on_need: impl FnMut(&mut EventCtx, row_source::RowRequest) + 'static,
    ) -> Self {
        let (titles, cols) =
            Self::table_cols(columns.into_iter().map(|(t, w)| (t.into(), w)).collect());

        // 表头：响应式，绑定行源自己的排序信号。这里不传 on_sort——点表头只改信号，
        // 作废缓存与按新排序重新请求由正文接手（见 VirtualServerBody::on_update）。
        let mut header = Self::row()
            .width_match()
            .cross(Align::Stretch)
            .bg_role(Role::SurfaceAlt);
        header.set_widget(Box::new(sortable_table::SortableHeader::new(
            titles,
            cols.clone(),
            source.sort(),
            None,
        )));
        header.reactive = true;

        let mut body = Self::col().width_match();
        body.set_widget(Box::new(sortable_table::VirtualServerBody::new(
            source,
            cols.clone(),
            row_height,
            on_need,
        )));
        body.reactive = true;
        Self::table_frame(header, Self::scroll().fill().child(body), cols)
    }

    /// 分页操作栏：条目总数 + 当前页 + 首/上/下/末页 + 跳转框。
    ///
    /// 独立控件，**不绑定任何表格**——它只读写两个信号并在翻页时回调一次，谁来渲染那一页
    /// 是调用方的事。放在表格上方或下方均可（宽度已设为撑满）。
    ///
    /// - `page`：当前页，**0 基**（`offset = page * page_size` 直接可用）。界面上显示的是
    ///   1 基的人类页码，跳转框里填的也是，两者只在显示层换算。
    /// - `total_items`：**条目**总数，不是页数。由后端给；变化时页码栏自动跟着变，若当前页
    ///   因此越界（换了筛选条件、删了数据）会自动钳到末页并触发一次 `on_page`。
    /// - `page_size`：每页条目数。
    /// - `on_page(ctx, 新页码)`：用户翻页时调用一次，应用据此拉那一页并写回数据信号。
    ///   页码**真的变了**才触发——点已经到底的"下一页"不会白发一次请求。
    ///
    /// 边界上首/上或下/末页按钮**置灰而非隐藏**：位置不跳，也看得出"已经在第一页了"。
    ///
    /// 与虚拟滚动（[`table_virtual_server`](Self::table_virtual_server)）是两套并列的 UX，
    /// 别叠着用：虚拟滚动没有"页"的概念，滚一下页码就变，用户会以为自己点错了。
    ///
    /// # 示例
    /// ```ignore
    /// const PAGE_SIZE: usize = 50;
    /// let page = signal(0usize);
    /// let total = signal(0usize);
    /// let rows = signal(Vec::new());
    /// let sort = signal(None);
    ///
    /// Element::col()
    ///     .child(
    ///         Element::table_sortable_server(cols, rows, sort, move |_ctx, s| {
    ///             page.set(0); // 换排序回到第一页
    ///             let (r, n) = backend.page(s, 0, PAGE_SIZE);
    ///             rows.set(r);
    ///             total.set(n);
    ///         })
    ///         .weight(1.0),
    ///     )
    ///     .child(Element::pager(page, total, PAGE_SIZE, move |_ctx, p| {
    ///         let (r, n) = backend.page(sort.get(), p, PAGE_SIZE);
    ///         rows.set(r);
    ///         total.set(n);
    ///     }))
    /// ```
    pub fn pager(
        page: Signal<usize>,
        total_items: Signal<usize>,
        page_size: usize,
        on_page: impl FnMut(&mut EventCtx, usize) + 'static,
    ) -> Self {
        let size = page_size.max(1);
        let cb: pager::OnPage = Rc::new(RefCell::new(on_page));
        let count_text = crate::signal::signal(String::new());
        let page_text = crate::signal::signal(String::new());
        let jump = crate::signal::signal(String::new());

        let at_start = move || page.get() > 0;
        let at_end = move || page.get() + 1 < pager::page_count(total_items.get(), size);

        let first = Self::icon_button("«")
            .tooltip("第一页")
            .enabled_when(at_start)
            .on_click({
                let cb = cb.clone();
                move |ctx| pager::goto(page, total_items, size, &cb, ctx, 0)
            });
        let prev = Self::icon_button("‹")
            .tooltip("上一页")
            .enabled_when(at_start)
            .on_click({
                let cb = cb.clone();
                move |ctx| {
                    let target = page.get() as i64 - 1;
                    pager::goto(page, total_items, size, &cb, ctx, target)
                }
            });
        let next = Self::icon_button("›")
            .tooltip("下一页")
            .enabled_when(at_end)
            .on_click({
                let cb = cb.clone();
                move |ctx| {
                    let target = page.get() as i64 + 1;
                    pager::goto(page, total_items, size, &cb, ctx, target)
                }
            });
        let last = Self::icon_button("»")
            .tooltip("最后一页")
            .enabled_when(at_end)
            .on_click({
                let cb = cb.clone();
                move |ctx| {
                    let target = pager::page_count(total_items.get(), size) as i64 - 1;
                    pager::goto(page, total_items, size, &cb, ctx, target)
                }
            });

        // 页码文本固定宽度、左右各垫一个弹性空位居中：位数从 1 位变 2 位时，两侧按钮
        // 不会跟着挪一下。
        let info = Self::row()
            .width(104)
            .cross(Align::Center)
            .child(Self::leaf().weight(1.0))
            .child(
                Self::label_signal(page_text)
                    .font_size(crate::theme::current().metrics.font_sm)
                    .fg_role(Role::Text),
            )
            .child(Self::leaf().weight(1.0));

        let mut bar = Self::row()
            .width_match()
            .cross(Align::Center)
            .spacing(6)
            .child(
                Self::label_signal(count_text)
                    .font_size(crate::theme::current().metrics.font_sm)
                    .fg_role(Role::TextMuted),
            )
            .child(Self::leaf().weight(1.0))
            .child(first)
            .child(prev)
            .child(info)
            .child(next)
            .child(last)
            .child(
                Self::label("跳至")
                    .font_size(crate::theme::current().metrics.font_sm)
                    .fg_role(Role::TextMuted)
                    .padding_xy(6, 0),
            )
            .child(Self::text_input(jump, "").width(52).on_submit({
                let cb = cb.clone();
                move |ctx| pager::jump_to(page, total_items, size, jump, &cb, ctx)
            }))
            .child(Self::button("跳转").neutral().outline().small().on_click({
                let cb = cb.clone();
                move |ctx| pager::jump_to(page, total_items, size, jump, &cb, ctx)
            }));
        bar.set_widget(Box::new(pager::PagerBar::new(
            page,
            total_items,
            size,
            count_text,
            page_text,
            cb,
        )));
        bar.reactive = true;
        bar
    }

    /// 可排序 + 可多选表格：首列复选框 + 表头全选（全/无/部分三态）+ 选中行高亮，
    /// 同时保留点表头排序。选择按**原始行身份**跟随（`selected[原始行下标]`），排序重排后仍正确。
    ///
    /// - `columns` 为 (列标题, 权重)；`rows` 为每行单元格文本。
    /// - `selected` 为每行一个 `Signal<bool>`（长度须等于 `rows`，按原始行下标索引）；
    ///   复选框直接绑定，勾选状态即读写这些信号，app 可随时读取选中集。
    /// - `sort` 同 [`table_sortable`](Self::table_sortable)：点数据列表头循环切换排序。
    ///
    /// # 示例
    /// ```ignore
    /// let rows = vec![vec!["a", "2"], vec!["b", "1"]];
    /// let selected: Vec<Signal<bool>> = (0..rows.len()).map(|_| signal(false)).collect();
    /// let sort = signal(None);
    /// Element::table_selectable(vec![("名称", 2.0), ("大小", 1.0)], rows, selected, sort).height(240)
    /// ```
    pub fn table_selectable(
        columns: Vec<(impl Into<String>, f32)>,
        rows: Vec<Vec<impl Into<String>>>,
        selected: Vec<Signal<bool>>,
        sort: Signal<Option<SortKey>>,
    ) -> Self {
        let (titles, cols) =
            Self::table_cols(columns.into_iter().map(|(t, w)| (t.into(), w)).collect());
        let data: Vec<Vec<String>> = rows
            .into_iter()
            .map(|r| r.into_iter().map(Into::into).collect())
            .collect();
        let scw = sortable_table::select_col_w();

        // 表头：[全选列] + [可排序数据列子行]，与正文的 [复选框列] + [数据列] 逐列对齐
        // （子行 weight=1 占 W-scw，其内数据列按 weights 分；正文数据列在固定 scw 后同样按 weights 分）。
        let selectall = Element::leaf()
            .width(scw)
            .widget(sortable_table::SelectAllCheck::new(selected.clone()));
        let mut subrow = Element::row().weight(1.0).cross(Align::Stretch);
        subrow.set_widget(Box::new(sortable_table::SortableHeader::new(
            titles,
            cols.clone(),
            sort,
            None,
        )));
        subrow.reactive = true;
        let header = Element::row()
            .width_match()
            .cross(Align::Stretch)
            .bg_role(Role::SurfaceAlt)
            .child(selectall)
            .child(subrow);

        // 正文：滚动容器保留内置 ScrollWidget；SelectableBody 挂在其内部 col 上，首次布局构建行。
        let mut body = Element::col().width_match();
        body.set_widget(Box::new(sortable_table::SelectableBody::new(
            data,
            cols.clone(),
            selected,
            sort,
        )));
        body.reactive = true;
        let scroll = Element::scroll().fill().child(body);
        Self::table_frame(header, scroll, cols)
    }

    /// 服务端分页 + 可多选表格：[`table_sortable_server`](Self::table_sortable_server) 加上
    /// [`table_selectable`](Self::table_selectable) 的首列复选框与表头三态全选。
    ///
    /// - `selected`：**当前页**每行一个勾选位（按页内显示下标），行复选框与表头全选都读写它。
    ///   应用换页 / 重载写回 `rows` 时，也应按自己的跨页选中集把它重填成新页的勾选态
    ///   （长度不足的按未选处理）；只改它不改 `rows` 时只同步复选框，不重建行。
    /// - `on_select(ctx, 当前页勾选向量)`：**用户**点了行复选框或表头全选后触发（应用自己
    ///   `set` 不触发），应用据此维护跨页选中集。
    /// - 表头全选只管当前页：全选 / 半选 / 未选三态按当前页算。
    ///
    /// 其余同 `table_sortable_server`：`.actions` / `.cell_render` / `.cell_lines` /
    /// `.on_row_activate` / `.on_row_context_menu` 照常可用，回调收到的是页内显示下标。
    ///
    /// # 示例
    /// ```ignore
    /// let rows = signal(vec![vec!["a".to_string()], vec!["b".to_string()]]);
    /// let selected = signal(vec![false; 2]);
    /// let sort = signal(None);
    /// Element::table_selectable_server(vec![("名称", 1.0)], rows, selected, sort,
    ///     |_ctx, _sort| { /* 重新拉取 */ },
    ///     |_ctx, page| println!("本页勾选 {page:?}"))
    /// ```
    pub fn table_selectable_server(
        columns: Vec<(impl Into<String>, f32)>,
        rows: Signal<Vec<Vec<String>>>,
        selected: Signal<Vec<bool>>,
        sort: Signal<Option<SortKey>>,
        on_sort: impl FnMut(&mut EventCtx, Option<SortKey>) + 'static,
        on_select: impl FnMut(&mut EventCtx, &[bool]) + 'static,
    ) -> Self {
        let (titles, cols) =
            Self::table_cols(columns.into_iter().map(|(t, w)| (t.into(), w)).collect());
        let on_sort: sortable_table::OnSort = Rc::new(RefCell::new(on_sort));
        let on_select: sortable_table::OnSelect = Rc::new(RefCell::new(on_select));
        let page_sel = sortable_table::PageSel {
            sel: selected,
            on_select,
            rows,
        };
        let scw = sortable_table::select_col_w();

        // 表头：[全选列] + [可排序数据列子行]，结构同 table_selectable（`.actions` 据此找子行）。
        let selectall = Element::leaf()
            .width(scw)
            .widget(sortable_table::SelectAllCheck::page(page_sel.clone()));
        let mut subrow = Element::row().weight(1.0).cross(Align::Stretch);
        subrow.set_widget(Box::new(sortable_table::SortableHeader::new(
            titles,
            cols.clone(),
            sort,
            Some(on_sort),
        )));
        subrow.reactive = true;
        let header = Element::row()
            .width_match()
            .cross(Align::Stretch)
            .bg_role(Role::SurfaceAlt)
            .child(selectall)
            .child(subrow);

        let mut body = Element::col().width_match();
        body.set_widget(Box::new(sortable_table::PagedBody::selectable(
            rows,
            cols.clone(),
            page_sel,
        )));
        body.reactive = true;
        let scroll = Element::scroll().fill().child(body);
        Self::table_frame(header, scroll, cols)
    }

    /// 取表格的列宽句柄；不是表格元素时 debug 期 panic（链错了元素）。
    #[track_caller]
    fn table_cols_or_panic(&mut self, who: &str) -> Option<table_cols::TableCols> {
        let cols = table_cols::cols_of(self);
        debug_assert!(
            cols.is_some(),
            "{who}() 只能用于 Element::table*(..) 构造的表格"
        );
        cols
    }

    /// 把表格的列宽绑定到应用持有的信号——**持久化列宽**用这个。
    ///
    /// 列宽是权重（与构造器里 `(标题, 权重)` 同语义），与窗口尺寸、DPI 无关，可原样存盘。
    /// 用户拖动表头分界时信号随之改写；应用也可随时 `set` 新权重（如「恢复默认列宽」）。
    /// 信号里已有的值**优先**——那是上次存下的列宽；长度与列数不符（首次运行的空 `Vec`、
    /// 升级后增减了列）或含非正值时，先写回构造器给的默认权重，避免列宽错位到别的列。
    ///
    /// 拖动过程中信号每帧都在变；要在**松手时**落盘，配 [`on_columns_resized`](Self::on_columns_resized)。
    ///
    /// 外部改写须在事件回调里（点击、按键、`on_interval` 等宿主会随之重排的路径）；在其它
    /// 线程或事件之外直接 `set` 只触发重绘、不重排，列宽要到下一次重排才生效——契约同
    /// [`weight_when`](Self::weight_when)。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # fn load_saved_widths() -> Vec<f32> { Vec::new() }
    /// let widths = signal(load_saved_widths()); // 首次运行为空 Vec，会被填成默认权重
    /// Element::table(vec![("名称", 3.0), ("大小", 1.0)], vec![vec!["a.txt", "12"]])
    ///     .column_weights(widths)
    ///     .on_columns_resized(|_ctx, w| println!("存盘: {w:?}"))
    ///     .height(240);
    /// ```
    #[track_caller]
    pub fn column_weights(mut self, weights: Signal<Vec<f32>>) -> Self {
        if let Some(cols) = self.table_cols_or_panic("column_weights") {
            cols.bind(weights);
        }
        self
    }

    /// 用户拖动表头分界、**松手**时回调一次，参数为调整后的整组列权重——落盘的时机。
    /// 单击手柄没拖动不触发。拖动中的实时值请读 [`column_weights`](Self::column_weights)
    /// 绑定的信号。
    #[track_caller]
    pub fn on_columns_resized(mut self, f: impl FnMut(&mut EventCtx, &[f32]) + 'static) -> Self {
        if let Some(cols) = self.table_cols_or_panic("on_columns_resized") {
            cols.set_on_resized(Rc::new(RefCell::new(f)));
        }
        self
    }

    /// 是否允许拖动表头分界调整列宽（默认 `true`）。关掉后分界上的手柄不参与命中与绘制，
    /// 表头单元格边缘的点击（排序）也就不会被手柄吞掉。
    ///
    /// 只有数据列之间可拖；多选表的复选框列、[`actions`](Self::actions) 操作列宽度固定。
    #[track_caller]
    pub fn resizable_columns(mut self, on: bool) -> Self {
        if let Some(cols) = self.table_cols_or_panic("resizable_columns") {
            cols.set_resizable(on);
        }
        self
    }

    /// 覆盖排序表格的排序指示器样式（字形/字号/颜色/槽宽/间距/位置）。仅对
    /// [`table_sortable`](Self::table_sortable) / [`table_sortable_server`](Self::table_sortable_server)
    /// 返回的元素有效——它会定位表头行并设置每实例覆盖（未设字段回退主题 `TableTheme`）。
    /// 用于个别表格与全局主题不同的场景；全局统一样式请配主题。
    ///
    /// # 示例
    /// ```ignore
    /// Element::table_sortable(cols, rows, sort)
    ///     .sort_indicator(SortStyle { asc: Some("↑".into()), desc: Some("↓".into()), ..Default::default() })
    /// ```
    #[track_caller]
    pub fn sort_indicator(mut self, style: SortStyle) -> Self {
        // 排序表格结构为 col[ header, divider, scroll ]，表头为首个子节点。
        // `ok` 记录是否真的落到了 SortableHeader 上：任一层没命中都是误用（链错了元素），
        // 而按下标钻子树的写法不会自然报错，故显式断言，否则 debug 下也悄无声息地不生效。
        let mut ok = false;
        if let Some(header) = self.children.get_mut(0) {
            if let Some(a) = header.widget.as_any_mut() {
                if let Some(h) = a.downcast_mut::<sortable_table::SortableHeader>() {
                    h.set_style(style);
                    ok = true;
                }
            }
        }
        debug_assert!(
            ok,
            "sort_indicator() 只能用于 Element::table_sortable(..) / table_sortable_server(..)"
        );
        self
    }

    /// 在表格尾部追加一个**操作列**：表头显示 `title`（不可排序），每行单元格由
    /// `build(行下标)` 生成任意控件（如 查看/编辑/删除 按钮组），列宽按 `weight` 参与分配。
    /// 仅对 [`table_sortable`](Self::table_sortable) / [`table_selectable`](Self::table_selectable) /
    /// [`table_sortable_server`](Self::table_sortable_server) /
    /// [`table_virtual`](Self::table_virtual) 返回的元素有效。
    ///
    /// 传给 `build` 的行下标：客户端表格为**原始行下标**（排序后仍锁定同一数据行，与选择语义
    /// 一致，可直接用作 `cells[row]` / `selected[row]` 索引）；服务端表格为当前页内**显示下标**；
    /// 虚拟表格（[`table_virtual`](Self::table_virtual)）为数据里的**真实行下标**，不是它在
    /// 渲染窗口里的位置。
    /// 在 `build` 内 `move` 捕获该下标即可为每行绑定独立回调。
    ///
    /// 性能：操作列不改变重建触发条件——排序/换页才重建，悬停/选择不重建；`build` 只在重建时
    /// 按行调用一次。大数据集请配合 [`table_sortable_server`](Self::table_sortable_server) 分页。
    ///
    /// `build` 是**生成器**（每次重建按行产出控件），不是事件回调，故无 `on_` 前缀、
    /// 无 `ctx`，且必须是 `Fn`（每行各调一次、跨重建反复调用）。要响应交互的是它
    /// 生成的控件自己的 `on_click`。
    ///
    /// # 示例
    /// ```ignore
    /// Element::table_sortable(cols, rows, sort).actions("操作", 1.6, move |row| {
    ///     Element::row().spacing(6)
    ///         .child(Element::button("查看").on_click(move |ctx| ctx.toast(format!("查看 {row}"))))
    ///         .child(Element::button("删除").outline().on_click(move |ctx| ctx.toast(format!("删除 {row}"))))
    /// })
    /// ```
    #[track_caller]
    pub fn actions(
        mut self,
        title: impl Into<String>,
        weight: f32,
        build: impl Fn(usize) -> Element + 'static,
    ) -> Self {
        const WHO: &str = "actions() 只能用于 Element::table_sortable(..) / \
             table_sortable_server(..) / table_selectable(..) / table_virtual(..)";
        let ac = sortable_table::action_col(title.into(), weight, build);
        // 结构 col[ header, divider, scroll ]。**先认正文**，因为它决定表头走哪条路：三种
        // 响应式表格的表头自己会重建（重建时把操作列表头一并建出来），而虚拟表格的表头是
        // 静态行、永不重建，得当场把表头单元格塞进去。
        // 正文一律在 scroll（末子）的首个子节点（内层 col）上。
        let mut body_ok = false;
        let mut virtual_body = false;
        if let Some(scroll) = self.children.last_mut() {
            if let Some(body) = scroll.children.get_mut(0) {
                virtual_body = sortable_table::is_virtual_table_body(body);
                body_ok = sortable_table::set_body_actions(body, &ac);
            }
        }
        debug_assert!(body_ok, "{WHO}（未定位到正文）");
        let mut header_ok = false;
        if let Some(header) = self.children.get_mut(0) {
            header_ok = if virtual_body {
                sortable_table::append_static_action_header(header, &ac)
            } else {
                // 表头行可能直接挂 SortableHeader（table_sortable/server），或其子行 subrow
                // 挂 SortableHeader（table_selectable 的全选列在前）。
                sortable_table::set_header_actions(header, &ac)
                    || header
                        .children
                        .get_mut(1)
                        .is_some_and(|sub| sortable_table::set_header_actions(sub, &ac))
            };
        }
        debug_assert!(header_ok, "{WHO}（未定位到表头）");
        self
    }

    /// 自定义**数据单元格**渲染：`build(行下标, 列下标, 单元格文本)` 返回 `Some` 时该格
    /// 用自定义控件（徽章/彩色标签/图标等），返回 `None` 回退默认文本渲染。仅对
    /// [`table_sortable`](Self::table_sortable) / [`table_selectable`](Self::table_selectable) /
    /// [`table_sortable_server`](Self::table_sortable_server) /
    /// [`table_virtual`](Self::table_virtual) 返回的元素有效。
    ///
    /// 排序仍基于单元格**文本**（渲染与排序键解耦）；自定义格与操作列同款包裹
    /// （水平内边距 + 垂直居中，不强制 20px 行高，较高控件不被压扁）。行下标语义同
    /// [`actions`](Self::actions)：客户端表格为原始行下标，服务端表格为页内显示下标。
    ///
    /// `build` 与 [`actions`](Self::actions) 同属**生成器**：无 `on_` 前缀、无 `ctx`、
    /// 必须是 `Fn`（每格各调一次）。
    ///
    /// # 示例
    /// ```ignore
    /// Element::table_sortable(cols, rows, sort).cell_render(|_row, col, text| match col {
    ///     // 编码列渲染为边框徽章；其余列默认文本。
    ///     0 => Some(Element::label(text).font_size(12.5).padding_xy(6, 2).corner(4.0)
    ///         .border_role(Role::Border, 1)),
    ///     _ => None,
    /// })
    /// ```
    #[track_caller]
    pub fn cell_render(
        mut self,
        build: impl Fn(usize, usize, &str) -> Option<Element> + 'static,
    ) -> Self {
        let render: sortable_table::CellRender = Rc::new(build);
        // 结构 col[ header, divider, scroll ]：scroll 为末子，其首个子节点挂响应式正文 widget。
        let mut ok = false;
        if let Some(scroll) = self.children.last_mut() {
            if let Some(body) = scroll.children.get_mut(0) {
                ok = sortable_table::set_body_cell_render(body, &render);
            }
        }
        debug_assert!(
            ok,
            "cell_render() 只能用于 Element::table_sortable(..) / \
             table_sortable_server(..) / table_selectable(..) / table_virtual(..)"
        );
        self
    }

    /// 设置**默认文本单元格**最多显示行数（`lines >= 1`，默认 1）：文本按列宽折行，行随内容
    /// 长高至多 `lines` 行、内容不足则更矮，超出部分精确裁切（不再溢出到相邻行）。仅影响走默认
    /// 文本渲染的格；自定义渲染格（`cell_render` 返回 `Some`）与操作列不受影响。仅对
    /// [`table_sortable`](Self::table_sortable) / [`table_selectable`](Self::table_selectable) /
    /// [`table_sortable_server`](Self::table_sortable_server) /
    /// [`table_virtual`](Self::table_virtual) 返回的元素有效。
    ///
    /// # 示例
    /// ```ignore
    /// Element::table_sortable_server(cols, rows, sort, on_sort).cell_lines(2)
    /// ```
    #[track_caller]
    pub fn cell_lines(mut self, lines: usize) -> Self {
        // 结构 col[ header, divider, scroll ]：scroll 为末子，其首个子节点挂响应式正文 widget。
        let mut ok = false;
        if let Some(scroll) = self.children.last_mut() {
            if let Some(body) = scroll.children.get_mut(0) {
                ok = sortable_table::set_body_cell_lines(body, lines);
            }
        }
        debug_assert!(
            ok,
            "cell_lines() 只能用于 Element::table_sortable(..) / \
             table_sortable_server(..) / table_selectable(..) / table_virtual(..)"
        );
        self
    }

    /// 整行**双击激活**回调：双击某数据行（落在数据/自定义单元格上，非操作列按钮）触发
    /// `on_activate(ctx, 行下标)`，常用于「双击进入编辑」。行下标语义同 [`actions`](Self::actions)：
    /// 客户端表格（[`table_sortable`](Self::table_sortable)）为原始行下标，服务端表格
    /// （[`table_sortable_server`](Self::table_sortable_server)）为页内显示下标。
    /// 虚拟表格（[`table_virtual`](Self::table_virtual)）为数据里的**真实行下标**。
    /// 仅对上述三类（HoverRow 型正文）有效；可多选表格（[`table_selectable`](Self::table_selectable)）
    /// 因首列复选框语义冲突不支持。
    ///
    /// # 示例
    /// ```ignore
    /// Element::table_sortable_server(cols, rows, sort, on_sort)
    ///     .on_row_activate(move |ctx, disp| open_edit(disp))
    /// ```
    #[track_caller]
    pub fn on_row_activate(
        mut self,
        on_activate: impl FnMut(&mut EventCtx, usize) + 'static,
    ) -> Self {
        let cb: sortable_table::OnRowActivate = Rc::new(RefCell::new(on_activate));
        // 结构 col[ header, divider, scroll ]：scroll 为末子，其首个子节点挂响应式正文 widget。
        let mut ok = false;
        if let Some(scroll) = self.children.last_mut() {
            if let Some(body) = scroll.children.get_mut(0) {
                ok = sortable_table::set_body_activate(body, &cb);
            }
        }
        debug_assert!(
            ok,
            "on_row_activate() 只能用于 Element::table_sortable(..) / table_sortable_server(..) / \
             table_virtual(..)；\
             table_selectable(..) 因首列复选框语义冲突不支持整行激活"
        );
        self
    }

    /// 整行**右键菜单**：右击某数据行时调用 `build(行下标)` 取菜单项并弹出级联浮层，
    /// 返回空 `Vec` 则不弹。行下标语义同 [`actions`](Self::actions)：客户端表格
    /// （[`table_sortable`](Self::table_sortable) / [`table_selectable`](Self::table_selectable)）
    /// 为原始行下标，服务端表格（[`table_sortable_server`](Self::table_sortable_server)）
    /// 为页内显示下标，虚拟表格（[`table_virtual`](Self::table_virtual)）为数据里的**真实行
    /// 下标**。四类表格均支持——右键不与首列复选框争语义（复选框只吃左键）。
    ///
    /// 菜单项**每次右击现取现建**：这样勾选态（`check`）、禁用态（`enabled`）
    /// 都反映右击当刻的数据。回调挂在行容器上，右击行内任何位置（含空白、自定义单元格、
    /// 操作列）都能弹。
    ///
    /// `build` 是**生成器**（每次右击重跑一遍产出项），不是事件回调，故无 `ctx`
    /// 参数、也必须是 `Fn`（要留存起来重复调用）。项的**动作**照常拿得到
    /// `&mut EventCtx`（见 [`MenuItem::run`](crate::event::MenuItem::run)），弹原生
    /// 对话框写 `ctx.defer_blocking(..)`。
    ///
    /// # 示例
    /// ```ignore
    /// Element::table_sortable_server(cols, rows, sort, on_sort)
    ///     .on_row_context_menu(move |disp| vec![
    ///         MenuItem::run("编辑…", move |_ctx| open_edit(disp), false),
    ///         MenuItem::separator(),
    ///         MenuItem::run("删除", move |_ctx| delete(disp), false),
    ///     ])
    /// ```
    #[track_caller]
    pub fn on_row_context_menu(
        mut self,
        build: impl Fn(usize) -> Vec<crate::event::MenuItem> + 'static,
    ) -> Self {
        let cb: sortable_table::OnRowMenu = Rc::new(build);
        // 结构 col[ header, divider, scroll ]：scroll 为末子，其首个子节点挂响应式正文 widget。
        let mut ok = false;
        if let Some(scroll) = self.children.last_mut() {
            if let Some(body) = scroll.children.get_mut(0) {
                ok = sortable_table::set_body_menu(body, &cb);
            }
        }
        debug_assert!(
            ok,
            "on_row_context_menu() 只能用于 Element::table_sortable(..) / \
             table_sortable_server(..) / table_selectable(..) / table_virtual(..)；\
             普通容器/控件请用 on_context_menu()"
        );
        self
    }

    /// 设置自定义内容控件：把实现了 [`Widget`] 的类型挂到**还没有控件的**节点上，
    /// 即 `Element::leaf()` 或任意容器（`col`/`row`/`stack`）。
    ///
    /// 不能挂到已经是控件的节点上（`button`/`label`/`slider` … 以及 `table_*`、
    /// `list_signal` 这类内部已挂了 widget 的组合构造器）——一个节点只有一个
    /// widget 槽，那样做等于把原控件**静默丢掉**：按钮不再是按钮，却既不报错也
    /// 没有任何迹象。要在控件旁边加东西，用容器把两者并排放（`Element::row()`
    /// `.child(按钮).child(Element::leaf().widget(自定义))`）。
    #[track_caller]
    pub fn widget(mut self, w: impl Widget + 'static) -> Self {
        debug_assert!(
            !self.has_widget,
            "widget() 只能挂到没有控件的节点（leaf / col / row / stack）上；\
             该节点已有控件，再挂会把它静默替换掉"
        );
        self.set_widget(Box::new(w));
        self
    }

    /// 内部挂载入口：与 `has_widget` 标志同步，绕过 [`Element::widget`] 的守卫。
    /// 组合构造器把 widget 挂到自己刚建的容器上时用它——那是构造器自己的节点，
    /// 不是调用方误挂。
    fn set_widget(&mut self, w: Box<dyn Widget>) {
        // 滚动容器的滚轮 / 拖滚动条都在 `ScrollWidget` 里：直接顶掉就成了"有滚动条、滚不动"。
        // 要挂别的 widget 先把它取走转交（见 `keyed`）。
        debug_assert!(
            !(self.has_widget && matches!(self.layout, Layout::Scroll)),
            "滚动容器的 ScrollWidget 不能被替换，否则滚轮失效"
        );
        self.widget = w;
        self.has_widget = true;
    }

    // ---- 尺寸 ----
    pub fn width(mut self, px: i32) -> Self {
        self.width = Dimension::Px(px);
        self
    }
    pub fn height(mut self, px: i32) -> Self {
        self.height = Dimension::Px(px);
        self
    }
    pub fn size(self, w: i32, h: i32) -> Self {
        self.width(w).height(h)
    }
    pub fn width_match(mut self) -> Self {
        self.width = Dimension::Match;
        self
    }
    /// 最小宽度（下界，逻辑 dp）：控件按内容自适应（保持默认 `Wrap` 宽）但不小于 `px`。
    /// 用于下拉/选择等——短选项对齐到统一基线宽，长选项自动加宽避免文本换行。
    /// 与固定宽 [`Element::width`] 互斥：若同时设了固定宽，则以固定宽为准、下界不生效。
    pub fn min_width(mut self, px: i32) -> Self {
        self.min_width = Some(px);
        self
    }
    /// 最大宽度（逻辑像素）。内容在此宽度内换行，不是排好版再裁。
    ///
    /// 典型用途是长正文限宽：行太长会让眼睛在回到行首时找错行，可读性显著下降。
    /// 配合 `width_match()` 使用——先撑满可用宽，再由本上界收住。
    ///
    /// 与 `min_width` 同时设定且冲突时**以本上界为准**。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// Element::label("很长的正文……").width_match().max_width(640);
    /// ```
    pub fn max_width(mut self, px: i32) -> Self {
        self.max_width = Some(px);
        self
    }
    /// 最大高度（逻辑像素）。节点占位封顶于此，内容仍按完整高度测量。
    ///
    /// 与滚动容器是天生一对：`Element::scroll()` 的高度默认按内容自适应，加上本上界即得
    /// 「内容短则对话框自然收缩、内容长则封顶并可滚动」——不必为了给长内容留余地而
    /// 写死一个高度，让短内容那边空出一大片。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// Element::scroll().width_match().max_height(220).child(Element::label("很长的说明……"));
    /// ```
    pub fn max_height(mut self, px: i32) -> Self {
        self.max_height = Some(px);
        self
    }
    pub fn height_match(mut self) -> Self {
        self.height = Dimension::Match;
        self
    }
    /// 宽高都撑满父容器。
    pub fn fill(self) -> Self {
        self.width_match().height_match()
    }
    /// 主轴权重（父为线性容器时按比例瓜分剩余空间）。
    pub fn weight(mut self, w: f32) -> Self {
        self.weight = Some(w);
        self
    }

    /// 运行期权重：每次测量调用闭包取当前权重，改信号即改分配，**不必重建子树**。
    /// 只对线性容器（`row`/`col`）的直接子节点有意义；契约同 [`visible_when`](Self::visible_when)
    /// ——纯函数、帧内值不变。写入信号的一方要记得 `ctx.mark_layout_dirty()`，
    /// 信号本身只保证重绘。可拖动分栏 [`Element::split`] 就建在它上面。
    pub fn weight_when(mut self, f: impl Fn() -> f32 + 'static) -> Self {
        self.weight_fn = Some(Box::new(f));
        self
    }

    // ---- 间距 ----
    pub fn padding(mut self, p: i32) -> Self {
        self.padding = Insets::all(p);
        self
    }
    /// 四边各自指定的内边距。
    ///
    /// [`padding`](Self::padding) 与 [`padding_xy`](Self::padding_xy) 覆盖了绝大多数
    /// 情形，但有一类真实需求它们表达不了：**只在滚动条那一侧留出空间**。滚动条画在
    /// 滚动容器的全矩形边缘，而内容排在 padding 内——想让正文不被滚动条压住，就得单独
    /// 给右侧加一档，左侧照旧。用对称 padding 凑的话，左边会跟着白白缩进同样多。
    pub fn padding_edges(mut self, p: Insets) -> Self {
        self.padding = p;
        self
    }

    pub fn padding_xy(mut self, h: i32, v: i32) -> Self {
        self.padding = Insets::symmetric(h, v);
        self
    }
    pub fn margin(mut self, m: i32) -> Self {
        self.margin = Insets::all(m);
        self
    }
    pub fn margin_xy(mut self, h: i32, v: i32) -> Self {
        self.margin = Insets::symmetric(h, v);
        self
    }
    /// 四边**分别**给外边距，是 [`padding_edges`](Self::padding_edges) 的外侧对应物。
    ///
    /// 用在一边紧贴分隔线、另一边要留气口的场合：`margin_xy` 只能两边同给，
    /// 凑出一侧的留白会让另一侧跟着白白缩进同样多。
    pub fn margin_edges(mut self, m: Insets) -> Self {
        self.margin = m;
        self
    }

    // ---- 对齐/布局参数 ----
    pub fn align(mut self, a: Align) -> Self {
        self.align = Some(a);
        self
    }
    /// **两轴分别对齐**（仅 stack / `Layout::Frame` 内有效）：`h` 管横轴、`v` 管纵轴。
    ///
    /// [`align`](Self::align) 在 stack 里一个值同时管两轴，`Align::End` 因此只能是
    /// 右**下**角。要把元素摆到右上（对话框角上的小关闭按钮）就得分开给值。
    ///
    /// ```
    /// use windui::prelude::*;
    /// let close = Element::icon_button("\u{2715}").align_xy(Align::End, Align::Start);
    /// ```
    pub fn align_xy(mut self, h: Align, v: Align) -> Self {
        self.align = Some(h);
        self.align_v = Some(v);
        self
    }
    /// **自由摆放**（仅 [`stack`](Self::stack) 的直接子节点）：左上角落在父内容区的
    /// `(x, y)`，尺寸照常由 `width`/`height` 决定（`width_match` 取到父右缘的剩余宽）。
    ///
    /// 设了它，`align`/`margin` 不再参与定位；stack 不设宽高时会撑到包住所有摆放子节点
    /// 的右下角。层叠顺序即子节点顺序，后加的在上。几何要随数据变时用
    /// [`place_fn`](Self::place_fn)。
    ///
    /// 摆到 stack 矩形**之外**的部分照常绘制、但点不到（命中先判父矩形）：给 stack 定了
    /// 尺寸时别让子节点越界，或干脆不设尺寸让它自动包住。链到非 stack 的子节点上
    /// debug 构建下 panic 提示。
    pub fn place(mut self, x: i32, y: i32) -> Self {
        self.place = Some(crate::core::Placement::At(Point::new(x, y)));
        self
    }
    /// **自由摆放，几何由闭包算出**（仅 [`stack`](Self::stack) 的直接子节点）：闭包收父
    /// 内容区尺寸，返回本节点相对父内容区左上角的矩形（位置与宽高都由它定，`width`/
    /// `height` 不再起作用）。CSS 的 `position: absolute`、Flutter 的 `Positioned`。
    ///
    /// 闭包在测量期调用（stack 被父容器测了几遍就跑几遍），排布期复用最后一次的矩形。
    /// **读信号即运行期可变**——拖动改高、按内容长高、窗口变窄时换算宽度，都是改一个信号。契约同
    /// [`weight_when`](Self::weight_when)：纯函数、帧内值不变；在事件回调之外写信号的
    /// 一方要记得 `ctx.mark_layout_dirty()`（事件路径宿主自会重排）。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// let card_h = signal(120);
    /// Element::stack().width_match().child(
    ///     Element::col()
    ///         .bg(Color::rgb(250, 250, 250))
    ///         // 占右半幅，最窄 140；高度随信号。
    ///         .place_fn(move |avail| {
    ///             let w = (avail.w / 2 - 16).max(140);
    ///             Rect::new(avail.w - w, 24, w, card_h.get())
    ///         }),
    /// );
    /// ```
    ///
    /// `avail` 是 stack 在测量期拿到的可用量（扣过 padding）。某一轴父尺寸不定（stack 放在
    /// 滚动容器里、自己又没设高）时那一轴为 **0**——那种界面的尺寸本就该由子节点撑出来，
    /// 闭包只按另一轴算即可。stack 不设宽高时它会收缩到包住子节点，此时 `avail` 是父给的
    /// 上限而不是 stack 最终的尺寸；要「占 stack 一半宽」这种语义请给 stack 显式宽
    /// （`width_match`/`width`）。
    pub fn place_fn(mut self, f: impl Fn(Size) -> Rect + 'static) -> Self {
        self.place = Some(crate::core::Placement::Rect(Box::new(f)));
        self
    }
    /// 线性容器主轴子间距。
    pub fn spacing(mut self, s: i32) -> Self {
        match &mut self.layout {
            Layout::Linear { spacing, .. } | Layout::Flow { spacing, .. } => *spacing = s,
            _ => {}
        }
        self
    }
    /// 流式容器（[`Element::flow`]）的行间距；其他容器上无效。
    pub fn run_spacing(mut self, s: i32) -> Self {
        if let Layout::Flow { run_spacing, .. } = &mut self.layout {
            *run_spacing = s;
        }
        self
    }
    /// 线性容器交叉轴默认对齐。
    pub fn cross(mut self, a: Align) -> Self {
        match &mut self.layout {
            Layout::Linear { cross, .. } | Layout::Flow { cross, .. } => *cross = a,
            _ => {}
        }
        self
    }

    // ---- 样式 ----
    /// 背景填充色。命名与 `Style.bg` / `EventCtx::set_bg` / `fg` 保持一致（统一缩写）。
    pub fn bg(mut self, c: Color) -> Self {
        self.style.bg = Some(crate::style::Brush::Solid(c));
        self
    }
    /// 渐变背景（线性/径向，圆角随 `.corner()`）。
    pub fn bg_gradient(mut self, g: crate::render::Gradient) -> Self {
        self.style.bg = Some(crate::style::Brush::Gradient(g));
        self
    }
    /// 主题角色线性渐变背景：各 stop 取角色色，paint 期解析、运行期换主题自动跟随。
    ///
    /// [`bg_gradient`](Self::bg_gradient) 收的是构建期定死的 `Color`，换主题（比如应用改了
    /// 强调色）后渐变不变，只能按明暗建多份节点 `visible_when` 切换，强调色一多就组合爆炸。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// Element::stack().bg_gradient_roles(
    ///     (0.0, 0.0),
    ///     (1.0, 1.0),
    ///     vec![(0.0, Role::AccentActive), (1.0, Role::Accent)],
    /// );
    /// ```
    pub fn bg_gradient_roles(
        mut self,
        start: (f32, f32),
        end: (f32, f32),
        stops: Vec<(f32, crate::style::Role)>,
    ) -> Self {
        self.style.bg = Some(crate::style::Brush::RoleLinear { start, end, stops });
        self
    }
    /// 主题角色背景：运行期换主题时自动跟随刷新。
    pub fn bg_role(mut self, role: crate::style::Role) -> Self {
        self.style.bg = Some(crate::style::Brush::Role(role));
        self
    }
    /// 背景 = 主题角色色 × 透明度（badge/chip 的"意图色淡底"模式）。
    /// paint 期解析，运行期换主题自动跟随。
    pub fn bg_role_alpha(mut self, role: crate::style::Role, alpha: f32) -> Self {
        self.style.bg = Some(crate::style::Brush::RoleAlpha(role, alpha));
        self
    }
    pub fn border(mut self, c: Color, w: i32) -> Self {
        self.style.border = Some((crate::style::Brush::Solid(c), w));
        self
    }
    /// 主题角色边框（运行期换主题跟随）。
    pub fn border_role(mut self, role: crate::style::Role, w: i32) -> Self {
        self.style.border = Some((crate::style::Brush::Role(role), w));
        self
    }
    /// 限定边框只画某几条边。须与 `border` / `border_role` 连用，单独调用无效果。
    ///
    /// 用于页签下划线、分区底线、栏间竖线这类**单边**装饰。此前只能拿 1px 高的色块
    /// 拼——那会多占一个布局位置，容器一改间距就跟着错位；作为边框则完全不参与布局。
    ///
    /// 缺边时 `corner()` 不生效：一条底边没有「圆角」可言。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// # use windui::style::Edges;
    /// // 页签栏底线
    /// Element::row().border_role(Role::Divider, 1).border_edges(Edges::BOTTOM);
    /// // 上下双线
    /// Element::row().border_role(Role::Divider, 1).border_edges(Edges::TOP | Edges::BOTTOM);
    /// ```
    pub fn border_edges(mut self, edges: crate::style::Edges) -> Self {
        self.style.border_edges = edges;
        self
    }
    pub fn corner(mut self, r: f32) -> Self {
        self.style.corner_radius = r;
        // 统一半径与四角半径后写者胜：不清的话 `.corners(..).corner(4.0)` 里的 4 不生效。
        self.style.corner_radii = None;
        self
    }
    /// 四角各自的圆角半径（CSS `border-radius` 四值形式）：本节点的背景、边框与
    /// 焦点环按此绘制（投影按最大半径近似）。典型用途是让一侧的角切成直角，与相邻图形无缝拼接：
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// Element::col()
    ///     .bg(Color::rgb(250, 250, 250))
    ///     .border(Color::rgb(220, 220, 220), 1)
    ///     .corners(Corners { bottom_left: 0.0, ..Corners::all(10.0) });
    /// ```
    ///
    /// 与 [`corner`](Self::corner) 后写者胜。只作用于节点**自身**的背景层，以下几处仍按
    /// 四角中最大的半径画统一圆角：投影（带模糊时看不出；零模糊加偏移的硬投影在直角处会
    /// 露出一点圆角缺口）、图片控件的圆角裁剪、按钮与输入框这类自绘背景的控件。`clip`
    /// 裁剪子节点仍是直角矩形。
    pub fn corners(mut self, c: Corners) -> Self {
        // 统一半径记最大值：读 `corner_radius` 做外扩估算的路径（投影、脏区余量）宁大勿小。
        self.style.corner_radius = c.max();
        self.style.corner_radii = Some(c);
        self
    }
    /// 把子树裁剪到本节点的**外形**：描边内侧、带圆角（CSS `overflow: hidden`）。
    ///
    /// 贴边内容放进圆角容器时用：表头底色、斑马纹、图片都是直角的，不裁就会盖出容器
    /// 的圆角与描边。裁剪区是边框内侧（不扣 padding），四角半径随 [`corner`](Self::corner)
    /// / [`corners`](Self::corners) 并收小一个线宽，与描边内缘同心。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// // 无内边距的圆角卡片里放表格：表头与斑马纹顺着卡片的圆角收边。
    /// Element::col()
    ///     .corner(10.0)
    ///     .border_role(Role::Border, 1)
    ///     .clip()
    ///     .child(Element::table(vec![("名称", 2.0), ("大小", 1.0)], vec![vec!["a", "1"]]).height(160));
    /// ```
    ///
    /// 代价：软件后端每帧为裁剪区建一块整窗 mask（与滚动容器同量级），只给真需要的容器加。
    /// 文字按外框矩形裁剪、不扣圆角——内容有内边距时字落不进四角，故不影响常规布局。
    pub fn clip(mut self) -> Self {
        self.clip_outline = true;
        self
    }
    pub fn fg(mut self, c: Color) -> Self {
        self.style.fg = c;
        self.style.fg_role = None;
        // 信号版一并清掉：`fg` 的语义是"就用这个固定色"，留着信号会让它继续赢，
        // 表现为 `.fg(c)` 静默不生效。
        self.style.fg_role_signal = None;
        self
    }
    /// 主题角色前景/文字色（运行期换主题跟随）。
    pub fn fg_role(mut self, role: crate::style::Role) -> Self {
        self.style.fg_role = Some(role);
        self
    }
    /// **按状态换色**：前景角色绑 `Signal<Role>`，运行期改信号即换色（同时照常跟随主题）。
    ///
    /// 没有它时错在哪：[`fg_role`](Self::fg_role) 收的是 `Role` 值、构建期就定死了，而
    /// 「同一份文案，成功回执绿、失败红」要到运行期才知道用哪个角色。只能建两个绑同一份
    /// 文本的节点、各自 `visible_when`，外加包住它们的容器也要带同样的判定——否则父容器
    /// 仍为那个高度为 0 的容器计入 spacing。三个节点、两处判定，表达的是「这行字有两种
    /// 颜色」。
    ///
    /// 优先级 `fg_role_signal` > [`fg_role`](Self::fg_role) > [`fg`](Self::fg)；调
    /// `.fg(c)` 会清掉本设置。信号失效时回落到后两者而不是 panic。
    ///
    /// 色板本就齐备：[`Role::Success`](crate::style::Role::Success) /
    /// [`Warning`](crate::style::Role::Warning) / [`Danger`](crate::style::Role::Danger)
    /// 都同源于 `palette`，故换主题依然跟随。
    ///
    /// ```
    /// # use windui::prelude::*;
    /// let tone = signal(Role::TextMuted);
    /// let msg = signal(String::from("尚未保存"));
    /// let bar = Element::label_signal(msg).fg_role_signal(tone);
    /// // 保存成功的回调里：
    /// tone.set(Role::Success);
    /// ```
    ///
    /// **填充按钮**上它会盖掉自动对比前景（`Intent` 保证的蓝底白字）——那是显式选择，
    /// 请自行确认对比度。
    ///
    /// # 一处残留约束
    ///
    /// 换色靠"生效角色进布局签名、重排后签名不等即升整窗"生效（同 `enabled_signal` 的
    /// 置灰）。而重排只在宿主置了 `needs_relayout` 的帧发生——指针 `Move` **刻意不置**
    /// （hover 高频）。所以在自定义 `Widget` 的 Move 分支里改别的节点的颜色信号不会自动
    /// 升整窗，那一帧只重画悬停节点；这种写法请自行 `ctx.mark_dirty_all()`（`mark_dirty()` 只失效本节点）。
    /// 按键、点击、菜单、`App::channel` 这些路径都置了 `needs_relayout`，无需额外处理。
    pub fn fg_role_signal(mut self, role: Signal<crate::style::Role>) -> Self {
        self.style.fg_role_signal = Some(role);
        self
    }
    /// 浮层投影（drop shadow）。
    pub fn shadow(mut self, s: crate::style::Shadow) -> Self {
        self.style.shadow = Some(s);
        self
    }
    /// 子树整体不透明度（0..=1）。
    pub fn opacity(mut self, o: f32) -> Self {
        self.style.opacity = o.clamp(0.0, 1.0);
        self
    }
    pub fn font_size(mut self, s: f32) -> Self {
        self.style.font_size = Some(s);
        self
    }
    /// 字重（400=常规、500=中、600=半粗、700=粗）。标题/强调文字加粗更接近设计稿。
    pub fn font_weight(mut self, w: u16) -> Self {
        self.style.font_weight = w;
        self
    }
    /// 字体族名（如 `"Newsreader"`、`"Microsoft YaHei"`）。未设 = 系统默认。
    ///
    /// 字体**未安装时不报错也不 panic**：DirectWrite 按名匹配失败即回退系统默认字体。
    /// 这是刻意的——少一个装饰性字体不该让界面崩掉，何况字体是否存在取决于用户机器，
    /// 调用方无从保证。需要确保效果时应自行随程序分发字体。
    pub fn font_family(mut self, name: impl Into<String>) -> Self {
        self.style.font_family = Some(name.into());
        self
    }
    /// 斜体。
    ///
    /// 与 `font_weight` 正交——字体里字重与倾斜是两个轴，故「粗斜体」是合法组合，
    /// 不必也不该合成一个「字形变体」枚举。
    ///
    /// 同 `font_family`：字体没有斜体字面时 DirectWrite 会**合成**一个（几何倾斜），
    /// 不报错。效果不如真斜体，但不会缺字。
    pub fn italic(mut self) -> Self {
        self.style.font_italic = true;
        self
    }
    /// 行高倍数（相对字号）。不设则用字体自带行距。
    ///
    /// 主要影响**多行文字**的行间距；单行文字只影响其占位高度。取倍数而非绝对像素，
    /// 使行距随字号与 DPI 一同缩放——写死像素会在换字号时失调。
    ///
    /// 经验值：中文正文 1.6–1.7，西文 1.4–1.5，标题 1.1–1.25。字号越大行距倍数应越小。
    ///
    /// ```no_run
    /// # use windui::prelude::*;
    /// Element::label("很长的一段中文释义……").line_height(1.7).width_match();
    /// ```
    pub fn line_height(mut self, multiple: f32) -> Self {
        self.style.line_height = Some(multiple);
        self
    }
    /// 文字水平对齐。
    ///
    /// 作用于 `Element::text_input(..)`（含 `combo_box` 的输入框）时即单行输入框的对齐（`Start`/`Center`/`End`），
    /// 只在整行放得下时生效，放不下交回水平滚动；多行忽略。
    pub fn text_align(mut self, a: Align) -> Self {
        self.style.text_align = a;
        if let Some(ti) = self.widget.as_any_mut().and_then(text_input_of) {
            ti.config_mut().align = a;
        }
        self
    }

    // ---- 子节点 ----
    pub fn child(mut self, c: Element) -> Self {
        self.children.push(c);
        self
    }
    pub fn children(mut self, cs: impl IntoIterator<Item = Element>) -> Self {
        self.children.extend(cs);
        self
    }

    /// 递归落入 arena，返回根 NodeId。
    pub fn build(self, tree: &mut Tree) -> NodeId {
        self.build_in(tree, crate::core::PresenceFlags::ROOT)
    }

    /// `parent_shown`：祖先链是否全部逻辑可见。进出场过渡据此落定初值——藏在未弹出的
    /// 对话框里的面板，初值得是"隐藏"，否则对话框第一次弹出时它不会进场。
    fn build_in(mut self, tree: &mut Tree, pf: crate::core::PresenceFlags) -> NodeId {
        let is_reactive = self.reactive;
        let my_axis = match self.layout {
            Layout::Linear { axis, .. } => Some(axis),
            _ => None,
        };
        let is_stack = matches!(self.layout, Layout::Frame);
        let children = std::mem::take(&mut self.children);
        // 把 Builder 上的点击回调注入控件（仅交互控件接收）。
        let mut widget = self.widget;
        if let Some(f) = self.click {
            widget.take_click(f);
        }
        // 在 widget 被移进 Node 之前问一次：对话框遮罩要把显示信号登记到树上。
        let modal = widget.modal_signal();
        let focus_when = self
            .focus_when
            .map(|(s, select)| tree.focus_trigger(s, select));
        let reveal_when = self.reveal_when.map(|s| tree.reveal_trigger(s));
        let mut node = Node {
            parent: None,
            children: Vec::new(),
            bounds: Default::default(),
            measured: Default::default(),
            width: self.width,
            height: self.height,
            min_width: self.min_width.unwrap_or(0),
            max_width: self.max_width.unwrap_or(0),
            max_height: self.max_height.unwrap_or(0),
            padding: self.padding,
            margin: self.margin,
            align: self.align,
            align_v: self.align_v,
            place: self.place,
            place_cache: None,
            layout: self.layout,
            widget,
            style: self.style,
            visible: self.visible,
            vis_signal: self.vis_signal,
            vis_cond: self.vis_cond,
            weight_fn: self.weight_fn,
            enabled_static: self.enabled_static,
            enabled: self.enabled,
            en_cond: self.en_cond,
            on_drop: self.on_drop,
            context_menu: self.context_menu,
            on_blur: self.blur,
            window_drag: self.window_drag,
            autofocus: self.autofocus,
            focus_when,
            reveal_when,
            scroll_ext: self.scroll_ext,
            autofocus_done: false,
            focusable: self.focusable,
            tooltip: self.tooltip,
            cursor: self.cursor,
            focused: false,
            clip_children: self.clip_children,
            clip_outline: self.clip_outline,
            scroll_axis: self.scroll_axis,
            scroll_y: 0,
            content_h: 0,
            scroll_x: 0,
            content_w: 0,
            over_scroll: 0,
            over_scroll_x: 0,
            scroll_bars: Size::ZERO,
            prev_visible: Cell::new(true),
            offset: Point::new(0, 0),
            raised: self.raised,
            overlay: self.overlay,
            overlay_swallow: self.dismiss_swallow,
            hint: self.hint,
            overlay_right: self.overlay_right,
            presence: None,
            height_anim: self
                .animate_height
                .then(|| Box::new(presence::HeightAnim::new())),
            bg_cond: self.bg_cond,
            opacity_cond: self.opacity_cond,
            style_anim: self
                .animate_style
                .then(|| Box::new(presence::StyleAnim::new())),
            layout_anim: self
                .animate_layout
                .then(|| Box::new(presence::LayoutAnim::new())),
            slide_target: self.slide_target,
            slide_hl: self
                .slide_highlight
                .then(|| Box::new(slide_highlight::SlideHighlight::new())),
        };
        // 带方向的过渡（标签页）只认自身显隐，初值同理，见 `PresenceState::own_only`。
        let shown = (pf.shown || self.presence_dir.is_some()) && node.effective_visible();
        node.presence = self
            .presence
            .map(|p| Box::new(presence::PresenceState::new(p, shown).with_dir(self.presence_dir)));
        let child_pf = pf.child(&node);
        let id = tree.insert(node);
        if is_reactive {
            tree.register_reactive(id);
        }
        // 滚动位置绑定：登记进同步相位注册表（Tree::sync_scroll_bindings 每帧两遍扫描）。
        tree.register_scroll_bound(id);
        // 对话框遮罩登记到树上（先序：父在前、子在后，故嵌套对话框中最内层落在栈顶）。
        if let Some(show) = modal {
            tree.register_modal(id, show);
        }
        for mut ce in children {
            // 自由摆放只有 stack 认：row/col/scroll 按自己的流排布，静默忽略会让人以为坐标写错了。
            debug_assert!(
                ce.place.is_none() || is_stack,
                "place()/place_fn() 只对 Element::stack() 的直接子节点生效"
            );
            // 父为线性容器时，把请求的 weight 落到主轴维度
            if let (Some(axis), Some(w)) = (my_axis, ce.weight) {
                match axis {
                    Axis::Horizontal => ce.width = Dimension::Weight(w),
                    Axis::Vertical => ce.height = Dimension::Weight(w),
                }
            }
            let cid = ce.build_in(tree, child_pf);
            tree.add_child(id, cid);
        }
        id
    }
}

/// hint 的文档：可选标题（粗体）+ 按换行分段的正文，字号取主题。
fn hint_doc(title: Option<&str>, text: &str) -> rich::RichDoc {
    let th = crate::theme::current();
    let color = th.tooltip.text.unwrap_or(th.palette.text);
    let size = th.tooltip.font_size(&th.metrics);
    let body = rich::SpanStyle::new().size(size).fg(color);
    let head = rich::SpanStyle::new().size(size).fg(color).bold();
    let mut doc = rich::RichDoc::new()
        .style("hint", body)
        .style("hint_title", head);
    if let Some(t) = title {
        doc = doc.para(rich::Para::new().styled("hint_title", t));
    }
    for line in text.split('\n') {
        doc = doc.para(rich::Para::new().styled("hint", line));
    }
    doc
}

/// [`Element::hint_with`] 的选项。
pub struct Hint {
    body: HintBody,
    title: Option<TextContent>,
    open: Option<Signal<bool>>,
}

enum HintBody {
    Text(TextContent),
    Signal(Signal<String>),
}

impl Hint {
    /// 静态正文（按换行分段）。
    pub fn text(text: impl Into<TextContent>) -> Self {
        Self {
            body: HintBody::Text(text.into()),
            title: None,
            open: None,
        }
    }

    /// 随信号变化的正文。
    pub fn signal(text: Signal<String>) -> Self {
        Self {
            body: HintBody::Signal(text),
            title: None,
            open: None,
        }
    }

    /// 粗体标题，排在正文之前。
    pub fn title(mut self, title: impl Into<TextContent>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// 绑定开合信号：面板打开（悬停弹出或点击固定）时为 `true`，收起为 `false`。
    /// 锚点据此做状态视觉（如图标底色）；信号由框架写入，调用方只读。
    pub fn open_signal(mut self, open: Signal<bool>) -> Self {
        self.open = Some(open);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ScrollEdge;
    use crate::event::{KeyEvent, MouseButton, PointerEvent};
    use crate::geometry::Point;
    use crate::signal::signal;
    use std::path::PathBuf;
    use std::rc::Rc;

    #[test]
    fn badge_and_chip_colors_are_theme_roles() {
        use crate::style::{Brush, Role};
        // badge/chip 底色须为角色延迟解析（RoleAlpha）——运行期换主题自动跟随；
        // 此前构建期固化颜色，热切换后徽章仍是旧主题色。
        let b = Element::badge("v1");
        assert!(
            matches!(b.style.bg, Some(Brush::RoleAlpha(Role::Accent, _))),
            "badge(Primary) 底色应为 Accent 角色淡化"
        );
        let d = Element::badge_intent("废弃", crate::theme::Intent::Danger);
        assert!(
            matches!(d.style.bg, Some(Brush::RoleAlpha(Role::Danger, _))),
            "badge(Danger) 底色应为 Danger 角色淡化"
        );
        // Neutral 前景须为 text_muted（够深可读），不得用浅灰 border 当字色。
        let n = Element::badge_intent("中性", crate::theme::Intent::Neutral);
        assert!(
            matches!(n.style.bg, Some(Brush::RoleAlpha(Role::TextMuted, _))),
            "badge(Neutral) 底色应为 TextMuted 角色淡化"
        );
        assert_eq!(
            n.children[0].style.fg_role,
            Some(Role::TextMuted),
            "badge(Neutral) 文字应为 TextMuted（灰字灰底不可读）"
        );
        let c = Element::chip("x", |_| {});
        assert!(
            matches!(c.style.bg, Some(Brush::RoleAlpha(Role::Accent, _))),
            "chip 底色应为 Accent 角色淡化"
        );
        let t = Element::tag_field("占位", vec![]);
        assert!(
            matches!(t.style.bg, Some(Brush::Role(Role::InputBg))),
            "tag_field 底色应为 InputBg 角色"
        );
    }

    /// 在 200×200 窗口里布局并返回 (tree, root)。
    fn layout(el: Element) -> Tree {
        let mut tree = Tree::new();
        let root = el.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);
        tree
    }

    /// 同一行里的按钮、输入框、下拉框、分段控件、图标按钮在**不设任何尺寸**时等高，
    /// 且就是主题的 `control_h`。此前按钮 ≈37、分段 ≈33、输入框 30，并排时高低不齐。
    #[test]
    fn standard_controls_share_one_height_by_default() {
        let row = Element::row()
            .child(Element::button("保存"))
            .child(Element::text_input(signal(String::new()), "名称"))
            .child(Element::dropdown(vec!["甲", "乙"], signal(0usize)))
            .child(Element::segmented(vec!["快", "慢"], signal(0usize)))
            .child(Element::icon_button("⚙"));
        let mut tree = Tree::new();
        let root = row.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(800, 200), &mut crate::text::NullTextEngine);
        let want = crate::theme::current().metrics.control_h;
        let kids = tree.get(root).unwrap().children.clone();
        assert_eq!(kids.len(), 5);
        for (i, k) in kids.into_iter().enumerate() {
            assert_eq!(
                tree.abs_bounds(k).h,
                want,
                "第 {i} 个控件高度应为 control_h"
            );
        }
    }

    /// 改主题的 `font_md` / `control_h`，没显式设字号、高度的控件全部跟着变——
    /// token 不是摆设。此前 `Style` 默认字号写死 14，改 `font_md` 毫无效果。
    #[test]
    fn metrics_tokens_drive_default_font_and_control_height() {
        let _restore = ThemeRestore(crate::theme::current());
        let mut th = crate::theme::Theme::default();
        th.metrics.font_md = 18.0;
        th.metrics.control_h = 40;
        crate::theme::set_current(Rc::new(th));
        assert_eq!(Style::default().font_size(), 18.0, "默认字号取 font_md");
        assert_eq!(
            Element::label("x").font_size(12.0).style.font_size(),
            12.0,
            "显式字号优先"
        );
        let mut tree = Tree::new();
        let root = Element::row()
            .child(Element::button("保存"))
            .child(Element::text_input(signal(String::new()), ""))
            .build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(800, 200), &mut crate::text::NullTextEngine);
        for k in tree.get(root).unwrap().children.clone() {
            assert_eq!(tree.abs_bounds(k).h, 40, "control_h 改了，控件高度跟着变");
        }
        // 字号大到 control_h 装不下时按文字增高（字号 + 16），而不是死守下限把字挤出框。
        let mut th = crate::theme::Theme::default();
        th.metrics.font_md = 28.0;
        crate::theme::set_current(Rc::new(th));
        let mut tree = Tree::new();
        let root = Element::row()
            .child(Element::button("保存"))
            .child(Element::text_input(signal(String::new()), ""))
            .child(Element::dropdown(vec!["甲"], signal(0usize)))
            .build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(800, 200), &mut crate::text::NullTextEngine);
        for k in tree.get(root).unwrap().children.clone() {
            assert_eq!(tree.abs_bounds(k).h, 44, "大字号下按文字增高且彼此等高");
        }
    }

    /// 卡片默认带 1px 分隔线色描边（白卡片放在 slate-50 窗口底上，没有描边边界几乎看不出），
    /// 主题关掉后不画。
    #[test]
    fn card_is_bordered_by_default_and_theme_can_turn_it_off() {
        let c = Element::card("标题", Element::col());
        assert!(c.style.border.is_some(), "默认应有描边");
        let _restore = ThemeRestore(crate::theme::current());
        let mut th = crate::theme::Theme::default();
        th.card.bordered = Some(false);
        crate::theme::set_current(Rc::new(th));
        let c = Element::card("标题", Element::col());
        assert!(c.style.border.is_none(), "主题关掉后不画描边");
    }

    /// `hstack` / `vstack` 不设参数就带主题间距（`col` / `row` 仍是 0 的原语），且后链可覆盖。
    #[test]
    fn stacks_carry_theme_spacing_and_stay_overridable() {
        let lin = |e: &Element| match e.layout {
            Layout::Linear { spacing, cross, .. } => (spacing, cross),
            _ => unreachable!(),
        };
        let m = crate::theme::current().metrics.clone();
        assert_eq!(lin(&Element::hstack()), (m.space_sm, Align::Center));
        assert_eq!(lin(&Element::vstack()).0, m.space_md);
        assert_eq!(lin(&Element::row()).0, 0, "原语不变");
        assert_eq!(lin(&Element::hstack().spacing(2)).0, 2, "后链覆盖");
    }

    /// 对话框底部按钮行：没设间距的补上 `space_sm`，显式设过的不动。
    #[test]
    fn dialog_footer_gets_default_spacing_only_when_unset() {
        let spacing = |e: &Element| match e.layout {
            Layout::Linear { spacing, .. } => spacing,
            _ => unreachable!(),
        };
        let gap = crate::theme::current().metrics.space_sm;
        let f = Element::button_row_spacing(Element::row(), gap);
        assert_eq!(spacing(&f), gap);
        let f = Element::button_row_spacing(Element::row().spacing(20), gap);
        assert_eq!(spacing(&f), 20);
        let f = Element::button_row_spacing(Element::col(), gap);
        assert_eq!(spacing(&f), 0, "竖排不替它做主");
    }

    /// 测试里临时换主题后复位（panic 也复位，理由同 [`AnimOff`]）。
    struct ThemeRestore(Rc<crate::theme::Theme>);
    impl Drop for ThemeRestore {
        fn drop(&mut self) {
            crate::theme::set_current(self.0.clone());
        }
    }

    // ---- 拖拽重排（reorder_list）：全部经真实 dispatch_pointer / layout_root 驱动 ----

    /// 关闭动画的作用域守卫：`Drop` 时复位。
    ///
    /// 必须是守卫而不是"函数末尾调 `set_enabled(true)`"：`anim` 的开关是 thread_local，
    /// 而 `cargo test -- --test-threads=1` 下所有测试跑在同一线程上——一旦某个断言 panic
    /// 就再也复位不了，同线程后续测试全部在动画关闭状态下运行，依赖补间活跃的断言会被
    /// 静默弱化。
    struct AnimOff;
    impl AnimOff {
        fn new() -> Self {
            crate::anim::set_enabled(false);
            AnimOff
        }
    }
    impl Drop for AnimOff {
        fn drop(&mut self) {
            crate::anim::set_enabled(true);
        }
    }

    /// 行高可指定的可排序列表（`heights` 决定行数与各行高度）。`hook` 收到 (from, to)。
    /// 动画全局关闭，使补间瞬时收敛——否则回落阶段要等真实时钟，测试不确定。
    fn reorder_tree_with(
        hook: Rc<RefCell<Vec<(usize, usize)>>>,
        mode: reorder::CommitMode,
        heights: &[i32],
    ) -> (Tree, Vec<NodeId>, AnimOff) {
        let guard = AnimOff::new();
        let rows: Vec<Element> = heights
            .iter()
            .map(|&h| Element::leaf().width_match().height(h))
            .collect();
        let el = Element::reorder_list(rows)
            .commit_mode(mode)
            .on_reorder(move |_ctx, from, to| hook.borrow_mut().push((from, to)));
        let tree = layout(el);
        let root = tree.root.unwrap();
        let kids = tree.get(root).unwrap().children.clone();
        (tree, kids, guard)
    }

    /// 三行等高 40 的可排序列表。
    fn reorder_tree(
        hook: Rc<RefCell<Vec<(usize, usize)>>>,
        mode: reorder::CommitMode,
    ) -> (Tree, Vec<NodeId>, AnimOff) {
        reorder_tree_with(hook, mode, &[40, 40, 40])
    }

    /// 第 `row` 行手柄的中心点（手柄是行的首个子节点）。
    fn handle_center(tree: &Tree, rows: &[NodeId], row: usize) -> Point {
        let handle = tree.get(rows[row]).unwrap().children[0];
        let b = tree.abs_bounds(handle);
        Point::new(b.x + b.w / 2, b.y + b.h / 2)
    }

    fn relayout(tree: &mut Tree) {
        tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);
    }

    #[test]
    fn drag_handle_reorders_children_and_reports_indices() {
        let hook = Rc::new(RefCell::new(Vec::new()));
        let (mut tree, rows, _anim) = reorder_tree(hook.clone(), reorder::CommitMode::Children);
        let (mut hover, mut cap) = (None, None);
        let start = handle_center(&tree, &rows, 0);

        // 按下手柄：捕获落在手柄自身（它 capture 后返回 false，逻辑由列表接管）。
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        assert!(cap.is_some(), "按下手柄应捕获指针");

        // 拖到 y=110：首行视觉中心 110 越过第三行中心 100 → 目标位 2。
        let to_pos = Point::new(start.x, 110);
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Move, to_pos, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);
        // 让位：后两行各上移一个行高，首行跟指针下移。
        assert_eq!(tree.get(rows[1]).unwrap().offset.y, -40, "第二行应上移让位");
        assert_eq!(tree.get(rows[2]).unwrap().offset.y, -40, "第三行应上移让位");
        assert!(tree.get(rows[0]).unwrap().raised, "被拖行应提为浮起层");
        // 被拖行不走补间、直接跟指针（补间会带来橡皮筋般的滞后手感）：
        // 按下点 y=20 拖到 y=110，位移应精确等于 90。
        assert_eq!(
            tree.get(rows[0]).unwrap().offset.y,
            110 - start.y,
            "被拖行应精确跟随指针位移"
        );

        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Up, to_pos, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree); // 回落动画（已禁用→瞬时）结束并提交

        assert_eq!(*hook.borrow(), vec![(0, 2)], "应上报 (0, 2)");
        let after = tree.get(tree.root.unwrap()).unwrap().children.clone();
        assert_eq!(after, vec![rows[1], rows[2], rows[0]], "首行应移到末位");
        assert!(
            after.iter().all(|&r| tree.get(r).unwrap().offset.y == 0),
            "提交后所有视觉偏移必须清零，否则会与新布局叠加成双倍位移"
        );
        assert!(!tree.get(rows[0]).unwrap().raised, "提交后应取消浮起");
    }

    #[test]
    fn tap_below_threshold_does_not_reorder() {
        // 按下手柄后只抖动 2px：是一次点击，不该变成微小重排。
        let hook = Rc::new(RefCell::new(Vec::new()));
        let (mut tree, rows, _anim) = reorder_tree(hook.clone(), reorder::CommitMode::Children);
        let (mut hover, mut cap) = (None, None);
        let start = handle_center(&tree, &rows, 0);

        for (kind, y) in [
            (PointerKind::Down, start.y),
            (PointerKind::Move, start.y + 2),
            (PointerKind::Up, start.y + 2),
        ] {
            tree.dispatch_pointer(
                PointerEvent::single(kind, Point::new(start.x, y), MouseButton::Left),
                &mut hover,
                &mut cap,
            );
        }
        relayout(&mut tree);

        assert!(hook.borrow().is_empty(), "未超阈值不应触发重排回调");
        assert_eq!(
            tree.get(tree.root.unwrap()).unwrap().children,
            rows,
            "顺序不应变化"
        );
    }

    #[test]
    fn escape_cancels_drag_without_committing() {
        let hook = Rc::new(RefCell::new(Vec::new()));
        let (mut tree, rows, _anim) = reorder_tree(hook.clone(), reorder::CommitMode::Children);
        let (mut hover, mut cap) = (None, None);
        let start = handle_center(&tree, &rows, 0);
        let handle_id = tree.get(rows[0]).unwrap().children[0];

        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        tree.dispatch_pointer(
            PointerEvent::single(
                PointerKind::Move,
                Point::new(start.x, 110),
                MouseButton::Left,
            ),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);
        assert_ne!(tree.get(rows[1]).unwrap().offset.y, 0, "拖动中应已让位");

        // Esc 送到持有焦点的手柄（按下时 request_focus 已把焦点交给它）。
        tree.dispatch_key(
            KeyEvent {
                key: Key::Escape,
                pressed: true,
                shift: false,
                ctrl: false,
                alt: false,
                meta: false,
            },
            Some(handle_id),
        );
        relayout(&mut tree);

        assert!(hook.borrow().is_empty(), "取消不应触发回调");
        assert_eq!(
            tree.get(tree.root.unwrap()).unwrap().children,
            rows,
            "取消后顺序不变"
        );
        assert!(
            rows.iter().all(|&r| tree.get(r).unwrap().offset.y == 0),
            "取消后所有行应归位"
        );
        assert!(
            !tree.get(rows[0]).unwrap().raised,
            "取消后应取消浮起，否则该行会一直盖住兄弟并抢命中"
        );

        // 用户随后松手：捕获必须在这里归还。键盘路径不传播 capture 副作用
        // （`DispatchResult` 无 capture 字段），所以只能靠 Up 的兜底臂——漏掉它
        // 会让指针捕获永久泄漏，整个窗口失去响应。
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Up, Point::new(start.x, 110), MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        assert!(cap.is_none(), "取消后松手必须释放指针捕获");
    }

    #[test]
    fn escape_before_threshold_does_not_wedge_state_machine() {
        // 按下手柄但还没起拖就按 Esc：状态机必须干净收尾。曾因 on_update 里读的是
        // 未更新的局部 phase 而从早退分支直接返回——cancel 标志一直挂着，
        // 之后每次拖动都会被立刻取消，整个列表从此拖不动。
        let hook = Rc::new(RefCell::new(Vec::new()));
        let (mut tree, rows, _anim) = reorder_tree(hook.clone(), reorder::CommitMode::Children);
        let (mut hover, mut cap) = (None, None);
        let start = handle_center(&tree, &rows, 0);
        let handle_id = tree.get(rows[0]).unwrap().children[0];
        let esc = KeyEvent {
            key: Key::Escape,
            pressed: true,
            shift: false,
            ctrl: false,
            alt: false,
            meta: false,
        };

        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        tree.dispatch_key(esc, Some(handle_id));
        relayout(&mut tree);
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Up, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        assert!(cap.is_none(), "取消后松手必须释放指针捕获");

        // 关键回归点：紧接着再拖一次，必须正常生效。
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        tree.dispatch_pointer(
            PointerEvent::single(
                PointerKind::Move,
                Point::new(start.x, 110),
                MouseButton::Left,
            ),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Up, Point::new(start.x, 110), MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);

        assert_eq!(*hook.borrow(), vec![(0, 2)], "上一次取消不得污染后续拖动");
    }

    #[test]
    fn capture_lost_cancels_instead_of_committing() {
        // Alt+Tab / 别的窗口夺走捕获时，宿主补发一个远处坐标的合成 Up。既有约定是
        // "收尾/复位"而非"确认"（Slider 借它复位拖动），顺序不该被悄悄改掉。
        let hook = Rc::new(RefCell::new(Vec::new()));
        let (mut tree, rows, _anim) = reorder_tree(hook.clone(), reorder::CommitMode::Children);
        let (mut hover, mut cap) = (None, None);
        let start = handle_center(&tree, &rows, 0);

        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        tree.dispatch_pointer(
            PointerEvent::single(
                PointerKind::Move,
                Point::new(start.x, 110),
                MouseButton::Left,
            ),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);
        // UiHost::on_capture_lost 合成的事件（坐标 -1_000_000）。
        tree.dispatch_pointer(
            PointerEvent::single(
                PointerKind::Up,
                Point::new(-1_000_000, -1_000_000),
                MouseButton::Left,
            ),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);

        assert!(hook.borrow().is_empty(), "捕获丢失应取消而非提交");
        assert_eq!(
            tree.get(tree.root.unwrap()).unwrap().children,
            rows,
            "捕获丢失后顺序不变"
        );
        assert!(cap.is_none(), "捕获丢失后不应残留逻辑捕获");
    }

    #[test]
    fn unequal_row_heights_stack_correctly_through_real_dispatch() {
        // 表单行常带副标题/徽章，高度天然不齐。这条走真实事件路径验证重堆叠让位，
        // 而不只是测 stack_offsets 纯函数——布局给出的槽位与算法假设是否吻合，
        // 只有经 layout_root 才能验证。
        let hook = Rc::new(RefCell::new(Vec::new()));
        let (mut tree, rows, _anim) =
            reorder_tree_with(hook.clone(), reorder::CommitMode::Children, &[40, 60, 40]);
        let (mut hover, mut cap) = (None, None);
        let start = handle_center(&tree, &rows, 0);

        // 槽位应为 y=0/40/100。首行拖到末位：需越过末行中心 120。
        assert_eq!(tree.get(rows[1]).unwrap().bounds.y, 40);
        assert_eq!(tree.get(rows[2]).unwrap().bounds.y, 100);

        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        tree.dispatch_pointer(
            PointerEvent::single(
                PointerKind::Move,
                Point::new(start.x, 130),
                MouseButton::Left,
            ),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);

        // 抽掉 40 高的首行后，后两行各上移 40；首行则要落到 y=100（下移 100）。
        assert_eq!(tree.get(rows[1]).unwrap().offset.y, -40, "60 高行应上移 40");
        assert_eq!(tree.get(rows[2]).unwrap().offset.y, -40, "末行应上移 40");

        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Up, Point::new(start.x, 130), MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);
        assert_eq!(*hook.borrow(), vec![(0, 2)], "不等高列表也应算出正确目标位");
        assert_eq!(
            tree.get(tree.root.unwrap()).unwrap().children,
            vec![rows[1], rows[2], rows[0]],
            "首行应移到末位"
        );
    }

    #[test]
    fn callback_mode_reports_without_touching_children() {
        // 数据驱动场景：children 由上游重建负责，控件只上报意图。
        let hook = Rc::new(RefCell::new(Vec::new()));
        let (mut tree, rows, _anim) = reorder_tree(hook.clone(), reorder::CommitMode::Callback);
        let (mut hover, mut cap) = (None, None);
        let start = handle_center(&tree, &rows, 0);

        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        tree.dispatch_pointer(
            PointerEvent::single(
                PointerKind::Move,
                Point::new(start.x, 110),
                MouseButton::Left,
            ),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Up, Point::new(start.x, 110), MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);

        assert_eq!(*hook.borrow(), vec![(0, 2)], "应上报 (0, 2)");
        assert_eq!(
            tree.get(tree.root.unwrap()).unwrap().children,
            rows,
            "Callback 模式下控件不得自行重排 children"
        );
    }

    // ---- 数据驱动重排（reorder_list_signal） ----

    /// 数据信号驱动的三行等高列表；`hook` 收到 (from, to) 且**在回调里按实参改数据**
    /// ——这正是数据驱动模式约定的用法，也是「同帧重建」断言的前提。
    fn reorder_signal_tree(data: Signal<Vec<u32>>) -> (Tree, AnimOff) {
        let guard = AnimOff::new();
        let d = data;
        // 行内第二个子节点的高度编码数据值（`v * 2`），供断言反查是哪一项——
        // 比从节点树里挖标签文本稳，也不依赖文本引擎。
        let el = Element::reorder_list_signal(data, |v, handle| {
            Element::row()
                .width_match()
                .height(40)
                .child(handle)
                .child(Element::leaf().weight(1.0).height(v as i32 * 2))
        })
        .on_reorder(move |_ctx, from, to| {
            d.update(|v| {
                let x = v.remove(from);
                v.insert(to.min(v.len()), x);
            })
        });
        (layout(el), guard)
    }

    /// 各行第一个子节点就是手柄（本组测试的行构建函数把它放在行首）。
    fn signal_handle_center(tree: &Tree, row: usize) -> Point {
        let rows = tree.get(tree.root.unwrap()).unwrap().children.clone();
        let handle = tree.get(rows[row]).unwrap().children[0];
        let b = tree.abs_bounds(handle);
        Point::new(b.x + b.w / 2, b.y + b.h / 2)
    }

    /// 各行当前承载的数据值（从行内第二个子节点的高度反解），用来断言「重建结果
    /// 跟着数据走」而不只是节点数对得上。
    fn signal_row_values(tree: &Tree) -> Vec<u32> {
        tree.get(tree.root.unwrap())
            .unwrap()
            .children
            .iter()
            .map(|&r| {
                let body = tree.get(r).unwrap().children[1];
                (tree.get(body).unwrap().bounds.h / 2) as u32
            })
            .collect()
    }

    #[test]
    fn reorder_signal_rebuilds_rows_when_data_changes() {
        // 反向同步：应用改数据（「恢复默认」「重新载入配置」）→ 行随之重建。
        // 这正是 reorder_list 的 Children 模式做不到、非引入本构造器不可的那件事。
        let data = signal(vec![1u32, 2, 3]);
        let (mut tree, _anim) = reorder_signal_tree(data);
        assert_eq!(signal_row_values(&tree), vec![1, 2, 3]);

        data.set(vec![3, 1]);
        relayout(&mut tree);
        assert_eq!(
            signal_row_values(&tree),
            vec![3, 1],
            "行必须跟着数据重建（含行数变化）"
        );
    }

    #[test]
    fn reorder_signal_commits_and_rebuilds_in_same_frame() {
        let data = signal(vec![1u32, 2, 3]);
        let (mut tree, _anim) = reorder_signal_tree(data);
        let (mut hover, mut cap) = (None, None);
        let start = signal_handle_center(&tree, 0);

        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        let to_pos = Point::new(start.x, 110);
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Move, to_pos, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Up, to_pos, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        // 只跑一次 relayout：回落提交与按新数据重建必须发生在**同一帧**，否则会
        // 闪回一帧旧顺序（偏移已清零、children 还没换）。
        relayout(&mut tree);

        assert_eq!(data.get(), vec![2, 3, 1], "回调应把首项挪到末位");
        assert_eq!(
            signal_row_values(&tree),
            vec![2, 3, 1],
            "提交同帧就应重建出新顺序"
        );
        assert!(
            tree.get(tree.root.unwrap())
                .unwrap()
                .children
                .iter()
                .all(|&r| tree.get(r).unwrap().offset.y == 0 && !tree.get(r).unwrap().raised),
            "重建后的新行不得残留偏移或浮起态"
        );
    }

    #[test]
    fn reorder_signal_defers_rebuild_while_dragging() {
        // 拖动中重建会把槽位快照、补间下标与浮起样式指向的节点整批换掉，让位当场失准。
        // 故拖动期间的数据变更必须压到落定之后再落地。
        let data = signal(vec![1u32, 2, 3]);
        let (mut tree, _anim) = reorder_signal_tree(data);
        let (mut hover, mut cap) = (None, None);
        let start = signal_handle_center(&tree, 0);

        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, start, MouseButton::Left),
            &mut hover,
            &mut cap,
        );
        tree.dispatch_pointer(
            PointerEvent::single(
                PointerKind::Move,
                Point::new(start.x, start.y + 20),
                MouseButton::Left,
            ),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);

        // 拖动中来了一次外部数据变更（如后台刷新）。
        data.set(vec![7, 8]);
        relayout(&mut tree);
        assert_eq!(signal_row_values(&tree), vec![1, 2, 3], "拖动中不得重建行");

        tree.dispatch_pointer(
            PointerEvent::single(
                PointerKind::Up,
                Point::new(start.x, start.y + 20),
                MouseButton::Left,
            ),
            &mut hover,
            &mut cap,
        );
        relayout(&mut tree);
        assert_eq!(
            signal_row_values(&tree),
            vec![7, 8],
            "落定后应补上拖动期间积压的数据变更"
        );
    }

    /// 根因回归：`list_signal` 的容器是 `Element::scroll()`，`keyed` 曾直接用 `KeyedList`
    /// 换掉它的 `ScrollWidget`——布局仍是 `Layout::Scroll`（照样裁剪、画滚动条），处理
    /// 滚轮与拖动滚动条的控件却没了：看得见滚动条，滚不动。
    #[test]
    fn list_signal_scrolls_with_wheel() {
        use crate::event::PointerKind;
        let data = signal((0..10).collect::<Vec<u8>>());
        let mut tree = Tree::new();
        let list = Element::list_signal(data, |n| *n, |_| Element::leaf().width_match().height(30))
            .width(100)
            .height(100);
        let root = list.build(&mut tree);
        tree.root = Some(root);
        let mut te = crate::text::NullTextEngine;
        tree.layout_root(Size::new(100, 100), &mut te);
        assert_eq!(tree.get(root).unwrap().content_h, 300);

        let wheel = PointerEvent::single(
            PointerKind::Wheel(-120),
            Point::new(50, 50),
            MouseButton::Left,
        );
        let (mut h, mut cap) = (None, None);
        tree.dispatch_pointer(wheel, &mut h, &mut cap);
        tree.layout_root(Size::new(100, 100), &mut te);
        assert!(tree.get(root).unwrap().scroll_y > 0, "滚轮向下应滚动列表");
    }

    // ---- 滚动容器：跟随底部 / 头部插入锚定 / 边缘回调 ----

    fn scroll_wheel(tree: &mut Tree, notches: i32) {
        use crate::event::PointerKind;
        // Wheel 正=向上；每格 120 → 48px。
        let ev = PointerEvent::single(
            PointerKind::Wheel(notches * 120),
            Point::new(50, 50),
            MouseButton::Left,
        );
        let (mut h, mut cap) = (None, None);
        tree.dispatch_pointer(ev, &mut h, &mut cap);
    }

    /// 视口 200 高、`n` 个 50 高子项的滚动容器。
    fn scroll_with_rows(n: usize, configure: impl FnOnce(Element) -> Element) -> (Tree, NodeId) {
        let mut sc = Element::scroll().width(100).height(200);
        for _ in 0..n {
            sc = sc.child(Element::leaf().width_match().height(50));
        }
        let mut tree = Tree::new();
        let root = configure(sc).build(&mut tree);
        tree.root = Some(root);
        let mut te = crate::text::NullTextEngine;
        tree.layout_root(Size::new(100, 200), &mut te);
        (tree, root)
    }

    fn append_rows(tree: &mut Tree, root: NodeId, n: usize) {
        for _ in 0..n {
            let c = Element::leaf().width_match().height(50).build(tree);
            tree.add_child(root, c);
        }
        let mut te = crate::text::NullTextEngine;
        tree.layout_root(Size::new(100, 200), &mut te);
    }

    #[test]
    fn sticks_to_bottom_when_content_grows() {
        let (mut tree, root) = scroll_with_rows(10, |e| e.stick_to_bottom(true));
        assert_eq!(tree.get(root).unwrap().scroll_y, 300, "首次布局应滚到底");
        append_rows(&mut tree, root, 2);
        assert_eq!(
            tree.get(root).unwrap().scroll_y,
            400,
            "在底部时内容变高应跟随"
        );
    }

    #[test]
    fn does_not_follow_when_scrolled_up() {
        let (mut tree, root) = scroll_with_rows(10, |e| e.stick_to_bottom(true));
        scroll_wheel(&mut tree, 1); // 向上 48px
        let mut te = crate::text::NullTextEngine;
        tree.layout_root(Size::new(100, 200), &mut te);
        let y = tree.get(root).unwrap().scroll_y;
        assert_eq!(y, 252);
        append_rows(&mut tree, root, 2);
        assert_eq!(tree.get(root).unwrap().scroll_y, y, "离开底部后不应被拽回");
    }

    #[test]
    fn follows_again_after_returning_to_bottom() {
        let (mut tree, root) = scroll_with_rows(10, |e| e.stick_to_bottom(true));
        scroll_wheel(&mut tree, 1);
        let mut te = crate::text::NullTextEngine;
        tree.layout_root(Size::new(100, 200), &mut te);
        scroll_wheel(&mut tree, -1); // 回到底部
        tree.layout_root(Size::new(100, 200), &mut te);
        append_rows(&mut tree, root, 1);
        assert_eq!(tree.get(root).unwrap().scroll_y, 350);
    }

    #[test]
    fn stick_to_bottom_stays_within_four_px_tolerance() {
        let (mut tree, root) = scroll_with_rows(10, |e| e.stick_to_bottom(true));
        tree.get_mut(root).unwrap().scroll_y = 297; // 距底 3px，仍算"在底部"
        append_rows(&mut tree, root, 1);
        assert_eq!(tree.get(root).unwrap().scroll_y, 350);
    }

    fn prepend_list() -> (Tree, NodeId, Signal<Vec<u32>>) {
        let data = signal((100..150).collect::<Vec<u32>>());
        let mut tree = Tree::new();
        let list = Element::list_signal(data, |n| *n, |_| Element::leaf().width_match().height(40))
            .preserve_on_prepend(true)
            .width(100)
            .height(200);
        let root = list.build(&mut tree);
        tree.root = Some(root);
        let mut te = crate::text::NullTextEngine;
        tree.layout_root(Size::new(100, 200), &mut te);
        (tree, root, data)
    }

    #[test]
    fn prepend_keeps_first_visible_row_anchored() {
        let (mut tree, root, data) = prepend_list();
        let mut te = crate::text::NullTextEngine;
        assert!(tree.set_scroll_y(root, 400), "第 10 行在顶");
        tree.layout_root(Size::new(100, 200), &mut te);
        let row10 = tree.get(root).unwrap().children[10];
        let before = tree.abs_bounds(row10);
        assert_eq!(before.y, 0);

        let mut next: Vec<u32> = (0..5).collect();
        next.extend(100..150);
        data.set(next);
        tree.layout_root(Size::new(100, 200), &mut te);

        assert_eq!(tree.get(root).unwrap().scroll_y, 600);
        let node = tree.get(root).unwrap().children[15];
        assert_eq!(node, row10, "原行节点按键复用");
        assert_eq!(tree.abs_bounds(row10), before, "原第一个可见行位置不变");
    }

    #[test]
    fn append_does_not_move_scroll_when_preserving() {
        let (mut tree, root, data) = prepend_list();
        let mut te = crate::text::NullTextEngine;
        tree.set_scroll_y(root, 400);
        tree.layout_root(Size::new(100, 200), &mut te);
        let mut next: Vec<u32> = (100..150).collect();
        next.push(999);
        data.set(next);
        tree.layout_root(Size::new(100, 200), &mut te);
        assert_eq!(tree.get(root).unwrap().scroll_y, 400);
    }

    #[test]
    fn scroll_edge_fires_once_and_rearms() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let log: Rc<RefCell<Vec<ScrollEdge>>> = Rc::default();
        let sink = log.clone();
        let (mut tree, _root) = scroll_with_rows(10, move |e| {
            e.on_scroll_edge(move |_ctx, edge| sink.borrow_mut().push(edge))
        });
        let mut te = crate::text::NullTextEngine;
        let mut step = |tree: &mut Tree, notches: i32| {
            scroll_wheel(tree, notches);
            tree.layout_root(Size::new(100, 200), &mut te);
        };
        assert!(log.borrow().is_empty(), "初始就在顶部不算\"到达\"");
        step(&mut tree, -2); // 离开顶部 96px
        assert!(log.borrow().is_empty());
        step(&mut tree, 5); // 回顶
        assert_eq!(*log.borrow(), [ScrollEdge::Top]);
        step(&mut tree, 1); // 在顶部再滚
        assert_eq!(*log.borrow(), [ScrollEdge::Top], "边缘上不重复触发");
        step(&mut tree, -1); // 下滚 48 > 16，重新武装
        step(&mut tree, 5);
        assert_eq!(*log.borrow(), [ScrollEdge::Top, ScrollEdge::Top]);
        step(&mut tree, -10); // 到底
        assert_eq!(
            *log.borrow(),
            [ScrollEdge::Top, ScrollEdge::Top, ScrollEdge::Bottom]
        );
    }

    #[test]
    fn scroll_edge_ignores_content_shorter_than_viewport() {
        use std::cell::Cell;
        use std::rc::Rc;
        let n = Rc::new(Cell::new(0));
        let sink = n.clone();
        let (mut tree, _root) = scroll_with_rows(2, move |e| {
            e.on_scroll_edge(move |_ctx, _edge| sink.set(sink.get() + 1))
        });
        scroll_wheel(&mut tree, -3);
        let mut te = crate::text::NullTextEngine;
        tree.layout_root(Size::new(100, 200), &mut te);
        assert_eq!(n.get(), 0);
    }

    #[test]
    fn list_signal_rebuild_reclaims_row_signals() {
        // 根因回归：`row_fn` 里创建的信号曾随每次数据变化永久累积（运行时 arena 只增不减）。
        // 现在每行持有一个 SignalScope（`KeyedList`），删行 / 重建时随行回收；这里键全是 `()`，
        // 走的是整批重建分支。
        use crate::signal::stats;

        let data = signal(vec![1u8, 2, 3]);
        let mut tree = Tree::new();
        // 每行现造一个信号（放宽后的动态文案 API 让这种写法变得自然）。
        let list = Element::list_signal(
            data,
            |_| (),
            |n: u8| {
                let caption = signal(format!("第 {n} 行"));
                Element::label(caption)
            },
        );
        let root = list.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);

        // 先跑几轮让 arena 达到稳态（首批行的槽位也归 widget 的作用域管）。
        for i in 0..3u8 {
            data.set(vec![i, i + 1, i + 2]);
            tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);
        }
        let steady = stats();

        for i in 0..20u8 {
            data.set(vec![i, i + 1, i + 2]);
            tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);
        }
        let after = stats();

        assert_eq!(
            tree.get(root).unwrap().children.len(),
            3,
            "重建后行数仍正确"
        );
        assert_eq!(
            after.live, steady.live,
            "反复重建后活跃槽位数不应增长（每轮 3 个行信号曾在此永久累积）"
        );
        assert_eq!(
            after.capacity, steady.capacity,
            "槽位应被复用，arena 容量不应增长"
        );
    }

    #[test]
    fn host_signal_gives_weight_children_real_height_and_rebuilds() {
        // 回归：list_signal 容器是滚动布局（子元素按无限高度测量），内含 weight 正文的
        // 表格会高度崩塌为 0。host_signal 用普通 col 容器，weight 子元素应拿到确定高度。
        let data = signal(vec![1u8]);
        let mut tree = Tree::new();
        let host = Element::host_signal(data, |_| {
            Element::col()
                .width_match()
                .fill()
                .child(Element::label("头").height(20))
                .child(Element::leaf().weight(1.0)) // 模拟表格正文（weight 撑满剩余）
        });
        let root = host.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);
        let inner = tree.get(root).unwrap().children[0];
        let body = tree.get(inner).unwrap().children[1];
        assert_eq!(
            tree.get(body).unwrap().bounds.h,
            180,
            "weight 正文应拿到剩余高度（200 - 20 表头），而非崩塌为 0"
        );
        // 信号版本变化 → 下次布局整体重建（子节点替换为新数据的构建结果）。
        data.set(vec![1, 2]);
        tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);
        assert_eq!(
            tree.get(root).unwrap().children.len(),
            2,
            "信号变化后应按新数据重建子元素"
        );
    }

    #[test]
    fn host_signal_rebuilt_reactive_children_receive_on_update() {
        // 回归：dispatch_reactive_updates 曾用广播快照的存活集覆盖注册列表，把广播期间
        //（宿主 on_update 重建子树时）新注册的响应式节点抹掉——重建出的响应式表头/正文
        // 永远收不到 on_update，表格在宿主重建（如切换类别）后空白。
        let epoch = signal(vec![0u64]);
        let rows = signal(vec![vec!["a".to_string()]]);
        let host = Element::host_signal(epoch, move |_| {
            Element::table_sortable_server(vec![("列", 1.0)], rows, signal(None), |_, _| {})
        });
        let mut tree = Tree::new();
        let root = host.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);

        // 表格结构 col[header, divider, scroll]；表头单元格由 SortableHeader on_update 构建。
        let header_cells = |tree: &Tree| {
            let table = tree.get(tree.root.unwrap()).unwrap().children[0];
            let header = tree.get(table).unwrap().children[0];
            tree.get(header).unwrap().children.len()
        };
        assert_eq!(header_cells(&tree), 1, "初始表头应有单元格");

        // 触发宿主重建（模拟切换类别）：新表头应在同一帧收到 on_update 并构建单元格。
        epoch.set(vec![1]);
        tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);
        assert_eq!(
            header_cells(&tree),
            1,
            "重建后的表头应构建出单元格（注册不被抹掉）"
        );

        // 再次重建仍工作（前一轮的注册清理不误伤新注册）。
        epoch.set(vec![2]);
        tree.layout_root(Size::new(200, 200), &mut crate::text::NullTextEngine);
        assert_eq!(header_cells(&tree), 1, "再次重建仍应正常构建");
    }

    #[test]
    fn disabled_text_uses_text_disabled_color() {
        let theme = crate::theme::Theme::default();
        let style = Style {
            fg: Color::hex(0x123456),
            fg_role: None, // 显式 fg 覆盖（不走主题角色）
            ..Style::default()
        };
        // 启用：fg_role 为 None 时取样式自身前景色。
        assert_eq!(text_fg(true, &style, &theme), Color::hex(0x123456));
        // 禁用：统一降为 text_disabled（标签/说明随容器禁用一并置灰）。
        assert_eq!(text_fg(false, &style, &theme), theme.palette.text_disabled);
        // 启用 + fg_role（hint 的真实形态）：经 role 解析为 text_muted，不被禁用分支吞掉。
        let muted = Style {
            fg_role: Some(crate::style::Role::TextMuted),
            ..Style::default()
        };
        assert_eq!(text_fg(true, &muted, &theme), theme.palette.text_muted);
        assert_eq!(text_fg(false, &muted, &theme), theme.palette.text_disabled);
    }

    /// 记录 `draw_text` 颜色实参的最小 Canvas，用于在 paint 级守护"禁用置灰"接线。
    #[derive(Default)]
    struct CaptureCanvas {
        last_text_color: std::cell::Cell<Option<Color>>,
        /// 本次绘制画过的全部文本：供"文案随信号变"的断言读取（有些控件除了文案
        /// 还会画装饰字形，如 NavRow 右侧的 chevron，故不能只留最后一条）。
        texts: RefCell<Vec<String>>,
    }
    impl crate::render::Canvas for CaptureCanvas {
        fn dpi_scale(&self) -> f32 {
            1.0
        }
        fn fill_rect(&mut self, _: f32, _: f32, _: f32, _: f32, _: &crate::render::Paint) {}
        fn fill_round_rect(
            &mut self,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: &crate::render::Paint,
        ) {
        }
        fn stroke_round_rect(
            &mut self,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: &crate::render::Paint,
        ) {
        }
        fn draw_line(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: &crate::render::Paint) {}
        fn fill_circle(&mut self, _: f32, _: f32, _: f32, _: &crate::render::Paint) {}
        fn draw_shadow(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: Color) {}
        fn draw_image(
            &mut self,
            _: &crate::render::image::Image,
            _: Rect,
            _: crate::render::image::Fit,
            _: f32,
            _: f32,
        ) {
        }
        fn draw_text(
            &mut self,
            text: &str,
            _rect: Rect,
            color: Color,
            _align: crate::spec::Align,
            _ts: &crate::text::TextStyle,
        ) {
            self.last_text_color.set(Some(color));
            self.texts.borrow_mut().push(text.to_string());
        }
        fn measure_text(&mut self, _: &str, _: &crate::text::TextStyle) -> Size {
            Size::ZERO
        }
        fn push_layer(&mut self, _: f32) {}
        fn pop_layer(&mut self) {}
        fn save(&mut self) {}
        fn restore(&mut self) {}
        fn clip_rect(&mut self, _: Rect) {}
    }

    /// 按字符数估算宽度的 Canvas：用于可控地触发/规避 Label 的单行省略截断。
    struct WidthCanvas;
    impl crate::render::Canvas for WidthCanvas {
        fn dpi_scale(&self) -> f32 {
            1.0
        }
        fn fill_rect(&mut self, _: f32, _: f32, _: f32, _: f32, _: &crate::render::Paint) {}
        fn fill_round_rect(
            &mut self,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: &crate::render::Paint,
        ) {
        }
        fn stroke_round_rect(
            &mut self,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: f32,
            _: &crate::render::Paint,
        ) {
        }
        fn draw_line(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: &crate::render::Paint) {}
        fn fill_circle(&mut self, _: f32, _: f32, _: f32, _: &crate::render::Paint) {}
        fn draw_shadow(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: Color) {}
        fn draw_image(
            &mut self,
            _: &crate::render::image::Image,
            _: Rect,
            _: crate::render::image::Fit,
            _: f32,
            _: f32,
        ) {
        }
        fn draw_text(
            &mut self,
            _: &str,
            _: Rect,
            _: Color,
            _: crate::spec::Align,
            _: &crate::text::TextStyle,
        ) {
        }
        fn measure_text(&mut self, text: &str, ts: &crate::text::TextStyle) -> Size {
            Size::new(
                (text.chars().count() as f32 * ts.size).ceil() as i32,
                ts.line_height_px().unwrap_or(ts.size).ceil() as i32,
            )
        }
        fn push_layer(&mut self, _: f32) {}
        fn pop_layer(&mut self) {}
        fn save(&mut self) {}
        fn restore(&mut self) {}
        fn clip_rect(&mut self, _: Rect) {}
    }

    #[test]
    fn label_text_truncated_reflects_actual_overflow_and_gates_tooltip() {
        use crate::core::Widget;
        let mut label = Label::new("这是一段用来测试截断状态的说明文字");
        label.max_lines = Some(1);
        label.truncate = Truncate::End;
        let style = Style::default();
        let mut cv = WidthCanvas;

        // 未绘制过：尚不知道是否溢出，但功能已启用 → Some(false)（保守不弹）。
        assert_eq!(label.text_truncated(), Some(false));

        // 足够宽：完整显示，未截断。
        let wide = Rect::new(0, 0, 1000, 20);
        label.paint(wide, wide, false, true, &mut cv, &style);
        assert_eq!(label.text_truncated(), Some(false));

        // 变窄后重绘（不同 content.w → 缓存 miss 重新计算）：应判定为已截断。
        let narrow = Rect::new(0, 0, 40, 20);
        label.paint(narrow, narrow, false, true, &mut cv, &style);
        assert_eq!(label.text_truncated(), Some(true));

        // 未配置 truncate/max_lines(1) 的普通 Label：截断概念不适用 → None。
        let plain = Label::new("短文本");
        assert_eq!(plain.text_truncated(), None);
    }

    /// 截断门控只管"正文全文"型提示：单行省略的 Label 配一条**不同内容**的说明，
    /// 没截断也要弹（曾一律压掉，摘要行上的版本说明因此永远看不到）。
    #[test]
    fn untruncated_label_still_shows_explanatory_tooltip() {
        let tip_of = |el: Element| {
            let mut tree = Tree::new();
            let root = el.build(&mut tree);
            tree.root = Some(root);
            tree.layout_root(Size::new(400, 40), &mut crate::text::NullTextEngine);
            tree.node_tooltip(root)
        };
        let clamped = |text: &str| Element::label(text).max_lines(1).truncate(Truncate::End);
        assert_eq!(
            tip_of(clamped("minSdk 24").tooltip("Android 7.0")).as_deref(),
            Some("Android 7.0")
        );
        assert_eq!(tip_of(clamped("minSdk 24").tooltip("minSdk 24")), None);
    }

    /// **多行**限行的截断状态同样要如实反映，否则 tooltip 会无条件弹。
    ///
    /// 多行路径只做高度裁剪、不重排文本，paint 期拿不到"完整排版有多高"，故判断落在
    /// measure：那里已经有完整排版高度与 `max_lines` 封顶值。此前这一支恒返回 `None`，
    /// 于是 `Tree::node_tooltip` 的门控失效——两行说明哪怕一个字都没被裁，悬停也会弹出
    /// 一个与可见文字一模一样的提示（下游的多行设置行正踩这个）。
    #[test]
    fn multiline_label_reports_truncation_from_measure() {
        use crate::core::Widget;
        use crate::text::LineAwareTextEngine;
        let mut te = LineAwareTextEngine;
        let style = Style::default();
        let mut label = Label::new("这是一段需要折成好几行才放得下的较长说明文字");
        label.max_lines = Some(2);

        // 窄到必须折成三行以上 → 两行封顶必然裁掉内容。
        label.measure(Size::new(60, 1000), &style, &mut te);
        assert_eq!(label.text_truncated(), Some(true), "折行数超过上限即为截断");

        // 给足宽度：一行就放得下，没有任何内容被裁。
        label.measure(Size::new(4000, 1000), &style, &mut te);
        assert_eq!(
            label.text_truncated(),
            Some(false),
            "没裁到内容就不该报截断"
        );

        // 不限行的 Label：截断概念不适用。
        let free = Label::new("同样的文字，但不限行");
        free.measure(Size::new(60, 1000), &style, &mut te);
        assert_eq!(free.text_truncated(), None);
    }

    #[test]
    fn label_paint_wires_enabled_to_text_color() {
        use crate::core::Widget;
        let style = Style {
            fg: Color::hex(0x123456),
            fg_role: None, // 显式 fg 覆盖（不走主题角色）
            ..Style::default()
        };
        let r = Rect::new(0, 0, 100, 20);
        let disabled_col = crate::theme::current().palette.text_disabled;

        let paint_color = |draw: &dyn Fn(&mut CaptureCanvas)| {
            let mut cv = CaptureCanvas::default();
            draw(&mut cv);
            cv.last_text_color.get()
        };

        // Label：启用取 style.fg，禁用取 text_disabled。
        let label = Label::new("x");
        assert_eq!(
            paint_color(&|cv| label.paint(r, r, false, true, cv, &style)),
            Some(Color::hex(0x123456))
        );
        assert_eq!(
            paint_color(&|cv| label.paint(r, r, false, false, cv, &style)),
            Some(disabled_col)
        );

        // 绑信号的 label：独立覆盖（不依赖"共用同一函数"的隐含推理）。
        let dl = Label::new(crate::signal::signal(String::from("y")));
        assert_eq!(
            paint_color(&|cv| dl.paint(r, r, false, true, cv, &style)),
            Some(Color::hex(0x123456))
        );
        assert_eq!(
            paint_color(&|cv| dl.paint(r, r, false, false, cv, &style)),
            Some(disabled_col)
        );
    }

    #[test]
    fn hover_leave_reaches_interactive_container_with_child() {
        // 回归：可点击容器内有子节点（命中返回最深子节点）时，hover 移开容器后容器本身
        // 仍须收到 Leave——否则带 label 的表格单元格点击后高亮卡住（"点击过的一直高亮"）。
        use crate::core::{EventCtx, Widget};
        use crate::event::{Event, MouseButton, PointerEvent, PointerKind};
        use crate::geometry::Point;
        use std::cell::Cell as StdCell;
        use std::rc::Rc;
        struct LeaveProbe(Rc<StdCell<u32>>);
        impl Widget for LeaveProbe {
            fn on_event(&mut self, _ctx: &mut EventCtx, ev: &Event) -> bool {
                if let Event::Pointer(p) = ev {
                    if p.kind == PointerKind::Leave {
                        self.0.set(self.0.get() + 1);
                    }
                }
                false
            }
        }
        let leaves = Rc::new(StdCell::new(0u32));
        // A：带子 label 的容器（探针）；B：相邻普通块。
        let ui = Element::row()
            .fill()
            .child(
                Element::stack()
                    .width(50)
                    .height(50)
                    .widget(LeaveProbe(leaves.clone()))
                    .child(Element::label("x").fill()),
            )
            .child(Element::leaf().width(50).height(50));
        let mut tree = Tree::new();
        let root = ui.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(100, 50), &mut crate::text::NullTextEngine);
        let (mut hover, mut capture) = (None, None);
        // 移到 A（命中其子 label），再移到 B → A 容器应收到 Leave。
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Move, Point::new(25, 25), MouseButton::Left),
            &mut hover,
            &mut capture,
        );
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Move, Point::new(75, 25), MouseButton::Left),
            &mut hover,
            &mut capture,
        );
        assert!(
            leaves.get() >= 1,
            "hover 移开容器后容器应收到 Leave，实得 {}",
            leaves.get()
        );
    }

    /// `field` 的标签列宽与行高必须来自主题，且改主题真的改得动——这正是把尺寸
    /// 从签名里拿掉的理由，接不上主题就等于换了个地方硬编码。
    #[test]
    fn field_lays_out_label_column_from_theme() {
        let th = crate::theme::current();
        let (lw, gap, h) = (
            th.form.label_width(),
            th.form.gap(&th.metrics),
            th.form.row_height(),
        );
        // 套一层填充容器：`layout` 会把根拉满窗口，直接量根就量不到行的固有高度。
        let row_of = |el: Element| {
            let tree = layout(Element::col().fill().child(el));
            let row = tree.get(tree.root.unwrap()).unwrap().children[0];
            (tree.get(row).unwrap().bounds, {
                let kids = tree.get(row).unwrap().children.clone();
                kids.iter()
                    .map(|k| tree.get(*k).unwrap().bounds)
                    .collect::<Vec<_>>()
            })
        };

        let (row, kids) = row_of(Element::field("音量", Element::leaf().width(40).height(20)));
        assert_eq!(kids.len(), 2, "field = 标签 + 控件");
        assert_eq!(row.h, h, "行高应取主题");
        assert_eq!(kids[0].w, lw, "标签列宽应取主题");
        assert_eq!(kids[1].x, lw + gap, "控件紧跟标签列（列宽 + 间距）");

        // 换主题后重建，尺寸随之改变。
        let mut t2 = crate::theme::Theme::default();
        t2.form.label_width = Some(60);
        t2.form.row_height = Some(28);
        crate::theme::set_current(std::rc::Rc::new(t2));
        let (row, kids) = row_of(Element::field("音量", Element::leaf().width(40).height(20)));
        assert_eq!(row.h, 28);
        assert_eq!(kids[0].w, 60);
        crate::theme::set_current(std::rc::Rc::new(crate::theme::Theme::default()));
    }

    /// 组合框文字区右沿恒让开下拉箭头：`pad_x` 变了，`trail` 要反向补偿，两者之和不变。
    /// 否则内距调小后文字与光标会压到箭头上。
    #[test]
    fn combo_box_text_stays_clear_of_the_chevron_when_pad_x_changes() {
        let right_inset = |el: Element| {
            let mut el = el;
            let ti = text_input_of(el.widget.as_any_mut().unwrap()).unwrap();
            let c = ti.config_mut();
            c.pad_x + c.trail
        };
        let base = || Element::combo_box(signal(String::new()), vec!["a", "b"]);
        let default = right_inset(base());
        assert_eq!(right_inset(base().pad_x(2)), default, "pad_x(2) 后右沿不动");
        assert_eq!(right_inset(base().pad_x(20)), default, "pad_x(20) 同理");
    }

    /// `setting_row` 的立身之本是「控件贴右缘」。左块靠 `weight(1.0)` 吃掉剩余宽度，
    /// 一旦丢了这个权重控件就会缩回标签旁边，与 `field` 再无区别。
    #[test]
    fn setting_row_pins_control_to_trailing_edge() {
        let tree = layout(Element::col().fill().child(Element::setting_row(
            "隐藏状态栏",
            Element::leaf().width(40).height(20),
        )));
        let row = tree.get(tree.root.unwrap()).unwrap().children[0];
        let kids = tree.get(row).unwrap().children.clone();
        assert_eq!(kids.len(), 2, "setting_row = 左块 + 控件");
        let ctl = tree.get(kids[1]).unwrap().bounds;
        assert_eq!(ctl.x + ctl.w, 200, "控件右缘应贴住 200px 宽的行右缘");
        // 单行设置行定高，与 field 同一档：一列表单行必须等高。
        let f = crate::theme::current();
        assert_eq!(
            tree.get(row).unwrap().bounds.h,
            f.form.row_height(),
            "单行 setting_row 应取主题行高"
        );

        // 带副标题的行反过来按内容撑高，否则副标题会被定高挤掉。
        let tree = layout(Element::col().fill().child(Element::setting_row_desc(
            "隐藏状态栏",
            "启动后自动隐藏",
            Element::leaf().width(40).height(20),
        )));
        let row = tree.get(tree.root.unwrap()).unwrap().children[0];
        let left = tree.get(row).unwrap().children[0];
        let (h, left_h) = (
            tree.get(row).unwrap().bounds.h,
            tree.get(left).unwrap().bounds.h,
        );
        assert_eq!(
            h,
            left_h + 2 * f.form.row_pad_y(&f.metrics),
            "副标题行 = 内容 + 内边距"
        );
        assert!(h > f.form.row_height(), "两行文字应撑得比单行行高更高");
    }

    /// 带副标题的行：说明排在标签**下方**（同一左块内），且用弱化文字色——
    /// 副标题若与标签同色同号，两行字会读成两个并列标签。
    ///
    /// 取 `TextSubtle` 这**第三档**而非 `TextMuted`：标题已是正文档，说明再压一档
    /// 才拉得开层次；`TextMuted` 是次级正文的档位，用在这里两行字仍显得同重。
    #[test]
    fn setting_row_desc_stacks_subtle_description_under_label() {
        let el = Element::setting_row_desc("模糊音纠错", "z/zh 不区分", Element::leaf().width(40));
        let left = &el.children[0];
        assert_eq!(left.children.len(), 2, "左块 = 标签 + 副标题");
        assert_eq!(
            left.children[1].style.fg_role,
            Some(crate::style::Role::TextSubtle),
            "副标题应为三级弱化文字色"
        );
        assert!(
            left.children[1].style.font_size() < left.children[0].style.font_size(),
            "副标题字号应小于标签"
        );
        // 无副标题时左块只有标签，不留空节点占位。
        let plain = Element::setting_row("模糊音纠错", Element::leaf().width(40));
        assert_eq!(plain.children[0].children.len(), 1);
    }

    /// 表单行的限行开关在主题上：不设即不限（保持"按内容换行"的既有默认），设了则
    /// 末尾省略与看全文的 tooltip **一并**到位——截断意味着信息不完整，只配前一半
    /// 等于把说明文字直接丢掉。说明文字长度常由后端数据决定，而 `setting_row_desc`
    /// 返回的是拼好的容器、调用方够不到内部 label，这条路只能由主题给。
    #[test]
    fn form_rows_clamp_lines_only_when_theme_asks() {
        fn label_at(el: &mut Element, path: &[usize]) -> (Option<usize>, Truncate, Option<String>) {
            let mut cur = el;
            for i in path {
                cur = &mut cur.children[*i];
            }
            let tip = cur.tooltip.as_ref().map(|t| t.resolve().into_owned());
            let l = cur
                .widget
                .as_any_mut()
                .and_then(|a| a.downcast_mut::<Label>())
                .expect("该位置应是 label");
            (l.max_lines, l.truncate, tip)
        }
        let long = "第一次按键直接上屏符号，再次按键改为另一形态，所见即所得";
        let row = || Element::setting_row_desc("智能符号", long, Element::leaf().width(40));

        // 默认主题：不限行、不省略、不挂提示。
        let (ml, tr, tip) = label_at(&mut row(), &[0, 1]);
        assert_eq!(
            (ml, tr, tip),
            (None, Truncate::None, None),
            "默认应保持不限行"
        );

        let mut t = crate::theme::Theme::default();
        t.form.label_max_lines = Some(1);
        t.form.desc_max_lines = Some(1);
        crate::theme::set_current(std::rc::Rc::new(t));

        let (ml, tr, tip) = label_at(&mut row(), &[0, 1]);
        assert_eq!(ml, Some(1), "副标题应按主题限行");
        assert_eq!(tr, Truncate::End, "限行须配末尾省略，否则是硬裁");
        assert_eq!(tip.as_deref(), Some(long), "截断后须能悬浮看全文");
        // 标签走同一条路（`field` 的标签列同样会被长文本撑破）。
        let (ml, _, tip) = label_at(&mut row(), &[0, 0]);
        assert_eq!(ml, Some(1));
        assert_eq!(tip.as_deref(), Some("智能符号"));

        // 含换行的说明：限行之外**也挂 tooltip**。多行说明被限成一行后，全文只剩
        // 悬浮这一条路——早先为躲 debug_assert 跳过它，等于把最该兜的那类兜没了。
        let mut multi = Element::setting_row_desc("标题", "第一行\n第二行", Element::leaf());
        let (ml, _, tip) = label_at(&mut multi, &[0, 1]);
        assert_eq!(ml, Some(1), "多行文本同样限行");
        assert_eq!(
            tip.as_deref(),
            Some("第一行\n第二行"),
            "含换行的说明截断后也须能悬浮看全文"
        );

        crate::theme::set_current(std::rc::Rc::new(crate::theme::Theme::default()));
    }

    /// 卡片 = 标题 + 分隔线 + 内容，底色走角色延迟解析（运行期换主题跟随）。
    #[test]
    fn card_stacks_title_divider_and_body() {
        use crate::style::{Brush, Role};
        let el = Element::card("通知", Element::label("正文"));
        assert_eq!(el.children.len(), 3, "卡片 = 标题 + 分隔线 + 内容");
        assert!(
            matches!(el.style.bg, Some(Brush::Role(Role::Surface))),
            "卡片底色应为 Surface 角色（换主题自动跟随）"
        );
        assert!(
            matches!(el.children[1].style.bg, Some(Brush::Role(Role::Divider))),
            "第二个子节点应是分隔线"
        );
        // 标题不设死高：长标题要能在卡片宽度内换行，分隔线随之下移。
        assert_eq!(el.children[0].height, crate::spec::Dimension::Wrap);
    }

    #[test]
    fn grid_chunks_items_into_rows_and_pads_last() {
        // 5 项 2 列 → 3 行；末行 1 真项 + 1 空占位，列数对齐。
        let items: Vec<Element> = (0..5).map(|_| Element::label("x")).collect();
        let tree = layout(Element::grid(2, 8, items));
        let root = tree.root.unwrap();
        let rows = tree.get(root).unwrap().children.clone();
        assert_eq!(rows.len(), 3, "5 项 2 列应分 3 行");
        assert_eq!(
            tree.get(rows[0]).unwrap().children.len(),
            2,
            "整行应有 2 个单元格"
        );
        assert_eq!(
            tree.get(rows[2]).unwrap().children.len(),
            2,
            "末行应补空占位到 2 列"
        );
    }

    #[test]
    fn table_builds_header_divider_and_scroll_body() {
        // table → col[header, divider, scroll]；scroll 内每行一个 (row + divider) 包裹。
        let tree = layout(Element::table(
            vec![("A", 1.0), ("B", 1.0)],
            vec![vec!["1", "2"], vec!["3", "4"]],
        ));
        let root = tree.root.unwrap();
        let top = tree.get(root).unwrap().children.clone();
        assert_eq!(top.len(), 3, "表格 = 表头 + 分隔线 + 滚动正文");
        let scroll = top[2];
        assert_eq!(tree.get(scroll).unwrap().children.len(), 2, "正文应有 2 行");
    }

    /// `.clip()`：无内边距的圆角描边容器里，贴边的直角内容（表头底色这类）不得盖出
    /// 圆角与描边。经真实 build → layout → paint，取四角与描边处的像素。
    #[test]
    fn clip_keeps_flush_content_inside_rounded_border() {
        use crate::render::skia::SkiaCanvas;
        const RED: Color = Color::rgb(255, 0, 0);
        let render = |clip: bool| {
            let inner = Element::col().width_match().weight(1.0).bg(RED);
            let mut card = Element::col()
                .width_match()
                .weight(1.0)
                .bg(Color::rgb(255, 255, 255))
                .corner(16.0)
                .border(Color::rgb(0, 0, 255), 2)
                .child(inner);
            if clip {
                card = card.clip();
            }
            let root = Element::col()
                .fill()
                .bg(Color::rgb(0, 255, 0))
                .padding(10)
                .child(card);
            let tree = layout(root);
            let mut pm = tiny_skia::Pixmap::new(200, 200).unwrap();
            {
                let mut c = SkiaCanvas::new(&mut pm);
                tree.paint(&mut c);
            }
            pm
        };
        let rgb = |pm: &tiny_skia::Pixmap, x, y| {
            let p = pm.pixel(x, y).unwrap();
            (p.red(), p.green(), p.blue())
        };
        // 对照组：不裁时红底盖住左上圆角外（应是外层绿）与左边描边（应是蓝）。
        let raw = render(false);
        assert_eq!(
            rgb(&raw, 11, 11),
            (255, 0, 0),
            "对照组前提：不裁时红底应盖出圆角"
        );
        let pm = render(true);
        assert_eq!(rgb(&pm, 11, 11), (0, 255, 0), "圆角外应露出外层底色");
        assert_eq!(rgb(&pm, 188, 188), (0, 255, 0), "右下圆角外应露出外层底色");
        assert_eq!(rgb(&pm, 10, 100), (0, 0, 255), "左边描边不得被内容盖住");
        assert_eq!(rgb(&pm, 100, 189), (0, 0, 255), "底边描边不得被内容盖住");
        assert_eq!(rgb(&pm, 100, 100), (255, 0, 0), "内容区照常绘制");
    }

    #[test]
    fn drop_routes_to_widget_under_point() {
        let got: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = got.clone();
        // 占满窗口的容器挂拖放回调（等价全窗接收）。
        let tree = layout(Element::col().fill().on_drop_files(move |_ctx, paths| {
            sink.borrow_mut().extend_from_slice(paths);
        }));
        let mut tree = tree;
        let res = tree.dispatch_files(
            Point::new(50, 50),
            vec![PathBuf::from("a.txt"), PathBuf::from("b.png")],
        );
        assert!(res.consumed, "落点命中带回调的容器应消费");
        assert_eq!(got.borrow().len(), 2, "回调应收到 2 个文件");
        assert_eq!(got.borrow()[0], PathBuf::from("a.txt"));
    }

    #[test]
    fn drop_ignored_when_no_handler() {
        let mut tree = layout(Element::col().fill());
        let res = tree.dispatch_files(Point::new(50, 50), vec![PathBuf::from("a.txt")]);
        assert!(!res.consumed, "无回调时拖放不消费");
    }

    #[test]
    fn window_drag_hits_caption_not_button() {
        // 标题栏行（window_drag）：左半 Label（非交互）、右侧关闭按钮（可聚焦）。
        let tree = layout(
            Element::row()
                .width_match()
                .height(40)
                .window_drag()
                .child(Element::label("标题").width(120).height(40))
                .child(
                    Element::window_button(WindowButtonKind::Close)
                        .width(46)
                        .height(40),
                ),
        );
        // Label 区域 → 可拖（拖动窗口）。
        assert!(tree.drag_hit_at(Point::new(40, 20)), "标题文字区应为拖动区");
        // 按钮区域 → 不拖（交按钮处理点击）。
        assert!(!tree.drag_hit_at(Point::new(130, 20)), "按钮区不应拖动窗口");
        // 交互命中：按钮区为交互控件（平台据此判 HTCLIENT），拖动区/文字区不是。
        assert!(
            tree.interactive_hit_at(Point::new(130, 20)),
            "按钮区应判为交互控件"
        );
        assert!(
            !tree.interactive_hit_at(Point::new(40, 20)),
            "标题文字区不应判为交互控件"
        );
    }

    #[test]
    fn clickable_container_in_drag_region_is_not_caption() {
        // 自绘标题栏的常见结构：拖动区里嵌一个 clickable 容器，容器内是文字。
        // NullTextEngine 测不出文字尺寸，故给 label 显式尺寸模拟真实测量。
        let tree = layout(
            Element::col()
                .fill()
                .child(
                    Element::row()
                        .width_match()
                        .height(38)
                        .cross(Align::Stretch)
                        .window_drag()
                        .child(Element::label("wind-dict").width(120).height(38))
                        .child(
                            Element::row()
                                .cross(Align::Center)
                                .padding_xy(11, 0)
                                .height_match()
                                .clickable()
                                .on_click(|_| {})
                                .child(Element::label("历史").width(25).height(17)),
                        ),
                )
                .child(Element::col().fill()),
        );
        // 入口的文字区（label 落在 y 10..27）：应交给 Clickable，而不是拖窗。
        assert!(
            !tree.drag_hit_at(Point::new(135, 19)),
            "clickable 容器内的文字不该判为拖动区"
        );
        assert!(
            tree.interactive_hit_at(Point::new(135, 19)),
            "该判为交互控件（HTCLIENT）"
        );
        // 品牌文字区仍应可拖。
        assert!(tree.drag_hit_at(Point::new(60, 19)));
    }

    #[test]
    fn inner_window_drag_wins_over_outer_clickable() {
        // 反向嵌套：整块可点的卡片里再留一条拖动条。判据取父链上**最近**的裁决者，
        // 故内层的 window_drag 该赢——若改成「链上有没有可聚焦节点」就会判反。
        let tree = layout(
            Element::col()
                .fill()
                .clickable()
                .on_click(|_| {})
                .child(
                    Element::row()
                        .width_match()
                        .height(38)
                        .window_drag()
                        .child(Element::label("标题").width(120).height(38)),
                )
                .child(Element::col().fill()),
        );
        assert!(
            tree.drag_hit_at(Point::new(60, 19)),
            "内层 window_drag 比外层 clickable 更具体，应判拖动区"
        );
        assert!(
            !tree.interactive_hit_at(Point::new(60, 19)),
            "同一次裁决只能有一个赢家，判了拖动区就不该再判交互控件"
        );
        // 拖动条之外仍归外层 clickable。
        assert!(!tree.drag_hit_at(Point::new(60, 100)));
        assert!(tree.interactive_hit_at(Point::new(60, 100)));
    }

    /// 在 200×200 窗口里布局「顶部标题栏 + 模态对话框」，面板尺寸由参数给定。
    fn layout_titlebar_with_modal(panel_w: i32, panel_h: i32) -> Tree {
        let show = crate::signal::signal(true);
        let titlebar = Element::row()
            .width_match()
            .height(40)
            .window_drag()
            .child(Element::label("标题").width(120).height(40))
            .child(
                Element::window_button(WindowButtonKind::Close)
                    .width(46)
                    .height(40),
            );
        layout(
            Element::stack()
                .fill()
                .child(Element::col().fill().child(titlebar))
                .child(Element::dialog(
                    show,
                    Element::col()
                        .width(panel_w)
                        .height(panel_h)
                        .bg_role(crate::style::Role::Surface),
                )),
        )
    }

    #[test]
    fn window_drag_survives_modal_scrim() {
        // 回归：模态遮罩全窗覆盖，普通命中会停在遮罩上，导致无边框窗口弹出对话框后
        // 标题栏拿不到 HTCAPTION、整窗拖不动。拖动判定须穿透遮罩（scrim_passthrough）。
        let tree = layout_titlebar_with_modal(120, 80); // 居中面板 y 60..140，不压标题栏
        assert!(
            tree.drag_hit_at(Point::new(40, 20)),
            "对话框弹出时，遮罩下的标题栏文字区仍应可拖窗"
        );
        assert!(
            !tree.drag_hit_at(Point::new(130, 20)),
            "窗口按钮区仍不拖窗（交按钮处理）"
        );
        // 模态语义不变：遮罩照旧屏蔽标题栏窗口按钮（交互判定走普通命中，不穿透）。
        assert!(
            !tree.interactive_hit_at(Point::new(130, 20)),
            "模态期间窗口按钮应被遮罩屏蔽，不判为交互控件"
        );
    }

    #[test]
    fn modal_panel_over_titlebar_blocks_drag() {
        // 面板自身压住标题栏的部分不可拖——按的是对话框内容，不是标题栏。
        let tree = layout_titlebar_with_modal(120, 200); // 居中面板 x 40..160，y 0..200
        assert!(
            !tree.drag_hit_at(Point::new(100, 20)),
            "被对话框面板压住的标题栏区域不应拖窗"
        );
        assert!(
            tree.drag_hit_at(Point::new(20, 20)),
            "面板左侧露出的标题栏区域仍可拖窗"
        );
    }

    // ---- 对话框面板拖动 ----

    /// 200×200 窗口里居中的 120×120 对话框面板（拖动带 y 40..92）。
    /// `body` 是面板内容；面板自带背景，故命中在它这里落定、再冒泡到遮罩。
    fn dialog_tree(show: Signal<bool>, body: Element) -> Tree {
        layout(Element::dialog(
            show,
            Element::col()
                .width(120)
                .height(120)
                .bg(Color::rgba(40, 40, 40, 255))
                .child(body),
        ))
    }

    /// 对话框面板节点：遮罩（根）的唯一子。
    fn dialog_panel_id(tree: &Tree) -> crate::core::NodeId {
        tree.get(tree.root.unwrap()).unwrap().children[0]
    }

    fn press(tree: &mut Tree, at: Point, hover: &mut Option<NodeId>, cap: &mut Option<NodeId>) {
        tree.dispatch_pointer(
            crate::event::PointerEvent::single(
                PointerKind::Down,
                at,
                crate::event::MouseButton::Left,
            ),
            hover,
            cap,
        );
    }

    fn drag_to(tree: &mut Tree, at: Point, hover: &mut Option<NodeId>, cap: &mut Option<NodeId>) {
        tree.dispatch_pointer(
            crate::event::PointerEvent::single(
                PointerKind::Move,
                at,
                crate::event::MouseButton::Left,
            ),
            hover,
            cap,
        );
    }

    #[test]
    fn dialog_drag_band_moves_panel() {
        let show = signal(true);
        let mut tree = dialog_tree(show, Element::leaf().width(120).height(120));
        let panel = dialog_panel_id(&tree);
        let (mut hover, mut cap) = (None, None);

        // 面板顶部带内按下（面板 y 40..160，带 40..92）。
        press(&mut tree, Point::new(60, 50), &mut hover, &mut cap);
        assert!(cap.is_some(), "在拖动带内按下应捕获指针");

        drag_to(&mut tree, Point::new(80, 70), &mut hover, &mut cap);
        assert_eq!(
            tree.get(panel).unwrap().offset,
            Point::new(20, 20),
            "面板应精确跟随指针位移"
        );

        // 位移写在 offset 上，relayout 不该冲掉它（居中布局照旧）。
        relayout(&mut tree);
        assert_eq!(
            tree.get(panel).unwrap().offset,
            Point::new(20, 20),
            "relayout 不应清掉拖动位移"
        );
    }

    #[test]
    fn dialog_body_press_does_not_drag() {
        let show = signal(true);
        let mut tree = dialog_tree(show, Element::leaf().width(120).height(120));
        let panel = dialog_panel_id(&tree);
        let (mut hover, mut cap) = (None, None);

        // 面板正文区（y=150，远在拖动带 40..92 之外）。
        press(&mut tree, Point::new(60, 150), &mut hover, &mut cap);
        assert!(cap.is_none(), "拖动带之外按下不应起拖");
        drag_to(&mut tree, Point::new(120, 190), &mut hover, &mut cap);
        assert_eq!(
            tree.get(panel).unwrap().offset,
            Point::new(0, 0),
            "拖动带之外的拖拽不应挪动面板"
        );
    }

    #[test]
    fn dialog_drag_band_yields_to_button() {
        // 拖动带里的按钮照常响应点击：按下被按钮消费，冒泡不到遮罩。
        // 这是白拿的——拖动挂在最外层遮罩上，靠的正是"谁先消费谁优先"。
        let show = signal(true);
        let mut tree = dialog_tree(
            show,
            Element::row()
                .width(120)
                .height(40)
                .child(Element::button("确定").width(40).height(40)),
        );
        let panel = dialog_panel_id(&tree);
        let (mut hover, mut cap) = (None, None);

        // 按钮占面板左上 x 40..80、y 40..80，在拖动带内。
        press(&mut tree, Point::new(60, 60), &mut hover, &mut cap);
        drag_to(&mut tree, Point::new(100, 100), &mut hover, &mut cap);
        assert_eq!(
            tree.get(panel).unwrap().offset,
            Point::new(0, 0),
            "按在拖动带里的按钮上不应拖动面板"
        );

        // 同一条带里按钮右侧的空白处则可拖。
        let (mut hover, mut cap) = (None, None);
        press(&mut tree, Point::new(100, 60), &mut hover, &mut cap);
        drag_to(&mut tree, Point::new(110, 70), &mut hover, &mut cap);
        assert_eq!(
            tree.get(panel).unwrap().offset,
            Point::new(10, 10),
            "带内非交互区仍应可拖"
        );
    }

    #[test]
    fn dialog_drag_keeps_band_reachable() {
        // 不要求面板整体留在窗口内（大对话框正要能拖开），只保证拖动带还抓得回来。
        let show = signal(true);
        let mut tree = dialog_tree(show, Element::leaf().width(120).height(120));
        let panel = dialog_panel_id(&tree);
        let (mut hover, mut cap) = (None, None);

        press(&mut tree, Point::new(60, 50), &mut hover, &mut cap);
        drag_to(&mut tree, Point::new(900, 900), &mut hover, &mut cap);

        let r = tree.abs_bounds(panel);
        // 窗口 200×200，keep_w=96：面板左缘最远到 200-96=104。
        assert_eq!(r.x, 104, "右拖应停在仍露出 96px 的位置");
        // keep_h=32：面板顶最远到 200-32=168。
        assert_eq!(r.y, 168, "下拖应停在拖动带仍露出 32px 的位置");

        // 反向拖同样有界：向上不越过窗口顶，向左至少留 96px。
        drag_to(&mut tree, Point::new(-900, -900), &mut hover, &mut cap);
        let r = tree.abs_bounds(panel);
        assert_eq!(r.x, 96 - 120, "左拖应停在仍露出 96px 的位置");
        assert_eq!(r.y, 0, "上拖不应越过窗口顶");
    }

    #[test]
    fn dialog_reopen_resets_drag_offset() {
        // 拖动只对当次生效：这些节点是常驻树的，位移不会因隐藏自己清掉，
        // 必须靠 ModalScrim 在 on_update 里识别"重新弹出"来复位。
        let show = signal(true);
        let mut tree = dialog_tree(show, Element::leaf().width(120).height(120));
        let panel = dialog_panel_id(&tree);
        let (mut hover, mut cap) = (None, None);

        press(&mut tree, Point::new(60, 50), &mut hover, &mut cap);
        drag_to(&mut tree, Point::new(80, 70), &mut hover, &mut cap);
        tree.dispatch_pointer(
            crate::event::PointerEvent::single(
                PointerKind::Up,
                Point::new(80, 70),
                crate::event::MouseButton::Left,
            ),
            &mut hover,
            &mut cap,
        );
        assert_ne!(tree.get(panel).unwrap().offset, Point::new(0, 0));

        show.set(false);
        relayout(&mut tree);
        show.set(true);
        relayout(&mut tree);
        assert_eq!(
            tree.get(panel).unwrap().offset,
            Point::new(0, 0),
            "重新弹出应回到居中"
        );
    }

    #[test]
    fn align_xy_places_child_at_top_right() {
        // stack 里一个 align 管两轴（End = 右下），要"右上"必须分轴给值。
        // 根节点由 layout_root 撑到窗口尺寸 200×200，故 20px 的子右缘落在 180。
        let tree = layout(
            Element::stack()
                .fill()
                .child(Element::leaf().width(20).height(20).align(Align::End))
                .child(
                    Element::leaf()
                        .width(20)
                        .height(20)
                        .align_xy(Align::End, Align::Start),
                ),
        );
        let kids = tree.get(tree.root.unwrap()).unwrap().children.clone();
        let bottom_right = tree.get(kids[0]).unwrap().bounds;
        let top_right = tree.get(kids[1]).unwrap().bounds;
        assert_eq!(
            (bottom_right.x, bottom_right.y),
            (180, 180),
            "align(End)=右下"
        );
        assert_eq!(
            (top_right.x, top_right.y),
            (180, 0),
            "align_xy(End,Start)=右上"
        );
    }

    #[test]
    fn window_button_click_requests_op() {
        let mut tree = layout(
            Element::window_button(WindowButtonKind::Minimize)
                .width(46)
                .height(40),
        );
        let mut hover = None;
        let mut capture = None;
        let at = Point::new(20, 20);
        tree.dispatch_pointer(
            crate::event::PointerEvent::single(
                PointerKind::Down,
                at,
                crate::event::MouseButton::Left,
            ),
            &mut hover,
            &mut capture,
        );
        let res = tree.dispatch_pointer(
            crate::event::PointerEvent::single(
                PointerKind::Up,
                at,
                crate::event::MouseButton::Left,
            ),
            &mut hover,
            &mut capture,
        );
        assert_eq!(
            res.window_op,
            Some(crate::event::WindowOp::Minimize),
            "最小化按钮点击应请求 Minimize"
        );
    }

    #[test]
    fn window_button_space_requests_op() {
        // 回归：窗口按钮 focusable=true（供 drag_hit_at 判定），Tab 能停上去，
        // 但此前 on_event 只有 Pointer 分支——按空格没反应，成了键盘死角。
        let mut tree = layout(
            Element::window_button(WindowButtonKind::Minimize)
                .width(46)
                .height(40),
        );
        let btn = tree.focusable_order()[0];
        let k = |key| crate::event::KeyEvent {
            key,
            pressed: true,
            shift: false,
            ctrl: false,
            alt: false,
            meta: false,
        };
        let res = tree.dispatch_key(k(Key::Space), Some(btn));
        assert_eq!(
            res.window_op,
            Some(crate::event::WindowOp::Minimize),
            "空格应等同点击，请求 Minimize"
        );
        let res = tree.dispatch_key(k(Key::Enter), Some(btn));
        assert_eq!(
            res.window_op,
            Some(crate::event::WindowOp::Minimize),
            "回车同理"
        );
    }

    #[test]
    fn tooltip_attaches_to_node_and_resolves_by_hit() {
        // .tooltip(..) 挂到节点上；命中最深节点即可取到其提示文本。
        let tree = layout(
            Element::col().fill().child(
                Element::label("帮助")
                    .width(100)
                    .height(30)
                    .tooltip("说明文本"),
            ),
        );
        let hit = tree.hit_test(Point::new(20, 15)).expect("应命中标签");
        assert_eq!(
            tree.node_tooltip(hit).as_deref(),
            Some("说明文本"),
            "命中节点应取到 tooltip"
        );
        // 根容器未设 tooltip → None。
        assert_eq!(
            tree.node_tooltip(tree.root.unwrap()),
            None,
            "未设 tooltip 的节点应为 None"
        );
    }

    /// 自绘控件可按当前命中项动态给出提示，且优先于节点静态文本；
    /// 返回 None 时回退到静态文本。
    #[test]
    fn widget_tooltip_overrides_static_and_falls_back() {
        struct Chart {
            hit: std::rc::Rc<std::cell::Cell<Option<u8>>>,
        }
        impl crate::core::Widget for Chart {
            fn measure(
                &self,
                _a: crate::geometry::Size,
                _s: &crate::style::Style,
                _t: &mut dyn crate::text::TextEngine,
            ) -> crate::geometry::Size {
                crate::geometry::Size::new(100, 30)
            }
            fn tooltip(&self) -> Option<String> {
                self.hit.get().map(|i| format!("第 {i} 项"))
            }
        }

        let hit = std::rc::Rc::new(std::cell::Cell::new(None));
        let tree = layout(
            Element::col().fill().child(
                Element::leaf()
                    .widget(Chart { hit: hit.clone() })
                    .width(100)
                    .height(30)
                    .tooltip("静态说明"),
            ),
        );
        let node = tree.hit_test(Point::new(20, 15)).expect("应命中图表");

        // 未命中数据点 → 回退到节点静态文本。
        assert_eq!(tree.node_tooltip(node).as_deref(), Some("静态说明"));

        // 命中某项 → 控件的动态文案胜出。
        hit.set(Some(3));
        assert_eq!(tree.node_tooltip(node).as_deref(), Some("第 3 项"));
    }

    /// 测试用最小自绘控件。
    struct Probe;
    impl crate::core::Widget for Probe {
        fn measure(
            &self,
            _a: crate::geometry::Size,
            _s: &crate::style::Style,
            _t: &mut dyn crate::text::TextEngine,
        ) -> crate::geometry::Size {
            crate::geometry::Size::new(10, 10)
        }
    }

    /// `widget()` 的正常用法：空槽位（leaf 与三种容器）都能挂。
    #[test]
    fn widget_mounts_on_empty_slots() {
        for e in [
            Element::leaf(),
            Element::col(),
            Element::row(),
            Element::stack(),
        ] {
            let _ = e.widget(Probe);
        }
    }

    /// 守卫回归：挂到已经是控件的节点上，等于把原控件静默丢掉——按钮不再是
    /// 按钮，却既不报错也没有任何迹象。debug 下必须当场炸出来。
    #[test]
    #[should_panic(expected = "该节点已有控件")]
    fn widget_rejects_replacing_a_control() {
        let _ = Element::button("确定").widget(Probe);
    }

    /// 同一守卫覆盖组合构造器：`scroll()` 是容器，但它内部已挂了滚动控件，
    /// 盖掉就没有滚动了。
    #[test]
    #[should_panic(expected = "该节点已有控件")]
    fn widget_rejects_replacing_a_composed_container_widget() {
        let _ = Element::scroll().widget(Probe);
    }

    /// `scroll_position` 三条 debug 守卫的回归钉子（同 `widget_rejects_*` 惯例）：
    /// 误用必须当场炸出来，而不是布局期才表现出「信号不动」之类的无声症状。
    #[test]
    #[should_panic(expected = "scroll_position() 只能用于滚动容器")]
    fn scroll_position_rejects_non_scroll_container() {
        let _ = Element::col().scroll_position(signal(0i32));
    }

    #[test]
    #[should_panic(expected = "scroll_position() 需要可写信号")]
    fn scroll_position_rejects_derived_signal() {
        let src = signal(0i32);
        let _ = Element::scroll().scroll_position(src.map(|v| *v));
    }

    #[test]
    #[should_panic(expected = "scroll_position() 一期仅支持纵向滚动容器")]
    fn scroll_position_rejects_horizontal_container() {
        let _ = Element::scroll()
            .scroll_axis(crate::spec::ScrollAxis::Horizontal)
            .scroll_position(signal(0i32));
    }

    /// 无静态 tooltip 的自绘控件，未命中时不应弹出空提示。
    #[test]
    fn widget_tooltip_absent_yields_none() {
        struct Silent;
        impl crate::core::Widget for Silent {
            fn measure(
                &self,
                _a: crate::geometry::Size,
                _s: &crate::style::Style,
                _t: &mut dyn crate::text::TextEngine,
            ) -> crate::geometry::Size {
                crate::geometry::Size::new(50, 20)
            }
        }
        let tree = layout(
            Element::col()
                .fill()
                .child(Element::leaf().widget(Silent).width(50).height(20)),
        );
        let node = tree.hit_test(Point::new(10, 10)).expect("应命中控件");
        assert_eq!(tree.node_tooltip(node), None);
    }

    /// 启用/可见两轴的三形态（静态 / 信号 / 闭包）各自能独立关掉节点，且互为取与。
    #[test]
    fn enabled_and_visible_three_forms_each_gate() {
        let en = signal(true);
        let vis = signal(true);
        let cond_en = signal(true);
        let cond_vis = signal(true);
        let tree = layout(
            Element::col()
                .fill()
                .child(Element::button("静态").enabled(false).visible(false))
                .child(
                    Element::button("信号")
                        .enabled_signal(en)
                        .visible_signal(vis),
                )
                .child(
                    Element::button("闭包")
                        .enabled_when(move || cond_en.get())
                        .visible_when(move || cond_vis.get()),
                ),
        );
        let kids = tree.get(tree.root.unwrap()).unwrap().children.clone();
        let node = |i: usize| tree.get(kids[i]).unwrap();
        assert!(!node(0).own_enabled(), "enabled(false) 应禁用");
        assert!(!node(0).effective_visible(), "visible(false) 应隐藏");
        // 信号/闭包形态默认放行，翻转后各自关掉自己那一路。
        assert!(node(1).own_enabled() && node(1).effective_visible());
        assert!(node(2).own_enabled() && node(2).effective_visible());
        en.set(false);
        vis.set(false);
        assert!(!node(1).own_enabled(), "enabled_signal(false) 应禁用");
        assert!(!node(1).effective_visible(), "visible_signal(false) 应隐藏");
        cond_en.set(false);
        cond_vis.set(false);
        assert!(!node(2).own_enabled(), "enabled_when 假值应禁用");
        assert!(!node(2).effective_visible(), "visible_when 假值应隐藏");
    }

    /// 常量禁用只落静态位，不得为此分配信号——signal 槽尚未回收，
    /// 每个 `.disabled(true)` 占一个永不释放的槽是纯泄漏。
    #[test]
    fn static_disable_allocates_no_signal() {
        for el in [
            Element::button("A").disabled(true),
            Element::button("B").enabled(false),
        ] {
            let mut tree = Tree::new();
            let id = el.build(&mut tree);
            let n = tree.get(id).unwrap();
            assert!(n.enabled.is_none(), "静态禁用不应挂信号");
            assert!(!n.enabled_static, "静态禁用应落在 enabled_static 上");
            assert!(!n.own_enabled());
        }
        // disabled(false) 是显式启用，与默认一致。
        let mut tree = Tree::new();
        let id = Element::button("C").disabled(false).build(&mut tree);
        assert!(tree.get(id).unwrap().own_enabled());
    }

    #[test]
    fn drop_skips_disabled_subtree() {
        let got = signal(0u32);
        let sink = got;
        // 回调挂在被禁用的容器上：核心拦截，不触发。
        let mut tree = layout(
            Element::col()
                .fill()
                .disabled(true)
                .on_drop_files(move |_ctx, _paths| sink.set(sink.get() + 1)),
        );
        let res = tree.dispatch_files(Point::new(50, 50), vec![PathBuf::from("a.txt")]);
        assert!(!res.consumed, "禁用子树不接收拖放");
        assert_eq!(got.get(), 0);
    }

    // ---- 动态文案（TextContent 绑 Signal<String>）----

    /// 绑信号的控件在测量时现取文案：改信号 + 重排 → 节点宽度跟着变。
    /// 覆盖 button / link / label / checkbox 四个控件（各自独立断言，不靠"共用同一
    /// 载体类型"的隐含推理——真正共用的是 `TextContent`，但每个控件都得自己在
    /// measure 里 resolve 一次，漏掉哪个都只有该控件不跟随）。
    fn measured_width_after(el: Element, caption: Signal<String>, next: &str) -> (i32, i32) {
        // 控件挂在行容器里：根节点会被拉伸到窗口宽，只有非根的 Wrap 宽度节点才反映测量值。
        let mut tree = Tree::new();
        let root = Element::row().fill().child(el).build(&mut tree);
        tree.root = Some(root);
        let relayout = |tree: &mut Tree| {
            tree.layout_root(Size::new(400, 200), &mut crate::text::NullTextEngine)
        };
        relayout(&mut tree);
        let child = tree.get(root).unwrap().children[0];
        let before = tree.get(child).unwrap().bounds.w;
        caption.set(String::from(next));
        relayout(&mut tree);
        let after = tree.get(child).unwrap().bounds.w;
        (before, after)
    }

    #[test]
    fn button_caption_signal_changes_measured_width() {
        let caption = signal(String::from("播放"));
        let (before, after) = measured_width_after(Element::button(caption), caption, "暂停播放");
        assert!(
            after > before,
            "按钮文案变长后应重新测量出更大的宽度（{before} → {after}）"
        );
    }

    #[test]
    fn link_caption_signal_changes_measured_width() {
        let caption = signal(String::from("展开"));
        let (before, after) = measured_width_after(
            Element::link(caption).url("https://example.com"),
            caption,
            "收起全部细节",
        );
        assert!(
            after > before,
            "链接文案变长后应重新测量（{before} → {after}）"
        );
    }

    #[test]
    fn label_caption_signal_changes_measured_width() {
        let caption = signal(String::from("就绪"));
        let (before, after) =
            measured_width_after(Element::label(caption), caption, "同步中，请稍候");
        assert!(
            after > before,
            "标签文案变长后应重新测量（{before} → {after}）"
        );
    }

    #[test]
    fn checkbox_caption_signal_changes_measured_width() {
        let caption = signal(String::from("启用"));
        let state = signal(false);
        let (before, after) =
            measured_width_after(Element::checkbox(caption, state), caption, "启用后台同步");
        assert!(
            after > before,
            "复选框文案变长后应重新测量（{before} → {after}）"
        );
    }

    #[test]
    fn painted_text_follows_signal_in_every_bound_widget() {
        // 测量之外还得确认真的画的是新串（只测宽度的话，把文案缓存进截断结果里的实现
        // 也能蒙混过关），且**每个**控件都得自己在 paint 里 resolve 一次——漏掉哪个
        // 就只有那个控件不跟随，故逐个独立断言而非抽样。
        let caption = signal(String::from("播放"));
        let style = Style::default();
        let r = Rect::new(0, 0, 200, 30);
        let group = signal(0usize);
        let checked = signal(false);
        let widgets: Vec<Box<dyn Widget>> = vec![
            Box::new(Label::new(caption)),
            Box::new(Button::new(caption)),
            Box::new(link::Link::new(caption)),
            Box::new(CheckBox::new(caption, checked)),
            Box::new(RadioButton::new(caption, group, 0)),
            Box::new(nav::NavRow::new(caption)),
            Box::new(containers::IconButton::glyph(caption)),
            // 空文本框画的是占位提示：随页号变的提示走的也是这条。
            Box::new(TextInput::new(signal(String::new()), caption)),
        ];
        let painted = |w: &dyn Widget| {
            let mut cv = CaptureCanvas::default();
            w.paint(r, r, false, true, &mut cv, &style);
            let t = cv.texts.borrow().clone();
            t
        };
        for w in &widgets {
            let got = painted(w.as_ref());
            assert!(
                got.iter().any(|t| t == "播放"),
                "初始文案应画出信号当前值，实得 {got:?}"
            );
        }
        caption.set(String::from("暂停"));
        for w in &widgets {
            let got = painted(w.as_ref());
            assert!(
                got.iter().any(|t| t == "暂停"),
                "改信号后应画出新文案，实得 {got:?}"
            );
        }
    }

    /// 装一份中 / 英两语的测试目录（固定从中文起步）。英文译文刻意更长，便于同时
    /// 断言"量出来的宽度也变了"。
    #[cfg(feature = "i18n")]
    fn install_container_locales() {
        crate::i18n::install(
            crate::i18n::Locales::builder()
                .embed(
                    "[meta]\nlocale = \"zh-CN\"\n[w]\ncard = \"卡片\"\nrow = \"设置项\"\n\
                     desc = \"说明\"\nfield = \"字段\"\nopt = \"甲\"\nopt2 = \"乙\"\n\
                     tab = \"标签\"\nseg = \"分段\"\nitem = \"条目\"\nfold = \"折叠\"\n\
                     acc = \"面板\"\nmenu = \"菜单\"\nchip = \"标记\"\ntip = \"提示\"\n",
                )
                .embed(
                    "[meta]\nlocale = \"en\"\n[w]\ncard = \"Card\"\nrow = \"Setting\"\n\
                     desc = \"Description\"\nfield = \"Field\"\nopt = \"A much longer option\"\n\
                     opt2 = \"B\"\ntab = \"Tab\"\nseg = \"Segment\"\nitem = \"Item\"\n\
                     fold = \"Fold\"\nacc = \"Panel\"\nmenu = \"Menu\"\nchip = \"Chip\"\n\
                     tip = \"Tip\"\n",
                )
                .initial(crate::i18n::Initial::Fixed("zh-CN".into()))
                .build(),
        );
    }

    /// 容器 / 选项型构造器收 `t!`：**同一棵树**换语言后再 layout + paint，画出的是新语言
    /// 文字，旧语言一个字都不剩；下拉的测量宽度随译文变长。
    ///
    /// 判据必须是同一棵树：构建期就把译文定格成 `String` 的实现，重建树也能画出新语言，
    /// 只有不重建、仍画出新字才说明控件真的每帧现取。
    #[test]
    #[cfg(feature = "i18n")]
    fn container_constructors_follow_language_switch() {
        install_container_locales();
        let sel = signal(0usize);
        let open = signal(Some(0usize));
        let ui = Element::col()
            .child(Element::card(
                crate::t!("w.card"),
                Element::col()
                    .width_match()
                    .child(Element::setting_row(
                        crate::t!("w.row"),
                        Element::leaf().size(40, 20),
                    ))
                    .child(Element::setting_row_desc(
                        crate::t!("w.row"),
                        crate::t!("w.desc"),
                        Element::leaf().size(40, 20),
                    ))
                    .child(Element::field(
                        crate::t!("w.field"),
                        Element::leaf().size(40, 20),
                    )),
            ))
            .child(Element::dropdown(
                vec![crate::t!("w.opt"), crate::t!("w.opt2")],
                sel,
            ))
            .child(Element::tabs(sel, vec![(crate::t!("w.tab"), Element::col())]).height(60))
            .child(Element::segmented(vec![crate::t!("w.seg")], sel))
            .child(Element::list(vec![crate::t!("w.item")], sel).height(40))
            .child(Element::collapsible(
                crate::t!("w.fold"),
                signal(false),
                Element::col(),
            ))
            .child(Element::accordion(
                open,
                vec![(crate::t!("w.acc"), Element::col())],
            ))
            .child(Element::check_menu(crate::t!("w.menu"), vec![]))
            .child(Element::chip(crate::t!("w.chip"), |_| {}));

        let mut tree = Tree::new();
        let root = ui.build(&mut tree);
        tree.root = Some(root);
        let mut eng = crate::text::NullTextEngine;
        let mut frame = |tree: &mut Tree| {
            tree.layout_root(Size::new(800, 1200), &mut eng);
            let mut cv = CaptureCanvas::default();
            tree.paint(&mut cv);
            let dd = tree.get(root).unwrap().children[1];
            (cv.texts.into_inner(), tree.abs_bounds(dd).w)
        };

        let zh = [
            "卡片",
            "设置项",
            "说明",
            "字段",
            "甲",
            "标签",
            "分段",
            "条目",
            "折叠",
            "面板",
            "菜单",
            "标记",
        ];
        let en = [
            "Card",
            "Setting",
            "Description",
            "Field",
            "A much longer option",
            "Tab",
            "Segment",
            "Item",
            "Fold",
            "Panel",
            "Menu",
            "Chip",
        ];
        let (before, dd_zh) = frame(&mut tree);
        for want in zh {
            assert!(
                before.iter().any(|t| t == want),
                "中文帧应画出 {want:?}：{before:?}"
            );
        }

        assert!(crate::i18n::LocaleHandle::new().set("en"));
        let (after, dd_en) = frame(&mut tree);
        for want in en {
            assert!(
                after.iter().any(|t| t == want),
                "换英文后应画出 {want:?}：{after:?}"
            );
        }
        for stale in zh {
            assert!(
                !after.iter().any(|t| t == stale),
                "换英文后不该再画旧译文 {stale:?}：{after:?}"
            );
        }
        assert!(
            dd_en > dd_zh,
            "下拉按最宽选项测量：译文变长后同一控件应量得更宽（{dd_zh} → {dd_en}）"
        );

        crate::i18n::install(crate::i18n::Locales::default());
    }

    /// `.tooltip(t!(..))`：悬停提示在弹出时现取，换语言后同一节点给出新译文。
    /// 表单行限行时挂的"看全文"提示走的也是这条（`clamp_lines` 不在构建期 resolve）。
    #[test]
    #[cfg(feature = "i18n")]
    fn tooltip_follows_language_switch() {
        install_container_locales();
        let mut tree = Tree::new();
        let root = Element::stack()
            .size(40, 20)
            .tooltip(crate::t!("w.tip"))
            .build(&mut tree);
        tree.root = Some(root);
        assert_eq!(tree.node_tooltip(root).as_deref(), Some("提示"));
        assert!(crate::i18n::LocaleHandle::new().set("en"));
        assert_eq!(tree.node_tooltip(root).as_deref(), Some("Tip"));
        crate::i18n::install(crate::i18n::Locales::default());
    }

    #[test]
    fn truncation_cache_keyed_by_text_not_stale() {
        // 截断缓存的 key 必须含文案：否则绑信号的 label 换了文案仍画上一次的截断串。
        let caption = signal(String::from("AAAAAAAAAAAAAAAAAAAA"));
        let label = Label {
            text: TextContent::from(caption),
            max_lines: Some(1),
            truncate: Truncate::End,
            trunc_cache: RefCell::new(None),
            multiline_overflow: Cell::new(false),
            overflow: text_fit::WrapClip::default(),
        };
        let style = Style::default();
        let r = Rect::new(0, 0, 40, 20);
        let painted = |draw: &dyn Fn(&mut WidthCanvas)| {
            let mut cv = WidthCanvas;
            draw(&mut cv);
        };
        // 先画一次把截断结果写进缓存。
        painted(&|cv| label.paint(r, r, false, true, cv, &style));
        let first = label.trunc_cache.borrow().clone().unwrap();
        caption.set(String::from("BBBBBBBBBBBBBBBBBBBB"));
        painted(&|cv| label.paint(r, r, false, true, cv, &style));
        let second = label.trunc_cache.borrow().clone().unwrap();
        assert_ne!(first.0, second.0, "缓存键里的文案应随信号更新");
        assert!(
            second.1.starts_with('B'),
            "换文案后应重算截断串，实得 {}",
            second.1
        );
    }

    /// 固定宽的单行截断 Label：换主题默认字族后宽度不变，缓存键必须变——否则沿用旧字体
    /// 算出的截断串（新字体更宽则溢出、更窄则截早），`text_truncated` 也跟着错。
    #[test]
    fn truncation_cache_keyed_by_default_family() {
        use crate::theme::{set_current, Theme};
        let set = |f: &str| {
            set_current(std::rc::Rc::new(Theme {
                font_family: Some(f.into()),
                ..Theme::default()
            }))
        };
        let label = Label {
            text: TextContent::from("AAAAAAAAAAAAAAAAAAAA"),
            max_lines: Some(1),
            truncate: Truncate::End,
            trunc_cache: RefCell::new(None),
            multiline_overflow: Cell::new(false),
            overflow: text_fit::WrapClip::default(),
        };
        let style = Style::default();
        let r = Rect::new(0, 0, 40, 20);
        set("甲");
        label.paint(r, r, false, true, &mut WidthCanvas, &style);
        let first = label.trunc_cache.borrow().clone().unwrap();
        set("乙");
        label.paint(r, r, false, true, &mut WidthCanvas, &style);
        let second = label.trunc_cache.borrow().clone().unwrap();
        assert_ne!(first.0, second.0, "换默认字族后应重算截断串，而非命中旧键");
    }

    #[test]
    fn click_writing_signal_requests_relayout_not_just_repaint() {
        // 文案变化会改变测量宽度，光重绘不够。点击回调里写信号时，核心把失效强度
        // 升到 `DamageReq::Layout`（宿主据此置 needs_full → 整窗帧必先 layout_root
        // 重新 measure）。这条链是动态文案能"改宽度"的前提，故在此锁住。
        let caption = signal(String::from("播放"));
        let mut tree = Tree::new();
        let root = Element::button(caption)
            .width(120)
            .height(30)
            .on_click(move |_| caption.set(String::from("暂停")))
            .build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 60), &mut crate::text::NullTextEngine);
        let mut hover = None;
        let mut capture = None;
        let at = Point::new(10, 10);
        tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Down, at, MouseButton::Left),
            &mut hover,
            &mut capture,
        );
        let res = tree.dispatch_pointer(
            PointerEvent::single(PointerKind::Up, at, MouseButton::Left),
            &mut hover,
            &mut capture,
        );
        assert!(
            matches!(res.damage, crate::core::DamageReq::Layout(_)),
            "点击回调里写信号应升级为 Layout 级失效（仅 Rect 会导致文案变了却不重排）"
        );
        assert_eq!(caption.get(), "暂停");
    }

    /// P0-2 回归：单行输入的 Enter 应到达 `on_submit`。
    ///
    /// 没有它时错在哪：单行 Enter 此前落进 `if self.is_multiline()` 守卫的否定分支，
    /// 而 `Tree::dispatch_key` 不冒泡——事件就地消失。「唤起 → 打字 → 回车确认」这条
    /// 通路在应用层无从实现。
    #[test]
    fn single_line_enter_reaches_on_submit() {
        use crate::event::{Key, KeyEvent};
        use std::cell::Cell as StdCell;
        use std::rc::Rc;
        let fired = Rc::new(StdCell::new(0u32));
        let f = fired.clone();
        let text = crate::signal::signal(String::from("词"));
        let ui = Element::col().child(
            Element::text_input(text, "查词…")
                .height(30)
                .on_submit(move |_| f.set(f.get() + 1)),
        );
        let mut tree = Tree::new();
        let root = ui.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 60), &mut crate::text::NullTextEngine);
        let input = tree.focusable_order()[0];

        let res = tree.dispatch_key(
            KeyEvent {
                key: Key::Enter,
                pressed: true,
                shift: false,
                ctrl: false,
                alt: false,
                meta: false,
            },
            Some(input),
        );
        assert_eq!(fired.get(), 1, "单行 Enter 应触发 on_submit");
        assert!(res.consumed, "触发了回调就该报已消费");
        assert_eq!(text.get(), "词", "Enter 不应把换行写进单行文本");
    }

    /// **按键分发不冒泡**——钉住这个事实本身。
    ///
    /// 曾有注释声称单行 Enter「冒泡，留给默认行为」。它描述的是作者以为的架构：
    /// `Tree::dispatch_key` 的全部实现是一次 `call_on_event(focus, ..)`，没有
    /// `ancestor_chain` 循环（对比 `dispatch_files`，那个是真冒泡）。危害不在缺口本身，
    /// 而在下游照那句注释去写「外层容器挂 Widget 接 Enter」——编译通过、逻辑正确、
    /// 永远不触发。本测试锁住真实行为，注释若再退回去会当场变红。
    #[test]
    fn unconsumed_key_does_not_bubble_to_outer_container() {
        use crate::core::{EventCtx, Widget};
        use crate::event::{Event, Key, KeyEvent};
        use std::cell::Cell as StdCell;
        use std::rc::Rc;
        struct KeyProbe(Rc<StdCell<u32>>);
        impl Widget for KeyProbe {
            fn on_event(&mut self, _ctx: &mut EventCtx, ev: &Event) -> bool {
                if let Event::Key(k) = ev {
                    if k.key == Key::Enter {
                        self.0.set(self.0.get() + 1);
                    }
                }
                false
            }
        }
        let seen = Rc::new(StdCell::new(0u32));
        let text = crate::signal::signal(String::new());
        // 外层容器挂探针，内层是**没有** on_submit 的单行输入。
        let ui = Element::stack()
            .fill()
            .widget(KeyProbe(seen.clone()))
            .child(Element::text_input(text, "").height(30));
        let mut tree = Tree::new();
        let root = ui.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 60), &mut crate::text::NullTextEngine);
        let input = tree.focusable_order()[0];

        let res = tree.dispatch_key(
            KeyEvent {
                key: Key::Enter,
                pressed: true,
                shift: false,
                ctrl: false,
                alt: false,
                meta: false,
            },
            Some(input),
        );
        assert!(!res.consumed, "无 on_submit 时单行 Enter 不该报已消费");
        assert_eq!(
            seen.get(),
            0,
            "未消费的按键**不会**传到外层容器——它就地消失。这正是 on_submit 必须存在的理由"
        );
    }

    /// P0-3 回归：单行输入未处理的 ↑↓ 应到达 `on_nav_key`（候选列表游标）。
    ///
    /// 没有它时错在哪：↑↓ 与 Enter 同一个守卫、同一个后果——就地消失。选中态下游能
    /// 自己画，缺的只是按键能到达某处。
    #[test]
    fn nav_keys_reach_on_nav_key_in_single_line() {
        use crate::event::{Key, KeyEvent};
        use std::cell::RefCell;
        use std::rc::Rc;
        let got: Rc<RefCell<Vec<Key>>> = Rc::new(RefCell::new(Vec::new()));
        let g = got.clone();
        let text = crate::signal::signal(String::from("ab"));
        let ui = Element::col().child(Element::text_input(text, "").height(30).on_nav_key(
            move |_, ev| {
                g.borrow_mut().push(ev.key);
                true
            },
        ));
        let mut tree = Tree::new();
        let root = ui.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 60), &mut crate::text::NullTextEngine);
        let input = tree.focusable_order()[0];
        let k = |key| KeyEvent {
            key,
            pressed: true,
            shift: false,
            ctrl: false,
            alt: false,
            meta: false,
        };

        assert!(tree.dispatch_key(k(Key::Down), Some(input)).consumed);
        assert!(tree.dispatch_key(k(Key::Up), Some(input)).consumed);
        assert!(tree.dispatch_key(k(Key::PageDown), Some(input)).consumed);
        assert!(tree.dispatch_key(k(Key::PageUp), Some(input)).consumed);
        assert_eq!(
            *got.borrow(),
            vec![Key::Down, Key::Up, Key::PageDown, Key::PageUp],
            "单行的 ↑↓ 与翻页键都应按序送到 on_nav_key"
        );
    }

    /// 多行输入也转发翻页键——本控件不做翻页（上下移行只按视觉行走）。
    ///
    /// 没有它时错在哪：翻页键若和 ↑↓ 一样被多行守卫挡掉，多行场景下就地消失；而多行
    /// 编辑器里"翻一页"恰恰是最需要交给应用（或将来交给控件自身）的动作。
    #[test]
    fn multiline_still_forwards_page_keys() {
        use crate::event::{Key, KeyEvent};
        use std::cell::RefCell;
        use std::rc::Rc;
        let got: Rc<RefCell<Vec<Key>>> = Rc::new(RefCell::new(Vec::new()));
        let g = got.clone();
        let text = crate::signal::signal(String::from(
            "a
b",
        ));
        let ui = Element::col().child(
            Element::text_input(text, "")
                .multiline()
                .height(80)
                .on_nav_key(move |_, ev| {
                    g.borrow_mut().push(ev.key);
                    true
                }),
        );
        let mut tree = Tree::new();
        let root = ui.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 120), &mut crate::text::NullTextEngine);
        let input = tree.focusable_order()[0];
        let k = |key| KeyEvent {
            key,
            pressed: true,
            shift: false,
            ctrl: false,
            alt: false,
            meta: false,
        };
        tree.dispatch_key(k(Key::PageDown), Some(input));
        tree.dispatch_key(k(Key::Up), Some(input));
        assert_eq!(
            *got.borrow(),
            vec![Key::PageDown],
            "多行应转发翻页键，但不转发 ↑↓（那是移动到相邻视觉行）"
        );
    }

    /// Tab 应先送到焦点控件；控件消费掉它，宿主的焦点导航就不该再发生。
    ///
    /// 没有它时错在哪：Tab 此前是唯一**抢在** `dispatch_key` 之前处理的键，控件根本
    /// 收不到。而「Tab 接受补全 / 切换候选」在查询框里是常规语义——词典、命令面板、
    /// 地址栏都要它。
    #[test]
    fn tab_reaches_control_before_focus_navigation() {
        use crate::event::{Key, KeyEvent};
        use std::cell::RefCell;
        use std::rc::Rc;
        let got: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let g = got.clone();
        let text = crate::signal::signal(String::new());
        let ui = Element::col().child(
            Element::text_input(text, "")
                .height(30)
                // 只吞 Tab，放过 Shift+Tab —— 给用户留键盘退路。
                .on_nav_key(move |_, ev| {
                    if ev.key == Key::Tab && !ev.shift {
                        g.borrow_mut().push(true);
                        return true;
                    }
                    false
                }),
        );
        let mut tree = Tree::new();
        let root = ui.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 60), &mut crate::text::NullTextEngine);
        let input = tree.focusable_order()[0];
        let tab = |shift| KeyEvent {
            key: Key::Tab,
            pressed: true,
            shift,
            ctrl: false,
            alt: false,
            meta: false,
        };

        assert!(
            tree.dispatch_key(tab(false), Some(input)).consumed,
            "控件应能消费 Tab"
        );
        assert_eq!(got.borrow().len(), 1, "Tab 应送到 on_nav_key");
        assert!(
            !tree.dispatch_key(tab(true), Some(input)).consumed,
            "回调放过 Shift+Tab 时不该报已消费——否则用户失去离开该控件的唯一键盘途径"
        );
    }

    /// 多行输入保留 Enter 换行与 ↑↓ 移行——应用回调不该截走编辑器的固有语义。
    ///
    /// 没有这条约束时错在哪：若新分支放在多行守卫之前（或忘了守卫），多行编辑框一按
    /// 回车就跑应用的提交逻辑而不换行，一按上下就不移动光标。两者都是静默的行为倒退。
    #[test]
    fn multiline_keeps_enter_and_arrows_for_editing() {
        use crate::event::{Key, KeyEvent};
        use std::cell::Cell as StdCell;
        use std::rc::Rc;
        let fired = Rc::new(StdCell::new(0u32));
        let (f1, f2) = (fired.clone(), fired.clone());
        let text = crate::signal::signal(String::from("ab"));
        let ui = Element::col().child(
            Element::text_input(text, "")
                .multiline()
                .height(80)
                .on_submit(move |_| f1.set(f1.get() + 1))
                .on_nav_key(move |_, _| {
                    f2.set(f2.get() + 1);
                    true
                }),
        );
        let mut tree = Tree::new();
        let root = ui.build(&mut tree);
        tree.root = Some(root);
        tree.layout_root(Size::new(200, 120), &mut crate::text::NullTextEngine);
        let input = tree.focusable_order()[0];
        let k = |key| KeyEvent {
            key,
            pressed: true,
            shift: false,
            ctrl: false,
            alt: false,
            meta: false,
        };

        tree.dispatch_key(k(Key::Enter), Some(input));
        assert_eq!(text.get(), "ab\n", "多行 Enter 应插入换行");
        tree.dispatch_key(k(Key::Up), Some(input));
        tree.dispatch_key(k(Key::Down), Some(input));
        assert_eq!(
            fired.get(),
            0,
            "多行模式下 Enter/↑↓ 归编辑器，不该触发应用回调"
        );
    }

    // ---- Label 折行溢出裁剪：真实文字引擎 + 真实 layout/paint ----

    use super::text_fit::ink::*;

    /// 钉了尺寸的无图标按钮配长文案：折行后不得画出 bounds。
    ///
    /// 按钮测试一律用描边变体：实心按钮的字是白色，白底上量不出墨，裁没裁都一样绿。
    #[test]
    fn wrapped_button_stays_inside_bounds_explicit_width() {
        assert_wraps_taller(LONG_LATIN, 13.0, 80, 30);
        let el = Element::col().children([
            Element::button(LONG_LATIN)
                .outline()
                .font_size(13.0)
                .width(80)
                .height(30),
            Element::col().height(80).width_match(),
        ]);
        let (pm, b) = paint_first_child(el, 200, 120);
        assert_eq!((b.w, b.h), (80, 30));
        assert_no_ink_outside(&pm, b, "Button 显式宽");
    }

    /// 带图标、单个字形的按钮被钉得比内容还窄：文字区只剩 8px，一个字形都放不下、也
    /// 无处可断，测出来仍是单行，WrapClip 不裁，须由整块裁剪兜住横向。
    ///
    /// 用单个拉丁字形而不是单词或汉字：单词会被引擎应急拆成逐字折行（纵向溢出另有
    /// WrapClip 管），汉字则依赖本机有没有 CJK 字体。按钮宽按实测字高推出，任何字体下
    /// 文字区都恰好 8px。
    #[test]
    fn squeezed_icon_button_short_label_stays_inside_bounds() {
        const GLYPH: &str = "W";
        let ih = engine()
            .measure(GLYPH, &crate::text::TextStyle::new(20.0), None)
            .h;
        let w = ih + ICON_GAP + 8;
        assert_single_line_wider_than(GLYPH, 20.0, 8 + 2);
        let el = Element::col().children([
            Element::button(GLYPH)
                .outline()
                .icon_rgba(2, 2, &[0, 0, 0, 255].repeat(4))
                .font_size(20.0)
                .width(w)
                .height(30),
            Element::col().height(80).width_match(),
        ]);
        let (pm, b) = paint_first_child(el, 200, 120);
        assert_eq!((b.w, b.h), (w, 30));
        assert_no_ink_outside(&pm, b, "挤窄的带图标 Button");
    }

    /// Wrap 宽：按钮按单行量宽，被父宽压窄后折行，同样不得出界。
    #[test]
    fn wrapped_button_stays_inside_bounds_wrap_width() {
        assert_wraps_taller(LONG_LATIN, 13.0, 80, 30);
        let el = Element::col().width_match().children([
            Element::button(LONG_LATIN)
                .outline()
                .font_size(13.0)
                .height(30),
            Element::col().height(80).width_match(),
        ]);
        let (pm, b) = paint_first_child(el, 80, 120);
        assert!(b.w <= 80, "Wrap 宽应受父宽约束：{b:?}");
        assert_no_ink_outside(&pm, b, "Button Wrap 宽");
    }

    /// 带图标的按钮被钉窄：文字矩形须钳到按钮右沿，不得横向画出 bounds。
    #[test]
    fn icon_button_text_stays_inside_bounds() {
        assert_wraps_taller(LONG_LATIN, 13.0, 80, 30);
        let el = Element::col().children([
            Element::button(LONG_LATIN)
                .outline()
                .icon_rgba(2, 2, &[0, 0, 0, 255].repeat(4))
                .font_size(13.0)
                .width(80)
                .height(30),
            Element::col().height(80).width_match(),
        ]);
        let (pm, b) = paint_first_child(el, 200, 120);
        assert_eq!((b.w, b.h), (80, 30));
        assert_no_ink_outside(&pm, b, "带图标 Button");
    }

    /// 显式宽（`width_match`）+ 固定高度：折行溢出须裁在 label 内。
    #[test]
    fn wrapped_label_overflow_is_clipped_explicit_width() {
        assert_wraps_taller(LONG_LATIN, 13.0, 120, 20);
        let el = Element::col().children([
            Element::label(LONG_LATIN)
                .font_size(13.0)
                .height(20)
                .width_match(),
            Element::col().height(80).width_match(),
        ]);
        let (pm, lb) = paint_first_child(el, 120, 100);
        assert_eq!(lb.h, 20);
        assert_no_ink_below(&pm, lb, "显式宽");

        // 裁剪下沿按整行对齐：首行之下、bounds 之内不得露出第二行的字头碎点。
        let mut eng = crate::text::PlatformTextEngine::default();
        eng.set_scale(1.0);
        let line_h = eng
            .measure(LONG_LATIN, &crate::text::TextStyle::new(13.0), None)
            .h;
        assert!(line_h < 20, "前提不成立：单行高 {line_h} 未小于 20");
        assert_eq!(
            ink_rows(&pm, lb.y + line_h, lb.bottom()),
            0,
            "首行（高 {line_h}）以下、label 下沿以上露出了第二行的残片"
        );
    }

    /// 硬换行 + 折行混合、高度放得下若干整行：按整行对齐保留的行数不得因 `\n` 把行高
    /// 估成两倍而少留——放得下的最后一行必须有墨。
    #[test]
    fn wrapped_label_with_hard_break_keeps_every_fitting_line() {
        let text = format!("前缀\n{LONG_TITLE}");
        let mut eng = crate::text::PlatformTextEngine::default();
        eng.set_scale(1.0);
        let ts = crate::text::TextStyle::new(13.0);
        let line_h = eng.measure("前缀", &ts, None).h;
        // 高度放得下 3 整行（外加半行余量），排版却超出它（4 行）。行高取的是 ceil 值，
        // 实际行距略小，故前提只要求"确实溢出"。
        let h = line_h * 3 + line_h / 2;
        let w = wrap_width_exceeding(&text, h);
        let el = Element::col().children([
            Element::label(text).font_size(13.0).height(h).width_match(),
            Element::col().height(200).width_match(),
        ]);
        let (pm, lb) = paint_first_child(el, w, 300);
        assert_eq!(lb.h, h);
        assert_no_ink_below(&pm, lb, "硬换行混合");
        assert!(
            ink_rows(&pm, lb.y + line_h * 2, lb.y + line_h * 3) > 0,
            "第 3 行（放得下）被裁掉了：行高估错"
        );
        assert_eq!(
            ink_rows(&pm, lb.y + line_h * 3, lb.bottom()),
            0,
            "第 3 行以下应按整行对齐裁掉"
        );
    }

    /// 带下 padding：保留行数按 bounds 算。content 只放得下 1 行、连同 padding 放得下
    /// 2 行时须留 2 行——按 content.h 算的话，文案长到溢出 bounds 的那一刻，原本完整
    /// 显示在 padding 里的第二行会突然被藏掉。
    #[test]
    fn wrapped_label_keeps_lines_fitting_in_bottom_padding() {
        let mut eng = crate::text::PlatformTextEngine::default();
        eng.set_scale(1.0);
        let ts = crate::text::TextStyle::new(13.0);
        let line_h = eng.measure("方案", &ts, None).h;
        let pad_b = line_h;
        let h = line_h * 2 + 4;
        let w = wrap_width_exceeding(LONG_TITLE, h);
        let el = Element::col().children([
            Element::label(LONG_TITLE)
                .font_size(13.0)
                .padding_edges(Insets {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: pad_b,
                })
                .height(h)
                .width_match(),
            Element::col().height(80).width_match(),
        ]);
        let (pm, lb) = paint_first_child(el, w, 100);
        assert_eq!(lb.h, h);
        assert_no_ink_below(&pm, lb, "带下 padding");
        assert!(
            ink_rows(&pm, lb.y + line_h, lb.y + line_h * 2) > 0,
            "第 2 行装得进 bounds（padding 内），却被裁掉了"
        );
    }

    /// 绑信号的文案：短 → 长 → 短。溢出判断的缓存键必须含文案，否则换成长文案后
    /// 仍沿用"单行不裁"的旧结论（或换回短文案后仍按旧的多行高度裁）。
    #[test]
    fn wrapped_label_overflow_follows_signal_text() {
        // 没有这条前提，某字体下长文案在 120 宽内不折行时，"下沿以下无墨"会空洞成立。
        assert_wraps_taller(LONG_LATIN, 13.0, 120, 20);
        let caption = signal(String::from("短"));
        let el = Element::col().children([
            Element::label_signal(caption)
                .font_size(13.0)
                .height(20)
                .width_match(),
            Element::col().height(80).width_match(),
        ]);
        let mut eng = crate::text::PlatformTextEngine::default();
        eng.set_scale(1.0);
        let mut tree = Tree::new();
        let root = el.build(&mut tree);
        tree.root = Some(root);
        let mut frame = |tree: &mut Tree| {
            tree.layout_root(Size::new(120, 100), &mut eng);
            let lb = tree.abs_bounds(tree.get(root).unwrap().children[0]);
            let mut pm = tiny_skia::Pixmap::new(120, 100).unwrap();
            pm.fill(tiny_skia::Color::WHITE);
            let mut cv = crate::render::SkiaCanvas::with_text(&mut pm, &mut eng, 1.0);
            tree.paint(&mut cv);
            drop(cv);
            (pm, lb)
        };

        let (pm, lb) = frame(&mut tree);
        let short_ink = ink_rows(&pm, 0, 100);
        assert!(ink_rows(&pm, lb.y, lb.bottom()) > 0, "短文案应画出");

        caption.set(LONG_LATIN.to_string());
        let (pm, lb) = frame(&mut tree);
        assert_no_ink_below(&pm, lb, "换成长文案后");

        // 换回短文案：单行不裁，墨量应与初次一致。
        caption.set(String::from("短"));
        let (pm, _) = frame(&mut tree);
        assert_eq!(ink_rows(&pm, 0, 100), short_ink, "换回短文案后墨量变了");
    }

    /// Wrap 宽（不设宽）+ 固定高度：measure 与 paint 宽度不同源的那一侧也得裁住。
    #[test]
    fn wrapped_label_overflow_is_clipped_wrap_width() {
        assert_wraps_taller(LONG_LATIN, 13.0, 120, 20);
        let el = Element::col().width_match().children([
            Element::label(LONG_LATIN).font_size(13.0).height(20),
            Element::col().height(80).width_match(),
        ]);
        let (pm, lb) = paint_first_child(el, 120, 100);
        assert_eq!(lb.h, 20);
        assert!(lb.w <= 120, "Wrap 宽应受父宽约束：{lb:?}");
        assert_no_ink_below(&pm, lb, "Wrap 宽");
    }

    /// 单行、紧凑高度（行盒高于分配高度）不裁：墨量须与不加裁剪直接画完全一致，
    /// 否则下伸部（g/j/y）会被切掉。
    #[test]
    fn single_line_compact_label_is_not_clipped() {
        const TEXT: &str = "Agjy 中文 gyp";
        let el = Element::col().children([
            Element::label(TEXT)
                .font_size(13.0)
                .height(11)
                .width_match(),
            Element::col().height(80).width_match(),
        ]);
        let (pm, lb) = paint_first_child(el, 200, 100);
        assert_eq!(lb.h, 11);

        // 对照：同一矩形、同一样式，绕开 Label 直接画，不加任何裁剪。
        let mut eng = crate::text::PlatformTextEngine::default();
        eng.set_scale(1.0);
        let mut want = tiny_skia::Pixmap::new(200, 100).unwrap();
        want.fill(tiny_skia::Color::WHITE);
        let style = Style {
            font_size: Some(13.0),
            ..Style::default()
        };
        let fg = style.resolved_fg(&crate::theme::current());
        let mut cv = crate::render::SkiaCanvas::with_text(&mut want, &mut eng, 1.0);
        cv.draw_text(
            TEXT,
            lb,
            fg,
            style.text_align,
            &crate::text::TextStyle::of(&style),
        );
        drop(cv);

        assert!(
            ink_rows(&want, lb.bottom(), 100) > 0,
            "前提不成立：11px 高装不下 13 号字的行盒，下伸部本应画出下沿——\
             否则测不到误裁"
        );
        assert_eq!(
            ink_rows(&pm, 0, 100),
            ink_rows(&want, 0, 100),
            "单行 label 不该被裁：墨量应与不裁时一致"
        );
    }
}
