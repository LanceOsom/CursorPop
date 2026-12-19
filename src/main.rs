//! CursorPop — shake the mouse in place to temporarily enlarge the cursor.
//!
//! Single-threaded message-loop architecture:
//!   * hidden message-only window  -> WM_INPUT raw mouse deltas (no hook)
//!   * hidden tray window          -> icon + right-click menu commands
//!   * while animating only        -> high-res `Instant` timing with
//!                                    `DwmFlush` (or `Instant` deadline)
//!                                    pacing; no `WM_TIMER` at all
//!
//! At idle there is no timer, no overlay window, no GDI bitmap and no
//! pending allocations: the process sleeps in GetMessageW at 0.0% CPU.
//!
//! Diagnostics: pass `--debug` to write a trace to
//! `%TEMP%\cursorpop-debug.log` (startup, raw deltas, shake verdicts,
//! suppression state, overlay `UpdateLayeredWindow` results and error
//! codes). Without `--debug` every log site is one relaxed atomic load and
//! no file is opened or written.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod debug;
mod overlay;
mod raw_input;
mod shake;
mod suppress;
mod tray;

use std::io;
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
    DispatchMessageW, GetMessageW, MessageBoxW, PeekMessageW, SetProcessDPIAware, TranslateMessage,
    MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MSG, PM_REMOVE, SW_SHOWNORMAL, WM_INPUT,
    WM_QUIT,
};

use config::Config;
use shake::{PushOutcome, ShakeDetector};
use tray::{Tray, TrayCommand};

/// Extra guard after an animation settles before another pop may start.
const RETRIGGER_GUARD_MS: u64 = 200;
/// Debug trace: minimum interval between detector-reject log lines.
const SHAKE_REJECT_LOG_INTERVAL_MS: u64 = 250;
/// Debug trace: how often suppression state is sampled while moving.
const SUPPRESS_SAMPLE_INTERVAL_MS: u64 = 1000;
/// Debug trace: re-log an unchanged suppression state at least this often.
const SUPPRESS_HEARTBEAT_MS: u64 = 5000;

fn main() {
    // `--debug` is opt-in and parsed before anything else so the trace
    // captures startup. When omitted, no log file is opened or written.
    let debug_flag = std::env::args_os().any(|a| a == "--debug");
    let log_path = debug::init(debug_flag);
    dlog!(
        "main: CursorPop {} starting pid={} debug={} log={:?}",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        debug_flag,
        log_path
    );

    // Must run before any window exists. Per-monitor DPI awareness keeps
    // GetCursorPos, the cursor bitmap size and the overlay window all in
    // the same physical pixels; without it the overlay would be offset on
    // scaled displays. This is a per-process runtime setting only.
    let dpi = enable_dpi_awareness();
    dlog!("main: DPI awareness = {dpi}");

    // A second instance would register a second raw-input sink and tray
    // icon and pop twice per shake; exit quietly instead.
    let Some(_instance) = acquire_single_instance() else {
        dlog!("main: another CursorPop instance already holds the single-instance mutex - exiting");
        return;
    };
    run();
    dlog!("main: exited cleanly");
}

/// Per-monitor v2 DPI awareness (Windows 10 1703+), falling back to system
/// DPI awareness on older builds. Never touches the registry.
fn enable_dpi_awareness() -> &'static str {
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0 {
            "per-monitor-v2"
        } else if SetProcessDPIAware() != 0 {
            "system"
        } else {
            "none (both calls failed)"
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
            dlog!(
                "main: CreateMutexW failed: {} (continuing without single-instance guard)",
                io::Error::last_os_error()
            );
            return Some(InstanceGuard(handle));
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return None;
        }
        Some(InstanceGuard(handle))
    }
}

/// A startup failure the user must see: never exit silently.
fn fatal_dialog(title: &str, message: &str) {
    let title_w = wide(title);
    let text_w = wide(message);
    unsafe {
        MessageBoxW(
            null_mut(),
            text_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
        );
    }
}

