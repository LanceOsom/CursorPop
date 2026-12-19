# CursorPop

A negligible-resource Windows tray utility (pure Rust, `windows-sys`) that
smoothly enlarges the mouse cursor when you shake it in place — the macOS
"shake to locate" gesture — with automatic fullscreen-game suppression.

## Guardrails

* **No system cursor / registry mutation.** CursorPop never writes the
  registry and never calls `SystemParametersInfoW` (or any other cursor-size
  API). The real cursor is never hidden. If the process crashes or is killed,
  the user's cursor is exactly as Windows drew it.
* **Zero idle allocation.** There is no overlay window, no DIB, no GDI
  object and no timer at idle. A layered window + one DIB are created when a
  shake triggers (or **Test Pop** is chosen), animated, then destroyed/freed
  the moment the cursor settles back to 1.0x.
* **No global mouse hook.** Motion comes from a background Raw Input sink
  (`RegisterRawInputDevices` + `RIDEV_INPUTSINK` on an `HWND_MESSAGE`
  window), so `WH_MOUSE_LL` is not used and other apps see no added latency.
* **Opt-in diagnostics only.** `--debug` is off by default; when omitted no
  debug file is opened, created or written, and each log site is one relaxed
  atomic load.
* **Test isolation.** Unit tests use per-test temp directories, never touch
  `%APPDATA%`, and never create a tray window or message loop.

## Architecture

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | Single-threaded message loop, `--debug` parsing, single-instance mutex, DPI awareness, Test Pop / menu handling, fatal startup dialogs, teardown order |
| `src/config.rs` | Load / auto-generate `%APPDATA%\CursorPop\config.toml`, `config_version` + v1→v2 threshold migration, defaults, clamping, commented template |
| `src/raw_input.rs` | Hidden `HWND_MESSAGE` window + `RIDEV_INPUTSINK` registration, explicit relative-flag check, `RAWMOUSE` delta parsing into a bounded queue, error/delta debug logging |
| `src/shake.rs` | Pure, unit-tested in-place shake detector (ring buffer of 10 ms buckets, 750 ms window, strict direction alternation, rejection reasons for diagnostics) |
| `src/suppress.rs` | `SHQueryUserNotificationState` (only D3D fullscreen + presentation mode block) + foreground process check against `ignore_apps`; `inspect()` report for `--debug` |
| `src/overlay.rs` | Cursor snapshot → premultiplied BGRA, vector-arrow fallback, resampling, temporary layered window, 60 fps animation, logged `UpdateLayeredWindow` errors |
| `src/tray.rs` | `Shell_NotifyIconW` tray icon and right-click menu (Test Pop, Pause/Resume, Open config.toml, Reload Config, Quit) |
| `src/debug.rs` | `--debug` gate, `%TEMP%\cursorpop-debug.log` sink, `dlog!` macro |

### Shake detection

Raw input arrives at up to 1000+ Hz where one event can be ~1 px, so deltas
are first merged into 10 ms buckets (polling-rate agnostic). The bucket ring
covers `window_ms` and is cut into runs of consecutive same-direction X
motion. A pop triggers only when the **trailing run** has at least
`min_reversals + 1` fast segments that **strictly alternate in direction**
(a same-direction repeat split by a sub-threshold gap is not counted as a
reversal), each fast enough on average (`min_velocity`), with each step at
least `min_step_px`, and the whole path fits inside a `max_box_px` ×
`max_box_px` bounding box. Sweeps, scrubbing back and forth across a
timeline, slow circles, jitter and single flicks all fail at least one of
those gates. After a trigger the buffer is cleared and a 350 ms detector
cooldown plus a 200 ms post-animation guard apply.

Raw input is reported in device counts (mickeys), independent of the Windows
pointer-speed setting. The v2 defaults are sized for realistic 800–1600 DPI
hand wiggles (tested with quantized sinusoidal motions at 125 Hz, 500 Hz and
1000 Hz polling):

| Key | v1 default | v2 default | Why |
| --- | --- | --- | --- |
| `window_ms` | 350 | **750** | 350 ms demanded ~6+ Hz; 750 ms fits a relaxed ~3 Hz wiggle (5 swings). |
| `min_velocity` | 900.0 | **600.0** | 900 rejected gentle ±0.5 cm wiggles at 800 DPI. |
| `min_step_px` | 6.0 | **3.0** | Below the per-bucket speed of a genuine swing so one slow bucket does not split it. |
| `min_reversals` | 4 | **4** | 5 swings = 4 reversals. |
| `max_box_px` | 120.0 | **1200.0** | 120 counts was only ~2–4 mm at 800–1600 DPI; 1200 is ~1.9 cm p-p at 1600 DPI / ~3.8 cm at 800 DPI, still far smaller than a scrub or sweep. |

### Suppression

A trigger is suppressed only when:

* `SHQueryUserNotificationState` returns `QUNS_RUNNING_D3D_FULL_SCREEN` or
  `QUNS_PRESENTATION_MODE`, **or**
