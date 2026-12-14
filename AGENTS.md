# AGENTS.md — windui 开发手册

> 面向在本仓库**改代码**的 AI agent 与贡献者。讲清"怎么干、守什么规矩、别踩什么坑"。
> 用户/库使用者请看 [`docs/API_GUIDE.md`](docs/API_GUIDE.md)；架构原理看 [`docs/DESIGN.md`](docs/DESIGN.md)。

windui = 轻量 Windows 桌面 GUI 框架（Win32 窗口 + GDI 呈现 + tiny-skia 图形 + DirectWrite 文字，无运行时、无 GC）。
核心指标是**极低内存**与**空闲零 CPU**——任何改动都不应破坏这两点。

内存要**连同窗口尺寸与 DPI 一起说**才有意义：大头是软件光栅按**物理**像素留的约 2.5 份
全屏 RGBA 缓冲，200% 缩放下同一窗口就是 100% 的 4 倍。当前基准（`scripts/measure_footprint.ps1`
实测）：最小窗口 480×320 私有 2.7MB@100% / 4.6MB@200%；关于窗 620×556 私有 5.5MB@100% /
14.2MB@200%。判断"是不是回归"请在同一 DPI 下跑同一个示例比对，别拿裸数字对号入座。

## 文档地图（先读哪个）
| 我要… | 看 |
|-------|-----|
| 用这个库写应用 | `docs/API_GUIDE.md` |
| 懂为什么这样设计（内存模型、三阶段布局、借用规避） | `docs/DESIGN.md` |
| 看已交付的阶段与验收方式 | `docs/ROADMAP.md` |
| 在仓库里加控件/改框架 | **本文件** |
| 改 Linux 后端 / 在无桌面机器上做真窗口验证 | `docs/LINUX_PORTING.md` |

---

## 0. 黄金法则（TL;DR）

1. **Widget 是纯内容**——不持有、不访问节点树。跨节点协调一律走共享状态 `Rc<Cell<T>>`。
2. **控件不硬编码视觉**——颜色/间距/字号一律读 `theme::current()`，新控件须接入 `Theme`。
3. **平台差异收口在 `platform/` 层**——控件与核心层保持平台无关（Windows / macOS / Linux 共用）。
4. **OS 重入前释放借用**——平台层调用可能回调进 `wnd_proc` 的 API 前，先放掉 `state` 的可变借用（两段式）。
5. **作者与审查分离**——实现后由独立 `code-reviewer` 审，不在同一上下文自审自批。
6. **提交不含 AI 元信息**——简体中文 conventional commit，无 `Constraint/Rejected/Confidence` 等 trailer、无 `Co-Authored-By`。

---

## 1. 环境与命令

```bash
cargo build                              # 编译库
cargo build --examples                   # 编译所有示例（改公共 API 后必跑）
cargo clippy --all-targets               # lint（零警告才算过）
cargo test                               # 单元测试（须全绿）

# 非默认档：CI 跑，本地默认档编译不到。改 src/render/gpu/、src/platform/、或任何会被
# 后端缓存键引用的类型（TextStyle、Image…）时必跑——漏过两次真实缺陷，见 CONTRIBUTING。
cargo clippy --no-default-features --all-targets      # 同时是 i18n 关闭档（i18n_off.rs 替身）
cargo test --lib --no-default-features --features svg,wayland   # 关闭档单测；改 i18n 公共面时必跑
cargo clippy --all-targets --features gpu,image-formats   # 可选图片格式搭 gpu 档一起检查
cargo test --features gpu,image-formats --lib

cargo run --release --example fullshowcase           # 运行综合示例窗口
# Windows 上要示例 exe 带图标：加 `--features example-icon`（默认关，它需要 MSVC C++ 工具链）
cargo run --example <name> -- --screenshot out.png   # 离屏渲染存 PNG
powershell scripts/screenshots.ps1                   # 一键生成所有示例截屏
```

平台：Windows，PowerShell 为主（Bash 工具可用于 POSIX 脚本）。包管理 cargo。
Linux 上上述命令同样可跑（单测、截图回归都不需要 X 服务器）；真窗口验证见 `docs/LINUX_PORTING.md` §6。

---

## 2. 仓库地图

