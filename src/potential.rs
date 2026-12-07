//! Self-calibrating Potential v2 scoring engine, live-editable JSON profile, and breakdown model.
//!
//! Fits a per-user logit-population skill curve (`logit(pct) = a + b * log10(entries)`),
//! fine-grained scenario name sub-tags, and leave-one-out friend-anchored collaborative filtering,
//! plus free local score-density (tie walls & score leverage), duration normalization (`pts/min`),
//! PB readiness, clean score trend, and plateau decay.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::db::{FriendScore, ScenarioRecord, ScoreEventRecord, ScoreRecord};
use crate::scoring::{calculate_rank_percentile, clean_aim_type};
use crate::stats::LocalScenarioStats;

pub const POTENTIAL_PROFILE_FILENAME: &str = "potential_profile.json";

fn default_profile_name() -> String {
    "Balanced Climb".to_string()
}
fn default_one() -> f64 {
    1.0
}
fn default_true() -> bool {
    true
}
fn default_subtag_prior() -> f64 {
    15.0
}
fn default_min_friend_overlap() -> usize {
    10
}
fn default_friend_prior_precision() -> f64 {
    0.8
}
fn default_stretch_floor() -> f64 {
    0.10
}
fn default_tie_wall_weight() -> f64 {
    0.6
}
fn default_leverage_weight() -> f64 {
    0.25
}
fn default_ref_duration() -> f64 {
    60.0
}
fn default_plateau_start() -> u32 {
    3
}
fn default_plateau_decay() -> f64 {
    6.0
}
fn default_plateau_max_penalty() -> f64 {
    0.65
}
fn default_readiness_weight() -> f64 {
    0.15
}
fn default_trend_weight() -> f64 {
    0.10
}
fn default_unplayed_capture_rate() -> f64 {
    0.75
}
fn default_capture_logit_center() -> f64 {
    1.55
}

/// Built-in 1-click climbing presets for `PotentialProfile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClimbPreset {
    Balanced,
    MaxVelocity,
    PbPush,
}

impl ClimbPreset {
    pub const ALL: [ClimbPreset; 3] = [
        ClimbPreset::Balanced,
        ClimbPreset::MaxVelocity,
        ClimbPreset::PbPush,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ClimbPreset::Balanced => "Balanced",
            ClimbPreset::MaxVelocity => "Velocity",
            ClimbPreset::PbPush => "PB Push",
        }
    }

    pub fn profile_name(self) -> &'static str {
        match self {
            ClimbPreset::Balanced => "Balanced Climb",
            ClimbPreset::MaxVelocity => "Max Velocity",
            ClimbPreset::PbPush => "PB Push",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ClimbPreset::Balanced => {
                "Expected pts/min with single-run capture odds and 3-run plateau rotation"
            }
            ClimbPreset::MaxVelocity => {
                "Favor 1-run unplayed wins and fast 2-run rotation for maximum pts/hr"
            }
            ClimbPreset::PbPush => {
                "Focus on high-headroom played scenarios, tie walls, and friend snipes"
            }
        }
    }

    pub fn to_profile(self) -> PotentialProfile {
        match self {
            ClimbPreset::Balanced => PotentialProfile::default(),
            ClimbPreset::MaxVelocity => PotentialProfile {
                name: self.profile_name().to_string(),
                unplayed_multiplier: 1.35,
                played_capture_weight: 1.0,
                unplayed_capture_rate: 0.80,
                capture_logit_center: 1.90,
                tie_wall_weight: 0.80,
                leverage_weight: 0.30,
                plateau_start_runs: 2,
                plateau_decay_runs: 4.0,
                plateau_max_penalty: 0.75,
                ..PotentialProfile::default()
            },
            ClimbPreset::PbPush => PotentialProfile {
                name: self.profile_name().to_string(),
                friend_anchor_weight: 1.25,
                unplayed_multiplier: 0.65,
                played_capture_weight: 0.35,
                unplayed_capture_rate: 0.75,
                capture_logit_center: 1.30,
                tie_wall_weight: 1.0,
                leverage_weight: 0.40,
                plateau_start_runs: 5,
                plateau_decay_runs: 10.0,
                plateau_max_penalty: 0.50,
                ..PotentialProfile::default()
            },
        }
    }
}

/// Live-editable configuration for the Potential v2 formula (`data/potential_profile.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PotentialProfile {
    #[serde(default = "default_profile_name")]
    pub name: String,

    /// Blend weight (0.0..=1.0) for the self-calibrated logit-population curve vs flat category mean.
    #[serde(default = "default_one")]
    pub population_curve_weight: f64,

    /// Weight (0.0..=1.0) of fine-grained scenario name sub-tag adjustments.
    #[serde(default = "default_one")]
    pub subtag_weight: f64,

    /// Bayesian shrinkage prior count for sub-tag residuals.
    #[serde(default = "default_subtag_prior")]
    pub subtag_prior: f64,

    /// Weight (0.0..=2.0) of friend-anchored collaborative filtering in logit space.
    #[serde(default = "default_one")]
    pub friend_anchor_weight: f64,

    /// Minimum shared played scenarios with a friend before using their percentile offset.
    #[serde(default = "default_min_friend_overlap")]
    pub min_friend_overlap: usize,

    /// Prior precision anchoring friend consensus back toward the population + sub-tag baseline.
    #[serde(default = "default_friend_prior_precision")]
    pub friend_prior_precision: f64,

    /// Multiplier for genuinely unplayed scenarios (1.0 = full expected points, <1.0 = discount).
    #[serde(default = "default_one")]
    pub unplayed_multiplier: f64,

    /// Minimum stretch target as a fraction of remaining headroom `(rank - 1)` when already above baseline.
    #[serde(default = "default_stretch_floor")]
    pub stretch_floor: f64,

    /// Tie-wall priority weight (0.0..=2.0) when a friend shares your exact score at a better rank.
    #[serde(default = "default_tie_wall_weight")]
    pub tie_wall_weight: f64,

    /// Local score-leverage weight (0.0..=1.0) from nearby friends (+0.2%..+10% higher score).
    #[serde(default = "default_leverage_weight")]
    pub leverage_weight: f64,

    /// Scale Potential toward points-per-minute when local CSV scenario duration is known.
    #[serde(default = "default_true")]
    pub duration_normalize: bool,

    /// Reference duration in seconds corresponding to a 1.0x multiplier (default 60s).
    #[serde(default = "default_ref_duration")]
    pub reference_duration_secs: f64,

    /// Clean runs since PB before plateau penalty begins.
    #[serde(default = "default_plateau_start")]
    pub plateau_start_runs: u32,

    /// Exponential decay scale (clean runs) for plateau penalty.
    #[serde(default = "default_plateau_decay")]
    pub plateau_decay_runs: f64,

    /// Maximum fractional plateau penalty (0.0..=0.85).
    #[serde(default = "default_plateau_max_penalty")]
    pub plateau_max_penalty: f64,

    /// Weight (0.0..=0.5) for PB readiness (`clean_recent_median / true_pb`).
    #[serde(default = "default_readiness_weight")]
    pub readiness_weight: f64,

    /// Maximum ± fractional adjustment from clean recent score trend (>= 5 clean runs).
    #[serde(default = "default_trend_weight")]
    pub trend_weight: f64,

    /// Guard against treating unsynced `user_played_lids` entries as unplayed jackpots.
    #[serde(default = "default_true")]
    pub guard_unsynced_played: bool,

    /// Weight (0.0..=1.0) of single-run `E[pts/run]` capture probability vs raw target gap.
    #[serde(default = "default_one")]
    pub played_capture_weight: f64,

    /// Expected first-run capture fraction on unplayed scenarios (default 0.75).
    #[serde(default = "default_unplayed_capture_rate")]
    pub unplayed_capture_rate: f64,

    /// Logit gap `dL = expected_logit - current_logit` at the midpoint of played capture odds.
    #[serde(default = "default_capture_logit_center")]
    pub capture_logit_center: f64,
}

