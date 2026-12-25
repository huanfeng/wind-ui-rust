//! 滚轮缓动配方（`examples/common/smooth_wheel.rs`）的契约测试：API_GUIDE §6.4 把它当
//! 官方写法推荐，框架改动不能悄悄弄坏它。直接编译示例里的同一份源码，走真实帧管线。

use crate::anim::{self, MotionLevel};
use crate::app::{App, UiHost};
use crate::core::NodeId;
use crate::event::{MouseButton, PointerEvent, PointerKind};
use crate::geometry::{Point, Size};
use crate::platform::AppHandler;
use crate::render::PixmapTarget;
use crate::spec::Axis;
use crate::ui::Element;

#[path = "../../examples/common/smooth_wheel.rs"]
mod smooth_wheel;
use smooth_wheel::SmoothWheel;

struct Rig {
    h: UiHost,
    t: u64,
}

impl Drop for Rig {
    fn drop(&mut self) {
        anim::pin_clock(None);
        anim::set_motion_level(MotionLevel::Full);
    }
}

impl Rig {
    fn new(content: Element) -> Self {
        anim::set_motion_level(MotionLevel::Full);
        let mut h = App::new("t", 200, 100)
            .content(content)
            .into_handler_for_test();
        h.set_scale(1.0);
        let mut r = Rig { h, t: 1_000 };
        r.frames(1);
        r
    }
    fn frames(&mut self, n: usize) {
        for _ in 0..n {
            self.t += 16;
            anim::pin_clock(Some(self.t));
            let mut pm = tiny_skia::Pixmap::new(200, 100).unwrap();
            self.h
                .render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(200, 100));
        }
    }
    fn send(&mut self, kind: PointerKind, x: i32, y: i32) {
        self.h.on_pointer(PointerEvent::single(
            kind,
            Point::new(x, y),
            MouseButton::Left,
        ));
    }
    fn wheel(&mut self, delta: i32) {
        self.send(PointerKind::Wheel(delta), 50, 50);
    }
    fn root(&self) -> NodeId {
        self.h.tree.root.unwrap()
    }
    fn y(&self) -> i32 {
        self.h.tree.get(self.root()).unwrap().scroll_y
    }
}

fn block(h: i32) -> Element {
    Element::leaf().width_match().height(h)
}

/// 视口 100、内容 600：最大偏移 500。
fn simple() -> Rig {
    Rig::new(
        Element::scroll()
            .fill()
            .child(SmoothWheel::wrap(block(600))),
    )
}

#[test]
fn one_notch_eases_then_sleeps() {
    let mut r = simple();
    r.wheel(-120);
    r.frames(3);
    assert!(r.y() > 0 && r.y() < 48, "中途应在路上（实际 {}）", r.y());
    r.frames(60);
    assert_eq!(r.y(), 48);
    assert!(!r.h.wants_animation(), "走完后不再请求续帧");
}

#[test]
fn rapid_notches_accumulate_and_clamp() {
    let mut r = simple();
    for _ in 0..3 {
        r.wheel(-120);
        r.frames(2);
    }
    r.frames(60);
    assert_eq!(r.y(), 144);
    for _ in 0..20 {
        r.wheel(-120);
    }
    r.frames(90);
    assert_eq!(r.y(), 500);
}

/// 高精度增量交给内建逻辑：当帧到位。
#[test]
fn partial_notch_is_left_to_builtin() {
    let mut r = simple();
    r.wheel(-60);
    r.frames(1);
    assert_eq!(r.y(), 24);
}

/// 过渡途中抓住滚动条拖动：位置听拖动的，不被过渡抢回去。
#[test]
fn scrollbar_drag_interrupts() {
    let mut r = simple();
    r.wheel(-120);
    r.frames(3);
    r.send(PointerKind::Down, 195, 10);
    r.send(PointerKind::Move, 195, 50);
    r.frames(1);
    let y = r.y();
    assert!(y > 100, "应跟着滚动条走（实际 {y}）");
    r.frames(60);
    assert_eq!(r.y(), y);
}

/// 内层过渡没走完时不漏给外层，走完到头后才交出去。
#[test]
fn nested_chains_only_after_arrival() {
    let mut r = Rig::new(
        Element::scroll().fill().child(SmoothWheel::wrap(
            Element::col()
                .width_match()
                .child(
                    Element::scroll()
                        .width_match()
                        .height(80)
                        .child(SmoothWheel::wrap(block(120))),
                )
                .child(block(600)),
        )),
    );
    let inner =
        r.h.tree
            .scroll_target(Point::new(50, 50), Axis::Vertical, true)
            .unwrap();
    assert_ne!(inner, r.root());
    r.wheel(-120); // 内层最多滚 40
    r.frames(2);
    r.wheel(-120);
    r.frames(60);
    assert_eq!(r.h.tree.get(inner).unwrap().scroll_y, 40);
    assert_eq!(r.y(), 0, "内层还在过渡时外层不动");
    r.wheel(-120);
    r.frames(60);
    assert_eq!(r.y(), 48, "内层到头后交给外层");
}

#[test]
fn reduced_motion_jumps() {
    let mut r = simple();
    anim::set_motion_level(MotionLevel::Reduced);
    r.wheel(-120);
    r.frames(1);
    assert_eq!(r.y(), 48);
}

/// 贴底跟随的容器停在底部时，一格就要能滚离：起步那几像素不能被跟随判定拽回去。
#[test]
fn leaves_stick_to_bottom() {
    let mut r = Rig::new(
        Element::scroll()
            .fill()
            .stick_to_bottom(true)
            .child(SmoothWheel::wrap(block(600))),
    );
    assert_eq!(r.y(), 500);
    r.wheel(120);
    r.frames(60);
    assert_eq!(r.y(), 452);
    r.wheel(-120);
    r.frames(60);
    assert_eq!(r.y(), 500);
}

/// 途中反向：立刻掉头，不先把剩下的行程走完。
#[test]
fn reversing_turns_around_at_once() {
    let mut r = simple();
    for _ in 0..8 {
        r.wheel(-120);
    }
    r.frames(4);
    let y = r.y();
    assert!(y > 48 && y < 300, "前提：还在半路（实际 {y}）");
    r.wheel(120);
    r.frames(1);
    assert!(r.y() <= y, "不应继续往下（{y} → {}）", r.y());
    r.frames(60);
    assert_eq!(r.y(), y - 48);
}
