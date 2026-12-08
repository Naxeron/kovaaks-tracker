//! Headless CI scenario dataset fetcher, sharded accurate-count merger, and GitHub prerelease publisher.
//!
//! Replaces the legacy Python `scripts/fetch_scenarios.py` and `scripts/publish_scenarios.py`
//! pipeline while sharing the Rust HTTP/2 client and rolling-window `RequestPacer` with the
//! desktop application.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeDelta, Utc};
use flate2::read::GzDecoder;
use flate2::{Compression, GzBuilder};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::constants::{API_FETCH_WORKERS, GITHUB_DATA_TAG, MAX_HISTORY_POINTS};
use crate::http::{
    ApiError, CompactTopMeta, api_request_with_retry, build_http_client,
    get_accurate_entry_count_and_meta_from_url, get_accurate_entry_count_from_url,
    json_value_to_display_string,
};

pub const RELEASE_TAG: &str = GITHUB_DATA_TAG;
pub const SCENARIOS_ASSET: &str = "scenarios.json.gz";
pub const HISTORY_ASSET: &str = "scenarios_history.json.gz";
pub const ASSET_NAMES: [&str; 2] = [SCENARIOS_ASSET, HISTORY_ASSET];

/// Migration-only seed commit SHA; used only when the `scenario-data` prerelease does not yet exist.
pub const LEGACY_SEED_REF: &str = "bea7dcdcd815850d0441753bdfb184cd5cb63f7e";
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
pub const GH_TIMEOUT: Duration = Duration::from_secs(180);
pub const SHARD_BATCH_SIZE: usize = 200;
pub const SHARD_PROGRESS_INTERVAL: usize = 500;
/// Minimum raw `/scenario/popular` `counts.entries` to request `max=100` (extracting compact
/// Top-100 `cm/360` quantiles + score anchors) instead of `max=1`. Set to `500` (half of the
/// default `1000` tracker floor) so even occasionally under-counted popular scenarios get coverage.
pub const TOP_META_MIN_RAW_ENTRIES: i64 = 500;

const POPULAR_URL: &str = "https://kovaaks.com/webapp-backend/scenario/popular";
const GLOBAL_COUNT_URL: &str = "https://kovaaks.com/webapp-backend/leaderboard/scores/global";
const RELEASE_NOTES: &str = "Automatically refreshed scenario datasets. Assets are replaced in place to avoid growing Git history.";

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
pub enum PublishError {
    Io {
        context: String,
        source: std::io::Error,
    },
    InvalidData(String),
    InvalidArg(String),
    HttpStatus {
        status: u16,
        url: String,
        message: String,
    },
    Network(String),
    Command(String),
    Runtime(String),
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::InvalidData(msg)
            | Self::InvalidArg(msg)
            | Self::Network(msg)
            | Self::Command(msg)
            | Self::Runtime(msg) => f.write_str(msg),
            Self::HttpStatus {
                status,
                url,
                message,
            } => write!(f, "HTTP {status} for {url}: {message}"),
        }
    }
}

impl std::error::Error for PublishError {}

impl From<ApiError> for PublishError {
    fn from(err: ApiError) -> Self {
        match err {
            ApiError::HttpStatus { status, message } => Self::HttpStatus {
                status,
                url: String::new(),
                message,
            },
            ApiError::Transport(msg) => Self::Network(msg),
            ApiError::Parse(msg) => Self::InvalidData(msg),
            ApiError::Cancelled | ApiError::Database(_) => Self::Runtime(err.to_string()),
        }
    }
}

fn io_err(context: impl Into<String>, source: std::io::Error) -> PublishError {
    PublishError::Io {
        context: context.into(),
        source,
    }
}

/// Convert a JSON value into an integer (matching Python's `safe_int` without accepting booleans).
pub fn safe_i64(val: Option<&Value>, default: i64) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

/// Return the canonical string `leaderboardId` if the item carries a truthy ID.
pub fn truthy_leaderboard_id(item: &Value) -> Option<String> {
    let val = item.get("leaderboardId")?;
    match val {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => {
            let nonzero = n
                .as_i64()
                .map(|i| i != 0)
                .or_else(|| n.as_u64().map(|u| u != 0))
                .or_else(|| n.as_f64().map(|f| f.is_finite() && f != 0.0))
                .unwrap_or(false);
            nonzero.then(|| json_value_to_display_string(Some(val)))
        }
        _ => None,
    }
}

/// Apply an accurate global entry count to a scenario JSON object with safe fallback.
pub fn apply_accurate_count(
    item: &mut Value,
    accurate_count: Option<i64>,
    existing_scenarios: Option<&BTreeMap<String, Value>>,
) {
    let mut resolved = accurate_count;
    if resolved.is_none()
        && let (Some(existing), Some(lid)) = (existing_scenarios, truthy_leaderboard_id(item))
        && let Some(old_item) = existing.get(&lid)
    {
        let old_entries = old_item
            .get("counts")
            .and_then(|c| c.as_object())
            .and_then(|c| c.get("entries"));
        resolved = Some(safe_i64(old_entries, 0));
    }
    let count = resolved.unwrap_or(0);

    if let Some(obj) = item.as_object_mut() {
        let counts_entry = obj
            .entry("counts".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !counts_entry.is_object() {
            *counts_entry = Value::Object(Map::new());
        }
        if let Some(counts) = counts_entry.as_object_mut() {
            counts.insert("entries".to_string(), Value::from(count));
        }

        if let Some(scenario_counts) = obj
            .get_mut("scenario")
            .and_then(|s| s.as_object_mut())
            .and_then(|s| s.get_mut("counts"))
            .and_then(|c| c.as_object_mut())
        {
            scenario_counts.insert("entries".to_string(), Value::from(count));
        }
    }
}

/// Attach compact Top-100 telemetry (`topMeta`) to a scenario JSON object, falling back to any
/// previously published `topMeta` if the current fetch did not return fresh telemetry.
pub fn apply_top_meta(
    item: &mut Value,
    top_meta: Option<&CompactTopMeta>,
    existing_scenarios: Option<&BTreeMap<String, Value>>,
) {
    let lid = truthy_leaderboard_id(item);
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    if let Some(meta) = top_meta
        && meta.is_useful()
        && let Ok(val) = serde_json::to_value(meta)
    {
        obj.insert("topMeta".to_string(), val);
        return;
    }
    if !obj.contains_key("topMeta")
        && let (Some(existing), Some(lid)) = (existing_scenarios, lid)
        && let Some(old_meta) = existing.get(&lid).and_then(|old| old.get("topMeta"))
        && old_meta.is_object()
    {
        obj.insert("topMeta".to_string(), old_meta.clone());
    }
}

fn raw_popular_entries(item: &Value) -> i64 {
    safe_i64(
        item.get("counts")
            .and_then(|c| c.as_object())
            .and_then(|c| c.get("entries")),
        0,
    )
}

// ---------------------------------------------------------------------------
// Deterministic atomic gzip-JSON I/O
// ---------------------------------------------------------------------------

/// Decompress gzip bytes strictly, draining to EOF so truncated streams or CRC mismatches fail.
pub fn decompress_gzip_bytes(bytes: &[u8]) -> Result<Vec<u8>, PublishError> {
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| io_err("Failed to decompress gzip payload", e))?;
    Ok(out)
}

/// Compress bytes into a deterministic gzip payload (no filename header, mtime = 0).
pub fn compress_gzip_deterministic(raw: &[u8]) -> Result<Vec<u8>, PublishError> {
    let mut encoder = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::default());
    encoder
        .write_all(raw)
        .map_err(|e| io_err("Failed to gzip-compress payload", e))?;
    encoder
        .finish()
        .map_err(|e| io_err("Failed to finalize gzip payload", e))
}

/// Read and parse a gzipped JSON file.
pub fn read_gzip_json(path: &Path) -> Result<Value, PublishError> {
    let raw = fs::read(path).map_err(|e| io_err(format!("Failed reading {}", path.display()), e))?;
    let decompressed = decompress_gzip_bytes(&raw)?;
    serde_json::from_slice(&decompressed)
        .map_err(|e| PublishError::InvalidData(format!("Invalid JSON in {}: {e}", path.display())))
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            let _ = fs::remove_file(p);
        }
    }
}

struct TempDirGuard {
    path: Option<PathBuf>,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            let _ = fs::remove_dir_all(p);
        }
    }
}