impl Default for PotentialProfile {
    fn default() -> Self {
        Self {
            name: default_profile_name(),
            population_curve_weight: default_one(),
            subtag_weight: default_one(),
            subtag_prior: default_subtag_prior(),
            friend_anchor_weight: default_one(),
            min_friend_overlap: default_min_friend_overlap(),
            friend_prior_precision: default_friend_prior_precision(),
            unplayed_multiplier: default_one(),
            stretch_floor: default_stretch_floor(),
            tie_wall_weight: default_tie_wall_weight(),
            leverage_weight: default_leverage_weight(),
            duration_normalize: default_true(),
            reference_duration_secs: default_ref_duration(),
            plateau_start_runs: default_plateau_start(),
            plateau_decay_runs: default_plateau_decay(),
            plateau_max_penalty: default_plateau_max_penalty(),
            readiness_weight: default_readiness_weight(),
            trend_weight: default_trend_weight(),
            guard_unsynced_played: default_true(),
            played_capture_weight: default_one(),
            unplayed_capture_rate: default_unplayed_capture_rate(),
            capture_logit_center: default_capture_logit_center(),
        }
    }
}

impl PotentialProfile {
    /// Sanitize all numeric fields to finite, safe ranges.
    pub fn sanitized(mut self) -> Self {
        if self.name.trim().is_empty() {
            self.name = default_profile_name();
        }
        self.population_curve_weight = clean_clamp(self.population_curve_weight, 0.0, 1.0, 1.0);
        self.subtag_weight = clean_clamp(self.subtag_weight, 0.0, 1.0, 1.0);
        self.subtag_prior = clean_clamp(self.subtag_prior, 1.0, 200.0, 15.0);
        self.friend_anchor_weight = clean_clamp(self.friend_anchor_weight, 0.0, 2.0, 1.0);
        self.min_friend_overlap = self.min_friend_overlap.clamp(2, 200);
        self.friend_prior_precision = clean_clamp(self.friend_prior_precision, 0.05, 20.0, 0.8);
        self.unplayed_multiplier = clean_clamp(self.unplayed_multiplier, 0.0, 2.0, 1.0);
        self.stretch_floor = clean_clamp(self.stretch_floor, 0.0, 0.5, 0.10);
        self.tie_wall_weight = clean_clamp(self.tie_wall_weight, 0.0, 2.0, 0.6);
        self.leverage_weight = clean_clamp(self.leverage_weight, 0.0, 1.0, 0.25);
        self.reference_duration_secs = clean_clamp(self.reference_duration_secs, 10.0, 300.0, 60.0);
        self.plateau_start_runs = self.plateau_start_runs.clamp(1, 200);
        self.plateau_decay_runs = clean_clamp(self.plateau_decay_runs, 1.0, 200.0, 6.0);
        self.plateau_max_penalty = clean_clamp(self.plateau_max_penalty, 0.0, 0.85, 0.65);
        self.readiness_weight = clean_clamp(self.readiness_weight, 0.0, 0.5, 0.15);
        self.trend_weight = clean_clamp(self.trend_weight, 0.0, 0.3, 0.10);
        self.played_capture_weight = clean_clamp(self.played_capture_weight, 0.0, 1.0, 1.0);
        self.unplayed_capture_rate = clean_clamp(self.unplayed_capture_rate, 0.25, 1.25, 0.75);
        self.capture_logit_center = clean_clamp(self.capture_logit_center, 0.40, 2.80, 1.55);
        self
    }

    /// Return the matching built-in preset if this profile corresponds to one.
    pub fn matching_preset(&self) -> Option<ClimbPreset> {
        for preset in ClimbPreset::ALL {
            let p = preset.to_profile();
            let same_params = (self.unplayed_multiplier - p.unplayed_multiplier).abs() < 1e-6
                && (self.played_capture_weight - p.played_capture_weight).abs() < 1e-6
                && (self.unplayed_capture_rate - p.unplayed_capture_rate).abs() < 1e-6
                && (self.capture_logit_center - p.capture_logit_center).abs() < 1e-6
                && self.plateau_start_runs == p.plateau_start_runs
                && (self.plateau_decay_runs - p.plateau_decay_runs).abs() < 1e-6
                && (self.plateau_max_penalty - p.plateau_max_penalty).abs() < 1e-6
                && (self.friend_anchor_weight - p.friend_anchor_weight).abs() < 1e-6;
            if same_params {
                return Some(preset);
            }
        }
        None
    }
}

