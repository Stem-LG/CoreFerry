//! Pixel work: copying guest pixels into ARGB8888 (premultiplied) Wayland buffers, with
//! anti-aliased rounded corners so macOS's rounded windows don't show the guest desktop behind them.

use crate::rfb::{Framebuffer, Rect};

/// Coverage of a rounded corner: `cov[y * r + x]` for the top-left corner's r x r square, 0..=255.
pub struct CornerMask {
    r: usize,
    cov: Vec<u8>,
}

impl CornerMask {
    pub fn new(radius: u32) -> Self {
        let r = radius as usize;
        let rf = radius as f64;
        let mut cov = vec![255u8; r * r];
        const SS: usize = 4; // 4x4 supersampling
        for y in 0..r {
            for x in 0..r {
                let mut inside = 0;
                for sy in 0..SS {
                    for sx in 0..SS {
                        let px = x as f64 + (sx as f64 + 0.5) / SS as f64;
                        let py = y as f64 + (sy as f64 + 0.5) / SS as f64;
                        let (dx, dy) = (rf - px, rf - py);
                        if dx * dx + dy * dy <= rf * rf {
                            inside += 1;
                        }
                    }
                }
                cov[y * r + x] = (inside * 255 / (SS * SS)) as u8;
            }
        }
        CornerMask { r, cov }
    }
}

#[inline]
fn opaque(p: u32) -> u32 {
    p | 0xff00_0000
}

#[inline]
fn with_alpha(p: u32, a: u8) -> u32 {
    let a32 = a as u32;
    let scale = |c: u32| (c * a32 + 127) / 255;
    let (r, g, b) = ((p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
    (a32 << 24) | (scale(r) << 16) | (scale(g) << 8) | scale(b)
}

/// Copies guest rect `src` of `fb` into `dst` (row stride `dst_w`) at (`dx`, `dy`), opaque, then
/// rounds the corners named by `corners` (top-left, top-right, bottom-right, bottom-left).
/// Pixels of `src` outside the framebuffer become transparent.
pub fn blit(dst: &mut [u32], dst_w: usize, dx: usize, dy: usize, fb: &Framebuffer, src: Rect,
            mask: Option<&CornerMask>, corners: [bool; 4]) {
    let (fw, fh) = (fb.width as i32, fb.height as i32);
    for y in 0..src.h.max(0) as usize {
        let row = &mut dst[(dy + y) * dst_w + dx..][..src.w as usize];
        let gy = src.y + y as i32;
        if gy < 0 || gy >= fh {
            row.fill(0);
            continue;
        }
        let x0 = src.x.max(0);
        let x1 = (src.x + src.w).min(fw);
        row.fill(0);
        if x1 > x0 {
            let s = &fb.pixels[(gy * fw + x0) as usize..(gy * fw + x1) as usize];
            for (d, p) in row[(x0 - src.x) as usize..].iter_mut().zip(s) {
                *d = opaque(*p);
            }
        }
    }
    if let Some(m) = mask {
        round(dst, dst_w, dx, dy, src.w as usize, src.h as usize, m, corners);
    }
}

/// Copies `fb` whole into `dst` at (`dx`, `dy`) as it is: a captured window frame, whose alpha
/// (premultiplied) already gives the window its shape.
pub fn copy(dst: &mut [u32], dst_w: usize, dx: usize, dy: usize, fb: &Framebuffer) {
    let w = fb.width as usize;
    for (y, row) in fb.pixels.chunks_exact(w).enumerate() {
        dst[(dy + y) * dst_w + dx..][..w].copy_from_slice(row);
    }
}

/// Rounds the corners named by `corners` (top-left, top-right, bottom-right, bottom-left) of the
/// already-drawn `w` x `h` rect at (`x0`, `y0`) of `px` (row stride `stride`).
#[allow(clippy::too_many_arguments)]
pub fn round(px: &mut [u32], stride: usize, x0: usize, y0: usize, w: usize, h: usize,
             m: &CornerMask, corners: [bool; 4]) {
    let r = m.r.min(w / 2).min(h / 2);
    for cy in 0..r {
        for cx in 0..r {
            let a = m.cov[cy * m.r + cx];
            if a == 255 {
                continue;
            }
            let spots = [(cx, cy), (w - 1 - cx, cy), (w - 1 - cx, h - 1 - cy), (cx, h - 1 - cy)];
            for (i, (x, y)) in spots.into_iter().enumerate() {
                if corners[i] {
                    let d = &mut px[(y0 + y) * stride + x0 + x];
                    *d = with_alpha(*d, a);
                }
            }
        }
    }
}

/// Finds how far the frontmost app's menus reach in the guest's menu bar (`strip`, `w` x `h`):
/// the last column with menu text before a long empty gap. The status items on the right are
/// past that gap, so they're left out.
pub fn menu_extent(strip: &[u32], w: usize, h: usize) -> usize {
    let lum = |p: u32| (((p >> 16) & 0xff) + ((p >> 8) & 0xff) + (p & 0xff)) as i32 / 3;
    let (top, bottom) = (h / 4, h * 3 / 4);
    let mut last = 0;
    for x in 0..w.min(1800) {
        let bg = lum(strip[x]); // row 0: the bar's background in this column
        let has_text = (top..bottom).any(|y| (lum(strip[y * w + x]) - bg).abs() > 60);
        if has_text {
            if last != 0 && x - last > 160 {
                break;
            }
            last = x;
        }
    }
    last + 16
}
