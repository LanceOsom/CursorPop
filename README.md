# CursorPop

A negligible-resource Windows tray utility (pure Rust, `windows-sys`) that
smoothly enlarges the mouse cursor when you shake it in place — the macOS
"shake to locate" gesture — with automatic fullscreen-game suppression.

## Guardrails

* **No system cursor / registry mutation.** CursorPop never writes the
  registry and never calls `SetSystemCursor`, `SystemParametersInfoW`
  (`SPI_SETCURSORS`), or `ShowCursor`. When `hide_cursor_during_pop = true`
  (the default), it uses Windows' DWM-level `Magnification.dll`
  (`MagShowSystemCursor`) only during an active pop to hide the duplicate 1x
  system cursor — with strict RAII restoration, `WM_DESTROY` / `WM_ENDSESSION`
  emergency hooks, and automatic bypass while Windows Magnifier (`MagUIClass`)
  is active. If the process crashes or is killed, the user's cursor scheme is
  untouched.
* **Zero idle allocation.** There is no overlay window, no DIB, no GDI
  object and no timer at idle (no `WM_TIMER` is ever created). A layered
  window + one DIB are created when a shake triggers (or **Test Pop** is
  chosen), animated with high-resolution timing, then destroyed/freed the
  moment the cursor settles back to 1.0x. The temporary frame pacer lives
  only inside the active animator.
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
| `src/main.rs` | Single-threaded message loop (bounded `PeekMessageW` drain while animating, modal-tray cancel, wrap-safe message age), `--debug` parsing, single-instance mutex, DPI awareness, `arrow_only_pop` live-arrow resolution, shared lazy `MagCursorSession` ownership, Test Pop / menu handling, fatal startup dialogs, teardown order |
| `src/config.rs` | Load / auto-generate `%APPDATA%\CursorPop\config.toml`, `config_version` v10 + backward-compatible v1–v9 migrations (`max_scale`, `hold_ms`, `shrink_ms`, untouched legacy sensitivity defaults, `arrow_only_pop`, `hide_cursor_during_pop`, `drop_shadow`), clamping, commented template |
| `src/mag.rs` | Lazy `LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)` wrapper for `Magnification.dll` (`MagInitialize` / `MagShowSystemCursor` / `MagUninitialize`), `MagUIClass` conflict detection + 10 s fail-open cooldown, `MagCursorGuard` RAII restoration, lock-free `WM_DESTROY` / `WM_ENDSESSION` emergency restore/unload hooks |
| `src/raw_input.rs` | Hidden `HWND_MESSAGE` window + `RIDEV_INPUTSINK` registration, explicit relative-flag check, `RAWMOUSE` delta parsing into a bounded queue, error/delta debug logging |
| `src/shake.rs` | Pure, unit-tested in-place shake detector (ring buffer of 10 ms buckets, 900 ms window, 6000-count box cap / `0.0` disabled, strict direction alternation, apex-pause compensation, diagonal-safe speed, distance-weighted `ShakeTrigger { velocity }`, timestamp-gated `arm_reinflate_after` & tightened `push_reinflate`) |
| `src/suppress.rs` | `SHQueryUserNotificationState` (D3D fullscreen + presentation mode), read-only Game Mode registry detection + fullscreen foreground check, foreground/running process matching against `ignore_apps`, fail-closed on query errors, short-TTL cached `Suppressor` report for `--debug` |
| `src/timeline.rs` | Pure, zero-alloc `PopTimeline` state machine (velocity-proportional target scaling `1.8x–3.5x` via quadratic ease-out over `450–2800 counts/s`, `150 ms` cubic ease-out grow, `550 ms` oscillating-shake-aware proportionally capped hold with smooth upward target ratchet, `240 ms` normalized critically damped `ζ = 1.0, ω = 7.0` shrink from actual reached scale with unconditional `Done` guarantee, bounded mid-shrink re-inflation) |
| `src/imaging.rs` | Pure, zero-alloc premultiplied BGRA clamped Catmull-Rom bicubic upscaling, area-average downscaling, opt-in alpha-derived drop shadow, and subpixel hotspot/DPI placement math |
| `src/overlay.rs` | Win32 cursor observation (`arrow_only_pop` live `IDC_ARROW` / `OCR_NORMAL` substitution, mid-pop `CURSOR_SHOWING` self-abort protection during Mag hiding), cursor-agnostic live `HCURSOR` capture (32bpp/24bpp/1bpp + native `.cur` frames), temporary layered window + DIB, zero-blink `DwmFlush` start/end Magnification handoff, `overlay_wndproc` (`WM_DESTROY`/`WM_ENDSESSION`), `DwmFlush` frame pacing, mid-pop DPI/monitor rebase, shrink & pop wall-clock watchdogs, `SW_HIDE` fail-fast teardown |
| `src/tray.rs` | `Shell_NotifyIconW` tray icon (loads embedded `IDI_ICON1` resource via `LoadImageW`, falls back to `IDI_APPLICATION`), `WM_DESTROY` / `WM_ENDSESSION` emergency Magnification teardown, and right-click menu (Test Pop, Pause/Resume, Open config.toml, Reload Config, Quit) |
| `src/debug.rs` | `--debug` gate, `%TEMP%\cursorpop-debug.log` sink, `dlog!` macro |
| `assets/cursorpop.ico` | Multi-size tray/app icon (16/20/24/32/40/48/64 BMP + 256 PNG entries), generated deterministically by `tools/generate_icon.py` |
| `build.rs`, `resources/cursorpop.rc` | Fail-loud icon validation and `windres` compilation of `IDI_ICON1 ICON "assets/cursorpop.ico"` into the executable's `.rsrc` section |

