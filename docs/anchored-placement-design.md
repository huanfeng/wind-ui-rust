# 锚定摆放设计方案（windui）

> 状态：**设计讨论稿**，未排期。决策点见 §9，拍板后再进入实现。

把一个节点摆在**另一个东西**旁边：下拉面板贴在按钮下方，tooltip 浮在指针附近，补全候选贴着插入点，
引导气泡指向某个控件，常驻的卡片锚在面板里的某颗键下方。这是布局能力的一次扩展：现有布局只能表达
「父容器里的位置」（流式、九宫格 `align`、`place` / `place_fn`），表达不了「相对树中任意一个节点」。

---

## 1. 问题定位

### 1.1 触发这件事的需求

长卷（2026-10-19 报告附录）的「词典范围」查找替换卡，要锚在面板里一颗键的**下方**，而卡和键不在
同一棵子树里。现在的退路是：在键的 `paint` 里把它的矩形登记到共享状态，卡的 `place_fn` 再读出来。

- **第一帧位置错**：`place_fn` 在**测量期**调用，那时键还没排好位置，读到的是默认值或上一帧的值。
  卡会先出现在左上角，下一帧才跳到键下方。离屏截图只出一帧，所以一次就能看出来。
- **登记纪律只能靠自觉**：键被重建、隐藏、滚走之后，登记值就过期了。

只加一个 `node_rect(id)` 查询**解决不了**：只要还在测量期问，问到的就是上一帧的值。正确的时机是
「等锚点排好位置之后，再给锚定节点定位」。主流框架都把定位放在主树布局完成之后的独立一步
（Compose `PopupPositionProvider`、GTK `gtk_popover_present`、Flutter `OverlayPortal`）。

### 1.2 框架里已有的实现：同一套逻辑写了四遍

| 实现 | 位置 | 锚 | 间距 | 窗口留边 | 翻边 | 同锚宽 | 超出时 | 跟随滚动 | 层级 |
|---|---|---|---|---|---|---|---|---|---|
| 树内浮层 `popup` | `core.rs` `layout_overlays` | 父节点 | 4 | 0 | 只上下 | 否 | 钳制 | 是 | 顶层，不裁剪 |
| 下拉 / 复选菜单 | `app/menu.rs` `place_anchored` | 控件矩形 | 0 | 10 | 上下，让开控件 | 是 | 内部滚动 | 否（打开时算一次） | 宿主层 |
| 右键菜单 | `menu.rs` `place_at_pointer` | 指针点 | 2 | 10 | 四向，让开指针 | 否 | 内部滚动 | 否 | 宿主层 |
| 子菜单 | `menu.rs` `menu_spawn_submenu` | 父面板中的项 | -2（重叠） | 10 | 横向翻到父级另一侧 | 否 | 内部滚动 | 否 | 宿主层 |
| tooltip | `app/tooltip.rs` `place` | 指针点 | 12/20，翻上方时 4 | 0 | 只纵向，横向贴边 | 否 | 钳制 | 否 | 宿主层 |
| 菜单栏 | `ui/menubar.rs` | 标题矩形 | — | — | — | — | — | — | 在 paint 里登记矩形再交给宿主 |

「主方向放不下就翻到对侧，两侧都不够就选空间大的一侧贴边」至少写了四遍，参数各不相同。
`popup` 的文档还专门提醒「要跟随锚点宽度，请自行把锚点的宽度传进来」，这本身就是缺口。

**不在本方案范围内**的定位：toast（锚是窗口、按队列堆叠）、stack 的 `align` / `place`（父容器内布局，
不涉及越界翻转）、平台子窗口（屏幕坐标与显示器工作区，Wayland 不能定位顶层窗口）、输入法候选窗
（只上报光标位置，系统自己定位）。

### 1.3 树内浮层的现有能力（可复用的八成）

`Node::overlay` + `Tree::layout_overlays` 已经具备：

- 整棵树 arrange 之后，再在根级测量并排布：这正是第一帧就对的时机。
- 脱离父容器的布局流。
- 跟随锚点滚动：`bounds` 存相对锚点的坐标，绘制和命中时取锚点的 `abs_bounds`。滚动在 arrange 里平移
  子节点实现，所以 `abs_bounds` 已含滚动偏移。
