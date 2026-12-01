//! tiny-skia 后端：把 `Canvas` 图元光栅化到 `Pixmap`（RGBA 预乘）。
//!
//! 支持矩形裁剪栈：用 alpha `Mask` 表示当前裁剪区，所有绘制传入栈顶 mask。

use std::cell::RefCell;
use std::collections::HashMap;

use tiny_skia::{
    FillRule, FilterQuality, GradientStop as SkStop, LineCap, LineJoin, LinearGradient, Mask,
    Paint as SkPaint, PathBuilder, Pixmap, PixmapPaint, Point as SkPoint, RadialGradient, Shader,
    SpreadMode, Stroke, Transform,
};

/// 阴影缓存键：(物理宽, 物理高, 圆角, 模糊半径, 颜色 RGBA)。
type ShadowKey = (i32, i32, i32, i32, u32);

thread_local! {
    /// 模糊后阴影 Pixmap 缓存。阴影几何帧间通常不变，缓存避免每帧重复 box-blur（卡顿主因）。
    static SHADOW_CACHE: RefCell<HashMap<ShadowKey, Pixmap>> = RefCell::new(HashMap::new());
}

/// 是否禁用阴影绘制（环境变量 WINDUI_NOSHADOW；低端机降级或排查阴影开销用）。读一次缓存。
/// `pub(crate)`：D2D 后端的 `draw_shadow` 复用同一开关，保证两后端阴影禁用语义一致。
pub(crate) fn shadows_disabled() -> bool {
    use std::sync::OnceLock;
    static D: OnceLock<bool> = OnceLock::new();
    *D.get_or_init(|| std::env::var("WINDUI_NOSHADOW").is_ok_and(|v| v != "0" && !v.is_empty()))
}

/// 构造一张模糊后的圆角矩形阴影 Pixmap（位置无关，可缓存复用）。
fn build_shadow_pixmap(
    tw: i32,
    th: i32,
    margin: i32,
    pw: f32,
    ph: f32,
    pr: f32,
    pblur: f32,
    color: Color,
) -> Pixmap {
    let mut tmp =
        Pixmap::new(tw as u32, th as u32).unwrap_or_else(|| Pixmap::new(1, 1).expect("1x1 pixmap"));
    if let Some(path) = rounded_rect_path(margin as f32, margin as f32, pw, ph, pr) {
        let mut sp = SkPaint::default();
        sp.set_color(to_sk_color(color));
        sp.anti_alias = true;
        tmp.fill_path(&path, &sp, FillRule::Winding, Transform::identity(), None);
    }
    let r = pblur.round() as usize;
    if r > 0 {
        box_blur(&mut tmp, r);
    }
    tmp
}

use super::image::{Fit, Image};
use super::{rounded_rect_path, Canvas, Paint};
use crate::geometry::{Color, Point, Rect};
use crate::spec::Align;
use crate::text::TextEngine;

/// 裁剪层：有效裁剪矩形（各级交集）+ 对应 alpha mask + 栈内生效的圆角裁剪。
///
/// **不变量：`rounds` 为空时 `mask` 恒是 `rect` 对应的轴对齐矩形**（不开抗锯齿）。
/// 各条快路（`fast_fill_rect`、投影的 `shadow_inside`、`draw_image` 的 O(dst) 求交、
/// 文字的矩形裁剪）依赖这一点直接对 `rect` 求交而**不读 `mask`**。
///
/// 有圆角裁剪时（`rounds` 非空），`mask` 还扣掉了各圆角外的四角，与 `rect` 只在
/// [`zones`](Self::zones)（四角区）里不同——快路落笔范围碰到四角区就必须退回读 mask
/// 的通用路径，否则那条路会静默画错：不报错、不 panic，只是四角照画、圆角失效。
struct Clip {
    rect: Rect,
    mask: Mask,
    /// 栈内所有生效的圆角裁剪（逻辑外框 + 四角半径），自外向内。嵌套 `clip_rect` 原样继承，
    /// 于是圆角卡片里的滚动视口建 mask 时仍会把卡片四角扣掉。
    rounds: Vec<(Rect, crate::geometry::Corners)>,
    /// `rounds` 的四角区（逻辑坐标，见 [`super::corner_zones`]）。区外 mask 与 `rect` 同集。
    zones: Vec<Rect>,
}

impl Clip {
    /// 逻辑矩形 `r` 范围内 mask 是否就是 `rect`（即不碰任何圆角四角区）。
    fn rect_exact_in(&self, r: Rect) -> bool {
        self.zones.iter().all(|z| z.intersect(&r).is_empty())
    }
}

/// 离屏合成层：只覆盖内容所在范围的透明子缓冲 + 整体不透明度。
///
/// 与局部重绘同一套机制：子缓冲的 (0,0) 对应世界坐标 `origin`，入层时把画布的 `offset`
/// 切成 `origin`、裁剪栈换成空栈（层的范围已与入层时的裁剪求过交，子缓冲边界即裁剪），
/// 出层时合成回父目标并复原。
struct Layer {
    pixmap: Pixmap,
    opacity: f32,
    /// 子缓冲左上角的世界坐标（逻辑）。
    origin: Point,
    /// 入层前的 `offset` 与裁剪栈，出层时复原。
    prev_offset: Point,
    prev_clips: Vec<Clip>,
    /// 入层时 `saves` 的深度：save / restore 不得跨层配对（见 `push_layer_in`）。
    saves_at_push: usize,
    /// 出层合成时绕 `pivot`（逻辑世界坐标）缩放的倍数；1 = 不缩放。
    zoom: f32,
    pivot: (f32, f32),
    /// 范围为空（整个落在裁剪外）：层内一切绘制都丢弃，出层不合成。
    empty: bool,
}

/// 离屏层范围的对齐网格（逻辑像素）。与局部重绘的脏区同一网格（见 `UiHost::align_damage`）：
/// 4 的倍数乘以 25% 步进的任何缩放（125%、150%、175%…）都是整数物理像素，子缓冲的原点
/// 因而落在像素格上，合成回去不必重采样。
const LAYER_GRID: i32 = 4;

#[cfg(test)]
thread_local! {
    /// 最近一次入层分配的子缓冲像素数（测试判据：层的大小确实只随边界走）。
    static LAYER_PIXELS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn align_to_grid(r: Rect) -> Rect {
    let g = LAYER_GRID;
    let x0 = r.x - r.x.rem_euclid(g);
    let y0 = r.y - r.y.rem_euclid(g);
    let x1 = r.right() + (g - r.right().rem_euclid(g)) % g;
    let y1 = r.bottom() + (g - r.bottom().rem_euclid(g)) % g;
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

/// 直接绘制到借入的 `Pixmap`。
///
/// 控件树用**逻辑坐标**（dp）；本 canvas 通过 `scale` 把逻辑坐标变换为物理像素：
/// 图形走 tiny-skia `Transform::from_scale`，文字按物理字号交 DirectWrite 渲染。
pub struct SkiaCanvas<'a> {
    pixmap: &'a mut Pixmap,
    engine: Option<&'a mut dyn TextEngine>,
    clips: Vec<Clip>,
    /// save() 记录的栈深度，restore() 据此回弹。
    saves: Vec<usize>,
    /// 逻辑→物理缩放因子（DPI / 96）。
    scale: f32,
    /// 局部重绘原点（**逻辑坐标**）：pixmap 是脏区大小的子缓冲，其 (0,0) 对应世界 `offset`。
    /// 所有图元绘制时减去此偏移，使世界坐标落入子 pixmap。全窗重绘时为 (0,0)。
    offset: Point,
    /// 离屏合成层栈（子树 opacity 用）：非空时绘制重定向到栈顶层。
    layers: Vec<Layer>,
}

impl<'a> SkiaCanvas<'a> {
    /// 无文字能力（仅图形），scale=1。
    pub fn new(pixmap: &'a mut Pixmap) -> Self {
        Self {
            pixmap,
            engine: None,
            clips: Vec::new(),
            saves: Vec::new(),
            scale: 1.0,
            offset: Point::new(0, 0),
            layers: Vec::new(),
        }
    }

    /// 带文字引擎与 DPI 缩放（全窗重绘，无偏移）。
    pub fn with_text(pixmap: &'a mut Pixmap, engine: &'a mut dyn TextEngine, scale: f32) -> Self {
        Self::with_text_offset(pixmap, engine, scale, Point::new(0, 0))
    }

    /// 局部重绘：`offset`（逻辑坐标）为子 pixmap 在世界中的左上角。
    ///
    /// 宿主给的 `offset` 恒在 4 逻辑像素网格上（见 `UiHost::align_damage`）；按范围分配的离屏层
    /// 也按这个网格取原点，二者之差才在 25% 步进的缩放下是整物理像素。自行传任意 `offset` 时，
    /// 离屏层会更多地退回整窗层（结果仍正确，只是省不下缓冲）。
    pub fn with_text_offset(
        pixmap: &'a mut Pixmap,
        engine: &'a mut dyn TextEngine,
        scale: f32,
        offset: Point,
    ) -> Self {
        Self {
            pixmap,
            engine: Some(engine),
            clips: Vec::new(),
            saves: Vec::new(),
            scale,
            offset,
            layers: Vec::new(),
        }
    }

    /// 纯色 paint（stroke/line 用；渐变在 fill 路径单独处理）。
    fn sk_paint(p: &Paint) -> SkPaint<'static> {
        let mut sp = SkPaint::default();
        sp.set_color(to_sk_color(p.color));
        sp.anti_alias = p.anti_alias;
        sp
    }

    /// fill 类 paint：有 gradient 时按 (x,y,w,h) 逻辑矩形构造渐变 shader，
    /// 坐标交由 self.tf() 统一缩放/平移（与 path 同一变换空间）。无 gradient 退纯色。
    fn fill_paint(p: &Paint, x: f32, y: f32, w: f32, h: f32) -> SkPaint<'static> {
        let mut sp = SkPaint::default();
        match p.gradient.as_ref().and_then(|g| sk_shader(g, x, y, w, h)) {
            Some(s) => sp.shader = s,
            None => sp.set_color(to_sk_color(p.color)),
        }
        sp.anti_alias = p.anti_alias;
        sp
    }

    /// 在当前绘制目标（栈顶离屏层，或主缓冲）上填充路径，带栈顶裁剪 mask。
    fn fill_path_on_target(&mut self, path: &tiny_skia::Path, sp: &SkPaint, tf: Transform) {
        let mask = self.clips.last().map(|c| &c.mask);
        match self.layers.last_mut() {
            Some(l) => l.pixmap.fill_path(path, sp, FillRule::Winding, tf, mask),
            None => self.pixmap.fill_path(path, sp, FillRule::Winding, tf, mask),
        };
    }

    /// 当前绘制目标缓冲（栈顶离屏层，或主缓冲）。仅用于无 self.clips/self.engine
    /// 并发借用的场景（draw_image 自带局部 mask）；其余处内联 match 以满足借用拆分。
    fn target_pixmap(&mut self) -> &mut Pixmap {
        match self.layers.last_mut() {
            Some(l) => &mut l.pixmap,
            None => self.pixmap,
        }
    }

    /// 在当前绘制目标上描边路径，带栈顶裁剪 mask。
    fn stroke_path_on_target(
        &mut self,
        path: &tiny_skia::Path,
        sp: &SkPaint,
        stroke: &Stroke,
        tf: Transform,
    ) {
        let mask = self.clips.last().map(|c| &c.mask);
        match self.layers.last_mut() {
            Some(l) => l.pixmap.stroke_path(path, sp, stroke, tf, mask),
            None => self.pixmap.stroke_path(path, sp, stroke, tf, mask),
        };
    }

    /// 纯色轴对齐矩形的快路径：跳过路径光栅化，直接按行写像素。
    ///
    /// tiny-skia 只对**不透明纯色**有 memset 级快路；一旦半透明就落进通用 raster
    /// pipeline（每像素转 f32 过一遍 stage 链）。实测 1920×1080 全屏填充：不透明
    /// 0.22ms，半透明 3.94ms——同样的 source-over 直接在整数域按行做只要 0.36ms。
    /// 而大面积半透明叠层（RoleAlpha 淡底、遮罩层、卡片底）恰是 UI 上最常见的填充，
    /// 故单独特化。不透明一支同样走这里：省掉建路径与扫描线的固定开销。
    ///
    /// 能走快路的前提是**物理边界落在整数像素上**——那时矩形没有抗锯齿边，整行都是
    /// 同一个值，才可以整段写。`align_to_device` 已把逻辑坐标对齐到 1/scale 网格，
    /// 这里再校验一次；对不上就返回 `false`，由调用方落回通用路径。宁可慢，也不能
    /// 画出与通用路径不同的边缘。
    ///
    /// 返回 `true` 表示本次填充已完成（含「被裁剪成空、无需落笔」）。
    ///
    /// `radius` 为逻辑圆角半径，0 即直角。圆角带内逐像素按到圆心的距离求覆盖率做
    /// 抗锯齿，其余部分整行写——真实界面里圆角带只占极小面积（`r=10` 时四角合计约
    /// 400 像素），而通用路径要为这点弧线把**整个**矩形拖进扫描线光栅 + mask 采样：
    /// 实测一张 1884×412 的不透明圆角卡片要 20.2ms（26ns/像素），而全屏纯色填充只要
    /// 0.1ns/像素。这条快路针对的正是这个组合。
    // 用 chunks_exact_mut 而非 as_chunks_mut：后者要 Rust 1.88，而本 crate 已发布到
    // crates.io 且未声明 rust-version，换过去会让老工具链的下游直接编译失败。两者
    // 生成的代码等价。
    #[allow(clippy::chunks_exact_to_as_chunks)]
    #[allow(clippy::too_many_arguments)]
    fn fast_fill_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        anti_alias: bool,
        color: Color,
    ) -> bool {
        let s = self.scale;
        // 非有限坐标必须挡在门外。EPS 那道闸门对它们是**失效**的：w 为无穷时
        // 「差值取整再比较」得到 NaN，而 NaN 与 EPS 的任何比较都是 false——闸门放行，
        // 无穷取整再饱和成 i32::MAX，于是一路写到缓冲右边缘。通用路径这时什么都不画
        // （tiny-skia 的 Rect 构造对非有限值返回 None），两者行为相反：上游一个除零
        // 原本表现为「这块没画出来」，会变成「大片被这个颜色刷掉」。
        // NaN 那一路本就安全：NaN 转 i32 得 0，使 x0 >= x1，不落笔。
        // is_finite 必须排在比较之前：NaN 与任何数比较都是 false，先比大小会把它放行。
        if s <= 0.0
            || !x.is_finite()
            || !y.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || !radius.is_finite()
            || w <= 0.0
            || h <= 0.0
            || radius < 0.0
        {
            return false;
        }
        let (ox, oy) = (self.offset.x as f32, self.offset.y as f32);
        let fx0 = (x - ox) * s;
        let fy0 = (y - oy) * s;
        let fx1 = (x + w - ox) * s;
        let fy1 = (y + h - oy) * s;
        // 容差取 0.01 物理像素：align_to_device 的浮点往返只会带来远小于此的误差，
        // 而真正的亚像素边界（非 25% 倍数缩放等）会明显超出，从而落回通用路径。
        const EPS: f32 = 0.01;
        if (fx0 - fx0.round()).abs() > EPS
            || (fy0 - fy0.round()).abs() > EPS
            || (fx1 - fx1.round()).abs() > EPS
            || (fy1 - fy1.round()).abs() > EPS
        {
            return false;
        }
        let (mut x0, mut y0) = (fx0.round() as i32, fy0.round() as i32);
        let (mut x1, mut y1) = (fx1.round() as i32, fy1.round() as i32);
        // 圆角几何锚在**未裁剪**的矩形上：裁剪只决定写哪些像素，不改变形状。若拿裁剪后
        // 的边界去算圆心，被滚动容器切到一半的卡片就会在切口处冒出一个本不存在的圆角。
        let (rx0, ry0, rx1, ry1) = (x0, y0, x1, y1);
        let pr = (radius * s)
            .min((rx1 - rx0) as f32 * 0.5)
            .min((ry1 - ry0) as f32 * 0.5)
            .max(0.0);
        // 裁剪求交：没有圆角裁剪、或落笔范围不碰圆角四角区时，`Clip.rect` 已精确表达
        // 裁剪范围——快路无需读 mask。碰到四角区就交回读 mask 的通用路径（见 `Clip`）。
        if let Some(c) = self.clips.last() {
            if !c.zones.is_empty() {
                let logical = Rect::new(
                    x.floor() as i32,
                    y.floor() as i32,
                    (x + w).ceil() as i32 - x.floor() as i32,
                    (y + h).ceil() as i32 - y.floor() as i32,
                );
                if !c.rect_exact_in(logical) {
                    return false;
                }
            }
            let pc = c.rect.offset(-self.offset.x, -self.offset.y).scaled(s);
            x0 = x0.max(pc.x);
            y0 = y0.max(pc.y);
            // 饱和加：Rect::scaled 的 f32→i32 是饱和转换，极端输入下 pc.x 可能已是
            // i32::MAX，裸加会在 debug 档 panic。当前所有 clip_rect 调用方传的都是
            // 有界的控件矩形，够不着这里；但通用路径那侧走 mask，根本没有这个算式。
            x1 = x1.min(pc.x.saturating_add(pc.w));
            y1 = y1.min(pc.y.saturating_add(pc.h));
        }
        let target = self.target_pixmap();
        let (pw, ph) = (target.width() as i32, target.height() as i32);
        x0 = x0.max(0);
        y0 = y0.max(0);
        x1 = x1.min(pw);
        y1 = y1.min(ph);
        if x0 >= x1 || y0 >= y1 || color.a == 0 {
            return true;
        }
        // Pixmap 存**预乘** RGBA8，故源色先预乘再参与合成。
        let a = color.a as u32;
        let src = [
            mul255(color.r as u32, a) as u8,
            mul255(color.g as u32, a) as u8,
            mul255(color.b as u32, a) as u8,
            color.a,
        ];
        let stride = pw as usize * 4;
        let (lo, hi) = (x0 as usize * 4, x1 as usize * 4);
        let data = target.data_mut();
        // 圆角带的四条边界（物理、含 0.5 像素中心偏移的比较基准）。直段行落在
        // [top, bot] 之间，整行同值；圆角行只有左右各 pr 宽需要逐像素。
        let (top, bot) = (ry0 as f32 + pr, ry1 as f32 - pr);
        let (left, right) = (rx0 as f32 + pr, rx1 as f32 - pr);
        for y in y0..y1 {
            let base = y as usize * stride;
            let fy = y as f32 + 0.5;
            let ccy = if fy < top {
                Some(top)
            } else if fy > bot {
                Some(bot)
            } else {
                None
            };
            let Some(ccy) = ccy else {
                // 直段：整行同值，走整段写。
                if color.a == 255 {
                    for p in data[base + lo..base + hi].chunks_exact_mut(4) {
                        p.copy_from_slice(&src);
                    }
                } else {
                    let ia = 255 - a;
                    for p in data[base + lo..base + hi].chunks_exact_mut(4) {
                        p[0] = src[0] + mul255(p[0] as u32, ia) as u8;
                        p[1] = src[1] + mul255(p[1] as u32, ia) as u8;
                        p[2] = src[2] + mul255(p[2] as u32, ia) as u8;
                        p[3] = src[3] + mul255(p[3] as u32, ia) as u8;
                    }
                }
                continue;
            };
            // 圆角行的中段（左右圆心之间）覆盖率恒为 1，和直段一样可以整段写。不拆出来
            // 的话，一张 1884×412、r=10 的卡片会有约 2×10×1864 ≈ 3.7 万个满覆盖像素
            // 白白走逐像素分支 + 四次乘法——而这条快路的全部理由就是常数因子。
            //
            // 满覆盖的条件是 left <= x+0.5 <= right，即 x ∈ [ceil(left-0.5), floor(right-0.5)]。
            let mid0 = (left - 0.5).ceil().max(x0 as f32) as i32;
            let mid1 = ((right - 0.5).floor() + 1.0).min(x1 as f32) as i32;
            if mid1 > mid0 {
                let (mlo, mhi) = (mid0 as usize * 4, mid1 as usize * 4);
                if color.a == 255 {
                    for p in data[base + mlo..base + mhi].chunks_exact_mut(4) {
                        p.copy_from_slice(&src);
                    }
                } else {
                    let ia = 255 - a;
                    for p in data[base + mlo..base + mhi].chunks_exact_mut(4) {
                        p[0] = src[0] + mul255(p[0] as u32, ia) as u8;
                        p[1] = src[1] + mul255(p[1] as u32, ia) as u8;
                        p[2] = src[2] + mul255(p[2] as u32, ia) as u8;
                        p[3] = src[3] + mul255(p[3] as u32, ia) as u8;
                    }
                }
            }
            // 两侧的圆角带：按到所属圆心的距离求覆盖率。
            for x in x0..x1 {
                // 中段已整段写过，跳过。
                if x >= mid0 && x < mid1 {
                    continue;
                }
                let fx = x as f32 + 0.5;
                let ccx = if fx < left {
                    Some(left)
                } else if fx > right {
                    Some(right)
                } else {
                    None
                };
                let cov = match ccx {
                    None => 255,
                    // 关掉抗锯齿时按像素中心是否落在圆内硬判定，与通用路径的非 AA
                    // 光栅同口径。这条语义在 GPU 后端已被
                    // `anti_alias_off_has_no_transition_band` 测成契约（边界上非背景
                    // 即图元色），软件后端不能自作主张给它加一条过渡带。
                    Some(ccx) if !anti_alias => {
                        let (dx, dy) = (fx - ccx, fy - ccy);
                        if dx * dx + dy * dy <= pr * pr {
                            255
                        } else {
                            0
                        }
                    }
                    Some(ccx) => {
                        // 4×4 超采样求覆盖率。先前用 `pr + 0.5 - d` 的线性近似，在弧线
                        // 45° 附近会偏出十几个色阶（实测与通用路径最大差 17）——弧在一个
                        // 像素尺度上并不够直。超采样把误差压回 ±1 量级，代价是每个边缘
                        // 像素 16 次平方比较，而圆角带本身只有四角那点面积。
                        let mut hit = 0u32;
                        for sy in 0..4 {
                            let py = fy - 0.5 + (sy as f32 + 0.5) * 0.25 - ccy;
                            for sx in 0..4 {
                                let px = fx - 0.5 + (sx as f32 + 0.5) * 0.25 - ccx;
                                if px * px + py * py <= pr * pr {
                                    hit += 1;
                                }
                            }
                        }
                        hit * 255 / 16
                    }
                };
                // 有效 alpha = 源 alpha × 覆盖率；为 0 的像素在圆角外，不落笔。
                let sa = if cov == 255 { a } else { mul255(a, cov) };
                if sa == 0 {
                    continue;
                }
                let off = base + x as usize * 4;
                let p = &mut data[off..off + 4];
                if sa == 255 {
                    p.copy_from_slice(&[color.r, color.g, color.b, 255]);
                } else {
                    let ia = 255 - sa;
                    p[0] = mul255(color.r as u32, sa) as u8 + mul255(p[0] as u32, ia) as u8;
                    p[1] = mul255(color.g as u32, sa) as u8 + mul255(p[1] as u32, ia) as u8;
                    p[2] = mul255(color.b as u32, sa) as u8 + mul255(p[2] as u32, ia) as u8;
                    p[3] = sa as u8 + mul255(p[3] as u32, ia) as u8;
                }
            }
        }
        true
    }

    /// 当前绘制目标（栈顶离屏层，或主缓冲）的物理尺寸。
    fn target_size(&self) -> (u32, u32) {
        match self.layers.last() {
            Some(l) => (l.pixmap.width(), l.pixmap.height()),
            None => (self.pixmap.width(), self.pixmap.height()),
        }
    }

    /// 当前绘制目标覆盖的世界范围（逻辑）。
    fn target_world(&self) -> Rect {
        let s = if self.scale > 0.0 { self.scale } else { 1.0 };
        let (w, h) = self.target_size();
        Rect::new(
            self.offset.x,
            self.offset.y,
            (w as f32 / s).ceil() as i32,
            (h as f32 / s).ceil() as i32,
        )
    }

    /// 逻辑→物理变换：缩放后平移 -offset（物理像素），把世界坐标映射进子 pixmap。
    fn tf(&self) -> Transform {
        Transform::from_scale(self.scale, self.scale).post_translate(
            -self.offset.x as f32 * self.scale,
            -self.offset.y as f32 * self.scale,
        )
    }
}

