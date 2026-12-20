//! 剪贴板与文件拖入：`wl_data_device_manager` / `wl_data_device`。
//!
//! # 剪贴板
//!
//! 与 X11 同构——「谁拥有选区，谁负责应答读取」：
//! - **复制**：建一个 `wl_data_source`，声明几种文本 MIME，`set_selection` 带最近一次输入事件
//!   的 serial（合成器凭它认定是用户操作）。别人来读时合成器发 `send`，给一个 fd，我们把文本
//!   写进去再关掉。写是**非阻塞**的：写不完的挂进事件循环的 `poll`（见 [`pump_sends`]），
//!   对方读得慢也不卡界面；对方一直不读，超过 [`SEND_STALL`] 没有进展就放弃。
//! - **粘贴**：跟踪 `selection` 事件给的当前 offer 与它的 MIME 列表。读时 `receive` 一个管道
//!   写端、`flush`、对读端做**限时**读取（[`READ_TIMEOUT`]）。
//!
//! **自家的选区绝不走管道**：合成器同样会把我们自己的 source 包成 offer 发回来，要是照常
//! `receive`，写管道的 `send` 要等事件循环分发——而事件循环此刻正阻塞在读管道上，互等到
//! 超时。每个 source 额外声明一个带进程级随机标记与序号的私有 MIME（[`MARKER`]），见到带它的 offer、
//! 且那个 source 还活着，就按序号取本地文本（source 已没了则是剪贴板管理器照抄的副本，照常读）。
//! 这个 MIME 别的应用也看得见（`wl-paste -l` 会列出来），无害。
//!
//! 「现在剪贴板里是不是我们的」由 [`Owner`] 记账（纯逻辑，有单测）：`set_selection` 之后发一个
//! `wl_display.sync`，合成器按序处理请求，选区事件必先于它的 `done` 到达；到 `done` 还没见到
//! 自己的选区、而窗口又有键盘焦点（合成器只给焦点客户端发选区事件），说明请求被拒了
//! （serial 无效——比如没有任何输入就复制；wlroots 拒绝时既不采用也不发 `cancelled`）。
//! 这时只放弃本地认定（读剪贴板回到实际选区，不再拿本地文本冒充），source 留到下一次选区
//! 事件才释放：万一合成器是异步回发选区、判错了，随后到来的自家选区还能把它认回来——判错的
//! 代价只是多留一个 source，而不是丢掉这次复制。
//!
//! 剪贴板状态是进程级的 `Mutex`（`ClipboardProvider` 是个无状态的单元类型、碰不到 `Wl`）：
//! 协议对象、连接与 `QueueHandle` 都能跨线程用，所以**任何线程**都能读写剪贴板，不必经界面
//! 线程转手——事件仍在界面线程的队列上分发。锁只在取值 / 改账时持有，读管道期间不占着，
//! 读别人的选区时调用线程自己限时读。写用的是界面线程记下的最近输入 serial。
//!
//! 与 X11 的另一处差异：Wayland 没有剪贴板管理器协议，**应用退出后复制的内容随之消失**
//! （除非桌面自带剪贴板管理器接管，GNOME / KDE 通常有）。
//!
//! # 文件拖入
//!
//! `enter` 时 offer 的 MIME 已经到齐：含 `text/uri-list` 且窗口没被模态子窗挡住就 `accept` +
//! `set_actions(copy)`（拖动途中模态状态变了，`motion` 里改口）；`drop` 时同样经管道限时读出
//! uri-list，解析（`host::parse_uri_list`，与 XDND 同一份）后按落点交给 `on_drop_files`，读到了
//! 路径才 `finish`（否则只销毁 offer，源端收到 `cancelled` 即知失败）。
//!
//! 拖入读数据是**异步**的（与 XDND 一致）：放下时只发 `receive`，读端挂进事件循环的 `poll`
//! （[`Wl::pump_drops`]），读到 EOF 再解析交付；源端卡住也不冻界面，[`READ_TIMEOUT`] 内没写完
//! 就放弃。读的期间目标窗口关了，读完也不交付、不 `finish`。
//!
//! 文件拖出在 `drag_out`。不做：primary selection（中键粘贴，`zwp_primary_selection`）。
//!
//! 图片与文本同一套：source 的内容是 [`Payload`]，图片只声明 `image/png`，读时挑 offer 里的
//! `image/png`。同一时刻剪贴板里只有一种内容（与 X11 后端一致）。

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::{
    wl_callback, wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_seat,
    wl_surface,
};
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle, WEnum};

use super::super::host;
use super::Wl;

/// 读别家剪贴板 / 拖入数据的时限。与 X11 后端（1 秒等应答 + 1.5 秒总限）同量级：够对方
/// 应用在正常负载下应答，又不至于让一次卡死的源端把界面冻住太久。
const READ_TIMEOUT: Duration = Duration::from_millis(1500);

/// 读入上限：剪贴板里真有几十 MB 文本也不该让一次粘贴吃掉等量内存以上。超出即丢弃。
const READ_LIMIT: usize = 64 << 20;

/// 应答 `send` 时对方多久不读就放弃（关 fd，对方读到截断的内容）。
const SEND_STALL: Duration = Duration::from_secs(5);

/// 我们提供的文本 MIME。`UTF8_STRING` / `TEXT` / `STRING` 是 X11 的目标名：XWayland 把 X 应用
/// 的读取请求按原名转过来，不列的话 X 应用粘贴不到。内容一律写 UTF-8（与 X11 后端应答
/// `STRING` 的做法一致）。
const OFFER_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "TEXT",
    "STRING",
];

/// 私有标记 MIME 的前缀，完整形如 `application/x-windui-source;token=1f3a…;id=4`。token 是
/// 进程启动时取的随机值而不是 pid：Flatpak 等沙箱里各应用的 pid 常常相同（都是 2）。
const MARKER: &str = "application/x-windui-source;token=";

const URI_LIST: &str = "text/uri-list";

/// 图片只交换 PNG：与 X11 后端、Windows / macOS 的剪贴板图片同一格式，浏览器、截图工具、
/// 图像编辑器都认。
const PNG_MIME: &str = "image/png";

/// 一个 source 提供的内容：文本或 PNG（同一时刻只有一种，与 X11 后端一致）。
#[derive(Clone)]
enum Payload {
    Text(Arc<str>),
    Png(Arc<[u8]>),
}

impl Payload {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Text(t) => t.as_bytes(),
            Self::Png(b) => b,
        }
    }

    /// 应答别人以 `mime` 来读：文本 source 对它声明的任一文本 MIME 都回 UTF-8；PNG source 只回
    /// `image/png`。不该回的（含我们的私有标记 MIME）返回 `None`，调用方关掉 fd 即可。
    fn answer(&self, mime: &str) -> Option<Self> {
        match self {
            Self::Text(_) if !mime.starts_with(MARKER) => Some(self.clone()),
            Self::Png(_) if mime.eq_ignore_ascii_case(PNG_MIME) => Some(self.clone()),
            _ => None,
        }
    }

    fn mimes(&self) -> &'static [&'static str] {
        match self {
            Self::Text(_) => &OFFER_MIMES,
            Self::Png(_) => &[PNG_MIME],
        }
    }

    fn same_kind(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Text(_), Self::Text(_)) | (Self::Png(_), Self::Png(_))
        )
    }
}

/// 文本的编码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Enc {
    Utf8,
    /// X11 的 `STRING` 按 ICCCM 是 Latin-1。
    Latin1,
}