/// Result of Bayesian empirical calibration against logged `local_run` `score_events`.
#[derive(Debug, Clone)]
pub struct CalibrationResult {
    pub profile: PotentialProfile,
    pub total_runs: usize,
    pub unplayed_runs: usize,
    pub played_runs: usize,
    pub old_mae: f64,
    pub new_mae: f64,
}

/// Expected fraction of a played scenario's target gap captured on a single clean run.
pub fn played_capture_probability(logit_gap: f64, center: f64) -> f64 {
    0.10 + 0.65 * sigmoid((logit_gap - center) / 0.45)
}

/// Fit `unplayed_capture_rate` and `capture_logit_center` directly from logged `local_run`
/// `score_events` with Bayesian shrinkage toward the prior defaults so small sample sizes stay stable.
pub fn calibrate_profile_from_events(
    base: &PotentialProfile,
    events: &[ScoreEventRecord],
) -> Result<CalibrationResult, String> {
    let mut unpl_gap = 0.0f64;
    let mut unpl_gain = 0.0f64;
    let mut unplayed_runs = 0usize;
    let mut played_obs: Vec<(f64, f64, f64)> = Vec::new(); // (raw_gap, dL, gain)
    let mut old_ae_sum = 0.0f64;
    let mut valid_rows: Vec<(bool, f64, f64, f64)> = Vec::new(); // (is_unpl, raw_gap, dL, gain)

    for ev in events {
        if ev.trigger != "local_run" || ev.entries_after <= 0 {
            continue;
        }
        let (Some(pred_before), Some(exp_pct)) = (ev.potential_before, ev.expected_pct_before)
        else {
            continue;
        };
        if !exp_pct.is_finite() || exp_pct <= 0.0 || exp_pct >= 100.0 {
            continue;
        }
        let ent = ev.entries_after as f64;
        let target_rank = (ent * ((100.0 - exp_pct) / 100.0) - 1e-9).ceil().max(1.0);
        let gain = ev.climb_points_delta.max(0) as f64;

        if let Some(rb) = ev.rank_before {
            if rb < 1 || rb > ev.entries_after {
                continue;
            }
            let Some(cur_pct) = calculate_rank_percentile(rb, ev.entries_after) else {
                continue;
            };
            let dl = logit(exp_pct / 100.0) - logit(cur_pct / 100.0);
            let raw_gap = (rb as f64 - target_rank).max(1.0);
            played_obs.push((raw_gap, dl, gain));
            valid_rows.push((false, raw_gap, dl, gain));
        } else {
            let raw_gap = ((ent + 1.0) - target_rank).max(1.0);
            unpl_gap += raw_gap;
            unpl_gain += gain;
            unplayed_runs += 1;
            valid_rows.push((true, raw_gap, 0.0, gain));
        }
        old_ae_sum += (gain - pred_before.max(0) as f64).abs();
    }

    let total_runs = valid_rows.len();
    if total_runs < 10 {
        return Err(format!(
            "Need at least 10 logged runs to calibrate (currently {total_runs}). Keep playing!"
        ));
    }

    // 1. Bayesian-shrunk unplayed capture rate (prior 0.75 with pseudo-count 5 runs).
    let cal_unpl = if unplayed_runs > 0 && unpl_gap > 0.0 {
        let emp = (unpl_gain / unpl_gap).clamp(0.25, 1.15);
        let n = unplayed_runs as f64;
        ((n * emp + 5.0 * default_unplayed_capture_rate()) / (n + 5.0)).clamp(0.35, 1.05)
    } else {
        base.unplayed_capture_rate
    };

    // 2. Regularized grid-search for `capture_logit_center` on played runs (prior 1.55).
    let played_runs = played_obs.len();
    let cal_center = if played_runs >= 4 {
        let avg_g2 = played_obs.iter().map(|(g, _, _)| g * g).sum::<f64>() / played_runs as f64;
        let reg_scale = (5.0 / (played_runs as f64 + 5.0)) * avg_g2 * 0.04;
        let mut best_c = default_capture_logit_center();
        let mut best_loss = f64::INFINITY;
        for step in 0..=40 {
            let c = 0.60 + step as f64 * 0.05; // 0.60 ..= 2.60
            let mse = played_obs
                .iter()
                .map(|&(gap, dl, gain)| {
                    let pred = gap * played_capture_probability(dl, c);
                    let err = pred - gain;
                    err * err
                })
                .sum::<f64>()
                / played_runs as f64;
            let reg = reg_scale * (c - default_capture_logit_center()).powi(2);
            let loss = mse + reg;
            if loss < best_loss {
                best_loss = loss;
                best_c = c;
            }
        }
        (best_c * 100.0).round() / 100.0
    } else {
        base.capture_logit_center
    };

    let new_ae_sum: f64 = valid_rows
        .iter()
        .map(|&(is_unpl, raw_gap, dl, gain)| {
            let pred = if is_unpl {
                raw_gap * cal_unpl
            } else {
                raw_gap * played_capture_probability(dl, cal_center)
            };
            (gain - pred).abs()
        })
        .sum();

    let mut calibrated = base.clone();
    calibrated.name = "Calibrated Climb".to_string();
    calibrated.played_capture_weight = 1.0;
    calibrated.unplayed_capture_rate = (cal_unpl * 1000.0).round() / 1000.0;
    calibrated.capture_logit_center = cal_center;
    calibrated = calibrated.sanitized();

    Ok(CalibrationResult {
        profile: calibrated,
        total_runs,
        unplayed_runs,
        played_runs,
        old_mae: old_ae_sum / total_runs as f64,
        new_mae: new_ae_sum / total_runs as f64,
    })
}

fn clean_clamp(v: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        fallback
    }
}

/// Load `data_dir/potential_profile.json`, creating it with defaults if absent.
/// Returns `Err` only if an existing file cannot be read or parsed (so callers can keep the prior valid profile).
pub fn load_potential_profile(path: &Path) -> Result<PotentialProfile, String> {
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<PotentialProfile>(&raw)
            .map(PotentialProfile::sanitized)
            .map_err(|e| format!("Invalid {}: {e}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let def = PotentialProfile::default();
            if let Err(save_err) = save_potential_profile(path, &def) {
                log::warn!("Could not write default {}: {save_err}", path.display());
            }
            Ok(def)
        }
        Err(err) => Err(format!("Could not read {}: {err}", path.display())),
    }
}