/// Atomically write deterministic compressed JSON unless its logical JSON content is unchanged.
pub fn write_gzip_json(path: &Path, data: &Value) -> Result<bool, PublishError> {
    write_gzip_json_with_rename(path, data, |src, dst| fs::rename(src, dst))
}

pub(crate) fn write_gzip_json_with_rename<R>(
    path: &Path,
    data: &Value,
    rename_fn: R,
) -> Result<bool, PublishError>
where
    R: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    let serialized = serde_json::to_vec(data)
        .map_err(|e| PublishError::InvalidData(format!("Failed serializing JSON: {e}")))?;

    if path.exists() {
        // Corrupt existing files must fail instead of being silently overwritten.
        let existing = read_gzip_json(path)?;
        if existing == *data {
            return Ok(false);
        }
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| io_err(format!("Failed creating directory {}", parent.display()), e))?;
    }

    let compressed = compress_gzip_deterministic(&serialized)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dataset.json.gz");
    let pid = std::process::id();

    let (tmp_path, mut tmp_file) = loop {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.{pid}.{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(io_err(
                    format!("Failed creating temporary file {}", candidate.display()),
                    err,
                ));
            }
        }
    };

    let mut guard = TempFileGuard::new(tmp_path.clone());
    tmp_file
        .write_all(&compressed)
        .and_then(|_| tmp_file.flush())
        .map_err(|e| io_err(format!("Failed writing {}", tmp_path.display()), e))?;
    drop(tmp_file);

    rename_fn(&tmp_path, path).map_err(|e| {
        io_err(
            format!(
                "Failed replacing {} with {}",
                path.display(),
                tmp_path.display()
            ),
            e,
        )
    })?;
    guard.disarm();
    Ok(true)
}

// ---------------------------------------------------------------------------
// Scenario & history loading, validation, merging, and pruning
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistoryDataset {
    pub timestamps: Vec<String>,
    pub history: BTreeMap<String, Vec<Option<i64>>>,
}

impl HistoryDataset {
    pub fn to_value(&self) -> Value {
        let mut hist_obj = Map::new();
        for (lid, counts) in &self.history {
            let arr = counts
                .iter()
                .map(|c| match c {
                    Some(v) => Value::from(*v),
                    None => Value::Null,
                })
                .collect();
            hist_obj.insert(lid.clone(), Value::Array(arr));
        }
        let ts_arr = self
            .timestamps
            .iter()
            .map(|t| Value::String(t.clone()))
            .collect();
        let mut root = Map::new();
        root.insert("history".to_string(), Value::Object(hist_obj));
        root.insert("timestamps".to_string(), Value::Array(ts_arr));
        Value::Object(root)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShardPayload {
    pub shard_index: usize,
    pub shard_count: usize,
    pub counts: BTreeMap<String, Option<i64>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub top_meta: BTreeMap<String, CompactTopMeta>,
}

/// Parse an ISO-8601 timestamp string into a UTC naive datetime (matching Python's `fromisoformat`).
pub fn parse_iso_utc_naive(stamp: &str) -> Option<NaiveDateTime> {
    let trimmed = stamp.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc).naive_utc());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M%:z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(trimmed, fmt) {
            return Some(dt.with_timezone(&Utc).naive_utc());
        }
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(ndt);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0);
    }
    None
}

/// Format a UTC naive datetime identically to Python's `datetime.isoformat()`.
pub fn format_iso_naive(dt: NaiveDateTime) -> String {
    let nanos = dt.and_utc().timestamp_subsec_nanos();
    if nanos == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        dt.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

/// Load scenario data, aborting on unreadable or malformed existing files.
pub fn load_scenarios(path: &Path) -> Result<BTreeMap<String, Value>, PublishError> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let data = read_gzip_json(path)?;
    let Some(items) = data.as_array() else {
        return Err(PublishError::InvalidData(format!(
            "Invalid scenario dataset: {}",
            path.display()
        )));
    };
    let mut existing = BTreeMap::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(PublishError::InvalidData(format!(
                "Invalid scenario dataset: {}",
                path.display()
            )));
        };
        if let Some(counts) = obj.get("counts")
            && !counts.is_object()
        {
            return Err(PublishError::InvalidData(format!(
                "Invalid scenario dataset: {}",
                path.display()
            )));
        }
        if let Some(lid) = truthy_leaderboard_id(item) {
            existing.insert(lid, item.clone());
        }
    }
    log::info!(
        "Loaded {} existing scenarios from {}",
        existing.len(),
        path.display()
    );
    Ok(existing)
}

/// Load history before modifying either output, preserving corrupt sources.
pub fn load_history(path: &Path) -> Result<HistoryDataset, PublishError> {
    if !path.exists() {
        return Ok(HistoryDataset::default());
    }
    let data = read_gzip_json(path)?;
    let Some(obj) = data.as_object() else {
        return Err(PublishError::InvalidData(format!(
            "Invalid history dataset: {}",
            path.display()
        )));
    };
    let Some(raw_timestamps) = obj.get("timestamps").and_then(|v| v.as_array()) else {
        return Err(PublishError::InvalidData(format!(
            "Invalid history dataset: {}",
            path.display()
        )));
    };
    let Some(raw_history) = obj.get("history").and_then(|v| v.as_object()) else {
        return Err(PublishError::InvalidData(format!(
            "Invalid history dataset: {}",
            path.display()
        )));
    };

    let mut timestamps = Vec::with_capacity(raw_timestamps.len());
    for ts in raw_timestamps {
        let Some(s) = ts.as_str() else {
            return Err(PublishError::InvalidData(format!(
                "Invalid history dataset: {}",
                path.display()
            )));
        };
        if parse_iso_utc_naive(s).is_none() {
            return Err(PublishError::InvalidData(format!(
                "Invalid history timestamp in {}: {s}",
                path.display()
            )));
        }
        timestamps.push(s.to_string());
    }

    let mut history = BTreeMap::new();
    for (lid, raw_counts) in raw_history {
        let Some(arr) = raw_counts.as_array() else {
            return Err(PublishError::InvalidData(format!(
                "Invalid history dataset: {}",
                path.display()
            )));
        };
        if arr.len() > timestamps.len() {
            return Err(PublishError::InvalidData(format!(
                "Invalid history dataset: {}",
                path.display()
            )));
        }
        let mut parsed = Vec::with_capacity(arr.len());
        for entry in arr {
            match entry {
                Value::Null => parsed.push(None),
                Value::Number(n) => {
                    let v = n
                        .as_i64()
                        .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
                        .ok_or_else(|| {
                            PublishError::InvalidData(format!(
                                "Invalid history count in {}: {entry}",
                                path.display()
                            ))
                        })?;
                    parsed.push(Some(v));
                }
                _ => {
                    return Err(PublishError::InvalidData(format!(
                        "Invalid history dataset: {}",
                        path.display()
                    )));
                }
            }
        }
        history.insert(lid.clone(), parsed);
    }

    log::info!("Loaded history with {} timestamps", timestamps.len());
    Ok(HistoryDataset {
        timestamps,
        history,
    })
}

/// Merge fetched scenarios with retained data and produce a stable ordering.
pub fn merge_scenarios(
    existing_scenarios: &BTreeMap<String, Value>,
    new_scenarios: &[Value],
) -> Vec<Value> {
    let mut merged = existing_scenarios.clone();
    for scenario in new_scenarios {
        if let Some(lid) = truthy_leaderboard_id(scenario) {
            merged.insert(lid, scenario.clone());
        }
    }
    let mut list: Vec<(String, Value)> = merged.into_iter().collect();
    list.sort_by(|(lid_a, item_a), (lid_b, item_b)| {
        let entries_a = safe_i64(
            item_a
                .get("counts")
                .and_then(|c| c.as_object())
                .and_then(|c| c.get("entries")),
            0,
        );
        let entries_b = safe_i64(
            item_b
                .get("counts")
                .and_then(|c| c.as_object())
                .and_then(|c| c.get("entries")),
            0,
        );
        entries_b.cmp(&entries_a).then_with(|| lid_a.cmp(lid_b))
    });
    list.into_iter().map(|(_, v)| v).collect()
}

