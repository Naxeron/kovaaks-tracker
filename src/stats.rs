//! Incremental local KovaaK's CSV stats parsing (`* Stats.csv`),
//! full run metrics extraction, abort filtering, OLS clean trend, and median duration tracking.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

use chrono::{Duration, Local, NaiveDateTime, Timelike};
use serde::{Deserialize, Serialize};

use crate::scoring::PotentialStatsInput;

/// Detailed metrics extracted in a single pass from a KovaaK's `* Stats.csv` file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CsvRunMetrics {
    pub score: f64,
    /// Active wall-clock scenario duration in seconds (`filename_end - Challenge Start - Pause Duration`,
    /// falling back to `Fight Time` only when `Challenge Start` is unavailable).
    pub duration_secs: Option<f64>,
    pub fight_time_secs: Option<f64>,
    pub time_remaining_secs: Option<f64>,
    pub kills: Option<u32>,
    pub shots: Option<u32>,
    pub hits: Option<u32>,
    pub accuracy: Option<f64>,
    pub pause_count: Option<u32>,
    pub pause_duration_secs: Option<f64>,
    pub horiz_sens: Option<f64>,
    pub sens_scale: Option<String>,
    pub fov: Option<f64>,
    pub cm360: Option<f64>,
}

/// Append-only per-run row persisted into the `run_history` SQLite table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunHistoryRow {
    pub filename: String,
    pub scenario_name: String,
    pub played_at: String,
    pub score: f64,
    pub duration_secs: Option<f64>,
    pub time_remaining_secs: Option<f64>,
    pub kills: Option<u32>,
    pub shots: Option<u32>,
    pub hits: Option<u32>,
    pub accuracy: Option<f64>,
    pub pause_count: Option<u32>,
    pub pause_duration_secs: Option<f64>,
    pub is_pb: bool,
    pub is_aborted: bool,
    #[serde(default)]
    pub horiz_sens: Option<f64>,
    #[serde(default)]
    pub sens_scale: Option<String>,
    #[serde(default)]
    pub fov: Option<f64>,
    #[serde(default)]
    pub cm360: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalStatRecord {
    pub scenario_name: String,
    pub count: u32,
    pub last_played: String,
    pub recent_scores: Vec<(String, f64)>,
    pub trend: f64,
    pub runs_since_recent_pb: u32,
    pub best_score: Option<f64>,
    pub best_score_file: Option<String>,
    pub runs_since_pb: u32,
    pub pb_observations: u32,
    pub recent_sample_count: u32,
    #[serde(default)]
    pub recent_durations: Vec<f64>,
    #[serde(default)]
    pub recent_median_score: Option<f64>,
    #[serde(default)]
    pub aborted_count: u32,
    #[serde(default)]
    pub recent_cm360: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct LocalScenarioStats {
    pub count: u32,
    pub last_played: NaiveDateTime,
    pub trend: f64,
    pub runs_since_recent_pb: u32,
    pub best_score: Option<f64>,
    pub runs_since_pb: u32,
    pub pb_observations: u32,
    pub recent_sample_count: u32,
    pub runs_today: u32,
    pub median_duration_secs: Option<f64>,
    pub recent_median_score: Option<f64>,
    pub clean_recent_scores: Vec<f64>,
    pub aborted_count: u32,
    pub recent_cm360: Option<f64>,
}

/// Convert KovaaK's `(Horiz Sens, Sens Scale)` + `mouse_dpi` into physical `cm/360`.
pub fn compute_cm360(horiz_sens: f64, sens_scale: Option<&str>, mouse_dpi: u32) -> Option<f64> {
    if !horiz_sens.is_finite() || horiz_sens <= 0.0 || mouse_dpi == 0 {
        return None;
    }
    let scale = sens_scale.unwrap_or("").trim().to_ascii_lowercase();
    if scale.contains("cm/360") || scale == "cm360" || scale == "cm" {
        return (2.0..=250.0).contains(&horiz_sens).then_some(horiz_sens);
    }
    if scale.contains("in/360") || scale == "inch" || scale == "inches" {
        let cm = horiz_sens * 2.54;
        return (2.0..=250.0).contains(&cm).then_some(cm);
    }
    let yaw = if scale.contains("valorant") {
        0.07
    } else if scale.contains("overwatch")
        || scale.contains("cod")
        || scale.contains("warzone")
        || scale.contains("destiny")
    {
        0.0066
    } else if scale.contains("quake")
        || scale.contains("source")
        || scale.contains("cs")
        || scale.contains("apex")
        || scale.contains("tf2")
        || scale.contains("titanfall")
        || scale.contains("splitgate")
    {
        0.022
    } else if scale.contains("fortnite") && scale.contains("slider") {
        0.5555
    } else if scale.contains("fortnite") {
        0.005555
    } else if scale.contains("rainbow") || scale.contains("r6") || scale.contains("reflex") {
        0.005729578
    } else if scale.contains("diabotical") {
        0.0044
    } else if scale.contains("paladins") {
        0.011
    } else if scale.contains("marvel") {
        0.0175
    } else if scale.contains("pubg") {
        0.002222
    } else {
        return None;
    };
    let cm = (360.0 * 2.54) / (horiz_sens * yaw * mouse_dpi as f64);
    (cm.is_finite() && (2.0..=250.0).contains(&cm)).then_some(cm)
}

impl LocalScenarioStats {
    pub fn as_potential_input(&self) -> PotentialStatsInput {
        PotentialStatsInput {
            pb_observations: self.pb_observations,
            runs_since_pb: self.runs_since_pb,
            recent_sample_count: self.recent_sample_count,
            trend: self.trend,
        }
    }
}

/// Extract `(scenario_name, date_str, parsed_dt)` from `<scenario> - <mode> - YYYY.MM.DD-HH.MM.SS Stats.csv`.
pub fn parse_stats_filename(fname: &str) -> Option<(String, String, NaiveDateTime)> {
    let base = fname.strip_suffix(" Stats.csv")?;
    let mut parts = base.rsplitn(3, " - ");
    let date_str = parts.next()?;
    let _mode = parts.next()?;
    let sname = parts.next()?;
    let dt = NaiveDateTime::parse_from_str(date_str, "%Y.%m.%d-%H.%M.%S").ok()?;
    Some((sname.to_string(), date_str.to_string(), dt))
}

/// Order valid stat filenames chronologically, breaking timestamp ties stably by filename.
pub fn run_order(filename: &str) -> (&str, &str) {
    let base = filename.strip_suffix(" Stats.csv").unwrap_or(filename);
    let date_part = base.rsplit(" - ").next().unwrap_or("");
    (date_part, filename)
}

/// Compute the median of a slice of finite `f64` values.
pub fn median_f64(values: &[f64]) -> Option<f64> {
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        Some((sorted[mid - 1] + sorted[mid]) * 0.5)
    } else {
        Some(sorted[mid])
    }
}

