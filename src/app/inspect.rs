//! 调试检视：「屏幕上画了哪些字、在哪」与控件树转储（`--dump-tree` / `--click-on`）。
//!
//! 为什么按**画出来的字**而不是无障碍名称找控件：无障碍投影只给少数角色起了名字
//! （按钮、文本），而复选框的标签、下拉的选项、标签页、列表行的文字全在各控件的
//! `paint` 里——录一遍绘制就全拿到了，不用每个控件各实现一遍「我叫什么」。这也正是人
//! 找按钮的方式：看上面写着什么。
//!
//! 录制走一块不落像素的画布（[`RecordingCanvas`]），只记 `draw_text` 的文字、矩形与当时
//! 正在 paint 的节点，并跟踪裁剪栈：滚出视口、被裁掉的字标成不可见；被对话框遮罩或上层
//! 浮层盖住的字标成点不到。两种都不会被 `--click-on` 选中。

use crate::core::{NodeId, Tree};
use crate::geometry::{Color, Point, Rect, Size};
use crate::render::{image, Canvas, Paint};
use crate::spec::Align;
use crate::text::{TextEngine, TextStyle};

/// 一次 `draw_text` 的记录（逻辑坐标）。
#[derive(Clone, Debug, PartialEq)]
pub struct DrawnText {
    /// 画出的文字。
    pub text: String,
    /// 文字本身占的矩形：按对齐方式从调用方给的框里收窄到实测字宽。
    pub rect: Rect,
    /// `rect` 与当时裁剪区的交集；完全被裁掉时为空矩形。
    pub visible: Rect,
    /// 画它的节点（`Widget::paint` 期间画的）。宿主自己画的（菜单）为 `None`。
    pub node: Option<NodeId>,
    /// 点它的中心，命中测试能否落到画它的控件上（没被对话框遮罩、上层浮层盖住）。
    pub reachable: bool,
}

impl DrawnText {
    /// 点它该点哪儿：可见部分的中心。
    pub fn click_point(&self) -> Point {
        let r = self.visible;
        Point::new(r.x + r.w / 2, r.y + r.h / 2)
    }
}

/// 只录文字、不落像素的画布。
pub(crate) struct RecordingCanvas<'a> {
    engine: &'a mut dyn TextEngine,
    /// 树上「正在 paint 的节点」（见 `Tree::painting`）；录宿主菜单时为 `None`。
    painting: Option<&'a std::cell::Cell<Option<NodeId>>>,
    scale: f32,
    /// 当前裁剪区（`None` = 不裁）。
    clip: Option<Rect>,
    /// `save` 压入的裁剪区。
    stack: Vec<Option<Rect>>,
    pub(crate) texts: Vec<DrawnText>,
}

impl<'a> RecordingCanvas<'a> {
    pub(crate) fn new(
        engine: &'a mut dyn TextEngine,
        scale: f32,
        painting: Option<&'a std::cell::Cell<Option<NodeId>>>,
    ) -> Self {
        Self {
            engine,
            painting,
            scale,
            clip: None,
            stack: Vec::new(),
            texts: Vec::new(),
        }
    }
}

impl Canvas for RecordingCanvas<'_> {
    fn dpi_scale(&self) -> f32 {
        self.scale
    }
    fn fill_rect(&mut self, _: f32, _: f32, _: f32, _: f32, _: &Paint) {}
    fn fill_round_rect(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: &Paint) {}
    fn stroke_round_rect(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: &Paint) {}
    fn draw_line(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: &Paint) {}
    fn fill_circle(&mut self, _: f32, _: f32, _: f32, _: &Paint) {}
    fn fill_polygon(&mut self, _: &[&[(f32, f32)]], _: &Paint) {}
    fn draw_shadow(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: Color) {}
    fn draw_image(&mut self, _: &image::Image, _: Rect, _: image::Fit, _: f32, _: f32) {}
    fn draw_text(&mut self, text: &str, rect: Rect, _: Color, align: Align, ts: &TextStyle) {
        if text.trim().is_empty() {
            return;
        }
        // 收窄到实测字宽：左对齐的标签常常拿到整行宽的框，框中心可能落在字外的留白上。
        let m = self.engine.measure(text, ts, Some(rect.w.max(1) as f32));
        let w = m.w.min(rect.w).max(1);
        let h = m.h.min(rect.h).max(1);
        let x = match align {
            Align::Center => rect.x + (rect.w - w) / 2,
            Align::End => rect.x + rect.w - w,
            Align::Start | Align::Stretch => rect.x,
        };
        // 纵向契约同 `TextEngine::draw`：装得下居中，装不下顶对齐。
        let y = rect.y + (rect.h - h).max(0) / 2;
        let r = Rect::new(x, y, w, h);
        let visible = match self.clip {
            Some(c) => r.intersect(&c),
            None => r,
        };
        self.texts.push(DrawnText {
            text: text.to_string(),
            rect: r,
            visible,
            node: self.painting.and_then(|c| c.get()),
            reachable: true,
        });
    }
    fn measure_text(&mut self, text: &str, ts: &TextStyle) -> Size {
        self.engine.measure(text, ts, None)
    }
    fn measure_text_wrapped(&mut self, text: &str, ts: &TextStyle, max_width: f32) -> Size {
        self.engine.measure(text, ts, Some(max_width))
    }
    fn text_advance(&mut self, text: &str, ts: &TextStyle) -> f32 {
        self.engine.advance(text, ts)
    }
    fn text_line_metrics(&mut self, text: &str, ts: &TextStyle) -> crate::text::LineMetrics {
        self.engine.line_metrics(text, ts)
    }
    fn push_layer(&mut self, _: f32) {}
    fn pop_layer(&mut self) {}
    fn save(&mut self) {
        self.stack.push(self.clip);
    }
    fn restore(&mut self) {
        if let Some(c) = self.stack.pop() {
            self.clip = c;
        }
    }
    fn clip_rect(&mut self, r: Rect) {
        self.clip = Some(match self.clip {
            Some(c) => c.intersect(&r),
            None => r,
        });
    }
}

