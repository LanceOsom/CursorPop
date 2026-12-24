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
mod imaging;
mod mag;
mod overlay;
mod raw_input;
mod shake;
mod suppress;
mod timeline;
mod tray;

use std::cell::RefCell;
use std::io;
use std::mem::zeroed;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::rc::Rc;

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, SetProcessWorkingSetSize,
};
use windows_sys::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MessageBoxW, PeekMessageW, SetProcessDPIAware, TranslateMessage,
    MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MSG, PM_REMOVE, SW_SHOWNORMAL,
    WM_CONTEXTMENU, WM_INPUT, WM_QUIT, WM_RBUTTONUP,
};

use config::Config;
use shake::ShakeDetector;
use tray::{Tray, TrayCommand};

/// Extra guard after an animation settles before another pop may start.
const RETRIGGER_GUARD_MS: u64 = 200;
/// Cap messages drained per animation frame so high-polling (1000 Hz) raw input
/// streams can never starve `Animator::step()` during `Grow`, `Hold`, or `Shrink`.
const MAX_MSGS_PER_FRAME: usize = 64;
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
    // scaled displays. The embedded manifest sets the default before startup;
    // verify the effective thread context and retain older-build fallbacks.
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
        // The process manifest already sets the default on supported Windows.
        // Setting it again can fail with ERROR_ACCESS_DENIED even though the
        // current thread is correctly per-monitor-v2 aware.
        if AreDpiAwarenessContextsEqual(
            GetThreadDpiAwarenessContext(),
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        ) != 0 {
            return "per-monitor-v2";
        }
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if AreDpiAwarenessContextsEqual(
            GetThreadDpiAwarenessContext(),
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        ) != 0 {
            return "per-monitor-v2";
        }
        let _ = SetProcessDPIAware();
        if AreDpiAwarenessContextsEqual(
            GetThreadDpiAwarenessContext(),
            DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
        ) != 0 {
            "system"
        } else {
            "unexpected DPI context"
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
    unsafe {
        let handle = CreateMutexW(null(), 0, w!("Local\\CursorPop.SingleInstance"));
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
            dlog!(
                "config: load_or_create failed: {e} - file left untouched, running with in-memory defaults"
            );
            Config::default()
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
        "main: startup complete - sink hwnd=0x{:X}, tray hwnd=0x{:X}, enabled={}, max_scale={}, hold_ms={}, arrow_only_pop={}, hide_cursor_during_pop={}, suppress_games={}",
        sink.hwnd() as usize,
        tray.hwnd() as usize,
        cfg.enabled,
        cfg.max_scale,
        cfg.hold_ms,
        cfg.arrow_only_pop,
        cfg.hide_cursor_during_pop,
        cfg.suppress_games
    );
    let mut suppressor = suppress::Suppressor::default();
    if debug::enabled() {
        // Startup snapshot of what Windows reports for suppression.
        let report =
            suppressor.check(unsafe { GetTickCount64() }, &cfg.ignore_apps, cfg.suppress_games);
        dlog!("suppress: startup {report}");
    }

    // Release temporary startup pages once before settling into idle GetMessageW.
    trim_working_set();
    log_memory("startup");

    let sink_hwnd = sink.hwnd();
    let tray_hwnd = tray.hwnd();
    let mut detector = ShakeDetector::new(&cfg.sensitivity);
    let mag_session = mag::MagCursorSession::new_shared();
    let mut animator: Option<overlay::Animator> = None;
    let mut last_anim_end_ms: u64 = 0;
    // Debug-only throttling state; untouched (and allocation-free) unless
    // `--debug` is active.
    let mut last_shake_log_ms: u64 = 0;
    let mut last_shake_tag: Option<&'static str> = None;
    let mut last_suppress_sample_ms: u64 = 0;
    let mut last_suppress_log_ms: u64 = 0;
    let mut last_suppress_report: Option<suppress::SuppressReport> = None;
    let mut quit = false;

    unsafe {
        let mut msg: MSG = zeroed();
        while !quit {
            // Idle: block in GetMessageW (no timer, 0% CPU). While an overlay
            // is animating: poll every queued message without blocking, then
            // render one frame and wait for the next frame slot below.
            let was_idle = animator.is_none();
            let mut drained_this_frame: usize = 0;
            loop {
                let r = if animator.is_some() {
                    if drained_this_frame >= MAX_MSGS_PER_FRAME {
                        break; // yield to render the next animation frame
                    }
                    let pr = PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE);
                    if pr == 0 {
                        break; // message queue drained while animating
                    }
                    drained_this_frame += 1;
                    pr
                } else {
                    let gr = GetMessageW(&mut msg, null_mut(), 0, 0);
                    if gr == 0 {
                        quit = true; // WM_QUIT received at idle
                        break;
                    }
                    gr
                };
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
                    let age = message_age_ms(now, msg.time);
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
                            &mut last_suppress_report,
                        );
                    }

                    if cfg.enabled {
                        if let Some(a) = animator.as_mut() {
                            // Active pop: refresh hold countdown while shake
                            // energy persists, and allow smooth mid-shrink
                            // re-inflation on a short follow-up burst.
                            raw_input::drain_into(|d| {
                                a.notify_motion(d.dx as f32, d.dy as f32, d.t_ms);
                                if a.can_reinflate() {
                                    if let Some(trig) =
                                        detector.push_reinflate(d.dx as f32, d.dy as f32, d.t_ms)
                                    {
                                        let obs = overlay::observe_active_cursor_for(
                                            a.is_hiding_system_cursor(),
                                        );
                                        match obs.resolve(cfg.arrow_only_pop) {
                                            overlay::CursorResolution::Hidden => {
                                                overlay::log_rejected_cursor("reinflate", &obs);
                                                detector.reset_all();
                                                return;
                                            }
                                            overlay::CursorResolution::Use {
                                                hcursor,
                                                substituted,
                                            } => {
                                                if substituted {
                                                    overlay::log_substituted_cursor(
                                                        "reinflate",
                                                        &obs,
                                                        hcursor,
                                                    );
                                                }
                                            }
                                        }
                                        let report = suppressor.check(
                                            now,
                                            &cfg.ignore_apps,
                                            cfg.suppress_games,
                                        );
                                        if report.reason.is_some() {
                                            dlog!("shake: reinflate SUPPRESSED by {:?}", report.reason);
                                            detector.reset_all();
                                            return;
                                        }
                                        if a.reinflate_with_velocity(trig.velocity) {
                                            dlog!(
                                                "anim: mid-shrink reinflate triggered (vel={:.0})",
                                                trig.velocity
                                            );
                                        }
                                        detector.reset_all();
                                    }
                                } else {
                                    detector.reset();
                                }
                            });
                        } else {
                            raw_input::drain_into(|d| {
                                if animator.is_some() || !cfg.enabled {
                                    return;
                                }
                                let outcome =
                                    detector.push_detailed_peek(d.dx as f32, d.dy as f32, d.t_ms);
                                let Some(trigger) = outcome.trigger() else {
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
                                };
                                last_shake_tag = None;
                                dlog!(
                                    "shake: TRIGGER on dx={} dy={} vel={:.0} t_ms={} (event age vs now: {} ms)",
                                    d.dx,
                                    d.dy,
                                    trigger.velocity,
                                    d.t_ms,
                                    now.saturating_sub(d.t_ms)
                                );
                                handle_shake_trigger(
                                    &cfg,
                                    trigger,
                                    now,
                                    &mut suppressor,
                                    &mut detector,
                                    &mut animator,
                                    &mag_session,
                                    &mut last_anim_end_ms,
                                );
                            });
                        }
                    } else {
                        // Paused: discard deltas so the queue never grows.
                        raw_input::clear();
                    }
                } else {
                    // ---- Everything else (tray callbacks, menu, etc.) ----
                    let is_tray_callback =
                        msg.hwnd == tray_hwnd && msg.message == tray::TRAY_CALLBACK_MSG;
                    if animator.is_some()
                        && is_modal_tray_menu_trigger(
                            msg.hwnd,
                            tray_hwnd,
                            msg.message,
                            msg.lParam,
                        )
                    {
                        // Never leave an overlay frozen on screen behind a modal TrackPopupMenu.
                        animator = None;
                        last_anim_end_ms = GetTickCount64();
                        raw_input::clear();
                        detector.reset_all();
                        dlog!("anim: cancelled overlay before opening modal tray menu");
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);

                    let mut had_command = false;
                    while let Some(cmd) = tray::poll_command() {
                        had_command = true;
                        match cmd {
                            TrayCommand::TestPop => {
                                let now = GetTickCount64();
                                if debug::enabled() {
                                    let obs = overlay::observe_active_cursor();
                                    dlog!(
                                        "tray: Test Pop - triggering overlay immediately at the current cursor position (shake + suppression + arrow_only_pop filter bypassed; active cursor {:?} reason={})",
                                        obs.kind,
                                        obs.reason
                                    );
                                }
                                match overlay::Animator::start(
                                    pop_config(&cfg),
                                    false,
                                    cfg.hide_cursor_during_pop,
                                    Rc::clone(&mag_session),
                                    timeline::DEFAULT_MAX_VELOCITY_FOR_FULL_SCALE,
                                    now,
                                ) {
                                    Ok(a) => {
                                        animator = Some(a);
                                        dlog!("tray: Test Pop started");
                                    }
                                    Err(overlay::StartError::Filtered) => {
                                        // arrow_only_pop=false never filters.
                                    }
                                    Err(overlay::StartError::CaptureFailed) => {
                                        dlog!("tray: Test Pop failed - live cursor bitmap unreadable or empty");
                                    }
                                    Err(overlay::StartError::Io(e)) => {
                                        dlog!(
                                            "tray: Test Pop FAILED to start the overlay: {e}"
                                        );
                                        if animator.is_none() {
                                            last_anim_end_ms = now;
                                        }
                                    }
                                }
                            }
                            TrayCommand::TogglePause => {
                                cfg.enabled = !cfg.enabled;
                                if !cfg.enabled {
                                    animator = None;
                                }
                                tray.set_paused(!cfg.enabled);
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
                                    if !cfg.enabled {
                                        animator = None;
                                    }
                                    if !cfg.hide_cursor_during_pop {
                                        if let Some(a) = animator.as_mut() {
                                            a.release_mag_cursor();
                                        }
                                        mag_session.borrow_mut().unload();
                                    }
                                    detector = ShakeDetector::new(&cfg.sensitivity);
                                    suppressor.invalidate();
                                    last_suppress_report = None;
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
                    if is_tray_callback || had_command {
                        // Anything that queued around a tray click/menu is stale.
                        raw_input::clear();
                        detector.reset_all();
                    }
                }

                if quit {
                    break;
                }
                // Idle path handled exactly one blocking message; loop back
                // to either block again or render a newly started pop.
                // Also exit the drain loop immediately if `animator` was
                // cleared mid-drain so we never enter GetMessageW unexpectedly.
                if was_idle || animator.is_none() {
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
                let prev_phase = a.phase_kind();
                let prev_can_reinflate = a.can_reinflate();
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
                    raw_input::clear();
                    detector.reset_all();
                    trim_working_set();
                    log_memory("post-settle");
                    dlog!(
                        "anim: animation settled - overlay destroyed and high-res pacer dropped (no timer at idle)"
                    );
                } else {
                    let next_phase = a.phase_kind();
                    let next_can_reinflate = a.can_reinflate();
                    if prev_phase != next_phase {
                        match next_phase {
                            timeline::PhaseKind::Shrink => {
                                raw_input::clear();
                                detector.arm_reinflate_after(GetTickCount64());
                            }
                            timeline::PhaseKind::Hold
                            | timeline::PhaseKind::Grow
                            | timeline::PhaseKind::Done => {
                                detector.reset();
                            }
                        }
                    } else if should_rearm_reinflate_window(prev_can_reinflate, next_can_reinflate)
                    {
                        // Flush deltas queued during early Shrink (0..20%) so
                        // only fresh motion after reinflate opens can bounce back.
                        detector.arm_reinflate_after(GetTickCount64());
                    }
                    // Wait for the next frame slot: DwmFlush when composition
                    // is available, otherwise an Instant deadline (~16.7 ms).
                    // Messages queue briefly and are drained at loop top.
                    a.wait_next_frame();
                }
            }
        }
    }

    // Deterministic teardown: overlay + mag cursor first, unload DLL, then tray/sink.
    drop(animator);
    mag_session.borrow_mut().unload();
    drop(mag_session);
    drop(tray);
    drop(sink);
}