/// Update the current hourly sample and retain the last seven days (`MAX_HISTORY_POINTS`) of history.
pub fn update_history(
    history_data: &HistoryDataset,
    scenarios: &[Value],
    now_utc: NaiveDateTime,
) -> HistoryDataset {
    let mut timestamps = history_data.timestamps.clone();
    let mut current_history = history_data.history.clone();

    let replace_latest = timestamps
        .last()
        .and_then(|last| parse_iso_utc_naive(last))
        .is_some_and(|last_dt| {
            let delta = now_utc - last_dt;
            delta >= TimeDelta::zero() && delta < TimeDelta::seconds(3600)
        });

    if !replace_latest {
        timestamps.push(format_iso_naive(now_utc));
    }

    let target_len = timestamps.len();
    for counts in current_history.values_mut() {
        if counts.len() < target_len {
            counts.resize(target_len, None);
        }
    }

    for scenario in scenarios {
        let Some(lid) = truthy_leaderboard_id(scenario) else {
            continue;
        };
        let entries = safe_i64(
            scenario
                .get("counts")
                .and_then(|c| c.as_object())
                .and_then(|c| c.get("entries")),
            0,
        );
        let series = current_history
            .entry(lid)
            .or_insert_with(|| vec![None; target_len]);
        if let Some(last) = series.last_mut() {
            *last = Some(entries);
        }
    }

    if timestamps.len() > MAX_HISTORY_POINTS {
        let drop_count = timestamps.len() - MAX_HISTORY_POINTS;
        timestamps.drain(0..drop_count);
    }
    for counts in current_history.values_mut() {
        if counts.len() > MAX_HISTORY_POINTS {
            let drop_count = counts.len() - MAX_HISTORY_POINTS;
            counts.drain(0..drop_count);
        }
    }

    HistoryDataset {
        timestamps,
        history: current_history,
    }
}

/// Reject truncated gzip, invalid JSON, and unusable dataset structures.
pub fn validate_dataset(name: &str, content: &[u8]) -> Result<Value, PublishError> {
    let decompressed = decompress_gzip_bytes(content)
        .map_err(|e| PublishError::InvalidData(format!("Invalid dataset {name}: {e}")))?;
    let data: Value = serde_json::from_slice(&decompressed)
        .map_err(|e| PublishError::InvalidData(format!("Invalid dataset {name}: {e}")))?;

    let valid = match name {
        SCENARIOS_ASSET => data.as_array().is_some_and(|items| {
            !items.is_empty()
                && items.iter().all(|item| {
                    if !item.is_object() || truthy_leaderboard_id(item).is_none() {
                        return false;
                    }
                    let Some(entries) = item
                        .get("counts")
                        .and_then(|c| c.as_object())
                        .and_then(|c| c.get("entries"))
                    else {
                        return false;
                    };
                    entries
                        .as_f64()
                        .is_some_and(|v| v.is_finite() && v >= 0.0)
                })
        }),
        HISTORY_ASSET => data.as_object().is_some_and(|obj| {
            let Some(timestamps) = obj.get("timestamps").and_then(|v| v.as_array()) else {
                return false;
            };
            if !timestamps.iter().all(|ts| ts.is_string()) {
                return false;
            }
            let Some(history) = obj.get("history").and_then(|v| v.as_object()) else {
                return false;
            };
            history
                .values()
                .all(|series| series.as_array().is_some_and(|a| a.len() == timestamps.len()))
        }),
        _ => {
            return Err(PublishError::InvalidData(format!(
                "Unknown dataset {name}"
            )));
        }
    };

    if !valid {
        return Err(PublishError::InvalidData(format!(
            "Invalid dataset structure: {name}"
        )));
    }
    Ok(data)
}

// ---------------------------------------------------------------------------
// KovaaK's API fetching: discover, count-shard, merge, standalone fetch
// ---------------------------------------------------------------------------

pub trait KovaaKsSource: Sync {
    fn fetch_popular_page(&self, page: usize) -> Result<Value, PublishError>;
    fn fetch_accurate_count(&self, leaderboard_id: &str) -> Result<Option<i64>, PublishError>;

    /// Fetch accurate entry count and optional compact Top-100 metadata in one request.
    fn fetch_accurate_count_and_meta(
        &self,
        leaderboard_id: &str,
        _fetch_top_meta: bool,
    ) -> Result<(Option<i64>, Option<CompactTopMeta>), PublishError> {
        Ok((self.fetch_accurate_count(leaderboard_id)?, None))
    }
}

pub struct LiveKovaaKsSource {
    client: Client,
    cancel: AtomicBool,
    popular_url: String,
    global_count_url: String,
}

impl LiveKovaaKsSource {
    pub fn new() -> Result<Self, PublishError> {
        Self::with_urls(POPULAR_URL, GLOBAL_COUNT_URL)
    }

    pub fn with_urls(popular_url: &str, global_count_url: &str) -> Result<Self, PublishError> {
        Ok(Self {
            client: build_http_client()?,
            cancel: AtomicBool::new(false),
            popular_url: popular_url.to_string(),
            global_count_url: global_count_url.to_string(),
        })
    }
}

impl KovaaKsSource for LiveKovaaKsSource {
    fn fetch_popular_page(&self, page: usize) -> Result<Value, PublishError> {
        let query = [("page", page.to_string()), ("max", "100".to_string())];
        let resp = api_request_with_retry(
            &self.client,
            reqwest::Method::GET,
            &self.popular_url,
            &query,
            &[],
            Duration::from_secs(30),
            3,
            &self.cancel,
        )?;
        resp.json::<Value>().map_err(|e| {
            PublishError::InvalidData(format!("Invalid JSON on popular page {page}: {e}"))
        })
    }

    fn fetch_accurate_count(&self, leaderboard_id: &str) -> Result<Option<i64>, PublishError> {
        get_accurate_entry_count_from_url(
            &self.client,
            &self.global_count_url,
            leaderboard_id,
            &self.cancel,
        )
        .map_err(PublishError::from)
    }

    fn fetch_accurate_count_and_meta(
        &self,
        leaderboard_id: &str,
        fetch_top_meta: bool,
    ) -> Result<(Option<i64>, Option<CompactTopMeta>), PublishError> {
        get_accurate_entry_count_and_meta_from_url(
            &self.client,
            &self.global_count_url,
            leaderboard_id,
            fetch_top_meta,
            &self.cancel,
        )
        .map_err(PublishError::from)
    }
}

/// Paginate `/scenario/popular` using original API counts without per-scenario lookups.
pub fn discover_scenarios(
    source: &dyn KovaaKsSource,
    pages_limit: usize,
    entries_limit: i64,
    page_delay: Duration,
) -> Result<Vec<Value>, PublishError> {
    let mut all_data = Vec::new();
    let mut page = 0usize;

    loop {
        if pages_limit > 0 && page >= pages_limit {
            log::info!("Reached page limit of {pages_limit}");
            break;
        }

        log::info!("Discovering page {page}");
        let data = source.fetch_popular_page(page).map_err(|err| {
            log::error!("Failed to fetch page {page}: {err}");
            PublishError::Runtime(format!("Failed to fetch scenario page {page}: {err}"))
        })?;

        let items = data
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if items.is_empty() {
            break;
        }

        // Evaluate pagination stopping condition on the ORIGINAL inflated counts.
        let max_on_page = items
            .iter()
            .map(|it| {
                safe_i64(
                    it.get("counts")
                        .and_then(|c| c.as_object())
                        .and_then(|c| c.get("entries")),
                    0,
                )
            })
            .max()
            .unwrap_or(0);
        let should_stop = max_on_page < entries_limit;

        all_data.extend(items);

        if should_stop {
            log::info!("Stopping at page {page} - max entries {max_on_page} < {entries_limit}");
            break;
        }

        let total = safe_i64(data.get("total"), 0).max(0) as usize;
        page += 1;
        if all_data.len() >= total {
            break;
        }

        if !page_delay.is_zero() {
            std::thread::sleep(page_delay);
        }
    }

    log::info!("Discovered {} total scenarios", all_data.len());
    Ok(all_data)
}

