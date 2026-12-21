//! Temporary overlay: hide nothing, mutate nothing — draw a scaled copy of
//! the live active cursor in a click-through layered window that exists only
//! while the pop animation runs.
//!
//! Design:
//! * **100% cursor-agnostic:** No hardcoded arrow/vector shapes. Captures and
//!   scales the live `HCURSOR` from the user's current theme (32bpp alpha,
//!   24bpp/indexed/zero-alpha AND-mask, or 1bpp AND+XOR monochrome), preferring
//!   a larger native `.cur` frame when the active theme ships one.
//! * **Apple-like feel:** 150 ms cubic ease-out grow, 600 ms velocity-aware
//!   hold (refreshed while shake energy persists), 280 ms calm critically
//!   damped settle back to 1.0x, and smooth mid-shrink re-inflation starting
//!   from the current instantaneous scale.
//! * **Crisp scaling & opt-in shadow:** Premultiplied-alpha Catmull-Rom
//!   bicubic resampling (clamped to the inner 2x2 neighborhood to prevent
//!   ringing/halos), area-average downscaling when a native `.cur` frame is
//!   larger than the target size, and optional alpha-derived drop shadow
//!   (`drop_shadow = false` by default). Zero per-frame heap allocations.
//! * **Subpixel-locked hotspot & zero-lag tracking:** Continuous subpixel
//!   hotspot alignment pinned to live `GetCursorPos()` sampled right before
//!   `UpdateLayeredWindow` + `DwmFlush`.
//!
//! Safety: the real system cursor is never hidden or modified, and no
//! registry key or `SystemParametersInfoW` setting is written.

use std::ffi::{c_void, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, ERROR_SUCCESS, HWND, POINT, SIZE,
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
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyCursor, DestroyWindow, GetCursorInfo, GetCursorPos,
    GetIconInfo, LoadCursorW, LoadImageW, RegisterClassW, SetWindowPos, ShowWindow,
    UpdateLayeredWindow, WindowFromPoint, CURSORINFO, CURSOR_SHOWING, CURSOR_SUPPRESSED, HCURSOR,
    HWND_TOPMOST, ICONINFO, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM,
    IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_UPARROW, IDC_WAIT,
    IMAGE_CURSOR, LR_LOADFROMFILE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE,
    ULW_ALPHA, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::dlog;

/// Default cubic ease-out grow duration (ms).
pub const DEFAULT_GROW_MS: f32 = 150.0;
/// Default velocity-aware hold duration (ms) once shake energy subsides.
pub const DEFAULT_HOLD_MS: f32 = 600.0;
/// Default calm critically damped settle (shrink) duration (ms).
pub const DEFAULT_SHRINK_MS: f32 = 280.0;
/// Decay rate of the critically damped (ζ = 1.0) shrink spring over `[0, 1]`.
const SHRINK_SPRING_OMEGA: f32 = 6.0;
/// Fallback pacing interval when DWM composition / `DwmFlush` is unavailable.
pub const FALLBACK_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

/// Default shadow opacity when `drop_shadow = true`.
const DEFAULT_SHADOW_OPACITY: f32 = 0.34;
/// Maximum bytes read from a `.cur` file header when probing multi-frame packs.
const MAX_CUR_HEADER_BYTES: u64 = 4096;

// ---------------------------------------------------------------------------
// Cursor snapshot model (100% cursor-agnostic)
// ---------------------------------------------------------------------------

/// Premultiplied 32-bit BGRA snapshot of a live system cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub pixels: Vec<u32>,
}

impl CursorImage {
    /// True when the snapshot has no visible pixels (every pixel fully transparent).
    pub fn is_empty(&self) -> bool {
        self.pixels.iter().all(|&p| p == 0)
    }

    pub fn base_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn hotspot(&self) -> (i32, i32) {
        (self.hotspot_x, self.hotspot_y)
    }
}

/// Identity of the cursor currently shown by Windows, used by `arrow_only_pop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Arrow,
    Hand,
    IBeam,
    Other,
    Unavailable,
}

impl CursorKind {
    pub fn is_arrow(self) -> bool {
        matches!(self, CursorKind::Arrow)
    }
}

/// Pure `arrow_only_pop` policy: when enabled, only a visible arrow cursor may pop.
pub fn should_pop_cursor(arrow_only_pop: bool, kind: CursorKind) -> bool {
    !arrow_only_pop || kind.is_arrow()
}

/// Pure handle classification against the current scheme's arrow, hand, and
/// I-beam handles (`LoadCursorW(NULL, IDC_*)`).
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

#[inline]
fn is_cursor_visible(hcursor: HCURSOR, flags: u32) -> bool {
    !hcursor.is_null() && (flags & CURSOR_SHOWING) != 0 && (flags & CURSOR_SUPPRESSED) == 0
}

/// Classify a non-arrow handle into a static diagnostic reason string (zero alloc).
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

/// Observe and classify the active system cursor in a single `GetCursorInfo` call.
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

/// Emit a single-line `--debug` log entry for a rejected cursor handle (zero alloc).
pub fn log_rejected_cursor(stage: &str, obs: &CursorObservation) {
    dlog!(
        "cursor: rejected at {stage} class={:?} reason={} hCursor=0x{:X} flags=0x{:X}",
        obs.kind,
        obs.reason,
        obs.hcursor,
        obs.flags
    );
}

// ---------------------------------------------------------------------------
// RAII wrappers for GDI / cursor handles
// ---------------------------------------------------------------------------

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

struct OwnedCursor(HCURSOR);

impl Drop for OwnedCursor {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                DestroyCursor(self.0);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Cursor bitmap capture (color, AND-mask, monochrome + native hi-res .cur)
// ---------------------------------------------------------------------------

/// Capture the active cursor handle directly into a premultiplied-BGRA
/// [`CursorImage`]. Returns `None` if unreadable or completely transparent.
unsafe fn cursor_image_from_handle(hcursor: HCURSOR) -> Option<CursorImage> {
    if hcursor.is_null() {
        dlog!("cursor: null hCursor -> capture failed");
        return None;
    }
    let mut ii: ICONINFO = zeroed();
    if GetIconInfo(hcursor, &mut ii) == 0 {
        dlog!(
            "cursor: GetIconInfo(0x{:X}) failed: {}",
            hcursor as usize,
            io::Error::last_os_error()
        );
        return None;
    }
    let _guard = IconBitmaps {
        color: ii.hbmColor,
        mask: ii.hbmMask,
    };
    let img = snapshot_icon_info(&ii)?;
    if img.is_empty() {
        dlog!(
            "cursor: snapshot of hCursor=0x{:X} is empty (fully transparent)",
            hcursor as usize
        );
        return None;
    }
    dlog!(
        "cursor: captured hCursor=0x{:X} -> {}x{} hotspot=({},{})",
        hcursor as usize,
        img.width,
        img.height,
        img.hotspot_x,
        img.hotspot_y
    );
    Some(img)
}

/// Pure selector for a multi-frame `.cur` directory header: returns the best
/// square frame strictly larger than `orig_w` (capped at `<= 256`), preferring
/// the smallest frame `>= desired_w`, or the largest available frame `> orig_w`.
fn pick_best_cur_frame(bytes: &[u8], orig_w: u32, desired_w: u32) -> Option<(u32, u32)> {
    if bytes.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    let kind = u16::from_le_bytes([bytes[2], bytes[3]]);
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    if reserved != 0 || kind != 2 || count == 0 {
        return None;
    }
    let dir_end = 6usize.checked_add(count.checked_mul(16)?)?;
    if bytes.len() < dir_end {
        return None;
    }
    let mut best_ge: Option<u32> = None;
    let mut best_lt: Option<u32> = None;
    for i in 0..count {
        let e = &bytes[6 + i * 16..6 + (i + 1) * 16];
        let w = if e[0] == 0 { 256 } else { e[0] as u32 };
        let h = if e[1] == 0 { 256 } else { e[1] as u32 };
        if w != h || w <= orig_w || w > 256 {
            continue;
        }
        if w >= desired_w {
            best_ge = Some(best_ge.map_or(w, |cur| cur.min(w)));
        } else {
            best_lt = Some(best_lt.map_or(w, |cur| cur.max(w)));
        }
    }
    best_ge.or(best_lt).map(|s| (s, s))
}

/// Read-only lookup of the active scheme's arrow `.cur` file path from HKCU.
fn active_arrow_cur_path() -> Option<String> {
    let mut buf = [0u16; 520];
    let mut size = (buf.len() * size_of::<u16>()) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\Cursors"),
            w!("Arrow"),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr() as *mut c_void,
            &mut size,
        )
    };
    if status != ERROR_SUCCESS || size < size_of::<u16>() as u32 {
        return None;
    }
    let u16_len = (size as usize / 2).min(buf.len());
    let end = buf[..u16_len]
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(u16_len);
    if end == 0 {
        return None;
    }
    Some(OsString::from_wide(&buf[..end]).to_string_lossy().into_owned())
}