/// Atomically persist `PotentialProfile` via a process-unique temp file + rename.
pub fn save_potential_profile(path: &Path, profile: &PotentialProfile) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(POTENTIAL_PROFILE_FILENAME);
    let tmp = parent.join(format!(".{base}.{}.tmp", std::process::id()));
    let serialized = serde_json::to_string_pretty(&profile.clone().sanitized())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.write_all(serialized.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) => {
            if path.exists() {
                let _ = fs::remove_file(path);
            }
            fs::rename(&tmp, path).inspect_err(|_| {
                let _ = fs::remove_file(&tmp);
            })
        }
        #[cfg(not(windows))]
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err)
        }
    }
}

/// Summary of the fitted per-user logit-population skill curve (for the Inspector footer).
#[derive(Debug, Clone, Default)]
pub struct FittedCurveSummary {
    pub sample_count: usize,
    pub intercept: f64,
    pub slope: f64,
    pub qualified_friends: usize,
    pub pct_at_1k: f64,
    pub pct_at_10k: f64,
    pub pct_at_100k: f64,
}

/// Per-scenario explanation of how `Potential` was computed.
#[derive(Debug, Clone, Default)]
pub struct PotentialBreakdown {
    pub final_potential: i64,
    pub is_unplayed: bool,
    pub is_unsynced_played: bool,
    pub current_pct: Option<f64>,
    pub pop_curve_pct: f64,
    pub aim_subtag_pct: f64,
    pub friend_anchor_pct: Option<f64>,
    pub friend_anchor_count: u16,
    pub expected_pct: f64,
    pub target_rank: i64,
    pub base_gain_pts: i64,
    pub used_stretch_floor: bool,
    pub logit_gap: Option<f64>,
    pub capture_factor: f64,
    pub tie_wall_ranks: i64,
    pub tie_wall_bonus: i64,
    pub leverage_pts_per_1pct: Option<f64>,
    pub leverage_factor: f64,
    pub duration_secs: Option<f64>,
    pub duration_factor: f64,
    pub readiness_ratio: Option<f64>,
    pub readiness_factor: f64,
    pub trend_factor: f64,
    pub plateau_factor: f64,
    pub runs_since_pb: u32,
    pub clean_runs: u32,
    pub true_pb_score: Option<f64>,
    pub matched_subtags: Vec<&'static str>,
}

impl PotentialBreakdown {
    /// Concise 1-line summary for cell hover tooltips.
    pub fn short_summary(&self) -> String {
        if self.is_unsynced_played {
            return "Score not synced yet — refresh to calculate Potential".to_string();
        }
        let mut parts = Vec::with_capacity(5);
        parts.push(format!(
            "Target {:.1}% (#{})",
            self.expected_pct, self.target_rank
        ));
        if self.capture_factor < 0.95 {
            parts.push(format!("Capture {:.0}%", self.capture_factor * 100.0));
        }
        if self.friend_anchor_count > 0 {
            parts.push(format!("{} friends", self.friend_anchor_count));
        }
        if self.tie_wall_ranks >= 10 {
            parts.push(format!("Tie wall +{}", self.tie_wall_ranks));
        }
        if let Some(d) = self.duration_secs {
            parts.push(format!("{d:.0}s (×{:.2}/m)", self.duration_factor));
        }
        if self.plateau_factor < 0.995 {
            parts.push(format!("Plateau ×{:.2}", self.plateau_factor));
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, Copy)]
struct FriendStats {
    count: usize,
    sum_diff_logit: f64,
    var_logit: f64,
}

/// Fitted per-user Potential v2 model across the loaded scenario catalog.
#[derive(Debug, Clone)]
pub struct PotentialModel {
    pub profile: PotentialProfile,
    pub curve: FittedCurveSummary,
    n_played: usize,
    global_pct_sum: f64,
    aim_pct_sum: HashMap<&'static str, f64>,
    aim_pct_cnt: HashMap<&'static str, usize>,
    aim_resid_sum: HashMap<&'static str, f64>,
    aim_resid_cnt: HashMap<&'static str, usize>,
    tag_resid_sum: HashMap<&'static str, f64>,
    tag_resid_cnt: HashMap<&'static str, usize>,
    friend_stats: HashMap<String, FriendStats>,
    played_logits: HashMap<String, (f64, f64, f64)>, // lid -> (actual_pct, actual_logit, pop_base_logit)
}

impl PotentialModel {
    /// Fit all self-calibrating curves (population logit curve, aim/sub-tag residuals,
    /// and friend offsets) in O(N) passes with strict leave-one-out support.
    pub fn fit(
        scenarios: &[ScenarioRecord],
        scores: &HashMap<String, ScoreRecord>,
        profile: PotentialProfile,
    ) -> Self {
        let profile = profile.sanitized();

        // Pass 1: Collect played observations.
        struct PlayedObs<'a> {
            lid: &'a str,
            aim: &'static str,
            tags: Vec<&'static str>,
            log_e: f64,
            pct: f64,
            logit_p: f64,
            entries: i64,
            friends: &'a [FriendScore],
        }

        let mut obs: Vec<PlayedObs<'_>> = Vec::new();
        let mut global_pct_sum = 0.0;
        let mut aim_pct_sum: HashMap<&'static str, f64> = HashMap::new();
        let mut aim_pct_cnt: HashMap<&'static str, usize> = HashMap::new();

        for sc in scenarios {
            if let Some(rec) = scores.get(&sc.lid)
                && let Some(user) = &rec.user
                && let Some(pct) = calculate_rank_percentile(user.rank, sc.entries)
            {
                let aim = clean_aim_type(sc.aim_type.as_deref(), &sc.name);
                let tags = extract_subtags(&sc.name, sc.aim_type.as_deref());
                let log_e = (sc.entries.max(1) as f64).log10();
                let logit_p = logit(pct / 100.0);
                global_pct_sum += pct;
                *aim_pct_sum.entry(aim).or_insert(0.0) += pct;
                *aim_pct_cnt.entry(aim).or_insert(0) += 1;
                obs.push(PlayedObs {
                    lid: sc.lid.as_str(),
                    aim,
                    tags,
                    log_e,
                    pct,
                    logit_p,
                    entries: sc.entries,
                    friends: rec.friends.as_slice(),
                });
            }
        }

