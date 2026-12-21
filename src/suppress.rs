//! Automatic trigger suppression.
//!
//! Before showing the overlay we combine:
//!
//! * `SHQueryUserNotificationState` (D3D fullscreen + presentation mode),
//! * `ignore_apps` matching for the foreground exe and any running process,
//! * Windows Game Mode state combined with a fullscreen foreground window.
//!
//! `QUNS_BUSY` is deliberately NOT blocked: Windows 10/11 report it during
//! ordinary desktop / borderless-window use and whenever Focus Assist (Do
//! Not Disturb) is on, which silently suppressed nearly every real shake.
//!
//! Fail-closed rules: a failed `SHQueryUserNotificationState` query, a failed
//! Game Mode registry query, or a failed running-process enumeration yields
//! `SuppressReason` (suppressed) instead of allowing the pop. Results are
//! cached for a short TTL so the main loop never polls the OS per mouse event.
//!
//! Read-only: nothing here changes system or application state (Game Mode is
//! read from HKCU, never written).

use std::ffi::OsString;
use std::fmt;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::ptr::null_mut;

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_SUCCESS, HANDLE,
    HWND, INVALID_HANDLE_VALUE, RECT,
};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_ACCEPTS_NOTIFICATIONS, QUNS_APP, QUNS_BUSY, QUNS_NOT_PRESENT,
    QUNS_PRESENTATION_MODE, QUNS_QUIET_TIME, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetShellWindow, GetWindowLongW,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed, GWL_EXSTYLE,
    GWL_STYLE, WS_CAPTION, WS_EX_TOOLWINDOW,
};

/// Default short TTL for cached suppression decisions.
pub const SUPPRESS_TTL_MS: u64 = 500;

/// Why a trigger was suppressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuppressReason {
    /// `SHQueryUserNotificationState` reported one of the blocked states.
    UserNotificationState(i32),
    /// Foreground executable is listed in `config.ignore_apps`.
    IgnoredApp(String),
    /// A running process matches `config.ignore_apps` while `suppress_games` is on.
    RunningIgnoredApp(String),
    /// Foreground window covers its monitor (borderless/fullscreen app).
    FullscreenApp(String),
    /// Game Mode is enabled and the foreground window is fullscreen.
    GameMode,
    /// `SHQueryUserNotificationState` failed; fail closed.
    QueryFailed(i32),
    /// Game Mode registry detection failed; fail closed.
    GameModeQueryFailed(u32),
    /// Running-process enumeration failed; fail closed.
    ProcessQueryFailed(u32),
}

/// Observed Windows Game Mode setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GameModeState {
    /// Game Mode is off or not configured.
    #[default]
    Off,
    /// `AutoGameModeEnabled` is on. On its own this is the normal Windows
    /// default, so it only suppresses together with a fullscreen foreground.
    Enabled,
    /// Registry query failed unexpectedly; fail closed when `suppress_games`.
    QueryFailed(u32),
}

/// Everything the suppression check observed, for the `--debug` trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuppressReport {
    /// `HRESULT` returned by `SHQueryUserNotificationState` (negative on failure).
    pub state_hr: i32,
    /// Notification state when the query succeeded.
    pub state: Option<i32>,
    /// Executable leaf name of the foreground window, when readable.
    pub foreground: Option<String>,
    /// Observed Windows Game Mode setting.
    pub game_mode: GameModeState,
    /// Whether the foreground window covers its whole monitor.
    pub fullscreen: bool,
    /// Running process that matched `ignore_apps`, when any.
    pub running_match: Option<String>,
    /// Error from running-process enumeration, when it failed.
    pub process_error: Option<u32>,
    /// `Some` when the pop must be suppressed right now.
    pub reason: Option<SuppressReason>,
}

/// Raw observations fed into the pure [`evaluate`] decision function.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Observations {
    state_hr: i32,
    state: Option<i32>,
    foreground: Option<String>,
    game_mode: GameModeState,
    fullscreen: bool,
    running_match: Option<String>,
    process_error: Option<u32>,
}

