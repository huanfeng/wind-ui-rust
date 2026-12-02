//! `i18n` feature 关闭时的替身：不带 TOML 解析、复数规则、目录与换语言，
//! 只固定成**一种**语言，给体积敏感的小工具用（关掉约省 145 KiB，见 `docs/API_GUIDE.md`）。
//!
//! 与完整版保持同一套调用写法，`t!`/`tr!` 无需改：
//!
//! - **框架自带文案**（右键菜单、窗口菜单）：固定为一种语言，默认简体中文，开
//!   `builtin-en` feature 换成英文。
//! - **应用自己的文案**：没有译文目录，**key 本身就是文案模板**，如
//!   `tr!("已选 {count} 个文件", count = 3)`。支持 `{名字}` 与 `{0}` 位置占位、
//!   `{{` `}}` 转义；**不支持**复数 / select / 数组下标（保留名 `count` 仅当普通参数）。
//!   占位符找不到对应参数时原样保留，便于一眼看出漏传。

use std::borrow::Cow;

use crate::signal::Signal;

/// 参数值。与完整版一样，`Signal` 参数**每次 resolve 现取**，值变了文案跟着变。
#[derive(Debug, Clone)]
pub enum ArgValue {
    Str(String),
    SigStr(Signal<String>),
    SigInt(Signal<i64>),
}

impl ArgValue {
    fn text(&self) -> String {
        match self {
            ArgValue::Str(s) => s.clone(),
            ArgValue::SigStr(s) => s.get(),
            ArgValue::SigInt(s) => s.get().to_string(),
        }
    }
}

macro_rules! arg_from_display {
    ($($t:ty),*) => { $(impl From<$t> for ArgValue {
        fn from(v: $t) -> Self { ArgValue::Str(v.to_string()) }
    })* };
}
arg_from_display!(
    &str, &String, String, char, bool, i8, i16, i32, i64, isize, u8, u16, u32, u64, usize, f32, f64
);
impl From<Cow<'_, str>> for ArgValue {
    fn from(v: Cow<'_, str>) -> Self {
        ArgValue::Str(v.into_owned())
    }
}
impl From<Signal<String>> for ArgValue {
    fn from(v: Signal<String>) -> Self {
        ArgValue::SigStr(v)
    }
}
impl From<Signal<i64>> for ArgValue {
    fn from(v: Signal<i64>) -> Self {
        ArgValue::SigInt(v)
    }
}

#[cfg(not(feature = "builtin-en"))]
const BUILTIN: &[(&str, &str)] = &[
    ("windui.menu.cut", "剪切"),
    ("windui.menu.copy", "复制"),
    ("windui.menu.paste", "粘贴"),
    ("windui.menu.select_all", "全选"),
    ("windui.window.restore", "还原"),
    ("windui.window.minimize", "最小化"),
    ("windui.window.maximize", "最大化"),
    ("windui.window.close", "关闭"),
];

#[cfg(feature = "builtin-en")]
const BUILTIN: &[(&str, &str)] = &[
    ("windui.menu.cut", "Cut"),
    ("windui.menu.copy", "Copy"),
    ("windui.menu.paste", "Paste"),
    ("windui.menu.select_all", "Select All"),
    ("windui.window.restore", "Restore"),
    ("windui.window.minimize", "Minimize"),
    ("windui.window.maximize", "Maximize"),
    ("windui.window.close", "Close"),
];

/// 待翻译消息的替身：key（即模板）加已转成文本的参数。
#[derive(Debug, Clone)]
pub struct Message {
    key: Cow<'static, str>,
    named: Vec<(Cow<'static, str>, ArgValue)>,
    pos: Vec<ArgValue>,
}

impl Message {
    pub fn new(key: impl Into<Cow<'static, str>>) -> Self {
        Self {
            key: key.into(),
            named: Vec::new(),
            pos: Vec::new(),
        }
    }

    /// 加一个命名参数（`t!("k {name}", name = v)` 展开到这里）。
    pub fn set(mut self, name: impl Into<Cow<'static, str>>, v: impl Into<ArgValue>) -> Self {
        self.named.push((name.into(), v.into()));
        self
    }

