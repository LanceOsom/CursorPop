//! Temporary Win32 cursor overlay: capture and present a scaled copy of the
//! live active cursor in a click-through layered window that exists only while
//! the pop animation runs. Optionally hides the duplicate 1x system cursor via
//! [`crate::mag`] (`Magnification.dll` `MagShowSystemCursor`) with strict RAII
//! restoration and `DwmFlush()` frame-synced handoff.
//!
//! Pure animation state lives in [`crate::timeline`] and pure pixel/shadow/
//! placement math lives in [`crate::imaging`]. This module owns only Win32
//! cursor observation/capture, GDI DIB/layered-window presentation, `DwmFlush`
//! frame pacing, and [`Animator`] orchestration.
//!
//! Safety: no `SetSystemCursor`, `SystemParametersInfoW`, `ShowCursor`,
//! `WH_MOUSE_LL`, or registry write is ever performed.

use std::cell::{Cell, RefCell};
use std::ffi::{c_void, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, SIZE,
    WPARAM,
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
    IMAGE_CURSOR, LR_LOADFROMFILE, LR_SHARED, OCR_NORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_DESTROY, WM_ENDSESSION, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::dlog;
use crate::imaging::{
    composite_alpha_drop_shadow, compute_placement, overlay_origin_for, premultiply,
    resize_area_into, resize_bicubic_into, scaled_base_for_dpi, ShadowLayout, ShadowScratch,
    DEFAULT_SHADOW_OPACITY,
};
use crate::timeline::{PhaseKind, PopConfig, PopTimeline};

/// Fallback pacing interval when DWM composition / `DwmFlush` is unavailable.
pub const FALLBACK_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
/// Minimum frame interval (250 Hz cap) applied only when `DwmFlush()` returns
/// non-blockingly (`< DWM_FAST_RETURN_THRESHOLD`), preventing busy-spin DWM
/// queue saturation on hybrid-GPU / VRR laptops.
const MIN_DWM_FRAME_INTERVAL: Duration = Duration::from_micros(4_000);
const DWM_FAST_RETURN_THRESHOLD: Duration = Duration::from_millis(2);
/// Maximum bytes read from a `.cur` file header when probing multi-frame packs.
const MAX_CUR_HEADER_BYTES: u64 = 4096;
/// Tear down the overlay cleanly if `GetCursorPos` or `UpdateLayeredWindow`
/// fails this many consecutive frames (prevents stranded overlays).
const MAX_CONSECUTIVE_RENDER_ERRORS: u32 = 5;
/// Hard monotonic wall-clock grace beyond `shrink_ms` before the watchdog
/// unconditionally terminates `Shrink`.
const SHRINK_WATCHDOG_GRACE_MS: f32 = 50.0;

// ---------------------------------------------------------------------------
// Cursor snapshot model & arrow_only_pop classification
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

/// Result of resolving which live `HCURSOR` handle to capture for a pop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorResolution {
    /// Cursor is hidden, null, or suppressed (or system arrow unavailable).
    Hidden,
    /// Capture this live OS cursor handle (`substituted == true` when
    /// `arrow_only_pop` replaced a visible non-arrow cursor with `IDC_ARROW`).
    Use {
        hcursor: HCURSOR,
        substituted: bool,
    },
}

/// Pure `arrow_only_pop` policy:
/// * Hidden / null cursors always return [`CursorResolution::Hidden`].
/// * When `arrow_only_pop = true` and a visible non-arrow cursor is active
///   (e.g., `IDC_IBEAM`, `IDC_HAND`), substitute the live system normal arrow
///   handle (`IDC_ARROW` / `OCR_NORMAL`) instead of rejecting or aborting.
/// * When `arrow_only_pop = false`, keep the active visible `HCURSOR`.
pub fn resolve_pop_cursor(
    arrow_only_pop: bool,
    kind: CursorKind,
    live_hcursor: HCURSOR,
    system_arrow: HCURSOR,
) -> CursorResolution {
    if kind == CursorKind::Unavailable || live_hcursor.is_null() {
        return CursorResolution::Hidden;
    }
    if arrow_only_pop && !kind.is_arrow() {
        if system_arrow.is_null() {
            return CursorResolution::Hidden;
        }
        CursorResolution::Use {
            hcursor: system_arrow,
            substituted: true,
        }
    } else {
        CursorResolution::Use {
            hcursor: live_hcursor,
            substituted: false,
        }
    }
}

/// Resolve the active system normal arrow cursor handle (`IDC_ARROW`, falling
/// back to `LoadImageW(OCR_NORMAL, LR_SHARED)`). Shared system handle — never
/// destroy.
unsafe fn system_arrow_handle() -> HCURSOR {
    let h = LoadCursorW(null_mut(), IDC_ARROW);
    if !h.is_null() {
        return h;
    }
    LoadImageW(
        null_mut(),
        OCR_NORMAL as usize as *const u16,
        IMAGE_CURSOR,
        0,
        0,
        LR_SHARED,
    ) as HCURSOR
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
    arrow_hcursor: HCURSOR,
}