/// RAII wrapper for Win32 `HANDLE` values closed via `CloseHandle`.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn from_raw(handle: HANDLE) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn probe_live(fg_hwnd: HWND, ignore_apps: &[String], suppress_games: bool) -> SuppressReport {
    let mut state: i32 = 0;
    let hr = unsafe { SHQueryUserNotificationState(&mut state) };
    let state = if hr >= 0 { Some(state) } else { None };
    let foreground = foreground_process_name_for(fg_hwnd);

    let (game_mode, fullscreen, running_match, process_error) = if suppress_games {
        let game_mode = detect_game_mode();
        let fullscreen = unsafe { is_fullscreen_window(fg_hwnd) };
        // Only fall back to scanning all running processes when the foreground
        // executable identity is unavailable (e.g. elevated/UIPI window). A
        // cleanly resolved non-ignored windowed app must never be suppressed
        // just because an ignored app is running minimized in the background.
        let (running_match, process_error) = if foreground.is_some() || ignore_apps.is_empty() {
            (None, None)
        } else {
            match running_ignored_process(ignore_apps) {
                Ok(found) => (found, None),
                Err(code) => (None, Some(code)),
            }
        };
        (game_mode, fullscreen, running_match, process_error)
    } else {
        (GameModeState::Off, false, None, None)
    };

    let obs = Observations {
        state_hr: hr,
        state,
        foreground,
        game_mode,
        fullscreen,
        running_match,
        process_error,
    };
    evaluate(&obs, ignore_apps, suppress_games)
}

/// Pure decision logic. `reason.is_some()` means suppress.
fn evaluate(obs: &Observations, ignore_apps: &[String], suppress_games: bool) -> SuppressReport {
    // Fail closed if Windows cannot tell us the notification state.
    let state_reason = if obs.state_hr < 0 {
        Some(SuppressReason::QueryFailed(obs.state_hr))
    } else {
        obs.state
            .filter(|&s| {
                if suppress_games {
                    is_blocked_notification_state(s)
                } else {
                    // Presentation mode is not a game; keep blocking it even
                    // when automatic game suppression is disabled.
                    s == QUNS_PRESENTATION_MODE
                }
            })
            .map(SuppressReason::UserNotificationState)
    };

    // Explicit ignore list: foreground app always blocks, even with
    // `suppress_games = false` (it was the pre-existing behavior).
    let app_reason = obs
        .foreground
        .as_deref()
        .filter(|fg| is_ignored_app(fg, ignore_apps))
        .map(|fg| SuppressReason::IgnoredApp(fg.to_string()));

    let game_reason = if suppress_games {
        match &obs.game_mode {
            GameModeState::QueryFailed(code) => Some(SuppressReason::GameModeQueryFailed(*code)),
            GameModeState::Enabled if obs.fullscreen => Some(SuppressReason::GameMode),
            _ if obs.fullscreen => Some(SuppressReason::FullscreenApp(
                obs.foreground
                    .clone()
                    .unwrap_or_else(|| "<unknown>".to_string()),
            )),
            _ if obs.foreground.is_none() => {
                if let Some(code) = obs.process_error {
                    Some(SuppressReason::ProcessQueryFailed(code))
                } else {
                    obs.running_match
                        .as_ref()
                        .filter(|name| is_ignored_app(name, ignore_apps))
                        .map(|name| SuppressReason::RunningIgnoredApp(name.clone()))
                }
            }
            _ => None,
        }
    } else {
        None
    };

    SuppressReport {
        state_hr: obs.state_hr,
        state: obs.state,
        foreground: obs.foreground.clone(),
        game_mode: obs.game_mode,
        fullscreen: obs.fullscreen,
        running_match: obs.running_match.clone(),
        process_error: obs.process_error,
        reason: state_reason.or(app_reason).or(game_reason),
    }
}

/// Short-TTL cache around the OS probes used by the main loop.
#[derive(Debug)]
pub struct Suppressor {
    ttl_ms: u64,
    cached_ignore_apps: Vec<String>,
    cache: Option<CachedSuppression>,
}

impl Default for Suppressor {
    fn default() -> Self {
        Self::new(SUPPRESS_TTL_MS)
    }
}

#[derive(Debug)]
struct CachedSuppression {
    checked_ms: u64,
    foreground_hwnd: usize,
    suppress_games: bool,
    report: SuppressReport,
}

