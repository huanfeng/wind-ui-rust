//! 窗口图标：`xdg-toplevel-icon-v1`（KDE Plasma 6.1+ 等）。
//!
//! 有这个协议时把 `WindowConfig::icon` 光栅化成几档正方形 `wl_shm` 缓冲交给合成器，任务栏 /
//! Alt-Tab 显示的就是它，不必装 `.desktop`。没有时（GNOME / mutter、Deepin Treeland）合成器
//! 只认与 `app_id` 同名的 `.desktop` 里的 `Icon=`，见 `App::install_desktop_entry`。
//!
//! 尺寸：合成器用 `icon_size` 报了偏好就按它的，没报按 [`DEFAULT_SIZES`]；每档按窗口缩放向上取整
//! 的倍数画（`add_buffer` 的 scale 参数照填）。固定位图（`IconSource::Bitmap`）只交一张原图，
//! 缩放交给合成器——与 X11 的 `_NET_WM_ICON` 同一口径。
//!
//! 生命周期：协议允许 `set_icon` 之后就销毁图标对象，但缓冲须活到图标对象销毁为止；状态随下一次
//! 表面提交生效。我们在 `show` 的首次提交前 `set_icon`，等首个 configure（合成器已处理那次提交）
//! 再一并销毁图标与缓冲——之后进程里不再留图标像素。

use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::sync::Mutex;

use wayland_client::protocol::{wl_buffer, wl_shm};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::toplevel_icon::v1::client::{
    xdg_toplevel_icon_manager_v1::{self, XdgToplevelIconManagerV1},
    xdg_toplevel_icon_v1::XdgToplevelIconV1,
};

use super::super::sys;
use super::Wl;
use crate::icon::{IconSource, WindowIcon};

/// 合成器没报偏好时交的几档（逻辑像素）：任务栏 32/48、Alt-Tab 与概览 64。
const DEFAULT_SIZES: [u32; 3] = [32, 48, 64];

/// 管理器的 user data：合成器报的偏好尺寸。`icon_size` 先进 `pending`，`done` 时转正。
#[derive(Default)]
pub(super) struct IconSizes(Mutex<(Vec<u32>, Vec<u32>)>);

impl IconSizes {
    fn preferred(&self) -> Vec<u32> {
        self.0.lock().map(|g| g.1.clone()).unwrap_or_default()
    }
}

/// 已交给合成器、等首个 configure 后销毁的图标对象与它的缓冲。
pub(super) struct Pending {
    icon: XdgToplevelIconV1,
    bufs: Vec<wl_buffer::WlBuffer>,
    /// 缓冲的后备存储；文件描述符随它关闭（合成器自己的映射不受影响）。
    _file: std::fs::File,
}

impl Pending {
    pub(super) fn destroy(self) {
        // 先图标后缓冲：缓冲须活到图标对象销毁之后（协议的 `no_buffer` 错误）。
        self.icon.destroy();
        for b in self.bufs {
            b.destroy();
        }
    }
}

/// 要画的各档：`(物理边长, 缩放倍数)`，按边长去重。`sized == false`（固定位图）只交原图一张、
/// 倍数 1。偏好为空时用 [`DEFAULT_SIZES`]。
fn plan(sized: bool, bitmap_side: u32, preferred: &[u32], scale: u32) -> Vec<(u32, u32)> {
    if !sized {
        return vec![(bitmap_side.max(1), 1)];
    }
    let scale = scale.max(1);
    let base: &[u32] = if preferred.is_empty() {
        &DEFAULT_SIZES
    } else {
        preferred
    };
    let mut out: Vec<(u32, u32)> = base
        .iter()
        .filter(|&&s| s > 0)
        .map(|&s| (s.saturating_mul(scale), scale))
        .collect();
    out.sort_unstable();
    out.dedup_by_key(|p| p.0);
    out
}

/// 图标 → 正方形、预乘、BGRA 字节（`wl_shm` ARGB8888 的内存布局）。非正方形的居中补透明
/// （协议要求正方形，否则是 `invalid_buffer` 错误）。
fn square_bgra(icon: &WindowIcon) -> (u32, Vec<u8>) {
    let (w, h) = (icon.width(), icon.height());
    let side = w.max(h).max(1);
    let (ox, oy) = ((side - w) / 2, (side - h) / 2);
    let mut out = vec![0u8; (side * side * 4) as usize];
    for (i, px) in icon.rgba().as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i as u32 % w.max(1), i as u32 / w.max(1));
        let a = px[3] as u32;
        let pre = |c: u8| ((c as u32 * a + 127) / 255) as u8;
        let at = (((y + oy) * side + x + ox) * 4) as usize;
        out[at..at + 4].copy_from_slice(&[pre(px[2]), pre(px[1]), pre(px[0]), px[3]]);
    }
    (side, out)
}

