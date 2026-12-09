//! 容器/导航控件的内部 widget：滚动滚轮、模态遮罩、下划线式标签条。

use std::cell::{Cell, RefCell};

use crate::anim::{Easing, Transition};
use crate::core::{ClickFn, EventCtx, Widget};
use crate::event::{CursorShape, Event, Key, MouseButton, PointerKind};
use crate::geometry::{Color, Point, Rect, Size};
use crate::render::image::VisualState;
use crate::render::{Canvas, Paint};
use crate::signal::Signal;
use crate::spec::Align;
use crate::style::Style;
use crate::text::TextEngine;
use crate::ui::ImageContent;
use crate::ui::TextContent;

/// 标签内图标与文字间距。
const TAB_ICON_GAP: i32 = 8;
/// 每个标签的左右内边距（标签之间不再留 spacing，靠它自然分隔且使 hover 区连续）。
const TAB_PAD_X: i32 = 16;
/// 标签过多、整条放不下时内边距的收缩下限。
const TAB_PAD_MIN: i32 = 8;
/// 滚动模式下右端翻页按钮（‹ ›）各自的宽度。
const TAB_ARROW_W: i32 = 28;
/// 滚轮每格横滚的像素（与滚动容器一致）。
const TAB_WHEEL_PX: i32 = 48;

/// 可嵌入任意控件的垂直滚动条辅助器（非独立 Widget）。
/// 封装绘制样式与拖动状态，由宿主控件在 `paint` / `on_event` 中调用。
///
/// 几何常量取自 `core::scrollbar`（唯一真相源）。**不含**窗口边缘内缩逻辑：现有宿主
/// （多行输入框）恒嵌在有内边距的表单/对话框里，右缘不会贴到窗口缩放边框；若将来有
/// 宿主要贴边铺满，需比照 `core::Tree::scrollbar_edge_inset` 补内缩。
pub struct VScrollbar {
    pub dragging: bool,
    start_y: i32,
    start_scroll: i32,
    /// 拖动开始时快照（on_move 无 canvas，用快照计算 thumb 行程）。
    drag_bar_h: f32,
    drag_content_h: i32,
    drag_view_h: i32,
}

impl Default for VScrollbar {
    fn default() -> Self {
        Self::new()
    }
}

impl VScrollbar {
    /// 轨道视觉宽度的默认值（px）；实际绘制取主题 `scrollbar.width`。
    pub const TRACK_W: f32 = crate::core::scrollbar::TRACK_W;
    /// 上下及右侧边距的默认值（px）；实际绘制取主题 `scrollbar.margin`。
    pub const MARGIN: f32 = crate::core::scrollbar::MARGIN;
    /// 滑块最小高度（px）。
    pub const MIN_THUMB: f32 = crate::core::scrollbar::MIN_THUMB;
    /// 命中区宽度（比视觉宽，容易点到）。
    pub const HIT_W: i32 = crate::core::scrollbar::HIT_W;

    pub fn new() -> Self {
        Self {
            dragging: false,
            start_y: 0,
            start_scroll: 0,
            drag_bar_h: 0.0,
            drag_content_h: 0,
            drag_view_h: 0,
        }
    }

    fn bar_h(bounds: Rect) -> f32 {
        (bounds.h as f32 - 2.0 * crate::core::scrollbar::margin()).max(0.0)
    }

    /// 滑块高度。这里的基准是**轨道高** `bar_h`（已扣掉上下 `MARGIN`），与 core 直接用
    /// 视口高的版本差一个常量留白，故不能直接复用 `core::scrollbar::thumb_h`；
    /// 下界 `MIN_THUMB` 仍取共享常量。
    fn thumb_h(bar_h: f32, content_h: i32, view_h: i32) -> f32 {
        let ratio = (view_h as f32 / content_h as f32).min(1.0);
        (bar_h * ratio).max(Self::MIN_THUMB)
    }

    fn max_scroll(content_h: i32, view_h: i32) -> i32 {
        (content_h - view_h).max(0)
    }

    /// 内容是否超出可见区域（需要显示滚动条）。
    pub fn has_overflow(content_h: i32, view_h: i32) -> bool {
        content_h > view_h
    }

    /// 命中判断：`pos` 是否在滚动条可点击区域内。`bounds` 为宿主控件绝对矩形。
    pub fn hit_test(&self, pos: Point, bounds: Rect, content_h: i32, view_h: i32) -> bool {
        Self::has_overflow(content_h, view_h)
            && pos.x >= bounds.right() - crate::core::scrollbar::hit_w()
            && pos.y >= bounds.y
            && pos.y < bounds.y + bounds.h
    }

    /// 绘制轨道 + 滑块。`view_h` 为去掉 padding 后的可见高度。
    pub fn paint(
        &self,
        canvas: &mut dyn Canvas,
        bounds: Rect,
        scroll_y: i32,
        content_h: i32,
        view_h: i32,
    ) {
        if !Self::has_overflow(content_h, view_h) {
            return;
        }
        let (tw, margin) = (
            crate::core::scrollbar::track_w(),
            crate::core::scrollbar::margin(),
        );
        let bx = bounds.x as f32 + bounds.w as f32 - tw - margin;
        let by = bounds.y as f32;
        let bh = Self::bar_h(bounds);
        let th = Self::thumb_h(bh, content_h, view_h);
        let max = Self::max_scroll(content_h, view_h).max(1) as f32;
        let travel = (bh - th).max(1.0);
        let ty = by + margin + travel * (scroll_y as f32 / max);
        let r = tw / 2.0;
        // 配色取自主题（同 core 的滚动条）：写死黑色半透明会在深色主题下把滑块一起隐没。
        // 轨道默认不画，只露滑块。
        if let Some(track) = crate::core::scrollbar::track() {
            canvas.fill_round_rect(bx, by + margin, tw, bh, r, &Paint::fill(track));
        }
        // 滑块（拖动时加深，给出"抓住了"的反馈）
        let thumb = crate::core::scrollbar::thumb(self.dragging);
        canvas.fill_round_rect(bx, ty, tw, th, r, &Paint::fill(thumb));
    }

    /// 按下处理：命中则开始拖动，返回 `true`。
    pub fn on_down(
        &mut self,
        pos: Point,
        bounds: Rect,
        scroll_y: i32,
        content_h: i32,
        view_h: i32,
        ctx: &mut EventCtx,
    ) -> bool {
        if !self.hit_test(pos, bounds, content_h, view_h) {
            return false;
        }
        self.dragging = true;
        self.start_y = pos.y;
        self.start_scroll = scroll_y;
        self.drag_bar_h = Self::bar_h(bounds);
        self.drag_content_h = content_h;
        self.drag_view_h = view_h;
        ctx.capture();
        true
    }

    /// 移动处理（拖动中）：返回新的 `scroll_y`。
    pub fn on_move(&self, pos: Point) -> Option<i32> {
        if !self.dragging {
            return None;
        }
        let th = Self::thumb_h(self.drag_bar_h, self.drag_content_h, self.drag_view_h);
        let travel = (self.drag_bar_h - th).max(1.0);
        let max = Self::max_scroll(self.drag_content_h, self.drag_view_h);
        let dy = pos.y - self.start_y;
        let delta = (dy as f32 * max as f32 / travel) as i32;
        Some((self.start_scroll + delta).clamp(0, max))
    }

    /// 抬起处理：返回 `true` 表示释放了拖动。
    pub fn on_up(&mut self, ctx: &mut EventCtx) -> bool {
        if self.dragging {
            self.dragging = false;
            ctx.release_capture();
            true
        } else {
            false
        }
    }
}

/// 滚动容器内部 widget：处理滚轮 + 拖动滚动条。
#[derive(Default)]
pub struct ScrollWidget {
    /// 正在拖的滚动条：`Some(Vertical)` 竖条、`Some(Horizontal)` 横条。
    dragging: Option<crate::spec::Axis>,
    /// 按下时指针在拖动方向上的坐标。
    start_pos: i32,
    start_scroll: i32,
    /// 高精度滚轮 / 触控板的亚格零头（见 `WheelCarry`），两个方向各攒各的。
    wheel: crate::event::WheelCarry,
    wheel_x: crate::event::WheelCarry,
}

impl ScrollWidget {
    /// 竖向滚 `delta`（`Wheel` 单位）。不可滚或已到该方向边界时返回 false，冒泡给外层。
    fn wheel_vertical(&mut self, ctx: &mut EventCtx, delta: i32) -> bool {
        let (scroll_y, content_h, view_h) = ctx.scroll_metrics();
        let max_scroll = (content_h - view_h).max(0);
        // 已到边界 → 冒泡给外层滚动容器，实现嵌套滚动。按滚动方向判（像素位移可能因
        // 零头为 0），免得触控板在边界处一点一点地把事件吞掉、外层永远滚不动。
        let down = delta < 0;
        if !ctx.scroll_axis().vertical()
            || max_scroll == 0
            || (!down && scroll_y <= 0)
            || (down && scroll_y >= max_scroll)
        {
            self.wheel.reset();
            return false;
        }
        // delta>0 向上（减小 scroll_y），delta<0 向下（增大 scroll_y）；每格 48px。
        let dy = self.wheel.scroll_px(delta, 48);
        ctx.scroll_by(dy);
        true
    }

    /// 横向滚 `delta`（`HWheel` 单位，正=向左）。规则同 [`Self::wheel_vertical`]。
    fn wheel_horizontal(&mut self, ctx: &mut EventCtx, delta: i32) -> bool {
        let (scroll_x, content_w, view_w) = ctx.scroll_metrics_x();
        let max_scroll = (content_w - view_w).max(0);
        let right = delta < 0;
        if !ctx.scroll_axis().horizontal()
            || max_scroll == 0
            || (!right && scroll_x <= 0)
            || (right && scroll_x >= max_scroll)
        {
            self.wheel_x.reset();
            return false;
        }
        let dx = self.wheel_x.scroll_px(delta, 48);
        ctx.scroll_by_x(dx);
        true
    }
}

