//! Direct2D / Direct3D11 / DXGI GPU 呈现后端（v1：仅清屏呈现，不画内容）。
//!
//! 链路：`D3D11CreateDevice`（硬件）→ `IDXGIDevice` → `IDXGIFactory2` →
//! flip-model `CreateSwapChainForHwnd` → `ID2D1Device`/`ID2D1DeviceContext`，
//! 每帧把 swapchain 后备缓冲绑为 D2D target、`Clear(bg)` 后 `Present`。
//!
//! 设计：设备创建任何环节失败 `try_create` 返回 `None`，调用方据此回退软后端，
//! **绝不 panic**。COM 对象（`ID2D1*`/`IDXGI*`/`ID3D11Device`）非 `Send`/`Sync`，
//! 必须在创建它们的 UI（STA）线程上使用——与 `DWriteEngine` 同样的单线程约束，
//! 故仅作普通结构体字段持有，不跨线程共享。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use windows::core::{Interface, HRESULT, PCWSTR};
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, DXGI_STATUS_OCCLUDED, HWND, S_OK};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_COMPOSITE_MODE_SOURCE_OVER,
    D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_FILL_MODE_WINDING, D2D1_GRADIENT_STOP,
    D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1Shadow, D2D1CreateFactory, ID2D1Bitmap1, ID2D1Brush, ID2D1Device, ID2D1DeviceContext,
    ID2D1Effect, ID2D1Factory1, ID2D1Geometry, ID2D1SolidColorBrush, D2D1_ANTIALIAS_MODE_ALIASED,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_BUFFER_PRECISION_8BPC_UNORM,
    D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT, D2D1_COLOR_SPACE_SRGB,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_INTERPOLATION_MODE_LINEAR,
    D2D1_LAYER_OPTIONS1_INITIALIZE_FROM_BACKGROUND, D2D1_LAYER_OPTIONS1_NONE,
    D2D1_LAYER_PARAMETERS1, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_PROPERTY_TYPE_FLOAT,
    D2D1_PROPERTY_TYPE_VECTOR4, D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT,
    D2D1_SHADOW_PROP_BLUR_STANDARD_DEVIATION, D2D1_SHADOW_PROP_COLOR,
    D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_ITALIC,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISurface, IDXGISwapChain1, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT, DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{InvalidateRect, ValidateRect};
use windows_numerics::{Matrix3x2, Vector2};

use super::{AppHandler, WinRenderBackend};
use crate::geometry::{Color, Size};
use crate::render::{Canvas, Gradient, Paint, RenderTarget};
use crate::text::dwrite::{
    apply_private_use, font_choice, registered_private_use_font, PrivateUseFont, ResolvedFamily,
    DEFAULT_FAMILY,
};

/// GPU 呈现后端。持有 D3D11/DXGI/D2D 的 COM 对象与 swapchain。
pub(super) struct D2DBackend {
    /// D3D11 设备（保活；DXGI/D2D 设备链均源自它）。
    #[allow(dead_code)]
    d3d_device: ID3D11Device,
    /// D2D 工厂（保活）。
    #[allow(dead_code)]
    d2d_factory: ID2D1Factory1,
    /// D2D 设备（保活；device context 源自它）。
    #[allow(dead_code)]
    d2d_device: ID2D1Device,
    /// flip-model swapchain：Present 与 ResizeBuffers 的目标。
    swapchain: IDXGISwapChain1,
    /// D2D 设备上下文：BeginDraw/Clear/EndDraw 与 SetTarget 的目标。
    context: ID2D1DeviceContext,
    /// 缓存的后备缓冲 D2D 位图：官方文档要求建一次、仅 resize 重建（每帧 CreateBitmapFromDxgiSurface
    /// 很贵且连续重绘下累积驱动内存）。resize 时置 None，下一帧 bind_target 重建。
    target_bitmap: Option<ID2D1Bitmap1>,
    /// 可复用纯色画刷：每次绘制前 `SetColor` 改色，避免逐图元建/销画刷。
    /// device-dependent 资源（设备丢失时随上下文一并重建——Task 11 处理丢失）。
    /// Task 11 注意：设备丢失重建 context 后必须重建此 brush（绑定旧 context，复用会绘制失败）。
    solid: ID2D1SolidColorBrush,
    /// 渐变画刷缓存：键为 (类型, 量化端点/半径, 量化 stops)，避免每帧重复 CreateGradientBrush。
    /// Task 11 注意：设备丢失重建 context 时必须 `grad_cache.clear()`——缓存的 `ID2D1Brush`
    /// 绑定到旧 context，复用会绘制失败/崩溃（solid brush 同理须重建）。
    grad_cache: HashMap<GradKey, ID2D1Brush>,
    /// DirectWrite 工厂：文字排版/绘制的入口（`CreateTextFormat`/`CreateTextLayout`）。
    /// device-**独立**资源（进程级系统字体缓存），设备丢失**无需**重建——
    /// 不同于 solid/渐变缓存，**别**放进 Task 11 的设备丢失重建清单。
    dwrite_factory: IDWriteFactory,
    /// 私用区回退字体（图标字体）：创建时从注册表取的快照，与软引擎同时同源，见
    /// [`registered_private_use_font`]。设备丢失重建时沿用，不重读。
    private_use: Option<PrivateUseFont>,
    /// TextFormat 缓存（键 `FormatKey`），与软引擎 `DWriteEngine::format` 同构。
    /// IDWriteTextFormat 亦 device-independent，设备丢失无需清空。对齐不进 key（在 layout 上设）。
    format_cache: HashMap<FormatKey, IDWriteTextFormat>,
    /// 文字 layout 缓存（键 `LayoutKey`）：`IDWriteTextLayout` 是重对象（字形整形/换行排版），
    /// 每帧每文字重建会 churn 驱动内存——官方文档明确要复用。device-independent，设备丢失无需清。
    layout_cache: HashMap<LayoutKey, IDWriteTextLayout>,
    /// 图片位图缓存：键 = `Image::cache_id()`（底层 `Rc<Pixmap>` 指针），值为上传到 GPU 的
    /// `ID2D1Bitmap1`。绝不每帧重建——图片每帧可画几十次，每次 `CreateBitmap` 会 churn 驱动内存
    /// 到几百 M（与 layout/grad 同源的内存累积坑）。device-**dependent**（绑定 context）：
    /// Task 11 设备丢失重建 context 时必须 `image_cache.clear()`（同 solid/grad_cache）。
    image_cache: ImageCache,
    /// `image_cache` 已占字节（见 [`IMAGE_CACHE_MAX_BYTES`]）。
    image_bytes: u64,
    /// 离屏烘焙用的第二个设备上下文：主帧 BeginDraw 期间主 ctx 禁止 SetTarget，故用独立 ctx
    /// 把「模糊后的阴影」一次性渲到离屏位图缓存。device-dependent，设备丢失随 `*self=fresh` 重建。
    bake_ctx: ID2D1DeviceContext,
    /// 阴影 GPU 模糊效果（lazy，建在 bake_ctx 上）：烘焙时复用，仅 cache-miss 跑一次。
    shadow_effect: Option<ID2D1Effect>,
    /// 烘焙后的阴影位图缓存：键见 [`ShadowKey`]，值为含模糊外扩 margin 的成品位图
    /// （走 9-slice 的那批是与元素尺寸无关的代理图）。
    /// 命中后主 ctx 每帧仅 `DrawImage` 合成、**不再跑模糊**（重对象算一次的复用纪律，根治每帧
    /// 重模糊累积驱动内存）。device-**dependent**：设备丢失重建时随 `*self=fresh` 清空。
    shadow_cache: HashMap<ShadowKey, ID2D1Bitmap1>,
    /// [`shadow_cache`](Self::shadow_cache) 已占的估算字节（像素数 × 4）。
    ///
    /// 按**字节**而非条数封顶：条数挡不住「一百张大图」。9-slice 之前，一张长卡片的
    /// 阴影成品是与卡片等大的位图（150% DPI 下 977×2312 就要 8.8MB），128 条的旧上限
    /// 允许它涨到 GB 级——设置页切几个 Tab 就吃掉上百 MB 正是这么来的。
    shadow_bytes: u64,
    /// 本后端所用共享设备链的代际。设备丢失重建时用于守卫 `invalidate_shared_device`
    /// （多窗下只失效自己那一代，不误清他窗已重建的新设备）。
    device_gen: u64,
    /// 设备丢失标志：`EndDraw`/`Present`/`ResizeBuffers` 返回 RECREATE_TARGET /
    /// DEVICE_REMOVED / DEVICE_RESET 时置真，下一帧 `paint` 据此整体重建（丢弃所有 COM
    /// 对象与缓存，重走 try_create）。
    lost: bool,
    /// 连续重建失败次数。超过 `MAX_RECREATE_FAILS` 时 `paint` 返回 true，由 `WindowState`
    /// 降级为软后端（避免设备永久不可用时无限重试空转）。
    recreate_fails: u32,
    /// 上一次 `Present` 返回了 `DXGI_STATUS_OCCLUDED`（帧没送到屏幕）。
    ///
    /// 遮挡本是 DXGI 的省电行为，窗口重新露出后 `Present` 应自行回到 `S_OK`。但实测有卡死的
    /// 情形：Z 序变化（置顶开关、退出全屏）后窗口明明可见，`Present` 却一直返回遮挡，画面
    /// 定格、输入照常——直到最小化再还原。还原时的 `ResizeBuffers` 才把它拉回来，故这里
    /// 下一帧主动重建一次后备缓冲。
    ///
    /// flip-model 下**不能**用文档里的 `DXGI_PRESENT_TEST` / `DXGI_PRESENT_RESTART` 轮询或恢复：
    /// 两者都返回 `DXGI_ERROR_INVALID_CALL`，误当成功后常规 `Present` 也跟着一直失败。
    occluded: bool,
    /// 本轮遮挡已经重建过一次后备缓冲。`Present` 回到 `S_OK`、或窗口 Z 序 / 激活态变化
    /// （[`rearm_occlusion`](WinRenderBackend::rearm_occlusion)）时清掉，允许再重建。
    ///
    /// 只重建一次而不是按次数封顶：窗口真被别的窗口整个盖住时，视频之类持续重绘的界面每帧
    /// 都会拿到遮挡，每帧重建全屏缓冲纯属浪费。光靠 `S_OK` 重新允许又不够：先被真盖住过一次
    /// 就把这次重建花掉了，之后 Z 序一变卡进遮挡态，就再没有机会恢复——所以 Z 序变化也算。
    occlusion_rebuilt: bool,
}

/// 连续重建失败上限：超过即放弃 GPU、降级软渲染。
const MAX_RECREATE_FAILS: u32 = 3;

/// TextFormat 缓存键：(解析后的家族名, 逻辑字号 bits, 字重, 斜体, 行高 bits)。
type FormatKey = (String, u32, u16, bool, Option<u32>);

/// 文字 layout 缓存键：(family 原值, text, 字号 bits, 字重, 斜体, 行高 bits, maxWidth bits,
/// maxHeight bits)。用原值而非解析结果做键，依赖「同一名字解析结果不变」，见 `FAMILY_CACHE`。
type LayoutKey = (String, String, u32, u16, bool, Option<u32>, u32, u32);

/// 烘焙阴影缓存键：(圆角 px, 模糊 bits, 颜色 rgba, 宽 px, 高 px)。
///
/// **尺寸两项通常是 0**：走 9-slice 的阴影只烘一张与元素尺寸无关的代理图（见
/// [`shadow_slices`]），于是「同圆角 + 同模糊 + 同色」的阴影全窗共用一条缓存——
/// 一页几十张卡片从前是几十张全尺寸位图，现在是一张几十 KB 的小图。
/// 只有窄到放不下两个圆角的元素才退回整张烘焙，那时才把真实尺寸写进键里区分。
type ShadowKey = (u32, u32, u32, u32, u32);

/// 阴影缓存字节上限（超出即整体清空重建）。
///
/// 9-slice 后一张卡片阴影只有几十 KB，大头是大 blur 的代理图：`blur=40` 在 150% DPI
/// 下 σ=60、外扩 180，代理图仍有 2MB 上下，200% DPI 再翻一倍。取 16MB 是为了让常见
/// 的那几种（卡片 / 对话框 / 浮层 / 面板）**全部同时装得下**——上限一旦低于稳态需求，
/// 每帧都会清空重建，抖动比多占几 MB 难受得多。相比改造前实测的 200MB+，这仍是零头。
const SHADOW_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// 图片位图缓存的字节预算。
///
/// 只按**条数**封顶是不够的：这个缓存同时装着 16×16 的文件图标和整屏的图片预览，
/// 两者差着五个数量级。64 条 16×16 是 64 KB，64 条 4000×3000 却是 3 GB——
/// 浏览一遍图片目录就能把显存撑爆，而条数计数器还显示得好好的。
const IMAGE_CACHE_MAX_BYTES: u64 = 48 * 1024 * 1024;

/// 图片位图缓存：键 = `Image::cache_id()`。
type ImageCache = HashMap<u64, CachedBitmap>;

struct CachedBitmap {
    bitmap: ID2D1Bitmap1,
    /// 图片释放后这一条再也不会命中，帧首据此丢掉（见 `Image::liveness`）。
    alive: crate::render::image::ImageLiveness,
    bytes: u64,
}

/// 丢掉图片已释放的位图，字节账同步扣掉。
fn drop_dead_images(cache: &mut ImageCache, total: &mut u64) {
    cache.retain(|_, e| {
        let keep = e.alive.is_alive();
        if !keep {
            *total -= e.bytes;
        }
        keep
    });
}

/// 9-slice 代理图两端固定段之外，中间留出的均匀带宽度（像素）。
///
/// 取 3 而不是 1：中段绘制时只取正中那 1 像素，左右各留 1 像素缓冲，这样即便
/// `DrawBitmap` 的双线性采样在源矩形边界上溢出半个像素，取到的也仍是均匀带内的
/// 同一个值，不会把圆角边缘的渐变拉进中段而露出接缝。
const SHADOW_CORE: u32 = 3;

/// 一端「不可拉伸的花纹」有多宽：模糊外扩 + 圆角 + **再一个模糊半径**。
///
/// 第三项是这套切片能否成立的关键，也是它第一次写错的地方：高斯模糊把 3σ 邻域内的
/// 形状都卷进来，所以圆角的影响并不止于圆角本身，而是再向内渗透一个 3σ。少算这一段，
/// 代理图中心取到的就不是「无限长直边模糊后的稳定值」，而是一个被两侧圆角晕暗的值
/// ——铺开后整条中段偏淡，`shadow_matches_software_in_intensity` 会以通道差 65
/// （阈值 16）当场拦下。
fn shadow_edge(margin: u32, rr: u32) -> u32 {
    2 * margin + rr
}

/// 9-slice 一维切分：把代理图的一条边映射到目标的一条边，返回三段
/// `(src_off, src_len, dst_off, dst_len)`。
///
/// 代理图该方向的总长恒为 `2 * edge + SHADOW_CORE`，`edge` 见 [`shadow_edge`]。
/// 两端按 1:1 原样搬（角块不能拉伸，一拉圆角就变形），中间那段把均匀带拉伸到目标
/// 所缺的长度。
///
/// 中段源取 `edge + 1` 处的 1 像素而非整个均匀带：理由见 [`SHADOW_CORE`]。
fn shadow_slices(edge: u32, dst_total: u32) -> [(u32, u32, u32, u32); 3] {
    // 目标短于两端花纹时中段为 0，调用方跳过（`sliceable` 已挡掉这种尺寸，此处兜底）。
    let mid = dst_total.saturating_sub(2 * edge);
    [
        (0, edge, 0, edge),
        (edge + 1, 1, edge, mid),
        (
            edge + SHADOW_CORE,
            edge,
            dst_total.saturating_sub(edge),
            edge,
        ),
    ]
}

/// 渐变画刷缓存键。坐标/颜色量化为整数（×1000 / u8）以便 Hash+Eq。
/// 端点已是逻辑像素（由归一化 × 图元包围盒换算），故同尺寸控件可命中复用。
#[derive(Clone, PartialEq, Eq, Hash)]
struct GradKey {
    /// 0 = 轴对齐线性（单位空间画刷），1 = 径向，2 = 斜轴线性（绝对坐标画刷）。
    kind: u8,
    /// 线性：(start, end)；径向：(center, (radius*1000, 0))。单位 1/1000 逻辑 px。
    a: (i32, i32),
    b: (i32, i32),
    /// 量化色标：(offset×1000, rgba)。
    stops: Vec<(i32, u32)>,
}

/// 线程局部共享的设备链（device 级、与具体窗口无关）。同一 UI（STA）线程的所有 D2D 窗口
/// 共用一份，避免每窗各建一套 D3D/D2D 设备造成 ×N 内存。COM 对象非 `Send`/`Sync`，故用
/// `thread_local!` 而非 `OnceLock`（后者要求 `Sync`）——windui 消息循环单线程，语义正确且 sound。
#[derive(Clone)]
struct SharedDevice {
    /// D3D11 设备（DXGI/D2D 设备链之源）。
    d3d_device: ID3D11Device,
    /// DXGI 工厂：每窗 `CreateSwapChainForHwnd` 的入口。
    dxgi_factory: IDXGIFactory2,
    /// D2D 工厂（device-independent，设备丢失存活；但被本结构整体重建以保链路一致）。
    d2d_factory: ID2D1Factory1,
    /// D2D 设备：每窗 `CreateDeviceContext` 之源。
    d2d_device: ID2D1Device,
    /// DirectWrite 工厂（device-independent，进程共享系统字体缓存）。
    dwrite_factory: IDWriteFactory,
    /// 代际：每次重建递增。设备丢失失效时用于多窗竞态守卫（只清自己那一代，不误清他人新建的）。
    generation: u64,
}

thread_local! {
    /// 当前线程的共享设备链（懒建）。设备丢失时 `invalidate_shared_device` 清空，下次重建。
    static SHARED_DEVICE: RefCell<Option<SharedDevice>> = const { RefCell::new(None) };
    /// 单调代际计数器（每次建共享设备 +1）。
    static DEVICE_GEN: Cell<u64> = const { Cell::new(0) };
}

/// 取/建本线程共享设备链。已存在则克隆其 COM 引用返回（廉价 AddRef）；否则新建并缓存。
unsafe fn shared_device() -> Option<SharedDevice> {
    SHARED_DEVICE.with(|cell| {
        if let Some(d) = cell.borrow().as_ref() {
            return Some(d.clone());
        }
        let d = create_shared_device()?;
        *cell.borrow_mut() = Some(d.clone());
        Some(d)
    })
}