        let n_played = obs.len();
        let (mean_log_entries, sxx_reg, intercept, slope) = if n_played >= 2 {
            let mx = obs.iter().map(|o| o.log_e).sum::<f64>() / n_played as f64;
            let mz = obs.iter().map(|o| o.logit_p).sum::<f64>() / n_played as f64;
            let mut sxx = 0.0;
            let mut sxz = 0.0;
            for o in &obs {
                let dx = o.log_e - mx;
                sxx += dx * dx;
                sxz += dx * (o.logit_p - mz);
            }
            // Mild ridge prior (+2.0) keeps tiny datasets stable while leaving N >= 100 untouched.
            let reg = sxx + 2.0;
            let b = (sxz / reg).clamp(-0.5, 3.0);
            let a = mz - b * mx;
            (mx, reg, a, b)
        } else if n_played == 1 {
            (obs[0].log_e, 2.0, obs[0].logit_p, 0.0)
        } else {
            (3.0, 2.0, 0.0, 0.0)
        };

        // Pass 2: Aim residuals, sub-tag residuals, and friend offsets in logit space.
        let mut aim_resid_sum: HashMap<&'static str, f64> = HashMap::new();
        let mut aim_resid_cnt: HashMap<&'static str, usize> = HashMap::new();
        let mut tag_resid_sum: HashMap<&'static str, f64> = HashMap::new();
        let mut tag_resid_cnt: HashMap<&'static str, usize> = HashMap::new();
        let mut friend_acc: HashMap<String, (usize, f64, f64)> = HashMap::new(); // (n, sum, sum_sq)
        let mut played_logits: HashMap<String, (f64, f64, f64)> = HashMap::with_capacity(n_played);

        for o in &obs {
            let zhat = intercept + slope * o.log_e;
            // Strict LOO prediction for population curve via OLS leverage hat value.
            let h_ii = if n_played >= 3 {
                (1.0 / n_played as f64 + (o.log_e - mean_log_entries).powi(2) / sxx_reg)
                    .clamp(0.0, 0.85)
            } else {
                0.0
            };
            let pop_loo = if n_played >= 3 {
                o.logit_p - (o.logit_p - zhat) / (1.0 - h_ii)
            } else {
                zhat
            };
            let resid = o.logit_p - pop_loo;
            *aim_resid_sum.entry(o.aim).or_insert(0.0) += resid;
            *aim_resid_cnt.entry(o.aim).or_insert(0) += 1;
            for &tag in &o.tags {
                *tag_resid_sum.entry(tag).or_insert(0.0) += resid;
                *tag_resid_cnt.entry(tag).or_insert(0) += 1;
            }
            played_logits.insert(o.lid.to_string(), (o.pct, o.logit_p, pop_loo));

            for f in o.friends {
                if let Some(fpct) = calculate_rank_percentile(f.rank, o.entries) {
                    let diff = o.logit_p - logit(fpct / 100.0);
                    let e = friend_acc.entry(f.friend.clone()).or_insert((0, 0.0, 0.0));
                    e.0 += 1;
                    e.1 += diff;
                    e.2 += diff * diff;
                }
            }
        }

        let mut friend_stats = HashMap::with_capacity(friend_acc.len());
        let mut qualified_friends = 0usize;
        for (fname, (cnt, sum, sum_sq)) in friend_acc {
            let var = if cnt > 1 {
                let mean = sum / cnt as f64;
                ((sum_sq - cnt as f64 * mean * mean) / (cnt - 1) as f64).max(0.05)
            } else {
                2.0
            };
            if cnt >= profile.min_friend_overlap {
                qualified_friends += 1;
            }
            friend_stats.insert(
                fname,
                FriendStats {
                    count: cnt,
                    sum_diff_logit: sum,
                    var_logit: var,
                },
            );
        }

        let curve = FittedCurveSummary {
            sample_count: n_played,
            intercept,
            slope,
            qualified_friends,
            pct_at_1k: sigmoid(intercept + slope * 3.0) * 100.0,
            pct_at_10k: sigmoid(intercept + slope * 4.0) * 100.0,
            pct_at_100k: sigmoid(intercept + slope * 5.0) * 100.0,
        };

        Self {
            profile,
            curve,
            n_played,
            global_pct_sum,
            aim_pct_sum,
            aim_pct_cnt,
            aim_resid_sum,
            aim_resid_cnt,
            tag_resid_sum,
            tag_resid_cnt,
            friend_stats,
            played_logits,
        }
    }