impl Suppressor {
    pub fn new(ttl_ms: u64) -> Self {
        Self {
            ttl_ms,
            cached_ignore_apps: Vec::new(),
            cache: None,
        }
    }

    /// Drop the cached result (e.g. after Reload Config).
    pub fn invalidate(&mut self) {
        self.cache = None;
    }

    /// Return a cached report within the TTL for the same foreground HWND and
    /// settings, otherwise probe Windows once and cache the result.
    pub fn check(
        &mut self,
        now_ms: u64,
        ignore_apps: &[String],
        suppress_games: bool,
    ) -> &SuppressReport {
        let fg_hwnd = unsafe { GetForegroundWindow() };
        self.check_with_hwnd(now_ms, fg_hwnd as usize, ignore_apps, suppress_games, |apps, sg| {
            probe_live(fg_hwnd, apps, sg)
        })
    }

    fn check_with_hwnd<F>(
        &mut self,
        now_ms: u64,
        fg_hwnd: usize,
        ignore_apps: &[String],
        suppress_games: bool,
        probe: F,
    ) -> &SuppressReport
    where
        F: FnOnce(&[String], bool) -> SuppressReport,
    {
        let same_ignore = self.cached_ignore_apps.as_slice() == ignore_apps;
        let hit = self.cache.as_ref().is_some_and(|cached| {
            let fresh = now_ms.saturating_sub(cached.checked_ms) < self.ttl_ms;
            fresh
                && cached.foreground_hwnd == fg_hwnd
                && cached.suppress_games == suppress_games
                && same_ignore
        });
        if !hit {
            let report = probe(ignore_apps, suppress_games);
            if !same_ignore {
                self.cached_ignore_apps.clear();
                self.cached_ignore_apps.extend(ignore_apps.iter().cloned());
            }
            self.cache = Some(CachedSuppression {
                checked_ms: now_ms,
                foreground_hwnd: fg_hwnd,
                suppress_games,
                report,
            });
        }
        &self.cache.as_ref().unwrap().report
    }

    #[cfg(test)]
    fn check_with<F>(
        &mut self,
        now_ms: u64,
        ignore_apps: &[String],
        suppress_games: bool,
        probe: F,
    ) -> &SuppressReport
    where
        F: FnOnce(&[String], bool) -> SuppressReport,
    {
        self.check_with_hwnd(now_ms, 0, ignore_apps, suppress_games, probe)
    }
}

impl fmt::Display for SuppressReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "state=")?;
        match self.state {
            Some(s) => write!(f, "{} ({})", s, quns_name(s))?,
            None => write!(f, "query-failed hr=0x{:08X}", self.state_hr as u32)?,
        }
        let fg = self.foreground.as_deref().unwrap_or("<unknown>");
        write!(f, " foreground={fg} game_mode=")?;
        match self.game_mode {
            GameModeState::Off => write!(f, "off")?,
            GameModeState::Enabled => write!(f, "enabled")?,
            GameModeState::QueryFailed(code) => write!(f, "query-failed err={code}")?,
        }
        let fullscreen = if self.fullscreen {
            "fullscreen"
        } else {
            "windowed"
        };
        let running = self.running_match.as_deref().unwrap_or("<none>");
        write!(f, " display={fullscreen} running={running} -> ")?;
        match &self.reason {
            Some(SuppressReason::UserNotificationState(s)) => {
                write!(f, "SUPPRESSED notification-state={} ({})", s, quns_name(*s))
            }
            Some(SuppressReason::IgnoredApp(app)) => {
                write!(f, "SUPPRESSED ignore_apps foreground matched {app}")
            }
            Some(SuppressReason::RunningIgnoredApp(app)) => {
                write!(f, "SUPPRESSED ignore_apps running process matched {app}")
            }
            Some(SuppressReason::FullscreenApp(app)) => {
                write!(f, "SUPPRESSED fullscreen app {app}")
            }
            Some(SuppressReason::GameMode) => write!(f, "SUPPRESSED Game Mode + fullscreen"),
            Some(SuppressReason::QueryFailed(hr)) => write!(
                f,
                "SUPPRESSED fail-closed notification query failed hr=0x{:08X}",
                *hr as u32
            ),
            Some(SuppressReason::GameModeQueryFailed(code)) => {
                write!(f, "SUPPRESSED fail-closed Game Mode query failed err={code}")
            }
            Some(SuppressReason::ProcessQueryFailed(code)) => write!(
                f,
                "SUPPRESSED fail-closed process enumeration failed err={code}"
            ),
            None => write!(f, "allowed"),
        }
    }
}