- 锚点被滚出所有裁剪祖先后收起（`anchor_scrolled_out`）；不在当前模态作用域内的收起；任一祖先
  隐藏时不画。
- 绘制在整棵树之后，命中先于整棵树。

缺的是：锚只能是**父节点**；停靠方式写死（下方、左对齐、间距 4）；只有轻量关闭一种生命周期；
层级只有「顶层不裁剪」一种；浮层套浮层**没有级联语义**（点子浮层时，父浮层判为「点在外面」并关闭自己）。

---

## 2. 主流框架怎么做（调研摘要）

| 维度 | CSS Anchor Pos. | Floating UI | Flutter | WPF Popup | GTK4 Popover | AppKit NSPopover | Compose |
|---|---|---|---|---|---|---|---|
| 锚：节点 / 矩形 / 点 | ✓ / – / – | ✓ / 虚拟元素 / ✓ | ✓（LayerLink） | ✓ / `PlacementRectangle` / ✓ | ✓ / `pointing-to` / – | ✓ / `positioningRect` / – | ✓ / △ / △ |
| 停靠：边 + 对齐 | `position-area` 3×3 网格 | 12 种 `side-align` | `targetAnchor`/`followerAnchor` | 10 种 `PlacementMode` | 仅边 | 仅边 | `alignment` / provider |
| 溢出回退 | `position-try-fallbacks` 候选列表 | `flip` | `preferBelow` / `mostSpace` | 每种模式逐边规定 | 可翻到对侧 | 系统 | 候选列表 |
| 贴边平移 | – | `shift` + `limitShift` | △ | ✓ | 系统 | 系统 | `coerceIn` |
| 尺寸约束 | `anchor-size()` | `size`（可用宽高） | builder | – | – | – | `exposedDropdownSize` |
| 箭头 | – | `arrow` | – | – | `has-arrow` | ✓ | – |
| 锚不可见 | `position-visibility: anchors-visible` | `hide` | `showWhenUnlinked` | – | – | 不可见则不显示 | – |
| 生命周期 | `popover=auto/hint/manual` | 不管 | `consumeOutsideTap` | `StaysOpen` | `autohide` + `cascade-popdown` | transient / semitransient / applicationDefined | `dismissOnClickOutside` |
| 层级 | top layer | fixed | Overlay | 独立窗口 | surface | 窗口 | 窗口 |

几条共识：

- **锚有三种来源**：节点、节点内的一个矩形（WPF `PlacementRectangle`、GTK `pointing-to`、AppKit
  `positioningRect`）、点。文本区间、插入点、自绘内容里的某个命中，都属于「节点内的矩形」。
- **定位是一条固定管线**：offset → flip → shift(limit) → size，并输出**实际停靠的边**，供箭头和
  进出动画的原点使用。
- **生命周期至少三档**：`manual`（常驻，只由应用关）、`auto`（轻量关闭，可级联）、`hint`（tooltip，
  关闭时不影响别的浮层）。
- **焦点要分情况**：菜单和下拉把焦点移进浮层，关闭后还给触发器；补全和 tooltip 不能抢焦点。

---

## 3. 用例清单与所需能力

