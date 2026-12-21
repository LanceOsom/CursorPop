//! Configuration: load / auto-generate `%APPDATA%\CursorPop\config.toml`.
//!
//! All parsing and file IO here is pure with respect to the OS — nothing in
//! this module touches the registry or global system state, and every
//! function takes an explicit path so tests can run in isolated temp dirs.

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub const APP_DIR_NAME: &str = "CursorPop";
pub const CONFIG_FILE_NAME: &str = "config.toml";
/// Hard upper bound on `config.toml` size to prevent memory spikes from corrupt files.
pub const MAX_CONFIG_BYTES: u64 = 64 * 1024;

/// Schema version written to (and expected in) `config.toml`.
///
/// * v1 (no `config_version` key): shipped thresholds that were too strict
///   for real hands (350 ms window, 900 px/s, 6 px step, 120 px box).
/// * v2: thresholds sized for realistic 800-1600 DPI wiggles.
/// * v3: adds `arrow_only_pop` (default `true`); the v1 sensitivity upgrade
///   stays scoped to v1 files and is never applied to v2+ files.
/// * v4: faster post-shake settle (`hold_ms` default 450 -> 100).
/// * v5: Apple-like feel (`grow_ms = 150`, `hold_ms = 600` velocity-aware,
///   `shrink_ms = 280`, plus opt-in `drop_shadow = false`). Legacy v1-v3
///   default `450` and v4 default `100` migrate to `600` in memory without
///   rewriting v2-v4 files; custom values (and any explicit v5+ value) are
///   preserved verbatim.
/// * v6: snappier macOS-style wrist-wiggle defaults (`min_reversals = 3`,
///   `min_velocity = 450.0`, `min_step_px = 2.0`).
/// * v7: wider big-shake limits (`window_ms = 900`, `max_box_px = 6000.0`,
///   with `0.0` disabling the bounding-box cap) and `shrink_ms = 230`.
/// * v8: locks `150 / 550 / 240 ms` timings and `max_scale = 4.0` alongside the
///   normalized critically damped `omega = 7.0` shrink curve.
/// * v9: sets default `max_scale = 3.5` (preserving `150 / 550 / 240 ms` and
///   v7 big-shake sensitivity). Untouched v8 `max_scale = 4.0` upgrades in
///   memory to `3.5` without rewriting files; custom overrides and explicit
///   v9 choices are preserved verbatim.
/// * v10: adds `hide_cursor_during_pop` (default `true`) using Windows'
///   DWM-level `Magnification.dll` (`MagShowSystemCursor`) to eliminate the
///   duplicate 1x system cursor underneath the enlarged overlay. Missing keys
///   in v1–v9 configs default to `true` in memory without rewriting v2–v9
///   files on disk; explicit user overrides are preserved verbatim.
/// * v11: slight sensitivity reduction (`min_velocity = 550.0`,
///   `min_step_px = 3.0`; `window_ms = 900`, `min_reversals = 3`,
///   `max_box_px = 6000.0` unchanged). Untouched v7–v10 defaults (`450.0` /
///   `2.0`) upgrade in memory to `550.0` / `3.0` without rewriting files;
///   explicit custom overrides and v11 choices are preserved verbatim.
/// * v12: faster, more gradual shrink (`shrink_ms = 180` with `ω = 4.5`
///   critically damped settle). Untouched v7–v11 `shrink_ms = 240` upgrades in
///   memory to `180` without rewriting files; custom overrides and explicit
///   v12 choices are preserved verbatim.
/// * v13: faster return (`hold_ms = 220`, `shrink_ms = 140`) and tighter
///   `window_ms = 500` for strict back-and-forth wiggles. Untouched legacy
///   defaults (`hold_ms = 550`, `shrink_ms = 240/180`, `window_ms = 900`)
///   upgrade in memory without rewriting files; custom overrides preserved.
pub const CONFIG_VERSION: u32 = 13;

pub const DEFAULT_MAX_SCALE: f32 = 3.5;
pub const DEFAULT_GROW_MS: u32 = 150;
pub const DEFAULT_HOLD_MS: u32 = 220;
pub const DEFAULT_SHRINK_MS: u32 = 140;
pub const DEFAULT_ARROW_ONLY_POP: bool = true;
pub const DEFAULT_HIDE_CURSOR_DURING_POP: bool = true;
pub const DEFAULT_DROP_SHADOW: bool = false;
pub const DEFAULT_SUPPRESS_GAMES: bool = true;

/// Legacy defaults written by older versions. Kept only so untouched defaults
/// upgrade in memory without clobbering customized user values.
const LEGACY_V8_MAX_SCALE: f32 = 4.0;
const LEGACY_V1_V3_HOLD_MS: u32 = 450;
const LEGACY_V4_HOLD_MS: u32 = 100;
const LEGACY_V5_V7_HOLD_MS: u32 = 600;
const LEGACY_V8_V12_HOLD_MS: u32 = 550;
const LEGACY_V5_V6_SHRINK_MS: u32 = 280;
const LEGACY_V7_SHRINK_MS: u32 = 230;
const LEGACY_V7_V11_SHRINK_MS: u32 = 240;
const LEGACY_V12_SHRINK_MS: u32 = 180;

/// v1 sensitivity defaults, kept only so old config files can be migrated.
const V1_WINDOW_MS: u32 = 350;
const V1_MIN_VELOCITY: f32 = 900.0;
const V1_MIN_STEP_PX: f32 = 6.0;
const V1_MIN_REVERSALS: u32 = 4;
const V1_MAX_BOX_PX: f32 = 120.0;

/// Legacy v2-v5 sensitivity defaults.
const V2_V5_WINDOW_MS: u32 = 750;
const V2_V5_MIN_VELOCITY: f32 = 600.0;
const V2_V5_MIN_STEP_PX: f32 = 3.0;
const V2_V5_MIN_REVERSALS: u32 = 4;
const V2_V5_MAX_BOX_PX: f32 = 1200.0;

/// Legacy v6 sensitivity defaults.
const V6_WINDOW_MS: u32 = 750;
const V6_MIN_VELOCITY: f32 = 450.0;
const V6_MIN_STEP_PX: f32 = 2.0;
const V6_MIN_REVERSALS: u32 = 3;
const V6_MAX_BOX_PX: f32 = 1200.0;

/// Legacy v7-v10 sensitivity defaults trimmed in v11.
const V7_V10_MIN_VELOCITY: f32 = 450.0;
const V7_V10_MIN_STEP_PX: f32 = 2.0;

/// Legacy v7-v12 window default tightened in v13.
const V7_V12_WINDOW_MS: u32 = 900;

fn missing_version() -> Option<u32> {
    None
}

