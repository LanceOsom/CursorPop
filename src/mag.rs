//! Hardened DWM-level system cursor hiding via `Magnification.dll`.
//!
//! Uses only documented Magnification API entry points loaded lazily on demand:
//! * `MagInitialize`
//! * `MagShowSystemCursor`
//! * `MagUninitialize`
//!
//! Never calls `SetSystemCursor`, `SystemParametersInfoW(SPI_SETCURSORS)`,
//! `ShowCursor`, `WH_MOUSE_LL`, or writes the registry.
//!
//! Safety guarantees:
//! * Lazy `LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)` on first pop only when
//!   `hide_cursor_during_pop = true`.
//! * Automatic bypass + 10 s fail-open cooldown when Windows Magnifier
//!   (`FindWindowW("MagUIClass", NULL)`) is active or any init/hide call fails.
//! * Strict RAII restoration via [`MagCursorGuard`] plus lock-free emergency
//!   restore/unload hooks for `WM_DESTROY` and `WM_ENDSESSION`.
//! * Full `MagUninitialize()` + `FreeLibrary()` when disabled via Reload Config
//!   or on app shutdown so zero DLL overhead lingers.

use std::cell::RefCell;
use std::mem::transmute;
use std::ptr::{null, null_mut};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LoadLibraryW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;

use crate::dlog;

/// Cooldown latched after a `MagUIClass` conflict or any load/init/hide failure
/// so subsequent shakes fail open cleanly without spamming failed API calls.
pub const MAG_FAILURE_COOLDOWN: Duration = Duration::from_secs(10);

type MagNoArgFn = unsafe extern "system" fn() -> i32;
type MagBoolArgFn = unsafe extern "system" fn(i32) -> i32;

/// Lock-free emergency fallback state for `WM_DESTROY` / `WM_ENDSESSION` if the
/// thread-local `Rc<RefCell<MagCursorSession>>` is re-entrantly borrowed.
static EMERGENCY_SHOW_FN: AtomicUsize = AtomicUsize::new(0);
static EMERGENCY_UNINIT_FN: AtomicUsize = AtomicUsize::new(0);
static EMERGENCY_HIDDEN: AtomicBool = AtomicBool::new(false);

thread_local! {
    static ACTIVE_SESSION: RefCell<Option<Weak<RefCell<MagCursorSession<Win32MagBackend>>>>> =
        const { RefCell::new(None) };
}

/// Abstract backend so state transitions, RAII guarantees, and conflict/cooldown
/// circuit breakers are unit-tested deterministically without touching the OS.
pub trait MagBackend {
    type Handle;

    fn is_magnifier_active(&self) -> bool;
    fn load_and_init(&self) -> Result<Self::Handle, &'static str>;
    fn show_system_cursor(&self, handle: &Self::Handle, show: bool) -> bool;
    fn uninit_and_unload(&self, handle: Self::Handle);

    fn sync_emergency_loaded(&self, _handle: Option<&Self::Handle>) {}
    fn sync_emergency_hidden(&self, _hidden: bool) {}
}

/// Loaded `Magnification.dll` module and resolved entry points.
pub struct Win32MagHandle {
    module: HMODULE,
    mag_uninitialize: MagNoArgFn,
    mag_show_system_cursor: MagBoolArgFn,
}

/// Live Windows Magnification API backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32MagBackend;

impl MagBackend for Win32MagBackend {
    type Handle = Win32MagHandle;

    fn is_magnifier_active(&self) -> bool {
        // Zero-alloc, instant window-class probe for Magnify.exe.
        unsafe { !FindWindowW(w!("MagUIClass"), null()).is_null() }
    }