/// If the live arrow cursor comes from a multi-frame `.cur` file with a
/// strictly larger native frame than `orig_w`, load and snapshot that native
/// frame (zero GDI pre-blur, read-only).
unsafe fn try_capture_hires_arrow(
    hcursor: HCURSOR,
    orig_w: u32,
    desired_w: u32,
) -> Option<CursorImage> {
    if desired_w <= orig_w || hcursor != LoadCursorW(null_mut(), IDC_ARROW) {
        return None;
    }
    let path = active_arrow_cur_path()?;
    let file = File::open(&path).ok()?;
    let mut header = Vec::new();
    file.take(MAX_CUR_HEADER_BYTES).read_to_end(&mut header).ok()?;
    let (bw, bh) = pick_best_cur_frame(&header, orig_w, desired_w)?;

    let wide_path: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = LoadImageW(
        null_mut(),
        wide_path.as_ptr(),
        IMAGE_CURSOR,
        bw as i32,
        bh as i32,
        LR_LOADFROMFILE,
    ) as HCURSOR;
    if handle.is_null() {
        return None;
    }
    let owned = OwnedCursor(handle);
    let img = cursor_image_from_handle(owned.0)?;
    dlog!(
        "cursor: upgraded IDC_ARROW to native .cur frame {}x{} (from {orig_w}px, desired {desired_w}px)",
        img.width,
        img.height
    );
    Some(img)
}

