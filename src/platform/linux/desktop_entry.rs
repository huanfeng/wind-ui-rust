//! 应用的 `.desktop` 文件：查找，以及按需写一个最小的（[`App::install_desktop_entry`]）。
//!
//! 原生 Wayland 下全局热键走 xdg-desktop-portal，门户凭 `<app_id>.desktop` 认应用，找不到
//! 就拒绝登记（GNOME 50 实测：`App info not found`）。没有 `xdg-toplevel-icon-v1` 的合成器
//! （GNOME / mutter、Deepin Treeland）上，任务栏与 Alt-Tab 的窗口图标也只认这个文件的 `Icon=`，
//! 故应用设了图标时一并写出 PNG 并填上绝对路径。
//!
//! 我们写的条目带 [`MARK`]：下次启动内容有变（可执行文件挪了位置、图标换了）就重写；不带的
//! （应用自己装的、用户改过的）一律不碰。查找顺序按 XDG Base Directory：
//! `$XDG_DATA_HOME`（缺省 `~/.local/share`）在前，`$XDG_DATA_DIRS`（缺省
//! `/usr/local/share:/usr/share`）在后，各取其下的 `applications/`。
//!
//! [`App::install_desktop_entry`]: crate::app::App::install_desktop_entry

use std::path::{Path, PathBuf};

/// 按 XDG 规则列出放 `.desktop` 的目录，用户目录在前。
fn application_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| h.join(".local/share")));
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    data_home
        .into_iter()
        .chain(
            data_dirs
                .split(':')
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
        )
        .map(|d| d.join("applications"))
        .collect()
}

/// 在给定目录里找 `<app_id>.desktop`。
fn find_in(dirs: &[PathBuf], app_id: &str) -> Option<PathBuf> {
    let name = format!("{app_id}.desktop");
    dirs.iter().map(|d| d.join(&name)).find(|p| p.is_file())
}

/// 系统里已装的 `<app_id>.desktop`。
/// 全局热键门户的诊断用（`portal_hotkeys`，只在 `wayland` feature 下）。
#[cfg(feature = "wayland")]
pub(super) fn find(app_id: &str) -> Option<PathBuf> {
    find_in(&application_dirs(), app_id)
}

/// 用户目录下该写的位置（`$XDG_DATA_HOME/applications/<app_id>.desktop`）。
/// 全局热键门户的诊断用（`portal_hotkeys`，只在 `wayland` feature 下）。
#[cfg(feature = "wayland")]
pub(super) fn user_path(app_id: &str) -> Option<PathBuf> {
    application_dirs()
        .into_iter()
        .next()
        .map(|d| d.join(format!("{app_id}.desktop")))
}

/// 我们写出的条目的标记行（扩展键须以 `X-` 开头）。
const MARK: &str = "X-Windui-Generated=true";

/// 图标 PNG 的边长：GNOME 概览与 Alt-Tab 在 200% 下要到 192 左右，256 够用且只在磁盘上。
const ICON_PX: u32 = 256;

/// 找不到就在用户目录写一个最小的；我们以前写的、内容变了就重写；别人的（任何目录）不碰。
/// 返回写出的路径（没写为 `None`）。`icon` 有值时把它画成 PNG 存到
/// `$XDG_DATA_HOME/windui/icons/<app_id>.png` 并写进 `Icon=`。
pub(super) fn ensure(
    app_id: &str,
    name: &str,
    icon: Option<&crate::icon::IconSource>,
) -> std::io::Result<Option<PathBuf>> {
    let dirs = application_dirs();
    let Some(icon_dir) = dirs
        .first()
        .and_then(|d| d.parent())
        .map(|share| share.join("windui/icons"))
    else {
        return Ok(None);
    };
    let png = icon.and_then(|src| src.at(ICON_PX).to_png());
    let exe = std::env::current_exe()?;
    ensure_in(&dirs, &icon_dir, app_id, name, &exe, png.as_deref())
}

