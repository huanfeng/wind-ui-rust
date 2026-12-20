//! Linux 平台后端：X11（经 x11rb）与原生 Wayland（经 wayland-client，`wayland` feature）。
//!
//! 运行期选后端，见 [`choose_backend`]：目前须 `WINDUI_BACKEND=wayland` 显式启用 Wayland。
//! Wayland 后端已有窗口、呈现、输入、剪贴板与文件拖入、输入法、窗口装饰（现状、缺口与真桌面
//! 回归清单见 `docs/LINUX_PORTING.md` §8）。
//!
//! 对外暴露与 `win32` / `macos` 同形的 API：`run` / `open_url` / `clipboard::LinuxClipboard` /
//! `drag_files` / `system_prefers_dark` / `system_locales`。上层只依赖 `crate::platform::*`。
//!
//! 模块划分：
//! - `x11`：窗口、事件循环、呈现（`PutImage`）、窗口操作（EWMH）、无边框拖动。
//! - `wayland`：Wayland 窗口、事件循环、`wl_shm` 呈现、`frame` 回调配速、输入、剪贴板与拖入。
//! - `host`：与显示协议无关的宿主簿记（点击计数、定时器、帧配速、出帧、事件后意图）。
//! - `ime`：XIM 输入法客户端（合成串回调 → 宿主内联绘制，候选窗跟随光标）。Wayland 的输入法
//!   （text-input-v3）在 `wayland::ime`。
//! - `keys`：键码 → keysym → 框架键。
//! - `hotkey`：全局热键（根窗口 `GrabKey`）。
//! - `dnd`：文件拖入（XDND 目标端）。
//! - `clipboard`：对外的剪贴板类型；X11 下由独立线程专职拥有 / 读取 `CLIPBOARD` 选区，
//!   原生 Wayland 下转给 `wayland::data`。
//! - `startup`：桌面启动器给的启动 id（`XDG_ACTIVATION_TOKEN` / `DESKTOP_STARTUP_ID`），
//!   用于结束启动器的「转圈」并把窗口提到前台。
//! - `sys`：`poll(2)` 与跨线程唤醒管道。
//! - 文字渲染见 `crate::text::linux`。
//!
//! - `tray_sni` / `notify`：系统托盘（StatusNotifierItem + dbusmenu）与桌面通知
//!   （`org.freedesktop.Notifications`），走会话总线；X11 与原生 Wayland 后端共用。
//! - `portal_hotkeys`：原生 Wayland 的全局热键（xdg-desktop-portal GlobalShortcuts）；
//!   `desktop_entry`：门户要求的 `.desktop` 查找与按需写入。
//!
//! 尚未实现（调用处均为空操作并记日志，API 形状与其它平台一致，下游不必分支）：
//! GPU 后端。
//! 现状与路线见 `docs/LINUX_PORTING.md`。

pub mod clipboard;
mod desktop_entry;
mod dnd;
mod dnd_source;
mod drag_image;
pub(crate) mod file_dialog;
mod host;
mod hotkey;
mod ime;
mod keys;
mod notify;
#[cfg(feature = "wayland")]
mod portal_hotkeys;
pub(crate) mod screen;
pub(crate) mod startup;
pub(crate) mod sys;
mod tray_sni;
#[cfg(feature = "wayland")]
mod wayland;
mod x11;

use super::{AppHandler, WindowConfig};

