//! Temporary overlay: hide nothing, mutate nothing — draw a scaled copy of
//! the cursor in a click-through layered window that exists only while the
//! pop animation runs.
//!
//! Lifecycle (zero idle allocation):
//!   `Animator::start()` -> snapshot cursor, create layered window + one DIB
//!   frame tick (high-res `Instant` elapsed) -> critically damped grow to
//!       `max_scale`, hold `hold_ms`, critically damped settle back to 1.0x
//!   dropped when `step()` returns false -> DestroyWindow + DeleteObject/DeleteDC
//!
//! Pacing prefers `DwmFlush` (vsync/compositor frame) on the active overlay
//! and falls back cleanly to an `Instant` deadline loop when DWM composition
//! is unavailable. Mid-animation monitor/DPI changes trigger a fresh cursor
//! snapshot and overlay rebuild at the new size.
//!
//! Safety: the real system cursor is never hidden or modified, and no
//! registry key or `SystemParametersInfoW` setting is touched. If this
//! process dies at any point, the user's cursor is exactly as Windows drew it.
//!
//! The rendering helpers (`render_vector_arrow`, `resize_area`,
//! `resize_bilinear`, `premultiply`, `scale_at`, cursor-kind policy) are pure
//! and unit-tested without creating any window.

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, POINT, SIZE,
};
use windows_sys::Win32::Graphics::Dwm::{DwmFlush, DwmIsCompositionEnabled};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW,
    MonitorFromPoint, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HMONITOR,
    MONITOR_DEFAULTTONEAREST, RGBQUAD,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorInfo, GetCursorPos, GetIconInfo,
    LoadCursorW, RegisterClassW, SetWindowPos, ShowWindow, UpdateLayeredWindow, WindowFromPoint,
    CURSORINFO, CURSOR_SHOWING, CURSOR_SUPPRESSED, HCURSOR, HWND_TOPMOST, ICONINFO, IDC_APPSTARTING,
    IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW,
    IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_UPARROW, IDC_WAIT, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SW_SHOWNOACTIVATE, ULW_ALPHA, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::dlog;

/// Critically damped grow duration.
pub const GROW_MS: f32 = 150.0;
/// Critically damped settle (shrink) duration. Short enough that stopping a
/// shake snaps back to 1.0x promptly with no lingering tail, while the ζ = 1.0
/// ease still starts and lands with zero velocity (no snap, no overshoot).
pub const SHRINK_MS: f32 = 110.0;
/// Fallback pacing interval when DWM composition / `DwmFlush` is unavailable.
pub const FALLBACK_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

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

/// Identity of the cursor currently shown by Windows, used by
/// `arrow_only_pop` to suppress pops on link hands, text I-beams and every
/// other non-arrow cursor (wait, appstarting, resize, crosshair, custom app
/// cursors, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Arrow,
    Hand,
    IBeam,
    /// Any other visible non-arrow cursor (wait, appstarting, resize,
    /// crosshair, custom app cursor, ...).
    Other,
    /// No visible cursor (`GetCursorInfo` failed, hidden, or null handle).
    Unavailable,
}

impl CursorKind {
    pub fn is_arrow(self) -> bool {
        matches!(self, CursorKind::Arrow)
    }
}

/// Pure `arrow_only_pop` policy: when enabled, only a visible arrow cursor
/// may pop. Every non-arrow kind (hand, I-beam, wait, appstarting,
/// resize/crosshair, custom, hidden) is skipped.
pub fn should_pop_cursor(arrow_only_pop: bool, kind: CursorKind) -> bool {
    !arrow_only_pop || kind.is_arrow()
}

/// Pure handle classification against the current scheme's arrow, hand and
/// I-beam handles (`LoadCursorW(NULL, IDC_*)`). Everything else active is
/// treated as a non-arrow cursor.
pub fn classify_cursor_handle(
    hcursor: HCURSOR,
    arrow: HCURSOR,
    hand: HCURSOR,
    ibeam: HCURSOR,
) -> CursorKind {
    if hcursor.is_null() {
        return CursorKind::Unavailable;
    }
    if !arrow.is_null() && hcursor == arrow {
        CursorKind::Arrow
    } else if !hand.is_null() && hcursor == hand {
        CursorKind::Hand
    } else if !ibeam.is_null() && hcursor == ibeam {
        CursorKind::IBeam
    } else {
        CursorKind::Other
    }
}

/// Single-shot observation of the active system cursor from `GetCursorInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorObservation {
    pub kind: CursorKind,
    pub reason: &'static str,
    pub hcursor: usize,
    pub flags: u32,
    pub pos: (i32, i32),
    raw_hcursor: HCURSOR,
}

/// True when a `CURSORINFO` handle/flag pair represents a visible, unsuppressed cursor.
#[inline]
fn is_cursor_visible(hcursor: HCURSOR, flags: u32) -> bool {
    !hcursor.is_null() && (flags & CURSOR_SHOWING) != 0 && (flags & CURSOR_SUPPRESSED) == 0
}

/// Classify a non-arrow handle into a static diagnostic reason string (zero
/// heap allocation). Standard non-arrow `LoadCursorW` handles are only probed
/// when `kind == CursorKind::Other`.
unsafe fn classify_non_arrow_reason(hcursor: HCURSOR, kind: CursorKind) -> &'static str {
    match kind {
        CursorKind::Arrow => "arrow",
        CursorKind::Hand => "hand",
        CursorKind::IBeam => "ibeam",
        CursorKind::Unavailable => "hidden_or_null",
        CursorKind::Other => {
            if hcursor == LoadCursorW(null_mut(), IDC_WAIT) {
                "wait"
            } else if hcursor == LoadCursorW(null_mut(), IDC_APPSTARTING) {
                "appstarting"
            } else if hcursor == LoadCursorW(null_mut(), IDC_SIZEWE)
                || hcursor == LoadCursorW(null_mut(), IDC_SIZENS)
                || hcursor == LoadCursorW(null_mut(), IDC_SIZENWSE)
                || hcursor == LoadCursorW(null_mut(), IDC_SIZENESW)
                || hcursor == LoadCursorW(null_mut(), IDC_SIZEALL)
            {
                "resize"
            } else if hcursor == LoadCursorW(null_mut(), IDC_CROSS) {
                "crosshair"
            } else if hcursor == LoadCursorW(null_mut(), IDC_NO) {
                "no"
            } else if hcursor == LoadCursorW(null_mut(), IDC_UPARROW) {
                "uparrow"
            } else if hcursor == LoadCursorW(null_mut(), IDC_HELP) {
                "help"
            } else {
                "custom_or_other"
            }
        }
    }
}

