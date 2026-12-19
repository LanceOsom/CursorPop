//! Temporary overlay: hide nothing, mutate nothing â€” draw a scaled copy of
//! the cursor in a click-through layered window that exists only while the
//! pop animation runs.
//!
//! Lifecycle (zero idle allocation):
//!   `Animator::start()` -> snapshot cursor, create layered window + one DIB
//!   `Animator::step(now)` -> 60 fps frames (UpdateLayeredWindow):
//!       ease-out grow -> hold `hold_ms` -> ease-in-out shrink to 1.0x
//!   dropped when `step()` returns false -> DestroyWindow + DeleteObject/DeleteDC
//!
//! Safety: the real system cursor is never hidden or modified, and no
//! registry key or `SystemParametersInfoW` setting is touched. If this
//! process dies at any point, the user's cursor is exactly as Windows drew it.
//!
//! The rendering helpers (`render_vector_arrow`, `resize_area`,
//! `resize_bilinear`, `premultiply`, `scale_at`) are pure and unit-tested
//! without creating any window.

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{HWND, POINT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW,
    ReleaseDC, SelectObject, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, AC_SRC_ALPHA, AC_SRC_OVER,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorInfo, GetCursorPos, GetIconInfo,
    RegisterClassW, SetWindowPos, ShowWindow, UpdateLayeredWindow, CURSORINFO, CURSOR_SHOWING,
    HCURSOR, HWND_TOPMOST, ICONINFO, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE,
    ULW_ALPHA, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::dlog;

/// ~60 fps timer interval for the animation.
pub const FRAME_INTERVAL_MS: u32 = 16;
/// Ease-out grow duration.
pub const GROW_MS: f32 = 130.0;
/// Ease-in shrink duration.
pub const SHRINK_MS: f32 = 200.0;

// ---------------------------------------------------------------------------
// Cursor snapshot model
// ---------------------------------------------------------------------------

/// A cursor image ready to be scaled.
#[derive(Debug, Clone, PartialEq)]
pub enum CursorImage {
    /// Snapshot of a system cursor: premultiplied 32-bit BGRA, top-down.
    Bitmap {
        width: u32,
        height: u32,
        hotspot_x: i32,
        hotspot_y: i32,
        pixels: Vec<u32>,
    },
    /// Crisp vector arrow used only as the fallback when the cursor bitmap
    /// cannot be read, is empty (fully transparent), or has an unsupported
    /// format.
    VectorArrow {
        base_w: u32,
        base_h: u32,
        hotspot_x: i32,
        hotspot_y: i32,
    },
}

impl CursorImage {
    /// True when a bitmap snapshot has no visible pixels (every pixel fully
    /// transparent). Such a snapshot is treated as a failed capture so the
    /// caller can show the vector arrow instead of an invisible overlay.
    pub fn is_empty(&self) -> bool {
        match self {
            CursorImage::Bitmap { pixels, .. } => pixels.iter().all(|&p| p == 0),
            CursorImage::VectorArrow { .. } => false,
        }
    }

    /// Logical size of the cursor at 1.0x.
    pub fn base_size(&self) -> (u32, u32) {
        match self {
            CursorImage::Bitmap { width, height, .. } => (*width, *height),
            CursorImage::VectorArrow { base_w, base_h, .. } => (*base_w, *base_h),
        }
    }

    pub fn hotspot(&self) -> (i32, i32) {
        match self {
            CursorImage::Bitmap {
                hotspot_x,
                hotspot_y,
                ..
            } => (*hotspot_x, *hotspot_y),
            CursorImage::VectorArrow {
                hotspot_x,
                hotspot_y,
                ..
            } => (*hotspot_x, *hotspot_y),
        }
    }

    /// The clean fallback: a high-res white arrow with a dark outline.
    pub fn fallback_arrow() -> Self {
        CursorImage::vector_arrow(32, 32)
    }

    pub fn vector_arrow(base_w: u32, base_h: u32) -> Self {
        let base_w = base_w.max(1);
        let base_h = base_h.max(1);
        CursorImage::VectorArrow {
            base_w,
            base_h,
            hotspot_x: (base_w as f32 * ARROW_TIP.0 / ARROW_UNITS).round() as i32,
            hotspot_y: (base_h as f32 * ARROW_TIP.1 / ARROW_UNITS).round() as i32,
        }
    }
}

/// Snapshot the active system cursor. Never fails: falls back to the vector
/// arrow if anything about the cursor is unreadable or unsupported.
pub fn capture_cursor_image() -> CursorImage {
    unsafe { capture_cursor_image_inner() }
}

unsafe fn capture_cursor_image_inner() -> CursorImage {
    let mut ci: CURSORINFO = zeroed();
    ci.cbSize = size_of::<CURSORINFO>() as u32;
    if GetCursorInfo(&mut ci) == 0 {
        dlog!(
            "cursor: GetCursorInfo failed: {} -> fallback vector arrow 32x32",
            io::Error::last_os_error()
        );
        return CursorImage::fallback_arrow();
    }
    if ci.hCursor.is_null() || (ci.flags & CURSOR_SHOWING) == 0 {
        dlog!(
            "cursor: no visible cursor (hCursor=0x{:X} flags=0x{:X}) -> fallback vector arrow 32x32",
            ci.hCursor as usize,
            ci.flags
        );
        return CursorImage::fallback_arrow();
    }

    // Always try the real bitmap first, even when `hCursor` equals the
    // standard IDC_ARROW handle. With a custom Windows cursor scheme active,
    // LoadCursorW(NULL, IDC_ARROW) returns the scheme's arrow, so the old
    // handle-equality shortcut threw away the custom artwork and drew the
    // built-in vector arrow instead. GetIconInfo + GetDIBits reads whatever
    // cursor is actually active; the vector arrow is only a fallback.
    cursor_image_from_handle(ci.hCursor)
}

/// Resolve an active cursor handle into a `CursorImage`.
///
/// Order of preference:
/// 1. Real bitmap snapshot of `hcursor` (`GetIconInfo` + `GetDIBits`, 32-bit
///    premultiplied BGRA using the alpha channel or AND mask).
/// 2. Vector arrow sized to the cursor's reported dimensions, when the
///    bitmap is unreadable, unsupported (e.g. monochrome) or empty.
/// 3. Default 32x32 vector arrow.
unsafe fn cursor_image_from_handle(hcursor: HCURSOR) -> CursorImage {
    match snapshot_cursor(hcursor) {
        Some(img) if !img.is_empty() => {
            let (bw, bh) = img.base_size();
            let (hx, hy) = img.hotspot();
            dlog!(
                "cursor: active cursor hCursor=0x{:X} -> bitmap {bw}x{bh} hotspot=({hx},{hy})",
                hcursor as usize
            );
            img
        }
        Some(_) => {
            dlog!(
                "cursor: snapshot of hCursor=0x{:X} is empty (fully transparent) -> vector arrow fallback",
                hcursor as usize
            );
            fallback_for_cursor(hcursor)
        }
        None => {
            dlog!(
                "cursor: snapshot of hCursor=0x{:X} failed/unsupported -> vector arrow fallback",
                hcursor as usize
            );
            fallback_for_cursor(hcursor)
        }
    }
}

/// Vector-arrow fallback, sized from the cursor's reported bitmap dimensions
/// when available (DPI / accessibility cursor sizing) and 32x32 otherwise.
unsafe fn fallback_for_cursor(hcursor: HCURSOR) -> CursorImage {
    match icon_dims_and_cleanup(hcursor) {
        Some((w, h)) => {
            dlog!("cursor: fallback vector arrow sized to {w}x{h}");
            CursorImage::vector_arrow(w, h)
        }
        None => CursorImage::fallback_arrow(),
    }
}

/// Query a cursor's bitmap dimensions via `GetIconInfo`, freeing the icon
/// bitmaps Windows hands back.
unsafe fn icon_dims_and_cleanup(hcursor: HCURSOR) -> Option<(u32, u32)> {
    let mut ii: ICONINFO = zeroed();
    if GetIconInfo(hcursor, &mut ii) == 0 {
        return None;
    }
    let _guard = IconBitmaps {
        color: ii.hbmColor,
        mask: ii.hbmMask,
    };
    bitmap_dims(ii.hbmColor)
}

struct IconBitmaps {
    color: HBITMAP,
    mask: HBITMAP,
}

impl Drop for IconBitmaps {
    fn drop(&mut self) {
        unsafe {
            if !self.color.is_null() {
                DeleteObject(self.color);
            }
            if !self.mask.is_null() {
                DeleteObject(self.mask);
            }
        }
    }
}

unsafe fn bitmap_dims(hbm: HBITMAP) -> Option<(u32, u32)> {
    if hbm.is_null() {
        return None;
    }
    let mut bm: BITMAP = zeroed();
    if GetObjectW(
        hbm as HGDIOBJ,
        size_of::<BITMAP>() as i32,
        &mut bm as *mut BITMAP as *mut c_void,
    ) == 0
    {
        return None;
    }
    if bm.bmWidth <= 0 || bm.bmHeight <= 0 || bm.bmWidth > 512 || bm.bmHeight > 512 {
        return None;
    }
    Some((bm.bmWidth as u32, bm.bmHeight as u32))
}

/// Convert a cursor's `hbmColor` / `hbmMask` pair into premultiplied BGRA.
/// Returns `None` for monochrome cursors and any format we cannot read
/// safely; the caller then uses the vector arrow fallback.
unsafe fn snapshot_cursor(hcursor: HCURSOR) -> Option<CursorImage> {
    let mut ii: ICONINFO = zeroed();
    if GetIconInfo(hcursor, &mut ii) == 0 {
        dlog!(
            "cursor: GetIconInfo failed: {}",
            io::Error::last_os_error()
        );
        return None;
    }
    // GetIconInfo returns copies of the cursor bitmaps; free them on return.
    let _guard = IconBitmaps {
        color: ii.hbmColor,
        mask: ii.hbmMask,
    };
    snapshot_icon_info(&ii)
}

/// Extract a bitmap snapshot from `ICONINFO`-owned GDI bitmaps. The caller
/// retains ownership of the handles in `ii`; this only reads them. Shared by
/// [`snapshot_cursor`] and by tests that build color/mask DIB pairs directly
/// (including 24bpp and zero-alpha cursors whose transparency comes from the
/// AND mask).
unsafe fn snapshot_icon_info(ii: &ICONINFO) -> Option<CursorImage> {
    if ii.hbmColor.is_null() {
        // Monochrome cursor (no color bitmap): use the fallback.
        dlog!("cursor: monochrome cursor (hbmColor is null)");
        return None;
    }

    let mut bm: BITMAP = zeroed();
    if GetObjectW(
        ii.hbmColor as HGDIOBJ,
        size_of::<BITMAP>() as i32,
        &mut bm as *mut BITMAP as *mut c_void,
    ) == 0
    {
        dlog!(
            "cursor: GetObjectW(hbmColor) failed: {}",
            io::Error::last_os_error()
        );
        return None;
    }
    let (w, h, bpp) = (bm.bmWidth, bm.bmHeight, bm.bmBitsPixel);
    if w <= 0 || h <= 0 || w > 512 || h > 512 || (bpp != 32 && bpp != 24) {
        dlog!("cursor: unsupported cursor bitmap {w}x{h} bpp={bpp}");
        return None;
    }
    let (w, h) = (w as u32, h as u32);

    let hdc = GetDC(null_mut());
    if hdc.is_null() {
        dlog!(
            "cursor: GetDC(NULL) failed: {}",
            io::Error::last_os_error()
        );
        return None;
    }
    let result = extract_cursor_pixels(hdc, ii, w, h, bpp);
    ReleaseDC(null_mut(), hdc);
    result
}

/// True when the color bitmap carries a usable alpha channel. Windows treats
/// a 32bpp cursor as alpha-blended only when at least one alpha byte is
/// non-zero; an all-zero alpha byte means the 1bpp AND mask supplies
/// transparency (as it does for 24bpp cursors).
fn uses_alpha_channel(src_bpp: u16, raw: &[u32]) -> bool {
    src_bpp == 32 && raw.iter().any(|&p| (p >> 24) != 0)
}

/// Pure conversion of a cursor's color bitmap (+ optional AND mask) into a
/// premultiplied BGRA [`CursorImage::Bitmap`].
///
/// `raw` is top-down `0xAARRGGBB` pixels as produced by `GetDIBits` into a
/// 32bpp top-down DIB; `mask` is the 1bpp AND mask (`true` = transparent)
/// required when [`uses_alpha_channel`] is false. Returns `None` on size
/// mismatch or when mask-based transparency is needed but no mask is given.
fn build_cursor_bitmap(
    w: u32,
    h: u32,
    src_bpp: u16,
    hotspot_x: i32,
    hotspot_y: i32,
    raw: &[u32],
    mask: Option<&[bool]>,
) -> Option<CursorImage> {
    let count = (w as usize).checked_mul(h as usize)?;
    if w == 0 || h == 0 || count == 0 || raw.len() < count {
        return None;
    }
    let raw = &raw[..count];
    let pixels: Vec<u32> = if uses_alpha_channel(src_bpp, raw) {
        raw.iter().map(|&p| premultiply(p)).collect()
    } else {
        let mask = mask?;
        if mask.len() < count {
            return None;
        }
        raw.iter()
            .zip(mask.iter())
            .map(|(&p, &is_transparent)| {
                if is_transparent {
                    0
                } else {
                    0xFF00_0000 | (p & 0x00FF_FFFF)
                }
            })
            .collect()
    };
    Some(CursorImage::Bitmap {
        width: w,
        height: h,
        hotspot_x,
        hotspot_y,
        pixels,
    })
}

unsafe fn extract_cursor_pixels(
    hdc: HDC,
    ii: &ICONINFO,
    w: u32,
    h: u32,
    src_bpp: u16,
) -> Option<CursorImage> {
    let count = (w * h) as usize;
    let mut raw = vec![0u32; count];
    let mut bmi = dib_info(w, h, 32);
    let lines = GetDIBits(
        hdc,
        ii.hbmColor,
        0,
        h,
        raw.as_mut_ptr() as *mut c_void,
        &mut bmi,
        DIB_RGB_COLORS,
    );
    if lines != h as i32 {
        dlog!("cursor: GetDIBits(color) copied {lines} of {h} scanlines");
        return None;
    }

    // Windows rule: a 32bpp cursor with any non-zero alpha byte uses that
    // alpha channel; otherwise the AND mask supplies transparency.
    let has_alpha = uses_alpha_channel(src_bpp, &raw);
    let transparent = if has_alpha {
        None
    } else {
        Some(read_and_mask(hdc, ii.hbmMask, w, h)?)
    };

    let image = build_cursor_bitmap(
        w,
        h,
        src_bpp,
        ii.xHotspot as i32,
        ii.yHotspot as i32,
        &raw,
        transparent.as_deref(),
    );
    if image.is_some() {
        dlog!(
            "cursor: extracted {w}x{h} src_bpp={src_bpp} transparency={} hotspot=({},{})",
            if has_alpha { "alpha channel" } else { "AND mask" },
            ii.xHotspot,
            ii.yHotspot
        );
    }
    image
}

/// Read a 1bpp monochrome AND mask as one `true` (transparent) flag per pixel.
unsafe fn read_and_mask(hdc: HDC, hbm_mask: HBITMAP, w: u32, h: u32) -> Option<Vec<bool>> {
    if hbm_mask.is_null() {
        return None;
    }
    let mut bmi = dib_info(w, h, 1);
    let stride = (((w + 31) / 32) * 4) as usize;
    let mut buf = vec![0u8; stride * h as usize];
    let lines = GetDIBits(
        hdc,
        hbm_mask,
        0,
        h,
        buf.as_mut_ptr() as *mut c_void,
        &mut bmi,
        DIB_RGB_COLORS,
    );
    if lines != h as i32 {
        dlog!("cursor: GetDIBits(AND mask) copied {lines} of {h} scanlines");
        return None;
    }
    let mut out = Vec::with_capacity((w * h) as usize);
    for y in 0..h as usize {
        for x in 0..w as usize {
            let byte = buf[y * stride + x / 8];
            let bit = (byte >> (7 - (x % 8))) & 1;
            out.push(bit == 1);
        }
    }
    Some(out)
}

fn dib_info(w: u32, h: u32, bit_count: u16) -> BITMAPINFO {
    let mut bmi: BITMAPINFO = unsafe { zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: -(h as i32), // top-down
        biPlanes: 1,
        biBitCount: bit_count,
        biCompression: BI_RGB,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    bmi
}

/// 0xAARRGGBB (opaque-alpha form) -> premultiplied 0xAARRGGBB with channels
/// multiplied by alpha (stored as BGRA in little-endian memory).
#[inline]
pub fn premultiply(argb: u32) -> u32 {
    let a = argb >> 24;
    if a == 0 {
        return 0;
    }
    if a == 255 {
        return argb;
    }
    let r = (((argb >> 16) & 0xFF) * a + 127) / 255;
    let g = (((argb >> 8) & 0xFF) * a + 127) / 255;
    let b = ((argb & 0xFF) * a + 127) / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

// ---------------------------------------------------------------------------
// Pure image math: resizing premultiplied BGRA
// ---------------------------------------------------------------------------

#[inline]
fn channels(p: u32) -> [f32; 4] {
    [
        ((p >> 24) & 0xFF) as f32,
        ((p >> 16) & 0xFF) as f32,
        ((p >> 8) & 0xFF) as f32,
        (p & 0xFF) as f32,
    ]
}

#[inline]
fn pack(a: f32, r: f32, g: f32, b: f32) -> u32 {
    let c = |v: f32| v.round().clamp(0.0, 255.0) as u32;
    (c(a) << 24) | (c(r) << 16) | (c(g) << 8) | c(b)
}

/// Bilinear resample of premultiplied pixels (used to enlarge a system
/// cursor bitmap). Works on premultiplied data because interpolation of
/// premultiplied channels is the correct way to blend alpha.
fn resize_bilinear(src: &[u32], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u32> {
    let dst_len = (dw * dh) as usize;
    let mut out = vec![0u32; dst_len];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    if sw == dw && sh == dh && src.len() >= dst_len {
        out.copy_from_slice(&src[..dst_len]);
        return out;
    }

    let x_ratio = sw as f32 / dw as f32;
    let y_ratio = sh as f32 / dh as f32;
    let max_x = (sw - 1) as f32;
    let max_y = (sh - 1) as f32;

    for y in 0..dh {
        let fy = ((y as f32 + 0.5) * y_ratio - 0.5).clamp(0.0, max_y);
        let y0 = fy.floor() as u32;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        for x in 0..dw {
            let fx = ((x as f32 + 0.5) * x_ratio - 0.5).clamp(0.0, max_x);
            let x0 = fx.floor() as u32;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;

            let p00 = channels(src[(y0 * sw + x0) as usize]);
            let p10 = channels(src[(y0 * sw + x1) as usize]);
            let p01 = channels(src[(y1 * sw + x0) as usize]);
            let p11 = channels(src[(y1 * sw + x1) as usize]);

            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;

            let mut c = [0f32; 4];
            for k in 0..4 {
                c[k] = p00[k] * w00 + p10[k] * w10 + p01[k] * w01 + p11[k] * w11;
            }
            out[(y * dw + x) as usize] = pack(c[0], c[1], c[2], c[3]);
        }
    }
    out
}

/// Area-average (box) downscale of premultiplied pixels. Used to shrink the
/// pre-rendered high-resolution vector arrow so thin outlines stay crisp.
fn resize_area(src: &[u32], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u32> {
    let dst_len = (dw * dh) as usize;
    let mut out = vec![0u32; dst_len];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    if sw == dw && sh == dh && src.len() >= dst_len {
        out.copy_from_slice(&src[..dst_len]);
        return out;
    }

    let x_ratio = sw as f32 / dw as f32;
    let y_ratio = sh as f32 / dh as f32;

    for y in 0..dh {
        let sy0 = y as f32 * y_ratio;
        let sy1 = (y + 1) as f32 * y_ratio;
        let iy0 = sy0.floor() as u32;
        let iy1 = (sy1.ceil() as u32).min(sh);
        for x in 0..dw {
            let sx0 = x as f32 * x_ratio;
            let sx1 = (x + 1) as f32 * x_ratio;
            let ix0 = sx0.floor() as u32;
            let ix1 = (sx1.ceil() as u32).min(sw);

            let mut acc = [0f32; 4];
            let mut wsum = 0f32;
            for sy in iy0..iy1 {
                let wy = (sy1.min((sy + 1) as f32) - sy0.max(sy as f32)).max(0.0);
                if wy <= 0.0 {
                    continue;
                }
                for sx in ix0..ix1 {
                    let wx = (sx1.min((sx + 1) as f32) - sx0.max(sx as f32)).max(0.0);
                    if wx <= 0.0 {
                        continue;
                    }
                    let weight = wx * wy;
                    let c = channels(src[(sy * sw + sx) as usize]);
                    for k in 0..4 {
                        acc[k] += c[k] * weight;
                    }
                    wsum += weight;
                }
            }
            let inv = if wsum > 0.0 { 1.0 / wsum } else { 0.0 };
            out[(y * dw + x) as usize] = pack(acc[0] * inv, acc[1] * inv, acc[2] * inv, acc[3] * inv);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Vector arrow (crisp fallback / standard cursor)
// ---------------------------------------------------------------------------

/// Unit space the arrow polygon is authored in.
const ARROW_UNITS: f32 = 32.0;
/// The arrow's polygon vertices in unit space (classic pointer + tail).
const ARROW_POLY: [(f32, f32); 7] = [
    (1.0, 1.0),
    (1.0, 24.0),
    (6.2, 18.6),
    (10.0, 28.4),
    (13.9, 26.6),
    (10.1, 17.2),
    (17.6, 17.2),
];
/// Tip location in unit space (hotspot).
const ARROW_TIP: (f32, f32) = (1.0, 1.0);
/// Outline stroke width in unit space (straddles the polygon edge).
const OUTLINE_UNITS: f32 = 1.15;
const FILL_RGB: (f32, f32, f32) = (255.0, 255.0, 255.0);
const OUTLINE_RGB: (f32, f32, f32) = (18.0, 18.0, 22.0);

fn point_in_polygon(x: f32, y: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = poly.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn dist_sq_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 <= 0.0 {
        0.0
    } else {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    };
    let ex = px - (ax + t * dx);
    let ey = py - (ay + t * dy);
    ex * ex + ey * ey
}

/// Render the white arrow with dark outline at `width` x `height` pixels,
/// using 3x3 supersampling for clean anti-aliased edges. Returns
/// premultiplied BGRA; pixels outside the arrow are fully transparent.
pub fn render_vector_arrow(width: u32, height: u32) -> Vec<u32> {
    let (w, h) = (width.max(1), height.max(1));
    let mut out = vec![0u32; (w * h) as usize];

    const SS: u32 = 3;
    let inv_ss = 1.0 / SS as f32;
    let half_outline = OUTLINE_UNITS * 0.5;
    let half_sq = half_outline * half_outline;
    let total = (SS * SS) as f32;
    let unit_per_px_x = ARROW_UNITS / w as f32;
    let unit_per_px_y = ARROW_UNITS / h as f32;
    let n = ARROW_POLY.len();

    for py in 0..h {
        for px in 0..w {
            let mut acc = [0f32; 4];
            for oy in 0..SS {
                let uy = (py as f32 + (oy as f32 + 0.5) * inv_ss) * unit_per_px_y;
                for ox in 0..SS {
                    let ux = (px as f32 + (ox as f32 + 0.5) * inv_ss) * unit_per_px_x;
                    let inside = point_in_polygon(ux, uy, &ARROW_POLY);
                    let mut d2 = f32::MAX;
                    for i in 0..n {
                        let a = ARROW_POLY[i];
                        let b = ARROW_POLY[(i + 1) % n];
                        d2 = d2.min(dist_sq_to_segment(ux, uy, a.0, a.1, b.0, b.1));
                    }
                    let near_edge = d2 <= half_sq;
                    if inside || near_edge {
                        let (r, g, b) = if inside && !near_edge {
                            FILL_RGB
                        } else {
                            OUTLINE_RGB
                        };
                        acc[0] += 255.0;
                        acc[1] += r;
                        acc[2] += g;
                        acc[3] += b;
                    }
                }
            }
            // Premultiplied average over subsamples.
            out[(py * w + px) as usize] =
                pack(acc[0] / total, acc[1] / total, acc[2] / total, acc[3] / total);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Animation timing (pure)
// ---------------------------------------------------------------------------

fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Cubic ease-in-out: starts slow (ease-in), finishes slow so the cursor
/// lands on 1.0x softly instead of snapping in the last frame.
fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        let u = -2.0 * t + 2.0;
        1.0 - u * u * u / 2.0
    }
}

/// Scale factor at `elapsed_ms`: ease-out grow to `max_scale`, hold for
/// `hold_ms`, ease-in-out shrink back to 1.0. Returns `None` once finished.
pub fn scale_at(elapsed_ms: f32, max_scale: f32, hold_ms: f32) -> Option<f32> {
    if !(elapsed_ms >= 0.0) {
        return None;
    }
    let max_scale = max_scale.max(1.0);
    let hold_ms = hold_ms.max(0.0);
    if elapsed_ms < GROW_MS {
        Some(1.0 + (max_scale - 1.0) * ease_out_cubic(elapsed_ms / GROW_MS))
    } else if elapsed_ms < GROW_MS + hold_ms {
        Some(max_scale)
    } else if elapsed_ms < GROW_MS + hold_ms + SHRINK_MS {
        let t = (elapsed_ms - GROW_MS - hold_ms) / SHRINK_MS;
        Some(max_scale - (max_scale - 1.0) * ease_in_out_cubic(t))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Layered window + GDI resources
// ---------------------------------------------------------------------------

static OVERLAY_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Owns the layered window and its single DIB section. Everything is freed
/// in `Drop`, which runs as soon as the animation settles.
struct Overlay {
    hwnd: HWND,
    mem_dc: HDC,
    dib: HBITMAP,
    old_bmp: HGDIOBJ,
    bits: *mut u32,
    cap_w: u32,
    cap_h: u32,
    shown: bool,
}

impl Overlay {
    fn new(cap_w: u32, cap_h: u32) -> io::Result<Self> {
        let cap_w = cap_w.max(1);
        let cap_h = cap_h.max(1);
        unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_name = wide("CursorPopOverlay");
            if !OVERLAY_CLASS_REGISTERED.load(Ordering::Acquire) {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(DefWindowProcW),
                    hInstance: hinstance,
                    lpszClassName: class_name.as_ptr(),
                    ..zeroed()
                };
                if RegisterClassW(&wc) == 0 {
                    // ERROR_CLASS_ALREADY_EXISTS (1410) is harmless here.
                    dlog!(
                        "overlay: RegisterClassW: {}",
                        io::Error::last_os_error()
                    );
                }
                OVERLAY_CLASS_REGISTERED.store(true, Ordering::Release);
            }

            // Click-through, topmost, out of Alt-Tab/taskbar, never activated.
            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;
            let title = wide("CursorPopOverlay");
            let hwnd = CreateWindowExW(
                ex_style,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                cap_w as i32,
                cap_h as i32,
                null_mut(),
                null_mut(),
                hinstance,
                null(),
            );
            if hwnd.is_null() {
                let err = io::Error::last_os_error();
                dlog!(
                    "overlay: CreateWindowExW failed (ex_style=0x{ex_style:X}): {err}"
                );
                return Err(err);
            }

            let mem_dc = CreateCompatibleDC(null_mut());
            if mem_dc.is_null() {
                let err = io::Error::last_os_error();
                dlog!("overlay: CreateCompatibleDC failed: {err}");
                DestroyWindow(hwnd);
                return Err(err);
            }

            let bmi = dib_info(cap_w, cap_h, 32);
            let mut bits: *mut c_void = null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if dib.is_null() || bits.is_null() {
                let err = io::Error::last_os_error();
                dlog!("overlay: CreateDIBSection({cap_w}x{cap_h}) failed: {err}");
                DeleteDC(mem_dc);
                DestroyWindow(hwnd);
                return Err(err);
            }
            let old_bmp = SelectObject(mem_dc, dib);

            // Topmost + no activation. UpdateLayeredWindow positions it later.
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );

            dlog!(
                "overlay: created WS_EX_LAYERED|TRANSPARENT|TOPMOST|TOOLWINDOW|NOACTIVATE popup hwnd=0x{:X} cap={cap_w}x{cap_h}",
                hwnd as usize
            );
            Ok(Self {
                hwnd,
                mem_dc,
                dib,
                old_bmp,
                bits: bits as *mut u32,
                cap_w,
                cap_h,
                shown: false,
            })
        }
    }

    /// Upload a `w` x `h` premultiplied frame positioned at screen `(dst_x,
    /// dst_y)` (the window's top-left) and show it on the first call.
    /// Failures (and the `GetLastError` code) are logged under `--debug`.
    fn present(
        &mut self,
        pixels: &[u32],
        w: u32,
        h: u32,
        dst_x: i32,
        dst_y: i32,
    ) -> io::Result<()> {
        if w == 0 || h == 0 || w > self.cap_w || h > self.cap_h {
            dlog!(
                "overlay: frame {w}x{h} exceeds DIB {}x{}",
                self.cap_w,
                self.cap_h
            );
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frame larger than DIB",
            ));
        }
        if pixels.len() < (w * h) as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frame pixel buffer too small",
            ));
        }
        unsafe {
            // Row-by-row copy into the top-left `w` x `h` region of the DIB.
            for y in 0..h as usize {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr().add(y * w as usize),
                    self.bits.add(y * self.cap_w as usize),
                    w as usize,
                );
            }

            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                let err = io::Error::last_os_error();
                dlog!("overlay: GetDC(NULL) failed: {err}");
                return Err(err);
            }
            let pt_dst = POINT { x: dst_x, y: dst_y };
            let size = SIZE {
                cx: w as i32,
                cy: h as i32,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let ok = UpdateLayeredWindow(
                self.hwnd,
                screen_dc,
                &pt_dst,
                &size,
                self.mem_dc,
                &pt_src,
                0,
                &blend,
                ULW_ALPHA,
            );
            // Capture GetLastError before ReleaseDC can overwrite it.
            let failure = if ok == 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            ReleaseDC(null_mut(), screen_dc);

            if let Some(err) = failure {
                dlog!(
                    "overlay: UpdateLayeredWindow FAILED at ({dst_x},{dst_y}) {w}x{h}: {err} (GetLastError={})",
                    err.raw_os_error().unwrap_or(0)
                );
                return Err(err);
            }

            if !self.shown {
                // ShowWindow's return is the PREVIOUS visibility state: 0
                // here means "was hidden", which is the expected case.
                let was_visible = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.shown = true;
                dlog!(
                    "overlay: first frame shown via UpdateLayeredWindow at ({dst_x},{dst_y}) {w}x{h} (GetLastError=0); ShowWindow(SW_SHOWNOACTIVATE) was_visible={was_visible}"
                );
            } else {
                dlog!(
                    "overlay: UpdateLayeredWindow ok at ({dst_x},{dst_y}) {w}x{h} (GetLastError=0)"
                );
            }
            Ok(())
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            if !self.old_bmp.is_null() {
                SelectObject(self.mem_dc, self.old_bmp);
            }
            if !self.dib.is_null() {
                DeleteObject(self.dib);
            }
            if !self.mem_dc.is_null() {
                DeleteDC(self.mem_dc);
            }
            if !self.hwnd.is_null() {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Animator (public API used by main)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScaleMode {
    /// Native-resolution bitmap: bilinear upscale each frame.
    UpscaleNative,
    /// Pre-rendered vector arrow at max size: area-average downscale.
    DownscaleHiRes,
}

struct Source {
    /// Pixels at either native size or max (pre-rendered) size.
    pixels: Vec<u32>,
    px_w: u32,
    px_h: u32,
    base_w: u32,
    base_h: u32,
    hotspot_x: f32,
    hotspot_y: f32,
    mode: ScaleMode,
}

/// A running pop animation. Exists only between trigger and settle.
pub struct Animator {
    overlay: Overlay,
    source: Source,
    max_scale: f32,
    hold_ms: f32,
    start_ms: u64,
}

impl Animator {
    /// Snapshot the current cursor and spin up the overlay for one
    /// animation. Call [`Animator::step`] roughly every `FRAME_INTERVAL_MS`
    /// and drop the animator when `step` returns `false`.
    pub fn start(max_scale: f32, hold_ms: u32, now_ms: u64) -> io::Result<Self> {
        dlog!("overlay: Animator::start max_scale={max_scale} hold_ms={hold_ms} now_ms={now_ms}");
        let image = capture_cursor_image();
        Self::with_image(image, max_scale, hold_ms, now_ms)
    }

    /// Same as [`Animator::start`] but with an explicit image (testable
    /// without reading the live system cursor).
    pub fn with_image(
        image: CursorImage,
        max_scale: f32,
        hold_ms: u32,
        now_ms: u64,
    ) -> io::Result<Self> {
        let max_scale = if max_scale.is_finite() {
            max_scale.clamp(1.05, 8.0)
        } else {
            3.5
        };
        let hold_ms = (hold_ms.min(5000)) as f32;
        let (base_w, base_h) = image.base_size();
        let (hs_x, hs_y) = image.hotspot();
        let max_w = ((base_w as f32 * max_scale).ceil() as u32).max(1);
        let max_h = ((base_h as f32 * max_scale).ceil() as u32).max(1);

        let source = match image {
            CursorImage::Bitmap {
                width,
                height,
                pixels,
                ..
            } => Source {
                pixels,
                px_w: width,
                px_h: height,
                base_w,
                base_h,
                hotspot_x: hs_x as f32,
                hotspot_y: hs_y as f32,
                mode: ScaleMode::UpscaleNative,
            },
            CursorImage::VectorArrow { .. } => Source {
                // Render once at peak size; frames area-downscale from here.
                pixels: render_vector_arrow(max_w, max_h),
                px_w: max_w,
                px_h: max_h,
                base_w,
                base_h,
                hotspot_x: hs_x as f32,
                hotspot_y: hs_y as f32,
                mode: ScaleMode::DownscaleHiRes,
            },
        };

        let overlay = match Overlay::new(max_w, max_h) {
            Ok(o) => o,
            Err(e) => {
                dlog!("overlay: Overlay::new({max_w}x{max_h}) failed: {e}");
                return Err(e);
            }
        };
        dlog!(
            "overlay: animator ready base={base_w}x{base_h} max={max_w}x{max_h} hotspot=({hs_x},{hs_y}) scale={max_scale} hold_ms={hold_ms}"
        );
        Ok(Self {
            overlay,
            source,
            max_scale,
            hold_ms,
            start_ms: now_ms,
        })
    }

    /// Advance the animation to `now_ms`. Returns `false` when the cursor
    /// has fully shrunk back to 1.0x â€” the caller should then drop the
    /// animator (freeing the window and all GDI handles).
    pub fn step(&mut self, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.start_ms) as f32;
        let Some(scale) = scale_at(elapsed, self.max_scale, self.hold_ms) else {
            return false;
        };
        if let Err(e) = self.render(scale) {
            // Keep animating: a single dropped frame must not freeze the pop.
            dlog!("overlay: frame at {elapsed:.0} ms (scale {scale:.2}x) failed: {e}");
        }
        true
    }

    fn render(&mut self, scale: f32) -> io::Result<()> {
        let s = &self.source;
        let tw = ((s.base_w as f32 * scale).round() as u32)
            .max(1)
            .min(self.overlay.cap_w);
        let th = ((s.base_h as f32 * scale).round() as u32)
            .max(1)
            .min(self.overlay.cap_h);

        let pixels = match s.mode {
            ScaleMode::UpscaleNative => resize_bilinear(&s.pixels, s.px_w, s.px_h, tw, th),
            ScaleMode::DownscaleHiRes => resize_area(&s.pixels, s.px_w, s.px_h, tw, th),
        };

        // Keep the visual hotspot under the real cursor position.
        let hx = s.hotspot_x * (tw as f32 / s.base_w as f32);
        let hy = s.hotspot_y * (th as f32 / s.base_h as f32);

        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            if GetCursorPos(&mut pt) == 0 {
                let err = io::Error::last_os_error();
                dlog!("overlay: GetCursorPos failed: {err}");
                return Err(err);
            }
        }
        let dst_x = pt.x - hx.round() as i32;
        let dst_y = pt.y - hy.round() as i32;
        self.overlay.present(&pixels, tw, th, dst_x, dst_y)
    }
}

/// UTF-16, NUL-terminated.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(p: u32) -> u32 {
        p >> 24
    }
    fn red(p: u32) -> u32 {
        (p >> 16) & 0xFF
    }
    fn green(p: u32) -> u32 {
        (p >> 8) & 0xFF
    }
    fn blue(p: u32) -> u32 {
        p & 0xFF
    }

    // ---- custom cursor snapshot helpers (in-memory GDI only) ------------

    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, DIB_RGB_COLORS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateIconIndirect, DestroyIcon, LoadCursorW, HICON, IDC_ARROW,
    };

    /// A custom cursor created entirely in memory (no files, no registry, no
    /// `%APPDATA%`), destroyed on drop.
    struct TestCursor {
        handle: HCURSOR,
    }

    impl Drop for TestCursor {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    DestroyIcon(self.handle as HICON);
                }
            }
        }
    }

    /// Top-down 32bpp DIB section filled with `pixels`.
    unsafe fn make_color_dib(w: u32, h: u32, pixels: &[u32]) -> (HDC, HBITMAP) {
        assert_eq!(pixels.len(), (w * h) as usize);
        let dc = CreateCompatibleDC(null_mut());
        assert!(!dc.is_null());
        let bmi = dib_info(w, h, 32);
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        assert!(!bmp.is_null() && !bits.is_null());
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());
        (dc, bmp)
    }

    /// Top-down 1bpp DIB section holding an AND mask (`true` = transparent).
    unsafe fn make_mask_dib(w: u32, h: u32, mask: &[bool]) -> (HDC, HBITMAP) {
        assert_eq!(mask.len(), (w * h) as usize);
        let dc = CreateCompatibleDC(null_mut());
        assert!(!dc.is_null());
        let bmi = dib_info(w, h, 1);
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        assert!(!bmp.is_null() && !bits.is_null());
        let stride = (((w + 31) / 32) * 4) as usize;
        let buf = bits as *mut u8;
        for i in 0..stride * h as usize {
            *buf.add(i) = 0;
        }
        for y in 0..h as usize {
            for x in 0..w as usize {
                if mask[y * w as usize + x] {
                    *buf.add(y * stride + x / 8) |= 1 << (7 - (x % 8));
                }
            }
        }
        (dc, bmp)
    }

    /// Top-down 24bpp DIB section (no alpha channel) holding `argb` colors.
    unsafe fn make_color_dib_24(w: u32, h: u32, argb: &[u32]) -> (HDC, HBITMAP) {
        assert_eq!(argb.len(), (w * h) as usize);
        let dc = CreateCompatibleDC(null_mut());
        assert!(!dc.is_null());
        let bmi = dib_info(w, h, 24);
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        assert!(!bmp.is_null() && !bits.is_null());
        let stride = (((w * 3 + 3) / 4) * 4) as usize;
        let buf = bits as *mut u8;
        for i in 0..stride * h as usize {
            *buf.add(i) = 0;
        }
        for y in 0..h as usize {
            for x in 0..w as usize {
                let c = argb[y * w as usize + x];
                let o = y * stride + x * 3;
                *buf.add(o) = (c & 0xFF) as u8;
                *buf.add(o + 1) = ((c >> 8) & 0xFF) as u8;
                *buf.add(o + 2) = ((c >> 16) & 0xFF) as u8;
            }
        }
        (dc, bmp)
    }

    /// Build a custom color cursor through `CreateIconIndirect`.
    fn custom_cursor(
        w: u32,
        h: u32,
        hotspot: (u32, u32),
        argb: &[u32],
        transparent_mask: &[bool],
    ) -> TestCursor {
        unsafe {
            let (color_dc, color_bmp) = make_color_dib(w, h, argb);
            let (mask_dc, mask_bmp) = make_mask_dib(w, h, transparent_mask);
            let ii = ICONINFO {
                fIcon: 0, // cursor
                xHotspot: hotspot.0,
                yHotspot: hotspot.1,
                hbmMask: mask_bmp,
                hbmColor: color_bmp,
            };
            let hicon = CreateIconIndirect(&ii);
            let err = io::Error::last_os_error();
            // CreateIconIndirect copies the bitmaps; free our sources.
            DeleteObject(color_bmp);
            DeleteDC(color_dc);
            DeleteObject(mask_bmp);
            DeleteDC(mask_dc);
            assert!(!hicon.is_null(), "CreateIconIndirect failed: {err}");
            TestCursor {
                handle: hicon as HCURSOR,
            }
        }
    }

    // ---- custom cursor extraction / fallback -----------------------------

    #[test]
    fn custom_alpha_cursor_is_extracted_as_premultiplied_bitmap() {
        let (w, h) = (8u32, 8u32);
        let mut argb = vec![0u32; (w * h) as usize];
        argb[0] = 0xFFFF_0000; // opaque red
        argb[1] = 0x8010_2030; // semi-transparent custom color
        argb[8] = 0xFF00_FF00; // opaque green (row 1, col 0)
        // Mask is all zero (opaque); the alpha channel must win.
        let mask = vec![false; (w * h) as usize];
        let cur = custom_cursor(w, h, (2, 5), &argb, &mask);

        let img = unsafe { snapshot_cursor(cur.handle) }
            .expect("a custom themed arrow cursor must snapshot via GetIconInfo/GetDIBits");
        match &img {
            CursorImage::Bitmap {
                width,
                height,
                hotspot_x,
                hotspot_y,
                pixels,
            } => {
                assert_eq!((*width, *height), (w, h));
                assert_eq!((*hotspot_x, *hotspot_y), (2, 5));
                assert_eq!(pixels.len(), (w * h) as usize);
                assert_eq!(pixels[0], premultiply(0xFFFF_0000));
                assert_eq!(pixels[1], premultiply(0x8010_2030));
                assert_eq!(pixels[8], premultiply(0xFF00_FF00));
                assert_eq!(pixels[2], 0, "untouched pixels are transparent");
                assert!(pixels[1] >> 24 == 0x80);
                assert!(red(pixels[1]) <= alpha(pixels[1]));
            }
            other => panic!("expected bitmap snapshot, got {other:?}"),
        }
        assert!(!img.is_empty());

        // Full handle-resolution path must also return the bitmap, never the
        // built-in vector arrow (the regression reported with custom themes).
        let resolved = unsafe { cursor_image_from_handle(cur.handle) };
        assert!(
            matches!(resolved, CursorImage::Bitmap { .. }),
            "custom cursor must not be short-circuited to the vector arrow: {resolved:?}"
        );
        assert_eq!(resolved, img);
    }

    #[test]
    fn legacy_cursor_without_alpha_channel_uses_and_mask_transparency() {
        // 24bpp color bitmap (legacy .cur / many custom themes): there is no
        // alpha channel, so transparency comes from the 1bpp AND mask. This
        // exercises the real GetDIBits + read_and_mask path on handmade DIBs.
        let (w, h) = (8u32, 8u32);
        let mut argb = vec![0u32; (w * h) as usize];
        argb[0] = 0x00FF_0000; // red -> masked off (transparent)
        argb[1] = 0x0000_FF00; // green -> opaque via AND mask
        argb[2] = 0x0000_00FF; // blue -> opaque via AND mask
        argb[8] = 0x00FF_FFFF; // white -> masked off (transparent)
        let mut mask = vec![false; (w * h) as usize];
        mask[0] = true;
        mask[3] = true; // unused pixel masked off too
        mask[8] = true;

        unsafe {
            let (color_dc, color_bmp) = make_color_dib_24(w, h, &argb);
            let (mask_dc, mask_bmp) = make_mask_dib(w, h, &mask);
            let ii = ICONINFO {
                fIcon: 0,
                xHotspot: 1,
                yHotspot: 3,
                hbmMask: mask_bmp,
                hbmColor: color_bmp,
            };
            let img = snapshot_icon_info(&ii).expect("AND-mask cursor must snapshot");
            DeleteObject(color_bmp);
            DeleteDC(color_dc);
            DeleteObject(mask_bmp);
            DeleteDC(mask_dc);

            match &img {
                CursorImage::Bitmap {
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    pixels,
                } => {
                    assert_eq!((*width, *height), (w, h));
                    assert_eq!((*hotspot_x, *hotspot_y), (1, 3));
                    assert_eq!(pixels[0], 0, "AND-masked pixel must be transparent");
                    assert_eq!(pixels[1], 0xFF00_FF00, "green with opaque alpha");
                    assert_eq!(pixels[2], 0xFF00_00FF, "blue with opaque alpha");
                    assert_eq!(pixels[8], 0, "row-1 masked pixel must be transparent");
                    assert_eq!(pixels[3], 0);
                }
                other => panic!("expected bitmap snapshot, got {other:?}"),
            }
            assert!(!img.is_empty());
        }

        // 32bpp color bitmap whose alpha bytes are all zero: Windows treats it
        // as non-alpha and falls back to the AND mask too.
        let mut zero_alpha = argb.clone();
        for p in &mut zero_alpha {
            *p &= 0x00FF_FFFF;
        }
        unsafe {
            let (color_dc, color_bmp) = make_color_dib(w, h, &zero_alpha);
            let (mask_dc, mask_bmp) = make_mask_dib(w, h, &mask);
            let ii = ICONINFO {
                fIcon: 0,
                xHotspot: 4,
                yHotspot: 6,
                hbmMask: mask_bmp,
                hbmColor: color_bmp,
            };
            let img = snapshot_icon_info(&ii).expect("zero-alpha cursor must use AND mask");
            DeleteObject(color_bmp);
            DeleteDC(color_dc);
            DeleteObject(mask_bmp);
            DeleteDC(mask_dc);
            match &img {
                CursorImage::Bitmap {
                    hotspot_x,
                    hotspot_y,
                    pixels,
                    ..
                } => {
                    assert_eq!((*hotspot_x, *hotspot_y), (4, 6));
                    assert_eq!(pixels[0], 0);
                    assert_eq!(pixels[1], 0xFF00_FF00);
                    assert_eq!(pixels[2], 0xFF00_00FF);
                    assert_eq!(pixels[8], 0);
                }
                other => panic!("expected bitmap snapshot, got {other:?}"),
            }
        }
    }

    #[test]
    fn fully_transparent_cursor_falls_back_to_vector_arrow() {
        // A cursor whose extracted bitmap is empty (all alpha zero + all AND
        // mask bits transparent) must fall back instead of showing nothing.
        // CreateIconIndirect stores the inverse of the supplied 1bpp mask
        // (1 = transparent in the stored AND mask), so an all-zero supplied
        // mask produces an all-transparent cursor.
        let (w, h) = (8u32, 8u32);
        let argb = vec![0u32; (w * h) as usize];
        let mask = vec![false; (w * h) as usize];
        let cur = custom_cursor(w, h, (0, 0), &argb, &mask);

        let snapshot = unsafe { snapshot_cursor(cur.handle) }.expect("snapshot still succeeds");
        assert!(snapshot.is_empty(), "all-transparent pixels are an empty image");

        let resolved = unsafe { cursor_image_from_handle(cur.handle) };
        match resolved {
            CursorImage::VectorArrow {
                base_w,
                base_h,
                hotspot_x,
                hotspot_y,
            } => {
                assert_eq!((base_w, base_h), (w, h), "fallback matches cursor size");
                let expect = CursorImage::vector_arrow(w, h);
                assert_eq!((hotspot_x, hotspot_y), expect.hotspot());
            }
            other => panic!("empty cursor must fall back to VectorArrow, got {other:?}"),
        }
    }

    #[test]
    fn standard_arrow_handle_resolves_to_bitmap_not_vector_shortcut() {
        // Regression: a custom Windows cursor scheme can resolve
        // LoadCursorW(NULL, IDC_ARROW) to the themed artwork. The handle must
        // be snapshotted like any other cursor, not short-circuited on handle
        // equality with IDC_ARROW.
        unsafe {
            let arrow = LoadCursorW(null_mut(), IDC_ARROW);
            assert!(!arrow.is_null());
            let snapshot = snapshot_cursor(arrow)
                .expect("the active system arrow should be capturable via GetIconInfo/GetDIBits");
            assert!(!snapshot.is_empty());
            let resolved = cursor_image_from_handle(arrow);
            assert!(
                matches!(resolved, CursorImage::Bitmap { .. }),
                "IDC_ARROW handle must yield its bitmap snapshot, got {resolved:?}"
            );
            assert_eq!(resolved, snapshot);
        }
    }

    #[test]
    fn unreadable_cursor_falls_back_to_default_vector_arrow() {
        // Null/invalid handle: capture fails, fallback is the 32x32 vector.
        let resolved = unsafe { cursor_image_from_handle(null_mut()) };
        match resolved {
            CursorImage::VectorArrow {
                base_w,
                base_h,
                hotspot_x,
                hotspot_y,
            } => {
                assert_eq!((base_w, base_h), (32, 32));
                let expect = CursorImage::fallback_arrow();
                assert_eq!((hotspot_x, hotspot_y), expect.hotspot());
            }
            other => panic!("unreadable cursor must fall back to VectorArrow, got {other:?}"),
        }
    }

    #[test]
    fn build_cursor_bitmap_handles_alpha_24bit_and_mismatches() {
        // 32bpp with alpha: premultiplied, mask ignored.
        let raw = [0x80FF_FFFFu32, 0x0000_0000, 0xFFFF_0000, 0x7F00_00FF];
        let mask = [true, true, true, true];
        match build_cursor_bitmap(2, 2, 32, 4, 6, &raw, Some(&mask)).unwrap() {
            CursorImage::Bitmap {
                width,
                height,
                hotspot_x,
                hotspot_y,
                pixels,
            } => {
                assert_eq!((width, height), (2, 2));
                assert_eq!((hotspot_x, hotspot_y), (4, 6));
                let expected: Vec<u32> = raw.iter().map(|&p| premultiply(p)).collect();
                assert_eq!(pixels, expected);
                assert_eq!(pixels[0], premultiply(0x80FF_FFFF));
                assert_eq!(pixels[1], 0);
            }
            other => panic!("unexpected {other:?}"),
        }

        // 24bpp (no alpha channel possible): AND mask supplies transparency.
        let raw24 = [0x0011_2233u32, 0x0044_5566, 0x0077_8899, 0x00AA_BBCC];
        let mask24 = [true, false, false, true];
        match build_cursor_bitmap(2, 2, 24, 0, 0, &raw24, Some(&mask24)).unwrap() {
            CursorImage::Bitmap { pixels, .. } => {
                assert_eq!(pixels, vec![0, 0xFF44_5566, 0xFF77_8899, 0]);
            }
            other => panic!("unexpected {other:?}"),
        }

        // 32bpp with all-zero alpha also uses the AND mask.
        match build_cursor_bitmap(2, 2, 32, 0, 0, &raw24, Some(&mask24)).unwrap() {
            CursorImage::Bitmap { pixels, .. } => {
                assert_eq!(pixels, vec![0, 0xFF44_5566, 0xFF77_8899, 0]);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Mask-based transparency requires a mask of the right length.
        assert!(build_cursor_bitmap(2, 2, 24, 0, 0, &raw24, None).is_none());
        assert!(build_cursor_bitmap(2, 2, 24, 0, 0, &raw24, Some(&[true; 3])).is_none());
        // Buffer too small / zero dimensions / alpha cursor does not need mask.
        assert!(build_cursor_bitmap(2, 2, 32, 0, 0, &raw[..3], None).is_none());
        assert!(build_cursor_bitmap(0, 2, 32, 0, 0, &[], None).is_none());
        assert!(build_cursor_bitmap(2, 2, 32, 0, 0, &raw, None).is_some());
    }

    #[test]
    fn alpha_channel_detection_and_empty_image_predicate() {
        assert!(uses_alpha_channel(32, &[0x0000_0000, 0x0100_0000]));
        assert!(!uses_alpha_channel(32, &[0x0000_0000, 0x00FF_FFFF]));
        assert!(
            !uses_alpha_channel(24, &[0xFF00_0000]),
            "24bpp has no alpha channel"
        );

        let empty = build_cursor_bitmap(2, 1, 32, 0, 0, &[0, 0], Some(&[true, true])).unwrap();
        assert!(empty.is_empty());
        let non_empty = build_cursor_bitmap(2, 1, 32, 0, 0, &[0, 0xFF00_0000], None).unwrap();
        assert!(!non_empty.is_empty());
        assert!(
            !CursorImage::fallback_arrow().is_empty(),
            "vector arrow is always drawable"
        );
    }

    #[test]
    fn premultiply_handles_zero_opaque_and_partial_alpha() {
        assert_eq!(premultiply(0x0000_0000), 0);
        assert_eq!(premultiply(0x00FF_FFFF), 0, "alpha 0 must zero all channels");
        assert_eq!(premultiply(0xFFFF_FFFF), 0xFFFF_FFFF, "opaque passes through");
        // Alpha 128, RGB 255 -> premultiplied channel = round(255 * 128 / 255) = 128.
        let c = (255u32 * 128 + 127) / 255;
        assert_eq!(
            premultiply((128 << 24) | 0x00FF_FFFF),
            (128 << 24) | (c << 16) | (c << 8) | c
        );
        // Premultiplied channels must never exceed alpha.
        for a in [0u32, 1, 37, 128, 254, 255] {
            for c in [0u32, 10, 128, 255] {
                let p = premultiply((a << 24) | (c << 16) | (c << 8) | c);
                assert!(red(p) <= alpha(p) && green(p) <= alpha(p) && blue(p) <= alpha(p));
            }
        }
    }

    #[test]
    fn bilinear_identity_returns_input_unchanged() {
        let src = vec![0x1122_3344u32, 0x5566_7788, 0x99AA_BBCC, 0xDDEE_FF00];
        let out = resize_bilinear(&src, 2, 2, 2, 2);
        assert_eq!(out, src);
    }

    #[test]
    fn bilinear_upscale_keeps_solid_color_and_premultiplied_validity() {
        // 2x2 semi-transparent solid (premultiplied): a=128, rgb=100 each.
        let p = pack(128.0, 100.0, 100.0, 100.0);
        let src = vec![p; 4];
        let out = resize_bilinear(&src, 2, 2, 8, 8);
        assert_eq!(out.len(), 64);
        for &px in &out {
            assert_eq!(px, p, "solid color must survive bilinear upscale exactly");
        }
    }

    #[test]
    fn bilinear_upscale_does_not_bleed_color_from_transparent_pixels() {
        // Left column opaque red, right column fully transparent.
        let src = vec![0xFFFF_0000u32, 0x0000_0000, 0xFFFF_0000, 0x0000_0000];
        let out = resize_bilinear(&src, 2, 2, 6, 2);
        for (i, &px) in out.iter().enumerate() {
            let x = i % 6;
            // Red must never exceed alpha (premultiplied invariant).
            assert!(red(px) <= alpha(px), "x={x} px={px:#010x}");
            if x >= 4 {
                // Fully inside the transparent column.
                assert_eq!(px, 0, "transparent region must stay transparent at x={x}");
            }
        }
        // Near the opaque side the red should be strong and still valid.
        assert!(alpha(out[1]) > 150 && red(out[1]) > 150);
    }

    #[test]
    fn area_downscale_averages_premultiplied_pixels() {
        // 2x2: two opaque whites, two transparent -> 1x1 half-alpha white.
        let src = vec![0xFFFF_FFFFu32, 0xFFFF_FFFF, 0, 0];
        let out = resize_area(&src, 2, 2, 1, 1);
        assert_eq!(out.len(), 1);
        let p = out[0];
        assert_eq!(alpha(p), 128);
        assert_eq!(red(p), 128);
        assert_eq!(green(p), 128);
        assert_eq!(blue(p), 128);
    }

    #[test]
    fn area_downscale_of_solid_color_is_exact() {
        let p = pack(200.0, 50.0, 100.0, 150.0);
        let src = vec![p; 16 * 16];
        let out = resize_area(&src, 16, 16, 5, 5);
        assert_eq!(out.len(), 25);
        for &px in &out {
            // Allow +-1 rounding from float weights.
            assert!((alpha(px) as i32 - 200).abs() <= 1, "{px:#010x}");
            assert!((red(px) as i32 - 50).abs() <= 1, "{px:#010x}");
            assert!((green(px) as i32 - 100).abs() <= 1, "{px:#010x}");
            assert!((blue(px) as i32 - 150).abs() <= 1, "{px:#010x}");
        }
    }

    #[test]
    fn vector_arrow_is_never_a_black_box() {
        let (w, h) = (112u32, 112u32);
        let px = render_vector_arrow(w, h);
        assert_eq!(px.len(), (w * h) as usize);

        let at = |x: u32, y: u32| px[(y * w + x) as usize];

        // The arrow's tip lives in the top-left corner, so its anti-aliased
        // outline may bleed into pixel (0,0) at small sizes â€” but only
        // lightly. The other three corners must be fully transparent.
        assert!(alpha(at(0, 0)) < 128, "tip pixel too heavy: {}", alpha(at(0, 0)));
        assert_eq!(alpha(at(w - 1, 0)), 0);
        assert_eq!(alpha(at(0, h - 1)), 0);
        assert_eq!(alpha(at(w - 1, h - 1)), 0);

        let mut opaque_white = 0usize;
        let mut opaque_dark = 0usize;
        let mut transparent = 0usize;
        let mut semi = 0usize;
        for &p in &px {
            assert!(red(p) <= alpha(p) && green(p) <= alpha(p) && blue(p) <= alpha(p));
            match alpha(p) {
                0 => transparent += 1,
                255 => {
                    if red(p) > 230 && green(p) > 230 && blue(p) > 230 {
                        opaque_white += 1;
                    } else if red(p) < 60 && green(p) < 60 && blue(p) < 60 {
                        opaque_dark += 1;
                    }
                }
                _ => semi += 1,
            }
        }
        let total = (w * h) as usize;
        assert!(transparent > total / 2, "arrow must mostly be transparent background");
        assert!(opaque_white > total / 20, "arrow body must be white ({opaque_white})");
        assert!(opaque_dark > 50, "arrow must have a dark outline ({opaque_dark})");
        assert!(semi > 50, "edges must be anti-aliased ({semi})");
        assert!(
            opaque_dark < opaque_white,
            "outline must be thinner than the fill ({opaque_dark} vs {opaque_white})"
        );

        // Interior of the arrow body (unit ~ (4, 10)) is opaque white.
        // unit -> px: 4/32*112 = 14, 10/32*112 = 35.
        let body = at(14, 35);
        assert_eq!(alpha(body), 255);
        assert!(red(body) > 245 && green(body) > 245 && blue(body) > 245);

        // The tip sits near unit (1,1) -> px (3.5, 3.5), so it must be present.
        let tip = at(3, 3);
        assert!(alpha(tip) > 100, "arrow tip must be drawn at its hotspot");
    }

    #[test]
    fn vector_arrow_scales_without_losing_transparency() {
        // Small (32 px) and large (256 px) renders keep the same silhouette.
        for size in [32u32, 64, 112, 256] {
            let px = render_vector_arrow(size, size);
            let a = |x: u32, y: u32| alpha(px[(y * size + x) as usize]);
            // Top-left holds the tip; the rest of the canvas must be clear.
            assert!(a(0, 0) < 128, "size {size}: tip pixel {}", a(0, 0));
            assert_eq!(a(size - 1, 0), 0, "size {size}");
            assert_eq!(a(0, size - 1), 0, "size {size}");
            assert_eq!(a(size - 1, size - 1), 0, "size {size}");
            // Tip is opaque around unit (1,1).
            let tx = ((1.0 / 32.0) * size as f32).round() as u32;
            let ty = tx;
            assert!(a(tx, ty) > 100, "size {size}: tip alpha {}", a(tx, ty));
        }
    }

    #[test]
    fn area_downscale_of_pre_rendered_arrow_keeps_transparent_corners() {
        let hi = render_vector_arrow(112, 112);
        for size in [32u32, 48, 80, 112] {
            let small = resize_area(&hi, 112, 112, size, size);
            let a = |x: u32, y: u32| alpha(small[(y * size + x) as usize]);
            assert!(a(0, 0) < 128, "size {size}: tip pixel {}", a(0, 0));
            assert_eq!(a(size - 1, 0), 0, "size {size}");
            assert_eq!(a(0, size - 1), 0, "size {size}");
            assert_eq!(a(size - 1, size - 1), 0, "size {size}");
        }
    }

    #[test]
    fn scale_timeline_grows_holds_and_shrinks_monotonically() {
        let max = 3.5f32;
        let hold = 450.0f32;
        let total = GROW_MS + hold + SHRINK_MS;

        // Starts at 1.0x.
        let s0 = scale_at(0.0, max, hold).unwrap();
        assert!((s0 - 1.0).abs() < 1e-6);

        // Grow phase: ease-out, monotonic up to max_scale.
        let mut prev = s0;
        let mut t = 0.0;
        while t < GROW_MS {
            let s = scale_at(t, max, hold).unwrap();
            assert!(s >= prev - 1e-6, "grow must not go backwards at t={t}");
            prev = s;
            t += 5.0;
        }
        assert!((scale_at(GROW_MS, max, hold).unwrap() - max).abs() < 1e-5);

        // Ease-out: halfway through growth we are past the linear midpoint.
        let half = scale_at(GROW_MS / 2.0, max, hold).unwrap();
        assert!(half > 1.0 + (max - 1.0) * 0.5, "grow must ease out ({half})");

        // Hold: flat at max_scale.
        assert!((scale_at(GROW_MS + 1.0, max, hold).unwrap() - max).abs() < 1e-5);
        assert!((scale_at(GROW_MS + hold / 2.0, max, hold).unwrap() - max).abs() < 1e-5);
        assert!((scale_at(GROW_MS + hold - 0.001, max, hold).unwrap() - max).abs() < 1e-3);

        // Shrink: eases in (slow start), then settles softly onto 1.0x.
        let shrink_start = GROW_MS + hold;
        let quarter = scale_at(shrink_start + SHRINK_MS * 0.25, max, hold).unwrap();
        // Ease-in-out cubic at t=0.25 removes only 4 * 0.25^3 = 1/16 of the growth.
        let expected = max - (max - 1.0) * 4.0 * 0.25f32.powi(3);
        assert!((quarter - expected).abs() < 1e-4, "{quarter} vs {expected}");
        assert!(quarter > max - (max - 1.0) * 0.25, "shrink must ease in");

        let mut prev = max;
        let mut t = shrink_start + 1.0;
        while t < total {
            let s = scale_at(t, max, hold).unwrap();
            assert!(s <= prev + 1e-5, "shrink must not go backwards at t={t}");
            assert!(s >= 1.0 - 1e-5);
            prev = s;
            t += 5.0;
        }

        // Nearly settled just before the end; finished exactly at `total`.
        assert!(scale_at(total - 1.0, max, hold).unwrap() < 1.001);
        assert!(scale_at(total, max, hold).is_none());
        assert!(scale_at(total + 50.0, max, hold).is_none());
        assert!(scale_at(-1.0, max, hold).is_none());
    }

    #[test]
    fn scale_timeline_handles_zero_hold_and_max_scale_one() {
        // hold_ms = 0: grow flows straight into shrink without a plateau.
        let just_after_grow = scale_at(GROW_MS + 1.0, 3.5, 0.0).unwrap();
        assert!(just_after_grow < 3.5 && just_after_grow > 3.4);
        assert!(scale_at(GROW_MS + SHRINK_MS, 3.5, 0.0).is_none());

        // max_scale = 1.0: stays at 1.0 for the whole timeline then ends.
        for t in [0.0, GROW_MS / 2.0, GROW_MS + 10.0, GROW_MS + 450.0 + 100.0] {
            let s = scale_at(t, 1.0, 450.0).unwrap();
            assert!((s - 1.0).abs() < 1e-6);
        }
        assert!(scale_at(GROW_MS + 450.0 + SHRINK_MS, 1.0, 450.0).is_none());
    }

    #[test]
    fn cursor_image_reports_base_size_and_hotspot() {
        let arrow = CursorImage::fallback_arrow();
        assert_eq!(arrow.base_size(), (32, 32));
        assert_eq!(arrow.hotspot(), (1, 1));

        let big = CursorImage::vector_arrow(48, 48);
        assert_eq!(big.base_size(), (48, 48));
        // Hotspot scales with the base size: 1/32 of 48 = 1.5 -> 2.
        assert_eq!(big.hotspot(), (2, 2));

        let bmp = CursorImage::Bitmap {
            width: 4,
            height: 6,
            hotspot_x: 1,
            hotspot_y: 2,
            pixels: vec![0; 24],
        };
        assert_eq!(bmp.base_size(), (4, 6));
        assert_eq!(bmp.hotspot(), (1, 2));
    }
}