    fn load_and_init(&self) -> Result<Self::Handle, &'static str> {
        unsafe {
            let mut module = LoadLibraryExW(
                w!("Magnification.dll"),
                null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if module.is_null() {
                module = LoadLibraryW(w!("Magnification.dll"));
            }
            if module.is_null() {
                return Err("LoadLibraryW failed");
            }

            let Some(p_init) = GetProcAddress(module, b"MagInitialize\0".as_ptr()) else {
                FreeLibrary(module);
                return Err("GetProcAddress(MagInitialize) failed");
            };
            let Some(p_uninit) = GetProcAddress(module, b"MagUninitialize\0".as_ptr()) else {
                FreeLibrary(module);
                return Err("GetProcAddress(MagUninitialize) failed");
            };
            let Some(p_show) = GetProcAddress(module, b"MagShowSystemCursor\0".as_ptr()) else {
                FreeLibrary(module);
                return Err("GetProcAddress(MagShowSystemCursor) failed");
            };

            let mag_initialize: MagNoArgFn = transmute(p_init);
            let mag_uninitialize: MagNoArgFn = transmute(p_uninit);
            let mag_show_system_cursor: MagBoolArgFn = transmute(p_show);

            if mag_initialize() == 0 {
                FreeLibrary(module);
                return Err("MagInitialize failed");
            }

            dlog!("mag: Magnification.dll loaded and MagInitialize ok");
            Ok(Win32MagHandle {
                module,
                mag_uninitialize,
                mag_show_system_cursor,
            })
        }
    }

    fn show_system_cursor(&self, handle: &Self::Handle, show: bool) -> bool {
        unsafe { (handle.mag_show_system_cursor)(if show { 1 } else { 0 }) != 0 }
    }

    fn uninit_and_unload(&self, handle: Self::Handle) {
        unsafe {
            let uninit_ok = (handle.mag_uninitialize)() != 0;
            let free_ok = FreeLibrary(handle.module) != 0;
            dlog!("mag: MagUninitialize ok={uninit_ok}, FreeLibrary ok={free_ok}");
        }
    }

    fn sync_emergency_loaded(&self, handle: Option<&Self::Handle>) {
        match handle {
            Some(h) => {
                EMERGENCY_SHOW_FN.store(h.mag_show_system_cursor as usize, Ordering::Release);
                EMERGENCY_UNINIT_FN.store(h.mag_uninitialize as usize, Ordering::Release);
            }
            None => {
                EMERGENCY_HIDDEN.store(false, Ordering::Release);
                EMERGENCY_SHOW_FN.store(0, Ordering::Release);
                EMERGENCY_UNINIT_FN.store(0, Ordering::Release);
            }
        }
    }

    fn sync_emergency_hidden(&self, hidden: bool) {
        EMERGENCY_HIDDEN.store(hidden, Ordering::Release);
    }
}

/// Session owning the lazily loaded `Magnification.dll` handle and fail-open
/// cooldown state. Shared across pops via `Rc<RefCell<...>>`.
pub struct MagCursorSession<B: MagBackend = Win32MagBackend> {
    backend: B,
    handle: Option<B::Handle>,
    cursor_hidden: bool,
    cooldown_until: Option<Instant>,
    logged_cooldown: bool,
}

impl MagCursorSession<Win32MagBackend> {
    /// Create an unloaded shared session and register its weak emergency hook
    /// for `WM_DESTROY` / `WM_ENDSESSION`.
    pub fn new_shared() -> Rc<RefCell<Self>> {
        let rc = Rc::new(RefCell::new(Self::new(Win32MagBackend)));
        ACTIVE_SESSION.with(|slot| {
            *slot.borrow_mut() = Some(Rc::downgrade(&rc));
        });
        rc
    }
}

