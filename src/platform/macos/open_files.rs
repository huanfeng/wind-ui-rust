//! macOS 「用本应用打开文件」接收：Finder 双击关联文件、「打开方式」、拖到 Dock 图标。
//!
//! 与 URL scheme（见 `url_scheme`）同一类问题：LaunchServices 不把文件放进 argv，而是发
//! `odoc` Apple Event，首次启动与已在运行时都一样。区别在于 `odoc` 是 AppKit 自己接管的
//! 核心事件——它在 `finishLaunching` 里注册处理器（覆盖掉事件循环之前装的任何 Carbon
//! 处理器），再把文件交给 app delegate 的 `application:openURLs:`；delegate 没实现这个
//! 方法时，AppKit 会退到文档控制器并弹「无法打开此类文件」。所以这里不走 Carbon，而是
//! 装一个只实现这一个方法的 delegate。
//!
//! 收到的文件按 `[exe, path…]` 拼成 argv 交给单实例的主线程通路（`deliver_argv`），
//! 对应用而言就是「被带参数再次启动」，复用 `App::single_instance` 的 `on_second`。
//!
//! delegate 实现了这个方法，AppKit 在 `finishLaunching` 里连 `GURL`（自定义 URL scheme）
//! 也一并接管，覆盖 `url_scheme` 先装的 Carbon 处理器，链接同样只会送到这里。所以非文件
//! URL 也得在这里处理：每个按 `[exe, url]` 单独投递，与 `url_scheme` 的投递形状一致。

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSApplicationDelegate};
use objc2_foundation::{NSArray, NSURL};

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "WindUiAppDelegate"]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(application:openURLs:))]
        fn application_open_urls(&self, _application: &NSApplication, urls: &NSArray<NSURL>) {
            let mut paths = Vec::new();
            let mut links = Vec::new();
            for u in (0..urls.count()).map(|i| urls.objectAtIndex(i)) {
                if u.isFileURL() {
                    if let Some(p) = u.path() {
                        paths.push(p.to_string());
                    }
                } else if let Some(s) = u.absoluteString() {
                    links.push(s.to_string());
                }
            }
            let exe = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            for argv in split_argv(&exe, paths, links) {
                crate::single_instance::deliver_argv(argv);
            }
        }
    }
);

/// 把一次 `openURLs` 拆成要投递的 argv：文件合成一条 `[exe, path…]`，每个链接单独一条
/// `[exe, url]`（应用按「一次启动一个链接」解析，合在一起后面的会被当成多余参数丢掉）。
fn split_argv(exe: &str, paths: Vec<String>, links: Vec<String>) -> Vec<Vec<String>> {
    let mut out = Vec::with_capacity(links.len() + 1);
    if !paths.is_empty() {
        let mut argv = Vec::with_capacity(paths.len() + 1);
        argv.push(exe.to_owned());
        argv.extend(paths);
        out.push(argv);
    }
    out.extend(links.into_iter().map(|l| vec![exe.to_owned(), l]));
    out
}

/// 装上 delegate。**须在 `app.run()` 之前**：冷启动时的 `odoc` 在 `finishLaunching` 期间
/// 派发，那时 delegate 必须已经就位。NSApplication 对 delegate 是弱引用，返回值要由调用方
/// 持有到事件循环结束。
pub(crate) fn install(mtm: MainThreadMarker, app: &NSApplication) -> Retained<NSObject> {
    let delegate: Retained<AppDelegate> = unsafe { msg_send![AppDelegate::alloc(mtm), init] };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    delegate.into_super()
}

#[cfg(test)]
mod tests {
    use super::split_argv;

    /// 链接混在文件里时：文件合成一条，每个链接各自一条，不会被拼进文件那条当多余参数。
    #[test]
    fn links_are_delivered_one_per_argv() {
        let out = split_argv(
            "/app",
            vec!["/a.wpkg".into(), "/b.wpkg".into()],
            vec!["myapp://x".into(), "myapp://y".into()],
        );
        assert_eq!(
            out,
            vec![
                vec!["/app".to_string(), "/a.wpkg".into(), "/b.wpkg".into()],
                vec!["/app".to_string(), "myapp://x".into()],
                vec!["/app".to_string(), "myapp://y".into()],
            ]
        );
    }

    #[test]
    fn nothing_to_deliver_when_empty() {
        assert!(split_argv("/app", vec![], vec![]).is_empty());
    }
}