/// 从 offer 的 MIME 里挑一个读文本用的：先 UTF-8 的，`STRING` 兜底。MIME 参数的大小写不
/// 敏感（有应用发 `charset=UTF-8`），返回 offer 原样的写法（`receive` 要原名）。
fn pick_text_mime(mimes: &[String]) -> Option<(&str, Enc)> {
    const PREF: [(&str, Enc); 4] = [
        ("text/plain;charset=utf-8", Enc::Utf8),
        ("UTF8_STRING", Enc::Utf8),
        ("text/plain", Enc::Utf8),
        ("STRING", Enc::Latin1),
    ];
    PREF.iter().find_map(|(want, enc)| {
        mimes
            .iter()
            .find(|m| m.eq_ignore_ascii_case(want))
            .map(|m| (m.as_str(), *enc))
    })
}

fn decode(bytes: &[u8], enc: Enc) -> String {
    match enc {
        Enc::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        Enc::Latin1 => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

fn marker(token: u64, id: u64) -> String {
    format!("{MARKER}{token:x};id={id}")
}

/// offer 若是本进程某个 source 包成的，返回那个 source 的序号。别的进程（包括另一个 windui
/// 应用）的标记不算。
fn marker_id(mimes: &[String], token: u64) -> Option<u64> {
    let prefix = format!("{MARKER}{token:x};id=");
    mimes
        .iter()
        .find_map(|m| m.strip_prefix(&prefix)?.parse().ok())
}

/// 「剪贴板现在是不是我们的、是哪一次复制的」的记账。只管序号，协议对象由调用方按序号
/// 找、按返回值销毁。
#[derive(Default)]
struct Owner {
    next: u64,
    /// 尚未销毁的 source：（序号，合成器已确认成为选区，`sync` 已回，所用的输入 serial）。
    live: Vec<(u64, bool, bool, u32)>,
    /// 本地认定的当前选区：读剪贴板直接取它的文本。
    current: Option<u64>,
}

/// [`Owner::on_synced`] 的结果。
#[derive(Debug, Default, PartialEq, Eq)]
struct Synced {
    /// 判为被拒。
    rejected: bool,
    /// 可以销毁的 source。
    gone: Vec<u64>,
}

/// 当前选区是谁的。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sel {
    Empty,
    Ours(u64),
    Foreign,
}

/// 读剪贴板怎么读。
#[derive(Debug, PartialEq, Eq)]
enum ReadPlan {
    Local(u64),
    Pipe,
    Empty,
}

impl Owner {
    /// 发出一次 `set_selection`，返回新 source 的序号。
    fn set(&mut self, serial: u32) -> u64 {
        self.next += 1;
        self.live.push((self.next, false, false, serial));
        self.current = Some(self.next);
        self.next
    }

    fn synced(&self, id: u64) -> bool {
        self.live.iter().any(|&(i, _, s, _)| i == id && s)
    }

    /// 收到 `selection` 事件。返回可以销毁的 source（被更新的选区取代了的旧 source）。
    fn on_selection(&mut self, sel: Sel) -> Vec<u64> {
        match sel {
            Sel::Ours(k) => {
                if let Some(e) = self.live.iter_mut().find(|e| e.0 == k) {
                    // 此前判它被拒（合成器回发选区晚于 sync）的，确认后自然认回来：`current` 已空，
                    // `plan` 按选区归属读它的本地文本。
                    e.1 = true;
                }
                // 已 sync 过却从未被确认的都是被拒了（失焦时发出的：当时没法判定，现在选区仍是
                // k 才看出来）——被接受后又被取代的话，早该先收到 `cancelled`。比 k 旧的一并
                // 释放（已被 k 取代）；比 k 新、还在路上的不动，`current` 若是它，本地仍以它为准。
                let mut gone = self.release_rejected();
                gone.extend(self.release_older(k));
                gone
            }
            // 别人的（或清空了）：我们的那次复制若已被合成器处理过，就是被取代了；还在路上
            // 的不算（这条事件早于它产生）。已 sync 却从未被确认的都是被拒了（同上理），释放。
            Sel::Foreign | Sel::Empty => {
                if self.current.is_some_and(|c| self.synced(c)) {
                    self.current = None;
                }
                self.release_rejected()
            }
        }
    }

    /// 释放已 sync 却从未被确认成为选区的 source（被拒的）。
    fn release_rejected(&mut self) -> Vec<u64> {
        let gone: Vec<u64> = self
            .live
            .iter()
            .filter(|&&(_, confirmed, synced, _)| synced && !confirmed)
            .map(|e| e.0)
            .collect();
        for &id in &gone {
            self.forget(id);
        }
        gone
    }

    /// 释放序号比 `k` 小的 source（已被 k 取代）。
    fn release_older(&mut self, k: u64) -> Vec<u64> {
        let old: Vec<u64> = self.live.iter().map(|e| e.0).filter(|&i| i < k).collect();
        self.live.retain(|e| e.0 >= k);
        old
    }

    /// `set_selection` 之后的 `sync` 回来了。有键盘焦点却没见到自己的选区 = 判为被拒
    /// （[`Synced::rejected`]，调用方记诊断）。没焦点时合成器本就不给我们发选区事件，无从判断，
    /// 照旧以它为准。
    ///
    /// 无论哪种，已 sync 却未确认的 source 只留「每个 serial 里最旧的一个」加「整体最新的一个」，
    /// 其余当场释放（[`Synced::gone`]）。被拒、失焦时的复制都不带来选区事件，不这样做就会无上限
    /// 累积（后台应用定时复制的典型情形）；这样留的个数以用过的不同 serial 数为限。
    ///
    /// 留每组最旧的：同一 serial 的几次复制里，被合成器采用的只可能是最早的那些（weston 丢弃
    /// 同 serial 的后一次；wlroots 都采用，但后采用的取代前者、前者先收到 `cancelled`），所以
    /// 每组活着的里面至多最旧的一个是真实选区。不同 serial 之间没有这个顺序——旧 serial 被拒
    /// 之后，一次新输入带来的新 serial 照样可能被采用——所以按 serial 分组，而不是整体只留最旧。
    /// 真实选区也可能正是被异步回发的合成器误判的那个，留着才认得回来。留最新的：它是本地认定
    /// （失焦时）或等认回的最近一次。
    fn on_synced(&mut self, id: u64, focused: bool) -> Synced {
        let Some(e) = self.live.iter_mut().find(|e| e.0 == id) else {
            return Synced::default();
        };
        e.2 = true;
        if e.1 {
            return Synced::default();
        }
        let rejected = focused;
        // 只放弃本地认定、不销毁这个 source：万一合成器是异步回发选区（判错了），随后到来的
        // `Ours(id)` 还能把它认回来。
        if rejected && self.current == Some(id) {
            self.current = None;
        }
        let pending: Vec<(u64, u32)> = self
            .live
            .iter()
            .filter(|&&(_, confirmed, synced, _)| synced && !confirmed)
            .map(|e| (e.0, e.3))
            .collect();
        let newest = pending.iter().map(|p| p.0).max();
        let oldest_of_its_serial =
            |&(i, serial): &(u64, u32)| !pending.iter().any(|p| p.1 == serial && p.0 < i);
        let gone: Vec<u64> = pending
            .iter()
            .filter(|p| Some(p.0) != newest && !oldest_of_its_serial(p))
            .map(|p| p.0)
            .collect();
        for &i in &gone {
            self.forget(i);
        }
        Synced { rejected, gone }
    }

    /// source 被合成器 `cancelled`，或被我们销毁。
    fn forget(&mut self, id: u64) {
        self.live.retain(|e| e.0 != id);
        if self.current == Some(id) {
            self.current = None;
        }
    }

    fn plan(&self, sel: Sel) -> ReadPlan {
        if let Some(c) = self.current {
            return ReadPlan::Local(c);
        }
        match sel {
            Sel::Ours(k) if self.live.iter().any(|e| e.0 == k) => ReadPlan::Local(k),
            // 带着我们的标记、但那个 source 已经没了：是剪贴板管理器（CopyQ 之类会照抄全部
            // MIME）接手后重新提供的副本，应答方是它而不是我们，照常走管道。source 在合成器
            // 那边一旦被取代就先给我们发 `cancelled`、再发新选区，所以「还活着」足以判定
            // 应答方是自己。
            Sel::Ours(_) | Sel::Foreign => ReadPlan::Pipe,
            Sel::Empty => ReadPlan::Empty,
        }
    }
}

/// `wl_data_offer` 的 user data：`offer` 事件陆续报来的 MIME，拖放时合成器选定的动作。
#[derive(Default)]
pub(super) struct OfferInfo {
    mimes: Mutex<Vec<String>>,
    action: AtomicU32,
}

impl OfferInfo {
    fn mimes(&self) -> Vec<String> {
        self.mimes.lock().map(|m| m.clone()).unwrap_or_default()
    }
}

fn offer_mimes(offer: &wl_data_offer::WlDataOffer) -> Vec<String> {
    offer
        .data::<OfferInfo>()
        .map(OfferInfo::mimes)
        .unwrap_or_default()
}

/// `wl_data_source` 的 user data。文本可替换：同一次输入里连着复制两回时改写它，不再发第二次
/// `set_selection`（见 [`reuse_source`]）。
pub(super) struct SourceData {
    id: u64,
    data: Mutex<Payload>,
}

impl SourceData {
    fn payload(&self) -> Payload {
        match self.data.lock() {
            Ok(t) => t.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }
}

/// 这次复制能不能直接改写上一个 source 的文本：上一次复制用的是同一个输入 serial，它仍是本地
/// 认定的当前选区（没被取代、没判为被拒），且它的 `sync` 还没回来。
///
/// 最后一条是因为改写不产生选区事件：`sync` 回来后，监听选区变化的程序（剪贴板历史、合成器
/// 自带的剪贴板管理器）多半已经读走了旧文本，再改写它们看不见。同 serial 在一个回调里连写
/// 两次必然落在 `sync` 之前；隔了很久、中间又没有新输入（定时器复制）的，照常发新请求。
///
/// 同一 serial 连发两次 `set_selection`，weston 会把后一次当作「不比现有选区新」丢掉，与 X11 /
/// win32 的「后写者胜」不一致；改写文本则两边行为相同。返回要改写的 source 序号。
fn reuse_source(
    last_set: Option<(u64, u32)>,
    serial: u32,
    current: Option<u64>,
    synced: impl Fn(u64) -> bool,
) -> Option<u64> {
    let (id, used) = last_set?;
    (used == serial && current == Some(id) && !synced(id)).then_some(id)
}

/// `set_selection` 之后那个 `wl_display.sync` 的 user data：对应的 source 序号。
pub(super) struct SelectionSync(u64);

/// 一次进行中的拖入（`enter` 到 `drop` / `leave`）。
pub(super) struct DropTarget {
    offer: wl_data_offer::WlDataOffer,
    /// `enter` 的 serial：途中改口 `accept` 要带它。
    serial: u32,
    /// 目标窗口号。
    key: u32,
    /// 表面坐标（逻辑，带小数）。
    pos: (f64, f64),
    has_uris: bool,
    accepted: bool,
}

/// 已放下、正在读 uri-list 的拖入。读端挂进事件循环的 `poll`，读到 EOF 再交给窗口。
pub(super) struct PendingDrop {
    offer: wl_data_offer::WlDataOffer,
    key: u32,
    /// 落点（表面坐标，逻辑）。完成时按窗口那时的缩放换算。
    pos: (f64, f64),
    file: File,
    data: Vec<u8>,
    deadline: Instant,
}

impl PendingDrop {
    /// 放弃这次拖入（不 `finish`）。
    pub(super) fn cancel(self) {
        self.offer.destroy();
    }
}

// ── 剪贴板状态（进程级，任何线程可读写） ──────────────────────────────────────

struct Clip {
    conn: Connection,
    qh: QueueHandle<Wl>,
    manager: wl_data_device_manager::WlDataDeviceManager,
    device: wl_data_device::WlDataDevice,
    /// 本进程的标记值（见 [`MARKER`]）。
    token: u64,
    /// 最近一次输入事件（按键、按钮、键盘焦点进入）的 serial：`set_selection` 要带它。
    serial: u32,
    /// 本应用有没有键盘焦点（任一窗口）。
    focused: bool,
    owner: Owner,
    /// 尚未销毁的 source（序号见 user data）。
    sources: Vec<wl_data_source::WlDataSource>,
    /// 当前选区的 offer（别人的，或我们自己的 source 被包成的）及其归属。
    selection: Option<wl_data_offer::WlDataOffer>,
    sel: Sel,
    /// 还没写完的 `send` 应答。
    sends: Vec<Outgoing>,
    /// 最近一次 `set_selection`：（source 序号，所用的 serial）。
    last_set: Option<(u64, u32)>,
    /// 「写入被拒」已在 stderr 提示过。
    warned_rejected: bool,
}

impl Clip {
    fn source_payload(&self, id: u64) -> Option<Payload> {
        self.sources
            .iter()
            .filter_map(|s| s.data::<SourceData>())
            .find(|d| d.id == id)
            .map(SourceData::payload)
    }

    fn destroy_source(&mut self, id: u64) {
        self.sources.retain(|s| {
            let hit = s.data::<SourceData>().is_some_and(|d| d.id == id);
            if hit {
                s.destroy();
            }
            !hit
        });
    }
}

struct Outgoing {
    file: File,
    data: Payload,
    written: usize,
    /// 最近一次有进展的时刻。
    progress: Instant,
}

/// 剪贴板状态，进程级：任何线程都能读写剪贴板（协议对象与连接都可跨线程使用）。
/// 锁只在取值 / 改账时持有，读管道、等应答期间不占着。
static CLIP: Mutex<Option<Clip>> = Mutex::new(None);

/// 进程里有 Wayland 剪贴板在用。读写据此决定走这里还是回落 X11。
static ACTIVE: AtomicBool = AtomicBool::new(false);

fn clip() -> std::sync::MutexGuard<'static, Option<Clip>> {
    CLIP.lock().unwrap_or_else(|p| p.into_inner())
}

/// 事件循环启动时调用：有 `wl_data_device_manager` 与 seat 才建数据设备。没有的话不接管
/// 剪贴板（回落 X11 那一路：有 XWayland 时还能用，没有就是空），拖入不可用。
pub(super) fn init(
    conn: &Connection,
    qh: &QueueHandle<Wl>,
    manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    seat: Option<&wl_seat::WlSeat>,
) {
    let (Some(manager), Some(seat)) = (manager, seat) else {
        eprintln!(
            "[windui] 合成器没有 wl_data_device_manager 或 wl_seat，Wayland 剪贴板与文件拖入不可用"
        );
        return;
    };
    let device = manager.get_data_device(seat, qh, ());
    *clip() = Some(Clip {
        conn: conn.clone(),
        qh: qh.clone(),
        manager,
        device,
        token: process_token(),
        serial: 0,
        focused: false,
        owner: Owner::default(),
        sources: Vec::new(),
        selection: None,
        sel: Sel::Empty,
        sends: Vec::new(),
        last_set: None,
        warned_rejected: false,
    });
    ACTIVE.store(true, Ordering::Relaxed);
}

/// 事件循环退出时调用：放掉协议对象；之后的剪贴板读写回到「没在用」。
pub(super) fn shutdown() {
    ACTIVE.store(false, Ordering::Relaxed);
    *clip() = None;
}

/// 记下一次输入事件的 serial。
pub(super) fn note_serial(serial: u32) {
    with_local(|c| c.serial = serial);
}

/// 键盘焦点进出本应用。
pub(super) fn note_focus(focused: bool) {
    with_local(|c| c.focused = focused);
}

fn with_local(f: impl FnOnce(&mut Clip)) {
    if let Some(c) = clip().as_mut() {
        f(c);
    }
}

/// 外层 `None` = Wayland 剪贴板没在用，调用方走 X11。内层 `None` = 刚好在关闭（与
/// `shutdown` 竞争），当空处理。
fn with_clip<R>(f: impl FnOnce(&mut Clip) -> R) -> Option<Option<R>> {
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    Some(clip().as_mut().map(f))
}

/// 进程级的随机标记值：pid、启动时刻的纳秒数与标准库的随机哈希种子混在一起。
pub(super) fn process_token() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        h.write_u128(t.as_nanos());
    }
    h.finish()
}