/// 给 `top` 设图标；状态随下一次表面提交生效。返回的对象要在首个 configure 后 `destroy`。
pub(super) fn apply(
    mgr: &XdgToplevelIconManagerV1,
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<Wl>,
    top: &XdgToplevel,
    src: &IconSource,
    scale: f64,
) -> Option<Pending> {
    let preferred = mgr
        .data::<IconSizes>()
        .map(IconSizes::preferred)
        .unwrap_or_default();
    let bitmap_side = match src {
        IconSource::Bitmap(i) => i.width().max(i.height()),
        IconSource::Sized(_) => 0,
    };
    let n = (scale.ceil() as u32).max(1);
    let images: Vec<(u32, u32, Vec<u8>)> = plan(src.is_sized(), bitmap_side, &preferred, n)
        .into_iter()
        .map(|(px, s)| {
            let (side, data) = square_bgra(&src.at(px));
            (side, s, data)
        })
        .collect();
    let total: usize = images.iter().map(|i| i.2.len()).sum();
    if total == 0 || total > i32::MAX as usize {
        return None;
    }
    let file = sys::memfd(c"windui-icon", total as u64).ok()?;
    let mut offsets = Vec::with_capacity(images.len());
    let mut off = 0usize;
    for (_, _, data) in &images {
        file.write_all_at(data, off as u64).ok()?;
        offsets.push(off);
        off += data.len();
    }
    let pool = shm.create_pool(file.as_fd(), total as i32, qh, ());
    let icon = mgr.create_icon(qh, ());
    let mut bufs = Vec::with_capacity(images.len());
    for ((side, s, _), off) in images.iter().zip(offsets) {
        let side = *side as i32;
        let buf = pool.create_buffer(
            off as i32,
            side,
            side,
            side * 4,
            wl_shm::Format::Argb8888,
            qh,
            IconBuffer,
        );
        icon.add_buffer(&buf, *s as i32);
        bufs.push(buf);
    }
    pool.destroy();
    mgr.set_icon(top, Some(&icon));
    Some(Pending {
        icon,
        bufs,
        _file: file,
    })
}

/// 图标缓冲的 user data：与窗口内容缓冲（`(窗口, 槽位)`）分开分派，`release` 在这里没有意义。
pub(super) struct IconBuffer;

impl Dispatch<XdgToplevelIconManagerV1, IconSizes> for Wl {
    fn event(
        _: &mut Self,
        _: &XdgToplevelIconManagerV1,
        event: xdg_toplevel_icon_manager_v1::Event,
        sizes: &IconSizes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Ok(mut g) = sizes.0.lock() else { return };
        match event {
            xdg_toplevel_icon_manager_v1::Event::IconSize { size } if size > 0 => {
                g.0.push(size as u32)
            }
            xdg_toplevel_icon_manager_v1::Event::Done => g.1 = std::mem::take(&mut g.0),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(Wl: ignore XdgToplevelIconV1);
impl Dispatch<wl_buffer::WlBuffer, IconBuffer> for Wl {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &IconBuffer,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_uses_defaults_scaled_and_deduplicated() {
        assert_eq!(plan(true, 0, &[], 1), vec![(32, 1), (48, 1), (64, 1)]);
        assert_eq!(plan(true, 0, &[], 2), vec![(64, 2), (96, 2), (128, 2)]);
        // 合成器的偏好优先，乱序与重复都整理掉，0 丢弃。
        assert_eq!(plan(true, 0, &[64, 0, 16, 64], 1), vec![(16, 1), (64, 1)]);
    }

    #[test]
    fn fixed_bitmap_is_sent_once_at_its_own_size() {
        assert_eq!(plan(false, 40, &[16, 32], 2), vec![(40, 1)]);
    }

    #[test]
    fn non_square_icon_is_centered_premultiplied_bgra() {
        // 2×1：左像素半透明红，右像素不透明蓝。
        let icon = WindowIcon::from_rgba(2, 1, vec![255, 0, 0, 128, 0, 0, 255, 255]).unwrap();
        let (side, data) = square_bgra(&icon);
        assert_eq!(side, 2);
        // 第一行透明（居中时上方补的那一行是 (2-1)/2 = 0 行，所以内容在第 0 行）。
        assert_eq!(&data[0..4], &[0, 0, 128, 128]); // 预乘后的红，BGRA 次序
        assert_eq!(&data[4..8], &[255, 0, 0, 255]);
        assert_eq!(&data[8..16], &[0; 8]);
    }
}
