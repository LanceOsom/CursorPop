//! Automatic trigger suppression.
//!
//! Before showing the overlay we ask Windows whether a D3D full-screen game
//! or presentation mode is active (`SHQueryUserNotificationState`) and
//! compare the foreground process name against `config.ignore_apps`.
//!
//! Only `QUNS_RUNNING_D3D_FULL_SCREEN` and `QUNS_PRESENTATION_MODE` suppress.
//! `QUNS_BUSY` is deliberately NOT blocked: Windows 10/11 report it during
//! ordinary desktop / borderless-window use and whenever Focus Assist (Do
//! Not Disturb) is on, which silently suppressed nearly every real shake.
//!
//! Read-only: nothing here changes system or application state.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_ACCEPTS_NOTIFICATIONS, QUNS_APP, QUNS_BUSY, QUNS_NOT_PRESENT,
    QUNS_PRESENTATION_MODE, QUNS_QUIET_TIME, QUNS_RUNNING_D3D_FULL_SCREEN,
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

/// Everything the suppression check observed, for the `--debug` trace.
#[derive(Debug, Clone)]
pub struct SuppressReport {
    /// `HRESULT` returned by `SHQueryUserNotificationState` (negative on failure).
    pub state_hr: i32,
    /// Notification state when the query succeeded.
    pub state: Option<i32>,
    /// Executable leaf name of the foreground window, when readable.
    pub foreground: Option<String>,
    /// `Some` when the pop must be suppressed right now.
    pub reason: Option<SuppressReason>,
}

/// The single suppression decision point used by the main loop. Returns
/// every observed value so the `--debug` trace can show why a trigger was
/// allowed or blocked (`reason.is_some()` means suppress).
pub fn inspect(ignore_apps: &[String]) -> SuppressReport {
    let mut state: i32 = 0;
    let hr = unsafe { SHQueryUserNotificationState(&mut state) };
    let state = if hr >= 0 { Some(state) } else { None };

    let state_reason = state
        .filter(|&s| is_blocked_notification_state(s))
        .map(SuppressReason::UserNotificationState);

    let foreground = foreground_process_name();
    let app_reason = foreground
        .as_deref()
        .filter(|fg| is_ignored_app(fg, ignore_apps))
        .map(|fg| SuppressReason::IgnoredApp(fg.to_string()));

    SuppressReport {
        state_hr: hr,
        state,
        foreground,
        reason: state_reason.or(app_reason),
    }
}

impl SuppressReport {
    /// One-line human-readable summary for the debug log.
    pub fn describe(&self) -> String {
        let state = match self.state {
            Some(s) => format!("{} ({})", s, quns_name(s)),
            None => format!("query-failed hr=0x{:08X}", self.state_hr as u32),
        };
        let fg = self.foreground.as_deref().unwrap_or("<unknown>");
        let verdict = match &self.reason {
            Some(SuppressReason::UserNotificationState(s)) => {
                format!("SUPPRESSED notification-state={} ({})", s, quns_name(*s))
            }
            Some(SuppressReason::IgnoredApp(app)) => {
                format!("SUPPRESSED ignore_apps matched {app}")
            }
            None => "allowed".to_string(),
        };
        format!("state={state} foreground={fg} -> {verdict}")
    }
}