/// Wayland 剪贴板是否在用（在用时读写都不走 X11）。
pub(in super::super) fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// 读剪贴板文本。`None` = Wayland 剪贴板没在用，调用方走 X11；在用时一律 `Some`。
pub(in super::super) fn get_text() -> Option<Option<String>> {
    enum Job {
        Done(Option<String>),
        Pipe(wl_data_offer::WlDataOffer, Connection),
    }
    // 锁只在取值时持有：读管道期间不占着。
    let job = with_clip(|c| match c.owner.plan(c.sel) {
        ReadPlan::Local(id) => Job::Done(match c.source_payload(id) {
            Some(Payload::Text(t)) => Some(t.to_string()),
            _ => None,
        }),
        ReadPlan::Empty => Job::Done(None),
        ReadPlan::Pipe => match &c.selection {
            Some(o) => Job::Pipe(o.clone(), c.conn.clone()),
            None => Job::Done(None),
        },
    })?;
    let Some(job) = job else {
        return Some(None);
    };
    Some(match job {
        Job::Done(t) => t,
        Job::Pipe(offer, conn) => {
            let mimes = offer_mimes(&offer);
            let Some((mime, enc)) = pick_text_mime(&mimes) else {
                log::debug!("剪贴板内容没有文本格式");
                return Some(None);
            };
            // 读到空当作没读到：其它线程拿着 offer 去读的同时界面线程可能刚因选区更替把它销毁，
            // `receive` 落在死对象上、管道立刻 EOF——那不是剪贴板真为空。
            receive(&conn, &offer, mime)
                .filter(|b| !b.is_empty())
                .map(|b| decode(&b, enc))
        }
    })
}