impl<B: MagBackend> MagCursorSession<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            handle: None,
            cursor_hidden: false,
            cooldown_until: None,
            logged_cooldown: false,
        }
    }

    #[cfg(test)]
    pub fn is_loaded(&self) -> bool {
        self.handle.is_some()
    }

    pub fn is_cursor_hidden(&self) -> bool {
        self.cursor_hidden
    }

    pub fn in_cooldown(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| now < until)
    }

    /// Check cooldown and Windows Magnifier (`MagUIClass`) conflict before
    /// paying for a `DwmFlush()` start handoff or loading `Magnification.dll`.
    pub fn preflight_hide(&mut self, now: Instant) -> bool {
        if self.in_cooldown(now) {
            if !self.logged_cooldown {
                self.logged_cooldown = true;
                dlog!("mag: skipping hide while fail-open cooldown is active");
            }
            return false;
        }
        self.logged_cooldown = false;
        if self.backend.is_magnifier_active() {
            dlog!("mag: MagUIClass detected - failing open (10s cooldown)");
            self.latch_cooldown(now);
            return false;
        }
        true
    }

    /// Lazily load/init `Magnification.dll` (if needed) and hide the 1x system
    /// cursor. Returns `true` only when the system cursor is actually hidden.
    pub fn try_hide(&mut self, now: Instant) -> bool {
        if self.cursor_hidden {
            return true;
        }
        if !self.preflight_hide(now) {
            return false;
        }
        if self.handle.is_none() {
            match self.backend.load_and_init() {
                Ok(handle) => {
                    self.backend.sync_emergency_loaded(Some(&handle));
                    self.handle = Some(handle);
                }
                Err(reason) => {
                    dlog!("mag: lazy load/init failed ({reason}) - failing open (10s cooldown)");
                    self.latch_cooldown(now);
                    return false;
                }
            }
        }
        let Some(handle) = self.handle.as_ref() else {
            return false;
        };
        if self.backend.show_system_cursor(handle, false) {
            self.cursor_hidden = true;
            self.backend.sync_emergency_hidden(true);
            dlog!("mag: MagShowSystemCursor(FALSE) ok");
            true
        } else {
            dlog!("mag: MagShowSystemCursor(FALSE) failed - unloading and failing open (10s cooldown)");
            self.unload_inner();
            self.latch_cooldown(now);
            false
        }
    }

    /// Unconditionally restore the system cursor if currently hidden by us.
    pub fn restore_if_hidden(&mut self, reason: &str) {
        if !self.cursor_hidden {
            return;
        }
        self.cursor_hidden = false;
        self.backend.sync_emergency_hidden(false);
        if let Some(handle) = self.handle.as_ref() {
            let ok = self.backend.show_system_cursor(handle, true);
            dlog!("mag: MagShowSystemCursor(TRUE) ({reason}) ok={ok}");
        }
    }

    /// Restore the system cursor (if hidden), call `MagUninitialize()`, and
    /// `FreeLibrary()` so zero DLL overhead remains resident.
    pub fn unload(&mut self) {
        self.restore_if_hidden("unload");
        self.unload_inner();
        self.cooldown_until = None;
        self.logged_cooldown = false;
    }

    fn latch_cooldown(&mut self, now: Instant) {
        self.cooldown_until = Some(now + MAG_FAILURE_COOLDOWN);
        self.logged_cooldown = false;
    }

    fn unload_inner(&mut self) {
        self.backend.sync_emergency_hidden(false);
        self.backend.sync_emergency_loaded(None);
        if let Some(handle) = self.handle.take() {
            self.backend.uninit_and_unload(handle);
        }
    }
}

impl<B: MagBackend> Drop for MagCursorSession<B> {
    fn drop(&mut self) {
        self.unload();
    }
}

/// Strict per-pop RAII guard owned by `Animator`.
///
/// Guarantees `MagShowSystemCursor(TRUE)` on `Drop`, normal completion,
/// watchdog/error abort, modal tray menu cancel, or config reload.
pub struct MagCursorGuard<B: MagBackend = Win32MagBackend> {
    session: Rc<RefCell<MagCursorSession<B>>>,
    hidden: bool,
}

impl<B: MagBackend> MagCursorGuard<B> {
    pub fn new(session: Rc<RefCell<MagCursorSession<B>>>) -> Self {
        Self {
            session,
            hidden: false,
        }
    }

    pub fn preflight_hide(&self, now: Instant) -> bool {
        self.session.borrow_mut().preflight_hide(now)
    }

    pub fn hide(&mut self, now: Instant) -> bool {
        if self.hidden {
            return true;
        }
        if self.session.borrow_mut().try_hide(now) {
            self.hidden = true;
            true
        } else {
            false
        }
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden && self.session.borrow().is_cursor_hidden()
    }

    pub fn restore(&mut self, reason: &str) {
        if self.hidden {
            self.hidden = false;
            self.session.borrow_mut().restore_if_hidden(reason);
        }
    }
}

impl<B: MagBackend> Drop for MagCursorGuard<B> {
    fn drop(&mut self) {
        self.restore("guard_drop");
    }
}