impl Canvas for SkiaCanvas<'_> {
    fn dpi_scale(&self) -> f32 {
        self.scale
    }

    /// 子 pixmap 覆盖的世界范围。全窗帧即整窗（等于不剔除），局部帧就是那块脏区。
    ///
    /// 向外各放一像素：物理→逻辑的除法有取整误差，压边的图元不能因为算窄了被丢掉。
    fn cull_rect(&self) -> Option<Rect> {
        Some(self.target_world().inflate(1))
    }

    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, paint: &Paint) {
        self.fill_round_rect(x, y, w, h, 0.0, paint);
    }

    fn fill_round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, paint: &Paint) {
        let _g = super::prof::scope(super::prof::FILL);
        // 对齐物理像素整数坐标，**与 `stroke_round_rect` 用同一套公式**。
        //
        // 缺了这一步的症状：描边那侧早就对齐了（见其注释），填充这侧却按原始亚像素坐标
        // 走，于是 125% / 150% 这类非整数 DPI 下，同一个矩形的底色边界与它的边框错开半个
        // 物理像素——看起来就是「圆角的边框有点偏」。两者必须同源，单独对齐一侧只会把
        // 错位从「都糊」变成「错开」。
        //
        // 对无边框的填充同样是改善：边界落在整数像素上，不再有一列半透明的抗锯齿边。
        let (x, y, w, h) = crate::render::align_to_device(x, y, w, h, self.scale);
        // 纯色（含圆角）走特化快路，见 `fast_fill_rect`。渐变仍交通用路径：每像素都要
        // 算 shader，不是「整行同值」，特化占不到便宜。
        if paint.gradient.is_none()
            && self.fast_fill_rect(x, y, w, h, radius, paint.anti_alias, paint.color)
        {
            return;
        }
        if let Some(path) = rounded_rect_path(x, y, w, h, radius) {
            let sp = Self::fill_paint(paint, x, y, w, h);
            let tf = self.tf();
            self.fill_path_on_target(&path, &sp, tf);
        }
    }

    fn stroke_round_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        width: f32,
        paint: &Paint,
    ) {
        let _g = super::prof::scope(super::prof::STROKE);
        // 对齐物理像素整数坐标（与 D2DCanvas::stroke_round_rect 同源）：矩形四边乘以 scale
        // 取整后还原，使描边中心（边 + half_width）在物理坐标上落在半像素（n+0.5），描边两侧
        // 各 0.5px 恰好覆盖完整一列物理像素，消除非整数 DPI（125%/150%/175% 等）下的亚像素
        // 抗锯齿模糊。tf() 的局部重绘 offset 已按 4 逻辑像素网格对齐（offset×scale 为整数），
        // 故此处对齐逻辑坐标后经变换仍落在物理整数。
        let (x, y, w, h) = crate::render::align_to_device(x, y, w, h, self.scale);
        // 线宽也取整数个物理像素，否则 150% 下 1px 边框是一实一虚两行
        let width = crate::render::align_stroke_width(width, self.scale);

        let width = width.min(w / 2.0).min(h / 2.0).max(0.0);
        let half = width / 2.0;
        if let Some(path) = rounded_rect_path(
            x + half,
            y + half,
            w - width,
            h - width,
            (radius - half).max(0.0),
        ) {
            let sp = Self::sk_paint(paint);
            let stroke = Stroke {
                width,
                ..Default::default()
            };
            let tf = self.tf();
            self.stroke_path_on_target(&path, &sp, &stroke, tf);
        }
    }

    fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, paint: &Paint) {
        let _g = super::prof::scope(super::prof::STROKE);
        // 横竖线对齐物理像素（三个后端同一份公式，见 `align_line`）
        let (x0, y0, x1, y1, width) = crate::render::align_line(x0, y0, x1, y1, width, self.scale);
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.line_to(x1, y1);
        if let Some(path) = pb.finish() {
            let sp = Self::sk_paint(paint);
            let stroke = Stroke {
                width,
                line_cap: LineCap::Butt,
                ..Default::default()
            };
            let tf = self.tf();
            self.stroke_path_on_target(&path, &sp, &stroke, tf);
        }
    }

    fn draw_polyline(&mut self, pts: &[(f32, f32)], width: f32, paint: &Paint) {
        if pts.len() < 2 {
            return;
        }
        let _g = super::prof::scope(super::prof::STROKE);
        let mut pb = PathBuilder::new();
        pb.move_to(pts[0].0, pts[0].1);
        for &(x, y) in &pts[1..] {
            pb.line_to(x, y);
        }
        if let Some(path) = pb.finish() {
            let sp = Self::sk_paint(paint);
            // 端头保持平头（与 `draw_line` 一致，换成圆头会改变既有图形的外观）。
            // 拐点用 **round** 而非 tiny-skia 默认的 miter：默认实现补的那个圆点
            // 恰好就是 round join 的定义域，两边取同一种连接，软件路径与 D2D/wgpu
            // 才画得出同一个形状。笔宽 2px 的对勾上，round 与 miter 的差别不足半像素。
            let stroke = Stroke {
                width,
                line_cap: LineCap::Butt,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            let tf = self.tf();
            self.stroke_path_on_target(&path, &sp, &stroke, tf);
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, paint: &Paint) {
        let _g = super::prof::scope(super::prof::FILL);
        if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
            let sp = Self::fill_paint(paint, cx - r, cy - r, 2.0 * r, 2.0 * r);
            let tf = self.tf();
            self.fill_path_on_target(&path, &sp, tf);
        }
    }

    fn fill_polygon(&mut self, contours: &[&[(f32, f32)]], paint: &Paint) {
        let _g = super::prof::scope(super::prof::FILL);
        let mut pb = PathBuilder::new();
        for c in contours.iter().filter(|c| c.len() >= 3) {
            pb.move_to(c[0].0, c[0].1);
            for &(x, y) in &c[1..] {
                pb.line_to(x, y);
            }
            pb.close();
        }
        let Some(path) = pb.finish() else {
            return;
        };
        // 渐变包围盒取整条路径的外接矩形（与圆、圆角矩形同一约定）。
        let b = path.bounds();
        let sp = Self::fill_paint(paint, b.left(), b.top(), b.width(), b.height());
        let tf = self.tf();
        self.fill_path_on_target(&path, &sp, tf);
    }

    fn draw_shadow(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        blur: f32,
        color: Color,
    ) {
        let _g = super::prof::scope(super::prof::SHADOW);
        if color.a == 0 || w <= 0.0 || h <= 0.0 || shadows_disabled() {
            return;
        }
        let s = self.scale;
        // 逻辑→物理（含局部重绘 offset）。
        let px = (x - self.offset.x as f32) * s;
        let py = (y - self.offset.y as f32) * s;
        let pw = w * s;
        let ph = h * s;
        let pr = (radius * s).max(0.0);
        let pblur = (blur * s).max(0.0);
        // 3 趟 box-blur（见 `box_blur`）**每趟各扩散 pblur**，总扩散 3×pblur——余量必须给足这么多。
        //
        // ★ 曾按 2× 留余量（注释写着"实际可见扩散约 1.5×半径"），那是把单趟当成了全部：
        //   模糊尾部在 pixmap 边界处被硬截断，阴影最外圈留下一道直角硬边。半径越大越明显，
        //   在远程桌面下尤其扎眼——RDP 强制走本软后端（见 platform/win32/mod.rs 的后端选择，
        //   flip-model swapchain 在远程会话不可用），而有损压缩会把这道本就突兀的边缘糊成块。
        let margin = (pblur * 3.0).ceil() as i32 + 1;
        let tw = (pw.ceil() as i32 + 2 * margin).max(1);
        let th = (ph.ceil() as i32 + 2 * margin).max(1);
        // 体量保护：超大投影直接跳过（避免离屏分配爆炸）。
        if tw > 8192 || th > 8192 {
            return;
        }
        // 取/建缓存的模糊阴影（位置无关）：避免每帧重复 box-blur，且直接从缓存合成（不 clone，
        // 省去每帧 memcpy）。借用拆分：src 借缓存、mask 借 self.clips、目标借 self.layers/pixmap，
        // 分属不同对象/字段，可并存。
        let color_key = ((color.r as u32) << 24)
            | ((color.g as u32) << 16)
            | ((color.b as u32) << 8)
            | color.a as u32;
        let key = (tw, th, pr.round() as i32, pblur.round() as i32, color_key);
        // 合成到主缓冲：左上角对齐投影矩形外扩 margin 处；受当前裁剪 mask 约束（滚动视口）。
        let dx = px.floor() as i32 - margin;
        let dy = py.floor() as i32 - margin;
        // 性能：阴影物理边界完全落在当前裁剪矩形内时，mask 裁不掉任何东西——跳过带 mask 的
        // 慢合成路径（大阴影 + 全窗 mask 的逐像素采样是卡顿主因），仅在跨裁剪边界时才用 mask。
        let shadow_inside = match self.clips.last() {
            // 圆角裁剪下 mask 不再是矩形，矩形判据失效，一律走带 mask 的合成。
            Some(c) if !c.zones.is_empty() => false,
            Some(c) => {
                let cr = c
                    .rect
                    .offset(-self.offset.x, -self.offset.y)
                    .scaled(self.scale);
                dx >= cr.x && dy >= cr.y && dx + tw <= cr.x + cr.w && dy + th <= cr.y + cr.h
            }
            None => true,
        };
        SHADOW_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            // 防无界增长：不同尺寸有限，超阈值整体清空重建。
            if cache.len() > 128 {
                cache.clear();
            }
            let src = cache
                .entry(key)
                .or_insert_with(|| build_shadow_pixmap(tw, th, margin, pw, ph, pr, pblur, color));
            let mask = if shadow_inside {
                None
            } else {
                self.clips.last().map(|c| &c.mask)
            };
            let pp = PixmapPaint::default();
            match self.layers.last_mut() {
                Some(l) => {
                    l.pixmap
                        .draw_pixmap(dx, dy, src.as_ref(), &pp, Transform::identity(), mask)
                }
                None => {
                    self.pixmap
                        .draw_pixmap(dx, dy, src.as_ref(), &pp, Transform::identity(), mask)
                }
            };
        });
    }

    fn draw_image(&mut self, img: &Image, dst: Rect, fit: Fit, radius: f32, opacity: f32) {
        let _g = super::prof::scope(super::prof::IMAGE);
        let opacity = opacity.clamp(0.0, 1.0);
        if opacity <= 0.0 {
            return;
        }
        // 逻辑 dst → 物理像素（与图形/裁剪同源的边界取整）；局部重绘减 offset 落入子 pixmap。
        let pdst = dst
            .offset(-self.offset.x, -self.offset.y)
            .scaled(self.scale);
        if pdst.is_empty() {
            return;
        }
        let (iw, ih) = (img.width() as f32, img.height() as f32);
        if iw <= 0.0 || ih <= 0.0 {
            return;
        }
        let (pw, ph) = (pdst.w as f32, pdst.h as f32);
        let (px, py) = (pdst.x as f32, pdst.y as f32);

        // 按 fit 求缩放因子与绘制原点（均在物理空间）。
        let (sx, sy) = match fit {
            Fit::Fill => (pw / iw, ph / ih),
            Fit::Contain => {
                let s = (pw / iw).min(ph / ih);
                (s, s)
            }
            Fit::Cover => {
                let s = (pw / iw).max(ph / ih);
                (s, s)
            }
            // 1 图片像素 = 1 逻辑 dp → 物理为 ×scale。
            Fit::None => (self.scale, self.scale),
            // 1 图片像素 = 1 物理 px：恒等缩放 + 整数落点 → 纯 blit，无插值。
            Fit::Physical => (1.0, 1.0),
        };
        let (mut sx, mut sy) = (sx, sy);
        let (mut dw, mut dh) = (iw * sx, ih * sy);
        // 物理尺寸与源图相差不足 1 像素时吸附为 1:1：DPI 感知的矢量图标经此走上纯
        // blit 路径，不再被双线性重采样摊糊；`scaled()` 四边各自 round 带来的 ±1
        // 误差也在此吸收（否则细描边会被 0.97 倍这种"几乎 1:1"的缩放糊掉）。
        if (dw - iw).abs() < 1.0 && (dh - ih).abs() < 1.0 {
            sx = 1.0;
            sy = 1.0;
            dw = iw;
            dh = ih;
        }
        // 在 dst 框内居中（Cover/None 的溢出由裁剪 mask 收口）。落点取整到物理像素：
        // 尺寸对上了但平移带半像素，双线性同样会把 1:1 的图糊掉。
        // 半数往 +∞（见 Rect::scaled）：px/py 已减去局部帧原点，可能为负。
        let tx = crate::geometry::round_half_up(px + (pw - dw) / 2.0) as f32;
        let ty = crate::geometry::round_half_up(py + (ph - dh) / 2.0) as f32;
        let transform = Transform::from_scale(sx, sy).post_translate(tx, ty);

        // 裁剪 mask：dst 圆角矩形 ∩ 当前裁剪区。radius<=0 时退化为矩形。
        //
        // 注意这块 mask 仍是**整幅窗口**大小（tiny-skia 要求 mask 与目标同尺寸），
        // 1920×1080 下每张图 2MB 的分配 + 清零。也就是说本函数整体仍是 O(窗口)，
        // 下面消掉的只是「逐像素求交」那一项；真要根治得把图先画进 dst 大小的临时
        // pixmap 再合成，或复用一块按帧复位的 mask。
        let (mw, mh) = self.target_size();
        let Some(mut mask) = Mask::new(mw, mh) else {
            return;
        };
        let pr = (radius * self.scale).min(pw / 2.0).min(ph / 2.0).max(0.0);
        let Some(path) = rounded_rect_path(px, py, pw, ph, pr) else {
            return;
        };
        mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
        // 与当前裁剪矩形求交（滚动视口等）；当前裁剪皆为矩形（见 `Clip` 的不变量）。
        //
        // **不能用 `Mask::intersect_path`**：那是整幅 mask 的操作，成本只与窗口大小有关、
        // 与图片大小无关——1920×1080 下实测 2.2ms/次，占单张图片绘制的 83%，而真正的
        // 像素搬运只要 0.36ms。一个图片 tab 里 17 张小图就是 37ms 白付，窗口拖得越大越卡。
        //
        // 这里利用一个性质把**这一项**降到 O(dst)：`fill_path` 之后 mask **只有 dst 那一块
        // 非零**，其余恒为 0，而 0 与任何东西求交还是 0。于是只需在 dst 区域内把裁剪矩形
        // 之外的像素清零；dst 整个落在裁剪区内时（最常见）更是一点都不用动。
        //
        // 「非零区 ⊆ dst」为何是硬保证、而不是碰巧：`rounded_rect_path` 的点集严格落在
        // `[x,x+w]×[y,y+h]` 闭包内（四段直线加四段 cubic，控制点都是边界 ± r、± k，
        // 贝塞尔的凸包性质保证曲线也不越界），**而 `px/py/pw/ph` 来自 `pdst` 这个 i32
        // 矩形、恒为整数**——路径边界压在整数像素栅格上时，抗锯齿扫描线对格外像素的
        // 覆盖率恒为 0，不存在「AA 边溢出一圈」。承重的是后半句：哪天有人把 `pdst` 改成
        // 浮点、或给这条路径加 stroke，前提就静默失效，症状是图片边缘越界一像素盖在
        // 容器边框上，没人会联想到这里。`image_ink_never_escapes_dst` 钉的就是这条。
        //
        // 顺带：旧的 `intersect_path` 那条路上，`Rect::from_xywh` 或 `finish()` 返回
        // `None` 时会**静默地整个不裁剪**；新写法没有这两个逃逸口，更严。
        if let Some(c) = self.clips.last() {
            let cr = c
                .rect
                .offset(-self.offset.x, -self.offset.y)
                .scaled(self.scale);
            if cr.is_empty() {
                return;
            }
            let (cx0, cy0) = (cr.x, cr.y);
            let (cx1, cy1) = (cr.x + cr.w, cr.y + cr.h);
            // mask 非零区域 = dst 矩形（圆角只会让它更小），钳进 mask 边界。
            let bx0 = pdst.x.max(0);
            let by0 = pdst.y.max(0);
            let bx1 = (pdst.x + pdst.w).min(mw as i32);
            let by1 = (pdst.y + pdst.h).min(mh as i32);
            let fully_inside = cx0 <= bx0 && cy0 <= by0 && cx1 >= bx1 && cy1 >= by1;
            // `bx1 > bx0 && by1 > by0` 不只是省事的短路：dst 完全落在缓冲之外时
            // （`pdst.x` 超过 `mw`）会得到 `bx0 > bx1`，而 `i32::clamp` 在 min > max 时
            // **panic**。少了这个守卫，下面那两行 clamp 会直接崩。
            if !fully_inside && bx1 > bx0 && by1 > by0 {
                let stride = mw as usize;
                let data = mask.data_mut();
                for y in by0..by1 {
                    let row = y as usize * stride;
                    if y < cy0 || y >= cy1 {
                        // 整行都在裁剪区外。
                        data[row + bx0 as usize..row + bx1 as usize].fill(0);
                        continue;
                    }
                    // 行内左右两侧超出裁剪区的部分。
                    let l = cx0.clamp(bx0, bx1);
                    data[row + bx0 as usize..row + l as usize].fill(0);
                    let r = cx1.clamp(bx0, bx1);
                    data[row + r as usize..row + bx1 as usize].fill(0);
                }
            }
            // 圆角裁剪：dst 碰到四角区时，dst 范围内再乘上裁剪 mask（仍是 O(dst)）。
            if !c.rect_exact_in(dst) && bx1 > bx0 && by1 > by0 {
                let stride = mw as usize;
                let clip = c.mask.data();
                let data = mask.data_mut();
                for y in by0..by1 {
                    let row = y as usize * stride;
                    for i in row + bx0 as usize..row + bx1 as usize {
                        data[i] = mul255(data[i] as u32, clip[i] as u32) as u8;
                    }
                }
            }
        }

        let paint = PixmapPaint {
            opacity,
            quality: FilterQuality::Bilinear,
            ..Default::default()
        };
        let img_ref = img.pixmap();
        self.target_pixmap()
            .draw_pixmap(0, 0, img_ref.as_ref(), &paint, transform, Some(&mask));
    }

    fn draw_text(
        &mut self,
        text: &str,
        rect: Rect,
        color: Color,
        align: Align,
        ts: &crate::text::TextStyle,
    ) {
        let _g = super::prof::scope(super::prof::TEXT);
        // 传逻辑 rect/size/clip；引擎内部持有 scale 自行物理化（与 measure 同源）。
        // 局部重绘时减去 offset（逻辑），使引擎物理化后落入子 pixmap（×scale 与图元同源）。
        let off = self.offset;
        let rect = rect.offset(-off.x, -off.y);
        // 剔除：字形可能范围与（子）pixmap 边界无交集则跳过引擎排版（局部重绘省去离屏文字的
        // COM 开销）。不能只看 rect——装不下时字会向下溢出 rect，见 `text_cull_rect`；
        // 再留 4 物理 px 兜字形出挑与取整（GPU 后端同一余量，剔除对象是 clip 而非 pixmap）。
        let (tw, th) = self.target_size();
        let bounds = Rect::new(0, 0, tw as i32, th as i32);
        if super::text_cull_rect(rect, ts)
            .scaled(self.scale)
            .inflate(4)
            .intersect(&bounds)
            .is_empty()
        {
            return;
        }
        let clip = self.clips.last().map(|c| c.rect.offset(-off.x, -off.y));
        // 绘制目标：栈顶离屏层或主缓冲（与 engine 借用分属不同字段，可并存）。
        let target: &mut Pixmap = match self.layers.last_mut() {
            Some(l) => &mut l.pixmap,
            None => self.pixmap,
        };
        if let Some(engine) = self.engine.as_deref_mut() {
            engine.draw(target, text, rect, color, align, ts, clip);
        }
    }

    fn measure_text(&mut self, text: &str, ts: &crate::text::TextStyle) -> crate::geometry::Size {
        // 逻辑入参；引擎内部物理测量后 /scale 回逻辑，与正文绘制度量同源。
        match self.engine.as_deref_mut() {
            Some(engine) => engine.measure(text, ts, None),
            None => crate::geometry::Size::new(
                (text.chars().count() as f32 * ts.size * 0.6).ceil() as i32,
                ts.line_height_px().unwrap_or(ts.size).ceil() as i32,
            ),
        }
    }

    fn text_advance(&mut self, text: &str, ts: &crate::text::TextStyle) -> f32 {
        match self.engine.as_deref_mut() {
            Some(engine) => engine.advance(text, ts),
            // 无引擎：与上面 measure_text 的等宽近似同源，不取整。
            None => text.chars().count() as f32 * ts.size * 0.6,
        }
    }

    fn text_line_metrics(
        &mut self,
        text: &str,
        ts: &crate::text::TextStyle,
    ) -> crate::text::LineMetrics {
        // 有引擎时取精确基线；无引擎沿用 trait 默认的 0.8 近似（与 Null 测量一致）。
        match self.engine.as_deref_mut() {
            Some(engine) => engine.line_metrics(text, ts),
            None => {
                let h = ts.line_height_px().unwrap_or(ts.size);
                crate::text::LineMetrics {
                    ascent: h * 0.8,
                    descent: h * 0.2,
                }
            }
        }
    }

    fn measure_text_wrapped(
        &mut self,
        text: &str,
        ts: &crate::text::TextStyle,
        max_width: f32,
    ) -> crate::geometry::Size {
        // 与 measure_text 同源，仅多传 max_width 触发引擎按宽度换行。
        match self.engine.as_deref_mut() {
            Some(engine) => engine.measure(text, ts, Some(max_width)),
            None => {
                // 无引擎的粗略估算：按等宽字符估算每行字数换行，行高按行数累加。
                let per_line = ((max_width / (ts.size * 0.6)).floor() as usize).max(1);
                let chars = text.chars().count().max(1);
                let lines = chars.div_ceil(per_line).max(1);
                let line_h = ts.line_height_px().unwrap_or(ts.size);
                crate::geometry::Size::new(
                    max_width.ceil() as i32,
                    (line_h.ceil() as i32) * lines as i32,
                )
            }
        }
    }

    fn push_layer(&mut self, opacity: f32) {
        let all = self.target_world();
        self.push_layer_in(opacity, all);
    }

    /// 子缓冲只开 `bounds ∩ 当前目标 ∩ 当前裁剪` 那么大（按网格外扩）：一个菜单淡入
    /// 不必每帧分配、清零、合成一整窗的缓冲（1920×1080@150% 是 18MB）。
    fn push_layer_in(&mut self, opacity: f32, bounds: Rect) {
        let _g = super::prof::scope(super::prof::LAYER);
        // 先与裁剪求交再按网格外扩：原点必须落在网格上（否则分数缩放下合成回去要重采样），
        // 外扩出裁剪的那一圈由下面在层内重建的裁剪兜住。
        let clip = self.clips.last().map(|c| (c.rect, c.rounds.clone()));
        let raw = match clip.as_ref().map(|c| c.0) {
            Some(c) => bounds.intersect(&c),
            None => bounds,
        };
        let s = if self.scale > 0.0 { self.scale } else { 1.0 };
        let world = self.target_world();
        let mut b = if raw.is_empty() {
            raw
        } else {
            align_to_grid(raw).intersect(&world)
        };
        // 网格原点只在 25% 步进的缩放下换算成整数物理像素。110%、130% 这类缩放下层内按
        // 浮点原点平移、合成却只能落在整像素上，内容会整体偏出亚像素（淡入结束、层撤掉
        // 那一帧跳一下）——退回整窗层，原点即画布原点，与直接绘制逐像素一致。
        let off_pixel = |d: i32| {
            let p = d as f32 * s;
            (p - p.round()).abs() > 1e-3
        };
        if !b.is_empty() && (off_pixel(b.x - self.offset.x) || off_pixel(b.y - self.offset.y)) {
            // 不与裁剪求交：那会把原点又挪到裁剪的左上角。裁剪由下面在层内重建。
            b = world;
        }
        let (pw, ph) = (
            (b.w as f32 * s).round() as u32,
            (b.h as f32 * s).round() as u32,
        );
        let pixmap = (!b.is_empty()).then(|| Pixmap::new(pw, ph)).flatten();
        let empty = pixmap.is_none();
        #[cfg(test)]
        LAYER_PIXELS.with(|c| c.set(if empty { 0 } else { pw as u64 * ph as u64 }));
        let layer = Layer {
            // 范围为空或分配失败：画进 1×1 占位缓冲、出层不合成，保持栈平衡。原点不挪——
            // 挪到远处当哨兵的话，高缩放下 `(x - offset) × scale` 越过 i32 饱和，下游
            // （投影合成、文字剔除）会溢出。
            pixmap: pixmap.unwrap_or_else(|| Pixmap::new(1, 1).unwrap()),
            opacity: opacity.clamp(0.0, 1.0),
            origin: if empty {
                self.offset
            } else {
                Point::new(b.x, b.y)
            },
            prev_offset: self.offset,
            prev_clips: std::mem::take(&mut self.clips),
            saves_at_push: self.saves.len(),
            zoom: 1.0,
            pivot: (0.0, 0.0),
            empty,
        };
        self.offset = layer.origin;
        self.layers.push(layer);
        if let (Some((c, rounds)), false) = (clip, empty) {
            self.push_clip(c, rounds);
        }
    }

    fn push_layer_scaled(&mut self, opacity: f32, bounds: Rect, scale: f32, pivot: (f32, f32)) {
        let _g = super::prof::scope(super::prof::LAYER);
        self.push_layer_in(opacity, bounds);
        if let Some(l) = self.layers.last_mut() {
            l.zoom = if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            };
            l.pivot = pivot;
        }
    }

    fn pop_layer(&mut self) {
        let _g = super::prof::scope(super::prof::LAYER);
        if let Some(layer) = self.layers.pop() {
            debug_assert_eq!(
                self.saves.len(),
                layer.saves_at_push,
                "save / restore 不得跨 push_layer / pop_layer 配对：层内的 save 须在出层前 restore"
            );
            self.offset = layer.prev_offset;
            self.clips = layer.prev_clips;
            if layer.empty {
                return;
            }
            let pp = PixmapPaint {
                opacity: layer.opacity,
                ..Default::default()
            };
            // 子缓冲原点在父目标里的物理位置。网格对齐保证它在常见缩放下是整数。
            let (dx, dy) = (
                ((layer.origin.x - self.offset.x) as f32 * self.scale).round() as i32,
                ((layer.origin.y - self.offset.y) as f32 * self.scale).round() as i32,
            );
            let src = layer.pixmap;
            // 缩放合成：先放到原位，再绕支点（换算到父目标的物理坐标）缩放、双线性采样。
            // 不缩放时走整像素平移、不重采样。
            let (dx, dy, tf, pp) = if (layer.zoom - 1.0).abs() > super::ZOOM_EPS {
                let (px, py) = (
                    (layer.pivot.0 - self.offset.x as f32) * self.scale,
                    (layer.pivot.1 - self.offset.y as f32) * self.scale,
                );
                let tf = Transform::from_translate(dx as f32, dy as f32)
                    .post_translate(-px, -py)
                    .post_scale(layer.zoom, layer.zoom)
                    .post_translate(px, py);
                let pp = PixmapPaint {
                    quality: FilterQuality::Bilinear,
                    ..pp
                };
                (0, 0, tf, pp)
            } else {
                (dx, dy, Transform::identity(), pp)
            };
            match self.layers.last_mut() {
                Some(parent) => parent
                    .pixmap
                    .draw_pixmap(dx, dy, src.as_ref(), &pp, tf, None),
                None => self.pixmap.draw_pixmap(dx, dy, src.as_ref(), &pp, tf, None),
            };
        }
    }

    fn save(&mut self) {
        self.saves.push(self.clips.len());
    }

    fn restore(&mut self) {
        debug_assert!(
            self.layers
                .last()
                .is_none_or(|l| self.saves.len() > l.saves_at_push),
            "save / restore 不得跨 push_layer / pop_layer 配对：入层前的 save 须在出层后 restore"
        );
        if let Some(depth) = self.saves.pop() {
            self.clips.truncate(depth);
        }
    }

    fn clip_rect(&mut self, r: Rect) {
        let _g = super::prof::scope(super::prof::CLIP);
        // 契约：每次 clip_rect 须配一次先行的 save()，使其与 restore() 成对、
        // 仅在当前层之上叠加裁剪。否则裁剪会被 restore 遗漏而泄漏。
        debug_assert!(
            !self.saves.is_empty(),
            "clip_rect 必须在 save() 之后调用，以与 restore() 配对"
        );
        // 与当前裁剪区求交；栈内的圆角裁剪原样继承——除非新的裁剪区完全避开了四角区：
        // 那时区内 mask 与矩形同集，其下所有嵌套裁剪也只会更小，圆角可以整个丢掉，
        // 省掉每层一次整窗 `intersect_path` 并让快路恢复可用。
        let (eff, rounds) = match self.clips.last() {
            Some(c) => {
                let eff = c.rect.intersect(&r);
                let rounds = if c.rect_exact_in(eff) {
                    Vec::new()
                } else {
                    c.rounds.clone()
                };
                (eff, rounds)
            }
            None => (r, Vec::new()),
        };
        self.push_clip(eff, rounds);
    }

    fn clip_round_rect(&mut self, r: Rect, radii: crate::geometry::Corners) {
        let _g = super::prof::scope(super::prof::CLIP);
        debug_assert!(
            !self.saves.is_empty(),
            "clip_round_rect 必须在 save() 之后调用，以与 restore() 配对"
        );
        let (eff, mut rounds) = match self.clips.last() {
            Some(c) => (c.rect.intersect(&r), c.rounds.clone()),
            None => (r, Vec::new()),
        };
        // 四角全 0 就是矩形裁剪，不必付圆角 mask 与快路退化的代价。
        if radii.max() > 0.0 {
            rounds.push((r, radii));
        }
        self.push_clip(eff, rounds);
    }
}