impl Widget for ScrollWidget {
    fn on_event(&mut self, ctx: &mut EventCtx, ev: &Event) -> bool {
        let Event::Pointer(p) = ev else { return false };
        match p.kind {
            // Shift+滚轮：横向滚（Windows / Linux 的通行做法；macOS 系统已把它转成横向量）。
            // 本容器不能横滚时 Shift 不起作用，照常竖滚（只竖滚的容器保持原行为）。
            PointerKind::Wheel(delta) if p.mods.shift && ctx.scroll_axis().horizontal() => {
                self.wheel_horizontal(ctx, delta)
            }
            // 竖向滚轮：能竖滚就竖滚；本容器根本竖滚不了（只横滚，或双向但竖向不溢出）时
            // 转成横滚——鼠标没有横向滚轮，否则只能去拖滚动条。与 Qt / GTK / WinUI 一致。
            // 滚到头照常冒泡给外层。
            PointerKind::Wheel(delta) => {
                let (_, content_h, view_h) = ctx.scroll_metrics();
                let can_v = ctx.scroll_axis().vertical() && content_h > view_h;
                if can_v {
                    self.wheel_vertical(ctx, delta)
                } else {
                    self.wheel.reset();
                    self.wheel_horizontal(ctx, delta)
                }
            }
            PointerKind::HWheel(delta) => self.wheel_horizontal(ctx, delta),
            PointerKind::Down => {
                // 命中到这里且在滚动条可抓取区时启动拖动（hit_node 已优先派发）。
                // 区间取自 ctx，与 hit_node 的判定同源——贴窗口边的容器滚动条整体内缩，
                // 这里若还按 `right - HIT_W` 自行推算就会错开一个内缩量。
                // 两条都有时右下角交叠处归横条：竖条止于横条之上，那里没画竖条。
                use crate::spec::Axis;
                let (v_bar, h_bar) = ctx.scroll_bars_shown();
                let (lo, hi) = ctx.scrollbar_hit_zone();
                let (ylo, yhi) = ctx.hscrollbar_hit_zone();
                let grab = if h_bar && p.pos.y >= ylo && p.pos.y < yhi {
                    Some((Axis::Horizontal, p.pos.x, ctx.scroll_metrics_x().0))
                } else if v_bar && p.pos.x >= lo && p.pos.x < hi {
                    Some((Axis::Vertical, p.pos.y, ctx.scroll_metrics().0))
                } else {
                    None
                };
                let Some((axis, pos, scroll)) = grab else {
                    return false;
                };
                self.dragging = Some(axis);
                self.start_pos = pos;
                self.start_scroll = scroll;
                ctx.capture();
                true
            }
            PointerKind::Move if self.dragging.is_some() => {
                let horizontal = self.dragging == Some(crate::spec::Axis::Horizontal);
                let ((_, content, view), pos) = if horizontal {
                    (ctx.scroll_metrics_x(), p.pos.x)
                } else {
                    (ctx.scroll_metrics(), p.pos.y)
                };
                if view > 0 && content > view {
                    let max_scroll = content - view;
                    // 按 thumb 实际行程换算，精确反演绘制映射（与 core paint 同源公式）。
                    let travel = crate::core::scrollbar::travel(view, content);
                    let d = pos - self.start_pos;
                    let delta = (d as f32 * max_scroll as f32 / travel) as i32;
                    let to = (self.start_scroll + delta).clamp(0, max_scroll);
                    if horizontal {
                        ctx.set_scroll_x(to);
                    } else {
                        ctx.set_scroll(to);
                    }
                }
                true
            }
            PointerKind::Up if self.dragging.is_some() => {
                self.dragging = None;
                ctx.release_capture();
                true
            }
            _ => false,
        }
    }
}

/// 对话框可拖动的顶部带高（逻辑 px）：面板顶端起这么高的区域按下即开始拖动。
///
/// 取 52 = `dialog_panel` 的顶内边距（`space_xl` 24）+ 标题行高（由 28px 关闭按钮撑起；
/// 标题限单行，不会更高）。落在带里的按钮、
/// 输入框照常响应点击——拖动挂在**遮罩**上，只有冒泡到最外层的按下才轮得到它，被子
/// 控件消费掉的根本到不了（见 `Tree::dispatch_pointer` 的祖先链冒泡）。这与
/// `Node::window_drag` 的"落在子交互控件上不拖窗"是同一套裁决，无需另写。
const DIALOG_DRAG_BAND_H: i32 = 52;

/// 拖动后至少要留在窗口内的**拖动带**尺寸（逻辑 px）。
///
/// 对话框**不要求**整体留在窗口内：大对话框正是要能拖开去看它盖住的内容，硬钳在窗口
/// 内等于把拖动这件事作废。只堵一种情况——拖动带整条出界，那时既抓不回来也拖不动，
/// 只能 ESC 关掉重开。
const DIALOG_DRAG_KEEP_W: i32 = 96;
const DIALOG_DRAG_KEEP_H: i32 = 32;

/// 模态遮罩 widget：吞掉所有指针事件，阻止穿透到下层（命中链先于其下内容），
/// 并承载对话框面板的拖动（见 [`DIALOG_DRAG_BAND_H`]）。
pub struct ModalScrim {
    /// 本遮罩的显示信号。持有它是为了让 `build` 能把遮罩登记进 `Tree::modals`，
    /// 供 ESC / 窗口关闭优先关掉最顶层对话框；拖动侧还靠它识别"这次是重新弹出"。
    show: Signal<bool>,
    /// 上一帧的显示态。`false → true` 的翻转即"重新弹出"，届时位移归零——
    /// 拖动只对当次生效。
    ///
    /// 必须自己记：对话框节点是**常驻树**的（显隐由 `vis_cond` 控制，节点不销毁），
    /// 位移写在 `Node::offset` 上不会因隐藏而清掉。`Widget::reset_interaction` 虽然
    /// 也在显隐翻转时被调用，但签名里没有 `EventCtx`、够不着树，改不了别人的 offset。
    was_shown: bool,
    /// 拖动中的状态：`(按下时的指针绝对位置, 按下时面板的 offset)`。
    ///
    /// 记按下时的基准而非逐帧累加增量：累加会把每帧的钳制结果当成下一帧的起点，指针
    /// 越界回来后面板跟不上，表现为"贴边后手感黏住"。
    drag: Option<(Point, Point)>,
}

impl ModalScrim {
    pub fn new(show: Signal<bool>) -> Self {
        Self {
            show,
            was_shown: false,
            drag: None,
        }
    }

    /// 被拖动的面板节点：遮罩恒只有一个子（由 `Element::dialog` 保证），即对话框面板
    /// （带关闭按钮时是包着面板与 × 的那层，两者一起走）。
    fn panel(ctx: &mut EventCtx) -> Option<crate::core::NodeId> {
        let id = ctx.id();
        ctx.tree_mut().get(id)?.children.first().copied()
    }

    /// 读面板当前的绘制偏移。
    fn panel_offset(ctx: &mut EventCtx, panel: crate::core::NodeId) -> Point {
        ctx.tree_mut()
            .get(panel)
            .map(|n| n.offset)
            .unwrap_or(Point::new(0, 0))
    }

    /// 按下：落在面板顶部拖动带内才起拖。
    fn begin_drag(&mut self, ctx: &mut EventCtx, pos: Point) {
        let Some(panel) = Self::panel(ctx) else {
            return;
        };
        let r = ctx.tree_mut().abs_bounds(panel);
        let band_h = DIALOG_DRAG_BAND_H.min(r.h);
        let in_band = pos.x >= r.x && pos.x < r.x + r.w && pos.y >= r.y && pos.y < r.y + band_h;
        if !in_band {
            return;
        }
        self.drag = Some((pos, Self::panel_offset(ctx, panel)));
        ctx.capture();
    }

    /// 拖动中：写 `Node::offset`（视觉位移，布局不变），故居中排布原样保留、
    /// 任何一次 relayout 都不会把位置冲掉。
    fn update_drag(&mut self, ctx: &mut EventCtx, pos: Point) {
        let Some((start, base)) = self.drag else {
            return;
        };
        let Some(panel) = Self::panel(ctx) else {
            return;
        };
        let want = Point::new(base.x + pos.x - start.x, base.y + pos.y - start.y);
        let off = Self::clamp_offset(ctx, panel, want);
        if ctx.set_node_offset(panel, off) {
            // 面板整体挪位，旧位置也要擦干净——脏区不止自身矩形，只能整窗重绘。
            ctx.mark_dirty_all();
        }
    }

    /// 抬起：结束拖动。位移留在节点上，直到下次重新弹出才归零（见 `was_shown`）。
    fn end_drag(&mut self, ctx: &mut EventCtx) {
        if self.drag.take().is_some() {
            ctx.release_capture();
        }
    }

    /// 把想要的位移收进"拖动带至少还留一角在窗口内"的范围。
    fn clamp_offset(ctx: &mut EventCtx, panel: crate::core::NodeId, want: Point) -> Point {
        // 遮罩铺满整窗，自身矩形即窗口客户区。
        let win = ctx.bounds();
        let cur = ctx.tree_mut().abs_bounds(panel);
        let cur_off = Self::panel_offset(ctx, panel);
        // abs_bounds 已含 offset，先减回去得到**布局位**——钳制的基准是它，
        // 拿含 offset 的位置去算会把上一次的位移重复计入。
        let base_x = cur.x - cur_off.x;
        let base_y = cur.y - cur_off.y;
        let keep_w = DIALOG_DRAG_KEEP_W.min(cur.w);
        let keep_h = DIALOG_DRAG_KEEP_H.min(cur.h);
        // 横向：面板左右任一端都要与窗口至少交出 keep_w。
        let min_x = win.x + keep_w - cur.w - base_x;
        let max_x = win.x + win.w - keep_w - base_x;
        // 纵向：向上不越过窗口顶（越过拖动带就没了），向下至少留 keep_h。
        let min_y = win.y - base_y;
        let max_y = win.y + win.h - keep_h - base_y;
        // 窗口比对话框还小时上下界可能倒挂，clamp 会 panic，故先摆正。
        Point::new(
            want.x.clamp(min_x.min(max_x), min_x.max(max_x)),
            want.y.clamp(min_y.min(max_y), min_y.max(max_y)),
        )
    }
}

impl Widget for ModalScrim {
    fn on_event(&mut self, ctx: &mut EventCtx, ev: &Event) -> bool {
        // 仅吞指针事件；键盘仍可冒泡（如 Escape 关闭由宿主处理）。
        let Event::Pointer(p) = ev else {
            return false;
        };
        match p.kind {
            PointerKind::Down => self.begin_drag(ctx, p.pos),
            PointerKind::Move => self.update_drag(ctx, p.pos),
            PointerKind::Up => self.end_drag(ctx),
            _ => {}
        }
        true
    }

