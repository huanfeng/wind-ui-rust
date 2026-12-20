//! 原生 Wayland 的全局热键：xdg-desktop-portal 的 `GlobalShortcuts`。
//!
//! Wayland 协议刻意不让应用抓全局按键，只能请桌面代劳。GNOME 50 上实测的门户行为（决定了
//! 这里的形状）：
//!
//! - 非沙盒应用须先 `org.freedesktop.host.portal.Registry.Register(app_id)`，否则一切请求
//!   都被拒（`An app id is required`）；`app_id` 又必须有对应的 `.desktop`，否则登记失败
//!   （`App info not found`）。
//! - 首次 `BindShortcuts` 弹授权框，列出各热键的描述与**建议**组合；用户批准后桌面记住，
//!   以后启动直接生效、不再弹框。批准过的热键再改建议组合会被忽略——组合归用户管，在系统
//!   设置里改。所以 [`HotkeyOp::Rebind`] 在这里落不了地。
//! - 一个会话只能绑定一次（第二次直接失败），新会话里出现新热键 id 会重新弹框，用户取消则
//!   整个会话一个热键都没有。所以运行期不重新绑定：停用只是不再调用回调。
//! - `Activated` 信号的选项里带 `activation_token`：热键唤起窗口时拿它换焦点。
//!
//! 线程模型同托盘（`tray_sni`）：D-Bus 往返（含等用户点授权框）都在专职线程上，命中的热键
//! 入队后写唤醒管道，UI 线程醒来在 [`PortalHotkeys::take_fired`] 里跑回调。空闲时专职线程
//! 阻塞在信号迭代器上，不轮询。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::event::{Hotkey, HotkeyCtx, HotkeyOp, Key, WindowOp};
use crate::platform::HotkeyBinding;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const REGISTRY: &str = "org.freedesktop.host.portal.Registry";

/// 一次命中：热键序号与门户给的激活令牌。
struct Fired {
    index: usize,
    token: Option<String>,
}

#[derive(Default)]
struct Shared {
    fired: Mutex<VecDeque<Fired>>,
}

struct Slot {
    callback: Box<dyn FnMut(&mut HotkeyCtx)>,
    enabled: bool,
}

/// UI 线程这一侧：回调与启停状态。门户交互全在专职线程上。
pub(super) struct PortalHotkeys {
    slots: Vec<Slot>,
    shared: Arc<Shared>,
    rebind_warned: bool,
}

/// 一次命中的产出：回调声明的窗口意图，与可用来换焦点的激活令牌。
pub(super) struct Activation {
    pub op: Option<WindowOp>,
    pub token: Option<String>,
}

impl PortalHotkeys {
    /// 起专职线程登记、绑定并监听。失败（总线 / 门户 / `.desktop` / 用户拒绝）都在那条线程上
    /// 打印原因，热键静默失效、应用照常运行——与其它平台「注册失败不阻启动」一致。
    pub(super) fn install(app_id: String, bindings: Vec<HotkeyBinding>) -> Self {
        let specs: Vec<Spec> = bindings
            .iter()
            .enumerate()
            .map(|(i, b)| Spec {
                id: shortcut_id(i),
                description: b
                    .description
                    .clone()
                    .unwrap_or_else(|| display_text(b.hotkey)),
                trigger: preferred_trigger(b.hotkey),
            })
            .collect();
        let shared = Arc::new(Shared::default());
        let sh = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("windui-hotkeys".into())
            .spawn(move || portal_thread(&app_id, &specs, &sh));
        if let Err(e) = spawned {
            eprintln!("[windui] 起不了全局热键线程，热键不可用：{e}");
        }
        PortalHotkeys {
            slots: bindings
                .into_iter()
                .map(|b| Slot {
                    callback: b.callback,
                    enabled: true,
                })
                .collect(),
            shared,
            rebind_warned: false,
        }
    }

    /// 取走已命中的热键，跑各自的回调（停用的跳过）。
    pub(super) fn take_fired(&mut self) -> Vec<Activation> {
        let fired: Vec<Fired> = match self.shared.fired.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for f in fired {
            let Some(slot) = self.slots.get_mut(f.index).filter(|s| s.enabled) else {
                continue;
            };
            let mut ctx = HotkeyCtx::default();
            {
                let _g = crate::platform::EventDispatchGuard::enter();
                (slot.callback)(&mut ctx);
            }
            out.push(Activation {
                op: ctx.take_op(),
                token: f.token,
            });
        }
        out
    }

