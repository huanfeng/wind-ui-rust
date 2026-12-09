//! 跨窗口共享信号变更（`AppHandler::on_shared_state_changed`）的宿主契约。
//!
//! 场景来自真实应用：子窗里有个聚焦的文本框（光标每帧一个小脏区），主窗消费通道消息后
//! 换了子窗 `host_signal` 的数据，并回收了旧行的信号。子窗此后的帧若走局部重绘，
//! 列表永远不重建；在它出帧前到达的一次按下会遍历旧节点、读到已回收的信号而 panic。

use std::cell::Cell;
use std::rc::Rc;

use crate::app::{App, UiHost};
use crate::event::{MouseButton, PointerEvent, PointerKind};
use crate::geometry::{Point, Rect, Size};
use crate::platform::AppHandler;
use crate::render::PixmapTarget;
use crate::signal::{signal, Signal, SignalScope};
use crate::ui::Element;
use tiny_skia::Pixmap;

const W: i32 = 120;
const H: i32 = 80;

/// 一行：标签的显隐读行自己的信号——行信号由「应用」持有的作用域创建，与真实场景一致。
#[derive(Clone)]
struct Row {
    shown: Signal<bool>,
}

struct Fixture {
    host: UiHost,
    data: Signal<Vec<Row>>,
    built: Rc<Cell<usize>>,
    /// 应用侧的行信号作用域：换新数据时整批回收旧行信号（应用的正当做法）。
    scope: SignalScope,
}

impl Fixture {
    fn new() -> Self {
        let mut scope = SignalScope::new();
        let rows = scope.collect(|| {
            vec![Row {
                shown: signal(true),
            }]
        });
        let data = signal(rows);
        let built = Rc::new(Cell::new(0));
        let counter = built.clone();
        let app = App::new("t", W, H).content(Element::host_signal(data, move |row: Row| {
            counter.set(counter.get() + 1);
            let shown = row.shown;
            Element::label("row").visible_when(move || shown.get())
        }));
        let mut host = app.into_handler_for_test();
        host.set_scale(1.0);
        let mut f = Self {
            host,
            data,
            built,
            scope,
        };
        f.render();
        f
    }

    fn render(&mut self) {
        let mut pm = Pixmap::new(W as u32, H as u32).unwrap();
        self.host
            .render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(W, H));
    }

    /// 「别的窗口」换数据：回收旧行信号、建两行新的。
    fn replace_rows(&mut self) {
        self.scope.dispose();
        let rows = self.scope.collect(|| {
            vec![
                Row {
                    shown: signal(true),
                },
                Row {
                    shown: signal(true),
                },
            ]
        });
        self.data.set(rows);
    }

    /// 光标闪烁那样的小脏区。
    fn small_damage(&mut self) {
        self.host.damage.event = Some(Rect::new(2, 2, 4, 4));
    }
}

#[test]
fn shared_change_rebuilds_rows_even_with_small_damage_pending() {
    let mut f = Fixture::new();
    let before = f.built.get();
    f.replace_rows();
    f.small_damage();
    f.host.on_shared_state_changed();
    // 通知当下就重建，不等出帧：出帧前到达的消息（输入、命中测试）不能再碰到旧行。
    assert_eq!(f.built.get(), before + 2, "通知当下列表就应按新数据重建");
    f.render();
    assert!(f.host.damage.last_frame_full, "共享状态变了，这一帧应整窗");
    assert_eq!(f.built.get(), before + 2, "出帧时不应再重建一遍");
}

#[test]
fn pointer_before_next_frame_does_not_touch_stale_rows() {
    let mut f = Fixture::new();
    f.replace_rows();
    f.small_damage();
    f.host.on_shared_state_changed();
    // 出帧之前先来一次按下（win32 的 WM_PAINT 优先级最低，输入可能先到）。
    // 按下会线性扫描全树的可见性（菜单栏联动），旧行还在树上就会读到已回收的信号。
    f.host.on_pointer(PointerEvent::single(
        PointerKind::Down,
        Point::new(60, 40),
        MouseButton::Left,
    ));
    f.host.on_pointer(PointerEvent::single(
        PointerKind::Up,
        Point::new(60, 40),
        MouseButton::Left,
    ));
}

/// 无边框窗每次鼠标移动都先来 `WM_NCHITTEST`，走的是 `&self` 的命中测试，补不了布局：
/// 旧行必须在通知当下就已拆掉。指针落在第一行的标签上，命中会求值它的显隐闭包。
#[test]
fn hit_tests_after_shared_change_do_not_touch_stale_rows() {
    let mut f = Fixture::new();
    f.replace_rows();
    f.small_damage();
    f.host.on_shared_state_changed();
    let p = Point::new(4, 4);
    let _ = f.host.interactive_at(p);
    let _ = f.host.window_drag_at(p);
}

/// 失活 / 点非客户区会收浮层，收浮层同样扫描全树可见性（菜单栏联动）。
#[test]
fn deactivate_after_shared_change_does_not_touch_stale_rows() {
    let mut f = Fixture::new();
    f.replace_rows();
    f.small_damage();
    f.host.on_shared_state_changed();
    f.host.on_window_activated(false);
    f.host.on_dismiss_overlays();
}