    fn on_update(&mut self, ctx: &mut EventCtx) {
        let shown = self.show.get();
        if shown && !self.was_shown {
            // 每次重新弹出都回到居中：拖动只对当次生效。
            if let Some(panel) = Self::panel(ctx) {
                ctx.set_node_offset(panel, Point::new(0, 0));
            }
            self.drag = None;
        }
        self.was_shown = shown;
    }

    fn is_modal(&self) -> bool {
        // 键盘侧的模态：Tab 焦点环圈在遮罩子树内，不走到被盖住的控件上。
        // 指针侧靠上面的 on_event 吞事件，两者合起来才是完整的模态。
        true
    }

    fn scrim_passthrough(&self) -> bool {
        // 仅对窗口拖动区判定透明：无边框窗口弹出对话框后，自绘标题栏仍可拖窗
        // （遮罩照常吞事件、照常屏蔽标题栏窗口按钮）。见 `Widget::scrim_passthrough`。
        true
    }

    fn modal_signal(&self) -> Option<Signal<bool>> {
        Some(self.show)
    }
}

/// 可点击容器三态。
#[derive(PartialEq, Eq, Clone, Copy)]
enum ClickState {
    Normal,
    Hover,
    Press,
}

/// hover/press 叠层不透明度（叠层取主题文字色，明暗主题均自适应）。与全库同一套档位。
const CLICK_HOVER_A: f32 = crate::theme::HOVER_ALPHA;
const CLICK_PRESS_A: f32 = crate::theme::PRESS_ALPHA;

/// 通用可点击容器 widget：为任意容器（卡片 / 列表项 / 自定义行）补上 hover/press
/// 视觉反馈 + 点击/键盘激活 + 手型光标。反馈用**主题自适应的半透明叠层**（绘制在节点
/// 背景之上、子内容之下），故明暗主题均成立、无需配置基色。
/// 由 `Element::clickable()` 接入；点击回调经 `Element::on_click` 注入。
pub struct Clickable {
    state: ClickState,
    on_click: Option<ClickFn>,
    /// 叠层不透明度补间（normal=0 / hover / press）；首帧靠 `primed` 落定。
    overlay: Cell<Transition<f32>>,
    primed: Cell<bool>,
}

impl Default for Clickable {
    fn default() -> Self {
        Self::new()
    }
}

impl Clickable {
    pub fn new() -> Self {
        Self {
            state: ClickState::Normal,
            on_click: None,
            overlay: Cell::new(Transition::new(0.0)),
            primed: Cell::new(false),
        }
    }
}