/// User-tunable settings. Unknown keys are ignored so forward-compatible
/// configs do not break older builds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// File schema version. Absent in v1 files, which triggers the one-time
    /// sensitivity-default migration in [`parse`].
    #[serde(default = "missing_version")]
    pub config_version: Option<u32>,
    /// Master switch. Toggled in memory by the tray "Pause / Resume" item.
    pub enabled: bool,
    /// Cursor size multiplier at the peak of the animation (1.0 = unchanged).
    pub max_scale: f32,
    /// Grow animation duration (ms). Default: 150 ms (cubic ease-out).
    pub grow_ms: u32,
    /// How long the enlarged cursor holds at `max_scale` after shake energy
    /// subsides before shrinking back (ms). Default: 220 ms.
    pub hold_ms: u32,
    /// Shrink animation duration (ms). Default: 140 ms (normalized critically damped `omega = 4.5`).
    pub shrink_ms: u32,
    /// Keep the pop strictly on the user's active system normal arrow cursor.
    /// When `true`, shaking over or crossing visible non-arrow cursors
    /// (such as `IDC_IBEAM` or `IDC_HAND`) substitutes the live system
    /// `IDC_ARROW` / `OCR_NORMAL` handle instead of rejecting or aborting.
    /// Hidden/null cursors always skip/abort cleanly.
    pub arrow_only_pop: bool,
    /// Hide the 1x system cursor during an active pop via Windows'
    /// `Magnification.dll` (`MagShowSystemCursor`) so no duplicate cursor sits
    /// underneath the enlarged overlay. Automatically bypassed while Windows
    /// Magnifier (`MagUIClass`) is running. Default: `true`.
    pub hide_cursor_during_pop: bool,
    /// Opt-in alpha-derived soft drop shadow behind the enlarged cursor.
    /// Default: `false` so cursor packs with baked-in shadows never double-shadow.
    pub drop_shadow: bool,
    /// Automatic game suppression (Game Mode/fullscreen/ignored running
    /// processes). Default: `true`. Setting it to `false` keeps only the
    /// explicit foreground `ignore_apps` and presentation-mode checks.
    pub suppress_games: bool,
    /// "In-place shake" detector thresholds.
    pub sensitivity: Sensitivity,
    /// Executable names (leaf file name, case-insensitive) that never trigger.
    pub ignore_apps: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            config_version: Some(CONFIG_VERSION),
            enabled: true,
            max_scale: DEFAULT_MAX_SCALE,
            grow_ms: DEFAULT_GROW_MS,
            hold_ms: DEFAULT_HOLD_MS,
            shrink_ms: DEFAULT_SHRINK_MS,
            arrow_only_pop: DEFAULT_ARROW_ONLY_POP,
            hide_cursor_during_pop: DEFAULT_HIDE_CURSOR_DURING_POP,
            drop_shadow: DEFAULT_DROP_SHADOW,
            suppress_games: DEFAULT_SUPPRESS_GAMES,
            sensitivity: Sensitivity::default(),
            ignore_apps: vec![
                "Adobe Premiere Pro.exe".to_string(),
                "VALORANT-Win64-Shipping.exe".to_string(),
            ],
        }
    }
}

/// Velocity + reversal thresholds for the shake detector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sensitivity {
    /// Sliding window in which the reversals must happen (ms).
    ///
    /// 500 ms keeps separate swipes from chaining into a false wiggle.
    pub window_ms: u32,
    /// Minimum mean horizontal-dominant speed of a swing in raw mouse counts/sec.
    ///
    /// Raw input is in device counts (mickeys), independent of Windows pointer
    /// speed. 550 counts/s catches intentional wrist wiggles while trimming
    /// casual-motion false triggers at 800-1600 DPI.
    pub min_velocity: f32,
    /// Minimum horizontal travel per 10 ms bucket (counts); filters jitter.
    pub min_step_px: f32,
    /// Number of X-axis direction reversals required (4 swings = 3 reversals).
    pub min_reversals: u32,
    /// Maximum width/height of the path bounding box, in raw counts, that
    /// still counts as a shake (`0.0` disables the bounding-box cap).
    ///
    /// 6000 counts accommodates wide, high-DPI (1600-3200+ DPI) shakes while
    /// still rejecting extreme full-desk timeline scrubs.
    pub max_box_px: f32,
}

impl Default for Sensitivity {
    fn default() -> Self {
        Self {
            window_ms: 500,
            min_velocity: 550.0,
            min_step_px: 3.0,
            min_reversals: 3,
            max_box_px: 6000.0,
        }
    }
}

impl Config {
    /// Clamp absurd or non-finite values to a safe range so a typo in the
    /// TOML can never make the overlay explode or the detector spin.
    pub fn sanitize(&mut self) {
        if !self.max_scale.is_finite() {
            self.max_scale = DEFAULT_MAX_SCALE;
        }
        self.max_scale = self.max_scale.clamp(1.0, 8.0);
        self.grow_ms = self.grow_ms.clamp(40, 1000);
        self.hold_ms = self.hold_ms.min(5000);
        self.shrink_ms = self.shrink_ms.clamp(40, 2000);

        let d = Sensitivity::default();
        let s = &mut self.sensitivity;
        s.window_ms = s.window_ms.clamp(80, 2000);
        if !s.min_velocity.is_finite() {
            s.min_velocity = d.min_velocity;
        }
        s.min_velocity = s.min_velocity.clamp(50.0, 50_000.0);
        if !s.min_step_px.is_finite() {
            s.min_step_px = d.min_step_px;
        }
        s.min_step_px = s.min_step_px.clamp(1.0, 200.0);
        s.min_reversals = s.min_reversals.clamp(2, 20);
        if !s.max_box_px.is_finite() {
            s.max_box_px = d.max_box_px;
        } else if s.max_box_px <= 0.0 {
            s.max_box_px = 0.0; // 0.0 disables the bounding-box cap
        } else {
            s.max_box_px = s.max_box_px.clamp(8.0, 20_000.0);
        }

        self.ignore_apps.retain_mut(|a| {
            let trimmed = a.trim();
            if trimmed.is_empty() {
                false
            } else {
                if trimmed.len() != a.len() {
                    *a = trimmed.to_string();
                }
                true
            }
        });
    }
}

/// `%APPDATA%\CursorPop\config.toml`, or `.\CursorPop\config.toml` if
/// `APPDATA` is unavailable (e.g. stripped environment).
pub fn default_path() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(appdata) if !appdata.is_empty() => PathBuf::from(appdata)
            .join(APP_DIR_NAME)
            .join(CONFIG_FILE_NAME),
        _ => PathBuf::from(APP_DIR_NAME).join(CONFIG_FILE_NAME),
    }
}

/// Read a UTF-8 config file capped at [`MAX_CONFIG_BYTES`].
fn read_bounded_utf8(path: &Path) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "config file exceeds 64 KiB limit",
        ));
    }
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Upgrade a v1 sensitivity block to the v2 defaults. Only fields still
/// holding the exact v1 default are upgraded; anything the user customized
/// is preserved. Returns `true` if any value changed.
fn migrate_v1_sensitivity(s: &mut Sensitivity) -> bool {
    let d = Sensitivity::default();
    let mut changed = false;

    if s.window_ms == V1_WINDOW_MS && s.window_ms != d.window_ms {
        s.window_ms = d.window_ms;
        changed = true;
    }
    if s.min_velocity == V1_MIN_VELOCITY && s.min_velocity != d.min_velocity {
        s.min_velocity = d.min_velocity;
        changed = true;
    }
    if s.min_step_px == V1_MIN_STEP_PX && s.min_step_px != d.min_step_px {
        s.min_step_px = d.min_step_px;
        changed = true;
    }
    if s.min_reversals == V1_MIN_REVERSALS && s.min_reversals != d.min_reversals {
        s.min_reversals = d.min_reversals;
        changed = true;
    }
    if s.max_box_px == V1_MAX_BOX_PX && s.max_box_px != d.max_box_px {
        s.max_box_px = d.max_box_px;
        changed = true;
    }
    changed
}

