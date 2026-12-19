//! Configuration: load / auto-generate `%APPDATA%\CursorPop\config.toml`.
//!
//! All parsing and file IO here is pure with respect to the OS — nothing in
//! this module touches the registry or global system state, and every
//! function takes an explicit path so tests can run in isolated temp dirs.

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const APP_DIR_NAME: &str = "CursorPop";
pub const CONFIG_FILE_NAME: &str = "config.toml";

pub const DEFAULT_MAX_SCALE: f32 = 3.5;
pub const DEFAULT_HOLD_MS: u32 = 450;

/// User-tunable settings. Unknown keys are ignored so forward-compatible
/// configs do not break older builds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Master switch. Toggled in memory by the tray "Pause / Resume" item.
    pub enabled: bool,
    /// Cursor size multiplier at the peak of the animation (1.0 = unchanged).
    pub max_scale: f32,
    /// How long the enlarged cursor stays at `max_scale` before shrinking.
    pub hold_ms: u32,
    /// "In-place shake" detector thresholds.
    pub sensitivity: Sensitivity,
    /// Executable names (leaf file name, case-insensitive) that never trigger.
    pub ignore_apps: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            max_scale: DEFAULT_MAX_SCALE,
            hold_ms: DEFAULT_HOLD_MS,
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
    /// Sliding window (`~350 ms`) in which reversals must happen.
    pub window_ms: u32,
    /// Minimum horizontal speed in raw pixels per second.
    pub min_velocity: f32,
    /// Minimum horizontal travel per sample bucket (filters jitter).
    pub min_step_px: f32,
    /// Number of direction reversals required (5 segments = 4 reversals).
    pub min_reversals: u32,
    /// Maximum width/height of the path bounding box ("in place", not a sweep).
    pub max_box_px: f32,
}

impl Default for Sensitivity {
    fn default() -> Self {
        Self {
            window_ms: 350,
            min_velocity: 900.0,
            min_step_px: 6.0,
            min_reversals: 4,
            max_box_px: 120.0,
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
        self.hold_ms = self.hold_ms.min(5000);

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
        }
        s.max_box_px = s.max_box_px.clamp(8.0, 4000.0);

        self.ignore_apps = self
            .ignore_apps
            .iter()
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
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

/// Parse a config from TOML text and sanitize it.
pub fn parse(text: &str) -> Result<Config, toml::de::Error> {
    let mut cfg: Config = toml::from_str(text)?;
    cfg.sanitize();
    Ok(cfg)
}

/// Load an existing config file. Never creates or modifies the file.
pub fn load(path: &Path) -> io::Result<Config> {
    let text = fs::read_to_string(path)?;
    parse(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Load `path`, or create it with documented defaults when missing.
///
/// Returns `(config, created)`. A malformed existing file returns an error
/// and is left untouched on disk.
pub fn load_or_create(path: &Path) -> io::Result<(Config, bool)> {
    if path.exists() {
        return load(path).map(|c| (c, false));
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
    let mut s = String::new();
    s.push_str("# CursorPop configuration\n");
    s.push_str("# Shake the mouse in place to temporarily enlarge the cursor.\n");
    s.push_str("# Edit, save, then choose \"Reload Config\" from the tray menu.\n\n");

    let _ = writeln!(s, "# Master switch (the tray menu can also pause/resume).");
    let _ = writeln!(s, "enabled = {}", cfg.enabled);
    s.push('\n');
    s.push_str("# Peak cursor size multiplier (1.0 - 8.0). 3.5 = 350% cursor.\n");
    let _ = writeln!(s, "max_scale = {}", fmt_f32(cfg.max_scale));
    s.push('\n');
    s.push_str("# How long the enlarged cursor is held before shrinking back (ms).\n");
    let _ = writeln!(s, "hold_ms = {}", cfg.hold_ms);
    s.push('\n');
    s.push_str("# Executable names that never trigger (case-insensitive).\n");
    let apps: Vec<String> = cfg
        .ignore_apps
        .iter()
        .map(|a| toml_string(a))
        .collect();
    let _ = writeln!(s, "ignore_apps = [{}]", apps.join(", "));
    s.push('\n');
    s.push_str("# Shake detector. All motion must fit inside `window_ms`.\n");
    s.push_str("[sensitivity]\n");
    s.push_str("# Sliding time window for the shake (ms).\n");
    let _ = writeln!(s, "window_ms = {}", cfg.sensitivity.window_ms);
    s.push_str("# Minimum horizontal speed (raw px/sec) to count as a shake.\n");
    let _ = writeln!(
        s,
        "min_velocity = {}",
        fmt_f32(cfg.sensitivity.min_velocity)
    );
    s.push_str("# Minimum horizontal travel per 10 ms sample bucket (px).\n");
    let _ = writeln!(s, "min_step_px = {}", fmt_f32(cfg.sensitivity.min_step_px));
    s.push_str("# Required number of X-axis direction reversals (4 = 5 swings).\n");
    let _ = writeln!(s, "min_reversals = {}", cfg.sensitivity.min_reversals);
    s.push_str("# Max width/height of the motion bounding box (px). Keeps it \"in place\".\n");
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
        assert!(c.enabled);
        assert_eq!(c.max_scale, 3.5);
        assert_eq!(c.hold_ms, 450);
        assert_eq!(
            c.ignore_apps,
            vec![
                "Adobe Premiere Pro.exe".to_string(),
                "VALORANT-Win64-Shipping.exe".to_string()
            ]
        );
        assert_eq!(c.sensitivity.window_ms, 350);
        assert_eq!(c.sensitivity.min_reversals, 4);
        assert!(c.sensitivity.min_velocity > 0.0);
        assert!(c.sensitivity.max_box_px > 0.0);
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
        assert!(text.contains("max_scale = 3.5"));
        assert!(text.contains("hold_ms = 450"));
        assert!(text.contains("Adobe Premiere Pro.exe"));
        assert!(text.contains("VALORANT-Win64-Shipping.exe"));
        assert!(text.contains("enabled = true"));
        assert!(text.contains("[sensitivity]"));

        // Second call must read, not recreate.
        let (cfg2, created2) = load_or_create(&path).expect("reload config");
        assert!(!created2);
        assert_eq!(cfg2, Config::default());
    }

    #[test]
    fn partial_config_fills_missing_fields_with_defaults() {
        let cfg = parse("max_scale = 5.0\nhold_ms = 800\n").unwrap();
        assert_eq!(cfg.max_scale, 5.0);
        assert_eq!(cfg.hold_ms, 800);
        assert!(cfg.enabled);
        assert_eq!(cfg.ignore_apps, Config::default().ignore_apps);
        assert_eq!(cfg.sensitivity, Sensitivity::default());
    }

    #[test]
    fn full_custom_config_round_trips_through_toml() {
        let mut cfg = Config::default();
        cfg.enabled = false;
        cfg.max_scale = 2.25;
        cfg.hold_ms = 600;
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
}