/// 运行应用：截屏模式离屏渲染存盘；否则按 [`choose_backend`] 连接合成器 / X 服务器，
/// 创建窗口进入事件循环。返回 `false` = 没能（继续）运行：连不上显示 / 显示连接丢失；
/// 其余（含二次实例转发后退出、截图、用户退出）为 `true`。
pub(crate) fn run(
    cfg: WindowConfig,
    mut handler: Box<dyn AppHandler>,
    waker: Option<std::sync::Arc<crate::sync::WakerShared>>,
    single: Option<crate::single_instance::SingleInstance>,
) -> bool {
    super::apply_motion_level(&cfg, system_reduces_motion);
    crate::ui::caret::set_blink_period_ms(if super::motion_forced_off(&cfg) {
        None
    } else {
        Some(crate::ui::caret::BLINK_HALF_MS as u32)
    });

    if let Some(path) = cfg.screenshot.clone() {
        super::run_offscreen(&cfg, &mut handler, &path);
        return true;
    }
    if let Some(si) = &single {
        if !crate::single_instance::arbitrate(&si.app_id) {
            return true;
        }
    }
    host::set_app_id(cfg.app_id.as_deref());
    if cfg.install_desktop_entry {
        match desktop_entry::ensure(&host::app_id(), &cfg.title, cfg.icon.as_ref()) {
            Ok(Some(p)) => log::info!("写入了 {}", p.display()),
            Ok(None) => {}
            Err(e) => eprintln!("[windui] 写 {}.desktop 失败：{e}", host::app_id()),
        }
    }
    let forced = std::env::var("WINDUI_BACKEND").ok();
    let (choice, note) = choose_backend(forced.as_deref(), cfg!(feature = "wayland"));
    match note {
        // 点名要后端的人必须看得见拼错了，与 NotCompiled 一样走 stderr 而不只记日志。
        Some(Note::Unknown) => eprintln!(
            "[windui] WINDUI_BACKEND={:?} 无法识别（可选 x11 / wayland），按默认走 X11",
            forced.unwrap_or_default()
        ),
        Some(Note::NotCompiled) => eprintln!(
            "[windui] WINDUI_BACKEND=wayland，但本次构建未启用 `wayland` feature，改用 X11"
        ),
        None => {}
    }
    if choice == Choice::Wayland {
        #[cfg(feature = "wayland")]
        match wayland::connect() {
            Ok(session) => {
                let _running = screen::WaylandRunning::enter();
                wayland::run_windowed(session, cfg, handler, waker, single);
                return true;
            }
            // 显式指定也回退：程序起不来比「还是 XWayland」糟得多。eprintln 而非只记日志，
            // 点名要 Wayland 的人需要看得见这次没如愿。
            Err(e) => {
                eprintln!("[windui] WINDUI_BACKEND=wayland，但 Wayland 不可用（{e}），回退 X11")
            }
        }
    }
    x11::run_windowed(cfg, handler, waker, single)
}

/// 系统托盘此刻是否可用：会话总线上有 `org.kde.StatusNotifierWatcher`。
/// 连不上总线、没有 Watcher（未装扩展的 GNOME、无头机器）都返回 `false`，不 panic。
pub(crate) fn tray_supported() -> bool {
    tray_sni::supported_on(&tray_sni::Bus::Session)
}

/// 此刻能否跑常驻模式：按 `run` 同一套规则选后端——点名 Wayland 且连得上合成器即可，
/// 否则看能否连上 X 显示（Wayland 会话经 XWayland）。连上即断开。
pub(crate) fn resident_available() -> bool {
    let forced = std::env::var("WINDUI_BACKEND").ok();
    let (choice, _) = choose_backend(forced.as_deref(), cfg!(feature = "wayland"));
    #[cfg(feature = "wayland")]
    if choice == Choice::Wayland && wayland::connect().is_ok() {
        return true;
    }
    let _ = choice;
    x11::can_connect(None)
}

/// 运行期选定的显示后端。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    X11,
    /// 试 Wayland，连不上回退 X11。
    Wayland,
}

/// 选后端时要告诉用户的事。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Note {
    /// `WINDUI_BACKEND` 的值认不出，按默认（X11）处理。
    Unknown,
    /// 点名要 Wayland，但编译时关了 `wayland` feature。
    NotCompiled,
}

/// 选后端：只有 `WINDUI_BACKEND=wayland`（不分大小写）且编进了 Wayland 后端才试 Wayland，
/// 其余一律 X11（Wayland 会话经 XWayland）。
///
/// **暂不按会话自动优先 Wayland**：原生后端已完成并在 GNOME 真桌面验证，但给服务端装饰的桌面
/// 还没实测，且有几处相对 XWayland 的行为差异（全局热键、剪贴板线程等）需要维护者决定是否接受——
/// 条件与剩余风险见 `docs/LINUX_PORTING.md` §8.1。决定之后改为「有 `WAYLAND_DISPLAY` /
/// `WAYLAND_SOCKET` 就优先 Wayland、连不上回退 X11」——改的只是这里未指定分支的返回值与对应单测。
fn choose_backend(forced: Option<&str>, compiled: bool) -> (Choice, Option<Note>) {
    match forced.map(str::trim).filter(|v| !v.is_empty()) {
        None => (Choice::X11, None),
        Some(v) if v.eq_ignore_ascii_case("x11") => (Choice::X11, None),
        Some(v) if v.eq_ignore_ascii_case("wayland") => {
            if compiled {
                (Choice::Wayland, None)
            } else {
                (Choice::X11, Some(Note::NotCompiled))
            }
        }
        Some(_) => (Choice::X11, Some(Note::Unknown)),
    }
}

/// 系统是否偏好暗色外观。
///
/// 依次看：GTK 主题名（`GTK_THEME` 环境变量带 `:dark` 或以 `-dark` 结尾），GNOME 的
/// `color-scheme` 设置（经 `gsettings` 读，桌面没装它就跳过）。都读不到按亮色——理由同
/// win32 侧：那是出厂默认，暗色界面配亮色系统更容易被当成程序坏了。
pub(crate) fn system_prefers_dark() -> bool {
    if let Ok(t) = std::env::var("GTK_THEME") {
        let t = t.to_ascii_lowercase();
        if t.ends_with(":dark") || t.ends_with("-dark") {
            return true;
        }
    }
    std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "color-scheme"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("dark"))
}