| 路径 | 职责 |
|------|------|
| `src/lib.rs` | crate 门面 + `prelude` |
| `src/app.rs` | `App` 构建器 + `UiHost`（交互宿主：render / 事件 / 焦点 / 菜单 / 触摸惯性） |
| `src/core.rs` | `Tree`（generational arena）+ `Node` + `Widget` trait + `EventCtx` + 三阶段布局 + 事件分发 |
| `src/ui/mod.rs` | `Element` 构建器（控件构造 + 链式修饰符 + `build`） |
| `src/ui/{inputs,select,progress,stepper,list,containers,virtual_list,row_source}.rs` | 各 `Widget` 实现 |
| `src/geometry.rs` | `Color / Point / Size / Rect / Insets` |
| `src/spec.rs` | `Align / Axis / Dimension / MeasureSpec` |
| `src/style.rs` | `Style`（内联视觉属性） |
| `src/theme.rs` | `Theme / Palette / Metrics` + thread_local `current()/set_current()` |
| `src/event.rs` | `Event / PointerEvent / KeyEvent / Key / MenuItem` |
| `src/anim.rs` | `request_repaint()` + 帧时钟 |
| `src/render/{mod,skia}.rs` | `Canvas` trait + tiny-skia 后端 |
| `src/text/{mod,dwrite}.rs` | `TextEngine` + DirectWrite |
| `src/platform/{mod,win32/mod,win32/clipboard}.rs` | `AppHandler` trait + Win32 窗口/消息循环/剪贴板 |
| `src/platform/linux/` · `src/text/linux/` | Linux（X11 / Wayland）平台层与自带文字栈 |
| `src/testing.rs` | 给下游写测试用：借 `EventCtx` 跑回调并收回副作用 |

**热点文件**（改动频繁且牵一发动全身，改前务必通读相关段落）：`src/ui/inputs.rs`、`src/platform/win32/mod.rs`、`src/core.rs`。

---

## 3. 架构铁律（违反即返工）

1. **Arena 存树，非 `Rc<RefCell>`**：节点在 `Tree` 的 generational arena，`NodeId{index,generation}` 删除后代际失效。布局递归由 `Tree` 独占 `&mut self` 驱动——从根上规避借用冲突。
2. **三阶段**：`measure`（控件返回固有尺寸）→ `arrange`（框架定位，控件不参与）→ `paint`（控件在分配到的 `bounds`/`content` 内绘制）。控件只实现 `measure`/`paint`/`on_event`。
3. **坐标系**：控件树用**逻辑坐标**，绘制层统一 ×`scale` 到物理像素；`on_event` 收到的 pos 已是逻辑坐标。文字测量与绘制按**物理字号同源**，勿混用。
4. **视觉走主题**：控件 `paint` 读 `theme::current()`；`Theme` 两层（`palette`+`metrics` 基底 / 每控件 `Option<Color>` 覆盖层，`None` 回退 palette）。详见记忆与 `docs/API_GUIDE.md` §7。
5. **平台缝合**：点击计数 / 剪贴板 / 输入法光标 / 触摸 / 动画驱动等平台差异，全部以 trait 收口在 `platform` 层；核心与控件零平台依赖。
6. **两段式借用**：`win32` 里凡是先借 `state_from(hwnd)`、随后又要调 `InvalidateRect`/`DestroyWindow`/弹菜单等可能同步重入 `wnd_proc` 的 API 时，**先把意图读出/写完并释放 state 借用，再调 OS API**。参考 `dispatch_pointer_event`/`dispatch_pan`/`dispatch_fling`。
7. **空闲零 CPU**：无动画时阻塞在 `GetMessageW`；需要持续动画的控件在 `paint` 内调 `anim::request_repaint()`，宿主按显示器刷新率（≤60fps，动画期 `timeBeginPeriod(1)`）配速。停止请求即回到零 CPU。

---

## 4. 新增控件接入清单（逐项勾完才算完成）

1. [ ] `Widget` 实现于 `src/ui/<name>.rs`；`paint` 读 `theme::current()`，**不硬编码**颜色/间距/字号。
2. [ ] `Theme` 加对应覆盖层 struct（`Option<Color>` 字段 + 回退方法），并接入 `Theme` 聚合 + TOML（`#[serde(default)]`）。
3. [ ] `Element::<name>()` 构造器（`src/ui/mod.rs`）+ 模块注册 + 必要的 `pub use` 导出。
4. [ ] **在 `examples/fullshowcase.rs` 的"控件"标签页加展示卡片**（硬性要求，集中展示避免单页过长）。
5. [ ] 契约单测：经真实 `dispatch_pointer`/`dispatch_key` + `abs_bounds` 验证交互，**不写 mock**；
   涉及选区/命中/布局缓存的，须**同时覆盖 Wrap 宽与显式宽**（见 §5「宽度不能只测一种」）。
6. [ ] 独立 `code-reviewer` 审查 → 修复 → 截图验证 → 单独 commit。

