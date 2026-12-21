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
| `src/main.rs` | Single-threaded message loop, `--debug` parsing, single-instance mutex, DPI awareness, `arrow_only_pop` filter, Test Pop / menu handling, fatal startup dialogs, teardown order |
| `src/config.rs` | Load / auto-generate `%APPDATA%\CursorPop\config.toml`, `config_version` v4 + v1→v2 threshold migration + legacy `hold_ms` default migration + `arrow_only_pop` default, clamping, commented template |
| `src/raw_input.rs` | Hidden `HWND_MESSAGE` window + `RIDEV_INPUTSINK` registration, explicit relative-flag check, `RAWMOUSE` delta parsing into a bounded queue, error/delta debug logging |
| `src/shake.rs` | Pure, unit-tested in-place shake detector (ring buffer of 10 ms buckets, 750 ms window, strict direction alternation, rejection reasons for diagnostics) |
| `src/suppress.rs` | `SHQueryUserNotificationState` (D3D fullscreen + presentation mode), read-only Game Mode registry detection + fullscreen foreground check, foreground/running process matching against `ignore_apps`, fail-closed on query errors, short-TTL cached `Suppressor` report for `--debug` |
| `src/overlay.rs` | Cursor snapshot → premultiplied BGRA, `arrow_only_pop` cursor classification, vector-arrow fallback + one-entry render cache, resampling, temporary layered window, critically damped spring animation with `Instant` timing / `DwmFlush` pacing, mid-animation DPI/monitor rebase, logged `UpdateLayeredWindow` errors |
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

Critically damped spring grow (`150 ms`) → hold (`hold_ms`, default `100 ms`)
→ critically damped spring settle (`110 ms`) back to 1.0x — `360 ms` total
with defaults. The normalized spring response (ζ = 1.0, ω = 7) starts with
zero velocity, rises monotonically, and lands at exactly its target with no
overshoot and a negligible tail (the last 1% of each phase moves < 0.001) —
so the grow → hold, hold → settle and settle → 1.0x hand-offs never snap or
linger. Stopping a shake shrinks the cursor back to normal promptly instead
of hanging at peak size.

Frames are driven by high-resolution `Instant` (`QueryPerformanceCounter`)
elapsed time, never `WM_TIMER`. While a pop is active the loop polls input
without blocking, renders one frame, then waits for the next compositor
refresh with `DwmFlush` when DWM composition is available. If
`DwmIsCompositionEnabled` / `DwmFlush` is unavailable or fails, the pacer
falls back cleanly to an `Instant` deadline (~16.7 ms) with short sleeps.
At idle the process blocks in `GetMessageW` with no timer, no overlay and no
DIB. If the cursor crosses to another monitor or the monitor's effective DPI
changes mid-pop, the cursor is re-snapshotted and the source/overlay is
rebuilt at the new physical size while the animation clock continues
smoothly from where it was. The vector-arrow fallback is rendered once at
peak size with 3x3 supersampling and cached (one plain-memory buffer keyed by
size) across pops, so `max_scale` does not re-render it on each pop.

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
* shake: each trigger with the delta and event age, `arrow_only_pop`
  skip lines with the active cursor kind, plus throttled non-trigger reasons
  (`NotEnoughSwings { fast_swings, needed, box }`, `TooWide { box, max }`,
  `Cooldown { remaining_ms }`) and the 200 ms post-animation guard rejection;
* suppression: sampled state/foreground/verdict on startup, once per second
  while the mouse moves (logged on change or heartbeat), and re-checked at
  every trigger;
* overlay: cursor capture path (bitmap dimensions + hotspot + transparency
  source, empty snapshot, or vector-arrow fallback), `Animator::start` and
  `Overlay::new` failures, vector-arrow cache hit/miss, `GetCursorPos` /
  `GetDC` failures, `UpdateLayeredWindow` success and failures with
  `GetLastError`, the first `ShowWindow(SW_SHOWNOACTIVATE)` call, per-frame
  failures, frame pacing choice (`DwmFlush` vs `Instant` fallback), DPI /
  monitor rebase events and animation settle;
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
config_version = 4
enabled = true
max_scale = 3.5
hold_ms = 100
arrow_only_pop = true
suppress_games = true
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

### Migration (v1 / v2 / v3 → v4)