/// Fetch accurate entry counts for one round-robin shard of discovered scenarios.
pub fn count_scenarios_shard(
    source: &dyn KovaaKsSource,
    scenarios: &[Value],
    shard_index: usize,
    shard_count: usize,
) -> Result<ShardPayload, PublishError> {
    if shard_count < 1 {
        return Err(PublishError::InvalidArg(
            "shard_count must be at least 1".to_string(),
        ));
    }
    if shard_index >= shard_count {
        return Err(PublishError::InvalidArg(format!(
            "shard_index {shard_index} out of range for shard_count {shard_count}"
        )));
    }

    let mut shard_items: Vec<(String, bool)> = Vec::new();
    let mut seen = BTreeSet::new();
    for (idx, item) in scenarios.iter().enumerate() {
        if idx % shard_count != shard_index {
            continue;
        }
        if let Some(lid) = truthy_leaderboard_id(item)
            && seen.insert(lid.clone())
        {
            let want_meta = raw_popular_entries(item) >= TOP_META_MIN_RAW_ENTRIES;
            shard_items.push((lid, want_meta));
        }
    }

    let total = shard_items.len();
    let meta_targets = shard_items.iter().filter(|(_, w)| *w).count();
    log::info!(
        "Shard {shard_index}/{shard_count}: fetching accurate entry counts for {total} scenarios ({meta_targets} with Top-100 meta)"
    );

    if total == 0 {
        return Ok(ShardPayload {
            shard_index,
            shard_count,
            counts: BTreeMap::new(),
            top_meta: BTreeMap::new(),
        });
    }

    let counts = Mutex::new(BTreeMap::new());
    let top_meta = Mutex::new(BTreeMap::new());
    let completed = AtomicUsize::new(0);
    let first_err: Mutex<Option<PublishError>> = Mutex::new(None);
    let start_time = Instant::now();

    for batch in shard_items.chunks(SHARD_BATCH_SIZE) {
        let next_idx = AtomicUsize::new(0);
        let worker_count = API_FETCH_WORKERS.min(batch.len()).max(1);

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        if first_err.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                            break;
                        }
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= batch.len() {
                            break;
                        }
                        let (lid, want_meta) = &batch[i];
                        match source.fetch_accurate_count_and_meta(lid, *want_meta) {
                            Ok((count, meta)) => {
                                counts
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(lid.clone(), count);
                                if let Some(m) = meta
                                    && m.is_useful()
                                {
                                    top_meta
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .insert(lid.clone(), m);
                                }
                                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                                if done.is_multiple_of(SHARD_PROGRESS_INTERVAL) || done == total {
                                    let elapsed = start_time.elapsed().as_secs_f64().max(0.001);
                                    let rate = done as f64 / elapsed;
                                    let eta_min = if rate > 0.0 {
                                        (total - done) as f64 / rate / 60.0
                                    } else {
                                        0.0
                                    };
                                    log::info!(
                                        "Shard {shard_index}/{shard_count}: {done}/{total} ({rate:.2} req/s, ETA {eta_min:.1}m)"
                                    );
                                }
                            }
                            Err(err) => {
                                let mut slot = first_err.lock().unwrap_or_else(|e| e.into_inner());
                                if slot.is_none() {
                                    *slot = Some(err);
                                }
                                break;
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = first_err.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(err);
        }
    }

    Ok(ShardPayload {
        shard_index,
        shard_count,
        counts: counts.into_inner().unwrap_or_else(|e| e.into_inner()),
        top_meta: top_meta.into_inner().unwrap_or_else(|e| e.into_inner()),
    })
}

/// Load and validate the discovered scenarios list from gzipped JSON.
pub fn load_discovered_scenarios(path: &Path) -> Result<Vec<Value>, PublishError> {
    let data = read_gzip_json(path)?;
    let Some(items) = data.as_array() else {
        return Err(PublishError::InvalidData(format!(
            "Invalid discovered scenario dataset: {}",
            path.display()
        )));
    };
    if items.is_empty()
        || items.iter().any(|item| !item.is_object())
        || !items.iter().any(|item| truthy_leaderboard_id(item).is_some())
    {
        return Err(PublishError::InvalidData(format!(
            "Invalid discovered scenario dataset: {}",
            path.display()
        )));
    }
    Ok(items.clone())
}

/// Load and validate all shard count files `shard-0.json.gz .. shard-(N-1).json.gz`.
pub fn load_shard_counts(
    shards_dir: &Path,
    shard_count: usize,
) -> Result<BTreeMap<String, Option<i64>>, PublishError> {
    let (counts, _) = load_shard_payloads(shards_dir, shard_count)?;
    Ok(counts)
}

/// Load and validate all shard files, returning `(counts, optional_top_meta)`.
///
/// Backward-compatible with legacy shard files that omit the `top_meta` map.
pub fn load_shard_payloads(
    shards_dir: &Path,
    shard_count: usize,
) -> Result<(BTreeMap<String, Option<i64>>, BTreeMap<String, CompactTopMeta>), PublishError> {
    if shard_count < 1 {
        return Err(PublishError::InvalidArg(
            "shard_count must be at least 1".to_string(),
        ));
    }
    let mut combined = BTreeMap::new();
    let mut combined_meta = BTreeMap::new();
    for shard_index in 0..shard_count {
        let shard_path = shards_dir.join(format!("shard-{shard_index}.json.gz"));
        if !shard_path.exists() {
            return Err(io_err(
                format!("Missing shard file: {}", shard_path.display()),
                std::io::Error::new(std::io::ErrorKind::NotFound, "shard file not found"),
            ));
        }
        let payload = read_gzip_json(&shard_path)?;
        let Some(obj) = payload.as_object() else {
            return Err(PublishError::InvalidData(format!(
                "Invalid shard payload: {}",
                shard_path.display()
            )));
        };
        let parsed_index = obj.get("shard_index").and_then(|v| v.as_u64());
        let parsed_count = obj.get("shard_count").and_then(|v| v.as_u64());
        let Some(counts_obj) = obj.get("counts").and_then(|v| v.as_object()) else {
            return Err(PublishError::InvalidData(format!(
                "Invalid shard payload: {}",
                shard_path.display()
            )));
        };
        if parsed_index != Some(shard_index as u64) || parsed_count != Some(shard_count as u64) {
            return Err(PublishError::InvalidData(format!(
                "Invalid shard payload: {}",
                shard_path.display()
            )));
        }
        for (key, value) in counts_obj {
            let parsed_val = match value {
                Value::Null => None,
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        if i < 0 {
                            return Err(PublishError::InvalidData(format!(
                                "Invalid shard count value for {key} in {}: {value}",
                                shard_path.display()
                            )));
                        }
                        Some(i)
                    } else if let Some(u) = n.as_u64().and_then(|u| i64::try_from(u).ok()) {
                        Some(u)
                    } else {
                        return Err(PublishError::InvalidData(format!(
                            "Invalid shard count value for {key} in {}: {value}",
                            shard_path.display()
                        )));
                    }
                }
                _ => {
                    return Err(PublishError::InvalidData(format!(
                        "Invalid shard count value for {key} in {}: {value}",
                        shard_path.display()
                    )));
                }
            };
            combined.insert(key.clone(), parsed_val);
        }
        if let Some(meta_obj) = obj.get("top_meta").and_then(|v| v.as_object()) {
            for (key, value) in meta_obj {
                if let Ok(meta) = serde_json::from_value::<CompactTopMeta>(value.clone())
                    && meta.is_useful()
                {
                    combined_meta.insert(key.clone(), meta);
                }
            }
        }
    }
    Ok((combined, combined_meta))
}

/// Apply sharded accurate counts onto discovered scenarios and update release datasets.
pub fn merge_sharded_datasets(
    discovered_path: &Path,
    shards_dir: &Path,
    shard_count: usize,
    output_dir: &Path,
    now_utc: Option<NaiveDateTime>,
) -> Result<bool, PublishError> {
    let scenarios_path = output_dir.join(SCENARIOS_ASSET);
    let history_path = output_dir.join(HISTORY_ASSET);

    // Validate existing release pair before mutating anything.
    let existing_scenarios = load_scenarios(&scenarios_path)?;
    let history_data = load_history(&history_path)?;

    let discovered = load_discovered_scenarios(discovered_path)?;
    let (shard_counts, shard_top_meta) = load_shard_payloads(shards_dir, shard_count)?;

    let missing_lids: Vec<String> = discovered
        .iter()
        .filter_map(truthy_leaderboard_id)
        .filter(|lid| !shard_counts.contains_key(lid))
        .collect();
    if !missing_lids.is_empty() {
        return Err(PublishError::InvalidData(format!(
            "Shards are missing accurate counts for {} discovered scenarios (first: {})",
            missing_lids.len(),
            missing_lids[0]
        )));
    }

    let mut updated_scenarios = Vec::with_capacity(discovered.len());
    for mut item in discovered {
        let Some(lid) = truthy_leaderboard_id(&item) else {
            continue;
        };
        let count = shard_counts.get(&lid).copied().flatten();
        apply_accurate_count(&mut item, count, Some(&existing_scenarios));
        apply_top_meta(&mut item, shard_top_meta.get(&lid), Some(&existing_scenarios));
        updated_scenarios.push(item);
    }

    if updated_scenarios.is_empty() {
        return Err(PublishError::Runtime(
            "No scenarios merged; refusing to publish stale or empty datasets".to_string(),
        ));
    }

    let merged_list = merge_scenarios(&existing_scenarios, &updated_scenarios);
    let now = now_utc.unwrap_or_else(|| Utc::now().naive_utc());
    let updated_history = update_history(&history_data, &merged_list, now);

    let scenarios_changed = write_gzip_json(&scenarios_path, &Value::Array(merged_list.clone()))?;
    log::info!(
        "Merged {} total scenarios into {} (changed={scenarios_changed})",
        merged_list.len(),
        scenarios_path.display()
    );
    let history_changed = write_gzip_json(&history_path, &updated_history.to_value())?;
    log::info!(
        "Saved compressed history to {} (changed={history_changed})",
        history_path.display()
    );
    Ok(scenarios_changed || history_changed)
}

