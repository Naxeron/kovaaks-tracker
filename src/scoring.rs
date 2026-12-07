//! Scoring, popularity trend metrics, aim-type classification, and sorting utilities.

use std::cmp::Ordering;
use std::collections::HashSet;

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime};

use crate::constants::{
    SCENARIO_DISTRIBUTION_POINTS, SCENARIO_POPULARITY_DROP_OFF_POINTS,
};

/// Classify a scenario into one of the standard aim categories.
pub fn clean_aim_type(raw_type: Option<&str>, scenario_name: &str) -> &'static str {
    let raw_lower = raw_type.unwrap_or("").trim().to_ascii_lowercase();
    let name_lower = scenario_name.to_ascii_lowercase();

    if raw_lower.contains("tracking") || raw_lower.contains("strafe") {
        return "Tracking";
    }
    if raw_lower.contains("clicking")
        || raw_lower.contains("flick")
        || raw_lower.contains("static")
    {
        return "Clicking";
    }
    if raw_lower.contains("switching") || raw_lower.contains("ts") {
        return "Target Switching";
    }

    if name_lower.contains("tracking")
        || name_lower.contains("strafe")
        || name_lower.contains("lg ")
        || name_lower.contains("smooth")
        || name_lower.contains("centered")
        || name_lower.contains("centering")
        || name_lower.contains("shaft")
        || name_lower.contains("reactive")
    {
        return "Tracking";
    }
    if name_lower.contains("click")
        || name_lower.contains("static")
        || name_lower.contains("flick")
        || name_lower.contains("popcorn")
        || name_lower.contains("pokeball")
        || name_lower.contains("1wall")
        || name_lower.contains("wide wall")
        || name_lower.contains("tile frenzy")
        || name_lower.contains("microshot")
        || name_lower.contains("pasu")
        || name_lower.contains("reflex")
    {
        return "Clicking";
    }
    if name_lower.contains("switching")
        || name_lower.contains("target switch")
        || name_lower.contains(" ts")
        || name_lower.starts_with("ts ")
        || has_camel_ts_token(scenario_name)
    {
        return "Target Switching";
    }

    if raw_lower.contains("other") {
        return "Other";
    }
    "Other / Unknown"
}

/// Detect genuine KovaaK's camelCase TS compound tokens like `kinTS`, `voxTS`, `beanTS`, `patTS`,
/// while avoiding false positives on English plurals (`targets`, `robots`, `dots`, `shots`)
/// and static clicking names (`1w6ts`, `ww3ts`).
pub(crate) fn has_camel_ts_token(scenario_name: &str) -> bool {
    for raw_tok in scenario_name.split(|c: char| !c.is_ascii_alphanumeric()) {
        if raw_tok.len() < 3 {
            continue;
        }
        let lower = raw_tok.to_ascii_lowercase();
        let is_static_wall = (lower.starts_with("1w") || lower.starts_with("ww"))
            && lower.as_bytes().get(2).is_some_and(u8::is_ascii_digit);
        if is_static_wall {
            continue;
        }
        if raw_tok.ends_with("TS")
            || matches!(
                lower.as_str(),
                "kints"
                    | "voxts"
                    | "devts"
                    | "patts"
                    | "psalmts"
                    | "dotts"
                    | "evats"
                    | "pokets"
                    | "edts"
                    | "beants"
                    | "skyts"
                    | "airts"
                    | "floatts"
                    | "waldots"
                    | "avasivets"
                    | "garfmicrots"
                    | "pattargetswitch"
                    | "targetswitch"
            )
        {
            return true;
        }
    }
    false
}

/// Normalize scenario name for zombie matching: lowercase ASCII alphanumeric only.
pub fn normalize_scenario_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Valid leaderboard percentile `(1 - rank / entries) * 100`, or `None` for invalid inputs.
pub fn calculate_rank_percentile(rank: i64, entries: i64) -> Option<f64> {
    if rank < 1 || entries < 1 || rank > entries {
        return None;
    }
    Some((1.0 - (rank as f64) / (entries as f64)) * 100.0)
}

/// Sum official global points (`entries - rank + 1`) across unique cached played scenarios.
pub fn calculate_global_points<'a, I>(items: I) -> i64
where
    I: IntoIterator<Item = (&'a str, i64, Option<i64>)>,
{
    let mut total: i64 = 0;
    let mut seen: HashSet<&'a str> = HashSet::new();
    for (lid, entries, user_rank) in items {
        if lid.trim().is_empty() || !seen.insert(lid) {
            continue;
        }
        if let Some(rank) = user_rank
            && entries >= 1
            && rank >= 1
            && rank <= entries
        {
            total += entries - rank + 1;
        }
    }
    total
}

/// Parse an ISO 8601 datetime string (handling `Z`, timezone offsets, or date-only strings)
/// into a naive UTC timestamp.
pub fn parse_iso_dt(raw: &str) -> Option<NaiveDateTime> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.naive_utc());
    }
    let normalized = if let Some(stripped) = s.strip_suffix('Z') {
        format!("{stripped}+00:00")
    } else {
        s.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%:z") {
        return Some(dt.naive_utc());
    }
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f%:z") {
        return Some(dt.naive_utc());
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(ndt);
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f") {
        return Some(ndt);
    }
    if s.len() <= 10
        && let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d")
    {
        return date.and_hms_opt(0, 0, 0);
    }
    None
}