/// Observe and classify the active system cursor in a single `GetCursorInfo`
/// call without mutating any cursor state.
pub fn observe_active_cursor() -> CursorObservation {
    unsafe {
        let mut ci: CURSORINFO = zeroed();
        ci.cbSize = size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 {
            return CursorObservation {
                kind: CursorKind::Unavailable,
                reason: "hidden_or_null",
                hcursor: 0,
                flags: 0,
                pos: (0, 0),
                raw_hcursor: null_mut(),
            };
        }
        if !is_cursor_visible(ci.hCursor, ci.flags) {
            return CursorObservation {
                kind: CursorKind::Unavailable,
                reason: "hidden_or_null",
                hcursor: ci.hCursor as usize,
                flags: ci.flags,
                pos: (ci.ptScreenPos.x, ci.ptScreenPos.y),
                raw_hcursor: null_mut(),
            };
        }
        let arrow = LoadCursorW(null_mut(), IDC_ARROW);
        let hand = LoadCursorW(null_mut(), IDC_HAND);
        let ibeam = LoadCursorW(null_mut(), IDC_IBEAM);
        let kind = classify_cursor_handle(ci.hCursor, arrow, hand, ibeam);
        let reason = classify_non_arrow_reason(ci.hCursor, kind);
        CursorObservation {
            kind,
            reason,
            hcursor: ci.hCursor as usize,
            flags: ci.flags,
            pos: (ci.ptScreenPos.x, ci.ptScreenPos.y),
            raw_hcursor: ci.hCursor,
        }
    }
}

/// Emit a single-line `--debug` log entry for a rejected cursor handle with
/// zero heap allocation.
pub fn log_rejected_cursor(stage: &str, obs: &CursorObservation) {
    dlog!(
        "cursor: rejected at {stage} class={:?} reason={} hCursor=0x{:X} flags=0x{:X}",
        obs.kind,
        obs.reason,
        obs.hcursor,
        obs.flags
    );
}

/// Resolve an active cursor handle into a `CursorImage` using a single
/// `GetIconInfo` call (RAII-guarded).
///
/// Order of preference:
/// 1. Real bitmap snapshot of `hcursor` (`GetIconInfo` + `GetDIBits`, 32-bit
///    premultiplied BGRA using the alpha channel or AND mask).
/// 2. Vector arrow sized to the cursor's reported dimensions, when the
///    bitmap is unreadable, unsupported (e.g. monochrome) or empty.
/// 3. Default 32x32 vector arrow.
unsafe fn cursor_image_from_handle(hcursor: HCURSOR) -> CursorImage {
    if hcursor.is_null() {
        dlog!("cursor: null hCursor -> fallback vector arrow 32x32");
        return CursorImage::fallback_arrow();
    }
    let mut ii: ICONINFO = zeroed();
    if GetIconInfo(hcursor, &mut ii) == 0 {
        dlog!(
            "cursor: GetIconInfo(0x{:X}) failed: {} -> fallback vector arrow 32x32",
            hcursor as usize,
            io::Error::last_os_error()
        );
        return CursorImage::fallback_arrow();
    }
    let _guard = IconBitmaps {
        color: ii.hbmColor,
        mask: ii.hbmMask,
    };
    match snapshot_icon_info(&ii) {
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
            fallback_from_icon_info(&ii)
        }
        None => {
            dlog!(
                "cursor: snapshot of hCursor=0x{:X} failed/unsupported -> vector arrow fallback",
                hcursor as usize
            );
            fallback_from_icon_info(&ii)
        }
    }
}

/// Vector-arrow fallback sized from an already-queried `ICONINFO` (handles
/// monochrome double-height `hbmMask` when `hbmColor` is null).
unsafe fn fallback_from_icon_info(ii: &ICONINFO) -> CursorImage {
    let dims = bitmap_dims(ii.hbmColor).or_else(|| {
        bitmap_dims(ii.hbmMask).map(|(w, h)| (w, (h / 2).max(1)))
    });
    match dims {
        Some((w, h)) => {
            dlog!("cursor: fallback vector arrow sized to {w}x{h}");
            CursorImage::vector_arrow(w, h)
        }
        None => CursorImage::fallback_arrow(),
    }
}

struct ScreenDc(HDC);

impl ScreenDc {
    unsafe fn acquire() -> io::Result<Self> {
        let hdc = GetDC(null_mut());
        if hdc.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(hdc))
        }
    }
}

impl Drop for ScreenDc {
    fn drop(&mut self) {
        unsafe {
            ReleaseDC(null_mut(), self.0);
        }
    }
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
#[cfg(test)]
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

