//! Minimal native Win32 system tray icon (`Shell_NotifyIconW`) with a
//! right-click menu: Test Pop, Pause / Resume, Open config.toml,
//! Reload Config, Quit.
//!
//! The window proc never calls back into application state directly; menu
//! choices are pushed onto a small thread-local queue that the main loop
//! drains with [`poll_command`]. That keeps this module free of any
//! dependency on the config or overlay code.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetCursorPos, GetSystemMetrics, LoadIconW, LoadImageW, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, HICON,
    IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, MF_SEPARATOR, MF_STRING, SM_CXSMICON,
    SM_CYSMICON, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
    WM_DESTROY, WM_ENDSESSION, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
};

use crate::dlog;

/// Tray callback message delivered to the tray window.
pub const TRAY_CALLBACK_MSG: u32 = WM_APP + 1;
const TRAY_ICON_ID: u32 = 1;

/// Resource id of the icon embedded by `resources/cursorpop.rc`
/// (`IDI_ICON1 ICON "assets/cursorpop.ico"`). Kept in sync with
/// `resources/resource.h`.
pub const IDI_APP_ICON: usize = 1;

const CMD_TEST_POP: usize = 1;
const CMD_TOGGLE: usize = 2;
const CMD_OPEN_CONFIG: usize = 3;
const CMD_RELOAD_CONFIG: usize = 4;
const CMD_QUIT: usize = 5;

/// User actions from the tray menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// Pop the enlarged cursor immediately, bypassing shake + suppression.
    TestPop,
    TogglePause,
    OpenConfig,
    ReloadConfig,
    Quit,
}

/// Map a `TrackPopupMenu(TPM_RETURNCMD)` menu id to its command.
pub fn command_for_id(id: usize) -> Option<TrayCommand> {
    match id {
        CMD_TEST_POP => Some(TrayCommand::TestPop),
        CMD_TOGGLE => Some(TrayCommand::TogglePause),
        CMD_OPEN_CONFIG => Some(TrayCommand::OpenConfig),
        CMD_RELOAD_CONFIG => Some(TrayCommand::ReloadConfig),
        CMD_QUIT => Some(TrayCommand::Quit),
        _ => None,
    }
}

thread_local! {
    static COMMANDS: RefCell<VecDeque<TrayCommand>> = const { RefCell::new(VecDeque::new()) };
    static PAUSED: Cell<bool> = const { Cell::new(false) };
    static TASKBAR_CREATED_MSG: Cell<u32> = const { Cell::new(0) };
}

/// Pop the next tray command, if the user picked one from the menu.
pub fn poll_command() -> Option<TrayCommand> {
    COMMANDS.with(|q| q.borrow_mut().pop_front())
}

/// Owns the tray window and the notification-area icon.
pub struct Tray {
    hwnd: HWND,
    icon_alive: bool,
}

impl Tray {
    /// Create the hidden tray window and add the notification icon.
    /// `paused` only controls the initial tooltip text.
    pub fn create(paused: bool) -> io::Result<Self> {
        PAUSED.with(|p| p.set(paused));
        unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_name = wide("CursorPopTray");

            // Explorer broadcasts this when the taskbar is (re)created; we
            // re-add our icon so it survives an explorer restart.
            let tb_msg = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
            TASKBAR_CREATED_MSG.with(|m| m.set(tb_msg));

            let wc = WNDCLASSW {
                lpfnWndProc: Some(tray_wndproc),
                hInstance: hinstance,
                lpszClassName: class_name.as_ptr(),
                ..zeroed()
            };
            if RegisterClassW(&wc) == 0 {
                // ERROR_CLASS_ALREADY_EXISTS is harmless; anything else is
                // logged and will surface as a CreateWindowExW failure.
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(1410) {
                    dlog!("tray: RegisterClassW failed: {err}");
                }
            }

            let title = wide("CursorPop");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinstance,
                null(),
            );
            if hwnd.is_null() {
                let err = io::Error::last_os_error();
                dlog!("tray: CreateWindowExW failed: {err}");
                return Err(err);
            }

            let icon = load_tray_icon();
            if add_icon(NIM_ADD, hwnd, icon, &tip_text(paused)) == 0 {
                let err = io::Error::last_os_error();
                dlog!(
                    "tray: Shell_NotifyIconW(NIM_ADD) FAILED: {err} (code {:?})",
                    err.raw_os_error()
                );
                DestroyWindow(hwnd);
                return Err(err);
            }
            dlog!(
                "tray: window hwnd=0x{:X} created and Shell_NotifyIconW(NIM_ADD) ok (paused={paused}, TaskbarCreated={tb_msg})",
                hwnd as usize
            );