/// 消息循环结束后显式释放共享设备链，避免推迟到线程析构阶段才释放。
/// ID3D11Device 最后一次 Release 需等 GPU 命令队列排空；DWRITE_FACTORY_TYPE_SHARED 最后一次
/// Release 触发系统字体缓存全局清理——两者在线程析构时延迟可达数秒，显式调用可规避。
pub(super) fn release_shared_device() -> bool {
    SHARED_DEVICE.with(|cell| cell.borrow_mut().take().is_some())
}

/// 设备丢失后失效共享设备：**仅当缓存代际 == 调用方代际**才清空。多窗下首个检测到丢失者清并
/// 重建（代际 +1），其余窗随后检测到丢失时代际已不匹配 → 不误清新设备，转而复用之（最终收敛同一代）。
unsafe fn invalidate_shared_device(gen: u64) {
    SHARED_DEVICE.with(|cell| {
        let stale = cell
            .borrow()
            .as_ref()
            .map(|d| d.generation == gen)
            .unwrap_or(false);
        if stale {
            *cell.borrow_mut() = None;
        }
    });
}

/// 新建设备链（D3D11 硬件设备 → DXGI 工厂 → D2D 工厂/设备 → DirectWrite 工厂）。任一环节失败返回 `None`。
unsafe fn create_shared_device() -> Option<SharedDevice> {
    // 1. D3D11 硬件设备（BGRA 支持，供 D2D 互操作）。失败即放弃。
    let mut d3d_device: Option<ID3D11Device> = None;
    let mut feature_level = D3D_FEATURE_LEVEL::default();
    D3D11CreateDevice(
        None, // 默认适配器
        D3D_DRIVER_TYPE_HARDWARE,
        Default::default(), // 无软件光栅模块
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        None, // 默认特性级别集
        D3D11_SDK_VERSION,
        Some(&mut d3d_device),
        Some(&mut feature_level),
        None, // 不需要 immediate context
    )
    .ok()?;
    let d3d_device = d3d_device?;

    // 2. D3D11 → IDXGIDevice → adapter → IDXGIFactory2（每窗建 swapchain 用）。
    let dxgi_device: IDXGIDevice = d3d_device.cast().ok()?;
    let adapter = dxgi_device.GetAdapter().ok()?;
    let dxgi_factory: IDXGIFactory2 = adapter.GetParent().ok()?;

    // 3. D2D 工厂 → 设备（from IDXGIDevice）。
    let d2d_factory: ID2D1Factory1 =
        D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
    let d2d_device = d2d_factory.CreateDevice(&dxgi_device).ok()?;

    // DirectWrite 工厂（device-independent；进程共享系统字体缓存）。
    let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;

    let generation = DEVICE_GEN.with(|g| {
        let n = g.get() + 1;
        g.set(n);
        n
    });
    Some(SharedDevice {
        d3d_device,
        dxgi_factory,
        d2d_factory,
        d2d_device,
        dwrite_factory,
        generation,
    })
}

/// 尝试建立 GPU 呈现链路。任一环节失败返回 `None`（调用方回退软后端）。
pub(super) fn try_create(hwnd: HWND, w: i32, h: i32) -> Option<D2DBackend> {
    unsafe { try_create_inner(hwnd, w, h) }
}

unsafe fn try_create_inner(hwnd: HWND, w: i32, h: i32) -> Option<D2DBackend> {
    // 设备链（D3D/D2D/DWrite）取自线程共享单例；本函数只建**每窗私有**资源（swapchain/context/画刷）。
    let shared = shared_device()?;

    // flip-model swapchain（绑定本窗 hwnd）。
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: w.max(1) as u32,
        Height: h.max(1) as u32,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        // NONE 而非 STRETCH：尺寸不匹配时(如 DWM 最小化/最大化动画抢在重绘前采样后备缓冲)，
        // 内容左上对齐 1:1 显示 + 边缘留白，而非等比拉伸成变形大图，观感惊吓度大幅降低。
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };
    let swapchain = shared
        .dxgi_factory
        .CreateSwapChainForHwnd(&shared.d3d_device, hwnd, &desc, None, None)
        .ok()?;

    // 每窗主 ctx + 烘焙 ctx（同 device，位图跨上下文共享）。
    let context = shared
        .d2d_device
        .CreateDeviceContext(Default::default())
        .ok()?;
    let bake_ctx = shared
        .d2d_device
        .CreateDeviceContext(Default::default())
        .ok()?;

    // 可复用纯色画刷（device-dependent）：初始色随意，绘制前会被 SetColor 覆盖。
    let solid = context
        .CreateSolidColorBrush(&d2d_color(Color::rgba(0, 0, 0, 255)), None)
        .ok()?;

    // ClearType 文字抗锯齿：不透明渲染目标，一次设置即可（设备丢失重建 context 后须重设）。
    context.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);

    let mut backend = D2DBackend {
        d3d_device: shared.d3d_device.clone(),
        d2d_factory: shared.d2d_factory.clone(),
        d2d_device: shared.d2d_device.clone(),
        swapchain,
        context,
        target_bitmap: None,
        solid,
        grad_cache: HashMap::new(),
        dwrite_factory: shared.dwrite_factory.clone(),
        private_use: registered_private_use_font(),
        format_cache: HashMap::new(),
        layout_cache: HashMap::new(),
        image_cache: HashMap::new(),
        image_bytes: 0,
        bake_ctx,
        shadow_effect: None,
        shadow_cache: HashMap::new(),
        shadow_bytes: 0,
        device_gen: shared.generation,
        lost: false,
        recreate_fails: 0,
        occluded: false,
        occlusion_rebuilt: false,
    };
    // 初次绑定后备缓冲为 target。绑定失败同样回退软后端。
    backend.bind_target().ok()?;
    Some(backend)
}

impl D2DBackend {
    /// 把 swapchain 后备缓冲包成 D2D 位图并设为渲染 target。
    /// **缓存复用**：仅在无缓存（首帧或 resize 后）时 `CreateBitmapFromDxgiSurface`，否则直接
    /// `SetTarget` 复用——官方文档要求建一次、仅 resize 重建，避免每帧重建的开销与驱动内存累积。
    unsafe fn bind_target(&mut self) -> windows::core::Result<()> {
        if self.target_bitmap.is_none() {
            let surface: IDXGISurface = self.swapchain.GetBuffer(0)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let bitmap: ID2D1Bitmap1 = self
                .context
                .CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            self.target_bitmap = Some(bitmap);
        }
        if let Some(bitmap) = &self.target_bitmap {
            self.context.SetTarget(bitmap);
        }
        Ok(())
    }

    /// 设备丢失后整体重建设备链。成功时用全新后端替换 `self`（所有 COM 对象与缓存重置、
    /// `lost=false`、`recreate_fails=0`），返回 `true`；失败时累加 `recreate_fails` 返回 `false`。
    /// 旧 `self`（含旧 COM 对象）在赋值时被 `Drop` 正常释放。
    unsafe fn try_recreate(&mut self, hwnd: HWND) -> bool {
        // 先失效共享设备链（代际守卫：仅清自己那一代）。下一句 try_create_inner → shared_device
        // 发现缓存空 → 重建一套新设备（代际 +1），本窗及其余丢失窗最终都收敛到这套新设备。
        invalidate_shared_device(self.device_gen);
        let mut rc = windows::Win32::Foundation::RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        match try_create_inner(hwnd, w, h) {
            Some(mut fresh) => {
                // 回退字体与设备无关，沿用创建时那份：重读注册表可能与软引擎的快照分叉。
                fresh.private_use = self.private_use.take();
                *self = fresh;
                true
            }
            None => {
                self.recreate_fails += 1;
                false
            }
        }
    }
}

/// 该 HRESULT 是否表示 D2D/DXGI 设备丢失（需重建整条设备链）。
/// `D2DERR_RECREATE_TARGET`（EndDraw）/ `DEVICE_REMOVED` / `DEVICE_RESET`（Present/ResizeBuffers）。
fn is_device_lost(hr: HRESULT) -> bool {
    hr == D2DERR_RECREATE_TARGET || hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET
}

impl WinRenderBackend for D2DBackend {
    fn rearm_occlusion(&mut self) -> bool {
        if !self.occluded {
            return false;
        }
        self.occlusion_rebuilt = false;
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        unsafe {
            // 先解绑 target 并释放缓存位图，释放对旧后备缓冲的全部引用，否则 ResizeBuffers 失败。
            self.context.SetTarget(None);
            self.target_bitmap = None;
            let r = self.swapchain.ResizeBuffers(
                0, // 保持缓冲数
                w.max(1) as u32,
                h.max(1) as u32,
                DXGI_FORMAT_UNKNOWN,     // 保持格式
                DXGI_SWAP_CHAIN_FLAG(0), // 无额外标志
            );
            if let Err(e) = r {
                // 设备丢失：标记 lost，下一帧 paint 整体重建。其余错误调试期断言暴露。
                if is_device_lost(e.code()) {
                    self.lost = true;
                    return;
                }
                debug_assert!(false, "ResizeBuffers 失败: {e:?}");
                return;
            }
            // 重新绑定新尺寸的后备缓冲。
            let _ = self.bind_target();
        }
    }

    unsafe fn paint(&mut self, hwnd: HWND, bg: Color, handler: &mut dyn AppHandler) -> bool {
        // 设备丢失：先尝试整体重建。重建成功则用新设备链继续本帧；连续失败超上限则
        // 返回 true，由 WindowState 降级软后端（避免设备永久不可用时无限重试空转）。
        if self.lost && !self.try_recreate(hwnd) {
            return self.recreate_fails >= MAX_RECREATE_FAILS;
        }
        // 客户区物理像素尺寸：与 SkiaBackend 一致，作为 handler.render 的 size 传入
        // （make_canvas 内再用 handler 提供的 scale 应用 SetTransform）。
        let mut rc = windows::Win32::Foundation::RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
        let size = Size::new(rc.right - rc.left, rc.bottom - rc.top);
        // 上一帧被判遮挡：按当前客户区重建一次后备缓冲，把卡住的遮挡态拉回来（见 `occluded`）。
        if self.occluded && !self.occlusion_rebuilt {
            self.occlusion_rebuilt = true;
            self.resize(size.w, size.h);
            if self.lost {
                return false;
            }
        }
        // 重新绑定 target：覆盖首帧之外、resize 之后等情形，幂等且廉价。
        if self.bind_target().is_err() {
            return false;
        }

        drop_dead_images(&mut self.image_cache, &mut self.image_bytes);
        self.context.BeginDraw();
        self.context.Clear(Some(&d2d_color(bg)));
        // 单线程 STA：把 ctx/solid/渐变缓存借给本帧 target，由 handler 渲染控件树。
        // target 在 EndDraw 前 drop，释放对 ctx 的借用（EndDraw/Present 仍需 ctx/swapchain）。
        {
            let mut target = D2DTarget {
                size,
                ctx: &self.context,
                solid: &self.solid,
                grad_cache: &mut self.grad_cache,
                dwrite_factory: &self.dwrite_factory,
                private_use: self.private_use.as_ref(),
                format_cache: &mut self.format_cache,
                layout_cache: &mut self.layout_cache,
                image_cache: &mut self.image_cache,
                image_bytes: &mut self.image_bytes,
                bake_ctx: &self.bake_ctx,
                shadow_effect: &mut self.shadow_effect,
                shadow_cache: &mut self.shadow_cache,
                shadow_bytes: &mut self.shadow_bytes,
            };
            handler.render(&mut target, size);
            // 复位变换，避免 SetTransform 的 scale 残留到下一帧的 Clear/绑定。
            self.context.SetTransform(&Matrix3x2::identity());
        }
        // EndDraw 的 out 参数（tag1/tag2）此处不关心。返回 D2DERR_RECREATE_TARGET 等设备丢失
        // 错误时标记 lost，下一帧整体重建；本帧呈现已无意义，提前返回（不 Present、不 Validate，
        // 让 WM_PAINT 再投递触发重建帧）。
        if let Err(e) = self.context.EndDraw(None, None) {
            if is_device_lost(e.code()) {
                self.lost = true;
                return false;
            }
        }
        // Present(1, 0)：与垂直同步对齐，呈现一帧。返回 HRESULT（DXGI_STATUS_OCCLUDED 等成功码
        // 也可能返回，不能当错误），设备移除/重置时标记 lost。
        let hr = self.swapchain.Present(1, DXGI_PRESENT(0));
        if is_device_lost(hr) {
            self.lost = true;
            return false;
        }
        // DXGI 呈现路径不走 BeginPaint/EndPaint，必须显式验证整个客户区更新区域，
        // 否则 Windows 持续重投 WM_PAINT → 忙循环、单核 100%，破坏空闲零 CPU 设计。
        // 这让 backend.paint 自包含完成"呈现 + 验证更新区域"契约，与 SkiaBackend 对称。
        let _ = ValidateRect(Some(hwnd), None);
        if hr == DXGI_STATUS_OCCLUDED {
            self.occluded = true;
            // 本帧没上屏，且静态界面不会再有人请求重绘：补投一帧去做重建。每轮遮挡至多一帧，
            // 重建过仍遮挡就停（窗口真被盖住），不破坏空闲零 CPU。须在 ValidateRect 之后，
            // 否则刚投的更新区域又被验证掉。InvalidateRect 只投递 WM_PAINT，不同步重入。
            if !self.occlusion_rebuilt {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        } else if hr == S_OK {
            self.occluded = false;
            self.occlusion_rebuilt = false;
        }
        false
    }
}

/// 一帧的 D2D 渲染目标：借用设备上下文 + 可复用画刷 + 渐变缓存。
/// `make_canvas` 应用 DPI scale 后产出 `D2DCanvas`，交给 handler 绘制控件树。
struct D2DTarget<'a> {
    ctx: &'a ID2D1DeviceContext,
    solid: &'a ID2D1SolidColorBrush,
    grad_cache: &'a mut HashMap<GradKey, ID2D1Brush>,
    dwrite_factory: &'a IDWriteFactory,
    private_use: Option<&'a PrivateUseFont>,
    format_cache: &'a mut HashMap<FormatKey, IDWriteTextFormat>,
    layout_cache: &'a mut HashMap<LayoutKey, IDWriteTextLayout>,
    image_cache: &'a mut ImageCache,
    image_bytes: &'a mut u64,
    bake_ctx: &'a ID2D1DeviceContext,
    shadow_effect: &'a mut Option<ID2D1Effect>,
    shadow_cache: &'a mut HashMap<ShadowKey, ID2D1Bitmap1>,
    shadow_bytes: &'a mut u64,
    /// 本帧客户区的物理像素尺寸，供 `Canvas::cull_rect` 报出可见范围。
    size: Size,
}

impl RenderTarget for D2DTarget<'_> {
    fn make_canvas<'a>(
        &'a mut self,
        _engine: &'a mut dyn crate::text::TextEngine,
        scale: f32,
    ) -> Box<dyn Canvas + 'a> {
        // 应用 DPI 缩放：控件树用逻辑坐标绘制，D2D 在此按 scale 放大到物理像素。
        // 漏掉会让 DPI≠1 时内容缩到左上角（与软渲染同源的坑，必须保留）。
        // D2D 自带 DirectWrite 文字栈，忽略软后端的 engine。
        unsafe {
            self.ctx.SetTransform(&Matrix3x2::scale(scale, scale));
        }
        Box::new(D2DCanvas {
            ctx: self.ctx,
            solid: self.solid,
            grad_cache: self.grad_cache,
            dwrite_factory: self.dwrite_factory,
            private_use: self.private_use,
            format_cache: self.format_cache,
            layout_cache: self.layout_cache,
            image_cache: self.image_cache,
            image_bytes: self.image_bytes,
            bake_ctx: self.bake_ctx,
            shadow_effect: self.shadow_effect,
            shadow_cache: self.shadow_cache,
            shadow_bytes: self.shadow_bytes,
            saves: Vec::new(),
            clip_stack: Vec::new(),
            pushed_layers: 0,
            scale,
            size: self.size,
        })
    }
    // as_pixmap 用 trait 默认 None：GPU 无 pixmap，调用方走全窗重绘。
}

/// 把 `Canvas` 图元绘制到 D2D 设备上下文（逻辑坐标；DPI scale 已由 SetTransform 应用）。
///
/// 本任务实现填充/圆角/描边/线/圆 + 纯色/渐变画刷；文字/图片/阴影/裁剪/层为桩
/// （分别由 Task 8/后续/Task 9/Task 7 补）。
struct D2DCanvas<'a> {
    ctx: &'a ID2D1DeviceContext,
    solid: &'a ID2D1SolidColorBrush,
    grad_cache: &'a mut HashMap<GradKey, ID2D1Brush>,
    /// DirectWrite 工厂（借入）：建 format/layout。
    dwrite_factory: &'a IDWriteFactory,
    /// 私用区回退字体（借入）：见 `D2DBackend::private_use`。
    private_use: Option<&'a PrivateUseFont>,
    /// TextFormat 缓存（借入，可变）：键 `FormatKey`。
    format_cache: &'a mut HashMap<FormatKey, IDWriteTextFormat>,
    layout_cache: &'a mut HashMap<LayoutKey, IDWriteTextLayout>,
    /// 图片位图缓存（借入，可变）：按 `Image::cache_id()` 复用 GPU 位图，避免每帧 `CreateBitmap`。
    image_cache: &'a mut ImageCache,
    /// `image_cache` 已占字节（借入，可变）：见 [`IMAGE_CACHE_MAX_BYTES`]。
    image_bytes: &'a mut u64,
    /// 离屏烘焙阴影用的第二个设备上下文（借入）。
    bake_ctx: &'a ID2D1DeviceContext,
    /// 阴影模糊效果（借入，可变 Option，建在 bake_ctx 上）：lazy 建一次后复用。
    shadow_effect: &'a mut Option<ID2D1Effect>,
    /// 烘焙后的阴影成品位图缓存（借入，可变）：按 [`ShadowKey`] 复用，命中免重模糊。
    shadow_cache: &'a mut HashMap<ShadowKey, ID2D1Bitmap1>,
    /// 阴影缓存已占字节（借入，可变）：见 `D2DBackend::shadow_bytes`。
    shadow_bytes: &'a mut u64,
    /// save() 时记录的裁剪栈深度快照；restore() pop 到该深度。每帧空起。
    saves: Vec<usize>,
    /// 已压入、未配对弹出的裁剪（裁剪栈）。`None` = `PushAxisAlignedClip`；`Some(几何)` =
    /// 圆角裁剪，以 `PushLayer` + 几何遮罩实现，几何体的 COM 引用在 `PopLayer` 之后才还
    /// （`geometricMask` 是 `ManuallyDrop`，见 `draw_image` 的同款说明）。两种必须按 LIFO
    /// 对应弹出，且与合成层交错时也是 LIFO。EndDraw 前必须清空，否则 EndDraw 失败。
    clip_stack: Vec<Option<ID2D1Geometry>>,
    /// 当前已 PushLayer 未配对 PopLayer 的合成层数。
    /// 同裁剪：EndDraw 前必须归零，否则层不平衡使 EndDraw 静默返回 Err、整帧丢失。
    pushed_layers: u32,
    /// 当前帧 DPI 缩放因子（物理像素 / 逻辑像素）。由 make_canvas 传入，
    /// 供 Canvas::dpi_scale() 返回，使控件层能将 Len::Px 换算为逻辑值。
    scale: f32,
    /// 本帧客户区的物理像素尺寸，供 [`Canvas::cull_rect`] 报出可见范围。
    size: Size,
}