/// Precomputed timestamp axis indices for fast popularity calculation across shared axes.
#[derive(Debug, Clone)]
pub struct TimelineMetricsPlan {
    pub first_idx: usize,
    pub day_idx: usize,
    pub last_idx: usize,
    pub seconds_diff: f64,
    pub day_seconds_diff: f64,
}

impl TimelineMetricsPlan {
    /// Analyze a slice of ISO timestamps once and return the 3 indices needed for popularity metrics.
    pub fn from_timestamps(timestamps: &[String]) -> Option<Self> {
        if timestamps.len() < 2 {
            return None;
        }
        // Order lexicographically by timestamp string (identical to Python `sorted(hist.keys())`).
        let mut order: Vec<usize> = (0..timestamps.len()).collect();
        order.sort_by(|&a, &b| timestamps[a].cmp(&timestamps[b]));

        let first_idx = order[0];
        let last_idx = *order.last()?;
        let oldest = parse_iso_dt(&timestamps[first_idx])?;
        let newest = parse_iso_dt(&timestamps[last_idx])?;
        let seconds_diff = (newest - oldest).num_milliseconds() as f64 / 1000.0;
        if seconds_diff < 1800.0 {
            return None;
        }
        let target_24h = newest - Duration::days(1);
        let mut day_idx = first_idx;
        let mut day_dt = oldest;
        for &idx in order.iter().rev() {
            if let Some(dt) = parse_iso_dt(&timestamps[idx])
                && dt <= target_24h
            {
                day_idx = idx;
                day_dt = dt;
                break;
            }
        }
        let day_seconds_diff = (newest - day_dt).num_milliseconds() as f64 / 1000.0;
        Some(Self {
            first_idx,
            day_idx,
            last_idx,
            seconds_diff,
            day_seconds_diff,
        })
    }

    /// Compute `(popularity_trend_per_day, actual_new_entries_24h)` from a count slice.
    pub fn evaluate(&self, counts: &[u32]) -> (f64, i64) {
        if self.first_idx >= counts.len()
            || self.day_idx >= counts.len()
            || self.last_idx >= counts.len()
        {
            return (0.0, 0);
        }
        let first = counts[self.first_idx] as i64;
        let day = counts[self.day_idx] as i64;
        let last = counts[self.last_idx] as i64;
        let trend = (last - first) as f64 / (self.seconds_diff / 86400.0);
        let raw_day_delta = last - day;
        // When a multi-day history gap prevented a snapshot near 24h ago, normalize to a
        // 24-hour rate instead of reporting weeks of accumulated growth as "+24h".
        let new_24h = if self.day_seconds_diff > 86_400.0 * 1.25 {
            ((raw_day_delta as f64) / (self.day_seconds_diff / 86_400.0)).round() as i64
        } else {
            raw_day_delta
        };
        (trend, new_24h)
    }
}

/// Compute `(popularity_trend, actual_new_entries)` from parallel timestamp and count slices.
pub fn parse_popularity_metrics(timestamps: &[String], counts: &[u32]) -> (f64, i64) {
    if timestamps.len() != counts.len() || timestamps.len() < 2 {
        return (0.0, 0);
    }
    match TimelineMetricsPlan::from_timestamps(timestamps) {
        Some(plan) => plan.evaluate(counts),
        None => (0.0, 0),
    }
}