状态绑定沿用统一模型：开关 `Rc<Cell<bool>>`、索引 `Rc<Cell<usize>>`、数值 `Rc<Cell<f32/f64>>`、文本 `Rc<RefCell<String>>`。

---

## 5. 测试与验证规范

- **单测经真实路径**：构造 `Tree`、`build` Element、跑 `layout_root` + `dispatch_*`，断言 `scroll_y`/`abs_bounds`/状态变化。不 mock 框架内部。
- **截图验证**（离屏渲染，`App::screenshot_from_args()`）：
  - `--screenshot <path>`：渲染一帧存 PNG。
  - `--scale <f>`：高 DPI 截图（验证 1.5x/2x 锐利度）。
  - `--click X Y` / `--rclick X Y`：截图前合成左/右键（验证下拉展开、标签切换、列表选中、右键菜单等）。
    坐标是**空格分隔的两个参数**，不是 `X,Y`——写成逗号会被静默忽略（解析不出整数就不合成），
    表现为"截图跟没点一样"。
  - `--drag X0 Y0 X1 Y1`：截图前合成一次左键拖拽（Down→Move→Up），验证划选高亮、拖动排序
    这类**只有拖出去才成立**的视觉——单击到不了这些状态。Up 之后额外出一帧，因此也覆盖
    "选区能否活过宿主对 Up 触发的重排"。
  - `--type <text>` / `--key <name>`：截图前合成键盘输入。两者与 `--click` 一样可重复，且
    **按写的顺序混合回放**（`--type ab --key Enter --type c` 严格按此序）。走的是
    `handler.on_key`，与真实按键同一条通路——焦点裁决、Tab 兜底、控件回调都照常。
    没有它时，任何"输入中"的界面状态都截不到图（补全浮层、候选高亮、焦点落在哪），
    键盘通路是唯一没有视觉回归覆盖的核心交互。
    `--key` 认具名键 `Enter/Escape/Tab/Up/Down/Left/Right/Home/End/Backspace/Delete/Space`
    与单个字符，可加 `ctrl+` / `shift+` 前缀（`--key ctrl+a` 全选）。认不出会打一行提示并
    跳过——不猜，因为猜错的症状是"截图跟没按一样"，无声无息。
    `--type` 逐字符发 `Key::Char`，不经平台键码映射，故中文也能直接打。
  - **命中诊断**：合成点击**落空时总会打印一行**（未命中任何节点 / 命中了但无人消费），
    因为落空是完全无声的——不报错不 panic，截出来的图和没点一样，于是"坐标写错了"与
    "框架丢了这次点击"在现象上分不开。`WINDUI_HITS=1` 额外打印成功命中的节点与矩形，
    用于确认"内容重建改变布局后，旧坐标现在指向谁"。
  - `--click-on <文字>`：按**界面上画着的字**找控件点下去，不用量坐标。与 `--click` 可混写、
    按写的顺序回放；回放到这一步时先等上一步的过渡收敛再找（否则会点到正在淡出的旧页面）。
    滚出视口的、被对话框遮罩或上层浮层盖住的字不算（按真实命中测试判定）；多处匹配取最后画的
    那处（浮层压在上面），并打印一行歧义提示；找不到时打印界面上现有的字。
    **写回归脚本优先用它**：坐标随布局一挪就无声落空（`readme_shots.ps1` 的「标点表格」就因
    按钮挪了 2 像素失效过）。
  - `--dump-tree`：截图后把控件树打到**标准输出**（其余日志在标准错误，`> tree.txt` 可单独取）：
    每行一个可见节点，`#序号 类型 (x,y 宽×高) 焦点/可聚焦/禁用 "画出的字"`（字后标「裁剪外」/
    「被遮住」的点不到），纯布局容器按布局
    叫 `Row/Col/Stack/Flow/Scroll`，滚出视口的子节点折叠成一行计数，宿主菜单上的字另列。
    查「现在界面上有什么、在哪、焦点在谁身上」先跑它，再决定点哪儿。
  - `--size W H`：覆盖 `App::new` 的窗口尺寸，并把 `min_size` 的下限**一并放开**——要测的
    正是下限处的表现，还受钳制就永远截不到那张图。没有它时尺寸写死在代码里，"最小尺寸下
    布局是否还成立"只能改代码重编译，进不了 CI。
  - 合成交互期间 `ctx.open_window` 开出的子窗**各自再出一张**：`out.png` → `out-1.png`、
    `out-2.png`（标题打印在日志里）。只跟一层。设了 `Window::single` 的窗口同键只出一张，
    与真跑开几个窗口一致。
  - 有动画时离屏路径自动前进到终态。`--anim-at <ms>`：改为截"最后一次合成交互后第 ms 毫秒"
    那一帧（时钟被钉住，与机器快慢无关），用于过渡中间帧的视觉回归。截图路径恒为全开动效档位。
    只作用于主窗；起点是最后一次交互后那一帧——要到再下一帧才改向的过渡（依赖二次重排的）截出来是起点。
  - `WINDUI_ANIM_SCALE=<倍数>`：真窗口里把所有补间放慢，肉眼核对曲线与中途改向。