impl D2DCanvas<'_> {
    /// 取/建文字 layout（重对象：字形整形/换行排版）。按 family/text/字号/字重/maxW/maxH 缓存复用，
    /// 避免每帧每文字重建（官方文档明确 layout 须复用，否则连续重绘 churn 驱动内存）。
    /// 对齐**不**进 key——在 `draw_text` 里每次绘制时设（`SetTextAlignment` 是元数据，不重排字形）。
    fn text_layout(
        &mut self,
        text: &str,
        ts: &crate::text::TextStyle,
        maxw: f32,
        maxh: f32,
    ) -> Option<IDWriteTextLayout> {
        // 键用调用方原值即可：原值到解析结果是确定映射。斜体必须进键——漏掉它，同字族
        // 同字号的正体与斜体会互相顶替，谁先进缓存就画谁。
        let key: LayoutKey = (
            ts.family_or_default().unwrap_or(DEFAULT_FAMILY).to_string(),
            text.to_string(),
            ts.size.to_bits(),
            ts.weight,
            ts.italic,
            ts.line_height.map(f32::to_bits),
            maxw.to_bits(),
            maxh.to_bits(),
        );
        if let Some(l) = self.layout_cache.get(&key) {
            return Some(l.clone());
        }
        let format = self.text_format(ts)?;
        let text_w = wide(text);
        let layout = unsafe {
            self.dwrite_factory
                .CreateTextLayout(&text_w, &format, maxw, maxh)
        }
        .ok()?;
        // 私用区（图标字体）与软引擎同源：布局是软引擎量的，这里不切字体就画成方框、宽度也
        // 对不上。绘制期的测量（光标定位、命中）同样走这里，所以不能只当它是「绘制」的事。
        if let Some(puf) = self.private_use {
            apply_private_use(puf, &layout, &text_w);
        }
        // 防无界增长（文本输入/计数器等动态文字）：超阈值整体清空重建。
        if self.layout_cache.len() > 512 {
            self.layout_cache.clear();
        }
        self.layout_cache.insert(key, layout.clone());
        Some(layout)
    }

    /// 取/建图片的 GPU 位图（device-dependent 重对象）。按 `Image::cache_id()`（底层
    /// `Rc<Pixmap>` 指针）缓存复用——绝不每帧 `CreateBitmap`，否则图片每帧画几十次会 churn
    /// 驱动内存到几百 M（与 layout/grad 同源的内存累积坑，参见文件头注释）。
    ///
    /// 源数据为 tiny-skia `Pixmap` 的**预乘 RGBA8**：像素布局与 `DXGI_FORMAT_R8G8B8A8_UNORM`
    /// + `PREMULTIPLIED` 一致（无需 R/B 交换，区别于后备缓冲的 BGRA）。
    fn image_bitmap(&mut self, img: &crate::render::image::Image) -> Option<ID2D1Bitmap1> {
        let id = img.cache_id();
        if let Some(e) = self.image_cache.get(&id) {
            return Some(e.bitmap.clone());
        }
        let pm = img.pixmap(); // 预乘 RGBA8
        let (w, h) = (img.width(), img.height());
        if w == 0 || h == 0 {
            return None;
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_R8G8B8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            // 96 dpi：位图按其像素尺寸即逻辑尺寸取样（DPI 缩放由 context 的 SetTransform 统一施加）。
            dpiX: 96.0,
            dpiY: 96.0,
            // 普通可绘制位图（非 target）：源数据直接上传，可作 DrawBitmap 的源。
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let size = D2D_SIZE_U {
            width: w,
            height: h,
        };
        // pitch = w*4（每行字节数，RGBA8）。ctx 为 ID2D1DeviceContext，此重载收 PROPERTIES1 出 Bitmap1。
        let bitmap = unsafe {
            self.ctx
                .CreateBitmap(size, Some(pm.data().as_ptr() as *const _), w * 4, &props)
        }
        .ok()?;
        // 防无界增长：条数与**字节**双封顶，超任一阈值整体清空重建。
        // 只看条数会漏掉"少数几张巨图"那一侧——一张 4000×3000 就是 48 MB，
        // 而计数器才走到 1（见 `IMAGE_CACHE_MAX_BYTES`）。
        let bytes = u64::from(w) * u64::from(h) * 4;
        if self.image_cache.len() > 64 || *self.image_bytes + bytes > IMAGE_CACHE_MAX_BYTES {
            self.image_cache.clear();
            *self.image_bytes = 0;
        }
        self.image_cache.insert(
            id,
            CachedBitmap {
                bitmap: bitmap.clone(),
                alive: img.liveness(),
                bytes,
            },
        );
        *self.image_bytes += bytes;
        Some(bitmap)
    }

    /// CPU 光栅一张清晰白色圆角矩形并上传为 GPU 位图（用作 Shadow 效果输入）。**不缓存**——
    /// 只在烘焙 cache-miss 时用一次（成品缓存在 `shadow_cache`，命中后免重建掩膜）。
    /// Shadow 效果只用其 **alpha 通道**生成投影、RGB 由效果的 Color 属性决定，故掩膜恒白。
    /// 逻辑分辨率：DPI 物理化由主 ctx 的 SetTransform 统一施加；阴影本就柔和，放大无碍。
    fn build_mask(&self, wpx: u32, hpx: u32, r: f32) -> Option<ID2D1Bitmap1> {
        // tiny-skia 光栅白色圆角矩形（复用跨平台的 rounded_rect_path，与软路径同源几何）。
        let mut pm = tiny_skia::Pixmap::new(wpx, hpx)?;
        if let Some(path) = crate::render::rounded_rect_path(0.0, 0.0, wpx as f32, hpx as f32, r) {
            let mut sp = tiny_skia::Paint::default();
            sp.set_color_rgba8(255, 255, 255, 255);
            sp.anti_alias = true;
            pm.fill_path(
                &path,
                &sp,
                tiny_skia::FillRule::Winding,
                tiny_skia::Transform::identity(),
                None,
            );
        }
        // 上传：预乘 RGBA8 与 R8G8B8A8_UNORM+PREMULTIPLIED 一致（同 image_bitmap，无需 R/B 交换）。
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_R8G8B8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let size = D2D_SIZE_U {
            width: wpx,
            height: hpx,
        };
        unsafe {
            self.bake_ctx
                .CreateBitmap(size, Some(pm.data().as_ptr() as *const _), wpx * 4, &props)
        }
        .ok()
    }

    /// 取/建可复用的 Shadow 效果实例（lazy，建在 bake_ctx 上）。device-dependent，设备丢失随后端重置。
    fn bake_effect(&mut self) -> Option<ID2D1Effect> {
        if let Some(e) = self.shadow_effect.as_ref() {
            return Some(e.clone());
        }
        let e = unsafe { self.bake_ctx.CreateEffect(&CLSID_D2D1Shadow) }.ok()?;
        *self.shadow_effect = Some(e.clone());
        Some(e)
    }

    /// 离屏烘焙一张「模糊后的阴影」成品位图（含四周 margin 外扩）。在 bake_ctx 上独立 BeginDraw/
    /// EndDraw，与主帧互不干扰。仅 cache-miss 调用一次；成品交由 `draw_shadow` 缓存复用。
    fn bake_shadow(
        &mut self,
        wpx: u32,
        hpx: u32,
        r: f32,
        sigma: f32,
        margin: u32,
        color: Color,
    ) -> Option<ID2D1Bitmap1> {
        let mask = self.build_mask(wpx, hpx, r)?;
        let effect = self.bake_effect()?;
        let (ow, oh) = (wpx + 2 * margin, hpx + 2 * margin);
        // 成品目标位图：TARGET（可作渲染目标）且不含 CANNOT_DRAW（仍可作主 ctx 的 DrawImage 源）。
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let target: ID2D1Bitmap1 = unsafe {
            self.bake_ctx.CreateBitmap(
                D2D_SIZE_U {
                    width: ow,
                    height: oh,
                },
                None,
                0,
                &props,
            )
        }
        .ok()?;
        // Shadow 颜色为直通（非预乘）RGBA f32×4；alpha 调制投影整体不透明度。
        let col = [
            color.r as f32 / 255.0,
            color.g as f32 / 255.0,
            color.b as f32 / 255.0,
            color.a as f32 / 255.0,
        ];
        unsafe {
            effect.SetInput(0, &mask, true);
            let _ = effect.SetValue(
                D2D1_SHADOW_PROP_BLUR_STANDARD_DEVIATION.0 as u32,
                D2D1_PROPERTY_TYPE_FLOAT,
                &sigma.to_le_bytes(),
            );
            let col_bytes =
                std::slice::from_raw_parts(col.as_ptr() as *const u8, std::mem::size_of_val(&col));
            let _ = effect.SetValue(
                D2D1_SHADOW_PROP_COLOR.0 as u32,
                D2D1_PROPERTY_TYPE_VECTOR4,
                col_bytes,
            );
            let out = effect.GetOutput().ok()?;
            self.bake_ctx.SetTarget(&target);
            self.bake_ctx.BeginDraw();
            self.bake_ctx.Clear(None); // 透明底
                                       // 掩膜原点 (0,0) → 成品的 (margin,margin)，模糊向四周外扩填满 margin 边。
            let off = vec2(margin as f32, margin as f32);
            self.bake_ctx.DrawImage(
                &out,
                Some(&off as *const _),
                None,
                D2D1_INTERPOLATION_MODE_LINEAR,
                D2D1_COMPOSITE_MODE_SOURCE_OVER,
            );
            let r = self.bake_ctx.EndDraw(None, None);
            self.bake_ctx.SetTarget(None); // 解绑，释放对成品位图的引用
            r.ok()?;
        }
        Some(target)
    }

    /// 取本次填充用的画刷：无渐变 → 复用 solid 并改色；有渐变 → 按包围盒 (x,y,w,h)
    /// 把归一化端点映射到逻辑坐标，建/取缓存的渐变画刷。返回 `ID2D1Brush`（克隆引用计数，廉价）。
    /// 渐变构造失败时退回纯色（与 SkiaCanvas 一致）。
    fn fill_brush(&mut self, paint: &Paint, x: f32, y: f32, w: f32, h: f32) -> ID2D1Brush {
        match paint.gradient.as_ref() {
            Some(g) => match self.gradient_brush(g, x, y, w, h) {
                Some(b) => b,
                None => self.solid_brush(paint.color),
            },
            None => self.solid_brush(paint.color),
        }
    }

    /// 纯色画刷：复用 solid，改色后向上转型为 `ID2D1Brush`。
    ///
    /// 共享可变陷阱：返回值是 `self.solid`（同一底层 COM 对象）的 cast 克隆，`SetColor`
    /// 改的是该共享对象。**返回值不得跨多次 `SetColor` 持有**——同时持有两个 solid_brush
    /// 返回值再绘制会互相覆盖颜色（都指向同一对象，后一次 SetColor 赢）。当前所有图元都是
    /// "取一次→立即绘制"故安全；Task 7+ 扩展（如同一图元填充+描边混用两种纯色）须遵守此约束，
    /// 否则需各自独立 brush（CreateSolidColorBrush）而非复用。
    fn solid_brush(&self, color: Color) -> ID2D1Brush {
        unsafe { self.solid.SetColor(&d2d_color(color)) };
        self.solid
            .cast()
            .expect("ID2D1SolidColorBrush is ID2D1Brush")
    }

    /// 描边/线用纯色画刷（渐变仅作用于填充，描边退化用 paint.color，与 SkiaCanvas 一致）。
    fn stroke_brush(&self, paint: &Paint) -> ID2D1Brush {
        self.solid_brush(paint.color)
    }

    /// 离屏合成层：后续绘制重定向到层，PopLayer 时按 opacity 整体合回父层（子树统一
    /// 不透明度）。`content` 为层内容范围，D2D 据此分配层资源。
    fn push_layer_bounded(&mut self, opacity: f32, content: D2D_RECT_F) {
        let params = D2D1_LAYER_PARAMETERS1 {
            contentBounds: content,
            geometricMask: std::mem::ManuallyDrop::new(None),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: opacity.clamp(0.0, 1.0),
            opacityBrush: std::mem::ManuallyDrop::new(None),
            layerOptions: D2D1_LAYER_OPTIONS1_NONE,
        };
        // layer 传 None：让 D2D 自行分配/复用层资源（device context 重载支持）。
        unsafe { self.ctx.PushLayer(&params, None) };
        self.pushed_layers += 1;
        self.sync_text_aa();
    }

    /// 按当前层深度同步文字抗锯齿模式：**层内恒 GRAYSCALE、层外恒 ClearType**。
    ///
    /// ClearType 是子像素渲染，需要知道字形背后的真实底色才能做三通道混合。`PushLayer`
    /// 开的是一张透明离屏层，层内没有底色可依——D2D 的应对不是降级，而是**整段文字直接
    /// 不画**，且 `EndDraw` 不报错。于是 `opacity` 子树里的文字在 GPU 路径上会静默消失
    /// （实测：同一段文字软路径 551 个墨像素、GPU 路径 0 个）。
    ///
    /// 之所以做成"由深度推导"而不是在 `draw_text` 里临时切换再恢复：那样恢复的是写死的
    /// ClearType，而非"进入前的模式"。一旦半透明文字画在 `opacity` 子树内部（层套层），
    /// 恢复动作就会把外层仍需的 GRAYSCALE 打回 ClearType，该层内后续所有文字随之消失。
    /// 模式由状态推导，就不存在"该恢复成什么"的问题。
    fn sync_text_aa(&self) {
        let mode = if self.pushed_layers > 0 {
            D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE
        } else {
            D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE
        };
        unsafe { self.ctx.SetTextAntialiasMode(mode) };
    }

    /// 取/建渐变画刷。归一化端点 × 逻辑包围盒 → 逻辑坐标（与 path 同一变换空间，
    /// SetTransform 的 scale 会统一物理化）。stops<2 或构造失败返回 None。
    fn gradient_brush(
        &mut self,
        g: &Gradient,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    ) -> Option<ID2D1Brush> {
        let stops = g.stops();
        if stops.len() < 2 {
            return None;
        }
        let q = |v: f32| (v * 1000.0).round() as i32;
        let rgba = |c: Color| {
            ((c.r as u32) << 24) | ((c.g as u32) << 16) | ((c.b as u32) << 8) | c.a as u32
        };
        let stop_keys: Vec<(i32, u32)> = stops
            .iter()
            .map(|s| (q(s.offset.clamp(0.0, 1.0)), rgba(s.color)))
            .collect();
        let key = match g {
            // 轴对齐线性：key 用**归一化端点**（位置/尺寸无关）→ 同一渐变样式跨控件/跨位置
            // 复用一个画刷，缓存条目从"渐变元素数"降到"渐变样式数"（~十几个），根治每帧
            // 重建 thrash（D2D 内存暴涨主因）。绝大多数 UI 渐变都是水平或垂直的，走这条。
            Gradient::Linear { start, end, .. } if linear_axis_aligned(*start, *end) => GradKey {
                kind: 0,
                a: (q(start.0), q(start.1)),
                b: (q(end.0), q(end.1)),
                stops: stop_keys,
            },
            // 斜轴线性：画刷按绝对坐标构造（见 `linear_axis_aligned`），故 key 也必须用绝对
            // 端点——同一样式落在不同尺寸的矩形上是**不同**的画刷，共用一条会画错。
            Gradient::Linear { start, end, .. } => GradKey {
                kind: 2,
                a: (q(x + start.0 * w), q(y + start.1 * h)),
                b: (q(x + end.0 * w), q(y + end.1 * h)),
                stops: stop_keys,
            },
            // 径向：半径取 min(w,h) 保圆，无法用单一画刷变换做到位置无关，故 key 保留绝对
            // 中心/半径（ime 中径向极少，不构成 thrash）。
            Gradient::Radial { center, radius, .. } => {
                let (cx, cy) = (x + center.0 * w, y + center.1 * h);
                let r = (radius * w.min(h)).max(0.01);
                GradKey {
                    kind: 1,
                    a: (q(cx), q(cy)),
                    b: (q(r), 0),
                    stops: stop_keys,
                }
            }
        };
        let brush = match self.grad_cache.get(&key) {
            Some(b) => b.clone(),
            None => {
                // 位置无关后缓存条目极少；上限仅防径向异常累积。
                if self.grad_cache.len() > 256 {
                    self.grad_cache.clear();
                }
                let b = self.build_gradient_brush(g, x, y, w, h)?;
                self.grad_cache.insert(key, b.clone());
                b
            }
        };
        // 线性画刷在单位空间 [0,1]² 定义，每次绘制用画刷变换映射到当前控件**逻辑**矩形
        // （DPI scale 由 context 的 SetTransform 再统一施加）。径向画刷已按绝对坐标构造，置单位变换。
        match g {
            Gradient::Linear { start, end, .. } if linear_axis_aligned(*start, *end) => unsafe {
                brush.SetTransform(&Matrix3x2 {
                    M11: w,
                    M12: 0.0,
                    M21: 0.0,
                    M22: h,
                    M31: x,
                    M32: y,
                });
            },
            // 斜轴线性与径向都已按绝对坐标构造，置单位变换。
            Gradient::Linear { .. } | Gradient::Radial { .. } => unsafe {
                brush.SetTransform(&Matrix3x2::identity());
            },
        }
        Some(brush)
    }

    /// 实际构造渐变画刷（CreateGradientStopCollection → Create{Linear,Radial}GradientBrush）。
    fn build_gradient_brush(
        &self,
        g: &Gradient,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    ) -> Option<ID2D1Brush> {
        let d2d_stops: Vec<D2D1_GRADIENT_STOP> = g
            .stops()
            .iter()
            .map(|s| D2D1_GRADIENT_STOP {
                position: s.offset.clamp(0.0, 1.0),
                color: d2d_color(s.color),
            })
            .collect();
        unsafe {
            // ID2D1DeviceContext 重载（6 参）：sRGB 色空间 + 8bpc + 直通 alpha 插值，
            // CLAMP 端点（与 SkiaCanvas 的 SpreadMode::Pad 一致）。
            let coll = self
                .ctx
                .CreateGradientStopCollection(
                    &d2d_stops,
                    D2D1_COLOR_SPACE_SRGB,
                    D2D1_COLOR_SPACE_SRGB,
                    D2D1_BUFFER_PRECISION_8BPC_UNORM,
                    D2D1_EXTEND_MODE_CLAMP,
                    D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
                )
                .ok()?;
            let brush: ID2D1Brush = match g {
                Gradient::Linear { start, end, .. } => {
                    // 轴对齐：单位空间 [0,1]² 端点，位置/尺寸由调用处的画刷变换施加（位置无关复用）。
                    // 斜轴：直接用绝对端点，画刷变换置单位——理由见 `linear_axis_aligned`。
                    let props = if linear_axis_aligned(*start, *end) {
                        D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                            startPoint: vec2(start.0, start.1),
                            endPoint: vec2(end.0, end.1),
                        }
                    } else {
                        D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                            startPoint: vec2(x + start.0 * w, y + start.1 * h),
                            endPoint: vec2(x + end.0 * w, y + end.1 * h),
                        }
                    };
                    self.ctx
                        .CreateLinearGradientBrush(&props, None, &coll)
                        .ok()?
                        .cast()
                        .ok()?
                }
                Gradient::Radial { center, radius, .. } => {
                    let c = vec2(x + center.0 * w, y + center.1 * h);
                    let r = (radius * w.min(h)).max(0.01);
                    let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                        center: c,
                        gradientOriginOffset: vec2(0.0, 0.0),
                        radiusX: r,
                        radiusY: r,
                    };
                    self.ctx
                        .CreateRadialGradientBrush(&props, None, &coll)
                        .ok()?
                        .cast()
                        .ok()?
                }
            };
            Some(brush)
        }
    }

    /// 取/建 `IDWriteTextFormat`（逻辑字号；DPI scale 由 SetTransform 应用，**不**在此 ×scale）。
    /// 字体选择与软引擎走同一个 [`font_choice`]（族名解析 + 字重/斜体取舍），缓存键也与
    /// 软引擎 `DWriteEngine::format` 同构，保证两后端字体/字重/斜体/行距一致。locale 固定 "zh-cn"。
    /// 对齐**不**进 key（在 layout 上设），避免污染缓存的 format。
    ///
    /// 族名必须解析：选字体的界面列的是 GDI 名，「思源宋体 SemiBold」这类带字重后缀的名字
    /// DirectWrite 不认，原样交过去会静默落回默认字体——软后端正常、开 GPU 就失效。
    fn text_format(&mut self, ts: &crate::text::TextStyle) -> Option<IDWriteTextFormat> {
        let ResolvedFamily {
            family: fam,
            weight,
            italic,
        } = font_choice(self.dwrite_factory, ts);
        let size = ts.size;
        let key = (
            fam.clone(),
            size.to_bits(),
            weight,
            italic,
            ts.line_height.map(f32::to_bits),
        );
        if let Some(f) = self.format_cache.get(&key) {
            return Some(f.clone());
        }
        let dw_weight = if weight == crate::text::WEIGHT_NORMAL {
            DWRITE_FONT_WEIGHT_NORMAL
        } else {
            DWRITE_FONT_WEIGHT(weight as i32)
        };
        let fam_w = wide_nul(&fam);
        let locale = wide_nul("zh-cn");
        let format = unsafe {
            self.dwrite_factory
                .CreateTextFormat(
                    PCWSTR(fam_w.as_ptr()),
                    None,
                    dw_weight,
                    if italic {
                        DWRITE_FONT_STYLE_ITALIC
                    } else {
                        DWRITE_FONT_STYLE_NORMAL
                    },
                    DWRITE_FONT_STRETCH_NORMAL,
                    size, // 逻辑字号：D2D 变换会放大到物理像素，绝不在此 ×scale
                    PCWSTR(locale.as_ptr()),
                )
                .ok()?
        };
        // 行距与软引擎 `DWriteEngine::format` 同款：UNIFORM + 基线 0.8，两后端须一致，
        // 否则同一份界面在硬件与软件渲染下行高不同。
        if let Some(mult) = ts.line_height {
            let line = size * mult;
            unsafe {
                let _ = format.SetLineSpacing(
                    windows::Win32::Graphics::DirectWrite::DWRITE_LINE_SPACING_METHOD_UNIFORM,
                    line,
                    line * 0.8,
                );
            }
        }
        self.format_cache.insert(key, format.clone());
        Some(format)
    }
}