/// Competition trend multiplier displayed in the `Trend Mult` column.
pub fn competition_multiplier(popularity_trend: f64) -> f64 {
    ((popularity_trend + 1.0).max(1.0).log10() / 2.0).max(0.2)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PotentialStatsInput {
    pub pb_observations: u32,
    pub runs_since_pb: u32,
    pub recent_sample_count: u32,
    pub trend: f64,
}

/// Estimate point opportunity priority, matching `kovaaks/scoring.py::calculate_potential_score`.
pub fn calculate_potential_score(
    rank: Option<i64>,
    entries: i64,
    lstats: Option<PotentialStatsInput>,
    expected_pct: Option<f64>,
) -> i64 {
    let unplayed = rank.is_none();
    let check_rank = if unplayed { entries } else { rank.unwrap_or(0) };
    if calculate_rank_percentile(check_rank, entries).is_none() {
        return 0;
    }

    let population = entries as f64;
    let position = check_rank as f64;
    let headroom = position - 1.0;
    if headroom <= 0.0 {
        return 0;
    }

    let stats = lstats.unwrap_or(PotentialStatsInput {
        pb_observations: 0,
        runs_since_pb: 0,
        recent_sample_count: 0,
        trend: 1.0,
    });

    // 1. Point potential: each gained rank contributes one global point.
    let target_pct = expected_pct
        .filter(|v| v.is_finite())
        .unwrap_or(50.0)
        .clamp(0.0, 100.0);
    let target_rank = (population * ((100.0 - target_pct) / 100.0) - 1e-9)
        .ceil()
        .max(1.0);
    let mut base_potential = (position - target_rank).max(0.0);
    if !unplayed {
        base_potential = base_potential.max(headroom * 0.1);
    }

    // 4. Plateau penalty: real observed attempts beyond 20 runs without PB.
    let observations = stats.pb_observations as f64;
    let pb_ago = (stats.runs_since_pb as f64)
        .min(observations - 1.0)
        .max(0.0);
    let mut plateau_penalty = 1.0;
    if !unplayed && pb_ago > 20.0 {
        plateau_penalty -= 0.25 * (1.0 - (-(pb_ago - 20.0) / 20.0).exp());
    }

    // 5. Active learning: sparse histories stay neutral; evidence bounded to +/-10%.
    let samples = stats.recent_sample_count as f64;
    let confidence = ((samples - 4.0) / 6.0).clamp(0.0, 1.0);
    let trend = if stats.trend.is_finite() {
        stats.trend.clamp(0.9, 1.1)
    } else {
        1.0
    };
    let trend_factor = if unplayed {
        1.0
    } else {
        1.0 + confidence * (trend - 1.0)
    };

    // 6. Final potential: preserve fractional stretch opportunities at ranks 2-10.
    let potential = base_potential * plateau_penalty * trend_factor;
    if potential > 0.0 {
        let rounded = potential.round_ties_even() as i64;
        rounded.max(1).min(headroom as i64)
    } else {
        0
    }
}

fn interpolate(m: f64, points: &[(f64, f64)]) -> f64 {
    if points.is_empty() {
        return 0.0;
    }
    if m <= 0.0 {
        return points[0].1;
    }
    if m >= points[points.len() - 1].0 {
        return 0.0;
    }
    for pair in points.windows(2) {
        let (x1, y1) = pair[0];
        let (x2, y2) = pair[1];
        if m >= x1 && m <= x2 {
            return y1 - (m - x1) / (x2 - x1) * (y1 - y2);
        }
    }
    0.0
}

pub fn estimate_fetch_count(min_entries: u32) -> f64 {
    interpolate(min_entries as f64, SCENARIO_POPULARITY_DROP_OFF_POINTS)
}

pub fn estimate_matching_count(min_entries: u32) -> f64 {
    interpolate(min_entries as f64, SCENARIO_DISTRIBUTION_POINTS)
}

/// Natural sort key matching `script.js::getSortKey`:
/// numeric values (with `,`, `%`, leading `+`) sort before strings; empty values always sort last.
#[derive(Debug, Clone)]
pub enum NaturalSortKey {
    Number(f64),
    Text(String),
    Empty,
}

impl NaturalSortKey {
    pub fn parse(val: &str) -> Self {
        let s = val.trim();
        if s.is_empty() {
            return Self::Empty;
        }
        let mut clean = s.replace(',', "");
        if clean.ends_with('%') {
            clean.pop();
        }
        if let Some(rest) = clean.strip_prefix('+') {
            clean = rest.to_string();
        }
        if let Ok(num) = clean.parse::<f64>()
            && num.is_finite()
        {
            return Self::Number(num);
        }
        Self::Text(s.to_lowercase())
    }

    pub fn cmp_directional(&self, other: &Self, ascending: bool) -> Ordering {
        match (self, other) {
            (Self::Empty, Self::Empty) => Ordering::Equal,
            (Self::Empty, _) => Ordering::Greater,
            (_, Self::Empty) => Ordering::Less,
            (Self::Number(a), Self::Number(b)) => {
                let ord = a.total_cmp(b);
                if ascending { ord } else { ord.reverse() }
            }
            (Self::Text(a), Self::Text(b)) => {
                let ord = a.cmp(b);
                if ascending { ord } else { ord.reverse() }
            }
            (Self::Number(_), Self::Text(_)) => {
                if ascending {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (Self::Text(_), Self::Number(_)) => {
                if ascending {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
        }
    }
}

/// Format an integer with comma thousand separators (e.g. `1234567` -> `"1,234,567"`).
pub fn format_with_commas(value: i64) -> String {
    let neg = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}