impl CursorObservation {
    pub fn resolve(&self, arrow_only_pop: bool) -> CursorResolution {
        resolve_pop_cursor(
            arrow_only_pop,
            self.kind,
            self.raw_hcursor,
            self.arrow_hcursor,
        )
    }
}

#[inline]
pub fn is_cursor_visible_for(hcursor: HCURSOR, flags: u32, mag_hiding: bool) -> bool {
    if hcursor.is_null() || (flags & CURSOR_SUPPRESSED) != 0 {
        return false;
    }
    mag_hiding || (flags & CURSOR_SHOWING) != 0
}

#[cfg(test)]
#[inline]
fn is_cursor_visible(hcursor: HCURSOR, flags: u32) -> bool {
    is_cursor_visible_for(hcursor, flags, false)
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
///
/// Pass `mag_hiding = true` while our own `MagCursorGuard` is active so that if
/// any Windows build/driver clears `CURSOR_SHOWING` during `MagShowSystemCursor(FALSE)`,
/// we do not self-abort the pop (null handles and `CURSOR_SUPPRESSED` still abort).
pub fn observe_active_cursor_for(mag_hiding: bool) -> CursorObservation {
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
                arrow_hcursor: null_mut(),
            };
        }
        if !is_cursor_visible_for(ci.hCursor, ci.flags, mag_hiding) {
            return CursorObservation {
                kind: CursorKind::Unavailable,
                reason: "hidden_or_null",
                hcursor: ci.hCursor as usize,
                flags: ci.flags,
                pos: (ci.ptScreenPos.x, ci.ptScreenPos.y),
                raw_hcursor: null_mut(),
                arrow_hcursor: null_mut(),
            };
        }
        let arrow = system_arrow_handle();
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
            arrow_hcursor: arrow,
        }
    }
}

/// Observe and classify the active system cursor strictly requiring `CURSOR_SHOWING`.
pub fn observe_active_cursor() -> CursorObservation {
    observe_active_cursor_for(false)
}

/// Emit a single-line `--debug` log entry for a rejected (hidden/null) cursor handle (zero alloc).
pub fn log_rejected_cursor(stage: &str, obs: &CursorObservation) {
    dlog!(
        "cursor: rejected at {stage} class={:?} reason={} hCursor=0x{:X} flags=0x{:X}",
        obs.kind,
        obs.reason,
        obs.hcursor,
        obs.flags
    );
}