impl Widget for Clickable {
    fn paint(
        &self,
        bounds: Rect,
        _content: Rect,
        _focused: bool,
        enabled: bool,
        canvas: &mut dyn Canvas,
        style: &Style,
    ) {
        // 禁用：不显示 hover 反馈（核心层已拦事件，状态恒 Normal）。
        let th = crate::theme::current();
        let target = if !enabled {
            0.0
        } else {
            match self.state {
                ClickState::Normal => 0.0,
                ClickState::Hover => CLICK_HOVER_A,
                ClickState::Press => CLICK_PRESS_A,
            }
        };
        let mut ov = self.overlay.get();
        if !self.primed.get() {
            ov = Transition::new(target);
            self.primed.set(true);
        } else if ov.target() != target {
            ov.retarget(target, th.anim.fast(), Easing::EaseOut);
        }
        let a = ov.animate();
        self.overlay.set(ov);
        if a > 0.001 {
            canvas.fill_round_rect(
                bounds.x as f32,
                bounds.y as f32,
                bounds.w as f32,
                bounds.h as f32,
                style.corner_radius,
                &Paint::fill(th.palette.text.scale_alpha(a)),
            );
        }
    }
    fn on_event(&mut self, ctx: &mut EventCtx, ev: &Event) -> bool {
        match ev {
            Event::Pointer(p) => match p.kind {
                PointerKind::Enter => {
                    if self.state == ClickState::Normal {
                        self.state = ClickState::Hover;
                        ctx.mark_dirty();
                    }
                    true
                }
                PointerKind::Leave => {
                    if self.state != ClickState::Press {
                        self.state = ClickState::Normal;
                        ctx.mark_dirty();
                    }
                    true
                }
                PointerKind::Down => {
                    // 右键弹上下文菜单，浮层会吞掉配对的抬起。
                    if p.button != MouseButton::Left {
                        return false;
                    }
                    self.state = ClickState::Press;
                    ctx.capture();
                    ctx.request_focus();
                    ctx.mark_dirty();
                    true
                }
                PointerKind::Up => {
                    let was_press = self.state == ClickState::Press;
                    let inside = ctx.bounds().contains(p.pos);
                    self.state = if inside {
                        ClickState::Hover
                    } else {
                        ClickState::Normal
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
        true
    }
    fn take_click(&mut self, f: ClickFn) {
        self.on_click = Some(f);
    }
    fn cursor(&self) -> CursorShape {
        CursorShape::Hand
    }
    fn reset_interaction(&mut self) {
        self.state = ClickState::Normal;
        self.primed.set(false); // 下次显示瞬时落定到静止叠层，不回放旧的 hover/press
    }
}

/// 图标按钮内容：字形（draw_text）或图片（ImageContent）。
enum IconKind {
    Glyph(TextContent),
    Image(ImageContent),
}

/// 图标按钮内边距（px）。默认方形边长取主题 `metrics.control_h`，与按钮同高；
/// Element 可用 `.size()` 覆盖。
const ICON_BTN_PAD: i32 = 6;

/// 纯图标按钮：无文字、方形、hover/press 半透明圆底 + 点击/键盘激活 + 手型光标。
/// 用于 ⓘ 信息、▲▼ 调序、× 关闭等工具图标。字形随 `.fg()` 取色（默认主题文字色）；
/// 图片随状态调制。由 `Element::icon_button()/icon_button_content()` 接入。
pub struct IconButton {
    kind: IconKind,
    state: ClickState,
    on_click: Option<ClickFn>,
    overlay: Cell<Transition<f32>>,
    primed: Cell<bool>,
}

impl IconButton {
    pub fn glyph(g: impl Into<TextContent>) -> Self {
        Self::with(IconKind::Glyph(g.into()))
    }
    pub fn image(content: ImageContent) -> Self {
        Self::with(IconKind::Image(content))
    }
    fn with(kind: IconKind) -> Self {
        Self {
            kind,
            state: ClickState::Normal,
            on_click: None,
            overlay: Cell::new(Transition::new(0.0)),
            primed: Cell::new(false),
        }
    }
    fn visual_state(&self, enabled: bool) -> VisualState {
        if !enabled {
            return VisualState::Disabled;
        }
        match self.state {
            ClickState::Normal => VisualState::Normal,
            ClickState::Hover => VisualState::Hover,
            ClickState::Press => VisualState::Pressed,
        }
    }
}

impl Widget for IconButton {
    fn frame_corner(&self, _bounds: Rect) -> Option<f32> {
        let th = crate::theme::current();
        Some(th.button.corner(&th.metrics))
    }
    fn measure(&self, _avail: Size, style: &Style, text: &mut dyn TextEngine) -> Size {
        match &self.kind {
            IconKind::Glyph(g) => {
                let t = text.measure(
                    g.resolve().as_ref(),
                    &crate::text::TextStyle::of(style),
                    None,
                );
                let min = crate::theme::current().metrics.control_h;
                let side = t.w.max(t.h).max(style.font_size() as i32) + 2 * ICON_BTN_PAD;
                Size::new(side.max(min), side.max(min))
            }
            IconKind::Image(_) => {
                let min = crate::theme::current().metrics.control_h;
                Size::new(min, min)
            }
        }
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
        let th = crate::theme::current();
        // hover/press 圆底（主题文字色低 alpha，自适应明暗）。
        let target = if !enabled {
            0.0
        } else {
            match self.state {
                ClickState::Normal => 0.0,
                ClickState::Hover => CLICK_HOVER_A,
                ClickState::Press => CLICK_PRESS_A,
            }
        };
        let mut ov = self.overlay.get();
        if !self.primed.get() {
            ov = Transition::new(target);
            self.primed.set(true);
        } else if ov.target() != target {
            ov.retarget(target, th.anim.fast(), Easing::EaseOut);
        }
        let a = ov.animate();
        self.overlay.set(ov);
        if a > 0.001 {
            // 与按钮同一个圆角（含 `ButtonTheme.corner` 覆盖），并排时外形一致。
            let r = if style.corner_radius > 0.0 {
                style.corner_radius
            } else {
                th.button.corner(&th.metrics)
            };
            canvas.fill_round_rect(
                bounds.x as f32,
                bounds.y as f32,
                bounds.w as f32,
                bounds.h as f32,
                r,
                &Paint::fill(th.palette.text.scale_alpha(a)),
            );
        }
        match &self.kind {
            IconKind::Glyph(g) => {
                let color = if enabled {
                    style.resolved_fg(&th)
                } else {
                    th.palette.text_disabled
                };
                canvas.draw_text(
                    g.resolve().as_ref(),
                    bounds,
                    color,
                    Align::Center,
                    &crate::text::TextStyle::of(style),
                );
            }
            IconKind::Image(content) => {
                let side = (bounds.w.min(bounds.h) - 2 * ICON_BTN_PAD).max(1);
                let ix = bounds.x + (bounds.w - side) / 2;
                let iy = bounds.y + (bounds.h - side) / 2;
                content.paint_into(
                    Rect::new(ix, iy, side, side),
                    canvas,
                    style,
                    self.visual_state(enabled),
                );
            }
        }
    }
    fn on_event(&mut self, ctx: &mut EventCtx, ev: &Event) -> bool {
        match ev {
            Event::Pointer(p) => match p.kind {
                PointerKind::Enter => {
                    if self.state == ClickState::Normal {
                        self.state = ClickState::Hover;
                        ctx.mark_dirty();
                    }
                    true
                }
                PointerKind::Leave => {
                    if self.state != ClickState::Press {
                        self.state = ClickState::Normal;
                        ctx.mark_dirty();
                    }
                    true
                }
                PointerKind::Down => {
                    self.state = ClickState::Press;
                    ctx.capture();
                    ctx.request_focus();
                    ctx.mark_dirty();
                    true
                }
                PointerKind::Up => {
                    let was_press = self.state == ClickState::Press;
                    let inside = ctx.bounds().contains(p.pos);
                    self.state = if inside {
                        ClickState::Hover
                    } else {
                        ClickState::Normal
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
        true
    }
    fn take_click(&mut self, f: ClickFn) {
        self.on_click = Some(f);
    }
    fn cursor(&self) -> CursorShape {
        CursorShape::Hand
    }
    fn reset_interaction(&mut self) {
        self.state = ClickState::Normal;
        self.primed.set(false);
    }
}

/// 标签条中的一项：标题 + 可选前置图标 + 是否可选。
pub struct TabItem {
    /// 标题。存 [`TextContent`]，标签条每次 measure/paint/tooltip 时现取——传
    /// [`t!`](crate::t) 进来换语言即跟随。
    pub label: TextContent,
    pub icon: Option<ImageContent>,
    /// 可选与否，`None` = 恒可选。`false` 时文字走 `text_disabled`、悬停不亮、
    /// 点击与键盘都跳过它。
    ///
    /// **禁用不是隐藏**：一个「本次没内容」的标签留在原位、置灰，位置就是稳定的，
    /// 用户「总是点第三个」这条肌肉记忆才成立；把它摘掉则每次结果一变，后面所有
    /// 标签就整体左移一格，看着像换了一条标签条。
    ///
    /// **收信号而非布尔**（与 [`TrayMenuItem::enabled`](crate::platform::TrayMenuItem::enabled)
    /// 一致）：禁用与否往往随数据变，而标签条本身不变。收布尔就意味着「哪一项能点」
    /// 一改就得重建整条——重建会丢掉悬停态、并让选中滑块从头落定而不是滑过去。
    pub enabled: Option<Signal<bool>>,
}

impl TabItem {
    pub fn new(label: impl Into<TextContent>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            enabled: None,
        }
    }

    /// 绑定可用态：`flag` 为 false 时该项灰显且不可选（每帧现读）。
    /// 永久禁用可传 `signal(false)`。
    pub fn enabled(mut self, flag: Signal<bool>) -> Self {
        self.enabled = Some(flag);
        self
    }

    /// 此刻是否可选。未绑信号即恒可选。
    pub fn is_enabled(&self) -> bool {
        self.enabled.is_none_or(|f| f.get())
    }
    /// 前置图标（图片内容）。
    pub fn icon_content(mut self, icon: ImageContent) -> Self {
        self.icon = Some(icon);
        self
    }

    /// 改名为 [`TabItem::icon_content`]。
    #[deprecated(
        since = "0.12.0",
        note = "改名为 `icon_content`：`with_` 在 Rust 生态里表示「带某配置构造」而非链式设属性；用 `_content` 后缀与 `Element::icon_content` 对齐，区别于收字形串的 `MenuItem::icon`"
    )]
    pub fn with_icon(self, icon: ImageContent) -> Self {
        self.icon_content(icon)
    }
}

/// 标签条视觉风格。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TabStyle {
    /// 下划线式（默认，简洁）：底部贯穿基线 + 选中项整格宽的滑动下划线。
    #[default]
    Underline,
    /// 胶囊式：选中项为 accent 实底圆角胶囊、白字，胶囊在标签间滑动；无基线。
    Pill,
}

/// 标签条放不下时的处理方式。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TabOverflow {
    /// 横向滚动（默认）：先收内边距，仍放不下时右端出现「上一个 / 下一个」按钮，
    /// 滚轮（竖向或横向）也能滚；选中项变化时自动滚进视野。标签文字始终完整。
    #[default]
    Scroll,
    /// 收起文字：内边距收到下限仍放不下、且每项都有图标时，从右往左把未选中项收成
    /// 只剩图标（悬停看全文）。没有图标的标签条不收，维持溢出。
    Collapse,
}

/// 滚动模式下右端的两个翻页按钮。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TabArrow {
    Prev,
    Next,
}

/// 一帧的横向排布：视口宽（标签可见区）、内容总宽、是否出现翻页按钮。
/// 坐标都相对条左缘。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct TabGeom {
    view_w: i32,
    content_w: i32,
    arrows: bool,
}

impl TabGeom {
    fn max_scroll(&self) -> i32 {
        (self.content_w - self.view_w).max(0)
    }
}

/// 标签条：**整条**是一个自绘控件，而非每个标签一个节点。
///
/// 之所以合并成一个控件：滑动指示条需要跨标签的布局信息（从哪滑到哪），独立子节点
/// 各自只知道自己的矩形，拿不到邻居的位置；另外整条只占一个焦点节点、内部用
/// Left/Right 在标签间移动，正是 WAI-ARIA tablist 的 roving tabindex 惯例。
///
/// 自己负责：测量所有标签、横向排布、绘制基线/悬停淡底/图标文字/滑动指示条，
/// 以及按 x 分段做命中测试。
pub struct TabBar {
    items: Vec<TabItem>,
    /// 视觉风格（下划线 / 胶囊）。
    style: TabStyle,
    /// 共享选中索引（与 `Element::tabs` 的内容面板 `visible_when` 同源）。
    group: Signal<usize>,
    hover: Option<usize>,
    /// 选中滑块（下划线条 / 胶囊）左端与宽度的补间：切换时同一块从旧标签滑到新标签，
    /// 宽度贴合新标签整格。两种风格共用这一套补间，只是最终绘制形态不同。
    ind_x: Cell<Transition<f32>>,
    ind_w: Cell<Transition<f32>>,
    /// 每项文字色补间（未选/hover/选中 三态淡变）。
    text_anim: Vec<Cell<Transition<Color>>>,
    /// 首帧落定标志：初次绘制时补间瞬时到位，不回放。
    primed: Cell<bool>,
    /// 每项布局 `(相对条左缘的 x, 宽)`；`on_event` 命中测试读取。
    ///
    /// 存**相对**偏移而非绝对 x，是为了让 `measure` 也能写这份缓存——布局依赖文字
    /// 测量，而 measure 拿不到最终 bounds，只有相对量对它才是可计算的。measure 先于
    /// paint 跑，于是首次 paint 之前到达的指针事件也有布局可查，不会被整条吞掉。
    ///
    /// 取舍：measure 只能按自然内边距（`TAB_PAD_X`）摊，而 paint 会在整条放不下时
    /// 收缩内边距（见 [`Self::shrink_pad`]）、或改为滚动并让出按钮区（[`TabOverflow::Scroll`]）。
    /// 因此**溢出场景**下首帧前的命中可能有偏移，paint 一跑就以真实布局覆盖、自校正。
    /// 不溢出时二者完全一致。
    layout: RefCell<Vec<(i32, i32)>>,
    /// 上一帧哪些项收起了文字（见 [`Self::collapse`]）：收起的标签悬停时用 tooltip 补全文。
    collapsed: RefCell<Vec<bool>>,
    /// 放不下时的处理方式。
    overflow: TabOverflow,
    /// 上一帧的排布（`on_event` 据此分辨按钮区与标签区）。
    geom: Cell<TabGeom>,
    /// 滚动目标（内容左缘被卷过去的像素）；绘制时钳到合法范围。
    scroll_to: Cell<i32>,
    /// 滚动位置补间：按钮翻页与选中项自动进视野时滑过去，滚轮则即时到位。
    scroll_anim: Cell<Transition<f32>>,
    /// 上一帧的选中项。选中**变了**才把它滚进视野——每帧都拽的话，用户用滚轮滚开
    /// 去看别的标签，下一帧又被拽回来。
    seen_sel: Cell<Option<usize>>,
    /// 悬停在哪个翻页按钮上。
    arrow_hover: Option<TabArrow>,
    /// 滚轮亚格零头（触控板连续量）。
    wheel: crate::event::WheelCarry,
}

/// 单个标签的度量：`(内容宽, 整宽, 文字高)`。内容宽即指示条宽度。
type TabMetrics = (i32, i32, i32);

impl TabBar {
    pub fn new(items: Vec<TabItem>, group: Signal<usize>) -> Self {
        let n = items.len();
        Self {
            items,
            style: TabStyle::default(),
            group,
            hover: None,
            ind_x: Cell::new(Transition::new(0.0).movement()),
            ind_w: Cell::new(Transition::new(0.0).movement()),
            text_anim: (0..n)
                .map(|_| Cell::new(Transition::new(Color::rgba(0, 0, 0, 0))))
                .collect(),
            primed: Cell::new(false),
            layout: RefCell::new(Vec::new()),
            collapsed: RefCell::new(Vec::new()),
            overflow: TabOverflow::default(),
            geom: Cell::new(TabGeom::default()),
            scroll_to: Cell::new(0),
            scroll_anim: Cell::new(Transition::new(0.0).movement()),
            seen_sel: Cell::new(None),
            arrow_hover: None,
            wheel: crate::event::WheelCarry::default(),
        }
    }

    /// 放不下时的处理方式（默认 [`TabOverflow::Scroll`]）。
    pub fn overflow(mut self, mode: TabOverflow) -> Self {
        self.overflow = mode;
        self
    }

    /// 就地改放不下时的处理方式（`Element::tab_overflow` 用）。
    pub(crate) fn set_overflow(&mut self, mode: TabOverflow) {
        self.overflow = mode;
    }

    /// 滚动模式的排布：最小内边距下放得下就照旧压内边距、不出按钮；放不下才出按钮，
    /// 此时按自然内边距排（反正要滚，没必要再挤），视口让出右端两个按钮的宽度。
    /// 返回 `(内边距, 排布)`。
    fn scroll_geom(m: &[TabMetrics], avail_w: i32) -> (i32, TabGeom) {
        let min_total: i32 = m.iter().map(|(c, _, _)| c + TAB_PAD_MIN * 2).sum();
        if m.is_empty() || min_total <= avail_w {
            let pad = Self::shrink_pad(m, avail_w);
            let content_w = m.iter().map(|(c, _, _)| c + pad * 2).sum();
            let geom = TabGeom {
                view_w: avail_w,
                content_w,
                arrows: false,
            };
            return (pad, geom);
        }
        let content_w = m.iter().map(|(c, _, _)| c + TAB_PAD_X * 2).sum();
        let geom = TabGeom {
            view_w: (avail_w - TAB_ARROW_W * 2).max(0),
            content_w,
            arrows: true,
        };
        (TAB_PAD_X, geom)
    }