impl SkiaCanvas<'_> {
    /// 按逻辑矩形 `eff` 为当前绘制目标造一块裁剪 mask 并入栈（不再与栈顶求交）。
    /// `rounds` 非空时 mask 再与每个圆角矩形求交（抗锯齿）。
    fn push_clip(&mut self, eff: Rect, rounds: Vec<(Rect, crate::geometry::Corners)>) {
        let (pw, ph) = self.target_size();
        if let Some(mut mask) = Mask::new(pw, ph) {
            // mask 用物理整数矩形（与文字 clip 的 rect.scaled 同源），消除取整分歧。
            // 局部重绘时减 offset（逻辑）再物理化，使 mask 落入子 pixmap。
            let to_phys = |r: Rect| r.offset(-self.offset.x, -self.offset.y).scaled(self.scale);
            let peff = to_phys(eff);
            if !peff.is_empty() {
                if let Some(rect) = tiny_skia::Rect::from_xywh(
                    peff.x as f32,
                    peff.y as f32,
                    peff.w as f32,
                    peff.h as f32,
                ) {
                    let mut pb = PathBuilder::new();
                    pb.push_rect(rect);
                    if let Some(path) = pb.finish() {
                        mask.fill_path(&path, FillRule::Winding, false, Transform::identity());
                    }
                }
                // 圆角：外框与填充同一套物理取整（`Rect::scaled`），半径按 scale 放大。
                // 这是整幅 mask 的操作（O(窗口)），只在声明了圆角裁剪的子树里发生。
                for (r, radii) in &rounds {
                    let pr = to_phys(*r);
                    let s = self.scale;
                    let k = crate::geometry::Corners::new(
                        radii.top_left * s,
                        radii.top_right * s,
                        radii.bottom_right * s,
                        radii.bottom_left * s,
                    );
                    match super::corners_rect_path(
                        pr.x as f32,
                        pr.y as f32,
                        pr.w as f32,
                        pr.h as f32,
                        k,
                    ) {
                        Some(path) => mask.intersect_path(
                            &path,
                            FillRule::Winding,
                            true,
                            Transform::identity(),
                        ),
                        // 外框退化为空：圆角区域什么都不剩。
                        None => mask.clear(),
                    }
                }
            }
            let zones = rounds
                .iter()
                .flat_map(|(r, k)| super::corner_zones(*r, *k))
                .collect();
            // clips 存逻辑矩形（intersect 在逻辑空间）。
            self.clips.push(Clip {
                rect: eff,
                mask,
                rounds,
                zones,
            });
        }
    }
}

fn to_sk_color(c: Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c.r, c.g, c.b, c.a)
}

/// `x × a / 255`（x、a 均在 0..=255），无除法。
///
/// 全定义域内与真除等价（含两端：`mul255(255,255)==255`、`mul255(x,0)==0`），
/// 供 [`SkiaCanvas::fast_fill_rect`] 的预乘与合成使用。
#[inline(always)]
fn mul255(x: u32, a: u32) -> u32 {
    let t = x * a + 128;
    (t + (t >> 8)) >> 8
}

/// 对预乘 RGBA8 像素做 3 趟可分离 box-blur（≈高斯）。半径 0 时空操作。
/// 用于浮层投影的离屏柔化；预乘空间内逐通道线性平均，足够投影用。
fn box_blur(pm: &mut Pixmap, radius: usize) {
    if radius == 0 {
        return;
    }
    let (w, h) = (pm.width() as usize, pm.height() as usize);
    if w == 0 || h == 0 {
        return;
    }
    for _ in 0..3 {
        let src = pm.data().to_vec();
        blur_h(&src, pm.data_mut(), w, h, radius);
        let src = pm.data().to_vec();
        blur_v(&src, pm.data_mut(), w, h, radius);
    }
}