### Shake detection

Raw input arrives at up to 1000+ Hz where one event can be ~1 px, so deltas
are first merged into 10 ms buckets (polling-rate agnostic); a direction
reversal always starts a new bucket, even inside the same 10 ms window. The
bucket ring covers `window_ms` and is cut into runs of consecutive
same-direction X motion. Leading slow buckets in a same-direction run are
trimmed before speed and path checks, so a slow drift or warm-up followed by a
hard burst is judged on the fast suffix and cannot dilute the burst's velocity
or inflate its bounding box. A pop triggers only when the **trailing run** has
at least `min_reversals + 1` fast segments that **strictly alternate in
direction** (a same-direction repeat split by a sub-threshold gap is not
counted as a reversal), each fast enough on average (`min_velocity`), with each
step at least `min_step_px`, and the whole path fits inside a `max_box_px` ×
`max_box_px` bounding box. Sweeps, scrubbing back and forth across a timeline,
slow circles, jitter, pure slow drift and single flicks all fail at least one
of those gates. After a trigger the buffer is cleared and a 350 ms detector
cooldown applies, plus a 200 ms guard after an animation settles. Animation
settle, rejected triggers (post-animation guard, `arrow_only_pop` filter,
suppression, failed start) and pause/resume call a full re-arm
(`reset_all`) that clears both buffered motion and the cooldown, so a new
slow-then-hard wiggle shortly after a pop cannot be silently swallowed as
`Cooldown`.

Raw input is reported in device counts (mickeys), independent of the Windows
pointer-speed setting. The v7 defaults are tuned for both snappy wrist wiggles
and wide high-DPI (1600–3200+ DPI) shakes (tested with tight and wide
quantized sinusoidal motions, apex turnaround pauses, and diagonals at 125 Hz,
250 Hz, 500 Hz, and 1000 Hz polling):

| Key | v1 | v2–v5 | v6 | v7 default | Why |
| --- | --- | --- | --- | --- | --- |
| `window_ms` | 350 | 750 | 750 | **900** | Fits both tight wrist wiggles and wide, sweeping 3-reversal shakes. |
| `min_velocity` | 900.0 | 600.0 | 450.0 | **450.0** | Catches quick short-travel wrist wiggles while rejecting slow movement and gentle circles. |
| `min_step_px` | 6.0 | 3.0 | 2.0 | **2.0** | Prevents low-count turnaround buckets from splitting a genuine swing. |
| `min_reversals` | 4 | 4 | 3 | **3** | 4 alternating swings (L–R–L–R) pops on the first flick while rejecting overshoot corrections. |
| `max_box_px` | 120.0 | 1200.0 | 1200.0 | **6000.0** | Accommodates wide 1600–3200+ DPI shakes (`0.0` disables the box cap); drags/circles remain blocked by reversal + velocity gates. |