/// Parse + migrate + sanitize. The `bool` reports whether v1 sensitivity
/// defaults were upgraded.
fn parse_inner(text: &str) -> Result<(Config, bool), toml::de::Error> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut cfg: Config = toml::from_str(text)?;

    // A missing `config_version` means the file was generated by v1 (or
    // hand-written against the v1 defaults): upgrade only untouched fields.
    // v2-v8 files are never rewritten on load; only exact untouched legacy
    // default sensitivity/timing/scale values upgrade in memory to v9 defaults.
    let file_version = cfg.config_version.unwrap_or(1);
    let mut migrated = false;
    if file_version < 2 {
        migrated = migrate_v1_sensitivity(&mut cfg.sensitivity);
    } else if file_version < 6 && is_untouched_v2_v5_sensitivity(&cfg.sensitivity) {
        cfg.sensitivity = Sensitivity::default();
    } else if file_version == 6 && is_untouched_v6_sensitivity(&cfg.sensitivity) {
        cfg.sensitivity = Sensitivity::default();
    } else if (7..=12).contains(&file_version) {
        let d = Sensitivity::default();
        if cfg.sensitivity.window_ms == V7_V12_WINDOW_MS {
            cfg.sensitivity.window_ms = d.window_ms;
        }
        if file_version <= 10 {
            if cfg.sensitivity.min_velocity == V7_V10_MIN_VELOCITY {
                cfg.sensitivity.min_velocity = d.min_velocity;
            }
            if cfg.sensitivity.min_step_px == V7_V10_MIN_STEP_PX {
                cfg.sensitivity.min_step_px = d.min_step_px;
            }
        }
    }
    // Upgrade only exact untouched legacy defaults in memory so custom user
    // overrides and explicit v13+ choices are never clobbered.
    if file_version == 8 && cfg.max_scale == LEGACY_V8_MAX_SCALE {
        cfg.max_scale = DEFAULT_MAX_SCALE;
    }
    if file_version < 4 && cfg.hold_ms == LEGACY_V1_V3_HOLD_MS {
        cfg.hold_ms = DEFAULT_HOLD_MS;
    } else if file_version == 4 && cfg.hold_ms == LEGACY_V4_HOLD_MS {
        cfg.hold_ms = DEFAULT_HOLD_MS;
    } else if (5..8).contains(&file_version) && cfg.hold_ms == LEGACY_V5_V7_HOLD_MS {
        cfg.hold_ms = DEFAULT_HOLD_MS;
    } else if (8..=12).contains(&file_version) && cfg.hold_ms == LEGACY_V8_V12_HOLD_MS {
        cfg.hold_ms = DEFAULT_HOLD_MS;
    }
    if (5..7).contains(&file_version) && cfg.shrink_ms == LEGACY_V5_V6_SHRINK_MS {
        cfg.shrink_ms = DEFAULT_SHRINK_MS;
    } else if file_version == 7 && cfg.shrink_ms == LEGACY_V7_SHRINK_MS {
        cfg.shrink_ms = DEFAULT_SHRINK_MS;
    } else if (7..=11).contains(&file_version) && cfg.shrink_ms == LEGACY_V7_V11_SHRINK_MS {
        cfg.shrink_ms = DEFAULT_SHRINK_MS;
    } else if file_version == 12 && cfg.shrink_ms == LEGACY_V12_SHRINK_MS {
        cfg.shrink_ms = DEFAULT_SHRINK_MS;
    }
    // Missing `arrow_only_pop` in v1/v2 files resolves to its default `true`
    // through serde; an explicit value (including `false`) is preserved.
    cfg.config_version = Some(CONFIG_VERSION);
    cfg.sanitize();
    Ok((cfg, migrated))
}

fn is_untouched_v2_v5_sensitivity(s: &Sensitivity) -> bool {
    s.window_ms == V2_V5_WINDOW_MS
        && s.min_velocity == V2_V5_MIN_VELOCITY
        && s.min_step_px == V2_V5_MIN_STEP_PX
        && s.min_reversals == V2_V5_MIN_REVERSALS
        && s.max_box_px == V2_V5_MAX_BOX_PX
}

fn is_untouched_v6_sensitivity(s: &Sensitivity) -> bool {
    s.window_ms == V6_WINDOW_MS
        && s.min_velocity == V6_MIN_VELOCITY
        && s.min_step_px == V6_MIN_STEP_PX
        && s.min_reversals == V6_MIN_REVERSALS
        && s.max_box_px == V6_MAX_BOX_PX
}

/// Parse a config from TOML text, migrate v1 thresholds, and sanitize it.
pub fn parse(text: &str) -> Result<Config, toml::de::Error> {
    parse_inner(text).map(|(cfg, _)| cfg)
}

/// Load `path`, or create it with documented defaults when missing.
///
/// Returns `(config, created)`. A malformed existing file returns an error
/// and is left untouched on disk. An unmodified/default v1 file is migrated
/// to the current thresholds and rewritten once so the file matches
/// behaviour; v2-v5 files are never rewritten on load (missing keys resolve
/// to current defaults in memory, untouched legacy `hold_ms` defaults upgrade
/// to `600`, and an untouched v2-v5 `[sensitivity]` block upgrades to v6
/// snappy defaults in memory only).
pub fn load_or_create(path: &Path) -> io::Result<(Config, bool)> {
    match read_bounded_utf8(path) {
        Ok(text) => {
            let (cfg, migrated) = parse_inner(&text)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if migrated {
                // Best effort: a failed rewrite must never block startup; the
                // migrated values are already active in memory.
                let _ = fs::write(path, render_toml(&cfg).as_bytes());
            }
            return Ok((cfg, false));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir)?;
        }
    }
    let text = render_toml(&Config::default());
    fs::write(path, text.as_bytes())?;
    parse(&text)
        .map(|c| (c, true))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Render a human-friendly, commented TOML document for `cfg`.
/// Round-trips exactly through [`parse`].
pub fn render_toml(cfg: &Config) -> String {
    let mut s = String::with_capacity(1600);
    s.push_str("# CursorPop configuration\n");
    s.push_str("# Shake the mouse in place to temporarily enlarge the cursor.\n");
    s.push_str("# Edit, save, then choose \"Reload Config\" from the tray menu.\n\n");

    s.push_str("# Config schema version. Files without this key hold v1 thresholds;\n");
    s.push_str("# legacy defaults are upgraded on load, then written as v13 with\n");
    s.push_str("# 150/220/140 ms timings, 3.5x scale, hide_cursor_during_pop, and opt-in drop_shadow.\n");
    let _ = writeln!(s, "config_version = {}", CONFIG_VERSION);
    s.push('\n');
    let _ = writeln!(s, "# Master switch (the tray menu can also pause/resume).");
    let _ = writeln!(s, "enabled = {}", cfg.enabled);
    s.push('\n');
    s.push_str("# Peak cursor size multiplier (1.0 - 8.0). 3.5 = 350% cursor.\n");
    let _ = writeln!(s, "max_scale = {}", fmt_f32(cfg.max_scale));
    s.push('\n');
    s.push_str("# Animation timings (ms): grow (40-1000), velocity-aware hold (0-5000),\n");
    s.push_str("# shrink (40-2000). Defaults: 150 / 220 / 140.\n");
    let _ = writeln!(s, "grow_ms = {}", cfg.grow_ms);
    let _ = writeln!(s, "hold_ms = {}", cfg.hold_ms);
    let _ = writeln!(s, "shrink_ms = {}", cfg.shrink_ms);
    s.push('\n');
    s.push_str("# Keep pops strictly on your active system normal arrow cursor.\n");
    s.push_str("# When true, shaking over or crossing text I-beams, link hands, or other\n");
    s.push_str("# visible non-arrow cursors substitutes IDC_ARROW (never grows an I-beam).\n");
    let _ = writeln!(s, "arrow_only_pop = {}", cfg.arrow_only_pop);
    s.push('\n');
    s.push_str("# Hide the 1x system cursor during a pop via Magnification.dll so no duplicate\n");
    s.push_str("# sits beneath the overlay (auto-bypassed while Windows Magnifier is running).\n");
    let _ = writeln!(s, "hide_cursor_during_pop = {}", cfg.hide_cursor_during_pop);
    s.push('\n');
    s.push_str("# Opt-in soft drop shadow derived from the active cursor's alpha channel.\n");
    s.push_str("# Leave false if your cursor theme already includes baked-in shadows.\n");
    let _ = writeln!(s, "drop_shadow = {}", cfg.drop_shadow);
    s.push('\n');
    s.push_str("# Suppress pops while a game is running (Game Mode/fullscreen or an\n");
    s.push_str("# ignore_apps process). Set false to disable automatic game checks.\n");
    let _ = writeln!(s, "suppress_games = {}", cfg.suppress_games);
    s.push('\n');
    s.push_str("# Executable names that never trigger (case-insensitive).\n");
    s.push_str("ignore_apps = [");
    for (i, app) in cfg.ignore_apps.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        let _ = write!(s, "{}", toml_string(app));
    }
    s.push_str("]\n");
    s.push('\n');
    s.push_str("# Shake detector. All motion must fit inside `window_ms`.\n");
    s.push_str("# Speeds/distances are in raw mouse counts (DPI-dependent).\n");
    s.push_str("[sensitivity]\n");
    s.push_str("# Sliding time window for the shake (ms). 500 enforces tight wiggles.\n");
    let _ = writeln!(s, "window_ms = {}", cfg.sensitivity.window_ms);
    s.push_str("# Minimum mean horizontal speed (raw counts/sec) per swing.\n");
    let _ = writeln!(
        s,
        "min_velocity = {}",
        fmt_f32(cfg.sensitivity.min_velocity)
    );
    s.push_str("# Minimum horizontal travel per 10 ms bucket (counts); jitter filter.\n");
    let _ = writeln!(s, "min_step_px = {}", fmt_f32(cfg.sensitivity.min_step_px));
    s.push_str("# Required number of X-axis direction reversals (3 = 4 swings).\n");
    let _ = writeln!(s, "min_reversals = {}", cfg.sensitivity.min_reversals);
    s.push_str("# Max width/height of the motion box in raw counts (0.0 disables cap).\n");
    let _ = writeln!(s, "max_box_px = {}", fmt_f32(cfg.sensitivity.max_box_px));
    s
}