/// 系统是否要求减弱动效：GNOME 系（含 Cinnamon / Budgie 等沿用其 schema 的桌面）的
/// `enable-animations` 关掉即是。读不到（非 GNOME 系、没装 `gsettings`）按不要求处理。
fn system_reduces_motion() -> bool {
    std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "enable-animations"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "false")
}

/// 用户偏好的界面语言（BCP-47，按优先级）。
///
/// `LANGUAGE` 是 GNU gettext 的有序偏好表（`zh_CN:en_US`），优先；其次
/// `LC_ALL` / `LC_MESSAGES` / `LANG` 里的单个 locale。`C` / `POSIX` 视为没有偏好。
pub fn system_locales() -> Vec<String> {
    locales_from(|k| std::env::var(k).ok())
}

fn locales_from(get: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |raw: &str| {
        if let Some(tag) = posix_to_bcp47(raw) {
            if !out.contains(&tag) {
                out.push(tag);
            }
        }
    };
    if let Some(list) = get("LANGUAGE").filter(|v| !v.is_empty()) {
        for item in list.split(':') {
            push(item);
        }
    }
    for k in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Some(v) = get(k).filter(|v| !v.is_empty()) {
            push(&v);
            break;
        }
    }
    out
}

/// `zh_CN.UTF-8@xxx` → `zh-CN`；`C` / `POSIX` → `None`。
fn posix_to_bcp47(s: &str) -> Option<String> {
    let base = s.split(['.', '@']).next()?.trim();
    if base.is_empty() || base == "C" || base == "POSIX" {
        return None;
    }
    Some(base.replace('_', "-"))
}

/// 用系统默认程序打开 URL/路径（`xdg-open`，freedesktop 各桌面通用）。不等待其退出。
pub fn open_url(url: &str) {
    let spawned = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        // 另起线程回收子进程，免得留下僵尸进程。
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => log::warn!("xdg-open 启动失败（{url}）：{e}"),
    }
}

/// 拖出到外部程序。X11 后端走 XDND 源端（见 `dnd_source`），原生 Wayland 后端走
/// `wl_data_source`（见 `wayland::drag_out`）。
pub fn drag_files(
    paths: &[impl AsRef<std::path::Path>],
    allow_move: bool,
) -> crate::platform::DragEffect {
    drag_files_with(paths, allow_move, None)
}

/// 见 win32 `drag_files_with`。`before_drop` 的调用时机见 `dnd_source` 模块文档。
pub fn drag_files_with(
    paths: &[impl AsRef<std::path::Path>],
    allow_move: bool,
    before_drop: Option<Box<dyn FnOnce() -> bool>>,
) -> crate::platform::DragEffect {
    #[cfg(feature = "wayland")]
    if wayland::drag_active() {
        return wayland::drag_files_with(paths, allow_move, before_drop);
    }
    dnd_source::drag_files_with(paths, allow_move, before_drop)
}

