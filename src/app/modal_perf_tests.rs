//! 模态对话框打开时的开销回归：常驻浮层很多时，布局 / 绘制 / 命中测试都不得
//! 按「浮层数 × 全树扫描」付费。
//!
//! 起因：设置页常驻几百个锚定浮层（每个下拉各一个），`overlay_in_modal_scope` 曾在
//! 每个浮层里各做一次 `topmost_modal` 全树前序遍历，于是只要开着任何对话框，每次布局
//! 约 13ms，鼠标移动的命中测试与绘制同样付一遍。
//!
//! 判据是**扫描次数与浮层数无关**，不是计时——计时在 CI 上不稳，次数是确定的。

use crate::app::{App, UiHost};
use crate::event::{MouseButton, PointerEvent, PointerKind};
use crate::geometry::{Color, Point, Size};
use crate::platform::AppHandler;
use crate::render::PixmapTarget;
use crate::signal::{signal, Signal};
use crate::ui::Element;
use tiny_skia::Pixmap;

const W: i32 = 800;
const H: i32 = 600;

fn host(show: Signal<bool>, overlays: usize) -> UiHost {
    let mut root = Element::col().fill().bg(Color::WHITE);
    for _ in 0..overlays {
        let open = signal(false);
        let panel = Element::col().padding(4).child(Element::label("选项"));
        root = root.child(
            Element::button("下拉")
                .size(60, 20)
                .on_click(move |_| open.set(!open.get()))
                .popup(open, panel),
        );
    }
    let body = Element::label("对话框内容");
    let footer = Element::row().child(Element::button("确定").on_click(move |_| show.set(false)));
    root = root.child(Element::dialog_panel(
        show,
        "标题",
        300,
        move |_| show.set(false),
        body,
        footer,
    ));
    let mut h = App::new("t", W, H).content(root).into_handler_for_test();
    h.set_scale(1.0);
    h
}

fn render(h: &mut UiHost, pm: &mut Pixmap) {
    h.render(&mut PixmapTarget { pixmap: pm }, Size::new(W, H));
}

/// 对话框打开前后各条路径触发的全树模态扫描次数：
/// `(弹出那一帧（含结构变化后的状态重置）, 稳态整窗帧, 鼠标移动, 点外关闭, ESC 关闭)`。
fn scans_with_dialog_open(overlays: usize) -> [u32; 5] {
    let show = signal(false);
    let mut h = host(show, overlays);
    let mut pm = Pixmap::new(W as u32, H as u32).unwrap();
    render(&mut h, &mut pm);

    // 弹出那一帧：布局签名变化 → `reset_hidden_interactions` 遍历全树。
    show.set(true);
    h.tree.modal_scans.set(0);
    render(&mut h, &mut pm);
    let popup = h.tree.modal_scans.get();
    for _ in 0..3 {
        render(&mut h, &mut pm);
    }

    h.tree.modal_scans.set(0);
    h.damage.needs_full = true;
    render(&mut h, &mut pm);
    let frame = h.tree.modal_scans.get();

    h.tree.modal_scans.set(0);
    h.on_pointer(PointerEvent::single(
        PointerKind::Move,
        Point::new(400, 300),
        MouseButton::Left,
    ));
    let hit = h.tree.modal_scans.get();

    h.tree.modal_scans.set(0);
    h.tree.dismiss_overlays_outside(Point::new(400, 300));
    let dismiss = h.tree.modal_scans.get();

    h.tree.modal_scans.set(0);
    h.tree.close_topmost_overlay();
    let esc = h.tree.modal_scans.get();
    [popup, frame, hit, dismiss, esc]
}

#[test]
fn modal_scans_do_not_scale_with_overlay_count() {
    let few = scans_with_dialog_open(2);
    let many = scans_with_dialog_open(40);
    assert!(
        few[0] >= 1 && few[1] >= 1,
        "前提：弹出帧与整窗帧确实做了模态扫描，否则本测试什么也没测 {few:?}"
    );
    assert_eq!(
        few, many,
        "模态扫描次数不得随浮层数增长（弹出帧, 整窗帧, 鼠标移动, 点外关闭, ESC）：\
         2 个浮层 {few:?}，40 个 {many:?}"
    );
}
