//! Background Raw Input sink.
//!
//! A hidden message-only window (`HWND_MESSAGE`) registers for mouse raw
//! input with `RIDEV_INPUTSINK`, so `WM_INPUT` arrives even when another app
//! is in the foreground (this exact pattern is shown in Microsoft's
//! "Using Raw Input" documentation). The message loop hands each `WM_INPUT`
//! straight to [`handle_raw_message`], which parses the `RAWMOUSE` delta and
//! queues it; nothing is polled and no global hook (`WH_MOUSE_LL`) is
//! installed.
//!
//! Idle cost: one hidden window, zero allocations per event (an aligned
//! 128-byte stack buffer covers every real `RAWINPUT` packet). With
//! `--debug`, every raw delta and every failure code is written to the
//! debug trace.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    MOUSE_MOVE_ABSOLUTE, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, HWND_MESSAGE, WM_INPUT,
    WNDCLASSW,
};

use crate::dlog;

/// Plenty for real devices; pathological overflow simply drops the oldest.
const QUEUE_CAP: usize = 512;
/// Hard cap on oversized `RAWINPUT` packet allocations.
const MAX_RAWINPUT_BYTES: usize = 4096;

/// One relative mouse motion report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MouseDelta {
    pub dx: i32,
    pub dy: i32,
    /// Timestamp (ms) taken from the message's own time, so input that sat
    /// queued behind a modal menu is not mistaken for fresh fast motion.
    pub t_ms: u64,
}

thread_local! {
    static QUEUE: RefCell<VecDeque<MouseDelta>> = const { RefCell::new(VecDeque::new()) };
}

/// Owns the hidden sink window. Dropping it unregisters raw input.
pub struct RawInputSink {
    hwnd: HWND,
}

impl RawInputSink {
    /// Create the message-only window and register for background mouse
    /// raw input (`RIDEV_INPUTSINK`, usage page 1 / usage 2).
    pub fn create() -> io::Result<Self> {
        unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_name = w!("CursorPopRawInputSink");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(sink_wndproc),
                hInstance: hinstance,
                lpszClassName: class_name,
                ..zeroed()
            };
            if RegisterClassW(&wc) == 0 {
                let err = GetLastError();
                if err != ERROR_CLASS_ALREADY_EXISTS {
                    dlog!("raw: RegisterClassW failed err={err}");
                }
            }

            let title = w!("CursorPop Raw Input Sink");
            let hwnd = CreateWindowExW(
                0,
                class_name,
                title,
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinstance,
                null(),
            );
            if hwnd.is_null() {
                let err = io::Error::last_os_error();
                dlog!("raw: CreateWindowExW(HWND_MESSAGE) failed: {err}");
                return Err(err);
            }

            let rid = RAWINPUTDEVICE {
                usUsagePage: 0x01, // generic desktop controls
                usUsage: 0x02,     // mouse
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            };
            if RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) == 0 {
                let err = io::Error::last_os_error();
                dlog!(
                    "raw: RegisterRawInputDevices FAILED (RIDEV_INPUTSINK, page 1 usage 2): {err} (code {:?})",
                    err.raw_os_error()
                );
                DestroyWindow(hwnd);
                return Err(err);
            }
            dlog!(
                "raw: registered mouse usage page=0x01 usage=0x02 flags=RIDEV_INPUTSINK target hwnd=0x{:X} (HWND_MESSAGE)",
                hwnd as usize
            );

            Ok(Self { hwnd })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
}