    let hdc = match ScreenDc::acquire() {
        Ok(dc) => dc,
        Err(err) => {
            dlog!("cursor: GetDC(NULL) failed: {err}");
            return None;
        }
    };
    extract_cursor_pixels(hdc.0, ii, w, h, bpp)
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

/// `BITMAPINFO` with space for the 2-entry palette Windows writes when
/// calling `GetDIBits` on a 1bpp monochrome bitmap (prevents stack overflow).
#[repr(C)]
struct BitmapInfo1bpp {
    header: BITMAPINFOHEADER,
    colors: [RGBQUAD; 2],
}

fn dib_info_1bpp(w: u32, h: u32) -> BitmapInfo1bpp {
    BitmapInfo1bpp {
        header: dib_info(w, h, 1).bmiHeader,
        colors: unsafe { zeroed() },
    }
}

/// Read a 1bpp monochrome AND mask as one `true` (transparent) flag per pixel.
unsafe fn read_and_mask(hdc: HDC, hbm_mask: HBITMAP, w: u32, h: u32) -> Option<Vec<bool>> {
    if hbm_mask.is_null() {
        return None;
    }
    let mut bmi = dib_info_1bpp(w, h);
    let stride = (((w + 31) / 32) * 4) as usize;
    let mut buf = vec![0u8; stride * h as usize];
    let lines = GetDIBits(
        hdc,
        hbm_mask,
        0,
        h,
        buf.as_mut_ptr() as *mut c_void,
        &mut bmi as *mut BitmapInfo1bpp as *mut BITMAPINFO,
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

/// Bilinear resample of premultiplied pixels directly into `dst` (with row
/// stride `dst_stride` >= `dw`). Zero heap allocations per frame.
fn resize_bilinear_into(
    src: &[u32],
    sw: u32,
    sh: u32,
    dst: &mut [u32],
    dst_stride: u32,
    dw: u32,
    dh: u32,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || dst_stride < dw {
        return;
    }
    let dst_stride_usize = dst_stride as usize;
    let dw_usize = dw as usize;
    let dh_usize = dh as usize;
    if dst.len() < (dh_usize - 1) * dst_stride_usize + dw_usize {
        return;
    }
    if sw == dw && sh == dh && src.len() >= dw_usize * dh_usize {
        for y in 0..dh_usize {
            let s_off = y * dw_usize;
            let d_off = y * dst_stride_usize;
            dst[d_off..d_off + dw_usize].copy_from_slice(&src[s_off..s_off + dw_usize]);
        }
        return;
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
        let row_off = y as usize * dst_stride_usize;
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
            dst[row_off + x as usize] = pack(c[0], c[1], c[2], c[3]);
        }
    }
}

/// Bilinear resample returning an owned buffer (used by pure tests).
#[cfg(test)]
fn resize_bilinear(src: &[u32], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u32> {
    let mut out = vec![0u32; (dw * dh) as usize];
    resize_bilinear_into(src, sw, sh, &mut out, dw, dw, dh);
    out
}

/// Area-average (box) downscale of premultiplied pixels directly into `dst`
/// (with row stride `dst_stride` >= `dw`). Zero heap allocations per frame.
fn resize_area_into(
    src: &[u32],
    sw: u32,
    sh: u32,
    dst: &mut [u32],
    dst_stride: u32,
    dw: u32,
    dh: u32,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || dst_stride < dw {
        return;
    }
    let dst_stride_usize = dst_stride as usize;
    let dw_usize = dw as usize;
    let dh_usize = dh as usize;
    if dst.len() < (dh_usize - 1) * dst_stride_usize + dw_usize {
        return;
    }
    if sw == dw && sh == dh && src.len() >= dw_usize * dh_usize {
        for y in 0..dh_usize {
            let s_off = y * dw_usize;
            let d_off = y * dst_stride_usize;
            dst[d_off..d_off + dw_usize].copy_from_slice(&src[s_off..s_off + dw_usize]);
        }
        return;
    }

    let x_ratio = sw as f32 / dw as f32;
    let y_ratio = sh as f32 / dh as f32;

    for y in 0..dh {
        let sy0 = y as f32 * y_ratio;
        let sy1 = (y + 1) as f32 * y_ratio;
        let iy0 = sy0.floor() as u32;
        let iy1 = (sy1.ceil() as u32).min(sh);
        let row_off = y as usize * dst_stride_usize;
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
            dst[row_off + x as usize] =
                pack(acc[0] * inv, acc[1] * inv, acc[2] * inv, acc[3] * inv);
        }
    }
}

/// Area-average downscale returning an owned buffer (used by pure tests).
#[cfg(test)]
fn resize_area(src: &[u32], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u32> {
    let mut out = vec![0u32; (dw * dh) as usize];
    resize_area_into(src, sw, sh, &mut out, dw, dw, dh);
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

/// Decay rate of the critically damped (ζ = 1.0) spring over its normalized
/// phase `t ∈ [0, 1]`. At ω = 7 the step response is already 99.4% settled at
/// `t = 0.9` and has no oscillation or post-settle float.
const SPRING_OMEGA: f32 = 7.0;

/// Normalized critically damped (ζ = 1.0) spring step response on
/// `t ∈ [0, 1]`: starts at 0 with zero velocity, rises monotonically, and
/// lands at exactly 1 with no overshoot and a negligible tail (the last 1%
/// of the phase moves < 0.001), so phase hand-offs and the final settle
/// never snap or float.
fn spring_ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }
    let x = SPRING_OMEGA * t;
    let raw = 1.0 - (1.0 + x) * (-x).exp();
    // Normalize by the un-scaled value at t = 1 so the curve lands exactly on
    // 1.0 at the end of the phase.
    let end = 1.0 - (1.0 + SPRING_OMEGA) * (-SPRING_OMEGA).exp();
    (raw / end).clamp(0.0, 1.0)
}

/// Scale factor at `elapsed_ms`: critically damped grow to `max_scale`, hold
/// for `hold_ms`, critically damped settle back to 1.0. Returns `None` once
/// finished.
pub fn scale_at(elapsed_ms: f32, max_scale: f32, hold_ms: f32) -> Option<f32> {
    if !(elapsed_ms >= 0.0) {
        return None;
    }
    let max_scale = max_scale.max(1.0);
    let hold_ms = hold_ms.max(0.0);
    if elapsed_ms < GROW_MS {
        Some(1.0 + (max_scale - 1.0) * spring_ease(elapsed_ms / GROW_MS))
    } else if elapsed_ms < GROW_MS + hold_ms {
        Some(max_scale)
    } else if elapsed_ms < GROW_MS + hold_ms + SHRINK_MS {
        let t = (elapsed_ms - GROW_MS - hold_ms) / SHRINK_MS;
        Some(max_scale - (max_scale - 1.0) * spring_ease(t))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Vector arrow cache (no GDI handles; one pre-rendered pixel buffer)
// ---------------------------------------------------------------------------

/// One-entry cache keyed by `(max_w, max_h)`. Rendering the supersampled
/// vector arrow at `max_scale` is the only expensive part of a fallback pop;
/// caching avoids paying it on every pop. The cached buffer is plain memory
/// (never an overlay window, DIB or timer) and is only populated when a
/// vector-arrow fallback actually runs.
static VECTOR_ARROW_CACHE: Mutex<Option<((u32, u32), Arc<Vec<u32>>)>> = Mutex::new(None);

fn cached_vector_arrow(width: u32, height: u32) -> Arc<Vec<u32>> {
    let w = width.max(1);
    let h = height.max(1);
    if let Ok(mut guard) = VECTOR_ARROW_CACHE.lock() {
        if let Some(((cw, ch), pixels)) = guard.as_ref() {
            if *cw == w && *ch == h {
                dlog!("overlay: vector arrow cache hit {w}x{h}");
                return Arc::clone(pixels);
            }
        }
        dlog!("overlay: vector arrow cache miss - rendering supersampled {w}x{h}");
        let pixels = Arc::new(render_vector_arrow(w, h));
        *guard = Some(((w, h), Arc::clone(&pixels)));
        pixels
    } else {
        // Poisoned cache: never fail the pop, just render uncached.
        Arc::new(render_vector_arrow(w, h))
    }
}

// ---------------------------------------------------------------------------
// Frame pacing (DwmFlush when available, high-res Instant fallback)
// ---------------------------------------------------------------------------

/// Paces frames on the active overlay. Prefers `DwmIsCompositionEnabled` +
/// `DwmFlush` so each frame lands on a compositor refresh; if DWM is
/// unavailable/disabled/failing it falls back to an `Instant` deadline loop
/// with short sleeps and a sub-millisecond spin tail. Holds no OS handles or
/// allocations; lives inside `Animator` and is dropped when the pop settles.
pub struct FramePacer {
    dwm_ok: bool,
    dwm_checked: bool,
    last_frame: Option<Instant>,
}

impl FramePacer {
    pub const fn new() -> Self {
        Self {
            dwm_ok: true,
            dwm_checked: false,
            last_frame: None,
        }
    }

    /// Wait until the next frame should be rendered. Called only while an
    /// animation is active.
    pub fn wait_next_frame(&mut self) {
        if self.dwm_ok {
            if !self.dwm_checked {
                self.dwm_checked = true;
                let mut enabled: i32 = 0;
                let hr = unsafe { DwmIsCompositionEnabled(&mut enabled) };
                if hr < 0 || enabled == 0 {
                    self.dwm_ok = false;
                    dlog!(
                        "anim: DWM composition unavailable (hr=0x{:08X}, enabled={enabled}) - falling back to Instant deadline pacing",
                        hr as u32
                    );
                } else {
                    dlog!("anim: pacing via DwmFlush (DWM composition enabled)");
                }
            }
            if self.dwm_ok {
                let hr = unsafe { DwmFlush() };
                if hr >= 0 {
                    self.last_frame = Some(Instant::now());
                    return;
                }
                self.dwm_ok = false;
                dlog!(
                    "anim: DwmFlush failed (hr=0x{:08X}) - falling back to Instant deadline pacing",
                    hr as u32
                );
            }
        }

        let target = self.last_frame.unwrap_or_else(Instant::now) + FALLBACK_FRAME_INTERVAL;
        loop {
            let now = Instant::now();
            if now >= target {
                break;
            }
            let remain = target - now;
            if remain > Duration::from_millis(1) {
                std::thread::sleep(Duration::from_millis(1));
            } else {
                std::hint::spin_loop();
            }
        }
        self.last_frame = Some(Instant::now());
    }
}

impl Default for FramePacer {
    fn default() -> Self {
        Self::new()
    }
}

/// Current monitor + effective DPI under the cursor position (per-monitor v2
/// physical pixels). `None` values mean the query failed; callers fall back
/// to the previous monitor without changing the animation.
fn monitor_and_dpi_at(pt: POINT) -> (HMONITOR, u32) {
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if hmon.is_null() {
            return (null_mut(), 0);
        }
        let mut dpi_x: u32 = 0;
        let mut dpi_y: u32 = 0;
        let hr = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let dpi = if hr >= 0 && dpi_x > 0 { dpi_x } else { 0 };
        (hmon, dpi)
    }
}

/// Query current process memory usage `(PrivateUsage, WorkingSetSize)` in bytes.
pub fn process_memory_bytes() -> Option<(usize, usize)> {
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = zeroed();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        );
        if ok != 0 {
            Some((pmc.PrivateUsage, pmc.WorkingSetSize))
        } else {
            None
        }
    }
}

/// Pure helper: scale cursor base dimensions and hotspot when a monitor's
/// effective DPI differs from the system DPI used to capture the bitmap.
fn scaled_base_for_dpi(
    base_w: u32,
    base_h: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    system_dpi: u32,
    monitor_dpi: u32,
) -> (u32, u32, f32, f32) {
    if system_dpi == 0 || monitor_dpi == 0 || system_dpi == monitor_dpi {
        return (base_w.max(1), base_h.max(1), hotspot_x as f32, hotspot_y as f32);
    }
    let factor = monitor_dpi as f32 / system_dpi as f32;
    let sw = ((base_w as f32 * factor).round() as u32).max(1);
    let sh = ((base_h as f32 * factor).round() as u32).max(1);
    (sw, sh, hotspot_x as f32 * factor, hotspot_y as f32 * factor)
}

/// Pure helper: compute layered-window top-left origin so the scaled hotspot
/// stays pinned under `pt`, safe for negative multi-monitor coordinates.
fn overlay_origin(
    pt_x: i32,
    pt_y: i32,
    hotspot_x: f32,
    hotspot_y: f32,
    base_w: u32,
    base_h: u32,
    tw: u32,
    th: u32,
) -> (i32, i32) {
    let hx = hotspot_x * (tw as f32 / base_w.max(1) as f32);
    let hy = hotspot_y * (th as f32 / base_h.max(1) as f32);
    (
        pt_x.saturating_sub(hx.round() as i32),
        pt_y.saturating_sub(hy.round() as i32),
    )
}

// ---------------------------------------------------------------------------
// Layered window + GDI resources
// ---------------------------------------------------------------------------

static OVERLAY_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
const HGDI_ERROR_VAL: HGDIOBJ = usize::MAX as HGDIOBJ;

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
            let class_name = w!("CursorPopOverlay");
            if !OVERLAY_CLASS_REGISTERED.load(Ordering::Acquire) {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(DefWindowProcW),
                    hInstance: hinstance,
                    lpszClassName: class_name,
                    ..zeroed()
                };
                if RegisterClassW(&wc) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS {
                    OVERLAY_CLASS_REGISTERED.store(true, Ordering::Release);
                } else {
                    dlog!(
                        "overlay: RegisterClassW failed: {}",
                        io::Error::last_os_error()
                    );
                }
            }

            // Click-through, topmost, out of Alt-Tab/taskbar, never activated.
            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;
            let title = w!("CursorPopOverlay");
            let hwnd = CreateWindowExW(
                ex_style,
                class_name,
                title,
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
                if !dib.is_null() {
                    DeleteObject(dib);
                }
                DeleteDC(mem_dc);
                DestroyWindow(hwnd);
                return Err(err);
            }
            let old_bmp = SelectObject(mem_dc, dib);
            if old_bmp.is_null() || old_bmp == HGDI_ERROR_VAL {
                let err = io::Error::last_os_error();
                dlog!("overlay: SelectObject(DIB) failed: {err}");
                DeleteObject(dib);
                DeleteDC(mem_dc);
                DestroyWindow(hwnd);
                return Err(err);
            }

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

    /// Render directly into the DIB section via `fill(dst, stride)` (zero
    /// per-frame heap allocation) and upload via `UpdateLayeredWindow`.
    fn render_and_present<F>(
        &mut self,
        w: u32,
        h: u32,
        dst_x: i32,
        dst_y: i32,
        fill: F,
    ) -> io::Result<()>
    where
        F: FnOnce(&mut [u32], u32),
    {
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
        unsafe {
            let cap_len = (self.cap_w as usize) * (self.cap_h as usize);
            let dst = std::slice::from_raw_parts_mut(self.bits, cap_len);
            fill(dst, self.cap_w);

            let screen_dc = match ScreenDc::acquire() {
                Ok(dc) => dc,
                Err(err) => {
                    dlog!("overlay: GetDC(NULL) failed: {err}");
                    return Err(err);
                }
            };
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
                screen_dc.0,
                &pt_dst,
                &size,
                self.mem_dc,
                &pt_src,
                0,
                &blend,
                ULW_ALPHA,
            );
            // Capture GetLastError before ScreenDc drops and calls ReleaseDC.
            let failure = if ok == 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            drop(screen_dc);

            if let Some(err) = failure {
                dlog!(
                    "overlay: UpdateLayeredWindow FAILED at ({dst_x},{dst_y}) {w}x{h}: {err} (GetLastError={})",
                    err.raw_os_error().unwrap_or(0)
                );
                return Err(err);
            }

            if !self.shown {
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
    /// Pixels at either native size or max (pre-rendered) size. The vector
    /// arrow path shares one cached `Arc` buffer across pops.
    pixels: Arc<Vec<u32>>,
    px_w: u32,
    px_h: u32,
    base_w: u32,
    base_h: u32,
    hotspot_x: f32,
    hotspot_y: f32,
    mode: ScaleMode,
}

/// Build the render source for `image` at `max_scale` scaled for mixed-DPI
/// monitors. Returns the source and the overlay's maximum `(width, height)` in
/// physical pixels.
fn build_source_dpi(
    image: CursorImage,
    max_scale: f32,
    system_dpi: u32,
    monitor_dpi: u32,
) -> (Source, u32, u32) {
    let (raw_w, raw_h) = image.base_size();
    let (raw_hx, raw_hy) = image.hotspot();
    let (base_w, base_h, hotspot_x, hotspot_y) =
        scaled_base_for_dpi(raw_w, raw_h, raw_hx, raw_hy, system_dpi, monitor_dpi);
    let max_w = ((base_w as f32 * max_scale).ceil() as u32).max(1);
    let max_h = ((base_h as f32 * max_scale).ceil() as u32).max(1);

    let source = match image {
        CursorImage::Bitmap {
            width,
            height,
            pixels,
            ..
        } => Source {
            pixels: Arc::new(pixels),
            px_w: width,
            px_h: height,
            base_w,
            base_h,
            hotspot_x,
            hotspot_y,
            mode: ScaleMode::UpscaleNative,
        },
        CursorImage::VectorArrow { .. } => Source {
            pixels: cached_vector_arrow(max_w, max_h),
            px_w: max_w,
            px_h: max_h,
            base_w,
            base_h,
            hotspot_x,
            hotspot_y,
            mode: ScaleMode::DownscaleHiRes,
        },
    };
    (source, max_w, max_h)
}

#[cfg(test)]
fn build_source(image: CursorImage, max_scale: f32) -> (Source, u32, u32) {
    build_source_dpi(image, max_scale, 96, 96)
}

/// Reason `Animator::start` did not create an overlay.
pub enum StartError {
    /// Rejected by `arrow_only_pop` right before capture (already logged).
    Filtered,
    /// Win32 window/GDI error during startup.
    Io(io::Error),
}

/// Pure decision for cursor/DPI/monitor changes observed during an active pop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransitionAction {
    Keep,
    AbortFiltered,
    Rebase,
}

