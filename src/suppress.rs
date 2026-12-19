//! Automatic trigger suppression.
//!
//! Before showing the overlay we ask Windows whether it is a bad moment
//! (busy / D3D full-screen game / presentation mode) and compare the
//! foreground process name against `config.ignore_apps`.
//!
//! Read-only: nothing here changes system or application state.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// Why a trigger was suppressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuppressReason {
    /// `SHQueryUserNotificationState` reported one of the blocked states.
    UserNotificationState(i32),
    /// Foreground executable is listed in `config.ignore_apps`.
    IgnoredApp(String),
}

/// Returns `Some(reason)` when the pop must be suppressed right now.
pub fn check(ignore_apps: &[String]) -> Option<SuppressReason> {
    if let Some(state) = blocked_notification_state() {
        return Some(SuppressReason::UserNotificationState(state));
    }
    let fg = foreground_process_name()?;
    if is_ignored_app(&fg, ignore_apps) {
        return Some(SuppressReason::IgnoredApp(fg));
    }
    None
}

/// `QUNS_BUSY`, `QUNS_RUNNING_D3D_FULL_SCREEN` and `QUNS_PRESENTATION_MODE`
/// suppress the pop. `QUNS_ACCEPTS_NOTIFICATIONS` (normal desktop) and
/// `QUNS_QUIET_TIME` do not.
pub fn is_blocked_notification_state(state: i32) -> bool {
    matches!(
        state,
        QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE
    )
}

/// Ask the shell for the current user notification state. Any failure to
/// query is treated as "not blocked" — never suppress on error.
pub fn blocked_notification_state() -> Option<i32> {
    let mut state: i32 = 0;
    let hr = unsafe { SHQueryUserNotificationState(&mut state) };
    if hr < 0 {
        return None;
    }
    if is_blocked_notification_state(state) {
        Some(state)
    } else {
        None
    }
}

/// Executable leaf name of the foreground window, e.g. `notepad.exe`.
pub fn foreground_process_name() -> Option<String> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        if ok == 0 {
            return None;
        }
        let full = OsString::from_wide(&buf[..len as usize])
            .to_string_lossy()
            .into_owned();
        Some(leaf_name(&full).to_string())
    }
}

/// Case-insensitive comparison of an executable name against the ignore list.
pub fn is_ignored_app(exe_name: &str, ignore_apps: &[String]) -> bool {
    ignore_apps.iter().any(|a| a.eq_ignore_ascii_case(exe_name))
}

/// Pure helper: strip directories from a Windows or POSIX style path.
pub fn leaf_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Shell::{
        QUNS_ACCEPTS_NOTIFICATIONS, QUNS_NOT_PRESENT, QUNS_QUIET_TIME,
    };

    #[test]
    fn blocked_states_are_exactly_busy_d3d_and_presentation() {
        assert!(is_blocked_notification_state(QUNS_BUSY));
        assert!(is_blocked_notification_state(QUNS_RUNNING_D3D_FULL_SCREEN));
        assert!(is_blocked_notification_state(QUNS_PRESENTATION_MODE));

        assert!(!is_blocked_notification_state(QUNS_ACCEPTS_NOTIFICATIONS));
        assert!(!is_blocked_notification_state(QUNS_QUIET_TIME));
        assert!(!is_blocked_notification_state(QUNS_NOT_PRESENT));
        assert!(!is_blocked_notification_state(0));
        assert!(!is_blocked_notification_state(-1));
    }

    #[test]
    fn leaf_name_handles_windows_and_posix_paths() {
        assert_eq!(
            leaf_name(r"C:\Program Files\Adobe\Adobe Premiere Pro.exe"),
            "Adobe Premiere Pro.exe"
        );
        assert_eq!(leaf_name(r"C:\Riot Games\VALORANT\VALORANT-Win64-Shipping.exe"), "VALORANT-Win64-Shipping.exe");
        assert_eq!(leaf_name("notepad.exe"), "notepad.exe");
        assert_eq!(leaf_name("/usr/bin/tool"), "tool");
        assert_eq!(leaf_name(""), "");
    }

    #[test]
    fn ignore_list_is_case_insensitive() {
        let list = vec![
            "Adobe Premiere Pro.exe".to_string(),
            "VALORANT-Win64-Shipping.exe".to_string(),
        ];
        assert!(is_ignored_app("adobe premiere pro.exe", &list));
        assert!(is_ignored_app("valORANT-win64-shipping.EXE", &list));
        assert!(!is_ignored_app("notepad.exe", &list));
        assert!(!is_ignored_app("", &list));
        assert!(!is_ignored_app("anything.exe", &[]));
    }
}