    /// 让 `(x, w)` 这一项完整进入视口所需的滚动量：已在视口内就不动；比视口还宽时对齐左缘。
    fn into_view(scroll: i32, (x, w): (i32, i32), view_w: i32) -> i32 {
        if x < scroll || w > view_w {
            x
        } else if x + w > scroll + view_w {
            x + w - view_w
        } else {
            scroll
        }
    }

    /// 「上一个」：把左侧第一个（部分或全部）被卷走的标签露出来，左缘对齐视口左缘。
    fn prev_stop(xs: &[(i32, i32)], scroll: i32) -> i32 {
        xs.iter()
            .rev()
            .map(|(x, _)| *x)
            .find(|&x| x < scroll)
            .unwrap_or(0)
    }

    /// 「下一个」：把右侧第一个没完整露出来的标签露出来，右缘对齐视口右缘。
    fn next_stop(xs: &[(i32, i32)], scroll: i32, geom: TabGeom) -> i32 {
        xs.iter()
            .map(|(x, w)| x + w)
            .find(|&right| right > scroll + geom.view_w)
            .map_or(geom.max_scroll(), |right| right - geom.view_w)
            .min(geom.max_scroll())
    }

    /// 当前（补间中的）滚动偏移。收起模式恒为 0。
    fn scroll_offset(&self) -> i32 {
        if self.geom.get().arrows {
            self.scroll_anim.get().value().round() as i32
        } else {
            0
        }
    }

    /// 条内相对 x 落在哪个翻页按钮上。
    fn arrow_at(&self, rel_x: i32) -> Option<TabArrow> {
        let g = self.geom.get();
        if !g.arrows || rel_x < g.view_w {
            return None;
        }
        Some(if rel_x < g.view_w + TAB_ARROW_W {
            TabArrow::Prev
        } else {
            TabArrow::Next
        })
    }

    /// 条内相对 x 落在哪个标签上：计入滚动偏移，按钮区与视口外不算。
    fn tab_at(&self, rel_x: i32) -> Option<usize> {
        let g = self.geom.get();
        if g.arrows && rel_x >= g.view_w {
            return None;
        }
        self.index_at(rel_x + self.scroll_offset())
    }

    /// 翻页按钮此刻能不能按（滚到头的那一侧置灰）。
    fn arrow_enabled(&self, arrow: TabArrow) -> bool {
        let g = self.geom.get();
        let s = self.scroll_to.get().clamp(0, g.max_scroll());
        match arrow {
            TabArrow::Prev => s > 0,
            TabArrow::Next => s < g.max_scroll(),
        }
    }

    /// 按翻页按钮：滑到上一个 / 下一个标签。
    fn page(&mut self, arrow: TabArrow) -> bool {
        let g = self.geom.get();
        let cur = self.scroll_to.get().clamp(0, g.max_scroll());
        let to = {
            let xs = self.layout.borrow();
            match arrow {
                TabArrow::Prev => Self::prev_stop(&xs, cur),
                TabArrow::Next => Self::next_stop(&xs, cur, g),
            }
        };
        self.scroll_to.set(to);
        to != cur
    }

    /// 滚轮横滚（竖向滚轮也转成横向：标签条只会横着滚）。滚到头返回 false，让外层接着滚。
    fn wheel_scroll(&mut self, delta: i32) -> bool {
        let g = self.geom.get();
        if !g.arrows {
            return false;
        }
        let cur = self.scroll_to.get().clamp(0, g.max_scroll());
        let px = self.wheel.scroll_px(delta, TAB_WHEEL_PX);
        let to = (cur + px).clamp(0, g.max_scroll());
        if to == cur {
            if px != 0 {
                self.wheel.reset();
                return false;
            }
            // 零头还没攒够一像素：吃掉，不冒泡（否则外层会被这一点点带着滚）。
            return true;
        }
        self.scroll_to.set(to);
        // 滚轮即时到位：每格都补间的话，连续滚动会一直追着目标跑、显得发黏。
        let mut a = self.scroll_anim.get();
        a.settle(to as f32);
        self.scroll_anim.set(a);
        true
    }

    /// 设定视觉风格（默认 [`TabStyle::Underline`]）。
    pub fn style(mut self, style: TabStyle) -> Self {
        self.style = style;
        self
    }

    /// 改名为 [`TabBar::style`]。
    #[deprecated(
        since = "0.12.0",
        note = "改名为 `style`：`with_` 在 Rust 生态里表示「带某配置构造」（Vec::with_capacity）而非链式设属性"
    )]
    pub fn with_style(self, style: TabStyle) -> Self {
        self.style(style)
    }

    /// 逐项度量。文字**恒按选中字重**测量：选中态会把字重提到 600，若按各自当前
    /// 字重测，选中项一变宽整条就跟着重排、标签左右抖动。故宽度只取最宽的那档。
    fn metrics(
        &self,
        style: &Style,
        mut measure: impl FnMut(&str, &crate::text::TextStyle) -> Size,
    ) -> Vec<TabMetrics> {
        let weight = crate::theme::current().tab.selected_weight();
        let ts = crate::text::TextStyle::of(style).with_weight(weight);
        self.items
            .iter()
            .map(|it| {
                let t = measure(&it.label.resolve(), &ts);
                let content = if it.icon.is_some() {
                    t.h + TAB_ICON_GAP + t.w
                } else {
                    t.w
                };
                (content, content + TAB_PAD_X * 2, t.h)
            })
            .collect()
    }

    /// 按给定内边距把逐项度量摊成布局：每项 `(相对条左缘的 x, 宽)`，项间无间隙。
    fn lay_out(m: &[TabMetrics], pad: i32) -> Vec<(i32, i32)> {
        let mut out = Vec::with_capacity(m.len());
        let mut x = 0;
        for (content_w, _, _) in m {
            let w = content_w + pad * 2;
            out.push((x, w));
            x += w;
        }
        out
    }

    /// 实际使用的左右内边距：整条放不下 `avail_w` 时按需收缩到 `TAB_PAD_MIN`，
    /// 优先保证末项完整可见——被切掉一半的标签比略紧的间距难看得多。
    fn shrink_pad(m: &[TabMetrics], avail_w: i32) -> i32 {
        let natural: i32 = m.iter().map(|(_, iw, _)| *iw).sum();
        if m.is_empty() || natural <= avail_w {
            return TAB_PAD_X;
        }
        let sides = m.len() as i32 * 2;
        let per_side = (natural - avail_w + sides - 1) / sides;
        (TAB_PAD_X - per_side).max(TAB_PAD_MIN)
    }

    /// 收起文字：内边距收到下限仍放不下、且**每项都有图标**时，从最右一项起逐个把未选中
    /// 项收成只剩图标（悬停经 tooltip 看全文），收到放得下为止；选中项始终保留文字。
    /// 返回每项是否收起。
    ///
    /// 比继续挤压或截断末项好：图标本来就是为识别准备的，被切掉一半的标签既看不清
    /// 也点不准。从右往左收，是因为左侧通常是最常用的几项。没有图标的标签条收起后
    /// 就无从辨认，故不收，维持原先的溢出行为。
    fn collapse(m: &mut [TabMetrics], all_icons: bool, sel: usize, avail_w: i32) -> Vec<bool> {
        let mut out = vec![false; m.len()];
        if !all_icons {
            return out;
        }
        let min_total =
            |m: &[TabMetrics]| -> i32 { m.iter().map(|(c, _, _)| c + TAB_PAD_MIN * 2).sum() };
        for i in (0..m.len()).rev() {
            if min_total(m) <= avail_w {
                break;
            }
            if i == sel {
                continue;
            }
            // 图标边长即文字行高（见 `metrics`）
            m[i].0 = m[i].2;
            m[i].1 = m[i].2 + TAB_PAD_X * 2;
            out[i] = true;
        }
        out
    }

    /// 有效选中索引（钳到项数内，容忍外部信号越界）。
    fn selected(&self) -> usize {
        self.group.get().min(self.items.len().saturating_sub(1))
    }

    /// 按**相对条左缘**的 x 命中某标签（绝对坐标须先减去 `bounds.x`）。
    /// 落在哪一项上。**禁用项返回 `None`**——悬停高亮与点击选中都走这一个入口，
    /// 在这里挡住，两条路径就不会各判一次然后漏掉其中一条。
    fn index_at(&self, rel_x: i32) -> Option<usize> {
        let i = self
            .layout
            .borrow()
            .iter()
            .position(|(ix, iw)| (*ix..*ix + *iw).contains(&rel_x))?;
        self.items.get(i).filter(|it| it.is_enabled()).map(|_| i)
    }

    /// 切到第 `i` 项。切页改变 `visible_when` 绑定的内容面板显隐（非局部 + 布局
    /// 变化）→ 重排整窗。
    fn select(&mut self, i: usize, ctx: &mut EventCtx) {
        // 禁用项不可选。`index_at` 已经挡过鼠标那条路，这里管的是键盘那条——两条
        // 路径最终都收在这一句上，日后再添第三条入口也不会绕开它。
        if !self.items.get(i).is_some_and(|it| it.is_enabled()) {
            return;
        }
        if i < self.items.len() && self.group.get() != i {
            self.group.set(i);
            ctx.mark_layout_dirty();
        }
    }

    /// 键盘导航的目标项：Left/Right 循环、Home/End 跳首尾、Enter/Space 保持当前。
    ///
    /// **禁用项要跳过而不是停在上面**：Left/Right 一路找下一个可选项（最多绕一圈），
    /// Home/End 从两端往里找第一个可选的。否则按一下方向键「没反应」，用户分不清是
    /// 键坏了还是标签坏了。全都禁用时返回 `None`，什么也不做。
    fn key_target(&self, key: Key, cur: usize, n: usize) -> Option<usize> {
        let step = |dir: isize| {
            (1..=n as isize)
                .map(|k| ((cur as isize + dir * k).rem_euclid(n as isize)) as usize)
                .find(|&i| self.items[i].is_enabled())
        };
        match key {
            Key::Left => step(-1),
            Key::Right => step(1),
            Key::Home => (0..n).find(|&i| self.items[i].is_enabled()),
            Key::End => (0..n).rev().find(|&i| self.items[i].is_enabled()),
            Key::Enter | Key::Space => Some(cur).filter(|&i| self.items[i].is_enabled()),
            _ => None,
        }
    }
}

