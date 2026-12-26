# CursorPop

A negligible-resource Windows tray utility (pure Rust, `windows-sys`) that
smoothly enlarges the mouse cursor when you shake it in place — the macOS
"shake to locate" gesture — with automatic fullscreen-game suppression.

## Try CursorPop

**[Download cursorpop.exe (Windows x64, v1.0.0)](https://github.com/LanceOsom/CursorPop/releases/download/v1.0.0/cursorpop.exe)**

Portable, about 600 KiB. [Release notes and checksum](https://github.com/LanceOsom/CursorPop/releases/tag/v1.0.0) | [Project website and demo](https://lanceosom.github.io/CursorPop/)

1. Download the EXE from the official GitHub release.
2. In PowerShell, open the download folder and run `Get-FileHash -Algorithm SHA256 .\cursorpop.exe`. Compare the hash with the official release notes. Do not run a file if its checksum differs.
3. Run CursorPop and shake your mouse. It stays in the Windows tray; right-click its icon for **Test Pop**, Pause/Resume, Reload Config or Quit.

The executable is unsigned, so Windows may display a SmartScreen warning. Review the release notes, known limitations and source before deciding whether to run it.

**Update or remove:** Quit CursorPop from its tray before replacing or deleting the portable EXE. If you created a startup shortcut, keep it pointed to the new EXE or remove it when uninstalling. Your config remains separate from the executable.

**Feedback:** [Report a bug or compatibility result](https://github.com/LanceOsom/CursorPop/issues/new/choose), [suggest an improvement](https://github.com/LanceOsom/CursorPop/issues/new/choose), or [report a security vulnerability privately](https://github.com/LanceOsom/CursorPop/security/advisories/new). Please remove personal information from logs and screenshots.

## See it in action

![White, black and violet arrows grow on a shake and shrink back to normal](assets/cursorpop.gif)

[Watch the 12-second demo with sound (1080p60 MP4)](assets/cursorpop.mp4)

**Using a custom arrow?** CursorPop follows your Windows arrow theme by default.
To enlarge an app’s own pointer, choose **Open config.toml** from the tray menu,
set `arrow_only_pop = false`, save the file, then choose **Reload Config**.
The demo uses this setting for the black and violet arrows in the test window.

## Windows compatibility

Windows 11 x64 testing is documented. On December 24, 2026, the maintainer reported successful operation of the portable CursorPop on one Windows 10 PC. The exact OS build and full feature matrix remain unverified. The portable release is x64; native ARM64, 32-bit, macOS and Linux/X11 builds are not provided. The planned Microsoft Store MSIX currently targets Windows 11 only.

## Start CursorPop when you sign in (optional)

CursorPop's portable EXE does not enable auto-start by itself. To opt in:

1. Download the official `cursorpop.exe`, verify its published checksum, and keep it in a permanent folder (for example, `%LOCALAPPDATA%\CursorPop`).
2. Press **Win + R**, type `shell:startup`, and press **Enter**.
3. In the Startup folder, right-click an empty area, choose **New > Shortcut**, and browse to your saved `cursorpop.exe`.
4. Finish creating the shortcut. CursorPop will launch in your system tray the next time you sign in.

To disable auto-start, open `shell:startup` again and delete **only the shortcut**, not the executable. Quit CursorPop from the tray if you want to stop it immediately. If you move the EXE, update the shortcut.

For a Microsoft Store installation, when available, enable or disable **CursorPop** in **Windows Settings > Apps > Startup** (or Task Manager's Startup apps tab). The Store package is planned, not published yet; use the portable instructions above today.

[Microsoft's Windows startup guide](https://support.microsoft.com/en-us/windows/experience/startup-boot/configure-startup-applications-in-windows).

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
| `src/config.rs` | Load / auto-generate `%APPDATA%\CursorPop\config.toml`, `config_version` v13 + backward-compatible v1–v12 migrations (`max_scale`, `hold_ms = 220`, `shrink_ms = 140`, `window_ms = 500`, `min_velocity = 550.0`, `min_step_px = 3.0`, `arrow_only_pop`, `hide_cursor_during_pop`, `drop_shadow`), clamping, commented template |
| `src/mag.rs` | Lazy `LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)` wrapper for `Magnification.dll` (`MagInitialize` / `MagShowSystemCursor` / `MagUninitialize`), `MagUIClass` conflict detection + 10 s fail-open cooldown, `MagCursorGuard` RAII restoration, lock-free `WM_DESTROY` / `WM_ENDSESSION` emergency restore/unload hooks |
| `src/raw_input.rs` | Hidden `HWND_MESSAGE` window + `RIDEV_INPUTSINK` registration, explicit relative-flag check, `RAWMOUSE` delta parsing into a bounded queue, error/delta debug logging |
| `src/shake.rs` | Pure, unit-tested in-place shake detector (ring buffer of 10 ms buckets, `500 ms` window, `6000`-count box cap / `0.0` disabled, strict direction alternation, `>= 12.0`-count opposing legs, `total_path >= 2.2 * net_disp` wiggle-only filter / `NotWiggle`, apex-pause compensation, diagonal-safe speed, distance-weighted `ShakeTrigger { velocity }`, timestamp-gated `arm_reinflate_after` & tightened `push_reinflate`) |
| `src/suppress.rs` | `SHQueryUserNotificationState` (D3D fullscreen + presentation mode), read-only Game Mode registry detection + fullscreen foreground check, foreground/running process matching against `ignore_apps`, fail-closed on query errors, short-TTL cached `Suppressor` report for `--debug` |
| `src/timeline.rs` | Pure, zero-alloc `PopTimeline` state machine (velocity-proportional linear target scaling `1.45x–3.5x` over `550–4200 counts/s`, `150 ms` cubic ease-out grow, `220 ms` strict wiggle-aware proportionally capped hold with smooth upward `RatchetGlide`, `140 ms` normalized critically damped `ζ = 1.0, ω = 4.5` shrink from actual reached scale with unconditional `Done` guarantee, bounded mid-shrink re-inflation) |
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
entire path fits inside a `max_box_px` × `max_box_px` bounding box, each
counted reversal leg covers at least `12.0` raw counts of opposing travel, and
the path satisfies the wiggle-only ratio `total_path >= 2.2 * net_disp`
(`net_disp / total_path <= 0.45`). Sweeps, fast one-direction flicks,
scrubbing back and forth across a timeline, slow circles, jitter, pure slow
drift, and single flicks all fail at least one of those gates. After a trigger
the buffer is cleared and a 350 ms detector cooldown applies, plus a 200 ms
guard after an animation settles. Animation settle, rejected triggers
(post-animation guard, `arrow_only_pop` filter, suppression, failed start) and
pause/resume call a full re-arm (`reset_all`) that clears both buffered motion
and the cooldown, so a new slow-then-hard wiggle shortly after a pop cannot be
silently swallowed as `Cooldown`.

Raw input is reported in device counts (mickeys), independent of the Windows
pointer-speed setting. The v13 defaults reject casual motion and fast one-way
flicks while catching intentional back-and-forth wrist wiggles (tested with
tight and wide quantized sinusoidal motions, apex turnaround pauses,
one-direction flicks, skewed swipes, and diagonals at 125 Hz, 250 Hz, 500 Hz,
and 1000 Hz polling):

| Key | v1 | v2–v5 | v6 | v7–v10 | v11–v12 | v13 default | Why |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `window_ms` | 350 | 750 | 750 | 900 | 900 | **500** | Keeps separate swipes from chaining into a false wiggle. |
| `min_velocity` | 900.0 | 600.0 | 450.0 | 450.0 | 550.0 | **550.0** | Catches intentional wrist wiggles while trimming casual-motion false triggers. |
| `min_step_px` | 6.0 | 3.0 | 2.0 | 2.0 | 3.0 | **3.0** | Filters low-count tremor while preserving crisp intentional reversals. |
| `min_reversals` | 4 | 4 | 3 | 3 | 3 | **3** | 4 alternating swings (L–R–L–R) pops on the first flick while rejecting overshoot corrections. |
| `max_box_px` | 120.0 | 1200.0 | 1200.0 | 6000.0 | 6000.0 | **6000.0** | Accommodates wide 1600–3200+ DPI shakes (`0.0` disables the box cap); drags/flicks remain blocked by reversal, leg, ratio, and velocity gates. |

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

Apple-like shake-to-locate timing (`config.toml` v13 defaults, customizable):

* **Velocity-Proportional Target Scale (`velocity_to_target_scale`):** Gentle
  shakes near `min_velocity` (`550 counts/s`) pop to a modest **`1.45x`**;
  faster shakes scale **linearly** (`t = (v - min_v) / (max_v - min_v)`) up
  to **`max_scale` (`3.5x`)** at `4200 counts/s` (midpoint `2375 counts/s` maps
  cleanly to `2.475x`, using the distance-weighted mean velocity in
  `ShakeTrigger { velocity }`). During `Grow` or `Hold`, a qualified
  wiggle-only burst (`>= 2` confirmed `>= 12.0`-count opposing-leg reversals,
  `total_path >= 2.2 * net_disp`, `>= 24` counts, `>= 1.25x` velocity) smoothly
  ratchets `target_scale` upward (never down, never above `max_scale`) via
  `RatchetGlide` without resetting `max_hold_total_ms`. The overlay DIB is
  pre-allocated at `max_scale` so upward ratchets cause zero GDI/heap
  reallocation. Fast one-way flicks and slow post-shake aiming never ratchet
  scale or extend `Hold`.
* **Grow (`grow_ms`, default `150 ms`):** snappy cubic ease-out pop (fast
  initial expansion with a soft cushion into the dynamic `target_scale`).
* **Velocity-Aware Hold (`hold_ms`, default `220 ms`):** stays at the current
  `target_scale` (gliding smoothly if ratcheted upward) and refreshes only while
  continued **back-and-forth wiggle** energy is detected (`>= 2` confirmed
  `>= 12.0`-count opposing-leg reversals, `total_path >= 2.2 * net_disp`,
  `>= 24` counts, `>= 1.25x` velocity inside a real window — one-way flicks,
  single post-shake aiming corrections, and linear pointer moves do not extend
  `Hold`). The hold ceiling scales proportionally with `hold_ms`:
  `(hold_ms * 2.0).min(1100.0).max(hold_ms)` (`440 ms` at default `220 ms`).
* **Shrink (`shrink_ms`, default `140 ms`):** normalized critically damped
  settle (`ζ = 1.0`, `ω = 4.5`, `(f(t) - f(1)) / (1 - f(1))` where
  `f(t) = (1 + ωt)e^(-ωt)`) starting from the **actual reached scale** (zero
  jump toward `max_scale` on partial-scale pops), spreading deceleration evenly
  across the full descent without front-loading or a lingering tail, reaching
  exact `1.0x` at `t = 1.0`, and unconditionally transitioning to `Done` once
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
  `TooWide { box, max }`, `NotWiggle { net_disp, total_path }`,
  `Cooldown { remaining_ms }`) and the 200 ms post-animation guard rejection;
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
config_version = 13
enabled = true
max_scale = 3.5
grow_ms = 150
hold_ms = 220
shrink_ms = 140
arrow_only_pop = true
hide_cursor_during_pop = true
drop_shadow = false
suppress_games = true
ignore_apps = ["Adobe Premiere Pro.exe", "VALORANT-Win64-Shipping.exe"]

[sensitivity]
window_ms = 500
min_velocity = 550.0
min_step_px = 3.0
min_reversals = 3
max_box_px = 6000.0
```

Edit, save, then pick **Reload Config** from the tray menu. A malformed
file is never overwritten: the app keeps running with its previous
(in-memory) settings. Out-of-range or non-finite values are clamped
(`max_scale`: `1.0–8.0`, `grow_ms`: `40–1000`, `hold_ms`: `0–5000`,
`shrink_ms`: `40–2000`; `max_box_px`: `0.0` disables the box cap, otherwise
`8.0–20000.0`).

### Migration (v1–v12 → v13)

| Source version | Untouched defaults upgraded in memory | Rewritten on disk? |
| --- | --- | --- |
| **v1** (missing / `1`) | sensitivity → v13 (`500 / 550.0 / 3.0 / 3 / 6000.0`), `hold_ms = 450` → `220`, missing `hide_cursor_during_pop` → `true` | Yes, once as `config_version = 13` |
| **v2–v3** | `hold_ms = 450` → `220`, untouched v2–v5 sensitivity → v13, missing `hide_cursor_during_pop` → `true` | No |
| **v4** | `hold_ms = 100` → `220`, untouched v2–v5 sensitivity → v13, missing `hide_cursor_during_pop` → `true` | No |
| **v5–v6** | `hold_ms = 600` → `220`, `shrink_ms = 280` → `140`, untouched v2–v5/v6 sensitivity → v13, missing `hide_cursor_during_pop` → `true` | No |
| **v7** | `hold_ms = 600` → `220`, `shrink_ms = 230/240` → `140`, untouched `900 / 450.0 / 2.0` → `500 / 550.0 / 3.0`, missing `hide_cursor_during_pop` → `true` | No |
| **v8** | `max_scale = 4.0` → `3.5`, `hold_ms = 550` → `220`, `shrink_ms = 240` → `140`, untouched `900 / 450.0 / 2.0` → `500 / 550.0 / 3.0`, missing `hide_cursor_during_pop` → `true` | No |
| **v9** | `hold_ms = 550` → `220`, `shrink_ms = 240` → `140`, untouched `900 / 450.0 / 2.0` → `500 / 550.0 / 3.0`, missing `hide_cursor_during_pop` → `true` | No |
| **v10** | `hold_ms = 550` → `220`, `shrink_ms = 240` → `140`, untouched `900 / 450.0 / 2.0` → `500 / 550.0 / 3.0` | No |
| **v11** | `hold_ms = 550` → `220`, `shrink_ms = 240` → `140`, untouched `window_ms = 900` → `500` | No |
| **v12** | `hold_ms = 550` → `220`, `shrink_ms = 180` → `140`, untouched `window_ms = 900` → `500` | No |
| **v13** | All explicit values kept verbatim (including `550`, `240`, `180`, `900`, `450.0`, `2.0`, `hide_cursor_during_pop = false`, `4.0`, `600`, `230`, `280`, `140/100/120`, or `max_box_px = 0.0`) | No |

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

* `cargo test` — **122 passed, 0 failed, 0 ignored** (0 warnings; covers
  config v13 `150 / 220 / 140 ms` + `window_ms = 500` defaults, v1–v12 → v13
  migrations without rewriting existing files, custom override & explicit v13
  preservation, `ω = 4.5` gradual critically damped shrink curve, linear
  `1.45x–3.5x` velocity scaling over `550–4200 counts/s`, strict wiggle-only
  `>= 12.0`-count opposing legs + `total_path >= 2.2 * net_disp` / `NotWiggle`
  rejection on triggers, `push_reinflate`, `Hold` refresh, and `RatchetGlide`,
  `Magnification.dll` lazy load + RAII + `MagUIClass` 10 s fail-open cooldown,
  mid-pop `CURSOR_SHOWING` self-abort protection, universal `arrow_only_pop`
  live `IDC_ARROW` substitution, suppression TTL cache, bicubic/shadow/hotspot
  invariance, raw input queue, tray menu/icon, and debug no-op).
* Release binary (`32b65b6`, unchanged — zero runtime code edited in the
  test/README sync commit): `target\release\cursorpop.exe` built in place with
  **0 errors, 0 warnings**, **613,888 bytes (599.5 KiB)**, SHA-256
  `ECD4D1A713631FF38251661B867E2BAB1768F6CC5BA039F082CB4B7F73D592DE`,
  `RT_GROUP_ICON id=1` present (`118 B`, 8 entries).
* Memory benchmark (`cargo test memory_footprint -- --nocapture`, debug
  harness with clamped bicubic + `drop_shadow = true` + live
  `Magnification.dll` `MagCursorGuard` hide/restore):
  * `before_idle` (pre-lazy-load): `PrivateUsage = 1,642,496–1,646,592 B`
    (`1.57 MiB`), `WorkingSetSize = 9,019,392–9,023,488 B`
  * `after_warmup` (DLL loaded + 1 cycle): `PrivateUsage = 1,998,848–2,023,424 B`
    (`lazy_load_delta = +356,352–376,832 B`)
  * `after_20`: `PrivateUsage = 1,998,848–2,023,424 B`
  * `after_unload`: `PrivateUsage = 1,757,184–1,781,760 B`
  * net post-warmup `PrivateUsage` growth: **0 B** (3/3 consecutive runs).
* `devkit.check()` and `devkit.audit()` results are recorded in the handoff
  for this change.

Not verified by automated tests (manual desktop verification recommended):

* Live Windows desktop feel of v13 `150 / 220 / 140 ms` + `ω = 4.5` return,
  strict wiggle-only filtering on physical mice, linear `1.45x–3.5x` scaling,
  zero-duplicate `MagShowSystemCursor` `DwmFlush()` handoff, Windows Magnifier
  coexistence, multi-monitor/DPI rebase while hidden, and **Reload Config**
  unload.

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
