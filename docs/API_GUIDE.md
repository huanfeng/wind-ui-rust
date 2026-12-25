# windui — 第三方开发指南

> 面向使用本库构建应用的开发者。讲清 **API 风格、设计思路、命名规范、扩展方式与约定**。
> 架构内幕（内存模型、三阶段布局原理）见 [DESIGN.md](./DESIGN.md)。

---

## 1. 设计哲学

windui 是一个**轻量、命令式、retained-mode** 的跨平台桌面 GUI 库（Windows、macOS 与 Linux/X11 均已支持）。五条核心原则，决定了所有 API 的样子：

1. **命令式 Builder，零解析**。UI 用纯 Rust 链式调用构建，无 DSL、无宏、无运行时解析。类型即文档，编译期即校验。
2. **共享可变状态用 `Signal<T>`**。控件不持有"模型"，而是绑定到一个 `Copy` 的状态句柄。你 `set` 信号、框架自动请求重绘，UI 下一帧反映。这是贯穿全库的统一心智模型（见 §3.2）。
3. **retained + 空闲零 CPU**。控件树常驻，无事件/无脏区时不重绘、不唤醒。动画按需驱动（见 §8）。
4. **样式两层**：控件不硬编码颜色/间距，全部走 `Theme`（全局调色板 + 每控件覆盖层），可映射 TOML。单点视觉调整走内联 `Style` 修饰符。主题可在运行期热切换（见 §7.3）。
5. **平台差异收口在平台层**。控件与核心层平台无关，Windows、macOS 与 Linux 共用同一份 UI 代码（见 DESIGN.md 跨平台缝合）；少数尚未拉齐的能力见 §11。

---

## 2. 三分钟上手

```rust
use windui::prelude::*;

fn main() {
    // 1) 状态：signal() 造一个 Copy 句柄，控件与回调都直接绑它
    let count = signal(0i64);
    let text = signal(String::from("计数：0"));

    // 2) UI：命令式 Builder 组装控件树
    let ui = Element::col()
        .fill()
        .padding(24)
        .spacing(12)
        .bg(Color::hex(0xF5F6FA))
        .child(Element::label("计数器").font_size(20.0))
        .child(Element::label_signal(text).font_size(14.0))   // 绑信号的动态标签
        .child(Element::button("点我 +1").on_click(move |_| {
            count.update(|v| *v += 1);                    // 写入自动请求重绘
            text.set(format!("计数：{}", count.get()));
        }));

    // 3) 窗口：配置并运行
    App::new("Demo", 360, 240)
        .bg(Color::hex(0xF5F6FA))
        .content(ui)
        .run();
}
```

注意闭包里**没有** `let c = count.clone();` 这类前戏——`Signal<T>` 是 `Copy` 的，`move` 闭包
直接按值捕获，同一个信号可被任意多个闭包捕获且都指向同一份存储。

`use windui::prelude::*;` 引入最常用的 `App / Element / signal / Signal / Color / Insets /
Point / Rect / Size / Align / Axis / Dimension / Role / Style / Theme / Intent / Sender`。

### 2.1 两段式 App（需要运行期句柄时）