fn evaluate_transition(
    arrow_only_pop: bool,
    live_kind: CursorKind,
    live_hcursor: usize,
    captured_hcursor: usize,
    mon_changed: bool,
    dpi_changed: bool,
) -> TransitionAction {
    if !should_pop_cursor(arrow_only_pop, live_kind) {
        return TransitionAction::AbortFiltered;
    }
    if mon_changed || dpi_changed || (captured_hcursor != 0 && live_hcursor != captured_hcursor) {
        return TransitionAction::Rebase;
    }
    TransitionAction::Keep
}

fn cursor_pos() -> io::Result<POINT> {
    let mut pt = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut pt) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pt)
}

/// A running pop animation. Exists only between trigger and settle.
pub struct Animator {
    overlay: Overlay,
    source: Source,
    max_scale: f32,
    hold_ms: f32,
    /// High-resolution start reference (`Instant` is QPC-backed on Windows).
    started: Instant,
    /// Compositor/Instant pacer; lives only as long as the pop.
    pacer: FramePacer,
    /// Monitor + effective DPI the current source/overlay was built for.
    monitor: HMONITOR,
    dpi: u32,
    system_dpi: u32,
    arrow_only_pop: bool,
    captured_hcursor: HCURSOR,
    window_hwnd: HWND,
    track_live_cursor: bool,
}