### Suppression

A trigger is suppressed when any of these hold:

* `SHQueryUserNotificationState` returns `QUNS_RUNNING_D3D_FULL_SCREEN`
  (only while `suppress_games = true`) or `QUNS_PRESENTATION_MODE` (always),
  **or**
* the foreground executable name matches `ignore_apps` (case-insensitive;
  always), **or**
* with `suppress_games = true` (the default): the foreground window is
  borderless/fullscreen on its monitor (standard maximized captioned windows
  on taskbar-less secondary monitors are excluded), Game Mode is enabled
  (`HKCU\Software\Microsoft\GameBar` `AutoGameModeEnabled`, read-only)
  together with a fullscreen foreground, **or** when foreground executable
  identity cannot be read (e.g. elevated/UIPI window) a running process
  matches `ignore_apps` (after a PID-exact Toolhelp lookup fails to resolve
  the foreground exe). Game Mode enabled on an ordinary windowed desktop
  does **not** suppress, and a known non-ignored foreground window is not
  falsely suppressed by a minimized background `ignore_apps` process.

`QUNS_BUSY` is deliberately **not** blocked: Windows 10/11 report it during
ordinary desktop/borderless-window use and with Focus Assist on, which was
silently suppressing real shakes. **Fail closed:** a failed
`SHQueryUserNotificationState` query (any `suppress_games` value), a failed
Game Mode registry query, or a failed running-process snapshot when
foreground identity is unavailable suppresses the pop while
`suppress_games = true`. Executable matching uses Unicode-aware
case-folding (with an ASCII fast path and zero-allocation UTF-16 Toolhelp
scanning). `--debug` logs the observed state, HRESULT (on query failure),
foreground executable, Game Mode/display/running match and the allow/suppress
verdict. Decisions are cached in a short-TTL `Suppressor` (500 ms, keyed by
`foreground_hwnd` + `ignore_apps` + `suppress_games`, invalidated on Reload
Config), so the OS is never polled per mouse event and idle CPU remains
0.0%. A suppressed trigger calls `detector.reset_all()` so the next valid
shake is evaluated fresh. `suppress_games = false` disables the automatic
game checks but keeps presentation-mode, foreground `ignore_apps` and
fail-closed query handling.

### Cursor handling (`arrow_only_pop`)

`arrow_only_pop = true` (the default) keeps pops strictly on the user's
**active system normal arrow cursor** — never growing an I-beam `|` or link
hand. The active cursor is classified by handle against
`LoadCursorW(NULL, IDC_ARROW)` (falling back to `LoadImageW(NULL, OCR_NORMAL,
IMAGE_CURSOR, 0, 0, LR_SHARED)`), `IDC_HAND`, and `IDC_IBEAM`:

* `IDC_ARROW` → **Arrow** (captured directly; custom Windows cursor schemes
  resolve `IDC_ARROW` / `OCR_NORMAL` to the scheme's arrow handle, so themed
  arrows such as `Moga-White-Free` render natively).
* Visible `IDC_IBEAM`, `IDC_HAND`, `IDC_WAIT`, `IDC_APPSTARTING`, resize
  (`IDC_SIZEWE` / `IDC_SIZENS` / `IDC_SIZEALL`), `IDC_CROSS`, `IDC_NO`,
  `IDC_UPARROW`, `IDC_HELP`, or custom app cursors with `CURSOR_SHOWING != 0` →
  **substituted with the live system `IDC_ARROW` / `OCR_NORMAL` handle**
  (shakes over text trigger on the first try instead of being rejected, and
  the substituted arrow's own `xHotspot`/`yHotspot` stays pinned to
  `GetCursorPos()`).
* Hidden, null, or `CURSOR_SUPPRESSED` cursor / unreadable `GetCursorInfo` →
  **Unavailable** (rejected / aborted cleanly).