/// Filter out legacy/retroactive outlier aborts from a small recent-scores buffer
/// (scores < 50% of `best_score` that sit within 25s of a neighbor, or < 35% of `best_score`).
fn filter_clean_recent_scores(
    scores: &[(NaiveDateTime, f64)],
    best_score: Option<f64>,
) -> Vec<(NaiveDateTime, f64)> {
    let Some(best) = best_score.filter(|&b| b > 0.0 && b.is_finite()) else {
        return scores.to_vec();
    };
    let mut clean = Vec::with_capacity(scores.len());
    for (idx, &(dt, val)) in scores.iter().enumerate() {
        if val <= 0.0 {
            continue;
        }
        if val < 0.35 * best {
            continue;
        }
        if val < 0.50 * best {
            let near_prev = idx > 0 && (dt - scores[idx - 1].0).num_seconds().abs() < 25;
            let near_next =
                idx + 1 < scores.len() && (scores[idx + 1].0 - dt).num_seconds().abs() < 25;
            if near_prev || near_next {
                continue;
            }
        }
        clean.push((dt, val));
    }
    clean
}

/// Summarize up to 10 recent clean runs using an OLS linear slope (far less sensitive
/// to single first/last-run outliers than `(last - first) / (n - 1)`), and count
/// unsuccessful attempts after the earliest recent PB.
pub fn compute_trend_and_pb(scores: &[(NaiveDateTime, f64)]) -> (f64, u32) {
    let mut trend = 1.0;
    let mut runs_since_pb = 0u32;
    if scores.len() >= 2 {
        let max_score = scores
            .iter()
            .map(|(_, s)| *s)
            .fold(f64::NEG_INFINITY, f64::max);
        let first_max_idx = scores
            .iter()
            .position(|(_, s)| *s == max_score)
            .unwrap_or(0);
        runs_since_pb = (scores.len() - 1 - first_max_idx) as u32;

        let n = scores.len() as f64;
        let mean_x = (n - 1.0) * 0.5;
        let mean_y = scores.iter().map(|(_, s)| *s).sum::<f64>() / n;
        let mut sxx = 0.0;
        let mut sxy = 0.0;
        for (i, &(_, y)) in scores.iter().enumerate() {
            let dx = i as f64 - mean_x;
            sxx += dx * dx;
            sxy += dx * (y - mean_y);
        }
        let slope = if sxx > 1e-12 { sxy / sxx } else { 0.0 };
        if max_score > 1.0 {
            trend = (1.0 + (slope / max_score) * 5.0).clamp(0.5, 2.0);
        }
    }
    (trend, runs_since_pb)
}