/// Emergency restore hook for `WM_DESTROY` / `WM_ENDSESSION`.
pub fn emergency_restore(reason: &str) {
    let weak = ACTIVE_SESSION.with(|slot| slot.borrow().clone());
    if let Some(weak) = weak {
        if let Some(rc) = weak.upgrade() {
            if let Ok(mut session) = rc.try_borrow_mut() {
                session.restore_if_hidden(reason);
                return;
            }
        }
    }
    if EMERGENCY_HIDDEN.swap(false, Ordering::AcqRel) {
        let show_addr = EMERGENCY_SHOW_FN.load(Ordering::Acquire);
        if show_addr != 0 {
            let show_fn: MagBoolArgFn = unsafe { transmute(show_addr) };
            let ok = unsafe { show_fn(1) != 0 };
            dlog!("mag: emergency MagShowSystemCursor(TRUE) ({reason}) ok={ok}");
        }
    }
}

/// Emergency restore + uninitialize hook for `WM_ENDSESSION` / tray teardown.
pub fn emergency_unload(reason: &str) {
    emergency_restore(reason);
    let weak = ACTIVE_SESSION.with(|slot| slot.borrow().clone());
    if let Some(weak) = weak {
        if let Some(rc) = weak.upgrade() {
            if let Ok(mut session) = rc.try_borrow_mut() {
                session.unload();
                return;
            }
        }
    }
    let uninit_addr = EMERGENCY_UNINIT_FN.swap(0, Ordering::AcqRel);
    EMERGENCY_SHOW_FN.store(0, Ordering::Release);
    if uninit_addr != 0 {
        let uninit_fn: MagNoArgFn = unsafe { transmute(uninit_addr) };
        let ok = unsafe { uninit_fn() != 0 };
        dlog!("mag: emergency MagUninitialize ({reason}) ok={ok}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[derive(Default)]
    struct MockState {
        magnifier_active: bool,
        fail_load: bool,
        fail_hide: bool,
        loads: u32,
        unloads: u32,
        hide_calls: u32,
        show_calls: u32,
        system_cursor_visible: bool,
    }

    struct MockMagBackend {
        state: Rc<RefCell<MockState>>,
    }

    impl MockMagBackend {
        fn new() -> (Self, Rc<RefCell<MockState>>) {
            let state = Rc::new(RefCell::new(MockState {
                system_cursor_visible: true,
                ..MockState::default()
            }));
            (
                Self {
                    state: Rc::clone(&state),
                },
                state,
            )
        }
    }

    struct MockHandle(#[allow(dead_code)] Cell<bool>);

    impl MagBackend for MockMagBackend {
        type Handle = MockHandle;

        fn is_magnifier_active(&self) -> bool {
            self.state.borrow().magnifier_active
        }

        fn load_and_init(&self) -> Result<Self::Handle, &'static str> {
            let mut s = self.state.borrow_mut();
            s.loads += 1;
            if s.fail_load {
                Err("mock load failed")
            } else {
                Ok(MockHandle(Cell::new(true)))
            }
        }

        fn show_system_cursor(&self, _handle: &Self::Handle, show: bool) -> bool {
            let mut s = self.state.borrow_mut();
            if show {
                s.show_calls += 1;
                s.system_cursor_visible = true;
                true
            } else {
                s.hide_calls += 1;
                if s.fail_hide {
                    false
                } else {
                    s.system_cursor_visible = false;
                    true
                }
            }
        }

        fn uninit_and_unload(&self, _handle: Self::Handle) {
            self.state.borrow_mut().unloads += 1;
        }
    }

    #[test]
    fn lazy_load_and_raii_guard_restore_idempotently() {
        let (backend, state) = MockMagBackend::new();
        let session = Rc::new(RefCell::new(MagCursorSession::new(backend)));
        assert!(!session.borrow().is_loaded());
        assert_eq!(state.borrow().loads, 0);

        let t0 = Instant::now();
        {
            let mut guard = MagCursorGuard::new(Rc::clone(&session));
            assert!(!guard.is_hidden());
            assert_eq!(state.borrow().loads, 0, "guard creation must not load DLL");
            assert!(guard.hide(t0));
            assert!(guard.is_hidden());
            assert!(session.borrow().is_loaded());
            assert_eq!(state.borrow().loads, 1);
            assert_eq!(state.borrow().hide_calls, 1);
            assert!(!state.borrow().system_cursor_visible);
            // Calling hide twice is idempotent.
            assert!(guard.hide(t0));
            assert_eq!(state.borrow().hide_calls, 1);
        }
        // Drop must unconditionally restore the real cursor.
        assert!(state.borrow().system_cursor_visible);
        assert_eq!(state.borrow().show_calls, 1);
        assert!(!session.borrow().is_cursor_hidden());
        assert!(session.borrow().is_loaded(), "session stays warm between pops");

        // Explicit restore followed by drop only restores once.
        {
            let mut guard = MagCursorGuard::new(Rc::clone(&session));
            assert!(guard.hide(t0));
            assert_eq!(state.borrow().loads, 1, "reuses warm loaded session");
            assert_eq!(state.borrow().hide_calls, 2);
            guard.restore("pop_done");
            assert!(state.borrow().system_cursor_visible);
            assert!(!guard.is_hidden());
        }
        assert_eq!(state.borrow().show_calls, 2);

        session.borrow_mut().unload();
        assert!(!session.borrow().is_loaded());
        assert_eq!(state.borrow().unloads, 1);
    }

    #[test]
    fn magnifier_conflict_fails_open_with_10s_cooldown() {
        let (backend, state) = MockMagBackend::new();
        state.borrow_mut().magnifier_active = true;
        let session = Rc::new(RefCell::new(MagCursorSession::new(backend)));
        let t0 = Instant::now();

        let mut guard = MagCursorGuard::new(Rc::clone(&session));
        assert!(!guard.preflight_hide(t0));
        assert!(!guard.hide(t0));
        assert!(!guard.is_hidden());
        assert_eq!(state.borrow().loads, 0, "must never load when Magnifier active");
        assert_eq!(state.borrow().hide_calls, 0);
        assert!(session.borrow().in_cooldown(t0 + Duration::from_secs(9)));

        // Even if Magnifier closes before cooldown expires, stay suppressed.
        state.borrow_mut().magnifier_active = false;
        assert!(!guard.preflight_hide(t0 + Duration::from_secs(9)));
        assert_eq!(state.borrow().loads, 0);

        // Once cooldown expires, hiding succeeds.
        let t_after = t0 + MAG_FAILURE_COOLDOWN + Duration::from_millis(1);
        assert!(guard.preflight_hide(t_after));
        assert!(guard.hide(t_after));
        assert!(guard.is_hidden());
        assert_eq!(state.borrow().loads, 1);
    }

    #[test]
    fn load_and_hide_failures_unload_and_latch_cooldown() {
        let (backend, state) = MockMagBackend::new();
        state.borrow_mut().fail_load = true;
        let session = Rc::new(RefCell::new(MagCursorSession::new(backend)));
        let t0 = Instant::now();

        assert!(!session.borrow_mut().try_hide(t0));
        assert!(!session.borrow().is_loaded());
        assert_eq!(state.borrow().loads, 1);
        assert!(session.borrow().in_cooldown(t0 + Duration::from_secs(5)));
        // Retry inside cooldown does not spam load_and_init.
        assert!(!session.borrow_mut().try_hide(t0 + Duration::from_secs(5)));
        assert_eq!(state.borrow().loads, 1);

        // After cooldown, load succeeds, but hide fails -> must unload & latch cooldown again.
        state.borrow_mut().fail_load = false;
        state.borrow_mut().fail_hide = true;
        let t1 = t0 + MAG_FAILURE_COOLDOWN + Duration::from_millis(1);
        assert!(!session.borrow_mut().try_hide(t1));
        assert!(!session.borrow().is_loaded(), "failed hide must unload DLL");
        assert!(!session.borrow().is_cursor_hidden());
        assert_eq!(state.borrow().loads, 2);
        assert_eq!(state.borrow().hide_calls, 1);
        assert_eq!(state.borrow().unloads, 1);
        assert!(session.borrow().in_cooldown(t1 + Duration::from_secs(5)));

        // After second cooldown, succeeds cleanly.
        state.borrow_mut().fail_hide = false;
        let t2 = t1 + MAG_FAILURE_COOLDOWN + Duration::from_millis(1);
        assert!(session.borrow_mut().try_hide(t2));
        assert!(session.borrow().is_loaded());
        assert!(session.borrow().is_cursor_hidden());

        // Calling unload while hidden restores first, then unloads.
        session.borrow_mut().unload();
        assert!(state.borrow().system_cursor_visible);
        assert!(!session.borrow().is_loaded());
        assert_eq!(state.borrow().show_calls, 1);
        assert_eq!(state.borrow().unloads, 2);
    }
}