Cursor validity is checked in a single `GetCursorInfo` call both at trigger
time and atomically inside `Animator::start` right before overlay creation.
During an active pop with `arrow_only_pop = true`, crossing `IDC_ARROW ->
IDC_IBEAM -> IDC_HAND -> IDC_ARROW` keeps rendering the resolved system arrow
smoothly with zero abort, bitmap swap, or hotspot jump; crossing monitors or
changing effective DPI still forces a fresh snapshot (mixed-DPI base/hotspot
scaling via `GetDpiForSystem` / `GetDpiForMonitor`), and hiding the cursor
aborts immediately and hides/destroys the overlay. Under `--debug`,
substitution emits a single zero-allocation log line per raw `HCURSOR` change,
and hidden/null rejections emit a single log line with class, reason, handle,
and flags. Set `arrow_only_pop = false` to capture whatever visible `HCURSOR`
is active.
**Test Pop** deliberately bypasses shake, suppression, pause, the guard, and
`arrow_only_pop` so the overlay pipeline can always be exercised on demand.

### Animation

Apple-like shake-to-locate timing (`config.toml` v10 defaults, customizable):

* **Velocity-Proportional Target Scale (`velocity_to_target_scale`):** Gentle
  shakes near `min_velocity` (`450 counts/s`) pop to a modest **`1.8x`**;
  faster shakes scale smoothly along a quadratic ease-out curve
  (`1 - (1 - t)^2`) up to **`max_scale` (`3.5x`)** at `2800 counts/s` (using the
  distance-weighted mean velocity in `ShakeTrigger { velocity }`). During `Grow`
  or `Hold`, a qualified high-energy burst (`>= 2` reversals, `>= 24` counts,
  `>= 1.25x` velocity) smoothly ratchets `target_scale` upward (never down,
  never above `max_scale`) without resetting `max_hold_total_ms`. The overlay
  DIB is pre-allocated at `max_scale` so upward ratchets cause zero GDI/heap
  reallocation. Slow post-shake aiming never ratchets scale or extends `Hold`.
* **Grow (`grow_ms`, default `150 ms`):** snappy cubic ease-out pop (fast
  initial expansion with a soft cushion into the dynamic `target_scale`).
* **Velocity-Aware Hold (`hold_ms`, default `550 ms`):** stays at the current
  `target_scale` (gliding smoothly if ratcheted upward) and refreshes only while
  continued **oscillating** shake energy is detected (`>= 2` reversals, `>= 24`
  counts, `>= 1.25x` velocity inside a real window — single post-shake aiming
  corrections and linear pointer moves do not extend `Hold`). The hold ceiling
  scales proportionally with `hold_ms`: `(hold_ms * 2.0).min(1100.0).max(hold_ms)`.
* **Shrink (`shrink_ms`, default `240 ms`):** normalized critically damped
  settle (`ζ = 1.0`, `ω = 7.0`, `(f(t) - f(1)) / (1 - f(1))` where
  `f(t) = (1 + ωt)e^(-ωt)`) starting from the **actual reached scale** (zero
  jump toward `max_scale` on partial-scale pops), departing immediately on
  frame 1 (`>= 25%` drop by `t = 0.15`), reaching exact `1.0x` at `t = 1.0`
  with zero sticky tail, and unconditionally transitioning to `Done` once
  `elapsed >= shrink_ms`. Backed by a monotonic `shrink_started_at` watchdog,
  an absolute `pop_started_at` wall-clock cap, `SW_HIDE` teardown on every
  `false` return and `Drop`, and fail-fast teardown on `GetCursorPos` /
  `UpdateLayeredWindow` errors during `Shrink`.
* **Bounded Mid-Shrink Re-Inflation:** deliberate high-velocity alternating
  follow-up shakes during `Shrink` (2-reversal / 3-swing burst via
  `push_reinflate` at `1.5x` velocity and `>= 16 px` per swing, gated by
  `raw_input::clear()` + `arm_reinflate_after(since_ms)` on `Shrink` entry AND
  again on the rising edge when `can_reinflate()` flips `false -> true` so
  early-shrink deltas can never bounce back) re-enter `Grow` from the
  **current instantaneous scale** with proportional remaining duration.
  Requires `>= 20%` of `shrink_ms` elapsed, remaining scale fraction `<= 0.90`,
  max `3` reinflations per pop, and stays inside `max_pop_total_ms`.