impl SuppressReport {
    /// One-line human-readable summary for the debug log.
    #[cfg(test)]
    pub fn describe(&self) -> String {
        self.to_string()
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

/// Executable leaf name of `hwnd`'s owning process, e.g. `notepad.exe`.
/// Falls back to a Toolhelp PID lookup when `OpenProcess` is blocked (e.g.
/// elevated/UIPI games) so we still resolve the exact foreground executable.
fn foreground_process_name_for(hwnd: HWND) -> Option<String> {
    if hwnd.is_null() {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 {
        return None;
    }
    process_name_via_open_process(pid).or_else(|| process_name_via_snapshot(pid))
}

fn process_name_via_open_process(pid: u32) -> Option<String> {
    unsafe {
        let process = OwnedHandle::from_raw(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid))?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process.as_raw(), 0, buf.as_mut_ptr(), &mut len);
        if ok == 0 {
            return None;
        }
        let full = OsString::from_wide(&buf[..len as usize])
            .to_string_lossy()
            .into_owned();
        Some(leaf_name(&full).to_string())
    }
}

fn process_name_via_snapshot(target_pid: u32) -> Option<String> {
    unsafe {
        let snapshot =
            OwnedHandle::from_raw(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0))?;
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snapshot.as_raw(), &mut entry);
        while ok != 0 {
            if entry.th32ProcessID == target_pid {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = OsString::from_wide(&entry.szExeFile[..end])
                    .to_string_lossy()
                    .into_owned();
                return (!name.is_empty()).then_some(name);
            }
            ok = Process32NextW(snapshot.as_raw(), &mut entry);
        }
        None
    }
}

/// Zero-allocation Unicode-aware case-insensitive equality check with an ASCII
/// fast path.
fn eq_ignore_case_unicode(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    a.chars()
        .flat_map(char::to_lowercase)
        .eq(b.chars().flat_map(char::to_lowercase))
}

/// Zero-allocation comparison of a UTF-16 slice against an ASCII string,
/// ignoring ASCII case.
fn eq_wide_ascii_ignore_case(wide: &[u16], ascii: &str) -> bool {
    let bytes = ascii.as_bytes();
    if wide.len() != bytes.len() {
        return false;
    }
    wide.iter()
        .zip(bytes.iter())
        .all(|(&w, &b)| w <= 0x7F && (w as u8).eq_ignore_ascii_case(&b))
}

/// Zero-allocation case-insensitive check of a UTF-16 exe name against
/// `ignore_apps`.
fn wide_matches_ignored_app(wide: &[u16], ignore_apps: &[String]) -> bool {
    let is_ascii = wide.iter().all(|&u| u <= 0x7F);
    ignore_apps.iter().any(|app| {
        if is_ascii && app.is_ascii() {
            eq_wide_ascii_ignore_case(wide, app)
        } else {
            char::decode_utf16(wide.iter().copied())
                .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                .flat_map(char::to_lowercase)
                .eq(app.chars().flat_map(char::to_lowercase))
        }
    })
}

/// Case-insensitive comparison of an executable name against the ignore list.
pub fn is_ignored_app(exe_name: &str, ignore_apps: &[String]) -> bool {
    ignore_apps
        .iter()
        .any(|a| eq_ignore_case_unicode(a, exe_name))
}

/// Pure helper: strip directories from a Windows or POSIX style path.
pub fn leaf_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// Read-only Game Mode detection from `HKCU\Software\Microsoft\GameBar`.
fn detect_game_mode() -> GameModeState {
    let mut data: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\GameBar"),
            w!("AutoGameModeEnabled"),
            RRF_RT_REG_DWORD,
            null_mut(),
            &mut data as *mut u32 as *mut _,
            &mut size,
        )
    };
    interpret_game_mode(status, data)
}