* **v1** files have no `config_version` key (or `config_version = 1`). On
  load, each sensitivity field still equal to the exact v1 default is
  upgraded to the v2 default; fields the user customized are kept as-is.
  Missing `arrow_only_pop` resolves to `true`. A legacy default `hold_ms =
  450` is upgraded to `100` in memory; a custom `hold_ms` is kept. A migrated
  default v1 file is rewritten once as `config_version = 4`; a v1 file with
  custom sensitivity values is left untouched on disk while still getting
  the in-memory upgrades.
* **v2** files are never migrated or rewritten, even if they explicitly set
  old v1 thresholds or omit `arrow_only_pop` (which defaults to `true` in
  memory). Custom values — including an explicit `arrow_only_pop = false`
  already present in a v2 file — are preserved verbatim. A legacy default
  `hold_ms = 450` is upgraded to `100` in memory only; any other `hold_ms`
  is kept.
* **v3** files keep `arrow_only_pop` exactly as written across reloads and
  are not rewritten on load; a legacy default `hold_ms = 450` is likewise
  upgraded to `100` in memory while custom values are preserved.
* **v4** files keep every explicit value verbatim, including `hold_ms = 450`
  if the user deliberately chooses it. `render_toml` round-trips v4,
  `arrow_only_pop` and `hold_ms` with the rest of the config.

The live config created by v1 is therefore upgraded automatically on next
launch, or immediately when **Reload Config** is used. Existing v2/v3 live
configs are read in place without being rewritten and gain the new in-memory
defaults (including the 100 ms hold) until the user edits them. Custom
`hold_ms` values in existing configs are never clobbered.

## Build & Test

```powershell
cargo test
cargo build --release
# target\release\cursorpop.exe
```

Release profile: `opt-level = "z"`, LTO, `panic = "abort"`, `strip = true`,
`codegen-units = 1`.

## Verification Status

* `cargo test` — **99 passed, 0 failed, 0 ignored** (config defaults +
  generation/parsing/sanitizing + single-pass v1→v2→v3→v4 migration +
  `suppress_games` toggle + UTF-8 BOM + 64 KiB cap + corrupt binary/NUL
  handling + legacy `hold_ms = 450` → `100` migration without rewriting old
  files + custom `hold_ms` preservation in temp dirs; realistic 800/1600 DPI
  wiggles at 125/500/1000 Hz, slow warm-up → fast burst, post-settle re-arm,
  non-finite/out-of-order timestamp overflow safety; suppression state
  mapping incl. `QUNS_BUSY` allowed, 500 ms TTL + `foreground_hwnd` cache
  invalidation, `suppress_games` toggling, Unicode case-folding + zero-alloc
  UTF-16 matching, background `ignore_apps` non-suppression on known
  non-ignored foreground, UIPI/unknown-foreground fail-closed fallback,
  negative/multi-monitor/degenerate/maximized-captioned fullscreen checks;
  locked 150 ms grow / 100 ms hold / 110 ms critically damped settle (360 ms
  total, ζ = 1.0, ω = 7) with no-snap boundaries and zero-initial-velocity;
  strict `arrow_only_pop` rejection of `IDC_HAND`, `IDC_IBEAM`, `IDC_WAIT`,
  `IDC_APPSTARTING`, resize, `IDC_CROSS`, `IDC_NO`, `IDC_HELP`, custom
  cursors, null/hidden/`CURSOR_SUPPRESSED`; mid-pop transition abort/rebase
  without stale `hCursor` reuse; mixed-DPI scaling and negative-coordinate
  origins; 1bpp `BitmapInfo1bpp` palette-safe AND-mask extraction;
  in-memory GDI alpha/24bpp/zero-alpha/standard `IDC_ARROW` snapshots;
  empty/unreadable fallbacks; vector-arrow cache reuse; raw-input flag,
  header, bounded queue, and re-entrant `drain_into` push safety; tray menu
  mapping, embedded icon validation, `.rc`/`resource.h`/Rust id sync;
  debug-disabled no-op).
* `cargo build --release` — succeeds with **zero warnings**; `cursorpop.exe`
  is **584,704 bytes (571.0 KiB / 0.56 MB)**, SHA-256
  `50127A911A9188B62EA737B09A947316938A4DC4074E9D981DE996485EB42C6A`,
  `SizeOfImage = 618,496 bytes (604.0 KiB)` (`.text` 420,800 B, `.rdata`
  70,312 B, `.data` 2,848 B, `.bss` 608 B, `.rsrc` 49,480 B).
