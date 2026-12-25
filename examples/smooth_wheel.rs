//! 滚轮缓动配方演示：左栏是内建行为（一格一跳），右栏包了一层 `SmoothWheel`。
//!
//! 右栏里还嵌了一个小滚动区，用来看滚到头后交给外层的衔接。
//! 控件本体在 `examples/common/smooth_wheel.rs`，可整份拷走。
//!
//! 运行：cargo run --release --example smooth_wheel
//! 截屏：cargo run --example smooth_wheel -- --screenshot artifacts/smooth_wheel.png

use windui::prelude::*;

#[path = "common/smooth_wheel.rs"]
mod smooth_wheel;
use smooth_wheel::SmoothWheel;

fn rows(prefix: &str, n: usize) -> Element {
    Element::col().width_match().children((1..=n).map(|i| {
        Element::label(format!("{prefix} {i}"))
            .width_match()
            .height(36)
            .padding(8)
            .fg_role(Role::Text)
    }))
}

fn panel(title: &str, content: Element) -> Element {
    Element::col()
        .weight(1.0)
        .height_match()
        .spacing(8)
        .child(Element::label(title).fg_role(Role::TextMuted))
        .child(
            Element::scroll()
                .width_match()
                .weight(1.0)
                .bg_role(Role::Surface)
                .corner(10.0)
                .border_role(Role::Border, 1)
                .child(content),
        )
}

fn main() {
    let nested = Element::scroll()
        .width_match()
        .height(140)
        .bg_role(Role::Bg)
        .child(SmoothWheel::wrap(rows("内层", 10)));
    let eased = Element::col()
        .width_match()
        .child(rows("第一段", 6))
        .child(Element::col().width_match().padding(12).child(nested))
        .child(rows("第二段", 30));

    let ui = Element::row()
        .fill()
        .bg_role(Role::Bg)
        .padding(20)
        .spacing(16)
        .child(panel("内建滚轮", rows("行", 40)))
        .child(panel("SmoothWheel", SmoothWheel::wrap(eased)));

    App::new("windui — 滚轮缓动", 560, 420)
        .icon(brand_icon())
        .screenshot_from_args()
        .content(ui)
        .run();
}