            Ok(Self {
                hwnd,
                icon_alive: true,
            })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Update the tooltip to reflect the paused state (icon stays put).
    pub fn set_paused(&mut self, paused: bool) {
        PAUSED.with(|p| p.set(paused));
        if self.icon_alive {
            unsafe {
                let icon = load_tray_icon();
                if add_icon(NIM_MODIFY, self.hwnd, icon, &tip_text(paused)) == 0 {
                    dlog!(
                        "tray: Shell_NotifyIconW(NIM_MODIFY, paused={paused}) failed: {}",
                        io::Error::last_os_error()
                    );
                } else {
                    dlog!("tray: tooltip updated (paused={paused})");
                }
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_ID;
            Shell_NotifyIconW(NIM_DELETE, &nid);
            self.icon_alive = false;
            DestroyWindow(self.hwnd);
            dlog!("tray: icon removed and window destroyed");
        }
    }
}

fn tip_text(paused: bool) -> &'static str {
    if paused {
        "CursorPop - paused"
    } else {
        "CursorPop - shake the mouse to enlarge the cursor"
    }
}

/// Load the icon resource embedded in this executable via `LoadImageW`,
/// sized for the notification area. Uses `LR_SHARED` so the system owns and
/// caches the handle (no per-call leak across paused toggles or
/// `TaskbarCreated`).
unsafe fn load_embedded_tray_icon() -> HICON {
    let hinstance = GetModuleHandleW(null());
    let cx = GetSystemMetrics(SM_CXSMICON);
    let cy = GetSystemMetrics(SM_CYSMICON);
    let handle = LoadImageW(
        hinstance,
        IDI_APP_ICON as *const u16,
        IMAGE_ICON,
        cx,
        cy,
        LR_DEFAULTCOLOR | LR_SHARED,
    );
    handle as HICON
}

/// Prefer the embedded CursorPop icon; use the caller's fallback only when
/// loading the resource returned NULL.
fn prefer_icon(embedded: HICON, fallback: impl FnOnce() -> HICON) -> HICON {
    if embedded.is_null() {
        fallback()
    } else {
        embedded
    }
}

/// Embedded icon first, then the stock `IDI_APPLICATION` icon if the resource
/// cannot be loaded.
fn load_tray_icon() -> HICON {
    let embedded = unsafe { load_embedded_tray_icon() };
    prefer_icon(embedded, || {
        dlog!("tray: embedded icon unavailable; falling back to IDI_APPLICATION");
        unsafe { LoadIconW(null_mut(), IDI_APPLICATION) }
    })
}