/// Emit a single-line `--debug` log entry when substituting `IDC_ARROW` for a
/// visible non-arrow cursor handle (zero alloc).
pub fn log_substituted_cursor(stage: &str, obs: &CursorObservation, arrow: HCURSOR) {
    dlog!(
        "cursor: substituted IDC_ARROW=0x{:X} for {:?} ({}) hCursor=0x{:X} at {stage}",
        arrow as usize,
        obs.kind,
        obs.reason,
        obs.hcursor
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

// ---------------------------------------------------------------------------
// Frame pacing (DwmFlush when available, high-res Instant fallback)
// ---------------------------------------------------------------------------

fn dwm_spin_guard_sleep(dwm_elapsed: Duration, since_last_frame: Duration) -> Option<Duration> {
    if dwm_elapsed < DWM_FAST_RETURN_THRESHOLD && since_last_frame < MIN_DWM_FRAME_INTERVAL {
        Some(MIN_DWM_FRAME_INTERVAL - since_last_frame)
    } else {
        None
    }
}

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

    /// Run one `DwmFlush()` for zero-blink Magnification cursor handoff without
    /// sleeping or looping if DWM composition is unavailable or fails.
    pub fn flush_once_for_handoff(&mut self, stage: &str) -> bool {
        if !self.dwm_ok {
            return false;
        }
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
                return false;
            }
            dlog!("anim: pacing via DwmFlush (DWM composition enabled)");
        }
        let before = Instant::now();
        let hr = unsafe { DwmFlush() };
        let after = Instant::now();
        if hr >= 0 {
            let dwm_elapsed = after.saturating_duration_since(before);
            dlog!(
                "mag: DwmFlush({stage}) ok ({:.2} ms)",
                dwm_elapsed.as_secs_f32() * 1000.0
            );
            self.last_frame = Some(after);
            true
        } else {
            self.dwm_ok = false;
            dlog!(
                "mag: DwmFlush({stage}) failed (hr=0x{:08X}) - continuing without blocking",
                hr as u32
            );
            false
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
                let before = Instant::now();
                let hr = unsafe { DwmFlush() };
                let after = Instant::now();
                if hr >= 0 {
                    let dwm_elapsed = after.saturating_duration_since(before);
                    if dwm_elapsed > Duration::from_millis(100) {
                        dlog!(
                            "anim: slow DwmFlush ({:.1} ms)",
                            dwm_elapsed.as_secs_f32() * 1000.0
                        );
                    }
                    if let Some(prev) = self.last_frame {
                        if let Some(delay) =
                            dwm_spin_guard_sleep(dwm_elapsed, after.saturating_duration_since(prev))
                        {
                            std::thread::sleep(delay);
                        }
                    }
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
// Layered window + GDI resources
// ---------------------------------------------------------------------------

static OVERLAY_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
const HGDI_ERROR_VAL: HGDIOBJ = usize::MAX as HGDIOBJ;

thread_local! {
    static REBASING_OVERLAY: Cell<bool> = const { Cell::new(false) };
}

struct RebaseGuard;

impl Drop for RebaseGuard {
    fn drop(&mut self) {
        REBASING_OVERLAY.with(|r| r.set(false));
    }
}

unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DESTROY => {
            if !REBASING_OVERLAY.with(|r| r.get()) {
                crate::mag::emergency_restore("overlay WM_DESTROY");
            }
        }
        WM_ENDSESSION => {
            if wparam != 0 {
                crate::mag::emergency_unload("overlay WM_ENDSESSION");
            }
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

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
                    lpfnWndProc: Some(overlay_wndproc),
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

            let live_pt = cursor_pos().unwrap_or(fallback_pt);
            let (dst_x, dst_y) =
                overlay_origin_for(live_pt.x, live_pt.y, win_hx, win_hy, pad_l, pad_t);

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

    fn hide(&mut self) {
        if !self.hwnd.is_null() {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        self.shown = false;
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.hide();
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
    base_w: u32,
    base_h: u32,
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
    system_arrow: usize,
    captured_hcursor: usize,
    mon_changed: bool,
    dpi_changed: bool,
) -> TransitionAction {
    let CursorResolution::Use { hcursor, .. } = resolve_pop_cursor(
        arrow_only_pop,
        live_kind,
        live_hcursor as HCURSOR,
        system_arrow as HCURSOR,
    ) else {
        return TransitionAction::AbortFiltered;
    };
    let effective = hcursor as usize;
    if mon_changed || dpi_changed || (captured_hcursor != 0 && effective != captured_hcursor) {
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

fn is_valid_active_scale(scale: f32, phase: PhaseKind) -> bool {
    if !scale.is_finite() || scale < 1.0 || scale > 8.0 + 1e-3 {
        return false;
    }
    if phase == PhaseKind::Shrink && scale <= 1.0 + 1e-4 {
        return false;
    }
    true
}

/// A running pop animation. Exists only between trigger and settle.
pub struct Animator {
    mag_guard: crate::mag::MagCursorGuard,
    overlay: Overlay,
    source: Source,
    shadow_scratch: ShadowScratch,
    max_scale: f32,
    drop_shadow: bool,
    timeline: PopTimeline,
    pop_started_at: Instant,
    last_tick: Instant,
    shrink_started_at: Option<Instant>,
    consecutive_render_errors: u32,
    pacer: FramePacer,
    monitor: HMONITOR,
    dpi: u32,
    system_dpi: u32,
    arrow_only_pop: bool,
    captured_hcursor: HCURSOR,
    last_observed_hcursor: HCURSOR,
    window_hwnd: HWND,
    track_live_cursor: bool,
}

impl Animator {
    /// Atomically validate the active cursor, capture its live theme bitmap
    /// (never a hardcoded arrow — substituting the live system `IDC_ARROW` for
    /// visible non-arrow cursors when `arrow_only_pop = true`), and spin up
    /// the overlay.
    pub fn start(
        pop: PopConfig,
        arrow_only_pop: bool,
        hide_cursor_during_pop: bool,
        mag_session: Rc<RefCell<crate::mag::MagCursorSession>>,
        initial_velocity: f32,
        now_ms: u64,
    ) -> Result<Self, StartError> {
        dlog!(
            "overlay: Animator::start max_scale={} grow={}ms hold={}ms shrink={}ms shadow={} arrow_only={} hide_cursor={} vel={:.0} now_ms={now_ms}",
            pop.max_scale,
            pop.grow_ms,
            pop.hold_ms,
            pop.shrink_ms,
            pop.drop_shadow,
            arrow_only_pop,
            hide_cursor_during_pop,
            initial_velocity
        );
        // Strictly check CURSOR_SHOWING != 0 BEFORE hiding the system cursor.
        let obs = observe_active_cursor();
        let capture_hcursor = match obs.resolve(arrow_only_pop) {
            CursorResolution::Hidden => {
                log_rejected_cursor("start", &obs);
                return Err(StartError::Filtered);
            }
            CursorResolution::Use {
                hcursor,
                substituted,
            } => {
                if substituted {
                    log_substituted_cursor("start", &obs, hcursor);
                }
                hcursor
            }
        };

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
            capture_source_for_handle(capture_hcursor, max_scale, pop.drop_shadow, system_dpi, dpi)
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

        let timeline = PopTimeline::from_config(&pop, initial_velocity);
        dlog!(
            "overlay: trigger vel={:.0} -> target_scale={:.3}x (min={:.2}x max={:.2}x)",
            initial_velocity,
            timeline.target_scale(),
            pop.min_pop_scale,
            max_scale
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
            capture_hcursor as usize,
            window_hwnd as usize
        );
        let mut animator = Self {
            mag_guard: crate::mag::MagCursorGuard::new(mag_session),
            overlay,
            source,
            shadow_scratch,
            max_scale,
            drop_shadow: pop.drop_shadow,
            timeline,
            pop_started_at: now,
            last_tick: now,
            shrink_started_at: None,
            consecutive_render_errors: 0,
            pacer: FramePacer::new(),
            monitor,
            dpi,
            system_dpi,
            arrow_only_pop,
            captured_hcursor: capture_hcursor,
            last_observed_hcursor: obs.raw_hcursor,
            window_hwnd,
            track_live_cursor: true,
        };
        // Zero-blink start handoff: present frame 0 at exact 1.0x hotspot,
        // flush once so DWM commits it, then hide the real 1x system cursor.
        let start_pt = cursor_pos().unwrap_or(POINT {
            x: obs.pos.0,
            y: obs.pos.1,
        });
        animator.render_at(start_pt, 1.0).map_err(StartError::Io)?;
        if hide_cursor_during_pop && animator.mag_guard.preflight_hide(Instant::now()) {
            animator.pacer.flush_once_for_handoff("start_handoff");
            animator.mag_guard.hide(Instant::now());
        }
        let ready_now = Instant::now();
        animator.pop_started_at = ready_now;
        animator.last_tick = ready_now;
        Ok(animator)
    }

    pub fn is_hiding_system_cursor(&self) -> bool {
        self.mag_guard.is_hidden()
    }

    pub fn release_mag_cursor(&mut self) {
        self.mag_guard.restore("config_reload");
    }

    pub fn notify_motion(&mut self, dx: f32, dy: f32, t_ms: u64) {
        let upd = self.timeline.notify_raw_delta_detailed(dx, dy, t_ms);
        if upd.ratcheted {
            dlog!(
                "phase: ratchet vel={:.0} -> target_scale={:.3}x elapsed_ms={:.1} scale={:.3}x",
                upd.velocity,
                upd.target_scale,
                self.timeline.pop_elapsed_ms(),
                self.timeline.current_scale()
            );
        }
        if upd.hold_refreshed {
            dlog!(
                "phase: Hold refresh vel={:.0} elapsed_ms={:.1} scale={:.3}x target={:.3}x",
                upd.velocity,
                self.timeline.pop_elapsed_ms(),
                self.timeline.current_scale(),
                upd.target_scale
            );
        }
    }

    pub fn phase_kind(&self) -> PhaseKind {
        self.timeline.phase_kind()
    }

    pub fn can_reinflate(&self) -> bool {
        self.timeline.can_reinflate()
    }

    pub fn reinflate_with_velocity(&mut self, velocity: f32) -> bool {
        let ok = self.timeline.reinflate_with_velocity(velocity);
        if ok && !self.timeline.is_shrinking() {
            self.shrink_started_at = None;
            dlog!(
                "phase: Shrink -> Grow (reinflate) vel={:.0} target_scale={:.3}x elapsed_ms={:.1} scale={:.3}x",
                velocity,
                self.timeline.target_scale(),
                self.timeline.pop_elapsed_ms(),
                self.timeline.current_scale()
            );
        }
        ok
    }

    fn finish_and_hide(&mut self) -> bool {
        dlog!(
            "phase: Shrink -> Done elapsed_ms={:.1} scale=1.000x",
            self.timeline.pop_elapsed_ms()
        );
        self.timeline.force_done();
        if self.mag_guard.is_hidden() {
            // Zero-blank end handoff: restore real hardware cursor FIRST, flush
            // once so DWM composites it back at 1x, then hide the overlay.
            self.mag_guard.restore("pop_done");
            self.pacer.flush_once_for_handoff("end_handoff");
        }
        self.overlay.hide();
        false
    }

    fn abort_and_hide(&mut self, reason: &str) -> bool {
        dlog!(
            "phase: Watchdog/Error abort ({reason}) elapsed_ms={:.1} scale={:.3}x",
            self.timeline.pop_elapsed_ms(),
            self.timeline.current_scale()
        );
        self.timeline.force_done();
        self.mag_guard.restore(reason);
        self.overlay.hide();
        false
    }

    /// Advance and present one frame. Returns `false` when the animation is
    /// finished, aborted by `arrow_only_pop`, capped by the shrink/pop watchdog,
    /// or terminated after Win32 render failures — unconditionally hiding the
    /// layered window on every `false` return.
    pub fn step(&mut self) -> bool {
        let now = Instant::now();
        let raw_dt_ms = now.saturating_duration_since(self.last_tick).as_secs_f32() * 1000.0;
        let dt_ms = if raw_dt_ms.is_finite() && raw_dt_ms > 0.0 {
            raw_dt_ms
        } else {
            0.0
        };
        self.last_tick = now;

        let pop_wall_ms = now.saturating_duration_since(self.pop_started_at).as_secs_f32() * 1000.0;
        if !pop_wall_ms.is_finite() || pop_wall_ms >= self.timeline.max_pop_wall_ms() {
            return self.abort_and_hide("pop_wall_clock_cap");
        }

        let prev_phase = self.timeline.phase_kind();
        let Some(scale) = self.timeline.advance(dt_ms) else {
            return self.finish_and_hide();
        };
        let next_phase = self.timeline.phase_kind();
        if prev_phase != next_phase {
            match (prev_phase, next_phase) {
                (PhaseKind::Grow, PhaseKind::Hold) => dlog!(
                    "phase: Grow -> Hold elapsed_ms={:.1} scale={scale:.3}x",
                    self.timeline.pop_elapsed_ms()
                ),
                (PhaseKind::Hold, PhaseKind::Shrink) => dlog!(
                    "phase: Hold -> Shrink elapsed_ms={:.1} scale={scale:.3}x",
                    self.timeline.pop_elapsed_ms()
                ),
                (PhaseKind::Grow, PhaseKind::Shrink) => dlog!(
                    "phase: Grow -> Shrink elapsed_ms={:.1} scale={scale:.3}x",
                    self.timeline.pop_elapsed_ms()
                ),
                _ => dlog!(
                    "phase: {prev_phase:?} -> {next_phase:?} elapsed_ms={:.1} scale={scale:.3}x",
                    self.timeline.pop_elapsed_ms()
                ),
            }
        }

        if !is_valid_active_scale(scale, next_phase) {
            if next_phase == PhaseKind::Shrink && scale.is_finite() && scale >= 1.0 {
                return self.finish_and_hide();
            }
            return self.abort_and_hide("invalid_scale");
        }

        // Hard monotonic wall-clock watchdog: Shrink can never outlive shrink_ms.
        if next_phase == PhaseKind::Shrink {
            let started = *self.shrink_started_at.get_or_insert(now);
            let wall_ms = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
            if !wall_ms.is_finite() || wall_ms >= self.timeline.shrink_ms() + SHRINK_WATCHDOG_GRACE_MS
            {
                return self.abort_and_hide("shrink_watchdog");
            }
        } else {
            self.shrink_started_at = None;
        }

        let pt = match cursor_pos() {
            Ok(p) => p,
            Err(e) => {
                self.consecutive_render_errors += 1;
                dlog!(
                    "overlay: GetCursorPos failed ({}/{MAX_CONSECUTIVE_RENDER_ERRORS}): {e}",
                    self.consecutive_render_errors
                );
                if next_phase == PhaseKind::Shrink
                    || self.consecutive_render_errors >= MAX_CONSECUTIVE_RENDER_ERRORS
                {
                    return self.abort_and_hide("GetCursorPos");
                }
                return true;
            }
        };
        if self.track_live_cursor && !self.sync_live_cursor(pt) {
            return self.abort_and_hide("sync_live_cursor");
        }
        if let Err(e) = self.render_at(pt, scale) {
            self.consecutive_render_errors += 1;
            dlog!(
                "overlay: frame failed ({}/{MAX_CONSECUTIVE_RENDER_ERRORS}, scale {scale:.2}x): {e}",
                self.consecutive_render_errors
            );
            if next_phase == PhaseKind::Shrink
                || self.consecutive_render_errors >= MAX_CONSECUTIVE_RENDER_ERRORS
            {
                return self.abort_and_hide("UpdateLayeredWindow");
            }
            return true;
        }
        self.consecutive_render_errors = 0;
        true
    }

    pub fn wait_next_frame(&mut self) {
        self.pacer.wait_next_frame();
    }

    fn sync_live_cursor(&mut self, pt: POINT) -> bool {
        let obs = observe_active_cursor_for(self.mag_guard.is_hidden());
        let effective_hcursor = match obs.resolve(self.arrow_only_pop) {
            CursorResolution::Hidden => {
                log_rejected_cursor("active_transition", &obs);
                return false;
            }
            CursorResolution::Use {
                hcursor,
                substituted,
            } => {
                if substituted && obs.raw_hcursor != self.last_observed_hcursor {
                    log_substituted_cursor("active_transition", &obs, hcursor);
                }
                self.last_observed_hcursor = obs.raw_hcursor;
                hcursor
            }
        };
        let (hmon, dpi) = monitor_and_dpi_at(pt);
        let hwnd = unsafe { WindowFromPoint(pt) };
        let mon_changed = !hmon.is_null() && !self.monitor.is_null() && hmon != self.monitor;
        let dpi_changed = dpi != 0 && self.dpi != 0 && dpi != self.dpi;
        let action = evaluate_transition(
            self.arrow_only_pop,
            obs.kind,
            obs.raw_hcursor as usize,
            obs.arrow_hcursor as usize,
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
                let hcursor_changed = effective_hcursor != self.captured_hcursor;
                let hwnd_changed = hwnd != self.window_hwnd;
                dlog!(
                    "anim: mid-animation rebase (mon_changed={mon_changed} dpi={}->{new_dpi} hcursor_changed={hcursor_changed} hwnd_changed={hwnd_changed})",
                    self.dpi
                );
                let Some((new_source, cap_w, cap_h)) = (unsafe {
                    capture_source_for_handle(
                        effective_hcursor,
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
                        Ok(o) => {
                            REBASING_OVERLAY.with(|r| r.set(true));
                            let _rebase = RebaseGuard;
                            self.overlay = o;
                        }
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
                self.captured_hcursor = effective_hcursor;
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

impl Drop for Animator {
    fn drop(&mut self) {
        self.mag_guard.restore("animator_drop");
        self.overlay.hide();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon, HICON};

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

        let mut hdr = vec![0u8, 0, 2, 0, 3, 0];
        for sz in [32u8, 64, 128] {
            hdr.extend_from_slice(&[sz, sz, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0, 54, 0, 0, 0]);
        }
        assert_eq!(pick_best_cur_frame(&hdr, 32, 96), Some((128, 128)));
        assert_eq!(pick_best_cur_frame(&hdr, 32, 60), Some((64, 64)));
        assert_eq!(pick_best_cur_frame(&hdr, 128, 256), None);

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
    fn arrow_only_pop_substitutes_live_arrow_for_visible_non_arrows_and_rejects_hidden() {
        unsafe {
            let arrow = system_arrow_handle();
            assert!(!arrow.is_null());
            let hand = LoadCursorW(null_mut(), IDC_HAND);
            let ibeam = LoadCursorW(null_mut(), IDC_IBEAM);
            let cases = [
                (IDC_HAND, CursorKind::Hand, "hand"),
                (IDC_IBEAM, CursorKind::IBeam, "ibeam"),
                (IDC_WAIT, CursorKind::Other, "wait"),
                (IDC_APPSTARTING, CursorKind::Other, "appstarting"),
                (IDC_SIZEWE, CursorKind::Other, "resize"),
                (IDC_SIZENS, CursorKind::Other, "resize"),
                (IDC_SIZENWSE, CursorKind::Other, "resize"),
                (IDC_SIZENESW, CursorKind::Other, "resize"),
                (IDC_SIZEALL, CursorKind::Other, "resize"),
                (IDC_CROSS, CursorKind::Other, "crosshair"),
                (IDC_NO, CursorKind::Other, "no"),
                (IDC_UPARROW, CursorKind::Other, "uparrow"),
                (IDC_HELP, CursorKind::Other, "help"),
            ];
            for (idc, expected_kind, expected_reason) in cases {
                let h = LoadCursorW(null_mut(), idc);
                assert!(!h.is_null());
                let kind = classify_cursor_handle(h, arrow, hand, ibeam);
                assert_eq!(kind, expected_kind);
                assert_eq!(classify_non_arrow_reason(h, kind), expected_reason);
                // arrow_only_pop=true substitutes the live system arrow.
                assert_eq!(
                    resolve_pop_cursor(true, kind, h, arrow),
                    CursorResolution::Use {
                        hcursor: arrow,
                        substituted: true
                    }
                );
                // arrow_only_pop=false keeps the live non-arrow handle.
                assert_eq!(
                    resolve_pop_cursor(false, kind, h, arrow),
                    CursorResolution::Use {
                        hcursor: h,
                        substituted: false
                    }
                );
            }
            let custom = custom_cursor(4, 4, (0, 0), &[0xFFFF_0000; 16], &[false; 16]);
            let ck = classify_cursor_handle(custom.handle, arrow, hand, ibeam);
            assert_eq!(ck, CursorKind::Other);
            assert_eq!(classify_non_arrow_reason(custom.handle, ck), "custom_or_other");
            assert_eq!(
                resolve_pop_cursor(true, ck, custom.handle, arrow),
                CursorResolution::Use {
                    hcursor: arrow,
                    substituted: true
                }
            );
            assert_eq!(
                resolve_pop_cursor(false, ck, custom.handle, arrow),
                CursorResolution::Use {
                    hcursor: custom.handle,
                    substituted: false
                }
            );
            // Synthetic unknown/custom app HCURSOR handle behaves identically.
            let synthetic = 0xDEAD_BEEFusize as HCURSOR;
            let sk = classify_cursor_handle(synthetic, arrow, hand, ibeam);
            assert_eq!(sk, CursorKind::Other);
            assert_eq!(
                resolve_pop_cursor(true, sk, synthetic, arrow),
                CursorResolution::Use {
                    hcursor: arrow,
                    substituted: true
                }
            );
            assert_eq!(
                resolve_pop_cursor(false, sk, synthetic, arrow),
                CursorResolution::Use {
                    hcursor: synthetic,
                    substituted: false
                }
            );
            // Visible arrow uses itself without substitution.
            assert_eq!(
                resolve_pop_cursor(true, CursorKind::Arrow, arrow, arrow),
                CursorResolution::Use {
                    hcursor: arrow,
                    substituted: false
                }
            );
            // Hidden / null / suppressed always reject cleanly.
            assert_eq!(
                resolve_pop_cursor(true, CursorKind::Unavailable, null_mut(), arrow),
                CursorResolution::Hidden
            );
            assert_eq!(
                resolve_pop_cursor(false, CursorKind::Unavailable, arrow, arrow),
                CursorResolution::Hidden
            );
            assert_eq!(
                resolve_pop_cursor(true, CursorKind::IBeam, ibeam, null_mut()),
                CursorResolution::Hidden
            );
            assert!(!is_cursor_visible(null_mut(), CURSOR_SHOWING));
            assert!(!is_cursor_visible(arrow, 0));
            assert!(!is_cursor_visible(arrow, CURSOR_SHOWING | CURSOR_SUPPRESSED));
            assert!(is_cursor_visible(arrow, CURSOR_SHOWING));
        }
    }

    #[test]
    fn cursor_transitions_during_active_pop_abort_or_rebase_without_stale_reuse() {
        // Staying on arrow -> Keep.
        assert_eq!(
            evaluate_transition(true, CursorKind::Arrow, 0xA, 0xA, 0xA, false, false),
            TransitionAction::Keep
        );
        // Crossing Arrow -> Hand -> IBeam -> SizeWE -> synthetic custom -> Arrow
        // with arrow_only_pop=true stays on the resolved system arrow bitmap with
        // zero aborts, zero non-arrow swaps, and zero redundant GDI rebases.
        unsafe {
            let arrow = system_arrow_handle();
            let hand = LoadCursorW(null_mut(), IDC_HAND);
            let ibeam = LoadCursorW(null_mut(), IDC_IBEAM);
            let sizewe = LoadCursorW(null_mut(), IDC_SIZEWE);
            let synthetic = 0xDEAD_BEEFusize as HCURSOR;
            for h in [arrow, hand, ibeam, sizewe, synthetic, arrow] {
                let kind = classify_cursor_handle(h, arrow, hand, ibeam);
                assert_eq!(
                    evaluate_transition(
                        true,
                        kind,
                        h as usize,
                        arrow as usize,
                        arrow as usize,
                        false,
                        false
                    ),
                    TransitionAction::Keep
                );
            }
        }
        // Hidden/unavailable cursor always aborts regardless of arrow_only_pop.
        assert_eq!(
            evaluate_transition(true, CursorKind::Unavailable, 0, 0xA, 0xA, false, false),
            TransitionAction::AbortFiltered
        );
        assert_eq!(
            evaluate_transition(false, CursorKind::Unavailable, 0, 0xA, 0xA, false, false),
            TransitionAction::AbortFiltered
        );
        // Crossing monitor or DPI while over IBeam still rebases at the new DPI/monitor.
        assert_eq!(
            evaluate_transition(true, CursorKind::IBeam, 0xB, 0xA, 0xA, true, false),
            TransitionAction::Rebase
        );
        assert_eq!(
            evaluate_transition(true, CursorKind::IBeam, 0xB, 0xA, 0xA, false, true),
            TransitionAction::Rebase
        );
        // Changing arrow handle rebases to the new arrow handle.
        assert_eq!(
            evaluate_transition(true, CursorKind::Arrow, 0xC, 0xC, 0xA, false, false),
            TransitionAction::Rebase
        );
        // With arrow_only_pop=false, crossing to Hand rebases to Hand.
        assert_eq!(
            evaluate_transition(false, CursorKind::Hand, 0xB, 0xA, 0xA, false, false),
            TransitionAction::Rebase
        );
    }

    #[test]
    fn scale_validation_guards_non_finite_out_of_range_and_shrink_epsilon() {
        assert!(!is_valid_active_scale(f32::NAN, PhaseKind::Grow));
        assert!(!is_valid_active_scale(f32::INFINITY, PhaseKind::Shrink));
        assert!(!is_valid_active_scale(0.99, PhaseKind::Grow));
        assert!(!is_valid_active_scale(8.5, PhaseKind::Hold));
        assert!(is_valid_active_scale(1.0, PhaseKind::Grow));
        assert!(!is_valid_active_scale(1.0, PhaseKind::Shrink));
        assert!(!is_valid_active_scale(1.00005, PhaseKind::Shrink));
        assert!(is_valid_active_scale(1.01, PhaseKind::Shrink));
        assert!(is_valid_active_scale(3.5, PhaseKind::Hold));
    }

    #[test]
    fn dwm_spin_guard_caps_nonblocking_flush_without_delaying_real_vsync() {
        // Non-blocking DwmFlush (< 2 ms) returning too soon after previous frame sleeps remainder to 4 ms.
        assert_eq!(
            dwm_spin_guard_sleep(Duration::from_micros(300), Duration::from_micros(1_000)),
            Some(Duration::from_micros(3_000))
        );
        // Non-blocking DwmFlush already spaced >= 4 ms needs no extra sleep.
        assert_eq!(
            dwm_spin_guard_sleep(Duration::from_micros(300), Duration::from_micros(4_500)),
            None
        );
        // Real vsync wait (>= 2 ms, e.g. 240 Hz = 4.16 ms or 60 Hz = 16.6 ms) never adds sleep.
        assert_eq!(
            dwm_spin_guard_sleep(Duration::from_millis(4), Duration::from_micros(1_500)),
            None
        );
        assert_eq!(
            dwm_spin_guard_sleep(Duration::from_millis(16), Duration::from_millis(16)),
            None
        );
    }

    #[test]
    fn overlay_hide_and_drop_succeeds_cleanly() {
        let mut overlay = Overlay::new(16, 16).expect("overlay creation");
        overlay.shown = true;
        overlay.hide();
        assert!(!overlay.shown);
        drop(overlay);
    }

    #[test]
    fn mid_pop_mag_hiding_prevents_self_abort_when_cursor_showing_clears() {
        let arrow = unsafe { system_arrow_handle() };
        assert!(!arrow.is_null());
        // Before pop (mag_hiding=false), cleared CURSOR_SHOWING still rejects.
        assert!(!is_cursor_visible_for(arrow, 0, false));
        // During active Mag hiding, cleared CURSOR_SHOWING must NOT self-abort.
        assert!(is_cursor_visible_for(arrow, 0, true));
        assert!(is_cursor_visible_for(arrow, CURSOR_SHOWING, true));
        // Touch/pen suppression and null handles still abort even while hiding.
        assert!(!is_cursor_visible_for(arrow, CURSOR_SUPPRESSED, true));
        assert!(!is_cursor_visible_for(
            arrow,
            CURSOR_SHOWING | CURSOR_SUPPRESSED,
            true
        ));
        assert!(!is_cursor_visible_for(null_mut(), CURSOR_SHOWING, true));
        assert!(!is_cursor_visible_for(null_mut(), 0, true));
    }

    #[test]
    fn memory_footprint_does_not_grow_across_repeated_pop_cycles() {
        let src = vec![0xFF80_C0FFu32; 32 * 32];
        let sh = ShadowLayout::for_scale(true, 3.5);
        let cap_w = 113 + sh.pad_l + sh.pad_r;
        let cap_h = 113 + sh.pad_t + sh.pad_b;
        let mag_session = crate::mag::MagCursorSession::new_shared();
        let run_cycle = || {
            let mut guard = crate::mag::MagCursorGuard::new(Rc::clone(&mag_session));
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
            let _ = guard.hide(Instant::now());
            guard.restore("mem_bench");
            drop(guard);
            drop(overlay);
        };

        let before_idle = process_memory_bytes().expect("K32GetProcessMemoryInfo");
        run_cycle();
        let after_warmup = process_memory_bytes().expect("K32GetProcessMemoryInfo");
        for _ in 0..20 {
            run_cycle();
        }
        let after_20 = process_memory_bytes().expect("K32GetProcessMemoryInfo");
        let mag_loaded = mag_session.borrow().is_loaded();
        mag_session.borrow_mut().unload();
        let after_unload = process_memory_bytes().expect("K32GetProcessMemoryInfo");
        let lazy_load_delta = after_warmup.0 as isize - before_idle.0 as isize;
        let growth = after_20.0.saturating_sub(after_warmup.0);
        println!(
            "[mem-bench] mag_loaded={mag_loaded} before_idle=(priv={} ws={}) after_warmup=(priv={} ws={}) lazy_load_delta={}B after_20=(priv={} ws={}) after_unload=(priv={} ws={}) post_warmup_priv_growth={}B",
            before_idle.0,
            before_idle.1,
            after_warmup.0,
            after_warmup.1,
            lazy_load_delta,
            after_20.0,
            after_20.1,
            after_unload.0,
            after_unload.1,
            growth
        );
        assert!(
            growth <= 256 * 1024,
            "unexpected private memory growth after 20 overlay+mag cycles: {growth} bytes"
        );
    }
}