/// 读剪贴板图片（PNG）。`None` = Wayland 剪贴板没在用，调用方走 X11；在用时一律 `Some`。
pub(in super::super) fn get_image() -> Option<Option<crate::render::DecodedImage>> {
    enum Job {
        Done(Option<Arc<[u8]>>),
        Pipe(wl_data_offer::WlDataOffer, Connection),
    }
    let job = with_clip(|c| match c.owner.plan(c.sel) {
        ReadPlan::Local(id) => Job::Done(match c.source_payload(id) {
            Some(Payload::Png(b)) => Some(b),
            _ => None,
        }),
        ReadPlan::Empty => Job::Done(None),
        ReadPlan::Pipe => match &c.selection {
            Some(o) => Job::Pipe(o.clone(), c.conn.clone()),
            None => Job::Done(None),
        },
    })?;
    let Some(job) = job else {
        return Some(None);
    };
    let png: Option<Vec<u8>> = match job {
        Job::Done(b) => b.map(|b| b.to_vec()),
        Job::Pipe(offer, conn) => {
            let mimes = offer_mimes(&offer);
            match mimes.iter().find(|m| m.eq_ignore_ascii_case(PNG_MIME)) {
                Some(m) => receive(&conn, &offer, m),
                None => {
                    log::debug!("剪贴板内容没有 PNG 格式");
                    None
                }
            }
        }
    };
    Some(png.and_then(|b| crate::platform::clip_image::png_to_rgba(&b)))
}

/// 写剪贴板文本。返回 `false` = Wayland 剪贴板没在用，调用方走 X11。
pub(in super::super) fn set_text(text: &str) -> bool {
    set_payload(Payload::Text(Arc::from(text)))
}

/// 写剪贴板图片（编码成 PNG）。外层 `None` = Wayland 剪贴板没在用，调用方走 X11；内层为
/// 是否写成（编码失败为 `false`）。
pub(in super::super) fn set_image(img: &crate::render::DecodedImage) -> Option<bool> {
    if !active() {
        return None;
    }
    let Some(png) = crate::platform::clip_image::rgba_to_png(img) else {
        return Some(false);
    };
    Some(set_payload(Payload::Png(Arc::from(png))))
}

fn set_payload(payload: Payload) -> bool {
    with_clip(|c| {
        if let Some(id) = reuse_source(c.last_set, c.serial, c.owner.current, |i| c.owner.synced(i))
        {
            let data = c
                .sources
                .iter()
                .filter_map(|s| s.data::<SourceData>())
                .find(|d| d.id == id);
            // 只能改写同类内容：source 声明过的 MIME 改不了（文本换图片得发新请求）。同一 serial
            // 的第二次 `set_selection` 会被 weston 丢掉（见 `reuse_source`），那时本地认定在
            // `sync` 回来后判为被拒、读回到实际选区——同一回调里先复制文本再复制图片在 weston 上
            // 只有前一次生效。
            if let Some(d) = data {
                let mut cur = match d.data.lock() {
                    Ok(t) => t,
                    Err(p) => p.into_inner(),
                };
                if cur.same_kind(&payload) {
                    *cur = payload;
                    return;
                }
            }
        }
        let id = c.owner.set(c.serial);
        c.last_set = Some((id, c.serial));
        let mimes = payload.mimes();
        let source = c.manager.create_data_source(
            &c.qh,
            SourceData {
                id,
                data: Mutex::new(payload),
            },
        );
        for m in mimes {
            source.offer(m.to_string());
        }
        source.offer(marker(c.token, id));
        c.device.set_selection(Some(&source), c.serial);
        c.conn.display().sync(&c.qh, SelectionSync(id));
        // 旧 source 不在这里销毁：等合成器 `cancelled` 或新选区确认（期间别人对旧选区的读取
        // 照常应答）。
        c.sources.push(source);
        // 先送出，别的应用立刻就能读到（界面线程上调用时，事件循环稍后也会 flush）。
        let _ = c.conn.flush();
    })
    .is_some()
}

/// 向 offer 要 `mime` 格式的数据：管道写端交给对方（请求尚未 flush），返回已设非阻塞的读端。
fn start_receive(offer: &wl_data_offer::WlDataOffer, mime: &str) -> Option<File> {
    let (rd, wr) = match super::super::sys::pipe_cloexec() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("建管道失败：{e}");
            return None;
        }
    };
    offer.receive(mime.to_string(), wr.as_fd());
    // 协议层已复制了这个 fd；我们这份必须关掉，否则读端永远等不到 EOF。
    drop(wr);
    if let Err(e) = super::super::sys::set_nonblocking(&rd) {
        log::warn!("管道设为非阻塞失败：{e}");
        return None;
    }
    Some(rd)
}

/// 向 offer 要 `mime` 格式的数据，限时读完（剪贴板读取用：调用方要同步拿到结果）。
fn receive(conn: &Connection, offer: &wl_data_offer::WlDataOffer, mime: &str) -> Option<Vec<u8>> {
    let mut rd = start_receive(offer, mime)?;
    let deadline = Instant::now() + READ_TIMEOUT;
    if !flush_until(conn, deadline) {
        return None;
    }
    let r = read_until_eof(&mut rd, deadline);
    if r.is_none() {
        log::warn!("读取 {mime} 超时或出错（对方应用未应答）");
    }
    r
}