/// Standalone single-process fetch of popular scenarios + accurate counts.
pub fn fetch_all_scenarios(
    source: &dyn KovaaKsSource,
    pages_limit: usize,
    entries_limit: i64,
    existing_scenarios: Option<&BTreeMap<String, Value>>,
    page_delay: Duration,
) -> Result<Vec<Value>, PublishError> {
    let mut all_data = Vec::new();
    let mut page = 0usize;

    loop {
        if pages_limit > 0 && page >= pages_limit {
            log::info!("Reached page limit of {pages_limit}");
            break;
        }

        log::info!("Fetching page {page}");
        let data = source.fetch_popular_page(page).map_err(|err| {
            log::error!("Failed to fetch page {page}: {err}");
            PublishError::Runtime(format!("Failed to fetch scenario page {page}: {err}"))
        })?;

        let mut items = data
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if items.is_empty() {
            break;
        }

        // Check early-stop condition on the ORIGINAL API counts before accurate overwrite.
        let max_on_page = items
            .iter()
            .map(|it| {
                safe_i64(
                    it.get("counts")
                        .and_then(|c| c.as_object())
                        .and_then(|c| c.get("entries")),
                    0,
                )
            })
            .max()
            .unwrap_or(0);
        let should_stop = max_on_page < entries_limit;

        let lids: Vec<(Option<String>, bool)> = items
            .iter()
            .map(|it| {
                (
                    truthy_leaderboard_id(it),
                    raw_popular_entries(it) >= TOP_META_MIN_RAW_ENTRIES,
                )
            })
            .collect();
        let results: Vec<Mutex<Option<(Option<i64>, Option<CompactTopMeta>)>>> =
            (0..items.len()).map(|_| Mutex::new(None)).collect();
        let first_err: Mutex<Option<PublishError>> = Mutex::new(None);
        let next_idx = AtomicUsize::new(0);
        let worker_count = API_FETCH_WORKERS.min(items.len()).max(1);

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        if first_err.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                            break;
                        }
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= lids.len() {
                            break;
                        }
                        let lid_str = lids[i].0.as_deref().unwrap_or("");
                        let want_meta = lids[i].1;
                        match source.fetch_accurate_count_and_meta(lid_str, want_meta) {
                            Ok(pair) => {
                                *results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(pair);
                            }
                            Err(err) => {
                                let mut slot = first_err.lock().unwrap_or_else(|e| e.into_inner());
                                if slot.is_none() {
                                    *slot = Some(err);
                                }
                                break;
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = first_err.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(err);
        }

        for (item, slot) in items.iter_mut().zip(results) {
            let (count, meta) = slot
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or((None, None));
            apply_accurate_count(item, count, existing_scenarios);
            apply_top_meta(item, meta.as_ref(), existing_scenarios);
        }

        all_data.extend(items);

        if should_stop {
            log::info!("Stopping at page {page} - max entries {max_on_page} < {entries_limit}");
            break;
        }

        let total = safe_i64(data.get("total"), 0).max(0) as usize;
        page += 1;
        if all_data.len() >= total {
            break;
        }

        if !page_delay.is_zero() {
            std::thread::sleep(page_delay);
        }
    }

    log::info!("Fetched {} total scenarios", all_data.len());
    Ok(all_data)
}

/// Fetch and merge release datasets locally while retaining prior history in `output_dir`.
pub fn generate_datasets(
    source: &dyn KovaaKsSource,
    output_dir: &Path,
    pages_limit: usize,
    entries_limit: i64,
    now_utc: Option<NaiveDateTime>,
    page_delay: Duration,
) -> Result<bool, PublishError> {
    let scenarios_path = output_dir.join(SCENARIOS_ASSET);
    let history_path = output_dir.join(HISTORY_ASSET);

    // Validate both existing files before fetching or writing either output.
    let existing_scenarios = load_scenarios(&scenarios_path)?;
    let history_data = load_history(&history_path)?;

    let new_scenarios = fetch_all_scenarios(
        source,
        pages_limit,
        entries_limit,
        Some(&existing_scenarios),
        page_delay,
    )?;
    if new_scenarios.is_empty()
        || !new_scenarios
            .iter()
            .any(|item| truthy_leaderboard_id(item).is_some())
    {
        return Err(PublishError::Runtime(
            "No scenarios fetched; refusing to publish stale or empty datasets".to_string(),
        ));
    }

    let merged_list = merge_scenarios(&existing_scenarios, &new_scenarios);
    let now = now_utc.unwrap_or_else(|| Utc::now().naive_utc());
    let updated_history = update_history(&history_data, &merged_list, now);

    let scenarios_changed = write_gzip_json(&scenarios_path, &Value::Array(merged_list.clone()))?;
    log::info!(
        "Merged {} total scenarios into {} (changed={scenarios_changed})",
        merged_list.len(),
        scenarios_path.display()
    );
    let history_changed = write_gzip_json(&history_path, &updated_history.to_value())?;
    log::info!(
        "Saved compressed history to {} (changed={history_changed})",
        history_path.display()
    );
    Ok(scenarios_changed || history_changed)
}

// ---------------------------------------------------------------------------
// GitHub rolling prerelease bootstrap & publish
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

pub trait ReleaseTransport {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, String)],
        timeout: Duration,
    ) -> Result<HttpResponse, PublishError>;
    fn sleep(&self, duration: Duration);
}

pub trait GhRunner {
    fn run(&self, args: &[String], timeout: Duration) -> Result<(), PublishError>;
}

pub struct ReqwestTransport {
    client: Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, PublishError> {
        Ok(Self {
            client: build_http_client()?,
        })
    }
}

impl ReleaseTransport for ReqwestTransport {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, String)],
        timeout: Duration,
    ) -> Result<HttpResponse, PublishError> {
        let mut req = self.client.get(url).timeout(timeout);
        for (k, v) in headers {
            req = req.header(*k, v.as_str());
        }
        let resp = req
            .send()
            .map_err(|e| PublishError::Network(format!("Request failed for {url}: {e}")))?;
        let status = resp.status().as_u16();
        let body = resp
            .bytes()
            .map_err(|e| PublishError::Network(format!("Failed reading body for {url}: {e}")))?
            .to_vec();
        Ok(HttpResponse { status, body })
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

pub struct SystemGhRunner;

impl GhRunner for SystemGhRunner {
    fn run(&self, args: &[String], timeout: Duration) -> Result<(), PublishError> {
        let mut child = Command::new("gh")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| PublishError::Command(format!("Failed to launch gh CLI: {e}")))?;

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let stdout_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stdout_pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let stderr_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stderr_pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });

        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if start.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_thread.join();
                        let _ = stderr_thread.join();
                        return Err(PublishError::Command(format!(
                            "GitHub CLI timed out after {}s",
                            timeout.as_secs()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(PublishError::Command(format!(
                        "Failed waiting for gh CLI: {err}"
                    )));
                }
            }
        };

        let _stdout = stdout_thread.join().unwrap_or_default();
        let stderr = stderr_thread.join().unwrap_or_default();
        if !status.success() {
            let msg = String::from_utf8_lossy(&stderr).trim().to_string();
            return Err(PublishError::Command(format!("GitHub CLI failed: {msg}")));
        }
        Ok(())
    }
}

/// Accept only `OWNER/REPO` with safe ASCII path characters.
pub fn validate_repo(repo: &str) -> Result<(), PublishError> {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(PublishError::InvalidData(
            "Repository must have the form OWNER/REPO".to_string(),
        ));
    };
    let valid_part = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    if !valid_part(owner) || !valid_part(name) {
        return Err(PublishError::InvalidData(
            "Repository must have the form OWNER/REPO".to_string(),
        ));
    }
    Ok(())
}