* the foreground executable name matches `ignore_apps` (case-insensitive).

`QUNS_BUSY` is deliberately **not** blocked: Windows 10/11 report it during
ordinary desktop/borderless-window use and with Focus Assist on, which was
silently suppressing real shakes. `--debug` logs the observed state, HRESULT
(on query failure), foreground executable and the allow/suppress verdict.

### Animation

`ease-out` grow (130 ms) → hold (`hold_ms`) → `ease-in-out` cubic shrink
(200 ms) back to 1.0x. Shrink starts slow (ease-in) and lands softly
instead of snapping in the final frame. Frames are driven by a `WM_TIMER`
(~16 ms) that only exists while the overlay exists.

### Cursor image

Always read the active cursor's own bitmap first — including when `hCursor`
equals the standard `IDC_ARROW` handle, because a custom Windows cursor scheme
resolves that handle to themed artwork:

1. `GetCursorInfo` + `GetIconInfo`, `GetDIBits` to 32bpp BGRA, alpha channel if
   present, otherwise the 1bpp AND mask, then premultiplied and bilinearly
   upscaled. This preserves custom cursor themes, I-beams, hands, resize arrows
   and app cursors.
2. If extraction fails or the format is unsupported (monochrome cursor,
   unreadable mask, bit depth other than 24/32), dimensions are read from the
   handle and a 3x3-supersampled white vector arrow with a dark outline is
   rendered at that size (32x32 if dimensions are unreadable).
3. If extraction succeeds but every pixel is fully transparent, the snapshot
   is treated as empty and the same vector-arrow fallback is used — never a
   black box or an invisible overlay.

## Diagnostics

### `--debug`

Launch with `--debug` (e.g. `cursorpop.exe --debug`) to write a trace to
`%TEMP%\cursorpop-debug.log`. The file is truncated once at startup and each
line is flushed immediately, stamped with milliseconds since startup.
Without the flag nothing is opened or written. The trace records:

* startup: version, PID, DPI-awareness result, config path and the full
  effective config (including sensitivity thresholds), single-instance state;
* tray init: window handle, `Shell_NotifyIconW(NIM_ADD)` result/error,
  `TaskbarCreated` re-adds, menu selections;
* raw input: `CreateWindowExW` / `RegisterRawInputDevices` failures with
  OS error codes, registration handle/flags, every accepted relative delta
  (`dx`, `dy`, `usFlags`, `t_ms`), and every skipped report (non-mouse,
  absolute/tablet/RDP, zero delta, `GetRawInputData` failures with
  `GetLastError` and `cbSizeHeader`);
* shake: each trigger with the delta and event age, plus throttled
  non-trigger reasons (`NotEnoughSwings { fast_swings, needed, box }`,
  `TooWide { box, max }`, `Cooldown { remaining_ms }`) and the 200 ms
  post-animation guard rejection;
* suppression: sampled state/foreground/verdict on startup, once per second
  while the mouse moves (logged on change or heartbeat), and re-checked at
  every trigger;
* overlay: cursor capture path (bitmap dimensions + hotspot + transparency
  source, empty snapshot, or vector-arrow fallback), `Animator::start` and
  `Overlay::new` failures, `GetCursorPos` / `GetDC` failures,
  `UpdateLayeredWindow` success and failures with `GetLastError`, the first
  `ShowWindow(SW_SHOWNOACTIVATE)` call, per-frame failures, `SetTimer` errors
  and animation settle;
* tray actions: Test Pop, Pause/Resume, Open config.toml
  (`ShellExecuteW` result), Reload Config success/failure, Quit.

Startup fatal errors (raw-input sink or tray icon creation) are logged under
`--debug` **and** shown in a `MessageBoxW` error dialog instead of exiting
silently.

### Test Pop

The tray menu's first item, **Test Pop**, immediately starts the pop
animation at the current cursor position, bypassing the shake detector,
suppression, pause state and the post-animation guard. It exercises the
cursor capture → layered window → `UpdateLayeredWindow` pipeline on demand.

## Configuration

`%APPDATA%\CursorPop\config.toml` is generated on first run:

```toml
config_version = 2
enabled = true
max_scale = 3.5
hold_ms = 450
ignore_apps = ["Adobe Premiere Pro.exe", "VALORANT-Win64-Shipping.exe"]

[sensitivity]
window_ms = 750
min_velocity = 600.0
min_step_px = 3.0
min_reversals = 4
max_box_px = 1200.0
```

Edit, save, then pick **Reload Config** from the tray menu. A malformed
file is never overwritten: the app keeps running with its previous
(in-memory) settings. Out-of-range or non-finite values are clamped.

### Migration from v1

