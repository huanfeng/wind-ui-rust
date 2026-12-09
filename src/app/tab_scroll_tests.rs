//! 标签条放不下时的滚动（`TabOverflow::Scroll`，默认）走真实宿主路径的契约。
//!
//! 窄窗口里放一排长标签：右端出现「上一个 / 下一个」，点按钮或滚轮把后面的标签滚进来，
//! 同一位置再点选中的就是靠后的那一项；键盘选到末项时它自己滚进视野。

use crate::anim::{self, MotionLevel};
use crate::app::test_support::key_ev;
use crate::app::{App, UiHost};
use crate::event::{Key, MouseButton, PointerEvent, PointerKind};
use crate::geometry::{Point, Size};
use crate::platform::AppHandler;
use crate::render::PixmapTarget;
use crate::signal::{signal, Signal};
use crate::ui::containers::TabOverflow;
use crate::ui::Element;
use tiny_skia::Pixmap;

const W: i32 = 240;
const H: i32 = 160;
/// 标签条的纵向中线附近（条在最上方）。
const BAR_Y: i32 = 12;
/// 与 `containers::TAB_ARROW_W` 一致。
const ARROW_W: i32 = 28;

const LABELS: [&str; 6] = [
    "Обзор",
    "Разрешения",
    "Библиотеки",
    "Подпись",
    "Хеш-суммы",
    "Ресурсы",
];

struct Fixture {
    host: UiHost,
    sel: Signal<usize>,
    now: u64,
    w: i32,
}

impl Fixture {
    fn new(mode: Option<TabOverflow>) -> Self {
        anim::set_motion_level(MotionLevel::Full);
        anim::pin_clock(Some(1_000));
        let sel = signal(0usize);
        let pages = LABELS.iter().map(|l| (*l, Element::col().fill())).collect();
        let mut tabs = Element::tabs(sel, pages);
        if let Some(m) = mode {
            tabs = tabs.tab_overflow(m);
        }
        let app = App::new("t", W, H).content(tabs);
        let mut host = app.into_handler_for_test();
        host.set_scale(1.0);
        let mut f = Self {
            host,
            sel,
            now: 1_000,
            w: W,
        };
        f.frame();
        f
    }

    /// 出一帧并把时钟往后拨到补间结束，再出一帧落定。
    fn frame(&mut self) {
        for _ in 0..2 {
            let mut pm = Pixmap::new(self.w as u32, H as u32).unwrap();
            self.host
                .render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(self.w, H));
            self.now += 1_000;
            anim::pin_clock(Some(self.now));
        }
    }

    fn pointer(&mut self, kind: PointerKind, x: i32) {
        self.host.on_pointer(PointerEvent::single(
            kind,
            Point::new(x, BAR_Y),
            MouseButton::Left,
        ));
    }

    fn click(&mut self, x: i32) {
        self.pointer(PointerKind::Move, x);
        self.pointer(PointerKind::Down, x);
        self.pointer(PointerKind::Up, x);
        self.frame();
    }

    fn wheel(&mut self, delta: i32) {
        self.pointer(PointerKind::Move, 20);
        self.pointer(PointerKind::Wheel(delta), 20);
        self.frame();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        anim::pin_clock(None);
    }
}

#[test]
fn next_button_scrolls_later_tabs_into_view() {
    let mut f = Fixture::new(None);
    // 前提：右端是按钮，不是标签——点「下一个」不改选中。
    f.click(W - ARROW_W / 2);
    assert_eq!(f.sel.get(), 0, "点按钮只滚动、不切页");
    for _ in 0..LABELS.len() {
        f.click(W - ARROW_W / 2);
    }
    // 滚到最右：视口左缘下已不是首项。
    f.click(5);
    assert!(
        f.sel.get() > 0,
        "滚动后左缘下应是靠后的标签，实得 {}",
        f.sel.get()
    );

    // 「上一个」一路滚回最左。
    for _ in 0..LABELS.len() {
        f.click(W - ARROW_W - ARROW_W / 2);
    }
    f.click(5);
    assert_eq!(f.sel.get(), 0, "滚回最左后左缘下是首项");
}

#[test]
fn wheel_scrolls_the_bar() {
    let mut f = Fixture::new(None);
    for _ in 0..10 {
        f.wheel(-120);
    }
    f.click(5);
    assert!(
        f.sel.get() > 0,
        "滚轮向下应把后面的标签滚进来，实得 {}",
        f.sel.get()
    );
}

#[test]
fn keyboard_selection_scrolls_into_view() {
    let mut f = Fixture::new(None);
    f.click(5); // 取焦点
    f.host.on_key(key_ev()(Key::End));
    f.frame();
    assert_eq!(f.sel.get(), LABELS.len() - 1);
    // 末项应已滚到视口右缘：视口最右侧一点就落在它上面。
    f.click(W - ARROW_W * 2 - 3);
    assert_eq!(f.sel.get(), LABELS.len() - 1, "选中的末项应完整在视野里");
}

#[test]
fn collapse_mode_keeps_the_old_behavior() {
    let mut f = Fixture::new(Some(TabOverflow::Collapse));
    // 收起模式没有按钮：最右侧点到的是标签本身。
    f.click(W - ARROW_W / 2);
    assert_ne!(f.sel.get(), 0, "收起模式下右端是标签，不是按钮");
}

#[test]
fn selection_made_while_wide_is_in_view_after_narrowing() {
    let mut f = Fixture::new(None);
    // 放宽到放得下：按钮消失，此时选中末项。
    f.w = 2_000;
    f.frame();
    f.sel.set(LABELS.len() - 1);
    f.frame();
    // 再缩窄：按钮重新出现，选中的末项应直接在视野里（而不是停在最左）。
    f.w = W;
    f.frame();
    f.click(W - ARROW_W * 2 - 3);
    assert_eq!(f.sel.get(), LABELS.len() - 1, "缩窄后选中项应被滚进视野");
    f.click(5);
    assert_ne!(f.sel.get(), 0, "视口左缘不应还是首项");
}