/// Extract a bitmap snapshot from `ICONINFO`-owned GDI bitmaps. Supports color
/// (32bpp alpha, 24bpp/indexed/zero-alpha AND-mask) and 1bpp monochrome
/// (AND+XOR) cursors natively.
unsafe fn snapshot_icon_info(ii: &ICONINFO) -> Option<CursorImage> {
    if ii.hbmColor.is_null() {
        return snapshot_monochrome_icon_info(ii);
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
    if w <= 0 || h <= 0 || w > 512 || h > 512 || bpp == 0 {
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

unsafe fn snapshot_monochrome_icon_info(ii: &ICONINFO) -> Option<CursorImage> {
    if ii.hbmMask.is_null() {
        return None;
    }
    let mut bm: BITMAP = zeroed();
    if GetObjectW(
        ii.hbmMask as HGDIOBJ,
        size_of::<BITMAP>() as i32,
        &mut bm as *mut BITMAP as *mut c_void,
    ) == 0
    {
        dlog!(
            "cursor: GetObjectW(hbmMask) failed: {}",
            io::Error::last_os_error()
        );
        return None;
    }
    let (w, raw_h) = (bm.bmWidth, bm.bmHeight);
    if w <= 0 || raw_h < 2 || raw_h % 2 != 0 || w > 512 || raw_h > 1024 {
        dlog!("cursor: unsupported monochrome mask {w}x{raw_h}");
        return None;
    }
    let (w, h) = (w as u32, (raw_h / 2) as u32);
    let hdc = match ScreenDc::acquire() {
        Ok(dc) => dc,
        Err(err) => {
            dlog!("cursor: GetDC(NULL) failed: {err}");
            return None;
        }
    };
    let full = read_and_mask(hdc.0, ii.hbmMask, w, h * 2)?;
    let count = (w * h) as usize;
    build_monochrome_cursor_bitmap(
        w,
        h,
        ii.xHotspot as i32,
        ii.yHotspot as i32,
        &full[..count],
        &full[count..],
    )
}

/// Pure conversion of a 1bpp monochrome cursor (AND + XOR masks) to
/// premultiplied BGRA. Inverted pixels (`AND=1, XOR=1`) render as opaque white
/// on layered windows where screen XOR blending is unavailable.
fn build_monochrome_cursor_bitmap(
    w: u32,
    h: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    and_mask: &[bool],
    xor_mask: &[bool],
) -> Option<CursorImage> {
    let count = (w as usize).checked_mul(h as usize)?;
    if w == 0 || h == 0 || and_mask.len() < count || xor_mask.len() < count {
        return None;
    }
    let pixels: Vec<u32> = and_mask[..count]
        .iter()
        .zip(xor_mask[..count].iter())
        .map(|(&and_bit, &xor_bit)| match (and_bit, xor_bit) {
            (false, false) => 0xFF00_0000,
            (false, true) => 0xFFFF_FFFF,
            (true, false) => 0x0000_0000,
            (true, true) => 0xFFFF_FFFF,
        })
        .collect();
    Some(CursorImage {
        width: w,
        height: h,
        hotspot_x,
        hotspot_y,
        pixels,
    })
}

/// Windows treats a 32bpp cursor as alpha-blended only when at least one alpha
/// byte is non-zero; otherwise the 1bpp AND mask supplies transparency.
fn uses_alpha_channel(src_bpp: u16, raw: &[u32]) -> bool {
    src_bpp == 32 && raw.iter().any(|&p| (p >> 24) != 0)
}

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
    Some(CursorImage {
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
// Premultiplied-alpha clamped bicubic + area-average resamplers (zero alloc)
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
    let a_c = a.round().clamp(0.0, 255.0) as u32;
    let r_c = (r.round().clamp(0.0, 255.0) as u32).min(a_c);
    let g_c = (g.round().clamp(0.0, 255.0) as u32).min(a_c);
    let b_c = (b.round().clamp(0.0, 255.0) as u32).min(a_c);
    (a_c << 24) | (r_c << 16) | (g_c << 8) | b_c
}

/// Catmull-Rom cubic interpolation weights for fractional offset `t ∈ [0, 1]`.
#[inline]
fn catmull_rom_weights(t: f32) -> [f32; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    [
        -0.5 * t + t2 - 0.5 * t3,
        1.0 - 2.5 * t2 + 1.5 * t3,
        0.5 * t + 2.0 * t2 - 1.5 * t3,
        -0.5 * t2 + 0.5 * t3,
    ]
}

/// Premultiplied-alpha Catmull-Rom bicubic resample clamped to the inner 2x2
/// neighborhood bounds to prevent ringing/halos, writing directly into `dst`
/// at `(dst_off_x, dst_off_y)` with stride `dst_stride`. Zero heap allocs.
#[allow(clippy::too_many_arguments)]
fn resize_bicubic_into(
    src: &[u32],
    sw: u32,
    sh: u32,
    dst: &mut [u32],
    dst_stride: u32,
    dst_off_x: u32,
    dst_off_y: u32,
    dw: u32,
    dh: u32,
    eff_scale_x: f32,
    eff_scale_y: f32,
    sub_x: f32,
    sub_y: f32,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || eff_scale_x <= 0.0 || eff_scale_y <= 0.0 {
        return;
    }
    let stride = dst_stride as usize;
    let max_x = dst_off_x as usize + dw as usize;
    let max_y = dst_off_y as usize + dh as usize;
    if max_x > stride || dst.len() < (max_y - 1) * stride + max_x {
        return;
    }

    let sw_i = sw as i32;
    let sh_i = sh as i32;
    let sw_f = sw as f32;
    let sh_f = sh as f32;
    let inv_sx = 1.0 / eff_scale_x;
    let inv_sy = 1.0 / eff_scale_y;

    // Fast exact 1:1 copy when no scaling or subpixel shift is active.
    if sw == dw
        && sh == dh
        && (eff_scale_x - 1.0).abs() < 1e-4
        && (eff_scale_y - 1.0).abs() < 1e-4
        && sub_x.abs() < 1e-4
        && sub_y.abs() < 1e-4
        && src.len() >= (sw * sh) as usize
    {
        for y in 0..dh as usize {
            let s_off = y * sw as usize;
            let d_off = (dst_off_y as usize + y) * stride + dst_off_x as usize;
            dst[d_off..d_off + dw as usize].copy_from_slice(&src[s_off..s_off + dw as usize]);
        }
        return;
    }

    for y in 0..dh {
        let uy = y as f32 - sub_y;
        let fy = (uy + 0.5) * inv_sy - 0.5;
        let row_off = (dst_off_y + y) as usize * stride + dst_off_x as usize;
        if fy < -0.5 || fy > sh_f - 0.5 {
            dst[row_off..row_off + dw as usize].fill(0);
            continue;
        }
        let iy = fy.floor() as i32;
        let wy = catmull_rom_weights(fy - iy as f32);
        let ys = [
            (iy - 1).clamp(0, sh_i - 1) as usize,
            iy.clamp(0, sh_i - 1) as usize,
            (iy + 1).clamp(0, sh_i - 1) as usize,
            (iy + 2).clamp(0, sh_i - 1) as usize,
        ];

        for x in 0..dw {
            let ux = x as f32 - sub_x;
            let fx = (ux + 0.5) * inv_sx - 0.5;
            if fx < -0.5 || fx > sw_f - 0.5 {
                dst[row_off + x as usize] = 0;
                continue;
            }
            let ix = fx.floor() as i32;
            let wx = catmull_rom_weights(fx - ix as f32);
            let xs = [
                (ix - 1).clamp(0, sw_i - 1) as usize,
                ix.clamp(0, sw_i - 1) as usize,
                (ix + 1).clamp(0, sw_i - 1) as usize,
                (ix + 2).clamp(0, sw_i - 1) as usize,
            ];

            let mut acc = [0.0f32; 4];
            let mut min_c = [255.0f32; 4];
            let mut max_c = [0.0f32; 4];
            for (rj, &sy) in ys.iter().enumerate() {
                let wy_r = wy[rj];
                let s_row = sy * sw as usize;
                let mut row_acc = [0.0f32; 4];
                for (cj, &sx) in xs.iter().enumerate() {
                    let c = channels(src[s_row + sx]);
                    let w = wx[cj];
                    for k in 0..4 {
                        row_acc[k] += c[k] * w;
                    }
                    if (rj == 1 || rj == 2) && (cj == 1 || cj == 2) {
                        for k in 0..4 {
                            min_c[k] = min_c[k].min(c[k]);
                            max_c[k] = max_c[k].max(c[k]);
                        }
                    }
                }
                for k in 0..4 {
                    acc[k] += row_acc[k] * wy_r;
                }
            }
            // Clamp overshoot to the inner 2x2 neighborhood to eliminate ringing/halos.
            for k in 0..4 {
                acc[k] = acc[k].clamp(min_c[k], max_c[k]);
            }
            dst[row_off + x as usize] = pack(acc[0], acc[1], acc[2], acc[3]);
        }
    }
}

#[cfg(test)]
fn resize_bicubic(src: &[u32], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u32> {
    let mut out = vec![0u32; (dw * dh) as usize];
    resize_bicubic_into(
        src,
        sw,
        sh,
        &mut out,
        dw,
        0,
        0,
        dw,
        dh,
        dw as f32 / sw.max(1) as f32,
        dh as f32 / sh.max(1) as f32,
        0.0,
        0.0,
    );
    out
}

/// Area-average downscale of premultiplied pixels directly into `dst` (used
/// when a native high-res `.cur` frame is larger than the target size).
#[allow(clippy::too_many_arguments)]
fn resize_area_into(
    src: &[u32],
    sw: u32,
    sh: u32,
    dst: &mut [u32],
    dst_stride: u32,
    dst_off_x: u32,
    dst_off_y: u32,
    dw: u32,
    dh: u32,
    eff_scale_x: f32,
    eff_scale_y: f32,
    sub_x: f32,
    sub_y: f32,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || eff_scale_x <= 0.0 || eff_scale_y <= 0.0 {
        return;
    }
    let stride = dst_stride as usize;
    let max_x = dst_off_x as usize + dw as usize;
    let max_y = dst_off_y as usize + dh as usize;
    if max_x > stride || dst.len() < (max_y - 1) * stride + max_x {
        return;
    }
    let x_ratio = 1.0 / eff_scale_x;
    let y_ratio = 1.0 / eff_scale_y;
    let sw_f = sw as f32;
    let sh_f = sh as f32;

    for y in 0..dh {
        let sy0 = ((y as f32 - sub_y) * y_ratio).max(0.0);
        let sy1 = ((y as f32 + 1.0 - sub_y) * y_ratio).min(sh_f);
        let row_off = (dst_off_y + y) as usize * stride + dst_off_x as usize;
        if sy1 <= sy0 {
            dst[row_off..row_off + dw as usize].fill(0);
            continue;
        }
        let iy0 = sy0.floor() as u32;
        let iy1 = (sy1.ceil() as u32).min(sh);
        for x in 0..dw {
            let sx0 = ((x as f32 - sub_x) * x_ratio).max(0.0);
            let sx1 = ((x as f32 + 1.0 - sub_x) * x_ratio).min(sw_f);
            if sx1 <= sx0 {
                dst[row_off + x as usize] = 0;
                continue;
            }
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

#[cfg(test)]
fn resize_area(src: &[u32], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u32> {
    let mut out = vec![0u32; (dw * dh) as usize];
    resize_area_into(
        src,
        sw,
        sh,
        &mut out,
        dw,
        0,
        0,
        dw,
        dh,
        dw as f32 / sw.max(1) as f32,
        dh as f32 / sh.max(1) as f32,
        0.0,
        0.0,
    );
    out
}

// ---------------------------------------------------------------------------
// Opt-in alpha-derived drop shadow (zero per-frame heap alloc)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ShadowLayout {
    pad_l: u32,
    pad_t: u32,
    pad_r: u32,
    pad_b: u32,
    radius: u32,
    off_x: i32,
    off_y: i32,
}

impl ShadowLayout {
    fn for_scale(enabled: bool, scale: f32) -> Self {
        if !enabled {
            return Self::default();
        }
        let s = scale.max(1.0);
        let radius = ((1.8 * s).round() as u32).clamp(1, 14);
        let off_x = (0.4 * s).round() as i32;
        let off_y = (1.6 * s).round() as i32;
        Self {
            pad_l: radius + (-off_x).max(0) as u32,
            pad_t: radius + (-off_y).max(0) as u32,
            pad_r: radius + off_x.max(0) as u32,
            pad_b: radius + off_y.max(0) as u32,
            radius,
            off_x,
            off_y,
        }
    }
}

struct ShadowScratch {
    buf_a: Vec<u8>,
    buf_b: Vec<u8>,
}

impl ShadowScratch {
    fn empty() -> Self {
        Self {
            buf_a: Vec::new(),
            buf_b: Vec::new(),
        }
    }

    fn ensure_len(&mut self, len: usize) {
        if self.buf_a.len() < len {
            self.buf_a.resize(len, 0);
        }
        if self.buf_b.len() < len {
            self.buf_b.resize(len, 0);
        }
    }
}

fn box_blur_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, radius: usize) {
    let win = (radius * 2 + 1) as u32;
    let r = radius as i32;
    let w_i = w as i32;
    for y in 0..h {
        let row = y * w;
        let mut sum: u32 = 0;
        for dx in -r..=r {
            let sx = dx.clamp(0, w_i - 1) as usize;
            sum += src[row + sx] as u32;
        }
        dst[row] = (sum / win) as u8;
        for x in 1..w {
            let out_x = (x as i32 - r - 1).clamp(0, w_i - 1) as usize;
            let in_x = (x as i32 + r).clamp(0, w_i - 1) as usize;
            sum = sum - src[row + out_x] as u32 + src[row + in_x] as u32;
            dst[row + x] = (sum / win) as u8;
        }
    }
}

fn box_blur_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, radius: usize) {
    let win = (radius * 2 + 1) as u32;
    let r = radius as i32;
    let h_i = h as i32;
    for x in 0..w {
        let mut sum: u32 = 0;
        for dy in -r..=r {
            let sy = dy.clamp(0, h_i - 1) as usize;
            sum += src[sy * w + x] as u32;
        }
        dst[x] = (sum / win) as u8;
        for y in 1..h {
            let out_y = (y as i32 - r - 1).clamp(0, h_i - 1) as usize;
            let in_y = (y as i32 + r).clamp(0, h_i - 1) as usize;
            sum = sum - src[out_y * w + x] as u32 + src[in_y * w + x] as u32;
            dst[y * w + x] = (sum / win) as u8;
        }
    }
}

/// Composite a soft black drop shadow derived solely from the rendered
/// cursor's alpha channel behind `[cur_x..cur_x+cur_w, cur_y..cur_y+cur_h]`
/// inside `dst[0..frame_h, 0..frame_w]` (zero heap alloc).
#[allow(clippy::too_many_arguments)]
fn composite_alpha_drop_shadow(
    dst: &mut [u32],
    dst_stride: u32,
    frame_w: u32,
    frame_h: u32,
    cur_x: u32,
    cur_y: u32,
    cur_w: u32,
    cur_h: u32,
    layout: ShadowLayout,
    opacity: f32,
    scratch_a: &mut [u8],
    scratch_b: &mut [u8],
) {
    if layout.radius == 0 || frame_w == 0 || frame_h == 0 || opacity <= 0.0 {
        return;
    }
    let fw = frame_w as usize;
    let fh = frame_h as usize;
    let len = fw * fh;
    let stride = dst_stride as usize;
    if scratch_a.len() < len || scratch_b.len() < len {
        return;
    }

    let sa = &mut scratch_a[..len];
    let sb = &mut scratch_b[..len];
    sa.fill(0);

    // Seed shifted alpha map from the rendered cursor region.
    let fw_i = fw as i32;
    let fh_i = fh as i32;
    for y in 0..cur_h {
        let sy = (cur_y + y) as i32 + layout.off_y;
        if sy < 0 || sy >= fh_i {
            continue;
        }
        let d_row = (cur_y + y) as usize * stride;
        let s_row = sy as usize * fw;
        for x in 0..cur_w {
            let sx = (cur_x + x) as i32 + layout.off_x;
            if sx < 0 || sx >= fw_i {
                continue;
            }
            sa[s_row + sx as usize] = (dst[d_row + (cur_x + x) as usize] >> 24) as u8;
        }
    }

    // Two separable box-blur passes approximate a smooth Gaussian shadow.
    let r = (layout.radius as usize).max(1);
    box_blur_h(sa, sb, fw, fh, r);
    box_blur_v(sb, sa, fw, fh, r);
    box_blur_h(sa, sb, fw, fh, r);
    box_blur_v(sb, sa, fw, fh, r);

    // Composite premultiplied black shadow behind existing cursor pixels:
    // fg OVER (0, 0, 0, shadow_a) preserves fg RGB and keeps RGB <= out_a.
    let op = opacity.clamp(0.0, 1.0);
    let cx0 = cur_x as usize;
    let cy0 = cur_y as usize;
    let cx1 = (cur_x + cur_w) as usize;
    let cy1 = (cur_y + cur_h) as usize;
    for y in 0..fh {
        let d_row = y * stride;
        let s_row = y * fw;
        let in_y = y >= cy0 && y < cy1;
        for x in 0..fw {
            let sh_a = (sa[s_row + x] as f32 * op).round() as u32;
            if in_y && x >= cx0 && x < cx1 {
                let fg = dst[d_row + x];
                let fg_a = fg >> 24;
                let out_a = fg_a + (sh_a * (255 - fg_a) + 127) / 255;
                dst[d_row + x] = (out_a << 24) | (fg & 0x00FF_FFFF);
            } else {
                dst[d_row + x] = sh_a << 24;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Apple-like timeline: 150 ms grow / 600 ms velocity-aware hold / 280 ms shrink
// + smooth mid-shrink re-inflation
// ---------------------------------------------------------------------------

/// Snappy cubic ease-out on `[0, 1]`: fast initial pop, smooth cushion to peak.
#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Calm critically damped (`ζ = 1.0`, `ω = 6.0`) spring ease on `[0, 1]`:
/// starts with zero velocity, glides smoothly back to rest with zero overshoot.
#[inline]
fn shrink_spring_ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }
    let x = SHRINK_SPRING_OMEGA * t;
    let raw = 1.0 - (1.0 + x) * (-x).exp();
    let end = 1.0 - (1.0 + SHRINK_SPRING_OMEGA) * (-SHRINK_SPRING_OMEGA).exp();
    (raw / end).clamp(0.0, 1.0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopConfig {
    pub max_scale: f32,
    pub grow_ms: f32,
    pub hold_ms: f32,
    pub shrink_ms: f32,
    pub drop_shadow: bool,
    /// Minimum raw motion speed (counts/sec) that refreshes the hold countdown.
    pub hold_refresh_velocity: f32,
}

impl Default for PopConfig {
    fn default() -> Self {
        Self {
            max_scale: 3.5,
            grow_ms: DEFAULT_GROW_MS,
            hold_ms: DEFAULT_HOLD_MS,
            shrink_ms: DEFAULT_SHRINK_MS,
            drop_shadow: false,
            hold_refresh_velocity: 390.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PopPhase {
    Grow {
        start_scale: f32,
        duration_ms: f32,
        elapsed_ms: f32,
    },
    Hold {
        remaining_ms: f32,
    },
    Shrink {
        elapsed_ms: f32,
    },
    Done,
}

/// Stateful, pure, zero-allocation animation timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopTimeline {
    max_scale: f32,
    grow_ms: f32,
    hold_ms: f32,
    shrink_ms: f32,
    hold_refresh_velocity: f32,
    phase: PopPhase,
    current_scale: f32,
    energy_window_start_ms: Option<u64>,
    energy_dist: f32,
}

impl PopTimeline {
    pub fn new(
        max_scale: f32,
        grow_ms: f32,
        hold_ms: f32,
        shrink_ms: f32,
        hold_refresh_velocity: f32,
    ) -> Self {
        let max_scale = if max_scale.is_finite() {
            max_scale.clamp(1.0, 8.0)
        } else {
            3.5
        };
        let grow_ms = grow_ms.max(1.0);
        let hold_ms = hold_ms.max(0.0);
        let shrink_ms = shrink_ms.max(1.0);
        let hold_refresh_velocity = hold_refresh_velocity.max(50.0);
        Self {
            max_scale,
            grow_ms,
            hold_ms,
            shrink_ms,
            hold_refresh_velocity,
            phase: PopPhase::Grow {
                start_scale: 1.0,
                duration_ms: grow_ms,
                elapsed_ms: 0.0,
            },
            current_scale: 1.0,
            energy_window_start_ms: None,
            energy_dist: 0.0,
        }
    }

    pub fn is_shrinking(&self) -> bool {
        matches!(self.phase, PopPhase::Shrink { .. })
    }

    #[cfg(test)]
    pub fn is_done(&self) -> bool {
        matches!(self.phase, PopPhase::Done)
    }

    #[cfg(test)]
    pub fn phase(&self) -> PopPhase {
        self.phase
    }

    /// Advance the timeline by `dt_ms` (carrying overflow across phase boundaries).
    pub fn advance(&mut self, dt_ms: f32) -> Option<f32> {
        let mut remain = if dt_ms.is_finite() && dt_ms > 0.0 {
            dt_ms
        } else {
            0.0
        };
        loop {
            match self.phase {
                PopPhase::Grow {
                    start_scale,
                    duration_ms,
                    elapsed_ms,
                } => {
                    let next = elapsed_ms + remain;
                    if next < duration_ms {
                        let t = (next / duration_ms).clamp(0.0, 1.0);
                        self.current_scale = start_scale + (self.max_scale - start_scale) * ease_out_cubic(t);
                        self.phase = PopPhase::Grow {
                            start_scale,
                            duration_ms,
                            elapsed_ms: next,
                        };
                        return Some(self.current_scale);
                    }
                    remain = next - duration_ms;
                    self.current_scale = self.max_scale;
                    if self.hold_ms > 0.0 {
                        self.phase = PopPhase::Hold {
                            remaining_ms: self.hold_ms,
                        };
                        if remain == 0.0 {
                            return Some(self.current_scale);
                        }
                    } else {
                        self.phase = PopPhase::Shrink { elapsed_ms: 0.0 };
                    }
                }
                PopPhase::Hold { remaining_ms } => {
                    if remain < remaining_ms {
                        self.current_scale = self.max_scale;
                        self.phase = PopPhase::Hold {
                            remaining_ms: remaining_ms - remain,
                        };
                        return Some(self.current_scale);
                    }
                    remain -= remaining_ms;
                    self.phase = PopPhase::Shrink { elapsed_ms: 0.0 };
                }
                PopPhase::Shrink { elapsed_ms } => {
                    let next = elapsed_ms + remain;
                    if next < self.shrink_ms {
                        let t = (next / self.shrink_ms).clamp(0.0, 1.0);
                        self.current_scale =
                            self.max_scale - (self.max_scale - 1.0) * shrink_spring_ease(t);
                        self.phase = PopPhase::Shrink { elapsed_ms: next };
                        return Some(self.current_scale);
                    }
                    self.current_scale = 1.0;
                    self.phase = PopPhase::Done;
                    return None;
                }
                PopPhase::Done => return None,
            }
        }
    }

    /// Refresh the hold countdown if the observed speed reflects continued shake energy.
    pub fn notify_motion_speed(&mut self, speed_cps: f32) {
        if speed_cps >= self.hold_refresh_velocity {
            if let PopPhase::Hold { remaining_ms } = &mut self.phase {
                *remaining_ms = self.hold_ms;
            }
        }
    }

    /// Accumulate a raw mouse delta over a ~25 ms energy window and refresh the
    /// hold timer when active hand speed exceeds `hold_refresh_velocity`.
    pub fn notify_raw_delta(&mut self, dx: f32, dy: f32, t_ms: u64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let step = (dx * dx + dy * dy).sqrt();
        if step <= 0.0 {
            return;
        }
        let start = match self.energy_window_start_ms {
            Some(s) if t_ms >= s && t_ms.saturating_sub(s) <= 80 => s,
            _ => {
                self.energy_window_start_ms = Some(t_ms);
                self.energy_dist = 0.0;
                t_ms
            }
        };
        self.energy_dist += step;
        let win_ms = t_ms.saturating_sub(start);
        if win_ms >= 25 || self.energy_dist * 1000.0 / 25.0 >= self.hold_refresh_velocity {
            let speed = self.energy_dist * 1000.0 / win_ms.max(10) as f32;
            self.notify_motion_speed(speed);
            self.energy_window_start_ms = Some(t_ms);
            self.energy_dist = 0.0;
        }
    }

    /// Smoothly re-inflate back toward `max_scale` from the current scale if
    /// shrinking (or refresh the hold timer if holding). Never snaps to 1.0x.
    pub fn reinflate(&mut self) -> bool {
        match self.phase {
            PopPhase::Shrink { .. } => {
                let s = self.current_scale.clamp(1.0, self.max_scale);
                let span = (self.max_scale - 1.0).max(1e-4);
                let frac = ((s - 1.0) / span).clamp(0.0, 1.0);
                if frac >= 0.995 {
                    self.current_scale = self.max_scale;
                    self.phase = PopPhase::Hold {
                        remaining_ms: self.hold_ms,
                    };
                } else {
                    self.phase = PopPhase::Grow {
                        start_scale: s,
                        duration_ms: (self.grow_ms * (1.0 - frac)).max(25.0),
                        elapsed_ms: 0.0,
                    };
                }
                true
            }
            PopPhase::Hold { remaining_ms } => {
                self.phase = PopPhase::Hold {
                    remaining_ms: remaining_ms.max(self.hold_ms),
                };
                true
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Frame pacing (DwmFlush when available, high-res Instant fallback)
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Subpixel hotspot alignment & DPI scaling
// ---------------------------------------------------------------------------

/// Scale base dimensions and hotspot when a monitor's effective DPI differs
/// from the system DPI used to capture the cursor bitmap.
fn scaled_base_for_dpi(
    base_w: u32,
    base_h: u32,
    hotspot_x: f32,
    hotspot_y: f32,
    system_dpi: u32,
    monitor_dpi: u32,
) -> (u32, u32, f32, f32) {
    if system_dpi == 0 || monitor_dpi == 0 || system_dpi == monitor_dpi {
        return (base_w.max(1), base_h.max(1), hotspot_x, hotspot_y);
    }
    let factor = monitor_dpi as f32 / system_dpi as f32;
    let sw = ((base_w as f32 * factor).round() as u32).max(1);
    let sh = ((base_h as f32 * factor).round() as u32).max(1);
    (sw, sh, (hotspot_x + 0.5) * factor - 0.5, (hotspot_y + 0.5) * factor - 0.5)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SubpixelPlacement {
    win_hx: i32,
    win_hy: i32,
    sub_x: f32,
    sub_y: f32,
    cur_w: u32,
    cur_h: u32,
    frame_w: u32,
    frame_h: u32,
}

fn compute_placement(
    base_w: u32,
    base_h: u32,
    hotspot_x: f32,
    hotspot_y: f32,
    scale: f32,
    shadow: ShadowLayout,
    cap_w: u32,
    cap_h: u32,
) -> SubpixelPlacement {
    let scaled_hx = (hotspot_x + 0.5) * scale - 0.5;
    let scaled_hy = (hotspot_y + 0.5) * scale - 0.5;
    let win_hx = scaled_hx.round() as i32;
    let win_hy = scaled_hy.round() as i32;
    let sub_x = win_hx as f32 - scaled_hx;
    let sub_y = win_hy as f32 - scaled_hy;
    let max_cur_w = cap_w.saturating_sub(shadow.pad_l + shadow.pad_r).max(1);
    let max_cur_h = cap_h.saturating_sub(shadow.pad_t + shadow.pad_b).max(1);
    let cur_w = ((base_w as f32 * scale).ceil() as u32 + 1)
        .max(1)
        .min(max_cur_w);
    let cur_h = ((base_h as f32 * scale).ceil() as u32 + 1)
        .max(1)
        .min(max_cur_h);
    let frame_w = (cur_w + shadow.pad_l + shadow.pad_r).min(cap_w);
    let frame_h = (cur_h + shadow.pad_t + shadow.pad_b).min(cap_h);
    SubpixelPlacement {
        win_hx,
        win_hy,
        sub_x,
        sub_y,
        cur_w,
        cur_h,
        frame_w,
        frame_h,
    }
}

fn overlay_origin_for(
    pt_x: i32,
    pt_y: i32,
    win_hx: i32,
    win_hy: i32,
    pad_l: u32,
    pad_t: u32,
) -> (i32, i32) {
    let ox = win_hx.saturating_add(pad_l as i32);
    let oy = win_hy.saturating_add(pad_t as i32);
    (pt_x.saturating_sub(ox), pt_y.saturating_sub(oy))
}

// ---------------------------------------------------------------------------
// Layered window + GDI resources
// ---------------------------------------------------------------------------

static OVERLAY_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
const HGDI_ERROR_VAL: HGDIOBJ = usize::MAX as HGDIOBJ;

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
                dlog!("overlay: CreateWindowExW failed (ex_style=0x{ex_style:X}): {err}");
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

    /// Render directly into the DIB section via `fill(dst, stride)`, sample the
    /// freshest `GetCursorPos()` immediately before `UpdateLayeredWindow` for
    /// zero-lag tracking, and present.
    #[allow(clippy::too_many_arguments)]
    fn render_and_present<F>(
        &mut self,
        w: u32,
        h: u32,
        fallback_pt: POINT,
        win_hx: i32,
        win_hy: i32,
        pad_l: u32,
        pad_t: u32,
        fill: F,
    ) -> io::Result<()>
    where
        F: FnOnce(&mut [u32], u32),
    {
        if w == 0 || h == 0 || w > self.cap_w || h > self.cap_h {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frame larger than DIB",
            ));
        }
        unsafe {
            let cap_len = (self.cap_w as usize) * (self.cap_h as usize);
            let dst = std::slice::from_raw_parts_mut(self.bits, cap_len);
            fill(dst, self.cap_w);

            // Re-sample cursor position right before compositing to eliminate
            // rendering-time lag during rapid wrist shakes.
            let live_pt = cursor_pos().unwrap_or(fallback_pt);
            let (dst_x, dst_y) = overlay_origin_for(live_pt.x, live_pt.y, win_hx, win_hy, pad_l, pad_t);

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

struct Source {
    pixels: Arc<Vec<u32>>,
    px_w: u32,
    px_h: u32,
    /// Logical 1.0x cursor size in the target monitor's physical pixels.
    base_w: u32,
    base_h: u32,
    /// Hotspot in logical 1.0x coordinates (`base_w × base_h` space).
    hotspot_x: f32,
    hotspot_y: f32,
}

fn build_source_dpi(
    base_image: &CursorImage,
    hi_image: Option<CursorImage>,
    max_scale: f32,
    drop_shadow: bool,
    system_dpi: u32,
    monitor_dpi: u32,
) -> (Source, u32, u32) {
    let (raw_w, raw_h) = base_image.base_size();
    let (raw_hx, raw_hy) = base_image.hotspot();
    let (base_w, base_h, base_hx, base_hy) = scaled_base_for_dpi(
        raw_w,
        raw_h,
        raw_hx as f32,
        raw_hy as f32,
        system_dpi,
        monitor_dpi,
    );

    let (pixels, px_w, px_h, hotspot_x, hotspot_y) = match hi_image {
        Some(hi) if hi.width > 0 && hi.height > 0 => {
            let hx = (hi.hotspot_x as f32 + 0.5) * (base_w as f32 / hi.width as f32) - 0.5;
            let hy = (hi.hotspot_y as f32 + 0.5) * (base_h as f32 / hi.height as f32) - 0.5;
            (Arc::new(hi.pixels), hi.width, hi.height, hx, hy)
        }
        _ => (
            Arc::new(base_image.pixels.clone()),
            base_image.width,
            base_image.height,
            base_hx,
            base_hy,
        ),
    };

    let max_shadow = ShadowLayout::for_scale(drop_shadow, max_scale);
    let cap_w = ((base_w as f32 * max_scale).ceil() as u32 + 1).max(1)
        + max_shadow.pad_l
        + max_shadow.pad_r;
    let cap_h = ((base_h as f32 * max_scale).ceil() as u32 + 1).max(1)
        + max_shadow.pad_t
        + max_shadow.pad_b;

    (
        Source {
            pixels,
            px_w,
            px_h,
            base_w,
            base_h,
            hotspot_x,
            hotspot_y,
        },
        cap_w,
        cap_h,
    )
}

unsafe fn capture_source_for_handle(
    hcursor: HCURSOR,
    max_scale: f32,
    drop_shadow: bool,
    system_dpi: u32,
    monitor_dpi: u32,
) -> Option<(Source, u32, u32)> {
    let base = cursor_image_from_handle(hcursor)?;
    let factor = if system_dpi > 0 && monitor_dpi > 0 {
        monitor_dpi as f32 / system_dpi as f32
    } else {
        1.0
    };
    let desired_w = ((base.width as f32 * factor * max_scale).ceil() as u32).clamp(1, 256);
    let hi = try_capture_hires_arrow(hcursor, base.width, desired_w);
    Some(build_source_dpi(
        &base,
        hi,
        max_scale,
        drop_shadow,
        system_dpi,
        monitor_dpi,
    ))
}

/// Reason `Animator::start` did not create an overlay.
pub enum StartError {
    /// Rejected by `arrow_only_pop` right before capture (already logged).
    Filtered,
    /// Active cursor bitmap could not be read or was completely transparent.
    CaptureFailed,
    /// Win32 window/GDI error during startup.
    Io(io::Error),
}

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
    shadow_scratch: ShadowScratch,
    max_scale: f32,
    drop_shadow: bool,
    timeline: PopTimeline,
    last_tick: Instant,
    pacer: FramePacer,
    monitor: HMONITOR,
    dpi: u32,
    system_dpi: u32,
    arrow_only_pop: bool,
    captured_hcursor: HCURSOR,
    window_hwnd: HWND,
    track_live_cursor: bool,
}

impl Animator {
    /// Atomically validate the active cursor, capture its live theme bitmap
    /// (never a hardcoded arrow), and spin up the overlay.
    pub fn start(
        pop: PopConfig,
        arrow_only_pop: bool,
        now_ms: u64,
    ) -> Result<Self, StartError> {
        dlog!(
            "overlay: Animator::start max_scale={} grow={}ms hold={}ms shrink={}ms shadow={} arrow_only={} now_ms={now_ms}",
            pop.max_scale,
            pop.grow_ms,
            pop.hold_ms,
            pop.shrink_ms,
            pop.drop_shadow,
            arrow_only_pop
        );
        let obs = observe_active_cursor();
        if !should_pop_cursor(arrow_only_pop, obs.kind) {
            log_rejected_cursor("start", &obs);
            return Err(StartError::Filtered);
        }
        if obs.raw_hcursor.is_null() {
            return Err(StartError::CaptureFailed);
        }

        let max_scale = if pop.max_scale.is_finite() {
            pop.max_scale.clamp(1.0, 8.0)
        } else {
            3.5
        };
        let system_dpi = unsafe { GetDpiForSystem() };
        let (monitor, dpi, window_hwnd) = match cursor_pos() {
            Ok(pt) => {
                let (m, d) = monitor_and_dpi_at(pt);
                let hwnd = unsafe { WindowFromPoint(pt) };
                (m, d, hwnd)
            }
            Err(e) => {
                dlog!("overlay: GetCursorPos at start failed: {e}");
                (null_mut(), 0, null_mut())
            }
        };

        let (source, cap_w, cap_h) = unsafe {
            capture_source_for_handle(obs.raw_hcursor, max_scale, pop.drop_shadow, system_dpi, dpi)
        }
        .ok_or(StartError::CaptureFailed)?;

        let overlay = match Overlay::new(cap_w, cap_h) {
            Ok(o) => o,
            Err(e) => {
                dlog!("overlay: Overlay::new({cap_w}x{cap_h}) failed: {e}");
                return Err(StartError::Io(e));
            }
        };
        let mut shadow_scratch = ShadowScratch::empty();
        if pop.drop_shadow {
            shadow_scratch.ensure_len((cap_w as usize) * (cap_h as usize));
        }

        let timeline = PopTimeline::new(
            max_scale,
            pop.grow_ms,
            pop.hold_ms,
            pop.shrink_ms,
            pop.hold_refresh_velocity,
        );
        let now = Instant::now();
        dlog!(
            "overlay: animator ready src={}x{} base={}x{} cap={cap_w}x{cap_h} hs=({:.2},{:.2}) scale={max_scale} shadow={} monitor=0x{:X} dpi={dpi} sys_dpi={system_dpi} hCursor=0x{:X} hwnd=0x{:X}",
            source.px_w,
            source.px_h,
            source.base_w,
            source.base_h,
            source.hotspot_x,
            source.hotspot_y,
            pop.drop_shadow,
            monitor as usize,
            obs.raw_hcursor as usize,
            window_hwnd as usize
        );
        Ok(Self {
            overlay,
            source,
            shadow_scratch,
            max_scale,
            drop_shadow: pop.drop_shadow,
            timeline,
            last_tick: now,
            pacer: FramePacer::new(),
            monitor,
            dpi,
            system_dpi,
            arrow_only_pop,
            captured_hcursor: obs.raw_hcursor,
            window_hwnd,
            track_live_cursor: true,
        })
    }

    pub fn notify_motion(&mut self, dx: f32, dy: f32, t_ms: u64) {
        self.timeline.notify_raw_delta(dx, dy, t_ms);
    }

    pub fn is_shrinking(&self) -> bool {
        self.timeline.is_shrinking()
    }

    pub fn reinflate(&mut self) -> bool {
        self.timeline.reinflate()
    }

    pub fn step(&mut self) -> bool {
        let now = Instant::now();
        let dt_ms = now.duration_since(self.last_tick).as_secs_f32() * 1000.0;
        self.last_tick = now;

        let Some(scale) = self.timeline.advance(dt_ms) else {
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
            dlog!("overlay: frame failed (scale {scale:.2}x): {e}");
        }
        true
    }

    pub fn wait_next_frame(&mut self) {
        self.pacer.wait_next_frame();
    }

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
                let Some((new_source, cap_w, cap_h)) = (unsafe {
                    capture_source_for_handle(
                        obs.raw_hcursor,
                        self.max_scale,
                        self.drop_shadow,
                        self.system_dpi,
                        new_dpi,
                    )
                }) else {
                    return !hcursor_changed;
                };
                if cap_w != self.overlay.cap_w || cap_h != self.overlay.cap_h {
                    match Overlay::new(cap_w, cap_h) {
                        Ok(o) => self.overlay = o,
                        Err(e) => {
                            dlog!("anim: rebase Overlay::new({cap_w}x{cap_h}) failed: {e}");
                            return !hcursor_changed;
                        }
                    }
                    if self.drop_shadow {
                        self.shadow_scratch
                            .ensure_len((cap_w as usize) * (cap_h as usize));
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
                true
            }
        }
    }

    fn render_at(&mut self, pt: POINT, scale: f32) -> io::Result<()> {
        let shadow = ShadowLayout::for_scale(self.drop_shadow, scale);
        let s = &self.source;
        let place = compute_placement(
            s.base_w,
            s.base_h,
            s.hotspot_x,
            s.hotspot_y,
            scale,
            shadow,
            self.overlay.cap_w,
            self.overlay.cap_h,
        );
        let eff_sx = (s.base_w as f32 * scale) / s.px_w.max(1) as f32;
        let eff_sy = (s.base_h as f32 * scale) / s.px_h.max(1) as f32;
        let src = s.pixels.as_slice();
        let (sw, sh) = (s.px_w, s.px_h);
        let use_area = eff_sx < 1.0 && eff_sy < 1.0;
        let drop_shadow = self.drop_shadow;
        let scratch = &mut self.shadow_scratch;

        self.overlay.render_and_present(
            place.frame_w,
            place.frame_h,
            pt,
            place.win_hx,
            place.win_hy,
            shadow.pad_l,
            shadow.pad_t,
            |dst, stride| {
                if drop_shadow && (shadow.pad_l > 0 || shadow.pad_t > 0) {
                    // Clear full frame rows before drawing padded cursor + shadow.
                    for y in 0..place.frame_h as usize {
                        let row = y * stride as usize;
                        dst[row..row + place.frame_w as usize].fill(0);
                    }
                }
                if use_area {
                    resize_area_into(
                        src,
                        sw,
                        sh,
                        dst,
                        stride,
                        shadow.pad_l,
                        shadow.pad_t,
                        place.cur_w,
                        place.cur_h,
                        eff_sx,
                        eff_sy,
                        place.sub_x,
                        place.sub_y,
                    );
                } else {
                    resize_bicubic_into(
                        src,
                        sw,
                        sh,
                        dst,
                        stride,
                        shadow.pad_l,
                        shadow.pad_t,
                        place.cur_w,
                        place.cur_h,
                        eff_sx,
                        eff_sy,
                        place.sub_x,
                        place.sub_y,
                    );
                }
                if drop_shadow {
                    composite_alpha_drop_shadow(
                        dst,
                        stride,
                        place.frame_w,
                        place.frame_h,
                        shadow.pad_l,
                        shadow.pad_t,
                        place.cur_w,
                        place.cur_h,
                        shadow,
                        DEFAULT_SHADOW_OPACITY,
                        &mut scratch.buf_a,
                        &mut scratch.buf_b,
                    );
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON};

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

    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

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
                fIcon: 0,
                xHotspot: hotspot.0,
                yHotspot: hotspot.1,
                hbmMask: mask_bmp,
                hbmColor: color_bmp,
            };
            let hicon = CreateIconIndirect(&ii);
            let err = io::Error::last_os_error();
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

    // ---- Apple-like timing, velocity-aware hold & mid-shrink re-inflation

    #[test]
    fn apple_like_timeline_grow_hold_shrink_curves() {
        assert_eq!(DEFAULT_GROW_MS, 150.0);
        assert_eq!(DEFAULT_HOLD_MS, 600.0);
        assert_eq!(DEFAULT_SHRINK_MS, 280.0);

        let max = 3.5f32;
        let mut tl = PopTimeline::new(max, DEFAULT_GROW_MS, DEFAULT_HOLD_MS, DEFAULT_SHRINK_MS, 390.0);

        // Grow: snappy cubic ease-out, monotonic, cushions into peak.
        let mut prev = 1.0;
        let mut t = 0.0;
        while t < DEFAULT_GROW_MS {
            let s = tl.advance(5.0).unwrap();
            assert!(s >= prev - 1e-6, "grow reversed at t={t}");
            if (t + 5.0 - 75.0).abs() < 0.1 {
                assert!(s > 1.0 + (max - 1.0) * 0.8, "cubic ease-out should be fast ({s})");
            }
            prev = s;
            t += 5.0;
        }
        assert!((prev - max).abs() < 1e-4, "must land at max_scale ({prev})");

        // Hold: steady at max_scale for 600 ms.
        for _ in 0..59 {
            let s = tl.advance(10.0).unwrap();
            assert!((s - max).abs() < 1e-5);
        }
        assert!((tl.advance(9.0).unwrap() - max).abs() < 1e-5);

        // Shrink: 280 ms calm critically damped glide back to 1.0x.
        let first_shrink = tl.advance(2.0).unwrap();
        assert!(max - first_shrink < (max - 1.0) * 0.01, "soft departure from hold");
        let mut prev = first_shrink;
        let mut shrunk = 1.0;
        while shrunk < DEFAULT_SHRINK_MS - 10.0 {
            let s = tl.advance(10.0).unwrap();
            assert!(s <= prev + 1e-5, "shrink must not bounce");
            assert!(s >= 1.0 - 1e-5, "shrink must not overshoot");
            prev = s;
            shrunk += 10.0;
        }
        assert!(prev < 1.05, "nearly settled near end ({prev})");
        assert!(tl.advance(20.0).is_none(), "finishes cleanly");
        assert!(tl.is_done());
    }

    #[test]
    fn velocity_aware_hold_refreshes_on_motion_and_drains_when_slow() {
        let mut tl = PopTimeline::new(3.5, 150.0, 600.0, 280.0, 400.0);
        assert!((tl.advance(150.0).unwrap() - 3.5).abs() < 1e-4);
        assert!((tl.advance(400.0).unwrap() - 3.5).abs() < 1e-4);
        // Active hand movement refreshes hold back to 600 ms.
        tl.notify_motion_speed(650.0);
        // Advance 450 ms (> remaining 200 ms without refresh) -> still holding!
        assert!((tl.advance(450.0).unwrap() - 3.5).abs() < 1e-4);
        assert!(!tl.is_shrinking());

        // Slow motion below threshold must NOT refresh the timer.
        tl.notify_motion_speed(150.0);
        // Remaining 150 ms drains and transitions cleanly into Shrink.
        let s = tl.advance(200.0).unwrap();
        assert!(tl.is_shrinking());
        assert!(s < 3.5);
    }

    #[test]
    fn mid_shrink_reinflation_grows_smoothly_from_current_scale_without_snapping() {
        let mut tl = PopTimeline::new(3.5, 150.0, 600.0, 280.0, 390.0);
        tl.advance(150.0); // grow
        tl.advance(600.0); // hold
        let mid_scale = tl.advance(100.0).unwrap(); // mid-shrink
        assert!(tl.is_shrinking());
        assert!(mid_scale > 1.2 && mid_scale < 3.3, "mid_scale={mid_scale}");

        assert!(tl.reinflate());
        match tl.phase() {
            PopPhase::Grow {
                start_scale,
                duration_ms,
                elapsed_ms,
            } => {
                assert!((start_scale - mid_scale).abs() < 1e-6);
                assert!(duration_ms < 150.0 && duration_ms >= 25.0);
                assert_eq!(elapsed_ms, 0.0);
            }
            other => panic!("expected Grow after reinflate, got {other:?}"),
        }

        // First step after reinflate never snaps back down to 1.0x.
        let s1 = tl.advance(5.0).unwrap();
        assert!(s1 >= mid_scale, "reinflate dropped from {mid_scale} to {s1}");
        // Reaches peak cleanly and re-enters hold.
        let peak = tl.advance(200.0).unwrap();
        assert!((peak - 3.5).abs() < 1e-4);
        assert!(matches!(tl.phase(), PopPhase::Hold { .. }));
    }

    // ---- Premultiplied bicubic resampling & clamping ----------------------

    #[test]
    fn bicubic_upscale_preserves_premultiplied_alpha_and_clamps_ringing() {
        // Solid semi-transparent color stays exact.
        let solid = pack(128.0, 100.0, 60.0, 30.0);
        let out_solid = resize_bicubic(&vec![solid; 16], 4, 4, 14, 14);
        for &px in &out_solid {
            assert_eq!(px, solid);
        }

        // High-contrast step edge (opaque white / opaque black / transparent):
        // clamped bicubic must produce zero ringing overshoot and preserve R,G,B <= A.
        let mut src = vec![0u32; 8 * 8];
        for y in 0..8 {
            for x in 0..4 {
                src[y * 8 + x] = if y < 4 { 0xFFFF_FFFF } else { 0xFF00_0000 };
            }
        }
        let mut dst = vec![0u32; 28 * 28];
        resize_bicubic_into(&src, 8, 8, &mut dst, 28, 0, 0, 28, 28, 3.5, 3.5, 0.0, 0.0);
        for &px in &dst {
            assert!(
                red(px) <= alpha(px) && green(px) <= alpha(px) && blue(px) <= alpha(px),
                "premultiplied invariant violated: {px:#010x}"
            );
        }
        // Far right transparent region stays completely transparent (zero bleed).
        for y in 0..28 {
            assert_eq!(dst[y * 28 + 27], 0, "unexpected bleed at row {y}");
        }
        // Reusing the same caller buffer writes cleanly with zero stale pixels.
        dst.fill(0xDEAD_BEEF);
        resize_bicubic_into(&src, 8, 8, &mut dst, 28, 0, 0, 28, 28, 3.5, 3.5, 0.0, 0.0);
        assert_eq!(dst[27], 0);
    }

    #[test]
    fn area_downscale_averages_premultiplied_pixels() {
        let src = vec![0xFFFF_FFFFu32, 0xFFFF_FFFF, 0, 0];
        let out = resize_area(&src, 2, 2, 1, 1);
        let p = out[0];
        assert_eq!((alpha(p), red(p), green(p), blue(p)), (128, 128, 128, 128));
    }

    // ---- Opt-in alpha-derived drop shadow ---------------------------------

    #[test]
    fn drop_shadow_passthrough_vs_alpha_derived_composite() {
        // Off: zero padding, zero overhead.
        let off = ShadowLayout::for_scale(false, 3.5);
        assert_eq!(off, ShadowLayout::default());

        // On: padded box around an arbitrary circular/square non-arrow silhouette.
        let layout = ShadowLayout::for_scale(true, 2.0);
        assert!(layout.pad_l > 0 && layout.pad_t > 0 && layout.pad_r > 0 && layout.pad_b > 0);
        let (cur_w, cur_h) = (10u32, 10u32);
        let fw = cur_w + layout.pad_l + layout.pad_r;
        let fh = cur_h + layout.pad_t + layout.pad_b;
        let mut dst = vec![0u32; (fw * fh) as usize];
        for y in 0..cur_h {
            for x in 0..cur_w {
                dst[(layout.pad_t + y) as usize * fw as usize + (layout.pad_l + x) as usize] =
                    0xFFFF_0000; // opaque red square
            }
        }
        let mut scratch = ShadowScratch::empty();
        scratch.ensure_len((fw * fh) as usize);
        composite_alpha_drop_shadow(
            &mut dst,
            fw,
            fw,
            fh,
            layout.pad_l,
            layout.pad_t,
            cur_w,
            cur_h,
            layout,
            0.34,
            &mut scratch.buf_a,
            &mut scratch.buf_b,
        );

        // Opaque cursor center stays pure opaque red.
        let center = dst[(layout.pad_t + 5) as usize * fw as usize + (layout.pad_l + 5) as usize];
        assert_eq!(center, 0xFFFF_0000);

        // Below the cursor (offset +y), a soft black shadow appears (RGB=0, A>0).
        let below = dst[(layout.pad_t + cur_h + 1) as usize * fw as usize + (layout.pad_l + 5) as usize];
        assert!(alpha(below) > 0, "expected shadow alpha below cursor");
        assert_eq!((red(below), green(below), blue(below)), (0, 0, 0));

        // Outer border stays clear (no hard clipping).
        assert_eq!(alpha(dst[0]), 0);
        for &px in &dst {
            assert!(red(px) <= alpha(px) && green(px) <= alpha(px) && blue(px) <= alpha(px));
        }
    }

    // ---- Subpixel hotspot invariance --------------------------------------

    #[test]
    fn subpixel_hotspot_invariance_across_scales_dpis_and_shadow() {
        for &sys_dpi in &[96u32, 120, 144] {
            for &mon_dpi in &[96u32, 144, 192] {
                let (bw, bh, hx, hy) = scaled_base_for_dpi(32, 32, 7.0, 3.0, sys_dpi, mon_dpi);
                for &scale in &[1.0f32, 1.75, 2.5, 3.5, 5.0] {
                    for &shadow_on in &[false, true] {
                        let sh = ShadowLayout::for_scale(shadow_on, scale);
                        let cap_w = ((bw as f32 * scale).ceil() as u32 + 1) + sh.pad_l + sh.pad_r;
                        let cap_h = ((bh as f32 * scale).ceil() as u32 + 1) + sh.pad_t + sh.pad_b;
                        let p = compute_placement(bw, bh, hx, hy, scale, sh, cap_w, cap_h);
                        assert!(p.sub_x >= -0.5001 && p.sub_x <= 0.5001);
                        assert!(p.sub_y >= -0.5001 && p.sub_y <= 0.5001);

                        // Mapped hotspot position in screen coords must equal live pointer (pt).
                        let (pt_x, pt_y) = (-1920 + 500, -1080 + 300);
                        let (dst_x, dst_y) =
                            overlay_origin_for(pt_x, pt_y, p.win_hx, p.win_hy, sh.pad_l, sh.pad_t);
                        let mapped_x = dst_x as f32 + sh.pad_l as f32 + (hx + 0.5) * scale - 0.5 + p.sub_x;
                        let mapped_y = dst_y as f32 + sh.pad_t as f32 + (hy + 0.5) * scale - 0.5 + p.sub_y;
                        assert!((mapped_x - pt_x as f32).abs() < 1e-3);
                        assert!((mapped_y - pt_y as f32).abs() < 1e-3);
                    }
                }
            }
        }
    }

    // ---- Cursor-agnostic capture, monochrome, .cur selector & filters -----

    #[test]
    fn custom_alpha_and_legacy_and_mask_cursors_capture_natively() {
        let (w, h) = (8u32, 8u32);
        let mut argb = vec![0u32; (w * h) as usize];
        argb[0] = 0xFFFF_0000;
        argb[1] = 0x8010_2030;
        let mask = vec![false; (w * h) as usize];
        let cur = custom_cursor(w, h, (2, 5), &argb, &mask);

        let img = unsafe { cursor_image_from_handle(cur.handle) }
            .expect("custom alpha cursor must capture natively");
        assert_eq!((img.width, img.height, img.hotspot_x, img.hotspot_y), (w, h, 2, 5));
        assert_eq!(img.pixels[0], premultiply(0xFFFF_0000));
        assert_eq!(img.pixels[1], premultiply(0x8010_2030));

        // 24bpp AND-mask cursor.
        let mut argb24 = vec![0u32; (w * h) as usize];
        argb24[0] = 0x00FF_0000;
        argb24[1] = 0x0000_FF00;
        let mut mask24 = vec![false; (w * h) as usize];
        mask24[0] = true;
        unsafe {
            let (color_dc, color_bmp) = make_color_dib_24(w, h, &argb24);
            let (mask_dc, mask_bmp) = make_mask_dib(w, h, &mask24);
            let ii = ICONINFO {
                fIcon: 0,
                xHotspot: 1,
                yHotspot: 3,
                hbmMask: mask_bmp,
                hbmColor: color_bmp,
            };
            let img24 = snapshot_icon_info(&ii).expect("24bpp AND-mask cursor must capture");
            DeleteObject(color_bmp);
            DeleteDC(color_dc);
            DeleteObject(mask_bmp);
            DeleteDC(mask_dc);
            assert_eq!(img24.pixels[0], 0);
            assert_eq!(img24.pixels[1], 0xFF00_FF00);
        }
    }

    #[test]
    fn monochrome_cursor_and_cur_frame_selection_are_cursor_agnostic() {
        let and_mask = [false, false, true, true];
        let xor_mask = [false, true, false, true];
        let img = build_monochrome_cursor_bitmap(2, 2, 0, 1, &and_mask, &xor_mask).unwrap();
        assert_eq!(
            img.pixels,
            vec![0xFF00_0000, 0xFFFF_FFFF, 0x0000_0000, 0xFFFF_FFFF]
        );

        // Build synthetic .cur header with 32, 64, and 128 px square entries.
        let mut hdr = vec![0u8, 0, 2, 0, 3, 0];
        for sz in [32u8, 64, 128] {
            hdr.extend_from_slice(&[sz, sz, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0, 54, 0, 0, 0]);
        }
        assert_eq!(pick_best_cur_frame(&hdr, 32, 96), Some((128, 128)));
        assert_eq!(pick_best_cur_frame(&hdr, 32, 60), Some((64, 64)));
        assert_eq!(pick_best_cur_frame(&hdr, 128, 256), None);

        // Single 32x32 frame never returns a GDI-upscaled size.
        let mut single = vec![0u8, 0, 2, 0, 1, 0];
        single.extend_from_slice(&[32, 32, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0, 22, 0, 0, 0]);
        assert_eq!(pick_best_cur_frame(&single, 32, 112), None);
    }

    #[test]
    fn empty_or_null_cursor_returns_none_with_no_hardcoded_arrow() {
        assert!(unsafe { cursor_image_from_handle(null_mut()) }.is_none());
        let empty = custom_cursor(8, 8, (0, 0), &[0u32; 64], &[false; 64]);
        assert!(unsafe { cursor_image_from_handle(empty.handle) }.is_none());
    }

    #[test]
    fn standard_arrow_handle_captures_active_theme_bitmap() {
        unsafe {
            let arrow = LoadCursorW(null_mut(), IDC_ARROW);
            assert!(!arrow.is_null());
            let img = cursor_image_from_handle(arrow).expect("live arrow must capture natively");
            assert!(!img.is_empty());
            assert!(img.width > 0 && img.height > 0);
        }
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
            let custom = custom_cursor(4, 4, (0, 0), &[0xFFFF_0000; 16], &[false; 16]);
            let ck = classify_cursor_handle(custom.handle, arrow, hand, ibeam);
            assert_eq!(ck, CursorKind::Other);
            assert_eq!(classify_non_arrow_reason(custom.handle, ck), "custom_or_other");
            assert!(!should_pop_cursor(true, ck));
            assert!(!is_cursor_visible(null_mut(), CURSOR_SHOWING));
            assert!(!is_cursor_visible(arrow, 0));
            assert!(!is_cursor_visible(arrow, CURSOR_SHOWING | CURSOR_SUPPRESSED));
            assert!(is_cursor_visible(arrow, CURSOR_SHOWING));
        }
    }

    #[test]
    fn cursor_transitions_during_active_pop_abort_or_rebase_without_stale_reuse() {
        assert_eq!(
            evaluate_transition(true, CursorKind::Arrow, 0xA, 0xA, false, false),
            TransitionAction::Keep
        );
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
        assert_eq!(
            evaluate_transition(false, CursorKind::Hand, 0xB, 0xA, false, false),
            TransitionAction::Rebase
        );
    }

    #[test]
    fn memory_footprint_does_not_grow_across_repeated_pop_cycles() {
        let src = vec![0xFF80_C0FFu32; 32 * 32];
        let sh = ShadowLayout::for_scale(true, 3.5);
        let cap_w = 113 + sh.pad_l + sh.pad_r;
        let cap_h = 113 + sh.pad_t + sh.pad_b;
        let run_cycle = || {
            let overlay = Overlay::new(cap_w, cap_h).expect("overlay DIB creation");
            let mut scratch = ShadowScratch::empty();
            scratch.ensure_len((cap_w as usize) * (cap_h as usize));
            unsafe {
                let dst = std::slice::from_raw_parts_mut(
                    overlay.bits,
                    (cap_w as usize) * (cap_h as usize),
                );
                resize_bicubic_into(
                    &src, 32, 32, dst, cap_w, sh.pad_l, sh.pad_t, 112, 112, 3.5, 3.5, 0.0, 0.0,
                );
                composite_alpha_drop_shadow(
                    dst,
                    cap_w,
                    cap_w,
                    cap_h,
                    sh.pad_l,
                    sh.pad_t,
                    112,
                    112,
                    sh,
                    DEFAULT_SHADOW_OPACITY,
                    &mut scratch.buf_a,
                    &mut scratch.buf_b,
                );
            }
            drop(overlay);
        };

        let before = process_memory_bytes().expect("K32GetProcessMemoryInfo");
        run_cycle();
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