/// Validate a pinned 40-character hexadecimal Git commit SHA.
pub fn validate_seed_ref(seed_ref: &str) -> Result<(), PublishError> {
    if seed_ref.len() != 40 || !seed_ref.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PublishError::InvalidData(
            "Legacy seed reference must be a full commit SHA".to_string(),
        ));
    }
    Ok(())
}

/// Return the stable public URL consumed by the desktop application.
pub fn release_asset_url(repo: &str, name: &str) -> String {
    format!("https://github.com/{repo}/releases/download/{RELEASE_TAG}/{name}")
}

/// Return release metadata; only an explicit HTTP 404 means no release exists.
pub fn get_release(
    repo: &str,
    token: Option<&str>,
    transport: &dyn ReleaseTransport,
) -> Result<Option<Value>, PublishError> {
    validate_repo(repo)?;
    let url = format!("https://api.github.com/repos/{repo}/releases/tags/{RELEASE_TAG}");
    let mut headers = vec![("Accept", "application/vnd.github+json".to_string())];
    if let Some(tok) = token
        && !tok.is_empty()
    {
        headers.push(("Authorization", format!("Bearer {tok}")));
    }
    let resp = transport.get(&url, &headers, REQUEST_TIMEOUT)?;
    if resp.status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&resp.status) {
        return Err(PublishError::HttpStatus {
            status: resp.status,
            url,
            message: "Failed to fetch release metadata".to_string(),
        });
    }
    let release: Value = serde_json::from_slice(&resp.body)
        .map_err(|_| PublishError::InvalidData("Unexpected scenario release metadata".to_string()))?;
    let Some(obj) = release.as_object() else {
        return Err(PublishError::InvalidData(
            "Unexpected scenario release metadata".to_string(),
        ));
    };
    if obj.get("tag_name").and_then(|v| v.as_str()) != Some(RELEASE_TAG)
        || !obj.get("assets").is_some_and(|v| v.is_array())
    {
        return Err(PublishError::InvalidData(
            "Unexpected scenario release metadata".to_string(),
        ));
    }
    if obj.get("draft").and_then(|v| v.as_bool()) == Some(true) {
        return Err(PublishError::InvalidData(
            "Scenario data release is still a draft".to_string(),
        ));
    }
    Ok(Some(release))
}

fn release_asset_names(release: &Value) -> BTreeSet<String> {
    release
        .get("assets")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|asset| asset.as_object()?.get("name")?.as_str().map(str::to_string))
        .collect()
}

fn download_dataset(
    url: &str,
    name: &str,
    transport: &dyn ReleaseTransport,
    retry_missing: bool,
) -> Result<Vec<u8>, PublishError> {
    // Do not send API Authorization headers to public downloads or redirect targets.
    let mut last_resp = None;
    for attempt in 0..3 {
        let resp = transport.get(url, &[], REQUEST_TIMEOUT)?;
        if !retry_missing || resp.status != 404 || attempt == 2 {
            last_resp = Some(resp);
            break;
        }
        // `gh --clobber` deletes an asset immediately before uploading its successor.
        transport.sleep(Duration::from_secs(2));
    }
    let resp = last_resp.expect("loop runs at least once");
    if !(200..300).contains(&resp.status) {
        return Err(PublishError::HttpStatus {
            status: resp.status,
            url: url.to_string(),
            message: format!("Failed to download {name}"),
        });
    }
    validate_dataset(name, &resp.body)?;
    Ok(resp.body)
}

/// Download and validate the complete previous pair before atomically installing it.
pub fn bootstrap_datasets(
    repo: &str,
    output_dir: &Path,
    token: Option<&str>,
    seed_ref: &str,
    transport: &dyn ReleaseTransport,
) -> Result<(), PublishError> {
    let release = get_release(repo, token, transport)?;
    let (urls, retry_missing): ([(&str, String); 2], bool) = if let Some(ref rel) = release {
        let present = release_asset_names(rel);
        let missing: Vec<&str> = ASSET_NAMES
            .iter()
            .copied()
            .filter(|name| !present.contains(*name))
            .collect();
        if !missing.is_empty() {
            let mut sorted = missing;
            sorted.sort_unstable();
            return Err(PublishError::InvalidData(format!(
                "Scenario release is missing assets: {}",
                sorted.join(", ")
            )));
        }
        (
            [
                (SCENARIOS_ASSET, release_asset_url(repo, SCENARIOS_ASSET)),
                (HISTORY_ASSET, release_asset_url(repo, HISTORY_ASSET)),
            ],
            true,
        )
    } else {
        validate_seed_ref(seed_ref)?;
        (
            [
                (
                    SCENARIOS_ASSET,
                    format!("https://raw.githubusercontent.com/{repo}/{seed_ref}/data/{SCENARIOS_ASSET}"),
                ),
                (
                    HISTORY_ASSET,
                    format!("https://raw.githubusercontent.com/{repo}/{seed_ref}/data/{HISTORY_ASSET}"),
                ),
            ],
            false,
        )
    };

    let mut downloaded = Vec::with_capacity(ASSET_NAMES.len());
    for (name, url) in urls {
        let bytes = download_dataset(&url, name, transport, retry_missing)?;
        downloaded.push((name, bytes));
    }

    fs::create_dir_all(output_dir)
        .map_err(|e| io_err(format!("Failed creating {}", output_dir.display()), e))?;

    let pid = std::process::id();
    let stage_dir = loop {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = output_dir.join(format!(".scenario-data-{pid}-{seq}"));
        match fs::create_dir(&candidate) {
            Ok(()) => break candidate,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(io_err(
                    format!("Failed creating staging dir {}", candidate.display()),
                    err,
                ));
            }
        }
    };
    let _stage_guard = TempDirGuard::new(stage_dir.clone());

    for (name, bytes) in &downloaded {
        let staged = stage_dir.join(name);
        fs::write(&staged, bytes)
            .map_err(|e| io_err(format!("Failed staging {}", staged.display()), e))?;
    }
    for (name, _) in &downloaded {
        let staged = stage_dir.join(name);
        let target = output_dir.join(name);
        fs::rename(&staged, &target).map_err(|e| {
            io_err(
                format!("Failed moving {} to {}", staged.display(), target.display()),
                e,
            )
        })?;
    }

    log::info!(
        "Bootstrapped scenario datasets from {}",
        if release.is_some() {
            "release"
        } else {
            "pinned legacy snapshots"
        }
    );
    Ok(())
}

/// Create one prerelease or replace its changed assets, keeping storage bounded.
pub fn publish_datasets(
    repo: &str,
    output_dir: &Path,
    token: Option<&str>,
    transport: &dyn ReleaseTransport,
    gh: &dyn GhRunner,
) -> Result<bool, PublishError> {
    validate_repo(repo)?;

    let mut local_contents = BTreeMap::new();
    for name in ASSET_NAMES {
        let path = output_dir.join(name);
        let bytes = fs::read(&path)
            .map_err(|e| io_err(format!("Failed reading {}", path.display()), e))?;
        validate_dataset(name, &bytes)?;
        local_contents.insert(name, bytes);
    }

    let release = get_release(repo, token, transport)?;
    if release.is_none() {
        let mut args = vec![
            "release".to_string(),
            "create".to_string(),
            RELEASE_TAG.to_string(),
        ];
        for name in ASSET_NAMES {
            args.push(output_dir.join(name).to_string_lossy().into_owned());
        }
        args.extend([
            "--repo".to_string(),
            repo.to_string(),
            "--prerelease".to_string(),
            "--latest=false".to_string(),
            "--title".to_string(),
            "Scenario data".to_string(),
            "--notes".to_string(),
            RELEASE_NOTES.to_string(),
        ]);
        gh.run(&args, GH_TIMEOUT)?;
        log::info!("Created scenario data prerelease");
        return Ok(true);
    }

    let rel = release.unwrap();
    if rel.get("immutable").and_then(|v| v.as_bool()) == Some(true) {
        return Err(PublishError::InvalidData(
            "Scenario data release is immutable; asset replacement must be allowed".to_string(),
        ));
    }
    if rel.get("prerelease").and_then(|v| v.as_bool()) != Some(true) {
        return Err(PublishError::InvalidData(
            "Scenario data release must be a prerelease".to_string(),
        ));
    }

    let existing = release_asset_names(&rel);
    let mut changed = Vec::new();
    for name in ASSET_NAMES {
        if !existing.contains(name) {
            changed.push(name);
            continue;
        }
        let remote_bytes = download_dataset(&release_asset_url(repo, name), name, transport, true)?;
        if remote_bytes != local_contents[name] {
            changed.push(name);
        }
    }

    if changed.is_empty() {
        log::info!("Scenario datasets are unchanged");
        return Ok(false);
    }

    let mut args = vec![
        "release".to_string(),
        "upload".to_string(),
        RELEASE_TAG.to_string(),
    ];
    for name in &changed {
        args.push(output_dir.join(name).to_string_lossy().into_owned());
    }
    args.extend([
        "--repo".to_string(),
        repo.to_string(),
        "--clobber".to_string(),
    ]);
    gh.run(&args, GH_TIMEOUT)?;
    log::info!("Replaced {} scenario dataset assets", changed.len());
    Ok(true)
}