    /// 运行期改绑 / 启停（`HotkeyHandle`）。门户下改不了组合，只能提示；停用即不再调回调。
    pub(super) fn apply(&mut self, id: usize, op: HotkeyOp) {
        let Some(slot) = self.slots.get_mut(id) else {
            return;
        };
        match op {
            HotkeyOp::SetEnabled(on) => slot.enabled = on,
            HotkeyOp::Rebind(hk) => {
                if !std::mem::replace(&mut self.rebind_warned, true) {
                    eprintln!(
                        "[windui] Wayland 下全局热键的组合由用户在系统设置里决定，应用改不了\
                         （本次请求改为 {}，已忽略）",
                        display_text(hk)
                    );
                }
            }
        }
    }
}

/// 交给门户的一条热键。
struct Spec {
    id: String,
    description: String,
    trigger: Option<String>,
}

/// 门户里的热键 id：按注册顺序编号。门户凭它记住用户选的组合，所以顺序要稳定。
fn shortcut_id(index: usize) -> String {
    format!("hotkey-{index}")
}

fn index_of(id: &str) -> Option<usize> {
    id.strip_prefix("hotkey-")?.parse().ok()
}

fn portal_thread(app_id: &str, specs: &[Spec], shared: &Shared) {
    let conn = match super::tray_sni::Bus::Session.connect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[windui] 无法接入会话总线，全局热键不可用：{e}");
            return;
        }
    };
    if let Err(e) = register(&conn, app_id) {
        return report_register_error(app_id, &e);
    }
    let session = match create_session(&conn) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "[windui] 桌面的 xdg-desktop-portal 不支持全局热键（GlobalShortcuts），热键不可用：{e}"
            );
            return;
        }
    };
    // 先订阅、后绑定：用户批准与第一次按键之间没有缝。
    let activated = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(IFACE)
        .and_then(|b| b.member("Activated"))
        .map(|b| b.build());
    let iter = match activated.and_then(|r| MessageIterator::for_match_rule(r, &conn, Some(64))) {
        Ok(it) => it,
        Err(e) => {
            eprintln!("[windui] 订阅全局热键信号失败，热键不可用：{e}");
            return;
        }
    };
    match bind(&conn, &session, specs) {
        Ok(0) => {}
        Ok(code) => {
            eprintln!(
                "[windui] 全局热键未获批准（门户返回 {code}：用户取消或桌面拒绝），热键不可用；\
                 重启应用会再次询问"
            );
            return;
        }
        Err(e) => {
            eprintln!("[windui] 绑定全局热键失败，热键不可用：{e}");
            return;
        }
    }
    for msg in iter {
        let Ok(msg) = msg else { continue };
        let body = msg.body();
        let Ok((path, id, _ts, opts)) =
            body.deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>()
        else {
            continue;
        };
        if path.as_str() != session.as_str() {
            continue;
        }
        let Some(index) = index_of(&id) else { continue };
        let token = opts.get("activation_token").and_then(string_of);
        if let Ok(mut q) = shared.fired.lock() {
            q.push_back(Fired { index, token });
        }
        super::sys::wake();
    }
}

/// 向门户报上 app id。门户太旧没有这个接口时照常往下走（那时它自己从进程推断）。
fn register(conn: &Connection, app_id: &str) -> zbus::Result<()> {
    let opts: HashMap<&str, Value> = HashMap::new();
    match conn.call_method(
        Some(PORTAL),
        PORTAL_PATH,
        Some(REGISTRY),
        "Register",
        &(app_id, opts),
    ) {
        Ok(_) => Ok(()),
        Err(zbus::Error::MethodError(name, _, _))
            if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod"
                || name.as_str() == "org.freedesktop.DBus.Error.UnknownInterface" =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn report_register_error(app_id: &str, e: &zbus::Error) {
    let missing = super::desktop_entry::find(app_id).is_none();
    if missing {
        let at = super::desktop_entry::user_path(app_id)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| format!("~/.local/share/applications/{app_id}.desktop"));
        eprintln!(
            "[windui] 全局热键不可用：桌面门户要求应用装有 {app_id}.desktop（未找到）。由安装包装上，\
             或放到 {at}，或调 App::install_desktop_entry() 让 windui 补一个最小的；另请用 \
             App::app_id 设成与它同名的反向域名。门户原话：{e}"
        );
    } else {
        eprintln!("[windui] 全局热键不可用：桌面门户不认应用标识 {app_id}：{e}");
    }
}

fn create_session(conn: &Connection) -> zbus::Result<OwnedObjectPath> {
    let session_token = handle_token("s");
    let (code, results) = request(conn, "CreateSession", |opts| {
        opts.insert("session_handle_token", Value::from(session_token.clone()));
        conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(IFACE),
            "CreateSession",
            &(&*opts,),
        )
    })?;
    if code != 0 {
        return Err(zbus::Error::Failure(format!("CreateSession 返回 {code}")));
    }
    results
        .get("session_handle")
        .and_then(string_of)
        .and_then(|s| OwnedObjectPath::try_from(s).ok())
        .ok_or_else(|| zbus::Error::Failure("CreateSession 没给 session_handle".into()))
}

