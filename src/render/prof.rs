//! 绘制热点计时（仅诊断）。环境变量 `WINDUI_PROF` 非空时启用：各绘制图元把耗时
//! 累加到对应桶，宿主每帧打印拆分。禁用时 [`start`] 不取时钟，零额外开销。
//!
//! 输出去向（见 [`log`]）：默认 stderr；GUI 子系统的 exe 没有控制台，故另有
//! `WINDUI_PROF_FILE=<路径>`（追加写文件，设了它就等于启用画像）与 Windows 上的
//! `OutputDebugStringW`（DebugView / 调试器可见）。

use std::cell::RefCell;
use std::time::Instant;

/// 计时桶下标。
pub const FILL: usize = 0;
pub const STROKE: usize = 1;
pub const TEXT: usize = 2;
pub const SHADOW: usize = 3;
pub const IMAGE: usize = 4;
pub const CLIP: usize = 5;
pub const LAYER: usize = 6;
pub const LAYOUT: usize = 7;
pub const PREP: usize = 8;
pub const N: usize = 9;

const LABELS: [&str; N] = [
    "fill", "stroke", "text", "shadow", "image", "clip", "layer", "layout", "prep",
];

thread_local! {
    static NANOS: RefCell<[u64; N]> = const { RefCell::new([0; N]) };
    static COUNTS: RefCell<[u32; N]> = const { RefCell::new([0; N]) };
}

/// 是否启用绘制计时（读一次缓存）。
pub fn enabled() -> bool {
    use std::sync::OnceLock;
    static E: OnceLock<bool> = OnceLock::new();
    *E.get_or_init(|| {
        std::env::var("WINDUI_PROF").is_ok_and(|v| v != "0" && !v.is_empty())
            || prof_file().is_some()
    })
}

/// `WINDUI_PROF_FILE` 指定的输出文件（读一次缓存；空串视为未设）。
fn prof_file() -> Option<&'static std::path::Path> {
    use std::sync::OnceLock;
    static F: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    F.get_or_init(|| {
        std::env::var_os("WINDUI_PROF_FILE")
            .filter(|v| !v.is_empty())
            .map(Into::into)
    })
    .as_deref()
}

/// 输出一行画像。stderr 恒写；设了 `WINDUI_PROF_FILE` 再追加到文件（每行打开-写-关，
/// 进程被杀也不丢，诊断用途不在乎这点开销）；Windows 另发 `OutputDebugStringW`。
pub fn log(line: &str) {
    eprintln!("{line}");
    if let Some(path) = prof_file() {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    }
    #[cfg(windows)]
    {
        let w: Vec<u16> = line.encode_utf16().chain("\n\0".encode_utf16()).collect();
        // SAFETY: `w` 以 NUL 结尾且在调用期间存活。
        unsafe {
            windows::Win32::System::Diagnostics::Debug::OutputDebugStringW(windows::core::PCWSTR(
                w.as_ptr(),
            ))
        };
    }
}

/// 开始计时；禁用时返回 None（不取时钟）。
pub fn start() -> Option<Instant> {
    if enabled() {
        Some(Instant::now())
    } else {
        None
    }
}

/// 结束计时并累加到 `bucket`。
pub fn end(bucket: usize, t: Option<Instant>) {
    if let Some(t) = t {
        let ns = t.elapsed().as_nanos() as u64;
        NANOS.with(|b| b.borrow_mut()[bucket] += ns);
        COUNTS.with(|c| c.borrow_mut()[bucket] += 1);
    }
}

/// 作用域计时哨兵：drop 时把存活期累加到 `bucket`，覆盖含提前 return 的所有路径。
/// 禁用时不取时钟。用法：`let _g = prof::scope(prof::TEXT);`
pub struct Guard(usize, Option<Instant>);
impl Drop for Guard {
    fn drop(&mut self) {
        end(self.0, self.1);
    }
}
pub fn scope(bucket: usize) -> Guard {
    Guard(bucket, start())
}

/// 取出并清空本帧各桶，格式化为按耗时降序的单行摘要（仅非零桶）。无数据返回空串。
pub fn take_summary() -> String {
    let (nanos, counts) = NANOS.with(|b| {
        COUNTS.with(|c| {
            let mut b = b.borrow_mut();
            let mut c = c.borrow_mut();
            let out = (*b, *c);
            *b = [0; N];
            *c = [0; N];
            out
        })
    });
    let mut items: Vec<(usize, u64, u32)> = (0..N)
        .map(|i| (i, nanos[i], counts[i]))
        .filter(|x| x.1 > 0)
        .collect();
    items.sort_by_key(|x| std::cmp::Reverse(x.1));
    items
        .iter()
        .map(|(i, ns, cnt)| format!("{} {:.2}ms({})", LABELS[*i], *ns as f64 / 1e6, cnt))
        .collect::<Vec<_>>()
        .join("  ")
}