impl Drop for D2DCanvas<'_> {
    /// 兜底平衡：正常控件树的 save/clip/restore 与 push/pop_layer 本就 LIFO 平衡
    /// （clip_stack 清空 / pushed_layers 归零）。此处防御性清空残留裁剪与层，避免 EndDraw
    /// 因 Push/PopAxisAlignedClip 或 Push/PopLayer 不平衡而（静默）失败、整帧丢失。
    /// 理论上不应触发，触发即上层逻辑漏 restore / pop_layer。
    fn drop(&mut self) {
        debug_assert!(
            self.clip_stack.is_empty(),
            "EndDraw 前裁剪栈应已平衡（clip_stack 为空），残留说明上层漏 restore"
        );
        self.pop_clips_to(0);
        debug_assert_eq!(
            self.pushed_layers, 0,
            "EndDraw 前合成层应已平衡（pushed_layers==0），残留说明上层 push_layer/pop_layer 不平衡"
        );
        while self.pushed_layers > 0 {
            unsafe { self.ctx.PopLayer() };
            self.pushed_layers -= 1;
        }
        // 层已清空，把文字抗锯齿模式一并复位。ctx 是跨帧复用的，若强制清理后模式停在
        // GRAYSCALE，下一帧的正常文字就会平白丢掉 ClearType 的子像素清晰度。
        self.sync_text_aa();
    }
}