impl Animator {
    /// Atomically observe/validate the active cursor, capture its bitmap, and
    /// spin up the overlay for one animation. Rejects non-arrow cursors before
    /// any overlay window or DIB is created when `arrow_only_pop` is `true`.
    pub fn start(
        max_scale: f32,
        hold_ms: u32,
        arrow_only_pop: bool,
        now_ms: u64,
    ) -> Result<Self, StartError> {
        dlog!(
            "overlay: Animator::start max_scale={max_scale} hold_ms={hold_ms} arrow_only_pop={arrow_only_pop} now_ms={now_ms}"
        );
        let obs = observe_active_cursor();
        if !should_pop_cursor(arrow_only_pop, obs.kind) {
            log_rejected_cursor("start", &obs);
            return Err(StartError::Filtered);
        }

        let image = if !obs.raw_hcursor.is_null() {
            unsafe { cursor_image_from_handle(obs.raw_hcursor) }
        } else {
            CursorImage::fallback_arrow()
        };
        let system_dpi = unsafe { GetDpiForSystem() };
        let (pt, monitor, dpi, window_hwnd) = match cursor_pos() {
            Ok(pt) => {
                let (m, d) = monitor_and_dpi_at(pt);
                let hwnd = unsafe { WindowFromPoint(pt) };
                (Some(pt), m, d, hwnd)
            }
            Err(e) => {
                dlog!("overlay: GetCursorPos at start failed: {e}");
                (None, null_mut(), 0, null_mut())
            }
        };
        let _ = pt;
        Self::build_with(
            image,
            max_scale,
            hold_ms,
            system_dpi,
            monitor,
            dpi,
            arrow_only_pop,
            obs.raw_hcursor,
            window_hwnd,
            true,
        )
        .map_err(StartError::Io)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_with(
        image: CursorImage,
        max_scale: f32,
        hold_ms: u32,
        system_dpi: u32,
        monitor: HMONITOR,
        dpi: u32,
        arrow_only_pop: bool,
        captured_hcursor: HCURSOR,
        window_hwnd: HWND,
        track_live_cursor: bool,
    ) -> io::Result<Self> {
        let max_scale = if max_scale.is_finite() {
            max_scale.clamp(1.0, 8.0)
        } else {
            3.5
        };
        let hold_ms = (hold_ms.min(5000)) as f32;
        let (source, max_w, max_h) = build_source_dpi(image, max_scale, system_dpi, dpi);
        let (base_w, base_h) = (source.base_w, source.base_h);
        let (hs_x, hs_y) = (source.hotspot_x, source.hotspot_y);

        let overlay = match Overlay::new(max_w, max_h) {
            Ok(o) => o,
            Err(e) => {
                dlog!("overlay: Overlay::new({max_w}x{max_h}) failed: {e}");
                return Err(e);
            }
        };

        dlog!(
            "overlay: animator ready base={base_w}x{base_h} max={max_w}x{max_h} hotspot=({hs_x},{hs_y}) scale={max_scale} hold_ms={hold_ms} monitor=0x{:X} dpi={dpi} sys_dpi={system_dpi} hCursor=0x{:X} hwnd=0x{:X}",
            monitor as usize,
            captured_hcursor as usize,
            window_hwnd as usize
        );
        Ok(Self {
            overlay,
            source,
            max_scale,
            hold_ms,
            started: Instant::now(),
            pacer: FramePacer::new(),
            monitor,
            dpi,
            system_dpi,
            arrow_only_pop,
            captured_hcursor,
            window_hwnd,
            track_live_cursor,
        })
    }

    /// Advance the animation to the current high-resolution time. Returns
    /// `false` when the cursor has fully settled back to 1.0x or a live
    /// cursor transition requires aborting immediately.
    pub fn step(&mut self) -> bool {
        let elapsed = self.started.elapsed().as_secs_f32() * 1000.0;
        let Some(scale) = scale_at(elapsed, self.max_scale, self.hold_ms) else {
            return false;
        };
        let pt = match cursor_pos() {
            Ok(p) => p,
            Err(e) => {
                dlog!("overlay: GetCursorPos failed: {e}");
                return true;
            }
        };
        if self.track_live_cursor && !self.sync_live_cursor(pt) {
            return false;
        }
        if let Err(e) = self.render_at(pt, scale) {
            dlog!("overlay: frame at {elapsed:.1} ms (scale {scale:.2}x) failed: {e}");
        }
        true
    }

    /// Pause until the next frame is due: `DwmFlush` when DWM composition is
    /// available, otherwise an `Instant` deadline. Only called while active.
    pub fn wait_next_frame(&mut self) {
        self.pacer.wait_next_frame();
    }

    /// Re-validate cursor kind, `hCursor`, monitor, DPI, and HWND under the
    /// cursor during an active pop. Returns `false` if the animation must
    /// abort immediately (non-arrow transition or failed handle rebase).
    fn sync_live_cursor(&mut self, pt: POINT) -> bool {
        let obs = observe_active_cursor();
        let (hmon, dpi) = monitor_and_dpi_at(pt);
        let hwnd = unsafe { WindowFromPoint(pt) };
        let mon_changed = !hmon.is_null() && !self.monitor.is_null() && hmon != self.monitor;
        let dpi_changed = dpi != 0 && self.dpi != 0 && dpi != self.dpi;
        let action = evaluate_transition(
            self.arrow_only_pop,
            obs.kind,
            obs.raw_hcursor as usize,
            self.captured_hcursor as usize,
            mon_changed,
            dpi_changed,
        );
        match action {
            TransitionAction::AbortFiltered => {
                log_rejected_cursor("active_transition", &obs);
                false
            }
            TransitionAction::Keep => {
                self.window_hwnd = hwnd;
                if self.monitor.is_null() && !hmon.is_null() {
                    self.monitor = hmon;
                }
                if self.dpi == 0 && dpi != 0 {
                    self.dpi = dpi;
                }
                true
            }
            TransitionAction::Rebase => {
                let new_dpi = if dpi != 0 { dpi } else { self.dpi };
                let hcursor_changed = obs.raw_hcursor != self.captured_hcursor;
                let hwnd_changed = hwnd != self.window_hwnd;
                dlog!(
                    "anim: mid-animation rebase (mon_changed={mon_changed} dpi={}->{new_dpi} hcursor_changed={hcursor_changed} hwnd_changed={hwnd_changed})",
                    self.dpi
                );
                let image = if !obs.raw_hcursor.is_null() {
                    unsafe { cursor_image_from_handle(obs.raw_hcursor) }
                } else {
                    CursorImage::fallback_arrow()
                };
                let (new_source, max_w, max_h) =
                    build_source_dpi(image, self.max_scale, self.system_dpi, new_dpi);
                let (base_w, base_h) = (new_source.base_w, new_source.base_h);
                if max_w != self.overlay.cap_w || max_h != self.overlay.cap_h {
                    match Overlay::new(max_w, max_h) {
                        Ok(o) => self.overlay = o,
                        Err(e) => {
                            dlog!(
                                "anim: rebase Overlay::new({max_w}x{max_h}) failed: {e}"
                            );
                            // Never show a stale cursor snapshot after hCursor changed.
                            return !hcursor_changed;
                        }
                    }
                }
                if !hmon.is_null() {
                    self.monitor = hmon;
                }
                if dpi != 0 {
                    self.dpi = dpi;
                }
                self.captured_hcursor = obs.raw_hcursor;
                self.window_hwnd = hwnd;
                self.source = new_source;
                dlog!(
                    "anim: rebased overlay base={base_w}x{base_h} max={max_w}x{max_h} dpi={new_dpi} hCursor=0x{:X} at cursor ({},{})",
                    self.captured_hcursor as usize,
                    pt.x,
                    pt.y
                );
                true
            }
        }
    }

    fn render_at(&mut self, pt: POINT, scale: f32) -> io::Result<()> {
        let s = &self.source;
        let tw = ((s.base_w as f32 * scale).round() as u32)
            .max(1)
            .min(self.overlay.cap_w);
        let th = ((s.base_h as f32 * scale).round() as u32)
            .max(1)
            .min(self.overlay.cap_h);
        let (dst_x, dst_y) = overlay_origin(
            pt.x,
            pt.y,
            s.hotspot_x,
            s.hotspot_y,
            s.base_w,
            s.base_h,
            tw,
            th,
        );
        let src = s.pixels.as_slice();
        let (sw, sh, mode) = (s.px_w, s.px_h, s.mode);
        self.overlay.render_and_present(tw, th, dst_x, dst_y, |dst, stride| match mode {
            ScaleMode::UpscaleNative => resize_bilinear_into(src, sw, sh, dst, stride, tw, th),
            ScaleMode::DownscaleHiRes => resize_area_into(src, sw, sh, dst, stride, tw, th),
        })
    }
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
        CreateIconIndirect, DestroyIcon, LoadCursorW, HICON, IDC_ARROW, IDC_WAIT,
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
        let bmi = dib_info_1bpp(w, h);
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(
            dc,
            &bmi as *const BitmapInfo1bpp as *const BITMAPINFO,
            DIB_RGB_COLORS,
            &mut bits,
            null_mut(),
            0,
        );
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
        let hold = 100.0f32;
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

        // Shrink: starts with zero velocity (eases in), can't snap on the
        // first frame, then springs down and settles softly onto 1.0x.
        let shrink_start = GROW_MS + hold;
        let quarter = scale_at(shrink_start + SHRINK_MS * 0.25, max, hold).unwrap();
        let expected = max - (max - 1.0) * spring_ease(0.25);
        assert!((quarter - expected).abs() < 1e-4, "{quarter} vs {expected}");
        let tiny = scale_at(shrink_start + SHRINK_MS * 0.02, max, hold).unwrap();
        assert!(
            max - tiny < (max - 1.0) * 0.01,
            "shrink must start with ~zero velocity ({tiny})"
        );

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
        assert!(scale_at(total - 1.0, max, hold).unwrap() < 1.0015);
        assert!(scale_at(total, max, hold).is_none());
        assert!(scale_at(total + 50.0, max, hold).is_none());
        assert!(scale_at(-1.0, max, hold).is_none());
    }