`App` 的多数方法是消费型 builder（`mut self -> Self`），可以一路链下去。但两个方法是
`&mut self`——[`channel`](#85-跨线程更新)（跨线程消息通道）与
[`theme_handle`](#73-运行期换主题)（运行期主题句柄）——它们要在链式消费**之前**取出，
所以写成两段式：

```rust
use windui::prelude::*;

fn main() {
    let progress = signal(0.0f32);

    // 第一段：可变绑定，取运行期句柄
    let mut app = App::new("下载", 360, 180);
    let theme = app.theme_handle();                       // &mut self
    let tx = app.channel::<f32>(move |_ctx, p| progress.set(p)); // &mut self

    std::thread::spawn(move || {
        let _ = tx.send(0.5);
    });

    let ui = Element::col()
        .fill()
        .padding(20)
        .spacing(12)
        .child(Element::progress(progress).width_match())
        .child(Element::button("暗色").on_click(move |_| theme.set(Theme::dark())));

    // 第二段：消费型链式收尾，content/run 必须在最后
    app.content(ui).run();
}
```

顺序约束只有一条：**`channel` / `theme_handle` 必须在 `content` / `run` 之前**——后两者
消费 `App`，之后就没有 `&mut self` 可借了。

---

## 3. 核心心智模型

### 3.1 一切都是 `Element`

`Element` 是构建期的**控件描述符**（builder）。它有三类方法，链式串起来：

| 类别 | 作用 | 例子 |
|------|------|------|
| **构造器**（关联函数） | 创建一个 Element | `Element::col()`、`Element::button("OK")` |
| **布局修饰符**（`self -> Self`） | 配置尺寸/排布 | `.width(120)`、`.fill()`、`.spacing(8)` |
| **样式修饰符**（`self -> Self`） | 配置视觉 | `.bg(c)`、`.corner(8.0)`、`.fg(c)` |

容器用 `.child()` / `.children()` 嵌套子节点。最终把根 `Element` 交给 `App::content()`，由框架 `build` 成内部节点树。

### 3.2 状态绑定：`Signal<T>` 模型

控件**不存数据**，只持有一个指向外部状态的句柄。改状态 → UI 反映。

```rust
use windui::prelude::*;

let dark = signal(false);              // 自由函数 signal(初值) 创建，从 prelude 引入
Element::switch(dark);                 // 控件读写它——直接传，不用 clone
Element::label("仅暗色时显示").visible_when(move || dark.get());
```

`Signal<T>` 有三个性质，用之前先记住：

1. **它是 `Copy` 的**。句柄本身只是运行时 arena 里的一个下标，按值传进控件、按值被
   `move` 闭包捕获都不消耗原变量。这是相对旧 `Rc<Cell<T>>` 模型最大的人体工学改进——
   再也不用在每个闭包前写 `let d = dark.clone();`。
2. **写入自动触发重绘**。`set` / `update` 内部会请求重绘，**不需要**手写
   `ctx.mark_dirty()`（自定义 `Widget` 里改自有非信号状态时才需要，见 §9）。
3. **只能在 UI 线程用**。存储是线程局部的，`Signal<T>` 刻意实现为 `!Send`——句柄搬进
   别的线程是**编译错误**而非运行期静默丢值。后台线程更新状态见 §8.5。

常用 API 只有五个方法：

```rust
let n = signal(0i64);
n.set(3);                     // 写入（丢弃旧值）
n.update(|v| *v += 1);        // 原地改（省一次 clone；T 不必是 Clone）
let v: i64 = n.get();         // 读（克隆一份，要求 T: Clone）
let cur = n.with(|v| *v);     // 借用读（免 clone，T 不必是 Clone）
let ver: u64 = n.version();   // 写入版本号，每次 set/update 自增（变更检测用）
```

各控件对应的状态类型：

| 控件 | 状态类型 | 含义 |
|------|----------|------|
| `checkbox` / `switch` / `collapsible` / `dialog` / `dialog_panel` | `Signal<bool>` | 开关 / 显隐 |
| `radio` / `dropdown` / `segmented` / `list` / `list_pill` / `tabs` / `tabs_pill` | `Signal<usize>` | 选中索引 |
| `accordion` | `Signal<Option<usize>>` | 选中面板，`None` = 全收起 |
| `slider` / `progress` | `Signal<f32>` | 0.0–1.0 |
| `stepper` / `number_input` | `Signal<f64>` | 数值 |
| `color_picker` | `Signal<Color>` | 颜色（含 alpha） |
| `text_input` / `combo_box` / `label_signal` / `rich_signal` | `Signal<String>`（`rich_signal` 为 `Signal<RichDoc>`） | 文本 |
| `label` / `button` / `link` / `badge` / `checkbox` / `radio` / `nav_row` / `icon_button` 的**文案参数** | `Signal<String>`（可选，也可给 `&str`） | 跟随状态变化的文案，见 §5「动态文案」 |
| `list_signal` / `host_signal` / `reorder_list_signal` | `Signal<Vec<T>>` | 动态数据源（见 §6.5） |
| `dropdown_signal` / `combo_box(..).options_signal` | `Signal<Vec<String>>` | 动态选项 |
| `table_editable` | `Vec<Vec<Signal<String>>>` | 每格一个信号 |
| `table_selectable` | `Vec<Signal<bool>>` | 每行一个选中信号 |
| `table_selectable_server` | `Signal<Vec<bool>>` | 当前页每行一个勾选位（按页内显示下标） |
| `table_sortable` / `_server` | `Signal<Option<SortKey>>` | 排序列 + 方向（`SortKey { column, order }`） |
| `visible_signal` / `enabled_signal` | `Signal<bool>` | 显隐 / 启用态（启用沿父链继承） |
| `visible_when` / `enabled_when` | 闭包 `Fn() -> bool` | 派生显隐 / 启用 |
| `visible` / `enabled` / `disabled` | `bool` | 静态显隐 / 启用 |

**惯用法**：状态在 `main`（或你的 App 结构）里创建，直接按值传进控件和回调。需要"一处改、
多处联动"时，把同一个信号传给多个控件即可——它们读的是同一份存储。

#### 信号的生命周期：谁拥有它、什么时候回收

**绝大多数情况你不需要想这件事**：在 `main` 里建的信号是应用状态，活到进程退出就是对的，
框架不会去回收它们。下面这一小节只关系到一种情形——**在会被反复重建的子树里创建信号**。

信号的存储是一个线程局部 arena。所有权模型是两级的：

- **默认无主**：任何作用域之外调用 `signal()` 创建的信号**永不回收**。应用状态走这条。
- **归属作用域**：在 `SignalScope::collect(..)` 内创建的信号归该作用域所有，作用域回收
  时整批释放，槽位可被后续 `signal()` 复用。

本库有几处会按数据变化重建子树的宿主：`list_signal`（每行一个作用域，删行 / 重建那一行时回收）、
`host_signal`、`reorder_list_signal` 的行源、以及可排序表格的表头与正文（整批一个作用域）。
**它们各自持有作用域**，重建时先回收上一轮再收集新一轮。所以：

```rust
// 安全：每次数据变化重建行时，上一轮的 caption 会被回收，不会累积
Element::list_signal(tasks, |t| t.id, |t: Task| {
    let caption = signal(format!("{} 项", t.count));   // 行内现造的信号
    Element::button(caption).on_click(move |_| caption.set("已处理".into()))
})
```

需要自己管一批临时信号时用 `SignalScope`（不在 prelude，从 `windui::signal` 引入）：

```rust
use windui::signal::SignalScope;

let mut scope = SignalScope::new();
let tmp = scope.collect(|| signal(0i32));   // 归 scope 所有
scope.dispose();                            // 整批回收；析构时也会自动回收
assert!(!tmp.is_alive());
```

单个信号可以 `sig.dispose()` 直接回收（幂等）。

**回收后旧句柄会失效**。`Signal<T>` 是 `Copy` 的，复制出去的每一份指向同一个槽位，
槽位一回收全部失效：

| 操作 | 句柄已失效时 |
|------|--------------|
| `get()` / `with()` | **panic**（读一个已死的信号没有合理返回值可编） |
| `set()` / `update()` | debug 断言、release 静默丢弃（写进没人看的状态是定义良好的空操作） |
| `try_get()` / `try_with()` | 返回 `None` |
| `is_alive()` | `false` |
| `version()` | `0` |

读写故意不对称：它让"控件子树刚被重建、其上一次点击排队的回调才跑到"这类竞态在 release
里退化为无害的丢弃而不是崩溃。若某个句柄**可能**比它的作用域活得久（菜单动作闭包、toast
回调、`App::channel` 的消息处理器都可能），读它请用 `try_get()` / `try_with()`。

**观测**：`windui::signal::stats()` 随时返回 `{ live, free, capacity, peak }`。怀疑漏信号
就在一次交互前后各取一次 `live` 比对；或者不改代码，设环境变量 `WINDUI_SIGNALS=1` 运行——
活跃槽位每创下新高就往 stderr 打一行 `[windui] signals live=.. free=.. cap=.. peak=..`，
健康的应用在启动阶段打几行就永久安静，泄漏则持续刷屏。变量值即报告步长，嫌吵调大即可
（`=64` 表示活跃数每多 64 个才报一次）；`0` 或不设即关闭。

---

## 4. API 命名规范

第三方写扩展或阅读代码时，按这套约定即可预测 API 形状：

- **构造器 = 控件名（名词）**：`col`、`row`、`button`、`dropdown`…，全小写蛇形。
- **布局/样式修饰符 = 属性名**：`width`、`padding`、`bg`、`corner`…，设置型方法**不加** `set_` 前缀（builder 惯例）。
- **颜色用缩写**：背景 `bg`、前景 `fg`，全库一致（`Element::bg`、`App::bg`、`Style.bg`、`EventCtx::set_bg`）。
- **单条文案参数都是 `impl Into<TextContent>`**：`button`、`label`、`link`、`badge`、`checkbox`、`radio`、`nav_row`、`icon_button` 的文案可传 `&str`、`String`，也可以直接传 `Signal<String>` 让文案跟着状态变（见 §5「动态文案」）。
  成组的文案（`dropdown`/`segmented`/`list`/`tabs` 的选项）是 `Vec<impl Into<TextContent>>`，可逐条传 `t!` 跟随语言（§12.2）；但整组内容要动的场景归 `list_signal` / `dropdown_signal` 一族管（§6.5），不是逐条绑信号。表格的列名与单元格仍是 `impl Into<String>`。
- **`_signal` 后缀只用于「参数类型不同」的构造器**：`list_signal(Signal<Vec<T>>)`、`dropdown_signal(Signal<Vec<String>>, Signal<usize>)`……文案绑定不需要这个后缀，因为传信号和传字符串走的是**同一个**构造器。
- **状态参数一律 `Signal<T>`**：`checkbox(label, Signal<bool>)`、`dropdown(options, Signal<usize>)`……第一个参数是内容、第二个是状态，顺序全库一致。
- **事件回调 = `on_<动作>`**：`on_click`、`on_toggle`、`on_row_activate`……签名规则见 §8.1。
  只有"发生了什么之后调"的才叫 `on_`；"每次渲染/构建时调"的**生成器**（`summary`、`actions`、
  `cell_render`、`on_context_menu` 的 `build` 参数）返回内容而非响应事件，故不带前缀、不收 `ctx`。
- **`xxx_xy(h, v)`** = 水平/垂直两参版本：`padding_xy`、`margin_xy`。注意这里 `h`=horizontal、`v`=vertical（与 `size(w, h)` 的 `h`=height 不同名同义，按方法语境区分）。
- **`xxx_match` / `fill`** = 撑满父容器：`width_match`、`height_match`、`fill`（= 两者）。
- **getter 不加 `get_`**（Rust 惯例）：`EventCtx::bounds()`、`id()`、`scroll_metrics()`。
- **`set_` 仅用于命令式副作用 setter**（非 builder）：`EventCtx::set_scroll()`、`set_bg()`。

---

## 5. 控件目录

全部经 `Element::` 构造。`impl Into<String>` 处可传 `&str` 或 `String`；`impl Into<TextContent>` 处还可以传 `Signal<String>`（见本节「动态文案」）。

### 容器 / 布局
```rust
Element::vstack()                    // 纵向排列，子项间距取主题 space_md（默认 12）——日常写法
Element::hstack()                    // 横向排列，间距 space_sm（默认 8）、纵向居中——按钮组/图标+文字
Element::col()                       // 纵向线性容器（原语：间距 0、不带任何主张）
Element::row()                       // 横向线性容器（原语：间距 0、顶对齐）
Element::stack()                     // 层叠（Frame，后者覆盖前者）
Element::leaf()                      // 叶子（自定义控件载体，见 §9）
Element::scroll()                    // 滚动容器，默认竖向（支持鼠标滚轮 + 触摸滑动/惯性）
Element::scroll().scroll_axis(ScrollAxis::Horizontal) // 横向滚动；ScrollAxis::Both 双向
Element::divider()                   // 分隔线
Element::tabs(selected, vec![("标签", page_element), ...])       // selected: Signal<usize>
Element::tabs_icons(selected, vec![("标签", icon, page), ...])  // 带图标的标签（icon: ImageContent）
Element::tabs_pill(selected, vec![("标签", page), ...])         // 胶囊风格标签页（签名同 tabs，仅视觉不同）
Element::tabs_items(selected, vec![(TabItem::new("标签"), page), ...], TabStyle::Underline)
                                     // 逐项定制的标签页：标签项由调用方造，能用上逐项禁用与前置图标
Element::grid(cols, gap, items)      // 等宽网格：每行 cols 个、列按权重均分、末行补空对齐
Element::flow().spacing(6).run_spacing(4)  // 流式：从左往右排，放不下折行（徽章 / 标签一排）
Element::dialog(show, content)       // 模态遮罩 + 居中内容（show: Signal<bool>）
Element::dialog_closable(show, content, on_close)  // 同上，额外在面板右上角叠一个小关闭 ×
Element::dialog_panel(show, "标题", width, on_close, body, footer)  // 带标题栏/关闭×/底栏的对话框面板
Element::flex_spacer()               // 弹性空白：占满主轴剩余空间（把兄弟推到另一端，如底栏左/右分布）
```

**标签页切换过渡**：切换时旧页淡出、新页淡入，并按选中下标的增减横向滑动（往后切新页从右侧进来，
往前切反过来；减弱动效档只淡入淡出）。各页常驻，切换不重建；过渡期间两页各开一层离屏层。只在切页时播，
外层对话框、手风琴开合时页面跟着外层走。页面自己声明了 `transition` 的照用，要关掉就给页面挂
`.transition(Presence::none())`。

**按需构建的内容切换**用 `Element::switcher(key, build)`：`key` 变了就用 `build(key)` 建出新内容，
旧内容淡出、新内容淡入，旧的播完才回收（连同它构建期的信号）。适合分页、向导步骤这类"同一块区域按
状态换一份内容"、又不想所有页常驻的场景：

```rust
let page = signal(0usize);
Element::col()
    .child(Element::switcher(page, |p| page_view(p).fill()).weight(1.0))   // 翻页时交叉淡入淡出
    .child(Element::pager(page, total, 20, |_, _| {}))
```

switcher 按内容取尺寸（新旧交叠时取两者之大），不强加撑满——放进自适应高度的容器里照常；要占满一块区域
就像上例那样给 switcher 与内容各自设尺寸（新旧内容大小不一时也建议定尺寸：旧内容回收那一帧会缩到新内容的
大小，下方的兄弟跟着一跳）。`build` 返回的元素自己带了 `transition` 的照用（如
`Presence::fade().slide(0, 8)`）。切换期间新旧两份内容同时存在，大块内容会短暂占双份内存；`key` 写入相同
的值不会重建。

**标签条放不下时**：先把各项左右内边距收到下限；仍放不下时按 `TabOverflow` 处理，用
`Element::tabs*(..).tab_overflow(mode)`（或直接构造时 `TabBar::overflow(mode)`）选择：

- `TabOverflow::Scroll`（默认）：标签文字始终完整，条右端出现「上一个 / 下一个」按钮（一次翻一项，
  到头的一侧置灰），竖向 / 横向滚轮都能横滚（滚到头冒泡给外层容器），选中项变化时自动滚进视野。
  适合文案长度不可控的多语言界面。
- `TabOverflow::Collapse`：每项都带图标（`tabs_icons` 或全部设了 `icon_content` 的 `tabs_items`）时，
  从最右一项起逐个把未选中项收成只剩图标，收到放得下为止，悬停用 tooltip 显示全文；选中项始终保留文字。

```rust
Element::tabs_icons(sel, pages).tab_overflow(TabOverflow::Collapse)
```

**标签逐项禁用**用 `tabs_items`：`tabs` / `tabs_icons` / `tabs_pill` 在内部自己造标签项，
要给某一项绑可用态就得自己造 `TabItem`。

```rust
let has_examples = signal(false);          // 本次查询有没有例句
Element::tabs_items(
    sel,
    vec![
        (TabItem::new("释义"), meanings),
        (TabItem::new("例句").enabled(has_examples), examples),
    ],
    TabStyle::Underline,                   // 或 TabStyle::Pill
)
```

- **禁用不是隐藏**。「本次没内容」的标签留在原位置灰，位置就是稳定的，用户「总是点第三个」
  这条肌肉记忆才成立；把它摘掉则每次数据一变，后面所有标签整体左移一格，看着像换了一条
  标签条。禁用项文字走 `text_disabled`、悬停不亮、点击与键盘都跳过它；方向键**跳过**它而
  不是停在上面（停在上面时按键看着「没反应」，用户分不清是键坏了还是标签坏了）。
- **收 `Signal<bool>` 而非布尔**（同 `TrayMenuItem::enabled`）：可用与否往往随数据变，而
  标签条本身不变。收布尔就意味着「哪一项能点」一改就得重建整条——重建会丢掉悬停态、
  并让选中滑块从头落定而不是滑过去。永久禁用传 `signal(false)`。
- 选中项本身被禁用时**不会自动改选**。那是数据的问题，替调用方猜该跳到哪一项，猜错比不动
  更难查。`icon_content(..)` 可与 `enabled(..)` 叠加，等价于「带图标 + 可禁用」的 `tabs_icons`。

**对话框面板可拖动**，零代码：按住面板顶部约 52px（通常正是标题行）就能把它拖开去看它盖住
的内容，落在这条带里的按钮/输入框照常响应点击。拖动写的是视觉位移而非布局，故**只对当次
生效**——关掉再弹回到居中。刻意**不要求**面板整体留在窗口内（大对话框正要能拖开），只堵
「拖动带整条出界」那一种，那时既抓不回来也拖不动。要一个随手关掉的兜底入口用
`dialog_closable`：右上角一个淡色 ×，压在面板内容之上不占布局位——也正因为压在上面，
**面板顶部右侧已有控件时不要用它**。

### 表单脚手架

「标签 + 控件」的一行和「标题 + 内容」的卡片，是设置类小工具里重复最多的两块样板。

```rust
Element::field("音量", Element::slider(v).width_match())   // 固定标签列 + 紧随其后的控件
Element::setting_row("隐藏状态栏", Element::switch(hide))   // 标签占左、控件贴右缘
Element::setting_row_desc("模糊音纠错", "z/zh 不区分", Element::switch(fuzzy))  // 标签下加一行说明
Element::card("通知", body)                                 // 标题 + 分隔线 + 内容的圆角卡片
```

- `field` 与 `setting_row` 的差别只有控件的落点：前者紧跟固定宽的标签列（表单感，控件左缘对齐成一条竖线），后者贴右缘（设置页感）。两者都**定高**，一列行才对得齐。
- `setting_row_desc` 是唯一**不定高**的一种——副标题长短不一，定高会把它挤出去，故改由上下内边距撑开。
- 行高、标签列宽、间距、字号一律走主题（`theme.form`，见 §7.2），**不进签名**：一个应用里的表单行必须整齐划一，逐行传尺寸只会让每处各写一个近似值。卡片的圆角/内边距/标题字号同理走 `theme.card`。
- **说明文字长度不可控时设 `theme.form.desc_max_lines`**（标签同理 `label_max_lines`）：限行后自动加末尾省略，并挂上悬浮看全文的 tooltip（没真截断就不弹）。默认 `None` = 不限，长说明会把行撑成三四行、同一列行高从此参差。这两项只能由主题给——返回的是拼好的容器，`.max_lines()` 链在上面只会打到容器身上。
- 卡片默认带 `Divider` 色 1px 描边、标题半粗。整套关掉描边：`theme.card.bordered = Some(false)`；单张换深一档：
  `.border_role(Role::Border, 1)`；单张去掉：`.border(c, 0)`。默认**不加投影**——投影按尺寸缓存整张模糊位图，
  每种卡片尺寸约多占 1MB 内存；要浮起感就对那一张链 `.shadow(..)`。

> **这几个构造器返回的是拼好的容器，不是挂了 widget 的控件**（`badge` / `chip` / `grid` / `dialog_panel` 同理）。因此**可以**链容器/样式类修饰符（`.padding()` / `.margin_xy()` / `.bg_role()` / `.corner()` / `.width()` / `.visible_when()` / `.enabled(false)`），但**不能**链控件专属修饰符（`.intent()` / `.small()` / `.outline()` / `.on_click()`）——后者要 downcast 到具体 widget，挂到组合容器上在 debug 下会 `debug_assert` 失败、release 下静默无效。要改控件外观请加在**传进去的那个 control 上**。
>
> 另外它们在**构造期**读主题定尺寸，故自定义主题必须在建树**之前**装好，见 §7.2 末尾。

### 表格族

```rust
// 只读：columns 为 (列标题, 权重)，rows 为每行单元格文本
Element::table(vec![("列名", 2.0), ("大小", 1.0)], vec![vec!["a.txt", "12"]])
// 单元格为任意 Element（可点/可编辑）。注意 columns 这里是 Vec<(String, f32)>，不收 &str
Element::table_custom(vec![("列名".to_string(), 2.0)], rows_of_elements)
// 可编辑：cells: Vec<Vec<Signal<String>>>，点格触发 on_edit(ctx, row, col)
Element::table_editable(columns, cells, |ctx, r, c| { /* 弹编辑框 */ })
// 客户端排序：点表头在 无 → 升序 → 降序 → 无 间循环；sort: Signal<Option<SortKey>>
//   SortKey { column, order }，便捷构造 SortKey::asc(0) / ::desc(0) / ::new(col, ord)
Element::table_sortable(columns, rows, sort)
// 服务端排序/分页：前端不排序，rows: Signal<Vec<Vec<String>>> 由 on_sort 回调里重新拉取写回
Element::table_sortable_server(columns, rows, sort, |ctx, new_sort| { /* 拉数据后 rows.set(..) */ })
// 可多选：首列复选框 + 表头三态全选；selected: Vec<Signal<bool>>（长度 == rows，按原始行下标索引）
Element::table_selectable(columns, rows, selected, sort)
// 服务端分页 + 可多选：selected: Signal<Vec<bool>> 为当前页勾选（换页时由应用按跨页选中集重填），
//   on_select 在用户点勾选 / 全选后回调整页向量；表头全选只管当前页
Element::table_selectable_server(columns, rows, selected, sort, |ctx, s| { /* 重取 */ }, |ctx, page| { /* 记选中 */ })
// 虚拟滚动：只构建视口内的行，行数再多每帧成本不变；要求行高固定（详见 §6.6）
//   行内修饰符（actions / cell_render / on_row_activate / on_row_context_menu）照常可用
Element::table_virtual(columns, rows /* Signal<Vec<Vec<String>>> */, TABLE_ROW_H)
// 虚拟滚动 + 服务端分页：整份数据在后端，按滚动位置按段取；未到货的行画骨架（详见 §6.7）
Element::table_virtual_server(columns, src /* RowSource */, TABLE_ROW_H, |ctx, req| { /* 取数后 src.fill(&req, rows) */ })
// 分页操作栏：总数 + 第 P/T 页 + 首/上/下/末页 + 跳转。独立控件，与上面任一表格搭配（详见 §6.8）
Element::pager(page /* Signal<usize>, 0 基 */, total_items, PAGE_SIZE, |ctx, p| { /* 取第 p 页 */ })
```

扩展修饰符（链在上述表格返回的元素上）：

```rust
.sort_indicator(SortStyle { asc: Some("↑".into()), ..Default::default() })  // 排序箭头样式
.actions("操作", 1.6, |row| Element::button("删除"))   // 尾部追加操作列
.cell_render(|row, col, text| None)                     // 自定义数据单元格；None 回退默认文本
.cell_lines(2)                                          // 默认文本格最多显示几行
.on_row_activate(|ctx, row| { /* 双击行 */ })
.on_row_context_menu(|row| vec![MenuItem::run("删除", |_ctx| {}, false)])
```

> ⚠️ **适用矩阵**：这些修饰符只对部分表格变体生效。误用时 **debug 构建下 `panic` 报错提示、
> release 下静默忽略**（口径同 §5 的 text_input 专属修饰符），panic 位置指向你的调用行。
> 照下表核对：
>
> | 修饰符 | `table` | `table_custom` | `table_editable` | `table_sortable` | `table_sortable_server` | `table_selectable` | `table_selectable_server` | `table_virtual` | `table_virtual_server` |
> |---|---|---|---|---|---|---|---|---|---|
> | `sort_indicator` | ✗ | ✗ | ✗ | ✓ | ✓ | ✗ | ✗ | ✗ | ✓ |
> | `actions` | ✗ | ✗ | ✗ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
> | `cell_render` | ✗ | ✗ | ✗ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
> | `cell_lines` | ✗ | ✗ | ✗ | ✓ | ✓ | ✓ | ✓ | ✓（须自行调大 `row_height`） | ✓（同左） |
> | `on_row_activate` | ✗ | ✗ | ✗ | ✓ | ✓ | ✗（与首列复选框语义冲突） | ✓（双击复选框以外处） | ✓ | ✓ |
> | `on_row_context_menu` | ✗ | ✗ | ✗ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
>
> `table` / `table_editable` 内部会转成 `table_custom` 的结构，三者都不带响应式表头/正文
> widget，因此整列扩展点都不适用——需要排序或行级交互，请直接从 `table_sortable` 起步。
>
> `table_virtual` 只差 `sort_indicator`：它的表头是**静态行**（不重建，也就无从画排序箭头），
> 排序请在写进数据信号之前自己排好。`table_virtual_server` 的表头是响应式的，因此整列都齐。
> 行内交互则与非虚拟表格完全一致——行怎么建是同一个 `body_row`，操作列、自定义格、双击、
> 右键走的是同一条接线。
>
> 只有一处要自己把关：**行高**。虚拟滚动要求行高固定，行元素会被强制设成 `row_height`，
> 而 `TABLE_ROW_H` 是按**纯文本行**给的（单行文本盒 20px），装不下按钮。行里放控件或用
> `cell_lines(2)` 时，`row_height` 得按 `控件高 + 9×2 + 1` 自己算大（`.small()` 按钮
> 28px，即 47）——短了内容会溢出到邻行。
>
> **行下标语义**：`actions` / `cell_render` / `on_row_activate` / `on_row_context_menu`
> 拿到的下标，客户端表格（`table_sortable` / `table_selectable`）是**原始行下标**（排序重排
> 后仍锁定同一数据行，可直接索引 `selected[row]`），服务端表格（`table_sortable_server` / `table_selectable_server`）
> 是当前页内的**显示下标**，两种虚拟表格（`table_virtual` / `table_virtual_server`）是数据里的
> **真实行下标**——不是它在渲染窗口里的位置、也不是段内位置，滚到哪一行，闭包拿到的就是哪一行。

**列宽拖动与持久化**（八种表格通用，默认开启）：拖表头相邻两列的分界即调列宽。列宽是**权重**
（与构造器的 `(列名, 权重)` 同语义），拖动只在相邻两列之间转移、总和不变——表格始终撑满宽度、不出
横向滚动；每列至少留 48px。

```rust
let widths = signal(load_saved_widths());   // Vec<f32>；首次运行为空即可
Element::table_sortable(columns, rows, sort)
    .column_weights(widths)                 // 绑定应用持有的信号：拖动时实时改写它
    .on_columns_resized(|_ctx, w| save_widths(w))  // 松手时回调一次（单击不触发）——落盘时机
    .resizable_columns(true)                // 默认 true；false 时手柄不命中、不绘制
```

- **持久化存权重，不存像素**：权重与窗口尺寸、DPI 无关，原样存盘、下次 `signal(读回的值)` 再绑上即可。
- 信号里已有的值**优先**；长度与列数不符（首次运行的空 `Vec`、升级后增减了列）或含非正值时，先写回
  构造器给的默认权重，免得列宽错位到别的列。
- 应用在事件回调里 `widths.set(..)` 即生效（如「恢复默认列宽」按钮），不必重建表格；拖动不重建任何行。
  在其它线程 / 事件之外写只触发重绘、不重排，要到下一次重排才生效（契约同 `weight_when`）。
- 只有数据列之间可拖：`table_selectable` / `table_selectable_server` 的复选框列、`actions` 操作列宽度固定。
- 分界上的手柄是**零宽**的、不占任何布局空间：平时不画，悬停 / 拖动时在列边界上画一条 2px 线（颜色走主题
  `TableTheme::resize_line`，默认 `accent`），抓取带跨分界两侧各 4px。

**放进圆角卡片**：表头底色、斑马纹都是直角的，贴边放进**无内边距**的圆角容器会盖出圆角与描边。
给容器加 `.clip()`（按自身圆角裁子树，见 §7.1）：

```rust
Element::col().corner(10.0).bg_role(Role::Surface).border_role(Role::Border, 1)
    .clip()
    .child(Element::table(columns, rows).height(240))
```

`Element::card` 自带内边距，表格不贴边，不需要 `.clip()`。

> **可编辑表格**：`cells: Vec<Vec<Signal<String>>>`（每格一个信号，显示自动跟随）。点单元格触发
> `on_edit(ctx, row, col)`，由 app 据 (row,col) 弹出编辑框（如 `dialog_panel` + `text_input` 绑定临时
> Signal），确认后 `cells[r][c].set(新值)`，表格下一帧自动刷新——**编辑入口与提交解耦，非即时**。
> 完整示例见 `examples/settings.rs`。
> `grid` 适合复选框组、卡片墙；`dialog_panel` 内的 `body` 自行设宽高（表格类用 `.height(360)`）；
> 表格类均需置于限高容器内（正文区滚动）。`flex_spacer` 用于「左按钮 … 右按钮」的底栏布局。

### 基础控件
```rust
Element::label("文本")
Element::button("确定").on_click(|ctx| { /* ... */ })
//  .danger() / .neutral() / .intent(Intent::X)   语义意图色（Button/CheckBox 通用）
//  .accent(color) / .accent_role(Role::X)        自定义意图基色：定色 / 跟随主题（成对，同 fg / fg_role）
//  .outline()      描边变体（透明底 + 意图色边框/文字），可叠加 neutral/danger/accent(_role)
//  .small()        紧凑内边距（密集工具栏用）
Element::icon_button("\u{25B2}").on_click(|ctx| ...)   // 纯图标按钮（字形）：▲▼ 调序 / ⓘ 信息 / × 关闭
Element::icon_button_content(image_content)            // 纯图标按钮（图片/SVG）
//  图标按钮：方形、hover/press 圆底 + 键盘激活 + 手型光标；.size(w,h) 调尺寸、.fg() 取色、.tooltip() 加说明
//  说明提示两种：.tooltip("名称")  跟指针、不可交互，适合一句话名称；
//               .hint("较长说明")  锚在元素右侧的卡片，可移入、可选中复制，点击固定（点外部/ESC 关）
//    .hint_with(Hint::text("说明").title("标题").open_signal(open))  加粗体标题、绑定开合信号（锚点做状态视觉）
//    同节点 hint 优先；外观见 TooltipTheme（pad_x/pad_y/font_size/line_height/shadow/open_delay_ms/close_delay_ms/hint_max_width）
Element::badge("v0.0.0-alpha")                   // 胶囊徽章（不可删）：pill + 强调色淡底
Element::badge_intent("废弃", Intent::Danger)    // 指定语义色的徽章
Element::chip("分号(;)", |ctx| { /* 移除 */ })   // 可删标签：pill + × 删除按钮（点 × 触发回调）
Element::tag_field("输入…", vec![chip1, chip2])  // 多值标签字段（占位提示收 impl Into<TextContent>，可传 Signal / t!）（仿输入框容器，承载一组 chip）
Element::checkbox("启用", state)                 // state: Signal<bool>
//  .danger() / .accent(color) / .accent_role(Role::X)   勾选强调色：危险红 / 自定义（浅底对勾自动转深）
//  .on_toggle(|ctx| ...)        受控点击拦截：不自动翻转，交 app 决定（见 §8.1）
Element::switch(state)                            // state: Signal<bool>；.on_click(|ctx| ..) 翻转后旁路通知（读 state 是新值）
Element::radio("选项", group, index)             // group: Signal<usize>；.on_click(|ctx| ..) 选中后旁路通知
Element::slider(value)                            // value: Signal<f32> (0..=1)；无 on_click（debug 下会 assert）；带修饰键的方向键放行给 on_shortcut
//  .show_value(true)            旁边常驻显示百分比
//  .dragging_signal(grabbed)    把「正在被鼠标拖动」镜像到 Signal<bool>（抓住才显示百分比：交给标签的 visible_signal）；键盘调值不算拖动
Element::dropdown(vec!["A", "B"], selected)       // selected: Signal<usize>
Element::dropdown_signal(options, selected)     // 选项也绑信号：options: Signal<Vec<String>>
Element::dropdown_items(vec![item1, item2], selected)       // 富内容项（副标题/徽章/尾随图标）
Element::dropdown_items_signal(items, selected)           // items: Signal<Vec<DropdownItem>>
Element::check_menu("列表显示", vec![             // 下拉式复选菜单：外观同 dropdown，面板是菜单
    CheckMenuItem::check("隐藏未启用", flag)      //   开关项（flag: Signal<bool>）
        .on_change(|_ctx, v| save(v)),             //   翻转后通知（收到新值，默认翻转已执行）
    CheckMenuItem::separator(),
    CheckMenuItem::action("恢复默认", |_ctx| {}),  //   动作项：点了执行并关闭
]).summary(|on| format!("显示 ({})", on.len()))   // 收起态文案（默认恒为标题；用摘要建议配 .width）
//  默认点击即关（同普通菜单）；.stay_open() 改为开关点了不关、可连点，点面板外才收起
Element::combo_box(text, vec!["9", "10", "12"])  // 可输入的下拉框：text: Signal<String>，选中即把该项文字写进 text
//  .options_signal(opts)   选项绑信号（opts: Signal<Vec<String>>），覆盖静态选项
//  .numeric()              只允许输入数字（同 stepper 的输入过滤）
//  .select_all_on_pick()   选中列表项后全选正文（默认光标落到末尾，接着打字是续写）
//  .on_commit(|ctx| ..)    同 text_input：改过后 Enter / 失焦触发；从列表选中一项也算一次提交
//  点箭头 / ↓ / Alt+↓ 展开全部选项（当前值高亮打勾），read_only 时不展开；打字按前缀（不分大小写）过滤并自动展开、无匹配收起；
//  ↑↓ 移动高亮、Enter 选中高亮项；没挑过的 Enter 提交框里打的字。列表开着时 Enter / Esc 先收起列表，
//  收起后与 text_input 完全一致。其余 text_input 修饰符（on_submit / read_only …）照常可用
Element::stepper(value, min, max, step)           // value: Signal<f64>；min/max/step: f64
//  中部是完整的文本输入框（可拖选/双击选词/Ctrl+A·C·X·V/右键菜单/输入法，与 text_input 同源）；
//  ↑↓ 步进、Enter 提交并全选、Esc 撤销本轮编辑、失焦自动提交（越界钳回、按步长小数位规整）；
//  非数字键入与粘贴一律拒绝。返回的是行容器 [−][输入框][+]，默认宽 120，.width()/.disabled() 照旧
Element::number_input(value, min, max, step)      // 不带 ± 的数值框：Signal<f64>，数值语义与 stepper 的输入框同一份实现
//  外观同 text_input（左对齐；.text_align(Align::End) 改右对齐），默认宽 120；可用的 text_input 修饰符：
//  pad_x / pad_y / read_only（只读时 ↑↓、键入、Esc 都不改值）/ on_click。on_submit / on_commit / numeric /
//  password / multiline / wrap / submit_on_enter / on_nav_key 不适用（数值框自带 Enter / 失焦规整与准入过滤），debug 下断言失败
//  .decimals(n)   显式小数位（步长 1 显示两位小数就靠它）；不能少于步长推断的位数，少了按推断值处理
//  .unit("px")    框内右侧的弱化单位后缀，不参与编辑与取值；框窄到放不下就整个不显示
//  与 text_input(..).numeric() 的分工：后者只管「能打进去什么」，绑 Signal<String>；这里直接给钳制好的 f64
Element::color_picker(color)                      // color: Signal<Color>；色块触发器 + 锚定下拉取色面板
Element::color_picker_opts(color, ColorPickerOpts::default()
    .alpha(false)            // 去掉透明度条（输出恒不透明）
    .hex(false)              // 去掉 HEX 输入框
    .presets(vec![..])       // 换一组预设色（空 = 不显示该行）
    .panel_width(232)        // 面板宽（预设每行放几个据此算）
    .trigger_text(false)     // 触发器只留一枚方色块（工具栏用），不显示 HEX 与箭头
    .open(open_signal))      // 自带展开信号，可从外部收起面板
//  面板 = SV 方块（饱和度×明度）+ 色相条 + 透明度条 + HEX 框 + 预设色，全部双向绑同一个信号；
//  点面板外或按 ESC 收起。HSVA 存在控件内部，故把明度拖到黑再拖回来色相不会丢（RGB 反算会丢）。
Element::list(vec!["行1", "行2"], selected)       // selected: Signal<usize>
Element::list_pill(vec!["方案", "外观"], selected)         // 同 list，选中为内缩圆角 pill（侧栏导航）；选中底在行间滑动
Element::list_icons(vec![("收件箱", icon), ..], selected)  // 带前置图标的行（icon: ImageContent）
Element::progress(value)                          // value: Signal<f32> (确定进度)
Element::progress_indeterminate()                 // 不确定进度（忙碌动画）
Element::label_signal(text)                           // 动态标签：text: Signal<String>，信号变即刷新
```

### 动态文案（文案跟随状态变化）

切换类按钮（播放/暂停、展开/收起、隐藏已完成/显示全部）需要按钮上的字随状态翻转。
把 `Signal<String>` 直接传给文案参数即可，**不需要**另找构造器：

```rust
let caption = signal(String::from("隐藏已完成"));
let hide = signal(false);

Element::button(caption).on_click(move |_| {          // 传信号，不是字符串
    let next = !hide.get();
    hide.set(next);
    caption.set(String::from(if next { "显示全部" } else { "隐藏已完成" }));
});
```

- **适用范围**：`label` / `button` / `link` / `badge` / `badge_intent` / `checkbox` /
  `radio` / `nav_row` / `icon_button`（图标按钮传的是字形，绑信号即"图标随状态换"，
  如 `▶` ↔ `⏸`）。签名里写 `impl Into<TextContent>` 的参数都算。
- **宽度会跟着变**：文案在每次 measure 时现取，改了信号下一帧就重新测量，按钮/链接
  的宽度、链接下划线的长度都随之更新——不是只换个字然后被旧尺寸裁掉。
- **绑错类型编译不过**：`Element::button(signal(0i32))` 直接是编译错误（`Signal<i32>`
  没有 `Into<TextContent>`）。这比本库其它修饰符的 `debug_assert` 运行期守卫更早拦下。
  要显示数字就自己 `format!` 进一个 `Signal<String>`。
- **`Element::label_signal(sig)` 仍在**，等价于 `Element::label(sig)`——它比 `TextContent`
  出现得早，保留不动。新代码两种写法都行。

**文字放不下时**：任何控件都不会把字画出自身 bounds（局部重绘的前提），按控件的语义分两种：

- **可折行的**（`label`、`link`、`button`、`checkbox` / `radio` 的标签）：照常按宽度折行；
  只有钉了 `height`（或被压窄）而折出 bounds 时才裁剪，下沿按整行对齐、至少留一行，
  单行文字永不裁。想完整显示长文本，别钉高度，让它按内容撑高。
- **语义上单行的**（列表行、`nav_row` / 折叠面板头、`dropdown` / `check_menu` 触发器、
  `segmented` 各段、滑块值标签、取色器 HEX）：放不下截成 `text…`，不折行；文案里的换行符
  （含 CRLF）压成空格。
- `rich` 钉了比内容矮的高度时整块裁剪、下沿按整行对齐；被裁掉的部分不响应悬停、点击与
  键盘焦点（拖选仍可延伸进去，复制会带上看不见的部分）。

> **一个提醒**：`dropdown` / `list` / `tabs` 的选项虽然是 `Vec<impl Into<TextContent>>`（逐条传
> `t!` 会跟随语言，见 §12.2），但整组内容会变（增删项）的场景请用 `list_signal` /
> `dropdown_signal`（§6.5）——那是重建子树的问题，不是换一段文字的问题。

### 导航 / 分组

```rust
Element::segmented(vec!["亮", "暗", "跟随"], selected)   // 连体多段单选（selected: Signal<usize>）
//  .on_segment_change(|ctx, i| ..)   选中变化后的钩子（收已生效的新下标；点同一段不触发）
                                                         //   语义同 radio 组，外观更紧凑；聚焦后左右键移动
Element::nav_row("键盘设置").on_click(|ctx| { /* 钻入子页 */ })  // 左标签 + 右 chevron 的导航行，无持久选中态
Element::collapsible("高级选项", expanded, body)         // 可折叠分组（expanded: Signal<bool>）
                                                         //   body 经 visible_when 显隐，收起时不占布局
Element::accordion(selected, vec![("面板一", body1), ("面板二", body2)])
//   手风琴（单开互斥）：selected: Signal<Option<usize>>，None = 全收起，初值即默认展开项
Element::accordion_multi(vec![("面板一", body1), ("面板二", body2)])
//   手风琴（多开）：各面板独立展开，初始全部收起，无需外部状态
```

### 富文本

```rust
Element::rich(
    RichDoc::new()
        .style("headword", SpanStyle::new().size(26.0).bold())
        .para(Para::new().styled("headword", "apple").text("  n. 苹果"))
        .section("例句", collapsed, |s| s.para("An apple a day…")),   // collapsed: Signal<bool>
)
    .on_span_click(|ctx, id| { /* 点了标了 id 的 span（词典交叉引用跳转） */ })
    .copy_menu(false)      // 关掉内建的右键「复制全部」（要挂自定义 on_context_menu 时先关）
Element::rich_signal(doc)      // 动态富文本：doc: Signal<RichDoc>，整篇换文档（词典切词条）
```
`rich` 是**单个自绘节点**，内部按 span 排版并做基线对齐、折叠段带高度动画。
`on_span_click` / `copy_menu` 是 rich 专属修饰符（误用检测同 text_input）。

选区是**字符级**的：单个碎片内部也能拖选，落点吸附到最近的字符边界（拖过字的一半才选中
它，同浏览器）。双击选词、三击选段、Ctrl+A 仍取整词/整段范围；`chip` 不参与字符切分，
落到就近的一端整个进或整个不进。

**跨控件选择**用 `SelectionScope`：一个 `rich` 自己是一个独立的选择域，而一屏内容常被拆成
好几个控件（词头要与星标按钮并排，而富文本里放不进按钮），选区跨不过去，用户只能一段一段
地复制。把它们挂进同一个域即可一路拖到底：

```rust
let scope = SelectionScope::new();                 // Clone 即共享同一个域
let page = Element::col()
    .child(Element::row()
        .child(Element::rich(headword).selection_scope(scope.clone()).weight(1.0))
        .child(Element::icon_button("★").on_click(|_| {})))  // 富文本里放不进按钮，故拆成两个控件
    .child(Element::rich(meanings).selection_scope(scope.clone()))
    .child(Element::rich(examples).selection_scope(scope.clone()));
```

- 成员按**视觉序**（上、左）而非注册序参与选区——注册序取决于首次绘制的次序，而那个次序
  在滚动、重建之后并不稳定；对垂直流式布局，视觉序就是阅读序。
- 域内 **Ctrl+A 的意思是「这一屏」**，不是「我碰巧聚焦的那一段」：焦点落在哪一段是上一次
  点击的副产物，用户按全选时并不在想它。复制同理，按视觉序拼接全域选中的文字。
- 控件销毁后自动退出域（域只持弱引用），无需手工注销。
- **没挂域的富文本一字不变**，仍是各管各的选区——对话框正文、说明段落用不着跨控件选择，
  不该为此背上一份共享状态。

### 文本输入
```rust
Element::text_input(text, "占位符")               // text: Signal<String>；占位符收 TextContent：
                                                  // &str/String 固定、Signal<String> 随状态变、t!(..) 随语言
    .password()        // 密码遮蔽（仅对 text_input 有效）
    .reveal_toggle()   // 密码框尾部眼睛按钮：点击切换明文显示（须先 .password()；只改显示，仍禁复制）
    .multiline()       // 多行
    .wrap(true)        // 多行时是否自动折行（默认 true）；折行带中文禁则，见下
    .read_only()       // 只读：可聚焦 / 选择 / 复制，拒绝一切编辑（与 disabled 不同：disabled 不可聚焦不可选）
    .pad_x(6)          // 文字区左右内距（默认 12）；多行另有 .pad_y(..) 管上下，单行忽略
    .text_align(Align::End)  // 单行对齐 Start/Center/End（整行放得下才生效；右对齐会给文末光标让出一个光标宽）
    .leading_icon('\u{1F50D}')  // 前置图标字形（搜索框等）：左侧留图标区，文字/光标/命中相应右移
    .numeric()                  // 只允许输入数字：数字 / 打头的 `-` / 一个小数点（键入与粘贴同一把尺子）
    .on_submit(|ctx| ..)        // 单行 Enter 的出口（多行默认 Enter 插入换行、不触发）
    .submit_on_enter(true)      // 多行：Enter 触发 on_submit，Shift+Enter 换行；输入法组字中的 Enter 不提交
    .on_paste_image(|ctx, img| ..)  // 粘贴时剪贴板只有图片（无文本）：回调收到非预乘 RGBA8 的 DecodedImage（见下）
    .on_commit(|ctx| ..)        // 「改完即提交」：改过之后 Enter 或用户失焦时触发一次
    .on_nav_key(|ctx, key| ..)  // 本控件未处理的 上/下 键（候选列表游标用）
    .on_click(|ctx| ..)         // 「这个框被点了」的旁路通知（仅左键）
    .select_range(0, stem)      // 建树时预置选区（字符索引）
    .select_when(jump, range)   // 运行期设选区：jump 计数一变就聚焦并选中 range（见 8.3）
    .select_without_focus_when(jump, range)  // 同上但焦点不动（查找栏：焦点留在查询框）
    .marks(hits)                // 按区间挂底色：hits: Signal<Vec<TextMark>>（查找命中涂黄）
```
> **粘贴图片**：`on_paste_image` 在 Ctrl+V / Cmd+V / 右键「粘贴」时，剪贴板有图片且**没有**文本才触发
> （同时有文本则照常粘文本）。`EventCtx::clipboard_get_image()` / `clipboard_set_image(&DecodedImage)`
> 可在任意回调里直接读写剪贴板图片。支持：Windows（读 `"PNG"` → `CF_DIBV5` → `CF_DIB`，写 `"PNG"` + `CF_DIB`）、
> Linux（`image/png`；X11 下读支持 INCR 分段，原生 Wayland 同样可用）；**macOS 暂不支持**（读返回 `None`、写返回 `false`，
> 回调永不触发）。自定义 `ClipboardProvider` 只需按需覆盖带默认实现的 `get_image` / `set_image`。
> windui 不解码 PNG 以外的格式，其它格式由使用方经 `register_decoder` 自行处理。
>
> `on_submit` / `on_nav_key` 不是便捷糖而是**唯一出口**：按键分发不冒泡，没有它们
> 这两类键就地消失，详见 [8.3 焦点与键盘](#83-焦点与键盘)。

> `on_commit` 是网页 `<input>` 的 `change`：文档改名、设置面板里「改完点别处就算提交」用它
> （`stepper` 的数值框不支持，它自带失焦规整）。**只在用户编辑过、且正文与编辑前不同时**触发（改了又改回、外部写信号都不算），
> Enter 与失焦共用一个出口，所以 Enter 后紧跟的失焦不会再提交一遍。**只认用户的失焦**——
> 点别处、点空白、Tab，或控件回调经 ctx 要走焦点；节点被隐藏 / 禁用 / 删除、对话框弹出
> 接管焦点、`autofocus` 夺取、`on_update` 或 App 级回调要焦点、窗口失活都不触发。隐藏 /
> 禁用时未提交的改动作废；对话框接管则保留，关掉后用户再离开照常提交。回调与失焦的那次
> 点击/按键在同一次分发里调用，读到的就是最终正文。提交**不改变 Enter 的消费**，没挂
> `on_submit` 时 Enter / Ctrl+Enter 照常上达 `App::on_shortcut`。点一个「会隐藏输入框」的
> 按钮仍会提交：焦点在按下时就转走了，与网页 mousedown 先 blur 同序。自定义控件经
> `Widget::on_blur` 接同一个时机。

> **区间底色 `marks`**：查找替换要让整框里**所有**命中都看得见，命中表在应用手里、
> 正文在框里——`TextMark { range, bg }` 交给框架画在文字与选区**下面**，不接事件、不影响
> 命中与选区、不改正文。单位是**字符索引**，与光标、`select_range`、`select_when` 一致
> （不是字节下标，应用侧的字节命中表换算：`text[..b].chars().count()`）。越界钳到正文
> 长度、空区间不画，命中表比正文旧一拍也不会 panic；空表不画任何东西。`bg: None` 取主题
> `[input] mark`（默认 `palette.warning` 的 40% alpha，明暗主题都读得清字）。改表即重绘、不重排
（写表的是按钮、键盘激活、定时器还是输入框的 `on_submit`，读者都会刷新）。密码框不画；
> 正在输入合成串时，跨过插入点的标记会把合成串一并盖住。配合 `select_when` 做「跳到第 k 处」：
> 被选中的那一处叠着选区色，就是「当前这一处」（查找栏让焦点留在查询框，用 `select_without_focus_when`）。示例见 `fullshowcase`「表单」页「查找命中」。
>
> ```rust
> let hits = signal(Vec::<TextMark>::new());
> let (jump, cur) = (signal(0u64), signal((0usize, 0usize)));
> Element::text_input(body, "").multiline().marks(hits).select_when(jump, cur)
> // 「下一处」：hits.set(全部命中); cur.set(第 k 处); jump.update(|n| *n += 1);
> ```

> `on_click` 用在 text_input 上是**旁路通知**，不是激活：输入框照常聚焦、定位光标、
> 起拖选，回调只是让宿主知道用户点了它。典型用途是重新展开一个被 Escape 收起的
> 补全/结果浮层——那个浮层的开合只有宿主知道，而「框已经有焦点了，用户又点了一次」
> 这件事，除此之外收不到。**仅左键**触发；右键要弹上下文菜单、中键另有语义、
> 拖多行滚动条点的是滚动条而不是文字，三者都不通知。

**只读**（`.read_only()`）：展示日志、诊断信息这类「要能局部复制」的文本。可聚焦，点击定位、
拖选、双击选词、三击选段、Ctrl+A / Ctrl+C、右键菜单（只列「复制」「全选」）、方向键扩选与滚动照常；
键入、输入法（提交被拒、合成串不内联进正文；系统的合成窗 / 候选窗仍会在光标处出现）、退格 / Delete、剪切、粘贴、多行 Enter
换行一律拒绝——多行只读框的 Enter 改为照常交 `on_submit` / 宿主快捷键（对话框默认按钮）。
程序改写绑定信号照常刷新，已有选区钳到新正文长度。底色取 `[input] bg_readonly`（默认
`palette.surface_alt`），正文保持常规色；光标照常显示（键盘扩选要看得见起点，与 Win32 原生
只读编辑框一致）。与 `disabled` 的区别：禁用不可聚焦、不可选择、正文置灰。

**选区配色**：底色 `[input] selection`（默认强调色 33% alpha），字色 `[input] selection_text`
（默认不设 = 与未选中的正文同色）。两者成对用：选区底改成不透明实色时要同时给字色，否则选中的
字与底撞色读不出——典型是深色主题里的白底黑字：

```toml
[input]
selection      = "#FFFFFF"
selection_text = "#000000"
```

**插入光标**：默认 `Blink` 风格——亮/灭各半周期硬切换（跟随系统插入符设置），1.5 逻辑 px 宽、两端圆角；
打字/移动光标/点击定位后保持实心 0.5s，停手才开始闪。四种风格与外观都走主题，
`text_input` 与 `stepper`（中部内嵌的正是同一个输入框）共用同一份配置：

```toml
[input]
caret_style       = "smooth"  # blink（默认）| smooth | phase | solid
caret_width       = 1.5       # 逻辑 px，默认 1.5（也可写 { px = 2 } 固定物理像素）
caret_rounded     = true      # 两端半圆（窄到画不出圆弧时自动退回直角）
caret_smooth_move = true      # 同一视觉行内移动时滑行过去（换行仍瞬移）
```

> **DPI**：光标绘制时**向下吸附到整数物理像素**，故 125%/150%/175% 下同样锐利。
> 不吸附的话 2 逻辑 px 会落成 2.5 物理 px，抗锯齿铺成「中间 2 列实 + 两侧各半列淡」的
> 3 列——又糊又比实际更肿。`caret_width` 与 `border_width` 同为 [`Len`]：`2.0` 随 DPI
> 等比放大（125% → 2 物理 px、200% → 4），`{ px = 2 }` 则任意 DPI 恒为 2 物理像素。
> 默认 `1.5` 落成 100%/125% → 1、150% → 2、200% → 3 物理像素；想在低缩放下也有 2 像素就写 `{ px = 2 }`。

> **闪烁跟随系统的「插入符」设置**（Windows `GetCaretBlinkTime`、macOS
> `NSTextInsertionPointBlinkPeriod*`）：周期随它走，用户在辅助功能里关掉闪烁则恒实心、
> 不续帧。它**不受**「客户区动画 / 减弱动态效果」开关影响——那个管的是窗口与控件过渡，
> 系统自带输入框在关掉它之后插入符照样闪。受它影响的是**平滑移动**（位移类过渡，动效档位为
> `Reduced` 或 `Off` 时即瞬移）。应用可用 `App::animations(false)` 一并关掉闪烁与滑行。

> 闪烁只重绘光标那一条（自报脏区），不是整个输入框；局部帧还会跳过落在脏区外的节点自绘、
> 只把脏区那几行呈现到窗口。**方波闪烁还会报出下一次翻面的时刻**，帧驱动据此一直睡到那时
> 才醒——一个半周期只出两帧而不是三十几帧（实测前台闪烁 2.2% → 0.3% 单核）。渐变类风格
> （`Smooth`/`Phase`）每帧 alpha 都在变，仍按刷新率出帧，这也是 `Blink` 作默认的原因之一。
> **窗口失活、隐藏或最小化时一律不再驱动动画帧**——切到别的应用或托盘常驻应用
> 「关窗即隐藏」后，留着焦点的输入框不会在后台空烧 CPU（实测失焦后 0%）。
> `--screenshot` 路径恒实心且强制整帧，保证视觉回归可比对。

> 文本框支持输入 emoji 等补充平面字符（自动拼接 UTF-16 代理对），并以整个 emoji 为单位编辑（光标移动、删除按字符走）；emoji 彩色显示。
**自动折行的断点**：优先在空格之后断；没有空格按字符断，并套中文排版禁则——收尾标点（`，。、；：？！）」》”…` 等）不落行首、起头标点（`（「《“` 等）不落行尾，连续的 ASCII 字母数字串（含 `.` `-` `/` `:` `%` 这类把版本号、网址、数值粘成一个整体的连接符）不从中间劈开、整串退到下一行。串或标点堆比一行还宽、回退会造出空行时放弃调整，按字符硬拆。这是 `wrap(true)` 的默认行为，没有开关。

> ⚠️ `.password()` / `.multiline()` / `.wrap()` / `.read_only()` 是 **text_input 专属**。本库用单一 `Element` 类型承载所有控件（统一链式是核心一致性），故这几个修饰符链到别的控件**不会编译报错**；但 **debug 构建下会 `panic` 报错提示**误用，release 下静默忽略（无类型分裂代价）。

### 图片
```rust
Element::image("logo.png")                        // 文件路径（按字节嗅探格式）
Element::image_bytes(include_bytes!("logo.png"))  // 嵌入字节
Element::image_rgba(w, h, &rgba)                   // 原始非预乘 RGBA8（len==w*h*4）
    .fit(Fit::Cover)   // Contain（默认）/ Cover / Fill / None / Physical
    .corner(8.0)       // 圆角裁剪：复用 Style.corner_radius，与背景/边框同源圆角
```
- **加载失败不 panic**：显示淡灰占位框（错误可见）；需严格处理可直接用 `Image::from_*` 拿 `Result`。
- **`Fit::Physical`**：1 图片像素 = 1 屏幕物理像素——不随 DPI 缩放，绘制恒无插值直出，
  适合「已按目标 DPI 光栅好」的位图（如按窗口 DPI 出图的预览图）与像素风格素材；
  HiDPI 屏（125%/150%）下不再被插值放大模糊。布局尺寸的「`像素 ÷ DPI` 折算（向上取整）」
  **仅对 SVG 矢量源生效**（折算的是光栅输出网格，不丢边）；位图源的固有逻辑尺寸仍按
  「1 像素 = 1 dp」计（与 `None` 相同），固定框用法不受影响。与其它 fit 一样在框内居中、
  框小于图时居中裁剪；分数 DPI（如 1.25）下不同后端的落点可差 1 物理像素（既有吸附
  差异，Physical 继承之）。
- **`.fit()` 是图片专属**修饰符（误用检测同 text_input）。圆角直接用通用 `.corner()`，无需新方法。
- **可嵌入其它控件**：图片能力下沉为 `ImageContent` 内容原语，控件持有它即可长出图片。例如按钮图标：
  ```rust
  Element::button("新建").icon_bytes(include_bytes!("plus.png"))  // 或 .icon_file(path) / .icon_rgba(w,h,&rgba)
  Element::button("提交").icon_file(path).enabled_signal(can_submit)  // 禁用时背景/图标/文字一起置灰
  Element::button("删除").icon_file(path).disabled(true)          // 静态禁用
  ```

### 图片的状态处理
图片原语与控件**状态解耦**：控件把自身状态映射成通用 `VisualState`（Normal/Hover/Pressed/Selected/Disabled）传给图片，原语据此调制。三种手段（可组合）：
- **调制**：按状态调不透明度——禁用自动置灰（`VisualState::opacity`）。
- **着色**：`.tint(color)` 把**单色图标**按颜色重着色（随主题/状态变色，用 alpha 作模板），结果按层缓存，不影响彩色图。
- **换图**：`ImageContent::on_state(state, image)` 为特定状态备专图，命中用专图、否则回退基图。
```rust
// 高级用法：预组装内容原语，再交给控件
// on_state 的第二参是 Image（不是字节），故先解码；ImageContent 未实现 Clone，
// 一个实例只能交给一个控件——要两处用就组装两份。
let icon = ImageContent::from_bytes(base)
    .tint(Color::WHITE)
    .on_state(VisualState::Disabled, Image::from_bytes(gray_png)?);
Element::button("X").icon_content(icon);
```

也可以不经按钮、直接作独立控件：

```rust
let pic = ImageContent::from_bytes(base).tint(Color::WHITE);
Element::image_content(pic);
```
> **禁用是核心级通用能力**：`.enabled(bool)` / `.enabled_signal(Signal<bool>)` / `.enabled_when(|| ...)` / `.disabled(bool)`（= `enabled(!v)`）可用于**任意控件或容器**。启用轴与可见轴形态一一对应（`visible` / `visible_signal` / `visible_when`），三形态可叠加、取与。核心统一拦事件、跳 Tab，并把启用态传入控件 paint 令其置灰；**禁用沿父链继承**——禁用一个容器即禁用其全部子节点（适合按条件禁用整个表单区）。各表单控件（Button/CheckBox/Switch/RadioButton/Slider/Dropdown/Stepper/TextInput/ColorPicker）均已实现置灰。

> **图片格式**：核心内置 PNG（零依赖）与 SVG（`svg` feature，默认开）。其它常用格式各有一个可选 feature，默认全关，需要哪种开哪种；开启后 `Image::from_bytes` / `from_file` / `Element::image*` 按文件头自动识别，API 不变：
>
> | feature | 格式 | 实现 | 体积增量* | 说明 |
> |---|---|---|---|---|
> | `jpeg` | JPEG | zune-jpeg | ~137KB | 按 EXIF Orientation 自动转正（手机竖拍照片） |
> | `gif` | GIF | gif | ~24KB | 只取首帧 |
> | `webp` | WebP | image-webp | ~149KB | 有损 + 无损；动图只取首帧 |
> | `bmp` | BMP | 自写 | ~6KB | 1/4/8/16/24/32 位，含位域；不支持 RLE 压缩 |
> | `ico` | ICO | 自写 | ~9KB | 条目为 PNG 或 BMP；默认取最大尺寸，按显示尺寸挑用 `Image::from_ico_bytes(bytes, Some(物理像素边长))`。会连带开启 `bmp` |
> | `image-formats` | 以上全部 | | ~319KB | |
>
> \* Linux x86_64 release 实测，各平台略有出入。单张图片上限 4000 万像素，超过直接报错（防止构造的小文件声明巨大尺寸）。
>
> 以上之外的格式（AVIF、HEIC、TIFF 等）仍可实现 `ImageDecoder` trait，再用 `windui::render::image::register_decoder(...)` 注册；后注册者优先，也可以覆盖内置实现。

> **文件图标**：`windui::platform::file_icon(path, size) -> Option<Image>` 取文件 / 文件夹在系统文件管理器里显示的图标（exe 取内嵌图标，普通文件取按扩展名关联的类型图标），`size` 为**物理像素**边长（32 逻辑像素在 200% 下传 64），上限 `MAX_FILE_ICON_SIZE`（1024）。只取图标不取缩略图；路径不存在返回 `None`；同步调用，列表里大量显示时请按扩展名缓存。返回尺寸偶尔与请求不同（关联程序没提供大图标时 Windows 会给小图），按实际宽高布局。Windows、macOS 支持，Linux 暂恒返回 `None`。示例：`examples/file_icons.rs`。
>
> ```rust
> let icon = windui::platform::file_icon("C:/Windows/notepad.exe", 64);
> Element::image_content(ImageContent::new(icon).fit(Fit::Contain)).width(32).height(32)
> ```

### 链接
```rust
Element::link("打开官网").url("https://example.com")  // 点击用系统默认程序打开
Element::link("自定义").on_click(|_| { /* ... */ })    // 自定义动作（与 url 并存时回调优先）
    .underline(false)                                  // 关闭下划线（默认开）
Element::link("禁用").url("...").disabled(true)        // 核心级禁用：置灰 + 不可点 + 不显手型
```
- **链接色 + 下划线**文本，hover/press 三态（取主题 `link` 覆盖层，回退 accent 家族），点击或回车/空格激活。
- **悬停手型光标**：链接 `Widget::cursor()` 返回 `CursorShape::Hand`；文本输入返回 `Text`（I 形）。宿主取当前悬停控件的形状交平台应答（win32 `WM_SETCURSOR`），**禁用节点统一回退箭头**。
- **任意元素指定光标**：`.cursor(CursorShape::Hand)`，适用于任意控件/容器，不改变命中。按钮默认是箭头
  （Win32 / WinUI / macOS 原生按钮都如此，手型是网页惯例），要网页手感就 `Element::button("保存").cursor(CursorShape::Hand)`。
  回溯规则：沿命中节点往上，每级先看 `.cursor()`、再看控件自己声明的——子控件自己的形状（输入框的 I 形）
  先于祖先的覆盖；`.cursor(CursorShape::Arrow)` 可压掉 `clickable()` 祖先给的手型。
  形状有 `Arrow / Hand / Text / SizeWE / SizeNS / SizeAll`；`SizeAll`（四向，CSS `move`）给浮动面板
  的标题条这类「按住整块拖走」的区域，macOS 没有公开的四向箭头 API，取系统自带的 `move` 光标资源（读不到时退回张开的手）。
- **`.url()` / `.underline()` 是 link 专属**修饰符（误用检测同 text_input）；打开 URL 经 `EventCtx::open_url` → 平台 `ShellExecute`，控件层不碰平台。

### 可点击容器（卡片 / 自定义行）
```rust
Element::row()                       // 任意容器（col/row/stack）皆可
    .clickable()                     // 补 hover/press 叠层 + 键盘激活 + 手型光标
    .on_click(|ctx| { /* ... */ })
    .bg(Color::WHITE).corner(12.0).border(border, 1).padding(16)
    .child(icon).child(title_and_desc)   // → 一张可点击卡片
```
- `.clickable()` 把容器的占位 widget 换成可交互 widget，hover/press 用**主题自适应的半透明叠层**（明暗主题均成立），点击经既有 `.on_click()`。
- 仅用于容器（叶子控件如 label/button 上调用会 debug panic）。

### 轻提示 Toast
脱离布局树的**居中浮层**，命令式弹出，自动淡入淡出 + 定时消失。任意控件回调内即可调用：
```rust
Element::button("复制").on_click(|ctx| ctx.toast_ok("已添加到剪贴板"));  // 成功（✓）
//  ctx.toast("已保存")          中性信息（ℹ）
//  ctx.toast_err("操作失败")    错误（✕）
//  ctx.toast_with(text, ToastKind::Success, 1800)   完全指定语义与时长(ms)
```
- 不绑定节点、无需状态：宿主接管渲染、计时与消失（深色面板，不随明暗主题翻转）。
- 悬停暂停消失倒计时，并保持提示完全可读；即使在淡入或淡出时移入，也不会冻结为半透明。移出后继续剩余倒计时，不重播淡入。
- 主题见 `ToastTheme`（bg/success/error/corner，可 TOML 覆盖）。

### 文件拖放
```rust
Element::col().fill().on_drop_files(move |_ctx, paths| {   // paths: &[PathBuf]
    let names: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    dropped.set(names.join("\n"));                   // 写信号即自动重绘
})
```
- **任意元素可接收**：`.on_drop_files(f)` 挂到 `.fill()` 根容器即"全窗接收"；落点会路由到落点下的元素，再沿父链冒泡到首个设了回调的节点（禁用子树不接收）。
- 平台经 `WM_DROPFILES` 解出路径 + 落点交宿主路由（`Tree::dispatch_files`）；回调签名 `FnMut(&mut EventCtx, &[PathBuf])`，可读写信号（自动重绘）；改的若是自有的非信号状态，则显式 `ctx.mark_dirty()`。完整示例见 `examples/file_drop.rs`。

### 窗口图标

```rust
App::new("我的应用", 480, 360)
    .icon(brand_icon())            // 内置品牌图标：天蓝底 + 白色对称 W，DPI 自适应
    .content(ui)
    .run();

// 自己的矢量/程序化图标：给尺寸出图，平台按实际需要的物理像素来要
.icon(IconSource::sized(|px| my_render(px)))

// 只有一张位图：直接传，缩放交给系统（高 DPI 下会糊）
.icon(WindowIcon::from_rgba(64, 64, rgba).expect("长度须为 w*h*4"))
.icon(WindowIcon::from_image(&Image::from_bytes(include_bytes!("logo.png"))?).unwrap())
```

- **尺寸由平台决定，不由调用方定死**。系统在不同场合要不同像素数——
  `GetSystemMetricsForDpi` 实测：100% 要 16/32，125% 要 20/40，**150% 要 24/48**，
  175% 要 28/56，**200% 要 32/64**。而**任务栏取的是大的那档**。
  给一张固定位图，平台层只能交给系统缩放，没有哪个尺寸能同时对上 40/48/56/64 ——
  选哪个都只是把模糊从一个 DPI 挪到另一个。实测过渡像素占比：150% 屏上把 32 拉到 48
  是 19.2%，直接画 48 只有 6.7%；200% 屏上 20.1% 对 5.1%。
  `IconSource::Sized`（`brand_icon()` 即是）把光栅化推迟到平台层知道要多大之后，
  ICON_SMALL 与 ICON_BIG **各画各的**，每档 1:1。
- **DPI 变了会重画**。窗口从 150% 屏拖到 200% 屏，`WM_DPICHANGED` 里按新尺寸重建
  （固定位图源跳过——重建也还是那一张）。两块缩放比不同的显示器上这条是刚需。
- **两平台同一行，落点不同**——这是系统模型的差异，不是实现偷懒：
  - **Windows**：`WM_SETICON` 设到窗口上，标题栏取 ICON_SMALL、任务栏与 Alt-Tab 取 ICON_BIG。
  - **macOS**：NSWindow 没有"窗口图标"这个概念，落到**应用级** Dock 图标上；多窗口时
    最后设置的那个生效。那边只要一张大的（512px），Dock 自己缩小，而缩小不会糊。
- **子窗不继承主窗的图标**：`WM_SETICON` 设在具体 HWND 上，不在窗口类上。`Window::icon`
  要每个窗口写一次。
- **exe 资源是另一条路，与本 API 互补**。Windows 的窗口类会从可执行文件资源里加载图标
  （见 `platform/win32` 的 `register_window_class`：先按名字找打包工具注入的 `MAINICON`，
  再回退到 `.rc` 烙入的序号 1），那是一份**多尺寸 `.ico`**，每档都是原生分辨率。本仓库的
  示例两条都走：`build.rs` 在开 `--features example-icon`（默认关）时把 `assets/windui.ico` 嵌进 examples，`App::icon` 再设一次
  运行时图标——后者覆盖前者，但保证了 macOS 上 Dock 也有图标。`.ico` 里的档位就是上面
  那张表的并集（16/20/24/28/32/40/48/56/64/80 + 128/256）：少一档，那个缩放比下系统
  就得拉伸最近的一档。
  > 库本身**不会**把图标烙进下游应用：`cargo:rustc-link-arg` 只作用于本 package 里经过
  > 链接器的 target（examples/tests），而库产出的 rlib 不经链接器。
- **托盘图标**走 `Tray::icon_rgba(w, h, rgba)`，要的是具体位图，用 `brand_icon_at(size)`：
  `.icon_rgba(32, 32, brand_icon_at(32).rgba())`。托盘实际显示 16/20/24（随 DPI），
  从 32 缩下去——缩小不糊，故这里不必跟着做 DPI 自适应。
- 内置的 `brand_icon` 是**几何构造的原创路径，不取自任何字体**——字形轮廓受字体版权保护，
  随本 crate 的 MIT/Apache 双许可分发有风险。造型参数与生成器在 `scripts/gen_icon.py`，
  那里也是 `assets/windui.svg` / `.ico` 的唯一真相源。

### 系统托盘
```rust
// 勾选态与禁用态都绑 Signal<bool>，与 UI 控件同一套状态原语。
let notify_on = signal(true);
App::new("…", w, h).tray(
    Tray::new()
        .tooltip("后台运行中")
        .icon_rgba(16, 16, &rgba)            // 可选；默认用系统应用图标
        .on_left_click(|ctx| ctx.show_window())
        .on_double_click(|ctx| ctx.show_window())
        .menu(vec![
            TrayMenuItem::item("显示窗口", |ctx| ctx.show_window()),
            TrayMenuItem::separator(),       // 分隔线
            TrayMenuItem::check("启用通知", notify_on, move |ctx| { /* 翻转状态 */ }),  // 勾选项
            TrayMenuItem::item("弹个气泡", |ctx| ctx.notify("你好", "…")).enabled(notify_on),  // 灰显绑同一个信号
            TrayMenuItem::item("退出", |ctx| ctx.quit()),
        ]),
).content(ui).run();
```
- **右键菜单走原生 `TrackPopupMenu`**（真 OS 弹出，显示在托盘旁）；支持**勾选项**（`check` 绑 `Signal<bool>`，弹出时按当前值显示对勾）与**分隔线**。勾选态/禁用态都是**弹出时现读**，所以在别处改信号，下次右键就能看到。托盘构建器因此是 `!Send` 的——信号存储线程局部，`Tray` 只能留在建它的 UI 线程，跨线程搬运编译期即失败。
- 回调拿 `TrayCtx`：`show_window()` / `hide_window()` / `quit()` / `notify(title, body)`（气泡通知）。**拿不到窗口句柄**，理由同下文 `HotkeyCtx`：回调在平台层持有窗口状态借用期间执行，直接调 OS 窗口 API 会同步重入消息处理并造成 `&mut` 别名（`AGENTS.md` 铁律 6）。这几个方法只记录意图，由平台层在借用释放后执行。
- **通知点击回调**：`Tray::on_notification_click(|ctx, tag: Option<String>| ..)`。用户点击通知时以该通知的标签回调；标签由 `TrayHandle::notify_tagged(title, body, tag)` 给出（会话 id、任务 id 之类），普通 `notify` 发出的通知回调收到 `None`，空字符串标签原样回传为 `Some("")`。回调里与其它托盘回调一样只排意图（如 `ctx.open_window(..)`）。平台差异：Windows 点击气泡（`NIN_BALLOONUSERCLICK`），Shell 同一时间只有一条气泡，故只认**最近一条**通知的标签（气泡超时 / 被收起后清空，再点得到 `None`）。**Windows 上点击一条已被后续通知顶掉的旧通知（如操作中心残留项），回调拿到的是最新通知的标签**——调用方不应假定 tag 一定对应被点的那条，点击只应激活界面并尽力定位，不做破坏性动作；Linux 每条通知带 `default` action，监听 `ActionInvoked` 按通知 id 还原标签（最多记最近 64 条，`NotificationClosed` 时移除；监听线程因总线不可达退出时，下次发通知会重试），通知守护进程不支持 actions 或不存在时点击不回调、也不报错；macOS 目前不回调。
- 一个回调内可**按顺序调用多个**，逐条生效（如先 `notify(..)` 再 `show_window()`）。例外是 `quit()`：它之后的调用不再执行（窗口已销毁）。
- `quit()` 是应用的真实出口，刻意**不受 `hide_on_close()` 影响**。
- **Linux**：走 StatusNotifierItem（KDE 原生；GNOME 需 AppIndicator 扩展），菜单由宿主绘制；没有托盘宿主时不显示图标但程序照常运行，通知仍走 `org.freedesktop.Notifications`。用 `windui::platform::tray_supported()` 取托盘此刻是否可用（快照），用 `Tray::on_availability_changed(|ctx, up| ..)` 订阅之后的上下线（Linux 才会触发，Windows / macOS 恒可用、永不触发；初始状态不触发）；托盘宿主晚于应用启动或重启，图标会自动重新登记。细节与限制见 `docs/LINUX_PORTING.md` §7.1。
- 图标可 `.icon_rgba(w,h,&rgba)`（零依赖，从 RGBA 造 HICON），未设则用系统默认应用图标。窗口销毁时托盘自动清理。完整示例见 `examples/tray.rs`。
- **`Tray` 三件套是平台无关的**（定义在 `windui::platform::tray`，两平台共用同一份类型与语义）。此前它在 win32 与 macOS 各有一份完整副本，跨平台性只是「两边方法名恰好一样」的巧合——`TrayCtx` 一个累积意图、一个持有 `NSWindow` 立即调 OS。现在两个后端只负责执行 `TrayAction`。
- **回调可测**：`windui::testing::run_with_tray_ctx(item)` 借一个受控 `TrayCtx` 跑菜单项回调，返回它请求的 `Vec<TrayAction>`；`run_with_tray_ctx_fn(f)` 用于 `on_left_click` 这类直接持有的闭包。见 [9.2](#92-测试收-eventctx-的回调)。
- **提示文字可在运行期改**：`Tray` 是构造器，`App::tray(..)` 之后就被消费掉了，而提示往往
  要随应用状态变——「Ctrl+Alt+D 查询」这句话，用户改了热键之后就成了假话。用
  `App::tray_handle()` 取句柄（`&mut self`，须在 `content` / `run` 之前取，同 `theme_handle`）：

  ```rust
  let mut app = App::new("查词", 480, 360).tray(Tray::new().tooltip("Ctrl+Alt+D 查询"));
  let tray = app.tray_handle();                     // TrayHandle 是 Clone
  let ui = Element::button("换热键").on_click(move |_| {
      tray.set_tooltip("Ctrl+Alt+F 查询");           // 立即生效，无需重建托盘
  });
  app.content(ui).run();
  ```

  与 `ThemeHandle` / `HotkeyHandle` 同一条路子：句柄只**排队意图**，平台层在事件分发之后
  落地（`Shell_NotifyIcon` 会跨线程发消息并泵入站消息，在借用里直接调即触发铁律 6）。
  没装托盘时意图被**丢弃**而不是攒着——一个没有托盘的应用改托盘提示是调用方的错，攒起来
  只会让它在某天真装了托盘时突然生效，那更难查。两平台均已实现（macOS 走状态栏按钮的
  `toolTip`）。
- **从应用状态弹通知**：`tray.notify("同步完成", "已上传 3 个文件")`，与托盘菜单回调里的
  `TrayCtx::notify` 是同一条平台实现，只是不必先有一次托盘交互（后台任务完成、同步失败这类
  场景）。排队与丢弃规则同 `set_tooltip`：没装托盘（未调 `App::tray`）时丢弃；Linux 上装了托盘配置即可发送，即使桌面没有托盘宿主，通知也照常走 `org.freedesktop.Notifications`。
- **换图标**：`tray.set_icon_rgba(w, h, &rgba)`（像素口径同 `Tray::icon_rgba`），把状态挂在
  图标上——录制中把圆点变红、同步出错打个角标，提示文字要悬停才看得见。排队与丢弃规则同
  上；尺寸为 0 或 `rgba.len() != w*h*4` 时这次改动被丢弃（打一行警告），图标保持原样。Windows 上 shell
  重启（explorer 崩溃 / 重启）后按**新**图标恢复。
- **显隐图标**：`tray.set_visible(false)` 把托盘图标从通知区 / 菜单栏彻底移除（不留空白槽），
  `true` 恢复；图标、提示、菜单与回调全部保留，反复调用幂等。适合只在后台工作时才露出托盘的常驻
  工具。排队与丢弃规则同上。Windows（`NIS_HIDDEN`）、macOS（`NSStatusItem.isVisible`）与
  Linux（SNI 无 hidden 状态，隐藏 = 释放托盘项的总线服务名，托盘宿主随之移除图标；显示 = 重新
  占名并登记）均已实现。shell / 托盘宿主重启后按**当前**显隐恢复，隐藏态不会闪出图标。
- **启动即隐藏**：`Tray::new().initially_hidden(true)` 让 `NIM_ADD` 直接带 `NIS_HIDDEN`，图标
  从登记那一刻起就不在通知区——适合「前台不露托盘、进入后台才显示」的应用。不必自己延迟到首帧
  再补发 `set_visible(false)`：那段窗口里图标可能已经露出，Shell 也可能拒绝补发。运行期仍用
  `tray.set_visible(true/false)` 切换，shell 重启按**当前**显隐恢复。默认 `false`（启动即显示），
  不影响既有调用方。Linux 上隐藏启动即不占服务名、不向托盘宿主登记；macOS 目前忽略此配置。
- **从外部请求退出**：`tray.quit()`。零窗口常驻模式下退出原本只能经托盘回调里的
  `TrayCtx::quit()`；守护进程收到外部关闭请求（IPC 关闭命令、SIGTERM 转发）时用它让
  `run_resident()` 正常返回 `true`，Drop 清理照常执行、托盘图标被移除（Windows 不留幽灵图标）。
  走与 `TrayCtx::quit()` 完全相同的退出路径（销毁全部窗口、绕过 `hide_on_close`），排在它之后的托盘意图被丢弃；
  没装托盘时同样生效。**只能在 UI 线程调用**（`TrayHandle` 是 `!Send`）：后台线程用 `App::channel`
  把消息送回，在 channel 回调里调 `handle.quit()`——回调跑在 UI 线程。完整写法见 `examples/resident.rs`
  （`RESIDENT_QUIT_AFTER=5` 演示）。

### 全局热键与启动即隐藏

常驻后台小工具的骨架：启动不显示窗口，靠热键随时唤起。

```rust
App::new("查词", 480, 360)
    .tray(Tray::new().on_left_click(|ctx| ctx.show_window()))
    .start_hidden()                                   // 启动不显示窗口，无闪烁
    .hide_on_close()                                  // ESC / × 隐藏而非退出
    .hotkey(Hotkey::new(Key::Char('D')).ctrl().alt(), |ctx| ctx.show_window())
    .hotkey(Hotkey::new(Key::Char('H')).ctrl().alt(), |ctx| ctx.hide_window())
    .content(ui)
    .run();
```

- **全局**：应用无焦点、窗口隐藏时亦可触发。消息由系统投递到窗口队列，**事件驱动不轮询**，空闲仍是零 CPU。
- 修饰键链式声明：`.ctrl()` / `.alt()` / `.shift()` / `.meta()`（`meta` = Win 键 / macOS Command 键）。键位复用 `Key`：`Key::Char('D')`、`Key::Escape` 等；非 ASCII 字符无稳定虚拟键映射，不可作热键。
- **注册可能失败且不报错**：热键是全局独占资源，组合被其他程序占用时系统会拒绝，该热键静默失效，其余热键与应用不受影响——为一个热键冲突让整个应用起不来是不可接受的。
- 回调拿 `HotkeyCtx`，**只有 `show_window()` / `hide_window()`，拿不到窗口句柄**。这是刻意的：回调在平台层持有窗口状态借用期间执行，直接调 OS 窗口 API 会同步重入消息处理并造成 `&mut` 别名（见 `AGENTS.md` 铁律 6）。窗口操作降级为「意图」由平台层在借用释放后执行。
- 控件回调里用 `EventCtx::show_window()` / `hide_window()`（与 `request_close()` 不同：隐藏只改可见性，关闭会销毁窗口并结束消息循环）。
- **操作别的窗口**：上面这些都只作用于回调所在的窗口。迷你条上的按钮要唤出主窗、托盘回调要把某个单例窗置顶，用 `windui::event::request_window_op(target, op)`——`target` 是 `WindowTarget::Main` 或 `WindowTarget::Single(key)`，`op` 是任一 `WindowOp`（`Show` / `Hide` / `Minimize` / `SetAlwaysOnTop(true)` …）。界面线程上的任何回调里都可调，不需要上下文对象；请求在本轮回调收尾时落地，排在同一轮的关窗、开窗之后，目标不存在时静默忽略。手里没有上下文对象时关单例窗用 `windui::event::close_window(key)`（与 `ctx.close_window(key)` 同一条队列）。
  ```rust
  use windui::event::{request_window_op, WindowOp, WindowTarget};
  Element::button("展开").on_click(|_| request_window_op(WindowTarget::Main, WindowOp::Show))
  ```
- **一个热键切换显隐**（常驻工具的常见形态：露着就收起、藏着就唤起）读 `WindowState::visible`：

  ```rust
  .hotkey(Hotkey::new(Key::Char('D')).ctrl().alt(), |ctx| {
      if windui::event::window_state().visible { ctx.hide_window() } else { ctx.show_window() }
  })
  ```

  别自建一个「现在露着没有」的布尔：隐藏可能发生在框架内部（ESC 关窗、`hide_on_close()`、
  托盘菜单），应用侧跟不住，自建标志迟早对不上，那时热键就变成「按一下没反应，再按一下才
  对」。快照在热键派发**之前**刷新，故这里读到的一定是新鲜的——全局热键是唯一能在窗口隐藏、
  毫无消息往来时抵达的输入，其余路径都以窗口可见为前提。读不到状态时按**可见**处理：
  反方向的失败模式是去「显示」一个本就显示着的窗口，按下去毫无反应，更难查。
- `hide_on_close()` 把 **ESC 与标题栏 ×** 都转为隐藏（ESC 一支受 `escape_closes_window` 约束，设为 `false` 时 ESC 不再隐藏窗口）。它**优先级低于既有拦截链**：先收锚定浮层 → 关最顶层对话框 → 再问 `on_close_request` → 拦截器放行后才轮到它决定关还是隐。故「有未保存数据时弹提示」与「关闭即隐藏」可并存。真正的退出留给托盘菜单的 `ctx.quit()`。拦截器收 `EventCtx`（`on_close_request(|ctx| -> bool)`），弹确认框的正确形状见 §8.7。
- `escape_closes_window(false)`（`App` 与 `Window` 都有）：ESC 没有浮层 / 对话框可收时**不关窗**，默认 `true`。单主窗应用默认「按一下 ESC 就退出」，设为 `false` 后 ESC 仍逐层收浮层、关对话框，只是不再触碰窗口，也不去问 `on_close_request`；点 × 与 `ctx.request_close()` 不受影响。
- `start_hidden()` / `hide_on_close()` 须配合托盘或热键——否则窗口隐藏后永远无法唤起，debug 期对此 panic。

> **平台**：Windows 走 `RegisterHotKey`，macOS 走 Carbon `RegisterEventHotKey`，Linux 走 X11 根窗口 `GrabKey`（Wayland 会话经 XWayland 时只在本程序有焦点时生效，协议所限）——三者都**不需要用户授权**，语义一致（全局生效、组合被占用则该热键静默失效、运行期可改绑与启停）。macOS 上另两条路（`CGEventTap`、`NSEvent` 全局监听）都要用户在「系统设置 → 隐私与安全性 → 辅助功能」手动授权，且后者只能监听不能拦截，故不采用。
>
> **原生 Wayland 后端**（`WINDUI_BACKEND=wayland`）协议刻意不让应用抓全局按键，热键改走 xdg-desktop-portal 的 **GlobalShortcuts**（GNOME 48+、KDE 5.27+；sway 等不支持的桌面上热键不注册、stderr 说明原因）。与另几个平台有四处不同，写常驻工具时要照顾到：
>
> 1. **要有应用标识与 `.desktop`**：门户凭 `App::app_id("io.github.me.App")` 认应用，且要求系统里装有同名的 `io.github.me.App.desktop`，缺了直接拒绝（不设 `app_id` 时用可执行文件名找）。正式发行由安装包装 `.desktop`；免安装运行或开发期可链 `App::install_desktop_entry()`，找不到时在 `~/.local/share/applications/` 补一个最小的（`NoDisplay`，不进菜单；设了 `App::icon` 时连图标一起写；别人装的不碰，windui 自己写的随内容更新）。
> 2. **首次要用户批准**：第一次运行桌面弹框列出各热键，说明文字来自 `App::hotkey_named(说明, 组合, 回调)` / `hotkey_handle_named`（不给时显示组合文字）。批准后桌面记住，以后启动不再问；用户点取消则本次没有任何热键，下次启动再问。
> 3. **组合归用户**：代码里写的组合只是建议，最终以用户在框里 / 系统设置里选的为准；桌面自己的快捷键优先（例如 Ubuntu 的 Ctrl+Alt+D 是「显示桌面」，同名热键收不到）。`HotkeyHandle::set` 改不了组合（打印一行提示），`set_enabled(false)` 只是不再调用回调。界面上别把组合写死成文字。
> 4. **注册顺序即身份**：门户按注册顺序给热键编号（`hotkey-0`、`hotkey-1`…）记住用户的选择，调整顺序会让保存的组合对错热键，新增热键请加在末尾。
>
> 热键唤起已显示的窗口时，门户随按键给的激活令牌用于换焦点，窗口被别的窗口盖住也能提到前台。没有 GlobalShortcuts 的桌面上的兜底：让用户在桌面设置里把快捷键绑到「`你的应用 --toggle`」这样的命令，应用开 `App::single_instance`——第二次启动的进程把 argv 转给运行中的实例后退出，回调里按参数唤起 / 隐藏窗口即可（回调不收 ctx，变通见 §8.7）。

完整示例见 `examples/hotkey.rs`。

### 零窗口常驻（托盘服务）

上面那套（`start_hidden` + `hide_on_close`）仍然留着**一个隐藏的主窗**。窗口只要显示过一次，
软件光栅为它按**物理**像素留的约 2.5 份全屏 RGBA 缓冲就一直挂着——用户看不见的窗口，内存照付。
真正的「常驻服务」形态用 `App::resident` + `run_resident()`：进程里**没有窗口**，界面由托盘或
热键回调按需建出，关掉即销毁，渲染资源随之归还。

```rust
fn main_window() -> WindowRequest {                    // 窗口配置提成函数，四处共用
    Window::new("清风词典", 480, 360)
        .single("main")                                // 已开着就激活它，不再开第二个
        .on_shortcut(|ctx, ev| match ev.key {          // 快捷键挂窗口：这里没有主窗可挂
            Key::Char('L') if ev.ctrl && ev.pressed => { ctx.focus_main_input(); true }
            _ => false,
        })
        .content(|| Element::col().fill())
}

let mut app = App::resident("清风词典")                // 不收窗口尺寸：它不建窗口
    .tray(Tray::new().tooltip("清风词典").menu(vec![
        TrayMenuItem::item("打开窗口", |ctx| ctx.open_window(main_window())),
        TrayMenuItem::item("退出", |ctx| ctx.quit()),   // 零窗口时唯一的出口
    ]))
    // 热键**切换**：开着就收起（= 关掉，资源随之归还），否则唤出
    .hotkey(Hotkey::new(Key::Char('D')).ctrl().alt(), |ctx| {
        if window_open("main") { ctx.close_window("main"); } else { ctx.open_window(main_window()); }
    })
    .screenshot_window(main_window())                  // 离屏截图的对象：否则只有空图
    .screenshot_from_args();
if !launched_for_tray {                                // 开机自启不弹窗，双击图标才开
    app = app.start_window(main_window());
}
let started = app.run_resident();   // false = 没能启动（无 X 显示 / macOS 未实现 / 缺入口）或显示连接丢失；启动前可用 platform::resident_available() 探测
```

由另一个 GUI 框架拥有托盘时，`App::channel` 的**存活发送端**也可作为常驻入口：

```rust
let mut app = App::resident("外部托盘的原生面板");
let quit = app.tray_handle(); // 不创建托盘；仅借用应用级退出队列
let sender = app.channel(move |ctx, show: bool| {
    if show {
        ctx.open_window(Window::new("用量", 440, 320)
            .single("usage").skip_taskbar(true).activate_on_show(false)
            .content(|| Element::label("订阅用量")));
    } else { quit.quit(); }
});
// 把 sender 交给外部宿主；宿主保持发送端存活，退出时发送 false。
let background = sender.clone();
std::thread::spawn(move || { let _ = background.send(false); });
app.run_resident();
drop(sender); // 保持至少一个发送端存活到消息循环结束
```

常驻应用关掉最后一个窗口后，Windows 的 D2D / DWrite 设备链仍会留着；在 UI 线程调用
`platform::release_shared_device_if_idle()` 可在零窗口时释放它（返回是否真的释放，仍有窗口时为 `false`），
下次开窗惰性重建。其它平台恒返回 `false`。

发送端全部提前丢弃时，启动检查仍拒绝无入口的常驻应用。运行期间宿主应先发退出消息再丢弃发送端；
通道断开不会自动结束其他窗口或应用服务。通道回调中 `ctx.close_window("usage")`
可收起指定单例原生窗口，遵循关闭决策链，不存在时无操作（macOS 暂未实现按键关闭，此调用无效）。`activate_on_show(false)` 仅在 Windows 生效，
首次显示和同键单例重新显示均不抢键盘焦点；默认 `true` 保持原有激活行为。

- `TrayCtx::open_window` / `HotkeyCtx::open_window` 与控件里的 `EventCtx::open_window` 收同一个
  `WindowRequest`、走同一条延后建窗管线：回调**只排队意图**，平台在借用释放后才真正建窗（铁律 6）。
- 常驻模式下 `show_window()` / `hide_window()` 无效（没有主窗可显隐），`content()` / `bg()` /
  `on_show()` / `on_shortcut()` 这些面向主窗的配置同样不生效——窗口的这些行为写在各自的
  `Window` 上（快捷键就是 `Window::on_shortcut`，**那是这个模式下唯一的一份**；挂错地方的
  表现是「界面正常，所有 Ctrl+X 静默失灵」）。
- **显隐的替代是「开 / 关」**：`window_open(key)` 查那个单例窗口开着没有（读平台的窗口
  登记表，任何时机都成立），`ctx.close_window(key)` 把它关掉（投 `WM_CLOSE`，走完整关闭
  决策链）。别用 `window_state().visible` 判分支——零窗口时它恒为 `UNKNOWN` 的 `true`，
  照搬会恒走收起那一侧、按下去毫无反应。
  > ⚠️ **同一个回调里对同一个键既关又开不成立**：关窗是投递、开窗是即时，那一刻旧窗口还
  > 在登记表里，于是开窗命中 `Window::single` 的去重、退化成激活那个正在关闭的窗口，随后
  > 它被关掉——净结果一个窗口都没有。要重开请分两次回调，或用不同的键（撞上时会打一行提示）。
  > 控件回调里同样可用 `EventCtx::close_window(key)` 关**别的**单例窗（Windows / Linux；
  > macOS 暂未实现）。
- **`App::start_window(req)`**：常驻是「启动后桌面上什么都没有」，而那只对**开机自启**成立
  ——用户刚双击了图标却什么都不出现是故障。判据在应用手里（通常是命令行开关），故它是一个
  按需调用的构建项：请求走托盘/热键那条同样的队列，平台在进消息循环之前建出来。
- **`App::screenshot_window(req)`**：截屏取的是主窗的配置与控件树，而常驻应用两样都没有，
  不指明只会得到一张**空图**。传的就是托盘/热键 `open_window` 用的那一份 `Window`——请出自
  同一个工厂函数，否则截图验的不是用户看到的那个界面。没给它但给了 `start_window` 时退而
  用后者；两个都没有会打一行提示，而不是默默交出空图。
- 退出可用托盘的 `ctx.quit()`，也可在应用级回调中调用 `TrayHandle::quit()`。
  无托盘、热键与存活通道发送端时拒绝启动（debug 先 panic）。
- 空闲仍是零 CPU：零窗口时消息循环纯阻塞在 `GetMessage`，不参与帧配速。
- **仅 Windows**。macOS 与 Linux 尚未实现，调用会打印一行错误并退出，不会悄悄退化成开一个窗口。

实测（100% 缩放，`PrivateMemorySize64`）：常驻示例零窗口 **1.8 MB**，开一个 460×260 窗口
4.8 MB，关掉后回到 **2.7 MB**；作为对照，`examples/hotkey.rs`（420×300，`hide_on_close`）
唤起过一次再关闭仍是 **4.8 MB**——那份缓冲不会还回来。

完整示例见 `examples/resident.rs`。

### 无标题栏窗口（自定义标题栏）
```rust
let title_bar = Element::row().width_match().height(36).cross(Align::Stretch)
    .bg_role(Role::SurfaceInverse)                   // 反色条块：亮色主题深底、暗色主题浅底
    .window_drag()                                   // 整条可拖（落在按钮上不拖）
    .child(Element::label("  我的应用").fg_role(Role::OnSurfaceInverse).weight(1.0))
    .child(Element::window_button(WindowButtonKind::Minimize).fg_role(Role::OnSurfaceInverse))
    .child(Element::window_button(WindowButtonKind::Maximize).fg_role(Role::OnSurfaceInverse))
    .child(Element::window_button(WindowButtonKind::Close).fg_role(Role::OnSurfaceInverse));
App::new("…", w, h).frameless().content(Element::col().fill().child(title_bar).child(body.weight(1.0))).run();
```
- `App::frameless()` 去掉系统标题栏，客户区铺满整窗，**保留 Aero 吸附/缩放/投影**（WM_NCCALCSIZE + WS_THICKFRAME + DwmExtendFrameIntoClientArea）。
- `Element::window_drag()` 标记拖动区（自定义标题栏）：命中非交互区拖窗、命中可聚焦控件（按钮/输入）则不拖、交控件处理。
  判定**沿父链自内向外，先遇到谁听谁**：可聚焦节点算交互控件、`window_drag` 算拖动区。故拖动区里放 `.clickable()` 容器是安全的——容器内的文字、图标一并算交互区（这些子节点自己不可聚焦，只看落定节点的话会被判成拖窗，表现为"只有文字周围的空隙能点"）。反过来，可聚焦容器里再嵌一条 `window_drag` 也成立：内层更具体，拖动区赢。
- `Element::window_button(WindowButtonKind::{Minimize,Maximize,Close})`：自绘标准图标 + hover/press（关闭键 hover 转红）；窗口已最大化时最大化键自动画成「还原」图标（读 `event::window_state()`；Windows、Linux 两个后端生效，macOS 不推送窗口状态、恒为方框，见 §11 平台表）；图标色取 `.fg()`（深色标题栏用 `.fg(WHITE)`）。点击调 `EventCtx::minimize()/toggle_maximize()/request_close()`——关闭键与系统 × 同走关闭决策链，`on_close_request` 一样拦得住（见 §8.7）。
- **全包式（按钮吃满整条标题栏、关闭键落在窗口圆角上）** 是系统标题栏的样子，也是所有示例的做法。两个条件都由布局决定，不必改控件：
  - 标题栏 row 写 `cross(Align::Stretch)`。控件 `measure` 报的是 32 高（近 Windows 默认），`Align::Center` 会让它照此高度浮在条中间，只有 Stretch 才用容器高度覆盖它。
  - **内边距挂在左侧内容的子容器上，不要挂在标题栏 row 上**。挂 row 上是四周一起缩，最右那枚按钮被推离窗口边，圆角处露出一块标题栏底色。左侧内容记得在自己那层重新 `cross(Align::Center)`，否则 logo 与文字会被 Stretch 拉变形。
  - 关闭键的 hover 红底照旧按**方角**画：Win11 上窗口显式声明了 `DWMWCP_ROUND`，合成期由 DWM 裁角。自己再画一遍圆角会与系统半径对不齐，且 `--screenshot` 读的是客户区、根本截不到圆角，验不出来。
- **拖动区右键弹出窗口系统菜单**（还原 / 最小化 / 最大化 / 关闭），按窗口当前状态与能力自动置灰——已最大化时「最大化」灰、「还原」亮；`resizable(false)` 的对话框式窗口两者皆灰。**默认开启，零代码**；`App::system_menu(false)` / `Window::system_menu(false)` 关掉。
  项数恒为五（含分隔线）、只改可用性，与 Windows 系统菜单一致：项数固定，「第三行是最大化」这种肌肉记忆才成立。
  「关闭」走 `request_close()`，与自绘 × 同一条关闭决策链，`on_close_request` 一样拦得住——右键菜单不是绕过守卫的后门。
  要在系统菜单基础上**加自己的项**，在拖动区节点上写 `on_context_menu` 并拼进 `windui::event::system_menu_items()`（用户菜单存在时宿主不再插手）：
  ```rust
  Element::row().window_drag().on_context_menu(|| {
      let mut items = windui::event::system_menu_items();
      items.push(MenuItem::separator());
      items.push(MenuItem::run("关于…", |ctx| ctx.toast("v0.1"), false));
      items
  })
  ```
  **Windows 与 Linux**（见 §11 平台表）：macOS 系统没有这个习惯，且平台层尚未推送窗口状态，故在 macOS 上默认接管不生效（`system_menu(true)` 也不生效）；`window_state()` 与 `system_menu_items()` 两个 API 仍可用。
- 想问窗口现在什么状态、能不能最大化，用 `EventCtx::window_state()`（或拿不到 `ctx` 时用自由函数 `windui::event::window_state()`，如菜单构建器里）；配套的窗口操作是 `ctx.minimize()` / `maximize()` / `restore()` / `toggle_maximize()` / `toggle_fullscreen()`——按钮用 toggle，「最大化」「还原」两个并列菜单项用后两个。
- **全屏**：`ctx.toggle_fullscreen()` 覆盖所在显示器、隐藏标题栏与任务栏；`window_state().fullscreen` 读当前是否全屏。`ctx.restore()` 在全屏中等价于退出全屏，退出后回到进入前的位置、大小与最大化状态（Windows 换 `WS_POPUP` 并保存 placement，X11 走 EWMH `_NET_WM_STATE_FULLSCREEN`，Wayland 用 `xdg_toplevel.set_fullscreen`，macOS 用 `toggleFullScreen:` 进入独立 Space、带系统动画）。macOS 不向回调推送窗口状态（见上），那里 `fullscreen` 要用 `main_window_state()` 读。窗口操作（含 `toggle_fullscreen`）只登记意图，平台在回调返回后才落地，回调内的 `window_state()` 是开始时的快照、不会变；要即刻仲裁读 `main_window_state()`。示例见 `examples/fullscreen.rs`。
  快照纪律：`window_state()` 仅事件回调 / 菜单构建 / `paint` 期间为真值，**事件期外（`on_interval`、托盘 / 热键回调、显隐转换瞬间）读 `windui::event::main_window_state()`**——平台层同步查询，任何时机成立；无主窗（常驻模式）返回 `None`（诚实语义；常驻模式下判显隐请用 `window_open(key)`）。Linux 暂未实现（恒 `None`），平台表见 §11。
- 窗口四边/四角自动可缩放（平台在边缘 N px 内做缩放命中）。完整示例见 `examples/frameless.rs`。
- **Win10 / Linux 的 1px 外框**：Win10 的无边框窗口没有 DWM 画的边，Linux 无边框窗口也没有，windui 在
  四边自画 1px 外框（最大化时不画）。取色由 `App::window_outline(WindowOutline::…)`（子窗
  `Window::window_outline`）决定：默认 `Auto`——Win10 仿 Win11（失活 `#AAAAAA`、激活且系统开了「在标题栏
  和窗口边框上显示强调色」时取强调色），Linux 取主题的 `palette.border`；`Theme` 一律取主题的
  `palette.border`（换主题当帧跟上）；`Color(c)` 固定色；`Off` 不画（比如窗口贴着任务栏、外框压在接缝上
  像两根线）。Win11 与 macOS 的边框是系统画的，不受影响。
- **窗口圆角跟随系统**：Win11 上显式声明 `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND`，与系统其余窗口一致。显式声明而非依赖 DWM 默认策略——自定义 `WM_NCCALCSIZE` 之后默认行为是否仍成立并无明确保证。Win10 上 DWM 不认识该属性、返回错误码，windui 忽略该错误，故无需版本判断。圆角半径由系统决定。macOS 上 AppKit 对 `FullSizeContentView` 窗口自动保持圆角，无需额外处理。

### 渲染后端选择
```rust
App::new("…", w, h).renderer(Renderer::Auto).content(ui).run();
```

两平台各有一条可 opt-in 的 GPU 路径，`Renderer` 的三档语义相同（下表），差别只在后端实现：
Windows 走 **Direct2D**（feature `d2d`，默认**开**），macOS 走 **wgpu/Metal**（默认**编入**，
无需任何 feature 开关）。默认渲染器是 `Renderer::Software`，即不显式调 `.renderer(..)` 时
两平台都走软光栅——**「后端编进来了」与「默认用它」是两件事**。

| 变体 | 行为 | 用途 |
|---|---|---|
| `Renderer::Auto` | GPU 优先，设备建不起来自动回退软光栅 | 发布给最终用户 |
| `Renderer::Software`（**默认**） | 强制软光栅 | 内存敏感场景 |
| `Renderer::Gpu` | 强制 GPU，拿不到就**报错终止** | 测试与排障 |

- GPU 走 **Direct2D**：几何/渐变/阴影/文字光栅交给 GPU，大窗口多控件时省下软光栅的逐像素填色开销。
- 文字两条路都是 **DirectWrite**，字体与字重一致。区别在于 GPU 路径由 D2D 直接完成 ClearType 的子像素混合，而软后端得自己把三通道覆盖率压进单通道 alpha——GPU 是 Windows 上更正统的那条路。
- `Gpu` 之所以报错而非回退：它的用途就是"拿不到 GPU 要告诉我"。静默换一条路会让基于它的验证失去意义——两张软渲染的截图看起来当然一致。要自动回退请用 `Auto`。
- `Auto` 的回退条件：RDP 远程会话（flip-model swapchain 在远程桌面不可用）、无可用 GPU、设备创建失败。回退只在 stderr 留一行说明。
- 仅适用**不透明窗口**；透明/分层窗口仍走软渲染。
- 截图也能选后端：`--renderer gpu|software|auto`，于是同一个 example 可出软/硬两份图做比对。`--accelerated` 是等价于 `--renderer auto` 的旧写法，保留可用。
  对比示例：`cargo run --release --example settings -- --screenshot a.png --renderer software` 与 `--renderer gpu`。

上面 Direct2D 那几条（ClearType、RDP 回退、仅不透明窗口）是 **Windows 专属**的实现细节。

**问实际落成了哪条**：`Renderer` 是"想要什么"，`EventCtx::active_renderer()` 返回"落成了什么"
（`ActiveRenderer::Software` / `Direct2D` / `Metal`，带 `name()` 与 `is_gpu()`）。`Auto` 回退、
运行中设备丢失降级都会反映在这里，「关于」页要如实显示用它；框架版本号是常量 `windui::VERSION`。

```rust
Element::button("关于").on_click(move |ctx| {
    info.set(format!("windui {} · {}", windui::VERSION, ctx.active_renderer().name()));
});
```

**macOS 侧**：内容视图挂一张 `CAMetalLayer`，wgpu 从该 layer 建 surface，图元走 SDF 渲染器、
文字仍由 Core Text 光栅后交 GPU 合成（与软后端同一套字体与度量）。开启方式就是
`.renderer(Renderer::Auto)`，或 `--renderer gpu`——**不需要 `--features gpu`**，那个 feature
只对非 macOS 目标有意义（Windows 上用来跑 GPU 后端的离屏测试）。

- 依赖代价写在明处：macOS 目标无条件编入 wgpu 依赖树（编译 +1~2 分钟、二进制 +2~4MB），
  `--no-default-features` 也关不掉——那个开关管的是 svg/d2d。之所以这样，是 **Cargo 没有
  按 target 生效的默认 feature**：写进 `default` 会让 Windows 也跟着编一棵 wgpu 树。
- **运行期设备丢失会自动降级**：外接显示器热插拔、GPU 驱动复位、eGPU 拔出之后，窗口先
  尝试重建设备（最多 3 次），仍不行就把**这个窗口**切回软渲染继续出帧，stderr 留一行。
  窗口内容不会停住，进程不会崩——与 Windows 的 D2D 降级同语义。

实现细节与分阶段状态见 [`docs/gpu-cross-platform-design.md`](gpu-cross-platform-design.md)。

---

### 像素对齐（非整数缩放下的线与边）

125% / 150% / 175% 下，逻辑坐标乘出来常落在半个物理像素上，边会被抗锯齿铺成一实一虚两行。
框架默认把部分图元**吸到物理像素**上（`PixelSnap::Edges`），边界线因此是一条硬边：

| 图元 | 位置 | 线宽 |
|---|---|---|
| `fill_rect` / `fill_round_rect` | 吸 | — |
| `stroke_round_rect` / `stroke_round_rect_corners` | 吸 | 取整数物理像素 |
| `draw_line`（横 / 竖） | 横截面方向吸，两端不动 | 取整数物理像素 |
| `draw_line`（斜）、`draw_polyline`、`fill_polygon`、`fill_circle`、文字 | 不吸 | 原样（亚像素） |

线宽取整按**逻辑**线宽分两档：≤ 1 逻辑像素的发丝线（边框、分隔线）向下取整，150% / 175%
下都是 1 物理像素，与系统控件、浏览器的边框一致；更粗的笔画取最近的整数（`.5` 舍去），
如 125% 下 1.4 逻辑像素（1.75 物理）取 2。

**画图标时要留意**：一颗图标若混用上表两侧的图元（例如锁体 `stroke_round_rect` + 竖直锁梁
`draw_line` + 弧 `draw_polyline`），吸了的与没吸的线宽、位置会有细微差别。要笔画完全一致，
把整段绘制包进作用域关掉对齐：

```rust
use windui::render::{with_pixel_snap, PixelSnap};

with_pixel_snap(PixelSnap::Off, || {
    canvas.stroke_round_rect(x, y, w, h, r, 1.4, &paint);
    canvas.draw_line(lx, y0, lx, y1, 1.4, &paint);
    canvas.draw_polyline(&arc, 1.4, &paint);
});
```

`with_pixel_snap` 只作用于当前线程、可嵌套、退出（含 panic）即恢复。裁剪区不受这套策略管，始终按物理像素取整。全局策略用
`App::pixel_snap(..)` / `render::set_pixel_snap(..)`，环境变量 `WINDUI_PIXEL_SNAP=off` 可临时整体关闭
以便对比——但那会连矩形、分隔线的对齐一起关掉，局部需求请用作用域版本。

---

### 锚定浮层（下拉面板）

需要「浮在内容之上、点外面就收起」的临时界面（取色盘、日期选择、自定义下拉），用
`Element::popup` 把面板挂到触发器上：

```rust
let open = signal(false);
let panel = Element::col()
    .padding(12)
    .bg_role(Role::Surface)          // 面板必须自带背景，它压在任意内容之上
    .corner(10.0)
    .child(Element::label("浮层内容"));

Element::button("展开")
    .on_click(move |_| open.set(!open.get()))
    .popup(open, panel)
```

框架为浮层节点做三件普通子节点做不到的事：**脱离父容器布局流**（不占位、不撑大父容器）、
**在整棵树之后绘制且不受祖先 `clip_children` 裁剪**、**命中先于整棵树**。定位是「贴在触发器
正下方，下方装不下就翻到上方」，与下拉菜单同一口径。面板 `.width_match()` 即与触发器同宽
（浮层的「父」就是触发器），`.width(px)` 定宽，不设宽按内容测量。

轻量关闭由框架负责：在浮层**与触发器**之外按下、或按 ESC，都会把 `open` 置 false。
点在触发器自身上时框架不插手——那一下归你的 `on_click` toggle，否则会「先被关掉、再被打开」，
点了等于没点。

点在浮层外收起时，**默认这一击继续命中底下的控件**（一次操作既关面板、又按到下面的按钮）。
要「只收起、不误触」，在传给 `popup` 的面板上写 `.dismiss_swallows_click(true)`：这一击到此为止，
配对的抬起也一并吃掉（否则「抬起即激活」的开关、单选照样被触发）。

与 `Element::dialog` 的分工：对话框是**模态**的（铺满全窗、压暗背景、要求先处理完）；
浮层是**非模态**的，只借一小块地方，不拦其余交互。

### 无障碍（屏幕阅读器）

Windows 上的窗口默认就向 UI Automation 暴露一棵语义树，讲述人（Narrator）、NVDA 等屏幕阅读器
和 Inspect.exe 不需要应用做任何事就能读到。目前覆盖三种角色：

| 角色 | 来源 | 名称取自 |
|------|------|----------|
| `Window` | 窗口根节点 | 窗口标题 |
| `Text` | `label` 等文本控件 | 当前文案（绑信号的跟着变） |
| `Button` | `button` | 按钮文案 |

- **只投影、不另存**：每次查询都现取当前控件树，没有第二份状态要同步。隐藏子树不出现；
  `col` / `row` / `stack` 这类没有角色的容器被拍平，调整布局结构不会改变屏幕阅读器看到的树。
- **说明文字**：节点挂了 `.tooltip(..)` 时，它就是该节点的无障碍说明。
- **操作走正常事件路径**：屏幕阅读器的「聚焦」等同于用户把焦点移过去；「点击」（Invoke 模式）
  与在按钮上按回车走同一条路，`on_click` 恰好执行一次，禁用或隐藏的按钮会被拒绝。
- **跨平台查询**：`Tree::accessibility_snapshot()` 返回平台无关的 `AccessibilitySnapshot`，
  可用于测试断言界面语义。

自定义控件想进无障碍树，实现 `Widget` 的三个可选方法即可（都有默认实现，不实现就被拍平）：

```rust
impl Widget for MyToggle {
    fn accessibility_role(&self) -> Option<AccessibilityRole> {
        Some(AccessibilityRole::Button)
    }
    fn accessibility_name(&self) -> Option<String> {
        Some(self.label.clone())
    }
    fn accessibility_description(&self) -> Option<String> {
        None // 节点挂了 tooltip 时以 tooltip 为准
    }
    // ……其余方法照常
}
```

开着讲述人或 Inspect.exe 运行 `cargo run --example uia_smoke` 可以手动检查；这个示例本身
也会起一个子进程，用系统的 UIA 客户端把上面几条逐项验一遍。

## 6. 布局系统

### 6.1 容器与主轴
- `col` / `row` 是线性容器，沿**主轴**堆叠子节点；`stack` 层叠。
- `spacing(n)`：子节点间距。`cross(Align)`：交叉轴对齐。

### 6.2 尺寸
```rust
.width(px) / .height(px)        // 固定像素
.size(w, h)                     // = width + height
.width_match() / .height_match()// 撑满父容器对应轴
.fill()                         // = width_match + height_match
.weight(f)                      // 主轴按权重瓜分剩余空间（类似 flex-grow）
```
尺寸语义由 `Dimension` 表达（`Fixed` / `Match` / `Weight`）。`weight` 仅在线性容器主轴有意义。

> ⚠️ **陷阱一：横向占剩余空间用 `.weight(n)`，不要用 `.width_match()` / `.fill()`。**
> 在 `row` 里，`width_match` 的语义是"取父容器的宽"，它**不知道**兄弟节点已经占掉了多少——
> 侧栏 240px + 正文 `width_match` 会算出 240 + 全宽，直接溢出父宽。`weight` 才是"瓜分剩余"。
> 同理，`col` 里纵向占剩余高度也用 `weight`。
> ```rust
> Element::row().fill()
>     .child(sidebar.width(240))
>     .child(content.weight(1.0))   // ✅ 占掉侧栏之外的全部宽度
> //  .child(content.fill())        // ❌ 溢出：会再要一整个父宽
> ```
> 见 `examples/settings.rs` 的侧栏 + 正文布局。
>
> ⚠️ **陷阱二：`Label` 不要手写 `.height(N)`。**
> Label 的 `measure` 会在可用宽度内换行并算出实际内容高度，写死高度等于给它一个**上界**——
> 长文案、多行文案会被静默截断（不报错、不省略号，就是看不见）。想让标题在容器宽度内自动
> 换行，给宽度约束（`.width_match()` / `.weight(1.0)`）即可，高度交给它自己。
> 只有确定是单行短文本、且要与兄弟对齐基线时，固定高度才有意义。
>
> ⚠️ **陷阱三：拖动手柄不能是 `clickable()` 容器的后代。**
> `reorder_list` / `reorder_list_signal` 的手柄靠事件冒泡到列表控件；而 `clickable()` 容器
> 会消费 `Down`/`Up`，冒泡到它那里就断了，手柄直接拖不动。整行可点的列表请把手柄放进
> `stack` 里当**同级覆盖层**，与可点行并列而非嵌套。

### 6.3 间距
```rust
.padding(n) / .padding_xy(h, v)   // 内边距
.padding_edges(Insets::new(l, t, r, b))  // 四边各自指定
.margin(n)  / .margin_xy(h, v)    // 外边距
.align(Align)                     // 自身在父交叉轴的对齐
.align_xy(h, v)                   // 两轴分别对齐（仅 stack 有意义）
```
`Align`：`Start / Center / End / Stretch`。

- **`padding_edges` 存在的唯一理由是滚动条那一侧**：滚动条画在滚动容器的全矩形边缘，
  而内容排在 padding 内——想让正文不被滚动条压住就得单独给右侧加一档。用对称 padding 凑
  的话，左边会跟着白白缩进同样多。其余情形请用 `padding` / `padding_xy`，它们更短。
- **`align_xy` 是给 `stack` 用的**：`align` 一个参数同时管两轴，`End` 因此只能是右下角，
  表达不了「右上角」——对话框右上角那个关闭按钮就卡在这里。`.align_xy(Align::End,
  Align::Start)` 即右上。线性容器（`col` / `row`）只有交叉轴一个自由度，用 `align` 即可。

### 6.4 滚动与触摸
`Element::scroll()` 内的内容超出视口时可滚动。已内建：
- 鼠标滚轮、拖拽滚动条
- **触摸**：直接手指滑动、松手惯性滑行、撞界轻微回弹（见 DESIGN.md / 跨平台缝合）。遵守动效档位：
  `Reduced` 只滑行不回弹，`Off` 松手即停（macOS 触控板的动量由系统给，不受此影响）

第三方无需做任何事，把可滚内容放进 `scroll()` 即可。

**横向与双向**：`scroll_axis` 决定哪个方向可滚，默认 `ScrollAxis::Vertical`。

```rust
// 一行标签放不下就横向滚
let strip = Element::scroll()
    .scroll_axis(ScrollAxis::Horizontal)
    .width_match()
    .child(Element::row().spacing(8).children(tags));

// 大表格两个方向都滚
let sheet = Element::scroll()
    .scroll_axis(ScrollAxis::Both)
    .width_match()
    .height(300)
    .child(grid);
```

- **布局**：子节点仍纵向堆叠。可滚的方向上子节点按内容长度测量（`width_match` 视同
  `Wrap`，不会被压到视口宽）；只横向滚动时，`height_match()` 的子节点取视口高。
- **滚动条**：横条贴底，溢出时才出现，并为它让出高度——高度随内容的横向容器会自动加高
  一条滚动条的位置，不压内容。双向时两条在右下角互相让位，内容裁在两条滚动条以内。
- **滚轮**（与 Qt / GTK / WinUI 等桌面原生框架一致）：
  - 触控板横滑、倾斜滚轮（`PointerKind::HWheel`）和 **Shift+滚轮**滚横向；
  - 普通竖滚轮：容器能竖滚就竖滚；**只能横滚**（或双向但竖向不溢出）时转成横滚；
  - 任一方向滚到头就交给外层容器——竖向页面里嵌一条横条时，滚轮先把横条滚到头，
    之后接着滚页面。
- **触摸**：越过拖动阈值时按位移较大的一边锁定方向，此后整个手势（含松手惯性）只沿这一
  方向滚；横向拖动落在只竖滚的区域上不产生滚动。
- **焦点跟随**：Tab 到横向容器里视口外的控件时，容器横向滚过去。
- 自定义控件在 `on_event` 里可用 `ctx.scroll_metrics_x()` / `ctx.set_scroll_x(..)` /
  `ctx.scroll_by_x(..)` 读写横向偏移，与竖向的 `scroll_metrics` / `set_scroll` / `scroll_by` 对应。

**聊天 / 日志类视图**：三个修饰符挂在滚动容器（`Element::scroll()` 或 `list_signal`）上，示例见
`examples/chat_scroll.rs`。

```rust
Element::list_signal(msgs, |m| m.id, |m| bubble(m))
    .stick_to_bottom(true)        // 在底部时新内容进来自动跟随；翻看历史时不打断
    .preserve_on_prepend(true)    // 头部插入更早的行后，视图停在原来看的那一行
    .on_scroll_edge(move |_ctx, edge| {
        if edge == ScrollEdge::Top { /* 加载更早 */ }
    })
```

- `stick_to_bottom(on)`：首次布局滚到底；之后每次布局，若上一帧距底 ≤ 4 逻辑像素（"在底部"），
  内容变高后仍贴底，否则保持 `scroll_y`。用户翻回底部即恢复跟随。`scroll()` 与 `list_signal` 均可。
- `preserve_on_prepend(on)`：仅 `list_signal`。数据更新时记下第一个可见行（按键复用的节点），
  布局后把 `scroll_y` 调整到它在视口中的原位置；该行自身被重建或删除则不调整。两者同开时，
  在底部以跟随为准。
- `on_scroll_edge(f)`：到达顶部（`scroll_y == 0`）/ 底部（距底 ≤ 4px）触发一次 `ScrollEdge::Top / Bottom`；
  离开该边缘超过 16px 后重新武装。内容不足一屏不触发；初始就停在边缘不算"到达"。
  回调在布局后调用，请在回调里改信号（其 `EventCtx` 的 toast 等副作用不上交）。

**滚动位置绑定**：`scroll_position(Signal<i32>)` 把 `scroll_y` 双向绑到信号——容器侧变化
（滚轮 / 触摸平移 / 惯性 / 钳制 / `stick_to_bottom` 的改写）下一帧写回信号；外部写信号由
下一次布局的同步相位消费（arrange 钳制后生效）。多个容器绑同一个信号 = 等偏移联动
（同帧收敛）。

```rust
let pos = signal(0i32);
Element::list_signal(msgs, |m| m.id, |m| bubble(m))
    .scroll_position(pos)         // 读写滚动位置；读端随时 pos.get()
```

- 初始位置请**先 `set` 再 build**：首帧按「外部写入」消费，预设值生效；build 后才写的值
  同样在下一帧生效。
- 只支持纵向滚动容器（`scroll()` / `list_signal`），链到别的元素 debug 期 panic。
- 钳制不在绑定层做：外部写越界值本帧消费、arrange 钳回最大滚动量，下一帧写回真值
  （晚 1-2 帧对齐，无正确性问题）。
- 与 `stick_to_bottom` / `preserve_on_prepend` / `on_scroll_edge` 正交可同开：那些是容器
  自洽行为，绑定是容器↔应用的双向通道。外部写入视为用户位置——翻离底部后跟随不再
  自动接管。
- 绑定期间信号须保持存活（容器活着、信号被 `dispose` → 每次布局 panic）。
- 两个绑定容器在同一帧内都发生本地滚动（如同一条回调里滚动两个容器）时，按登记顺序
  取第一个写回信号——单信号等偏移语义下两者本就该同值，结果确定。
- Tree 侧还有 `Tree::set_scroll_offset` / `set_scroll_y` 等命令式入口：**不钳制、不标脏**，惯性通路用它。
  应用代码一般走绑定或 `ctx.scroll_by`；唯一推荐直接用它的场合是在 `Widget::on_update` 里逐帧推进
  （紧接着就是本帧布局，钳制与生效都在同一帧），见下面的滚轮缓动。

**滚轮缓动（配方）**：内建滚轮一格直接跳 48px，没有缓动，也没有开关。想要平滑过渡不必重写滚动容器，
在**内容外面包一层**自定义控件即可——滚轮事件从最深的节点往外冒泡，滚动容器内侧的控件先于内建逻辑收到它。
现成的控件在 `examples/common/smooth_wheel.rs`，可整份拷走；左右对比见 `examples/smooth_wheel.rs`：

```rust
Element::scroll().child(SmoothWheel::wrap(content))
```

自己写时照这几条来：

- **别给 `scroll()` 挂 `.widget()`**：那会顶掉内建控件（debug 期断言失败）。包在里面，不是换掉外面。
- **只消费要接管的那部分**，其余返回 `false` 交还内建逻辑：不是整格的增量（`delta % 120 != 0`，来自触控板与
  高精度滚轮，本身已连续，再缓动会发黏）、Shift+滚轮、已经滚到头（交给外层容器）。
- **在 `on_update` 里推进**（节点要 `.reactive()`）：它在布局之前跑，写入的偏移当帧生效；未走完就调
  `anim::request_relayout()` 要下一帧，走完即停，空闲仍是零 CPU。改走 `scroll_position` 信号也能滚，但
  容器侧的变化要到下一次布局才写回信号，而过渡期间信号一直是「刚被外部写过」，会盖掉同时进行的拖滚动条。
- **偏移是整数，过渡用 `f32`**：`Transition<f32>` 按时间算出绝对位置、写入时才取整，不用攒残差；按速度
  逐帧累加的写法才需要。
- **记住上次写入的值**，与容器现值不符就停下：那是用户在拖滚动条、触摸，或程序滚动了它。
- **途中反向从当前位置重新起步**，否则内容会先沿原方向走完剩下的行程；同向连滚才从目标累加。
- **容器开了 `stick_to_bottom` 时，离开底部的第一步要超过 4px**：距底 ≤ 4px 都算在底部，起步那一两像素
  会被跟随拽回去。
- 过渡标上 `.movement()`，减弱动效与关闭动效时自动一步到位。

边界：

- 指针停在滚动条或滚动容器自己的 `padding` 上时，事件不经过内侧控件，仍是内建的一格一跳。内边距请写在被包的内容上。
- 滚轮事件不带设备类型，只能按是否整格猜。Linux 的 X11 后端把触控板也报成整格，会一并缓动；macOS 的滚轮
  增量带系统加速，常常不是整格，多半仍走内建逻辑。要在这些平台上改判据，改 `on_event` 开头那一行。
- 只管竖向。`list_signal` 自己就是滚动容器、行由数据生成，套不进这一层；行数不多时可用
  `scroll()` 包 `host_signal` 代替。

### 6.5 动态列表（数据驱动的子树重建）

行数会变的列表——搜索结果、过滤后的任务、异步加载到的记录——**不要**在回调里手工增删节点。
windui 的做法是：把整份数据放进一个 `Signal<Vec<T>>`，UI 声明"这段子树由这个信号生成"，
然后每次变化只做一件事：`set` 新的 `Vec`。

```rust
use windui::prelude::*;

#[derive(Clone, PartialEq)]   // list_signal 靠 PartialEq 判断同一个键的数据变没变
struct Task { name: String, done: bool }

fn main() {
    let all = vec![
        Task { name: "修复登录崩溃".into(), done: false },
        Task { name: "撰写发布说明".into(), done: true },
    ];
    let hide_done = signal(false);
    let tasks = signal(all.clone());        // 视图数据信号

    let filter_btn = Element::button("隐藏已完成").on_click(move |_| {
        let hide = !hide_done.get();
        hide_done.set(hide);
        // 重算整份视图数据后整体写回——列表自己会跟上
        let mut v = all.clone();
        if hide { v.retain(|t| !t.done); }
        tasks.set(v);
    });

    let list = Element::list_signal(
        tasks,
        |t: &Task| t.name.clone(),          // key_fn：每条数据的唯一键
        |t: Task| Element::label(t.name).width_match().padding(8).animate_item(),
    );

    let ui = Element::col().fill().padding(16).spacing(10)
        .child(filter_btn)
        .child(list.weight(1.0));

    App::new("任务", 420, 400).content(ui).run();
}
```

**机制**：`list_signal` 建出的节点被标记为**响应式**（`Element::reactive()` 做的就是这个标记），
框架在每次 layout 之前，对所有已注册的响应式节点调一次 `Widget::on_update`。控件在那里比对
绑定信号的 `version()`（每次 `set`/`update` 自增）与自己缓存的版本号：不等就按 `key_fn`
比对新旧两批。所以你只需保证"信号里的 `Vec` 就是当前该显示的内容"，更新时机
不用管。

比对规则（keyed diff）：
- 键在、数据没变（`PartialEq` 相等）的行**原样保留节点**，只按新顺序重排——焦点、未提交的输入、
  控件内部状态都留着；
- 键在但数据变了的行用 `row_fn` 重建（这一行的临时状态随之丢失）；新键建新行；消失的键删行；
- 新数据里**键有重复**时退回整批重建（一个键对不上唯一的行）。传 `|_| ()` 也合法，两行以上时
  就是每次整批重建（只有零或一行时键不重复，照常比对）。
- **行外依赖不会随重新 `set` 刷新**：数据相等的行原样复用，所以 `row_fn` 在构建时读的外部状态
  （`if selected.get() == t.id { 高亮 }`、全局配置）不会因为 `data.set(data.get())` 重新求值。
  这类依赖要么放进 `T`，要么在行内绑信号（`bg_when`、`visible_signal`、文案传 `Signal<String>`）。
- 列表的子节点只能由数据生成：别在 `list_signal(..)` 后面再 `.child(..)`。

行上挂 `.animate_item()`（= `.transition(Presence::reveal()).animate_layout()`）即得列表项动效：
新增的行淡入展开，删除的行淡出收起，重排时各行滑到新位置。删除时行先作为残影留在原处播离场
（不在数据里，点不到、拿不到焦点），播完才真正移除；播离场途中又加回来就地复活。首批行不播进场。
行上只挂了 `transition(..)` 也会在增删时播它，只挂 `animate_layout()` 则只有重排滑动。过渡要挂在
`row_fn` 返回的**根元素**上，挂在行内部的子元素上不算。增删动画期间每帧重排整个列表，几千行以内
没问题；行数再多用 `virtual_list`（它的行随滚动回收重建，不带这套动效）。

这一族 API 一览：

| API | 容器形态 | 用途 |
|---|---|---|
| `Element::list_signal(data, key_fn, row_fn)` | **滚动**容器 | 行数会变的长列表（按键复用行，可挂 `animate_item`） |
| `Element::host_signal(data, build_fn)` | 普通 `col` | 整段结构随状态重建（如列集随类别切换的表格） |
| `Element::reorder_list_signal(data, row_fn)` | `col` + 拖动手柄 | 顺序真相源在信号里的可拖拽排序列表 |
| `Element::dropdown_signal(options, selected)` | 下拉 | 选项列表异步到达 |
| `Element::label_signal(sig)` / `rich_signal(doc)` | 叶子 | 单个文本/文档跟随信号 |
| 文案参数直接传 `Signal<String>` | 任意文本控件 | 单条文案跟随状态（按钮/链接/徽章…，见 §5「动态文案」） |
| `Element::reactive()` | 任意 | 自定义控件手动接入（须自行实现 `on_update`） |

> **`list_signal` 还是 `host_signal`？** 前者内部是 `scroll`，按**无限高度**测量子元素——
> 如果重建出来的子树里有靠 `weight` 占剩余高度的东西（典型是表格正文），高度会崩塌成 0。
> 这种"内容自带滚动或不需要滚动"的场景用 `host_signal`，它是普通 `col`，`weight`/`fill`
> 能拿到确定高度。
>
> `reorder_list_signal` 的 `row_fn` 签名是 `Fn(T, Element) -> Element`：第二个参数是框架给的
> **拖动手柄**，你**必须**把它放进返回的元素树里，否则该行拖不动（另见 §6.2 陷阱三）。

完整可运行示例：`examples/dyn_list.rs`（排序 + 过滤）、`examples/fullshowcase.rs` 的排序页。

### 6.6 虚拟滚动（超长列表 / 超长表格）

§6.5 那一族把**每一行**都建成真实节点。行数一多，三条 O(N) 成本一条都躲不掉——建树、
每帧 measure/arrange、每帧 paint——而滚动一格就要全付一遍（滚动会触发重排）。实测 3 列
表格在 release 下的稳态重排：

| 行数 | | 节点数 | 建树 | 滚动时的重排/帧 |
|---|---|---|---|---|
| 1 000 | `table_custom` | 6 011 | 2.9ms | 0.58ms |
| 10 000 | `table_custom` | 60 011 | 31ms | **90ms** |
| 1 000 | `table_virtual` | 230 | 0.010ms | 0.079ms |
| 10 000 | `table_virtual` | 230 | 0.009ms | 0.083ms |
| 100 000 | `table_virtual` | 230 | 0.004ms | 0.075ms |

（Windows / release / DirectWrite 真实排版，滚动 200 帧取均值。）

两点值得留意：**成本不是随行数平滑劣化的**——1 000 行还很体面的 0.58ms，到 10 000 行就
成了 90ms（一格滚动都要等十几帧），中间那道坎有一半来自文字测量缓存被撑爆后反复清空。
而虚拟档的三行数字**彼此没有差别**，因为每帧真正参与布局的永远是视口里那二十来行。

`Element::virtual_list` / `Element::table_virtual` 只构建**视口内**的行，两端各插一个空
占位节点撑出未渲染部分的高度。十万行与一百行的每帧成本相同（实测 20µs 量级）。

```rust
use windui::prelude::*;

// 通用列表：row_fn 收到的是数据里的**真实下标**，可直接用于回调绑定
let items = signal((0..100_000usize).collect::<Vec<_>>());
Element::virtual_list(items, 34, |i, v| {
    Element::row().width_match().cross(Align::Center).padding_xy(12, 0)
        .child(Element::label(format!("第 {} 项 · {}", i + 1, v)).weight(1.0))
})
.height(400)          // 需置于限高容器内（返回的就是滚动容器本身）

// 表格：视觉与 Element::table 一致（固定表头 + 斑马纹 + 行悬停高亮）
let rows = signal(vec![vec!["a.txt".to_string(), "12".to_string()]]);
Element::table_virtual(vec![("名称", 3.0), ("大小", 1.0)], rows, TABLE_ROW_H).height(320)

// 行内交互与非虚拟表格是同一套；行里放按钮时行高要自己给够（TABLE_ROW_H 只够单行文本）
let rows2 = signal(vec![vec!["a.txt".to_string(), "12".to_string()]]);
Element::table_virtual(vec![("名称", 3.0), ("大小", 1.0)], rows2, 30 + 9 * 2 + 1)
    .actions("操作", 2.0, |row| {
        Element::button("删除").danger().outline().small()
            .on_click(move |ctx| ctx.toast_err(format!("删除第 {} 行", row + 1)))
    })
    .on_row_context_menu(|row| vec![MenuItem::run("编辑…", move |_ctx| { let _ = row; }, false)])
    .height(320)
```

**占位撑高**这一招的好处是核心层零改动：内容总高照常由 measure 算出，于是滚动钳制、
滚动条滑块的尺寸与位置、`scroll_into_view` 全部自动正确——没有一处需要知道"这个列表是
虚拟的"。

> **渲染多少行是按窗口高算的，不是按容器实际解析出的高度。** 决定渲染量的时机（响应式
> 相位）早于布局，那时读任何节点的几何拿到的都是上一帧的值——窗口最大化时它偏小（新视口
> 铺不满，底部留白，而 resize 只触发一次布局，没有"下一帧"来补），放进无限高父容器时它
> 偏大（"视口"收敛成整个内容高，十万行全建出来）。窗口高没有这两个毛病，且视口再大也不会
> 超过窗口。代价是视口远小于窗口时多渲染几行，几十微秒的事。
>
> 实际影响：**忘了给列表限高不会卡死**，只是列表会撑到整份数据的高度。

代价与限制如下，**动手前请逐条对照**：

| 限制 | 说明 |
|---|---|
| **行高必须固定** | 索引与像素偏移靠一次乘法互换。行元素会被强制设成 `row_height`，故占位高度与实际布局永远一致（不会出现滚动条与内容错位），但内容更高时会溢出到邻行。行里放控件（`actions`）或用 `cell_lines(2)` 时，`row_height` 要按 `控件高 + 9×2 + 1` 自己调大；`TABLE_ROW_H` 只够放单行文本。 |
| **Tab 焦点环只覆盖已渲染的行** | 焦点顺序遍历真实节点，未渲染的行不在环里，`scroll_into_view` 也够不着。行内放可聚焦控件时，键盘用户会在列表边界"掉出去"——需要全键盘可达就别用。 |
| **行的内部状态每次重建都会重置** | hover、补间动画这类挂在行控件里的临时状态，滚动跨行时会丢。选中态等必须由外部 `Signal` 承载。 |
| **与拖拽重排互斥** | `reorder_list` 依赖所有行同时存在并写绘制偏移。 |
| **不做内部排序** | 排序请在写入数据信号前自行完成。对超长表格，每次点表头全量重排本身就是须由调用方掌控的成本。 |

> **什么时候才该用它？** 几百行以内用 §6.5 的 `list_signal` 就好——它没有上面任何一条
> 限制。虚拟化的复杂度只在行数真的多起来时才划算。

完整可运行示例：`examples/virtual_list.rs`（十万行列表 + 一万行表格 + 行数骤变 +
行内按钮/徽章/双击/右键菜单）。**数据在后端**时见下一节。

---

### 6.7 服务端分页（数据在后端）

§6.6 的 `table_virtual` 要求**整份数据在本地**（`Signal<Vec<Vec<String>>>`）。分界线不在
"数据从哪来"——接口一次性拉回来放进信号，照样用 `table_virtual`——而在**整份数据在不在
本地内存**。十万行三列文本在本地是十几 MB，而本库的立身指标之一是约 3.6MB 常驻；数据
真在后端时用 `table_virtual_server`。

```text
总行数 200000  ← 滚动条按它撑高，第一帧就是对的
┌────────────────────────────────────────────┐
│ 段 0     段 1     段 2   …   段 1999        │  每段 100 行
│  ✗        ✓        ✓             ✗          │  ✓=已到货  ✗=画骨架灰条
└────────────────────────────────────────────┘
          └─视口─┘                             视口进到空洞就发一次请求
```

```rust
use windui::prelude::*;

// 总行数先给 0：行源会先发一次引导请求（0..chunk），应用在响应里连总数一起补上，
// 正是真实后端"首屏一次 COUNT + 第一页"的形状。已知总数就直接 RowSource::new(total)。
let src = RowSource::new(0);

Element::table_virtual_server(
    vec![("名称", 3.0), ("大小", 1.0)],
    src,
    TABLE_ROW_H,
    move |_ctx, req| {
        // 视口进到还没到货的段时调用一次。同一段不会重复问。
        let rows = backend.query(req.sort, req.rows.clone()); // ORDER BY … LIMIT … OFFSET …
        src.set_total(backend.count());
        src.fill(&req, rows);      // ← 带上 req，不只是起始下标
    },
)
.height(400)
```

**回填要带上收到的那个 `req`**，而不只是起始下标：它同时带着代次，排序在请求发出后变过
的话这次写入会被丢弃。异步取数最经典的一个 bug 就是慢响应盖掉新排序的数据——表现是
"排了序内容却是旧的"，且只在网络慢时偶发。

三条设计上的取舍，用之前值得知道：

| 取舍 | 怎么定的 | 影响到你 |
|---|---|---|
| **按固定分段拉取**（默认 100 行，`RowSource::chunk` 可改） | 视口的实际区间随滚动位置漂移，滚 3 像素就是一个新区间，既没法去重也没法缓存 | 后端拿到的就是 `LIMIT n OFFSET m×n`；同一段滚过去再滚回来不重复请求 |
| **缓存有上限**（默认 32 段 ≈ 3200 行，`RowSource::cache_segments` 可改） | 不淘汰的话，把十万行滚一遍就等于把整份数据搬进了内存 | 滚得够远时早先的段会被丢弃，滚回去要重拉。淘汰**绕开当前视口**覆盖的段 |
| **未到货的行画骨架灰条**（无动画） | 留白与"这一行本来就没内容"无从区分 | 流光动画要每帧重绘，会把「空闲零 CPU」写死，故刻意不做 |

**排序**：表头可点，排序状态就是 `src.sort()`。排序变化会**自动作废整份缓存**并按新排序
重新请求——这一步不交给应用，因为忘了它的表现是"行还在原位、内容按新序错位"，看着像
数据错乱，查不到排序头上。应用只需在回调里照 `req.sort` 取数。

**取数失败**：调 `src.retry(&req)` 把那一段标记回"未请求"，它会立刻被重新发出。不调的话
那一段会永远停在"在途"，骨架条再也不会变成数据，且不会有任何报错。

其余限制与 `table_virtual` 相同（行高固定、Tab 焦点环只覆盖已渲染的行、行内部临时状态
随重建重置）。行内修饰符也相同，见 §5 的适用矩阵。

完整可运行示例：`examples/virtual_table_server.rs`（二十万行 + 模拟慢后端 + 失败重试 +
排序 + 行内按钮）。

---

### 6.8 分页操作栏

`Element::pager(page, total_items, page_size, on_page)` —— 条目总数 + 当前页 + 首/上/下/末页
+ 跳转框。**独立控件，不绑定任何表格**：它只读写两个信号并在翻页时回调一次，谁来渲染那
一页是调用方的事，配 `table_sortable_server`、客户端切片、甚至卡片列表都行。

```text
共 1234 条                    «  ‹   第 3 / 103 页   ›  »   跳至 [ 37 ] [跳转]
```

```rust
use windui::prelude::*;

const PAGE_SIZE: usize = 12;
let page = signal(0usize);      // 0 基：offset = page * PAGE_SIZE
let total = signal(0usize);     // 条目总数，不是页数
let rows = signal(Vec::new());
let sort = signal(None);

Element::col()
    .child(
        Element::table_sortable_server(cols, rows, sort, move |_ctx, s| {
            sort.set(s);
            page.set(0);                  // 换排序回到第一页
            reload(rows, total, page, sort);
        })
        .weight(1.0),
    )
    .child(Element::pager(page, total, PAGE_SIZE, move |_ctx, _p| {
        // 页码栏已经把新页码写进 page 了，这里只管去取那一页
        reload(rows, total, page, sort);
    }))
```

几点：

- **页码 0 基**，`offset = page * page_size` 直接可用；界面上显示的、跳转框里填的都是
  1 基的人类页码，只在显示层换算。
- `total_items` 是**条目**总数，不是页数。它变了页码栏自动跟着变；**当前页若因此越界会
  自动钳到末页并触发一次 `on_page`**——换了筛选条件之后停在一个不存在的页上，界面会显示
  "第 100 / 4 页"配一张空表，而且怎么点都回不来。
- 边界上按钮**置灰而非隐藏**：位置不跳，也看得出"已经在第一页了"。
- `on_page` 只在页码**真的变了**时触发；点已经到底的"下一页"、或跳到当前页，都不会白发
  一次请求。
- 跳转框解析失败（空/非数字/0）时**原样留着不动**——把用户打错的字悄悄清掉，他就不知道
  自己错在哪了；成功后才清空。回车与点「跳转」等效。
- 需要总页数时用 `windui::ui::page_count(total_items, page_size)`（**至少返回 1**：0 条
  也是一页）。

**别和虚拟滚动叠着用。** 两者是并列的 UX：翻页适合"结果集要被逐条看过"，虚拟滚动
（§6.6 / §6.7）适合"翻着找"。给虚拟滚动的表格挂页码栏，"当前页"没有对应的视觉锚点，
滚一下页码就变，用户会以为自己点错了。

完整可运行示例：`examples/table_pager.rs`（1234 条 + 排序 + 筛选导致的页码钳回）。

---

### 6.9 可拖动分栏

```rust
let ratio = signal(0.5f32);                       // 第一栏占比；应用可持久化、可从外部改
Element::split(Axis::Horizontal, left_pane, right_pane, ratio).fill()
// 分隔条厚度与比例上下限：
Element::split_opts(Axis::Vertical, top, bottom, ratio, SplitOpts { thickness: 8, min: 0.2, max: 0.8 })
```

两栏经 `weight_when(move || ratio.get())` / `1.0 - ratio.get()` 读同一个信号，分隔条
（`SplitHandle`，光标 ↔ / ↕）拖动时改写它并请求重排——**拖动只重排、不重建子树**，
两侧放文件面板这种重量级内容也不会每帧重建。嵌套即多栏。分隔条颜色走 `Theme::split`
（静态细线回退 `palette.divider`，激活时回退 `palette.accent_text()`）。

底下的通用能力是 `Element::weight_when(f)`：线性容器子节点的**运行期权重**，与
`visible_when` 同一契约（纯函数、帧内值不变）。写入信号的一方要记得
`ctx.mark_layout_dirty()`——信号本身只保证重绘。

### 6.10 自由摆放（绝对定位）

`stack` 的直接子节点可以脱离九宫格对齐、按坐标落位（CSS `position: absolute`、Flutter `Positioned`）：

```rust
let card_h = signal(120);
Element::stack()
    .width_match()
    .child(Element::label("角标").place(16, 16))          // 只定位，尺寸照常
    .child(
        Element::col().bg(c).place_fn(move |avail| {      // 整个矩形由数据算出
            let w = (avail.w / 2 - 16).max(140);          // 右半幅，最窄 140
            Rect::new(avail.w - w, 24, w, card_h.get())   // 高度随信号
        }),
    )
```

- 坐标相对 stack 的**内容区**（扣过 padding）；设了摆放，`align` / `margin` 不再参与定位。层叠顺序
  即子节点顺序。
- stack 不设宽高时撑到包住所有子节点的右下角——放进 `scroll` 里，"内容总高"就是最低那块的底边。
- `place_fn` 在测量期调用（stack 被父容器测几遍就跑几遍，故须是纯函数），排布期复用最后一次的
  矩形。读信号即可运行期改位置与宽高：拖动改高、按内容长高、窗口变窄换算宽度都是改一个信号。
  契约同 `weight_when`；事件回调之外写
  信号要 `ctx.mark_layout_dirty()`。`avail` 是 stack 测量期拿到的可用量，某轴父尺寸不定时为 0；
  stack 不设宽时它是父给的上限而非 stack 最终宽度，要「占 stack 一半宽」请给 stack 显式宽。
- 摆到 stack 矩形**之外**的部分照画但点不到（命中先判父矩形）。链到非 stack 的子节点上 debug 期 panic。

---

## 7. 样式与主题

两条路径，**按层级选择**：

### 7.1 内联 `Style` 修饰符（单点覆盖）
直接挂在 Element 上，只影响该节点：
```rust
Element::label("标题")
    .fg(Color::hex(0x1A1A2E))     // 文字色
    .font_size(22.0)
    .font_weight(600)             // 400=常规 500=中 600=半粗 700=粗
    .italic()                     // 斜体；与字重正交，粗斜体是 .font_weight(700).italic()
    .font_family("Newsreader")    // 字体族名；未设=系统默认
    .bg(Color::WHITE)
    .border(Color::hex(0xDDDDDD), 1)
    .corner(8.0)
    .text_align(Align::Center)
```
`Color` 构造：`Color::rgb(r,g,b)`、`rgba(..)`、`hex(0xRRGGBB)`、`from_hex_str("#7C5CFC")`，常量 `WHITE/BLACK/TRANSPARENT`。

**四角各自半径** `.corners(Corners)`（CSS `border-radius` 四值，顺序左上、右上、右下、左下）：
`Corners { bottom_left: 0.0, ..Corners::all(10.0) }` 让一个角切成直角与相邻图形拼接，`Corners::top(r)` /
`bottom(r)` 只圆上 / 下两角。作用于节点自身的背景、边框与焦点环；与 `.corner` 后写者胜。投影、图片的圆角
裁剪、按钮与输入框这类自绘背景的控件仍按四角中最大的半径画统一圆角（零模糊的硬投影在直角处会露出一点圆角
缺口）。半径超出边长时按 CSS 规则等比收缩。
自绘控件直接用 `Canvas::fill_round_rect_corners` / `stroke_round_rect_corners`：四角相同时与统一半径版
逐像素一致；不同时软件 / D2D 后端走 `fill_polygon` 路径光栅化，GPU 后端按象限裁剪拼接原生圆角矩形（抗锯齿
与渐变同统一半径版）。

**圆角裁剪** `.clip()`：把子树裁到本节点的外形——**描边内侧**的圆角矩形（CSS `overflow: hidden`），四角
半径随 `.corner` / `.corners` 并收小一个线宽，与描边内缘同心。用于贴边内容（表格的表头底色与斑马纹、图片、
带底色的列表行）放进无内边距的圆角容器：不裁时这些直角内容会盖出容器的圆角与描边。与滚动容器的矩形裁剪
可嵌套——圆角卡片里的表格正文（本身是滚动视口）仍保住卡片四角。三个渲染后端（软件 / GPU / D2D）都是抗锯齿
的真圆角裁剪。代价：软件后端每帧为裁剪区建一块整窗 mask（与滚动容器同量级），只给真需要的容器加。文字按
外框矩形裁剪、不扣圆角——内容有内边距时字落不进四角，常规布局不受影响。
自绘控件可直接用 `Canvas::clip_round_rect(rect, Corners)`（须先 `save()`，由配对的 `restore()` 撤销）。

> **样式不沿父链继承**：`font_family` / `font_size` / `fg` 等都只作用于所设的那个节点，给容器设不会传给子节点。沿父链继承的只有 `enabled`、光标形状与 `window_drag` 三项。全窗统一换字体走 `Theme::font_family`（见 §7.2，运行期可换），它是所有没设 `font_family` 的文字的兜底。
>
> （交叉轴对齐是另一回事：子节点未显式设 `align` 时取**其直接容器**的交叉轴对齐，这是容器对子项的排布，只有一层，不会穿透多层祖先。）
>
> `font_family` 指定的字体**未安装时不报错也不 panic**：Windows 的 DirectWrite 与 macOS 的 CoreText 均静默回退系统默认字体——字体是否存在取决于用户机器，调用方无从保证。要确保效果就随程序分发字体；要按本机实际情况挑字体，Windows 上先用 `text::family_available` / `text::font_coverage` 查（§7.5）。
>
> **斜体与字重是正交的两个轴**，不是同一个「字形变体」枚举的两档——字体里它们分开，
> DirectWrite 的 weight 与 style 也是分开的参数；合成一个枚举就表达不了粗斜体，而那恰是
> 正文里的常见组合（粗体词性 + 斜体例句）。富文本里对应 `SpanStyle::italic()`，且与
> `underline` / `strike` 一样按「或」合并——命名样式开了斜体，内联样式不会把它关掉
> （它们是开关不是取值）。
>
> **平台状态**：`font_family` 三平台均生效（Linux 经 fontconfig 匹配，未安装时按其替换规则回退）。`font_weight` 在 Windows 与 Linux 生效（Linux 上字体缺对应字面时合成加粗）——macOS 的 CoreText 路径尚未接入字重（`src/text/coretext.rs` 构造 `CTFont` 时不传 traits），传入非 400 的值不报错，但没有视觉变化。

**派生信号 `Signal::map`**：同一份状态要以另一种形态喂给控件时用它——应用只维护一个语气信号，颜色与文案都从它派生，改一处两处同时跟上：

```rust
let tone = signal(Tone::Idle);
let role = tone.map(|t| match t { Tone::Ok => Role::Success, Tone::Bad => Role::Danger, _ => Role::TextMuted });
let text = tone.map(|t| match t { Tone::Ok => "已保存", Tone::Bad => "保存失败", _ => "尚未保存" }.to_string());
Element::label_signal(text).fg_role_signal(role)
```

- **读时现算、不缓存**，请保持映射闭包廉价。不缓存是为了让读路径维持共享借用——`a.with(|_| b.get())` 这类嵌套读因此仍然合法，而缓存必须在读路径写回、写回要可变借用，嵌套读会当场 panic。
- **只读**：`set`/`update` 在派生信号上是空操作（debug 下 panic 提示），要改值请改源。
- `version()` **转问源**：源变而映射结果不变时仍报"变过"（保守方向，变更检测宁可多重建一次也不能漏）。
- **链式 `map` 扁平化**：`a.map(f).map(g)` 组合成单层，不是两层嵌套。
- 映射闭包**只能读不能写**信号（读期间持共享借用，写会撞借用冲突）。映射本就该是纯函数。
- 派生槽位随 `SignalScope` 一并回收，与普通信号同一条路径。

**按状态换色**：`fg_role` 收的是 `Role` 值、构建期定死。要「同一份文案，成功回执绿、失败红」用信号版：

```rust
let tone = signal(Role::TextMuted);
Element::label_signal(msg).fg_role_signal(tone)   // 运行期 tone.set(Role::Success) 即换色
```

优先级 `fg_role_signal` > `fg_role` > `fg`（`.fg(c)` 会清掉信号版）；信号失效时回落而不是 panic。色板本就齐备——`Role::Success` / `Warning` / `Danger` 同源于 `palette`，故换主题依然跟随。

没有它只能建两个绑同一份文本的 label 各自 `visible_when`，外加包住它们的容器也要带同样的判定（否则父容器仍为那个高度为 0 的容器计入 spacing）——三个节点、两处判定，表达的是「这行字有两种颜色」。

> 换色靠「生效角色进布局签名 → 重排后签名不等 → 升整窗」生效（同 `enabled_signal` 的置灰）。重排只在宿主置了 `needs_relayout` 的帧发生，而指针 `Move` 刻意不置（hover 高频）。故在自定义 `Widget` 的 Move 分支里改**别的**节点的颜色信号需自行 `ctx.mark_dirty_all()`（`mark_dirty()` 只失效本节点）；按键/点击/菜单/`App::channel` 都无需额外处理。

### 7.2 `Theme`（全局 + 每控件覆盖层）
控件默认视觉**不从内联 Style 取**，而从当前 `Theme` 取。`Theme` 两层（外加一个全局字族）：
- `font_family`（`Option<String>`）：界面默认字族，所有**没显式设** `font_family` 的文字都用它——
  含框架自绘的右键菜单、tooltip、toast，以及 Windows 上输入法自己画的组合串。`None`（默认）用平台默认
  （Windows「Microsoft YaHei UI」、macOS「PingFang SC」、Linux fontconfig 的 `sans-serif`）。是兜底不是覆盖：
  `Element::font_family` 设过的节点照旧用自己的。三平台均生效；运行期 `ThemeHandle::update(|t| t.font_family = …)`
  下一帧全部重排。TOML 里写在最前（`font_family = "霞鹜文楷"`，须在各 `[表]` 之前）。
  注意 `ThemeHandle::set(Theme::dark())` 整体替换会把它冲掉，切明暗用 `update` 改 `palette`（§7.3）。
  自定义控件若自己缓存测量结果，键里的字族请取 `TextStyle::of(style).family`（已含默认字族），
  别用字面量 `TextStyle { family: None, .. }` 的 `None` 做键——换默认字族后会命中旧字体的结果。
  菜单开着时换字族（粘滞的「字体」菜单项）面板会按新字体重新测宽。完整示例：`examples/font_switch.rs`
  （按钮 / 粘滞菜单换字族、输入法组合串、字体查询；`-- gpu` 走 GPU 后端）。
- `palette`（`Palette`）：accent / bg / surface / text / border … 全局色板。默认是 Tailwind slate 灰阶 +
  blue-600（`Palette::default()` 亮色 / `Palette::dark()` 暗色），所有灰出自同一条色阶。
  - **强调色的两种用法分开取**：当**填充**（主按钮底、开关轨道、分段选中块）用 `accent`；当**前景**（链接、
    选中文字、描边按钮的字与边、焦点环、聚焦边框）用 `accent_text()`（`Role::AccentText`）。暗色主题下同一个蓝
    压在深底上只有约 3:1，`accent_text` 会提亮一档。`accent_text` 字段默认 `None` = 由 `accent` 推导，只改
    `accent` 的主题两处一起变；要精调再显式给值。
  - **交互态叠层**统一三档：悬停 `hover_overlay()`（文字色 6%）、按下 `press_overlay()`（10%）、选中淡底
    `selected_soft()`（强调色 12%），常量 `theme::HOVER_ALPHA` / `PRESS_ALPHA` / `SELECTED_ALPHA`。半透明叠层
    叠在任何底色上都读得出，自定义控件请复用它们而不是另配一个灰。
  - 选中态两种：「一列里选一项」（列表、表格、菜单）用淡底 + `accent_text` 字；「几个里选一个」（分段控件、
    胶囊标签）用 `accent` 实底 + `on_accent` 字。
- `metrics`（`Metrics`）：有档位的尺寸 token，控件与组合构造器的默认尺寸都从这里取：
  - 间距 `space_xs/sm/md/lg/xl` = 4/8/12/16/24；字号 `font_xs/sm/md/lg/xl` = 12/13/14/16/20；
    圆角 `corner_sm/md/lg` = 4/6/10；边框 `border_width` / `border_width_focus`（聚焦加粗，输入框与下拉框共用）。
  - 控件高度 `control_h`（32，按钮/输入框/下拉框/分段控件/步进器/图标按钮共用，同一行天然等高）、
    `control_h_sm`（28，`.small()` 按钮）、行高 `row_h`（36，list / nav_row / 折叠标题行）。
    `Metrics::control_height(font)` = `max(control_h, 字号 + 16)`：字号调大时控件随之增高、彼此仍等高。
  - 没显式设字号的文字取 `font_md`（`Style.font_size` 为 `None`，布局期解析）：改 `font_md` 全局生效。
- 每控件覆盖层：`button` / `input` / `toggle` / `dropdown` / `menu` / `tab` / `progress` / `stepper` / `list` / `form` / `card` / `color_picker` / `tooltip` / `scrollbar` / …，每个字段是 `Option<_>`，`None` 时回退到 palette / metrics。
  - `scrollbar.thumb` / `thumb_active`：滚动条滑块常态 / 拖动态色，回退 `palette.border` / `text_muted`。
    单开一槽是为了只改滑块时不连带改掉输入框描边、`Role::Border`、窗口外框这些同样取 `border` 的东西。
  - `scrollbar.width` / `margin` / `track`：滑块视觉宽度（默认 7）、距右缘留白（默认 3）、轨道底衬色（默认
    `None` 不画）。滚动容器的让位、绘制、命中三处同源跟随；命中区不小于 16，细滚动条照样好抓。
  - `tooltip.border` / `border_width`：提示浮层描边，默认不描；宽度默认 `{ px = 1 }`（1 物理像素——1 逻辑
    像素在 125% 下会被抗锯齿摊成两行灰边）。浅色提示浮在浅色界面上时靠它看出是个浮层。
  - `tooltip.delay_ms`：指针静止多久后弹出提示，默认 500。
  - `modal.scrim`：`Element::dialog` 一族背后整窗遮罩的颜色（含 alpha），默认 `rgba(0,0,0,120)`；经
    `Role::Scrim` 绘制期解析，亮暗主题各写一份即随换肤切换。

其中 `form`（[表单脚手架](#表单脚手架)的行高、标签列宽、间距、标签字号字重、副标题字号）
与 `card`（卡片圆角、内边距、间距、标题字号字重、是否描边）承载的是**尺寸**而非颜色，未设时回退到
`metrics` 的档位（卡片内边距 `space_lg`、间距 `space_md`；表单间距 `space_md`）。这些量刻意不进构造器签名：
一个应用里的表单行必须整齐划一，逐行传尺寸只会让每处各写一个近似值，最终对不齐。
`examples/ime.rs`、`examples/settings.rs`、`examples/ime_settings.rs` 各演示了一套自定义表单度量。

注入主题：
```rust
let mut theme = Theme::default();
theme.palette.accent = Color::hex(0x7C5CFC);
theme.button.bg = Some(Color::hex(0x7C5CFC));   // 仅覆盖按钮背景

App::new("App", 480, 360)
    .theme(theme)        // 注入；控件 paint 时读取
    .content(ui)
    .run();
```

TOML 互转（做可配置主题）：
```rust
let theme = Theme::from_toml(toml_str)?;   // partial 字段自动回退默认
let s = theme.to_toml()?;
```

**选择原则**：成体系的视觉（品牌色、统一圆角）走 `Theme`；个别节点的一次性微调走内联 `Style` 修饰符。

> ⚠️ **主题要在建树之前装好。** 颜色走 `Role` 的部分是 paint 期解析、随时跟得上；但
> **尺寸**（`form` 的行高、`card` 的圆角、`tag_field`/`accordion` 的圆角）以及 `badge`/`chip`
> 的配色是在 `Element` **构造那一刻**读主题的。`App::theme(t)` 会当场把主题装进当前线程，
> 所以链式写法天然正确：
>
> ```rust
> App::new("App", 480, 360).theme(theme).content(build_ui()).run();
> //                        ^^^^^^^^^^^^ 先执行  ^^^^^^^^^^^^ 后求值，读得到 theme
> ```
>
> 但如果你**先把树建进变量再传**，顺序就反了，自定义度量会静默失效（编译通过、不报错、
> 只是没生效）。这时把建树挪到 `App::theme(..)` 之后即可：
>
> ```rust
> let app = App::new("App", 480, 360).theme(theme);   // 先装主题
> let ui = build_ui();                                // 再建树
> app.content(ui).run();
> ```

### 7.3 运行期换主题

`App::theme(t)` 是**启动期一次性**注入。要在窗口运行中切换（暗色开关、用户选主题），
用 `App::theme_handle()` 取一个句柄，克隆进回调即可：

```rust
use windui::prelude::*;

fn main() {
    let dark = signal(false);

    let mut app = App::new("设置", 480, 360);
    let theme = app.theme_handle();          // &mut self，须在 content/run 之前取（见 §2.1）

    let toggle = {
        let th = theme.clone();              // ThemeHandle 是 Clone（不是 Copy），每个闭包一份
        Element::button("切换暗色").neutral().on_click(move |_| {
            let on = !dark.get();
            dark.set(on);
            // 只换色板：整体 `set(Theme::dark())` 会把字族等别处的设置一起冲掉。
            th.update(|t| t.palette = if on { Palette::dark() } else { Palette::default() });
        })
    };

    let ui = Element::col()
        .fill()
        .padding(20)
        .spacing(12)
        .bg_role(Role::Bg)                   // ← 用角色而非固定色，换主题才会跟随
        .child(Element::label("外观").font_size(20.0).fg_role(Role::Text))
        .child(toggle);

    app.content(ui).run();
}
```

`ThemeHandle` 三个方法：

```rust
theme.set(Theme::dark());                              // 整体替换
theme.update(|t| t.palette.accent = Color::hex(0x2E9E5B));  // 就地改一处（快照→改→写回）
let snapshot: std::rc::Rc<Theme> = theme.current();    // 读当前主题
```

> `set` 是**整体替换**：新主题里没带的设置一律回到默认。`Theme::dark()` 只是换了色板，
> 拿它 `set` 会把用户选的 `font_family` 一起冲成 `None`——不报错，字体悄悄变回平台默认。
> 只想切明暗时改色板：`theme.update(|t| t.palette = Palette::dark())`。

**跟随系统亮暗**要两件东西配合：`event::system_prefers_dark()` 答「此刻是什么」，
`App::on_system_theme_changed(..)` 负责之后的跟随。

```rust
use windui::prelude::*;

let mut app = App::new("查词", 480, 360)
    .theme(if windui::event::system_prefers_dark() { Theme::dark() } else { Theme::default() });
let theme = app.theme_handle();
app.on_system_theme_changed(move |_ctx, is_dark| {          // 参数是切换之后是否为暗色
        theme.update(|t| t.palette = if is_dark { Palette::dark() } else { Palette::default() });
    })
    .content(ui)
    .run();
```

- **只在启动时读一次是不够的**：常驻类应用一次会话可能横跨日出日落，而进程一直不重启
  ——用户在系统里切了暗色，得把应用重开才生效。
- **只在主题这一项变化时触发**：字体、区域、鼠标速度在 Windows 上与它共用同一条系统消息，
  平台层已经筛过（不筛的话，用户改任何一项系统设置都会让界面白重建一次）。
- 读不到系统偏好时按**亮色**处理：那是 Windows 的出厂默认，且亮色界面在暗色系统上只是不
  协调，反过来（暗色界面配亮色系统）更容易让人以为程序坏了。
- 换主题要真的跟得上，控件颜色得写成**角色**（`bg_role(Role::Bg)` / `fg_role(Role::Text)`）
  而非固定色——固定色不参与主题解析，换完还是老样子。

三者都会请求重绘，下一帧整树跟随。

**关键：想跟随主题的颜色必须用 `Role` 表达。** 控件内建视觉（按钮底色、输入框边框等）
在 paint 期读 `theme::current()`，天然跟随；但你自己写在节点上的 `.bg(Color::hex(..))`
是**定格色**，换主题不会动。要跟随就改用角色修饰符：

```rust
.fg_role(Role::Text)                  // 文字色
.bg_role(Role::Surface)               // 背景色
.bg_role_alpha(Role::Accent, 0.12)    // 角色色 + 透明度（做淡底强调块，明暗主题都成立）
.border_role(Role::Border, 1)         // 边框色 + 宽度
```

`Role` 枚举（`windui::style::Role`，prelude 已导出）：

| 分组 | 角色 |
| --- | --- |
| 表面 | `Bg` / `Surface` / `SurfaceAlt` / `SurfaceInverse` / `OnSurfaceInverse` |
| 文字 | `Text` / `TextMuted` / `TextSubtle` / `TextDisabled` / `Placeholder` |
| 线条 | `Border` / `Divider` / `Track` |
| 强调 | `Accent` / `AccentHover` / `AccentActive` / `OnAccent` |
| 语义 | `Danger` / `Success` / `Warning` |
| 控件专属（带覆盖层回退） | `AccordionBorder` / `AccordionHeaderBg` / `InputBg` / `InputBorder` |

角色在 **paint 期**解析成具体颜色——这正是它能跟随换主题的原因。

`Role` 与 `Intent` 都是 `#[non_exhaustive]`：语义色是会持续补齐的一组（本版就各加了
五个和两个），标注之后再补就不是破坏性变更了。代价是你对它们做 `match` 必须留一条
`_ =>` 兜底分支。

几个容易选错的：

- **`TextSubtle`** 是比 `TextMuted` 更弱的第三档正文（版权行、脚注、时间戳）。它**不是**
  `TextDisabled`（那表示不可交互）、也**不是** `Placeholder`（那表示待填写）——这两个借来用，
  语义会骗人。四档的强弱顺序由单元测试锁住。
- **`SurfaceInverse` / `OnSurfaceInverse`** 是与当前主题**明暗相反**的实底条块及其前景
  （亮色主题下是深色横幅，暗色主题下就翻成浅色）。如果你要的是「不论主题都恒为深色」的
  标题栏（不少工具软件如此），那是一个固定设计而非角色，直接写死颜色更诚实——
  `examples/frameless.rs`、`examples/light_titlebar.rs` 即刻意如此。
- **`Success` / `Warning`** 与 `Danger` 同族，都取自 palette 的语义色槽；控件级用法见
  `Intent::Success` / `Intent::Warning`（同一个色槽的另一条访问路径，不是第二套体系）。
  取值刻意保证对表面 ≥ 3:1，因为语义色经常直接当**前景**用（状态文字、标签边框），
  饱和亮黄当 warning 会糊得看不清。
- **内置意图之外的基色**走 `Intent::Custom(Color)` / `Intent::CustomRole(Role)`，框架据此派生
  整组视觉（hover 变亮、active 变暗、前景按亮度自适应）。两者只差基色何时确定：`Custom` 是
  构建期给的**定色**，换主题不动；`CustomRole` 延迟到 paint 期从当前主题取角色，故跟随换主题。
  控件上对应 `.accent(color)` 与 `.accent_role(role)`——与 `fg` / `fg_role` 是同一套成对约定。

> ⚠️ 反过来说：**构建期不要取色**。像 `let c = theme::current().palette.text;` 然后
> `.fg(c)` 这样，取到的是构建那一刻的颜色，换主题后不会更新。自己封装组合控件时尤其
> 容易犯——把 `Role` 一路传下去，别在中途解析成 `Color`。
>
> 内置的 `Theme::default()`（亮）与 `Theme::dark()`（暗）可直接用；自定义主题走
> `Theme::from_toml(..)`，同样能在运行期 `set` 进去（见 `examples/theming.rs`）。

完整示例：`examples/fullshowcase.rs`（右上角"暗色/亮色"按钮）、`examples/theming.rs`。

### 7.4 图标字体（私用区回退字体）

7.1 提到 `font_family` 在字体未安装时会静默回退——图标字体正是最容易撞上这条的场景。
注册一个私用区回退字体可以绕开安装：

```rust
// 须在 App::run() 之前调用
windui::text::register_private_use_font("assets/fa-solid-900.ttf", "Font Awesome 6 Free")?;

// 之后图标码位就是普通文字，与文本同流布局、随字号缩放
Element::label("\u{f015} 首页").font_size(18.0)
```

注册后，文本里落在 **Unicode 私用区**的码位改用该字体渲染，其余字符不受影响——所以图标可以
和文字混在同一个 `label` 里，不必拆成两个节点或另做图片资源。

- 字体**不需要安装到系统**（安装要管理员权限，还会污染用户字体列表），直接把 `.ttf` 随包分发即可。
- `family` 参数是字体文件**内部的家族名**，不是文件名——双击字体文件即可在预览窗口顶部看到。
  写错的表现是图标仍为方框。
- 三段私用区（BMP `U+E000..=U+F8FF`、补充私用区 A/B `U+F0000..=U+10FFFD`）全部支持，
  图标集用哪一段都行。
- 注册表在**窗口创建时**读取一次（软渲染与 GPU 后端同时读、各持一份），之后再注册只影响新开的窗口。
  应用运行期**不支持**更换已开窗口的图标字体——宿主的文字引擎不对外暴露；
  `DWriteEngine::set_private_use_font` 只作用于自己构造的那个独立引擎。

> **平台状态**：**当前仅 Windows**。macOS 的 CoreText 路径尚未接入（`src/text/coretext.rs`），
> 该函数在 macOS 与 Linux 上不存在（`#[cfg(windows)]`）——是编译期缺失而非静默失效，跨平台代码需自行
> `cfg` 分支。

---

### 7.5 字体查询（装没装、覆盖哪些字）

`font_family` 遇到没装的字体静默回退（7.1），应用无从知道"这台机器上到底用没用上"。
需要自己决定回退顺序时——比如给正文配一条字体栈，某个生僻字当前字体没有就换栈里下一款来画——
先问清两件事：

```rust
use windui::text::{family_available, font_coverage};

// 1. 装了没有。判据与渲染同源：DirectWrite 家族名（「思源宋体」）与带字重后缀的
//    GDI 族名（「思源宋体 SemiBold」，字体选择界面通常列的是这种）都认，大小写不敏感。
let stack: Vec<&str> = ["思源宋体 SemiBold", "宋体"]
    .into_iter()
    .filter(|f| family_available(f))
    .collect();

// 2. 覆盖哪些字。启动时每款取一次存起来，排版时只做本地查询。
let cov = font_coverage("思源宋体 SemiBold");
if let Some(cov) = &cov {
    println!("缺字：{:?}", cov.missing("𠀀龘"));   // 这款字体画不出的字，去重、按首次出现顺序
    println!("有「中」：{}", cov.contains('中'));
}
```

- `font_coverage` 返回整款字体的覆盖区间（`FontCoverage::ranges()`，有序、合并过），**含辅助平面**——
  CJK 扩展 B 区以后的生僻字都在那里。带字重后缀的名字取的是那一款字重的文件，同族不同字重覆盖可能不同。
- 族名解析结果按名字缓存（线程局部，同一线程上与渲染共用）：运行期间新装的字体看不到。
  覆盖表本身**不缓存**，每次 `font_coverage` 都完整查一遍——取一次自己存起来。
- 覆盖表对应**名字本身指向的那一款字面**；另设 `font_weight` / 斜体会让渲染换到同族另一款，覆盖可能不同。
- `font_coverage` 返回 `None` 也可能是系统调用失败，未必等于没装（以 `family_available` 为准）。
- 按字切段交给不同 `font_family` 时，异体字选择符（`U+FE00..`、`U+E0100..`）要跟着前一个字走，别单独切出去。
- 框架自绘的文字（菜单、tooltip、toast）不经过应用的分段，仍按默认字族 + 系统回退。

> **平台状态**：**当前仅 Windows**（`#[cfg(windows)]`，需 Windows 8+）。`FontCoverage` 类型本身跨平台可用。

## 8. 事件与交互

### 8.1 点击回调
```rust
Element::button("保存").on_click(|ctx: &mut EventCtx| {
    // ctx 提供与框架交互的能力
    ctx.request_close();      // 关窗
});
```
**回调签名的四条规矩**（全库一致，看一个就会用其余的）：

1. **`&mut EventCtx` 恒为第一参数**。它是"能力袋"不是数据，位置直觉同 `&mut self`；
   固定在首位后，后面的参数才是这个回调真正关心的数据——
   `on_span_click(|ctx, id| ..)`、`on_reorder(|ctx, from, to| ..)`、`on_row_activate(|ctx, row| ..)`。
2. **一次性动作回调是 `FnMut`**：`on_click` / `on_toggle` / `on_row_activate` / `on_reorder` /
   `on_sort` / `on_edit` / `on_drop_files` / `on_span_click`，闭包里可以改捕获的状态。
3. **`Fn` 只用于要被反复调用或留存多份的闭包**，且每处都在文档里写明理由：
   `visible_when` / `enabled_when`（每帧求值的纯谓词）、`summary` / `actions` / `cell_render` /
   `on_context_menu` 的 `build`（生成器）、`MenuItem::run` 的动作（项会被克隆进浮层各级面板）。
4. **每个回调都拿得到 `ctx`**——包括菜单项动作（见 §8.2）。库里没有"这个回调能弹对话框、
   那个不能"的分层。生成器是例外，它产出的是数据，不响应事件。

**受控复选框 `on_toggle`**：CheckBox 默认点击即翻转绑定的 `state`。需在翻转前介入（如弹确认对话框）时用 `.on_toggle(cb)`——设置后点击/键盘激活**不再自动翻转** `state`，改调回调，由你决定是否 `state.set(..)`。渲染始终跟随 `state` 当前值，确认前框不会勾上、零闪烁。
```rust
Element::checkbox("删除数据", state).on_toggle(move |_ctx| {
    if confirm() { state.set(true); }   // 确认后才置真；否则保持不变
})
```

### 8.2 上下文菜单
文本输入已内建右键菜单（剪切/复制/粘贴/全选）。自定义控件可在 `on_event` 里：
```rust
ctx.show_context_menu(pos, vec![
    MenuItem::run("操作", |ctx| { /* ... */ }, false),
]);
```
`pos` 按**指针位置**处理（`show_menu` / `show_system_menu` 同此）：面板错开指针 2px 弹出，
误点右键后原地左键即可关掉（这一下照常落到下方控件）；右侧 / 下方放不下时翻到指针另一侧，
而不是贴窗口边把面板推到指针底下。要贴着控件弹出请用 `show_dropdown_menu(bounds, items)`。

面板宽度默认按内容、且不窄于 140；`show_menu(pos, items, min_width)` 给了 `min_width`（> 0）就以它为准，
可以比 140 窄（下拉面板就是这样与控件同宽的）。

右键菜单开着时点别处，默认**穿透**：菜单收起，同一下照常落到下方控件。要"这一下只收起菜单"
（树状图这类点错一下就会误触发动作的场景），用完整请求：
```rust
let mut req = MenuRequest::new(pos, items);
req.click_through = false;
ctx.show_menu_request(req);
```
按钮弹菜单用 `MenuRequest::below(ctx.bounds(), items)`：面板贴按钮左下角，下方放不下时翻到按钮**顶边**
以上，不遮住按钮。它默认点外面穿透（同右键菜单），按钮菜单通常要再设 `click_through = false`，
免得点外面那一下顺带触发了别的按钮。别用 `MenuRequest::new` 传按钮底边——`new` 的 `pos` 按指针位置处理，放不下时翻到那个
点的上方，正好盖住按钮。

菜单项两种动作：`MenuItem::run(label, closure, checked)` 跑闭包；`MenuItem::key(label, key_event, enabled)` 向焦点控件合成按键。

⚠ 两个构造器的**第三个参数含义不同**：`run` 收 `checked`（勾选标记），`key` 收 `enabled`（可用性）。
同样的位置、同样是 `bool`，写错不报错——症状是"该灰的项没灰，还多了个勾"。拿不准就传 `false`
再链 `.enabled(..)` / `.check(..)` 显式表达。

`MenuItem` 是 `#[non_exhaustive]` 的：**只能**经 `run` / `key` / `separator` / `submenu`
四个构造器建，再链设置器改属性（`icon` / `shortcut` / `check` / `subtitle` / `badge` /
`trailing_icon` / `trailing_icon_display` / `stay_open` / `enabled` / `intent` / `danger`），
字面量 `MenuItem { .. }` 不再可用。字段读取不受影响。菜单项的可选修饰只会越来越多，
封住字面量这条路，日后加字段才不必每次都破坏下游。
动作闭包收 `&mut EventCtx`（宿主在浮层里借给它），与 `on_click` 同形——`ctx.toast(..)`、
`ctx.defer_blocking(..)`、`ctx.request_close()`（走关闭决策链）都能用。它是 `Fn` 不是 `FnMut`：项会被克隆进
浮层的每一级面板、粘滞项还要重建后再执行同一份动作，要改状态请用 `Signal`。

菜单的按下/松开语义（对齐桌面惯例）：菜单项在**松开**时执行（须与按下同一项）；下拉框与菜单栏按下即展开，按住滑到某项上松开直接选中。**右键菜单何时弹出**由 `App::context_menu_trigger(ContextMenuTrigger)`（子窗用 `Window::context_menu_trigger`）决定：默认 `Auto` 随平台——Windows 松开右键时弹，macOS / Linux 按下时弹（按住滑选同样可用）；也可固定 `Press` / `Release`。该策略只管右键菜单（输入框编辑菜单、`on_context_menu`、标题栏系统菜单）。

任意元素/容器挂菜单用 `Element::on_context_menu(build)`（命中沿父链冒泡到首个设了回调的节点）；
**表格数据行**用 `Element::on_row_context_menu(|行下标| items)`——行是控件内部构建的，应用拿不到行元素：
```rust
Element::table_sortable_server(cols, rows, sort, on_sort)
    .on_row_context_menu(move |disp| vec![
        MenuItem::run("编辑…", move |_ctx| open_edit(disp), false),
        MenuItem::separator(),
        MenuItem::run("删除", move |_ctx| del(disp), false),
    ])
```
`table_sortable` / `table_sortable_server` / `table_selectable` 三类都支持（右键与首列复选框不冲突）。
菜单项**每次右击现取现建**，`check` / `enabled` 因而总反映右击当刻的数据。

⚠ 一个坑：`on_context_menu` 会让节点**吞命中**（同 `on_drop`/`tooltip`）。挂到原本透明的
纯布局容器上，它会开始拦截指针事件、遮住其下内容——挂在已吞命中的节点（有背景/`clickable()`/
表格行）上。

`on_context_menu` / `on_row_context_menu` 的 `build` 参数是**生成器**（每次右击、以及粘滞项
点击后重跑一遍产出项），不是事件回调：它不收 `ctx`，且必须是 `Fn`。要在菜单里做事的是各项的
**动作**，那里有 `ctx`。

### 8.3 焦点与键盘
- Tab / Shift+Tab 在 `focusable()` 控件间导航（框架自动维护焦点环）。输入框、下拉框、组合框、步进器、
  取色器这类带外框的「字段」控件用**加粗的强调色外框**表达焦点（鼠标、键盘聚焦一致），不再外套焦点环；
  自定义控件若自己画了同类外框，覆盖 `Widget::frame_shows_focus() -> true` 即可免去那一圈。
- 自定义控件实现 `Widget::focusable() -> true` 即加入导航链。
- `.autofocus()` / `.autofocus_select_all()`：**声明式初始焦点**。布局稳定后宿主把焦点
  交给该节点，一次性（语义同 HTML `autofocus`）。`_select_all` 额外全选已有内容——
  查询框/地址栏语义，唤起后直接覆盖打字。
  必需的原因：`ctx.request_focus()` 只能把焦点给**自己**，且只在该控件自己的事件回调里
  可用，故「进程起来时焦点该在谁身上」在应用层无从表达。而 `focus == None` 时
  `Tree::dispatch_key` 会**丢弃整个按键事件**（它的目标是 `Option<NodeId>`，没有派给
  根节点的兜底）——`start_hidden()` 的常驻工具因此「热键唤起后第一次按键完全无响应」。
  兑现时机是节点**首次进入焦点环**那一帧，且不抢已有焦点；此后焦点归用户，不会每帧粘回来。
  程序性移交**不点亮焦点环**（判据是用户最近一次交互用的什么设备），输入框照常显示光标条。
  **窗口每次从隐藏态被唤起时重新兑现一次**（托盘点击 / 全局热键 / `WindowOp::Show`）：
  唤起是一段新交互的开始，查询框该重新拿到焦点、上次的词该重新被全选。已经可见时再按
  热键不算唤起，故不会每按一次就把界面重置一遍。
- `.reveal_when(trigger)`（`trigger: Signal<u64>`）：计数每变一次就把该元素滚进祖先滚动容器的视口，
  **不动焦点**。规则同下面的 `focus_when`（初值不触发、同一次事件里重建的节点照样认这次触发）。
  典型用法：侧栏文件列表里刚打开 / 刚切换到的那一行要看得见。
- `.focus_when(trigger)` / `.focus_select_all_when(trigger)`（`trigger: Signal<u64>`）：**定向送焦点**，
  计数的值每变一次就把焦点交给该元素（夺取已有焦点），`_select_all` 额外全选。给**常驻**输入框用——
  它的 `autofocus` 开机时就用掉了，`ctx.request_focus()` 只能聚焦自己，而应用拿不到框架控件的 `NodeId`：

  ```rust
  let focus_title = signal(0u64);
  Element::text_input(title, "标题").focus_select_all_when(focus_title)
  // 「新建」按钮里：
  focus_title.update(|n| *n += 1);
  ```

  用计数器而非布尔：布尔为真期间用户自己点了别处，框不该再把焦点抢回来；下一次新建又要能再触发。
  初值不触发；元素此刻不在焦点环里（隐藏、禁用、被对话框遮住）时，等它进环那一帧再兑现。同一次点击里
  既加计数、又让输入框所在子树重建（`host_signal` 之类）也照样生效——已兑现到的值按信号记在树上，新节点沿用；
  同理，节点被整个移除期间计数变了，它重建并进入焦点环时会兑现这次触发。
- `.select_when(trigger, range)`（`range: Signal<(usize, usize)>`，仅 `text_input`）：**运行期设选区**，
  触发语义与 `focus_when` 完全相同（计数器、初值不触发、不抢回、等进环、重建不丢不重），兑现时聚焦并选中
  `range` **当时**的 `[start, end)`（字符索引，越界钳制；多行框滚到选区末端）。「跳到第 k 处」先写 `range`
  再加计数。它是 `select_range` 的运行期版本——后者是建树时的一次性预设，只在隐藏后复显时再兑现。
  与 `focus_when` / `focus_select_all_when` 共用一个触发器槽，同一元素挂两个 debug 下断言。
- `.select_without_focus_when(trigger, range)`：`select_when` 的**不夺焦点**版——选中并滚过去，焦点留在原处。
  查找栏的惯例：焦点一直在查询框，Enter 一次跳一处，正文框只亮出「当前这一处」（选区不看焦点照常画）。
  若用 `select_when`，焦点进了多行正文框，用户以为还在查询框里再按 Enter，选中的命中字就被换成换行。
  同一轮里多个本修饰符可同时兑现（同一个计数驱动多个框）。目标框同样要在焦点环里才兑现（`.focusable(false)`、
  禁用、被对话框遮住期间推迟到它回到环里那一帧）。
- `ctx.release_focus()`：**交出焦点**（网页的 `input.blur()`），焦点在本节点或其子孙上时清空，否则什么都
  不做。典型用法是提交后失焦——数字框按回车提交，插入符还在里面闪，用户会以为没提交：

  ```rust
  Element::text_input(qty, "").on_commit(|ctx| ctx.release_focus())
  ```

  事件回调与 `on_update` 里都能调；同一轮里别处又要了焦点时那边胜出；App 级回调里调（节点是根）等于整窗失焦。
  事件回调里交出时，失去焦点的控件照常收到失焦通知——祖先替子树交出焦点，子孙输入框里没提交的编辑也会提交；
  输入框自己在提交回调里交出不会提交两遍（Enter 与失焦共用一个出口）。`on_update` 里交出则不通知失焦，
  与那个相位里转移焦点同理。
- `App::on_show(|ctx| ..)`：每次唤起时做点别的（刷新数据、清掉上次结果），触发条件同上。
  三个唤起入口里只有「控件请求」经过宿主，托盘与热键都由平台层直接执行，故这条通知由
  平台发起——应用自己推不出来。
- `.on_blur(|ctx| ..)`：**用户**把焦点从本节点移走时调用一次（点别处 / 点空白 / Tab 离开，
  或别的控件回调经 ctx 要走焦点），任意能拿焦点的控件都能挂（拿不到焦点的纯布局容器上
  永远不触发）。典型用途是「点一下进入待命、
  点别处退出」——快捷键录入框：

  ```rust
  Element::row().clickable()
      .on_click(move |_| capture.set(Some(field)))    // 进入捕获态，等用户按组合键
      .on_blur(move |_| capture.set(None))            // 改主意点了别处：退出，不一直挂着
  ```

  口径与 `on_commit` 一致：节点被隐藏 / 禁用、对话框弹出接管焦点、`autofocus`、
  `on_message` 等应用级回调要焦点，都不算失焦。从 A 点到 B 时，A 的失焦（按下时焦点就
  转走了）先于 B 的 `on_click`（`clickable()` / 按钮在松开时触发），上例不必判「捕获目标是
  不是自己」；按下就动作的控件顺序相反。挂在 `text_input` 上时在 `on_commit` 之后调用。
- `App::on_window_activated(|ctx, active| ..)` / `Window::on_window_activated`：窗口**激活态**
  （是否在前台）变化时调用，用于「切回窗口就刷新」。与 `on_show` 互不包含：`on_show` 只管
  隐藏→可见，这条管窗口一直可见、只是被 Alt+Tab / 点别的窗口切走再切回来。只在激活态真正
  变化时触发，窗口初始按「已激活」计、不为初始状态触发；子窗的回调挂在子窗上，不与主窗串。
- `App::on_resize(|ctx, size| ..)` / `Window::on_resize`：窗口客户区**逻辑尺寸变化**时调用，
  `size` 是新尺寸（逻辑 dp）。用于「尺寸变了就做一次昂贵的事」（重配解码输出、重建离屏缓冲、
  换响应式布局档位），不必在 `paint` 里每帧自己比对。**首帧报一次**初始尺寸，之后只在尺寸真变了
  才报（同尺寸重绘、窗口仅移动不报，DPI 变化会报）；在**布局与绘制之前**跑，回调里写的信号本帧
  就生效。拖拽缩放期间每个新尺寸都会报，高频重配类操作请自己合并（回调里只记目标尺寸，到
  `on_interval` 或松手后再落地）。子窗的回调挂在子窗上。

> ⚠️ **按键分发不冒泡。** `Tree::dispatch_key` 只对焦点节点做一次 `call_on_event`，
> 没有沿父链的循环（对比 `dispatch_files`，那个是真冒泡）。所以控件「不消费」某个键的
> 后果不是「传给外层容器」而是**事件就地消失**——想在外层容器挂 `Widget` 接 Enter 的
> 写法编译通过、逻辑正确、永远不触发。唯一的例外是 Escape，宿主对它有关窗兜底。
> 单行输入的 Enter 与 ↑↓ 请走下面两个专属出口。

**键盘通路四件套**（命令面板 / 查词 / 快速打开 / 地址栏共用同一条路，完整例子见
`examples/palette.rs`）：

```rust
Element::text_input(query, "输入以过筛…")
    .autofocus_select_all()               // ① 焦点有归属，且全选旧内容供覆盖打字
    .on_submit(move |ctx| confirm(ctx))   // ② Enter 的出口（单行专属；多行 Enter 换行）
    .on_nav_key(move |_ctx, key| { .. })  // ③ ↑↓ 的出口（多行 ↑↓ 用于移行，不触发）
// ④ 「哪一项高亮」是应用状态（`Signal<usize>` 存游标），框架只负责把键送到
```

整条通路可以截图验证：`--type <text>` / `--key <name>` 与 `--click` 同为可重复参数、按写的
顺序混合回放，走的是与真实按键同一条 `handler.on_key`。例：

```bash
cargo run --release --example palette -- --screenshot out.png --type para --key Down --key Tab
```

`on_nav_key` 送到的键是 `Key::Up` / `Key::Down`（仅单行）与 `Key::Tab`（两种模式都送）。

**键与修饰键**：`Key` 有具名的 Tab / Enter / Escape / 方向 / Home / End / PageUp / PageDown /
Insert / Delete / Backspace / Space、`F(1..=12)`、小键盘 `NumpadAdd` 等运算键与 `ContextMenu`
菜单键；可打印字符是 `Key::Char(c)`。**带 Ctrl / Alt / Meta 的字母键**不是 `Char`，而是
`Key::Other(大写 ASCII 码)`（`Ctrl+A` → `Other(0x41)`），两平台一致——写键位表时按这条匹配。
`KeyEvent` 带四个修饰标志 `shift` / `ctrl` / `alt` / `meta`；macOS 上 Command 同时置 `ctrl`
与 `meta`，Option 置 `alt`。`ev.mods()` 给出与全局热键同形的 `Mods`，按 `(Key, Mods)` 查表
最省事。测试里构造事件用 `KeyEvent::pressed(key)`，四个修饰都是 false。

**Tab 是兜底而非抢先。** 键先到焦点控件，只有回调返回 `false` 时宿主才拿它做焦点导航
——同网页里 input `preventDefault()` 掉 Tab 的机制，也与本库 Escape 关窗兜底同形。
所以查询框可以把 Tab 用作「接受补全 / 切换候选」：

```rust
.on_nav_key(move |_ctx, ev| match ev.key {
    Key::Down => { cursor.set(cursor.get() + 1); true }
    Key::Up   => { cursor.set(cursor.get().saturating_sub(1)); true }
    // Tab 接受当前候选；Shift+Tab 刻意放过，留给焦点导航当退路。
    Key::Tab if !ev.shift => { accept(); true }
    _ => false,
})
```

> ⚠️ **务必给用户留一条键盘退路。** 无脑返回 `true` 会把 Shift+Tab 一起吃掉，那时除了
> 鼠标没有任何办法把焦点移出这个输入框。惯例是只吞 Tab、放过 Shift+Tab。
>
> 未声明 `on_nav_key` 的控件行为完全不变——当前没有任何内置控件消费 Tab。

**窗口级快捷键 `App::on_shortcut`**：上面两个出口都挂在具体控件上，而「Ctrl+L 回搜索框」
「F5 刷新」这类快捷键在焦点落在**任何地方**时都该生效。没有这个入口，应用只能把同一段
处理抄进每个可聚焦控件的 `on_nav_key`——漏一个，那个控件上的快捷键就哑了。

```rust
App::new("查词", 480, 360)
    .on_shortcut(|ctx, ev| match ev.key {
        Key::Char('l') | Key::Char('L') if ev.ctrl => { ctx.focus_main_input(); true }
        Key::Escape if in_settings.get() => { in_settings.set(false); true }  // 退回上一页
        _ => false,                       // 返回 false = 没处理，继续走默认行为
    })
    .content(ui)
    .run();
```

- **兜底而非抢先**：键先到焦点控件，它要了就轮不到这里（同网页里焦点元素
  `preventDefault()` 掉的机制）。这保证了输入框里打字不会被应用的快捷键截胡。
- **子窗与常驻应用用 `Window::on_shortcut`**（语义完全相同，作用在那个窗口上）。`App` 那
  一份只归主窗，也**不会**下发给 `ctx.open_window` 建出的窗口：快捷键作用在一棵具体的控件
  树与它的焦点环上，套过去只会张冠李戴（`focus_main_input()` 找的是本窗声明 `autofocus`
  的那个控件）。零窗口常驻（§8.8）下没有主窗，`Window::on_shortcut` 是唯一的一份。
- 但它排在 **Tab / Escape 之前**——应用得能覆盖那两个默认行为。上例的 Escape 就是典型：
  设置页里它该退回上一页，而不是把整个窗口关掉。
- 回调拿 `ShortcutCtx`：两个意图方法 `focus_main_input()` / `request_close()`，外加两个只读
  查询 `focused_node()` / `focus_accepts_text()`（见下）。**拿不到窗口句柄**，理由同
  `HotkeyCtx`：它只收集意图，由宿主在回调返回后落地。
- 返回 `true` 的那一帧框架会自动请求重排与重绘。（早期版本只有 `focus_main_input` 那条路
  自己置了标志，于是「Ctrl+L 正常、Esc 切页没反应，动一下鼠标才刷出来」——这个不对称是
  最难查的一种。）

**查询焦点在哪**（网页的 `document.activeElement`）：

| 方法 | 回答 |
|---|---|
| `EventCtx::focused_node()` / `ShortcutCtx::focused_node()` | 持有键盘焦点的节点，无焦点 `None` |
| `EventCtx::focus_accepts_text()` / `ShortcutCtx::focus_accepts_text()` | 焦点是否在**收字**的控件上（可编辑文本框；只读框、按钮不算） |
| `EventCtx::focus_within(id)` | 焦点是否在 `id` 本身或其子孙上（「焦点在这块面板里」） |

「焦点在输入框里时全局快捷键让路」就是一行判据：

```rust
App::new("…", w, h).on_shortcut(|ctx, ev| match ev.key {
    Key::Left if !ctx.focus_accepts_text() => { prev_page(); true }
    _ => false,
});
```

- 能走到快捷键回调，说明焦点控件**没要**这个键；但没要不等于该抢（方向键在文本框行首没得
  移），所以判据看的是「焦点在不在输入框里」，而不是「键有没有被消费」。
- `EventCtx` 上的查询反映**本次分发开始时**的焦点：同一回调里先 `request_focus` 再查，拿到的
  仍是旧值。注意按下鼠标即转移焦点——按钮的点击回调里问到的焦点通常是按钮自己（与网页
  mousedown 先 blur 同序）。
- 「收字」由 `Widget::accepts_text()` 回答，默认同 `accepts_ime`；自绘编辑控件若有自己的只读
  开关，覆盖它（`TextInput` 只看 `read_only`，不依赖首帧光标）。

### 8.4 右键约定
**右键默认不触发控件**（桌面习惯）。框架在分发层拦截非左键的 Down/Up；仅需右键的控件 override `Widget::wants_right_click() -> true`。新控件**默认即正确**。

**命中外扩** `Widget::hit_slop() -> Insets`（默认零）：命中区在节点矩形外再扩一圈，不影响布局。给「看起来细、
手上要好抓」的控件用——表格列宽手柄就是插在两列之间的**零宽**节点，靠它向两侧各扩 4px。外扩部分会与相邻兄弟
重叠，要压过兄弟还须让节点先于它们受测（框架内部的 `raised`）。声明了外扩的零宽 / 零高节点照常绘制（可画到
矩形之外），没声明的空矩形节点仍跳过绘制。

### 8.5 跨线程更新

**信号只能在 UI 线程使用。** `Signal<T>` 的存储是线程局部的，句柄刻意实现为 `!Send`——
把它 `move` 进 `std::thread::spawn` 是**编译错误**，不是运行期静默丢值：

```rust
let s = signal(1i32);
std::thread::spawn(move || s.set(42));   // ❌ 编译失败：Signal 不是 Send
```

正确做法是让后台线程发**消息**，回到 UI 线程再写信号。两种机制：

**`App::channel`**：建立类型化消息通道，签名
`channel<Msg: Send + 'static>(&mut self, on_message: impl FnMut(&mut EventCtx, Msg) + 'static) -> Sender<Msg>`。
`on_message` 回调在 UI 线程执行，可安全写信号；返回的 `Sender` 是 `Send + Sync + Clone`，可克隆
到任意后台线程，`send` 一次即唤醒 UI 渲染一帧。无消息时不唤醒（事件驱动、空闲零 CPU）。

**`App::on_interval`**：注册 UI 线程定时回调
（`on_interval(Duration, impl FnMut(&mut EventCtx) + 'static)`），
间隔内不占 CPU（平台定时器驱动）。可多次调用注册多个定时器。
回调**只在改了东西时才重绘**——写过信号（整窗）、经 ctx 请求了副作用（toast、`mark_dirty`、
关窗……），或调了运行期句柄（主题 / 语言 / 热键 / 托盘）；什么都没做的 tick 不出帧，看门狗式
轮询不会破坏空闲零 CPU。经 `ctx.tree_mut()` 直接改树不在此列，须自行 `ctx.mark_layout_dirty()`。
窗口隐藏（收进托盘）或最小化时定时器照常触发，回调里的意图——托盘提示与图标、`ctx.show_window()`、
关窗等——在 Windows 上当场落地，不必等窗口露面；写过的信号则照旧留到窗口再显示时那一帧才画出来。
两点例外：**对话框**（`request_pick_file`、`defer_blocking` 等）仍等窗口露面才弹，但同一回调里
调了 `ctx.show_window()`、或请求了关窗时当场执行（关窗前照旧先跑完它们，「退出前保存」不会丢）；
`ctx.maximize()` 这类窗口操作会让隐藏的窗口随之显示出来。

**两个回调都收 `EventCtx`**，因为「写信号」只够表达控件自己的状态：后台任务完成要弹一条
轻提示、定时器到点要关窗、拿到结果后要接着弹个原生对话框——toast 是宿主浮层、关窗与对话框
是宿主能力，都没有信号可绑，没有 ctx 就**表达不出来**。ctx 的 `self_id` 是**根节点**
（这些回调不属于任何控件）：`ctx.bounds()` 即整个客户区、`ctx.mark_dirty()` 相当于整窗失效，
`ctx.capture()` 无效（没有指针事件可捕获）。其余方法（`toast*` / `tree_mut` / `request_close` /
`defer_blocking` / 剪贴板 / 窗口显隐）与控件回调里完全一致。

通道里**每条消息各借一次 ctx**，所以一批消息里每条都能弹自己的 toast，不会互相覆盖。

注意 `channel` 是 `&mut self`，须在 `content`/`run` 之前调用（见 §2.1 两段式写法）。

```rust
use std::time::Duration;
use windui::prelude::*;

fn main() {
    let progress = signal(0.0f32);
    let clock = signal(String::from("已运行 0 秒"));
    let ticks = signal(0u32);

    let mut app = App::new("后台任务", 360, 180);

    // 后台线程只持有 Sender（Send）；on_message 在 UI 线程写信号，
    // 并可经 ctx 发出宿主级反馈（这里：完成时弹一条轻提示）
    let tx = app.channel::<f32>(move |ctx, p| {
        progress.set(p);
        if p >= 1.0 {
            ctx.toast_ok("下载完成");
        }
    });
    std::thread::spawn(move || {
        for i in 1..=100 {
            std::thread::sleep(Duration::from_millis(40));
            if tx.send(i as f32 / 100.0).is_err() {
                break;                       // 窗口已关，通道断开
            }
        }
    });

    let ui = Element::col()
        .fill()
        .padding(20)
        .spacing(12)
        .child(Element::progress(progress).width_match())
        .child(Element::label_signal(clock).width_match());

    // on_interval 的回调也在 UI 线程，可直接写信号
    app.on_interval(Duration::from_secs(1), move |_ctx| {
        ticks.update(|v| *v += 1);
        clock.set(format!("已运行 {} 秒", ticks.get()));
    })
    .content(ui)
    .run();
}
```

信号只在 `on_message` / `on_interval` / 控件回调里写，框架自动在下一帧读取并渲染。
完整示例见 `examples/background_task.rs`。

### 8.6 阻塞式原生调用的时机

原生模态框（文件对话框、`MessageBoxW`）**不能在事件回调栈内同步弹**——它自带消息泵，
会与还没返回的事件分发冲突（表现为鼠标捕获错乱、对话框卡死）。框架给了两个入口：

| 场景 | 用什么 |
|---|---|
| 弹一个文件对话框 | `ctx.request_pick_file(dlg, on_result)` / `request_save_file` 等 |
| 需要连弹多个（选文件→校验→选目录→确认），或任意阻塞流程 | `ctx.defer_blocking(f)` |

两者都在事件分发**完全返回**后才执行闭包，闭包内可放心直接同步调 `PickDialog::pick_file()`
等阻塞 API。

文件对话框返回 `None` 有两种可能：用户取消，或对话框根本没弹出来。拿到 `None` 后（同一线程、
下一次弹框前）问 `PickDialog::last_pick_failed()` 区分，`true` 时应提示用户，取消时保持静默。
目前只有 Linux 会判出 `true`：rfd 走 xdg 门户、退 zenity，都不可用时静默返回 `None`；windui
据返回耗时（< 300ms）判为没弹出来，先试 kdialog，仍不行才置位并记一条 `warn`。

**哪里有 `ctx`**：所有控件回调，菜单项动作（`MenuItem::run` 的闭包，见 §8.2），
以及 App 级回调——`App::channel` 的 `on_message`、`App::on_interval`、`App::on_close_request`
（见 §8.5 / §8.7）。0.12.0 之前这些回调都拿不到 `ctx`，得绕道自由函数
`windui::app::defer_blocking(f)`——它现在已 `#[deprecated]`，一律改用 `ctx.defer_blocking(f)`。
托盘菜单项另有自己的 `TrayCtx`（显隐窗口 / 退出 / 气泡通知）；
`App::single_instance` 的回调仍是无 ctx 的 `FnMut(Vec<String>)`，原因与变通见 §8.7 末尾。

> 若你实现了自定义 `AppHandler` 并覆盖了 `take_dialog_request`，且代码里还留着已废弃的自由
> 函数，记得回退到 `crate::app::take_deferred()`，否则那条队列排入的闭包不会跑。

### 8.7 关闭请求与「确认退出」

`App::on_close_request(|ctx| -> bool)` 在**所有用户发起的关闭**上被调用——ESC（无对话框时）、
系统标题栏 ×、Alt+F4，以及无边框窗口的**自绘 ×**（`window_button(WindowButtonKind::Close)`，
它内部调 `ctx.request_close()`）。返回 `true` 放行、`false` 取消。

> 应用自己"已经决定"要关的地方用 `ctx.force_close()`，它**跳过**本拦截器：安装器要求本进程
> 退出、用户已经在你的确认框里选过"直接退出"——这些地方再问一遍轻则多问，重则死锁
> （安装器等窗口关、窗口等用户回答）。在拦截器回调内部调 `request_close()` 无效，宿主会忽略
> 以免自我递归。回调收 `EventCtx`，但**返回值是同步的**——平台在
`WM_CLOSE` / `windowShouldClose:` 里等这个 `bool`，而原生模态框自带消息泵，在这里同步弹
必然与宿主的泵打架（§8.6）。所以「弹确认框」的正确形状永远是：
**先返回 `false` 挡下这一次，再另起一条路把「确认」送回来**。

**推荐：应用内模态**（全同步、无额外管道）。`Element::dialog` 画在自己窗口里，没有第二个
消息泵；对话框的「退出」按钮走 `ctx.request_close()`，那是「应用已决定关闭」的入口，
不再经过拦截器，不会绕回来打转：

```rust
use windui::prelude::*;

fn main() {
    let dirty = signal(true);      // 有未保存的更改
    let asking = signal(false);    // 确认框是否显示

    let ui = Element::col().fill().child(Element::dialog(
        asking,
        Element::col()
            .padding(20)
            .spacing(12)
            .child(Element::label("有未保存的更改，确认退出？"))
            .child(Element::button("退出").on_click(move |ctx| {
                dirty.set(false);          // 放行下一次关闭请求
                ctx.request_close();
            })),
    ));

    App::new("编辑器", 480, 320)
        .on_close_request(move |_ctx| {
            if dirty.get() {
                asking.set(true);
                return false;              // 挡下这一次
            }
            true
        })
        .content(ui)
        .run();
}
```

**要原生 `MessageBoxW` 时**：`ctx.defer_blocking(f)` 把阻塞流程排到事件分发完全返回之后；
那个闭包不收 ctx（它跑在分发之外），确认结果经 `App::channel` 的 `Sender` 回到 UI 线程，
在 `on_message` 里用 ctx 收尾：

```rust
use windui::prelude::*;

fn main() {
    let mut app = App::new("编辑器", 480, 320);
    let tx = app.channel::<bool>(|ctx, ok| {
        if ok {
            ctx.request_close();
        }
    });
    app.on_close_request(move |ctx| {
        let tx = tx.clone();
        ctx.defer_blocking(move || {
            let ok = true;                 // 此处换成真正的原生确认框
            let _ = tx.send(ok);
        });
        false                              // 先挡下，等回程消息再关
    })
    .content(Element::col().fill())
    .run();
}
```

拦截器的其他常见用法：挡下关闭的同时 `ctx.toast("还有任务在跑")` 给个理由，
或经 `ctx.tree_mut()` 改树。与 `hide_on_close()` 的优先级关系见 §5「全局热键与启动即隐藏」。

**`App::single_instance` 的回调不收 ctx**：它不由主窗口驱动（Windows 上跑在独立的
message-only 窗口的 `wndproc` 里，macOS/Linux 上跑在派回主线程的块里），够不着宿主状态；
把窗口带到前台由平台层在回调返回后自动完成。需要 ctx 就自己搭一段回程——
`app.channel::<Vec<String>>(|ctx, argv| ..)` 拿到 `Sender`，在 `single_instance` 的回调里
`tx.send(argv)`。代价是延后到下一帧执行，而窗口隐藏时不出帧、消息会积压到窗口再显示为止
（托盘常驻应用尤其要注意），库不替你做这层转发正是为此。

Linux 上桌面启动器给的启动 id（`DESKTOP_STARTUP_ID` / `XDG_ACTIVATION_TOKEN`）由框架处理：
二次启动的进程把它随 argv 转给首实例（`on_second` 看不到），首实例凭它把窗口提到前台、让启动器
停止转圈。`App::run` 打开显示时会把这两个环境变量从本进程里删掉（不泄漏给子进程，与 GTK 一致）；
改环境要求那一刻没有别的线程直接调 libc 的 `getenv`。

### 8.8 多窗口

设置页、关于框这类独立子窗，在**任意控件回调**里开：

```rust
Element::button("设置…").on_click(move |ctx| {
    ctx.open_window(
        Window::new("设置", 560, 420)
            .centered(true)
            .min_size(360, 280)
            .content(move || settings_page()),   // 注意是闭包
    );
});
```

`Window` 的构建器与 `App` 同形（`new(title, w, h)` 起手、链式配置、`content` 收尾），
只有对子窗有意义的那几项：`resizable` / `centered` / `position` / `skip_taskbar` / `frameless` / `window_outline` /
`min_size` / `max_size` / `bg`。

**窗口尺寸上下限**（`App` 与 `Window` 同名）：`min_size(w, h)` / `max_size(w, h)` 约束的是**客户区**（逻辑 dp），用户拖拽缩放与最大化都受限；`0` 表示该轴不限，所以 `max_size(900, 0)` 只限宽。两者矛盾（某轴上限小于下限）时下限优先——窗口宁可大于上限，也不能小到操作不到内容。`resizable(false)` 的窗口固定为创建尺寸，不看这两项。Windows 走 `WM_GETMINMAXINFO`，X11 / Wayland 走 WM 尺寸提示，macOS 走 `setContentMin/MaxSize`。

**锁定宽高比**：`aspect_ratio(16, 9)`（`App` 与 `Window` 同名）让用户**拖边 / 角缩放**时客户区保持该比例，适合有固有内容比例的应用（视频播放器、图片 / 地图查看器、画中画）。分子分母任一为 0 即不锁。只约束交互缩放：最大化、全屏、初始尺寸不受影响（初始尺寸请自己按比例给）；`resizable(false)` 的窗口忽略它。Windows 拦 `WM_SIZING`（按客户区算，标题栏与边框不计入），X11 写 `WM_NORMAL_HINTS` 的比例提示（执行看窗口管理器，主流 WM 都认），macOS 用 `setContentAspectRatio:`；**Wayland 协议没有比例约束，该后端忽略**。与 `min_size` / `max_size` 同用时，比例修正之后系统仍会按上下限钳制，所以上下限最好本身就落在比例线上。

#### 指定位置、不进任务栏与置顶

浮窗、贴图、「在用户刚点的位置弹出」的小输入框，要自己定位置、也不该在任务栏占按钮：

```rust
Window::new("批注", 240, 120)
    .position(x, y)        // 外框左上角，优先于 centered
    .skip_taskbar(true)    // 不在任务栏占按钮
    .always_on_top(true)   // 浮在其他应用的普通窗口之上
    .frameless(true)
    .content(|| note_editor())
```

`App` 上同名的几项作用于主窗。各平台**能做就做、做不到就忽略**，不报错：

| | Windows | X11 | macOS | Wayland |
|---|---|---|---|---|
| `position(x, y)` | 物理像素，原点在主屏左上（可为负） | 物理像素，原点在虚拟桌面左上 | 点，原点在主屏左上 | 忽略（协议不允许应用定位） |
| `skip_taskbar` | `WS_EX_TOOLWINDOW`，同时退出 Alt+Tab | `SKIP_TASKBAR`，pager 里也不显示 | 退出「窗口」菜单与 ⌘\` 轮换 | 忽略 |
| `always_on_top` | `WS_EX_TOPMOST` | `_NET_WM_STATE_ABOVE`，隐藏再唤起后补回 | `NSFloatingWindowLevel` | 忽略 |

- **坐标是平台原生的屏幕坐标**，y 都向下（macOS 由框架换算 AppKit 的左下原点）。这类坐标
  多半来自全局钩子、系统光标位置等平台来源，原样传进来即可，不再二次换算。**框架不做钳制**——
  落在哪块屏、允许溢出多少只有应用知道；但 macOS 会把带标题栏的窗口挪到菜单栏以下。
- 不进任务栏的窗口最小化之后无处还原，故没设 `hide_on_minimize` 时不提供最小化（Windows
  去掉最小化按钮、X11 报为不可最小化，自绘标题栏的按钮随之隐藏）。
- Windows 的工具窗样式会让**带系统标题栏**的窗口换成窄标题栏（无图标），故 `skip_taskbar`
  多与 `frameless` 一起用。归属窗口（`owned` / `modal`）本就不占任务栏，不必再设。
- macOS 没有窗口级的任务栏按钮（Dock 图标是应用级的），`skip_taskbar` 取的是同一意图在这个
  平台上最近的对应。
- **读回位置、按显示器摆放**：`windui::event::window_rect(WindowTarget::Main)`（或
  `WindowTarget::Single(key)`）给出窗口外框的屏幕矩形，`windui::event::monitors()` 列出每块
  显示器的 `bounds` / `work_area`（扣掉任务栏、菜单栏、Dock）/ `scale` / `primary`。两者与
  `position` 同一坐标口径，读出来的值能原样传回。多屏摆放请逐块判断窗口落在哪块屏、按那块屏
  的 `work_area` 钳制，**别拿所有屏的包围盒当屏幕**——屏幕高度不一或错开摆放时包围盒里有大片
  空白，窗口会落到屏幕外。两者都向系统现查，界面线程上任何时机可调。Windows `GetWindowRect` /
  `EnumDisplayMonitors`，X11 根窗口坐标 + `_NET_FRAME_EXTENTS` / RandR 1.5 `GetMonitors` 与
  `_NET_WORKAREA`（X11 没有逐屏 DPI，`scale` 各屏同为全局缩放；EWMH 也没有逐屏工作区，
  `work_area` 是桌面工作区与各屏求交的近似，面板只在较矮那块屏上时扣不掉），macOS `NSWindow.frame` /
  `NSScreen`；**Wayland** 的 `monitors()` 由 `wl_output` + `xdg-output` 事件推送得出（没有 xdg-output 时退回 `wl_output`），
  坐标是合成器的**逻辑坐标**而非物理像素，`scale` 取模式像素 / 逻辑像素（分数缩放也准），没有主屏概念
  故第一块当主屏，协议不暴露面板占用，`work_area` 等于整屏；**窗口位置协议不给**，`window_rect` 恒为 `None`，
  `position` 也无效——Wayland 下该 API 只用来判断屏数与尺寸，别指望摆位置。
  ```rust
  use windui::event::{monitors, window_rect, WindowTarget};
  // 迷你条贴到主窗所在那块屏的工作区右下角。
  if let Some(win) = window_rect(WindowTarget::Main) {
      let center = windui::geometry::Point::new(win.x + win.w / 2, win.y + win.h / 2);
      if let Some(m) = monitors().into_iter().find(|m| m.bounds.contains(center)) {
          let (x, y) = (m.work_area.right() - 240, m.work_area.bottom() - 60);
          // ctx.open_window(Window::new("迷你条", 240, 60).position(x, y)…)
          let _ = (x, y);
      }
  }
  ```
- 运行期切换置顶用 `ctx.set_always_on_top(bool)`（控件回调里，作用于本窗口）。把窗口唤到前台
  不需要另一个方法：`ctx.show_window()` 就是显示并激活，最小化的会先还原。

完整示例见 `examples/window_attrs.rs`（连同不可缩放的无边框窗与高频跨线程消息，都是只有真窗口
才验证得了的行为）。

**`content` 收闭包而非建好的树**，两个理由：闭包在窗口**真正创建时**才求值，与
`open_window` 的排队语义一致（下方"时机"）；更要紧的是其间创建的 `Signal` 归这个窗口所有，
**窗口关闭时整批回收**。传一棵建好的树就晚了——那些信号在你写下 `Element::col()…` 的
那一刻就已经进了全局 arena，窗口关掉也没人收，反复开关设置窗会一轮轮累积。

**时机**：请求排队，平台在事件分发**完全返回**后才真正建窗。在回调里直接建窗会同步派发
`WM_NCCREATE`/`WM_SIZE` 重入窗口过程，那里再取一次窗口状态就是 `&mut` 别名——与 `WindowOp`、
原生对话框（§8.6）是同一条延后通道、同一个理由。同一个回调里连开多个窗合法，按调用顺序创建。

**三类东西，三种归属**：

| | 谁的 | 说明 |
|---|---|---|
| 主题句柄、托盘、全局热键、单实例、渲染后端 | **应用的** | 子窗自动跟随；换肤时所有窗口一起变 |
| `on_close_request`、`on_interval` | **每个窗口自己的** | 在 `Window` 上单独设，随该窗口生灭 |
| `App::channel` 的通道 | **主窗那次注册的** | 不复制给子窗（见下） |

```rust
Window::new("设置", 420, 320)
    .on_close_request(move |_| { if dirty.get() { asking.set(true); false } else { true } })
    .on_interval(Duration::from_millis(500), move |_| tick.set(tick.get() + 1))
    .content(|| settings_page())
```

关闭拦截器必须是每个窗口自己的——平台同步等这个 `bool`，问的是"**这个**窗口能不能关"，
主窗那份不会代管子窗。定时器则是随窗口生灭更干净：在主窗挂一个定时器去刷新子窗内容，
子窗关掉之后它还会一直跑。

**子窗没有自己的 `channel`**，也不需要：跨窗数据流走 `Signal` 更直接——主窗
`App::channel` 的回调里写信号，子窗读同一个句柄，变更经跨窗刷新上屏（下一小节）。
给子窗复制一份主窗的 pump 只会让同一条消息被处理两次。

**子窗也没有 `hide_on_close`**：隐藏后没有唤起途径（托盘唤的是主窗），只会留下一个
关不掉也看不见的窗口。

#### 单例窗口

设置页、关于框这类窗口通常只该有一个。`.single(key)` 让同一个键同时只存在一个窗口——
已经开着就**不再新建**，那个窗口被激活到前台（最小化的会还原）：

```rust
ctx.open_window(
    Window::new("设置", 420, 320)
        .single("settings")          // ← 同键只开一个
        .content(|| settings_page()),
);
```

不设 `.single` 就是默认行为：点几次开几个，各有各的状态。

判定由框架做，不要自己拿 `Signal` 记一个"开着没有"：

- 应用层挡得住重复开窗，却**没法把已有窗口拉到前台**——再点一次什么都不发生，
  看起来像按钮坏了；
- 键随窗口登记表自动释放，`ctx.request_close()` 这种绕过 `on_close_request` 的关闭
  路径也不会漏复位。自己记标记就会漏，然后那个窗口再也开不出来。

判定发生在**内容构建之前**：已有同键窗口时，`content` 闭包根本不运行——既不白搭一棵
控件树，闭包里的副作用也不会重复执行。已有窗口的配置不会被后续请求更新（标题、尺寸、
内容都保持第一次那份）：单例的语义是"就是那一个窗口"，按新配置重建反而丢掉用户在里面
输了一半的东西。

#### 跨窗共享状态

不需要任何额外机制——`Signal` 是 `Copy` 句柄，传进子窗即可，两边读写同一份：

```rust
let name = signal(String::from("世界"));
// 主窗显示
Element::label(name)
// 子窗编辑：改它，主窗同步刷新
Window::new("设置", 420, 320).content(move || Element::text_input(name, "名字"))
```

**退出语义**：关掉**最后一个**窗口才退出进程。主窗可以先关、留着子窗继续用；托盘菜单的
「退出」会销毁全部窗口。

**平台**：Windows、macOS 与 Linux 均已实现，语义一致（开窗、独立关闭、各窗自己的
`on_close_request`/`on_interval`、跨窗共享 `Signal`、换肤联动、关掉最后一个才退出）。

**截图验证**：`--screenshot` 走离屏路径、不开真窗口，但合成交互（`--click X Y`）开出的子窗
**各自也会出一张**（`out.png` → `out-1.png`、`out-2.png`），故多窗口界面照样能做自动化视觉回归。
单例窗口在这里同样只出一张——出几张图与真跑开几个窗口一致，否则比对的就不是实际界面。

可运行示例：`examples/multi_window.rs`。

---

## 9. 扩展：自定义控件

实现 `Widget` trait，挂到 `Element::leaf().widget(...)`（或空容器 `col`/`row`/`stack` 的
`.widget()`）。

⚠️ 一个节点只有一个 widget 槽，故 `.widget()` **只能挂到还没有控件的节点上**。挂到
`button`/`label`/`slider` 这类控件，或 `scroll`/`table_*`/`list_signal` 这类内部已挂了控件的
组合构造器上，会把原控件替换掉——debug 下 `debug_assert` 会带调用点报错。要在控件旁边加
自绘内容，用容器把两者并排：`Element::row().child(按钮).child(Element::leaf().widget(自定义))`。

`Widget` 是**纯内容接口**——不持有、不访问树。所有方法都有默认实现，按需覆盖：

```rust
use windui::core::{Widget, EventCtx};
use windui::event::{Event, PointerKind};
use windui::geometry::{Size, Rect, Color};
use windui::render::{Canvas, Paint};
use windui::style::Style;
use windui::text::TextEngine;

use windui::signal::{signal, Signal};

struct Dot { on: Signal<bool> }

impl Widget for Dot {
    // ① 测量：返回内容固有尺寸（不含 padding）
    fn measure(&self, _avail: Size, _style: &Style, _text: &mut dyn TextEngine) -> Size {
        Size::new(24, 24)
    }

    // ② 绘制：bounds=节点全矩形, content=扣 padding 后的内容矩形，
    //    focused=本节点是否持有键盘焦点，enabled=有效启用态（已并入父链继承，据此置灰）
    fn paint(&self, _bounds: Rect, content: Rect, _focused: bool, enabled: bool,
             canvas: &mut dyn Canvas, _style: &Style) {
        let c = match (self.on.get(), enabled) {
            (_, false) => Color::hex(0xE0E0E0),   // 禁用置灰
            (true, _) => Color::hex(0x2ECC71),
            (false, _) => Color::hex(0xCCCCCC),
        };
        let cx = content.x as f32 + content.w as f32 / 2.0;
        let cy = content.y as f32 + content.h as f32 / 2.0;
        canvas.fill_circle(cx, cy, 10.0, &Paint::fill(c));
    }

    // ③ 事件：返回是否消费（消费则停止冒泡）
    fn on_event(&mut self, _ctx: &mut EventCtx, ev: &Event) -> bool {
        if let Event::Pointer(p) = ev {
            if p.kind == PointerKind::Up && p.button == windui::event::MouseButton::Left {
                self.on.set(!self.on.get());   // 写信号自动请求重绘，无需 ctx.mark_dirty()
                return true;
            }
        }
        false
    }

    fn focusable(&self) -> bool { true }   // 可选：加入 Tab 导航
}

// 使用
let state = signal(false);
let dot = Element::leaf().widget(Dot { on: state });
```

**三阶段契约**：`measure`（算固有尺寸）→ 框架 `arrange`（定位，你不参与）→ `paint`（在分配到的 `bounds`/`content` 内绘制）。坐标在 `on_event` 收到的是**逻辑坐标**（已 ÷DPI scale）。

⚠️ `paint` 是 **6 参**（`bounds, content, focused, enabled, canvas, style`）。漏掉 `enabled`
不会有友好的报错，只会是一条"方法不属于该 trait"的编译错误——照本节抄即可。

**何时还需要 `ctx.mark_dirty()`**：只有当控件改的是**自身持有的非信号状态**（hover/press
标志、拖动偏移等）时才需要显式请求重绘。改 `Signal` 一律自动触发。

**写信号重绘多大一块**：指针按下 / 抬起与键盘事件里写了信号，宿主整窗重绘——信号可能被任何
节点读，读者不在脏区里就停在旧值；悬停（Move）只重绘本控件。**收字的文本控件**打字频率高、
写的是自己的正文，值得只重绘自己：覆盖 `Widget::keys_damage_self_only() -> true`（默认等于
`accepts_text()`），同时把转交给应用的回调（提交、导航键之类）放进 `ctx.app_callback(|ctx| ..)`
里跑——回调写了信号它就升整窗，否则那些回调改的命中计数、别处的标记都不会刷新。

**`EventCtx` 能力**：`mark_dirty()` 重绘、`bounds()` 取绝对矩形、`capture()/release_capture()` 拖拽捕获、`request_focus()/release_focus()/request_close()`、`scroll_by()/set_scroll()/scroll_metrics()`、`clipboard_get()/clipboard_set()`、`show_menu()/show_context_menu()/show_menu_request()`、`set_bg()`。

**`Canvas` 图元**：`fill_rect`、`fill_round_rect`、`stroke_round_rect`、`draw_line`、`fill_circle`、`fill_polygon`、`draw_text`、`measure_text`、`text_advance`、`save/restore/clip_rect`（裁剪用 save→clip_rect→绘制→restore）、`push_layer(opacity)/pop_layer`（整体半透明）。坐标为 f32 绝对窗口坐标。

**离屏层给出范围**：`push_layer_in(opacity, bounds)` 同 `push_layer`，但告知层内容只落在 `bounds`
（逻辑坐标）之内，软件后端据此只开那么大的离屏缓冲（而不是整窗）、D2D 据此分配层资源。范围要给足——
含投影（软件后端的投影外延是 3×模糊半径）、焦点环与子孙偏移，超出部分可能被丢弃。`save` / `restore`
不得跨 `push_layer*` / `pop_layer` 配对（层内的 save 在出层前 restore），debug 构建下会断言。

**多边形用 `fill_polygon(contours, paint)`**：`contours` 每项是一个闭合轮廓（首尾自动相连），按非零环绕
规则填充——要挖洞就让内圈与外圈方向相反，圆盘相减、带孔图标、齿轮都是一次调用。软件后端与 Windows D2D
后端是真正的路径光栅化（双向抗锯齿、支持渐变）；GPU 后端走逐物理行扫描兜底，上下沿是物理像素台阶、
渐变退为 `paint.color` 的纯色（经 `Paint::gradient` 构造时即首个色标）。演示：`fullshowcase` 的「图片」页。

**自绘排版要用 `text_advance`，不要用 `measure_text().w`**：后者是向上取整的整数，每个字符串最多多出
1 逻辑像素，逐字建宽度表时误差按一行字数累积，折行、光标、点击落位整体偏移。`text_advance` 返回
单行宽度（逻辑单位、含尾随空白、不取整），与本画布绘制同一次排版；物理宽 = 它 × `dpi_scale()`。`text` 不应含
换行。建表与画字用同一个画布——Windows D2D 后端按逻辑字号排版，与文字引擎上的同名方法 `TextEngine::advance`
（按物理字号排版）可差零点几像素。

**持续动画**：在 `paint` 中调用 `windui::anim::request_repaint()` 即请求下一帧；框架会按显示器刷新率（≤60fps）驱动，停止请求即回到零 CPU 空闲。

**定时动画**：画面每帧都在变时（补间、进度条）用上面那个；若下一次变化在若干毫秒之后
（闪烁、秒级刷新的时钟），改用 `anim::request_repaint_in_after(rect, delay_ms)` 报出截止，
框架会一直睡到那时才唤醒——文本光标正是靠它把方波闪烁的开销降到接近静态（实测同一界面
2.2% → 0.3% 单核）。宿主取本帧所有请求里**最早**的那个，故同窗口里只要还有别的控件在
连续动画，你报的截止就被压回满帧配速，不存在"某个控件把整窗睡过去"。
**报早了只是白付几帧，报晚了会让动画卡在旧画面上**——拿不准就传 0。

**补间**：自绘控件的状态过渡用 `anim::Transition<T>`（`T` 为 `f32` / `Color` / `Point` / `Size` /
`Rect` / `Insets`），存进 `Cell`，在 `paint` 里据当前状态改向、取值——取值时仍在过渡中会自动请求下一帧：

```rust
use windui::anim::{Easing, Transition};
// 字段：knob: Cell<Transition<f32>>，构造时 Cell::new(Transition::new(0.0).movement())
let th = windui::theme::current();
let mut tr = self.knob.get();
let target = if on { 1.0 } else { 0.0 };
if tr.target() != target {
    tr.retarget(target, th.anim.normal(), th.anim.easing());   // 时间曲线
    // 或 tr.retarget_spring(target, th.anim.spring());          // 弹簧：中途改向继承速度
}
let x = tr.animate();
self.knob.set(tr);
```

- **隐藏期间的状态变化**：补间只在 `paint` 里改向，控件被隐藏（或在隐藏的祖先之下）期间状态被程序改过，
  露出来时会补播一段过渡。需要避免时实现 `Widget::settle_offscreen(&mut self)`，在里面用
  `Transition::settle(当前状态对应的值)` 落定——框架在节点不在绘制路径上时，每次结构变化后调用它。
- **曲线**：`Easing::{Linear, EaseIn, EaseOut, EaseInOut}`、`Easing::CubicBezier(x1, y1, x2, y2)`
  （同 CSS），以及预置 `Easing::STANDARD`（进场/展开/状态切换）、`DECELERATE`（进场）、`ACCELERATE`（离场）。
- **弹簧**：`Spring { response_ms, damping }`，预置 `SMOOTH`（不过冲，默认）/ `SNAPPY` / `BOUNCY`。
  时长由参数决定；中途改向**继承当前速度**，悬停快速进出、开关连点时不会有"速度突然归零"的折角——
  高频打断的反馈优先用它。
- **主题 token**：`theme.anim` 的 `fast()/normal()/slow()`（120/200/300ms）、`easing()`、`spring()`，
  TOML 可配：

  ```toml
  [anim]
  normal = 180
  easing = { cubic_bezier = [0.4, 0.0, 0.2, 1.0] }   # 或 easing = "ease_out"
  spring = { response_ms = 260.0, damping = 0.9 }
  ```

**动效档位**（`MotionLevel`）：`Full` 全开；`Reduced` 只让**位移类**补间（构造时标了
`.movement()` 的：位置、尺寸、展开高度）瞬时到位，颜色与透明度渐变保留；`Off` 全部瞬时收敛、不续帧。
触摸惯性同样遵守：`Reduced` 只滑行不回弹，`Off` 松手即停。
默认随系统：系统要求减弱动效（Windows「显示动画」关、macOS「减弱动态效果」开、GNOME
`enable-animations` 关）时落到 `App::reduced_motion(..)` 指定的档位，默认 `Reduced`；不要求时 `Full`。

```rust
App::new("t", 400, 300)
    .reduced_motion(MotionLevel::Off)   // 系统要求减弱时干脆全关
    // .motion(MotionLevel::Full)       // 或强制档位，无视系统（.animations(bool) 是它的简写）
```

**进出场**（`Element::transition(Presence)`）：节点经 `visible_*` / `popup` 显示时淡入、滑入，隐藏时先
淡出、滑出再消失——不必写控件：

```rust
Element::label("已保存")
    .visible_signal(saved)
    .transition(Presence::fade().slide(0, -6))   // 也可 .duration(enter_ms, exit_ms)
```

- 离场期间**继续占位**（同级不会在第一帧就补位、与残影叠在一起），但已**点不到、拿不到焦点**；
  播完才把空间让出来。
- 祖先离场时，子孙里声明了过渡的节点一起离场——`dialog` 就是"遮罩连同面板淡出、面板同时下沉"。
- 首次出现不回放进场；藏在未弹出的对话框里的节点，第一次弹出时照常进场。
- 时长默认取主题：进场 `anim.normal()` + `anim.easing()`，离场 `anim.fast()` + `Easing::ACCELERATE`。
- 减弱动效档位下只淡不滑；动画关闭时与不声明过渡逐帧一致。
- 滑动期间命中按**终位**算（进场那一两百毫秒里点击落在最终位置）。
- 不在绘制路径上时发生的显隐（切走的标签页里、被对话框收起的浮层）就地落定，露出来时不补播。
- **展开**：`Presence::expand()`（预置 `Presence::reveal()` = 淡入 + 展开）让占位高度随进度从 0 长到
  自然高度，子树按自然尺寸排、裁到当前高度，同级平滑让位。`collapsible` / `accordion` 的内容默认就是
  `reveal()`，标题头箭头随之旋转。
- **缩放**：`Presence::scale(from)` 显示时从 `from` 倍（以节点中心为支点）缩放到原大，隐藏时反向；只支持
  缩小进场（`from` 钳到 0.5～1）。缩放发生在合成阶段，布局与命中按原大算；减弱动效档位下不缩放；Windows 的
  D2D 后端忽略缩放——只声明了缩放的过渡在那里没有可见效果（对话框面板即如此，只剩遮罩淡入）。
- 内置接入：`dialog` / `dialog_panel`（遮罩淡入 + 面板从 0.96 倍放大）、`popup` 浮层（默认
  `Presence::popover()`：淡入 + 自上 4px 落下；要瞬显就给内容声明 `.transition(Presence::default())`）、
  下拉 / 右键 / 菜单栏菜单与悬停提示（只淡入，收起瞬时）。

**样式过渡**（`Element::animate_style()`，对应 CSS `transition`）：背景色与不透明度的变化平滑过渡，不论
变化来自 `bg_when(|| 颜色)` / `opacity_when(|| 值)`（随状态变的背景与不透明度，读信号即可）还是事件里的
`ctx.set_bg(..)`。渐变背景直接切换；颜色与透明度不是位移，减弱动效档位下照常过渡。

```rust
Element::row()
    .bg_when(move || if alert.get() { Color::hex(0xFDE2E1) } else { Color::WHITE })
    .animate_style()
```

- `bg_when` / `opacity_when` 的值进结构签名，重排后值变了即整窗重绘——读它们的节点不在事件的脏区里
  也会刷新（同 `fg_role_signal`）。同一处残留约束：指针 `Move` 刻意不置重排，在自定义控件的 Move 分支里改
  别的节点读的信号不会自动升整窗，请自行 `ctx.mark_dirty_all()`（`mark_dirty()` 只失效本节点）。
- 优先级：`bg_when` 压过 `bg` / `bg_role`，也压过事件里的 `ctx.set_bg`（后者在 `bg_when` 节点上无效）。
- 要跟随主题就在闭包里读 `windui::theme::current().palette`（闭包在绘制期求值），别写死颜色。
- 换主题时样式过渡直接落定（前景文字是瞬变的，背景慢慢淡过去中途会"浅字配浅底"）。
- `opacity_when` 为 0 时节点仍占位、可点、可聚焦（同 CSS）；要真正隐藏用 `visible_when`。不透明度 < 1 的
  子树常驻离屏层（与静态 `opacity` 同价），静止态别长期停在 < 1。

**高度过渡**（`Element::animate_height()`）：内容的自然高度变化时（换了文字、子项显隐），占位高度平滑
跟过去，而不是一帧跳变。只管高度；过渡期每帧重排一次，用在面板、卡片上，别挂在长列表的每一行。

```rust
Element::col().animate_height()
    .child(summary)
    .child(details.visible_signal(more))   // more 一变，卡片高度平滑伸缩
```

**滑动选中高亮**（`Element::slide_highlight()`）：容器在子节点之前画一块选中底，选中行换了时从旧行**滑**到新行
（时长 `anim.normal()`、曲线 `anim.easing()`，随主题），而不是旧行淡出、新行淡入。选中行由后代控件经
`Widget::slide_highlight()` 自报样式并不再自己画选中底，容器深度优先取第一个。`list_pill` 已接入；自写行控件要用，
需实现该方法并在选中时不画自己的选中底。自己用元素拼的行（图标 + 文字的侧栏项）不必写控件：给行元素挂
`Element::slide_target(|| 选中时 Some(HighlightSpec{…}))`，颜色在闭包里读 `theme::current()` 以跟随换主题，
选中行自己同样不画底（见 `examples/settings.rs` 侧栏）。同一行因布局变化挪位置（手风琴展开、窗口缩放）时瞬时跟随，不补间；
减弱动效下瞬时到位。

**布局过渡**（`Element::animate_layout()`，即 FLIP）：节点的布局位置变了（前面的兄弟显隐、增删，
换行布局重新折行），就从旧位置滑到新位置。只管位置，尺寸照常一帧到位。

```rust
Element::col()
    .child(hint.visible_signal(show).transition(Presence::fade()))
    .child(rest.animate_layout())   // hint 显隐时 rest 滑过去让位，而不是跳过去
```

- 过渡中**命中与焦点按最终布局**：偏移只在绘制时叠加，点下去落到的是终点位置上的节点。
- 不过渡的位移：滚动、窗口改尺寸、展开 / 高度过渡推着走的位移（前面的兄弟展开、居中容器
  里别的项展开——那本身已平滑，跟随不追赶；祖先自己的高度过渡只裁剪、不算）、`offset`（拖拽让位）。这些发生在过渡途中时，正在播的那段
  照常收尾。父子都声明时子只过渡相对父的部分，不会叠两遍。减弱动效档下瞬时到位。
- 别挂在逐帧改布局位置的节点上（`place_fn` 跟指针拖动）：每帧起一段新过渡，会拖在指针后面。过渡途中
  锚在它上面的下拉浮层、提示按最终位置定位。
- 节点要**活过**那次布局变化才有旧位置可比：`list_signal` 按键复用行，挂在行上有效（`animate_item`
  一并带上增删过渡，见 §6.5）；`host_signal` 每次整批重建，挂了无效。

运行期用 `anim::set_motion_level(..)` 切换。调试曲线时设环境变量 `WINDUI_ANIM_SCALE=5` 把所有补间
放慢 5 倍（只影响补间，双击/长按等时长判定仍按真实时间）。截图默认等过渡收尾；要截中间帧加
`--anim-at <ms>`，截的是最后一次合成交互之后第 ms 毫秒那一帧（时钟被钉住，结果与机器快慢无关）：

```bash
cargo run --example animation -- --screenshot mid.png --click 240 412 --anim-at 80
```

### 9.1 可编辑文本控件：接住输入法合成串

自绘的可编辑文本控件（不是用 `TextInput` 的那种）要显示输入法未上屏的合成串
（拼音等，即 preedit / marked text），需覆盖三个方法：

```rust
fn set_preedit(&mut self, pe: &windui::event::Preedit) { /* 存起来，paint 时插在光标处画 */ }
fn selection_range(&self) -> Option<(usize, usize)> { /* 当前选区，字符索引 */ }
fn ime_text(&self) -> Option<String> { /* 已提交正文，供 IME 重转换/联想；密码框返回 None */ }
fn ime_hints(&self) -> ImeHints { /* 可选：多行 / 密码，平台据此给输入法内容提示（默认单行普通） */ }
```

`Preedit` 带 `text`（合成串）、`caret`（合成串**内部**的光标位置）、`sel`（选中分句，
日文分节转换用）。索引单位一律是**字符**，平台层已把 UTF-16 码元换算掉。

**为什么控件得自己画**：macOS 的 `NSTextInputClient` 把绘制 marked text 的责任完全交给
客户端，系统绝不代画；Windows 的 IMM32 则默认是系统 IME 自己画。所以走的是两条互斥的
SPI——win32 默认走 `set_composing`（只给一个布尔，控件据此**藏起**自绘光标消除双光标），
macOS / Linux 走 `set_preedit`（给整串，控件**画出来**）。控件两个都覆盖即可，框架保证只调其中一条；
两边都自绘会在 Windows 上出现双份合成串。

**Windows 内联组合串（可选）**：`App::ime_inline(true)` 让 win32 也走 `set_preedit`——请输入法别画
组合窗，组合串由控件画（跟随控件字体、颜色与主题，深色主题下不再是白底浮层），候选窗仍由输入法画。
默认关闭：个别输入法不理会这个请求，会出现两份组合串。开启后，经 TSF 的输入法在设置里配置的
下划线线型（点线、实线、虚线、波浪线）、粗细与颜色会照着画，见下面的 `Preedit::spans`。

绘制惯例：合成串带下划线，选中分句那段加粗；光标画在 `caret` 处且恒实心不闪烁。`Preedit::spans`
非空时（输入法指定了逐段样式，`PreeditSpan`：`underline: UnderlineStyle`、`bold`、`line` / `fg` / `bg`
三种颜色，`None` 回退默认）按它画，此时 `sel` 不再决定粗细，没被覆盖的字不加修饰；目前只有 win32 内联
模式会给，读不到时为空。
可参考 `TextInput` 的实现与 `docs/ime-preedit-design.md`。

**覆盖 `ime_caret`**：返回控件内光标的位置与行高（逻辑坐标、相对节点左上角），平台据此定位
合成窗与候选窗。它同时是 `accepts_ime()` 的默认判据——**焦点控件不接受输入法（按钮、列表、无焦点）
或是密码框（`ime_hints().password`）时，Windows 上窗口摘掉输入法上下文**，免得中文输入法在按钮上
打出无处可去的组合串、在密码框里联想记忆。所以自绘文本控件要么覆盖 `ime_caret`，要么在没有光标
可报时覆盖 `fn accepts_ime(&self) -> bool { true }`（候选窗退回输入法自己的默认位置）；两者都不做的
话在 Windows 上收不到输入法输入。只读文本框覆盖为 `false`。组合中焦点换到别的控件时，这次组合被取消。

**组合中按下鼠标**：由 `App::ime_interrupt(ImeInterrupt)` 决定未上屏的串怎么办——默认 `Commit` 先上屏到
原位置再处理点击（与 Chrome / Firefox 一致）；`Cancel` 丢掉；`Ime` 交给输入法自己决定（微软拼音上屏、有的输入法让
组合跟着新光标走）。各家输入法原本行为不一，默认值把它们统一成同一种手感。目前只在 Windows 生效；
少数输入法在框架收到点击前就已自己上屏，`Cancel` / `Ime` 对它们不起作用。

### 9.2 测试收 `EventCtx` 的回调

`EventCtx` 由宿主在真实分发路径上借出，字段私有、你造不出来。要在单元测试里跑一段收 ctx 的回调（菜单动作、`App::channel` 的 on_message、`Widget::on_event`），用 `windui::testing`：

```rust
// 借一棵最小树的 ctx 跑闭包，副作用按 DispatchResult 交回
let res = windui::testing::run_with_ctx(|ctx| action(ctx));
assert_eq!(res.toast.map(|t| t.text).as_deref(), Some("已复制"));
assert!(res.close);            // 关窗请求
assert!(res.dialog.is_some()); // 原生对话框请求

// 要真实几何 / 要在回调跑完后检查树，用自己的树
let res = windui::testing::run_with_ctx_in(&mut tree, node_id, |ctx| ...);
```

没有它的话，"这一项点下去确实弹了 toast"只能退化成"把回调体抽成不收 ctx 的具名函数、再断言那个函数"——测的是抽出来的那一半，回调有没有接对反而没人管。**仅用于测试**：自己造的树没有宿主去消费这些副作用，toast 不会显示、关窗请求不会生效。

**运行期句柄的测试构造口**：`ThemeHandle` / `HotkeyHandle` 真实只能从 `App` 取，而 `App`
在测试里建不起来（要开窗口）。后果不是「换肤那部分测不了」，而是**整个持有句柄的状态
结构测不了**——造不出实例，它所有的方法都跟着一起测不了。用 `detached()`：

```rust
struct Settings { theme: ThemeHandle, hotkey: HotkeyHandle, /* .. */ }

let s = Settings {
    theme: ThemeHandle::detached(Theme::default()),   // 不连宿主；set/update/current 行为一致
    hotkey: HotkeyHandle::detached(),                 // set/set_enabled 照常排队，无人消费
};
assert_eq!(s.theme.current().palette.accent, ..);
assert_eq!(s.hotkey.pending_ops(), vec![HotkeyOp::Rebind(want)]);
```

`pending_ops()` **只读不取走**，故对真句柄调用也安全（不会把宿主该执行的改绑偷掉），
且只报本句柄 id 的那些。

**托盘与热键回调**：两者收的不是 `EventCtx`，各有自己的借出口。托盘往往是常驻工具
**唯一的退出途径**，`|ctx| ctx.quit()` 这类回调此前一行测试都写不了。

```rust
use windui::platform::TrayAction;
use windui::event::WindowOp;

// 托盘菜单项：返回它请求的意图（按调用顺序累积）
assert_eq!(
    windui::testing::run_with_tray_ctx(TrayMenuItem::item("退出", |ctx| ctx.quit())),
    vec![TrayAction::Quit],
);
// on_left_click 这类直接持有的闭包
let acts = windui::testing::run_with_tray_ctx_fn(|ctx| { ctx.notify("已同步", "3 条"); ctx.show_window(); });

// 全局热键回调：只存最后一个意图，故返回 Option 而非 Vec
assert_eq!(windui::testing::run_with_hotkey_ctx(|ctx| ctx.show_window()), Some(WindowOp::Show));
```

这三个与平台层走**同一条** `invoke` 路径——测的是生产路径，不是一份形似的复制品。

---

### 9.3 用工作量计数守性能

`Tree::work_stats()` 返回树上累计的 `WorkStats`：`layouts`（整树布局次数）、`measured` /
`arranged`（节点 measure / arrange 次数）、`painted`（控件 `paint` 被调用次数，局部重绘裁掉的
不计）、`text_measures`（布局期文字测量次数）。前后各取一次、用 `since` 相减，就是这段代码
做了多少活：

```rust
let before = tree.work_stats();
// …分发一次按键、跑一次布局与绘制…
let w = tree.work_stats().since(before);
assert!(w.layouts <= 1, "一次按键至多整树重排一次：{w:?}");
```

断言**次数**而不是耗时：耗时在 CI 上随机抖，次数是确定的。自定义控件若在 `paint` 里每帧都
`request_repaint`、或一次交互触发了多次重排，这种断言能当场抓住。真窗口里设 `WINDUI_PROF=1`，
每帧画像也带同一组计数。

截图路径另有两个检视用的参数（完整列表见 `docs/DEVELOPMENT.md`）：`--dump-tree` 把控件树
（类型、矩形、焦点、画出的字）打到标准输出；`--click-on <文字>` 按界面上画着的字点击，不用量坐标。

## 10. 第三方开发规范（Do / Don't）

**Do**
- ✅ 状态用 `signal(初值)` 造 `Signal<T>`，在外部创建、按值传进控件与回调（`Copy`，不用 `clone`）。
- ✅ 成体系视觉走 `Theme`，一次性微调走内联 `Style` 修饰符；要跟随运行期换主题的颜色用 `Role`（`fg_role`/`bg_role`/`border_role`）。
- ✅ 自定义控件实现 `Widget`，`paint` 读 `theme::current()` 而非硬编码颜色（与内建控件一致）。
- ✅ 滚动内容放进 `Element::scroll()`，触摸/惯性自动可用。
- ✅ 行数会变的列表交给 `list_signal` / `host_signal`，把整份数据 `set` 回信号（见 §6.5）。
- ✅ 回调里只改信号状态，靠下一帧反映，不要试图直接操作节点树。
- ✅ 横向/纵向"占剩余空间"用 `.weight(n)`。

**Don't**
- ❌ 不要在 `on_click`/`on_event` 里长时间阻塞（同步渲染，会卡 UI 线程）；要弹原生模态框走 §8.6。
- ❌ 不要给 `Label` 写死 `.height(N)`——它会自己算换行后的内容高度，写死会让长文案被静默截断。
- ❌ 不要用 `.width_match()` / `.fill()` 表达"占父容器的剩余宽度"——那是"取父容器全宽"，会溢出（见 §6.2）。
- ❌ 不要在构建期把 `Role` 解析成 `Color` 再 `.fg(c)`——那样换主题不跟随。
- ❌ 不要把 `Signal` 搬进后台线程（编译不过），跨线程更新走 `App::channel`（见 §8.5）。
- ❌ 不要把 text_input 专属修饰符（`password/multiline/wrap`）链到其他控件——debug 期会 panic 提示误用。
- ❌ 不要假设 `Widget` 能访问父/子节点——它是纯内容接口，跨节点协调走共享状态。
- ❌ 不要在控件里写死颜色/间距/字号——破坏主题一致性。

---

## 11. 已知约束

**功能约束**
- 默认 CPU 软光栅，适合中小工具；不适合大面积高频全屏动画。Windows 与 macOS 各有可 opt-in 的
  GPU 后端：Windows 走 Direct2D（feature `d2d`，默认开），macOS 走 wgpu/Metal（默认编入）；
  Linux 窗口模式暂只有软光栅。见 §5。
- `list` 当前每行是独立 Tab 停靠点，超长列表会拉长焦点链（计划：单 Tab 停靠 + 方向键导航）。
- `list_signal` 按键复用行，但**数据变了的那一行**仍是重建，行内未提交的临时状态随之丢失；
  `host_signal` 每次整批重建（见 §6.5）。
- 表格扩展修饰符只对部分表格变体生效，误用时 debug 期 panic、release 静默忽略——见 §5 的适用矩阵。
- **虚拟滚动要求行高固定**，且 Tab 焦点环只覆盖已渲染的行、行内部临时状态随重建重置、
  与拖拽重排互斥（见 §6.6 的限制表）。几百行以内用 `list_signal` 更省心。
- `Signal` 只能在 UI 线程使用（`!Send`），跨线程更新走 `App::channel`（见 §8.5）。
- **离屏层上的文字没有 ClearType**：子树 `opacity()` 与半透明文字色都要经离屏层合成，
  而次像素抗锯齿要求每个通道各有一个 alpha、RGBA 只有一个，层内因此退化为灰度抗锯齿
  （浏览器给 `opacity` 子树的也是这个取舍）。小字号下会觉得比不透明路径略"细"。
  两个后端都如此，与 GPU 与否无关。全不透明的常规路径不受影响。
- **信号槽位回收只覆盖库内四处**：`list_signal`（按行）/ `host_signal`（整批）、
  `reorder_list_signal` 的行源、可排序表格的表头与正文，以及**子窗内容构建期**
  （`Window::content` 的闭包内，随窗口关闭整批回收，见 §8.8）。作用域外的 `signal()` **永不回收**，
  这是刻意的——应用状态没有所有者，也不该有。但若应用自己写了"按数据整批重建子树"的
  控件，其构建期信号仍会一轮轮累积，须自持一个 `SignalScope` 管起来
  （`WINDUI_SIGNALS=1` 可在活跃槽位创新高时打印，健康应用启动后应永久安静）。
- **构造期读取的主题尺寸不跟随运行期换主题**：`card` / `field` / `setting_row` /
  `setting_row_desc` / `dialog_panel` / `hstack` / `vstack`，以及 `badge` / `chip` / 表格 / 分页器的小字号，
  这类组合构建器在**构建时**就把 `metrics` / `CardTheme` / `FormTheme` 的行高、
  内边距、间距、字号烘进 Element（控件自己的高度、正文字号则在布局期读，换主题即跟随）。颜色不受影响（走 `Role` 延迟解析，见 §7），
  但换主题后要尺寸也跟着变，必须重建这棵子树。
- **不支持 RTL（从右向左）排版**：阿拉伯语 / 希伯来语的双向重排没有实现，多行文本是
  自绘的视觉行布局、按字符切分，接上 RTL 译文会逐字错位。译文文件可以写 `[meta] rtl = true`
  作为标记（`LocaleInfo::rtl` 读得到），但渲染层不消费它——本库不假装能画对。
- **多语言的三处已知边界**（详见 §12）：框架自带文案只内置中英两份，用第三种语言时
  那批 `windui.*` key 要由应用补（不补则按回退链落到英文，debug 下库会 warn 一声）；
  `tr!` 的产物当场定格、换语言不变（`t!` 才跟随）；复数只看整数，小数复数不在射程内。
- **`#[non_exhaustive]` 的六个类型**（`MenuItem` / `DropdownItem` / `CheckMenuItem` /
  `Role` / `Intent` / `TextContent`）在下游不能用结构体字面量构造，穷尽 `match` 须留 `_` 兜底。
  一律走构造器 + builder 链（`MenuItem::run(..).icon(..).danger()`）。

**平台状态**

Windows、macOS 与 Linux（X11；Wayland 会话经 XWayland）均已支持——控件树、布局、事件、动画、
主题是同一份平台无关代码，平台间无需改动。下表列出各平台的实现方式与尚未拉齐的能力
（Linux 后端的取舍与验证方法见 `docs/LINUX_PORTING.md`）。

Linux 的原生 Wayland 后端在 `wayland` feature 下（默认开），有窗口与呈现、键鼠输入、剪贴板
（文本与 PNG 图片，任何线程可用）、文件拖入与拖出、输入法（text-input-v3）、窗口装饰（合成器不画
边框时自绘标题栏）、窗口唤起（xdg-activation-v1）、窗口图标（`xdg-toplevel-icon-v1`，没有时靠
`.desktop`）、托盘与零窗口常驻、全局热键（GlobalShortcuts 门户），已在 GNOME 42 上过真桌面回归
清单，并在 GNOME 50 与 Deepin 25 Treeland 上验过托盘、拖出等新增能力。
目前仍默认不启用，须运行期设 `WINDUI_BACKEND=wayland` 才走它（选择规则与改为默认的条件见
`LINUX_PORTING.md` §8.1）。下表的 Linux 列指 X11 后端：

| 能力 | Windows | macOS | Linux |
|---|---|---|---|
| 窗口 / 事件循环 / 文字 / 剪贴板 / 文件拖入 / 无边框窗口 | ✓ | ✓ | ✓ x11rb + 自带文字栈（fontconfig 选字，无复杂文字整形与彩色 emoji） |
| 输入法（合成串内联绘制、候选窗跟随光标） | ✓ | ✓ | ✓ XIM（fcitx5 / ibus 的 XIM 前端，按 `XMODIFIERS` 连接） |
| 触摸 / 惯性滚动 | ✓ | ✓ 系统动量 | ✗ 滚轮 / 触控板两指滚动可用，无触摸事件 |
| 系统托盘 | ✓ | ✓ | ✓ StatusNotifierItem（X11 与原生 Wayland 后端；无托盘宿主时降级为无图标，通知照常） |
| 全局热键（`App::hotkey` / `App::hotkey_handle`） | ✓ `RegisterHotKey` | ✓ Carbon `RegisterEventHotKey`（唯一免授权途径） | ✓ X11 后端根窗口 `GrabKey`；原生 Wayland 走 GlobalShortcuts 门户（需 `app_id` 与 `.desktop`、首次要用户批准、组合归用户，见「全局热键与启动即隐藏」） |
| 多窗口（`EventCtx::open_window`，见 §8.8） | ✓ | ✓ 同语义 | ✓ 同语义 |
| 文件拖出（`platform::drag_files` / `drag_files_with`，后者可到放下时才生成文件；示例 `examples/drag_out.rs`） | ✓ | ✓ `NSDraggingSession` + 嵌套事件循环。`before_drop` 在接收方首次读取路径时调用：Finder 在松手时读，个别程序悬停时就读，此时回调会提前 | ✓ X11 后端：XDND 源端，`before_drop` 时机同 macOS；默认提议复制，`allow_move` 时按住 Shift 提议移动；指针旁有拖动图像（文件名 + 个数），光标随主题显示可复制 / 移动 / 不可放；拖动期间本程序窗口不重绘。⚠ GNOME Wayland 会话里经 XWayland 拖到原生 Wayland 窗口（Nautilus、桌面）时，Mutter 一律向接收方声明「复制 / 移动 / 询问」，同一文件系统上文件管理器会直接**移走**源文件（`allow_move=false` 也拦不住），返回值仍是 `Copy`；要保住原件就拖临时副本或用 `drag_files_with` 现生成。原生 Wayland 后端：`wl_data_source` + `start_drag`，`before_drop` 时机同上；`allow_move` 时声明复制 / 移动，由合成器按修饰键协商（GNOME：按住 Shift 移动），拖动图像同 X11，拖动期间本程序窗口不重绘。⚠ KDE 的 Dolphin 松手时先按复制收尾、再弹「移动 / 复制 / 链接」菜单，返回值总是 `Copy`；`allow_move` 时用户在菜单里选移动，源文件照样被移走——允许移动时别拿返回值判断原件还在不在 |
| 文件图标（`platform::file_icon`） | ✓ `IShellItemImageFactory` | ✓ `NSWorkspace::iconForFile` | ✗ 恒返回 `None`（XDG 图标主题查找未实现） |
| 零窗口常驻（`App::run_resident`） | ✓ | ✗ 打印错误，返回 `false` | ✓ X11 与原生 Wayland 后端（按 `WINDUI_BACKEND` 选），无可连的显示时返回 `false` |
| 自绘标题栏右键系统菜单（`App::system_menu`，见 §5） | ✓ 默认开 | ✗ 不弹，`system_menu(true)` 也不弹。除 macOS 无此惯例外，更要紧的是它的平台层还不推送窗口状态（下一行），弹出来的菜单禁用态会说谎 | ✓ 默认开 |
| 窗口状态推送（`EventCtx::window_state()` 的数据来源） | ✓ 建窗 + `WM_SIZE` + `WM_SHOWWINDOW`（显隐收口）各推一次，读样式位；另有 `main_window_state()` 同步查询 | ✗ 未实现推送。`window_state()` 恒返回**建窗配置推导的初始值**：能力位（`maximizable`/`minimizable`）正确，但 `maximized`/`minimized` 永远是 `false`；`main_window_state()` 可用（同步读 NSWindow 属性，非主线程 `None`） | ✓ 映射 / 隐藏 + `_NET_WM_STATE` 变化时推送；`main_window_state()` 恒 `None`（同步查询暂未实现） |
| `font_weight` | ✓ | ✗ 传入非 400 的值不报错但无视觉变化（CoreText 路径未接字重） | ✓ 缺字面时合成加粗 |
| 私用区回退字体（`text::register_private_use_font`） | ✓ | ✗ 函数**不存在**（`#[cfg(windows)]`），跨平台代码需自行 `cfg` 分支 | ✗ 同 macOS |
| 字体查询（`text::family_available` / `text::font_coverage`，见 §7.5） | ✓ | ✗ 函数**不存在**（`#[cfg(windows)]`） | ✗ 同 macOS |
| GPU 渲染后端（`App::renderer`，见 §5） | ✓ Direct2D（feature `d2d`，默认**开**） | ✓ wgpu/Metal（默认**编入**，无需 feature；运行期默认档仍是 `Software`） | ✗ 窗口模式恒走软件渲染（`Renderer::Gpu` 打印提示后回退）；`gpu` feature 可编译 |

**命名一致性**

背景/前景统一 `bg`/`fg`，各自都有跟随主题的 `_role` 变体（`bg_role`/`fg_role`/`border_role`/
`accent_role`）；控件状态统一 `Signal<T>`；控件专属修饰符误用在 debug 期 panic 提示、release
静默忽略——覆盖 text_input（`password`/`multiline`/`wrap`）、link（`url`/`underline`）、
rich（`max_lines`/`truncate`/`on_span_click`/`copy_menu`）、image（`fit`/`tint`）、
slider（`show_value`）、reorder（`on_reorder`/`commit_mode`）、intent 一族
（`intent`/`danger`/`neutral`/`accent`/`accent_role`）与表格扩展的一整组。
属性设置器统一去掉 `with_` 前缀（`with_badge` → `badge` 等），旧名留 `#[deprecated]`
过渡，编译期会提示新名。单条文案统一收 `impl Into<TextContent>`（`button`、`label`、
`link`、`checkbox`、`radio`、`nav_row`、`badge`、`icon_button`，可传 `&str` / `String` /
`Signal<String>`）；成组文案收 `impl Into<String>`（`dropdown`、`list`、`tabs` 的选项等，
后来也改为 `impl Into<TextContent>`，见 §12.2）。
少数破例仍收裸 `String`：`Element::table_custom(columns: Vec<(String, f32)>, ..)`。碰上编译
错误时补一个 `.to_string()` / `.into()` 即可。

框架处于早期，以"最新设计 + 统一"为准，**不承诺向后兼容**——API 可能继续演进，
第三方请跟随本指南最新版。

---

## 12. 多语言（i18n）

设计全文见 `docs/i18n-design.md`，可运行示例见 `examples/i18n.rs`。

### 12.1 三分钟接入

```rust
use windui::prelude::*;

let locales = Locales::builder()
    .embed(include_str!("../i18n/zh-CN.toml"))  // 内置：编译进二进制
    .embed(include_str!("../i18n/en.toml"))
    .load_dir("i18n")                           // 可选：外部覆盖，按 key 压过内置
    .fallback("en")
    .initial(Initial::Fixed("zh-CN".into()))    // 默认值；跟随系统写 Initial::System
    .build();

let mut app = App::new("占位", 560, 520).locales(locales).title(t!("app.title"));
let lang = app.locale_handle();                 // 克隆进回调，lang.set("en") 即热切换
```

**不接也能用**：框架自带文案（右键菜单的剪切/复制/粘贴/全选、无边框窗口的系统菜单）内置
中英两份，默认 `zh-CN`，与没有多语言时的行为逐字相同。

**体积敏感的小工具可以整个关掉**：`default-features = false` 时不带 `i18n`（要别的默认 feature
自己列回来，如 `features = ["svg", "d2d", "wayland"]`）。关掉后不再链入 TOML 解析、复数规则与
目录，实测最小示例（Linux x86_64，release，`opt-level="z"` + LTO，剥符号）从 3,864,888 B 降到
3,719,352 B，**省约 142 KiB（−3.8%）**。其中 `toml` 一支占大头，所以应用若自己调了
`Theme::from_toml`，`toml` 仍会留在二进制里，省下的只剩 i18n 自身约 34 KiB。

关闭后行为：

- `Locales` / `Initial` / `LocaleHandle` / `App::locales` / `App::locale_handle` 不存在；
- `t!` / `tr!` 仍可用，**key 本身就是文案模板**：`tr!("已选 {count} 个文件", count = 3)`；
  支持 `{名字}`、`{0}` 位置占位、`{{` `}}` 转义，`Signal` 参数同样每次现取；找不到参数的占位符
  原样保留。**不支持**复数 / `select` / 数组下标，也没有换语言；
- 框架自带文案（右键菜单、窗口菜单）固定一种语言：默认简体中文，开 `builtin-en` feature 换英文
  （`i18n` 开着时该 feature 被忽略）。

### 12.2 两个宏的分工

| | 产物 | 用在哪 | 换语言 |
|---|---|---|---|
| `t!("key", name = v)` | `Message` | 控件参数（任何收 `impl Into<TextContent>` 的位置） | **跟随** |
| `tr!("key", name = v)` | `String` | `MenuItem` 标签、`ctx.toast`、日志 | 定格不变 |

菜单每次弹出重建，所以用 `tr!` 定格正是对的。

**容器与选项型构造器同样收 `t!`**：下面这些的文案参数都是 `impl Into<TextContent>`（选项型为
`Vec<impl Into<TextContent>>`），控件内部存文案载体、在测量 / 绘制 / 悬停提示时现取，换语言即跟随，
不必重建界面：

- 容器：`card` 标题、`setting_row` / `setting_row_desc` 的标签与说明、`field` 标签、`dialog_panel`
  标题、`collapsible` / `accordion` / `accordion_multi` 面板标题、`chip`、`check_menu` 标题；
- 选项型：`dropdown`、`segmented`、`list` / `list_pill` / `list_icons`、`tabs` / `tabs_icons` /
  `tabs_pill` 的标题，以及底层的 `TabItem::new`、`ListRow::new`、`SegmentedControl::new`、
  `Dropdown::new`、`CollapsibleHeader::new`、`AccordionHeader::new`；
- 任意元素的 `.tooltip(..)`（表单行限行时自动挂的"看全文"提示也随之跟随）。

```rust
Element::card(t!("settings.general"), Element::col()
    .child(Element::setting_row(t!("settings.theme"), Element::dropdown(
        vec![t!("theme.light"), t!("theme.dark")], theme_idx)))
    .child(Element::setting_row_desc(t!("settings.tray"), t!("settings.tray_desc"),
        Element::switch(tray))));
Element::tabs(page, vec![(t!("tab.basic"), basic), (t!("tab.libs"), libs)]);
```

`dropdown_signal(Signal<Vec<String>>, ..)` 的选项是信号里的现成字符串，不经翻译：要跟随语言就在
换语言时由应用重写那个信号，或改用 `dropdown(vec![t!(..), ..])`。

反过来把 `tr!` 塞进上面任何一处——`Element::label`、`card` 标题、`setting_row` 标签、`dropdown`
选项、`tabs` 标题、`.tooltip(..)`……——都能编过，因为 `String` 本身也是合法文案；症状只是那条文案
定格在构建那一刻的语言，切换语言后不变，直到整块界面被重建。编译期拦不住，靠 review：**进控件的
文案一律 `t!`**，`tr!` 只留给菜单项、toast、日志这类"用的时候现拼"的地方。

### 12.3 译文格式（TOML）

```toml
[meta]
locale   = "zh-CN"      # BCP-47，以此为准（文件名只是提示）
name     = "简体中文"    # 设置页下拉直接用，省得应用写死一张语言名表
fallback = "en"         # 可选，覆盖全局 fallback

[menu]
copy = "复制"

[file]
moved = "已把 {name} 移到 {dest}"   # 命名占位：译文可调语序而不必动代码
ratio = "{0} / {1}"                 # 位置占位
hint  = "写 {{name}} 得到字面花括号"

[file.selected]                     # 复数：值是表不是串
other = "已选 {count} 个文件"        # 中文只有 other；英文再加一条 one

[calendar]
weekdays = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"]
```

- 表层级扁平成点路径：`menu.copy`、`file.selected`、`calendar.weekdays`。
- **含 `other` 子键且值全为字符串的表**判为变体表（复数 / select），否则是命名空间。
  代价：命名空间里不要用 `other` 当叶子名，要显示"其它"这个词就叫 `other_label`。
- 保留参数名：`count`（选复数类别）、`select`（选变体）、`index`（取数组下标）。
- `windui.*` 前缀留给框架自带文案，应用别占用（同名 key 可以覆盖它）。

### 12.4 动态数字：把**值**放信号，别把整句放信号

```rust
let n = signal(0i64);
Element::label(t!("file.selected", count = n))   // 计数变了自动刷，换语言也自动刷
```

`ArgValue` 收 `Signal<String>` / `Signal<i64>`，显示时现取。反例是把**已翻译的整句**
塞进 `Signal<String>`——那样换语言不跟随，而且每处都要手动重新格式化。

### 12.5 窗口标题与其它"平台持有的字符串"

窗口标题不经 paint，是一次性交给系统的。`App::title(impl Into<TextContent>)` 收的是文案
载体，宿主每帧比对、变了才重发给系统——于是 `t!` 和 `Signal<String>` 两种都自动跟随。
`App::new` 的第一个参数仍是建窗那一刻的标题（平台在窗口出现前就要一个字符串）。

子窗口用 `Window::title(..)`，机制完全相同（子窗各有一份宿主，各跟各的）。

**托盘菜单与菜单栏标题**不用操心：托盘菜单在每次弹出时才构建（两个平台都是），菜单栏是
自绘的、标题每帧现取，所以 `TrayMenuItem::item(t!("tray.quit"), ..)` 与
`MenuBarEntry::new(t!("menu.file"), ..)` 都自动跟随。两者的**下拉项**由各自的生成器在展开
时产出，那里用 `tr!` 即可。

仍需应用自己处理的只剩**托盘提示**（`TrayHandle::set_tooltip`）：它是设在图标上的长期
字符串，不随菜单重建。

### 12.7 加第三种语言时，`windui.*` 要跟着补

库内置的框架文案**只有中英两份**。应用加日文译文、却没写 `windui.*` 那批 key 时，右键
菜单会按回退链落到英文——日文界面里冒出一份 Cut / Copy / Paste。这**不是故障**（回退链
正按设计工作），但多半不是你想要的，而唯一的症状是"截图看着怪"。

所以 debug 下库会为每个缺这批 key 的语言 warn 一声，并把判断开放成 API 供你写进测试：

```rust
assert!(locales.languages_missing_framework_strings().is_empty());
```

补法就是在该语言的译文里写上那批 key（清单见仓库 `i18n/zh-CN.toml`，共 8 条），
`examples/i18n.rs` 的 `JA` 常量里有现成的一份。

### 12.6 译文一致性靠测试挡

漏 key、占位符改名（`en` 写 `{count}`、`zh-CN` 写 `{num}`）、变体表漏 `other` —— 三种都
不报错，只在跑到那条路径时显形。`i18n::lint::check` 把它们变成编译-测试期的红：

```rust
#[test]
fn translations_stay_in_sync() {
    let problems = windui::i18n::lint::check(&[
        include_str!("../i18n/zh-CN.toml"),
        include_str!("../i18n/en.toml"),
    ]);
    assert!(problems.is_empty(), "{problems:#?}");
}
```

另一半是反方向：代码里 `t!("a.b")` 用了、译文里却没有这条。`i18n::lint::check_usage`
扫一个目录下的 `.rs`，把用到却没有任何语言提供译文的 key 连同**文件名和行号**报出来：

```rust
#[test]
fn every_key_used_is_translated() {
    // 用 CARGO_MANIFEST_DIR 而不是相对路径 "src"：后者依赖当前工作目录，换个 runner
    // 就可能扫了个空目录——而"扫了个寂寞"这件事本身不会让测试变红。
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let problems = windui::i18n::lint::check_usage(dir, &locales());
    assert!(problems.is_empty(), "{problems:#?}");
}
```

它只查**字面** key（`t!(key_var)` 静态看不动，跳过），也只查这一个方向——"译文里有、代码
没用"故意不查：动态 key 会让那个方向必然误报，而误报的 lint 很快就会被加一堆例外、
然后被整个关掉。扫描器会跳过注释与字符串字面量，所以文档示例里的 `t!("…")` 不算数。

缺译文的表现也是分档的：debug 下显示 `⟪key⟫` 并 warn 一次，release 下显示 key 本身——
**都不是空串**，空串在界面上看着像"这里本来就没字"，能瞒过整轮自测。

---

## 附：模块速查

| 模块 | 内容 |
|------|------|
| `windui::prelude` | 常用类型一站式导入 |
| `windui::app::App` | 窗口配置与启动 |
| `windui::app::Window` | 子窗配置，交给 `ctx.open_window`（见 §8.8） |
| `windui::ui::Element` | 控件构建器（第三方主入口） |
| `windui::geometry` | `Color / Point / Size / Rect / Insets` |
| `windui::spec` | `Align / Axis / Dimension` |
| `windui::style::Style` | 内联视觉属性 |
| `windui::theme` | `Theme / Palette / Metrics` + `current()/set_current()` |
| `windui::i18n` | `Locales / LocaleHandle / Message` + `t!`/`tr!` 宏、`lint::check`（见 §12） |
| `windui::event` | `Event / PointerEvent / KeyEvent / Key / MenuItem`；`window_state()`（窗口快照）、`window_open(key)`（某个单例窗口开着没有，常驻模式判显隐用它） |
| `windui::core` | `Widget / EventCtx`（自定义控件） |
| `windui::render` | `Canvas / Paint`（自绘图元） |
| `windui::anim` | `request_repaint()`（驱动动画）、`request_repaint_in_after()`（定时动画）、`Transition` / `Easing` / `Spring`（补间）、`MotionLevel` / `set_motion_level()`（动效档位） |
| `windui::testing` | `run_with_ctx()`（在测试里跑收 `EventCtx` 的回调，见 §9.2）、`run_with_tray_ctx*()`、`run_with_hotkey_ctx()` / `run_with_hotkey_ctx_closes()`（热键回调请求的显隐意图 / 关窗键） |

更多可运行示例见 `examples/`（`phase4_form` 表单、`fullshowcase` 全控件、`theming` 主题、`list` 列表、`multi_window` 多窗口、`i18n` 多语言等）。