impl Canvas for D2DCanvas<'_> {
    /// 本帧能落笔的世界范围：D2D 这条路每帧都是整窗重绘（`as_pixmap` 返回 `None`，
    /// 宿主据此不走局部路径），故可见范围就是客户区。
    ///
    /// **不能沿用 trait 默认的 `None`**：调用方把 `None` 读作"拿不到范围，那就整个画"，
    /// 而内容远高于视口的节点——三万行的文件列表，measure 报 60 万 px 高——会因此每帧
    /// 绘制全部行。实测帧耗时 828 ms，而报出可见范围后回到 7 ms。
    ///
    /// 物理→逻辑向外取整并各放一像素：契约要求返回可见范围的**超集**，报小了会丢内容。
    fn cull_rect(&self) -> Option<crate::geometry::Rect> {
        let s = if self.scale > 0.0 { self.scale } else { 1.0 };
        let w = (self.size.w as f32 / s).ceil() as i32;
        let h = (self.size.h as f32 / s).ceil() as i32;
        Some(crate::geometry::Rect::new(0, 0, w, h).inflate(1))
    }

    fn dpi_scale(&self) -> f32 {
        self.scale
    }

    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, paint: &Paint) {
        // 对齐物理像素，与软 / wgpu 后端及本后端的描边同一份公式（见 `align_to_device`）。
        // 缺了它，150% 下选中底、悬停高亮的上下边落在半像素上，各糊出一行。
        let (x, y, w, h) = crate::render::align_to_device(x, y, w, h, self.scale);
        let brush = self.fill_brush(paint, x, y, w, h);
        unsafe { self.ctx.FillRectangle(&rect_f(x, y, w, h), &brush) };
    }

    fn fill_round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, paint: &Paint) {
        let (x, y, w, h) = crate::render::align_to_device(x, y, w, h, self.scale);
        let brush = self.fill_brush(paint, x, y, w, h);
        let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
        let rr = D2D1_ROUNDED_RECT {
            rect: rect_f(x, y, w, h),
            radiusX: r,
            radiusY: r,
        };
        unsafe { self.ctx.FillRoundedRectangle(&rr, &brush) };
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
        // 对齐物理像素整数坐标：矩形四边乘以 scale 取整后还原，
        // 使描边中心（边 + half_width）在物理坐标上落在半像素（n+0.5），
        // 从而描边两侧各 0.5px 恰好覆盖完整一列物理像素，消除 125%/150% 等
        // 非整数 DPI 下的亚像素抗锯齿模糊。与填充同一份公式，否则底色与边框会错开。
        let (x, y, w, h) = crate::render::align_to_device(x, y, w, h, self.scale);
        // 线宽也取整数个物理像素，否则 150% 下 1px 边框是一实一虚两行
        let width = crate::render::align_stroke_width(width, self.scale);

        let width = width.min(w / 2.0).min(h / 2.0).max(0.0);
        let half = width / 2.0;
        // 内缩半个线宽：D2D 描边以路径为中线对称外扩，内缩使描边落在 (x,y,w,h) 框内，
        // 与 SkiaCanvas 的描边几何一致。
        let r = (radius - half).max(0.0);
        let rr = D2D1_ROUNDED_RECT {
            rect: rect_f(x + half, y + half, w - width, h - width),
            radiusX: r,
            radiusY: r,
        };
        let brush = self.stroke_brush(paint);
        unsafe { self.ctx.DrawRoundedRectangle(&rr, &brush, width, None) };
    }

    fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, paint: &Paint) {
        let (x0, y0, x1, y1, width) = crate::render::align_line(x0, y0, x1, y1, width, self.scale);
        let brush = self.stroke_brush(paint);
        unsafe {
            self.ctx
                .DrawLine(vec2(x0, y0), vec2(x1, y1), &brush, width, None)
        };
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, paint: &Paint) {
        // 渐变包围盒为圆的外接正方形（与 SkiaCanvas 一致）。
        let brush = self.fill_brush(paint, cx - r, cy - r, 2.0 * r, 2.0 * r);
        let ellipse = D2D1_ELLIPSE {
            point: vec2(cx, cy),
            radiusX: r,
            radiusY: r,
        };
        unsafe { self.ctx.FillEllipse(&ellipse, &brush) };
    }

    fn fill_polygon(&mut self, contours: &[&[(f32, f32)]], paint: &Paint) {
        // D2D 路径几何：一次性光栅化，边缘双向抗锯齿，与软路径同为非零环绕规则。
        // 建不出几何（极少见的设备状态）时退回 trait 的逐行扫描实现，不至于什么都不画。
        let drawable: Vec<&[(f32, f32)]> =
            contours.iter().copied().filter(|c| c.len() >= 3).collect();
        if drawable.is_empty() {
            return;
        }
        let geometry = unsafe {
            let Ok(factory) = self.ctx.GetFactory() else {
                return crate::render::fill_polygon_rows(self, &drawable, paint);
            };
            let Ok(geometry) = factory.CreatePathGeometry() else {
                return crate::render::fill_polygon_rows(self, &drawable, paint);
            };
            let Ok(sink) = geometry.Open() else {
                return crate::render::fill_polygon_rows(self, &drawable, paint);
            };
            sink.SetFillMode(D2D1_FILL_MODE_WINDING);
            for c in &drawable {
                sink.BeginFigure(vec2(c[0].0, c[0].1), D2D1_FIGURE_BEGIN_FILLED);
                let rest: Vec<Vector2> = c[1..].iter().map(|&(x, y)| vec2(x, y)).collect();
                sink.AddLines(&rest);
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            }
            if sink.Close().is_err() {
                return crate::render::fill_polygon_rows(self, &drawable, paint);
            }
            geometry
        };
        // 渐变包围盒取所有顶点的外接矩形（与软路径同一约定）。
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in drawable.iter().flat_map(|c| c.iter()) {
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
        let brush = self.fill_brush(paint, x0, y0, x1 - x0, y1 - y0);
        unsafe {
            self.ctx
                .FillGeometry(&geometry, &brush, None::<&ID2D1Brush>)
        };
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
        // 与软路径同源的禁用/退化判定（WINDUI_NOSHADOW、全透明、零尺寸跳过）。
        if color.a == 0 || w <= 0.0 || h <= 0.0 || crate::render::skia::shadows_disabled() {
            return;
        }
        // ★ 全程按**物理像素**烘焙。此前按逻辑像素烘焙，再由主 ctx 的 SetTransform(scale)
        //   连同 DrawBitmap 的 LINEAR 插值一起放大：125%/150% DPI 下等于把一张低分辨率的
        //   软阴影拉大，边缘出现插值台阶。阴影是纯渐变，最经不起重采样。
        let s = self.scale.max(0.01);
        let wpx = (w * s).ceil().max(1.0) as u32;
        let hpx = (h * s).ceil().max(1.0) as u32;
        let r = radius.min(w / 2.0).min(h / 2.0).max(0.0) * s;
        // 标准差：3 趟 box-blur(半径 r) 的方差≈r²+r，故高斯 σ≈blur 与软路径扩散量同量级。
        let sigma = blur.max(0.0) * s;
        // 模糊外扩：高斯 3σ 覆盖 >99%，成品四周各留 margin 像素容纳模糊溢出。
        let margin = (sigma * 3.0).ceil().max(0.0) as u32;
        let rgba = ((color.r as u32) << 24)
            | ((color.g as u32) << 16)
            | ((color.b as u32) << 8)
            | color.a as u32;
        // 成品位图的总尺寸（掩膜 + 四周模糊外扩）。
        let (dst_w, dst_h) = (wpx + 2 * margin, hpx + 2 * margin);
        // 一端「花纹」的宽度（模糊外扩 + 圆角 + 模糊渗透），两端之间才是可拉伸的均匀带。
        let rr = r.round() as u32;
        let edge = shadow_edge(margin, rr);
        // 9-slice 前提：两端花纹加中间的均匀带要塞得进目标。窄到放不下的（细分隔条、
        // 小圆点）退回整张烘焙——它们本来就小，省不出什么，反倒是切片会把圆角挤变形。
        let sliceable = dst_w >= 2 * edge + SHADOW_CORE && dst_h >= 2 * edge + SHADOW_CORE;
        // 代理掩膜：两端花纹（不含各自的外扩，那是烘焙时加的）+ 中间均匀带，
        // 与元素实际尺寸无关。烘焙后位图边长恰为 `2 * edge + SHADOW_CORE`，
        // 与 `shadow_slices` 的假设对齐。
        let proxy = 2 * (margin + rr) + SHADOW_CORE;
        let (mask_w, mask_h) = if sliceable {
            (proxy, proxy)
        } else {
            (wpx, hpx)
        };
        let key: ShadowKey = if sliceable {
            (rr, sigma.to_bits(), rgba, 0, 0)
        } else {
            (rr, sigma.to_bits(), rgba, wpx, hpx)
        };
        // 取/烘焙成品（模糊一次、缓存复用）。烘焙失败则跳过本阴影。
        let baked = match self.shadow_cache.get(&key) {
            Some(b) => b.clone(),
            None => {
                let Some(b) = self.bake_shadow(mask_w, mask_h, r, sigma, margin, color) else {
                    return;
                };
                // 防无界增长：按字节封顶，超阈值整体清空重建（见 `shadow_bytes`）。
                let bytes = (mask_w + 2 * margin) as u64 * (mask_h + 2 * margin) as u64 * 4;
                if *self.shadow_bytes + bytes > SHADOW_CACHE_MAX_BYTES {
                    self.shadow_cache.clear();
                    *self.shadow_bytes = 0;
                }
                self.shadow_cache.insert(key, b.clone());
                *self.shadow_bytes += bytes;
                b
            }
        };
        // 主 ctx 每帧仅合成缓存位图：成品的 (margin,margin) 对应阴影矩形左上，故左上对齐
        // (x-margin, y-margin)，模糊溢出落在边缘（偏移/外扩已由调用方算入 x,y,w,h）。
        // 成品是物理像素，而 dest 走**逻辑坐标**（ctx 的 SetTransform 会再乘回 scale）——
        // 故此处一律 ÷s，换算后物理尺寸与位图 1:1，不触发重采样。
        let m = margin as f32 / s;
        let (ox, oy) = (x - m, y - m);
        if !sliceable {
            let dest = rect_f(ox, oy, dst_w as f32 / s, dst_h as f32 / s);
            unsafe {
                self.ctx.DrawBitmap(
                    &baked,
                    Some(&dest),
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
            }
            return;
        }
        // 9-slice：四角原样搬、四边单向拉伸、中心整块拉伸。九块的目标边界两两共用同一个
        // 浮点值，故即使 (ox,oy) 落在半像素上，块与块之间也不会裂出缝。
        let cols = shadow_slices(edge, dst_w);
        let rows = shadow_slices(edge, dst_h);
        for &(sy, sh, dy, dh) in &rows {
            if dh == 0 {
                continue;
            }
            for &(sx, sw, dx, dw) in &cols {
                if dw == 0 {
                    continue;
                }
                let src = rect_f(sx as f32, sy as f32, sw as f32, sh as f32);
                let dest = rect_f(
                    ox + dx as f32 / s,
                    oy + dy as f32 / s,
                    dw as f32 / s,
                    dh as f32 / s,
                );
                unsafe {
                    self.ctx.DrawBitmap(
                        &baked,
                        Some(&dest),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        Some(&src),
                        None,
                    );
                }
            }
        }
    }

    fn draw_image(
        &mut self,
        img: &crate::render::image::Image,
        dst: crate::geometry::Rect,
        fit: crate::render::image::Fit,
        radius: f32,
        opacity: f32,
    ) {
        use crate::render::image::Fit;
        // ★ 全程逻辑坐标：D2D 已 SetTransform(scale)，会把逻辑值放大到物理像素。绝不在此 ×scale
        //   （软路径 SkiaCanvas::draw_image 的 ×scale 是因其直画物理 pixmap、无变换；此处变换统一物理化）。
        let opacity = opacity.clamp(0.0, 1.0);
        if opacity <= 0.0 || dst.is_empty() {
            return;
        }
        let (iw, ih) = (img.width() as f32, img.height() as f32);
        if iw <= 0.0 || ih <= 0.0 {
            return;
        }
        // 上传/取缓存的 GPU 位图；失败（如尺寸非法/创建失败）直接放弃本图。
        let Some(bitmap) = self.image_bitmap(img) else {
            return;
        };

        let (dw0, dh0) = (dst.w as f32, dst.h as f32);
        // 按 fit 求缩放因子（镜像 SkiaCanvas::draw_image 语义）。None 用 1.0：1 图片像素 = 1 逻辑 dp，
        // DPI 物理化交给 context 的 SetTransform（不像软路径 ×scale，那是因软路径直画物理 pixmap）。
        let scale = self.scale;
        let (sx, sy) = match fit {
            Fit::Fill => (dw0 / iw, dh0 / ih),
            Fit::Contain => {
                let s = (dw0 / iw).min(dh0 / ih);
                (s, s)
            }
            Fit::Cover => {
                let s = (dw0 / iw).max(dh0 / ih);
                (s, s)
            }
            Fit::None => (1.0, 1.0),
            // 1 图片像素 = 1 物理 px：逻辑缩放取 1/scale，经 ctx 的 SetTransform 物理化后
            // 恰为 1:1（吸附分支 dw×scale == iw 精确命中），不随 DPI 缩放、无插值。
            Fit::Physical => (1.0 / scale, 1.0 / scale),
        };
        let (mut dw, mut dh) = (iw * sx, ih * sy);
        // 物理尺寸与源图相差不足 1 像素时吸附为 1:1（镜像 SkiaCanvas::draw_image）：
        // DPI 感知的矢量图标经此免去一次双线性重采样。此处 dw/dh 是逻辑值，
        // 故与源像素比较前要 ×scale。Physical 恰好精确命中（dw×scale == iw），动作无变化。
        if scale > 0.0 && (dw * scale - iw).abs() < 1.0 && (dh * scale - ih).abs() < 1.0 {
            dw = iw / scale;
            dh = ih / scale;
        }
        // 在 dst 框内居中（Cover/None 的溢出由裁剪收口）。
        let tx = dst.x as f32 + (dw0 - dw) / 2.0;
        let ty = dst.y as f32 + (dh0 - dh) / 2.0;
        // 落点吸附到整数**物理**像素：本路径全程逻辑坐标（ctx 已 SetTransform(scale)），
        // 逻辑整数在 125%/150% 下会落到半物理像素上，DrawBitmap 的 LINEAR 插值照样糊。
        let (tx, ty) = match scale > 0.0 {
            true => ((tx * scale).round() / scale, (ty * scale).round() / scale),
            false => (tx, ty),
        };
        let dest_rect = D2D_RECT_F {
            left: tx,
            top: ty,
            right: tx + dw,
            bottom: ty + dh,
        };

        // 裁剪到 dst（圆角 radius；Cover/None 溢出由此收口）。
        let r = radius.min(dw0 / 2.0).min(dh0 / 2.0).max(0.0);
        if r <= 0.0 {
            // 矩形裁剪：轴对齐 clip（ALIASED 与软后端整数矩形 mask 边缘一致），廉价。
            let clip = rect_f(dst.x as f32, dst.y as f32, dw0, dh0);
            unsafe {
                self.ctx
                    .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
                self.ctx.DrawBitmap(
                    &bitmap,
                    Some(&dest_rect),
                    opacity,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None, // 整图源
                    None, // 无透视变换
                );
                self.ctx.PopAxisAlignedClip();
            }
        } else {
            // 圆角裁剪：用圆角矩形几何体作 layer 的 geometricMask。圆角图片较少见，
            // 几何体每次创建可接受。TODO：若成热点再按 (dst.w,dst.h,radius) 缓存几何体。
            let rr = D2D1_ROUNDED_RECT {
                rect: rect_f(dst.x as f32, dst.y as f32, dw0, dh0),
                radiusX: r,
                radiusY: r,
            };
            // GetFactory 在 ID2D1Resource（ctx 实现），返回 ID2D1Factory（含 CreateRoundedRectangleGeometry）。
            let geom = unsafe {
                let factory = match self.ctx.GetFactory() {
                    Ok(f) => f,
                    Err(_) => return,
                };
                match factory.CreateRoundedRectangleGeometry(&rr) {
                    Ok(g) => g,
                    Err(_) => return,
                }
            };
            // `geometricMask` 是 `ManuallyDrop`——结构体析构时**不会**帮我们松开这份 COM
            // 引用，必须在 PopLayer 之后自己还。漏掉的话每画一张圆角图片就漏一个几何体
            // （约 230 字节），而带圆角图标的工具栏每帧要走这里二十多次：实测每 200 帧
            // 稳定涨 1.2 MB，持续交互约 21 MB/分钟，且永不回落。
            let mut params = D2D1_LAYER_PARAMETERS1 {
                contentBounds: INFINITE_RECT,
                geometricMask: std::mem::ManuallyDrop::new(Some(geom.into())),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity: 1.0,
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS1_NONE,
            };
            unsafe {
                self.ctx.PushLayer(&params, None);
                self.ctx.DrawBitmap(
                    &bitmap,
                    Some(&dest_rect),
                    opacity,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None, // 整图源
                    None, // 无透视变换
                );
                self.ctx.PopLayer();
                // 图层已弹出，D2D 不再引用这份掩膜，此时还引用是安全的。
                // `opacityBrush` 是 `None`，无需同样处理。
                std::mem::ManuallyDrop::drop(&mut params.geometricMask);
            }
        }
    }

    fn draw_text(
        &mut self,
        text: &str,
        rect: crate::geometry::Rect,
        color: Color,
        align: crate::spec::Align,
        ts: &crate::text::TextStyle,
    ) {
        // ★ 全程逻辑坐标：D2D 已 SetTransform(scale)，会把逻辑值放大到物理像素。
        //   绝不在此 ×scale（软渲染 DWriteEngine::draw 的 ×scale 是因其直画物理 pixmap、无变换）。
        if text.is_empty() || rect.is_empty() {
            return;
        }
        // 横向在 rect.w 内排版/对齐；纵向**不约束**（maxHeight=MAX），由下方按 metrics 手动定位。
        // 纵向不进 layout 的 ParagraphAlignment，避免文本超高时 CENTER 把多行上下对称裁切
        // （用户实测：2 行空间里 3 行被居中、首尾各裁半行）。缓存复用避免每帧重建。
        let Some(layout) = self.text_layout(text, ts, rect.w as f32, f32::MAX) else {
            return;
        };
        // 水平：与软路径 text_x0 的 Start/Center/End 语义一致（Stretch 同 Start→LEADING）。
        let h_align = match align {
            crate::spec::Align::Start | crate::spec::Align::Stretch => {
                DWRITE_TEXT_ALIGNMENT_LEADING
            }
            crate::spec::Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
            crate::spec::Align::End => DWRITE_TEXT_ALIGNMENT_TRAILING,
        };
        // 文本块总高（含软/硬换行的全部行），用于纵向定位。
        let mut m = windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
        let th = if unsafe { layout.GetMetrics(&mut m) }.is_ok() {
            m.height
        } else {
            0.0
        };
        unsafe {
            let _ = layout.SetTextAlignment(h_align);
            // 顶对齐（纵向位置由 origin.y 控制），配合下方 (h-th).max(0) 实现"装得下居中、装不下顶对齐"。
            let _ = layout.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
        }
        // 纵向定位走 TextEngine::draw 的共享契约：装得下垂直居中、装不下顶对齐
        // （origin 在 rect 顶部，超出部分由上层裁剪收口）。软硬两路同源，不得各写各的。
        let oy = rect.y as f32 + crate::text::block_offset_y(rect.h as f32, th);
        let origin = vec2(rect.x as f32, oy);
        // 半透明文字：alpha 全部交给合成层承载，brush 只管颜色。
        //
        // ENABLE_COLOR_FONT 路径（彩色 emoji 如 toast 的 ℹ）绕过 brush alpha，对它们
        // 只有层的 opacity 有效；而普通文字的 brush alpha 是**生效**的——两处各乘一次
        // 就成了双重削弱。实测半透明黑字的峰值黑度只有软路径的一半（192 : 384），
        // toast 淡入淡出走的正是这条路（`scale_alpha` 把 alpha 乘进文字颜色）。
        // 交给层承载是唯一对两类字形都成立的做法。
        //
        // 层内抗锯齿模式由 `push_layer`→`sync_text_aa` 按深度决定，此处不再手工切换：
        // 手工切换要面对"恢复成什么"，而层套层时写死恢复 ClearType 会让外层文字消失。
        let semi = color.a < 255;
        if semi {
            self.push_layer(color.a as f32 / 255.0);
        }
        // 文字色复用 solid brush（取一次→立即绘制，符合 solid 共享约束）。
        let brush = self.solid_brush(Color::rgba(color.r, color.g, color.b, 255));
        unsafe {
            // ENABLE_COLOR_FONT：让彩色 emoji（如工具栏 😊、toast ℹ）正常渲染而非单色轮廓。
            self.ctx.DrawTextLayout(
                origin,
                &layout,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
        }
        if semi {
            self.pop_layer();
        }
    }

    fn measure_text(&mut self, text: &str, ts: &crate::text::TextStyle) -> crate::geometry::Size {
        // 用同一 DirectWrite 工厂建 layout + GetMetrics 返回**逻辑** Size（与软路径一致，
        // 不 ×scale）。失败/空文本回退粗估，保证光标占位与编译。
        let size = ts.size;
        let line_h = ts.line_height_px().unwrap_or(size);
        if text.is_empty() {
            return crate::geometry::Size::new(0, line_h.ceil() as i32);
        }
        let fallback = || {
            crate::geometry::Size::new(
                (text.chars().count() as f32 * size * 0.6).ceil() as i32,
                line_h.ceil() as i32,
            )
        };
        let Some(layout) = self.text_layout(text, ts, f32::MAX, f32::MAX) else {
            return fallback();
        };
        let mut m = windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
        if unsafe { layout.GetMetrics(&mut m) }.is_err() {
            return fallback();
        }
        // DWRITE_TEXT_METRICS::width 不含尾随空白宽度（连续空格会被折叠为同一宽度），
        // 导致光标定位到尾随空格处时 x 坐标不再前进；改用 widthIncludingTrailingWhitespace。
        crate::geometry::Size::new(
            m.widthIncludingTrailingWhitespace.ceil() as i32,
            m.height.ceil() as i32,
        )
    }

    fn text_advance(&mut self, text: &str, ts: &crate::text::TextStyle) -> f32 {
        // 与 measure_text 同一次排版，只是不取整（d2d 整体工作在逻辑坐标，无需除 scale）。
        if text.is_empty() {
            return 0.0;
        }
        let fallback = text.chars().count() as f32 * ts.size * 0.6;
        let Some(layout) = self.text_layout(text, ts, f32::MAX, f32::MAX) else {
            return fallback;
        };
        let mut m = windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
        if unsafe { layout.GetMetrics(&mut m) }.is_err() {
            return fallback;
        }
        m.widthIncludingTrailingWhitespace
    }

    fn measure_text_wrapped(
        &mut self,
        text: &str,
        ts: &crate::text::TextStyle,
        max_width: f32,
    ) -> crate::geometry::Size {
        // 与 measure_text 同源，仅 maxWidth 改传 max_width 触发按宽度换行（纵向仍不限）。
        let size = ts.size;
        let line_h = ts.line_height_px().unwrap_or(size);
        if text.is_empty() {
            return crate::geometry::Size::new(0, line_h.ceil() as i32);
        }
        let fallback = || {
            let per_line = ((max_width / (size * 0.6)).floor() as usize).max(1);
            let chars = text.chars().count().max(1);
            let lines = chars.div_ceil(per_line).max(1);
            crate::geometry::Size::new(
                max_width.ceil() as i32,
                (line_h.ceil() as i32) * lines as i32,
            )
        };
        let Some(layout) = self.text_layout(text, ts, max_width, f32::MAX) else {
            return fallback();
        };
        let mut m = windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
        if unsafe { layout.GetMetrics(&mut m) }.is_err() {
            return fallback();
        }
        crate::geometry::Size::new(m.width.ceil() as i32, m.height.ceil() as i32)
    }

    fn text_line_metrics(
        &mut self,
        text: &str,
        ts: &crate::text::TextStyle,
    ) -> crate::text::LineMetrics {
        // 与 measure_text 同一 DirectWrite 工厂排版，首行 GetLineMetrics 取基线。
        // d2d 路径整体工作在逻辑坐标（DPI 由变换承担），无需除 scale。
        let approx = || {
            let h = ts.line_height_px().unwrap_or(ts.size);
            crate::text::LineMetrics {
                ascent: h * 0.8,
                descent: h * 0.2,
            }
        };
        if text.is_empty() {
            return approx();
        }
        let Some(layout) = self.text_layout(text, ts, f32::MAX, f32::MAX) else {
            return approx();
        };
        let mut lm = [windows::Win32::Graphics::DirectWrite::DWRITE_LINE_METRICS::default(); 1];
        let mut n = 0u32;
        // 面向单行文本；超一行时缓冲区不足返回错误且不保证写入数据——lm[0] 保持
        // 零初始化，由下方 `height <= 0.0` 兜底回退近似值，勿删该防御判断。
        let _ = unsafe { layout.GetLineMetrics(Some(&mut lm), &mut n) };
        if n == 0 || lm[0].height <= 0.0 {
            return approx();
        }
        crate::text::LineMetrics {
            ascent: lm[0].baseline,
            descent: lm[0].height - lm[0].baseline,
        }
    }

    fn push_layer(&mut self, opacity: f32) {
        // 无限 contentBounds 不裁剪层内容（裁剪由 clip 栈负责）。
        self.push_layer_bounded(opacity, INFINITE_RECT);
    }

    /// 告知 D2D 层内容的范围（逻辑坐标，与绘制同一空间），它据此只为这块分配层资源。
    fn push_layer_in(&mut self, opacity: f32, bounds: crate::geometry::Rect) {
        let b = rect_f(
            bounds.x as f32,
            bounds.y as f32,
            bounds.w as f32,
            bounds.h as f32,
        );
        self.push_layer_bounded(opacity, b);
    }

    fn pop_layer(&mut self) {
        // 守卫防溢出（仿 Skia pop_layer 的 if let Some）：仅在有未配对层时 Pop。
        if self.pushed_layers > 0 {
            unsafe { self.ctx.PopLayer() };
            self.pushed_layers -= 1;
            self.sync_text_aa();
        }
    }

    fn save(&mut self) {
        // 记录当前裁剪栈深度，restore() 据此 pop 回此快照。
        self.saves.push(self.clip_stack.len());
    }

    fn restore(&mut self) {
        if let Some(target) = self.saves.pop() {
            self.pop_clips_to(target);
        }
    }

    fn clip_rect(&mut self, r: crate::geometry::Rect) {
        // 契约：clip_rect 须在 save() 之后（与 restore() 配对），否则裁剪会泄漏。
        debug_assert!(
            !self.saves.is_empty(),
            "clip_rect 必须在 save() 之后调用，以与 restore() 配对"
        );
        // PushAxisAlignedClip 自动与现有 clip 栈求交，无需手算交集。
        // 逻辑坐标：当前 SetTransform(scale) 会对 clip rect 施加缩放（仅缩放不旋转，
        // axis-aligned 仍成立）。ALIASED 与软后端的整数矩形 mask 边缘语义一致。
        // 边界按物理像素取整后再还原成逻辑值，直接用软后端 mask 的 `Rect::scaled`：
        // ALIASED 裁剪按像素中心判定，边落在半像素上时会和对齐过的底色差出一列。
        // 不走 `align_to_device`——它受 `PixelSnap` 管，`with_pixel_snap(Off)` 里画图标时
        // 裁剪区会跟着落到半像素上，而软 / GPU 后端的裁剪始终取整。
        let s = self.scale;
        debug_assert!(s > 0.0, "D2D 画布缩放必须为正，实得 {s}");
        let p = r.scaled(s);
        let rect = rect_f(
            p.x as f32 / s,
            p.y as f32 / s,
            p.w as f32 / s,
            p.h as f32 / s,
        );
        unsafe {
            self.ctx
                .PushAxisAlignedClip(&rect, D2D1_ANTIALIAS_MODE_ALIASED)
        };
        self.clip_stack.push(None);
    }

    fn clip_round_rect(&mut self, r: crate::geometry::Rect, radii: crate::geometry::Corners) {
        debug_assert!(
            !self.saves.is_empty(),
            "clip_round_rect 必须在 save() 之后调用，以与 restore() 配对"
        );
        // 四角全 0 即矩形裁剪，走便宜的轴对齐裁剪。
        if radii.max() <= 0.0 {
            return self.clip_rect(r);
        }
        // 外框与矩形裁剪同一套物理取整（`Rect::scaled` 再还原逻辑值）。
        let s = self.scale;
        let p = r.scaled(s);
        let (x, y, w, h) = (
            p.x as f32 / s,
            p.y as f32 / s,
            p.w as f32 / s,
            p.h as f32 / s,
        );
        let Some(geom) = round_clip_geometry(self.ctx, x, y, w, h, radii, s) else {
            // 建不出几何体（极少见的设备状态）：退化为外框矩形裁剪，至少不越出外框。
            return self.clip_rect(r);
        };
        // 层用 INITIALIZE_FROM_BACKGROUND：层内先拷入底图，ClearType 文字才有底色可依。
        // 不加的话 D2D 对层内 ClearType 文字是**整段不画**（见 `sync_text_aa`），而圆角
        // 卡片里恰恰全是文字。拷贝范围由 contentBounds 限在外框内，不是整窗。
        // 不计入 `pushed_layers`：那个计数决定文字降为灰度，这里底色是真实的，不必降。
        let mut params = D2D1_LAYER_PARAMETERS1 {
            contentBounds: rect_f(x, y, w, h),
            geometricMask: std::mem::ManuallyDrop::new(Some(geom.clone())),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: 1.0,
            opacityBrush: std::mem::ManuallyDrop::new(None),
            layerOptions: D2D1_LAYER_OPTIONS1_INITIALIZE_FROM_BACKGROUND,
        };
        unsafe {
            self.ctx.PushLayer(&params, None);
            // 结构体里那份克隆的引用立即还掉；栈里留的 `geom` 保活到 PopLayer 之后。
            std::mem::ManuallyDrop::drop(&mut params.geometricMask);
        }
        self.clip_stack.push(Some(geom));
    }
}

impl D2DCanvas<'_> {
    /// 按 LIFO 弹出裁剪直到栈深为 `depth`：轴对齐裁剪 `PopAxisAlignedClip`，圆角裁剪
    /// `PopLayer` 后再还几何体引用。
    fn pop_clips_to(&mut self, depth: usize) {
        while self.clip_stack.len() > depth {
            match self.clip_stack.pop().flatten() {
                None => unsafe { self.ctx.PopAxisAlignedClip() },
                Some(geom) => {
                    unsafe { self.ctx.PopLayer() };
                    drop(geom);
                }
            }
        }
    }
}

/// 圆角裁剪的几何体（逻辑坐标，D2D 的世界变换负责物理化）。四角相同走原生圆角矩形
/// （真圆弧），四角各异用折线轮廓（`corners_contour` 的弦高 < 0.1 物理像素）。
fn round_clip_geometry(
    ctx: &ID2D1DeviceContext,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radii: crate::geometry::Corners,
    scale: f32,
) -> Option<ID2D1Geometry> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let k = radii.fit(w, h);
    unsafe {
        let factory = ctx.GetFactory().ok()?;
        if k.is_uniform() {
            let rr = D2D1_ROUNDED_RECT {
                rect: rect_f(x, y, w, h),
                radiusX: k.top_left,
                radiusY: k.top_left,
            };
            return factory
                .CreateRoundedRectangleGeometry(&rr)
                .ok()?
                .cast()
                .ok();
        }
        let pts = crate::render::corners_contour(x, y, w, h, k, scale);
        if pts.len() < 3 {
            return None;
        }
        let geometry = factory.CreatePathGeometry().ok()?;
        let sink = geometry.Open().ok()?;
        sink.SetFillMode(D2D1_FILL_MODE_WINDING);
        sink.BeginFigure(vec2(pts[0].0, pts[0].1), D2D1_FIGURE_BEGIN_FILLED);
        let rest: Vec<Vector2> = pts[1..].iter().map(|&(x, y)| vec2(x, y)).collect();
        sink.AddLines(&rest);
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close().ok()?;
        geometry.cast().ok()
    }
}