fn pop_config(cfg: &Config) -> timeline::PopConfig {
    timeline::PopConfig {
        max_scale: cfg.max_scale,
        min_pop_scale: timeline::DEFAULT_MIN_POP_SCALE,
        min_velocity: cfg.sensitivity.min_velocity,
        max_velocity_for_full_scale: timeline::DEFAULT_MAX_VELOCITY_FOR_FULL_SCALE,
        grow_ms: cfg.grow_ms as f32,
        hold_ms: cfg.hold_ms as f32,
        shrink_ms: cfg.shrink_ms as f32,
        drop_shadow: cfg.drop_shadow,
        hold_refresh_velocity: cfg.sensitivity.min_velocity.max(450.0),
    }
}

/// Consolidated shake-trigger gatekeeper: retrigger guard, strict
/// `arrow_only_pop` pre-check, cached suppression check, and atomic pop start.
fn handle_shake_trigger(
    cfg: &Config,
    trigger: shake::ShakeTrigger,
    now: u64,
    suppressor: &mut suppress::Suppressor,
    detector: &mut ShakeDetector,
    animator: &mut Option<overlay::Animator>,
    mag_session: &Rc<RefCell<mag::MagCursorSession>>,
    last_anim_end_ms: &mut u64,
) {
    if now.saturating_sub(*last_anim_end_ms) < RETRIGGER_GUARD_MS {
        dlog!(
            "shake: trigger ignored - inside {RETRIGGER_GUARD_MS} ms post-animation guard ({} ms since last finish)",
            now.saturating_sub(*last_anim_end_ms)
        );
        detector.reset_all();
        return;
    }

    // Fast pre-check before running OS suppression probes: reject hidden/null
    // cursors immediately without touching Toolhelp or creating an overlay.
    // Visible non-arrow cursors (e.g., IDC_IBEAM / IDC_HAND) resolve to the
    // live system arrow when `arrow_only_pop = true` and trigger on first try.
    let obs = overlay::observe_active_cursor();
    if matches!(
        obs.resolve(cfg.arrow_only_pop),
        overlay::CursorResolution::Hidden
    ) {
        overlay::log_rejected_cursor("trigger", &obs);
        detector.reset_all();
        return;
    }

    let report = suppressor.check(now, &cfg.ignore_apps, cfg.suppress_games);
    dlog!("suppress: {report}");
    if report.reason.is_some() {
        dlog!("shake: trigger SUPPRESSED by {:?}", report.reason);
        detector.reset_all();
        return;
    }

    match overlay::Animator::start(
        pop_config(cfg),
        cfg.arrow_only_pop,
        cfg.hide_cursor_during_pop,
        Rc::clone(mag_session),
        trigger.velocity,
        now,
    ) {
        Ok(a) => {
            detector.commit_trigger(now);
            *animator = Some(a);
            dlog!(
                "anim: overlay started at t={now} (vel={:.0} max_scale={}, grow={}ms hold={}ms shrink={}ms shadow={}) - Instant timing, DwmFlush/Instant pacing",
                trigger.velocity,
                cfg.max_scale,
                cfg.grow_ms,
                cfg.hold_ms,
                cfg.shrink_ms,
                cfg.drop_shadow
            );
        }
        Err(overlay::StartError::Filtered) => {
            detector.reset_all();
        }
        Err(overlay::StartError::CaptureFailed) => {
            dlog!("anim: live cursor capture failed/empty - skipping pop");
            detector.reset_all();
        }
        Err(overlay::StartError::Io(e)) => {
            dlog!("anim: Animator::start failed: {e}");
            *last_anim_end_ms = now;
            detector.reset_all();
        }
    }
}