impl Drop for RawInputSink {
    fn drop(&mut self) {
        unsafe {
            // Destroying the target window drops the RIDEV_INPUTSINK
            // registration along with it.
            if !self.hwnd.is_null() {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

/// Window proc for the sink. The main loop normally intercepts `WM_INPUT`
/// itself for the lowest possible latency; this is the fallback path (for
/// example if a modal menu's message loop dispatched the message).
unsafe extern "system" fn sink_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        let now = windows_sys::Win32::System::SystemInformation::GetTickCount64();
        handle_raw_message(lparam, now);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// True when a `RAWMOUSE.usFlags` value describes relative motion.
///
/// `MOUSE_MOVE_RELATIVE` is defined as `0`, so a relative mouse reports
/// `usFlags == 0` (optionally with `MOUSE_VIRTUAL_DESKTOP`). The flag test
/// that matters is therefore the absence of `MOUSE_MOVE_ABSOLUTE`; absolute
/// reports (tablets, Remote Desktop, touch injection) carry no usable
/// velocity and are skipped.
#[inline]
pub fn is_relative_mouse(flags: u16) -> bool {
    (flags & MOUSE_MOVE_ABSOLUTE) == 0
}

/// Parse a `WM_INPUT` message (`lparam` is an `HRAWINPUT`) and queue the
/// mouse delta. Non-mouse, absolute (tablet / RDP) and empty reports are
/// ignored (and logged under `--debug`). `t_ms` is the event timestamp to
/// associate with the delta.
///
/// # Safety
/// `lparam` must be the `lparam` of a genuine `WM_INPUT` message.
pub unsafe fn handle_raw_message(lparam: LPARAM, t_ms: u64) {
    let hraw = lparam as *mut c_void;
    if hraw.is_null() {
        dlog!("raw: WM_INPUT with null lparam ignored");
        return;
    }

    // `cbSizeHeader` must be `sizeof(RAWINPUTHEADER)` (24 bytes on x64);
    // GetRawInputData uses it to locate the union that follows the header.
    let header_size = size_of::<RAWINPUTHEADER>() as u32;
    let mut size: u32 = 0;
    let probe = GetRawInputData(hraw, RID_INPUT, null_mut(), &mut size, header_size);
    if probe == u32::MAX || size == 0 {
        let err = GetLastError();
        dlog!(
            "raw: GetRawInputData size probe failed: ret={probe:#x} size={size} GetLastError={err} cbSizeHeader={header_size}"
        );
        return;
    }
    if (size as usize) > MAX_RAWINPUT_BYTES {
        dlog!(
            "raw: skip oversized report size={size} (cap={MAX_RAWINPUT_BYTES}) cbSizeHeader={header_size}"
        );
        return;
    }

    // RAWINPUT contains pointers, so its buffer must be 8-byte aligned.
    // 16 x u64 = 128 bytes covers every real packet (RAWINPUT is 48 bytes
    // on x64) with zero heap allocation.
    const STACK_BUF: usize = 128;
    let mut stack = [0u64; STACK_BUF / 8];
    // `heap` keeps any over-sized buffer alive for the duration of the call.
    let (ptr, _heap) = if (size as usize) <= STACK_BUF {
        (stack.as_mut_ptr() as *mut u8, None)
    } else {
        let words = (size as usize).div_ceil(8);
        let mut v = vec![0u64; words];
        let p = v.as_mut_ptr() as *mut u8;
        (p, Some(v))
    };

    let read = GetRawInputData(hraw, RID_INPUT, ptr as *mut c_void, &mut size, header_size);
    if read == u32::MAX || (read as usize) < size_of::<RAWINPUT>() {
        let err = GetLastError();
        dlog!(
            "raw: GetRawInputData failed: ret={read:#x} size={size} need>={} GetLastError={err} cbSizeHeader={header_size}",
            size_of::<RAWINPUT>()
        );
        return;
    }

    let raw = &*(ptr as *const RAWINPUT);
    if raw.header.dwType != RIM_TYPEMOUSE {
        dlog!("raw: skip non-mouse report dwType={} size={size}", raw.header.dwType);
        return;
    }
    let mouse = raw.data.mouse;
    if !is_relative_mouse(mouse.usFlags) {
        dlog!(
            "raw: skip absolute mouse report usFlags=0x{:x} lLastX={} lLastY={}",
            mouse.usFlags,
            mouse.lLastX,
            mouse.lLastY
        );
        return;
    }
    if mouse.lLastX == 0 && mouse.lLastY == 0 {
        dlog!(
            "raw: zero-delta mouse report usFlags=0x{:x} (button-only / discarded)",
            mouse.usFlags
        );
        return;
    }

    dlog!(
        "raw: delta dx={} dy={} usFlags=0x{:x} (relative) t_ms={}",
        mouse.lLastX,
        mouse.lLastY,
        mouse.usFlags,
        t_ms
    );
    push(MouseDelta {
        dx: mouse.lLastX,
        dy: mouse.lLastY,
        t_ms,
    });
}

fn push(d: MouseDelta) {
    QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        if q.len() >= QUEUE_CAP {
            q.pop_front();
        }
        q.push_back(d);
    });
}

/// Pop one queued delta and release the `RefCell` borrow immediately so
/// callers can invoke Win32 APIs (which may re-enter `sink_wndproc`) safely.
pub fn pop_delta() -> Option<MouseDelta> {
    QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        let d = q.pop_front();
        if q.is_empty() && q.capacity() > 32 {
            q.shrink_to(16);
        }
        d
    })
}