| # | 用例 | 锚 | 停靠 | 回退 | 尺寸 | 生命周期 | 焦点 | 层级 | 现状 |
|---|---|---|---|---|---|---|---|---|---|
| U1 | 下拉面板（自绘内容，如取色器） | 触发器节点 | 下-起 | 翻上 | **同锚宽**、最大可用高 | 轻量关闭 | 进浮层 | 顶层 | popup 可用，缺同宽 |
| U2 | 菜单 / 子菜单级联 | 控件 / 父菜单项 | 下-起 / 右-顶 | 翻边 + 平移 | 最大可用高（滚动） | 轻量关闭 + **级联** | 进浮层 | 顶层 | 宿主菜单已做，算法独立一份 |
| U3 | 右键菜单 | 指针点 | 右下 | 四向翻 | 同上 | 同上 | 进浮层 | 顶层 | 同上 |
| U4 | tooltip / 提示气泡 | 指针或节点 | 上或下 | 翻边 + 平移 | — | hint（不参与关闭链） | 不抢 | 顶层，不命中 | 宿主 tooltip 只锚指针 |
| U5 | 补全候选 | 输入框或**插入点矩形** | 下-起 | 选空间大的一侧 | 同锚宽或自适应 | 轻量关闭（Esc） | **不抢**（键盘留在输入框） | 顶层 | 无 |
| U6 | 引导气泡 / popover 卡片 | 任意节点 | 任一边 | 翻边，**箭头跟着换向** | — | 手动或轻量关闭 | 可选 | 顶层 | 无 |
| U7 | **常驻锚定卡片**（长卷） | **非父节点**的某颗键 | 下-起 | 翻边可选 | 可选 | **常驻** | 普通（卡里的输入框正常拿焦点） | **待定**（§9 D2） | 只能在 paint 里登记 |
| U8 | 锚在自绘内容的某处（长卷正文命中、画布元素） | 节点 + 节点内矩形 | 任一边 | 翻边 | — | 常驻或轻量关闭 | — | 顶层或原地 | 无 |
| U9 | 跟随光标的浮标 | 指针 | 右下 | 翻边 | — | hint | 不抢 | 顶层 | 无 |
| U10 | 菜单栏下拉 | 标题项 | 下-起 | — | — | 同 U2 | — | — | paint 登记矩形 |

U7、U8 是长卷的直接需求；U1、U4、U5、U10 是框架自身的短板；U2、U3 已有实现，统一之后受益于一致的
参数与修复。

---

## 4. 目标与非目标

### 目标

1. **第一帧就对**：锚定节点在锚点排好位置之后才定位，离屏单帧截图也正确。
2. **锚是任意节点**，以及节点内的任意矩形（插入点、自绘命中），不要求父子关系，应用不必拿 `NodeId`。
3. **一套纯函数定位**：树内浮层、宿主菜单、tooltip 共用；参数差异（间距、留边、翻边方向）变成配置项，
   不再是四份代码。
4. **生命周期与层级可选**：常驻 / 轻量关闭 / 提示三档；顶层或原地两种层级；浮层套浮层时关闭级联。
5. **跟随**：锚点滚动、重排、重建时自动跟上；锚点消失或被裁掉时按策略隐藏或关闭。

### 非目标（本版边界）

- 跨窗口锚定、平台子窗口定位、输入法候选窗定位。
- 定位的过渡动画（输出实际停靠边，供以后做进出动画；不在本版实现动画本身）。
- 宿主菜单迁移进节点树（菜单继续由宿主绘制，只共用定位函数）。
- 用户拖动挪位（预留偏移挂点，见 §9 D5）。

---

## 5. 设计原则对齐

| 铁律 | 落实 |
|---|---|
| Widget 是纯内容，不持有节点树 | 锚通过 `Anchor` 句柄间接引用，由 `Tree` 维护映射；控件不存 `NodeId` |
| 三阶段布局 | 锚定节点不参与父容器 measure/arrange；在主树 arrange 之后的独立一步定位 |
| 控件不硬编码视觉 | 间距、留边、箭头尺寸走主题（新增 `PopoverTheme` 或并入现有 metrics） |
| 平台无关 | 全部在 core / ui / app 层，零平台代码 |
| 空闲零 CPU | 跟随依赖已有的重排触发（滚动、信号写入），不轮询 |

---

## 6. 设计

### 6.1 两层结构

```
① 定位纯函数（新模块 src/placement.rs，无状态，可单测）
   place(anchor: Rect, size: Size, boundary: Rect, opts: &PlaceOpts) -> Placed
        │
        ├── ② 树内锚定节点（Node 上的锚定描述 + Tree::layout_anchored）
        │      popup / anchored / tooltip_for / 补全候选 …
        │
        └── 宿主菜单 place_anchored / place_at_pointer、宿主 tooltip（改为调用 ①）
```

### 6.2 定位纯函数

