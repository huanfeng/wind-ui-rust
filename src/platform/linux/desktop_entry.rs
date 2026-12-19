//! 应用的 `.desktop` 文件：查找，以及按需写一个最小的（[`App::install_desktop_entry`]）。
//!
//! 原生 Wayland 下全局热键走 xdg-desktop-portal，门户凭 `<app_id>.desktop` 认应用，找不到
//! 就拒绝登记（GNOME 50 实测：`App info not found`）。查找顺序按 XDG Base Directory：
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
pub(super) fn find(app_id: &str) -> Option<PathBuf> {
    find_in(&application_dirs(), app_id)
}

/// 用户目录下该写的位置（`$XDG_DATA_HOME/applications/<app_id>.desktop`）。
pub(super) fn user_path(app_id: &str) -> Option<PathBuf> {
    application_dirs()
        .into_iter()
        .next()
        .map(|d| d.join(format!("{app_id}.desktop")))
}

/// 找不到就在用户目录写一个最小的；已存在（任何目录）则不碰。返回写出的路径（没写为 `None`）。
pub(super) fn ensure(app_id: &str, name: &str) -> std::io::Result<Option<PathBuf>> {
    if find(app_id).is_some() {
        return Ok(None);
    }
    let Some(path) = user_path(app_id) else {
        return Ok(None);
    };
    let exe = std::env::current_exe()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, entry_text(name, &exe))?;
    Ok(Some(path))
}

/// 最小的条目：`NoDisplay` 不进应用菜单，`Exec` 指向当前可执行文件。
fn entry_text(name: &str, exe: &Path) -> String {
    // 名称里的换行会把条目截断成两行（后一行成了无效键），压成空格。
    let name = name.replace(['\n', '\r'], " ");
    format!(
        "[Desktop Entry]\nType=Application\nName={name}\nExec={}\nNoDisplay=true\n",
        quote_exec(&exe.to_string_lossy())
    )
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
        let t = entry_text("我的\n应用", Path::new("/usr/bin/app"));
        assert_eq!(
            t,
            "[Desktop Entry]\nType=Application\nName=我的 应用\nExec=/usr/bin/app\nNoDisplay=true\n"
        );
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