/// `NIM_ADD` or `NIM_MODIFY` the notification icon.
unsafe fn add_icon(msg: u32, hwnd: HWND, icon: HICON, tip: &str) -> i32 {
    let mut nid: NOTIFYICONDATAW = zeroed();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = TRAY_CALLBACK_MSG;
    nid.hIcon = icon;
    copy_wide(&mut nid.szTip, tip);
    Shell_NotifyIconW(msg, &nid)
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = TASKBAR_CREATED_MSG.with(|m| m.get());
    if taskbar_msg != 0 && msg == taskbar_msg {
        // Explorer restarted: put the icon back.
        let paused = PAUSED.with(|p| p.get());
        let icon = load_tray_icon();
        let ok = add_icon(NIM_ADD, hwnd, icon, &tip_text(paused));
        dlog!("tray: TaskbarCreated -> re-adding icon: ok={ok}");
        return 0;
    }

    match msg {
        TRAY_CALLBACK_MSG => {
            let event = (lparam & 0xFFFF) as u32;
            if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                show_menu(hwnd);
            }
            0
        }
        WM_CLOSE => {
            PostQuitMessage(0);
            0
        }
        WM_ENDSESSION => {
            if wparam != 0 {
                crate::mag::emergency_unload("tray WM_ENDSESSION");
                PostQuitMessage(0);
                0
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_DESTROY => {
            crate::mag::emergency_unload("tray WM_DESTROY");
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Build and track the popup menu, then queue the chosen command.
unsafe fn show_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }

    let paused = PAUSED.with(|p| p.get());
    let test_label = wide("Test Pop");
    let toggle_label = wide(if paused { "Resume" } else { "Pause" });
    let open_label = wide("Open config.toml");
    let reload_label = wide("Reload Config");
    let quit_label = wide("Quit");

    AppendMenuW(menu, MF_STRING, CMD_TEST_POP, test_label.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, CMD_TOGGLE, toggle_label.as_ptr());
    AppendMenuW(menu, MF_STRING, CMD_OPEN_CONFIG, open_label.as_ptr());
    AppendMenuW(menu, MF_STRING, CMD_RELOAD_CONFIG, reload_label.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, CMD_QUIT, quit_label.as_ptr());

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);

    // Required so the menu closes when the user clicks elsewhere
    // (Raymond Chen, "The Old New Thing": TrackPopupMenu).
    SetForegroundWindow(hwnd);

    // TrackPopupMenu's declared return type is BOOL, but with TPM_RETURNCMD
    // the return value carries the chosen menu item id.
    let chosen = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        null(),
    ) as usize;

    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);

    let Some(cmd) = command_for_id(chosen) else {
        dlog!("tray: menu dismissed or unknown id {chosen}");
        return;
    };
    dlog!("tray: menu chose {cmd:?} (id={chosen} at {}, {})", pt.x, pt.y);
    COMMANDS.with(|q| q.borrow_mut().push_back(cmd));
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Copy `s` into a fixed UTF-16 buffer, always NUL-terminated, truncating
/// on a char boundary if needed.
fn copy_wide(dst: &mut [u16], s: &str) {
    let mut n = 0usize;
    for u in s.encode_utf16() {
        if n + 1 >= dst.len() {
            break;
        }
        dst[n] = u;
        n += 1;
    }
    dst[n] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_wide_truncates_and_nul_terminates() {
        let mut buf = [0xAAAAu16; 16];
        copy_wide(&mut buf, "CursorPop");
        let end = buf.iter().position(|&c| c == 0).unwrap();
        assert_eq!(end, 9, "8 chars + NUL");
        assert_eq!(String::from_utf16(&buf[..end]).unwrap(), "CursorPop");

        let mut small = [0xAAAAu16; 5];
        copy_wide(&mut small, "CursorPop");
        assert_eq!(small[4], 0, "must always be NUL terminated");
        assert_eq!(String::from_utf16(&small[..4]).unwrap(), "Curs");
    }

    #[test]
    fn tip_text_reflects_pause_state() {
        assert!(tip_text(false).contains("CursorPop"));
        assert!(tip_text(true).contains("paused"));
    }

    #[test]
    fn menu_ids_map_to_commands_and_unknown_ids_are_ignored() {
        assert_eq!(command_for_id(CMD_TEST_POP), Some(TrayCommand::TestPop));
        assert_eq!(command_for_id(CMD_TOGGLE), Some(TrayCommand::TogglePause));
        assert_eq!(command_for_id(CMD_OPEN_CONFIG), Some(TrayCommand::OpenConfig));
        assert_eq!(command_for_id(CMD_RELOAD_CONFIG), Some(TrayCommand::ReloadConfig));
        assert_eq!(command_for_id(CMD_QUIT), Some(TrayCommand::Quit));
        assert_eq!(command_for_id(0), None);
        assert_eq!(command_for_id(99), None);
        // All ids are distinct.
        let ids = [CMD_TEST_POP, CMD_TOGGLE, CMD_OPEN_CONFIG, CMD_RELOAD_CONFIG, CMD_QUIT];
        for i in 0..ids.len() {
            for j in (i + 1)..ids.len() {
                assert_ne!(ids[i], ids[j]);
            }
        }
    }

    #[test]
    fn embedded_icon_asset_has_valid_header_and_required_sizes() {
        let bytes: &[u8] = include_bytes!("../assets/cursorpop.ico");
        assert!(bytes.len() > 6, "icon asset must be non-empty");
        assert_eq!(u16::from_le_bytes([bytes[0], bytes[1]]), 0, "reserved");
        assert_eq!(u16::from_le_bytes([bytes[2], bytes[3]]), 1, "type icon");
        let count = u16::from_le_bytes([bytes[4], bytes[5]]);
        assert!(count >= 4, "expected multi-size icon, got {count} entries");
        let dir_end = 6 + 16 * count as usize;
        assert!(bytes.len() >= dir_end, "truncated icon directory");

        let mut sizes = Vec::new();
        for i in 0..count as usize {
            let e = &bytes[6 + i * 16..6 + (i + 1) * 16];
            let w = if e[0] == 0 { 256u16 } else { e[0] as u16 };
            let h = if e[1] == 0 { 256u16 } else { e[1] as u16 };
            let bpp = u16::from_le_bytes([e[6], e[7]]);
            let len = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as usize;
            let off = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
            assert_eq!(w, h, "entry {i} must be square");
            assert_eq!(bpp, 32, "entry {i} must be 32bpp");
            assert!(len > 0 && off >= dir_end && off + len <= bytes.len());
            sizes.push(w);
        }
        for required in [16u16, 32, 48, 256] {
            assert!(
                sizes.contains(&required),
                "missing {required} px entry; have {sizes:?}"
            );
        }
        // The 256 px entry is PNG-compressed; confirm its signature.
        let e = &bytes[6 + sizes.iter().position(|&s| s == 256).unwrap() * 16..][..16];
        let off = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
        assert_eq!(&bytes[off..off + 8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn tray_icon_prefers_embedded_resource_and_falls_back_cleanly() {
        let embedded = 0x1234usize as HICON;
        let fallback = 0x5678usize as HICON;

        // Embedded handle wins when non-NULL; fallback is never called.
        assert_eq!(
            prefer_icon(embedded, || panic!("fallback must not run")),
            embedded
        );
        // NULL embedded handle (missing/invalid resource) uses the fallback.
        assert_eq!(prefer_icon(null_mut(), || fallback), fallback);
        assert_eq!(prefer_icon(null_mut(), || null_mut()), null_mut());
    }

    #[test]
    fn resource_script_and_rust_id_stay_in_sync() {
        const RC: &str = include_str!("../resources/cursorpop.rc");
        const H: &str = include_str!("../resources/resource.h");
        assert!(RC.contains(r#"IDI_ICON1 ICON "assets/cursorpop.ico""#));
        assert!(H.contains("#define IDI_ICON1 1"));
        assert_eq!(IDI_APP_ICON, 1);
    }
}