```rust
pub struct PlaceOpts {
    pub side: Side,            // Top | Bottom | Left | Right
    pub align: AlignEdge,      // Start | Center | End（沿交叉轴）
    pub gap: i32,              // 主轴间距（可为负：子菜单与父面板重叠）
    pub offset: Point,         // 最后叠加的微调
    pub margin: i32,           // 离 boundary 边缘的留白
    pub flip: Flip,            // None | Opposite | MostSpace
    pub shift: bool,           // 交叉轴贴边平移（limit：不脱离锚）
    pub avoid_anchor: bool,    // 钳制时宁可贴边也不盖住锚（下拉、右键菜单）
}

pub struct Placed {
    pub rect: Rect,            // 最终矩形（boundary 坐标系）
    pub side: Side,            // 实际停靠边（翻边后），供箭头 / 动画原点
    pub avail: Size,           // 所选一侧的可用空间（供 size 约束二次测量）
    pub arrow: Option<i32>,    // 箭头沿边的偏移（锚中心 − 浮层原点，按圆角钳制）
}
```

管线顺序（参考 Floating UI）：

1. 按 `side + align + gap` 算首选位置；
2. **flip**：主轴越出 boundary 时，`Opposite` 试对侧，`MostSpace` 直接取空间大的一侧；
3. **shift**：交叉轴越界时贴边平移，但不让浮层与锚完全脱离；
4. **兜底钳制**：仍越界时钳进 boundary；`avoid_anchor` 为真时优先保证不盖住锚；
5. 叠加 `offset`，输出实际 `side`、可用空间、箭头偏移。

**尺寸约束与二次测量**：设了「最大可用高」时，先用首选侧的可用空间测量；flip 到对侧后，用对侧的可用
空间**重新测量**再定位。否则会出现「翻过去仍然溢出」。

现有四处实现改成调用它，各自的参数差异变成预设：

| 预设 | side / align | gap | margin | flip | 其他 |
|---|---|---|---|---|---|
| 下拉 | Bottom / Start | 0 | 10 | Opposite | 同锚宽、`avoid_anchor` |
| 右键菜单 | Bottom / Start（锚为零尺寸点） | 2 | 10 | 双轴 Opposite | `avoid_anchor` |
| 子菜单 | Right / Start | -2 | 10 | Opposite | — |
| tooltip | Bottom / Start | 20（翻上方时 4） | 0 | Opposite | 横向 shift |
| popup（现状） | Bottom / Start | 4 | 0 | Opposite | — |

迁移以**行为不变**为准：每个预设先用现有实现跑一组快照数据（锚矩形 × 窗口尺寸 × 浮层尺寸），
新函数输出必须逐项相同；有意改变的地方（例如 popup 补上窗口留边）单独提交并写进 CHANGELOG。

### 6.3 锚的来源

```rust
let key = anchor();                          // Copy 句柄（同 signal() 的用法）
Element::button("词典").anchor(key)           // 本节点登记为锚 key
```

| 来源 | 写法 | 用途 |
|---|---|---|
| 父节点 | `popup(open, content)` 默认 | 下拉、取色器（现状） |
| 句柄 | `.anchored(key, ..)` | 常驻卡、引导气泡（U6、U7） |
| 句柄 + 节点内矩形 | `.anchored(key.rect(sig), ..)`，`sig: Signal<Rect>` 为锚节点**局部**坐标 | 插入点、自绘内容里的命中（U5、U8） |
| 指针点 | 宿主 tooltip、右键菜单（宿主层） | U3、U4、U9 |

- `Tree` 维护 `AnchorId → NodeId` 映射；节点 `insert` 时登记，删除或代际失效时自动作废。
  同一句柄挂在两个节点上：后登记的胜出，debug 下断言。
- 句柄只在本窗口的树内有效，跨窗口不支持（写进文档）。
- 锚节点**不存在**或**不可见**：锚定节点不画、不命中；常驻的不会被「关掉」，锚回来时自动出现。
- **TextInput 插入点矩形**：可以由控件对外提供 `Signal<Rect>`，补全候选直接锚上去（U5）。

### 6.4 生命周期

| 档位 | 关闭方式 | 级联 | 典型 |
|---|---|---|---|
| `Manual`（常驻） | 只由应用改可见性 | 不参与 | U7 |
| `Auto`（轻量关闭） | 点在浮层与锚之外、Esc | 子浮层算作父浮层的「里面」；关父连带关子 | U1、U2、U5 |
| `Hint` | 由触发逻辑关（悬停离开） | 不参与，也不触发别人关闭 | U4、U9 |