    /// Evaluate `Potential` and its full human-readable breakdown for a single scenario.
    pub fn evaluate_scenario(
        &self,
        sc: &ScenarioRecord,
        score_rec: Option<&ScoreRecord>,
        lstats: Option<&LocalScenarioStats>,
        user_played_lids: &HashSet<String>,
    ) -> PotentialBreakdown {
        let mut bd = PotentialBreakdown {
            capture_factor: 1.0,
            leverage_factor: 1.0,
            duration_factor: 1.0,
            readiness_factor: 1.0,
            trend_factor: 1.0,
            plateau_factor: 1.0,
            ..Default::default()
        };

        let user = score_rec.and_then(|r| r.user.as_ref());
        let friends = score_rec.map(|r| r.friends.as_slice()).unwrap_or(&[]);
        let valid_user = user.filter(|u| calculate_rank_percentile(u.rank, sc.entries).is_some());
        let unplayed = valid_user.is_none();
        bd.is_unplayed = unplayed;

        if unplayed && self.profile.guard_unsynced_played && user_played_lids.contains(&sc.lid) {
            bd.is_unsynced_played = true;
            return bd;
        }

        let check_rank = valid_user.map(|u| u.rank).unwrap_or(sc.entries);
        if calculate_rank_percentile(check_rank, sc.entries).is_none() {
            return bd;
        }

        let population = sc.entries as f64;
        let position = check_rank as f64;
        let headroom = position - 1.0;
        bd.current_pct = valid_user.and_then(|u| calculate_rank_percentile(u.rank, sc.entries));
        if headroom <= 0.0 {
            bd.expected_pct = 100.0;
            bd.target_rank = 1;
            return bd;
        }

        let aim = clean_aim_type(sc.aim_type.as_deref(), &sc.name);
        let tags = extract_subtags(&sc.name, sc.aim_type.as_deref());
        bd.matched_subtags = tags.clone();

        // 1. Flat category Bayesian average (used when population_curve_weight < 1.0 or N < 2).
        let own_info = self.played_logits.get(&sc.lid).copied();
        let own_cnt = usize::from(own_info.is_some());
        let own_pct = own_info.map(|(p, _, _)| p).unwrap_or(0.0);
        let peer_cnt = self.n_played.saturating_sub(own_cnt);
        let flat_prior = if peer_cnt > 0 {
            (self.global_pct_sum - own_pct) / peer_cnt as f64
        } else {
            50.0
        };
        let cat_cnt = self
            .aim_pct_cnt
            .get(aim)
            .copied()
            .unwrap_or(0)
            .saturating_sub(own_cnt);
        let cat_sum = self.aim_pct_sum.get(aim).copied().unwrap_or(0.0) - own_pct;
        let flat_cat_pct = ((cat_sum + 5.0 * flat_prior) / (cat_cnt as f64 + 5.0)).clamp(0.1, 99.9);

        // 2. Self-calibrated logit-population baseline (strict LOO for played scenarios).
        let log_e = (sc.entries.max(1) as f64).log10();
        let pop_logit = if self.n_played >= 2 {
            own_info
                .map(|(_, _, pop_loo)| pop_loo)
                .unwrap_or_else(|| self.curve.intercept + self.curve.slope * log_e)
        } else {
            logit(flat_cat_pct / 100.0)
        };
        let pop_pct = sigmoid(pop_logit) * 100.0;
        bd.pop_curve_pct = pop_pct;

        // Blend population curve with flat category baseline per profile weight.
        let pop_w = self.profile.population_curve_weight;
        let mut base_logit = if pop_w >= 0.999 {
            pop_logit
        } else if pop_w <= 0.001 {
            logit(flat_cat_pct / 100.0)
        } else {
            pop_w * pop_logit + (1.0 - pop_w) * logit(flat_cat_pct / 100.0)
        };

        // 3. Aim-type + sub-tag residual adjustments in logit space (strict LOO).
        let own_resid = own_info.map(|(_, actual_l, pop_l)| actual_l - pop_l).unwrap_or(0.0);
        if pop_w > 0.001 && self.n_played >= 3 {
            let ac = self
                .aim_resid_cnt
                .get(aim)
                .copied()
                .unwrap_or(0)
                .saturating_sub(own_cnt);
            let asum = self.aim_resid_sum.get(aim).copied().unwrap_or(0.0) - own_resid;
            let aim_adj = asum / (ac as f64 + 8.0);
            base_logit += pop_w * aim_adj;
        }

        if self.profile.subtag_weight > 0.0 && !tags.is_empty() && self.n_played >= 5 {
            let mut sum_tag_adj = 0.0;
            for &tag in &tags {
                let tc = self
                    .tag_resid_cnt
                    .get(tag)
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(own_cnt);
                let tsum = self.tag_resid_sum.get(tag).copied().unwrap_or(0.0) - own_resid;
                sum_tag_adj += tsum / (tc as f64 + self.profile.subtag_prior);
            }
            base_logit += self.profile.subtag_weight * (sum_tag_adj / tags.len() as f64);
        }
        bd.aim_subtag_pct = sigmoid(base_logit) * 100.0;

        // 4. Friend-anchored collaborative filtering in logit space (strict LOO).
        let mut nw = 0.0;
        let mut dw = 0.0;
        let mut anchor_cnt = 0u16;
        if self.profile.friend_anchor_weight > 0.0 && !friends.is_empty() {
            for f in friends {
                let Some(fpct) = calculate_rank_percentile(f.rank, sc.entries) else {
                    continue;
                };
                let Some(st) = self.friend_stats.get(&f.friend) else {
                    continue;
                };
                let n_other = st.count.saturating_sub(own_cnt);
                if n_other < self.profile.min_friend_overlap {
                    continue;
                }
                let fl = logit(fpct / 100.0);
                let sum_other = match own_info {
                    Some((_, actual_l, _)) => st.sum_diff_logit - (actual_l - fl),
                    None => st.sum_diff_logit,
                };
                let loo_offset = sum_other / n_other as f64;
                let est_l = fl + loo_offset;
                let w = (n_other as f64 / (n_other as f64 + 20.0)) / (st.var_logit + 0.15);
                nw += w * est_l;
                dw += w;
                anchor_cnt = anchor_cnt.saturating_add(1);
            }
        }
        bd.friend_anchor_count = anchor_cnt;
        let final_logit = if dw > 0.0 {
            bd.friend_anchor_pct = Some(sigmoid(nw / dw) * 100.0);
            let fw = self.profile.friend_anchor_weight;
            (fw * nw + self.profile.friend_prior_precision * base_logit)
                / (fw * dw + self.profile.friend_prior_precision)
        } else {
            base_logit
        };

        let target_pct = (sigmoid(final_logit) * 100.0).clamp(0.0, 100.0);
        bd.expected_pct = target_pct;

        // 5. Base rank-point opportunity.
        let target_rank = (population * ((100.0 - target_pct) / 100.0) - 1e-9)
            .ceil()
            .max(1.0);
        bd.target_rank = target_rank as i64;

        let raw_gap = (position - target_rank).max(0.0);
        let mut base_potential = if unplayed {
            raw_gap * self.profile.unplayed_multiplier
        } else {
            let stretch = headroom * self.profile.stretch_floor;
            if stretch > raw_gap {
                bd.used_stretch_floor = true;
                stretch
            } else {
                raw_gap
            }
        };
        bd.base_gain_pts = base_potential.round_ties_even() as i64;

        // 5b. Single-run capture probability (`E[pts/run]`) in logit space.
        // Scales target gap by the expected fraction captured on a single clean run so
        // guaranteed 1-run unplayed wins and severely underperformed played maps rank ahead
        // of high-entry played grinds with low per-run PB odds.
        let cap_w = self.profile.played_capture_weight;
        if unplayed {
            bd.capture_factor = 1.0 - cap_w + cap_w * self.profile.unplayed_capture_rate;
        } else if let Some(cur_pct) = bd.current_pct {
            let d_logit = final_logit - logit(cur_pct / 100.0);
            bd.logit_gap = Some(d_logit);
            let raw_cap = played_capture_probability(d_logit, self.profile.capture_logit_center);
            bd.capture_factor = 1.0 - cap_w + cap_w * raw_cap;
        }
        base_potential *= bd.capture_factor;

        // 6. Tie-wall & local score-leverage signals from cached friend scores (played only).
        if let Some(u) = valid_user
            && let Some(user_score_num) = parse_score_number(&u.score)
            && user_score_num > 0.0
        {
            let mut tie_ahead_span = 0i64;
            let mut tie_any_span = 0i64;
            let mut closest_above: Option<(f64, f64)> = None; // (score_gap_pct, pts_per_1pct)

            for f in friends {
                let Some(fs) = parse_score_number(&f.score) else {
                    continue;
                };
                if f.rank < 1 || f.rank > sc.entries {
                    continue;
                }
                if (fs - user_score_num).abs() <= 1e-6 && f.rank != u.rank {
                    if f.rank < u.rank {
                        tie_ahead_span = tie_ahead_span.max(u.rank - f.rank);
                    }
                    tie_any_span = tie_any_span.max((u.rank - f.rank).abs());
                } else if fs > user_score_num && f.rank < u.rank {
                    let gap_pct = (fs - user_score_num) / user_score_num * 100.0;
                    if (0.2..=10.0).contains(&gap_pct) {
                        let pts_per_1pct = (u.rank - f.rank) as f64 / gap_pct;
                        if closest_above.is_none_or(|(best_gap, _)| gap_pct < best_gap) {
                            closest_above = Some((gap_pct, pts_per_1pct));
                        }
                    }
                }
            }

            let effective_tie_span = if tie_ahead_span >= 10 {
                tie_ahead_span
            } else if tie_any_span >= 20 {
                tie_any_span / 2
            } else {
                0
            };
            if effective_tie_span >= 10 && self.profile.tie_wall_weight > 0.0 {
                bd.tie_wall_ranks = effective_tie_span;
                let tie_floor = (effective_tie_span as f64 * self.profile.tie_wall_weight).min(headroom);
                let boosted = (base_potential + tie_floor * 0.35)
                    .max(tie_floor)
                    .min(headroom);
                bd.tie_wall_bonus = (boosted - base_potential).round_ties_even().max(0.0) as i64;
                base_potential = boosted;
            }

            if let Some((_, pts_per_1pct)) = closest_above {
                bd.leverage_pts_per_1pct = Some(pts_per_1pct);
                if self.profile.leverage_weight > 0.0 {
                    let norm = ((pts_per_1pct / 1500.0).ln_1p() / 1.2).clamp(0.0, 1.0);
                    bd.leverage_factor = 1.0 + self.profile.leverage_weight * norm * 0.35;
                }
            }
        }

        // 7. Clean local stats modifiers (plateau, PB readiness, trend, duration pts/min).
        let api_pb_score = valid_user
            .and_then(|u| parse_score_number(&u.score))
            .filter(|&v| v > 0.0 && v.is_finite());
        if let Some(ls) = lstats {
            bd.clean_runs = ls.pb_observations;
            bd.duration_secs = ls.median_duration_secs;

            let local_best = ls.best_score.filter(|&v| v > 0.0 && v.is_finite());
            let true_pb = match (local_best, api_pb_score) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            bd.true_pb_score = true_pb;

            // If your leaderboard PB is higher than every local CSV run (e.g., set before
            // local tracking or on another install), every clean local attempt counts as a
            // run without beating your real PB.
            let local_never_reached_api_pb = match (local_best, api_pb_score) {
                (Some(lb), Some(ap)) => ap > lb + 1e-4,
                (None, Some(_)) => true,
                _ => false,
            };
            let effective_runs_since_pb = if !unplayed && local_never_reached_api_pb {
                ls.pb_observations
            } else {
                ls.runs_since_pb
                    .min(ls.pb_observations.saturating_sub(1))
            };
            bd.runs_since_pb = effective_runs_since_pb;

            if !unplayed {
                // Plateau penalty beyond `plateau_start_runs` clean attempts without beating true PB.
                let pb_ago = effective_runs_since_pb as f64;
                let start = self.profile.plateau_start_runs as f64;
                if pb_ago > start && self.profile.plateau_max_penalty > 0.0 {
                    let decay = 1.0 - (-(pb_ago - start) / self.profile.plateau_decay_runs).exp();
                    bd.plateau_factor =
                        (1.0 - self.profile.plateau_max_penalty * decay).clamp(0.15, 1.0);
                }

                // PB Readiness: clean recent median / true PB (centered at 0.91).
                if ls.recent_sample_count >= 3
                    && let (Some(med), Some(best)) = (ls.recent_median_score, true_pb)
                    && best > 0.0
                    && med.is_finite()
                {
                    let ratio = (med / best).clamp(0.0, 1.2);
                    bd.readiness_ratio = Some(ratio);
                    if self.profile.readiness_weight > 0.0 {
                        let delta = ((ratio - 0.91) / 0.08).clamp(-1.0, 1.0);
                        bd.readiness_factor = 1.0 + self.profile.readiness_weight * delta;
                    }
                }

                // Active trend: sparse histories (<5 clean samples) stay neutral.
                if self.profile.trend_weight > 0.0 && ls.trend.is_finite() {
                    let samples = ls.recent_sample_count as f64;
                    let confidence = ((samples - 4.0) / 6.0).clamp(0.0, 1.0);
                    let clamped_delta = (ls.trend - 1.0)
                        .clamp(-self.profile.trend_weight, self.profile.trend_weight);
                    bd.trend_factor = 1.0 + confidence * clamped_delta;
                }
            }

            // Duration normalization (pts per reference minute).
            if self.profile.duration_normalize
                && let Some(dur) = ls.median_duration_secs
                && dur >= 3.0
                && dur.is_finite()
            {
                bd.duration_factor = (self.profile.reference_duration_secs / dur).clamp(0.35, 2.5);
            }
        } else {
            bd.true_pb_score = api_pb_score;
        }

        // 8. Final priority score.
        let adjusted_pts = (base_potential
            * bd.leverage_factor
            * bd.plateau_factor
            * bd.readiness_factor
            * bd.trend_factor)
            .min(headroom);
        let final_val = adjusted_pts * bd.duration_factor;

        bd.final_potential = if final_val > 0.0 {
            let max_cap = (headroom * bd.duration_factor.max(1.0)).ceil() as i64;
            (final_val.round_ties_even() as i64).clamp(1, max_cap.max(1))
        } else {
            0
        };

        bd
    }
}