v1 files have no `config_version` key (or `config_version = 1`). On load,
each sensitivity field still equal to the exact v1 default is upgraded to
the v2 default; fields the user customized are kept as-is, and the migrated
file is rewritten once with `config_version = 2`. A file that already says
`config_version = 2` is never migrated or rewritten, even if it explicitly
sets the old v1 values (so hand-tuned thresholds are preserved). The live
config created by v1 is therefore upgraded automatically on next launch, or
immediately when **Reload Config** is used.

## Build & Test

```powershell
cargo test
cargo build --release
# target\release\cursorpop.exe
```

Release profile: `opt-level = "z"`, LTO, `panic = "abort"`, `strip = true`,
`codegen-units = 1`.

## Verification Status

Verified in this session:

* `cargo test` — 64 passed, 0 failed, 0 ignored (config defaults +
  generation/parsing/sanitizing + v1→v2 migration and v2 preservation in
  temp dirs, realistic 800/1600 DPI wiggles at 125/500/1000 Hz polling,
  trigger/non-trigger cases, alternation false-positive guard, rejection
  outcomes, suppression state mapping incl. `QUNS_BUSY` allowed, overlay
  math/timeline/vector-arrow checks, in-memory GDI custom alpha cursor
  extraction, legacy 24bpp/zero-alpha AND-mask extraction, standard
  `IDC_ARROW` handle snapshot, empty/unreadable cursor fallback, raw-input
  flag/header/queue checks, tray menu id mapping, debug-disabled no-op).
* `cargo build --release` — succeeds with zero warnings; `cursorpop.exe`
  is **519,680 bytes (507.5 KB / 0.50 MB)**, SHA-256
  `023850D40EC706955DC76D8DA03DEE044B91273B3FC57361B9D47E9979729B93`.
* The rebuilt exe was **not** launched for this custom-cursor fix (no
  `cursorpop` process running, no debug log created).

Not verified (the exe was deliberately not launched):

* Live shake → pop on real hardware, **Test Pop** visibility on screen,
  tray menu interaction, icon appearance in the notification area,
  suppression inside Premiere Pro / VALORANT / exclusive fullscreen.
* Actual contents of `%TEMP%\cursorpop-debug.log` from a real `--debug` run
  (log call sites compile and the off-state test passes; the on-state path
  has not been exercised live).
* Idle RAM (~1–2 MB expected: tiny image, raw-input + tray windows only)
  and 0.0% idle CPU; both need Task Manager confirmation on a real run.

## Known Edge Cases / TODOs in `overlay.rs`

* **Real cursor stays visible.** The 1x system cursor is drawn on top of the
  enlarged copy at the hotspot (safe by design: nothing is hidden, so a crash
  can never leave the cursor invisible). An optional guarded
  `ShowCursor(FALSE)` during animation could remove the slight double image
  at the tip, but it trades away crash safety.
* **Cursor bitmap path needs live visual confirmation.** Extraction is now
  covered by unit tests using in-memory GDI custom alpha cursors and handmade
  24bpp/zero-alpha DIBs with AND masks (plus a snapshot of the active
  `IDC_ARROW` handle), but enlarged custom-theme cursors and non-arrow cursors
  have not been visually confirmed on screen. Alpha cursors and AND-mask
  cursors are both implemented; monochrome cursors fall back to the vector
  arrow.
* **Bitmap upscaling is bilinear.** Custom cursors at 3.5x will look slightly
  soft; a 2D vector redraw is not possible for arbitrary bitmaps. Lanczos or
  a sharpening pass would be the next step.
* **Vector arrow render cost at extreme settings.** The arrow is rendered
  once per pop at `base_size × max_scale` with 3x3 supersampling. At default
  3.5x that is 112×112 (imperceptible), but at `max_scale = 8` on a 48 px
  DPI cursor it is 384×384 and may add a few tens of ms to the first frame.
  A cached max-size render or analytic AA would fix this.
* **Per-monitor DPI changes mid-animation** are not handled (the bitmap is
  sized from the cursor at trigger time).
* **Animation frame pacing** relies on `WM_TIMER` (~15.6 ms, ≈64 fps). It is
  close to 60 fps but not vsync-locked; a waitable timer or
  `DwmFlush`-paced loop would be smoother at a small idle-complexity cost.
* **Cursor is hidden** (`CURSOR_SHOWING` clear) at trigger time → the vector
  arrow is shown instead of a snapshot.
* **Elevated foreground windows** (UIPI) still receive our sink input, but
  `QueryFullProcessImageNameW` on an elevated process can fail for a
  non-elevated CursorPop; `ignore_apps` then falls back to the shell's
  notification state alone. Run elevated if you need matching on elevated
  apps.

## Runtime Notes

* Only one instance runs (named mutex `Local\CursorPop.SingleInstance`).
* If Explorer restarts, the tray icon re-registers on `TaskbarCreated`.
* Pause/Resume lives in memory only; `enabled` in the file is re-read on
  **Reload Config** and at startup.
* Debug-only throttling: non-trigger shake reasons are logged at most every
  250 ms (or when the reason changes); suppression state is sampled at most
  once per second while the mouse moves and logged on change or every 5 s.