/// Heuristic detector for aborted / early-restarted KovaaK's runs so they do not
/// pollute PB counts, run durations, readiness, or score trends.
pub fn is_aborted_run(
    metrics: &CsvRunMetrics,
    prev_run_dt: Option<NaiveDateTime>,
    current_dt: NaiveDateTime,
    current_best_score: Option<f64>,
) -> bool {
    if !metrics.score.is_finite() || metrics.score <= 0.0 {
        return true;
    }

    if let (Some(dur), Some(rem)) = (metrics.duration_secs, metrics.time_remaining_secs) {
        if dur < 3.0 && rem > 5.0 {
            return true;
        }
        let total = dur + rem;
        if rem > 5.0 && total > 10.0 && dur < 0.5 * total {
            let zero_kills = metrics.kills == Some(0);
            let low_vs_pb =
                current_best_score.is_some_and(|b| b > 0.0 && metrics.score < 0.5 * b);
            if zero_kills || low_vs_pb {
                return true;
            }
        }
    }

    if let Some(best) = current_best_score
        && best > 0.0
        && metrics.score < 0.5 * best
        && let Some(prev) = prev_run_dt
    {
        let gap = (current_dt - prev).num_seconds();
        if (0..25).contains(&gap) {
            return true;
        }
    }

    false
}

/// Record a valid clean score observation and report `(is_pb, needs_pb_recount)`.
fn record_pb_observation(
    entry: &mut LocalStatRecord,
    score: f64,
    filename: &str,
    played_at: NaiveDateTime,
    previous_last_played: NaiveDateTime,
) -> (bool, bool) {
    let observations = entry.pb_observations;
    entry.pb_observations = observations + 1;
    let improves = entry.best_score.is_none_or(|best| score > best);
    let earlier_tie = entry.best_score == Some(score)
        && entry
            .best_score_file
            .as_deref()
            .is_some_and(|best_file| run_order(filename) < run_order(best_file));
    if improves || earlier_tie {
        entry.best_score = Some(score);
        entry.best_score_file = Some(filename.to_string());
        entry.runs_since_pb = 0;
        let needs_recount = observations > 0 && played_at <= previous_last_played;
        return (improves, needs_recount);
    }
    if entry
        .best_score_file
        .as_deref()
        .is_some_and(|best_file| run_order(filename) > run_order(best_file))
    {
        entry.runs_since_pb += 1;
    }
    (false, false)
}

fn parse_first_f64(rest: &str) -> Option<f64> {
    let token = rest.split(',').next()?.trim();
    let val = token.parse::<f64>().ok()?;
    val.is_finite().then_some(val)
}

