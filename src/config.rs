//! JSON configuration persistence compatible with existing `data/config.json`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::constants::{DEFAULT_VISIBLE_COLUMNS, MIN_ENTRIES};
use crate::paths::{default_stats_dir, existing_data_path, migrate_legacy_file};

fn default_min_entries() -> u32 {
    MIN_ENTRIES
}

fn default_refresh_interval() -> u32 {
    2
}

fn default_true() -> bool {
    true
}

fn default_autoplay_max_dry_runs() -> u32 {
    3
}

fn default_autoplay_audio_volume() -> f32 {
    0.45
}

fn default_autoplay_rotation_deadline_secs() -> u32 {
    5
}

fn default_mouse_dpi() -> u32 {
    800
}

fn default_visible_columns() -> Option<Vec<String>> {
    Some(
        DEFAULT_VISIBLE_COLUMNS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    )
}

fn deserialize_mouse_dpi<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let parsed = match val {
        Some(Value::Number(n)) => n.as_u64().map(|v| v as u32).unwrap_or(800),
        Some(Value::String(s)) => s.trim().parse::<u32>().unwrap_or(800),
        _ => 800,
    };
    Ok(parsed.clamp(100, 32_000))
}

fn deserialize_autoplay_max_dry_runs<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let parsed = match val {
        Some(Value::Number(n)) => n.as_u64().map(|v| v as u32).unwrap_or(3),
        Some(Value::String(s)) => s.trim().parse::<u32>().unwrap_or(3),
        _ => 3,
    };
    Ok(parsed.clamp(1, 10))
}

fn deserialize_autoplay_audio_volume<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let parsed = match val {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .map(|v| v as f32)
            .unwrap_or_else(default_autoplay_audio_volume),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or_else(default_autoplay_audio_volume),
        _ => default_autoplay_audio_volume(),
    };
    Ok(parsed.clamp(0.0, 1.0))
}

fn deserialize_autoplay_rotation_deadline_secs<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let parsed = match val {
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|v| v.min(u32::MAX as u64) as u32)
            .unwrap_or_else(default_autoplay_rotation_deadline_secs),
        Some(Value::String(s)) => s
            .trim()
            .parse::<u32>()
            .unwrap_or_else(|_| default_autoplay_rotation_deadline_secs()),
        _ => default_autoplay_rotation_deadline_secs(),
    };
    Ok(parsed.min(30))
}

/// Autoplay rotation strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AutoplayMode {
    /// Smart Rank-Climb Assistant: stay when a follow-up still has strong Potential,
    /// and auto-rotate after `autoplay_max_dry_runs` non-PB runs or once Potential drops.
    #[default]
    SmartRotate,
    /// Classic sweep: immediately launch the next row after every local score CSV.
    EveryRun,
}

impl AutoplayMode {
    pub fn label(self) -> &'static str {
        match self {
            AutoplayMode::SmartRotate => "Smart Rotate",
            AutoplayMode::EveryRun => "Every Run",
        }
    }
}

fn deserialize_u32_flexible<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(match val {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .map(|v| v.min(u32::MAX as u64) as u32)
            .unwrap_or(MIN_ENTRIES),
        Some(Value::String(s)) => s.trim().parse::<u32>().unwrap_or(MIN_ENTRIES),
        _ => MIN_ENTRIES,
    })
}

fn deserialize_refresh_interval<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let parsed = match val {
        Some(Value::Number(n)) => n.as_u64().map(|v| v as u32).unwrap_or(2),
        Some(Value::String(s)) => s.trim().parse::<u32>().unwrap_or(2),
        _ => 2,
    };
    Ok(parsed.max(1))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub username: String,

    #[serde(default)]
    pub stats_dir: String,

    #[serde(default = "default_min_entries", deserialize_with = "deserialize_u32_flexible")]
    pub min_entries: u32,

    #[serde(default)]
    pub auto_refresh: bool,

    #[serde(default)]
    pub auto_refresh_github_only: bool,

    #[serde(default = "default_refresh_interval", deserialize_with = "deserialize_refresh_interval")]
    pub refresh_interval: u32,

    #[serde(default = "default_true")]
    pub always_show_total_points: bool,

    #[serde(default)]
    pub auto_fit_columns: bool,

    #[serde(default)]
    pub autoplay_mode: AutoplayMode,

    #[serde(
        default = "default_autoplay_max_dry_runs",
        deserialize_with = "deserialize_autoplay_max_dry_runs"
    )]
    pub autoplay_max_dry_runs: u32,

    /// Play subtle non-intrusive audio cues for Autoplay Stay / Syncing / Rotate events
    /// so minimized fullscreen sessions don't leave you guessing on the post-run screen.
    #[serde(default = "default_true")]
    pub autoplay_audio_cues: bool,

    /// Output gain (`0.0..=1.0`) for Autoplay audio cues.
    #[serde(
        default = "default_autoplay_audio_volume",
        deserialize_with = "deserialize_autoplay_audio_volume"
    )]
    pub autoplay_audio_volume: f32,

    /// Max seconds after a PB CSV lands that Autoplay is allowed to auto-rotate KovaaK's;
    /// slower API responses still update SQLite quietly without yanking you mid-run (`0` = off).
    #[serde(
        default = "default_autoplay_rotation_deadline_secs",
        deserialize_with = "deserialize_autoplay_rotation_deadline_secs"
    )]
    pub autoplay_rotation_deadline_secs: u32,

    #[serde(default = "default_visible_columns")]
    pub visible_columns: Option<Vec<String>>,

    #[serde(default)]
    pub column_widths: HashMap<String, f32>,

    #[serde(default)]
    pub hidden_scenarios: Vec<String>,

    #[serde(default)]
    pub last_etags: HashMap<String, String>,

    #[serde(default)]
    pub steam_id: Option<String>,

    #[serde(
        default = "default_mouse_dpi",
        deserialize_with = "deserialize_mouse_dpi"
    )]
    pub mouse_dpi: u32,

    #[serde(default)]
    pub active_benchmark: Option<String>,

    #[serde(default)]
    pub active_benchmark_difficulty: Option<String>,

    /// Automatically tune empirical Climb Score parameters (Stage-1 LOO on catalog refresh and
    /// CV-guarded Stage-2 capture/overhead every 10 local runs) without altering strategy presets.
    #[serde(default = "default_true")]
    pub auto_tune_potential: bool,

    /// Preserves any unrecognized keys when round-tripping config.json.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            username: String::new(),
            stats_dir: default_stats_dir(),
            min_entries: MIN_ENTRIES,
            auto_refresh: false,
            auto_refresh_github_only: false,
            refresh_interval: 2,
            always_show_total_points: true,
            auto_fit_columns: false,
            autoplay_mode: AutoplayMode::default(),
            autoplay_max_dry_runs: default_autoplay_max_dry_runs(),
            autoplay_audio_cues: true,
            autoplay_audio_volume: default_autoplay_audio_volume(),
            autoplay_rotation_deadline_secs: default_autoplay_rotation_deadline_secs(),
            visible_columns: default_visible_columns(),
            column_widths: HashMap::new(),
            hidden_scenarios: Vec::new(),
            last_etags: HashMap::new(),
            steam_id: None,
            mouse_dpi: default_mouse_dpi(),
            active_benchmark: None,
            active_benchmark_difficulty: None,
            auto_tune_potential: true,
            extra: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    pub fn effective_stats_dir(&self) -> String {
        if self.stats_dir.trim().is_empty() {
            default_stats_dir()
        } else {
            self.stats_dir.clone()
        }
    }

    pub fn hidden_set(&self) -> HashSet<String> {
        self.hidden_scenarios.iter().cloned().collect()
    }
}

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: AppConfig,
    pub path: PathBuf,
    /// Present only if an older config.json still contained a plaintext `"password"` key.
    pub legacy_password: Option<String>,
}