// ---------------------------------------------------------------------------
// CLI argument parsing and dispatch
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Help(&'static str),
    Discover {
        pages: usize,
        min_entries: i64,
        output: PathBuf,
    },
    CountShard {
        discovered: PathBuf,
        shard_index: usize,
        shard_count: usize,
        output: PathBuf,
    },
    Merge {
        discovered: PathBuf,
        shards_dir: PathBuf,
        shard_count: usize,
        output_dir: PathBuf,
    },
    Fetch {
        pages: usize,
        min_entries: i64,
        output_dir: PathBuf,
    },
    Bootstrap {
        repo: String,
        output_dir: PathBuf,
        seed_ref: String,
    },
    Publish {
        repo: String,
        output_dir: PathBuf,
    },
}

const HELP_MAIN: &str = "\
Usage: scenario-publisher <COMMAND> [OPTIONS]

Commands:
  discover     Paginate /scenario/popular without per-scenario leaderboard lookups
  count-shard  Fetch accurate leaderboard entry counts for one round-robin shard
  merge        Merge sharded accurate counts into release scenario and history datasets
  fetch        Single-process local fetch and merge into scenarios.json.gz + history
  bootstrap    Restore the previous published dataset pair from the scenario-data release
  publish      Create or update the rolling scenario-data GitHub prerelease

Run `scenario-publisher <COMMAND> --help` for command-specific options.";

const HELP_DISCOVER: &str = "\
Usage: scenario-publisher discover [--pages N] [--min-entries N] --output PATH

Options:
  --pages N        Number of pages to fetch (0 for all, default: 0)
  --min-entries N  Stop discovering when max inflated entries on a page falls below N (default: 10)
  --output PATH    Output gzipped JSON path for discovered scenarios (required)";

const HELP_COUNT_SHARD: &str = "\
Usage: scenario-publisher count-shard --discovered PATH --shard-index I --shard-count N --output PATH

Options:
  --discovered PATH   Input discovered.json.gz path (required)
  --shard-index I     Zero-based shard index (required)
  --shard-count N     Total number of shards (required)
  --output PATH       Output gzipped JSON path for shard counts (required)";

const HELP_MERGE: &str = "\
Usage: scenario-publisher merge --discovered PATH --shards-dir DIR --shard-count N [--output-dir DIR]

Options:
  --discovered PATH   Input discovered.json.gz path (required)
  --shards-dir DIR    Directory containing shard-0.json.gz .. shard-(N-1).json.gz (required)
  --shard-count N     Total number of expected shards (required)
  --output-dir DIR    Writable dataset directory (default: data)";

const HELP_FETCH: &str = "\
Usage: scenario-publisher fetch [--pages N] [--min-entries N] [--output-dir DIR]

Options:
  --pages N        Number of pages to fetch (0 for all, default: 0)
  --min-entries N  Stop fetching when max entries on a page falls below N (default: 1000)
  --output-dir DIR Writable dataset directory (default: data)";

const HELP_BOOTSTRAP: &str = "\
Usage: scenario-publisher bootstrap [--repo OWNER/REPO] --output-dir DIR [--seed-ref SHA]

Options:
  --repo OWNER/REPO  GitHub repository (default: $GITHUB_REPOSITORY)
  --output-dir DIR   Target directory for restored datasets (required)
  --seed-ref SHA     Full 40-char commit SHA for first-run legacy seed fallback";

const HELP_PUBLISH: &str = "\
Usage: scenario-publisher publish [--repo OWNER/REPO] --output-dir DIR

Options:
  --repo OWNER/REPO  GitHub repository (default: $GITHUB_REPOSITORY)
  --output-dir DIR   Directory containing generated datasets to publish (required)";

fn next_flag_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, PublishError> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| PublishError::InvalidArg(format!("Missing value for {flag}")))
}

fn parse_nonneg_usize(raw: &str, flag: &str) -> Result<usize, PublishError> {
    raw.parse::<usize>()
        .map_err(|_| PublishError::InvalidArg(format!("{flag} must be a nonnegative integer")))
}

fn parse_nonneg_i64(raw: &str, flag: &str) -> Result<i64, PublishError> {
    let val = raw
        .parse::<i64>()
        .map_err(|_| PublishError::InvalidArg(format!("{flag} must be a nonnegative integer")))?;
    if val < 0 {
        return Err(PublishError::InvalidArg(format!(
            "{flag} must be nonnegative"
        )));
    }
    Ok(val)
}