- 现状 `popup` = `Auto` + 父节点锚 + 顶层，保持不变。
- **级联**：判断「点在外面」时，把锚链上的后代浮层一并视为「里面」。这顺带修掉 §1.3 的缺口。
- 轻量关闭的那次点击**照常穿透**（现状，与网页 mousedown 先 blur 同序），写进文档。

### 6.5 层级与裁剪（见 §9 D2）

| 层级 | 绘制顺序 | 裁剪 | 命中 | 适合 |
|---|---|---|---|---|
| `Top` | 整棵树之后 | 不受任何祖先裁剪，只钳在窗口内 | 先于整棵树 | 菜单、下拉、tooltip、补全 |
| `Clipped` | 整棵树之后 | **继承锚点所在的裁剪祖先**（锚所在滚动区） | 先于整棵树，但只在裁剪区内 | 锚在可滚动面板里的常驻卡（滚到边缘时不探出面板） |
| `Inline` | 按它在树里的位置正常绘制 | 受**自己**祖先的裁剪 | 正常 | 卡片与锚在同一个滚动内容里，需要按树序遮挡 |

`Top` 是现状。`Clipped` 是「常驻卡锚在滚动面板里」的自然默认：卡跟着锚滚，滚到边缘时被面板裁掉，
不会盖住面板标题。`Inline` 实现最复杂（排布时机与父容器流交织），建议先不做。

### 6.6 锚点不可见时

| 策略 | 行为 | 默认用于 |
|---|---|---|
| `Close` | 把 `open` 置 false | `Auto`（现状：锚滚出视口即收起） |
| `Hide` | 不画、不命中，锚回来时自动出现 | `Manual`、`Hint` |
| `Keep` | 照常显示（钳在 boundary 内） | 显式选择 |

### 6.7 排布时机与顺序

```
layout_root:
  dispatch_reactive_updates
  measure(root) → arrange(root)          // 主树，锚定节点被排除在父容器流之外
  layout_anchored(win)                   // 新：取代 layout_overlays
     for id in 按锚依赖排序的锚定节点:
        anchor_rect = 解析锚（句柄 → NodeId → abs_bounds，叠加节点内矩形）
        size = measure(id, 按 boundary 与尺寸约束)
        placed = place(anchor_rect, size, boundary, opts)
        若 placed.side 与首选不同且有尺寸约束 → 按 placed.avail 重新 measure 再 place
        arrange(id, placed.rect - origin)      // bounds 相对锚存，跟随滚动自动成立
```

- **依赖排序**：锚可能落在另一个锚定节点里（菜单项上再挂子浮层）。先排被依赖的那个；有环时
  按登记顺序并在 debug 下断言。
- **原点**：`bounds` 相对锚节点存，绘制、命中、`abs_bounds` 的原点改为「锚节点的绝对位置」，
  而不是父节点的。这是核心里改动最集中的地方：`abs_bounds` 现在沿父链累加，锚定节点要从锚节点
  开始算。

### 6.8 实际停靠边对内容可见

`Placed.side` 与 `arrow` 写进一个 `Signal<PlacedInfo>`（可选），浮层内容读它来画箭头、决定进出动画方向。
不读就零开销。

### 6.9 焦点

| 策略 | 行为 | 默认用于 |
|---|---|---|
| `Into` | 打开时焦点进浮层第一个可聚焦控件，关闭后还给触发器 | 下拉、菜单 |
| `None` | 不动焦点，键盘留在原处 | 补全、tooltip、常驻卡 |

`Into` 可以复用 `sync_modal_focus` 那套「记下来处、关闭时归还」的逻辑。

---

## 7. API 草案

```rust
// 锚
let key = anchor();
Element::button("词典").anchor(key);

// 常驻锚定卡（长卷 U7）
Element::col()
    .width(320)
    .child(find_replace_card())
    .anchored(key, Place::below().align_start().gap(6))   // 默认 Manual、Hide、层级见 D2

// 锚在节点内的矩形（补全贴插入点 U5、正文命中 U8）
let caret = signal(Rect::default());                   // 由控件或应用写入，锚节点局部坐标
panel.anchored(key.rect(caret), Place::below().flip_most_space())

// 下拉面板（现状 popup 增强）
Element::button("颜色")
    .on_click(move |_| open.set(!open.get()))
    .popup_with(open, panel, Place::below().match_anchor_width().max_avail_height())

// 读实际停靠边（画箭头）
let info = signal(PlacedInfo::default());
bubble.anchored(key, Place::right().arrow(info))
```