/// 绑定全部热键，返回门户的响应码（0 = 成功，1 = 用户取消，2 = 其它）。
fn bind(conn: &Connection, session: &OwnedObjectPath, specs: &[Spec]) -> zbus::Result<u32> {
    let shortcuts: Vec<(&str, HashMap<&str, Value>)> = specs
        .iter()
        .map(|s| {
            let mut m: HashMap<&str, Value> = HashMap::new();
            m.insert("description", Value::from(s.description.as_str()));
            if let Some(t) = &s.trigger {
                m.insert("preferred_trigger", Value::from(t.as_str()));
            }
            (s.id.as_str(), m)
        })
        .collect();
    let session = session.as_ref();
    let (code, results) = request(conn, "BindShortcuts", |opts| {
        conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(IFACE),
            "BindShortcuts",
            &(&session, &shortcuts, "", &*opts),
        )
    })?;
    if code == 0 {
        log::info!("全局热键已绑定：{:?}", results.get("shortcuts"));
    }
    Ok(code)
}

/// 门户的「请求 / 响应」：先按可预知的请求路径订阅 `Response`，再发起调用，等用户 / 桌面
/// 给出结果（`BindShortcuts` 要等用户点授权框，可能很久——这在专职线程上，界面不卡）。
fn request(
    conn: &Connection,
    what: &str,
    call: impl FnOnce(&mut HashMap<&str, Value>) -> zbus::Result<zbus::Message>,
) -> zbus::Result<(u32, HashMap<String, OwnedValue>)> {
    let token = handle_token("r");
    let sender = conn
        .unique_name()
        .map(|n| request_sender(n.as_str()))
        .ok_or_else(|| zbus::Error::Failure("会话总线没给本连接分配名字".into()))?;
    let path = format!("{PORTAL_PATH}/request/{sender}/{token}");
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")?
        .member("Response")?
        .path(path.as_str())?
        .build();
    let mut responses = MessageIterator::for_match_rule(rule, conn, Some(4))?;
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::from(token.clone()));
    call(&mut opts)?;
    let msg = responses
        .next()
        .ok_or_else(|| zbus::Error::Failure(format!("{what}：连接在等响应时断了")))??;
    msg.body()
        .deserialize::<(u32, HashMap<String, OwnedValue>)>()
}

/// 请求路径里的发送方段：唯一名去掉开头的 `:`，`.` 换成 `_`（门户规范的写法）。
fn request_sender(unique: &str) -> String {
    unique.trim_start_matches(':').replace('.', "_")
}