/// TOML float literal that always has a decimal point (e.g. `3.5`, `900.0`).
fn fmt_f32(v: f32) -> String {
    let s = format!("{v}");
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{s}.0")
    }
}

/// TOML basic string (handles quotes/backslashes via the `toml` crate).
fn toml_string(v: &str) -> String {
    toml::Value::String(v.to_string()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Self-cleaning isolated temp directory (no live user config touched).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "cursorpop-test-{}-{}-{}-{}",
                tag,
                std::process::id(),
                n,
                nanos
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn defaults_match_spec() {
        let c = Config::default();
        assert_eq!(c.config_version, Some(CONFIG_VERSION));
        assert_eq!(c.config_version, Some(13));
        assert!(c.enabled);
        assert_eq!(c.max_scale, 3.5);
        assert_eq!(c.grow_ms, 150);
        assert_eq!(c.hold_ms, 220);
        assert_eq!(c.shrink_ms, 140);
        assert!(c.arrow_only_pop, "arrow_only_pop defaults to true");
        assert!(
            c.hide_cursor_during_pop,
            "hide_cursor_during_pop defaults to true"
        );
        assert!(!c.drop_shadow, "drop_shadow defaults to false");
        assert!(c.suppress_games, "suppress_games defaults to true");
        assert_eq!(
            c.ignore_apps,
            vec![
                "Adobe Premiere Pro.exe".to_string(),
                "VALORANT-Win64-Shipping.exe".to_string()
            ]
        );
        assert_eq!(c.sensitivity.window_ms, 500);
        assert_eq!(c.sensitivity.min_velocity, 550.0);
        assert_eq!(c.sensitivity.min_step_px, 3.0);
        assert_eq!(c.sensitivity.min_reversals, 3);
        assert_eq!(c.sensitivity.max_box_px, 6000.0);
    }

    #[test]
    fn creates_default_config_in_temp_dir_and_reloads() {
        let tmp = TempDir::new("cfg-create");
        let path = tmp.path().join("CursorPop").join("config.toml");
        assert!(!path.exists());

        let (cfg, created) = load_or_create(&path).expect("create default config");
        assert!(created, "first call must generate the file");
        assert!(path.exists());
        assert_eq!(cfg, Config::default());

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("config_version = 13"));
        assert!(text.contains("max_scale = 3.5"));
        assert!(text.contains("grow_ms = 150"));
        assert!(text.contains("hold_ms = 220"));
        assert!(text.contains("shrink_ms = 140"));
        assert!(text.contains("arrow_only_pop = true"));
        assert!(text.contains("hide_cursor_during_pop = true"));
        assert!(text.contains("drop_shadow = false"));
        assert!(text.contains("suppress_games = true"));
        assert!(text.contains("Adobe Premiere Pro.exe"));
        assert!(text.contains("VALORANT-Win64-Shipping.exe"));
        assert!(text.contains("enabled = true"));
        assert!(text.contains("[sensitivity]"));
        assert!(text.contains("window_ms = 500"));
        assert!(text.contains("min_velocity = 550.0"));
        assert!(text.contains("min_step_px = 3.0"));
        assert!(text.contains("min_reversals = 3"));
        assert!(text.contains("max_box_px = 6000.0"));

        // Second call must read, not recreate.
        let (cfg2, created2) = load_or_create(&path).expect("reload config");
        assert!(!created2);
        assert_eq!(cfg2, Config::default());
    }

    /// The exact file generated by CursorPop v1 (no `config_version` key).
    const V1_CONFIG: &str = "\
# CursorPop configuration
enabled = true
max_scale = 3.5
hold_ms = 450
ignore_apps = [\"Adobe Premiere Pro.exe\", \"VALORANT-Win64-Shipping.exe\"]

[sensitivity]
window_ms = 350
min_velocity = 900.0
min_step_px = 6.0
min_reversals = 4
max_box_px = 120.0
";

    #[test]
    fn v1_default_config_is_migrated_and_rewritten_in_temp_dir() {
        let tmp = TempDir::new("cfg-v1");
        let path = tmp.path().join("config.toml");
        fs::write(&path, V1_CONFIG).unwrap();

        let (cfg, created) = load_or_create(&path).expect("load v1 config");
        assert!(!created, "existing file must not be reported as created");
        assert_eq!(cfg.sensitivity, Sensitivity::default());
        assert_eq!(cfg.config_version, Some(CONFIG_VERSION));
        assert!(cfg.arrow_only_pop, "v1 migration enables arrow_only_pop");
        assert_eq!(cfg.hold_ms, 220, "legacy default hold_ms upgrades to 220 ms");
        assert_eq!(cfg.max_scale, 3.5, "default max_scale stays 3.5");

        // The migrated file on disk now matches behaviour and is v13.
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("config_version = 13"));
        assert!(on_disk.contains("arrow_only_pop = true"));
        assert!(on_disk.contains("hide_cursor_during_pop = true"));
        assert!(on_disk.contains("max_scale = 3.5"));
        assert!(on_disk.contains("grow_ms = 150"));
        assert!(on_disk.contains("hold_ms = 220"));
        assert!(on_disk.contains("shrink_ms = 140"));
        assert!(on_disk.contains("drop_shadow = false"));
        assert!(on_disk.contains("window_ms = 500"));
        assert!(on_disk.contains("min_velocity = 550.0"));
        assert!(on_disk.contains("min_step_px = 3.0"));
        assert!(on_disk.contains("min_reversals = 3"));
        assert!(on_disk.contains("max_box_px = 6000.0"));
        assert_eq!(parse(&on_disk).unwrap(), cfg);

        // Loading the migrated file changes nothing further.
        let (again, created2) = load_or_create(&path).expect("reload migrated config");
        assert!(!created2);
        assert_eq!(again, cfg);
    }

    #[test]
    fn v1_migration_keeps_user_customized_thresholds() {
        let tmp = TempDir::new("cfg-v1-custom");
        let path = tmp.path().join("config.toml");
        // v1 file where the user raised the velocity and kept a custom hold.
        let text = "max_scale = 4.0\nhold_ms = 250\n\
                    [sensitivity]\nwindow_ms = 350\nmin_velocity = 1500.0\n\
                    min_step_px = 6.0\nmin_reversals = 6\nmax_box_px = 120.0\n";
        fs::write(&path, text).unwrap();

        let (cfg, _) = load_or_create(&path).unwrap();
        assert_eq!(cfg.max_scale, 4.0);
        assert_eq!(cfg.hold_ms, 250, "custom hold_ms kept through v1 migration");
        assert_eq!(cfg.sensitivity.min_velocity, 1500.0, "custom speed kept");
        assert_eq!(cfg.sensitivity.min_reversals, 6, "custom reversals kept");
        // Untouched v1 defaults were upgraded.
        assert_eq!(cfg.sensitivity.window_ms, 500);
        assert_eq!(cfg.sensitivity.min_step_px, 3.0);
        assert_eq!(cfg.sensitivity.max_box_px, 6000.0);
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("hold_ms = 250"));
        assert!(on_disk.contains("min_velocity = 1500.0"));
        assert!(on_disk.contains("min_reversals = 6"));
    }

    #[test]
    fn v2_config_with_explicit_v1_values_is_not_migrated_or_rewritten() {
        let tmp = TempDir::new("cfg-v2-explicit");
        let path = tmp.path().join("config.toml");
        let text = "# my tuned v2 config\nconfig_version = 2\n\
                    [sensitivity]\nwindow_ms = 350\nmin_velocity = 900.0\n\
                    min_step_px = 6.0\nmin_reversals = 4\nmax_box_px = 120.0\n";
        fs::write(&path, text).unwrap();

        let (cfg, _) = load_or_create(&path).unwrap();
        assert_eq!(cfg.sensitivity.window_ms, 350, "v2 file must be left alone");
        assert_eq!(cfg.sensitivity.min_velocity, 900.0);
        assert_eq!(cfg.sensitivity.min_step_px, 6.0);
        assert_eq!(cfg.sensitivity.max_box_px, 120.0);
        assert_eq!(cfg.config_version, Some(CONFIG_VERSION));
        assert!(cfg.arrow_only_pop, "missing arrow_only_pop defaults to true");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text,
            "a v2 file must never be rewritten"
        );
    }

    #[test]
    fn v2_config_with_custom_arrow_only_false_is_preserved_without_rewrite() {
        let tmp = TempDir::new("cfg-v2-custom");
        let path = tmp.path().join("config.toml");
        let text = "# custom v2 settings\nconfig_version = 2\n\
                    enabled = true\nmax_scale = 4.25\nhold_ms = 700\n\
                    arrow_only_pop = false\n\
                    ignore_apps = [\"obs64.exe\"]\n\
                    [sensitivity]\nwindow_ms = 500\nmin_velocity = 750.0\n\
                    min_step_px = 4.0\nmin_reversals = 5\nmax_box_px = 800.0\n";
        fs::write(&path, text).unwrap();

        let (cfg, created) = load_or_create(&path).expect("load custom v2 config");
        assert!(!created);
        assert!(!cfg.arrow_only_pop, "explicit false must be preserved");
        assert_eq!(cfg.max_scale, 4.25);
        assert_eq!(cfg.hold_ms, 700);
        assert_eq!(cfg.ignore_apps, vec!["obs64.exe".to_string()]);
        assert_eq!(cfg.sensitivity.window_ms, 500);
        assert_eq!(cfg.sensitivity.min_velocity, 750.0);
        assert_eq!(cfg.sensitivity.min_step_px, 4.0);
        assert_eq!(cfg.sensitivity.min_reversals, 5);
        assert_eq!(cfg.sensitivity.max_box_px, 800.0);
        assert_eq!(cfg.config_version, Some(CONFIG_VERSION));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text,
            "v2 file with custom settings must not be clobbered"
        );

        // Reloading picks up the same settings again.
        let (again, _) = load_or_create(&path).unwrap();
        assert_eq!(again, cfg);
        assert!(!again.arrow_only_pop);
    }

    #[test]
    fn v3_config_preserves_arrow_only_false_through_render_and_reload() {
        let tmp = TempDir::new("cfg-v3-arrow");
        let path = tmp.path().join("config.toml");
        fs::write(&path, "config_version = 3\narrow_only_pop = false\nmax_scale = 2.5\n").unwrap();

        let (cfg, _) = load_or_create(&path).unwrap();
        assert!(!cfg.arrow_only_pop);
        assert_eq!(cfg.max_scale, 2.5);
        assert_eq!(cfg.hold_ms, 220, "missing hold_ms resolves to the new default");
        assert_eq!(cfg.sensitivity, Sensitivity::default());

        let rendered = render_toml(&cfg);
        assert!(rendered.contains("config_version = 13"));
        assert!(rendered.contains("arrow_only_pop = false"));
        assert_eq!(parse(&rendered).unwrap(), cfg);
    }

    #[test]
    fn legacy_default_hold_migrates_in_memory_without_rewriting_v2_or_v3() {
        for version in [2u32, 3] {
            let tmp = TempDir::new("cfg-legacy-hold");
            let path = tmp.path().join("config.toml");
            let text = format!(
                "# user file\nconfig_version = {version}\nhold_ms = 450\nmax_scale = 3.5\n"
            );
            fs::write(&path, &text).unwrap();

            let (cfg, created) = load_or_create(&path).unwrap();
            assert!(!created);
            assert_eq!(cfg.hold_ms, 220, "v{version} legacy default 450 -> 220 in memory");
            assert_eq!(cfg.max_scale, 3.5, "v{version} max_scale 3.5 stays 3.5");
            assert_eq!(cfg.config_version, Some(CONFIG_VERSION));
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                text,
                "v{version} file must not be rewritten"
            );
        }
    }

    #[test]
    fn custom_hold_ms_is_preserved_old_and_new() {
        // Custom value in an old v2 file is never clobbered.
        let tmp = TempDir::new("cfg-custom-hold-old");
        let path = tmp.path().join("config.toml");
        let v2 = "config_version = 2\nhold_ms = 325\n";
        fs::write(&path, v2).unwrap();
        let (cfg, _) = load_or_create(&path).unwrap();
        assert_eq!(cfg.hold_ms, 325, "custom value kept");
        assert_eq!(fs::read_to_string(&path).unwrap(), v2);

        // v5/v6/v7/v8/v9 files may explicitly choose 100 or 450 (or any value) and keep it.
        for explicit in [100u32, 450] {
            let v5 = parse(&format!("config_version = 5\nhold_ms = {explicit}\n")).unwrap();
            assert_eq!(v5.hold_ms, explicit, "explicit {explicit} in v5 is a user value");
            let rendered = render_toml(&v5);
            assert!(rendered.contains("config_version = 13"));
            assert!(rendered.contains(&format!("hold_ms = {explicit}")));
            assert_eq!(parse(&rendered).unwrap().hold_ms, explicit);
        }

        assert_eq!(CONFIG_VERSION, 13);
        assert_eq!(DEFAULT_MAX_SCALE, 3.5);
        assert_eq!(DEFAULT_GROW_MS, 150);
        assert_eq!(DEFAULT_HOLD_MS, 220);
        assert_eq!(DEFAULT_SHRINK_MS, 140);
        assert!(DEFAULT_HIDE_CURSOR_DURING_POP);
        let fresh = parse(&render_toml(&Config::default())).unwrap();
        assert_eq!(fresh.max_scale, 3.5);
        assert_eq!(fresh.grow_ms, 150);
        assert_eq!(fresh.hold_ms, 220);
        assert_eq!(fresh.shrink_ms, 140);
        assert!(!fresh.drop_shadow);
        assert_eq!(fresh.config_version, Some(CONFIG_VERSION));
    }

    #[test]
    fn v5_and_v6_default_sensitivity_and_shrink_migrate_in_memory_without_clobbering_custom() {
        let tmp = TempDir::new("cfg-v6-sens");
        let path = tmp.path().join("config.toml");
        let untouched_v6 = "\
config_version = 6
max_scale = 3.5
grow_ms = 150
hold_ms = 600
shrink_ms = 280
[sensitivity]
window_ms = 750
min_velocity = 450.0
min_step_px = 2.0
min_reversals = 3
max_box_px = 1200.0
";
        fs::write(&path, untouched_v6).unwrap();
        let (cfg, created) = load_or_create(&path).unwrap();
        assert!(!created);
        assert_eq!(cfg.sensitivity, Sensitivity::default());
        assert_eq!(cfg.max_scale, 3.5, "untouched v6 max_scale 3.5 stays 3.5");
        assert_eq!(cfg.hold_ms, 220, "untouched v6 hold_ms 600 -> 220 in memory");
        assert_eq!(cfg.shrink_ms, 140, "untouched v6 shrink_ms 280 -> 140 in memory");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            untouched_v6,
            "v6 file must not be rewritten on load"
        );

        // Untouched v5 also migrates cleanly to v13 defaults.
        let untouched_v5 = parse(
            "config_version = 5\nmax_scale = 3.5\nhold_ms = 600\nshrink_ms = 280\n[sensitivity]\nwindow_ms = 750\nmin_velocity = 600.0\nmin_step_px = 3.0\nmin_reversals = 4\nmax_box_px = 1200.0\n",
        )
        .unwrap();
        assert_eq!(untouched_v5.sensitivity, Sensitivity::default());
        assert_eq!(untouched_v5.max_scale, 3.5);
        assert_eq!(untouched_v5.hold_ms, 220);
        assert_eq!(untouched_v5.shrink_ms, 140);

        // Custom v6 overrides must never be overwritten.
        let custom_v6 = parse(
            "config_version = 6\nshrink_ms = 320\n[sensitivity]\nwindow_ms = 750\nmin_velocity = 500.0\nmin_step_px = 2.0\nmin_reversals = 3\nmax_box_px = 1800.0\n",
        )
        .unwrap();
        assert_eq!(custom_v6.shrink_ms, 320);
        assert_eq!(custom_v6.sensitivity.min_velocity, 500.0);
        assert_eq!(custom_v6.sensitivity.max_box_px, 1800.0);

        // Explicit v7 file choosing old 1200/750/280 or 0.0 (disabled box cap) keeps them verbatim.
        let explicit_v7 = parse(
            "config_version = 7\nshrink_ms = 280\n[sensitivity]\nwindow_ms = 750\nmin_velocity = 600.0\nmin_step_px = 3.0\nmin_reversals = 4\nmax_box_px = 1200.0\n",
        )
        .unwrap();
        assert_eq!(explicit_v7.shrink_ms, 280);
        assert_eq!(explicit_v7.sensitivity.window_ms, 750);
        assert_eq!(explicit_v7.sensitivity.min_velocity, 600.0);
        assert_eq!(explicit_v7.sensitivity.min_step_px, 3.0);
        assert_eq!(explicit_v7.sensitivity.max_box_px, 1200.0);

        let uncapped = parse("config_version = 7\n[sensitivity]\nmax_box_px = 0.0\n").unwrap();
        assert_eq!(uncapped.sensitivity.max_box_px, 0.0);
    }

    #[test]
    fn v7_untouched_defaults_migrate_to_v8_in_memory_and_preserve_custom_and_v8_choices() {
        let tmp = TempDir::new("cfg-v7-to-v9");
        let path = tmp.path().join("config.toml");
        let untouched_v7 = "\
config_version = 7
max_scale = 3.5
grow_ms = 150
hold_ms = 600
shrink_ms = 230
";
        fs::write(&path, untouched_v7).unwrap();
        let (cfg, created) = load_or_create(&path).unwrap();
        assert!(!created);
        assert_eq!(cfg.config_version, Some(13));
        assert_eq!(cfg.max_scale, 3.5);
        assert_eq!(cfg.grow_ms, 150);
        assert_eq!(cfg.hold_ms, 220);
        assert_eq!(cfg.shrink_ms, 140);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            untouched_v7,
            "v7 file must not be rewritten on load"
        );

        // Custom v7 overrides (e.g. Lance's 140/100/120 or custom 3.25/280) stay verbatim.
        let custom_live = parse(
            "config_version = 7\nmax_scale = 3.25\ngrow_ms = 140\nhold_ms = 100\nshrink_ms = 120\n",
        )
        .unwrap();
        assert_eq!(custom_live.max_scale, 3.25);
        assert_eq!(custom_live.grow_ms, 140);
        assert_eq!(custom_live.hold_ms, 100);
        assert_eq!(custom_live.shrink_ms, 120);

        // Explicit v8 files choosing legacy timings preserve them verbatim while default 4.0 -> 3.5.
        for shrink in [230u32, 280] {
            let v8 = parse(&format!(
                "config_version = 8\nmax_scale = 3.5\nhold_ms = 600\nshrink_ms = {shrink}\n"
            ))
            .unwrap();
            assert_eq!(v8.max_scale, 3.5);
            assert_eq!(v8.hold_ms, 600);
            assert_eq!(v8.shrink_ms, shrink);
        }
    }

    #[test]
    fn v8_untouched_max_scale_migrates_to_v9_in_memory_without_clobbering_custom_or_v9() {
        let tmp = TempDir::new("cfg-v8-to-v9");
        let path = tmp.path().join("config.toml");
        let untouched_v8 = "\
config_version = 8
max_scale = 4.0
grow_ms = 150
hold_ms = 550
shrink_ms = 240
";
        fs::write(&path, untouched_v8).unwrap();
        let (cfg, created) = load_or_create(&path).unwrap();
        assert!(!created);
        assert_eq!(cfg.config_version, Some(13));
        assert_eq!(cfg.max_scale, 3.5, "untouched v8 max_scale 4.0 -> 3.5 in memory");
        assert_eq!(cfg.grow_ms, 150);
        assert_eq!(cfg.hold_ms, 220);
        assert_eq!(cfg.shrink_ms, 140);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            untouched_v8,
            "v8 file must not be rewritten on load"
        );

        let custom_v8 = parse("config_version = 8\nmax_scale = 4.25\n").unwrap();
        assert_eq!(custom_v8.max_scale, 4.25);

        let explicit_v9 = parse(
            "config_version = 9\nmax_scale = 4.0\nhold_ms = 600\nshrink_ms = 230\n",
        )
        .unwrap();
        assert_eq!(explicit_v9.max_scale, 4.0);
        assert_eq!(explicit_v9.hold_ms, 600);
        assert_eq!(explicit_v9.shrink_ms, 230);
    }

    #[test]
    fn v4_config_is_backward_compatible_without_rewrite() {
        let tmp = TempDir::new("cfg-v4-compat");
        let path = tmp.path().join("config.toml");
        let text = "config_version = 4\nmax_scale = 3.25\nhold_ms = 100\narrow_only_pop = true\n";
        fs::write(&path, text).unwrap();

        let (cfg, created) = load_or_create(&path).unwrap();
        assert!(!created);
        assert_eq!(cfg.max_scale, 3.25);
        assert_eq!(cfg.grow_ms, 150);
        assert_eq!(cfg.hold_ms, 220, "v4 default 100 migrates to 220 in memory");
        assert_eq!(cfg.shrink_ms, 140);
        assert!(!cfg.drop_shadow);
        assert_eq!(cfg.config_version, Some(CONFIG_VERSION));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text,
            "v4 file must not be rewritten on load"
        );

        let custom = parse("config_version = 4\nhold_ms = 250\n").unwrap();
        assert_eq!(custom.hold_ms, 250, "custom v4 hold_ms must be preserved");
    }

    #[test]
    fn drop_shadow_and_timing_fields_clamp_and_round_trip() {
        let mut cfg = Config::default();
        cfg.grow_ms = 10;
        cfg.hold_ms = 9999;
        cfg.shrink_ms = 9999;
        cfg.drop_shadow = true;
        cfg.sanitize();
        assert_eq!(cfg.grow_ms, 40);
        assert_eq!(cfg.hold_ms, 5000);
        assert_eq!(cfg.shrink_ms, 2000);
        assert!(cfg.drop_shadow);

        let rendered = render_toml(&cfg);
        assert!(rendered.contains("drop_shadow = true"));
        let parsed = parse(&rendered).unwrap();
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn suppress_games_toggle_defaults_true_and_round_trips_false() {
        assert!(DEFAULT_SUPPRESS_GAMES);
        assert!(Config::default().suppress_games);
        assert!(parse("config_version = 4\n").unwrap().suppress_games);
        assert!(
            parse("config_version = 3\narrow_only_pop = false\n")
                .unwrap()
                .suppress_games
        );

        let cfg = parse("config_version = 4\nsuppress_games = false\n").unwrap();
        assert!(!cfg.suppress_games);
        let rendered = render_toml(&cfg);
        assert!(rendered.contains("suppress_games = false"));
        let parsed = parse(&rendered).unwrap();
        assert!(!parsed.suppress_games);
        assert_eq!(parsed, cfg);

        // Missing key stays true in round-trip output.
        let rendered_true = render_toml(&Config::default());
        assert!(rendered_true.contains("suppress_games = true"));
        assert!(parse(&rendered_true).unwrap().suppress_games);
    }

    #[test]
    fn explicit_v1_version_is_migrated() {
        let cfg = parse("config_version = 1\n[sensitivity]\nwindow_ms = 350\nmin_velocity = 900.0\nmin_step_px = 6.0\nmax_box_px = 120.0\n").unwrap();
        assert_eq!(cfg.sensitivity, Sensitivity::default());
        assert_eq!(cfg.config_version, Some(CONFIG_VERSION));
        assert!(cfg.arrow_only_pop);
    }

    #[test]
    fn partial_config_fills_missing_fields_with_defaults() {
        let cfg = parse("max_scale = 5.0\nhold_ms = 800\n").unwrap();
        assert_eq!(cfg.max_scale, 5.0);
        assert_eq!(cfg.hold_ms, 800);
        assert!(cfg.enabled);
        assert!(cfg.arrow_only_pop);
        assert!(cfg.suppress_games, "missing suppress_games defaults to true");
        assert_eq!(cfg.ignore_apps, Config::default().ignore_apps);
        assert_eq!(cfg.sensitivity, Sensitivity::default());

        let minimal = parse("max_scale = 4.0\n").unwrap();
        assert_eq!(minimal.hold_ms, 220, "missing hold_ms defaults to 220 ms");
    }

    #[test]
    fn full_custom_config_round_trips_through_toml() {
        let mut cfg = Config::default();
        cfg.enabled = false;
        cfg.max_scale = 2.25;
        cfg.hold_ms = 600;
        cfg.arrow_only_pop = false;
        cfg.hide_cursor_during_pop = false;
        cfg.suppress_games = false;
        cfg.ignore_apps = vec!["obs64.exe".into(), "My \"Game\".exe".into()];
        cfg.sensitivity.min_reversals = 6;
        cfg.sensitivity.min_velocity = 1200.0;

        let text = render_toml(&cfg);
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed, cfg);

        // Also survives the default `toml::to_string` serializer.
        let ser = toml::to_string(&cfg).unwrap();
        assert_eq!(parse(&ser).unwrap(), cfg);
    }

    #[test]
    fn malformed_config_errors_and_is_not_overwritten() {
        let tmp = TempDir::new("cfg-bad");
        let path = tmp.path().join("config.toml");
        let garbage = "max_scale = [not a number\n";
        fs::write(&path, garbage).unwrap();

        let err = load_or_create(&path).expect_err("malformed TOML must error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            garbage,
            "a broken user file must never be silently rewritten"
        );
    }

    #[test]
    fn sanitize_clamps_absurd_values() {
        let mut cfg: Config = toml::from_str(
            "max_scale = 999.0\nhold_ms = 999999\n\
             ignore_apps = [\"  game.exe  \", \"\", \"   \"]\n\
             [sensitivity]\nwindow_ms = 1\nmin_velocity = -5.0\nmin_step_px = 0.0\n\
             min_reversals = 0\nmax_box_px = 1.0\n",
        )
        .unwrap();
        cfg.sanitize();

        assert_eq!(cfg.max_scale, 8.0);
        assert_eq!(cfg.hold_ms, 5000);
        assert_eq!(cfg.sensitivity.window_ms, 80);
        assert_eq!(cfg.sensitivity.min_velocity, 50.0);
        assert_eq!(cfg.sensitivity.min_step_px, 1.0);
        assert_eq!(cfg.sensitivity.min_reversals, 2);
        assert_eq!(cfg.sensitivity.max_box_px, 8.0);
        assert_eq!(cfg.ignore_apps, vec!["game.exe".to_string()]);
    }

    #[test]
    fn sanitize_replaces_non_finite_floats() {
        let mut cfg = Config::default();
        cfg.max_scale = f32::NAN;
        cfg.sensitivity.min_velocity = f32::INFINITY;
        cfg.sensitivity.max_box_px = f32::NEG_INFINITY;
        cfg.sanitize();
        assert_eq!(cfg.max_scale, DEFAULT_MAX_SCALE);
        assert_eq!(cfg.sensitivity.min_velocity, Sensitivity::default().min_velocity);
        assert_eq!(cfg.sensitivity.max_box_px, Sensitivity::default().max_box_px);
    }

    #[test]
    fn render_toml_is_valid_even_with_no_ignored_apps() {
        let mut cfg = Config::default();
        cfg.ignore_apps.clear();
        let parsed = parse(&render_toml(&cfg)).unwrap();
        assert!(parsed.ignore_apps.is_empty());
    }

    #[test]
    fn utf8_bom_config_loads_and_preserves_settings() {
        let tmp = TempDir::new("cfg-bom");
        let path = tmp.path().join("config.toml");
        let text = "\u{FEFF}config_version = 5\nmax_scale = 2.75\nhold_ms = 120\narrow_only_pop = true\n";
        fs::write(&path, text.as_bytes()).unwrap();

        let (cfg, created) = load_or_create(&path).expect("BOM-prefixed TOML must load");
        assert!(!created);
        assert_eq!(cfg.max_scale, 2.75);
        assert_eq!(cfg.hold_ms, 120);
        assert!(cfg.arrow_only_pop);
    }

    #[test]
    fn oversized_config_errors_and_is_not_overwritten() {
        let tmp = TempDir::new("cfg-oversized");
        let path = tmp.path().join("config.toml");
        let oversized = "#".repeat(MAX_CONFIG_BYTES as usize + 16);
        fs::write(&path, oversized.as_bytes()).unwrap();

        let err = load_or_create(&path).expect_err("oversized config must error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::metadata(&path).unwrap().len(), oversized.len() as u64);
    }

    #[test]
    fn v10_hide_cursor_during_pop_defaults_true_and_preserves_overrides() {
        assert!(DEFAULT_HIDE_CURSOR_DURING_POP);
        assert!(Config::default().hide_cursor_during_pop);
        assert_eq!(CONFIG_VERSION, 13);

        for version in [8u32, 9] {
            let tmp = TempDir::new("cfg-v10-default");
            let path = tmp.path().join("config.toml");
            let text = format!(
                "# existing v{version} file\nconfig_version = {version}\nmax_scale = 3.5\n"
            );
            fs::write(&path, &text).unwrap();

            let (cfg, created) = load_or_create(&path).unwrap();
            assert!(!created);
            assert_eq!(cfg.config_version, Some(13));
            assert!(
                cfg.hide_cursor_during_pop,
                "v{version} missing hide_cursor_during_pop defaults to true in memory"
            );
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                text,
                "v{version} file must not be rewritten on load"
            );
        }

        for version in [8u32, 9, 10] {
            let tmp = TempDir::new("cfg-v10-false");
            let path = tmp.path().join("config.toml");
            let text = format!(
                "config_version = {version}\nhide_cursor_during_pop = false\nmax_scale = 3.25\n"
            );
            fs::write(&path, &text).unwrap();

            let (cfg, created) = load_or_create(&path).unwrap();
            assert!(!created);
            assert_eq!(cfg.config_version, Some(13));
            assert!(
                !cfg.hide_cursor_during_pop,
                "v{version} explicit false override must be preserved"
            );
            assert_eq!(cfg.max_scale, 3.25);
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                text,
                "v{version} file with explicit override must not be rewritten"
            );

            let rendered = render_toml(&cfg);
            assert!(rendered.contains("config_version = 13"));
            assert!(rendered.contains("hide_cursor_during_pop = false"));
            assert_eq!(parse(&rendered).unwrap(), cfg);
        }
    }

    #[test]
    fn v11_sensitivity_defaults_migrate_from_v7_to_v10_and_preserve_overrides() {
        let d = Sensitivity::default();
        assert_eq!(CONFIG_VERSION, 13);
        assert_eq!(d.window_ms, 500);
        assert_eq!(d.min_velocity, 550.0);
        assert_eq!(d.min_step_px, 3.0);
        assert_eq!(d.min_reversals, 3);
        assert_eq!(d.max_box_px, 6000.0);

        for version in [7u32, 8, 9, 10] {
            let tmp = TempDir::new("cfg-v11-mig");
            let path = tmp.path().join("config.toml");
            let untouched = format!(
                "config_version = {version}\n[sensitivity]\nwindow_ms = 900\nmin_velocity = 450.0\nmin_step_px = 2.0\nmin_reversals = 3\nmax_box_px = 6000.0\n"
            );
            fs::write(&path, &untouched).unwrap();
            let (cfg, created) = load_or_create(&path).unwrap();
            assert!(!created);
            assert_eq!(cfg.config_version, Some(13));
            assert_eq!(cfg.sensitivity.window_ms, 500);
            assert_eq!(cfg.sensitivity.min_velocity, 550.0);
            assert_eq!(cfg.sensitivity.min_step_px, 3.0);
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                untouched,
                "v{version} file must not be rewritten on load"
            );

            let custom_path = tmp.path().join("custom.toml");
            let custom = format!(
                "config_version = {version}\n[sensitivity]\nmin_velocity = 620.0\nmin_step_px = 4.5\n"
            );
            fs::write(&custom_path, &custom).unwrap();
            let (cfg_c, _) = load_or_create(&custom_path).unwrap();
            assert_eq!(cfg_c.sensitivity.min_velocity, 620.0);
            assert_eq!(cfg_c.sensitivity.min_step_px, 4.5);
            assert_eq!(fs::read_to_string(&custom_path).unwrap(), custom);
        }

        let explicit_v11 = parse(
            "config_version = 11\n[sensitivity]\nmin_velocity = 450.0\nmin_step_px = 2.0\n",
        )
        .unwrap();
        assert_eq!(explicit_v11.sensitivity.min_velocity, 450.0);
        assert_eq!(explicit_v11.sensitivity.min_step_px, 2.0);
        let rendered = render_toml(&explicit_v11);
        assert!(rendered.contains("config_version = 13"));
        assert!(rendered.contains("min_velocity = 450.0"));
        assert!(rendered.contains("min_step_px = 2.0"));
        assert_eq!(parse(&rendered).unwrap(), explicit_v11);
    }

    #[test]
    fn v13_faster_return_and_window_migrate_in_memory_without_clobbering_custom() {
        assert_eq!(CONFIG_VERSION, 13);
        assert_eq!(DEFAULT_HOLD_MS, 220);
        assert_eq!(DEFAULT_SHRINK_MS, 140);
        assert_eq!(Sensitivity::default().window_ms, 500);

        // Untouched v8-v11 (hold=550, shrink=240, window=900) -> 220 / 140 / 500 in memory.
        for version in [8u32, 9, 10, 11] {
            let tmp = TempDir::new("cfg-v13-mig-old");
            let path = tmp.path().join("config.toml");
            let text = format!(
                "config_version = {version}\nhold_ms = 550\nshrink_ms = 240\n[sensitivity]\nwindow_ms = 900\n"
            );
            fs::write(&path, &text).unwrap();
            let (cfg, created) = load_or_create(&path).unwrap();
            assert!(!created);
            assert_eq!(cfg.config_version, Some(13));
            assert_eq!(cfg.hold_ms, 220, "v{version} hold_ms 550 -> 220");
            assert_eq!(cfg.shrink_ms, 140, "v{version} shrink_ms 240 -> 140");
            assert_eq!(cfg.sensitivity.window_ms, 500, "v{version} window_ms 900 -> 500");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }

        // Untouched v12 (hold=550, shrink=180, window=900) -> 220 / 140 / 500 in memory.
        let tmp = TempDir::new("cfg-v13-mig-v12");
        let path = tmp.path().join("config.toml");
        let v12 = "config_version = 12\nhold_ms = 550\nshrink_ms = 180\n[sensitivity]\nwindow_ms = 900\n";
        fs::write(&path, v12).unwrap();
        let (cfg, _) = load_or_create(&path).unwrap();
        assert_eq!(cfg.config_version, Some(13));
        assert_eq!(cfg.hold_ms, 220);
        assert_eq!(cfg.shrink_ms, 140);
        assert_eq!(cfg.sensitivity.window_ms, 500);
        assert_eq!(fs::read_to_string(&path).unwrap(), v12);

        // Custom overrides on v8-v12 are preserved verbatim without rewriting disk.
        for version in [8u32, 9, 10, 11, 12] {
            let custom_path = tmp.path().join(format!("custom-v{version}.toml"));
            let custom = format!(
                "config_version = {version}\nhold_ms = 350\nshrink_ms = 200\n[sensitivity]\nwindow_ms = 650\n"
            );
            fs::write(&custom_path, &custom).unwrap();
            let (cfg_c, _) = load_or_create(&custom_path).unwrap();
            assert_eq!(cfg_c.hold_ms, 350);
            assert_eq!(cfg_c.shrink_ms, 200);
            assert_eq!(cfg_c.sensitivity.window_ms, 650);
            assert_eq!(fs::read_to_string(&custom_path).unwrap(), custom);
        }

        // Explicit v13 choices (even matching legacy defaults) round-trip verbatim.
        let explicit_v13 = parse(
            "config_version = 13\nhold_ms = 550\nshrink_ms = 240\n[sensitivity]\nwindow_ms = 900\n",
        )
        .unwrap();
        assert_eq!(explicit_v13.hold_ms, 550);
        assert_eq!(explicit_v13.shrink_ms, 240);
        assert_eq!(explicit_v13.sensitivity.window_ms, 900);
        let rendered = render_toml(&explicit_v13);
        assert!(rendered.contains("config_version = 13"));
        assert!(rendered.contains("hold_ms = 550"));
        assert!(rendered.contains("shrink_ms = 240"));
        assert!(rendered.contains("window_ms = 900"));
        assert_eq!(parse(&rendered).unwrap(), explicit_v13);
    }

    #[test]
    fn corrupt_binary_and_nul_config_errors_and_is_not_overwritten() {
        let tmp = TempDir::new("cfg-corrupt");
        let bad_utf8 = tmp.path().join("bad_utf8.toml");
        let bytes = [0xFFu8, 0xFE, 0x00, 0x80];
        fs::write(&bad_utf8, bytes).unwrap();
        let err = load_or_create(&bad_utf8).expect_err("invalid UTF-8 must error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&bad_utf8).unwrap(), bytes);

        let nul_toml = tmp.path().join("nul.toml");
        let nul_bytes = b"config_version = 4\0\nmax_scale = 2.0\n";
        fs::write(&nul_toml, nul_bytes).unwrap();
        let err = load_or_create(&nul_toml).expect_err("NUL-containing TOML must error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&nul_toml).unwrap(), nul_bytes);
    }
}
