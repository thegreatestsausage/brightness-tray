//! Config loading, validation and defaults. Pure Rust: serde + toml only.

use crate::schedule::{SchedulePoint, parse_hhmm};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub step: u8,
    pub debounce_ms: u64,
    pub hotkeys: HotkeysConfig,
    pub schedule: ScheduleConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeysConfig {
    pub brightness_up: Option<String>,
    pub brightness_down: Option<String>,
    pub toggle_schedule: Option<String>,
    pub media_brightness_keys: bool,
    pub presets: BTreeMap<String, u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseBehavior {
    UntilNextPoint,
    Indefinite,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleConfig {
    pub enabled: bool,
    pub transition_minutes: u16,
    pub pause_on_manual: PauseBehavior,
    pub points: Vec<SchedulePoint>,
    pub monitors: BTreeMap<String, Vec<SchedulePoint>>,
}

fn default_points() -> Vec<SchedulePoint> {
    vec![
        SchedulePoint { minutes: 7 * 60, brightness: 70 },
        SchedulePoint { minutes: 20 * 60, brightness: 40 },
        SchedulePoint { minutes: 23 * 60, brightness: 20 },
    ]
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            brightness_up: Some("Ctrl+Alt+Up".to_string()),
            brightness_down: Some("Ctrl+Alt+Down".to_string()),
            toggle_schedule: None,
            media_brightness_keys: true,
            presets: BTreeMap::new(),
        }
    }
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            transition_minutes: 30,
            pause_on_manual: PauseBehavior::UntilNextPoint,
            points: default_points(),
            monitors: BTreeMap::new(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            step: 10,
            debounce_ms: 80,
            hotkeys: HotkeysConfig::default(),
            schedule: ScheduleConfig::default(),
        }
    }
}

// Raw TOML shape. Conversion to the public structs does validation, clamping and
// the "empty string disables a hotkey" rule, keeping the public types plain.

#[derive(Deserialize)]
#[serde(default)]
struct RawConfig {
    step: u8,
    debounce_ms: u64,
    hotkeys: RawHotkeysConfig,
    schedule: RawScheduleConfig,
}

#[derive(Deserialize)]
#[serde(default)]
struct RawHotkeysConfig {
    brightness_up: Option<String>,
    brightness_down: Option<String>,
    toggle_schedule: Option<String>,
    media_brightness_keys: bool,
    presets: BTreeMap<String, u8>,
}

#[derive(Deserialize)]
#[serde(default)]
struct RawScheduleConfig {
    enabled: bool,
    transition_minutes: u16,
    pause_on_manual: String,
    points: Option<BTreeMap<String, u8>>,
    monitors: BTreeMap<String, BTreeMap<String, u8>>,
}

impl Default for RawConfig {
    fn default() -> Self {
        Self { step: 10, debounce_ms: 80, hotkeys: RawHotkeysConfig::default(), schedule: RawScheduleConfig::default() }
    }
}

impl Default for RawHotkeysConfig {
    fn default() -> Self {
        Self {
            brightness_up: None,
            brightness_down: None,
            toggle_schedule: None,
            media_brightness_keys: true,
            presets: BTreeMap::new(),
        }
    }
}

impl Default for RawScheduleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            transition_minutes: 30,
            pause_on_manual: "until_next_point".to_string(),
            points: None,
            monitors: BTreeMap::new(),
        }
    }
}

fn points_from_map(map: &BTreeMap<String, u8>) -> Result<Vec<SchedulePoint>, String> {
    let mut seen = BTreeSet::new();
    let mut points = Vec::with_capacity(map.len());
    for (time, brightness) in map {
        if *brightness > 100 {
            return Err(format!("brightness {brightness} at '{time}' exceeds 100"));
        }
        let minutes = parse_hhmm(time)?;
        if !seen.insert(minutes) {
            return Err(format!("duplicate schedule time '{time}'"));
        }
        points.push(SchedulePoint { minutes, brightness: *brightness });
    }
    points.sort_by_key(|point| point.minutes);
    Ok(points)
}

fn enabled_hotkey(value: Option<String>, default: &str) -> Option<String> {
    match value {
        None => Some(default.to_string()),
        Some(text) if text.trim().is_empty() => None,
        Some(text) => Some(text),
    }
}

pub fn default_config_toml() -> &'static str {
    r#"# brightness-tray configuration
# Every option below is commented out. Uncomment and edit only what you need.

# Percent points changed per hotkey press (1..=50, default 10)
# step = 10

# Debounce for held hotkeys in milliseconds (10..=2000, default 80)
# debounce_ms = 80