fn read_config_file(path: &Path) -> Option<(AppConfig, Option<String>)> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            log::warn!("Could not load config: {err}");
            return None;
        }
    };
    let mut value: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            log::warn!("Could not load config: {err}");
            return None;
        }
    };
    let Some(map) = value.as_object_mut() else {
        log::warn!("Could not load config: expected a JSON object");
        return None;
    };
    let legacy_password = map
        .remove("password")
        .and_then(|v| v.as_str().map(str::to_string))
        .filter(|s| !s.is_empty());

    match serde_json::from_value::<AppConfig>(value) {
        Ok(mut cfg) => {
            cfg.extra.remove("password");
            if cfg.stats_dir.trim().is_empty() {
                cfg.stats_dir = default_stats_dir();
            }
            Some((cfg, legacy_password))
        }
        Err(err) => {
            log::warn!("Could not parse config: {err}");
            None
        }
    }
}

/// Load `data_dir/config.json`, migrating a legacy sibling config if needed.
pub fn load_config(data_dir: &Path) -> LoadedConfig {
    let preferred = data_dir.join("config.json");
    let source = existing_data_path(&preferred);
    let mut active_path = preferred.clone();

    let Some((cfg, legacy_password)) = read_config_file(&source) else {
        if source != preferred && source.symlink_metadata().is_err()
            && let Some((cfg2, legacy2)) = read_config_file(&preferred)
        {
            return LoadedConfig {
                config: cfg2,
                path: preferred,
                legacy_password: legacy2,
            };
        }
        return LoadedConfig {
            config: AppConfig::default(),
            path: preferred,
            legacy_password: None,
        };
    };

    if source != preferred {
        match migrate_legacy_file(&source, &preferred) {
            Ok(_) => {
                if let Some((migrated_cfg, migrated_pw)) = read_config_file(&preferred) {
                    return LoadedConfig {
                        config: migrated_cfg,
                        path: preferred,
                        legacy_password: migrated_pw,
                    };
                }
            }
            Err(err) => {
                log::warn!("Could not move config to data directory: {err}");
                active_path = source;
            }
        }
    }

    LoadedConfig {
        config: cfg,
        path: active_path,
        legacy_password,
    }
}

/// Atomically persist `config` without ever writing a `"password"` field.
pub fn save_config(path: &Path, config: &AppConfig) -> io::Result<()> {
    let mut clean = config.clone();
    clean.extra.remove("password");

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    let tmp = parent.join(format!(".{base}.{}.tmp", std::process::id()));

    let serialized = serde_json::to_string_pretty(&clean)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(serialized.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    if let Err(err) = replace_file(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) => {
            if dst.exists() {
                let _ = fs::remove_file(dst);
            }
            fs::rename(src, dst)
        }
        #[cfg(not(windows))]
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_visible_columns_fit_without_scroll_while_explicit_null_shows_all() {
        let def = AppConfig::default();
        let cols = def
            .visible_columns
            .as_ref()
            .expect("fresh config should default to curated visible columns");
        assert_eq!(cols.len(), DEFAULT_VISIBLE_COLUMNS.len());
        assert!(cols.iter().any(|c| c == "Potential"));
        assert!(cols.iter().any(|c| c == "Top Friend"));

        // Missing key uses curated defaults; explicit `null` preserves Show All (`None`).
        let from_missing: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(from_missing.visible_columns.as_ref().map(Vec::len), Some(DEFAULT_VISIBLE_COLUMNS.len()));
        let from_null: AppConfig = serde_json::from_str(r#"{"visible_columns": null}"#).unwrap();
        assert!(from_null.visible_columns.is_none());
    }
}