fn ensure_in(
    dirs: &[PathBuf],
    icon_dir: &Path,
    app_id: &str,
    name: &str,
    exe: &Path,
    png: Option<&[u8]>,
) -> std::io::Result<Option<PathBuf>> {
    let Some(path) = dirs.first().map(|d| d.join(format!("{app_id}.desktop"))) else {
        return Ok(None);
    };
    let old = match find_in(dirs, app_id) {
        // 用户目录里那份若是我们写的，可以更新；别处的、或不带标记的，都不是我们的。
        Some(p) if p == path => match std::fs::read_to_string(&p) {
            Ok(t) if t.lines().any(|l| l.trim() == MARK) => Some(t),
            _ => return Ok(None),
        },
        Some(_) => return Ok(None),
        None => None,
    };
    let icon_path = match png {
        Some(png) => {
            let p = icon_dir.join(format!("{app_id}.png"));
            if std::fs::read(&p).ok().as_deref() != Some(png) {
                std::fs::create_dir_all(icon_dir)?;
                std::fs::write(&p, png)?;
            }
            Some(p)
        }
        None => None,
    };
    let text = entry_text(name, exe, icon_path.as_deref());
    if old.as_deref() == Some(text.as_str()) {
        return Ok(None);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, text)?;
    Ok(Some(path))
}

/// 最小的条目：`NoDisplay` 不进应用菜单，`Exec` 指向当前可执行文件，有图标时 `Icon=` 绝对路径。
fn entry_text(name: &str, exe: &Path, icon: Option<&Path>) -> String {
    // 名称里的换行会把条目截断成两行（后一行成了无效键），压成空格。
    // 反斜杠按 string 类型值转义（`C:\temp` 里的 `\t` 否则会被读成制表符，未知转义让 glib 拒收整个条目）。
    let name = name.replace(['\n', '\r'], " ").replace('\\', "\\\\");
    let mut t = format!(
        "[Desktop Entry]\nType=Application\nName={name}\nExec={}\n",
        quote_exec(&exe.to_string_lossy())
    );
    if let Some(icon) = icon {
        // string 类型值：反斜杠与换行要转义。
        let v = icon
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('\n', "\\n");
        t.push_str(&format!("Icon={v}\n"));
    }
    t.push_str("NoDisplay=true\n");
    t.push_str(MARK);
    t.push('\n');
    t
}

