//! 滚轮缓动配方：不改框架，给内建滚动容器的鼠标滚轮加上平滑过渡。
//!
//! 可整份拷进自己的项目，用法是把滚动容器的**内容**包一层：
//!
//! ```ignore
//! Element::scroll().child(SmoothWheel::wrap(content))
//! ```
//!
//! 原理：滚轮事件从指针下最深的节点往外冒泡，包在滚动容器**内侧**的控件先于内建逻辑
//! 收到它。这里只接管整格的竖向滚轮，其余（触控板、横滚、滚到头、拖滚动条、触摸）一律
//! 不碰，交还给内建逻辑。讲解与边界见 `docs/API_GUIDE.md` §6.4。
//!
//! 控件一般不该访问节点树；这里要读写外层滚动容器的偏移，是有意的例外。

use windui::anim::{self, Spring, Transition};
use windui::core::{EventCtx, NodeId, Widget};
use windui::event::{Event, PointerKind};
use windui::spec::Axis;
use windui::ui::Element;

/// 滚轮一格滚多少逻辑像素（与内建一致）。
const NOTCH_PX: f32 = 48.0;

/// `stick_to_bottom` / `on_scroll_edge` 把距底不超过这么多像素都算「在底部」（框架内部常量）。
const BOTTOM_NEAR: i32 = 4;

pub struct SmoothWheel {
    /// 偏移的过渡。存 `f32`，慢速尾段的亚像素不会丢，不必另攒残差。
    offset: Transition<f32>,
    /// 过渡进行中：上一次写进容器的偏移。与容器现值不符，说明别人（拖滚动条、触摸、
    /// 程序滚动、内容变短后的钳制）动过它，过渡就此让位。
    applied: Option<i32>,
}

impl SmoothWheel {
    /// 包住滚动容器的内容。容器里原本有多个子节点时，先收进一个 `col`。
    pub fn wrap(content: Element) -> Element {
        Element::col()
            .width_match()
            .reactive() // 每次布局前收到 on_update
            .widget(SmoothWheel {
                // movement()：位移类动效，系统要求减弱动效时自动改为一步到位。
                offset: Transition::new(0.0).movement(),
                applied: None,
            })
            .child(content)
    }

    /// 外层滚动容器及其竖向 `(当前偏移, 最大偏移)`。
    fn container(ctx: &mut EventCtx) -> Option<(NodeId, i32, i32)> {
        let id = ctx.id();
        let tree = ctx.tree_mut();
        let scroll = tree.get(id)?.parent?;
        let (cur, max) = tree.scroll_range(scroll, Axis::Vertical)?;
        Some((scroll, cur, max))
    }
}

impl Widget for SmoothWheel {
    fn on_event(&mut self, ctx: &mut EventCtx, ev: &Event) -> bool {
        let Event::Pointer(p) = ev else { return false };
        let PointerKind::Wheel(delta) = p.kind else {
            return false;
        };
        // 不是整格的是触控板 / 高精度滚轮，本身就连续，再缓动只会发黏；Shift+滚轮是横滚。
        if p.mods.shift || delta == 0 || delta % 120 != 0 {
            self.applied = None;
            return false;
        }
        let Some((_, cur, max)) = Self::container(ctx) else {
            return false;
        };
        // 从容器的真实位置重新起步：没有过渡在进行、已被别人打断，或途中反向——
        // 反向时若仍从旧目标扣减，内容会先沿原方向走完剩下的行程。
        let ahead = self.offset.target() - cur as f32;
        if self.applied != Some(cur) || ahead * delta as f32 > 0.0 {
            self.offset.settle(cur as f32);
        }
        // 同向连滚时从**目标**而非当前位置累加，快速拨几格不会丢行程。
        let from = self.offset.target();
        let to = (from - delta as f32 / 120.0 * NOTCH_PX).clamp(0.0, max as f32);
        if to == from {
            // 目标已在边界：过渡还没走完就吞掉这一格，走完了才交给外层容器。
            let arrived = cur as f32 == to;
            if arrived {
                self.applied = None;
            }
            return !arrived;
        }
        // 弹簧中途改向会继承速度，连滚不顿挫。
        self.offset.retarget_spring(to, Spring::SMOOTH);
        self.applied = Some(cur);
        ctx.mark_layout_dirty();
        true
    }

    /// 布局前推进一帧：写入的偏移由紧接着的本帧布局钳制并生效，没有延迟。
    fn on_update(&mut self, ctx: &mut EventCtx) {
        let Some(applied) = self.applied else { return };
        let Some((scroll, cur, max)) = Self::container(ctx) else {
            self.applied = None;
            return;
        };
        if cur != applied {
            self.applied = None;
            return;
        }
        let mut y = self.offset.value().round() as i32;
        // 离开底部的头几帧只挪一两像素，仍算「在底部」，会被 `stick_to_bottom` 拽回去，
        // 永远滚不上去。目标在这个范围之外时，第一步直接跨出去。
        let leave = max - BOTTOM_NEAR - 1;
        if self.offset.target() <= leave as f32 {
            y = y.min(leave);
        }
        ctx.tree_mut().set_scroll_offset(scroll, Axis::Vertical, y);
        if self.offset.is_active() {
            self.applied = Some(y);
            // 滚动偏移在布局阶段生效，要的是「下一帧重排」而不只是重绘。
            // 走完即不再请求，窗口回到零 CPU。
            anim::request_relayout();
        } else {
            self.applied = None;
        }
    }
}