- **宽度不能只测一种**：`measure` 拿的是父给的 `avail.w`、`paint` 拿的是分配到的 `content.w`，
  二者只在控件**显式设宽**（`width`/`width_match`/`weight`）时相等；不设宽（Wrap 宽）时天然不等。
  凡涉及**选区、命中测试、布局缓存**的控件，至少留一个**不设宽**的用例。
  > 实例：RichText 划选曾在不设宽时全线失效（布局缓存按"宽度相等"判命中 → 每帧 miss → 重排
  > 顺手清空选区；而宿主对 Down/Up 与按键都置 `needs_relayout`，高亮永远等不到下一帧）。
  > 当时 22 个 RichText 测试有 21 个写着 `.width(200)`，showcase 那处写着 `.width_match()`——
  > 全部落在相等的那一侧，无一暴露。写测试时为让折行可预测而钉死宽度、写示例时为排版好看而
  > `width_match`，是会让整个测试集体系统性偏向同一侧的写法惯性，需要刻意对抗。
- **性能用次数断言，不用耗时**：`Tree::work_stats()` 累计布局次数、节点 measure / arrange /
  paint 次数与布局期文字测量次数（`WorkStats::since` 取差）。`src/app/work_budget_tests.rs` 守着
  「无动画的界面若干帧后宿主不再请求续帧」（空闲零 CPU 的宿主侧前提）与交互预算（悬停不重排、
  按键至多一次整树重排且走局部重绘）。哪个控件忘了停 `request_repaint`，那里先红。真窗口里
  `WINDUI_PROF=1` 的每帧画像带同一组计数（`work: layout= measure= …`）。
- 改公共 API 后跑 `cargo build --examples` 确认全部示例适配。
- 触摸惯性等**只能真机验证**的特性，代码自洽 + 单测覆盖可测部分后，明确请用户在触摸屏实测，别声称"已验证"。

---

## 6. 开发工作流

1. 宽泛需求先探索再动手；2+ 独立任务并行。
2. 实现。
3. `cargo build` + `cargo clippy --all-targets` 零警告；碰了渲染后端/平台层就补跑 §1 的
   非默认两档（macOS 上 GPU 后端默认编入，`cargo test` 已覆盖；Windows 上要 `--features gpu`）。
4. `--screenshot` 截图核对渲染（视觉改动必做）。
5. **独立 `code-reviewer` 审查**（不自审），按严重度修复。
6. `git commit`（见 §7）。

---

## 6.1 发版与下游依赖

下游仓库（`wind-setting`、`wind-installer`、`wind-portable`、`wind-dict`）一律按 **crates.io 版本号**
依赖 windui（如 `windui = "0.35"`），**不再用 path / git 指向本仓库的最新代码**。

**windui 有改动要让下游用上时，顺序固定：先发版，再改下游。**

1. 本仓库发版：`CHANGELOG.md` 的 `[Unreleased]` 改成版本号与日期、`Cargo.toml` 升版本、补底部对比链接，
   提交 `chore(release): vX.Y.Z`，打标签 `vX.Y.Z`，推送 main 与标签；CI（`release.yml`）发布到 crates.io。
2. 等 crates.io 上能取到新版本（CI 在 macOS 机器上跑，机器紧张时会排队，必要时重新触发）。
3. 逐个下游仓库：`Cargo.toml` 里把版本号改成新的，`cargo update -p windui` 刷新 `Cargo.lock`
   （若 lock 里还是旧的路径条目导致 `-p` 匹配不上，用 `cargo fetch`），编译与测试通过后提交。

不要先改下游再补发版：下游在新版本发布前编不过，提交里的 lock 也会指向不存在的版本。

### 联调本地 windui（临时，不提交）

开发 windui 的同时要在下游仓库里验证，不必发版，在下游仓库目录里用 `--config` 临时把依赖改指向本地：

```sh
# 下游仓库目录下；wind-ui-rust 与下游仓库平级
cargo check --config 'patch.crates-io.windui.path="../wind-ui-rust"'
cargo test  --config 'patch.crates-io.windui.path="../wind-ui-rust"'
```