* Memory benchmark (`cargo test memory_footprint -- --nocapture`,
  `K32GetProcessMemoryInfo` in the debug test-harness process):
  * before: `PrivateUsage = 1,634,304 B (1.56 MiB)`, `WorkingSetSize = 8,695,808 B (8.29 MiB)`
  * after 1 warmup cycle: `PrivateUsage = 1,679,360 B (1.60 MiB)`, `WorkingSetSize = 9,543,680 B (9.10 MiB)`
  * after 20 overlay+DIB+render+destroy cycles: `PrivateUsage = 1,691,648 B (1.61 MiB)`, `WorkingSetSize = 9,572,352 B (9.13 MiB)`
  * net post-warmup `PrivateUsage` growth: **12,288 B (12 KiB)**.
  * Note: a strict sub-1 MB `PrivateUsage` target is *aspirational /
    unachievable on Win32* due to mandatory OS/loader heap and DLL pages
    (`ntdll`/`kernel32`/`user32`/`gdi32`/`shell32`/`dwmapi`). Startup and
    post-settle `SetProcessWorkingSetSize(-1, -1)` trim idle resident pages.
* `devkit.check()` and `devkit.audit()` results are recorded in the handoff
  for this change.
* This pass did not launch the rebuilt exe (no `cursorpop` process was
  started and no live debug log was written); live shake/pop, suppression,
  multi-DPI, and tray icon checks still need manual confirmation.

Not verified (the exe was deliberately not launched):

* Live shake → pop on real hardware with the 150 ms / 100 ms / 110 ms
  timeline and `DwmFlush` pacing, mid-animation multi-monitor or DPI-change
  rebase, live `arrow_only_pop` rejecting real `IDC_HAND`/`IDC_IBEAM` cursors,
  **Test Pop** visibility on screen, tray menu interaction, notification-area
  icon appearance, suppression inside Premiere Pro / VALORANT / exclusive
  fullscreen, and live `cursorpop.exe` Task Manager idle vs. post-pop RAM.
* Actual contents of `%TEMP%\cursorpop-debug.log` from a real `--debug` run
  of this build.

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

## Known Edge Cases / TODOs in `overlay.rs`

* **Real cursor stays visible.** The 1x system cursor is drawn on top of the
  enlarged copy at the hotspot (safe by design: nothing is hidden, so a crash
  can never leave the cursor invisible). An optional guarded
  `ShowCursor(FALSE)` during animation could remove the slight double image
  at the tip, but it trades away crash safety.
* **Cursor bitmap path needs live visual confirmation.** Extraction is
  covered by unit tests using in-memory GDI custom alpha cursors and handmade
  24bpp/zero-alpha DIBs with AND masks (plus a snapshot of the active
  `IDC_ARROW` handle), but enlarged custom-theme arrow cursors have not been
  visually confirmed on screen with the spring/pacing changes. Alpha cursors
  and AND-mask cursors are both implemented; monochrome cursors fall back to
  the vector arrow.
* **Arrow filter is standard-handle based.** `IDC_ARROW` (including the
  active scheme's arrow) is the only allowed kind; an app that sets a
  custom-drawn arrow that is not the system `IDC_ARROW` handle is classified
  as `Other` and skipped while `arrow_only_pop = true`. Set
  `arrow_only_pop = false` if that matters for a specific app.
* **Bitmap upscaling is bilinear.** Custom cursors at 3.5x will look slightly
  soft; a 2D vector redraw is not possible for arbitrary bitmaps. Lanczos or
  a sharpening pass would be the next step.
* **Vector arrow cache is one plain-memory buffer.** It holds only the most
  recent `(max_w, max_h)` supersampled render (no GDI handles, window or
  timer) and is populated only after a vector-arrow fallback actually runs;
  extreme `max_scale = 8` on a large DPI cursor can still make that first
  fallback render take a few tens of ms, after which it is reused.
* **`DwmFlush` pacing depends on compositor state.** With DWM composition
  disabled, on some remote-desktop sessions, or if `DwmFlush` returns an
  error, the animator logs the fallback and paces with `Instant` deadlines
  (~16.7 ms). `DwmFlush` blocks the single-threaded loop for at most roughly
  one refresh interval per frame; queued input/menu messages are drained on
  the next pass.
* **Mid-animation rebase re-snapshots the active cursor.** Crossing
  monitors or a DPI change rebuilds the source/overlay at the new physical
  size while keeping the animation clock; if the new overlay cannot be
  created, the previous overlay/source is kept and the failure is logged.
* **Cursor is hidden** (`CURSOR_SHOWING` clear) at trigger time → the vector
  arrow is shown instead of a snapshot (and a shake trigger is skipped when
  `arrow_only_pop = true` because the kind is `Unavailable`).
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
