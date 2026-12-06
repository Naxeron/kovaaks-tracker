//! Incremental local KovaaK's CSV stats parsing (`* Stats.csv`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

use chrono::{Duration, Local, NaiveDateTime};
use serde::{Deserialize, Serialize};

use crate::scoring::PotentialStatsInput;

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

/// Summarize up to 10 recent runs, counting ties as unsuccessful attempts after the earliest PB.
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
        let avg_change = (scores[scores.len() - 1].1 - scores[0].1) / (scores.len() - 1) as f64;
        if max_score > 1.0 {
            trend = (1.0 + (avg_change / max_score) * 5.0).clamp(0.5, 2.0);
        }
    }
    (trend, runs_since_pb)
}

/// Record a valid score observation and report whether an older PB needs its subsequent runs recounted.
fn record_pb_observation(
    entry: &mut LocalStatRecord,
    score: f64,
    filename: &str,
    played_at: NaiveDateTime,
    previous_last_played: NaiveDateTime,
) -> bool {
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
        return observations > 0 && played_at <= previous_last_played;
    }
    if entry
        .best_score_file
        .as_deref()
        .is_some_and(|best_file| run_order(filename) > run_order(best_file))
    {
        entry.runs_since_pb += 1;
    }
    false
}

/// Read the numeric `Score:,<value>` line from a KovaaK's stats CSV file.
pub fn read_score_from_csv(path: &Path) -> Option<f64> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(128);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        if let Some(rest) = line.strip_prefix("Score:,") {
            let token = rest.split(',').next()?.trim();
            let val = token.parse::<f64>().ok()?;
            if val.is_finite() {
                return Some(val);
            }
            return None;
        }
    }
    None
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
}

/// Incrementally parse only unseen `* Stats.csv` files using previously cached records & filenames,
/// then compute dynamic `runs_today` from filenames within the last 24 hours.
pub fn parse_local_stats_incremental(
    stats_dir: &Path,
    cached_records: &mut HashMap<String, LocalStatRecord>,
    known_files: &mut HashSet<String>,
    now_local: Option<NaiveDateTime>,
) -> IncrementalStatsUpdate {
    let mut result = IncrementalStatsUpdate::default();
    if !stats_dir.exists() {
        log::warn!("Stats directory not found: {}", stats_dir.display());
        return result;
    }

    let current_files = match list_stats_files(stats_dir) {
        Ok(f) => f,
        Err(err) => {
            log::error!("Error listing stats directory '{}': {err}", stats_dir.display());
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

    for (dt, fname, sname) in sorted_new {
        let Some(score_val) = read_score_from_csv(&stats_dir.join(&fname)) else {
            // Incomplete or unreadable CSV: leave pending so a later call retries.
            continue;
        };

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
            });

        entry.count += 1;

        let last_played_dt = NaiveDateTime::parse_from_str(&entry.last_played, "%Y-%m-%dT%H:%M:%S")
            .unwrap_or(dt);
        if record_pb_observation(entry, score_val, &fname, dt, last_played_dt) {
            pb_recounts.insert(sname.clone());
        }
        if dt > last_played_dt {
            entry.last_played = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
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
        scores.push((dt, score_val));
        scores.sort_by_key(|(d, _)| *d);
        if scores.len() > 10 {
            scores.drain(0..scores.len() - 10);
        }

        let (trend, runs_since_recent_pb) = compute_trend_and_pb(&scores);
        entry.trend = trend;
        entry.runs_since_recent_pb = runs_since_recent_pb;
        entry.recent_scores = scores
            .iter()
            .map(|(d, v)| (d.format("%Y-%m-%dT%H:%M:%S").to_string(), *v))
            .collect();
        entry.recent_sample_count = scores.len() as u32;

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
    }

    // Build output stats map.
    for (sname, entry) in cached_records.iter() {
        let last_played = NaiveDateTime::parse_from_str(&entry.last_played, "%Y-%m-%dT%H:%M:%S")
            .unwrap_or(now_dt);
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