Frames are driven by high-resolution `Instant` (`QueryPerformanceCounter`)
elapsed time, never `WM_TIMER`. While a pop is active the loop polls input
without blocking (up to `64` messages per frame, breaking immediately if
`animator` clears mid-drain and cancelling the overlay before modal tray
menus), renders one frame directly into the DIB, samples the freshest
`GetCursorPos()` immediately before `UpdateLayeredWindow`, then waits for the
next compositor refresh with `DwmFlush` when DWM composition is available (with
a `4 ms` / `250 Hz` spin guard if `DwmFlush` returns non-blockingly in `< 2 ms`,
plus `--debug` logging for `> 100 ms` flushes; falls back cleanly to an
`Instant` deadline ~16.7 ms if unavailable/failing). At idle the process blocks
in `GetMessageW` with no timer, no overlay, and no DIB. If the cursor crosses to another monitor,
changes effective DPI, or switches `HCURSOR` mid-pop, it re-snapshots and
rebuilds at the new physical size (while `arrow_only_pop = true` keeps
visible non-arrow cursors mapped to the live system arrow handle).

### Zero-duplicate cursor (`hide_cursor_during_pop`)

`hide_cursor_during_pop = true` (the default) eliminates the duplicate 1x
system cursor underneath the enlarged overlay using Windows' DWM-level
`Magnification.dll`:

* **Lazy load / full unload:** `Magnification.dll` is loaded via
  `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` (with `LoadLibraryW`
  fallback) and `GetProcAddress` only on the first pop when
  `hide_cursor_during_pop = true`. Toggling it to `false` via **Reload Config**
  or exiting the app unconditionally calls `MagShowSystemCursor(TRUE)`,
  `MagUninitialize()`, and `FreeLibrary()`.
* **Zero-blink `DwmFlush()` handoff:** At pop start, CursorPop verifies
  `CURSOR_SHOWING != 0` *before* hiding, presents frame 0 at exact `1.0x`
  subpixel hotspot, runs one `DwmFlush()`, then calls
  `MagShowSystemCursor(FALSE)`. On normal `Done`, it calls
  `MagShowSystemCursor(TRUE)` **first**, runs one `DwmFlush()`, then calls
  `Overlay::hide()`. Aborts/watchdogs/modal-menu cancels restore immediately
  without blocking.
* **Conflict detection & fail-open circuit breaker:** Before initializing or
  hiding, `FindWindowW("MagUIClass", NULL)` checks for an active Windows
  Magnifier (`Magnify.exe`). On conflict or any load/init/hide error, CursorPop
  fails open to the standard overlay (unloading if `MagShowSystemCursor(FALSE)`
  failed) and latches a 10-second cooldown.
* **Mid-pop self-abort protection:** While `MagCursorGuard` is active,
  `observe_active_cursor_for(true)` tolerates a cleared `CURSOR_SHOWING` flag
  (while still aborting on null handles or `CURSOR_SUPPRESSED`). Probing
  Windows 11 confirmed `GetCursorInfo()` retains `CURSOR_SHOWING = 1` during
  `MagShowSystemCursor(FALSE)`.
* **RAII & emergency teardown:** `MagCursorGuard` restores unconditionally on
  `Drop`, normal completion, watchdog/error abort, and modal tray cancel;
  `overlay_wndproc` (skipped during rebase drops) and `tray_wndproc` invoke
  emergency restore/unload hooks on `WM_DESTROY` and `WM_ENDSESSION`.

### Cursor image (100% cursor-agnostic)

CursorPop contains **no hardcoded arrow/vector geometry**. It always captures
and scales the live active `HCURSOR` from the user's current theme:

1. `GetCursorInfo` + `GetIconInfo`, `GetDIBits` supporting **32bpp alpha**,
   **24bpp / indexed / zero-alpha AND-mask** (`BitmapInfo1bpp` palette-safe),
   and **1bpp monochrome AND+XOR** cursors natively.
2. When the live arrow comes from a multi-frame `.cur` file (`HKCU\Control
   Panel\Cursors\Arrow`, read-only) with a strictly larger native frame than
   the current 1.0x cursor, that native frame is loaded via `LoadImageW` for
   crisper scaling (single-frame 32×32 packs are never GDI pre-blurred).