- 这条覆盖**只对本次命令生效**，不改 `Cargo.toml`。每条 cargo 命令都要带；不带就回到 crates.io 版本。
- **不能加 `--locked`**：覆盖会让 `Cargo.lock` 里 windui 条目少掉 `source` 与 `checksum` 两行，加了会直接报错。
- 联调完 **必须还原 `Cargo.lock`**：`git checkout -- Cargo.lock`（先确认 lock 里没有你自己要保留的别的改动）。
- 下游的 `pre-commit` 钩子会拦两种误提交：`Cargo.toml` 里 windui 写成 path/git、`Cargo.lock` 里 windui 没有
  `source`。钩子拦下时按提示还原，**不要用 `--no-verify` 绕过**。
- 不要把 `path = "../wind-ui-rust"` 直接写进 `Cargo.toml` 来联调：那样既容易误提交，也会让其他人的构建找不到目录。
  `wind-dict` 没有提交钩子，更要自己留意。

---

## 7. 提交规范

- **Conventional commit**：`feat(scope): …` / `fix` / `refactor` / `docs` / `test` / `chore`。
- **简体中文** subject + body，简洁说清"做了什么、为什么"。
- **绝不含 AI 元信息**：不要 `Constraint:`/`Rejected:`/`Confidence:`/`Scope-risk:` 等 trailer，不要 `Co-Authored-By`、不要工具署名。
- **不含个人信息**：提交信息以及进库的注释与文档里不写真实姓名、邮箱、内网地址与主机名，也不写含用户名或个人目录布局的本机路径（如 `/home/<用户名>/…`、`C:\Users\<用户名>\…`、`D:\Develop\…`）；引用文件一律写仓库相对路径。
- **原子提交**：一组相关改动一个 commit（如"文档"与"重构"分开）。
- 只在用户要求时提交；默认分支直接提交沿用本仓库现状。

---

## 8. 命名与 API 约定（细则见 API_GUIDE §4）

- 背景/前景统一缩写 **`bg`/`fg`**（`Element::bg`、`App::bg`、`Style.bg`、`EventCtx::set_bg`）。
- 文本标签统一 **`impl Into<String>`**（`button`/`label`/`dropdown`/`list`/`tabs`）。
- 构造器=控件名（名词），布局/样式修饰符=属性名、**不加 `set_`**；getter **不加 `get_`**；`set_` 仅命令式副作用。
- 右键**默认不激活控件**；仅需右键的控件 override `Widget::wants_right_click() -> true`。
- text_input 专属修饰符（`password/multiline/wrap/read_only`）链到他控件 **debug 期 `panic`** 提示误用。

---

## 9. 高频陷阱

| 陷阱 | 规避 |
|------|------|
| 触摸惯性中途打断残留偏移 | 任何打断 fling 的路径（新触摸 Down / 指针 Down / pan / cancel）**必经 `clear_fling` 复位 `over_scroll`**。 |
| 动画冻结 / 空转 | 需要动画忘了 `request_repaint` 会冻结；停止条件忘了清请求会每帧空转。每帧 `reset_request` 后由控件/逻辑重新请求。 |
| DPI 坐标混用 | 控件内一律逻辑坐标；物理像素只在平台层/绘制层出现。 |
| OS 重入借用冲突 | 见铁律 §6 两段式借用。 |
| 改了视觉硬编码颜色 | 走 `theme::current()`，破坏主题一致性会被审查打回。 |
| 改公共 API 漏改示例 | `cargo build --examples` 兜底。 |
| 选区/命中类测试全绿但真机失效 | 测试若清一色钉死宽度，会漏掉 Wrap 宽下 `avail.w != content.w` 的路径。至少留一个不设宽用例，见 §5。 |
| 新控件持续动画停不下来（空闲 CPU 不归零） | `settled_window_sleeps` 那组预算测试里放一个该控件，睡不下去会直接报。 |
| `LF will be replaced by CRLF` 警告 | Windows 换行符提示，无害，忽略。 |

---

## 10. 文档维护（改完别忘了）

- 改/加**公共 API** → 同步 `docs/API_GUIDE.md`。
- 改**架构/不变量** → 同步 `docs/DESIGN.md`。
- 加**控件/能力** → 更新 `README.md` 控件表（必要时 `docs/ROADMAP.md`）。
- 改**开发约定/流程** → 更新本文件。

> 框架处于早期，以"最新设计 + 统一"为准，**不承诺向后兼容**。
