//! CursorPop — shake the mouse in place to temporarily enlarge the cursor.
//!
//! Single-threaded message-loop architecture:
//!   * hidden message-only window  -> WM_INPUT raw mouse deltas (no hook)
//!   * hidden tray window          -> icon + right-click menu commands
//!   * WM_TIMER (only while animating) -> overlay frames
//!
//! At idle there is no timer, no overlay window, no GDI bitmap and no
//! pending allocations: the process sleeps in GetMessageW at 0.0% CPU.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod overlay;
mod raw_input;
mod shake;
mod suppress;
mod tray;

use std::mem::zeroed;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, SetProcessDPIAware, SetTimer, TranslateMessage, MSG,
    SW_SHOWNORMAL, WM_INPUT, WM_TIMER,
};

use config::Config;
use shake::ShakeDetector;
use tray::{Tray, TrayCommand};

const ANIM_TIMER_ID: usize = 0x51A7;
/// Extra guard after an animation settles before another pop may start.
const RETRIGGER_GUARD_MS: u64 = 200;

fn main() {
    // Must run before any window exists. Per-monitor DPI awareness keeps
    // GetCursorPos, the cursor bitmap size and the overlay window all in
    // the same physical pixels; without it the overlay would be offset on
    // scaled displays. This is a per-process runtime setting only.
    enable_dpi_awareness();

    // A second instance would register a second raw-input sink and tray
    // icon and pop twice per shake; exit quietly instead.
    let Some(_instance) = acquire_single_instance() else {
        return;
    };
    run();
}

/// Per-monitor v2 DPI awareness (Windows 10 1703+), falling back to system
/// DPI awareness on older builds. Never touches the registry.
fn enable_dpi_awareness() {
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            SetProcessDPIAware();
        }
    }
}

/// Named-mutex single-instance guard, released on exit.
struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                CloseHandle(self.0);
            }
        }
    }
}

fn acquire_single_instance() -> Option<InstanceGuard> {
    let name = wide("Local\\CursorPop.SingleInstance");
    unsafe {
        let handle = CreateMutexW(null(), 0, name.as_ptr());
        if handle.is_null() {
            // Cannot tell either way; let the app run.
            return Some(InstanceGuard(handle));
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return None;
        }
        Some(InstanceGuard(handle))
    }
}

fn run() {
    let cfg_path = config::default_path();
    let mut cfg: Config = match config::load_or_create(&cfg_path) {
        Ok((c, _created)) => c,
        // A broken config must never stop the tray app or be overwritten;
        // run with in-memory defaults until the user fixes or reloads it.
        Err(_) => config::load(&cfg_path).unwrap_or_default(),
    };

    let sink = match raw_input::RawInputSink::create() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut tray = match Tray::create(!cfg.enabled) {
        Ok(t) => t,
        Err(_) => return,
    };

    let sink_hwnd = sink.hwnd();
    let tray_hwnd = tray.hwnd();
    let mut detector = ShakeDetector::new(&cfg.sensitivity);
    let mut animator: Option<overlay::Animator> = None;
    let mut last_anim_end_ms: u64 = 0;
    let mut quit = false;

    unsafe {
        let mut msg: MSG = zeroed();
        while !quit {
            let r = GetMessageW(&mut msg, null_mut(), 0, 0);
            if r <= 0 {
                break; // WM_QUIT or error
            }

            // ---- Raw mouse input: zero-hop path -------------------------
            if msg.message == WM_INPUT && msg.hwnd == sink_hwnd {
                let now = GetTickCount64();
                // Stamp the delta with when Windows actually posted it
                // (msg.time), not when we got around to it: input that
                // queued behind the modal tray menu is stale, not "fast".
                let age = (now as u32).wrapping_sub(msg.time) as u64;
                let t_ms = now.saturating_sub(age);

                raw_input::handle_raw_message(msg.lParam, t_ms);

                if animator.is_none() && cfg.enabled {
                    raw_input::drain_into(|d| {
                        if animator.is_some() || !cfg.enabled {
                            return;
                        }
                        if !detector.push(d.dx as f32, d.dy as f32, d.t_ms) {
                            return;
                        }
                        if now.saturating_sub(last_anim_end_ms) < RETRIGGER_GUARD_MS {
                            return;
                        }
                        if suppress::check(&cfg.ignore_apps).is_some() {
                            return;
                        }
                        if let Ok(a) = overlay::Animator::start(cfg.max_scale, cfg.hold_ms, now) {
                            animator = Some(a);
                            if SetTimer(tray_hwnd, ANIM_TIMER_ID, overlay::FRAME_INTERVAL_MS, None) == 0 {
                                // Could not arm the frame timer: tear the
                                // overlay down immediately rather than leave
                                // it frozen on screen.
                                animator = None;
                                last_anim_end_ms = now;
                            }
                        }
                    });
                } else {
                    // Animating or paused: discard deltas so the queue
                    // never grows and old motion cannot trigger later.
                    raw_input::drain_into(|_| {});
                }
                continue;
            }

            // ---- Animation tick (only exists while animating) -----------
            if msg.message == WM_TIMER && msg.wParam == ANIM_TIMER_ID {
                let now = GetTickCount64();
                let finished = match animator.as_mut() {
                    Some(a) => !a.step(now),
                    None => true,
                };
                if finished {
                    KillTimer(tray_hwnd, ANIM_TIMER_ID);
                    // Dropping the animator destroys the layered window and
                    // frees the DIB + memory DC: back to zero idle allocation.
                    animator = None;
                    last_anim_end_ms = now;
                    detector.reset();
                }
                continue;
            }

            // ---- Everything else (tray callbacks, menu, etc.) -----------
            TranslateMessage(&msg);
            DispatchMessageW(&msg);

            let mut had_command = false;
            while let Some(cmd) = tray::poll_command() {
                had_command = true;
                match cmd {
                    TrayCommand::TogglePause => {
                        cfg.enabled = !cfg.enabled;
                        tray.set_paused(!cfg.enabled);
                        detector.reset_all();
                    }
                    TrayCommand::OpenConfig => open_in_default_editor(&cfg_path),
                    TrayCommand::ReloadConfig => {
                        if let Ok((fresh, _)) = config::load_or_create(&cfg_path) {
                            cfg = fresh;
                            detector = ShakeDetector::new(&cfg.sensitivity);
                            tray.set_paused(!cfg.enabled);
                        }
                    }
                    TrayCommand::Quit => quit = true,
                }
            }
            if had_command {
                // Anything that queued while a menu was open is stale.
                detector.reset();
            }
        }
    }

    // Deterministic teardown: overlay + GDI first, then tray icon, then sink.
    drop(animator);
    drop(tray);
    drop(sink);
}

/// Open `config.toml` with the user's default `.toml` handler (creating the
/// default file first if it was deleted).
fn open_in_default_editor(path: &Path) {
    if !path.exists() {
        let _ = config::load_or_create(path);
    }
    let verb = wide("open");
    let file = wide(&path.to_string_lossy());
    unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        );
    }
}

/// UTF-16, NUL-terminated.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
