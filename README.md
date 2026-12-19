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
  shake triggers, animated, then destroyed/freed the moment the cursor
  settles back to 1.0x.
* **No global mouse hook.** Motion comes from a background Raw Input sink
  (`RegisterRawInputDevices` + `RIDEV_INPUTSINK` on an `HWND_MESSAGE`
  window), so `WH_MOUSE_LL` is not used and other apps see no added latency.
* **Test isolation.** Unit tests use per-test temp directories, never touch
  `%APPDATA%`, and never create a tray window or message loop.

## Architecture

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | Single-threaded message loop, glue, single-instance mutex, DPI awareness, teardown order |
| `src/config.rs` | Load / auto-generate `%APPDATA%\CursorPop\config.toml`, defaults, clamping, commenting template |
| `src/raw_input.rs` | Hidden `HWND_MESSAGE` window + `RIDEV_INPUTSINK` registration, `RAWMOUSE` delta parsing into a bounded queue |
| `src/shake.rs` | Pure, unit-tested in-place shake detector (ring buffer of 10 ms buckets, ~350 ms window) |
| `src/suppress.rs` | `SHQueryUserNotificationState` + foreground process check against `ignore_apps` |
| `src/overlay.rs` | Cursor snapshot → premultiplied BGRA, vector-arrow fallback, resampling, temporary layered window, 60 fps animation |
| `src/tray.rs` | `Shell_NotifyIconW` tray icon and right-click menu (Pause/Resume, Open config.toml, Reload Config, Quit) |

### Shake detection

Raw input arrives at up to 1000+ Hz where one event can be ~1 px, so deltas
are first merged into 10 ms buckets (polling-rate agnostic). The bucket ring
covers `window_ms` and is cut into runs of consecutive same-direction X
motion. A pop triggers only when the **trailing run** has at least
`min_reversals + 1` alternating segments, each fast enough on average
(`min_velocity`), with each step at least `min_step_px`, and the whole path
fits inside a `max_box_px` × `max_box_px` bounding box. Sweeps, scrubbing
back and forth across a timeline, slow circles, jitter and single flicks
all fail at least one of those gates. After a trigger the buffer is cleared
and a 350 ms detector cooldown plus a 200 ms post-animation guard apply.

### Animation

`ease-out` grow (130 ms) → hold (`hold_ms`) → `ease-in-out` cubic shrink
(200 ms) back to 1.0x. Shrink starts slow (ease-in) and lands softly
instead of snapping in the final frame. Frames are driven by a `WM_TIMER`
(~16 ms) that only exists while the overlay exists.

### Cursor image

1. If the active cursor is the standard arrow, a crisp vector arrow is drawn
   at the real cursor's pixel size (respecting DPI / accessibility cursor size).
2. Any other cursor: `GetCursorInfo` + `GetIconInfo`, `GetDIBits` to 32bpp
   BGRA, alpha channel if present, otherwise the 1bpp AND mask, then
   premultiplied and bilinearly upscaled.
3. If extraction fails or the format is unsupported (monochrome cursor,
   unreadable mask, bit depth other than 24/32), a 3x3-supersampled white
   arrow with a dark outline is rendered instead — never a black box.

## Configuration

`%APPDATA%\CursorPop\config.toml` is generated on first run:

```toml
enabled = true
max_scale = 3.5
hold_ms = 450
ignore_apps = ["Adobe Premiere Pro.exe", "VALORANT-Win64-Shipping.exe"]

[sensitivity]
window_ms = 350
min_velocity = 900.0
min_step_px = 6.0
min_reversals = 4
max_box_px = 120.0
```

Edit, save, then pick **Reload Config** from the tray menu. A malformed
file is never overwritten: the app keeps running with its previous
(in-memory) settings. Out-of-range or non-finite values are clamped.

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

* `cargo test` — 40 passed, 0 failed (config generation/parsing/sanitizing
  in temp dirs, shake detector trigger/non-trigger cases, suppression state
  mapping and leaf-name parsing, overlay math/timeline/vector-arrow checks,
  raw-input queue and tray string helpers).
* `cargo build --release` — succeeds; `cursorpop.exe` is **482,816 bytes
  (471.5 KB)**.
* Offscreen render of the vector fallback arrow (32 px and 112 px) inspected
  visually: white fill, dark outline, anti-aliased edges, transparent corners.

Not verified (the exe was deliberately not launched):

* Live shake → pop on real hardware, tray menu interaction, icon appearance
  in the notification area, suppression inside Premiere Pro / VALORANT /
  exclusive fullscreen.
* Idle RAM (~1–2 MB expected: tiny image, raw-input + tray windows only)
  and 0.0% idle CPU; both need Task Manager confirmation on a real run.

## Known Edge Cases / TODOs in `overlay.rs`

* **Real cursor stays visible.** The 1x system cursor is drawn on top of the
  enlarged copy at the hotspot (safe by design: nothing is hidden, so a crash
  can never leave the cursor invisible). An optional guarded
  `ShowCursor(FALSE)` during animation could remove the slight double image
  at the tip, but it trades away crash safety.
* **Cursor bitmap path is untested at runtime.** Non-arrow cursors (I-beam,
  hand, resize arrows, custom app cursors) go through GDI extraction that
  only compiled — it needs a manual run with an I-beam and a custom cursor.
  Alpha cursors and AND-mask cursors are both implemented; monochrome cursors
  fall back to the vector arrow.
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