/// Hint Windows to trim idle resident pages after startup or animation settle.
fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// `--debug` only: log process `PrivateUsage` and `WorkingSetSize` in bytes.
fn log_memory(stage: &str) {
    if !debug::enabled() {
        return;
    }
    if let Some((priv_bytes, ws_bytes)) = overlay::process_memory_bytes() {
        dlog!("mem: {stage} private={priv_bytes}B ws={ws_bytes}B");
    }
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
    last_report: &mut Option<suppress::SuppressReport>,
) {
    if now.saturating_sub(*last_sample_ms) < SUPPRESS_SAMPLE_INTERVAL_MS {
        return;
    }
    *last_sample_ms = now;
    let report = suppressor.check(now, ignore_apps, suppress_games);
    let changed = last_report.as_ref() != Some(report);
    if changed || now.saturating_sub(*last_log_ms) >= SUPPRESS_HEARTBEAT_MS {
        dlog!("suppress: {report}");
        *last_report = Some(report.clone());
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
        "config: version={:?} enabled={} max_scale={} grow_ms={} hold_ms={} shrink_ms={} arrow_only_pop={} hide_cursor_during_pop={} drop_shadow={} suppress_games={} ignore_apps={:?}",
        cfg.config_version,
        cfg.enabled,
        cfg.max_scale,
        cfg.grow_ms,
        cfg.hold_ms,
        cfg.shrink_ms,
        cfg.arrow_only_pop,
        cfg.hide_cursor_during_pop,
        cfg.drop_shadow,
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
    let file = wide(&path.to_string_lossy());
    unsafe {
        let h = ShellExecuteW(
            null_mut(),
            w!("open"),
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

/// Compute non-negative message age in ms from 64-bit `GetTickCount64()` and
/// 32-bit `MSG.time`, guarding against wrap-around if `msg.time` ticks slightly
/// ahead of `now_ms`.
fn message_age_ms(now_ms: u64, msg_time_u32: u32) -> u64 {
    let signed = (now_ms as u32).wrapping_sub(msg_time_u32) as i32;
    if signed > 0 {
        signed as u64
    } else {
        0
    }
}

/// True when a message will open the modal `TrackPopupMenu` on the tray window.
fn is_modal_tray_menu_trigger(
    hwnd: windows_sys::Win32::Foundation::HWND,
    tray_hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    lparam: isize,
) -> bool {
    hwnd == tray_hwnd
        && msg == tray::TRAY_CALLBACK_MSG
        && matches!((lparam & 0xFFFF) as u32, WM_RBUTTONUP | WM_CONTEXTMENU)
}

/// True only on the rising edge when mid-shrink reinflation becomes eligible,
/// so early-shrink deltas cannot trigger an immediate bounce.
fn should_rearm_reinflate_window(prev_can_reinflate: bool, next_can_reinflate: bool) -> bool {
    !prev_can_reinflate && next_can_reinflate
}

/// UTF-16, NUL-terminated.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rearm_reinflate_window_triggers_only_on_false_to_true_edge() {
        assert!(!should_rearm_reinflate_window(false, false));
        assert!(should_rearm_reinflate_window(false, true));
        assert!(!should_rearm_reinflate_window(true, true));
        assert!(!should_rearm_reinflate_window(true, false));
    }

    #[test]
    fn message_age_handles_normal_lag_zero_and_ahead_of_clock_wrap() {
        assert_eq!(message_age_ms(10_000, 9_950), 50);
        assert_eq!(message_age_ms(10_000, 10_000), 0);
        // If `msg.time` ticks slightly ahead of `now`, age clamps to 0 (not ~49 days).
        assert_eq!(message_age_ms(10_000, 10_025), 0);
        // Across the 32-bit tick wrap boundary.
        assert_eq!(message_age_ms((u32::MAX as u64) + 21, u32::MAX - 9), 30);
    }

    #[test]
    fn detects_modal_tray_menu_triggers_only() {
        let tray = 0x100usize as windows_sys::Win32::Foundation::HWND;
        let other = 0x200usize as windows_sys::Win32::Foundation::HWND;
        assert!(is_modal_tray_menu_trigger(
            tray,
            tray,
            tray::TRAY_CALLBACK_MSG,
            WM_RBUTTONUP as isize
        ));
        assert!(is_modal_tray_menu_trigger(
            tray,
            tray,
            tray::TRAY_CALLBACK_MSG,
            WM_CONTEXTMENU as isize
        ));
        assert!(!is_modal_tray_menu_trigger(
            other,
            tray,
            tray::TRAY_CALLBACK_MSG,
            WM_RBUTTONUP as isize
        ));
        assert!(!is_modal_tray_menu_trigger(
            tray,
            tray,
            WM_INPUT,
            WM_RBUTTONUP as isize
        ));
        assert!(!is_modal_tray_menu_trigger(
            tray,
            tray,
            tray::TRAY_CALLBACK_MSG,
            0
        ));
    }
}