    #[test]
    fn spring_ease_starts_crisply_and_lands_without_snap() {
        assert_eq!(spring_ease(0.0), 0.0);
        assert_eq!(spring_ease(1.0), 1.0);
        // Zero initial velocity: almost nothing happens in the first slice.
        assert!(
            spring_ease(0.02) < 0.01,
            "spring must start softly: {}",
            spring_ease(0.02)
        );
        // Zero landing velocity: the last slice adds almost nothing, so the
        // hand-off to hold / destruction never snaps.
        assert!(
            1.0 - spring_ease(0.98) < 0.002,
            "spring must land softly: {}",
            spring_ease(0.98)
        );
        // Crisp acceleration through the middle (well past linear).
        let mid = spring_ease(0.5);
        assert!(mid > 0.75 && mid < 0.95, "mid={mid}");
        // Monotonic, bounded, never overshoots after normalization.
        let mut prev = 0.0;
        for i in 0..=1000 {
            let v = spring_ease(i as f32 / 1000.0);
            assert!(v >= prev - 1e-6, "spring went backwards at i={i}");
            assert!((0.0..=1.0).contains(&v), "spring out of range at i={i}: {v}");
            prev = v;
        }
    }

    #[test]
    fn default_pop_settles_quickly_with_critically_damped_spring() {
        let hold = crate::config::DEFAULT_HOLD_MS as f32;
        assert_eq!(crate::config::DEFAULT_HOLD_MS, 100);
        assert_eq!(crate::config::CONFIG_VERSION, 4);
        assert!(
            (105.0..=115.0).contains(&SHRINK_MS),
            "settle phase must be snappy: {SHRINK_MS} ms"
        );
        assert_eq!(SHRINK_MS, 110.0);
        assert_eq!(GROW_MS + hold + SHRINK_MS, 360.0);

        let max = crate::config::DEFAULT_MAX_SCALE;
        let shrink_start = GROW_MS + hold;

        // Still at exactly max_scale right up to the end of the 100 ms hold.
        assert!((scale_at(shrink_start - 0.001, max, hold).unwrap() - max).abs() < 1e-3);

        // Zero initial-velocity jump at the hold -> settle hand-off.
        let just_started = scale_at(shrink_start + 0.01, max, hold).unwrap();
        assert!(
            max - just_started < (max - 1.0) * 0.001,
            "settle must start with ~zero velocity ({just_started})"
        );

        // Critically damped settle: monotonic fall, no overshoot below 1.0x,
        // mostly settled halfway through the 110 ms phase, gone at 360 ms.
        let mut prev = max;
        let mut t = shrink_start;
        while t < shrink_start + SHRINK_MS {
            let s = scale_at(t, max, hold).unwrap();
            assert!(s <= prev + 1e-5, "settle must not bounce at t={t}");
            assert!(s >= 1.0 - 1e-5, "settle must not overshoot at t={t}");
            prev = s;
            t += 1.0;
        }
        let mid = scale_at(shrink_start + SHRINK_MS / 2.0, max, hold).unwrap();
        assert!(
            mid < 1.0 + (max - 1.0) * 0.2,
            "settle should be mostly done at mid-phase ({mid})"
        );
        // The first 60 Hz frame (~16.7 ms into settle) already moves past the
        // sticky startup but stays a soft ease-in rather than a snap.
        let first_frame = scale_at(shrink_start + 1000.0 / 60.0, max, hold).unwrap();
        assert!(
            first_frame < max && max - first_frame < (max - 1.0) * 0.35,
            "first settle frame should be crisp, not a snap ({first_frame})"
        );
        // No tail float: the last 1% of the phase contributes < 0.001 and the
        // critically damped curve has no oscillatory tail.
        assert!(1.0 - spring_ease(0.99) < 0.001, "tail float");
        assert!(spring_ease(0.9) > 0.99, "must settle fast without float");
        assert!(scale_at(shrink_start + SHRINK_MS, max, hold).is_none());
        assert!(scale_at(GROW_MS + hold + SHRINK_MS - 0.001, max, hold).unwrap() - 1.0 < 1e-3);
    }