fn parse_first_u32(rest: &str) -> Option<u32> {
    let token = rest.split(',').next()?.trim();
    if let Ok(v) = token.parse::<u32>() {
        return Some(v);
    }
    let f = token.parse::<f64>().ok()?;
    (f.is_finite() && f >= 0.0).then_some(f.round() as u32)
}

/// Parse `HH:MM:SS` or `HH:MM:SS.fff` time-of-day into seconds since midnight.
pub fn parse_hms_seconds(raw: &str) -> Option<f64> {
    let token = raw.split(',').next()?.trim();
    let mut parts = token.split(':');
    let h: f64 = parts.next()?.trim().parse().ok()?;
    let m: f64 = parts.next()?.trim().parse().ok()?;
    let s: f64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some()
        || !h.is_finite()
        || !m.is_finite()
        || !s.is_finite()
        || !(0.0..24.0).contains(&h)
        || !(0.0..60.0).contains(&m)
        || !(0.0..60.5).contains(&s)
    {
        return None;
    }
    Some(h * 3600.0 + m * 60.0 + s)
}

/// Compute active wall-clock duration from `Challenge Start` and the CSV filename's end timestamp,
/// handling midnight rollover and subtracting `Pause Duration`.
pub fn compute_wall_clock_duration(
    challenge_start_secs: f64,
    end_dt: NaiveDateTime,
    pause_duration_secs: Option<f64>,
) -> Option<f64> {
    let end_tod = (end_dt.hour() * 3600 + end_dt.minute() * 60 + end_dt.second()) as f64;
    let mut elapsed = end_tod - challenge_start_secs;
    if elapsed < -10.0 {
        elapsed += 86_400.0;
    } else if elapsed < 0.0 {
        elapsed = 0.0;
    }
    let pause = pause_duration_secs.unwrap_or(0.0).max(0.0);
    let active = (elapsed - pause).max(0.0);
    // Reject implausible spans (> 30 min) that could indicate clock/timezone skew.
    (active.is_finite() && active <= 1800.0).then_some(active)
}