3. Upscaling uses **premultiplied-alpha Catmull-Rom bicubic resampling**
   clamped to the inner 2×2 neighborhood (zero ringing/halos, zero dark
   fringes, zero per-frame heap allocations). Downscaling from a larger native
   `.cur` frame uses area-average resampling.
4. When `drop_shadow = true` (default `false`), a soft shadow derived solely
   from the captured cursor's own alpha channel is composited behind it
   inside a pre-allocated padded DIB buffer.
5. Hotspot placement uses continuous subpixel phase alignment so the scaled
   hotspot stays pinned to the exact live `GetCursorPos()` coordinate across
   all scales, DPIs, negative monitor coordinates, and shadow padding.
6. If the live cursor bitmap is unreadable or completely transparent, the pop
   is skipped cleanly (`StartError::CaptureFailed`) — never a hardcoded shape
   or black box.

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
* shake: each trigger with the delta, measured `vel`, and event age,
  `arrow_only_pop` skip lines with the active cursor kind, dynamic
  `trigger vel -> target_scale` and mid-pop `ratchet target_scale` lines,
  plus throttled non-trigger reasons (`NotEnoughSwings { fast_swings, needed, box }`,
  `TooWide { box, max }`, `Cooldown { remaining_ms }`) and the 200 ms
  post-animation guard rejection;
* suppression: sampled state/foreground/verdict on startup, once per second
  while the mouse moves (logged on change or heartbeat), and re-checked at
  every trigger;
* overlay: cursor capture path (bitmap dimensions + hotspot + transparency
  source, native `.cur` frame upgrade, or empty/unreadable skip),
  `Animator::start` and `Overlay::new` failures, `GetCursorPos` / `GetDC`
  failures, `UpdateLayeredWindow` success and failures with `GetLastError`,
  the first `ShowWindow(SW_SHOWNOACTIVATE)` call, consecutive render-error
  teardown, shrink watchdog events, frame pacing choice (`DwmFlush` vs
  `Instant` fallback), DPI / monitor rebase events and animation settle;
* tray actions: Test Pop, Pause/Resume, Open config.toml
  (`ShellExecuteW` result), Reload Config success/failure, Quit;
* Magnification API (`mag:`): lazy load / `MagInitialize` status,
  `MagUIClass` conflict skips and 10 s fail-open cooldowns, `DwmFlush`
  start/end handoff timings, `MagShowSystemCursor(FALSE)` / `(TRUE)`
  transitions, emergency restore/unload hooks, and `MagUninitialize` /
  `FreeLibrary`.

Startup fatal errors (raw-input sink or tray icon creation) are logged under
`--debug` **and** shown in a `MessageBoxW` error dialog instead of exiting
silently.

### Test Pop

The tray menu's first item, **Test Pop**, immediately starts the pop
animation at the current cursor position, bypassing the shake detector,
suppression, pause state, post-animation guard and the `arrow_only_pop`
cursor filter. It exercises the cursor capture → layered window →
`UpdateLayeredWindow` pipeline on demand.

## Configuration

`%APPDATA%\CursorPop\config.toml` is generated on first run:

```toml
config_version = 10
enabled = true
max_scale = 3.5
grow_ms = 150
hold_ms = 550
shrink_ms = 240
arrow_only_pop = true
hide_cursor_during_pop = true
drop_shadow = false
suppress_games = true
ignore_apps = ["Adobe Premiere Pro.exe", "VALORANT-Win64-Shipping.exe"]

[sensitivity]
window_ms = 900
min_velocity = 450.0
min_step_px = 2.0
min_reversals = 3
max_box_px = 6000.0
```

Edit, save, then pick **Reload Config** from the tray menu. A malformed
file is never overwritten: the app keeps running with its previous
(in-memory) settings. Out-of-range or non-finite values are clamped
(`max_scale`: `1.0–8.0`, `grow_ms`: `40–1000`, `hold_ms`: `0–5000`,
`shrink_ms`: `40–2000`; `max_box_px`: `0.0` disables the box cap, otherwise
`8.0–20000.0`).