fn interpret_game_mode(status: u32, data: u32) -> GameModeState {
    if status == ERROR_SUCCESS {
        if data != 0 {
            GameModeState::Enabled
        } else {
            GameModeState::Off
        }
    } else if status == ERROR_FILE_NOT_FOUND {
        // No per-user Game Mode override: default/off, not a detection error.
        GameModeState::Off
    } else {
        GameModeState::QueryFailed(status)
    }
}

/// Pure geometry check for fullscreen coverage (safe for negative multi-monitor
/// coordinates, degenerate rects, and maximized captioned windows on secondary
/// monitors without a taskbar).
fn rect_covers_monitor(win: RECT, mon: RECT, maximized_captioned: bool) -> bool {
    if maximized_captioned {
        return false;
    }
    if mon.right <= mon.left || mon.bottom <= mon.top || win.right <= win.left || win.bottom <= win.top
    {
        return false;
    }
    win.left <= mon.left
        && win.top <= mon.top
        && win.right >= mon.right
        && win.bottom >= mon.bottom
}

/// True when `hwnd` is visible, uncloaked, not a tool/shell window, not a
/// standard maximized captioned window, and covers its monitor's full bounds
/// (exclusive or borderless).
unsafe fn is_fullscreen_window(hwnd: HWND) -> bool {
    if hwnd.is_null() || hwnd == GetShellWindow() || hwnd == GetDesktopWindow() {
        return false;
    }
    if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
        return false;
    }
    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if ex_style & WS_EX_TOOLWINDOW != 0 {
        return false;
    }
    let mut cloaked: u32 = 0;
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED as u32,
        &mut cloaked as *mut u32 as *mut _,
        size_of::<u32>() as u32,
    ) >= 0
        && cloaked != 0
    {
        return false;
    }
    let mut class_buf = [0u16; 64];
    let n = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
    if n > 0 {
        let class = &class_buf[..n as usize];
        if ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"]
            .iter()
            .any(|c| eq_wide_ascii_ignore_case(class, c))
        {
            return false;
        }
    }
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    let maximized_captioned = IsZoomed(hwnd) != 0 && (style & WS_CAPTION) == WS_CAPTION;
    let mut rect: RECT = zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return false;
    }
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    if monitor.is_null() {
        return false;
    }
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return false;
    }
    rect_covers_monitor(rect, info.rcMonitor, maximized_captioned)
}