/// 按 Desktop Entry 规范给 `Exec` 的参数加引号：含空白或保留字符时整体用双引号包起，
/// 引号内的 `"` `` ` `` `$` `\` 要转义。`%` 在 `Exec` 里是字段码的引导符，字面量写成 `%%`。
///
/// 转义有两层：先按「引号规则」在这几个字符前加 `\`，整行再按 string 类型值的转义规则把
/// 每个 `\` 写成 `\\`（规范原话：后者先于前者解析）。于是文件里 `$` 写作 `\\$`、字面
/// 反斜杠写作四个反斜杠——只写一层的话 `\$` 是无效的 string 转义，glib 会拒收整个条目。
fn quote_exec(arg: &str) -> String {
    let arg = arg.replace('%', "%%");
    let reserved = |c: char| c.is_whitespace() || "\"'\\><~|&;$*?#()`".contains(c);
    if !arg.chars().any(reserved) {
        return arg;
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        match c {
            // 引号规则 `\\` + string 转义各翻一倍 = 四个。
            '\\' => out.push_str("\\\\\\\\"),
            // 引号规则 `\` 经 string 转义成 `\\`，后跟字符本身。
            '"' | '`' | '$' => {
                out.push_str("\\\\");
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_exec_is_unquoted() {
        assert_eq!(quote_exec("/opt/app/bin/app"), "/opt/app/bin/app");
    }

    #[test]
    fn exec_with_space_and_specials_is_quoted_and_escaped() {
        // 文件里要写成 `\\$`（两层转义），见 quote_exec 的说明。
        assert_eq!(
            quote_exec("/home/u/My Apps/a$b"),
            r#""/home/u/My Apps/a\\$b""#
        );
        assert_eq!(quote_exec(r"/tmp/a\b c"), r#""/tmp/a\\\\b c""#);
        assert_eq!(quote_exec("/tmp/a\"b c"), r#""/tmp/a\\"b c""#);
        // 百分号无论加不加引号都要写成 %%，否则会被当成字段码。
        assert_eq!(quote_exec("/tmp/100%app"), "/tmp/100%%app");
    }

    #[test]
    fn entry_is_minimal_and_hidden() {
        let t = entry_text("我的\n应用", Path::new("/usr/bin/app"), None);
        assert_eq!(
            t,
            "[Desktop Entry]\nType=Application\nName=我的 应用\nExec=/usr/bin/app\nNoDisplay=true\nX-Windui-Generated=true\n"
        );
        assert!(entry_text(r"C:\temp", Path::new("/a"), None).contains(r"Name=C:\\temp"));
        let t = entry_text("a", Path::new("/usr/bin/app"), Some(Path::new("/h/i.png")));
        assert!(t.contains("\nIcon=/h/i.png\nNoDisplay=true\n"), "{t}");
    }

    #[test]
    fn ensure_writes_refreshes_own_entry_and_never_touches_foreign_ones() {
        let base = std::env::temp_dir().join(format!("windui-ensure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (user, sys, icons) = (base.join("user"), base.join("sys"), base.join("icons"));
        let dirs = vec![user.clone(), sys.clone()];
        let exe = Path::new("/opt/a/app");
        // 首次：写条目与图标。
        let p = ensure_in(&dirs, &icons, "x.Y", "X", exe, Some(b"png1")).unwrap();
        assert_eq!(p, Some(user.join("x.Y.desktop")));
        assert_eq!(std::fs::read(icons.join("x.Y.png")).unwrap(), b"png1");
        let t = std::fs::read_to_string(user.join("x.Y.desktop")).unwrap();
        assert!(t.contains(&format!("Icon={}", icons.join("x.Y.png").display())));
        // 内容不变：不重写。
        assert_eq!(
            ensure_in(&dirs, &icons, "x.Y", "X", exe, Some(b"png1")).unwrap(),
            None
        );
        // 可执行文件挪了：自己的条目重写。
        let moved = Path::new("/opt/b/app");
        assert!(ensure_in(&dirs, &icons, "x.Y", "X", moved, None)
            .unwrap()
            .is_some());
        let t = std::fs::read_to_string(user.join("x.Y.desktop")).unwrap();
        assert!(t.contains("Exec=/opt/b/app") && !t.contains("Icon="), "{t}");
        // 用户目录里别人的（无标记）：不碰。
        std::fs::write(user.join("o.P.desktop"), "[Desktop Entry]\nName=mine\n").unwrap();
        assert_eq!(
            ensure_in(&dirs, &icons, "o.P", "X", exe, None).unwrap(),
            None
        );
        assert_eq!(
            std::fs::read_to_string(user.join("o.P.desktop")).unwrap(),
            "[Desktop Entry]\nName=mine\n"
        );
        // 系统目录里已有：即便带标记也不在用户目录另写一份。
        std::fs::create_dir_all(&sys).unwrap();
        std::fs::write(sys.join("s.Q.desktop"), MARK).unwrap();
        assert_eq!(
            ensure_in(&dirs, &icons, "s.Q", "X", exe, None).unwrap(),
            None
        );
        assert!(!user.join("s.Q.desktop").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn find_prefers_first_dir_and_ignores_missing() {
        let base = std::env::temp_dir().join(format!("windui-desktop-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("x.Y.desktop"), "").unwrap();
        let dirs = vec![a.clone(), b.clone()];
        assert_eq!(find_in(&dirs, "x.Y"), Some(b.join("x.Y.desktop")));
        std::fs::write(a.join("x.Y.desktop"), "").unwrap();
        assert_eq!(find_in(&dirs, "x.Y"), Some(a.join("x.Y.desktop")));
        assert_eq!(find_in(&dirs, "nope"), None);
        let _ = std::fs::remove_dir_all(&base);
    }
}