impl Widget for TabBar {
    fn measure(&self, _avail: Size, style: &Style, text: &mut dyn TextEngine) -> Size {
        let m = self.metrics(style, |s, ts| text.measure(s, ts, None));
        // 顺手按自然内边距写一份布局缓存，使首次 paint 之前到达的指针事件也能命中
        // （见 `layout` 字段文档）。paint 会用真实内边距覆盖它。
        let xs = Self::lay_out(&m, TAB_PAD_X);
        let w = xs.last().map_or(0, |(x, iw)| x + iw);
        self.layout.replace(xs);
        Size::new(w, crate::theme::current().tab.height())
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
        let th = crate::theme::current();
        let (pal, tab) = (&th.palette, &th.tab);
        let first = !self.primed.get();
        self.primed.set(true);
        let pill = self.style == TabStyle::Pill;

        // 布局：标签依次左排，间距 0（靠各自 padding 分隔，命中/居中都按整格算）。
        // 这里用真实可用宽算内边距，比 measure 那份更准，覆盖回缓存。
        let mut m = self.metrics(style, |s, ts| canvas.measure_text(s, ts));
        let (collapsed, pad, geom) = match self.overflow {
            TabOverflow::Collapse => {
                let all_icons = self.items.iter().all(|it| it.icon.is_some());
                let collapsed = Self::collapse(&mut m, all_icons, self.selected(), bounds.w);
                let geom = TabGeom {
                    view_w: bounds.w,
                    content_w: bounds.w,
                    arrows: false,
                };
                (collapsed, Self::shrink_pad(&m, bounds.w), geom)
            }
            TabOverflow::Scroll => {
                let (pad, geom) = Self::scroll_geom(&m, bounds.w);
                (vec![false; m.len()], pad, geom)
            }
        };
        self.collapsed.replace(collapsed.clone());
        self.geom.set(geom);
        let xs = Self::lay_out(&m, pad);
        self.layout.replace(xs.clone());

        // 滚动：目标钳到合法范围；选中项变了（含首帧、按钮刚出现）就把它滚进视野。
        let off = if geom.arrows {
            let max = geom.max_scroll();
            let sel = self.selected();
            // 按钮刚出现（首帧，或窗口由宽变窄）：没有可延续的滚动位置，直接落位不补间。
            let appeared = first || self.seen_sel.get().is_none();
            let mut to = self.scroll_to.get().clamp(0, max);
            // 只因视口变宽被钳回来的位移（拖窗口缩放时每帧都在变）也直接落位，不拖尾。
            let mut animate = !appeared && to == self.scroll_to.get();
            if self.seen_sel.get() != Some(sel) {
                if let Some(&r) = xs.get(sel) {
                    to = Self::into_view(to, r, geom.view_w).clamp(0, max);
                    animate = !appeared;
                }
            }
            self.scroll_to.set(to);
            self.seen_sel.set(Some(sel));
            let mut a = self.scroll_anim.get();
            if a.target() != to as f32 {
                if animate {
                    a.retarget(to as f32, th.anim.normal(), Easing::EaseOut);
                } else {
                    a.settle(to as f32);
                }
            }
            let v = a.animate();
            self.scroll_anim.set(a);
            v.round() as i32
        } else {
            // 放得下：滚动状态全部归零，下次按钮出现时按「刚出现」处理。
            self.scroll_to.set(0);
            self.seen_sel.set(None);
            let mut a = self.scroll_anim.get();
            a.settle(0.0);
            self.scroll_anim.set(a);
            0
        };
        // 标签的绘制原点：条左缘减去滚动偏移。
        let ox = bounds.x - off;

        // 基线：仅下划线风格有，横贯整条宽度的 1px 底线，下划线压其上。胶囊风格无基线。
        if !pill {
            canvas.fill_rect(
                bounds.x as f32,
                (bounds.y + bounds.h - 1) as f32,
                bounds.w as f32,
                1.0,
                &Paint::fill(tab.baseline(pal)),
            );
        }

        let sel = self.selected();
        // 文字纵向居中区：下划线风格留出底部指示条带（-3），胶囊风格用满整条高。
        let th_box = if pill { bounds.h } else { bounds.h - 3 };

        // 滚动时标签只画在视口里，右端留给翻页按钮。
        if geom.arrows {
            canvas.save();
            canvas.clip_rect(Rect::new(bounds.x, bounds.y, geom.view_w, bounds.h));
        }

        // 选中滑块补间（两风格共用）：目标 = 选中项**整格** (x, w)，切换时同一块从旧
        // 标签滑到新标签、宽度贴合新格。补间量存相对坐标，绘制时才加 bounds.x——否则整条
        // 被移动（窗口缩放等）会让滑块平白滑一段。首帧瞬时落定，不回放。
        let (px, pw) = if self.items.is_empty() {
            (0.0, 0.0)
        } else {
            let (sel_x, sel_w) = xs[sel];
            let (tx, tw) = (sel_x as f32, sel_w as f32);
            let (mut ax, mut aw) = (self.ind_x.get(), self.ind_w.get());
            if first {
                ax.settle(tx);
                aw.settle(tw);
            } else {
                if ax.target() != tx {
                    ax.retarget(tx, th.anim.normal(), Easing::EaseOut);
                }
                if aw.target() != tw {
                    aw.retarget(tw, th.anim.normal(), Easing::EaseOut);
                }
            }
            let out = (ax.animate(), aw.animate());
            self.ind_x.set(ax);
            self.ind_w.set(aw);
            out
        };

        // 胶囊风格：选中滑块是 accent 实底圆角胶囊，须在文字**之前**画（白字压其上）。
        // 上下、左右各内缩，使胶囊不贴边、相邻格间留空隙。禁用态不画。
        if pill && enabled && !self.items.is_empty() {
            let (inset_x, inset_y) = (3.0_f32, 5.0_f32);
            let cap_h = (bounds.h as f32 - inset_y * 2.0).max(0.0);
            canvas.fill_round_rect(
                ox as f32 + px + inset_x,
                bounds.y as f32 + inset_y,
                (pw - inset_x * 2.0).max(0.0),
                cap_h,
                cap_h / 2.0,
                &Paint::fill(tab.accent(pal)),
            );
        }

        for (i, ((content_w, _, text_h), (ix, iw))) in m.iter().zip(xs.iter()).enumerate() {
            // 缓存里存的是相对偏移，绘制需换回绝对 x。
            let (content_w, text_h, iw) = (*content_w, *text_h, *iw);
            let ix = ox + *ix;

            // 文字色：禁用 > 选中 > 悬停 > 普通，三态补间；首帧落定。
            // 选中色随风格：下划线用 accent 本色，胶囊用 on_accent（压在实底胶囊上要反色）。
            //
            // 整条禁用与**单项**禁用在这里合流：两者对这一项的效果完全一样，故只取
            // 一个布尔往下走，不必在每处判断里写两遍。
            let enabled = enabled && self.items[i].is_enabled();
            let sel_color = if pill {
                pal.on_accent
            } else {
                tab.accent_text(pal)
            };
            let target_color = if !enabled {
                pal.text_disabled
            } else if i == sel {
                sel_color
            } else if self.hover == Some(i) {
                tab.hover(pal)
            } else {
                tab.inactive(pal)
            };
            let mut ca = self.text_anim[i].get();
            if first {
                ca = Transition::new(target_color);
            } else if ca.target() != target_color {
                ca.retarget(target_color, th.anim.fast(), Easing::EaseOut);
            }
            let color = ca.animate();
            self.text_anim[i].set(ca);

            let vstate = if !enabled {
                VisualState::Disabled
            } else if i == sel {
                VisualState::Selected
            } else if self.hover == Some(i) {
                VisualState::Hover
            } else {
                VisualState::Normal
            };
            // 选中项加粗。measure 恒按 600 测，故这里变粗不会改变布局。
            let ts = if i == sel {
                crate::text::TextStyle::of(style).with_weight(tab.selected_weight())
            } else {
                crate::text::TextStyle::of(style)
            };
            let cx = ix + ((iw - content_w) / 2).max(0);
            if let Some(icon) = &self.items[i].icon {
                let iy = bounds.y + ((th_box - text_h) / 2).max(0);
                let istyle = Style {
                    corner_radius: 0.0,
                    ..style.clone()
                };
                icon.paint_into(Rect::new(cx, iy, text_h, text_h), canvas, &istyle, vstate);
                if collapsed[i] {
                    continue;
                }
                let tx = cx + text_h + TAB_ICON_GAP;
                canvas.draw_text(
                    &self.items[i].label.resolve(),
                    Rect::new(tx, bounds.y, ix + iw - tx, th_box),
                    color,
                    Align::Start,
                    &ts,
                );
            } else {
                canvas.draw_text(
                    &self.items[i].label.resolve(),
                    Rect::new(ix, bounds.y, iw, th_box),
                    color,
                    Align::Center,
                    &ts,
                );
            }
        }

        // 下划线：选中项**整格宽**的实条，无圆角，压在基线上。文字之后画（在底部不与文字重叠）。
        if !pill && enabled && !self.items.is_empty() {
            let ih = tab.indicator_h();
            canvas.fill_rect(
                ox as f32 + px,
                (bounds.y + bounds.h) as f32 - ih,
                pw,
                ih,
                &Paint::fill(tab.accent_text(pal)),
            );
        }

        if geom.arrows {
            canvas.restore();
            let cy = (bounds.y + th_box / 2) as f32;
            for (k, arrow) in [TabArrow::Prev, TabArrow::Next].into_iter().enumerate() {
                let cx = (bounds.x + geom.view_w + TAB_ARROW_W * k as i32 + TAB_ARROW_W / 2) as f32;
                let color = if !enabled || !self.arrow_enabled(arrow) {
                    pal.text_disabled
                } else if self.arrow_hover == Some(arrow) {
                    tab.hover(pal)
                } else {
                    tab.inactive(pal)
                };
                // 折线而非两段独立线：拐点处端面盖不住夹角外侧，高 DPI 下会裂开。
                let dx = match arrow {
                    TabArrow::Prev => 2.5,
                    TabArrow::Next => -2.5,
                };
                canvas.draw_polyline(
                    &[(cx + dx, cy - 5.0), (cx - dx, cy), (cx + dx, cy + 5.0)],
                    1.6,
                    &Paint::fill(color),
                );
            }
        }
    }