[hotkeys]
# Increase / decrease brightness; set to "" to disable the default binding
# brightness_up = "Ctrl+Alt+Up"
# brightness_down = "Ctrl+Alt+Down"
# Optional hotkey that toggles the schedule; "" (or omitted) disables it
# toggle_schedule = ""
# React to keyboard hardware brightness keys (Fn+F1 / Fn+F2), default true
# media_brightness_keys = true

# Custom brightness presets: "HOTKEY" = brightness (0..=100)
#[hotkeys.presets]
#"Ctrl+Alt+1" = 100
#"Ctrl+Alt+2" = 50

[schedule]
# Enable the time-based brightness schedule, default false
# enabled = false
# Minutes of smooth transition before each point (0..=720, default 30)
# transition_minutes = 30
# Manual change behaviour: "until_next_point" | "indefinite" | "none"
# pause_on_manual = "until_next_point"

# Global schedule: "HH:MM" = brightness (0..=100)
#[schedule.points]
#"07:00" = 70
#"20:00" = 40
#"23:00" = 20

# Per-monitor overrides by index or by monitor name, same "HH:MM" = brightness
#[schedule.monitors."0"]
#"07:00" = 80
#"20:00" = 50

#[schedule.monitors."Dell U2723QE"]
#"09:00" = 60
"#
}

pub fn parse_config(input: &str) -> Result<Config, String> {
    let raw: RawConfig = toml::from_str(input).map_err(|e| format!("invalid config TOML: {e}"))?;

    if let Some((key, value)) = raw.hotkeys.presets.iter().find(|(_, value)| **value > 100) {
        return Err(format!("preset '{key}' brightness {value} exceeds 100"));
    }

    let pause_on_manual = match raw.schedule.pause_on_manual.as_str() {
        "until_next_point" => PauseBehavior::UntilNextPoint,
        "indefinite" => PauseBehavior::Indefinite,
        "none" => PauseBehavior::None,
        other => return Err(format!(
            "invalid pause_on_manual '{other}': expected 'until_next_point', 'indefinite' or 'none'"
        )),
    };

    let mut monitors = BTreeMap::new();
    for (name, points) in raw.schedule.monitors {
        monitors.insert(name, points_from_map(&points)?);
    }

    Ok(Config {
        step: raw.step.clamp(1, 50),
        debounce_ms: raw.debounce_ms.clamp(10, 2000),
        hotkeys: HotkeysConfig {
            brightness_up: enabled_hotkey(raw.hotkeys.brightness_up, "Ctrl+Alt+Up"),
            brightness_down: enabled_hotkey(raw.hotkeys.brightness_down, "Ctrl+Alt+Down"),
            toggle_schedule: raw.hotkeys.toggle_schedule.filter(|s| !s.trim().is_empty()),
            media_brightness_keys: raw.hotkeys.media_brightness_keys,
            presets: raw.hotkeys.presets,
        },
        schedule: ScheduleConfig {
            enabled: raw.schedule.enabled,
            transition_minutes: raw.schedule.transition_minutes.min(720),
            pause_on_manual,
            points: match raw.schedule.points {
                Some(map) => points_from_map(&map)?,
                None => default_points(),
            },
            monitors,
        },
    })
}

pub fn config_path() -> PathBuf {
    crate::log::app_data_dir().join("config.toml")
}

pub fn ensure_default_config_exists(path: &Path) -> Result<bool, String> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create config directory '{}': {e}", parent.display()))?;
    }
    std::fs::write(path, default_config_toml())
        .map_err(|e| format!("failed to write default config '{}': {e}", path.display()))?;
    Ok(true)
}