/// Read full run metrics from a KovaaK's `* Stats.csv` file in a single streaming pass.
/// Returns `None` if the file is unreadable or has no finite `Score:,<value>` line yet.
pub fn read_run_metrics_from_csv(path: &Path) -> Option<CsvRunMetrics> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(256);

    let file_end_dt = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(parse_stats_filename)
        .map(|(_, _, dt)| dt);

    let mut score: Option<f64> = None;
    let mut fight_time_secs: Option<f64> = None;
    let mut challenge_start_secs: Option<f64> = None;
    let mut time_remaining_secs: Option<f64> = None;
    let mut kills: Option<u32> = None;
    let mut pause_count: Option<u32> = None;
    let mut pause_duration_secs: Option<f64> = None;
    let mut horiz_sens: Option<f64> = None;
    let mut sens_scale: Option<String> = None;
    let mut fov: Option<f64> = None;
    let mut explicit_cm360: Option<f64> = None;
    let mut csv_dpi: Option<u32> = None;
    let mut dmg_done_footer: Option<f64> = None;
    let mut dmg_possible_footer: Option<f64> = None;
    let mut efficiency_footer: Option<f64> = None;

    let mut in_weapon_table = false;
    let mut total_shots: u32 = 0;
    let mut total_hits: u32 = 0;
    let mut has_weapon_rows = false;
    let mut weapon_dmg_done = 0.0f64;
    let mut weapon_dmg_possible = 0.0f64;

    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        let line_cow = String::from_utf8_lossy(&buf);
        let line = line_cow.trim_end_matches(['\r', '\n']);

        if in_weapon_table {
            if line.trim().is_empty() {
                in_weapon_table = false;
                continue;
            }
            let cols: Vec<&str> = line.split(',').collect();
            if cols.len() >= 3
                && let (Ok(shots), Ok(hits)) = (
                    cols[1].trim().parse::<f64>(),
                    cols[2].trim().parse::<f64>(),
                )
                && shots.is_finite()
                && hits.is_finite()
                && shots >= 0.0
                && hits >= 0.0
            {
                has_weapon_rows = true;
                total_shots = total_shots.saturating_add(shots.round() as u32);
                total_hits = total_hits.saturating_add(hits.round() as u32);
                if cols.len() >= 5
                    && let (Ok(dd), Ok(dp)) = (
                        cols[3].trim().parse::<f64>(),
                        cols[4].trim().parse::<f64>(),
                    )
                    && dd.is_finite()
                    && dp.is_finite()
                    && dd >= 0.0
                    && dp >= 0.0
                {
                    weapon_dmg_done += dd;
                    weapon_dmg_possible += dp;
                }
                continue;
            } else {
                in_weapon_table = false;
            }
        }

        if line.starts_with("Weapon,Shots,Hits") {
            in_weapon_table = true;
            continue;
        }

        if let Some(rest) = line.strip_prefix("Score:,") {
            score = parse_first_f64(rest);
        } else if let Some(rest) = line.strip_prefix("Challenge Start:,") {
            challenge_start_secs = parse_hms_seconds(rest);
        } else if let Some(rest) = line.strip_prefix("Fight Time:,") {
            fight_time_secs = parse_first_f64(rest).filter(|&v| v >= 0.0);
        } else if let Some(rest) = line.strip_prefix("Time Remaining:,") {
            time_remaining_secs = parse_first_f64(rest).filter(|&v| v >= 0.0);
        } else if let Some(rest) = line.strip_prefix("Kills:,") {
            kills = parse_first_u32(rest);
        } else if let Some(rest) = line.strip_prefix("Damage Done:,") {
            dmg_done_footer = parse_first_f64(rest).filter(|&v| v >= 0.0);
        } else if let Some(rest) = line.strip_prefix("Damage Possible:,") {
            dmg_possible_footer = parse_first_f64(rest).filter(|&v| v >= 0.0);
        } else if let Some(rest) = line.strip_prefix("Efficiency:,") {
            efficiency_footer = parse_first_f64(rest).filter(|&v| v >= 0.0);
        } else if let Some(rest) = line.strip_prefix("Pause Count:,") {
            pause_count = parse_first_u32(rest);
        } else if let Some(rest) = line.strip_prefix("Pause Duration:,") {
            pause_duration_secs = parse_first_f64(rest).filter(|&v| v >= 0.0);
        } else if let Some(rest) = line.strip_prefix("Horiz Sens:,") {
            horiz_sens = parse_first_f64(rest).filter(|&v| v > 0.0);
        } else if let Some(rest) = line.strip_prefix("Sens Scale:,") {
            let tok = rest.split(',').next().unwrap_or("").trim();
            if !tok.is_empty() {
                sens_scale = Some(tok.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("FOV:,") {
            fov = parse_first_f64(rest).filter(|&v| (20.0..=180.0).contains(&v));
        } else if let Some(rest) = line
            .strip_prefix("cm/360:,")
            .or_else(|| line.strip_prefix("CM/360:,"))
            .or_else(|| line.strip_prefix("cm360:,"))
        {
            explicit_cm360 = parse_first_f64(rest).filter(|&v| (2.0..=250.0).contains(&v));
        } else if let Some(rest) = line.strip_prefix("DPI:,") {
            csv_dpi = parse_first_u32(rest).filter(|&d| (100..=32_000).contains(&d));
        }
    }

    let score = score?;
    let shots = has_weapon_rows.then_some(total_shots);
    let hits = has_weapon_rows.then_some(total_hits);

    // Prefer true wall-clock challenge length over `Fight Time` (which KovaaK's logs as
    // cumulative active bot-engagement time, under-reporting clicking and over-reporting multi-bot maps).
    let wall_duration = match (challenge_start_secs, file_end_dt) {
        (Some(start_s), Some(end_dt)) => {
            compute_wall_clock_duration(start_s, end_dt, pause_duration_secs)
        }
        _ => None,
    };
    let duration_secs = wall_duration.or(fight_time_secs);

    let accuracy = if total_shots > 0 {
        Some((total_hits as f64 / total_shots as f64).clamp(0.0, 1.0))
    } else if weapon_dmg_possible > 0.0 {
        Some((weapon_dmg_done / weapon_dmg_possible).clamp(0.0, 1.0))
    } else if let (Some(dd), Some(dp)) = (dmg_done_footer, dmg_possible_footer)
        && dp > 0.0
    {
        Some((dd / dp).clamp(0.0, 1.0))
    } else if let Some(eff) = efficiency_footer {
        if eff <= 1.0 {
            Some(eff.clamp(0.0, 1.0))
        } else if eff <= 100.0 {
            Some((eff / 100.0).clamp(0.0, 1.0))
        } else {
            None
        }
    } else {
        None
    };

    let cm360 = explicit_cm360.or_else(|| {
        let hs = horiz_sens?;
        if let Some(dpi) = csv_dpi {
            compute_cm360(hs, sens_scale.as_deref(), dpi)
        } else if sens_scale
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains("cm/360") || s.eq_ignore_ascii_case("cm360"))
        {
            compute_cm360(hs, sens_scale.as_deref(), 800)
        } else {
            None
        }
    });

    Some(CsvRunMetrics {
        score,
        duration_secs,
        fight_time_secs,
        time_remaining_secs,
        kills,
        shots,
        hits,
        accuracy,
        pause_count,
        pause_duration_secs,
        horiz_sens,
        sens_scale,
        fov,
        cm360,
    })
}