/// 点 `t` 的中心，命中测试能否落到画它的控件或其祖先 / 子孙上。
///
/// 落到别的分支上（对话框遮罩、压在上面的浮层）就是被盖住了。不知道是谁画的（宿主菜单）
/// 一律算点得到：菜单画在一切之上。
pub(crate) fn reachable(tree: &Tree, t: &DrawnText) -> bool {
    let Some(owner) = t.node else {
        return true;
    };
    let Some(hit) = tree.hit_test(t.click_point()) else {
        return false;
    };
    is_ancestor_or_self(tree, hit, owner) || is_ancestor_or_self(tree, owner, hit)
}

fn is_ancestor_or_self(tree: &Tree, anc: NodeId, mut id: NodeId) -> bool {
    loop {
        if id == anc {
            return true;
        }
        match tree.get(id).and_then(|n| n.parent) {
            Some(p) => id = p,
            None => return false,
        }
    }
}

/// 按文字找要点的那一处。
///
/// 先找全文相等的，没有再找包含它的；都只在**可见且没被盖住**的记录里找（见
/// [`DrawnText::reachable`]）。多个命中取**最后画**的
/// 那个——后画的压在上面（浮层、菜单、对话框都晚于底下的页面），与人眼看到的那个一致。
/// 返回 `(选中的, 同样匹配的候选数)`，候选不止一个时调用方应提示歧义。
pub fn find_text<'a>(texts: &'a [DrawnText], want: &str) -> Option<(&'a DrawnText, usize)> {
    let want = want.trim();
    let shown = || {
        texts
            .iter()
            .filter(|t| !t.visible.is_empty() && t.reachable)
    };
    let exact: Vec<_> = shown().filter(|t| t.text.trim() == want).collect();
    let pool = if exact.is_empty() {
        shown().filter(|t| t.text.contains(want)).collect()
    } else {
        exact
    };
    pool.last().map(|t| (*t, pool.len()))
}

/// 控件树的文本转储：每行一个可见节点，缩进表示层级，附类型、矩形、状态与节点画出的字。
/// 宿主自己画的字（菜单等）不属于任何节点，列在最后。
pub fn dump_tree(tree: &Tree, texts: &[DrawnText]) -> String {
    let mut out = String::new();
    if let Some(root) = tree.root {
        out.push_str("控件树（逻辑坐标；#序号 类型 (x,y 宽×高) 状态 \"画出的字\"）：\n");
        let window = tree.abs_bounds(root);
        write_node(tree, root, 0, window, texts, &mut out);
        for id in tree.showing_overlays() {
            out.push_str("浮层：\n");
            write_node(tree, id, 1, window, texts, &mut out);
        }
    }
    let loose: Vec<_> = texts
        .iter()
        .filter(|t| t.node.is_none() && !t.visible.is_empty())
        .collect();
    if !loose.is_empty() {
        out.push_str("宿主浮层（菜单等）上的字：\n");
        for t in loose {
            let r = t.visible;
            out.push_str(&format!(
                "  ({},{} {}×{}) {:?}\n",
                r.x, r.y, r.w, r.h, t.text
            ));
        }
    }
    out
}

/// 节点在转储里叫什么：纯布局容器的控件都是同一个空壳类型，按布局方式叫才分得清。
fn node_kind(n: &crate::core::Node) -> &'static str {
    use crate::core::Layout;
    use crate::spec::Axis;
    let name = n.widget.debug_name();
    if name != "EmptyWidget" {
        return name;
    }
    match n.layout {
        Layout::None => "Leaf",
        Layout::Linear {
            axis: Axis::Horizontal,
            ..
        } => "Row",
        Layout::Linear {
            axis: Axis::Vertical,
            ..
        } => "Col",
        Layout::Frame => "Stack",
        Layout::Scroll => "Scroll",
        Layout::Flow { .. } => "Flow",
    }
}