pub fn load_config_or_fallback(path: &Path, fallback: Option<&Config>) -> (Config, Option<String>) {
    let fallback = fallback.cloned().unwrap_or_default();
    let input = match std::fs::read_to_string(path) {
        Ok(input) => input,
        Err(e) => {
            return (fallback, Some(format!("failed to read config '{}': {e}", path.display())));
        }
    };
    match parse_config(&input) {
        Ok(config) => (config, None),
        Err(e) => (fallback, Some(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn unique_path(name: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("brightness-tray-{name}-{}-{n}.toml", std::process::id()))
    }

    #[test]
    fn empty_and_template_parse_to_defaults() {
        assert_eq!(parse_config("").unwrap(), Config::default());
        assert_eq!(parse_config(default_config_toml()).unwrap(), Config::default());
        let partial = parse_config("[schedule]\nenabled = true\n").unwrap();
        assert_eq!(partial.schedule.points, Config::default().schedule.points);
    }

    #[test]
    fn full_custom_config() {
        let input = r#"
step = 25
debounce_ms = 120

[hotkeys]
brightness_up = "Ctrl+Alt+PageUp"
brightness_down = ""
toggle_schedule = "F13"
media_brightness_keys = false

[hotkeys.presets]
"Ctrl+Alt+1" = 100
"Ctrl+Alt+2" = 35

[schedule]
enabled = true
transition_minutes = 45
pause_on_manual = "indefinite"

[schedule.points]
"07:30" = 80
"20:00" = 40

[schedule.monitors."0"]
"07:30" = 90
"20:00" = 50

[schedule.monitors."Dell U2723QE"]
"09:00" = 60
"#;
        let cfg = parse_config(input).unwrap();
        assert_eq!(cfg.step, 25);
        assert_eq!(cfg.debounce_ms, 120);
        assert_eq!(cfg.hotkeys.brightness_up.as_deref(), Some("Ctrl+Alt+PageUp"));
        assert_eq!(cfg.hotkeys.brightness_down, None);
        assert_eq!(cfg.hotkeys.toggle_schedule.as_deref(), Some("F13"));
        assert!(!cfg.hotkeys.media_brightness_keys);
        assert_eq!(cfg.hotkeys.presets.get("Ctrl+Alt+1"), Some(&100));
        assert_eq!(cfg.hotkeys.presets.get("Ctrl+Alt+2"), Some(&35));
        assert!(cfg.schedule.enabled);
        assert_eq!(cfg.schedule.transition_minutes, 45);
        assert_eq!(cfg.schedule.pause_on_manual, PauseBehavior::Indefinite);
        assert_eq!(cfg.schedule.points.len(), 2);
        assert_eq!(cfg.schedule.points[0].minutes, 7 * 60 + 30);
        assert_eq!(cfg.schedule.points[0].brightness, 80);
        assert_eq!(cfg.schedule.monitors["0"][0].brightness, 90);
        assert_eq!(cfg.schedule.monitors["Dell U2723QE"][0].minutes, 9 * 60);
    }

    #[test]
    fn empty_hotkey_disables_default() {
        let cfg = parse_config("[hotkeys]\nbrightness_up = \"\"\nbrightness_down = \"\"\n").unwrap();
        assert_eq!(cfg.hotkeys.brightness_up, None);
        assert_eq!(cfg.hotkeys.brightness_down, None);
        let partial = parse_config("[hotkeys]\nbrightness_down = \"\"\n").unwrap();
        assert_eq!(partial.hotkeys.brightness_up.as_deref(), Some("Ctrl+Alt+Up"));
        assert_eq!(partial.hotkeys.brightness_down, None);
    }

    #[test]
    fn validation_errors() {
        assert!(parse_config("[hotkeys.presets]\n\"Ctrl+Alt+1\" = 101\n").is_err());
        assert!(parse_config("[schedule.points]\n\"07:00\" = 101\n").is_err());
        assert!(parse_config("[schedule.points]\n\"25:99\" = 50\n").is_err());
        assert!(parse_config("[schedule.points]\n\"7:00\" = 50\n\"07:00\" = 60\n").is_err());
        assert!(parse_config("this is not toml").is_err());
        assert!(parse_config("[schedule]\npause_on_manual = \"bogus\"\n").is_err());
    }

    #[test]
    fn clamps_numeric_ranges() {
        let cfg = parse_config("step = 0\ndebounce_ms = 1\n[schedule]\ntransition_minutes = 9999\n").unwrap();
        assert_eq!(cfg.step, 1);
        assert_eq!(cfg.debounce_ms, 10);
        assert_eq!(cfg.schedule.transition_minutes, 720);
    }

    #[test]
    fn load_falls_back_and_ensures_default() {
        let path = unique_path("load");
        std::fs::write(&path, "[schedule]\npause_on_manual = \"bad\"\n").unwrap();
        let fallback = Config { step: 17, ..Config::default() };
        let (loaded, err) = load_config_or_fallback(&path, Some(&fallback));
        assert_eq!(loaded, fallback);
        assert!(err.is_some());
        std::fs::remove_file(&path).unwrap();

        let (loaded, err) = load_config_or_fallback(&path, None);
        assert_eq!(loaded, Config::default());
        assert!(err.is_some());

        let new_path = unique_path("ensure");
        assert!(ensure_default_config_exists(&new_path).unwrap());
        assert!(!ensure_default_config_exists(&new_path).unwrap());
        assert_eq!(std::fs::read_to_string(&new_path).unwrap(), default_config_toml());
        assert_eq!(load_config_or_fallback(&new_path, None).0, Config::default());
        std::fs::remove_file(&new_path).unwrap();
    }
}