`Place` 构造器：`below() / above() / right() / left()`，链式 `align_start/center/end`、`gap`、`offset`、
`margin`、`flip_opposite / flip_most_space / no_flip`、`shift`、`match_anchor_width / min_anchor_width`、
`max_avail_height`、`dismiss(Manual|Auto|Hint)`、`layer(Top|Clipped)`、`when_anchor_hidden(..)`、`focus(..)`。

现有 `popup(open, content)` 保持签名与行为不变。

---

## 8. 分期

| 阶段 | 内容 | 验收 |
|---|---|---|
| P1 定位纯函数 | `src/placement.rs`；宿主菜单、tooltip、`layout_overlays` 改调它，行为不变 | 快照数据逐项一致；现有菜单 / popup / tooltip 测试全绿 |
| P2 锚句柄与常驻锚定 | `anchor()` / `.anchor()` / `.anchored()` / `Place`；`layout_anchored` 取代 `layout_overlays`；原点改为锚节点；依赖排序 | **离屏单帧**位置正确；锚在后面的兄弟子树里；锚重建 / 隐藏 / 删除；Wrap 宽与显式宽各一例 |
| P3 生命周期与层级 | `Manual/Auto/Hint`、级联关闭、`Top/Clipped`、锚不可见策略、焦点策略 | 每条一个契约测试，关键用例反证；滚到面板边缘的截图核对 |
| P4 扩展 | 节点内矩形锚、`match_anchor_width`、`max_avail_height` + 二次测量、`PlacedInfo`、`popup_with`；菜单栏去掉 paint 登记 | showcase「布局」页加演示卡片（常驻卡 + 引导气泡 + 下拉同宽） |
| P5 收尾 | API_GUIDE、DESIGN、CHANGELOG、ROADMAP；独立审查 | — |

P1 是纯重构，可以独立先做；它本身就修掉了参数分叉，并给后续提供单测良好的地基。

---

## 9. 待决策点

**D1 宿主菜单要不要迁进节点树**
建议不迁。菜单有自己的键盘导航、子菜单级联、滚动与重新测量逻辑，迁移成本高、收益只在「统一」。
只共用定位函数（P1）就消除了算法分叉。

**D2 常驻锚定卡默认画在哪一层**（需求尚不确定，按用例看）

| 选项 | 适合的用例 | 代价 |
|---|---|---|
| `Top`（与 popup 一致） | 卡浮在一切之上，锚不在滚动区里 | 锚在滚动面板里时，滚到边缘卡会探出面板、盖住标题 |
| `Clipped`（继承锚的裁剪） | 锚在可滚动面板里的卡（长卷词典面板、卡片板） | 实现多一层裁剪链解析；卡比锚所在区大时会被裁 |
| 都提供，`anchored` 默认 `Clipped`、`popup` 默认 `Top` | 两类都覆盖 | API 多一个维度 |

倾向第三项，但取决于长卷的面板是否会滚动、卡是否需要越出面板。

**D3 钳制范围（boundary）**
默认窗口减留边。是否需要「钳在某个容器内」（`.within(另一个 anchor)`）？长卷的卡可能希望不越出面板。

**D4 锚不可见时的默认策略**
`Manual` 默认 `Hide`、`Auto` 默认 `Close` 是否合适？

**D5 拖动挪位**
「默认锚在键下方，用户可以拖走」是否需要？需要的话，在定位结果上叠加一个偏移信号（复用 `Node.offset`），
拖动写偏移、点「归位」清零。

**D6 箭头**
框架画（`Place::arrow()` 时由浮层容器自动画）还是只给 `PlacedInfo` 让内容自己画？建议后者先行。

**D7 是否向长卷确认细节**
D2、D3、D5 都和长卷的实际界面强相关，可以在回复里先问清：面板会不会滚动、卡要不要越出面板、
卡能不能被拖走。