thread_local! {
    /// 本线程上仍存活的单例窗口键（`Window::single`），见 [`SingleRegistration`]。
    /// 用多重集（`Vec`）而非集合：同键并存本不该发生，但真发生了也要等最后一个关掉才算关。
    static OPEN_SINGLES: std::cell::RefCell<Vec<(String, u32)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 单例窗口键的登记凭据：建窗时取得、随窗口结构体一起 drop 时注销。
///
/// 用 RAII 而不是在 `close_window` 里显式注销：X11 / Wayland 后端的窗口表各有删除路径，
/// 后端整体析构（退出、出错返回）时窗口也不一定逐个走关闭——凭据挂在窗口结构体上，
/// 窗口不在了键就一定不在，不会留下「占着键的鬼窗口」让 `window_open` 永远答 true。
/// 同时记下后端的原生窗口 id（X11 窗口号 / Wayland 后端的窗口键），供按单例键的查询
/// （`event::window_rect`）找到那扇窗口。
pub(super) struct SingleRegistration(String, u32);

impl SingleRegistration {
    /// 无单例键的窗口不登记，返回 `None`。
    pub(super) fn new(key: Option<&str>, native_id: u32) -> Option<Self> {
        let key = key?.to_owned();
        OPEN_SINGLES.with(|s| s.borrow_mut().push((key.clone(), native_id)));
        Some(Self(key, native_id))
    }
}

/// 带这个单例键的窗口的原生 id（同键并存时取最早登记的那个）。
pub(super) fn single_native_id(key: &str) -> Option<u32> {
    OPEN_SINGLES.with(|s| s.borrow().iter().find(|(k, _)| k == key).map(|(_, id)| *id))
}

impl Drop for SingleRegistration {
    fn drop(&mut self) {
        OPEN_SINGLES.with(|s| {
            let mut s = s.borrow_mut();
            // 按（键，id）精确注销：同键并存时删错条目会让按键查询命中已销毁的窗口。
            if let Some(i) = s.iter().position(|(k, id)| *k == self.0 && *id == self.1) {
                s.remove(i);
            }
        });
    }
}

/// 见 `win32::single_window_open`：带这个单例键的窗口当前是否开着（隐藏也算开着）。
/// 读的是线程局部登记表，不借后端，任何时机都可调。
pub(crate) fn single_window_open(key: &str) -> bool {
    OPEN_SINGLES.with(|s| s.borrow().iter().any(|(k, _)| k == key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_registration_tracks_window_lifetime() {
        assert!(!single_window_open("reg-a"));
        let a = SingleRegistration::new(Some("reg-a"), 1);
        assert!(a.is_some());
        assert!(single_window_open("reg-a"));
        assert!(!single_window_open("reg-b"));
        drop(a);
        assert!(!single_window_open("reg-a"));
    }

    #[test]
    fn single_registration_skips_unkeyed_windows() {
        assert!(SingleRegistration::new(None, 1).is_none());
    }

    #[test]
    fn single_registration_duplicate_key_stays_open_until_last_drop() {
        let a = SingleRegistration::new(Some("reg-dup"), 1);
        let b = SingleRegistration::new(Some("reg-dup"), 1);
        drop(a);
        assert!(single_window_open("reg-dup"));
        drop(b);
        assert!(!single_window_open("reg-dup"));
    }

    /// 在「没有 DISPLAY」的环境里跑 `f`，跑完还原。环境变量是进程级的，测试并行，故串行加锁。
    fn without_display<R>(f: impl FnOnce() -> R) -> R {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        /// 出作用域（含 `f` panic）时还原被清掉的环境变量。
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (k, v) in self.0.drain(..) {
                    match v {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _restore = Restore(
            ["DISPLAY", "WINDUI_BACKEND"]
                .map(|k| (k, std::env::var_os(k)))
                .into(),
        );
        std::env::remove_var("DISPLAY");
        std::env::remove_var("WINDUI_BACKEND");
        f()
    }

    #[test]
    fn resident_unavailable_without_display() {
        assert!(!without_display(resident_available));
    }

    #[test]
    fn run_resident_returns_false_without_display() {
        use crate::platform::Tray;
        let started = without_display(|| {
            crate::app::App::resident("t")
                .tray(Tray::new())
                .run_resident()
        });
        assert!(!started, "连不上 X 显示：必须告诉调用方没起来");
    }

    #[test]
    fn unset_defaults_to_x11_even_with_wayland_compiled() {
        assert_eq!(choose_backend(None, true), (Choice::X11, None));
        assert_eq!(
            choose_backend(Some("  "), true),
            (Choice::X11, None),
            "空值视同未设"
        );
    }

    #[test]
    fn explicit_wayland_is_the_only_way_in() {
        assert_eq!(
            choose_backend(Some("Wayland"), true),
            (Choice::Wayland, None)
        );
        assert_eq!(choose_backend(Some("x11"), true), (Choice::X11, None));
        assert_eq!(
            choose_backend(Some("wayland"), false),
            (Choice::X11, Some(Note::NotCompiled))
        );
    }

    #[test]
    fn unknown_value_falls_to_x11_with_a_note() {
        assert_eq!(
            choose_backend(Some("mir"), true),
            (Choice::X11, Some(Note::Unknown))
        );
    }

    #[test]
    fn posix_locales_become_bcp47() {
        assert_eq!(posix_to_bcp47("zh_CN.UTF-8"), Some("zh-CN".into()));
        assert_eq!(posix_to_bcp47("en_US@euro"), Some("en-US".into()));
        assert_eq!(posix_to_bcp47("C"), None);
        assert_eq!(posix_to_bcp47("C.UTF-8"), None);
    }

    #[test]
    fn language_list_takes_priority_and_dedups() {
        let env = |k: &str| match k {
            "LANGUAGE" => Some("zh_CN:en_US".to_string()),
            "LANG" => Some("en_US.UTF-8".to_string()),
            _ => None,
        };
        assert_eq!(locales_from(env), vec!["zh-CN", "en-US"]);
    }

    #[test]
    fn falls_back_to_lang() {
        let env = |k: &str| (k == "LANG").then(|| "ja_JP.UTF-8".to_string());
        assert_eq!(locales_from(env), vec!["ja-JP"]);
    }
}