    fn on_event(&mut self, ctx: &mut EventCtx, ev: &Event) -> bool {
        match ev {
            Event::Pointer(p) => match p.kind {
                PointerKind::Enter | PointerKind::Move => {
                    let inside = ctx.bounds().contains(p.pos);
                    let rel = p.pos.x - ctx.bounds().x;
                    let h = if inside { self.tab_at(rel) } else { None };
                    let a = if inside { self.arrow_at(rel) } else { None };
                    if h != self.hover || a != self.arrow_hover {
                        self.hover = h;
                        self.arrow_hover = a;
                        ctx.mark_dirty();
                    }
                    true
                }
                PointerKind::Leave => {
                    if self.hover.is_some() || self.arrow_hover.is_some() {
                        self.hover = None;
                        self.arrow_hover = None;
                        ctx.mark_dirty();
                    }
                    true
                }
                PointerKind::Wheel(delta) | PointerKind::HWheel(delta) => {
                    let moved = self.wheel_scroll(delta);
                    if moved {
                        // 内容在指针下移走了：按新偏移重判悬停的标签。
                        let rel = p.pos.x - ctx.bounds().x;
                        self.hover = self.tab_at(rel);
                        ctx.mark_dirty();
                    }
                    moved
                }
                PointerKind::Down => {
                    ctx.request_focus();
                    true
                }
                PointerKind::Up => {
                    if ctx.bounds().contains(p.pos) {
                        let rel = p.pos.x - ctx.bounds().x;
                        if let Some(a) = self.arrow_at(rel) {
                            if self.page(a) {
                                ctx.mark_dirty();
                            }
                        } else if let Some(i) = self.tab_at(rel) {
                            self.select(i, ctx);
                        }
                    }
                    true
                }
            },
            // `!k.ctrl` 同按钮：带修饰键的 Enter 留给应用做「提交」，标签条的激活键是
            // 裸 Enter / 空格，切换键是 ←→/Home/End。
            Event::Key(k) if k.pressed && !k.ctrl && !self.items.is_empty() => {
                let n = self.items.len();
                match self.key_target(k.key, self.selected(), n) {
                    Some(i) => {
                        self.select(i, ctx);
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        }
    }

    fn focusable(&self) -> bool {
        true
    }

    fn cursor(&self) -> CursorShape {
        CursorShape::Hand
    }

    fn reset_interaction(&mut self) {
        self.hover = None;
        self.arrow_hover = None;
        self.primed.set(false); // 下次显示瞬时落定，不回放旧 hover / 旧指示条位置
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn tooltip(&self) -> Option<String> {
        let i = self.hover?;
        let collapsed = self.collapsed.borrow().get(i).copied().unwrap_or(false);
        self.items
            .get(i)
            .filter(|_| collapsed)
            .map(|it| it.label.resolve().into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::image::{Fit, Image};
    use crate::signal::signal;
    use crate::text::NullTextEngine;

    /// 字重敏感的测量引擎：宽度按 weight/400 放大。NullTextEngine 忽略字重，
    /// 用它测不出「measure 是否钉死在选中字重」——这正是本组测试要盯的点。
    struct WeightyEngine;
    impl crate::text::TextEngine for WeightyEngine {
        fn measure(
            &mut self,
            text: &str,
            ts: &crate::text::TextStyle,
            _max_width: Option<f32>,
        ) -> Size {
            let base = text.chars().count() as f32 * ts.size * 0.6;
            Size::new(
                (base * ts.weight as f32 / 400.0).ceil() as i32,
                ts.size.ceil() as i32,
            )
        }
        fn draw(
            &mut self,
            _pixmap: &mut tiny_skia::Pixmap,
            _text: &str,
            _rect: Rect,
            _color: Color,
            _align: Align,
            _ts: &crate::text::TextStyle,
            _clip: Option<Rect>,
        ) {
        }
    }

    fn bar(labels: &[&str], g: Signal<usize>) -> TabBar {
        TabBar::new(labels.iter().map(|s| TabItem::new(*s)).collect(), g)
    }

    #[test]
    fn tab_measure_ignores_selection_and_pins_to_selected_weight() {
        let style = Style::default();
        let mut te = WeightyEngine;
        // 同一组标签，选中项不同，测量必须一致——否则切页会引起整条抖动重排。
        let w_sel0 = bar(&["列表", "关于"], signal(0))
            .measure(Size::ZERO, &style, &mut te)
            .w;
        let w_sel1 = bar(&["列表", "关于"], signal(1))
            .measure(Size::ZERO, &style, &mut te)
            .w;
        assert_eq!(w_sel0, w_sel1, "measure 不应随选中项变化");

        // 且是按选中字重（600）测的，不是按 Style 的常规字重。
        let weight = crate::theme::current().tab.selected_weight();
        let expect: i32 = ["列表", "关于"]
            .iter()
            .map(|s| {
                te.measure(
                    s,
                    &crate::text::TextStyle::of(&style).with_weight(weight),
                    None,
                )
                .w + TAB_PAD_X * 2
            })
            .sum();
        assert_eq!(w_sel0, expect, "measure 应恒按选中字重 {weight} 测量");
    }

    #[test]
    fn tab_icon_widens_measure() {
        let g = signal(0);
        let style = Style::default();
        let mut te = NullTextEngine;
        let w0 = bar(&["Home"], g).measure(Size::ZERO, &style, &mut te).w;
        let red = Image::from_rgba(4, 4, &[255u8, 0, 0, 255].repeat(4 * 4)).unwrap();
        let iconed = TabBar::new(
            vec![TabItem::new("Home").icon_content(ImageContent::new(Some(red)).fit(Fit::Fill))],
            g,
        );
        let w1 = iconed.measure(Size::ZERO, &style, &mut te).w;
        assert!(w1 > w0, "带图标标签应更宽：w0={w0}, w1={w1}");
    }

    #[test]
    fn tab_hit_test_maps_x_to_index() {
        let b = bar(&["A", "B", "C"], signal(0));
        // 布局缓存存的是相对条左缘的偏移：宽 60/80/40 依次排开。
        b.layout.replace(vec![(0, 60), (60, 80), (140, 40)]);
        assert_eq!(b.index_at(-1), None, "条左侧不命中");
        assert_eq!(b.index_at(0), Some(0), "首项左边界属首项");
        assert_eq!(b.index_at(59), Some(0));
        assert_eq!(b.index_at(60), Some(1), "边界归右侧项，分段无重叠无空隙");
        assert_eq!(b.index_at(139), Some(1));
        assert_eq!(b.index_at(179), Some(2));
        assert_eq!(b.index_at(180), None, "条右侧不命中");
    }

    /// 回归护栏：`measure` 必须也写布局缓存。此前只有 `paint` 写，导致首次绘制之前
    /// 到达的指针事件恒命中 None，整条的点击与 hover 被静默吞掉。
    #[test]
    fn tab_hit_test_works_before_any_paint() {
        let style = Style::default();
        let mut te = NullTextEngine;
        let b = bar(&["列表", "关于"], signal(0));
        assert_eq!(b.index_at(5), None, "measure 之前尚无布局，命中为空");

        let total = b.measure(Size::ZERO, &style, &mut te).w;
        // 未经任何 paint，命中即应可用：首项左缘、末项右缘内、以及条外。
        assert_eq!(b.index_at(0), Some(0), "measure 后首项即可命中");
        assert_eq!(b.index_at(total - 1), Some(1), "末项右缘内应命中末项");
        assert_eq!(b.index_at(total), None, "整条右侧之外不命中");

        // 两项应分别落在各自区段，且分界点唯一。
        let first_w = b.layout.borrow()[1].0;
        assert_eq!(b.index_at(first_w - 1), Some(0));
        assert_eq!(b.index_at(first_w), Some(1));
    }

    #[test]
    fn tab_shrinks_padding_only_when_bar_overflows() {
        let style = Style::default();
        let mut te = NullTextEngine;
        let b = bar(&["设置", "控件", "表格", "图片", "历史", "关于"], signal(0));
        let natural = b.measure(Size::ZERO, &style, &mut te).w;
        let m = b.metrics(&style, |s, ts| te.measure(s, ts, None));

        assert_eq!(
            TabBar::shrink_pad(&m, natural),
            TAB_PAD_X,
            "放得下时用自然内边距"
        );
        let squeezed = TabBar::shrink_pad(&m, natural - 60);
        assert!(
            (TAB_PAD_MIN..TAB_PAD_X).contains(&squeezed),
            "放不下时收缩且不越过下限，实得 {squeezed}"
        );
        let laid = TabBar::lay_out(&m, squeezed);
        let total = laid.last().map_or(0, |(x, w)| x + w);
        assert!(total <= natural - 60, "收缩后应放得进可用宽，实得 {total}");
    }

    #[test]
    fn tab_collapses_from_the_right_only_as_far_as_needed() {
        let style = Style::default();
        let mut te = NullTextEngine;
        let b = bar(&["设置", "控件", "表格", "图片", "历史", "关于"], signal(0));
        b.measure(Size::ZERO, &style, &mut te);
        let m = b.metrics(&style, |s, ts| te.measure(s, ts, None));
        let min_total: i32 = m.iter().map(|(c, _, _)| c + TAB_PAD_MIN * 2).sum();
        let saved = m[5].0 - m[5].2;

        let mut fits = m.clone();
        assert_eq!(
            TabBar::collapse(&mut fits, true, 2, min_total),
            vec![false; 6],
            "压内边距放得下就不收"
        );
        assert_eq!(fits, m);

        let mut no_icons = m.clone();
        assert!(
            !TabBar::collapse(&mut no_icons, false, 2, 10).contains(&true),
            "无图标不收"
        );

        let mut one = m.clone();
        let got = TabBar::collapse(&mut one, true, 2, min_total - saved);
        assert_eq!(
            got,
            [false, false, false, false, false, true],
            "差一项的宽度只收最右一项"
        );
        assert_eq!(one[5].0, m[5].2, "收起项只剩图标宽（= 行高）");

        let mut all = m.clone();
        let got = TabBar::collapse(&mut all, true, 5, 10);
        assert_eq!(
            got,
            [true, true, true, true, true, false],
            "选中项始终保留文字"
        );
    }

    #[test]
    fn collapsed_tab_tooltip_shows_hovered_label() {
        let mut b = bar(&["概览", "权限"], signal(0));
        b.hover = Some(1);
        assert_eq!(b.tooltip(), None, "未收起时文字都在，不给 tooltip");
        b.collapsed.replace(vec![false, true]);
        assert_eq!(b.tooltip().as_deref(), Some("权限"));
        b.hover = Some(0);
        assert_eq!(b.tooltip(), None, "没收起的项文字仍在");
    }

    /// 逐项度量的简写：(内容宽, 整宽, 行高)，整宽按自然内边距。
    fn mets(contents: &[i32]) -> Vec<TabMetrics> {
        contents
            .iter()
            .map(|c| (*c, c + TAB_PAD_X * 2, 16))
            .collect()
    }

    #[test]
    fn scroll_geom_adds_arrows_only_when_min_padding_cannot_fit() {
        let m = mets(&[40, 40, 40]);
        let natural: i32 = m.iter().map(|(_, w, _)| w).sum();
        let min_total: i32 = m.iter().map(|(c, _, _)| c + TAB_PAD_MIN * 2).sum();

        let (pad, g) = TabBar::scroll_geom(&m, natural);
        assert_eq!((pad, g.arrows, g.view_w), (TAB_PAD_X, false, natural));

        let (pad, g) = TabBar::scroll_geom(&m, min_total);
        assert!(!g.arrows, "压内边距放得下就不出按钮");
        assert!((TAB_PAD_MIN..TAB_PAD_X).contains(&pad), "实得内边距 {pad}");

        let (pad, g) = TabBar::scroll_geom(&m, min_total - 1);
        assert!(g.arrows, "最小内边距也放不下才出按钮");
        assert_eq!(pad, TAB_PAD_X, "反正要滚，按自然内边距排");
        assert_eq!(
            g.view_w,
            min_total - 1 - TAB_ARROW_W * 2,
            "视口让出两个按钮"
        );
        assert_eq!(g.content_w, natural);
        assert_eq!(g.max_scroll(), natural - g.view_w);
    }

    #[test]
    fn into_view_moves_only_as_far_as_needed() {
        assert_eq!(TabBar::into_view(50, (60, 20), 100), 50, "已在视口内不动");
        assert_eq!(TabBar::into_view(50, (30, 20), 100), 30, "在左侧：左缘对齐");
        assert_eq!(
            TabBar::into_view(50, (140, 30), 100),
            70,
            "在右侧：右缘对齐"
        );
        assert_eq!(
            TabBar::into_view(0, (40, 150), 100),
            40,
            "比视口宽：对齐左缘"
        );
    }

    #[test]
    fn page_buttons_step_one_tab_at_a_time() {
        let xs = [(0, 50), (50, 50), (100, 50), (150, 50)];
        let g = TabGeom {
            view_w: 80,
            content_w: 200,
            arrows: true,
        };
        // 视口 [0,80)：第 2 项（50..100）没露全，「下一个」把它的右缘对齐视口右缘。
        assert_eq!(TabBar::next_stop(&xs, 0, g), 20);
        assert_eq!(TabBar::next_stop(&xs, 20, g), 70);
        assert_eq!(TabBar::next_stop(&xs, 70, g), 120);
        assert_eq!(TabBar::next_stop(&xs, 120, g), 120, "到头不再动");
        // 「上一个」把左侧第一个被卷走的标签左缘对齐视口左缘。
        assert_eq!(TabBar::prev_stop(&xs, 120), 100);
        assert_eq!(TabBar::prev_stop(&xs, 100), 50);
        assert_eq!(TabBar::prev_stop(&xs, 30), 0);
        assert_eq!(TabBar::prev_stop(&xs, 0), 0, "到头不再动");
    }

    /// 造一条已排布好、需要滚动的标签条：4 项各宽 50，视口 80。
    fn scrolled_bar() -> TabBar {
        let b = bar(&["A", "B", "C", "D"], signal(0));
        b.layout
            .replace(vec![(0, 50), (50, 50), (100, 50), (150, 50)]);
        b.geom.set(TabGeom {
            view_w: 80,
            content_w: 200,
            arrows: true,
        });
        b
    }

    #[test]
    fn wheel_scrolls_and_bubbles_at_the_ends() {
        let mut b = scrolled_bar();
        assert!(!b.wheel_scroll(120), "已在最左，向上滚冒泡给外层");
        assert!(b.wheel_scroll(-120), "向下滚 = 往右滚");
        assert_eq!(b.scroll_to.get(), TAB_WHEEL_PX);
        assert_eq!(b.scroll_offset(), TAB_WHEEL_PX, "滚轮即时到位，不补间");
        assert!(b.wheel_scroll(-240));
        assert_eq!(b.scroll_to.get(), 120, "钳到最大滚动量");
        assert!(!b.wheel_scroll(-120), "到最右再滚冒泡");

        let mut fits = bar(&["A"], signal(0));
        assert!(!fits.wheel_scroll(-120), "不需要滚动时不吃滚轮");
    }

    #[test]
    fn hit_test_accounts_for_scroll_and_arrow_area() {
        let mut b = scrolled_bar();
        assert_eq!(b.tab_at(10), Some(0));
        assert_eq!(b.arrow_at(10), None);
        assert_eq!(b.arrow_at(80), Some(TabArrow::Prev));
        assert_eq!(b.arrow_at(80 + TAB_ARROW_W), Some(TabArrow::Next));
        assert_eq!(b.tab_at(85), None, "按钮区不命中标签");
        assert!(!b.arrow_enabled(TabArrow::Prev));
        assert!(b.arrow_enabled(TabArrow::Next));

        b.wheel_scroll(-120);
        assert_eq!(b.tab_at(10), Some(1), "滚过 48 后视口左缘下是第 2 项");
        assert!(b.arrow_enabled(TabArrow::Prev));
    }

    /// 造一条标签条，`off` 里的下标为禁用项。
    fn bar_with_disabled(labels: &[&str], off: &[usize], g: Signal<usize>) -> TabBar {
        TabBar::new(
            labels
                .iter()
                .enumerate()
                .map(|(i, s)| TabItem::new(*s).enabled(signal(!off.contains(&i))))
                .collect(),
            g,
        )
    }

    #[test]
    fn tab_arrow_keys_cycle_selection() {
        let b = bar(&["A", "B", "C"], signal(0));
        let n = 3;
        assert_eq!(b.key_target(Key::Right, 0, n), Some(1));
        assert_eq!(b.key_target(Key::Right, 2, n), Some(0), "末项右移回首项");
        assert_eq!(b.key_target(Key::Left, 0, n), Some(2), "首项左移到末项");
        assert_eq!(b.key_target(Key::Left, 2, n), Some(1));
        assert_eq!(b.key_target(Key::Home, 2, n), Some(0));
        assert_eq!(b.key_target(Key::End, 0, n), Some(2));
        assert_eq!(b.key_target(Key::Enter, 1, n), Some(1));
        assert_eq!(b.key_target(Key::Up, 1, n), None, "上下键不归标签条处理");
    }

    /// 方向键**跳过**禁用项，而不是停在上面。
    ///
    /// 停在上面时按键看着「没反应」，用户分不清是键坏了还是标签坏了。
    #[test]
    fn tab_arrow_keys_skip_disabled() {
        let b = bar_with_disabled(&["A", "B", "C", "D"], &[1, 2], signal(0));
        let n = 4;
        assert_eq!(
            b.key_target(Key::Right, 0, n),
            Some(3),
            "跨过中间两个禁用项"
        );
        assert_eq!(b.key_target(Key::Left, 3, n), Some(0));
        assert_eq!(b.key_target(Key::Home, 3, n), Some(0));
        assert_eq!(b.key_target(Key::End, 0, n), Some(3), "末项禁用则再往里找");
    }

    /// 首尾也禁用时，Home/End 要落到里面第一个可选项上。
    #[test]
    fn tab_home_end_land_on_enabled() {
        let b = bar_with_disabled(&["A", "B", "C", "D"], &[0, 3], signal(1));
        assert_eq!(b.key_target(Key::Home, 1, 4), Some(1));
        assert_eq!(b.key_target(Key::End, 1, 4), Some(2));
    }

    /// 全部禁用：什么也不做，而不是死循环或恐慌。
    #[test]
    fn tab_all_disabled_goes_nowhere() {
        let b = bar_with_disabled(&["A", "B"], &[0, 1], signal(0));
        assert_eq!(b.key_target(Key::Right, 0, 2), None);
        assert_eq!(b.key_target(Key::Home, 0, 2), None);
        assert_eq!(b.key_target(Key::Enter, 0, 2), None);
    }

    /// 禁用项不参与命中测试——悬停与点击共用 `index_at`，在那里挡住即两条路都挡住。
    #[test]
    fn tab_disabled_item_is_not_hit() {
        let b = bar_with_disabled(&["A", "B"], &[1], signal(0));
        // 直接摆一份布局，免得依赖真实文字测量。
        b.layout.replace(vec![(0, 50), (50, 50)]);
        assert_eq!(b.index_at(10), Some(0));
        assert_eq!(b.index_at(60), None, "落在禁用项上不该命中");
        assert_eq!(b.index_at(999), None, "落在条外仍是 None");
    }

    /// `TabItem` 默认可选——不写 `.enabled(..)` 的既有调用方行为不变。
    #[test]
    fn tab_item_enabled_by_default() {
        assert!(TabItem::new("A").is_enabled());
        assert!(!TabItem::new("A").enabled(signal(false)).is_enabled());
    }

    /// 绑了信号之后，改信号即改可用态——不必重建标签条。这正是收信号而非布尔的理由。
    #[test]
    fn tab_enabled_follows_signal() {
        let flag = signal(true);
        let it = TabItem::new("A").enabled(flag);
        assert!(it.is_enabled());
        flag.set(false);
        assert!(!it.is_enabled());
    }

    #[test]
    fn tab_selected_index_clamps_to_item_count() {
        let b = bar(&["A", "B"], signal(9));
        assert_eq!(b.selected(), 1, "越界信号应钳到末项");
    }
}