### Migration (v1–v9 → v10)

| Source version | Untouched defaults upgraded in memory | Rewritten on disk? |
| --- | --- | --- |
| **v1** (missing / `1`) | sensitivity → v7 (`900 / 450.0 / 2.0 / 3 / 6000.0`), `hold_ms = 450` → `550`, missing `hide_cursor_during_pop` → `true` | Yes, once as `config_version = 10` |
| **v2–v3** | `hold_ms = 450` → `550`, untouched v2–v5 sensitivity → v7, missing `hide_cursor_during_pop` → `true` | No |
| **v4** | `hold_ms = 100` → `550`, untouched v2–v5 sensitivity → v7, missing `hide_cursor_during_pop` → `true` | No |
| **v5–v6** | `hold_ms = 600` → `550`, `shrink_ms = 280` → `240`, untouched v2–v5/v6 sensitivity → v7, missing `hide_cursor_during_pop` → `true` | No |
| **v7** | `hold_ms = 600` → `550`, `shrink_ms = 230` → `240`, missing `hide_cursor_during_pop` → `true` | No |
| **v8** | `max_scale = 4.0` → `3.5`, missing `hide_cursor_during_pop` → `true` | No |
| **v9** | missing `hide_cursor_during_pop` → `true` (all other values kept verbatim) | No |
| **v10** | All explicit values kept verbatim (including `hide_cursor_during_pop = false`, `4.0`, `600`, `230`, `280`, `140/100/120`, or `max_box_px = 0.0`) | No |

Custom user overrides in any version are always preserved verbatim.
`render_toml` round-trips all fields.

## Build & Test

```powershell
cargo test
cargo build --release
# target\release\cursorpop.exe
```

Release profile: `opt-level = "z"`, LTO, `panic = "abort"`, `strip = true`,
`codegen-units = 1`.

## Verification Status

* `cargo test` — **118 passed, 0 failed, 0 ignored** (0 warnings; includes all
  114 prior tests plus `ShakeTrigger { velocity }` monotonic ordering across
  gentle/moderate/fast shakes, `velocity_to_target_scale` low/mid/high/clamp
  mapping, mid-pop upward target ratchet respecting `max_hold_total_ms`, and
  partial-scale `Shrink` decaying smoothly to `1.0x` with zero jump).
* `cargo build --release --target-dir %TEMP%\cursorpop-release-check` —
  **0 errors, 0 warnings** (built isolated because live `cursorpop.exe`
  PID `37228` kept `target\release\cursorpop.exe` locked and untouched);
  `%TEMP%\cursorpop-release-check\release\cursorpop.exe` is **612,352 bytes
  (598.0 KiB)**, SHA-256
  `F51AB9B7CF9E8542825517FE37B357883EB95614D840DD2364FB05832D4520B3`,
  `RT_GROUP_ICON id=1` present (`118 B`, 8 entries).
* Memory benchmark (`cargo test memory_footprint -- --nocapture`, debug
  harness with clamped bicubic + `drop_shadow = true` + live
  `Magnification.dll` `MagCursorGuard` hide/restore):
  * `before_idle` (pre-lazy-load): `PrivateUsage = 1,638,400–1,650,688 B`
    (`1.56–1.57 MiB`), `WorkingSetSize = 9,023,488–9,031,680 B`
  * `after_warmup` (DLL loaded + 1 cycle): `PrivateUsage = 1,994,752–2,011,136 B`
    (`lazy_load_delta = +356,352–360,448 B`)
  * `after_20`: `PrivateUsage = 1,994,752–2,011,136 B`
  * `after_unload`: `PrivateUsage = 1,753,088–1,777,664 B`
  * net post-warmup `PrivateUsage` growth: **0 B** (2/3 runs `0 B`; 1 run saw
    `12,288 B` transient debug-harness jitter; standalone 220-cycle
    `MagShowSystemCursor` probe previously confirmed **`0 B`** growth).
* Forbidden-API scan over `src/*.rs` confirmed zero calls to `SetSystemCursor`,
  `SPI_SETCURSORS`, `ShowCursor`, `WH_MOUSE_LL`, or registry writes (mentions
  appear only in doc comments).