fn run() {
    let cfg_path = config::default_path();
    dlog!("config: path={}", cfg_path.display());
    let mut cfg: Config = match config::load_or_create(&cfg_path) {
        Ok((c, created)) => {
            dlog!(
                "config: {}",
                if created {
                    "generated default config.toml"
                } else {
                    "loaded existing config.toml (v1 defaults migrated if needed)"
                }
            );
            c
        }
        // A broken config must never stop the tray app or be overwritten;
        // run with in-memory defaults until the user fixes or reloads it.
        Err(e) => {
            dlog!("config: load_or_create failed: {e} - file left untouched, trying read-only load");
            match config::load(&cfg_path) {
                Ok(c) => {
                    dlog!("config: read-only load succeeded");
                    c
                }
                Err(e2) => {
                    dlog!("config: still unreadable ({e2}) - running with in-memory defaults");
                    Config::default()
                }
            }
        }
    };
    log_config(&cfg);

    let sink = match raw_input::RawInputSink::create() {
        Ok(s) => s,
        Err(e) => {
            dlog!("main: raw input sink init FAILED: {e}");
            fatal_dialog(
                "CursorPop - raw input unavailable",
                &format!(
                    "CursorPop could not register for raw mouse input:\n\n{e}\n\nThe tray app cannot detect shakes and will exit."
                ),
            );
            return;
        }
    };
    let mut tray = match Tray::create(!cfg.enabled) {
        Ok(t) => t,
        Err(e) => {
            dlog!("main: tray init FAILED: {e}");
            fatal_dialog(
                "CursorPop - tray icon unavailable",
                &format!(
                    "CursorPop could not add its notification-area icon:\n\n{e}\n\nCursorPop will exit."
                ),
            );
            return;
        }
    };

    dlog!(
        "main: startup complete - sink hwnd=0x{:X}, tray hwnd=0x{:X}, enabled={}, max_scale={}, hold_ms={}, arrow_only_pop={}, suppress_games={}",
        sink.hwnd() as usize,
        tray.hwnd() as usize,
        cfg.enabled,
        cfg.max_scale,
        cfg.hold_ms,
        cfg.arrow_only_pop,
        cfg.suppress_games
    );
    let mut suppressor = suppress::Suppressor::default();
    if debug::enabled() {
        // Startup snapshot of what Windows reports for suppression.
        let report =
            suppressor.check(unsafe { GetTickCount64() }, &cfg.ignore_apps, cfg.suppress_games);
        dlog!("suppress: startup {}", report.describe());
    }

    let sink_hwnd = sink.hwnd();
    let mut detector = ShakeDetector::new(&cfg.sensitivity);
    let mut animator: Option<overlay::Animator> = None;
    let mut last_anim_end_ms: u64 = 0;
    // Debug-only throttling state; untouched (and allocation-free) unless
    // `--debug` is active.
    let mut last_shake_log_ms: u64 = 0;
    let mut last_shake_tag: Option<&'static str> = None;
    let mut last_suppress_sample_ms: u64 = 0;
    let mut last_suppress_log_ms: u64 = 0;
    let mut last_suppress_desc: Option<String> = None;
    let mut quit = false;

    unsafe {
        let mut msg: MSG = zeroed();
        while !quit {
            // Idle: block in GetMessageW (no timer, 0% CPU). While an overlay
            // is animating: poll every queued message without blocking, then
            // render one frame and wait for the next frame slot below.
            let was_idle = animator.is_none();
            loop {
                let r = if animator.is_some() {
                    PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE)
                } else {
                    GetMessageW(&mut msg, null_mut(), 0, 0)
                };
                if r == 0 {
                    break; // message queue drained while animating
                }
                if r < 0 {
                    dlog!("main: GetMessageW failed: {}", io::Error::last_os_error());
                    quit = true;
                    break;
                }
                if msg.message == WM_QUIT {
                    quit = true;
                    break;
                }

                // ---- Raw mouse input: zero-hop path ---------------------
                if msg.message == WM_INPUT && msg.hwnd == sink_hwnd {
                    let now = GetTickCount64();
                    // Stamp the delta with when Windows actually posted it
                    // (msg.time), not when we got around to it: input that
                    // queued behind the modal tray menu is stale, not "fast".
                    let age = (now as u32).wrapping_sub(msg.time) as u64;
                    let t_ms = now.saturating_sub(age);
                    dlog!(
                        "loop: WM_INPUT wParam=0x{:X} (code {} = {}) age={age} ms",
                        msg.wParam,
                        msg.wParam & 0xFF,
                        if msg.wParam & 0xFF == 0 {
                            "RIM_INPUT"
                        } else {
                            "RIM_INPUTSINK"
                        }
                    );

                    raw_input::handle_raw_message(msg.lParam, t_ms);

                    if debug::enabled() {
                        sample_suppression(
                            now,
                            &cfg.ignore_apps,
                            cfg.suppress_games,
                            &mut suppressor,
                            &mut last_suppress_sample_ms,
                            &mut last_suppress_log_ms,
                            &mut last_suppress_desc,
                        );
                    }

                    if animator.is_none() && cfg.enabled {
                        raw_input::drain_into(|d| {
                            if animator.is_some() || !cfg.enabled {
                                return;
                            }
                            let outcome =
                                detector.push_detailed(d.dx as f32, d.dy as f32, d.t_ms);
                            if outcome != PushOutcome::Triggered {
                                if debug::enabled() {
                                    let tag = outcome.kind();
                                    if last_shake_tag != Some(tag)
                                        || now.saturating_sub(last_shake_log_ms)
                                            >= SHAKE_REJECT_LOG_INTERVAL_MS
                                    {
                                        last_shake_tag = Some(tag);
                                        last_shake_log_ms = now;
                                        dlog!(
                                            "shake: no trigger ({outcome:?}) for dx={} dy={}",
                                            d.dx,
                                            d.dy
                                        );
                                    }
                                }
                                return;
                            }
                            last_shake_tag = None;
                            dlog!(
                                "shake: TRIGGER on dx={} dy={} t_ms={} (event age vs now: {} ms)",
                                d.dx,
                                d.dy,
                                d.t_ms,
                                now.saturating_sub(d.t_ms)
                            );
                            if now.saturating_sub(last_anim_end_ms) < RETRIGGER_GUARD_MS {
                                dlog!(
                                    "shake: trigger ignored - inside {RETRIGGER_GUARD_MS} ms post-animation guard ({} ms since last finish)",
                                    now.saturating_sub(last_anim_end_ms)
                                );
                                // Re-arm so the next valid burst is not
                                // swallowed by a stale cooldown/consumed run.
                                detector.reset_all();
                                return;
                            }
                            // arrow_only_pop: skip link hands, text I-beams,
                            // wait/appstarting, resize/crosshair and every
                            // other non-arrow cursor without enlarging it.
                            let kind = overlay::active_cursor_kind();
                            if !overlay::should_pop_cursor(cfg.arrow_only_pop, kind) {
                                dlog!(
                                    "shake: trigger skipped - arrow_only_pop={} and active cursor is {:?}",
                                    cfg.arrow_only_pop,
                                    kind
                                );
                                detector.reset_all();
                                return;
                            }
                            let report =
                                suppressor.check(now, &cfg.ignore_apps, cfg.suppress_games);
                            dlog!("suppress: {}", report.describe());
                            if report.reason.is_some() {
                                dlog!("shake: trigger SUPPRESSED by {:?}", report.reason);
                                detector.reset_all();
                                return;
                            }
                            if !start_pop(&cfg, now, &mut animator) {
                                last_anim_end_ms = now;
                                detector.reset_all();
                            }
                        });
                    } else {
                        // Animating or paused: discard deltas so the queue
                        // never grows and old motion cannot trigger later.
                        raw_input::drain_into(|_| {});
                    }
                } else {
                    // ---- Everything else (tray callbacks, menu, etc.) ----
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);

                    let mut had_command = false;
                    while let Some(cmd) = tray::poll_command() {
                        had_command = true;
                        match cmd {
                            TrayCommand::TestPop => {
                                let now = GetTickCount64();
                                let kind = overlay::active_cursor_kind();
                                dlog!(
                                    "tray: Test Pop - triggering overlay immediately at the current cursor position (shake + suppression + arrow_only_pop filter bypassed; active cursor {:?})",
                                    kind
                                );
                                if start_pop(&cfg, now, &mut animator) {
                                    dlog!("tray: Test Pop started");
                                } else {
                                    dlog!("tray: Test Pop FAILED to start the overlay (see overlay error above)");
                                    if animator.is_none() {
                                        last_anim_end_ms = now;
                                    }
                                }
                            }
                            TrayCommand::TogglePause => {
                                cfg.enabled = !cfg.enabled;
                                tray.set_paused(!cfg.enabled);
                                detector.reset_all();
                                dlog!("tray: Pause/Resume -> enabled={}", cfg.enabled);
                            }
                            TrayCommand::OpenConfig => {
                                dlog!("tray: Open config.toml ({})", cfg_path.display());
                                open_in_default_editor(&cfg_path);
                            }
                            TrayCommand::ReloadConfig => match config::load_or_create(&cfg_path) {
                                Ok((fresh, _)) => {
                                    dlog!("tray: Reload Config succeeded");
                                    log_config(&fresh);
                                    cfg = fresh;
                                    detector = ShakeDetector::new(&cfg.sensitivity);
                                    suppressor.invalidate();
                                    tray.set_paused(!cfg.enabled);
                                }
                                Err(e) => {
                                    dlog!(
                                        "tray: Reload Config FAILED ({e}) - keeping the previous settings"
                                    );
                                }
                            },
                            TrayCommand::Quit => {
                                dlog!("tray: Quit");
                                quit = true;
                            }
                        }
                    }
                    if had_command {
                        // Anything that queued while a menu was open is stale.
                        detector.reset();
                    }
                }

                if quit {
                    break;
                }
                // Idle path handled exactly one blocking message; loop back
                // to either block again or render a newly started pop.
                if was_idle {
                    break;
                }
            }

            if quit {
                break;
            }

            // ---- Animation frame (only exists while animating) -----------
            if let Some(a) = animator.as_mut() {
                // High-resolution elapsed time (`Instant` / QPC) drives the
                // spring; no WM_TIMER quantization.
                let finished = !a.step();
                if finished {
                    // Dropping the animator destroys the layered window,
                    // frees the DIB + memory DC and drops the pacer: back to
                    // zero idle allocation, with no timer to kill.
                    animator = None;
                    last_anim_end_ms = GetTickCount64();
                    // Re-arm completely: clearing buckets plus any leftover
                    // detector cooldown lets a new wiggle shortly after the
                    // pop settles trigger instead of returning Cooldown.
                    detector.reset_all();
                    dlog!(
                        "anim: animation settled - overlay destroyed and high-res pacer dropped (no timer at idle)"
                    );
                } else {
                    // Wait for the next frame slot: DwmFlush when composition
                    // is available, otherwise an Instant deadline (~16.7 ms).
                    // Messages queue briefly and are drained at loop top.
                    a.wait_next_frame();
                }
            }
        }
    }

    // Deterministic teardown: overlay + GDI first, then tray icon, then sink.
    drop(animator);
    drop(tray);
    drop(sink);
}

