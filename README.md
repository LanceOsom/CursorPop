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
| `src/main.rs` | Single-threaded message loop (bounded `PeekMessageW` drain while animating), `--debug` parsing, single-instance mutex, DPI awareness, `arrow_only_pop` filter, Test Pop / menu handling, fatal startup dialogs, teardown order |
| `src/config.rs` | Load / auto-generate `%APPDATA%\CursorPop\config.toml`, `config_version` v7 + backward-compatible v1–v6 migrations (`hold_ms`, `shrink_ms`, untouched legacy sensitivity defaults, `arrow_only_pop`, `drop_shadow`), clamping, commented template |
| `src/raw_input.rs` | Hidden `HWND_MESSAGE` window + `RIDEV_INPUTSINK` registration, explicit relative-flag check, `RAWMOUSE` delta parsing into a bounded queue, error/delta debug logging |
| `src/shake.rs` | Pure, unit-tested in-place shake detector (ring buffer of 10 ms buckets, 900 ms window, 6000-count box cap / `0.0` disabled, strict direction alternation, apex-pause compensation, diagonal-safe speed, reinflate & transient-filter helpers) |
| `src/suppress.rs` | `SHQueryUserNotificationState` (D3D fullscreen + presentation mode), read-only Game Mode registry detection + fullscreen foreground check, foreground/running process matching against `ignore_apps`, fail-closed on query errors, short-TTL cached `Suppressor` report for `--debug` |
| `src/timeline.rs` | Pure, zero-alloc `PopTimeline` state machine (`150 ms` cubic ease-out grow, `600 ms` oscillating-shake-aware capped hold, `230 ms` smooth cubic ease-in-out shrink with unconditional `Done` guarantee, smooth mid-shrink re-inflation) |
| `src/imaging.rs` | Pure, zero-alloc premultiplied BGRA clamped Catmull-Rom bicubic upscaling, area-average downscaling, opt-in alpha-derived drop shadow, and subpixel hotspot/DPI placement math |
| `src/overlay.rs` | Win32 cursor observation (`arrow_only_pop`), cursor-agnostic live `HCURSOR` capture (32bpp/24bpp/1bpp + native `.cur` frames), temporary layered window + DIB, `DwmFlush` frame pacing, mid-pop DPI/monitor rebase, shrink watchdog & consecutive render-error teardown |
| `src/tray.rs` | `Shell_NotifyIconW` tray icon (loads embedded `IDI_ICON1` resource via `LoadImageW`, falls back to `IDI_APPLICATION`) and right-click menu (Test Pop, Pause/Resume, Open config.toml, Reload Config, Quit) |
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

### Cursor filtering (`arrow_only_pop`)

`arrow_only_pop = true` (the default) pops **only while the active cursor is
the arrow**. The active cursor is classified by handle against
`LoadCursorW(NULL, IDC_ARROW)` / `IDC_HAND` / `IDC_IBEAM`; everything else
active is treated as non-arrow:

* `IDC_ARROW` → **Arrow** (allowed; custom Windows cursor schemes resolve
  `IDC_ARROW` to the scheme's arrow handle, so themed arrows still pop).
* `IDC_HAND` → **Hand** (skipped).
* `IDC_IBEAM` → **IBeam** (skipped).
* `IDC_WAIT`, `IDC_APPSTARTING`, resize (`IDC_SIZEWE` / `IDC_SIZENS` /
  `IDC_SIZEALL`), `IDC_CROSS`, `IDC_NO`, `IDC_UPARROW`, custom app cursors or
  any other visible non-arrow handle → **Other** (skipped).
* Hidden, null, or `CURSOR_SUPPRESSED` cursor / unreadable `GetCursorInfo` →
  **Unavailable** (skipped).

Cursor validity is checked in a single `GetCursorInfo` call both at trigger
time and atomically inside `Animator::start` right before overlay creation
(closing the TOCTOU window where a cursor changed to hand/I-beam between check
and capture). During an active pop, every frame re-validates the live cursor
kind, `hCursor`, monitor, effective DPI, and window under the cursor: a
transition to a non-arrow cursor aborts immediately and drops the overlay,
while an `hCursor` change, monitor crossing, or DPI hop forces a fresh
snapshot (mixed-DPI base/hotspot scaling via `GetDpiForSystem` /
`GetDpiForMonitor`) rather than reusing a prior snapshot. Every rejected
cursor under `--debug` emits a single-line, zero-allocation log entry with
its class, static reason (`hand`, `ibeam`, `wait`, `appstarting`, `resize`,
`crosshair`, `no`, `uparrow`, `help`, `custom_or_other`, `hidden_or_null`),
handle value, and flags. A skipped trigger does not start an animation, does
not arm the post-animation guard, and does not reset the animation clock; it
fully re-arms the detector (clears buffered motion and cooldown) so a
following valid burst is evaluated fresh. Set `arrow_only_pop = false` to
restore popping on every cursor kind.
**Test Pop** deliberately bypasses this filter (as it bypasses shake,
suppression, pause and the guard) so the overlay pipeline can always be
exercised on demand.

### Animation

Apple-like shake-to-locate timing (`config.toml` v7 defaults, customizable):

* **Grow (`grow_ms`, default `150 ms`):** snappy cubic ease-out pop (fast
  initial expansion with a soft cushion into `max_scale`).
* **Velocity-Aware Hold (`hold_ms`, default `600 ms`):** stays at peak size
  and refreshes only while continued **oscillating** shake energy is detected
  (normal linear pointer aiming does not extend `Hold`, and a hard ceiling caps
  continuous hold extensions so it always settles).
* **Shrink (`shrink_ms`, default `230 ms`):** smooth cubic ease-in-out
  (smoothstep `3t^2 - 2t^3`) that eases gently out of `Hold`, glides
  symmetrically through the middle (`50%` at `t = 0.5`), reaches exact `1.0x`
  at `t = 1.0` with zero sticky tail, and unconditionally transitions to `Done`
  once `elapsed >= shrink_ms`, backed by a monotonic wall-clock shrink watchdog
  and consecutive render-error teardown so the overlay can never stick on
  screen.
* **Smooth Mid-Shrink Re-Inflation:** deliberate fast alternating follow-up
  shakes during `Shrink` (2-reversal / 3-swing burst via `push_reinflate`,
  rejecting stopping-hand micro-jitter) transition straight back into `Grow`
  from the **current instantaneous scale** with proportional remaining duration.

Frames are driven by high-resolution `Instant` (`QueryPerformanceCounter`)
elapsed time, never `WM_TIMER`. While a pop is active the loop polls input
without blocking, renders one frame directly into the DIB, samples the
freshest `GetCursorPos()` immediately before `UpdateLayeredWindow`, then
waits for the next compositor refresh with `DwmFlush` when DWM composition is
available (falling back cleanly to an `Instant` deadline ~16.7 ms if
unavailable/failing). At idle the process blocks in `GetMessageW` with no
timer, no overlay, and no DIB. If the cursor crosses to another monitor,
changes effective DPI, or switches `HCURSOR` mid-pop, it re-snapshots and
rebuilds at the new physical size (or aborts immediately on non-arrow
cursors when `arrow_only_pop = true`).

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
* shake: each trigger with the delta and event age, `arrow_only_pop`
  skip lines with the active cursor kind, plus throttled non-trigger reasons
  (`NotEnoughSwings { fast_swings, needed, box }`, `TooWide { box, max }`,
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
  (`ShellExecuteW` result), Reload Config success/failure, Quit.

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
config_version = 7
enabled = true
max_scale = 3.5
grow_ms = 150
hold_ms = 600
shrink_ms = 230
arrow_only_pop = true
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
(`grow_ms`: `40–1000`, `hold_ms`: `0–5000`, `shrink_ms`: `40–2000`;
`max_box_px`: `0.0` disables the box cap, otherwise `8.0–20000.0`).

### Migration (v1 / v2 / v3 / v4 / v5 / v6 → v7)

* **v1** files have no `config_version` key (or `config_version = 1`). On
  load, untouched v1 sensitivity defaults upgrade to v7 defaults and a
  legacy default `hold_ms = 450` upgrades to `600` (custom values kept). A
  migrated default v1 file is rewritten once as `config_version = 7`.
* **v2 / v3 / v4 / v5 / v6** files are **never rewritten on load**. Missing
  `grow_ms`/`shrink_ms`/`drop_shadow` default to `150`/`230`/`false` in
  memory; untouched legacy `hold_ms` defaults (`450` in v1–v3, `100` in v4)
  upgrade to `600` and untouched legacy `shrink_ms = 280` (v5–v6) upgrades to
  `230`; an exact untouched v2–v5 (`750 / 600.0 / 3.0 / 4 / 1200.0`) or v6
  (`750 / 450.0 / 2.0 / 3 / 1200.0`) `[sensitivity]` block upgrades in memory
  to v7 (`900 / 450.0 / 2.0 / 3 / 6000.0`), while any custom user override is
  preserved verbatim.
* **v7** files keep every explicit value verbatim (including `shrink_ms = 280`,
  `max_box_px = 1200.0`, or `max_box_px = 0.0` if deliberately chosen).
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

* `cargo test` — **96 passed, 0 failed, 0 ignored** (v7 config defaults,
  single-pass v1→v7 migration, backward-compatible v2–v6 in-memory migration
  of untouched default sensitivity, legacy `hold_ms`, and legacy `shrink_ms`
  without rewriting files, custom override preservation, `max_box_px = 0.0`
  disabled box cap, `grow_ms`/`hold_ms`/`shrink_ms` clamping, opt-in
  `drop_shadow` round-trip, UTF-8 BOM + 64 KiB cap + corrupt binary/NUL
  handling; snappy tight wrist wiggles AND wide 2,500–4,000-count high-DPI
  shakes across 3 reversals, apex turnaround pauses and diagonals, single-drag
  / slow-circle / vertical-sweep rejection, transient `arrow_only_pop`
  soft-reset preservation, slow warm-up → fast burst, post-settle re-arm,
  non-finite/out-of-order timestamp overflow safety, stopping-hand micro-jitter
  rejection on `push_reinflate`; suppression state mapping, 500 ms TTL +
  `foreground_hwnd` cache invalidation, Unicode case-folding, background
  `ignore_apps` non-suppression, UIPI fail-closed fallback,
  negative/multi-monitor/maximized-captioned checks; Apple-like `150 / 600 /
  230 ms` `PopTimeline` curves, symmetric cubic ease-in-out shrink (`50%` at
  `t = 0.5`, exact `1.0x` at `t = 1.0`, zero sticky tail), oscillating-shake-
  only capped hold refresh, linear aiming non-extension, unconditional `Shrink
  -> Done` across `40..=2000 ms`, raw-delta/jitter non-stall during `Shrink`,
  repeated `reinflate()` → stop termination; clamped premultiplied Catmull-Rom
  bicubic resampling + zero-bleed + buffer reuse, area-average downscale;
  opt-in alpha-derived `drop_shadow` passthrough vs. padded composite;
  subpixel hotspot invariance across scales/DPIs/negative coords/shadows;
  cursor-agnostic color, 24bpp AND-mask, 1bpp monochrome AND+XOR, `.cur`
  multi-frame selector, and empty/null `None` capture; strict `arrow_only_pop`
  rejection and mid-pop transition abort/rebase; raw-input flag/header/queue/
  re-entrancy; tray menu & embedded icon resource sync; debug-disabled no-op).
* `cargo build --release` — succeeds in place with **0 errors, 0 warnings**;
  `target\release\cursorpop.exe` is **597,504 bytes (583.5 KiB / 0.57 MB)**,
  SHA-256
  `1762B45E421343F1E09D42C93770AB5397BEF8CD0BBFA629A295B64F4372954C`,
  `RT_GROUP_ICON id=1` present (`118 B`, 8 entries).
* Memory benchmark (`cargo test memory_footprint -- --nocapture`, debug
  harness with clamped bicubic + `drop_shadow = true`):
  * before: `PrivateUsage = 1,638,400 B (1.56 MiB)`, `WorkingSetSize = 8,732,672 B (8.33 MiB)`
  * after 1 warmup cycle: `PrivateUsage = 1,724,416 B (1.64 MiB)`, `WorkingSetSize = 9,678,848 B (9.23 MiB)`
  * after 20 cycles: `PrivateUsage = 1,724,416 B (1.64 MiB)`, `WorkingSetSize = 9,678,848 B (9.23 MiB)`
  * net post-warmup `PrivateUsage` growth: **0 B**.
* `devkit.check()` and `devkit.audit()` results are recorded in the handoff
  for this change.
* This pass did not launch `cursorpop.exe`.

Not verified (rebuilt exe was deliberately not launched):

* Live visual feel of wide high-DPI shakes (`window_ms = 900`, `max_box_px =
  6000.0`), the `230 ms` cubic ease-in-out shrink curve (zero abrupt drop or
  sticky tail), multi-monitor/DPI rebase, and real-world game/app suppression.

## Accepted Windows Compositor / Overlay Limits

* **Exclusive fullscreen games (DWM bypass):** When an application takes
  exclusive Direct3D/Vulkan presentation ownership, DWM layered popup windows
  cannot composite above it. Suppression already blocks pops during
  `QUNS_RUNNING_D3D_FULL_SCREEN` / `QUNS_PRESENTATION_MODE` and configured
  `ignore_apps`.
* **App-owned custom arrow cursors:** With `arrow_only_pop = true`, only the
  active system `IDC_ARROW` handle (including custom Windows cursor schemes)
  is permitted. Applications that draw their own custom arrow via a private
  `HCURSOR` are classified as `Other` (`custom_or_other`) and skipped; set
  `arrow_only_pop = false` if you want those to pop.

## Known Edge Cases / Notes

* **Real cursor stays visible.** The 1x system cursor is drawn on top of the
  enlarged copy at the hotspot (safe by design: nothing is hidden, so a crash
  can never leave the cursor invisible).
* **Cursor bitmap path is 100% cursor-agnostic.** 32bpp alpha, 24bpp/indexed/
  zero-alpha AND-mask, and 1bpp monochrome AND+XOR cursors are captured
  natively, with multi-frame `.cur` selection and clamped Catmull-Rom bicubic
  upscaling (or area-average downscaling). If a cursor is hidden
  (`CURSOR_SHOWING` clear), unreadable, or fully transparent, the pop is
  skipped cleanly with no hardcoded fallback shape.
* **Arrow filter is standard-handle based.** `IDC_ARROW` (including the
  active scheme's arrow) is the only allowed kind; an app that sets a
  custom-drawn arrow that is not the system `IDC_ARROW` handle is classified
  as `Other` and skipped while `arrow_only_pop = true`. Set
  `arrow_only_pop = false` if that matters for a specific app.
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