/// 合成层的“无限” contentBounds：层内容不被边界裁剪（裁剪交给 clip 栈）。
/// 用足够大的有限值（windows-rs 无 InfiniteRect 辅助常量），±1e7 远超任何窗口尺寸。
const INFINITE_RECT: D2D_RECT_F = D2D_RECT_F {
    left: -1e7,
    top: -1e7,
    right: 1e7,
    bottom: 1e7,
};

/// `&str` → UTF-16（不含 NUL），供 `CreateTextLayout`（带长度，不需 NUL）。
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// `&str` → 以 NUL 结尾的 UTF-16，供 `CreateTextFormat`/locale（PCWSTR 需 NUL 终止）。
fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 构造 D2D 矩形（left/top/right/bottom，注意非 x/y/w/h）。
fn rect_f(x: f32, y: f32, w: f32, h: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

/// 逻辑坐标点 → D2D 的 `Vector2`（点/端点统一类型）。
fn vec2(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

/// 线性渐变的轴是否平行于某条坐标轴。决定画刷用单位空间还是绝对坐标构造。
///
/// 单位空间画刷靠 `SetTransform(diag(w,h))` 映射到目标矩形，好处是与位置/尺寸无关、
/// 一条缓存能跨所有控件复用。但**非等比缩放不保持垂直关系**：单位空间里轴 `(1,1)` 的
/// 等色线方向是 `(-1,1)`，被 `diag(w,h)` 变换后成了 `(-w,h)`，而正确的等色线应垂直于
/// 变换后的轴 `(w,h)`、即 `(-h,w)`——两者只在 `w == h` 时相等。
///
/// 于是 100×70 的矩形上画 `(0,0)→(1,1)` 的渐变，GPU 侧的轴角度是 45° 而非正确的 35°：
/// 实测右上角与左下角都取到 t=0.5，而软路径分别是 0.671 / 0.329。轴平行于坐标轴时
/// 等色线也平行于另一条坐标轴，非等比缩放不改变正交关系，故那条路径安全、保留复用。
fn linear_axis_aligned(start: (f32, f32), end: (f32, f32)) -> bool {
    const EPS: f32 = 1e-6;
    (start.0 - end.0).abs() < EPS || (start.1 - end.1).abs() < EPS
}

/// `Color`（非预乘 sRGB u8）→ D2D `D2D1_COLOR_F`（直通 RGBA / 255）。
fn d2d_color(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c.r as f32 / 255.0,
        g: c.g as f32 / 255.0,
        b: c.b as f32 / 255.0,
        a: c.a as f32 / 255.0,
    }
}

/// 离屏渲染：把一次 D2D 绘制取回 `Pixmap`。
///
/// 整体门控在 `cfg(test)`：现阶段唯一用途就是测试。要让 `--screenshot` 也能出
/// GPU 图，需先把它改造成**可复用**的离屏后端——截图会依次渲染初始帧、点击帧、
/// 悬停帧，每帧重建一整条 D3D/D2D 设备链并不合理。那是独立的一步，届时连同
/// `run_offscreen` 的后端选择一起放开。
/// 离屏 D2D 渲染：设备链与各类缓存建一次，可反复渲染多帧并把像素取回 `Pixmap`。
///
/// 存在的理由是**这条路径原本无法验证**：窗口后端的像素在 swapchain 里读不回来，
/// 而离屏截图（`run_offscreen`）恒走软渲染。于是 d2d.rs 的一千五百行长期零测试，
/// 软硬两路画得像不像全靠肉眼看。取回 `Pixmap` 后，既有的截图比对与墨量判据即可
/// 原样用在 GPU 路径上。
///
/// 走的是与窗口后端**同一个** `D2DTarget`/`D2DCanvas`，只把呈现目标从 swapchain 换成
/// 离屏位图——否则测出来的不是生产行为。缓存（渐变/字体/排版/图片/阴影）跨帧复用，
/// 与窗口后端同构：截图要连渲初始帧、点击帧、悬停帧，每帧重建设备链既慢又测不出
/// 缓存相关的行为。
pub(crate) mod offscreen {
    use super::*;
    use tiny_skia::Pixmap;
    use windows::Win32::Graphics::Direct2D::{D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_MAP_OPTIONS_READ};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

    pub(crate) struct OffscreenBackend {
        ctx: ID2D1DeviceContext,
        bake_ctx: ID2D1DeviceContext,
        dwrite_factory: IDWriteFactory,
        private_use: Option<PrivateUseFont>,
        solid: ID2D1SolidColorBrush,
        /// 渲染目标位图（与窗口后端的后备缓冲同格式：BGRA8 预乘、96 DPI）。
        target: ID2D1Bitmap1,
        /// CPU 可读的暂存位图。D2D 不允许直接 Map 渲染目标，须先 CopyFromBitmap。
        staging: ID2D1Bitmap1,
        w: u32,
        h: u32,
        grad_cache: HashMap<GradKey, ID2D1Brush>,
        format_cache: HashMap<FormatKey, IDWriteTextFormat>,
        layout_cache: HashMap<LayoutKey, IDWriteTextLayout>,
        image_cache: ImageCache,
        image_bytes: u64,
        shadow_effect: Option<ID2D1Effect>,
        shadow_cache: HashMap<ShadowKey, ID2D1Bitmap1>,
        shadow_bytes: u64,
    }

    impl OffscreenBackend {
        /// 缓存里现有多少张位图。**仅供测试**：验字节预算是否触发了清空重建。
        #[cfg(test)]
        pub(crate) fn cached_images(&self) -> usize {
            self.image_cache.len()
        }

        /// 缓存位图的字节账。**仅供测试**。
        #[cfg(test)]
        pub(crate) fn cached_image_bytes(&self) -> u64 {
            self.image_bytes
        }

        /// 建一个 `w×h` 的离屏后端。无可用 D2D 运行时返回 `None`（绝不 panic）。
        pub(crate) fn new(w: u32, h: u32) -> Option<Self> {
            if w == 0 || h == 0 {
                return None;
            }
            unsafe { Self::create(w, h) }
        }

        unsafe fn create(w: u32, h: u32) -> Option<Self> {
            let (d2d_device, dwrite_factory) = offscreen_device()?;
            let ctx = d2d_device.CreateDeviceContext(Default::default()).ok()?;
            let bake_ctx = d2d_device.CreateDeviceContext(Default::default()).ok()?;
            let size = D2D_SIZE_U {
                width: w,
                height: h,
            };
            let pixel_format = D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            };
            let props = |options| D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: pixel_format,
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: options,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let target: ID2D1Bitmap1 = ctx
                .CreateBitmap(
                    size,
                    None,
                    0,
                    &props(D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW),
                )
                .ok()?;
            let staging: ID2D1Bitmap1 = ctx
                .CreateBitmap(
                    size,
                    None,
                    0,
                    &props(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW),
                )
                .ok()?;
            let solid = ctx
                .CreateSolidColorBrush(&d2d_color(Color::rgba(0, 0, 0, 255)), None)
                .ok()?;
            Some(Self {
                ctx,
                bake_ctx,
                dwrite_factory,
                private_use: registered_private_use_font(),
                solid,
                target,
                staging,
                w,
                h,
                grad_cache: HashMap::new(),
                format_cache: HashMap::new(),
                layout_cache: HashMap::new(),
                image_cache: HashMap::new(),
                image_bytes: 0,
                shadow_effect: None,
                shadow_cache: HashMap::new(),
                shadow_bytes: 0,
            })
        }

        /// 物理像素尺寸。
        pub(crate) fn size(&self) -> Size {
            Size::new(self.w as i32, self.h as i32)
        }

        /// 渲染一帧并取回像素。`render` 拿到的是与窗口后端同一个 `RenderTarget`，
        /// 故 `AppHandler::render` 可直接传进来。
        pub(crate) fn frame(
            &mut self,
            bg: Color,
            render: impl FnOnce(&mut dyn RenderTarget, Size),
        ) -> Option<Pixmap> {
            let size = self.size();
            unsafe {
                self.ctx.SetTarget(&self.target);
                // 与 try_create_inner 同样的初始状态，否则测的不是生产配置。
                self.ctx
                    .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
                drop_dead_images(&mut self.image_cache, &mut self.image_bytes);
                self.ctx.BeginDraw();
                self.ctx.Clear(Some(&d2d_color(bg)));
                {
                    let mut target = D2DTarget {
                        size,
                        ctx: &self.ctx,
                        solid: &self.solid,
                        grad_cache: &mut self.grad_cache,
                        dwrite_factory: &self.dwrite_factory,
                        private_use: self.private_use.as_ref(),
                        format_cache: &mut self.format_cache,
                        layout_cache: &mut self.layout_cache,
                        image_cache: &mut self.image_cache,
                        image_bytes: &mut self.image_bytes,
                        bake_ctx: &self.bake_ctx,
                        shadow_effect: &mut self.shadow_effect,
                        shadow_cache: &mut self.shadow_cache,
                        shadow_bytes: &mut self.shadow_bytes,
                    };
                    render(&mut target, size);
                }
                // 复位变换，避免 SetTransform 的 scale 残留到下一帧的 Clear。
                self.ctx.SetTransform(&Matrix3x2::identity());
                self.ctx.EndDraw(None, None).ok()?;
                // 解绑后再读回：target 仍被 ctx 持有时 CopyFromBitmap 的行为不保证。
                self.ctx.SetTarget(None);
                self.read_back()
            }
        }

        /// 便利入口：直接拿 `Canvas` 画。仅测试使用——生产路径（截图）走 `frame`，
        /// 它接的是 `AppHandler::render` 那个签名。
        #[cfg(test)]
        pub(crate) fn draw(
            &mut self,
            scale: f32,
            bg: Color,
            f: impl FnOnce(&mut dyn Canvas),
        ) -> Option<Pixmap> {
            self.frame(bg, |target, _| {
                // D2D 自带 DirectWrite 文字栈，engine 被忽略，传 Null 桩即可。
                let mut engine = crate::text::NullTextEngine;
                let mut canvas = target.make_canvas(&mut engine, scale);
                f(&mut *canvas);
            })
        }

        unsafe fn read_back(&self) -> Option<Pixmap> {
            self.staging.CopyFromBitmap(None, &self.target, None).ok()?;
            let mapped = self.staging.Map(D2D1_MAP_OPTIONS_READ).ok()?;
            let (w, h) = (self.w as usize, self.h as usize);
            let mut pm = Pixmap::new(self.w, self.h)?;
            {
                let dst = pm.data_mut();
                for y in 0..h {
                    let src_row = mapped.bits.add(y * mapped.pitch as usize);
                    for x in 0..w {
                        let s = src_row.add(x * 4);
                        let d = (y * w + x) * 4;
                        // D2D 是 BGRA 预乘，tiny-skia 是 RGBA 预乘：换 R/B 两通道即可。
                        dst[d] = *s.add(2);
                        dst[d + 1] = *s.add(1);
                        dst[d + 2] = *s;
                        dst[d + 3] = *s.add(3);
                    }
                }
            }
            self.staging.Unmap().ok()?;
            Some(pm)
        }
    }

    /// 建离屏用的 D2D 设备链。先硬件后 WARP，返回 (d2d_device, dwrite_factory)。
    ///
    /// 不复用 `shared_device()`：那份是窗口后端的进程状态，离屏渲染不该与它相互影响，
    /// 且它只试硬件、拿不到 WARP 回退。CI 与远程桌面上没有可用 GPU，只试硬件的话
    /// 验证会在那些环境里静默跳过，而"跳过"和"通过"在报告里长得一模一样。
    unsafe fn offscreen_device() -> Option<(ID2D1Device, IDWriteFactory)> {
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut d3d: Option<ID3D11Device> = None;
            let ok = D3D11CreateDevice(
                None,
                driver,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                None,
            )
            .is_ok();
            if !ok {
                continue;
            }
            let Some(d3d) = d3d else { continue };
            let Ok(dxgi): windows::core::Result<IDXGIDevice> = d3d.cast() else {
                continue;
            };
            let Ok(factory): windows::core::Result<ID2D1Factory1> =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
            else {
                continue;
            };
            let Ok(device) = factory.CreateDevice(&dxgi) else {
                continue;
            };
            let Ok(dwrite) = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) else {
                continue;
            };
            return Some((device, dwrite));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::offscreen::OffscreenBackend;
    use super::*;
    use crate::geometry::Rect;
    use crate::spec::Align;
    use crate::text::TextStyle;
    use tiny_skia::Pixmap;

    /// 取像素（RGBA 预乘）。
    fn px(pm: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * pm.width() + x) * 4) as usize;
        let d = pm.data();
        [d[i], d[i + 1], d[i + 2], d[i + 3]]
    }

    /// 白底上 `[y0, y1)` 行区间的非白像素数（与 text 契约测试同一判据）。
    fn ink(pm: &Pixmap, y0: u32, y1: u32) -> usize {
        let mut n = 0;
        for y in y0..y1.min(pm.height()) {
            for x in 0..pm.width() {
                let p = px(pm, x, y);
                if p[0] != 255 || p[1] != 255 || p[2] != 255 {
                    n += 1;
                }
            }
        }
        n
    }

    /// 离屏渲染跑不起来即测试失败，不静默跳过——"跳过"和"通过"在报告里长得一样，
    /// 而这条路径正是因为长期无人验证才积了一千五百行零测试的债。
    fn render(w: u32, h: u32, scale: f32, draw: impl FnOnce(&mut dyn Canvas)) -> Pixmap {
        OffscreenBackend::new(w, h)
            .expect("D2D 离屏渲染不可用：硬件与 WARP 设备都没建起来")
            .draw(scale, Color::rgb(255, 255, 255), draw)
            .expect("离屏帧读回失败")
    }

    /// 端到端最小闭环：设备创建 → 绘制 → 读回 → 通道序。
    ///
    /// 顺带钉死 BGRA→RGBA 的换序：搞反了红会读成蓝，而"有色块"这类弱断言抓不住，
    /// 必须断言具体通道。
    #[test]
    fn fills_and_reads_back_with_correct_channel_order() {
        let pm = render(60, 60, 1.0, |c| {
            c.fill_rect(10.0, 10.0, 30.0, 30.0, &Paint::fill(Color::rgb(255, 0, 0)));
        });
        assert_eq!(px(&pm, 20, 20), [255, 0, 0, 255], "矩形内应是红，不是蓝");
        assert_eq!(px(&pm, 2, 2), [255, 255, 255, 255], "矩形外应保持背景白");
    }

    /// Physical：1 图片像素 = 1 物理 px——不随 DPI 缩放（scale=1.5 下源 6×6 画 6×6
    /// 物理，而非 ×1.5），无插值，dst 比图大时留白居中；dst 比图小时与 None/Cover
    /// 同语义居中裁剪。
    #[test]
    fn draw_image_physical_is_dpi_independent_blit() {
        // 用例 1：scale=1.5，源 6×6 纯红。dst 逻辑 30×30 于 (5,5)，图 6 物理 px
        // 居中 → 逻辑宽 4、tx=5+(30-4)/2=18 逻辑 → 物理 [27,33)，内部全红、图外白。
        let img = || {
            crate::render::image::Image::from_rgba(6, 6, &[255u8, 0, 0, 255].repeat(6 * 6)).unwrap()
        };
        let pm = render(60, 60, 1.5, |c| {
            c.draw_image(
                &img(),
                Rect::new(5, 5, 30, 30),
                crate::render::image::Fit::Physical,
                0.0,
                1.0,
            );
        });
        for y in 27..33 {
            for x in 27..33 {
                assert_eq!(px(&pm, x, y), [255, 0, 0, 255], "({x},{y}) 应为纯红");
            }
        }
        assert_eq!(px(&pm, 26, 29), [255, 255, 255, 255], "图左应留白");
        assert_eq!(px(&pm, 33, 29), [255, 255, 255, 255], "图右应留白");
        // 用例 2：dst 物理 3×3（逻辑 2×2）小于源 8×8 → 居中裁剪，框内全红、框外全白。
        let img2 = || {
            crate::render::image::Image::from_rgba(8, 8, &[255u8, 0, 0, 255].repeat(8 * 8)).unwrap()
        };
        let pm2 = render(20, 20, 1.5, |c| {
            c.draw_image(
                &img2(),
                Rect::new(0, 0, 2, 2),
                crate::render::image::Fit::Physical,
                0.0,
                1.0,
            );
        });
        for y in 0..3 {
            for x in 0..3 {
                assert_eq!(px(&pm2, x, y), [255, 0, 0, 255], "({x},{y}) 应为图片色");
            }
        }
        assert_eq!(px(&pm2, 3, 3), [255, 255, 255, 255], "框外应保持白");
    }

    /// 图片缓存按**字节**封顶，而不只是条数。
    ///
    /// 没有这条时错在哪：这个缓存同时装 16×16 的文件图标与整屏的图片预览，两者差着
    /// 五个数量级。只看条数的话，64 条 4000×3000 就是 3 GB 显存，而计数器才走到 64。
    /// 用两张大图把预算撑过去，断言缓存被清空重建（条数回到 1），而不是一路涨上去。
    /// 图片释放后它的位图下一帧就离开缓存，不等积满整批清空。
    ///
    /// 没有这条时错在哪：id 永不复用，释放了的图片那一条再也不会命中，却一直占着
    /// 显存——应用每换一份文档重建一次图标，关掉的文档的图标就留在缓存里。
    #[test]
    fn released_image_leaves_cache_next_frame() {
        use crate::render::image::Image;
        let mut backend =
            OffscreenBackend::new(64, 64).expect("D2D 离屏渲染不可用：硬件与 WARP 都没建起来");
        let draw = |backend: &mut OffscreenBackend, img: &Image| {
            backend
                .draw(1.0, Color::rgb(255, 255, 255), |c| {
                    c.draw_image(
                        img,
                        Rect::new(0, 0, 8, 8),
                        crate::render::image::Fit::Fill,
                        0.0,
                        1.0,
                    );
                })
                .expect("离屏帧读回失败");
        };
        let img = || {
            let pm = Pixmap::new(32, 32).unwrap();
            Image::from_png_bytes(&pm.encode_png().unwrap()).unwrap()
        };
        let (a, b) = (img(), img());
        draw(&mut backend, &a);
        draw(&mut backend, &b);
        assert_eq!(backend.cached_images(), 2);
        drop(a);
        draw(&mut backend, &b);
        assert_eq!(backend.cached_images(), 1, "已释放图片的位图应被丢掉");
        assert_eq!(
            backend.cached_image_bytes(),
            32 * 32 * 4,
            "字节账应同步扣掉"
        );
    }

    #[test]
    fn image_cache_is_capped_by_bytes_not_only_by_count() {
        use crate::render::image::Image;
        // 每张 2048×2048 RGBA = 16 MB，预算 48 MB，放到第四张必然触发清空。
        // 走 PNG 这条公开构造：这里要验的是缓存策略，不是解码。
        let big = |seed: u8| {
            let mut pm = Pixmap::new(2048, 2048).unwrap();
            pm.fill(tiny_skia::Color::from_rgba8(seed, 0, 0, 255));
            Image::from_png_bytes(&pm.encode_png().unwrap()).unwrap()
        };
        let imgs: Vec<Image> = (1..=4).map(big).collect();
        let mut backend =
            OffscreenBackend::new(64, 64).expect("D2D 离屏渲染不可用：硬件与 WARP 都没建起来");
        let mut counts = Vec::new();
        for img in &imgs {
            backend
                .draw(1.0, Color::rgb(255, 255, 255), |c| {
                    c.draw_image(
                        img,
                        Rect::new(0, 0, 8, 8),
                        crate::render::image::Fit::Fill,
                        0.0,
                        1.0,
                    );
                })
                .expect("离屏帧读回失败");
            counts.push(backend.cached_images());
        }
        assert_eq!(
            counts.last(),
            Some(&1),
            "超出字节预算后应清空重建，实际条数变化: {counts:?}"
        );
        assert!(
            counts.iter().any(|&n| n > 1),
            "预算内该正常累积，否则这条测的就不是预算: {counts:?}"
        );
    }

    /// `cull_rect` 必须报出客户区，**不能是 `None`**。
    ///
    /// 回归：这个方法原先根本没实现，吃的是 trait 默认的 `None`。而绘制遍历把 `None`
    /// 读作"拿不到范围，那就整个画"，于是内容远高于视口的节点（文件列表 measure 报
    /// 60 万 px 高）每帧绘制全部内容——下游实测帧耗时 828 ms、内存多占 44 MB。
    /// Windows 上默认走这条后端，所以这是日常路径而非边角。
    #[test]
    fn cull_rect_reports_the_client_area_not_none() {
        // scale=1：60x60 物理 = 60x60 逻辑，各放一像素余量
        let mut seen = None;
        render(60, 60, 1.0, |c| seen = c.cull_rect());
        let cull = seen.expect("D2D 必须报出可见范围，否则调用方会整个画");
        assert!(
            cull.x <= 0 && cull.y <= 0 && cull.right() >= 60 && cull.bottom() >= 60,
            "应覆盖整个客户区: {cull:?}"
        );
        assert!(cull.h < 10_000, "范围要有界，否则等于没裁剪: {cull:?}");

        // scale=2：120x120 物理 = 60x60 逻辑。报的是**逻辑**坐标，不能混用物理值，
        // 否则高 DPI 下会把裁剪框算成两倍大，等于没裁。
        let mut seen2 = None;
        render(120, 120, 2.0, |c| seen2 = c.cull_rect());
        let cull2 = seen2.expect("高 DPI 下同样要报");
        assert!(
            cull2.right() >= 60 && cull2.right() < 80,
            "应是逻辑坐标 60 左右，不是物理的 120: {cull2:?}"
        );
    }

    /// DPI 变换：`make_canvas` 的 `SetTransform(scale)` 把逻辑坐标放大到物理像素。
    /// 漏掉会让内容缩在左上角——软硬两路同源的坑，用像素位置钉住。
    #[test]
    fn applies_dpi_scale_transform() {
        let pm = render(80, 80, 2.0, |c| {
            // 逻辑 (10,10,10,10) 在 scale=2 下应覆盖物理 (20,20)..(40,40)。
            c.fill_rect(10.0, 10.0, 10.0, 10.0, &Paint::fill(Color::rgb(0, 0, 255)));
        });
        assert_eq!(
            px(&pm, 30, 30),
            [0, 0, 255, 255],
            "物理 (30,30) 应在放大后的矩形内"
        );
        assert_eq!(
            px(&pm, 15, 15),
            [255, 255, 255, 255],
            "物理 (15,15) 应在矩形外"
        );
    }

    /// 150% 下奇数逻辑坐标的填充边落在半物理像素上：对齐后只有整行纯色与纯白，
    /// 不能有半透明的过渡行（选中底、悬停高亮"发糊"的根因）。横线同理。
    #[test]
    fn fills_and_lines_snap_to_physical_pixels_at_150_percent() {
        let blue = Paint::fill(Color::rgb(0, 0, 255));
        let pm = render(60, 90, 1.5, |c| {
            // 逻辑 y 11..21 → 物理 16.5..31.5
            c.fill_rect(3.0, 11.0, 20.0, 10.0, &blue);
            c.fill_round_rect(3.0, 25.0, 20.0, 9.0, 2.0, &blue);
            // 1 逻辑像素的横线：物理 1.5 宽，不对齐时是一实一虚两行
            c.draw_line(0.0, 37.0, 30.0, 37.0, 1.0, &blue);
            // 1 逻辑像素的边框：位置与线宽都要对齐，不然内侧多出半行
            c.stroke_round_rect(3.0, 41.0, 20.0, 15.0, 2.0, 1.0, &blue);
        });
        let x = 15;
        let mut blue_rows = 0;
        for y in 0..90 {
            let p = px(&pm, x, y);
            assert!(
                p == [0, 0, 255, 255] || p == [255, 255, 255, 255],
                "物理行 {y} 是半透明过渡色 {p:?}，边没对齐到像素"
            );
            if (62..84).contains(&y) && p == [0, 0, 255, 255] {
                blue_rows += 1;
            }
        }
        assert_eq!(
            blue_rows, 2,
            "边框上下各 1 物理像素（1 逻辑像素在 150% 下取 1）"
        );
    }

    /// 纵向定位契约的 D2D 版，与 `text::text_block_contract` 同构：
    /// 文本高于容器时顶对齐，容器顶边以上不得有墨。
    ///
    /// `draw_text` 现在走共享的 `block_offset_y`，这条测试是它在 GPU 路径上的锚。
    #[test]
    fn overflowing_text_is_top_aligned() {
        let pm = render(120, 120, 1.0, |c| {
            c.draw_text(
                "AAA\nBBB\nCCC",
                Rect::new(10, 40, 90, 16),
                Color::rgb(0, 0, 0),
                Align::Start,
                &TextStyle::new(12.0),
            );
        });
        assert!(ink(&pm, 40, 120) > 0, "正控：容器顶边以下应当有字");
        assert_eq!(ink(&pm, 0, 40), 0, "容器顶边以上不得有墨：装不下时须顶对齐");
    }

    /// 装得下时仍垂直居中（与软路径同一组断言）。
    #[test]
    fn fitting_text_stays_centered() {
        let pm = render(120, 120, 1.0, |c| {
            c.draw_text(
                "Ag",
                Rect::new(10, 20, 90, 60),
                Color::rgb(0, 0, 0),
                Align::Start,
                &TextStyle::new(12.0),
            );
        });
        assert!(ink(&pm, 20, 80) > 0, "正控：容器内应当有字");
        assert_eq!(ink(&pm, 20, 32), 0, "居中时容器上部应留白");
        assert_eq!(ink(&pm, 68, 80), 0, "居中时容器下部应留白");
    }
    /// 软路径渲染同一段绘制，用于软硬比对。
    fn render_soft(w: u32, h: u32, scale: f32, draw: impl FnOnce(&mut dyn Canvas)) -> Pixmap {
        let mut pm = Pixmap::new(w, h).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        let mut eng = crate::text::DWriteEngine::new();
        let mut t = crate::render::PixmapTarget { pixmap: &mut pm };
        {
            let mut c = t.make_canvas(&mut eng, scale);
            draw(&mut *c);
        }
        pm
    }

    /// 白底上离白最远的像素（峰值墨度，0=纯白、765=纯黑）。
    ///
    /// 取峰值而非平均：抗锯齿边缘像素占比高且随光栅化方式浮动，平均值会把"字画得对不对"
    /// 和"边缘怎么过渡"混在一起；峰值反映的是字心的实际浓度，正是 alpha 是否被多乘一次
    /// 的直接体现。
    fn peak_ink(pm: &Pixmap) -> u32 {
        let d = pm.data();
        let mut peak = 0i32;
        for i in (0..d.len()).step_by(4) {
            peak = peak.max(765 - (d[i] as i32 + d[i + 1] as i32 + d[i + 2] as i32));
        }
        peak.max(0) as u32
    }

    fn text_at(c: &mut dyn Canvas, color: Color) {
        c.draw_text(
            "Hamburg",
            Rect::new(4, 4, 150, 26),
            color,
            Align::Start,
            &TextStyle::new(18.0),
        );
    }

    /// `opacity` 子树内的文字必须画出来。
    ///
    /// ClearType 需要字形背后的真实底色做子像素混合，而 `PushLayer` 开的是透明离屏层；
    /// D2D 对此的应对不是降级而是**整段文字不画**，且 EndDraw 不报错。修复前这里是 0。
    #[test]
    fn text_inside_opacity_layer_is_rendered() {
        let pm = render(160, 60, 1.0, |c| {
            c.push_layer(0.5);
            text_at(c, Color::rgb(0, 0, 0));
            c.pop_layer();
        });
        assert!(
            peak_ink(&pm) > 0,
            "opacity 子树内的文字在 GPU 路径上整段消失了（层内须切 GRAYSCALE）"
        );
    }

    /// 半透明文字的浓度不得被多乘一次 alpha。
    ///
    /// 「50% 层 × 不透明字」与「50% alpha 的字」在数学上等价，软路径两者峰值墨度相同。
    /// 修复前 GPU 的后者只有前者的一半（192 : 384）——brush alpha 与层 opacity 各乘了
    /// 一次。toast 淡入淡出走的正是后一条路（`scale_alpha` 把 alpha 乘进文字颜色）。
    #[test]
    fn translucent_text_alpha_is_applied_once() {
        let via_layer = render(160, 60, 1.0, |c| {
            c.push_layer(0.5);
            text_at(c, Color::rgb(0, 0, 0));
            c.pop_layer();
        });
        let via_color = render(160, 60, 1.0, |c| text_at(c, Color::rgba(0, 0, 0, 128)));
        let (a, b) = (peak_ink(&via_layer), peak_ink(&via_color));
        let diff = a.abs_diff(b);
        assert!(
            diff * 10 <= a.max(b),
            "两条等价路径的峰值墨度应基本一致，实测 层={a} 颜色={b}（差 {diff}）——             相差近半即 alpha 被 brush 与 layer 各乘了一次"
        );
    }

    /// 软硬两路的半透明文字浓度应当对得上（各自的抗锯齿方式可以不同）。
    #[test]
    fn translucent_text_matches_software_path() {
        let gpu = peak_ink(&render(160, 60, 1.0, |c| {
            text_at(c, Color::rgba(0, 0, 0, 128))
        }));
        let soft = peak_ink(&render_soft(160, 60, 1.0, |c| {
            text_at(c, Color::rgba(0, 0, 0, 128))
        }));
        let diff = gpu.abs_diff(soft);
        assert!(
            diff * 5 <= gpu.max(soft),
            "GPU 与软路径的半透明文字浓度差过大：gpu={gpu} soft={soft}（差 {diff}）"
        );
    }

    /// 层套层：半透明文字画在 `opacity` 子树内部时，外层文字不得受牵连而消失。
    ///
    /// 这是"手工切换抗锯齿模式"的失效场景——内层写死恢复 ClearType，会把外层仍需的
    /// GRAYSCALE 打回去，此后该层内的文字全部静默丢失。
    #[test]
    fn nested_layer_does_not_break_outer_text() {
        let pm = render(160, 60, 1.0, |c| {
            c.push_layer(0.8);
            // 先画一段半透明文字（内部会自建一层），再画不透明文字。
            c.draw_text(
                "Ag",
                Rect::new(4, 4, 60, 26),
                Color::rgba(0, 0, 0, 128),
                Align::Start,
                &TextStyle::new(18.0),
            );
            c.draw_text(
                "Zw",
                Rect::new(70, 4, 80, 26),
                Color::rgb(0, 0, 0),
                Align::Start,
                &TextStyle::new(18.0),
            );
            c.pop_layer();
        });
        // 右半区（第二段文字）必须有墨。
        let mut right_ink = 0;
        let d = pm.data();
        for y in 0..60u32 {
            for x in 70..150u32 {
                let i = ((y * 160 + x) * 4) as usize;
                if d[i] != 255 || d[i + 1] != 255 || d[i + 2] != 255 {
                    right_ink += 1;
                }
            }
        }
        assert!(
            right_ink > 0,
            "内层半透明文字之后，同一 opacity 层内的后续文字消失了"
        );
    }
    /// 彩色 emoji 的半透明仍然生效——这是 `7ba1f15` 那次修复的目标场景，不能被回归。
    ///
    /// `ENABLE_COLOR_FONT` 路径下字形自带颜色、**绕过 brush**，所以当年 brush 设透明对
    /// 它无效，alpha 才改由合成层承载。本次把 brush 的 alpha 一并去掉（改为层单独承载）
    /// 之后，彩色字形这条路的行为必须原样保留：半透明时确实更淡，而不是失效成全不透明。
    #[test]
    fn color_emoji_alpha_still_applies() {
        let draw = |alpha: u8| {
            render(80, 60, 1.0, move |c| {
                c.draw_text(
                    "\u{1F60A}",
                    Rect::new(4, 4, 70, 40),
                    Color::rgba(0, 0, 0, alpha),
                    Align::Start,
                    &TextStyle::new(24.0),
                )
            })
        };
        // 墨量（离白距离之和）比峰值更适合彩色字形：emoji 的峰值可能落在某个饱和色上，
        // 随 alpha 变化不线性，而总墨量随 alpha 单调。
        let ink_sum = |pm: &Pixmap| -> u64 {
            let d = pm.data();
            let mut n = 0u64;
            for i in (0..d.len()).step_by(4) {
                n += (765 - (d[i] as i32 + d[i + 1] as i32 + d[i + 2] as i32)).max(0) as u64;
            }
            n
        };
        let opaque = ink_sum(&draw(255));
        let half = ink_sum(&draw(128));
        assert!(
            opaque > 0,
            "正控：不透明 emoji 应当画出来（字体缺失则本测试无意义）"
        );
        assert!(
            half * 4 < opaque * 3,
            "半透明 emoji 应明显淡于不透明：不透明={opaque} 半透明={half}——两者接近即 alpha 对彩色字形失效（7ba1f15 修的正是这个）"
        );
    }

    // ---- 软硬一致性 ----
    //
    // GPU 与软光栅是两套独立实现（D2D vs tiny-skia，D2D1Shadow vs 自写 box-blur），
    // 逐像素相同既不可能也不必要。判据按图元的性质分档：**纯色填充与裁剪必须一模一样**
    // （没有任何抗锯齿参与，差一个像素就是几何算错了）；渐变只容许舍入级偏差；几何图元
    // 允许边缘抗锯齿差异，但数量必须小；阴影两种模糊算法不同，只约束幅度。

    /// 软硬两路画同一组图元，返回 (差异像素数, 最大通道差)。
    fn parity(w: u32, h: u32, draw: impl Fn(&mut dyn Canvas)) -> (usize, u32) {
        let g = render(w, h, 1.0, |c| draw(c));
        let s = render_soft(w, h, 1.0, |c| draw(c));
        let (gd, sd) = (g.data(), s.data());
        let (mut n, mut maxd) = (0usize, 0u32);
        for i in (0..gd.len()).step_by(4) {
            let d = (0..3)
                .map(|k| (gd[i + k] as i32 - sd[i + k] as i32).unsigned_abs())
                .max()
                .unwrap_or(0);
            if d > 0 {
                n += 1;
                maxd = maxd.max(d);
            }
        }
        (n, maxd)
    }

    /// 纯色填充与矩形裁剪：两路必须**逐像素相同**。
    ///
    /// 这两者不含任何抗锯齿（边界都落在整数像素上），差异只可能来自几何算错或
    /// 色彩通道处理不同，没有"实现不同所以略有出入"的余地。它们是整套比对的地基：
    /// 若这里就对不上，后面几档的阈值都失去意义。
    #[test]
    fn fill_and_clip_are_pixel_identical() {
        let red = Color::rgb(200, 60, 60);
        let (n, _) = parity(120, 90, move |c| {
            c.fill_rect(10.0, 10.0, 60.0, 40.0, &Paint::fill(red))
        });
        assert_eq!(n, 0, "纯色填充必须软硬逐像素一致");

        let (n, _) = parity(120, 90, move |c| {
            c.save();
            c.clip_rect(Rect::new(20, 20, 40, 30));
            c.fill_rect(0.0, 0.0, 120.0, 90.0, &Paint::fill(red));
            c.restore();
        });
        assert_eq!(n, 0, "矩形裁剪必须软硬逐像素一致");
    }

    /// 裁剪区不受 `PixelSnap` 管：`with_pixel_snap(Off)` 作用域里，150% 下奇数逻辑坐标的
    /// 裁剪（边落在 `n.5` 物理像素）仍与软后端逐像素一致。曾经 D2D 的裁剪经
    /// `align_to_device` 取整，作用域一关就落到半像素上，ALIASED 按像素中心判定差出一列。
    #[test]
    fn clip_ignores_pixel_snap_scope() {
        use crate::render::{with_pixel_snap, PixelSnap};
        let red = Color::rgb(200, 60, 60);
        // 默认档也跑一遍：两档结果都必须与软后端一致
        for mode in [PixelSnap::Off, PixelSnap::Edges] {
            let draw = move |c: &mut dyn Canvas| {
                with_pixel_snap(mode, || {
                    c.save();
                    c.clip_rect(Rect::new(21, 21, 41, 31));
                    c.fill_rect(0.0, 0.0, 120.0, 90.0, &Paint::fill(red));
                    c.restore();
                })
            };
            let g = render(180, 135, 1.5, draw);
            let s = render_soft(180, 135, 1.5, draw);
            let diff = (0..g.height())
                .flat_map(|y| (0..g.width()).map(move |x| (x, y)))
                .filter(|&(x, y)| px(&g, x, y)[..3] != px(&s, x, y)[..3])
                .count();
            assert_eq!(diff, 0, "{mode:?} 下裁剪区与软后端差 {diff} 个像素");
        }
    }

    /// 渐变：只容许舍入级偏差（≤2/255）。
    ///
    /// **斜轴那一档是本测试的重点**。线性画刷原先一律在单位空间 [0,1]² 构造、再用
    /// `SetTransform(diag(w,h))` 映射到矩形，而非等比缩放不保持垂直关系：轴 `(1,1)`
    /// 的等色线被缩放成 `(-w,h)`，正确的却是 `(-h,w)`。100×70 的矩形上，GPU 的轴角
    /// 因此是 45° 而非 35°，右上/左下两角都取到 t=0.5（软路径为 0.671/0.329），
    /// 最大通道差 43。修复后降到 1。
    #[test]
    fn gradients_match_software_within_rounding() {
        use crate::render::Gradient;
        let stops = || vec![(0.0, Color::rgb(255, 0, 0)), (1.0, Color::rgb(0, 0, 255))];

        for (name, s, e) in [
            ("水平", (0.0, 0.0), (1.0, 0.0)),
            ("垂直", (0.0, 0.0), (0.0, 1.0)),
            ("斜轴", (0.0, 0.0), (1.0, 1.0)),
        ] {
            // 刻意用非正方形矩形：w==h 时斜轴的缺陷不显形。
            let (_, maxd) = parity(100, 70, move |c| {
                let g = Gradient::linear(s, e, stops());
                c.fill_rect(0.0, 0.0, 100.0, 70.0, &Paint::gradient(g))
            });
            assert!(
                maxd <= 2,
                "{name}线性渐变软硬最大通道差 {maxd} 超出舍入容差——轴向或插值不一致"
            );
        }

        let (_, maxd) = parity(100, 70, |c| {
            let g = Gradient::radial(
                (0.5, 0.5),
                0.8,
                vec![(0.0, Color::rgb(255, 255, 0)), (1.0, Color::rgb(0, 128, 0))],
            );
            c.fill_rect(0.0, 0.0, 100.0, 70.0, &Paint::gradient(g))
        });
        assert!(maxd <= 2, "径向渐变软硬最大通道差 {maxd} 超出舍入容差");
    }

    /// 几何图元：差异只出现在抗锯齿边缘，数量必须小。
    ///
    /// 不比幅度而比**数量**：边缘像素的覆盖率算法两边本就不同（单像素可差 20+），
    /// 但只要差异被限制在轮廓的一圈上、不蔓延到内部，形状就是对的。阈值 3% 相对
    /// 实测的 0.4%~1.7% 留了一倍余量，真正的几何错位（错位一格就是整条边）会远超它。
    #[test]
    fn geometry_primitives_differ_only_at_edges() {
        const W: u32 = 120;
        const H: u32 = 90;
        let red = Color::rgb(200, 60, 60);
        let budget = (W * H) as usize * 3 / 100;
        type Case = (&'static str, fn(&mut dyn Canvas, Color));
        let cases: [Case; 4] = [
            ("圆角矩形", |c, p| {
                c.fill_round_rect(10.0, 10.0, 60.0, 40.0, 8.0, &Paint::fill(p))
            }),
            ("圆角描边", |c, p| {
                c.stroke_round_rect(10.0, 10.0, 60.0, 40.0, 8.0, 2.0, &Paint::fill(p))
            }),
            ("直线", |c, p| {
                c.draw_line(10.0, 10.0, 100.0, 70.0, 3.0, &Paint::fill(p))
            }),
            ("实心圆", |c, p| {
                c.fill_circle(60.0, 45.0, 30.0, &Paint::fill(p))
            }),
        ];
        for (name, f) in cases {
            let (n, _) = parity(W, H, move |c| f(c, red));
            assert!(
                n <= budget,
                "{name}软硬差异 {n} 像素超过预算 {budget}（占比 3%）——差异应只在抗锯齿边缘"
            );
        }
    }

    /// 投影：两种模糊算法（D2D1Shadow vs 自写 box-blur）衰减曲线不同，只约束幅度。
    ///
    /// 差异必然覆盖整片模糊区（实测约 59% 像素），比数量没有意义；但每个像素的偏差
    /// 必须小到看不出来。阈值 16/255 约为 6%，相对实测的 7 留了一倍余量，而"阴影浓度
    /// 差一档"或"少了一圈"这类真问题会远超它。
    #[test]
    fn shadow_matches_software_in_intensity() {
        let (_, maxd) = parity(120, 90, |c| {
            c.draw_shadow(20.0, 20.0, 60.0, 40.0, 8.0, 10.0, Color::rgba(0, 0, 0, 120))
        });
        assert!(
            maxd <= 16,
            "投影软硬最大通道差 {maxd} 过大，衰减曲线已肉眼可辨"
        );
    }

    /// 9-slice 的一维切分：两端 1:1、中间拉伸，且源的三段恰好铺满代理图那条边。
    ///
    /// 最后一段的源终点必须正好落在 `2 * edge + SHADOW_CORE` 上——多一像素就采到
    /// 图外（D2D 会 clamp，表现为边缘一条重影），少一像素就把角块削掉一列。
    #[test]
    fn shadow_slices_map_edges_one_to_one_and_stretch_the_middle() {
        let edge = 44;
        let seg = shadow_slices(edge, 260);
        assert_eq!(seg[0], (0, 44, 0, 44), "左段须原样搬");
        assert_eq!(
            seg[1],
            (45, 1, 44, 260 - 88),
            "中段取正中 1px，拉伸到目标所缺"
        );
        assert_eq!(seg[2], (47, 44, 216, 44), "右段须原样搬到目标右端");
        assert_eq!(
            seg[2].0 + seg[2].1,
            2 * edge + SHADOW_CORE,
            "源三段的终点须正好是代理图边长"
        );
    }

    /// 代理图与元素尺寸无关：同参数、不同宽度的两次投影，角落必须逐像素相同。
    ///
    /// 这是 9-slice 最容易坏的地方——角块一旦跟着目标一起拉伸，圆角就会随元素变宽而
    /// 变扁，而整体观感仍"像个阴影"，肉眼扫一眼看不出来。
    #[test]
    fn shadow_corners_do_not_change_with_element_width() {
        let shot = |w: f32| {
            render(300, 160, 1.0, move |c| {
                c.draw_shadow(40.0, 40.0, w, 60.0, 8.0, 6.0, Color::rgba(0, 0, 0, 120))
            })
        };
        let (narrow, wide) = (shot(80.0), shot(200.0));
        for y in 20..70 {
            for x in 20..70 {
                assert_eq!(
                    px(&narrow, x, y),
                    px(&wide, x, y),
                    "左上角 ({x},{y}) 随元素宽度变了：角块被拉伸了"
                );
            }
        }
    }

    /// 拉伸段内不得有接缝：中段是同一像素铺开的，一条水平线上必须恒定。
    ///
    /// 接缝的成因是中段源取到了圆角渗透区，或块与块的目标边界算错半个像素；
    /// 两者都表现为均匀带上突然深一道或浅一道。
    #[test]
    fn stretched_middle_has_no_seam() {
        let pm = render(300, 160, 1.0, |c| {
            c.draw_shadow(40.0, 40.0, 200.0, 60.0, 8.0, 6.0, Color::rgba(0, 0, 0, 120))
        });
        // 阴影矩形上方的模糊带里取一行（margin=18，故 22..40 是上边模糊带）。
        let y = 37;
        let baseline = px(&pm, 140, y);
        assert_ne!(baseline, [255, 255, 255, 255], "正控：该行应落在模糊带内");
        for x in 100..180 {
            assert_eq!(px(&pm, x, y), baseline, "中段 x={x} 与基准不同：出现接缝");
        }
    }

    /// D2D 画布上量一段文字的宽（逻辑像素）。
    fn d2d_width(ts: &TextStyle) -> i32 {
        let mut w = 0;
        render(8, 8, 1.0, |c| {
            w = c.measure_text("Hamburgefonstiv 0123456789", ts).w
        });
        w
    }

    /// 带字重后缀的 GDI 名（「Segoe UI Semibold」，形态同「思源宋体 SemiBold」）在 GPU 后端
    /// 必须解析成「Segoe UI」+ 自带字重，与软后端同源。
    ///
    /// 修复前 D2D 把名字原样交给 DirectWrite，后者不认、静默落回默认字体的常规字重——
    /// 软后端正常、开 GPU 就失效。第二条断言正是那时的结果。
    #[test]
    fn gdi_face_name_resolves_like_the_soft_backend() {
        let f: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap() };
        let mut named = TextStyle::new(20.0);
        named.family = Some("Segoe UI Semibold");
        let want = font_choice(&f, &named);
        assert_eq!(
            want.family, "Segoe UI",
            "前提：该名字应解析回 DirectWrite 家族名"
        );
        let mut explicit = TextStyle::new(20.0).with_weight(want.weight);
        explicit.family = Some("Segoe UI");
        let mut regular = TextStyle::new(20.0);
        regular.family = Some("Segoe UI");
        assert_ne!(
            d2d_width(&explicit),
            d2d_width(&regular),
            "前提：字重须影响字宽，否则下面的断言分不出对错"
        );
        assert_eq!(
            d2d_width(&named),
            d2d_width(&explicit),
            "GDI 名应画成解析出的家族 + 自带字重"
        );
    }

    /// 斜体在 GPU 后端要真画成斜体。修复前 D2D 一律传 `DWRITE_FONT_STYLE_NORMAL`，
    /// 两张图逐像素相同。
    #[test]
    fn italic_is_drawn_italic() {
        let draw = |italic: bool| {
            render(160, 40, 1.0, |c| {
                c.draw_text(
                    "Hamburg",
                    Rect::new(4, 4, 150, 30),
                    Color::rgb(0, 0, 0),
                    Align::Start,
                    &TextStyle::new(20.0).with_italic(italic),
                )
            })
        };
        // 用 assert! 而非 assert_ne!：失败时后者会把两张整图的像素全打出来。
        // 注意每次 render 都是新后端、缓存全空，所以这条守不住「缓存键漏斜体」，见下一条。
        assert!(
            draw(false).data() != draw(true).data(),
            "斜体与正体应画出不同的字形"
        );
    }

    /// 同一个后端里先画正体、再画斜体，斜体那次不能命中正体的缓存。
    ///
    /// 上一条测试两次 `render` 各开一个后端、缓存都是空的，`FormatKey`/`LayoutKey` 漏了
    /// 斜体它也照样通过——先进缓存的那套被后者复用、谁先画就是谁的毛病只有共用缓存才显形。
    #[test]
    fn italic_does_not_reuse_the_upright_cache_entry() {
        let line = |c: &mut dyn Canvas, italic: bool, y: i32| {
            c.draw_text(
                "Hamburg",
                Rect::new(4, y, 150, 30),
                Color::rgb(0, 0, 0),
                Align::Start,
                &TextStyle::new(20.0).with_italic(italic),
            )
        };
        let both = render(160, 80, 1.0, |c| {
            line(c, false, 4);
            line(c, true, 44);
        });
        let alone = render(160, 80, 1.0, |c| line(c, true, 44));
        let rows = |pm: &Pixmap| pm.data()[(44 * 160 * 4) as usize..].to_vec();
        assert!(
            rows(&both) == rows(&alone),
            "同一后端里后画的斜体应与单独画的斜体逐像素相同，而非沿用正体的缓存"
        );
    }

    /// 注册了私用区回退字体后，D2D 画图标要与软引擎同源：宽度与软引擎量的一致。
    ///
    /// 修复前 D2D 不切回退字体，图标落回主字体的方框——布局却是软引擎按图标宽度排的，
    /// 两边对不上。第一条前提断言保证「切没切字体」在宽度上分得出来。
    #[test]
    fn private_use_glyphs_match_the_soft_engine() {
        use crate::text::TextEngine;
        // Segoe MDL2 Assets：Win10 起系统自带的图标字体，字形全在 BMP 私用区。
        const ICON_FONT: &str = r"C:\Windows\Fonts\segmdl2.ttf";
        // 主字体对私用区多半没有字形（画方框）；拿一串图标放大宽度差。
        const ICONS: &str = "\u{E700}\u{E721}\u{E713}\u{E8BB}";
        assert!(
            std::path::Path::new(ICON_FONT).exists(),
            "测试前提：{ICON_FONT} 应随 Win10/11 自带"
        );
        let ts = TextStyle::new(20.0);
        let d2d = || {
            let mut w = 0;
            // 同一后端量两次、取第二次：第二次命中 layout 缓存，守住「命中路径也带着图标字体」。
            render(8, 8, 1.0, |c| {
                c.measure_text(ICONS, &ts);
                w = c.measure_text(ICONS, &ts).w;
            });
            w
        };
        let before = d2d();
        crate::text::register_private_use_font(ICON_FONT, "Segoe MDL2 Assets")
            .expect("注册系统图标字体");
        let after = d2d();
        let mut soft = crate::text::DWriteEngine::new();
        soft.set_scale(1.0);
        let soft_w = soft.measure(ICONS, &ts, None).w;
        assert_ne!(
            soft_w, before,
            "前提：切到图标字体须改变宽度，否则分不出对错"
        );
        assert!(
            (after - soft_w).abs() <= 1,
            "D2D 应与软引擎同样切到图标字体：D2D {after}，软引擎 {soft_w}"
        );
    }

    // ---- 圆角裁剪（clip_round_rect）：与软 / wgpu 后端同一组判据 ----

    fn white(p: [u8; 4]) -> bool {
        p[0] > 240 && p[1] > 240 && p[2] > 240
    }
    fn red(p: [u8; 4]) -> bool {
        p[0] > 200 && p[1] < 60 && p[2] < 60
    }

    #[test]
    fn round_clip_cuts_corners_and_keeps_edges() {
        let pm = render(60, 60, 1.0, |c| {
            c.save();
            c.clip_round_rect(
                Rect::new(10, 10, 40, 40),
                crate::geometry::Corners::all(12.0),
            );
            c.fill_rect(0.0, 0.0, 60.0, 60.0, &Paint::fill(Color::rgb(255, 0, 0)));
            c.restore();
        });
        for (x, y) in [(11, 11), (48, 11), (48, 48), (11, 48)] {
            assert!(
                white(px(&pm, x, y)),
                "({x},{y}) 在圆角外应留白，实得 {:?}",
                px(&pm, x, y)
            );
        }
        for (x, y) in [(10, 30), (30, 10), (49, 30), (30, 30)] {
            assert!(
                red(px(&pm, x, y)),
                "({x},{y}) 应为红，实得 {:?}",
                px(&pm, x, y)
            );
        }
        assert!(white(px(&pm, 5, 30)), "外框外应裁掉");
    }

    /// 嵌套轴对齐裁剪（滚动视口）保住外层圆角；两种裁剪交错弹出不乱栈。
    #[test]
    fn nested_clip_rect_keeps_outer_round_corners() {
        let pm = render(60, 60, 1.0, |c| {
            c.save();
            c.clip_round_rect(
                Rect::new(10, 10, 40, 40),
                crate::geometry::Corners::all(12.0),
            );
            c.save();
            c.clip_rect(Rect::new(0, 30, 60, 30));
            c.fill_rect(0.0, 0.0, 60.0, 60.0, &Paint::fill(Color::rgb(255, 0, 0)));
            c.restore();
            c.restore();
            // 栈已回空：这一笔不受任何裁剪。
            c.fill_rect(0.0, 0.0, 4.0, 4.0, &Paint::fill(Color::rgb(255, 0, 0)));
        });
        assert!(
            white(px(&pm, 11, 48)) && white(px(&pm, 48, 48)),
            "嵌套矩形裁剪丢了外层圆角"
        );
        assert!(white(px(&pm, 30, 20)), "嵌套矩形裁剪之外应留白");
        assert!(red(px(&pm, 30, 45)), "交集内应落笔");
        assert!(red(px(&pm, 1, 1)), "restore 后应回到无裁剪");
    }

    /// 圆角裁剪是一个 PushLayer：层内 ClearType 文字若无底色可依，D2D 会整段不画
    /// （见 `sync_text_aa`）。INITIALIZE_FROM_BACKGROUND 保证圆角卡片里的字照常出现。
    #[test]
    fn text_inside_round_clip_still_draws() {
        let draw_text = |c: &mut dyn Canvas| {
            c.draw_text(
                "Hello 圆角",
                Rect::new(14, 20, 100, 24),
                Color::rgb(0, 0, 0),
                Align::Start,
                &TextStyle::new(14.0),
            );
        };
        let plain = render(140, 60, 1.0, draw_text);
        let clipped = render(140, 60, 1.0, |c| {
            c.save();
            c.clip_round_rect(
                Rect::new(4, 4, 132, 52),
                crate::geometry::Corners::all(10.0),
            );
            draw_text(c);
            c.restore();
        });
        let (a, b) = (ink(&plain, 0, 60), ink(&clipped, 0, 60));
        assert!(a > 50, "前提：无裁剪时应画出文字，墨量 {a}");
        assert!(
            b * 10 >= a * 9,
            "圆角裁剪内文字墨量骤降：无裁剪 {a}、裁剪内 {b}"
        );
    }
}
