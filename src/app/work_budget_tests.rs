//! 工作量预算：用 [`WorkStats`](crate::core::WorkStats) 的**次数**守住「空闲零 CPU」与
//! 交互路径的开销，不看耗时（耗时在 CI 上随机抖，次数是确定的）。
//!
//! 两类断言：
//! - **稳定即睡**：没有动画的界面经过若干帧后，宿主不再请求续帧、没有待办的重排与脏区——
//!   这是「空闲零 CPU」在宿主侧的全部前提（平台据 `wants_animation` 决定是否阻塞在消息上）。
//!   哪个控件在 paint 里忘了停 `request_repaint`，这里就睡不下去。
//! - **交互预算**：鼠标在控件上移动、按一个键分别让布局与绘制做了多少节点级的活。

use crate::anim::{self, MotionLevel};
use crate::app::test_support::key_ev;
use crate::app::{App, UiHost};
use crate::core::WorkStats;
use crate::event::{Key, MouseButton, PointerEvent, PointerKind};
use crate::geometry::{Point, Size};
use crate::platform::AppHandler;
use crate::render::PixmapTarget;
use crate::signal::{signal, Signal};
use crate::ui::Element;
use tiny_skia::Pixmap;

const W: i32 = 480;
const H: i32 = 400;
/// 稳定前最多跑多少帧（16ms 一帧，约 5 秒）。正常的进出场 / 悬停补间几百毫秒内收敛。
const MAX_FRAMES: u32 = 300;

/// 钉住帧时钟、测试结束复位（与 `layout_anim_tests` 同法）。
struct Clock(u64);

impl Clock {
    fn new() -> Self {
        anim::set_motion_level(MotionLevel::Full);
        anim::pin_clock(Some(1_000));
        Clock(1_000)
    }
    fn tick(&mut self) {
        self.0 += 16;
        anim::pin_clock(Some(self.0));
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        anim::pin_clock(None);
    }
}

/// 常见控件各来一个、都不带持续动画（不放不定进度条之类本就该一直动的控件）。
fn page(typed: Signal<String>) -> Element {
    Element::col()
        .padding(12)
        .spacing(8)
        .child(Element::label("工作量预算"))
        .child(
            Element::row()
                .spacing(8)
                .child(Element::button("确定").width(80))
                .child(Element::button("取消").width(80)),
        )
        .child(Element::checkbox("同意", signal(false)))
        .child(Element::switch(signal(true)))
        .child(Element::radio("甲", signal(0usize), 0))
        .child(Element::slider(signal(0.3f32)).width(200))
        .child(Element::text_input(typed, "占位").width(200))
        .child(Element::dropdown(vec!["一", "二", "三"], signal(0usize)).width(120))
        .child(Element::stepper(signal(1.0f64), 0.0, 10.0, 1.0))
        .child(Element::progress(signal(0.5f32)).width(200))
        .child(Element::list(vec!["行一", "行二", "行三"], signal(0usize)).height(80))
}

fn host() -> UiHost {
    host_with(signal(String::from("abc")))
}

fn host_with(typed: Signal<String>) -> UiHost {
    let mut h = App::new("t", W, H)
        .content(page(typed))
        .into_handler_for_test();
    h.set_scale(1.0);
    h
}

fn render(h: &mut UiHost, pm: &mut Pixmap) {
    h.render(&mut PixmapTarget { pixmap: pm }, Size::new(W, H));
}

/// 宿主此刻是否已无任何理由再出一帧。
fn idle(h: &UiHost) -> bool {
    !h.wants_animation()
        && !h.damage.needs_relayout
        && !h.damage.needs_full
        && h.damage.event.is_none()
}

/// 按帧推进直到宿主空闲，返回用了几帧；`MAX_FRAMES` 内睡不下去则失败。
fn settle(h: &mut UiHost, pm: &mut Pixmap, clock: &mut Clock, what: &str) -> u32 {
    for n in 1..=MAX_FRAMES {
        render(h, pm);
        if idle(h) {
            return n;
        }
        clock.tick();
    }
    panic!(
        "{what}：{MAX_FRAMES} 帧后仍未空闲（wants_animation={} needs_relayout={} needs_full={} event={:?}）",
        h.wants_animation(),
        h.damage.needs_relayout,
        h.damage.needs_full,
        h.damage.event
    );
}

fn center_of(h: &UiHost, path: &[usize]) -> Point {
    let mut id = h.tree.root.unwrap();
    for &i in path {
        id = h.tree.get(id).unwrap().children[i];
    }
    let b = h.tree.abs_bounds(id);
    Point::new(b.x + b.w / 2, b.y + b.h / 2)
}

fn pointer(h: &mut UiHost, kind: PointerKind, p: Point) {
    h.on_pointer(PointerEvent::single(kind, p, MouseButton::Left));
}

/// 跑完 `f` 引起的帧直到空闲，返回 `(这段时间的总工作量, 单帧最多画了几个节点, 帧数)`。
fn work(
    h: &mut UiHost,
    pm: &mut Pixmap,
    clock: &mut Clock,
    what: &str,
    f: impl FnOnce(&mut UiHost),
) -> (WorkStats, u32, u32) {
    let start = h.tree.work_stats();
    f(h);
    let mut peak = 0;
    for n in 1..=MAX_FRAMES {
        let before = h.tree.work_stats();
        render(h, pm);
        peak = peak.max(h.tree.work_stats().since(before).painted);
        if idle(h) {
            return (h.tree.work_stats().since(start), peak, n);
        }
        clock.tick();
    }
    panic!("{what}：{MAX_FRAMES} 帧后仍未空闲");
}