/// 每次调用唯一的句柄令牌（同一进程内单调递增即可）。
fn handle_token(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    format!(
        "windui_{prefix}{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn string_of(v: &OwnedValue) -> Option<String> {
    match &**v {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

/// 按 XDG 快捷键规范写的建议组合（`CTRL+ALT+w`）：修饰键大写，键名取 xkb keysym 名。
/// 映射不出键名（`Key::Other`、修饰键本身）时不给建议，由用户在授权框里自己选。
fn preferred_trigger(hk: Hotkey) -> Option<String> {
    let key = keysym_name(hk.key)?;
    let mut parts: Vec<&str> = Vec::new();
    if hk.mods.ctrl {
        parts.push("CTRL");
    }
    if hk.mods.alt {
        parts.push("ALT");
    }
    if hk.mods.shift {
        parts.push("SHIFT");
    }
    if hk.mods.meta {
        parts.push("LOGO");
    }
    let mut s = parts.join("+");
    if !s.is_empty() {
        s.push('+');
    }
    s.push_str(&key);
    Some(s)
}

fn keysym_name(key: Key) -> Option<String> {
    let name = match key {
        // 字母用小写 keysym（大写字母是带 Shift 的另一个 keysym）。
        Key::Char(c) if c.is_ascii_alphanumeric() => {
            return Some(c.to_ascii_lowercase().to_string())
        }
        Key::Char(c) => match c {
            ' ' => "space",
            ',' => "comma",
            '.' => "period",
            '/' => "slash",
            ';' => "semicolon",
            '\'' => "apostrophe",
            '[' => "bracketleft",
            ']' => "bracketright",
            '\\' => "backslash",
            '-' => "minus",
            '=' => "equal",
            '`' => "grave",
            _ => return None,
        },
        Key::F(n) if (1..=24).contains(&n) => return Some(format!("F{n}")),
        Key::Tab => "Tab",
        Key::Enter => "Return",
        Key::Escape => "Escape",
        Key::Backspace => "BackSpace",
        Key::Delete => "Delete",
        Key::Space => "space",
        Key::Left => "Left",
        Key::Right => "Right",
        Key::Up => "Up",
        Key::Down => "Down",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "Page_Up",
        Key::PageDown => "Page_Down",
        Key::Insert => "Insert",
        Key::NumpadAdd => "KP_Add",
        Key::NumpadSubtract => "KP_Subtract",
        Key::NumpadMultiply => "KP_Multiply",
        Key::NumpadDivide => "KP_Divide",
        Key::ContextMenu => "Menu",
        _ => return None,
    };
    Some(name.into())
}

/// 给人看的组合文字（`Ctrl+Alt+W`），没给描述时充当授权框里的描述。
fn display_text(hk: Hotkey) -> String {
    let mut s = String::new();
    for (on, name) in [
        (hk.mods.ctrl, "Ctrl+"),
        (hk.mods.alt, "Alt+"),
        (hk.mods.shift, "Shift+"),
        (hk.mods.meta, "Super+"),
    ] {
        if on {
            s.push_str(name);
        }
    }
    match hk.key {
        Key::Char(c) => s.extend(c.to_uppercase()),
        Key::F(n) => s.push_str(&format!("F{n}")),
        other => s.push_str(&keysym_name(other).unwrap_or_else(|| format!("{other:?}"))),
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_follows_xdg_shortcut_spec() {
        let hk = Hotkey::new(Key::Char('W')).ctrl().alt();
        assert_eq!(preferred_trigger(hk).as_deref(), Some("CTRL+ALT+w"));
        let hk = Hotkey::new(Key::F(5)).shift().meta();
        assert_eq!(preferred_trigger(hk).as_deref(), Some("SHIFT+LOGO+F5"));
        let hk = Hotkey::new(Key::Space).ctrl();
        assert_eq!(preferred_trigger(hk).as_deref(), Some("CTRL+space"));
        // 映射不出键名就不给建议，交给用户在授权框里选。
        assert_eq!(
            preferred_trigger(Hotkey::new(Key::Other(0x1234)).ctrl()),
            None
        );
    }

    #[test]
    fn display_text_reads_like_a_shortcut() {
        assert_eq!(
            display_text(Hotkey::new(Key::Char('d')).ctrl().alt()),
            "Ctrl+Alt+D"
        );
        assert_eq!(
            display_text(Hotkey::new(Key::PageUp).meta()),
            "Super+Page_Up"
        );
    }

    #[test]
    fn shortcut_ids_round_trip() {
        assert_eq!(index_of(&shortcut_id(7)), Some(7));
        assert_eq!(index_of("other"), None);
        assert_eq!(index_of("hotkey-x"), None);
    }

    #[test]
    fn request_sender_matches_portal_convention() {
        assert_eq!(request_sender(":1.217"), "1_217");
    }

    #[test]
    fn disabled_slot_is_skipped_and_rebind_is_ignored() {
        let hits = std::rc::Rc::new(std::cell::Cell::new(0));
        let h = hits.clone();
        let mut hk = PortalHotkeys {
            slots: vec![Slot {
                callback: Box::new(move |ctx| {
                    h.set(h.get() + 1);
                    ctx.show_window();
                }),
                enabled: true,
            }],
            shared: Arc::new(Shared::default()),
            rebind_warned: false,
        };
        let push = |hk: &PortalHotkeys, token: Option<&str>| {
            hk.shared.fired.lock().unwrap().push_back(Fired {
                index: 0,
                token: token.map(Into::into),
            })
        };
        push(&hk, Some("tok"));
        let out = hk.take_fired();
        assert_eq!(hits.get(), 1);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].op, Some(WindowOp::Show));
        assert_eq!(out[0].token.as_deref(), Some("tok"));

        hk.apply(0, HotkeyOp::SetEnabled(false));
        push(&hk, None);
        assert!(hk.take_fired().is_empty());
        assert_eq!(hits.get(), 1, "停用后不再调回调");

        hk.apply(0, HotkeyOp::SetEnabled(true));
        hk.apply(0, HotkeyOp::Rebind(Hotkey::new(Key::Char('J')).ctrl()));
        push(&hk, None);
        assert_eq!(hk.take_fired().len(), 1, "改绑被忽略，原热键照常可用");
        // 越界的序号（门户报了不认识的热键）不崩。
        hk.shared.fired.lock().unwrap().push_back(Fired {
            index: 9,
            token: None,
        });
        assert!(hk.take_fired().is_empty());
    }
}