pub fn logit(p: f64) -> f64 {
    let clamped = p.clamp(1e-4, 1.0 - 1e-4);
    (clamped / (1.0 - clamped)).ln()
}

pub fn sigmoid(z: f64) -> f64 {
    if z >= 0.0 {
        1.0 / (1.0 + (-z).exp())
    } else {
        let e = z.exp();
        e / (1.0 + e)
    }
}

pub fn parse_score_number(raw: &str) -> Option<f64> {
    let clean = raw.replace(',', "");
    let trimmed = clean.trim().trim_end_matches('%');
    let val = trimmed.parse::<f64>().ok()?;
    val.is_finite().then_some(val)
}

/// Extract fine-grained scenario sub-tags from scenario name & raw `aim_type` without regex overhead.
pub fn extract_subtags(scenario_name: &str, raw_aim_type: Option<&str>) -> Vec<&'static str> {
    let mut combo = String::with_capacity(
        scenario_name.len() + raw_aim_type.map_or(0, |s| s.len() + 1),
    );
    combo.push_str(&scenario_name.to_ascii_lowercase());
    if let Some(raw) = raw_aim_type
        && !raw.is_empty()
    {
        combo.push(' ');
        combo.push_str(&raw.to_ascii_lowercase());
    }

    let mut out = Vec::new();
    let has_word = |needle: &str| contains_ascii_word(&combo, needle);

    if has_word("static")
        || has_word("1wall")
        || has_word("wws")
        || combo.contains("wide wall")
        || has_word("6t")
        || has_word("5t")
        || has_word("4t")
        || has_word("3t")
        || has_word("2t")
        || contains_1w_or_ww_digit(&combo)
    {
        out.push("static_1w");
    }
    if has_word("pasu") {
        out.push("pasu");
    }
    if has_word("popcorn") {
        out.push("popcorn");
    }
    if has_word("pokeball") {
        out.push("pokeball");
    }
    if combo.contains("tile frenzy") {
        out.push("tile_frenzy");
    }
    if has_word("reflex") || has_word("microshot") || has_word("microflick") {
        out.push("reflex");
    }
    if has_word("bounce") || has_word("bounceshot") || has_word("floating") || has_word("arc") {
        out.push("bounce");
    }
    if has_word("smooth")
        || has_word("smoothbot")
        || has_word("centering")
        || has_word("centered")
        || has_word("controlsphere")
        || has_word("precisesphere")
        || has_word("whisphere")
    {
        out.push("smooth");
    }
    if has_word("reactive")
        || has_word("air")
        || combo.contains("ground plaza")
        || has_word("plaza")
        || combo.contains("close fast")
        || combo.contains("fast strafe")
        || has_word("cfsi")
        || has_word("fuglaa")
        || combo.contains("cata ic")
    {
        out.push("reactive");
    }
    if has_word("lg")
        || has_word("lgc3")
        || has_word("shaft")
        || has_word("midrange")
        || combo.contains("long strafe")
    {
        out.push("lg_shaft");
    }
    if has_word("pgti")
        || has_word("vertical")
        || has_word("sky")
        || has_word("fly")
        || has_word("jump")
        || has_word("para")
    {
        out.push("pgti");
    }
    if has_word("ts")
        || has_word("switch")
        || combo.contains("switching")
        || has_word("kin")
        || has_word("voxts")
        || has_word("devts")
        || has_word("patts")
        || has_word("psalmts")
        || has_word("dotts")
        || has_word("evats")
        || has_word("pokets")
        || has_word("edts")
        || combo.contains("ts ")
        || combo.ends_with("ts")
    {
        out.push("ts_switch");
    }
    if has_word("vt")
        || has_word("voltaic")
        || has_word("ra")
        || has_word("revosect")
        || has_word("sparky")
        || has_word("aimlabs")
    {
        out.push("vt_bench");
    }
    if combo.contains("extra small")
        || has_word("xs")
        || has_word("small")
        || has_word("mini")
        || has_word("tiny")
        || has_word("thin")
        || has_word("micro")
    {
        out.push("extra_small");
    }
    if has_word("fast")
        || has_word("hard")
        || has_word("insane")
        || has_word("god")
        || has_word("nightmare")
        || has_word("invincible")
        || has_word("regen")
        || combo.contains("20% faster")
        || combo.contains("30% faster")
    {
        out.push("fast_hard");
    }
    if has_word("easy")
        || has_word("novice")
        || has_word("beginner")
        || has_word("slow")
        || has_word("jumbo")
        || has_word("large")
        || has_word("big")
    {
        out.push("easy_slow");
    }
    if has_word("180") || has_word("360") {
        out.push("180_360");
    }

    out
}

fn contains_ascii_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    if nlen == 0 || nlen > bytes.len() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_idx = abs + nlen;
        let right_ok = right_idx == bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn contains_1w_or_ww_digit(s: &str) -> bool {
    let b = s.as_bytes();
    for i in 0..b.len().saturating_sub(2) {
        let left_ok = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        if left_ok
            && ((b[i] == b'1' && b[i + 1] == b'w') || (b[i] == b'w' && b[i + 1] == b'w'))
            && b[i + 2].is_ascii_digit()
        {
            return true;
        }
    }
    false
}