    #[test]
    fn scale_timeline_has_no_snap_at_phase_boundaries() {
        let max = 3.5f32;
        let hold = 100.0f32;
        let total = GROW_MS + hold + SHRINK_MS;
        // No jump at the very start: after 1 ms the cursor is still ~1.0x.
        let started = scale_at(1.0, max, hold).unwrap();
        assert!(started - 1.0 < 0.01, "grow start jumped to {started}");
        // No jump at the grow -> hold hand-off.
        let almost_peak = scale_at(GROW_MS - 0.001, max, hold).unwrap();
        assert!((almost_peak - max).abs() < 1e-3, "grow end {almost_peak}");
        // No jump at the hold -> settle hand-off.
        let shrink_start = GROW_MS + hold;
        let just_shrinking = scale_at(shrink_start + 0.001, max, hold).unwrap();
        assert!((just_shrinking - max).abs() < 1e-3, "shrink start {just_shrinking}");
        // No jump into the final 1.0x frame / destruction.
        let almost_done = scale_at(total - 0.001, max, hold).unwrap();
        assert!(almost_done - 1.0 < 1e-3, "final settle {almost_done}");
    }

    #[test]
    fn arrow_only_filter_skips_hand_ibeam_and_other_non_arrow_cursors() {
        unsafe {
            let arrow = LoadCursorW(null_mut(), IDC_ARROW);
            let hand = LoadCursorW(null_mut(), IDC_HAND);
            let ibeam = LoadCursorW(null_mut(), IDC_IBEAM);
            let wait = LoadCursorW(null_mut(), IDC_WAIT);
            assert!(!arrow.is_null() && !hand.is_null() && !ibeam.is_null() && !wait.is_null());

            let kind_arrow = classify_cursor_handle(arrow, arrow, hand, ibeam);
            let kind_hand = classify_cursor_handle(hand, arrow, hand, ibeam);
            let kind_ibeam = classify_cursor_handle(ibeam, arrow, hand, ibeam);
            let kind_wait = classify_cursor_handle(wait, arrow, hand, ibeam);
            assert_eq!(kind_arrow, CursorKind::Arrow);
            assert_eq!(kind_hand, CursorKind::Hand);
            assert_eq!(kind_ibeam, CursorKind::IBeam);
            assert_eq!(kind_wait, CursorKind::Other);

            // arrow_only_pop = true: only the arrow may pop.
            assert!(should_pop_cursor(true, kind_arrow));
            assert!(!should_pop_cursor(true, kind_hand), "IDC_HAND must be skipped");
            assert!(!should_pop_cursor(true, kind_ibeam), "IDC_IBEAM must be skipped");
            assert!(!should_pop_cursor(true, kind_wait), "IDC_WAIT must be skipped");
            assert!(
                !should_pop_cursor(true, CursorKind::Unavailable),
                "hidden/unreadable cursor must be skipped"
            );
            // Also check the first two directly by claimed kind.
            assert!(!should_pop_cursor(true, CursorKind::Hand));
            assert!(!should_pop_cursor(true, CursorKind::IBeam));

            // arrow_only_pop = false: every cursor kind pops again.
            for kind in [
                kind_arrow,
                kind_hand,
                kind_ibeam,
                kind_wait,
                CursorKind::Unavailable,
            ] {
                assert!(should_pop_cursor(false, kind), "{kind:?} should pop when filter is off");
            }

            // Null handle is classified as unavailable.
            assert_eq!(
                classify_cursor_handle(null_mut(), arrow, hand, ibeam),
                CursorKind::Unavailable
            );
            // Null reference handles never panic and fall through to Other.
            assert_eq!(
                classify_cursor_handle(wait, null_mut(), null_mut(), null_mut()),
                CursorKind::Other
            );
        }
    }

    #[test]
    fn vector_arrow_cache_reuses_supersampled_buffer_for_same_dimensions() {
        let a = cached_vector_arrow(37, 41);
        let b = cached_vector_arrow(37, 41);
        assert!(Arc::ptr_eq(&a, &b), "same size must reuse the cached render");
        assert_eq!(a.len(), 37 * 41);

        // Different dimensions miss and replace the single entry.
        let c = cached_vector_arrow(43, 47);
        assert!(!Arc::ptr_eq(&a, &c));
        assert_eq!(c.len(), 43 * 47);
        let d = cached_vector_arrow(43, 47);
        assert!(Arc::ptr_eq(&c, &d));

        // Cached pixels match a direct render, and building a Source for a
        // vector image shares the cached buffer instead of re-rendering.
        let (src, mw, mh) = build_source(CursorImage::vector_arrow(10, 10), 4.0);
        assert_eq!((mw, mh), (40, 40));
        assert_eq!(src.mode, ScaleMode::DownscaleHiRes);
        let again = cached_vector_arrow(40, 40);
        assert!(Arc::ptr_eq(&src.pixels, &again));
        assert_eq!(*again, render_vector_arrow(40, 40));
    }