/// `clip`：祖先滚动视口与窗口的交集。完全落在它外面的子节点不逐个列出（长滚动页几千行，
/// 列出来只会淹没视口里真正看得见的那些），只在父节点下记一行数量。
fn write_node(
    tree: &Tree,
    id: NodeId,
    depth: usize,
    clip: Rect,
    texts: &[DrawnText],
    out: &mut String,
) {
    let Some(n) = tree.get(id) else { return };
    if !n.effective_visible() {
        return;
    }
    let b = tree.abs_bounds(id);
    out.push_str(&"  ".repeat(depth));
    out.push_str(&format!(
        "#{} {} ({},{} {}×{})",
        id.index(),
        node_kind(n),
        b.x,
        b.y,
        b.w,
        b.h
    ));
    if n.focused {
        out.push_str(" 焦点");
    } else if n.focusable.unwrap_or_else(|| n.widget.focusable()) {
        out.push_str(" 可聚焦");
    }
    if !tree.node_enabled(id) {
        out.push_str(" 禁用");
    }
    for t in texts {
        if t.node == Some(id) {
            if t.visible.is_empty() {
                out.push_str(&format!(" {:?}(裁剪外)", t.text));
            } else if !t.reachable {
                out.push_str(&format!(" {:?}(被遮住)", t.text));
            } else {
                out.push_str(&format!(" {:?}", t.text));
            }
        }
    }
    out.push('\n');
    let inner = if matches!(n.layout, crate::core::Layout::Scroll) {
        clip.intersect(&b)
    } else {
        clip
    };
    let mut hidden = 0;
    // 浮层节点挂在树里但另行绘制，在「浮层」段单独列，这里跳过免得出现两次。
    for &c in &n.children {
        let Some(cn) = tree.get(c) else { continue };
        if cn.overlay.is_some() || !cn.effective_visible() {
            continue;
        }
        // 零面积的节点（占位、尚未展开的面板）与视口相交恒为空，但它不是「在外面」，照列。
        let cb = tree.abs_bounds(c);
        if !cb.is_empty() && cb.intersect(&inner).is_empty() {
            hidden += 1;
            continue;
        }
        write_node(tree, c, depth + 1, inner, texts, out);
    }
    if hidden > 0 {
        out.push_str(&"  ".repeat(depth + 1));
        out.push_str(&format!("… 另有 {hidden} 个子节点在视口外\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{App, UiHost};
    use crate::event::{MouseButton, PointerEvent, PointerKind};
    use crate::platform::AppHandler;
    use crate::render::PixmapTarget;
    use crate::signal::signal;
    use crate::ui::Element;
    use tiny_skia::Pixmap;

    const W: i32 = 320;
    const H: i32 = 200;

    fn host(root: Element) -> UiHost {
        let mut h = App::new("t", W, H).content(root).into_handler_for_test();
        h.set_scale(1.0);
        render(&mut h);
        h
    }

    fn render(h: &mut UiHost) {
        let mut pm = Pixmap::new(W as u32, H as u32).unwrap();
        h.render(&mut PixmapTarget { pixmap: &mut pm }, Size::new(W, H));
    }

    fn click_on(h: &mut UiHost, want: &str) {
        let texts = h.drawn_texts();
        let (t, _) =
            find_text(&texts, want).unwrap_or_else(|| panic!("找不到 {want:?}：{texts:?}"));
        let p = t.click_point();
        for kind in [PointerKind::Down, PointerKind::Up] {
            h.on_pointer(PointerEvent::single(kind, p, MouseButton::Left));
        }
        render(h);
    }

    /// 按字点击走的是真实指针路径：点到复选框的标签文字就切换了它。两个复选框都**不设宽**
    /// （Wrap 宽下 measure 的 avail 与 paint 的 content 不等，见 AGENTS.md §5），另配一个
    /// 显式设宽的，两侧都覆盖。
    #[test]
    fn click_on_text_toggles_checkbox() {
        let a = signal(false);
        let b = signal(false);
        let c = signal(false);
        let mut h = host(
            Element::col()
                .padding(10)
                .spacing(8)
                .child(Element::checkbox("Alpha", a))
                .child(Element::checkbox("Beta", b))
                .child(Element::checkbox("Gamma", c).width(200)),
        );
        click_on(&mut h, "Beta");
        assert!(!a.get() && b.get() && !c.get(), "只有 Beta 被切换");
        click_on(&mut h, "Gamma");
        assert!(c.get(), "显式设宽的 Gamma 也点得中");
    }

    /// 字的矩形收窄到实测字宽：宽框里左对齐的短字，点击点落在字上而不是框中心的留白。
    #[test]
    fn text_rect_shrinks_to_measured_width() {
        let mut h = host(Element::col().child(Element::label("Hi").width(300)));
        let texts = h.drawn_texts();
        let (t, n) = find_text(&texts, "Hi").unwrap();
        assert_eq!(n, 1);
        assert!(t.rect.w < 100, "左对齐的短字不该占满 300 宽：{t:?}");
        assert!(t.click_point().x < 100);
    }

    /// 滚出视口的字录下来但标为不可见，`find_text` 不选它，转储里标「裁剪外」。
    #[test]
    fn scrolled_out_text_is_not_clickable() {
        let mut col = Element::col();
        for i in 0..40 {
            col = col.child(Element::label(format!("Row {i}")).height(20));
        }
        let mut h = host(Element::scroll().height(100).child(col));
        let texts = h.drawn_texts();
        assert!(find_text(&texts, "Row 0").is_some(), "视口内的行可点");
        assert!(
            find_text(&texts, "Row 39").is_none(),
            "视口外的行不可点：{texts:?}"
        );
        let dump = dump_tree(&h.tree, &texts);
        assert!(
            dump.contains("视口外"),
            "视口外的行折叠成一行计数：\n{dump}"
        );
        assert!(dump.contains("\"Row 0\""), "{dump}");
    }

    /// 同样的字既在页面上又在弹出的浮层里：取最后画的（浮层压在上面）。
    #[test]
    fn duplicate_text_prefers_topmost() {
        let open = signal(true);
        let mut h = host(
            Element::col()
                .padding(10)
                .child(Element::label("Pick"))
                .child(Element::button("Menu").popup(
                    open,
                    Element::col().padding(4).child(Element::label("Pick")),
                )),
        );
        let texts = h.drawn_texts();
        let (t, n) = find_text(&texts, "Pick").unwrap();
        assert_eq!(n, 2, "页面与浮层各一处：{texts:?}");
        let first = texts.iter().find(|t| t.text == "Pick").unwrap();
        assert_ne!(
            t.rect, first.rect,
            "选中的是浮层里那处，不是页面上先画的那处"
        );
        let dump = h.dump_tree();
        assert!(dump.contains("浮层："), "{dump}");
    }

    /// 对话框开着时，底下页面的字画了但点不到：不被选中，转储里标「被遮住」；对话框里的字照常可点。
    #[test]
    fn text_under_modal_dialog_is_not_clickable() {
        let show = signal(true);
        // 对话框按惯例挂在根 stack 上，遮罩盖满整窗。
        let mut h = host(
            Element::stack()
                .fill()
                .child(Element::col().padding(10).child(Element::label("Behind")))
                .child(Element::dialog_panel(
                    show,
                    "Title",
                    200,
                    move |_| show.set(false),
                    Element::label("Body"),
                    Element::row()
                        .child(Element::button("Close").on_click(move |_| show.set(false))),
                )),
        );
        let texts = h.drawn_texts();
        assert!(
            texts
                .iter()
                .any(|t| t.text == "Behind" && !t.visible.is_empty()),
            "前提：遮罩下的字也画了 {texts:?}"
        );
        assert!(
            find_text(&texts, "Behind").is_none(),
            "被遮罩盖住的字不可点：{texts:?}"
        );
        click_on(&mut h, "Close");
        assert!(!show.get(), "对话框里的按钮按字点得中");
        let texts = h.drawn_texts();
        assert!(
            find_text(&texts, "Behind").is_some(),
            "对话框关掉后底下的字恢复可点"
        );
    }

    /// 精确匹配优先于包含匹配：「Save」不该被「Save as…」抢走。
    #[test]
    fn exact_match_beats_substring() {
        let mut h = host(
            Element::col()
                .child(Element::button("Save"))
                .child(Element::button("Save as...")),
        );
        let texts = h.drawn_texts();
        assert_eq!(find_text(&texts, "Save").unwrap().0.text, "Save");
        assert_eq!(find_text(&texts, "as...").unwrap().0.text, "Save as...");
    }

    /// 转储：类型名、按布局起名的容器、焦点标记。
    #[test]
    fn dump_names_widgets_and_layouts() {
        let mut h = host(
            Element::col()
                .child(Element::row().child(Element::button("OK")))
                .child(Element::text_input(signal(String::new()), "").width(100)),
        );
        let dump = h.dump_tree();
        for want in ["Col", "Row", "\"OK\"", "可聚焦"] {
            assert!(dump.contains(want), "缺 {want}：\n{dump}");
        }
        assert!(
            !dump.contains("EmptyWidget"),
            "空壳容器按布局起名：\n{dump}"
        );
    }
}