/// 水平方向 box-blur（滑动窗口运行和，O(w)/行；边缘窗口收窄即边界 clamp 平均）。
fn blur_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
    for y in 0..h {
        let base = y * w;
        let mut acc = [0u32; 4];
        let mut n = 0u32;
        for xx in 0..=r.min(w - 1) {
            let i = (base + xx) * 4;
            for c in 0..4 {
                acc[c] += src[i + c] as u32;
            }
            n += 1;
        }
        for x in 0..w {
            let o = (base + x) * 4;
            for c in 0..4 {
                dst[o + c] = (acc[c] / n) as u8;
            }
            let add = x + r + 1;
            if add < w {
                let i = (base + add) * 4;
                for c in 0..4 {
                    acc[c] += src[i + c] as u32;
                }
                n += 1;
            }
            if x >= r {
                let i = (base + (x - r)) * 4;
                for c in 0..4 {
                    acc[c] -= src[i + c] as u32;
                }
                n -= 1;
            }
        }
    }
}

/// 垂直方向 box-blur（滑动窗口运行和，O(h)/列）。
fn blur_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
    for x in 0..w {
        let mut acc = [0u32; 4];
        let mut n = 0u32;
        for yy in 0..=r.min(h - 1) {
            let i = (yy * w + x) * 4;
            for c in 0..4 {
                acc[c] += src[i + c] as u32;
            }
            n += 1;
        }
        for y in 0..h {
            let o = (y * w + x) * 4;
            for c in 0..4 {
                dst[o + c] = (acc[c] / n) as u8;
            }
            let add = y + r + 1;
            if add < h {
                let i = (add * w + x) * 4;
                for c in 0..4 {
                    acc[c] += src[i + c] as u32;
                }
                n += 1;
            }
            if y >= r {
                let i = ((y - r) * w + x) * 4;
                for c in 0..4 {
                    acc[c] -= src[i + c] as u32;
                }
                n -= 1;
            }
        }
    }
}