    /// 加一个位置参数，按出现顺序对应 `{0}` `{1}`。
    pub fn push(mut self, v: impl Into<ArgValue>) -> Self {
        self.pos.push(v.into());
        self
    }

    pub fn resolve(&self) -> String {
        let tpl = BUILTIN
            .iter()
            .find(|(k, _)| *k == self.key)
            .map_or(self.key.as_ref(), |(_, v)| *v);
        self.render(tpl)
    }

    fn render(&self, tpl: &str) -> String {
        let mut out = String::with_capacity(tpl.len());
        let mut rest = tpl;
        while let Some(i) = rest.find(['{', '}']) {
            out.push_str(&rest[..i]);
            let tail = &rest[i..];
            // `{{` / `}}` 转义成单个括号。
            if tail.starts_with("{{") || tail.starts_with("}}") {
                out.push_str(&tail[..1]);
                rest = &tail[2..];
                continue;
            }
            if let Some(body) = tail.strip_prefix('{') {
                if let Some(end) = body.find('}') {
                    let name = &body[..end];
                    match self.lookup(name) {
                        Some(v) => out.push_str(&v.text()),
                        None => out.push_str(&tail[..end + 2]), // 原样保留
                    }
                    rest = &body[end + 1..];
                    continue;
                }
            }
            // 孤立的括号：原样输出。
            out.push_str(&tail[..1]);
            rest = &tail[1..];
        }
        out.push_str(rest);
        out
    }

    fn lookup(&self, name: &str) -> Option<&ArgValue> {
        if let Ok(i) = name.parse::<usize>() {
            return self.pos.get(i);
        }
        self.named.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
}

#[macro_export]
macro_rules! t {
    ($key:expr $(,)?) => {
        $crate::i18n::Message::new($key)
    };
    ($key:expr, $($args:tt)+) => {{
        let __msg = $crate::i18n::Message::new($key);
        $crate::__i18n_args!(__msg, $($args)+)
    }};
}

#[macro_export]
macro_rules! tr {
    ($($args:tt)*) => {
        $crate::i18n::Message::resolve(&$crate::t!($($args)*))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __i18n_args {
    ($m:expr, $n:ident = $v:expr $(,)?) => {
        $m.set(stringify!($n), $v)
    };
    ($m:expr, $n:ident = $v:expr, $($rest:tt)+) => {
        $crate::__i18n_args!($m.set(stringify!($n), $v), $($rest)+)
    };
    ($m:expr, $v:expr $(,)?) => {
        $m.push($v)
    };
    ($m:expr, $v:expr, $($rest:tt)+) => {
        $crate::__i18n_args!($m.push($v), $($rest)+)
    };
}

#[cfg(test)]
mod tests {

    #[test]
    fn builtin_key_gives_fixed_language_text() {
        let want = if cfg!(feature = "builtin-en") {
            "Copy"
        } else {
            "复制"
        };
        assert_eq!(crate::tr!("windui.menu.copy"), want);
    }

    #[test]
    fn unknown_key_is_used_as_template_with_named_args() {
        assert_eq!(
            crate::tr!("已选 {count} 个文件，来自 {src}", count = 3, src = "下载"),
            "已选 3 个文件，来自 下载"
        );
    }

    #[test]
    fn positional_args_follow_order() {
        assert_eq!(crate::tr!("{1}-{0}", "a", "b"), "b-a");
    }

    #[test]
    fn missing_arg_keeps_placeholder() {
        assert_eq!(crate::tr!("hi {name}"), "hi {name}");
    }

    #[test]
    fn doubled_braces_escape() {
        assert_eq!(crate::tr!("{{x}} {n}", n = 1), "{x} 1");
    }

    #[test]
    fn signal_arg_is_read_at_resolve_time() {
        let n = crate::signal::signal(1i64);
        let m = crate::t!("n={n}", n = n);
        assert_eq!(m.resolve(), "n=1");
        n.set(5);
        assert_eq!(m.resolve(), "n=5");
    }

    #[test]
    fn lone_brace_passes_through() {
        assert_eq!(crate::tr!("a } b { c"), "a } b { c");
    }

    #[test]
    fn t_resolves_the_same_as_tr() {
        assert_eq!(crate::t!("v={v}", v = 7).resolve(), "v=7");
    }
}