/// Only `QUNS_RUNNING_D3D_FULL_SCREEN` and `QUNS_PRESENTATION_MODE` block.
///
/// `QUNS_ACCEPTS_NOTIFICATIONS` (normal desktop), `QUNS_QUIET_TIME`,
/// `QUNS_APP`, `QUNS_NOT_PRESENT` and especially `QUNS_BUSY` do NOT.
pub fn is_blocked_notification_state(state: i32) -> bool {
    matches!(state, QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
}

/// Human-readable name for a `QUERY_USER_NOTIFICATION_STATE` value.
pub fn quns_name(state: i32) -> &'static str {
    match state {
        QUNS_NOT_PRESENT => "QUNS_NOT_PRESENT",
        QUNS_BUSY => "QUNS_BUSY",
        QUNS_RUNNING_D3D_FULL_SCREEN => "QUNS_RUNNING_D3D_FULL_SCREEN",
        QUNS_PRESENTATION_MODE => "QUNS_PRESENTATION_MODE",
        QUNS_ACCEPTS_NOTIFICATIONS => "QUNS_ACCEPTS_NOTIFICATIONS",
        QUNS_QUIET_TIME => "QUNS_QUIET_TIME",
        QUNS_APP => "QUNS_APP",
        _ => "QUNS_UNKNOWN",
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

    #[test]
    fn blocked_states_are_only_d3d_full_screen_and_presentation_mode() {
        assert!(is_blocked_notification_state(QUNS_RUNNING_D3D_FULL_SCREEN));
        assert!(is_blocked_notification_state(QUNS_PRESENTATION_MODE));

        // QUNS_BUSY is reported during ordinary Windows 11 desktop/borderless
        // use (and with Focus Assist), so it must never suppress the pop.
        assert!(
            !is_blocked_notification_state(QUNS_BUSY),
            "QUNS_BUSY must not suppress the pop"
        );
        assert!(!is_blocked_notification_state(QUNS_ACCEPTS_NOTIFICATIONS));
        assert!(!is_blocked_notification_state(QUNS_QUIET_TIME));
        assert!(!is_blocked_notification_state(QUNS_NOT_PRESENT));
        assert!(!is_blocked_notification_state(QUNS_APP));
        assert!(!is_blocked_notification_state(0));
        assert!(!is_blocked_notification_state(-1));
    }

    #[test]
    fn quns_names_cover_all_known_states() {
        assert_eq!(quns_name(QUNS_NOT_PRESENT), "QUNS_NOT_PRESENT");
        assert_eq!(quns_name(QUNS_BUSY), "QUNS_BUSY");
        assert_eq!(
            quns_name(QUNS_RUNNING_D3D_FULL_SCREEN),
            "QUNS_RUNNING_D3D_FULL_SCREEN"
        );
        assert_eq!(quns_name(QUNS_PRESENTATION_MODE), "QUNS_PRESENTATION_MODE");
        assert_eq!(
            quns_name(QUNS_ACCEPTS_NOTIFICATIONS),
            "QUNS_ACCEPTS_NOTIFICATIONS"
        );
        assert_eq!(quns_name(QUNS_QUIET_TIME), "QUNS_QUIET_TIME");
        assert_eq!(quns_name(QUNS_APP), "QUNS_APP");
        assert_eq!(quns_name(999), "QUNS_UNKNOWN");
    }

    #[test]
    fn report_describe_reports_busy_as_allowed() {
        let report = SuppressReport {
            state_hr: 0,
            state: Some(QUNS_BUSY),
            foreground: Some("explorer.exe".into()),
            reason: None,
        };
        let text = report.describe();
        assert!(text.contains("QUNS_BUSY"), "{text}");
        assert!(text.contains("explorer.exe"), "{text}");
        assert!(text.contains("allowed"), "{text}");

        let report = SuppressReport {
            state_hr: 0,
            state: Some(QUNS_RUNNING_D3D_FULL_SCREEN),
            foreground: Some("game.exe".into()),
            reason: Some(SuppressReason::UserNotificationState(
                QUNS_RUNNING_D3D_FULL_SCREEN,
            )),
        };
        let text = report.describe();
        assert!(text.contains("SUPPRESSED"), "{text}");
        assert!(text.contains("QUNS_RUNNING_D3D_FULL_SCREEN"), "{text}");
    }

    #[test]
    fn leaf_name_handles_windows_and_posix_paths() {
        assert_eq!(
            leaf_name(r"C:\Program Files\Adobe\Adobe Premiere Pro.exe"),
            "Adobe Premiere Pro.exe"
        );
        assert_eq!(
            leaf_name(r"C:\Riot Games\VALORANT\VALORANT-Win64-Shipping.exe"),
            "VALORANT-Win64-Shipping.exe"
        );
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