/// Snapshot running processes and return the first exe name matching
/// `ignore_apps` (case-insensitive, zero-allocation scan). Errors are reported
/// to the caller so the decision can fail closed when foreground identity is
/// unknown.
fn running_ignored_process(ignore_apps: &[String]) -> Result<Option<String>, u32> {
    if ignore_apps.is_empty() {
        return Ok(None);
    }
    unsafe {
        let Some(snapshot) =
            OwnedHandle::from_raw(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0))
        else {
            return Err(GetLastError());
        };
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        let mut ok = Process32FirstW(snapshot.as_raw(), &mut entry);
        while ok != 0 {
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name_w = &entry.szExeFile[..end];
            if wide_matches_ignored_app(name_w, ignore_apps) {
                found = Some(OsString::from_wide(name_w).to_string_lossy().into_owned());
                break;
            }
            ok = Process32NextW(snapshot.as_raw(), &mut entry);
        }
        let mut scan_error = None;
        if found.is_none() {
            let err = GetLastError();
            if err != ERROR_NO_MORE_FILES && err != ERROR_SUCCESS {
                scan_error = Some(err);
            }
        }
        if let Some(name) = found {
            Ok(Some(name))
        } else if let Some(err) = scan_error {
            Err(err)
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn base_observations() -> Observations {
        Observations {
            state_hr: 0,
            state: Some(QUNS_ACCEPTS_NOTIFICATIONS),
            foreground: Some("explorer.exe".to_string()),
            game_mode: GameModeState::Off,
            fullscreen: false,
            running_match: None,
            process_error: None,
        }
    }

    fn allowed_fixture(foreground: &str) -> SuppressReport {
        let mut obs = base_observations();
        obs.foreground = Some(foreground.to_string());
        evaluate(&obs, &[], true)
    }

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
            game_mode: GameModeState::Off,
            fullscreen: false,
            running_match: None,
            process_error: None,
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
            game_mode: GameModeState::Enabled,
            fullscreen: true,
            running_match: Some("game.exe".into()),
            process_error: None,
            reason: Some(SuppressReason::UserNotificationState(
                QUNS_RUNNING_D3D_FULL_SCREEN,
            )),
        };
        let text = report.describe();
        assert!(text.contains("SUPPRESSED"), "{text}");
        assert!(text.contains("QUNS_RUNNING_D3D_FULL_SCREEN"), "{text}");
        assert!(text.contains("game_mode=enabled"), "{text}");
        assert!(text.contains("fullscreen"), "{text}");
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

    #[test]
    fn suppression_cache_honors_ttl() {
        assert_eq!(SUPPRESS_TTL_MS, 500);
        let ignore = vec!["Game.exe".to_string()];
        let mut suppressor = Suppressor::default();
        let calls = Cell::new(0);

        let first = suppressor
            .check_with(1_000, &ignore, true, |_, _| {
                calls.set(calls.get() + 1);
                allowed_fixture("first.exe")
            })
            .clone();
        assert_eq!(calls.get(), 1);

        // Within the TTL: cached report returned, probe not called.
        let cached = suppressor.check_with(1_499, &ignore, true, |_, _| {
            panic!("probe must not run inside TTL")
        });
        assert_eq!(cached, &first);
        assert_eq!(calls.get(), 1);

        // At exactly the TTL boundary the cache expires and probes again.
        let refreshed = suppressor.check_with(1_500, &ignore, true, |_, _| {
            calls.set(calls.get() + 1);
            allowed_fixture("second.exe")
        });
        assert_eq!(calls.get(), 2);
        assert_ne!(refreshed, &first);
        assert_eq!(refreshed.foreground.as_deref(), Some("second.exe"));
    }

    #[test]
    fn suppression_cache_invalidates_on_foreground_hwnd_change() {
        let ignore = vec!["Game.exe".to_string()];
        let mut suppressor = Suppressor::new(500);
        let calls = Cell::new(0);

        let _ = suppressor.check_with_hwnd(1_000, 0x100, &ignore, true, |_, _| {
            calls.set(calls.get() + 1);
            allowed_fixture("first.exe")
        });
        let _ = suppressor.check_with_hwnd(1_050, 0x100, &ignore, true, |_, _| {
            panic!("same HWND inside TTL must hit cache")
        });
        assert_eq!(calls.get(), 1);

        // Foreground window switched inside TTL: must re-probe immediately.
        let changed = suppressor.check_with_hwnd(1_100, 0x200, &ignore, true, |_, _| {
            calls.set(calls.get() + 1);
            allowed_fixture("second.exe")
        });
        assert_eq!(calls.get(), 2);
        assert_eq!(changed.foreground.as_deref(), Some("second.exe"));
    }

    #[test]
    fn suppression_cache_key_tracks_suppress_games_ignore_apps_and_invalidate() {
        let ignore = vec!["Game.exe".to_string()];
        let other = vec!["Other.exe".to_string()];
        let mut suppressor = Suppressor::new(500);
        let calls = Cell::new(0);

        let _ = suppressor.check_with(1_000, &ignore, true, |_, _| {
            calls.set(calls.get() + 1);
            allowed_fixture("a.exe")
        });
        let _ = suppressor.check_with(1_001, &ignore, true, |_, _| {
            panic!("same key must hit cache")
        });
        assert_eq!(calls.get(), 1);

        // Toggling suppress_games must re-probe immediately.
        let _ = suppressor.check_with(1_002, &ignore, false, |_, _| {
            calls.set(calls.get() + 1);
            allowed_fixture("b.exe")
        });
        assert_eq!(calls.get(), 2);
        let _ = suppressor.check_with(1_003, &ignore, false, |_, _| {
            panic!("same toggled key must hit cache")
        });

        // Changing ignore_apps must re-probe immediately too.
        let _ = suppressor.check_with(1_004, &other, false, |_, _| {
            calls.set(calls.get() + 1);
            allowed_fixture("c.exe")
        });
        assert_eq!(calls.get(), 3);

        // Explicit invalidation forces the next check to probe.
        suppressor.invalidate();
        let _ = suppressor.check_with(1_005, &other, false, |_, _| {
            calls.set(calls.get() + 1);
            allowed_fixture("d.exe")
        });
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn suppress_games_toggles_game_checks_but_not_presentation_or_query_failure() {
        // D3D full-screen notification state: game-gated.
        let mut obs = base_observations();
        obs.state = Some(QUNS_RUNNING_D3D_FULL_SCREEN);
        obs.foreground = Some("notepad.exe".into());
        assert_eq!(
            evaluate(&obs, &[], true).reason,
            Some(SuppressReason::UserNotificationState(
                QUNS_RUNNING_D3D_FULL_SCREEN
            ))
        );
        assert_eq!(evaluate(&obs, &[], false).reason, None);

        // Presentation mode is not a game; always suppressed.
        obs.state = Some(QUNS_PRESENTATION_MODE);
        assert_eq!(
            evaluate(&obs, &[], false).reason,
            Some(SuppressReason::UserNotificationState(
                QUNS_PRESENTATION_MODE
            ))
        );

        // Game Mode enabled + fullscreen foreground: game-gated.
        let mut obs = base_observations();
        obs.foreground = Some("notepad.exe".into());
        obs.game_mode = GameModeState::Enabled;
        obs.fullscreen = true;
        assert_eq!(
            evaluate(&obs, &[], true).reason,
            Some(SuppressReason::GameMode)
        );
        assert_eq!(evaluate(&obs, &[], false).reason, None);

        // Game Mode enabled alone (ordinary windowed desktop) must allow pops.
        obs.fullscreen = false;
        assert_eq!(evaluate(&obs, &[], true).reason, None);

        // Borderless/fullscreen without Game Mode: game-gated.
        let mut obs = base_observations();
        obs.foreground = Some("Borderless.exe".into());
        obs.fullscreen = true;
        assert_eq!(
            evaluate(&obs, &[], true).reason,
            Some(SuppressReason::FullscreenApp("Borderless.exe".into()))
        );
        assert_eq!(evaluate(&obs, &[], false).reason, None);

        // Running ignored process fallback: only fires when foreground is unknown.
        let ignore = vec!["Game.exe".to_string()];
        let mut obs = base_observations();
        obs.foreground = None;
        obs.running_match = Some("Game.exe".into());
        assert_eq!(
            evaluate(&obs, &ignore, true).reason,
            Some(SuppressReason::RunningIgnoredApp("Game.exe".into()))
        );
        assert_eq!(evaluate(&obs, &ignore, false).reason, None);
    }

    #[test]
    fn ignore_apps_matches_foreground_and_running_processes_case_insensitively() {
        let ignore = vec![
            "Adobe Premiere Pro.exe".to_string(),
            "VALORANT-Win64-Shipping.exe".to_string(),
        ];

        // Foreground match keeps working even when suppress_games is off.
        let mut obs = base_observations();
        obs.foreground = Some("valORANT-win64-shipping.EXE".into());
        assert_eq!(
            evaluate(&obs, &ignore, false).reason,
            Some(SuppressReason::IgnoredApp(
                "valORANT-win64-shipping.EXE".into()
            ))
        );

        // Known non-ignored foreground must NOT be falsely suppressed by a
        // background/minimized ignored process.
        let mut obs = base_observations();
        obs.foreground = Some("explorer.exe".into());
        obs.running_match = Some("adobe premiere pro.exe".into());
        assert_eq!(evaluate(&obs, &ignore, true).reason, None);

        // When foreground identity is unavailable (e.g. elevated/UIPI), the
        // running-process match fails closed.
        let mut obs = base_observations();
        obs.foreground = None;
        obs.running_match = Some("VALORANT-Win64-Shipping.exe".into());
        assert_eq!(
            evaluate(&obs, &ignore, true).reason,
            Some(SuppressReason::RunningIgnoredApp(
                "VALORANT-Win64-Shipping.exe".into()
            ))
        );

        // Non-matching names stay allowed.
        let mut obs = base_observations();
        obs.foreground = Some("notepad.exe".into());
        obs.running_match = Some("explorer.exe".into());
        assert_eq!(evaluate(&obs, &ignore, true).reason, None);
    }

    #[test]
    fn fail_closed_on_query_errors_game_mode_error_and_process_error() {
        // Notification query failure always fails closed, regardless of toggle.
        let mut obs = base_observations();
        obs.state_hr = -2147024891; // E_ACCESSDENIED as HRESULT
        obs.state = None;
        assert_eq!(
            evaluate(&obs, &[], true).reason,
            Some(SuppressReason::QueryFailed(-2147024891))
        );
        assert_eq!(
            evaluate(&obs, &[], false).reason,
            Some(SuppressReason::QueryFailed(-2147024891))
        );

        // Game Mode registry failure fails closed while game suppression is on.
        let mut obs = base_observations();
        obs.game_mode = GameModeState::QueryFailed(5);
        assert_eq!(
            evaluate(&obs, &[], true).reason,
            Some(SuppressReason::GameModeQueryFailed(5))
        );
        assert_eq!(evaluate(&obs, &[], false).reason, None);

        // Process enumeration failure fails closed when foreground identity is
        // unknown and game suppression is on.
        let mut obs = base_observations();
        obs.foreground = None;
        obs.process_error = Some(5);
        assert_eq!(
            evaluate(&obs, &[], true).reason,
            Some(SuppressReason::ProcessQueryFailed(5))
        );
        assert_eq!(evaluate(&obs, &[], false).reason, None);
    }

    #[test]
    fn unicode_case_folding_matches_ignore_apps_and_utf16() {
        let list = vec!["CaféApp.exe".to_string(), "ÜberTool.exe".to_string()];
        assert!(is_ignored_app("CAFÉAPP.EXE", &list));
        assert!(is_ignored_app("übertool.exe", &list));
        assert!(!is_ignored_app("other.exe", &list));

        let wide_cafe: Vec<u16> = "CAFÉAPP.EXE".encode_utf16().collect();
        let wide_uber: Vec<u16> = "übertool.exe".encode_utf16().collect();
        let wide_other: Vec<u16> = "explorer.exe".encode_utf16().collect();
        assert!(wide_matches_ignored_app(&wide_cafe, &list));
        assert!(wide_matches_ignored_app(&wide_uber, &list));
        assert!(!wide_matches_ignored_app(&wide_other, &list));

        let wide_class: Vec<u16> = "shell_traywnd".encode_utf16().collect();
        assert!(eq_wide_ascii_ignore_case(&wide_class, "Shell_TrayWnd"));
        assert!(!eq_wide_ascii_ignore_case(&wide_class, "Progman"));
    }

    #[test]
    fn rect_covers_monitor_handles_negative_multimonitor_degenerate_and_maximized() {
        // Primary monitor [0..1920, 0..1080].
        let primary = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(rect_covers_monitor(primary, primary, false));
        // Standard maximized captioned window must NOT be treated as fullscreen.
        assert!(!rect_covers_monitor(primary, primary, true));

        // Secondary monitor to the left [-1920..0, 0..1080] (negative coords).
        let left_mon = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let borderless_left = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        assert!(rect_covers_monitor(borderless_left, left_mon, false));
        assert!(!rect_covers_monitor(borderless_left, left_mon, true));

        // Secondary monitor above [0..1920, -1080..0].
        let top_mon = RECT {
            left: 0,
            top: -1080,
            right: 1920,
            bottom: 0,
        };
        assert!(rect_covers_monitor(top_mon, top_mon, false));

        // Degenerate zero/inverted rects must be rejected.
        let empty = RECT {
            left: 100,
            top: 100,
            right: 100,
            bottom: 200,
        };
        assert!(!rect_covers_monitor(empty, primary, false));
        assert!(!rect_covers_monitor(primary, empty, false));
    }

    #[test]
    fn game_mode_registry_status_mapping_is_fail_closed_on_errors() {
        assert_eq!(
            interpret_game_mode(ERROR_SUCCESS, 1),
            GameModeState::Enabled
        );
        assert_eq!(interpret_game_mode(ERROR_SUCCESS, 0), GameModeState::Off);
        // Missing per-user override is the normal default/off, not an error.
        assert_eq!(
            interpret_game_mode(ERROR_FILE_NOT_FOUND, 0),
            GameModeState::Off
        );
        // Any unexpected query error fails closed.
        assert_eq!(
            interpret_game_mode(5, 0),
            GameModeState::QueryFailed(5)
        );
    }
}