pub fn parse_cli_args(args: &[String], env_repo: Option<&str>) -> Result<CliCommand, PublishError> {
    let Some(first) = args.first().map(String::as_str) else {
        return Ok(CliCommand::Help(HELP_MAIN));
    };
    if first == "-h" || first == "--help" {
        return Ok(CliCommand::Help(HELP_MAIN));
    }

    match first {
        "discover" => {
            let rest = &args[1..];
            let mut pages = 0usize;
            let mut min_entries = 10i64;
            let mut output: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "-h" | "--help" => return Ok(CliCommand::Help(HELP_DISCOVER)),
                    "--pages" => pages = parse_nonneg_usize(&next_flag_value(rest, &mut i, "--pages")?, "--pages")?,
                    "--min-entries" => {
                        min_entries = parse_nonneg_i64(&next_flag_value(rest, &mut i, "--min-entries")?, "--min-entries")?
                    }
                    "--output" => output = Some(PathBuf::from(next_flag_value(rest, &mut i, "--output")?)),
                    other => return Err(PublishError::InvalidArg(format!("Unknown option: {other}"))),
                }
                i += 1;
            }
            let output = output
                .ok_or_else(|| PublishError::InvalidArg("--output is required".to_string()))?;
            Ok(CliCommand::Discover {
                pages,
                min_entries,
                output,
            })
        }
        "count-shard" => {
            let rest = &args[1..];
            let mut discovered: Option<PathBuf> = None;
            let mut shard_index: Option<usize> = None;
            let mut shard_count: Option<usize> = None;
            let mut output: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "-h" | "--help" => return Ok(CliCommand::Help(HELP_COUNT_SHARD)),
                    "--discovered" => {
                        discovered = Some(PathBuf::from(next_flag_value(rest, &mut i, "--discovered")?))
                    }
                    "--shard-index" => {
                        shard_index = Some(parse_nonneg_usize(
                            &next_flag_value(rest, &mut i, "--shard-index")?,
                            "--shard-index",
                        )?)
                    }
                    "--shard-count" => {
                        shard_count = Some(parse_nonneg_usize(
                            &next_flag_value(rest, &mut i, "--shard-count")?,
                            "--shard-count",
                        )?)
                    }
                    "--output" => output = Some(PathBuf::from(next_flag_value(rest, &mut i, "--output")?)),
                    other => return Err(PublishError::InvalidArg(format!("Unknown option: {other}"))),
                }
                i += 1;
            }
            let discovered = discovered
                .ok_or_else(|| PublishError::InvalidArg("--discovered is required".to_string()))?;
            let shard_index = shard_index
                .ok_or_else(|| PublishError::InvalidArg("--shard-index is required".to_string()))?;
            let shard_count = shard_count
                .ok_or_else(|| PublishError::InvalidArg("--shard-count is required".to_string()))?;
            let output = output
                .ok_or_else(|| PublishError::InvalidArg("--output is required".to_string()))?;
            if shard_count < 1 || shard_index >= shard_count {
                return Err(PublishError::InvalidArg(
                    "--shard-index must satisfy 0 <= shard-index < shard-count".to_string(),
                ));
            }
            Ok(CliCommand::CountShard {
                discovered,
                shard_index,
                shard_count,
                output,
            })
        }
        "merge" => {
            let rest = &args[1..];
            let mut discovered: Option<PathBuf> = None;
            let mut shards_dir: Option<PathBuf> = None;
            let mut shard_count: Option<usize> = None;
            let mut output_dir = PathBuf::from("data");
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "-h" | "--help" => return Ok(CliCommand::Help(HELP_MERGE)),
                    "--discovered" => {
                        discovered = Some(PathBuf::from(next_flag_value(rest, &mut i, "--discovered")?))
                    }
                    "--shards-dir" => {
                        shards_dir = Some(PathBuf::from(next_flag_value(rest, &mut i, "--shards-dir")?))
                    }
                    "--shard-count" => {
                        shard_count = Some(parse_nonneg_usize(
                            &next_flag_value(rest, &mut i, "--shard-count")?,
                            "--shard-count",
                        )?)
                    }
                    "--output-dir" => {
                        output_dir = PathBuf::from(next_flag_value(rest, &mut i, "--output-dir")?)
                    }
                    other => return Err(PublishError::InvalidArg(format!("Unknown option: {other}"))),
                }
                i += 1;
            }
            let discovered = discovered
                .ok_or_else(|| PublishError::InvalidArg("--discovered is required".to_string()))?;
            let shards_dir = shards_dir
                .ok_or_else(|| PublishError::InvalidArg("--shards-dir is required".to_string()))?;
            let shard_count = shard_count
                .ok_or_else(|| PublishError::InvalidArg("--shard-count is required".to_string()))?;
            if shard_count < 1 {
                return Err(PublishError::InvalidArg(
                    "--shard-count must be at least 1".to_string(),
                ));
            }
            Ok(CliCommand::Merge {
                discovered,
                shards_dir,
                shard_count,
                output_dir,
            })
        }
        "fetch" => parse_fetch_args(&args[1..]),
        "bootstrap" => {
            let rest = &args[1..];
            let mut repo: Option<String> = env_repo.filter(|s| !s.is_empty()).map(str::to_string);
            let mut output_dir: Option<PathBuf> = None;
            let mut seed_ref = LEGACY_SEED_REF.to_string();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "-h" | "--help" => return Ok(CliCommand::Help(HELP_BOOTSTRAP)),
                    "--repo" => repo = Some(next_flag_value(rest, &mut i, "--repo")?),
                    "--output-dir" => {
                        output_dir = Some(PathBuf::from(next_flag_value(rest, &mut i, "--output-dir")?))
                    }
                    "--seed-ref" => seed_ref = next_flag_value(rest, &mut i, "--seed-ref")?,
                    other => return Err(PublishError::InvalidArg(format!("Unknown option: {other}"))),
                }
                i += 1;
            }
            let repo = repo.ok_or_else(|| {
                PublishError::InvalidArg("--repo or GITHUB_REPOSITORY is required".to_string())
            })?;
            let output_dir = output_dir
                .ok_or_else(|| PublishError::InvalidArg("--output-dir is required".to_string()))?;
            Ok(CliCommand::Bootstrap {
                repo,
                output_dir,
                seed_ref,
            })
        }
        "publish" => {
            let rest = &args[1..];
            let mut repo: Option<String> = env_repo.filter(|s| !s.is_empty()).map(str::to_string);
            let mut output_dir: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "-h" | "--help" => return Ok(CliCommand::Help(HELP_PUBLISH)),
                    "--repo" => repo = Some(next_flag_value(rest, &mut i, "--repo")?),
                    "--output-dir" => {
                        output_dir = Some(PathBuf::from(next_flag_value(rest, &mut i, "--output-dir")?))
                    }
                    other => return Err(PublishError::InvalidArg(format!("Unknown option: {other}"))),
                }
                i += 1;
            }
            let repo = repo.ok_or_else(|| {
                PublishError::InvalidArg("--repo or GITHUB_REPOSITORY is required".to_string())
            })?;
            let output_dir = output_dir
                .ok_or_else(|| PublishError::InvalidArg("--output-dir is required".to_string()))?;
            Ok(CliCommand::Publish { repo, output_dir })
        }
        other if other.starts_with('-') => parse_fetch_args(args),
        other => Err(PublishError::InvalidArg(format!("Unknown command: {other}"))),
    }
}

fn parse_fetch_args(rest: &[String]) -> Result<CliCommand, PublishError> {
    let mut pages = 0usize;
    let mut min_entries = 1000i64;
    let mut output_dir = PathBuf::from("data");
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "-h" | "--help" => return Ok(CliCommand::Help(HELP_FETCH)),
            "--pages" => pages = parse_nonneg_usize(&next_flag_value(rest, &mut i, "--pages")?, "--pages")?,
            "--min-entries" => {
                min_entries = parse_nonneg_i64(&next_flag_value(rest, &mut i, "--min-entries")?, "--min-entries")?
            }
            "--output-dir" => {
                output_dir = PathBuf::from(next_flag_value(rest, &mut i, "--output-dir")?)
            }
            other => return Err(PublishError::InvalidArg(format!("Unknown option: {other}"))),
        }
        i += 1;
    }
    Ok(CliCommand::Fetch {
        pages,
        min_entries,
        output_dir,
    })
}

pub fn execute_cli(
    args: &[String],
    env_repo: Option<&str>,
    token: Option<&str>,
    source: &dyn KovaaKsSource,
    transport: &dyn ReleaseTransport,
    gh: &dyn GhRunner,
    page_delay: Duration,
) -> i32 {
    let cmd = match parse_cli_args(args, env_repo) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };

    let result = match cmd {
        CliCommand::Help(text) => {
            println!("{text}");
            return 0;
        }
        CliCommand::Discover {
            pages,
            min_entries,
            output,
        } => (|| -> Result<(), PublishError> {
            let items = discover_scenarios(source, pages, min_entries, page_delay)?;
            if items.is_empty()
                || !items.iter().any(|item| truthy_leaderboard_id(item).is_some())
            {
                return Err(PublishError::Runtime("No scenarios discovered".to_string()));
            }
            let len = items.len();
            write_gzip_json(&output, &Value::Array(items))?;
            log::info!("Wrote {len} discovered scenarios to {}", output.display());
            Ok(())
        })(),
        CliCommand::CountShard {
            discovered,
            shard_index,
            shard_count,
            output,
        } => (|| -> Result<(), PublishError> {
            let scenarios = load_discovered_scenarios(&discovered)?;
            let payload = count_scenarios_shard(source, &scenarios, shard_index, shard_count)?;
            let count_len = payload.counts.len();
            let value = json!({
                "shard_index": payload.shard_index,
                "shard_count": payload.shard_count,
                "counts": payload.counts,
            });
            write_gzip_json(&output, &value)?;
            log::info!("Wrote {count_len} counts to {}", output.display());
            Ok(())
        })(),
        CliCommand::Merge {
            discovered,
            shards_dir,
            shard_count,
            output_dir,
        } => merge_sharded_datasets(&discovered, &shards_dir, shard_count, &output_dir, None)
            .map(|_| ()),
        CliCommand::Fetch {
            pages,
            min_entries,
            output_dir,
        } => generate_datasets(source, &output_dir, pages, min_entries, None, page_delay)
            .map(|_| ()),
        CliCommand::Bootstrap {
            repo,
            output_dir,
            seed_ref,
        } => bootstrap_datasets(&repo, &output_dir, token, &seed_ref, transport),
        CliCommand::Publish { repo, output_dir } => {
            publish_datasets(&repo, &output_dir, token, transport, gh).map(|_| ())
        }
    };

    if let Err(err) = result {
        log::error!("scenario-publisher failed: {err}");
        eprintln!("error: {err}");
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn rename_failure_preserves_original_and_cleans_up_pid_temp_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("scenarios.json.gz");
        write_gzip_json(&path, &json!({"a": 1})).unwrap();
        let original = fs::read(&path).unwrap();

        let mut seen_tmp_name = String::new();
        let err = write_gzip_json_with_rename(&path, &json!({"a": 2}), |src, _dst| {
            seen_tmp_name = src.file_name().unwrap().to_string_lossy().into_owned();
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "locked",
            ))
        })
        .unwrap_err();

        assert!(err.to_string().contains("locked"));
        assert!(seen_tmp_name.contains(&std::process::id().to_string()));
        assert_eq!(fs::read(&path).unwrap(), original);
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries, vec![path]);
    }
}