/// 强制一次整窗重排 + 重绘，返回它的工作量（基准）。
fn full_frame(h: &mut UiHost, pm: &mut Pixmap) -> WorkStats {
    let before = h.tree.work_stats();
    h.damage.needs_relayout = true;
    h.damage.needs_full = true;
    render(h, pm);
    h.tree.work_stats().since(before)
}

#[test]
fn settled_window_sleeps() {
    let mut clock = Clock::new();
    let mut h = host();
    let mut pm = Pixmap::new(W as u32, H as u32).unwrap();
    settle(&mut h, &mut pm, &mut clock, "首帧之后");

    // 交互过一轮（悬停、按下抬起、移走）之后同样要睡回去：悬停补间、按下涟漪这类
    // 动画最容易忘了停。
    let btn = center_of(&h, &[1, 0]);
    pointer(&mut h, PointerKind::Move, btn);
    settle(&mut h, &mut pm, &mut clock, "悬停按钮之后");
    pointer(&mut h, PointerKind::Down, btn);
    pointer(&mut h, PointerKind::Up, btn);
    settle(&mut h, &mut pm, &mut clock, "点击按钮之后");
    pointer(&mut h, PointerKind::Move, Point::new(W - 5, H - 5));
    settle(&mut h, &mut pm, &mut clock, "移出按钮之后");
}

#[test]
fn hover_does_not_relayout() {
    let mut clock = Clock::new();
    let mut h = host();
    let mut pm = Pixmap::new(W as u32, H as u32).unwrap();
    settle(&mut h, &mut pm, &mut clock, "首帧之后");
    let full = full_frame(&mut h, &mut pm);

    let btn = center_of(&h, &[1, 0]);
    let (w, peak, frames) = work(&mut h, &mut pm, &mut clock, "悬停按钮", |h| {
        pointer(h, PointerKind::Move, btn)
    });
    assert_eq!(w.layouts, 0, "悬停只改视觉，不得重排：{w:?}");
    assert!(w.painted > 0, "前提：悬停确实重画了按钮 {w:?}");
    // 局部重绘只画脏区里的节点：悬停补间的每一帧都远少于一次整窗。
    assert!(
        peak * 2 <= full.painted,
        "悬停应走局部重绘：整窗一帧画 {} 个节点，悬停 {frames} 帧里单帧最多画 {peak} 个",
        full.painted
    );
}

/// 打一个字的开销基线。当前布局没有增量：任何重排都是整树 measure + arrange 一遍，
/// 于是「打一个字」的 measured 与「整窗布局」相同。这里把它钉成上界——以后做了 measure
/// 缓存 / 脏子树跳过，把上界收紧即可；若有人让一次按键触发了多次整树重排，这里先报。
#[test]
fn typing_relayouts_at_most_once_per_key() {
    let mut clock = Clock::new();
    let typed = signal(String::from("abc"));
    let mut h = host_with(typed);
    let mut pm = Pixmap::new(W as u32, H as u32).unwrap();
    settle(&mut h, &mut pm, &mut clock, "首帧之后");

    let input = center_of(&h, &[6]);
    pointer(&mut h, PointerKind::Down, input);
    pointer(&mut h, PointerKind::Up, input);
    settle_ignoring_caret(&mut h, &mut pm, &mut clock);
    assert!(h.focus.current.is_some(), "前提：点击让输入框拿到焦点");

    // 一次整树布局 + 整窗重绘的工作量，作为基准。
    let one = full_frame(&mut h, &mut pm);
    assert_eq!(one.layouts, 1);

    let before = h.tree.work_stats();
    h.on_key(key_ev()(Key::Char('x')));
    render(&mut h, &mut pm);
    let w = h.tree.work_stats().since(before);
    // 前提：按键真的送到了输入框、也真的重画了——否则下面的上界断言全都白过。
    assert!(
        typed.get().contains('x'),
        "前提：按键写进了输入框 {:?}",
        typed.get()
    );
    assert!(w.painted > 0, "前提：按键后重画了输入框 {w:?}");
    assert!(w.layouts <= 1, "一次按键至多整树重排一次：{w:?}");
    assert!(
        w.measured <= one.measured && w.arranged <= one.arranged,
        "一次按键的布局量不得超过一次整树布局 {one:?}：{w:?}"
    );
    assert!(
        w.painted * 2 <= one.painted,
        "按键应走局部重绘，只画输入框附近：{w:?}，整窗 {one:?}"
    );
}

/// 有焦点的输入框光标在闪，宿主永远「想要下一帧」（只是带 530ms 截止）。这里只等
/// 重排与脏区排空，不要求 `wants_animation` 为假。
fn settle_ignoring_caret(h: &mut UiHost, pm: &mut Pixmap, clock: &mut Clock) {
    for _ in 0..MAX_FRAMES {
        render(h, pm);
        if !h.damage.needs_relayout && !h.damage.needs_full && h.damage.event.is_none() {
            return;
        }
        clock.tick();
    }
    panic!("聚焦输入框后 {MAX_FRAMES} 帧仍有待办重排 / 脏区");
}