/// 把请求送出去；发送缓冲满时等连接可写再试，直到截止。
fn flush_until(conn: &Connection, deadline: Instant) -> bool {
    loop {
        match conn.flush() {
            Ok(()) => return true,
            Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    log::warn!("Wayland 发送缓冲一直满着，放弃本次读取");
                    return false;
                }
                let fd = conn.backend().poll_fd().as_raw_fd();
                super::super::sys::wait_io(&[], &[fd], Some(left));
            }
            Err(e) => {
                log::warn!("Wayland 连接写入失败：{e}");
                return false;
            }
        }
    }
}

/// 一轮非阻塞读的结果。
#[derive(Debug, PartialEq, Eq)]
enum ReadStep {
    /// 读到 EOF，数据齐了。
    Eof,
    /// 暂时没有更多数据。
    Pending,
    /// 出错或超过 [`READ_LIMIT`]。
    Failed,
}

/// 把 `rd` 里眼下能读的都读进 `out`。`rd` 须已设非阻塞。
fn read_available(rd: &mut File, out: &mut Vec<u8>) -> ReadStep {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match rd.read(&mut buf) {
            Ok(0) => return ReadStep::Eof,
            Ok(n) => {
                if out.len() + n > READ_LIMIT {
                    log::warn!("剪贴板 / 拖入数据超过 {} MB，已丢弃", READ_LIMIT >> 20);
                    return ReadStep::Failed;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return ReadStep::Pending,
            Err(_) => return ReadStep::Failed,
        }
    }
}

/// 读到 EOF；超时、出错或超过 [`READ_LIMIT`] 返回 `None`。`rd` 须已设非阻塞。
fn read_until_eof(rd: &mut File, deadline: Instant) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        match read_available(rd, &mut out) {
            ReadStep::Eof => return Some(out),
            ReadStep::Failed => return None,
            ReadStep::Pending => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                super::super::sys::wait_readable(&[rd.as_raw_fd()], Some(left));
            }
        }
    }
}

/// 应答一次 `send`（`data` 是那个 source 自己的内容——被取代、尚未 `cancelled` 的旧 source
/// 也照它当时的内容答）：先写一轮，写不完的挂起等 `poll`。
fn on_send(data: Payload, fd: OwnedFd) {
    let file = File::from(fd);
    if let Err(e) = super::super::sys::set_nonblocking(&file) {
        log::warn!("剪贴板应答 fd 设为非阻塞失败：{e}");
        return;
    }
    let mut out = Outgoing {
        file,
        data,
        written: 0,
        progress: Instant::now(),
    };
    if !out.pump() {
        with_local(|c| c.sends.push(out));
    }
}