/// Start (or restart) the pop animation. Timing is high-resolution `Instant`
/// inside the animator and pacing is `DwmFlush` (or an `Instant` deadline)
/// while it runs; there is no OS timer to arm or kill. On failure the fresh
/// animator is dropped immediately, so no window or GDI object leaks.
fn start_pop(cfg: &Config, now: u64, animator: &mut Option<overlay::Animator>) -> bool {
    let a = match overlay::Animator::start(cfg.max_scale, cfg.hold_ms, now) {
        Ok(a) => a,
        Err(e) => {
            dlog!("anim: Animator::start failed: {e}");
            return false;
        }
    };
    *animator = Some(a);
    dlog!(
        "anim: overlay started at t={now} (max_scale={}, hold_ms={}) - Instant timing, DwmFlush/Instant pacing",
        cfg.max_scale,
        cfg.hold_ms
    );
    true
}

/// `--debug` only: sample suppression state while the mouse is moving and
/// log it when it changes (or every few seconds as a heartbeat).
fn sample_suppression(
    now: u64,
    ignore_apps: &[String],
    suppress_games: bool,
    suppressor: &mut suppress::Suppressor,
    last_sample_ms: &mut u64,
    last_log_ms: &mut u64,
    last_desc: &mut Option<String>,
) {
    if now.saturating_sub(*last_sample_ms) < SUPPRESS_SAMPLE_INTERVAL_MS {
        return;
    }
    *last_sample_ms = now;
    let report = suppressor.check(now, ignore_apps, suppress_games);
    let desc = report.describe();
    let changed = last_desc.as_deref() != Some(desc.as_str());
    if changed || now.saturating_sub(*last_log_ms) >= SUPPRESS_HEARTBEAT_MS {
        dlog!("suppress: {}", desc);
        *last_desc = Some(desc);
        *last_log_ms = now;
    }
}

/// `--debug` only: dump the active configuration in one line.
fn log_config(cfg: &Config) {
    if !debug::enabled() {
        return;
    }
    let s = &cfg.sensitivity;
    dlog!(
        "config: version={:?} enabled={} max_scale={} hold_ms={} arrow_only_pop={} suppress_games={} ignore_apps={:?}",
        cfg.config_version,
        cfg.enabled,
        cfg.max_scale,
        cfg.hold_ms,
        cfg.arrow_only_pop,
        cfg.suppress_games,
        cfg.ignore_apps
    );
    dlog!(
        "config: sensitivity window_ms={} min_velocity={} min_step_px={} min_reversals={} max_box_px={}",
        s.window_ms,
        s.min_velocity,
        s.min_step_px,
        s.min_reversals,
        s.max_box_px
    );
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
        let h = ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        );
        if (h as usize) <= 32 {
            dlog!(
                "main: ShellExecuteW(open {}) failed, code={}",
                path.display(),
                h as usize
            );
        } else {
            dlog!("main: opened config.toml in the default editor");
        }
    }
}

/// UTF-16, NUL-terminated.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