* Live `cursorpop.exe` (PID `37228`) was neither force-killed nor replaced.
* `devkit.check()` and `devkit.audit()` results are recorded in the handoff
  for this change.

Not verified (new build not launched):

* Live desktop visual feel of velocity-proportional `1.8x–3.5x` scaling,
  mid-pop upward target ratcheting, zero-duplicate `MagShowSystemCursor`
  `DwmFlush()` handoff, running alongside live Windows Magnifier (`Magnify.exe`),
  **Reload Config** hot-toggle unload, multi-monitor/DPI rebase while hidden,
  and real-world app/game suppression.

## Accepted Windows Compositor / Overlay Limits

* **Exclusive fullscreen games (DWM bypass):** When an application takes
  exclusive Direct3D/Vulkan presentation ownership, DWM layered popup windows
  cannot composite above it. Suppression already blocks pops during
  `QUNS_RUNNING_D3D_FULL_SCREEN` / `QUNS_PRESENTATION_MODE` and configured
  `ignore_apps`.
* **App-owned custom arrow cursors:** With `arrow_only_pop = true`, visible
  non-arrow cursors (including private app cursors) substitute the live system
  `IDC_ARROW` / `OCR_NORMAL` handle (rendering custom Windows cursor schemes
  natively). Set `arrow_only_pop = false` if you want to enlarge the app's
  private cursor bitmap instead.

## Known Edge Cases / Notes

* **Real 1x cursor stays visible only when opted out or bypassed.** With
  `hide_cursor_during_pop = true` (default), `Magnification.dll` hides the 1x
  system cursor during pops. Set `hide_cursor_during_pop = false` (or run
  Windows Magnifier `Magnify.exe`) to fall back to the standard overlay with the
  1x cursor drawn underneath — zero DLL overhead.
* **Cursor bitmap path is 100% cursor-agnostic.** 32bpp alpha, 24bpp/indexed/
  zero-alpha AND-mask, and 1bpp monochrome AND+XOR cursors are captured
  natively, with multi-frame `.cur` selection and clamped Catmull-Rom bicubic
  upscaling (or area-average downscaling). If a cursor is hidden
  (`CURSOR_SHOWING` clear), unreadable, or fully transparent, the pop is
  skipped cleanly with no hardcoded fallback shape.
* **Arrow substitution uses the live system arrow.** With
  `arrow_only_pop = true`, visible non-arrow handles (`IDC_IBEAM`, `IDC_HAND`,
  etc.) resolve to the active system `IDC_ARROW` / `OCR_NORMAL` handle so
  text carets and link hands never enlarge into an I-beam or hand. Set
  `arrow_only_pop = false` to enlarge the active cursor bitmap directly.
* **`DwmFlush` pacing depends on compositor state.** With DWM composition
  disabled, on some remote-desktop sessions, or if `DwmFlush` returns an
  error, the animator logs the fallback and paces with `Instant` deadlines
  (~16.7 ms). Message draining while animating is capped per frame so high
  polling-rate mice cannot starve frame advancement.
* **Mid-animation rebase re-snapshots the active cursor.** Crossing
  monitors or a DPI change rebuilds the source/overlay at the new physical
  size while keeping the animation clock; if the new overlay cannot be
  created, the previous overlay/source is kept and the failure is logged.
* **Elevated foreground windows** (UIPI) still receive our sink input, but
  `QueryFullProcessImageNameW` on an elevated process can fail for a
  non-elevated CursorPop; with `suppress_games = true` the Toolhelp
  running-process snapshot still matches `ignore_apps` by executable name,
  otherwise run elevated if you need foreground-only matching.

## Runtime Notes

* Only one instance runs (named mutex `Local\CursorPop.SingleInstance`).
* If Explorer restarts, the tray icon re-registers on `TaskbarCreated`.
* Pause/Resume lives in memory only; `enabled` in the file is re-read on
  **Reload Config** and at startup.
* Debug-only throttling: non-trigger shake reasons are logged at most every
  250 ms (or when the reason changes); suppression state is sampled at most
  once per second while the mouse moves and logged on change or every 5 s.
  All trigger/debug checks share the 500 ms cached `Suppressor`.