/// Read only the numeric `Score:,<value>` line from a KovaaK's stats CSV file.
pub fn read_score_from_csv(path: &Path) -> Option<f64> {
    read_run_metrics_from_csv(path).map(|m| m.score)
}

/// List all `* Stats.csv` filenames in `stats_dir`.
pub fn list_stats_files(stats_dir: &Path) -> Result<HashSet<String>, std::io::Error> {
    let mut files = HashSet::new();
    for entry in fs::read_dir(stats_dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        if s.ends_with(" Stats.csv") {
            files.insert(s.to_string());
        }
    }
    Ok(files)
}

#[derive(Debug, Default)]
pub struct IncrementalStatsUpdate {
    pub stats: HashMap<String, LocalScenarioStats>,
    pub updated_records: Vec<LocalStatRecord>,
    pub newly_parsed_files: Vec<String>,
    pub new_run_rows: Vec<RunHistoryRow>,
}

/// Incrementally parse only unseen `* Stats.csv` files using previously cached records & filenames,
/// filter aborted/restarted runs from PB/trend/duration metrics, emit full `RunHistoryRow`s,
/// and compute dynamic `runs_today` from filenames within the last 24 hours.
pub fn parse_local_stats_incremental(
    stats_dir: &Path,
    cached_records: &mut HashMap<String, LocalStatRecord>,
    known_files: &mut HashSet<String>,
    now_local: Option<NaiveDateTime>,
) -> IncrementalStatsUpdate {
    parse_local_stats_incremental_with_dpi(stats_dir, cached_records, known_files, now_local, 800)
}