    #[test]
    fn scale_timeline_handles_zero_hold_and_max_scale_one() {
        // hold_ms = 0: grow flows straight into shrink without a plateau.
        let just_after_grow = scale_at(GROW_MS + 1.0, 3.5, 0.0).unwrap();
        assert!(just_after_grow < 3.5 && just_after_grow > 3.4);
        assert!(scale_at(GROW_MS + SHRINK_MS, 3.5, 0.0).is_none());

        // max_scale = 1.0: stays at 1.0 for the whole timeline then ends.
        for t in [0.0, GROW_MS / 2.0, GROW_MS + 10.0, GROW_MS + 100.0 + 50.0] {
            let s = scale_at(t, 1.0, 100.0).unwrap();
            assert!((s - 1.0).abs() < 1e-6);
        }
        assert!(scale_at(GROW_MS + 100.0 + SHRINK_MS, 1.0, 100.0).is_none());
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

    #[test]
    fn rejects_hand_ibeam_wait_appstarting_resize_crosshair_custom_and_null_hidden() {
        unsafe {
            let arrow = LoadCursorW(null_mut(), IDC_ARROW);
            let hand = LoadCursorW(null_mut(), IDC_HAND);
            let ibeam = LoadCursorW(null_mut(), IDC_IBEAM);
            let cases = [
                (IDC_HAND, CursorKind::Hand, "hand"),
                (IDC_IBEAM, CursorKind::IBeam, "ibeam"),
                (IDC_WAIT, CursorKind::Other, "wait"),
                (IDC_APPSTARTING, CursorKind::Other, "appstarting"),
                (IDC_SIZEWE, CursorKind::Other, "resize"),
                (IDC_SIZENS, CursorKind::Other, "resize"),
                (IDC_SIZEALL, CursorKind::Other, "resize"),
                (IDC_CROSS, CursorKind::Other, "crosshair"),
                (IDC_NO, CursorKind::Other, "no"),
                (IDC_HELP, CursorKind::Other, "help"),
            ];
            for (idc, expected_kind, expected_reason) in cases {
                let h = LoadCursorW(null_mut(), idc);
                assert!(!h.is_null());
                let kind = classify_cursor_handle(h, arrow, hand, ibeam);
                assert_eq!(kind, expected_kind);
                assert_eq!(classify_non_arrow_reason(h, kind), expected_reason);
                assert!(!should_pop_cursor(true, kind));
            }

            // Custom app cursor handle (not system IDC_ARROW).
            let custom = custom_cursor(4, 4, (0, 0), &[0xFFFF_0000; 16], &[false; 16]);
            let ck = classify_cursor_handle(custom.handle, arrow, hand, ibeam);
            assert_eq!(ck, CursorKind::Other);
            assert_eq!(classify_non_arrow_reason(custom.handle, ck), "custom_or_other");
            assert!(!should_pop_cursor(true, ck));

            // Null, hidden, and CURSOR_SUPPRESSED states must be rejected.
            assert!(!is_cursor_visible(null_mut(), CURSOR_SHOWING));
            assert!(!is_cursor_visible(arrow, 0));
            assert!(!is_cursor_visible(arrow, CURSOR_SHOWING | CURSOR_SUPPRESSED));
            assert!(is_cursor_visible(arrow, CURSOR_SHOWING));
        }
    }

    #[test]
    fn cursor_transitions_during_active_pop_abort_or_rebase_without_stale_reuse() {
        // Active pop on arrow: steady frame keeps the snapshot.
        assert_eq!(
            evaluate_transition(true, CursorKind::Arrow, 0xA, 0xA, false, false),
            TransitionAction::Keep
        );
        // Switching to hand, I-beam, or hidden/unavailable aborts immediately.
        for kind in [
            CursorKind::Hand,
            CursorKind::IBeam,
            CursorKind::Other,
            CursorKind::Unavailable,
        ] {
            assert_eq!(
                evaluate_transition(true, kind, 0xB, 0xA, false, false),
                TransitionAction::AbortFiltered
            );
        }
        // Arrow handle change, monitor crossing, or DPI hop forces rebase.
        assert_eq!(
            evaluate_transition(true, CursorKind::Arrow, 0xC, 0xA, false, false),
            TransitionAction::Rebase
        );
        assert_eq!(
            evaluate_transition(true, CursorKind::Arrow, 0xA, 0xA, true, false),
            TransitionAction::Rebase
        );
        assert_eq!(
            evaluate_transition(true, CursorKind::Arrow, 0xA, 0xA, false, true),
            TransitionAction::Rebase
        );
        // Even with arrow_only_pop = false, switching to hand rebases (never stale arrow).
        assert_eq!(
            evaluate_transition(false, CursorKind::Hand, 0xB, 0xA, false, false),
            TransitionAction::Rebase
        );
    }

    #[test]
    fn dpi_scaling_and_negative_multimonitor_origin() {
        assert_eq!(scaled_base_for_dpi(32, 32, 2, 4, 96, 96), (32, 32, 2.0, 4.0));
        assert_eq!(scaled_base_for_dpi(32, 32, 2, 4, 96, 144), (48, 48, 3.0, 6.0));
        let (dw, dh, hx, hy) = scaled_base_for_dpi(48, 48, 3, 6, 144, 96);
        assert_eq!((dw, dh), (32, 32));
        assert!((hx - 2.0).abs() < 1e-4 && (hy - 4.0).abs() < 1e-4);
        assert_eq!(scaled_base_for_dpi(32, 32, 1, 1, 0, 144), (32, 32, 1.0, 1.0));

        // Negative secondary monitor coordinates (left + top).
        assert_eq!(overlay_origin(-1920, -1080, 2.0, 4.0, 32, 32, 64, 64), (-1924, -1088));
        // Extreme negative coordinates saturate instead of wrapping.
        assert_eq!(overlay_origin(i32::MIN, i32::MIN, 5.0, 5.0, 10, 10, 40, 40), (i32::MIN, i32::MIN));
    }

    #[test]
    fn memory_footprint_does_not_grow_across_repeated_pop_cycles() {
        let src = vec![0xFF80_C0FFu32; 32 * 32];
        let run_cycle = || {
            let overlay = Overlay::new(112, 112).expect("overlay DIB creation");
            unsafe {
                let dst = std::slice::from_raw_parts_mut(
                    overlay.bits,
                    (overlay.cap_w * overlay.cap_h) as usize,
                );
                resize_bilinear_into(&src, 32, 32, dst, overlay.cap_w, 112, 112);
            }
            drop(overlay);
        };

        let before = process_memory_bytes().expect("K32GetProcessMemoryInfo");
        run_cycle(); // warmup (OS/GDI pools)
        let after_warmup = process_memory_bytes().expect("K32GetProcessMemoryInfo");
        for _ in 0..20 {
            run_cycle();
        }
        let after_20 = process_memory_bytes().expect("K32GetProcessMemoryInfo");
        let growth = after_20.0.saturating_sub(after_warmup.0);
        println!(
            "[mem-bench] before=(priv={} ws={}) after_warmup=(priv={} ws={}) after_20=(priv={} ws={}) post_warmup_priv_growth={}B",
            before.0, before.1, after_warmup.0, after_warmup.1, after_20.0, after_20.1, growth
        );
        assert!(
            growth <= 256 * 1024,
            "unexpected private memory growth after 20 overlay cycles: {growth} bytes"
        );
    }
}