/// 把归一化渐变映射到逻辑矩形 (x,y,w,h) 并构造 tiny-skia shader。
/// 坐标在逻辑空间构造，物理化交给 fill_path 的 self.tf()（与 path 同源）。
/// stops 不足 2 或构造失败时返回 None（调用方退回纯色）。
fn sk_shader(
    g: &crate::render::Gradient,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> Option<Shader<'static>> {
    use crate::render::Gradient;
    let sk_stops: Vec<SkStop> = g
        .stops()
        .iter()
        .map(|s| SkStop::new(s.offset.clamp(0.0, 1.0), to_sk_color(s.color)))
        .collect();
    if sk_stops.len() < 2 {
        return None;
    }
    match g {
        Gradient::Linear { start, end, .. } => {
            let p0 = SkPoint::from_xy(x + start.0 * w, y + start.1 * h);
            let p1 = SkPoint::from_xy(x + end.0 * w, y + end.1 * h);
            LinearGradient::new(p0, p1, sk_stops, SpreadMode::Pad, Transform::identity())
        }
        Gradient::Radial { center, radius, .. } => {
            let c = SkPoint::from_xy(x + center.0 * w, y + center.1 * h);
            // 半径以短边为基准（保持圆形而非随宽高拉成椭圆）。
            let r = (radius * w.min(h)).max(0.01);
            RadialGradient::new(
                c,
                0.0,
                c,
                r,
                sk_stops,
                SpreadMode::Pad,
                Transform::identity(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(pm: &Pixmap, x: u32, y: u32) -> (u8, u8, u8) {
        let p = pm.pixel(x, y).unwrap();
        (p.red(), p.green(), p.blue())
    }

    /// 正圆近似的闭合轮廓（`ccw` 决定绕向），供多边形测试挖洞用。
    fn circle_contour(cx: f32, cy: f32, r: f32, ccw: bool) -> Vec<(f32, f32)> {
        (0..64)
            .map(|i| {
                let t = i as f32 / 64.0 * std::f32::consts::TAU * if ccw { -1.0 } else { 1.0 };
                (cx + r * t.cos(), cy + r * t.sin())
            })
            .collect()
    }

    /// 白底上按 `scale` 画多边形（黑色），`rows=true` 走 trait 的逐行扫描兜底而非路径光栅化。
    fn paint_polygon(scale: f32, contours: &[&[(f32, f32)]], rows: bool) -> Pixmap {
        let n = (100.0 * scale) as u32;
        let mut pm = Pixmap::new(n, n).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        let mut eng = crate::text::NullTextEngine;
        let mut c = SkiaCanvas::with_text(&mut pm, &mut eng, scale);
        let p = Paint::fill(Color::BLACK);
        if rows {
            crate::render::fill_polygon_rows(&mut c, contours, &p);
        } else {
            c.fill_polygon(contours, &p);
        }
        pm
    }

    /// 凹多边形的凹口留空；反向内圈挖出洞；同向内圈按非零环绕仍是实心——两条实现
    /// （路径光栅化 / 逐行扫描兜底）给出同样的内外判定。
    #[test]
    fn fill_polygon_concave_holes_and_winding() {
        let ell = [
            (10.0, 10.0),
            (90.0, 10.0),
            (90.0, 90.0),
            (50.0, 90.0),
            (50.0, 50.0),
            (10.0, 50.0),
        ];
        let outer = circle_contour(50.0, 50.0, 30.0, false);
        let hole = circle_contour(50.0, 50.0, 15.0, true);
        let same = circle_contour(50.0, 50.0, 15.0, false);
        for rows in [false, true] {
            for s in [1.0f32, 1.25, 1.5] {
                let at = |pm: &Pixmap, x: f32, y: f32| px(pm, (x * s) as u32, (y * s) as u32);
                let (ink, blank) = ((0, 0, 0), (255, 255, 255));
                let pm = paint_polygon(s, &[&ell], rows);
                assert_eq!(
                    at(&pm, 70.0, 70.0),
                    ink,
                    "rows={rows} s={s}：L 形的竖臂要填"
                );
                assert_eq!(
                    at(&pm, 30.0, 30.0),
                    ink,
                    "rows={rows} s={s}：L 形的横臂要填"
                );
                assert_eq!(at(&pm, 30.0, 70.0), blank, "rows={rows} s={s}：凹口要空");
                let pm = paint_polygon(s, &[&outer, &hole], rows);
                assert_eq!(
                    at(&pm, 50.0, 50.0),
                    blank,
                    "rows={rows} s={s}：反向内圈是洞"
                );
                assert_eq!(at(&pm, 50.0, 28.0), ink, "rows={rows} s={s}：环上要填");
                let pm = paint_polygon(s, &[&outer, &same], rows);
                assert_eq!(
                    at(&pm, 50.0, 50.0),
                    ink,
                    "rows={rows} s={s}：同向内圈按非零环绕仍实心"
                );
            }
        }
    }

    /// 逐行扫描兜底在分数缩放下行与行首尾相接：内部每个物理行都是满墨，不出横纹。
    /// 线宽恰好 1 物理像素时浮点误差会让 175% 下某一行缺一丝覆盖（实测 98.8%），这条钉住
    /// 那 3% 的放宽。内部还要与路径光栅化逐像素一致。
    #[test]
    fn fill_polygon_rows_leave_no_seams_at_fractional_scale() {
        let quad = [(10.3, 10.3), (80.7, 10.3), (80.7, 80.7), (10.3, 80.7)];
        for s in [1.25f32, 1.5, 1.75] {
            let rows = paint_polygon(s, &[&quad], true);
            let path = paint_polygon(s, &[&quad], false);
            let (y0, y1) = ((10.3 * s).ceil() as u32 + 1, (80.7 * s).floor() as u32 - 1);
            let x = (45.0 * s) as u32;
            for y in y0..y1 {
                assert_eq!(px(&rows, x, y), (0, 0, 0), "s={s}：第 {y} 物理行出了缝");
                assert_eq!(
                    px(&rows, x, y),
                    px(&path, x, y),
                    "s={s}：内部与路径光栅化不一致"
                );
            }
        }
    }

    /// `with_pixel_snap` 在后端出像素时真实生效：125% 下 1.4 宽的竖线，吸附时占满 2 列实色，
    /// 关掉时是 1.75 物理像素、两侧带抗锯齿的半透明列。对齐若被推迟到调用之后（比如攒批再读
    /// 策略），作用域就形同虚设，这条会先红。
    #[test]
    fn pixel_snap_scope_takes_effect_in_backend() {
        use crate::render::{with_pixel_snap, PixelSnap};
        let s = 1.25;
        let draw = |mode| {
            let mut pm = Pixmap::new(40, 40).unwrap();
            pm.fill(tiny_skia::Color::WHITE);
            let mut eng = crate::text::NullTextEngine;
            let mut c = SkiaCanvas::with_text(&mut pm, &mut eng, s);
            with_pixel_snap(mode, || {
                c.draw_line(10.3, 2.0, 10.3, 28.0, 1.4, &Paint::fill(Color::BLACK))
            });
            // 行 20 上每列的墨：0 = 白，255 = 全黑
            (0..40)
                .map(|x| 255 - px(&pm, x, 20).0)
                .filter(|&ink| ink > 0)
                .collect::<Vec<u8>>()
        };
        assert_eq!(
            draw(PixelSnap::Edges),
            vec![255, 255],
            "吸附：恰好 2 列实色"
        );
        let off = draw(PixelSnap::Off);
        assert!(
            off.iter().any(|&ink| ink < 250),
            "不吸附：应有抗锯齿的半透明列，实得 {off:?}"
        );
    }

    /// 退化坐标不得卡死 UI 线程：顶点 y 为 1e9 时行范围钳到画布可见范围（旧写法要逐行跑
    /// 十亿次），含 inf 的边整条跳过。可见区内照常出墨。
    #[test]
    fn fill_polygon_rows_survive_huge_and_infinite_coordinates() {
        let t0 = std::time::Instant::now();
        let tall = [(20.0, 20.0), (80.0, 20.0), (80.0, 1.0e9), (20.0, 1.0e9)];
        let pm = paint_polygon(1.25, &[&tall], true);
        assert_eq!(px(&pm, 60, 60), (0, 0, 0), "可见区内应出墨");
        let inf = [(20.0, 20.0), (80.0, f32::INFINITY), (20.0, 80.0)];
        let _ = paint_polygon(1.25, &[&inf], true);
        let nan = [(20.0, 20.0), (f32::NAN, 50.0), (20.0, 80.0)];
        let _ = paint_polygon(1.25, &[&nan], true);
        assert!(
            t0.elapsed().as_secs() < 2,
            "行范围没钳住：{:?}",
            t0.elapsed()
        );
    }

    /// 画一个纯色矩形：`fast=true` 走特化快路，`fast=false` 走通用路径（直接调
    /// `fill_path_on_target`，绕开 `fill_round_rect` 里的快路分支，因此比的是两条
    /// **真实**实现，不是测试里另写的复制品）。
    #[allow(clippy::too_many_arguments)]
    fn paint_rect(
        scale: f32,
        offset: Point,
        clip: Option<Rect>,
        bg: tiny_skia::Color,
        color: Color,
        radius: f32,
        aa: bool,
        fast: bool,
    ) -> Pixmap {
        let mut pm = Pixmap::new(48, 36).unwrap();
        pm.fill(bg);
        let mut eng = crate::text::NullTextEngine;
        let mut c = SkiaCanvas::with_text_offset(&mut pm, &mut eng, scale, offset);
        let mut p = Paint::fill(color);
        p.anti_alias = aa;
        let (x, y, w, h) = (6.0, 4.0, 20.0, 14.0);
        if let Some(r) = clip {
            c.save();
            c.clip_rect(r);
        }
        if fast {
            c.fill_round_rect(x, y, w, h, radius, &p);
        } else {
            let (ax, ay, aw, ah) = crate::render::align_to_device(x, y, w, h, scale);
            let path = rounded_rect_path(ax, ay, aw, ah, radius).expect("矩形路径");
            let sp = SkiaCanvas::fill_paint(&p, ax, ay, aw, ah);
            let tf = c.tf();
            c.fill_path_on_target(&path, &sp, tf);
        }
        if clip.is_some() {
            c.restore();
        }
        drop(c);
        pm
    }

    /// 一个对照用例：名称、缩放、局部帧偏移、裁剪、背景色、填充色、圆角、抗锯齿。
    type Case = (
        &'static str,
        f32,
        Point,
        Option<Rect>,
        tiny_skia::Color,
        Color,
        f32,
        bool,
    );

    /// 快路与通用路径必须画出同一张图。
    ///
    /// 快路绕开了 tiny-skia 的整条 raster pipeline，自己做预乘、合成与圆角覆盖率。
    /// 两者一旦分歧，症状是"某些控件的底色深浅或圆角形状和以前不一样"——不报错、
    /// 不 panic，截图粗看也正常，只有逐像素比对能抓住。
    ///
    /// **判据用覆盖度而非绝对色差**：把每个像素投影到「背景→实心」这根轴上，得到
    /// 0..255 的覆盖度再比。否则判据强度会随 `color.a` 退化——淡底（alpha≈32，正是
    /// 这条快路的头号服务对象）下实心色与背景色本身只差十几个色阶，任何绝对色差阈值
    /// 在那里都变成恒真。
    ///
    /// 用例要覆盖的分支：不透明/半透明/淡底 × 直角/圆角/半径超限 × 有无裁剪 ×
    /// **裁哪一边** × 全窗/局部偏移 × 1x/2x × 抗锯齿开关。其中"裁哪一边"尤其容易
    /// 被写漏：裁剪矩形若一律从原点起，`x0.max(pc.x)` 与 `y0.max(pc.y)` 永远不生效，
    /// 于是把圆角锚点写错在**左上**那一侧的缺陷会全绿通过——而滚动容器把卡片从顶部
    /// 切掉半截，走的正是这条路径。
    #[test]
    fn fast_fill_rect_matches_general_path() {
        let opaque_bg = tiny_skia::Color::from_rgba8(30, 40, 60, 255);
        let alpha_bg = tiny_skia::Color::from_rgba8(30, 40, 60, 90);
        let solid = Color::rgba(200, 60, 40, 255);
        let half = Color::rgba(200, 60, 40, 128);
        let wash = Color::rgba(200, 60, 40, 32); // RoleAlpha 淡底量级

        // 切掉左上：交集起点由裁剪决定，x0.max / y0.max 才真正生效。
        // （上面必须留空行，否则 rustfmt 把这段当成 `wash` 那行尾注的续行，推到第 50 列
        //   去，读起来像是在说 `wash`。）
        let clip_tl = Some(Rect::new(10, 8, 20, 14));
        let clip_br = Some(Rect::new(0, 0, 16, 12));
        let o = Point::new(0, 0);
        // 一行一例的对照表：rustfmt 会把每个元组炸成 10 行，19 例共 190 行，
        // 「哪一维在变」就再也看不出来了。这张表的价值全在纵向对齐上。
        #[rustfmt::skip]
        let cases: &[Case] = &[
            ("不透明・直角・无裁剪", 1.0, o, None, opaque_bg, solid, 0.0, true),
            ("半透明・直角・无裁剪", 1.0, o, None, opaque_bg, half, 0.0, true),
            ("半透明・直角・半透明背景（暴露 alpha 合成）", 1.0, o, None, alpha_bg, half, 0.0, true),
            ("半透明・直角・裁右下", 1.0, o, clip_br, opaque_bg, half, 0.0, true),
            ("半透明・直角・裁左上", 1.0, o, clip_tl, opaque_bg, half, 0.0, true),
            ("半透明・直角・局部帧偏移", 1.0, Point::new(4, 3), None, opaque_bg, half, 0.0, true),
            ("半透明・直角・2x", 2.0, o, None, opaque_bg, half, 0.0, true),
            ("半透明・直角・2x + 偏移 + 裁右下", 2.0, Point::new(4, 2), Some(Rect::new(4, 2, 14, 10)), opaque_bg, Color::rgba(200, 60, 40, 200), 0.0, true),
            ("圆角・不透明・无裁剪（最常见的卡片）", 1.0, o, None, opaque_bg, solid, 5.0, true),
            ("圆角・半透明・裁右下", 1.0, o, clip_br, opaque_bg, Color::rgba(200, 60, 40, 160), 5.0, true),
            ("圆角・不透明・裁左上（滚动容器切顶）", 1.0, o, clip_tl, opaque_bg, solid, 5.0, true),
            ("圆角・半透明・裁左上", 1.0, o, clip_tl, opaque_bg, half, 5.0, true),
            ("圆角・2x + 偏移", 2.0, Point::new(4, 2), None, opaque_bg, solid, 4.0, true),
            ("圆角・2x + 偏移 + 裁左上", 2.0, Point::new(4, 2), Some(Rect::new(10, 8, 16, 10)), opaque_bg, solid, 4.0, true),
            ("圆角半径超过半高（钳成胶囊）", 1.0, o, None, opaque_bg, solid, 40.0, true),
            ("淡底・圆角・无裁剪（RoleAlpha 量级）", 1.0, o, None, opaque_bg, wash, 5.0, true),
            ("淡底・圆角・裁左上", 1.0, o, clip_tl, opaque_bg, wash, 5.0, true),
            ("淡底・直角・半透明背景", 1.0, o, None, alpha_bg, wash, 0.0, true),
            ("圆角・关抗锯齿（须无过渡带）", 1.0, o, None, opaque_bg, solid, 5.0, false),
            // 非整数缩放：pr 在物理坐标钳制、通用路径在逻辑坐标钳制，只有这里能验证
            // 两者不分歧。1.5 下逻辑 (6,4,20,14) 的物理边界是 (9,6)-(39,27)，仍是整数。
            ("圆角・1.5x（非整数缩放）", 1.5, o, None, opaque_bg, solid, 4.0, true),
            ("圆角・1.5x + 裁左上", 1.5, o, clip_tl, opaque_bg, half, 4.0, true),
            // 负坐标：局部重绘里"矩形左上角在子 pixmap 之外"是常态，验 x0.max(0)/y0.max(0)。
            ("圆角・偏移到左上角外（负坐标）", 1.0, Point::new(20, 15), None, opaque_bg, solid, 5.0, true),
            ("直角・偏移到左上角外（负坐标）", 1.0, Point::new(20, 15), None, opaque_bg, half, 0.0, true),
        ];

        for (name, scale, offset, clip, bg, color, radius, aa) in cases {
            // 前提校验：用例必须**真的**走到快路。少了这一步，一旦快路因为某次改动
            // 开始一律返回 false，本测试就退化成"通用路径 vs 通用路径"，永远绿着。
            {
                let mut probe = Pixmap::new(48, 36).unwrap();
                let mut eng = crate::text::NullTextEngine;
                let mut c = SkiaCanvas::with_text_offset(&mut probe, &mut eng, *scale, *offset);
                let (ax, ay, aw, ah) = crate::render::align_to_device(6.0, 4.0, 20.0, 14.0, *scale);
                assert!(
                    c.fast_fill_rect(ax, ay, aw, ah, *radius, *aa, *color),
                    "[{name}] 该用例没有走快路，本测试会失去意义"
                );
            }
            let fast = paint_rect(*scale, *offset, *clip, *bg, *color, *radius, *aa, true);
            let slow = paint_rect(*scale, *offset, *clip, *bg, *color, *radius, *aa, false);
            let rgba = |pm: &Pixmap, x: u32, y: u32| {
                let p = pm.pixel(x, y).unwrap();
                [p.red(), p.green(), p.blue(), p.alpha()]
            };
            let maxdiff = |a: [u8; 4], b: [u8; 4]| {
                (0..4)
                    .map(|i| (a[i] as i32 - b[i] as i32).abs())
                    .max()
                    .unwrap()
            };
            // 背景色与实心色都**独立算出**，不从图上采样：矩形跨越原点时（负坐标用例）
            // (0,0) 根本不是背景，靠采样会得出「背景与实心色相同」的荒谬前提。
            let ba = bg.alpha();
            let q = |v: f32| (v * ba * 255.0).round() as u8;
            let bgpx = [
                q(bg.red()),
                q(bg.green()),
                q(bg.blue()),
                (ba * 255.0).round() as u8,
            ];
            let sa = color.a as f32 / 255.0;
            let mix = |src: u8, dst: u8| (src as f32 * sa + dst as f32 * (1.0 - sa)).round() as u8;
            let fullpx = [
                mix(color.r, bgpx[0]),
                mix(color.g, bgpx[1]),
                mix(color.b, bgpx[2]),
                (color.a as f32 + bgpx[3] as f32 * (1.0 - sa))
                    .round()
                    .min(255.0) as u8,
            ];
            // 投影轴取背景与实心差得最开的通道，量化噪声在它上面相对最小。
            let ch = (0..4)
                .max_by_key(|&i| (fullpx[i] as i32 - bgpx[i] as i32).abs())
                .unwrap();
            let span = fullpx[ch] as i32 - bgpx[ch] as i32;
            assert!(
                span.abs() >= 8,
                "[{name}] 用例无效：背景与实心色只差 {span}，判据失去分辨力"
            );
            let cov = |p: [u8; 4]| ((p[ch] as i32 - bgpx[ch] as i32) * 255 / span).clamp(0, 255);
            let mut edge = 0usize;
            for y in 0..fast.height() {
                for x in 0..fast.width() {
                    let (f, sl) = (rgba(&fast, x, y), rgba(&slow, x, y));
                    if *radius == 0.0 {
                        // 直角矩形没有弧线，两条路径应当逐像素一致（±1 留给 f32 合成
                        // 与整数合成的舍入差）。
                        assert!(
                            maxdiff(f, sl) <= 1,
                            "[{name}] ({x}, {y}) 快路 {f:?} 与通用路径 {sl:?} 不一致"
                        );
                        continue;
                    }
                    let (cf, cs) = (cov(f), cov(sl));
                    if cs >= 254 {
                        // 满覆盖区没有抗锯齿，两条路径应当**精确**相同。放宽到覆盖度
                        // 比较会漏掉一整类缺陷：圆角行的中段若与两侧重叠而被画了两次，
                        // 半透明处颜色会变深，但覆盖度双方都钳在 255，看不出来。
                        assert!(
                            maxdiff(f, sl) <= 1,
                            "[{name}] 满覆盖处不一致：({x}, {y}) 快路 {f:?} vs 通用路径 {sl:?}（重复绘制？）"
                        );
                    } else if cs <= 1 {
                        // 空白区**不能**要求精确：两种 AA 对边界外沿一个像素的判定不同，
                        // 快路可能给出极淡的覆盖（4×4 超采样里落进 1 个子样本 = 15/255）
                        // 而通用路径给 0。那是 AA 边界游移，不是画错。
                        assert!(
                            cf <= 128,
                            "[{name}] 形状分歧：({x}, {y}) 通用路径为空白，快路覆盖度已 {cf}"
                        );
                    } else {
                        edge += 1;
                    }
                    // 两种 AA 的量化粒度分别是 255/4 与 255/16，叠加舍入后差一个 1/4
                    // 色阶仍属正常；超过就不是量化能解释的了。
                    assert!(
                        (cf - cs).abs() <= 64,
                        "[{name}] ({x}, {y}) 覆盖度分歧 {cf} vs {cs}（像素 {f:?} vs {sl:?}）"
                    );
                }
            }
            if *radius > 0.0 && *aa {
                assert!(
                    edge > 0,
                    "[{name}] 圆角却没有抗锯齿过渡像素，圆角多半没画出来"
                );
            }
            if !*aa {
                assert_eq!(edge, 0, "[{name}] 关了抗锯齿却仍有 {edge} 个过渡像素");
            }
        }
    }

    /// 离屏层（子树 opacity）里走快路：像素必须落在**层**上，而不是主缓冲。
    ///
    /// `fast_fill_rect` 通过 `target_pixmap()` 做重定向，与通用路径的
    /// `fill_path_on_target` 用的是同一个 `layers.last_mut()` 判据。一旦两者分岔，
    /// 症状是子树 opacity 失效——内容以全不透明画进主缓冲，层合成时又叠一遍。
    #[test]
    fn fast_fill_rect_draws_into_offscreen_layer() {
        let render = |fast: bool| {
            let mut pm = Pixmap::new(48, 36).unwrap();
            pm.fill(tiny_skia::Color::from_rgba8(30, 40, 60, 255));
            let mut eng = crate::text::NullTextEngine;
            {
                let mut c = SkiaCanvas::with_text_offset(&mut pm, &mut eng, 1.0, Point::new(0, 0));
                let p = Paint::fill(Color::rgba(200, 60, 40, 255));
                c.push_layer(0.5);
                if fast {
                    c.fill_round_rect(6.0, 4.0, 20.0, 14.0, 5.0, &p);
                } else {
                    let path = rounded_rect_path(6.0, 4.0, 20.0, 14.0, 5.0).expect("路径");
                    let sp = SkiaCanvas::fill_paint(&p, 6.0, 4.0, 20.0, 14.0);
                    let tf = c.tf();
                    c.fill_path_on_target(&path, &sp, tf);
                }
                c.pop_layer();
            }
            pm
        };
        let (fast, slow) = (render(true), render(false));
        // 层内画的是不透明色，合成时乘 0.5：中心应当是背景与填充色的中点附近，
        // 绝不能是纯填充色（那说明画进了主缓冲、绕过了层的 opacity）。
        let mid = fast.pixel(16, 11).unwrap();
        assert!(
            mid.red() < 200 && mid.red() > 60,
            "层 opacity 未生效：中心像素 red={}（画进主缓冲了？）",
            mid.red()
        );
        for y in 0..fast.height() {
            for x in 0..fast.width() {
                let (a, b) = (fast.pixel(x, y).unwrap(), slow.pixel(x, y).unwrap());
                let d = [
                    a.red() as i32 - b.red() as i32,
                    a.green() as i32 - b.green() as i32,
                    a.blue() as i32 - b.blue() as i32,
                    a.alpha() as i32 - b.alpha() as i32,
                ]
                .into_iter()
                .map(|v| v.abs())
                .max()
                .unwrap();
                assert!(d <= 64, "({x}, {y}) 层内快路与通用路径分歧 {d}");
            }
        }
    }

    /// 快路必须拒绝亚像素边界，把活交回通用路径。
    ///
    /// 快路整行写同一个值，前提是矩形边界压在整数物理像素上、没有抗锯齿边。若边界落在
    /// 半个像素上还硬走快路，边缘就会从"半透明过渡"变成"硬切"——细微到截图不易察觉，
    /// 却是实打实的渲染差异。1.25 倍缩放下 0.5 逻辑像素正好落在 0.625 物理像素处。
    #[test]
    fn fast_fill_rect_declines_subpixel_bounds() {
        let mut pm = Pixmap::new(32, 24).unwrap();
        let mut eng = crate::text::NullTextEngine;
        let mut c = SkiaCanvas::with_text_offset(&mut pm, &mut eng, 1.25, Point::new(0, 0));
        assert!(
            !c.fast_fill_rect(2.5, 2.0, 9.4, 8.0, 0.0, true, Color::rgba(200, 60, 40, 255)),
            "亚像素边界须落回通用路径"
        );
        assert!(
            c.fast_fill_rect(4.0, 4.0, 8.0, 8.0, 0.0, true, Color::rgba(200, 60, 40, 255)),
            "整数物理边界应走快路"
        );
    }

    /// 快路必须拒绝非有限坐标，把活交回通用路径。
    ///
    /// 整数边界那道闸门对无穷是**失效**的：差值取整后得 NaN，而 NaN 与任何数比较都
    /// 是 false，于是闸门放行；无穷取整转 i32 再饱和成 i32::MAX，被钳到缓冲宽度——
    /// 结果是一路写到右边缘。通用路径这时什么都不画（tiny-skia 的 Rect 构造对非有限
    /// 值返回 None）。两者**行为相反**：上游一个除零（weight 除零、measure 返回 inf）
    /// 原本表现为"这块没画出来"，会翻成"大片被这个颜色刷掉"。守的就是这个翻转。
    #[test]
    fn fast_fill_rect_declines_non_finite_bounds() {
        for (label, x, y, w, h, r) in [
            ("w=inf", 5.0, 5.0, f32::INFINITY, 20.0, 0.0),
            ("h=inf", 5.0, 5.0, 20.0, f32::INFINITY, 0.0),
            ("x=inf", f32::INFINITY, 5.0, 20.0, 20.0, 0.0),
            ("y=-inf", 5.0, f32::NEG_INFINITY, 20.0, 20.0, 0.0),
            ("w=NaN", 5.0, 5.0, f32::NAN, 20.0, 0.0),
            ("r=inf", 5.0, 5.0, 20.0, 20.0, f32::INFINITY),
        ] {
            let mut pm = Pixmap::new(40, 30).unwrap();
            pm.fill(tiny_skia::Color::from_rgba8(0, 0, 0, 255));
            let mut eng = crate::text::NullTextEngine;
            {
                let mut c = SkiaCanvas::with_text_offset(&mut pm, &mut eng, 1.0, Point::new(0, 0));
                assert!(
                    !c.fast_fill_rect(x, y, w, h, r, true, Color::rgba(255, 0, 0, 255)),
                    "[{label}] 非有限坐标须落回通用路径"
                );
            }
            let painted = pm.pixels().iter().filter(|p| p.red() > 0).count();
            assert_eq!(
                painted, 0,
                "[{label}] 快路拒绝后不应留下任何笔迹，却染了 {painted} 像素"
            );
        }
    }

    /// `mul255` 必须在**整个定义域**上等于四舍五入的真除——预乘与合成全靠它。
    ///
    /// 期望值用浮点独立算出，不从被测实现反推：这类"无除法近似"的经典错法是两端偏差
    /// （`mul255(255,255)` 得 254，于是不透明白色被画成 254 灰），而那恰恰是抽查中段
    /// 最不容易撞上的地方。全域 65536 组合一起验，省得挑样本。
    #[test]
    fn mul255_equals_rounded_true_division() {
        for a in 0..=255u32 {
            for x in 0..=255u32 {
                let want = (f64::from(x * a) / 255.0).round() as u32;
                assert_eq!(mul255(x, a), want, "mul255({x}, {a})");
            }
        }
    }

    /// `cull_rect` 报出本画布覆盖的世界范围，**不能是 `None`**。
    ///
    /// 三个后端（软件 / D2D / GPU）在这一点上必须同口径：调用方把 `None` 读作
    /// "拿不到范围，那就整个画"，而内容远高于视口的节点会因此每帧整表绘制
    /// （见 `core` 里的 `full_frame_culling_skips_rows_far_below_the_viewport`）。
    /// 软件后端一直是对的，补这条是为了它别在将来被改坏——另两个都是这么坏掉的。
    #[test]
    fn cull_rect_reports_the_covered_world_rect() {
        let mut pm = Pixmap::new(120, 80).unwrap();
        // 全窗：整块 pixmap，逻辑坐标（scale=1）
        {
            let c = SkiaCanvas::new(&mut pm);
            let cull = c.cull_rect().expect("软件后端必须报出可见范围");
            assert!(
                cull.x <= 0 && cull.y <= 0 && cull.right() >= 120 && cull.bottom() >= 80,
                "应覆盖整块 pixmap: {cull:?}"
            );
            assert!(cull.h < 10_000, "范围要有界: {cull:?}");
        }
        // 局部帧：子 pixmap + 世界偏移，报的是那块脏区在世界里的位置
        let mut sub = Pixmap::new(40, 24).unwrap();
        let mut eng = crate::text::NullTextEngine;
        let c = SkiaCanvas::with_text_offset(&mut sub, &mut eng, 1.0, Point::new(8, 40));
        let cull = c.cull_rect().expect("局部帧同样要报");
        assert!(
            cull.x <= 8 && cull.y <= 40 && cull.right() >= 48 && cull.bottom() >= 64,
            "应覆盖世界坐标下的脏区 (8,40)+40x24: {cull:?}"
        );
    }

    /// V 形折线的拐点必须实心：`draw_polyline` 要把夹角外侧那块楔形盖住。
    ///
    /// 这条守的是"高 DPI 下对勾裂开"那个缺陷。同一个 V，用两次 `draw_line` 画会在
    /// 尖底留下缺口——测试里连这个**反例一起断言**，否则阈值一松，测试对两种画法
    /// 都是绿的，也就守不住任何东西。
    #[test]
    fn polyline_joint_is_solid_where_two_lines_would_gap() {
        // V 形：左上 → 底 → 右上。夹角约 90°，笔宽 6 —— 放大到能稳定采样的尺度。
        const PTS: [(f32, f32); 3] = [(20.0, 20.0), (50.0, 70.0), (80.0, 20.0)];
        const W: f32 = 6.0;
        // 采样点取尖底正下方：两段线的 Butt 端面都够不到这里，正是缺口所在。
        const SX: u32 = 50;
        const SY: u32 = 72;

        let paint = Paint::fill(Color::hex(0x000000));

        let mut good = Pixmap::new(100, 100).unwrap();
        good.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut good);
            c.draw_polyline(&PTS, W, &paint);
        }

        let mut naive = Pixmap::new(100, 100).unwrap();
        naive.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut naive);
            c.draw_line(PTS[0].0, PTS[0].1, PTS[1].0, PTS[1].1, W, &paint);
            c.draw_line(PTS[1].0, PTS[1].1, PTS[2].0, PTS[2].1, W, &paint);
        }

        let (gr, _, _) = px(&good, SX, SY);
        let (nr, _, _) = px(&naive, SX, SY);
        assert!(gr < 80, "draw_polyline 的拐点应是实心笔色，实得亮度 {gr}");
        assert!(
            nr > 200,
            "反例失效：两次 draw_line 本应在此留白（实得亮度 {nr}）——             采样点或几何被改过，这条测试已不再能抓住拐点缺口"
        );
    }

    /// 折线的两端保持平头（Butt），不因为修拐点而变成圆头——
    /// 圆头会让既有图标（对勾、chevron）的观感整体变化。
    #[test]
    fn polyline_keeps_butt_caps_at_the_ends() {
        let mut pm = Pixmap::new(100, 100).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut pm);
            // 水平两段折线，端点在 x=20 / x=80，笔宽 8。
            c.draw_polyline(
                &[(20.0, 50.0), (50.0, 50.0), (80.0, 50.0)],
                8.0,
                &Paint::fill(Color::hex(0x000000)),
            );
        }
        // Butt 端头在端点处齐平截断：端点外 2px 必须仍是白底。
        // 若退化成 Round cap，这里会被半圆盖住。
        let (r, _, _) = px(&pm, 17, 50);
        assert!(r > 200, "折线端头应平齐截断（Butt），实得亮度 {r}");
    }

    /// 在一个薄裁剪矩形内填充，验证裁剪内的像素确实被绘制（复现进度条隐患）。
    #[test]
    fn thin_clip_rect_does_not_drop_fill() {
        let mut pm = Pixmap::new(100, 100).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut pm);
            c.save();
            c.clip_rect(Rect::new(10, 40, 80, 6)); // 薄裁剪带
            c.fill_round_rect(
                20.0,
                40.0,
                40.0,
                6.0,
                3.0,
                &Paint::fill(Color::hex(0xFF0000)),
            );
            c.restore();
        }
        // 裁剪带中心应被红色填充。
        let (r, g, b) = px(&pm, 35, 43);
        assert!(
            r > 200 && g < 80 && b < 80,
            "薄裁剪带内应被填充，实得 ({r},{g},{b})"
        );
    }

    /// draw_image：Fill 模式铺满 dst，框内被图片色填充、框外保持原样。
    #[test]
    fn draw_image_fills_dst_and_respects_bounds() {
        let mut pm = Pixmap::new(100, 100).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        // 4×4 纯红图（非预乘 RGBA）。
        let red = {
            let mut v = Vec::new();
            for _ in 0..16 {
                v.extend_from_slice(&[255, 0, 0, 255]);
            }
            v
        };
        let img = Image::from_rgba(4, 4, &red).unwrap();
        {
            let mut c = SkiaCanvas::new(&mut pm);
            c.draw_image(&img, Rect::new(20, 20, 40, 40), Fit::Fill, 0.0, 1.0);
        }
        // dst 中心应为红。
        let (r, g, b) = px(&pm, 40, 40);
        assert!(
            r > 200 && g < 60 && b < 60,
            "dst 内应被图片填充，实得 ({r},{g},{b})"
        );
        // dst 外应保持白。
        let (r2, g2, b2) = px(&pm, 5, 5);
        assert!(
            r2 > 240 && g2 > 240 && b2 > 240,
            "dst 外不应被绘制，实得 ({r2},{g2},{b2})"
        );
    }

    /// 裁剪在**局部帧 + 高 DPI + dst 四边都越出缓冲**的组合下同样成立。
    ///
    /// `draw_image_respects_clip_rect_on_every_side` 全部跑在 `SkiaCanvas::new`
    /// （scale=1、offset=0、dst 恒在缓冲内），三类真实缺陷能从它下面溜过去，而且
    /// 都经故意破坏验证过确实溜得过去：
    /// - `bx1.min(mw)` / `by1.min(mh)` 的上界钳制：dst 越出缓冲**右下**才会走到，
    ///   删掉它的真实症状是切片索引越界 panic；
    /// - `bx0.max(0)` / `by0.max(0)` 的下界钳制：dst 越出**左上**才会走到；
    /// - `cr` 与 `pdst` 都要**先 `offset(-self.offset)` 再 `scaled`**。顺序写反会让
    ///   裁剪矩形整体偏移（这里是 +10,+8 物理像素）、裁得更严，于是"裁剪区外没有
    ///   笔迹"照样成立——只有一个**紧贴裁剪边界内侧**的探测点能抓住它。局部帧正是
    ///   这个函数最热的路径。
    ///
    /// 故用例让 dst 四边全部越出子 pixmap，并把"应当有图"的探测点压在裁剪边界内缘。
    #[test]
    fn draw_image_clip_holds_under_offset_scale_and_out_of_bounds_dst() {
        let red = {
            let mut v = Vec::new();
            for _ in 0..16 {
                v.extend_from_slice(&[255, 0, 0, 255]);
            }
            v
        };
        let img = Image::from_rgba(4, 4, &red).unwrap();
        // 局部帧：子 pixmap 的 (0,0) 对应世界 (10,8)，2 倍 DPI，覆盖世界 x∈[10,34)、y∈[8,28)。
        let offset = Point::new(10, 8);
        let scale = 2.0f32;
        // dst 世界 (4,2)-(44,32) → 物理 (-12,-12)-(68,48)：左上越界、右下也越界。
        let dst = Rect::new(4, 2, 40, 30);
        // 裁剪切掉世界 x<14 与 y<10（物理 x<8、y<4）。
        let clip = Rect::new(14, 10, 40, 40);
        let mut pm = Pixmap::new(48, 40).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        {
            let mut eng = crate::text::NullTextEngine;
            let mut c = SkiaCanvas::with_text_offset(&mut pm, &mut eng, scale, offset);
            c.save();
            c.clip_rect(clip);
            c.draw_image(&img, dst, Fit::Fill, 6.0, 1.0);
            c.restore();
        }
        // 裁剪区之外不得有任何笔迹。物理 (px,py) 对应世界 (px/2+10, py/2+8)。
        for y in 0..pm.height() {
            for x in 0..pm.width() {
                let (wx, wy) = (x as i32 / 2 + offset.x, y as i32 / 2 + offset.y);
                if wx >= clip.x && wy >= clip.y {
                    continue;
                }
                let (r, g, b) = px(&pm, x, y);
                assert!(
                    r > 250 && g > 250 && b > 250,
                    "({x},{y})=世界({wx},{wy}) 在裁剪区外却有笔迹 ({r},{g},{b})"
                );
            }
        }
        // 紧贴裁剪边界内缘的探测点：物理 (10,6)，正确实现的裁剪矩形是 (8,4,80,80)、
        // 包含它；若 offset/scale 顺序写反则变成 (18,12,80,80)、把它裁掉。
        for (label, ix, iy) in [("裁剪边界内缘", 10u32, 6u32), ("右下远端", 40, 34)] {
            let (r, g, b) = px(&pm, ix, iy);
            assert!(
                r > 200 && g < 80 && b < 80,
                "[{label}] 物理({ix},{iy}) 在裁剪区内且被图片覆盖, 应有图, 实得 ({r},{g},{b})"
            );
        }
    }

    /// 图片的笔迹不得溢出 dst 哪怕一个像素——这是"裁剪只需处理 dst 区域"的前提。
    ///
    /// `draw_image` 的裁剪求交从 `Mask::intersect_path`（整幅 mask，2.19ms/次）改成了
    /// 只清 dst 区域内、裁剪区外的像素，依据是：`fill_path` 之后 mask **只有 dst 那块
    /// 非零**，而 0 与任何东西求交还是 0。若抗锯齿边会让非零像素外溢一圈，那一圈就
    /// 再也不会被裁剪清零——滚动容器里表现为图片边缘越界一像素，盖在容器边框上。
    ///
    /// 成立的原因是 `pdst` 经 `Rect::scaled` 后恒为整数坐标，AA 边正好压在像素边界上。
    /// 这是个不成文前提（依赖 `Rect::scaled` 的取整行为），故钉住：圆角与非整数缩放
    /// 都要验，那是最可能把边缘推出整数格的两种情形。
    #[test]
    fn image_ink_never_escapes_dst() {
        let red = {
            let mut v = Vec::new();
            for _ in 0..16 {
                v.extend_from_slice(&[255, 0, 0, 255]);
            }
            v
        };
        let img = Image::from_rgba(4, 4, &red).unwrap();
        let dst = Rect::new(20, 20, 40, 40);
        for (label, radius, scale) in [
            ("直角・1x", 0.0f32, 1.0f32),
            ("圆角・1x", 8.0, 1.0),
            ("圆角・1.5x", 8.0, 1.5),
            ("圆角・2x", 8.0, 2.0),
        ] {
            let mut pm = Pixmap::new(140, 140).unwrap();
            pm.fill(tiny_skia::Color::WHITE);
            {
                let mut eng = crate::text::NullTextEngine;
                let mut c =
                    SkiaCanvas::with_text_offset(&mut pm, &mut eng, scale, Point::new(0, 0));
                c.draw_image(&img, dst, Fit::Fill, radius, 1.0);
            }
            let pd = dst.scaled(scale);
            for y in 0..pm.height() {
                for x in 0..pm.width() {
                    let inside = (x as i32) >= pd.x
                        && (x as i32) < pd.x + pd.w
                        && (y as i32) >= pd.y
                        && (y as i32) < pd.y + pd.h;
                    if inside {
                        continue;
                    }
                    let (r, g, b) = px(&pm, x, y);
                    assert!(
                        r > 250 && g > 250 && b > 250,
                        "[{label}] ({x},{y}) 在 dst {pd:?} 之外却有笔迹 ({r},{g},{b})——                         mask 非零区域溢出了 dst, 「裁剪只需处理 dst 区域」的前提不再成立"
                    );
                }
            }
        }
    }

    /// 图片被裁剪矩形切掉的部分必须不落笔——**四条边分别验**。
    ///
    /// 裁剪求交原先用 `Mask::intersect_path`（整幅 mask 操作，1920×1080 下 2.2ms/次，
    /// 占单张图片绘制的 83%）。现改为只在 dst 区域内把裁剪区外的像素清零，四条边是
    /// 四段独立的边界算术。若某一侧算错，症状是图片溢出到裁剪区外——滚动容器里就是
    /// 图片盖住了容器边框或相邻内容。
    ///
    /// 四条边分开写而不是用一个"切掉一角"的用例：裁剪矩形若总是从原点起，左边界与
    /// 上边界的算术永远不生效，那两侧写错也照样全绿。
    #[test]
    fn draw_image_respects_clip_rect_on_every_side() {
        let red = {
            let mut v = Vec::new();
            for _ in 0..16 {
                v.extend_from_slice(&[255, 0, 0, 255]);
            }
            v
        };
        let img = Image::from_rgba(4, 4, &red).unwrap();
        // 图片铺在 (20,20)-(60,60)；每个用例用裁剪矩形切掉它的一侧。
        let dst = Rect::new(20, 20, 40, 40);
        let cases: &[(&str, Rect, Rect)] = &[
            // (名称, 裁剪矩形, 应当保持空白的探测区域——落在图片内但裁剪外)
            ("切左", Rect::new(40, 0, 60, 100), Rect::new(20, 20, 20, 40)),
            ("切上", Rect::new(0, 40, 100, 60), Rect::new(20, 20, 40, 20)),
            ("切右", Rect::new(0, 0, 40, 100), Rect::new(40, 20, 20, 40)),
            ("切下", Rect::new(0, 0, 100, 40), Rect::new(20, 40, 40, 20)),
        ];
        for (name, clip, blank) in cases {
            for &radius in &[0.0f32, 8.0] {
                let mut pm = Pixmap::new(100, 100).unwrap();
                pm.fill(tiny_skia::Color::WHITE);
                {
                    let mut c = SkiaCanvas::new(&mut pm);
                    c.save();
                    c.clip_rect(*clip);
                    c.draw_image(&img, dst, Fit::Fill, radius, 1.0);
                    c.restore();
                }
                // 裁剪区外、但在图片 dst 内的区域必须仍是白的。
                for y in blank.y..blank.y + blank.h {
                    for x in blank.x..blank.x + blank.w {
                        let (r, g, b) = px(&pm, x as u32, y as u32);
                        assert!(
                            r > 240 && g > 240 && b > 240,
                            "[{name} r={radius}] ({x},{y}) 在裁剪区外却被画上了 ({r},{g},{b})"
                        );
                    }
                }
                // 前提校验：裁剪区内确实画上了图，否则本用例什么都没验证。
                let keep = clip.intersect(&dst);
                assert!(
                    !keep.is_empty(),
                    "[{name}] 用例无效：裁剪后不剩任何图片区域"
                );
                let (cx, cy) = (keep.x + keep.w / 2, keep.y + keep.h / 2);
                let (r, g, b) = px(&pm, cx as u32, cy as u32);
                assert!(
                    r > 200 && g < 80 && b < 80,
                    "[{name} r={radius}] 裁剪区内 ({cx},{cy}) 应有图片, 实得 ({r},{g},{b})"
                );
            }
        }
    }

    /// draw_image：物理尺寸与源图一致时须 1:1 blit——边缘不得出现插值灰边。
    /// 这是 DPI 感知矢量图标的落地保证：光栅到物理尺寸后若仍被缩放/半像素平移，
    /// 双线性会把细描边重新摊糊，前面的精确光栅就白做了。
    #[test]
    fn draw_image_unit_scale_is_pixel_exact() {
        let mut pm = Pixmap::new(20, 20).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        // 4×4 纯红源图，dst 恰为 4×4 逻辑（scale=1 → 物理 4×4）。
        let img = Image::from_rgba(4, 4, &[255u8, 0, 0, 255].repeat(4 * 4)).unwrap();
        {
            let mut c = SkiaCanvas::new(&mut pm);
            c.draw_image(&img, Rect::new(5, 5, 4, 4), Fit::Contain, 0.0, 1.0);
        }
        for y in 5..9 {
            for x in 5..9 {
                let (r, g, b) = px(&pm, x, y);
                assert_eq!(
                    (r, g, b),
                    (255, 0, 0),
                    "({x},{y}) 应为纯红（1:1 无插值），实得 ({r},{g},{b})"
                );
            }
        }
        // 框外相邻像素不得被插值溢出污染。
        let (r, g, b) = px(&pm, 9, 9);
        assert_eq!((r, g, b), (255, 255, 255), "dst 外应保持背景白");
    }

    /// 尺寸差不足 1 物理像素时吸附 1:1：非整数 DPI 下 `scaled()` 四边各自 round，
    /// 物理宽可能比理论值差 1，不吸附就会退化成 0.97 倍这种"几乎 1:1"的糊缩放。
    #[test]
    fn draw_image_snaps_near_unit_scale() {
        let mut pm = Pixmap::new(30, 30).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        // 源 8×8，dst 逻辑 9×9（差 1 像素，落在吸附阈值内）→ 保持 8×8 不拉伸。
        let img = Image::from_rgba(8, 8, &[255u8, 0, 0, 255].repeat(8 * 8)).unwrap();
        {
            let mut c = SkiaCanvas::new(&mut pm);
            c.draw_image(&img, Rect::new(5, 5, 9, 9), Fit::Contain, 0.0, 1.0);
        }
        // 吸附后图片 8×8 在 9×9 框内居中（tx 取整），像素应为纯红而非插值中间色。
        let (r, g, b) = px(&pm, 9, 9);
        assert_eq!(
            (r, g, b),
            (255, 0, 0),
            "近 1:1 应吸附为纯 blit，实得 ({r},{g},{b})"
        );
    }

    /// Physical：1 图片像素 = 1 物理 px——不随 DPI 缩放（scale=1.5 下源 6×6 画 6×6
    /// 物理，而非 ×1.5），恒等变换纯 blit、无插值灰边，dst 比图大时留白居中。
    #[test]
    fn draw_image_physical_is_dpi_independent_blit() {
        let mut pm = Pixmap::new(30, 30).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        // 源 6×6 纯红。dst 逻辑 20×20（scale=1.5 → 物理 30×30），图 6×6 物理居中。
        let img = Image::from_rgba(6, 6, &[255u8, 0, 0, 255].repeat(6 * 6)).unwrap();
        {
            let mut te = crate::text::NullTextEngine;
            let mut c = SkiaCanvas::with_text(&mut pm, &mut te, 1.5);
            c.draw_image(&img, Rect::new(0, 0, 20, 20), Fit::Physical, 0.0, 1.0);
        }
        // 居中 6×6 落在物理 [12,18)。内部全红（无插值）。
        for y in 12..18 {
            for x in 12..18 {
                let (r, g, b) = px(&pm, x, y);
                assert_eq!(
                    (r, g, b),
                    (255, 0, 0),
                    "({x},{y}) 应为纯红（1:1 无插值），实得 ({r},{g},{b})"
                );
            }
        }
        // 图外框内、框外相邻像素保持背景白，证明尺寸没有被 ×1.5 放大。
        let (r, g, b) = px(&pm, 11, 14);
        assert_eq!((r, g, b), (255, 255, 255), "图左应留白");
        let (r, g, b) = px(&pm, 18, 14);
        assert_eq!((r, g, b), (255, 255, 255), "图右应留白");
        let (r, g, b) = px(&pm, 29, 29);
        assert_eq!((r, g, b), (255, 255, 255), "dst 远端应留白");
    }

    /// Physical dst 物理框小于图片：与 None/Cover 同语义——居中裁剪溢出，不缩图。
    #[test]
    fn draw_image_physical_crops_when_dst_smaller() {
        let mut pm = Pixmap::new(20, 20).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        // 源 8×8 纯红。dst 逻辑 2×2（scale=1.5 → 物理 3×3 < 8×8）。
        let img = Image::from_rgba(8, 8, &[255u8, 0, 0, 255].repeat(8 * 8)).unwrap();
        {
            let mut te = crate::text::NullTextEngine;
            let mut c = SkiaCanvas::with_text(&mut pm, &mut te, 1.5);
            c.draw_image(&img, Rect::new(0, 0, 2, 2), Fit::Physical, 0.0, 1.0);
        }
        // 图 8×8 居中于 3×3 框：tx = round_half_up(-2.5) = -2，可见区 [0,3) 显示源列 [2,5)，
        // 即图中心 3×3 一带。框内全红（无插值），框外全白。
        for y in 0..3 {
            for x in 0..3 {
                let (r, g, b) = px(&pm, x, y);
                assert_eq!(
                    (r, g, b),
                    (255, 0, 0),
                    "({x},{y}) 应为图片色（居中裁剪），实得 ({r},{g},{b})"
                );
            }
        }
        let (r, g, b) = px(&pm, 3, 3);
        assert_eq!((r, g, b), (255, 255, 255), "框外应保持白");
    }

    /// draw_image：大圆角半径把四角裁掉（角落像素保持背景白）。
    #[test]
    fn draw_image_rounded_clips_corners() {
        let mut pm = Pixmap::new(60, 60).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        let red = [255u8, 0, 0, 255].repeat(4 * 4);
        let img = Image::from_rgba(4, 4, &red).unwrap();
        {
            let mut c = SkiaCanvas::new(&mut pm);
            // dst 40×40，圆角半径 20（=半边长，近圆）。
            c.draw_image(&img, Rect::new(10, 10, 40, 40), Fit::Fill, 20.0, 1.0);
        }
        // 左上角（dst 角点）应被圆角裁掉 → 仍为白。
        let (r, g, b) = px(&pm, 11, 11);
        assert!(
            r > 240 && g > 240 && b > 240,
            "圆角应裁掉角落，实得 ({r},{g},{b})"
        );
        // 中心仍为红。
        let (rc, gc, bc) = px(&pm, 30, 30);
        assert!(
            rc > 200 && gc < 60 && bc < 60,
            "中心应为图片色，实得 ({rc},{gc},{bc})"
        );
    }

    /// draw_image：低不透明度让红图与白底混出更浅的色（验证状态调制）。
    #[test]
    fn draw_image_opacity_blends_lighter() {
        let mut pm = Pixmap::new(40, 40).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        let red = [255u8, 0, 0, 255].repeat(4 * 4);
        let img = Image::from_rgba(4, 4, &red).unwrap();
        {
            let mut c = SkiaCanvas::new(&mut pm);
            c.draw_image(&img, Rect::new(5, 5, 30, 30), Fit::Fill, 0.0, 0.4);
        }
        // 0.4 不透明红 over 白：r 仍高、g/b 被白底抬升（不再接近 0）。
        let (r, g, b) = px(&pm, 20, 20);
        assert!(r > 240, "红通道应仍高，实得 {r}");
        assert!(g > 120 && b > 120, "低不透明应混入白底（g={g}, b={b}）");
    }

    /// 局部重绘正确性：带 offset 的子 pixmap 渲染，应与全窗渲染的对应区域逐像素一致。
    /// 验证图元偏移（图形变换 + 裁剪 mask）的几何正确，杜绝脏区合成错位/残影。
    #[test]
    fn offset_subpixmap_matches_full_region() {
        // 全窗 100×100：白底 + 一个完全落在比较区内的蓝色圆角矩形 + 一层裁剪。
        let draw = |c: &mut SkiaCanvas| {
            c.save();
            c.clip_rect(Rect::new(20, 20, 70, 70));
            c.fill_round_rect(
                40.0,
                40.0,
                22.0,
                18.0,
                5.0,
                &Paint::fill(Color::hex(0x3366CC)),
            );
            c.fill_circle(70.0, 70.0, 8.0, &Paint::fill(Color::hex(0xCC3333)));
            c.restore();
        };
        let mut full = Pixmap::new(100, 100).unwrap();
        full.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut full);
            draw(&mut c);
        }
        // 子 pixmap：脏区 (30,30,40,40)，offset=(30,30)，scale=1。
        let mut sub = Pixmap::new(40, 40).unwrap();
        sub.fill(tiny_skia::Color::WHITE);
        {
            let mut eng = crate::text::NullTextEngine;
            let mut c = SkiaCanvas::with_text_offset(&mut sub, &mut eng, 1.0, Point::new(30, 30));
            draw(&mut c);
        }
        // 逐像素比对 full[30..70, 30..70] 与 sub[0..40, 0..40]。
        for y in 0..40u32 {
            for x in 0..40u32 {
                let f = full.pixel(30 + x, 30 + y).unwrap();
                let s = sub.pixel(x, y).unwrap();
                assert_eq!(
                    (f.red(), f.green(), f.blue(), f.alpha()),
                    (s.red(), s.green(), s.blue(), s.alpha()),
                    "局部重绘像素 ({x},{y}) 应与全窗一致"
                );
            }
        }
    }

    /// 局部重绘在分数缩放（1.5×）下的正确性：当 offset×scale 为整数（脏区对齐到 4px 网格保证）时，
    /// 带 offset 的子 pixmap 渲染应与全窗对应区域逐像素一致（含抗锯齿边缘）。
    #[test]
    fn offset_subpixmap_exact_at_scale_1_5() {
        let s = 1.5;
        // 全窗 180×180 物理（= 120 逻辑 ×1.5）。
        let draw = |c: &mut SkiaCanvas| {
            c.fill_round_rect(
                40.0,
                41.0,
                23.0,
                17.0,
                5.0,
                &Paint::fill(Color::hex(0x3366CC)),
            );
        };
        let mut full = Pixmap::new(180, 180).unwrap();
        full.fill(tiny_skia::Color::WHITE);
        {
            let mut eng = crate::text::NullTextEngine;
            let mut c = SkiaCanvas::with_text(&mut full, &mut eng, s);
            draw(&mut c);
        }
        // 脏区逻辑原点 (12,12)（4 的倍数 → 12×1.5=18 整数），物理 (18,18)，大小 60×60。
        let mut sub = Pixmap::new(60, 60).unwrap();
        sub.fill(tiny_skia::Color::WHITE);
        {
            let mut eng = crate::text::NullTextEngine;
            let mut c = SkiaCanvas::with_text_offset(&mut sub, &mut eng, s, Point::new(12, 12));
            draw(&mut c);
        }
        for y in 0..60u32 {
            for x in 0..60u32 {
                let f = full.pixel(18 + x, 18 + y).unwrap();
                let g = sub.pixel(x, y).unwrap();
                assert_eq!(
                    (f.red(), f.green(), f.blue(), f.alpha()),
                    (g.red(), g.green(), g.blue(), g.alpha()),
                    "1.5× 对齐 offset 下像素 ({x},{y}) 应逐像素一致"
                );
            }
        }
    }

    /// 水平线性渐变：左缘偏蓝、右缘偏红，证属过渡而非纯色。
    #[test]
    fn fill_round_rect_linear_gradient_left_to_right() {
        let mut pm = Pixmap::new(100, 40).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut pm);
            let g = crate::render::Gradient::linear(
                (0.0, 0.5),
                (1.0, 0.5),
                vec![(0.0, Color::hex(0x0000FF)), (1.0, Color::hex(0xFF0000))],
            );
            c.fill_round_rect(
                0.0,
                0.0,
                100.0,
                40.0,
                8.0,
                &crate::render::Paint::gradient(g),
            );
        }
        let (lr, _lg, lb) = px(&pm, 6, 20);
        let (rr, _rg, rb) = px(&pm, 93, 20);
        assert!(lb > lr, "左缘应偏蓝（b>r），实得 r={lr} b={lb}");
        assert!(rr > rb, "右缘应偏红（r>b），实得 r={rr} b={rb}");
    }

    /// 径向渐变：中心亮、边缘暗（证圆心向外过渡）。
    #[test]
    fn fill_rect_radial_gradient_center_to_edge() {
        let mut pm = Pixmap::new(60, 60).unwrap();
        pm.fill(tiny_skia::Color::BLACK);
        {
            let mut c = SkiaCanvas::new(&mut pm);
            let g = crate::render::Gradient::radial(
                (0.5, 0.5),
                1.0,
                vec![(0.0, Color::hex(0xFFFFFF)), (1.0, Color::hex(0x000000))],
            );
            c.fill_rect(0.0, 0.0, 60.0, 60.0, &crate::render::Paint::gradient(g));
        }
        let (cr, _, _) = px(&pm, 30, 30);
        let (er, _, _) = px(&pm, 3, 3);
        assert!(cr > er + 80, "圆心应明显比边角亮，实得 中心={cr} 边角={er}");
    }

    /// 离屏层 opacity：50% 红块合成到白底 → 粉色（r 高、g/b 被抬升）。
    #[test]
    fn push_pop_layer_composites_with_opacity() {
        let mut pm = Pixmap::new(40, 40).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut pm);
            c.push_layer(0.5);
            c.fill_rect(0.0, 0.0, 40.0, 40.0, &Paint::fill(Color::hex(0xFF0000)));
            c.pop_layer();
        }
        let (r, g, b) = px(&pm, 20, 20);
        assert!(r > 240, "红通道应高，实得 {r}");
        assert!(
            g > 100 && g < 200,
            "绿应被白底抬到中段（50% 合成），实得 {g}"
        );
        assert!(b > 100 && b < 200, "蓝应被白底抬到中段，实得 {b}");
    }

    /// 一段带圆角、投影、裁剪与嵌套层的绘制：`bounded` 时层按内容范围开，否则整窗。
    fn layered_scene(c: &mut SkiaCanvas, bounded: bool) {
        let push = |c: &mut SkiaCanvas, o: f32, r: Rect| {
            if bounded {
                c.push_layer_in(o, r)
            } else {
                c.push_layer(o)
            }
        };
        c.save();
        // 裁剪四边都不在 4 像素网格上：层按网格外扩出去的那一圈必须靠层内重建的裁剪兜住。
        c.clip_rect(Rect::new(6, 6, 87, 67)); // 层范围有一截落在裁剪外
        push(c, 0.6, Rect::new(10, 10, 100, 60).inflate(16));
        c.draw_shadow(20.0, 20.0, 50.0, 30.0, 6.0, 10.0, Color::rgba(0, 0, 0, 160));
        c.fill_round_rect(
            20.0,
            20.0,
            50.0,
            30.0,
            6.0,
            &Paint::fill(Color::hex(0x3366CC)),
        );
        c.fill_rect(
            13.0,
            52.5,
            90.0,
            7.3,
            &Paint::fill(Color::rgba(200, 30, 30, 200)),
        );
        push(c, 0.5, Rect::new(40, 30, 30, 20)); // 层套层
        c.fill_rect(40.0, 30.0, 30.0, 20.0, &Paint::fill(Color::hex(0x22AA44)));
        c.pop_layer();
        c.pop_layer();
        c.restore();
    }

    /// 按矩形分配的层与整窗层**逐像素一致**：整窗帧与局部帧（画布带原点偏移）、
    /// 100% / 125% / 150% 缩放、层范围部分落在裁剪外、层套层。
    #[test]
    fn bounded_layer_matches_full_layer() {
        for scale in [1.0f32, 1.25, 1.5] {
            for offset in [Point::new(0, 0), Point::new(8, 4)] {
                let render = |bounded: bool| {
                    let (w, h) = ((120.0 * scale) as u32, (90.0 * scale) as u32);
                    let mut pm = Pixmap::new(w, h).unwrap();
                    pm.fill(tiny_skia::Color::WHITE);
                    {
                        let mut eng = crate::text::NullTextEngine;
                        let mut c = SkiaCanvas::with_text_offset(&mut pm, &mut eng, scale, offset);
                        layered_scene(&mut c, bounded);
                    }
                    pm.data().to_vec()
                };
                let bounded = render(true);
                assert!(
                    bounded == render(false),
                    "scale={scale} offset={offset:?}：按矩形开的层与整窗层像素不一致"
                );
                // 独立判据（整窗层与按矩形层现在走同一条路径，互相比较发现不了两边一起错）：
                // 裁剪矩形 (6,6,87,67) 之外一个像素都不能被画到。
                let w = (120.0 * scale) as usize;
                let clip = Rect::new(6, 6, 87, 67)
                    .offset(-offset.x, -offset.y)
                    .scaled(scale);
                let leaked = bounded
                    .chunks(4)
                    .enumerate()
                    .filter(|(i, p)| {
                        let (x, y) = ((i % w) as i32, (i / w) as i32);
                        !clip.inflate(1).contains(Point::new(x, y)) && p != &[255, 255, 255, 255]
                    })
                    .count();
                assert_eq!(leaked, 0, "scale={scale} offset={offset:?}：画到了裁剪之外");
            }
        }
    }

    /// 假文字引擎：把文字 rect（与 clip 求交后）按缩放画成实心块。真实引擎在测试里跑不起来，
    /// 而 `NullTextEngine` 什么都不画——层内传给引擎的 rect / clip 偏移就完全量不到了。
    struct BoxText(f32);

    impl crate::text::TextEngine for BoxText {
        fn measure(
            &mut self,
            text: &str,
            ts: &crate::text::TextStyle,
            max_width: Option<f32>,
        ) -> crate::geometry::Size {
            crate::text::NullTextEngine.measure(text, ts, max_width)
        }
        fn draw(
            &mut self,
            pixmap: &mut Pixmap,
            _text: &str,
            rect: Rect,
            color: Color,
            _align: crate::spec::Align,
            _ts: &crate::text::TextStyle,
            clip: Option<Rect>,
        ) {
            let r = match clip {
                Some(c) => rect.intersect(&c),
                None => rect,
            }
            .scaled(self.0);
            if let Some(rr) =
                tiny_skia::Rect::from_xywh(r.x as f32, r.y as f32, r.w as f32, r.h as f32)
            {
                let mut p = SkPaint::default();
                p.set_color(to_sk_color(color));
                pixmap.fill_rect(rr, &p, Transform::identity(), None);
            }
        }
    }

    /// 图元、投影、多边形、文字、裁剪的混合场景。
    fn mixed_scene(c: &mut SkiaCanvas) {
        c.save();
        c.clip_rect(Rect::new(7, 5, 97, 75));
        c.draw_shadow(20.0, 18.0, 50.0, 30.0, 6.0, 5.0, Color::rgba(0, 0, 0, 140));
        c.fill_round_rect(
            20.0,
            18.0,
            50.0,
            30.0,
            6.0,
            &Paint::fill(Color::hex(0x3366CC)),
        );
        c.fill_rect(
            11.3,
            52.6,
            95.0,
            7.2,
            &Paint::fill(Color::rgba(200, 30, 30, 200)),
        );
        c.fill_polygon(
            &[&[(80.0, 10.0), (110.0, 40.0), (75.0, 45.0)]],
            &Paint::fill(Color::hex(0x22AA44)),
        );
        let ts = crate::text::TextStyle::new(12.0);
        c.draw_text(
            "文字",
            Rect::new(30, 62, 60, 14),
            Color::hex(0x884400),
            crate::spec::Align::Start,
            &ts,
        );
        c.restore();
    }

    /// opacity = 1 入层与直接绘制一致——包括 110%、130% 这类非 25% 步进的缩放与局部帧原点。
    /// 层若在合成时差了亚像素，淡入结束、层撤掉那一帧内容会跳一下（实测差几十级）。
    /// 容差 3 级：入层多一次 8 位量化（半透明边缘先存进层再合成），±1～2 级是固有的。
    #[test]
    fn opaque_layer_equals_direct_drawing() {
        for scale in [1.0f32, 1.1, 1.25, 1.3, 1.5, 1.75] {
            for offset in [Point::new(0, 0), Point::new(8, 4)] {
                let render = |layered: bool| {
                    let (w, h) = ((130.0 * scale) as u32, (95.0 * scale) as u32);
                    let mut pm = Pixmap::new(w, h).unwrap();
                    pm.fill(tiny_skia::Color::WHITE);
                    {
                        let mut eng = BoxText(scale);
                        let mut c = SkiaCanvas::with_text_offset(&mut pm, &mut eng, scale, offset);
                        if layered {
                            // 原点 (4,4) 在 110% / 130% 下不是整物理像素，逼出退回整窗层那一支。
                            c.push_layer_in(1.0, Rect::new(4, 4, 124, 88));
                        }
                        mixed_scene(&mut c);
                        if layered {
                            c.pop_layer();
                        }
                    }
                    pm.data().to_vec()
                };
                let (a, b) = (render(true), render(false));
                let worst = a.iter().zip(&b).map(|(x, y)| x.abs_diff(*y)).max().unwrap();
                assert!(
                    worst <= 3,
                    "scale={scale} offset={offset:?}：opacity=1 入层与直接绘制最大差 {worst} 级"
                );
            }
        }
    }

    /// 层范围完全落在画布外（空层）时，高缩放下层内照常调用各种图元也不得 panic，
    /// 且画面不受影响。空层若把原点挪到远处当哨兵，`(x - offset) × scale` 会越过 i32。
    #[test]
    fn empty_layer_is_inert_at_high_scale() {
        for scale in [4.0f32, 5.0] {
            let mut pm = Pixmap::new(200, 200).unwrap();
            pm.fill(tiny_skia::Color::WHITE);
            let before = pm.data().to_vec();
            {
                let mut eng = BoxText(scale);
                let mut c = SkiaCanvas::with_text(&mut pm, &mut eng, scale);
                c.push_layer_in(0.5, Rect::new(5_000, 5_000, 40, 40));
                c.save();
                c.clip_rect(Rect::new(5_000, 5_000, 20, 20));
                c.push_layer_in(0.5, Rect::new(5_000, 5_000, 10, 10));
                mixed_scene(&mut c);
                c.pop_layer();
                c.restore();
                mixed_scene(&mut c);
                c.pop_layer();
            }
            assert!(
                pm.data() == &before[..],
                "scale={scale}：空层内的绘制不得落到画布上"
            );
        }
    }

    /// 缩放合成：40×40 红块绕自身中心按 0.5 合成，成品是居中的 20×20；100% 与 125%、
    /// 按范围开层与整窗层都一样。
    #[test]
    fn scaled_layer_shrinks_around_pivot() {
        for scale in [1.0f32, 1.25] {
            for bounded in [true, false] {
                let n = (100.0 * scale) as u32;
                let mut pm = Pixmap::new(n, n).unwrap();
                pm.fill(tiny_skia::Color::WHITE);
                {
                    let mut eng = crate::text::NullTextEngine;
                    let mut c = SkiaCanvas::with_text(&mut pm, &mut eng, scale);
                    let b = if bounded {
                        Rect::new(30, 30, 40, 40)
                    } else {
                        Rect::new(0, 0, 100, 100)
                    };
                    c.push_layer_scaled(1.0, b, 0.5, (50.0, 50.0));
                    c.fill_rect(30.0, 30.0, 40.0, 40.0, &Paint::fill(Color::hex(0xFF0000)));
                    c.pop_layer();
                }
                let red = |x: f32, y: f32| {
                    let (r, g, _) = px(&pm, (x * scale) as u32, (y * scale) as u32);
                    r > 200 && g < 60
                };
                let tag = format!("scale={scale} bounded={bounded}");
                assert!(
                    red(50.0, 50.0) && red(42.0, 42.0) && red(58.0, 58.0),
                    "{tag}：中心 20×20 应是红"
                );
                assert!(
                    !red(35.0, 50.0) && !red(50.0, 35.0) && !red(65.0, 65.0),
                    "{tag}：缩小后外圈应露出白底"
                );
            }
        }
    }

    /// 缩放合成在局部帧（画布带原点偏移）与层套层里，与整帧单层逐像素一致：出层时 `offset`
    /// 已切回父目标的原点，平移与支点都按它换算。
    #[test]
    fn scaled_layer_is_frame_and_nesting_independent() {
        let draw = |scale: f32, offset: Point, nested: bool| {
            let n = (100.0 * scale).round() as u32;
            let (ox, oy) = (
                (offset.x as f32 * scale).round() as u32,
                (offset.y as f32 * scale).round() as u32,
            );
            let mut pm = Pixmap::new(n - ox, n - oy).unwrap();
            pm.fill(tiny_skia::Color::WHITE);
            {
                let mut eng = crate::text::NullTextEngine;
                let mut c = SkiaCanvas::with_text_offset(&mut pm, &mut eng, scale, offset);
                if nested {
                    c.push_layer_in(0.9, Rect::new(0, 0, 100, 100));
                }
                c.push_layer_scaled(0.8, Rect::new(10, 10, 80, 80), 0.6, (50.0, 50.0));
                c.draw_shadow(30.0, 30.0, 40.0, 40.0, 4.0, 4.0, Color::rgba(0, 0, 0, 160));
                c.fill_rect(30.0, 30.0, 40.0, 40.0, &Paint::fill(Color::hex(0xFF0000)));
                c.pop_layer();
                if nested {
                    c.pop_layer();
                }
            }
            (pm, ox, oy)
        };
        for scale in [1.0f32, 1.25, 1.5] {
            for nested in [false, true] {
                let (full, _, _) = draw(scale, Point::new(0, 0), nested);
                let (local, ox, oy) = draw(scale, Point::new(20, 20), nested);
                // 容差 2 级：两边的层原点不同（局部帧的层被裁到画布范围），双线性采样位置的
                // 浮点舍入不同，边缘像素会差 ±1；错位（支点或平移算错）会差几十级。
                let worst = (0..local.height())
                    .flat_map(|y| (0..local.width()).map(move |x| (x, y)))
                    .map(|(x, y)| {
                        let a = local.pixel(x, y).unwrap();
                        let b = full.pixel(x + ox, y + oy).unwrap();
                        [
                            a.red().abs_diff(b.red()),
                            a.green().abs_diff(b.green()),
                            a.blue().abs_diff(b.blue()),
                        ]
                        .into_iter()
                        .max()
                        .unwrap()
                    })
                    .max()
                    .unwrap();
                assert!(
                    worst <= 2,
                    "scale={scale} nested={nested}：局部帧与整帧的缩放合成最大差 {worst} 级"
                );
            }
        }
    }

    /// 按 `shadow_reach` 给出的范围开层，投影的淡尾完整保留；只按 1×blur 开就会被截掉
    /// （对照组，证明这条判据量得到截断）。
    #[test]
    fn shadow_reach_covers_the_blur_tail() {
        let (x, y, w, h, blur) = (60.0, 50.0, 40.0, 30.0, 8.0);
        let draw = |bounds: Option<Rect>| {
            let mut pm = Pixmap::new(220, 180).unwrap();
            pm.fill(tiny_skia::Color::WHITE);
            {
                let mut c = SkiaCanvas::new(&mut pm);
                match bounds {
                    Some(b) => c.push_layer_in(0.7, b),
                    None => c.push_layer(0.7),
                }
                c.draw_shadow(x, y, w, h, 6.0, blur, Color::rgba(0, 0, 0, 200));
                c.pop_layer();
            }
            pm.data().to_vec()
        };
        let rect = Rect::new(x as i32, y as i32, w as i32, h as i32);
        let full = draw(None);
        let reach = crate::render::shadow_reach(0.0, blur, 0.0, 0.0);
        assert!(
            draw(Some(rect.inflate(reach))) == full,
            "按 shadow_reach 开层应完整"
        );
        assert!(
            draw(Some(rect.inflate(blur as i32))) != full,
            "对照：只按 1×blur 开层会截掉淡尾"
        );
    }

    /// 子缓冲只随边界走，不随窗口：大窗口里一个 40×20 的淡入只开 40×20（按网格外扩）。
    #[test]
    fn bounded_layer_allocates_only_its_bounds() {
        let mut pm = Pixmap::new(1600, 1000).unwrap();
        let mut c = SkiaCanvas::new(&mut pm);
        c.push_layer_in(0.5, Rect::new(101, 203, 40, 20));
        let px = LAYER_PIXELS.with(|c| c.get());
        c.pop_layer();
        assert!(px <= 48 * 28, "40×20 的层应只开约 40×20，实开 {px} 像素");
        c.push_layer(0.5);
        let full = LAYER_PIXELS.with(|c| c.get());
        c.pop_layer();
        assert_eq!(full, 1600 * 1000, "整窗层照旧是整窗");
    }

    /// 投影：矩形外有柔化渐隐（紧邻边缘变暗、远处保持白）。
    #[test]
    fn draw_shadow_produces_soft_halo() {
        let mut pm = Pixmap::new(120, 120).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut pm);
            c.draw_shadow(40.0, 40.0, 40.0, 40.0, 8.0, 10.0, Color::rgba(0, 0, 0, 180));
        }
        // 投影矩形中心应明显变暗。
        let (cr, _, _) = px(&pm, 60, 60);
        assert!(cr < 120, "投影中心应变暗，实得 {cr}");
        // 紧邻矩形外缘（约 6px 外）应处于柔化过渡（介于暗与白之间）。
        let (er, _, _) = px(&pm, 86, 60);
        assert!(er > 130 && er < 252, "外缘应为柔化过渡，实得 {er}");
        // 远角应保持纯白（未被投影波及）。
        let (fr, _, _) = px(&pm, 4, 4);
        assert!(fr > 250, "远角应保持白，实得 {fr}");
    }

    /// 投影外缘必须**渐隐到底**，不能在某一圈上突然截断。
    ///
    /// ★ 回归：阴影 pixmap 的 margin 曾按 `2×半径` 留（以为 3 趟 box-blur 的可见扩散只有
    /// 1.5 倍），而每趟各扩散一个半径、总共 3 倍——尾部被 pixmap 边界切掉，阴影最外圈
    /// 留下一道直角硬边。判据取尾部而非每一步：紧邻矩形处梯度本就陡（从实心到渐隐），
    /// 而截断的特征很具体——渐隐还没走到 0 就没了，"最后一个可见暗度"仍是个大数。
    #[test]
    fn shadow_fades_out_without_a_hard_cutoff_ring() {
        let mut pm = Pixmap::new(400, 400).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut pm);
            // 半径取得比默认大：截断随半径放大，小半径下未必看得出来。
            c.draw_shadow(
                150.0,
                150.0,
                100.0,
                100.0,
                10.0,
                18.0,
                Color::rgba(0, 0, 0, 180),
            );
        }
        // 从矩形右缘向外逐像素取样，记录暗度（255-r，越大越暗）。
        let dark: Vec<i32> = (250..399).map(|x| 255 - px(&pm, x, 200).0 as i32).collect();
        for i in 1..dark.len() {
            assert!(
                dark[i] <= dark[i - 1] + 1,
                "暗度应向外单调递减，第 {i} 步从 {} 跳到 {}",
                dark[i - 1],
                dark[i]
            );
        }
        let last = dark.iter().rposition(|&d| d > 0).expect("阴影应有可见范围");
        assert!(
            dark[last] <= 2,
            "渐隐尾部最后一个可见暗度为 {}（在第 {last} 像素处），说明模糊被 pixmap 边界切断——\
             渐隐走完的话末端应几乎归零",
            dark[last]
        );
        assert!(
            dark[0] > 10,
            "紧邻边缘应有可见暗度（否则这条测试没测到东西）"
        );
        assert_eq!(*dark.last().unwrap(), 0, "足够远处应回到纯白");
    }

    /// 复现进度条精确场景：with_text + 真实几何，薄裁剪带 + 圆角填充。
    #[test]
    fn thin_clip_rect_with_engine_and_offset() {
        let mut pm = Pixmap::new(320, 280).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        let mut eng = crate::text::NullTextEngine;
        {
            let mut c = SkiaCanvas::with_text(&mut pm, &mut eng, 1.0);
            c.save();
            c.clip_rect(Rect::new(22, 42, 276, 6));
            // 进度滑块：x=22+6.37, y=42, w=96.6, h=6, r=3
            c.fill_round_rect(
                28.37,
                42.0,
                96.6,
                6.0,
                3.0,
                &Paint::fill(Color::hex(0x4C8BF5)),
            );
            c.restore();
        }
        let (r, g, b) = px(&pm, 60, 44);
        assert!(
            b > 180 && r < 140,
            "进度滑块应在裁剪带内显现，实得 ({r},{g},{b})"
        );
    }

    /// 记 `draw` 调用次数的引擎：剔除只决定"进不进引擎"，数调用即可判定。
    struct CountingEngine(usize);
    impl crate::text::TextEngine for CountingEngine {
        fn measure(
            &mut self,
            _: &str,
            ts: &crate::text::TextStyle,
            _: Option<f32>,
        ) -> crate::geometry::Size {
            crate::geometry::Size::new(10, ts.size.ceil() as i32)
        }
        fn draw(
            &mut self,
            _: &mut Pixmap,
            _: &str,
            _: Rect,
            _: Color,
            _: Align,
            _: &crate::text::TextStyle,
            _: Option<Rect>,
        ) {
            self.0 += 1;
        }
    }

    /// 在局部帧（子 pixmap 原点 `origin`、尺寸 `w×h` 逻辑像素）里画一次文字，返回进没进引擎。
    fn text_reaches_engine(origin: Point, w: u32, h: u32, rect: Rect) -> bool {
        text_reaches_engine_at(1.0, origin, w, h, rect)
    }

    fn text_reaches_engine_at(scale: f32, origin: Point, w: u32, h: u32, rect: Rect) -> bool {
        let mut pm = Pixmap::new((w as f32 * scale) as u32, (h as f32 * scale) as u32).unwrap();
        let mut eng = CountingEngine(0);
        {
            let mut c = SkiaCanvas::with_text_offset(&mut pm, &mut eng, scale, origin);
            c.draw_text(
                "字",
                rect,
                Color::rgb(0, 0, 0),
                Align::Start,
                &crate::text::TextStyle::new(14.0),
            );
        }
        eng.0 == 1
    }

    /// ★ 回归：rect 比文本盒矮是引擎契约允许的（装不下即顶对齐、向下溢出），局部帧的
    /// 剔除不能因此把字丢掉。
    ///
    /// 下游为关掉垂直居中把 rect 高写成 1：整窗帧正常，局部帧的可绘区域只是光标那条
    /// 窄脏区，与 1px 的 rect 不相交 → 整行不进引擎 → "光标左右各半个字被底色盖住"。
    #[test]
    fn short_rect_text_survives_partial_frame_cull() {
        // 文字 rect 在 y=100、高 1；脏区是它正下方 8px 起的一条（仍在第一行字形内）。
        let rect = Rect::new(10, 100, 80, 1);
        assert!(
            text_reaches_engine(Point::new(0, 108), 120, 8, rect),
            "向下溢出的字形落在脏区里，却被按 1px 的 rect 剔掉了"
        );
    }

    /// 对照：真正远离可绘区域的文字仍然被剔除——放宽的只是一行溢出，不是取消剔除
    /// （滚动列表的视口外行全靠它省排版）。
    #[test]
    fn far_away_text_is_still_culled() {
        let rect = Rect::new(10, 100, 80, 1);
        assert!(
            !text_reaches_engine(Point::new(0, 200), 120, 8, rect),
            "脏区远在下方 100px，文字不该进引擎"
        );
        assert!(
            !text_reaches_engine(Point::new(0, 40), 120, 8, rect),
            "脏区在上方（字只会向下溢出），文字不该进引擎"
        );
    }

    /// 高 DPI 下同样成立：剔除链是"逻辑放宽 → ×scale → 物理余量"，取整只在这里出现。
    /// 脏区紧贴两行上界之内（溢出的第二行）应进引擎，紧贴之外应被剔。
    #[test]
    fn short_rect_cull_holds_at_2x() {
        let rect = Rect::new(10, 100, 80, 1);
        // 14px 字、两行上界 28 → 字形可能范围 [100, 128)。
        assert!(
            text_reaches_engine_at(2.0, Point::new(0, 124), 120, 4, rect),
            "2x 下两行上界之内的脏区应进引擎"
        );
        assert!(
            !text_reaches_engine_at(2.0, Point::new(0, 140), 120, 4, rect),
            "2x 下两行上界之外 12px 的脏区不该进引擎"
        );
    }

    fn paint_corners(scale: f32, stroke: Option<f32>, c: crate::geometry::Corners) -> Pixmap {
        let n = (100.0 * scale) as u32;
        let mut pm = Pixmap::new(n, n).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        let mut eng = crate::text::NullTextEngine;
        let mut cv = SkiaCanvas::with_text(&mut pm, &mut eng, scale);
        let p = Paint::fill(Color::BLACK);
        match stroke {
            None => cv.fill_round_rect_corners(10.0, 10.0, 80.0, 60.0, c, &p),
            Some(w) => cv.stroke_round_rect_corners(10.0, 10.0, 80.0, 60.0, c, w, &p),
        }
        pm
    }

    /// 四角不同的描边（折线环带）与四角相同的描边（`stroke_round_rect`）在直边上的横截面
    /// 逐像素一致：两条路径的线宽都要按同一规则取整数物理像素，否则同一个框换个圆角就
    /// 变粗变细（125% 下 1 逻辑像素：一边 1 列实色，一边 1.25 列带半透明边）。
    #[test]
    fn stroke_corners_width_matches_uniform_stroke() {
        use crate::geometry::Corners;
        for s in [1.25f32, 1.5, 1.75] {
            // 1.5 而非 1.4：150% 下 1.4 宽旧路径画 2.1 列，那 0.1 列被抗锯齿采样量化掉，区分不出
            for w in [1.0f32, 1.5] {
                let mixed = paint_corners(s, Some(w), Corners::top(16.0));
                let uniform = paint_corners(s, Some(w), Corners::all(16.0));
                // 左边直段中部那一行，从框外到框内的 8 列
                let y = (40.0 * s) as u32;
                let x0 = (8.0 * s) as u32;
                let row = |pm: &Pixmap| (x0..x0 + 8).map(|x| px(pm, x, y).0).collect::<Vec<_>>();
                // 容差 8 级：路径描边的光栅化在边缘留一两级浮点残余；线宽不一时多数组合
                // 差 0.25 列以上（≥ 60 级），差得更少的会被抗锯齿采样量化掉、由别的组合兜住
                let (m, u) = (row(&mixed), row(&uniform));
                assert!(
                    m.iter().zip(&u).all(|(a, b)| a.abs_diff(*b) <= 8),
                    "s={s} w={w}：两条描边路径线宽不一\n  四角不同 {m:?}\n  四角相同 {u:?}"
                );
            }
        }
    }

    /// 四角各自半径：直角的那个角贴到顶点都有墨，圆的角在顶点处留白；非整数 DPI 同样成立。
    #[test]
    fn fill_round_rect_corners_squares_only_the_zero_corner() {
        use crate::geometry::Corners;
        let c = Corners {
            bottom_left: 0.0,
            ..Corners::all(20.0)
        };
        for s in [1.0f32, 1.25, 2.0] {
            let pm = paint_corners(s, None, c);
            let at = |x: f32, y: f32| px(&pm, (x * s) as u32, (y * s) as u32);
            let (ink, blank) = ((0, 0, 0), (255, 255, 255));
            assert_eq!(at(11.0, 68.5), ink, "s={s}：左下角是直角，顶点处要有墨");
            for (x, y, which) in [
                (11.0, 11.0, "左上"),
                (88.5, 11.0, "右上"),
                (88.5, 68.5, "右下"),
            ] {
                assert_eq!(at(x, y), blank, "s={s}：{which}角是圆的，顶点处应留白");
            }
            assert_eq!(at(50.0, 40.0), ink, "s={s}：中心要填");
            assert_eq!(
                at(18.0, 18.0),
                ink,
                "s={s}：圆弧内侧要填（距圆心约 17 < r=20）"
            );
        }
    }

    /// 四角相同时必须逐像素等同统一半径版——转过去而不是走折线，两条路径不得并存出差。
    #[test]
    fn uniform_corners_match_fill_round_rect_exactly() {
        for s in [1.0f32, 1.5] {
            let a = paint_corners(s, None, crate::geometry::Corners::all(12.0));
            let n = (100.0 * s) as u32;
            let mut b = Pixmap::new(n, n).unwrap();
            b.fill(tiny_skia::Color::WHITE);
            let mut eng = crate::text::NullTextEngine;
            SkiaCanvas::with_text(&mut b, &mut eng, s).fill_round_rect(
                10.0,
                10.0,
                80.0,
                60.0,
                12.0,
                &Paint::fill(Color::BLACK),
            );
            assert!(
                a.data() == b.data(),
                "s={s}：统一半径应与 fill_round_rect 逐像素一致"
            );
        }
    }

    /// 描边是环带：边上有墨、里面空；直角那个角的外顶点有墨，内缘也是直角。
    #[test]
    fn stroke_round_rect_corners_is_a_ring() {
        use crate::geometry::Corners;
        let c = Corners::top(16.0);
        for s in [1.0f32, 1.25] {
            let pm = paint_corners(s, Some(4.0), c);
            let at = |x: f32, y: f32| px(&pm, (x * s) as u32, (y * s) as u32);
            let (ink, blank) = ((0, 0, 0), (255, 255, 255));
            assert_eq!(at(50.0, 40.0), blank, "s={s}：环内应空");
            assert_eq!(at(50.0, 12.0), ink, "s={s}：上边有墨");
            assert_eq!(at(11.0, 40.0), ink, "s={s}：左边有墨");
            assert_eq!(at(11.0, 68.5), ink, "s={s}：左下直角外顶点有墨");
            assert_eq!(
                at(15.0, 64.0),
                blank,
                "s={s}：直角内缘也是直角，内顶点外侧即空"
            );
            assert_eq!(at(11.0, 11.0), blank, "s={s}：左上是圆角，外顶点留白");
        }
    }

    // ---- 圆角裁剪（clip_round_rect）----

    fn is_white((r, g, b): (u8, u8, u8)) -> bool {
        r > 240 && g > 240 && b > 240
    }
    fn is_red((r, g, b): (u8, u8, u8)) -> bool {
        r > 200 && g < 60 && b < 60
    }

    /// 在 60×60 白底上：圆角裁剪 (10,10,40,40) r=12 内执行 `draw`，返回画布。
    fn round_clipped(
        radii: crate::geometry::Corners,
        draw: impl FnOnce(&mut SkiaCanvas),
    ) -> Pixmap {
        let mut pm = Pixmap::new(60, 60).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut pm);
            c.save();
            c.clip_round_rect(Rect::new(10, 10, 40, 40), radii);
            draw(&mut c);
            c.restore();
        }
        pm
    }

    const RED: Color = Color::rgb(255, 0, 0);

    /// 不透明纯色走 `fast_fill_rect` 快路：四角区必须退回读 mask，角点留白。
    #[test]
    fn round_clip_cuts_corners_of_opaque_fast_fill() {
        let pm = round_clipped(crate::geometry::Corners::all(12.0), |c| {
            c.fill_rect(0.0, 0.0, 60.0, 60.0, &Paint::fill(RED));
        });
        for (x, y) in [(11, 11), (48, 11), (48, 48), (11, 48)] {
            assert!(
                is_white(px(&pm, x, y)),
                "({x},{y}) 在圆角外应留白，实得 {:?}",
                px(&pm, x, y)
            );
        }
        // 直边中点与中心照常落笔；外框之外照常裁掉。
        for (x, y) in [(10, 30), (30, 10), (49, 30), (30, 30)] {
            assert!(
                is_red(px(&pm, x, y)),
                "({x},{y}) 应为红，实得 {:?}",
                px(&pm, x, y)
            );
        }
        assert!(is_white(px(&pm, 5, 30)), "外框外应裁掉");
    }

    /// 半透明纯色走快路的另一支（整数域 source-over），同样要认出四角区。
    #[test]
    fn round_clip_cuts_corners_of_translucent_fast_fill() {
        let pm = round_clipped(crate::geometry::Corners::all(12.0), |c| {
            c.fill_rect(
                0.0,
                0.0,
                60.0,
                60.0,
                &Paint::fill(Color::rgba(255, 0, 0, 128)),
            );
        });
        assert!(is_white(px(&pm, 11, 11)), "半透明填充也不得画进圆角外");
        let (r, g, _) = px(&pm, 30, 30);
        assert!(
            r > 240 && g < 160,
            "中心应是半透明红，实得 {:?}",
            px(&pm, 30, 30)
        );
    }

    /// 只碰直边、不碰四角区的填充仍走快路且结果正确（判据不能误伤）。
    #[test]
    fn round_clip_fill_away_from_corners_is_exact() {
        let pm = round_clipped(crate::geometry::Corners::all(12.0), |c| {
            c.fill_rect(0.0, 25.0, 60.0, 10.0, &Paint::fill(RED));
        });
        assert!(
            is_red(px(&pm, 10, 30)) && is_red(px(&pm, 49, 30)),
            "直边处应落笔到外框边"
        );
        assert!(
            is_white(px(&pm, 9, 30)) && is_white(px(&pm, 50, 30)),
            "外框外应裁掉"
        );
    }

    /// 圆角卡片里的滚动视口：其后嵌套的 clip_rect 必须保住外层圆角。
    #[test]
    fn nested_clip_rect_keeps_outer_round_corners() {
        let pm = round_clipped(crate::geometry::Corners::all(12.0), |c| {
            c.save();
            // 视口下半截：左下、右下两角仍须是圆的。
            c.clip_rect(Rect::new(0, 30, 60, 30));
            c.fill_rect(0.0, 0.0, 60.0, 60.0, &Paint::fill(RED));
            c.restore();
        });
        assert!(
            is_white(px(&pm, 11, 48)) && is_white(px(&pm, 48, 48)),
            "嵌套矩形裁剪丢了外层圆角"
        );
        assert!(is_white(px(&pm, 30, 20)), "嵌套矩形裁剪之外应留白");
        assert!(is_red(px(&pm, 30, 45)), "交集内应落笔");
    }

    /// 四角各异：只圆左上角时，右上角照常落笔。
    #[test]
    fn round_clip_honours_per_corner_radii() {
        let pm = round_clipped(crate::geometry::Corners::new(12.0, 0.0, 0.0, 0.0), |c| {
            c.fill_rect(0.0, 0.0, 60.0, 60.0, &Paint::fill(RED));
        });
        assert!(is_white(px(&pm, 11, 11)), "左上是圆角");
        assert!(is_red(px(&pm, 49, 10)), "右上是直角，角点应落笔");
    }

    /// 离屏层（子树 opacity）在层内重建裁剪时须带上圆角。
    #[test]
    fn round_clip_survives_into_layer() {
        let pm = round_clipped(crate::geometry::Corners::all(12.0), |c| {
            c.push_layer_in(0.5, Rect::new(0, 0, 60, 60));
            c.fill_rect(0.0, 0.0, 60.0, 60.0, &Paint::fill(RED));
            c.pop_layer();
        });
        assert!(
            is_white(px(&pm, 11, 11)),
            "层内绘制漏出了圆角，实得 {:?}",
            px(&pm, 11, 11)
        );
        let (r, g, _) = px(&pm, 30, 30);
        assert!(
            r > 240 && g < 160,
            "层内容应按 0.5 合成，实得 {:?}",
            px(&pm, 30, 30)
        );
    }

    /// 图片走自己的 O(dst) 裁剪 mask，碰到四角区时要乘上圆角 mask。
    #[test]
    fn round_clip_cuts_corners_of_image() {
        let red = [255u8, 0, 0, 255].repeat(4 * 4);
        let img = Image::from_rgba(4, 4, &red).unwrap();
        let pm = round_clipped(crate::geometry::Corners::all(12.0), |c| {
            c.draw_image(&img, Rect::new(0, 0, 60, 60), Fit::Fill, 0.0, 1.0);
        });
        assert!(
            is_white(px(&pm, 11, 11)),
            "图片画进了圆角外，实得 {:?}",
            px(&pm, 11, 11)
        );
        assert!(is_red(px(&pm, 30, 30)));
    }

    /// restore 撤销圆角裁剪：之后的绘制回到无裁剪。
    #[test]
    fn restore_drops_round_clip() {
        let mut pm = Pixmap::new(60, 60).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        {
            let mut c = SkiaCanvas::new(&mut pm);
            c.save();
            c.clip_round_rect(
                Rect::new(10, 10, 40, 40),
                crate::geometry::Corners::all(12.0),
            );
            c.restore();
            c.fill_rect(0.0, 0.0, 60.0, 60.0, &Paint::fill(RED));
        }
        assert!(is_red(px(&pm, 11, 11)) && is_red(px(&pm, 2, 2)));
    }

    /// 高 DPI：半径按 scale 放大（2x 下逻辑 r=12 → 物理 24）。
    #[test]
    fn round_clip_scales_radius_with_dpi() {
        let mut pm = Pixmap::new(120, 120).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        let mut engine = crate::text::NullTextEngine;
        {
            let mut c = SkiaCanvas::with_text(&mut pm, &mut engine, 2.0);
            c.save();
            c.clip_round_rect(
                Rect::new(10, 10, 40, 40),
                crate::geometry::Corners::all(12.0),
            );
            c.fill_rect(0.0, 0.0, 60.0, 60.0, &Paint::fill(RED));
            c.restore();
        }
        // 物理 (24,24) 离外框角 (20,20) 仅 4px，在 24px 圆角之外。
        assert!(
            is_white(px(&pm, 24, 24)),
            "2x 下圆角应按物理半径裁，实得 {:?}",
            px(&pm, 24, 24)
        );
        assert!(is_red(px(&pm, 60, 20)), "直边中点应落笔");
    }

    /// 嵌套裁剪完全避开四角区时丢掉圆角（性能）；碰到四角区时仍保住圆角（正确性）。
    #[test]
    fn nested_clip_away_from_corners_drops_rounds() {
        let mut pm = Pixmap::new(60, 60).unwrap();
        let mut c = SkiaCanvas::new(&mut pm);
        c.save();
        c.clip_round_rect(
            Rect::new(10, 10, 40, 40),
            crate::geometry::Corners::all(12.0),
        );
        c.save();
        c.clip_rect(Rect::new(25, 25, 10, 10));
        assert!(
            c.clips.last().unwrap().rounds.is_empty(),
            "中心小块不碰四角区，应丢掉圆角"
        );
        c.restore();
        c.save();
        c.clip_rect(Rect::new(0, 30, 60, 30));
        assert_eq!(
            c.clips.last().unwrap().rounds.len(),
            1,
            "碰到下方两角，须保住圆角"
        );
        c.restore();
        c.restore();
    }
}