/// Same as [`parse_local_stats_incremental`], converting CSV `(Horiz Sens, Sens Scale)` to `cm/360`
/// with `mouse_dpi` whenever the CSV doesn't report `cm/360` directly.
pub fn parse_local_stats_incremental_with_dpi(
    stats_dir: &Path,
    cached_records: &mut HashMap<String, LocalStatRecord>,
    known_files: &mut HashSet<String>,
    now_local: Option<NaiveDateTime>,
    mouse_dpi: u32,
) -> IncrementalStatsUpdate {
    let mut result = IncrementalStatsUpdate::default();
    if !stats_dir.exists() {
        log::warn!("Stats directory not found: {}", stats_dir.display());
        return result;
    }

    let current_files = match list_stats_files(stats_dir) {
        Ok(f) => f,
        Err(err) => {
            log::error!(
                "Error listing stats directory '{}': {err}",
                stats_dir.display()
            );
            return result;
        }
    };

    let now_dt = now_local.unwrap_or_else(|| Local::now().naive_local());

    let mut sorted_new: Vec<(NaiveDateTime, String, String)> = current_files
        .iter()
        .filter(|fname| !known_files.contains(*fname))
        .filter_map(|fname| {
            let (sname, _, dt) = parse_stats_filename(fname)?;
            Some((dt, fname.clone(), sname))
        })
        .collect();
    sorted_new.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut touched_scenarios: HashSet<String> = HashSet::new();
    let mut pb_recounts: HashSet<String> = HashSet::new();
    let mut parsed_files: Vec<String> = Vec::new();
    let mut aborted_new_files: HashSet<String> = HashSet::new();
    let mut new_run_rows: Vec<RunHistoryRow> = Vec::new();

    for (dt, fname, sname) in sorted_new {
        let Some(metrics) = read_run_metrics_from_csv(&stats_dir.join(&fname)) else {
            // Incomplete or unreadable CSV: leave pending so a later call retries.
            continue;
        };

        let existing_best = cached_records.get(&sname).and_then(|e| e.best_score);
        let prev_dt = cached_records.get(&sname).and_then(|e| {
            NaiveDateTime::parse_from_str(&e.last_played, "%Y-%m-%dT%H:%M:%S").ok()
        });
        let aborted = is_aborted_run(&metrics, prev_dt, dt, existing_best);

        let entry = cached_records
            .entry(sname.clone())
            .or_insert_with(|| LocalStatRecord {
                scenario_name: sname.clone(),
                count: 0,
                last_played: dt.format("%Y-%m-%dT%H:%M:%S").to_string(),
                recent_scores: Vec::new(),
                trend: 1.0,
                runs_since_recent_pb: 0,
                best_score: None,
                best_score_file: None,
                runs_since_pb: 0,
                pb_observations: 0,
                recent_sample_count: 0,
                recent_durations: Vec::new(),
                recent_median_score: None,
                aborted_count: 0,
                recent_cm360: None,
            });

        let last_played_dt = NaiveDateTime::parse_from_str(&entry.last_played, "%Y-%m-%dT%H:%M:%S")
            .unwrap_or(dt);

        let resolved_cm360 = metrics.cm360.or_else(|| {
            metrics
                .horiz_sens
                .and_then(|hs| compute_cm360(hs, metrics.sens_scale.as_deref(), mouse_dpi))
        });

        let mut is_pb = false;
        if aborted {
            entry.aborted_count = entry.aborted_count.saturating_add(1);
            aborted_new_files.insert(fname.clone());
        } else {
            entry.count += 1;
            if let Some(cm) = resolved_cm360 {
                entry.recent_cm360 = Some(cm);
            }
            let (pb_now, needs_recount) =
                record_pb_observation(entry, metrics.score, &fname, dt, last_played_dt);
            is_pb = pb_now;
            if needs_recount {
                pb_recounts.insert(sname.clone());
            }
            if dt > last_played_dt {
                entry.last_played = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
            }

            if let Some(dur) = metrics.duration_secs
                && dur >= 3.0
                && dur.is_finite()
            {
                entry.recent_durations.push(dur);
                if entry.recent_durations.len() > 15 {
                    let excess = entry.recent_durations.len() - 15;
                    entry.recent_durations.drain(0..excess);
                }
            }

            let mut scores: Vec<(NaiveDateTime, f64)> = entry
                .recent_scores
                .iter()
                .filter_map(|(d_str, val)| {
                    NaiveDateTime::parse_from_str(d_str, "%Y-%m-%dT%H:%M:%S")
                        .ok()
                        .map(|d| (d, *val))
                })
                .collect();
            scores.push((dt, metrics.score));
            scores.sort_by_key(|(d, _)| *d);
            if scores.len() > 10 {
                scores.drain(0..scores.len() - 10);
            }

            let clean_scores = filter_clean_recent_scores(&scores, entry.best_score);
            let (trend, runs_since_recent_pb) = compute_trend_and_pb(&clean_scores);
            entry.trend = trend;
            entry.runs_since_recent_pb = runs_since_recent_pb;
            entry.recent_scores = clean_scores
                .iter()
                .map(|(d, v)| (d.format("%Y-%m-%dT%H:%M:%S").to_string(), *v))
                .collect();
            entry.recent_sample_count = clean_scores.len() as u32;
            let raw_vals: Vec<f64> = clean_scores.iter().map(|(_, v)| *v).collect();
            entry.recent_median_score = median_f64(&raw_vals);
        }

        new_run_rows.push(RunHistoryRow {
            filename: fname.clone(),
            scenario_name: sname.clone(),
            played_at: dt.format("%Y-%m-%dT%H:%M:%S").to_string(),
            score: metrics.score,
            duration_secs: metrics.duration_secs,
            time_remaining_secs: metrics.time_remaining_secs,
            kills: metrics.kills,
            shots: metrics.shots,
            hits: metrics.hits,
            accuracy: metrics.accuracy,
            pause_count: metrics.pause_count,
            pause_duration_secs: metrics.pause_duration_secs,
            is_pb,
            is_aborted: aborted,
            horiz_sens: metrics.horiz_sens,
            sens_scale: metrics.sens_scale,
            fov: metrics.fov,
            cm360: resolved_cm360,
        });

        touched_scenarios.insert(sname);
        parsed_files.push(fname);
    }

    if !parsed_files.is_empty() {
        for fname in &parsed_files {
            known_files.insert(fname.clone());
        }
        if !pb_recounts.is_empty() {
            for sname in &pb_recounts {
                if let Some(entry) = cached_records.get_mut(sname) {
                    entry.runs_since_pb = 0;
                }
            }
            for known_file in known_files.iter() {
                if aborted_new_files.contains(known_file) {
                    continue;
                }
                if let Some((sname, _, _)) = parse_stats_filename(known_file)
                    && pb_recounts.contains(&sname)
                    && let Some(entry) = cached_records.get_mut(&sname)
                    && let Some(best_file) = entry.best_score_file.as_deref()
                    && run_order(known_file) > run_order(best_file)
                {
                    entry.runs_since_pb += 1;
                }
            }
        }
        result.updated_records = touched_scenarios
            .into_iter()
            .filter_map(|s| cached_records.get(&s).cloned())
            .collect();
        result.newly_parsed_files = parsed_files;
        result.new_run_rows = new_run_rows;
    }

    // Build output stats map.
    for (sname, entry) in cached_records.iter() {
        let last_played = NaiveDateTime::parse_from_str(&entry.last_played, "%Y-%m-%dT%H:%M:%S")
            .unwrap_or(now_dt);
        let clean_vals: Vec<f64> = entry.recent_scores.iter().map(|(_, v)| *v).collect();
        let recent_median_score = entry
            .recent_median_score
            .or_else(|| median_f64(&clean_vals));
        let median_duration_secs = median_f64(&entry.recent_durations);
        result.stats.insert(
            sname.clone(),
            LocalScenarioStats {
                count: entry.count,
                last_played,
                trend: entry.trend,
                runs_since_recent_pb: entry.runs_since_recent_pb,
                best_score: entry.best_score,
                runs_since_pb: entry.runs_since_pb,
                pb_observations: entry.pb_observations,
                recent_sample_count: entry.recent_sample_count,
                runs_today: 0,
                median_duration_secs,
                recent_median_score,
                clean_recent_scores: clean_vals,
                aborted_count: entry.aborted_count,
                recent_cm360: entry.recent_cm360,
            },
        );
    }

    // Dynamic `runs_today` from filenames within the last 24 hours (no file opens).
    let yesterday = now_dt - Duration::days(1);
    let today_str = now_dt.format("%Y.%m.%d").to_string();
    let yesterday_str = yesterday.format("%Y.%m.%d").to_string();

    for fname in current_files.intersection(known_files) {
        if (fname.contains(&today_str) || fname.contains(&yesterday_str))
            && let Some((sname, _, dt)) = parse_stats_filename(fname)
            && (now_dt - dt).num_seconds() < 86_400
            && let Some(stat) = result.stats.get_mut(&sname)
        {
            stat.runs_today += 1;
        }
    }

    result
}