impl Outgoing {
    /// 尽量多写。返回 `true` = 结束（写完或出错），可以关 fd 了。
    fn pump(&mut self) -> bool {
        let bytes = self.data.bytes();
        while self.written < bytes.len() {
            match self.file.write(&bytes[self.written..]) {
                Ok(0) => return true,
                Ok(n) => {
                    self.written += n;
                    self.progress = Instant::now();
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return false,
                // EPIPE：对方不读了、关了读端（Rust 运行时忽略 SIGPIPE，这里只是个错误）。
                Err(_) => return true,
            }
        }
        true
    }
}

/// 还有未写完的应答时，事件循环要等可写的 fd，以及最早的放弃时刻。
pub(super) fn pending_sends() -> (Vec<RawFd>, Option<Instant>) {
    let c = clip();
    let Some(c) = c.as_ref() else {
        return (Vec::new(), None);
    };
    let fds = c.sends.iter().map(|o| o.file.as_raw_fd()).collect();
    let deadline = c.sends.iter().map(|o| o.progress + SEND_STALL).min();
    (fds, deadline)
}

/// 事件循环每轮调用：接着写挂起的应答，写完或卡住太久的关掉。
pub(super) fn pump_sends() {
    with_local(|c| {
        c.sends.retain_mut(|o| {
            if o.pump() {
                return false;
            }
            if o.progress.elapsed() >= SEND_STALL {
                log::warn!(
                    "剪贴板读取方 {} 秒没有读取，放弃应答（已写 {}/{} 字节）",
                    SEND_STALL.as_secs(),
                    o.written,
                    o.data.bytes().len()
                );
                return false;
            }
            true
        });
    });
}

// ── 协议事件 ──────────────────────────────────────────────────────────────

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for Wl {
    fn event(
        _: &mut Self,
        _: &wl_data_device_manager::WlDataDeviceManager,
        _: wl_data_device_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferInfo> for Wl {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        info: &OfferInfo,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => {
                if let Ok(mut m) = info.mimes.lock() {
                    m.push(mime_type);
                }
            }
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(a),
            } => info.action.store(a.bits(), Ordering::Relaxed),
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, SourceData> for Wl {
    fn event(
        _: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        data: &SourceData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                // 不该回的格式：直接关掉 fd，对方读到空。
                if let Some(p) = data.payload().answer(&mime_type) {
                    on_send(p, fd);
                }
            }
            // 选区被别人（或我们自己的新 source）取代。
            wl_data_source::Event::Cancelled => {
                let mut ours = false;
                with_local(|c| {
                    c.owner.forget(data.id);
                    let before = c.sources.len();
                    c.sources.retain(|s| s != source);
                    ours = c.sources.len() != before;
                });
                // 已被我们提前销毁的（不在列表里）不再销毁第二次。
                if ours {
                    source.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, SelectionSync> for Wl {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        sync: &SelectionSync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            with_local(|c| {
                let r = c.owner.on_synced(sync.0, c.focused);
                for id in r.gone {
                    c.destroy_source(id);
                }
                if r.rejected {
                    // 首次走 stderr（没装 log 后端也看得见），之后只记日志，免得反复刷屏。
                    if !std::mem::replace(&mut c.warned_rejected, true) {
                        eprintln!(
                            "[windui] 合成器没有采用这次剪贴板写入（输入 serial 无效，或窗口没有焦点）"
                        );
                    } else {
                        log::warn!(
                            "合成器没有采用这次剪贴板写入（输入 serial 无效，或窗口没有焦点）"
                        );
                    }
                }
            });
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for Wl {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // 新 offer 的 MIME 随后经它自己的 `offer` 事件到达（见 OfferInfo）。
            wl_data_device::Event::DataOffer { .. } => {}
            wl_data_device::Event::Selection { id } => with_local(|c| {
                let sel = match &id {
                    None => Sel::Empty,
                    Some(o) => marker_id(&offer_mimes(o), c.token).map_or(Sel::Foreign, Sel::Ours),
                };
                if let Some(old) = std::mem::replace(&mut c.selection, id) {
                    if Some(&old) != c.selection.as_ref() {
                        old.destroy();
                    }
                }
                c.sel = sel;
                for gone in c.owner.on_selection(sel) {
                    c.destroy_source(gone);
                }
            }),
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => state.drag_enter(serial, &surface, (x, y), id),
            wl_data_device::Event::Motion { x, y, .. } => state.drag_motion((x, y)),
            wl_data_device::Event::Leave => {
                if let Some(d) = state.drag.take() {
                    d.offer.destroy();
                }
            }
            wl_data_device::Event::Drop => state.drag_drop(),
            _ => {}
        }
    }

    event_created_child!(Wl, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, OfferInfo::default()),
    ]);
}

// ── 拖入 ──────────────────────────────────────────────────────────────────

impl Wl {
    fn drag_enter(
        &mut self,
        serial: u32,
        surface: &wl_surface::WlSurface,
        pos: (f64, f64),
        offer: Option<wl_data_offer::WlDataOffer>,
    ) {
        if let Some(old) = self.drag.take() {
            old.offer.destroy();
        }
        // 没有 offer = 源端是同一客户端内部、不带数据的拖动（我们的拖出总带 source），不理。
        let Some(offer) = offer else { return };
        let Some(key) = self.idx_of_surface(surface).map(|i| self.windows[i].key) else {
            offer.destroy();
            return;
        };
        let mimes = offer_mimes(&offer);
        // 本进程正在进行的拖出：嵌套循环自己当接收方（见 `drag_out`），这里不收第二遍。
        let has_uris = mimes.iter().any(|m| m == URI_LIST) && !super::drag_out::is_own_drag(&mimes);
        let mut d = DropTarget {
            offer,
            serial,
            key,
            pos,
            has_uris,
            accepted: false,
        };
        let accept = self.drop_allowed(&d);
        set_accept(&mut d, accept, true);
        self.drag = Some(d);
    }

    fn drag_motion(&mut self, pos: (f64, f64)) {
        let Some(mut d) = self.drag.take() else {
            return;
        };
        d.pos = pos;
        // 拖动途中模态子窗开了 / 关了：改口，源端的光标随之变。
        let accept = self.drop_allowed(&d);
        set_accept(&mut d, accept, false);
        self.drag = Some(d);
    }

    fn drop_allowed(&self, d: &DropTarget) -> bool {
        // 落在客户端标题栏上的不收（系统标题栏同样不接拖放）。
        let on_bar = self
            .idx(d.key)
            .is_some_and(|i| d.pos.1 < f64::from(self.bar_logical(i)));
        d.has_uris && !on_bar && self.blocked_by_modal(d.key).is_none()
    }

    /// 放下：发出读取请求，读端交给事件循环（见 [`Wl::pump_drops`]），不在这里等。
    fn drag_drop(&mut self) {
        let Some(d) = self.drag.take() else { return };
        let file = if self.drop_allowed(&d) {
            start_receive(&d.offer, URI_LIST)
        } else {
            None
        };
        let Some(file) = file else {
            d.offer.destroy();
            return;
        };
        self.drops.push(PendingDrop {
            offer: d.offer,
            key: d.key,
            pos: d.pos,
            file,
            data: Vec::new(),
            deadline: Instant::now() + READ_TIMEOUT,
        });
    }

    /// 读端的 fd 与最早的放弃时刻，给事件循环的 `poll`。
    pub(super) fn pending_drops(&self) -> (Vec<RawFd>, Option<Instant>) {
        let fds = self.drops.iter().map(|d| d.file.as_raw_fd()).collect();
        (fds, self.drops.iter().map(|d| d.deadline).min())
    }

    /// 事件循环每轮调用：接着读正在进行的拖入，读完的交给窗口，超时的放弃。
    pub(super) fn pump_drops(&mut self) {
        if self.drops.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut done = Vec::new();
        let mut i = 0;
        while i < self.drops.len() {
            let d = &mut self.drops[i];
            match read_available(&mut d.file, &mut d.data) {
                ReadStep::Pending if now < d.deadline => i += 1,
                step => {
                    if step == ReadStep::Pending {
                        log::warn!(
                            "拖入的源端 {} 秒内没写完 uri-list，放弃",
                            READ_TIMEOUT.as_secs_f32()
                        );
                    }
                    done.push((self.drops.swap_remove(i), step == ReadStep::Eof));
                }
            }
        }
        for (d, ok) in done {
            self.finish_drop(d, ok);
        }
    }

    fn finish_drop(&mut self, d: PendingDrop, ok: bool) {
        let i = self.idx(d.key);
        let blocked = self.blocked_by_modal(d.key).is_some();
        let target = if deliverable(ok, i.is_some(), blocked) {
            i
        } else {
            None
        };
        let paths = match target {
            Some(_) => host::parse_uri_list(&d.data),
            None => Vec::new(),
        };
        // 读到了路径才算完成；合成器还要选定了动作，否则 `finish` 是协议错误（invalid_finish）。
        // 不 `finish` 直接销毁，源端收到 `cancelled`（与 XDND 回 Finished(accepted=0) 同义）。
        let action = d
            .offer
            .data::<OfferInfo>()
            .map_or(0, |i| i.action.load(Ordering::Relaxed));
        if !paths.is_empty() && d.offer.version() >= 3 && action != 0 {
            d.offer.finish();
        }
        d.offer.destroy();
        let (Some(i), false) = (target, paths.is_empty()) else {
            return;
        };
        let bar = self.bar_phys(i);
        let w = &mut self.windows[i];
        // 与 X11 同一口径：落点换成物理像素（宿主再按自己的缩放换回逻辑坐标去命中）；内容区坐标
        // 扣掉客户端标题栏。
        let pos = super::csd::drop_point(d.pos, w.scale.factor, bar);
        let r = {
            let _g = crate::platform::EventDispatchGuard::enter();
            w.handler.on_drop_files(pos, paths)
        };
        if r {
            w.needs_paint = true;
        }
        self.after_event(d.key);
    }
}

// ── 拖出放回本程序窗口（见 `drag_out`） ──────────────────────────────────────

impl Wl {
    /// 各窗口作为拖出落点的情况，拖动开始前交给 `drag_out`。
    pub(super) fn local_drop_targets(&self) -> Vec<super::drag_out::LocalTarget> {
        (0..self.windows.len())
            .map(|i| {
                let w = &self.windows[i];
                super::drag_out::LocalTarget {
                    surface: w.surface.clone(),
                    key: w.key,
                    bar: self.bar_logical(i),
                    blocked: self.blocked_by_modal(w.key).is_some(),
                }
            })
            .collect()
    }

    /// 交付拖出放回本程序窗口的文件，口径同拖入（`finish_drop`）。
    pub(super) fn deliver_local_drops(&mut self) {
        for d in super::drag_out::take_local_drops() {
            let Some(i) = self.idx(d.key) else { continue };
            if self.blocked_by_modal(d.key).is_some() {
                continue;
            }
            let bar = self.bar_phys(i);
            let w = &mut self.windows[i];
            let pos = super::csd::drop_point(d.pos, w.scale.factor, bar);
            let r = {
                let _g = crate::platform::EventDispatchGuard::enter();
                w.handler.on_drop_files(pos, d.paths)
            };
            if r {
                w.needs_paint = true;
            }
            self.after_event(d.key);
        }
    }
}

/// 读完的拖入交不交付：数据读齐了（EOF）、目标窗口还在、且读的期间没被模态子窗挡住（同 drop
/// 那一刻的判断）。不交付就不 `finish`，源端收到 `cancelled`。
fn deliverable(read_ok: bool, window_exists: bool, blocked_by_modal: bool) -> bool {
    read_ok && window_exists && !blocked_by_modal
}

/// 告诉源端接不接受（`force`：`enter` 时无论如何都要表态一次）。只接受复制：接受「移动」的话，
/// 文件管理器会在放下后删掉源文件。
fn set_accept(d: &mut DropTarget, accept: bool, force: bool) {
    if !force && accept == d.accepted {
        return;
    }
    d.accepted = accept;
    if accept {
        d.offer.accept(d.serial, Some(URI_LIST.to_string()));
        if d.offer.version() >= 3 {
            d.offer.set_actions(DndAction::Copy, DndAction::Copy);
        }
    } else {
        // 只有网址 / 纯文本、或被模态挡住：回「不接受」，源端据此显示禁止光标（同 XDND）。
        d.offer.accept(d.serial, None);
        if d.offer.version() >= 3 {
            d.offer.set_actions(DndAction::empty(), DndAction::empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_answers_only_its_own_formats() {
        let text = Payload::Text(Arc::from("hi"));
        let png = Payload::Png(Arc::from(&b"\x89PNG"[..]));
        // 文本对声明过的各种文本 MIME 都回 UTF-8，不回私有标记。
        assert_eq!(text.answer("UTF8_STRING").unwrap().bytes(), b"hi");
        assert_eq!(text.answer("text/plain").unwrap().bytes(), b"hi");
        assert!(text.answer(&marker(7, 1)).is_none());
        // PNG 只回 image/png（大小写不敏感），别的格式一律不回。
        assert_eq!(png.answer("image/PNG").unwrap().bytes(), b"\x89PNG");
        assert!(png.answer("text/plain").is_none());
        assert!(png.answer(&marker(7, 1)).is_none());
        assert_eq!(png.mimes(), &[PNG_MIME]);
        assert_eq!(text.mimes(), &OFFER_MIMES);
        // 同类才能就地改写上一个 source。
        assert!(text.same_kind(&Payload::Text(Arc::from("x"))));
        assert!(!text.same_kind(&png));
    }

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn text_mime_prefers_utf8_and_ignores_case() {
        let m = v(&["STRING", "text/plain", "TEXT/PLAIN;CHARSET=UTF-8"]);
        assert_eq!(
            pick_text_mime(&m),
            Some(("TEXT/PLAIN;CHARSET=UTF-8", Enc::Utf8)),
            "按 offer 原样的写法返回（receive 要原名）"
        );
        assert_eq!(
            pick_text_mime(&v(&["image/png", "STRING"])),
            Some(("STRING", Enc::Latin1))
        );
        assert_eq!(pick_text_mime(&v(&["image/png", "TEXT"])), None);
    }

    #[test]
    fn latin1_string_is_not_mangled_as_utf8() {
        assert_eq!(decode(b"caf\xe9", Enc::Latin1), "café");
        assert_eq!(decode("café".as_bytes(), Enc::Utf8), "café");
    }

    #[test]
    fn marker_identifies_only_this_process() {
        let m = v(&["text/plain", &marker(42, 7)]);
        assert_eq!(marker_id(&m, 42), Some(7));
        assert_eq!(
            marker_id(&m, 0x2),
            None,
            "别的 windui 进程（token 是本进程 token 的前缀）不算"
        );
        assert_eq!(marker_id(&v(&[&marker(0x2a0, 7)]), 0x2a), None);
        assert_ne!(
            process_token(),
            process_token(),
            "同一进程里每次取都不同，更别说跨进程"
        );
        assert_eq!(marker_id(&v(&["text/plain"]), 42), None);
    }

    #[test]
    fn copy_then_confirmed_reads_locally() {
        let mut o = Owner::default();
        let a = o.set(1);
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Local(a), "发出即以本地为准");
        assert!(o.on_selection(Sel::Ours(a)).is_empty());
        assert!(!o.on_synced(a, true).rejected);
        assert_eq!(o.plan(Sel::Ours(a)), ReadPlan::Local(a));
    }

    #[test]
    fn rejected_copy_falls_back_to_real_selection() {
        let mut o = Owner::default();
        let a = o.set(1);
        // 合成器不采用、也不发 cancelled：到 sync 回来都没见到自己的选区。
        assert!(o.on_synced(a, true).rejected, "有焦点却没确认 = 判为被拒");
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Pipe);
        assert_eq!(o.plan(Sel::Empty), ReadPlan::Empty);
        // source 留到下一次选区事件才释放。
        assert_eq!(o.on_selection(Sel::Foreign), vec![a]);
    }

    #[test]
    fn copy_misjudged_as_rejected_is_recovered_when_its_selection_arrives_late() {
        let mut o = Owner::default();
        let a = o.set(1);
        assert!(
            o.on_synced(a, true).rejected,
            "合成器异步回发选区：sync 先回来，先判为被拒"
        );
        assert!(o.on_selection(Sel::Ours(a)).is_empty(), "不释放");
        assert_eq!(
            o.plan(Sel::Ours(a)),
            ReadPlan::Local(a),
            "认回来，读本地，绝不对自家 offer 走管道"
        );
        // 认回来之后，被别人取代时照常清掉本地认定（cancelled 另行释放 source）。
        o.on_selection(Sel::Foreign);
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Pipe);
    }

    #[test]
    fn unfocused_copy_is_kept_since_no_selection_event_is_expected() {
        let mut o = Owner::default();
        let a = o.set(1);
        assert!(!o.on_synced(a, false).rejected);
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Local(a));
        // 回到焦点时合成器补发当前选区：是别人的，说明我们那次被取代或被拒。
        o.on_selection(Sel::Foreign);
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Pipe);
    }

    #[test]
    fn foreign_selection_older_than_our_request_does_not_evict_it() {
        let mut o = Owner::default();
        let a = o.set(1);
        // 这条别人的选区事件是合成器处理我们的请求之前发的。
        o.on_selection(Sel::Foreign);
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Local(a));
        o.on_selection(Sel::Ours(a));
        o.on_synced(a, true);
        // 之后真被别人取代。
        o.on_selection(Sel::Foreign);
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Pipe);
    }

    #[test]
    fn newer_copy_in_flight_wins_and_older_sources_are_released() {
        let mut o = Owner::default();
        let a = o.set(1);
        let b = o.set(1);
        assert!(o.on_selection(Sel::Ours(a)).is_empty());
        assert_eq!(
            o.plan(Sel::Ours(a)),
            ReadPlan::Local(b),
            "b 还在路上，以 b 为准"
        );
        assert_eq!(
            o.on_selection(Sel::Ours(b)),
            vec![a],
            "a 被 b 取代，可以销毁"
        );
        assert_eq!(o.plan(Sel::Ours(b)), ReadPlan::Local(b));
    }

    #[test]
    fn live_own_offer_is_read_locally_even_after_a_newer_copy_was_rejected() {
        let mut o = Owner::default();
        let a = o.set(1);
        o.on_selection(Sel::Ours(a));
        o.on_synced(a, true);
        let b = o.set(1);
        assert!(o.on_synced(b, true).rejected, "b 被拒");
        assert_eq!(
            o.plan(Sel::Ours(a)),
            ReadPlan::Local(a),
            "选区仍是自家的 a：绝不能对它走管道（应答要等事件循环，会自锁到超时）"
        );
    }

    #[test]
    fn marker_copied_by_a_clipboard_manager_is_read_through_the_pipe() {
        let mut o = Owner::default();
        let a = o.set(1);
        o.on_selection(Sel::Ours(a));
        o.on_synced(a, true);
        // 管理器接手：我们的 source 先被 cancelled，随后它照抄的 offer（带我们的标记）成为选区。
        o.forget(a);
        o.on_selection(Sel::Ours(a));
        assert_eq!(o.plan(Sel::Ours(a)), ReadPlan::Pipe);
    }

    #[test]
    fn copy_rejected_while_unfocused_is_evicted_when_our_old_selection_comes_back() {
        let mut o = Owner::default();
        let a = o.set(1);
        o.on_selection(Sel::Ours(a));
        o.on_synced(a, true);
        let b = o.set(1);
        assert!(!o.on_synced(b, false).rejected, "失焦时无从判定，先留着");
        // 重获焦点：合成器补发的选区仍是 a，b 显然没被采用。
        assert_eq!(o.on_selection(Sel::Ours(a)), vec![b]);
        assert_eq!(o.plan(Sel::Ours(a)), ReadPlan::Local(a));
    }

    #[test]
    fn copy_rejected_while_unfocused_is_released_when_a_foreign_selection_comes_back() {
        let mut o = Owner::default();
        let a = o.set(1);
        o.on_synced(a, false);
        assert_eq!(
            o.on_selection(Sel::Foreign),
            vec![a],
            "从未确认过 = 被拒，释放"
        );
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Pipe);
        // 被接受过、后来被别人取代的，由 `cancelled` 释放，这里不重复。
        let b = o.set(1);
        o.on_selection(Sel::Ours(b));
        o.on_synced(b, true);
        assert!(o.on_selection(Sel::Foreign).is_empty());
    }

    #[test]
    fn several_copies_rejected_while_unfocused_are_all_released_on_our_old_selection() {
        let mut o = Owner::default();
        let a = o.set(1);
        o.on_selection(Sel::Ours(a));
        o.on_synced(a, true);
        let b = o.set(1);
        o.on_synced(b, false);
        let c = o.set(1);
        o.on_synced(c, false);
        let d = o.set(1); // 还在路上
        let mut gone = o.on_selection(Sel::Ours(a));
        gone.sort();
        assert_eq!(gone, vec![b, c], "b 与 c 都被拒；在路上的 d 不动");
        assert_eq!(o.plan(Sel::Ours(a)), ReadPlan::Local(d));
    }

    #[test]
    fn several_copies_rejected_while_unfocused_are_all_released_on_a_foreign_selection() {
        let mut o = Owner::default();
        let a = o.set(1);
        o.on_synced(a, false);
        let b = o.set(1);
        o.on_synced(b, false);
        let mut gone = o.on_selection(Sel::Foreign);
        gone.sort();
        assert_eq!(gone, vec![a, b]);
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Pipe);
    }

    #[test]
    fn second_copy_with_the_same_serial_rewrites_the_current_source() {
        let unsynced = |_| false;
        assert_eq!(reuse_source(Some((3, 77)), 77, Some(3), unsynced), Some(3));
        assert_eq!(
            reuse_source(Some((3, 77)), 78, Some(3), unsynced),
            None,
            "新的输入：照常发"
        );
        assert_eq!(
            reuse_source(Some((3, 77)), 77, None, unsynced),
            None,
            "已被取代 / 判为被拒：不能改写一个不再是选区的 source"
        );
        assert_eq!(reuse_source(Some((3, 77)), 77, Some(4), unsynced), None);
        assert_eq!(reuse_source(None, 77, None, unsynced), None);
        assert_eq!(
            reuse_source(Some((3, 77)), 77, Some(3), |_| true),
            None,
            "sync 已回：监听者可能已读走旧文本，改写它们看不见，照常发新请求"
        );
    }

    #[test]
    fn repeated_rejections_keep_only_the_oldest_and_the_latest() {
        let mut o = Owner::default();
        let a = o.set(1);
        assert_eq!(
            o.on_synced(a, true),
            Synced {
                rejected: true,
                gone: vec![]
            }
        );
        let b = o.set(1);
        assert_eq!(
            o.on_synced(b, true).gone,
            vec![],
            "a（最旧）与 b（最新）都留"
        );
        let c = o.set(1);
        assert_eq!(o.on_synced(c, true).gone, vec![b], "中间的 b 释放");
        assert_eq!(o.live.len(), 2);
    }

    #[test]
    fn copies_while_unfocused_do_not_accumulate() {
        let mut o = Owner::default();
        let first = o.set(1);
        for _ in 0..100 {
            let id = o.set(1);
            o.on_synced(id, false);
        }
        o.on_synced(first, false);
        assert!(
            o.live.len() <= 2,
            "失焦连发 100 次后仍留 {} 个",
            o.live.len()
        );
        assert!(
            o.live.iter().any(|e| e.0 == first),
            "最旧的留着（它才可能是真实选区）"
        );
        assert_eq!(
            o.plan(Sel::Foreign),
            ReadPlan::Local(101),
            "失焦时以最新一次为准"
        );
    }

    #[test]
    fn an_accepted_copy_with_a_newer_serial_survives_between_rejections() {
        // weston、失焦：旧 serial s1 复制 a 被拒 → 一次指针点击带来新 serial s3，复制 b 被采用
        // （失焦收不到选区事件）→ 定时器仍用 s3 复制 c 被拒。候选 {a, b, c} 里 b 是真实选区，
        // 释放它就清空了全局剪贴板。
        let mut o = Owner::default();
        let a = o.set(1);
        o.on_synced(a, false);
        let b = o.set(3);
        o.on_synced(b, false);
        let c = o.set(3);
        let r = o.on_synced(c, false);
        assert!(!r.gone.contains(&b), "b 是 s3 组里最旧的，不能释放");
        assert!(
            r.gone.is_empty(),
            "a（s1 组最旧）、b（s3 组最旧）、c（最新）都留"
        );
        // 同组再来一次：组内中间的 c 才释放。
        let d = o.set(3);
        assert_eq!(o.on_synced(d, false).gone, vec![c]);
    }

    #[test]
    fn a_misjudged_copy_survives_a_later_real_rejection() {
        // 异步回发选区的合成器：a 实际被采用却先判为被拒；随后 b 真被拒。
        let mut o = Owner::default();
        let a = o.set(1);
        assert!(o.on_synced(a, true).rejected);
        let b = o.set(1);
        assert!(
            o.on_synced(b, true).gone.is_empty(),
            "不能连带释放 a（清空全局选区）"
        );
        // a 的选区事件迟到：认回来，b 这时才释放。
        assert_eq!(o.on_selection(Sel::Ours(a)), vec![b]);
        assert_eq!(o.plan(Sel::Ours(a)), ReadPlan::Local(a));
    }

    #[test]
    fn drop_is_delivered_only_when_read_window_and_no_modal() {
        assert!(deliverable(true, true, false));
        assert!(!deliverable(false, true, false), "超时 / 读失败");
        assert!(!deliverable(true, false, false), "读的期间窗口关了");
        assert!(!deliverable(true, true, true), "读的期间开了模态子窗");
    }

    fn pipe() -> (File, File) {
        let (rd, wr) = super::super::super::sys::pipe_cloexec().expect("pipe2");
        super::super::super::sys::set_nonblocking(&rd).expect("O_NONBLOCK");
        (rd, wr)
    }

    #[test]
    fn read_available_reports_pending_then_eof_over_a_real_pipe() {
        let (mut rd, mut wr) = pipe();
        let mut out = Vec::new();
        assert_eq!(
            read_available(&mut rd, &mut out),
            ReadStep::Pending,
            "还没写"
        );
        wr.write_all("file:///a%20b\r\n".as_bytes()).unwrap();
        assert_eq!(
            read_available(&mut rd, &mut out),
            ReadStep::Pending,
            "写了一部分、没关写端"
        );
        wr.write_all(b"file:///c\r\n").unwrap();
        drop(wr);
        assert_eq!(read_available(&mut rd, &mut out), ReadStep::Eof);
        assert_eq!(
            host::parse_uri_list(&out),
            vec![
                std::path::PathBuf::from("/a b"),
                std::path::PathBuf::from("/c")
            ]
        );
    }

    #[test]
    fn read_available_fails_past_the_limit() {
        let (mut rd, mut wr) = pipe();
        // 已读的加上管道里的超过上限即失败（不必真写 64MB：预填到上限边缘）。
        let mut out = vec![0u8; READ_LIMIT - 1];
        wr.write_all(b"xy").unwrap();
        assert_eq!(read_available(&mut rd, &mut out), ReadStep::Failed);
    }

    #[test]
    fn cancelled_clears_ownership() {
        let mut o = Owner::default();
        let a = o.set(1);
        o.on_selection(Sel::Ours(a));
        o.on_synced(a, true);
        o.forget(a);
        assert_eq!(o.plan(Sel::Foreign), ReadPlan::Pipe);
    }
}