/// Discard all queued deltas and release excess capacity.
pub fn clear() {
    QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        q.clear();
        if q.capacity() > 32 {
            q.shrink_to(16);
        }
    });
}

/// Move every queued delta into `f`, in arrival order, without holding the
/// queue borrow across callbacks.
pub fn drain_into<F: FnMut(MouseDelta)>(mut f: F) {
    while let Some(d) = pop_delta() {
        f(d);
    }
}

/// Number of deltas waiting to be drained (diagnostics / tests).
#[cfg(test)]
pub fn pending() -> usize {
    QUEUE.with(|q| q.borrow().len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Input::{MOUSE_MOVE_RELATIVE, MOUSE_VIRTUAL_DESKTOP};

    #[test]
    fn relative_flag_handling_accepts_relative_and_rejects_absolute() {
        // MOUSE_MOVE_RELATIVE is 0; most mice report exactly 0.
        assert_eq!(MOUSE_MOVE_RELATIVE, 0);
        assert!(is_relative_mouse(MOUSE_MOVE_RELATIVE));
        // Remote Desktop / some virtual mice set MOUSE_VIRTUAL_DESKTOP too.
        assert!(is_relative_mouse(MOUSE_VIRTUAL_DESKTOP));
        // Tablets, RDP absolute mode and touch injection set ABSOLUTE.
        assert!(!is_relative_mouse(MOUSE_MOVE_ABSOLUTE));
        assert!(!is_relative_mouse(MOUSE_MOVE_ABSOLUTE | MOUSE_VIRTUAL_DESKTOP));
    }

    #[test]
    fn rawinput_header_and_buffer_assumptions_hold() {
        // cbSizeHeader contract and the zero-allocation stack buffer.
        assert_eq!(size_of::<RAWINPUTHEADER>(), 24);
        assert_eq!(size_of::<RAWINPUT>(), 48);
        assert!(size_of::<RAWINPUT>() <= 128);
        // RAWINPUT must be 8-byte aligned for the pointer cast in
        // handle_raw_message; [u64; 16] provides that.
        assert_eq!(std::mem::align_of::<RAWINPUT>(), 8);
        assert_eq!(std::mem::align_of::<[u64; 16]>(), 8);
    }

    #[test]
    fn drain_preserves_order_and_empties_queue() {
        // The queue is thread-local: run on a dedicated thread so parallel
        // tests cannot observe our entries.
        std::thread::spawn(|| {
            for i in 0..5 {
                push(MouseDelta {
                    dx: i,
                    dy: -i,
                    t_ms: 100 + i as u64,
                });
            }
            assert_eq!(pending(), 5);
            let mut got = Vec::new();
            drain_into(|d| got.push(d));
            assert_eq!(got.len(), 5);
            for (i, d) in got.iter().enumerate() {
                assert_eq!(d.dx, i as i32);
                assert_eq!(d.dy, -(i as i32));
                assert_eq!(d.t_ms, 100 + i as u64);
            }
            assert_eq!(pending(), 0);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn queue_is_bounded_and_drops_oldest() {
        std::thread::spawn(|| {
            for i in 0..(QUEUE_CAP + 10) {
                push(MouseDelta {
                    dx: i as i32,
                    dy: 0,
                    t_ms: i as u64,
                });
            }
            assert_eq!(pending(), QUEUE_CAP);
            let mut first = None;
            drain_into(|d| {
                if first.is_none() {
                    first = Some(d.dx);
                }
            });
            assert_eq!(first, Some(10), "oldest entries must be dropped first");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn drain_into_allows_reentrant_push_without_borrow_panic() {
        std::thread::spawn(|| {
            push(MouseDelta {
                dx: 1,
                dy: 0,
                t_ms: 10,
            });
            let mut seen = Vec::new();
            let mut pushed_once = false;
            drain_into(|d| {
                seen.push(d.dx);
                if !pushed_once {
                    pushed_once = true;
                    push(MouseDelta {
                        dx: 2,
                        dy: 0,
                        t_ms: 20,
                    });
                }
            });
            assert_eq!(seen, vec![1, 2]);
            assert_eq!(pending(), 0);
        })
        .join()
        .unwrap();
    }
}
